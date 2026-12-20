//! `why`: why a pod or a workload is not running. The answer is spread over
//! the pod's status, its events, the scheduler's message, the nodes' free
//! capacity, the previous container's log and the objects it refers to; this
//! puts it together as findings (a title, the evidence, the next step), in
//! the order things block a pod: scheduling, then creating the containers,
//! pulling images, crashing, readiness, deletion, and a finished pod.
//!
//! The checks are pure functions over what [`run`] fetched, so each one is
//! tested from fixtures. Secret values are never kept: only whether a Secret
//! and a key exist.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Result, anyhow};
use futures::future::join_all;
use jiff::{SignedDuration, Timestamp};
use k8s_openapi::{
    api::{
        apps::v1::ReplicaSet,
        core::v1::{
            ConfigMap, Container, ContainerStatus, Node, NodeSelector, PersistentVolumeClaim, Pod, PodSpec, Probe,
            Secret,
        },
        storage::v1::StorageClass,
    },
    apimachinery::pkg::util::intstr::IntOrString,
};
use kube::{
    Api,
    api::{ListParams, LogParams},
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    autoscale,
    explain::{Cmds, Item, note, q},
    gitops,
    k8s::{Kube, encode, short_error},
    metrics::{fmt_mem, parse_quantity},
    traffic,
};

/// How long to wait for a crashed container's log.
const LOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Lines of the crashed container's log shown with a crash.
pub const LOG_LINES: i64 = 20;
/// Nodes listed one by one for a pod that is not scheduled; the rest are counted.
const MAX_NODES: usize = 20;
/// A workload's pods that are not ready, checked one by one.
const MAX_PODS: usize = 5;
/// Event messages shown for one finding.
const MAX_MESSAGES: usize = 3;

/// What `why` explains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Pod,
    Deployment,
    StatefulSet,
    DaemonSet,
    ReplicaSet,
    Job,
    /// An Application, Kustomization or HelmRelease: why it does not sync.
    Gitops(gitops::Kind),
    /// A Gateway, a route or an Ingress: where a request stops.
    Traffic(traffic::Kind),
    /// An autoscaler: why it does not scale.
    Scaler(autoscale::Kind),
}

impl Kind {
    /// From a Kind as the API names it (`Deployment`).
    pub fn of(kind: &str) -> Option<Self> {
        Some(match kind {
            "Pod" => Kind::Pod,
            "Deployment" => Kind::Deployment,
            "StatefulSet" => Kind::StatefulSet,
            "DaemonSet" => Kind::DaemonSet,
            "ReplicaSet" => Kind::ReplicaSet,
            "Job" => Kind::Job,
            _ => return None,
        })
    }

    /// From a resource: its group tells a Flux Kustomization from others of that name.
    pub fn of_resource(group: &str, kind: &str) -> Option<Self> {
        match group {
            "" | "apps" | "batch" => Kind::of(kind),
            _ => gitops::Kind::of(group, kind)
                .map(Kind::Gitops)
                .or_else(|| traffic::Kind::of(group, kind).map(Kind::Traffic))
                .or_else(|| autoscale::Kind::of(group, kind).map(Kind::Scaler)),
        }
    }

    /// From a name kubectl takes: `pod`, `pods`, `po`, `deploy`, `sts`...
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.to_ascii_lowercase();
        let s = s.split('.').next().unwrap_or_default();
        Some(match s {
            "pod" | "pods" | "po" => Kind::Pod,
            "deployment" | "deployments" | "deploy" => Kind::Deployment,
            "statefulset" | "statefulsets" | "sts" => Kind::StatefulSet,
            "daemonset" | "daemonsets" | "ds" => Kind::DaemonSet,
            "replicaset" | "replicasets" | "rs" => Kind::ReplicaSet,
            "job" | "jobs" => Kind::Job,
            _ => {
                return gitops::Kind::parse(s)
                    .map(Kind::Gitops)
                    .or_else(|| traffic::Kind::parse(s).map(Kind::Traffic))
                    .or_else(|| autoscale::Kind::parse(s).map(Kind::Scaler));
            }
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Pod => "Pod",
            Kind::Deployment => "Deployment",
            Kind::StatefulSet => "StatefulSet",
            Kind::DaemonSet => "DaemonSet",
            Kind::ReplicaSet => "ReplicaSet",
            Kind::Job => "Job",
            Kind::Gitops(k) => k.name(),
            Kind::Traffic(k) => k.name(),
            Kind::Scaler(k) => k.name(),
        }
    }

    /// As kubectl names it, lower case.
    pub fn kubectl(self) -> &'static str {
        match self {
            Kind::Pod => "pod",
            Kind::Deployment => "deployment",
            Kind::StatefulSet => "statefulset",
            Kind::DaemonSet => "daemonset",
            Kind::ReplicaSet => "replicaset",
            Kind::Job => "job",
            Kind::Gitops(gitops::Kind::Application) => "application",
            Kind::Gitops(gitops::Kind::Kustomization) => "kustomization",
            Kind::Gitops(gitops::Kind::HelmRelease) => "helmrelease",
            Kind::Traffic(k) => k.lower(),
            Kind::Scaler(k) => k.lower(),
        }
    }

    fn api_path(self, ns: &str, name: &str) -> String {
        let (group, plural) = match self {
            Kind::Pod => ("/api/v1", "pods"),
            Kind::Deployment => ("/apis/apps/v1", "deployments"),
            Kind::StatefulSet => ("/apis/apps/v1", "statefulsets"),
            Kind::DaemonSet => ("/apis/apps/v1", "daemonsets"),
            Kind::ReplicaSet => ("/apis/apps/v1", "replicasets"),
            Kind::Job => ("/apis/batch/v1", "jobs"),
            // Read by their own modules, which find the version.
            Kind::Gitops(k) => ("", k.plural()),
            Kind::Traffic(k) => ("", k.plural()),
            Kind::Scaler(k) => ("", k.plural()),
        };
        format!("{group}/namespaces/{}/{plural}/{}", encode(ns), encode(name))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Ok,
    Info,
    Warn,
    Error,
}

/// The next step, said for each place the findings are shown: the terminal
/// names keys, the web page its buttons, MCP its tools.
#[derive(Clone, Debug, PartialEq)]
pub struct Next {
    pub tui: String,
    pub web: String,
    pub mcp: String,
}

pub(crate) fn next(tui: impl Into<String>, web: impl Into<String>, mcp: impl Into<String>) -> Option<Next> {
    Some(Next { tui: tui.into(), web: web.into(), mcp: mcp.into() })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Tui,
    Web,
    Mcp,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Finding {
    /// What it is about: `pod/web-7d9c`, `deployment/web`.
    pub object: String,
    /// A short name for the check: `unschedulable`, `crash`, `probe`...
    pub check: &'static str,
    pub severity: Severity,
    pub title: String,
    pub evidence: Vec<String>,
    pub next: Option<Next>,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub kind: Kind,
    pub namespace: String,
    pub name: String,
    pub findings: Vec<Finding>,
}

impl Report {
    /// `pod/web-7d9c`
    pub fn target(&self) -> String {
        format!("{}/{}", self.kind.kubectl(), self.name)
    }

    pub fn title(&self) -> String {
        format!("Why({})", self.target())
    }

    /// The findings as JSON, the next step said for `s`.
    pub fn to_json(&self, s: Surface) -> Value {
        let findings: Vec<Value> = self
            .findings
            .iter()
            .map(|f| {
                json!({
                    "object": f.object,
                    "check": f.check,
                    "severity": f.severity,
                    "title": f.title,
                    "evidence": f.evidence,
                    "next": f.next.as_ref().map(|n| next_for(n, s)),
                })
            })
            .collect();
        json!({ "kind": self.kind.name(), "namespace": self.namespace, "name": self.name, "findings": findings })
    }

    /// The findings as text: a title line marked by severity (`✗` error,
    /// `▲` warning, `•` info, `✓` fine), the evidence indented, then
    /// `→ next step`. A workload's pods each get a `▸ pod/NAME` header.
    pub fn render(&self, s: Surface) -> String {
        let mut out = Vec::new();
        let target = self.target();
        let mut object = target.clone();
        for f in &self.findings {
            if f.object != object {
                object = f.object.clone();
                if !out.is_empty() {
                    out.push(String::new());
                }
                out.push(format!("▸ {object}"));
            } else if !out.is_empty() {
                out.push(String::new());
            }
            out.push(format!("{} {}", mark(f.severity), f.title));
            for e in &f.evidence {
                for line in e.lines() {
                    out.push(format!("    {line}"));
                }
            }
            if let Some(n) = &f.next {
                out.push(format!("  → {}", next_for(n, s)));
            }
        }
        out.join("\n")
    }
}

fn next_for(n: &Next, s: Surface) -> &str {
    match s {
        Surface::Tui => &n.tui,
        Surface::Web => &n.web,
        Surface::Mcp => &n.mcp,
    }
}

/// The mark in front of a finding's title, by severity.
pub fn mark(s: Severity) -> &'static str {
    match s {
        Severity::Error => "✗",
        Severity::Warn => "▲",
        Severity::Info => "•",
        Severity::Ok => "✓",
    }
}

// ----- inputs -----

/// One event, as the checks read it.
#[derive(Clone, Debug, Default)]
pub struct Ev {
    pub kind: String,
    pub name: String,
    /// `spec.containers{web}` for an event about one container.
    pub field_path: String,
    pub reason: String,
    pub message: String,
    pub count: i64,
    pub last: Option<Timestamp>,
}

impl Ev {
    pub fn from_value(e: &Value) -> Self {
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let count = crate::events::event_count(e);
        Ev {
            kind: s(&e["involvedObject"]["kind"]),
            name: s(&e["involvedObject"]["name"]),
            field_path: s(&e["involvedObject"]["fieldPath"]),
            reason: s(&e["reason"]),
            message: s(&e["message"]).trim().trim_start_matches("(combined from similar events): ").to_string(),
            count,
            last: crate::events::event_time(e),
        }
    }

    /// The container it is about, from its field path.
    fn container(&self) -> Option<&str> {
        let p = &self.field_path;
        let start = p.find('{')? + 1;
        let end = p[start..].find('}')? + start;
        Some(&p[start..end])
    }
}

/// An object looked up by name: found (with what the checks need of it),
/// not there, or not readable.
#[derive(Clone, Debug)]
pub enum Lookup<T> {
    Found(T),
    Missing,
    Error(String),
}

/// The requests of the unfinished pods on one node.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Used {
    /// Cores.
    pub cpu: f64,
    /// Bytes.
    pub mem: f64,
    pub pods: usize,
}

/// What the checks read besides the pod itself; each part fetched only when
/// a pod needs it ([`needs`]). `Err` is why it could not be read.
#[derive(Default)]
pub struct Cluster {
    pub nodes: Option<Result<Vec<Node>, String>>,
    pub used: Option<Result<HashMap<String, Used>, String>>,
    pub claims: HashMap<String, Lookup<PersistentVolumeClaim>>,
    pub classes: Option<Result<Vec<StorageClass>, String>>,
    /// Keys of each ConfigMap and Secret named (never their values).
    pub config_maps: HashMap<String, Lookup<BTreeSet<String>>>,
    pub secrets: HashMap<String, Lookup<BTreeSet<String>>>,
}

/// One pod and what was fetched about it.
pub struct PodInput {
    pub pod: Pod,
    pub events: Result<Vec<Ev>, String>,
    /// The crashed container's last lines, by container.
    pub previous: HashMap<String, Result<Vec<String>, String>>,
    /// The last memory reading, by container (bytes).
    pub memory: HashMap<String, f64>,
}

/// What to fetch for a pod.
#[derive(Debug, Default, PartialEq)]
pub struct Needs {
    /// Every node and the requests on each (not scheduled).
    pub nodes: bool,
    /// Only its own node (stuck terminating).
    pub own_node: Option<String>,
    pub claims: Vec<String>,
    pub config_maps: Vec<String>,
    pub secrets: Vec<String>,
    /// Containers whose crashed run's log is read, and whether that is the
    /// previous container (it runs again) or still the current one (it waits
    /// to restart, and the kubelet serves the run that ended).
    pub previous: Vec<(String, bool)>,
    pub memory: bool,
}

pub(crate) fn phase(p: &Pod) -> &str {
    p.status.as_ref().and_then(|s| s.phase.as_deref()).unwrap_or("")
}

fn statuses(p: &Pod) -> impl Iterator<Item = (&ContainerStatus, bool)> {
    let st = p.status.as_ref();
    let init = st.into_iter().flat_map(|s| s.init_container_statuses.iter().flatten()).map(|c| (c, true));
    let app = st.into_iter().flat_map(|s| s.container_statuses.iter().flatten()).map(|c| (c, false));
    init.chain(app)
}

fn waiting_reason(c: &ContainerStatus) -> &str {
    c.state.as_ref().and_then(|s| s.waiting.as_ref()).and_then(|w| w.reason.as_deref()).unwrap_or("")
}

fn unscheduled(p: &Pod) -> bool {
    phase(p) == "Pending" && p.spec.as_ref().and_then(|s| s.node_name.as_deref()).is_none_or(str::is_empty)
}

const PULL_REASONS: [&str; 4] = ["ErrImagePull", "ImagePullBackOff", "InvalidImageName", "ErrImageNeverPull"];

/// Whether the containers are still being created: config and mounts matter.
fn creating(p: &Pod) -> bool {
    let waiting =
        statuses(p).any(|(c, _)| matches!(waiting_reason(c), "CreateContainerConfigError" | "ContainerCreating"));
    waiting || (phase(p) == "Pending" && !unscheduled(p))
}

