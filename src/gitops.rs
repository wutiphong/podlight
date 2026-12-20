//! Argo CD and Flux, read from their own objects (no CLI, server or login of
//! either): one list of Applications, Kustomizations and HelmReleases with
//! their sync and health, why one fails (through `why`), what one manages,
//! sync / refresh / suspend / resume as patches, and who manages an object
//! that is about to be changed by hand. Pure readers of the JSON, and a thin
//! fetch part.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use futures::future::join_all;
use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    explain::{Cmds, Item, note, q},
    k8s::{Column, Kube, Resource, Row, TableData, encode, short_error},
    why::{Finding, Severity, next},
};

/// How long the lookup for a warning may hold up a question.
const LOOKUP: Duration = Duration::from_secs(2);
/// How long an API group's version is kept.
const VERSION_TTL: Duration = Duration::from_secs(60);
/// Resources named one by one in a finding; the rest are counted.
const NAMED: usize = 20;

const ARGO_SYNC: &str = "argocd.argoproj.io/tracking-id";
const ARGO_REFRESH: &str = "argocd.argoproj.io/refresh";
const FLUX_REQUEST: &str = "reconcile.fluxcd.io/requestedAt";
/// The API server as Argo CD names the cluster it runs in.
const HERE: &str = "https://kubernetes.default.svc";
const KUSTOMIZE: &str = "kustomize.toolkit.fluxcd.io";
const HELM: &str = "helm.toolkit.fluxcd.io";
const SOURCE: &str = "source.toolkit.fluxcd.io";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Kind {
    Application,
    Kustomization,
    HelmRelease,
}

pub const KINDS: [Kind; 3] = [Kind::Application, Kind::Kustomization, Kind::HelmRelease];

impl Kind {
    /// From a resource's group and Kind: the names alone are used by others too.
    pub fn of(group: &str, kind: &str) -> Option<Kind> {
        KINDS.into_iter().find(|k| k.group() == group && k.name() == kind)
    }

    pub fn parse(s: &str) -> Option<Kind> {
        KINDS.into_iter().find(|k| k.name().eq_ignore_ascii_case(s) || k.plural() == s.to_ascii_lowercase())
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Application => "Application",
            Kind::Kustomization => "Kustomization",
            Kind::HelmRelease => "HelmRelease",
        }
    }

    pub fn group(self) -> &'static str {
        match self {
            Kind::Application => "argoproj.io",
            Kind::Kustomization => KUSTOMIZE,
            Kind::HelmRelease => HELM,
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            Kind::Application => "applications",
            Kind::Kustomization => "kustomizations",
            Kind::HelmRelease => "helmreleases",
        }
    }

    pub fn tool(self) -> &'static str {
        if self == Kind::Application { "Argo CD" } else { "Flux" }
    }

    /// `applications.argoproj.io`, for kubectl.
    pub fn resource(self) -> String {
        format!("{}.{}", self.plural(), self.group())
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn condition<'a>(o: &'a Value, kind: &str) -> Option<&'a Value> {
    list(&o["status"]["conditions"]).find(|c| c["type"] == kind)
}

/// The revision of an Application's sync, and how many more it has with several sources.
pub(crate) fn revision_of(sync: &Value) -> String {
    let revisions: Vec<&str> = list(&sync["revisions"]).map(s).collect();
    match revisions[..] {
        [] => short_revision(s(&sync["revision"])),
        [one] => short_revision(one),
        [first, ..] => format!("{} +{}", short_revision(first), revisions.len() - 1),
    }
}

/// A commit shortened, with what is in front of it kept: `main@sha1:abc...` →
/// `main@abc1234`; a chart version or tag as it is.
pub(crate) fn short_revision(r: &str) -> String {
    let (head, tail) = match r.rsplit_once('@') {
        Some((h, t)) => (format!("{h}@"), t),
        None => (String::new(), r),
    };
    let hash = tail.rsplit_once(':').map_or(tail, |(_, h)| h);
    if hash.len() >= 40 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
        format!("{head}{}", &hash[..7])
    } else {
        r.to_string()
    }
}

// ----- the list -----

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Suspended {
    /// Changes in Git are applied.
    No,
    Yes,
    /// Argo CD without automated sync: someone syncs by hand.
    Manual,
}

/// One object of either tool, as the list shows it.
#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub tool: &'static str,
    pub kind: Kind,
    pub namespace: String,
    pub name: String,
    pub sync: String,
    pub health: String,
    pub revision: String,
    pub suspended: Suspended,
    pub message: String,
    #[serde(skip)]
    pub created: Option<Timestamp>,
}

/// The status of a Flux object's Ready condition, unless it is about an older
/// spec. The condition says which: `status.observedGeneration` stays -1 until a
/// first success.
fn ready(o: &Value) -> Option<(&str, &Value)> {
    let c = condition(o, "Ready")?;
    let seen = c["observedGeneration"].as_i64();
    let now = o["metadata"]["generation"].as_i64().unwrap_or(0);
    seen.is_none_or(|s| s >= now).then(|| (s(&c["status"]), c))
}

/// The first error condition of an Application (`ComparisonError`, `SyncError`...).
fn error_condition(o: &Value) -> Option<&Value> {
    list(&o["status"]["conditions"]).find(|c| s(&c["type"]).ends_with("Error"))
}

/// The last sync failed, or failed and is being tried again (which Argo CD
/// calls Running).
fn sync_failed(o: &Value) -> bool {
    let op = &o["status"]["operationState"];
    match s(&op["phase"]) {
        "Failed" | "Error" => true,
        "Running" => op["retryCount"].as_i64().unwrap_or(0) > 0,
        _ => false,
    }
}

/// Whether an Application applies changes by itself.
fn automated(o: &Value) -> Suspended {
    match &o["spec"]["syncPolicy"]["automated"] {
        Value::Null => Suspended::Manual,
        a if a["enabled"] == false => Suspended::Yes,
        _ => Suspended::No,
    }
}

impl Entry {
    pub fn read(kind: Kind, o: &Value) -> Entry {
        let st = &o["status"];
        let meta = &o["metadata"];
        let or = |v: &str, d: &str| if v.is_empty() { d.to_string() } else { v.to_string() };
        let (sync, health, revision, suspended, message) = if kind == Kind::Application {
            let revision = revision_of(&st["sync"]);
            let message = if sync_failed(o) {
                s(&st["operationState"]["message"])
            } else if let Some(c) = error_condition(o) {
                s(&c["message"])
            } else {
                s(&st["health"]["message"])
            };
            let sync = or(s(&st["sync"]["status"]), "Unknown");
            (sync, or(s(&st["health"]["status"]), "Unknown"), revision, automated(o), message)
        } else {
            let ready = ready(o);
            let sync = match ready {
                None | Some(("Unknown", _)) if condition(o, "Ready").is_none() => "Unknown",
                Some(("True", _))
                    if st["lastAppliedRevision"].is_null()
                        || st["lastAppliedRevision"] == st["lastAttemptedRevision"] =>
                {
                    "Synced"
                }
                _ => "OutOfSync",
            };
            let health = match ready {
                Some(("True", _)) => "Healthy",
                Some(("False", _)) => "Degraded",
                _ => "Progressing",
            };
            let health = if condition(o, "Ready").is_none() { "Unknown" } else { health };
            let applied = s(&st["lastAppliedRevision"]);
            let chart = s(&st["history"][0]["chartVersion"]);
            let revision = [applied, chart, s(&st["lastAttemptedRevision"])].into_iter().find(|r| !r.is_empty());
            let message = match ready {
                Some(("True", _)) | None => "",
                Some((_, c)) => s(&c["message"]),
            };
            let suspended = if o["spec"]["suspend"] == true { Suspended::Yes } else { Suspended::No };
            (sync.into(), health.into(), revision.map(short_revision).unwrap_or_default(), suspended, message)
        };
        Entry {
            tool: kind.tool(),
            kind,
            namespace: s(&meta["namespace"]).into(),
            name: s(&meta["name"]).into(),
            sync,
            health,
            revision,
            suspended,
            message: one_line(message),
            created: s(&meta["creationTimestamp"]).parse().ok(),
        }
    }

