//! Helm releases on the page: the list, a release's revisions, a revision's
//! values and manifest (all decoded from helm's storage Secrets), and
//! rollback and uninstall (through the `helm` binary, as in the terminal UI).

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, S, bad, note_read, ns_param, table_json};
use crate::{explain, helm};

#[derive(Deserialize, Default)]
pub struct HelmQuery {
    ns: Option<String>,
    name: Option<String>,
    revision: Option<i64>,
    /// `values` or `manifest`.
    part: Option<String>,
    quiet: Option<bool>,
}

impl HelmQuery {
    /// Namespace and a name helm itself would accept.
    fn release(&self) -> Result<(String, String), ApiError> {
        let ns = ns_param(&self.ns).ok_or_else(|| bad("missing namespace"))?;
        let name = self.name.clone().unwrap_or_default();
        if !helm::valid_release_name(&name) {
            return Err(bad(format!("{name:?} is not a valid release name")));
        }
        Ok((ns, name))
    }

    fn revision(&self) -> Result<i64, ApiError> {
        self.revision.filter(|r| *r > 0).ok_or_else(|| bad("missing revision"))
    }

    fn manifest(&self) -> bool {
        self.part.as_deref() == Some("manifest")
    }
}

/// The explanation for a Helm view: `list`, `history` or `text`.
pub fn explain(c: &explain::Cmds, view: &str, q: &HelmQuery) -> Result<(String, Vec<explain::Item>), ApiError> {
    Ok(match view {
        "history" => {
            let (ns, name) = q.release()?;
            (format!("history {name}"), explain::helm_history(c, &ns, &name))
        }
        "text" => {
            let (ns, name) = q.release()?;
            let rev = q.revision()?;
            (format!("{name} revision {rev}"), explain::helm_text(c, &ns, &name, rev, q.manifest()))
        }
        _ => ("helm releases".into(), explain::helm_list(c, ns_param(&q.ns).as_deref())),
    })
}

pub async fn list(State(srv): S, Query(q): Query<HelmQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let ns = ns_param(&q.ns);
    let revs = helm::revisions(&kube, ns.as_deref(), None).await?;
    if !q.quiet.unwrap_or(false) {
        let items = explain::helm_list(&explain::Cmds { context: &kube.context }, ns.as_deref());
        note_read(&kube.context, "helm releases", &items);
    }
    Ok(Json(table_json(&helm::list_table(revs))))
}

pub async fn history(State(srv): S, Query(q): Query<HelmQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let (ns, name) = q.release()?;
    let revs = helm::revisions(&kube, Some(&ns), Some(&name)).await?;
    if !q.quiet.unwrap_or(false) {
        let items = explain::helm_history(&explain::Cmds { context: &kube.context }, &ns, &name);
        note_read(&kube.context, &format!("helm history {name}"), &items);
    }
    Ok(Json(table_json(&helm::history_table(revs))))
}

pub async fn text(State(srv): S, Query(q): Query<HelmQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let (ns, name) = q.release()?;
    let rev = q.revision()?;
    let r = helm::revision(&kube, &ns, &name, rev).await?;
    let items = explain::helm_text(&explain::Cmds { context: &kube.context }, &ns, &name, rev, q.manifest());
    note_read(&kube.context, &format!("helm {name} revision {rev}"), &items);
    let text = if q.manifest() { r.manifest } else { r.values_yaml() };
    Ok(Json(json!({ "text": text })))
}

#[derive(Deserialize)]
pub struct HelmAction {
    /// `rollback` or `uninstall`.
    verb: String,
    ns: String,
    name: String,
    revision: Option<i64>,
}

/// Rollback and uninstall shell out to `helm`, which records them in history.
pub async fn action(State(srv): S, Json(b): Json<HelmAction>) -> ApiResult {
    if srv.readonly {
        return Err(ApiError(StatusCode::FORBIDDEN, "read-only mode: changes are disabled (--readonly)".into()));
    }
    let q = HelmQuery { ns: Some(b.ns), name: Some(b.name), revision: b.revision, ..Default::default() };
    let (ns, name) = q.release()?;
    let kube = srv.conn.read().await.kube.clone();
    // `--` ends the flags, so no name can be read as one.
    let message = match b.verb.as_str() {
        "rollback" => {
            let rev = q.revision()?;
            helm::cli(&kube, &["rollback", "-n", &ns, "--", &name, &rev.to_string()].map(String::from)).await?;
            format!("Rolled back {name} to revision {rev}")
        }
        "uninstall" => {
            helm::cli(&kube, &["uninstall", "-n", &ns, "--", &name].map(String::from)).await?;
            format!("Uninstalled {name}")
        }
        other => return Err(bad(format!("unknown helm action {other:?}"))),
    };
    Ok(Json(json!({ "message": message })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_release_names() {
        let q = |ns: &str, name: &str| HelmQuery { ns: Some(ns.into()), name: Some(name.into()), ..Default::default() };
        assert_eq!(q("apps", "web").release().ok(), Some(("apps".into(), "web".into())));
        assert!(q("apps", "--kube-apiserver=http://evil").release().is_err());
        assert!(q("all", "web").release().is_err());
        assert!(q("apps", "web").revision().is_err());
        let r = HelmQuery { revision: Some(0), ..Default::default() };
        assert!(r.revision().is_err());
    }
}
