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

/// Parse `name cpu=REQ/LIM mem=REQ/LIM; ...` into container patches. `-`
/// removes a value; without a `/LIM` (`cpu=200m`) the limit stays as it is.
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
            let (req, lim) = match val.split_once('/') {
                Some((req, lim)) => (req, Some(lim)),
                None => (val, None),
            };
            for (map, q) in [(&mut requests, Some(req)), (&mut limits, lim)] {
                let Some(q) = q else { continue };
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

/// One container's requests and limits, as the resources form edits them
/// (`""` = unset).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct ResRow {
    pub name: String,
    pub cpu_req: String,
    pub cpu_lim: String,
    pub mem_req: String,
    pub mem_lim: String,
}

impl ResRow {
    /// The four values in form order: CPU request, CPU limit, memory request, memory limit.
    pub fn fields(&self) -> [&String; 4] {
        [&self.cpu_req, &self.cpu_lim, &self.mem_req, &self.mem_lim]
    }

    pub fn field_mut(&mut self, i: usize) -> &mut String {
        match i {
            0 => &mut self.cpu_req,
            1 => &mut self.cpu_lim,
            2 => &mut self.mem_req,
            _ => &mut self.mem_lim,
        }
    }

    /// What is wrong with this row, if anything: a value that is not a
    /// quantity, or a limit below its request.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (i, v) in self.fields().into_iter().enumerate() {
            if !v.is_empty() && !valid_quantity(v) {
                out.push(format!("{}: {v:?} is not a quantity", FIELD_NAMES[i]));
            }
        }
        for (what, req, lim) in [("CPU", &self.cpu_req, &self.cpu_lim), ("memory", &self.mem_req, &self.mem_lim)] {
            if let (Some(r), Some(l)) = (quantity(req), quantity(lim))
                && l < r
            {
                out.push(format!("{what} limit {lim} is below its request {req}"));
            }
        }
        out
    }
}

pub const FIELD_NAMES: [&str; 4] = ["CPU request", "CPU limit", "memory request", "memory limit"];

/// The containers' current requests and limits, one row each.
pub fn resource_rows(obj: &Value, kind: &str) -> Vec<ResRow> {
    containers(obj, kind)
        .iter()
        .map(|c| {
            let r = &c["resources"];
            let get = |kind: &str, res: &str| r[kind][res].as_str().unwrap_or_default().to_string();
            ResRow {
                name: s(&c["name"]).to_string(),
                cpu_req: get("requests", "cpu"),
                cpu_lim: get("limits", "cpu"),
                mem_req: get("requests", "memory"),
                mem_lim: get("limits", "memory"),
            }
        })
        .collect()
}

