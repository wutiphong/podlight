//! Change a container's image or its CPU/memory requests and limits, on a pod
//! or on a workload's pod template, through a strategic merge patch keyed by
//! container name. Pods are resized in place (the `resize` subresource).

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};

use crate::k8s::{Kube, Resource};

/// Kinds whose containers can be edited here.
pub fn editable(kind: &str) -> bool {
    matches!(kind, "Pod" | "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "CronJob")
}

/// Where the pod spec sits in an object of this kind.
fn spec_path(kind: &str) -> &'static [&'static str] {
    match kind {
        "Pod" => &["spec"],
        "CronJob" => &["spec", "jobTemplate", "spec", "template", "spec"],
        _ => &["spec", "template", "spec"],
    }
}

fn containers<'a>(obj: &'a Value, kind: &str) -> Vec<&'a Value> {
    let spec = spec_path(kind).iter().fold(obj, |v, k| &v[*k]);
    spec["containers"].as_array().map(|a| a.iter().collect()).unwrap_or_default()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// The images as the prompt shows them: `app=nginx:1.27, sidecar=envoy:1.31`.
pub fn images_text(obj: &Value, kind: &str) -> String {
    containers(obj, kind).iter().map(|c| format!("{}={}", s(&c["name"]), s(&c["image"]))).collect::<Vec<_>>().join(", ")
}

/// Parse `name=image, ...`. A lone image (no `=`) is fine when there is one container.
pub fn parse_images(input: &str, names: &[String]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for part in input.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, image) = match part.split_once('=') {
            Some((n, i)) => (n.trim().to_string(), i.trim()),
            None if names.len() == 1 => (names[0].clone(), part),
            None => bail!("use container=image for each container"),
        };
        if !names.contains(&name) {
            bail!("no container named {name:?}");
        }
        if image.is_empty() || image.contains(char::is_whitespace) {
            bail!("invalid image {image:?}");
        }
        out.push(json!({ "name": name, "image": image }));
    }
    if out.is_empty() {
        bail!("no image given");
    }
    Ok(out)
}

