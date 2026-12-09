//! Activity history: what podlight did to and read from the cluster, and the
//! commands typed, kept in memory and appended to a JSON-lines file so it
//! outlives the session.
//!
//! - Writes are recorded where requests leave the kube client (every request
//!   that is not a GET), whatever code path sent them, plus kubectl and helm
//!   commands that change things.
//! - Reads are recorded when a view opens, not on every refresh.
//! - Commands are the `:` commands typed.

use std::{
    collections::VecDeque,
    path::PathBuf,
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll},
};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::k8s::{Column, Row, TableData};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Read,
    Write,
    Command,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Read => "read",
            Kind::Write => "write",
            Kind::Command => "command",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read" | "reads" | "r" => Some(Kind::Read),
            "write" | "writes" | "w" => Some(Kind::Write),
            "command" | "commands" | "cmd" | "c" => Some(Kind::Command),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub at: Timestamp,
    pub context: String,
    pub kind: Kind,
    /// What was done: get, delete, patch scale, exec, :doctor, …
    pub verb: String,
    /// What it was done to, e.g. `deployments default/web`.
    pub target: String,
    /// The request or command line, to repeat it.
    pub detail: String,
    /// `ok`, an HTTP status, or an error.
    pub result: String,
}

/// Entries kept in memory (and read back from the file at start).
const KEEP: usize = 5000;

struct Store {
    entries: VecDeque<Entry>,
    file: Option<PathBuf>,
    loaded: bool,
}

static STORE: Mutex<Store> = Mutex::new(Store { entries: VecDeque::new(), file: None, loaded: false });

/// `PODLIGHT_HISTORY` if set (`off` disables the file), else
/// `$XDG_STATE_HOME/podlight/history.jsonl` or `~/.local/state/podlight/history.jsonl`.
pub fn default_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PODLIGHT_HISTORY") {
        return if p == "off" || p.is_empty() { None } else { Some(p.into()) };
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))?;
    Some(base.join("podlight").join("history.jsonl"))
}

/// Use `file` for this process, loading its latest entries.
pub fn init(file: Option<PathBuf>) {
    let mut s = STORE.lock().unwrap();
    if s.loaded {
        return;
    }
    s.loaded = true;
    if let Some(path) = &file
        && let Ok(text) = std::fs::read_to_string(path)
    {
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(KEEP);
        s.entries = lines[start..].iter().filter_map(|l| serde_json::from_str(l).ok()).collect();
    }
    s.file = file;
}

pub fn file() -> Option<PathBuf> {
    STORE.lock().unwrap().file.clone()
}

pub fn record(entry: Entry) {
    let mut s = STORE.lock().unwrap();
    if let Some(path) = &s.file
        && let Ok(line) = serde_json::to_string(&entry)
    {
        // The file holds object names and command lines: it is kept private,
        // and rotated so loading its tail at startup stays quick.
        crate::mcp::log::append(path, &line);
    }
    s.entries.push_back(entry);
    while s.entries.len() > KEEP {
        s.entries.pop_front();
    }
}

pub fn add(context: &str, kind: Kind, verb: &str, target: &str, detail: &str, result: &str) {
    record(Entry {
        at: Timestamp::now(),
        context: context.into(),
        kind,
        verb: verb.into(),
        target: target.into(),
        detail: detail.into(),
        result: result.into(),
    });
}

/// Newest first, optionally of one kind.
pub fn entries(kind: Option<Kind>) -> Vec<Entry> {
    let s = STORE.lock().unwrap();
    s.entries.iter().rev().filter(|e| kind.is_none_or(|k| e.kind == k)).cloned().collect()
}

pub fn local_time(at: Timestamp) -> String {
    local(at, "%Y-%m-%d %H:%M:%S")
}

/// `at` in the system time zone, as `strftime` formats it.
pub fn local(at: Timestamp, fmt: &str) -> String {
    at.to_zoned(jiff::tz::TimeZone::system()).strftime(fmt).to_string()
}

/// kubectl verbs that only look.
const READ_VERBS: &[&str] = &[
    "get",
    "describe",
    "logs",
    "top",
    "diff",
    "explain",
    "port-forward",
    "version",
    "api-resources",
    "auth",
    "events",
];

