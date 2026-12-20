//! `doctor`: scan the cluster for problems and risky configuration, score
//! each kind of resource, and grade the whole scan.
//!
//! Every object gets the worst severity among its findings. An object with
//! no findings, or only `info`, counts 100; `warn` counts 50; `error` counts 0.
//! A kind's score is the mean over its objects. The overall score is, by
//! default, the mean over the kinds that had objects (every kind counts the
//! same); weighted by objects, it is the mean over all objects instead, so a
//! kind with many objects counts for more.

use std::collections::{BTreeMap, HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use k8s_openapi::{
    NamespaceResourceScope,
    api::{
        apps::v1::{DaemonSet, Deployment, StatefulSet},
        batch::v1::{CronJob, Job},
        core::v1::{ConfigMap, Container, Node, PersistentVolumeClaim, Pod, ResourceRequirements, Secret, Service},
        networking::v1::Ingress,
    },
    apimachinery::pkg::util::intstr::IntOrString,
};
use kube::{
    Api, Client,
    api::{ApiResource, DynamicObject, GroupVersionKind, ListParams},
};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    k8s::{Column, Kube, Row, TableData},
    metrics::{self, PodScope, pct},
    x509,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warn,
    Error,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Info => "INFO",
            Severity::Warn => "WARN",
            Severity::Error => "ERROR",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        match s {
            "INFO" => Some(Severity::Info),
            "WARN" => Some(Severity::Warn),
            "ERROR" => Some(Severity::Error),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub kind: &'static str,
    pub namespace: Option<String>,
    pub name: String,
    pub check: &'static str,
    pub message: String,
}

/// How the overall score combines the kinds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Weighting {
    /// The mean of the kind scores.
    #[default]
    Kinds,
    /// The mean over every object.
    Objects,
}

impl Weighting {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "kinds" | "kind" => Some(Weighting::Kinds),
            "objects" | "object" => Some(Weighting::Objects),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Weighting::Kinds => "by kind",
            Weighting::Objects => "by object",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Weighting::Kinds => Weighting::Objects,
            Weighting::Objects => Weighting::Kinds,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct KindScore {
    pub kind: &'static str,
    pub objects: usize,
    pub ok: usize,
    pub info: usize,
    pub warn: usize,
    pub error: usize,
    pub score: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub context: String,
    /// `None` means all namespaces.
    pub namespace: Option<String>,
    pub generated: Timestamp,
    /// The score under `weighting`, and its grade.
    pub score: f64,
    pub grade: char,
    pub weighting: Weighting,
    /// Every kind counts the same.
    pub kind_score: f64,
    /// Every object counts the same.
    pub object_score: f64,
    pub kinds: Vec<KindScore>,
    pub findings: Vec<Finding>,
    /// Kinds that could not be listed (e.g. forbidden by RBAC), with the reason.
    pub skipped: Vec<(String, String)>,
    /// Info and hygiene findings left out in system namespaces (all-namespace
    /// scans only; scan a system namespace by name to see them).
    pub hidden_system: usize,
}

impl Report {
    /// Pick the overall score's weighting.
    pub fn weigh(&mut self, w: Weighting) {
        self.weighting = w;
        self.score = match w {
            Weighting::Kinds => self.kind_score,
            Weighting::Objects => self.object_score,
        };
        self.grade = self.graded();
    }

    /// True when every kind failed to list (no access, API server unreachable),
    /// so the score of 100 means nothing.
    pub fn scanned_nothing(&self) -> bool {
        self.kinds.is_empty() && !self.skipped.is_empty()
    }

    fn graded(&self) -> char {
        if self.scanned_nothing() { '?' } else { grade(self.score) }
    }

    /// Exit status for `podlight doctor`: 1 when it found errors, 2 when it
    /// could not read the cluster at all, else 0. CI gates on this, so a scan
    /// that saw nothing must not pass.
    pub fn exit_code(&self) -> i32 {
        if self.count(Severity::Error) > 0 {
            1
        } else if self.scanned_nothing() {
            2
        } else {
            0
        }
    }

    pub fn count(&self, s: Severity) -> usize {
        self.findings.iter().filter(|f| f.severity == s).count()
    }

    pub fn to_table(&self) -> TableData {
        let columns = ["LEVEL", "KIND", "NAMESPACE", "NAME", "CHECK", "MESSAGE"]
            .iter()
            .map(|n| Column { name: n.to_string(), priority: 0 })
            .collect();
        let rows = self
            .findings
            .iter()
            .map(|f| Row {
                name: f.name.clone(),
                namespace: f.namespace.clone(),
                cells: vec![
                    f.severity.label().into(),
                    f.kind.into(),
                    f.namespace.clone().unwrap_or_else(|| "-".into()),
                    f.name.clone(),
                    f.check.into(),
                    f.message.clone(),
                ],
                ..Default::default()
            })
            .collect();
        TableData { columns, rows }
    }
}

pub fn grade(score: f64) -> char {
    match score {
        s if s >= 90.0 => 'A',
        s if s >= 80.0 => 'B',
        s if s >= 70.0 => 'C',
        s if s >= 60.0 => 'D',
        s if s >= 50.0 => 'E',
        _ => 'F',
    }
}

type Issues = Vec<(Severity, &'static str, String)>;

/// Namespaces that hold the cluster's own components.
pub fn is_system_namespace(ns: &str) -> bool {
    matches!(ns, "kube-system" | "kube-public" | "kube-node-lease" | "local-path-storage")
}

/// Configuration checks about how a workload is written, not whether it works.
/// Platform components break these on purpose (kube-proxy needs the host
/// network), and the user rarely owns them.
const HYGIENE: [&str; 10] = [
    "default-service-account",
    "may-run-as-root",
    "no-liveness-probe",
    "unused",
    "host-namespace",
    "privileged",
    "no-memory-limit",
    "no-requests",
    "no-readiness-probe",
    "image-latest",
];

/// Collects findings and per-kind tallies while scanning.
#[derive(Default)]
struct Scan {
    findings: Vec<Finding>,
    kinds: BTreeMap<&'static str, KindScore>,
    skipped: Vec<(String, String)>,
    /// Leave out info and hygiene findings in system namespaces.
    quiet_system: bool,
    hidden: usize,
}

impl Scan {
    fn record(&mut self, kind: &'static str, ns: Option<String>, name: String, mut issues: Issues) {
        if self.quiet_system && ns.as_deref().is_some_and(is_system_namespace) {
            let before = issues.len();
            issues.retain(|(sev, check, _)| {
                *sev == Severity::Error || (*sev == Severity::Warn && !HYGIENE.contains(check))
            });
            self.hidden += before - issues.len();
        }
        let k = self.kinds.entry(kind).or_insert_with(|| KindScore { kind, ..Default::default() });
        k.objects += 1;
        match issues.iter().map(|i| i.0).max() {
            None => k.ok += 1,
            Some(Severity::Info) => k.info += 1,
            Some(Severity::Warn) => k.warn += 1,
            Some(Severity::Error) => k.error += 1,
        }
        for (severity, check, message) in issues {
            self.findings.push(Finding { severity, kind, namespace: ns.clone(), name: name.clone(), check, message });
        }
    }

    fn list<T>(&mut self, kind: &str, r: Result<Vec<T>, String>) -> Option<Vec<T>> {
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                self.skipped.push((kind.to_string(), e));
                None
            }
        }
    }

