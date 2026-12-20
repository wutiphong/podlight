//! What changed, and what broke, in order of time: events, new revisions of
//! workloads, the last change by each writer of an object (its managed
//! fields), Helm revisions, Argo CD and Flux syncs, container exits, node
//! conditions, and the changes made from podlight. Nothing is recorded:
//! everything is what the API server still has. A pure reader per source, and
//! a thin fetch part.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, anyhow, bail};
use futures::future::join_all;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::Value;

use crate::{
    events::{event_count, event_time},
    explain::{Cmds, Item, note, q},
    gitops, helm, history,
    k8s::{Column, Kube, Resource, Row, TableData, encode, short_error},
    relations, revdiff,
};

pub const DEFAULT_WINDOW: SignedDuration = SignedDuration::from_hours(1);
/// Rows kept, the newest.
const MAX_ROWS: usize = 2000;
/// Field paths named in a row; more are counted.
const FIELDS: usize = 4;
/// Helm revisions read in full, for their chart.
const HELM_READ: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum What {
    Change,
    Warning,
    Info,
}

impl What {
    pub fn name(self) -> &'static str {
        match self {
            What::Change => "change",
            What::Warning => "warning",
            What::Info => "info",
        }
    }
}

/// An object by kind ([`kind_in`]), namespace (empty: none) and name.
pub type Object = (String, String, String);

fn object(kind: &str, ns: &str, name: &str) -> Object {
    (kind.into(), ns.into(), name.into())
}

/// A Kind as it is named here: alone for the kinds of Kubernetes and the ones
/// read below, with its group for any other (`Gateway.networking.istio.io`), as
/// several groups may have a Kind of one name.
pub fn kind_in(group: &str, kind: &str) -> String {
    if group.is_empty() || group == group_of(kind) { kind.into() } else { format!("{kind}.{group}") }
}

/// The group of a Kind named alone.
fn group_of(kind: &str) -> &'static str {
    let read = KINDS.iter().find(|k| k.3 == kind).map(|k| k.0);
    read.or_else(|| gitops::KINDS.iter().find(|k| k.name() == kind).map(|k| k.group()))
        .unwrap_or(if matches!(kind, "ReplicaSet" | "ControllerRevision") { "apps" } else { "" })
}

/// (group, Kind) of what [`kind_in`] named.
pub fn split_kind(kind: &str) -> (&str, &str) {
    kind.split_once('.').map_or_else(|| (group_of(kind), kind), |(k, g)| (g, k))
}

/// The group in an `apiVersion`.
fn group_in(api_version: &str) -> &str {
    api_version.split_once('/').map_or("", |(g, _)| g)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Entry {
    pub at: Timestamp,
    pub what: What,
    pub object: Object,
    pub text: String,
    /// Who did it, where that is known.
    pub by: String,
    /// The revision this made, and the one before it, to diff them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<(i64, i64)>,
    /// The revision of the Helm release the row is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<i64>,
}

impl Entry {
    fn new(at: Timestamp, what: What, object: Object, text: impl Into<String>, by: impl Into<String>) -> Entry {
        Entry { at, what, object, text: text.into(), by: by.into(), revision: None, release: None }
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn time(v: &Value) -> Option<Timestamp> {
    v.as_str()?.parse().ok()
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn id(kind: &str, o: &Value) -> Object {
    object(kind, s(&o["metadata"]["namespace"]), s(&o["metadata"]["name"]))
}

fn owner(o: &Value) -> Option<(String, &str)> {
    let r = list(&o["metadata"]["ownerReferences"]).find(|r| r["controller"] == true)?;
    Some((kind_in(group_in(s(&r["apiVersion"])), s(&r["kind"])), s(&r["name"])))
}

// ----- one reader per source -----

/// An event's repeats are one row, at the last one, which says when they began.
pub fn from_events(items: &[Value]) -> Vec<Entry> {
    items
        .iter()
        .filter_map(|e| {
            let o = &e["involvedObject"];
            let n = event_count(e);
            let first = [&e["firstTimestamp"], &e["eventTime"], &e["metadata"]["creationTimestamp"]];
            let times = match first.into_iter().find_map(time) {
                Some(t) if n > 1 => format!(" (×{n} since {})", history::local(t, "%m-%d %H:%M")),
                _ if n > 1 => format!(" (×{n})"),
                _ => String::new(),
            };
            let text = format!("{}: {}{times}", s(&e["reason"]), one_line(s(&e["message"])));
            let what = if e["type"] == "Warning" { What::Warning } else { What::Info };
            let by = if s(&e["reportingComponent"]).is_empty() {
                &e["source"]["component"]
            } else {
                &e["reportingComponent"]
            };
            Some(Entry::new(
                event_time(e)?,
                what,
                object(&event_kind(o), s(&o["namespace"]), s(&o["name"])),
                text,
                s(by),
            ))
        })
        .collect()
}

/// Some events give no `apiVersion`: their Kind is taken as the usual one.
fn event_kind(o: &Value) -> String {
    match o["apiVersion"].as_str().filter(|v| !v.is_empty()) {
        Some(v) => kind_in(group_in(v), s(&o["kind"])),
        None => s(&o["kind"]).to_string(),
    }
}

fn images(template: &Value) -> BTreeMap<String, String> {
    let of = |k: &str| {
        list(&template["spec"][k]).map(|c| (s(&c["name"]).to_string(), s(&c["image"]).to_string())).collect::<Vec<_>>()
    };
    of("initContainers").into_iter().chain(of("containers")).collect()
}

impl Revision {
    fn first(&self) -> i64 {
        self.numbers.first().copied().unwrap_or_default()
    }

    fn now(&self) -> i64 {
        self.numbers.last().copied().unwrap_or_default()
    }
}

/// The one the workload was at when `r` was made: the highest number below its
/// own. ControllerRevisions lose their first number when rolled back to, so
/// only older ones count, and the last made when no number fits.
fn before<'a>(r: &Revision, revs: &'a [Revision]) -> Option<&'a Revision> {
    let older = || revs.iter().filter(|o| (o.at, o.first()) < (r.at, r.first()));
    let number = |o: &Revision| o.numbers.iter().copied().filter(|n| *n < r.first()).max();
    let by_number = older().filter_map(|o| Some((number(o)?, o))).max_by_key(|(n, _)| *n).map(|(_, o)| o);
    by_number.or_else(|| older().max_by_key(|o| o.at))
}

/// A ReplicaSet or ControllerRevision.
struct Revision {
    at: Timestamp,
    /// The numbers it has had, the one it was made with first and the one it
    /// has now last: rolled back to, a ReplicaSet gets a new one.
    numbers: Vec<i64>,
    images: BTreeMap<String, String>,
}

/// New revisions: ReplicaSets of a Deployment, ControllerRevisions of a
/// StatefulSet or DaemonSet, each with the images that changed since the one before.
pub fn from_revisions(items: &[Value]) -> Vec<Entry> {
    let mut by: HashMap<Object, Vec<Revision>> = HashMap::new();
    for o in items {
        let Some((kind, name)) = owner(o) else { continue };
        let number: Option<i64> = match kind.as_str() {
            "Deployment" => s(&o["metadata"]["annotations"]["deployment.kubernetes.io/revision"]).parse().ok(),
            "StatefulSet" | "DaemonSet" => o["revision"].as_i64(),
            _ => None,
        };
        let Some(number) = number else { continue };
        let Some(at) = time(&o["metadata"]["creationTimestamp"]) else { continue };
        let template = if o["data"].is_null() { &o["spec"]["template"] } else { &o["data"]["spec"]["template"] };
        let had = s(&o["metadata"]["annotations"]["deployment.kubernetes.io/revision-history"]);
        let numbers = had.split(',').filter_map(|n| n.trim().parse().ok()).chain([number]).collect();
        let rev = Revision { at, numbers, images: images(template) };
        by.entry(object(&kind, s(&o["metadata"]["namespace"]), name)).or_default().push(rev);
    }
    let mut out = Vec::new();
    for (target, revs) in by {
        for r in &revs {
            let before = before(r, &revs);
            let text = match before {
                None => r.images.values().cloned().collect::<Vec<_>>().join(", "),
                Some(old) => {
                    let changed: Vec<String> = r
                        .images
                        .iter()
                        .filter(|(c, image)| old.images.get(*c) != Some(*image))
                        .map(|(c, image)| match old.images.get(c) {
                            Some(was) => format!("{c} {was} → {image}"),
                            None => format!("{c} added, {image}"),
                        })
                        .collect();
                    if changed.is_empty() { "the same images, another template".into() } else { changed.join(", ") }
                }
            };
            let mut e = Entry::new(r.at, What::Change, target.clone(), format!("revision {}: {text}", r.first()), "");
            e.revision = before.map(|old| (old.now(), r.now()));
            out.push(e);
        }
    }
    out
}

/// The leaf paths of a managed-fields set, outside `status`:
/// `spec.template.spec.containers[web].image`, `data.LOG_LEVEL`.
pub fn field_paths(fields: &Value) -> Vec<String> {
    fn part(k: &str) -> String {
        if let Some(f) = k.strip_prefix("f:") {
            return format!(".{f}");
        }
        let Some(key) = k.strip_prefix("k:") else {
            // A list's value or index.
            return "[]".into();
        };
        let v: Value = serde_json::from_str(key).unwrap_or_default();
        let named =
            ["name", "type", "port", "containerPort", "ip", "mountPath"].iter().map(|n| &v[*n]).find(|v| !v.is_null());
        let text = named.map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string));
        format!("[{}]", text.unwrap_or_default())
    }
    fn walk(v: &Value, at: &str, out: &mut Vec<String>) {
        let Some(m) = v.as_object() else { return };
        let mut leaf = true;
        for (k, child) in m {
            if k == "." {
                continue;
            }
            leaf = false;
            walk(child, &format!("{at}{}", part(k)), out);
        }
        if leaf && !at.is_empty() {
            out.push(at.trim_start_matches('.').to_string());
        }
    }
    let mut out = Vec::new();
    walk(fields, "", &mut out);
    // A lease kept in an annotation is written every few seconds.
    let lease = "metadata.annotations.control-plane.alpha.kubernetes.io/leader";
    out.retain(|p| !p.starts_with("status") && p != "metadata" && p != lease);
    out.dedup();
    out
}