/// A kubectl or helm command line as (kind, verb, target), or `None` for other programs.
pub fn classify_command(cmd: &[String]) -> Option<(Kind, String, String)> {
    let program = cmd.first()?.rsplit('/').next()?.to_string();
    if program != "kubectl" && program != "helm" {
        return None;
    }
    // Skip flags and their values (--context X, -n X) to find the verb and what follows.
    let mut words = Vec::new();
    let mut it = cmd[1..].iter().peekable();
    while let Some(w) = it.next() {
        if w.starts_with('-') {
            let takes_value = !w.contains('=')
                && matches!(
                    w.as_str(),
                    "--context" | "--kube-context" | "-n" | "--namespace" | "-c" | "--container" | "--kubeconfig"
                );
            if takes_value {
                it.next();
            }
            continue;
        }
        words.push(w.clone());
    }
    let verb = words.first()?.clone();
    let read = if program == "kubectl" {
        READ_VERBS.contains(&verb.as_str())
    } else {
        matches!(verb.as_str(), "list" | "get" | "history" | "status" | "show" | "template" | "diff")
    };
    let target = words[1..].iter().take(2).cloned().collect::<Vec<_>>().join(" ");
    let verb = if program == "helm" { format!("helm {verb}") } else { verb };
    Some((if read { Kind::Read } else { Kind::Write }, verb, target))
}

/// Record a kubectl or helm command podlight ran; other programs are skipped.
pub fn add_command(context: &str, cmd: &[String], result: &str) {
    if let Some((kind, verb, target)) = classify_command(cmd) {
        let line = cmd.iter().map(|w| crate::explain::q(w)).collect::<Vec<_>>().join(" ");
        add(context, kind, &verb, &target, &line, result);
    }
}

/// An API request as (verb, target): `PATCH .../deployments/web/scale` is
/// ("patch scale", "deployments default/web").
pub fn describe_request(method: &str, path: &str) -> (String, String) {
    let path = path.split('?').next().unwrap_or(path);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    // Drop the /api/v1 or /apis/group/version prefix.
    let rest = match parts.first() {
        Some(&"api") => parts.get(2..).unwrap_or_default(),
        Some(&"apis") => parts.get(3..).unwrap_or_default(),
        _ => &parts[..],
    };
    let (ns, rest) = match rest {
        ["namespaces", ns, tail @ ..] if !tail.is_empty() => (Some(*ns), tail),
        _ => (None, rest),
    };
    let (resource, name, sub) = (rest.first().copied().unwrap_or(""), rest.get(1).copied(), rest.get(2).copied());
    let verb = match method {
        "DELETE" => "delete",
        "PATCH" => "patch",
        "PUT" => "update",
        "POST" => "create",
        m => return (m.to_lowercase(), path.to_string()),
    };
    let verb = match sub {
        Some(s) => format!("{verb} {s}"),
        None => verb.to_string(),
    };
    let target = match (ns, name) {
        (Some(ns), Some(n)) => format!("{resource} {ns}/{n}"),
        (None, Some(n)) => format!("{resource} {n}"),
        (Some(ns), None) => format!("{resource} {ns}"),
        (None, None) => resource.to_string(),
    };
    (verb, target)
}

/// A tower layer for the kube client that records every write request.
#[derive(Clone)]
pub struct AuditLayer {
    /// Shared with the [`crate::k8s::Kube`], so renaming its context (`:ctx` `R`)
    /// renames what later writes are recorded under.
    pub context: std::sync::Arc<std::sync::RwLock<String>>,
}

impl<S> tower_layer::Layer<S> for AuditLayer {
    type Service = Audit<S>;
    fn layer(&self, inner: S) -> Audit<S> {
        Audit { inner, context: self.context.clone() }
    }
}

#[derive(Clone)]
pub struct Audit<S> {
    inner: S,
    context: std::sync::Arc<std::sync::RwLock<String>>,
}

type BoxFut<T> = Pin<Box<dyn std::future::Future<Output = T> + Send>>;

