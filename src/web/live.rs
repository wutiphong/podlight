//! Live metrics for the page: a poller keeps metrics-server history the way
//! the terminal UI does (15 minutes, every 5 seconds), for the CPU/MEM
//! columns and the charts; and Prometheus history charts.
//!
//! Nodes are always polled (one small request). Pods are polled only for what
//! the page has looked at in the last minute: one namespace, else all.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Query, State},
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{ApiResult, S, Srv, bad, note_read, ns_param};
use crate::{
    explain::{self, Cmds, Item, note},
    k8s::{Kube, TableData},
    metrics::{self, MetricKey, Metrics, PodScope, Snapshot},
    prom,
};

/// How long a view keeps its pods polled after the page last asked.
const WANTED_FOR: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Live {
    state: Mutex<LiveState>,
}

#[derive(Default)]
struct LiveState {
    /// The context the history is of: set by [`Live::reset`] on a switch, or
    /// by the first sample. A sample of another context is not kept, and
    /// nothing kept is given for another: a poll or a page request may have
    /// started on the old connection before the switch.
    context: Option<String>,
    metrics: Metrics,
    /// Namespaces (None = all) the page asked pod metrics for, and when.
    wanted: Vec<(Option<String>, Instant)>,
    /// The scope and time of the last poll.
    last: Option<(PodScope, Instant)>,
}

impl LiveState {
    /// Whether the history is of `context` (it becomes so when it is of none yet).
    fn of(&mut self, context: &str) -> bool {
        self.context.get_or_insert_with(|| context.to_string()) == context
    }

    fn scope(&mut self) -> PodScope {
        self.wanted.retain(|(_, at)| at.elapsed() < WANTED_FOR);
        match self.wanted.first() {
            None => PodScope::None,
            Some((Some(first), _)) if self.wanted.iter().all(|(n, _)| n.as_ref() == Some(first)) => {
                PodScope::Namespace(first.clone())
            }
            Some(_) => PodScope::All,
        }
    }

    /// Whether the last poll, recent enough, has the pods of `ns`.
    fn covers(&self, ns: Option<&str>) -> bool {
        match &self.last {
            Some((scope, at)) if at.elapsed() < metrics::POLL_INTERVAL * 2 => match (scope, ns) {
                (PodScope::All, _) => true,
                (PodScope::Namespace(a), Some(b)) => a == b,
                _ => false,
            },
            _ => false,
        }
    }
}

impl Live {
    fn want(&self, ns: Option<&str>) {
        if let Ok(mut s) = self.state.lock() {
            let ns = ns.map(str::to_string);
            s.wanted.retain(|(n, _)| *n != ns);
            s.wanted.push((ns, Instant::now()));
        }
    }

    fn ingest(&self, context: &str, scope: PodScope, result: Result<Snapshot, String>) {
        if let Ok(mut s) = self.state.lock()
            && s.of(context)
        {
            s.metrics.ingest(result);
            s.last = Some((scope, Instant::now()));
        }
    }

    /// Forget everything: the context changed to `context`.
    pub fn reset(&self, context: &str) {
        if let Ok(mut s) = self.state.lock() {
            *s = LiveState { context: Some(context.to_string()), ..Default::default() };
        }
    }

    /// Pods of `ns` (None = all), polling now if the poller has not got them yet.
    async fn snapshot(&self, kube: &Kube, ns: Option<&str>) -> Result<Snapshot, String> {
        self.want(ns);
        let fresh = self
            .state
            .lock()
            .ok()
            .filter(|s| s.context.as_deref() == Some(&kube.context) && s.covers(ns))
            .map(|s| s.metrics.latest.clone());
        if let Some(snap) = fresh {
            return Ok(snap);
        }
        let scope = ns.map(|n| PodScope::Namespace(n.to_string())).unwrap_or(PodScope::All);
        let result = metrics::fetch(kube, &scope).await.map_err(|e| e.to_string());
        self.ingest(&kube.context, scope, result.clone());
        result
    }

    /// Pod usage averaged over the history kept, for the cost report, as the
    /// terminal UI does: only the pods of `ns` (a set's namespaces), and only
    /// those polled lately, which a pods list open on the page keeps polling.
    /// Asking does not start polling: another namespace would widen the
    /// poller to every pod of the cluster. None for all namespaces.
    pub fn averages(&self, context: &str, ns: Option<&str>) -> Option<metrics::Averaged> {
        // All namespaces: the history holds only the pods some page asked
        // for, so an average would cover a few and claim to cover all.
        ns?;
        let set: Vec<String> = crate::k8s::namespaces(ns).into_iter().map(str::to_string).collect();
        let since =
            jiff::Timestamp::now() - jiff::SignedDuration::try_from(metrics::POLL_INTERVAL * 3).unwrap_or_default();
        let keep = |n: &str| set.is_empty() || set.iter().any(|s| s == n);
        self.state
            .lock()
            .ok()
            .filter(|s| s.context.as_deref() == Some(context))
            .map(|s| s.metrics.pod_averages_where(keep, Some(since)))
    }