/// A few paths as they are, many as the groups they are in.
fn say_fields(paths: &[String]) -> String {
    if paths.len() <= FIELDS {
        return paths.join(", ");
    }
    let mut groups: BTreeMap<String, usize> = BTreeMap::new();
    for p in paths {
        let mut parts = p.split('.');
        let first = parts.next().unwrap_or_default();
        let group = match (first, parts.next()) {
            ("metadata" | "spec", Some(second)) => format!("{first}.{}", second.split('[').next().unwrap_or(second)),
            _ => first.to_string(),
        };
        *groups.entry(group).or_default() += 1;
    }
    let shown: Vec<&str> = groups.keys().take(FIELDS).map(String::as_str).collect();
    let more = if groups.len() > FIELDS { ", …" } else { "" };
    format!("{}{more} ({} fields)", shown.join(", "), paths.len())
}

/// Parts of Kubernetes that write to objects all the time.
const CONTROLLERS: [&str; 4] = ["kube-controller-manager", "kubelet", "kube-scheduler", "kube-apiserver"];

/// The last change by each writer of an object. A writer's set is every field
/// it has set, not only those of that change. Status is left out.
pub fn from_managed_fields(kind: &str, o: &Value) -> Vec<Entry> {
    let created = time(&o["metadata"]["creationTimestamp"]);
    list(&o["metadata"]["managedFields"])
        .filter_map(|m| {
            let (by, sub) = (s(&m["manager"]), s(&m["subresource"]));
            // An autoscaler's scale is a change worth seeing; the rest is upkeep.
            if sub == "status" || (CONTROLLERS.contains(&by) && sub != "scale") {
                return None;
            }
            let paths = field_paths(&m["fieldsV1"]);
            if paths.is_empty() {
                return None;
            }
            let at = time(&m["time"])?;
            let new = created.is_some_and(|c| at.duration_since(c).as_secs().abs() <= 1);
            let text = format!("{}; its fields: {}", if new { "created" } else { "changed" }, say_fields(&paths));
            let by = if sub.is_empty() { by.to_string() } else { format!("{by} ({sub})") };
            Some(Entry::new(at, What::Change, id(kind, o), text, by))
        })
        .collect()
}

/// Containers that ended, and pods that started.
pub fn from_pods(pods: &[Value]) -> Vec<Entry> {
    let mut out = Vec::new();
    for p in pods {
        let o = id("Pod", p);
        if let Some(at) = time(&p["metadata"]["creationTimestamp"]) {
            let on = s(&p["spec"]["nodeName"]);
            let text = if on.is_empty() { "created".to_string() } else { format!("created, on node {on}") };
            out.push(Entry::new(
                at,
                What::Info,
                o.clone(),
                text,
                owner(p).map(|(k, n)| format!("{k} {n}")).unwrap_or_default(),
            ));
        }
        let statuses = ["initContainerStatuses", "containerStatuses"].map(|k| &p["status"][k]);
        for c in statuses.into_iter().flat_map(list) {
            let (name, restarts) = (s(&c["name"]), c["restartCount"].as_i64().unwrap_or(0));
            for t in [&c["lastState"]["terminated"], &c["state"]["terminated"]] {
                let (Some(at), Some(code)) = (time(&t["finishedAt"]), t["exitCode"].as_i64()) else { continue };
                let bad = code != 0 || t["reason"] == "OOMKilled";
                let again = if restarts > 0 { format!(", {restarts} restarts so far") } else { String::new() };
                let text = format!("container {name} ended: {}, code {code}{again}", s(&t["reason"]));
                out.push(Entry::new(at, if bad { What::Warning } else { What::Info }, o.clone(), text, ""));
            }
            if restarts > 0
                && let Some(at) = time(&c["state"]["running"]["startedAt"])
            {
                out.push(Entry::new(at, What::Info, o.clone(), format!("container {name} started again"), ""));
            }
        }
    }
    out
}

/// Nodes that went bad or came back.
pub fn from_nodes(nodes: &[Value]) -> Vec<Entry> {
    let mut out = Vec::new();
    for n in nodes {
        let created = time(&n["metadata"]["creationTimestamp"]);
        for c in list(&n["status"]["conditions"]) {
            let Some(at) = time(&c["lastTransitionTime"]) else { continue };
            let (kind, status) = (s(&c["type"]), s(&c["status"]));
            let what = match (kind, status) {
                ("Ready", "True") => {
                    // The first time is the node joining.
                    if created.is_some_and(|c| at.duration_since(c).as_secs() < 300) {
                        continue;
                    }
                    What::Info
                }
                ("Ready", _) | (_, "True") => What::Warning,
                _ => continue,
            };
            let text = if kind == "Ready" && status == "True" {
                "Ready again".to_string()
            } else if kind == "Ready" {
                format!("not Ready: {}", one_line(s(&c["message"])))
            } else {
                format!("{kind}: {}", one_line(s(&c["message"])))
            };
            out.push(Entry::new(at, what, id("Node", n), text, ""));
        }
    }
    out
}

/// Syncs kept in the status of an Argo CD or Flux object.
pub fn from_gitops(kind: gitops::Kind, o: &Value) -> Vec<Entry> {
    let target = id(kind.name(), o);
    let history = list(&o["status"]["history"]);
    let by = kind.tool();
    let mut out: Vec<Entry> = match kind {
        gitops::Kind::Application => history
            .filter_map(|h| {
                let user = s(&h["initiatedBy"]["username"]);
                let by = if user.is_empty() { by.to_string() } else { format!("{by} ({user})") };
                let text = format!("synced to {}", gitops::revision_of(h));
                Some(Entry::new(time(&h["deployedAt"])?, What::Change, target.clone(), text, by))
            })
            .collect(),
        gitops::Kind::Kustomization => {
            // One entry for each digest, changed at every reconcile: `firstReconciled`
            // is when it was applied, the status is of the last time.
            let revision = |h: &Value| gitops::short_revision(s(&h["metadata"]["revision"]));
            let mut out = Vec::new();
            for h in list(&o["status"]["history"]) {
                let (first, last) = (time(&h["firstReconciled"]), time(&h["lastReconciled"]));
                let status = s(&h["lastReconciledStatus"]);
                let mut add = |at: Option<Timestamp>, what, text| {
                    out.extend(at.map(|at| Entry::new(at, what, target.clone(), text, by)));
                };
                let ok = status == "ReconciliationSucceeded";
                add(first, What::Change, format!("{} {}", if ok { "applied" } else { "tried" }, revision(h)));
                if !ok {
                    add(last.or(first), What::Warning, format!("{status} {}", revision(h)));
                }
                // Another one was in use in between: it came back when that one was last seen.
                let later = list(&o["status"]["history"])
                    .filter_map(|x| time(&x["lastReconciled"]))
                    .filter(|x| Some(*x) > first && Some(*x) < last)
                    .max();
                add(later, What::Change, format!("back to {}, about this time", revision(h)));
            }
            out
        }
        gitops::Kind::HelmRelease => history
            .filter_map(|h| {
                let bad = s(&h["status"]) == "failed";
                let text = format!(
                    "{} {} {}, revision {}: {}",
                    s(&h["action"]),
                    s(&h["chartName"]),
                    s(&h["chartVersion"]),
                    h["version"],
                    s(&h["status"])
                );
                Some(Entry::new(
                    time(&h["lastDeployed"])?,
                    if bad { What::Warning } else { What::Change },
                    target.clone(),
                    text.trim(),
                    by,
                ))
            })
            .collect(),
    };
    let op = &o["status"]["operationState"];
    if matches!(s(&op["phase"]), "Failed" | "Error")
        && let Some(at) = time(&op["finishedAt"])
    {
        out.push(Entry::new(at, What::Warning, target, format!("sync failed: {}", one_line(s(&op["message"]))), by));
    }
    out
}

