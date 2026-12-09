//! The workloads view: deployments, statefulsets, daemonsets, jobs and
//! cronjobs in one table, each row with the same columns (READY, STATUS,
//! INFO), so a namespace's workloads can be read and acted on in one place.

use anyhow::{Result, bail};

use crate::k8s::{Column, Kube, ListQuery, Resource, Row, TableData};
use crate::watch::Target;

/// The kinds the view lists, with their plural resource names, in the order shown.
pub const KINDS: [(&str, &str); 5] = [
    ("Deployment", "deployments"),
    ("StatefulSet", "statefulsets"),
    ("DaemonSet", "daemonsets"),
    ("Job", "jobs"),
    ("CronJob", "cronjobs"),
];

/// List every workload kind in `ns` (`None`: all namespaces) at once. A kind
/// that cannot be listed (RBAC) is left out; only when none can is it an error.
/// The workloads, and what a set (`a,b`) left out: `ns: error` when every kind
/// failed in that namespace, else `ns (kind): error` for each kind that did.
pub async fn list(k: &Kube, resources: Vec<Resource>, ns: Option<String>) -> Result<(TableData, Vec<String>)> {
    let (t, _, left_out) = list_watched(k, resources, ns).await?;
    Ok((t, left_out))
}

/// [`list`], and the watches that keep it live: one per kind and namespace listed.
pub async fn list_watched(
    k: &Kube,
    resources: Vec<Resource>,
    ns: Option<String>,
) -> Result<(TableData, Vec<Target>, Vec<String>)> {
    let lists = futures::future::join_all(resources.iter().map(|r| {
        let q = ListQuery { resource: r.clone(), namespace: ns.clone(), label_selector: None, field_selector: None };
        async move { k.list_table_versions(&q).await.map(|(t, versions, failed)| (t, q, versions, failed)) }
    }))
    .await;
    let mut targets = Vec::new();
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    // Per namespace of a set, the kinds that failed there, with their errors.
    let mut failed_in: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for (res, list) in resources.iter().zip(lists) {
        match list {
            Ok((t, q, versions, failed)) => {
                rows.extend(t.rows.iter().map(|r| row(&res.kind, &t, r)));
                for mut target in Target::for_list(&q, versions) {
                    target.workload = Some((res.kind.clone(), t.columns.clone()));
                    targets.push(target);
                }
                for f in failed {
                    let (ns, err) = f.split_once(": ").unwrap_or((&f, ""));
                    let i = failed_in.iter().position(|(n, _)| n == ns).unwrap_or_else(|| {
                        failed_in.push((ns.to_string(), Vec::new()));
                        failed_in.len() - 1
                    });
                    failed_in[i].1.push((res.plural.clone(), err.to_string()));
                }
            }
            Err(e) => errors.push(format!("{}: {e:#}", res.plural)),
        }
    }
    let listed = resources.len() - errors.len();
    let mut left_out = Vec::new();
    for (ns, kinds) in failed_in {
        if kinds.len() == listed {
            // The whole namespace (forbidden): said once.
            left_out.push(format!("{ns}: {}", kinds[0].1));
        } else {
            // Some kinds of it are shown: name the ones that are not.
            left_out.extend(kinds.into_iter().map(|(kind, err)| format!("{ns} ({kind}): {err}")));
        }
    }
    if !errors.is_empty() && errors.len() == resources.len() {
        bail!("{}", errors.join("; "));
    }
    let order = |kind: &str| KINDS.iter().position(|(k, _)| *k == kind).unwrap_or(KINDS.len());
    rows.sort_by(|a, b| {
        (a.namespace.as_deref(), order(&a.cells[0]), &a.name).cmp(&(
            b.namespace.as_deref(),
            order(&b.cells[0]),
            &b.name,
        ))
    });
    let mut names = vec!["KIND", "NAME", "READY", "STATUS", "INFO", "AGE"];
    // All namespaces or several: rows say which one they are from.
    if ns.as_deref().is_none_or(|n| n.contains(',')) {
        names.insert(0, "NAMESPACE");
        for r in &mut rows {
            r.cells.insert(0, r.namespace.clone().unwrap_or_default());
        }
    }
    let columns = names.into_iter().map(|n| Column { name: n.into(), priority: 0 }).collect();
    Ok((TableData { columns, rows }, targets, left_out))
}

