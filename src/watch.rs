//! Live lists: after a list, watch it from the list's `resourceVersion`
//! (`kubectl get -w`), as Table rows, so each change updates one row instead
//! of listing everything again.
//!
//! [`run`] watches one target (a resource in one namespace, or all) and sends
//! batches of [`Change`]s; [`apply`] puts them into the table the list made.
//! When a watch ends ([`End`]) the caller lists again and watches anew.

use std::time::Duration;

use futures::{AsyncBufReadExt, StreamExt};
use serde_json::Value;

use crate::k8s::{Column, Kube, ListQuery, Resource, Row, TableData, encode};

/// One watch: what to watch and from which version, and how its rows are
/// shaped to fit the table the list made.
#[derive(Clone, Debug)]
pub struct Target {
    pub resource: Resource,
    /// One namespace, or `None` for all (or a cluster-scoped kind).
    pub namespace: Option<String>,
    pub label_selector: Option<String>,
    pub field_selector: Option<String>,
    pub resource_version: String,
    /// The workloads view: the kind, and the columns its own list had (rows
    /// are mapped to the shared KIND/NAME/READY/... columns).
    pub workload: Option<(String, Vec<Column>)>,
}

impl Target {
    /// Targets for a list: one per namespace it was read from.
    pub fn for_list(q: &ListQuery, versions: crate::k8s::Versions) -> Vec<Target> {
        versions
            .into_iter()
            .map(|(namespace, resource_version)| Target {
                resource: q.resource.clone(),
                namespace,
                label_selector: q.label_selector.clone(),
                field_selector: q.field_selector.clone(),
                resource_version,
                workload: None,
            })
            .collect()
    }

    /// The watch request (also shown by `ctrl-k`).
    pub fn path(&self, timeout: u64) -> String {
        let mut params = vec![
            "watch=1".to_string(),
            format!("resourceVersion={}", encode(&self.resource_version)),
            "allowWatchBookmarks=true".to_string(),
            format!("timeoutSeconds={timeout}"),
        ];
        if let Some(l) = &self.label_selector {
            params.push(format!("labelSelector={}", encode(l)));
        }
        if let Some(f) = &self.field_selector {
            params.push(format!("fieldSelector={}", encode(f)));
        }
        format!("{}?{}", self.resource.base_path(self.namespace.as_deref()), params.join("&"))
    }
}

/// How a table's rows look, so watched rows match the listed ones.
#[derive(Clone, Debug, Default)]
pub struct Shape {
    /// The table has a NAMESPACE column first (all namespaces, or a set).
    pub ns_column: bool,
}

/// One row's change.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Added or modified: put it in place of the row with its key, or add it.
    Upsert(Row),
    Delete {
        namespace: Option<String>,
        name: String,
    },
    /// The server's columns differ from the list's: list again.
    Columns,
}

/// Why a watch ended.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    /// The server closed it (its timeout): list again and watch.
    Closed,
    /// 410 Gone: the version is too old. List again.
    Gone,
    /// The server refuses to watch (403) or sends no Table rows: poll instead.
    Unsupported(String),
    /// The connection failed: try again after a while.
    Failed(String),
}

