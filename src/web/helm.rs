//! Helm releases on the page: the list, a release's revisions, a revision's
//! values and manifest (all decoded from helm's storage Secrets), and
//! rollback, uninstall, install, upgrade and the chart repositories (through
//! the `helm` binary, as in the terminal UI).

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
    /// Charts: the search term.
    term: Option<String>,
    /// Versions and chart values: `repo/chart`.
    chart: Option<String>,
    /// Chart values: the chart version; versions: the release's current one.
    version: Option<String>,
    current: Option<String>,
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
        "charts" => ("helm charts".into(), explain::charts(c, q.term.as_deref().unwrap_or(""), None)),
        "repos" => ("helm repositories".into(), explain::repos(c)),
        "versions" => {
            let (ns, name) = q.release()?;
            let chart = q.chart.clone().unwrap_or_default();
            (format!("versions of {chart}"), explain::helm_versions(c, &ns, &name, &chart, q.version.as_deref()))
        }
        _ => ("helm releases".into(), explain::helm_list(c, ns_param(&q.ns).as_deref())),
    })
}

pub async fn list(State(srv): S, Query(q): Query<HelmQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let ns = ns_param(&q.ns);
    let revs = helm::releases(&kube, ns.as_deref()).await?;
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

/// Charts in the added repositories.
pub async fn charts(State(srv): S, Query(q): Query<HelmQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let term = q.term.clone().unwrap_or_default();
    let charts = helm::search(&kube, term.trim(), false).await?;
    if charts.is_empty() {
        let msg = if helm::repos(&kube).await?.is_empty() {
            "No repositories: add one under Repositories".to_string()
        } else {
            format!("No chart matches {term:?} (the index may be old: update the repositories)")
        };
        return Err(ApiError(StatusCode::NOT_FOUND, msg));
    }
    Ok(Json(table_json(&helm::charts_table(charts))))
}

/// The added chart repositories.
pub async fn repos(State(srv): S) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    Ok(Json(table_json(&helm::repos_table(helm::repos(&kube).await?))))
}

/// The versions of a chart, the release's current one marked.
pub async fn versions(State(srv): S, Query(q): Query<HelmQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let chart = q.chart.clone().filter(|c| !c.is_empty()).ok_or_else(|| bad("missing chart"))?;
    let v = helm::versions(&kube, &chart).await?;
    Ok(Json(table_json(&helm::versions_table(v, q.current.as_deref().unwrap_or("")))))
}

/// A chart's default values.
pub async fn chart_values(State(srv): S, Query(q): Query<HelmQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let chart = q.chart.clone().filter(|c| !c.is_empty()).ok_or_else(|| bad("missing chart"))?;
    let text = helm::show_values(&kube, &chart, q.version.as_deref()).await?;
    Ok(Json(json!({ "text": text })))
}

/// What editing a release starts from: its chart, the repositories that have
/// it, its version, status and user-supplied values.
pub async fn release_chart(State(srv): S, Query(q): Query<HelmQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let (ns, name) = q.release()?;
    let rel = helm::releases(&kube, Some(&ns))
        .await?
        .into_iter()
        .find(|r| r.name == name)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no release {name} in {ns}")))?;
    // Without helm or repositories the page still lets a chart reference be typed.
    let refs = match helm::find_chart(&kube, &rel.chart).await {
        Ok(r) => r,
        Err(e) if e.to_string() == helm::NOT_ON_PATH => return Err(bad(helm::NOT_ON_PATH)),
        Err(_) => Vec::new(),
    };
    Ok(Json(json!({
        "refs": refs,
        "chart": rel.chart,
        "version": rel.chart_version,
        "status": rel.status,
        "values": rel.values_yaml(),
    })))
}

#[derive(Deserialize)]
pub struct HelmAction {
    /// `rollback`, `uninstall`, `install`, `upgrade`, `repo-add`, `repo-remove` or `repo-update`.
    verb: String,
    #[serde(default)]
    ns: String,
    #[serde(default)]
    name: String,
    revision: Option<i64>,
    chart: Option<String>,
    version: Option<String>,
    values: Option<String>,
    url: Option<String>,
    /// Install/upgrade: only check the request and return the helm command, for the confirm.
    #[serde(default)]
    preview: bool,
}

/// Every write shells out to `helm`, which records it in history.
pub async fn action(State(srv): S, Json(b): Json<HelmAction>) -> ApiResult {
    // Updating the indexes changes only helm's local cache.
    if srv.readonly && b.verb != "repo-update" {
        return Err(ApiError(StatusCode::FORBIDDEN, "read-only mode: changes are disabled (--readonly)".into()));
    }
    let kube = srv.conn.read().await.kube.clone();
    let message = match b.verb.as_str() {
        "repo-add" => {
            helm::repo_add(&kube, &b.name, b.url.as_deref().unwrap_or("")).await?;
            format!("Added repository {}", b.name)
        }
        "repo-remove" => {
            if helm::repos(&kube).await?.iter().all(|r| r.name != b.name) {
                return Err(bad(format!("no repository {:?}", b.name)));
            }
            helm::repo_remove(&kube, &b.name).await?;
            format!("Removed repository {}", b.name)
        }
        "repo-update" => {
            helm::repo_update(&kube).await?;
            "Repository indexes updated".into()
        }
        _ => release_action(&kube, b).await?,
    };
    Ok(Json(json!({ "message": message })))
}

async fn release_action(kube: &crate::k8s::Kube, b: HelmAction) -> Result<String, ApiError> {
    let q =
        HelmQuery { ns: Some(b.ns.clone()), name: Some(b.name.clone()), revision: b.revision, ..Default::default() };
    let (ns, name) = q.release()?;
    let kube = kube.clone();
    // `--` ends the flags, so no name can be read as one.
    let message = match b.verb.as_str() {
        "install" | "upgrade" => {
            let install = b.verb == "install";
            let mut version = b.version.unwrap_or_default().trim().to_string();
            let mut values = b.values;
            if !install {
                let busy = helm::releases(&kube, Some(&ns)).await?.into_iter().find(|r| r.name == name);
                match busy {
                    None => return Err(ApiError(StatusCode::NOT_FOUND, format!("no release {name} in {ns}"))),
                    Some(r) if helm::busy(&r.status) => {
                        return Err(bad(format!("{name} has an operation in progress ({})", r.status)));
                    }
                    Some(r) => {
                        // No version given: stay on the current one, not the newest;
                        // no values: keep the current ones (they replace, so must be complete).
                        if version.is_empty() {
                            version = r.chart_version.clone();
                        }
                        if values.is_none() {
                            values = Some(r.values_yaml());
                        }
                    }
                }
            }
            let change = helm::Change {
                install,
                ns,
                name,
                chart: b.chart.unwrap_or_default(),
                version,
                values: values.unwrap_or_default(),
            };
            change.args().map_err(|e| bad(e.to_string()))?;
            // Parsed on a blocking thread, so a slow text does not hold an async worker.
            let values = change.values.clone();
            tokio::task::spawn_blocking(move || helm::check_values(&values))
                .await
                .map_err(|e| bad(e.to_string()))?
                .map_err(|e| bad(e.to_string()))?;
            if b.preview {
                return Ok(change.command(&kube.context));
            }
            change.run(&kube).await?
        }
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
    Ok(message)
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
