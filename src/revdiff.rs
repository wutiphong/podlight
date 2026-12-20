//! What changed between two revisions: of a Deployment (its ReplicaSets'
//! pod templates), a StatefulSet or DaemonSet (the templates kept in its
//! ControllerRevisions) or a Helm release (its values or rendered manifest),
//! as a unified line diff.

use std::time::Duration;

use anyhow::{Result, anyhow};
use jiff::Timestamp;
use k8s_openapi::api::apps::v1::{ControllerRevision, DaemonSet, Deployment, ReplicaSet, StatefulSet};
use kube::{Api, api::ListParams};
use serde_json::{Map, Value};
use similar::{ChangeTag, TextDiff};

use crate::{
    explain::{self, Cmds, Item},
    helm,
    k8s::{self, Kube},
    yamlsafe,
};

/// A diff longer than this says in its title how many lines changed.
const LONG_DIFF: usize = 20_000;

/// What has revisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Deployment,
    StatefulSet,
    DaemonSet,
    /// A ReplicaSet against its Deployment's current revision.
    ReplicaSet,
    Helm,
}

impl Kind {
    /// `deploy`, `deployments.apps`, `sts`, `ds`, `rs`, `helm`, `release`...
    pub fn parse(s: &str) -> Option<Kind> {
        let s = s.to_ascii_lowercase();
        let s = s.strip_suffix(".apps").unwrap_or(&s);
        Some(match s {
            "deploy" | "deployment" | "deployments" => Kind::Deployment,
            "sts" | "statefulset" | "statefulsets" => Kind::StatefulSet,
            "ds" | "daemonset" | "daemonsets" => Kind::DaemonSet,
            "rs" | "replicaset" | "replicasets" => Kind::ReplicaSet,
            "helm" | "release" | "releases" | "hr" => Kind::Helm,
            _ => return None,
        })
    }

    /// The kind of a list row, for `=`.
    pub fn of(kind: &str) -> Option<Kind> {
        Some(match kind {
            "Deployment" => Kind::Deployment,
            "StatefulSet" => Kind::StatefulSet,
            "DaemonSet" => Kind::DaemonSet,
            "ReplicaSet" => Kind::ReplicaSet,
            _ => return None,
        })
    }

    /// As kubectl's short name: `deploy/web`.
    pub fn short(self) -> &'static str {
        match self {
            Kind::Deployment => "deploy",
            Kind::StatefulSet => "sts",
            Kind::DaemonSet => "ds",
            Kind::ReplicaSet => "rs",
            Kind::Helm => "helm",
        }
    }
}

/// Which part of a revision is compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Template,
    Values,
    Manifest,
}

impl Part {
    pub fn parse(s: &str) -> Option<Part> {
        match s.trim().to_ascii_lowercase().as_str() {
            "values" | "value" | "v" => Some(Part::Values),
            "manifest" | "manifests" | "m" => Some(Part::Manifest),
            "template" | "t" => Some(Part::Template),
            _ => None,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Part::Template => "the pod template",
            Part::Values => "the values",
            Part::Manifest => "the manifest",
        }
    }
}

/// Two revisions to compare: `None` for the current one (`to`) and the one
/// before `to` (`from`).
#[derive(Clone, Debug)]
pub struct Request {
    pub kind: Kind,
    pub ns: String,
    pub name: String,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub part: Part,
    /// ReplicaSets: a second one (two marked rows), compared with `name`
    /// instead of the Deployment's current revision.
    pub other: Option<String>,
}

/// One revision of a workload.
#[derive(Clone, Debug)]
pub struct Revision {
    pub number: i64,
    /// The ReplicaSet or ControllerRevision holding it.
    pub object: String,
    pub created: Option<Timestamp>,
    /// The `kubernetes.io/change-cause` annotation.
    pub cause: String,
    pub images: Vec<String>,
    pub template: Value,
}