/// Watch `t` until it ends, sending each batch of changes through `send`
/// (which returns false when nobody listens any more).
pub async fn run(
    kube: &Kube,
    t: &Target,
    columns: &[Column],
    shape: &Shape,
    send: impl Fn(Vec<Change>) -> bool,
) -> End {
    // Spread over 270-330s, so watches started together do not end together.
    let timeout = 270 + (std::process::id() as u64 + t.resource_version.len() as u64 * 7) % 61;
    let accept = "application/json;as=Table;v=v1;g=meta.k8s.io,application/json";
    let req = match http::Request::get(t.path(timeout)).header(http::header::ACCEPT, accept).body(Vec::new()) {
        Ok(r) => r,
        Err(e) => return End::Failed(e.to_string()),
    };
    let body = match kube.stream.request_stream(req).await {
        Ok(b) => b,
        Err(kube::Error::Api(s)) if s.code == 410 => return End::Gone,
        Err(kube::Error::Api(s)) if s.code == 403 || s.code == 405 => {
            return End::Unsupported(format!("watch refused: {}", s.message));
        }
        Err(e) => return End::Failed(e.to_string()),
    };
    // The server keeps a watch open until its timeout (minutes); one that ends
    // at once (a proxy that cuts streams) is a failure, so the caller waits
    // before listing again instead of asking the API server in a loop.
    let opened = tokio::time::Instant::now();
    let mut lines = body.lines().ready_chunks(512);
    while let Some(chunk) = lines.next().await {
        let mut changes = Vec::new();
        for line in chunk {
            let line = match line {
                Ok(l) => l,
                Err(e) => return End::Failed(e.to_string()),
            };
            if line.trim().is_empty() {
                continue;
            }
            match parse_event(&line, columns, shape, t.workload.as_ref()) {
                Ok(Some(c)) => changes.extend(c),
                Ok(None) => {}
                Err(end) => {
                    if !changes.is_empty() {
                        send(changes);
                    }
                    return end;
                }
            }
        }
        if !changes.is_empty() && !send(changes) {
            return End::Closed;
        }
        // Batches at most every 100ms: a big rollout redraws a few times a second.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if opened.elapsed() < ENDED_AT_ONCE {
        return End::Failed("the watch ended at once".into());
    }
    End::Closed
}

/// A watch that ends sooner than this ended before its timeout.
const ENDED_AT_ONCE: Duration = Duration::from_secs(10);

/// A watch that ran this long before it failed was working: the callers count
/// failures from zero again. Rows alone do not tell, as a stream cut a few
/// seconds in delivers some before it ends.
pub const HEALTHY: Duration = Duration::from_secs(60);

/// One watch event line: its changes, nothing (a bookmark), or why to stop.
fn parse_event(
    line: &str,
    columns: &[Column],
    shape: &Shape,
    workload: Option<&(String, Vec<Column>)>,
) -> std::result::Result<Option<Vec<Change>>, End> {
    let ev: Value = serde_json::from_str(line).map_err(|e| End::Failed(format!("a watch event: {e}")))?;
    let obj = &ev["object"];
    match ev["type"].as_str().unwrap_or_default() {
        "BOOKMARK" => return Ok(None),
        "ERROR" => {
            return Err(match obj["code"].as_i64() {
                Some(410) => End::Gone,
                _ => End::Failed(obj["message"].as_str().unwrap_or("watch error").to_string()),
            });
        }
        "ADDED" | "MODIFIED" | "DELETED" => {}
        other => return Err(End::Failed(format!("unknown watch event {other:?}"))),
    }
    if obj["kind"] != "Table" {
        return Err(End::Unsupported("the server sends no table rows when watching".into()));
    }
    let table = crate::k8s::parse_table(obj);
    // Column definitions come with the first event only; compare them then.
    if !table.columns.is_empty() && !same_columns(&table.columns, columns, shape, workload) {
        return Ok(Some(vec![Change::Columns]));
    }
    let deleted = ev["type"] == "DELETED";
    let changes = table
        .rows
        .into_iter()
        .map(|r| {
            if deleted {
                Change::Delete { namespace: r.namespace, name: r.name }
            } else {
                Change::Upsert(shape_row(r, shape, workload))
            }
        })
        .collect();
    Ok(Some(changes))
}

