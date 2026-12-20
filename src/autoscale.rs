//! Why a HorizontalPodAutoscaler, or the KEDA ScaledObject above it, does not
//! scale: from its conditions and numbers, its target, the pods and the
//! metrics APIs. Also the note for scaling by hand what an autoscaler holds.
//! Pure checks over a [`World`], and a thin fetch part.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures::future::join_all;
use serde_json::Value;

use crate::{
    explain::{Cmds, Item, note, q},
    gitops::served,
    k8s::{Kube, encode, short_error},
    metrics::parse_quantity,
    why::{Finding, Lookup, Severity, next},
};

const KEDA: &str = "keda.sh";
/// The controller's own tolerance (`--horizontal-pod-autoscaler-tolerance`).
const TOLERANCE: f64 = 0.1;
/// Pods named one by one.
const NAMED: usize = 5;
const LOOKUP: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    HorizontalPodAutoscaler,
    ScaledObject,
}

impl Kind {
    pub fn of(group: &str, kind: &str) -> Option<Kind> {
        match (group, kind) {
            ("autoscaling", "HorizontalPodAutoscaler") => Some(Kind::HorizontalPodAutoscaler),
            (KEDA, "ScaledObject") => Some(Kind::ScaledObject),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s.to_ascii_lowercase().as_str() {
            "hpa" | "horizontalpodautoscaler" | "horizontalpodautoscalers" => Some(Kind::HorizontalPodAutoscaler),
            "so" | "scaledobject" | "scaledobjects" => Some(Kind::ScaledObject),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::HorizontalPodAutoscaler => "HorizontalPodAutoscaler",
            Kind::ScaledObject => "ScaledObject",
        }
    }

    pub fn lower(self) -> &'static str {
        match self {
            Kind::HorizontalPodAutoscaler => "horizontalpodautoscaler",
            Kind::ScaledObject => "scaledobject",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            Kind::HorizontalPodAutoscaler => "horizontalpodautoscalers",
            Kind::ScaledObject => "scaledobjects",
        }
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn condition<'a>(o: &'a Value, kind: &str) -> Option<&'a Value> {
    list(&o["status"]["conditions"]).find(|c| c["type"] == kind)
}

fn is(c: Option<&Value>, status: &str) -> bool {
    c.is_some_and(|c| c["status"] == status)
}

/// What the checks of an autoscaler read besides itself.
pub struct World {
    /// Its target; `Found` holds the object.
    pub target: Lookup<Value>,
    /// The pods the target's selector takes.
    pub pods: Result<Vec<Value>, String>,
    /// Every autoscaler of the namespace.
    pub autoscalers: Vec<Value>,
    /// Why an API its metrics need does not answer: (API, error).
    pub apis: Vec<(&'static str, String)>,
    /// What could not be read, with why.
    pub unread: Vec<String>,
}

// ----- numbers -----

/// One metric: what it is now, its target, and the replicas it asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct Metric {
    pub name: String,
    pub text: String,
    /// `None`: no reading.
    pub asks: Option<i64>,
    /// Off its target, but too little to act on.
    pub tolerated: bool,
}

fn tolerance(hpa: &Value, up: bool) -> f64 {
    let dir = if up { "scaleUp" } else { "scaleDown" };
    hpa["spec"]["behavior"][dir]["tolerance"].as_str().and_then(parse_quantity).unwrap_or(TOLERANCE)
}

/// The metrics of an autoscaler with what each asks for, from the readings its
/// controller wrote in the status.
pub fn metrics(hpa: &Value) -> Vec<Metric> {
    let now = int(&hpa["status"]["currentReplicas"]);
    let readings: Vec<&Value> = list(&hpa["status"]["currentMetrics"]).collect();
    let mut out = Vec::new();
    for m in list(&hpa["spec"]["metrics"]) {
        let kind = s(&m["type"]);
        let field = match kind {
            "Resource" => "resource",
            "ContainerResource" => "containerResource",
            "Pods" => "pods",
            "Object" => "object",
            "External" => "external",
            _ => continue,
        };
        let spec = &m[field];
        let id = |v: &Value| {
            let name = if v["metric"]["name"].is_string() { &v["metric"]["name"] } else { &v["name"] };
            (
                s(name).to_string(),
                s(&v["container"]).to_string(),
                v["metric"]["selector"].clone(),
                s(&v["describedObject"]["name"]).to_string(),
            )
        };
        let name = match (id(spec).0, id(spec).1) {
            (n, c) if !c.is_empty() => format!("{n} of container {c}"),
            (n, _) => n,
        };
        let current =
            readings.iter().find(|r| s(&r["type"]) == kind && id(&r[field]) == id(spec)).map(|r| &r[field]["current"]);
        let target = &spec["target"];
        let pair = |k: &str| {
            let t = &target[k];
            let c = current.map(|c| &c[k]);
            let num = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(parse_quantity));
            let show = |v: &Value| match v {
                Value::String(q) => q.clone(),
                v if k == "averageUtilization" => format!("{v}%"),
                v => v.to_string(),
            };
            let t_num = num(t)?;
            Some((t_num, show(t), c.and_then(num), c.filter(|c| !c.is_null()).map(show)))
        };
        let Some((t, t_text, c, c_text)) = ["averageUtilization", "averageValue", "value"].into_iter().find_map(pair)
        else {
            continue;
        };
        let mut metric = Metric { name, text: String::new(), asks: None, tolerated: false };
        match (c, c_text) {
            (Some(c), Some(c_text)) if t > 0.0 => {
                let ratio = c / t;
                let within = (ratio - 1.0).abs() <= tolerance(hpa, ratio > 1.0) + 1e-9;
                metric.tolerated = within && (ratio - 1.0).abs() > 1e-9;
                // From zero replicas the controller asks by the value itself.
                let asks = if within || now == 0 { now } else { (now as f64 * ratio - 1e-9).ceil() as i64 };
                metric.asks = Some(asks);
                metric.text = format!("{} {c_text} of {t_text}", metric.name);
            }
            _ => metric.text = format!("{} unknown of {t_text}", metric.name),
        }
        out.push(metric);
    }
    out
}