/// What the pod sets for all its containers together (`spec.resources`), which
/// the form does not edit: `CPU 1/2, memory 1Gi/-` (request/limit).
pub fn whole_pod(obj: &Value, kind: &str) -> Option<String> {
    let r = &spec_path(kind).iter().fold(obj, |v, k| &v[*k])["resources"];
    let parts: Vec<String> = [("CPU", "cpu"), ("memory", "memory")]
        .into_iter()
        .filter_map(|(label, k)| {
            let get = |section: &str| r[section][k].as_str();
            let (req, lim) = (get("requests"), get("limits"));
            (req.is_some() || lim.is_some()).then(|| format!("{label} {}/{}", req.unwrap_or("-"), lim.unwrap_or("-")))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// The rows in the text form `parse_resources` reads, so both paths check alike.
pub fn rows_text(rows: &[ResRow]) -> String {
    let v = |s: &String| if s.trim().is_empty() { "-".to_string() } else { s.trim().to_string() };
    rows.iter()
        .map(|r| format!("{} cpu={}/{} mem={}/{}", r.name, v(&r.cpu_req), v(&r.cpu_lim), v(&r.mem_req), v(&r.mem_lim)))
        .collect::<Vec<_>>()
        .join("; ")
}

/// A quantity as a number: cores for CPU, bytes for memory.
pub fn quantity(q: &str) -> Option<f64> {
    let q = q.trim();
    if !valid_quantity(q) {
        return None;
    }
    let num_end = q.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(q.len());
    let (num, unit) = q.split_at(num_end);
    let n: f64 = num.parse().ok()?;
    let k = 1024f64;
    let mult = match unit {
        "" => 1.0,
        "m" => 0.001,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => k,
        "Mi" => k * k,
        "Gi" => k * k * k,
        "Ti" => k.powi(4),
        "Pi" => k.powi(5),
        "Ei" => k.powi(6),
        _ => return None,
    };
    Some(n * mult)
}

pub const CPU_STEPS: [&str; 11] = ["10m", "50m", "100m", "200m", "250m", "500m", "750m", "1", "2", "4", "8"];
pub const MEM_STEPS: [&str; 11] =
    ["32Mi", "64Mi", "128Mi", "256Mi", "512Mi", "768Mi", "1Gi", "2Gi", "4Gi", "8Gi", "16Gi"];

/// The next common value above (`up`) or below the current one, for `+`/`-`.
/// From unset, up starts at the smallest step and down at the largest.
pub fn step(current: &str, cpu: bool, up: bool) -> String {
    let steps: &[&str] = if cpu { &CPU_STEPS } else { &MEM_STEPS };
    let vals: Vec<f64> = steps.iter().map(|s| quantity(s).unwrap_or_default()).collect();
    let Some(now) = quantity(current) else {
        return if up { steps[0] } else { steps[steps.len() - 1] }.to_string();
    };
    let pick = if up {
        vals.iter().position(|v| *v > now * 1.000_001).unwrap_or(steps.len() - 1)
    } else {
        vals.iter().rposition(|v| *v < now * 0.999_999).unwrap_or(0)
    };
    steps[pick].to_string()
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
    let mut path = res.one_path(ns, name)?;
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
    fn what_the_whole_pod_sets() {
        let mut d = deploy();
        assert_eq!(whole_pod(&d, "Deployment"), None);
        d["spec"]["template"]["spec"]["resources"] =
            json!({ "requests": { "cpu": "1" }, "limits": { "cpu": "2", "memory": "1Gi" } });
        assert_eq!(whole_pod(&d, "Deployment").unwrap(), "CPU 1/2, memory -/1Gi");
    }

    #[test]
    fn resource_form_rows() {
        let rows = resource_rows(&deploy(), "Deployment");
        assert_eq!(rows[0].name, "app");
        let text = rows_text(&rows);
        let names = container_names(&deploy(), "Deployment");
        assert!(parse_resources(&text, &names).is_ok(), "{text}");

        let row = ResRow {
            name: "a".into(),
            cpu_req: "500m".into(),
            cpu_lim: "250m".into(),
            mem_req: "1Gi".into(),
            mem_lim: "512Mi".into(),
        };
        let p = row.problems();
        assert_eq!(p.len(), 2, "{p:?}");
        let ok = ResRow { cpu_lim: "1".into(), mem_lim: "1024Mi".into(), ..row.clone() };
        assert!(ok.problems().is_empty(), "{:?}", ok.problems());
        let bad = ResRow { cpu_req: "lots".into(), ..ResRow::default() };
        assert!(bad.problems()[0].contains("not a quantity"));
        assert_eq!(
            rows_text(&[ResRow { name: "a".into(), cpu_req: "100m".into(), ..ResRow::default() }]),
            "a cpu=100m/- mem=-/-"
        );

        assert_eq!(quantity("1.5"), Some(1.5));
        assert_eq!(quantity("250m"), Some(0.25));
        assert_eq!(quantity("1Gi"), Some(1073741824.0));
        assert_eq!(step("100m", true, true), "200m");
        assert_eq!(step("100m", true, false), "50m");
        assert_eq!(step("300m", true, true), "500m");
        assert_eq!(step("", true, true), "10m");
        assert_eq!(step("", false, false), "16Gi");
        assert_eq!(step("1Gi", false, true), "2Gi");
        assert_eq!(step("1024Mi", false, false), "768Mi");
        assert_eq!(step("16Gi", false, true), "16Gi");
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
        // Only the request is given: the limit is not in the patch, so it stays.
        let p = parse_resources("app mem=256Mi", &names).unwrap();
        assert_eq!(p[0]["resources"], json!({"requests": {"memory": "256Mi"}, "limits": {}}));
        assert!(parse_resources("app cpu=lots/1", &names).is_err());
        assert!(parse_resources("app gpu=1/1", &names).is_err());
    }
}
