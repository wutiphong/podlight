//! RBAC: the rules of a role, the subjects of a binding, what a subject may do
//! (its policies), and who may do something (who-can).

use anyhow::{Result, anyhow};
use serde_json::Value;

use crate::k8s::{Column, Kube, Row, TableData, url_escape};

const RBAC: &str = "/apis/rbac.authorization.k8s.io/v1";

/// What an RBAC view shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Query {
    /// The rules of a Role or ClusterRole.
    Rules { kind: String, ns: Option<String>, name: String },
    /// The role and subjects of a RoleBinding or ClusterRoleBinding.
    Binding { kind: String, ns: Option<String>, name: String },
    /// Everything a ServiceAccount, User or Group is granted, binding by binding.
    Policies { kind: String, ns: Option<String>, name: String },
    /// Subjects allowed `verb` on `resource`, cluster-wide or in `ns`.
    WhoCan { verb: String, resource: String, ns: Option<String> },
}

impl Query {
    pub fn title(&self) -> String {
        match self {
            Query::Rules { kind, ns, name } | Query::Binding { kind, ns, name } => match ns {
                Some(ns) => format!("{kind}({ns}/{name})"),
                None => format!("{kind}({name})"),
            },
            Query::Policies { kind, ns, name } => match ns {
                Some(ns) => format!("Policies({kind} {ns}/{name})"),
                None => format!("Policies({kind} {name})"),
            },
            Query::WhoCan { verb, resource, ns } => {
                format!("WhoCan({verb} {resource} in {})", ns.as_deref().unwrap_or("all namespaces"))
            }
        }
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect()
}

fn join(v: &Value) -> String {
    let l = strs(v);
    if l.is_empty() { String::new() } else { l.join(",") }
}

fn columns(names: &[&str]) -> Vec<Column> {
    names.iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect()
}

async fn get(kube: &Kube, path: &str) -> Result<Value> {
    let req = http::Request::get(path).body(Vec::new())?;
    Ok(serde_json::from_str(&kube.client.request_text(req).await?)?)
}

async fn items(kube: &Kube, path: &str) -> Result<Vec<Value>> {
    Ok(get(kube, path).await?["items"].as_array().cloned().unwrap_or_default())
}

fn role_path(kind: &str, ns: Option<&str>, name: &str) -> String {
    let (ns, name) = (ns.map(url_escape), url_escape(name));
    match (kind, ns.as_deref()) {
        ("Role", Some(ns)) => format!("{RBAC}/namespaces/{ns}/roles/{name}"),
        _ => format!("{RBAC}/clusterroles/{name}"),
    }
}

pub async fn run(kube: &Kube, q: &Query) -> Result<TableData> {
    match q {
        Query::Rules { kind, ns, name } => Ok(rules_table(&get(kube, &role_path(kind, ns.as_deref(), name)).await?)),
        Query::Binding { kind, ns, name } => {
            let (ns, name) = (ns.as_deref().map(url_escape), url_escape(name));
            let path = match (kind.as_str(), ns) {
                ("RoleBinding", Some(ns)) => format!("{RBAC}/namespaces/{ns}/rolebindings/{name}"),
                _ => format!("{RBAC}/clusterrolebindings/{name}"),
            };
            Ok(binding_table(&get(kube, &path).await?))
        }
        Query::Policies { kind, ns, name } => policies(kube, kind, ns.as_deref(), name).await,
        Query::WhoCan { verb, resource, ns } => who_can(kube, verb, resource, ns.as_deref()).await,
    }
}

/// One row per rule: API GROUPS, RESOURCES, NAMES, VERBS.
pub fn rules_table(role: &Value) -> TableData {
    let rows = role["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, r)| {
            let groups = strs(&r["apiGroups"]).into_iter().map(|g| if g.is_empty() { "core".into() } else { g });
            let resources =
                if r["nonResourceURLs"].is_array() { join(&r["nonResourceURLs"]) } else { join(&r["resources"]) };
            Row {
                name: i.to_string(),
                cells: vec![
                    groups.collect::<Vec<_>>().join(","),
                    resources,
                    join(&r["resourceNames"]),
                    join(&r["verbs"]),
                ],
                ..Default::default()
            }
        })
        .collect();
    TableData { columns: columns(&["API GROUPS", "RESOURCES", "NAMES", "VERBS"]), rows }
}