    fn finish(mut self, context: String, namespace: Option<String>) -> Report {
        let mut kinds: Vec<KindScore> = self.kinds.into_values().collect();
        for k in &mut kinds {
            k.score = (k.ok + k.info) as f64 * 100.0 / k.objects as f64 + k.warn as f64 * 50.0 / k.objects as f64;
        }
        let kind_score =
            if kinds.is_empty() { 100.0 } else { kinds.iter().map(|k| k.score).sum::<f64>() / kinds.len() as f64 };
        let objects: usize = kinds.iter().map(|k| k.objects).sum();
        let object_score = if objects == 0 {
            100.0
        } else {
            kinds.iter().map(|k| (k.ok + k.info) as f64 * 100.0 + k.warn as f64 * 50.0).sum::<f64>() / objects as f64
        };
        self.findings.sort_by(|a, b| {
            b.severity
                .cmp(&a.severity)
                .then_with(|| a.kind.cmp(b.kind))
                .then_with(|| a.namespace.cmp(&b.namespace))
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut report = Report {
            context,
            namespace,
            generated: Timestamp::now(),
            score: kind_score,
            grade: 'A',
            weighting: Weighting::Kinds,
            kind_score,
            object_score,
            kinds,
            findings: self.findings,
            skipped: self.skipped,
            hidden_system: self.hidden,
        };
        report.grade = report.graded();
        report
    }
}

pub(crate) async fn list_ns<K>(client: &Client, ns: Option<&str>) -> Result<Vec<K>, String>
where
    K: kube::Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + std::fmt::Debug,
    K::DynamicType: Default,
{
    let api: Api<K> = match ns {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    };
    api.list(&ListParams::default()).await.map(|l| l.items).map_err(short_error)
}

/// Like [`list_ns`] with only each object's metadata, for kinds whose checks
/// read nothing else: a ConfigMap may carry megabytes of data.
async fn list_ns_meta<K>(client: &Client, ns: Option<&str>) -> Result<Vec<K>, String>
where
    K: kube::Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + std::fmt::Debug + Default,
    K::DynamicType: Default,
{
    let api: Api<K> = match ns {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    };
    let list = api.list_metadata(&ListParams::default()).await.map_err(short_error)?;
    Ok(list
        .items
        .into_iter()
        .map(|p| {
            let mut k = K::default();
            *k.meta_mut() = p.metadata;
            k
        })
        .collect())
}

/// Secret types the "unused" check skips: managed by Kubernetes or Helm.
/// They are also the large ones (each Helm revision is a Secret), so they are
/// not even listed.
const SYSTEM_SECRET_TYPES: [&str; 3] =
    ["kubernetes.io/service-account-token", "helm.sh/release.v1", "bootstrap.kubernetes.io/token"];

async fn list_user_secrets(client: &Client, ns: Option<&str>) -> Result<Vec<Secret>, String> {
    let api: Api<Secret> = match ns {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    };
    let fields = SYSTEM_SECRET_TYPES.iter().map(|t| format!("type!={t}")).collect::<Vec<_>>().join(",");
    api.list(&ListParams::default().fields(&fields)).await.map(|l| l.items).map_err(short_error)
}

/// cert-manager's Certificates: none when the cluster does not serve the kind.
async fn list_certificates(client: &Client, ns: Option<&str>) -> Result<Vec<DynamicObject>, String> {
    let gvk = GroupVersionKind::gvk("cert-manager.io", "v1", "Certificate");
    let ar = ApiResource::from_gvk_with_plural(&gvk, "certificates");
    let api: Api<DynamicObject> = match ns {
        Some(ns) => Api::namespaced_with(client.clone(), ns, &ar),
        None => Api::all_with(client.clone(), &ar),
    };
    match api.list(&ListParams::default()).await {
        Ok(l) => Ok(l.items),
        Err(kube::Error::Api(s)) if s.code == 404 => Ok(Vec::new()),
        Err(e) => Err(short_error(e)),
    }
}

pub(crate) fn short_error(e: kube::Error) -> String {
    match e {
        kube::Error::Api(s) => s.message.to_string(),
        other => other.to_string(),
    }
}

fn meta_name(m: &kube::api::ObjectMeta) -> (Option<String>, String) {
    (m.namespace.clone(), m.name.clone().unwrap_or_default())
}

/// Scan `namespace` (or all namespaces) plus cluster-scoped nodes.
pub async fn run(kube: &Kube, namespace: Option<&str>) -> Report {
    let c = &kube.client;
    use crate::traffic;
    let edge = async {
        let kinds = [
            ("Gateway", traffic::Kind::Gateway),
            ("HTTPRoute", traffic::Kind::HTTPRoute),
            ("GRPCRoute", traffic::Kind::GRPCRoute),
            ("TLSRoute", traffic::Kind::TLSRoute),
            ("TCPRoute", traffic::Kind::TCPRoute),
            ("UDPRoute", traffic::Kind::UDPRoute),
        ];
        futures::future::join_all(
            kinds.map(|(name, k)| async move { (name, k, traffic::list_kind(kube, k, namespace).await) }),
        )
        .await
    };
    let (edge, classes, scalers) =
        tokio::join!(edge, traffic::ingress_classes(kube), crate::autoscale::list_autoscalers(kube, namespace));
    let (pods, deploys, stss, dss, jobs, cjs, svcs, cms, secrets, pvcs, ings, nodes, usage, certs) = tokio::join!(
        list_ns::<Pod>(c, namespace),
        list_ns::<Deployment>(c, namespace),
        list_ns::<StatefulSet>(c, namespace),
        list_ns::<DaemonSet>(c, namespace),
        list_ns::<Job>(c, namespace),
        list_ns::<CronJob>(c, namespace),
        list_ns::<Service>(c, namespace),
        list_ns_meta::<ConfigMap>(c, namespace),
        list_user_secrets(c, namespace),
        list_ns::<PersistentVolumeClaim>(c, namespace),
        list_ns::<Ingress>(c, namespace),
        async { Api::<Node>::all(c.clone()).list(&ListParams::default()).await.map(|l| l.items).map_err(short_error) },
        metrics::fetch(kube, &PodScope::None),
        list_certificates(c, namespace),
    );

    // Scanning everything: keep system namespaces to real failures. Scanning
    // kube-system by name: show it all.
    let mut scan = Scan { quiet_system: namespace.is_none(), ..Default::default() };
    let now = Timestamp::now();
    let pods = scan.list("Pod", pods);
    let secrets = scan.list("Secret", secrets);
    let svcs = scan.list("Service", svcs);

    if let Some(pods) = &pods {
        for p in pods {
            let (ns, name) = meta_name(&p.metadata);
            scan.record("Pod", ns, name, check_pod(p, now));
        }
    }
    if let Some(list) = scan.list("Deployment", deploys) {
        for d in &list {
            let want = d.spec.replicas.unwrap_or(1);
            let st = d.status.as_ref();
            let avail = st.and_then(|s| s.available_replicas).unwrap_or(0);
            let mut i = replica_issues(want, avail, "available");
            let stalled = st.and_then(|s| s.conditions.as_ref()).into_iter().flatten().any(|c| {
                c.type_.as_deref() == Some("Progressing")
                    && c.status.as_deref() == Some("False")
                    && c.reason.as_deref() == Some("ProgressDeadlineExceeded")
            });
            if stalled {
                i.push((Severity::Error, "rollout-stalled", "rollout exceeded its progress deadline".into()));
            }
            let (ns, name) = meta_name(&d.metadata);
            scan.record("Deployment", ns, name, i);
        }
    }
    if let Some(list) = scan.list("StatefulSet", stss) {
        for s in &list {
            let want = s.spec.replicas.unwrap_or(1);
            let ready = s.status.as_ref().and_then(|s| s.ready_replicas).unwrap_or(0);
            let (ns, name) = meta_name(&s.metadata);
            scan.record("StatefulSet", ns, name, replica_issues(want, ready, "ready"));
        }
    }
    if let Some(list) = scan.list("DaemonSet", dss) {
        for d in &list {
            let mut i = Issues::new();
            if let Some(st) = &d.status {
                i = replica_issues(st.desired_number_scheduled, st.number_ready, "ready");
                if st.number_misscheduled > 0 {
                    let msg = format!("{} pod(s) running on nodes they should not", st.number_misscheduled);
                    i.push((Severity::Warn, "misscheduled", msg));
                }
            }
            let (ns, name) = meta_name(&d.metadata);
            scan.record("DaemonSet", ns, name, i);
        }
    }
    if let Some(list) = scan.list("Job", jobs) {
        for j in &list {
            let mut i = Issues::new();
            let failed = j
                .status
                .as_ref()
                .and_then(|s| s.conditions.as_ref())
                .into_iter()
                .flatten()
                .find(|c| c.type_ == "Failed" && c.status == "True");
            if let Some(c) = failed {
                let why = c.reason.clone().or(c.message.clone()).unwrap_or_default();
                i.push((Severity::Warn, "job-failed", format!("job failed: {why}")));
            }
            let (ns, name) = meta_name(&j.metadata);
            scan.record("Job", ns, name, i);
        }
    }
    if let Some(list) = scan.list("CronJob", cjs) {
        for cj in &list {
            let mut i = Issues::new();
            if cj.spec.suspend == Some(true) {
                i.push((Severity::Info, "suspended", "cronjob is suspended".into()));
            }
            let (ns, name) = meta_name(&cj.metadata);
            scan.record("CronJob", ns, name, i);
        }
    }
    if let Some(svcs) = &svcs {
        for s in svcs {
            let (ns, name) = meta_name(&s.metadata);
            scan.record("Service", ns.clone(), name, check_service(s, ns.as_deref(), pods.as_deref()));
        }
    }

    // What pods reference, for "unused" checks. Only meaningful if pods were listed.
    let refs = pods.as_deref().map(References::from_pods);
    if let Some(list) = scan.list("ConfigMap", cms) {
        for cm in &list {
            let (ns, name) = meta_name(&cm.metadata);
            let mut i = Issues::new();
            if let Some(r) = &refs
                && name != "kube-root-ca.crt"
                && !r.config_maps.contains(&(ns.clone(), name.clone()))
            {
                i.push((Severity::Info, "unused", "not referenced by any pod".into()));
            }
            scan.record("ConfigMap", ns, name, i);
        }
    }
    let ings = scan.list("Ingress", ings);
    // TLS Secrets → the Ingresses that use them.
    let mut tls_secrets: BTreeMap<(Option<String>, String), Vec<String>> = BTreeMap::new();
    for ing in ings.iter().flatten() {
        let (ns, name) = meta_name(&ing.metadata);
        for t in ing.spec.as_ref().and_then(|s| s.tls.as_ref()).into_iter().flatten() {
            if let Some(n) = &t.secret_name {
                let users = tls_secrets.entry((ns.clone(), n.clone())).or_default();
                if !users.contains(&name) {
                    users.push(name.clone());
                }
            }
        }
    }
    if let Some(secrets) = &secrets {
        for s in secrets {
            let (ns, name) = meta_name(&s.metadata);
            let mut i = Issues::new();
            let system = s.type_.as_deref().is_some_and(|t| SYSTEM_SECRET_TYPES.contains(&t));
            let key = (ns.clone(), name.clone());
            if let Some(r) = &refs
                && !system
                && !r.secrets.contains(&key)
                && !tls_secrets.contains_key(&key)
            {
                i.push((Severity::Info, "unused", "not referenced by any pod or ingress".into()));
            }
            i.extend(check_tls(s, now, tls_secrets.get(&key).map(Vec::as_slice).unwrap_or_default()));
            scan.record("Secret", ns, name, i);
        }
    }
    if let Some(list) = scan.list("PersistentVolumeClaim", pvcs) {
        for pvc in &list {
            let (ns, name) = meta_name(&pvc.metadata);
            let mut i = Issues::new();
            match pvc.status.as_ref().and_then(|s| s.phase.as_deref()) {
                Some("Pending") => i.push((Severity::Warn, "pending", "claim is not bound yet".into())),
                Some("Lost") => i.push((Severity::Error, "lost", "bound volume no longer exists".into())),
                _ => {}
            }
            if let Some(r) = &refs
                && !r.claims.contains(&(ns.clone(), name.clone()))
            {
                i.push((Severity::Info, "unused", "not mounted by any pod".into()));
            }
            scan.record("PersistentVolumeClaim", ns, name, i);
        }
    }
    for ing in ings.iter().flatten() {
        let (ns, name) = meta_name(&ing.metadata);
        scan.record("Ingress", ns.clone(), name, check_ingress(ing, ns, svcs.as_deref(), secrets.as_deref()));
    }
    if let Ok(classes) = &classes {
        for (class, n) in nginx_classes(classes, ings.as_deref()) {
            let used = match n {
                Some(1) => "; 1 Ingress uses it".to_string(),
                Some(n) => format!("; {n} Ingresses use it"),
                None => String::new(),
            };
            let message = format!("{}{used}", traffic::NGINX_NOTE);
            scan.record("IngressClass", None, class, vec![(Severity::Warn, "ingress-nginx", message)]);
        }
    }
    for (name, kind, list) in edge {
        // Nothing to say for a cluster without the kind.
        let Some(list) = scan.list(name, list) else { continue };
        for o in &list {
            let m = &o["metadata"];
            let issues = traffic::doctor(kind, o, now).into_iter().map(|(c, t)| (Severity::Error, c, t)).collect();
            let text = |v: &serde_json::Value| v.as_str().map(str::to_string);
            scan.record(name, text(&m["namespace"]), text(&m["name"]).unwrap_or_default(), issues);
        }
    }
    if let Some(list) = scan.list("HorizontalPodAutoscaler", scalers) {
        for o in &list {
            let issues = crate::autoscale::doctor(o).map(|t| (Severity::Warn, "hpa-broken", t)).into_iter().collect();
            let text = |v: &serde_json::Value| v.as_str().map(str::to_string);
            let m = &o["metadata"];
            let name = text(&m["name"]).unwrap_or_default();
            scan.record("HorizontalPodAutoscaler", text(&m["namespace"]), name, issues);
        }
    }
    if let Some(list) = scan.list("Node", nodes) {
        let usage = usage.ok();
        for n in &list {
            let name = n.metadata.name.clone().unwrap_or_default();
            scan.record("Node", None, name.clone(), check_node(n, &name, usage.as_ref()));
        }
    }
    // cert-manager's Certificates, when the cluster serves the kind.
    if let Some(list) = scan.list("Certificate", certs) {
        for cert in &list {
            let (ns, name) = meta_name(&cert.metadata);
            scan.record("Certificate", ns, name, check_certificate(&cert.data));
        }
    }

    scan.finish(kube.context.clone(), namespace.map(str::to_string))
}

fn replica_issues(want: i32, have: i32, word: &str) -> Issues {
    let mut i = Issues::new();
    if want == 0 {
        i.push((Severity::Info, "scaled-to-zero", "scaled to 0 replicas".into()));
    } else if have == 0 {
        i.push((Severity::Error, "unavailable", format!("0/{want} replicas {word}")));
    } else if have < want {
        i.push((Severity::Warn, "degraded", format!("{have}/{want} replicas {word}")));
    }
    i
}

const BAD_WAITING: [&str; 7] = [
    "CrashLoopBackOff",
    "ImagePullBackOff",
    "ErrImagePull",
    "CreateContainerConfigError",
    "CreateContainerError",
    "InvalidImageName",
    "RunContainerError",
];

fn check_pod(p: &Pod, now: Timestamp) -> Issues {
    let mut i = Issues::new();
    let owner = p.metadata.owner_references.as_ref().and_then(|o| o.first()).map(|o| o.kind.as_str());
    let st = p.status.as_ref();
    let phase = st.and_then(|s| s.phase.as_deref()).unwrap_or("");
    let batch = owner == Some("Job");

    if owner.is_none() {
        i.push((Severity::Warn, "unmanaged", "not managed by a controller; nothing recreates it if it dies".into()));
    }
    match phase {
        "Failed" => {
            let why = st.and_then(|s| s.reason.clone().or(s.message.clone())).unwrap_or_default();
            i.push((Severity::Error, "failed", format!("pod failed {why}").trim().to_string()));
        }
        "Pending" => {
            let created = p.metadata.creation_timestamp.as_ref().map(|t| t.0.as_second());
            if created.is_some_and(|c| now.as_second() - c >= 300) {
                let why = st
                    .and_then(|s| s.conditions.as_ref())
                    .into_iter()
                    .flatten()
                    .find(|c| c.status == "False")
                    .and_then(|c| c.message.clone())
                    .unwrap_or_default();
                i.push((Severity::Warn, "pending", format!("pending for over 5m {why}").trim().to_string()));
            }
        }
        _ => {}
    }

    if phase != "Succeeded" && phase != "Failed" {
        let statuses = st
            .into_iter()
            .flat_map(|s| s.init_container_statuses.iter().flatten().chain(s.container_statuses.iter().flatten()));
        for cs in statuses {
            let waiting = cs.state.as_ref().and_then(|s| s.waiting.as_ref());
            let bad = waiting.and_then(|w| w.reason.as_deref()).filter(|r| BAD_WAITING.contains(r));
            if let Some(reason) = bad {
                i.push((Severity::Error, "container-failing", format!("container {}: {reason}", cs.name)));
            } else if cs.restart_count >= 3 {
                i.push((
                    Severity::Warn,
                    "restarts",
                    format!("container {} restarted {} times", cs.name, cs.restart_count),
                ));
            }
            let oom = cs.last_state.as_ref().and_then(|s| s.terminated.as_ref()).and_then(|t| t.reason.as_deref())
                == Some("OOMKilled");
            if oom {
                i.push((Severity::Warn, "oom-killed", format!("container {} was OOMKilled", cs.name)));
            }
            let running = cs.state.as_ref().is_some_and(|s| s.running.is_some());
            if running && !cs.ready && !batch {
                i.push((Severity::Warn, "not-ready", format!("container {} is running but not ready", cs.name)));
            }
        }
    }

    let Some(spec) = &p.spec else { return i };
    for c in &spec.containers {
        check_container(c, spec.resources.as_ref(), batch, &mut i);
    }
    if [spec.host_network, spec.host_pid, spec.host_ipc].contains(&Some(true)) {
        i.push((Severity::Warn, "host-namespace", "uses the host network, PID or IPC namespace".into()));
    }
    let pod_non_root = spec.security_context.as_ref().and_then(|s| s.run_as_non_root) == Some(true);
    let all_non_root =
        spec.containers.iter().all(|c| c.security_context.as_ref().and_then(|s| s.run_as_non_root) == Some(true));
    if !pod_non_root && !all_non_root {
        i.push((Severity::Info, "may-run-as-root", "runAsNonRoot is not set".into()));
    }
    if spec.service_account_name.as_deref().is_none_or(|s| s == "default") {
        i.push((Severity::Info, "default-service-account", "uses the default service account".into()));
    }
    i
}

/// `whole` is what the pod sets for all its containers together.
fn check_container(c: &Container, whole: Option<&ResourceRequirements>, batch: bool, i: &mut Issues) {
    let n = &c.name;
    let image = c.image.as_deref().unwrap_or_default();
    // The tag is after the last ':' that comes after the last '/' (a registry may have a port).
    let tag = image.rsplit('/').next().and_then(|last| last.split_once(':')).map(|(_, t)| t);
    if !image.contains('@') && matches!(tag, None | Some("latest")) {
        i.push((Severity::Warn, "image-latest", format!("container {n} uses an unpinned image ({image})")));
    }
    let res = c.resources.as_ref();
    let has = |m: Option<&BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>>, k: &str| {
        m.is_some_and(|m| m.contains_key(k))
    };
    let req = res.and_then(|r| r.requests.as_ref());
    let lim = res.and_then(|r| r.limits.as_ref());
    let (pod_req, pod_lim) = (whole.and_then(|r| r.requests.as_ref()), whole.and_then(|r| r.limits.as_ref()));
    if ["cpu", "memory"].iter().any(|k| !has(req, k) && !has(pod_req, k)) {
        i.push((Severity::Warn, "no-requests", format!("container {n} has no CPU/memory requests")));
    }
    if !has(lim, "memory") && !has(pod_lim, "memory") {
        i.push((Severity::Warn, "no-memory-limit", format!("container {n} has no memory limit")));
    }
    if !batch {
        let serves = c.ports.as_ref().is_some_and(|p| !p.is_empty());
        if serves && c.readiness_probe.is_none() {
            i.push((
                Severity::Warn,
                "no-readiness-probe",
                format!("container {n} serves ports but has no readiness probe"),
            ));
        }
        if c.liveness_probe.is_none() {
            i.push((Severity::Info, "no-liveness-probe", format!("container {n} has no liveness probe")));
        }
    }
    if c.security_context.as_ref().and_then(|s| s.privileged) == Some(true) {
        i.push((Severity::Warn, "privileged", format!("container {n} runs privileged")));
    }
}

fn labels_match(selector: &BTreeMap<String, String>, labels: Option<&BTreeMap<String, String>>) -> bool {
    labels.is_some_and(|l| selector.iter().all(|(k, v)| l.get(k) == Some(v)))
}

fn pod_ready(p: &Pod) -> bool {
    p.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.type_ == "Ready" && c.status == "True")
}

fn check_service(s: &Service, ns: Option<&str>, pods: Option<&[Pod]>) -> Issues {
    let mut i = Issues::new();
    let Some(spec) = &s.spec else { return i };
    if spec.type_.as_deref() == Some("ExternalName") {
        return i;
    }
    if spec.type_.as_deref() == Some("LoadBalancer") {
        let has_ip = s
            .status
            .as_ref()
            .and_then(|s| s.load_balancer.as_ref())
            .and_then(|l| l.ingress.as_ref())
            .is_some_and(|v| !v.is_empty());
        if !has_ip {
            i.push((Severity::Info, "lb-pending", "load balancer has no external address yet".into()));
        }
    }
    let Some(selector) = spec.selector.as_ref().filter(|s| !s.is_empty()) else {
        i.push((Severity::Info, "no-selector", "no selector; endpoints are managed by hand".into()));
        return i;
    };
    let Some(pods) = pods else { return i };
    let matching: Vec<&Pod> = pods
        .iter()
        .filter(|p| p.metadata.namespace.as_deref() == ns && labels_match(selector, p.metadata.labels.as_ref()))
        .collect();
    if matching.is_empty() {
        i.push((Severity::Error, "no-pods", "selector matches no pods".into()));
        return i;
    }
    if !matching.iter().any(|p| pod_ready(p)) {
        i.push((Severity::Warn, "no-ready-pods", "no matching pod is ready".into()));
    }
    for port in spec.ports.iter().flatten() {
        if let Some(IntOrString::String(named)) = &port.target_port {
            let found = matching.iter().any(|p| {
                p.spec
                    .iter()
                    .flat_map(crate::k8s::serving_containers)
                    .flat_map(|c| c.ports.iter().flatten())
                    .any(|cp| cp.name.as_deref() == Some(named.as_str()))
            });
            if !found {
                i.push((
                    Severity::Error,
                    "bad-target-port",
                    format!("target port {named:?} is not a port of any matching pod"),
                ));
            }
        }
    }
    i
}

/// The IngressClasses of ingress-nginx, with how many of `ings` use each
/// (`None`: the Ingresses could not be listed).
fn nginx_classes(classes: &[serde_json::Value], ings: Option<&[Ingress]>) -> Vec<(String, Option<usize>)> {
    let known = ings.is_some();
    let ings: Vec<_> = ings.unwrap_or_default().iter().filter_map(|i| serde_json::to_value(i).ok()).collect();
    let nginx = classes.iter().filter(|c| c["spec"]["controller"] == crate::traffic::NGINX);
    nginx
        .filter_map(|c| c["metadata"]["name"].as_str())
        .map(|name| {
            let uses = |i: &&serde_json::Value| crate::traffic::ingress_class(i, classes).as_deref() == Some(name);
            (name.to_string(), known.then(|| ings.iter().filter(uses).count()))
        })
        .collect()
}

fn check_ingress(ing: &Ingress, ns: Option<String>, svcs: Option<&[Service]>, secrets: Option<&[Secret]>) -> Issues {
    let mut i = Issues::new();
    let Some(spec) = &ing.spec else { return i };
    if let Some(svcs) = svcs {
        let backends = spec
            .rules
            .iter()
            .flatten()
            .filter_map(|r| r.http.as_ref())
            .flat_map(|h| &h.paths)
            .map(|p| &p.backend)
            .chain(spec.default_backend.as_ref());
        let mut seen = HashSet::new();
        for b in backends {
            let Some(svc) = &b.service else { continue };
            let exists =
                svcs.iter().any(|s| s.metadata.namespace == ns && s.metadata.name.as_deref() == Some(&svc.name));
            if !exists && seen.insert(svc.name.clone()) {
                i.push((Severity::Error, "missing-service", format!("backend service {} does not exist", svc.name)));
            }
        }
    }
    if let Some(secrets) = secrets {
        for t in spec.tls.iter().flatten() {
            let Some(name) = &t.secret_name else { continue };
            let exists = secrets.iter().any(|s| s.metadata.namespace == ns && s.metadata.name.as_ref() == Some(name));
            if !exists {
                i.push((Severity::Error, "missing-tls-secret", format!("TLS secret {name} does not exist")));
            }
        }
    }
    i
}

const TLS_TYPE: &str = "kubernetes.io/tls";
/// Set by cert-manager on the Secrets it issues.
const CERT_MANAGER_CERTIFICATE: &str = "cert-manager.io/certificate-name";
const DAY: i64 = 86_400;

/// A TLS Secret's certificate: expired, expiring, not valid yet, or unreadable.
/// `users` are the Ingresses that use the Secret.
fn check_tls(s: &Secret, now: Timestamp, users: &[String]) -> Issues {
    let mut i = Issues::new();
    if s.type_.as_deref() != Some(TLS_TYPE) {
        return i;
    }
    let managed = s.metadata.annotations.as_ref().and_then(|a| a.get(CERT_MANAGER_CERTIFICATE)).map(String::as_str);
    match s.data.as_ref().and_then(|d| d.get("tls.crt")).and_then(|b| x509::first_pem(&b.0)) {
        Some(c) => i.extend(cert_issue(&c, now, managed, users)),
        None => i.push((Severity::Info, "cert-unreadable", "tls.crt is not a readable certificate".into())),
    }
    i
}

/// How soon a certificate expires matters: expired is an error, within 14
/// days a warning, within 30 days worth knowing.
fn expiry_severity(left: SignedDuration) -> Option<Severity> {
    match left.as_secs() {
        s if s <= 0 => Some(Severity::Error),
        s if s <= 14 * DAY => Some(Severity::Warn),
        s if s <= 30 * DAY => Some(Severity::Info),
        _ => None,
    }
}

fn days(d: SignedDuration) -> String {
    match d.as_secs().abs() / DAY {
        0 => "less than a day".into(),
        1 => "1 day".into(),
        n => format!("{n} days"),
    }
}

fn cert_issue(
    c: &x509::Cert,
    now: Timestamp,
    managed: Option<&str>,
    users: &[String],
) -> Option<(Severity, &'static str, String)> {
    let left = c.not_after.duration_since(now);
    let date = |t: Timestamp| t.strftime("%Y-%m-%d").to_string();
    let mut parts = Vec::new();
    let (severity, check, head) = match expiry_severity(left) {
        Some(Severity::Error) => (Severity::Error, "cert-expired", format!("certificate expired {} ago", days(left))),
        _ if c.not_before > now => {
            (Severity::Warn, "cert-not-yet-valid", format!("certificate is valid from {}", date(c.not_before)))
        }
        // cert-manager renews ahead of expiry: 30 days out is expected, not news.
        Some(Severity::Info) if managed.is_some() => return None,
        Some(sev) => {
            parts.push(date(c.not_after));
            (sev, "cert-expiring", format!("certificate expires in {}", days(left)))
        }
        None => return None,
    };
    parts.extend(c.label());
    if !users.is_empty() {
        parts.push(format!("used by Ingress {}", users.join(", ")));
    }
    if let Some(m) = managed {
        parts.push(format!("managed by cert-manager Certificate {m}"));
    }
    let message = if parts.is_empty() { head } else { format!("{head} ({})", parts.join(", ")) };
    Some((severity, check, message))
}

/// A cert-manager Certificate whose `Ready` condition is `False`.
fn check_certificate(obj: &serde_json::Value) -> Issues {
    let mut i = Issues::new();
    let conditions = obj["status"]["conditions"].as_array().into_iter().flatten();
    for c in conditions.filter(|c| c["type"] == "Ready" && c["status"] == "False") {
        let (reason, msg) = (c["reason"].as_str().unwrap_or_default(), c["message"].as_str().unwrap_or_default());
        let why = match (reason, msg) {
            ("", "") => String::new(),
            (r, "") => format!(": {r}"),
            ("", m) => format!(": {m}"),
            (r, m) => format!(": {m} ({r})"),
        };
        i.push((Severity::Warn, "cert-not-ready", format!("certificate is not ready{why}")));
    }
    i
}

/// When each TLS Secret's certificate expires, by (namespace, name); `None`
/// when `tls.crt` cannot be read. For the Secret list's EXPIRES column.
pub type Expiry = HashMap<(Option<String>, String), Option<Timestamp>>;

/// [`Expiry`] by namespace scope (None = all), shared by the clones of one
/// [`Kube`]: the web UI refreshes a list every few seconds.
pub type ExpiryCache = std::sync::Arc<std::sync::Mutex<HashMap<Option<String>, (std::time::Instant, Expiry)>>>;

/// How long [`tls_expiry`] reuses what it read.
const EXPIRY_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// The TLS Secrets of `ns` (a set `a,b` is read one namespace at a time) and
/// when their certificates expire.
pub async fn tls_expiry(kube: &Kube, ns: Option<&str>) -> Result<Expiry, String> {
    let set = crate::k8s::namespaces(ns);
    if set.len() < 2 {
        return tls_expiry_one(kube, ns).await;
    }
    let mut all = futures::future::join_all(set.iter().map(|n| tls_expiry_one(kube, Some(n)))).await;
    if all.iter().all(|e| e.is_err()) {
        return all.pop().unwrap_or_else(|| Ok(Expiry::new()));
    }
    Ok(all.into_iter().flatten().flatten().collect())
}

async fn tls_expiry_one(kube: &Kube, ns: Option<&str>) -> Result<Expiry, String> {
    let key = ns.map(str::to_string);
    if let Some((at, e)) = kube.tls_expiry.lock().unwrap().get(&key)
        && at.elapsed() < EXPIRY_TTL
    {
        return Ok(e.clone());
    }
    let api: Api<Secret> = match ns {
        Some(ns) => Api::namespaced(kube.client.clone(), ns),
        None => Api::all(kube.client.clone()),
    };
    let list = api.list(&ListParams::default().fields(&format!("type={TLS_TYPE}"))).await.map_err(short_error)?;
    let e: Expiry = list
        .items
        .iter()
        .map(|s| {
            let at = s.data.as_ref().and_then(|d| d.get("tls.crt")).and_then(|b| x509::first_pem(&b.0));
            (meta_name(&s.metadata), at.map(|c| c.not_after))
        })
        .collect();
    kube.tls_expiry.lock().unwrap().insert(key, (std::time::Instant::now(), e.clone()));
    Ok(e)
}

/// `in 9d`, `3d ago` (hours under a day), `?` when unreadable.
fn expires_cell(at: Option<Timestamp>, now: Timestamp) -> String {
    let Some(at) = at else { return "?".into() };
    let s = at.duration_since(now).as_secs();
    let n = if s.abs() >= DAY { format!("{}d", s.abs() / DAY) } else { format!("{}h", s.abs() / 3600) };
    if s > 0 { format!("in {n}") } else { format!("{n} ago") }
}

/// Add the wide EXPIRES column (before AGE) to a Secret table.
pub fn add_expires_column(data: &mut TableData, expiry: &Expiry, now: Timestamp) {
    let at = data.columns.iter().position(|c| c.name == "AGE").unwrap_or(data.columns.len());
    data.columns.insert(at, Column { name: "EXPIRES".into(), priority: 1 });
    for r in &mut data.rows {
        let cell =
            expiry.get(&(r.namespace.clone(), r.name.clone())).map(|e| expires_cell(*e, now)).unwrap_or_default();
        if r.cells.len() >= at {
            r.cells.insert(at, cell);
        }
    }
}

/// A list of core Secrets: the one that gets EXPIRES.
pub fn is_secrets(res: &crate::k8s::Resource) -> bool {
    res.kind == "Secret" && res.group.is_empty()
}

fn check_node(n: &Node, name: &str, usage: Option<&metrics::Snapshot>) -> Issues {
    let mut i = Issues::new();
    for c in n.status.as_ref().and_then(|s| s.conditions.as_ref()).into_iter().flatten() {
        match (c.type_.as_str(), c.status.as_str()) {
            ("Ready", s) if s != "True" => i.push((Severity::Error, "not-ready", "node is not Ready".into())),
            ("MemoryPressure" | "DiskPressure" | "PIDPressure", "True") => {
                i.push((Severity::Error, "pressure", format!("node reports {}", c.type_)))
            }
            _ => {}
        }
    }
    if n.spec.as_ref().and_then(|s| s.unschedulable) == Some(true) {
        i.push((Severity::Warn, "cordoned", "node is cordoned (unschedulable)".into()));
    }
    if let Some(m) = usage
        && let (Some(u), Some(a)) = (m.nodes.get(name), m.node_alloc.get(name))
    {
        for (what, used, total) in [("CPU", u.cpu, a.cpu), ("memory", u.mem, a.mem)] {
            if let Some(p) = pct(used, total).filter(|p| *p >= 90.0) {
                i.push((Severity::Warn, "high-usage", format!("{what} usage at {p:.0}% of allocatable")));
            }
        }
    }
    i
}

/// ConfigMaps, Secrets and PVCs that pods refer to, keyed by (namespace, name).
#[derive(Default)]
struct References {
    config_maps: HashSet<(Option<String>, String)>,
    secrets: HashSet<(Option<String>, String)>,
    claims: HashSet<(Option<String>, String)>,
}

impl References {
    fn from_pods(pods: &[Pod]) -> Self {
        let mut r = References::default();
        for p in pods {
            let ns = p.metadata.namespace.clone();
            let Some(spec) = &p.spec else { continue };
            let mut cm = |n: &str| r.config_maps.insert((ns.clone(), n.to_string()));
            for v in spec.volumes.iter().flatten() {
                if let Some(c) = &v.config_map {
                    cm(&c.name);
                }
                for src in v.projected.as_ref().and_then(|p| p.sources.as_ref()).into_iter().flatten() {
                    if let Some(c) = &src.config_map {
                        cm(&c.name);
                    }
                }
            }
            let containers = spec.containers.iter().chain(spec.init_containers.iter().flatten());
            for c in containers.clone() {
                for e in c.env.iter().flatten() {
                    if let Some(k) = e.value_from.as_ref().and_then(|v| v.config_map_key_ref.as_ref()) {
                        cm(&k.name);
                    }
                }
                for e in c.env_from.iter().flatten() {
                    if let Some(k) = &e.config_map_ref {
                        cm(&k.name);
                    }
                }
            }
            let mut sec = |n: &str| r.secrets.insert((ns.clone(), n.to_string()));
            for v in spec.volumes.iter().flatten() {
                if let Some(n) = v.secret.as_ref().and_then(|s| s.secret_name.as_deref()) {
                    sec(n);
                }
                for src in v.projected.as_ref().and_then(|p| p.sources.as_ref()).into_iter().flatten() {
                    if let Some(s) = &src.secret {
                        sec(&s.name);
                    }
                }
            }
            for c in containers {
                for e in c.env.iter().flatten() {
                    if let Some(k) = e.value_from.as_ref().and_then(|v| v.secret_key_ref.as_ref()) {
                        sec(&k.name);
                    }
                }
                for e in c.env_from.iter().flatten() {
                    if let Some(k) = &e.secret_ref {
                        sec(&k.name);
                    }
                }
            }
            for s in spec.image_pull_secrets.iter().flatten() {
                sec(&s.name);
            }
            let pod = p.metadata.name.as_deref().unwrap_or_default();
            for v in spec.volumes.iter().flatten() {
                if let Some(c) = &v.persistent_volume_claim {
                    r.claims.insert((ns.clone(), c.claim_name.clone()));
                }
                // A generic ephemeral volume's PVC is named POD-VOLUME by the API server.
                if v.ephemeral.is_some() {
                    r.claims.insert((ns.clone(), format!("{pod}-{}", v.name)));
                }
            }
        }
        r
    }
}

/// Plain-text report for the `podlight doctor` command.
pub fn render_text(r: &Report, color: bool) -> String {
    use std::fmt::Write;
    let paint = |code: &str, s: &str| if color { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() };
    let sev = |s: Severity| match s {
        Severity::Error => paint("31;1", "ERROR"),
        Severity::Warn => paint("33;1", "WARN "),
        Severity::Info => paint("90", "INFO "),
    };
    let mut out = String::new();
    let scope = r.namespace.as_deref().unwrap_or("all namespaces");
    let _ = writeln!(out, "podlight doctor: context {}, namespace {scope}", r.context);
    let grade_code = match r.grade {
        'A' | 'B' => "32;1",
        'C' | 'D' => "33;1",
        _ => "31;1",
    };
    let (other, other_score) = match r.weighting {
        Weighting::Kinds => (Weighting::Objects, r.object_score),
        Weighting::Objects => (Weighting::Kinds, r.kind_score),
    };
    let _ = writeln!(
        out,
        "\nGrade {} ({:.0}% {}; {:.0}% {}): {} errors, {} warnings, {} info\n",
        paint(grade_code, &r.grade.to_string()),
        r.score,
        r.weighting.label(),
        other_score,
        other.label(),
        r.count(Severity::Error),
        r.count(Severity::Warn),
        r.count(Severity::Info)
    );
    let _ = writeln!(
        out,
        "  {:<22} {:>7} {:>5} {:>5} {:>5} {:>6} {:>6}",
        "KIND", "OBJECTS", "OK", "INFO", "WARN", "ERROR", "SCORE"
    );
    for k in &r.kinds {
        let _ = writeln!(
            out,
            "  {:<22} {:>7} {:>5} {:>5} {:>5} {:>6} {:>5.0}%",
            k.kind, k.objects, k.ok, k.info, k.warn, k.error, k.score
        );
    }
    for (kind, why) in &r.skipped {
        let _ = writeln!(out, "  {:<22} skipped: {why}", kind);
    }
    if r.hidden_system > 0 {
        let _ = writeln!(
            out,
            "\n  {} info and configuration findings in system namespaces are hidden (scan -n kube-system to see them)",
            r.hidden_system
        );
    }
    if !r.findings.is_empty() {
        let _ = writeln!(out);
    }
    let obj = |f: &Finding| match &f.namespace {
        Some(ns) => format!("{}/{}", ns, f.name),
        None => f.name.clone(),
    };
    let kind_w = r.findings.iter().map(|f| f.kind.len()).max().unwrap_or(0);
    let obj_w = r.findings.iter().map(|f| obj(f).len()).max().unwrap_or(0);
    let check_w = r.findings.iter().map(|f| f.check.len()).max().unwrap_or(0);
    for f in &r.findings {
        let _ = writeln!(
            out,
            "{} {:<kind_w$} {:<obj_w$} {:<check_w$} {}",
            sev(f.severity),
            f.kind,
            obj(f),
            f.check,
            f.message
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tls_secret(pem: &str, annotations: &[(&str, &str)]) -> Secret {
        let mut s = Secret { type_: Some(TLS_TYPE.into()), ..Default::default() };
        s.data = Some([("tls.crt".to_string(), k8s_openapi::ByteString(pem.as_bytes().to_vec()))].into());
        s.metadata.annotations = Some(annotations.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
        s
    }

    fn cert(not_after: Timestamp) -> x509::Cert {
        x509::Cert {
            not_before: "2020-01-01T00:00:00Z".parse().unwrap(),
            not_after,
            cn: Some("shop.example.com".into()),
            dns: None,
        }
    }

    #[test]
    fn a_named_target_port_may_be_a_native_sidecars() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "web-1", "namespace": "shop", "labels": { "app": "web" } },
            "spec": {
                "containers": [{ "name": "app", "ports": [{ "name": "http", "containerPort": 8080 }] }],
                "initContainers": [
                    { "name": "proxy", "restartPolicy": "Always", "ports": [{ "name": "https", "containerPort": 8443 }] },
                    { "name": "setup", "ports": [{ "name": "setup", "containerPort": 9000 }] }
                ]
            }
        }))
        .unwrap();
        let svc = |port: &str| -> Service {
            serde_json::from_value(serde_json::json!({
                "metadata": { "name": "web", "namespace": "shop" },
                "spec": { "selector": { "app": "web" }, "ports": [{ "port": 443, "targetPort": port }] }
            }))
            .unwrap()
        };
        let bad = |port: &str| {
            check_service(&svc(port), Some("shop"), Some(std::slice::from_ref(&pod)))
                .iter()
                .any(|(_, check, _)| *check == "bad-target-port")
        };
        assert!(!bad("http"));
        assert!(!bad("https"), "a native sidecar serves its ports");
        assert!(bad("setup"), "an init container that ends serves nothing");
    }

    #[test]
    fn expiry_severities() {
        let d = |n: i64| SignedDuration::from_secs(n * DAY);
        assert_eq!(expiry_severity(d(-1)), Some(Severity::Error));
        assert_eq!(expiry_severity(d(0)), Some(Severity::Error));
        assert_eq!(expiry_severity(d(13)), Some(Severity::Warn));
        assert_eq!(expiry_severity(d(14)), Some(Severity::Warn));
        assert_eq!(expiry_severity(d(29)), Some(Severity::Info));
        assert_eq!(expiry_severity(d(30)), Some(Severity::Info));
        assert_eq!(expiry_severity(d(31)), None);
        assert_eq!(expiry_severity(d(14) + SignedDuration::from_secs(1)), Some(Severity::Info));
    }

    #[test]
    fn tls_checks() {
        let now: Timestamp = "2026-12-13T12:00:00Z".parse().unwrap();
        let at = |days: i64| now + SignedDuration::from_secs(days * DAY);
        let shop = ["shop".to_string()];
        let (sev, check, msg) = cert_issue(&cert(at(-3)), now, None, &shop).unwrap();
        assert_eq!((sev, check), (Severity::Error, "cert-expired"));
        assert_eq!(msg, "certificate expired 3 days ago (CN=shop.example.com, used by Ingress shop)");
        let (sev, check, msg) = cert_issue(&cert(at(9)), now, None, &[]).unwrap();
        assert_eq!((sev, check), (Severity::Warn, "cert-expiring"));
        assert_eq!(msg, "certificate expires in 9 days (2026-12-22, CN=shop.example.com)");
        assert_eq!(cert_issue(&cert(at(20)), now, None, &[]).unwrap().0, Severity::Info);
        assert_eq!(cert_issue(&cert(at(365)), now, None, &[]), None);
        // cert-manager renews ahead: 20 days out is expected, 10 days out is not.
        assert_eq!(cert_issue(&cert(at(20)), now, Some("shop-tls"), &[]), None);
        let (sev, _, msg) = cert_issue(&cert(at(10)), now, Some("shop-tls"), &shop).unwrap();
        assert_eq!(sev, Severity::Warn);
        assert!(msg.ends_with("used by Ingress shop, managed by cert-manager Certificate shop-tls)"), "{msg}");
        let mut future = cert(at(400));
        future.not_before = at(19);
        let (sev, check, msg) = cert_issue(&future, now, None, &[]).unwrap();
        assert_eq!((sev, check), (Severity::Warn, "cert-not-yet-valid"));
        assert_eq!(msg, "certificate is valid from 2027-01-01 (CN=shop.example.com)");

        // Whole Secrets: the openssl fixture (expired 2026-03-01), with the annotation.
        let s = tls_secret(x509::tests::RSA_CN, &[(CERT_MANAGER_CERTIFICATE, "shop")]);
        let i = check_tls(&s, now, &[]);
        assert_eq!(i.len(), 1);
        assert_eq!(i[0].1, "cert-expired");
        assert!(i[0].2.contains("managed by cert-manager Certificate shop"));
        assert!(check_tls(&tls_secret(x509::tests::EC_NO_CN, &[]), now, &[]).is_empty());
        let key = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg\n-----END PRIVATE KEY-----\n";
        for pem in ["", "garbage", key] {
            let i = check_tls(&tls_secret(pem, &[]), now, &[]);
            assert_eq!(
                i,
                vec![(Severity::Info, "cert-unreadable", "tls.crt is not a readable certificate".to_string())]
            );
        }
        let mut no_crt = tls_secret("", &[]);
        no_crt.data = None;
        assert_eq!(check_tls(&no_crt, now, &[])[0].1, "cert-unreadable");
        // Only kubernetes.io/tls Secrets are read.
        let mut opaque = tls_secret("garbage", &[]);
        opaque.type_ = Some("Opaque".into());
        assert!(check_tls(&opaque, now, &[]).is_empty());
    }

    #[test]
    fn certificate_not_ready() {
        let c = serde_json::json!({"status": {"conditions": [
            {"type": "Ready", "status": "False", "reason": "DoesNotExist", "message": "Issuing certificate as Secret does not exist"}
        ]}});
        assert_eq!(
            check_certificate(&c),
            vec![(
                Severity::Warn,
                "cert-not-ready",
                "certificate is not ready: Issuing certificate as Secret does not exist (DoesNotExist)".to_string()
            )]
        );
        let ok = serde_json::json!({"status": {"conditions": [{"type": "Ready", "status": "True"}]}});
        assert!(check_certificate(&ok).is_empty());
        assert!(check_certificate(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn expires_column() {
        let now: Timestamp = "2026-12-13T12:00:00Z".parse().unwrap();
        let row = |n: &str| Row {
            name: n.into(),
            namespace: Some("shop".into()),
            cells: vec![n.into(), "kubernetes.io/tls".into(), "2".into(), "5d".into()],
            ..Default::default()
        };
        let mut t = TableData {
            columns: ["NAME", "TYPE", "DATA", "AGE"]
                .iter()
                .map(|n| Column { name: n.to_string(), priority: 0 })
                .collect(),
            rows: vec![row("a"), row("b"), row("c"), row("d"), row("opaque")],
        };
        let k = |n: &str| (Some("shop".to_string()), n.to_string());
        let e: Expiry = [
            (k("a"), Some(now + SignedDuration::from_secs(9 * DAY + 60))),
            (k("b"), Some(now - SignedDuration::from_secs(3 * DAY + 60))),
            (k("c"), Some(now + SignedDuration::from_secs(5 * 3600 + 60))),
            (k("d"), None),
        ]
        .into();
        add_expires_column(&mut t, &e, now);
        assert_eq!(t.columns[3].name, "EXPIRES");
        assert_eq!(t.columns[3].priority, 1);
        let cells: Vec<&str> = t.rows.iter().map(|r| r.cells[3].as_str()).collect();
        assert_eq!(cells, ["in 9d", "3d ago", "in 5h", "?", ""]);
        assert_eq!(t.rows[0].cells[4], "5d");
    }

    #[test]
    fn grades() {
        assert_eq!(grade(95.0), 'A');
        assert_eq!(grade(80.0), 'B');
        assert_eq!(grade(10.0), 'F');
    }

    #[test]
    fn scoring() {
        let mut s = Scan::default();
        s.record("Pod", None, "a".into(), vec![]);
        s.record("Pod", None, "b".into(), vec![(Severity::Info, "x", String::new())]);
        s.record("Pod", None, "c".into(), vec![(Severity::Warn, "x", String::new())]);
        s.record(
            "Pod",
            None,
            "d".into(),
            vec![(Severity::Error, "x", String::new()), (Severity::Warn, "y", String::new())],
        );
        let r = s.finish("ctx".into(), None);
        // (100 + 100 + 50 + 0) / 4
        assert_eq!(r.kinds[0].score, 62.5);
        assert_eq!(r.grade, 'D');
        assert_eq!(r.findings[0].severity, Severity::Error);
    }

    #[test]
    fn nothing_scanned_does_not_pass() {
        let mut s = Scan::default();
        let _: Option<Vec<()>> = s.list("Pod", Err("Unauthorized".into()));
        let r = s.finish("ctx".into(), None);
        assert!(r.scanned_nothing());
        assert_eq!((r.grade, r.exit_code()), ('?', 2));

        // Some kinds skipped, the rest scanned: graded on what was seen.
        let mut s = Scan::default();
        let _: Option<Vec<()>> = s.list("Secret", Err("forbidden".into()));
        s.record("Pod", None, "a".into(), vec![]);
        let r = s.finish("ctx".into(), None);
        assert_eq!((r.grade, r.exit_code()), ('A', 0));
    }

    #[test]
    fn weighting() {
        // A namespace with one crashing pod among four, and nine healthy kinds of one object each.
        let mut s = Scan::default();
        for (i, kind) in ["Service", "ConfigMap", "Secret", "Deployment", "ReplicaSet", "Ingress", "PVC", "Job", "Sa"]
            .into_iter()
            .enumerate()
        {
            s.record(kind, None, format!("o{i}"), vec![]);
        }
        for i in 0..3 {
            s.record("Pod", None, format!("ok{i}"), vec![]);
        }
        s.record("Pod", None, "crash".into(), vec![(Severity::Error, "x", String::new())]);
        let mut r = s.finish("ctx".into(), None);
        // By kind: (9 × 100 + 75) / 10; by object: 12 of 13 healthy.
        assert_eq!((r.score, r.grade), (97.5, 'A'));
        r.weigh(Weighting::Objects);
        assert!((r.score - 1200.0 / 13.0).abs() < 1e-9);
        assert_eq!(r.weighting, Weighting::Objects);
        r.weigh(Weighting::Kinds);
        assert_eq!(r.score, 97.5);
        assert!(render_text(&r, false).contains("by kind; 92% by object"));
    }

    #[test]
    fn quiets_system_namespaces() {
        let issues = || {
            vec![
                (Severity::Warn, "privileged", String::new()),
                (Severity::Info, "unused", String::new()),
                (Severity::Warn, "pending", String::new()),
            ]
        };
        let mut s = Scan { quiet_system: true, ..Default::default() };
        s.record("Pod", Some("kube-system".into()), "kube-proxy".into(), issues());
        s.record("Pod", Some("default".into()), "app".into(), issues());
        let r = s.finish("ctx".into(), None);
        let in_system: Vec<&str> =
            r.findings.iter().filter(|f| f.namespace.as_deref() == Some("kube-system")).map(|f| f.check).collect();
        assert_eq!(in_system, ["pending"]);
        assert_eq!(r.findings.len(), 4);
        assert_eq!(r.hidden_system, 2);
        assert!(render_text(&r, false).contains("2 info and configuration findings in system namespaces are hidden"));
    }

    #[test]
    fn errors_first() {
        let mut s = Scan::default();
        s.record("Pod", None, "a".into(), vec![(Severity::Warn, "x", String::new())]);
        s.record("Pod", None, "b".into(), vec![(Severity::Error, "x", String::new())]);
        let r = s.finish("ctx".into(), None);
        assert_eq!(r.findings[0].severity, Severity::Error);
    }

    #[test]
    fn resources_of_the_whole_pod_cover_its_containers() {
        let issues = |whole: serde_json::Value| {
            let whole: ResourceRequirements = serde_json::from_value(whole).unwrap();
            let c = Container { name: "c".into(), image: Some("a:1".into()), ..Default::default() };
            let mut i = Issues::new();
            check_container(&c, Some(&whole), true, &mut i);
            i.iter().map(|x| x.1).collect::<Vec<_>>()
        };
        let both = serde_json::json!({ "cpu": "1", "memory": "1Gi" });
        assert_eq!(issues(serde_json::json!({ "requests": both, "limits": both })), Vec::<&str>::new());
        assert_eq!(issues(serde_json::json!({ "requests": both })), ["no-memory-limit"]);
        assert_eq!(
            issues(serde_json::json!({ "requests": { "cpu": "1" }, "limits": { "memory": "1Gi" } })),
            ["no-requests"],
            "memory is not covered"
        );
    }

    #[test]
    fn image_tags() {
        let issues = |image: &str| {
            let c = Container { name: "c".into(), image: Some(image.into()), ..Default::default() };
            let mut i = Issues::new();
            check_container(&c, None, true, &mut i);
            i.iter().any(|x| x.1 == "image-latest")
        };
        assert!(issues("nginx"));
        assert!(issues("nginx:latest"));
        assert!(issues("registry:5000/team/app"));
        assert!(!issues("nginx:1.27"));
        assert!(!issues("registry:5000/team/app:v2"));
        assert!(!issues("nginx@sha256:abc"));
    }

    #[test]
    fn ephemeral_volume_claims_are_used() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "web-0", "namespace": "shop"},
            "spec": {"containers": [], "volumes": [
                {"name": "scratch", "ephemeral": {"volumeClaimTemplate": {"spec": {}}}},
                {"name": "data", "persistentVolumeClaim": {"claimName": "data-0"}}
            ]}
        }))
        .unwrap();
        let r = References::from_pods(&[pod]);
        let ns = Some("shop".to_string());
        assert!(r.claims.contains(&(ns.clone(), "web-0-scratch".into())));
        assert!(r.claims.contains(&(ns, "data-0".into())));
    }
}
