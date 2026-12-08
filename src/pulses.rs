//! Pulses: a live dashboard of the cluster. Every few seconds count how many
//! objects of each kind are healthy, and keep a short history for trends.

use std::collections::VecDeque;

use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

use crate::k8s::{Kube, parse_time};

/// Samples kept for the trend lines (5 s apart: 10 minutes).
pub const HISTORY: usize = 120;

/// One kind's counts in a sample.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Count {
    pub ok: usize,
    pub total: usize,
}

impl Count {
    pub fn faults(&self) -> usize {
        self.total - self.ok
    }
}

/// The kinds on the dashboard: (title, resource to open, API path without namespace).
pub const KINDS: [(&str, &str, &str); 8] = [
    ("Pods", "pods", "/api/v1/{ns}pods"),
    ("Deployments", "deployments", "/apis/apps/v1/{ns}deployments"),
    ("StatefulSets", "statefulsets", "/apis/apps/v1/{ns}statefulsets"),
    ("DaemonSets", "daemonsets", "/apis/apps/v1/{ns}daemonsets"),
    ("Jobs", "jobs", "/apis/batch/v1/{ns}jobs"),
    ("PVCs", "persistentvolumeclaims", "/api/v1/{ns}persistentvolumeclaims"),
    ("Nodes", "nodes", "/api/v1/nodes"),
    ("Events", "events", "/api/v1/{ns}events"),
];

#[derive(Clone, Debug, Default)]
pub struct Sample {
    /// One per KINDS entry; `None` when that list failed (e.g. no permission).
    pub counts: Vec<Option<Count>>,
}

/// Is this object healthy? Events count as "ok" unless they are recent warnings.
pub fn healthy(kind: &str, o: &Value, now: Timestamp) -> bool {
    let st = &o["status"];
    let int = |v: &Value| v.as_i64().unwrap_or(0);
    match kind {
        "Pods" => match st["phase"].as_str() {
            Some("Succeeded") => true,
            Some("Running") => st["containerStatuses"].as_array().is_some_and(|c| c.iter().all(|c| c["ready"] == true)),
            _ => false,
        },
        "Deployments" | "StatefulSets" => int(&st["readyReplicas"]) >= o["spec"]["replicas"].as_i64().unwrap_or(1),
        "DaemonSets" => int(&st["numberReady"]) >= int(&st["desiredNumberScheduled"]),
        "Jobs" => int(&st["failed"]) == 0 || int(&st["succeeded"]) > 0,
        "PVCs" => st["phase"] == "Bound",
        "Nodes" => {
            st["conditions"].as_array().into_iter().flatten().any(|c| c["type"] == "Ready" && c["status"] == "True")
        }
        "Events" => {
            let recent = ["lastTimestamp", "eventTime", "firstTimestamp"]
                .iter()
                .find_map(|k| o[*k].as_str().and_then(parse_time))
                .is_some_and(|t| t > now - SignedDuration::from_mins(5));
            !(o["type"] == "Warning" && recent)
        }
        _ => true,
    }
}

pub async fn sample(kube: &Kube, ns: Option<&str>) -> Sample {
    let scope = ns.map(|n| format!("namespaces/{n}/")).unwrap_or_default();
    let now = Timestamp::now();
    let get = |path: String| async move {
        let req = http::Request::get(path).body(Vec::new()).ok()?;
        serde_json::from_str::<Value>(&kube.client.request_text(req).await.ok()?).ok()
    };
    let futs = KINDS.iter().map(|(title, _, path)| {
        let path = path.replace("{ns}", &scope);
        async move {
            if *title == "Events" {
                return events(get, &path, now).await;
            }
            let v = get(path).await?;
            let items = v["items"].as_array()?;
            Some(Count { ok: items.iter().filter(|o| healthy(title, o, now)).count(), total: items.len() })
        }
    });
    Sample { counts: futures::future::join_all(futs).await }
}

/// Events are the longest list and only their warnings matter: count all of
/// them from one item and the server's `remainingItemCount`, and download
/// only the warnings.
async fn events<F, Fut>(get: F, path: &str, now: Timestamp) -> Option<Count>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Option<Value>>,
{
    let (all, warnings) =
        futures::join!(get(format!("{path}?limit=1")), get(format!("{path}?fieldSelector=type%3DWarning")));
    let all = all?;
    let total = all["items"].as_array().map_or(0, Vec::len)
        + all["metadata"]["remainingItemCount"].as_u64().unwrap_or(0) as usize;
    let faults = warnings?["items"].as_array()?.iter().filter(|o| !healthy("Events", o, now)).count();
    Some(Count { ok: total.saturating_sub(faults), total: total.max(faults) })
}

/// Fault counts of one kind over the history, oldest first, for a sparkline.
pub fn fault_trend(history: &VecDeque<Sample>, kind: usize) -> Vec<f64> {
    history.iter().map(|s| s.counts.get(kind).cloned().flatten().map(|c| c.faults() as f64).unwrap_or(0.0)).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn judges_health() {
        let now: Timestamp = "2026-01-01T00:10:00Z".parse().unwrap();
        let pod =
            |phase: &str, ready: bool| json!({"status": {"phase": phase, "containerStatuses": [{"ready": ready}]}});
        assert!(healthy("Pods", &pod("Running", true), now));
        assert!(!healthy("Pods", &pod("Running", false), now));
        assert!(!healthy("Pods", &pod("Pending", false), now));
        assert!(healthy("Pods", &pod("Succeeded", false), now));
        assert!(!healthy("Deployments", &json!({"spec": {"replicas": 3}, "status": {"readyReplicas": 2}}), now));
        assert!(healthy("Deployments", &json!({"spec": {"replicas": 0}, "status": {}}), now));
        assert!(!healthy("Jobs", &json!({"status": {"failed": 2}}), now));
        assert!(!healthy("PVCs", &json!({"status": {"phase": "Pending"}}), now));
        let ev = |t: &str| json!({"type": "Warning", "lastTimestamp": t});
        assert!(!healthy("Events", &ev("2026-01-01T00:08:00Z"), now));
        assert!(healthy("Events", &ev("2026-01-01T00:01:00Z"), now));
        let mut h = VecDeque::new();
        h.push_back(Sample { counts: vec![Some(Count { ok: 1, total: 3 })] });
        h.push_back(Sample { counts: vec![None] });
        assert_eq!(fault_trend(&h, 0), [2.0, 0.0]);
    }
}
