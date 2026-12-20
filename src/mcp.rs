//! MCP server: lets an AI agent (Claude Code, an IDE, any MCP client) use
//! podlight's features as tools.
//!
//! Two transports:
//! - HTTP (MCP "streamable HTTP", answering each request with one JSON
//!   reply, plus a `GET` event stream for `tools/list_changed`) on 127.0.0.1, started from the terminal UI with `:mcp`, with
//!   `--mcp`, or headless with `podlight mcp`. It runs in the background
//!   until `:mcp stop` or the process exits, so the terminal UI stays usable.
//! - stdio (`podlight mcp --stdio`), for clients that start the server
//!   themselves.
//!
//! Security (HTTP): loopback only; every request needs
//! `Authorization: Bearer <token>`. The token is kept in the state directory
//! (or `PODLIGHT_MCP_TOKEN`) so a client configured once keeps working. The
//! Host header must name loopback and a browser Origin is refused, against
//! DNS rebinding. `--readonly` (or `:mcp ro`) hides and refuses every tool
//! that changes the cluster or runs something in it, as in the TUI.
//!
//! Every request is kept in the call log (`log`), shown by the TUI's MCP view
//! and appended to `mcp.jsonl`; writes also reach the activity history
//! through `history::AuditLayer`.

pub mod log;
pub(crate) mod tools;

use std::collections::BTreeSet;

use crate::config::McpConfig;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context as _, Result};
use axum::{
    Router,
    body::Bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    sync::RwLock,
};

use crate::{
    cost::Prices,
    doctor::Weighting,
    k8s::{self, Kube, Resource},
    web,
};

/// Port the HTTP server listens on unless told otherwise. It is fixed, not
/// "any free port", so a client configured once finds the server again.
pub const DEFAULT_PORT: u16 = 7787;

/// MCP protocol versions this server speaks, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "podlight gives read and (unless read-only) write access to one Kubernetes \
context. Start with cluster_info, then list_resources / get / describe / events / logs. doctor finds \
problems, cost estimates spend, top shows CPU and memory. Resources are named as kubectl names them \
(pods, deploy, deployments.apps, svc...). Omit namespace, or give \"all\", for every namespace where a \
tool allows it. Tools that change the cluster are marked destructive; confirm with the user first.";

#[derive(Clone)]
pub struct Options {
    pub port: u16,
    pub readonly: bool,
    pub prices: Prices,
    pub weight: Weighting,
    /// Namespace tools use when one is needed and none is given.
    pub namespace: Option<String>,
    /// The config file's `mcp` section: more read-only, fewer tools.
    pub config: McpConfig,
    /// The config file, watched so a change to its `mcp` section applies
    /// while the server runs (from `:mcp tools`, the web UI or an editor).
    pub config_path: Option<PathBuf>,
}

impl Options {
    /// Take the config file's `mcp` section. A port given on the command line wins.
    pub fn with_config(mut self, c: &McpConfig, port_given: bool) -> Self {
        if !port_given && let Some(p) = c.port {
            self.port = p;
        }
        self.config = c.clone();
        self
    }
}

/// What the config file allows; it can change while the server runs.
#[derive(PartialEq)]
struct Policy {
    readonly: bool,
    enabled: BTreeSet<&'static str>,
}

impl Policy {
    fn of(c: &McpConfig) -> Self {
        Policy { readonly: c.readonly, enabled: tools::enabled(&c.tools, &c.disable) }
    }
}

