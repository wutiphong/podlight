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
    // `deployments.apps/scale`: the subresource comes after the group, so
    // take it off before splitting the group from the resource.
    let (base, subresource) = match resource.split_once('/') {
        Some((b, s)) => (b, Some(s)),
        None => (resource, None),
    };
    let (plural, group) = match base.split_once('.') {
        Some((r, g)) => (r, Some(g)),
        None => (base, None),
    };
    let joined = subresource.map(|s| format!("{plural}/{s}"));
    let res = joined.as_deref().unwrap_or(plural);
    let has = |list: &Value, x: &str| strs(list).iter().any(|v| v == "*" || v == x);
    let group_ok = match group {
        Some(g) => has(&rule["apiGroups"], g),
        None => rule["apiGroups"].is_array(),
    };
    // `*/scale` grants that subresource of every resource, as the API server reads it.
    let res_ok = has(&rule["resources"], res)
        || subresource.is_some_and(|sub| strs(&rule["resources"]).iter().any(|v| v.strip_prefix("*/") == Some(sub)));
    group_ok && has(&rule["verbs"], verb) && res_ok
}

/// Does binding `b` grant to this subject? ServiceAccounts match on namespace
/// too. The groups the API server puts a subject in count as well: every
/// ServiceAccount is in `system:serviceaccounts`, `system:serviceaccounts:NS`
/// and `system:authenticated`, and a User is in `system:authenticated`, so a
/// binding to one of them grants to it.
fn names_subject(b: &Value, kind: &str, ns: Option<&str>, name: &str) -> bool {
    let sa_ns_group = ns.map(|n| format!("system:serviceaccounts:{n}"));
    let in_group = |group: &str| match kind {
        "ServiceAccount" => {
            matches!(group, "system:serviceaccounts" | "system:authenticated") || sa_ns_group.as_deref() == Some(group)
        }
        "User" => group == "system:authenticated",
        _ => false,
    };
    b["subjects"].as_array().into_iter().flatten().any(|sub| {
        let direct = s(&sub["kind"]) == kind
            && s(&sub["name"]) == name
            && (kind != "ServiceAccount" || sub["namespace"].as_str() == ns);
        direct || (s(&sub["kind"]) == "Group" && in_group(s(&sub["name"])))
    })
}

/// Lists that could not be read (most often forbidden): `(what, why)`.
type Skipped = Vec<(String, String)>;

/// Every binding in scope with its role's rules: (binding, rules), and the
/// lists that could not be read. A user allowed to read RBAC only in their own
/// namespace still gets an answer: a forbidden list is left out and reported,
/// and with `fallback_ns` the namespace's RoleBindings and Roles stand in for
/// the cluster-wide ones. Only when nothing could be read is it an error.
async fn bindings_with_rules(
    kube: &Kube,
    ns: Option<&str>,
    fallback_ns: Option<&str>,
) -> Result<(Vec<(Value, Vec<Value>)>, Skipped)> {
    let in_ns = |kind: &str, ns: Option<&str>| match ns {
        Some(ns) => format!("{RBAC}/namespaces/{ns}/{kind}"),
        None => format!("{RBAC}/{kind}"),
    };
    let (crb_path, cr_path) = (format!("{RBAC}/clusterrolebindings"), format!("{RBAC}/clusterroles"));
    let (rb_path, role_path) = (in_ns("rolebindings", ns), in_ns("roles", ns));
    let (crbs, mut rbs, mut roles, crs) =
        tokio::join!(items(kube, &crb_path), items(kube, &rb_path), items(kube, &role_path), items(kube, &cr_path));
    if ns.is_none()
        && let Some(f) = fallback_ns
    {
        if rbs.is_err() {
            rbs = items(kube, &in_ns("rolebindings", Some(f))).await;
        }
        if roles.is_err() {
            roles = items(kube, &in_ns("roles", Some(f))).await;
        }
    }
    let results = [("ClusterRoleBindings", crbs), ("RoleBindings", rbs), ("Roles", roles), ("ClusterRoles", crs)];
    if let Some(first) = results.iter().find_map(|(_, r)| r.as_ref().err())
        && results.iter().all(|(_, r)| r.is_err())
    {
        return Err(anyhow!("{first:#}"));
    }
    let mut skipped = Skipped::new();
    let [crbs, rbs, roles, crs] = results.map(|(what, r)| {
        r.unwrap_or_else(|e| {
            skipped.push((what.to_string(), format!("{e:#}")));
            Vec::new()
        })
    });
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
    Ok((crbs.iter().chain(&rbs).map(|b| (b.clone(), rules_of(b))).collect(), skipped))
}

