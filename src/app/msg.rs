//! Results of background tasks.

use super::*;

impl App {
    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            // Of the cluster before a context switch (it answered late): dropped.
            Msg::Discovered { context, .. } | Msg::Version { context, .. } if context != self.kube.context => {}
            Msg::Discovered { result: Ok(list), .. } => {
                self.resources = list;
                self.run_start();
            }
            Msg::Discovered { result: Err(e), .. } => {
                self.flash(Level::Error, format!("Discovery failed: {e}"));
                // Built-in views need no discovery; a resource gets the usual error.
                self.run_start();
            }
            Msg::Version { version, .. } => self.server_version = version,
            // Refused or failed: those visited and the favorites stand in, without a word.
            // A reply about the cluster before a context switch is dropped.
            Msg::NsNames { context, result: Ok(names) } if context == self.kube.context => {
                self.ns_names = Some((Instant::now(), names))
            }
            Msg::NsNames { .. } => {}
            Msg::Update(update) => {
                // Said once per version a run, in the flash as soon as it is
                // free; the footer badge stays.
                if crate::update::news(self.update_said.as_deref(), update.as_ref()) {
                    self.update_news = true;
                }
                self.update = update;
                self.show_update_news();
            }
            // `:web` given again while the first was still starting: a second
            // server came up on another port. Stop it, or nothing would stop it.
            Msg::Web(Ok(running)) if self.web.is_some() => {
                running.stop();
                if let Some(w) = &self.web {
                    self.flash(Level::Info, format!("Web UI: {} (:web stop to stop it)", w.url));
                }
            }
            Msg::Web(Ok(running)) => {
                running.open();
                self.flash(Level::Info, format!("Web UI: {} (:web stop to stop it)", running.url));
                self.web = Some(running);
            }
            Msg::Web(Err(e)) => self.flash(Level::Error, format!("Web UI failed to start: {e}")),
            // `:mcp` given again while the first was still starting (on a free
            // port, `port: 0`): stop the second, or nothing would stop it.
            Msg::Mcp(Ok(running)) if self.mcp.is_some() => {
                running.stop();
                if let Some(m) = &self.mcp {
                    self.flash(Level::Info, format!("MCP server: {} (:mcp stop to stop it)", m.url));
                }
            }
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
                // Columns are picked when drawn (`TableView::columns`), so every one stays
                // in the data for the `O` picker, sorting and fault checks.
                let picking = matches!(&self.mode, Mode::Columns(p) if p.view == id);
                let mut chosen = None;
                if let (Some(res), Ok(_)) = (res, result.as_mut()) {
                    chosen = Some(self.config.columns_for(&res).map(|(_, v)| v.clone()));
                }
                let metrics = &self.metrics;
                let found = self.views.iter_mut().find_map(|v| match v {
                    View::Table(t) if t.id == id => Some(t),
                    _ => None,
                });
                if let Some(t) = found {
                    if let Some(c) = chosen
                        && !picking
                    {
                        t.columns = c;
                    }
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
                    t.paging = None;
                    t.page_drawn = None;
                    if result.is_ok() {
                        // Whole, unless a ListNote that follows says it was cut short
                        // (and then it says so only if the last load was whole).
                        t.whole = true;
                        t.was_incomplete = std::mem::take(&mut t.incomplete);
                    }
                    match result {
                        // Resource lists keep the rows as listed, for their watches.
                        Ok(data) if matches!(t.source, Source::List(_) | Source::Workloads { .. }) => {
                            t.base = data;
                            t.error = None;
                            t.decorate(metrics);
                        }
                        Ok(data) => {
                            t.replace_data(data);
                            t.error = None;
                        }
                        Err(e) => {
                            // A watched list whose list failed tries again soon, as a dropped watch does.
                            if t.live == Live::Watching {
                                t.live = Live::Reconnecting;
                                t.retry_at = Some(Instant::now() + std::time::Duration::from_secs(2));
                            }
                            t.error = Some(e)
                        }
                    }
                }
            }
            Msg::Xray { id, seq, result } => {
                let Some(t) = self.views.iter_mut().find_map(|v| match v {
                    View::Table(t) if t.id == id => Some(t),
                    _ => None,
                }) else {
                    return;
                };
                if seq != t.load_seq {
                    return;
                }
                if let Some(at) = t.load_started {
                    t.load_took = at.elapsed();
                }
                t.inflight = false;
                t.loaded = true;
                match result {
                    Ok((roots, no_access)) => {
                        t.error = None;
                        if let Some(x) = t.xray.as_mut() {
                            x.set_roots(roots, no_access);
                        }
                        tree::sync(t);
                    }
                    Err(e) => t.error = Some(e),
                }
            }
            Msg::JqShaped { id, entered: None, key, lines, result } => self.on_jq_lines(id, key, lines, result),
            // Another filter was given in that view (or the filter turned off) since: it wins.
            Msg::JqShaped { id, entered, .. } if self.find_text(id).is_none_or(|t| Some(t.jq_try) != entered) => {}
            Msg::JqShaped { id, key, lines, result, .. } => {
                let expr = key.jq.clone().unwrap_or_default();
                match result {
                    Ok(shapes) => self.apply_jq(id, expr, Some((key, lines, shapes))),
                    Err(e) => {
                        self.flash(Level::Error, e);
                        // Still on that view: the prompt comes back with the filter, to fix it.
                        if matches!(self.views.last(), Some(View::Text(t)) if t.id == id)
                            && matches!(self.mode, Mode::Normal)
                        {
                            self.mode = Mode::Jq { buf: expr, hist: None };
                        }
                    }
                }
            }
            Msg::Text { id, result } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    match result {
                        Ok(s) => {
                            t.lines = s.lines().map(str::to_string).collect();
                            t.version += 1;
                        }
                        Err(e) => t.ended = Some(e),
                    }
                }
            }
            Msg::Diff { id, result } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    match result {
                        Ok(d) => {
                            let d = *d;
                            t.title = d.title;
                            t.lines = d.text.lines().map(str::to_string).collect();
                            t.how = d.how;
                            t.rollback = Some(d.rollback);
                            t.version += 1;
                        }
                        Err(e) => t.ended = Some(e),
                    }
                }
            }
            Msg::Why { id, result } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    match result {
                        Ok(r) => {
                            t.title = r.title();
                            t.lines = r.render(why::Surface::Tui).lines().map(str::to_string).collect();
                            t.version += 1;
                        }
                        Err(e) => t.ended = Some(e),
                    }
                }
            }
            Msg::DrainCheck { id, result } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    let counts = match result {
                        Ok(r) => {
                            t.lines = r.render().lines().map(str::to_string).collect();
                            t.version += 1;
                            r.counts()
                        }
                        Err(e) => {
                            t.ended = Some(e);
                            " It could not be checked first.".into()
                        }
                    };
                    if let Some(d) = &mut t.drain {
                        d.1 = Some(counts);
                    }
                }
            }
            Msg::NetPol { id, result } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    match result {
                        Ok((title, text)) => {
                            t.title = title;
                            t.lines = text.lines().map(str::to_string).collect();
                            t.version += 1;
                        }
                        Err(e) => t.ended = Some(e),
                    }
                }
            }
            Msg::LogLines { id, lines } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    t.add_log_lines(lines);
                }
            }
            Msg::LogEnd { id, error } => {
                if let Some(t) = self.find_text(id) {
                    t.loading = false;
                    t.ended = Some(error.unwrap_or_else(|| "stream closed".into()));
                }
            }
            Msg::PushList(q) => self.push_table(Source::List(q)),
            Msg::PushTable(source) => self.push_table(source),
            Msg::HelmEdit(edit) => self.helm_edit_values(*edit),
            Msg::DataEdit(d) => self.data_edit_open(*d),
            Msg::HelmDone(level, text, release) => {
                // The versions view picked the version; its marks are out of date now.
                if let (Some((rns, rname)), Some(View::Table(t))) = (&release, self.views.last())
                    && matches!(&t.source, Source::HelmVersions { ns, name, .. } if ns == rns && name == rname)
                {
                    self.pop();
                }
                self.flash(level, text);
                self.reload_helm_views();
            }
            Msg::JumpTo { kind, ns, name } => self.jump_to(kind, ns, name),
            Msg::Resources(form) => {
                if !self.denied() && matches!(self.mode, Mode::Normal) {
                    self.mode = Mode::Resources(form);
                }
            }
            Msg::ManagedPrompt { managed, prompt, initial, action } => {
                self.on_msg(Msg::Prompt { prompt, initial, action });
                if let Some(note) = managed.filter(|_| matches!(self.mode, Mode::Input { .. })) {
                    // As long as someone may look at the prompt.
                    self.flash = Some(Flash {
                        text: note,
                        level: Level::Warn,
                        at: Instant::now(),
                        ttl: std::time::Duration::from_secs(60),
                    });
                }
            }
            Msg::Prompt { prompt, initial, action } => {
                // Don't clobber something the user is typing or confirming.
                if matches!(
                    action,
                    Action::Scale { .. }
                        | Action::HelmChart { .. }
                        | Action::HelmVersion { .. }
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
            // A switch picked after this one is under way (its result may have
            // been queued before that switch began): the context picked last wins.
            Msg::Connected(started, _) if started != self.conn_gen.load(Ordering::SeqCst) => {}
            Msg::Connected(_, Ok(kube)) => {
                self.conn_gen.fetch_add(1, Ordering::SeqCst);
                // The start view is for the cluster podlight opened on.
                self.pending_start = None;
                // Namespaces to complete are the new cluster's.
                self.ns_names = None;
                // A question asked about the old cluster must not be answered
                // against the new one: its action names only namespace/name.
                let pending = matches!(self.mode, Mode::Confirm { .. } | Mode::Input { .. } | Mode::Resources(_));
                if pending {
                    self.mode = Mode::Normal;
                }
                self.after_external = None;
                if let Some((_, path)) = self.helm_edit.take() {
                    let _ = std::fs::remove_file(path);
                }
                if let Some((_, path)) = self.data_edit.take() {
                    let _ = std::fs::remove_file(path);
                }
                let cancelled = if pending { " (pending action cancelled)" } else { "" };
                self.flash(Level::Info, format!("Switched to context {}{cancelled}", kube.context));
                // The MCP server and the web UI keep their own connections
                // (each switches its own), so say which cluster they still show.
                let mut stays = Vec::new();
                if let Some(c) = self.mcp.as_ref().and_then(|m| m.context())
                    && c != kube.context
                {
                    stays.push(format!("the MCP server stays on {c}"));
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
                // Visited namespaces belong to the old cluster.
                self.recent_ns = vec![kube.default_ns.clone()];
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
            Msg::Connected(_, Err(e)) => {
                // Still on the old connection: the switch moved the generation
                // on, which stopped its metrics poller, so start it again.
                self.poll_metrics();
                self.flash(Level::Error, e);
            }
            Msg::Flash(level, text) => self.flash(level, text),
            Msg::Notify { generation, problem } => self.on_notify(generation, problem),
            Msg::Watch { id, seq, targets, shape } => self.start_watches(id, seq, targets, shape),
            Msg::WatchRows { id, seq, kind, changes } => self.on_watch_rows(id, seq, kind, changes),
            Msg::WatchEnd { id, seq, end } => self.on_watch_end(id, seq, end),
            Msg::Warnings { id, seq, warnings, refresh } => self.on_warnings(id, seq, warnings, refresh),
            Msg::Expires { id, ns, expires } => self.on_expires(id, ns, expires),
            Msg::TablePage { id, seq, table, first, remaining } => {
                // The config's columns for this list, as for a whole one.
                let res = self.views.iter().find_map(|v| match v {
                    View::Table(TableView { id: vid, source: Source::List(q), .. }) if *vid == id => {
                        Some(q.resource.clone())
                    }
                    _ => None,
                });
                let picking = matches!(&self.mode, Mode::Columns(p) if p.view == id);
                let chosen =
                    res.filter(|_| first && !picking).map(|r| self.config.columns_for(&r).map(|(_, v)| v.clone()));
                let metrics = &self.metrics;
                let view = self.views.iter_mut().find_map(|v| match v {
                    View::Table(t) if t.id == id => Some(t),
                    _ => None,
                });
                // Only for the load still running, and only while the view has no
                // whole list yet: a reload (a poll, a resync) keeps the rows it
                // shows until the new list is whole, rather than shrinking to a page.
                if let Some(t) = view
                    && seq == t.load_seq
                    && t.inflight
                    && !t.whole
                {
                    if let Some(c) = chosen {
                        t.columns = c;
                    }
                    if first {
                        t.base = table;
                    } else {
                        t.base.rows.extend(table.rows);
                    }
                    t.error = None;
                    t.loaded = true;
                    // Drawn at most a few times a second: each draw copies the rows so far.
                    // The count in the title is of the rows drawn.
                    if first || t.page_drawn.is_none_or(|at| at.elapsed() >= std::time::Duration::from_millis(250)) {
                        t.page_drawn = Some(Instant::now());
                        t.decorate(metrics);
                        t.paging = Some((t.base.rows.len(), remaining));
                    }
                }
            }
            Msg::ListNote { id, seq, incomplete, restarted } => {
                let view = self.views.iter_mut().find_map(|v| match v {
                    View::Table(t) if t.id == id => Some(t),
                    _ => None,
                });
                let Some(t) = view.filter(|t| seq == t.load_seq) else { return };
                // Said once, not on every poll (it would hide other messages).
                if let Some(e) = incomplete {
                    // Not watched: it polls, so the next load tries the whole list again.
                    let was = t.was_incomplete;
                    t.incomplete = true;
                    t.was_incomplete = true;
                    t.live = Live::Poll;
                    if !was {
                        self.flash(Level::Warn, format!("The list is incomplete: a page failed ({e})"));
                    }
                } else if restarted && !t.noted_restart {
                    t.noted_restart = true;
                    self.flash(Level::Info, "The list took too long to page through; read it whole");
                }
            }
            Msg::LeftOut { id, seq, failed } => {
                // Said once, not on every poll (it would hide other messages).
                let view = self.views.iter_mut().find_map(|v| match v {
                    View::Table(t) if t.id == id => Some(t),
                    _ => None,
                });
                // Not for an older load than the one shown (a namespace switch reloads).
                if let Some(t) = view
                    && seq == t.load_seq
                    && t.left_out != failed
                {
                    t.left_out = failed;
                    if !t.left_out.is_empty() {
                        let text = format!("Left out {}", t.left_out.join("; "));
                        self.flash(Level::Warn, text);
                    }
                }
            }
            Msg::AutoForward { ns, pod, target, pairs } => self.forward_all(ns, pod, target, &pairs),
            Msg::RunExternal(cmd) => {
                // Not over a values edit (or another command) about to run.
                if matches!(self.mode, Mode::Normal) && !self.editing() {
                    self.external = Some(cmd);
                }
            }
            Msg::Confirm { message, action } => {
                if let Some(why) = action.other_context(&self.kube.context) {
                    self.flash(Level::Error, why);
                } else if matches!(self.mode, Mode::Normal) && !self.editing() {
                    self.confirm(message, *action);
                }
            }
            Msg::Timeline { id, result } => {
                if let Some(View::Table(t)) = self.views.iter_mut().find(|v| matches!(v, View::Table(t) if t.id == id))
                {
                    t.inflight = false;
                    t.loaded = true;
                    match result {
                        Ok(r) => {
                            t.replace_data(r.to_table(t.timeline_keep));
                            t.timeline = Some(r);
                            t.error = None;
                        }
                        Err(e) => t.error = Some(e),
                    }
                }
            }
            Msg::OpenRelease { ns, name } => {
                if matches!(self.mode, Mode::Normal) {
                    self.push_table(Source::HelmHistory { ns, name });
                }
            }
            Msg::ManagedNote { since: asked, note } => {
                if let Mode::Confirm { message, since, .. } = &mut self.mode
                    && *since == asked
                {
                    message.push('\n');
                    message.push_str(&note);
                }
            }
            Msg::ConfirmExternal { message, cmd } => {
                if matches!(self.mode, Mode::Normal) && !self.editing() {
                    self.confirm(message, Action::External { cmd });
                }
            }
            Msg::Metrics(r) => {
                self.metrics.ingest(r);
                // Refill CPU/MEM columns now rather than at the next table refresh.
                let i = self.views.len() - 1;
                let metrics = &self.metrics;
                if let Some(View::Table(t)) = self.views.get_mut(i)
                    && !t.inflight
                    && matches!(&t.source, Source::List(q) if q.resource.kind == "Pod")
                {
                    // A watched list only needs the new numbers; a polled one lists again.
                    // Reconnecting waits for its retry rather than listing on each sample.
                    if t.live != Live::Poll {
                        t.decorate(metrics);
                    } else {
                        self.load(i);
                    }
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
                    *t.data = report.to_table(by_ns);
                    t.error = None;
                    t.cost = Some(*report);
                    t.select_by_key(key);
                }
            }
            Msg::Rightsize { id, loaded } => {
                let (kube, prices) = (self.kube.clone(), self.prices.clone());
                if let Some(t) = self.find_table(id) {
                    t.inflight = false;
                    t.loaded = true;
                    t.error = None;
                    let live = t.rightsize.get_or_insert_default();
                    live.loaded = Some(*loaded);
                    live.seen = usize::MAX;
                    let ns = live.loaded.as_ref().and_then(|l| l.namespace.clone());
                    if live.loaded.as_ref().is_some_and(|l| l.uses_metrics_server()) {
                        live.sampler.want(&kube, ns.as_deref());
                    }
                    let sampler = live.sampler.clone();
                    let report = live.loaded.as_ref().map(|l| l.report(&sampler, &prices));
                    live.seen = sampler.count();
                    if let Some(r) = report {
                        t.show_rightsize(r);
                    }
                }
            }
            Msg::Deprecations { id, result } => {
                if let Some(t) = self.find_table(id) {
                    let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
                    t.inflight = false;
                    t.loaded = true;
                    match result {
                        Ok(report) => {
                            *t.data = report.to_table();
                            t.error = None;
                            t.deprecations = Some(*report);
                            t.select_by_key(key);
                        }
                        Err(e) => {
                            t.error = Some(e);
                            t.deprecations = None;
                        }
                    }
                }
            }
            Msg::Doctor { id, mut report } => {
                report.weigh(self.doctor_weight);
                self.last_report = Some((*report).clone());
                if let Some(t) = self.find_table(id) {
                    let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
                    t.inflight = false;
                    t.loaded = true;
                    *t.data = report.to_table();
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
}
