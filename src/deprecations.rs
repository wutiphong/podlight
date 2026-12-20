//! Deprecated APIs before a cluster upgrade: what a Kubernetes version removes
//! that something here still uses. The API server converts stored objects to
//! every version it serves, so a list does not tell how they were written;
//! three signals do: the deployed manifest of each Helm release, the
//! `kubectl.kubernetes.io/last-applied-configuration` annotation, and the API
//! server's own `apiserver_requested_deprecated_apis` metric.
//!
//! The table of removals is code, from the official deprecation guide
//! (kubernetes.io/docs/reference/using-api/deprecation-guide), so this works
//! offline. It needs a look with each Kubernetes minor release.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, anyhow, bail};
use futures::StreamExt as _;
use serde::Serialize;
use serde_json::Value;

use crate::{
    explain::{Cmds, Item, note, q},
    helm,
    k8s::{Column, Kube, Resource, Row, TableData},
};

/// The newest Kubernetes minor whose deprecation guide the table was checked
/// against. Removals announced after it are not known.
pub const CHECKED_THROUGH: Minor = Minor(1, 37);

/// A Kubernetes version, major and minor (`"1.34"` in JSON).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Minor(pub u32, pub u32);

impl Serialize for Minor {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl std::fmt::Display for Minor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.0, self.1)
    }
}

