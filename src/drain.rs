//! What a drain of a node would do, from reads only: the pods the Eviction API
//! would refuse now (PodDisruptionBudgets), the ones nothing recreates, data
//! that goes with them, workloads that go down, and replacements no other node
//! has room for. Pure checks ([`check`]) and a thin fetch part ([`run`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, anyhow};
use futures::future::join_all;
use jiff::Timestamp;
use k8s_openapi::{
    api::{
        core::v1::{Node, PersistentVolume, PersistentVolumeClaim, Pod},
        policy::v1::PodDisruptionBudget,
    },
    apimachinery::pkg::apis::meta::v1::OwnerReference,
};
use kube::{Api, api::ListParams};
use serde::Serialize;

use crate::{
    explain::{Cmds, Item, note, q},
    k8s::{Kube, short_error},
    why::{self, Severity, Used, mark},
};

/// Nodes named for a pod that has no room, before `and N more`.
const NODES_NAMED: usize = 3;

/// Why a drain leaves a pod where it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stays {
    DaemonSet,
    Static,
}

/// Whether a drain leaves this pod on its node, as `kubectl drain
/// --ignore-daemonsets` does.
pub fn stays(p: &Pod) -> Option<Stays> {
    if p.metadata.owner_references.iter().flatten().any(|o| o.kind == "DaemonSet") {
        return Some(Stays::DaemonSet);
    }
    let mirror = p.metadata.annotations.as_ref().is_some_and(|a| a.contains_key("kubernetes.io/config.mirror"));
    mirror.then_some(Stays::Static)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Finding {
    /// `refused`, `in turns`, `lost`, `local data`, `no room`, `down` or `data`.
    pub check: &'static str,
    pub severity: Severity,
    /// `namespace/name` of the pod, or of the workload or budget.
    pub object: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub node: String,
    pub checked: String,
    /// Pods a drain evicts.
    pub evicts: usize,
    /// Of those, the ones the Eviction API would refuse now.
    pub refused: usize,
    /// Of those, the ones a budget lets go only once others are replaced: the
    /// drain asks again for a second or two, so they may still go.
    pub waiting: usize,
    /// Of those, the ones nothing recreates.
    pub lost: usize,
    pub daemonset_pods: usize,
    pub static_pods: usize,
    /// Worst first.
    pub findings: Vec<Finding>,
    /// Checks that could not be made, with why.
    pub unchecked: Vec<String>,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl Report {
    /// The answer in one line, never "clear" when a check could not be made.
    pub fn verdict(&self) -> (Severity, String) {
        let n = &self.node;
        if self.evicts == 0 {
            return (Severity::Ok, format!("Nothing to evict on {n}: a drain only cordons it"));
        }
        let pods = plural(self.evicts, "pod", "pods");
        let worst = self.findings.iter().map(|f| f.severity).max().unwrap_or(Severity::Ok);
        let part = if self.unchecked.is_empty() { "" } else { " (not everything was checked)" };
        if self.refused > 0 {
            let of = format!("{} of {pods} cannot be evicted now", self.refused);
            let more =
                if self.waiting > 0 { format!(", and {} may have to wait", self.waiting) } else { String::new() };
            (Severity::Error, format!("A drain of {n} would stop: {of}{more}{part}"))
        } else if worst > Severity::Info {
            (worst, format!("A drain of {n} would evict {pods}; see what it costs below{part}"))
        } else if !self.unchecked.is_empty() {
            (Severity::Warn, format!("Nothing found against draining {n} ({pods}), but not everything was checked"))
        } else {
            (Severity::Ok, format!("Nothing found against draining {n}: {pods} can move"))
        }
    }

    /// What the confirm adds to its question; empty when there is nothing to say.
    pub fn counts(&self) -> String {
        let mut parts = Vec::new();
        if self.refused > 0 {
            parts.push(format!("{} will be refused", plural(self.refused, "pod", "pods")));
        }
        if self.waiting > 0 {
            parts.push(format!("{} may be refused until others are replaced", plural(self.waiting, "pod", "pods")));
        }
        if self.lost > 0 {
            parts.push(format!("{} lost for good", plural(self.lost, "pod is", "pods are")));
        }
        if parts.is_empty() { String::new() } else { format!(" As checked: {}.", parts.join(", ")) }
    }

    /// The report as text: the verdict, a line per finding, then what stays
    /// and what was not checked.
    pub fn render(&self) -> String {
        let (sev, verdict) = self.verdict();
        let mut out = vec![format!("{} {verdict}", mark(sev)), format!("    checked {}", self.checked)];
        if !self.findings.is_empty() {
            out.push(String::new());
        }
        let w = self.findings.iter().map(|f| f.object.chars().count()).max().unwrap_or(0).min(44);
        for f in &self.findings {
            out.push(format!("{} {:<10}  {:<w$}  {}", mark(f.severity), f.check, f.object, f.text));
        }
        out.push(String::new());
        if self.daemonset_pods + self.static_pods > 0 {
            out.push(format!(
                "  stays: {}, {}",
                plural(self.daemonset_pods, "DaemonSet pod", "DaemonSet pods"),
                plural(self.static_pods, "static pod", "static pods")
            ));
        }
        for u in &self.unchecked {
            out.push(format!("▲ not checked: {u}"));
        }
        out.push(
            "  Room is worked out from requests, taints, node selectors and required node affinity; pod anti-affinity,"
                .into(),
        );
        out.push("  topology spread and volume zones are not.".into());
        out.join("\n")
    }
}

/// What the checks read. `Err` is why a part could not be read.
pub struct Input {
    /// Every pod of the cluster.
    pub pods: Vec<Pod>,
    pub nodes: Result<Vec<Node>, String>,
    pub budgets: Result<Vec<PodDisruptionBudget>, String>,
    /// The volumes behind the node's claims, by (namespace, claim).
    pub volumes: HashMap<(String, String), PersistentVolume>,
    /// Claims or volumes that could not be read.
    pub volume_error: Option<String>,
}

fn ns(p: &Pod) -> &str {
    p.metadata.namespace.as_deref().unwrap_or_default()
}

fn name(p: &Pod) -> &str {
    p.metadata.name.as_deref().unwrap_or_default()
}

fn object(p: &Pod) -> String {
    format!("{}/{}", ns(p), name(p))
}

fn node_name(n: &Node) -> &str {
    n.metadata.name.as_deref().unwrap_or_default()
}

fn on(p: &Pod) -> Option<&str> {
    p.spec.as_ref().and_then(|s| s.node_name.as_deref())
}

fn finished(p: &Pod) -> bool {
    matches!(why::phase(p), "Succeeded" | "Failed")
}

fn controller(p: &Pod) -> Option<&OwnerReference> {
    p.metadata.owner_references.iter().flatten().find(|o| o.controller == Some(true))
}

/// (namespace, kind, name).
type Workload = (String, String, String);

/// The workload whose ready pods count together, a
/// Deployment rather than its ReplicaSet (two of them during a rollout).
fn workload(p: &Pod) -> Option<Workload> {
    let o = controller(p)?;
    let hash = p.metadata.labels.as_ref().and_then(|l| l.get("pod-template-hash"));
    let deployment = hash.filter(|_| o.kind == "ReplicaSet").and_then(|h| o.name.strip_suffix(&format!("-{h}")));
    let (kind, name) = deployment.map_or((o.kind.as_str(), o.name.as_str()), |d| ("Deployment", d));
    Some((ns(p).to_string(), kind.to_string(), name.to_string()))
}

/// The claims a pod mounts that outlive it.
fn claims(p: &Pod) -> impl Iterator<Item = &str> {
    let volumes = p.spec.as_ref().and_then(|s| s.volumes.as_ref()).into_iter().flatten();
    volumes.filter_map(|v| v.persistent_volume_claim.as_ref()).map(|c| c.claim_name.as_str())
}

/// What the Eviction API would refuse.
#[derive(Default)]
struct Refused {
    findings: Vec<Finding>,
    pods: usize,
    waiting: usize,
    /// Workloads that keep a pod here because of it, so they stay up.
    held: BTreeSet<Workload>,
}

/// The pods the Eviction API would refuse now, as the API server decides it
/// (`pkg/registry/core/pod/storage/eviction.go`, v1.38.0).
fn refused(evicted: &[&Pod], budgets: &[PodDisruptionBudget]) -> Refused {
    let mut out = Vec::new();
    let (mut count, mut waiting) = (0, 0);
    let mut held = BTreeSet::new();
    let push = |out: &mut Vec<Finding>, object: String, text: String| {
        out.push(Finding { check: "refused", severity: Severity::Error, object, text });
    };
    // The pods that each use one disruption of their budget.
    let mut asking: BTreeMap<usize, Vec<&Pod>> = BTreeMap::new();
    for p in evicted {
        if finished(p) || why::phase(p) == "Pending" || p.metadata.deletion_timestamp.is_some() {
            continue;
        }
        let labels = p.metadata.labels.clone().unwrap_or_default();
        let found: Vec<usize> = budgets
            .iter()
            .enumerate()
            .filter(|(_, b)| b.metadata.namespace.as_deref() == Some(ns(p)))
            // Without a selector a budget selects nothing; an empty one, everything.
            .filter(|(_, b)| {
                b.spec
                    .as_ref()
                    .and_then(|s| s.selector.as_ref())
                    .is_some_and(|s| crate::netpol::selector_matches(Some(s), &labels))
            })
            .map(|(i, _)| i)
            .collect();
        let i = match found[..] {
            [] => continue,
            [i] => i,
            _ => {
                let names: Vec<&str> = found.iter().filter_map(|&i| budgets[i].metadata.name.as_deref()).collect();
                count += 1;
                held.extend(workload(p));
                push(
                    &mut out,
                    object(p),
                    format!(
                        "more than one PodDisruptionBudget selects it ({}), which evictions do not support",
                        names.join(", ")
                    ),
                );
                continue;
            }
        };
        let b = &budgets[i];
        if !why::pod_ready(p) {
            let always =
                b.spec.as_ref().and_then(|s| s.unhealthy_pod_eviction_policy.as_deref()) == Some("AlwaysAllow");
            let healthy = b.status.as_ref().is_some_and(|s| {
                let (now, needed) = (s.current_healthy.unwrap_or(0), s.desired_healthy.unwrap_or(0));
                now >= needed && needed > 0
            });
            if always || healthy {
                continue;
            }
        }
        asking.entry(i).or_default().push(p);
    }
    for (i, pods) in asking {
        let b = &budgets[i];
        let name = b.metadata.name.as_deref().unwrap_or_default();
        let st = b.status.as_ref();
        let behind = st.and_then(|s| s.observed_generation).unwrap_or(0) < b.metadata.generation.unwrap_or(0);
        let allowed = st.and_then(|s| s.disruptions_allowed).unwrap_or(0).max(0) as usize;
        if behind || allowed == 0 {
            let why = match st {
                _ if behind => format!("PodDisruptionBudget {name} has changed and is still being worked out"),
                Some(s) => format!(
                    "PodDisruptionBudget {name} allows no disruption ({} healthy, {} needed)",
                    s.current_healthy.unwrap_or(0),
                    s.desired_healthy.unwrap_or(0)
                ),
                None => format!("PodDisruptionBudget {name} has no status yet"),
            };
            count += pods.len();
            for p in pods {
                held.extend(workload(p));
                push(&mut out, object(p), why.clone());
            }
        } else if pods.len() > allowed {
            waiting += pods.len() - allowed;
            // Which ones stay is not known: of one workload, some do.
            let of: BTreeSet<_> = pods.iter().map(|p| workload(p)).collect();
            if of.len() == 1 {
                held.extend(of.into_iter().flatten());
            }
            out.push(Finding {
                check: "in turns",
                severity: Severity::Warn,
                object: format!("{}/{name}", b.metadata.namespace.as_deref().unwrap_or_default()),
                text: format!(
                    "this PodDisruptionBudget lets {allowed} of its {} pods here go at a time: the rest may be refused until the replacements are ready; drain again then",
                    pods.len()
                ),
            });
        }
    }
    Refused { findings: out, pods: count, waiting, held }
}

/// Pods whose replacement no other node would take now. They are placed one
/// after another, the largest first, each using up its room, on the fitting
/// node with the least left.
fn no_room(pods: &[&Pod], others: &[&Node], used: HashMap<String, Used>) -> Vec<Finding> {
    let mut used = used;
    let total = |k: &str| others.iter().map(|n| why::allocatable(n, k)).sum::<f64>().max(1e-9);
    let (cpu_all, mem_all) = (total("cpu"), total("memory"));
    let mut wanted: Vec<(&Pod, &k8s_openapi::api::core::v1::PodSpec, (f64, f64))> =
        pods.iter().filter_map(|p| p.spec.as_ref().map(|s| (*p, s, why::pod_requests(s)))).collect();
    let share = |(cpu, mem): (f64, f64)| cpu / cpu_all + mem / mem_all;
    wanted.sort_by(|a, b| share(b.2).total_cmp(&share(a.2)).then_with(|| object(a.0).cmp(&object(b.0))));
    let mut out = Vec::new();
    for (p, spec, (cpu, mem)) in wanted {
        let free = |n: &Node, u: &HashMap<String, Used>| {
            let u = u.get(node_name(n)).copied().unwrap_or_default();
            share((why::allocatable(n, "cpu") - u.cpu, why::allocatable(n, "memory") - u.mem))
        };
        let misfits: Vec<(&Node, Vec<(&str, String)>)> =
            others.iter().map(|n| (*n, why::node_misfits(spec, n, used.get(node_name(n))))).collect();
        let fit = misfits
            .iter()
            .filter(|(_, m)| m.is_empty())
            .min_by(|a, b| free(a.0, &used).total_cmp(&free(b.0, &used)))
            .map(|(n, _)| node_name(n).to_string());
        if let Some(n) = fit {
            let u = used.entry(n).or_default();
            (u.cpu, u.mem, u.pods) = (u.cpu + cpu, u.mem + mem, u.pods + 1);
            continue;
        }
        let mut reasons: Vec<String> = misfits
            .iter()
            .take(NODES_NAMED)
            .map(|(n, m)| format!("{}: {}", node_name(n), m.first().map(|(_, t)| t.as_str()).unwrap_or_default()))
            .collect();
        if misfits.len() > NODES_NAMED {
            reasons.push(format!("and {} more", misfits.len() - NODES_NAMED));
        }
        let text = if reasons.is_empty() {
            "there is no other node".to_string()
        } else {
            format!("no node takes its replacement now ({})", reasons.join("; "))
        };
        out.push(Finding { check: "no room", severity: Severity::Warn, object: object(p), text });
    }
    out
}

/// The report for `node` from what was read.
pub fn check(node: &str, input: &Input) -> Report {
    let mut evicted: Vec<&Pod> = Vec::new();
    let (mut daemonset_pods, mut static_pods) = (0, 0);
    for p in input.pods.iter().filter(|p| on(p) == Some(node)) {
        match stays(p) {
            Some(Stays::DaemonSet) => daemonset_pods += 1,
            Some(Stays::Static) => static_pods += 1,
            None => evicted.push(p),
        }
    }
    evicted.sort_by_key(|p| object(p));
    let mut unchecked = Vec::new();
    let Refused { mut findings, pods: refused, waiting, held } = match &input.budgets {
        Ok(b) => refused(&evicted, b),
        Err(e) => {
            unchecked.push(format!("what PodDisruptionBudgets refuse ({e})"));
            Refused::default()
        }
    };
    // A pod that is done, or on its way out already, loses nothing to a drain.
    let alive: Vec<&Pod> =
        evicted.iter().copied().filter(|p| !finished(p) && p.metadata.deletion_timestamp.is_none()).collect();
    let mut push = |check, severity, object, text| findings.push(Finding { check, severity, object, text });

    let mut lost = 0;
    for p in alive.iter().filter(|p| controller(p).is_none()) {
        lost += 1;
        push("lost", Severity::Error, object(p), "no controller: nothing recreates it".to_string());
    }

    let nodes: Option<&Vec<Node>> = input.nodes.as_ref().ok();
    let others: Option<Vec<&Node>> = nodes.map(|l| l.iter().filter(|n| node_name(n) != node).collect());
    if let Some(e) = &input.volume_error {
        unchecked.push(format!("volumes only this node can use ({e})"));
    }
    let mut tied: BTreeSet<String> = BTreeSet::new();
    if let Some(others) = &others {
        for p in &alive {
            for claim in claims(p) {
                let Some(pv) = input.volumes.get(&(ns(p).to_string(), claim.to_string())) else { continue };
                let terms = pv.spec.as_ref().and_then(|s| s.node_affinity.as_ref()).and_then(|a| a.required.as_ref());
                let Some(sel) = terms else { continue };
                if !others.iter().any(|n| why::selects_node(sel, n)) && tied.insert(object(p)) {
                    push(
                        "local data",
                        Severity::Error,
                        object(p),
                        format!(
                            "claim {claim} is on a volume only this node can use: its replacement cannot start elsewhere"
                        ),
                    );
                }
            }
        }
    }

    match &others {
        Some(others) => {
            let movable: Vec<&Pod> =
                alive.iter().copied().filter(|p| controller(p).is_some() && !tied.contains(&object(p))).collect();
            let mut more = no_room(&movable, others, why::used_by_node(&input.pods));
            more.sort_by(|a, b| a.object.cmp(&b.object));
            for f in more {
                push(f.check, f.severity, f.object, f.text);
            }
        }
        None => unchecked.push(format!(
            "room on the other nodes, and volumes only this node can use ({})",
            input.nodes.as_ref().err().map(String::as_str).unwrap_or_default()
        )),
    }

    // Ready pods by workload: (here, elsewhere).
    let mut ready: BTreeMap<Workload, (usize, usize)> = BTreeMap::new();
    for p in input.pods.iter().filter(|p| why::pod_ready(p) && p.metadata.deletion_timestamp.is_none() && !finished(p))
    {
        // Static pods are controlled by their node, and stay.
        let Some(w) = workload(p).filter(|w| w.1 != "Job" && stays(p).is_none()) else { continue };
        let n = ready.entry(w).or_default();
        if on(p) == Some(node) { n.0 += 1 } else { n.1 += 1 }
    }
    for (w, (here, _)) in ready.iter().filter(|(w, n)| n.0 > 0 && n.1 == 0 && !held.contains(*w)) {
        let (ns, kind, name) = w;
        let pods = if *here == 1 { "its only ready pod is".to_string() } else { format!("all {here} ready pods are") };
        push(
            "down",
            Severity::Warn,
            format!("{ns}/{name}"),
            format!("{pods} here: the {kind} is down until a new one is ready"),
        );
    }

    for p in &alive {
        let volumes = p.spec.as_ref().and_then(|s| s.volumes.as_ref()).into_iter().flatten();
        let names: Vec<&str> =
            volumes.filter(|v| v.empty_dir.is_some() || v.ephemeral.is_some()).map(|v| v.name.as_str()).collect();
        if !names.is_empty() {
            let (what, verb) = if names.len() == 1 { ("volume", "is") } else { ("volumes", "are") };
            push(
                "data",
                Severity::Warn,
                object(p),
                format!("temporary {what} {} {verb} deleted with the pod", names.join(", ")),
            );
        }
    }
    // Stable: within a severity, in the order of the checks.
    findings.sort_by_key(|f| std::cmp::Reverse(f.severity));
    Report {
        node: node.to_string(),
        checked: Timestamp::now().to_zoned(jiff::tz::TimeZone::system()).strftime("%H:%M:%S").to_string(),
        evicts: evicted.len(),
        refused,
        waiting,
        lost,
        daemonset_pods,
        static_pods,
        findings,
        unchecked,
    }
}

/// Read what [`check`] needs and check `node`.
pub async fn run(kube: &Kube, node: &str) -> Result<Report> {
    if node.is_empty() {
        return Err(anyhow!("a node name is needed"));
    }
    let c = &kube.client;
    // The node itself first: a wrong name must not read as an empty node.
    Api::<Node>::all(c.clone()).get(node).await.map_err(|e| anyhow!("node {node}: {}", short_error(e)))?;
    let lp = ListParams::default();
    let (pods, nodes, budgets) =
        (Api::<Pod>::all(c.clone()), Api::<Node>::all(c.clone()), Api::<PodDisruptionBudget>::all(c.clone()));
    let (pods, nodes, budgets) = tokio::join!(pods.list(&lp), nodes.list(&lp), budgets.list(&lp));
    let pods = pods.map_err(|e| anyhow!("listing pods: {}", short_error(e)))?.items;
    let wanted: BTreeSet<(String, String)> = pods
        .iter()
        .filter(|p| on(p) == Some(node) && stays(p).is_none() && !finished(p))
        .flat_map(|p| claims(p).map(|c| (ns(p).to_string(), c.to_string())))
        .collect();
    let read = join_all(wanted.into_iter().map(|key| async move {
        let claim = Api::<PersistentVolumeClaim>::namespaced(c.clone(), &key.0).get_opt(&key.1).await?;
        let volume = claim.and_then(|c| c.spec).and_then(|s| s.volume_name).filter(|v| !v.is_empty());
        let Some(volume) = volume else { return Ok(None) };
        let pv = Api::<PersistentVolume>::all(c.clone()).get_opt(&volume).await?;
        Ok::<_, kube::Error>(pv.map(|pv| (key, pv)))
    }))
    .await;
    let mut volumes = HashMap::new();
    let mut volume_error = None;
    for r in read {
        match r {
            Ok(found) => volumes.extend(found),
            Err(e) => volume_error = Some(short_error(e)),
        }
    }
    let input = Input {
        pods,
        nodes: nodes.map(|l| l.items).map_err(short_error),
        budgets: budgets.map(|l| l.items).map_err(short_error),
        volumes,
        volume_error,
    };
    Ok(check(node, &input))
}

/// ctrl-k: what the check reads, and the kubectl commands nearest to it.
pub fn explain(c: &Cmds, node: &str) -> Vec<Item> {
    let n = q(node);
    vec![
        note(
            "Worked out by podlight from reads only; nothing is evicted to find out. It reads every pod, the nodes and the PodDisruptionBudgets:",
        ),
        c.kubectl(&format!("get pods -A -o wide --field-selector spec.nodeName={n}")),
        c.kubectl("get pods -A"),
        c.kubectl("describe nodes"),
        c.kubectl("get poddisruptionbudgets -A"),
        note("and the claims and volumes the node's pods mount:"),
        c.kubectl("get pvc -A"),
        c.kubectl("get pv"),
        note("kubectl's own preview asks the API server, as evictions that change nothing:"),
        c.kubectl(&format!("drain {n} --ignore-daemonsets --delete-emptydir-data --force --dry-run=server")),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// A ready pod of a ReplicaSet `NAME-abc` on node `a`.
    fn pod(name: &str) -> Value {
        json!({
            "metadata": {
                "name": format!("{name}-1"), "namespace": "shop", "labels": { "app": name, "pod-template-hash": "abc" },
                "ownerReferences": [
                    { "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": format!("{name}-abc"), "uid": "u", "controller": true }
                ],
            },
            "spec": { "nodeName": "a", "containers": [{ "name": "c" }] },
            "status": { "phase": "Running", "conditions": [{ "type": "Ready", "status": "True" }] },
        })
    }

    fn with(mut v: Value, path: &str, to: Value) -> Value {
        *v.pointer_mut(path).unwrap() = to;
        v
    }

    fn set(mut v: Value, parent: &str, key: &str, to: Value) -> Value {
        v.pointer_mut(parent).unwrap()[key] = to;
        v
    }

    fn node(name: &str, cpu: &str) -> Value {
        json!({
            "metadata": { "name": name, "labels": { "kubernetes.io/hostname": name } },
            "status": { "allocatable": { "cpu": cpu, "memory": "8Gi", "pods": "110" } },
        })
    }

    fn budget(name: &str, selector: Value, allowed: i32) -> Value {
        json!({
            "metadata": { "name": name, "namespace": "shop", "generation": 1 },
            "spec": { "selector": selector },
            "status": {
                "observedGeneration": 1, "disruptionsAllowed": allowed, "currentHealthy": 1, "desiredHealthy": 2, "expectedPods": 2
            },
        })
    }

    fn app(name: &str) -> Value {
        json!({ "matchLabels": { "app": name } })
    }

    fn input(pods: Vec<Value>, budgets: Vec<Value>, nodes: Vec<Value>) -> Input {
        fn all<T: serde::de::DeserializeOwned>(v: Vec<Value>) -> Vec<T> {
            v.into_iter().map(|v| serde_json::from_value(v).unwrap()).collect()
        }
        Input {
            pods: all(pods),
            nodes: Ok(all(nodes)),
            budgets: Ok(all(budgets)),
            volumes: HashMap::new(),
            volume_error: None,
        }
    }

    fn two() -> Vec<Value> {
        vec![node("a", "4"), node("b", "4")]
    }

    /// The checks that found something, as `check object`.
    fn found(r: &Report) -> Vec<String> {
        r.findings.iter().map(|f| format!("{} {}", f.check, f.object)).collect()
    }

    /// Another ready pod of the same workload, elsewhere, so it is not `down`.
    fn elsewhere(name: &str) -> Value {
        with(with(pod(name), "/spec/nodeName", json!("b")), "/metadata/name", json!(format!("{name}-2")))
    }

    fn refusals(p: Value, budgets: Vec<Value>) -> usize {
        check("a", &input(vec![p, elsewhere("web")], budgets, two())).refused
    }

    #[test]
    fn refused_as_the_eviction_api_does() {
        let none = || vec![budget("web", app("web"), 0)];
        assert_eq!(refusals(pod("web"), none()), 1);
        assert_eq!(refusals(pod("web"), vec![budget("web", app("web"), 1)]), 0);
        assert_eq!(refusals(pod("web"), vec![budget("other", app("other"), 0)]), 0);
        assert_eq!(refusals(pod("web"), vec![budget("all", json!({}), 0)]), 1, "an empty selector takes every pod");
        assert_eq!(refusals(pod("web"), vec![budget("no", Value::Null, 0)]), 0, "no selector takes none");
        let far = with(budget("web", app("web"), 0), "/metadata/namespace", json!("other"));
        assert_eq!(refusals(pod("web"), vec![far]), 0, "another namespace's budget");
        // Pending, done, or being deleted: not asked.
        for phase in ["Pending", "Succeeded", "Failed"] {
            assert_eq!(refusals(with(pod("web"), "/status/phase", json!(phase)), none()), 0, "{phase}");
        }
        let going = set(pod("web"), "/metadata", "deletionTimestamp", json!("2026-01-01T00:00:00Z"));
        assert_eq!(refusals(going, none()), 0);
        // Two budgets: never, even when both allow it.
        let both = vec![budget("web", app("web"), 5), budget("all", json!({}), 5)];
        assert_eq!(refusals(pod("web"), both), 1);
        // Not ready: by the policy, or when enough others are healthy.
        let sick = || with(pod("web"), "/status/conditions/0/status", json!("False"));
        assert_eq!(refusals(sick(), none()), 1);
        let always = set(budget("web", app("web"), 0), "/spec", "unhealthyPodEvictionPolicy", json!("AlwaysAllow"));
        assert_eq!(refusals(sick(), vec![always.clone()]), 0);
        assert_eq!(refusals(pod("web"), vec![always]), 1, "the policy is for pods that are not ready");
        let healthy = with(budget("web", app("web"), 0), "/status/currentHealthy", json!(2));
        assert_eq!(refusals(sick(), vec![healthy.clone()]), 0);
        assert_eq!(refusals(sick(), vec![with(healthy, "/status/desiredHealthy", json!(0))]), 1);
        // The budget changed and its status is not worked out yet.
        let behind = with(budget("web", app("web"), 5), "/metadata/generation", json!(2));
        assert_eq!(refusals(pod("web"), vec![behind]), 1);
    }

    #[test]
    fn a_budget_that_lets_some_go() {
        let more = |n: usize| with(pod("web"), "/metadata/name", json!(format!("web-x{n}")));
        let i = input(vec![more(1), more(2), more(3), elsewhere("web")], vec![budget("web", app("web"), 1)], two());
        let r = check("a", &i);
        assert_eq!((r.evicts, r.refused, r.waiting), (3, 0, 2));
        assert_eq!(found(&r), ["in turns shop/web"]);
        assert!(r.findings[0].text.contains("1 of its 3 pods here go at a time"), "{}", r.findings[0].text);
        assert_eq!(r.verdict().0, Severity::Warn);
        assert_eq!(r.counts(), " As checked: 2 pods may be refused until others are replaced.");
        // With no pod elsewhere either, the ones refused keep it up.
        let i = input(vec![more(1), more(2)], vec![budget("web", app("web"), 1)], two());
        assert_eq!(found(&check("a", &i)), ["in turns shop/web"]);
        let i = input(vec![more(1)], vec![budget("web", app("web"), 0)], two());
        assert_eq!(found(&check("a", &i)), ["refused shop/web-x1"]);
    }

    #[test]
    fn what_stays_is_lost_or_goes_down() {
        let bare =
            |name: &str| set(with(pod(name), "/metadata/ownerReferences", json!([])), "/metadata", "name", json!(name));
        let ds = with(pod("agent"), "/metadata/ownerReferences/0/kind", json!("DaemonSet"));
        let mirror = with(pod("etcd"), "/metadata/ownerReferences/0/kind", json!("Node"));
        let mirror = set(mirror, "/metadata", "annotations", json!({ "kubernetes.io/config.mirror": "x" }));
        let done = with(bare("done"), "/status/phase", json!("Succeeded"));
        let job = with(pod("batch"), "/metadata/ownerReferences/0/kind", json!("Job"));
        let cache = set(pod("cache"), "/spec", "volumes", json!([{ "name": "tmp", "emptyDir": {} }]));
        let pods = vec![ds, mirror, done, job, bare("debug"), cache, elsewhere("cache"), pod("web")];
        let r = check("a", &input(pods, vec![], two()));
        assert_eq!((r.daemonset_pods, r.static_pods, r.evicts, r.lost), (1, 1, 5, 1));
        assert_eq!(found(&r), ["lost shop/debug", "down shop/web", "data shop/cache-1"]);
        // During a rollout the new ReplicaSet's ready pod counts.
        let newer = with(
            set(elsewhere("web"), "/metadata/labels", "pod-template-hash", json!("def")),
            "/metadata/ownerReferences/0/name",
            json!("web-def"),
        );
        assert!(found(&check("a", &input(vec![pod("web"), newer], vec![], two()))).is_empty());
    }

    #[test]
    fn a_volume_only_this_node_can_use() {
        let claim = json!([{ "name": "data", "persistentVolumeClaim": { "claimName": "data" } }]);
        let p = set(pod("db"), "/spec", "volumes", claim);
        let mut i = input(vec![p, elsewhere("db")], vec![], two());
        let pv = |host: &str| -> PersistentVolume {
            serde_json::from_value(json!({ "metadata": { "name": "pv" }, "spec": { "nodeAffinity": { "required": {
                "nodeSelectorTerms": [{ "matchExpressions": [
                    { "key": "kubernetes.io/hostname", "operator": "In", "values": ["a", host] }
                ] }]
            } } } }))
            .unwrap()
        };
        i.volumes.insert(("shop".into(), "data".into()), pv("a"));
        assert_eq!(found(&check("a", &i)), ["local data shop/db-1"]);
        i.volumes.insert(("shop".into(), "data".into()), pv("b"));
        assert!(found(&check("a", &i)).is_empty(), "node b can use it too");
    }

    #[test]
    fn room_on_the_other_nodes() {
        let asks = |name: &str, cpu: &str| {
            set(pod(name), "/spec/containers/0", "resources", json!({ "requests": { "cpu": cpu } }))
        };
        let far = |name: &str| elsewhere(name);
        // Each fits alone, both do not: the smaller one is left over.
        let pods = vec![asks("big", "3"), asks("small", "2"), far("big"), far("small")];
        let r = check("a", &input(pods.clone(), vec![], two()));
        assert_eq!(found(&r), ["no room shop/small-1"]);
        assert!(r.findings[0].text.contains("b: needs 2 CPU, 1 free"), "{}", r.findings[0].text);
        let three = vec![node("a", "4"), node("b", "4"), node("c", "2")];
        assert!(found(&check("a", &input(pods.clone(), vec![], three))).is_empty());
        // A taint, a selector, and no other node at all.
        let tainted = set(node("b", "4"), "", "spec", json!({ "taints": [{ "key": "gpu", "effect": "NoSchedule" }] }));
        let r = check("a", &input(vec![pod("web"), far("web")], vec![], vec![node("a", "4"), tainted]));
        assert!(r.findings[0].text.contains("b: taint gpu:NoSchedule not tolerated"), "{}", r.findings[0].text);
        let picky = set(pod("web"), "/spec", "nodeSelector", json!({ "disk": "ssd" }));
        assert_eq!(found(&check("a", &input(vec![picky, far("web")], vec![], two()))), ["no room shop/web-1"]);
        let r = check("a", &input(vec![pod("web"), far("web")], vec![], vec![node("a", "4")]));
        assert!(r.findings[0].text.contains("there is no other node"));
    }

    #[test]
    fn a_check_not_made_is_never_clear() {
        let mut i = input(vec![pod("web"), elsewhere("web")], vec![], two());
        assert_eq!(check("a", &i).verdict().0, Severity::Ok);
        i.budgets = Err("forbidden".into());
        let r = check("a", &i);
        assert_eq!(r.verdict().0, Severity::Warn);
        assert!(r.render().contains("▲ not checked: what PodDisruptionBudgets refuse (forbidden)"), "{}", r.render());
        i.nodes = Err("forbidden".into());
        assert_eq!(check("a", &i).unchecked.len(), 2);
        let mut i = input(vec![pod("web")], vec![], two());
        i.budgets = Err("forbidden".into());
        assert!(check("a", &i).verdict().1.ends_with("(not everything was checked)"));
        assert_eq!(check("empty", &i).verdict().0, Severity::Ok, "nothing to evict there");
    }
}
