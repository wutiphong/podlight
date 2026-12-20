//! `cost`: estimate what workloads cost per month, and how much of it is
//! requested but unused.
//!
//! The model follows OpenCost's allocation rule: a pod is charged for the
//! larger of what it requests and what it uses, for CPU and memory
//! separately, at flat per-vCPU-hour and per-GiB-hour prices. Prices are
//! estimates; set them to match your provider.

use std::collections::{BTreeMap, HashMap};

use jiff::Timestamp;
use k8s_openapi::api::{
    apps::v1::ReplicaSet,
    batch::v1::Job,
    core::v1::{Node, Pod},
};
use kube::{Api, api::ListParams};
use serde::Serialize;

use crate::{
    doctor::{list_ns, short_error},
    k8s::{Column, Kube, Row, TableData},
    metrics::{self, PodScope, fmt_cpu, fmt_mem, parse_quantity},
};

pub const HOURS_PER_MONTH: f64 = 730.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Clone, Debug, Serialize)]
pub struct Prices {
    /// Per vCPU per hour.
    pub cpu_hour: f64,
    /// Per GiB of memory per hour.
    pub mem_gib_hour: f64,
    pub currency: String,
}

impl Default for Prices {
    /// OpenCost's default on-demand rates.
    fn default() -> Self {
        Self { cpu_hour: 0.031611, mem_gib_hour: 0.004237, currency: "$".into() }
    }
}

impl Prices {
    /// Defaults, overridden by PODLIGHT_CPU_PRICE, PODLIGHT_MEM_PRICE and PODLIGHT_CURRENCY.
    pub fn from_env() -> Self {
        let mut p = Self::default();
        let num = |k: &str| {
            std::env::var(k).ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0)
        };
        if let Some(v) = num("PODLIGHT_CPU_PRICE") {
            p.cpu_hour = v;
        }
        if let Some(v) = num("PODLIGHT_MEM_PRICE") {
            p.mem_gib_hour = v;
        }
        if let Ok(c) = std::env::var("PODLIGHT_CURRENCY") {
            p.currency = c;
        }
        p
    }

    /// Monthly cost of `cpu_m` millicores and `mem` bytes.
    pub fn monthly(&self, cpu_m: f64, mem: f64) -> f64 {
        (cpu_m / 1000.0 * self.cpu_hour + mem / GIB * self.mem_gib_hour) * HOURS_PER_MONTH
    }

    /// A unit rate, with as many decimals as it needs (e.g. $0.031611).
    pub fn fmt_rate(&self, v: f64) -> String {
        let s = format!("{v:.6}");
        format!("{}{}", self.currency, s.trim_end_matches('0').trim_end_matches('.'))
    }

    pub fn fmt(&self, v: f64) -> String {
        if v >= 100.0 { format!("{}{:.0}", self.currency, v) } else { format!("{}{:.2}", self.currency, v) }
    }
}

/// Resources and cost of one workload (or namespace, when grouped).
#[derive(Clone, Debug, Default, Serialize)]
pub struct Line {
    pub namespace: String,
    /// Owning controller kind, e.g. Deployment; "Pod" for bare pods.
    pub kind: String,
    pub name: String,
    pub pods: usize,
    pub cpu_request: f64,
    pub mem_request: f64,
    /// `None` when metrics-server is unavailable.
    pub cpu_usage: Option<f64>,
    pub mem_usage: Option<f64>,
    /// Estimated monthly cost: max(request, usage) per resource.
    pub monthly: f64,
    /// Monthly cost of requested-but-unused resources.
    pub idle_monthly: Option<f64>,
}

impl Line {
    fn add(&mut self, o: &Line) {
        self.pods += o.pods;
        self.cpu_request += o.cpu_request;
        self.mem_request += o.mem_request;
        self.cpu_usage = add_opt(self.cpu_usage, o.cpu_usage);
        self.mem_usage = add_opt(self.mem_usage, o.mem_usage);
        self.monthly += o.monthly;
        self.idle_monthly = add_opt(self.idle_monthly, o.idle_monthly);
    }