impl Minor {
    /// `1.34`, `v1.34`, `1.34.2` or a server's `v1.33.4+k3s1`; the minor's
    /// leading digits count (`33+` from some providers is 33).
    pub fn parse(s: &str) -> Option<Minor> {
        let s = s.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let mut parts = s.splitn(3, '.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?;
        let digits: String = minor.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        Some(Minor(major, digits.parse().ok()?))
    }

    /// The release after this one: the default target of an upgrade.
    pub fn next(self) -> Minor {
        Minor(self.0, self.1 + 1)
    }
}

/// One removed group/version of one kind.
#[derive(Clone, Debug)]
pub struct Removal {
    pub api: &'static str,
    pub kind: &'static str,
    /// The resource's plural, to match the request metric.
    pub resource: &'static str,
    pub removed: Minor,
    pub replacement: &'static str,
    /// What changes on the way to the replacement, when something does.
    pub note: &'static str,
}

const fn r(
    api: &'static str,
    kind: &'static str,
    resource: &'static str,
    removed: Minor,
    replacement: &'static str,
    note: &'static str,
) -> Removal {
    Removal { api, kind, resource, removed, replacement, note }
}

const V116: Minor = Minor(1, 16);
const V122: Minor = Minor(1, 22);
const V125: Minor = Minor(1, 25);
const V126: Minor = Minor(1, 26);
const V127: Minor = Minor(1, 27);
const V129: Minor = Minor(1, 29);
const V132: Minor = Minor(1, 32);

const SELECTOR: &str = "spec.selector is required and immutable";
const HPA: &str = "targetAverageUtilization becomes target.averageUtilization with target.type: Utilization";
const INGRESS: &str = "spec.backend → defaultBackend, serviceName/servicePort → service.name/port, pathType required";
const WEBHOOK: &str =
    "sideEffects and admissionReviewVersions required; failurePolicy defaults to Fail, timeout to 10s";
const FLOW_V1: &str = "assuredConcurrencyShares is renamed nominalConcurrencyShares";

/// Every removal in the deprecation guide, oldest first.
#[rustfmt::skip]
pub const TABLE: &[Removal] = &[
    // 1.16
    r("extensions/v1beta1", "NetworkPolicy", "networkpolicies", V116, "networking.k8s.io/v1", ""),
    r("extensions/v1beta1", "DaemonSet", "daemonsets", V116, "apps/v1", "spec.selector is required and immutable; updateStrategy defaults to RollingUpdate"),
    r("apps/v1beta2", "DaemonSet", "daemonsets", V116, "apps/v1", SELECTOR),
    r("extensions/v1beta1", "Deployment", "deployments", V116, "apps/v1", "spec.rollbackTo is removed; spec.selector is required and immutable"),
    r("apps/v1beta1", "Deployment", "deployments", V116, "apps/v1", "spec.rollbackTo is removed; spec.selector is required and immutable"),
    r("apps/v1beta2", "Deployment", "deployments", V116, "apps/v1", SELECTOR),
    r("apps/v1beta1", "StatefulSet", "statefulsets", V116, "apps/v1", "spec.selector is required and immutable; updateStrategy defaults to RollingUpdate"),
    r("apps/v1beta2", "StatefulSet", "statefulsets", V116, "apps/v1", SELECTOR),
    r("extensions/v1beta1", "ReplicaSet", "replicasets", V116, "apps/v1", SELECTOR),
    r("apps/v1beta1", "ReplicaSet", "replicasets", V116, "apps/v1", SELECTOR),
    r("apps/v1beta2", "ReplicaSet", "replicasets", V116, "apps/v1", SELECTOR),
    r("extensions/v1beta1", "PodSecurityPolicy", "podsecuritypolicies", V116, "Pod Security Admission", "policy/v1beta1, which replaced it, went in 1.25 too"),
    // 1.22
    r("admissionregistration.k8s.io/v1beta1", "MutatingWebhookConfiguration", "mutatingwebhookconfigurations", V122, "admissionregistration.k8s.io/v1", WEBHOOK),
    r("admissionregistration.k8s.io/v1beta1", "ValidatingWebhookConfiguration", "validatingwebhookconfigurations", V122, "admissionregistration.k8s.io/v1", WEBHOOK),
    r("apiextensions.k8s.io/v1beta1", "CustomResourceDefinition", "customresourcedefinitions", V122, "apiextensions.k8s.io/v1", "a structural schema per version is required; validation, subresources and printer columns move into spec.versions"),
    r("apiregistration.k8s.io/v1beta1", "APIService", "apiservices", V122, "apiregistration.k8s.io/v1", ""),
    r("authentication.k8s.io/v1beta1", "TokenReview", "tokenreviews", V122, "authentication.k8s.io/v1", ""),
    r("authorization.k8s.io/v1beta1", "LocalSubjectAccessReview", "localsubjectaccessreviews", V122, "authorization.k8s.io/v1", "spec.group is renamed spec.groups"),
    r("authorization.k8s.io/v1beta1", "SelfSubjectAccessReview", "selfsubjectaccessreviews", V122, "authorization.k8s.io/v1", "spec.group is renamed spec.groups"),
    r("authorization.k8s.io/v1beta1", "SubjectAccessReview", "subjectaccessreviews", V122, "authorization.k8s.io/v1", "spec.group is renamed spec.groups"),
    r("authorization.k8s.io/v1beta1", "SelfSubjectRulesReview", "selfsubjectrulesreviews", V122, "authorization.k8s.io/v1", ""),
    r("certificates.k8s.io/v1beta1", "CertificateSigningRequest", "certificatesigningrequests", V122, "certificates.k8s.io/v1", "spec.signerName and spec.usages are required"),
    r("coordination.k8s.io/v1beta1", "Lease", "leases", V122, "coordination.k8s.io/v1", ""),
    r("extensions/v1beta1", "Ingress", "ingresses", V122, "networking.k8s.io/v1", INGRESS),
    r("networking.k8s.io/v1beta1", "Ingress", "ingresses", V122, "networking.k8s.io/v1", INGRESS),
    r("networking.k8s.io/v1beta1", "IngressClass", "ingressclasses", V122, "networking.k8s.io/v1", ""),
    r("rbac.authorization.k8s.io/v1beta1", "ClusterRole", "clusterroles", V122, "rbac.authorization.k8s.io/v1", ""),
    r("rbac.authorization.k8s.io/v1beta1", "ClusterRoleBinding", "clusterrolebindings", V122, "rbac.authorization.k8s.io/v1", ""),
    r("rbac.authorization.k8s.io/v1beta1", "Role", "roles", V122, "rbac.authorization.k8s.io/v1", ""),
    r("rbac.authorization.k8s.io/v1beta1", "RoleBinding", "rolebindings", V122, "rbac.authorization.k8s.io/v1", ""),
    r("scheduling.k8s.io/v1beta1", "PriorityClass", "priorityclasses", V122, "scheduling.k8s.io/v1", ""),
    r("storage.k8s.io/v1beta1", "CSIDriver", "csidrivers", V122, "storage.k8s.io/v1", ""),
    r("storage.k8s.io/v1beta1", "CSINode", "csinodes", V122, "storage.k8s.io/v1", ""),
    r("storage.k8s.io/v1beta1", "StorageClass", "storageclasses", V122, "storage.k8s.io/v1", ""),
    r("storage.k8s.io/v1beta1", "VolumeAttachment", "volumeattachments", V122, "storage.k8s.io/v1", ""),
    // 1.25
    r("batch/v1beta1", "CronJob", "cronjobs", V125, "batch/v1", ""),
    r("discovery.k8s.io/v1beta1", "EndpointSlice", "endpointslices", V125, "discovery.k8s.io/v1", "topology labels → each endpoint's nodeName and zone"),
    r("events.k8s.io/v1beta1", "Event", "events", V125, "events.k8s.io/v1", "involvedObject → regarding; type is Normal or Warning only"),
    r("autoscaling/v2beta1", "HorizontalPodAutoscaler", "horizontalpodautoscalers", V125, "autoscaling/v2", HPA),
    r("policy/v1beta1", "PodDisruptionBudget", "poddisruptionbudgets", V125, "policy/v1", "an empty spec.selector ({}) selects every pod in the namespace"),
    r("policy/v1beta1", "PodSecurityPolicy", "podsecuritypolicies", V125, "Pod Security Admission", "no replacement API: Pod Security Admission or an admission webhook"),
    r("node.k8s.io/v1beta1", "RuntimeClass", "runtimeclasses", V125, "node.k8s.io/v1", ""),
    // 1.26
    r("flowcontrol.apiserver.k8s.io/v1beta1", "FlowSchema", "flowschemas", V126, "flowcontrol.apiserver.k8s.io/v1", FLOW_V1),
    r("flowcontrol.apiserver.k8s.io/v1beta1", "PriorityLevelConfiguration", "prioritylevelconfigurations", V126, "flowcontrol.apiserver.k8s.io/v1", FLOW_V1),
    r("autoscaling/v2beta2", "HorizontalPodAutoscaler", "horizontalpodautoscalers", V126, "autoscaling/v2", HPA),
    // 1.27
    r("storage.k8s.io/v1beta1", "CSIStorageCapacity", "csistoragecapacities", V127, "storage.k8s.io/v1", ""),
    // 1.29
    r("flowcontrol.apiserver.k8s.io/v1beta2", "FlowSchema", "flowschemas", V129, "flowcontrol.apiserver.k8s.io/v1", FLOW_V1),
    r("flowcontrol.apiserver.k8s.io/v1beta2", "PriorityLevelConfiguration", "prioritylevelconfigurations", V129, "flowcontrol.apiserver.k8s.io/v1", FLOW_V1),
    // 1.32
    r("flowcontrol.apiserver.k8s.io/v1beta3", "FlowSchema", "flowschemas", V132, "flowcontrol.apiserver.k8s.io/v1", "nominalConcurrencyShares: 0 stays 0 (v1beta3 made it 30)"),
    r("flowcontrol.apiserver.k8s.io/v1beta3", "PriorityLevelConfiguration", "prioritylevelconfigurations", V132, "flowcontrol.apiserver.k8s.io/v1", "nominalConcurrencyShares: 0 stays 0 (v1beta3 made it 30)"),
];

/// The removal of `api` (group/version) for `kind`, if the table has one.
pub fn removal(api: &str, kind: &str) -> Option<&'static Removal> {
    TABLE.iter().find(|r| r.api == api && r.kind == kind)
}

