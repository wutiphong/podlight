//! The xray tree: workloads down to their pods and containers, the objects
//! the pods reference, and the Services and Ingresses that reach them, each
//! node with its health. Shared by the terminal UI's xray view, the web UI
//! and the MCP server.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow};
use serde::Serialize;
use serde_json::Value;

use crate::k8s::Kube;
use crate::relations::{containers, ingress_backends, name, pod_refs, s, selects, uid};

/// How a node is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Health {
    /// Nothing to say (an Ingress, a suspended CronJob, a running Job).
    Muted,
    Ok,
    Warn,
    Error,
}

impl Health {
    pub fn word(self) -> &'static str {
        match self {
            Health::Muted => "-",
            Health::Ok => "ok",
            Health::Warn => "warn",
            Health::Error => "error",
        }
    }

    pub fn is_problem(self) -> bool {
        matches!(self, Health::Warn | Health::Error)
    }
}

/// One node of the tree.
#[derive(Clone, Debug, Serialize)]
pub struct Node {
    /// The object's kind (`Deployment`, `Pod`, `Container`...); `Namespace`
    /// for the group nodes of an all-namespaces tree, empty for a note.
    pub kind: String,
    pub namespace: Option<String>,
    pub name: String,
    /// A container's pod.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pod: Option<String>,
    pub status: String,
    pub health: Health,
    /// Nodes below with a warning or an error.
    pub problems: usize,
    pub children: Vec<Node>,
}

impl Node {
    fn new(kind: &str, ns: &str, name: &str, status: impl Into<String>, health: Health) -> Self {
        Node {
            kind: kind.into(),
            namespace: (!ns.is_empty()).then(|| ns.to_string()),
            name: name.into(),
            pod: None,
            status: status.into(),
            health,
            problems: 0,
            children: Vec::new(),
        }
    }

    fn note(text: impl Into<String>) -> Self {
        Node::new("", "", "", text, Health::Muted)
    }

    /// The line's text without the tree prefix: `Deployment web`.
    pub fn label(&self) -> String {
        match self.kind.as_str() {
            "" => String::new(),
            k => format!("{k} {}", self.name),
        }
    }

    /// Its status, with the problems below it.
    pub fn status_text(&self) -> String {
        match self.problems {
            0 => self.status.clone(),
            1 => join(&self.status, "1 problem"),
            n => join(&self.status, &format!("{n} problems")),
        }
    }

    /// Count the problems below each node; returns this subtree's (self included).
    fn count(&mut self) -> usize {
        self.problems = self.children.iter_mut().map(Node::count).sum();
        self.problems + usize::from(self.health.is_problem())
    }

    /// The identity of a child within its parent: kind and name (and a
    /// note's text), so open/closed state can be kept by path.
    pub fn key(&self) -> String {
        if self.kind.is_empty() { format!("#{}", self.status) } else { format!("{}/{}", self.kind, self.name) }
    }
}

fn join(a: &str, b: &str) -> String {
    if a.is_empty() { b.to_string() } else { format!("{a} · {b}") }
}

/// Everything listed for a tree.
#[derive(Default)]
pub struct Objects {
    pods: Vec<Value>,
    rss: Vec<Value>,
    deps: Vec<Value>,
    stss: Vec<Value>,
    dss: Vec<Value>,
    jobs: Vec<Value>,
    cjs: Vec<Value>,
    svcs: Vec<Value>,
    ings: Vec<Value>,
    /// Names by namespace; `None` when they could not be listed.
    cms: Option<HashSet<(String, String)>>,
    secrets: Option<HashSet<(String, String)>>,
    /// PVC phase by namespace and name.
    pvcs: Option<HashMap<(String, String), String>>,
    /// What could not be listed (`secrets`, `ingresses`...).
    pub no_access: Vec<String>,
}

/// The collections a tree lists, as `(plural, path under the namespace)`, in the
/// order of [`fetch`]. ConfigMaps and Secrets are read as metadata only.
pub const LISTS: [(&str, &str, &str); 12] = [
    ("pods", "", "pods"),
    ("replicasets", "apps/v1", "replicasets"),
    ("deployments", "apps/v1", "deployments"),
    ("statefulsets", "apps/v1", "statefulsets"),
    ("daemonsets", "apps/v1", "daemonsets"),
    ("jobs", "batch/v1", "jobs"),
    ("cronjobs", "batch/v1", "cronjobs"),
    ("services", "", "services"),
    ("ingresses", "networking.k8s.io/v1", "ingresses"),
    ("configmaps", "", "configmaps"),
    ("secrets", "", "secrets"),
    ("persistentvolumeclaims", "", "persistentvolumeclaims"),
];

/// The path of one of [`LISTS`] in `ns` (all namespaces for `None`).
pub fn list_path(group: &str, plural: &str, ns: Option<&str>) -> String {
    let base = if group.is_empty() { "/api/v1".to_string() } else { format!("/apis/{group}") };
    match ns {
        Some(ns) => format!("{base}/namespaces/{ns}/{plural}"),
        None => format!("{base}/{plural}"),
    }
}

const METADATA_ONLY: &str = "application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1";

async fn items(kube: &Kube, path: String, accept: &str) -> Result<Vec<Value>> {
    let text = kube.get_text(&path, accept).await?;
    let v: Value = serde_json::from_str(&text)?;
    Ok(v["items"].as_array().cloned().unwrap_or_default())
}