/// Whether a watch event's columns are the ones the table was listed with.
fn same_columns(got: &[Column], listed: &[Column], shape: &Shape, workload: Option<&(String, Vec<Column>)>) -> bool {
    let names = |c: &[Column]| c.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
    match workload {
        // The workloads table has its own columns; compare with the kind's list.
        Some((_, kind_cols)) => {
            let mut want = names(kind_cols);
            if want.first().is_some_and(|n| n == "NAMESPACE") {
                want.remove(0);
            }
            names(got) == want
        }
        None => {
            let mut want = names(listed);
            if shape.ns_column && want.first().is_some_and(|n| n == "NAMESPACE") {
                want.remove(0);
            }
            names(got) == want
        }
    }
}

/// A watched row made like the listed ones: the NAMESPACE cell, and for
/// workloads the shared columns.
fn shape_row(mut r: Row, shape: &Shape, workload: Option<&(String, Vec<Column>)>) -> Row {
    match workload {
        Some((kind, kind_cols)) => {
            if kind_cols.first().is_some_and(|c| c.name == "NAMESPACE") {
                r.cells.insert(0, r.namespace.clone().unwrap_or_default());
            }
            let t = TableData { columns: kind_cols.clone(), rows: Vec::new() };
            let mut row = crate::workloads::row(kind, &t, &r);
            if shape.ns_column {
                row.cells.insert(0, row.namespace.clone().unwrap_or_default());
            }
            row
        }
        None => {
            if shape.ns_column {
                r.cells.insert(0, r.namespace.clone().unwrap_or_default());
            }
            r
        }
    }
}

/// Put changes into a table (the rows as listed, before WARN or CPU/MEM).
/// Rows are keyed by namespace and name, and for workloads (`kind`) by the
/// KIND cell too. Returns false when the table must be listed again.
pub fn apply(table: &mut TableData, changes: Vec<Change>, kind: Option<&str>) -> bool {
    let kind_at = kind.and_then(|_| table.columns.iter().position(|c| c.name == "KIND"));
    let same = |r: &Row, ns: &Option<String>, name: &str| {
        r.namespace == *ns && r.name == name && kind_at.is_none_or(|i| r.cells.get(i).map(String::as_str) == kind)
    };
    for c in changes {
        match c {
            Change::Columns => return false,
            Change::Upsert(row) => match table.rows.iter_mut().find(|r| same(r, &row.namespace, &row.name)) {
                Some(r) => *r = row,
                // Where the server lists it: by namespace and name (workloads: kind first).
                None => {
                    let key = |r: &Row| (r.namespace.clone(), kind_at.map(|i| kind_order(r, i)), r.name.clone());
                    let new = key(&row);
                    let at = table.rows.iter().position(|r| key(r) > new).unwrap_or(table.rows.len());
                    table.rows.insert(at, row);
                }
            },
            Change::Delete { namespace, name } => table.rows.retain(|r| !same(r, &namespace, &name)),
        }
    }
    true
}

/// A workload row's place among the kinds, as the workloads view orders them.
fn kind_order(r: &Row, kind_at: usize) -> usize {
    let kind = r.cells.get(kind_at).map(String::as_str).unwrap_or_default();
    crate::workloads::KINDS.iter().position(|(k, _)| *k == kind).unwrap_or(crate::workloads::KINDS.len())
}

/// Whether [`refresh_ages`] would change a cell: an AGE it keeps that now
/// reads differently.
pub fn ages_stale(table: &TableData) -> bool {
    let Some(i) = table.columns.iter().position(|c| c.name == "AGE") else { return false };
    let now = jiff::Timestamp::now();
    table.rows.iter().any(|r| match (r.created, r.cells.get(i)) {
        (Some(t), Some(cell)) => {
            let secs = now.duration_since(t).as_secs().max(0);
            is_age(cell, secs) && *cell != human_duration(secs)
        }
        _ => false,
    })
}

