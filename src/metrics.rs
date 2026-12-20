//! metrics-server support: polling, quantity parsing, and per-object history
//! used for table columns, the header gauge, and the chart view.

use std::collections::{HashMap, VecDeque};

use anyhow::{Result, anyhow};
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

use crate::k8s::{Column, Kube, TableData};

/// How often metrics-server is polled.
pub const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// How much history to keep per object.
const HISTORY: SignedDuration = SignedDuration::from_mins(15);

/// CPU in millicores and memory in bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub cpu: f64,
    pub mem: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub nodes: HashMap<String, Usage>,
    pub node_alloc: HashMap<String, Usage>,
    /// Keyed by (namespace, name); summed over containers.
    pub pods: HashMap<(String, String), Usage>,
    /// Keyed by (namespace, pod, container), for right-sizing.
    pub containers: HashMap<(String, String, String), Usage>,
}

impl Snapshot {
    pub fn cluster_usage(&self) -> Usage {
        sum(self.nodes.values().copied())
    }

    pub fn cluster_alloc(&self) -> Usage {
        sum(self.node_alloc.values().copied())
    }
}

fn sum(it: impl Iterator<Item = Usage>) -> Usage {
    it.fold(Usage::default(), |a, u| Usage { cpu: a.cpu + u.cpu, mem: a.mem + u.mem })
}

/// Which pods to fetch metrics for. Only what is on screen is fetched, so
/// large clusters aren't asked for every pod's metrics every few seconds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PodScope {
    /// Node metrics only.
    #[default]
    None,
    Namespace(String),
    All,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum MetricKey {
    Cluster,
    Node(String),
    Pod(String, String),
}

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub at: Timestamp,
    pub usage: Usage,
}

/// A pod's requests and limits: what it sets for the whole pod, else summed
/// over its containers. A limit is `None` when any container leaves it unset
/// (the pod is then unbounded).
#[derive(Clone, Copy, Debug, Default)]
pub struct Bounds {
    pub cpu_req: Option<f64>,
    pub cpu_lim: Option<f64>,
    pub mem_req: Option<f64>,
    pub mem_lim: Option<f64>,
}

#[derive(Default)]
pub struct Metrics {
    /// `None` until the first poll finishes.
    pub available: Option<bool>,
    pub error: Option<String>,
    pub latest: Snapshot,
    pub history: HashMap<MetricKey, VecDeque<Sample>>,
}

impl Metrics {
    pub fn ingest(&mut self, result: Result<Snapshot, String>) {
        let snap = match result {
            Ok(s) => s,
            Err(e) => {
                self.available = Some(false);
                self.error = Some(e);
                return;
            }
        };
        let now = Timestamp::now();
        self.available = Some(true);
        self.error = None;

        let mut push = |key: MetricKey, usage: Usage| {
            self.history.entry(key).or_default().push_back(Sample { at: now, usage });
        };
        push(MetricKey::Cluster, snap.cluster_usage());
        for (n, u) in &snap.nodes {
            push(MetricKey::Node(n.clone()), *u);
        }
        for ((ns, n), u) in &snap.pods {
            push(MetricKey::Pod(ns.clone(), n.clone()), *u);
        }
        // Trim old samples and forget objects that have disappeared.
        let cutoff = now - HISTORY;
        self.history.retain(|_, h| {
            while h.front().is_some_and(|s| s.at < cutoff) {
                h.pop_front();
            }
            !h.is_empty()
        });
        self.latest = snap;
    }

    /// Every pod's usage averaged over the history kept (up to 15 minutes).
    pub fn pod_averages(&self) -> Averaged {
        self.pod_averages_where(|_| true, None)
    }

    /// [`Self::pod_averages`] for the pods of the namespaces `keep` takes,
    /// sampled at or after `since` (pods no longer polled are left out).
    pub fn pod_averages_where(&self, keep: impl Fn(&str) -> bool, since: Option<Timestamp>) -> Averaged {
        let mut avg = Averaged::default();
        let (mut first, mut last): (Option<Timestamp>, Option<Timestamp>) = (None, None);
        for (key, h) in &self.history {
            let MetricKey::Pod(ns, name) = key else { continue };
            if !keep(ns) || since.is_some_and(|s| h.back().is_none_or(|b| b.at < s)) {
                continue;
            }
            let n = h.len() as f64;
            let sum =
                h.iter().fold(Usage::default(), |a, s| Usage { cpu: a.cpu + s.usage.cpu, mem: a.mem + s.usage.mem });
            avg.pods.insert((ns.clone(), name.clone()), Usage { cpu: sum.cpu / n, mem: sum.mem / n });
            avg.samples = avg.samples.max(h.len());
            first = first.into_iter().chain(h.front().map(|s| s.at)).min();
            last = last.into_iter().chain(h.back().map(|s| s.at)).max();
        }
        avg.span = first.zip(last).map(|(a, b)| b.duration_since(a)).unwrap_or_default();
        avg
    }