/// One workload as a row: KIND, NAME, READY, STATUS, INFO, AGE, read from
/// the columns the API server gave its kind.
pub(crate) fn row(kind: &str, t: &TableData, r: &Row) -> Row {
    let cell = |name: &str| {
        t.columns.iter().position(|c| c.name == name).and_then(|i| r.cells.get(i)).cloned().unwrap_or_default()
    };
    let (ready, status, info) = match kind {
        "Deployment" => {
            let ready = cell("READY");
            let info = format!("up-to-date {}, available {}", cell("UP-TO-DATE"), cell("AVAILABLE"));
            (ready.clone(), replicas_status(&ready), info)
        }
        "StatefulSet" => {
            let ready = cell("READY");
            (ready.clone(), replicas_status(&ready), String::new())
        }
        "DaemonSet" => {
            let ready = format!("{}/{}", cell("READY"), cell("DESIRED"));
            let info = format!("up-to-date {}, available {}", cell("UP-TO-DATE"), cell("AVAILABLE"));
            // A DaemonSet is never scaled: DESIRED 0 means no node matches it.
            let status = if cell("DESIRED") == "0" { "NoNodes".into() } else { replicas_status(&ready) };
            (ready, status, info)
        }
        "Job" => {
            let done = cell("COMPLETIONS");
            // Older API servers have no STATUS column for jobs.
            let status = match cell("STATUS") {
                s if !s.is_empty() => s,
                _ => match done.split_once('/') {
                    Some((a, b)) if a == b => "Complete".into(),
                    // Without conditions a failed job looks like a running one.
                    _ => "Incomplete".into(),
                },
            };
            // Completions go in INFO: a running job's 0/1 is not a fault, as READY 0/1 would be.
            ("-".into(), status, format!("completions {done}, duration {}", cell("DURATION")))
        }
        "CronJob" => {
            let active = cell("ACTIVE");
            let status = if cell("SUSPEND").eq_ignore_ascii_case("true") {
                "Suspended".into()
            } else if !active.is_empty() && active != "0" {
                format!("Active {active}")
            } else {
                "Scheduled".into()
            };
            let last = cell("LAST SCHEDULE");
            let last = if last.is_empty() || last == "<none>" { "never".into() } else { last };
            ("-".into(), status, format!("{}, last {last}", cell("SCHEDULE")))
        }
        _ => (String::new(), String::new(), String::new()),
    };
    Row {
        name: r.name.clone(),
        namespace: r.namespace.clone(),
        created: r.created,
        cells: vec![kind.into(), r.name.clone(), ready, status, info, cell("AGE")],
        ..Default::default()
    }
}

/// `Running` when every replica is ready, `ScaledDown` at 0, else `NotReady`.
fn replicas_status(ready: &str) -> String {
    match ready.split_once('/') {
        Some((_, "0")) => "ScaledDown".into(),
        Some((a, b)) if a == b => "Running".into(),
        Some(_) => "NotReady".into(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(cols: &[&str], cells: &[&str]) -> TableData {
        TableData {
            columns: cols.iter().map(|c| Column { name: c.to_string(), priority: 0 }).collect(),
            rows: vec![Row {
                name: "x".into(),
                cells: cells.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn rows_share_columns() {
        let d = table(&["NAME", "READY", "UP-TO-DATE", "AVAILABLE", "AGE"], &["x", "1/3", "3", "1", "4d"]);
        assert_eq!(
            row("Deployment", &d, &d.rows[0]).cells,
            ["Deployment", "x", "1/3", "NotReady", "up-to-date 3, available 1", "4d"]
        );
        let ds = table(
            &["NAME", "DESIRED", "CURRENT", "READY", "UP-TO-DATE", "AVAILABLE", "AGE"],
            &["x", "2", "2", "2", "2", "2", "1h"],
        );
        assert_eq!(row("DaemonSet", &ds, &ds.rows[0]).cells[2..4], ["2/2", "Running"]);
        let ds = table(
            &["NAME", "DESIRED", "CURRENT", "READY", "UP-TO-DATE", "AVAILABLE", "AGE"],
            &["x", "0", "0", "0", "0", "0", "1h"],
        );
        assert_eq!(row("DaemonSet", &ds, &ds.rows[0]).cells[3], "NoNodes");
        let job = table(&["NAME", "COMPLETIONS", "DURATION", "AGE"], &["x", "0/1", "9s", "2m"]);
        assert_eq!(row("Job", &job, &job.rows[0]).cells[3], "Incomplete");
        let sts = table(&["NAME", "READY", "AGE"], &["x", "0/0", "1h"]);
        assert_eq!(row("StatefulSet", &sts, &sts.rows[0]).cells[3], "ScaledDown");
        let job = table(&["NAME", "COMPLETIONS", "DURATION", "AGE"], &["x", "1/1", "9s", "2m"]);
        assert_eq!(row("Job", &job, &job.rows[0]).cells[2..5], ["-", "Complete", "completions 1/1, duration 9s"]);
        let job = table(&["NAME", "STATUS", "COMPLETIONS", "DURATION", "AGE"], &["x", "Failed", "0/1", "1m", "2m"]);
        assert_eq!(row("Job", &job, &job.rows[0]).cells[3], "Failed");
        let cols = ["NAME", "SCHEDULE", "TIMEZONE", "SUSPEND", "ACTIVE", "LAST SCHEDULE", "AGE"];
        let cj = table(&cols, &["x", "*/5 * * * *", "<none>", "False", "0", "<none>", "1d"]);
        assert_eq!(row("CronJob", &cj, &cj.rows[0]).cells[2..5], ["-", "Scheduled", "*/5 * * * *, last never"]);
        let cj = table(&cols, &["x", "@daily", "<none>", "True", "0", "5h", "1d"]);
        assert_eq!(row("CronJob", &cj, &cj.rows[0]).cells[3], "Suspended");
    }
}
