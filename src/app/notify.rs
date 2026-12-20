//! `:notify`: watch Warning events in the namespace on screen and tell the
//! user about new problems (`crate::notify` has the rules).

use super::*;
use crate::notify::{self as rules, Grouper, Mode, Problem};

/// Notification state: the mode asked for, how it is carried out here, and
/// the watches running for it.
#[derive(Default)]
pub struct Notify {
    /// What the config or `:notify` asked for.
    pub mode: Mode,
    /// What is used: `desktop` becomes `terminal` over SSH or without a notifier.
    pub via: Mode,
    /// The notifier program for `desktop`.
    notifier: Option<&'static str>,
    /// The fallback was told once.
    said_fallback: bool,
    /// Context and namespace scope being watched.
    key: Option<String>,
    /// Bumped each time the watches start again; older events are dropped.
    pub(super) generation: u64,
    tasks: Vec<AbortHandle>,
    grouper: Option<Grouper>,
}

impl App {
    /// Use `mode` from now on (the config at start, or `:notify`); true when
    /// a flash said it falls back to another.
    pub fn set_notify(&mut self, mode: Mode) -> bool {
        let notifier = rules::notifier();
        let (via, why) = rules::effective(mode, std::env::var_os("SSH_CONNECTION").is_some(), notifier);
        self.notify.mode = mode;
        self.notify.via = via;
        self.notify.notifier = notifier;
        self.sync_notify();
        match why {
            Some(why) if !self.notify.said_fallback => {
                self.notify.said_fallback = true;
                self.flash(Level::Warn, why);
                true
            }
            _ => false,
        }
    }

    /// The namespace scope notifications watch: the view on top's, else the
    /// current namespace (as `:warnings`).
    fn notify_scope(&self) -> Option<String> {
        if let Some(View::Table(t)) = self.views.iter().rev().find(|v| !matches!(v, View::Help)) {
            match &t.source {
                Source::List(q) if q.resource.namespaced => return q.namespace.clone(),
                Source::Workloads { namespace } | Source::Gitops { namespace } | Source::Xray { namespace, .. } => {
                    return namespace.clone();
                }
                Source::Events(q) => return q.namespace.clone(),
                _ => {}
            }
        }
        self.namespace.clone()
    }

    /// Start, move or stop the watches to match the mode and the scope; call
    /// after each update.
    pub fn sync_notify(&mut self) {
        let want = (self.notify.mode != Mode::Off)
            .then(|| format!("{}\0{}", self.kube.context, self.notify_scope().unwrap_or_default()));
        if want != self.notify.key {
            self.restart_notify(want);
        }
    }

    /// Stop the watches, and start them again from now for `key`.
    fn restart_notify(&mut self, key: Option<String>) {
        for t in self.notify.tasks.drain(..) {
            t.abort();
        }
        self.notify.generation += 1;
        self.notify.key = key;
        if self.notify.key.is_none() {
            self.notify.grouper = None;
            return;
        }
        let now = jiff::Timestamp::now();
        match &mut self.notify.grouper {
            Some(g) => g.restart(now),
            None => self.notify.grouper = Some(Grouper::new(now)),
        }
        let scope = self.notify_scope();
        let namespaces: Vec<Option<String>> = match scope.as_deref() {
            None => vec![None],
            Some(set) => k8s::namespaces(Some(set)).into_iter().map(|n| Some(n.to_string())).collect(),
        };
        let generation = self.notify.generation;
        for ns in namespaces {
            let (kube, tx) = (self.kube.clone(), self.tx.clone());
            let task = tokio::spawn(async move {
                let send = |problem: Problem| tx.send(Msg::Notify { generation, problem }).is_ok();
                let why = rules::watch(kube, ns.clone(), send).await;
                if !why.is_empty() {
                    let at = ns.as_deref().unwrap_or("all namespaces");
                    let _ =
                        tx.send(Msg::Flash(Level::Warn, format!("Notifications: cannot watch events in {at}: {why}")));
                }
            });
            self.notify.tasks.push(task.abort_handle());
        }
    }

    /// After a shell or an editor: events meanwhile are not replayed.
    pub(super) fn resume_notify(&mut self) {
        if self.notify.key.is_some() {
            self.restart_notify(None);
            self.sync_notify();
        }
    }