/// What every transport shares.
pub(crate) struct Srv {
    pub kube: RwLock<Kube>,
    pub resources: RwLock<Vec<Resource>>,
    /// Read-only whatever the config says: `--readonly`, `:mcp ro`.
    forced_readonly: bool,
    policy: std::sync::RwLock<Policy>,
    pub prices: Prices,
    pub weight: Weighting,
    /// Namespace tools use when one is needed and none is given (`-n`, or the
    /// terminal UI's); `None`, as after a context switch: the context's own.
    pub namespace: RwLock<Option<String>>,
    /// `use_context` calls begun, so that the context picked last wins, not
    /// the one that connects last ([`Srv::switch`]).
    switches: std::sync::atomic::AtomicU64,
    /// The config file this server was started with (`--config` or the default).
    pub config_path: Option<PathBuf>,
    pub forwards: web::forward::Forwards,
    /// metrics-server samples for the `rightsize` tool, while agents ask.
    pub rightsize: crate::rightsize::Samplers,
    /// Session id → client name, from `initialize`.
    sessions: Mutex<HashMap<String, String>>,
    /// Bumped when the tools a client sees change, for `tools/list_changed`.
    tools_changed: tokio::sync::watch::Sender<u64>,
    /// Set when the server stops, to end its event streams and watcher.
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl Srv {
    async fn new(kube: Kube, opts: &Options) -> Arc<Self> {
        let resources = kube.discover().await.unwrap_or_else(|_| k8s::builtin_resources());
        Arc::new(Srv {
            kube: RwLock::new(kube),
            resources: RwLock::new(resources),
            forced_readonly: opts.readonly,
            policy: std::sync::RwLock::new(Policy::of(&opts.config)),
            prices: opts.prices.clone(),
            weight: opts.weight,
            namespace: RwLock::new(opts.namespace.clone()),
            switches: Default::default(),
            config_path: opts.config_path.clone(),
            forwards: Default::default(),
            rightsize: Default::default(),
            sessions: Mutex::default(),
            tools_changed: tokio::sync::watch::channel(0).0,
            shutdown: tokio::sync::watch::channel(false).0,
        })
    }

    /// A context switch begins: its ticket for [`Srv::switch`].
    pub fn begin_switch(&self) -> u64 {
        self.switches.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }

    /// Point the server at another context, unless a switch begun after this
    /// one (`ticket`) is under way or done: a connection that logs in slowly
    /// (a browser sign-in, an agent's call that timed out) must not take over
    /// from the context picked after it. The namespace it was started in
    /// belongs to the old one, so the new context's own takes over (as in the
    /// terminal UI): a delete without a namespace must not land elsewhere.
    pub async fn switch(&self, kube: Kube, resources: Vec<Resource>, ticket: u64) -> bool {
        let (mut k, mut r, mut ns) =
            (self.kube.write().await, self.resources.write().await, self.namespace.write().await);
        if self.switches.load(std::sync::atomic::Ordering::SeqCst) != ticket {
            return false;
        }
        self.rightsize.moved(&k, &kube);
        (*k, *r, *ns) = (kube, resources, None);
        true
    }

    /// Apply a config `mcp` section. When the tools a client sees change,
    /// tell the clients (`notifications/tools/list_changed`) and log it.
    fn set_policy(&self, c: &McpConfig) {
        let before = tools::list(self);
        let Ok(mut p) = self.policy.write() else { return };
        let new = Policy::of(c);
        if *p == new {
            return;
        }
        *p = new;
        drop(p);
        let after = tools::list(self);
        if before != after {
            self.tools_changed.send_modify(|n| *n += 1);
            log::record(log::Call {
                at: Timestamp::now(),
                transport: "server".into(),
                client: "every client".into(),
                method: "notifications/tools/list_changed".into(),
                tool: None,
                args: Value::Null,
                ok: true,
                output: format!("{} tools now{}", after.len(), if self.readonly() { ", read-only" } else { "" }),
                ms: 0,
            });
        }
    }

    /// Re-read the config file every 2 seconds while the server runs, and
    /// apply its `mcp` section when the file changes. A file with an error
    /// keeps the last good settings (and says so in the call log).
    fn watch_config(self: &Arc<Self>, path: Option<PathBuf>) {
        let Some(path) = path else { return };
        let srv = Arc::downgrade(self);
        let mut stop = self.shutdown.subscribe();
        tokio::spawn(async move {
            let modified = |p: &PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            let mut seen = modified(&path);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                    _ = stop.changed() => return,
                }
                let now = modified(&path);
                if now == seen {
                    continue;
                }
                seen = now;
                let Some(srv) = srv.upgrade() else { return };
                match crate::config::Config::read(Some(&path)) {
                    Ok(c) => srv.set_policy(&c.mcp),
                    Err(e) => log::record(log::Call {
                        at: Timestamp::now(),
                        transport: "server".into(),
                        client: "config file".into(),
                        method: "config".into(),
                        tool: None,
                        args: Value::Null,
                        ok: false,
                        output: format!("{e:#}; the last good mcp settings stay"),
                        ms: 0,
                    }),
                }
            }
        });
    }

    pub fn readonly(&self) -> bool {
        self.forced_readonly || self.policy.read().is_ok_and(|p| p.readonly)
    }

    /// Whether the config leaves this tool on.
    pub fn is_enabled(&self, tool: &str) -> bool {
        self.policy.read().is_ok_and(|p| p.enabled.contains(tool))
    }

    fn enabled_count(&self) -> usize {
        self.policy.read().map(|p| p.enabled.len()).unwrap_or_default()
    }

    /// How many tools a client sees.
    pub fn tool_count(&self) -> usize {
        tools::list(self).len()
    }

    fn client_of(&self, session: Option<&str>) -> String {
        session.and_then(|s| self.sessions.lock().ok()?.get(s).cloned()).unwrap_or_else(|| "unknown".into())
    }
}