/// List everything a tree needs in `ns` (all namespaces for `None`). Only
/// pods are required; a collection that cannot be listed is left out and
/// named in `no_access`.
pub async fn fetch(kube: &Kube, ns: Option<&str>) -> Result<Objects> {
    let get = |i: usize| {
        let (_, group, plural) = LISTS[i];
        let accept = if matches!(plural, "configmaps" | "secrets") { METADATA_ONLY } else { "application/json" };
        items(kube, list_path(group, plural, ns), accept)
    };
    let (pods, rss, deps, stss, dss, jobs, cjs, svcs, ings, cms, secrets, pvcs) =
        tokio::join!(get(0), get(1), get(2), get(3), get(4), get(5), get(6), get(7), get(8), get(9), get(10), get(11));
    let mut o = Objects { pods: pods?, ..Default::default() };
    // Refused (401/403, or not served): left out and named. Any other failure
    // (a timeout, a 500) fails the whole tree, rather than draw it without the owners.
    let mut take = |r: Result<Vec<Value>>, what: &str| -> Result<Option<Vec<Value>>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(e) if refused(&e) => {
                o.no_access.push(what.to_string());
                Ok(None)
            }
            Err(e) => Err(e.context(format!("listing {what}"))),
        }
    };
    let rss = take(rss, "replicasets")?;
    let deps = take(deps, "deployments")?;
    let stss = take(stss, "statefulsets")?;
    let dss = take(dss, "daemonsets")?;
    let jobs = take(jobs, "jobs")?;
    let cjs = take(cjs, "cronjobs")?;
    let svcs = take(svcs, "services")?;
    let ings = take(ings, "ingresses")?;
    let cms = take(cms, "configmaps")?;
    let secrets = take(secrets, "secrets")?;
    let pvcs = take(pvcs, "persistentvolumeclaims")?;
    let names = |l: Vec<Value>| l.iter().map(|x| (ns_of(x).to_string(), name(x).to_string())).collect();
    o.rss = rss.unwrap_or_default();
    o.deps = deps.unwrap_or_default();
    o.stss = stss.unwrap_or_default();
    o.dss = dss.unwrap_or_default();
    o.jobs = jobs.unwrap_or_default();
    o.cjs = cjs.unwrap_or_default();
    o.svcs = svcs.unwrap_or_default();
    o.ings = ings.unwrap_or_default();
    o.cms = cms.map(names);
    o.secrets = secrets.map(names);
    o.pvcs = pvcs.map(|l| {
        l.iter().map(|x| ((ns_of(x).to_string(), name(x).to_string()), s(&x["status"]["phase"]).to_string())).collect()
    });
    Ok(o)
}

/// Did the API server refuse the request (401, 403), or does it not serve
/// that collection (404, an old cluster without networking.k8s.io/v1)?
fn refused(e: &anyhow::Error) -> bool {
    e.chain().any(
        |c| matches!(c.downcast_ref::<kube::Error>(), Some(kube::Error::Api(s)) if matches!(s.code, 401 | 403 | 404)),
    )
}

fn ns_of(o: &Value) -> &str {
    s(&o["metadata"]["namespace"])
}

/// Kinds a tree can start from, with the plural `:xray` shows them by.
pub const ROOT_KINDS: [(&str, &str); 8] = [
    ("Deployment", "deployments"),
    ("StatefulSet", "statefulsets"),
    ("DaemonSet", "daemonsets"),
    ("ReplicaSet", "replicasets"),
    ("Job", "jobs"),
    ("CronJob", "cronjobs"),
    ("Service", "services"),
    ("Pod", "pods"),
];

pub fn rootable(kind: &str) -> bool {
    ROOT_KINDS.iter().any(|(k, _)| *k == kind)
}

/// Kinds a tree of every workload starts from, in this order.
const WORKLOAD_KINDS: [&str; 7] = ["Deployment", "StatefulSet", "DaemonSet", "CronJob", "Job", "ReplicaSet", "Pod"];