    pub fn samples(&self, key: &MetricKey) -> Option<&VecDeque<Sample>> {
        self.history.get(key)
    }

    pub fn ready(&self) -> bool {
        self.available == Some(true)
    }
}

/// Pod usage averaged over several metrics-server samples.
#[derive(Clone, Debug, Default)]
pub struct Averaged {
    pub pods: HashMap<(String, String), Usage>,
    /// Samples behind the best-covered pod.
    pub samples: usize,
    /// Time from the first sample to the last.
    pub span: SignedDuration,
}

impl Averaged {
    /// Poll metrics-server every POLL_INTERVAL for `window` and average each
    /// pod. The whole of it is bounded by `window` (two polls' time at least;
    /// a slow poll cannot stretch it). A failed poll is skipped; it fails when
    /// fewer than two polls worked, with the last error.
    pub async fn sample(kube: &Kube, scope: &PodScope, window: std::time::Duration) -> Result<Self> {
        let mut m = Metrics::default();
        let mut worked = 0usize;
        let mut last_error = None;
        let limit = window.max(POLL_INTERVAL * 2);
        let polls = async {
            let start = std::time::Instant::now();
            loop {
                m.ingest(fetch(kube, scope).await.map_err(|e| e.to_string()));
                match m.error.take() {
                    Some(e) => last_error = Some(e),
                    None => worked += 1,
                }
                if start.elapsed() + POLL_INTERVAL > limit {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        };
        // A poll's time of slack, so the last poll started is not cut off.
        let _ = tokio::time::timeout(limit + POLL_INTERVAL, polls).await;
        match (worked, last_error) {
            (2.., _) => Ok(m.pod_averages()),
            (_, Some(e)) => anyhow::bail!("{e}"),
            (_, None) => anyhow::bail!("metrics-server answered fewer than two polls in {}s", limit.as_secs()),
        }
    }

    /// How the usage was measured, for reports.
    pub fn describe(&self) -> String {
        if self.samples < 2 {
            return "one metrics-server sample".into();
        }
        let secs = self.span.as_secs();
        let span = if secs >= 120 { format!("{}m", secs / 60) } else { format!("{secs}s") };
        format!("average of {} metrics-server samples over {span}", self.samples)
    }
}

/// Parse a Kubernetes quantity (`250m`, `1.5`, `128Mi`, `2G`, `1e3`) into base units.
pub fn parse_quantity(q: &str) -> Option<f64> {
    let q = q.trim();
    let split = q.find(|c: char| c.is_ascii_alphabetic() && c != 'e' && c != 'E').unwrap_or(q.len());
    let (num, suffix) = q.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mult = match suffix {
        "" => 1.0,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => 1024.0,
        "Mi" => 1024f64.powi(2),
        "Gi" => 1024f64.powi(3),
        "Ti" => 1024f64.powi(4),
        "Pi" => 1024f64.powi(5),
        "Ei" => 1024f64.powi(6),
        _ => return None,
    };
    Some(n * mult)
}

fn usage_of(v: &Value) -> Usage {
    let q = |k: &str| v[k].as_str().and_then(parse_quantity).unwrap_or(0.0);
    Usage { cpu: q("cpu") * 1000.0, mem: q("memory") }
}

async fn get(kube: &Kube, path: &str) -> Result<Value> {
    let req = http::Request::get(path).header(http::header::ACCEPT, "application/json").body(Vec::new())?;
    Ok(serde_json::from_str(&kube.client.request_text(req).await?)?)
}

fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v["items"].as_array().into_iter().flatten()
}

fn meta(v: &Value, key: &str) -> String {
    v["metadata"][key].as_str().unwrap_or_default().to_string()
}

/// The metrics API version a cluster serves, once found, shared by the clones
/// of one [`Kube`].
pub type VersionCache = std::sync::Arc<std::sync::Mutex<Option<&'static str>>>;

const V1: &str = "/apis/metrics.k8s.io/v1";
const V1BETA1: &str = "/apis/metrics.k8s.io/v1beta1";

/// The newest metrics API podlight reads that an API group document
/// (`GET /apis/metrics.k8s.io`) lists; both versions have the same fields.
fn newest(group: &Value) -> Option<&'static str> {
    let has = |v: &str| group["versions"].as_array().into_iter().flatten().any(|x| x["version"] == v);
    if has("v1") {
        Some(V1)
    } else if has("v1beta1") {
        Some(V1BETA1)
    } else {
        None
    }
}