/// A workload's revisions, oldest first.
pub struct History {
    pub kind: Kind,
    pub ns: String,
    pub name: String,
    pub revisions: Vec<Revision>,
    pub current: i64,
    /// The label selector the revisions were listed with.
    pub selector: Option<String>,
}

/// What `u` in the diff view rolls back to: the left-hand revision.
#[derive(Clone, Debug, PartialEq)]
pub enum Rollback {
    Deployment {
        ns: String,
        deploy: String,
        rs: String,
        revision: i64,
    },
    Helm {
        ns: String,
        name: String,
        revision: i64,
    },
    /// StatefulSets and DaemonSets: podlight has no rollback for them.
    None(&'static str),
}

/// A diff, ready to show.
#[derive(Clone, Debug)]
pub struct Diff {
    /// `Diff(deploy/web 4→5)`.
    pub title: String,
    /// A header line naming the two revisions, then the unified diff (or
    /// that there is no difference).
    pub text: String,
    pub from: i64,
    pub to: i64,
    /// Lines added or removed.
    pub changed: usize,
    pub rollback: Rollback,
    /// The kubectl/helm commands that read the same.
    pub how: Vec<Item>,
}

/// Fetch and compare.
pub async fn diff(kube: &Kube, req: &Request) -> Result<Diff> {
    let c = Cmds { context: &kube.context };
    match req.kind {
        Kind::Helm => helm_diff(kube, &c, req).await,
        Kind::ReplicaSet if req.other.is_some() => {
            let other = req.other.as_deref().unwrap_or_default();
            let (h, a) = replicaset_history(kube, &req.ns, &req.name).await?;
            let (h2, b) = replicaset_history(kube, &req.ns, other).await?;
            if h.name != h2.name {
                return Err(anyhow!(
                    "{} and {other} belong to different Deployments ({} and {})",
                    req.name,
                    h.name,
                    h2.name
                ));
            }
            workload_diff(&c, &h, Some(a.min(b)), Some(a.max(b))).map_err(|e| anyhow!(e))
        }
        Kind::ReplicaSet => {
            let (h, rev) = replicaset_history(kube, &req.ns, &req.name).await?;
            if rev == h.current {
                return Err(anyhow!(
                    "ReplicaSet {} is the current revision ({rev}) of Deployment {}",
                    req.name,
                    h.name
                ));
            }
            workload_diff(&c, &h, Some(rev), None).map_err(|e| anyhow!(e))
        }
        kind => {
            let h = history(kube, kind, &req.ns, &req.name).await?;
            workload_diff(&c, &h, req.from, req.to).map_err(|e| anyhow!(e))
        }
    }
}

/// A Deployment's, StatefulSet's or DaemonSet's revisions.
pub async fn history(kube: &Kube, kind: Kind, ns: &str, name: &str) -> Result<History> {
    let client = kube.client.clone();
    let (uid, selector, annotated) = match kind {
        Kind::Deployment => {
            let d = Api::<Deployment>::namespaced(client.clone(), ns).get(name).await?;
            let sel = d.spec.selector.match_labels.clone();
            (d.metadata.uid.clone(), sel, Some(k8s::revision_of(&d.metadata)))
        }
        Kind::StatefulSet => {
            let s = Api::<StatefulSet>::namespaced(client.clone(), ns).get(name).await?;
            (s.metadata.uid.clone(), s.spec.selector.match_labels, None)
        }
        Kind::DaemonSet => {
            let s = Api::<DaemonSet>::namespaced(client.clone(), ns).get(name).await?;
            (s.metadata.uid.clone(), s.spec.selector.match_labels, None)
        }
        Kind::ReplicaSet | Kind::Helm => return Err(anyhow!("{kind:?} has no workload history")),
    };
    let uid = uid.unwrap_or_default();
    let selector = selector
        .filter(|m| !m.is_empty())
        .map(|m| m.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(","));
    let lp = match &selector {
        Some(s) => ListParams::default().labels(s),
        None => ListParams::default(),
    };
    let owned = |m: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta| {
        k8s::controller_of(m).is_some_and(|o| o.uid == uid)
    };
    let mut revisions: Vec<Revision> = if kind == Kind::Deployment {
        let list = Api::<ReplicaSet>::namespaced(client, ns).list(&lp).await?;
        list.items
            .into_iter()
            .filter(|rs| owned(&rs.metadata))
            .map(|rs| {
                let template = serde_json::to_value(rs.spec.template.unwrap_or_default()).unwrap_or_default();
                revision(k8s::revision_of(&rs.metadata), &rs.metadata, template)
            })
            .collect()
    } else {
        let list = Api::<ControllerRevision>::namespaced(client, ns).list(&lp).await?;
        list.items
            .into_iter()
            .filter(|cr| owned(&cr.metadata))
            .map(|cr| {
                let template = cr.data.0["spec"]["template"].clone();
                revision(cr.revision.unwrap_or(0), &cr.metadata, template)
            })
            .collect()
    };
    revisions.sort_by_key(|r| r.number);
    let newest = revisions.last().map(|r| r.number).unwrap_or(0);
    let current = annotated.filter(|c| revisions.iter().any(|r| r.number == *c)).unwrap_or(newest);
    Ok(History { kind, ns: ns.into(), name: name.into(), revisions, current, selector })
}

fn revision(
    number: i64,
    meta: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta,
    template: Value,
) -> Revision {
    let images = ["initContainers", "containers"]
        .iter()
        .flat_map(|k| template["spec"][k].as_array().cloned().unwrap_or_default())
        .filter_map(|c| c["image"].as_str().map(str::to_string))
        .collect();
    Revision {
        number,
        object: meta.name.clone().unwrap_or_default(),
        created: meta.creation_timestamp.as_ref().map(|t| t.0),
        cause: meta.annotations.as_ref().and_then(|a| a.get("kubernetes.io/change-cause")).cloned().unwrap_or_default(),
        images,
        template,
    }
}

/// A ReplicaSet's Deployment's history, and the ReplicaSet's revision.
async fn replicaset_history(kube: &Kube, ns: &str, rs: &str) -> Result<(History, i64)> {
    let r = Api::<ReplicaSet>::namespaced(kube.client.clone(), ns).get(rs).await?;
    let owner = k8s::controller_of(&r.metadata)
        .filter(|o| o.kind == "Deployment")
        .map(|o| o.name.clone())
        .ok_or_else(|| anyhow!("ReplicaSet {rs} is not owned by a Deployment"))?;
    let h = history(kube, Kind::Deployment, ns, &owner).await?;
    Ok((h, k8s::revision_of(&r.metadata)))
}

/// Which two revisions to compare, from the numbers that still exist
/// (sorted): `to` defaults to `current`, `from` to the newest before `to`.
pub fn pick(
    numbers: &[i64],
    current: i64,
    from: Option<i64>,
    to: Option<i64>,
    name: &str,
    kept: &str,
) -> Result<(i64, i64), String> {
    let gone = |n: i64| format!("revision {n} is no longer kept ({kept})");
    if numbers.len() < 2 && (from.is_none() || to.is_none()) {
        return Err(match numbers.len() {
            0 => format!("nothing to compare: {name} has no revisions"),
            _ => format!("nothing to compare: {name} has one revision"),
        });
    }
    let to = to.unwrap_or(current);
    if !numbers.contains(&to) {
        return Err(gone(to));
    }
    let from = match from {
        Some(f) => f,
        None => {
            numbers.iter().copied().filter(|n| *n < to).max().ok_or_else(|| format!("nothing before revision {to}"))?
        }
    };
    if !numbers.contains(&from) {
        return Err(gone(from));
    }
    if from == to {
        return Err(format!("revision {from} against itself: pick two different revisions"));
    }
    Ok((from, to))
}

/// Compare two revisions of a workload's history.
pub fn workload_diff(c: &Cmds, h: &History, from: Option<i64>, to: Option<i64>) -> Result<Diff, String> {
    let numbers: Vec<i64> = h.revisions.iter().map(|r| r.number).collect();
    let (from, to) = pick(&numbers, h.current, from, to, &h.name, "revisionHistoryLimit")?;
    let get = |n: i64| h.revisions.iter().find(|r| r.number == n).expect("picked from these");
    let (a, b) = (get(from), get(to));
    let label = |r: &Revision| format!("revision {} ({})", r.number, r.object);
    let (body, changed) = unified(&template_yaml(&a.template), &template_yaml(&b.template), &label(a), &label(b));
    let rollback = match h.kind {
        Kind::Deployment | Kind::ReplicaSet => {
            Rollback::Deployment { ns: h.ns.clone(), deploy: h.name.clone(), rs: a.object.clone(), revision: a.number }
        }
        Kind::StatefulSet => Rollback::None("StatefulSet"),
        _ => Rollback::None("DaemonSet"),
    };
    let kind = if h.kind == Kind::ReplicaSet { Kind::Deployment } else { h.kind };
    let target = format!("{}/{}", kind.short(), h.name);
    Ok(finish(
        &target,
        &h.ns,
        from,
        to,
        Part::Template,
        body,
        changed,
        rollback,
        explain_workload(c, kind, &h.ns, &h.name, h.selector.as_deref(), Some(from), Some(to)),
    ))
}

#[allow(clippy::too_many_arguments)]
fn finish(
    target: &str,
    ns: &str,
    from: i64,
    to: i64,
    part: Part,
    body: String,
    changed: usize,
    rollback: Rollback,
    how: Vec<Item>,
) -> Diff {
    let what = match part {
        Part::Template => "",
        Part::Values => " values",
        Part::Manifest => " manifest",
    };
    let mut text = format!("{target} in {ns}: revision {from} → {to}, {}\n\n", part.noun());
    if changed == 0 {
        text.push_str(&format!("no difference in {}\n", part.noun()));
    } else {
        text.push_str(&body);
    }
    let long = if text.lines().count() > LONG_DIFF { format!(", {changed} lines changed") } else { String::new() };
    let title = format!("Diff({target} {from}→{to}{what}{long})");
    Diff { title, text, from, to, changed, rollback, how }
}

async fn helm_diff(kube: &Kube, c: &Cmds<'_>, req: &Request) -> Result<Diff> {
    let numbers = helm::revision_numbers(kube, &req.ns, &req.name).await?;
    let current = numbers.last().copied().unwrap_or(0);
    let (from, to) =
        pick(&numbers, current, req.from, req.to, &req.name, "helm --history-max").map_err(|e| anyhow!(e))?;
    let (a, b) =
        tokio::try_join!(helm::revision(kube, &req.ns, &req.name, from), helm::revision(kube, &req.ns, &req.name, to))?;
    let (la, lb) = (format!("revision {from}"), format!("revision {to}"));
    let (body, changed) = match req.part {
        Part::Manifest => {
            let (old, new, la, lb) = (a.manifest.clone(), b.manifest.clone(), la.clone(), lb.clone());
            tokio::task::spawn_blocking(move || manifest_diff(&old, &new, &la, &lb)).await?
        }
        _ => unified(&values_yaml(&a.values), &values_yaml(&b.values), &la, &lb),
    };
    let part = if req.part == Part::Manifest { Part::Manifest } else { Part::Values };
    Ok(finish(
        &format!("helm/{}", req.name),
        &req.ns,
        from,
        to,
        part,
        body,
        changed,
        Rollback::Helm { ns: req.ns.clone(), name: req.name.clone(), revision: from },
        explain_helm(c, &req.ns, &req.name, Some(from), Some(to), part),
    ))
}

/// A unified diff (3 lines of context) and how many lines it adds or removes;
/// empty when the two are the same.
pub fn unified(old: &str, new: &str, a: &str, b: &str) -> (String, usize) {
    let d = TextDiff::configure().timeout(Duration::from_secs(5)).diff_lines(old, new);
    let changed = d.iter_all_changes().filter(|c| c.tag() != ChangeTag::Equal).count();
    if changed == 0 {
        return (String::new(), 0);
    }
    let text = d.unified_diff().context_radius(3).missing_newline_hint(false).header(a, b).to_string();
    (text, changed)
}

/// Labels and annotations that change with every revision without meaning anything.
const NOISE_LABELS: [&str; 2] = ["pod-template-hash", "controller-revision-hash"];
const NOISE_ANNOTATIONS: [&str; 1] = ["deployment.kubernetes.io/revision"];

/// A pod template as YAML with sorted keys, without the per-revision noise.
pub fn template_yaml(t: &Value) -> String {
    let mut t = t.clone();
    if let Some(o) = t.as_object_mut() {
        o.remove("$patch");
    }
    let meta = &mut t["metadata"];
    for (field, noise) in [("labels", &NOISE_LABELS[..]), ("annotations", &NOISE_ANNOTATIONS[..])] {
        if let Some(m) = meta.get_mut(field).and_then(Value::as_object_mut) {
            for k in noise {
                m.remove(*k);
            }
            if m.is_empty() {
                meta.as_object_mut().map(|o| o.remove(field));
            }
        }
    }
    yaml(t)
}

/// Helm's user-supplied values as YAML with sorted keys; empty for none.
pub fn values_yaml(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Object(m) if m.is_empty() => String::new(),
        v => yaml(v.clone()),
    }
}