// ----- checks -----

fn range(hpa: &Value) -> (i64, i64) {
    (hpa["spec"]["minReplicas"].as_i64().unwrap_or(1), int(&hpa["spec"]["maxReplicas"]))
}

fn target_label(hpa: &Value) -> String {
    let t = &hpa["spec"]["scaleTargetRef"];
    format!("{} {}", s(&t["kind"]), s(&t["name"]))
}

fn same_target(a: &Value, b: &Value) -> bool {
    let group = |v: &Value| s(&v["apiVersion"]).rsplit_once('/').map(|(g, _)| g.to_string()).unwrap_or_default();
    let (a, b) = (&a["spec"]["scaleTargetRef"], &b["spec"]["scaleTargetRef"]);
    a["kind"] == b["kind"] && a["name"] == b["name"] && group(a) == group(b)
}

/// The ScaledObject that made this autoscaler.
fn keda_owner(hpa: &Value) -> Option<&str> {
    list(&hpa["metadata"]["ownerReferences"]).find(|r| r["kind"] == "ScaledObject").map(|r| s(&r["name"]))
}

/// Containers of `pods` without a request for a resource a metric measures in
/// percent, as `container (cpu)`.
fn without_request(hpa: &Value, pods: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for m in list(&hpa["spec"]["metrics"]) {
        let spec = if s(&m["type"]) == "Resource" { &m["resource"] } else { &m["containerResource"] };
        if spec["target"]["averageUtilization"].is_null() {
            continue;
        }
        let (res, only) = (s(&spec["name"]), s(&spec["container"]));
        for p in pods {
            // Set for the whole pod, it counts for a metric of the whole pod.
            if only.is_empty() && !p["spec"]["resources"]["requests"][res].is_null() {
                continue;
            }
            let sidecars = list(&p["spec"]["initContainers"]).filter(|c| c["restartPolicy"] == "Always");
            for c in list(&p["spec"]["containers"]).chain(sidecars) {
                let name = s(&c["name"]);
                let label = format!("container {name} has no {res} request");
                if (only.is_empty() || only == name)
                    && c["resources"]["requests"][res].is_null()
                    && !out.contains(&label)
                {
                    out.push(label);
                }
            }
        }
    }
    out
}

fn ready(p: &Value) -> bool {
    is(condition(p, "Ready"), "True")
}

