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

pub(crate) fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

pub(crate) fn name(o: &Value) -> &str {
    s(&o["metadata"]["name"])
}

pub(crate) fn uid(o: &Value) -> &str {
    s(&o["metadata"]["uid"])
}

pub(crate) fn containers(spec: &Value) -> impl Iterator<Item = &Value> {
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

/// The PVCs of a pod's generic ephemeral volumes, with how: the API server
/// names each `POD-VOLUME`, and the pod spec names none.
pub fn ephemeral_claims(pod: &Value) -> Vec<(String, String)> {
    pod["spec"]["volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["ephemeral"].is_object())
        .map(|v| (format!("{}-{}", name(pod), s(&v["name"])), format!("ephemeral volume {}", s(&v["name"]))))
        .collect()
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
            let mut refs = pod_refs(&p["spec"], kind);
            if kind == "PersistentVolumeClaim" {
                refs.extend(ephemeral_claims(p));
            }
            let hows: Vec<String> = refs.into_iter().filter(|(n, _)| n == target).map(|(_, how)| how).collect();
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

/// Does a service's selector pick a pod with these labels?
pub(crate) fn selects(svc: &Value, labels: &Value) -> bool {
    match svc["spec"]["selector"].as_object() {
        Some(sel) if !sel.is_empty() => sel.iter().all(|(k, v)| labels[k] == *v),
        _ => false,
    }
}

pub(crate) fn ingress_backends(ing: &Value) -> Vec<String> {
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

/// Kinds `xray` can start from.
pub fn xrayable(kind: &str) -> bool {
    crate::xray::rootable(kind)
}

/// The xray tree of `kind/name` in `ns`, as text with a health word on
/// each line that has a problem.
pub async fn xray(kube: &Kube, ns: &str, kind: &str, target: &str) -> Result<String> {
    let objects = crate::xray::fetch(kube, Some(ns)).await?;
    let roots = crate::xray::build(&objects, Some(kind), Some(target), false)?;
    Ok(crate::xray::render_text(&roots))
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
        let pod = serde_json::json!({"metadata": {"name": "web-0"}, "spec": {"volumes": [
            {"name": "scratch", "ephemeral": {"volumeClaimTemplate": {"spec": {}}}},
            {"name": "cfg", "configMap": {"name": "app-config"}}
        ]}});
        assert_eq!(ephemeral_claims(&pod), [("web-0-scratch".to_string(), "ephemeral volume scratch".to_string())]);
    }
}
