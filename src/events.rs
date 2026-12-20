//! Events: a table of them, newest first, and a count of recent warnings per
//! pod for the warning marker in pod lists.

use std::collections::HashMap;

use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

use crate::k8s::{Column, Kube, Row, TableData, age_string, parse_time, url_escape};

/// Pod warnings older than this no longer mark the pod.
const WARN_WINDOW_MINUTES: i64 = 60;

/// What an events view shows.
#[derive(Clone, Debug, PartialEq)]
pub struct EventQuery {
    pub namespace: Option<String>,
    pub warnings_only: bool,
    /// Only events about this object: (kind, name).
    pub object: Option<(String, String)>,
}

/// When an event last happened. Events recorded through events.k8s.io (the
/// scheduler's, for one) have no `lastTimestamp`: a repeated one keeps its
/// first `eventTime` and moves `series.lastObservedTime`, as kubectl reads it.
pub(crate) fn event_time(e: &Value) -> Option<Timestamp> {
    [&e["series"]["lastObservedTime"], &e["lastTimestamp"], &e["eventTime"], &e["firstTimestamp"]]
        .iter()
        .find_map(|v| v.as_str().and_then(parse_time))
        .or_else(|| e["metadata"]["creationTimestamp"].as_str().and_then(parse_time))
}