/// The removal of `api` for `kind` that `target` has made: removed at or
/// before it.
pub fn removed_by(api: &str, kind: &str, target: Minor) -> Option<&'static Removal> {
    removal(api, kind).filter(|r| r.removed <= target)
}

fn group_of(api: &str) -> &str {
    api.rsplit_once('/').map_or("", |(g, _)| g)
}

/// Where each check's rows come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Helm,
    Applied,
    Requests,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Helm => "helm",
            Source::Applied => "applied",
            Source::Requests => "requests",
        }
    }
}

/// One use of a removed (or deprecated) API.
#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub source: Source,
    /// The object's kind (for requests, the resource's, when the table knows it).
    pub kind: String,
    pub namespace: Option<String>,
    /// The object's name, or for requests the resource (`flowschemas`).
    pub name: String,
    /// Helm rows: the release, as (namespace, name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<(String, String)>,
    /// Helm rows: the deployed revision read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    pub api: String,
    /// `None`: deprecated, with no removal release set (a request only).
    pub removed_in: Option<Minor>,
    pub replacement: String,
    pub note: String,
    /// Applied rows: the resource it is served as now (`deployments.apps`),
    /// to open it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// Requests rows: the requests to that version since the API server started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<u64>,
}

impl Finding {
    fn of(source: Source, r: &Removal, namespace: Option<String>, name: String) -> Finding {
        Finding {
            source,
            kind: r.kind.into(),
            namespace,
            name,
            release: None,
            revision: None,
            api: r.api.into(),
            removed_in: Some(r.removed),
            replacement: r.replacement.into(),
            note: r.note.into(),
            resource: None,
            requests: None,
        }
    }

    /// The OBJECT cell.
    pub fn object(&self) -> String {
        match self.source {
            Source::Requests => self.name.clone(),
            _ => {
                let obj = match &self.namespace {
                    Some(ns) => format!("{}/{ns}/{}", self.kind, self.name),
                    None => format!("{}/{}", self.kind, self.name),
                };
                match &self.release {
                    Some((ns, name)) => format!("release {ns}/{name}: {obj}"),
                    None => obj,
                }
            }
        }
    }
}

/// Whether a check ran, and what it read or why it could not.
#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub ran: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub target: Minor,
    pub server_version: Option<String>,
    pub checked_through: Minor,
    pub namespace: Option<String>,
    pub findings: Vec<Finding>,
    pub checks: Vec<Check>,
}

impl Report {
    /// The view's title.
    pub fn title(&self) -> String {
        format!("Deprecated APIs → {} (table checked through {})", self.target, self.checked_through)
    }

    /// What the view says above the rows: the checks, a target past the table,
    /// and an empty result.
    pub fn summary(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.target > self.checked_through {
            out.push(format!("removals after {} are not known to this podlight", self.checked_through));
        }
        let removed = self.findings.iter().filter(|f| f.removed_in.is_some()).count();
        if removed == 0 {
            out.push(format!("nothing found that {} removes", self.target));
        }
        for c in &self.checks {
            let state = if c.ran { "checked" } else { "not checked" };
            out.push(format!("{}: {state}, {}", c.name, c.detail));
        }
        out
    }

    pub fn to_table(&self) -> TableData {
        let columns = ["SOURCE", "OBJECT", "API", "REMOVED IN", "REPLACE WITH", "NOTE"]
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
                    f.source.label().into(),
                    f.object(),
                    f.api.clone(),
                    f.removed_in.map_or("not planned".into(), |m| m.to_string()),
                    f.replacement.clone(),
                    f.note.clone(),
                ],
                ..Default::default()
            })
            .collect();
        TableData { columns, rows }
    }

    /// The finding behind a row of [`Self::to_table`].
    pub fn finding(&self, row: &Row) -> Option<&Finding> {
        let cell = |i: usize| row.cells.get(i).map(String::as_str).unwrap_or_default();
        self.findings.iter().find(|f| f.source.label() == cell(0) && f.object() == cell(1) && f.api == cell(2))
    }

    /// Plain text, for the CLI-like answers.
    pub fn render_text(&self) -> String {
        let mut out = vec![self.title()];
        out.extend(self.summary());
        out.push(String::new());
        for f in &self.findings {
            let mut line = format!("{} {} {}", f.source.label(), f.object(), f.api);
            match f.removed_in {
                Some(m) => line.push_str(&format!(" removed in {m}")),
                None => line.push_str(" deprecated, no removal planned"),
            }
            if !f.replacement.is_empty() {
                line.push_str(&format!(" → {}", f.replacement));
            }
            if !f.note.is_empty() {
                line.push_str(&format!(" ({})", f.note));
            }
            out.push(line);
        }
        out.join("\n")
    }
}