/// What [`check_pod`] needs fetched for `p`.
pub fn needs(p: &Pod, now: Timestamp) -> Needs {
    let mut n = Needs::default();
    let Some(spec) = &p.spec else { return n };
    if p.metadata.deletion_timestamp.is_some() {
        if stuck_since(p, now).is_some() {
            n.own_node = spec.node_name.clone().filter(|s| !s.is_empty());
        }
        return n;
    }
    if unscheduled(p) {
        n.nodes = true;
        n.claims = claims_of(p);
    } else if phase(p) == "Pending" {
        n.claims = claims_of(p);
    }
    if creating(p) {
        for r in refs(spec) {
            let list = if r.secret { &mut n.secrets } else { &mut n.config_maps };
            if !list.contains(&r.name) {
                list.push(r.name);
            }
        }
    }
    if statuses(p).any(|(c, _)| PULL_REASONS.contains(&waiting_reason(c))) {
        for s in spec.image_pull_secrets.iter().flatten() {
            if !n.secrets.contains(&s.name) {
                n.secrets.push(s.name.clone());
            }
        }
    }
    if !matches!(phase(p), "Succeeded") {
        let gone = p
            .status
            .as_ref()
            .and_then(|s| s.reason.as_deref())
            .is_some_and(|r| matches!(r, "Evicted" | "Terminated" | "NodeShutdown" | "NodeLost" | "Shutdown"));
        for (c, _) in statuses(p) {
            // A container that failed and was not restarted (`restartPolicy: Never`)
            // still has the run that ended as its current log.
            // Not when the container is gone with its log: an evicted pod, or a
            // node shut down or lost.
            let failed_now = terminated(c)
                .is_some_and(|t| t.exit_code != 0 && t.reason.as_deref() != Some("ContainerStatusUnknown"))
                && !gone;
            if c.restart_count > 0 || last_terminated(c).is_some() || failed_now {
                let again = c.state.as_ref().is_some_and(|s| s.running.is_some());
                n.previous.push((c.name.clone(), again));
            }
            let oom =
                |t: &k8s_openapi::api::core::v1::ContainerStateTerminated| t.reason.as_deref() == Some("OOMKilled");
            if terminated(c).is_some_and(oom) || last_terminated(c).is_some_and(oom) {
                n.memory = true;
            }
        }
    }
    n
}

/// The PVCs a pod mounts: named ones, and generic ephemeral volumes' (`POD-VOLUME`).
fn claims_of(p: &Pod) -> Vec<String> {
    let pod = p.metadata.name.as_deref().unwrap_or_default();
    let vols = p.spec.iter().flat_map(|s| s.volumes.iter().flatten());
    vols.filter_map(|v| {
        if let Some(c) = &v.persistent_volume_claim {
            Some(c.claim_name.clone())
        } else {
            v.ephemeral.as_ref().map(|_| format!("{pod}-{}", v.name))
        }
    })
    .collect()
}

/// A ConfigMap or Secret a pod refers to, and from where.
#[derive(Clone, Debug, PartialEq)]
struct Ref {
    secret: bool,
    name: String,
    /// A key that must be in it.
    key: Option<String>,
    /// `env FOO of container web`, `volume cfg`.
    from: String,
}

/// The ConfigMaps and Secrets a pod needs to start (optional ones left out).
fn refs(spec: &PodSpec) -> Vec<Ref> {
    let mut out = Vec::new();
    let mut add = |secret: bool, name: &str, key: Option<&str>, optional: Option<bool>, from: String| {
        if optional != Some(true) && !name.is_empty() {
            out.push(Ref { secret, name: name.to_string(), key: key.map(str::to_string), from });
        }
    };
    for v in spec.volumes.iter().flatten() {
        let from = format!("volume {}", v.name);
        if let Some(c) = &v.config_map {
            add(false, &c.name, None, c.optional, from.clone());
            for i in c.items.iter().flatten() {
                add(false, &c.name, Some(&i.key), c.optional, from.clone());
            }
        }
        if let Some(s) = &v.secret {
            let name = s.secret_name.as_deref().unwrap_or_default();
            add(true, name, None, s.optional, from.clone());
            for i in s.items.iter().flatten() {
                add(true, name, Some(&i.key), s.optional, from.clone());
            }
        }
        for src in v.projected.as_ref().and_then(|p| p.sources.as_ref()).into_iter().flatten() {
            if let Some(c) = &src.config_map {
                add(false, &c.name, None, c.optional, from.clone());
                for i in c.items.iter().flatten() {
                    add(false, &c.name, Some(&i.key), c.optional, from.clone());
                }
            }
            if let Some(s) = &src.secret {
                add(true, &s.name, None, s.optional, from.clone());
                for i in s.items.iter().flatten() {
                    add(true, &s.name, Some(&i.key), s.optional, from.clone());
                }
            }
        }
    }
    let containers =
        spec.init_containers.iter().flatten().map(|c| (c, true)).chain(spec.containers.iter().map(|c| (c, false)));
    for (c, init) in containers {
        let who = format!("{}container {}", if init { "init " } else { "" }, c.name);
        for e in c.env.iter().flatten() {
            let Some(v) = &e.value_from else { continue };
            if let Some(k) = &v.config_map_key_ref {
                add(false, &k.name, Some(&k.key), k.optional, format!("env {} of {who}", e.name));
            }
            if let Some(k) = &v.secret_key_ref {
                add(true, &k.name, Some(&k.key), k.optional, format!("env {} of {who}", e.name));
            }
        }
        for e in c.env_from.iter().flatten() {
            if let Some(k) = &e.config_map_ref {
                add(false, &k.name, None, k.optional, format!("envFrom of {who}"));
            }
            if let Some(k) = &e.secret_ref {
                add(true, &k.name, None, k.optional, format!("envFrom of {who}"));
            }
        }
    }
    out
}

// ----- formatting -----

fn ago(now: Timestamp, t: Timestamp) -> String {
    let s = now.duration_since(t).as_secs().max(0);
    match s {
        s if s < 120 => format!("{s}s"),
        s if s < 3600 * 2 => format!("{}m", s / 60),
        s if s < 86400 * 2 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

/// Cores, with at most two decimals: `2`, `0.4`, `0.25`.
fn cores(c: f64) -> String {
    let s = format!("{:.2}", c);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn quantity(m: Option<&BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>>, k: &str) -> f64 {
    m.and_then(|m| m.get(k)).and_then(|q| parse_quantity(&q.0)).unwrap_or(0.0)
}

/// A pod's requests as the scheduler counts them: the containers' sum with
/// the sidecars' (init containers with `restartPolicy: Always`, which keep
/// running), or the largest init container's with the sidecars started before
/// it when that is more. A request set for the whole pod (`spec.resources`)
/// takes the place of that, each resource on its own. Then the pod's overhead
/// (its RuntimeClass) on top.
pub fn pod_requests(spec: &PodSpec) -> (f64, f64) {
    let req = |c: &Container| {
        let r = c.resources.as_ref().and_then(|r| r.requests.as_ref());
        (quantity(r, "cpu"), quantity(r, "memory"))
    };
    let (mut cpu, mut mem) = spec.containers.iter().map(req).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1));
    let (mut side_cpu, mut side_mem, mut init_cpu, mut init_mem) = (0.0, 0.0, 0.0f64, 0.0f64);
    for c in spec.init_containers.iter().flatten() {
        let (c_cpu, c_mem) = req(c);
        if c.restart_policy.as_deref() == Some("Always") {
            (side_cpu, side_mem) = (side_cpu + c_cpu, side_mem + c_mem);
        } else {
            init_cpu = init_cpu.max(c_cpu + side_cpu);
            init_mem = init_mem.max(c_mem + side_mem);
        }
    }
    cpu = (cpu + side_cpu).max(init_cpu);
    mem = (mem + side_mem).max(init_mem);
    let whole = spec.resources.as_ref().and_then(|r| r.requests.as_ref());
    let set = |k: &str| whole.is_some_and(|m| m.contains_key(k)).then(|| quantity(whole, k));
    (cpu, mem) = (set("cpu").unwrap_or(cpu), set("memory").unwrap_or(mem));
    let overhead = spec.overhead.as_ref();
    (cpu + quantity(overhead, "cpu"), mem + quantity(overhead, "memory"))
}

/// The requests of the unfinished pods on each node.
pub fn used_by_node(pods: &[Pod]) -> HashMap<String, Used> {
    let mut out: HashMap<String, Used> = HashMap::new();
    for p in pods {
        if matches!(phase(p), "Succeeded" | "Failed") {
            continue;
        }
        let Some(spec) = &p.spec else { continue };
        let Some(node) = spec.node_name.as_deref().filter(|n| !n.is_empty()) else { continue };
        let (cpu, mem) = pod_requests(spec);
        let u = out.entry(node.to_string()).or_default();
        u.cpu += cpu;
        u.mem += mem;
        u.pods += 1;
    }
    out
}

fn tolerates(spec: &PodSpec, key: &str, value: &str, effect: &str) -> bool {
    spec.tolerations.iter().flatten().any(|t| {
        let effect_ok = t.effect.as_deref().is_none_or(|e| e.is_empty() || e == effect);
        let tkey = t.key.as_deref().unwrap_or_default();
        let key_ok = tkey.is_empty() || tkey == key;
        let value_ok = match t.operator.as_deref() {
            Some("Exists") => true,
            _ => !tkey.is_empty() && t.value.as_deref().unwrap_or_default() == value,
        };
        effect_ok && key_ok && value_ok
    })
}

/// One selector requirement against a label's value (`None`: no such label).
/// `Gt` and `Lt` are for node selectors only; `netpol` uses it for label selectors too.
pub(crate) fn requirement_ok(op: &str, values: &[String], have: Option<&str>) -> bool {
    match op {
        "In" => have.is_some_and(|h| values.iter().any(|v| v == h)),
        "NotIn" => have.is_none_or(|h| !values.iter().any(|v| v == h)),
        "Exists" => have.is_some(),
        "DoesNotExist" => have.is_none(),
        "Gt" | "Lt" => {
            let (Some(h), Some(v)) =
                (have.and_then(|h| h.parse::<i64>().ok()), values.first().and_then(|v| v.parse::<i64>().ok()))
            else {
                return false;
            };
            if op == "Gt" { h > v } else { h < v }
        }
        _ => false,
    }
}

/// Whether a node matches the pod's required node affinity (any one term).
fn affinity_ok(spec: &PodSpec, node: &Node) -> bool {
    let Some(sel) = spec
        .affinity
        .as_ref()
        .and_then(|a| a.node_affinity.as_ref())
        .and_then(|a| a.required_during_scheduling_ignored_during_execution.as_ref())
    else {
        return true;
    };
    selects_node(sel, node)
}

/// Whether a node selector (a pod's required affinity, a volume's) takes a
/// node: any one of its terms.
pub(crate) fn selects_node(sel: &NodeSelector, node: &Node) -> bool {
    let labels = node.metadata.labels.clone().unwrap_or_default();
    let name = node.metadata.name.clone().unwrap_or_default();
    sel.node_selector_terms.iter().any(|term| {
        let exprs = term.match_expressions.iter().flatten().all(|r| {
            requirement_ok(&r.operator, r.values.as_deref().unwrap_or_default(), labels.get(&r.key).map(String::as_str))
        });
        let fields = term.match_fields.iter().flatten().all(|r| {
            let have = (r.key == "metadata.name").then_some(name.as_str());
            requirement_ok(&r.operator, r.values.as_deref().unwrap_or_default(), have)
        });
        let empty = term.match_expressions.as_ref().is_none_or(Vec::is_empty)
            && term.match_fields.as_ref().is_none_or(Vec::is_empty);
        !empty && exprs && fields
    })
}

/// A node's allocatable `cpu` (cores) or `memory` (bytes).
pub(crate) fn allocatable(node: &Node, key: &str) -> f64 {
    quantity(node.status.as_ref().and_then(|s| s.allocatable.as_ref()), key)
}

/// Why a node cannot take the pod, as (category, text); empty when it can,
/// as far as these checks see.
pub fn node_misfits(spec: &PodSpec, node: &Node, used: Option<&Used>) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let nspec = node.spec.as_ref();
    // A cordoned node also carries this taint; a pod that tolerates it (a
    // DaemonSet's) may still go there, as the scheduler allows. The taint is
    // said as "cordoned", not a second time as a taint.
    const UNSCHEDULABLE: &str = "node.kubernetes.io/unschedulable";
    if nspec.and_then(|s| s.unschedulable) == Some(true) && !tolerates(spec, UNSCHEDULABLE, "", "NoSchedule") {
        out.push(("cordoned", "cordoned".to_string()));
    }
    for t in nspec.and_then(|s| s.taints.as_ref()).into_iter().flatten() {
        if !matches!(t.effect.as_str(), "NoSchedule" | "NoExecute") || t.key == UNSCHEDULABLE {
            continue;
        }
        let value = t.value.as_deref().unwrap_or_default();
        if !tolerates(spec, &t.key, value, &t.effect) {
            let shown = if value.is_empty() { t.key.clone() } else { format!("{}={value}", t.key) };
            out.push(("taint", format!("taint {shown}:{} not tolerated", t.effect)));
        }
    }
    let labels = node.metadata.labels.clone().unwrap_or_default();
    for (k, v) in spec.node_selector.iter().flatten() {
        if labels.get(k) != Some(v) {
            out.push(("selector", format!("no label {k}={v}")));
        }
    }
    if !affinity_ok(spec, node) {
        out.push(("affinity", "does not match the required node affinity".to_string()));
    }
    let alloc = node.status.as_ref().and_then(|s| s.allocatable.as_ref());
    if let Some(used) = used.copied().or(Some(Used::default())).filter(|_| alloc.is_some()) {
        let (cpu, mem) = pod_requests(spec);
        let free_cpu = (quantity(alloc, "cpu") - used.cpu).max(0.0);
        let free_mem = (quantity(alloc, "memory") - used.mem).max(0.0);
        if cpu > free_cpu + 1e-9 {
            out.push(("cpu", format!("needs {} CPU, {} free", cores(cpu), cores(free_cpu))));
        }
        if mem > free_mem + 0.5 {
            out.push(("memory", format!("needs {} memory, {} free", fmt_mem(mem), fmt_mem(free_mem))));
        }
        let max_pods = quantity(alloc, "pods");
        if max_pods > 0.0 && used.pods as f64 >= max_pods {
            out.push(("pods", format!("has {} pods, its most", used.pods)));
        }
    }
    out
}

