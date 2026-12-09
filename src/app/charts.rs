//! Helm installs and upgrades: finding a release's chart, editing values in
//! the editor, and the chart and repository views' actions.

use super::*;

impl App {
    /// `e` (edit values, same version) or `U` (`pick` a version first) on a release.
    pub(super) fn helm_upgrade(&mut self, ns: String, name: String, revision: i64, status: &str, pick: bool) {
        if self.denied() {
            return;
        }
        if helm::busy(status) {
            return self.flash(Level::Warn, format!("{name} has an operation in progress ({status})"));
        }
        self.flash(Level::Info, format!("Finding the chart of {name}..."));
        let k = self.kube.clone();
        self.spawn(async move {
            let rel = match helm::revision(&k, &ns, &name, revision).await {
                Ok(r) => r,
                Err(e) => return Msg::Flash(Level::Error, format!("{name}: {e}")),
            };
            let refs = match helm::find_chart(&k, &rel.chart).await {
                Ok(r) => r,
                Err(e) => return Msg::Flash(Level::Error, format!("helm search: {e}")),
            };
            let version = rel.chart_version.clone();
            match refs.as_slice() {
                [chart] => helm_next(&k, ns, name, chart.clone(), version, pick).await,
                _ => {
                    let why = if refs.is_empty() { "in no added repository" } else { "in several repositories" };
                    Msg::Prompt {
                        prompt: format!("Chart {} is {why}; chart reference (repo/chart, oci://, path)", rel.chart),
                        initial: refs.first().cloned().unwrap_or_else(|| rel.chart.clone()),
                        action: Action::HelmChart { ns, name, version, pick },
                    }
                }
            }
        });
    }

    /// The chart reference was typed in.
    pub(super) fn helm_chart_typed(&mut self, ns: String, name: String, version: String, pick: bool, chart: &str) {
        let chart = chart.trim().to_string();
        if chart.is_empty() {
            return self.flash(Level::Warn, "No chart given");
        }
        let k = self.kube.clone();
        self.spawn(async move { helm_next(&k, ns, name, chart, version, pick).await });
    }

    /// Edit values of release `name` from the versions view, upgrading to `version`.
    pub(super) fn helm_upgrade_to(&mut self, ns: String, name: String, chart: String, version: String) {
        if self.denied() {
            return;
        }
        let k = self.kube.clone();
        self.spawn(async move { helm_next(&k, ns, name, chart, version, false).await });
    }

    /// `enter` on a chart: ask for the release name, namespace and version.
    pub(super) fn helm_install_form(&mut self, chart: String, version: String) {
        if self.denied() {
            return;
        }
        let short = chart.rsplit('/').next().unwrap_or(&chart).to_string();
        let ns = self.namespace.clone().unwrap_or_else(|| self.kube.default_ns.clone());
        self.mode = Mode::Input {
            prompt: format!("Install {chart}: release namespace [version]"),
            buf: format!("{short} {ns} {version}"),
            action: Action::HelmInstall { chart },
        };
    }

    /// The install form was filled in: fetch the chart's default values to edit.
    pub(super) fn helm_install_typed(&mut self, chart: String, input: &str) {
        let words: Vec<&str> = input.split_whitespace().collect();
        let (name, ns, version) = match words.as_slice() {
            [name, ns] => (name.to_string(), ns.to_string(), String::new()),
            [name, ns, version] => (name.to_string(), ns.to_string(), version.to_string()),
            _ => return self.flash(Level::Error, "Give a release name, a namespace and, optionally, a version"),
        };
        let change = helm::Change { install: true, ns, name, chart, version, values: String::new() };
        if let Err(e) = change.args() {
            return self.flash(Level::Error, e.to_string());
        }
        self.flash(Level::Info, format!("Reading the default values of {}...", change.chart));
        let k = self.kube.clone();
        self.spawn(async move {
            match helm::show_values(&k, &change.chart, Some(&change.version)).await {
                Ok(values) => {
                    let original = values.clone();
                    let change = helm::Change { values, ..change };
                    Msg::HelmEdit(Box::new(HelmEdit { change, original, unchanged_ok: true }))
                }
                Err(e) => Msg::Flash(Level::Error, format!("helm show values: {e}")),
            }
        });
    }

    /// Open the values in the editor; [`Self::helm_edited`] runs when it exits.
    pub(super) fn helm_edit_values(&mut self, edit: HelmEdit) {
        if self.denied() {
            return;
        }
        if !matches!(self.mode, Mode::Normal) || self.helm_edit.is_some() || self.external.is_some() {
            return self.flash(
                Level::Warn,
                format!("Values of {} not opened: something else is open; try again", edit.change.name),
            );
        }
        let path = match values_file(&edit.change.values) {
            Ok(p) => p,
            Err(e) => return self.flash(Level::Error, format!("Writing the values file: {e}")),
        };
        let mut cmd: Vec<String> = Self::editor().split_whitespace().map(String::from).collect();
        cmd.push(path.display().to_string());
        self.helm_edit = Some((edit, path));
        self.external = Some(cmd);
    }