    /// Failing first, then out of sync, then the rest.
    fn rank(&self) -> u8 {
        match (self.health.as_str(), self.sync.as_str()) {
            ("Degraded" | "Missing", _) => 0,
            _ if !self.message.is_empty() && self.health != "Progressing" => 0,
            (_, "OutOfSync") => 1,
            ("Progressing", _) => 2,
            _ => 3,
        }
    }
}

pub fn table(mut entries: Vec<Entry>, all: bool, now: Timestamp) -> TableData {
    entries.sort_by(|a, b| {
        a.rank()
            .cmp(&b.rank())
            .then_with(|| (&a.namespace, &a.name, a.kind.name()).cmp(&(&b.namespace, &b.name, b.kind.name())))
    });
    let mut names = vec!["TOOL", "KIND", "NAME", "SYNC", "HEALTH", "REVISION", "SUSPENDED", "AGE", "MESSAGE"];
    if all {
        names.insert(0, "NAMESPACE");
    }
    let rows = entries
        .into_iter()
        .map(|e| {
            let suspended = match e.suspended {
                Suspended::No => "",
                Suspended::Yes => "yes",
                Suspended::Manual => "manual",
            };
            let age =
                e.created.map(|c| crate::watch::human_duration(now.as_second() - c.as_second())).unwrap_or_default();
            let mut cells: Vec<String> =
                [e.tool, e.kind.name(), &e.name, &e.sync, &e.health, &e.revision, suspended, &age, &e.message]
                    .map(String::from)
                    .to_vec();
            if all {
                cells.insert(0, e.namespace.clone());
            }
            Row { name: e.name, namespace: Some(e.namespace), cells, created: e.created, ..Default::default() }
        })
        .collect();
    TableData { columns: names.into_iter().map(|n| Column { name: n.into(), priority: 0 }).collect(), rows }
}

// ----- what one manages -----

/// One resource an object manages.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Managed {
    pub group: String,
    pub kind: String,
    pub namespace: String,
    pub name: String,
    /// Empty where the tool does not say it per resource (Flux).
    pub sync: String,
    pub health: String,
    pub message: String,
}

impl Managed {
    fn label(&self) -> String {
        let ns = if self.namespace.is_empty() { String::new() } else { format!("{}/", self.namespace) };
        format!("{} {ns}{}", self.kind, self.name)
    }
}

/// The other cluster an object deploys to, if it is not this one. An
/// Application may name this one as it likes: [`elsewhere`] looks that up.
fn remote(kind: Kind, o: &Value) -> Option<String> {
    let spec = &o["spec"];
    if kind != Kind::Application {
        return (!spec["kubeConfig"].is_null()).then(|| "another cluster (spec.kubeConfig)".into());
    }
    let (server, name) = (s(&spec["destination"]["server"]), s(&spec["destination"]["name"]));
    let local = match (server, name) {
        ("", n) => matches!(n, "" | "in-cluster"),
        (srv, _) => srv.trim_end_matches('/') == HERE,
    };
    (!local).then(|| if server.is_empty() { name } else { server }.to_string())
}

/// The resources one manages, from its status (an older Flux does not say it
/// for a HelmRelease).
pub fn managed(kind: Kind, o: &Value) -> Vec<Managed> {
    match kind {
        Kind::Application => list(&o["status"]["resources"])
            .map(|r| Managed {
                group: s(&r["group"]).into(),
                kind: s(&r["kind"]).into(),
                namespace: s(&r["namespace"]).into(),
                name: s(&r["name"]).into(),
                sync: s(&r["status"]).into(),
                health: s(&r["health"]["status"]).into(),
                message: one_line(s(&r["health"]["message"])),
            })
            .collect(),
        // `NAMESPACE_NAME_GROUP_KIND`; a name may hold no `_`, but an RBAC
        // object's `:` is written `__`.
        Kind::Kustomization | Kind::HelmRelease => list(&o["status"]["inventory"]["entries"])
            .filter_map(|e| {
                let id = s(&e["id"]);
                let (rest, kind) = id.rsplit_once('_')?;
                let (rest, group) = rest.rsplit_once('_')?;
                let (namespace, name) = rest.split_once('_')?;
                Some(Managed {
                    group: group.into(),
                    kind: kind.into(),
                    namespace: namespace.into(),
                    name: name.replace("__", ":"),
                    sync: String::new(),
                    health: String::new(),
                    message: String::new(),
                })
            })
            .collect(),
    }
}

/// `remote`: the other cluster they are in, as a CLUSTER column; their rows
/// must not open objects of this one.
pub fn managed_table(items: &[Managed], remote: Option<&str>) -> TableData {
    let mut names = vec!["KIND", "NAMESPACE", "NAME", "SYNC", "HEALTH", "MESSAGE"];
    names.extend(remote.map(|_| "CLUSTER"));
    let dash = |v: &str| if v.is_empty() { "-".to_string() } else { v.to_string() };
    let rows = items
        .iter()
        .map(|m| Row {
            name: m.name.clone(),
            namespace: Some(m.namespace.clone()).filter(|n| !n.is_empty()),
            cells: vec![
                if m.group.is_empty() { m.kind.clone() } else { format!("{}.{}", m.kind, m.group) },
                m.namespace.clone(),
                m.name.clone(),
                dash(&m.sync),
                dash(&m.health),
                m.message.clone(),
            ]
            .into_iter()
            .chain(remote.map(str::to_string))
            .collect(),
            ..Default::default()
        })
        .collect();
    TableData { columns: names.into_iter().map(|n| Column { name: n.into(), priority: 0 }).collect(), rows }
}

/// The Helm release a HelmRelease installs, as (storage namespace, name).
pub fn release_of(o: &Value) -> (String, String) {
    let (meta, spec, st) = (&o["metadata"], &o["spec"], &o["status"]);
    let first = |v: &[&Value]| v.iter().map(|v| s(v)).find(|v| !v.is_empty()).unwrap_or_default().to_string();
    let ns = first(&[&st["storageNamespace"], &spec["storageNamespace"], &meta["namespace"]]);
    let target = s(&spec["targetNamespace"]);
    let name = match s(&st["history"][0]["name"]) {
        "" if !s(&spec["releaseName"]).is_empty() => s(&spec["releaseName"]).to_string(),
        "" if !target.is_empty() => format!("{target}-{}", s(&meta["name"])),
        "" => s(&meta["name"]).to_string(),
        n => n.to_string(),
    };
    (ns, name)
}

// ----- why one fails -----

/// A Flux object's source or dependency that is not ready: (what it is, message).
type NotReady = (String, String);

fn finding(object: &str, check: &'static str, severity: Severity, title: String, evidence: Vec<String>) -> Finding {
    Finding { object: object.into(), check, severity, title, evidence, next: None }
}

/// Up to [`NAMED`] lines, then how many more.
fn named(lines: Vec<String>) -> Vec<String> {
    let more = lines.len().saturating_sub(NAMED);
    let mut out: Vec<String> = lines.into_iter().take(NAMED).collect();
    if more > 0 {
        out.push(format!("and {more} more"));
    }
    out
}

