//! RBAC on the page: a role's rules, a binding's role and subjects, what a
//! subject is granted (its policies), and who may do something (who-can).

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::json;

use super::{ApiResult, S, bad, note_read, ns_param, table_json};
use crate::{
    explain::{self, Cmds},
    rbac,
};

#[derive(Deserialize)]
pub struct RbacQuery {
    /// `rules`, `binding`, `policies` or `who-can`.
    view: String,
    kind: Option<String>,
    ns: Option<String>,
    name: Option<String>,
    verb: Option<String>,
    resource: Option<String>,
}

impl RbacQuery {
    pub fn query(&self) -> Result<rbac::Query, super::ApiError> {
        let kind = || self.kind.clone().filter(|k| !k.is_empty()).ok_or_else(|| bad("missing kind"));
        let name = || self.name.clone().filter(|n| !n.is_empty()).ok_or_else(|| bad("missing name"));
        let ns = ns_param(&self.ns);
        Ok(match self.view.as_str() {
            "rules" => {
                let kind = kind()?;
                if !matches!(kind.as_str(), "Role" | "ClusterRole") {
                    return Err(bad("rules are for a Role or ClusterRole"));
                }
                rbac::Query::Rules { ns: ns.filter(|_| kind == "Role"), kind, name: name()? }
            }
            "binding" => {
                let kind = kind()?;
                if !matches!(kind.as_str(), "RoleBinding" | "ClusterRoleBinding") {
                    return Err(bad("subjects are for a RoleBinding or ClusterRoleBinding"));
                }
                rbac::Query::Binding { ns: ns.filter(|_| kind == "RoleBinding"), kind, name: name()? }
            }
            "policies" => {
                let kind = kind()?;
                if !matches!(kind.as_str(), "ServiceAccount" | "User" | "Group") {
                    return Err(bad("policies are for a ServiceAccount, User or Group"));
                }
                rbac::Query::Policies { ns: ns.filter(|_| kind == "ServiceAccount"), kind, name: name()? }
            }
            "who-can" => {
                let verb = self.verb.clone().filter(|v| !v.trim().is_empty()).ok_or_else(|| bad("missing verb"))?;
                let resource =
                    self.resource.clone().filter(|r| !r.trim().is_empty()).ok_or_else(|| bad("missing resource"))?;
                rbac::Query::WhoCan { verb: verb.trim().into(), resource: resource.trim().into(), ns }
            }
            other => return Err(bad(format!("unknown RBAC view {other:?}"))),
        })
    }
}

pub fn explain(c: &Cmds, q: &RbacQuery) -> Result<(String, Vec<explain::Item>), super::ApiError> {
    let q = q.query()?;
    Ok((q.title(), explain::rbac(c, &q)))
}

pub async fn table(State(srv): S, Query(q): Query<RbacQuery>) -> ApiResult {
    let q = q.query()?;
    let kube = srv.conn.read().await.kube.clone();
    let t = rbac::run(&kube, &q).await?;
    note_read(&kube.context, &q.title(), &explain::rbac(&Cmds { context: &kube.context }, &q));
    Ok(Json(json!({ "title": q.title(), "table": table_json(&t) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(view: &str, kind: &str, ns: &str) -> RbacQuery {
        RbacQuery {
            view: view.into(),
            kind: Some(kind.into()),
            ns: Some(ns.into()),
            name: Some("x".into()),
            verb: Some("get".into()),
            resource: Some("pods".into()),
        }
    }

    #[test]
    fn builds_queries() {
        assert_eq!(
            q("rules", "ClusterRole", "a").query().ok(),
            Some(rbac::Query::Rules { kind: "ClusterRole".into(), ns: None, name: "x".into() })
        );
        assert_eq!(
            q("policies", "ServiceAccount", "a").query().ok(),
            Some(rbac::Query::Policies { kind: "ServiceAccount".into(), ns: Some("a".into()), name: "x".into() })
        );
        assert!(q("rules", "Pod", "a").query().is_err());
        assert_eq!(
            q("who-can", "", "all").query().ok(),
            Some(rbac::Query::WhoCan { verb: "get".into(), resource: "pods".into(), ns: None })
        );
    }
}