/// Sorted by removal (unknown last), then source, then object.
fn sort(findings: &mut [Finding]) {
    findings.sort_by(|a, b| {
        let key = |f: &Finding| (f.removed_in.is_none(), f.removed_in, f.source, f.object(), f.api.clone());
        key(a).cmp(&key(b))
    });
}

// ---------------------------------------------------------------- the checks

/// The documents of a release's manifest that use a removed API, and how many
/// could not be read as YAML.
pub fn helm_findings(rel: &helm::Release, target: Minor) -> (Vec<Finding>, usize) {
    let (manifest, release_ns, release) = (&rel.manifest, &rel.namespace, &rel.name);
    let (mut out, mut unread) = (Vec::new(), 0);
    for doc in crate::revdiff::manifest_docs(manifest) {
        let Some(doc) = doc.parsed else {
            unread += 1;
            continue;
        };
        let s = |v: &serde_yaml::Value| v.as_str().map(str::to_string);
        let (Some(api), Some(kind)) = (s(&doc["apiVersion"]), s(&doc["kind"])) else { continue };
        let Some(r) = removed_by(&api, &kind, target) else { continue };
        let name = s(&doc["metadata"]["name"]).unwrap_or_default();
        let mut f = Finding::of(Source::Helm, r, s(&doc["metadata"]["namespace"]), name);
        f.release = Some((release_ns.to_string(), release.to_string()));
        f.revision = Some(rel.revision);
        out.push(f);
    }
    (out, unread)
}

/// The `apiVersion` in a last-applied-configuration annotation; `None` when
/// it is not JSON or has none.
pub fn applied_api(annotation: &str) -> Option<String> {
    let v: Value = serde_json::from_str(annotation).ok()?;
    v.get("apiVersion")?.as_str().map(str::to_string)
}

const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";
const METADATA_LIST: &str = "application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1,application/json";

/// A metric sample's labels, as (name, value).
type Labels = Vec<(String, String)>;

/// One sample of a metric line: its name, labels and value.
fn metric_line(line: &str) -> Option<(&str, Labels, f64)> {
    if line.starts_with('#') {
        return None;
    }
    let (name, rest) = match line.find('{') {
        Some(i) => (&line[..i], &line[i + 1..]),
        None => {
            let (name, value) = line.split_once(' ')?;
            return Some((name, Vec::new(), value.split_whitespace().next()?.parse().ok()?));
        }
    };
    let mut labels = Vec::new();
    let mut chars = rest.char_indices().peekable();
    let end = loop {
        // key="value", ... }
        while chars.peek().is_some_and(|(_, c)| *c == ',' || *c == ' ') {
            chars.next();
        }
        let (i, c) = chars.next()?;
        if c == '}' {
            break i;
        }
        let mut key = String::from(c);
        loop {
            let (_, c) = chars.next()?;
            if c == '=' {
                break;
            }
            key.push(c);
        }
        if chars.next()?.1 != '"' {
            return None;
        }
        let mut value = String::new();
        loop {
            let (_, c) = chars.next()?;
            match c {
                '"' => break,
                '\\' => match chars.next()?.1 {
                    'n' => value.push('\n'),
                    other => value.push(other),
                },
                c => value.push(c),
            }
        }
        labels.push((key.trim().to_string(), value));
    };
    let value = rest[end + 1..].split_whitespace().next()?.parse().ok()?;
    Some((name, labels, value))
}

/// A deprecated API the API server has served since it started.
#[derive(Clone, Debug, PartialEq)]
pub struct Requested {
    pub group: String,
    pub version: String,
    pub resource: String,
    pub subresource: String,
    pub removed_release: Option<Minor>,
    /// From `apiserver_request_total`, when the metrics have it.
    pub count: Option<u64>,
}

/// The `apiserver_requested_deprecated_apis` series of a `/metrics` answer,
/// each with its request count from `apiserver_request_total`.
pub fn parse_metrics(text: &str) -> Vec<Requested> {
    let mut out: Vec<Requested> = Vec::new();
    let mut counts: HashMap<(String, String, String), f64> = HashMap::new();
    for line in text.lines() {
        let deprecated = line.starts_with("apiserver_requested_deprecated_apis{");
        if !deprecated && !line.starts_with("apiserver_request_total{") {
            continue;
        }
        let Some((_, labels, value)) = metric_line(line) else { continue };
        let get = |k: &str| labels.iter().find(|(l, _)| l == k).map(|(_, v)| v.clone()).unwrap_or_default();
        if deprecated {
            if value <= 0.0 {
                continue;
            }
            out.push(Requested {
                group: get("group"),
                version: get("version"),
                resource: get("resource"),
                subresource: get("subresource"),
                removed_release: Minor::parse(&get("removed_release")),
                count: None,
            });
        } else {
            *counts.entry((get("group"), get("version"), get("resource"))).or_default() += value;
        }
    }
    for r in &mut out {
        r.count = counts.get(&(r.group.clone(), r.version.clone(), r.resource.clone())).map(|c| *c as u64);
    }
    out
}