/// Why an autoscaler stays at its size: first what it does now, then what
/// stops it, worst first.
pub fn check(hpa: &Value, w: &World) -> Vec<Finding> {
    let name = s(&hpa["metadata"]["name"]);
    let object = format!("horizontalpodautoscaler/{name}");
    let finding = |check, severity, title: String, evidence: Vec<String>| Finding {
        object: object.clone(),
        check,
        severity,
        title,
        evidence: evidence.into_iter().filter(|l| !l.trim().is_empty()).collect(),
        next: None,
    };
    let mut out = Vec::new();
    let st = &hpa["status"];
    let (min, max) = range(hpa);
    let (now, wants) = (int(&st["currentReplicas"]), int(&st["desiredReplicas"]));
    let all = metrics(hpa);
    let (able, active, limited) =
        (condition(hpa, "AbleToScale"), condition(hpa, "ScalingActive"), condition(hpa, "ScalingLimited"));
    let message = |c: Option<&Value>| c.map(|c| s(&c["message"]).to_string()).unwrap_or_default();
    let reason = |c: Option<&Value>| c.map(|c| s(&c["reason"]).to_string()).unwrap_or_default();

    // What cannot work.
    let missing = matches!(w.target, Lookup::Missing);
    if missing {
        out.push(finding(
            "target",
            Severity::Error,
            format!("its target {} does not exist", target_label(hpa)),
            vec![],
        ));
    } else if is(able, "False") {
        out.push(finding(
            "target",
            Severity::Error,
            format!("it cannot scale {}: {}", target_label(hpa), reason(able)),
            vec![message(able)],
        ));
    }
    let zero_by_hand = reason(active) == "ScalingDisabled";
    let others: Vec<&str> = w
        .autoscalers
        .iter()
        .filter(|o| s(&o["metadata"]["name"]) != name && same_target(o, hpa))
        .map(|o| s(&o["metadata"]["name"]))
        .collect();
    if is(active, "False") && !missing {
        if zero_by_hand && keda_owner(hpa).is_some() {
            // KEDA goes between 0 and 1 itself, past the autoscaler.
            out.push(finding(
                "zero",
                Severity::Info,
                "KEDA scaled the target to 0, and starts it on a trigger".into(),
                vec![],
            ));
        } else if zero_by_hand {
            let mut f = finding(
                "zero",
                Severity::Warn,
                format!("{} was scaled to 0 by hand, which turns the autoscaler off", target_label(hpa)),
                vec!["it works again once the target has a replica".into()],
            );
            f.next = next(
                "`s` on the workload to scale it to 1 or more",
                "Scale on the workload, to 1 or more",
                "scale the workload to 1 or more",
            );
            out.push(f);
        } else if reason(active) != "AmbiguousSelector" || others.is_empty() {
            let why = reason(active);
            let mut ev = Vec::new();
            let no_request = w.pods.as_ref().map(|p| without_request(hpa, p)).unwrap_or_default();
            let title = if why == "FailedGetResourceMetric" || why == "FailedGetContainerResourceMetric" {
                if let Some((api, e)) = w.apis.iter().find(|a| a.0 == "metrics.k8s.io") {
                    ev.push(format!("{api}: {e}"));
                    "no CPU or memory metrics: metrics-server is missing or does not answer".to_string()
                } else if !no_request.is_empty() {
                    ev.extend(no_request);
                    "it measures in percent of a request that is not set".into()
                } else {
                    "it has no CPU or memory reading of the pods".into()
                }
            } else {
                match why.as_str() {
                    "FailedGetPodsMetric" | "FailedGetObjectMetric" => "nobody serves its custom metric".into(),
                    "FailedGetExternalMetric" => "nobody serves its external metric".into(),
                    "InvalidSelector" => "its target has no usable pod selector".into(),
                    "AmbiguousSelector" => "its pods are another autoscaler's too, so neither acts".into(),
                    r => format!("it cannot work out a size: {r}"),
                }
            };
            ev.extend(w.apis.iter().filter(|a| a.0 != "metrics.k8s.io").map(|(api, e)| format!("{api}: {e}")));
            ev.push(message(active));
            out.push(finding("metrics", Severity::Error, title, ev));
        }
    }
    if !others.is_empty() {
        out.push(finding(
            "two",
            Severity::Error,
            format!("{} has another autoscaler too: they undo each other", target_label(hpa)),
            vec![format!("also: {}", others.join(", "))],
        ));
    }

    // What holds it.
    let asked = all.iter().filter_map(|m| m.asks).max();
    if is(limited, "True") && !zero_by_hand {
        match reason(limited).as_str() {
            "TooManyReplicas" => {
                let more = asked.filter(|n| *n > max).map(|n| format!("the metrics ask for {n}")).unwrap_or_default();
                let mut f = finding(
                    "maximum",
                    Severity::Warn,
                    format!("held at its maximum of {max}"),
                    vec![more, message(limited)],
                );
                f.next = next(
                    "`e` to raise spec.maxReplicas",
                    "Edit tab: raise spec.maxReplicas",
                    "replace_object to raise spec.maxReplicas",
                );
                out.push(f);
            }
            "TooFewReplicas" => out.push(finding(
                "minimum",
                Severity::Info,
                format!("held at its minimum of {min}"),
                vec![message(limited)],
            )),
            // The rate of a behavior policy.
            r => out.push(finding("rate", Severity::Info, format!("its size is limited: {r}"), vec![message(limited)])),
        }
    }
    if matches!(reason(able).as_str(), "ScaleDownStabilized" | "ScaleUpStabilized") {
        let down = reason(able) == "ScaleDownStabilized";
        let window = &hpa["spec"]["behavior"][if down { "scaleDown" } else { "scaleUp" }]["stabilizationWindowSeconds"];
        let secs = window.as_i64().unwrap_or(if down { 300 } else { 0 });
        let what = if down { "down" } else { "up" };
        out.push(finding(
            "window",
            Severity::Info,
            format!("it waits {secs}s before scaling {what} (the stabilization window)"),
            vec![message(able)],
        ));
    }
    for (dir, wanted) in [("scaleUp", asked.is_some_and(|n| n > now)), ("scaleDown", asked.is_some_and(|n| n < now))] {
        if wanted && hpa["spec"]["behavior"][dir]["selectPolicy"] == "Disabled" {
            let what = if dir == "scaleUp" { "up" } else { "down" };
            out.push(finding(
                "disabled",
                Severity::Warn,
                format!("scaling {what} is turned off (spec.behavior.{dir}.selectPolicy)"),
                vec![],
            ));
        }
    }
    let near: Vec<String> = all.iter().filter(|m| m.tolerated).map(|m| m.text.clone()).collect();
    if !near.is_empty() && asked == Some(now) {
        out.push(finding(
            "tolerance",
            Severity::Info,
            "close enough to its target: too small a difference to act on".into(),
            near,
        ));
    }
    if let Ok(pods) = &w.pods {
        // Evicted and finished pods stay around; the controller does not count them either.
        let pods: Vec<&Value> =
            pods.iter().filter(|p| !matches!(s(&p["status"]["phase"]), "Succeeded" | "Failed")).collect();
        let waiting: Vec<&&Value> = pods.iter().filter(|p| !ready(p)).collect();
        if !waiting.is_empty() {
            let mut ev: Vec<String> = waiting
                .iter()
                .take(NAMED)
                .map(|p| format!("pod {}: {}", s(&p["metadata"]["name"]), s(&p["status"]["phase"])))
                .collect();
            if waiting.len() > NAMED {
                ev.push(format!("and {} more", waiting.len() - NAMED));
            }
            let mut f =
                finding("pods", Severity::Warn, format!("{} of its {} pods not ready", waiting.len(), pods.len()), ev);
            f.next = next("`!` on the workload says why", "the Why tab of the workload", "why on the workload");
            out.push(f);
        }
    }
    if !w.unread.is_empty() {
        out.push(finding(
            "unread",
            Severity::Info,
            "not everything could be read, so not every check was made".into(),
            w.unread.clone(),
        ));
    }
    if is(condition(hpa, "ScaledToZero"), "True") {
        out.push(finding(
            "zero",
            Severity::Info,
            "it scaled the target to 0, and scales up again on its metric".into(),
            vec![],
        ));
    }
    if let Some(so) = keda_owner(hpa) {
        let mut f =
            finding("keda", Severity::Info, format!("made by the KEDA ScaledObject {so}: change that one"), vec![]);
        f.next = next("`!` on the ScaledObject", "the Why tab of the ScaledObject", "why on the scaledobject");
        out.push(f);
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.severity));

    let worst = out.iter().map(|f| f.severity).max().unwrap_or(Severity::Ok);
    // Without a reading it wants nothing; the status then says 0.
    let wants = if asked.is_some() { format!(", wants {wants}") } else { String::new() };
    let size = if now == 1 { "1 replica".to_string() } else { format!("{now} replicas") };
    let title = format!("{}: {size}{wants} ({min} to {max})", target_label(hpa));
    let lines = all
        .iter()
        .map(|m| match m.asks {
            Some(n) => format!("{} → asks for {n}", m.text),
            None => m.text.clone(),
        })
        .collect();
    out.insert(0, finding("now", if worst == Severity::Info { Severity::Ok } else { worst }, title, lines));
    out
}