/// A running HTTP server.
pub struct Running {
    /// The endpoint, e.g. `http://127.0.0.1:7787/mcp`.
    pub url: String,
    pub token: String,
    pub started: Timestamp,
    task: tokio::task::AbortHandle,
    srv: Arc<Srv>,
}

impl Running {
    /// The context the server is on now (an agent may move it with
    /// `use_context`), or None in the moment a switch holds the connection.
    pub fn context(&self) -> Option<String> {
        self.srv.kube.try_read().ok().map(|k| k.context.clone())
    }

    /// Tools a client sees, and the tools the config turned off.
    pub fn tools(&self) -> (usize, usize) {
        (self.srv.tool_count(), tools::catalog().len() - self.srv.enabled_count())
    }

    pub fn readonly(&self) -> bool {
        self.srv.readonly()
    }

    /// Read-only whatever the config says (`--readonly`, `:mcp ro`).
    pub fn forced_readonly(&self) -> bool {
        self.srv.forced_readonly
    }

    /// Apply a changed config `mcp` section now. Clients see the new tool
    /// list when they list tools again (most do when they reconnect); a
    /// turned-off tool is refused at once.
    pub fn apply(&self, c: &McpConfig) {
        self.srv.set_policy(c);
    }

    /// Stop serving, and stop the port-forwards started through it.
    pub fn stop(&self) {
        self.srv.forwards.stop_all();
        self.srv.shutdown.send_replace(true);
        self.task.abort();
    }

    /// How to add this server to Claude Code.
    pub fn claude_command(&self) -> String {
        format!(
            "claude mcp add --transport http podlight {} --header \"Authorization: Bearer {}\"",
            self.url, self.token
        )
    }

    /// The same as a client config entry (`.mcp.json`, Claude Desktop, IDEs).
    pub fn client_config(&self) -> String {
        let v = json!({ "mcpServers": { "podlight": {
            "type": "http",
            "url": self.url,
            "headers": { "Authorization": format!("Bearer {}", self.token) },
        } } });
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }
}

/// `PODLIGHT_MCP_TOKEN`, else the token kept in the state directory (made on first use).
fn token() -> Result<String> {
    if let Ok(t) = std::env::var("PODLIGHT_MCP_TOKEN")
        && !t.trim().is_empty()
    {
        return Ok(t.trim().to_string());
    }
    let Some(path) = log::state_dir().map(|d| d.join("mcp-token")) else { return web::new_token() };
    if let Ok(t) = std::fs::read_to_string(&path)
        && t.trim().len() >= 16
    {
        return Ok(t.trim().to_string());
    }
    let t = web::new_token()?;
    write_private(&path, &t).with_context(|| format!("saving the MCP token to {}", path.display()))?;
    Ok(t)
}

/// Write a file only its owner can read, from its creation on (a chmod after
/// writing leaves a moment when others can open it).
pub(crate) fn write_private(path: &PathBuf, text: &str) -> Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        let mut mkdir = std::fs::DirBuilder::new();
        mkdir.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut mkdir, 0o700);
        mkdir.create(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)?.write_all(text.as_bytes())?;
    Ok(())
}

/// Start the HTTP server in the background.
pub async fn start(kube: Kube, opts: Options) -> Result<Running> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", opts.port))
        .await
        .with_context(|| format!("listening on 127.0.0.1:{} (is another podlight serving MCP?)", opts.port))?;
    let port = listener.local_addr()?.port();
    let token = token()?;
    let srv = Srv::new(kube, &opts).await;
    srv.watch_config(opts.config_path.clone());
    let guard = Guard { token: token.clone(), port };
    let app = Router::new()
        .route("/mcp", post(http_post).get(http_get).delete(http_delete))
        .layer(middleware::from_fn_with_state(Arc::new(guard), check))
        .with_state(srv.clone());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(Running {
        url: format!("http://127.0.0.1:{port}/mcp"),
        token,
        started: Timestamp::now(),
        task: task.abort_handle(),
        srv,
    })
}