/// A revision of a Helm release.
pub fn from_release(r: &helm::Release) -> Option<Entry> {
    let text = format!(
        "revision {}: {} {}, {} ({})",
        r.revision,
        r.chart,
        r.chart_version,
        r.status,
        one_line(&r.description)
    );
    let what = if r.status == "failed" { What::Warning } else { What::Change };
    let mut e = Entry::new(r.updated?, what, object("HelmRelease.helm", &r.namespace, &r.name), text, "Helm");
    e.revision = (r.revision > 1).then_some((r.revision - 1, r.revision));
    e.release = Some(r.revision);
    Some(e)
}

/// The Kind shown for a Helm release, which is not an object of its own.
pub const RELEASE: &str = "HelmRelease.helm";

/// A name as it was before [`encode`] put it in a path.
fn decoded(name: &str) -> String {
    let mut parts = name.split('%');
    let mut out = parts.next().unwrap_or_default().as_bytes().to_vec();
    for p in parts {
        match p.get(..2).and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(b) => {
                out.push(b);
                out.extend(&p.as_bytes()[2..]);
            }
            None => {
                out.push(b'%');
                out.extend(p.as_bytes());
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Changes made from podlight in this context, from its own history: its API
/// requests (`deployments shop/web`, with the path in the detail), `kubectl edit`
/// and what Helm did to a release. Other commands name their objects in too many
/// ways; what they changed shows by its managed fields. `kinds` gives the Kind of
/// a (group, plural).
pub fn from_history(entries: &[history::Entry], context: &str, kinds: &HashMap<(&str, &str), &str>) -> Vec<Entry> {
    let named = |group: &str, plural: &str| kind_in(group, kinds.get(&(group, plural)).copied().unwrap_or(plural));
    entries
        .iter()
        .filter(|e| e.kind == history::Kind::Write && e.context == context)
        .filter_map(|e| {
            let (resource, name) = e.target.split_once(' ')?;
            let words: Vec<&str> = e.detail.split_whitespace().collect();
            let request = words.get(1).filter(|p| {
                matches!(words[0], "PATCH" | "POST" | "PUT" | "DELETE")
                    && (p.starts_with("/api/") || p.starts_with("/apis/"))
            });
            let o = if let Some(path) = request {
                let group = path.strip_prefix("/apis/").and_then(|p| p.split('/').next()).unwrap_or_default();
                let (ns, name) = match name.split_once('/') {
                    Some(x) => x,
                    // A create names only the namespace.
                    None if e.verb.starts_with("create") && resource != "namespaces" => (name, ""),
                    None => ("", name),
                };
                object(&named(group, resource), &decoded(ns), &decoded(name))
            } else {
                let ns = words.iter().position(|w| matches!(*w, "-n" | "--namespace")).and_then(|i| words.get(i + 1));
                let ns = ns.copied().unwrap_or_default();
                match e.verb.as_str() {
                    "edit" => {
                        let (plural, group) = resource.split_once('.').unwrap_or((resource, ""));
                        object(&named(group, plural), ns, name)
                    }
                    "helm install" | "helm upgrade" | "helm rollback" | "helm uninstall" if !ns.is_empty() => {
                        // Values of flags are words too; the release comes after `--`.
                        let after = words.iter().position(|w| *w == "--").and_then(|i| words.get(i + 1));
                        object(RELEASE, ns, after.copied().unwrap_or(resource))
                    }
                    _ => return None,
                }
            };
            let failed = if e.result == "ok" { String::new() } else { format!(" ({})", one_line(&e.result)) };
            Some(Entry::new(e.at, What::Change, o, format!("{}{failed}", e.verb), "podlight (you)"))
        })
        .collect()
}

// ----- putting it together -----

/// A pod's workload by its name, for pods that are gone: `web-5d9f8c7b6-abcde`
/// is of `web-5d9f8c7b6`, `db-0` of `db`.
fn made_by(pod: &str) -> Option<&str> {
    let (base, tail) = pod.rsplit_once('-')?;
    let generated = tail.len() == 5 && tail.chars().all(|c| "bcdfghjklmnpqrstvwxz2456789".contains(c));
    (generated || (!tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()))).then_some(base)
}

/// What a timeline of one object is about.
#[derive(Debug, Default)]
pub struct Scope {
    pub all: BTreeSet<Object>,
    /// The object asked about and what it made: the pods of these belong to it
    /// when they are gone too, and not those of what is above it.
    pub below: BTreeSet<Object>,
}

/// The rows about the objects of `only` (`None`: all), within the window,
/// newest first: (rows, how many older ones were left out).
pub fn assemble(mut all: Vec<Entry>, only: Option<&Scope>, since: Timestamp, now: Timestamp) -> (Vec<Entry>, usize) {
    all.retain(|e| e.at >= since && e.at <= now + SignedDuration::from_mins(5));
    // A change made from podlight is in its history too, with what was done:
    // one row, with the fields. The request of a create has no name: it gets the
    // one of the object made then.
    let mine: Vec<usize> = (0..all.len()).filter(|&i| all[i].by.starts_with("podlight (you)")).collect();
    let mut gone = BTreeSet::new();
    for i in mine {
        let same = |j: &usize| {
            let e = &all[*j];
            let (kind, ns, name) = &all[i].object;
            // A refused one made nothing.
            let made = name.is_empty()
                && !all[i].text.contains(" (")
                && e.object.0 == *kind
                && e.object.1 == *ns
                && e.text.starts_with("created");
            *j != i
                && !gone.contains(j)
                && (e.object == all[i].object || made)
                && e.by.starts_with("podlight")
                && !e.by.starts_with("podlight (you)")
                && e.at.duration_since(all[i].at).as_secs().abs() <= 2
        };
        if let Some(j) = (0..all.len()).find(same) {
            gone.insert(j);
            all[i].object = all[j].object.clone();
            let fields = all[j].text.split_once("; ").map(|(_, f)| format!("; {f}")).unwrap_or_default();
            all[i].text.push_str(&fields);
        }
    }
    let mut i = 0;
    all.retain(|_| {
        i += 1;
        !gone.contains(&(i - 1))
    });
    if let Some(only) = only {
        all.retain(|e| {
            let (kind, ns, name) = &e.object;
            only.all.contains(&e.object)
                || (kind == "Pod"
                    && made_by(name).is_some_and(|w| {
                        ["ReplicaSet", "StatefulSet", "DaemonSet", "Job"]
                            .iter()
                            .any(|k| only.below.contains(&object(k, ns, w)))
                    }))
        });
    }
    all.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.object.cmp(&b.object)).then_with(|| a.text.cmp(&b.text)));
    all.dedup();
    let left_out = all.len().saturating_sub(MAX_ROWS);
    all.truncate(MAX_ROWS);
    (all, left_out)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    /// `None`: all namespaces.
    pub namespace: Option<String>,
    /// Only this object and what belongs to it.
    pub object: Option<Object>,
    pub window: SignedDuration,
}