/// Why a ScaledObject does not scale; `missing` are its TriggerAuthentications
/// that do not exist. Its autoscaler's findings come after.
pub fn check_scaled_object(so: &Value, missing: &[String]) -> Vec<Finding> {
    let object = format!("scaledobject/{}", s(&so["metadata"]["name"]));
    let finding = |check, severity, title: String, evidence: Vec<String>| Finding {
        object: object.clone(),
        check,
        severity,
        title,
        evidence: evidence.into_iter().filter(|l| !l.trim().is_empty()).collect(),
        next: None,
    };
    let spec = &so["spec"];
    let (min, max) = (int(&spec["minReplicaCount"]), spec["maxReplicaCount"].as_i64().unwrap_or(100));
    let message = |c: &Value| vec![s(&c["message"]).to_string()];
    let mut out = Vec::new();
    for m in missing {
        out.push(finding("auth", Severity::Error, format!("{m} does not exist"), vec![]));
    }
    match condition(so, "Ready") {
        Some(c) if c["status"] == "False" => {
            out.push(finding("ready", Severity::Error, format!("KEDA cannot use it: {}", s(&c["reason"])), message(c)));
        }
        Some(_) => {}
        None => out.push(finding(
            "ready",
            Severity::Error,
            "KEDA has not looked at it: is its operator running?".into(),
            vec![],
        )),
    }
    let ann = &so["metadata"]["annotations"];
    let on = |k: &str| ann[format!("autoscaling.keda.sh/{k}")].as_str().filter(|v| *v != "false");
    if let Some(n) = on("paused-replicas") {
        out.push(finding(
            "paused",
            Severity::Warn,
            format!("paused at {n} replicas"),
            vec!["annotation autoscaling.keda.sh/paused-replicas".into()],
        ));
    } else if on("paused").is_some() || is(condition(so, "Paused"), "True") {
        out.push(finding(
            "paused",
            Severity::Warn,
            "paused".into(),
            vec!["annotation autoscaling.keda.sh/paused".into()],
        ));
    }
    for (k, what) in [("paused-scale-in", "down"), ("paused-scale-out", "up")] {
        if on(k).is_some() {
            out.push(finding(
                "paused",
                Severity::Warn,
                format!("scaling {what} is paused"),
                vec![format!("annotation autoscaling.keda.sh/{k}")],
            ));
        }
    }
    if let Some(c) = condition(so, "Fallback").filter(|c| c["status"] == "True") {
        out.push(finding(
            "fallback",
            Severity::Warn,
            "a trigger fails, so the fallback size is used".into(),
            message(c),
        ));
    }
    for (name, h) in so["status"]["health"].as_object().into_iter().flatten() {
        if h["status"] == "Failing" {
            out.push(finding(
                "trigger",
                Severity::Error,
                format!("trigger {name} cannot be read"),
                vec![format!("failed {} times in a row", int(&h["numberOfFailures"]))],
            ));
        }
    }
    let active = condition(so, "Active");
    // Paused, it has the size it was paused at. An idle size comes before the minimum.
    let idle = spec["idleReplicaCount"].as_i64().unwrap_or(min);
    if is(active, "False") && out.iter().all(|f| f.severity < Severity::Error && f.check != "paused") {
        out.push(finding(
            "active",
            Severity::Info,
            format!("no trigger is active: it stays at {idle}"),
            active.map(message).unwrap_or_default(),
        ));
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.severity));
    let worst = out.iter().map(|f| f.severity).max().unwrap_or(Severity::Ok);
    let kind = s(&spec["scaleTargetRef"]["kind"]);
    let target =
        format!("{} {}", if kind.is_empty() { "Deployment" } else { kind }, s(&spec["scaleTargetRef"]["name"]));
    let triggers = list(&spec["triggers"]).map(|t| format!("trigger: {}", s(&t["type"]))).collect();
    out.insert(
        0,
        finding(
            "now",
            if worst == Severity::Info { Severity::Ok } else { worst },
            format!("{target}: {min} to {max} replicas, by KEDA"),
            triggers,
        ),
    );
    out
}

/// A line for a workload's own findings, when its autoscaler holds it at its
/// maximum or cannot work.
pub fn on_workload(kind: &str, name: &str, autoscalers: &[Value]) -> Option<(Severity, String, Vec<String>)> {
    let mut held = None;
    for hpa in autoscalers.iter().filter(|h| targets(h, kind, name)) {
        let label = format!("HorizontalPodAutoscaler {}", s(&hpa["metadata"]["name"]));
        if let Some(why) = doctor(hpa) {
            return Some((Severity::Warn, format!("{label} cannot work"), vec![why]));
        }
        let limited = condition(hpa, "ScalingLimited");
        if is(limited, "True") && limited.is_some_and(|c| c["reason"] == "TooManyReplicas") {
            held = Some((Severity::Warn, format!("{label} holds it at its maximum of {}", range(hpa).1), vec![]));
        }
    }
    held
}

fn targets(hpa: &Value, kind: &str, name: &str) -> bool {
    let t = &hpa["spec"]["scaleTargetRef"];
    t["kind"] == kind
        && t["name"] == name
        && (kind == "ReplicationController" || s(&t["apiVersion"]).starts_with("apps/"))
}

/// What scaling by hand means for a workload an autoscaler controls.
pub fn hand_note(kind: &str, name: &str, autoscalers: &[Value]) -> Option<String> {
    let hpa = autoscalers.iter().find(|h| targets(h, kind, name))?;
    let (min, max) = range(hpa);
    if let Some(so) = keda_owner(hpa) {
        return Some(format!("KEDA ScaledObject {so} (at most {max}) will change this."));
    }
    Some(format!("Autoscaler {} ({min} to {max}) will change this; 0 turns it off.", s(&hpa["metadata"]["name"])))
}