fn category_text(c: &str) -> &'static str {
    match c {
        "cordoned" => "cordoned",
        "taint" => "untolerated taint",
        "selector" => "nodeSelector not matched",
        "affinity" => "node affinity not matched",
        "cpu" => "too little CPU",
        "memory" => "too little memory",
        "pods" => "too many pods",
        _ => "other",
    }
}

// ----- checks -----

struct Ctx<'a> {
    object: String,
    now: Timestamp,
    events: &'a [Ev],
    /// Events could not be read: say so instead of "no recent events".
    events_error: Option<&'a str>,
    out: Vec<Finding>,
}

impl Ctx<'_> {
    fn push(
        &mut self,
        check: &'static str,
        severity: Severity,
        title: String,
        evidence: Vec<String>,
        next: Option<Next>,
    ) {
        self.out.push(Finding { object: self.object.clone(), check, severity, title, evidence, next });
    }

    fn no_events(&self) -> String {
        match self.events_error {
            Some(e) => format!("events could not be read: {e}"),
            None => "no recent events (they are kept about an hour)".into(),
        }
    }

    /// The latest events with one of `reasons`, newest first, a message once.
    fn latest(&self, reasons: &[&str], container: Option<&str>) -> Vec<&Ev> {
        let mut evs: Vec<&Ev> = self
            .events
            .iter()
            .filter(|e| reasons.contains(&e.reason.as_str()))
            .filter(|e| container.is_none_or(|c| e.container() == Some(c)))
            .collect();
        evs.sort_by_key(|e| std::cmp::Reverse(e.last));
        // A message once, even when only a generated pod name differs.
        let mut seen = HashSet::new();
        evs.retain(|e| seen.insert(same_message(&e.message)));
        evs
    }

    fn ev_line(&self, e: &Ev) -> String {
        let when = e.last.map(|t| format!(", last {} ago", ago(self.now, t))).unwrap_or_default();
        let times = if e.count > 1 {
            format!(" (×{}{when})", e.count)
        } else if when.is_empty() {
            String::new()
        } else {
            format!(" ({})", &when[2..])
        };
        format!("{}: {}{times}", e.reason, e.message)
    }
}

/// A message without the generated pod name in `pods "web-7d9c-x" is
/// forbidden`, so the same refusal for each try is said once.
fn same_message(m: &str) -> String {
    match m.find("pods \"") {
        Some(i) => {
            let rest = &m[i + 6..];
            let end = rest.find('"').map(|e| i + 6 + e).unwrap_or(m.len());
            format!("{}pods \"…{}", &m[..i], &m[end..])
        }
        None => m.to_string(),
    }
}

/// When the pod should have been gone: its deletion time (which already
/// includes the grace period) plus a minute, if that has passed.
fn stuck_since(p: &Pod, now: Timestamp) -> Option<Timestamp> {
    let del = p.metadata.deletion_timestamp.as_ref()?.0;
    (now.duration_since(del) > SignedDuration::from_secs(60)).then_some(del)
}

fn terminated(c: &ContainerStatus) -> Option<&k8s_openapi::api::core::v1::ContainerStateTerminated> {
    c.state.as_ref().and_then(|s| s.terminated.as_ref())
}

fn last_terminated(c: &ContainerStatus) -> Option<&k8s_openapi::api::core::v1::ContainerStateTerminated> {
    c.last_state.as_ref().and_then(|s| s.terminated.as_ref())
}

/// What a common exit code means.
pub fn exit_meaning(code: i32) -> Option<&'static str> {
    Some(match code {
        0 => "the process finished; the pod's restartPolicy starts it again",
        1 => "application error",
        2 => "misuse of a shell command",
        126 => "command not executable",
        127 => "command not found",
        128 => "the container could not start",
        137 => "killed (SIGKILL): out of memory, or a failed liveness probe",
        139 => "segmentation fault",
        143 => "terminated (SIGTERM)",
        _ => return None,
    })
}

fn container_label(name: &str, init: bool) -> String {
    if init { format!("Init container {name}") } else { format!("Container {name}") }
}

fn container_spec<'a>(spec: Option<&'a PodSpec>, name: &str) -> Option<&'a Container> {
    let spec = spec?;
    spec.containers.iter().chain(spec.init_containers.iter().flatten()).find(|c| c.name == name)
}

fn probe_text(p: &Probe) -> String {
    let port = |p: &IntOrString| match p {
        IntOrString::Int(i) => i.to_string(),
        IntOrString::String(s) => s.clone(),
    };
    let what = if let Some(h) = &p.http_get {
        format!(
            "{} GET {} on port {}",
            h.scheme.as_deref().unwrap_or("HTTP"),
            h.path.as_deref().unwrap_or("/"),
            port(&h.port)
        )
    } else if let Some(t) = &p.tcp_socket {
        format!("TCP port {}", port(&t.port))
    } else if let Some(e) = &p.exec {
        format!("exec {}", e.command.clone().unwrap_or_default().join(" "))
    } else if let Some(g) = &p.grpc {
        format!("gRPC port {}", g.port)
    } else {
        "no handler".into()
    };
    format!("{what}, every {}s, fails after {}", p.period_seconds.unwrap_or(10), p.failure_threshold.unwrap_or(3))
}

fn pull_next() -> Option<Next> {
    next(
        "`I` to set another image (on the workload, so new pods get it)",
        "More… → Set image… to set another image",
        "set_image to set another image",
    )
}

fn crash_next(oom: bool) -> Option<Next> {
    if oom {
        next(
            "`R` to raise the memory limit (on the workload, so new pods get it)",
            "More… → Resources… to raise the memory limit",
            "set_resources to raise the memory limit",
        )
    } else {
        next(
            "`l` on the pod for its whole log, `p` for the previous container's",
            "Logs tab for the whole log (check previous for the previous container's)",
            "logs for the whole log, or logs with previous=true for the previous container's",
        )
    }
}

/// Every check on one pod, in the order they block it.
pub fn check_pod(input: &PodInput, cl: &Cluster, now: Timestamp) -> Vec<Finding> {
    let p = &input.pod;
    let name = p.metadata.name.clone().unwrap_or_default();
    let (events, events_error) = match &input.events {
        Ok(e) => (e.as_slice(), None),
        Err(e) => (&[][..], Some(e.as_str())),
    };
    let mut cx = Ctx { object: format!("pod/{name}"), now, events, events_error, out: Vec::new() };
    let spec = p.spec.as_ref();
    let ph = phase(p);

    // 6. Being deleted: nothing else matters, and its containers stopping is expected.
    if let Some(del) = p.metadata.deletion_timestamp.as_ref() {
        check_terminating(&mut cx, p, del.0, cl);
        return cx.out;
    }

    // 1. Not scheduled.
    if unscheduled(p) {
        check_unscheduled(&mut cx, p, cl);
    }
    if ph == "Pending" {
        check_claims(&mut cx, p, cl);
    }

    // 2. Containers not created: missing ConfigMaps and Secrets, volumes.
    let mut reported = Vec::new();
    if creating(p)
        && let Some(spec) = spec
    {
        reported = check_refs(&mut cx, p, spec, cl);
    }
    if ph == "Pending" || creating(p) {
        let mounts: Vec<String> = cx
            .latest(&["FailedMount", "FailedAttachVolume"], None)
            .into_iter()
            .filter(|e| !reported.iter().any(|n: &String| e.message.contains(&format!("\"{n}\" not found"))))
            .take(MAX_MESSAGES)
            .map(|e| cx.ev_line(e))
            .collect();
        if !mounts.is_empty() {
            cx.push(
                "mount",
                Severity::Error,
                "A volume will not mount".into(),
                mounts,
                next(
                    "`E` for the pod's events; `:pvc` for its claims",
                    "Events tab for the pod's events",
                    "events for the pod, and list_resources pvc",
                ),
            );
        }
    }

    // 3. Images.
    for (c, init) in statuses(p) {
        let reason = waiting_reason(c);
        if !PULL_REASONS.contains(&reason) {
            continue;
        }
        let image = container_spec(spec, &c.name).and_then(|c| c.image.clone()).unwrap_or_else(|| c.image.clone());
        let mut ev = Vec::new();
        let msg = c.state.as_ref().and_then(|s| s.waiting.as_ref()).and_then(|w| w.message.clone()).unwrap_or_default();
        ev.push(format!("{reason}: {msg}").trim_end_matches(": ").to_string());
        let pulls = cx.latest(&["Failed"], Some(&c.name));
        let pulls: Vec<&Ev> =
            pulls.into_iter().filter(|e| e.message.contains("image") || e.message.contains("pull")).collect();
        let text = pulls.iter().map(|e| e.message.to_lowercase()).collect::<Vec<_>>().join(" ") + &msg.to_lowercase();
        for e in pulls.iter().take(MAX_MESSAGES) {
            ev.push(cx.ev_line(e));
        }
        let auth = ["not found", "unauthorized", "denied", "401", "403", "authentication", "authorization"]
            .iter()
            .any(|w| text.contains(w));
        if auth {
            let names: Vec<&str> =
                spec.into_iter().flat_map(|s| s.image_pull_secrets.iter().flatten()).map(|s| s.name.as_str()).collect();
            if names.is_empty() {
                ev.push("imagePullSecrets: none (a private registry needs one)".into());
            }
            for n in names {
                ev.push(match cl.secrets.get(n) {
                    Some(Lookup::Found(_)) => format!("imagePullSecret {n}: exists"),
                    Some(Lookup::Missing) => format!("imagePullSecret {n}: does not exist"),
                    Some(Lookup::Error(e)) => format!("cannot check Secret {n}: {e}"),
                    None => format!("imagePullSecret {n}: not checked"),
                });
            }
        }
        cx.push(
            "image",
            Severity::Error,
            format!("{} cannot pull its image {image}", container_label(&c.name, init)),
            ev,
            pull_next(),
        );
    }

    // 4. Crashes, and containers that would not start.
    if ph != "Succeeded" {
        for (c, init) in statuses(p) {
            check_crash(&mut cx, p, c, init, input);
        }
    }

    // Waiting for an init container that is still running.
    if ph == "Pending" {
        for (c, _) in statuses(p).filter(|(_, init)| *init) {
            if let Some(r) = c.state.as_ref().and_then(|s| s.running.as_ref()) {
                let since =
                    r.started_at.as_ref().map(|t| format!(" (running for {})", ago(now, t.0))).unwrap_or_default();
                cx.push(
                    "init",
                    Severity::Warn,
                    format!("Waiting for init container {}{since}", c.name),
                    vec!["the app containers start once every init container has finished".into()],
                    next(
                        "Enter on the pod, then `l` on the init container for its log",
                        "Logs tab, init container picked, for its log",
                        "logs with the init container's name",
                    ),
                );
            }
        }
    }

    // 5. Not ready: probes.
    if ph == "Running" {
        check_probes(&mut cx, p, spec);
    }

    // 7. Finished badly.
    if ph == "Failed" {
        let st = p.status.as_ref();
        let reason = st.and_then(|s| s.reason.clone()).unwrap_or_else(|| "Failed".into());
        let message = st.and_then(|s| s.message.clone());
        let evicted = reason == "Evicted";
        cx.push(
            if evicted { "evicted" } else { "failed" },
            Severity::Error,
            if evicted { "Evicted".to_string() } else { format!("Finished: {reason}") },
            message.into_iter().collect(),
            if evicted {
                next(
                    "`:nodes` to see which node is short; `ctrl-d` deletes this finished pod",
                    "Nodes page to see which node is short; Delete removes this finished pod",
                    "describe the node; delete removes this finished pod",
                )
            } else {
                next("`E` for the pod's events", "Events tab for the pod's events", "events for the pod")
            },
        );
    }

    if cx.out.is_empty() {
        let ready = statuses(p).filter(|(_, init)| !init).filter(|(c, _)| c.ready).count();
        let total = spec.map(|s| s.containers.len()).unwrap_or(0);
        let restarts: i32 = statuses(p).map(|(c, _)| c.restart_count).sum();
        let ph = if ph.is_empty() { "Unknown" } else { ph };
        cx.push(
            "ok",
            Severity::Ok,
            format!("Nothing wrong found: {ph}, {ready}/{total} ready, {restarts} restarts"),
            Vec::new(),
            None,
        );
    }
    cx.out
}

fn check_terminating(cx: &mut Ctx, p: &Pod, del: Timestamp, cl: &Cluster) {
    let finalizers = p.metadata.finalizers.clone().unwrap_or_default();
    if stuck_since(p, cx.now).is_none() {
        cx.push(
            "terminating",
            Severity::Info,
            "Terminating, within its grace period".into(),
            vec![format!("to be gone by {}", del.strftime("%H:%M:%S UTC"))],
            None,
        );
        return;
    }
    let mut ev = vec![format!("deletion was due {} ago", ago(cx.now, del))];
    if finalizers.is_empty() {
        ev.push("no finalizers".into());
    } else {
        ev.push(format!("finalizers: {}", finalizers.join(", ")));
    }
    let node = p.spec.as_ref().and_then(|s| s.node_name.clone()).unwrap_or_default();
    let mut node_down = false;
    if !node.is_empty() {
        match &cl.nodes {
            Some(Ok(nodes)) => {
                if let Some(n) = nodes.iter().find(|n| n.metadata.name.as_deref() == Some(node.as_str())) {
                    let ready = n
                        .status
                        .as_ref()
                        .and_then(|s| s.conditions.as_ref())
                        .into_iter()
                        .flatten()
                        .find(|c| c.type_ == "Ready")
                        .map(|c| c.status.clone());
                    node_down = ready.as_deref() != Some("True");
                    ev.push(format!("node {node}: {}", if node_down { "NotReady" } else { "Ready" }));
                } else {
                    ev.push(format!("node {node}: gone"));
                    node_down = true;
                }
            }
            Some(Err(e)) => ev.push(format!("cannot check node {node}: {e}")),
            None => {}
        }
    }
    let next = if !finalizers.is_empty() {
        next(
            "`ctrl-x` to remove the finalizers, once what they wait for is done or not needed",
            "More… → Force finalize, once what the finalizers wait for is done or not needed",
            "force_finalize, once what the finalizers wait for is done or not needed",
        )
    } else {
        next(
            if node_down {
                "`K` to kill it: its node is not there to confirm"
            } else {
                "`K` to kill it (grace period 0)"
            },
            "More… → Kill (grace period 0)",
            "kill_pod (grace period 0)",
        )
    };
    cx.push("terminating", Severity::Error, "Stuck terminating".into(), ev, next);
}

