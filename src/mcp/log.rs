//! The MCP call log: every request an agent sent (initialize, tools/list,
//! each tool call with its arguments, result and time), kept in memory for
//! the TUI's MCP view and appended to `mcp.jsonl` in the state directory so
//! it outlives the session (`PODLIGHT_MCP_LOG` sets the file, `off` keeps
//! none).

use std::{
    collections::VecDeque,
    io::Write as _,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

use chrono::{DateTime, Utc};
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub at: DateTime<Utc>,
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

pub fn record(call: Call) {
    let mut s = store();
    if let Some(path) = &s.file
        && let Ok(line) = serde_json::to_string(&call)
    {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            #[cfg(unix)]
            {
                // Arguments and answers name objects and may hold their data: keep it private.
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            let _ = writeln!(f, "{line}");
        }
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
fn short_time(at: DateTime<Utc>) -> String {
    let local = at.with_timezone(&chrono::Local);
    if local.date_naive() == chrono::Local::now().date_naive() {
        local.format("%H:%M:%S").to_string()
    } else {
        local.format("%m-%d %H:%M").to_string()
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
            name: format!("{}#{i}", c.at.timestamp_nanos_opt().unwrap_or_default()),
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
    fn previews_and_args() {
        let long = "é".repeat(3000);
        let p = preview(&long);
        assert!(p.contains("bytes in all") && p.len() < long.len());
        let a = serde_json::json!({"resource": "pods", "replicas": 3});
        assert_eq!(args_text(&a), "replicas=3 resource=pods");
        let c = Call {
            at: Utc::now(),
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