/// Rows for the requested deprecated APIs that `target` removes, and those
/// deprecated with no removal set (CRD versions marked deprecated, say).
pub fn request_findings(requested: &[Requested], target: Minor) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    for q in requested {
        if q.removed_release.is_some_and(|m| m > target) {
            continue;
        }
        let api = if q.group.is_empty() { q.version.clone() } else { format!("{}/{}", q.group, q.version) };
        let known = TABLE.iter().find(|r| r.api == api && r.resource == q.resource);
        let name =
            if q.subresource.is_empty() { q.resource.clone() } else { format!("{}/{}", q.resource, q.subresource) };
        // One row per resource: subresources add their count to it.
        if let Some(f) = out.iter_mut().find(|f| f.api == api && f.name.split('/').next() == Some(&q.resource)) {
            f.requests = f.requests.max(q.count);
            continue;
        }
        let counted = match q.count {
            Some(n) => format!("{n} requests since the API server started (a counter)"),
            None => "requested since the API server started".into(),
        };
        let note = match known.map(|r| r.note).filter(|n| !n.is_empty()) {
            Some(n) => format!("{counted}; {n}"),
            None => counted,
        };
        out.push(Finding {
            source: Source::Requests,
            kind: known.map(|r| r.kind.to_string()).unwrap_or_default(),
            namespace: None,
            name,
            release: None,
            revision: None,
            api,
            removed_in: q.removed_release.or(known.map(|r| r.removed)),
            replacement: known.map_or("", |r| r.replacement).into(),
            note,
            resource: None,
            requests: q.count,
        });
    }
    out
}

/// The kinds to read last-applied annotations of: each kind of the table the
/// cluster still serves, as it serves it (Ingress from networking.k8s.io/v1,
/// not extensions). Events are left out: components write them, nobody
/// applies them, and there are many.
pub fn served_kinds(resources: &[Resource]) -> Vec<Resource> {
    let mut out: Vec<Resource> = Vec::new();
    for r in TABLE {
        if r.kind == "Event" {
            continue;
        }
        let groups = [group_of(r.api), group_of(r.replacement)];
        let found = resources.iter().find(|res| res.kind == r.kind && groups.contains(&res.group.as_str()));
        if let Some(res) = found
            && !out.iter().any(|o| o.kind == res.kind && o.group == res.group)
        {
            out.push(res.clone());
        }
    }
    out
}

/// Objects of one kind whose last-applied apiVersion `target` removes.
async fn applied_of(kube: &Kube, res: &Resource, ns: Option<&str>, target: Minor) -> Result<Vec<Finding>> {
    let mut out = Vec::new();
    let mut cont: Option<String> = None;
    let base = res.base_path(ns);
    loop {
        let mut path = format!("{base}?limit=500");
        if let Some(c) = &cont {
            path.push_str(&format!("&continue={}", crate::k8s::url_escape(c)));
        }
        let req = http::Request::get(&path).header(http::header::ACCEPT, METADATA_LIST).body(Vec::new())?;
        let text = match kube.client.request_text(req).await {
            Ok(t) => t,
            Err(kube::Error::Api(s)) if s.code == 403 => bail!("forbidden"),
            Err(e) => bail!(crate::doctor::short_error(e)),
        };
        let list: Value = serde_json::from_str(&text)?;
        for item in list["items"].as_array().into_iter().flatten() {
            let m = &item["metadata"];
            let Some(api) = m["annotations"][LAST_APPLIED].as_str().and_then(applied_api) else { continue };
            let Some(r) = removed_by(&api, &res.kind, target) else { continue };
            let name = m["name"].as_str().unwrap_or_default().to_string();
            let mut f = Finding::of(Source::Applied, r, m["namespace"].as_str().map(str::to_string), name);
            f.resource = Some(res.kubectl_name());
            out.push(f);
        }
        cont = list["metadata"]["continue"].as_str().filter(|c| !c.is_empty()).map(str::to_string);
        if cont.is_none() {
            return Ok(out);
        }
    }
}

/// The deployed revision of each release in scope (Helm labels it
/// `status=deployed`): one Secret per release, not its history.
async fn deployed_releases(kube: &Kube, ns: Option<&str>) -> Result<Vec<helm::Release>> {
    use k8s_openapi::api::core::v1::Secret;
    use kube::{Api, api::ListParams};
    let api: Api<Secret> = match ns {
        Some(ns) => Api::namespaced(kube.client.clone(), ns),
        None => Api::all(kube.client.clone()),
    };
    let list = api.list_metadata(&ListParams::default().labels("owner=helm,status=deployed")).await?;
    let mut newest: BTreeMap<(String, String), i64> = BTreeMap::new();
    for m in &list.items {
        let labels = m.metadata.labels.as_ref();
        let (Some(name), Some(version), Some(ns)) = (
            labels.and_then(|l| l.get("name")).filter(|n| helm::valid_release_name(n)),
            labels.and_then(|l| l.get("version")).and_then(|v| v.parse::<i64>().ok()),
            m.metadata.namespace.as_ref(),
        ) else {
            continue;
        };
        let v = newest.entry((ns.clone(), name.clone())).or_insert(version);
        *v = (*v).max(version);
    }
    let fetched: Vec<Option<helm::Release>> = futures::stream::iter(newest)
        .map(|((ns, name), v)| async move { helm::revision(kube, &ns, &name, v).await.ok() })
        .buffered(8)
        .collect()
        .await;
    Ok(fetched.into_iter().flatten().collect())
}