fn check_unscheduled(cx: &mut Ctx, p: &Pod, cl: &Cluster) {
    let Some(spec) = &p.spec else { return };
    let mut ev = Vec::new();
    let gates: Vec<&str> = spec.scheduling_gates.iter().flatten().map(|g| g.name.as_str()).collect();
    if !gates.is_empty() {
        cx.push(
            "unschedulable",
            Severity::Warn,
            format!("Not scheduled: held by scheduling gates {}", gates.join(", ")),
            vec!["whatever added the gates removes them when it is ready".into()],
            None,
        );
        return;
    }
    let sched = cx.latest(&["FailedScheduling"], None).first().map(|e| cx.ev_line(e));
    let cond = p
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.type_ == "PodScheduled" && c.status == "False")
        .and_then(|c| c.message.clone());
    match (sched, cond) {
        (Some(s), _) => ev.push(format!("scheduler: {s}")),
        (None, Some(c)) => ev.push(format!("scheduler: {c}")),
        (None, None) => ev.push(format!("scheduler: {}", cx.no_events())),
    }
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut total = 0;
    match (&cl.nodes, &cl.used) {
        (Some(Ok(nodes)), used) => {
            let used_map = match used {
                Some(Ok(u)) => Some(u),
                Some(Err(e)) => {
                    ev.push(format!("free CPU and memory need permission to list pods in all namespaces: {e}"));
                    None
                }
                None => None,
            };
            let mut nodes: Vec<&Node> = nodes.iter().collect();
            nodes.sort_by_key(|n| n.metadata.name.clone());
            total = nodes.len();
            let mut rest: BTreeMap<&'static str, usize> = BTreeMap::new();
            let mut rest_n = 0;
            for (i, n) in nodes.iter().enumerate() {
                let name = n.metadata.name.clone().unwrap_or_default();
                let used = used_map.map(|m| m.get(&name).copied().unwrap_or_default());
                let mut misfits = node_misfits(spec, n, used.as_ref());
                if used_map.is_none() {
                    misfits.retain(|(c, _)| !matches!(*c, "cpu" | "memory" | "pods"));
                }
                let cats: BTreeSet<&'static str> = misfits.iter().map(|m| m.0).collect();
                for c in &cats {
                    *counts.entry(c).or_default() += 1;
                }
                if i < MAX_NODES {
                    let what = if misfits.is_empty() {
                        "fits, as far as podlight checks (see the scheduler's message)".to_string()
                    } else {
                        misfits.into_iter().map(|m| m.1).collect::<Vec<_>>().join("; ")
                    };
                    ev.push(format!("{name}: {what}"));
                } else {
                    rest_n += 1;
                    for c in cats {
                        *rest.entry(c).or_default() += 1;
                    }
                }
            }
            if rest_n > 0 {
                let why: Vec<String> = rest.iter().map(|(c, n)| format!("{n} {}", category_text(c))).collect();
                let why = if why.is_empty() { String::new() } else { format!(": {}", why.join(", ")) };
                ev.push(format!("… {rest_n} more nodes{why}"));
            }
        }
        (Some(Err(e)), _) => ev.push(format!("per-node numbers need permission to list nodes: {e}")),
        (None, _) => {}
    }
    let mut ranked: Vec<(&'static str, usize)> = counts.into_iter().collect();
    ranked.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let title = if ranked.is_empty() {
        "Not scheduled: no node can run it".to_string()
    } else {
        let parts: Vec<String> =
            ranked.iter().take(3).map(|(c, n)| format!("{} on {n} of {total} nodes", category_text(c))).collect();
        format!("Not scheduled: {}", parts.join(", "))
    };
    let next = match ranked.first().map(|r| r.0) {
        Some("cpu" | "memory" | "pods") => next(
            "`R` to lower the requests (on the workload), or add nodes",
            "More… → Resources… to lower the requests, or add nodes",
            "set_resources to lower the requests, or add nodes",
        ),
        Some("taint" | "selector" | "affinity") => next(
            "`e` to change the tolerations, nodeSelector or affinity (on the workload)",
            "Edit tab: change the tolerations, nodeSelector or affinity (on the workload)",
            "replace_object on the workload to change its tolerations, nodeSelector or affinity",
        ),
        Some("cordoned") => {
            next("`:nodes`, then `u` to uncordon", "open the node: More… → Uncordon", "node with action uncordon")
        }
        _ => None,
    };
    cx.push("unschedulable", Severity::Error, title, ev, next);
}

fn check_claims(cx: &mut Ctx, p: &Pod, cl: &Cluster) {
    for claim in claims_of(p) {
        let events_next = || {
            next(
                "`:pvc`, then `E` on the claim for its events",
                "open the PersistentVolumeClaim: Events tab",
                format!("events with kind PersistentVolumeClaim and name {claim}"),
            )
        };
        match cl.claims.get(&claim) {
            Some(Lookup::Missing) => cx.push(
                "claim",
                Severity::Error,
                format!("PersistentVolumeClaim {claim} does not exist"),
                vec!["the pod waits until it is created".into()],
                next(
                    "create it (`:new pvc`), or `e` to change the volume (on the workload)",
                    "create it (Local manifests → New from template…), or change the volume in the Edit tab",
                    "apply_manifest to create it",
                ),
            ),
            Some(Lookup::Error(e)) => cx.push(
                "claim",
                Severity::Warn,
                format!("Cannot check PersistentVolumeClaim {claim}"),
                vec![e.clone()],
                None,
            ),
            Some(Lookup::Found(pvc)) => {
                let phase = pvc.status.as_ref().and_then(|s| s.phase.clone()).unwrap_or_else(|| "Pending".into());
                if phase == "Bound" {
                    continue;
                }
                let class = pvc.spec.as_ref().and_then(|s| s.storage_class_name.clone());
                let mut ev = vec![format!("phase: {phase}")];
                let mut wait_first = false;
                match &cl.classes {
                    Some(Ok(classes)) => {
                        let default = || {
                            classes.iter().find(|c| {
                                c.metadata.annotations.as_ref().is_some_and(|a| {
                                    a.get("storageclass.kubernetes.io/is-default-class").is_some_and(|v| v == "true")
                                })
                            })
                        };
                        let found = match &class {
                            Some(c) if c.is_empty() => {
                                ev.push("storage class: \"\" (binds only to a pre-made PersistentVolume)".into());
                                None
                            }
                            Some(c) => {
                                let f = classes.iter().find(|x| x.metadata.name.as_deref() == Some(c.as_str()));
                                ev.push(format!(
                                    "storage class: {c} ({})",
                                    if f.is_some() { "exists" } else { "does not exist" }
                                ));
                                f
                            }
                            None => {
                                let d = default();
                                match d {
                                    Some(d) => ev.push(format!(
                                        "storage class: none set, the default is {}",
                                        d.metadata.name.clone().unwrap_or_default()
                                    )),
                                    None => ev.push("storage class: none set, and the cluster has no default".into()),
                                }
                                d
                            }
                        };
                        if let Some(f) = found {
                            ev.push(format!("provisioner: {}", f.provisioner));
                            wait_first = f.volume_binding_mode.as_deref() == Some("WaitForFirstConsumer");
                        }
                    }
                    Some(Err(e)) => ev.push(format!(
                        "storage class: {} (cannot check StorageClasses: {e})",
                        class.as_deref().unwrap_or("default")
                    )),
                    None => {}
                }
                if wait_first && unscheduled(p) {
                    // It binds once the pod has a node: not the cause.
                    continue;
                }
                cx.push(
                    "claim",
                    Severity::Error,
                    format!("PersistentVolumeClaim {claim} is not bound"),
                    ev,
                    events_next(),
                );
            }
            None => {}
        }
    }
}

/// Missing ConfigMaps and Secrets, and missing keys in them; the names said
/// to be missing.
fn check_refs(cx: &mut Ctx, p: &Pod, spec: &PodSpec, cl: &Cluster) -> Vec<String> {
    let waiting: Vec<String> = statuses(p)
        .filter(|(c, _)| waiting_reason(c) == "CreateContainerConfigError")
        .filter_map(|(c, _)| {
            let msg = c.state.as_ref()?.waiting.as_ref()?.message.clone()?;
            Some(format!("container {}: CreateContainerConfigError: {msg}", c.name))
        })
        .collect();
    let mut missing: Vec<String> = Vec::new();
    // (kind, name) → where it is used; (kind, name, key) → where.
    let mut objects: BTreeMap<(bool, String), Vec<String>> = BTreeMap::new();
    let mut keys: BTreeMap<(bool, String, String), Vec<String>> = BTreeMap::new();
    for r in refs(spec) {
        let uses = objects.entry((r.secret, r.name.clone())).or_default();
        if !uses.contains(&r.from) {
            uses.push(r.from.clone());
        }
        if let Some(k) = r.key {
            let uses = keys.entry((r.secret, r.name, k)).or_default();
            if !uses.contains(&r.from) {
                uses.push(r.from);
            }
        }
    }
    let lookup = |secret: bool, name: &str| if secret { cl.secrets.get(name) } else { cl.config_maps.get(name) };
    let word = |secret: bool| if secret { "Secret" } else { "ConfigMap" };
    for ((secret, name), uses) in &objects {
        let kind = word(*secret);
        match lookup(*secret, name) {
            Some(Lookup::Missing) => {
                missing.push(name.clone());
                let mut ev = vec![format!("used by {}", uses.join(", "))];
                ev.extend(waiting.iter().filter(|w| w.contains(name.as_str())).cloned());
                let lower = kind.to_lowercase();
                cx.push(
                    "config",
                    Severity::Error,
                    format!("{kind} {name} does not exist"),
                    ev,
                    next(
                        format!("create it (`:new {lower}`), or `e` to change the reference (on the workload)"),
                        "create it (Local manifests → New from template…), or change the reference in the Edit tab",
                        "apply_manifest to create it, or replace_object to change the reference",
                    ),
                );
            }
            Some(Lookup::Error(e)) => cx.push(
                "config",
                Severity::Warn,
                format!("Cannot check {kind} {name}: {e}"),
                vec![format!("used by {}", uses.join(", "))],
                None,
            ),
            Some(Lookup::Found(have)) => {
                for ((s, n, key), uses) in &keys {
                    if s != secret || n != name || have.contains(key) {
                        continue;
                    }
                    let mut ev = vec![format!("used by {}", uses.join(", "))];
                    ev.push(format!(
                        "keys it has: {}",
                        if have.is_empty() {
                            "none".to_string()
                        } else {
                            have.iter().cloned().collect::<Vec<_>>().join(", ")
                        }
                    ));
                    let short = if *secret { "secret" } else { "cm" };
                    cx.push(
                        "config",
                        Severity::Error,
                        format!("{kind} {name} has no key {key}"),
                        ev,
                        next(
                            format!("`:{short}`, then `v` on {name} to add the key"),
                            format!("open {kind} {name}: Data tab → Add key"),
                            "edit_data to add the key",
                        ),
                    );
                }
            }
            None => {}
        }
    }
    if missing.is_empty() && !waiting.is_empty() && !cx.out.iter().any(|f| f.check == "config") {
        cx.push(
            "config",
            Severity::Error,
            "Containers cannot be created".into(),
            waiting,
            next("`E` for the pod's events", "Events tab for the pod's events", "events for the pod"),
        );
    }
    missing
}

