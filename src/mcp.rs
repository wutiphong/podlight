//! MCP server: lets an AI agent (Claude Code, an IDE, any MCP client) use
//! podlight's features as tools.
//!
//! Two transports:
//! - HTTP (MCP "streamable HTTP", answering each request with one JSON
//!   reply) on 127.0.0.1, started from the terminal UI with `:mcp`, with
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
use chrono::{DateTime, Utc};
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
    pub namespace: Option<String>,
    pub forwards: web::forward::Forwards,
    /// Session id → client name, from `initialize`.
    sessions: Mutex<HashMap<String, String>>,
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
            namespace: opts.namespace.clone(),
            forwards: Default::default(),
            sessions: Mutex::default(),
        })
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
    pub context: String,
    pub started: DateTime<Utc>,
    task: tokio::task::AbortHandle,
    srv: Arc<Srv>,
}

impl Running {
    /// Stop serving, and stop the port-forwards started through it.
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
        if let Ok(mut p) = self.srv.policy.write() {
            *p = Policy::of(c);
        }
    }

    pub fn stop(&self) {
        self.srv.forwards.stop_all();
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

fn write_private(path: &PathBuf, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Start the HTTP server in the background.
pub async fn start(kube: Kube, opts: Options) -> Result<Running> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", opts.port))
        .await
        .with_context(|| format!("listening on 127.0.0.1:{} (is another podlight serving MCP?)", opts.port))?;
    let port = listener.local_addr()?.port();
    let token = token()?;
    let context = kube.context.clone();
    let srv = Srv::new(kube, &opts).await;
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
        context,
        started: Utc::now(),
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

/// No server-to-client stream: every reply comes back on its POST.
async fn http_get() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, "this server answers on the POST; it opens no event stream").into_response()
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
    let session = web::new_token()?;
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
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
        at: Utc::now(),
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
            let s = web::new_token().unwrap_or_else(|_| format!("{}", Utc::now().timestamp_nanos_opt().unwrap_or(0)));
            if let Ok(mut m) = srv.sessions.lock() {
                m.insert(s.clone(), client.clone());
            }
            new_session = Some(s);
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
            entry.output = format!("protocol {version}");
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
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
        };
        Some(Arc::new(Srv {
            kube: RwLock::new(kube),
            resources: RwLock::new(k8s::builtin_resources()),
            forced_readonly: opts.readonly,
            policy: std::sync::RwLock::new(Policy::of(&opts.config)),
            prices: opts.prices,
            weight: opts.weight,
            namespace: opts.namespace,
            forwards: Default::default(),
            sessions: Mutex::default(),
        }))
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

        let bad = handle(&s, json!({"jsonrpc": "2.0", "id": 4, "method": "nope"}), "test", None).await;
        assert_eq!(bad.reply.unwrap()["error"]["code"], -32601);
    }
}