fn yaml(v: Value) -> String {
    serde_yaml::to_string(&sorted(v)).unwrap_or_else(|e| format!("# {e}\n"))
}

/// The same value with every object's keys in order.
fn sorted(v: Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut pairs: Vec<(String, Value)> = m.into_iter().collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(pairs.into_iter().map(|(k, v)| (k, sorted(v))).collect::<Map<_, _>>())
        }
        Value::Array(a) => Value::Array(a.into_iter().map(sorted).collect()),
        v => v,
    }
}

/// One document of a rendered manifest.
pub struct ManifestDoc {
    /// `Kind/namespace/name`, unique in its manifest; `document N` without them.
    pub key: String,
    pub text: String,
    /// `None` when it is not valid YAML or was past the limits of [`yamlsafe`].
    pub parsed: Option<serde_yaml::Value>,
}

/// A rendered manifest's documents (in their order; documents with nothing in
/// them left out). The manifest comes from a Secret in the cluster, so it is
/// parsed within [`yamlsafe`]'s limits, and once one document runs out of time
/// the rest are not tried. It may wait for the parser: call it off the async
/// workers.
pub fn manifest_docs(manifest: &str) -> Vec<ManifestDoc> {
    let mut chunks: Vec<Vec<&str>> = vec![Vec::new()];
    for line in manifest.lines() {
        if line.trim_end() == "---" || line.starts_with("--- ") {
            chunks.push(Vec::new());
        } else if let Some(c) = chunks.last_mut() {
            c.push(line);
        }
    }
    let mut out: Vec<ManifestDoc> = Vec::new();
    let mut gave_up = false;
    for (i, lines) in chunks.into_iter().enumerate() {
        let text = lines.join("\n").trim().to_string();
        if text.is_empty() {
            continue;
        }
        let parsed = if gave_up {
            None
        } else {
            let at = std::time::Instant::now();
            let r = yamlsafe::from_str_in::<serde_yaml::Value>(&yamlsafe::HELM, &text);
            gave_up = r.is_err() && at.elapsed() >= yamlsafe::TIMEOUT;
            r.ok()
        };
        if parsed.as_ref().is_some_and(serde_yaml::Value::is_null) {
            continue;
        }
        let s = |v: &serde_yaml::Value| v.as_str().map(str::to_string);
        let doc = parsed.as_ref().unwrap_or(&serde_yaml::Value::Null);
        let key = match (s(&doc["kind"]), s(&doc["metadata"]["name"])) {
            (Some(kind), Some(name)) => match s(&doc["metadata"]["namespace"]) {
                Some(ns) => format!("{kind}/{ns}/{name}"),
                None => format!("{kind}/{name}"),
            },
            _ => format!("document {}", i + 1),
        };
        let mut unique = key.clone();
        let mut n = 2;
        while out.iter().any(|d| d.key == unique) {
            unique = format!("{key} #{n}");
            n += 1;
        }
        out.push(ManifestDoc { key: unique, text: text + "\n", parsed });
    }
    out
}