/// The roots of a tree: every object of `kind` (and only `name`, if given), or
/// with no kind every workload that nothing else owns. With `group`, the roots
/// are put under one node per namespace.
pub fn build(o: &Objects, kind: Option<&str>, only: Option<&str>, group: bool) -> Result<Vec<Node>> {
    let mut pods_by_ns: HashMap<&str, Vec<&Value>> = HashMap::new();
    for p in &o.pods {
        pods_by_ns.entry(ns_of(p)).or_default().push(p);
    }
    let b = Builder {
        o,
        pods_by_owner: by_owner(&o.pods),
        rss_by_owner: by_owner(&o.rss),
        jobs_by_owner: by_owner(&o.jobs),
        pods_by_ns,
    };
    let mut roots = Vec::new();
    match kind {
        Some(kind) => {
            if !rootable(kind) {
                let kinds: Vec<&str> = ROOT_KINDS.iter().map(|(_, p)| *p).collect();
                return Err(anyhow!("xray cannot start from {kind}; it can from {}", kinds.join(", ")));
            }
            for x in b.list(kind) {
                if only.is_none_or(|n| n == name(x)) {
                    roots.push(b.root(kind, x));
                }
            }
            if let Some(n) = only
                && roots.is_empty()
            {
                return Err(anyhow!("{kind} {n} not found"));
            }
        }
        None => {
            for kind in WORKLOAD_KINDS {
                for x in b.list(kind) {
                    if b.is_root_workload(kind, x) {
                        roots.push(b.root(kind, x));
                    }
                }
            }
        }
    }
    for r in &mut roots {
        r.count();
    }
    if !group {
        return Ok(roots);
    }
    let mut by_ns: Vec<(String, Vec<Node>)> = Vec::new();
    for r in roots {
        let ns = r.namespace.clone().unwrap_or_default();
        match by_ns.iter_mut().find(|(n, _)| *n == ns) {
            Some((_, v)) => v.push(r),
            None => by_ns.push((ns, vec![r])),
        }
    }
    by_ns.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(by_ns
        .into_iter()
        .map(|(ns, children)| {
            let n = children.len();
            let health = children.iter().map(|c| c.health).max().unwrap_or(Health::Muted).max(Health::Ok);
            let mut node =
                Node::new("Namespace", "", &ns, format!("{n} root{}", if n == 1 { "" } else { "s" }), health);
            node.children = children;
            node.count();
            // The namespace itself is not a problem; its roots are counted.
            node.health = if node.problems > 0 { Health::Warn.max(worst(&node.children)) } else { Health::Ok };
            node
        })
        .collect())
}

fn worst(nodes: &[Node]) -> Health {
    nodes.iter().map(|n| n.health.max(worst(&n.children))).max().unwrap_or(Health::Muted)
}

struct Builder<'a> {
    o: &'a Objects,
    /// Objects by the uid of each owner, and pods by namespace, so each
    /// join is a lookup rather than a scan.
    pods_by_owner: HashMap<&'a str, Vec<&'a Value>>,
    rss_by_owner: HashMap<&'a str, Vec<&'a Value>>,
    jobs_by_owner: HashMap<&'a str, Vec<&'a Value>>,
    pods_by_ns: HashMap<&'a str, Vec<&'a Value>>,
}

fn by_owner(list: &[Value]) -> HashMap<&str, Vec<&Value>> {
    let mut m: HashMap<&str, Vec<&Value>> = HashMap::new();
    for x in list {
        for r in x["metadata"]["ownerReferences"].as_array().into_iter().flatten() {
            m.entry(s(&r["uid"])).or_default().push(x);
        }
    }
    m
}

