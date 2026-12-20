//! Actions on objects: bulk operations, shells, forms, and running confirmed actions.

use super::*;

impl App {
    /// The marked rows of a list, or else the selected one.
    pub(super) fn targets(&self) -> Vec<Target> {
        let Some(View::Table(t)) = self.views.last() else { return Vec::new() };
        // The workloads view mixes kinds, so it acts on the selected row only.
        if let Source::Workloads { namespace } = &t.source {
            return t
                .selected()
                .map(|r| (r.namespace.clone().or_else(|| namespace.clone()), r.name.clone()))
                .into_iter()
                .collect();
        }
        if let Source::Xray { .. } = &t.source {
            return self.xray_target().into_iter().collect();
        }
        let Source::List(q) = &t.source else { return Vec::new() };
        let resolve = |(ns, name): (Option<String>, String)| (ns.or_else(|| q.namespace.clone()), name);
        if t.marked.is_empty() {
            t.selected().map(|r| resolve((r.namespace.clone(), r.name.clone()))).into_iter().collect()
        } else {
            t.marked.iter().cloned().map(resolve).collect()
        }
    }

    /// `=` on a workload row: its current revision against the one before; on
    /// a ReplicaSet, that one against its Deployment's current one, or two
    /// marked ReplicaSets against each other.
    pub(super) fn diff_row(&mut self, kind: revdiff::Kind, ns: String, name: String) {
        let mut req =
            revdiff::Request { kind, ns, name, from: None, to: None, part: revdiff::Part::Template, other: None };
        if kind == revdiff::Kind::ReplicaSet
            && let Some(View::Table(t)) = self.views.last()
            && matches!(t.source, Source::List(_))
        {
            let marked: Vec<Target> = t.marked.iter().cloned().collect();
            match &marked[..] {
                [] => {}
                [(a_ns, a), (b_ns, b)] if a_ns == b_ns => {
                    if let Some(ns) = a_ns {
                        req.ns = ns.clone();
                    }
                    req.name = a.clone();
                    req.other = Some(b.clone());
                }
                [_, _] => return self.flash(Level::Warn, "The two marked ReplicaSets are in different namespaces"),
                _ => return self.flash(Level::Warn, "Mark two ReplicaSets to compare them (space)"),
            }
        }
        self.open_diff(req);
    }

    /// Clear marks once a bulk action has been started.
    pub(super) fn clear_marks(&mut self) {
        for v in &mut self.views {
            if let View::Table(t) = v {
                t.marked.clear();
            }
        }
    }