    pub(super) fn on_notify(&mut self, generation: u64, problem: Problem) {
        if generation != self.notify.generation {
            return;
        }
        if let Some(g) = &mut self.notify.grouper {
            g.add(problem, Instant::now());
        }
        self.flush_notify();
    }

    /// Send what is due (joined events wait up to 15 seconds); called on each tick too.
    pub(super) fn flush_notify(&mut self) {
        let Some(text) = self.notify.grouper.as_mut().and_then(|g| g.due(Instant::now())) else { return };
        self.flash(Level::Warn, text.strip_prefix("podlight: ").unwrap_or(&text).to_string());
        match self.notify.via {
            Mode::Off => {}
            Mode::Bell => write_terminal("\x07"),
            Mode::Terminal => write_terminal(&rules::osc9(&text)),
            Mode::Desktop => {
                let Some(notifier) = self.notify.notifier else { return };
                let argv = rules::desktop_argv(notifier, &text);
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let out = tokio::process::Command::new(&argv[0])
                        .args(&argv[1..])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::piped())
                        .output()
                        .await;
                    let err = match out {
                        Ok(o) if o.status.success() => return,
                        Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
                        Err(e) => e.to_string(),
                    };
                    let _ = tx.send(Msg::Flash(Level::Warn, format!("{notifier} failed: {}", rules::cut(&err, 120))));
                });
            }
        }
    }

    /// `:notify [off|bell|terminal|desktop|save]`.
    pub(super) fn notify_command(&mut self, arg: Option<&str>) {
        match arg {
            None => {
                let text = self.notify_status();
                self.flash(Level::Info, text);
            }
            Some("save") => {
                let mode = self.notify.mode;
                let Some(path) = self.config_path.clone() else {
                    return self.flash(Level::Error, "Not saved: no config file path (set PODLIGHT_CONFIG or HOME)");
                };
                match config::save_notify(&path, mode) {
                    Ok(cfg) => {
                        self.config = cfg;
                        self.flash(Level::Info, format!("Saved notify: {} to {}", mode.name(), path.display()));
                    }
                    Err(e) => self.flash(Level::Error, format!("{e:#}")),
                }
            }
            Some(a) => match Mode::parse(a) {
                // A fallback's reason, just said, stays on screen.
                Some(mode) => {
                    if !self.set_notify(mode) {
                        let text = self.notify_status();
                        self.flash(Level::Info, text);
                    }
                }
                None => self.flash(Level::Error, format!("Usage: :notify [off|bell|terminal|desktop|save], not {a:?}")),
            },
        }
    }

    /// ctrl-k, while notifications are on: the watch they read.
    pub(super) fn notify_explain(&self) -> Vec<Item> {
        if self.notify.mode == Mode::Off {
            return Vec::new();
        }
        let c = self.cmds();
        let scope = self.notify_scope();
        let namespaces: Vec<Option<&str>> = match scope.as_deref() {
            None => vec![None],
            Some(set) => k8s::namespaces(Some(set)).into_iter().map(Some).collect(),
        };
        let mut items = vec![
            note(""),
            note(format!(
                "Notifications (:notify {}) watch Warning events from now on, and tell {}:",
                self.notify.mode.name(),
                rules::REASONS.join(", ")
            )),
        ];
        for ns in &namespaces {
            items.push(note(format!("GET {}", rules::watch_path(*ns, "RV"))));
        }
        for ns in &namespaces {
            items.push(
                c.kubectl(&format!("get events{} --field-selector type=Warning -w", explain::ns_flag(true, *ns))),
            );
        }
        items
    }

    fn notify_status(&self) -> String {
        let n = &self.notify;
        if n.mode == Mode::Off {
            return "Notifications off (:notify bell, terminal or desktop turns them on)".into();
        }
        let via = if n.via != n.mode { format!(" (through {})", n.via.name()) } else { String::new() };
        let at = self.notify_scope().unwrap_or_else(|| "all namespaces".into());
        format!("Notifications: {}{via}, for new warnings in {at} (:notify save keeps it)", n.mode.name())
    }
}

/// BEL or OSC 9 straight to the terminal, between frames: neither moves the
/// cursor, so the screen ratatui drew stays as it is.
fn write_terminal(bytes: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(bytes.as_bytes());
    let _ = out.flush();
}
