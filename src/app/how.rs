//! ctrl-k: the API request and kubectl equivalent of the current view.

use super::*;

impl App {
    /// Command builder for the current context.
    pub(super) fn cmds(&self) -> explain::Cmds<'_> {
        explain::Cmds { context: &self.kube.context }
    }

    pub(super) fn set_how(&mut self, id: u64, how: Vec<Item>) {
        if let Some(t) = self.find_text(id) {
            t.how = how;
        }
    }

    /// ctrl-k: how the view on screen got its data, as kubectl commands.
    pub(super) fn explain(&mut self) {
        let Some((title, mut items)) = self.explain_items() else { return };
        items.extend(self.notify_explain());
        let id = self.open_text(format!("How: {title}"), TextKind::Describe);
        self.on_msg(Msg::Text { id, result: Ok(explain::render(&title, &items)) });
    }

    /// The view on top, as (title, the kubectl command that reads it).
    pub(super) fn read_signature(&self) -> Option<(usize, String, String)> {
        let (title, items) = self.explain_items()?;
        let cmd = items.into_iter().find_map(|i| if let Item::Cmd(c) = i { Some(c) } else { None })?;
        Some((self.views.len(), title, cmd))
    }

    /// Record a read when a key or command put a new view on top.
    pub(super) fn note_read(&mut self, before: Option<(usize, String, String)>) {
        let Some((len, title, cmd)) = self.read_signature() else { return };
        if before.is_some_and(|(l, _, c)| len < l || c == cmd) {
            return;
        }
        let words: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
        let verb = history::classify_command(&words).map(|c| c.1).unwrap_or_else(|| "get".into());
        history::add(&self.kube.context, history::Kind::Read, &verb, &title, &cmd, "ok");
    }

    pub(super) fn explain_items(&self) -> Option<(String, Vec<Item>)> {
        let c = self.cmds();
        let ns_of = |ns: &Option<String>| ns.as_deref().map(str::to_string);
        let (title, items): (String, Vec<Item>) = match self.views.last() {
            Some(View::Table(t)) => {
                let columns: Vec<String> = t.data.columns.iter().map(|c| c.name.clone()).collect();
                let row = t.selected();
                let mut items = match &t.source {
                    Source::List(q) => {
                        let mut items = explain::list(&c, q, &columns);
                        if t.live != crate::app::Live::Poll {
                            items.extend(explain::watch(&c, q));
                        }
                        if let Some(chosen) = &t.columns {
                            items.push(note(format!(
                                "Shown: {} (O, config columns:); kubectl's nearest is -o custom-columns=NAME:.metadata.name,...",
                                chosen.join(", ")
                            )));
                        }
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
                    Source::Contexts => explain::contexts(t.selected().map(|r| r.name.as_str())),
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
                    Source::Deprecations { namespace, .. } => crate::deprecations::explain(&c, namespace.as_deref()),
                    Source::Rightsize { namespace, window } => {
                        let report = t.rightsize.as_ref().and_then(|l| l.report.as_ref());
                        let line = report.zip(row).and_then(|(r, row)| r.line(row));
                        let api = crate::metrics::api_path(&self.kube);
                        crate::rightsize::explain(&c, api, namespace.as_deref(), *window, report.map(|r| &r.basis), line)
                    }
                    Source::Helm { namespace } => {
                        let mut items = explain::helm_list(&c, namespace.as_deref());
                        if let Some(r) = row {
                            let ns = r.namespace.as_deref().unwrap_or_default();
                            items.push(note("e (or U, with a version picked) upgrades the release with the values you edit:"));
                            items.push(c.helm(&format!(
                                "upgrade {} REPO/CHART --version VERSION -n {} -f values.yaml",
                                explain::q(&r.name),
                                explain::q(ns)
                            )));
                        }
                        items
                    }
                    Source::Workloads { namespace } => {
                        let mut items = explain::workloads(&c, namespace.as_deref());
                        if t.live != crate::app::Live::Poll {
                            items.extend(explain::watch_intro());
                            for (_, plural) in crate::workloads::KINDS {
                                if let Some(resource) = self.find_resource(plural) {
                                    let q = ListQuery { resource, namespace: namespace.clone(), label_selector: None, field_selector: None };
                                    items.extend(explain::watch_requests(&c, &q));
                                }
                            }
                        }
                        items
                    }
                    Source::Gitops { namespace } => {
                        let mut items = gitops::explain_list(&c, namespace.as_deref());
                        let kind = row.and_then(|r| r.cells.iter().find_map(|c| gitops::Kind::parse(c)));
                        if let Some((r, kind)) = row.zip(kind) {
                            let ns = r.namespace.as_deref().unwrap_or_default();
                            let verbs = [
                                ("s", gitops::Verb::Sync),
                                ("r", gitops::Verb::Refresh),
                                ("z", gitops::Verb::Suspend),
                                ("z again", gitops::Verb::Resume),
                            ];
                            for (key, verb) in verbs {
                                if verb == gitops::Verb::Refresh && kind != gitops::Kind::Application {
                                    continue;
                                }
                                items.push(note(format!("{key} on {}:", r.name)));
                                items.extend(gitops::explain_action(&c, kind, ns, &r.name, verb));
                            }
                        }
                        items
                    }
                    Source::Timeline(q) => timeline::explain(&c, q),
                    Source::GitopsManaged { kind, ns, name } => gitops::explain_one(&c, *kind, ns, name),
                    Source::Xray { namespace, .. } => explain::xray(&c, namespace.as_deref()),
                    Source::HelmHistory { ns, name } => explain::helm_history(&c, ns, name),
                    Source::Charts { term } => {
                        explain::charts(&c, term, row.map(|r| (r.name.as_str(), r.cells.get(1).map(String::as_str).unwrap_or(""))))
                    }
                    Source::Repos => explain::repos(&c),
                    Source::HelmVersions { ns, name, chart, .. } => {
                        explain::helm_versions(&c, ns, name, chart, row.and_then(|r| r.cells.get(1)).map(String::as_str))
                    }
                    Source::Events(q) => explain::events(&c, q),
                    Source::Rbac(q) => explain::rbac(&c, q),
                    Source::Dir(path) => {
                        let mut items = vec![note("A local directory; each file's objects are read from the YAML:"), Item::Cmd(format!("ls {}", explain::q(&path.display().to_string())))];
                        let kind = row.and_then(|r| r.cells.get(1)).map(String::as_str);
                        let kustomization = match (row, kind) {
                            (Some(r), Some("kustomize")) => Some(r.name.clone()),
                            _ if crate::manifests::is_kustomization(path) => Some(path.display().to_string()),
                            _ => None,
                        };
                        if let (Some(r), Some(k)) = (row, kind)
                            && k != "dir"
                            && k != "kustomize"
                        {
                            items.push(c.kubectl(&format!("diff -f {}", explain::q(&r.name))));
                            items.push(c.kubectl(&format!("apply -f {}", explain::q(&r.name))));
                        }
                        if let Some(dir) = kustomization {
                            items.push(note(format!("{dir} is a kustomization; podlight builds, diffs and applies it with kubectl's built-in kustomize:")));
                            for verb in [crate::manifests::Kustomize::Build, crate::manifests::Kustomize::Diff, crate::manifests::Kustomize::Apply] {
                                items.push(c.kubectl(&verb.args(&explain::q(&dir)).join(" ")));
                            }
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
            Some(View::Text(t)) if !t.how.is_empty() => {
                let mut how = t.how.clone();
                if t.kind == TextKind::Logs {
                    how.extend(explain::log_json(t.jq.as_deref(), t.pretty));
                }
                (t.title.clone(), how)
            }
            Some(View::Text(t)) => (
                t.title.clone(),
                vec![note(
                    "Put together by podlight from several API calls or local work; no single kubectl command prints it.",
                )],
            ),
            Some(View::Metrics(m)) => {
                let api = crate::metrics::api_path(&self.kube);
                let (cmd, path) = match &m.key {
                    MetricKey::Cluster => ("top nodes".to_string(), format!("{api}/nodes")),
                    MetricKey::Node(n) => (format!("top node {}", explain::q(n)), format!("{api}/nodes/{n}")),
                    MetricKey::Pod(ns, p) => (
                        format!("top pod {} -n {} --containers", explain::q(p), explain::q(ns)),
                        format!("{api}/namespaces/{ns}/pods/{p}"),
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
}
