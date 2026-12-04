//! How objects relate: which pods use a config object, and an xray tree from
//! a workload down to its pods, containers and the objects they reference.

use anyhow::Result;
use serde_json::Value;

use crate::k8s::{Column, Kube, Row, TableData};

/// GET a collection and return its items.
async fn list_json(kube: &Kube, path: String) -> Result<Vec<Value>> {
    let req = http::Request::get(path).body(Vec::new())?;
    let text = kube.client.request_text(req).await?;
    let v: Value = serde_json::from_str(&text)?;
    Ok(v["items"].as_array().cloned().unwrap_or_default())
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn name(o: &Value) -> &str {
    s(&o["metadata"]["name"])
}

fn uid(o: &Value) -> &str {
    s(&o["metadata"]["uid"])
}

fn owned_by(o: &Value, owner_uid: &str) -> bool {
    o["metadata"]["ownerReferences"].as_array().into_iter().flatten().any(|r| s(&r["uid"]) == owner_uid)
}

fn containers(spec: &Value) -> impl Iterator<Item = &Value> {
    ["initContainers", "containers"].into_iter().flat_map(move |k| spec[k].as_array().into_iter().flatten())
}

/// The objects of `kind` a pod spec references, with how: `(name, how)`.
pub fn pod_refs(spec: &Value, kind: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut add = |n: &Value, how: String| {
        if let Some(n) = n.as_str() {
            out.push((n.to_string(), how));
        }
    };
    for v in spec["volumes"].as_array().into_iter().flatten() {
        let vol = s(&v["name"]);
        match kind {
            "ConfigMap" => add(&v["configMap"]["name"], format!("volume {vol}")),
            "Secret" => add(&v["secret"]["secretName"], format!("volume {vol}")),
            "PersistentVolumeClaim" => add(&v["persistentVolumeClaim"]["claimName"], format!("volume {vol}")),
            _ => {}
        }
        for src in v["projected"]["sources"].as_array().into_iter().flatten() {
            match kind {
                "ConfigMap" => add(&src["configMap"]["name"], format!("volume {vol}")),
                "Secret" => add(&src["secret"]["name"], format!("volume {vol}")),
                _ => {}
            }
        }
    }
    for c in containers(spec) {
        let cn = s(&c["name"]);
        for e in c["env"].as_array().into_iter().flatten() {
            let var = s(&e["name"]);
            match kind {
                "ConfigMap" => add(&e["valueFrom"]["configMapKeyRef"]["name"], format!("env {var} in {cn}")),
                "Secret" => add(&e["valueFrom"]["secretKeyRef"]["name"], format!("env {var} in {cn}")),
                _ => {}
            }
        }
        for e in c["envFrom"].as_array().into_iter().flatten() {
            match kind {
                "ConfigMap" => add(&e["configMapRef"]["name"], format!("envFrom in {cn}")),
                "Secret" => add(&e["secretRef"]["name"], format!("envFrom in {cn}")),
                _ => {}
            }
        }
    }
    match kind {
        "Secret" => {
            for p in spec["imagePullSecrets"].as_array().into_iter().flatten() {
                add(&p["name"], "imagePullSecret".into());
            }
        }
        "ServiceAccount" => {
            let sa = spec["serviceAccountName"].as_str().unwrap_or("default");
            out.push((sa.to_string(), "service account".into()));
        }
        _ => {}
    }
    out
}

/// Kinds `used_by` understands.
pub fn has_users(kind: &str) -> bool {
    matches!(kind, "ConfigMap" | "Secret" | "PersistentVolumeClaim" | "ServiceAccount")
}

/// Pods that use `kind/name`, as a table of NAME, STATUS, HOW.
pub async fn used_by(kube: &Kube, ns: &str, kind: &str, target: &str) -> Result<TableData> {
    let pods = list_json(kube, format!("/api/v1/namespaces/{ns}/pods")).await?;
    let rows = pods
        .iter()
        .filter_map(|p| {
            let hows: Vec<String> =
                pod_refs(&p["spec"], kind).into_iter().filter(|(n, _)| n == target).map(|(_, how)| how).collect();
            (!hows.is_empty()).then(|| Row {
                name: name(p).to_string(),
                namespace: Some(ns.to_string()),
                cells: vec![name(p).to_string(), s(&p["status"]["phase"]).to_string(), hows.join(", ")],
                ..Default::default()
            })
        })
        .collect();
    let columns = ["NAME", "STATUS", "USES IT AS"].map(|n| Column { name: n.into(), priority: 0 }).to_vec();
    Ok(TableData { columns, rows })
}

/// A line of the xray tree and what hangs below it.
struct Node {
    label: String,
    children: Vec<Node>,
}

impl Node {
    fn leaf(label: impl Into<String>) -> Self {
        Node { label: label.into(), children: Vec::new() }
    }

    fn render(&self, out: &mut Vec<String>, prefix: &str, last: bool, root: bool) {
        if root {
            out.push(self.label.clone());
        } else {
            out.push(format!("{prefix}{}{}", if last { "└─ " } else { "├─ " }, self.label));
        }
        let child_prefix = if root { String::new() } else { format!("{prefix}{}", if last { "   " } else { "│  " }) };
        for (i, c) in self.children.iter().enumerate() {
            c.render(out, &child_prefix, i + 1 == self.children.len(), false);
        }
    }
}

fn pod_node(p: &Value) -> Node {
    let statuses = p["status"]["containerStatuses"].as_array().cloned().unwrap_or_default();
    let ready = statuses.iter().filter(|c| c["ready"].as_bool() == Some(true)).count();
    let restarts: i64 = statuses.iter().filter_map(|c| c["restartCount"].as_i64()).sum();
    let mut label = format!("Pod {} ({}, {ready}/{} ready", name(p), s(&p["status"]["phase"]), statuses.len());
    if restarts > 0 {
        label.push_str(&format!(", {restarts} restarts"));
    }
    label.push(')');
    let mut children: Vec<Node> = containers(&p["spec"])
        .map(|c| {
            let st = statuses.iter().find(|x| x["name"] == c["name"]);
            let state = match st.map(|x| &x["state"]) {
                Some(state) if state["running"].is_object() => "running".to_string(),
                Some(state) if state["waiting"].is_object() => s(&state["waiting"]["reason"]).to_string(),
                Some(state) if state["terminated"].is_object() => s(&state["terminated"]["reason"]).to_string(),
                _ => "init".into(),
            };
            Node::leaf(format!("Container {} {} ({state})", s(&c["name"]), s(&c["image"])))
        })
        .collect();
    for kind in ["ConfigMap", "Secret", "PersistentVolumeClaim"] {
        // Every pod mounts kube-root-ca.crt through its token volume: noise here.
        let mut names: Vec<String> =
            pod_refs(&p["spec"], kind).into_iter().map(|(n, _)| n).filter(|n| n != "kube-root-ca.crt").collect();
        names.sort();
        names.dedup();
        children.extend(names.into_iter().map(|n| Node::leaf(format!("{kind} {n}"))));
    }
    let sa = p["spec"]["serviceAccountName"].as_str().unwrap_or("default");
    if sa != "default" {
        children.push(Node::leaf(format!("ServiceAccount {sa}")));
    }
    Node { label, children }
}

/// Does a service's selector pick a pod with these labels?
fn selects(svc: &Value, labels: &Value) -> bool {
    match svc["spec"]["selector"].as_object() {
        Some(sel) if !sel.is_empty() => sel.iter().all(|(k, v)| labels[k] == *v),
        _ => false,
    }
}

/// Services selecting any of `pods`, with the ingresses routing to each.
fn exposure(pods: &[&Value], services: &[Value], ingresses: &[Value]) -> Vec<Node> {
    services
        .iter()
        .filter(|svc| pods.iter().any(|p| selects(svc, &p["metadata"]["labels"])))
        .map(|svc| {
            let sn = name(svc);
            let children = ingresses
                .iter()
                .filter(|ing| ingress_backends(ing).iter().any(|b| b == sn))
                .map(|ing| Node::leaf(format!("Ingress {}", name(ing))))
                .collect();
            Node {
                label: format!("Service {sn} ({} {})", s(&svc["spec"]["type"]), s(&svc["spec"]["clusterIP"])),
                children,
            }
        })
        .collect()
}

fn ingress_backends(ing: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut add = |b: &Value| {
        if let Some(n) = b["service"]["name"].as_str() {
            out.push(n.to_string());
        }
    };
    add(&ing["spec"]["defaultBackend"]);
    for r in ing["spec"]["rules"].as_array().into_iter().flatten() {
        for p in r["http"]["paths"].as_array().into_iter().flatten() {
            add(&p["backend"]);
        }
    }
    out
}

/// The terminal UI's key hint in the xray tree; the web UI drops it.
pub const ROLLBACK_HINT: &str = " (u on a ReplicaSet rolls back)";

/// Kinds `xray` can start from.
pub fn xrayable(kind: &str) -> bool {
    matches!(kind, "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" | "CronJob" | "Service" | "Pod")
}

/// A dependency tree for `kind/name` in `ns`, as text.
pub async fn xray(kube: &Kube, ns: &str, kind: &str, target: &str) -> Result<String> {
    let p = |path: &str| format!("/api/v1/namespaces/{ns}/{path}");
    let a = |group: &str, path: &str| format!("/apis/{group}/namespaces/{ns}/{path}");
    let (pods, rss, deps, stss, dss, jobs, cjs, svcs, ings) = tokio::join!(
        list_json(kube, p("pods")),
        list_json(kube, a("apps/v1", "replicasets")),
        list_json(kube, a("apps/v1", "deployments")),
        list_json(kube, a("apps/v1", "statefulsets")),
        list_json(kube, a("apps/v1", "daemonsets")),
        list_json(kube, a("batch/v1", "jobs")),
        list_json(kube, a("batch/v1", "cronjobs")),
        list_json(kube, p("services")),
        list_json(kube, a("networking.k8s.io/v1", "ingresses")),
    );
    let pods = pods?;
    // Everything but pods is optional: missing permissions just prune the tree.
    let [rss, deps, stss, dss, jobs, cjs, svcs, ings] =
        [rss, deps, stss, dss, jobs, cjs, svcs, ings].map(|r| r.unwrap_or_default());

    let find = |list: &[Value]| list.iter().find(|o| name(o) == target).cloned();
    let pods_of = |owner: &Value| -> Vec<&Value> { pods.iter().filter(|p| owned_by(p, uid(owner))).collect() };
    let pod_nodes = |ps: &[&Value]| ps.iter().map(|p| pod_node(p)).collect::<Vec<_>>();

    let (root, root_pods): (Node, Vec<&Value>) = match kind {
        "Deployment" => {
            let d = find(&deps).ok_or_else(|| anyhow::anyhow!("Deployment {target} not found"))?;
            let mut all = Vec::new();
            let mut owned: Vec<&Value> = rss.iter().filter(|r| owned_by(r, uid(&d))).collect();
            let rev = |r: &Value| -> i64 {
                s(&r["metadata"]["annotations"]["deployment.kubernetes.io/revision"]).parse().unwrap_or(0)
            };
            owned.sort_by_key(|r| std::cmp::Reverse(rev(r)));
            let mut children = Vec::new();
            let mut old = 0;
            for r in owned {
                let ps = pods_of(r);
                if ps.is_empty() && r["spec"]["replicas"].as_i64().unwrap_or(0) == 0 {
                    old += 1;
                    continue;
                }
                children.push(Node {
                    label: format!("ReplicaSet {} (revision {})", name(r), rev(r)),
                    children: pod_nodes(&ps),
                });
                all.extend(ps);
            }
            if old > 0 {
                children.push(Node::leaf(format!("{old} older ReplicaSets scaled to 0{ROLLBACK_HINT}")));
            }
            let st = &d["status"];
            let label = format!(
                "Deployment {target} ({}/{} ready)",
                st["readyReplicas"].as_i64().unwrap_or(0),
                d["spec"]["replicas"].as_i64().unwrap_or(1)
            );
            (Node { label, children }, all)
        }
        "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" => {
            let list = match kind {
                "StatefulSet" => &stss,
                "DaemonSet" => &dss,
                "ReplicaSet" => &rss,
                _ => &jobs,
            };
            let o = find(list).ok_or_else(|| anyhow::anyhow!("{kind} {target} not found"))?;
            let ps = pods_of(&o);
            (Node { label: format!("{kind} {target}"), children: pod_nodes(&ps) }, ps)
        }
        "CronJob" => {
            let cj = find(&cjs).ok_or_else(|| anyhow::anyhow!("CronJob {target} not found"))?;
            let mut all = Vec::new();
            let mut children = Vec::new();
            for j in jobs.iter().filter(|j| owned_by(j, uid(&cj))) {
                let ps = pods_of(j);
                let done = if j["status"]["succeeded"].as_i64().unwrap_or(0) > 0 { "succeeded" } else { "not done" };
                children.push(Node { label: format!("Job {} ({done})", name(j)), children: pod_nodes(&ps) });
                all.extend(ps);
            }
            let label = format!("CronJob {target} ({})", s(&cj["spec"]["schedule"]));
            (Node { label, children }, all)
        }
        "Service" => {
            let svc = find(&svcs).ok_or_else(|| anyhow::anyhow!("Service {target} not found"))?;
            let ps: Vec<&Value> = pods.iter().filter(|p| selects(&svc, &p["metadata"]["labels"])).collect();
            let mut children: Vec<Node> = ings
                .iter()
                .filter(|ing| ingress_backends(ing).iter().any(|b| b == target))
                .map(|ing| Node::leaf(format!("Ingress {}", name(ing))))
                .collect();
            children.extend(pod_nodes(&ps));
            if ps.is_empty() {
                children.push(Node::leaf("no pods match the selector"));
            }
            let label = format!("Service {target} ({} {})", s(&svc["spec"]["type"]), s(&svc["spec"]["clusterIP"]));
            return Ok(render(&Node { label, children }));
        }
        _ => {
            let pod = find(&pods).ok_or_else(|| anyhow::anyhow!("Pod {target} not found"))?;
            let node = pod_node(&pod);
            let mut root = Node { label: node.label, children: node.children };
            let refs = [&pod];
            root.children.extend(exposure(&refs, &svcs, &ings));
            return Ok(render(&root));
        }
    };
    let mut root = root;
    if root.children.is_empty() {
        root.children.push(Node::leaf("no pods"));
    }
    root.children.extend(exposure(&root_pods, &svcs, &ings));
    Ok(render(&root))
}

fn render(root: &Node) -> String {
    let mut out = Vec::new();
    root.render(&mut out, "", true, true);
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_pod_references() {
        let spec = serde_json::json!({
            "serviceAccountName": "builder",
            "imagePullSecrets": [{"name": "regcred"}],
            "volumes": [
                {"name": "cfg", "configMap": {"name": "app-config"}},
                {"name": "data", "persistentVolumeClaim": {"claimName": "data-0"}},
                {"name": "all", "projected": {"sources": [{"secret": {"name": "tls"}}]}}
            ],
            "containers": [{
                "name": "app",
                "env": [{"name": "PASSWORD", "valueFrom": {"secretKeyRef": {"name": "db", "key": "pw"}}}],
                "envFrom": [{"configMapRef": {"name": "app-env"}}]
            }]
        });
        let names = |kind| pod_refs(&spec, kind).into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(names("ConfigMap"), ["app-config", "app-env"]);
        assert_eq!(names("Secret"), ["tls", "db", "regcred"]);
        assert_eq!(names("PersistentVolumeClaim"), ["data-0"]);
        assert_eq!(names("ServiceAccount"), ["builder"]);
        assert_eq!(pod_refs(&spec, "Secret")[1].1, "env PASSWORD in app");
    }

    #[test]
    fn renders_tree() {
        let tree = Node {
            label: "Deployment web".into(),
            children: vec![
                Node { label: "ReplicaSet web-1".into(), children: vec![Node::leaf("Pod a"), Node::leaf("Pod b")] },
                Node::leaf("Service web"),
            ],
        };
        assert_eq!(render(&tree), "Deployment web\n├─ ReplicaSet web-1\n│  ├─ Pod a\n│  └─ Pod b\n└─ Service web");
    }
}