    /// The editor exited: read the values back (the file goes at once) and ask.
    pub(super) fn helm_edited(&mut self, ok: bool) {
        let Some((mut edit, path)) = self.helm_edit.take() else { return };
        let text = std::fs::read_to_string(&path);
        let _ = std::fs::remove_file(&path);
        if !ok {
            return self.flash(Level::Warn, "The editor failed; nothing was changed");
        }
        let text = match text {
            Ok(t) => t,
            Err(e) => return self.flash(Level::Error, format!("Reading the values: {e}")),
        };
        if text == edit.original && !edit.unchanged_ok {
            return self.flash(Level::Info, "No change");
        }
        if let Err(e) = helm::check_values(&text) {
            return self.flash(Level::Error, e.to_string());
        }
        // Defaults left as they are go in empty, so the release records no user-supplied values.
        edit.change.values = if edit.change.install && text == edit.original { String::new() } else { text };
        let c = &edit.change;
        let what = if c.install {
            let version = if c.version.is_empty() { String::new() } else { format!(" {}", c.version) };
            format!("Install {}{version} as {} in {}?", c.chart, c.name, c.ns)
        } else {
            format!(
                "Upgrade {} in {} to {} {} with these values (they replace the current ones)?",
                c.name, c.ns, c.chart, c.version
            )
        };
        let message = format!("{what}\n{}", c.command(&self.kube.context));
        self.confirm(message, Action::HelmChange(Box::new(edit.change)));
    }

    /// Run a confirmed install or upgrade, then refresh the release list.
    pub(super) fn helm_change(&mut self, change: helm::Change) {
        let verb = if change.install { "Installing" } else { "Upgrading" };
        self.flash(Level::Info, format!("{verb} {}...", change.name));
        let k = self.kube.clone();
        self.spawn(async move {
            match change.run(&k).await {
                Ok(done) => Msg::HelmDone(Level::Info, done, Some((change.ns.clone(), change.name.clone()))),
                Err(e) => Msg::HelmDone(
                    Level::Error,
                    format!("helm {}: {e}", if change.install { "install" } else { "upgrade" }),
                    None,
                ),
            }
        });
    }

    /// Repository commands; the views reload once helm is done.
    pub(super) fn helm_repo_add(&mut self, input: &str) {
        let words: Vec<&str> = input.split_whitespace().collect();
        let [name, url] = words.as_slice() else {
            return self.flash(Level::Error, "Give a repository name and its URL");
        };
        let (name, url) = (name.to_string(), url.to_string());
        self.flash(Level::Info, format!("Adding repository {name}..."));
        let k = self.kube.clone();
        self.spawn(async move {
            match helm::repo_add(&k, &name, &url).await {
                Ok(()) => Msg::HelmDone(Level::Info, format!("Added repository {name}"), None),
                Err(e) => Msg::Flash(Level::Error, format!("helm repo add: {e}")),
            }
        });
    }

    pub(super) fn helm_repo_remove(&mut self, name: String) {
        let k = self.kube.clone();
        self.spawn(async move {
            match helm::repo_remove(&k, &name).await {
                Ok(()) => Msg::HelmDone(Level::Info, format!("Removed repository {name}"), None),
                Err(e) => Msg::Flash(Level::Error, format!("helm repo remove: {e}")),
            }
        });
    }

    /// `u` in the repositories view; allowed read-only, as it changes only helm's cache.
    pub(super) fn helm_repo_update(&mut self) {
        self.flash(Level::Info, "Updating the repository indexes...");
        let k = self.kube.clone();
        self.spawn(async move {
            match helm::repo_update(&k).await {
                Ok(()) => Msg::HelmDone(Level::Info, "Repository indexes updated".into(), None),
                Err(e) => Msg::Flash(Level::Error, format!("helm repo update: {e}")),
            }
        });
    }

    /// Reload the helm views on the stack, so they show a change.
    pub(super) fn reload_helm_views(&mut self) {
        for i in 0..self.views.len() {
            if let View::Table(t) = &self.views[i]
                && matches!(
                    t.source,
                    Source::Helm { .. } | Source::Repos | Source::HelmHistory { .. } | Source::Charts { .. }
                )
            {
                self.load(i);
            }
        }
    }
}

/// After the chart is known: the versions view (`pick`), or the values to edit.
async fn helm_next(k: &Kube, ns: String, name: String, chart: String, version: String, pick: bool) -> Msg {
    let rel = match helm::releases(k, Some(&ns)).await {
        Ok(r) => r.into_iter().find(|r| r.name == name),
        Err(e) => return Msg::Flash(Level::Error, format!("{name}: {e}")),
    };
    let Some(rel) = rel else { return Msg::Flash(Level::Error, format!("Release {name} is gone from {ns}")) };
    if pick {
        // Only a `repo/chart` has versions to list; for anything else (oci://, a path) the version is typed.
        let listed = chart.split('/').count() == 2 && !chart.contains(':') && !chart.starts_with('.');
        if !listed {
            return Msg::Prompt {
                prompt: format!("Chart version of {chart} to upgrade {name} to"),
                initial: rel.chart_version,
                action: Action::HelmVersion { ns, name, chart },
            };
        }
        return Msg::PushTable(Source::HelmVersions { ns, name, chart, current: rel.chart_version });
    }
    let original = rel.values_yaml();
    let unchanged_ok = version != rel.chart_version;
    let change = helm::Change { install: false, ns, name, chart, version, values: original.clone() };
    Msg::HelmEdit(Box::new(HelmEdit { change, original, unchanged_ok }))
}

/// A private temporary file for values (they may hold secrets): mode 0600, in
/// the state directory.
fn values_file(text: &str) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write as _;
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = crate::mcp::log::state_dir().unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("helm-values-{}-{}.yaml", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&path)?;
    if let Err(e) = f.write_all(text.as_bytes()) {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}
