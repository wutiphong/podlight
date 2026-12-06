//! Application state, key handling, and background task orchestration.

use std::{
    collections::BTreeSet,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::TableState;
use tokio::{
    sync::{mpsc::UnboundedSender, watch},
    task::AbortHandle,
};

use crate::{
    bench, clipboard,
    config::{self, Config},
    containers,
    cost::{self, CostReport, Prices},
    doctor::{self, Report, Severity},
    events::{self, EventQuery},
    explain::{self, Item, note},
    helm, history,
    k8s::{self, Column, Kube, ListQuery, LogSpec, LogTarget, Resource, Row, TableData},
    manifests,
    metrics::{self, Bounds, MetricKey, Metrics, PodScope, Snapshot},
    prom, pulses, rbac, relations, vulns,
};

const MAX_LOG_LINES: usize = 10_000;
/// Image for ephemeral debug containers, unless PODLIGHT_DEBUG_IMAGE says otherwise.
pub(crate) const DEBUG_IMAGE: &str = "busybox:1.37";
const FLASH_TTL: Duration = Duration::from_secs(5);

/// Results delivered from background tasks to the UI loop.
pub enum Msg {
    Doctor {
        id: u64,
        report: Box<Report>,
    },
    Cost {
        id: u64,
        report: Box<CostReport>,
    },
    Overview {
        id: u64,
        doctor: Box<Report>,
        cost: Box<CostReport>,
    },
    Details {
        key: DetailsKey,
        result: Result<Box<k8s::Details>, String>,
    },
    Discovered(Result<Vec<Resource>, String>),
    Version(String),
    Table {
        id: u64,
        /// The list request this answers ([`TableView::load_seq`]); 0 = no order to keep.
        seq: u64,
        result: Result<TableData, String>,
    },
    Text {
        id: u64,
        result: Result<String, String>,
    },
    LogLines {
        id: u64,
        lines: Vec<String>,
    },
    LogEnd {
        id: u64,
        error: Option<String>,
    },
    PushList(ListQuery),
    /// Open a list showing just this object (e.g. the owner of another).
    JumpTo {
        kind: String,
        ns: Option<String>,
        name: String,
    },
    /// Ask the user for a value, then run `action` with it.
    Prompt {
        prompt: String,
        initial: String,
        action: Action,
    },
    Connected(Result<Kube, String>),
    Flash(Level, String),
    /// A new pulses sample for the view `id`.
    Pulse {
        id: u64,
        sample: pulses::Sample,
    },
    /// Run an interactive command resolved in the background.
    RunExternal(Vec<String>),
    /// Start the port-forwards an object's annotation lists, without a prompt.
    AutoForward {
        ns: String,
        pod: String,
        target: String,
        pairs: String,
    },
    /// Ask before running an interactive command (resolved in the background).
    ConfirmExternal {
        message: String,
        cmd: Vec<String>,
    },
    Metrics(Result<Snapshot, String>),
    /// `:web` started the web UI server (or failed to).
    /// Open the CPU/memory form.
    Resources(Box<ResForm>),
    Web(Result<crate::web::Running, String>),
    Mcp(Result<crate::mcp::Running, String>),
    /// The MCP server answered a call: refresh its view.
    McpCall,
    Bounds {
        id: u64,
        bounds: Bounds,
    },
}

impl Msg {
    /// Messages that ask the user something, act on the cluster, or open a view
    /// of a named object. Coming from a task started before a context switch,
    /// they would apply to the wrong cluster, so `App::spawn` drops them.
    fn acts_on_cluster(&self) -> bool {
        matches!(
            self,
            Msg::Prompt { .. }
                | Msg::Resources(_)
                | Msg::ConfirmExternal { .. }
                | Msg::RunExternal(_)
                | Msg::AutoForward { .. }
                | Msg::PushList(_)
                | Msg::JumpTo { .. }
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

pub struct Flash {
    pub text: String,
    pub level: Level,
    at: Instant,
}

pub enum Source {
    List(ListQuery),
    Containers {
        ns: String,
        pod: String,
    },
    Contexts,
    PortForwards,
    /// Health scan of a namespace (`None` = all namespaces).
    Doctor {
        namespace: Option<String>,
    },
    /// Monthly cost estimate, per workload or per namespace.
    Cost {
        namespace: Option<String>,
        by_namespace: bool,
    },
    /// Helm releases (`None` = all namespaces).
    Helm {
        namespace: Option<String>,
    },
    /// The stored revisions of one Helm release.
    HelmHistory {
        ns: String,
        name: String,
    },
    /// Events, newest first.
    Events(EventQuery),
    /// Role rules, binding subjects, a subject's policies, or who-can.
    Rbac(rbac::Query),
    /// Manifest files in a local directory.
    Dir(std::path::PathBuf),
    /// The activity history, optionally of one kind.
    History(Option<history::Kind>),
    /// The MCP server's call log.
    Mcp,
    /// The MCP tools, to turn on and off in the config file.
    McpTools,
    /// The built-in color themes; moving previews one, enter keeps it.
    Themes,
    /// Pods that use a ConfigMap, Secret, PVC or ServiceAccount.
    UsedBy {
        ns: String,
        kind: String,
        name: String,
    },
}

#[derive(Clone, Copy, PartialEq)]
pub enum SortKey {
    Name,
    Age,
    Cpu,
    Mem,
}

pub struct TableView {
    pub id: u64,
    pub source: Source,
    pub data: TableData,
    pub loaded: bool,
    pub error: Option<String>,
    pub filter: String,
    pub state: TableState,
    pub sort: Option<(SortKey, bool)>,
    pub wide: bool,
    /// Doctor views: the latest scan, and the lowest severity shown.
    pub report: Option<Report>,
    pub min_level: Severity,
    /// Cost views: the latest estimate.
    pub cost: Option<CostReport>,
    /// Rows marked with space for bulk actions, as (namespace, name).
    pub marked: BTreeSet<(Option<String>, String)>,
    /// ctrl-z: show only rows that look unhealthy.
    pub faults: bool,
    /// The label selector before `/-l` replaced it, restored by esc.
    saved_selector: Option<Option<String>>,
    inflight: bool,
    /// Bumped by each list request; an answer carrying an older number is stale.
    load_seq: u64,
    /// When the newest list request was sent, and how long the last one took.
    load_started: Option<Instant>,
    load_took: Duration,
}

impl TableView {
    fn new(id: u64, source: Source) -> Self {
        Self {
            id,
            source,
            data: TableData::default(),
            loaded: false,
            error: None,
            filter: String::new(),
            state: TableState::default().with_selected(0),
            sort: None,
            wide: false,
            report: None,
            min_level: Severity::Info,
            cost: None,
            marked: BTreeSet::new(),
            faults: false,
            saved_selector: None,
            inflight: false,
            load_seq: 0,
            load_started: None,
            load_took: Duration::ZERO,
        }
    }

    /// Whether the 2s tick should reload this list. A list that took long
    /// (thousands of pods, a slow API server) waits several times as long as
    /// it took, so polling never keeps the API server or podlight busy.
    fn poll_due(&self) -> bool {
        let Source::List(_) = self.source else { return true };
        self.load_started.is_none_or(|at| at.elapsed() >= (self.load_took * POLL_LOAD_FACTOR).max(POLL_MIN))
    }

    pub fn title(&self) -> String {
        match &self.source {
            Source::List(q) => {
                let mut name = q.resource.plural.clone();
                if let Some(c) = name.get_mut(0..1) {
                    c.make_ascii_uppercase();
                }
                let ns = if q.resource.namespaced {
                    format!("({})", q.namespace.as_deref().unwrap_or("all"))
                } else {
                    String::new()
                };
                let sel =
                    [&q.label_selector, &q.field_selector].into_iter().flatten().cloned().collect::<Vec<_>>().join(" ");
                if sel.is_empty() { format!("{name}{ns}") } else { format!("{name}{ns} <{sel}>") }
            }
            Source::Containers { ns, pod } => format!("Containers({ns}/{pod})"),
            Source::Contexts => "Contexts".into(),
            Source::PortForwards => "PortForwards".into(),
            Source::History(k) => format!("History({})", k.map(history::Kind::name).unwrap_or("all")),
            Source::Mcp => "MCP calls".into(),
            Source::McpTools => "MCP tools".into(),
            Source::Themes => "Themes".into(),
            Source::Doctor { namespace } => format!("Doctor({})", namespace.as_deref().unwrap_or("all")),
            Source::Cost { namespace, by_namespace } => {
                let by = if *by_namespace { "by namespace" } else { "by workload" };
                format!("Cost({}) {by}", namespace.as_deref().unwrap_or("all"))
            }
            Source::Helm { namespace } => format!("Helm({})", namespace.as_deref().unwrap_or("all")),
            Source::HelmHistory { ns, name } => format!("History({ns}/{name})"),
            Source::UsedBy { ns, kind, name } => format!("UsedBy({kind} {ns}/{name})"),
            Source::Rbac(q) => q.title(),
            Source::Dir(p) => format!("Dir({})", p.display()),
            Source::Events(q) => {
                let mut t = format!("Events({})", q.namespace.as_deref().unwrap_or("all"));
                if let Some((kind, name)) = &q.object {
                    t.push_str(&format!(" <{kind}/{name}>"));
                }
                if q.warnings_only {
                    t.push_str(" warnings");
                }
                t
            }
        }
    }

    pub fn crumb(&self) -> String {
        Self::crumb_of(&self.source)
    }

    fn crumb_of(source: &Source) -> String {
        match source {
            Source::List(q) => q.resource.plural.clone(),
            Source::Containers { .. } => "containers".into(),
            Source::Contexts => "contexts".into(),
            Source::PortForwards => "port-forwards".into(),
            Source::History(_) => "history".into(),
            Source::Mcp => "mcp".into(),
            Source::McpTools => "mcp-tools".into(),
            Source::Themes => "themes".into(),
            Source::Doctor { .. } => "doctor".into(),
            Source::Cost { .. } => "cost".into(),
            Source::Helm { .. } => "helm".into(),
            Source::HelmHistory { .. } => "history".into(),
            Source::UsedBy { .. } => "used-by".into(),
            Source::Events(_) => "events".into(),
            Source::Rbac(_) => "rbac".into(),
            Source::Dir(_) => "dir".into(),
        }
    }

    pub fn visible_columns(&self) -> Vec<usize> {
        (0..self.data.columns.len()).filter(|&i| self.wide || self.data.columns[i].priority == 0).collect()
    }

    /// Indices of rows after filtering and sorting.
    pub fn visible(&self) -> Vec<usize> {
        let filter = RowFilter::parse(&self.filter);
        let mut scores = std::collections::HashMap::new();
        let mut idx: Vec<usize> = (0..self.data.rows.len())
            .filter(|&i| {
                let row = &self.data.rows[i];
                let has = |f: &str| row.cells.iter().any(|c| c.to_lowercase().contains(f));
                match &filter {
                    RowFilter::None | RowFilter::Labels(_) => true,
                    RowFilter::Contains(f) => has(f),
                    RowFilter::Not(f) => !has(f),
                    RowFilter::Fuzzy(f) => fuzzy_score(&row.name, f).map(|sc| scores.insert(i, sc)).is_some(),
                }
            })
            .filter(|&i| !self.faults || is_fault(&self.data.columns, &self.data.rows[i]))
            .filter(|&i| {
                // Doctor rows start with their severity label.
                !matches!(self.source, Source::Doctor { .. })
                    || self.data.rows[i].cells.first().and_then(|c| Severity::from_label(c)) >= Some(self.min_level)
            })
            .collect();
        if let Some((key, desc)) = self.sort {
            let rows = &self.data.rows;
            idx.sort_by(|&a, &b| {
                let o = match key {
                    SortKey::Name => rows[a].name.cmp(&rows[b].name),
                    // Newest first when ascending by age.
                    SortKey::Age => rows[b].created.cmp(&rows[a].created),
                    // Heaviest first.
                    SortKey::Cpu => rows[b].cpu.partial_cmp(&rows[a].cpu).unwrap_or(std::cmp::Ordering::Equal),
                    SortKey::Mem => rows[b].mem.partial_cmp(&rows[a].mem).unwrap_or(std::cmp::Ordering::Equal),
                };
                if desc { o.reverse() } else { o }
            });
        } else if !scores.is_empty() {
            idx.sort_by_key(|i| std::cmp::Reverse(scores.get(i).copied().unwrap_or(0)));
        }
        idx
    }

    pub fn selected(&self) -> Option<&Row> {
        let vis = self.visible();
        self.state.selected().and_then(|i| vis.get(i)).map(|&i| &self.data.rows[i])
    }

    fn select_by_key(&mut self, key: Option<(Option<String>, String)>) {
        let vis = self.visible();
        let pos = key.and_then(|(ns, name)| {
            vis.iter().position(|&i| self.data.rows[i].name == name && self.data.rows[i].namespace == ns)
        });
        let cur = self.state.selected().unwrap_or(0);
        self.state.select(Some(pos.unwrap_or(cur.min(vis.len().saturating_sub(1)))));
    }

    fn move_by(&mut self, delta: isize) {
        let len = self.visible().len();
        if len == 0 {
            return;
        }
        let cur = self.state.selected().unwrap_or(0) as isize;
        self.state.select(Some((cur + delta).clamp(0, len as isize - 1) as usize));
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum TextKind {
    Yaml,
    Describe,
    Logs,
}

pub struct TextView {
    pub id: u64,
    pub title: String,
    pub kind: TextKind,
    pub lines: Vec<String>,
    pub scroll: usize,
    pub follow: bool,
    pub wrap: bool,
    pub search: String,
    pub loading: bool,
    pub ended: Option<String>,
    /// Height of the text area at last render, for paging and clamping.
    pub height: usize,
    /// Logs: what is streamed (kept to restart the stream), and whether to show timestamps.
    pub log: Option<LogSpec>,
    pub timestamps: bool,
    /// Where the text came from, for ctrl-k.
    pub how: Vec<Item>,
    task: Option<AbortHandle>,
}

impl TextView {
    fn new(id: u64, title: String, kind: TextKind) -> Self {
        Self {
            id,
            title,
            kind,
            lines: Vec::new(),
            scroll: 0,
            follow: kind == TextKind::Logs,
            wrap: false,
            search: String::new(),
            loading: true,
            ended: None,
            height: 20,
            log: None,
            timestamps: false,
            task: None,
            how: Vec::new(),
        }
    }

    /// A line as shown: log timestamps are hidden unless toggled on.
    pub fn display<'a>(&self, line: &'a str) -> &'a str {
        if self.kind == TextKind::Logs && !self.timestamps { k8s::strip_timestamp(line) } else { line }
    }

    pub fn max_scroll(&self) -> usize {
        self.lines.len().saturating_sub(self.height)
    }

    fn scroll_by(&mut self, delta: isize) {
        self.follow = false;
        self.scroll = (self.scroll as isize + delta).clamp(0, self.max_scroll() as isize) as usize;
    }

    fn find(&mut self, forward: bool) -> bool {
        if self.search.is_empty() {
            return false;
        }
        let q = self.search.to_lowercase();
        let n = self.lines.len();
        let hit = |i: usize| self.display(&self.lines[i]).to_lowercase().contains(&q);
        let found =
            if forward { (self.scroll + 1..n).find(|&i| hit(i)) } else { (0..self.scroll).rev().find(|&i| hit(i)) };
        if let Some(i) = found {
            self.follow = false;
            self.scroll = i.min(self.max_scroll());
        }
        found.is_some()
    }
}

impl Drop for TextView {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

#[allow(clippy::large_enum_variant)]
pub enum View {
    Table(TableView),
    Text(TextView),
    Metrics(MetricsView),
    Overview(OverviewView),
    Pulses(PulsesView),
    Help,
}

/// Pulses: health counts per kind, sampled every few seconds, with trends.
pub struct PulsesView {
    pub id: u64,
    pub namespace: Option<String>,
    pub history: std::collections::VecDeque<pulses::Sample>,
    /// The selected card (an index into `pulses::KINDS`).
    pub selected: usize,
    inflight: bool,
    /// When the last sample came back and how long it took: a slow sample (a
    /// big cluster) waits several times as long before the next one.
    sampled_at: Option<Instant>,
    started: Option<Instant>,
    took: Duration,
}

/// The object the details pane is about: (kind, namespace, name).
pub type DetailsKey = (String, Option<String>, String);

/// How often the details pane refetches the object it shows.
const DETAILS_REFRESH: Duration = Duration::from_secs(5);

/// The details pane's content for the selected row.
pub struct DetailsPane {
    pub key: DetailsKey,
    pub data: Option<Result<Box<k8s::Details>, String>>,
    fetched: Instant,
    task: Option<AbortHandle>,
}

/// How often the overview rescans on its own.
const OVERVIEW_REFRESH: Duration = Duration::from_secs(60);

/// The home screen: health grade, cost, nodes, and the problems to look at.
pub struct OverviewView {
    pub id: u64,
    /// Scope of the scan; `None` = all namespaces.
    pub namespace: Option<String>,
    pub doctor: Option<Report>,
    pub cost: Option<CostReport>,
    /// Selection in the problem list.
    pub state: TableState,
    pub loaded_at: Option<Instant>,
    inflight: bool,
}

impl OverviewView {
    /// Errors and warnings, worst first.
    pub fn problems(&self) -> Vec<&doctor::Finding> {
        self.doctor.iter().flat_map(|r| &r.findings).filter(|f| f.severity >= Severity::Warn).collect()
    }
}

/// CPU/memory charts for the cluster, a node, or a pod.
pub struct MetricsView {
    pub id: u64,
    pub key: MetricKey,
    pub title: String,
    /// Pod requests/limits, loaded after the view opens.
    pub bounds: Option<Bounds>,
}

impl View {
    pub fn crumb(&self) -> String {
        match self {
            View::Table(t) => t.crumb(),
            View::Text(t) => match t.kind {
                TextKind::Yaml => "yaml".into(),
                TextKind::Describe => "describe".into(),
                TextKind::Logs => "logs".into(),
            },
            View::Metrics(_) => "metrics".into(),
            View::Overview(_) => "overview".into(),
            View::Pulses(_) => "pulses".into(),
            View::Help => "help".into(),
        }
    }
}

/// An object picked for an action: (namespace, name).
pub type Target = (Option<String>, String);

pub enum Action {
    Delete {
        res: Resource,
        targets: Vec<Target>,
    },
    Restart {
        res: Resource,
        targets: Vec<Target>,
    },
    Drain {
        node: String,
    },
    TriggerCronJob {
        ns: String,
        name: String,
    },
    HelmRollback {
        ns: String,
        name: String,
        revision: i64,
    },
    /// `kubectl rollout undo`: a Deployment to its previous revision, or its owner to a ReplicaSet.
    RolloutUndo {
        ns: String,
        deploy: Option<String>,
        rs: Option<String>,
    },
    /// Run an interactive command with the terminal handed over.
    External {
        cmd: Vec<String>,
    },
    /// A config plugin: like External, or in the background.
    Plugin {
        cmd: Vec<String>,
        background: bool,
        name: String,
    },
    /// `kubectl apply -f` a local file.
    Apply {
        path: std::path::PathBuf,
    },
    /// Drop the finalizers of an object stuck in deletion.
    ForceFinalize {
        res: Resource,
        ns: Option<String>,
        name: String,
    },
    HelmUninstall {
        ns: String,
        name: String,
    },
    SuspendCronJob {
        ns: String,
        name: String,
        suspend: bool,
    },
    Scale {
        res: Resource,
        ns: Option<String>,
        name: String,
    },
    /// Prometheus history charts of an object over the range typed in.
    PromChart {
        kind: String,
        ns: String,
        name: String,
    },
    /// An HTTP benchmark against a local port-forward.
    Bench {
        port: u16,
    },
    /// `kubectl cp` between a container and this machine.
    CopyFiles {
        ns: String,
        pod: String,
        container: Option<String>,
    },
    /// A kubeconfig for a ServiceAccount, valid for the hours typed in.
    SaKubeconfig {
        ns: String,
        name: String,
    },
    /// Edit container images (`image`) or resources, from a prompt.
    EditContainers {
        res: Resource,
        ns: Option<String>,
        name: String,
        names: Vec<String>,
        image: bool,
    },
    PortForward {
        ns: String,
        pod: String,
        target: String,
    },
}

/// Kinds `kubectl rollout restart` works on.
pub fn restartable(kind: &str) -> bool {
    matches!(kind, "Deployment" | "StatefulSet" | "DaemonSet")
}

/// "Deployment web" or "3 Deployments".
fn describe_targets(kind: &str, targets: &[Target]) -> String {
    match targets {
        [(_, name)] => format!("{kind} {name}"),
        t => format!("{} {kind}s", t.len()),
    }
}

/// Kinds whose replica count can be changed through the `/scale` subresource.
pub fn scalable(kind: &str) -> bool {
    matches!(kind, "Deployment" | "StatefulSet" | "ReplicaSet" | "ReplicationController")
}

/// Local port to suggest for a remote port: privileged ports are shifted up (80 → 8080).
fn default_local_port(remote: u16) -> u16 {
    if remote < 1024 { remote + 8000 } else { remote }
}

/// An active port-forward; aborting `task` closes its listener and connections.
pub struct PortForward {
    pub ns: String,
    pub target: String,
    pub pod: String,
    pub local: u16,
    pub remote: u16,
    pub started: chrono::DateTime<chrono::Utc>,
    task: AbortHandle,
}

impl Drop for PortForward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[allow(clippy::large_enum_variant)]
pub enum Mode {
    Normal,
    Command(String),
    Filter,
    Confirm {
        message: String,
        action: Action,
        /// When it opened: `enter` is ignored for a moment, so a key typed
        /// ahead (a confirm can open when a background lookup finishes)
        /// does not answer it. `y` always does.
        since: Instant,
    },
    Input {
        prompt: String,
        buf: String,
        action: Action,
    },
    /// The action menu / command palette (ctrl-p).
    Palette {
        query: String,
        selected: usize,
    },
    /// The CPU/memory form (`R`).
    Resources(Box<ResForm>),
}

/// The CPU/memory form: one row per container, four fields each.
pub struct ResForm {
    /// `Deployment default/web`.
    pub target: String,
    pub kind: String,
    pub rows: Vec<containers::ResRow>,
    /// The values as loaded, to show what changed and to reset.
    pub orig: Vec<containers::ResRow>,
    pub row: usize,
    /// 0 CPU request, 1 CPU limit, 2 memory request, 3 memory limit.
    pub col: usize,
    /// The field was just entered: typing replaces its value.
    pub fresh: bool,
    pub action: Action,
}

impl ResForm {
    fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let (rows, last) = (self.rows.len(), self.rows.len().saturating_sub(1));
        let mut moved = true;
        match key.code {
            KeyCode::Up => self.row = self.row.saturating_sub(1),
            KeyCode::Down => self.row = (self.row + 1).min(last),
            KeyCode::Left => self.col = self.col.saturating_sub(1),
            KeyCode::Right => self.col = (self.col + 1).min(3),
            KeyCode::Tab => {
                if self.col == 3 {
                    self.col = 0;
                    self.row = (self.row + 1) % rows.max(1);
                } else {
                    self.col += 1;
                }
            }
            KeyCode::BackTab => {
                if self.col == 0 {
                    self.col = 3;
                    self.row = (self.row + rows.max(1) - 1) % rows.max(1);
                } else {
                    self.col -= 1;
                }
            }
            _ => moved = false,
        }
        if moved {
            self.fresh = true;
            return;
        }
        let (col, cpu) = (self.col, self.col < 2);
        let Some(row) = self.rows.get_mut(self.row) else { return };
        match key.code {
            KeyCode::Char('r') if ctrl => {
                self.rows = self.orig.clone();
                self.fresh = true;
                return;
            }
            KeyCode::Char('+' | ']') => *row.field_mut(col) = containers::step(row.fields()[col], cpu, true),
            KeyCode::Char('-' | '[') => *row.field_mut(col) = containers::step(row.fields()[col], cpu, false),
            KeyCode::Char('=') => {
                let req = row.fields()[col & !1].clone();
                *row.field_mut(col | 1) = req;
            }
            KeyCode::Delete => row.field_mut(col).clear(),
            KeyCode::Backspace => {
                if self.fresh {
                    row.field_mut(col).clear();
                } else {
                    row.field_mut(col).pop();
                }
            }
            KeyCode::Char(c) if !ctrl && (c.is_ascii_digit() || ".mkKMGTPEi".contains(c)) => {
                let f = row.field_mut(col);
                if self.fresh {
                    f.clear();
                }
                f.push(c);
            }
            _ => return,
        }
        self.fresh = false;
    }

    /// Every problem, `container: what`.
    pub fn problems(&self) -> Vec<String> {
        self.rows.iter().flat_map(|r| r.problems().into_iter().map(move |p| format!("{}: {p}", r.name))).collect()
    }

    pub fn changed(&self) -> usize {
        self.rows
            .iter()
            .zip(&self.orig)
            .map(|(a, b)| a.fields().iter().zip(b.fields()).filter(|(x, y)| x.trim() != y.trim()).count())
            .sum()
    }
}

/// One entry of the command palette.
pub struct PaletteItem {
    pub label: String,
    /// The shortcut (or command) that does the same thing, shown so it can be learned.
    pub keys: String,
    pub run: PaletteRun,
}

pub enum PaletteRun {
    /// Replay a key in the current view, so the palette behaves exactly like the shortcut.
    Key(KeyCode, KeyModifiers),
    /// Run a `:` command.
    Command(String),
}

/// Rank `label` against a palette query: substring matches first (earlier is
/// better), then in-order character matches (tighter is better).
/// What the `/` filter text means.
#[derive(Debug, PartialEq)]
enum RowFilter {
    None,
    /// Rows with a cell containing the text (case-insensitive).
    Contains(String),
    /// `!text`: rows with no cell containing it.
    Not(String),
    /// `-f text`: rows whose name has the letters in order, best match first.
    Fuzzy(String),
    /// `-l selector`: a server-side label selector, applied on enter.
    Labels(String),
}

impl RowFilter {
    fn parse(text: &str) -> Self {
        let t = text.trim_start();
        if let Some(sel) = t.strip_prefix("-l ") {
            return RowFilter::Labels(sel.trim().to_string());
        }
        if let Some(f) = t.strip_prefix("-f ") {
            let f = f.trim().to_lowercase();
            return if f.is_empty() { RowFilter::None } else { RowFilter::Fuzzy(f) };
        }
        if let Some(f) = t.strip_prefix('!') {
            let f = f.to_lowercase();
            return if f.is_empty() { RowFilter::None } else { RowFilter::Not(f) };
        }
        if t.is_empty() { RowFilter::None } else { RowFilter::Contains(text.to_lowercase()) }
    }
}

/// Statuses that mean something is wrong, and ones that mean stuck or in progress.
pub const BAD_STATUS: [&str; 10] =
    ["Error", "Crash", "Fail", "BackOff", "Evicted", "OOM", "NotReady", "Unknown", "Lost", "Invalid"];
pub const PENDING_STATUS: [&str; 7] =
    ["Pending", "Creating", "Terminating", "Init", "Waiting", "Released", "Unschedulable"];

/// Does a row look unhealthy? A bad or stuck STATUS, unready containers on a
/// running pod, READY=false, a workload short of replicas, or a doctor finding.
pub fn is_fault(columns: &[Column], row: &Row) -> bool {
    let col = |name: &str| columns.iter().position(|c| c.name == name).and_then(|i| row.cells.get(i));
    if let Some(level) = col("LEVEL") {
        return level != "INFO";
    }
    if col("TYPE").is_some_and(|t| t == "Warning") || col("WARN").is_some_and(|w| !w.is_empty()) {
        return true;
    }
    let status = col("STATUS").or_else(|| col("STATE")).map(String::as_str).unwrap_or("");
    if BAD_STATUS.iter().chain(&PENDING_STATUS).any(|b| status.contains(b)) || status.contains("SchedulingDisabled") {
        return true;
    }
    if ["Completed", "Succeeded", "Terminated"].contains(&status) {
        return false;
    }
    if let Some((a, b)) = col("READY").and_then(|r| r.split_once('/')) {
        return a != b;
    }
    col("READY").is_some_and(|r| r == "false")
}

fn fuzzy_score(label: &str, query: &str) -> Option<i64> {
    let (l, q) = (label.to_lowercase(), query.to_lowercase());
    if q.is_empty() {
        return Some(0);
    }
    if let Some(pos) = l.find(&q) {
        return Some(10_000 - pos as i64);
    }
    let mut chars = l.char_indices();
    let (mut first, mut last) = (None, 0);
    for qc in q.chars() {
        let (i, _) = chars.find(|&(_, c)| c == qc)?;
        first.get_or_insert(i);
        last = i;
    }
    Some(1_000 - (last - first.unwrap_or(0)) as i64)
}

pub struct App {
    pub kube: Kube,
    pub resources: Vec<Resource>,
    pub server_version: String,
    pub views: Vec<View>,
    pub mode: Mode,
    pub flash: Option<Flash>,
    /// Active namespace; `None` means all namespaces.
    pub namespace: Option<String>,
    /// Interactive command to run with the terminal suspended (shell, edit).
    pub external: Option<Vec<String>>,
    pub should_quit: bool,
    pub port_forwards: Vec<PortForward>,
    /// Details pane beside list tables: toggled with `i`; shown only when the
    /// terminal is wide enough, which the renderer reports in `details_visible`.
    pub show_details: bool,
    /// `--readonly`: refuse everything that changes the cluster or runs commands in it.
    pub readonly: bool,
    pub details_visible: bool,
    pub details: Option<DetailsPane>,
    /// The latest doctor scan, used to show findings in the details pane.
    pub last_report: Option<Report>,
    /// Rates used by the cost view.
    pub prices: Prices,
    pub metrics: Metrics,
    metrics_task: Option<AbortHandle>,
    /// Tells the metrics poller which pods are on screen.
    metrics_scope: watch::Sender<PodScope>,
    /// The user's config file and where it is.
    pub config: Config,
    /// How doctor scores combine kinds (`W` in a doctor view switches it).
    pub doctor_weight: doctor::Weighting,
    /// How far the help is scrolled (clamped when drawn).
    pub help_scroll: u16,
    pub config_path: Option<std::path::PathBuf>,
    /// The theme in use when the themes view started previewing others.
    theme_before: Option<&'static str>,
    /// The web UI server, when `--web` or `:web` started it.
    pub web: Option<crate::web::Running>,
    /// Port `:web` asks for (`--port`).
    pub web_port: u16,
    /// The MCP server, while it runs (`:mcp`).
    pub mcp: Option<crate::mcp::Running>,
    /// `--mcp-port`, which wins over the config file's mcp.port.
    pub mcp_port: Option<u16>,
    /// Forwards MCP calls as `Msg::McpCall` while the server runs.
    mcp_watch: Option<tokio::task::AbortHandle>,
    /// What to ask once an interactive command (an editor) exits successfully.
    after_external: Option<(String, Action)>,
    /// Commands that opened views, oldest first, for `[` `]` `-` and up/down at `:`.
    pub history: Vec<String>,
    /// The entry the current view came from.
    hist_pos: usize,
    /// While browsing history at the `:` prompt: the entry shown.
    cmd_hist: Option<usize>,
    tx: UnboundedSender<Msg>,
    /// Bumped when a context switch starts and when it lands. A background
    /// task that would ask or act (a prompt, a jump, a port-forward) is dropped
    /// if this moved while it ran: its answer belongs to the old cluster.
    conn_gen: Arc<AtomicU64>,
    next_id: u64,
}

/// How often pulses resample.
const PULSE_EVERY: Duration = Duration::from_secs(5);

/// Most commands kept in history.
const MAX_HISTORY: usize = 50;

/// Cards per row on the pulses dashboard.
pub const PULSE_COLUMNS: usize = 4;

impl App {
    pub fn new(kube: Kube, tx: UnboundedSender<Msg>, namespace: Option<String>, start: &str) -> Self {
        let mut app = Self {
            namespace,
            kube,
            resources: k8s::builtin_resources(),
            server_version: "n/a".into(),
            views: Vec::new(),
            mode: Mode::Normal,
            flash: None,
            external: None,
            should_quit: false,
            port_forwards: Vec::new(),
            show_details: true,
            web: None,
            web_port: crate::web::DEFAULT_PORT,
            mcp: None,
            mcp_port: None,
            mcp_watch: None,
            readonly: false,
            details_visible: false,
            details: None,
            last_report: None,
            prices: Prices::from_env(),
            metrics: Metrics::default(),
            metrics_task: None,
            metrics_scope: watch::Sender::new(PodScope::None),
            config: Config::default(),
            doctor_weight: doctor::Weighting::Kinds,
            help_scroll: 0,
            after_external: None,
            conn_gen: Arc::new(AtomicU64::new(0)),
            config_path: None,
            theme_before: None,
            history: Vec::new(),
            hist_pos: 0,
            cmd_hist: None,
            tx,
            next_id: 0,
        };
        app.connect_tasks();
        if matches!(start, "overview" | "home") {
            app.open_overview(None);
            app.history.push("overview".into());
        } else {
            let res = app.find_resource(start).unwrap_or_else(|| app.pods());
            app.history.push(res.plural.clone());
            app.set_root_list(res);
        }
        app.sync_metrics_scope();
        app
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn spawn<F>(&self, fut: F) -> AbortHandle
    where
        F: Future<Output = Msg> + Send + 'static,
    {
        let tx = self.tx.clone();
        let (conn_gen, started) = (self.conn_gen.clone(), self.conn_gen.load(Ordering::SeqCst));
        tokio::spawn(async move {
            let msg = fut.await;
            if msg.acts_on_cluster() && conn_gen.load(Ordering::SeqCst) != started {
                return;
            }
            let _ = tx.send(msg);
        })
        .abort_handle()
    }

    fn connect_tasks(&mut self) {
        // Poll metrics-server for as long as this connection is active,
        // re-polling at once when the on-screen pod scope changes.
        let (k, tx) = (self.kube.clone(), self.tx.clone());
        let mut scope_rx = self.metrics_scope.subscribe();
        let (conn_gen, gen_now) = (self.conn_gen.clone(), self.conn_gen.load(Ordering::SeqCst));
        let poller = tokio::spawn(async move {
            loop {
                let scope = scope_rx.borrow_and_update().clone();
                let r = metrics::fetch(&k, &scope).await.map_err(|e| format!("{e:#}"));
                // A sample of the old cluster that lands after a switch is dropped.
                if conn_gen.load(Ordering::SeqCst) != gen_now || tx.send(Msg::Metrics(r)).is_err() {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(metrics::POLL_INTERVAL) => {}
                    changed = scope_rx.changed() => if changed.is_err() { break },
                }
            }
        });
        if let Some(old) = self.metrics_task.replace(poller.abort_handle()) {
            old.abort();
        }
        let k = self.kube.clone();
        self.spawn(async move { Msg::Discovered(k.discover().await.map_err(|e| e.to_string())) });
        let k = self.kube.clone();
        self.spawn(async move { Msg::Version(k.server_version().await.unwrap_or_else(|_| "n/a".into())) });
    }

    /// Copy text to the clipboard and say what was copied.
    fn copy(&mut self, text: String) {
        match clipboard::copy(&text) {
            Ok(()) => {
                let what = if text.contains('\n') {
                    format!("{} lines", text.lines().count())
                } else {
                    text.chars().take(60).collect()
                };
                self.flash(Level::Info, format!("Copied {what}"));
            }
            Err(e) => self.flash(Level::Error, format!("Copy failed: {e}")),
        }
    }

    pub fn flash(&mut self, level: Level, text: impl Into<String>) {
        self.flash = Some(Flash { text: text.into(), level, at: Instant::now() });
    }

    pub fn find_resource(&self, q: &str) -> Option<Resource> {
        self.resources
            .iter()
            .find(|r| r.matches(q))
            .or_else(|| self.resources.iter().find(|r| r.plural.starts_with(&q.to_lowercase())))
            .cloned()
    }

    fn pods(&self) -> Resource {
        self.find_resource("pods").unwrap_or_else(|| k8s::builtin_resources().remove(0))
    }

    // ---------------------------------------------------------------- views

    fn push(&mut self, view: View) {
        self.views.push(view);
        let i = self.views.len() - 1;
        self.load(i);
    }

    fn push_table(&mut self, source: Source) {
        let id = self.id();
        self.push(View::Table(TableView::new(id, source)));
    }

    fn list_query(&self, res: Resource) -> ListQuery {
        ListQuery {
            namespace: if res.namespaced { self.namespace.clone() } else { None },
            resource: res,
            label_selector: None,
            field_selector: None,
        }
    }

    fn set_root_list(&mut self, res: Resource) {
        // The overview stays underneath as home, so esc returns to it.
        let keep = usize::from(matches!(self.views.first(), Some(View::Overview(_))));
        self.views.truncate(keep);
        let q = self.list_query(res);
        self.push_table(Source::List(q));
    }

    /// The plugin bound to `key` for the selected row, if any.
    fn plugin_target(&self, key: &KeyEvent) -> Option<&config::Plugin> {
        let Some(View::Table(t)) = self.views.last() else { return None };
        t.selected()?;
        let (res, scope) = plugin_scope(t);
        self.config.plugin(key, res, &scope)
    }

    fn run_plugin(&mut self, key: &KeyEvent) {
        let Some(plugin) = self.plugin_target(key).cloned() else { return };
        let Some(View::Table(t)) = self.views.last() else { return };
        let Some(row) = t.selected() else { return };
        let (res, _) = plugin_scope(t);
        let mut vars: Vec<(String, String)> =
            t.data.columns.iter().zip(&row.cells).map(|(c, v)| (c.name.replace([' ', '-'], "_"), v.clone())).collect();
        let ns = row.namespace.clone().or_else(|| match &t.source {
            Source::Containers { ns, .. } => Some(ns.clone()),
            _ => self.namespace.clone(),
        });
        let (pod, container) = match &t.source {
            Source::Containers { pod, .. } => (pod.clone(), row.name.clone()),
            _ => (row.name.clone(), String::new()),
        };
        vars.extend([
            ("NAME".into(), row.name.clone()),
            ("NAMESPACE".into(), ns.unwrap_or_default()),
            ("CONTEXT".into(), self.kube.context.clone()),
            ("KIND".into(), res.map(|r| r.kind.clone()).unwrap_or_default()),
            ("RESOURCE".into(), res.map(|r| r.plural.clone()).unwrap_or_default()),
            ("POD".into(), pod),
            ("CONTAINER".into(), container),
        ]);
        let refs: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let cmd = plugin.command_line(&refs);
        if plugin.dangerous && self.denied() {
            return;
        }
        let action = Action::Plugin { cmd, background: plugin.background, name: plugin.name.clone() };
        if plugin.confirm {
            self.mode = Mode::Confirm { message: format!("Run {}?", plugin.name), action, since: Instant::now() };
        } else {
            self.run_action(action);
        }
    }

    /// Open a list showing just `kind/name`.
    fn jump_to(&mut self, kind: String, ns: Option<String>, name: String) {
        match self.find_resource(&kind) {
            Some(resource) => {
                let namespace = if resource.namespaced { ns } else { None };
                let q = ListQuery {
                    resource,
                    namespace,
                    label_selector: None,
                    field_selector: Some(format!("metadata.name={name}")),
                };
                self.push_table(Source::List(q));
            }
            None => self.flash(Level::Warn, format!("{kind} {name} is of a kind this cluster does not list")),
        }
    }

    fn pop(&mut self) {
        if self.views.len() > 1 {
            self.views.pop();
            let i = self.views.len() - 1;
            self.load(i); // refresh the view we return to
        }
    }

    /// Start (or restart) loading data for the view at index `i`.
    fn open_overview(&mut self, namespace: Option<String>) {
        self.views.clear();
        let id = self.id();
        self.push(View::Overview(OverviewView {
            id,
            namespace,
            doctor: None,
            cost: None,
            state: TableState::default().with_selected(Some(0)),
            loaded_at: None,
            inflight: false,
        }));
    }

    fn load(&mut self, i: usize) {
        if let Some(View::Pulses(p)) = self.views.get_mut(i) {
            if p.inflight {
                return;
            }
            p.inflight = true;
            p.started = Some(Instant::now());
            let (id, ns, kube) = (p.id, p.namespace.clone(), self.kube.clone());
            self.spawn(async move { Msg::Pulse { id, sample: pulses::sample(&kube, ns.as_deref()).await } });
            return;
        }
        if let Some(View::Overview(o)) = self.views.get_mut(i) {
            if o.inflight {
                return;
            }
            o.inflight = true;
            let (id, ns, kube, prices) = (o.id, o.namespace.clone(), self.kube.clone(), self.prices.clone());
            let averaged = Some(self.metrics.pod_averages());
            self.spawn(async move {
                let (doctor, cost) =
                    tokio::join!(doctor::run(&kube, ns.as_deref()), cost::run(&kube, ns.as_deref(), prices, averaged));
                Msg::Overview { id, doctor: Box::new(doctor), cost: Box::new(cost) }
            });
            return;
        }
        if matches!(self.views.get(i), Some(View::Table(t)) if matches!(t.source, Source::McpTools)) {
            let data = self.mcp_tools_table();
            if let Some(View::Table(t)) = self.views.get_mut(i) {
                let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
                t.data = data;
                t.loaded = true;
                t.select_by_key(key);
            }
            return;
        }
        if let Some(View::Table(t)) = self.views.get_mut(i)
            && matches!(t.source, Source::Mcp)
        {
            let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
            t.data = crate::mcp::log::table();
            t.loaded = true;
            t.select_by_key(key);
            return;
        }
        if let Some(View::Table(t)) = self.views.get_mut(i)
            && let Source::History(kind) = t.source
        {
            let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
            t.data = history::table(kind);
            t.loaded = true;
            t.select_by_key(key);
            return;
        }
        if let Some(View::Table(t)) = self.views.get(i)
            && matches!(t.source, Source::PortForwards)
        {
            let data = self.port_forward_rows();
            if let Some(View::Table(t)) = self.views.get_mut(i) {
                let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
                t.data = data;
                t.loaded = true;
                t.select_by_key(key);
            }
            return;
        }
        let kube = self.kube.clone();
        let current_ctx = self.kube.context.clone();
        let Some(View::Table(t)) = self.views.get_mut(i) else { return };
        let id = t.id;
        match &t.source {
            Source::List(q) => {
                t.inflight = true;
                t.load_seq += 1;
                t.load_started = Some(Instant::now());
                let seq = t.load_seq;
                let q = q.clone();
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let result = if q.resource.kind == "Pod" && q.resource.group.is_empty() {
                        // Mark pods with recent warning events; a failed event list just skips it.
                        let ns = q.namespace.as_deref();
                        let (table, warnings) = tokio::join!(kube.list_table(&q), events::pod_warnings(&kube, ns));
                        table.map(|mut t| {
                            if let Ok(w) = warnings {
                                events::add_warn_column(&mut t, &w);
                            }
                            t
                        })
                    } else {
                        kube.list_table(&q).await
                    };
                    let _ = tx.send(Msg::Table { id, seq, result: result.map_err(|e| e.to_string()) });
                });
            }
            Source::Containers { ns, pod } => {
                t.inflight = true;
                let (ns, pod) = (ns.clone(), pod.clone());
                let pods = self.pods();
                self.spawn(async move {
                    let result = kube
                        .get_json(&pods, Some(&ns), &pod)
                        .await
                        .map(|v| k8s::container_rows(&v))
                        .map_err(|e| e.to_string());
                    Msg::Table { id, seq: 0, result }
                });
            }
            Source::Contexts => {
                let rows = kube
                    .contexts()
                    .into_iter()
                    .map(|c| Row {
                        cells: vec![
                            if c.name == current_ctx { format!("{}(*)", c.name) } else { c.name.clone() },
                            c.cluster,
                            c.user,
                            c.namespace,
                        ],
                        name: c.name,
                        ..Default::default()
                    })
                    .collect();
                let columns = ["NAME", "CLUSTER", "USER", "NAMESPACE"]
                    .iter()
                    .map(|n| Column { name: n.to_string(), priority: 0 })
                    .collect();
                t.data = TableData { columns, rows };
                t.loaded = true;
                t.select_by_key(Some((None, current_ctx)));
            }
            Source::Themes => {
                let current = crate::theme::current_name();
                let rows = crate::theme::THEMES
                    .iter()
                    .map(|th| Row {
                        cells: vec![
                            if th.name == current { format!("{}(*)", th.name) } else { th.name.to_string() },
                            th.kind.label().to_string(),
                            th.about.to_string(),
                        ],
                        name: th.name.to_string(),
                        ..Default::default()
                    })
                    .collect();
                let columns =
                    ["NAME", "KIND", "ABOUT"].iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect();
                let key = t.selected().map(|r| (None, r.name.clone())).unwrap_or((None, current.to_string()));
                t.data = TableData { columns, rows };
                t.loaded = true;
                t.select_by_key(Some(key));
            }
            Source::PortForwards | Source::History(_) | Source::Mcp | Source::McpTools => {}
            Source::Cost { namespace, .. } => {
                t.inflight = true;
                let (ns, prices, averaged) =
                    (namespace.clone(), self.prices.clone(), Some(self.metrics.pod_averages()));
                self.spawn(async move {
                    Msg::Cost { id, report: Box::new(cost::run(&kube, ns.as_deref(), prices, averaged).await) }
                });
            }
            Source::Doctor { namespace } => {
                t.inflight = true;
                let ns = namespace.clone();
                self.spawn(
                    async move { Msg::Doctor { id, report: Box::new(doctor::run(&kube, ns.as_deref()).await) } },
                );
            }
            Source::Helm { namespace } => {
                t.inflight = true;
                let ns = namespace.clone();
                self.spawn(async move {
                    let result = helm::releases(&kube, ns.as_deref()).await.map(helm::list_table);
                    Msg::Table { id, seq: 0, result: result.map_err(|e| e.to_string()) }
                });
            }
            Source::Dir(path) => {
                t.inflight = true;
                let path = path.clone();
                self.spawn(async move {
                    Msg::Table {
                        id,
                        seq: 0,
                        result: manifests::list_dir(&path).map_err(|e| format!("{}: {e}", path.display())),
                    }
                });
            }
            Source::Rbac(q) => {
                t.inflight = true;
                let q = q.clone();
                self.spawn(async move {
                    let result = rbac::run(&kube, &q).await.map_err(|e| e.to_string());
                    Msg::Table { id, seq: 0, result }
                });
            }
            Source::Events(q) => {
                t.inflight = true;
                let q = q.clone();
                self.spawn(async move {
                    let result = events::list(&kube, &q).await.map_err(|e| e.to_string());
                    Msg::Table { id, seq: 0, result }
                });
            }
            Source::UsedBy { ns, kind, name } => {
                t.inflight = true;
                let (ns, kind, name) = (ns.clone(), kind.clone(), name.clone());
                self.spawn(async move {
                    let result = relations::used_by(&kube, &ns, &kind, &name).await.map_err(|e| e.to_string());
                    Msg::Table { id, seq: 0, result }
                });
            }
            Source::HelmHistory { ns, name } => {
                t.inflight = true;
                let (ns, name) = (ns.clone(), name.clone());
                self.spawn(async move {
                    let result = helm::revisions(&kube, Some(&ns), Some(&name)).await.map(helm::history_table);
                    Msg::Table { id, seq: 0, result: result.map_err(|e| e.to_string()) }
                });
            }
        }
    }

    /// Show a Helm revision's user-supplied values or its rendered manifest.
    fn open_helm_text(&mut self, ns: String, name: String, revision: i64, manifest: bool) {
        let what = if manifest { "Manifest" } else { "Values" };
        let id = self.open_text(format!("{what} {ns}/{name} (revision {revision})"), TextKind::Yaml);
        let how = explain::helm_text(&self.cmds(), &ns, &name, revision, manifest);
        self.set_how(id, how);
        let k = self.kube.clone();
        self.spawn(async move {
            let result = helm::revision(&k, &ns, &name, revision)
                .await
                .map(|r| if manifest { r.manifest } else { r.values_yaml() })
                .map_err(|e| e.to_string());
            Msg::Text { id, result }
        });
    }

    fn port_forward_rows(&self) -> TableData {
        let columns = ["NAMESPACE", "TARGET", "POD", "LOCAL", "REMOTE", "AGE"]
            .iter()
            .map(|n| Column { name: n.to_string(), priority: 0 })
            .collect();
        let rows = self
            .port_forwards
            .iter()
            .map(|pf| Row {
                name: pf.local.to_string(),
                cells: vec![
                    pf.ns.clone(),
                    pf.target.clone(),
                    pf.pod.clone(),
                    format!("127.0.0.1:{}", pf.local),
                    pf.remote.to_string(),
                    k8s::age_string(pf.started),
                ],
                ..Default::default()
            })
            .collect();
        TableData { columns, rows }
    }

    fn open_text(&mut self, title: String, kind: TextKind) -> u64 {
        let id = self.id();
        self.views.push(View::Text(TextView::new(id, title, kind)));
        id
    }

    fn open_yaml(&mut self, res: Resource, ns: Option<String>, name: String) {
        let id = self.open_text(format!("YAML {}/{}", res.kind, name), TextKind::Yaml);
        let how = explain::yaml(&self.cmds(), &res, ns.as_deref(), &name);
        self.set_how(id, how);
        let k = self.kube.clone();
        self.spawn(async move {
            let result = k.get_yaml(&res, ns.as_deref(), &name).await.map_err(|e| e.to_string());
            Msg::Text { id, result }
        });
    }

    fn open_describe(&mut self, res: Resource, ns: Option<String>, name: String) {
        let id = self.open_text(format!("Describe {}/{}", res.kind, name), TextKind::Describe);
        let how = explain::describe(&self.cmds(), &res, ns.as_deref(), &name);
        self.set_how(id, how);
        let k = self.kube.clone();
        self.spawn(async move {
            let result = k.describe(&res, ns.as_deref(), &name).await.map_err(|e| e.to_string());
            Msg::Text { id, result }
        });
    }

    fn open_logs(&mut self, spec: LogSpec) {
        let id = self.open_text(spec.title(), TextKind::Logs);
        let how = explain::logs(&self.cmds(), &spec);
        self.set_how(id, how);
        self.start_logs(id, spec);
    }

    /// Start (or restart) the log stream of text view `id`.
    fn start_logs(&mut self, id: u64, spec: LogSpec) {
        let k = self.kube.clone();
        let tx = self.tx.clone();
        let s = spec.clone();
        let handle = self.spawn(async move {
            let r = k.stream_logs(&s, |lines| tx.send(Msg::LogLines { id, lines }).is_ok()).await;
            Msg::LogEnd { id, error: r.err().map(|e| e.to_string()) }
        });
        if let Some(t) = self.find_text(id) {
            if let Some(old) = t.task.replace(handle) {
                old.abort();
            }
            t.log = Some(spec);
            t.lines.clear();
            t.scroll = 0;
            t.follow = true;
            t.loading = true;
            t.ended = None;
        }
    }

    /// Write the text view's lines to a file and say where.
    fn save_text(&mut self) {
        let Some(View::Text(t)) = self.views.last() else { return };
        let ext = match t.kind {
            TextKind::Logs => "log",
            TextKind::Yaml => "yaml",
            TextKind::Describe => "txt",
        };
        let mut body = t.lines.join("\n");
        body.push('\n');
        let n = t.lines.len();
        match dump_file(&t.title, ext, &body) {
            Ok(path) => self.flash(Level::Info, format!("Saved {n} lines to {}", path.display())),
            Err(e) => self.flash(Level::Error, format!("Saving: {e}")),
        }
    }

    fn switch_context(&mut self, name: String) {
        self.conn_gen.fetch_add(1, Ordering::SeqCst);
        self.flash(Level::Info, format!("Switching to context {name}..."));
        self.spawn(async move { Msg::Connected(Kube::connect(Some(name)).await.map_err(|e| e.to_string())) });
    }

    // ------------------------------------------------------------- messages

    fn find_table(&mut self, id: u64) -> Option<&mut TableView> {
        self.views.iter_mut().find_map(|v| match v {
            View::Table(t) if t.id == id => Some(t),
            _ => None,
        })
    }

    fn find_text(&mut self, id: u64) -> Option<&mut TextView> {
        self.views.iter_mut().find_map(|v| match v {
            View::Text(t) if t.id == id => Some(t),
            _ => None,
        })
    }

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Discovered(Ok(list)) => self.resources = list,
            Msg::Discovered(Err(e)) => self.flash(Level::Error, format!("Discovery failed: {e}")),
            Msg::Version(v) => self.server_version = v,
            Msg::Web(Ok(running)) => {
                let _ = open_url(&running.url);
                self.flash(Level::Info, format!("Web UI: {} (:web stop to stop it)", running.url));
                self.web = Some(running);
            }
            Msg::Web(Err(e)) => self.flash(Level::Error, format!("Web UI failed to start: {e}")),
            Msg::Mcp(Ok(running)) => {
                let ro = if running.readonly() { " read-only" } else { "" };
                self.flash(Level::Info, format!("MCP server{ro}: {} (i: how to connect, :mcp stop)", running.url));
                self.set_mcp(running);
                self.open_mcp_view();
            }
            Msg::McpCall => {
                let i = self.views.len() - 1;
                if matches!(self.views.last(), Some(View::Table(t)) if matches!(t.source, Source::Mcp)) {
                    self.load(i);
                }
            }
            Msg::Mcp(Err(e)) => self.flash(Level::Error, format!("MCP server failed to start: {e}")),
            Msg::Table { id, seq, mut result } => {
                let res = self.views.iter().find_map(|v| match v {
                    View::Table(TableView { id: vid, source: Source::List(q), .. }) if *vid == id => {
                        Some(q.resource.clone())
                    }
                    _ => None,
                });
                if let (Some(res), Ok(data)) = (res, result.as_mut()) {
                    add_metric_columns(&self.metrics, &res.kind, data);
                    self.config.apply_columns(&res, data);
                }
                if let Some(t) = self.find_table(id) {
                    // An answer to an older request (the selector or scope changed
                    // while it ran) would overwrite the newer one: drop it.
                    if seq != 0 && seq != t.load_seq {
                        return;
                    }
                    if seq != 0
                        && let Some(at) = t.load_started
                    {
                        t.load_took = at.elapsed();
                    }
                    t.inflight = false;
                    t.loaded = true;
                    match result {
                        Ok(data) => {
                            let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
                            t.marked.retain(|m| data.rows.iter().any(|r| r.namespace == m.0 && r.name == m.1));
                            t.data = data;
                            t.error = None;
                            t.select_by_key(key);
                        }
                        Err(e) => t.error = Some(e),
                    }
                }
            }
            Msg::Text { id, result } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    match result {
                        Ok(s) => t.lines = s.lines().map(str::to_string).collect(),
                        Err(e) => t.ended = Some(e),
                    }
                }
            }
            Msg::LogLines { id, lines } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    k8s::merge_log_lines(&mut t.lines, lines);
                    if t.lines.len() > MAX_LOG_LINES {
                        let drop = t.lines.len() - MAX_LOG_LINES;
                        t.lines.drain(..drop);
                        t.scroll = t.scroll.saturating_sub(drop);
                    }
                }
            }
            Msg::LogEnd { id, error } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    t.ended = Some(error.unwrap_or_else(|| "stream closed".into()));
                }
            }
            Msg::PushList(q) => self.push_table(Source::List(q)),
            Msg::JumpTo { kind, ns, name } => self.jump_to(kind, ns, name),
            Msg::Resources(form) => {
                if !self.denied() && matches!(self.mode, Mode::Normal) {
                    self.mode = Mode::Resources(form);
                }
            }
            Msg::Prompt { prompt, initial, action } => {
                // Don't clobber something the user is typing or confirming.
                if matches!(
                    action,
                    Action::Scale { .. }
                        | Action::EditContainers { .. }
                        | Action::SaKubeconfig { .. }
                        | Action::CopyFiles { .. }
                ) && self.denied()
                {
                    return;
                }
                if matches!(self.mode, Mode::Normal) {
                    self.mode = Mode::Input { prompt, buf: initial, action };
                }
            }
            Msg::Connected(Ok(kube)) => {
                self.conn_gen.fetch_add(1, Ordering::SeqCst);
                // A question asked about the old cluster must not be answered
                // against the new one: its action names only namespace/name.
                let pending = matches!(self.mode, Mode::Confirm { .. } | Mode::Input { .. } | Mode::Resources(_));
                if pending {
                    self.mode = Mode::Normal;
                }
                self.after_external = None;
                let cancelled = if pending { " (pending action cancelled)" } else { "" };
                self.flash(Level::Info, format!("Switched to context {}{cancelled}", kube.context));
                // The MCP server and the web UI keep their own connections
                // (each switches its own), so say which cluster they still show.
                let mut stays = Vec::new();
                if let Some(m) = &self.mcp
                    && m.context != kube.context
                {
                    stays.push(format!("the MCP server stays on {}", m.context));
                }
                if let Some(c) = self.web.as_ref().and_then(|w| w.context())
                    && c != kube.context
                {
                    stays.push(format!("the web UI stays on {c}"));
                }
                if !stays.is_empty() {
                    self.flash(
                        Level::Info,
                        format!("Switched to context {}{cancelled}; {}", kube.context, stays.join(", ")),
                    );
                }
                self.namespace = Some(kube.default_ns.clone());
                self.kube = kube;
                self.server_version = "n/a".into();
                self.metrics = Metrics::default();
                // Nothing read from the old cluster stays on screen: the details
                // pane, the last doctor report, and the overview underneath (a
                // new id, so a scan still running for the old one is dropped).
                self.details = None;
                self.last_report = None;
                let id = self.id();
                let ns = self.namespace.clone();
                if let Some(View::Overview(o)) = self.views.first_mut() {
                    *o = OverviewView {
                        id,
                        namespace: o.namespace.as_ref().and(ns),
                        doctor: None,
                        cost: None,
                        state: TableState::default().with_selected(Some(0)),
                        loaded_at: None,
                        inflight: false,
                    };
                }
                self.connect_tasks();
                let pods = self.pods();
                self.set_root_list(pods);
            }
            Msg::Connected(Err(e)) => self.flash(Level::Error, e),
            Msg::Flash(level, text) => self.flash(level, text),
            Msg::AutoForward { ns, pod, target, pairs } => self.forward_all(ns, pod, target, &pairs),
            Msg::RunExternal(cmd) => {
                if matches!(self.mode, Mode::Normal) {
                    self.external = Some(cmd);
                }
            }
            Msg::ConfirmExternal { message, cmd } => {
                if matches!(self.mode, Mode::Normal) {
                    self.confirm(message, Action::External { cmd });
                }
            }
            Msg::Metrics(r) => {
                self.metrics.ingest(r);
                // Refill CPU/MEM columns now rather than at the next table refresh.
                let i = self.views.len() - 1;
                if let Some(View::Table(t)) = self.views.get(i)
                    && !t.inflight
                    && matches!(&t.source, Source::List(q) if q.resource.kind == "Pod")
                {
                    self.load(i);
                }
            }
            Msg::Pulse { id, sample } => {
                if let Some(View::Pulses(p)) =
                    self.views.iter_mut().find(|v| matches!(v, View::Pulses(p) if p.id == id))
                {
                    p.inflight = false;
                    p.sampled_at = Some(Instant::now());
                    p.took = p.started.map(|s| s.elapsed()).unwrap_or_default();
                    p.history.push_back(sample);
                    while p.history.len() > pulses::HISTORY {
                        p.history.pop_front();
                    }
                }
            }
            Msg::Overview { id, doctor, cost } => {
                if let Some(View::Overview(o)) =
                    self.views.iter_mut().find(|v| matches!(v, View::Overview(o) if o.id == id))
                {
                    o.inflight = false;
                    o.loaded_at = Some(Instant::now());
                    let mut doctor = doctor;
                    doctor.weigh(self.doctor_weight);
                    self.last_report = Some((*doctor).clone());
                    o.doctor = Some(*doctor);
                    o.cost = Some(*cost);
                    let n = o.problems().len();
                    if o.state.selected().is_none_or(|s| s >= n) {
                        o.state.select(Some(0));
                    }
                }
            }
            Msg::Details { key, result } => {
                if let Some(d) = self.details.as_mut().filter(|d| d.key == key) {
                    d.data = Some(result);
                    d.fetched = Instant::now();
                    d.task = None;
                }
            }
            Msg::Cost { id, report } => {
                if let Some(t) = self.find_table(id) {
                    let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
                    t.inflight = false;
                    t.loaded = true;
                    let by_ns = matches!(t.source, Source::Cost { by_namespace: true, .. });
                    t.data = report.to_table(by_ns);
                    t.error = None;
                    t.cost = Some(*report);
                    t.select_by_key(key);
                }
            }
            Msg::Doctor { id, mut report } => {
                report.weigh(self.doctor_weight);
                self.last_report = Some((*report).clone());
                if let Some(t) = self.find_table(id) {
                    let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
                    t.inflight = false;
                    t.loaded = true;
                    t.data = report.to_table();
                    t.error = None;
                    t.report = Some(*report);
                    t.select_by_key(key);
                    let r = t.report.as_ref().unwrap();
                    let msg = format!(
                        "Scan done: grade {} ({:.0}%), {} errors, {} warnings",
                        r.grade,
                        r.score,
                        r.count(Severity::Error),
                        r.count(Severity::Warn)
                    );
                    self.flash(Level::Info, msg);
                }
            }
            Msg::Bounds { id, bounds } => {
                for v in &mut self.views {
                    if let View::Metrics(m) = v
                        && m.id == id
                    {
                        m.bounds = Some(bounds);
                    }
                }
            }
        }
    }

    /// Periodic refresh of the visible table.
    pub fn tick(&mut self) {
        if self.flash.as_ref().is_some_and(|f| f.at.elapsed() > FLASH_TTL) {
            self.flash = None;
        }
        let i = self.views.len() - 1;
        if let Some(View::Overview(o)) = self.views.get(i)
            && o.loaded_at.is_some_and(|t| t.elapsed() > OVERVIEW_REFRESH)
        {
            self.load(i);
        }
        if let Some(View::Pulses(p)) = self.views.get(i)
            && p.sampled_at.is_some_and(|t| t.elapsed() >= PULSE_EVERY.max(p.took * POLL_LOAD_FACTOR))
        {
            self.load(i);
        }
        if let Some(View::Table(t)) = self.views.get(i)
            && !t.inflight
            && t.poll_due()
            && !matches!(
                t.source,
                Source::Contexts
                    | Source::Themes
                    | Source::Doctor { .. }
                    | Source::Cost { .. }
                    | Source::Helm { .. }
                    | Source::HelmHistory { .. }
                    | Source::Rbac(_)
            )
        {
            self.load(i);
        }
    }

    // ------------------------------------------------------------------ keys

    pub fn on_key(&mut self, key: KeyEvent) {
        let before = self.read_signature();
        self.on_key_inner(key);
        self.note_read(before);
        self.preview_theme();
    }

    /// While the themes view is on top, show the selected theme; once it is
    /// left without `enter`, go back to the theme it was opened with.
    fn preview_theme(&mut self) {
        let selected = match self.views.last() {
            Some(View::Table(t)) if matches!(t.source, Source::Themes) => t.selected().map(|r| r.name.clone()),
            _ => None,
        };
        match selected.as_deref().and_then(crate::theme::find) {
            Some(th) => {
                self.theme_before.get_or_insert(crate::theme::current_name());
                if let Ok(p) = self.config.palette_of(th) {
                    crate::theme::set(th.name, p);
                }
            }
            None => {
                if let Some(name) = self.theme_before.take()
                    && let Some(th) = crate::theme::find(name)
                    && let Ok(p) = self.config.palette_of(th)
                {
                    crate::theme::set(th.name, p);
                }
            }
        }
    }

    /// Use a theme and save it as `theme:` in the config file.
    fn use_theme(&mut self, name: &str) {
        let Some(th) = crate::theme::find(name) else {
            return self.flash(Level::Error, format!("No theme {name:?}; themes: {}", crate::theme::names()));
        };
        let p = self.config.palette_of(th).unwrap_or(th.palette);
        crate::theme::set(th.name, p);
        self.theme_before = None;
        let saved = match &self.config_path {
            Some(path) => match crate::config::save_theme(path, th.name) {
                Ok(cfg) => {
                    self.config = cfg;
                    format!(", saved to {}", path.display())
                }
                Err(e) => format!(" for now; not saved: {e:#}"),
            },
            None => " for now (no config file path: set PODLIGHT_CONFIG or HOME)".into(),
        };
        self.flash(Level::Info, format!("Theme {}{saved}", th.name));
        if let Some(i) =
            self.views.iter().rposition(|v| matches!(v, View::Table(t) if matches!(t.source, Source::Themes)))
        {
            self.load(i);
            // Keep the cursor on the theme in use, or the preview that follows
            // this key would put back the row it was on.
            if let Some(View::Table(t)) = self.views.get_mut(i) {
                t.select_by_key(Some((None, th.name.to_string())));
            }
        }
    }

    fn on_key_inner(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.should_quit = true;
            return;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Command(input) => self.on_command_key(key, input),
            Mode::Filter => self.on_filter_key(key),
            Mode::Confirm { message, action, since } => match key.code {
                KeyCode::Char('y') => self.run_action(action),
                KeyCode::Enter if since.elapsed() >= CONFIRM_SETTLE => self.run_action(action),
                KeyCode::Char('n') | KeyCode::Esc => {}
                _ => self.mode = Mode::Confirm { message, action, since },
            },
            Mode::Resources(mut form) => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => {
                    let problems = form.problems();
                    if let Some(p) = problems.first() {
                        self.flash(Level::Error, format!("Not applied: {p}"));
                        self.mode = Mode::Resources(form);
                    } else if form.changed() == 0 {
                        self.flash(Level::Info, "Nothing changed");
                    } else {
                        let text = containers::rows_text(&form.rows);
                        self.run_input(form.action, &text);
                    }
                }
                _ => {
                    form.on_key(key);
                    self.mode = Mode::Resources(form);
                }
            },
            Mode::Input { prompt, mut buf, action } => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => self.run_input(action, buf.trim()),
                code => {
                    match code {
                        KeyCode::Backspace => {
                            buf.pop();
                        }
                        KeyCode::Char(c) => buf.push(c),
                        _ => {}
                    }
                    self.mode = Mode::Input { prompt, buf, action };
                }
            },
            Mode::Palette { mut query, mut selected } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let n = self.palette_items(&query).len();
                match key.code {
                    KeyCode::Esc => return,
                    KeyCode::Enter => {
                        if let Some(item) = self.palette_items(&query).into_iter().nth(selected) {
                            self.run_palette(item.run);
                        }
                        return;
                    }
                    KeyCode::Down | KeyCode::Tab => selected = (selected + 1).min(n.saturating_sub(1)),
                    KeyCode::Char('n' | 'j') if ctrl => selected = (selected + 1).min(n.saturating_sub(1)),
                    KeyCode::Up | KeyCode::BackTab => selected = selected.saturating_sub(1),
                    KeyCode::Char('p' | 'k') if ctrl => selected = selected.saturating_sub(1),
                    KeyCode::Backspace => {
                        query.pop();
                        selected = 0;
                    }
                    KeyCode::Char(c) if !ctrl => {
                        query.push(c);
                        selected = 0;
                    }
                    _ => {}
                }
                self.mode = Mode::Palette { query, selected };
            }
            Mode::Normal => self.on_normal_key(key),
        }
    }

    /// Palette entries matching `query`: actions for the current view first, then commands.
    pub fn palette_items(&self, query: &str) -> Vec<PaletteItem> {
        let mut items: Vec<PaletteItem> = self
            .context_actions()
            .into_iter()
            .map(|(code, mods, keys, label)| PaletteItem { label, keys: keys.into(), run: PaletteRun::Key(code, mods) })
            .collect();
        if let Some(View::Table(t)) = self.views.last()
            && t.selected().is_some()
        {
            let (res, scope) = plugin_scope(t);
            for p in self.config.plugins_for(res, &scope) {
                if let Ok((code, mods)) = config::parse_key(&p.key) {
                    items.push(PaletteItem {
                        label: format!("Plugin: {}", p.name),
                        keys: p.key.clone(),
                        run: PaletteRun::Key(code, mods),
                    });
                }
            }
        }
        let cmd = |label: &str, cmd: &str| PaletteItem {
            label: label.into(),
            keys: format!(":{cmd}"),
            run: PaletteRun::Command(cmd.into()),
        };
        items.extend([
            cmd("How this view gets its data (kubectl equivalent)", "kubectl"),
            cmd("History: everything read, written and typed", "history"),
            cmd("History: writes only", "history write"),
            cmd("Overview: cluster health at a glance", "overview"),
            cmd("Doctor: scan this namespace for problems", "doctor"),
            cmd("Doctor: scan all namespaces", "doctor all"),
            cmd("Cost: monthly estimate for this namespace", "cost"),
            cmd("Cost: monthly estimate by namespace", "cost all"),
            cmd("Helm releases in this namespace", "helm"),
            cmd("Helm releases in all namespaces", "helm all"),
            cmd("Cluster CPU/MEM charts", "top"),
            cmd("Contexts: list and switch", "ctx"),
            cmd("Themes: preview and pick a color theme", "theme"),
            cmd("Port-forwards: list and stop", "pf"),
            cmd("Web UI: open it in the browser", "web"),
            cmd("Web UI: stop its server", "web stop"),
            cmd("MCP server: start it for AI agents, and show its calls", "mcp"),
            cmd("MCP server: start it read-only", "mcp ro"),
            cmd("MCP server: stop it", "mcp stop"),
            cmd("MCP tools: turn tools on or off, and read-only (config file)", "mcp tools"),
            cmd("Help", "help"),
            cmd("Quit", "quit"),
        ]);
        let mut res: Vec<&Resource> = self.resources.iter().collect();
        // One entry per kind (the first discovered group wins), listed by plural name.
        res.sort_by(|a, b| a.kind.cmp(&b.kind));
        res.dedup_by(|a, b| a.kind == b.kind);
        res.sort_by(|a, b| a.plural.cmp(&b.plural));
        for r in res {
            let short = r.short_names.first().cloned().unwrap_or_else(|| r.plural.clone());
            items.push(cmd(&format!("Open {}", r.plural), &short));
        }
        if query.is_empty() {
            return items;
        }
        let mut scored: Vec<(i64, usize, PaletteItem)> = items
            .into_iter()
            .enumerate()
            .filter_map(|(i, it)| fuzzy_score(&it.label, query).map(|s| (s, i, it)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, _, it)| it).collect()
    }

    fn run_palette(&mut self, run: PaletteRun) {
        match run {
            PaletteRun::Key(code, mods) => self.on_normal_key(KeyEvent::new(code, mods)),
            PaletteRun::Command(c) => self.exec_command(&c),
        }
    }

    /// What can be done in the current view, as (key, modifiers, key label, description).
    /// Mirrors the key handlers, so the palette never offers something a key would refuse.
    fn context_actions(&self) -> Vec<(KeyCode, KeyModifiers, &'static str, String)> {
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        let k = |c: char, keys: &'static str, d: &str| (KeyCode::Char(c), none, keys, d.to_string());
        let mut a = Vec::new();
        match self.views.last() {
            Some(View::Table(t)) => {
                let sel = t.selected().map(|r| r.name.clone()).unwrap_or_default();
                match &t.source {
                    Source::List(q) => {
                        let kind = q.resource.kind.as_str();
                        if t.selected().is_some() {
                            let enter = match kind {
                                "Namespace" | "Node" => "Show pods of",
                                "Pod" => "Show containers of",
                                k if k8s::has_pod_selector(k) => "Show pods of",
                                _ => "Show YAML of",
                            };
                            a.push((KeyCode::Enter, none, "enter", format!("{enter} {kind} {sel}")));
                            a.push(k('d', "d", &format!("Describe {kind} {sel}")));
                            a.push(k('y', "y", &format!("YAML of {kind} {sel}")));
                            a.push(k('e', "e", &format!("Edit {kind} {sel}")));
                            if kind == "Pod" {
                                a.push(k('l', "l", "Logs"));
                                a.push(k('p', "p", "Previous logs"));
                                a.push(k('a', "a", "Logs of every container"));
                                a.push(k('s', "s", "Shell into the pod"));
                                a.push(k('T', "T", "Attach to the main process"));
                                a.push((KeyCode::Char('t'), ctrl, "ctrl-t", "Copy files to or from the pod".into()));
                                a.push(k('D', "D", "Debug: add an ephemeral debug container"));
                                a.push(k('F', "F", "Port-forward"));
                                a.push(k('m', "m", "CPU/MEM charts"));
                            } else if k8s::has_pod_selector(kind) {
                                a.push(k('l', "l", &format!("Logs of every pod of {sel}")));
                                a.push(k('p', "p", "Previous logs of every pod"));
                            }
                            if kind == "Service" {
                                a.push(k('F', "F", "Port-forward"));
                            }
                            if scalable(kind) {
                                a.push(k('s', "s", &format!("Scale {sel}")));
                            }
                            if containers::editable(kind) {
                                a.push(k('I', "I", "Set container image"));
                                a.push(k('V', "V", "Scan images for vulnerabilities"));
                                a.push(k('R', "R", "Resize container CPU / memory"));
                            }
                            if prom::queries(kind, "", "").is_some() {
                                a.push(k('H', "H", "History charts from Prometheus"));
                            }
                            if restartable(kind) {
                                a.push(k('r', "r", &format!("Restart {sel} (rollout)")));
                            }
                            match kind {
                                "Deployment" => a.push(k('u', "u", "Roll back to the previous revision")),
                                "ReplicaSet" => a.push(k('u', "u", "Roll the Deployment back to this ReplicaSet")),
                                _ => {}
                            }
                            match kind {
                                "Node" => {
                                    a.push(k('m', "m", "CPU/MEM charts"));
                                    a.push(k('s', "s", "Root shell on the node (privileged pod)"));
                                    a.push(k('c', "c", "Cordon (stop scheduling)"));
                                    a.push(k('u', "u", "Uncordon"));
                                    a.push(k('n', "n", "Drain (cordon and evict pods)"));
                                }
                                "CronJob" => {
                                    a.push(k('t', "t", "Run the CronJob now"));
                                    a.push(k('s', "s", "Suspend or resume the schedule"));
                                }
                                "Secret" => a.push(k('x', "x", "Show decoded values")),
                                _ => {}
                            }
                            a.push(k('o', "o", "Jump to the owner"));
                            a.push(k('E', "E", &format!("Events of {sel}")));
                            a.push((KeyCode::Char('x'), ctrl, "ctrl-x", "Force finalize (remove finalizers)".into()));
                            if kind == "ServiceAccount" {
                                a.push(k('K', "K", "Write a kubeconfig for this ServiceAccount"));
                            }
                            a.push(k('Y', "Y", &format!("Copy the name {sel}")));
                            if q.resource.namespaced {
                                a.push((KeyCode::Char('y'), ctrl, "ctrl-y", "Copy namespace/name".into()));
                            }
                            if relations::xrayable(kind) {
                                a.push(k('X', "X", "Xray: tree of pods, containers, configs, services"));
                            }
                            if relations::has_users(kind) {
                                a.push(k('U', "U", "Pods that use it"));
                            }
                            a.push(k(' ', "space", "Mark or unmark the row"));
                            if q.resource.can("delete") {
                                let what = if t.marked.is_empty() {
                                    format!("{kind} {sel}")
                                } else {
                                    format!("{} marked rows", t.marked.len())
                                };
                                a.push((KeyCode::Char('d'), ctrl, "ctrl-d", format!("Delete {what}")));
                            }
                        }
                        a.push(k('i', "i", "Show or hide the details pane"));
                        a.push(k('0', "0", "Show all namespaces"));
                        a.push(k('w', "w", "Toggle wide columns"));
                        a.push(k('N', "N", "Sort by name"));
                        a.push(k('A', "A", "Sort by age"));
                        if matches!(kind, "Pod" | "Node") {
                            a.push(k('C', "C", "Sort by CPU"));
                            a.push(k('M', "M", "Sort by memory"));
                        }
                    }
                    Source::Containers { .. } if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", format!("Logs of {sel}")));
                        a.push(k('p', "p", "Previous logs"));
                        a.push(k('a', "a", "Logs of every container"));
                        a.push(k('s', "s", &format!("Shell into {sel}")));
                        a.push(k('T', "T", &format!("Attach to {sel}")));
                        a.push((KeyCode::Char('t'), ctrl, "ctrl-t", "Copy files to or from the container".into()));
                        a.push(k('D', "D", &format!("Debug {sel} with an ephemeral container")));
                        a.push(k('F', "F", "Port-forward"));
                        a.push(k('d', "d", "Describe the pod"));
                        a.push(k('y', "y", "YAML of the pod"));
                    }
                    Source::Contexts if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", format!("Switch to {sel}")));
                    }
                    Source::Themes if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", format!("Use the {sel} theme and save it")));
                    }
                    Source::PortForwards if t.selected().is_some() => {
                        a.push((KeyCode::Char('d'), ctrl, "ctrl-d", "Stop this port-forward".into()));
                    }
                    Source::McpTools => {
                        if t.selected().is_some() {
                            a.push((KeyCode::Enter, none, "enter", "Turn this tool on or off".into()));
                        }
                        a.push(k('r', "r", "Read-only on or off (mcp.readonly)"));
                        a.push(k('W', "W", "Every write tool off, or back on"));
                        a.push(k('a', "a", "Every tool on"));
                    }
                    Source::Mcp => {
                        a.push(k('t', "t", "Turn tools on or off, and read-only"));
                        a.push(k('i', "i", "How to connect an agent (URL, token, config)"));
                        a.push(k('c', "c", "Copy the claude mcp add command"));
                        if t.selected().is_some() {
                            a.push((KeyCode::Enter, none, "enter", "The call in full: arguments and answer".into()));
                        }
                    }
                    Source::History(_) => {
                        a.push((KeyCode::Char('t'), none, "t", "Show all / reads / writes / commands".into()));
                        if t.selected().is_some() {
                            a.push((KeyCode::Enter, none, "enter", "The full request or command".into()));
                        }
                    }
                    Source::Helm { .. } if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", format!("History of {sel}")));
                        a.push(k('v', "v", "User-supplied values"));
                        a.push(k('m', "m", "Rendered manifest"));
                        a.push(k('r', "r", "Roll back to the previous revision (helm)"));
                        a.push((KeyCode::Char('d'), ctrl, "ctrl-d", format!("Uninstall {sel} (helm)")));
                    }
                    Source::Dir(_) if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", "Open the directory or show the file".into()));
                        a.push(k('a', "a", "Apply the file to the cluster"));
                        a.push(k('d', "d", "Diff the file against the cluster"));
                        a.push(k('e', "e", "Edit the file, then offer to apply it"));
                    }
                    Source::Rbac(q) if t.selected().is_some() => {
                        let what = match q {
                            rbac::Query::Binding { .. } => "Open the role's rules or the subject's policies",
                            rbac::Query::Policies { .. } => "Open the role's rules",
                            rbac::Query::WhoCan { .. } => "Everything this subject may do",
                            rbac::Query::Rules { .. } => "",
                        };
                        if !what.is_empty() {
                            a.push((KeyCode::Enter, none, "enter", what.into()));
                        }
                    }
                    Source::Events(_) if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", "Go to the object".into()));
                        a.push(k('W', "W", "Toggle warnings only"));
                    }
                    Source::UsedBy { .. } if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", format!("Containers of {sel}")));
                        a.push(k('l', "l", "Logs"));
                        a.push(k('d', "d", "Describe the pod"));
                        a.push(k('y', "y", "YAML of the pod"));
                    }
                    Source::HelmHistory { .. } if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", format!("Values of revision {sel}")));
                        a.push(k('m', "m", "Rendered manifest"));
                        a.push(k('r', "r", &format!("Roll back to revision {sel} (helm)")));
                    }
                    Source::Doctor { .. } => {
                        if t.selected().is_some() {
                            a.push((KeyCode::Enter, none, "enter", format!("Describe {sel}")));
                            a.push(k('y', "y", &format!("YAML of {sel}")));
                        }
                        a.push(k('v', "v", "Change the lowest level shown"));
                        a.push(k('W', "W", "Score by kind or by object"));
                    }
                    Source::Cost { by_namespace, .. } => {
                        if t.selected().is_some() {
                            let open = if *by_namespace { "Break down" } else { "Describe" };
                            a.push((KeyCode::Enter, none, "enter", format!("{open} {sel}")));
                        }
                        a.push(k('b', "b", "Group by namespace or workload"));
                        a.push(k('C', "C", "Sort by cost"));
                        a.push(k('M', "M", "Sort by idle cost"));
                    }
                    _ => {}
                }
                a.push((KeyCode::Char('/'), none, "/", "Filter rows".into()));
                a.push((KeyCode::Char('r'), ctrl, "ctrl-r", "Refresh now".into()));
            }
            Some(View::Overview(o)) => {
                if let Some(f) = o.problems().get(o.state.selected().unwrap_or(0)) {
                    a.push((KeyCode::Enter, none, "enter", format!("Describe {} {}", f.kind, f.name)));
                    a.push(k('y', "y", &format!("YAML of {} {}", f.kind, f.name)));
                }
                a.push(k('D', "D", "Full doctor report"));
                a.push(k('$', "$", "Full cost report"));
                a.push((KeyCode::Char('r'), ctrl, "ctrl-r", "Rescan now".into()));
            }
            Some(View::Text(t)) => {
                a.push((KeyCode::Char('/'), none, "/", "Search".into()));
                a.push(k('w', "w", "Wrap lines"));
                if t.kind == TextKind::Logs {
                    a.push(k('f', "f", "Follow new lines"));
                    a.push(k('t', "t", "Show or hide timestamps"));
                    a.push(k('0', "0", "Last 500 lines"));
                    for (c, d) in [
                        ('1', "1 minute"),
                        ('2', "5 minutes"),
                        ('3', "15 minutes"),
                        ('4', "30 minutes"),
                        ('5', "1 hour"),
                    ] {
                        a.push((
                            KeyCode::Char(c),
                            none,
                            ["1", "2", "3", "4", "5"][(c as u8 - b'1') as usize],
                            format!("Logs from the last {d}"),
                        ));
                    }
                }
                a.push((KeyCode::Char('s'), ctrl, "ctrl-s", "Save to a file".into()));
            }
            _ => {}
        }
        if self.views.len() > 1 {
            a.push((KeyCode::Esc, none, "esc", "Go back".into()));
        }
        a
    }

    pub fn command_suggestion(&self, input: &str) -> Option<String> {
        // `:theme <prefix>` completes a theme's name.
        if let Some((cmd, prefix)) = input.split_once(' ')
            && matches!(cmd, "theme" | "themes")
            && !prefix.contains(' ')
        {
            return crate::theme::THEMES
                .iter()
                .map(|t| t.name)
                .find(|n| n.starts_with(prefix) && *n != prefix)
                .map(|n| format!("{cmd} {n}"));
        }
        if input.is_empty() || input.contains(' ') {
            return None;
        }
        let builtins = [
            "ctx",
            "contexts",
            "cost",
            "doctor",
            "events",
            "dir",
            "new",
            "helm",
            "who-can",
            "overview",
            "pf",
            "portforwards",
            "top",
            "pulses",
            "warnings",
            "help",
            "quit",
            // Added later, so they come after the ones a prefix found before
            // (`:h` stays helm, `:t` top, `:w` who-can).
            "theme",
            "themes",
            "history",
            "web",
            "mcp",
            "kubectl",
        ];
        builtins
            .iter()
            .map(|s| s.to_string())
            .chain(self.config.aliases.keys().cloned())
            .chain(
                self.resources
                    .iter()
                    .flat_map(|r| std::iter::once(r.plural.clone()).chain(r.short_names.iter().cloned())),
            )
            .find(|c| c.starts_with(input) && c != input)
    }

    fn on_command_key(&mut self, key: KeyEvent, mut input: String) {
        match key.code {
            KeyCode::Esc => return self.cmd_hist = None,
            KeyCode::Enter => {
                self.cmd_hist = None;
                return self.exec_command(input.trim());
            }
            KeyCode::Up | KeyCode::Down if !self.history.is_empty() => {
                let last = self.history.len() - 1;
                let next = match (self.cmd_hist, key.code == KeyCode::Up) {
                    (None, true) => Some(last),
                    (None, false) => None,
                    (Some(i), true) => Some(i.saturating_sub(1)),
                    (Some(i), false) => (i < last).then_some(i + 1),
                };
                self.cmd_hist = next;
                input = next.map(|i| self.history[i].clone()).unwrap_or_default();
            }
            KeyCode::Tab | KeyCode::Right => {
                if let Some(s) = self.command_suggestion(&input) {
                    input = s;
                }
            }
            KeyCode::Backspace => {
                if input.pop().is_none() {
                    return;
                }
            }
            KeyCode::Char(c) => input.push(c),
            _ => {}
        }
        self.mode = Mode::Command(input);
    }

    /// Run a `:` command and remember it, so `[` `]` `-` can go back to it.
    fn exec_command(&mut self, input: &str) {
        let input = input.split_whitespace().collect::<Vec<_>>().join(" ");
        if !input.is_empty() {
            let (cmd, rest) = input.split_once(' ').unwrap_or((&input, ""));
            history::add(
                &self.kube.context,
                history::Kind::Command,
                &format!(":{cmd}"),
                rest,
                &format!(":{input}"),
                "ok",
            );
        }
        if self.run_command(&input) {
            self.record(input);
        }
    }

    /// Re-weigh every doctor report on screen.
    pub fn set_doctor_weight(&mut self, w: doctor::Weighting) {
        self.doctor_weight = w;
        for v in &mut self.views {
            match v {
                View::Table(t) => t.report.iter_mut().for_each(|r| r.weigh(w)),
                View::Overview(o) => o.doctor.iter_mut().for_each(|r| r.weigh(w)),
                _ => {}
            }
        }
        if let Some(r) = &mut self.last_report {
            r.weigh(w);
        }
        if let Some(View::Table(t)) = self.views.last()
            && let Some(r) = &t.report
        {
            let msg = format!("Score {}: grade {} ({:.0}%)", w.label(), r.grade, r.score);
            self.flash(Level::Info, msg);
        }
    }

    /// Command builder for the current context.
    fn cmds(&self) -> explain::Cmds<'_> {
        explain::Cmds { context: &self.kube.context }
    }

    fn set_how(&mut self, id: u64, how: Vec<Item>) {
        if let Some(t) = self.find_text(id) {
            t.how = how;
        }
    }

    /// ctrl-k: how the view on screen got its data, as kubectl commands.
    fn explain(&mut self) {
        let Some((title, items)) = self.explain_items() else { return };
        let id = self.open_text(format!("How: {title}"), TextKind::Describe);
        self.on_msg(Msg::Text { id, result: Ok(explain::render(&title, &items)) });
    }

    /// The view on top, as (title, the kubectl command that reads it).
    fn read_signature(&self) -> Option<(usize, String, String)> {
        let (title, items) = self.explain_items()?;
        let cmd = items.into_iter().find_map(|i| if let Item::Cmd(c) = i { Some(c) } else { None })?;
        Some((self.views.len(), title, cmd))
    }

    /// Record a read when a key or command put a new view on top.
    fn note_read(&mut self, before: Option<(usize, String, String)>) {
        let Some((len, title, cmd)) = self.read_signature() else { return };
        if before.is_some_and(|(l, _, c)| len < l || c == cmd) {
            return;
        }
        let words: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
        let verb = history::classify_command(&words).map(|c| c.1).unwrap_or_else(|| "get".into());
        history::add(&self.kube.context, history::Kind::Read, &verb, &title, &cmd, "ok");
    }

    fn explain_items(&self) -> Option<(String, Vec<Item>)> {
        let c = self.cmds();
        let ns_of = |ns: &Option<String>| ns.as_deref().map(str::to_string);
        let (title, items): (String, Vec<Item>) = match self.views.last() {
            Some(View::Table(t)) => {
                let columns: Vec<String> = t.data.columns.iter().map(|c| c.name.clone()).collect();
                let row = t.selected();
                let mut items = match &t.source {
                    Source::List(q) => {
                        let mut items = explain::list(&c, q, &columns);
                        if let Some(r) = row {
                            let ns = r.namespace.clone().or(q.namespace.clone());
                            items.push(note(""));
                            items.extend(explain::object(&c, &q.resource, ns.as_deref(), &r.name));
                        }
                        items
                    }
                    Source::Containers { ns, pod } => vec![
                        note("Containers come from the pod's spec and status; CPU/MEM from metrics-server:"),
                        c.kubectl(&format!(
                            "get pod {} -n {} -o jsonpath={}",
                            explain::q(pod),
                            explain::q(ns),
                            explain::q(r#"{range .status.containerStatuses[*]}{.name}{"\t"}{.image}{"\t"}{.ready}{"\t"}{.restartCount}{"\n"}{end}"#)
                        )),
                        c.kubectl(&format!("top pod {} -n {} --containers", explain::q(pod), explain::q(ns))),
                    ],
                    Source::Contexts => vec![note("Contexts are read from your kubeconfig:"), Item::Cmd("kubectl config get-contexts".into())],
                    Source::PortForwards => {
                        let mut items = vec![note("Forwards run inside podlight. Each one is the same as:")];
                        for r in &t.data.rows {
                            let cell = |i: usize| r.cells.get(i).cloned().unwrap_or_default();
                            items.push(c.kubectl(&format!("port-forward -n {} pod/{} {}:{}", cell(0), cell(2), cell(3), cell(4))));
                        }
                        items
                    }
                    Source::Doctor { namespace } => explain::scans(&c, namespace.as_deref(), "The doctor report"),
                    Source::Cost { namespace, .. } => explain::scans(&c, namespace.as_deref(), "Cost"),
                    Source::Helm { namespace } => explain::helm_list(&c, namespace.as_deref()),
                    Source::HelmHistory { ns, name } => explain::helm_history(&c, ns, name),
                    Source::Events(q) => explain::events(&c, q),
                    Source::Rbac(q) => explain::rbac(&c, q),
                    Source::Dir(path) => {
                        let mut items = vec![note("A local directory; each file's objects are read from the YAML:"), Item::Cmd(format!("ls {}", explain::q(&path.display().to_string())))];
                        if let Some(r) = row.filter(|r| r.cells.get(1).is_some_and(|c| c != "dir")) {
                            items.push(c.kubectl(&format!("diff -f {}", explain::q(&r.name))));
                            items.push(c.kubectl(&format!("apply -f {}", explain::q(&r.name))));
                        }
                        items
                    }
                    Source::Themes => {
                        let path = self.config_path.as_ref().map(|p| p.display().to_string());
                        vec![note(format!(
                            "Themes are built into podlight; no request is sent and there is no kubectl equivalent. Enter saves the choice as `theme:` in {}.",
                            path.as_deref().unwrap_or("the config file (no path: set PODLIGHT_CONFIG or HOME)")
                        ))]
                    }
                    Source::McpTools => {
                        let path = self.config_path.as_ref().map(|p| p.display().to_string());
                        let mut v = vec![note(format!(
                            "Read from and saved to the mcp section of podlight's config file, {}. No kubectl equivalent: these are podlight's own tools for AI agents.",
                            path.as_deref().unwrap_or("(no path: set PODLIGHT_CONFIG or HOME)")
                        ))];
                        v.push(note("The section as it is now:"));
                        let section = self.mcp_settings().ok().map(|c| crate::config::replace_mcp_section("", &c));
                        v.push(Item::Cmd(section.filter(|s| !s.is_empty()).unwrap_or_else(|| "mcp: {}   # every tool on".into())));
                        v.push(note("Every tool, and whether it reads or writes:"));
                        v.push(Item::Cmd("podlight mcp --list".into()));
                        v
                    }
                    Source::Mcp => {
                        let mut v = vec![note(match crate::mcp::log::file() {
                            Some(p) => format!("Read from podlight's MCP call log, {}.", p.display()),
                            None => "Kept in memory only (PODLIGHT_MCP_LOG=off).".into(),
                        })];
                        if let Some(m) = &self.mcp {
                            v.push(note("Connect Claude Code:"));
                            v.push(Item::Cmd(m.claude_command()));
                            v.push(note("Or call it by hand:"));
                            v.push(Item::Cmd(format!(
                                "curl -s {} -H 'Authorization: Bearer {}' -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' -d '{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}}'",
                                m.url, m.token
                            )));
                        }
                        v
                    }
                    Source::History(_) => vec![note(match history::file() {
                        Some(p) => format!("Read from podlight's own history file, {}.", p.display()),
                        None => "Kept in memory only (PODLIGHT_HISTORY=off).".into(),
                    })],
                    Source::UsedBy { ns, kind, name } => vec![
                        note(format!("podlight reads every pod in {ns} and keeps those whose spec references {kind} {name}:")),
                        c.kubectl(&format!("get pods -n {} -o yaml", explain::q(ns))),
                    ],
                };
                if t.faults || !t.filter.is_empty() {
                    items.push(note(""));
                    items.push(note("The filter (/ or ctrl-z) runs inside podlight, on the rows above."));
                }
                (t.title(), items)
            }
            Some(View::Text(t)) if !t.how.is_empty() => (t.title.clone(), t.how.clone()),
            Some(View::Text(t)) => (
                t.title.clone(),
                vec![note(
                    "Put together by podlight from several API calls or local work; no single kubectl command prints it.",
                )],
            ),
            Some(View::Metrics(m)) => {
                let (cmd, path) = match &m.key {
                    MetricKey::Cluster => ("top nodes".to_string(), "/apis/metrics.k8s.io/v1beta1/nodes".to_string()),
                    MetricKey::Node(n) => {
                        (format!("top node {}", explain::q(n)), format!("/apis/metrics.k8s.io/v1beta1/nodes/{n}"))
                    }
                    MetricKey::Pod(ns, p) => (
                        format!("top pod {} -n {} --containers", explain::q(p), explain::q(ns)),
                        format!("/apis/metrics.k8s.io/v1beta1/namespaces/{ns}/pods/{p}"),
                    ),
                };
                let items = vec![
                    note("metrics-server, polled every 5 seconds; the history is kept by podlight since it started."),
                    c.kubectl(&cmd),
                    c.raw(&path),
                ];
                (m.title.clone(), items)
            }
            Some(View::Overview(o)) => {
                ("Overview".into(), explain::scans(&c, ns_of(&o.namespace).as_deref(), "The overview"))
            }
            Some(View::Pulses(p)) => ("Pulses".into(), explain::scans(&c, ns_of(&p.namespace).as_deref(), "Pulses")),
            Some(View::Help) | None => return None,
        };
        Some((title, items))
    }

    /// Called when an interactive command has exited.
    pub fn external_done(&mut self, ok: bool) {
        if let Some((message, action)) = self.after_external.take()
            && ok
        {
            self.confirm(message, action);
        }
    }

    /// The editor for local files: $VISUAL, $EDITOR, else vi.
    fn editor() -> String {
        std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into())
    }

    /// Edit `path` in the editor; when it exits cleanly, offer to apply it.
    fn edit_then_apply(&mut self, path: std::path::PathBuf) {
        // The editor may be "code -w": split its words.
        let mut cmd: Vec<String> = Self::editor().split_whitespace().map(String::from).collect();
        cmd.push(path.display().to_string());
        self.after_external = Some((format!("Apply {}?", path.display()), Action::Apply { path }));
        self.external = Some(cmd);
    }

    fn record(&mut self, cmd: String) {
        if self.history.get(self.hist_pos) == Some(&cmd) {
            return;
        }
        self.history.truncate(self.hist_pos + 1);
        self.history.push(cmd);
        if self.history.len() > MAX_HISTORY {
            self.history.remove(0);
        }
        self.hist_pos = self.history.len() - 1;
    }

    /// `[` / `]`: step through history without changing it.
    fn history_step(&mut self, back: bool) {
        let pos = if back { self.hist_pos.checked_sub(1) } else { Some(self.hist_pos + 1) };
        match pos.and_then(|p| self.history.get(p).cloned().map(|c| (p, c))) {
            Some((p, cmd)) => {
                self.hist_pos = p;
                self.run_command(&cmd);
            }
            None => self.flash(Level::Info, if back { "No earlier command" } else { "No later command" }),
        }
    }

    /// `-`: back to the previous command, recorded, so pressing it again flips back.
    fn history_toggle(&mut self) {
        match self.hist_pos.checked_sub(1).and_then(|p| self.history.get(p)).cloned() {
            Some(cmd) => self.exec_command(&cmd),
            None => self.flash(Level::Info, "No previous command"),
        }
    }

    /// Run a command; true when it opened a view worth remembering.
    fn run_command(&mut self, input: &str) -> bool {
        // An alias expands once, so an alias naming itself cannot loop.
        let expanded = self.config.expand_alias(input);
        let input = expanded.as_deref().unwrap_or(input);
        let mut parts = input.split_whitespace();
        let Some(cmd) = parts.next() else { return false };
        let arg = parts.next();
        if matches!(cmd, "who-can" | "whocan" | "can") {
            let (Some(verb), Some(resource)) = (arg, parts.next()) else {
                self.flash(Level::Error, "Usage: :who-can VERB RESOURCE [namespace|all], e.g. :who-can delete pods");
                return false;
            };
            let ns = match parts.next() {
                Some("all" | "-A" | "*") => None,
                Some(ns) => Some(ns.to_string()),
                None => self.namespace.clone(),
            };
            self.views.truncate(1);
            let q = rbac::Query::WhoCan { verb: verb.into(), resource: resource.into(), ns };
            self.push_table(Source::Rbac(q));
            return true;
        }
        match cmd {
            "q" | "q!" | "quit" | "exit" => {
                self.should_quit = true;
                return false;
            }
            "theme" | "themes" => match arg {
                Some(name) => self.use_theme(name),
                None => self.push_table(Source::Themes),
            },
            "ctx" | "context" | "contexts" => match arg {
                Some(name) => self.switch_context(name.to_string()),
                None => {
                    self.views.truncate(1);
                    self.push_table(Source::Contexts);
                }
            },
            "overview" | "home" | "o" => {
                let namespace = match arg {
                    None | Some("all" | "-A" | "*") => None,
                    Some(ns) => Some(ns.to_string()),
                };
                self.open_overview(namespace);
            }
            "events" | "event" | "ev" | "warnings" | "warn" => {
                let namespace = match arg {
                    Some("all" | "-A" | "*") => None,
                    Some(ns) => Some(ns.to_string()),
                    None => self.namespace.clone(),
                };
                let warnings_only = cmd.starts_with("warn");
                self.views.truncate(1);
                self.push_table(Source::Events(EventQuery { namespace, warnings_only, object: None }));
            }
            "helm" | "releases" | "hr" => {
                let namespace = match arg {
                    Some("all" | "-A" | "*") => None,
                    Some(ns) => Some(ns.to_string()),
                    None => self.namespace.clone(),
                };
                self.views.truncate(1);
                self.push_table(Source::Helm { namespace });
            }
            "doctor" | "dr" => {
                let namespace = match arg {
                    Some("all" | "-A" | "*") => None,
                    Some(ns) => Some(ns.to_string()),
                    None => self.namespace.clone(),
                };
                self.views.truncate(1);
                self.push_table(Source::Doctor { namespace });
                self.flash(Level::Info, "Scanning...");
            }
            "cost" | "costs" => {
                let namespace = match arg {
                    Some("all" | "-A" | "*") => None,
                    Some(ns) => Some(ns.to_string()),
                    None => self.namespace.clone(),
                };
                self.views.truncate(1);
                self.push_table(Source::Cost { by_namespace: namespace.is_none(), namespace });
            }
            "top" => {
                self.views.truncate(1);
                self.open_metrics(MetricKey::Cluster, "Cluster".into());
            }
            "dir" => {
                let path = match arg {
                    Some(p) => std::path::PathBuf::from(p),
                    None => std::env::current_dir().unwrap_or_else(|_| ".".into()),
                };
                let path = std::fs::canonicalize(&path).unwrap_or(path);
                self.views.truncate(1);
                self.push_table(Source::Dir(path));
            }
            "new" => {
                let Some(kind) = arg else {
                    self.flash(Level::Error, format!("Usage: :new KIND ({})", manifests::TEMPLATE_KINDS.join(", ")));
                    return false;
                };
                let ns = self.namespace.clone().unwrap_or_else(|| self.kube.default_ns.clone());
                let Some(text) = manifests::template(kind, &ns) else {
                    let kinds = manifests::TEMPLATE_KINDS.join(", ");
                    self.flash(Level::Error, format!("No template for {kind:?} (try {kinds})"));
                    return false;
                };
                match dump_file(&format!("new-{kind}"), "yaml", &text) {
                    Ok(path) => self.edit_then_apply(path),
                    Err(e) => self.flash(Level::Error, format!("Writing the template: {e}")),
                }
                return false;
            }
            "history" | "hist" | "audit" => {
                let kind = match arg {
                    None | Some("all") => None,
                    Some(a) => match history::Kind::parse(a) {
                        Some(k) => Some(k),
                        None => {
                            self.flash(Level::Error, "Usage: :history [read|write|command|all]");
                            return false;
                        }
                    },
                };
                self.push_table(Source::History(kind));
                return true;
            }
            "web" | "webui" => {
                self.web_command(arg);
                return false;
            }
            "mcp" => {
                self.mcp_command(arg);
                return false;
            }
            "kubectl" | "how" => {
                self.explain();
                return false;
            }
            "pulses" | "pulse" | "pu" => {
                let namespace = match arg {
                    Some("all" | "-A" | "*") | None => None,
                    Some(ns) => Some(ns.to_string()),
                };
                self.views.truncate(1);
                let id = self.id();
                self.push(View::Pulses(PulsesView {
                    id,
                    namespace,
                    history: Default::default(),
                    selected: 0,
                    inflight: false,
                    sampled_at: None,
                    started: None,
                    took: Duration::ZERO,
                }));
            }
            "pf" | "portforward" | "portforwards" => {
                self.views.truncate(1);
                self.push_table(Source::PortForwards);
            }
            "help" | "h" | "?" => {
                self.views.push(View::Help);
                return false;
            }
            _ => match self.find_resource(cmd) {
                Some(res) => {
                    if let Some(ns) = arg {
                        self.namespace = match ns {
                            "all" | "-A" | "*" => None,
                            ns => Some(ns.to_string()),
                        };
                    }
                    self.set_root_list(res);
                }
                None => {
                    self.flash(Level::Error, format!("Unknown command or resource: {cmd}"));
                    return false;
                }
            },
        }
        true
    }

    fn on_filter_key(&mut self, key: KeyEvent) {
        let Some(view) = self.views.last_mut() else { return };
        let buf = match view {
            View::Table(t) => &mut t.filter,
            View::Text(t) => &mut t.search,
            View::Help | View::Metrics(_) | View::Overview(_) | View::Pulses(_) => return,
        };
        let mut keep = true;
        match key.code {
            KeyCode::Esc => {
                buf.clear();
                keep = false;
            }
            KeyCode::Enter => keep = false,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(c) => buf.push(c),
            _ => {}
        }
        match view {
            View::Table(t) => t.state.select(Some(0)),
            View::Text(t) if !keep && !t.search.is_empty() => {
                // Jump to the first match at or after the current position.
                t.scroll = t.scroll.saturating_sub(1);
                if !t.find(true) {
                    t.find(false);
                }
            }
            _ => {}
        }
        if keep {
            self.mode = Mode::Filter;
            return;
        }
        // `/-l selector` + enter: list again with that label selector.
        let i = self.views.len() - 1;
        let Some(View::Table(t)) = self.views.last_mut() else { return };
        let RowFilter::Labels(sel) = RowFilter::parse(&t.filter) else { return };
        t.filter.clear();
        let Source::List(q) = &mut t.source else {
            return self.flash(Level::Warn, "A label selector only applies to resource lists");
        };
        if t.saved_selector.is_none() {
            t.saved_selector = Some(q.label_selector.clone());
        }
        q.label_selector = (!sel.is_empty()).then_some(sel);
        t.data = TableData::default();
        t.loaded = false;
        t.marked.clear();
        self.load(i);
    }

    fn on_normal_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(':') => {
                self.cmd_hist = None;
                return self.mode = Mode::Command(String::new());
            }
            _ if self.config.hotkey(&key).is_some() => {
                let cmd = self.config.hotkey(&key).unwrap_or_default().to_string();
                return self.exec_command(&cmd);
            }
            _ if self.plugin_target(&key).is_some() => return self.run_plugin(&key),
            KeyCode::Char('[') => return self.history_step(true),
            KeyCode::Char(']') => return self.history_step(false),
            KeyCode::Char('-') => return self.history_toggle(),
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return self.mode = Mode::Palette { query: String::new(), selected: 0 };
            }
            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => return self.explain(),
            KeyCode::Char('?') => {
                if matches!(self.views.last(), Some(View::Help)) {
                    self.views.pop();
                } else {
                    self.help_scroll = 0;
                    self.views.push(View::Help);
                }
                return;
            }
            _ => {}
        }
        match self.views.last() {
            Some(View::Table(_)) => self.on_table_key(key),
            Some(View::Text(_)) => self.on_text_key(key),
            Some(View::Overview(_)) => self.on_overview_key(key),
            Some(View::Pulses(_)) => self.on_pulses_key(key),
            Some(View::Help) => match key.code {
                KeyCode::Down | KeyCode::Char('j') => self.help_scroll = self.help_scroll.saturating_add(1),
                KeyCode::Up | KeyCode::Char('k') => self.help_scroll = self.help_scroll.saturating_sub(1),
                KeyCode::PageDown | KeyCode::Char(' ') => self.help_scroll = self.help_scroll.saturating_add(10),
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                KeyCode::Char('g') => self.help_scroll = 0,
                KeyCode::Char('G') => self.help_scroll = u16::MAX,
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.views.pop();
                }
                _ => {}
            },
            _ => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                    self.views.pop();
                }
            }
        }
    }

    fn on_pulses_key(&mut self, key: KeyEvent) {
        let Some(View::Pulses(p)) = self.views.last_mut() else { return };
        let n = pulses::KINDS.len();
        let cols = PULSE_COLUMNS;
        match key.code {
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => p.selected = (p.selected + 1) % n,
            KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => p.selected = (p.selected + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') => p.selected = (p.selected + cols).min(n - 1),
            KeyCode::Up | KeyCode::Char('k') => p.selected = p.selected.saturating_sub(cols),
            KeyCode::Enter => {
                // Open that kind with only its faults shown.
                let (_, resource, _) = pulses::KINDS[p.selected];
                let ns = p.namespace.clone();
                let Some(res) = self.find_resource(resource) else { return };
                if resource == "events" {
                    let q = EventQuery { namespace: ns, warnings_only: true, object: None };
                    return self.push_table(Source::Events(q));
                }
                let mut q = self.list_query(res);
                if q.resource.namespaced {
                    q.namespace = ns;
                }
                self.push_table(Source::List(q));
                if let Some(View::Table(t)) = self.views.last_mut() {
                    t.faults = true;
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => self.pop(),
            _ => {}
        }
    }

    fn on_overview_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let i = self.views.len() - 1;
        let root = i == 0;
        let Some(View::Overview(o)) = self.views.last_mut() else { return };
        let n = o.problems().len();
        let sel = o.state.selected().unwrap_or(0);
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => o.state.select(Some((sel + 1).min(n.saturating_sub(1)))),
            KeyCode::Up | KeyCode::Char('k') => o.state.select(Some(sel.saturating_sub(1))),
            KeyCode::Home | KeyCode::Char('g') => o.state.select(Some(0)),
            KeyCode::End | KeyCode::Char('G') => o.state.select(Some(n.saturating_sub(1))),
            KeyCode::Char('r') if ctrl => {
                self.load(i);
                self.flash(Level::Info, "Rescanning...");
            }
            KeyCode::Char('D') => {
                let ns = o.namespace.clone().unwrap_or_else(|| "all".into());
                self.exec_command(&format!("doctor {ns}"));
            }
            KeyCode::Char('$') => {
                let ns = o.namespace.clone().unwrap_or_else(|| "all".into());
                self.exec_command(&format!("cost {ns}"));
            }
            KeyCode::Char('q') if root => self.should_quit = true,
            KeyCode::Esc | KeyCode::Char('q') => self.pop(),
            KeyCode::Enter | KeyCode::Char('d' | 'y') => {
                let Some(f) = o.problems().get(sel).map(|f| (f.kind, f.namespace.clone(), f.name.clone())) else {
                    return;
                };
                let (kind, ns, name) = f;
                let Some(res) = self.find_resource(kind) else {
                    return self.flash(Level::Warn, format!("Unknown kind {kind}"));
                };
                if key.code == KeyCode::Char('y') {
                    self.open_yaml(res, ns, name);
                } else {
                    self.open_describe(res, ns, name);
                }
            }
            _ => {}
        }
    }

    fn on_text_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(View::Text(t)) = self.views.last_mut() else { return };
        let page = t.height.max(1) as isize;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if !t.search.is_empty() && key.code == KeyCode::Esc {
                    t.search.clear();
                } else {
                    self.pop();
                }
            }
            KeyCode::Char('Y') => {
                let text = t.lines.iter().map(|l| t.display(l)).collect::<Vec<_>>().join("\n");
                self.copy(text);
            }
            KeyCode::Down | KeyCode::Char('j') => t.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => t.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => t.scroll_by(page),
            KeyCode::Char('f') if ctrl => t.scroll_by(page),
            KeyCode::PageUp => t.scroll_by(-page),
            KeyCode::Char('b') if ctrl => t.scroll_by(-page),
            KeyCode::Home | KeyCode::Char('g') => {
                t.follow = false;
                t.scroll = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                t.scroll = t.max_scroll();
                t.follow = t.kind == TextKind::Logs;
            }
            KeyCode::Char('f') if t.kind == TextKind::Logs => {
                t.follow = !t.follow;
            }
            KeyCode::Char('s') if ctrl => self.save_text(),
            KeyCode::Char('t') if t.kind == TextKind::Logs => t.timestamps = !t.timestamps,
            KeyCode::Char(c @ '0'..='5') if t.kind == TextKind::Logs => {
                let since = [None, Some(60), Some(300), Some(900), Some(1800), Some(3600)][(c as u8 - b'0') as usize];
                if let Some(mut spec) = t.log.clone() {
                    spec.since = since;
                    let id = t.id;
                    self.start_logs(id, spec);
                    let what = match since {
                        None => format!("last {} lines", k8s::TAIL_LINES),
                        Some(s) => format!("last {}", fmt_window(s)),
                    };
                    self.flash(Level::Info, format!("Logs: {what}"));
                }
            }
            KeyCode::Char('w') => t.wrap = !t.wrap,
            KeyCode::Char('/') => self.mode = Mode::Filter,
            KeyCode::Char(c @ ('n' | 'N')) => {
                let found = t.find(c == 'n');
                if !found {
                    self.flash(Level::Warn, "No more matches");
                }
            }
            _ => {}
        }
    }

    fn on_table_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let i = self.views.len() - 1;
        let Some(View::Table(t)) = self.views.last_mut() else { return };
        match key.code {
            KeyCode::Char('s') if ctrl => {
                let (title, csv, n) = (t.title(), table_csv(t), t.visible().len());
                match dump_file(&title, "csv", &csv) {
                    Ok(path) => self.flash(Level::Info, format!("Saved {n} rows to {}", path.display())),
                    Err(e) => self.flash(Level::Error, format!("Saving: {e}")),
                }
            }
            KeyCode::Down | KeyCode::Char('j') => t.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => t.move_by(-1),
            KeyCode::PageDown => t.move_by(20),
            KeyCode::Char('f') if ctrl => t.move_by(20),
            KeyCode::PageUp => t.move_by(-20),
            KeyCode::Char('b') if ctrl => t.move_by(-20),
            KeyCode::Home | KeyCode::Char('g') => t.state.select(Some(0)),
            KeyCode::End | KeyCode::Char('G') => t.move_by(isize::MAX / 2),
            KeyCode::Char('/') => self.mode = Mode::Filter,
            KeyCode::Enter | KeyCode::Char(' ') if matches!(t.source, Source::McpTools) => {
                if let Some(name) = t.selected().map(|r| r.name.clone()) {
                    self.mcp_toggle_tool(&name);
                }
            }
            KeyCode::Char('r') if matches!(t.source, Source::McpTools) => self.mcp_toggle_readonly(),
            KeyCode::Char('W') if matches!(t.source, Source::McpTools) => self.mcp_toggle_writes(),
            KeyCode::Char('a') if matches!(t.source, Source::McpTools) => self.mcp_all_on(),
            KeyCode::Char('t') if matches!(t.source, Source::Mcp) => self.push_table(Source::McpTools),
            KeyCode::Char('w') => t.wide = !t.wide,
            KeyCode::Char('N') => toggle_sort(t, SortKey::Name),
            KeyCode::Char('A') => toggle_sort(t, SortKey::Age),
            KeyCode::Char('C') => toggle_sort(t, SortKey::Cpu),
            KeyCode::Char('M') => toggle_sort(t, SortKey::Mem),
            KeyCode::Char('i') if matches!(t.source, Source::Mcp) => self.mcp_info(),
            KeyCode::Char('c') if matches!(t.source, Source::Mcp) => match &self.mcp {
                Some(m) => {
                    let cmd = m.claude_command();
                    self.copy(cmd);
                }
                None => self.flash(Level::Warn, "The MCP server is not running (:mcp starts it)"),
            },
            KeyCode::Char('t') if matches!(t.source, Source::History(_)) => {
                if let Source::History(kind) = &mut t.source {
                    *kind = match kind {
                        None => Some(history::Kind::Read),
                        Some(history::Kind::Read) => Some(history::Kind::Write),
                        Some(history::Kind::Write) => Some(history::Kind::Command),
                        Some(history::Kind::Command) => None,
                    };
                }
                t.state.select(Some(0));
                self.load(i);
            }
            KeyCode::Char('b') if matches!(t.source, Source::Cost { .. }) => {
                if let Source::Cost { by_namespace, .. } = &mut t.source {
                    *by_namespace = !*by_namespace;
                    if let Some(r) = &t.cost {
                        t.data = r.to_table(*by_namespace);
                    }
                    t.state.select(Some(0));
                }
            }
            KeyCode::Char('W') if matches!(t.source, Source::Doctor { .. }) => {
                let w = self.doctor_weight.other();
                self.set_doctor_weight(w);
            }
            KeyCode::Char('v') if matches!(t.source, Source::Doctor { .. }) => {
                t.min_level = match t.min_level {
                    Severity::Info => Severity::Warn,
                    Severity::Warn => Severity::Error,
                    Severity::Error => Severity::Info,
                };
                t.state.select(Some(0));
            }
            KeyCode::Char('r') if ctrl => self.load(i),
            KeyCode::Char('Y') | KeyCode::Char('y') if key.code == KeyCode::Char('Y') || ctrl => {
                let Some(r) = t.selected() else { return };
                let text = match (&r.namespace, ctrl) {
                    (Some(ns), true) => format!("{ns}/{}", r.name),
                    _ => r.name.clone(),
                };
                self.copy(text);
            }
            KeyCode::Char('z') if ctrl => {
                t.faults = !t.faults;
                t.state.select(Some(0));
            }
            KeyCode::Esc => {
                if !t.filter.is_empty() {
                    t.filter.clear();
                } else if t.faults {
                    t.faults = false;
                } else if let (Some(saved), Source::List(q)) = (t.saved_selector.take(), &mut t.source) {
                    q.label_selector = saved;
                    t.data = TableData::default();
                    t.loaded = false;
                    self.load(i);
                } else if !t.marked.is_empty() {
                    t.marked.clear();
                } else {
                    self.pop();
                }
            }
            KeyCode::Char(' ') if matches!(t.source, Source::List(_)) => {
                if let Some(r) = t.selected() {
                    let key = (r.namespace.clone(), r.name.clone());
                    if !t.marked.remove(&key) {
                        t.marked.insert(key);
                    }
                    t.move_by(1);
                }
            }
            KeyCode::Char('q') => {
                if self.views.len() > 1 {
                    self.pop();
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Char('0') => self.set_namespace(None),
            KeyCode::Char('i') if matches!(t.source, Source::List(_)) => {
                self.show_details = !self.show_details;
                if !self.details_visible && self.show_details {
                    self.flash(Level::Info, "Details pane needs a wider terminal (120+ columns)");
                }
            }
            _ => self.on_row_key(key),
        }
    }

    fn set_namespace(&mut self, ns: Option<String>) {
        self.namespace = ns.clone();
        let i = self.views.len() - 1;
        if let Some(View::Table(t)) = self.views.last_mut()
            && let Source::List(q) = &mut t.source
            && q.resource.namespaced
        {
            q.namespace = ns.clone();
            self.load(i);
        }
        self.flash(Level::Info, format!("Namespace: {}", ns.as_deref().unwrap_or("all")));
    }

    /// Actions on the selected row.
    fn on_row_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(View::Table(t)) = self.views.last() else { return };
        let Some(row) = t.selected().cloned() else { return };
        match &t.source {
            Source::Contexts => {
                if key.code == KeyCode::Enter {
                    self.switch_context(row.name);
                }
            }
            Source::Themes => {
                if key.code == KeyCode::Enter {
                    self.use_theme(&row.name);
                }
            }
            // Its keys are handled with the table's own.
            Source::McpTools => {}
            Source::Mcp => {
                if key.code == KeyCode::Enter {
                    let index = row.name.rsplit('#').next().and_then(|i| i.parse::<usize>().ok());
                    let call = index.and_then(|i| crate::mcp::log::calls().into_iter().nth(i));
                    if let Some(c) = call {
                        let title = format!("MCP {} {}", c.method, c.tool.clone().unwrap_or_default());
                        let id = self.open_text(title, TextKind::Describe);
                        self.on_msg(Msg::Text { id, result: Ok(crate::mcp::log::detail(&c)) });
                    }
                }
            }
            Source::History(_) => {
                if key.code == KeyCode::Enter {
                    let cols: Vec<String> = t.data.columns.iter().map(|c| c.name.clone()).collect();
                    let text =
                        cols.iter().zip(&row.cells).map(|(c, v)| format!("{c:<8} {v}")).collect::<Vec<_>>().join("\n");
                    let id = self.open_text(
                        format!("History {}", row.cells.first().cloned().unwrap_or_default()),
                        TextKind::Describe,
                    );
                    self.on_msg(Msg::Text { id, result: Ok(text) });
                }
            }
            Source::Cost { by_namespace: true, .. } => {
                // A namespace row: break it down by workload.
                if key.code == KeyCode::Enter {
                    self.push_table(Source::Cost { namespace: Some(row.name), by_namespace: false });
                }
            }
            Source::Cost { .. } => {
                // Rows are NAMESPACE, KIND, WORKLOAD, ...
                let kind = row.cells.get(1).cloned().unwrap_or_default();
                let Some(res) = self.find_resource(&kind) else { return };
                let ns = row.namespace.clone();
                match key.code {
                    KeyCode::Enter | KeyCode::Char('d') => self.open_describe(res, ns, row.name),
                    KeyCode::Char('y') => self.open_yaml(res, ns, row.name),
                    _ => {}
                }
            }
            Source::Doctor { .. } => {
                // Rows are LEVEL, KIND, ...: open the object the finding is about.
                let kind = row.cells.get(1).cloned().unwrap_or_default();
                let Some(res) = self.find_resource(&kind) else {
                    return self.flash(Level::Warn, format!("Unknown kind {kind}"));
                };
                let ns = row.namespace.clone();
                match key.code {
                    KeyCode::Enter | KeyCode::Char('d') => self.open_describe(res, ns, row.name),
                    KeyCode::Char('y') => self.open_yaml(res, ns, row.name),
                    _ => {}
                }
            }
            Source::Helm { .. } => {
                let ns = row.namespace.clone().unwrap_or_default();
                let name = row.name.clone();
                let revision: i64 = row.cells.get(2).and_then(|r| r.parse().ok()).unwrap_or(1);
                match key.code {
                    KeyCode::Enter => self.push_table(Source::HelmHistory { ns, name }),
                    KeyCode::Char('v') => self.open_helm_text(ns, name, revision, false),
                    KeyCode::Char('m') => self.open_helm_text(ns, name, revision, true),
                    KeyCode::Char('r') if revision > 1 => self.confirm(
                        format!("Roll back release {name} in {ns} to revision {}?", revision - 1),
                        Action::HelmRollback { ns, name, revision: revision - 1 },
                    ),
                    KeyCode::Char('r') => self.flash(Level::Warn, format!("{name} has no earlier revision")),
                    KeyCode::Char('d') if ctrl => self.confirm(
                        format!("Uninstall release {name} from {ns}? This deletes everything it installed."),
                        Action::HelmUninstall { ns, name },
                    ),
                    _ => {}
                }
            }
            Source::Dir(_) => {
                let path = std::path::PathBuf::from(&row.name);
                let is_dir = row.cells.get(1).is_some_and(|c| c == "dir");
                match key.code {
                    KeyCode::Enter if is_dir => self.push_table(Source::Dir(path)),
                    KeyCode::Enter | KeyCode::Char('y') if !is_dir => {
                        let id = self.open_text(path.display().to_string(), TextKind::Yaml);
                        let result = std::fs::read_to_string(&path).map_err(|e| e.to_string());
                        self.on_msg(Msg::Text { id, result });
                    }
                    KeyCode::Char('a') if !is_dir => self
                        .confirm(format!("Apply {} to {}?", path.display(), self.kube.context), Action::Apply { path }),
                    KeyCode::Char('d') if !is_dir => {
                        let id = self.open_text(format!("Diff {}", path.display()), TextKind::Describe);
                        let mut cmd = self.kube.kubectl_base();
                        cmd.extend(["diff".into(), "-f".into(), path.display().to_string()]);
                        history::add_command(&self.kube.context, &cmd, "ok");
                        self.spawn(async move {
                            let result = match k8s::output_capped(&cmd).await {
                                // kubectl diff exits 1 when there are differences.
                                Ok(o) if o.status.code() == Some(0) => Ok("No differences with the cluster.".into()),
                                Ok(o) if o.status.code() == Some(1) => Ok(String::from_utf8_lossy(&o.stdout).into()),
                                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                                Err(e) => Err(format!("kubectl: {e}")),
                            };
                            Msg::Text { id, result }
                        });
                    }
                    KeyCode::Char('e') if !is_dir => self.edit_then_apply(path),
                    _ => {}
                }
            }
            Source::Rbac(q) => {
                if key.code != KeyCode::Enter {
                    return;
                }
                let cell = |name: &str| {
                    t.data.columns.iter().position(|c| c.name == name).and_then(|i| row.cells.get(i)).cloned()
                };
                let next = match q {
                    // A binding: its role's rules, or a subject's policies.
                    rbac::Query::Binding { .. } => {
                        let kind = cell("KIND").unwrap_or_default();
                        match row.cells.first().map(String::as_str) {
                            Some("role") => Some(rbac::Query::Rules {
                                ns: row.namespace.clone().filter(|_| kind == "Role"),
                                kind,
                                name: row.name.clone(),
                            }),
                            Some("subject") => {
                                Some(rbac::Query::Policies { kind, ns: row.namespace.clone(), name: row.name.clone() })
                            }
                            _ => None,
                        }
                    }
                    // A policy row: the role it comes from.
                    rbac::Query::Policies { .. } => {
                        cell("ROLE").and_then(|r| rbac::split_ref(&r)).map(|(kind, name)| rbac::Query::Rules {
                            ns: row.namespace.clone().filter(|_| kind == "Role"),
                            kind,
                            name,
                        })
                    }
                    // A subject allowed to: everything it may do.
                    rbac::Query::WhoCan { .. } => Some(rbac::Query::Policies {
                        kind: cell("KIND").unwrap_or_default(),
                        ns: row.namespace.clone(),
                        name: row.name.clone(),
                    }),
                    rbac::Query::Rules { .. } => None,
                };
                if let Some(q) = next {
                    self.push_table(Source::Rbac(q));
                }
            }
            Source::Events(_) => {
                let object = events::object_of(&t.data.columns, &row);
                match key.code {
                    KeyCode::Enter => match object {
                        Some((kind, name)) => self.jump_to(kind, row.namespace.clone(), name),
                        None => self.flash(Level::Warn, "This event names no object"),
                    },
                    KeyCode::Char('W') => {
                        if let Some(View::Table(t)) = self.views.last_mut()
                            && let Source::Events(q) = &mut t.source
                        {
                            q.warnings_only = !q.warnings_only;
                            t.data = TableData::default();
                            t.loaded = false;
                            let i = self.views.len() - 1;
                            self.load(i);
                        }
                    }
                    _ => {}
                }
            }
            Source::UsedBy { ns, .. } => {
                let (ns, pod) = (ns.clone(), row.name.clone());
                let pods = self.pods();
                match key.code {
                    KeyCode::Enter => self.push_table(Source::Containers { ns, pod }),
                    KeyCode::Char('d') => self.open_describe(pods, Some(ns), pod),
                    KeyCode::Char('y') => self.open_yaml(pods, Some(ns), pod),
                    KeyCode::Char('l') => self.open_logs(LogSpec {
                        ns,
                        target: LogTarget::Pod { pod, container: None },
                        all_containers: false,
                        previous: false,
                        since: None,
                    }),
                    _ => {}
                }
            }
            Source::HelmHistory { ns, name } => {
                let (ns, name) = (ns.clone(), name.clone());
                let Ok(revision) = row.name.parse::<i64>() else { return };
                match key.code {
                    KeyCode::Enter | KeyCode::Char('v') => self.open_helm_text(ns, name, revision, false),
                    KeyCode::Char('m') => self.open_helm_text(ns, name, revision, true),
                    KeyCode::Char('r') => self.confirm(
                        format!("Roll back release {name} in {ns} to revision {revision}?"),
                        Action::HelmRollback { ns, name, revision },
                    ),
                    _ => {}
                }
            }
            Source::PortForwards => {
                if key.code == KeyCode::Char('b') {
                    let Ok(port) = row.name.parse::<u16>() else { return };
                    let initial = bench::Spec::parse(port, "").map(|s| s.prompt_text()).unwrap_or_default();
                    self.on_msg(Msg::Prompt {
                        prompt: format!("Benchmark http://localhost:{port}"),
                        initial,
                        action: Action::Bench { port },
                    });
                } else if matches!(key.code, KeyCode::Enter | KeyCode::Char('o')) {
                    let url = format!("http://localhost:{}", row.name);
                    match open_url(&url) {
                        Ok(()) => self.flash(Level::Info, format!("Opened {url}")),
                        Err(e) => self.flash(Level::Error, format!("Could not open {url}: {e}")),
                    }
                } else if key.code == KeyCode::Char('d') && ctrl {
                    self.port_forwards.retain(|pf| pf.local.to_string() != row.name);
                    let i = self.views.len() - 1;
                    self.load(i);
                    self.flash(Level::Info, format!("Stopped port-forward on 127.0.0.1:{}", row.name));
                }
            }
            Source::Containers { ns, pod } => {
                let (ns, pod) = (ns.clone(), pod.clone());
                let pods = self.pods();
                match key.code {
                    KeyCode::Enter | KeyCode::Char('l' | 'p') => self.open_logs(LogSpec {
                        ns,
                        target: LogTarget::Pod { pod, container: Some(row.name) },
                        all_containers: false,
                        previous: key.code == KeyCode::Char('p'),
                        since: None,
                    }),
                    KeyCode::Char('a') => self.open_logs(LogSpec {
                        ns,
                        target: LogTarget::Pod { pod, container: None },
                        all_containers: true,
                        previous: false,
                        since: None,
                    }),
                    KeyCode::Char('s') => self.shell(ns, pod, Some(row.name)),
                    KeyCode::Char('T') => self.attach(ns, pod, Some(row.name)),
                    KeyCode::Char('t') if ctrl => self.begin_copy(ns, pod, Some(row.name)),
                    KeyCode::Char('D') => self.debug(ns, pod, Some(row.name)),
                    KeyCode::Char('F') => self.begin_forward("Pod".into(), ns, pod, Some(row.name)),
                    KeyCode::Char('y') => self.open_yaml(pods, Some(ns), pod),
                    KeyCode::Char('d') => self.open_describe(pods, Some(ns), pod),
                    _ => {}
                }
            }
            Source::List(q) => {
                let res = q.resource.clone();
                let ns = row.namespace.clone().or_else(|| q.namespace.clone());
                let name = row.name.clone();
                let is_pod = res.kind == "Pod";
                match key.code {
                    KeyCode::Enter => self.drill(res, ns, name),
                    KeyCode::Char('y') => self.open_yaml(res, ns, name),
                    KeyCode::Char('d') if ctrl => {
                        if res.can("delete") {
                            let targets = self.targets();
                            self.confirm(
                                format!("Delete {}?", describe_targets(&res.kind, &targets)),
                                Action::Delete { res, targets },
                            );
                        } else {
                            self.flash(Level::Warn, format!("{} cannot be deleted", res.kind));
                        }
                    }
                    KeyCode::Char('r') if restartable(&res.kind) => {
                        let targets = self.targets();
                        self.confirm(
                            format!("Restart {}?", describe_targets(&res.kind, &targets)),
                            Action::Restart { res, targets },
                        );
                    }
                    KeyCode::Char(c @ ('c' | 'u')) if res.kind == "Node" => self.cordon(self.targets(), c == 'c'),
                    KeyCode::Char('u') if res.kind == "Deployment" => self.confirm(
                        format!("Roll back Deployment {name} to its previous revision?"),
                        Action::RolloutUndo { ns: ns.unwrap_or_default(), deploy: Some(name), rs: None },
                    ),
                    KeyCode::Char('u') if res.kind == "ReplicaSet" => self.confirm(
                        format!("Roll back the Deployment that owns {name} to this ReplicaSet's pod template?"),
                        Action::RolloutUndo { ns: ns.unwrap_or_default(), deploy: None, rs: Some(name) },
                    ),
                    KeyCode::Char('s') if res.kind == "Node" => self.node_shell(name),
                    // `r` restarts workloads; on a node it once meant drain, so point
                    // at the new key instead of doing nothing.
                    KeyCode::Char('r') if res.kind == "Node" => {
                        self.flash(Level::Info, "r restarts workloads; drain a node with n")
                    }
                    KeyCode::Char('n') if res.kind == "Node" => {
                        self.confirm(format!(
                                "Drain node {name}? It is cordoned, then every pod except DaemonSet and static pods is evicted."
                            ), Action::Drain { node: name });
                    }
                    KeyCode::Char('t') if res.kind == "CronJob" => {
                        self.confirm(
                            format!("Run CronJob {name} now (creates a Job)?"),
                            Action::TriggerCronJob { ns: ns.unwrap_or_default(), name },
                        );
                    }
                    KeyCode::Char('s') if res.kind == "CronJob" => {
                        let suspended = t
                            .data
                            .columns
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case("suspend"))
                            .and_then(|i| row.cells.get(i))
                            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
                        let verb = if suspended { "Resume" } else { "Suspend" };
                        self.confirm(
                            format!("{verb} CronJob {name}?"),
                            Action::SuspendCronJob { ns: ns.unwrap_or_default(), name, suspend: !suspended },
                        );
                    }
                    KeyCode::Char('K') if res.kind == "ServiceAccount" => {
                        if self.denied() {
                            return;
                        }
                        self.on_msg(Msg::Prompt {
                            prompt: format!("Kubeconfig for ServiceAccount {name}: token valid for (hours)"),
                            initial: "24".into(),
                            action: Action::SaKubeconfig { ns: ns.unwrap_or_default(), name },
                        });
                    }
                    KeyCode::Char('x') if ctrl => self.confirm(
                        format!(
                            "Remove all finalizers of {} {name}? Whatever they guard (cleanup, volumes, \
                             cloud resources) will not run.",
                            res.kind
                        ),
                        Action::ForceFinalize { res, ns, name },
                    ),
                    KeyCode::Char('E') => {
                        let object = Some((res.kind.clone(), name));
                        let namespace = if res.namespaced { ns } else { None };
                        self.push_table(Source::Events(EventQuery { namespace, warnings_only: false, object }));
                    }
                    KeyCode::Char('o') => {
                        let k = self.kube.clone();
                        self.spawn(async move {
                            let obj = match k.get_json(&res, ns.as_deref(), &name).await {
                                Ok(o) => o,
                                Err(e) => return Msg::Flash(Level::Error, e.to_string()),
                            };
                            let refs = obj["metadata"]["ownerReferences"].as_array().cloned().unwrap_or_default();
                            let owner = refs.iter().find(|r| r["controller"] == true).or(refs.first());
                            match owner {
                                Some(o) => Msg::JumpTo {
                                    kind: o["kind"].as_str().unwrap_or_default().to_string(),
                                    ns,
                                    name: o["name"].as_str().unwrap_or_default().to_string(),
                                },
                                None => Msg::Flash(Level::Info, format!("{} {name} has no owner", res.kind)),
                            }
                        });
                    }
                    KeyCode::Char('U') if relations::has_users(&res.kind) => {
                        self.push_table(Source::UsedBy { ns: ns.unwrap_or_default(), kind: res.kind.clone(), name })
                    }
                    KeyCode::Char('X') if relations::xrayable(&res.kind) => {
                        let ns = ns.unwrap_or_default();
                        let id = self.open_text(format!("Xray {} {ns}/{name}", res.kind), TextKind::Describe);
                        let k = self.kube.clone();
                        self.spawn(async move {
                            let result = relations::xray(&k, &ns, &res.kind, &name).await.map_err(|e| e.to_string());
                            Msg::Text { id, result }
                        });
                    }
                    KeyCode::Char('x') if res.kind == "Secret" => {
                        let ns = ns.unwrap_or_default();
                        let id = self.open_text(format!("Secret(decoded) {ns}/{name}"), TextKind::Yaml);
                        let how = explain::object(&self.cmds(), &res, Some(&ns), &name).split_off(4);
                        self.set_how(id, how);
                        let k = self.kube.clone();
                        self.spawn(async move {
                            let result = k.decoded_secret(&ns, &name).await.map_err(|e| e.to_string());
                            Msg::Text { id, result }
                        });
                    }
                    KeyCode::Char('d') => self.open_describe(res, ns, name),
                    KeyCode::Char('e') => {
                        if self.denied() {
                            return;
                        }
                        let mut cmd = self.kube.kubectl_base();
                        cmd.extend(["edit".into(), res.kubectl_name(), name]);
                        if let (Some(ns), true) = (ns, res.namespaced) {
                            cmd.extend(["-n".into(), ns]);
                        }
                        self.external = Some(cmd);
                    }
                    KeyCode::Char(c @ ('l' | 'p' | 'a')) if is_pod => self.open_logs(LogSpec {
                        ns: ns.unwrap_or_default(),
                        target: LogTarget::Pod { pod: name, container: None },
                        all_containers: c == 'a',
                        previous: c == 'p',
                        since: None,
                    }),
                    KeyCode::Char(c @ ('l' | 'p')) if k8s::has_pod_selector(&res.kind) => self.open_logs(LogSpec {
                        ns: ns.unwrap_or_default(),
                        target: LogTarget::Workload { res, name },
                        all_containers: false,
                        previous: c == 'p',
                        since: None,
                    }),
                    KeyCode::Char('s') if is_pod => self.shell(ns.unwrap_or_default(), name, None),
                    KeyCode::Char('T') if is_pod => self.attach(ns.unwrap_or_default(), name, None),
                    KeyCode::Char('t') if is_pod && ctrl => self.begin_copy(ns.unwrap_or_default(), name, None),
                    KeyCode::Char('D') if is_pod => self.debug(ns.unwrap_or_default(), name, None),
                    KeyCode::Char('s') if scalable(&res.kind) => self.begin_scale(res, ns, name),
                    KeyCode::Char('V') if containers::editable(&res.kind) => self.scan_images(res, ns, name),
                    KeyCode::Char('H') if prom::queries(&res.kind, "", "").is_some() => self.on_msg(Msg::Prompt {
                        prompt: format!("History of {} {name} from Prometheus: range (30m, 1h, 6h, 1d, 7d)", res.kind),
                        initial: "1h".into(),
                        action: Action::PromChart { kind: res.kind.clone(), ns: ns.unwrap_or_default(), name },
                    }),
                    KeyCode::Char(c @ ('I' | 'R')) if containers::editable(&res.kind) => {
                        self.begin_edit_containers(res, ns, name, c == 'I')
                    }
                    KeyCode::Char('F') if is_pod || res.kind == "Service" => {
                        self.begin_forward(res.kind.clone(), ns.unwrap_or_default(), name, None)
                    }
                    KeyCode::Char('F') => {
                        self.flash(Level::Warn, "Port-forward works on pods, containers and services")
                    }
                    KeyCode::Char('m') if is_pod => {
                        let ns = ns.unwrap_or_default();
                        self.open_metrics(MetricKey::Pod(ns.clone(), name.clone()), format!("Pod {ns}/{name}"))
                    }
                    KeyCode::Char('m') if res.kind == "Node" => {
                        self.open_metrics(MetricKey::Node(name.clone()), format!("Node {name}"))
                    }
                    KeyCode::Char('l' | 's' | 'p') => {
                        self.flash(Level::Warn, "Logs/shell are available on pods and workloads (Enter to drill down)")
                    }
                    _ => {}
                }
            }
        }
    }

    /// The marked rows of a list, or else the selected one.
    fn targets(&self) -> Vec<Target> {
        let Some(View::Table(t)) = self.views.last() else { return Vec::new() };
        let Source::List(q) = &t.source else { return Vec::new() };
        let resolve = |(ns, name): (Option<String>, String)| (ns.or_else(|| q.namespace.clone()), name);
        if t.marked.is_empty() {
            t.selected().map(|r| resolve((r.namespace.clone(), r.name.clone()))).into_iter().collect()
        } else {
            t.marked.iter().cloned().map(resolve).collect()
        }
    }

    /// Clear marks once a bulk action has been started.
    fn clear_marks(&mut self) {
        for v in &mut self.views {
            if let View::Table(t) = v {
                t.marked.clear();
            }
        }
    }

    fn cordon(&mut self, nodes: Vec<Target>, on: bool) {
        if self.denied() {
            return;
        }
        let verb = if on { "Cordon" } else { "Uncordon" };
        self.clear_marks();
        let k = self.kube.clone();
        self.spawn(async move {
            let mut errors = Vec::new();
            for (_, n) in &nodes {
                if let Err(e) = k.cordon(n, on).await {
                    errors.push(format!("{n}: {e}"));
                }
            }
            let what = describe_targets("node", &nodes);
            match errors.is_empty() {
                true => Msg::Flash(Level::Info, format!("{verb}ed {what}")),
                false => Msg::Flash(Level::Error, format!("{verb} failed: {}", errors.join("; "))),
            }
        });
    }

    /// Run `op` on each target in the background and flash a summary.
    fn bulk<F, Fut>(&mut self, verb: &'static str, kind: String, targets: Vec<Target>, op: F)
    where
        F: Fn(Kube, Option<String>, String) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send,
    {
        self.clear_marks();
        let what = describe_targets(&kind, &targets);
        self.flash(Level::Info, format!("{verb} {what}..."));
        let k = self.kube.clone();
        self.spawn(async move {
            let mut errors = Vec::new();
            for (ns, name) in &targets {
                if let Err(e) = op(k.clone(), ns.clone(), name.clone()).await {
                    errors.push(format!("{name}: {e}"));
                }
            }
            match errors.is_empty() {
                true => Msg::Flash(Level::Info, format!("{verb} {what}: done")),
                false => Msg::Flash(Level::Error, format!("{verb} failed: {}", errors.join("; "))),
            }
        });
    }

    /// Prompt for a `kubectl cp` between a container and this machine.
    fn begin_copy(&mut self, ns: String, pod: String, container: Option<String>) {
        // kubectl cp runs tar through exec, which read-only mode refuses like a shell.
        if self.denied() {
            return;
        }
        self.on_msg(Msg::Prompt {
            prompt: format!("Copy {pod}: ':/path ./local' downloads, './local :/path' uploads"),
            initial: ":/".into(),
            action: Action::CopyFiles { ns, pod, container },
        });
    }

    /// `kubectl attach -it` to a container's main process. The container is
    /// resolved here, since kubectl may otherwise pick an ephemeral debug container.
    fn attach(&mut self, ns: String, pod: String, container: Option<String>) {
        if self.denied() {
            return;
        }
        let base = self.kube.kubectl_base();
        let k = self.kube.clone();
        self.spawn(async move {
            let c = match container {
                Some(c) => c,
                None => match k.default_container(&ns, &pod).await {
                    Ok(Some(c)) => c,
                    Ok(None) => return Msg::Flash(Level::Error, format!("{pod} has no containers")),
                    Err(e) => return Msg::Flash(Level::Error, e.to_string()),
                },
            };
            let mut cmd = base;
            cmd.extend(["attach", "-it", "-n", &ns, &pod, "-c", &c].map(String::from));
            Msg::RunExternal(cmd)
        });
    }

    /// Add an ephemeral debug container sharing the target container's
    /// process namespace, after a confirmation (it stays in the pod spec).
    fn debug(&mut self, ns: String, pod: String, container: Option<String>) {
        if self.denied() {
            return;
        }
        let image = std::env::var("PODLIGHT_DEBUG_IMAGE").unwrap_or_else(|_| DEBUG_IMAGE.into());
        let base = self.kube.kubectl_base();
        let k = self.kube.clone();
        self.spawn(async move {
            let target = match container {
                Some(c) => c,
                None => match k.default_container(&ns, &pod).await {
                    Ok(Some(c)) => c,
                    Ok(None) => return Msg::Flash(Level::Error, format!("{pod} has no containers")),
                    Err(e) => return Msg::Flash(Level::Error, e.to_string()),
                },
            };
            let mut cmd = base;
            cmd.extend(["debug", "-it", "-n", &ns, &pod, "--image", &image, "--target", &target, "--profile", "general"].map(String::from));
            cmd.extend(["--", "sh"].map(String::from));
            Msg::ConfirmExternal {
                message: format!(
                    "Add a debug container ({image}) to {pod}, sharing {target}'s processes? It stays until the pod is replaced."
                ),
                cmd,
            }
        });
    }

    /// A root shell on a node: a privileged pod pinned to the node enters the
    /// host's namespaces with nsenter, and `kubectl run --rm` deletes it on exit.
    fn node_shell(&mut self, node: String) {
        let image = std::env::var("PODLIGHT_DEBUG_IMAGE").unwrap_or_else(|_| DEBUG_IMAGE.into());
        let ns = std::env::var("PODLIGHT_NODE_SHELL_NAMESPACE").unwrap_or_else(|_| "default".into());
        let name = node_shell_pod_name(&node, chrono::Utc::now().timestamp());
        let overrides = serde_json::json!({
            "apiVersion": "v1",
            "spec": {
                "nodeName": node,
                "hostPID": true,
                "hostNetwork": true,
                "tolerations": [{ "operator": "Exists" }],
                "containers": [{
                    "name": name,
                    "image": image,
                    "stdin": true,
                    "tty": true,
                    "securityContext": { "privileged": true },
                    "command": ["nsenter", "-t", "1", "-m", "-u", "-i", "-n", "-p", "--",
                                "sh", "-c", "clear; command -v bash >/dev/null 2>&1 && exec bash || exec sh"],
                }],
            },
        });
        let mut cmd = self.kube.kubectl_base();
        cmd.extend(["run", &name, "--rm", "-it", "--restart=Never", "-n", &ns, "--image", &image].map(String::from));
        cmd.push(format!("--overrides={overrides}"));
        self.confirm(
            format!("Open a root shell on node {node}? A privileged pod ({name}) runs in {ns} until you exit."),
            Action::External { cmd },
        );
    }

    fn shell(&mut self, ns: String, pod: String, container: Option<String>) {
        if self.denied() {
            return;
        }
        let mut cmd = self.kube.kubectl_base();
        cmd.extend(["exec".into(), "-it".into(), "-n".into(), ns, pod]);
        if let Some(c) = container {
            cmd.extend(["-c".into(), c]);
        }
        cmd.extend(
            ["--", "sh", "-c", "clear; command -v bash >/dev/null 2>&1 && exec bash || exec sh"].map(String::from),
        );
        self.external = Some(cmd);
    }

    /// Enter on a row: navigate to the related objects, or show YAML.
    fn drill(&mut self, res: Resource, ns: Option<String>, name: String) {
        let pods = self.pods();
        match res.kind.as_str() {
            "Namespace" => {
                self.namespace = Some(name.clone());
                let q = self.list_query(pods);
                self.push_table(Source::List(q));
            }
            "Pod" => self.push_table(Source::Containers { ns: ns.unwrap_or_default(), pod: name }),
            "Role" | "ClusterRole" => {
                let ns = ns.filter(|_| res.kind == "Role");
                self.push_table(Source::Rbac(rbac::Query::Rules { kind: res.kind.clone(), ns, name }))
            }
            "RoleBinding" | "ClusterRoleBinding" => {
                let ns = ns.filter(|_| res.kind == "RoleBinding");
                self.push_table(Source::Rbac(rbac::Query::Binding { kind: res.kind.clone(), ns, name }))
            }
            "ServiceAccount" => {
                self.push_table(Source::Rbac(rbac::Query::Policies { kind: res.kind.clone(), ns, name }))
            }
            "Node" => {
                let q = ListQuery {
                    resource: pods,
                    namespace: None,
                    label_selector: None,
                    field_selector: Some(format!("spec.nodeName={name}")),
                };
                self.push_table(Source::List(q));
            }
            "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" | "Service" | "ReplicationController" => {
                let k = self.kube.clone();
                self.spawn(async move {
                    let obj = match k.get_json(&res, ns.as_deref(), &name).await {
                        Ok(o) => o,
                        Err(e) => return Msg::Flash(Level::Error, e.to_string()),
                    };
                    match k8s::selector_of(&res.kind, &obj) {
                        Some(sel) => Msg::PushList(ListQuery {
                            resource: pods,
                            namespace: ns,
                            label_selector: Some(sel),
                            field_selector: None,
                        }),
                        None => Msg::Flash(Level::Warn, format!("{} {name} has no selector", res.kind)),
                    }
                });
            }
            _ => self.open_yaml(res, ns, name),
        }
    }

    fn open_metrics(&mut self, key: MetricKey, title: String) {
        if let Some(e) = self.metrics.error.clone() {
            self.flash(Level::Warn, e);
        }
        let id = self.id();
        if let MetricKey::Pod(ns, name) = &key {
            let (k, ns, name) = (self.kube.clone(), ns.clone(), name.clone());
            self.spawn(async move {
                match metrics::pod_bounds(&k, &ns, &name).await {
                    Ok(bounds) => Msg::Bounds { id, bounds },
                    Err(e) => Msg::Flash(Level::Warn, format!("Pod limits: {e}")),
                }
            });
        }
        self.views.push(View::Metrics(MetricsView { id, key, title, bounds: None }));
    }

    /// Pods whose metrics the current view needs.
    fn wanted_metrics_scope(&self) -> PodScope {
        let ns_scope = |ns: &Option<String>| match ns {
            Some(ns) => PodScope::Namespace(ns.clone()),
            None => PodScope::All,
        };
        match self.views.iter().rev().find(|v| !matches!(v, View::Help)) {
            Some(View::Table(t)) => match &t.source {
                Source::List(q) if q.resource.kind == "Pod" => ns_scope(&q.namespace),
                Source::Containers { ns, .. } => PodScope::Namespace(ns.clone()),
                _ => PodScope::None,
            },
            Some(View::Metrics(m)) => match &m.key {
                MetricKey::Pod(ns, _) => PodScope::Namespace(ns.clone()),
                _ => PodScope::None,
            },
            _ => PodScope::None,
        }
    }

    /// Fetch details for the selected row when it changed or went stale; call after each update.
    pub fn sync_details(&mut self) {
        let want = match self.views.last() {
            Some(View::Table(t)) if self.show_details && self.details_visible => match &t.source {
                Source::List(q) => t.selected().map(|r| {
                    let ns = r.namespace.clone().or_else(|| q.namespace.clone()).filter(|_| q.resource.namespaced);
                    ((q.resource.kind.clone(), ns, r.name.clone()), q.resource.clone())
                }),
                _ => None,
            },
            _ => None,
        };
        let Some((key, res)) = want else { return };
        let stale = match &self.details {
            Some(d) if d.key == key => d.task.is_none() && d.fetched.elapsed() > DETAILS_REFRESH,
            _ => true,
        };
        if !stale {
            return;
        }
        let k = self.kube.clone();
        let k2 = key.clone();
        let task = self.spawn(async move {
            let (_, ns, name) = &k2;
            let result = k.details(&res, ns.as_deref(), name).await.map(Box::new).map_err(|e| e.to_string());
            Msg::Details { key: k2, result }
        });
        match &mut self.details {
            Some(d) if d.key == key => {
                if let Some(old) = d.task.replace(task) {
                    old.abort();
                }
            }
            _ => {
                if let Some(old) = self.details.take().and_then(|d| d.task) {
                    old.abort();
                }
                self.details = Some(DetailsPane { key, data: None, fetched: Instant::now(), task: Some(task) });
            }
        }
    }

    /// Point the metrics poller at what is on screen; call after each update.
    pub fn sync_metrics_scope(&self) {
        let wanted = self.wanted_metrics_scope();
        self.metrics_scope.send_if_modified(|cur| {
            let changed = *cur != wanted;
            if changed {
                *cur = wanted;
            }
            changed
        });
    }

    /// Look up the current replica count, then prompt for a new one.
    fn begin_scale(&mut self, res: Resource, ns: Option<String>, name: String) {
        if self.denied() {
            return;
        }
        let k = self.kube.clone();
        self.spawn(async move {
            match k.get_json(&res, ns.as_deref(), &name).await {
                Ok(obj) => Msg::Prompt {
                    prompt: format!("Scale {} {name} to replicas", res.kind),
                    initial: obj["spec"]["replicas"].as_i64().unwrap_or(1).to_string(),
                    action: Action::Scale { res, ns, name },
                },
                Err(e) => Msg::Flash(Level::Error, e.to_string()),
            }
        });
    }

    /// Scan the object's images with trivy or grype, into a text view.
    fn scan_images(&mut self, res: Resource, ns: Option<String>, name: String) {
        let Some(scanner) = vulns::Scanner::find() else {
            return self.flash(Level::Error, "No scanner found: install trivy or grype (or set PODLIGHT_SCANNER)");
        };
        let id = self.open_text(format!("Vulnerabilities {} {name}", res.kind), TextKind::Describe);
        if let Some(t) = self.find_text(id) {
            t.lines = vec![format!("Scanning the images of {} {name} with {}...", res.kind, scanner.name())];
        }
        let k = self.kube.clone();
        self.spawn(async move {
            let obj = match k.get_json(&res, ns.as_deref(), &name).await {
                Ok(o) => o,
                Err(e) => return Msg::Text { id, result: Err(e.to_string()) },
            };
            let images = containers::images(&obj, &res.kind);
            let scans = images.iter().map(|i| vulns::scan(scanner, i));
            let results = futures::future::join_all(scans).await;
            let results: Vec<_> =
                images.into_iter().zip(results.into_iter().map(|r| r.map_err(|e| e.to_string()))).collect();
            Msg::Text { id, result: Ok(vulns::report(scanner, &results)) }
        });
    }

    fn begin_edit_containers(&mut self, res: Resource, ns: Option<String>, name: String, image: bool) {
        if self.denied() {
            return;
        }
        let k = self.kube.clone();
        self.spawn(async move {
            match k.get_json(&res, ns.as_deref(), &name).await {
                Ok(obj) => {
                    let names = containers::container_names(&obj, &res.kind);
                    if !image {
                        let rows = containers::resource_rows(&obj, &res.kind);
                        let target = match &ns {
                            Some(ns) => format!("{} {ns}/{name}", res.kind),
                            None => format!("{} {name}", res.kind),
                        };
                        let kind = res.kind.clone();
                        let action = Action::EditContainers { res, ns, name, names, image };
                        return Msg::Resources(Box::new(ResForm {
                            target,
                            kind,
                            orig: rows.clone(),
                            rows,
                            row: 0,
                            col: 0,
                            fresh: true,
                            action,
                        }));
                    }
                    let prompt = format!("Image for {} {name} (container=image, ...)", res.kind);
                    let initial = containers::images_text(&obj, &res.kind);
                    Msg::Prompt { prompt, initial, action: Action::EditContainers { res, ns, name, names, image } }
                }
                Err(e) => Msg::Flash(Level::Error, e.to_string()),
            }
        });
    }

    /// Resolve the target pod and a default port, then prompt for `local:remote`.
    fn begin_forward(&mut self, kind: String, ns: String, name: String, container: Option<String>) {
        let k = self.kube.clone();
        self.spawn(async move {
            match k.resolve_forward(&kind, &ns, &name, container.as_deref()).await {
                Ok((pod, _, Some(auto))) => {
                    Msg::AutoForward { ns, pod, target: format!("{}/{name}", kind.to_lowercase()), pairs: auto }
                }
                Ok((pod, port, None)) => Msg::Prompt {
                    prompt: format!("Port-forward {}/{name} as local:remote", kind.to_lowercase()),
                    initial: port.map(|p| format!("{}:{p}", default_local_port(p))).unwrap_or_default(),
                    action: Action::PortForward { ns, pod, target: format!("{}/{name}", kind.to_lowercase()) },
                },
                Err(e) => Msg::Flash(Level::Error, format!("Port-forward: {e}")),
            }
        });
    }

    /// Start a forward for each `local:remote` pair in `pairs`.
    fn forward_all(&mut self, ns: String, pod: String, target: String, pairs: &str) {
        let pairs = match k8s::parse_port_pairs(pairs) {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => return self.flash(Level::Error, "No ports given"),
            Err(e) => return self.flash(Level::Error, e.to_string()),
        };
        let mut started = Vec::new();
        for (local, remote) in pairs {
            if self.port_forwards.iter().any(|pf| pf.local == local) {
                return self.flash(Level::Error, format!("Port {local} is already forwarded (see :pf)"));
            }
            let tx = self.tx.clone();
            let on_error = move |e: String| {
                let _ = tx.send(Msg::Flash(Level::Error, e));
            };
            match self.kube.start_forward(&ns, &pod, local, remote, on_error) {
                Ok(task) => {
                    started.push(format!("127.0.0.1:{local} -> {remote}"));
                    self.port_forwards.push(PortForward {
                        ns: ns.clone(),
                        target: target.clone(),
                        pod: pod.clone(),
                        local,
                        remote,
                        started: chrono::Utc::now(),
                        task: task.abort_handle(),
                    });
                }
                Err(e) => return self.flash(Level::Error, format!("Port-forward: {e:#}")),
            }
        }
        self.flash(Level::Info, format!("Forwarding {} on {ns}/{pod} (:pf to manage)", started.join(", ")));
    }

    fn run_input(&mut self, action: Action, input: &str) {
        if !matches!(action, Action::PortForward { .. } | Action::Bench { .. } | Action::PromChart { .. })
            && self.denied()
        {
            return;
        }
        match action {
            Action::Scale { res, ns, name } => {
                let Ok(n) = input.parse::<i64>().map_err(|_| ()).and_then(|n| if n >= 0 { Ok(n) } else { Err(()) })
                else {
                    return self.flash(Level::Error, format!("Invalid replica count: {input:?}"));
                };
                let k = self.kube.clone();
                self.flash(Level::Info, format!("Scaling {} {name} to {n}...", res.kind));
                self.spawn(async move {
                    match k.scale(&res, ns.as_deref(), &name, n).await {
                        Ok(()) => Msg::Flash(Level::Info, format!("Scaled {} {name} to {n}", res.kind)),
                        Err(e) => Msg::Flash(Level::Error, format!("Scale failed: {e}")),
                    }
                });
            }
            Action::PromChart { kind, ns, name } => {
                let range = match prom::parse_range(input) {
                    Ok(r) => r,
                    Err(e) => return self.flash(Level::Error, e.to_string()),
                };
                let Some(queries) = prom::queries(&kind, &ns, &name) else { return };
                let label = if ns.is_empty() { name.clone() } else { format!("{ns}/{name}") };
                let id = self.open_text(format!("History {kind} {label} ({})", input.trim()), TextKind::Describe);
                if let Some(t) = self.find_text(id) {
                    t.lines = vec!["Querying Prometheus...".into()];
                }
                let k = self.kube.clone();
                self.spawn(async move {
                    let ep = match prom::locate(&k).await {
                        Ok(ep) => ep,
                        Err(e) => return Msg::Text { id, result: Err(e.to_string()) },
                    };
                    let end = chrono::Utc::now();
                    let start = end - range;
                    let step = range / prom::WIDTH as i32;
                    let runs = queries.iter().map(|(_, _, q)| prom::query_range(&k, &ep, q, start, end, step));
                    let results = futures::future::join_all(runs).await;
                    let mut lines =
                        vec![format!("{kind} {label} from {} (step {}s)", ep.describe(), step.num_seconds())];
                    for ((title, unit, query), r) in queries.iter().zip(results) {
                        lines.push(String::new());
                        match r {
                            Ok(points) => lines.extend(prom::render(title, *unit, &points, start, end)),
                            Err(e) => {
                                // The first failure is usually the connection; say so once.
                                if lines.len() == 2 {
                                    return Msg::Text { id, result: Err(format!("{}: {e:#}", ep.describe())) };
                                }
                                lines.push(format!("{title}: {e:#}"));
                            }
                        }
                        lines.push(format!("  {query}"));
                    }
                    Msg::Text { id, result: Ok(lines.join("\n")) }
                });
            }
            Action::Bench { port } => {
                let spec =
                    match bench::Spec::parse(port, input).and_then(|s| s.check_readonly(self.readonly).map(|()| s)) {
                        Ok(s) => s,
                        Err(e) => return self.flash(Level::Error, e.to_string()),
                    };
                let title = format!("Benchmark localhost:{port}{}", spec.path);
                let id = self.open_text(title, TextKind::Describe);
                if let Some(t) = self.find_text(id) {
                    t.lines = vec![format!("Running {}...", spec.prompt_text())];
                }
                self.spawn(async move {
                    let outcome = bench::run(spec.clone()).await;
                    Msg::Text { id, result: Ok(bench::report(&spec, &outcome)) }
                });
            }
            Action::CopyFiles { ns, pod, container } => {
                let (src, dst, upload) = match parse_copy(input) {
                    Ok(p) => p,
                    Err(e) => return self.flash(Level::Error, e),
                };
                // The pod side carries a leading `:`; kubectl wants `ns/pod:/path`.
                let remote = |p: &str| format!("{ns}/{pod}:{}", p.trim_start_matches(':'));
                let local = if upload { src.clone() } else { dst.clone() };
                let (src, dst) = if upload { (src, remote(&dst)) } else { (remote(&src), dst) };
                let mut cmd = self.kube.kubectl_base();
                cmd.extend(["cp".into(), src.clone(), dst.clone()]);
                if let Some(c) = container {
                    cmd.extend(["-c".into(), c]);
                }
                self.flash(Level::Info, format!("Copying {src} to {dst}..."));
                let ctx = self.kube.context.clone();
                self.spawn(async move {
                    let out = k8s::output_capped(&cmd).await;
                    let result = match &out {
                        Ok(o) if o.status.success() => "ok".to_string(),
                        Ok(o) => o.status.to_string(),
                        Err(e) => e.to_string(),
                    };
                    history::add_command(&ctx, &cmd, &result);
                    match out {
                        // kubectl cp exits 0 even when tar in the container finds nothing,
                        // so a download counts only if the destination now exists.
                        Ok(o) if o.status.success() && (upload || std::path::Path::new(&local).exists()) => {
                            Msg::Flash(Level::Info, format!("Copied {src} to {dst}"))
                        }
                        Ok(o) if o.status.success() => Msg::Flash(
                            Level::Error,
                            format!("Copy failed: nothing arrived at {local} (does {src} exist?)"),
                        ),
                        Ok(o) => {
                            let err = String::from_utf8_lossy(&o.stderr);
                            let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed").to_string();
                            Msg::Flash(Level::Error, format!("Copy failed: {first}"))
                        }
                        Err(e) => Msg::Flash(Level::Error, format!("kubectl: {e}")),
                    }
                });
            }
            Action::SaKubeconfig { ns, name } => {
                let Ok(hours) = input
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| ())
                    .and_then(|h| if (1..=24 * 365).contains(&h) { Ok(h) } else { Err(()) })
                else {
                    return self.flash(Level::Error, format!("Expected hours between 1 and 8760, got {input:?}"));
                };
                let k = self.kube.clone();
                let cluster = self.kube.cluster.clone();
                self.spawn(async move {
                    match k.sa_kubeconfig(&ns, &name, hours).await {
                        Ok(yaml) => match dump_file(&format!("kubeconfig-{cluster}-{ns}-{name}"), "yaml", &yaml) {
                            Ok(path) => Msg::Flash(
                                Level::Info,
                                format!("Wrote a kubeconfig for {ns}/{name}, valid {hours}h: {}", path.display()),
                            ),
                            Err(e) => Msg::Flash(Level::Error, format!("Writing the kubeconfig: {e}")),
                        },
                        Err(e) => Msg::Flash(Level::Error, format!("Token request failed: {e}")),
                    }
                });
            }
            Action::EditContainers { res, ns, name, names, image } => {
                let parsed = if image {
                    containers::parse_images(input, &names)
                } else {
                    containers::parse_resources(input, &names)
                };
                let patches = match parsed {
                    Ok(p) => p,
                    Err(e) => return self.flash(Level::Error, e.to_string()),
                };
                let what = if image { "image" } else { "resources" };
                let k = self.kube.clone();
                self.spawn(async move {
                    match containers::patch(&k, &res, ns.as_deref(), &name, patches, !image).await {
                        Ok(()) => Msg::Flash(Level::Info, format!("Updated the {what} of {} {name}", res.kind)),
                        Err(e) => Msg::Flash(Level::Error, format!("Changing {what} failed: {e}")),
                    }
                });
            }
            Action::PortForward { ns, pod, target } => self.forward_all(ns, pod, target, input),
            _ => self.run_action(action),
        }
    }

    fn run_action(&mut self, action: Action) {
        // Every action but a safe plugin changes something; confirm() already refused, this is a backstop.
        if self.readonly && !matches!(action, Action::Plugin { .. }) {
            return;
        }
        match action {
            Action::Delete { res, targets } => {
                let kind = res.kind.clone();
                self.bulk("Deleting", kind, targets, move |k, ns, name| {
                    let res = res.clone();
                    async move { k.delete(&res, ns.as_deref(), &name).await }
                });
            }
            Action::Restart { res, targets } => {
                let kind = res.kind.clone();
                self.bulk("Restarting", kind, targets, move |k, ns, name| {
                    let res = res.clone();
                    async move { k.restart(&res, ns.as_deref(), &name).await }
                });
            }
            Action::Drain { node } => {
                let k = self.kube.clone();
                self.flash(Level::Info, format!("Draining {node}..."));
                self.spawn(async move {
                    match k.drain(&node).await {
                        Ok(r) if r.failed.is_empty() => Msg::Flash(
                            Level::Info,
                            format!("Drained {node}: {} evicted, {} DaemonSet/static left", r.evicted, r.skipped),
                        ),
                        Ok(r) => Msg::Flash(
                            Level::Warn,
                            format!(
                                "Drain {node}: {} evicted, {} refused: {}",
                                r.evicted,
                                r.failed.len(),
                                r.failed.join("; ")
                            ),
                        ),
                        Err(e) => Msg::Flash(Level::Error, format!("Drain failed: {e}")),
                    }
                });
            }
            Action::TriggerCronJob { ns, name } => {
                let k = self.kube.clone();
                self.spawn(async move {
                    match k.trigger_cronjob(&ns, &name).await {
                        Ok(job) => Msg::Flash(Level::Info, format!("Created Job {job} from CronJob {name}")),
                        Err(e) => Msg::Flash(Level::Error, format!("Trigger failed: {e}")),
                    }
                });
            }
            Action::SuspendCronJob { ns, name, suspend } => {
                let k = self.kube.clone();
                self.spawn(async move {
                    let verb = if suspend { "Suspended" } else { "Resumed" };
                    match k.suspend_cronjob(&ns, &name, suspend).await {
                        Ok(()) => Msg::Flash(Level::Info, format!("{verb} CronJob {name}")),
                        Err(e) => Msg::Flash(Level::Error, format!("Suspend/resume failed: {e}")),
                    }
                });
            }
            Action::HelmRollback { ns, name, revision } => {
                let k = self.kube.clone();
                self.flash(Level::Info, format!("Rolling back {name} to revision {revision}..."));
                self.spawn(async move {
                    // `--` ends the flags, so no name can be read as one.
                    let args = ["rollback", "-n", &ns, "--", &name, &revision.to_string()].map(String::from);
                    match helm::cli(&k, &args).await {
                        Ok(_) => Msg::Flash(Level::Info, format!("Rolled back {name} to revision {revision}")),
                        Err(e) => Msg::Flash(Level::Error, format!("helm rollback: {e}")),
                    }
                });
            }
            Action::RolloutUndo { ns, deploy, rs } => {
                let k = self.kube.clone();
                self.spawn(async move {
                    match k.rollout_undo(&ns, deploy.as_deref(), rs.as_deref()).await {
                        Ok((d, rev)) => {
                            Msg::Flash(Level::Info, format!("Rolled back Deployment {d} to revision {rev}"))
                        }
                        Err(e) => Msg::Flash(Level::Error, format!("Rollback failed: {e}")),
                    }
                });
            }
            Action::External { cmd } => self.external = Some(cmd),
            Action::Plugin { cmd, background: false, .. } => self.external = Some(cmd),
            Action::Plugin { cmd, background: true, name } => {
                self.flash(Level::Info, format!("Running {name}..."));
                self.spawn(async move {
                    let out = k8s::output_capped(&cmd).await;
                    match out {
                        Ok(o) if o.status.success() => {
                            let text = String::from_utf8_lossy(&o.stdout);
                            let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("done");
                            Msg::Flash(Level::Info, format!("{name}: {first}"))
                        }
                        Ok(o) => {
                            let err = String::from_utf8_lossy(&o.stderr);
                            let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed");
                            Msg::Flash(Level::Error, format!("{name} ({}): {first}", o.status))
                        }
                        Err(e) => Msg::Flash(Level::Error, format!("{name}: {}: {e}", cmd[0])),
                    }
                });
            }
            Action::HelmUninstall { ns, name } => {
                let k = self.kube.clone();
                self.flash(Level::Info, format!("Uninstalling {name}..."));
                self.spawn(async move {
                    match helm::cli(&k, &["uninstall", "-n", &ns, "--", &name].map(String::from)).await {
                        Ok(_) => Msg::Flash(Level::Info, format!("Uninstalled {name}")),
                        Err(e) => Msg::Flash(Level::Error, format!("helm uninstall: {e}")),
                    }
                });
            }
            Action::Scale { .. }
            | Action::PortForward { .. }
            | Action::EditContainers { .. }
            | Action::SaKubeconfig { .. }
            | Action::CopyFiles { .. }
            | Action::Bench { .. }
            | Action::PromChart { .. } => {}
            Action::Apply { path } => {
                let mut cmd = self.kube.kubectl_base();
                cmd.extend(["apply".into(), "-f".into(), path.display().to_string()]);
                let ctx = self.kube.context.clone();
                self.flash(Level::Info, format!("Applying {}...", path.display()));
                self.spawn(async move {
                    let out = k8s::output_capped(&cmd).await;
                    let result = match &out {
                        Ok(o) if o.status.success() => "ok".to_string(),
                        Ok(o) => o.status.to_string(),
                        Err(e) => e.to_string(),
                    };
                    history::add_command(&ctx, &cmd, &result);
                    match out {
                        Ok(o) if o.status.success() => {
                            let out = String::from_utf8_lossy(&o.stdout);
                            Msg::Flash(Level::Info, out.lines().collect::<Vec<_>>().join("; "))
                        }
                        Ok(o) => {
                            let err = String::from_utf8_lossy(&o.stderr);
                            let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed").to_string();
                            Msg::Flash(Level::Error, format!("Apply failed: {first}"))
                        }
                        Err(e) => Msg::Flash(Level::Error, format!("kubectl: {e}")),
                    }
                });
            }
            Action::ForceFinalize { res, ns, name } => {
                let k = self.kube.clone();
                self.spawn(async move {
                    match k.force_finalize(&res, ns.as_deref(), &name).await {
                        Ok(f) => Msg::Flash(
                            Level::Info,
                            format!("Removed finalizers {} from {} {name}", f.join(", "), res.kind),
                        ),
                        Err(e) => Msg::Flash(Level::Error, format!("Force finalize failed: {e}")),
                    }
                });
            }
        }
    }

    /// `:web` opens the web UI (starting its server on 127.0.0.1 if needed);
    /// `:web stop` stops it. The server gets its own connection to the current
    /// context, and keeps read-only mode.
    fn web_command(&mut self, arg: Option<&str>) {
        match (arg, &self.web) {
            (Some("stop"), Some(w)) => {
                w.stop();
                self.web = None;
                self.flash(Level::Info, "Web UI stopped");
            }
            (Some("stop"), None) => self.flash(Level::Warn, "The web UI is not running"),
            (Some(other), _) => self.flash(Level::Error, format!("Usage: :web [stop] (not {other:?})")),
            (None, Some(w)) => {
                let url = w.url.clone();
                let _ = open_url(&url);
                self.flash(Level::Info, format!("Web UI: {url}"));
            }
            (None, None) => {
                let opts = crate::web::Options {
                    port: self.web_port,
                    readonly: self.readonly,
                    prices: self.prices.clone(),
                    weight: self.doctor_weight,
                    namespace: self.namespace.clone(),
                    config_path: self.config_path.clone(),
                };
                let kube = self.kube.clone();
                self.flash(Level::Info, "Starting the web UI…");
                self.spawn(async move { Msg::Web(crate::web::start(kube, opts).await.map_err(|e| format!("{e:#}"))) });
            }
        }
    }

    /// `:mcp` starts the MCP server (127.0.0.1, token) and shows its call log;
    /// `:mcp ro` starts it read-only; `:mcp stop` stops it. It gets its own
    /// connection to the current context, keeps read-only mode, and runs in the
    /// background until stopped or podlight exits.
    fn mcp_command(&mut self, arg: Option<&str>) {
        match (arg, &self.mcp) {
            (Some("tools"), _) => {
                if !matches!(self.views.last(), Some(View::Table(t)) if matches!(t.source, Source::McpTools)) {
                    self.push_table(Source::McpTools);
                }
            }
            (Some("stop" | "off"), Some(m)) => {
                m.stop();
                self.mcp = None;
                if let Some(w) = self.mcp_watch.take() {
                    w.abort();
                }
                self.flash(Level::Info, "MCP server stopped");
            }
            (Some("stop" | "off"), None) => self.flash(Level::Warn, "The MCP server is not running"),
            (Some("info"), Some(_)) => self.mcp_info(),
            (None | Some("log" | "calls" | "ro" | "readonly"), Some(_)) => self.open_mcp_view(),
            (None | Some("ro" | "readonly"), None) => {
                // Read the file again, so a change to its mcp section applies on
                // the next start. Its section only makes the server stricter, so
                // an error stops the start rather than being ignored.
                let cfg = match Config::read(self.config_path.as_deref()) {
                    Ok(c) => c.mcp,
                    Err(e) => {
                        return self.flash(
                            Level::Error,
                            format!("MCP server not started: the config file has an error: {e:#}"),
                        );
                    }
                };
                let opts = crate::mcp::Options {
                    port: self.mcp_port.unwrap_or(crate::mcp::DEFAULT_PORT),
                    readonly: self.readonly || arg.is_some(),
                    prices: self.prices.clone(),
                    weight: self.doctor_weight,
                    namespace: self.namespace.clone(),
                    config: Default::default(),
                    config_path: self.config_path.clone(),
                }
                .with_config(&cfg, self.mcp_port.is_some());
                let kube = self.kube.clone();
                self.flash(Level::Info, "Starting the MCP server…");
                self.spawn(async move { Msg::Mcp(crate::mcp::start(kube, opts).await.map_err(|e| format!("{e:#}"))) });
            }
            (Some("log" | "calls"), None) => self.open_mcp_view(),
            (Some(other), _) => {
                self.flash(Level::Error, format!("Usage: :mcp [ro|stop|log|info|tools] (not {other:?})"))
            }
        }
    }

    /// Keep the running server, and refresh its view on each call.
    pub fn set_mcp(&mut self, running: crate::mcp::Running) {
        self.mcp = Some(running);
        let tx = self.tx.clone();
        let mut rx = crate::mcp::log::subscribe();
        let task = tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                if tx.send(Msg::McpCall).is_err() {
                    break;
                }
            }
        });
        if let Some(old) = self.mcp_watch.replace(task.abort_handle()) {
            old.abort();
        }
    }

    /// The config file's mcp section, read again.
    fn mcp_settings(&self) -> Result<crate::config::McpConfig, String> {
        Config::read(self.config_path.as_deref()).map(|c| c.mcp).map_err(|e| format!("{e:#}"))
    }

    /// Read-only whatever the config says: `--readonly`, or the server's `:mcp ro`.
    fn mcp_forced_readonly(&self) -> bool {
        self.readonly || self.mcp.as_ref().is_some_and(|m| m.forced_readonly())
    }

    /// Every MCP tool, whether the config leaves it on, and what it does.
    fn mcp_tools_table(&mut self) -> TableData {
        let cfg = match self.mcp_settings() {
            Ok(c) => c,
            Err(e) => {
                self.flash(Level::Error, format!("The config file has an error, so nothing can be changed here: {e}"));
                self.config.mcp.clone()
            }
        };
        let on = crate::mcp::tools::enabled(&cfg.tools, &cfg.disable);
        let readonly = cfg.readonly || self.mcp_forced_readonly();
        let columns = ["STATUS", "TOOL", "ACCESS", "DESCRIPTION"]
            .iter()
            .map(|n| Column { name: n.to_string(), priority: 0 })
            .collect();
        let rows = crate::mcp::tools::catalog()
            .into_iter()
            .map(|(name, write, description)| {
                let status = match (on.contains(name), write && readonly) {
                    (false, _) => "off",
                    (true, true) => "off: read-only",
                    (true, false) => "on",
                };
                let first = description.split(". ").next().unwrap_or_default().trim_end_matches('.');
                Row {
                    name: name.to_string(),
                    cells: vec![status.into(), name.into(), if write { "write" } else { "read" }.into(), first.into()],
                    ..Default::default()
                }
            })
            .collect();
        TableData { columns, rows }
    }

    /// Save a changed mcp section, apply it to the running server, and redraw.
    fn mcp_save(&mut self, c: crate::config::McpConfig, what: String) {
        let Some(path) = self.config_path.clone() else {
            return self.flash(Level::Error, "No config file path: set PODLIGHT_CONFIG or HOME");
        };
        match crate::config::save_mcp(&path, &c) {
            Ok(cfg) => {
                let live = match &self.mcp {
                    Some(m) => {
                        m.apply(&cfg.mcp);
                        " The running server applies it now; agents see the new list when they list tools again."
                    }
                    None => "",
                };
                self.config = cfg;
                self.flash(Level::Info, format!("{what}, saved to {}.{live}", path.display()));
            }
            Err(e) => self.flash(Level::Error, format!("{e:#}")),
        }
        let i = self.views.len() - 1;
        self.load(i);
    }

    /// Change which tools are on; the config is rewritten by name.
    fn mcp_set_tools(&mut self, change: impl FnOnce(&mut std::collections::BTreeSet<&'static str>), what: String) {
        let c = match self.mcp_settings() {
            Ok(c) => c,
            Err(e) => return self.flash(Level::Error, format!("Not saved: the config file has an error: {e}")),
        };
        let mut on = crate::mcp::tools::enabled(&c.tools, &c.disable);
        change(&mut on);
        self.mcp_save(c.with_enabled(&on), what);
    }

    fn mcp_toggle_tool(&mut self, name: &str) {
        let Some((tool, _, _)) = crate::mcp::tools::catalog().into_iter().find(|(n, _, _)| *n == name) else { return };
        let was_on = self.mcp_settings().is_ok_and(|c| crate::mcp::tools::enabled(&c.tools, &c.disable).contains(tool));
        let what = format!("{tool} {}", if was_on { "off" } else { "on" });
        self.mcp_set_tools(
            |on| {
                if !on.remove(tool) {
                    on.insert(tool);
                }
            },
            what,
        );
    }

    fn mcp_toggle_writes(&mut self) {
        let writes: Vec<&'static str> =
            crate::mcp::tools::catalog().into_iter().filter(|(_, w, _)| *w).map(|(n, _, _)| n).collect();
        let any_on = self
            .mcp_settings()
            .is_ok_and(|c| writes.iter().any(|w| crate::mcp::tools::enabled(&c.tools, &c.disable).contains(w)));
        let what = format!("Every write tool {}", if any_on { "off" } else { "on" });
        self.mcp_set_tools(
            |on| {
                for w in &writes {
                    if any_on {
                        on.remove(w);
                    } else {
                        on.insert(w);
                    }
                }
            },
            what,
        );
    }

    fn mcp_all_on(&mut self) {
        let all = crate::mcp::tools::enabled(&[], &[]);
        self.mcp_set_tools(|on| *on = all, "Every tool on".into());
    }

    fn mcp_toggle_readonly(&mut self) {
        let c = match self.mcp_settings() {
            Ok(c) => c,
            Err(e) => return self.flash(Level::Error, format!("Not saved: the config file has an error: {e}")),
        };
        let readonly = !c.readonly;
        let mut what = format!("MCP read-only {}", if readonly { "on" } else { "off" });
        if !readonly && self.mcp_forced_readonly() {
            what.push_str(" in the config (the server stays read-only: --readonly or :mcp ro)");
        }
        self.mcp_save(crate::config::McpConfig { readonly, ..c }, what);
    }

    fn open_mcp_view(&mut self) {
        if !matches!(self.views.last(), Some(View::Table(t)) if matches!(t.source, Source::Mcp)) {
            self.views.truncate(1);
            self.push_table(Source::Mcp);
        }
    }

    /// How to connect an agent to the running MCP server.
    fn mcp_info(&mut self) {
        let Some(m) = &self.mcp else {
            return self.flash(Level::Warn, "The MCP server is not running (:mcp starts it)");
        };
        let text = [
            format!("podlight MCP server on {}", m.url),
            format!("Context {}, {}", m.context, if m.readonly() { "read-only" } else { "read and write" }),
            format!("Started {}, {} calls answered", history::local_time(m.started), crate::mcp::log::count()),
            {
                let (shown, off) = m.tools();
                let off =
                    if off > 0 { format!(", {off} turned off by mcp.tools / mcp.disable") } else { String::new() };
                format!("{shown} tools offered{off} (podlight mcp --list names them all)")
            },
            String::new(),
            "Claude Code (c in the MCP view copies it):".into(),
            format!("  {}", m.claude_command()),
            String::new(),
            "Other clients (.mcp.json, Claude Desktop, IDEs):".into(),
            m.client_config(),
            String::new(),
            "Clients that start the server themselves use stdio instead:".into(),
            "  podlight mcp --stdio [--context NAME] [--readonly]".into(),
            String::new(),
            "The token is kept in the state directory (or PODLIGHT_MCP_TOKEN), so this setup".into(),
            "keeps working after podlight restarts. :mcp stop stops the server.".into(),
        ]
        .join("\n");
        let id = self.open_text("MCP server".into(), TextKind::Describe);
        self.on_msg(Msg::Text { id, result: Ok(text) });
    }

    /// In read-only mode, refuse (with a message) anything that changes the cluster
    /// or runs commands in it. Every such path calls this first.
    fn denied(&mut self) -> bool {
        if self.readonly {
            self.flash(Level::Warn, "Read-only mode: changes and shells are disabled (--readonly)");
        }
        self.readonly
    }

    /// Ask before running `action`.
    fn confirm(&mut self, message: String, action: Action) {
        if self.denied() {
            return;
        }
        self.mode = Mode::Confirm { message, action, since: Instant::now() };
    }
}

