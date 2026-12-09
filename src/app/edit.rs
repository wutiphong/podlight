//! Editing a ConfigMap's or Secret's data as plain keys and values (`v`).

use super::*;

impl App {
    /// `v` on a ConfigMap or Secret: read its data, then open it in the editor.
    pub(super) fn edit_data(&mut self, secret: bool, ns: String, name: String) {
        if self.denied() {
            return;
        }
        let k = self.kube.clone();
        self.spawn(async move {
            match crate::data::load(&k, secret, &ns, &name).await {
                Ok(d) if d.immutable => Msg::Flash(Level::Warn, format!("{} {name} is immutable", d.kind())),
                Ok(d) => Msg::DataEdit(Box::new(d)),
                Err(e) => Msg::Flash(Level::Error, format!("{name}: {e}")),
            }
        });
    }

    pub(super) fn data_edit_open(&mut self, d: crate::data::Data) {
        if self.denied() {
            return;
        }
        if !matches!(self.mode, Mode::Normal) || self.editing() {
            return self
                .flash(Level::Warn, format!("Data of {} not opened: something else is open; try again", d.name));
        }
        let path = match super::charts::values_file(&d.editor_text()) {
            Ok(p) => p,
            Err(e) => return self.flash(Level::Error, format!("Writing the file: {e}")),
        };
        let mut cmd: Vec<String> = Self::editor().split_whitespace().map(String::from).collect();
        cmd.push(path.display().to_string());
        self.data_edit = Some((d, path));
        self.external = Some(cmd);
    }

    /// The editor exited: read the data back (the file goes at once) and ask.
    pub(super) fn data_edited(&mut self, ok: bool) {
        let Some((d, path)) = self.data_edit.take() else { return };
        let text = std::fs::read_to_string(&path);
        let _ = std::fs::remove_file(&path);
        if !ok {
            return self.flash(Level::Warn, "The editor failed; nothing was changed");
        }
        let new = match text.map_err(anyhow::Error::from).and_then(|t| crate::data::parse(&t)) {
            Ok(n) => n,
            Err(e) => return self.flash(Level::Error, format!("Not saved: {e}")),
        };
        let changes = match d.changes(&new) {
            Ok(c) => c,
            Err(e) => return self.flash(Level::Error, format!("Not saved: {e}")),
        };
        if changes.is_empty() {
            return self.flash(Level::Info, "No change");
        }
        let message = format!("Update {} {}: {}?", d.kind(), d.name, changes.summary());
        self.confirm(message, Action::EditData { data: Box::new(d), new });
    }

    /// A values or data edit is waiting for its editor, or another command is about to run.
    pub(super) fn editing(&self) -> bool {
        self.helm_edit.is_some() || self.data_edit.is_some() || self.external.is_some()
    }
}