/// Why an object fails, worst first; `blocked` are its Flux source and
/// dependencies that are not ready.
pub fn check(kind: Kind, o: &Value, blocked: &[NotReady]) -> Vec<Finding> {
    let e = Entry::read(kind, o);
    let target = format!("{}/{}", kind.name().to_ascii_lowercase(), e.name);
    let mut out = Vec::new();
    let mut push = |check, sev, title: String, ev: Vec<String>| out.push(finding(&target, check, sev, title, ev));
    let st = &o["status"];
    for (what, message) in blocked {
        push("blocked", Severity::Error, format!("{what} is not ready"), vec![message.clone()]);
    }
    if kind == Kind::Application {
        let op = &st["operationState"];
        if sync_failed(o) {
            let mut ev = vec![s(&op["message"]).to_string()];
            if let Some(t) = op["finishedAt"].as_str() {
                ev.push(format!("at {t}"));
            }
            let failed = list(&op["syncResult"]["resources"]).filter(|r| {
                matches!(s(&r["status"]), "SyncFailed") || matches!(s(&r["hookPhase"]), "Failed" | "Error")
            });
            ev.extend(named(
                failed
                    .map(|r| {
                        format!(
                            "{} {}/{}: {}",
                            s(&r["kind"]),
                            s(&r["namespace"]),
                            s(&r["name"]),
                            one_line(s(&r["message"]))
                        )
                    })
                    .collect(),
            ));
            let again = if s(&op["phase"]) == "Running" { ", and is being tried again" } else { "" };
            push("sync", Severity::Error, format!("the last sync failed{again}"), ev);
        } else if s(&op["phase"]) == "Running" {
            push("sync", Severity::Info, "a sync is running".into(), vec![s(&op["message"]).to_string()]);
        }
        for c in list(&st["conditions"]) {
            let t = s(&c["type"]);
            // The failed sync above, said again.
            if t == "SyncError" && sync_failed(o) {
                continue;
            }
            let sev = if t.ends_with("Error") { Severity::Error } else { Severity::Warn };
            push("condition", sev, t.to_string(), vec![s(&c["message"]).to_string()]);
        }
        let all = managed(kind, o);
        let sick: Vec<String> = all
            .iter()
            .filter(|m| matches!(m.health.as_str(), "Degraded" | "Missing" | "Progressing" | "Unknown"))
            .map(|m| format!("{}: {} {}", m.label(), m.health, m.message).trim_end().to_string())
            .collect();
        if !sick.is_empty() {
            let bad = all.iter().any(|m| matches!(m.health.as_str(), "Degraded" | "Missing"));
            let sev = if bad { Severity::Error } else { Severity::Warn };
            push("health", sev, format!("{} not healthy", count(sick.len(), "resource")), named(sick));
        } else if !matches!(e.health.as_str(), "Healthy" | "Suspended") {
            // Argo CD 3 keeps the health of each resource elsewhere by default.
            let sev = match e.health.as_str() {
                "Degraded" | "Missing" => Severity::Error,
                "Progressing" => Severity::Info,
                _ => Severity::Warn,
            };
            push("health", sev, format!("its health is {}", e.health), vec![s(&st["health"]["message"]).to_string()]);
        }
        let off: Vec<String> = all.iter().filter(|m| m.sync == "OutOfSync").map(Managed::label).collect();
        if !off.is_empty() {
            push("diff", Severity::Warn, format!("{} different from Git", count(off.len(), "resource")), named(off));
        } else if e.sync == "OutOfSync" {
            push("diff", Severity::Warn, "different from Git".into(), vec![]);
        }
    } else {
        for t in ["Stalled", "Ready"] {
            let Some(c) = condition(o, t) else { continue };
            let bad = if t == "Stalled" { c["status"] == "True" } else { c["status"] == "False" };
            // A dependency or source said above is the whole story.
            let told = matches!(s(&c["reason"]), "DependencyNotReady" | "SourceNotReady" | "ArtifactFailed");
            if bad && !(told && !blocked.is_empty()) {
                let ev = s(&c["message"]).lines().map(str::to_string).collect();
                push("condition", Severity::Error, format!("{t} is {}: {}", s(&c["status"]), s(&c["reason"])), ev);
            }
        }
        if e.health == "Progressing" {
            push("running", Severity::Info, "it is being worked on".into(), vec![e.message.clone()]);
        }
        let (applied, tried) = (s(&st["lastAppliedRevision"]), s(&st["lastAttemptedRevision"]));
        if !applied.is_empty() && !tried.is_empty() && applied != tried {
            push(
                "diff",
                Severity::Warn,
                "the newest revision is not applied".into(),
                vec![format!("applied: {}", short_revision(applied)), format!("tried:   {}", short_revision(tried))],
            );
        }
    }
    match e.suspended {
        Suspended::Yes => {
            let sev = if e.sync == "Synced" { Severity::Info } else { Severity::Warn };
            push("suspended", sev, "suspended: changes in Git are not applied".into(), vec![]);
            out.last_mut().expect("pushed").next =
                next("`z` in :gitops resumes it", "More… → Resume", "gitops_action with action resume");
        }
        Suspended::Manual if e.sync == "OutOfSync" => {
            push("suspended", Severity::Info, "automated sync is not set up: someone has to sync it".into(), vec![]);
            out.last_mut().expect("pushed").next =
                next("`s` in :gitops syncs it", "More… → Sync", "gitops_action with action sync");
        }
        _ => {}
    }
    for f in &mut out {
        f.evidence.retain(|l| !l.trim().is_empty());
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.severity));
    if out.is_empty() {
        let state = format!("Nothing wrong found: {}, {}", e.sync, e.health);
        out.push(finding(&target, "ok", Severity::Ok, state, vec![]));
    }
    out
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{} {}", if n == 1 { "" } else { "s" }, if n == 1 { "is" } else { "are" })
}

// ----- who manages an object -----

/// The object of a GitOps tool that manages another object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Manager {
    pub kind: Kind,
    /// Not known for an Application: its annotation has only the name.
    pub namespace: Option<String>,
    pub name: String,
}

impl Manager {
    pub fn label(&self) -> String {
        let ns = self.namespace.as_deref().map(|n| format!("{n}/")).unwrap_or_default();
        format!("{} {} {ns}{}", self.kind.tool(), self.kind.name(), self.name)
    }
}

/// Who manages this object, by what the tool wrote on it. Argo CD's
/// annotation counts only when it names this very object (others copy it), and
/// `app.kubernetes.io/instance` alone is no proof: charts set it too.
pub fn manager(group: &str, o: &Value) -> Option<Manager> {
    let meta = &o["metadata"];
    let (ann, labels) = (&meta["annotations"], &meta["labels"]);
    if let Some(id) = ann[ARGO_SYNC].as_str()
        && let Some((app, rest)) = id.split_once(':')
        && let Some((object, at)) = rest.rsplit_once('/').and_then(|(r, n)| Some((r.split_once(':')?, n)))
        && object.0 == format!("{group}/{}", s(&o["kind"]))
        && at == s(&meta["name"])
        // For an object without a namespace, the Application's own is written.
        && (meta["namespace"].is_null() || object.1 == s(&meta["namespace"]))
    {
        // `namespace_name` for an Application outside Argo CD's own namespace.
        let (namespace, name) = match app.split_once('_') {
            Some((ns, n)) => (Some(ns.to_string()), n),
            None => (None, app),
        };
        return Some(Manager { kind: Kind::Application, namespace, name: name.into() });
    }
    for (kind, group) in [(Kind::Kustomization, KUSTOMIZE), (Kind::HelmRelease, HELM)] {
        if ann[format!("{group}/reconcile")] == "disabled" {
            continue;
        }
        if let Some(name) = labels[format!("{group}/name")].as_str() {
            let namespace = labels[format!("{group}/namespace")].as_str().map(str::to_string);
            return Some(Manager { kind, namespace, name: name.into() });
        }
    }
    None
}

/// The server of the cluster Argo CD knows as `name`, from its cluster Secrets.
fn server_of(secrets: &Value, name: &str) -> Option<String> {
    use base64::Engine as _;
    let text = |v: &Value| {
        let raw = base64::engine::general_purpose::STANDARD.decode(s(v)).ok()?;
        String::from_utf8(raw).ok()
    };
    let found = list(&secrets["items"]).find(|x| text(&x["data"]["name"]).as_deref() == Some(name))?;
    text(&found["data"]["server"])
}

/// In what [`elsewhere`] says when it could not find out.
pub const UNSURE: &str = ", perhaps:";

