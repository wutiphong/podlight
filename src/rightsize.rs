//! Right-sizing: suggest each container's CPU and memory requests from what
//! it used, from Prometheus over a window (7 days by default), or from
//! metrics-server sampled every 15 seconds while the view is open.
//!
//! The rules are pure functions ([`round_cpu`], [`round_mem`], [`suggest`],
//! [`build`]); [`load`] lists the workloads and asks Prometheus, and a
//! [`Sampler`] keeps metrics-server's container usage.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use jiff::{SignedDuration, Timestamp};
use k8s_openapi::api::{
    apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet},
    autoscaling::v2::HorizontalPodAutoscaler,
    core::v1::{Pod, PodTemplateSpec},
};
use serde::Serialize;

use crate::{
    cost::Prices,
    doctor::list_ns,
    explain::{Cmds, Item, note, q},
    k8s::{Column, Kube, Row, TableData},
    metrics::{self, PodScope, Snapshot, fmt_cpu, fmt_mem, parse_quantity},
    prom::{self, Endpoint},
};

pub const DEFAULT_WINDOW: SignedDuration = SignedDuration::from_hours(24 * 7);
const MAX_WINDOW: SignedDuration = SignedDuration::from_hours(24 * 30);
/// How often metrics-server is sampled while a view is open.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(15);
/// Nothing is suggested from metrics-server before this much was sampled.
pub const MIN_SAMPLED: SignedDuration = SignedDuration::from_mins(2);
/// Sampling stops when nobody asked for this long.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// Samples that nobody asked for for this long are not the usage now any more.
const KEPT: Duration = Duration::from_secs(60 * 60);
/// Samples further apart than this had none between them (the sampling had
/// stopped): that time does not count as sampled.
const GAP: SignedDuration = SignedDuration::from_mins(5);
/// The most samples kept per container (a day at one per 15 s).
const MAX_SAMPLES: usize = 5760;

/// The request over the usage measured.
const MARGIN: f64 = 1.15;
/// A memory limit is at least the maximum times this.
const LIMIT_MARGIN: f64 = 1.3;
/// A request this close to the suggestion is left alone.
const OK_BAND: f64 = 0.2;
const MI: f64 = 1024.0 * 1024.0;

/// `1d`, `7d`, `12h`: at most 30 days.
pub fn parse_window(s: &str) -> Result<SignedDuration> {
    let d = prom::parse_range(s)?;
    if d > MAX_WINDOW {
        bail!("the window is at most 30d");
    }
    Ok(d)
}

/// `7d`, `12h`, `30m`, `90s`.
pub fn fmt_span(d: SignedDuration) -> String {
    let s = d.as_secs().max(0);
    match s {
        s if s >= 86_400 && s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s >= 2 * 86_400 => format!("{}d", s / 86_400),
        s if s >= 3600 => format!("{}h", s / 3600),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// Millicores rounded up to 5m below 100m, else to 10m; at least 10m.
pub fn round_cpu(m: f64) -> f64 {
    let step = if m < 100.0 { 5.0 } else { 10.0 };
    ((m / step - 1e-9).ceil() * step).max(10.0)
}

/// Bytes rounded up to 1Mi below 128Mi, else to 8Mi; at least 16Mi.
pub fn round_mem(b: f64) -> f64 {
    let step = if b < 128.0 * MI { MI } else { 8.0 * MI };
    ((b / step - 1e-9).ceil() * step).max(16.0 * MI)
}

/// Whether `current` is within 20% of `suggested`: nothing to change.
pub fn ok(current: Option<f64>, suggested: f64) -> bool {
    current.is_some_and(|c| (c - suggested).abs() <= OK_BAND * suggested)
}

/// A CPU quantity for the form and kubectl: `120m`.
pub fn cpu_quantity(m: f64) -> String {
    format!("{}m", m.round() as i64)
}

/// A memory quantity for the form and kubectl: `96Mi`.
pub fn mem_quantity(b: f64) -> String {
    format!("{}Mi", (b / MI).round() as i64)
}

/// What a container uses: CPU p95 in millicores, memory maximum in bytes;
/// `None` when that resource was not measured (a series missing).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Used {
    pub cpu: Option<f64>,
    pub mem: Option<f64>,
}

impl Used {
    pub fn both(cpu: f64, mem: f64) -> Self {
        Used { cpu: Some(cpu), mem: Some(mem) }
    }

    fn any(&self) -> bool {
        self.cpu.is_some() || self.mem.is_some()
    }
}

/// The highest of two measures; one missing leaves the other.
fn higher(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// The pods of a workload joined: the highest of each.
pub fn join(it: impl IntoIterator<Item = Used>) -> Option<Used> {
    it.into_iter()
        .fold(None, |a, u| Some(a.map_or(u, |a: Used| Used { cpu: higher(a.cpu, u.cpu), mem: higher(a.mem, u.mem) })))
}

/// A container's requests and limits (millicores, bytes); `None` when unset.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Current {
    pub name: String,
    pub cpu_request: Option<f64>,
    pub cpu_limit: Option<f64>,
    pub mem_request: Option<f64>,
    pub mem_limit: Option<f64>,
    /// The pod sets its CPU or memory for all its containers together
    /// (`spec.resources`): no suggestion per container for it.
    pub pod_cpu: bool,
    pub pod_mem: bool,
}

/// New values for a container; `None` keeps the current one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Suggestion {
    pub cpu_request: Option<f64>,
    pub mem_request: Option<f64>,
    pub mem_limit: Option<f64>,
}

impl Suggestion {
    pub fn changes(&self) -> bool {
        self.cpu_request.is_some() || self.mem_request.is_some() || self.mem_limit.is_some()
    }
}

/// The suggestion for a container from its usage:
/// - CPU request: p95 × 1.15, rounded ([`round_cpu`]);
/// - memory request: max × 1.15, rounded ([`round_mem`]);
/// - either left alone when the request is within 20% of it;
/// - memory limit (only when there is one): raised to max × 1.3 (rounded,
///   and at least the request) when below the request or below max × 1.3;
/// - CPU limit: never changed; a CPU request above it is capped at it
///   ([`at_cpu_limit`]).
///
/// A resource not measured, or set for the whole pod, gets no suggestion.
pub fn suggest(cur: &Current, used: Used) -> Suggestion {
    let cpu_request = used
        .cpu
        .filter(|_| !cur.pod_cpu)
        .map(|u| {
            let cpu = round_cpu(u * MARGIN);
            cur.cpu_limit.map_or(cpu, |lim| cpu.min(lim))
        })
        .filter(|&cpu| !ok(cur.cpu_request, cpu));
    let Some(max) = used.mem.filter(|_| !cur.pod_mem) else { return Suggestion { cpu_request, ..Default::default() } };
    let mem = round_mem(max * MARGIN);
    let mem_request = (!ok(cur.mem_request, mem)).then_some(mem);
    let request = mem_request.or(cur.mem_request).unwrap_or(mem);
    let mem_limit = cur.mem_limit.and_then(|lim| {
        let floor = max * LIMIT_MARGIN;
        (lim < request || lim < floor).then(|| round_mem(floor).max(request))
    });
    Suggestion { cpu_request, mem_request, mem_limit }
}

/// Whether the CPU request the usage asks for is above the CPU limit: the
/// container is throttled, so its usage says less than its need.
pub fn at_cpu_limit(cur: &Current, used: Used) -> bool {
    !cur.pod_cpu && matches!((cur.cpu_limit, used.cpu), (Some(lim), Some(u)) if round_cpu(u * MARGIN) > lim)
}

/// The monthly saving of `s` for `pods` pods, priced as `:cost` does;
/// negative for a raise. A request not set counts as zero.
pub fn saving(cur: &Current, s: &Suggestion, pods: usize, prices: &Prices) -> f64 {
    let cpu = s.cpu_request.map_or(0.0, |n| cur.cpu_request.unwrap_or(0.0) - n);
    let mem = s.mem_request.map_or(0.0, |n| cur.mem_request.unwrap_or(0.0) - n);
    prices.monthly(cpu, mem) * pods as f64
}

/// A Deployment, StatefulSet or DaemonSet and what its pod template asks.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Workload {
    pub namespace: String,
    pub kind: String,
    pub name: String,
    pub created: Option<Timestamp>,
    pub containers: Vec<Current>,
    /// Its pods now (running or pending).
    pub pods: Vec<String>,
    /// An HPA scales it on CPU.
    pub hpa_cpu: bool,
}

