//! Application state, key handling, and background task orchestration.
//!
//! `App` and the view types live here; its methods are split by concern
//! into the submodules below.

mod actions;
mod charts;
mod commands;
mod contexts;
mod edit;
mod gitops_actions;
pub use contexts::CtxOp;
pub use mouse::TableHit;
pub use tree::{XLine, XrayState};
mod complete;
mod how;
mod keys;
mod live;
mod load;
mod mouse;
mod msg;
mod notify;
mod servers;
mod tree;
pub use complete::MAX_SHOWN as MAX_COMPLETIONS;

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
    gitops, helm, history,
    k8s::{self, Column, Kube, ListQuery, LogSpec, LogTarget, Resource, Row, TableData},
    manifests,
    metrics::{self, Bounds, MetricKey, Metrics, PodScope, Snapshot},
    prom, pulses, rbac, relations, revdiff, timeline, vulns, why,
};

const MAX_LOG_LINES: usize = 10_000;
/// Image for ephemeral debug containers, unless PODLIGHT_DEBUG_IMAGE says otherwise.
pub(crate) const DEBUG_IMAGE: &str = "busybox:1.37";

/// The image for debug containers and node shells: `PODLIGHT_DEBUG_IMAGE`
/// (set but empty counts as unset), else [`DEBUG_IMAGE`].
pub(crate) fn debug_image() -> String {
    std::env::var("PODLIGHT_DEBUG_IMAGE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEBUG_IMAGE.into())
}
const FLASH_TTL: Duration = Duration::from_secs(5);
/// The update's flash stays longer: it is said once a run.
const UPDATE_FLASH_TTL: Duration = Duration::from_secs(15);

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
    Deprecations {
        id: u64,
        result: Result<Box<crate::deprecations::Report>, String>,
    },
    Rightsize {
        id: u64,
        loaded: Box<crate::rightsize::Loaded>,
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
    /// The connection's resource kinds, and the context they are of: one that
    /// answers after a context switch is of the old cluster and is dropped.
    Discovered {
        context: String,
        result: Result<Vec<Resource>, String>,
    },
    /// The server version, and the context it is of.
    Version {
        context: String,
        version: String,
    },
    /// The cluster's namespace names, for completion, and the context they are from.
    NsNames {
        context: String,
        result: Result<Vec<String>, String>,
    },
    /// The update check's answer: a newer release, if there is one.
    Update(Option<crate::update::Update>),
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
    /// The log view `id`'s lines run through a jq filter, in a process of its
    /// own: for a filter just entered (`entered`: the view's `jq_try` then; one
    /// entered there since, or the filter turned off, wins over it), or for
    /// lines that came after it.
    JqShaped {
        id: u64,
        entered: Option<u64>,
        key: LineKey,
        lines: Vec<String>,
        result: Result<Vec<crate::logjson::Shape>, String>,
    },
    /// A diff between two revisions, for the text view `id`.
    Diff {
        id: u64,
        result: Result<Box<revdiff::Diff>, String>,
    },
    /// Why a pod or workload is not running, for the text view `id`.
    Why {
        id: u64,
        result: Result<Box<why::Report>, String>,
    },
    /// What a drain of a node would do, for the text view `id`.
    DrainCheck {
        id: u64,
        result: Result<Box<crate::drain::Report>, String>,
    },
    /// A NetworkPolicy answer (a pod's policies, or a reach check) for the
    /// text view `id`, as (title, text).
    NetPol {
        id: u64,
        result: Result<(String, String), String>,
    },
    /// An xray tree, and what could not be listed.
    Xray {
        id: u64,
        seq: u64,
        result: Result<(Vec<crate::xray::Node>, Vec<String>), String>,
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
    /// [`Msg::Prompt`], and who manages the object it changes.
    ManagedPrompt {
        managed: Option<String>,
        prompt: String,
        initial: String,
        action: Action,
    },
    /// A context switch's connection, with the connection generation it was
    /// started as: only the latest switch's is used.
    Connected(u64, Result<Kube, String>),
    Flash(Level, String),
    /// A Warning event from the notifications' watch started as `generation`.
    Notify {
        generation: u64,
        problem: crate::notify::Problem,
    },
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
    /// Open helm values in the editor, then install or upgrade with them.
    HelmEdit(Box<HelmEdit>),
    /// A list was read; watch it from these versions ([`crate::watch`]).
    Watch {
        id: u64,
        seq: u64,
        targets: Vec<crate::watch::Target>,
        shape: crate::watch::Shape,
    },
    /// Changes from a list's watch (`kind`: the workload kind it watches).
    WatchRows {
        id: u64,
        seq: u64,
        kind: Option<String>,
        changes: Vec<crate::watch::Change>,
    },
    WatchEnd {
        id: u64,
        seq: u64,
        end: crate::watch::End,
    },
    /// Pods' recent warning events, for a pod list's WARN column.
    Warnings {
        id: u64,
        seq: u64,
        /// `None`: the events could not be listed.
        warnings: Option<std::collections::HashMap<(Option<String>, String), i64>>,
        /// From a watched list's 5s refresh (not from a list).
        refresh: bool,
    },
    /// When the TLS Secrets of `ns` expire, for a Secret list's EXPIRES column.
    Expires {
        id: u64,
        ns: Option<String>,
        /// `None`: the Secrets could not be listed.
        expires: Option<crate::doctor::Expiry>,
    },
    /// A page of a list read in pages: its rows, to add to those before it
    /// (the first page's replace them).
    TablePage {
        id: u64,
        seq: u64,
        table: TableData,
        first: bool,
        remaining: Option<u64>,
    },
    /// A list read in pages was cut short by a failed page, or read again
    /// whole after its `continue` token expired.
    ListNote {
        id: u64,
        seq: u64,
        incomplete: Option<String>,
        restarted: bool,
    },
    /// A list of several namespaces left these out (`ns: error`; empty = none).
    LeftOut {
        id: u64,
        /// The load this answers ([`TableView::load_seq`]).
        seq: u64,
        failed: Vec<String>,
    },
    /// Open ConfigMap or Secret data in the editor.
    DataEdit(Box<crate::data::Data>),
    /// A helm command ended: flash this and reload the helm views
    /// (and close the versions view of the release it changed, if on top).
    HelmDone(Level, String, Option<(String, String)>),
    /// Open a view found in the background.
    PushTable(Source),
    /// Ask before running an action prepared in the background.
    Confirm {
        message: String,
        action: Box<Action>,
    },
    /// Open a Helm release's history (the one a HelmRelease installs).
    OpenRelease {
        ns: String,
        name: String,
    },
    /// A timeline, for the table view `id`.
    Timeline {
        id: u64,
        result: Result<Box<timeline::Report>, String>,
    },
    /// Who manages what the open confirm (the one opened `since`) is about.
    ManagedNote {
        since: Instant,
        note: String,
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
    /// they would apply to the wrong cluster, so `App::spawn` drops them. So is
    /// a connection that a newer switch replaced while it was still logging in:
    /// the context picked last wins, not the one that answers last.
    fn acts_on_cluster(&self) -> bool {
        matches!(
            self,
            Msg::Connected(..)
                | Msg::Prompt { .. }
                | Msg::ManagedPrompt { .. }
                | Msg::ManagedNote { .. }
                | Msg::OpenRelease { .. }
                | Msg::Resources(_)
                | Msg::ConfirmExternal { .. }
                | Msg::HelmEdit(_)
                | Msg::DataEdit(_)
                | Msg::PushTable(_)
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
    /// How long it stays: [`FLASH_TTL`], longer for the update news.
    ttl: Duration,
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
    /// Charts in the added repositories (`helm search repo`), to install.
    Charts {
        term: String,
    },
    /// The added chart repositories.
    Repos,
    /// The versions of a release's chart, to upgrade it to one.
    HelmVersions {
        ns: String,
        name: String,
        chart: String,
        current: String,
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
    /// Deployments, statefulsets, daemonsets, jobs and cronjobs in one table
    /// (`None` = all namespaces).
    Workloads {
        namespace: Option<String>,
    },
    /// Argo CD's and Flux's objects (`None` = all namespaces).
    Gitops {
        namespace: Option<String>,
    },
    /// What changed and what broke, in order of time.
    Timeline(timeline::Query),
    /// The resources one of them manages.
    GitopsManaged {
        kind: gitops::Kind,
        ns: String,
        name: String,
    },
    /// The xray tree: every workload (`kind` `None`), every object of a
    /// kind, or one object (`name`), in a namespace (`None` = all).
    Xray {
        kind: Option<String>,
        namespace: Option<String>,
        name: Option<String>,
    },
    /// Pods that use a ConfigMap, Secret, PVC or ServiceAccount.
    UsedBy {
        ns: String,
        kind: String,
        name: String,
    },
    /// What an upgrade to `target` (`None`: the next minor) removes that
    /// something still uses (`namespace` `None` = all namespaces).
    Deprecations {
        target: Option<String>,
        namespace: Option<String>,
    },
    /// Requests suggested from measured usage (`namespace` `None` = all),
    /// over `window` when Prometheus answers.
    Rightsize {
        namespace: Option<String>,
        window: jiff::SignedDuration,
    },
}

#[derive(Clone, PartialEq, Debug)]
pub enum SortKey {
    Name,
    Age,
    Cpu,
    Mem,
    /// Any column, by its name (the index changes with wide columns).
    Column(String),
}

impl SortKey {
    /// The column it sorts by, as the table names it.
    pub fn column(&self) -> &str {
        match self {
            SortKey::Name => "NAME",
            SortKey::Age => "AGE",
            SortKey::Cpu => "CPU",
            SortKey::Mem => "MEM",
            SortKey::Column(c) => c,
        }
    }
}

/// A value that counts its changes: every mutable access bumps the version,
/// so what is computed from it (the rows a table shows) is computed again
/// only after it may have changed.
pub struct Versioned<T> {
    inner: T,
    version: u64,
}

impl<T> Versioned<T> {
    pub fn new(inner: T) -> Self {
        Self { inner, version: 0 }
    }

    pub fn version(&self) -> u64 {
        self.version
    }
}

impl<T> std::ops::Deref for Versioned<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T> std::ops::DerefMut for Versioned<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.version += 1;
        &mut self.inner
    }
}

/// What the rows a table shows were computed from.
struct VisibleKey {
    data: u64,
    filter: String,
    faults: bool,
    min_level: Severity,
    sort: Option<(SortKey, bool)>,
}

pub struct TableView {
    pub id: u64,
    pub source: Source,
    pub data: Versioned<TableData>,
    /// The rows shown, filtered and sorted, and what they were computed from:
    /// `visible` runs on every frame and key, and with thousands of rows the
    /// regex filter and the sort are too slow to repeat each time.
    visible_cache: std::cell::RefCell<Option<(VisibleKey, std::rc::Rc<[usize]>)>>,
    /// How many times the rows shown were computed, for the tests.
    #[cfg(test)]
    computed: std::cell::Cell<usize>,
    pub loaded: bool,
    pub error: Option<String>,
    pub filter: String,
    pub state: TableState,
    pub sort: Option<(SortKey, bool)>,
    pub wide: bool,
    /// The columns chosen for this list (config `columns:` or the `O` picker),
    /// by name, in order; `None` shows the server's (with `w` for wide ones).
    pub columns: Option<Vec<String>>,
    /// Doctor views: the latest scan, and the lowest severity shown.
    pub report: Option<Report>,
    pub min_level: Severity,
    /// Cost views: the latest estimate.
    pub cost: Option<CostReport>,
    /// The timeline shown, and the only kind of row kept (`c`, `W`).
    pub timeline: Option<Box<timeline::Report>>,
    pub timeline_keep: Option<timeline::What>,
    /// Deprecated APIs views: the latest report.
    pub deprecations: Option<crate::deprecations::Report>,
    /// Right-size views: what was loaded, the metrics-server sampler, the report.
    pub rightsize: Option<Box<crate::rightsize::Live>>,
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
    /// Namespaces of a set that the last load left out (`ns: error`), flashed when this changes.
    left_out: Vec<String>,
    /// How a resource list keeps up to date: its watches, or polling.
    pub live: Live,
    /// The rows as listed and watched, before WARN and CPU/MEM are added to `data`.
    base: TableData,
    /// Pod lists: warning events per pod, for WARN.
    warnings: Option<std::collections::HashMap<(Option<String>, String), i64>>,
    /// Secret lists shown wide: when TLS certificates expire, for the
    /// namespace scope they were read for, and when they were read.
    expires: Option<(Option<String>, crate::doctor::Expiry)>,
    /// When EXPIRES was last asked for, and for which namespace (also after a failure).
    expires_at: Option<(Option<String>, Instant)>,
    expires_inflight: bool,
    watches: Watches,
    /// The list being read in pages: stopped when the view loads again or goes.
    load_task: Watches,
    /// While a list's pages are still coming: the rows so far, and the
    /// server's count of the rest when it gives one.
    pub paging: Option<(usize, Option<u64>)>,
    /// A later page failed: the rows are those before it.
    pub incomplete: bool,
    /// The view has had a whole list: a reload keeps showing it until the new
    /// one is whole, rather than shrinking to a page.
    whole: bool,
    /// When the pages coming in were last drawn: at most a few times a second.
    page_drawn: Option<Instant>,
    /// The query [`Self::whole`] is about: another one shows its pages again.
    whole_for: String,
    /// Said already: a list cut short, a list read again whole.
    was_incomplete: bool,
    noted_restart: bool,
    /// Watches that failed in a row, and when to try again.
    watch_fails: u32,
    retry_at: Option<Instant>,
    /// When the watches started (a resync lists again after [`RESYNC`]), and
    /// when WARN and CPU/MEM were last refreshed.
    watched_at: Option<Instant>,
    decorated_at: Option<Instant>,
    /// A WARN refresh is running (one at a time).
    warnings_inflight: bool,
    /// Why this list polls instead of watching (the server refused).
    no_watch: Option<String>,
    /// Its watches were stopped under another view: list again when on top.
    resume: bool,
    /// Where it was drawn last, for the mouse.
    pub hit: Option<TableHit>,
    /// The xray view's tree; its rows are the tree's visible lines.
    pub xray: Option<Box<XrayState>>,
}

/// How a list is kept up to date.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Live {
    #[default]
    Poll,
    Watching,
    Reconnecting,
}

/// A list's watch tasks, stopped when dropped.
#[derive(Default)]
pub(crate) struct Watches(Vec<tokio::task::AbortHandle>);

impl Watches {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for Watches {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

impl TableView {
    /// Does switching the namespace reload this view? (`0`-`9` only act there.)
    pub fn follows_namespace(&self) -> bool {
        match &self.source {
            Source::List(q) => q.resource.namespaced,
            Source::Workloads { .. } | Source::Gitops { .. } => true,
            Source::Xray { name, .. } => name.is_none(),
            _ => false,
        }
    }

    fn new(id: u64, source: Source) -> Self {
        let xray = match &source {
            Source::Xray { name, .. } => Some(Box::new(XrayState::new(name.is_some()))),
            _ => None,
        };
        Self {
            id,
            source,
            data: Versioned::new(TableData::default()),
            visible_cache: Default::default(),
            #[cfg(test)]
            computed: Default::default(),
            loaded: false,
            error: None,
            filter: String::new(),
            state: TableState::default().with_selected(0),
            sort: None,
            wide: false,
            columns: None,
            report: None,
            min_level: Severity::Info,
            cost: None,
            deprecations: None,
            timeline: None,
            timeline_keep: None,
            rightsize: None,
            marked: BTreeSet::new(),
            faults: false,
            saved_selector: None,
            inflight: false,
            load_seq: 0,
            load_started: None,
            load_took: Duration::ZERO,
            left_out: Vec::new(),
            live: Live::Poll,
            base: TableData::default(),
            warnings: None,
            expires: None,
            expires_at: None,
            expires_inflight: false,
            watches: Watches::default(),
            load_task: Watches::default(),
            paging: None,
            incomplete: false,
            whole: false,
            page_drawn: None,
            whole_for: String::new(),
            was_incomplete: false,
            noted_restart: false,
            watch_fails: 0,
            retry_at: None,
            watched_at: None,
            decorated_at: None,
            warnings_inflight: false,
            no_watch: None,
            resume: false,
            hit: None,
            xray,
        }
    }

    /// How the title says the list keeps up to date (resource lists only).
    pub fn refresh_label(&self) -> Option<String> {
        if matches!(self.source, Source::Xray { .. }) {
            let every = (self.load_took * POLL_LOAD_FACTOR).max(tree::XRAY_EVERY);
            return Some(format!("every {}s", every.as_secs_f64().round() as u64));
        }
        let (Source::List(_) | Source::Workloads { .. }) = self.source else { return None };
        if let Some((n, rest)) = self.paging {
            return Some(match rest {
                Some(r) => format!("loading {n} of ~{}", n as u64 + r),
                None => "loading…".into(),
            });
        }
        if self.incomplete {
            return Some("incomplete".into());
        }
        Some(match self.live {
            Live::Watching => "live".into(),
            Live::Reconnecting => "reconnecting".into(),
            Live::Poll => {
                let every = (self.load_took * POLL_LOAD_FACTOR).max(POLL_MIN);
                format!("every {}s", every.as_secs_f64().round().max(2.0) as u64)
            }
        })
    }

    /// Show new rows, keeping the cursor on its object and only marks that still exist.
    fn replace_data(&mut self, data: TableData) {
        let key = self.selected().map(|r| self.row_key(r));
        self.marked.retain(|m| data.rows.iter().any(|r| r.namespace == m.0 && r.name == m.1));
        *self.data = data;
        self.select_by_key(key);
    }

    /// `data` from `base`: WARN for pods, CPU/MEM from the latest metrics.
    fn decorate(&mut self, m: &Metrics) {
        let mut data = self.base.clone();
        if let Some(w) = &self.warnings {
            events::add_warn_column(&mut data, w);
        }
        if let (Source::List(q), Some((ns, e))) = (&self.source, &self.expires)
            && doctor::is_secrets(&q.resource)
            && *ns == q.namespace
        {
            doctor::add_expires_column(&mut data, e, jiff::Timestamp::now());
        }
        if let Source::List(q) = &self.source {
            add_metric_columns(m, &q.resource.kind, &mut data);
        }
        self.decorated_at = Some(Instant::now());
        self.replace_data(data);
    }

    /// Whether the 2s tick should reload this list. A list that took long
    /// (thousands of pods, a slow API server) waits several times as long as
    /// it took, so polling never keeps the API server or podlight busy.
    fn poll_due(&self) -> bool {
        if matches!(self.source, Source::Xray { .. }) {
            let every = (self.load_took * POLL_LOAD_FACTOR).max(tree::XRAY_EVERY);
            return self.load_started.is_none_or(|at| at.elapsed() >= every);
        }
        if matches!(self.source, Source::Gitops { .. }) {
            return self
                .load_started
                .is_none_or(|at| at.elapsed() >= (self.load_took * POLL_LOAD_FACTOR).max(POLL_MIN));
        }
        let (Source::List(_) | Source::Workloads { .. }) = self.source else { return true };
        match self.live {
            Live::Watching => return false,
            Live::Reconnecting => return self.retry_at.is_none_or(|at| Instant::now() >= at),
            Live::Poll => {}
        }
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
            Source::Workloads { namespace } => format!("Workloads({})", namespace.as_deref().unwrap_or("all")),
            Source::Gitops { namespace } => format!("GitOps({})", namespace.as_deref().unwrap_or("all")),
            Source::Timeline(q) => match self.timeline_keep {
                Some(k) => format!("{} {}s only", q.title(), k.name()),
                None => q.title(),
            },
            Source::GitopsManaged { kind, ns, name } => format!("Managed by {} {ns}/{name}", kind.name()),
            Source::Xray { kind, namespace, name } => {
                let ns = namespace.as_deref().unwrap_or("all");
                let what = match (kind, name) {
                    (Some(k), Some(n)) => format!(" {k} {n}"),
                    (Some(k), None) => format!(
                        " {}",
                        crate::xray::ROOT_KINDS.iter().find(|(x, _)| x == k).map_or(k.as_str(), |(_, p)| p)
                    ),
                    _ => String::new(),
                };
                let mut title = format!("Xray{what}({ns})");
                if let Some(x) = self.xray.as_ref().filter(|x| !x.no_access.is_empty()) {
                    title.push_str(&format!(" no access: {}", x.no_access.join(",")));
                }
                title
            }
            Source::HelmHistory { ns, name } => format!("History({ns}/{name})"),
            Source::Charts { term } if term.is_empty() => "Charts".into(),
            Source::Charts { term } => format!("Charts({term})"),
            Source::Repos => "Repositories".into(),
            Source::HelmVersions { ns, name, chart, .. } => format!("Versions({chart}) for {ns}/{name}"),
            Source::UsedBy { ns, kind, name } => format!("UsedBy({kind} {ns}/{name})"),
            Source::Deprecations { target, namespace } => {
                let ns = namespace.as_deref().unwrap_or("all");
                match &self.deprecations {
                    Some(r) => format!("{} ({ns})", r.title()),
                    None => format!("Deprecated APIs → {} ({ns})", target.as_deref().unwrap_or("next")),
                }
            }
            Source::Rightsize { namespace, window } => match self.rightsize.as_ref().and_then(|r| r.report.as_ref()) {
                Some(r) => r.title(),
                None => format!(
                    "Right-size ({}) · {}",
                    namespace.as_deref().unwrap_or("all"),
                    crate::rightsize::fmt_span(*window)
                ),
            },
            Source::Rbac(q) => q.title(),
            Source::Dir(p) if manifests::is_kustomization(p) => format!("Dir({}) (kustomize)", p.display()),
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
            Source::Workloads { .. } => "workloads".into(),
            Source::Gitops { .. } => "gitops".into(),
            Source::GitopsManaged { .. } => "managed".into(),
            Source::Timeline(_) => "timeline".into(),
            Source::Xray { .. } => "xray".into(),
            Source::HelmHistory { .. } => "history".into(),
            Source::Charts { .. } => "charts".into(),
            Source::Repos => "repos".into(),
            Source::HelmVersions { .. } => "versions".into(),
            Source::UsedBy { .. } => "used-by".into(),
            Source::Deprecations { .. } => "deprecations".into(),
            Source::Rightsize { .. } => "rightsize".into(),
            Source::Events(_) => "events".into(),
            Source::Rbac(_) => "rbac".into(),
            Source::Dir(_) => "dir".into(),
        }
    }

    pub fn visible_columns(&self) -> Vec<usize> {
        if let Some(names) = &self.columns {
            let pos = |n: &str| self.data.columns.iter().position(|c| c.name.eq_ignore_ascii_case(n));
            let mut idx: Vec<usize> = names.iter().filter_map(|n| pos(n)).collect();
            // podlight's own NAMESPACE column (several or all namespaces) is always first.
            if let Some(ns) = pos("NAMESPACE").filter(|i| !idx.contains(i)) {
                idx.insert(0, ns);
            }
            if idx.iter().any(|&i| self.data.columns[i].name != "NAMESPACE") {
                return idx;
            }
        }
        (0..self.data.columns.len()).filter(|&i| self.wide || self.data.columns[i].priority == 0).collect()
    }

    /// Indices of rows after filtering and sorting, computed again only when
    /// the data, the filter, the faults toggle, the doctor level or the sort
    /// changed. Shared, so the many calls in a frame copy nothing.
    pub fn visible(&self) -> std::rc::Rc<[usize]> {
        // The tree filters itself and keeps its order.
        if self.xray.is_some() {
            return (0..self.data.rows.len()).collect();
        }
        let same = |k: &VisibleKey| {
            k.data == self.data.version()
                && k.filter == self.filter
                && k.faults == self.faults
                && k.min_level == self.min_level
                && k.sort == self.sort
        };
        if let Some((k, rows)) = self.visible_cache.borrow().as_ref()
            && same(k)
        {
            return rows.clone();
        }
        #[cfg(test)]
        self.computed.set(self.computed.get() + 1);
        let rows: std::rc::Rc<[usize]> = self.compute_visible().into();
        let key = VisibleKey {
            data: self.data.version(),
            filter: self.filter.clone(),
            faults: self.faults,
            min_level: self.min_level,
            sort: self.sort.clone(),
        };
        *self.visible_cache.borrow_mut() = Some((key, rows.clone()));
        rows
    }

    fn compute_visible(&self) -> Vec<usize> {
        let filter = RowFilter::parse(&self.filter);
        let mut scores = std::collections::HashMap::new();
        let mut idx: Vec<usize> = (0..self.data.rows.len())
            .filter(|&i| {
                let row = &self.data.rows[i];
                let has = |re: &regex::Regex| row.cells.iter().any(|c| re.is_match(c));
                match &filter {
                    RowFilter::None | RowFilter::Labels(_) => true,
                    RowFilter::Match(re) => has(re),
                    RowFilter::NotMatch(re) => !has(re),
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
        if let Some((key, desc)) = &self.sort {
            let (rows, desc) = (&self.data.rows, *desc);
            let col = self.data.columns.iter().position(|c| c.name == key.column());
            let mode = CellOrder::of(idx.iter().filter_map(|&i| col.and_then(|c| rows[i].cells.get(c))));
            idx.sort_by(|&a, &b| {
                let o = match key {
                    SortKey::Name => rows[a].name.cmp(&rows[b].name),
                    // Newest first when ascending by age.
                    SortKey::Age => rows[b].created.cmp(&rows[a].created),
                    // Heaviest first.
                    SortKey::Cpu => rows[b].cpu.partial_cmp(&rows[a].cpu).unwrap_or(std::cmp::Ordering::Equal),
                    SortKey::Mem => rows[b].mem.partial_cmp(&rows[a].mem).unwrap_or(std::cmp::Ordering::Equal),
                    SortKey::Column(_) => {
                        let cell = |r: usize| col.and_then(|c| rows[r].cells.get(c)).map_or("", String::as_str);
                        return compare_cells(mode, cell(a), cell(b), desc);
                    }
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

    /// What keeps a row selected across reloads: its namespace and name, and
    /// in the workloads view its kind too (a Deployment and a StatefulSet
    /// may share a name).
    pub fn row_key(&self, r: &Row) -> (Option<String>, String) {
        match self.source {
            Source::Workloads { .. } | Source::Gitops { .. } | Source::GitopsManaged { .. } => {
                let kind = self.data.columns.iter().position(|c| c.name == "KIND").and_then(|i| r.cells.get(i));
                (r.namespace.clone(), format!("{}/{}", kind.map_or("", String::as_str), r.name))
            }
            _ => (r.namespace.clone(), r.name.clone()),
        }
    }

    /// Show a right-size report, keeping the selected row.
    pub(crate) fn show_rightsize(&mut self, report: crate::rightsize::Report) {
        let key = self.selected().map(|r| (r.namespace.clone(), r.name.clone()));
        *self.data = report.to_table();
        if let Some(live) = self.rightsize.as_mut() {
            live.report = Some(report);
        }
        self.select_by_key(key);
    }

    fn select_by_key(&mut self, key: Option<(Option<String>, String)>) {
        let vis = self.visible();
        let pos = key.and_then(|k| vis.iter().position(|&i| self.row_key(&self.data.rows[i]) == k));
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
    /// A diff between revisions: `+`, `-` and `@@` lines colored.
    Diff,
    /// Why a pod or workload is not running: findings colored by severity.
    Why,
    /// What a drain of a node would do: findings colored by severity.
    Drain,
    /// NetworkPolicies of a pod, or whether one pod may reach another.
    NetPol,
}

/// What a NetworkPolicy view works out again on ctrl-r.
#[derive(Clone, Debug)]
pub enum NetTarget {
    /// The policies of a pod, as (namespace, name).
    Pod(String, String),
    /// Whether pod `from` may reach pod `to` on `port` (`80`, `53/udp`, `http`).
    Reach { from: (String, String), to: (String, String), port: String },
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
    /// Logs: the line on top when `/` was pressed, to come back to when the
    /// filter is cleared or matches nothing.
    pub filter_anchor: Option<usize>,
    /// Where the text came from, for ctrl-k.
    pub how: Vec<Item>,
    /// Logs: JSON lines indented (`J`), and the jq filter (`|`).
    pub pretty: bool,
    pub jq: Option<String>,
    /// The jq prompt's last `enter` here (an `App::jq_try` number): a filter
    /// still being tried applies only if it is that one.
    pub jq_try: u64,
    /// Lines of this view are being run through jq, since when.
    jq_busy: bool,
    jq_at: Option<Instant>,
    /// The line to have on top once the filter has run on the lines.
    jq_anchor: Option<usize>,
    /// Diffs: what `u` rolls back to (the left-hand revision).
    pub rollback: Option<revdiff::Rollback>,
    /// Why views: what is checked again on ctrl-r.
    pub why: Option<(why::Kind, String, String)>,
    /// Drain views: the node, and what its confirm adds once checked.
    pub drain: Option<(String, Option<String>)>,
    /// NetworkPolicy views: what is worked out again on ctrl-r.
    pub netpol: Option<NetTarget>,
    /// Bumped when `lines` change, so the shaped JSON view is built again.
    pub version: u64,
    shaped: std::cell::RefCell<Option<(ShapeKey, std::rc::Rc<JsonRows>)>>,
    /// Each line as shaped (by its text as shown), so new lines are the only
    /// ones parsed and run through jq; cleared when what shapes them changes.
    line_shapes: std::cell::RefCell<(LineKey, std::collections::HashMap<String, std::rc::Rc<crate::logjson::Shape>>)>,
    task: Option<AbortHandle>,
}

/// What the JSON view of a log was built from.
#[derive(PartialEq)]
struct ShapeKey {
    version: u64,
    len: usize,
    pretty: bool,
    jq: Option<String>,
    timestamps: bool,
    search: String,
}

/// What shapes a line in the JSON view, besides its text.
#[derive(PartialEq, Default, Clone)]
pub struct LineKey {
    tagged: bool,
    pretty: bool,
    jq: Option<String>,
}

/// A log's lines shaped for the JSON view (`J`, `|`), with each screen row's place.
pub struct JsonRows {
    pub shaped: crate::logjson::Shaped,
    /// (entry, row in it) for each row on screen.
    pub flat: Vec<(usize, usize)>,
    /// Lines the jq filter has not run on yet.
    pub waiting: usize,
}

impl JsonRows {
    pub fn row(&self, k: usize) -> &crate::logjson::Row {
        let (e, r) = self.flat[k];
        &self.shaped.entries[e].rows[r]
    }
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
            filter_anchor: None,
            task: None,
            how: Vec::new(),
            pretty: false,
            jq: None,
            jq_try: 0,
            jq_busy: false,
            jq_at: None,
            jq_anchor: None,
            rollback: None,
            why: None,
            netpol: None,
            drain: None,
            version: 0,
            shaped: Default::default(),
            line_shapes: Default::default(),
        }
    }

    /// Whether lines go through the JSON view: logs with `J` or a jq filter on.
    pub fn json_mode(&self) -> bool {
        self.kind == TextKind::Logs && (self.pretty || self.jq.is_some())
    }

    /// What shapes this view's lines now.
    fn line_key(&self) -> LineKey {
        LineKey { tagged: self.log.as_ref().is_some_and(|l| l.tagged()), pretty: self.pretty, jq: self.jq.clone() }
    }

    /// The lines, as shown, that the jq filter has not run on.
    fn unshaped(&self) -> Vec<String> {
        if self.jq.is_none() || !self.json_mode() || self.json_rows().waiting == 0 {
            return Vec::new();
        }
        let cache = self.line_shapes.borrow();
        let mut seen = std::collections::HashSet::new();
        let new = |l: &&str| !cache.1.contains_key(*l) && seen.insert(l.to_string());
        self.lines.iter().map(|l| self.display(l)).filter(new).map(str::to_string).collect()
    }

    /// Keep what jq gave for `lines`, if they are still shaped that way.
    fn take_shapes(&mut self, key: LineKey, lines: Vec<String>, shapes: Vec<crate::logjson::Shape>) {
        if key != self.line_key() {
            return;
        }
        // Where the view is now: the user may have scrolled while jq ran.
        let place = match self.jq_anchor.take() {
            _ if self.follow => None,
            Some(line) => Some((line, 0)),
            None => self.place(),
        };
        let cache = self.line_shapes.get_mut();
        if cache.0 != key {
            *cache = (key, std::collections::HashMap::new());
        }
        cache.1.extend(lines.into_iter().zip(shapes.into_iter().map(std::rc::Rc::new)));
        *self.shaped.get_mut() = None;
        if let Some((line, within)) = place {
            self.go_to(line, within);
        }
    }

    /// What to say about lines that a copy or a saved file leaves out, as jq has
    /// not run on them; an error when it ran on none yet.
    fn left_out(&self) -> Result<String, ()> {
        match if self.json_mode() { self.json_rows().waiting } else { 0 } {
            0 => Ok(String::new()),
            n if n == self.lines.len() => Err(()),
            n => Ok(format!(" (without the newest {n}, which jq is still running on)")),
        }
    }

    /// Whether jq has not run on this line yet.
    fn is_waiting(&self, line: usize) -> bool {
        self.jq.is_some()
            && self.json_mode()
            && self.json_rows().waiting > 0
            && self.lines.get(line).is_some_and(|l| !self.line_shapes.borrow().1.contains_key(self.display(l)))
    }

    /// The JSON view's rows, built again only when what they come from changed.
    pub fn json_rows(&self) -> std::rc::Rc<JsonRows> {
        let key = ShapeKey {
            version: self.version,
            len: self.lines.len(),
            pretty: self.pretty,
            jq: self.jq.clone(),
            timestamps: self.timestamps,
            search: self.search.clone(),
        };
        if let Some((k, rows)) = self.shaped.borrow().as_ref()
            && *k == key
        {
            return rows.clone();
        }
        let filter = self.line_filter();
        let lkey = self.line_key();
        let mut cache = self.line_shapes.borrow_mut();
        let old = if cache.0 == lkey { std::mem::take(&mut cache.1) } else { std::collections::HashMap::new() };
        let mut now = std::collections::HashMap::with_capacity(self.lines.len());
        let mut waiting = 0;
        let shapes: Vec<_> = self
            .lines
            .iter()
            .map(|l| {
                let l = self.display(l);
                let shape = match now.get(l).or_else(|| old.get(l)) {
                    Some(s) => std::rc::Rc::clone(s),
                    // jq runs elsewhere (`App::sync_jq`), and gives them to `take_shapes`.
                    None if lkey.jq.is_some() => {
                        waiting += 1;
                        return (l, std::rc::Rc::new(crate::logjson::Shape::Waiting));
                    }
                    None => std::rc::Rc::new(crate::logjson::shape_line(l, lkey.tagged, lkey.pretty, None)),
                };
                now.insert(l.to_string(), shape.clone());
                (l, shape)
            })
            .collect();
        *cache = (lkey, now);
        let shaped = crate::logjson::assemble(shapes, |l| filter.as_ref().is_none_or(|f| f.hit(l)));
        let flat =
            shaped.entries.iter().enumerate().flat_map(|(e, en)| (0..en.rows.len()).map(move |r| (e, r))).collect();
        let rows = std::rc::Rc::new(JsonRows { shaped, flat, waiting });
        *self.shaped.borrow_mut() = Some((key, rows.clone()));
        rows
    }

    /// The text on screen, as `Y` copies it and `ctrl-s` saves it: in logs, the
    /// lines the filter keeps (and the JSON view's rows); `raw` keeps their timestamps.
    pub fn shown_text(&self, raw: bool) -> String {
        if self.json_mode() && raw && !self.timestamps {
            // With the timestamps in front, the filter still reading the lines without them.
            let filter = self.line_filter();
            if self.jq.is_some() {
                self.json_rows();
                let cache = self.line_shapes.borrow();
                let mut out = Vec::new();
                for l in &self.lines {
                    let shown = self.display(l);
                    let Some(crate::logjson::Shape::Outs(outs)) = cache.1.get(shown).map(|s| &**s) else { continue };
                    for (_, rows) in outs.iter().filter(|(flat, _)| filter.as_ref().is_none_or(|f| f.hit(flat))) {
                        let text = rows.iter().map(crate::logjson::row_text).collect::<Vec<_>>().join("\n");
                        out.push(format!("{}{text}", &l[..l.len() - shown.len()]));
                    }
                }
                return out.join("\n");
            }
            let keep = |l: &str| filter.as_ref().is_none_or(|f| f.hit(k8s::strip_timestamp(l)));
            let tagged = self.log.as_ref().is_some_and(|l| l.tagged());
            let shaped = crate::logjson::shape(self.lines.iter().map(String::as_str), tagged, self.pretty, None, keep);
            return shaped.text();
        }
        if self.json_mode() {
            return self.json_rows().shaped.text();
        }
        let line = |i: usize| if raw { self.lines[i].as_str() } else { self.display(&self.lines[i]) };
        self.shown().into_iter().map(line).collect::<Vec<_>>().join("\n")
    }

    /// A line as shown: log timestamps are hidden unless toggled on.
    pub fn display<'a>(&self, line: &'a str) -> &'a str {
        if self.kind == TextKind::Logs && !self.timestamps { k8s::strip_timestamp(line) } else { line }
    }

    /// Indices of the lines on screen. In logs, `/` keeps only the lines that
    /// match (`!` the ones that don't); other text views show every line and
    /// `/` only searches.
    /// With the JSON view on, an index per row on screen (a line shaped into
    /// several rows, or giving several jq outputs, appears once per row).
    pub fn shown(&self) -> Vec<usize> {
        if self.json_mode() {
            let rows = self.json_rows();
            return rows.flat.iter().map(|&(e, _)| rows.shaped.entries[e].line).collect();
        }
        match self.line_filter() {
            Some(f) if self.kind == TextKind::Logs => {
                (0..self.lines.len()).filter(|&i| f.hit(self.display(&self.lines[i]))).collect()
            }
            _ => (0..self.lines.len()).collect(),
        }
    }

    /// The `/` text as a line matcher, if there is one. Logs read it as a
    /// filter (`!` inverts it, spaces around the whole text are dropped, as in
    /// the web UI and MCP); YAML and describe search for it exactly as typed.
    pub fn line_filter(&self) -> Option<LineFilter> {
        if self.kind == TextKind::Logs { LineFilter::parse(&self.search) } else { LineFilter::search(&self.search) }
    }

    pub fn max_scroll(&self) -> usize {
        self.max_scroll_of(self.shown().len())
    }

    /// The last scroll position for `n` lines on screen.
    pub fn max_scroll_of(&self, n: usize) -> usize {
        n.saturating_sub(self.height)
    }

    /// The line at the top of the screen, as an index into all lines, so the
    /// place survives a change of filter (`scroll` counts the lines shown).
    pub fn anchor(&self) -> Option<usize> {
        self.shown().get(self.scroll).copied()
    }

    /// The line to keep in place: the one on top or, with nothing on screen
    /// until jq has run, the one that will be.
    fn top(&self) -> Option<usize> {
        self.anchor().or(self.jq_anchor)
    }

    /// Nothing is on screen yet, as jq is still running on the lines.
    fn all_waiting(&self) -> bool {
        self.jq.is_some() && self.json_mode() && {
            let rows = self.json_rows();
            rows.flat.is_empty() && rows.waiting > 0
        }
    }

    /// Stop following. With nothing on screen yet, the end is still the place.
    fn pause(&mut self) {
        if std::mem::take(&mut self.follow) {
            self.jq_anchor = if self.all_waiting() { self.lines.len().checked_sub(1) } else { None };
        }
    }

    /// Scroll back to `anchor` (or the first line after it) once the filter
    /// or what it matches changed. Without one (the filter matched nothing),
    /// the line on top when `/` was pressed.
    pub fn restore(&mut self, anchor: Option<usize>) {
        if let Some(a) = anchor.or(self.filter_anchor) {
            self.go_to(a, 0);
        }
    }

    /// The line on top and the row within it (in the JSON view it may have several).
    fn place(&self) -> Option<(usize, usize)> {
        let shown = self.shown();
        let line = *shown.get(self.scroll)?;
        Some((line, self.scroll - shown.partition_point(|&i| i < line)))
    }

    /// Put `line` on top, or the first one shown after it, `within` rows into it.
    fn go_to(&mut self, line: usize, within: usize) {
        // Its rows are not there yet: once jq has run on it.
        self.jq_anchor = Some(line).filter(|l| self.is_waiting(*l));
        let shown = self.shown();
        let first = shown.partition_point(|&i| i < line);
        let rows = shown[first..].iter().take_while(|&&i| i == line).count();
        self.scroll = first + within.min(rows.saturating_sub(1));
    }

    /// Take lines a log stream gave. Lines from another pod may land above the
    /// top: unless the end is followed, the place is kept.
    fn add_log_lines(&mut self, lines: Vec<String>) {
        let place = if self.follow { None } else { self.jq_anchor.map(|l| (l, 0)).or_else(|| self.place()) };
        let place = place.and_then(|(l, within)| Some((l, self.lines.get(l)?.clone(), within)));
        let before = self.lines.len();
        k8s::merge_log_lines(&mut self.lines, lines);
        let added = self.lines.len() - before;
        let dropped = self.lines.len().saturating_sub(MAX_LOG_LINES);
        self.lines.drain(..dropped);
        self.version += 1;
        if let Some((l, top, within)) = place {
            // The top line moved down by at most the number of lines added, and
            // up by those dropped; one dropped itself gives way to the oldest.
            let from = l.saturating_sub(dropped);
            let now = (from..=l + added).find(|&i| self.lines.get(i) == Some(&top));
            match now {
                Some(now) => self.go_to(now, within),
                None => self.go_to(from, 0),
            }
        }
    }

    fn scroll_by(&mut self, delta: isize) {
        self.pause();
        if self.all_waiting() {
            // No rows to scroll over: the place is kept for when they are there.
            return;
        }
        self.jq_anchor = None;
        self.scroll = (self.scroll as isize + delta).clamp(0, self.max_scroll() as isize) as usize;
    }

    fn find(&mut self, forward: bool) -> bool {
        let Some(f) = self.line_filter() else { return false };
        // Positions in the lines on screen, as `scroll` is.
        let shown = self.shown();
        let n = shown.len();
        let hit = |i: usize| f.hit(self.display(&self.lines[shown[i]]));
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
    /// Lines scrolled down (the mouse wheel over the pane).
    pub scroll: u16,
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
                TextKind::Diff => "diff".into(),
                TextKind::Why => "why".into(),
                TextKind::Drain => "drain".into(),
                TextKind::NetPol => "netpol".into(),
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
    /// Delete pods at once (grace period 0).
    Kill {
        targets: Vec<Target>,
    },
    Restart {
        res: Resource,
        targets: Vec<Target>,
    },
    Drain {
        node: String,
    },
    /// Sync, refresh, suspend or resume an Argo CD or Flux object.
    Gitops {
        kind: gitops::Kind,
        ns: String,
        name: String,
        verb: gitops::Verb,
        /// The cluster the question was about.
        context: String,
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
    /// `kubectl apply -k` a local kustomization, confirmed for `context`
    /// (built in the background, so the context may have changed since).
    ApplyKustomize {
        dir: std::path::PathBuf,
        context: String,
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
    /// Change the kubeconfig's contexts (local files only).
    Context(CtxOp),
    /// Send the changed keys of a ConfigMap's or Secret's data.
    EditData {
        data: Box<crate::data::Data>,
        new: std::collections::BTreeMap<String, String>,
    },
    /// `helm install` / `helm upgrade`, values and all.
    HelmChange(Box<helm::Change>),
    /// The chart reference of a release, typed in: then edit its values
    /// (`pick`: first choose a version).
    HelmChart {
        ns: String,
        name: String,
        version: String,
        pick: bool,
    },
    /// Upgrade a release to the chart version typed in (a chart outside the
    /// added repositories, whose versions cannot be listed).
    HelmVersion {
        ns: String,
        name: String,
        chart: String,
    },
    /// Install `chart`: release name, namespace and version typed in.
    HelmInstall {
        chart: String,
    },
    /// Add a chart repository: name and URL typed in.
    HelmRepoAdd,
    HelmRepoRemove {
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
    /// Diff two revisions of a Helm release: values or manifest, typed in.
    HelmDiff {
        ns: String,
        name: String,
        from: Option<i64>,
        to: Option<i64>,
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

impl Action {
    /// Changes only local files (the kubeconfig), so read-only mode allows it.
    fn local(&self) -> bool {
        matches!(self, Action::Context(_))
    }

    /// Why it may not run on `current`: it was confirmed for another context.
    fn other_context(&self, current: &str) -> Option<String> {
        match self {
            Action::ApplyKustomize { dir, context } if context != current => Some(format!(
                "Not applied: kustomization {} was built for context {context}, now on {current}",
                dir.display()
            )),
            Action::Gitops { context, .. } if context != current => {
                Some(format!("Not done: the question was about context {context}, now on {current}"))
            }
            _ => None,
        }
    }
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
    pub started: jiff::Timestamp,
    task: AbortHandle,
}

impl Drop for PortForward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Helm values to edit before an install or upgrade.
pub struct HelmEdit {
    pub change: helm::Change,
    /// The values as first shown, to tell whether they were changed.
    pub original: String,
    /// Run even when the values are unchanged (an install, or a new version).
    pub unchanged_ok: bool,
}

#[allow(clippy::large_enum_variant)]
pub enum Mode {
    Normal,
    Command(String),
    Filter,
    /// The jq filter prompt of a log view (`|`), and the history entry shown.
    Jq {
        buf: String,
        hist: Option<usize>,
    },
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
    /// The column picker (`O`).
    Columns(Box<ColPicker>),
}

/// The column picker (`O`): every column of a list, shown or hidden, in order.
pub struct ColPicker {
    /// The list it belongs to.
    pub view: u64,
    /// The `columns:` key to save under (the existing entry's, else the plural).
    pub key: String,
    /// (name, shown, wide), in order.
    pub items: Vec<(String, bool, bool)>,
    pub cursor: usize,
    /// The list's columns before, for `esc`.
    pub before: Option<Vec<String>>,
}

impl ColPicker {
    /// The shown columns, in order.
    pub fn shown(&self) -> Vec<String> {
        self.items.iter().filter(|i| i.1).map(|i| i.0.clone()).collect()
    }

    /// `j`/`k` move, `J`/`K` move the column, `space` shows or hides it;
    /// returns a refusal to flash.
    pub fn on_key(&mut self, code: KeyCode) -> Option<&'static str> {
        let n = self.items.len();
        match code {
            KeyCode::Down | KeyCode::Char('j') => self.cursor = (self.cursor + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('J') if self.cursor + 1 < n => {
                self.items.swap(self.cursor, self.cursor + 1);
                self.cursor += 1;
            }
            KeyCode::Char('K') if self.cursor > 0 => {
                self.items.swap(self.cursor, self.cursor - 1);
                self.cursor -= 1;
            }
            KeyCode::Char(' ') => {
                let item = self.items.get(self.cursor)?;
                if item.1 && self.items.iter().filter(|i| i.1).count() == 1 {
                    return Some("At least one column stays shown");
                }
                self.items[self.cursor].1 = !item.1;
            }
            _ => {}
        }
        None
    }
}

/// The CPU/memory form: one row per container, four fields each.
pub struct ResForm {
    /// `Deployment default/web`.
    pub target: String,
    pub kind: String,
    /// Who manages it and what becomes of the change ([`gitops::managed_note`]).
    pub managed: Option<String>,
    /// What the pod sets for all its containers together ([`containers::whole_pod`]).
    pub whole: Option<String>,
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
    /// Open the `:` prompt with this text, for the rest to be typed.
    Prompt(String),
    /// Build, diff or apply the kustomization `:dir` shows.
    Kustomize(manifests::Kustomize, std::path::PathBuf),
}

/// Rank `label` against a palette query: substring matches first (earlier is
/// better), then in-order character matches (tighter is better).
/// What the `/` filter text means.
#[derive(Debug)]
enum RowFilter {
    None,
    /// `text`: rows with a cell the regex matches (case-insensitive).
    /// Text that is not a valid regex (`web-(`) is matched as written.
    Match(regex::Regex),
    /// `!text`: rows with no cell it matches.
    NotMatch(regex::Regex),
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
        let (not, pattern) = match t.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, t),
        };
        if pattern.is_empty() {
            RowFilter::None
        } else if not {
            RowFilter::NotMatch(compile_filter(pattern))
        } else {
            RowFilter::Match(compile_filter(pattern))
        }
    }
}

#[cfg(test)]
impl PartialEq for RowFilter {
    fn eq(&self, other: &Self) -> bool {
        // A Regex has no equality; its Debug form is its pattern.
        format!("{self:?}") == format!("{other:?}")
    }
}

/// What `/` means in a text view: a regex, any case, as in the table filter;
/// with `!` in front, the lines it does not match.
pub struct LineFilter {
    pub re: regex::Regex,
    pub not: bool,
}

impl LineFilter {
    /// A filter: `!` in front keeps the lines without a match.
    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        let (not, pattern) = match t.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, t),
        };
        (!pattern.is_empty()).then(|| LineFilter { re: compile_filter(pattern), not })
    }

    /// A search, taken as typed (`/  name:` keeps its spaces, `!` is literal).
    fn search(text: &str) -> Option<Self> {
        (!text.is_empty()).then(|| LineFilter { re: compile_filter(text), not: false })
    }

    pub fn hit(&self, line: &str) -> bool {
        self.re.is_match(line) != self.not
    }
}

/// Compile a filter as a case-insensitive regex, or as the literal text
/// when it is not a valid one (half typed, or meant literally), keeping the
/// last one: a table filters again when its rows change (a watch event, each
/// key while typing), and text views filter on every frame. The regex crate runs in
/// time linear in the text, so no pattern can make a frame hang, and the size
/// limit bounds its memory.
fn compile_filter(pattern: &str) -> regex::Regex {
    thread_local!(static LAST: std::cell::RefCell<Option<(String, regex::Regex)>> = const { std::cell::RefCell::new(None) });
    let build = |p: &str| regex::RegexBuilder::new(p).case_insensitive(true).size_limit(1 << 20).build();
    LAST.with_borrow_mut(|last| {
        if let Some((p, re)) = last.as_ref()
            && p == pattern
        {
            return re.clone();
        }
        let re = build(pattern)
            .or_else(|_| build(&regex::escape(pattern)))
            .unwrap_or_else(|_| regex::Regex::new("$^").expect("a regex that matches nothing"));
        *last = Some((pattern.to_string(), re.clone()));
        re
    })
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
    // An Argo CD or Flux object: a message is why it failed.
    if let (Some(sync), Some(health)) = (col("SYNC"), col("HEALTH")) {
        return matches!(health.as_str(), "Degraded" | "Missing" | "Progressing" | "Unknown")
            || sync == "OutOfSync"
            || (col("TOOL").is_some() && col("MESSAGE").is_some_and(|m| !m.is_empty()));
    }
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
    /// `mouse: true` or `:mouse`: the terminal sends mouse events.
    pub mouse: bool,
    /// Where the details pane and the palette's list were drawn last (the
    /// palette with the index of its first item shown), for the mouse.
    pub details_area: Option<ratatui::layout::Rect>,
    pub palette_area: Option<(ratatui::layout::Rect, usize)>,
    last_click: Option<mouse::Click>,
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
    /// Helm values being edited, and the file the editor has open.
    helm_edit: Option<(HelmEdit, std::path::PathBuf)>,
    /// The contexts as the contexts view last showed them, for its changes.
    contexts_seen: Vec<crate::kubeconfig::Entry>,
    /// ConfigMap or Secret data being edited (`v`), and the editor's file.
    data_edit: Option<(crate::data::Data, std::path::PathBuf)>,
    /// Commands that opened views, oldest first, for `[` `]` `-` and up/down at `:`.
    pub history: Vec<String>,
    /// The entry the current view came from.
    hist_pos: usize,
    /// While browsing history at the `:` prompt: the entry shown.
    cmd_hist: Option<usize>,
    /// Logs: whether a new log view starts with pretty JSON (`J`), and the jq
    /// filters used this session, oldest first.
    pub log_pretty: bool,
    pub jq_history: Vec<String>,
    /// Counts the jq prompt's `enter`s, to number them (`TextView::jq_try`).
    jq_try: u64,
    /// The start command (`start:`, `-c`), waiting for discovery to know its resource.
    /// Dropped when the user acts or switches context first.
    pending_start: Option<String>,
    /// The cluster's namespace names for completion, and when they were read.
    ns_names: Option<(Instant, Vec<String>)>,
    /// `tab` walking the completions at the `:` prompt.
    cmd_cycle: Option<complete::Cycle>,
    /// The kubeconfig's context names, read the first time `:ctx` completes
    /// in a prompt, and dropped when the next one opens.
    ctx_names: std::cell::RefCell<Option<Vec<String>>>,
    /// A newer podlight release, for the header and the footer badge.
    pub update: Option<crate::update::Update>,
    /// The update's flash is still to be shown, once the flash is free.
    update_news: bool,
    /// The version the flash last said, so turning the check off and on
    /// again does not say it twice in a run.
    update_said: Option<String>,
    /// When the update check last started (wall-clock seconds); a running
    /// TUI checks again every hour ([`crate::update::due`]).
    update_asked: Option<i64>,
    /// `update_check` in the config file, read again each minute.
    pub update_switch: crate::update::Switch,
    tx: UnboundedSender<Msg>,
    /// Namespaces visited with this context, in the order first seen: the
    /// keys `1`–`9` when the config has no `favorites`.
    pub recent_ns: Vec<String>,
    /// Bumped when a context switch starts and when it lands. A background
    /// task that would ask or act (a prompt, a jump, a port-forward) is dropped
    /// if this moved while it ran: its answer belongs to the old cluster.
    conn_gen: Arc<AtomicU64>,
    next_id: u64,
    /// `notify:` / `:notify`: new warnings told through the bell, the terminal or the desktop.
    pub notify: notify::Notify,
}

/// How often pulses resample.
const PULSE_EVERY: Duration = Duration::from_secs(5);

/// Namespaces on the keys `1`–`9`.
const MAX_FAVORITES: usize = 9;

/// Most commands kept in history.
const MAX_HISTORY: usize = 50;

/// Cards per row on the pulses dashboard.
pub const PULSE_COLUMNS: usize = 4;

impl App {
    pub fn new(kube: Kube, tx: UnboundedSender<Msg>, namespace: Option<String>) -> Self {
        let mut app = Self {
            recent_ns: namespace.iter().cloned().collect(),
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
            mouse: false,
            details_area: None,
            palette_area: None,
            last_click: None,
            last_report: None,
            prices: Prices::from_env(),
            metrics: Metrics::default(),
            metrics_task: None,
            metrics_scope: watch::Sender::new(PodScope::None),
            config: Config::default(),
            doctor_weight: doctor::Weighting::Kinds,
            help_scroll: 0,
            after_external: None,
            helm_edit: None,
            data_edit: None,
            contexts_seen: Vec::new(),
            conn_gen: Arc::new(AtomicU64::new(0)),
            config_path: None,
            theme_before: None,
            history: Vec::new(),
            hist_pos: 0,
            cmd_hist: None,
            log_pretty: false,
            jq_history: Vec::new(),
            jq_try: 0,
            pending_start: None,
            ns_names: None,
            cmd_cycle: None,
            ctx_names: Default::default(),
            update: None,
            update_news: false,
            update_said: None,
            update_asked: None,
            update_switch: crate::update::Switch::read_at_start(None, 0),
            tx,
            next_id: 0,
            notify: Default::default(),
        };
        app.connect_tasks();
        app.open_overview(None);
        app.history.push("overview".into());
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

    /// The update's flash, for [`UPDATE_FLASH_TTL`], once nothing else is in
    /// the flash (the web UI's URL, a warning): it waits rather than being lost.
    fn show_update_news(&mut self) {
        let busy = self.flash.as_ref().is_some_and(|f| f.at.elapsed() < f.ttl);
        if !self.update_news || busy {
            return;
        }
        self.update_news = false;
        // Turned off in the config file meanwhile: not said either.
        if let Some(u) = self.update_shown() {
            let text = format!("podlight {} is out: {}", u.version, u.hint);
            self.update_said = Some(u.version.clone());
            self.flash = Some(Flash { text, level: Level::Warn, at: Instant::now(), ttl: UPDATE_FLASH_TTL });
        }
    }

    /// Whether the update is shown: there is one, and the config has not turned the check off.
    pub fn update_shown(&self) -> Option<&crate::update::Update> {
        self.update.as_ref().filter(|_| self.update_switch.is_on())
    }

    /// Ask (GitHub at most every six hours) whether a newer podlight is out.
    pub fn check_update(&mut self) {
        self.update_asked = Some(crate::update::now());
        self.spawn(async { Msg::Update(crate::update::check().await) });
    }

    fn connect_tasks(&mut self) {
        self.poll_metrics();
        let k = self.kube.clone();
        self.spawn(async move {
            let result = k.discover().await.map_err(|e| e.to_string());
            Msg::Discovered { context: k.context, result }
        });
        let k = self.kube.clone();
        self.spawn(async move {
            let version = k.server_version().await.unwrap_or_else(|_| "n/a".into());
            Msg::Version { context: k.context, version }
        });
    }

    /// Poll metrics-server for as long as this connection is active (the
    /// connection generation it starts in), re-polling at once when the
    /// on-screen pod scope changes. Started again after a context switch that
    /// failed: the switch moved the generation on, which stopped the old poller.
    fn poll_metrics(&mut self) {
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
    }

    /// Copy text to the clipboard and say what was copied.
    fn copy(&mut self, text: String) {
        self.copy_noting(text, "");
    }

    /// Copy, with `note` after what was copied in the message.
    fn copy_noting(&mut self, text: String, note: &str) {
        match clipboard::copy(&text) {
            Ok(via) => {
                let what = if text.contains('\n') {
                    format!("{} lines", text.lines().count())
                } else {
                    text.chars().take(60).collect()
                };
                let level = if matches!(via, clipboard::Via::Terminal(Some(_))) { Level::Warn } else { Level::Info };
                self.flash(level, via.message(&format!("{what}{note}")));
            }
            Err(e) => self.flash(Level::Error, format!("Copy failed: {e}")),
        }
    }

    pub fn flash(&mut self, level: Level, text: impl Into<String>) {
        self.flash = Some(Flash { text: text.into(), level, at: Instant::now(), ttl: FLASH_TTL });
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
        // The list below stops watching at once, not at the next tick.
        self.tick_live();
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
        let ns = row.namespace.clone().or_else(|| match &t.source {
            Source::Containers { ns, .. } => Some(ns.clone()),
            _ => self.namespace.clone(),
        });
        let (pod, container) = match &t.source {
            Source::Containers { pod, .. } => (pod.clone(), row.name.clone()),
            _ => (row.name.clone(), String::new()),
        };
        let builtin: Vec<(String, String)> = vec![
            ("NAME".into(), row.name.clone()),
            ("NAMESPACE".into(), ns.unwrap_or_default()),
            ("CONTEXT".into(), self.kube.context.clone()),
            ("KIND".into(), res.map(|r| r.kind.clone()).unwrap_or_default()),
            ("RESOURCE".into(), res.map(|r| r.plural.clone()).unwrap_or_default()),
            ("POD".into(), pod),
            ("CONTAINER".into(), container),
        ];
        let vars = config::row_vars(&t.data, row, builtin);
        let refs: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let cmd = match plugin.command_line(&refs) {
            Ok(c) => c,
            Err(e) => return self.flash(Level::Error, e),
        };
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

    fn switch_context(&mut self, name: String) {
        let started = self.conn_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.flash(Level::Info, format!("Switching to context {name}..."));
        self.spawn(async move { Msg::Connected(started, Kube::connect(Some(name)).await.map_err(|e| e.to_string())) });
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

    /// The namespaces on `1`–`9`: the config's `favorites`, or those visited.
    pub fn favorites(&self) -> Vec<String> {
        let favs = if self.config.favorites.is_empty() { &self.recent_ns } else { &self.config.favorites };
        favs.iter().take(MAX_FAVORITES).cloned().collect()
    }

    /// The favorites with their digit, leaving out digits a hotkey takes.
    pub fn favorite_keys(&self) -> Vec<(char, String)> {
        let taken = |c: char| {
            self.config.hotkey(&crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char(c))).is_some()
        };
        let digits = ('1'..='9').zip(self.favorites());
        digits.filter(|(c, _)| !taken(*c)).collect()
    }

    /// Keep the current namespace among the visited ones, first seen first;
    /// past nine the oldest goes.
    fn remember_namespace(&mut self) {
        if let Some(ns) = &self.namespace
            && !self.recent_ns.contains(ns)
        {
            self.recent_ns.push(ns.clone());
            if self.recent_ns.len() > MAX_FAVORITES {
                self.recent_ns.remove(0);
            }
        }
    }

    /// Periodic refresh of the visible table.
    pub fn tick(&mut self) {
        self.remember_namespace();
        if self.flash.as_ref().is_some_and(|f| f.at.elapsed() > f.ttl) {
            self.flash = None;
        }
        // The config file decides, read again each minute: turned off, what
        // was found is forgotten; turned on again, it checks at once.
        let now = crate::update::now();
        if !self.update_switch.on(self.config_path.as_deref(), now) {
            self.update = None;
            self.update_asked = None;
            self.update_news = false;
        } else if crate::update::due(self.update_asked, now) {
            self.check_update();
        }
        self.show_update_news();
        self.flush_notify();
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
        self.tick_live();
        let (kube, prices) = (&self.kube, &self.prices);
        for v in &mut self.views {
            if let View::Table(t) = v
                && let Some(report) = t.rightsize.as_mut().and_then(|l| l.tick(kube, prices)).cloned()
            {
                t.show_rightsize(report);
            }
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
                    | Source::Deprecations { .. }
                    | Source::Rightsize { .. }
                    | Source::Timeline(_)
                    | Source::Helm { .. }
                    | Source::HelmHistory { .. }
                    | Source::Charts { .. }
                    | Source::Repos
                    | Source::HelmVersions { .. }
                    | Source::Rbac(_)
            )
        {
            self.load(i);
        }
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
        if !action.local() && self.denied() {
            return;
        }
        let since = Instant::now();
        self.look_for_manager(&action, since);
        self.mode = Mode::Confirm { message, action, since };
    }
}

/// How long after a confirm opens before `enter` answers it.
/// A list is reloaded no sooner than this after its last request…
const POLL_MIN: Duration = Duration::from_millis(1900);
/// …nor sooner than this many times as long as that request took.
const POLL_LOAD_FACTOR: u32 = 5;
/// A watched list is listed again this often (server-written times such as a
/// job's DURATION change only with the object).
const RESYNC: Duration = Duration::from_secs(300);
/// WARN and CPU/MEM on a watched list are refreshed this often.
const DECORATE_EVERY: Duration = Duration::from_secs(5);
/// How often a Secret list shown wide reads its TLS certificates' expiry again.
const EXPIRES_EVERY: Duration = Duration::from_secs(30);
/// Watches failing this many times in a row: the list polls instead.
const WATCH_TRIES: u32 = 3;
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
    for &r in t.visible().iter() {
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
    let at = jiff::Zoned::now().strftime("%Y%m%d-%H%M%S").to_string();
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
    // The name has the second it was saved; a second save within it gets `-2`, `-3`...
    for n in 1..100 {
        let name = if n == 1 { format!("{stem}-{at}.{ext}") } else { format!("{stem}-{at}-{n}.{ext}") };
        let path = dir.join(name);
        match opts.open(&path) {
            Ok(mut f) => {
                std::io::Write::write_all(&mut f, body.as_bytes())?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("{stem}-{at}: too many files saved this second"),
    ))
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

/// `podlight-shell-<node>-<n>`, cut to 63 characters. `kubectl run` names
/// the container after the pod, and a container name is an RFC 1123 label:
/// the dots of a node name (`ip-10-0-1-2.ec2.internal`) become dashes.
fn node_shell_pod_name(node: &str, unique: i64) -> String {
    let suffix = format!("-{}", unique % 1_000_000);
    let prefix = "podlight-shell-";
    let room = 63 - prefix.len() - suffix.len();
    let node: String = node
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' })
        .take(room)
        .collect();
    format!("{prefix}{}{suffix}", node.trim_end_matches('-'))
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
    // A tree keeps its order.
    if t.xray.is_some() {
        return;
    }
    t.sort = match t.sort.take() {
        // `N` after `>` landed on NAME reverses it too.
        // CPU/MEM keys sort heaviest first where a column sorts lightest
        // first, so going from one to the other keeps `desc` to reverse the rows.
        Some((k, desc)) if k.column() == key.column() => {
            let flipped = |s: &SortKey| matches!(s, SortKey::Cpu | SortKey::Mem);
            Some((key.clone(), if flipped(&k) == flipped(&key) { !desc } else { desc }))
        }
        _ => Some((key, false)),
    };
}

/// `>` / `<`: sort by the next or previous column on screen, ascending,
/// starting from the one sorted by now (or the first or last column).
pub(crate) fn step_sort(t: &mut TableView, forward: bool) {
    if t.xray.is_some() {
        return;
    }
    let names: Vec<String> = t.visible_columns().into_iter().map(|i| t.data.columns[i].name.clone()).collect();
    if names.is_empty() {
        return;
    }
    let now = t.sort.as_ref().and_then(|(k, _)| names.iter().position(|n| n == k.column()));
    let next = match (now, forward) {
        (Some(i), true) => (i + 1) % names.len(),
        (Some(i), false) => (i + names.len() - 1) % names.len(),
        (None, true) => 0,
        (None, false) => names.len() - 1,
    };
    t.sort = Some((SortKey::Column(names[next].clone()), false));
}

/// `S`: reverse the current order (with none, sort by the first column, descending).
pub(crate) fn reverse_sort(t: &mut TableView) {
    if t.xray.is_some() {
        return;
    }
    t.sort = match t.sort.take() {
        Some((k, desc)) => Some((k, !desc)),
        None => t.visible_columns().first().map(|&i| (SortKey::Column(t.data.columns[i].name.clone()), true)),
    };
}

/// How a column's cells are ordered, chosen once for the whole column so
/// the order is consistent (a mix like `1.9`, `1.10`, `1.9.1` read as
/// numbers for some pairs and as text for others would have no order).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum CellOrder {
    /// Every cell an age (`3d4h`).
    Age,
    /// Every cell a quantity (`250m`, `64Mi`, `1.5`).
    Quantity,
    /// Text with its numbers read as numbers (`pod-2` < `pod-10`), any case.
    Natural,
}

impl CellOrder {
    /// The order for a column, from its cells (empty ones do not count).
    pub fn of<'a>(cells: impl Iterator<Item = &'a String> + Clone) -> Self {
        let full = cells.filter(|c| !blank_cell(c));
        if full.clone().all(|c| age_secs(c).is_some()) {
            CellOrder::Age
        } else if full.clone().all(|c| quantity(c).is_some()) {
            CellOrder::Quantity
        } else {
            CellOrder::Natural
        }
    }
}

fn blank_cell(s: &str) -> bool {
    matches!(s.trim(), "" | "<none>" | "n/a" | "<unknown>" | "<invalid>")
}

/// Order two cells of a column read as `mode` (see [`CellOrder::of`]). Empty
/// cells (``, `<none>`, `n/a`) go last whichever way it sorts. The web UI
/// sorts its columns the same way.
pub fn compare_cells(mode: CellOrder, a: &str, b: &str, desc: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (blank_cell(a), blank_cell(b)) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        _ => {}
    }
    let o = match mode {
        CellOrder::Age => age_secs(a).cmp(&age_secs(b)),
        CellOrder::Quantity => quantity(a).partial_cmp(&quantity(b)).unwrap_or(Ordering::Equal),
        CellOrder::Natural => natural_cmp(a, b),
    };
    if desc { o.reverse() } else { o }
}

/// `3d4h`, `15m`, `20s`, `2y30d` as seconds.
pub(crate) fn age_secs(s: &str) -> Option<u64> {
    let (mut total, mut num, mut any) = (0u64, None::<u64>, false);
    let mut last_unit = 0; // units must come in order: y d h m s
    for c in s.trim().chars() {
        if let Some(d) = c.to_digit(10) {
            num = Some(num.unwrap_or(0).checked_mul(10)?.checked_add(d as u64)?);
            continue;
        }
        let (rank, secs) = match c {
            'y' => (1, 365 * 86400),
            'd' => (2, 86400),
            'h' => (3, 3600),
            'm' => (4, 60),
            's' => (5, 1),
            _ => return None,
        };
        if rank <= last_unit {
            return None;
        }
        last_unit = rank;
        total = total.checked_add(num.take()?.checked_mul(secs)?)?;
        any = true;
    }
    (any && num.is_none()).then_some(total)
}

/// A Kubernetes quantity (`250m`, `1.5`, `64Mi`, `1G`) as one number.
fn quantity(s: &str) -> Option<f64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    if num.is_empty() || num == "." {
        return None;
    }
    let x: f64 = num.parse().ok()?;
    let mult = match unit {
        "" => 1.0,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => 1024f64,
        "Mi" => 1024f64.powi(2),
        "Gi" => 1024f64.powi(3),
        "Ti" => 1024f64.powi(4),
        "Pi" => 1024f64.powi(5),
        "Ei" => 1024f64.powi(6),
        _ => return None,
    };
    Some(x * mult)
}

/// Compare text with runs of digits read as numbers, any case.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let run = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.next_if(char::is_ascii_digit) {
                        s.push(c);
                    }
                    s
                };
                let (m, n) = (run(&mut x), run(&mut y));
                let (m, n) = (m.trim_start_matches('0'), n.trim_start_matches('0'));
                let o = m.len().cmp(&n.len()).then_with(|| m.cmp(n));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(p), Some(q)) => {
                let o = p.to_lowercase().cmp(q.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Rows of the history view, newest first.
#[cfg(test)]
mod tests {
    #[test]
    fn column_picker_moves_and_keeps_one() {
        use super::ColPicker;
        use crossterm::event::KeyCode;
        let item = |n: &str, shown: bool| (n.to_string(), shown, false);
        let mut p = ColPicker {
            view: 1,
            key: "pods".into(),
            items: vec![item("NAME", true), item("STATUS", true), item("IP", false)],
            cursor: 0,
            before: None,
        };
        p.on_key(KeyCode::Char('J'));
        assert_eq!(p.shown(), ["STATUS", "NAME"]);
        assert_eq!(p.cursor, 1);
        p.on_key(KeyCode::Char(' '));
        assert_eq!(p.shown(), ["STATUS"]);
        p.on_key(KeyCode::Char('k'));
        assert!(p.on_key(KeyCode::Char(' ')).is_some(), "the last shown column stays");
        p.on_key(KeyCode::Char('j'));
        p.on_key(KeyCode::Char('j'));
        p.on_key(KeyCode::Char(' '));
        assert_eq!(p.shown(), ["STATUS", "IP"]);
        p.on_key(KeyCode::Char('j'));
        assert_eq!(p.cursor, 2, "stays on the last");
    }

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
    fn kustomize_apply_refused_on_another_context() {
        let a = Action::ApplyKustomize { dir: "overlays/prod".into(), context: "kind-a".into() };
        assert_eq!(a.other_context("kind-a"), None);
        assert_eq!(
            a.other_context("prod").as_deref(),
            Some("Not applied: kustomization overlays/prod was built for context kind-a, now on prod")
        );
        assert_eq!(Action::Apply { path: "x.yaml".into() }.other_context("prod"), None);
    }

    #[test]
    fn target_descriptions() {
        assert_eq!(describe_targets("Deployment", &[(None, "web".into())]), "Deployment web");
        let two = [(None, "a".into()), (None, "b".into())];
        assert_eq!(describe_targets("Deployment", &two), "2 Deployments");
        assert_eq!(fmt_window(300), "5m");
        assert_eq!(fmt_window(3600), "1h");
        assert_eq!(node_shell_pod_name("Worker-1", 1_234_567), "podlight-shell-worker-1-234567");
        // A container name is a label: no dots.
        assert_eq!(node_shell_pod_name("ip-10-0-1-2.ec2.internal", 7), "podlight-shell-ip-10-0-1-2-ec2-internal-7");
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
        *t.data = TableData {
            columns: ["NAME", "MSG"].map(|n| Column { name: n.into(), priority: 0 }).to_vec(),
            rows: vec![Row { cells: vec!["a".into(), "x, \"y\"".into()], ..Default::default() }],
        };
        assert_eq!(table_csv(&t), "NAME,MSG\na,\"x, \"\"y\"\"\"\n");
    }

    #[test]
    fn cells_sort_by_value() {
        use std::cmp::Ordering::*;
        // Two cells as a column of their own: the order is chosen from both.
        let asc = |a: &str, b: &str| {
            let cells = [a.to_string(), b.to_string()];
            compare_cells(CellOrder::of(cells.iter()), a, b, false)
        };
        assert_eq!(asc("3d4h", "15m"), Greater, "ages");
        assert_eq!(asc("2y30d", "400d"), Greater);
        assert_eq!(asc("250m", "1"), Less, "quantities");
        assert_eq!(asc("1Gi", "900Mi"), Greater);
        assert_eq!(asc("pod-2", "pod-10"), Less, "numbers inside text");
        assert_eq!(asc("1/2", "2/2"), Less);
        assert_eq!(asc("3 (5m ago)", "12"), Less);
        assert_eq!(asc("Running", "pending"), Greater, "any case");
        assert_eq!(asc("10.244.0.9", "10.244.0.10"), Less, "IPs");
        for desc in [false, true] {
            assert_eq!(compare_cells(CellOrder::Natural, "<none>", "a", desc), Greater, "empty cells last");
            assert_eq!(compare_cells(CellOrder::Natural, "", "n/a", desc), Equal);
        }
        assert_eq!(compare_cells(CellOrder::Natural, "pod-2", "pod-10", true), Greater);
        assert_eq!(age_secs("5m3h"), None, "units out of order are not an age");
        assert_eq!(age_secs("12"), None);
        assert_eq!(quantity("64Mx"), None);

        // One order for the whole column, so versions sort and never cycle.
        let col: Vec<String> = ["1.10", "1.9", "1.9.1", "<none>", "1.2"].map(String::from).to_vec();
        let mode = CellOrder::of(col.iter());
        assert_eq!(mode, CellOrder::Natural, "1.9.1 is not a number, so the column is text");
        let mut v = col.clone();
        v.sort_by(|a, b| compare_cells(mode, a, b, false));
        assert_eq!(v, ["1.2", "1.9", "1.9.1", "1.10", "<none>"]);
        let ages: Vec<String> = ["5d", "<none>", "40s"].map(String::from).to_vec();
        assert_eq!(CellOrder::of(ages.iter()), CellOrder::Age, "empty cells do not count");
    }

    #[test]
    fn sort_steps_through_columns() {
        let mut t = TableView::new(1, Source::Contexts);
        *t.data = TableData {
            columns: ["NAME", "STATUS", "RESTARTS"].map(|n| Column { name: n.into(), priority: 0 }).to_vec(),
            rows: [("b", "Running", "12"), ("a", "Pending", ""), ("c", "Error", "3 (5m ago)")]
                .map(|(n, s, r)| Row {
                    name: n.into(),
                    cells: vec![n.into(), s.into(), r.into()],
                    ..Default::default()
                })
                .to_vec(),
        };
        let names = |t: &TableView| t.visible().iter().map(|&i| t.data.rows[i].name.clone()).collect::<String>();
        step_sort(&mut t, true);
        assert_eq!(t.sort, Some((SortKey::Column("NAME".into()), false)));
        assert_eq!(names(&t), "abc");
        step_sort(&mut t, true);
        assert_eq!(names(&t), "cab", "STATUS: Error, Pending, Running");
        step_sort(&mut t, true);
        assert_eq!(names(&t), "cba", "RESTARTS by number, empty last");
        reverse_sort(&mut t);
        assert_eq!(names(&t), "bca", "reversed, empty still last");
        step_sort(&mut t, true);
        assert_eq!(t.sort, Some((SortKey::Column("NAME".into()), false)), "wraps around");
        step_sort(&mut t, false);
        assert_eq!(t.sort.as_ref().map(|(k, _)| k.column()), Some("RESTARTS"));
        toggle_sort(&mut t, SortKey::Name);
        step_sort(&mut t, true);
        assert_eq!(t.sort.as_ref().map(|(k, _)| k.column()), Some("STATUS"), "N counts as the NAME column");
    }

    #[test]
    fn visible_rows_follow_every_change() {
        let mut t = TableView::new(1, Source::Contexts);
        *t.data = TableData {
            columns: ["NAME", "STATUS"].map(|n| Column { name: n.into(), priority: 0 }).to_vec(),
            rows: [("web-1", "Running"), ("db-1", "Error"), ("web-2", "Running")]
                .map(|(n, s)| Row { name: n.into(), cells: vec![n.into(), s.into()], ..Default::default() })
                .to_vec(),
        };
        let names = |t: &TableView| t.visible().iter().map(|&i| t.data.rows[i].name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&t), ["web-1", "db-1", "web-2"]);
        t.filter = "web".into();
        assert_eq!(names(&t), ["web-1", "web-2"], "the filter");
        // A change to a row through the data counts, however it is made.
        t.data.rows[1].name = "web-0".into();
        t.data.rows[1].cells[0] = "web-0".into();
        assert_eq!(names(&t), ["web-1", "web-0", "web-2"], "a row changed in place");
        toggle_sort(&mut t, SortKey::Name);
        assert_eq!(names(&t), ["web-0", "web-1", "web-2"], "the sort");
        t.faults = true;
        assert_eq!(names(&t), ["web-0"], "faults only");
        t.faults = false;
        t.data.rows.push(Row {
            name: "web-3".into(),
            cells: vec!["web-3".into(), "Running".into()],
            ..Default::default()
        });
        assert_eq!(names(&t).len(), 4, "a row added");
    }

    #[test]
    fn many_rows_are_filtered_once() {
        let mut t = TableView::new(1, Source::Contexts);
        *t.data = TableData {
            columns: ["NAME", "STATUS", "IP"].map(|n| Column { name: n.into(), priority: 0 }).to_vec(),
            rows: (0..20_000)
                .map(|i| {
                    let n = format!("pod-{i:05}");
                    Row {
                        name: n.clone(),
                        cells: vec![n, "Running".into(), format!("10.0.{}.{}", i / 256, i % 256)],
                        ..Default::default()
                    }
                })
                .collect(),
        };
        t.filter = "pod-1.*9$".into();
        toggle_sort(&mut t, SortKey::Name);
        let n = t.visible().len();
        for _ in 0..100 {
            assert_eq!(t.visible().len(), n);
        }
        assert_eq!(t.computed.get(), 1, "100 frames reuse the first answer");
        t.filter = "pod-2.*9$".into();
        t.visible();
        assert_eq!(t.computed.get(), 2, "a new filter computes again");
    }

    #[test]
    fn log_filter_keeps_matching_lines() {
        let mut t = TextView::new(1, "logs".into(), TextKind::Logs);
        t.lines = ["GET /health 200", "POST /api 500", "GET /api 200", "error: timeout"].map(String::from).to_vec();
        t.height = 10;
        assert_eq!(t.shown(), [0, 1, 2, 3], "no filter: every line");
        t.search = r"\b5\d\d\b|ERROR".into();
        assert_eq!(t.shown(), [1, 3], "a regex, any case");
        t.search = "!get".into();
        assert_eq!(t.shown(), [1, 3], "! keeps the lines without a match");
        t.search = "/api (".into();
        assert_eq!(t.shown(), Vec::<usize>::new(), "not a valid regex: matched as written");
        t.search = "!".into();
        assert_eq!(t.shown().len(), 4, "a bare ! filters nothing");

        // Timestamps are hidden unless shown, and the filter sees the line as shown.
        t.lines = vec!["2026-12-09T10:00:00.000000000Z GET /".into()];
        t.search = "^GET".into();
        assert_eq!(t.shown(), [0]);
        t.timestamps = true;
        assert!(t.shown().is_empty());
    }

    #[test]
    fn log_json_view() {
        let mut t = TextView::new(1, "logs".into(), TextKind::Logs);
        t.lines = [
            "2026-12-11T10:00:00.000000000Z plain one",
            r#"2026-12-11T10:00:01.000000000Z {"level":"error","msg":"boom"}"#,
            "2026-12-11T10:00:02.000000000Z plain two",
            r#"2026-12-11T10:00:03.000000000Z {"level":"info","msg":"fine"}"#,
        ]
        .map(String::from)
        .to_vec();
        t.height = 2;
        t.scroll = 2;
        let anchor = t.anchor();
        assert_eq!(anchor, Some(2));
        // Pretty: each JSON line takes 4 rows, and the top line stays on top.
        t.pretty = true;
        t.restore(anchor);
        assert_eq!(t.shown(), [0, 1, 1, 1, 1, 2, 3, 3, 3, 3]);
        assert_eq!(t.scroll, 5);
        assert_eq!(t.shown_text(false).lines().nth(2), Some(r#"  "level": "error","#));
        // The rows are built again when lines arrive.
        t.lines.push(r#"{"level":"error","msg":"later"}"#.into());
        t.version += 1;
        assert_eq!(t.shown().len(), 14);
        // jq: text lines are skipped, `/` picks among the outputs.
        // Until it has run (elsewhere), its lines wait.
        let run = |t: &mut TextView| {
            let (key, lines) = (t.line_key(), t.unshaped());
            let jq = crate::logjson::Jq::compile(key.jq.as_deref().unwrap()).unwrap();
            let shapes =
                lines.iter().map(|l| crate::logjson::shape_line(l, key.tagged, key.pretty, Some(&jq))).collect();
            t.take_shapes(key, lines, shapes);
        };
        t.jq = Some(r#"select(.level=="error") | .msg"#.into());
        assert_eq!((t.shown_text(false).as_str(), t.json_rows().waiting), ("", 5));
        run(&mut t);
        assert_eq!(t.json_rows().waiting, 0);
        assert_eq!(t.shown_text(false), "boom\nlater");
        assert_eq!(t.json_rows().shaped.not_json, 2);
        t.search = "lat".into();
        assert_eq!(t.shown(), [4]);
        t.search.clear();
        assert_eq!(t.shown_text(true), "2026-12-11T10:00:01.000000000Z boom\nlater", "a copy has the timestamps");
        // New lines wait for it, and the ones before stay.
        t.lines.push(r#"{"level":"error","msg":"new"}"#.into());
        t.version += 1;
        assert_eq!((t.shown_text(false).as_str(), t.unshaped().len()), ("boom\nlater", 1));
        // Laid out another way meanwhile: what it gave for the old one is not taken.
        let (key, lines) = (t.line_key(), t.unshaped());
        t.pretty = false;
        t.take_shapes(key, lines, vec![crate::logjson::Shape::Failed]);
        assert_eq!(t.unshaped().len(), 6);
        t.lines.pop();
        t.version += 1;
        t.timestamps = true;
        // `/` sees an output's own timestamp also in a copy.
        let mut own = TextView::new(2, "logs".into(), TextKind::Logs);
        own.lines = vec![r#"2026-12-11T10:00:01.000000000Z {"t":"2026-01-01T09:30:00.000000000Z x"}"#.into()];
        own.jq = Some(".t".into());
        run(&mut own);
        own.search = "09:30".into();
        assert!(own.shown_text(true).ends_with("09:30:00.000000000Z x"));
        // The place comes back once it has run.
        t.follow = false;
        t.restore(Some(4));
        run(&mut t);
        assert_eq!(t.shown()[t.scroll], 4);
        assert_eq!(t.shown_text(false).lines().next(), Some("2026-12-11T10:00:01.000000000Z boom"));
        assert_eq!(t.shown_text(true).lines().nth(1), Some("later"));
    }

    #[test]
    fn a_paused_log_with_jq_keeps_its_place() {
        let run = |t: &mut TextView| {
            let (key, lines) = (t.line_key(), t.unshaped());
            let jq = crate::logjson::Jq::compile(key.jq.as_deref().unwrap()).unwrap();
            let shapes =
                lines.iter().map(|l| crate::logjson::shape_line(l, key.tagged, key.pretty, Some(&jq))).collect();
            (key, lines, shapes)
        };
        let line =
            |n: usize| format!(r#"2026-12-11T{:02}:{:02}:{:02}.000000000Z {{"n":{n}}}"#, n / 3600, n / 60 % 60, n % 60);
        let mut t = TextView::new(1, "logs".into(), TextKind::Logs);
        (t.pretty, t.follow, t.height) = (true, false, 2);
        t.jq = Some(".".into());
        t.add_log_lines((0..MAX_LOG_LINES).map(line).collect());
        let (key, lines, shapes) = run(&mut t);
        t.take_shapes(key, lines, shapes);
        // Three rows a line: `"n": 4000` is the middle one.
        t.scroll = 4000 * 3 + 1;
        let top = |t: &TextView| crate::logjson::row_text(t.json_rows().row(t.scroll));
        assert_eq!(top(&t), r#"  "n": 4000"#);
        // New lines push old ones out; the place stays, before jq ran and after.
        t.add_log_lines((MAX_LOG_LINES..MAX_LOG_LINES + 50).map(line).collect());
        assert_eq!((top(&t).as_str(), t.json_rows().waiting), (r#"  "n": 4000"#, 50));
        let (key, lines, shapes) = run(&mut t);
        // Scrolled while jq ran: that counts.
        t.scroll_by(3);
        t.take_shapes(key, lines, shapes);
        assert_eq!((top(&t).as_str(), t.json_rows().waiting), (r#"  "n": 4001"#, 0));
        // Laid out another way, with lines coming before jq is done.
        let anchor = t.anchor();
        t.pretty = false;
        t.restore(anchor);
        t.add_log_lines((MAX_LOG_LINES + 50..MAX_LOG_LINES + 60).map(line).collect());
        let (key, lines, shapes) = run(&mut t);
        t.take_shapes(key, lines, shapes);
        assert_eq!(top(&t), r#"{"n":4001}"#);
        // Laid out again twice, then scrolled, before jq is done: nothing is
        // on screen to scroll over, and an old `/` place does not count.
        t.filter_anchor = Some(100);
        for _ in 0..2 {
            let anchor = t.top();
            t.timestamps = !t.timestamps;
            t.pretty = !t.pretty;
            t.restore(anchor);
        }
        assert!(t.all_waiting() && t.anchor().is_none());
        t.scroll_by(-1);
        let (key, lines, shapes) = run(&mut t);
        t.take_shapes(key, lines, shapes);
        assert_eq!(top(&t), r#"{"n":4001}"#);
        // Following, then scrolled or paused while nothing is there: still the end.
        t.follow = true;
        t.pretty = true;
        t.scroll_by(-1);
        assert!(!t.follow);
        let (key, lines, shapes) = run(&mut t);
        t.take_shapes(key, lines, shapes);
        assert_eq!(t.shown()[t.scroll], MAX_LOG_LINES - 1);
    }

    #[test]
    fn log_filter_keeps_the_place() {
        let mut t = TextView::new(1, "logs".into(), TextKind::Logs);
        t.lines = (0..100).map(|i| if i % 10 == 0 { format!("panic {i}") } else { format!("ok {i}") }).collect();
        t.height = 3;
        t.follow = false;
        t.search = "panic".into();
        t.scroll = 5; // "panic 50"
        let a = t.anchor();
        assert_eq!(a, Some(50));
        t.search.clear();
        t.restore(a);
        assert_eq!(t.scroll, 50, "clearing the filter keeps the line on top");
        t.scroll = 55;
        let a = t.anchor();
        t.search = "panic".into();
        t.restore(a);
        assert_eq!(t.shown()[t.scroll], 60, "filtering moves to the next match");
        assert_eq!(t.max_scroll(), 7);

        // A filter that matches nothing has no top line: clearing it goes back
        // to the line on top when `/` was pressed.
        t.search.clear();
        t.scroll = 42;
        t.filter_anchor = t.anchor();
        t.search = "erorr".into();
        t.restore(t.anchor());
        assert!(t.shown().is_empty());
        let a = t.anchor();
        t.search.clear();
        t.restore(a);
        assert_eq!(t.scroll, 42);
    }

    #[test]
    fn search_is_taken_as_typed_but_a_log_filter_is_trimmed() {
        let mut t = TextView::new(1, "yaml".into(), TextKind::Yaml);
        t.lines = ["name: a", "  name: b", "tag: !!binary"].map(String::from).to_vec();
        t.height = 1;
        t.search = "  name:".into();
        assert!(t.find(true));
        assert_eq!(t.scroll, 1, "leading spaces count in a search");
        t.search = "!!binary".into();
        assert!(t.find(true));
        assert_eq!(t.scroll, 2, "! is literal in a search");
        assert!(t.line_filter().is_some_and(|f| !f.not));
        let f = LineFilter::parse(" !error ").unwrap();
        assert!(f.not && f.hit("all good") && !f.hit("an ERROR"));
    }

    #[test]
    fn text_search_jumps_and_keeps_every_line() {
        let mut t = TextView::new(1, "yaml".into(), TextKind::Yaml);
        t.lines = (0..30).map(|i| format!("key{i}: {}", if i % 10 == 5 { "image" } else { "x" })).collect();
        t.height = 5;
        t.search = r"IMAGE$".into();
        assert_eq!(t.shown().len(), 30, "YAML and describe are not filtered");
        assert!(t.find(true));
        assert_eq!(t.scroll, 5);
        assert!(t.find(true));
        assert_eq!(t.scroll, 15);
        assert!(t.find(false));
        assert_eq!(t.scroll, 5);
        t.search = "nothing".into();
        assert!(!t.find(true));
    }

    #[test]
    fn parses_row_filters() {
        let hits = |f: &str, text: &str| match RowFilter::parse(f) {
            RowFilter::Match(re) => re.is_match(text),
            RowFilter::NotMatch(re) => !re.is_match(text),
            other => panic!("{f:?} parsed as {other:?}"),
        };
        assert_eq!(RowFilter::parse(""), RowFilter::None);
        assert_eq!(RowFilter::parse("!"), RowFilter::None);
        assert!(hits("Web", "my-web-1") && !hits("Web", "db"), "plain text, any case");
        assert!(hits("!Running", "Pending") && !hits("!Running", "running"));
        assert!(hits("^web-\\d+$", "WEB-12") && !hits("^web-\\d+$", "web-x"), "a regex");
        assert!(hits("\\b0/\\d+", "0/2") && !hits("\\b0/\\d+", "10/12") && !hits("\\b0/\\d+", "3/3"));
        assert!(hits("!\\b0/\\d+", "3/3") && !hits("!\\b0/\\d+", "0/2"));
        assert!(hits("web-(", "web-(1)") && !hits("web-(", "web-1"), "not a regex: matched as written");
        assert!(hits("a[", "data[0]"));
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