impl Query {
    pub fn title(&self) -> String {
        let span = crate::rightsize::fmt_span(self.window);
        match &self.object {
            Some((kind, ns, name)) if ns.is_empty() => format!("Timeline({kind} {name}, {span})"),
            Some((kind, ns, name)) => format!("Timeline({kind} {ns}/{name}, {span})"),
            None => format!("Timeline({}, {span})", self.namespace.as_deref().unwrap_or("all")),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub title: String,
    pub entries: Vec<Entry>,
    /// What each source can and cannot tell, for the box above.
    pub notes: Vec<String>,
}

impl Report {
    pub fn to_table(&self, keep: Option<What>) -> TableData {
        let names = ["TIME", "WHAT", "OBJECT", "TEXT", "BY"];
        let day = |t: Timestamp| history::local(t, "%Y-%m-%d");
        let today = day(Timestamp::now());
        let rows = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| keep.is_none_or(|k| e.what == k))
            .map(|(i, e)| {
                let fmt = if day(e.at) == today { "%H:%M:%S" } else { "%m-%d %H:%M:%S" };
                let (kind, ns, name) = &e.object;
                let at = if ns.is_empty() { String::new() } else { format!("{ns}/") };
                let kind = if kind == RELEASE { "Helm release" } else { kind };
                let cells = vec![
                    history::local(e.at, fmt),
                    e.what.name().into(),
                    format!("{kind} {at}{name}"),
                    e.text.clone(),
                    e.by.clone(),
                ];
                Row { name: i.to_string(), cells, created: Some(e.at), ..Default::default() }
            })
            .collect();
        TableData { columns: names.map(|n| Column { name: n.into(), priority: 0 }).to_vec(), rows }
    }

    /// One line for each entry with its whole text, for MCP.
    pub fn to_lines(&self, keep: Option<What>, limit: usize) -> String {
        let kept: Vec<&Entry> = self.entries.iter().filter(|e| keep.is_none_or(|k| e.what == k)).collect();
        if kept.is_empty() {
            return "nothing in this window".into();
        }
        let line = |e: &&Entry| {
            let (kind, ns, name) = &e.object;
            let at = if ns.is_empty() { String::new() } else { format!("{ns}/") };
            let kind = if kind == RELEASE { "Helm release" } else { kind };
            let by = if e.by.is_empty() { String::new() } else { format!(" [by {}]", e.by) };
            format!("{}  {:<7}  {kind} {at}{name}: {}{by}", history::local_time(e.at), e.what.name(), e.text)
        };
        let mut out: Vec<String> = kept.iter().take(limit).map(line).collect();
        if kept.len() > limit {
            out.push(format!(
                "... {} older rows not shown: use a shorter window, one object or only",
                kept.len() - limit
            ));
        }
        out.join("\n")
    }

    /// The entry behind a row of [`Self::to_table`].
    pub fn entry(&self, row: &Row) -> Option<&Entry> {
        self.entries.get(row.name.parse::<usize>().ok()?)
    }
}

// ----- fetching -----

/// (group, version, plural, Kind) whose managed fields are read; the version is
/// empty where it has to be found, for kinds that may not be installed.
const KINDS: [(&str, &str, &str, &str); 20] = [
    ("", "v1", "services", "Service"),
    ("", "v1", "configmaps", "ConfigMap"),
    ("", "v1", "secrets", "Secret"),
    ("", "v1", "persistentvolumeclaims", "PersistentVolumeClaim"),
    ("", "v1", "serviceaccounts", "ServiceAccount"),
    ("apps", "v1", "deployments", "Deployment"),
    ("apps", "v1", "statefulsets", "StatefulSet"),
    ("apps", "v1", "daemonsets", "DaemonSet"),
    ("batch", "v1", "cronjobs", "CronJob"),
    ("batch", "v1", "jobs", "Job"),
    ("networking.k8s.io", "v1", "ingresses", "Ingress"),
    ("networking.k8s.io", "v1", "networkpolicies", "NetworkPolicy"),
    ("autoscaling", "v2", "horizontalpodautoscalers", "HorizontalPodAutoscaler"),
    ("policy", "v1", "poddisruptionbudgets", "PodDisruptionBudget"),
    ("rbac.authorization.k8s.io", "v1", "roles", "Role"),
    ("rbac.authorization.k8s.io", "v1", "rolebindings", "RoleBinding"),
    ("gateway.networking.k8s.io", "", "gateways", "Gateway"),
    ("gateway.networking.k8s.io", "", "httproutes", "HTTPRoute"),
    ("keda.sh", "", "scaledobjects", "ScaledObject"),
    ("cert-manager.io", "", "certificates", "Certificate"),
];

fn path(group: &str, version: &str, ns: Option<&str>, plural: &str) -> String {
    let base = if group.is_empty() { format!("/api/{version}") } else { format!("/apis/{group}/{version}") };
    let ns = ns.map(|n| format!("/namespaces/{}", encode(n))).unwrap_or_default();
    format!("{base}{ns}/{plural}")
}

async fn items(kube: &Kube, path: &str, meta_only: bool) -> Result<Vec<Value>, String> {
    let got = if meta_only { kube.get_meta_list(path).await } else { kube.get_value(path).await };
    let mut v = got.map_err(short_error)?;
    Ok(match v["items"].take() {
        Value::Array(a) => a,
        _ => Vec::new(),
    })
}

/// The objects of a workload or pod: itself, what it owns or is owned by, what
/// its pods use, their nodes, and the release or GitOps object it comes from.
/// `template` is the pod spec it makes pods from, as it may have none now.
fn related(
    target: &Object,
    template: Option<&Value>,
    metas: &[(&str, Value)],
    sets: &[Value],
    pods: &[Value],
) -> Scope {
    let mut out = BTreeSet::from([target.clone()]);
    let ns = target.1.as_str();
    let own = |o: &Value, kind: &str| id(kind, o);
    let above = |o: &Value| owner(o).map(|(k, n)| object(&k, ns, n));
    let metas_here = || metas.iter().filter(|(_, o)| s(&o["metadata"]["namespace"]) == ns);
    // Up: a pod's ReplicaSet and its Deployment.
    let find_owner = |t: &Object| -> Option<Object> {
        let o = if t.0 == "Pod" {
            pods.iter().find(|p| own(p, "Pod") == *t)
        } else {
            sets.iter().find(|r| own(r, "ReplicaSet") == *t)
        };
        let o = o.or_else(|| metas_here().find(|(k, o)| own(o, k) == *t).map(|(_, o)| o));
        o.and_then(above)
    };
    let mut at = target.clone();
    while let Some(up) = find_owner(&at) {
        if !out.insert(up.clone()) {
            break;
        }
        at = up;
    }
    // Down, from the object asked about: its ReplicaSets, Jobs and pods.
    let mut below = BTreeSet::from([target.clone()]);
    for _ in 0..3 {
        let next: Vec<Object> = sets
            .iter()
            .map(|o| (o, "ReplicaSet"))
            .chain(pods.iter().map(|o| (o, "Pod")))
            .chain(metas_here().map(|(k, o)| (o, *k)))
            .filter(|(o, _)| above(o).is_some_and(|a| below.contains(&a)))
            .map(|(o, k)| own(o, k))
            .collect();
        below.extend(next);
    }
    let its_pods = pods.iter().filter(|p| below.contains(&own(p, "Pod"))).map(|p| &p["spec"]);
    for spec in its_pods.chain(template) {
        for kind in ["ConfigMap", "Secret", "PersistentVolumeClaim"] {
            out.extend(relations::pod_refs(spec, kind).into_iter().map(|(n, _)| object(kind, ns, &n)));
        }
        let node = s(&spec["nodeName"]);
        if !node.is_empty() {
            out.insert(object("Node", "", node));
        }
    }
    out.extend(below.iter().cloned());
    // An autoscaler has the name of its target in its spec, which is not read:
    // one of the same name is most often it.
    for (k, o) in metas_here().filter(|(k, _)| matches!(*k, "HorizontalPodAutoscaler" | "ScaledObject")) {
        let named = object(k, ns, s(&o["metadata"]["name"]));
        if out.iter().any(|x| x.2 == named.2 && matches!(x.0.as_str(), "Deployment" | "StatefulSet")) {
            out.insert(named);
        }
    }
    let mut from = Vec::new();
    for (k, o) in metas_here().filter(|(k, o)| out.contains(&own(o, k))) {
        let ann = &o["metadata"]["annotations"];
        if let Some(r) = ann["meta.helm.sh/release-name"].as_str() {
            from.push(object(RELEASE, ann["meta.helm.sh/release-namespace"].as_str().unwrap_or(ns), r));
        }
        let mut full = o.clone();
        full["kind"] = (*k).into();
        let group = KINDS.iter().find(|x| x.3 == *k).map_or("", |x| x.0);
        if let Some(m) = gitops::manager(group, &full) {
            from.push(object(m.kind.name(), m.namespace.as_deref().unwrap_or("*"), &m.name));
        }
    }
    out.extend(from);
    Scope { all: out, below }
}

/// The pod spec a workload makes its pods from; `None` for other kinds.
async fn pod_spec(kube: &Kube, target: &Object) -> Option<Result<Vec<Value>, String>> {
    let (kind, ns, name) = target;
    let at = match kind.as_str() {
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" => "/spec/template/spec",
        "CronJob" => "/spec/jobTemplate/spec/template/spec",
        _ => return None,
    };
    let plural = KINDS.iter().find(|k| k.3 == kind).map_or("replicasets", |k| k.2);
    let path = format!("{}/{}", path(group_of(kind), "v1", Some(ns), plural), encode(name));
    match kube.get_value(&path).await {
        Ok(o) => Some(Ok(o.pointer(at).cloned().into_iter().collect())),
        Err(kube::Error::Api(e)) if e.code == 404 => None,
        Err(e) => Some(Err(short_error(e))),
    }
}

/// Read every source and put it together.
/// `resources` are the discovered ones, for the Kinds of the changes made from podlight.
pub async fn run(kube: &Kube, resources: &[Resource], q: &Query) -> Result<Report> {
    let now = Timestamp::now();
    let since = now - q.window;
    // An object is looked for in its own namespace; a node in all.
    let ns = match &q.object {
        Some((_, ns, _)) if ns.is_empty() => None,
        Some((_, ns, _)) => Some(ns.clone()),
        None => q.namespace.clone(),
    };
    if ns.as_deref().is_some_and(|n| n.contains(',')) {
        bail!("a timeline is of one namespace, or of all");
    }
    let ns = ns.as_deref();
    let metas = join_all(KINDS.map(|(group, version, plural, kind)| async move {
        let version = if version.is_empty() {
            match gitops::served(kube, group, plural).await {
                Ok(Some(v)) => v,
                Ok(None) => return (kind, Ok(Vec::new())),
                Err(e) => return (kind, Err(e.to_string())),
            }
        } else {
            version.to_string()
        };
        (kind, items(kube, &path(group, &version, ns, plural), true).await)
    }));
    let (events, sets, controllers) = (
        path("", "v1", ns, "events"),
        path("apps", "v1", ns, "replicasets"),
        path("apps", "v1", ns, "controllerrevisions"),
    );
    let (pods, nodes) = (path("", "v1", ns, "pods"), path("", "v1", None, "nodes"));
    let git = join_all(gitops::KINDS.map(|k| async move {
        match gitops::served(kube, k.group(), k.plural()).await {
            // They live in namespaces of their own.
            Ok(Some(v)) => (k, items(kube, &path(k.group(), &v, None, k.plural()), false).await),
            Ok(None) => (k, Ok(Vec::new())),
            Err(e) => (k, Err(e.to_string())),
        }
    }));
    // Events about a node are in the namespace `default`.
    let node_events = format!("{}?fieldSelector=involvedObject.kind%3DNode", path("", "v1", Some("default"), "events"));
    let (metas, events, node_events, template, sets, controllers, pods, nodes, git) = futures::join!(
        metas,
        items(kube, &events, false),
        async {
            if ns.is_none_or(|n| n == "default") { Ok(Vec::new()) } else { items(kube, &node_events, false).await }
        },
        async {
            match &q.object {
                Some(o) => pod_spec(kube, o).await,
                None => None,
            }
        },
        items(kube, &sets, false),
        items(kube, &controllers, false),
        items(kube, &pods, false),
        items(kube, &nodes, false),
        git,
    );
    // Whether all objects of a Kind are known, by the name it is taken under.
    let mut known: BTreeSet<&str> = metas.iter().filter(|(_, r)| r.is_ok()).map(|(k, _)| *k).collect();
    known.extend(git.iter().filter(|(_, r)| r.is_ok()).map(|(k, _)| k.name()));
    known.extend([("Pod", &pods), ("Node", &nodes), ("ReplicaSet", &sets)].iter().filter(|x| x.1.is_ok()).map(|x| x.0));
    // What could not be read, by why.
    let mut failed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut take = |what: &str, r: Result<Vec<Value>, String>| {
        r.unwrap_or_else(|e| {
            // `roles is forbidden: User...` differs by kind only.
            let why = if e.contains("forbidden") { "forbidden".to_string() } else { e };
            failed.entry(why).or_default().push(what.to_string());
            Vec::new()
        })
    };
    let events = take("events", events);
    let node_events = take("events about nodes", node_events);
    let template = template.map(|r| take("the pod template", r)).unwrap_or_default();
    let (sets, controllers) = (take("ReplicaSets", sets), take("ControllerRevisions", controllers));
    let (pods, nodes) = (take("pods", pods), take("nodes", nodes));
    let mut objects: Vec<(&str, Value)> = Vec::new();
    for (kind, r) in metas {
        objects.extend(take(kind, r).into_iter().map(|o| (kind, o)));
    }
    let git: Vec<(gitops::Kind, Vec<Value>)> = git.into_iter().map(|(k, r)| (k, take(k.name(), r))).collect();

    let mut unread = false;
    let only = match &q.object {
        None => None,
        Some(target) => {
            let there = target.0 == "Node" && nodes.iter().any(|n| id("Node", n) == *target)
                || pods.iter().any(|p| id("Pod", p) == *target)
                || sets.iter().any(|r| id("ReplicaSet", r) == *target)
                || objects.iter().any(|(k, o)| id(k, o) == *target)
                || events.iter().any(|e| from_events(std::slice::from_ref(e)).iter().any(|e| e.object == *target));
            let in_git = || git.iter().any(|(k, list)| list.iter().any(|o| id(k.name(), o) == *target));
            if !there && !in_git() {
                unread = !known.contains(target.0.as_str());
            }
            if !there && !in_git() && !unread {
                return Err(anyhow!("{} {} was not found, and no event is about it", target.0, target.2));
            }
            let mut scope = related(target, template.first(), &objects, &sets, &pods);
            let set = &mut scope.all;
            // An Application's annotation has only its name.
            for (k, list) in &git {
                for o in list {
                    let full = id(k.name(), o);
                    if set.contains(&object(k.name(), "*", &full.2)) {
                        set.insert(full);
                    }
                }
            }
            if target.0 == "Node" {
                let here = |p: &&Value| s(&p["spec"]["nodeName"]) == target.2;
                set.extend(pods.iter().filter(here).map(|p| id("Pod", p)));
            }
            Some(scope)
        }
    };

    // Helm revisions: which ones from metadata, their chart from the newest few.
    let mut releases: Vec<(Timestamp, String, String, i64)> = objects
        .iter()
        .filter(|(k, o)| *k == "Secret" && o["metadata"]["labels"]["owner"] == "helm")
        .filter_map(|(_, o)| {
            let l = &o["metadata"]["labels"];
            let at = time(&o["metadata"]["creationTimestamp"]).filter(|t| *t >= since)?;
            Some((
                at,
                s(&o["metadata"]["namespace"]).to_string(),
                s(&l["name"]).to_string(),
                s(&l["version"]).parse().ok()?,
            ))
        })
        .filter(|(_, ns, name, _)| only.as_ref().is_none_or(|o| o.all.contains(&object(RELEASE, ns, name))))
        .collect();
    releases.sort_by_key(|r| std::cmp::Reverse(r.0));
    let more = releases.len().saturating_sub(HELM_READ);
    releases.truncate(HELM_READ);
    let read = join_all(releases.iter().map(|(_, ns, name, rev)| helm::revision(kube, ns, name, *rev))).await;

    let mut all = from_events(&events);
    let first_event = all.iter().map(|e| e.at).min();
    all.extend(from_revisions(&sets));
    all.extend(from_revisions(&controllers));
    all.extend(
        objects
            .iter()
            .filter(|(k, o)| !(*k == "Secret" && o["metadata"]["labels"]["owner"] == "helm"))
            .flat_map(|(k, o)| from_managed_fields(k, o)),
    );
    all.extend(from_pods(&pods));
    // A namespace's timeline has the nodes its pods are on.
    let used: BTreeSet<&str> = pods.iter().map(|p| s(&p["spec"]["nodeName"])).collect();
    let shown: Vec<Value> =
        nodes.into_iter().filter(|n| ns.is_none() || used.contains(s(&n["metadata"]["name"]))).collect();
    all.extend(from_nodes(&shown));
    all.extend(shown.iter().flat_map(|n| from_managed_fields("Node", n)));
    let nodes_here = from_events(&node_events);
    all.extend(nodes_here.into_iter().filter(|e| used.contains(e.object.2.as_str())));
    let lost = read.iter().filter(|r| r.is_err()).count();
    all.extend(read.iter().flatten().filter_map(from_release));
    let mut unsure_of: Vec<String> = Vec::new();
    for (k, list) in &git {
        for o in list {
            let here = ns.is_none_or(|n| s(&o["metadata"]["namespace"]) == n) || only.is_some();
            // A namespace of this name may be in another cluster.
            let mut shown = here;
            if !here && deploys_to(*k, o, ns) {
                let at = gitops::elsewhere(kube, *k, o).await;
                // Where the cluster is not known, shown and said so.
                let unsure = at.as_ref().is_some_and(|a| a.contains(gitops::UNSURE));
                if unsure {
                    unsure_of.push(s(&o["metadata"]["name"]).to_string());
                }
                shown = unsure || at.is_none();
            }
            if shown {
                all.extend(from_gitops(*k, o));
                all.extend(from_managed_fields(k.name(), o));
            }
        }
    }
    // The ones read here are known also when discovery failed.
    let kinds = KINDS
        .iter()
        .map(|k| ((k.0, k.2), k.3))
        .chain(gitops::KINDS.map(|k| ((k.group(), k.plural()), k.name())))
        .chain(resources.iter().map(|r| ((r.group.as_str(), r.plural.as_str()), r.kind.as_str())))
        .collect();
    let mine = from_history(&history::entries(Some(history::Kind::Write)), &kube.context, &kinds);
    all.extend(mine.into_iter().filter(|e| {
        ns.is_none_or(|n| e.object.1 == n || (e.object.0 == "Node" && used.contains(e.object.2.as_str())))
    }));

    let (entries, left_out) = assemble(all, only.as_ref(), since, now);
    let clock = |t: Timestamp| history::local(t, "%m-%d %H:%M");
    // What is missing comes first: a small terminal cuts the rest.
    let mut notes: Vec<String> =
        failed.into_iter().map(|(why, what)| format!("not read ({why}): {}", what.join(", "))).collect();
    if lost > 0 {
        notes.push(format!("not read: {lost} of the Helm revisions in this window"));
    }
    if unread && let Some((kind, ..)) = &q.object {
        notes.push(format!("not read: {kind}, so only events and changes made from podlight show for it"));
    }
    if !unsure_of.is_empty() {
        notes.push(format!(
            "not read: Argo CD's cluster Secrets, so these may deploy to another cluster: {}",
            unsure_of.join(", ")
        ));
    }
    notes.push(match first_event {
        Some(t) if t > since => format!("events since {} (the cluster keeps them about an hour)", clock(t)),
        Some(_) => "events: the whole window".into(),
        None => "events: none left (the cluster keeps them about an hour)".into(),
    });
    notes.push("changes: the last one by each writer of an object; an earlier one by the same writer, and deleted objects, are not known".into());
    if more > 0 {
        notes.push(format!("Helm: {more} older revisions in this window are not shown"));
    }
    if left_out > 0 {
        notes.push(format!("{left_out} older rows left out: a shorter window (-s) or one object shows them"));
    }
    Ok(Report { title: q.title(), entries, notes })
}

/// Whether an object deploys into namespace `ns`.
fn deploys_to(kind: gitops::Kind, o: &Value, ns: Option<&str>) -> bool {
    let to = match kind {
        gitops::Kind::Application => &o["spec"]["destination"]["namespace"],
        _ => &o["spec"]["targetNamespace"],
    };
    ns.is_some_and(|n| to == n)
}

/// What `=` compares for a row: the revision it made and the one before.
pub fn diff_of(e: &Entry) -> Option<revdiff::Request> {
    let (from, to) = e.revision?;
    let helm = e.object.0 == RELEASE;
    Some(revdiff::Request {
        kind: if helm { revdiff::Kind::Helm } else { revdiff::Kind::of(&e.object.0)? },
        ns: e.object.1.clone(),
        name: e.object.2.clone(),
        from: Some(from),
        to: Some(to),
        part: if helm { revdiff::Part::Values } else { revdiff::Part::Template },
        other: None,
    })
}

/// ctrl-k: the lists read, and the kubectl commands nearest to them.
pub fn explain(c: &Cmds, query: &Query) -> Vec<Item> {
    let ns = query.object.as_ref().map(|o| o.1.clone()).filter(|n| !n.is_empty()).or_else(|| query.namespace.clone());
    let nsf = ns.map_or(" -A".to_string(), |n| format!(" -n {}", q(&n)));
    vec![
        note("Put together by podlight from what the API server still has; nothing is recorded:"),
        c.kubectl(&format!("get events{nsf} --sort-by=.lastTimestamp")),
        c.kubectl(&format!("get replicasets,controllerrevisions,pods{nsf}")),
        note("the last change by each writer, from the managed fields (metadata only; never the values):"),
        c.kubectl(&format!("get deployments,statefulsets,configmaps,secrets,services{nsf} --show-managed-fields -o yaml")),
        note("Helm revisions, Argo CD and Flux history, node conditions, and podlight's own history (:history write):"),
        c.kubectl(&format!("get secrets{nsf} -l owner=helm")),
        c.kubectl("get applications.argoproj.io,kustomizations.kustomize.toolkit.fluxcd.io,helmreleases.helm.toolkit.fluxcd.io -A"),
        c.kubectl("describe nodes"),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const T0: &str = "2026-12-20T10:00:00Z";

    fn at(minutes: i64) -> Timestamp {
        T0.parse::<Timestamp>().unwrap() + SignedDuration::from_mins(minutes)
    }

    fn t(minutes: i64) -> Value {
        json!(at(minutes).to_string())
    }

    fn texts(e: &[Entry]) -> Vec<&str> {
        e.iter().map(|e| e.text.as_str()).collect()
    }

    #[test]
    fn events_and_their_repeats() {
        let e = from_events(&[json!({
            "involvedObject": { "kind": "Pod", "namespace": "shop", "name": "web-1" }, "type": "Warning", "reason": "BackOff",
            "message": "Back-off\n restarting", "count": 7, "firstTimestamp": t(0), "lastTimestamp": t(9), "source": { "component": "kubelet" },
        })]);
        assert_eq!((e[0].at, e[0].what, e[0].by.as_str()), (at(9), What::Warning, "kubelet"));
        let since = history::local(at(0), "%m-%d %H:%M");
        assert_eq!(e[0].text, format!("BackOff: Back-off restarting (×7 since {since})"));
    }

    #[test]
    fn revisions_and_their_images() {
        let rs = |name: &str, minutes: i64, rev: &str, history: Option<&str>, image: &str| {
            json!({
                "metadata": {
                    "name": name, "namespace": "shop", "creationTimestamp": t(minutes),
                    "annotations": { "deployment.kubernetes.io/revision": rev, "deployment.kubernetes.io/revision-history": history },
                    "ownerReferences": [{ "kind": "Deployment", "name": "web", "controller": true }],
                },
                "spec": { "template": { "spec": { "containers": [{ "name": "app", "image": image }] } } },
            })
        };
        let mut e =
            from_revisions(&[rs("b", 5, "2", None, "x:2"), rs("a", 0, "1", None, "x:1"), rs("c", 6, "3", None, "x:2")]);
        e.sort_by_key(|e| e.at);
        assert_eq!(
            texts(&e),
            ["revision 1: x:1", "revision 2: app x:1 → x:2", "revision 3: the same images, another template"]
        );
        assert_eq!((e[0].revision, e[1].revision), (None, Some((1, 2))));
        assert_eq!(e[0].object, object("Deployment", "shop", "web"));
        // Rolled back to the first: it is revision 3 now, and was made as 1.
        let mut e = from_revisions(&[rs("a", 0, "3", Some("1"), "x:1"), rs("b", 5, "2", None, "x:2")]);
        e.sort_by_key(|e| e.at);
        assert_eq!(texts(&e), ["revision 1: x:1", "revision 2: app x:1 → x:2"]);
        assert_eq!(e[1].revision, Some((3, 2)), "diffed by the numbers they have now");
        assert_eq!(diff_of(&e[1]).map(|d| (d.from, d.to)), Some((Some(3), Some(2))));
        // The next one came after the rollback, so from x:1 and not from x:2.
        let e = from_revisions(&[
            rs("a", 0, "3", Some("1"), "x:1"),
            rs("b", 5, "2", None, "x:2"),
            rs("c", 9, "4", None, "x:3"),
        ]);
        let last = e.iter().max_by_key(|e| e.at).unwrap();
        assert_eq!((last.text.as_str(), last.revision), ("revision 4: app x:1 → x:3", Some((3, 4))));
        let stateful = json!({
            "metadata": { "creationTimestamp": t(1), "namespace": "shop", "ownerReferences": [{ "kind": "StatefulSet", "name": "db", "controller": true }] },
            "revision": 4, "data": { "spec": { "template": { "spec": { "containers": [{ "name": "c", "image": "pg:1" }] } } } },
        });
        assert_eq!(texts(&from_revisions(&[stateful])), ["revision 4: pg:1"]);
    }

    fn managed(fields: Vec<Value>) -> Value {
        json!({ "metadata": { "name": "web", "namespace": "shop", "creationTimestamp": t(0), "managedFields": fields } })
    }

    #[test]
    fn who_changed_which_fields() {
        let image = json!({ "f:spec": { "f:template": { "f:spec": { "f:containers": { "k:{\"name\":\"app\"}": { ".": {}, "f:image": {} } } } } } });
        let o = managed(vec![
            json!({ "manager": "kubectl-create", "time": t(0), "fieldsV1": { "f:data": { ".": {}, "f:A": {}, "f:B": {}, "f:C": {}, "f:D": {}, "f:E": {} }, "f:metadata": { "f:labels": { "f:x": {} } } } }),
            json!({ "manager": "kubectl-set", "time": t(7), "fieldsV1": image }),
            json!({ "manager": "kube-controller-manager", "time": t(8), "fieldsV1": { "f:metadata": { "f:annotations": { "f:deployment.kubernetes.io/revision": {} } } } }),
            json!({ "manager": "kube-controller-manager", "subresource": "scale", "time": t(8), "fieldsV1": { "f:spec": { "f:replicas": {} } } }),
            json!({ "manager": "operator", "subresource": "status", "time": t(8), "fieldsV1": { "f:status": { "f:x": {} } } }),
            json!({ "manager": "operator", "time": t(8), "fieldsV1": { "f:status": { "f:x": {} } } }),
        ]);
        let e = from_managed_fields("Deployment", &o);
        assert_eq!(
            texts(&e),
            [
                "created; its fields: data, metadata.labels (6 fields)",
                "changed; its fields: spec.template.spec.containers[app].image",
                "changed; its fields: spec.replicas",
            ]
        );
        assert_eq!(e[2].by, "kube-controller-manager (scale)");
        let lock = managed(vec![
            json!({ "manager": "x", "time": t(3), "fieldsV1": { "f:metadata": { "f:annotations": { "f:control-plane.alpha.kubernetes.io/leader": {} } } } }),
        ]);
        assert!(from_managed_fields("ConfigMap", &lock).is_empty(), "a lease kept in a ConfigMap");
        let named = managed(vec![
            json!({ "manager": "x", "time": t(3), "fieldsV1": { "f:data": { "f:leader_election": {} } } }),
        ]);
        assert_eq!(texts(&from_managed_fields("ConfigMap", &named)), ["changed; its fields: data.leader_election"]);
    }

    #[test]
    fn secrets_show_key_names_only() {
        let mut o = managed(vec![
            json!({ "manager": "kubectl", "time": t(3), "fieldsV1": { "f:data": { "f:PASSWORD": {} } } }),
        ]);
        o["data"] = json!({ "PASSWORD": "aHVudGVyMg==" });
        let e = from_managed_fields("Secret", &o);
        assert_eq!(texts(&e), ["changed; its fields: data.PASSWORD"]);
    }

    #[test]
    fn containers_and_nodes() {
        let ended = |code: i64, reason: &str| json!({ "terminated": { "exitCode": code, "reason": reason, "finishedAt": t(4) } });
        let pod = json!({
            "metadata": { "name": "web-1", "namespace": "shop", "creationTimestamp": t(0) }, "spec": { "nodeName": "n1" },
            "status": { "containerStatuses": [{ "name": "app", "restartCount": 2, "lastState": ended(137, "OOMKilled"), "state": { "running": { "startedAt": t(5) } } }] },
        });
        let e = from_pods(&[pod]);
        assert_eq!(
            texts(&e),
            [
                "created, on node n1",
                "container app ended: OOMKilled, code 137, 2 restarts so far",
                "container app started again"
            ]
        );
        assert_eq!(e[1].what, What::Warning);
        let node = |ready: &str, since: i64| {
            json!({
                "metadata": { "name": "n1", "creationTimestamp": t(0) },
                "status": { "conditions": [
                    { "type": "Ready", "status": ready, "lastTransitionTime": t(since), "message": "m" },
                    { "type": "MemoryPressure", "status": "False", "lastTransitionTime": t(since) },
                ] },
            })
        };
        assert!(from_nodes(&[node("True", 1)]).is_empty(), "joining is not news");
        assert_eq!(texts(&from_nodes(&[node("True", 60)])), ["Ready again"]);
        assert_eq!(from_nodes(&[node("Unknown", 60)])[0].what, What::Warning);
    }

    #[test]
    fn syncs() {
        let o = json!({ "metadata": { "name": "shop", "namespace": "argocd" }, "status": {
            "history": [{ "deployedAt": t(1), "revision": "8088f4c0d970abb09e250248cc97e35623447cb5", "initiatedBy": { "username": "ann" } }],
            "operationState": { "phase": "Failed", "finishedAt": t(2), "message": "no" },
        } });
        let e = from_gitops(gitops::Kind::Application, &o);
        assert_eq!(texts(&e), ["synced to 8088f4c", "sync failed: no"]);
        assert_eq!((e[0].by.as_str(), e[1].what), ("Argo CD (ann)", What::Warning));
        let several = json!({ "status": { "history": [{ "deployedAt": t(1), "revision": "", "revisions": ["1.2.3", "main"] }] } });
        assert_eq!(texts(&from_gitops(gitops::Kind::Application, &several)), ["synced to 1.2.3 +1"]);
        let applied = |revision: &str, first: i64, last: i64, status: &str| json!({ "firstReconciled": t(first), "lastReconciled": t(last), "lastReconciledStatus": status, "metadata": { "revision": revision } });
        let flux = |history: Vec<Value>| {
            let o = json!({ "status": { "history": history } });
            from_gitops(gitops::Kind::Kustomization, &o).into_iter().map(|e| (e.at, e.text)).collect::<Vec<_>>()
        };
        // Failing now, though it was applied long ago.
        assert_eq!(
            flux(vec![applied("1", 0, 50, "HealthCheckFailed")]),
            [(at(0), "tried 1".into()), (at(50), "HealthCheckFailed 1".into())]
        );
        let back =
            flux(vec![applied("1", 0, 50, "ReconciliationSucceeded"), applied("2", 10, 30, "ReconciliationSucceeded")]);
        assert_eq!(
            back,
            [(at(0), "applied 1".into()), (at(30), "back to 1, about this time".into()), (at(10), "applied 2".into())]
        );
    }

    #[test]
    fn a_flux_revision_used_again_after_an_older_one() {
        let used = |revision: &str, first: i64, last: i64| json!({ "firstReconciled": t(first), "lastReconciled": t(last), "lastReconciledStatus": "ReconciliationSucceeded", "metadata": { "revision": revision } });
        let o = json!({ "status": { "history": [used("b", 10, 50), used("a", 0, 30)] } });
        let e = from_gitops(gitops::Kind::Kustomization, &o);
        assert_eq!(texts(&e), ["applied b", "back to b, about this time", "applied a"]);
        assert_eq!(e[1].at, at(30));
        // One after the other is no return.
        let o = json!({ "status": { "history": [used("b", 10, 50), used("a", 0, 9)] } });
        assert_eq!(texts(&from_gitops(gitops::Kind::Kustomization, &o)), ["applied b", "applied a"]);
    }

    fn entry(minutes: i64, what: What, o: Object, text: &str, by: &str) -> Entry {
        Entry::new(at(minutes), what, o, text, by)
    }

    #[test]
    fn order_window_and_one_row_for_my_changes() {
        let web = || object("Deployment", "shop", "web");
        let all = vec![
            entry(1, What::Info, web(), "old", ""),
            entry(10, What::Change, web(), "patch", "podlight (you)"),
            entry(10, What::Change, web(), "changed; its fields: spec.replicas", "podlight (scale)"),
            entry(5, What::Change, web(), "changed; its fields: spec.x", "podlight"),
            entry(20, What::Warning, object("Pod", "shop", "web-5d9f8c7b6-abcde"), "failed", ""),
            entry(99, What::Info, web(), "a clock far ahead", ""),
        ];
        let (e, left) = assemble(all, None, at(2), at(30));
        assert_eq!(texts(&e), ["failed", "patch; its fields: spec.replicas", "changed; its fields: spec.x"]);
        assert_eq!(left, 0);
        // The request that made a Job has no name; the Job has.
        let job = object("Job", "shop", "nightly-1");
        let made = vec![
            entry(10, What::Change, object("Job", "shop", ""), "create", "podlight (you)"),
            entry(10, What::Change, job.clone(), "created; its fields: spec.template", "podlight"),
        ];
        let scope = Scope { all: BTreeSet::from([job.clone()]), below: BTreeSet::new() };
        let (e, _) = assemble(made, Some(&scope), at(2), at(30));
        assert_eq!((texts(&e), &e[0].object), (vec!["create; its fields: spec.template"], &job));
        let refused = vec![
            entry(10, What::Change, object("Job", "shop", ""), "create (403 Forbidden)", "podlight (you)"),
            entry(10, What::Change, job.clone(), "created; its fields: spec.template", "podlight"),
        ];
        assert_eq!(assemble(refused, Some(&scope), at(2), at(30)).0[0].text, "created; its fields: spec.template");
        let many = (0..MAX_ROWS as i64 + 5).map(|i| entry(i, What::Info, web(), "x", "")).collect();
        let (e, left) = assemble(many, None, at(0), at(MAX_ROWS as i64 + 5));
        assert_eq!((e.len(), left, e[0].at), (MAX_ROWS, 5, at(MAX_ROWS as i64 + 4)));
    }

    #[test]
    fn what_belongs_to_an_object() {
        let owned = |name: &str, kind: &str, by: &str| json!({ "metadata": { "name": name, "namespace": "shop", "ownerReferences": [{ "apiVersion": "apps/v1", "kind": kind, "name": by, "controller": true }] } });
        let mut pod = owned("web-5d9f8c7b6-abcde", "ReplicaSet", "web-5d9f8c7b6");
        pod["spec"] = json!({ "nodeName": "n1", "containers": [{ "name": "c", "envFrom": [{ "configMapRef": { "name": "conf" } }] }] });
        let other = owned("api-5d9f8c7b6-abcde", "ReplicaSet", "api-5d9f8c7b6");
        let deploy = json!({ "metadata": { "name": "web", "namespace": "shop", "annotations": { "meta.helm.sh/release-name": "shop", "meta.helm.sh/release-namespace": "shop" } } });
        let sets = [owned("web-5d9f8c7b6", "Deployment", "web"), owned("api-5d9f8c7b6", "Deployment", "api")];
        let metas = [("Deployment", deploy)];
        let pods = [pod, other];
        let web = object("Deployment", "shop", "web");
        let scope = related(&web, None, &metas, &sets, &pods);
        let set = &scope.all;
        for o in [
            ("ReplicaSet", "shop", "web-5d9f8c7b6"),
            ("Pod", "shop", "web-5d9f8c7b6-abcde"),
            ("ConfigMap", "shop", "conf"),
            ("Node", "", "n1"),
            (RELEASE, "shop", "shop"),
        ] {
            assert!(set.contains(&object(o.0, o.1, o.2)), "{o:?} in {set:?}");
        }
        assert!(!set.iter().any(|o| o.2.starts_with("api")), "{set:?}");
        // From the pod, up to its Deployment; and a pod that is gone, by its name.
        let of_pod = related(&object("Pod", "shop", "web-5d9f8c7b6-abcde"), None, &metas, &sets, &pods);
        assert!(of_pod.all.contains(&web));
        let gone = |name: &str| entry(1, What::Warning, object("Pod", "shop", name), name, "");
        let (e, _) =
            assemble(vec![gone("web-5d9f8c7b6-zzzzz"), gone("api-5d9f8c7b6-zzzzz")], Some(&scope), at(0), at(5));
        assert_eq!(texts(&e), ["web-5d9f8c7b6-zzzzz"]);
        // The pods beside one are not of it.
        let (e, _) = assemble(vec![gone("web-5d9f8c7b6-zzzzz")], Some(&of_pod), at(0), at(5));
        assert!(e.is_empty(), "{e:?}");
        // With no pod now, what its template uses.
        let spec = json!({ "volumes": [{ "name": "v", "configMap": { "name": "conf" } }] });
        assert!(related(&web, Some(&spec), &metas, &[], &[]).all.contains(&object("ConfigMap", "shop", "conf")));
    }

    #[test]
    fn my_history() {
        let h = |target: &str, context: &str, kind| history::Entry {
            at: at(1),
            context: context.into(),
            kind,
            verb: "patch scale".into(),
            target: target.into(),
            detail: "PATCH /apis/apps/v1/namespaces/shop/deployments/web/scale".into(),
            result: "ok".into(),
        };
        let kinds = HashMap::from([(("apps", "deployments"), "Deployment")]);
        let all = [
            h("deployments shop/web", "prod", history::Kind::Write),
            h("deployments shop/web", "dev", history::Kind::Write),
            h("deployments shop/web", "prod", history::Kind::Read),
        ];
        let e = from_history(&all, "prod", &kinds);
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].object.clone(), e[0].text.as_str()), (object("Deployment", "shop", "web"), "patch scale"));
        let mut made = h("jobs shop", "prod", history::Kind::Write);
        made.verb = "create".into();
        made.detail = "POST /apis/batch/v1/namespaces/shop/jobs".into();
        assert_eq!(from_history(&[made], "prod", &kinds)[0].object, object("jobs.batch", "shop", ""));
        // Commands: kubectl edit and Helm, others are left out.
        let ran = |line: &str| {
            let cmd: Vec<String> = line.split(' ').map(str::to_string).collect();
            let (kind, verb, target) = history::classify_command(&cmd).unwrap();
            let e = history::Entry { verb, kind, detail: line.into(), ..h(&target, "prod", history::Kind::Write) };
            from_history(&[e], "prod", &kinds).pop().map(|e| e.object)
        };
        let web = object("Deployment", "shop", "web");
        assert_eq!(ran("kubectl --context prod edit deployments.apps -n shop -- web"), Some(web));
        let release = Some(object(RELEASE, "shop", "web"));
        assert_eq!(ran("helm --kube-context prod rollback web 3 -n shop"), release);
        let release = Some(object(RELEASE, "shop", "web"));
        assert_eq!(ran("helm --kube-context prod upgrade -n shop --version 1 -f v.yaml -- web a/b"), release);
        assert_eq!(ran("helm upgrade -n shop -- web /home/me/chart"), Some(object(RELEASE, "shop", "web")));
        let mut role = h("roles shop/system%3Areader", "prod", history::Kind::Write);
        role.detail = "DELETE /apis/rbac.authorization.k8s.io/v1/namespaces/shop/roles/system%3Areader".into();
        assert_eq!(from_history(&[role], "prod", &HashMap::new())[0].object.2, "system:reader");
        assert_eq!((decoded("a%"), decoded("a%zz"), decoded("%C3%A9")), ("a%".into(), "a%zz".into(), "é".into()));
        assert_eq!(ran("kubectl exec -it -n shop web-1 -- sh"), None);
    }

    #[test]
    fn kinds_of_one_name() {
        assert_eq!(kind_in("gateway.networking.k8s.io", "Gateway"), "Gateway");
        assert_eq!(kind_in("networking.istio.io", "Gateway"), "Gateway.networking.istio.io");
        assert_eq!(split_kind("Gateway.networking.istio.io"), ("networking.istio.io", "Gateway"));
        assert_eq!((split_kind("Deployment"), split_kind("Pod")), (("apps", "Deployment"), ("", "Pod")));
        let event = |version: Value| {
            let of = json!({ "kind": "Service", "apiVersion": version, "namespace": "shop", "name": "web" });
            from_events(&[json!({ "involvedObject": of, "lastTimestamp": t(1) })])[0].object.0.clone()
        };
        assert_eq!(event(json!("v1")), "Service");
        assert_eq!(event(json!("serving.knative.dev/v1")), "Service.serving.knative.dev");
        assert_eq!(event(Value::Null), "Service");
    }
}