impl<'a> Builder<'a> {
    fn list(&self, kind: &str) -> &'a [Value] {
        let o = self.o;
        match kind {
            "Deployment" => &o.deps,
            "StatefulSet" => &o.stss,
            "DaemonSet" => &o.dss,
            "ReplicaSet" => &o.rss,
            "Job" => &o.jobs,
            "CronJob" => &o.cjs,
            "Service" => &o.svcs,
            _ => &o.pods,
        }
    }

    /// Is `x` a workload nothing in the tree owns? A ReplicaSet of a
    /// Deployment, a Job of a CronJob and a pod of a known controller are not.
    /// An owner that could not be listed does not count: its objects are roots,
    /// so they still show.
    fn is_root_workload(&self, kind: &str, x: &Value) -> bool {
        let listed = |owner: &str| match ROOT_KINDS.iter().find(|(k, _)| *k == owner) {
            Some((_, plural)) => !self.o.no_access.iter().any(|n| n == plural),
            None => false,
        };
        let owned = x["metadata"]["ownerReferences"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| s(&r["kind"]))
            .filter(|k| listed(k))
            .any(|k| match kind {
                "ReplicaSet" => k == "Deployment",
                "Job" => k == "CronJob",
                "Pod" => matches!(k, "ReplicaSet" | "StatefulSet" | "DaemonSet" | "Job"),
                _ => false,
            });
        !owned
    }

    fn pods_of(&self, owner: &Value) -> Vec<&'a Value> {
        self.pods_by_owner.get(uid(owner)).cloned().unwrap_or_default()
    }

    fn pods_in(&self, ns: &str) -> &[&'a Value] {
        self.pods_by_ns.get(ns).map_or(&[], Vec::as_slice)
    }

    fn root(&self, kind: &str, x: &Value) -> Node {
        let (mut node, pods) = match kind {
            "Deployment" => self.deployment(x),
            "CronJob" => self.cronjob(x),
            "Service" => return self.service_root(x),
            "Pod" => {
                let mut n = self.pod(x);
                // A pod of a controller the tree does not know.
                if let Some(r) = x["metadata"]["ownerReferences"].as_array().and_then(|a| a.first()) {
                    n.status = join(&n.status, &format!("owner {} {}", s(&r["kind"]), s(&r["name"])));
                }
                (n, vec![x])
            }
            _ => {
                let pods = self.pods_of(x);
                let mut n = replicas(kind, x);
                n.children = pods.iter().map(|p| self.pod(p)).collect();
                (n, pods)
            }
        };
        if pods.is_empty() && node.children.is_empty() {
            node.children.push(Node::note("no pods"));
        }
        node.children.extend(self.exposure(&pods));
        settle(&mut node);
        node
    }

    fn deployment(&self, d: &Value) -> (Node, Vec<&'a Value>) {
        let mut node = replicas("Deployment", d);
        let rev = |r: &Value| -> i64 {
            s(&r["metadata"]["annotations"]["deployment.kubernetes.io/revision"]).parse().unwrap_or(0)
        };
        let mut owned: Vec<&Value> = self.rss_by_owner.get(uid(d)).cloned().unwrap_or_default();
        owned.sort_by_key(|r| std::cmp::Reverse(rev(r)));
        let (mut all, mut old) = (Vec::new(), 0);
        for r in owned {
            let pods = self.pods_of(r);
            if pods.is_empty() && r["spec"]["replicas"].as_i64().unwrap_or(0) == 0 {
                old += 1;
                continue;
            }
            let mut rs = replicas("ReplicaSet", r);
            rs.status = format!("revision {} · {}", rev(r), rs.status);
            rs.children = pods.iter().map(|p| self.pod(p)).collect();
            node.children.push(rs);
            all.extend(pods);
        }
        if old > 0 {
            let s = if old == 1 { "" } else { "s" };
            node.children.push(Node::note(format!("{old} older ReplicaSet{s} scaled to 0")));
        }
        (node, all)
    }

    fn cronjob(&self, cj: &Value) -> (Node, Vec<&'a Value>) {
        let mut jobs: Vec<&Value> = self.jobs_by_owner.get(uid(cj)).cloned().unwrap_or_default();
        jobs.sort_by(|a, b| s(&b["metadata"]["creationTimestamp"]).cmp(s(&a["metadata"]["creationTimestamp"])));
        let newest_failed = jobs.first().is_some_and(|j| job_health(j).0 == Health::Error);
        let suspended = cj["spec"]["suspend"].as_bool() == Some(true);
        let schedule = s(&cj["spec"]["schedule"]);
        let (status, health) = if suspended {
            (format!("{schedule} · suspended"), Health::Muted)
        } else if newest_failed {
            (format!("{schedule} · last job failed"), Health::Error)
        } else {
            (schedule.to_string(), Health::Ok)
        };
        let mut node = Node::new("CronJob", ns_of(cj), name(cj), status, health);
        let mut all = Vec::new();
        for j in jobs {
            let pods = self.pods_of(j);
            let (h, st) = job_health(j);
            let mut jn = Node::new("Job", ns_of(j), name(j), st, h);
            jn.children = pods.iter().map(|p| self.pod(p)).collect();
            node.children.push(jn);
            all.extend(pods);
        }
        (node, all)
    }

    fn service_root(&self, svc: &Value) -> Node {
        let mut node = self.service(svc);
        let pods: Vec<&Value> =
            self.pods_in(ns_of(svc)).iter().copied().filter(|p| selects(svc, &p["metadata"]["labels"])).collect();
        node.children.extend(pods.iter().map(|p| self.pod(p)));
        if pods.is_empty() && svc["spec"]["selector"].as_object().is_some_and(|m| !m.is_empty()) {
            node.children.push(Node::note("no pods match the selector"));
        }
        node
    }

    fn service(&self, svc: &Value) -> Node {
        let ns = ns_of(svc);
        let sel = svc["spec"]["selector"].as_object().is_some_and(|m| !m.is_empty());
        let ready = self.pods_in(ns).iter().any(|p| selects(svc, &p["metadata"]["labels"]) && pod_ready(p));
        let status = format!("{} {}", s(&svc["spec"]["type"]), s(&svc["spec"]["clusterIP"]));
        let (status, health) = match (sel, ready) {
            // ExternalName, or endpoints managed by hand.
            (false, _) => (status, Health::Muted),
            (true, true) => (status, Health::Ok),
            (true, false) => (join(&status, "no ready pods"), Health::Error),
        };
        let mut node = Node::new("Service", ns, name(svc), status.trim().to_string(), health);
        node.children = self
            .o
            .ings
            .iter()
            .filter(|ing| ns_of(ing) == ns && ingress_backends(ing).iter().any(|b| b == name(svc)))
            .map(|ing| Node::new("Ingress", ns, name(ing), "", Health::Muted))
            .collect();
        node
    }

    /// Services selecting any of `pods`, with their Ingresses.
    fn exposure(&self, pods: &[&Value]) -> Vec<Node> {
        self.o
            .svcs
            .iter()
            .filter(|svc| pods.iter().any(|p| ns_of(p) == ns_of(svc) && selects(svc, &p["metadata"]["labels"])))
            .map(|svc| self.service(svc))
            .collect()
    }

    fn pod(&self, p: &Value) -> Node {
        let ns = ns_of(p);
        let statuses: Vec<&Value> = ["initContainerStatuses", "containerStatuses"]
            .iter()
            .flat_map(|k| p["status"][k].as_array().into_iter().flatten())
            .collect();
        let main = p["status"]["containerStatuses"].as_array().cloned().unwrap_or_default();
        let ready = main.iter().filter(|c| c["ready"].as_bool() == Some(true)).count();
        let restarts: i64 = main.iter().filter_map(|c| c["restartCount"].as_i64()).sum();
        let phase = s(&p["status"]["phase"]);
        // Native sidecars (init containers with `restartPolicy: Always`) are
        // stopped once a pod's main containers finish, often with a non-zero
        // exit; that does not count against a pod that Succeeded.
        let sidecars: HashSet<&str> = if phase == "Succeeded" {
            p["spec"]["initContainers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|c| c["restartPolicy"] == "Always")
                .map(|c| s(&c["name"]))
                .collect()
        } else {
            HashSet::new()
        };
        let reason =
            statuses.iter().filter(|c| !sidecars.contains(s(&c["name"]))).find_map(|c| bad_reason(&c["state"]));
        let want = p["spec"]["containers"].as_array().map_or(main.len(), Vec::len);
        let mut status = format!("{phase} {ready}/{want}");
        if let Some(r) = &reason {
            status = format!("{status} · {r}");
        }
        if restarts > 0 {
            status = format!("{status} · {restarts} restarts");
        }
        let health = if phase == "Failed" || reason.is_some() {
            Health::Error
        } else if phase == "Succeeded" || (phase == "Running" && ready == want) {
            Health::Ok
        } else {
            Health::Warn
        };
        let mut node = Node::new("Pod", ns, name(p), status, health);
        for c in containers(&p["spec"]) {
            let cname = s(&c["name"]);
            let st = statuses.iter().find(|x| s(&x["name"]) == cname);
            let (state, mut h) = container_state(st.copied());
            if sidecars.contains(cname) && h == Health::Error {
                h = Health::Muted;
            }
            let mut cn = Node::new("Container", ns, cname, format!("{state} · {}", s(&c["image"])), h);
            cn.pod = Some(name(p).to_string());
            node.children.push(cn);
        }
        // A missing pull secret only warns in the kubelet's log; public images still pull.
        let pull: HashSet<&str> =
            p["spec"]["imagePullSecrets"].as_array().into_iter().flatten().map(|x| s(&x["name"])).collect();
        for (kind, set) in [("ConfigMap", &self.o.cms), ("Secret", &self.o.secrets)] {
            let mut optional = optional_refs(&p["spec"], kind);
            if kind == "Secret" {
                let other: HashSet<String> = pod_refs(&p["spec"], "Secret")
                    .into_iter()
                    .filter(|(_, how)| how != "imagePullSecret")
                    .map(|(n, _)| n)
                    .collect();
                optional.extend(pull.iter().filter(|n| !other.contains(**n)).map(|n| n.to_string()));
            }
            let mut names: Vec<String> =
                pod_refs(&p["spec"], kind).into_iter().map(|(n, _)| n).filter(|n| n != "kube-root-ca.crt").collect();
            names.sort();
            names.dedup();
            for n in names {
                let (st, h) = match set {
                    None => ("not checked (no access)", Health::Muted),
                    Some(set) if set.contains(&(ns.to_string(), n.clone())) => ("", Health::Ok),
                    Some(_) if optional.contains(&n) => ("optional, not found", Health::Muted),
                    Some(_) => ("not found", Health::Error),
                };
                node.children.push(Node::new(kind, ns, &n, st, h));
            }
        }
        let mut claims: Vec<String> = pod_refs(&p["spec"], "PersistentVolumeClaim")
            .into_iter()
            .chain(crate::relations::ephemeral_claims(p))
            .map(|(n, _)| n)
            .collect();
        claims.sort();
        claims.dedup();
        for n in claims {
            let (st, h) = match self.o.pvcs.as_ref().map(|m| m.get(&(ns.to_string(), n.clone()))) {
                None => ("not checked (no access)".to_string(), Health::Muted),
                Some(None) => ("not found".to_string(), Health::Error),
                Some(Some(phase)) if phase == "Bound" => (phase.clone(), Health::Ok),
                Some(Some(phase)) => (phase.clone(), Health::Warn),
            };
            node.children.push(Node::new("PersistentVolumeClaim", ns, &n, st, h));
        }
        let sa = p["spec"]["serviceAccountName"].as_str().unwrap_or("default");
        if sa != "default" {
            node.children.push(Node::new("ServiceAccount", ns, sa, "", Health::Muted));
        }
        node
    }
}

