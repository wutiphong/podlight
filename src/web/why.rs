//! The Why tab of a pod or workload: why it is not running (`/api/why`).

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;

use super::{ApiError, ApiResult, S, bad, note_read, ns_param};
use crate::{explain, why};

#[derive(Deserialize, Default)]
pub struct WhyQuery {
    /// `pod`, `deployment`, `statefulset`, `daemonset`, `replicaset` or `job`
    /// (any name kubectl takes for them, or the Kind).
    kind: Option<String>,
    ns: Option<String>,
    name: Option<String>,
}

impl WhyQuery {
    /// From the explain request's parameters.
    pub fn from_raw(raw: &std::collections::HashMap<String, String>) -> Self {
        let get = |k: &str| raw.get(k).cloned().filter(|v| !v.is_empty());
        WhyQuery { kind: get("kind"), ns: get("ns"), name: get("name") }
    }

    pub fn target(&self) -> Result<(why::Kind, String, String), ApiError> {
        let kind = self.kind.as_deref().unwrap_or_default();
        let kind = why::Kind::parse(kind)
            .or_else(|| why::Kind::of(kind))
            .ok_or_else(|| bad(format!("why explains pods and workloads, not {kind:?}")))?;
        let ns = ns_param(&self.ns).ok_or_else(|| bad("missing namespace"))?;
        let name = self.name.clone().filter(|n| !n.is_empty()).ok_or_else(|| bad("missing name"))?;
        Ok((kind, ns, name))
    }
}

/// The findings, the next steps said with the page's buttons.
pub async fn why(State(srv): S, Query(q): Query<WhyQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let (kind, ns, name) = q.target()?;
    let c = explain::Cmds { context: &kube.context };
    note_read(&kube.context, &format!("why {}/{name}", kind.kubectl()), &why::explain(&c, kind, &ns, &name));
    let r = why::run(&kube, kind, &ns, &name).await?;
    let mut out = r.to_json(why::Surface::Web);
    out["title"] = r.title().into();
    out["text"] = r.render(why::Surface::Web).into();
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_query() {
        let q = WhyQuery { kind: Some("Deployment".into()), ns: Some("shop".into()), name: Some("web".into()) };
        assert_eq!(q.target().ok().map(|t| t.0), Some(why::Kind::Deployment));
        let q = WhyQuery { kind: Some("po".into()), ns: Some("shop".into()), name: Some("web".into()) };
        assert_eq!(q.target().ok().map(|t| t.0), Some(why::Kind::Pod));
        for (kind, ns, name) in [("svc", "shop", "web"), ("pod", "all", "web"), ("pod", "shop", "")] {
            let q = WhyQuery { kind: Some(kind.into()), ns: Some(ns.into()), name: Some(name.into()) };
            assert!(q.target().is_err(), "{kind} {ns} {name}");
        }
    }
}