/// `GET /metrics`: `Ok(None)` when it is forbidden.
async fn read_metrics(kube: &Kube) -> Result<Option<String>> {
    let req = http::Request::get("/metrics").header(http::header::ACCEPT, "text/plain").body(Vec::new())?;
    match kube.client.request_text(req).await {
        Ok(t) => Ok(Some(t)),
        Err(kube::Error::Api(s)) if s.code == 403 || s.code == 401 => Ok(None),
        Err(e) => Err(anyhow!(crate::doctor::short_error(e))),
    }
}

/// The target: the one given, or the release after the server's.
pub fn target_of(given: Option<&str>, server: Option<&str>) -> Result<Minor> {
    match given.map(str::trim).filter(|g| !g.is_empty()) {
        Some(g) => Minor::parse(g).ok_or_else(|| anyhow!("{g:?} is not a Kubernetes version (1.34)")),
        None => match server.and_then(Minor::parse) {
            Some(m) => Ok(m.next()),
            None => bail!("the server's version is not known: give the version to check against (1.34)"),
        },
    }
}

/// Run the three checks against `target` (default: the release after the
/// server's), in `ns` or every namespace. Cluster-scoped kinds are read only
/// for every namespace; requests are counted cluster-wide.
pub async fn run(kube: &Kube, target: Option<&str>, ns: Option<&str>) -> Result<Report> {
    let (server, resources) = tokio::join!(kube.server_version(), kube.discover());
    let server = server.ok();
    let target = target_of(target, server.as_deref())?;
    let mut findings = Vec::new();
    let mut checks = Vec::new();

    let kinds: Vec<Resource> = match &resources {
        Ok(r) => served_kinds(r).into_iter().filter(|k| k.namespaced || ns.is_none()).collect(),
        Err(_) => Vec::new(),
    };
    let helm = deployed_releases(kube, ns);
    let applied = futures::stream::iter(kinds.clone())
        .map(|k| {
            let (kube, ns) = (kube.clone(), ns.map(str::to_string));
            async move {
                let result = applied_of(&kube, &k, ns.as_deref(), target).await;
                (k, result)
            }
        })
        .buffered(4)
        .collect::<Vec<_>>();
    let metrics = read_metrics(kube);
    let (helm, applied, metrics) = tokio::join!(helm, applied, metrics);

    match helm {
        Ok(releases) => {
            let read = releases.len();
            let (found, unread) = tokio::task::spawn_blocking(move || {
                let (mut found, mut unread) = (Vec::new(), 0);
                for r in &releases {
                    let (f, n) = helm_findings(r, target);
                    found.extend(f);
                    unread += n;
                }
                (found, unread)
            })
            .await?;
            findings.extend(found);
            let mut detail = format!("{read} deployed releases read");
            if unread > 0 {
                detail.push_str(&format!(" ({unread} of their documents could not be read as YAML)"));
            }
            checks.push(Check { name: "helm", ran: true, detail });
        }
        Err(e) => checks.push(Check { name: "helm", ran: false, detail: format!("{e:#}") }),
    }

    match &resources {
        Err(e) => checks.push(Check { name: "applied", ran: false, detail: format!("discovery failed: {e:#}") }),
        Ok(_) => {
            let mut failed = Vec::new();
            for (k, result) in applied {
                match result {
                    Ok(f) => findings.extend(f),
                    Err(e) => failed.push(format!("{} ({e:#})", k.kubectl_name())),
                }
            }
            let read = kinds.len() - failed.len();
            let mut detail = format!("last-applied of {read} kinds read");
            if ns.is_some() {
                detail.push_str(" (cluster-scoped kinds only with all namespaces)");
            }
            if !failed.is_empty() {
                detail.push_str(&format!("; not read: {}", failed.join(", ")));
            }
            checks.push(Check { name: "applied", ran: read > 0 || kinds.is_empty(), detail });
        }
    }

    match metrics {
        Ok(Some(text)) => {
            let requested = parse_metrics(&text);
            findings.extend(request_findings(&requested, target));
            checks.push(Check {
                name: "requests",
                ran: true,
                detail: format!(
                    "{} deprecated APIs requested since the API server started (cluster-wide)",
                    requested.len()
                ),
            });
        }
        Ok(None) => checks.push(Check {
            name: "requests",
            ran: false,
            detail: "no permission to read /metrics (GET on the non-resource URL /metrics)".into(),
        }),
        Err(e) => checks.push(Check { name: "requests", ran: false, detail: format!("GET /metrics: {e:#}") }),
    }

    sort(&mut findings);
    Ok(Report {
        target,
        server_version: server,
        checked_through: CHECKED_THROUGH,
        namespace: ns.map(str::to_string),
        findings,
        checks,
    })
}