fn check_crash(cx: &mut Ctx, p: &Pod, c: &ContainerStatus, init: bool, input: &PodInput) {
    let reason = waiting_reason(c);
    let waiting_msg = c.state.as_ref().and_then(|s| s.waiting.as_ref()).and_then(|w| w.message.clone());
    let label = container_label(&c.name, init);
    if matches!(reason, "CreateContainerError" | "RunContainerError" | "StartError") {
        cx.push(
            "start",
            Severity::Error,
            format!("{label} cannot start: {reason}"),
            waiting_msg.into_iter().collect(),
            next(
                "`e` to fix the command or image (on the workload)",
                "Edit tab: fix the command or image (on the workload)",
                "replace_object on the workload to fix the command or image",
            ),
        );
        return;
    }
    let now_term = terminated(c).filter(|t| t.exit_code != 0 || !init);
    let failed_now = now_term.is_some_and(|t| t.exit_code != 0);
    let looping = reason == "CrashLoopBackOff";
    if !(looping || c.restart_count > 0 || failed_now) {
        return;
    }
    let last = if failed_now { now_term } else { last_terminated(c).or(now_term) };
    let oom = last.is_some_and(|t| t.reason.as_deref() == Some("OOMKilled"));
    let restarts = match c.restart_count {
        0 => String::new(),
        1 => " (restarted once)".into(),
        n => format!(" (restarted {n} times)"),
    };
    let title = if oom {
        format!("{label} was killed: out of memory (OOMKilled){restarts}")
    } else if looping {
        format!("{label} keeps crashing (CrashLoopBackOff){restarts}")
    } else if failed_now {
        format!("{label} failed{restarts}")
    } else if c.restart_count == 1 {
        format!("{label} restarted once")
    } else {
        format!("{label} restarted {} times", c.restart_count)
    };
    let mut ev = Vec::new();
    if let Some(t) = last {
        let code = t.exit_code;
        let meaning = exit_meaning(code).map(|m| format!(": {m}")).unwrap_or_default();
        let when = t.finished_at.as_ref().map(|f| format!(", {} ago", ago(cx.now, f.0))).unwrap_or_default();
        ev.push(format!("last exit: {}, code {code}{meaning}{when}", t.reason.as_deref().unwrap_or("Error")));
        if let Some(m) = t.message.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            ev.push(format!("message: {m}"));
        }
    }
    if oom {
        let memory = |r: Option<&k8s_openapi::api::core::v1::ResourceRequirements>| {
            r.and_then(|r| r.limits.as_ref()).and_then(|l| l.get("memory")).map(|q| q.0.clone())
        };
        let limit = memory(container_spec(p.spec.as_ref(), &c.name).and_then(|s| s.resources.as_ref()));
        let whole = memory(p.spec.as_ref().and_then(|s| s.resources.as_ref()));
        ev.push(match (limit, whole) {
            (Some(l), None) => format!("memory limit: {l}"),
            (Some(l), Some(w)) => format!("memory limit: {l}, and {w} for the whole pod"),
            (None, Some(w)) => format!("memory limit: {w} for the whole pod"),
            (None, None) => "memory limit: none (the node ran out of memory)".into(),
        });
        if let Some(m) = input.memory.get(&c.name) {
            ev.push(format!("last memory reading: {} (metrics-server)", fmt_mem(*m)));
        }
    }
    match input.previous.get(&c.name) {
        Some(Ok(lines)) if lines.is_empty() => ev.push("log of the run that ended: empty".into()),
        Some(Ok(lines)) => {
            ev.push(format!("log of the run that ended, last {} lines:", lines.len()));
            ev.extend(lines.iter().map(|l| format!("  {l}")));
        }
        Some(Err(e)) => ev.push(format!("log of the run that ended: {e}")),
        None => {}
    }
    let liveness = cx.latest(&["Unhealthy"], Some(&c.name)).iter().any(|e| e.message.starts_with("Liveness"));
    if liveness && !oom {
        ev.push("its liveness probe fails too: the kubelet restarts it (see below)".into());
    }
    let severity = if looping || failed_now || oom { Severity::Error } else { Severity::Warn };
    cx.push(if oom { "oom" } else { "crash" }, severity, title, ev, crash_next(oom));
}

fn check_probes(cx: &mut Ctx, p: &Pod, spec: Option<&PodSpec>) {
    for (c, init) in statuses(p) {
        if init {
            continue;
        }
        let running = c.state.as_ref().is_some_and(|s| s.running.is_some());
        let cspec = container_spec(spec, &c.name);
        let unhealthy: Vec<Ev> = cx.latest(&["Unhealthy"], Some(&c.name)).into_iter().cloned().collect();
        let mut by_probe: BTreeMap<&str, Vec<&Ev>> = BTreeMap::new();
        for e in &unhealthy {
            let probe = ["Readiness", "Liveness", "Startup"]
                .into_iter()
                .find(|w| e.message.starts_with(w))
                .unwrap_or("Readiness");
            by_probe.entry(probe).or_default().push(e);
        }
        let mut said = false;
        for (probe, evs) in &by_probe {
            // Liveness failures matter even when it is ready now: they restart it.
            if *probe == "Readiness" && (c.ready || !running) {
                continue;
            }
            let def = cspec.and_then(|s| match *probe {
                "Liveness" => s.liveness_probe.as_ref(),
                "Startup" => s.startup_probe.as_ref(),
                _ => s.readiness_probe.as_ref(),
            });
            let mut ev = Vec::new();
            if let Some(d) = def {
                ev.push(format!("{} probe: {}", probe.to_lowercase(), probe_text(d)));
            }
            let total: i64 = evs.iter().map(|e| e.count).sum();
            ev.push(format!("failed {total} times recently"));
            for e in evs.iter().take(MAX_MESSAGES) {
                ev.push(cx.ev_line(e));
            }
            said = true;
            cx.push(
                "probe",
                if c.ready { Severity::Warn } else { Severity::Error },
                format!("{} probe fails (container {})", probe, c.name),
                ev,
                next(
                    "`s` for a shell to try the probe by hand; `e` to fix it (on the workload)",
                    "Terminal tab to try the probe by hand; Edit tab to fix it (on the workload)",
                    "exec to try the probe by hand; replace_object on the workload to fix it",
                ),
            );
        }
        if running && !c.ready && !said {
            let mut ev = Vec::new();
            match cspec.and_then(|s| s.readiness_probe.as_ref()) {
                Some(d) => ev.push(format!("readiness probe: {}", probe_text(d))),
                None => ev.push("no readiness probe".into()),
            }
            ev.push(match cx.events_error {
                Some(e) => format!("events could not be read: {e}"),
                None => "no probe failures in recent events (they are kept about an hour)".into(),
            });
            cx.push(
                "probe",
                Severity::Warn,
                format!("Container {} is running but not ready", c.name),
                ev,
                next("`E` for the pod's events", "Events tab for the pod's events", "events for the pod"),
            );
        }
    }
}

// ----- workloads -----

/// A workload and what was fetched about it.
pub struct WorkloadInput {
    pub kind: Kind,
    pub obj: Value,
    /// `FailedCreate` events on it or its ReplicaSets.
    pub events: Result<Vec<Ev>, String>,
    /// Its pods that are not ready, checked (at most [`MAX_PODS`]).
    pub pods: Vec<PodInput>,
    /// How many of its pods are not ready in all.
    pub not_ready: usize,
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn condition<'a>(obj: &'a Value, type_: &str) -> Option<&'a Value> {
    obj["status"]["conditions"].as_array()?.iter().find(|c| c["type"] == type_)
}

/// The workload's own checks, then each checked pod's.
pub fn check_workload(w: &WorkloadInput, cl: &Cluster, now: Timestamp) -> Vec<Finding> {
    let name = w.obj["metadata"]["name"].as_str().unwrap_or_default().to_string();
    let (events, events_error) = match &w.events {
        Ok(e) => (e.as_slice(), None),
        Err(e) => (&[][..], Some(e.as_str())),
    };
    let mut cx = Ctx { object: format!("{}/{name}", w.kind.kubectl()), now, events, events_error, out: Vec::new() };
    let o = &w.obj;
    let st = &o["status"];

    // Pods that could not be created.
    let mut created: Vec<String> = cx
        .latest(&["FailedCreate"], None)
        .into_iter()
        .take(MAX_MESSAGES)
        .map(|e| {
            let on = if e.kind == w.kind.name() && e.name == name {
                String::new()
            } else {
                format!("{} {}: ", e.kind, e.name)
            };
            format!("{on}{}", cx.ev_line(e))
        })
        .collect();
    if created.is_empty()
        && let Some(c) = condition(o, "ReplicaFailure").filter(|c| c["status"] == "True")
    {
        created.push(format!(
            "{}: {}",
            c["reason"].as_str().unwrap_or("FailedCreate"),
            c["message"].as_str().unwrap_or_default()
        ));
    }
    if !created.is_empty() {
        let text = created.join(" ").to_lowercase();
        let next = if text.contains("exceeded quota") || text.contains("resourcequota") {
            next(
                "`:quota` for the namespace's ResourceQuotas; `R` to lower the requests, or raise the quota",
                "Find a resource → resourcequotas; More… → Resources… to lower the requests, or raise the quota",
                "list_resources resourcequotas; set_resources to lower the requests, or raise the quota",
            )
        } else if text.contains("limitrange") || text.contains("maximum") || text.contains("minimum") {
            next(
                "`:limits` for the namespace's LimitRanges; `R` to fit the requests and limits to them",
                "Find a resource → limitranges; More… → Resources… to fit the requests and limits",
                "list_resources limitranges; set_resources to fit the requests and limits",
            )
        } else if text.contains("serviceaccount") {
            next(
                "create the ServiceAccount (`:new serviceaccount`), or `e` to change it",
                "create the ServiceAccount (Local manifests → New from template…), or change it in the Edit tab",
                "apply_manifest to create the ServiceAccount",
            )
        } else {
            next("`E` for the events", "Events tab", "events for the workload")
        };
        cx.push("create", Severity::Error, "Pods cannot be created".into(), created, next);
    }

    // Rollout state.
    let (want, ready, detail) = match w.kind {
        Kind::DaemonSet => (
            int(&st["desiredNumberScheduled"]),
            int(&st["numberReady"]),
            format!(
                "desired {}, scheduled {}, ready {}, updated {}, misscheduled {}",
                int(&st["desiredNumberScheduled"]),
                int(&st["currentNumberScheduled"]),
                int(&st["numberReady"]),
                int(&st["updatedNumberScheduled"]),
                int(&st["numberMisscheduled"])
            ),
        ),
        Kind::Job => {
            let want = o["spec"]["completions"].as_i64().unwrap_or(1);
            (
                want,
                int(&st["succeeded"]),
                format!(
                    "completions {want}, succeeded {}, active {}, failed {}",
                    int(&st["succeeded"]),
                    int(&st["active"]),
                    int(&st["failed"])
                ),
            )
        }
        _ => {
            let want = o["spec"]["replicas"].as_i64().unwrap_or(1);
            (
                want,
                int(&st["readyReplicas"]),
                format!(
                    "wanted {want}, ready {}, updated {}, available {}",
                    int(&st["readyReplicas"]),
                    int(&st["updatedReplicas"]),
                    int(&st["availableReplicas"])
                ),
            )
        }
    };
    let mut job_done = false;
    if w.kind == Kind::Job {
        let failed = condition(o, "Failed").filter(|c| c["status"] == "True");
        let complete = condition(o, "Complete").filter(|c| c["status"] == "True");
        if let Some(c) = failed {
            let reason = c["reason"].as_str().unwrap_or("Failed");
            let mut ev = vec![detail.clone()];
            if let Some(m) = c["message"].as_str() {
                ev.push(m.to_string());
            }
            cx.push(
                "job",
                Severity::Error,
                format!("Job failed: {reason}"),
                ev,
                next(
                    "`l` for its pods' logs; `p` for the previous ones",
                    "Logs tab, with previous checked for crashed containers",
                    "logs of the job (previous=true for crashed containers)",
                ),
            );
            job_done = true;
        } else if complete.is_some() {
            job_done = true;
        } else if o["spec"]["suspend"] == true {
            cx.push("job", Severity::Warn, "Job is suspended".into(), vec![detail.clone()], None);
            job_done = true;
        }
    } else {
        let deadline = condition(o, "Progressing").filter(|c| c["status"] == "False").and_then(|c| {
            Some((c["reason"].as_str()?.to_string(), c["message"].as_str().unwrap_or_default().to_string()))
        });
        if let Some((reason, message)) = deadline {
            cx.push(
                "rollout",
                Severity::Error,
                format!("Rollout stuck ({reason}): {ready} of {want} ready"),
                vec![detail.clone(), message],
                next(
                    "`u` to roll back; `=` to see what the rollout changed",
                    "More… → Roll back; Revisions tab to see what the rollout changed",
                    "rollback; diff_revisions to see what the rollout changed",
                ),
            );
        } else if ready < want {
            cx.push(
                "rollout",
                Severity::Warn,
                format!("{ready} of {want} {} ready", if w.kind == Kind::DaemonSet { "pods" } else { "replicas" }),
                vec![detail.clone()],
                None,
            );
        }
    }
    if w.not_ready > w.pods.len() {
        cx.push(
            "pods",
            Severity::Warn,
            format!("{} pods are not ready; the first {} are checked below", w.not_ready, w.pods.len()),
            Vec::new(),
            None,
        );
    }
    let mut out = cx.out;
    let rollback = w.kind == Kind::Deployment;
    for p in &w.pods {
        let mut f = check_pod(p, cl, now);
        if rollback {
            for x in f.iter_mut().filter(|x| matches!(x.check, "crash" | "oom" | "image" | "start")) {
                if let Some(n) = &mut x.next {
                    n.tui.push_str("; `u` on the Deployment rolls back if a new revision broke it");
                    n.web.push_str("; More… → Roll back on the Deployment if a new revision broke it");
                    n.mcp.push_str("; rollback if a new revision broke it");
                }
            }
        }
        out.extend(f);
    }
    if out.is_empty() && !job_done {
        out.push(Finding {
            object: format!("{}/{name}", w.kind.kubectl()),
            check: "ok",
            severity: Severity::Ok,
            title: format!("Nothing wrong found: {ready}/{want} ready"),
            evidence: Vec::new(),
            next: None,
        });
    } else if out.is_empty() {
        let state = if o["spec"]["suspend"] == true { "suspended" } else { "Complete" };
        out.push(Finding {
            object: format!("{}/{name}", w.kind.kubectl()),
            check: "ok",
            severity: Severity::Ok,
            title: format!("Nothing wrong found: {state}, {detail}"),
            evidence: Vec::new(),
            next: None,
        });
    }
    out
}

pub(crate) fn pod_ready(p: &Pod) -> bool {
    p.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.type_ == "Ready" && c.status == "True")
}

// ----- fetching -----

fn lookup_err(e: kube::Error) -> String {
    match &e {
        kube::Error::Api(s) if s.code == 403 => "forbidden".into(),
        _ => short_error(e),
    }
}

async fn keys_of<K>(api: Api<K>, name: String, keys: fn(K) -> BTreeSet<String>) -> (String, Lookup<BTreeSet<String>>)
where
    K: kube::Resource + Clone + serde::de::DeserializeOwned + std::fmt::Debug,
{
    let r = match api.get_opt(&name).await {
        Ok(Some(o)) => Lookup::Found(keys(o)),
        Ok(None) => Lookup::Missing,
        Err(e) => Lookup::Error(lookup_err(e)),
    };
    (name, r)
}