/// The other cluster an object deploys to, if it is not this one. A cluster
/// named in an Application is looked up in Argo CD's cluster Secrets (only
/// their name and server); one that cannot be counts as another cluster.
pub async fn elsewhere(kube: &Kube, kind: Kind, o: &Value) -> Option<String> {
    let at = remote(kind, o)?;
    if kind != Kind::Application || !s(&o["spec"]["destination"]["server"]).is_empty() {
        return Some(at);
    }
    let ns = match s(&o["status"]["controllerNamespace"]) {
        "" => s(&o["metadata"]["namespace"]),
        n => n,
    };
    // The view reads again every few seconds; the answer does not change that fast.
    let key = format!("{ns}/{at}");
    let known = kube.clusters.lock().unwrap().get(&key).filter(|(t, _)| t.elapsed() < VERSION_TTL).cloned();
    if let Some((_, answer)) = known {
        return answer;
    }
    let path =
        format!("/api/v1/namespaces/{}/secrets?labelSelector=argocd.argoproj.io%2Fsecret-type%3Dcluster", encode(ns));
    let answer = match kube.get_value(&path).await {
        Ok(v) => match server_of(&v, &at) {
            Some(server) if server.trim_end_matches('/') == HERE => None,
            Some(server) => Some(format!("{at} ({server})")),
            None => Some(format!("{at} (not found in Argo CD's cluster Secrets)")),
        },
        Err(e) => Some(format!("{at}{UNSURE} Argo CD's cluster Secrets could not be read ({})", short_error(e))),
    };
    kube.clusters.lock().unwrap().insert(key, (Instant::now(), answer.clone()));
    answer
}

/// What becomes of a change made by hand, from the manager's own object
/// (`None`: it could not be read).
pub fn warning(m: &Manager, o: Option<&Value>) -> String {
    let then = match (m.kind, o) {
        (_, None) => "what Git says may come back".to_string(),
        (Kind::Application, Some(o)) => match automated(o) {
            Suspended::No if o["spec"]["syncPolicy"]["automated"]["selfHeal"] == true => {
                "what Git says comes back at once (self-heal is on)".into()
            }
            _ => "your change stays until the next sync".into(),
        },
        (_, Some(o)) if o["spec"]["suspend"] == true => "it is suspended: your change stays until it is resumed".into(),
        (Kind::Kustomization, Some(o)) => {
            format!("what Git says comes back at its next run (every {})", s(&o["spec"]["interval"]))
        }
        (Kind::HelmRelease, Some(o)) if o["spec"]["driftDetection"]["mode"] == "enabled" => {
            "what Git says comes back at its next run (drift detection is on)".into()
        }
        (Kind::HelmRelease, Some(_)) => "your change stays until its next upgrade".into(),
    };
    format!("Managed by {}: {then}.", m.label())
}

// ----- fetching -----

/// The version of each `group/plural` asked about, kept for a minute, shared by
/// the clones of one [`Kube`]; `None`: the cluster does not serve it.
pub type GroupCache = Arc<Mutex<HashMap<String, (Instant, Option<String>)>>>;

/// The version the cluster serves a resource in (the group's preferred one, when
/// it has the resource: a group's kinds do not all reach `v1` together), or
/// `None` when it does not serve it.
pub async fn served(kube: &Kube, group: &str, plural: &str) -> Result<Option<String>> {
    let key = format!("{group}/{plural}");
    let known = kube.groups.lock().unwrap().get(&key).filter(|(at, _)| at.elapsed() < VERSION_TTL).cloned();
    if let Some((_, v)) = known {
        return Ok(v);
    }
    let versions = match kube.get_value(&format!("/apis/{group}")).await {
        Ok(v) => {
            let preferred = s(&v["preferredVersion"]["version"]).to_string();
            let mut all: Vec<String> = list(&v["versions"]).map(|v| s(&v["version"]).to_string()).collect();
            all.sort_by_key(|v| *v != preferred);
            all
        }
        Err(kube::Error::Api(st)) if st.code == 404 => Vec::new(),
        Err(e) => bail!(short_error(e)),
    };
    let mut version = None;
    for v in versions {
        let found = kube.get_value(&format!("/apis/{group}/{v}")).await.map_err(|e| anyhow!(short_error(e)))?;
        if list(&found["resources"]).any(|r| r["name"] == plural) {
            version = Some(v);
            break;
        }
    }
    kube.groups.lock().unwrap().insert(key, (Instant::now(), version.clone()));
    Ok(version)
}

fn path(group: &str, version: &str, plural: &str, ns: Option<&str>, name: Option<&str>) -> String {
    let ns = ns.map(|n| format!("/namespaces/{}", encode(n))).unwrap_or_default();
    let name = name.map(|n| format!("/{}", encode(n))).unwrap_or_default();
    format!("/apis/{group}/{version}{ns}/{plural}{name}")
}

/// Every Application, Kustomization and HelmRelease of `ns` (`None`: all; a
/// set `a,b`), and what could not be listed.
pub async fn entries(kube: &Kube, ns: Option<&str>) -> Result<(Vec<Entry>, Vec<String>)> {
    let versions = join_all(KINDS.map(|k| served(kube, k.group(), k.plural()))).await;
    let mut wanted = Vec::new();
    let mut failed = Vec::new();
    for (kind, v) in KINDS.into_iter().zip(versions) {
        match v {
            Ok(Some(v)) => match ns {
                None => wanted.push((kind, path(kind.group(), &v, kind.plural(), None, None))),
                some => wanted.extend(
                    crate::k8s::namespaces(some)
                        .iter()
                        .map(|n| (kind, path(kind.group(), &v, kind.plural(), Some(n), None))),
                ),
            },
            Ok(None) => {}
            Err(e) => failed.push(format!("{}: {e}", kind.plural())),
        }
    }
    if wanted.is_empty() {
        match failed.first() {
            Some(e) => bail!("{e}"),
            None => bail!("Neither Argo CD nor Flux is installed in this cluster"),
        }
    }
    let lists = join_all(wanted.iter().map(|(_, p)| kube.get_value(p))).await;
    let mut out = Vec::new();
    let asked = lists.len();
    for ((kind, _), l) in wanted.iter().zip(lists) {
        match l {
            Ok(v) => out.extend(list(&v["items"]).map(|o| Entry::read(*kind, o))),
            // Installed for an instant ago, or its CRD is missing: nothing to list.
            Err(kube::Error::Api(st)) if st.code == 404 => {}
            Err(e) => failed.push(format!("{}: {}", kind.plural(), short_error(e))),
        }
    }
    if out.is_empty() && failed.len() >= asked {
        bail!("{}", failed.join("; "));
    }
    Ok((out, failed))
}

async fn object_path(kube: &Kube, kind: Kind, ns: &str, name: &str) -> Result<String> {
    if name.trim().is_empty() || ns.trim().is_empty() {
        bail!("a namespace and a name are needed");
    }
    let Some(v) = served(kube, kind.group(), kind.plural()).await? else {
        bail!("{} is not installed in this cluster", kind.tool());
    };
    Ok(path(kind.group(), &v, kind.plural(), Some(ns), Some(name)))
}

pub async fn get(kube: &Kube, kind: Kind, ns: &str, name: &str) -> Result<Value> {
    let p = object_path(kube, kind, ns, name).await?;
    kube.get_value(&p).await.map_err(|e| anyhow!(short_error(e)))
}

/// The sources a Flux object reads, as (kind, namespace, name).
fn sources(kind: Kind, o: &Value) -> Vec<(String, String, String)> {
    let spec = &o["spec"];
    let refs = match kind {
        Kind::Application => return Vec::new(),
        Kind::Kustomization => [&spec["sourceRef"], &Value::Null],
        Kind::HelmRelease => [&spec["chart"]["spec"]["sourceRef"], &spec["chartRef"]],
    };
    let own = s(&o["metadata"]["namespace"]);
    refs.into_iter()
        .filter(|r| !s(&r["name"]).is_empty())
        .map(|r| {
            let ns = Some(s(&r["namespace"])).filter(|n| !n.is_empty()).unwrap_or(own);
            (s(&r["kind"]).to_string(), ns.to_string(), s(&r["name"]).to_string())
        })
        .collect()
}