    /// Add CPU/MEM columns to a pod or node list, when metrics-server answers.
    pub async fn add_columns(&self, kube: &Kube, kind: &str, ns: Option<&str>, table: &mut TableData) {
        // A set (`a,b`) is polled one namespace at a time by metrics::fetch.
        let ns = if kind == "Pod" { ns } else { None };
        let snap = if kind == "Node" {
            self.state
                .lock()
                .ok()
                .filter(|s| s.context.as_deref() == Some(&kube.context) && s.last.is_some() && s.metrics.ready())
                .map(|s| s.metrics.latest.clone())
        } else {
            None
        };
        let snap = match snap {
            Some(s) => Ok(s),
            None if kind == "Pod" || kind == "Node" => self.snapshot(kube, ns).await,
            None => return,
        };
        if let Ok(snap) = snap {
            metrics::add_columns(&snap, kind, table);
        }
    }
}

/// Poll every 5 seconds until the server stops.
pub async fn poll(srv: std::sync::Arc<Srv>, mut stop: watch::Receiver<bool>) {
    loop {
        let (scope, recent) = srv
            .live
            .state
            .lock()
            .map(|mut s| (s.scope(), s.last.as_ref().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(4))))
            .unwrap_or_default();
        // A page request may have just polled; one sample per interval is enough.
        if !recent {
            let kube = srv.current().await.kube;
            let result = metrics::fetch(&kube, &scope).await.map_err(|e| e.to_string());
            srv.live.ingest(&kube.context, scope, result);
        }
        tokio::select! {
            _ = tokio::time::sleep(metrics::POLL_INTERVAL) => {}
            _ = stop.changed() => return,
        }
    }
}

#[derive(Deserialize)]
pub struct ChartQuery {
    /// `cluster`, `node` or `pod`.
    #[serde(default)]
    kind: String,
    ns: Option<String>,
    name: Option<String>,
    /// Prometheus: the resource kind and range.
    res_kind: Option<String>,
    range: Option<String>,
    quiet: Option<bool>,
}

impl ChartQuery {
    fn key(&self) -> Result<MetricKey, super::ApiError> {
        let name = || self.name.clone().filter(|n| !n.is_empty()).ok_or_else(|| bad("missing name"));
        Ok(match self.kind.as_str() {
            "cluster" => MetricKey::Cluster,
            "node" => MetricKey::Node(name()?),
            "pod" => MetricKey::Pod(ns_param(&self.ns).ok_or_else(|| bad("missing namespace"))?, name()?),
            other => return Err(bad(format!("no metrics for {other:?}"))),
        })
    }
}

/// The metrics-server request and kubectl top for a chart.
pub fn explain_metrics(c: &Cmds, key: &MetricKey) -> Vec<Item> {
    let (cmd, path) = match key {
        MetricKey::Cluster => ("top nodes".to_string(), "/apis/metrics.k8s.io/v1beta1/nodes".to_string()),
        MetricKey::Node(n) => {
            (format!("top node {}", explain::q(n)), format!("/apis/metrics.k8s.io/v1beta1/nodes/{n}"))
        }
        MetricKey::Pod(ns, p) => (
            format!("top pod {} -n {} --containers", explain::q(p), explain::q(ns)),
            format!("/apis/metrics.k8s.io/v1beta1/namespaces/{ns}/pods/{p}"),
        ),
    };
    vec![
        note("metrics-server, polled every 5 seconds; podlight keeps 15 minutes of history while the web UI runs."),
        c.kubectl(&cmd),
        c.raw(&path),
    ]
}

/// History of one object (or the cluster), and the lines to draw with it.
pub async fn chart(State(srv): S, Query(q): Query<ChartQuery>) -> ApiResult {
    let key = q.key()?;
    let kube = srv.current().await.kube;
    let pod_ns = match &key {
        MetricKey::Pod(ns, _) => Some(ns.clone()),
        _ => None,
    };
    if let Some(ns) = &pod_ns {
        // Start polling this pod's namespace, and have a first sample now.
        let _ = srv.live.snapshot(&kube, Some(ns)).await;
    } else if srv.live.state.lock().map(|s| s.last.is_none()).unwrap_or(true) {
        let result = metrics::fetch(&kube, &PodScope::None).await.map_err(|e| e.to_string());
        srv.live.ingest(&kube.context, PodScope::None, result);
    }
    if !q.quiet.unwrap_or(false) {
        let items = explain_metrics(&Cmds { context: &kube.context }, &key);
        note_read(&kube.context, "metrics", &items);
    }
    // Lines to compare with: allocatable for nodes and the cluster, requests and limits for pods.
    let mut refs = Vec::new();
    let (samples, available, error, alloc) = {
        let s = srv.live.state.lock().map_err(|_| bad("metrics state unavailable"))?;
        // The history is of another context (the server switched): none for this one.
        let other = Metrics::default();
        let m = if s.context.as_deref() == Some(&kube.context) { &s.metrics } else { &other };
        let samples: Vec<Value> = m
            .samples(&key)
            .into_iter()
            .flatten()
            .map(|x| json!({ "t": x.at.as_second(), "cpu": x.usage.cpu, "mem": x.usage.mem }))
            .collect();
        let alloc = match &key {
            MetricKey::Cluster => Some(m.latest.cluster_alloc()),
            MetricKey::Node(n) => m.latest.node_alloc.get(n).copied(),
            MetricKey::Pod(..) => None,
        };
        (samples, m.available, m.error.clone(), alloc)
    };
    if let Some(a) = alloc {
        refs.push(json!({ "label": "allocatable", "cpu": a.cpu, "mem": a.mem }));
    }
    if let MetricKey::Pod(ns, name) = &key
        && let Ok(b) = metrics::pod_bounds(&kube, ns, name).await
    {
        refs.push(json!({ "label": "request", "cpu": b.cpu_req, "mem": b.mem_req }));
        refs.push(json!({ "label": "limit", "cpu": b.cpu_lim, "mem": b.mem_lim }));
    }
    Ok(Json(json!({
        "available": available,
        "error": error,
        "samples": samples,
        "refs": refs,
        "now": Timestamp::now().as_second(),
    })))
}