fn cm_keys(c: ConfigMap) -> BTreeSet<String> {
    c.data.into_iter().flatten().map(|(k, _)| k).chain(c.binary_data.into_iter().flatten().map(|(k, _)| k)).collect()
}

/// Only the key names; the values are dropped here.
fn secret_keys(s: Secret) -> BTreeSet<String> {
    s.data.into_iter().flatten().map(|(k, _)| k).chain(s.string_data.into_iter().flatten().map(|(k, _)| k)).collect()
}

/// Fetch what the pods need, all of them in one namespace.
async fn gather(kube: &Kube, ns: &str, pods: Vec<Pod>, now: Timestamp) -> (Vec<PodInput>, Cluster) {
    let c = &kube.client;
    let needs: Vec<Needs> = pods.iter().map(|p| needs(p, now)).collect();
    let any = |f: fn(&Needs) -> bool| needs.iter().any(f);
    let union = |f: fn(&Needs) -> &Vec<String>| {
        let mut v: Vec<String> = needs.iter().flat_map(|n| f(n).iter().cloned()).collect();
        v.sort();
        v.dedup();
        v
    };
    let own_nodes: Vec<String> = needs.iter().filter_map(|n| n.own_node.clone()).collect();

    let nodes = async {
        if any(|n| n.nodes) {
            let api: Api<Node> = Api::all(c.clone());
            Some(api.list(&ListParams::default()).await.map(|l| l.items).map_err(short_error))
        } else if !own_nodes.is_empty() {
            let api: Api<Node> = Api::all(c.clone());
            let mut out = Vec::new();
            for n in &own_nodes {
                match api.get_opt(n).await {
                    Ok(Some(node)) => out.push(node),
                    Ok(None) => {}
                    Err(e) => return Some(Err(short_error(e))),
                }
            }
            Some(Ok(out))
        } else {
            None
        }
    };
    let used = async {
        if !any(|n| n.nodes) {
            return None;
        }
        let api: Api<Pod> = Api::all(c.clone());
        let lp = ListParams::default().fields("spec.nodeName!=,status.phase!=Succeeded,status.phase!=Failed");
        Some(api.list(&lp).await.map(|l| used_by_node(&l.items)).map_err(short_error))
    };
    let claims = async {
        let api: Api<PersistentVolumeClaim> = Api::namespaced(c.clone(), ns);
        let names = union(|n| &n.claims);
        join_all(names.into_iter().map(|n| {
            let api = api.clone();
            async move {
                let r = match api.get_opt(&n).await {
                    Ok(Some(p)) => Lookup::Found(p),
                    Ok(None) => Lookup::Missing,
                    Err(e) => Lookup::Error(lookup_err(e)),
                };
                (n, r)
            }
        }))
        .await
        .into_iter()
        .collect::<HashMap<_, _>>()
    };
    let cms = join_all(
        union(|n| &n.config_maps).into_iter().map(|n| keys_of(Api::<ConfigMap>::namespaced(c.clone(), ns), n, cm_keys)),
    );
    let secrets = join_all(
        union(|n| &n.secrets).into_iter().map(|n| keys_of(Api::<Secret>::namespaced(c.clone(), ns), n, secret_keys)),
    );
    let per_pod = join_all(pods.into_iter().zip(&needs).map(|(pod, need)| async move {
        let name = pod.metadata.name.clone().unwrap_or_default();
        let events = async {
            crate::events::for_object(kube, Some(ns), "Pod", &name)
                .await
                .map(|v| v.iter().map(Ev::from_value).collect())
                .map_err(|e| e.to_string())
        };
        let previous = join_all(need.previous.iter().map(|(container, previous)| {
            let api: Api<Pod> = Api::namespaced(c.clone(), ns);
            let name = name.clone();
            async move {
                let lp = LogParams {
                    container: Some(container.clone()),
                    previous: *previous,
                    tail_lines: Some(LOG_LINES),
                    ..Default::default()
                };
                // A kubelet that cannot be reached must not hold up the report.
                let r = match tokio::time::timeout(LOG_TIMEOUT, crate::k8s::logs_text(&api, &name, &lp)).await {
                    Ok(r) => r.map(|t| t.lines().map(str::to_string).collect()).map_err(short_error),
                    Err(_) => Err(format!("no answer in {}s", LOG_TIMEOUT.as_secs())),
                };
                (container.clone(), r)
            }
        }));
        let memory = async {
            if !need.memory {
                return HashMap::new();
            }
            let api = crate::metrics::api(kube).await;
            let path = format!("{api}/namespaces/{}/pods/{}", encode(ns), encode(&name));
            let Ok(text) = kube.get_text(&path, "application/json").await else { return HashMap::new() };
            let v: Value = serde_json::from_str(&text).unwrap_or_default();
            v["containers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| {
                    let m = parse_quantity(c["usage"]["memory"].as_str()?)?;
                    Some((c["name"].as_str()?.to_string(), m))
                })
                .collect()
        };
        let (events, previous, memory) = futures::join!(events, previous, memory);
        PodInput { pod, events, previous: previous.into_iter().collect(), memory }
    }));
    let (nodes, used, claims, cms, secrets, inputs) = futures::join!(nodes, used, claims, cms, secrets, per_pod);
    let classes = if claims
        .values()
        .any(|c| matches!(c, Lookup::Found(p) if p.status.as_ref().and_then(|s| s.phase.as_deref()) != Some("Bound")))
    {
        let api: Api<StorageClass> = Api::all(c.clone());
        Some(api.list(&ListParams::default()).await.map(|l| l.items).map_err(lookup_err))
    } else {
        None
    };
    let cl = Cluster {
        nodes,
        used,
        claims,
        classes,
        config_maps: cms.into_iter().collect(),
        secrets: secrets.into_iter().collect(),
    };
    (inputs, cl)
}

/// Why `kind`/`name` in `ns` is not running.
pub async fn run(kube: &Kube, kind: Kind, ns: &str, name: &str) -> Result<Report> {
    if name.is_empty() || ns.is_empty() {
        return Err(anyhow!("a namespace and a name are needed"));
    }
    let other = match kind {
        Kind::Gitops(k) => Some(gitops::findings(kube, k, ns, name).await?),
        Kind::Traffic(k) => Some(traffic::run(kube, k, ns, name).await?),
        Kind::Scaler(k) => Some(autoscale::run(kube, k, ns, name).await?),
        _ => None,
    };
    if let Some(findings) = other {
        return Ok(Report { kind, namespace: ns.to_string(), name: name.to_string(), findings });
    }
    let now = Timestamp::now();
    let text = kube.get_text(&kind.api_path(ns, name), "application/json").await?;
    let findings = if kind == Kind::Pod {
        let pod: Pod = serde_json::from_str(&text)?;
        let (inputs, cl) = gather(kube, ns, vec![pod], now).await;
        inputs.first().map(|i| check_pod(i, &cl, now)).unwrap_or_default()
    } else {
        let obj: Value = serde_json::from_str(&text)?;
        let uid = obj["metadata"]["uid"].as_str().unwrap_or_default().to_string();
        let selector = crate::k8s::selector_of(kind.name(), &obj);
        let lp = || match &selector {
            Some(s) => ListParams::default().labels(s),
            None => ListParams::default(),
        };
        let c = &kube.client;
        // A Deployment's pods belong to its ReplicaSets.
        let mut owners: HashSet<String> = HashSet::from([uid]);
        let mut rs_names: HashSet<String> = HashSet::new();
        if kind == Kind::Deployment {
            let api: Api<ReplicaSet> = Api::namespaced(c.clone(), ns);
            let list = api.list(&lp()).await.map_err(|e| anyhow!(short_error(e)))?;
            for rs in list.items {
                if rs.metadata.owner_references.iter().flatten().any(|o| owners.contains(&o.uid)) {
                    owners.extend(rs.metadata.uid.clone());
                    rs_names.extend(rs.metadata.name.clone());
                }
            }
        }
        let api: Api<Pod> = Api::namespaced(c.clone(), ns);
        let mut pods: Vec<Pod> = api
            .list(&lp())
            .await
            .map_err(|e| anyhow!(short_error(e)))?
            .items
            .into_iter()
            .filter(|p| p.metadata.owner_references.iter().flatten().any(|o| owners.contains(&o.uid)))
            .filter(|p| !pod_ready(p) && phase(p) != "Succeeded")
            .collect();
        pods.sort_by_key(|p| p.metadata.name.clone());
        let not_ready = pods.len();
        pods.truncate(MAX_PODS);
        let events = async {
            crate::events::with_reason(kube, ns, "FailedCreate")
                .await
                .map(|v| {
                    v.iter()
                        .map(Ev::from_value)
                        .filter(|e| {
                            (e.kind == kind.name() && e.name == name)
                                || (e.kind == "ReplicaSet" && rs_names.contains(&e.name))
                        })
                        .collect()
                })
                .map_err(|e| e.to_string())
        };
        let scalers = async {
            match kind {
                Kind::Deployment | Kind::StatefulSet => autoscale::list_autoscalers(kube, Some(ns)).await.ok(),
                _ => None,
            }
        };
        let ((inputs, cl), events, scalers) = futures::join!(gather(kube, ns, pods, now), events, scalers);
        let w = WorkloadInput { kind, obj, events, pods: inputs, not_ready };
        let mut findings = check_workload(&w, &cl, now);
        let held = scalers.and_then(|all| autoscale::on_workload(kind.name(), name, &all));
        if let Some((severity, title, evidence)) = held {
            findings.retain(|f| f.severity != Severity::Ok);
            let next = next(
                "`!` on the autoscaler (:hpa)",
                "the Why tab of the HorizontalPodAutoscaler",
                "why on the horizontalpodautoscaler",
            );
            let object = format!("{}/{name}", kind.kubectl());
            findings.push(Finding { object, check: "autoscaler", severity, title, evidence, next });
        }
        findings
    };
    Ok(Report { kind, namespace: ns.to_string(), name: name.to_string(), findings })
}