impl Workload {
    /// Whether a pod's name is one this workload's controller gives (for
    /// pods gone since, which Prometheus still remembers): a Deployment's
    /// `NAME-HASH-xxxxx` (a pod-template-hash of 1 to 10 characters, then 5),
    /// a StatefulSet's `NAME-N`, a DaemonSet's `NAME-xxxxx`, where the hash
    /// and the suffix use only the characters Kubernetes generates them from.
    fn named(&self, pod: &str) -> bool {
        let Some(rest) = pod.strip_prefix(&self.name).and_then(|r| r.strip_prefix('-')) else { return false };
        const ALPHABET: &str = "bcdfghjklmnpqrstvwxz2456789";
        let generated = |s: &str, len: std::ops::RangeInclusive<usize>| {
            len.contains(&s.len()) && s.chars().all(|c| ALPHABET.contains(c))
        };
        match self.kind.as_str() {
            "Deployment" => rest.split_once('-').is_some_and(|(h, s)| generated(h, 1..=10) && generated(s, 5..=5)),
            "StatefulSet" => !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()),
            "DaemonSet" => generated(rest, 5..=5),
            _ => false,
        }
    }

    fn short_kind(&self) -> &'static str {
        match self.kind.as_str() {
            "Deployment" => "deploy",
            "StatefulSet" => "sts",
            _ => "ds",
        }
    }

    /// `deployment/web`, for kubectl.
    pub fn kubectl_ref(&self) -> String {
        format!("{}/{}", self.kind.to_lowercase(), self.name)
    }
}

/// (namespace, pod, container).
pub type Key = (String, String, String);

/// Where the usage came from.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "source", rename_all = "kebab-case")]
pub enum Basis {
    Prometheus {
        endpoint: String,
        #[serde(skip)]
        window: SignedDuration,
        window_text: String,
    },
    MetricsServer {
        #[serde(skip)]
        sampled: SignedDuration,
        sampled_text: String,
        samples: usize,
        /// Why Prometheus was not used.
        prometheus: String,
        error: Option<String>,
    },
}

impl Basis {
    pub fn metrics_server(sampled: SignedDuration, samples: usize, prometheus: String, error: Option<String>) -> Self {
        Basis::MetricsServer { sampled, sampled_text: fmt_span(sampled), samples, prometheus, error }
    }

    pub fn prometheus(endpoint: String, window: SignedDuration) -> Self {
        Basis::Prometheus { endpoint, window, window_text: fmt_span(window) }
    }

    /// Suggestions can be made: Prometheus, or two minutes of samples.
    pub fn ready(&self) -> bool {
        match self {
            Basis::Prometheus { .. } => true,
            Basis::MetricsServer { sampled, .. } => *sampled >= MIN_SAMPLED,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// Something to change.
    Change,
    /// Within 20% of the suggestion.
    Ok,
    /// Fewer than two minutes of metrics-server samples.
    Waiting,
    /// No usage found for it.
    NoData,
    /// The pod sets both CPU and memory for all its containers together.
    WholePod,
}

/// One row: a workload's container.
#[derive(Clone, Debug, Serialize)]
pub struct Line {
    pub namespace: String,
    pub kind: String,
    pub workload: String,
    pub container: String,
    pub pods: usize,
    pub current: Current,
    pub used: Option<Used>,
    pub suggestion: Suggestion,
    pub state: State,
    /// Monthly, positive when it saves, negative for a raise.
    pub saving: f64,
    /// `7d`, `3d of 7d`, `~ 4m`.
    pub window: String,
    pub notes: Vec<String>,
    #[serde(skip)]
    kubectl_ref: String,
}

impl Line {
    /// The row's key in the table: unique per workload and container.
    fn key(&self) -> String {
        format!("{}/{}/{}", self.kind, self.workload, self.container)
    }

    /// `kubectl set resources` with the suggestion, when there is one.
    pub fn kubectl_args(&self) -> Option<String> {
        let s = &self.suggestion;
        if !s.changes() {
            return None;
        }
        let pair = |cpu: Option<f64>, mem: Option<f64>| {
            let v: Vec<String> = cpu
                .map(|c| format!("cpu={}", cpu_quantity(c)))
                .into_iter()
                .chain(mem.map(|m| format!("memory={}", mem_quantity(m))))
                .collect();
            v.join(",")
        };
        let mut out =
            format!("set resources {} -n {} -c {}", q(&self.kubectl_ref), q(&self.namespace), q(&self.container));
        let req = pair(s.cpu_request, s.mem_request);
        if !req.is_empty() {
            out.push_str(&format!(" --requests={req}"));
        }
        if let Some(l) = s.mem_limit {
            out.push_str(&format!(" --limits=memory={}", mem_quantity(l)));
        }
        Some(out)
    }

    /// The values for the CPU/memory form: (CPU request, memory request,
    /// memory limit), each `None` where nothing changes.
    pub fn form_values(&self) -> [Option<String>; 3] {
        let s = &self.suggestion;
        [s.cpu_request.map(cpu_quantity), s.mem_request.map(mem_quantity), s.mem_limit.map(mem_quantity)]
    }
}

/// Every row from the workloads and the usage of their pods' containers.
/// Usage of a pod is matched to a workload by the pods it has now, else by
/// the names its controller gives (pods replaced within the window); when
/// several workloads' names fit, the longest name wins.
pub fn build(workloads: &[Workload], usage: &HashMap<Key, Used>, basis: &Basis, prices: &Prices) -> Vec<Line> {
    build_at(workloads, usage, basis, prices, Timestamp::now())
}

fn build_at(
    workloads: &[Workload],
    usage: &HashMap<Key, Used>,
    basis: &Basis,
    prices: &Prices,
    now: Timestamp,
) -> Vec<Line> {
    let mut live: HashMap<(&str, &str), usize> = HashMap::new();
    for (i, w) in workloads.iter().enumerate() {
        for p in &w.pods {
            live.insert((&w.namespace, p), i);
        }
    }
    let mut by: HashMap<(usize, &str), Vec<Used>> = HashMap::new();
    for ((ns, pod, container), u) in usage {
        let owner = live.get(&(ns.as_str(), pod.as_str())).copied().or_else(|| {
            let fits = workloads.iter().enumerate().filter(|(_, w)| w.namespace == *ns && w.named(pod));
            fits.max_by_key(|(_, w)| w.name.len()).map(|(i, _)| i)
        });
        if let Some(i) = owner {
            by.entry((i, container.as_str())).or_default().push(*u);
        }
    }
    let ready = basis.ready();
    let mut out = Vec::new();
    for (i, w) in workloads.iter().enumerate() {
        let window = match basis {
            Basis::Prometheus { window, .. } => match w.created.map(|c| now.duration_since(c)) {
                Some(age) if age < *window => format!("{} of {}", fmt_span(age), fmt_span(*window)),
                _ => fmt_span(*window),
            },
            Basis::MetricsServer { sampled, .. } => format!("~ {}", fmt_span(*sampled)),
        };
        for c in &w.containers {
            let used = by.get(&(i, c.name.as_str())).and_then(|v| join(v.iter().copied())).filter(Used::any);
            let suggestion = match used {
                Some(u) if ready => suggest(c, u),
                _ => Suggestion::default(),
            };
            let state = match used {
                _ if c.pod_cpu && c.pod_mem => State::WholePod,
                None => State::NoData,
                Some(_) if !ready => State::Waiting,
                Some(_) if suggestion.changes() => State::Change,
                Some(_) => State::Ok,
            };
            let mut notes = Vec::new();
            if used.is_some_and(|u| at_cpu_limit(c, u)) {
                notes.push("at its CPU limit: throttled, raise the limit to know its need".to_string());
            }
            let whole = match (c.pod_cpu, c.pod_mem) {
                (true, true) => "CPU and memory",
                (true, false) => "CPU",
                (false, true) => "memory",
                (false, false) => "",
            };
            if !whole.is_empty() {
                notes.push(format!("{whole} set for the whole pod"));
            }
            if w.hpa_cpu {
                notes.push("HPA scales on CPU".to_string());
            }
            out.push(Line {
                namespace: w.namespace.clone(),
                kind: w.kind.clone(),
                workload: w.name.clone(),
                container: c.name.clone(),
                pods: w.pods.len(),
                current: c.clone(),
                used,
                saving: saving(c, &suggestion, w.pods.len(), prices),
                suggestion,
                state,
                window: window.clone(),
                notes,
                kubectl_ref: w.kubectl_ref(),
            });
        }
    }
    sort(&mut out);
    out
}

/// Rows that would change first, by saving; then the rest.
fn sort(lines: &mut [Line]) {
    lines.sort_by(|a, b| {
        let rank = |l: &Line| (l.state != State::Change, l.state);
        rank(a)
            .cmp(&rank(b))
            .then(b.saving.total_cmp(&a.saving))
            .then_with(|| (&a.namespace, &a.workload, &a.container).cmp(&(&b.namespace, &b.workload, &b.container)))
    });
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    /// `None` for all namespaces.
    pub namespace: Option<String>,
    pub basis: Basis,
    pub rows: Vec<Line>,
    /// Kinds that could not be listed, with why.
    pub skipped: Vec<(String, String)>,
    pub prices: Prices,
}

impl Report {
    pub fn title(&self) -> String {
        let ns = self.namespace.as_deref().unwrap_or("all");
        match &self.basis {
            Basis::Prometheus { window, .. } => format!("Right-size ({ns}) · Prometheus, {}", fmt_span(*window)),
            Basis::MetricsServer { sampled, .. } => {
                format!("Right-size ({ns}) · metrics-server, sampled {} · better with Prometheus", fmt_span(*sampled))
            }
        }
    }

    /// Lines for the box above the table.
    pub fn summary(&self) -> Vec<String> {
        let mut out = Vec::new();
        match &self.basis {
            Basis::Prometheus { endpoint, window, .. } => out.push(format!(
                "usage from Prometheus ({endpoint}) over {}: CPU p95 of the 5-minute rate, memory maximum",
                fmt_span(*window)
            )),
            Basis::MetricsServer { sampled, samples, prometheus, error, .. } => {
                out.push(format!(
                    "usage from metrics-server, sampled every {}s while open: {samples} samples over {}",
                    SAMPLE_EVERY.as_secs(),
                    fmt_span(*sampled)
                ));
                if *sampled < MIN_SAMPLED {
                    out.push(format!("suggestions after {} of samples", fmt_span(MIN_SAMPLED)));
                }
                out.push(format!("suggestions get better with Prometheus ({prometheus})"));
                if let Some(e) = error {
                    out.push(format!("metrics-server: {e}"));
                }
            }
        }
        let n = self.rows.iter().filter(|l| l.state == State::Change).count();
        if self.basis.ready() {
            let saved: f64 = self.rows.iter().map(|l| l.saving).sum();
            out.push(format!(
                "{n} of {} containers to change; {} a month",
                self.rows.len(),
                signed(&self.prices, saved, " saved", " more")
            ));
        }
        let whole = self.rows.iter().filter(|l| l.current.pod_cpu || l.current.pod_mem).count();
        if whole > 0 {
            out.push(format!(
                "{whole} left out: their pods set CPU or memory for all containers together (spec.resources)"
            ));
        }
        for (kind, e) in &self.skipped {
            out.push(format!("{kind}: not listed ({e})"));
        }
        out
    }

    pub fn to_table(&self) -> TableData {
        let all = self.namespace.is_none();
        let mut names = vec![];
        if all {
            names.push("NAMESPACE");
        }
        names.extend([
            "WORKLOAD",
            "CONTAINER",
            "PODS",
            "CPU REQ",
            "CPU P95",
            "CPU SUGGEST",
            "MEM REQ",
            "MEM MAX",
            "MEM SUGGEST",
            "MEM LIM",
            "SAVING",
            "WINDOW",
            "NOTE",
        ]);
        let columns = names.iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect();
        let tilde = if matches!(self.basis, Basis::MetricsServer { .. }) { "~" } else { "" };
        let rows = self
            .rows
            .iter()
            .map(|l| {
                let c = &l.current;
                let opt = |v: Option<f64>, f: fn(f64) -> String| v.map(f).unwrap_or_else(|| "-".into());
                // `ok` only for a resource measured.
                let sug = |v: Option<f64>, pod: bool, measured: Option<f64>, f: fn(f64) -> String| match (l.state, v) {
                    _ if pod => "pod".into(),
                    (_, Some(v)) => format!("{tilde}{}", f(v)),
                    (State::Change | State::Ok, None) if measured.is_some() => "ok".into(),
                    _ => "-".into(),
                };
                let mut lim = opt(c.mem_limit, fmt_mem);
                if let Some(n) = l.suggestion.mem_limit {
                    lim = format!("{lim} → {tilde}{}", fmt_mem(n));
                }
                let mut cells = vec![];
                if all {
                    cells.push(l.namespace.clone());
                }
                cells.extend([
                    format!("{}/{}", short_kind(&l.kind), l.workload),
                    l.container.clone(),
                    l.pods.to_string(),
                    opt(c.cpu_request, fmt_cpu),
                    opt(l.used.and_then(|u| u.cpu), fmt_cpu),
                    sug(l.suggestion.cpu_request, c.pod_cpu, l.used.and_then(|u| u.cpu), fmt_cpu),
                    opt(c.mem_request, fmt_mem),
                    opt(l.used.and_then(|u| u.mem), fmt_mem),
                    sug(l.suggestion.mem_request, c.pod_mem, l.used.and_then(|u| u.mem), fmt_mem),
                    lim,
                    if l.saving.abs() < 0.005 { String::new() } else { signed(&self.prices, l.saving, "", "") },
                    l.window.clone(),
                    l.notes.join("; "),
                ]);
                Row { name: l.key(), namespace: Some(l.namespace.clone()), cells, ..Default::default() }
            })
            .collect();
        TableData { columns, rows }
    }

    /// The line behind a row of [`Self::to_table`].
    pub fn line(&self, row: &Row) -> Option<&Line> {
        self.rows.iter().find(|l| l.key() == row.name && Some(&l.namespace) == row.namespace.as_ref())
    }

    /// Plain text, for MCP.
    pub fn render_text(&self) -> String {
        let mut out = vec![self.title()];
        out.extend(self.summary());
        out.push(String::new());
        let t = self.to_table();
        let mut widths: Vec<usize> = t.columns.iter().map(|c| c.name.chars().count()).collect();
        for r in &t.rows {
            for (w, c) in widths.iter_mut().zip(&r.cells) {
                *w = (*w).max(c.chars().count());
            }
        }
        let line = |cells: Vec<&str>| {
            cells
                .iter()
                .zip(&widths)
                .map(|(c, w)| format!("{c:<w$}"))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string()
        };
        out.push(line(t.columns.iter().map(|c| c.name.as_str()).collect()));
        for r in &t.rows {
            out.push(line(r.cells.iter().map(String::as_str).collect()));
        }
        out.join("\n")
    }
}

fn short_kind(kind: &str) -> &'static str {
    Workload { kind: kind.to_string(), ..Default::default() }.short_kind()
}

/// `$1.20` or `-$1.20`, or with words for the summary.
fn signed(p: &Prices, v: f64, plus: &str, minus: &str) -> String {
    if v < 0.0 && minus.is_empty() {
        format!("-{}", p.fmt(-v))
    } else if v < 0.0 {
        format!("{}{minus}", p.fmt(-v))
    } else {
        format!("{}{plus}", p.fmt(v))
    }
}

// ---------------------------------------------------------------- fetching

/// What [`load`] read: the workloads, and Prometheus's usage or why not.
#[derive(Clone, Debug)]
pub struct Loaded {
    pub namespace: Option<String>,
    pub window: SignedDuration,
    pub workloads: Vec<Workload>,
    pub skipped: Vec<(String, String)>,
    /// (endpoint, usage), or why Prometheus was not used.
    pub prom: Result<(String, HashMap<Key, Used>), String>,
}

impl Loaded {
    /// The report, from Prometheus or the sampler's metrics-server usage.
    pub fn report(&self, sampler: &Sampler, prices: &Prices) -> Report {
        let (basis, usage) = match &self.prom {
            Ok((ep, usage)) => (Basis::prometheus(ep.clone(), self.window), usage.clone()),
            Err(why) => {
                let s = sampler.read();
                (Basis::metrics_server(s.span, s.samples, why.clone(), s.error), s.usage)
            }
        };
        Report {
            namespace: self.namespace.clone(),
            rows: build(&self.workloads, &usage, &basis, prices),
            basis,
            skipped: self.skipped.clone(),
            prices: prices.clone(),
        }
    }

