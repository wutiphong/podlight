//! Live resource lists: starting a list's watches once it is read, applying
//! their changes, and what to do when they end ([`crate::watch`]).

use std::time::{Duration, Instant};

use super::*;
use crate::watch::{self as live, Change, End, Shape, Target};

impl App {
    /// Whether lists watch at all (config `watch: false` turns it off).
    pub(super) fn watching_on(&self) -> bool {
        self.config.watch != Some(false)
    }

    /// Whether the list at `t` should watch rather than poll.
    pub(super) fn should_watch(&self, t: &TableView) -> bool {
        if !self.watching_on() || t.no_watch.is_some() {
            return false;
        }
        match &t.source {
            Source::List(q) => live::watchable(&q.resource),
            Source::Workloads { .. } => true,
            _ => false,
        }
    }

    /// The view at `i` was listed: start its watches (only the view on top watches).
    pub(super) fn start_watches(&mut self, id: u64, seq: u64, targets: Vec<Target>, shape: Shape) {
        let top = self.views.len().saturating_sub(1);
        let kube = self.kube.clone();
        let tx = self.tx.clone();
        let Some(i) = self.views.iter().position(|v| matches!(v, View::Table(t) if t.id == id)) else { return };
        // Asked again here: the config file is read after the first list starts.
        let wanted = matches!(&self.views[i], View::Table(t) if self.should_watch(t));
        let View::Table(t) = &mut self.views[i] else { return };
        if seq != t.load_seq {
            return;
        }
        if !wanted {
            t.live = Live::Poll;
            return;
        }
        if i != top {
            t.resume = true;
            return;
        }
        let mut watches = Watches::default();
        for target in targets {
            let (kube, tx, shape, columns) = (kube.clone(), tx.clone(), shape.clone(), t.base.columns.clone());
            let kind = target.workload.as_ref().map(|w| w.0.clone());
            let task = tokio::spawn(async move {
                let send =
                    |changes: Vec<Change>| tx.send(Msg::WatchRows { id, seq, kind: kind.clone(), changes }).is_ok();
                let end = live::run(&kube, &target, &columns, &shape, send).await;
                let _ = tx.send(Msg::WatchEnd { id, seq, end });
            });
            watches.0.push(task.abort_handle());
        }
        t.watches = watches;
        t.live = Live::Watching;
        t.retry_at = None;
        t.watched_at = Some(Instant::now());
    }

    pub(super) fn on_watch_rows(&mut self, id: u64, seq: u64, kind: Option<String>, changes: Vec<Change>) {
        let metrics = &self.metrics;
        let Some(i) = self.views.iter().position(|v| matches!(v, View::Table(t) if t.id == id)) else { return };
        let View::Table(t) = &mut self.views[i] else { return };
        if seq != t.load_seq {
            return;
        }
        // Rows do not reset the failures: a stream cut a few seconds in still
        // delivers some, and would retry every second for good (see `on_watch_end`).
        if live::apply(&mut t.base, changes, kind.as_deref()) {
            // Keep the decorations: WARN for the rows it knows, CPU/MEM from the latest sample.
            let at = t.decorated_at;
            t.decorate(metrics);
            t.decorated_at = at;
        } else {
            // The server's columns changed: list again.
            self.load(i);
        }
    }

    pub(super) fn on_watch_end(&mut self, id: u64, seq: u64, end: End) {
        let Some(i) = self.views.iter().position(|v| matches!(v, View::Table(t) if t.id == id)) else { return };
        let View::Table(t) = &mut self.views[i] else { return };
        if seq != t.load_seq {
            return;
        }
        // One watch ending ends them all: the list is read again as a whole. The
        // others' ends, already sent for this load (one network drop ends them
        // all), are not counted again.
        t.watches = Watches::default();
        t.load_seq += 1;
        match end {
            End::Closed | End::Gone => {
                t.watch_fails = 0;
                self.load(i)
            }
            End::Unsupported(why) => {
                let title = t.title();
                t.no_watch = Some(why.clone());
                t.live = Live::Poll;
                self.flash(Level::Warn, format!("{title}: cannot watch ({why}); refreshing it by listing instead"));
            }
            End::Failed(why) => {
                // A watch that ran a good while before failing starts the count
                // again; failures in quick succession (rows or not) add up.
                if t.watched_at.is_some_and(|at| at.elapsed() >= live::HEALTHY) {
                    t.watch_fails = 0;
                }
                t.watch_fails += 1;
                if t.watch_fails >= WATCH_TRIES {
                    let title = t.title();
                    t.no_watch = Some(why.clone());
                    t.live = Live::Poll;
                    self.flash(Level::Warn, format!("{title}: watching keeps failing ({why}); listing instead"));
                } else {
                    t.live = Live::Reconnecting;
                    t.retry_at = Some(Instant::now() + Duration::from_secs(1 << (t.watch_fails - 1)));
                }
            }
        }
    }