/// AGE worked out from each row's creation time, so a quiet live list keeps
/// counting. Only a cell that already says the time since creation: a CRD's
/// Age column may read another field.
pub fn refresh_ages(table: &mut TableData) {
    let Some(i) = table.columns.iter().position(|c| c.name == "AGE") else { return };
    for r in &mut table.rows {
        if let (Some(t), Some(cell)) = (r.created, r.cells.get_mut(i)) {
            // A clock behind the API server's makes a new object's age negative: 0s.
            let secs = jiff::Timestamp::now().duration_since(t).as_secs().max(0);
            if is_age(cell, secs) {
                *cell = human_duration(secs);
            }
        }
    }
}

/// Whether `cell` reads about `secs` (as printed, rounded down to its units).
fn is_age(cell: &str, secs: i64) -> bool {
    // Written by the server for a creation time ahead of its clock.
    if cell == "<invalid>" {
        return true;
    }
    let Some(shown) = crate::app::age_secs(cell) else { return false };
    let secs = secs.max(0) as u64;
    shown.abs_diff(secs) <= secs / 5 + 120
}

/// A duration as kubectl prints ages (`45s`, `5m30s`, `3h12m`, `5d20h`, `2y30d`).
pub fn human_duration(secs: i64) -> String {
    if secs < -1 {
        return "<invalid>".into();
    }
    let s = secs.max(0);
    let (m, h, d) = (s / 60, s / 3600, s / 86400);
    let pair = |a: i64, ua: &str, b: i64, ub: &str| if b == 0 { format!("{a}{ua}") } else { format!("{a}{ua}{b}{ub}") };
    match () {
        _ if s < 120 => format!("{s}s"),
        _ if m < 10 => pair(m, "m", s % 60, "s"),
        _ if m < 180 => format!("{m}m"),
        _ if h < 8 => pair(h, "h", m % 60, "m"),
        _ if h < 48 => format!("{h}h"),
        _ if h < 24 * 8 => pair(d, "d", h % 24, "h"),
        _ if h < 24 * 365 * 2 => format!("{d}d"),
        _ if h < 24 * 365 * 8 => pair(d / 365, "y", d % 365, "d"),
        _ => format!("{}y", d / 365),
    }
}

/// Whether a list can be watched: the resource allows `watch`.
pub fn watchable(res: &Resource) -> bool {
    res.can("watch")
}