/// The resources as the prompt shows them, `request/limit` with `-` for unset:
/// `app cpu=100m/500m mem=64Mi/-; sidecar cpu=-/- mem=-/-`.
pub fn resources_text(obj: &Value, kind: &str) -> String {
    containers(obj, kind)
        .iter()
        .map(|c| {
            let r = &c["resources"];
            let get = |kind: &str, res: &str| r[kind][res].as_str().map(str::to_string).unwrap_or("-".into());
            format!(
                "{} cpu={}/{} mem={}/{}",
                s(&c["name"]),
                get("requests", "cpu"),
                get("limits", "cpu"),
                get("requests", "memory"),
                get("limits", "memory")
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// A quantity such as `250m`, `1.5`, `512Mi`, `1G`.
fn valid_quantity(q: &str) -> bool {
    let num_end = q.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(q.len());
    let (num, unit) = q.split_at(num_end);
    !num.is_empty()
        && num.parse::<f64>().is_ok()
        && ["", "m", "k", "M", "G", "T", "P", "E", "Ki", "Mi", "Gi", "Ti", "Pi", "Ei"].contains(&unit)
}

/// Parse `name cpu=REQ/LIM mem=REQ/LIM; ...` into container patches. `-` removes a value.
pub fn parse_resources(input: &str, names: &[String]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for part in input.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let mut words = part.split_whitespace();
        let name = words.next().unwrap_or_default().to_string();
        if !names.contains(&name) {
            bail!("no container named {name:?}");
        }
        let (mut requests, mut limits) = (Map::new(), Map::new());
        for w in words {
            let (key, val) =
                w.split_once('=').ok_or_else(|| anyhow!("expected cpu=REQ/LIM or mem=REQ/LIM, got {w:?}"))?;
            let res = match key {
                "cpu" => "cpu",
                "mem" | "memory" => "memory",
                _ => bail!("unknown resource {key:?} (use cpu or mem)"),
            };
            let (req, lim) = val.split_once('/').unwrap_or((val, "-"));
            for (map, q) in [(&mut requests, req), (&mut limits, lim)] {
                let v = match q.trim() {
                    "-" | "" => Value::Null,
                    q if valid_quantity(q) => Value::String(q.to_string()),
                    q => bail!("invalid quantity {q:?}"),
                };
                map.insert(res.to_string(), v);
            }
        }
        out.push(json!({ "name": name, "resources": { "requests": requests, "limits": limits } }));
    }
    if out.is_empty() {
        bail!("nothing to change");
    }
    Ok(out)
}

/// Every distinct image of the pod spec, init containers included.
pub fn images(obj: &Value, kind: &str) -> Vec<String> {
    let spec = spec_path(kind).iter().fold(obj, |v, k| &v[*k]);
    let mut out: Vec<String> = Vec::new();
    for list in ["initContainers", "containers"] {
        for c in spec[list].as_array().into_iter().flatten() {
            let image = s(&c["image"]).to_string();
            if !image.is_empty() && !out.contains(&image) {
                out.push(image);
            }
        }
    }
    out
}

pub fn container_names(obj: &Value, kind: &str) -> Vec<String> {
    containers(obj, kind).iter().map(|c| s(&c["name"]).to_string()).collect()
}

/// Strategic-merge `containers` into the object's pod spec. With `resize`, a pod's
/// resources go through its `resize` subresource, which changes them in place.
pub async fn patch(
    kube: &Kube,
    res: &Resource,
    ns: Option<&str>,
    name: &str,
    patches: Vec<Value>,
    resize: bool,
) -> Result<()> {
    let mut body = json!({ "containers": patches });
    for key in spec_path(&res.kind).iter().rev() {
        body = json!({ *key: body });
    }
    let mut path = res.object_path(ns, name);
    if resize && res.kind == "Pod" {
        path.push_str("/resize");
    }
    let req = http::Request::patch(path)
        .header(http::header::CONTENT_TYPE, "application/strategic-merge-patch+json")
        .body(serde_json::to_vec(&body)?)?;
    kube.client.request_text(req).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deploy() -> Value {
        json!({"spec": {"template": {"spec": {"containers": [
            {"name": "app", "image": "nginx:1.27", "resources": {"requests": {"cpu": "100m"}, "limits": {"memory": "128Mi"}}},
            {"name": "sidecar", "image": "envoy:1.31"}
        ]}}}})
    }

    #[test]
    fn shows_and_parses_images() {
        let d = deploy();
        assert_eq!(images_text(&d, "Deployment"), "app=nginx:1.27, sidecar=envoy:1.31");
        let names = container_names(&d, "Deployment");
        let p = parse_images("app=nginx:1.28, sidecar=envoy:1.31", &names).unwrap();
        assert_eq!(p[0], json!({"name": "app", "image": "nginx:1.28"}));
        assert!(parse_images("nginx:1.28", &names).is_err());
        assert!(parse_images("nope=x", &names).is_err());
        assert_eq!(parse_images("nginx:1.28", &["app".to_string()]).unwrap()[0]["name"], "app");
    }

    #[test]
    fn shows_and_parses_resources() {
        let d = deploy();
        assert_eq!(resources_text(&d, "Deployment"), "app cpu=100m/- mem=-/128Mi; sidecar cpu=-/- mem=-/-");
        let names = container_names(&d, "Deployment");
        let p = parse_resources("app cpu=250m/1 mem=64Mi/256Mi", &names).unwrap();
        assert_eq!(p[0]["resources"]["requests"], json!({"cpu": "250m", "memory": "64Mi"}));
        assert_eq!(p[0]["resources"]["limits"], json!({"cpu": "1", "memory": "256Mi"}));
        let p = parse_resources("app cpu=-/- mem=64Mi/-", &names).unwrap();
        assert_eq!(p[0]["resources"]["requests"]["cpu"], Value::Null);
        assert!(parse_resources("app cpu=lots/1", &names).is_err());
        assert!(parse_resources("app gpu=1/1", &names).is_err());
    }
}