/// Two manifests compared document by document: those in the new one in its
/// order, then those removed.
pub fn manifest_diff(old: &str, new: &str, a: &str, b: &str) -> (String, usize) {
    let (old, new) = (manifest_docs(old), manifest_docs(new));
    let find = |docs: &[ManifestDoc], k: &str| docs.iter().find(|d| d.key == k).map(|d| d.text.clone());
    let keys = new.iter().map(|d| &d.key).chain(old.iter().map(|d| &d.key).filter(|k| find(&new, k).is_none()));
    let (mut text, mut changed) = (String::new(), 0);
    for k in keys {
        let (o, n) = (find(&old, k).unwrap_or_default(), find(&new, k).unwrap_or_default());
        let (d, c) = unified(&o, &n, &format!("{k} ({a})"), &format!("{k} ({b})"));
        text.push_str(&d);
        changed += c;
    }
    (text, changed)
}

/// ctrl-k for a workload's diff.
pub fn explain_workload(
    c: &Cmds,
    kind: Kind,
    ns: &str,
    name: &str,
    selector: Option<&str>,
    from: Option<i64>,
    to: Option<i64>,
) -> Vec<Item> {
    let owner = match kind {
        Kind::StatefulSet => "statefulset",
        Kind::DaemonSet => "daemonset",
        _ => "deployment",
    };
    explain::revision_diff(c, owner, ns, name, selector, from, to)
}

