//! The MCP call log: every request an agent sent (initialize, tools/list,
//! each tool call with its arguments, result and time), kept in memory for
//! the TUI's MCP view and appended to `mcp.jsonl` in the state directory so
//! it outlives the session (`PODLIGHT_MCP_LOG` sets the file, `off` keeps
//! none).
//!
//! The file is private (0600) and kept short: it moves to `mcp.jsonl.1` past
//! [`MAX_FILE`]. What goes to disk leaves out the answers and the arguments
//! that can hold secret values ([`secret_answer`], [`secret_arg`]) and cuts
//! long arguments; the view in memory keeps them, and the answer's start.

use std::{
    collections::VecDeque,
    io::Write as _,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    history::local_time,
    k8s::{Column, Row, TableData},
};

/// Calls kept in memory (and read back from the file at start).
const KEEP: usize = 2000;
/// How much of a tool's answer is kept with its call.
const PREVIEW: usize = 4000;
/// Longest string argument kept in memory, and on disk.
const ARG_MEMORY: usize = 4000;
const ARG_DISK: usize = 300;
/// The log file moves to `<file>.1` past this size.
const MAX_FILE: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub at: Timestamp,
    /// `http` or `stdio`.
    pub transport: String,
    /// The client's name and version, from its `initialize`.
    pub client: String,
    /// The JSON-RPC method: initialize, tools/list, tools/call, ...
    pub method: String,
    pub tool: Option<String>,
    pub args: Value,
    pub ok: bool,
    /// The start of the answer, or the error.
    pub output: String,
    pub ms: u64,
}

struct Store {
    calls: VecDeque<Call>,
    file: Option<PathBuf>,
    loaded: bool,
    /// Calls recorded by this process.
    count: u64,
}

/// Bumped on every call, for views that show the log live.
static CHANGED: OnceLock<tokio::sync::watch::Sender<u64>> = OnceLock::new();

fn changed() -> &'static tokio::sync::watch::Sender<u64> {
    CHANGED.get_or_init(|| tokio::sync::watch::channel(0).0)
}

/// Wakes on each new call.
pub fn subscribe() -> tokio::sync::watch::Receiver<u64> {
    changed().subscribe()
}

static STORE: Mutex<Store> = Mutex::new(Store { calls: VecDeque::new(), file: None, loaded: false, count: 0 });

/// `$XDG_STATE_HOME/podlight` or `~/.local/state/podlight`.
pub fn state_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))?;
    Some(base.join("podlight"))
}

/// `PODLIGHT_MCP_LOG` if set (`off` disables the file), else `mcp.jsonl` in the state directory.
pub fn default_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PODLIGHT_MCP_LOG") {
        return if p == "off" || p.is_empty() { None } else { Some(p.into()) };
    }
    state_dir().map(|d| d.join("mcp.jsonl"))
}

fn store() -> std::sync::MutexGuard<'static, Store> {
    let mut s = STORE.lock().unwrap_or_else(|e| e.into_inner());
    if !s.loaded {
        s.loaded = true;
        // Tests must not write to the user's log.
        s.file = if cfg!(test) { None } else { default_path() };
        if let Some(path) = &s.file
            && let Ok(text) = std::fs::read_to_string(path)
        {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(KEEP);
            s.calls = lines[start..].iter().filter_map(|l| serde_json::from_str(l).ok()).collect();
        }
    }
    s
}

pub fn file() -> Option<PathBuf> {
    store().file.clone()
}

/// Whether a call's answer can hold secret values: decoded Secrets, a
/// ServiceAccount token, a file or command output from a pod, a Helm release's
/// values or manifest (charts put passwords in both), or any read of Secrets.
/// These answers are not written to the log file.
pub fn secret_answer(call: &Call) -> bool {
    let tool = call.tool.as_deref().unwrap_or_default();
    let arg = |k: &str| call.args[k].as_str().unwrap_or_default().trim().to_ascii_lowercase();
    matches!(
        tool,
        "decode_secret" | "serviceaccount_kubeconfig" | "read_pod_file" | "exec" | "helm_get" | "read_manifest"
    ) || (tool == "diff_revisions" && crate::revdiff::Kind::parse(&arg("kind")) == Some(crate::revdiff::Kind::Helm))
        || matches!(arg("resource").as_str(), "secret" | "secrets")
}

/// The argument of a tool that can hold secret values: the data of a Secret,
/// a manifest (it may be a Secret's), Helm values, the content of a file.
/// Only its size is written to the log file.
fn secret_arg(call: &Call) -> Option<&'static str> {
    match call.tool.as_deref().unwrap_or_default() {
        // Anything but a ConfigMap, so a mistyped kind is not written either.
        "edit_data" => {
            let kind = call.args["kind"].as_str().unwrap_or_default().trim().to_ascii_lowercase();
            (!matches!(kind.as_str(), "configmap" | "configmaps" | "cm")).then_some("set")
        }
        "apply_manifest" | "diff_manifest" => Some("text"),
        "replace_object" => Some("yaml"),
        "helm_install" | "helm_upgrade" => Some("values"),
        "write_pod_file" => Some("content"),
        _ => None,
    }
}

