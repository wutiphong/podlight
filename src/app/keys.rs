//! Key handling for every mode and view.

use super::*;
use crate::logjson::Shape;

impl App {
    // ------------------------------------------------------------------ keys

    pub fn on_key(&mut self, key: KeyEvent) {
        // The user went somewhere before the start view could open.
        if let Some(start) = self.pending_start.take() {
            self.flash(Level::Info, format!("start: \"{start}\" skipped, as a key was pressed before it could open"));
        }
        let before = self.read_signature();
        self.on_key_inner(key);
        self.sync_xray();
        self.remember_namespace();
        self.note_read(before);
        self.preview_theme();
    }

    /// While the themes view is on top, show the selected theme; once it is
    /// left without `enter`, go back to the theme it was opened with.
    pub(super) fn preview_theme(&mut self) {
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
    pub(super) fn use_theme(&mut self, name: &str) {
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

    pub(super) fn on_key_inner(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.should_quit = true;
            return;
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Command(input) => self.on_command_key(key, input),
            Mode::Filter => self.on_filter_key(key),
            Mode::Jq { buf, hist } => self.on_jq_key(key, buf, hist),
            Mode::Confirm { message, action, since } => match key.code {
                KeyCode::Char('y') => self.run_action(action),
                KeyCode::Enter if since.elapsed() >= CONFIRM_SETTLE => self.run_action(action),
                KeyCode::Char('n') | KeyCode::Esc => {}
                _ => self.mode = Mode::Confirm { message, action, since },
            },
            Mode::Columns(mut p) => match key.code {
                KeyCode::Esc => {
                    let (view, before) = (p.view, p.before.clone());
                    self.preview_columns(view, before);
                }
                KeyCode::Enter => self.save_columns(*p, false),
                KeyCode::Char('r') => self.save_columns(*p, true),
                code => {
                    if let Some(no) = p.on_key(code) {
                        self.flash(Level::Warn, no);
                    }
                    let (view, shown) = (p.view, p.shown());
                    self.preview_columns(view, Some(shown));
                    self.mode = Mode::Columns(p);
                }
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

    /// The jq prompt of a log view: `enter` applies the filter (empty turns it
    /// off), a filter that does not compile keeps the prompt open.
    fn on_jq_key(&mut self, key: KeyEvent, mut buf: String, mut hist: Option<usize>) {
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let expr = buf.trim().to_string();
                // A filter still being tried here gives way to this one (or to off).
                self.jq_try += 1;
                let seq = self.jq_try;
                let Some(View::Text(t)) = self.views.last_mut() else { return };
                t.jq_try = seq;
                if expr.is_empty() {
                    let id = t.id;
                    return self.apply_jq(id, expr, None);
                }
                // On all the lines, in a process of its own; it applies when done.
                let key = LineKey { jq: Some(expr.clone()), ..t.line_key() };
                let mut lines: Vec<String> = t.lines.iter().map(|l| t.display(l).to_string()).collect();
                lines.sort_unstable();
                lines.dedup();
                // An empty object too, so that a view with no JSON lines yet (a
                // quiet pod, plain-text logs) still finds out a filter that never ends.
                lines.push("{}".into());
                let id = t.id;
                self.flash(Level::Info, format!("jq: trying {expr}…"));
                self.run_jq(id, Some(seq), key, lines, None);
                return;
            }
            KeyCode::Up | KeyCode::Down if !self.jq_history.is_empty() => {
                let last = self.jq_history.len() - 1;
                hist = match (hist, key.code == KeyCode::Up) {
                    (None, true) => Some(last),
                    (None, false) => None,
                    (Some(i), true) => Some(i.saturating_sub(1)),
                    (Some(i), false) if i < last => Some(i + 1),
                    (Some(_), false) => None,
                };
                buf = hist.map(|i| self.jq_history[i].clone()).unwrap_or_default();
            }
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(c) => buf.push(c),
            _ => {}
        }
        self.mode = Mode::Jq { buf, hist };
    }

    /// Run lines of the log view `id` through jq, once `wait` is over.
    fn run_jq(&self, id: u64, entered: Option<u64>, key: LineKey, lines: Vec<String>, wait: Option<Duration>) {
        self.spawn(async move {
            tokio::time::sleep(wait.unwrap_or_default()).await;
            let expr = key.jq.clone().unwrap_or_default();
            let result = crate::logjson::shapes(lines.clone(), key.tagged, key.pretty, expr).await;
            Msg::JqShaped { id, entered, key, lines, result }
        });
    }

    /// Run the jq filter of the log on screen over the lines it has not seen:
    /// new ones, or all when they are laid out another way. One run at a time,
    /// and at most 5 a second, as each starts a process.
    pub fn sync_jq(&mut self) {
        const EVERY: Duration = Duration::from_millis(200);
        let Some(View::Text(t)) = self.views.last_mut() else { return };
        if t.jq.is_none() || t.jq_busy {
            return;
        }
        let lines = t.unshaped();
        if lines.is_empty() {
            return;
        }
        t.jq_busy = true;
        let wait = t.jq_at.map(|at| EVERY.saturating_sub(at.elapsed()));
        t.jq_at = Some(Instant::now());
        let (id, key) = (t.id, t.line_key());
        self.run_jq(id, None, key, lines, wait);
    }

    /// What jq gave for lines that came after the filter.
    pub(super) fn on_jq_lines(
        &mut self,
        id: u64,
        key: LineKey,
        lines: Vec<String>,
        result: Result<Vec<Shape>, String>,
    ) {
        let Some(t) = self.find_text(id) else { return };
        t.jq_busy = false;
        match result {
            Ok(shapes) => t.take_shapes(key, lines, shapes),
            // Again for each new line would be no use.
            Err(e) if t.jq == key.jq => {
                let anchor = t.top();
                t.jq = None;
                if anchor.is_some() {
                    t.restore(anchor);
                }
                self.flash(Level::Error, format!("{e}; the filter is off"));
            }
            Err(_) => {}
        }
    }

    /// Use `jq` (None: off) in the log view `id`, kept in the prompt's history.
    pub(super) fn apply_jq(&mut self, id: u64, expr: String, jq: Option<(LineKey, Vec<String>, Vec<Shape>)>) {
        if !expr.is_empty() {
            self.jq_history.retain(|h| *h != expr);
            self.jq_history.push(expr.clone());
            if self.jq_history.len() > 50 {
                self.jq_history.remove(0);
            }
        }
        let Some(View::Text(t)) = self.views.iter_mut().find(|v| matches!(v, View::Text(t) if t.id == id)) else {
            return;
        };
        let anchor = t.top();
        let on = jq.is_some();
        t.jq = on.then(|| expr.clone());
        if let Some((key, lines, shapes)) = jq {
            t.take_shapes(key, lines, shapes);
        }
        // Nothing was on screen (the old filter gave nothing): stay where the view is.
        if anchor.is_some() {
            t.restore(anchor);
        }
        self.flash(Level::Info, if on { format!("jq: {expr}") } else { "jq filter off".into() });
    }

    pub(super) fn on_filter_key(&mut self, key: KeyEvent) {
        let Some(view) = self.views.last_mut() else { return };
        // A log filter changes which lines `scroll` counts: keep the top line.
        // Taken from the line on top when `/` was pressed, not from each
        // keystroke's narrower view, so it does not drift while typing.
        let anchor = match view {
            View::Text(t) if t.kind == TextKind::Logs => t.filter_anchor,
            _ => None,
        };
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
            View::Text(t) if t.kind == TextKind::Logs => t.restore(anchor),
            // Logs filter as you type; other text views jump to a match on enter.
            View::Text(t) if !keep && !t.search.is_empty() && t.kind != TextKind::Logs => {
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
        *t.data = TableData::default();
        t.loaded = false;
        t.marked.clear();
        self.load(i);
    }

    pub(super) fn on_normal_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(':') => {
                self.cmd_hist = None;
                self.cmd_cycle = None;
                self.refresh_ns_names();
                self.ctx_names = Default::default();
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
        self.on_view_key(key);
    }

    /// A key for the view on top, after `:`, hotkeys, plugins and the global
    /// keys (the mouse sends its keys here, so a hotkey cannot take them).
    pub(super) fn on_view_key(&mut self, key: KeyEvent) {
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

    pub(super) fn on_pulses_key(&mut self, key: KeyEvent) {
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

    pub(super) fn on_overview_key(&mut self, key: KeyEvent) {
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

    pub(super) fn on_text_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(View::Text(t)) = self.views.last_mut() else { return };
        let page = t.height.max(1) as isize;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if !t.search.is_empty() && key.code == KeyCode::Esc {
                    let anchor = t.top();
                    t.search.clear();
                    t.restore(anchor);
                } else if t.jq.is_some() && key.code == KeyCode::Esc {
                    let anchor = t.top();
                    t.jq = None;
                    if anchor.is_some() {
                        t.restore(anchor);
                    }
                    self.flash(Level::Info, "jq filter off");
                } else {
                    self.pop();
                }
            }
            KeyCode::Char('Y') => {
                // As shown: a filtered log copies only the lines it shows.
                let Ok(left_out) = t.left_out() else {
                    return self.flash(Level::Warn, "The jq filter is still running; copy again in a moment");
                };
                let text = t.shown_text(false);
                self.copy_noting(text, &left_out);
            }
            KeyCode::Down | KeyCode::Char('j') => t.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => t.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => t.scroll_by(page),
            KeyCode::Char('f') if ctrl => t.scroll_by(page),
            KeyCode::PageUp => t.scroll_by(-page),
            KeyCode::Char('b') if ctrl => t.scroll_by(-page),
            KeyCode::Home | KeyCode::Char('g') => {
                t.follow = false;
                t.go_to(0, 0);
            }
            KeyCode::End | KeyCode::Char('G') => {
                t.scroll = t.max_scroll();
                t.follow = t.kind == TextKind::Logs;
            }
            KeyCode::Char('f') if t.kind == TextKind::Logs => {
                if t.follow {
                    t.pause();
                } else {
                    t.follow = true;
                }
            }
            KeyCode::Char('s') if ctrl => self.save_text(),
            KeyCode::Char('r') if ctrl && t.kind == TextKind::Why => {
                let id = t.id;
                self.check_why(id);
            }
            KeyCode::Char('r') if ctrl && t.kind == TextKind::Drain => {
                let id = t.id;
                self.check_drain(id);
            }
            KeyCode::Enter if t.kind == TextKind::Drain => match t.drain.clone() {
                Some((node, Some(counts))) => self.confirm(
                    format!(
                        "Drain node {node}? It is cordoned, then every pod except DaemonSet and static pods is evicted.{counts}"
                    ),
                    Action::Drain { node },
                ),
                _ => self.flash(Level::Info, "Still checking the node"),
            },
            KeyCode::Char('r') if ctrl && t.kind == TextKind::NetPol => {
                let id = t.id;
                self.check_netpol(id);
            }
            KeyCode::Char('u') if t.kind == TextKind::Diff => match t.rollback.clone() {
                Some(revdiff::Rollback::Deployment { ns, deploy, rs, revision }) => self.confirm(
                    format!("Roll back Deployment {deploy} to revision {revision} (ReplicaSet {rs})?"),
                    Action::RolloutUndo { ns, deploy: None, rs: Some(rs) },
                ),
                Some(revdiff::Rollback::Helm { ns, name, revision }) => self.confirm(
                    format!("Roll back release {name} in {ns} to revision {revision}?"),
                    Action::HelmRollback { ns, name, revision },
                ),
                Some(revdiff::Rollback::None(kind)) => {
                    self.flash(Level::Info, format!("podlight has no rollback for a {kind}"))
                }
                None => self.flash(Level::Info, "The diff is still loading"),
            },
            KeyCode::Char('t') if t.kind == TextKind::Logs => {
                // The filter sees timestamps when they are shown, so the lines shown may change.
                let anchor = t.top();
                t.timestamps = !t.timestamps;
                t.restore(anchor);
            }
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
            KeyCode::Char('J') if t.kind == TextKind::Logs => {
                let anchor = t.top();
                t.pretty = !t.pretty;
                if anchor.is_some() {
                    t.restore(anchor);
                }
                let on = t.pretty;
                self.log_pretty = on;
                self.flash(Level::Info, if on { "Pretty JSON on" } else { "Pretty JSON off" });
            }
            KeyCode::Char('|') if t.kind == TextKind::Logs => {
                let buf = t.jq.clone().unwrap_or_default();
                self.mode = Mode::Jq { buf, hist: None };
            }
            KeyCode::Char('/') => {
                t.filter_anchor = t.top();
                self.mode = Mode::Filter;
            }
            KeyCode::Char('n' | 'N') if t.kind == TextKind::Logs => {
                self.flash(Level::Info, "In logs / keeps only the matching lines: scroll with j/k");
            }
            KeyCode::Char(c @ ('n' | 'N')) => {
                let found = t.find(c == 'n');
                if !found {
                    self.flash(Level::Warn, "No more matches");
                }
            }
            _ => {}
        }
    }

    pub(super) fn on_table_key(&mut self, key: KeyEvent) {
        if matches!(self.views.last(), Some(View::Table(t)) if t.xray.is_some()) && self.on_xray_key(key) {
            return;
        }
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
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) && self.details_visible => {
                self.scroll_details(1)
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) && self.details_visible => {
                self.scroll_details(-1)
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
            KeyCode::Char('i') if matches!(t.source, Source::Helm { .. }) => {
                self.push_table(Source::Charts { term: String::new() })
            }
            // Needs no row: an empty or filtered-out list can still add.
            KeyCode::Char('a') if matches!(t.source, Source::Contexts) => self.context_add_prompt(),
            KeyCode::Char('a') if matches!(t.source, Source::Repos) => {
                if !self.denied() {
                    self.mode = Mode::Input {
                        prompt: "Add repository: name URL".into(),
                        buf: String::new(),
                        action: Action::HelmRepoAdd,
                    };
                }
            }
            KeyCode::Char('u') if matches!(t.source, Source::Repos) => self.helm_repo_update(),
            KeyCode::Char('w') => {
                t.wide = !t.wide;
                self.refresh_expires(i);
            }
            KeyCode::Char('O') if matches!(t.source, Source::List(_)) => self.open_column_picker(),
            KeyCode::Char('N') => toggle_sort(t, SortKey::Name),
            KeyCode::Char('A') => toggle_sort(t, SortKey::Age),
            KeyCode::Char('C') => toggle_sort(t, SortKey::Cpu),
            KeyCode::Char('M') => toggle_sort(t, SortKey::Mem),
            KeyCode::Char(c @ ('<' | '>')) => step_sort(t, c == '>'),
            KeyCode::Char('S') => reverse_sort(t),
            KeyCode::Char(c @ ('c' | 'W')) if matches!(t.source, Source::Timeline(_)) => {
                let what = if c == 'c' { timeline::What::Change } else { timeline::What::Warning };
                t.timeline_keep = if t.timeline_keep == Some(what) { None } else { Some(what) };
                if let Some(r) = &t.timeline {
                    *t.data = r.to_table(t.timeline_keep);
                }
                t.state.select(Some(0));
            }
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
                        *t.data = r.to_table(*by_namespace);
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
            KeyCode::Char('r') if ctrl => {
                // Lists again, and tries watching again after it failed.
                if let Some(View::Table(t)) = self.views.get_mut(i) {
                    t.no_watch = None;
                    t.watch_fails = 0;
                }
                self.load(i)
            }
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
                    *t.data = TableData::default();
                    t.loaded = false;
                    self.load(i);
                } else if !t.marked.is_empty() {
                    t.marked.clear();
                } else {
                    self.pop();
                }
            }
            KeyCode::Char(' ') if matches!(t.source, Source::List(_) | Source::HelmHistory { .. }) => {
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
            KeyCode::Char(c @ '1'..='9') if t.follows_namespace() => match self
                .favorites()
                .get((c as u8 - b'1') as usize)
            {
                // A favorite may be a set (`shop,shop-db`).
                Some(ns) => match k8s::namespace_set(ns) {
                    Ok(set) => self.set_namespace(Some(set)),
                    Err(e) => self.flash(Level::Error, format!("Favorite {c}: {e}")),
                },
                None => self.flash(Level::Warn, format!("No namespace on {c} (config favorites, or the ones visited)")),
            },
            KeyCode::Char('i') if matches!(t.source, Source::List(_)) => {
                self.show_details = !self.show_details;
                if !self.details_visible && self.show_details {
                    self.flash(Level::Info, "Details pane needs a wider terminal (120+ columns)");
                }
            }
            _ => self.on_row_key(key),
        }
    }

    pub(super) fn set_namespace(&mut self, ns: Option<String>) {
        self.namespace = ns.clone();
        let i = self.views.len() - 1;
        if let Some(View::Table(t)) = self.views.last_mut() {
            match &mut t.source {
                Source::List(q) if q.resource.namespaced => {
                    q.namespace = ns.clone();
                    self.load(i);
                }
                Source::Workloads { namespace } | Source::Gitops { namespace } => {
                    *namespace = ns.clone();
                    self.load(i);
                }
                Source::Xray { namespace, name: None, .. } => {
                    *namespace = ns.clone();
                    self.load(i);
                }
                _ => {}
            }
        }
        self.flash(Level::Info, format!("Namespace: {}", ns.as_deref().unwrap_or("all")));
    }

    /// Actions on the selected row.
    pub(super) fn on_row_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(View::Table(t)) = self.views.last() else { return };
        let Some(row) = t.selected().cloned() else { return };
        match &t.source {
            Source::Contexts => {
                if key.code == KeyCode::Enter {
                    self.switch_context(row.name);
                } else {
                    self.on_context_key(key, row.name);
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
                    KeyCode::Char('!') => match (why::Kind::of_resource(&res.group, &res.kind), ns) {
                        (Some(kind), Some(ns)) => self.open_why(kind, ns, row.name),
                        _ => self.flash(Level::Info, "! does not explain this kind"),
                    },
                    _ => {}
                }
            }
            Source::Helm { .. } => {
                let ns = row.namespace.clone().unwrap_or_default();
                let name = row.name.clone();
                let revision: i64 = row.cells.get(2).and_then(|r| r.parse().ok()).unwrap_or(1);
                let status = row.cells.get(3).cloned().unwrap_or_default();
                match key.code {
                    KeyCode::Enter => self.push_table(Source::HelmHistory { ns, name }),
                    KeyCode::Char('v') => self.open_helm_text(ns, name, revision, false),
                    KeyCode::Char('m') => self.open_helm_text(ns, name, revision, true),
                    KeyCode::Char('r') if revision > 1 => self.confirm(
                        format!("Roll back release {name} in {ns} to revision {}?", revision - 1),
                        Action::HelmRollback { ns, name, revision: revision - 1 },
                    ),
                    KeyCode::Char('r') => self.flash(Level::Warn, format!("{name} has no earlier revision")),
                    KeyCode::Char('e') => self.helm_upgrade(ns, name, revision, &status, false),
                    KeyCode::Char('U') => self.helm_upgrade(ns, name, revision, &status, true),
                    KeyCode::Char('d') if ctrl => self.confirm(
                        format!("Uninstall release {name} from {ns}? This deletes everything it installed."),
                        Action::HelmUninstall { ns, name },
                    ),
                    _ => {}
                }
            }
            Source::Charts { .. } => {
                let version = row.cells.get(1).cloned().unwrap_or_default();
                match key.code {
                    KeyCode::Enter => self.helm_install_form(row.name, version),
                    KeyCode::Char('v') => self.open_chart_values(row.name, version),
                    _ => {}
                }
            }
            Source::Repos => {
                if key.code == KeyCode::Char('d') && ctrl {
                    let name = row.name;
                    self.confirm(format!("Remove repository {name}?"), Action::HelmRepoRemove { name });
                }
            }
            Source::HelmVersions { ns, name, chart, .. } => {
                if key.code == KeyCode::Enter {
                    let (ns, name, chart) = (ns.clone(), name.clone(), chart.clone());
                    self.helm_upgrade_to(ns, name, chart, row.cells.get(1).cloned().unwrap_or_default());
                }
            }
            Source::Dir(_) => {
                let path = std::path::PathBuf::from(&row.name);
                let kind = row.cells.get(1).map(String::as_str);
                let kustomize = kind == Some("kustomize");
                let is_dir = kustomize || kind == Some("dir");
                match key.code {
                    KeyCode::Enter if is_dir => self.push_table(Source::Dir(path)),
                    KeyCode::Char('y') if kustomize => self.kustomize_build(path),
                    KeyCode::Char('d') if kustomize => {
                        let cmd = manifests::Kustomize::Diff.command(self.kube.kubectl_base(), &path);
                        self.diff_local(format!("Diff {} (kustomize)", path.display()), cmd);
                    }
                    KeyCode::Char('a') if kustomize => self.kustomize_apply(path),
                    KeyCode::Enter | KeyCode::Char('y') if !is_dir => {
                        let id = self.open_text(path.display().to_string(), TextKind::Yaml);
                        let result = std::fs::read_to_string(&path).map_err(|e| e.to_string());
                        self.on_msg(Msg::Text { id, result });
                    }
                    KeyCode::Char('a') if !is_dir => self
                        .confirm(format!("Apply {} to {}?", path.display(), self.kube.context), Action::Apply { path }),
                    KeyCode::Char('d') if !is_dir => {
                        let mut cmd = self.kube.kubectl_base();
                        cmd.extend(["diff".into(), "-f".into(), path.display().to_string()]);
                        self.diff_local(format!("Diff {}", path.display()), cmd);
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
                            *t.data = TableData::default();
                            t.loaded = false;
                            let i = self.views.len() - 1;
                            self.load(i);
                        }
                    }
                    _ => {}
                }
            }
            Source::Rightsize { .. } => {
                let live = t.rightsize.as_ref().and_then(|l| l.report.as_ref());
                let Some(l) = live.and_then(|r| r.line(&row)).cloned() else { return };
                let Some(res) = self.find_resource(&l.kind) else { return };
                let ns = Some(l.namespace.clone());
                match key.code {
                    KeyCode::Enter | KeyCode::Char('R') => {
                        if !l.suggestion.changes() {
                            let why = match l.state {
                                crate::rightsize::State::Waiting => "no suggestion before 2 minutes of samples",
                                crate::rightsize::State::NoData => "no usage measured for it",
                                crate::rightsize::State::WholePod => {
                                    "its pod sets them for all containers (y, e: YAML)"
                                }
                                _ => "its requests are within 20% of the suggestion",
                            };
                            self.flash(Level::Info, format!("Nothing suggested for {}: {why}", l.container));
                        }
                        let values = l.form_values();
                        self.begin_edit_resources(res, ns, l.workload, false, Some((l.container, values)));
                    }
                    KeyCode::Char('d') => self.open_describe(res, ns, l.workload),
                    KeyCode::Char('y') => self.open_yaml(res, ns, l.workload),
                    _ => {}
                }
            }
            Source::Deprecations { .. } => {
                let Some(f) = t.deprecations.as_ref().and_then(|r| r.finding(&row)).cloned() else { return };
                match (f.source, key.code) {
                    (crate::deprecations::Source::Helm, KeyCode::Enter) => {
                        if let Some((ns, name)) = f.release {
                            self.push_table(Source::HelmHistory { ns, name });
                        }
                    }
                    (crate::deprecations::Source::Applied, KeyCode::Enter | KeyCode::Char('d')) => {
                        let Some(res) = f.resource.as_deref().and_then(|r| self.find_resource(r)) else {
                            return self.flash(Level::Warn, format!("{} is not served by this cluster", f.kind));
                        };
                        let ns = f.namespace.clone().filter(|_| res.namespaced);
                        if key.code == KeyCode::Enter {
                            self.open_yaml(res, ns, f.name);
                        } else {
                            self.open_describe(res, ns, f.name);
                        }
                    }
                    _ => {}
                }
            }
            Source::Gitops { .. } => {
                let kind = t.data.columns.iter().position(|c| c.name == "KIND").and_then(|i| row.cells.get(i));
                let Some(kind) = kind.and_then(|k| gitops::Kind::parse(k)) else { return };
                let (ns, name) = (row.namespace.clone().unwrap_or_default(), row.name.clone());
                match key.code {
                    KeyCode::Enter => self.push_table(Source::GitopsManaged { kind, ns, name }),
                    KeyCode::Char('v') if kind == gitops::Kind::HelmRelease => self.open_flux_release(ns, name),
                    KeyCode::Char('!') => self.open_why(why::Kind::Gitops(kind), ns, name),
                    KeyCode::Char('s') => self.begin_gitops(kind, ns, name, Some(gitops::Verb::Sync)),
                    KeyCode::Char('r') => self.begin_gitops(kind, ns, name, Some(gitops::Verb::Refresh)),
                    KeyCode::Char('z') => self.begin_gitops(kind, ns, name, None),
                    KeyCode::Char('d' | 'y') => {
                        let Some(res) = self.resource_of(kind.group(), kind.name()) else { return };
                        if key.code == KeyCode::Char('y') {
                            self.open_yaml(res, Some(ns), name);
                        } else {
                            self.open_describe(res, Some(ns), name);
                        }
                    }
                    _ => {}
                }
            }
            Source::Timeline(_) => {
                let Some(e) = t.timeline.as_ref().and_then(|r| r.entry(&row)).cloned() else { return };
                if key.code == KeyCode::Char('=') {
                    return match timeline::diff_of(&e) {
                        Some(req) => self.open_diff(req),
                        None => self.flash(Level::Info, "= compares the two revisions of a row that made one"),
                    };
                }
                let (kind, ns, name) = e.object;
                // A create whose object is gone has no name.
                if name.is_empty() {
                    return self.flash(Level::Info, "This row does not say which object it was");
                }
                if kind == timeline::RELEASE {
                    if key.code == KeyCode::Enter {
                        self.push_table(Source::HelmHistory { ns, name });
                    }
                    return;
                }
                let (group, kind) = timeline::split_kind(&kind);
                // An event may not say the group of its object.
                let any = || self.resources.iter().find(|r| group.is_empty() && r.kind == kind).cloned();
                let Some(res) = self.resource_of(group, kind).or_else(any) else { return };
                let ns = res.namespaced.then_some(ns);
                match key.code {
                    KeyCode::Enter | KeyCode::Char('d') => self.open_describe(res, ns, name),
                    KeyCode::Char('y') => self.open_yaml(res, ns, name),
                    KeyCode::Char('!') => match (why::Kind::of_resource(&res.group, &res.kind), ns) {
                        (Some(kind), Some(ns)) => self.open_why(kind, ns, name),
                        _ => self.flash(Level::Info, "! does not explain this kind"),
                    },
                    _ => {}
                }
            }
            Source::GitopsManaged { .. } => {
                let at =
                    t.data.columns.iter().position(|c| c.name == "CLUSTER").and_then(|i| row.cells.get(i)).cloned();
                if let Some(at) = at {
                    return self.flash(Level::Warn, format!("{} is in another cluster: {at}", row.name));
                }
                // KIND is `Deployment.apps`.
                let cell = row.cells.first().cloned().unwrap_or_default();
                let (kind, group) = cell.split_once('.').unwrap_or((&cell, ""));
                let Some(res) = self.resource_of(group, kind) else {
                    return self.flash(Level::Warn, format!("{cell} is not served by this cluster"));
                };
                let ns = row.namespace.clone().filter(|_| res.namespaced);
                match key.code {
                    KeyCode::Enter if k8s::has_pod_selector(kind) => self.drill(res, ns, row.name),
                    KeyCode::Enter | KeyCode::Char('y') => self.open_yaml(res, ns, row.name),
                    KeyCode::Char('d') => self.open_describe(res, ns, row.name),
                    KeyCode::Char('!') => match (why::Kind::of_resource(&res.group, &res.kind), ns) {
                        (Some(kind), Some(ns)) => self.open_why(kind, ns, row.name),
                        _ => self.flash(Level::Info, "! does not explain this kind"),
                    },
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
                let mut marked: Vec<i64> = t.marked.iter().filter_map(|(_, r)| r.parse().ok()).collect();
                marked.sort_unstable();
                let earlier = t.data.rows.iter().any(|r| r.name.parse::<i64>().is_ok_and(|n| n < revision));
                match key.code {
                    KeyCode::Char('=') => {
                        let (from, to) = match marked[..] {
                            [] if !earlier => {
                                return self.flash(Level::Warn, format!("Nothing before revision {revision}"));
                            }
                            [] => (None, Some(revision)),
                            [a, b] => (Some(a), Some(b)),
                            _ => return self.flash(Level::Warn, "Mark two revisions to compare them (space)"),
                        };
                        let span = match (from, to) {
                            (Some(a), Some(b)) => format!("{a}→{b}"),
                            _ => format!("{revision} against the one before"),
                        };
                        self.on_msg(Msg::Prompt {
                            prompt: format!("Diff {name} {span}: values or manifest (v/m, enter: values)"),
                            initial: String::new(),
                            action: Action::HelmDiff { ns, name, from, to },
                        });
                    }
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
                self.on_container_key(key, ns, pod, row.name);
            }
            Source::Xray { namespace, .. } => {
                let ns = namespace.clone();
                self.on_xray_row_key(key, ns);
            }
            Source::List(q) => {
                let q = q.clone();
                self.on_object_key(key, &q, row);
            }
            Source::Workloads { namespace } => {
                // A row's kind decides what its keys do, as in that kind's own list.
                let kind = t.data.columns.iter().position(|c| c.name == "KIND").and_then(|i| row.cells.get(i)).cloned();
                let plural = crate::workloads::KINDS.iter().find(|(k, _)| Some(*k) == kind.as_deref()).map(|(_, p)| *p);
                let Some(resource) = plural.and_then(|p| self.find_resource(p)) else { return };
                let q =
                    ListQuery { resource, namespace: namespace.clone(), label_selector: None, field_selector: None };
                self.on_object_key(key, &q, row);
            }
        }
    }

    /// Keys on a container of a pod (the containers list, an xray node).
    pub(super) fn on_container_key(&mut self, key: KeyEvent, ns: String, pod: String, container: String) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let pods = self.pods();
        match key.code {
            KeyCode::Enter | KeyCode::Char('l' | 'p') => self.open_logs(LogSpec {
                ns,
                target: LogTarget::Pod { pod, container: Some(container) },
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
            KeyCode::Char('s') => self.shell(ns, pod, Some(container)),
            KeyCode::Char('T') => self.attach(ns, pod, Some(container)),
            KeyCode::Char('t') if ctrl => self.begin_copy(ns, pod, Some(container)),
            KeyCode::Char('D') => self.debug(ns, pod, Some(container)),
            KeyCode::Char('F') => self.begin_forward("Pod".into(), ns, pod, Some(container)),
            KeyCode::Char('y') => self.open_yaml(pods, Some(ns), pod),
            KeyCode::Char('d') => self.open_describe(pods, Some(ns), pod),
            KeyCode::Char('!') => self.open_why(why::Kind::Pod, ns, pod),
            _ => {}
        }
    }

    /// Keys on one object of a list (`q`): drill down, logs, describe, delete,
    /// restart... The workloads view sends its rows here too, with their kind's list.
    pub(super) fn on_object_key(&mut self, key: KeyEvent, q: &ListQuery, row: Row) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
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
            KeyCode::Char('=') => match revdiff::Kind::of(&res.kind) {
                Some(kind) => self.diff_row(kind, ns.unwrap_or_default(), name),
                None => self.flash(
                    Level::Info,
                    "= compares revisions of Deployments, StatefulSets, DaemonSets, ReplicaSets and Helm releases",
                ),
            },
            KeyCode::Char('!') => match why::Kind::of_resource(&res.group, &res.kind) {
                Some(kind) => self.open_why(kind, ns.unwrap_or_default(), name),
                None => self.flash(
                    Level::Info,
                    "! explains pods, workloads, Gateways, routes, Ingresses, autoscalers and GitOps objects",
                ),
            },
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
                self.open_drain(name);
            }
            KeyCode::Char('t') if res.kind == "CronJob" => {
                self.confirm(
                    format!("Run CronJob {name} now (creates a Job)?"),
                    Action::TriggerCronJob { ns: ns.unwrap_or_default(), name },
                );
            }
            KeyCode::Char('s') if res.kind == "CronJob" => {
                // The CronJob list has a SUSPEND column, the workloads view a STATUS.
                let Some(View::Table(t)) = self.views.last() else { return };
                let cell = |name: &str| {
                    t.data.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)).and_then(|i| row.cells.get(i))
                };
                let suspended = cell("suspend").is_some_and(|v| v.eq_ignore_ascii_case("true"))
                    || cell("status").is_some_and(|v| v == "Suspended");
                let verb = if suspended { "Resume" } else { "Suspend" };
                self.confirm(
                    format!("{verb} CronJob {name}?"),
                    Action::SuspendCronJob { ns: ns.unwrap_or_default(), name, suspend: !suspended },
                );
            }
            KeyCode::Char('K') if is_pod && res.can("delete") => {
                let targets = self.targets();
                self.confirm(
                    format!(
                        "Kill {}? Deleted at once (grace period 0): containers get no time to stop.",
                        describe_targets("Pod", &targets)
                    ),
                    Action::Kill { targets },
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
                self.push_table(Source::Xray { kind: Some(res.kind), namespace: ns, name: Some(name) });
            }
            // Core v1 only: a CRD of kind Secret in another group is not one.
            KeyCode::Char('v') if crate::data::editable(&res) => {
                self.edit_data(res.kind == "Secret", ns.unwrap_or_default(), name)
            }
            KeyCode::Char('x') if res.kind == "Secret" && res.group.is_empty() => {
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
                cmd.extend(["edit".into(), res.kubectl_name()]);
                if let (Some(ns), true) = (ns.clone(), res.namespaced) {
                    cmd.extend(["-n".into(), ns]);
                }
                // `--` ends the flags: an RBAC object may be named like `--context=prod`.
                cmd.extend(["--".into(), name.clone()]);
                self.edit_unless_managed(res, ns, name, cmd);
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
            KeyCode::Char('F') => self.flash(Level::Warn, "Port-forward works on pods, containers and services"),
            KeyCode::Char('m') if is_pod => {
                let ns = ns.unwrap_or_default();
                self.open_metrics(MetricKey::Pod(ns.clone(), name.clone()), format!("Pod {ns}/{name}"))
            }
            KeyCode::Char('m') if res.kind == "Node" => {
                self.open_metrics(MetricKey::Node(name.clone()), format!("Node {name}"))
            }
            KeyCode::Char('s') if matches!(res.kind.as_str(), "DaemonSet" | "Job") => {
                self.flash(Level::Warn, format!("A {} cannot be scaled", res.kind))
            }
            KeyCode::Char('l' | 's' | 'p') => {
                self.flash(Level::Warn, "Logs/shell are available on pods and workloads (Enter to drill down)")
            }
            _ => {}
        }
    }
}