/// What is left over from the past is not a problem now: failed or evicted
/// pods of a workload that has all its replicas ready (or of a Job that
/// completed), and older failed Jobs of a CronJob whose newest Job did not fail.
fn settle(n: &mut Node) {
    let workload = matches!(n.kind.as_str(), "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job");
    if workload && n.health == Health::Ok {
        for c in n.children.iter_mut().filter(|c| c.kind == "Pod" && c.status.starts_with("Failed")) {
            mute(c);
        }
    }
    if n.kind == "CronJob" && n.health != Health::Error {
        for j in n.children.iter_mut().filter(|c| c.kind == "Job").skip(1) {
            mute(j);
        }
    }
    for c in &mut n.children {
        settle(c);
    }
}

fn mute(n: &mut Node) {
    if n.health.is_problem() {
        n.health = Health::Muted;
    }
    for c in &mut n.children {
        mute(c);
    }
}

/// A Deployment, StatefulSet, DaemonSet or ReplicaSet by its ready replicas.
fn replicas(kind: &str, x: &Value) -> Node {
    let st = &x["status"];
    let (ready, desired) = if kind == "DaemonSet" {
        (st["numberReady"].as_i64().unwrap_or(0), st["desiredNumberScheduled"].as_i64().unwrap_or(0))
    } else {
        (st["readyReplicas"].as_i64().unwrap_or(0), x["spec"]["replicas"].as_i64().unwrap_or(1))
    };
    let health = if desired == 0 {
        Health::Muted
    } else if ready >= desired {
        Health::Ok
    } else if ready == 0 {
        Health::Error
    } else {
        Health::Warn
    };
    if kind == "Job" {
        let (h, st) = job_health(x);
        return Node::new(kind, ns_of(x), name(x), st, h);
    }
    Node::new(kind, ns_of(x), name(x), format!("{ready}/{desired} ready"), health)
}

