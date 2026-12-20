//! The `:` command line, its completion and history, and the ctrl-p palette.

use super::*;

impl App {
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
        // The directory `:dir` shows, when it is itself a kustomization.
        if let Some(View::Table(t)) = self.views.last()
            && let Source::Dir(dir) = &t.source
            && manifests::is_kustomization(dir)
        {
            let d =
                dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| dir.display().to_string());
            for (verb, label, keys) in [
                (manifests::Kustomize::Build, format!("Build this kustomization ({d}/)"), "kubectl kustomize"),
                (
                    manifests::Kustomize::Diff,
                    format!("Diff this kustomization ({d}/) against the cluster"),
                    "kubectl diff -k",
                ),
                (manifests::Kustomize::Apply, format!("Apply this kustomization ({d}/)"), "kubectl apply -k"),
            ] {
                items.push(PaletteItem { label, keys: keys.into(), run: PaletteRun::Kustomize(verb, dir.clone()) });
            }
        }
        let cmd = |label: &str, cmd: &str| PaletteItem {
            label: label.into(),
            keys: format!(":{cmd}"),
            run: PaletteRun::Command(cmd.into()),
        };
        // NetworkPolicies: of the pod selected, or of the namespace.
        match self.selected_pod() {
            Some((ns, pod)) => items.extend([
                cmd("Network policies of this pod", "policies"),
                PaletteItem {
                    label: "Can this pod reach…".into(),
                    keys: ":reach".into(),
                    run: PaletteRun::Prompt(format!("reach {ns}/{pod} ")),
                },
            ]),
            None => items.extend([
                cmd("Network policies of this namespace", "policies"),
                PaletteItem {
                    label: "Can pod A reach pod B… (worked out from the NetworkPolicies)".into(),
                    keys: ":reach".into(),
                    run: PaletteRun::Prompt("reach ".into()),
                },
            ]),
        }
        items.extend([
            cmd("How this view gets its data (kubectl equivalent)", "kubectl"),
            cmd("History: everything read, written and typed", "history"),
            cmd("History: writes only", "history write"),
            cmd("Overview: cluster health at a glance", "overview"),
            cmd("Doctor: scan this namespace for problems", "doctor"),
            cmd("Doctor: scan all namespaces", "doctor all"),
            cmd("Cost: monthly estimate for this namespace", "cost"),
            cmd("Right-size requests: suggest CPU/memory from measured usage", "rightsize"),
            cmd("Right-size requests in all namespaces", "rightsize all"),
            cmd("Cost: monthly estimate by namespace", "cost all"),
            cmd("Deprecated APIs: what the next Kubernetes removes that is still used here", "deprecations"),
            cmd("Deprecated APIs in all namespaces", "deprecations all"),
            cmd("Workloads: deployments, statefulsets, daemonsets, jobs, cronjobs", "workloads"),
            cmd("Workloads in all namespaces", "workloads all"),
            cmd(
                "Timeline: what changed and broke in the last hour, of the selected object or this namespace",
                "timeline",
            ),
            cmd("Timeline of the last day", "timeline -s 1d"),
            cmd("GitOps: Argo CD and Flux objects of this namespace, with sync and health", "gitops"),
            cmd("GitOps: Argo CD and Flux in all namespaces", "gitops all"),
            cmd("Xray: every workload of this namespace as a tree, by health", "xray"),
            cmd("Xray: every workload in all namespaces", "xray all"),
            cmd("Helm releases in this namespace", "helm"),
            cmd("Helm releases in all namespaces", "helm all"),
            cmd("Helm charts: search the added repositories, install one", "charts"),
            cmd("Helm repositories: add, update, remove", "repos"),
            cmd("Cluster CPU/MEM charts", "top"),
            cmd("Contexts: list and switch", "ctx"),
            cmd("Themes: preview and pick a color theme", "theme"),
            cmd(
                if self.mouse { "Mouse: turn it off" } else { "Mouse: turn it on (wheel, click, right click)" },
                "mouse",
            ),
            if self.notify.mode == crate::notify::Mode::Off {
                cmd("Notifications: on (new warnings and crash loops, as a desktop notification)", "notify desktop")
            } else {
                cmd("Notifications: off", "notify off")
            },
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

    pub(super) fn run_palette(&mut self, run: PaletteRun) {
        match run {
            PaletteRun::Key(code, mods) => self.on_normal_key(KeyEvent::new(code, mods)),
            PaletteRun::Command(c) => self.exec_command(&c),
            PaletteRun::Prompt(text) => {
                self.cmd_hist = None;
                self.cmd_cycle = None;
                self.refresh_ns_names();
                self.ctx_names = Default::default();
                self.mode = Mode::Command(text);
            }
            PaletteRun::Kustomize(verb, dir) => match verb {
                manifests::Kustomize::Build => self.kustomize_build(dir),
                manifests::Kustomize::Diff => {
                    let cmd = verb.command(self.kube.kubectl_base(), &dir);
                    self.diff_local(format!("Diff {} (kustomize)", dir.display()), cmd);
                }
                manifests::Kustomize::Apply => self.kustomize_apply(dir),
            },
        }
    }

    /// Palette entries for the namespaces on `1`–`9`.
    fn favorite_actions(&self, a: &mut Vec<(KeyCode, KeyModifiers, &'static str, String)>) {
        const KEYS: [&str; 9] = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
        for (c, ns) in self.favorite_keys() {
            let label = KEYS[(c as u8 - b'1') as usize];
            a.push((KeyCode::Char(c), KeyModifiers::NONE, label, format!("Namespace {ns}")));
        }
    }

    /// What can be done in the current view, as (key, modifiers, key label, description).
    /// Mirrors the key handlers, so the palette never offers something a key would refuse.
    pub(super) fn context_actions(&self) -> Vec<(KeyCode, KeyModifiers, &'static str, String)> {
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
                                "NetworkPolicy" if q.resource.group == "networking.k8s.io" => {
                                    "Show the pods selected by"
                                }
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
                            if let Some(rk) = revdiff::Kind::of(kind) {
                                let what = match rk {
                                    revdiff::Kind::ReplicaSet if t.marked.len() == 2 => {
                                        "Diff the two marked ReplicaSets' pod templates"
                                    }
                                    revdiff::Kind::ReplicaSet => "Diff with the Deployment's current revision",
                                    _ => "Diff with previous revision",
                                };
                                a.push(k('=', "=", what));
                            }
                            if why::Kind::of_resource(&q.resource.group, kind).is_some() {
                                a.push(k('!', "!", "Why is it not working"));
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
                                    a.push(k('n', "n", "Drain: what it would do, then cordon and evict pods"));
                                }
                                "CronJob" => {
                                    a.push(k('t', "t", "Run the CronJob now"));
                                    a.push(k('s', "s", "Suspend or resume the schedule"));
                                }
                                "Secret" if q.resource.group.is_empty() => {
                                    a.push(k('x', "x", "Show decoded values"));
                                    a.push(k('v', "v", "Edit data: keys and values (decoded)"));
                                }
                                "ConfigMap" if q.resource.group.is_empty() => {
                                    a.push(k('v', "v", "Edit data: keys and values"))
                                }
                                "Pod" if q.resource.can("delete") => {
                                    a.push(k('K', "K", "Kill: delete at once (grace period 0)"))
                                }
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
                        if self.details_visible {
                            let shift = KeyModifiers::SHIFT;
                            a.push((KeyCode::Down, shift, "shift-↓", "Scroll the details pane down".into()));
                            a.push((KeyCode::Up, shift, "shift-↑", "Scroll the details pane up".into()));
                        }
                        a.push(k('0', "0", "Show all namespaces"));
                        self.favorite_actions(&mut a);
                        a.push(k('w', "w", "Toggle wide columns"));
                        a.push(k('O', "O", "Choose columns: show, hide, order (saved to the config)"));
                        a.push(k('N', "N", "Sort by name"));
                        a.push(k('A', "A", "Sort by age"));
                        a.push(k('>', ">", "Sort by the next column"));
                        a.push(k('<', "<", "Sort by the previous column"));
                        a.push(k('S', "S", "Reverse the sort order"));
                        if matches!(kind, "Pod" | "Node") {
                            a.push(k('C', "C", "Sort by CPU"));
                            a.push(k('M', "M", "Sort by memory"));
                        }
                    }
                    Source::Xray { .. } => a.extend(self.xray_actions()),
                    Source::Gitops { .. } if !sel.is_empty() => {
                        a.push((KeyCode::Enter, none, "enter", format!("What {sel} manages")));
                        a.push(k('!', "!", "Why does it not sync"));
                        a.push(k('v', "v", "Helm release of a HelmRelease: its history"));
                        a.push(k('s', "s", "Sync (Argo CD) or reconcile (Flux) now"));
                        a.push(k('r', "r", "Compare with Git again (Argo CD)"));
                        a.push(k('z', "z", "Suspend or resume"));
                        a.push(k('d', "d", &format!("Describe {sel}")));
                        a.push(k('y', "y", &format!("YAML of {sel}")));
                    }
                    Source::Timeline(_) => {
                        a.push(k('c', "c", "Show only changes, or all"));
                        a.push(k('W', "W", "Show only warnings, or all"));
                        a.push((KeyCode::Enter, none, "enter", "Describe the row's object".into()));
                        a.push(k('=', "=", "Diff the revision this row made with the one before"));
                        a.push(k('y', "y", "YAML of the row's object"));
                        a.push(k('!', "!", "Why is the row's object not working"));
                    }
                    Source::GitopsManaged { .. } if !sel.is_empty() => {
                        a.push((KeyCode::Enter, none, "enter", format!("Open {sel}")));
                        a.push(k('d', "d", &format!("Describe {sel}")));
                        a.push(k('y', "y", &format!("YAML of {sel}")));
                        a.push(k('!', "!", "Why is it not running"));
                    }
                    Source::Workloads { .. } => {
                        let kind = t
                            .data
                            .columns
                            .iter()
                            .position(|c| c.name == "KIND")
                            .and_then(|i| t.selected()?.cells.get(i).cloned())
                            .unwrap_or_default();
                        if !kind.is_empty() {
                            let enter = if k8s::has_pod_selector(&kind) { "Show pods of" } else { "Show YAML of" };
                            a.push((KeyCode::Enter, none, "enter", format!("{enter} {kind} {sel}")));
                            if k8s::has_pod_selector(&kind) {
                                a.push(k('l', "l", &format!("Logs of every pod of {sel}")));
                            }
                            a.push(k('d', "d", &format!("Describe {kind} {sel}")));
                            a.push(k('y', "y", &format!("YAML of {kind} {sel}")));
                            a.push(k('e', "e", &format!("Edit {kind} {sel}")));
                            if restartable(&kind) {
                                a.push(k('r', "r", &format!("Rollout restart {sel}")));
                            }
                            if scalable(&kind) {
                                a.push(k('s', "s", &format!("Scale {sel}")));
                            }
                            if kind == "Deployment" {
                                a.push(k('u', "u", "Roll back to the previous revision"));
                            }
                            if matches!(kind.as_str(), "Deployment" | "StatefulSet" | "DaemonSet") {
                                a.push(k('=', "=", "Diff with previous revision"));
                            }
                            if why::Kind::of(&kind).is_some() {
                                a.push(k('!', "!", "Why is it not running"));
                            }
                            if kind == "CronJob" {
                                a.push(k('t', "t", "Run the CronJob now"));
                                a.push(k('s', "s", "Suspend or resume the schedule"));
                            }
                            if containers::editable(&kind) {
                                a.push(k('I', "I", "Set container image"));
                                a.push(k('R', "R", "CPU/memory requests and limits"));
                                a.push(k('V', "V", "Scan images for vulnerabilities"));
                            }
                            if relations::xrayable(&kind) {
                                a.push(k('X', "X", "Xray: tree of pods, containers, configs, services"));
                            }
                            a.push(k('E', "E", &format!("Events of {sel}")));
                            a.push((KeyCode::Char('d'), ctrl, "ctrl-d", format!("Delete {kind} {sel}")));
                        }
                        a.push(k('0', "0", "Show all namespaces"));
                        self.favorite_actions(&mut a);
                        a.push(k('>', ">", "Sort by the next column"));
                        a.push(k('<', "<", "Sort by the previous column"));
                        a.push(k('S', "S", "Reverse the sort order"));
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
                        a.push(k('!', "!", "Why is the pod not running"));
                    }
                    Source::Contexts => {
                        if t.selected().is_some() {
                            a.push((KeyCode::Enter, none, "enter", format!("Switch to {sel}")));
                            a.push(k('R', "R", &format!("Rename context {sel}")));
                            a.push((
                                KeyCode::Char('d'),
                                ctrl,
                                "ctrl-d",
                                format!("Delete context {sel} from the kubeconfig"),
                            ));
                            a.push(k('D', "D", &format!("Set {sel} as kubectl's default context")));
                        }
                        a.push(k('a', "a", "Add contexts from a kubeconfig file"));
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
                        a.push(k('e', "e", &format!("Edit the values of {sel} and upgrade (helm)")));
                        a.push(k('U', "U", &format!("Upgrade {sel} to another chart version (helm)")));
                        a.push(k('i', "i", "Install a chart (helm)"));
                        a.push((KeyCode::Char('d'), ctrl, "ctrl-d", format!("Uninstall {sel} (helm)")));
                    }
                    Source::Charts { .. } if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", format!("Install {sel} (helm)")));
                        a.push(k('v', "v", "Default values of the chart"));
                    }
                    Source::Repos => {
                        a.push(k('a', "a", "Add a repository"));
                        a.push(k('u', "u", "Update the indexes of all repositories"));
                        if t.selected().is_some() {
                            a.push((KeyCode::Char('d'), ctrl, "ctrl-d", format!("Remove repository {sel}")));
                        }
                    }
                    Source::HelmVersions { name, .. } if t.selected().is_some() => {
                        a.push((KeyCode::Enter, none, "enter", format!("Upgrade {name} to version {sel} (helm)")));
                    }
                    Source::Dir(_)
                        if t.selected().is_some_and(|r| r.cells.get(1).is_some_and(|c| c == "kustomize")) =>
                    {
                        let name = std::path::Path::new(&sel).file_name().map(|n| n.to_string_lossy().to_string());
                        let name = name.unwrap_or_else(|| sel.clone());
                        a.push((KeyCode::Enter, none, "enter", "Open the directory".into()));
                        a.push(k('y', "y", &format!("Build kustomization {name}/ (kubectl kustomize)")));
                        a.push(k(
                            'd',
                            "d",
                            &format!("Diff kustomization {name}/ against the cluster (kubectl diff -k)"),
                        ));
                        a.push(k('a', "a", &format!("Apply kustomization {name}/ (kubectl apply -k)")));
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
                        let what = if t.marked.len() == 2 {
                            "Diff the two marked revisions (values or manifest)".to_string()
                        } else {
                            format!("Diff revision {sel} with previous revision (values or manifest)")
                        };
                        a.push(k('=', "=", &what));
                        a.push(k(' ', "space", "Mark or unmark the revision"));
                    }
                    Source::Doctor { .. } => {
                        if t.selected().is_some() {
                            a.push((KeyCode::Enter, none, "enter", format!("Describe {sel}")));
                            a.push(k('y', "y", &format!("YAML of {sel}")));
                            let kind =
                                t.selected().and_then(|r| r.cells.get(1)).map(String::as_str).unwrap_or_default();
                            if why::Kind::of(kind).is_some() {
                                a.push(k('!', "!", &format!("Why is {sel} not running")));
                            }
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
                let slash =
                    if t.kind == TextKind::Logs { "Filter lines (regex, !text for the others)" } else { "Search" };
                a.push((KeyCode::Char('/'), none, "/", slash.into()));
                a.push(k('w', "w", "Wrap lines"));
                if t.kind == TextKind::Logs {
                    a.push(k('f', "f", "Follow new lines"));
                    a.push(k('t', "t", "Show or hide timestamps"));
                    a.push(k('J', "J", "Pretty JSON lines on/off"));
                    a.push(k('|', "|", "jq filter over JSON lines…"));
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
                if let Some(revdiff::Rollback::Deployment { revision, .. } | revdiff::Rollback::Helm { revision, .. }) =
                    &t.rollback
                {
                    a.push(k('u', "u", &format!("Roll back to revision {revision} (the left-hand side)")));
                }
                if t.kind == TextKind::Why {
                    a.push((KeyCode::Char('r'), ctrl, "ctrl-r", "Check again".into()));
                }
                if t.kind == TextKind::Drain {
                    a.push((KeyCode::Enter, KeyModifiers::NONE, "enter", "Drain the node (asks first)".into()));
                    a.push((KeyCode::Char('r'), ctrl, "ctrl-r", "Check again".into()));
                }
                if t.kind == TextKind::NetPol {
                    a.push((
                        KeyCode::Char('r'),
                        ctrl,
                        "ctrl-r",
                        "Work it out again (policies and pods read anew)".into(),
                    ));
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

    /// The rest of the highlighted candidate, shown dim after the cursor,
    /// when it starts with what is typed.
    pub fn command_suggestion(&self, input: &str) -> Option<String> {
        // While `tab` walks the list, the input is the candidate already.
        if self.cmd_cycle.as_ref().is_some_and(|c| c.filled == input) {
            return None;
        }
        let (start, list) = self.completions(input);
        let c = list.first()?;
        let word = &input[start..];
        // Nothing typed for the word yet: the list shows the choices, no guess in the prompt.
        let typed = !word.is_empty();
        (typed && c.text.len() > word.len() && c.text.starts_with(word))
            .then(|| format!("{}{}", &input[..start], c.text))
    }

    pub(super) fn on_command_key(&mut self, key: KeyEvent, mut input: String) {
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
            KeyCode::Tab => self.cycle_completion(&mut input, false),
            KeyCode::BackTab => self.cycle_completion(&mut input, true),
            // The highlighted candidate, even one found inside a word (`eks`), without a space.
            KeyCode::Right => {
                let (start, list) = self.shown_completions(&input);
                if let Some(c) = list.get(self.completion_index(&input)) {
                    input = format!("{}{}", &input[..start], c.text);
                }
                self.cmd_cycle = None;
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

    /// The first view (`start:` in the config, or `-c`): a `:` command run on
    /// top of the overview. Commands that do not open a view are refused. The
    /// others wait for discovery, so a name means what it means at the prompt
    /// (a CRD's short name, not a built-in it is a prefix of), and are dropped
    /// when the user acts or switches context first.
    pub fn start(&mut self, input: &str) {
        let input = input.split_whitespace().collect::<Vec<_>>().join(" ");
        let expanded = self.config.expand_alias(&input).unwrap_or_else(|| input.clone());
        let mut words = expanded.split_whitespace();
        let cmd = words.next().unwrap_or_default();
        if matches!(cmd, "" | "overview" | "home" | "o") && words.next().is_none() {
            return;
        }
        self.pending_start = Some(input);
    }

    /// Run the start command, once discovery has finished (or failed), if the
    /// overview is still all there is. It is refused here, not before, as a
    /// resource found by discovery wins over `:mouse` and `:xray`.
    pub(super) fn run_start(&mut self) {
        let Some(input) = self.pending_start.take() else { return };
        if self.views.len() != 1 || !matches!(self.mode, Mode::Normal) {
            return;
        }
        let expanded = self.config.expand_alias(&input).unwrap_or_else(|| input.clone());
        let cmd = expanded.split_whitespace().next().unwrap_or_default();
        let shadowed = matches!(cmd, "mouse" | "xray") && self.resources.iter().any(|r| r.matches(cmd));
        // What was shown before (the web UI's URL, the config file ignored)
        // stays unless the start command has something as important to say.
        let before = self.flash.take();
        if start_refused(&expanded) && !shadowed {
            self.flash(Level::Warn, format!("start: \"{input}\" does not open a view, showing the overview"));
        } else {
            let sig = self.read_signature();
            self.exec_command(&input);
            self.note_read(sig);
        }
        let rank = |l: &Level| match l {
            Level::Info => 0,
            Level::Warn => 1,
            Level::Error => 2,
        };
        if let Some(f) = before
            && self.flash.as_ref().is_none_or(|n| rank(&n.level) <= rank(&f.level))
        {
            self.flash = Some(f);
        }
        self.sync_metrics_scope();
    }

    /// Run a `:` command and remember it, so `[` `]` `-` can go back to it.
    pub(super) fn exec_command(&mut self, input: &str) {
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

    /// Called when an interactive command has exited.
    pub fn external_done(&mut self, ok: bool) {
        self.resume_notify();
        if self.helm_edit.is_some() {
            return self.helm_edited(ok);
        }
        if self.data_edit.is_some() {
            return self.data_edited(ok);
        }
        if let Some((message, action)) = self.after_external.take()
            && ok
        {
            self.confirm(message, action);
        }
    }

    /// The editor for local files: $VISUAL, $EDITOR, else vi.
    pub(super) fn editor() -> String {
        // Set but empty counts as unset, as for kubectl: an empty editor would
        // leave the file's own path as the command to run.
        ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(|k| std::env::var(k).ok())
            .find(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "vi".into())
    }

    /// Edit `path` in the editor; when it exits cleanly, offer to apply it.
    pub(super) fn edit_then_apply(&mut self, path: std::path::PathBuf) {
        // The editor may be "code -w": split its words.
        let mut cmd: Vec<String> = Self::editor().split_whitespace().map(String::from).collect();
        cmd.push(path.display().to_string());
        self.after_external = Some((format!("Apply {}?", path.display()), Action::Apply { path }));
        self.external = Some(cmd);
    }

    pub(super) fn record(&mut self, cmd: String) {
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
    pub(super) fn history_step(&mut self, back: bool) {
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
    pub(super) fn history_toggle(&mut self) {
        match self.hist_pos.checked_sub(1).and_then(|p| self.history.get(p)).cloned() {
            Some(cmd) => self.exec_command(&cmd),
            None => self.flash(Level::Info, "No previous command"),
        }
    }

    /// One namespace to create things in: the current one, the first of a
    /// set, or the context's default with all namespaces.
    pub(super) fn one_namespace(&self) -> String {
        let set = k8s::namespaces(self.namespace.as_deref());
        set.first().map(|s| s.to_string()).unwrap_or_else(|| self.kube.default_ns.clone())
    }

    /// The namespace a command argument names: all (`None`), a namespace or a
    /// set (`a,b`, made plain), or without one the current namespace. A set is
    /// refused (flashed) where only one namespace works (`several` false).
    pub(super) fn ns_arg(&mut self, arg: Option<&str>, several: bool) -> Option<Option<String>> {
        let ns = match arg {
            Some("all" | "-A" | "*") => return Some(None),
            Some(a) => match k8s::namespace_set(a) {
                Ok(s) => Some(s),
                Err(e) => {
                    self.flash(Level::Error, e);
                    return None;
                }
            },
            None => self.namespace.clone(),
        };
        if !several && ns.as_deref().is_some_and(|n| n.contains(',')) {
            self.flash(Level::Warn, "One namespace or all here, not several (add a namespace or all)");
            return None;
        }
        Some(ns)
    }

    /// Run a command; true when it opened a view worth remembering.
    pub(super) fn run_command(&mut self, input: &str) -> bool {
        // An alias expands once, so an alias naming itself cannot loop.
        let expanded = self.config.expand_alias(input);
        let input = expanded.as_deref().unwrap_or(input);
        // `a, b ,c` is one namespace set: no spaces around commas.
        let input = join_commas(input);
        let mut parts = input.split_whitespace();
        let Some(cmd) = parts.next() else { return false };
        let arg = parts.next();
        if matches!(cmd, "who-can" | "whocan" | "can") {
            let (Some(verb), Some(resource)) = (arg, parts.next()) else {
                self.flash(Level::Error, "Usage: :who-can VERB RESOURCE [namespace|all], e.g. :who-can delete pods");
                return false;
            };
            let Some(ns) = self.ns_arg(parts.next(), false) else { return false };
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
            "notify" => {
                self.notify_command(arg);
                return false;
            }
            "ctx" | "context" | "contexts" => match arg {
                Some("add") if input.split_whitespace().nth(2).is_some() => {
                    let path = input.split_whitespace().skip(2).collect::<Vec<_>>().join(" ");
                    self.views.truncate(1);
                    self.push_table(Source::Contexts);
                    self.context_add_ask(&path);
                }
                Some(name) => self.switch_context(name.to_string()),
                None => {
                    self.views.truncate(1);
                    self.push_table(Source::Contexts);
                }
            },
            "overview" | "home" | "o" => {
                let namespace = match arg {
                    None => None,
                    a => {
                        let Some(ns) = self.ns_arg(a, false) else { return false };
                        ns
                    }
                };
                self.open_overview(namespace);
            }
            "events" | "event" | "ev" | "warnings" | "warn" => {
                let Some(namespace) = self.ns_arg(arg, false) else { return false };
                let warnings_only = cmd.starts_with("warn");
                self.views.truncate(1);
                self.push_table(Source::Events(EventQuery { namespace, warnings_only, object: None }));
            }
            // A cluster resource of that name (Kueue's Workload) keeps `:workloads`; `:wl` is always this view.
            "workloads" | "workload" | "wl" if cmd == "wl" || self.find_resource(cmd).is_none() => {
                let Some(namespace) = self.ns_arg(arg, true) else { return false };
                self.views.truncate(1);
                self.push_table(Source::Workloads { namespace });
            }
            "timeline" => {
                // `[ns|all] [-s WINDOW]`, in either order; without a namespace,
                // the object selected in a list, else the namespace.
                let mut words = arg.into_iter().chain(parts.by_ref());
                let (mut ns, mut window) = (None, timeline::DEFAULT_WINDOW);
                while let Some(w) = words.next() {
                    if w == "-s" {
                        match words.next().map(crate::rightsize::parse_window) {
                            Some(Ok(d)) => window = d,
                            Some(Err(e)) => {
                                self.flash(Level::Error, format!("Window: {e}"));
                                return false;
                            }
                            None => {
                                self.flash(Level::Error, "Usage: :timeline [ns|all] [-s WINDOW], e.g. -s 6h");
                                return false;
                            }
                        }
                    } else {
                        ns = Some(w);
                    }
                }
                let object = if ns.is_none() { self.selected_object() } else { None };
                let q = match object {
                    Some(o) => timeline::Query { namespace: None, object: Some(o), window },
                    None => {
                        let Some(namespace) = self.ns_arg(ns, false) else { return false };
                        self.views.truncate(1);
                        timeline::Query { namespace, object: None, window }
                    }
                };
                self.push_table(Source::Timeline(q));
                self.flash(Level::Info, "Reading what the cluster still remembers...");
            }
            "gitops" => {
                let Some(namespace) = self.ns_arg(arg, true) else { return false };
                self.views.truncate(1);
                self.push_table(Source::Gitops { namespace });
            }
            // A cluster resource of that name keeps the command, as for :workloads.
            "charts" | "chart" if self.find_resource(cmd).is_none() => {
                self.views.truncate(1);
                self.push_table(Source::Charts { term: arg.unwrap_or_default().to_string() });
            }
            "repos" | "repo" if self.find_resource(cmd).is_none() => {
                self.views.truncate(1);
                self.push_table(Source::Repos);
            }
            "helm" | "releases" | "hr" => {
                let Some(namespace) = self.ns_arg(arg, false) else { return false };
                self.views.truncate(1);
                self.push_table(Source::Helm { namespace });
            }
            "doctor" | "dr" => {
                let Some(namespace) = self.ns_arg(arg, false) else { return false };
                self.views.truncate(1);
                self.push_table(Source::Doctor { namespace });
                self.flash(Level::Info, "Scanning...");
            }
            "deprecations" | "deprecated" => {
                // An optional version first (1.34), then the namespace.
                let (target, ns) = match arg {
                    Some(a) if crate::deprecations::Minor::parse(a).is_some() => (Some(a.to_string()), parts.next()),
                    _ => (None, arg),
                };
                let Some(namespace) = self.ns_arg(ns, false) else { return false };
                self.views.truncate(1);
                self.push_table(Source::Deprecations { target, namespace });
                self.flash(Level::Info, "Checking Helm releases, last-applied configuration and API requests...");
            }
            "rightsize" | "rs-suggest" => {
                // `[ns|all] [-w WINDOW]`, in either order.
                let mut words = arg.into_iter().chain(parts.by_ref());
                let (mut ns, mut window) = (None, crate::rightsize::DEFAULT_WINDOW);
                while let Some(w) = words.next() {
                    if w == "-w" {
                        let Some(v) = words.next() else {
                            self.flash(Level::Error, "Usage: :rightsize [ns|all] [-w WINDOW], e.g. -w 1d");
                            return false;
                        };
                        match crate::rightsize::parse_window(v) {
                            Ok(d) => window = d,
                            Err(e) => {
                                self.flash(Level::Error, format!("Window: {e}"));
                                return false;
                            }
                        }
                    } else {
                        ns = Some(w);
                    }
                }
                let Some(namespace) = self.ns_arg(ns, false) else { return false };
                self.views.truncate(1);
                self.push_table(Source::Rightsize { namespace, window });
                self.flash(Level::Info, "Reading workloads and usage...");
            }
            "cost" | "costs" => {
                let Some(namespace) = self.ns_arg(arg, false) else { return false };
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
                let ns = self.one_namespace();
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
            "diff" if self.find_resource(cmd).is_none() => {
                let args: Vec<&str> = input.split_whitespace().skip(1).collect();
                let (kind, name, ns, from, to, part) = match parse_diff(&args) {
                    Ok(d) => d,
                    Err(e) => {
                        self.flash(Level::Error, e);
                        return false;
                    }
                };
                let ns = ns.unwrap_or_else(|| self.one_namespace());
                match (kind, part) {
                    (revdiff::Kind::Helm, None) => {
                        let span = match (from, to) {
                            (Some(a), Some(b)) => format!(" {a}→{b}"),
                            (Some(a), None) => format!(" {a}→current"),
                            _ => String::new(),
                        };
                        self.on_msg(Msg::Prompt {
                            prompt: format!("Diff {name}{span}: values or manifest (v/m, enter: values)"),
                            initial: String::new(),
                            action: Action::HelmDiff { ns, name, from, to },
                        });
                    }
                    (kind, part) => self.open_diff(revdiff::Request {
                        kind,
                        ns,
                        name,
                        from,
                        to,
                        part: part.unwrap_or(revdiff::Part::Template),
                        other: None,
                    }),
                }
            }
            "pulses" | "pulse" | "pu" => {
                let namespace = match arg {
                    None => None,
                    a => {
                        let Some(ns) = self.ns_arg(a, false) else { return false };
                        ns
                    }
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
            // Before resources of the same name (a policy engine's `policies`):
            // those stay reachable by their short or full name.
            "policies" => return self.netpol_command(&input),
            "reach" if self.find_resource(cmd).is_none() => {
                const USAGE: &str =
                    "Usage: :reach A B PORT[/PROTO], pods as ns/name or name, e.g. :reach web-1 shop/api-0 8080";
                let args: Vec<&str> = input.split_whitespace().skip(1).collect();
                let [a, b, port] = args[..] else {
                    self.flash(Level::Error, USAGE);
                    return false;
                };
                if let Err(e) = crate::netpol::parse_port(port) {
                    self.flash(Level::Error, e);
                    return false;
                }
                let ns = self.one_namespace();
                let (from, to) = (crate::netpol::parse_target(a, &ns), crate::netpol::parse_target(b, &ns));
                if from.1.is_empty() || to.1.is_empty() {
                    self.flash(Level::Error, USAGE);
                    return false;
                }
                self.open_netpol(NetTarget::Reach { from, to, port: port.to_string() });
            }
            "xray" if !self.resources.iter().any(|r| r.matches(cmd)) => {
                let args: Vec<&str> = input.split_whitespace().skip(1).collect();
                return self.open_xray(&args);
            }
            "mouse" if !self.resources.iter().any(|r| r.matches(cmd)) => {
                self.set_mouse(arg);
                return false;
            }
            _ => match self.find_resource(cmd) {
                Some(res) => {
                    if arg.is_some() {
                        let Some(ns) = self.ns_arg(arg, true) else { return false };
                        self.namespace = ns;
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
}

impl App {
    /// The object selected in a resource list, for `:timeline`.
    fn selected_object(&self) -> Option<timeline::Object> {
        let Some(View::Table(t)) = self.views.last() else { return None };
        let row = t.selected()?;
        let kind = match &t.source {
            Source::List(q) => timeline::kind_in(&q.resource.group, &q.resource.kind),
            Source::Workloads { .. } | Source::Gitops { .. } => {
                let i = t.data.columns.iter().position(|c| c.name == "KIND")?;
                row.cells.get(i)?.clone()
            }
            _ => return None,
        };
        // The list of namespaces asks for the one selected.
        (kind != "Namespace").then(|| (kind, row.namespace.clone().unwrap_or_default(), row.name.clone()))
    }
}

impl App {
    /// The pod the view on top points at: a selected pod row, or the pod
    /// whose containers are listed.
    pub(super) fn selected_pod(&self) -> Option<(String, String)> {
        let Some(View::Table(t)) = self.views.last() else { return None };
        match &t.source {
            Source::List(q) if q.resource.kind == "Pod" && q.resource.group.is_empty() => {
                let row = t.selected()?;
                let ns = row.namespace.clone().or_else(|| q.namespace.clone().filter(|n| !n.contains(',')));
                Some((ns.unwrap_or_else(|| self.one_namespace()), row.name.clone()))
            }
            Source::Containers { ns, pod } => Some((ns.clone(), pod.clone())),
            _ => None,
        }
    }

    /// `:policies [POD] [-n NS] [all]`: the NetworkPolicies of a pod (named, or
    /// the one selected), else the list of policies.
    fn netpol_command(&mut self, input: &str) -> bool {
        const USAGE: &str = "Usage: :policies [POD] [-n NS], or :policies all for every namespace's NetworkPolicies";
        let (mut ns, mut pod, mut all) = (None, None, false);
        let mut args = input.split_whitespace().skip(1);
        while let Some(a) = args.next() {
            match a {
                "-n" => match args.next() {
                    Some(n) => ns = Some(n.to_string()),
                    None => {
                        self.flash(Level::Error, USAGE);
                        return false;
                    }
                },
                "all" | "-A" => all = true,
                p if pod.is_none() => pod = Some(p.to_string()),
                _ => {
                    self.flash(Level::Error, USAGE);
                    return false;
                }
            }
        }
        let target = match pod {
            Some(p) => {
                let default_ns = ns.clone().unwrap_or_else(|| self.one_namespace());
                Some(crate::netpol::parse_target(&p, &default_ns))
            }
            None if ns.is_none() && !all => self.selected_pod(),
            None => None,
        };
        if let Some((ns, name)) = target.filter(|t| !t.1.is_empty()) {
            self.open_netpol(NetTarget::Pod(ns, name));
            return true;
        }
        let Some(res) = self.find_resource("networkpolicies") else {
            self.flash(Level::Error, "This cluster serves no NetworkPolicies");
            return false;
        };
        if all || ns.is_some() {
            let Some(namespace) = self.ns_arg(if all { Some("all") } else { ns.as_deref() }, true) else {
                return false;
            };
            self.namespace = namespace;
        }
        self.set_root_list(res);
        true
    }
}

/// `:diff KIND/NAME [FROM [TO]] [values|manifest] [-n NS]`: kind, name,
/// namespace, the two revisions and, for Helm, the part.
#[allow(clippy::type_complexity)]
fn parse_diff(
    args: &[&str],
) -> Result<(revdiff::Kind, String, Option<String>, Option<i64>, Option<i64>, Option<revdiff::Part>), String> {
    const USAGE: &str = "Usage: :diff KIND/NAME [FROM [TO]], e.g. :diff deploy/web 3 5 or :diff helm/web 2 manifest";
    let (mut target, mut ns, mut revs, mut part) = (None, None, Vec::new(), None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if *a == "-n" {
            ns = Some(it.next().ok_or(USAGE)?.to_string());
        } else if let Ok(n) = a.parse::<i64>() {
            revs.push(n);
        } else if let Some(p) = revdiff::Part::parse(a).filter(|p| *p != revdiff::Part::Template) {
            part = Some(p);
        } else if target.is_none() {
            target = Some(*a);
        } else {
            return Err(USAGE.into());
        }
    }
    let (kind, name) = target.and_then(|t| t.split_once('/')).ok_or(USAGE)?;
    let kind = revdiff::Kind::parse(kind)
        .ok_or_else(|| format!("{kind}: :diff compares deploy, sts, ds, rs or helm revisions"))?;
    if name.is_empty() || revs.len() > 2 || revs.iter().any(|r| *r < 1) {
        return Err(USAGE.into());
    }
    if part.is_some() && kind != revdiff::Kind::Helm {
        return Err("values and manifest are for Helm releases (helm/NAME)".into());
    }
    Ok((kind, name.to_string(), ns, revs.first().copied(), revs.get(1).copied(), part))
}

/// `a, b ,c` → `a,b,c`: spaces around commas go, so a namespace set is one word.
fn join_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (i, part) in input.split(',').enumerate() {
        if i > 0 {
            out.truncate(out.trim_end().len());
            out.push(',');
            out.push_str(part.trim_start());
        } else {
            out.push_str(part);
        }
    }
    out
}

/// Whether a start command (`start:`, `-c`) does something other than open a
/// view: quit, switch the context or theme, start servers, run kubectl.
fn start_refused(input: &str) -> bool {
    let mut words = input.split_whitespace();
    let cmd = words.next().unwrap_or_default();
    let arg = words.next().is_some();
    match cmd {
        "q" | "q!" | "quit" | "exit" | "help" | "h" | "?" | "mouse" | "web" | "webui" | "mcp" | "kubectl" | "how"
        | "new" | "notify" => true,
        "ctx" | "context" | "contexts" | "theme" | "themes" | "pf" | "portforward" | "portforwards" => arg,
        _ => false,
    }
}

/// The `:` commands that are not resources, for completion.
pub(super) const BUILTIN_COMMANDS: &[&str] = &[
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
    "workloads",
    "charts",
    "repos",
    "mouse",
    "xray",
    "gitops",
    "timeline",
    "diff",
    "notify",
    "reach",
];

/// Commands offered after the resources, so a shared prefix still completes
/// the resource first (`:dep` → deployments).
pub(super) const LATE_COMMANDS: &[&str] = &["deprecations", "rightsize", "policies"];

#[cfg(test)]
mod tests {
    #[test]
    fn commas_join_a_namespace_set() {
        assert_eq!(super::join_commas("pods default, kube-system , default"), "pods default,kube-system,default");
        assert_eq!(super::join_commas("pods a,b"), "pods a,b");
        assert_eq!(super::join_commas("pods"), "pods");
    }

    #[test]
    fn diff_arguments() {
        use crate::revdiff::{Kind, Part};
        assert_eq!(
            super::parse_diff(&["deploy/web", "3", "5"]),
            Ok((Kind::Deployment, "web".into(), None, Some(3), Some(5), None))
        );
        assert_eq!(
            super::parse_diff(&["sts/db", "-n", "data"]),
            Ok((Kind::StatefulSet, "db".into(), Some("data".into()), None, None, None))
        );
        assert_eq!(
            super::parse_diff(&["helm/web", "2", "manifest"]),
            Ok((Kind::Helm, "web".into(), None, Some(2), None, Some(Part::Manifest)))
        );
        for bad in [&["web"][..], &["pods/web"], &["deploy/web", "1", "2", "3"], &["deploy/web", "values"], &[]] {
            assert!(super::parse_diff(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn start_commands() {
        for ok in ["pods", "xray", "workloads all", "helm", "pulses", "doctor", "ctx", "overview", "themes", "pf"] {
            assert!(!super::start_refused(ok), "{ok}");
        }
        for no in [
            "webui",
            "how",
            "h",
            "?",
            "portforward 8080",
            "quit",
            "q",
            "ctx kind-x",
            "theme dark",
            "mouse",
            "mouse on",
            "web",
            "mcp",
            "new",
            "kubectl get po",
        ] {
            assert!(super::start_refused(no), "{no}");
        }
    }
}