/// How many times an event happened: `count`, or `series.count` for one
/// recorded through events.k8s.io; at least 1.
pub(crate) fn event_count(e: &Value) -> i64 {
    e["count"].as_i64().filter(|c| *c > 0).or_else(|| e["series"]["count"].as_i64()).unwrap_or(1).max(1)
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

async fn fetch(kube: &Kube, ns: Option<&str>, fields: &[String]) -> Result<Vec<Value>> {
    let mut path = match ns {
        Some(ns) => format!("/api/v1/namespaces/{ns}/events"),
        None => "/api/v1/events".into(),
    };
    if !fields.is_empty() {
        path.push_str(&format!("?fieldSelector={}", url_escape(&fields.join(","))));
    }
    let req = http::Request::get(path).body(Vec::new())?;
    let v: Value = serde_json::from_str(&kube.client.request_text(req).await?)?;
    Ok(v["items"].as_array().cloned().unwrap_or_default())
}

/// Events about one object.
pub async fn for_object(kube: &Kube, ns: Option<&str>, kind: &str, name: &str) -> Result<Vec<Value>> {
    let fields = [format!("involvedObject.kind={kind}"), format!("involvedObject.name={name}")];
    fetch(kube, ns, &fields).await
}

/// Events in a namespace with one reason (`FailedCreate`).
pub async fn with_reason(kube: &Kube, ns: &str, reason: &str) -> Result<Vec<Value>> {
    fetch(kube, Some(ns), &[format!("reason={reason}")]).await
}

pub async fn list(kube: &Kube, q: &EventQuery) -> Result<TableData> {
    let mut fields = Vec::new();
    if q.warnings_only {
        fields.push("type=Warning".to_string());
    }
    if let Some((kind, name)) = &q.object {
        fields.push(format!("involvedObject.kind={kind}"));
        fields.push(format!("involvedObject.name={name}"));
    }
    let items = fetch(kube, q.namespace.as_deref(), &fields).await?;
    Ok(table(&items, q.namespace.is_none()))
}

/// Events as a table, newest first.
pub fn table(items: &[Value], all_namespaces: bool) -> TableData {
    let mut evs: Vec<(Option<Timestamp>, &Value)> = items.iter().map(|e| (event_time(e), e)).collect();
    evs.sort_by_key(|e| std::cmp::Reverse(e.0));
    let rows = evs
        .into_iter()
        .map(|(t, e)| {
            let obj = &e["involvedObject"];
            let ns = e["metadata"]["namespace"].as_str().map(str::to_string);
            let mut cells = Vec::new();
            if all_namespaces {
                cells.push(ns.clone().unwrap_or_default());
            }
            cells.extend([
                t.map(age_string).unwrap_or_default(),
                s(&e["type"]).to_string(),
                s(&e["reason"]).to_string(),
                format!("{}/{}", s(&obj["kind"]), s(&obj["name"])),
                event_count(e).to_string(),
                s(&e["message"]).trim().replace('\n', " "),
            ]);
            Row { name: s(&e["metadata"]["name"]).to_string(), namespace: ns, created: t, cells, ..Default::default() }
        })
        .collect();
    let mut names = vec![];
    if all_namespaces {
        names.push("NAMESPACE");
    }
    names.extend(["LAST SEEN", "TYPE", "REASON", "OBJECT", "COUNT", "MESSAGE"]);
    TableData { columns: names.into_iter().map(|n| Column { name: n.into(), priority: 0 }).collect(), rows }
}

/// Warning events per pod in the last hour: (namespace, pod) → how many.
pub async fn pod_warnings(kube: &Kube, ns: Option<&str>) -> Result<HashMap<(Option<String>, String), i64>> {
    let set = crate::k8s::namespaces(ns);
    if set.len() < 2 {
        return pod_warnings_one(kube, ns).await;
    }
    // Several namespaces: each one's events (a user may read only these), merged;
    // a namespace that fails just has no marks.
    let mut all = futures::future::join_all(set.iter().map(|n| pod_warnings_one(kube, Some(n)))).await;
    if all.iter().all(|w| w.is_err()) {
        return all.pop().unwrap_or_else(|| Ok(HashMap::new()));
    }
    let mut out = HashMap::new();
    for w in all.into_iter().flatten() {
        out.extend(w);
    }
    Ok(out)
}

async fn pod_warnings_one(kube: &Kube, ns: Option<&str>) -> Result<HashMap<(Option<String>, String), i64>> {
    let key = ns.map(str::to_string);
    if let Some((at, w)) = kube.pod_warnings.lock().unwrap().get(&key)
        && at.elapsed() < WARN_TTL
    {
        return Ok(w.clone());
    }
    let fields = ["type=Warning".to_string(), "involvedObject.kind=Pod".to_string()];
    let items = fetch(kube, ns, &fields).await?;
    let w = count_warnings(&items, Timestamp::now());
    kube.pod_warnings.lock().unwrap().insert(key, (std::time::Instant::now(), w.clone()));
    Ok(w)
}

/// Pod warning counts by namespace scope (None = all), shared by the clones
/// of one [`Kube`].
pub type WarnCache = std::sync::Arc<
    std::sync::Mutex<HashMap<Option<String>, (std::time::Instant, HashMap<(Option<String>, String), i64>)>>,
>;

/// How long the pod list reuses its warning counts. They cover the last
/// [`WARN_WINDOW_MINUTES`], so 30s late changes little, while listing every
/// warning event of the cluster on each refresh of a pod list costs a lot.
const WARN_TTL: std::time::Duration = std::time::Duration::from_secs(30);

fn count_warnings(items: &[Value], now: Timestamp) -> HashMap<(Option<String>, String), i64> {
    let since = now - SignedDuration::from_mins(WARN_WINDOW_MINUTES);
    let mut out = HashMap::new();
    for e in items {
        if event_time(e).is_none_or(|t| t < since) {
            continue;
        }
        let obj = &e["involvedObject"];
        let key = (obj["namespace"].as_str().map(str::to_string), s(&obj["name"]).to_string());
        *out.entry(key).or_default() += event_count(e);
    }
    out
}

/// Add a WARN column to a pod table: recent warning events per pod, blank when none.
pub fn add_warn_column(data: &mut TableData, warnings: &HashMap<(Option<String>, String), i64>) {
    let at = data.columns.iter().position(|c| c.name == "STATUS").map(|i| i + 1).unwrap_or(data.columns.len());
    data.columns.insert(at, Column { name: "WARN".into(), priority: 0 });
    for r in &mut data.rows {
        let n = warnings.get(&(r.namespace.clone(), r.name.clone())).copied().unwrap_or(0);
        let cell = if n > 0 { format!("⚠ {n}") } else { String::new() };
        if r.cells.len() >= at {
            r.cells.insert(at, cell);
        }
    }
}

/// `Kind/name` from an events row's OBJECT cell.
pub fn object_of(columns: &[Column], row: &Row) -> Option<(String, String)> {
    let i = columns.iter().position(|c| c.name == "OBJECT")?;
    let (kind, name) = row.cells.get(i)?.split_once('/')?;
    (!kind.is_empty() && !name.is_empty()).then(|| (kind.to_string(), name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(name: &str, kind: &str, obj: &str, ty: &str, last: &str, count: i64) -> Value {
        serde_json::json!({
            "metadata": {"name": name, "namespace": "apps"},
            "involvedObject": {"kind": kind, "name": obj, "namespace": "apps"},
            "type": ty, "reason": "BackOff", "message": "back-off\n", "count": count, "lastTimestamp": last
        })
    }

    #[test]
    fn newest_first_with_object() {
        let items = [
            ev("a", "Pod", "web-1", "Normal", "2026-01-01T00:00:00Z", 1),
            ev("b", "Pod", "web-2", "Warning", "2026-01-01T01:00:00Z", 3),
        ];
        let t = table(&items, false);
        assert_eq!(t.rows[0].name, "b");
        assert_eq!(&t.rows[0].cells[1..], ["Warning", "BackOff", "Pod/web-2", "3", "back-off"]);
        assert_eq!(object_of(&t.columns, &t.rows[0]), Some(("Pod".into(), "web-2".into())));
    }

    #[test]
    fn series_events_count_from_their_last_observation() {
        // The scheduler's events come through events.k8s.io: no lastTimestamp
        // or count, the first eventTime, and a series that moves on.
        let e = serde_json::json!({
            "metadata": {"name": "s", "namespace": "apps"},
            "involvedObject": {"kind": "Pod", "name": "web-1", "namespace": "apps"},
            "type": "Warning", "reason": "FailedScheduling", "message": "0/3 nodes",
            "eventTime": "2026-01-01T00:00:00.000000Z",
            "series": {"count": 7, "lastObservedTime": "2026-01-01T01:55:00.000000Z"}
        });
        assert_eq!(event_time(&e), "2026-01-01T01:55:00Z".parse().ok());
        assert_eq!(event_count(&e), 7);
        let now: Timestamp = "2026-01-01T02:00:00Z".parse().unwrap();
        assert_eq!(count_warnings(std::slice::from_ref(&e), now).get(&(Some("apps".into()), "web-1".into())), Some(&7));
        assert_eq!(table(std::slice::from_ref(&e), false).rows[0].cells[4], "7");
    }

    #[test]
    fn counts_recent_pod_warnings() {
        let now: Timestamp = "2026-01-01T02:00:00Z".parse().unwrap();
        let items = [
            ev("a", "Pod", "web-1", "Warning", "2026-01-01T01:30:00Z", 4),
            ev("b", "Pod", "web-1", "Warning", "2026-01-01T01:50:00Z", 1),
            ev("c", "Pod", "web-2", "Warning", "2026-01-01T00:10:00Z", 9),
        ];
        let w = count_warnings(&items, now);
        assert_eq!(w.get(&(Some("apps".into()), "web-1".into())), Some(&5));
        assert_eq!(w.get(&(Some("apps".into()), "web-2".into())), None);

        let mut data = TableData {
            columns: ["NAME", "STATUS", "AGE"].map(|n| Column { name: n.into(), priority: 0 }).to_vec(),
            rows: vec![Row {
                name: "web-1".into(),
                namespace: Some("apps".into()),
                cells: vec!["web-1".into(), "Running".into(), "5m".into()],
                ..Default::default()
            }],
        };
        add_warn_column(&mut data, &w);
        assert_eq!(data.rows[0].cells, ["web-1", "Running", "⚠ 5", "5m"]);
    }
}