/// The doctor's finding for an autoscaler that cannot work.
pub fn doctor(hpa: &Value) -> Option<String> {
    for t in ["AbleToScale", "ScalingActive"] {
        if let Some(c) = condition(hpa, t).filter(|c| c["status"] == "False" && c["reason"] != "ScalingDisabled") {
            return Some(format!("{t} is False: {}: {}", s(&c["reason"]), s(&c["message"])));
        }
    }
    None
}

// ----- fetching -----

fn ns_path(base: &str, ns: &str, plural: &str) -> String {
    format!("{base}/namespaces/{}/{plural}", encode(ns))
}

/// The autoscalers of `ns` (`None`: all).
pub async fn list_autoscalers(kube: &Kube, ns: Option<&str>) -> Result<Vec<Value>, String> {
    let base = "/apis/autoscaling/v2";
    let path = match ns {
        Some(ns) => ns_path(base, ns, "horizontalpodautoscalers"),
        None => format!("{base}/horizontalpodautoscalers"),
    };
    let mut v = kube.get_value(&path).await.map_err(short_error)?;
    Ok(match v["items"].take() {
        Value::Array(a) => a,
        _ => Vec::new(),
    })
}

/// [`hand_note`], or `None` when it cannot be told in two seconds.
pub async fn scale_note(kube: &Kube, kind: &str, ns: &str, name: &str) -> Option<String> {
    let all = tokio::time::timeout(LOOKUP, list_autoscalers(kube, Some(ns))).await.ok()?.ok()?;
    hand_note(kind, name, &all)
}

/// The path of an autoscaler's target, by its kind in the API it names.
async fn target_path(kube: &Kube, hpa: &Value, ns: &str) -> Result<String> {
    let t = &hpa["spec"]["scaleTargetRef"];
    let (api, kind, name) = (s(&t["apiVersion"]), s(&t["kind"]), s(&t["name"]));
    let base = if api.contains('/') {
        format!("/apis/{api}")
    } else {
        format!("/api/{}", if api.is_empty() { "v1" } else { api })
    };
    let found = kube.get_value(&base).await.map_err(|e| anyhow!(short_error(e)))?;
    let plural = list(&found["resources"]).find(|r| r["kind"] == kind && !s(&r["name"]).contains('/'));
    let Some(plural) = plural.map(|r| s(&r["name"]).to_string()) else { bail!("{api} has no kind {kind}") };
    Ok(format!("{}/{}", ns_path(&base, ns, &plural), encode(name)))
}

async fn world(kube: &Kube, hpa: &Value, ns: &str) -> World {
    let target = async {
        let path = match target_path(kube, hpa, ns).await {
            Ok(p) => p,
            Err(e) => return (Lookup::Error(e.to_string()), Err(e.to_string())),
        };
        let target = match kube.get_value(&path).await {
            Ok(v) => Lookup::Found(v),
            Err(kube::Error::Api(st)) if st.code == 404 => return (Lookup::Missing, Ok(Vec::new())),
            Err(e) => Lookup::Error(short_error(e)),
        };
        // The scale says the selector of any kind.
        let pods = match kube.get_value(&format!("{path}/scale")).await {
            Ok(v) if s(&v["status"]["selector"]).is_empty() => Err("its scale has no selector".to_string()),
            Ok(v) => {
                let sel = encode(s(&v["status"]["selector"]));
                let got = kube.get_value(&format!("{}?labelSelector={sel}", ns_path("/api/v1", ns, "pods"))).await;
                got.map(|v| {
                    list(&v["items"]).filter(|p| p["metadata"]["deletionTimestamp"].is_null()).cloned().collect()
                })
                .map_err(short_error)
            }
            Err(e) => Err(short_error(e)),
        };
        (target, pods)
    };
    let uses = |types: &[&str]| list(&hpa["spec"]["metrics"]).any(|m| types.contains(&s(&m["type"])));
    let mut wanted = Vec::new();
    if uses(&["Resource", "ContainerResource"]) {
        let api = crate::metrics::api(kube).await;
        wanted.push(("metrics.k8s.io", format!("{}?limit=1", ns_path(api, ns, "pods"))));
    }
    if uses(&["Pods", "Object"]) {
        wanted.push(("custom.metrics.k8s.io", "/apis/custom.metrics.k8s.io".to_string()));
    }
    if uses(&["External"]) {
        wanted.push(("external.metrics.k8s.io", "/apis/external.metrics.k8s.io".to_string()));
    }
    let apis = join_all(wanted.into_iter().map(|(api, path)| async move {
        match kube.get_value(&path).await {
            Ok(_) => None,
            Err(kube::Error::Api(st)) if st.code == 404 => Some((api, "not served by this cluster".to_string())),
            // Not for us to read is not the same as not there.
            Err(kube::Error::Api(st)) if st.code == 403 => None,
            Err(e) => Some((api, short_error(e))),
        }
    }));
    let ((target, pods), autoscalers, apis) = futures::join!(target, list_autoscalers(kube, Some(ns)), apis);
    let mut unread = Vec::new();
    if let Lookup::Error(e) = &target {
        unread.push(format!("its target: {e}"));
    } else if let Err(e) = &pods {
        unread.push(format!("its pods: {e}"));
    }
    if let Err(e) = &autoscalers {
        unread.push(format!("the other autoscalers: {e}"));
    }
    let apis = apis.into_iter().flatten().collect();
    World { target, pods, autoscalers: autoscalers.unwrap_or_default(), apis, unread }
}

async fn hpa_findings(kube: &Kube, ns: &str, name: &str) -> Result<Vec<Finding>, kube::Error> {
    let path = format!("{}/{}", ns_path("/apis/autoscaling/v2", ns, "horizontalpodautoscalers"), encode(name));
    let hpa = kube.get_value(&path).await?;
    let w = world(kube, &hpa, ns).await;
    Ok(check(&hpa, &w))
}

