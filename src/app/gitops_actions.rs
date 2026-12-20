//! Argo CD and Flux in the terminal UI: the actions on their objects, and the
//! warning before changing by hand what one of them manages.

use super::*;

impl App {
    /// The resource of a group and Kind, as discovered.
    pub(super) fn resource_of(&self, group: &str, kind: &str) -> Option<Resource> {
        self.resources.iter().find(|r| r.group == group && r.kind == kind).cloned()
    }

    /// Ask before `verb` (`None`: suspend, or resume what is suspended); a
    /// refresh that applies nothing runs at once.
    pub(super) fn begin_gitops(&mut self, kind: gitops::Kind, ns: String, name: String, verb: Option<gitops::Verb>) {
        use gitops::{Entry, Suspended, Verb};
        if self.denied() {
            return;
        }
        let k = self.kube.clone();
        self.spawn(async move {
            let o = match gitops::get(&k, kind, &ns, &name).await {
                Ok(o) => o,
                Err(e) => return Msg::Flash(Level::Error, format!("{e:#}")),
            };
            let suspended = Entry::read(kind, &o).suspended;
            let verb = verb.unwrap_or(if suspended == Suspended::Yes { Verb::Resume } else { Verb::Suspend });
            // Refused now rather than after the question.
            if let Err(e) = gitops::patch(kind, &o, verb, jiff::Timestamp::now()) {
                return Msg::Flash(Level::Warn, format!("{} {name}: {e}", kind.name()));
            }
            if verb == Verb::Refresh && suspended != Suspended::No {
                return match gitops::act(&k, kind, &ns, &name, verb).await {
                    Ok(m) => Msg::Flash(Level::Info, m),
                    Err(e) => Msg::Flash(Level::Error, format!("{e:#}")),
                };
            }
            let message = gitops::question(kind, &o, verb);
            Msg::Confirm {
                message,
                action: Box::new(Action::Gitops { kind, ns, name, verb, context: k.context.clone() }),
            }
        });
    }

    /// `v` on a HelmRelease: the Helm release it installs.
    pub(super) fn open_flux_release(&mut self, ns: String, name: String) {
        let k = self.kube.clone();
        self.spawn(async move {
            match gitops::get(&k, gitops::Kind::HelmRelease, &ns, &name).await {
                Ok(o) if gitops::elsewhere(&k, gitops::Kind::HelmRelease, &o).await.is_some() => {
                    Msg::Flash(Level::Warn, format!("{name} installs its release in another cluster"))
                }
                Ok(o) => {
                    let (ns, name) = gitops::release_of(&o);
                    Msg::OpenRelease { ns, name }
                }
                Err(e) => Msg::Flash(Level::Error, format!("{e:#}")),
            }
        });
    }

    /// Find out who manages what `action` changes, for the confirm opened `since`.
    pub(super) fn look_for_manager(&mut self, action: &Action, since: Instant) {
        let k = self.kube.clone();
        let objects = |res: &Resource, targets: &[Target]| Some((res.clone(), targets.to_vec()));
        let named = |app: &Self, q: &str, ns: &str, name: &str| {
            app.find_resource(q).map(|r| (r, vec![(Some(ns.to_string()), name.to_string())]))
        };
        let about = match action {
            Action::Delete { res, targets } | Action::Restart { res, targets } => objects(res, targets),
            Action::RolloutUndo { ns, deploy: Some(d), .. } => named(self, "deployments", ns, d),
            Action::RolloutUndo { ns, rs: Some(rs), .. } => {
                let Some(res) = self.find_resource("replicasets") else { return };
                let (tx, ns, rs) = (self.tx.clone(), ns.clone(), rs.clone());
                tokio::spawn(async move {
                    if let Some(note) = gitops::rollback_note(&k, &res, &ns, &rs).await {
                        let _ = tx.send(Msg::ManagedNote { since, note });
                    }
                });
                return;
            }
            Action::SuspendCronJob { ns, name, .. } => named(self, "cronjobs", ns, name),
            Action::EditData { data, .. } => {
                named(self, if data.secret { "secrets" } else { "configmaps" }, &data.ns, &data.name)
            }
            Action::HelmRollback { ns, name, .. } | Action::HelmUninstall { ns, name } => {
                return self.look_for_release(k, ns.clone(), name.clone(), since);
            }
            Action::HelmChange(c) if !c.install => {
                return self.look_for_release(k, c.ns.clone(), c.name.clone(), since);
            }
            _ => None,
        };
        let Some((res, targets)) = about else { return };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Some(note) = gitops::managed_note(&k, &res, &targets).await {
                let _ = tx.send(Msg::ManagedNote { since, note });
            }
        });
    }

    fn look_for_release(&mut self, k: Kube, ns: String, name: String, since: Instant) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Some(note) = gitops::release_note(&k, &ns, &name).await {
                let _ = tx.send(Msg::ManagedNote { since, note });
            }
        });
    }

    /// `e`: run the editor `cmd`, after a question when GitOps manages the object.
    pub(super) fn edit_unless_managed(&mut self, res: Resource, ns: Option<String>, name: String, cmd: Vec<String>) {
        let k = self.kube.clone();
        self.spawn(async move {
            let ns = ns.filter(|_| res.namespaced);
            let what = format!("{} {name}", res.kind);
            match gitops::managed_note(&k, &res, &[(ns, name)]).await {
                Some(note) => Msg::ConfirmExternal { message: format!("Edit {what}?\n{note}"), cmd },
                None => Msg::RunExternal(cmd),
            }
        });
    }
}