/// ctrl-k: the requests behind the view and the nearest kubectl and helm commands.
pub fn explain(c: &Cmds, ns: Option<&str>) -> Vec<Item> {
    let nsf = ns.map_or(" -A".to_string(), |n| format!(" -n {}", q(n)));
    let mut kinds: Vec<&str> = TABLE.iter().filter(|r| r.kind != "Event").map(|r| r.resource).collect();
    kinds.sort_unstable();
    kinds.dedup();
    vec![
        note("Computed by podlight against its table of removed APIs; no single kubectl command prints it."),
        note("The server's version (the default target is the release after it):"),
        c.raw("/version"),
        note("Helm releases: the deployed revision's storage Secret of each, then each manifest document's apiVersion and kind:"),
        c.kubectl(&format!("get secrets{nsf} -l owner=helm,status=deployed")),
        c.helm(&format!("get manifest RELEASE{}", ns.map_or(" -n NAMESPACE".to_string(), |n| format!(" -n {}", q(n))))),
        note("Last-applied configuration: a metadata-only list (PartialObjectMetadata) of each kind the cluster still serves, reading the apiVersion in the annotation:"),
        c.kubectl(&format!(
            "get KIND{nsf} -o jsonpath={}",
            q(r#"{range .items[*]}{.metadata.namespace}/{.metadata.name}{"\t"}{.metadata.annotations.kubectl\.kubernetes\.io/last-applied-configuration}{"\n"}{end}"#)
        )),
        note(format!("Kinds: {}", kinds.join(", "))),
        note("Clients still calling them (needs permission to read /metrics; counted since the API server started):"),
        c.kubectl("get --raw /metrics | grep -E '^apiserver_requested_deprecated_apis'"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_removals() {
        let pdb = removal("policy/v1beta1", "PodDisruptionBudget").unwrap();
        assert_eq!(pdb.removed, Minor(1, 25));
        assert_eq!(pdb.replacement, "policy/v1");
        // At, after and before the target.
        assert!(removed_by("policy/v1beta1", "PodDisruptionBudget", Minor(1, 25)).is_some());
        assert!(removed_by("policy/v1beta1", "PodDisruptionBudget", Minor(1, 34)).is_some());
        assert!(removed_by("policy/v1beta1", "PodDisruptionBudget", Minor(1, 24)).is_none());
        // Never removed, or another kind of the same group/version.
        assert!(removed_by("policy/v1", "PodDisruptionBudget", Minor(1, 40)).is_none());
        assert!(removed_by("apps/v1", "Deployment", Minor(1, 40)).is_none());
        assert!(removed_by("policy/v1beta1", "Deployment", Minor(1, 40)).is_none());
        let hpa = removed_by("autoscaling/v2beta2", "HorizontalPodAutoscaler", Minor(1, 26)).unwrap();
        assert_eq!(hpa.replacement, "autoscaling/v2");
        assert!(hpa.note.contains("averageUtilization"));
    }

    #[test]
    fn the_table_is_whole() {
        for r in TABLE {
            assert!(r.api.contains('/'), "{}", r.api);
            assert!(r.removed <= CHECKED_THROUGH, "{} {}", r.api, r.kind);
            assert!(!r.resource.is_empty() && r.resource.ends_with('s'), "{}", r.resource);
            assert_eq!(TABLE.iter().filter(|o| o.api == r.api && o.kind == r.kind).count(), 1, "{} {}", r.api, r.kind);
        }
        assert!(TABLE.windows(2).all(|w| w[0].removed <= w[1].removed));
    }

    #[test]
    fn target_from_the_server() {
        assert_eq!(Minor::parse("v1.33.4+k3s1"), Some(Minor(1, 33)));
        assert_eq!(Minor::parse("v1.30.2-eks-1552ad0"), Some(Minor(1, 30)));
        assert_eq!(Minor::parse("1.29+"), Some(Minor(1, 29)));
        assert_eq!(Minor::parse("1.34"), Some(Minor(1, 34)));
        assert_eq!(Minor::parse("1"), None);
        assert_eq!(Minor::parse("next"), None);
        assert_eq!(target_of(None, Some("v1.33.4+k3s1")).unwrap(), Minor(1, 34));
        assert_eq!(target_of(Some("1.30"), Some("v1.33.4")).unwrap(), Minor(1, 30));
        assert!(target_of(None, None).is_err());
        assert!(target_of(Some("soon"), Some("v1.33.4")).is_err());
        assert!(Minor(1, 9) < Minor(1, 10));
    }

    #[test]
    fn matches_helm_documents() {
        let manifest = "---\n# Source: app/templates/pdb.yaml\napiVersion: policy/v1beta1\nkind: PodDisruptionBudget\nmetadata:\n  name: web\n  namespace: shop\nspec:\n  minAvailable: 1\n---\n# Source: app/templates/deploy.yaml\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n---\napiVersion: autoscaling/v2beta2\nkind: HorizontalPodAutoscaler\nmetadata:\n  name: web\n---\n# empty\n";
        let rel = helm::Release {
            name: "app".into(),
            namespace: "shop".into(),
            revision: 3,
            manifest: manifest.into(),
            ..Default::default()
        };
        let (found, unread) = helm_findings(&rel, Minor(1, 25));
        assert_eq!(unread, 0);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, "PodDisruptionBudget");
        assert_eq!(found[0].object(), "release shop/app: PodDisruptionBudget/shop/web");
        assert_eq!(found[0].release, Some(("shop".into(), "app".into())));
        assert_eq!(found[0].revision, Some(3));
        let (found, _) = helm_findings(&rel, Minor(1, 26));
        assert_eq!(found.iter().map(|f| f.api.as_str()).collect::<Vec<_>>(), ["policy/v1beta1", "autoscaling/v2beta2"]);
    }

    #[test]
    fn reads_last_applied() {
        let a = r#"{"apiVersion":"policy/v1beta1","kind":"PodDisruptionBudget","metadata":{"name":"web"}}"#;
        assert_eq!(applied_api(a).as_deref(), Some("policy/v1beta1"));
        assert_eq!(applied_api("{not json"), None);
        assert_eq!(applied_api(r#"{"kind":"Pod"}"#), None);
        assert_eq!(applied_api(r#"["apiVersion"]"#), None);
    }

    #[test]
    fn parses_the_metric() {
        let text = r#"# HELP apiserver_requested_deprecated_apis [STABLE] Gauge of deprecated APIs that have been requested
# TYPE apiserver_requested_deprecated_apis gauge
apiserver_requested_deprecated_apis{group="flowcontrol.apiserver.k8s.io",removed_release="1.32",resource="flowschemas",subresource="",version="v1beta3"} 1
apiserver_requested_deprecated_apis{group="",removed_release="",resource="endpoints",subresource="",version="v1"} 1
apiserver_requested_deprecated_apis{group="example.com",removed_release="1.40",resource="widgets",subresource="status",version="v1alpha1"} 1
apiserver_request_total{code="200",component="apiserver",dry_run="",group="flowcontrol.apiserver.k8s.io",resource="flowschemas",scope="cluster",subresource="",verb="LIST",version="v1beta3"} 3
apiserver_request_total{code="200",component="apiserver",dry_run="",group="flowcontrol.apiserver.k8s.io",resource="flowschemas",scope="cluster",subresource="",verb="GET",version="v1beta3"} 4
apiserver_request_total{code="200",component="apiserver",dry_run="",group="flowcontrol.apiserver.k8s.io",resource="flowschemas",scope="cluster",subresource="",verb="GET",version="v1"} 40
"#;
        let r = parse_metrics(text);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].group, "flowcontrol.apiserver.k8s.io");
        assert_eq!(r[0].version, "v1beta3");
        assert_eq!(r[0].resource, "flowschemas");
        assert_eq!(r[0].removed_release, Some(Minor(1, 32)));
        assert_eq!(r[0].count, Some(7));
        assert_eq!(r[1].removed_release, None);
        assert_eq!(r[2].subresource, "status");

        let f = request_findings(&r, Minor(1, 34));
        // The one removed by 1.34, and the one with no removal set; not 1.40's.
        assert_eq!(f.len(), 2, "{f:?}");
        assert_eq!(f[0].api, "flowcontrol.apiserver.k8s.io/v1beta3");
        assert_eq!(f[0].kind, "FlowSchema");
        assert_eq!(f[0].replacement, "flowcontrol.apiserver.k8s.io/v1");
        assert!(f[0].note.starts_with("7 requests since the API server started"), "{}", f[0].note);
        assert_eq!(f[1].api, "v1");
        assert_eq!(f[1].removed_in, None);
    }

    #[test]
    fn reads_labels_with_escapes() {
        let (name, labels, value) = metric_line(r#"m{a="x\"y",b="c,d}"} 2.5"#).unwrap();
        assert_eq!(name, "m");
        assert_eq!(labels, [("a".to_string(), "x\"y".to_string()), ("b".to_string(), "c,d}".to_string())]);
        assert_eq!(value, 2.5);
        assert!(metric_line("# HELP m").is_none());
        assert!(metric_line(r#"m{a="x} 1"#).is_none());
    }

    #[test]
    fn served_kinds_follow_the_replacement() {
        let res = |plural: &str, kind: &str, group: &str| Resource::new(plural, kind, group, "v1", true, &[]);
        let resources = vec![
            res("ingresses", "Ingress", "networking.k8s.io"),
            res("deployments", "Deployment", "apps"),
            res("events", "Event", "events.k8s.io"),
            res("widgets", "Ingress", "example.com"),
        ];
        let kinds = served_kinds(&resources);
        let names: Vec<String> = kinds.iter().map(|k| k.kubectl_name()).collect();
        assert_eq!(names, ["deployments.apps", "ingresses.networking.k8s.io"]);
    }

    #[test]
    fn sorts_and_summarizes() {
        let r = removal("policy/v1beta1", "PodDisruptionBudget").unwrap();
        let mut findings = vec![
            Finding { removed_in: None, ..Finding::of(Source::Requests, r, None, "endpoints".into()) },
            Finding::of(Source::Applied, r, Some("b".into()), "x".into()),
            Finding::of(Source::Helm, removal("extensions/v1beta1", "Ingress").unwrap(), None, "y".into()),
        ];
        sort(&mut findings);
        let order: Vec<Source> = findings.iter().map(|f| f.source).collect();
        assert_eq!(order, [Source::Helm, Source::Applied, Source::Requests]);
        let report = Report {
            target: Minor(1, 40),
            server_version: None,
            checked_through: CHECKED_THROUGH,
            namespace: None,
            findings: Vec::new(),
            checks: vec![Check { name: "requests", ran: false, detail: "no permission".into() }],
        };
        let s = report.summary();
        assert!(s[0].starts_with("removals after 1.37 are not known"), "{s:?}");
        assert_eq!(s[1], "nothing found that 1.40 removes");
        assert_eq!(s[2], "requests: not checked, no permission");
        let table = Report { findings, ..report }.to_table();
        assert_eq!(table.rows[0].cells[0], "helm");
        assert_eq!(table.rows[2].cells[3], "not planned");
    }
}
