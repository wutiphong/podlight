//! Opening views and loading their data.

use super::*;

impl App {
    pub(super) fn load(&mut self, i: usize) {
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
                *t.data = data;
                t.loaded = true;
                t.select_by_key(key);
            }
            return;
        }
        if let Some(View::Table(t)) = self.views.get_mut(i)
            && matches!(t.source, Source::Mcp)
        {
            let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
            *t.data = crate::mcp::log::table();
            t.loaded = true;
            t.select_by_key(key);
            return;
        }
        if let Some(View::Table(t)) = self.views.get_mut(i)
            && let Source::History(kind) = t.source
        {
            let key = t.selected().map(|r| (r.namespace.clone(), r.name.clone()));
            *t.data = history::table(kind);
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
                *t.data = data;
                t.loaded = true;
                t.select_by_key(key);
            }
            return;
        }
        if let Some(View::Table(t)) = self.views.get(i)
            && matches!(t.source, Source::Contexts)
        {
            return self.load_contexts(i);
        }
        let kube = self.kube.clone();
        let watch = matches!(self.views.get(i), Some(View::Table(t)) if self.should_watch(t));
        let Some(View::Table(t)) = self.views.get_mut(i) else { return };
        let id = t.id;
        if matches!(t.source, Source::List(_) | Source::Workloads { .. }) {
            // A new list replaces the watches of the last one.
            t.watches = Watches::default();
            t.resume = false;
            if !watch {
                t.live = Live::Poll;
            }
        }
        match &t.source {
            Source::List(q) => {
                t.inflight = true;
                t.load_seq += 1;
                t.load_started = Some(Instant::now());
                let seq = t.load_seq;
                let q = q.clone();
                let tx = self.tx.clone();
                // A view that never had a whole list shows this load's pages again,
                // and so does one whose query changed (namespace, label selector).
                let key =
                    format!("{}|{:?}|{:?}|{:?}", q.resource.plural, q.namespace, q.label_selector, q.field_selector);
                if t.whole_for != key {
                    t.whole = false;
                    t.whole_for = key;
                }
                t.paging = None;
                let task = tokio::spawn(async move {
                    // The first page shows at once; later ones add their rows.
                    let page_tx = tx.clone();
                    let on_page = move |table: k8s::TableData, first: bool, remaining: Option<u64>| {
                        let _ = page_tx.send(Msg::TablePage { id, seq, table, first, remaining });
                    };
                    let list = kube.list_table_paged(&q, Some(&on_page));
                    let result = if q.resource.kind == "Pod" && q.resource.group.is_empty() {
                        // Mark pods with recent warning events; a failed event list just skips it.
                        // A set (`a,b`) is read one namespace at a time by pod_warnings.
                        let ns = q.namespace.as_deref();
                        // Sent as soon as they are in, so the pages still to come show WARN,
                        // and always before the whole list, so it is shown with them.
                        let warn = async {
                            let warnings = events::pod_warnings(&kube, ns).await;
                            let _ = tx.send(Msg::Warnings { id, seq, warnings: warnings.ok(), refresh: false });
                        };
                        let (table, ()) = tokio::join!(list, warn);
                        table
                    } else {
                        list.await
                    };
                    let (result, versions, failed, incomplete, restarted) = match result {
                        Ok(l) => (Ok(l.table), l.versions, l.failed, l.incomplete, l.restarted),
                        Err(e) => (Err(e.to_string()), Vec::new(), Vec::new(), None, false),
                    };
                    // A failed load says nothing about what was left out.
                    let ok = result.is_ok();
                    let _ = tx.send(Msg::Table { id, seq, result });
                    if ok {
                        let _ = tx.send(Msg::LeftOut { id, seq, failed });
                        let cut = incomplete.is_some();
                        if cut || restarted {
                            let _ = tx.send(Msg::ListNote { id, seq, incomplete, restarted });
                        }
                        // A list cut short cannot be watched from its version: it polls.
                        if watch && !cut {
                            let set = q.namespace.as_deref().is_none_or(|n| n.contains(','));
                            let shape = crate::watch::Shape { ns_column: q.resource.namespaced && set };
                            let targets = crate::watch::Target::for_list(&q, versions);
                            let _ = tx.send(Msg::Watch { id, seq, targets, shape });
                        }
                    }
                });
                t.load_task = Watches(vec![task.abort_handle()]);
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
            Source::Contexts => {}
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
                *t.data = TableData { columns, rows };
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
            Source::Xray { kind, namespace, name } => {
                t.inflight = true;
                t.load_seq += 1;
                t.load_started = Some(Instant::now());
                let seq = t.load_seq;
                let (kind, ns, name) = (kind.clone(), namespace.clone(), name.clone());
                self.spawn(async move {
                    let result = async {
                        if ns.as_deref().is_some_and(|n| n.contains(',')) {
                            anyhow::bail!("xray shows one namespace or all, not several");
                        }
                        let objects = crate::xray::fetch(&kube, ns.as_deref()).await?;
                        let roots = crate::xray::build(&objects, kind.as_deref(), name.as_deref(), ns.is_none())?;
                        Ok((roots, objects.no_access))
                    }
                    .await
                    .map_err(|e: anyhow::Error| format!("{e:#}"));
                    Msg::Xray { id, seq, result }
                });
            }
            Source::Workloads { namespace } => {
                t.inflight = true;
                // Numbered like a list, so an answer for the namespace before a switch is dropped.
                t.load_seq += 1;
                t.load_started = Some(Instant::now());
                let seq = t.load_seq;
                let ns = namespace.clone();
                let resources: Vec<Resource> =
                    crate::workloads::KINDS.iter().filter_map(|(_, plural)| self.find_resource(plural)).collect();
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let set = ns.as_deref().is_none_or(|n| n.contains(','));
                    let (result, targets, failed) = match crate::workloads::list_watched(&kube, resources, ns).await {
                        Ok((t, targets, failed)) => (Ok(t), targets, failed),
                        Err(e) => (Err(format!("{e:#}")), Vec::new(), Vec::new()),
                    };
                    // A failed load says nothing about what was left out.
                    let ok = result.is_ok();
                    let _ = tx.send(Msg::Table { id, seq, result });
                    if ok {
                        let _ = tx.send(Msg::LeftOut { id, seq, failed });
                        // A kind that cannot be watched leaves the view polling.
                        if watch && targets.iter().all(|t| crate::watch::watchable(&t.resource)) {
                            let shape = crate::watch::Shape { ns_column: set };
                            let _ = tx.send(Msg::Watch { id, seq, targets, shape });
                        }
                    }
                });
            }
            Source::Gitops { namespace } => {
                t.inflight = true;
                // Numbered like a list, so an answer for the namespace before a switch is dropped.
                t.load_seq += 1;
                t.load_started = Some(Instant::now());
                let (seq, ns) = (t.load_seq, namespace.clone());
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let set = ns.as_deref().is_none_or(|n| n.contains(','));
                    let (result, failed) = match gitops::entries(&kube, ns.as_deref()).await {
                        Ok((e, failed)) => (Ok(gitops::table(e, set, jiff::Timestamp::now())), Some(failed)),
                        Err(e) => (Err(format!("{e:#}")), None),
                    };
                    let _ = tx.send(Msg::Table { id, seq, result });
                    if let Some(failed) = failed {
                        let _ = tx.send(Msg::LeftOut { id, seq, failed });
                    }
                });
            }
            Source::Timeline(q) => {
                t.inflight = true;
                let (q, resources) = (q.clone(), self.resources.clone());
                self.spawn(async move {
                    let result = timeline::run(&kube, &resources, &q).await.map(Box::new).map_err(|e| format!("{e:#}"));
                    Msg::Timeline { id, result }
                });
            }
            Source::GitopsManaged { kind, ns, name } => {
                t.inflight = true;
                let (kind, ns, name) = (*kind, ns.clone(), name.clone());
                self.spawn(async move {
                    let result = match gitops::get(&kube, kind, &ns, &name).await {
                        Ok(o) => {
                            let at = gitops::elsewhere(&kube, kind, &o).await;
                            Ok(gitops::managed_table(&gitops::managed(kind, &o), at.as_deref()))
                        }
                        Err(e) => Err(format!("{e:#}")),
                    };
                    Msg::Table { id, seq: 0, result }
                });
            }
            Source::Dir(path) => {
                t.inflight = true;
                let path = path.clone();
                // Reading and parsing every file is blocking work: off the async workers.
                self.spawn(async move {
                    let read = path.clone();
                    let result = tokio::task::spawn_blocking(move || manifests::list_dir(&read))
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r.map_err(|e| format!("{}: {e}", path.display())));
                    Msg::Table { id, seq: 0, result }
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
            Source::Deprecations { target, namespace } => {
                t.inflight = true;
                let (target, ns) = (target.clone(), namespace.clone());
                self.spawn(async move {
                    let result = crate::deprecations::run(&kube, target.as_deref(), ns.as_deref())
                        .await
                        .map(Box::new)
                        .map_err(|e| format!("{e:#}"));
                    Msg::Deprecations { id, result }
                });
            }
            Source::Rightsize { namespace, window } => {
                t.inflight = true;
                t.rightsize.get_or_insert_default();
                let (ns, window) = (namespace.clone(), *window);
                self.spawn(async move {
                    Msg::Rightsize { id, loaded: Box::new(crate::rightsize::load(&kube, ns.as_deref(), window).await) }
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
            Source::Charts { term } => {
                t.inflight = true;
                let term = term.clone();
                self.spawn(async move {
                    let result = match helm::search(&kube, &term, false).await {
                        Ok(c) if c.is_empty() => match helm::repos(&kube).await {
                            Ok(r) if r.is_empty() => Err("No repositories: add one in :repos".to_string()),
                            Ok(_) => Err(format!("No chart matches {term:?} (an old index? u in :repos updates it)")),
                            Err(e) => Err(e.to_string()),
                        },
                        Ok(c) => Ok(helm::charts_table(c)),
                        Err(e) => Err(e.to_string()),
                    };
                    Msg::Table { id, seq: 0, result }
                });
            }
            Source::Repos => {
                t.inflight = true;
                self.spawn(async move {
                    let result = helm::repos(&kube).await.map(helm::repos_table).map_err(|e| e.to_string());
                    Msg::Table { id, seq: 0, result }
                });
            }
            Source::HelmVersions { chart, current, .. } => {
                t.inflight = true;
                let (chart, current) = (chart.clone(), current.clone());
                self.spawn(async move {
                    let result = match helm::versions(&kube, &chart).await {
                        Ok(v) if v.is_empty() => Err(format!("No versions of {chart} in the added repositories")),
                        Ok(v) => Ok(helm::versions_table(v, &current)),
                        Err(e) => Err(e.to_string()),
                    };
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

    /// Show a chart's default values (`v` in the charts view).
    pub(super) fn open_chart_values(&mut self, chart: String, version: String) {
        let id = self.open_text(format!("Values {chart} {version}"), TextKind::Yaml);
        self.set_how(
            id,
            vec![self.cmds().helm_local(&format!(
                "show values {} --version {}",
                explain::q(&chart),
                explain::q(&version)
            ))],
        );
        let k = self.kube.clone();
        self.spawn(async move {
            let result = helm::show_values(&k, &chart, Some(&version)).await.map_err(|e| e.to_string());
            Msg::Text { id, result }
        });
    }

    /// Show a Helm revision's user-supplied values or its rendered manifest.
    pub(super) fn open_helm_text(&mut self, ns: String, name: String, revision: i64, manifest: bool) {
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

    /// Diff two revisions (`=`, `:diff`); the title and `u`'s target come
    /// with the result.
    pub(super) fn open_diff(&mut self, req: revdiff::Request) {
        let title = format!("Diff({}/{})", req.kind.short(), req.name);
        let id = self.open_text(title, TextKind::Diff);
        let how = revdiff::explain(&self.cmds(), &req);
        self.set_how(id, how);
        let k = self.kube.clone();
        self.spawn(async move {
            let result = revdiff::diff(&k, &req).await.map(Box::new).map_err(|e| e.to_string());
            Msg::Diff { id, result }
        });
    }

    /// `!`: why a pod or workload is not running, in a text view.
    pub(super) fn open_why(&mut self, kind: why::Kind, ns: String, name: String) {
        let id = self.open_text(format!("Why({}/{name})", kind.kubectl()), TextKind::Why);
        let how = why::explain(&self.cmds(), kind, &ns, &name);
        self.set_how(id, how);
        if let Some(t) = self.find_text(id) {
            t.why = Some((kind, ns, name));
            // Event messages are long: wrapped, they read whole.
            t.wrap = true;
        }
        self.check_why(id);
    }

    /// Run (or, on ctrl-r, run again) the checks of the why view `id`.
    pub(super) fn check_why(&mut self, id: u64) {
        let Some(t) = self.find_text(id) else { return };
        let Some((kind, ns, name)) = t.why.clone() else { return };
        t.loading = true;
        t.ended = None;
        let k = self.kube.clone();
        self.spawn(async move {
            let result = why::run(&k, kind, &ns, &name).await.map(Box::new).map_err(|e| e.to_string());
            Msg::Why { id, result }
        });
    }

    /// `n` on a node: what a drain would do, in a text view; `enter` there drains.
    pub(super) fn open_drain(&mut self, node: String) {
        let id = self.open_text(format!("Drain({node})"), TextKind::Drain);
        let how = crate::drain::explain(&self.cmds(), &node);
        self.set_how(id, how);
        if let Some(t) = self.find_text(id) {
            t.drain = Some((node, None));
            t.wrap = true;
        }
        self.check_drain(id);
    }

    /// Run (or, on ctrl-r, run again) the checks of the drain view `id`.
    pub(super) fn check_drain(&mut self, id: u64) {
        let Some(t) = self.find_text(id) else { return };
        let Some((node, counts)) = &mut t.drain else { return };
        *counts = None;
        let node = node.clone();
        t.loading = true;
        t.ended = None;
        let k = self.kube.clone();
        self.spawn(async move {
            let result = crate::drain::run(&k, &node).await.map(Box::new).map_err(|e| e.to_string());
            Msg::DrainCheck { id, result }
        });
    }

    /// `:policies` on a pod and `:reach`: what the NetworkPolicies say, in a text view.
    pub(super) fn open_netpol(&mut self, target: NetTarget) {
        let (title, how) = match &target {
            NetTarget::Pod(ns, name) => {
                (format!("NetPol(pod/{name})"), crate::netpol::explain(&self.cmds(), ns, Some(name)))
            }
            NetTarget::Reach { from, to, port } => (
                format!("Reach({}/{} → {}/{} {port})", from.0, from.1, to.0, to.1),
                crate::netpol::explain_reach(&self.cmds(), (&from.0, &from.1), (&to.0, &to.1)),
            ),
        };
        let id = self.open_text(title, TextKind::NetPol);
        self.set_how(id, how);
        if let Some(t) = self.find_text(id) {
            t.netpol = Some(target);
            // Rules are long: wrapped, they read whole.
            t.wrap = true;
        }
        self.check_netpol(id);
    }

    /// Work out (or, on ctrl-r, again) the NetworkPolicy view `id`.
    pub(super) fn check_netpol(&mut self, id: u64) {
        let Some(t) = self.find_text(id) else { return };
        let Some(target) = t.netpol.clone() else { return };
        t.loading = true;
        t.ended = None;
        let k = self.kube.clone();
        self.spawn(async move {
            let result = match target {
                NetTarget::Pod(ns, name) => {
                    crate::netpol::run_pod(&k, &ns, &name).await.map(|r| (r.title(), r.render()))
                }
                NetTarget::Reach { from, to, port } => {
                    crate::netpol::run_reach(&k, (&from.0, &from.1), (&to.0, &to.1), &port)
                        .await
                        .map(|r| (r.title(), r.render()))
                }
            };
            Msg::NetPol { id, result: result.map_err(|e| format!("{e:#}")) }
        });
    }

    pub(super) fn port_forward_rows(&self) -> TableData {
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

    pub(super) fn open_text(&mut self, title: String, kind: TextKind) -> u64 {
        let id = self.id();
        self.views.push(View::Text(TextView::new(id, title, kind)));
        id
    }

    pub(super) fn open_yaml(&mut self, res: Resource, ns: Option<String>, name: String) {
        let id = self.open_text(format!("YAML {}/{}", res.kind, name), TextKind::Yaml);
        let how = explain::yaml(&self.cmds(), &res, ns.as_deref(), &name);
        self.set_how(id, how);
        let k = self.kube.clone();
        self.spawn(async move {
            let result = k.get_yaml(&res, ns.as_deref(), &name).await.map_err(|e| e.to_string());
            Msg::Text { id, result }
        });
    }

    pub(super) fn open_describe(&mut self, res: Resource, ns: Option<String>, name: String) {
        let id = self.open_text(format!("Describe {}/{}", res.kind, name), TextKind::Describe);
        let how = explain::describe(&self.cmds(), &res, ns.as_deref(), &name);
        self.set_how(id, how);
        let k = self.kube.clone();
        self.spawn(async move {
            let result = k.describe(&res, ns.as_deref(), &name).await.map_err(|e| e.to_string());
            Msg::Text { id, result }
        });
    }

    pub(super) fn open_logs(&mut self, spec: LogSpec) {
        let id = self.open_text(spec.title(), TextKind::Logs);
        let pretty = self.log_pretty;
        if let Some(t) = self.find_text(id) {
            t.pretty = pretty;
        }
        let how = explain::logs(&self.cmds(), &spec);
        self.set_how(id, how);
        self.start_logs(id, spec);
    }

    /// Start (or restart) the log stream of text view `id`.
    pub(super) fn start_logs(&mut self, id: u64, spec: LogSpec) {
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
            t.version += 1;
            t.scroll = 0;
            t.follow = true;
            t.jq_anchor = None;
            t.loading = true;
            t.ended = None;
        }
    }

    /// Write the text view's lines to a file and say where.
    pub(super) fn save_text(&mut self) {
        let Some(View::Text(t)) = self.views.last() else { return };
        let ext = match t.kind {
            TextKind::Logs => "log",
            TextKind::Yaml => "yaml",
            TextKind::Describe => "txt",
            TextKind::Diff => "diff",
            TextKind::Why => "txt",
            TextKind::Drain => "txt",
            TextKind::NetPol => "txt",
        };
        // As shown: a filtered log saves only the lines it shows.
        // Lines, not rows: a pretty JSON line is one line.
        let count = if t.json_mode() { t.json_rows().shaped.entries.len() } else { t.shown().len() };
        let Ok(left_out) = t.left_out() else {
            return self.flash(Level::Warn, "The jq filter is still running; save again in a moment");
        };
        let mut body = t.shown_text(true);
        body.push('\n');
        let n = match &t.jq {
            Some(_) => format!("{count} jq outputs"),
            None if count != t.lines.len() => format!("{count} of {} lines", t.lines.len()),
            None => format!("{count} lines"),
        };
        match dump_file(&t.title, ext, &body) {
            Ok(path) => self.flash(Level::Info, format!("Saved {n} to {}{left_out}", path.display())),
            Err(e) => self.flash(Level::Error, format!("Saving: {e}")),
        }
    }
}
