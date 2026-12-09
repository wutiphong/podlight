//! Managing kubeconfig contexts from the contexts view (`:ctx`): rename,
//! delete, set kubectl's default, add from a file. These change only local
//! files, so read-only mode allows them.

use super::*;
use crate::kubeconfig::{self, Entry};

/// A change to the kubeconfig's contexts.
#[derive(Clone, Debug)]
pub enum CtxOp {
    /// Typed: the new name.
    Rename(Box<Entry>),
    Delete(Box<Entry>),
    /// Typed: the file to add.
    AddPath,
    Add(std::path::PathBuf),
}

impl App {
    /// The selected context as the view showed it.
    fn seen_context(&self, name: &str) -> Option<Entry> {
        self.contexts_seen.iter().find(|e| e.name == name).cloned()
    }

    /// Keys of the contexts view beyond enter.
    pub(super) fn on_context_key(&mut self, key: KeyEvent, name: String) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(seen) = self.seen_context(&name) else { return };
        match key.code {
            KeyCode::Char('R') => {
                self.mode = Mode::Input {
                    prompt: format!("Rename context {name} to"),
                    buf: name,
                    action: Action::Context(CtxOp::Rename(Box::new(seen))),
                }
            }
            KeyCode::Char('d') if ctrl => {
                if name == self.kube.context {
                    return self.flash(Level::Warn, format!("podlight is on {name}: switch to another context first"));
                }
                match kubeconfig::delete_plan(&seen) {
                    Ok((cluster, user, kept)) => {
                        let also: Vec<String> =
                            [cluster.map(|c| format!("cluster {c}")), user.map(|u| format!("user {u}"))]
                                .into_iter()
                                .flatten()
                                .collect();
                        let mut msg = format!("Delete context {name} from {}?", kubeconfig::short(&seen.file));
                        if !also.is_empty() {
                            msg.push_str(&format!(" Its {} go too (no other context uses them).", also.join(" and ")));
                        }
                        for k in kept {
                            msg.push_str(&format!(" The {k}."));
                        }
                        self.mode = Mode::Confirm {
                            message: msg,
                            action: Action::Context(CtxOp::Delete(Box::new(seen))),
                            since: Instant::now(),
                        };
                    }
                    Err(e) => self.flash(Level::Error, format!("{e:#}")),
                }
            }
            KeyCode::Char('D') => {
                let r = kubeconfig::set_default(&seen);
                self.context_done(r, None);
            }
            KeyCode::Char('a') => self.context_add_prompt(),
            _ => {}
        }
    }

    pub(super) fn context_add_prompt(&mut self) {
        self.mode = Mode::Input {
            prompt: format!("Add contexts to {} from the kubeconfig file", kubeconfig::short(&kubeconfig::main_file())),
            buf: String::new(),
            action: Action::Context(CtxOp::AddPath),
        };
    }

    /// `:ctx add PATH`, or the path typed after `a`: say what comes in, and ask.
    pub(super) fn context_add_ask(&mut self, path: &str) {
        let path = kubeconfig::expand(path.trim());
        if path.as_os_str().is_empty() {
            return self.flash(Level::Error, "Give the path of a kubeconfig file");
        }
        match kubeconfig::add_plan(&path) {
            Ok(a) if a.contexts.is_empty() => {
                self.flash(Level::Info, format!("Nothing to add from {}: {}", kubeconfig::short(&path), a.summary()))
            }
            Ok(a) => {
                let message = format!(
                    "Add {} from {} to {}?",
                    a.summary(),
                    kubeconfig::short(&path),
                    kubeconfig::short(&kubeconfig::main_file())
                );
                self.mode = Mode::Confirm { message, action: Action::Context(CtxOp::Add(path)), since: Instant::now() };
            }
            Err(e) => self.flash(Level::Error, format!("{e:#}")),
        }
    }

    /// Run a typed or confirmed change.
    pub(super) fn run_context_op(&mut self, op: CtxOp, input: Option<&str>) {
        match op {
            CtxOp::Rename(seen) => {
                let new = input.unwrap_or_default().trim().to_string();
                let r = kubeconfig::rename(&seen, &new);
                if r.is_ok() && seen.name == self.kube.context {
                    self.kube.context = new.clone();
                }
                // The cursor stays on it, under its new name.
                self.context_done(r, Some(new));
            }
            CtxOp::Delete(seen) => {
                let r = kubeconfig::delete(&seen);
                self.context_done(r, None);
            }
            CtxOp::AddPath => self.context_add_ask(input.unwrap_or_default()),
            CtxOp::Add(path) => {
                let first = match kubeconfig::add(&path) {
                    Ok((a, msg)) => {
                        self.flash(Level::Info, msg);
                        a.contexts.first().map(|c| c.0.clone())
                    }
                    Err(e) => return self.flash(Level::Error, format!("Not added: {e:#}")),
                };
                self.reload_contexts(first);
            }
        }
    }

    /// After a change: flash it and reload the view, the cursor on `select` if given.
    fn context_done(&mut self, r: anyhow::Result<String>, select: Option<String>) {
        match r {
            Ok(msg) => {
                self.reload_contexts(select);
                self.flash(Level::Info, msg);
            }
            Err(e) => self.flash(Level::Error, format!("{e:#}")),
        }
    }

    /// The contexts view, read from the files now (they may have changed since
    /// podlight connected), keeping the selected row.
    pub(super) fn load_contexts(&mut self, i: usize) {
        let current = self.kube.context.clone();
        let result = kubeconfig::list();
        let Some(View::Table(t)) = self.views.get_mut(i) else { return };
        t.loaded = true;
        let entries = match result {
            Ok(e) => e,
            Err(e) => {
                t.error = Some(format!("{e:#}"));
                return;
            }
        };
        t.error = None;
        let several = kubeconfig::files().len() > 1;
        let rows = entries
            .iter()
            .map(|c| {
                let mut cells = vec![
                    if c.name == current { format!("{}(*)", c.name) } else { c.name.clone() },
                    c.cluster.clone(),
                    c.user.clone(),
                    c.namespace.clone(),
                    if c.default { "kubectl".into() } else { String::new() },
                ];
                if several {
                    cells.push(kubeconfig::short(&c.file));
                }
                Row { cells, name: c.name.clone(), ..Default::default() }
            })
            .collect();
        let mut names = vec!["NAME", "CLUSTER", "USER", "NAMESPACE", "DEFAULT"];
        if several {
            names.push("FILE");
        }
        let columns = names.iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect();
        let key =
            t.selected().map(|r| r.name.clone()).filter(|n| entries.iter().any(|e| e.name == *n)).unwrap_or(current);
        t.data = TableData { columns, rows };
        t.select_by_key(Some((None, key)));
        self.contexts_seen = entries;
    }

    fn reload_contexts(&mut self, select: Option<String>) {
        let Some(i) =
            self.views.iter().rposition(|v| matches!(v, View::Table(t) if matches!(t.source, Source::Contexts)))
        else {
            return;
        };
        self.load(i);
        if let (Some(name), Some(View::Table(t))) = (select, self.views.get_mut(i)) {
            t.select_by_key(Some((None, name)));
        }
    }
}