fn job_health(j: &Value) -> (Health, String) {
    let cond = |t: &str| {
        j["status"]["conditions"].as_array().into_iter().flatten().any(|c| c["type"] == t && c["status"] == "True")
    };
    let done = j["status"]["succeeded"].as_i64().unwrap_or(0);
    let want = j["spec"]["completions"].as_i64().unwrap_or(1);
    let counts = format!("{done}/{want} done");
    if cond("Failed") {
        (Health::Error, format!("failed · {counts}"))
    } else if cond("Complete") {
        (Health::Ok, format!("complete · {counts}"))
    } else {
        (Health::Muted, format!("running · {counts}"))
    }
}

fn pod_ready(p: &Value) -> bool {
    p["status"]["conditions"].as_array().into_iter().flatten().any(|c| c["type"] == "Ready" && c["status"] == "True")
}

/// A failure a container is waiting in or ended with: CrashLoopBackOff,
/// ErrImagePull, OOMKilled, a non-zero exit...
fn bad_reason(state: &Value) -> Option<String> {
    let waiting = s(&state["waiting"]["reason"]);
    if !waiting.is_empty() && is_bad(waiting) {
        return Some(waiting.to_string());
    }
    let t = &state["terminated"];
    if t.is_object() && t["exitCode"].as_i64().unwrap_or(0) != 0 {
        let r = s(&t["reason"]);
        return Some(if r.is_empty() { format!("exit {}", t["exitCode"]) } else { r.to_string() });
    }
    None
}

fn is_bad(reason: &str) -> bool {
    reason.starts_with("Err") || crate::app::BAD_STATUS.iter().any(|b| reason.contains(b))
}

fn container_state(st: Option<&Value>) -> (String, Health) {
    let Some(st) = st else { return ("not started".into(), Health::Warn) };
    let state = &st["state"];
    if let Some(r) = bad_reason(state) {
        return (r, Health::Error);
    }
    if state["running"].is_object() {
        return if st["ready"].as_bool() == Some(true) {
            ("running".into(), Health::Ok)
        } else {
            ("running, not ready".into(), Health::Warn)
        };
    }
    if state["terminated"].is_object() {
        // Exit 0: an init container that finished, or a completed job.
        return (s(&state["terminated"]["reason"]).to_string(), Health::Ok);
    }
    let w = s(&state["waiting"]["reason"]);
    (if w.is_empty() { "waiting".into() } else { w.to_string() }, Health::Warn)
}

/// Names of `kind` a pod references only as optional.
fn optional_refs(spec: &Value, kind: &str) -> HashSet<String> {
    let (vol_key, vol_name, ref_key, from_key) = match kind {
        "ConfigMap" => ("configMap", "name", "configMapKeyRef", "configMapRef"),
        _ => ("secret", "secretName", "secretKeyRef", "secretRef"),
    };
    let mut optional = HashSet::new();
    let mut required = HashSet::new();
    let mut add = |v: &Value, field: &str| {
        if let Some(n) = v[field].as_str() {
            if v["optional"].as_bool() == Some(true) {
                optional.insert(n.to_string());
            } else {
                required.insert(n.to_string());
            }
        }
    };
    for v in spec["volumes"].as_array().into_iter().flatten() {
        add(&v[vol_key], vol_name);
        for src in v["projected"]["sources"].as_array().into_iter().flatten() {
            add(&src[if kind == "ConfigMap" { "configMap" } else { "secret" }], "name");
        }
    }
    for c in containers(spec) {
        for e in c["env"].as_array().into_iter().flatten() {
            add(&e["valueFrom"][ref_key], "name");
        }
        for e in c["envFrom"].as_array().into_iter().flatten() {
            add(&e[from_key], "name");
        }
    }
    optional.retain(|n| !required.contains(n));
    optional
}

/// The tree as text, a health word on each line that has one:
/// `Deployment web  3/3 ready` / `├─ Pod web-1  Pending 0/1 [warn]`.
pub fn render_text(roots: &[Node]) -> String {
    let mut out = Vec::new();
    for r in roots {
        render_node(r, &mut out, "", true, true);
    }
    out.join("\n")
}