/// The metrics API's path as last found (`v1beta1` until then), for `ctrl-k`.
pub fn api_path(kube: &Kube) -> &'static str {
    kube.metrics_api.lock().unwrap().unwrap_or(V1BETA1)
}

/// The metrics API's path in this cluster, asked once. Not kept when it could
/// not be found: metrics-server may be installed later.
pub async fn api(kube: &Kube) -> &'static str {
    let known = *kube.metrics_api.lock().unwrap();
    if let Some(p) = known {
        return p;
    }
    let found = get(kube, "/apis/metrics.k8s.io").await.ok().as_ref().and_then(newest);
    let mut known = kube.metrics_api.lock().unwrap();
    // Another request may have found it meanwhile: a failure here does not undo that.
    *known = found.or(*known);
    known.unwrap_or(V1BETA1)
}

pub async fn fetch(kube: &Kube, scope: &PodScope) -> Result<Snapshot> {
    let api = api(kube).await;
    let pods = async {
        let paths: Vec<String> = match scope {
            PodScope::None => return Ok(Value::Null),
            // Several namespaces (`a,b`): one request each, so a user who may
            // read only these gets them, and the items merged.
            PodScope::Namespace(ns) => {
                crate::k8s::namespaces(Some(ns)).iter().map(|n| format!("{api}/namespaces/{n}/pods")).collect()
            }
            PodScope::All => vec![format!("{api}/pods")],
        };
        let mut lists = futures::future::join_all(paths.iter().map(|p| get(kube, p))).await;
        if lists.len() <= 1 || lists.iter().all(|l| l.is_err()) {
            return lists.pop().unwrap_or(Ok(Value::Null));
        }
        let items: Vec<Value> = lists.iter().flatten().flat_map(|v| items(v).cloned()).collect();
        Ok(serde_json::json!({ "items": items }))
    };
    let nodes = format!("{api}/nodes");
    let (nodes, pods, alloc) = tokio::join!(get(kube, &nodes), pods, node_alloc(kube));
    let nodes = nodes.map_err(|e| {
        let e = e.to_string();
        if e.contains("404") {
            // Gone, or another version since an upgrade: look again next time.
            *kube.metrics_api.lock().unwrap() = None;
            anyhow!("metrics-server is not installed (metrics.k8s.io API not found)")
        } else {
            anyhow!("metrics-server unavailable: {e}")
        }
    })?;
    let mut snap = Snapshot::default();
    for n in items(&nodes) {
        snap.nodes.insert(meta(n, "name"), usage_of(&n["usage"]));
    }
    // Pod metrics may be forbidden even when node metrics are not.
    if let Ok(pods) = pods {
        for p in items(&pods) {
            let (ns, name) = (meta(p, "namespace"), meta(p, "name"));
            for c in items_of(&p["containers"]) {
                let key = (ns.clone(), name.clone(), c["name"].as_str().unwrap_or_default().to_string());
                snap.containers.insert(key, usage_of(&c["usage"]));
            }
            let usage = sum(items_of(&p["containers"]).map(|c| usage_of(&c["usage"])));
            snap.pods.insert((ns, name), usage);
        }
    }
    if let Ok(alloc) = alloc {
        snap.node_alloc = alloc;
    }
    Ok(snap)
}

/// Node allocatable by name, shared by the clones of one [`Kube`].
pub type AllocCache = std::sync::Arc<std::sync::Mutex<Option<(std::time::Instant, HashMap<String, Usage>)>>>;

/// How long node allocatable is reused before Nodes are listed again. A full
/// Node carries its image list and conditions, far more than the polled
/// usage, so listing them every poll costs the most of the whole fetch.
const ALLOC_TTL: std::time::Duration = std::time::Duration::from_secs(60);

async fn node_alloc(kube: &Kube) -> Result<HashMap<String, Usage>> {
    let cached = {
        let c = kube.node_alloc.lock().unwrap();
        c.as_ref().filter(|(at, _)| at.elapsed() < ALLOC_TTL).map(|(_, m)| m.clone())
    };
    if let Some(m) = cached {
        return Ok(m);
    }
    let list = get(kube, "/api/v1/nodes").await?;
    let m: HashMap<String, Usage> =
        items(&list).map(|n| (meta(n, "name"), usage_of(&n["status"]["allocatable"]))).collect();
    *kube.node_alloc.lock().unwrap() = Some((std::time::Instant::now(), m.clone()));
    Ok(m)
}