fn source_plural(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "GitRepository" => "gitrepositories",
        "OCIRepository" => "ocirepositories",
        "HelmRepository" => "helmrepositories",
        "HelmChart" => "helmcharts",
        "Bucket" => "buckets",
        "ExternalArtifact" => "externalartifacts",
        _ => return None,
    })
}

/// The Flux sources and dependencies of `o` that are not ready.
async fn blocked(kube: &Kube, kind: Kind, o: &Value) -> Vec<NotReady> {
    if kind == Kind::Application {
        return Vec::new();
    }
    let own = s(&o["metadata"]["namespace"]);
    let mut wanted: Vec<(String, Result<String, String>)> = Vec::new();
    // The chart Flux makes from a HelmRelease's repository: a wrong chart name fails there.
    let chart = s(&o["status"]["helmChart"]).split_once('/').map(|(ns, n)| ("HelmChart".into(), ns.into(), n.into()));
    for (k, ns, name) in sources(kind, o).into_iter().chain(chart) {
        let Some(plural) = source_plural(&k) else { continue };
        let Ok(Some(version)) = served(kube, SOURCE, plural).await else { continue };
        wanted.push((format!("{k} {ns}/{name}"), Ok(path(SOURCE, &version, plural, Some(&ns), Some(&name)))));
    }
    for d in list(&o["spec"]["dependsOn"]) {
        let ns = Some(s(&d["namespace"])).filter(|n| !n.is_empty()).unwrap_or(own);
        let p = object_path(kube, kind, ns, s(&d["name"])).await.map_err(|e| e.to_string());
        wanted.push((format!("{} {ns}/{} (dependsOn)", kind.name(), s(&d["name"])), p));
    }
    let read = join_all(wanted.into_iter().map(|(what, p)| async move {
        let p = match p {
            Ok(p) => p,
            Err(e) => return Some((what, e)),
        };
        match kube.get_value(&p).await {
            Ok(o) => match condition(&o, "Ready") {
                Some(c) if c["status"] == "True" => None,
                Some(c) => Some((what, s(&c["message"]).to_string())),
                // An OCI repository has no status: there is nothing to fetch ahead.
                None if o["spec"]["type"] == "oci" => None,
                None => Some((what, "it has not run yet".into())),
            },
            Err(kube::Error::Api(st)) if st.code == 404 => Some((what, "it does not exist".into())),
            // Not readable is not the same as not ready.
            Err(_) => None,
        }
    }))
    .await;
    read.into_iter().flatten().collect()
}

/// The findings for `why`.
pub async fn findings(kube: &Kube, kind: Kind, ns: &str, name: &str) -> Result<Vec<Finding>> {
    let o = get(kube, kind, ns, name).await?;
    let blocked = blocked(kube, kind, &o).await;
    Ok(check(kind, &o, &blocked))
}

/// Who manages these objects and what becomes of a change, as one text; `None`
/// when nobody does, or when it could not be found out in two seconds.
pub async fn managed_note(kube: &Kube, res: &Resource, targets: &[(Option<String>, String)]) -> Option<String> {
    let find = async {
        let objects =
            join_all(targets.iter().take(NAMED).map(|(ns, name)| kube.get_json(res, ns.as_deref(), name))).await;
        let managers: Vec<Manager> = objects.iter().flatten().filter_map(|o| manager(&res.group, o)).collect();
        let first = managers.first()?;
        let text = describe(kube, first).await;
        Some(match managers.len() {
            1 => text,
            n => format!("{n} of these are managed by GitOps. {text}"),
        })
    };
    tokio::time::timeout(LOOKUP, find).await.ok().flatten()
}

/// [`managed_note`] for a rollback to a ReplicaSet, which changes the
/// Deployment that owns it.
pub async fn rollback_note(kube: &Kube, replicasets: &Resource, ns: &str, rs: &str) -> Option<String> {
    let find = async {
        let o = kube.get_json(replicasets, Some(ns), rs).await.ok()?;
        let owner = list(&o["metadata"]["ownerReferences"]).find(|r| r["kind"] == "Deployment")?;
        let deployments = Resource { plural: "deployments".into(), kind: "Deployment".into(), ..replicasets.clone() };
        managed_note(kube, &deployments, &[(Some(ns.to_string()), s(&owner["name"]).to_string())]).await
    };
    tokio::time::timeout(LOOKUP, find).await.ok().flatten()
}

/// [`managed_note`] for one object already read.
pub async fn object_note(kube: &Kube, res: &Resource, o: &Value) -> Option<String> {
    let m = manager(&res.group, o)?;
    tokio::time::timeout(LOOKUP, describe(kube, &m)).await.ok()
}

async fn describe(kube: &Kube, m: &Manager) -> String {
    let o = match &m.namespace {
        Some(ns) => get(kube, m.kind, ns, &m.name).await.ok(),
        // Only the name is known: look for it everywhere.
        None => match served(kube, m.kind.group(), m.kind.plural()).await {
            Ok(Some(v)) => {
                let p = path(m.kind.group(), &v, m.kind.plural(), None, None);
                let found = kube.get_value(&format!("{p}?fieldSelector=metadata.name%3D{}", encode(&m.name))).await;
                found.ok().and_then(|v| v["items"].as_array().filter(|a| a.len() == 1).map(|a| a[0].clone()))
            }
            _ => None,
        },
    };
    warning(m, o.as_ref())
}

/// [`managed_note`] for a Helm release: the HelmRelease that installs it.
pub async fn release_note(kube: &Kube, ns: &str, name: &str) -> Option<String> {
    let find = async {
        let v = served(kube, HELM, "helmreleases").await.ok().flatten()?;
        let all = kube.get_value(&path(HELM, &v, "helmreleases", None, None)).await.ok()?;
        let here = |o: &&Value| remote(Kind::HelmRelease, o).is_none();
        let o = list(&all["items"]).filter(here).find(|o| release_of(o) == (ns.to_string(), name.to_string()))?;
        let namespace = Some(s(&o["metadata"]["namespace"]).to_string());
        let m = Manager { kind: Kind::HelmRelease, namespace, name: s(&o["metadata"]["name"]).into() };
        Some(warning(&m, Some(o)))
    };
    tokio::time::timeout(LOOKUP, find).await.ok().flatten()
}

// ----- actions -----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Sync,
    Refresh,
    Suspend,
    Resume,
}

impl Verb {
    /// As the web page and MCP name it.
    pub fn parse(s: &str) -> Option<Verb> {
        Some(match s {
            "sync" | "reconcile" => Verb::Sync,
            "refresh" => Verb::Refresh,
            "suspend" => Verb::Suspend,
            "resume" => Verb::Resume,
            _ => return None,
        })
    }
}

/// The merge patch for `verb`, or why it does not apply to the object as it is.
pub fn patch(kind: Kind, o: &Value, verb: Verb, now: Timestamp) -> Result<Value> {
    let version = &o["metadata"]["resourceVersion"];
    let argo = kind == Kind::Application;
    Ok(match verb {
        Verb::Sync if argo => {
            if !o["operation"].is_null() || o["status"]["operationState"]["phase"] == "Running" {
                bail!("an operation is running already");
            }
            let mut sync = json!({ "syncStrategy": { "hook": {} } });
            if let Some(opts) = o["spec"]["syncPolicy"]["syncOptions"].as_array() {
                sync["syncOptions"] = json!(opts);
            }
            // With the version read: refused if another operation started meanwhile.
            json!({
                "metadata": { "resourceVersion": version },
                "operation": { "initiatedBy": { "username": "podlight" }, "sync": sync },
            })
        }
        Verb::Sync if o["spec"]["suspend"] == true => bail!("it is suspended: resume it first"),
        Verb::Sync => json!({ "metadata": { "annotations": { FLUX_REQUEST: now.to_string() } } }),
        Verb::Refresh if argo => json!({ "metadata": { "annotations": { ARGO_REFRESH: "normal" } } }),
        Verb::Refresh => bail!("Flux has no refresh without applying: sync it"),
        Verb::Suspend | Verb::Resume if argo => {
            if automated(o) == Suspended::Manual {
                bail!("automated sync is not set up: there is nothing to suspend or resume");
            }
            json!({ "spec": { "syncPolicy": { "automated": { "enabled": verb == Verb::Resume } } } })
        }
        Verb::Suspend | Verb::Resume => json!({ "spec": { "suspend": verb == Verb::Suspend } }),
    })
}