fn render_node(n: &Node, out: &mut Vec<String>, prefix: &str, last: bool, root: bool) {
    let mut line = if root { String::new() } else { format!("{prefix}{}", if last { "└─ " } else { "├─ " }) };
    line.push_str(&n.label());
    let status = n.status_text();
    if !status.is_empty() {
        line.push_str(if n.kind.is_empty() { "" } else { "  " });
        line.push_str(&status);
    }
    if n.health.is_problem() {
        line.push_str(&format!(" [{}]", n.health.word()));
    }
    out.push(line);
    let child_prefix = if root { String::new() } else { format!("{prefix}{}", if last { "   " } else { "│  " }) };
    for (i, c) in n.children.iter().enumerate() {
        render_node(c, out, &child_prefix, i + 1 == n.children.len(), false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn objects() -> Objects {
        let pod = |name: &str, owner: &str, waiting: Option<&str>, cm: &str| {
            let state = match waiting {
                Some(r) => json!({"waiting": {"reason": r}}),
                None => json!({"running": {}}),
            };
            json!({
                "metadata": {"name": name, "namespace": "app", "uid": format!("u-{name}"),
                    "labels": {"app": "web"}, "ownerReferences": [{"kind": "ReplicaSet", "uid": owner, "name": "web-1"}]},
                "spec": {"containers": [{"name": "c", "image": "nginx", "envFrom": [{"configMapRef": {"name": cm}}]}]},
                "status": {"phase": if waiting.is_some() { "Pending" } else { "Running" },
                    "conditions": [{"type": "Ready", "status": if waiting.is_some() { "False" } else { "True" }}],
                    "containerStatuses": [{"name": "c", "ready": waiting.is_none(), "restartCount": 0, "state": state}]}
            })
        };
        Objects {
            deps: vec![json!({"metadata": {"name": "web", "namespace": "app", "uid": "d1"},
                "spec": {"replicas": 2}, "status": {"readyReplicas": 1}})],
            rss: vec![json!({"metadata": {"name": "web-1", "namespace": "app", "uid": "rs1",
                "annotations": {"deployment.kubernetes.io/revision": "3"},
                "ownerReferences": [{"kind": "Deployment", "uid": "d1"}]},
                "spec": {"replicas": 2}, "status": {"readyReplicas": 1}})],
            pods: vec![pod("web-a", "rs1", None, "conf"), pod("web-b", "rs1", Some("ImagePullBackOff"), "missing")],
            svcs: vec![json!({"metadata": {"name": "web", "namespace": "app"},
                "spec": {"type": "ClusterIP", "clusterIP": "10.0.0.1", "selector": {"app": "web"}}})],
            ings: vec![json!({"metadata": {"name": "front", "namespace": "app"},
                "spec": {"rules": [{"http": {"paths": [{"backend": {"service": {"name": "web"}}}]}}]}})],
            cms: Some([("app".to_string(), "conf".to_string())].into_iter().collect()),
            secrets: Some(HashSet::new()),
            pvcs: Some(HashMap::new()),
            ..Default::default()
        }
    }

    #[test]
    fn builds_workload_tree_with_health() {
        let roots = build(&objects(), None, None, false).unwrap();
        // The ReplicaSet and pods are owned: only the Deployment is a root.
        assert_eq!(roots.len(), 1);
        let d = &roots[0];
        assert_eq!((d.label(), d.health), ("Deployment web".to_string(), Health::Warn));
        let rs = &d.children[0];
        assert_eq!(rs.kind, "ReplicaSet");
        assert!(rs.status.starts_with("revision 3"));
        let bad = rs.children.iter().find(|p| p.name == "web-b").unwrap();
        assert_eq!(bad.health, Health::Error);
        assert!(bad.status.contains("ImagePullBackOff"));
        let missing = bad.children.iter().find(|c| c.kind == "ConfigMap").unwrap();
        assert_eq!((missing.name.as_str(), missing.health), ("missing", Health::Error));
        let good = rs.children.iter().find(|p| p.name == "web-a").unwrap();
        assert_eq!(good.health, Health::Ok);
        assert!(good.children.iter().any(|c| c.kind == "ConfigMap" && c.health == Health::Ok));
        // The Service selects a ready pod, and its Ingress hangs below it.
        let svc = d.children.iter().find(|c| c.kind == "Service").unwrap();
        assert_eq!(svc.health, Health::Ok);
        assert_eq!(svc.children[0].label(), "Ingress front");
        // Problems below the Deployment: the ReplicaSet (1/2), pod web-b, its
        // container and its missing ConfigMap.
        assert_eq!(d.problems, 4);
        assert!(d.status_text().ends_with("4 problems"));
    }

    #[test]
    fn one_kind_one_name_and_namespace_groups() {
        let o = objects();
        let pods = build(&o, Some("Pod"), None, false).unwrap();
        assert_eq!(pods.len(), 2);
        let one = build(&o, Some("Service"), Some("web"), false).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].children.iter().filter(|c| c.kind == "Pod").count(), 2);
        assert!(build(&o, Some("Service"), Some("nope"), false).is_err());
        assert!(build(&o, Some("ConfigMap"), None, false).is_err());
        let grouped = build(&o, None, None, true).unwrap();
        assert_eq!(grouped[0].label(), "Namespace app");
        assert_eq!(grouped[0].children.len(), 1);
    }

    #[test]
    fn leftovers_and_pull_secrets_are_not_problems() {
        let mut d = Node::new("Deployment", "app", "web", "2/2 ready", Health::Ok);
        let mut evicted = Node::new("Pod", "app", "web-x", "Failed 0/1 · Evicted", Health::Error);
        evicted.children.push(Node::new("Container", "app", "c", "Error", Health::Error));
        d.children.push(evicted);
        settle(&mut d);
        assert_eq!(d.children[0].health, Health::Muted);
        assert_eq!(d.children[0].children[0].health, Health::Muted);
        // A CronJob whose newest Job succeeded: an older failed one is history.
        let mut cj = Node::new("CronJob", "app", "nightly", "@daily", Health::Ok);
        cj.children.push(Node::new("Job", "app", "nightly-2", "complete", Health::Ok));
        cj.children.push(Node::new("Job", "app", "nightly-1", "failed", Health::Error));
        settle(&mut cj);
        assert_eq!(cj.children[1].health, Health::Muted);
        // A missing pull secret is muted; a missing env secret is an error.
        let mut o = objects();
        o.pods[0]["spec"]["imagePullSecrets"] = json!([{"name": "regcred"}]);
        o.pods[0]["spec"]["containers"][0]["env"] =
            json!([{"name": "PW", "valueFrom": {"secretKeyRef": {"name": "db", "key": "pw"}}}]);
        let roots = build(&o, Some("Pod"), Some("web-a"), false).unwrap();
        let secret = |n: &str| roots[0].children.iter().find(|c| c.kind == "Secret" && c.name == n).unwrap().health;
        assert_eq!(secret("regcred"), Health::Muted);
        assert_eq!(secret("db"), Health::Error);
    }

    #[test]
    fn pods_of_an_unlisted_owner_are_roots() {
        let mut o = objects();
        o.rss.clear();
        o.no_access.push("replicasets".into());
        let roots = build(&o, None, None, false).unwrap();
        // The Deployment, and its two pods, whose ReplicaSet could not be listed.
        assert_eq!(roots.iter().filter(|r| r.kind == "Pod").count(), 2);
        assert!(roots.iter().any(|r| r.kind == "Deployment"));
    }

    #[test]
    fn optional_references_are_not_errors() {
        let spec = json!({
            "volumes": [{"name": "v", "configMap": {"name": "maybe", "optional": true}}],
            "containers": [{"name": "c", "envFrom": [{"configMapRef": {"name": "both", "optional": true}}],
                "env": [{"name": "X", "valueFrom": {"configMapKeyRef": {"name": "both", "key": "k"}}}]}]
        });
        let opt = optional_refs(&spec, "ConfigMap");
        assert!(opt.contains("maybe"));
        // Also referenced without optional: required.
        assert!(!opt.contains("both"));
    }

    #[test]
    fn health_rules() {
        let d = |ready: i64, want: i64| {
            replicas(
                "Deployment",
                &json!({"metadata": {"name": "d"}, "spec": {"replicas": want},
                "status": {"readyReplicas": ready}}),
            )
            .health
        };
        assert_eq!(d(2, 2), Health::Ok);
        assert_eq!(d(1, 2), Health::Warn);
        assert_eq!(d(0, 2), Health::Error);
        assert_eq!(d(0, 0), Health::Muted);
        let failed = json!({"spec": {}, "status": {"conditions": [{"type": "Failed", "status": "True"}]}});
        assert_eq!(job_health(&failed).0, Health::Error);
        assert_eq!(bad_reason(&json!({"waiting": {"reason": "ErrImagePull"}})), Some("ErrImagePull".into()));
        assert_eq!(bad_reason(&json!({"waiting": {"reason": "ContainerCreating"}})), None);
        assert_eq!(
            bad_reason(&json!({"terminated": {"exitCode": 137, "reason": "OOMKilled"}})),
            Some("OOMKilled".into())
        );
        assert_eq!(bad_reason(&json!({"terminated": {"exitCode": 0, "reason": "Completed"}})), None);
    }

    #[test]
    fn a_succeeded_pods_stopped_sidecar_is_not_a_problem() {
        let pod = |phase: &str| {
            json!({
                "metadata": {"name": "job-x", "namespace": "app", "uid": "p1"},
                "spec": {"initContainers": [{"name": "proxy", "image": "envoy", "restartPolicy": "Always"}],
                    "containers": [{"name": "main", "image": "busybox"}]},
                "status": {"phase": phase,
                    "initContainerStatuses": [{"name": "proxy", "ready": false,
                        "state": {"terminated": {"exitCode": 137, "reason": "Error"}}}],
                    "containerStatuses": [{"name": "main", "ready": false,
                        "state": {"terminated": {"exitCode": 0, "reason": "Completed"}}}]}
            })
        };
        let o = Objects { pods: vec![pod("Succeeded")], ..Default::default() };
        let roots = build(&o, Some("Pod"), None, false).unwrap();
        assert_eq!(roots[0].health, Health::Ok, "{}", roots[0].status);
        let proxy = roots[0].children.iter().find(|c| c.name == "proxy").unwrap();
        assert_eq!(proxy.health, Health::Muted);
        // A pod that failed still shows it.
        let o = Objects { pods: vec![pod("Failed")], ..Default::default() };
        assert_eq!(build(&o, Some("Pod"), None, false).unwrap()[0].health, Health::Error);
    }

    #[test]
    fn renders_text_with_health_words() {
        let roots = build(&objects(), Some("Deployment"), Some("web"), false).unwrap();
        let text = render_text(&roots);
        assert!(text.starts_with("Deployment web  1/2 ready · 4 problems [warn]"), "{text}");
        assert!(text.contains("├─ ReplicaSet web-1  revision 3"), "{text}");
        assert!(text.contains("ConfigMap missing  not found [error]"), "{text}");
        assert!(text.contains("Ingress front"), "{text}");
    }
}
