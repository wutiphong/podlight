//! An object's relations on the page: its owner, the pods that use it, and
//! the xray tree from a workload down to its pods and what they reference.

use axum::{
    Json,
    extract::{Query, State},
};
use serde_json::{Value, json};

use super::{ApiResult, S, Target, bad, note_read, ns_param, table_json};
use crate::{explain, relations};

/// Which relations a kind has: `(used_by, xray)`.
pub fn kinds(kind: &str) -> (bool, bool) {
    (relations::has_users(kind), relations::xrayable(kind))
}

/// The controller among the owner references, else the first one.
fn owner(obj: &Value) -> Option<(String, String)> {
    let refs = obj["metadata"]["ownerReferences"].as_array()?;
    let o = refs.iter().find(|r| r["controller"] == true).or(refs.first())?;
    Some((o["kind"].as_str()?.to_string(), o["name"].as_str()?.to_string()))
}

/// Everything the Relations tab shows, in one call.
pub async fn relations(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let (kube, res) = {
        let c = srv.conn.read().await;
        (c.kube.clone(), t.resource(&c.resources)?)
    };
    let name = t.name()?.to_string();
    let ns = ns_param(&t.ns).filter(|_| res.namespaced);
    let (used_by, xray) = kinds(&res.kind);
    if (used_by || xray) && ns.is_none() {
        return Err(bad("relations need a namespace"));
    }
    let n = ns.clone().unwrap_or_default();
    let (obj, users, tree) = tokio::join!(
        kube.get_json(&res, ns.as_deref(), &name),
        async { if used_by { Some(relations::used_by(&kube, &n, &res.kind, &name).await) } else { None } },
        async { if xray { Some(relations::xray(&kube, &n, &res.kind, &name).await) } else { None } },
    );
    let owner = owner(&obj?).map(|(kind, name)| json!({ "kind": kind, "name": name }));
    let err = |e: anyhow::Error| json!({ "error": format!("{e:#}") });
    let items =
        explain::relations(&explain::Cmds { context: &kube.context }, &res, ns.as_deref(), &name, used_by, xray);
    note_read(&kube.context, &format!("relations {} {name}", res.kind), &items);
    Ok(Json(json!({
        "owner": owner,
        "used_by": users.map(|r| r.map(|t| table_json(&t)).unwrap_or_else(err)),
        "xray": tree.map(|r| r.map(|t| json!({ "text": t.replace(relations::ROLLBACK_HINT, "") })).unwrap_or_else(err)),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_controller() {
        let obj = json!({"metadata": {"ownerReferences": [
            {"kind": "Node", "name": "n1"},
            {"kind": "ReplicaSet", "name": "web-1", "controller": true},
        ]}});
        assert_eq!(owner(&obj), Some(("ReplicaSet".into(), "web-1".into())));
        assert_eq!(owner(&json!({"metadata": {}})), None);
        assert_eq!(kinds("ConfigMap"), (true, false));
        assert_eq!(kinds("Deployment"), (false, true));
    }
}