/// The TriggerAuthentications a ScaledObject names that do not exist.
async fn missing_auths(kube: &Kube, version: &str, so: &Value, ns: &str) -> Vec<String> {
    let refs: Vec<(String, String)> = list(&so["spec"]["triggers"])
        .map(|t| &t["authenticationRef"])
        .filter(|r| !s(&r["name"]).is_empty())
        .map(|r| {
            let name = encode(s(&r["name"]));
            let base = format!("/apis/{KEDA}/{version}");
            if r["kind"] == "ClusterTriggerAuthentication" {
                (
                    format!("ClusterTriggerAuthentication {}", s(&r["name"])),
                    format!("{base}/clustertriggerauthentications/{name}"),
                )
            } else {
                (
                    format!("TriggerAuthentication {ns}/{}", s(&r["name"])),
                    format!("{}/{name}", ns_path(&base, ns, "triggerauthentications")),
                )
            }
        })
        .collect();
    let found = join_all(refs.iter().map(|(_, p)| kube.get_value(p))).await;
    let gone = |r: &Result<Value, kube::Error>| matches!(r, Err(kube::Error::Api(st)) if st.code == 404);
    let mut out: Vec<String> =
        refs.into_iter().zip(found).filter(|(_, r)| gone(r)).map(|((what, _), _)| what).collect();
    out.dedup();
    out
}

/// The findings for `why`.
pub async fn run(kube: &Kube, kind: Kind, ns: &str, name: &str) -> Result<Vec<Finding>> {
    if ns.trim().is_empty() || name.trim().is_empty() {
        bail!("a namespace and a name are needed");
    }
    if kind == Kind::HorizontalPodAutoscaler {
        return hpa_findings(kube, ns, name).await.map_err(|e| anyhow!(short_error(e)));
    }
    let Some(v) = served(kube, KEDA, "scaledobjects").await? else { bail!("KEDA is not installed in this cluster") };
    let path = format!("{}/{}", ns_path(&format!("/apis/{KEDA}/{v}"), ns, "scaledobjects"), encode(name));
    let so = kube.get_value(&path).await.map_err(|e| anyhow!(short_error(e)))?;
    let missing = missing_auths(kube, &v, &so, ns).await;
    let mut out = check_scaled_object(&so, &missing);
    let hpa = s(&so["status"]["hpaName"]);
    if !hpa.is_empty() {
        match hpa_findings(kube, ns, hpa).await {
            Ok(more) => out.extend(more.into_iter().filter(|f| f.check != "keda")),
            // Paused, KEDA deletes it and keeps its name.
            Err(kube::Error::Api(st)) if st.code == 404 && out.iter().any(|f| f.check == "paused") => {}
            Err(kube::Error::Api(st)) if st.code == 404 => out.push(Finding {
                object: format!("horizontalpodautoscaler/{hpa}"),
                check: "gone",
                severity: Severity::Error,
                title: "the autoscaler KEDA made does not exist".into(),
                evidence: vec!["KEDA makes it again when its operator runs".into()],
                next: None,
            }),
            Err(e) => out.push(Finding {
                object: format!("horizontalpodautoscaler/{hpa}"),
                check: "unread",
                severity: Severity::Info,
                title: "the autoscaler KEDA made was not checked".into(),
                evidence: vec![short_error(e)],
                next: None,
            }),
        }
    }
    Ok(out)
}