struct Guard {
    token: String,
    port: u16,
}

/// Token, Host and Origin checks for every request.
async fn check(State(g): State<Arc<Guard>>, req: Request, next: Next) -> Response {
    let h = req.headers();
    let host_ok = h.get(header::HOST).and_then(|v| v.to_str().ok()).is_some_and(|host| {
        [format!("127.0.0.1:{}", g.port), format!("localhost:{}", g.port), format!("[::1]:{}", g.port)]
            .iter()
            .any(|ok| ok == host)
    });
    if !host_ok {
        return (StatusCode::FORBIDDEN, "bad Host").into_response();
    }
    // MCP clients send no Origin; a web page always does.
    if let Some(origin) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok())
        && !origin.starts_with("http://127.0.0.1:")
        && !origin.starts_with("http://localhost:")
    {
        return (StatusCode::FORBIDDEN, "cross-origin requests are refused").into_response();
    }
    let bearer = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    if !bearer.is_some_and(|t| web::same(t.trim(), &g.token)) {
        let mut r = (StatusCode::UNAUTHORIZED, "missing or wrong token").into_response();
        r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return r;
    }
    next.run(req).await
}

const SESSION: &str = "mcp-session-id";

async fn http_post(State(srv): State<Arc<Srv>>, headers: HeaderMap, body: Bytes) -> Response {
    let session = headers.get(SESSION).and_then(|v| v.to_str().ok()).map(str::to_string);
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let err = rpc_error(Value::Null, -32700, &format!("parse error: {e}"));
            return (StatusCode::BAD_REQUEST, axum::Json(err)).into_response();
        }
    };
    let out = handle(&srv, msg, "http", session.as_deref()).await;
    let mut resp = match out.reply {
        Some(reply) => axum::Json(reply).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    };
    if let Some(s) = out.new_session
        && let Ok(v) = HeaderValue::from_str(&s)
    {
        resp.headers_mut().insert(SESSION, v);
    }
    resp
}

/// The server-to-client event stream: replies still come back on their POST;
/// this carries `notifications/tools/list_changed` when the config changes
/// which tools are on, and a comment every 25 seconds to keep it open.
async fn http_get(State(srv): State<Arc<Srv>>, headers: HeaderMap) -> Response {
    let wants_events =
        headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|a| a.contains("text/event-stream"));
    if !wants_events {
        return (StatusCode::NOT_ACCEPTABLE, "GET opens an event stream: send Accept: text/event-stream")
            .into_response();
    }
    let changed = srv.tools_changed.subscribe();
    let stop = srv.shutdown.subscribe();
    let stream = futures::stream::unfold((changed, stop, true), |(mut changed, mut stop, first)| async move {
        if first {
            // Tell the client the stream is open.
            return Some((Ok::<_, std::convert::Infallible>(Bytes::from(": podlight\n\n")), (changed, stop, false)));
        }
        if *stop.borrow() {
            return None;
        }
        let event = tokio::select! {
            r = changed.changed() => {
                r.ok()?;
                let n = json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
                format!("event: message\ndata: {n}\n\n")
            }
            _ = stop.changed() => return None,
            _ = tokio::time::sleep(std::time::Duration::from_secs(25)) => ": keep-alive\n\n".to_string(),
        };
        Some((Ok(Bytes::from(event)), (changed, stop, false)))
    });
    let mut resp = axum::body::Body::from_stream(stream).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

async fn http_delete(State(srv): State<Arc<Srv>>, headers: HeaderMap) -> StatusCode {
    if let Some(s) = headers.get(SESSION).and_then(|v| v.to_str().ok())
        && let Ok(mut m) = srv.sessions.lock()
    {
        m.remove(s);
    }
    StatusCode::OK
}