/// The first list and watch request for `ctrl-k`.
pub fn explain_path(q: &ListQuery) -> String {
    let t = Target {
        resource: q.resource.clone(),
        namespace: q.namespace.clone().filter(|_| q.resource.namespaced),
        label_selector: q.label_selector.clone(),
        field_selector: q.field_selector.clone(),
        resource_version: "RV".into(),
        workload: None,
    };
    t.path(300)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(ns: &str, name: &str, status: &str) -> Row {
        Row {
            name: name.into(),
            namespace: Some(ns.into()),
            cells: vec![ns.into(), name.into(), status.into()],
            ..Default::default()
        }
    }

    fn table() -> TableData {
        TableData {
            columns: ["NAMESPACE", "NAME", "STATUS"]
                .iter()
                .map(|n| Column { name: n.to_string(), priority: 0 })
                .collect(),
            rows: vec![row("a", "web-1", "Running"), row("b", "web-1", "Running")],
        }
    }

    #[test]
    fn applies_changes_by_namespace_and_name() {
        let mut t = table();
        let ok = apply(
            &mut t,
            vec![
                Change::Upsert(row("b", "web-1", "Terminating")),
                Change::Upsert(row("a", "web-2", "Pending")),
                Change::Delete { namespace: Some("a".into()), name: "web-1".into() },
                Change::Delete { namespace: Some("a".into()), name: "missing".into() },
            ],
            None,
        );
        assert!(ok);
        let cells: Vec<String> = t.rows.iter().map(|r| r.cells.join(" ")).collect();
        assert_eq!(cells, ["a web-2 Pending", "b web-1 Terminating"], "new rows where the server lists them");
        assert!(!apply(&mut t, vec![Change::Columns], None), "new columns: list again");
    }

    #[test]
    fn workload_rows_keyed_by_kind_too() {
        let mut t = TableData {
            columns: ["KIND", "NAME"].iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect(),
            rows: vec![
                Row {
                    name: "web".into(),
                    namespace: Some("a".into()),
                    cells: vec!["Deployment".into(), "web".into()],
                    ..Default::default()
                },
                Row {
                    name: "web".into(),
                    namespace: Some("a".into()),
                    cells: vec!["StatefulSet".into(), "web".into()],
                    ..Default::default()
                },
            ],
        };
        apply(&mut t, vec![Change::Delete { namespace: Some("a".into()), name: "web".into() }], Some("StatefulSet"));
        assert_eq!(t.rows.len(), 1);
        assert_eq!(t.rows[0].cells[0], "Deployment");
    }

    #[test]
    fn parses_table_events() {
        let cols: Vec<Column> =
            ["NAMESPACE", "NAME", "STATUS"].iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect();
        let shape = Shape { ns_column: true };
        let ev = |ty: &str, defs: bool| {
            let mut obj = serde_json::json!({
                "kind": "Table",
                "rows": [{"cells": ["web-1", "Running"], "object": {"metadata": {"name": "web-1", "namespace": "a"}}}],
            });
            if defs {
                obj["columnDefinitions"] = serde_json::json!([{"name": "Name"}, {"name": "Status"}]);
            }
            serde_json::json!({"type": ty, "object": obj}).to_string()
        };
        let Ok(Some(c)) = parse_event(&ev("ADDED", true), &cols, &shape, None) else { panic!() };
        assert!(matches!(&c[0], Change::Upsert(r) if r.cells == ["a", "web-1", "Running"]));
        let Ok(Some(c)) = parse_event(&ev("DELETED", false), &cols, &shape, None) else { panic!() };
        assert_eq!(c[0], Change::Delete { namespace: Some("a".into()), name: "web-1".into() });
        // Other columns than listed: list again.
        let other = ev("MODIFIED", true).replace("Status", "Phase");
        assert_eq!(parse_event(&other, &cols, &shape, None), Ok(Some(vec![Change::Columns])));
        assert_eq!(parse_event(r#"{"type":"BOOKMARK","object":{}}"#, &cols, &shape, None), Ok(None));
        assert_eq!(parse_event(r#"{"type":"ERROR","object":{"code":410}}"#, &cols, &shape, None), Err(End::Gone));
        let plain = r#"{"type":"ADDED","object":{"kind":"Pod","metadata":{"name":"x"}}}"#;
        assert!(matches!(parse_event(plain, &cols, &shape, None), Err(End::Unsupported(_))));
    }

    #[test]
    fn ages_count_from_creation() {
        let mut t = TableData {
            columns: ["NAME", "AGE"].iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect(),
            rows: vec![Row {
                name: "x".into(),
                cells: vec!["x".into(), "1s".into()],
                created: Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(7200)),
                ..Default::default()
            }],
        };
        t.rows[0].cells[1] = "5m".into();
        assert!(!ages_stale(&t), "a cell that is not the age since creation is not refreshed");
        refresh_ages(&mut t);
        assert_eq!(t.rows[0].cells[1], "5m", "a cell that is not the age since creation is kept");
        t.rows[0].cells[1] = "119m".into();
        assert!(ages_stale(&t));
        refresh_ages(&mut t);
        assert_eq!(t.rows[0].cells[1], "120m");
        assert!(!ages_stale(&t), "nothing left to refresh");
        for (s, want) in [(45, "45s"), (330, "5m30s"), (600, "10m"), (3 * 3600 + 720, "3h12m"), (30 * 3600, "30h")] {
            assert_eq!(human_duration(s), want);
        }
        assert_eq!(human_duration(5 * 86400 + 20 * 3600), "5d20h");
        assert_eq!(human_duration(400 * 86400), "400d");
        assert_eq!(human_duration(800 * 86400), "2y70d");
    }
}