/// ctrl-k: the requests `why` makes, and the kubectl commands that show the same.
pub fn explain(c: &Cmds, kind: Kind, ns: &str, name: &str) -> Vec<Item> {
    match kind {
        Kind::Gitops(k) => return gitops::explain_one(c, k, ns, name),
        Kind::Traffic(k) => return traffic::explain(c, k, ns, name),
        Kind::Scaler(k) => return autoscale::explain(c, k, ns, name),
        _ => {}
    }
    let nsf = format!("-n {}", q(ns));
    let mut out = Vec::new();
    if kind == Kind::Pod {
        out.push(note("podlight reads the pod and its events:"));
        out.push(c.raw(&kind.api_path(ns, name)));
        out.push(c.kubectl(&format!("describe pod {} {nsf}", q(name))));
        out.push(c.kubectl(&format!("get events {nsf} --field-selector involvedObject.name={}", q(name))));
    } else {
        out.push(note(format!(
            "podlight reads the {}, the pods it owns (by its selector and owner uid), and the FailedCreate events on it{}:",
            kind.kubectl(),
            if kind == Kind::Deployment { " and its ReplicaSets" } else { "" }
        )));
        out.push(c.raw(&kind.api_path(ns, name)));
        out.push(c.kubectl(&format!("describe {} {} {nsf}", kind.kubectl(), q(name))));
        out.push(c.kubectl(&format!("get events {nsf} --field-selector reason=FailedCreate")));
        out.push(note(format!("Then, for each pod that is not ready (at most {MAX_PODS}):")));
        out.push(c.kubectl(&format!("describe pod POD {nsf}")));
        out.push(c.kubectl(&format!("get events {nsf} --field-selector involvedObject.name=POD")));
    }
    let pod = if kind == Kind::Pod { q(name) } else { "POD".into() };
    out.push(note(
        "Only when the pod needs it: for a pod not scheduled, every node and the requests of the unfinished pods on them (one list for all nodes):",
    ));
    out.push(c.kubectl("describe nodes"));
    out.push(c.kubectl("get pods -A --field-selector spec.nodeName!=,status.phase!=Succeeded,status.phase!=Failed"));
    out.push(note("its PersistentVolumeClaims and the StorageClasses, when a claim is not bound:"));
    out.push(c.kubectl(&format!("get pvc {nsf}")));
    out.push(c.kubectl("get storageclasses"));
    out.push(note(
        "the ConfigMaps and Secrets it names, while its containers are being created (only whether they and their keys exist; values are never shown):",
    ));
    out.push(c.kubectl(&format!("get configmap NAME {nsf} -o jsonpath='{{.data}}'")));
    out.push(c.kubectl(&format!(
        "get secret NAME {nsf} -o go-template='{{{{range $k, $v := .data}}}}{{{{$k}}}} {{{{end}}}}'"
    )));
    out.push(note(format!(
        "the last {LOG_LINES} lines of a crashed container's log: the current one while it waits to restart (the kubelet still serves the run that ended), --previous once it runs again:"
    )));
    out.push(c.kubectl(&format!("logs {pod} {nsf} -c CONTAINER --tail {LOG_LINES}")));
    out.push(c.kubectl(&format!("logs {pod} {nsf} -c CONTAINER --previous --tail {LOG_LINES}")));
    out.push(note("and its last memory reading, after an OOMKilled:"));
    out.push(c.kubectl(&format!("top pod {pod} {nsf} --containers")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Timestamp {
        "2026-12-13T12:00:00Z".parse().unwrap()
    }

    fn pod(v: Value) -> Pod {
        let mut base = json!({
            "metadata": { "name": "web-1", "namespace": "shop", "creationTimestamp": "2026-12-13T11:00:00Z" },
            "spec": { "containers": [{ "name": "app", "image": "nginx:1.27" }] },
            "status": { "phase": "Running" },
        });
        merge(&mut base, v);
        serde_json::from_value(base).unwrap()
    }

    fn merge(a: &mut Value, b: Value) {
        match (a, b) {
            (Value::Object(a), Value::Object(b)) => {
                for (k, v) in b {
                    merge(a.entry(k).or_insert(Value::Null), v);
                }
            }
            (a, b) => *a = b,
        }
    }

    fn node(name: &str, cpu: &str, mem: &str, extra: Value) -> Node {
        let mut base = json!({
            "metadata": { "name": name, "labels": { "kubernetes.io/hostname": name } },
            "status": { "allocatable": { "cpu": cpu, "memory": mem, "pods": "110" } },
        });
        merge(&mut base, extra);
        serde_json::from_value(base).unwrap()
    }

    fn ev(reason: &str, message: &str, field_path: &str, count: i64) -> Ev {
        Ev {
            kind: "Pod".into(),
            name: "web-1".into(),
            field_path: field_path.into(),
            reason: reason.into(),
            message: message.into(),
            count,
            last: Some("2026-12-13T11:59:00Z".parse().unwrap()),
        }
    }

    fn input(p: Pod, events: Vec<Ev>) -> PodInput {
        PodInput { pod: p, events: Ok(events), previous: HashMap::new(), memory: HashMap::new() }
    }

    fn running(ready: bool, restarts: i32) -> Value {
        json!({ "status": { "phase": "Running", "conditions": [{ "type": "Ready", "status": if ready { "True" } else { "False" } }],
            "containerStatuses": [{ "name": "app", "image": "nginx:1.27", "imageID": "", "ready": ready, "restartCount": restarts,
                "state": { "running": { "startedAt": "2026-12-13T11:00:00Z" } } }] } })
    }

    fn requests(cpu: &str, mem: &str) -> Value {
        json!({ "spec": { "containers": [{ "name": "app", "image": "nginx", "resources": { "requests": { "cpu": cpu, "memory": mem } } }] } })
    }

    #[test]
    fn free_capacity_counts_only_unfinished_pods() {
        let on = |node: &str, phase: &str, cpu: &str| {
            let mut v = requests(cpu, "1Gi");
            merge(&mut v, json!({ "spec": { "nodeName": node }, "status": { "phase": phase } }));
            pod(v)
        };
        let pods = vec![
            on("a", "Running", "500m"),
            on("a", "Pending", "250m"),
            on("a", "Succeeded", "4"),
            on("a", "Failed", "4"),
            on("b", "Running", "1"),
            pod(requests("2", "1Gi")), // not scheduled: no node
        ];
        let used = used_by_node(&pods);
        assert_eq!(used["a"], Used { cpu: 0.75, mem: 2.0 * 1024f64.powi(3), pods: 2 });
        assert_eq!(used["b"].pods, 1);
        assert_eq!(used.len(), 2);

        // An init container that asks for more than the containers counts instead.
        let mut v = requests("100m", "64Mi");
        merge(
            &mut v,
            json!({ "spec": { "initContainers": [{ "name": "init", "resources": { "requests": { "cpu": "2" } } }] } }),
        );
        assert_eq!(pod_requests(pod(v).spec.as_ref().unwrap()), (2.0, 64.0 * 1024.0 * 1024.0));

        // A sidecar (an init container that keeps running) adds to the
        // containers, and to the init containers started after it; the
        // RuntimeClass's overhead comes on top.
        let mut v = requests("500m", "64Mi");
        merge(
            &mut v,
            json!({ "spec": {
                "initContainers": [
                    { "name": "proxy", "restartPolicy": "Always", "resources": { "requests": { "cpu": "250m" } } },
                    { "name": "migrate", "resources": { "requests": { "cpu": "1" } } },
                ],
                "overhead": { "cpu": "100m" },
            } }),
        );
        let (cpu, mem) = pod_requests(pod(v).spec.as_ref().unwrap());
        assert!((cpu - 1.35).abs() < 1e-9 && mem == 64.0 * 1024.0 * 1024.0, "{cpu}");
        let mut v = requests("500m", "64Mi");
        merge(
            &mut v,
            json!({ "spec": { "initContainers": [
                { "name": "proxy", "restartPolicy": "Always", "resources": { "requests": { "cpu": "250m" } } },
            ] } }),
        );
        assert_eq!(pod_requests(pod(v.clone()).spec.as_ref().unwrap()).0, 0.75);

        // Set for the whole pod: instead of the containers, sidecars and init
        // containers, each resource on its own, with the overhead on top.
        merge(
            &mut v,
            json!({ "spec": { "overhead": { "cpu": "100m" }, "resources": { "requests": { "cpu": "400m" } } } }),
        );
        assert_eq!(pod_requests(pod(v.clone()).spec.as_ref().unwrap()), (0.5, 64.0 * 1024.0 * 1024.0));
        merge(&mut v, json!({ "spec": { "resources": { "requests": { "memory": "1Gi" } } } }));
        assert_eq!(pod_requests(pod(v).spec.as_ref().unwrap()), (0.5, 1024f64.powi(3)));
    }

    #[test]
    fn not_scheduled_lists_each_node() {
        let mut v = requests("100", "128Mi");
        merge(
            &mut v,
            json!({ "status": { "phase": "Pending", "conditions": [{ "type": "PodScheduled", "status": "False",
            "message": "0/2 nodes are available: 2 Insufficient cpu." }] } }),
        );
        let p = pod(v);
        assert!(needs(&p, now()).nodes);
        let cl = Cluster {
            nodes: Some(Ok(vec![
                node("kind-worker", "8", "16Gi", json!({})),
                node("kind-worker2", "4", "8Gi", json!({})),
            ])),
            used: Some(Ok(HashMap::from([("kind-worker".to_string(), Used { cpu: 0.6, mem: 0.0, pods: 3 })]))),
            ..Default::default()
        };
        let events = vec![ev("FailedScheduling", "0/2 nodes are available: 2 Insufficient cpu.", "", 4)];
        let f = check_pod(&input(p, events), &cl, now());
        assert_eq!(f[0].check, "unschedulable");
        assert_eq!(f[0].title, "Not scheduled: too little CPU on 2 of 2 nodes");
        assert!(
            f[0].evidence[0].starts_with("scheduler: FailedScheduling: 0/2 nodes are available"),
            "{:?}",
            f[0].evidence
        );
        assert_eq!(f[0].evidence[1], "kind-worker: needs 100 CPU, 7.4 free");
        assert_eq!(f[0].evidence[2], "kind-worker2: needs 100 CPU, 4 free");
        assert!(f[0].next.as_ref().unwrap().tui.contains("`R`"));

        // Without permission to list nodes: the scheduler's message, and why there is no more.
        let cl = Cluster { nodes: Some(Err("nodes is forbidden".into())), ..Default::default() };
        let mut v = requests("100", "128Mi");
        merge(&mut v, json!({ "status": { "phase": "Pending" } }));
        let f = check_pod(&input(pod(v), Vec::new()), &cl, now());
        assert_eq!(f[0].title, "Not scheduled: no node can run it");
        assert_eq!(f[0].evidence[0], "scheduler: no recent events (they are kept about an hour)");
        assert!(f[0].evidence[1].starts_with("per-node numbers need permission to list nodes"));
    }

    #[test]
    fn untolerated_taints() {
        let p =
            pod(json!({ "spec": { "tolerations": [{ "key": "gpu", "operator": "Exists", "effect": "NoSchedule" }] } }));
        let spec = p.spec.as_ref().unwrap();
        let tainted = |key: &str, value: Option<&str>, effect: &str| {
            node("n", "4", "8Gi", json!({ "spec": { "taints": [{ "key": key, "value": value, "effect": effect }] } }))
        };
        let m = node_misfits(spec, &tainted("node-role.kubernetes.io/control-plane", None, "NoSchedule"), None);
        assert_eq!(
            m,
            vec![("taint", "taint node-role.kubernetes.io/control-plane:NoSchedule not tolerated".to_string())]
        );
        assert!(node_misfits(spec, &tainted("gpu", Some("a100"), "NoSchedule"), None).is_empty());
        assert!(node_misfits(spec, &tainted("other", None, "PreferNoSchedule"), None).is_empty(), "only a preference");
        let m = node_misfits(spec, &tainted("dedicated", Some("db"), "NoExecute"), None);
        assert_eq!(m[0].1, "taint dedicated=db:NoExecute not tolerated");
        let cordoned = node("n", "4", "8Gi", json!({ "spec": { "unschedulable": true } }));
        assert_eq!(node_misfits(spec, &cordoned, None)[0].0, "cordoned");
        // A cordoned node as the node controller leaves it: said once, as cordoned.
        let cordoned = node(
            "n",
            "4",
            "8Gi",
            json!({ "spec": { "unschedulable": true, "taints": [
                { "key": "node.kubernetes.io/unschedulable", "effect": "NoSchedule" }
            ] } }),
        );
        let m: Vec<&str> = node_misfits(spec, &cordoned, None).iter().map(|m| m.0).collect();
        assert_eq!(m, ["cordoned"]);
        // A DaemonSet's pod tolerates it, and the scheduler lets it go there.
        let ds = pod(json!({ "spec": { "tolerations": [
            { "key": "node.kubernetes.io/unschedulable", "operator": "Exists", "effect": "NoSchedule" }
        ] } }));
        assert!(node_misfits(ds.spec.as_ref().unwrap(), &cordoned, None).is_empty());
    }

    #[test]
    fn unmatched_selector_and_affinity() {
        let p = pod(json!({ "spec": { "nodeSelector": { "disk": "ssd" }, "affinity": { "nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": { "nodeSelectorTerms": [
                { "matchExpressions": [{ "key": "zone", "operator": "In", "values": ["a", "b"] }] }
            ] } } } } }));
        let spec = p.spec.as_ref().unwrap();
        let plain = node("n", "4", "8Gi", json!({}));
        let m: Vec<&str> = node_misfits(spec, &plain, None).iter().map(|m| m.0).collect();
        assert_eq!(m, ["selector", "affinity"]);
        assert_eq!(node_misfits(spec, &plain, None)[0].1, "no label disk=ssd");
        let good = node("n", "4", "8Gi", json!({ "metadata": { "labels": { "disk": "ssd", "zone": "b" } } }));
        assert!(node_misfits(spec, &good, None).is_empty());
        assert!(requirement_ok("NotIn", &["a".into()], None));
        assert!(requirement_ok("Gt", &["3".into()], Some("4")));
        assert!(!requirement_ok("Lt", &["3".into()], Some("4")));
        assert!(!requirement_ok("DoesNotExist", &[], Some("x")));
    }

    #[test]
    fn unbound_claim() {
        let p = pod(
            json!({ "spec": { "nodeName": "n1", "volumes": [{ "name": "data", "persistentVolumeClaim": { "claimName": "data" } }] },
            "status": { "phase": "Pending" } }),
        );
        assert_eq!(needs(&p, now()).claims, ["data"]);
        let pvc: PersistentVolumeClaim =
            serde_json::from_value(json!({ "metadata": { "name": "data" }, "spec": { "storageClassName": "fast" }, "status": { "phase": "Pending" } }))
                .unwrap();
        let std: StorageClass = serde_json::from_value(
            json!({ "metadata": { "name": "standard" }, "provisioner": "rancher.io/local-path" }),
        )
        .unwrap();
        let cl = Cluster {
            claims: HashMap::from([("data".to_string(), Lookup::Found(pvc))]),
            classes: Some(Ok(vec![std])),
            ..Default::default()
        };
        let f = check_pod(&input(p.clone(), Vec::new()), &cl, now());
        assert_eq!(f[0].title, "PersistentVolumeClaim data is not bound");
        assert_eq!(f[0].evidence, ["phase: Pending", "storage class: fast (does not exist)"]);
        let cl = Cluster { claims: HashMap::from([("data".to_string(), Lookup::Missing)]), ..Default::default() };
        assert_eq!(check_pod(&input(p, Vec::new()), &cl, now())[0].title, "PersistentVolumeClaim data does not exist");
    }

    #[test]
    fn missing_config_map_against_missing_key() {
        let p = pod(json!({ "spec": { "nodeName": "n1", "containers": [{ "name": "app", "image": "nginx",
            "env": [
                { "name": "MODE", "valueFrom": { "configMapKeyRef": { "name": "settings", "key": "mode" } } },
                { "name": "OPT", "valueFrom": { "configMapKeyRef": { "name": "extras", "key": "x", "optional": true } } },
                { "name": "PASS", "valueFrom": { "secretKeyRef": { "name": "db", "key": "password" } } },
            ],
            "envFrom": [{ "configMapRef": { "name": "app-config" } }] }] },
            "status": { "phase": "Pending", "containerStatuses": [{ "name": "app", "image": "nginx", "imageID": "", "ready": false, "restartCount": 0,
                "state": { "waiting": { "reason": "CreateContainerConfigError", "message": "configmap \"app-config\" not found" } } }] } }));
        let n = needs(&p, now());
        assert_eq!(n.config_maps, ["settings", "app-config"], "the optional one is not looked up");
        assert_eq!(n.secrets, ["db"]);
        let keys = |k: &[&str]| Lookup::Found(k.iter().map(|s| s.to_string()).collect());
        let cl = Cluster {
            config_maps: HashMap::from([("settings".into(), keys(&["level"])), ("app-config".into(), Lookup::Missing)]),
            secrets: HashMap::from([("db".into(), Lookup::Error("forbidden".into()))]),
            ..Default::default()
        };
        let f = check_pod(&input(p, Vec::new()), &cl, now());
        let titles: Vec<&str> = f.iter().map(|f| f.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "ConfigMap app-config does not exist",
                "ConfigMap settings has no key mode",
                "Cannot check Secret db: forbidden"
            ]
        );
        assert_eq!(f[0].evidence[0], "used by envFrom of container app");
        assert!(f[0].evidence[1].contains("CreateContainerConfigError"));
        assert_eq!(f[1].evidence, ["used by env MODE of container app", "keys it has: level"]);
        assert_eq!(f[0].severity, Severity::Error);
        assert_eq!(f[2].severity, Severity::Warn);
    }

    #[test]
    fn image_pull_with_missing_pull_secret() {
        let p = pod(json!({ "spec": { "nodeName": "n1", "imagePullSecrets": [{ "name": "regcred" }],
            "containers": [{ "name": "app", "image": "registry.example/app:nope" }] },
            "status": { "phase": "Pending", "containerStatuses": [{ "name": "app", "image": "registry.example/app:nope", "imageID": "",
                "ready": false, "restartCount": 0,
                "state": { "waiting": { "reason": "ImagePullBackOff", "message": "Back-off pulling image \"registry.example/app:nope\"" } } }] } }));
        assert!(needs(&p, now()).secrets.contains(&"regcred".to_string()));
        let events = vec![ev(
            "Failed",
            "Failed to pull image \"registry.example/app:nope\": rpc error: code = NotFound desc = failed to pull and unpack image: not found",
            "spec.containers{app}",
            3,
        )];
        let cl = Cluster { secrets: HashMap::from([("regcred".into(), Lookup::Missing)]), ..Default::default() };
        let f = check_pod(&input(p, events), &cl, now());
        let img: Vec<&Finding> = f.iter().filter(|f| f.check == "image").collect();
        assert_eq!(img[0].title, "Container app cannot pull its image registry.example/app:nope");
        assert!(
            img[0].evidence[1].contains("not found") && img[0].evidence[1].contains("(×3, last 60s ago)"),
            "{:?}",
            img[0].evidence
        );
        assert_eq!(img[0].evidence.last().unwrap(), "imagePullSecret regcred: does not exist");
        assert!(img[0].next.as_ref().unwrap().tui.contains("`I`"));
    }

    #[test]
    fn a_failed_run_never_restarted_reads_its_log_unless_gone() {
        let p = pod(json!({ "spec": { "restartPolicy": "Never" },
            "status": { "phase": "Failed", "containerStatuses": [{ "name": "app", "image": "nginx:1.27", "imageID": "", "ready": false, "restartCount": 0,
                "state": { "terminated": { "reason": "Error", "exitCode": 1, "finishedAt": "2026-12-13T11:58:00Z" } } }] } }));
        assert_eq!(needs(&p, now()).previous, [("app".to_string(), false)]);
        let evicted = pod(
            json!({ "status": { "phase": "Failed", "reason": "Evicted", "containerStatuses": [{ "name": "app", "image": "nginx:1.27", "imageID": "", "ready": false, "restartCount": 0,
                "state": { "terminated": { "reason": "Error", "exitCode": 137 } } }] } }),
        );
        assert!(needs(&evicted, now()).previous.is_empty(), "evicted: its log is gone");
        let unknown = pod(
            json!({ "status": { "phase": "Failed", "containerStatuses": [{ "name": "app", "image": "nginx:1.27", "imageID": "", "ready": false, "restartCount": 0,
                "state": { "terminated": { "reason": "ContainerStatusUnknown", "exitCode": 137 } } }] } }),
        );
        assert!(needs(&unknown, now()).previous.is_empty(), "the node lost the container");
    }

    #[test]
    fn oom_killed_with_the_limit() {
        let p = pod(
            json!({ "spec": { "containers": [{ "name": "app", "image": "stress", "resources": { "limits": { "memory": "20Mi" } } }] },
            "status": { "phase": "Running", "containerStatuses": [{ "name": "app", "image": "stress", "imageID": "", "ready": false, "restartCount": 4,
                "state": { "waiting": { "reason": "CrashLoopBackOff" } },
                "lastState": { "terminated": { "reason": "OOMKilled", "exitCode": 137, "finishedAt": "2026-12-13T11:58:00Z" } } }] } }),
        );
        let n = needs(&p, now());
        assert!(n.memory);
        assert_eq!(
            n.previous,
            [("app".to_string(), false)],
            "waiting to restart: the current log is the run that ended"
        );
        let mut i = input(p, Vec::new());
        i.memory.insert("app".into(), 18.0 * 1024.0 * 1024.0);
        i.previous.insert("app".into(), Ok(vec!["allocating 64Mi".into()]));
        let f = check_pod(&i, &Cluster::default(), now());
        assert_eq!(f[0].check, "oom");
        assert_eq!(f[0].title, "Container app was killed: out of memory (OOMKilled) (restarted 4 times)");
        assert_eq!(
            f[0].evidence,
            [
                "last exit: OOMKilled, code 137: killed (SIGKILL): out of memory, or a failed liveness probe, 2m ago",
                "memory limit: 20Mi",
                "last memory reading: 18Mi (metrics-server)",
                "log of the run that ended, last 1 lines:",
                "  allocating 64Mi",
            ]
        );
        assert!(f[0].next.as_ref().unwrap().tui.contains("raise the memory limit"));
    }

    #[test]
    fn exit_codes_and_crashes() {
        assert_eq!(exit_meaning(1), Some("application error"));
        assert_eq!(exit_meaning(127), Some("command not found"));
        assert_eq!(exit_meaning(139), Some("segmentation fault"));
        assert_eq!(exit_meaning(143), Some("terminated (SIGTERM)"));
        assert_eq!(exit_meaning(42), None);
        let p = pod(json!({ "spec": { "initContainers": [{ "name": "migrate", "image": "busybox" }] },
            "status": { "phase": "Pending", "initContainerStatuses": [{ "name": "migrate", "image": "busybox", "imageID": "", "ready": false,
                "restartCount": 2, "state": { "waiting": { "reason": "CrashLoopBackOff" } },
                "lastState": { "terminated": { "reason": "Error", "exitCode": 1 } } }] } }));
        let mut i = input(p, Vec::new());
        i.previous.insert("migrate".into(), Err("previous terminated container not found".into()));
        let f = check_pod(&i, &Cluster::default(), now());
        let crash = f.iter().find(|f| f.check == "crash").unwrap();
        assert_eq!(crash.title, "Init container migrate keeps crashing (CrashLoopBackOff) (restarted 2 times)");
        assert_eq!(crash.evidence[0], "last exit: Error, code 1: application error");
        assert_eq!(crash.evidence[1], "log of the run that ended: previous terminated container not found");
        assert!(crash.next.as_ref().unwrap().tui.contains("`p`"));
    }

    #[test]
    fn probe_failures() {
        let mut v = running(false, 0);
        merge(
            &mut v,
            json!({ "spec": { "containers": [{ "name": "app", "image": "nginx",
            "readinessProbe": { "tcpSocket": { "port": 9999 }, "periodSeconds": 5 } }] } }),
        );
        let events = vec![
            ev(
                "Unhealthy",
                "Readiness probe failed: dial tcp 10.244.0.5:9999: connect: connection refused",
                "spec.containers{app}",
                12,
            ),
            ev("Unhealthy", "Readiness probe failed: dial tcp 10.244.0.5:9999: i/o timeout", "spec.containers{app}", 2),
        ];
        let f = check_pod(&input(pod(v.clone()), events), &Cluster::default(), now());
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].title, "Readiness probe fails (container app)");
        assert_eq!(f[0].evidence[0], "readiness probe: TCP port 9999, every 5s, fails after 3");
        assert_eq!(f[0].evidence[1], "failed 14 times recently");
        assert_eq!(f[0].severity, Severity::Error);
        // No events: still said, with why there is no more.
        let f = check_pod(&input(pod(v), Vec::new()), &Cluster::default(), now());
        assert_eq!(f[0].title, "Container app is running but not ready");
        assert_eq!(f[0].evidence[1], "no probe failures in recent events (they are kept about an hour)");
    }

    #[test]
    fn stuck_terminating_with_finalizers() {
        let p = pod(
            json!({ "metadata": { "deletionTimestamp": "2026-12-13T11:50:00Z", "finalizers": ["example.com/hold"] },
            "spec": { "nodeName": "n1" },
            "status": { "phase": "Running", "containerStatuses": [{ "name": "app", "image": "nginx", "imageID": "", "ready": false,
                "restartCount": 0, "state": { "terminated": { "reason": "Error", "exitCode": 143 } } }] } }),
        );
        assert_eq!(needs(&p, now()).own_node.as_deref(), Some("n1"));
        let ready =
            node("n1", "4", "8Gi", json!({ "status": { "conditions": [{ "type": "Ready", "status": "True" }] } }));
        let cl = Cluster { nodes: Some(Ok(vec![ready])), ..Default::default() };
        let f = check_pod(&input(p, Vec::new()), &cl, now());
        assert_eq!(f.len(), 1, "a stopping container is no crash: {f:?}");
        assert_eq!(f[0].title, "Stuck terminating");
        assert_eq!(f[0].evidence, ["deletion was due 10m ago", "finalizers: example.com/hold", "node n1: Ready"]);
        assert!(f[0].next.as_ref().unwrap().tui.contains("ctrl-x"));
        // Within the grace period (plus a minute): not stuck yet.
        let p = pod(json!({ "metadata": { "deletionTimestamp": "2026-12-13T11:59:30Z" } }));
        assert_eq!(check_pod(&input(p, Vec::new()), &Cluster::default(), now())[0].severity, Severity::Info);
    }

    #[test]
    fn evicted() {
        let p = pod(json!({ "status": { "phase": "Failed", "reason": "Evicted",
            "message": "The node was low on resource: ephemeral-storage." } }));
        let f = check_pod(&input(p, Vec::new()), &Cluster::default(), now());
        assert_eq!(f[0].check, "evicted");
        assert_eq!(f[0].title, "Evicted");
        assert_eq!(f[0].evidence, ["The node was low on resource: ephemeral-storage."]);
    }

    #[test]
    fn nothing_wrong() {
        let f = check_pod(&input(pod(running(true, 0)), Vec::new()), &Cluster::default(), now());
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].title, "Nothing wrong found: Running, 1/1 ready, 0 restarts");
        assert_eq!(f[0].severity, Severity::Ok);
        let r = Report { kind: Kind::Pod, namespace: "shop".into(), name: "web-1".into(), findings: f };
        assert_eq!(r.render(Surface::Tui), "✓ Nothing wrong found: Running, 1/1 ready, 0 restarts");
        assert_eq!(r.title(), "Why(pod/web-1)");
    }

    #[test]
    fn workload_failed_create_quota() {
        let obj = json!({ "metadata": { "name": "web", "namespace": "shop" }, "spec": { "replicas": 2 },
            "status": { "readyReplicas": 0, "conditions": [{ "type": "ReplicaFailure", "status": "True", "reason": "FailedCreate",
                "message": "pods \"web-abc-x\" is forbidden: exceeded quota: tiny" }] } });
        assert_eq!(
            same_message("Error creating: pods \"web-abc-x\" is forbidden: exceeded quota"),
            same_message("Error creating: pods \"web-abc-y\" is forbidden: exceeded quota")
        );
        let mut e = ev(
            "FailedCreate",
            "Error creating: pods \"web-abc-x\" is forbidden: exceeded quota: tiny, requested: pods=1, used: pods=1, limited: pods=1",
            "",
            7,
        );
        e.kind = "ReplicaSet".into();
        e.name = "web-abc".into();
        let w = WorkloadInput { kind: Kind::Deployment, obj, events: Ok(vec![e]), pods: Vec::new(), not_ready: 0 };
        let f = check_workload(&w, &Cluster::default(), now());
        assert_eq!(f[0].check, "create");
        assert_eq!(f[0].title, "Pods cannot be created");
        assert!(
            f[0].evidence[0].starts_with("ReplicaSet web-abc: FailedCreate: Error creating: pods"),
            "{:?}",
            f[0].evidence
        );
        assert!(f[0].next.as_ref().unwrap().tui.contains(":quota"));
        assert_eq!(f[1].title, "0 of 2 replicas ready");

        // A crash in one of a Deployment's pods points at rolling back too, under the pod's header.
        let mut v = running(false, 3);
        merge(
            &mut v,
            json!({ "status": { "containerStatuses": [{ "name": "app", "image": "x", "imageID": "", "ready": false, "restartCount": 3,
            "state": { "waiting": { "reason": "CrashLoopBackOff" } }, "lastState": { "terminated": { "reason": "Error", "exitCode": 1 } } }] } }),
        );
        let obj = json!({ "metadata": { "name": "web" }, "spec": { "replicas": 1 }, "status": {} });
        let w = WorkloadInput {
            kind: Kind::Deployment,
            obj,
            events: Ok(Vec::new()),
            pods: vec![input(pod(v), Vec::new())],
            not_ready: 9,
        };
        let r = Report {
            kind: Kind::Deployment,
            namespace: "shop".into(),
            name: "web".into(),
            findings: check_workload(&w, &Cluster::default(), now()),
        };
        let text = r.render(Surface::Tui);
        assert!(text.starts_with("▲ 0 of 1 replicas ready"), "{text}");
        assert!(text.contains("▲ 9 pods are not ready; the first 1 are checked below"));
        assert!(text.contains("\n▸ pod/web-1\n✗ Container app keeps crashing"), "{text}");
        assert!(text.contains("`u` on the Deployment rolls back"));
        let json = r.to_json(Surface::Mcp);
        assert_eq!(json["findings"][2]["object"], "pod/web-1");
        assert_eq!(json["findings"][2]["severity"], "error");
        assert!(json["findings"][2]["next"].as_str().unwrap().contains("logs with previous=true"));
    }

    #[test]
    fn kinds() {
        assert_eq!(Kind::parse("deploy"), Some(Kind::Deployment));
        assert_eq!(Kind::parse("deployments.apps"), Some(Kind::Deployment));
        assert_eq!(Kind::parse("PO"), Some(Kind::Pod));
        assert_eq!(Kind::parse("svc"), None);
        assert_eq!(Kind::of("Job"), Some(Kind::Job));
        assert_eq!(Kind::Pod.api_path("a b", "x"), "/api/v1/namespaces/a%20b/pods/x");
    }
}