    pub(super) fn cordon(&mut self, nodes: Vec<Target>, on: bool) {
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
    pub(super) fn bulk<F, Fut>(&mut self, verb: &'static str, kind: String, targets: Vec<Target>, op: F)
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
    pub(super) fn begin_copy(&mut self, ns: String, pod: String, container: Option<String>) {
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
    pub(super) fn attach(&mut self, ns: String, pod: String, container: Option<String>) {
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
    pub(super) fn debug(&mut self, ns: String, pod: String, container: Option<String>) {
        if self.denied() {
            return;
        }
        let image = super::debug_image();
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
    pub(super) fn node_shell(&mut self, node: String) {
        let image = super::debug_image();
        // Set but empty counts as unset: `-n ""` would run the pod in the
        // context's namespace while the confirm names none.
        let ns = std::env::var("PODLIGHT_NODE_SHELL_NAMESPACE")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "default".into());
        let name = node_shell_pod_name(&node, jiff::Timestamp::now().as_second());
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

    pub(super) fn shell(&mut self, ns: String, pod: String, container: Option<String>) {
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
    pub(super) fn drill(&mut self, res: Resource, ns: Option<String>, name: String) {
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
            // The pods it selects, by its podSelector as a label selector.
            "NetworkPolicy" if res.group == "networking.k8s.io" => {
                let k = self.kube.clone();
                self.spawn(async move {
                    let obj = match k.get_json(&res, ns.as_deref(), &name).await {
                        Ok(o) => o,
                        Err(e) => return Msg::Flash(Level::Error, e.to_string()),
                    };
                    let sel = serde_json::from_value(obj["spec"]["podSelector"].clone()).ok();
                    let q = crate::netpol::selector_query(sel.as_ref());
                    Msg::PushList(ListQuery {
                        resource: pods,
                        namespace: ns,
                        label_selector: (!q.is_empty()).then_some(q),
                        field_selector: None,
                    })
                });
            }
            _ => self.open_yaml(res, ns, name),
        }
    }

    pub(super) fn open_metrics(&mut self, key: MetricKey, title: String) {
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
    pub(super) fn wanted_metrics_scope(&self) -> PodScope {
        let ns_scope = |ns: &Option<String>| match ns {
            // A set (`a,b`) is fetched one namespace at a time by metrics::fetch.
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
                self.details =
                    Some(DetailsPane { key, data: None, scroll: 0, fetched: Instant::now(), task: Some(task) });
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
    pub(super) fn begin_scale(&mut self, res: Resource, ns: Option<String>, name: String) {
        if self.denied() {
            return;
        }
        let k = self.kube.clone();
        self.spawn(async move {
            match k.get_json(&res, ns.as_deref(), &name).await {
                Ok(obj) => {
                    let space = ns.as_deref().unwrap_or_default();
                    let (managed, scaler) = tokio::join!(
                        gitops::object_note(&k, &res, &obj),
                        crate::autoscale::scale_note(&k, &res.kind, space, &name),
                    );
                    let managed = match (scaler, managed) {
                        (Some(a), Some(b)) => Some(format!("{a} {b}")),
                        (a, b) => a.or(b),
                    };
                    Msg::ManagedPrompt {
                        managed,
                        prompt: format!("Scale {} {name} to replicas", res.kind),
                        initial: obj["spec"]["replicas"].as_i64().unwrap_or(1).to_string(),
                        action: Action::Scale { res, ns, name },
                    }
                }
                Err(e) => Msg::Flash(Level::Error, e.to_string()),
            }
        });
    }

    /// Scan the object's images with trivy or grype, into a text view.
    pub(super) fn scan_images(&mut self, res: Resource, ns: Option<String>, name: String) {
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

    pub(super) fn begin_edit_containers(&mut self, res: Resource, ns: Option<String>, name: String, image: bool) {
        self.begin_edit_resources(res, ns, name, image, None)
    }

    /// [`Self::begin_edit_containers`]; `prefill` puts (container, [CPU
    /// request, memory request, memory limit]) in the resources form, each
    /// beside the value loaded (right-size suggestions).
    pub(super) fn begin_edit_resources(
        &mut self,
        res: Resource,
        ns: Option<String>,
        name: String,
        image: bool,
        prefill: Option<(String, [Option<String>; 3])>,
    ) {
        if self.denied() {
            return;
        }
        let k = self.kube.clone();
        self.spawn(async move {
            match k.get_json(&res, ns.as_deref(), &name).await {
                Ok(obj) => {
                    let names = containers::container_names(&obj, &res.kind);
                    let managed = gitops::object_note(&k, &res, &obj).await;
                    if !image {
                        let orig = containers::resource_rows(&obj, &res.kind);
                        let mut rows = orig.clone();
                        let mut row = 0;
                        if let Some((container, [cpu, mem, lim])) = prefill {
                            let Some(i) = rows.iter().position(|r| r.name == container) else {
                                return Msg::Flash(Level::Error, format!("No container {container} in {name}"));
                            };
                            row = i;
                            let r = &mut rows[i];
                            for (field, v) in [(&mut r.cpu_req, cpu), (&mut r.mem_req, mem), (&mut r.mem_lim, lim)] {
                                if let Some(v) = v {
                                    *field = v;
                                }
                            }
                        }
                        let target = match &ns {
                            Some(ns) => format!("{} {ns}/{name}", res.kind),
                            None => format!("{} {name}", res.kind),
                        };
                        let kind = res.kind.clone();
                        let res_kind = kind.clone();
                        let action = Action::EditContainers { res, ns, name, names, image };
                        return Msg::Resources(Box::new(ResForm {
                            target,
                            kind,
                            managed,
                            whole: containers::whole_pod(&obj, &res_kind),
                            orig,
                            rows,
                            row,
                            col: 0,
                            fresh: true,
                            action,
                        }));
                    }
                    let prompt = format!("Image for {} {name} (container=image, ...)", res.kind);
                    let initial = containers::images_text(&obj, &res.kind);
                    let action = Action::EditContainers { res, ns, name, names, image };
                    Msg::ManagedPrompt { managed, prompt, initial, action }
                }
                Err(e) => Msg::Flash(Level::Error, e.to_string()),
            }
        });
    }

    /// Resolve the target pod and a default port, then prompt for `local:remote`.
    pub(super) fn begin_forward(&mut self, kind: String, ns: String, name: String, container: Option<String>) {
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
    pub(super) fn forward_all(&mut self, ns: String, pod: String, target: String, pairs: &str) {
        let pairs = match k8s::parse_port_pairs(pairs) {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => return self.flash(Level::Error, "No ports given"),
            Err(e) => return self.flash(Level::Error, e.to_string()),
        };
        // All or nothing: a pair that fails stops the ones started before it
        // (dropping a PortForward aborts it), so no forward is left running
        // behind an error that does not mention it.
        let mut started: Vec<PortForward> = Vec::new();
        for (local, remote) in pairs {
            let fail = if self.port_forwards.iter().chain(&started).any(|pf| pf.local == local) {
                Some(format!("Port {local} is already forwarded (see :pf)"))
            } else {
                let tx = self.tx.clone();
                let on_error = move |e: String| {
                    let _ = tx.send(Msg::Flash(Level::Error, e));
                };
                match self.kube.start_forward(&ns, &pod, local, remote, on_error) {
                    Ok(task) => {
                        started.push(PortForward {
                            ns: ns.clone(),
                            target: target.clone(),
                            pod: pod.clone(),
                            local,
                            remote,
                            started: jiff::Timestamp::now(),
                            task: task.abort_handle(),
                        });
                        None
                    }
                    Err(e) => Some(format!("Port-forward: {e:#}")),
                }
            };
            if let Some(msg) = fail {
                return self.flash(Level::Error, msg);
            }
        }
        let text = started.iter().map(|pf| format!("127.0.0.1:{} -> {}", pf.local, pf.remote)).collect::<Vec<_>>();
        self.port_forwards.extend(started);
        self.flash(Level::Info, format!("Forwarding {} on {ns}/{pod} (:pf to manage)", text.join(", ")));
    }

    pub(super) fn run_input(&mut self, action: Action, input: &str) {
        if !matches!(
            action,
            Action::PortForward { .. } | Action::Bench { .. } | Action::PromChart { .. } | Action::HelmDiff { .. }
        ) && !action.local()
            && self.denied()
        {
            return;
        }
        match action {
            Action::Context(op) => self.run_context_op(op, Some(input)),
            Action::HelmChart { ns, name, version, pick } => self.helm_chart_typed(ns, name, version, pick, input),
            Action::HelmInstall { chart } => self.helm_install_typed(chart, input),
            Action::HelmVersion { ns, name, chart } => self.helm_upgrade_to(ns, name, chart, input.trim().to_string()),
            Action::HelmRepoAdd => self.helm_repo_add(input),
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
            Action::HelmDiff { ns, name, from, to } => match revdiff::Part::parse(input)
                .or(input.trim().is_empty().then_some(revdiff::Part::Values))
            {
                Some(part @ (revdiff::Part::Values | revdiff::Part::Manifest)) => self.open_diff(revdiff::Request {
                    kind: revdiff::Kind::Helm,
                    ns,
                    name,
                    from,
                    to,
                    part,
                    other: None,
                }),
                _ => self.flash(Level::Error, format!("Type values or manifest, not {:?}", input.trim())),
            },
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
                    let end = jiff::Timestamp::now();
                    let start = end - range;
                    let step = range / prom::WIDTH as i32;
                    let runs = queries.iter().map(|(_, _, q)| prom::query_range(&k, &ep, q, start, end, step));
                    let results = futures::future::join_all(runs).await;
                    let mut lines = vec![format!("{kind} {label} from {} (step {}s)", ep.describe(), step.as_secs())];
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

    pub(super) fn run_action(&mut self, action: Action) {
        // Every action but a safe plugin changes something; confirm() already refused, this is a backstop.
        if self.readonly && !matches!(action, Action::Plugin { .. }) && !action.local() {
            return;
        }
        if let Some(why) = action.other_context(&self.kube.context) {
            self.flash(Level::Error, why);
            return;
        }
        match action {
            Action::Context(op) => self.run_context_op(op, None),
            Action::Delete { res, targets } => {
                let kind = res.kind.clone();
                self.bulk("Deleting", kind, targets, move |k, ns, name| {
                    let res = res.clone();
                    async move { k.delete(&res, ns.as_deref(), &name).await }
                });
            }
            Action::Kill { targets } => {
                self.bulk("Killing", "Pod".into(), targets, move |k, ns, name| async move {
                    k.kill_pod(ns.as_deref().unwrap_or_default(), &name).await
                });
            }
            Action::Restart { res, targets } => {
                let kind = res.kind.clone();
                self.bulk("Restarting", kind, targets, move |k, ns, name| {
                    let res = res.clone();
                    async move { k.restart(&res, ns.as_deref(), &name).await }
                });
            }
            Action::Gitops { kind, ns, name, verb, .. } => {
                let k = self.kube.clone();
                self.spawn(async move {
                    match gitops::act(&k, kind, &ns, &name, verb).await {
                        Ok(m) => Msg::Flash(Level::Info, m),
                        Err(e) => Msg::Flash(Level::Error, format!("{e:#}")),
                    }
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
                    // The release list and history reload either way: a failed rollback can leave a new revision.
                    match helm::cli(&k, &args).await {
                        Ok(_) => Msg::HelmDone(Level::Info, format!("Rolled back {name} to revision {revision}"), None),
                        Err(e) => Msg::HelmDone(Level::Error, format!("helm rollback: {e}"), None),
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
                        Ok(_) => Msg::HelmDone(Level::Info, format!("Uninstalled {name}"), None),
                        Err(e) => Msg::HelmDone(Level::Error, format!("helm uninstall: {e}"), None),
                    }
                });
            }
            Action::HelmChange(change) => self.helm_change(*change),
            Action::EditData { data, new } => {
                let k = self.kube.clone();
                self.flash(Level::Info, format!("Updating {} {}...", data.kind(), data.name));
                self.spawn(async move {
                    match crate::data::apply(&k, &data, &new).await {
                        Ok(done) => Msg::Flash(Level::Info, done),
                        Err(e) => Msg::Flash(Level::Error, format!("Not saved: {e}")),
                    }
                });
            }
            Action::HelmRepoRemove { name } => self.helm_repo_remove(name),
            Action::Scale { .. }
            | Action::HelmChart { .. }
            | Action::HelmInstall { .. }
            | Action::HelmVersion { .. }
            | Action::HelmRepoAdd
            | Action::PortForward { .. }
            | Action::EditContainers { .. }
            | Action::SaKubeconfig { .. }
            | Action::CopyFiles { .. }
            | Action::Bench { .. }
            | Action::PromChart { .. }
            | Action::HelmDiff { .. } => {}
            Action::Apply { path } => {
                let mut cmd = self.kube.kubectl_base();
                cmd.extend(["apply".into(), "-f".into(), path.display().to_string()]);
                self.apply_local(cmd, &path);
            }
            Action::ApplyKustomize { dir, .. } => {
                let cmd = manifests::Kustomize::Apply.command(self.kube.kubectl_base(), &dir);
                self.apply_local(cmd, &dir);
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
}

impl App {
    /// `O`: open the column picker for the list on top.
    pub(super) fn open_column_picker(&mut self) {
        let Some(View::Table(t)) = self.views.last() else { return };
        let Source::List(q) = &t.source else { return };
        if t.data.columns.is_empty() {
            return self.flash(Level::Warn, "No columns yet: wait for the list to load");
        }
        let key =
            self.config.columns_for(&q.resource).map(|(k, _)| k.clone()).unwrap_or_else(|| q.resource.plural.clone());
        let shown: Vec<usize> = t.visible_columns();
        let named = |i: usize| t.data.columns[i].name.clone();
        let mut items: Vec<(String, bool, bool)> = shown
            .iter()
            .filter(|&&i| t.data.columns[i].name != "NAMESPACE")
            .map(|&i| (named(i), true, t.data.columns[i].priority != 0))
            .collect();
        for (i, c) in t.data.columns.iter().enumerate() {
            if c.name != "NAMESPACE" && !shown.contains(&i) {
                items.push((named(i), false, c.priority != 0));
            }
        }
        self.mode = Mode::Columns(Box::new(ColPicker { view: t.id, key, items, cursor: 0, before: t.columns.clone() }));
    }

    /// Show the picker's choice in its list now (or put `cols` back).
    pub(super) fn preview_columns(&mut self, view: u64, cols: Option<Vec<String>>) {
        if let Some(t) = self.find_table(view) {
            t.columns = cols;
        }
    }

    /// `enter` (save the choice) or `r` (remove the entry) in the picker.
    pub(super) fn save_columns(&mut self, p: ColPicker, reset: bool) {
        let Some(path) = self.config_path.clone() else {
            self.preview_columns(p.view, p.before);
            return self.flash(Level::Error, "No config file path: set PODLIGHT_CONFIG or HOME");
        };
        let shown = p.shown();
        match crate::config::save_columns(&path, &p.key, (!reset).then_some(shown.as_slice())) {
            Ok(cfg) => {
                self.config = cfg;
                let now = if reset { None } else { Some(shown) };
                self.preview_columns(p.view, now);
                let what = if reset { "Default columns" } else { "Columns" };
                self.flash(Level::Info, format!("{what} for {}, saved to {}", p.key, path.display()));
            }
            Err(e) => {
                self.preview_columns(p.view, p.before);
                self.flash(Level::Error, format!("{e:#}"));
            }
        }
    }

    /// `kubectl apply` of a local file or kustomization (`cmd`), flashing the outcome.
    fn apply_local(&mut self, cmd: Vec<String>, path: &std::path::Path) {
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
                Err(e) => Msg::Flash(Level::Error, kubectl_error(&e)),
            }
        });
    }

    /// `y` on a kustomization: `kubectl kustomize DIR` into a YAML view.
    pub(super) fn kustomize_build(&mut self, dir: std::path::PathBuf) {
        let id = self.open_text(format!("Kustomize({})", dir.display()), TextKind::Yaml);
        let cmd = manifests::Kustomize::Build.command(self.kube.kubectl_base(), &dir);
        history::add_command(&self.kube.context, &cmd, "ok");
        self.spawn(async move { Msg::Text { id, result: kustomize_build(&cmd).await } });
    }

    /// `d` on a manifest file or kustomization: `kubectl diff` (`cmd`) into a text view.
    pub(super) fn diff_local(&mut self, title: String, cmd: Vec<String>) {
        let id = self.open_text(title, TextKind::Describe);
        history::add_command(&self.kube.context, &cmd, "ok");
        self.spawn(async move {
            let result = match k8s::output_capped(&cmd).await {
                // kubectl diff exits 1 when there are differences.
                Ok(o) if o.status.code() == Some(0) => Ok("No differences with the cluster.".into()),
                Ok(o) if o.status.code() == Some(1) => Ok(String::from_utf8_lossy(&o.stdout).into()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(e) => Err(kubectl_error(&e)),
            };
            Msg::Text { id, result }
        });
    }

    /// `a` on a kustomization: build it to count its objects, then confirm
    /// `kubectl apply -k`. A build that fails is not offered.
    pub(super) fn kustomize_apply(&mut self, dir: std::path::PathBuf) {
        if self.denied() {
            return;
        }
        let cmd = manifests::Kustomize::Build.command(self.kube.kubectl_base(), &dir);
        let ctx = self.kube.context.clone();
        self.flash(Level::Info, format!("Building {}...", dir.display()));
        self.spawn(async move {
            let yaml = match kustomize_build(&cmd).await {
                Ok(y) => y,
                Err(e) => {
                    let first = e.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed").to_string();
                    return Msg::Flash(Level::Error, format!("Kustomize build failed: {first}"));
                }
            };
            let count = tokio::task::spawn_blocking(move || manifests::objects_in(&yaml).map(|o| o.len()))
                .await
                .ok()
                .and_then(Result::ok);
            let objects = match count {
                Some(1) => "1 object".to_string(),
                Some(n) => format!("{n} objects"),
                None => "objects not counted".to_string(),
            };
            Msg::Confirm {
                message: format!("Apply kustomization {} ({objects}) to {ctx}?", dir.display()),
                action: Box::new(Action::ApplyKustomize { dir, context: ctx }),
            }
        });
    }
}

/// `kubectl kustomize DIR` (`cmd`): the built YAML, or kubectl's error.
async fn kustomize_build(cmd: &[String]) -> Result<String, String> {
    match k8s::output_capped(cmd).await {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into()),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            Err(if err.is_empty() { format!("kubectl exited with {}", o.status) } else { err })
        }
        Err(e) => Err(kubectl_error(&e)),
    }
}

/// Why kubectl did not start: missing, or another error.
fn kubectl_error(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        "kubectl was not found on PATH (diff, apply and kustomize need it)".into()
    } else {
        format!("kubectl: {e}")
    }
}