impl<S, B, RB> tower_service::Service<http::Request<B>> for Audit<S>
where
    S: tower_service::Service<http::Request<B>, Response = http::Response<RB>>,
    S::Future: Send + 'static,
    S::Error: std::fmt::Display + 'static,
    RB: 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFut<Result<S::Response, S::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let write = !matches!(*req.method(), http::Method::GET | http::Method::HEAD | http::Method::OPTIONS);
        // Access reviews are POSTs that only ask a question.
        let path = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
        let write = write && !path.contains("/apis/authorization.k8s.io/");
        let method = req.method().as_str().to_string();
        let context = self.context.read().map(|c| c.clone()).unwrap_or_default();
        let fut = self.inner.call(req);
        Box::pin(async move {
            let res = fut.await;
            if write {
                let (verb, target) = describe_request(&method, &path);
                let result = match &res {
                    Ok(r) if r.status().is_success() => "ok".to_string(),
                    Ok(r) => r.status().to_string(),
                    Err(e) => e.to_string(),
                };
                add(&context, Kind::Write, &verb, &target, &format!("{method} {path}"), &result);
            }
            res
        })
    }
}

/// The history as a table, newest first.
pub fn table(kind: Option<Kind>) -> TableData {
    let columns = ["TIME", "TYPE", "VERB", "TARGET", "RESULT", "CONTEXT", "DETAIL"]
        .iter()
        .map(|n| Column { name: n.to_string(), priority: if *n == "DETAIL" { 1 } else { 0 } })
        .collect();
    let rows = entries(kind)
        .into_iter()
        .enumerate()
        .map(|(i, e)| Row {
            name: format!("{}#{i}", e.at.as_nanosecond()),
            cells: vec![local_time(e.at), e.kind.name().into(), e.verb, e.target, e.result, e.context, e.detail],
            ..Default::default()
        })
        .collect();
    TableData { columns, rows }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files written before the move from chrono to jiff stay readable.
    #[test]
    fn reads_entries_written_by_chrono() {
        let line = r#"{"at":"2026-12-06T05:51:34.123456Z","context":"kind-x","kind":"write","verb":"delete","target":"pods default/web","detail":"DELETE /api/v1/namespaces/default/pods/web","result":"ok"}"#;
        let e: Entry = serde_json::from_str(line).unwrap();
        assert_eq!(e.at.as_second(), 1_796_536_294);
        assert_eq!(e.at.subsec_microsecond(), 123_456);
        let back = serde_json::to_string(&e).unwrap();
        assert!(back.contains(r#""at":"2026-12-06T05:51:34.123456Z""#), "{back}");
    }

    fn v(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn describes_requests() {
        assert_eq!(
            describe_request("PATCH", "/apis/apps/v1/namespaces/default/deployments/web/scale"),
            ("patch scale".into(), "deployments default/web".into())
        );
        assert_eq!(
            describe_request("DELETE", "/api/v1/namespaces/shop/pods/web-1?gracePeriodSeconds=0"),
            ("delete".into(), "pods shop/web-1".into())
        );
        assert_eq!(
            describe_request("PATCH", "/api/v1/nodes/kind-worker"),
            ("patch".into(), "nodes kind-worker".into())
        );
        assert_eq!(
            describe_request("POST", "/api/v1/namespaces/default/pods/web-1/eviction"),
            ("create eviction".into(), "pods default/web-1".into())
        );
        assert_eq!(
            describe_request("POST", "/api/v1/namespaces/default/pods"),
            ("create".into(), "pods default".into())
        );
    }

    #[test]
    fn classifies_commands() {
        let c =
            classify_command(&v(&["kubectl", "--context", "kind", "exec", "-it", "-n", "shop", "web-1", "--", "sh"]));
        assert_eq!(c, Some((Kind::Write, "exec".into(), "web-1 sh".into())));
        let c = classify_command(&v(&["/usr/bin/kubectl", "--context=kind", "diff", "-f", "a.yaml"]));
        assert_eq!(c.map(|c| c.0), Some(Kind::Read));
        let c = classify_command(&v(&["helm", "--kube-context", "kind", "rollback", "web", "2", "-n", "shop"]));
        assert_eq!(c, Some((Kind::Write, "helm rollback".into(), "web 2".into())));
        assert_eq!(classify_command(&v(&["vi", "x.yaml"])), None);
        assert_eq!(Kind::parse("writes"), Some(Kind::Write));
    }

    #[test]
    fn entries_round_trip() {
        let e = Entry {
            at: Timestamp::now(),
            context: "kind".into(),
            kind: Kind::Command,
            verb: ":doctor".into(),
            target: "all".into(),
            detail: ":doctor all".into(),
            result: "ok".into(),
        };
        let line = serde_json::to_string(&e).unwrap();
        assert!(line.contains(r#""kind":"command""#));
        assert_eq!(serde_json::from_str::<Entry>(&line).unwrap(), e);
    }
}
