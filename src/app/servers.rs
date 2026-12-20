//! Starting the web UI and MCP server, and the MCP tools view.

use super::*;

impl App {
    /// `:web` opens the web UI (starting its server on 127.0.0.1 if needed);
    /// `:web stop` stops it. The server gets its own connection to the current
    /// context, and keeps read-only mode.
    pub(super) fn web_command(&mut self, arg: Option<&str>) {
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
                w.open();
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
    pub(super) fn mcp_command(&mut self, arg: Option<&str>) {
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
            // Asked for read-only while it runs with writes: say so, as the
            // running server keeps them until it is started again.
            (Some("ro" | "readonly"), Some(m)) if !m.readonly() => {
                self.open_mcp_view();
                self.flash(
                    Level::Warn,
                    "The MCP server is already running with writes allowed: :mcp stop, then :mcp ro to start it read-only",
                );
            }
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
    pub(super) fn mcp_settings(&self) -> Result<crate::config::McpConfig, String> {
        Config::read(self.config_path.as_deref()).map(|c| c.mcp).map_err(|e| format!("{e:#}"))
    }

    /// Read-only whatever the config says: `--readonly`, or the server's `:mcp ro`.
    pub(super) fn mcp_forced_readonly(&self) -> bool {
        self.readonly || self.mcp.as_ref().is_some_and(|m| m.forced_readonly())
    }

    /// Every MCP tool, whether the config leaves it on, and what it does.
    pub(super) fn mcp_tools_table(&mut self) -> TableData {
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
    pub(super) fn mcp_save(&mut self, c: crate::config::McpConfig, what: String) {
        // Refused in read-only mode, as the web UI's Config page refuses it: a
        // `podlight mcp` server started elsewhere applies the file at once, so
        // turning write tools or MCP read-only off here would allow writes.
        if self.denied() {
            return;
        }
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
    pub(super) fn mcp_set_tools(
        &mut self,
        change: impl FnOnce(&mut std::collections::BTreeSet<&'static str>),
        what: String,
    ) {
        let c = match self.mcp_settings() {
            Ok(c) => c,
            Err(e) => return self.flash(Level::Error, format!("Not saved: the config file has an error: {e}")),
        };
        let mut on = crate::mcp::tools::enabled(&c.tools, &c.disable);
        change(&mut on);
        self.mcp_save(c.with_enabled(&on), what);
    }

    pub(super) fn mcp_toggle_tool(&mut self, name: &str) {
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

    pub(super) fn mcp_toggle_writes(&mut self) {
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

    pub(super) fn mcp_all_on(&mut self) {
        let all = crate::mcp::tools::enabled(&[], &[]);
        self.mcp_set_tools(|on| *on = all, "Every tool on".into());
    }

    pub(super) fn mcp_toggle_readonly(&mut self) {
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

    pub(super) fn open_mcp_view(&mut self) {
        if !matches!(self.views.last(), Some(View::Table(t)) if matches!(t.source, Source::Mcp)) {
            self.views.truncate(1);
            self.push_table(Source::Mcp);
        }
    }

    /// How to connect an agent to the running MCP server.
    pub(super) fn mcp_info(&mut self) {
        let Some(m) = &self.mcp else {
            return self.flash(Level::Warn, "The MCP server is not running (:mcp starts it)");
        };
        let text = [
            format!("podlight MCP server on {}", m.url),
            format!(
                "Context {}, {}",
                m.context().unwrap_or_else(|| "(switching)".into()),
                if m.readonly() { "read-only" } else { "read and write" }
            ),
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
}
