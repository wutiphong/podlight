//! NetworkPolicies on the page: a pod's Network tab (`/api/netpol`) and the
//! Reach form of the NetworkPolicies list (`/api/reach`).

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Query, State},
};
use serde_json::json;

use super::{ApiError, ApiResult, S, bad, note_read, ns_param};
use crate::{explain, netpol};

fn get(raw: &HashMap<String, String>, k: &str) -> Option<String> {
    raw.get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The pod of `/api/netpol` (none: the namespace's policies), as (namespace, pod).
pub fn netpol_target(raw: &HashMap<String, String>) -> Result<(String, Option<String>), ApiError> {
    let ns = ns_param(&get(raw, "ns")).ok_or_else(|| bad("NetworkPolicies need one namespace"))?;
    Ok((ns, get(raw, "name")))
}

/// The two pods and the port of `/api/reach`: `from` and `to` as `ns/name`
/// or `name` (in `ns`), `port` as `8080`, `53/udp` or a port name.
#[allow(clippy::type_complexity)]
pub fn reach_target(raw: &HashMap<String, String>) -> Result<((String, String), (String, String), String), ApiError> {
    let ns = ns_param(&get(raw, "ns")).unwrap_or_default();
    let pod = |k: &str| -> Result<(String, String), ApiError> {
        let p = get(raw, k).ok_or_else(|| bad(format!("missing {k} (a pod: ns/name or name)")))?;
        let t = netpol::parse_target(&p, &ns);
        if t.0.is_empty() || t.1.is_empty() {
            return Err(bad(format!("{k}: name the pod as ns/name, or pick one namespace")));
        }
        Ok(t)
    };
    let mut port = get(raw, "port").ok_or_else(|| bad("missing port"))?;
    if let Some(proto) = get(raw, "protocol").filter(|_| !port.contains('/')) {
        port = format!("{port}/{proto}");
    }
    netpol::parse_port(&port).map_err(bad)?;
    Ok((pod("from")?, pod("to")?, port))
}

/// A pod's policies (or, without a pod, the namespace's), as text and JSON.
pub async fn netpol(State(srv): S, Query(raw): Query<HashMap<String, String>>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let (ns, pod) = netpol_target(&raw)?;
    let c = explain::Cmds { context: &kube.context };
    let what = pod.as_deref().map(|p| format!("netpol pod/{p}")).unwrap_or_else(|| format!("netpol {ns}"));
    note_read(&kube.context, &what, &netpol::explain(&c, &ns, pod.as_deref()));
    Ok(Json(match pod {
        Some(p) => {
            let r = netpol::run_pod(&kube, &ns, &p).await?;
            json!({ "title": r.title(), "text": r.render(), "report": r })
        }
        None => {
            let r = netpol::run_namespace(&kube, &ns).await?;
            json!({ "title": format!("NetworkPolicies in {ns}"), "text": r.render(), "report": r })
        }
    }))
}

/// Whether one pod may reach another on a port, from the policies.
pub async fn reach(State(srv): S, Query(raw): Query<HashMap<String, String>>) -> ApiResult {
    let kube = srv.conn.read().await.kube.clone();
    let (from, to, port) = reach_target(&raw)?;
    let c = explain::Cmds { context: &kube.context };
    let items = netpol::explain_reach(&c, (&from.0, &from.1), (&to.0, &to.1));
    note_read(&kube.context, &format!("reach {}/{} → {}/{} {port}", from.0, from.1, to.0, to.1), &items);
    let r = netpol::run_reach(&kube, (&from.0, &from.1), (&to.0, &to.1), &port).await?;
    Ok(Json(json!({ "title": r.title(), "text": r.render(), "allowed": r.allowed, "report": r })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn reads_the_queries() {
        let (from, to, port) = reach_target(&raw(&[
            ("ns", "shop"),
            ("from", "web-1"),
            ("to", "ops/api"),
            ("port", "53"),
            ("protocol", "UDP"),
        ]))
        .ok()
        .unwrap();
        assert_eq!(from, ("shop".to_string(), "web-1".to_string()));
        assert_eq!(to, ("ops".to_string(), "api".to_string()));
        assert_eq!(port, "53/UDP");
        for bad_query in [
            raw(&[("ns", "shop"), ("from", "a"), ("to", "b")]),
            raw(&[("ns", "shop"), ("from", "a"), ("port", "80")]),
            raw(&[("ns", "all"), ("from", "a"), ("to", "b"), ("port", "80")]),
            raw(&[("ns", "shop"), ("from", "a"), ("to", "b"), ("port", "99999")]),
        ] {
            assert!(reach_target(&bad_query).is_err(), "{bad_query:?}");
        }
        assert_eq!(
            netpol_target(&raw(&[("ns", "shop"), ("name", "web")])).ok(),
            Some(("shop".into(), Some("web".into())))
        );
        assert_eq!(netpol_target(&raw(&[("ns", "shop")])).ok(), Some(("shop".into(), None)));
        assert!(netpol_target(&raw(&[("ns", "all")])).is_err());
    }
}