/// ctrl-k: what is read, and the kubectl commands that show the same.
pub fn explain(c: &Cmds, kind: Kind, ns: &str, name: &str) -> Vec<Item> {
    let nsf = format!("-n {}", q(ns));
    let mut out = vec![note("The autoscaler's conditions and numbers, as its controller wrote them:")];
    if kind == Kind::ScaledObject {
        out.push(c.kubectl(&format!("describe scaledobject {} {nsf}", q(name))));
        out.push(c.kubectl(&format!("get triggerauthentications {nsf}")));
        out.push(note("and the HorizontalPodAutoscaler KEDA made for it:"));
        out.push(c.kubectl(&format!("describe hpa keda-hpa-{} {nsf}", q(name))));
    } else {
        out.push(c.kubectl(&format!("describe hpa {} {nsf}", q(name))));
    }
    out.push(note("its target, the pods of its selector, the other autoscalers, and whether the metrics API answers:"));
    out.push(c.kubectl(&format!("get hpa,pods {nsf}")));
    out.push(c.kubectl("get apiservices v1beta1.metrics.k8s.io"));
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn cond(t: &str, status: &str, reason: &str) -> Value {
        json!({ "type": t, "status": status, "reason": reason, "message": "m" })
    }

    /// An autoscaler of Deployment web (1 to 10) at `now`, with CPU at `cpu`% of 50%.
    fn hpa(now: i64, cpu: Option<i64>, conditions: Vec<Value>) -> Value {
        let current = cpu.map(|c| json!([{ "type": "Resource", "resource": { "name": "cpu", "current": { "averageUtilization": c, "averageValue": "1m" } } }]));
        json!({
            "metadata": { "name": "web" },
            "spec": {
                "scaleTargetRef": { "apiVersion": "apps/v1", "kind": "Deployment", "name": "web" }, "minReplicas": 1, "maxReplicas": 10,
                "metrics": [{ "type": "Resource", "resource": { "name": "cpu", "target": { "type": "Utilization", "averageUtilization": 50 } } }],
            },
            "status": { "currentReplicas": now, "desiredReplicas": now, "currentMetrics": current, "conditions": conditions },
        })
    }

    fn pod(name: &str, requests: Value, ready: &str) -> Value {
        json!({
            "metadata": { "name": name },
            "spec": { "containers": [{ "name": "c", "resources": { "requests": requests } }] },
            "status": { "phase": "Running", "conditions": [cond("Ready", ready, "")] },
        })
    }

    fn world() -> World {
        World {
            target: Lookup::Found(json!({})),
            pods: Ok(vec![pod("a", json!({ "cpu": "1" }), "True")]),
            autoscalers: vec![],
            apis: vec![],
            unread: vec![],
        }
    }

    /// The checks after the headline, and the headline's severity.
    fn checks(f: &[Finding]) -> (Severity, Vec<&'static str>) {
        assert_eq!(f[0].check, "now");
        (f[0].severity, f[1..].iter().map(|f| f.check).collect())
    }

    fn asks(v: &Value) -> Vec<Option<i64>> {
        metrics(v).iter().map(|m| m.asks).collect()
    }

    #[test]
    fn what_each_metric_asks_for() {
        assert_eq!(asks(&hpa(3, Some(100), vec![])), [Some(6)]);
        assert_eq!(asks(&hpa(3, Some(51), vec![])), [Some(3)], "within the tolerance");
        assert_eq!(asks(&hpa(3, Some(55), vec![])), [Some(3)], "just within it");
        assert_eq!(asks(&hpa(3, Some(56), vec![])), [Some(4)]);
        assert_eq!(asks(&hpa(4, Some(20), vec![])), [Some(2)]);
        assert_eq!(asks(&hpa(3, None, vec![])), [None]);
        let mut h = hpa(3, Some(51), vec![]);
        h["spec"]["behavior"] = json!({ "scaleUp": { "tolerance": "0.01" } });
        assert_eq!(asks(&h), [Some(4)], "its own tolerance");
        // Average values, whole values, and the metric that asks for most.
        h["spec"]["metrics"] = json!([
            { "type": "Pods", "pods": { "metric": { "name": "reqs" }, "target": { "type": "AverageValue", "averageValue": "10" } } },
            { "type": "External", "external": { "metric": { "name": "lag" }, "target": { "type": "Value", "value": "100" } } },
            { "type": "ContainerResource", "containerResource": { "name": "cpu", "container": "app", "target": { "type": "Utilization", "averageUtilization": 50 } } },
        ]);
        h["status"]["currentMetrics"] = json!([
            { "type": "External", "external": { "metric": { "name": "lag" }, "current": { "value": "300" } } },
            { "type": "Pods", "pods": { "metric": { "name": "reqs" }, "current": { "averageValue": "20500m" } } },
        ]);
        assert_eq!(asks(&h), [Some(7), Some(9), None]);
        assert_eq!(metrics(&h)[2].text, "cpu of container app unknown of 50%");
    }

    #[test]
    fn why_it_stays_at_its_size() {
        let ok =
            || vec![cond("AbleToScale", "True", "ReadyForNewScale"), cond("ScalingActive", "True", "ValidMetricFound")];
        let f = check(&hpa(3, Some(50), ok()), &world());
        assert_eq!(checks(&f), (Severity::Ok, vec![]));
        assert_eq!(f[0].title, "Deployment web: 3 replicas, wants 3 (1 to 10)");
        let gone = World { target: Lookup::Missing, ..world() };
        assert_eq!(
            checks(&check(&hpa(0, None, vec![cond("AbleToScale", "False", "FailedGetScale")]), &gone)),
            (Severity::Error, vec!["target"])
        );
        let no_metrics = || vec![cond("ScalingActive", "False", "FailedGetResourceMetric")];
        let w = World { pods: Ok(vec![pod("a", json!({}), "True")]), ..world() };
        let f = check(&hpa(1, None, no_metrics()), &w);
        assert_eq!(checks(&f), (Severity::Error, vec!["metrics"]));
        assert_eq!(f[1].evidence[0], "container c has no cpu request");
        assert!(!f[0].title.contains("wants"), "{}", f[0].title);
        let down = World { apis: vec![("metrics.k8s.io", "not served by this cluster".into())], ..world() };
        assert!(check(&hpa(1, None, no_metrics()), &down)[1].title.contains("metrics-server"));
        let custom = check(&hpa(1, None, vec![cond("ScalingActive", "False", "FailedGetPodsMetric")]), &world());
        assert!(custom[1].title.contains("nobody serves"));
        // Two on one target, whatever the controller calls it.
        let mut other = hpa(1, None, vec![]);
        other["metadata"]["name"] = json!("other");
        let two = World { autoscalers: vec![other.clone(), hpa(1, None, vec![])], ..world() };
        assert_eq!(
            checks(&check(&hpa(1, None, vec![cond("ScalingActive", "False", "AmbiguousSelector")]), &two)).1,
            ["two"]
        );
        other["spec"]["scaleTargetRef"]["name"] = json!("else");
        let apart = World { autoscalers: vec![other], ..world() };
        assert_eq!(checks(&check(&hpa(3, Some(50), ok()), &apart)).1, Vec::<&str>::new());
    }

    #[test]
    fn what_holds_it() {
        let held = check(&hpa(10, Some(100), vec![cond("ScalingLimited", "True", "TooManyReplicas")]), &world());
        assert_eq!(checks(&held), (Severity::Warn, vec!["maximum"]));
        assert_eq!(held[1].evidence[0], "the metrics ask for 20");
        let low = check(&hpa(1, Some(10), vec![cond("ScalingLimited", "True", "TooFewReplicas")]), &world());
        assert_eq!(checks(&low), (Severity::Ok, vec!["minimum"]));
        let waits = check(&hpa(4, Some(10), vec![cond("AbleToScale", "True", "ScaleDownStabilized")]), &world());
        assert!(waits[1].title.contains("300s before scaling down"), "{}", waits[1].title);
        let mut off = hpa(4, Some(10), vec![]);
        off["spec"]["behavior"] = json!({ "scaleDown": { "selectPolicy": "Disabled" } });
        assert_eq!(checks(&check(&off, &world())).1, ["disabled"]);
        assert_eq!(checks(&check(&hpa(3, Some(51), vec![]), &world())).1, ["tolerance"]);
        let w = World {
            pods: Ok(vec![pod("a", json!({ "cpu": "1" }), "False"), pod("b", json!({ "cpu": "1" }), "True")]),
            ..world()
        };
        assert_eq!(checks(&check(&hpa(2, Some(50), vec![]), &w)), (Severity::Warn, vec!["pods"]));
        let mut evicted = pod("old", json!({ "cpu": "1" }), "False");
        evicted["status"]["phase"] = json!("Failed");
        let w = World { pods: Ok(vec![evicted, pod("b", json!({ "cpu": "1" }), "True")]), ..world() };
        assert_eq!(checks(&check(&hpa(1, Some(50), vec![]), &w)), (Severity::Ok, vec![]));
        let w = World { unread: vec!["its pods: forbidden".into()], ..world() };
        assert_eq!(checks(&check(&hpa(1, Some(50), vec![]), &w)), (Severity::Ok, vec!["unread"]));
        // At zero: by hand, by itself, or by KEDA.
        let zero = || vec![cond("ScalingActive", "False", "ScalingDisabled")];
        assert_eq!(checks(&check(&hpa(0, None, zero()), &world())), (Severity::Warn, vec!["zero"]));
        assert_eq!(
            checks(&check(&hpa(0, None, vec![cond("ScaledToZero", "True", "ScaledToZero")]), &world())),
            (Severity::Ok, vec!["zero"])
        );
        let mut keda = hpa(0, None, zero());
        keda["metadata"]["ownerReferences"] = json!([{ "kind": "ScaledObject", "name": "web" }]);
        assert_eq!(checks(&check(&keda, &world())), (Severity::Ok, vec!["zero", "keda"]));
        assert!(hand_note("Deployment", "web", &[keda]).unwrap().starts_with("KEDA ScaledObject web"));
    }

    #[test]
    fn requests_the_metric_needs() {
        let h = hpa(1, None, vec![]);
        assert!(without_request(&h, &[pod("a", json!({ "cpu": "1" }), "True")]).is_empty());
        let mut whole = pod("a", json!({}), "True");
        assert_eq!(without_request(&h, &[whole.clone(), whole.clone()]).len(), 1, "said once");
        whole["spec"]["resources"] = json!({ "requests": { "cpu": "1" } });
        assert!(without_request(&h, &[whole]).is_empty(), "set for the whole pod");
        let mut value = h;
        value["spec"]["metrics"][0]["resource"]["target"] = json!({ "type": "AverageValue", "averageValue": "1" });
        assert!(without_request(&value, &[pod("a", json!({}), "True")]).is_empty(), "not a percentage");
    }

    #[test]
    fn scaled_objects() {
        let so = |ann: Value, conditions: Vec<Value>| {
            json!({
                "metadata": { "name": "web", "annotations": ann },
                "spec": { "scaleTargetRef": { "name": "web" }, "maxReplicaCount": 3, "triggers": [{ "type": "cron" }] },
                "status": { "conditions": conditions },
            })
        };
        let ready = || vec![cond("Ready", "True", ""), cond("Active", "True", "")];
        let f = check_scaled_object(&so(Value::Null, ready()), &[]);
        assert_eq!(checks(&f), (Severity::Ok, vec![]));
        assert_eq!(f[0].title, "Deployment web: 0 to 3 replicas, by KEDA");
        assert_eq!(
            checks(&check_scaled_object(&so(Value::Null, ready()), &["TriggerAuthentication x/y".into()])),
            (Severity::Error, vec!["auth"])
        );
        assert_eq!(checks(&check_scaled_object(&so(Value::Null, vec![]), &[])).1, ["ready"], "nobody looked at it");
        let paused = json!({ "autoscaling.keda.sh/paused-replicas": "0" });
        assert_eq!(check_scaled_object(&so(paused, ready()), &[])[1].title, "paused at 0 replicas");
        assert_eq!(
            checks(&check_scaled_object(&so(json!({ "autoscaling.keda.sh/paused": "false" }), ready()), &[])).1,
            Vec::<&str>::new()
        );
        let idle = vec![cond("Ready", "True", ""), cond("Active", "False", "")];
        assert_eq!(checks(&check_scaled_object(&so(Value::Null, idle), &[])), (Severity::Ok, vec!["active"]));
        let idle = || vec![cond("Ready", "True", ""), cond("Active", "False", "")];
        let paused = json!({ "autoscaling.keda.sh/paused-replicas": "5" });
        assert_eq!(checks(&check_scaled_object(&so(paused, idle()), &[])).1, ["paused"]);
        let mut low = so(Value::Null, idle());
        low["spec"]["minReplicaCount"] = json!(2);
        low["spec"]["idleReplicaCount"] = json!(0);
        let f = check_scaled_object(&low, &[]);
        assert!(f[1].title.ends_with("stays at 0") && f[0].title.contains("2 to 3 replicas"), "{}", f[0].title);
        let mut sick = so(Value::Null, ready());
        sick["status"]["health"] =
            json!({ "s0-redis": { "status": "Failing", "numberOfFailures": 4 }, "s1": { "status": "Happy" } });
        assert_eq!(checks(&check_scaled_object(&sick, &[])).1, ["trigger"]);
    }

    #[test]
    fn workloads_and_the_doctor() {
        let max = hpa(10, Some(100), vec![cond("ScalingLimited", "True", "TooManyReplicas")]);
        assert!(on_workload("Deployment", "web", std::slice::from_ref(&max)).unwrap().1.contains("maximum of 10"));
        assert!(on_workload("StatefulSet", "web", &[max]).is_none());
        let broken = hpa(1, None, vec![cond("ScalingActive", "False", "FailedGetResourceMetric")]);
        assert!(doctor(&broken).is_some() && on_workload("Deployment", "web", &[broken]).is_some());
        let stuck = hpa(1, None, vec![cond("AbleToScale", "False", "FailedUpdateScale")]);
        assert!(on_workload("Deployment", "web", &[hpa(1, None, vec![]), stuck]).unwrap().1.contains("cannot work"));
        let off = hpa(0, None, vec![cond("ScalingActive", "False", "ScalingDisabled")]);
        assert!(doctor(&off).is_none() && on_workload("Deployment", "web", std::slice::from_ref(&off)).is_none());
        assert!(hand_note("Deployment", "web", &[off]).unwrap().contains("(1 to 10)"));
    }
}
