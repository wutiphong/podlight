//! Diffs between revisions on the page: a workload's Revisions tab (its
//! revisions and a diff of two), and the Diff buttons of a Helm history.

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, S, bad, note_read, ns_param};
use crate::{explain, k8s, revdiff};

#[derive(Deserialize, Default)]
pub struct DiffQuery {
    /// `deployment`, `statefulset`, `daemonset`, `replicaset` or `helm`.
    kind: Option<String>,
    ns: Option<String>,
    name: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
    /// Helm: `values` or `manifest`.
    part: Option<String>,
}

impl DiffQuery {
    /// From the explain request's parameters (all strings).
    pub fn from_raw(raw: &std::collections::HashMap<String, String>) -> Self {
        let get = |k: &str| raw.get(k).cloned().filter(|v| !v.is_empty());
        let num = |k: &str| get(k).and_then(|v| v.parse().ok());
        DiffQuery {
            kind: get("kind"),
            ns: get("ns"),
            name: get("name"),
            from: num("from"),
            to: num("to"),
            part: get("part"),
        }
    }

    pub fn request(&self) -> Result<revdiff::Request, ApiError> {
        let kind = self.kind.as_deref().unwrap_or_default();
        let kind = revdiff::Kind::parse(kind).ok_or_else(|| bad(format!("no revisions for {kind:?}")))?;
        let ns = ns_param(&self.ns).ok_or_else(|| bad("missing namespace"))?;
        let name = self.name.clone().filter(|n| !n.is_empty()).ok_or_else(|| bad("missing name"))?;
        let part = match (kind, self.part.as_deref().and_then(revdiff::Part::parse)) {
            (revdiff::Kind::Helm, Some(revdiff::Part::Manifest)) => revdiff::Part::Manifest,
            (revdiff::Kind::Helm, _) => revdiff::Part::Values,
            _ => revdiff::Part::Template,
        };
        Ok(revdiff::Request { kind, ns, name, from: self.from, to: self.to, part, other: None })
    }
}

fn diff_json(d: &revdiff::Diff) -> Value {
    json!({ "title": d.title, "text": d.text, "from": d.from, "to": d.to, "changed": d.changed })
}

/// A diff of two revisions; for a Deployment, StatefulSet or DaemonSet also
/// its revisions, so the tab lists them even when there is nothing to compare.
pub async fn diff(State(srv): S, Query(q): Query<DiffQuery>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let req = q.request()?;
    let c = explain::Cmds { context: &kube.context };
    note_read(&kube.context, &format!("diff {}/{}", req.kind.short(), req.name), &revdiff::explain(&c, &req));
    if !matches!(req.kind, revdiff::Kind::Deployment | revdiff::Kind::StatefulSet | revdiff::Kind::DaemonSet) {
        let d = revdiff::diff(&kube, &req).await?;
        return Ok(Json(json!({ "diff": diff_json(&d) })));
    }
    let h = revdiff::history(&kube, req.kind, &req.ns, &req.name).await?;
    let revisions: Vec<Value> = h
        .revisions
        .iter()
        .rev()
        .map(|r| {
            json!({
                "number": r.number,
                "object": r.object,
                "age": r.created.map(k8s::age_string).unwrap_or_default(),
                "cause": r.cause,
                "images": r.images.join(", "),
                "current": r.number == h.current,
            })
        })
        .collect();
    let (diff, error) = match revdiff::workload_diff(&c, &h, req.from, req.to) {
        Ok(d) => (diff_json(&d), Value::Null),
        Err(e) => (Value::Null, json!(e)),
    };
    Ok(Json(json!({ "revisions": revisions, "current": h.current, "diff": diff, "error": error })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_query() {
        let q = DiffQuery {
            kind: Some("helm".into()),
            ns: Some("shop".into()),
            name: Some("web".into()),
            part: Some("manifest".into()),
            from: Some(1),
            ..Default::default()
        };
        let r = q.request().ok().expect("valid");
        assert_eq!((r.kind, r.part, r.from, r.to), (revdiff::Kind::Helm, revdiff::Part::Manifest, Some(1), None));
        let q = DiffQuery {
            kind: Some("deployment".into()),
            ns: Some("shop".into()),
            name: Some("web".into()),
            ..Default::default()
        };
        assert_eq!(q.request().ok().expect("valid").part, revdiff::Part::Template);
        let q = DiffQuery {
            kind: Some("pods".into()),
            ns: Some("shop".into()),
            name: Some("web".into()),
            ..Default::default()
        };
        assert!(q.request().is_err());
        let q = DiffQuery {
            kind: Some("deployment".into()),
            ns: Some("all".into()),
            name: Some("web".into()),
            ..Default::default()
        };
        assert!(q.request().is_err());
    }
}
