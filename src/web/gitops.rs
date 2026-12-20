//! Argo CD and Flux on the web page: the list, what one manages, the question
//! before an action, and who manages an object about to be changed.

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, S, bad, find_resource, note_read, ns_param, table_json};
use crate::{explain::Cmds, gitops};

#[derive(Deserialize, Default)]
pub struct Ask {
    #[serde(default)]
    ns: Option<String>,
    #[serde(default)]
    name: String,
    /// `Application`, `Kustomization` or `HelmRelease`.
    #[serde(default)]
    kind: String,
    #[serde(default)]
    verb: String,
    /// The resource of an object about to be changed; empty for a Helm release.
    #[serde(default)]
    res: String,
}

impl Ask {
    fn target(&self) -> Result<(gitops::Kind, String), ApiError> {
        let kind = gitops::Kind::parse(&self.kind).ok_or_else(|| bad(format!("not a GitOps kind: {:?}", self.kind)))?;
        let ns = ns_param(&self.ns).ok_or_else(|| bad("missing namespace"))?;
        if self.name.is_empty() {
            return Err(bad("missing name"));
        }
        Ok((kind, ns))
    }
}

pub async fn list(State(srv): S, Query(a): Query<Ask>) -> ApiResult {
    let kube = srv.current().await.kube;
    let ns = ns_param(&a.ns);
    note_read(&kube.context, "gitops", &gitops::explain_list(&Cmds { context: &kube.context }, ns.as_deref()));
    let (entries, failed) = gitops::entries(&kube, ns.as_deref()).await?;
    let all = ns.as_deref().is_none_or(|n| n.contains(','));
    Ok(Json(json!({ "table": table_json(&gitops::table(entries, all, jiff::Timestamp::now())), "failed": failed })))
}

/// What one manages, and for a HelmRelease the Helm release it installs.
pub async fn managed(State(srv): S, Query(a): Query<Ask>) -> ApiResult {
    let kube = srv.current().await.kube;
    let (kind, ns) = a.target()?;
    let o = gitops::get(&kube, kind, &ns, &a.name).await?;
    let remote = gitops::elsewhere(&kube, kind, &o).await;
    let release = (kind == gitops::Kind::HelmRelease && remote.is_none()).then(|| {
        let (ns, name) = gitops::release_of(&o);
        json!({ "ns": ns, "name": name, "revision": o["status"]["history"][0]["version"] })
    });
    Ok(Json(json!({ "items": gitops::managed(kind, &o), "release": release, "remote": remote })))
}

/// What an action will do, for its confirm; an error when it does not apply now.
pub async fn ask(State(srv): S, Query(a): Query<Ask>) -> ApiResult {
    let kube = srv.current().await.kube;
    let (kind, ns) = a.target()?;
    let verb = gitops::Verb::parse(&a.verb).ok_or_else(|| bad(format!("unknown action {:?}", a.verb)))?;
    let o = gitops::get(&kube, kind, &ns, &a.name).await?;
    gitops::patch(kind, &o, verb, jiff::Timestamp::now()).map_err(|e| bad(e.to_string()))?;
    Ok(Json(json!({ "message": gitops::question(kind, &o, verb) })))
}

/// Who manages an object (or, without `res`, a Helm release), as a text to
/// show before it is changed; `null` when nobody does.
pub async fn manager(State(srv): S, Query(a): Query<Ask>) -> ApiResult {
    let c = srv.current().await;
    let ns = ns_param(&a.ns);
    let note = if a.res.is_empty() {
        gitops::release_note(&c.kube, ns.as_deref().unwrap_or_default(), &a.name).await
    } else {
        let res = find_resource(&c.resources, &a.res).ok_or_else(|| bad(format!("unknown resource {:?}", a.res)))?;
        let ns = ns.filter(|_| res.namespaced);
        if a.verb == "rollback" && res.kind == "ReplicaSet" {
            let note = gitops::rollback_note(&c.kube, &res, ns.as_deref().unwrap_or_default(), &a.name).await;
            return Ok(Json(json!({ "note": note })));
        }
        let target = [(ns.clone(), a.name.clone())];
        let managed = gitops::managed_note(&c.kube, &res, &target);
        if a.verb == "scale" {
            // An autoscaler changes the size back too.
            let space = ns.unwrap_or_default();
            let (scaler, managed) =
                tokio::join!(crate::autoscale::scale_note(&c.kube, &res.kind, &space, &a.name), managed);
            match (scaler, managed) {
                (Some(a), Some(b)) => Some(format!("{b} {a}")),
                (a, b) => a.or(b),
            }
        } else {
            managed.await
        }
    };
    Ok(Json(json!({ "note": note })))
}