/// The role a binding grants, then each subject.
pub fn binding_table(b: &Value) -> TableData {
    let role = &b["roleRef"];
    let mut rows = vec![Row {
        name: s(&role["name"]).into(),
        cells: vec!["role".into(), s(&role["kind"]).into(), s(&role["name"]).into(), String::new()],
        namespace: b["metadata"]["namespace"].as_str().map(str::to_string),
        ..Default::default()
    }];
    for sub in b["subjects"].as_array().into_iter().flatten() {
        rows.push(Row {
            name: s(&sub["name"]).into(),
            namespace: sub["namespace"].as_str().map(str::to_string),
            cells: vec!["subject".into(), s(&sub["kind"]).into(), s(&sub["name"]).into(), s(&sub["namespace"]).into()],
            ..Default::default()
        });
    }
    TableData { columns: columns(&["", "KIND", "NAME", "NAMESPACE"]), rows }
}

/// Does `rule` allow `verb` on `resource` (`pods`, `pods/log`, `deployments.apps`)?
pub fn allows(rule: &Value, verb: &str, resource: &str) -> bool {
    let (res, group) = match resource.split_once('.') {
        Some((r, g)) => (r, Some(g)),
        None => (resource, None),
    };
    let has = |list: &Value, x: &str| strs(list).iter().any(|v| v == "*" || v == x);
    let group_ok = match group {
        Some(g) => has(&rule["apiGroups"], g),
        None => rule["apiGroups"].is_array(),
    };
    group_ok && has(&rule["verbs"], verb) && has(&rule["resources"], res)
}

/// Does binding `b` name this subject? ServiceAccounts match on namespace too.
fn names_subject(b: &Value, kind: &str, ns: Option<&str>, name: &str) -> bool {
    b["subjects"].as_array().into_iter().flatten().any(|sub| {
        s(&sub["kind"]) == kind
            && s(&sub["name"]) == name
            && (kind != "ServiceAccount" || sub["namespace"].as_str() == ns)
    })
}

/// Every binding in scope with its role's rules: (binding, rules).
async fn bindings_with_rules(kube: &Kube, ns: Option<&str>) -> Result<Vec<(Value, Vec<Value>)>> {
    let crb_path = format!("{RBAC}/clusterrolebindings");
    let rb_path = match ns {
        Some(ns) => format!("{RBAC}/namespaces/{ns}/rolebindings"),
        None => format!("{RBAC}/rolebindings"),
    };
    let role_path = match ns {
        Some(ns) => format!("{RBAC}/namespaces/{ns}/roles"),
        None => format!("{RBAC}/roles"),
    };
    let cr_path = format!("{RBAC}/clusterroles");
    let (crbs, rbs, roles, crs) =
        tokio::join!(items(kube, &crb_path), items(kube, &rb_path), items(kube, &role_path), items(kube, &cr_path));
    let (crbs, rbs, roles, crs) = (crbs?, rbs?, roles?, crs?);
    let rules_of = |b: &Value| -> Vec<Value> {
        let r = &b["roleRef"];
        let found = match s(&r["kind"]) {
            "Role" => roles.iter().find(|x| {
                x["metadata"]["name"] == r["name"] && x["metadata"]["namespace"] == b["metadata"]["namespace"]
            }),
            _ => crs.iter().find(|x| x["metadata"]["name"] == r["name"]),
        };
        found.and_then(|x| x["rules"].as_array().cloned()).unwrap_or_default()
    };
    Ok(crbs.iter().chain(&rbs).map(|b| (b.clone(), rules_of(b))).collect())
}

fn binding_label(b: &Value) -> String {
    let kind = if b["metadata"]["namespace"].is_string() { "RoleBinding" } else { "ClusterRoleBinding" };
    format!("{kind}/{}", s(&b["metadata"]["name"]))
}

fn scope(b: &Value) -> String {
    b["metadata"]["namespace"].as_str().map(str::to_string).unwrap_or_else(|| "cluster".into())
}