fn not_kept(bytes: usize) -> String {
    format!("(not kept on disk: it can hold secret values; {bytes} bytes)")
}

/// String values longer than `max` are cut, with their length noted.
fn cut_args(v: &Value, max: usize) -> Value {
    match v {
        Value::String(s) if s.len() > max => {
            let mut end = max;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            Value::String(format!("{}… ({} bytes in all)", &s[..end], s.len()))
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| cut_args(x, max)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), cut_args(x, max))).collect()),
        other => other.clone(),
    }
}

/// The call as written to the log file.
fn for_disk(call: &Call) -> Call {
    let mut c = call.clone();
    if let Some(v) = secret_arg(&c).and_then(|k| c.args.get_mut(k)) {
        // Any type: `set` may be a mapping rather than text.
        let bytes = v.as_str().map(str::len).unwrap_or_else(|| v.to_string().len());
        *v = Value::String(not_kept(bytes));
    }
    c.args = cut_args(&c.args, ARG_DISK);
    if secret_answer(&c) {
        c.output = if c.ok {
            not_kept(c.output.len())
        } else {
            // An error's first line says what failed; a command that exits
            // with an error carries its output on the lines after it.
            match c.output.split_once('\n') {
                Some((first, rest)) => format!("{first}\n{}", not_kept(rest.len())),
                None => c.output,
            }
        };
    }
    c
}

/// Appends a line to a private (0600) log file, first moving it to `NAME.1`
/// once it passes 4 MiB, so the file stays bounded and quick to read back.
pub(crate) fn append(path: &std::path::Path, line: &str) {
    if let Some(dir) = path.parent() {
        let mut mkdir = std::fs::DirBuilder::new();
        mkdir.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut mkdir, 0o700);
        let _ = mkdir.create(dir);
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_FILE) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, old);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    if let Ok(mut f) = opts.open(path) {
        let _ = writeln!(f, "{line}");
    }
}

pub fn record(mut call: Call) {
    call.args = cut_args(&call.args, ARG_MEMORY);
    let mut s = store();
    if let Some(path) = &s.file
        && let Ok(line) = serde_json::to_string(&for_disk(&call))
    {
        append(path, &line);
    }
    s.calls.push_back(call);
    s.count += 1;
    while s.calls.len() > KEEP {
        s.calls.pop_front();
    }
    let n = s.count;
    drop(s);
    changed().send_replace(n);
}

/// Calls this process has answered.
pub fn count() -> u64 {
    store().count
}

/// Newest first.
pub fn calls() -> Vec<Call> {
    store().calls.iter().rev().cloned().collect()
}

/// The start of an answer, cut at a character boundary.
pub fn preview(text: &str) -> String {
    if text.len() <= PREVIEW {
        return text.to_string();
    }
    let mut end = PREVIEW;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… ({} bytes in all)", &text[..end], text.len())
}

fn one_line(s: &str, n: usize) -> String {
    let line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > n { format!("{}…", line.chars().take(n - 1).collect::<String>()) } else { line }
}