    /// Share of the charged cost that is actually used.
    pub fn efficiency(&self) -> Option<f64> {
        self.idle_monthly.map(|idle| if self.monthly > 0.0 { (1.0 - idle / self.monthly) * 100.0 } else { 100.0 })
    }
}

fn add_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    Some(a? + b?)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ClusterCost {
    pub nodes: usize,
    /// Monthly cost of all node allocatable capacity.
    pub capacity_monthly: f64,
    /// Requested by the pods in scope.
    pub requested_monthly: f64,
    pub used_monthly: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CostReport {
    pub context: String,
    pub namespace: Option<String>,
    pub generated: Timestamp,
    pub prices: Prices,
    pub has_usage: bool,
    /// How usage was measured: one sample, or an average over time.
    pub usage_basis: String,
    /// Why averaging usage over time failed, when it was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampling_error: Option<String>,
    pub cluster: ClusterCost,
    /// Per workload, most expensive first.
    pub workloads: Vec<Line>,
    pub total: Line,
    pub skipped: Vec<(String, String)>,
}

impl CostReport {
    pub fn by_namespace(&self) -> Vec<Line> {
        let mut m: BTreeMap<String, Line> = BTreeMap::new();
        for w in &self.workloads {
            let e = m.entry(w.namespace.clone()).or_insert_with(|| Line {
                namespace: w.namespace.clone(),
                kind: "Namespace".into(),
                name: w.namespace.clone(),
                cpu_usage: Some(0.0),
                mem_usage: Some(0.0),
                idle_monthly: Some(0.0),
                ..Default::default()
            });
            e.add(w);
        }
        sorted(m.into_values().collect())
    }

    pub fn to_table(&self, by_namespace: bool) -> TableData {
        let lines = if by_namespace { self.by_namespace() } else { self.workloads.clone() };
        let mut names = vec!["NAMESPACE"];
        if !by_namespace {
            names.extend(["KIND", "WORKLOAD"]);
        }
        names.extend(["PODS", "CPU REQ", "CPU USE", "MEM REQ", "MEM USE", "COST/MO", "IDLE/MO", "EFFICIENCY"]);
        let columns = names.iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect();
        let na = || "n/a".to_string();
        let rows = lines
            .iter()
            .map(|l| {
                let mut cells = vec![l.namespace.clone()];
                if !by_namespace {
                    cells.extend([l.kind.clone(), l.name.clone()]);
                }
                cells.extend([
                    l.pods.to_string(),
                    fmt_cpu(l.cpu_request),
                    l.cpu_usage.map(fmt_cpu).unwrap_or_else(na),
                    fmt_mem(l.mem_request),
                    l.mem_usage.map(fmt_mem).unwrap_or_else(na),
                    self.prices.fmt(l.monthly),
                    l.idle_monthly.map(|v| self.prices.fmt(v)).unwrap_or_else(na),
                    l.efficiency().map(|e| format!("{e:.0}%")).unwrap_or_else(na),
                ]);
                Row {
                    name: l.name.clone(),
                    namespace: Some(l.namespace.clone()),
                    cells,
                    // Reused by the C/M sort keys: cost and idle cost.
                    cpu: Some(l.monthly),
                    mem: l.idle_monthly,
                    ..Default::default()
                }
            })
            .collect();
        TableData { columns, rows }
    }
}

fn sorted(mut v: Vec<Line>) -> Vec<Line> {
    v.sort_by(|a, b| b.monthly.total_cmp(&a.monthly).then_with(|| a.name.cmp(&b.name)));
    v
}

/// A pod's requests as (millicores, bytes), counted as the scheduler does:
/// native sidecars (which keep running and show in its usage), init
/// containers and the pod overhead included ([`crate::why::pod_requests`]).
fn pod_requests(p: &Pod) -> (f64, f64) {
    p.spec.as_ref().map(crate::why::pod_requests).map(|(cpu, mem)| (cpu * 1000.0, mem)).unwrap_or_default()
}

/// The controller that ultimately owns a pod: Deployment via ReplicaSet,
/// CronJob via Job, otherwise the direct owner or the pod itself.
fn owner_of(p: &Pod, rs_owner: &HashMap<(String, String), (String, String)>) -> (String, String) {
    let ns = p.metadata.namespace.clone().unwrap_or_default();
    // Static (mirror) pods are "owned" by their node; list them individually.
    let owner = p.metadata.owner_references.as_ref().and_then(|o| o.iter().find(|o| o.controller == Some(true)));
    match owner.filter(|o| o.kind != "Node") {
        Some(o) => {
            rs_owner.get(&(ns, format!("{}/{}", o.kind, o.name))).cloned().unwrap_or((o.kind.clone(), o.name.clone()))
        }
        None => ("Pod".into(), p.metadata.name.clone().unwrap_or_default()),
    }
}

/// The listed items, or nothing with the reason noted in `skipped`.
fn or_skip<T>(kind: &str, r: Result<Vec<T>, String>, skipped: &mut Vec<(String, String)>) -> Vec<T> {
    r.unwrap_or_else(|e| {
        skipped.push((kind.to_string(), e));
        Vec::new()
    })
}

/// Average the usage of a namespace's pods (or every pod) over `window`,
/// polling metrics-server every 5 s, for [`run`]: the CLI's `--sample` and
/// the MCP tool's `sample_seconds`.
pub async fn sample_usage(
    kube: &Kube,
    namespace: Option<&str>,
    window: std::time::Duration,
) -> anyhow::Result<metrics::Averaged> {
    let scope = match namespace {
        Some(ns) => PodScope::Namespace(ns.to_string()),
        None => PodScope::All,
    };
    metrics::Averaged::sample(kube, &scope, window).await
}

/// `averaged`: pod usage averaged over time, when the caller has it; pods it
/// lacks (or every pod, without it) use one metrics-server sample.
pub async fn run(
    kube: &Kube,
    namespace: Option<&str>,
    prices: Prices,
    averaged: Option<metrics::Averaged>,
) -> CostReport {
    let c = &kube.client;
    let scope = match namespace {
        Some(ns) => PodScope::Namespace(ns.to_string()),
        None => PodScope::All,
    };
    let (pods, rss, jobs, nodes, usage) = tokio::join!(
        list_ns::<Pod>(c, namespace),
        list_ns::<ReplicaSet>(c, namespace),
        list_ns::<Job>(c, namespace),
        async { Api::<Node>::all(c.clone()).list(&ListParams::default()).await.map(|l| l.items).map_err(short_error) },
        metrics::fetch(kube, &scope),
    );
    let mut skipped = Vec::new();
    let pods: Vec<Pod> = or_skip("Pod", pods, &mut skipped);
    let rss: Vec<ReplicaSet> = or_skip("ReplicaSet", rss, &mut skipped);
    let jobs: Vec<Job> = or_skip("Job", jobs, &mut skipped);
    let nodes: Vec<Node> = or_skip("Node", nodes, &mut skipped);
    let mut usage = usage.ok();
    let mut usage_basis = "one metrics-server sample".to_string();
    let averaged = averaged.filter(|a| a.samples >= 2);
    // The averages fill in a fresh reading's pods; without one (metrics-server
    // failed just after sampling) they cannot be used, and the report says so.
    let sampling_error = (usage.is_none() && averaged.is_some())
        .then(|| "metrics-server failed after sampling; the averaged usage was not used".to_string());
    if let (Some(u), Some(avg)) = (&mut usage, averaged) {
        for (key, a) in &avg.pods {
            if let Some(p) = u.pods.get_mut(key) {
                *p = *a;
            }
        }
        usage_basis = avg.describe();
    }

    // ReplicaSet → Deployment and Job → CronJob, keyed by (ns, "Kind/name").
    let mut parents: HashMap<(String, String), (String, String)> = HashMap::new();
    let metas = rss.iter().map(|r| ("ReplicaSet", &r.metadata)).chain(jobs.iter().map(|j| ("Job", &j.metadata)));
    for (kind, m) in metas {
        if let Some(o) = m.owner_references.as_ref().and_then(|o| o.iter().find(|o| o.controller == Some(true))) {
            let key =
                (m.namespace.clone().unwrap_or_default(), format!("{kind}/{}", m.name.clone().unwrap_or_default()));
            parents.insert(key, (o.kind.clone(), o.name.clone()));
        }
    }

    let mut workloads: BTreeMap<(String, String, String), Line> = BTreeMap::new();
    for p in &pods {
        let phase = p.status.as_ref().and_then(|s| s.phase.as_deref()).unwrap_or("");
        if phase == "Succeeded" || phase == "Failed" {
            continue; // no longer holds resources
        }
        let ns = p.metadata.namespace.clone().unwrap_or_default();
        let name = p.metadata.name.clone().unwrap_or_default();
        let (cpu_req, mem_req) = pod_requests(p);
        let used = usage.as_ref().map(|u| u.pods.get(&(ns.clone(), name.clone())).copied().unwrap_or_default());
        let (cpu_use, mem_use) = (used.map(|u| u.cpu), used.map(|u| u.mem));
        let charged_cpu = cpu_req.max(cpu_use.unwrap_or(0.0));
        let charged_mem = mem_req.max(mem_use.unwrap_or(0.0));
        let idle = used.map(|u| prices.monthly((cpu_req - u.cpu).max(0.0), (mem_req - u.mem).max(0.0)));
        let line = Line {
            namespace: ns.clone(),
            pods: 1,
            cpu_request: cpu_req,
            mem_request: mem_req,
            cpu_usage: cpu_use,
            mem_usage: mem_use,
            monthly: prices.monthly(charged_cpu, charged_mem),
            idle_monthly: idle,
            ..Default::default()
        };
        let (kind, owner) = owner_of(p, &parents);
        workloads
            .entry((ns.clone(), kind.clone(), owner.clone()))
            .or_insert_with(|| Line {
                namespace: ns,
                kind,
                name: owner,
                cpu_usage: line.cpu_usage.map(|_| 0.0),
                mem_usage: line.mem_usage.map(|_| 0.0),
                idle_monthly: line.idle_monthly.map(|_| 0.0),
                ..Default::default()
            })
            .add(&line);
    }
    let workloads = sorted(workloads.into_values().collect());

    let mut total = Line {
        name: "total".into(),
        cpu_usage: usage.as_ref().map(|_| 0.0),
        mem_usage: usage.as_ref().map(|_| 0.0),
        idle_monthly: usage.as_ref().map(|_| 0.0),
        ..Default::default()
    };
    for w in &workloads {
        total.add(w);
    }

    let mut capacity = 0.0;
    for n in &nodes {
        let alloc = n.status.as_ref().and_then(|s| s.allocatable.as_ref());
        let q = |k: &str| alloc.and_then(|m| m.get(k)).and_then(|q| parse_quantity(&q.0)).unwrap_or(0.0);
        capacity += prices.monthly(q("cpu") * 1000.0, q("memory"));
    }
    let cluster = ClusterCost {
        nodes: nodes.len(),
        capacity_monthly: capacity,
        requested_monthly: prices.monthly(total.cpu_request, total.mem_request),
        used_monthly: total.cpu_usage.zip(total.mem_usage).map(|(c, m)| prices.monthly(c, m)),
    };

    CostReport {
        context: kube.context.clone(),
        namespace: namespace.map(str::to_string),
        generated: Timestamp::now(),
        prices,
        has_usage: usage.is_some(),
        usage_basis,
        sampling_error,
        cluster,
        workloads,
        total,
        skipped,
    }
}

/// Plain-text report for the `podlight cost` command.
pub fn render_text(r: &CostReport, by_namespace: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let p = &r.prices;
    let scope = r.namespace.as_deref().unwrap_or("all namespaces");
    let _ = writeln!(out, "podlight cost: context {}, namespace {scope}", r.context);
    let _ = writeln!(
        out,
        "prices: {}/vCPU-hour, {}/GiB-hour, {} hours/month (estimates; see --cpu-price/--mem-price)\n",
        p.fmt_rate(p.cpu_hour),
        p.fmt_rate(p.mem_gib_hour),
        HOURS_PER_MONTH
    );
    let c = &r.cluster;
    let _ = writeln!(out, "Monthly estimate");
    let _ = writeln!(out, "  workloads in scope  {:>10}", p.fmt(r.total.monthly));
    if let Some(idle) = r.total.idle_monthly {
        let _ = writeln!(out, "  requested but idle  {:>10}   (could be saved by lowering requests)", p.fmt(idle));
        let _ = writeln!(out, "  usage measured as   {}", r.usage_basis);
    } else {
        let _ = writeln!(out, "  requested but idle  {:>10}   (needs metrics-server)", "n/a");
    }
    if let Some(e) = &r.sampling_error {
        let _ = writeln!(out, "  sampling failed     {e}");
    }
    let _ = writeln!(
        out,
        "  cluster capacity    {:>10}   ({} node{}, all allocatable CPU and memory)",
        p.fmt(c.capacity_monthly),
        c.nodes,
        if c.nodes == 1 { "" } else { "s" }
    );
    let _ = writeln!(out);

    let table = r.to_table(by_namespace);
    let widths: Vec<usize> = (0..table.columns.len())
        .map(|i| {
            table.rows.iter().map(|row| row.cells[i].len()).chain([table.columns[i].name.len()]).max().unwrap_or(0)
        })
        .collect();
    let line = |cells: Vec<&str>| {
        cells
            .iter()
            .zip(&widths)
            .enumerate()
            // Left-align the text columns, right-align the numbers.
            .map(
                |(i, (c, w))| {
                    if i < if by_namespace { 1 } else { 3 } { format!("{c:<w$}") } else { format!("{c:>w$}") }
                },
            )
            .collect::<Vec<_>>()
            .join("  ")
    };
    let _ = writeln!(out, "{}", line(table.columns.iter().map(|c| c.name.as_str()).collect()));
    for row in &table.rows {
        let _ = writeln!(out, "{}", line(row.cells.iter().map(String::as_str).collect()));
    }
    for (kind, why) in &r.skipped {
        let _ = writeln!(out, "skipped {kind}: {why}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monthly_price() {
        let p = Prices { cpu_hour: 0.04, mem_gib_hour: 0.005, currency: "$".into() };
        // 1 vCPU + 2 GiB for 730 hours.
        let v = p.monthly(1000.0, 2.0 * GIB);
        assert!((v - (0.04 + 0.01) * 730.0).abs() < 1e-9);
    }

    #[test]
    fn rate_format() {
        let p = Prices::default();
        assert_eq!(p.fmt_rate(0.031611), "$0.031611");
        assert_eq!(p.fmt_rate(0.5), "$0.5");
        assert_eq!(p.fmt_rate(2.0), "$2");
    }

    #[test]
    fn efficiency() {
        let l = Line { monthly: 10.0, idle_monthly: Some(7.5), ..Default::default() };
        assert_eq!(l.efficiency(), Some(25.0));
        let l = Line { monthly: 10.0, idle_monthly: None, ..Default::default() };
        assert_eq!(l.efficiency(), None);
    }

    #[test]
    fn missing_usage_propagates() {
        let mut a = Line { cpu_usage: Some(1.0), ..Default::default() };
        a.add(&Line { cpu_usage: None, ..Default::default() });
        assert_eq!(a.cpu_usage, None);
    }

    #[test]
    fn requests_count_native_sidecars() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "spec": {
                "containers": [{"name": "app", "resources": {"requests": {"cpu": "500m", "memory": "256Mi"}}}],
                "initContainers": [{"name": "proxy", "restartPolicy": "Always",
                    "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}}}],
            }
        }))
        .unwrap();
        let (cpu, mem) = pod_requests(&pod);
        assert!((cpu - 600.0).abs() < 1e-6, "{cpu}");
        assert_eq!(mem, 320.0 * 1024.0 * 1024.0);
    }
}