/// How long after a confirm opens before `enter` answers it.
/// A list is reloaded no sooner than this after its last request…
const POLL_MIN: Duration = Duration::from_millis(1900);
/// …nor sooner than this many times as long as that request took.
const POLL_LOAD_FACTOR: u32 = 5;
const CONFIRM_SETTLE: Duration = Duration::from_millis(400);

/// What plugins match on for a table's rows: its resource, and a scope name.
fn plugin_scope(t: &TableView) -> (Option<&Resource>, String) {
    match &t.source {
        Source::List(q) => (Some(&q.resource), q.resource.plural.clone()),
        other => (None, TableView::crumb_of(other)),
    }
}

/// The table as shown (filter, sort, visible columns) in CSV.
fn table_csv(t: &TableView) -> String {
    let cols = t.visible_columns();
    let field = |s: &str| {
        if s.contains([',', '"', '\n']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
    };
    let line = |cells: Vec<&str>| cells.into_iter().map(field).collect::<Vec<_>>().join(",");
    let mut out = vec![line(cols.iter().map(|&i| t.data.columns[i].name.as_str()).collect())];
    for r in t.visible() {
        let row = &t.data.rows[r];
        out.push(line(cols.iter().map(|&i| row.cells.get(i).map(String::as_str).unwrap_or("")).collect()));
    }
    out.join("\n") + "\n"
}

/// Parse a copy prompt: `:/remote/path ./local` downloads, `./local :/remote/path`
/// uploads. Returns (source, destination, upload) with the `:` kept on the pod side.
fn parse_copy(input: &str) -> Result<(String, String, bool), String> {
    let parts: Vec<&str> = input.split_whitespace().collect();
    let [src, dst] = parts[..] else {
        return Err("expected SOURCE DEST, with a leading : on the pod path".into());
    };
    match (src.starts_with(':'), dst.starts_with(':')) {
        (true, false) => Ok((src.into(), dst.into(), false)),
        (false, true) => Ok((src.into(), dst.into(), true)),
        _ => Err("mark exactly one side as the pod path with a leading :".into()),
    }
}

/// Write `body` to `<dump dir>/<title>-<time>.<ext>` and return the path. The
/// dump dir is `$PODLIGHT_DUMP_DIR`, else `saved` in the state directory
/// (`~/.local/state/podlight/saved`), not the shared temp directory: saved
/// views can hold decoded Secrets and tokens. The dir is made 0700 and every
/// file 0600.
fn dump_file(title: &str, ext: &str, body: &str) -> std::io::Result<std::path::PathBuf> {
    let dir = std::env::var_os("PODLIGHT_DUMP_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| crate::mcp::log::state_dir().map(|d| d.join("saved")))
        .unwrap_or_else(|| std::env::temp_dir().join("podlight"));
    let stem: String =
        title.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect();
    let path = dir.join(format!("{stem}-{}.{ext}", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    let mut mkdir = std::fs::DirBuilder::new();
    mkdir.recursive(true);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        mkdir.mode(0o700);
        opts.mode(0o600);
    }
    mkdir.create(&dir)?;
    std::io::Write::write_all(&mut opts.open(&path)?, body.as_bytes())?;
    Ok(path)
}

/// Open a URL in the default browser.
pub fn open_url(url: &str) -> std::io::Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// `podlight-shell-<node>-<n>`, cut to the 63 characters a pod name allows.
fn node_shell_pod_name(node: &str, unique: i64) -> String {
    let suffix = format!("-{}", unique % 1_000_000);
    let prefix = "podlight-shell-";
    let room = 63 - prefix.len() - suffix.len();
    let node: String = node.to_lowercase().chars().take(room).collect();
    format!("{prefix}{}{suffix}", node.trim_end_matches(['-', '.']))
}

/// "5m", "1h".
fn fmt_window(secs: i64) -> String {
    if secs % 3600 == 0 { format!("{}h", secs / 3600) } else { format!("{}m", secs / 60) }
}

/// Append live CPU/MEM columns (before AGE) to pod and node tables.
fn add_metric_columns(m: &Metrics, kind: &str, data: &mut TableData) {
    if m.ready() {
        metrics::add_columns(&m.latest, kind, data);
    }
}

fn toggle_sort(t: &mut TableView, key: SortKey) {
    t.sort = match t.sort {
        Some((k, desc)) if k == key => Some((key, !desc)),
        _ => Some((key, false)),
    };
}

/// Rows of the history view, newest first.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_lists_poll_less_often() {
        let q = ListQuery {
            resource: k8s::builtin_resources().remove(0),
            namespace: None,
            label_selector: None,
            field_selector: None,
        };
        let mut t = TableView::new(1, Source::List(q));
        assert!(t.poll_due(), "never loaded");
        t.load_started = Some(Instant::now() - Duration::from_secs(2));
        t.load_took = Duration::from_millis(300);
        assert!(t.poll_due(), "a quick list polls every tick");
        t.load_took = Duration::from_secs(1);
        assert!(!t.poll_due(), "a 1s list waits 5s");
        t.load_started = Some(Instant::now() - Duration::from_secs(6));
        assert!(t.poll_due());
        assert!(TableView::new(2, Source::Contexts).poll_due(), "only lists back off");
    }

    #[test]
    fn target_descriptions() {
        assert_eq!(describe_targets("Deployment", &[(None, "web".into())]), "Deployment web");
        let two = [(None, "a".into()), (None, "b".into())];
        assert_eq!(describe_targets("Deployment", &two), "2 Deployments");
        assert_eq!(fmt_window(300), "5m");
        assert_eq!(fmt_window(3600), "1h");
        assert_eq!(node_shell_pod_name("Worker-1", 1_234_567), "podlight-shell-worker-1-234567");
        let long = node_shell_pod_name(&"n".repeat(100), 42);
        assert!(long.len() <= 63 && long.ends_with("-42"));
    }

    #[test]
    fn copy_prompt_and_csv() {
        assert_eq!(parse_copy(":/etc/hosts ./hosts"), Ok((":/etc/hosts".into(), "./hosts".into(), false)));
        assert_eq!(parse_copy("app.conf :/tmp/app.conf"), Ok(("app.conf".into(), ":/tmp/app.conf".into(), true)));
        assert!(parse_copy(":/a :/b").is_err());
        assert!(parse_copy("a b").is_err());
        assert!(parse_copy(":/a").is_err());

        let mut t = TableView::new(1, Source::Contexts);
        t.data = TableData {
            columns: ["NAME", "MSG"].map(|n| Column { name: n.into(), priority: 0 }).to_vec(),
            rows: vec![Row { cells: vec!["a".into(), "x, \"y\"".into()], ..Default::default() }],
        };
        assert_eq!(table_csv(&t), "NAME,MSG\na,\"x, \"\"y\"\"\"\n");
    }

    #[test]
    fn parses_row_filters() {
        assert_eq!(RowFilter::parse(""), RowFilter::None);
        assert_eq!(RowFilter::parse("Web"), RowFilter::Contains("web".into()));
        assert_eq!(RowFilter::parse("!Running"), RowFilter::Not("running".into()));
        assert_eq!(RowFilter::parse("-f wb"), RowFilter::Fuzzy("wb".into()));
        assert_eq!(RowFilter::parse("-l app=web,tier!=db"), RowFilter::Labels("app=web,tier!=db".into()));
        let cols: Vec<Column> = ["NAME", "READY", "STATUS"].map(|n| Column { name: n.into(), priority: 0 }).to_vec();
        let row = |ready: &str, status: &str| Row {
            cells: vec!["x".into(), ready.into(), status.into()],
            ..Default::default()
        };
        assert!(!is_fault(&cols, &row("1/1", "Running")));
        assert!(is_fault(&cols, &row("0/1", "Running")));
        assert!(is_fault(&cols, &row("0/1", "CrashLoopBackOff")));
        assert!(!is_fault(&cols, &row("0/1", "Completed")));
        assert!(is_fault(&cols, &row("", "Ready,SchedulingDisabled")));
    }

    #[test]
    fn palette_ranking() {
        // Substring beats scattered letters; earlier substring beats later.
        let sub = fuzzy_score("Restart web", "rest").unwrap();
        let scattered = fuzzy_score("Reset all", "rsal").unwrap();
        assert!(sub > scattered);
        assert!(fuzzy_score("Logs", "lo").unwrap() > fuzzy_score("Show logs", "lo").unwrap());
        assert_eq!(fuzzy_score("Delete pod", "xyz"), None);
        // Order matters for scattered matches.
        assert!(fuzzy_score("Open deployments", "odp").is_some());
        assert_eq!(fuzzy_score("Open deployments", "spo"), None);
    }
}