/// What `verb` will do, for its confirm.
pub fn question(kind: Kind, o: &Value, verb: Verb) -> String {
    let e = Entry::read(kind, o);
    let what = format!("{} {}/{}", kind.name(), e.namespace, e.name);
    let mut out = match verb {
        Verb::Sync if kind == Kind::Application => format!("Sync {what}? What Git says is applied."),
        Verb::Sync => format!("Reconcile {what} now? Its source is fetched, then what it says is applied."),
        Verb::Refresh if e.suspended == Suspended::No => {
            format!("Compare {what} with Git again? Automated sync is on: a difference is then applied.")
        }
        Verb::Refresh => format!("Compare {what} with Git again? Nothing is applied."),
        Verb::Suspend => format!("Suspend {what}? Changes in Git are not applied until it is resumed."),
        Verb::Resume => format!("Resume {what}? What Git says now is applied."),
    };
    let prune = list(&o["status"]["resources"]).filter(|r| r["requiresPruning"] == true).count();
    if verb == Verb::Sync && prune > 0 {
        out.push_str(&format!(" {prune} no longer in Git stay: podlight does not prune."));
    }
    if matches!(verb, Verb::Sync | Verb::Resume) && kind == Kind::Kustomization && o["spec"]["prune"] == true {
        out.push_str(" What left Git is deleted (spec.prune).");
    }
    if matches!(verb, Verb::Suspend | Verb::Resume)
        && let Some(by) = owner(kind, o)
    {
        out.push_str(&format!(" It comes from {by}, which may undo this."));
    }
    out
}

/// What made this object, which may put its fields back: an ApplicationSet, or
/// another object of the tools.
fn owner(kind: Kind, o: &Value) -> Option<String> {
    let set = list(&o["metadata"]["ownerReferences"]).find(|r| r["controller"] == true);
    set.map(|r| format!("{} {}", s(&r["kind"]), s(&r["name"]))).or_else(|| manager(kind.group(), o).map(|m| m.label()))
}