    pub fn uses_metrics_server(&self) -> bool {
        self.prom.is_err()
    }
}

/// A window as a PromQL range, exactly: [`fmt_span`] rounds for reading
/// (`60h` reads `2d`, `90m` reads `1h`), which would query a shorter window.
fn prom_range(d: SignedDuration) -> String {
    let s = d.as_secs().max(1);
    match s {
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// The selector of the PromQL queries for a namespace, or all.
fn selector(ns: Option<&str>) -> String {
    let ns = match ns {
        Some(n) => format!(r#"namespace="{n}""#),
        None => r#"namespace!="""#.to_string(),
    };
    format!(r#"{ns},container!="",container!="POD""#)
}

/// The two queries: CPU p95 of the 5-minute rate, and memory maximum, over
/// `window`, one series per (namespace, pod, container).
pub fn queries(ns: Option<&str>, window: SignedDuration) -> [String; 2] {
    let (sel, w) = (selector(ns), prom_range(window));
    [
        format!(
            "max by (namespace, pod, container) (quantile_over_time(0.95, rate(container_cpu_usage_seconds_total{{{sel}}}[5m])[{w}:5m]))"
        ),
        format!("max by (namespace, pod, container) (max_over_time(container_memory_working_set_bytes{{{sel}}}[{w}]))"),
    ]
}

/// The usage per container from the two queries' results (CPU in cores).
pub fn usage_of(cpu: &[prom::Sample], mem: &[prom::Sample]) -> HashMap<Key, Used> {
    let key = |l: &BTreeMap<String, String>| {
        let g = |k: &str| l.get(k).cloned().unwrap_or_default();
        (g("namespace"), g("pod"), g("container"))
    };
    let mut out: HashMap<Key, Used> = HashMap::new();
    for (l, v) in cpu {
        out.entry(key(l)).or_default().cpu = Some(v * 1000.0);
    }
    for (l, v) in mem {
        out.entry(key(l)).or_default().mem = Some(*v);
    }
    out.retain(|(ns, pod, c), _| !ns.is_empty() && !pod.is_empty() && !c.is_empty());
    out
}

async fn prom_usage(kube: &Kube, ns: Option<&str>, window: SignedDuration) -> Result<(String, HashMap<Key, Used>)> {
    let ep = prom::locate(kube).await?;
    let [cpu, mem] = queries(ns, window);
    let (cpu, mem) = tokio::join!(prom::query(kube, &ep, &cpu), prom::query(kube, &ep, &mem));
    Ok((ep.describe(), usage_found(&cpu?, &mem?)?))
}

/// [`usage_of`], or an error when Prometheus answered without a series for
/// the scope (it does not scrape cAdvisor): metrics-server is used then.
fn usage_found(cpu: &[prom::Sample], mem: &[prom::Sample]) -> Result<HashMap<Key, Used>> {
    let usage = usage_of(cpu, mem);
    if usage.is_empty() {
        bail!(
            "Prometheus has no container_cpu_usage_seconds_total / container_memory_working_set_bytes series for this scope"
        );
    }
    Ok(usage)
}

fn containers_of(t: Option<&PodTemplateSpec>) -> Vec<Current> {
    let q = |m: Option<&BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>>, k: &str| {
        m.and_then(|m| m.get(k)).and_then(|q| parse_quantity(&q.0))
    };
    let spec = t.and_then(|t| t.spec.as_ref());
    let whole = spec.and_then(|s| s.resources.as_ref());
    let pod =
        |k: &str| whole.is_some_and(|r| [&r.requests, &r.limits].into_iter().flatten().any(|m| m.contains_key(k)));
    spec.map(|s| &s.containers)
        .into_iter()
        .flatten()
        .map(|c| {
            let r = c.resources.as_ref();
            let (req, lim) = (r.and_then(|r| r.requests.as_ref()), r.and_then(|r| r.limits.as_ref()));
            Current {
                name: c.name.clone(),
                cpu_request: q(req, "cpu").map(|v| v * 1000.0),
                cpu_limit: q(lim, "cpu").map(|v| v * 1000.0),
                mem_request: q(req, "memory"),
                mem_limit: q(lim, "memory"),
                pod_cpu: pod("cpu"),
                pod_mem: pod("memory"),
            }
        })
        .collect()
}

/// Whether an HPA scales on CPU (a Resource or ContainerResource metric).
fn scales_on_cpu(h: &HorizontalPodAutoscaler) -> bool {
    h.spec.metrics.iter().flatten().any(|m| {
        m.resource.as_ref().is_some_and(|r| r.name == "cpu")
            || m.container_resource.as_ref().is_some_and(|r| r.name == "cpu")
    })
}

/// The workloads of `ns` (None = all) with their pods and HPAs.
pub async fn workloads(kube: &Kube, ns: Option<&str>) -> (Vec<Workload>, Vec<(String, String)>) {
    let c = &kube.client;
    let (deps, stss, dss, rss, pods, hpas) = tokio::join!(
        list_ns::<Deployment>(c, ns),
        list_ns::<StatefulSet>(c, ns),
        list_ns::<DaemonSet>(c, ns),
        list_ns::<ReplicaSet>(c, ns),
        list_ns::<Pod>(c, ns),
        list_ns::<HorizontalPodAutoscaler>(c, ns),
    );
    let mut skipped = Vec::new();
    fn or_skip<T>(kind: &str, r: Result<Vec<T>, String>, skipped: &mut Vec<(String, String)>) -> Vec<T> {
        r.unwrap_or_else(|e| {
            skipped.push((kind.to_string(), e));
            Vec::new()
        })
    }
    let (deps, stss, dss) = (
        or_skip("Deployment", deps, &mut skipped),
        or_skip("StatefulSet", stss, &mut skipped),
        or_skip("DaemonSet", dss, &mut skipped),
    );
    let (rss, pods, hpas) = (
        or_skip("ReplicaSet", rss, &mut skipped),
        or_skip("Pod", pods, &mut skipped),
        or_skip("HorizontalPodAutoscaler", hpas, &mut skipped),
    );
    let mut out = Vec::new();
    let meta = |m: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta| {
        (m.namespace.clone().unwrap_or_default(), m.name.clone().unwrap_or_default(), m.creation_timestamp.clone())
    };
    let mut add =
        |kind: &str, m: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta, t: Option<&PodTemplateSpec>| {
            let (namespace, name, created) = meta(m);
            out.push(Workload {
                namespace,
                kind: kind.into(),
                name,
                created: created.map(|t| t.0),
                containers: containers_of(t),
                ..Default::default()
            });
        };
    for d in deps {
        add("Deployment", &d.metadata, Some(&d.spec.template));
    }
    for s in stss {
        add("StatefulSet", &s.metadata, Some(&s.spec.template));
    }
    for d in dss {
        add("DaemonSet", &d.metadata, Some(&d.spec.template));
    }
    let controller = |m: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta| {
        m.owner_references.as_ref().and_then(|o| o.iter().find(|o| o.controller == Some(true))).cloned()
    };
    // ReplicaSet → Deployment, by (namespace, name).
    let rs_owner: HashMap<(String, String), String> = rss
        .iter()
        .filter_map(|r| {
            let o = controller(&r.metadata).filter(|o| o.kind == "Deployment")?;
            Some(((meta(&r.metadata).0, meta(&r.metadata).1), o.name))
        })
        .collect();
    let index: HashMap<(String, String, String), usize> =
        out.iter().enumerate().map(|(i, w)| ((w.namespace.clone(), w.kind.clone(), w.name.clone()), i)).collect();
    for p in pods {
        let phase = p.status.as_ref().and_then(|s| s.phase.as_deref()).unwrap_or("");
        if !matches!(phase, "Running" | "Pending") || p.metadata.deletion_timestamp.is_some() {
            continue;
        }
        let (ns, name, _) = meta(&p.metadata);
        let Some(o) = controller(&p.metadata) else { continue };
        let owner = match o.kind.as_str() {
            "ReplicaSet" => rs_owner.get(&(ns.clone(), o.name.clone())).map(|d| ("Deployment".to_string(), d.clone())),
            "StatefulSet" | "DaemonSet" => Some((o.kind.clone(), o.name.clone())),
            _ => None,
        };
        if let Some(i) = owner.and_then(|(k, n)| index.get(&(ns.clone(), k, n))) {
            out[*i].pods.push(name);
        }
    }
    for h in hpas {
        let t = &h.spec.scale_target_ref;
        if !scales_on_cpu(&h) {
            continue;
        }
        let ns = meta(&h.metadata).0;
        if let Some(i) = index.get(&(ns, t.kind.clone(), t.name.clone())) {
            out[*i].hpa_cpu = true;
        }
    }
    out.sort_by(|a, b| (&a.namespace, &a.name, &a.kind).cmp(&(&b.namespace, &b.name, &b.kind)));
    (out, skipped)
}

/// The workloads, and Prometheus's usage over `window` when it answers.
pub async fn load(kube: &Kube, ns: Option<&str>, window: SignedDuration) -> Loaded {
    let ((workloads, skipped), prom) = tokio::join!(workloads(kube, ns), prom_usage(kube, ns, window));
    Loaded { namespace: ns.map(str::to_string), window, workloads, skipped, prom: prom.map_err(|e| format!("{e:#}")) }
}

/// [`load`] then the report: for the web page and MCP, whose [`Sampler`]
/// keeps sampling metrics-server while they ask.
pub async fn run(kube: &Kube, ns: Option<&str>, window: SignedDuration, sampler: &Sampler, prices: &Prices) -> Report {
    let loaded = load(kube, ns, window).await;
    if loaded.uses_metrics_server() {
        // The first request samples at once, so the page has values; the
        // sampling task then waits its interval.
        if sampler.read().samples == 0 {
            sampler.sample_now(kube, ns).await;
        }
        sampler.want(kube, ns);
    }
    loaded.report(sampler, prices)
}

/// A terminal view's state: what was loaded, its sampler (kept across
/// `ctrl-r`), the report shown and the samples it was built from.
#[derive(Default)]
pub struct Live {
    pub loaded: Option<Loaded>,
    pub sampler: Sampler,
    pub report: Option<Report>,
    pub seen: usize,
}

impl Live {
    /// With metrics-server: keep sampling, and the report again when a
    /// sample came in (`Some`).
    pub fn tick(&mut self, kube: &Kube, prices: &Prices) -> Option<&Report> {
        let loaded = self.loaded.as_ref().filter(|l| l.uses_metrics_server())?;
        self.sampler.want(kube, loaded.namespace.as_deref());
        let n = self.sampler.count();
        if n == self.seen {
            return None;
        }
        self.seen = n;
        self.report = Some(loaded.report(&self.sampler, prices));
        self.report.as_ref()
    }
}

// ---------------------------------------------------------------- sampling

#[derive(Default)]
struct Series {
    cpu: std::collections::VecDeque<f64>,
    mem_max: f64,
}

#[derive(Default)]
struct Sampling {
    /// (context, namespace) sampled.
    scope: Option<(String, Option<String>)>,
    /// Bumped when the scope changes; a sampling task of another one stops.
    generation: u64,
    running: bool,
    /// The connection last asked with: one made since (a new login) takes over.
    kube: Option<Kube>,
    asked: Option<Instant>,
    /// The last poll, failed or not, to pace the next.
    tried: Option<Instant>,
    last: Option<Timestamp>,
    /// How long was sampled, without the gaps.
    span: SignedDuration,
    samples: usize,
    series: HashMap<Key, Series>,
    error: Option<String>,
}

impl Sampling {
    fn ingest(&mut self, at: Timestamp, snap: Result<Snapshot, String>) {
        self.tried = Some(Instant::now());
        let snap = match snap {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        self.error = None;
        let since = self.last.replace(at).map(|last| at.duration_since(last));
        self.span += since.filter(|d| (SignedDuration::ZERO..=GAP).contains(d)).unwrap_or_default();
        self.samples += 1;
        for (key, u) in snap.containers {
            let s = self.series.entry(key).or_default();
            s.cpu.push_back(u.cpu);
            if s.cpu.len() > MAX_SAMPLES {
                s.cpu.pop_front();
            }
            s.mem_max = s.mem_max.max(u.mem);
        }
    }
}

/// metrics-server's container usage, sampled.
pub struct Sampled {
    pub usage: HashMap<Key, Used>,
    pub span: SignedDuration,
    pub samples: usize,
    pub error: Option<String>,
}

/// The 95th percentile (nearest rank) of `v`.
pub fn p95(v: impl IntoIterator<Item = f64>) -> Option<f64> {
    let mut v: Vec<f64> = v.into_iter().collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let rank = ((0.95 * v.len() as f64).ceil() as usize).clamp(1, v.len());
    Some(v[rank - 1])
}

/// Samples metrics-server's container usage every 15 s, from the first
/// [`Sampler::want`] until nobody asked for 10 minutes or the sampler is
/// dropped (the terminal view closed). Asking for another context or
/// namespace starts over.
#[derive(Clone, Default)]
pub struct Sampler(Arc<Mutex<Sampling>>);

impl Sampler {
    /// Keep sampling `ns` (None = all) of `kube`'s context.
    pub fn want(&self, kube: &Kube, ns: Option<&str>) {
        let Ok(mut s) = self.0.lock() else { return };
        let scope = Self::scope(&mut s, kube, ns);
        s.asked = Some(Instant::now());
        s.kube = Some(kube.clone());
        if s.running {
            return;
        }
        s.running = true;
        tokio::spawn(sample_loop(Arc::downgrade(&self.0), s.generation, scope.1));
    }

    /// Start over when the context or namespace changed; the scope.
    fn scope(s: &mut Sampling, kube: &Kube, ns: Option<&str>) -> (String, Option<String>) {
        let scope = (kube.context.clone(), ns.map(str::to_string));
        if s.scope.as_ref() != Some(&scope) {
            let generation = s.generation + 1;
            *s = Sampling { scope: Some(scope.clone()), generation, ..Default::default() };
        }
        scope
    }

    /// Take one sample now; a sampling task started after it waits its interval.
    pub async fn sample_now(&self, kube: &Kube, ns: Option<&str>) {
        let Some(generation) = self.0.lock().ok().map(|mut s| {
            Self::scope(&mut s, kube, ns);
            s.generation
        }) else {
            return;
        };
        let snap = metrics::fetch(kube, &pod_scope(ns)).await.map_err(|e| e.to_string());
        if let Ok(mut s) = self.0.lock()
            && s.generation == generation
        {
            s.ingest(Timestamp::now(), snap);
        }
    }

    /// The samples so far: each container's CPU p95 and memory maximum.
    pub fn read(&self) -> Sampled {
        let Ok(s) = self.0.lock() else {
            return Sampled { usage: HashMap::new(), span: SignedDuration::ZERO, samples: 0, error: None };
        };
        let usage = s
            .series
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), Used::both(p95(v.cpu.iter().copied())?, v.mem_max))))
            .collect();
        Sampled { usage, span: s.span, samples: s.samples, error: s.error.clone() }
    }

    /// Whether nobody asked for its samples for [`KEPT`].
    fn old(&self) -> bool {
        self.0.lock().is_ok_and(|s| s.asked.is_some_and(|a| a.elapsed() > KEPT))
    }

    /// Samples taken so far, to know when to rebuild.
    pub fn count(&self) -> usize {
        self.0.lock().map(|s| s.samples + usize::from(s.error.is_some())).unwrap_or(0)
    }
}

/// The samplers of the web and MCP servers, whose clients may ask for several
/// namespaces in turn: one for each context and namespace, as a [`Sampler`]
/// starts over when the namespace changes and none would get its 2 minutes.
#[derive(Default)]
pub struct Samplers(Mutex<Vec<(Scope, Sampler)>>);

/// A context and a namespace (None = all).
type Scope = (String, Option<String>);

/// How many are kept; each asks metrics-server every 15 s until nobody asked
/// for it for 10 minutes. Past it, the one asked for longest ago goes.
const MAX_SAMPLERS: usize = 32;

impl Samplers {
    /// The sampler of `ns` in `kube`'s context; a new one when its samples are
    /// [too old](KEPT).
    pub fn of(&self, kube: &Kube, ns: Option<&str>) -> Sampler {
        let scope = (kube.context.clone(), ns.map(str::to_string));
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Kept in the order they were last asked for.
        let sampler = match all.iter().position(|(s, _)| *s == scope) {
            Some(at) => Some(all.remove(at).1).filter(|s| !s.old()).unwrap_or_default(),
            None => Sampler::default(),
        };
        if all.len() >= MAX_SAMPLERS {
            all.remove(0);
        }
        all.push((scope, sampler.clone()));
        sampler
    }

    /// The server moves from one connection to another. When that is another
    /// context, cluster or user, they all stop: the old one is not to be asked
    /// (or logged in to) any more. Picking the same context again keeps them.
    pub fn moved(&self, from: &Kube, to: &Kube) {
        if (&from.context, &from.cluster, &from.user) != (&to.context, &to.cluster, &to.user) {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }
}

fn pod_scope(ns: Option<&str>) -> PodScope {
    ns.map_or(PodScope::All, |n| PodScope::Namespace(n.to_string()))
}

async fn sample_loop(weak: Weak<Mutex<Sampling>>, generation: u64, ns: Option<String>) {
    let scope = pod_scope(ns.as_deref());
    loop {
        // How long until the next poll is due and the connection for it, or None to stop.
        let due = |weak: &Weak<Mutex<Sampling>>| {
            let arc = weak.upgrade()?;
            let mut s = arc.lock().ok()?;
            if s.generation != generation {
                return None;
            }
            if s.asked.is_none_or(|a| a.elapsed() > IDLE) {
                s.running = false;
                return None;
            }
            let wait = s.tried.map_or(Duration::ZERO, |t| SAMPLE_EVERY.saturating_sub(t.elapsed()));
            Some((wait, s.kube.clone()?))
        };
        let kube = match due(&weak) {
            None => return,
            Some((wait, _)) if !wait.is_zero() => {
                tokio::time::sleep(wait).await;
                continue;
            }
            Some((_, kube)) => kube,
        };
        let snap = metrics::fetch(&kube, &scope).await.map_err(|e| e.to_string());
        {
            let Some(arc) = weak.upgrade() else { return };
            let Ok(mut s) = arc.lock() else { return };
            if s.generation != generation {
                return;
            }
            s.ingest(Timestamp::now(), snap);
        }
    }
}

// ---------------------------------------------------------------- explain

/// ctrl-k: the PromQL queries or the metrics-server request, the lists, and
/// a `kubectl set resources` line for the selected row.
pub fn explain(
    c: &Cmds,
    api: &str,
    ns: Option<&str>,
    window: SignedDuration,
    basis: Option<&Basis>,
    row: Option<&Line>,
) -> Vec<Item> {
    let nsf = ns.map_or(" -A".to_string(), |n| format!(" -n {}", q(n)));
    let mut out = vec![
        note("Computed by podlight; no single kubectl command prints it."),
        note("The workloads (their pod templates' requests and limits), their pods and the HPAs:"),
        c.kubectl(&format!("get deployments,statefulsets,daemonsets{nsf} -o yaml")),
        c.kubectl(&format!("get pods,replicasets{nsf}")),
        c.kubectl(&format!("get hpa{nsf}")),
        note(""),
    ];
    match basis {
        Some(Basis::MetricsServer { .. }) => {
            out.push(note(format!(
                "Usage: metrics-server, every container sampled each {}s while the view is open (CPU p95 and memory maximum of the samples):",
                SAMPLE_EVERY.as_secs()
            )));
            let path = match ns {
                Some(n) => format!("{api}/namespaces/{n}/pods"),
                None => format!("{api}/pods"),
            };
            out.push(c.raw(&path));
            out.push(c.kubectl(&format!("top pods{nsf} --containers")));
        }
        _ => {
            let [cpu, mem] = queries(ns, window);
            out.push(note(
                "Usage: two instant queries to Prometheus (found as H finds it, or PODLIGHT_PROMETHEUS_URL):",
            ));
            out.push(Item::Cmd(cpu.clone()));
            out.push(Item::Cmd(mem.clone()));
            if let Some(Basis::Prometheus { endpoint, .. }) = basis
                && let Some(ep) = endpoint_of(endpoint)
            {
                match &ep {
                    Endpoint::Service { .. } => {
                        out.push(note("Through the API server's service proxy:"));
                        out.push(c.raw(&prom::query_path(&ep, &cpu)));
                    }
                    Endpoint::Url { host, port, .. } => {
                        let at = prom::host_port(host, *port);
                        out.push(Item::Cmd(format!("curl -s 'http://{at}{}'", prom::query_path(&ep, &cpu))));
                    }
                }
            }
        }
    }
    out.push(note(""));
    out.push(note("Suggestion: request = usage × 1.15 rounded up (CPU to 5m/10m, at least 10m; memory to 1Mi/8Mi, at least 16Mi); within 20% is ok. A memory limit below the request or max × 1.3 is raised to max × 1.3. A CPU request is capped at the CPU limit."));
    if let Some(args) = row.and_then(Line::kubectl_args) {
        out.push(note("The selected row's suggestion (enter or R opens the CPU/memory form with it):"));
        out.push(c.kubectl(&args));
    }
    out
}

/// The endpoint back from its [`Endpoint::describe`] text.
fn endpoint_of(s: &str) -> Option<Endpoint> {
    if let Some(rest) = s.strip_prefix("service ") {
        let (ns, rest) = rest.split_once('/')?;
        let (name, port) = rest.rsplit_once(':')?;
        return Some(Endpoint::Service { ns: ns.into(), name: name.into(), port: port.into() });
    }
    prom::parse_url(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: f64 = MI;

    fn cur(cpu: Option<f64>, mem: Option<f64>, lim: Option<f64>) -> Current {
        Current { name: "app".into(), cpu_request: cpu, mem_request: mem, mem_limit: lim, ..Default::default() }
    }

    #[test]
    fn rounding_and_minimums() {
        assert_eq!(round_cpu(1.0), 10.0);
        assert_eq!(round_cpu(11.0), 15.0);
        assert_eq!(round_cpu(95.0), 95.0);
        assert_eq!(round_cpu(96.0), 100.0);
        assert_eq!(round_cpu(101.0), 110.0);
        assert_eq!(round_cpu(250.0), 250.0);
        assert_eq!(round_mem(1.0), 16.0 * MIB);
        assert_eq!(round_mem(20.5 * MIB), 21.0 * MIB);
        assert_eq!(round_mem(127.5 * MIB), 128.0 * MIB);
        assert_eq!(round_mem(129.0 * MIB), 136.0 * MIB);
        assert_eq!(round_mem(512.0 * MIB), 512.0 * MIB);
        // An idle container: the minimums.
        let s = suggest(&cur(Some(500.0), Some(512.0 * MIB), None), Used::both(0.5, 3.0 * MIB));
        assert_eq!(s, Suggestion { cpu_request: Some(10.0), mem_request: Some(16.0 * MIB), mem_limit: None });
        assert_eq!((cpu_quantity(10.0), mem_quantity(16.0 * MIB)), ("10m".into(), "16Mi".into()));
        // 100m × 1.15 = 115m → 120m; 200Mi × 1.15 = 230Mi → 232Mi.
        let s = suggest(&cur(None, None, None), Used::both(100.0, 200.0 * MIB));
        assert_eq!((s.cpu_request, s.mem_request), (Some(120.0), Some(232.0 * MIB)));
    }

    #[test]
    fn ok_band() {
        // Suggestion 120m: 96m..144m is ok.
        let used = Used::both(100.0, 100.0 * MIB);
        for (req, is_ok) in [(144.0, true), (96.0, true), (145.0, false), (95.0, false), (120.0, true)] {
            let s = suggest(&cur(Some(req), Some(115.0 * MIB), None), used);
            assert_eq!(s.cpu_request.is_none(), is_ok, "{req}m");
        }
        // No request: never ok.
        assert_eq!(suggest(&cur(None, None, None), used).cpu_request, Some(120.0));
        assert!(!ok(None, 10.0));
    }

    #[test]
    fn memory_limit() {
        let used = Used::both(10.0, 100.0 * MIB);
        // max × 1.15 = 115Mi; max × 1.3 = 130Mi → 136Mi.
        // No limit: none suggested.
        assert_eq!(suggest(&cur(None, Some(115.0 * MIB), None), used).mem_limit, None);
        // Below max × 1.3: raised.
        assert_eq!(suggest(&cur(None, Some(115.0 * MIB), Some(120.0 * MIB)), used).mem_limit, Some(136.0 * MIB));
        // Below the suggested request: raised, at least to the request.
        let s = suggest(&cur(None, Some(64.0 * MIB), Some(64.0 * MIB)), used);
        assert_eq!((s.mem_request, s.mem_limit), (Some(115.0 * MIB), Some(136.0 * MIB)));
        // A request kept (ok) above max × 1.3: the limit is at least the request.
        let s = suggest(&cur(None, Some(138.0 * MIB), Some(132.0 * MIB)), used);
        assert_eq!((s.mem_request, s.mem_limit), (None, Some(138.0 * MIB)));
        // A higher limit is kept.
        assert_eq!(suggest(&cur(None, Some(115.0 * MIB), Some(1024.0 * MIB)), used).mem_limit, None);
    }

    #[test]
    fn cpu_request_capped_at_the_limit() {
        let mut c = cur(Some(100.0), None, None);
        c.cpu_limit = Some(200.0);
        // 190m × 1.15 → 220m, above the 200m limit: capped there, noted.
        let used = Used::both(190.0, 10.0 * MIB);
        assert_eq!(suggest(&c, used).cpu_request, Some(200.0));
        assert!(at_cpu_limit(&c, used));
        // Below the limit: as usual.
        let used = Used::both(150.0, 10.0 * MIB);
        assert_eq!(suggest(&c, used).cpu_request, Some(180.0));
        assert!(!at_cpu_limit(&c, used));
        // Already requesting its limit: nothing to change, still noted.
        c.cpu_request = Some(200.0);
        let used = Used::both(400.0, 10.0 * MIB);
        assert_eq!(suggest(&c, used).cpu_request, None);
        let mut w = web(&["web-5d9f8c7b6-abcde"]);
        w.containers = vec![c];
        let usage: HashMap<Key, Used> = [(key("web-5d9f8c7b6-abcde"), used)].into();
        let rows = build(&[w], &usage, &Basis::prometheus("x".into(), DEFAULT_WINDOW), &Prices::default());
        assert_eq!(rows[0].notes, ["at its CPU limit: throttled, raise the limit to know its need"]);
        assert_eq!(rows[0].suggestion.cpu_request, None);
    }

    #[test]
    fn joins_by_maximum() {
        let j = join([Used::both(10.0, 50.0), Used::both(30.0, 20.0), Used::both(5.0, 40.0)]);
        assert_eq!(j, Some(Used::both(30.0, 50.0)));
        assert_eq!(join([]), None);
        assert_eq!(p95([1.0, 2.0, 3.0, 100.0]), Some(100.0));
        assert_eq!(p95((1..=100).map(f64::from)), Some(95.0));
        assert_eq!(p95([]), None);
    }

    fn web(pods: &[&str]) -> Workload {
        Workload {
            namespace: "shop".into(),
            kind: "Deployment".into(),
            name: "web".into(),
            created: None,
            containers: vec![cur(Some(500.0), Some(512.0 * MIB), None)],
            pods: pods.iter().map(|p| p.to_string()).collect(),
            hpa_cpu: false,
        }
    }

    fn key(pod: &str) -> Key {
        ("shop".into(), pod.into(), "app".into())
    }

    #[test]
    fn rows_from_pods_by_maximum_and_saving_sign() {
        let prices = Prices::default();
        let w = vec![web(&["web-5d9f8c7b6-abcde", "web-5d9f8c7b6-fghij"])];
        let usage: HashMap<Key, Used> = [
            (key("web-5d9f8c7b6-abcde"), Used::both(20.0, 30.0 * MIB)),
            (key("web-5d9f8c7b6-fghij"), Used::both(40.0, 10.0 * MIB)),
            // A pod of an earlier rollout, gone: matched by its name.
            (key("web-6c4b5f9d8-zzzzz"), Used::both(60.0, 5.0 * MIB)),
            // Another workload's pod.
            (key("web-api-6c4b5f9d8-zzzzz"), Used::both(900.0, 900.0 * MIB)),
        ]
        .into();
        let basis = Basis::prometheus("x".into(), DEFAULT_WINDOW);
        let rows = build(&w, &usage, &basis, &prices);
        assert_eq!(rows.len(), 1);
        let l = &rows[0];
        assert_eq!(l.used, Some(Used::both(60.0, 30.0 * MIB)));
        // 60 × 1.15 = 69 → 70m; 30Mi × 1.15 = 34.5 → 35Mi.
        assert_eq!(l.suggestion.cpu_request, Some(70.0));
        assert_eq!(l.suggestion.mem_request, Some(35.0 * MIB));
        assert_eq!(l.state, State::Change);
        let expect = prices.monthly(430.0, 477.0 * MIB) * 2.0;
        assert!((l.saving - expect).abs() < 1e-9 && l.saving > 0.0);
        // A raise is negative.
        let mut low = web(&["web-5d9f8c7b6-abcde"]);
        low.containers = vec![cur(Some(10.0), Some(16.0 * MIB), None)];
        let usage: HashMap<Key, Used> = [(key("web-5d9f8c7b6-abcde"), Used::both(400.0, 300.0 * MIB))].into();
        let rows = build(&[low], &usage, &basis, &prices);
        assert!(rows[0].saving < 0.0);
        let t = Report {
            namespace: Some("shop".into()),
            basis: basis.clone(),
            rows: rows.clone(),
            skipped: vec![],
            prices: prices.clone(),
        }
        .to_table();
        let cell = |n: &str| t.rows[0].cells[t.columns.iter().position(|c| c.name == n).unwrap()].clone();
        assert!(cell("SAVING").starts_with("-$"), "{}", cell("SAVING"));
        assert_eq!(cell("CPU SUGGEST"), "460m");
        assert_eq!(cell("WINDOW"), "7d");
        assert_eq!(
            rows[0].kubectl_args().unwrap(),
            "set resources deployment/web -n shop -c app --requests=cpu=460m,memory=352Mi"
        );
    }

    #[test]
    fn resources_of_the_whole_pod_get_no_suggestion() {
        let t: PodTemplateSpec = serde_json::from_value(serde_json::json!({ "spec": {
            "resources": { "requests": { "cpu": "2" }, "limits": { "memory": "1Gi" } },
            "containers": [{ "name": "app", "resources": { "requests": { "cpu": "500m" } } }],
        } }))
        .unwrap();
        let mut w = web(&["web-5d9f8c7b6-abcde"]);
        w.containers = containers_of(Some(&t));
        assert!(w.containers[0].pod_cpu && w.containers[0].pod_mem);
        let usage: HashMap<Key, Used> = [(key("web-5d9f8c7b6-abcde"), Used::both(20.0, 30.0 * MIB))].into();
        let basis = Basis::prometheus("x".into(), DEFAULT_WINDOW);
        let report = |w: &Workload| Report {
            namespace: Some("shop".into()),
            basis: basis.clone(),
            rows: build(std::slice::from_ref(w), &usage, &basis, &Prices::default()),
            skipped: vec![],
            prices: Prices::default(),
        };
        let r = report(&w);
        assert_eq!((r.rows[0].state, r.rows[0].suggestion.changes()), (State::WholePod, false));
        assert_eq!(r.rows[0].notes, ["CPU and memory set for the whole pod"]);
        assert!(r.summary().iter().any(|l| l.starts_with("1 left out")), "{:?}", r.summary());
        // Only CPU: memory still gets one.
        w.containers[0].pod_mem = false;
        let r = report(&w);
        assert_eq!((r.rows[0].suggestion.cpu_request, r.rows[0].suggestion.mem_request), (None, Some(35.0 * MIB)));
        let t = r.to_table();
        let cell = |n: &str| t.rows[0].cells[t.columns.iter().position(|c| c.name == n).unwrap()].clone();
        assert_eq!((cell("CPU SUGGEST").as_str(), cell("MEM SUGGEST").as_str()), ("pod", "35Mi"));
    }

    #[test]
    fn order_ok_and_no_data() {
        let prices = Prices::default();
        let mut a = web(&["web-5d9f8c7b6-abcde"]);
        a.containers.push(Current { name: "side".into(), ..cur(Some(10.0), Some(16.0 * MIB), None) });
        a.containers.push(Current { name: "none".into(), ..Default::default() });
        let usage: HashMap<Key, Used> = [
            (key("web-5d9f8c7b6-abcde"), Used::both(1.0, 1.0 * MIB)),
            (("shop".into(), "web-5d9f8c7b6-abcde".into(), "side".into()), Used::both(1.0, 1.0 * MIB)),
        ]
        .into();
        let rows = build(&[a], &usage, &Basis::prometheus("x".into(), DEFAULT_WINDOW), &prices);
        let order: Vec<(&str, State)> = rows.iter().map(|l| (l.container.as_str(), l.state)).collect();
        assert_eq!(order, [("app", State::Change), ("side", State::Ok), ("none", State::NoData)]);
        let t = Report {
            namespace: None,
            basis: Basis::prometheus("x".into(), DEFAULT_WINDOW),
            rows,
            skipped: vec![],
            prices,
        }
        .to_table();
        assert_eq!(t.columns[0].name, "NAMESPACE");
        assert_eq!(t.rows[1].cells[6], "ok");
        assert_eq!(t.rows[2].cells[6], "-");
    }

    #[test]
    fn nothing_before_two_minutes_of_samples() {
        let prices = Prices::default();
        let w = vec![web(&["web-5d9f8c7b6-abcde"])];
        let usage: HashMap<Key, Used> = [(key("web-5d9f8c7b6-abcde"), Used::both(1.0, 1.0 * MIB))].into();
        let early = Basis::metrics_server(SignedDuration::from_secs(105), 8, "none found".into(), None);
        let rows = build(&w, &usage, &early, &prices);
        assert_eq!((rows[0].state, rows[0].suggestion.changes()), (State::Waiting, false));
        assert_eq!(rows[0].window, "~ 1m");
        let later = Basis::metrics_server(SignedDuration::from_secs(240), 17, "none found".into(), None);
        let rows = build(&w, &usage, &later, &prices);
        assert_eq!(rows[0].state, State::Change);
        assert_eq!(rows[0].suggestion.cpu_request, Some(10.0));
        let r = Report { namespace: Some("shop".into()), basis: later, rows, skipped: vec![], prices };
        let t = r.to_table();
        assert_eq!(t.rows[0].cells[5], "~10m");
        assert_eq!(t.rows[0].cells[11], "~ 4m");
        assert!(r.title().contains("better with Prometheus"));
        assert!(r.line(&t.rows[0]).is_some());

        // The sampler: two samples 2 minutes apart.
        let mut s = Sampling::default();
        let snap = |cpu: f64| {
            let mut sn = Snapshot::default();
            sn.containers.insert(key("p"), metrics::Usage { cpu, mem: cpu * MIB });
            Ok(sn)
        };
        let t0 = Timestamp::now();
        s.ingest(t0, snap(5.0));
        s.ingest(t0 + SignedDuration::from_secs(60), Err("boom".into()));
        s.ingest(t0 + SignedDuration::from_secs(120), snap(9.0));
        let sampler = Sampler(Arc::new(Mutex::new(s)));
        let r = sampler.read();
        assert_eq!((r.samples, r.span, r.error), (2, MIN_SAMPLED, None));
        assert_eq!(r.usage[&key("p")], Used::both(9.0, 9.0 * MIB));
        // Asked for again after its sampling had stopped: the time between does not count.
        sampler.0.lock().unwrap().ingest(t0 + SignedDuration::from_mins(17), snap(9.0));
        sampler.0.lock().unwrap().ingest(t0 + SignedDuration::from_mins(18), snap(9.0));
        assert_eq!((sampler.read().samples, sampler.read().span), (4, SignedDuration::from_mins(3)));
        // Nor does a clock that is set back take any away.
        sampler.0.lock().unwrap().ingest(t0 - SignedDuration::from_mins(60), snap(9.0));
        assert_eq!(sampler.read().span, SignedDuration::from_mins(3));
    }

    #[tokio::test]
    async fn clients_that_ask_for_different_namespaces_both_get_their_samples() {
        let mut kube = Kube::offline().unwrap();
        kube.context = "one".into();
        let all = Samplers::default();
        let t0 = Timestamp::now();
        for minute in 0..3 {
            for ns in [Some("shop"), Some("pay"), None] {
                let sampler = all.of(&kube, ns);
                // As `run` does: the sampler starts over only for another scope.
                Sampler::scope(&mut sampler.0.lock().unwrap(), &kube, ns);
                let at = t0 + SignedDuration::from_secs(60 * minute);
                sampler.0.lock().unwrap().ingest(at, Ok(Snapshot::default()));
            }
        }
        for ns in [Some("shop"), Some("pay"), None] {
            let r = all.of(&kube, ns).read();
            assert_eq!((r.samples, r.span), (3, MIN_SAMPLED), "{ns:?}");
        }
        // One that nobody asked for for long starts over.
        let asked = |ago: Duration| Instant::now().checked_sub(ago);
        if let Some(long_ago) = asked(KEPT + Duration::from_secs(1)) {
            all.of(&kube, None).0.lock().unwrap().asked = Some(long_ago);
            assert_eq!(all.of(&kube, None).read().samples, 0);
        }
        all.of(&kube, Some("pay")).0.lock().unwrap().asked = asked(IDLE * 2);
        assert_eq!(all.of(&kube, Some("pay")).read().samples, 3);
        // Another context's namespace of the same name is another one.
        kube.context = "two".into();
        assert_eq!(all.of(&kube, Some("shop")).read().samples, 0);
        // The ones asked for lately stay when there are too many.
        kube.context = "one".into();
        for n in 0..MAX_SAMPLERS - 1 {
            all.of(&kube, Some("shop"));
            all.of(&kube, Some(&format!("ns-{n}")));
        }
        assert_eq!(all.0.lock().unwrap().len(), MAX_SAMPLERS);
        assert_eq!((all.of(&kube, Some("shop")).read().samples, all.of(&kube, Some("pay")).read().samples), (3, 0));
        // Their tasks hold them weakly, so clearing stops the sampling.
        let weak = Arc::downgrade(&all.of(&kube, Some("shop")).0);
        all.moved(&kube, &kube);
        assert!(weak.upgrade().is_some(), "the same context picked again");
        let mut other = kube.clone();
        other.context = "two".into();
        all.moved(&kube, &other);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn window_younger_workload_and_hpa() {
        let mut w = web(&[]);
        let now = Timestamp::now();
        w.created = Some(now - SignedDuration::from_hours(24 * 3 + 1));
        w.hpa_cpu = true;
        let rows =
            build_at(&[w], &HashMap::new(), &Basis::prometheus("x".into(), DEFAULT_WINDOW), &Prices::default(), now);
        assert_eq!(rows[0].window, "3d of 7d");
        assert_eq!(rows[0].notes, ["HPA scales on CPU"]);
        assert_eq!(parse_window("1d").unwrap(), SignedDuration::from_hours(24));
        assert!(parse_window("31d").is_err());
    }

    #[test]
    fn a_resource_not_measured_gets_no_suggestion() {
        // Memory only: no CPU suggestion (not `ok`, not a cut to 10m).
        let c = cur(Some(500.0), Some(512.0 * MIB), Some(512.0 * MIB));
        let s = suggest(&c, Used { cpu: None, mem: Some(100.0 * MIB) });
        assert_eq!(s, Suggestion { cpu_request: None, mem_request: Some(115.0 * MIB), mem_limit: None });
        // CPU only: no memory request nor limit.
        let s = suggest(&c, Used { cpu: Some(100.0), mem: None });
        assert_eq!(s, Suggestion { cpu_request: Some(120.0), mem_request: None, mem_limit: None });
        // Joined: one pod's CPU, another's memory.
        let j = join([Used { cpu: Some(5.0), mem: None }, Used { cpu: None, mem: Some(7.0) }]);
        assert_eq!(j, Some(Used::both(5.0, 7.0)));

        let prices = Prices::default();
        let basis = Basis::prometheus("x".into(), DEFAULT_WINDOW);
        let w = vec![web(&["web-5d9f8c7b6-abcde"])];
        let usage: HashMap<Key, Used> =
            [(key("web-5d9f8c7b6-abcde"), Used { cpu: None, mem: Some(500.0 * MIB) })].into();
        let rows = build(&w, &usage, &basis, &prices);
        // 500Mi × 1.15 → 576Mi: the 512Mi request is within 20%, so ok.
        assert_eq!((rows[0].state, rows[0].suggestion.changes()), (State::Ok, false));
        let r = Report { namespace: Some("shop".into()), basis, rows, skipped: vec![], prices };
        let t = r.to_table();
        let cell = |n: &str| t.rows[0].cells[t.columns.iter().position(|c| c.name == n).unwrap()].clone();
        assert_eq!((cell("CPU P95"), cell("CPU SUGGEST")), ("-".into(), "-".into()));
        assert_eq!(cell("MEM SUGGEST"), "ok");
    }

    #[test]
    fn names_of_controllers_pods() {
        let mut w = web(&[]);
        assert!(w.named("web-5d9f8c7b6-x7k2p") && w.named("web-7-x7k2p"));
        assert!(!w.named("web-api-5d9f8c7b6-x7k2p") && !w.named("web-x7k2p") && !w.named("webx-1-x7k2p"));
        // A Job's pod: `migrate` is no pod-template-hash (a, i, e are never generated).
        assert!(!w.named("web-migrate-k2x9p"));
        // A suffix with a vowel, or a hash over 10 characters.
        assert!(!w.named("web-5d9f8c7b6-abcde") && !w.named("web-5d9f8c7b6bb-x7k2p"));
        w.kind = "StatefulSet".into();
        assert!(w.named("web-0") && w.named("web-12") && !w.named("web-a"));
        w.kind = "DaemonSet".into();
        assert!(w.named("web-x7k2p") && !w.named("web-5d9f8c7b6-x7k2p") && !w.named("web-agent"));

        // Several fit: the longest name wins.
        let prices = Prices::default();
        let mut agent = web(&[]);
        (agent.kind, agent.name) = ("DaemonSet".into(), "web-agent".into());
        let mut bd = web(&[]);
        (bd.kind, bd.name) = ("DaemonSet".into(), "web-bd".into());
        let usage: HashMap<Key, Used> = [
            (key("web-agent-x7k2p"), Used::both(300.0, 300.0 * MIB)),
            (key("web-migrate-k2x9p"), Used::both(900.0, 900.0 * MIB)),
            // Fits Deployment `web` (hash `bd`) and DaemonSet `web-bd`: the longer.
            (key("web-bd-x7k2p"), Used::both(70.0, 70.0 * MIB)),
        ]
        .into();
        let rows = build(&[web(&[]), agent, bd], &usage, &Basis::prometheus("x".into(), DEFAULT_WINDOW), &prices);
        let used = |name: &str| rows.iter().find(|l| l.workload == name).unwrap().used;
        assert_eq!(used("web"), None);
        assert_eq!(used("web-agent"), Some(Used::both(300.0, 300.0 * MIB)));
        assert_eq!(used("web-bd"), Some(Used::both(70.0, 70.0 * MIB)));
    }

    #[test]
    fn prometheus_vectors() {
        // Recorded answers of the two queries (Prometheus 2.x/3.x shape).
        let cpu = r#"{"status":"success","data":{"resultType":"vector","result":[
            {"metric":{"container":"app","namespace":"shop","pod":"web-5d9f8c7b6-abcde"},"value":[1765700000.123,"0.0123"]},
            {"metric":{"container":"app","namespace":"shop","pod":"web-5d9f8c7b6-fghij"},"value":[1765700000.123,"NaN"]}]}}"#;
        let mem = r#"{"status":"success","data":{"resultType":"vector","result":[
            {"metric":{"container":"app","namespace":"shop","pod":"web-5d9f8c7b6-abcde"},"value":[1765700000.123,"52428800"]}]}}"#;
        let (cpu, mem) = (prom::parse_vector(cpu).unwrap(), prom::parse_vector(mem).unwrap());
        assert_eq!(cpu.len(), 1, "NaN left out");
        let u = usage_of(&cpu, &mem);
        let got = u[&key("web-5d9f8c7b6-abcde")];
        assert!((got.cpu.unwrap() - 12.3).abs() < 1e-9 && got.mem == Some(50.0 * MIB));
        // A series of one resource only: the other is not measured.
        let only_mem = usage_of(&[], &mem);
        assert_eq!(only_mem[&key("web-5d9f8c7b6-abcde")], Used { cpu: None, mem: Some(50.0 * MIB) });
        // No series at all: a failure, so metrics-server is used.
        let e = usage_found(&[], &[]).unwrap_err().to_string();
        assert!(e.starts_with("Prometheus has no container_cpu_usage_seconds_total"), "{e}");
        assert_eq!(usage_found(&cpu, &mem).unwrap().len(), 1);
        let matrix = r#"{"status":"success","data":{"resultType":"matrix","result":[]}}"#;
        assert!(prom::parse_vector(matrix).is_err());
        let err = r#"{"status":"error","errorType":"bad_data","error":"invalid parameter"}"#;
        assert_eq!(prom::parse_vector(err).unwrap_err().to_string(), "bad_data: invalid parameter");
        let [c, m] = queries(Some("shop"), DEFAULT_WINDOW);
        assert_eq!(
            c,
            r#"max by (namespace, pod, container) (quantile_over_time(0.95, rate(container_cpu_usage_seconds_total{namespace="shop",container!="",container!="POD"}[5m])[7d:5m]))"#
        );
        assert!(m.contains("max_over_time(container_memory_working_set_bytes{") && m.ends_with("[7d]))"));
        // The window is queried as asked, not as it reads.
        let [c, m] = queries(None, parse_window("60h").unwrap());
        assert!(c.contains("[60h:5m]") && m.ends_with("[60h]))"), "{c} {m}");
        assert!(queries(None, parse_window("90m").unwrap())[1].ends_with("[90m]))"));
        assert_eq!(
            endpoint_of("service monitoring/prom:9090"),
            Some(Endpoint::Service { ns: "monitoring".into(), name: "prom".into(), port: "9090".into() })
        );
    }
}