/// The arguments compactly: `resource=pods namespace=default`.
pub fn args_text(args: &Value) -> String {
    match args.as_object() {
        Some(m) if !m.is_empty() => m
            .iter()
            .map(|(k, v)| match v {
                Value::String(s) => format!("{k}={}", one_line(s, 40)),
                other => format!("{k}={}", one_line(&other.to_string(), 40)),
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// `HH:MM:SS` today, `MM-DD HH:MM` before.
fn short_time(at: Timestamp) -> String {
    let tz = jiff::tz::TimeZone::system();
    let local = at.to_zoned(tz.clone());
    if local.date() == Timestamp::now().to_zoned(tz).date() {
        local.strftime("%H:%M:%S").to_string()
    } else {
        local.strftime("%m-%d %H:%M").to_string()
    }
}

/// The log as a table, newest first. Row names index into [`calls`].
pub fn table() -> TableData {
    let columns = ["TIME", "CLIENT", "METHOD", "TOOL", "ARGS", "RESULT", "MS"]
        .iter()
        .map(|n| Column { name: n.to_string(), priority: 0 })
        .collect();
    let rows = calls()
        .into_iter()
        .enumerate()
        .map(|(i, c)| Row {
            name: format!("{}#{i}", c.at.as_nanosecond()),
            cells: vec![
                short_time(c.at),
                one_line(&c.client, 24),
                c.method.clone(),
                c.tool.clone().unwrap_or_default(),
                args_text(&c.args),
                if c.ok {
                    format!("ok {}", one_line(&c.output, 60))
                } else {
                    format!("error: {}", one_line(&c.output, 70))
                },
                c.ms.to_string(),
            ],
            ..Default::default()
        })
        .collect();
    TableData { columns, rows }
}

/// One call in full, for the TUI's detail view.
pub fn detail(c: &Call) -> String {
    let args = serde_json::to_string_pretty(&c.args).unwrap_or_default();
    [
        format!("Time       {}", local_time(c.at)),
        format!("Client     {} ({})", c.client, c.transport),
        format!("Method     {}", c.method),
        format!("Tool       {}", c.tool.as_deref().unwrap_or("-")),
        format!("Result     {} in {} ms", if c.ok { "ok" } else { "error" }, c.ms),
        String::new(),
        "Arguments:".into(),
        args,
        String::new(),
        if c.ok { "Answer:".into() } else { "Error:".into() },
        c.output.clone(),
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_secrets_and_long_args_off_disk() {
        let call = |tool: &str, args: Value, output: &str| Call {
            at: Timestamp::now(),
            transport: "http".into(),
            client: "c".into(),
            method: "tools/call".into(),
            tool: Some(tool.into()),
            args,
            ok: true,
            output: output.into(),
            ms: 1,
        };
        let secret = for_disk(&call("decode_secret", serde_json::json!({"name": "db"}), "password: hunter2"));
        assert!(!secret.output.contains("hunter2"));
        let get =
            for_disk(&call("get", serde_json::json!({"resource": "Secrets", "name": "db"}), "data: aHVudGVyMg=="));
        assert!(!get.output.contains("aHVudGVyMg"));
        let pods = for_disk(&call("get", serde_json::json!({"resource": "pods"}), "kind: Pod"));
        assert_eq!(pods.output, "kind: Pod");
        let manifest = "x".repeat(10_000);
        let long = for_disk(&call("exec", serde_json::json!({"command": manifest}), ""));
        let kept = long.args["command"].as_str().unwrap();
        assert!(kept.len() < 400 && kept.contains("10000 bytes in all"));

        // What an agent writes into a Secret, as text or as a mapping.
        for (tool, args) in [
            ("edit_data", serde_json::json!({"kind": "secret", "name": "db", "set": "password: hunter2"})),
            ("edit_data", serde_json::json!({"kind": "Secrets", "name": "db", "set": {"password": "hunter2"}})),
            ("apply_manifest", serde_json::json!({"text": "kind: Secret\nstringData: {password: hunter2}"})),
            ("diff_manifest", serde_json::json!({"text": "kind: Secret\nstringData: {password: hunter2}"})),
            ("replace_object", serde_json::json!({"resource": "secrets", "yaml": "password: hunter2"})),
            ("helm_install", serde_json::json!({"name": "db", "values": "password: hunter2"})),
            ("helm_upgrade", serde_json::json!({"name": "db", "values": "password: hunter2"})),
            ("write_pod_file", serde_json::json!({"path": "/x", "content": "hunter2"})),
        ] {
            let line = serde_json::to_string(&for_disk(&call(tool, args, "done"))).unwrap();
            assert!(!line.contains("hunter2") && line.contains("not kept on disk"), "{line}");
        }
        // A command that fails still printed what it read.
        let mut failed = call("exec", serde_json::json!({"pod": "db", "command": ["sh", "-c", "env; exit 3"]}), "");
        (failed.ok, failed.output) = (false, "exit 3: command terminated\nPASSWORD=hunter2\n".into());
        let failed = for_disk(&failed);
        assert!(failed.output.starts_with("exit 3: command terminated\n(not kept"), "{}", failed.output);
        assert!(!failed.output.contains("hunter2"));
        let cm =
            for_disk(&call("edit_data", serde_json::json!({"kind": "configmap", "name": "web", "set": "a: 1"}), ""));
        assert_eq!(cm.args["set"], "a: 1");
        for args in [
            serde_json::json!({"name": "db", "part": "values"}),
            serde_json::json!({"kind": "helm"}),
            serde_json::json!({"kind": "Release"}),
            serde_json::json!({"kind": "hr"}),
        ] {
            let tool = if args["kind"].is_string() { "diff_revisions" } else { "helm_get" };
            assert!(!for_disk(&call(tool, args, "password: hunter2")).output.contains("hunter2"));
        }
    }

    #[test]
    fn previews_and_args() {
        let long = "é".repeat(3000);
        let p = preview(&long);
        assert!(p.contains("bytes in all") && p.len() < long.len());
        let a = serde_json::json!({"resource": "pods", "replicas": 3});
        assert_eq!(args_text(&a), "replicas=3 resource=pods");
        let c = Call {
            at: Timestamp::now(),
            transport: "http".into(),
            client: "claude-code 2".into(),
            method: "tools/call".into(),
            tool: Some("scale".into()),
            args: a,
            ok: false,
            output: "read-only".into(),
            ms: 3,
        };
        let line = serde_json::to_string(&c).unwrap();
        assert_eq!(serde_json::from_str::<Call>(&line).unwrap(), c);
        assert!(detail(&c).contains("Tool       scale"));
    }
}