    pub(super) fn on_warnings(
        &mut self,
        id: u64,
        seq: u64,
        warnings: Option<std::collections::HashMap<(Option<String>, String), i64>>,
        refresh: bool,
    ) {
        let metrics = &self.metrics;
        if let Some(t) = self.views.iter_mut().find_map(|v| match v {
            View::Table(t) if t.id == id => Some(t),
            _ => None,
        }) {
            // Only the refresh's own answer ends it (a list sends its own too).
            if refresh {
                t.warnings_inflight = false;
            }
            // For an older list (another namespace or selector): not these rows.
            if seq != t.load_seq {
                return;
            }
            // A refresh that failed keeps the last counts; a list that failed has none.
            match warnings {
                Some(w) => t.warnings = Some(w),
                None if refresh => return,
                None => t.warnings = None,
            }
            // Applied at once only to a watched list; a polled one gets them with its rows.
            if t.live == Live::Watching {
                t.decorate(metrics);
            }
        }
    }

    /// A Secret list shown wide (or with EXPIRES picked): read when its TLS
    /// certificates expire, and again every [`EXPIRES_EVERY`].
    pub(super) fn refresh_expires(&mut self, i: usize) {
        let Some(View::Table(t)) = self.views.get_mut(i) else { return };
        let Source::List(q) = &t.source else { return };
        let shown = t.wide || t.columns.as_ref().is_some_and(|c| c.iter().any(|n| n == "EXPIRES"));
        if !shown || t.expires_inflight || !crate::doctor::is_secrets(&q.resource) {
            return;
        }
        // The same namespace waits [`EXPIRES_EVERY`] after the last try, failed or not.
        if t.expires_at.as_ref().is_some_and(|(ns, at)| *ns == q.namespace && at.elapsed() < EXPIRES_EVERY) {
            return;
        }
        t.expires_inflight = true;
        let (id, ns, kube) = (t.id, q.namespace.clone(), self.kube.clone());
        self.spawn(async move {
            let expires = crate::doctor::tls_expiry(&kube, ns.as_deref()).await.ok();
            Msg::Expires { id, ns, expires }
        });
    }

    pub(super) fn on_expires(&mut self, id: u64, ns: Option<String>, expires: Option<crate::doctor::Expiry>) {
        let metrics = &self.metrics;
        let Some(t) = self.views.iter_mut().find_map(|v| match v {
            View::Table(t) if t.id == id => Some(t),
            _ => None,
        }) else {
            return;
        };
        t.expires_inflight = false;
        // A failure keeps what was read last, and waits as long to try again.
        t.expires_at = Some((ns.clone(), Instant::now()));
        if let Some(e) = expires {
            t.expires = Some((ns, e));
            t.decorate(metrics);
        }
    }

    /// The tick's part for live lists: stop the watches of lists another view
    /// covers, and keep the one on top fresh (ages, WARN, CPU/MEM, resync).
    pub(super) fn tick_live(&mut self) {
        let top = self.views.len().saturating_sub(1);
        self.refresh_expires(top);
        for v in &mut self.views[..top] {
            if let View::Table(t) = v
                && !t.watches.is_empty()
            {
                t.watches = Watches::default();
                t.resume = true;
            }
        }
        let on = self.watching_on();
        let Some(View::Table(t)) = self.views.get_mut(top) else { return };
        // `watch: false` in a config file read again: poll from now on.
        if !on && t.live != Live::Poll {
            t.watches = Watches::default();
            t.live = Live::Poll;
        }
        if t.resume && !t.inflight {
            t.resume = false;
            return self.load(top);
        }
        if t.live != Live::Watching || t.inflight {
            return;
        }
        if t.watched_at.is_some_and(|at| at.elapsed() >= RESYNC) {
            return self.load(top);
        }
        crate::watch::refresh_ages(&mut t.base);
        // Only when an age moved on: a change to the data makes the shown
        // rows be filtered and sorted again.
        if crate::watch::ages_stale(&t.data) {
            crate::watch::refresh_ages(&mut t.data);
        }
        if t.decorated_at.is_none_or(|at| at.elapsed() >= DECORATE_EVERY) {
            t.decorate(&self.metrics);
            // One events list at a time: a slow one is not stacked with more.
            if let Source::List(q) = &t.source
                && q.resource.kind == "Pod"
                && q.resource.group.is_empty()
                && !t.warnings_inflight
            {
                t.warnings_inflight = true;
                let (id, seq, ns, kube) = (t.id, t.load_seq, q.namespace.clone(), self.kube.clone());
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let warnings = events::pod_warnings(&kube, ns.as_deref()).await.ok();
                    let _ = tx.send(Msg::Warnings { id, seq, warnings, refresh: true });
                });
            }
        }
    }
}