/// A row per list that could not be read, so a partial answer says so.
fn skipped_rows(skipped: &Skipped, width: usize) -> Vec<Row> {
    skipped
        .iter()
        .map(|(what, why)| {
            let mut cells = vec![String::new(); width];
            cells[0] = "(not read)".into();
            if width > 1 {
                cells[1] = format!("{what}: {why}");
            }
            Row { name: format!("(not read) {what}"), cells, ..Default::default() }
        })
        .collect()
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
    // A ServiceAccount's own namespace is where to look when the cluster-wide
    // lists are forbidden.
    let (all, skipped) = bindings_with_rules(kube, None, ns.filter(|_| kind == "ServiceAccount")).await?;
    let mut rows = skipped_rows(&skipped, 6);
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
    let (all, skipped) = bindings_with_rules(kube, ns, None).await?;
    let mut rows = Vec::new();
    for (b, rules) in &all {
        let matching: Vec<&Value> = rules.iter().filter(|r| allows(r, verb, resource)).collect();
        if matching.is_empty() {
            continue;
        }
        // A rule limited to named objects (resourceNames) does not grant the
        // verb on every one: show the names, empty = all.
        let names = if matching.iter().any(|r| r["resourceNames"].as_array().is_none_or(|a| a.is_empty())) {
            String::new()
        } else {
            let mut n: Vec<String> = matching.iter().map(|r| join(&r["resourceNames"])).collect();
            n.dedup();
            n.join(",")
        };
        for sub in b["subjects"].as_array().into_iter().flatten() {
            rows.push(Row {
                name: s(&sub["name"]).into(),
                namespace: sub["namespace"].as_str().map(str::to_string),
                cells: vec![
                    s(&sub["kind"]).into(),
                    s(&sub["name"]).into(),
                    s(&sub["namespace"]).into(),
                    scope(b),
                    names.clone(),
                    format!("{}/{}", s(&b["roleRef"]["kind"]), s(&b["roleRef"]["name"])),
                    binding_label(b),
                ],
                ..Default::default()
            });
        }
    }
    rows.sort_by(|a, b| a.cells.cmp(&b.cells));
    let mut out = skipped_rows(&skipped, 7);
    out.extend(rows);
    Ok(TableData {
        columns: columns(&["KIND", "SUBJECT", "NAMESPACE", "SCOPE", "NAMES", "ROLE", "BINDING"]),
        rows: out,
    })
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
        // `*/scale` (the HPA controller's role) grants every resource's scale subresource.
        let scale = json!({"apiGroups": ["*"], "resources": ["*/scale"], "verbs": ["get", "update"]});
        assert!(allows(&scale, "update", "deployments/scale"));
        assert!(!allows(&scale, "update", "deployments"));
        assert!(!allows(&scale, "get", "pods/log"));
        // A group and a subresource together: `deployments.apps/scale`.
        let apps_scale = json!({"apiGroups": ["apps"], "resources": ["deployments/scale"], "verbs": ["update"]});
        assert!(allows(&apps_scale, "update", "deployments.apps/scale"));
        assert!(!allows(&apps_scale, "update", "deployments.apps"));
        let any_deploys = json!({"apiGroups": ["*"], "resources": ["deployments"], "verbs": ["update"]});
        assert!(!allows(&any_deploys, "update", "deployments.apps/scale"));
        assert!(allows(&scale, "update", "deployments.apps/scale"));
        assert!(!allows(&scale, "update", "deployments.extensions/status"));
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
        // Bindings to the groups the API server puts the subject in grant to it too.
        let group = |g: &str| json!({"subjects": [{"kind": "Group", "name": g}]});
        assert!(names_subject(&group("system:serviceaccounts:apps"), "ServiceAccount", Some("apps"), "ci"));
        assert!(!names_subject(&group("system:serviceaccounts:other"), "ServiceAccount", Some("apps"), "ci"));
        assert!(names_subject(&group("system:serviceaccounts"), "ServiceAccount", Some("apps"), "ci"));
        assert!(names_subject(&group("system:authenticated"), "User", None, "jane"));
        assert!(!names_subject(&group("system:serviceaccounts"), "User", None, "jane"));
        assert!(!names_subject(&group("devs"), "Group", None, "ops"));
        assert_eq!(binding_label(&b), "RoleBinding/rb");
    }
}