/// Serve MCP on stdin/stdout until stdin closes. Nothing else may print to stdout.
pub async fn serve_stdio(kube: Kube, opts: Options) -> Result<()> {
    let srv = Srv::new(kube, &opts).await;
    srv.watch_config(opts.config_path.clone());
    let session = web::new_token()?;
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    let mut changed = srv.tools_changed.subscribe();
    loop {
        let line = tokio::select! {
            line = lines.next_line() => match line? {
                Some(l) => l,
                None => break,
            },
            r = changed.changed() => {
                if r.is_ok() {
                    let n = json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
                    stdout.write_all(format!("{n}\n").as_bytes()).await?;
                    stdout.flush().await?;
                }
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => {
                let out = handle(&srv, msg, "stdio", Some(&session)).await;
                // stdio has one client: its initialize names the session.
                if let Some(new) = out.new_session
                    && let Ok(mut m) = srv.sessions.lock()
                    && let Some(name) = m.remove(&new)
                {
                    m.insert(session.clone(), name);
                }
                out.reply
            }
            Err(e) => Some(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if let Some(r) = reply {
            stdout.write_all(format!("{r}\n").as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    srv.forwards.stop_all();
    srv.shutdown.send_replace(true);
    Ok(())
}

struct Handled {
    reply: Option<Value>,
    new_session: Option<String>,
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// Answer one JSON-RPC message (`None` for a notification), and log it.
async fn handle(srv: &Arc<Srv>, msg: Value, transport: &str, session: Option<&str>) -> Handled {
    let started = Instant::now();
    let method = msg["method"].as_str().unwrap_or_default().to_string();
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let mut client = srv.client_of(session);
    let mut new_session = None;
    let mut entry = log::Call {
        at: Timestamp::now(),
        transport: transport.into(),
        client: client.clone(),
        method: method.clone(),
        tool: None,
        args: Value::Null,
        ok: true,
        output: String::new(),
        ms: 0,
    };
    let result: Result<Value, (i64, String)> = match method.as_str() {
        "initialize" => {
            let name = params["clientInfo"]["name"].as_str().unwrap_or("unknown");
            let version = params["clientInfo"]["version"].as_str().unwrap_or("");
            client = if version.is_empty() { name.to_string() } else { format!("{name} {version}") };
            entry.client = client.clone();
            let s = web::new_token().unwrap_or_else(|_| format!("{}", Timestamp::now().as_nanosecond()));
            if let Ok(mut m) = srv.sessions.lock() {
                m.insert(s.clone(), client.clone());
            }
            new_session = Some(s);
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
            entry.output = format!("protocol {version}");
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": { "name": "podlight", "title": "podlight (Kubernetes)", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            let list = tools::list(srv);
            entry.output = format!("{} tools", list.len());
            Ok(json!({ "tools": list }))
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default().to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            entry.tool = Some(name.clone());
            entry.args = args.clone();
            let (text, is_error) = match tools::call(srv, &name, &args).await {
                Ok(t) => (t, false),
                Err(e) => (e, true),
            };
            entry.ok = !is_error;
            entry.output = log::preview(&text);
            Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
        }
        "resources/list" => Ok(json!({ "resources": [] })),
        "prompts/list" => Ok(json!({ "prompts": [] })),
        m if m.starts_with("notifications/") => Ok(Value::Null),
        "" => Err((-32600, "invalid request: no method".into())),
        m => Err((-32601, format!("method not found: {m}"))),
    };
    entry.ms = started.elapsed().as_millis() as u64;
    if let Err((_, e)) = &result {
        entry.ok = false;
        entry.output = e.clone();
    }
    log::record(entry);
    let reply = id.map(|id| match result {
        Ok(r) => rpc_result(id, r),
        Err((code, e)) => rpc_error(id, code, &e),
    });
    Handled { reply, new_session }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn srv(readonly: bool) -> Option<Arc<Srv>> {
        // A kube client that never connects: these tests only use the protocol.
        let kube = Kube::offline().ok()?;
        let opts = Options {
            port: 0,
            readonly,
            prices: Prices::from_env(),
            weight: Weighting::default(),
            namespace: Some("default".into()),
            config: McpConfig { disable: vec!["get".into(), "helm_*".into()], ..Default::default() },
            config_path: None,
        };
        Some(Arc::new(Srv {
            kube: RwLock::new(kube),
            resources: RwLock::new(k8s::builtin_resources()),
            forced_readonly: opts.readonly,
            policy: std::sync::RwLock::new(Policy::of(&opts.config)),
            prices: opts.prices,
            weight: opts.weight,
            namespace: RwLock::new(opts.namespace),
            switches: Default::default(),
            config_path: opts.config_path,
            forwards: Default::default(),
            rightsize: Default::default(),
            sessions: Mutex::default(),
            tools_changed: tokio::sync::watch::channel(0).0,
            shutdown: tokio::sync::watch::channel(false).0,
        }))
    }

    /// POST /mcp parses the body before anything else. Deep nesting must be
    /// a parse error, not a stack overflow (RUSTSEC-2026-0650; CodeQL
    /// rust/unsafe-deserialization, dismissed on this basis). The stdio
    /// transport parses each line the same way.
    #[tokio::test]
    async fn deep_json_is_a_parse_error() {
        let s = srv(true).await.expect("an offline client");
        for body in ["[".repeat(1_000_000), format!("{}1{}", "{\"a\":".repeat(200_000), "}".repeat(200_000))] {
            let resp = http_post(State(s.clone()), HeaderMap::new(), Bytes::from(body)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }
        let err = serde_json::from_str::<Value>(&"[".repeat(1_000_000)).unwrap_err().to_string();
        assert!(err.contains("recursion limit"), "{err}");
    }

    #[tokio::test]
    async fn switching_context_drops_the_old_namespace() {
        let s = srv(false).await.expect("an offline client");
        *s.namespace.write().await = Some("team-a".into());
        let mut next = Kube::offline().unwrap();
        next.context = "other".into();
        next.default_ns = "shop".into();
        let running = Running {
            url: String::new(),
            token: String::new(),
            started: Timestamp::now(),
            task: tokio::spawn(async {}).abort_handle(),
            srv: s.clone(),
        };
        let (first, second) = (s.begin_switch(), s.begin_switch());
        let mut late = Kube::offline().unwrap();
        late.context = "picked-first".into();
        assert!(!s.switch(late, k8s::builtin_resources(), first).await, "a later switch is under way");
        assert!(s.switch(next, k8s::builtin_resources(), second).await);
        assert_eq!(s.kube.read().await.context, "other");
        assert_eq!(running.context().as_deref(), Some("other"), "the terminal UI names the context it moved to");
        assert_eq!(tools::namespace_of(&s, &json!({})).await.unwrap(), "shop");
        assert_eq!(tools::namespace_of(&s, &json!({"namespace": "ops"})).await.unwrap(), "ops");
        assert!(tools::namespace_of(&s, &json!({"namespace": "all"})).await.is_err());
    }

    #[tokio::test]
    async fn speaks_json_rpc() {
        let s = srv(true).await.expect("an offline client");
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "clientInfo": {"name": "test", "version": "1"}}});
        let out = handle(&s, init, "test", None).await;
        let reply = out.reply.unwrap();
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
        let session = out.new_session.unwrap();
        assert_eq!(s.client_of(Some(&session)), "test 1");

        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert!(handle(&s, note, "test", Some(&session)).await.reply.is_none());

        let list = handle(&s, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}), "test", Some(&session)).await;
        let reply = list.reply.unwrap();
        let names: Vec<String> = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"list_resources".to_string()));
        assert!(!names.contains(&"delete".to_string()), "read-only hides writes");
        assert!(!names.contains(&"get".to_string()) && !names.contains(&"helm_get".to_string()), "disabled");
        assert!(
            reply["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["annotations"]["destructiveHint"] == false || t["name"] == "run_plugin")
        );
        let call =
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "get", "arguments": {}}});
        let r = handle(&s, call, "test", Some(&session)).await.reply.unwrap();
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("turned off"));

        let call =
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "delete", "arguments": {}}});
        let r = handle(&s, call, "test", Some(&session)).await.reply.unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("read-only"));

        // Changing which tools are on tells the clients once; the same settings again do not.
        let changed = s.tools_changed.subscribe();
        s.set_policy(&McpConfig { disable: vec!["logs".into()], ..Default::default() });
        assert!(changed.has_changed().unwrap());
        assert!(!s.is_enabled("logs") && s.is_enabled("get"));
        let before = *s.tools_changed.borrow();
        s.set_policy(&McpConfig { disable: vec!["logs".into()], ..Default::default() });
        // A write tool turned off while read-only hides it anyway: no change a client sees.
        s.set_policy(&McpConfig { disable: vec!["logs".into(), "delete".into()], ..Default::default() });
        assert_eq!(*s.tools_changed.borrow(), before);

        let bad = handle(&s, json!({"jsonrpc": "2.0", "id": 4, "method": "nope"}), "test", None).await;
        assert_eq!(bad.reply.unwrap()["error"]["code"], -32601);
    }
}