/// The PromQL behind an object's history charts.
pub fn explain_prom(kind: &str, ns: &str, name: &str) -> Vec<Item> {
    let mut items = vec![note(
        "Prometheus range queries, through the API server's service proxy (or PODLIGHT_PROMETHEUS_URL); no kubectl equivalent:",
    )];
    for (title, _, query) in prom::queries(kind, ns, name).unwrap_or_default() {
        items.push(note(format!("{title}:")));
        items.push(Item::Cmd(query));
    }
    items
}

/// Prometheus history of an object over a range.
pub async fn prom_charts(State(srv): S, Query(q): Query<ChartQuery>) -> ApiResult {
    let kind = q.res_kind.clone().unwrap_or_default();
    let name = q.name.clone().filter(|n| !n.is_empty()).ok_or_else(|| bad("missing name"))?;
    let ns = ns_param(&q.ns).unwrap_or_default();
    let queries = prom::queries(&kind, &ns, &name).ok_or_else(|| bad(format!("no Prometheus charts for {kind}")))?;
    let range = prom::parse_range(q.range.as_deref().unwrap_or("1h")).map_err(|e| bad(e.to_string()))?;
    let kube = srv.current().await.kube;
    let ep =
        prom::locate(&kube).await.map_err(|e| super::ApiError(axum::http::StatusCode::BAD_GATEWAY, e.to_string()))?;
    let end = Timestamp::now();
    let start = end - range;
    let step = range / prom::WIDTH as i32;
    let runs = queries.iter().map(|(_, _, query)| prom::query_range(&kube, &ep, query, start, end, step));
    let results = futures::future::join_all(runs).await;
    let charts: Vec<Value> = queries
        .iter()
        .zip(results)
        .map(|((title, unit, query), r)| {
            let unit = match unit {
                prom::Unit::Cores => "cores",
                prom::Unit::Bytes => "bytes",
                prom::Unit::BytesPerSec => "bytes/s",
            };
            match r {
                Ok(points) => json!({ "title": title, "unit": unit, "query": query, "points": points }),
                Err(e) => json!({ "title": title, "unit": unit, "query": query, "error": format!("{e:#}") }),
            }
        })
        .collect();
    Ok(Json(json!({
        "endpoint": ep.describe(),
        "start": start.as_second(),
        "end": end.as_second(),
        "step": step.as_secs(),
        "charts": charts,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_follows_what_was_wanted() {
        let mut s = LiveState::default();
        assert_eq!(s.scope(), PodScope::None);
        s.wanted.push((Some("a".into()), Instant::now()));
        assert_eq!(s.scope(), PodScope::Namespace("a".into()));
        s.wanted.push((Some("b".into()), Instant::now()));
        assert_eq!(s.scope(), PodScope::All);
        s.wanted = vec![(None, Instant::now())];
        assert_eq!(s.scope(), PodScope::All);
        s.last = Some((PodScope::Namespace("a".into()), Instant::now()));
        assert!(s.covers(Some("a")) && !s.covers(Some("b")) && !s.covers(None));
    }

    #[test]
    fn a_sample_of_the_old_context_is_not_kept() {
        let live = Live::default();
        live.ingest("a", PodScope::None, Ok(Snapshot::default()));
        assert!(live.state.lock().unwrap().metrics.ready(), "the first sample names the context");
        // A switch to b while a poll of a was still waiting for its answer.
        live.reset("b");
        live.ingest("a", PodScope::All, Ok(Snapshot::default()));
        let s = live.state.lock().unwrap();
        assert!(!s.metrics.ready() && s.last.is_none(), "a's sample is dropped");
        drop(s);
        live.ingest("b", PodScope::None, Ok(Snapshot::default()));
        assert!(live.state.lock().unwrap().metrics.ready());
        assert!(live.averages("a", Some("shop")).is_none() && live.averages("b", Some("shop")).is_some());
    }
}