/// ctrl-k for a Helm release's diff.
pub fn explain_helm(c: &Cmds, ns: &str, name: &str, from: Option<i64>, to: Option<i64>, part: Part) -> Vec<Item> {
    explain::helm_diff(c, ns, name, from, to, part == Part::Manifest)
}

/// ctrl-k for a request, before its revisions are known.
pub fn explain(c: &Cmds, req: &Request) -> Vec<Item> {
    match req.kind {
        Kind::Helm => explain_helm(c, &req.ns, &req.name, req.from, req.to, req.part),
        kind => explain_workload(c, kind, &req.ns, &req.name, None, req.from, req.to),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn template(image: &str, extra: Value) -> Value {
        let mut t = json!({
            "metadata": {
                "labels": { "app": "web", "pod-template-hash": "abc123" },
                "annotations": { "deployment.kubernetes.io/revision": "4" }
            },
            "spec": { "containers": [ { "name": "app", "image": image } ] }
        });
        if let (Some(m), Some(e)) = (t["metadata"]["annotations"].as_object_mut(), extra.as_object()) {
            m.extend(e.clone());
        }
        t
    }

    #[test]
    fn template_drops_per_revision_noise() {
        let mut a = template("nginx:1.26", json!({}));
        let mut b = template("nginx:1.27", json!({ "kubectl.kubernetes.io/restartedAt": "2026-12-13T10:00:00Z" }));
        b["metadata"]["labels"]["pod-template-hash"] = json!("def456");
        b["metadata"]["labels"]["controller-revision-hash"] = json!("web-5");
        b["metadata"]["annotations"]["deployment.kubernetes.io/revision"] = json!("5");
        a["$patch"] = json!("replace");
        let (ya, yb) = (template_yaml(&a), template_yaml(&b));
        assert!(!ya.contains("pod-template-hash") && !yb.contains("controller-revision-hash"));
        assert!(!yb.contains("deployment.kubernetes.io/revision") && !ya.contains("$patch"));
        let (d, changed) = unified(&ya, &yb, "revision 4", "revision 5");
        assert!(d.contains("-  - image: nginx:1.26"), "{d}");
        assert!(d.contains("+  - image: nginx:1.27"), "{d}");
        assert!(d.contains("+    kubectl.kubernetes.io/restartedAt"), "{d}");
        assert!(d.contains("@@ ") && d.starts_with("--- revision 4\n+++ revision 5\n"), "{d}");
        assert!(!d.contains("hash") && !d.contains("revision: "), "{d}");
        // the annotations line appears: restartedAt is the only one left
        assert_eq!(changed, 4, "{d}");
    }

    #[test]
    fn key_order_is_no_change() {
        let a = json!({ "spec": { "containers": [ { "name": "app", "image": "x", "args": ["a"] } ], "dnsPolicy": "Default" } });
        let b: Value = serde_json::from_str(
            r#"{ "spec": { "dnsPolicy": "Default", "containers": [ { "args": ["a"], "image": "x", "name": "app" } ] } }"#,
        )
        .unwrap();
        assert_eq!(template_yaml(&a), template_yaml(&b));
        assert_eq!(unified(&template_yaml(&a), &template_yaml(&b), "a", "b"), (String::new(), 0));
        assert_eq!(values_yaml(&json!({ "b": 1, "a": { "y": 2, "x": 3 } })), "a:\n  x: 3\n  y: 2\nb: 1\n");
        assert_eq!(values_yaml(&Value::Null), "");
    }

    const MANIFEST: &str = "---\n# Source: web/templates/svc.yaml\napiVersion: v1\nkind: Service\nmetadata:\n  name: web\nspec:\n  ports:\n  - port: 80\n---\n# Source: web/templates/deploy.yaml\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n  namespace: shop\nspec:\n  replicas: 2\n";

    #[test]
    fn manifests_match_documents_by_key() {
        let docs = manifest_docs(MANIFEST);
        let keys: Vec<&str> = docs.iter().map(|d| d.key.as_str()).collect();
        assert_eq!(keys, ["Service/web", "Deployment/shop/web"]);
        // The same documents in another order: no difference.
        let reordered = format!("---\n{}\n---\n{}", docs[1].text, docs[0].text);
        assert_eq!(manifest_diff(MANIFEST, &reordered, "revision 1", "revision 2"), (String::new(), 0));
        // A document removed shows as removed, under its key.
        let (d, changed) = manifest_diff(MANIFEST, &docs[1].text, "revision 1", "revision 2");
        assert!(d.starts_with("--- Service/web (revision 1)\n+++ Service/web (revision 2)\n"), "{d}");
        assert!(d.contains("-kind: Service") && !d.contains("Deployment"), "{d}");
        assert_eq!(changed, docs[0].text.lines().count());
        // A changed field.
        let (d, _) = manifest_diff(MANIFEST, &MANIFEST.replace("replicas: 2", "replicas: 3"), "a", "b");
        assert!(d.contains("-  replicas: 2\n+  replicas: 3\n") && d.contains("Deployment/shop/web (a)"), "{d}");
        // Empty documents are skipped.
        assert!(manifest_docs("---\n# Source: x\n---\n\n").is_empty());
    }

    #[test]
    fn a_crafted_manifest_does_not_stall() {
        let at = std::time::Instant::now();
        let docs = manifest_docs(&format!("{}\n---\n{MANIFEST}", "{a: ".repeat(200_000)));
        assert!(at.elapsed() < Duration::from_secs(1), "refused before parsing");
        assert!(docs[0].parsed.is_none() && docs[0].key == "document 1");
        assert_eq!(docs.len(), 3, "the others are still read");
        // What cannot be read is still compared, as text.
        let (d, _) = manifest_diff("a: [\n", "a: ]\n", "a", "b");
        assert!(d.contains("-a: [") && d.contains("+a: ]"), "{d}");
    }

    #[test]
    fn equal_sides_say_no_difference() {
        let d = finish("deploy/web", "shop", 4, 5, Part::Template, String::new(), 0, Rollback::None("x"), Vec::new());
        assert_eq!(
            d.text,
            "deploy/web in shop: revision 4 → 5, the pod template\n\nno difference in the pod template\n"
        );
        assert_eq!(d.title, "Diff(deploy/web 4→5)");
        let d = finish("helm/web", "shop", 1, 2, Part::Values, String::new(), 0, Rollback::None("x"), Vec::new());
        assert!(d.text.ends_with("no difference in the values\n") && d.title == "Diff(helm/web 1→2 values)");
        let long = "+x\n".repeat(LONG_DIFF + 1);
        let d =
            finish("deploy/web", "shop", 4, 5, Part::Template, long, LONG_DIFF + 1, Rollback::None("x"), Vec::new());
        assert_eq!(d.title, format!("Diff(deploy/web 4→5, {} lines changed)", LONG_DIFF + 1));
    }

    #[test]
    fn picks_revisions() {
        let p = |n: &[i64], cur, f, t| pick(n, cur, f, t, "web", "revisionHistoryLimit");
        assert_eq!(p(&[3, 4, 5], 5, None, None), Ok((4, 5)));
        assert_eq!(p(&[1, 3, 5], 5, None, None), Ok((3, 5)));
        assert_eq!(p(&[3, 4, 5], 5, Some(3), None), Ok((3, 5)));
        assert_eq!(p(&[3, 4, 5], 5, Some(5), Some(3)), Ok((5, 3)));
        assert_eq!(p(&[3, 4, 5], 5, None, Some(4)), Ok((3, 4)));
        assert_eq!(p(&[3, 4, 5], 5, Some(2), None), Err("revision 2 is no longer kept (revisionHistoryLimit)".into()));
        assert_eq!(p(&[5], 5, None, None), Err("nothing to compare: web has one revision".into()));
        assert_eq!(p(&[3, 4, 5], 5, None, Some(3)), Err("nothing before revision 3".into()));
        assert!(p(&[3, 4, 5], 5, Some(4), Some(4)).is_err());
    }

    #[test]
    fn parses_kinds_and_parts() {
        assert_eq!(Kind::parse("deployments.apps"), Some(Kind::Deployment));
        assert_eq!(Kind::parse("STS"), Some(Kind::StatefulSet));
        assert_eq!(Kind::parse("helm"), Some(Kind::Helm));
        assert_eq!(Kind::parse("pods"), None);
        assert_eq!(Part::parse(" Manifest "), Some(Part::Manifest));
        assert_eq!(Part::parse("v"), Some(Part::Values));
    }

    #[test]
    fn explains_both_sides() {
        let c = Cmds { context: "kind-dev" };
        let items = explain_workload(&c, Kind::Deployment, "shop", "web", Some("app=web"), Some(4), Some(5));
        let cmds: Vec<&str> =
            items.iter().filter_map(|i| if let Item::Cmd(c) = i { Some(c.as_str()) } else { None }).collect();
        assert!(cmds.contains(&"kubectl --context kind-dev get replicasets -l app=web -n shop -o yaml"));
        assert!(cmds.contains(&"kubectl --context kind-dev rollout history deployment/web -n shop --revision=4"));
        let items = explain_helm(&c, "shop", "web", Some(1), Some(2), Part::Values);
        assert!(items.contains(&Item::Cmd("helm --kube-context kind-dev get values web -n shop --revision 1".into())));
        assert!(items.contains(&Item::Cmd("helm --kube-context kind-dev diff revision web 1 2 -n shop".into())));
    }
}