/// Rules granted to a subject, one row per rule, with the binding and role they come from.
async fn policies(kube: &Kube, kind: &str, ns: Option<&str>, name: &str) -> Result<TableData> {
    let all = bindings_with_rules(kube, None).await?;
    let mut rows = Vec::new();
    for (b, rules) in all.iter().filter(|(b, _)| names_subject(b, kind, ns, name)) {
        let role = format!("{}/{}", s(&b["roleRef"]["kind"]), s(&b["roleRef"]["name"]));
        for r in rules {
            let resources =
                if r["nonResourceURLs"].is_array() { join(&r["nonResourceURLs"]) } else { join(&r["resources"]) };
            rows.push(Row {
                name: s(&b["metadata"]["name"]).into(),
                namespace: b["metadata"]["namespace"].as_str().map(str::to_string),
                cells: vec![
                    scope(b),
                    resources,
                    join(&r["resourceNames"]),
                    join(&r["verbs"]),
                    role.clone(),
                    binding_label(b),
                ],
                ..Default::default()
            });
        }
    }
    Ok(TableData { columns: columns(&["SCOPE", "RESOURCES", "NAMES", "VERBS", "ROLE", "BINDING"]), rows })
}

/// Subjects whose bindings allow `verb` on `resource`.
async fn who_can(kube: &Kube, verb: &str, resource: &str, ns: Option<&str>) -> Result<TableData> {
    if verb.is_empty() || resource.is_empty() {
        return Err(anyhow!("usage: :who-can VERB RESOURCE [namespace|all]"));
    }
    let all = bindings_with_rules(kube, ns).await?;
    let mut rows = Vec::new();
    for (b, rules) in &all {
        if !rules.iter().any(|r| allows(r, verb, resource)) {
            continue;
        }
        for sub in b["subjects"].as_array().into_iter().flatten() {
            rows.push(Row {
                name: s(&sub["name"]).into(),
                namespace: sub["namespace"].as_str().map(str::to_string),
                cells: vec![
                    s(&sub["kind"]).into(),
                    s(&sub["name"]).into(),
                    s(&sub["namespace"]).into(),
                    scope(b),
                    format!("{}/{}", s(&b["roleRef"]["kind"]), s(&b["roleRef"]["name"])),
                    binding_label(b),
                ],
                ..Default::default()
            });
        }
    }
    rows.sort_by(|a, b| a.cells.cmp(&b.cells));
    Ok(TableData { columns: columns(&["KIND", "SUBJECT", "NAMESPACE", "SCOPE", "ROLE", "BINDING"]), rows })
}

/// `Kind/name` in a cell, split.
pub fn split_ref(cell: &str) -> Option<(String, String)> {
    let (k, n) = cell.split_once('/')?;
    Some((k.to_string(), n.to_string()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn matches_rules() {
        let pods = json!({"apiGroups": [""], "resources": ["pods", "pods/log"], "verbs": ["get", "list"]});
        assert!(allows(&pods, "get", "pods"));
        assert!(allows(&pods, "get", "pods/log"));
        assert!(!allows(&pods, "delete", "pods"));
        assert!(!allows(&pods, "get", "deployments.apps"));
        let admin = json!({"apiGroups": ["*"], "resources": ["*"], "verbs": ["*"]});
        assert!(allows(&admin, "delete", "deployments.apps"));
        let apps = json!({"apiGroups": ["apps"], "resources": ["deployments"], "verbs": ["patch"]});
        assert!(allows(&apps, "patch", "deployments.apps"));
        assert!(allows(&apps, "patch", "deployments"));
        assert!(!allows(&apps, "patch", "deployments.extensions"));
    }

    #[test]
    fn tables_for_roles_and_bindings() {
        let role = json!({"rules": [{"apiGroups": ["", "apps"], "resources": ["pods"], "verbs": ["get"]}]});
        assert_eq!(rules_table(&role).rows[0].cells, ["core,apps", "pods", "", "get"]);
        let b = json!({
            "metadata": {"name": "rb", "namespace": "apps"},
            "roleRef": {"kind": "ClusterRole", "name": "view"},
            "subjects": [{"kind": "ServiceAccount", "name": "ci", "namespace": "apps"}]
        });
        let t = binding_table(&b);
        assert_eq!(t.rows[0].cells, ["role", "ClusterRole", "view", ""]);
        assert_eq!(t.rows[1].cells, ["subject", "ServiceAccount", "ci", "apps"]);
        assert!(names_subject(&b, "ServiceAccount", Some("apps"), "ci"));
        assert!(!names_subject(&b, "ServiceAccount", Some("other"), "ci"));
        assert_eq!(binding_label(&b), "RoleBinding/rb");
    }
}