/// Run `verb`; the message to show.
pub async fn act(kube: &Kube, kind: Kind, ns: &str, name: &str, verb: Verb) -> Result<String> {
    let o = get(kube, kind, ns, name).await?;
    let now = Timestamp::now();
    let body = patch(kind, &o, verb, now)?;
    let mut not_fetched = String::new();
    if verb == Verb::Sync && kind != Kind::Application {
        // The source first. One that may not be touched (a shared repository)
        // does not keep the object itself from being reconciled.
        for (k, sns, sname) in sources(kind, &o) {
            let Some(plural) = source_plural(&k) else { continue };
            let asked = match served(kube, SOURCE, plural).await {
                Ok(Some(v)) => {
                    let p = path(SOURCE, &v, plural, Some(&sns), Some(&sname));
                    kube.patch_value(&p, &body).await.map(drop).map_err(short_error)
                }
                Ok(None) => Err(format!("the cluster does not serve {plural}")),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = asked {
                not_fetched = format!("; {k} {sns}/{sname} was not fetched again: {e}");
            }
        }
    }
    let p = object_path(kube, kind, ns, name).await?;
    let after = kube.patch_value(&p, &body).await.map_err(|e| anyhow!(short_error(e)))?;
    let what = format!("{} {ns}/{name}", kind.name());
    Ok(match verb {
        Verb::Sync if kind == Kind::Application => format!("Sync of {what} started"),
        Verb::Sync => format!("Reconcile of {what} asked for{not_fetched}"),
        Verb::Refresh => format!("{what} is compared with Git again"),
        Verb::Suspend | Verb::Resume => {
            if kind == Kind::Application && (automated(&after) == Suspended::Yes) != (verb == Verb::Suspend) {
                bail!("this Argo CD does not know spec.syncPolicy.automated.enabled: nothing changed");
            }
            format!("{} {what}", if verb == Verb::Suspend { "Suspended" } else { "Resumed" })
        }
    })
}

// ----- explain -----

pub fn explain_list(c: &Cmds, ns: Option<&str>) -> Vec<Item> {
    let nsf = ns.map_or(" -A".to_string(), |n| format!(" -n {}", q(n)));
    let mut out =
        vec![note("The tools' own objects, read from the API server (neither tool's CLI or server is used):")];
    out.extend(KINDS.map(|k| c.kubectl(&format!("get {}{nsf} -o yaml", k.resource()))));
    out
}

/// The requests `why` makes for one of these objects.
pub fn explain_one(c: &Cmds, kind: Kind, ns: &str, name: &str) -> Vec<Item> {
    let mut out = vec![
        note("podlight reads its status:"),
        c.kubectl(&format!("get {} {} -n {} -o yaml", kind.resource(), q(name), q(ns))),
    ];
    if kind != Kind::Application {
        out.push(note("and the source and dependencies it names:"));
        out.push(
            c.kubectl(&format!("get gitrepositories,ocirepositories,helmrepositories,helmcharts,buckets -n {}", q(ns))),
        );
    }
    out
}

/// The kubectl command behind `verb`.
pub fn explain_action(c: &Cmds, kind: Kind, ns: &str, name: &str, verb: Verb) -> Vec<Item> {
    let (r, n, ns) = (kind.resource(), q(name), q(ns));
    let patch = |body: &str| c.kubectl(&format!("patch {r} {n} -n {ns} --type merge -p {}", q(body)));
    let annotate = |a: &str| c.kubectl(&format!("annotate {r} {n} -n {ns} --overwrite {a}"));
    match (verb, kind) {
        (Verb::Sync, Kind::Application) => vec![patch(r#"{"operation":{"sync":{"syncStrategy":{"hook":{}}}}}"#)],
        (Verb::Sync, _) => {
            vec![note("The same on its source first, then:"), annotate(&format!("{FLUX_REQUEST}=\"$(date +%s)\""))]
        }
        (Verb::Refresh, _) => vec![annotate(&format!("{ARGO_REFRESH}=normal"))],
        (v, Kind::Application) => {
            vec![patch(&format!(r#"{{"spec":{{"syncPolicy":{{"automated":{{"enabled":{}}}}}}}}}"#, v == Verb::Resume))]
        }
        (v, _) => vec![patch(&format!(r#"{{"spec":{{"suspend":{}}}}}"#, v == Verb::Suspend))],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "8088f4c0d970abb09e250248cc97e35623447cb5";

    fn app(status: Value, automated: Value) -> Value {
        json!({
            "kind": "Application",
            "metadata": { "name": "shop", "namespace": "argocd", "resourceVersion": "7", "creationTimestamp": "2026-12-20T10:00:00Z" },
            "spec": { "syncPolicy": { "automated": automated, "syncOptions": ["CreateNamespace=true"] } },
            "status": status,
        })
    }

    /// A Flux object with its Ready condition.
    fn flux(ready: &str, reason: &str, message: &str, more: Value) -> Value {
        let mut st = json!({ "observedGeneration": if ready == "True" { 2 } else { -1 }, "conditions": [
            { "type": "Ready", "status": ready, "reason": reason, "message": message, "observedGeneration": 2 }
        ] });
        for (k, v) in more.as_object().unwrap() {
            st[k] = v.clone();
        }
        json!({
            "metadata": { "name": "shop", "namespace": "web", "generation": 2 },
            "spec": { "interval": "5m", "prune": true, "sourceRef": { "kind": "GitRepository", "name": "repo" } },
            "status": st,
        })
    }

    fn states(kind: Kind, o: &Value) -> [String; 4] {
        let e = Entry::read(kind, o);
        [e.sync, e.health, e.revision, e.message]
    }

    /// An Application whose Deployment the API server refuses, still retried.
    fn refused() -> Value {
        app(
            json!({
                "sync": { "status": "OutOfSync", "revision": SHA }, "health": { "status": "Healthy" },
                "resources": [
                    { "kind": "Service", "name": "ui", "namespace": "shop", "status": "Synced" },
                    { "group": "apps", "kind": "Deployment", "name": "ui", "namespace": "shop", "status": "OutOfSync" },
                ],
                "operationState": {
                    "phase": "Running", "retryCount": 5, "message": "one or more synchronization tasks\ncompleted unsuccessfully",
                    "syncResult": { "resources": [
                        { "kind": "Service", "name": "ui", "namespace": "shop", "status": "Synced", "hookPhase": "Succeeded" },
                        { "kind": "Deployment", "name": "ui", "namespace": "shop", "hookPhase": "Failed", "message": "Invalid value: 99999" },
                    ] },
                },
            }),
            json!({}),
        )
    }

    #[test]
    fn applications_as_the_list_shows_them() {
        let good = app(
            json!({ "sync": { "status": "Synced", "revision": SHA }, "health": { "status": "Healthy" } }),
            json!({}),
        );
        assert_eq!(states(Kind::Application, &good), ["Synced", "Healthy", "8088f4c", ""]);
        let [sync, health, _, message] = states(Kind::Application, &refused());
        assert_eq!((sync.as_str(), health.as_str()), ("OutOfSync", "Healthy"));
        assert_eq!(message, "one or more synchronization tasks completed unsuccessfully");
        let nopath = app(
            json!({ "sync": { "status": "Unknown" }, "health": { "status": "Healthy" },
                "conditions": [{ "type": "OrphanedResourceWarning", "message": "w" }, { "type": "ComparisonError", "message": "app path does not exist" }] }),
            Value::Null,
        );
        assert_eq!(states(Kind::Application, &nopath)[3], "app path does not exist");
        assert_eq!(states(Kind::Application, &app(json!({}), Value::Null)), ["Unknown", "Unknown", "", ""]);
        let two = app(json!({ "sync": { "revisions": [SHA, "1.2.3"] } }), Value::Null);
        assert_eq!(states(Kind::Application, &two)[2], "8088f4c +1");
        // Failing first, whatever its health says.
        let t = table(
            vec![Entry::read(Kind::Application, &good), Entry::read(Kind::Application, &refused())],
            true,
            Timestamp::now(),
        );
        assert_eq!(t.rows[0].cells[4], "OutOfSync");
        assert_eq!(t.columns.len(), t.rows[0].cells.len());
        for (a, want) in [
            (json!({}), Suspended::No),
            (json!({ "enabled": true }), Suspended::No),
            (json!({ "enabled": false }), Suspended::Yes),
            (Value::Null, Suspended::Manual),
        ] {
            assert_eq!(automated(&app(json!({}), a)), want);
        }
    }

    #[test]
    fn flux_objects_as_the_list_shows_them() {
        let rev = format!("master@sha1:{SHA}");
        let done = json!({ "lastAppliedRevision": rev, "lastAttemptedRevision": rev });
        let ks = Kind::Kustomization;
        assert_eq!(
            states(ks, &flux("True", "ReconciliationSucceeded", "Applied", done)),
            ["Synced", "Healthy", "master@8088f4c", ""]
        );
        // status.observedGeneration is -1 here, and the failure is still about this spec.
        let failed = flux("False", "ArtifactFailed", "Source artifact not found", json!({}));
        assert_eq!(states(ks, &failed), ["OutOfSync", "Degraded", "", "Source artifact not found"]);
        assert_eq!(states(ks, &flux("Unknown", "Progressing", "Running", json!({})))[1], "Progressing");
        let mut older = flux("True", "ReconciliationSucceeded", "Applied", json!({}));
        older["metadata"]["generation"] = json!(3);
        assert_eq!(states(ks, &older)[..2], ["OutOfSync", "Progressing"], "the condition is about the spec before");
        let mut new = flux("True", "", "", json!({}));
        new["status"] = json!({});
        assert_eq!(states(ks, &new), ["Unknown", "Unknown", "", ""]);
        let release = flux(
            "True",
            "InstallSucceeded",
            "ok",
            json!({ "history": [{ "chartVersion": "6.17.0", "name": "shop" }] }),
        );
        assert_eq!(states(Kind::HelmRelease, &release), ["Synced", "Healthy", "6.17.0", ""]);
        let mut off = flux("True", "", "", json!({}));
        off["spec"]["suspend"] = json!(true);
        assert_eq!(Entry::read(ks, &off).suspended, Suspended::Yes);
    }

    fn checks(f: &[Finding]) -> Vec<(&'static str, Severity)> {
        f.iter().map(|f| (f.check, f.severity)).collect()
    }

    #[test]
    fn why_one_fails() {
        let f = check(Kind::Application, &refused(), &[]);
        assert_eq!(checks(&f), [("sync", Severity::Error), ("diff", Severity::Warn)]);
        assert!(f[0].title.contains("tried again"), "{}", f[0].title);
        assert!(f[0].evidence.contains(&"Deployment shop/ui: Invalid value: 99999".to_string()), "{:?}", f[0].evidence);
        assert_eq!(f[1].evidence, ["Deployment shop/ui"]);
        let good = app(json!({ "sync": { "status": "Synced" }, "health": { "status": "Healthy" } }), json!({}));
        assert_eq!(checks(&check(Kind::Application, &good, &[])), [("ok", Severity::Ok)]);
        // Argo CD 3 says only the Application's own health.
        let sick = app(
            json!({ "sync": { "status": "Synced" }, "health": { "status": "Degraded", "message": "m" } }),
            json!({}),
        );
        assert_eq!(checks(&check(Kind::Application, &sick, &[])), [("health", Severity::Error)]);
        let paused = app(
            json!({ "sync": { "status": "OutOfSync" }, "health": { "status": "Healthy" } }),
            json!({ "enabled": false }),
        );
        assert_eq!(
            checks(&check(Kind::Application, &paused, &[])),
            [("diff", Severity::Warn), ("suspended", Severity::Warn)]
        );
        let many: Vec<Value> = (0..25)
            .map(|i| json!({ "kind": "Pod", "name": format!("p{i}"), "health": { "status": "Degraded" } }))
            .collect();
        let f = check(
            Kind::Application,
            &app(json!({ "sync": { "status": "Synced" }, "resources": many }), json!({})),
            &[],
        );
        assert_eq!((f[0].check, f[0].evidence.len(), f[0].evidence[20].as_str()), ("health", 21, "and 5 more"));
        // Flux: the dependency is the story, not the condition that repeats it.
        let waits = flux("False", "DependencyNotReady", "dependency 'web/broken' is not ready", json!({}));
        let dep = ("Kustomization web/broken (dependsOn)".to_string(), "Source artifact not found".to_string());
        assert_eq!(checks(&check(Kind::Kustomization, &waits, &[dep])), [("blocked", Severity::Error)]);
        assert_eq!(checks(&check(Kind::Kustomization, &waits, &[])), [("condition", Severity::Error)]);
    }

    #[test]
    fn what_one_manages() {
        let m = managed(Kind::Application, &refused());
        assert_eq!((m.len(), m[1].label().as_str(), m[1].group.as_str()), (2, "Deployment shop/ui", "apps"));
        let ids = [
            "web_podinfo__Service",
            "web_podinfo_apps_Deployment",
            "_system__reader_rbac.authorization.k8s.io_ClusterRole",
        ];
        let entries: Vec<Value> = ids.iter().map(|id| json!({ "id": id, "v": "v1" })).collect();
        let m = managed(Kind::Kustomization, &flux("True", "", "", json!({ "inventory": { "entries": entries } })));
        let got: Vec<_> = m.iter().map(|m| [m.namespace.as_str(), &m.name, &m.group, &m.kind]).collect();
        assert_eq!(got[0], ["web", "podinfo", "", "Service"]);
        assert_eq!(got[1], ["web", "podinfo", "apps", "Deployment"]);
        assert_eq!(got[2], ["", "system:reader", "rbac.authorization.k8s.io", "ClusterRole"]);
    }

    #[test]
    fn who_manages_an_object() {
        let deploy = |ann: Value, labels: Value| json!({ "kind": "Deployment", "metadata": { "name": "web", "namespace": "shop", "annotations": ann, "labels": labels } });
        let by = |id: &str| manager("apps", &deploy(json!({ ARGO_SYNC: id }), Value::Null)).map(|m| m.label());
        assert_eq!(by("shop:apps/Deployment:shop/web").as_deref(), Some("Argo CD Application shop"));
        assert_eq!(by("team_shop:apps/Deployment:shop/web").as_deref(), Some("Argo CD Application team/shop"));
        assert_eq!(by("shop:apps/Deployment:shop/other"), None, "copied from another object");
        assert_eq!(by("shop:/Service:shop/web"), None);
        // Cluster-scoped: the Application's namespace is written, the object has none.
        let role = |id: &str| {
            let o =
                json!({ "kind": "ClusterRole", "metadata": { "name": "reader", "annotations": { ARGO_SYNC: id } } });
            manager("rbac.authorization.k8s.io", &o).map(|m| m.name)
        };
        assert_eq!(role("shop:rbac.authorization.k8s.io/ClusterRole:shop/reader").as_deref(), Some("shop"));
        assert_eq!(role("shop:rbac.authorization.k8s.io/ClusterRole:shop/other"), None);
        let chart = json!({ "app.kubernetes.io/instance": "shop" });
        assert_eq!(manager("apps", &deploy(Value::Null, chart)), None, "charts set it too");
        let flux =
            json!({ "kustomize.toolkit.fluxcd.io/name": "shop", "kustomize.toolkit.fluxcd.io/namespace": "web" });
        assert_eq!(manager("apps", &deploy(Value::Null, flux.clone())).unwrap().label(), "Flux Kustomization web/shop");
        let off = json!({ "kustomize.toolkit.fluxcd.io/reconcile": "disabled" });
        assert_eq!(manager("apps", &deploy(off, flux)), None);
    }

    #[test]
    fn what_becomes_of_a_change() {
        let m = |kind| Manager { kind, namespace: None, name: "shop".into() };
        let argo = |a: Value| warning(&m(Kind::Application), Some(&app(json!({}), a)));
        assert!(argo(json!({ "selfHeal": true })).contains("comes back at once"));
        assert!(argo(json!({})).contains("until the next sync"));
        assert!(argo(json!({ "selfHeal": true, "enabled": false })).contains("until the next sync"));
        let mut o = flux("True", "", "", json!({}));
        assert!(warning(&m(Kind::Kustomization), Some(&o)).contains("at its next run (every 5m)"));
        assert!(warning(&m(Kind::HelmRelease), Some(&o)).contains("until its next upgrade"));
        o["spec"]["suspend"] = json!(true);
        assert!(warning(&m(Kind::Kustomization), Some(&o)).contains("suspended"));
        assert!(warning(&m(Kind::Application), None).contains("may come back"));
    }

    #[test]
    fn patches() {
        let now = Timestamp::UNIX_EPOCH;
        let a = app(json!({}), json!({}));
        let p = patch(Kind::Application, &a, Verb::Sync, now).unwrap();
        assert_eq!(p["metadata"]["resourceVersion"], "7");
        assert_eq!(p["operation"]["sync"]["syncOptions"], json!(["CreateNamespace=true"]));
        assert!(p["operation"]["sync"]["prune"].is_null());
        assert!(patch(Kind::Application, &refused(), Verb::Sync, now).is_err(), "an operation runs");
        let p = patch(Kind::Application, &a, Verb::Suspend, now).unwrap();
        assert_eq!(p, json!({ "spec": { "syncPolicy": { "automated": { "enabled": false } } } }));
        assert!(patch(Kind::Application, &app(json!({}), Value::Null), Verb::Suspend, now).is_err());
        let mut k = flux("True", "", "", json!({}));
        assert!(
            patch(Kind::Kustomization, &k, Verb::Sync, now).unwrap()["metadata"]["annotations"][FLUX_REQUEST]
                .is_string()
        );
        assert!(patch(Kind::Kustomization, &k, Verb::Refresh, now).is_err());
        assert_eq!(patch(Kind::HelmRelease, &k, Verb::Resume, now).unwrap(), json!({ "spec": { "suspend": false } }));
        k["spec"]["suspend"] = json!(true);
        assert!(patch(Kind::Kustomization, &k, Verb::Sync, now).is_err());
        assert!(question(Kind::Kustomization, &k, Verb::Resume).contains("is deleted"));
        // Made by an ApplicationSet.
        let mut a = app(json!({ "resources": [{ "requiresPruning": true }] }), json!({}));
        a["metadata"]["ownerReferences"] = json!([{ "kind": "ApplicationSet", "name": "all", "controller": true }]);
        assert!(question(Kind::Application, &a, Verb::Suspend).contains("ApplicationSet all"));
        assert!(question(Kind::Application, &a, Verb::Sync).contains("1 no longer in Git stay"));
        assert!(question(Kind::Application, &a, Verb::Refresh).contains("is then applied"));
        assert!(
            question(Kind::Application, &app(json!({}), Value::Null), Verb::Refresh).contains("Nothing is applied")
        );
    }

    #[test]
    fn objects_for_another_cluster() {
        let at = |d: Value| remote(Kind::Application, &json!({ "spec": { "destination": d } }));
        assert_eq!(at(json!({ "server": "https://kubernetes.default.svc" })), None);
        assert_eq!(at(json!({ "name": "in-cluster" })), None);
        assert_eq!(at(json!({ "server": "https://prod-eu" })).as_deref(), Some("https://prod-eu"));
        assert_eq!(at(json!({ "name": "prod" })).as_deref(), Some("prod"));
        assert_eq!(remote(Kind::HelmRelease, &json!({ "spec": {} })), None);
        assert!(remote(Kind::HelmRelease, &json!({ "spec": { "kubeConfig": { "secretRef": {} } } })).is_some());
        // `management` and its server, in base64.
        let secrets = json!({ "items": [{ "data": { "name": "bWFuYWdlbWVudA==", "server": "aHR0cHM6Ly9rdWJlcm5ldGVzLmRlZmF1bHQuc3Zj" } }] });
        assert_eq!(server_of(&secrets, "management").as_deref(), Some(HERE));
        assert_eq!(server_of(&secrets, "prod"), None);
        let t = managed_table(&managed(Kind::Application, &refused()), Some("prod"));
        assert_eq!((t.columns.len(), t.rows[0].cells.last().unwrap().as_str()), (7, "prod"));
    }

    #[test]
    fn the_release_a_helmrelease_installs() {
        let o = |spec: Value, st: Value| json!({ "metadata": { "name": "pi", "namespace": "web" }, "spec": spec, "status": st });
        let of = |spec, st| release_of(&o(spec, st)).1;
        assert_eq!(release_of(&o(json!({}), json!({}))), ("web".into(), "pi".into()));
        assert_eq!(of(json!({ "targetNamespace": "shop" }), json!({})), "shop-pi");
        assert_eq!(of(json!({ "releaseName": "x", "targetNamespace": "shop" }), json!({})), "x");
        assert_eq!(of(json!({}), json!({ "history": [{ "name": "real" }] })), "real");
    }
}