fn items_of(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

/// Insert live CPU/MEM columns (before AGE) into a pod or node table, from a
/// snapshot; `n/a` where it has no figure. Rows also get `cpu`/`mem` for sorting.
pub fn add_columns(snap: &Snapshot, kind: &str, data: &mut TableData) {
    if !matches!(kind, "Pod" | "Node") {
        return;
    }
    // Before AGE wherever it is (wide columns may follow it), else at the end.
    let at = data.columns.iter().position(|c| c.name == "AGE").unwrap_or(data.columns.len());
    let names: &[&str] = if kind == "Pod" { &["CPU", "MEM"] } else { &["CPU", "%CPU", "MEM", "%MEM"] };
    for (i, n) in names.iter().enumerate() {
        data.columns.insert(at + i, Column { name: n.to_string(), priority: 0 });
    }
    let pct_s = |p: Option<f64>| p.map(|p| format!("{p:.0}%")).unwrap_or_else(|| "n/a".into());
    for row in &mut data.rows {
        let (usage, alloc) = if kind == "Pod" {
            (snap.pods.get(&(row.namespace.clone().unwrap_or_default(), row.name.clone())).copied(), None)
        } else {
            (snap.nodes.get(&row.name).copied(), snap.node_alloc.get(&row.name).copied())
        };
        row.cpu = usage.map(|u| u.cpu);
        row.mem = usage.map(|u| u.mem);
        let cells: Vec<String> = match usage {
            None => names.iter().map(|_| "n/a".to_string()).collect(),
            Some(u) if kind == "Pod" => vec![fmt_cpu(u.cpu), fmt_mem(u.mem)],
            Some(u) => vec![
                fmt_cpu(u.cpu),
                pct_s(alloc.and_then(|a| pct(u.cpu, a.cpu))),
                fmt_mem(u.mem),
                pct_s(alloc.and_then(|a| pct(u.mem, a.mem))),
            ],
        };
        for (i, c) in cells.into_iter().enumerate() {
            let pos = (at + i).min(row.cells.len());
            row.cells.insert(pos, c);
        }
    }
}

/// Requests/limits of a pod, for the reference lines in its chart.
pub async fn pod_bounds(kube: &Kube, ns: &str, name: &str) -> Result<Bounds> {
    Ok(bounds_of(&get(kube, &format!("/api/v1/namespaces/{ns}/pods/{name}")).await?))
}

fn bounds_of(pod: &Value) -> Bounds {
    let containers: Vec<&Value> = items_of(&pod["spec"]["containers"]).collect();
    let total = |section: &str, key: &str, scale: f64| -> Option<f64> {
        let of = |v: &Value| v["resources"][section][key].as_str().and_then(parse_quantity).map(|v| v * scale);
        of(&pod["spec"]).or_else(|| containers.iter().map(|c| of(c)).sum::<Option<f64>>())
    };
    Bounds {
        cpu_req: total("requests", "cpu", 1000.0),
        cpu_lim: total("limits", "cpu", 1000.0),
        mem_req: total("requests", "memory", 1.0),
        mem_lim: total("limits", "memory", 1.0),
    }
}

pub fn fmt_cpu(m: f64) -> String {
    if m >= 10_000.0 { format!("{:.1}", m / 1000.0) } else { format!("{}m", m.round() as i64) }
}

pub fn fmt_mem(b: f64) -> String {
    let mi = b / 1024f64.powi(2);
    if b > 0.0 && mi < 1.0 {
        return format!("{}Ki", (b / 1024.0).round() as i64);
    }
    if mi >= 10_240.0 { format!("{:.1}Gi", mi / 1024.0) } else { format!("{}Mi", mi.round() as i64) }
}

pub fn pct(used: f64, total: f64) -> Option<f64> {
    (total > 0.0).then(|| used / total * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_metrics_version_served() {
        let group = |v: &[&str]| {
            let versions: Vec<_> = v.iter().map(|v| serde_json::json!({ "version": v })).collect();
            serde_json::json!({ "kind": "APIGroup", "versions": versions })
        };
        assert_eq!(newest(&group(&["v1beta1", "v1"])), Some(V1));
        assert_eq!(newest(&group(&["v1"])), Some(V1));
        assert_eq!(newest(&group(&["v1beta1"])), Some(V1BETA1));
        assert_eq!(newest(&group(&["v1alpha1"])), None);
        assert_eq!(newest(&group(&[])), None);
    }

    #[test]
    fn bounds_of_the_whole_pod_come_first() {
        let mut pod = serde_json::json!({ "spec": { "containers": [
            { "resources": { "requests": { "cpu": "100m", "memory": "64Mi" }, "limits": { "memory": "128Mi" } } },
            { "resources": { "requests": { "cpu": "200m" } } },
        ] } });
        let b = bounds_of(&pod);
        assert_eq!((b.cpu_req, b.mem_req, b.cpu_lim, b.mem_lim), (Some(300.0), None, None, None));
        pod["spec"]["resources"] =
            serde_json::json!({ "requests": { "memory": "1Gi" }, "limits": { "cpu": "2", "memory": "2Gi" } });
        let b = bounds_of(&pod);
        let gi = 1024f64.powi(3);
        assert_eq!(
            (b.cpu_req, b.mem_req, b.cpu_lim, b.mem_lim),
            (Some(300.0), Some(gi), Some(2000.0), Some(2.0 * gi)),
            "each resource on its own"
        );
    }

    #[test]
    fn metric_columns_go_before_age() {
        use crate::k8s::Row;
        let col = |n: &str, p| Column { name: n.into(), priority: p };
        let mut t = TableData {
            columns: vec![col("NAME", 0), col("STATUS", 0), col("AGE", 0), col("IP", 1)],
            rows: vec![Row {
                name: "p".into(),
                namespace: Some("a".into()),
                cells: ["p", "Running", "1m", "10.0.0.1"].map(String::from).to_vec(),
                ..Default::default()
            }],
        };
        let mut snap = Snapshot::default();
        snap.pods.insert(("a".into(), "p".into()), Usage { cpu: 250.0, mem: 64.0 * 1024.0 * 1024.0 });
        add_columns(&snap, "Pod", &mut t);
        let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["NAME", "STATUS", "CPU", "MEM", "AGE", "IP"]);
        assert_eq!(t.rows[0].cells, ["p", "Running", "250m", "64Mi", "1m", "10.0.0.1"]);
    }

    #[test]
    fn averages_pod_history() {
        let mut m = Metrics::default();
        let snap = |cpu: f64| Snapshot {
            pods: [(("ns".to_string(), "p".to_string()), Usage { cpu, mem: cpu * 10.0 })].into(),
            ..Default::default()
        };
        assert_eq!(m.pod_averages().describe(), "one metrics-server sample");
        for cpu in [100.0, 200.0, 600.0] {
            m.ingest(Ok(snap(cpu)));
        }
        let a = m.pod_averages();
        let u = a.pods[&("ns".to_string(), "p".to_string())];
        assert_eq!((u.cpu, u.mem, a.samples), (300.0, 3000.0, 3));
        assert!(a.describe().starts_with("average of 3 metrics-server samples over"));

        // Only the namespaces asked for, and only pods sampled lately.
        let other = Snapshot {
            pods: [(("other".to_string(), "q".to_string()), Usage { cpu: 1.0, mem: 1.0 })].into(),
            ..Default::default()
        };
        m.ingest(Ok(other));
        let only = m.pod_averages_where(|ns| ns == "other", None);
        assert_eq!((only.pods.len(), only.samples), (1, 1), "ns's history alone: one sample");
        let later = Timestamp::now() + jiff::SignedDuration::from_secs(60);
        assert!(m.pod_averages_where(|_| true, Some(later)).pods.is_empty(), "nothing sampled since");
    }

    #[test]
    fn quantities() {
        assert_eq!(parse_quantity("250m"), Some(0.25));
        assert_eq!(parse_quantity("2"), Some(2.0));
        assert!((parse_quantity("123456789n").unwrap() - 0.123456789).abs() < 1e-12);
        assert_eq!(parse_quantity("128Mi"), Some(128.0 * 1024.0 * 1024.0));
        assert_eq!(parse_quantity("1G"), Some(1e9));
        assert_eq!(parse_quantity("1e3"), Some(1000.0));
        assert_eq!(parse_quantity("16374812Ki"), Some(16374812.0 * 1024.0));
        assert_eq!(parse_quantity("bogus"), None);
    }

    #[test]
    fn formatting() {
        assert_eq!(fmt_cpu(12.4), "12m");
        assert_eq!(fmt_cpu(12_500.0), "12.5");
        assert_eq!(fmt_mem(64.0 * 1024.0 * 1024.0), "64Mi");
        assert_eq!(fmt_mem(20.0 * 1024f64.powi(3)), "20.0Gi");
        assert_eq!(fmt_mem(300.0 * 1024.0), "300Ki");
        assert_eq!(fmt_mem(0.0), "0Mi");
    }
}
