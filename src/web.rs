//! Local web UI: an HTTP server on 127.0.0.1 that serves a single-page app
//! (`src/web/`, embedded in the binary) and a JSON API over the same
//! Kubernetes layer the TUI uses.
//!
//! Security: the server binds to loopback only and every request needs the
//! random token printed with the URL. The token is swapped for an HttpOnly,
//! SameSite=Strict cookie on the first visit. The Host header must name the
//! loopback address (against DNS rebinding), and requests that change anything
//! must come from the page itself (Origin check). `--readonly` refuses every
//! write, as in the TUI. Writes reach the activity history through
//! `history::AuditLayer` like any other request; terminals and port-forwards
//! are recorded where they start.
//!
//! Stopping the server (`:web stop`) also ends its log streams, terminals
//! and port-forwards.

mod access;
pub(crate) mod act;
mod contexts;
pub(crate) mod files;
pub(crate) mod forward;
mod gitops;
mod helm;
mod listwatch;
mod live;
pub(crate) mod local;
mod netpol;
mod relate;
mod revisions;
mod scan;
pub(crate) mod settings;
mod term;
mod timeline;
mod why;

use std::{collections::HashMap, convert::Infallible, io::Read as _, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use axum::{
    Json, Router,
    extract::{Query, Request, State, WebSocketUpgrade},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Redirect, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post, put},
};
use futures::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{RwLock, watch};

use crate::{
    cost::{self, Prices},
    data,
    doctor::{self, Weighting},
    events::{self, EventQuery},
    explain::{self, Item},
    history,
    k8s::{self, Kube, ListQuery, LogSpec, LogTarget, Resource, TableData},
    metrics::{self, PodScope},
    pulses,
};

const INDEX: &str = include_str!("web/index.html");
const APP_JS: &str = include_str!("web/app.js");
const STYLE: &str = include_str!("web/style.css");
const FAVICON: &str = include_str!("web/favicon.svg");
// xterm.js (MIT, see web/vendor/LICENSE-xterm), for terminals in the page.
const XTERM_JS: &str = include_str!("web/vendor/xterm.js");
const XTERM_CSS: &str = include_str!("web/vendor/xterm.css");
const XTERM_FIT: &str = include_str!("web/vendor/addon-fit.js");

/// Files served without the token: they hold no cluster data.
const STATIC: [&str; 6] =
    ["/app.js", "/style.css", "/favicon.svg", "/vendor/xterm.js", "/vendor/xterm.css", "/vendor/addon-fit.js"];

/// Port tried first; if it is taken, any free port.
pub const DEFAULT_PORT: u16 = 7777;

pub struct Options {
    pub port: u16,
    pub readonly: bool,
    pub prices: Prices,
    pub weight: Weighting,
    /// Namespace the page opens in; `None` = all namespaces.
    pub namespace: Option<String>,
    /// The config file (`--config` or the default), the same one the TUI uses.
    pub config_path: Option<std::path::PathBuf>,
}

/// A running server.
pub struct Running {
    /// The URL to show, with the access token. To open a browser, use
    /// [`Self::open`]: this one stays valid as long as the server runs.
    pub url: String,
    task: tokio::task::AbortHandle,
    srv: Arc<Srv>,
}

impl Running {
    /// Open the page in the browser, with a code that works once.
    pub fn open(&self) {
        if let Ok(code) = self.srv.new_code() {
            let _ = crate::app::open_url(&format!("http://127.0.0.1:{}/?token={code}", self.srv.port));
        }
    }

    /// The context the page is on (it switches its own), or None while a
    /// switch holds the connection.
    pub fn context(&self) -> Option<String> {
        self.srv.conn.try_read().ok().map(|c| c.kube.context.clone())
    }

    /// Stop serving, and end open log streams, terminals and port-forwards.
    pub fn stop(&self) {
        let _ = self.srv.shutdown.send(true);
        self.srv.forwards.stop_all();
        self.task.abort();
    }
}

#[derive(Clone)]
pub(crate) struct Conn {
    kube: Kube,
    resources: Arc<Vec<Resource>>,
    server_version: String,
}

tokio::task_local! {
    /// The connection a request was checked against ([`pin_context`]).
    static PINNED: Conn;
}

impl Srv {
    /// The connection of the request being answered, so a context switch
    /// halfway through it cannot move it to another cluster; outside a request
    /// (the metrics poller), the server's. A copy, so the lock is not held while a handler
    /// waits on the cluster: a context switch takes the write lock, and with
    /// a reader holding it through a slow call (a drain, an unreachable
    /// cluster) every other request would queue behind the switch.
    pub(crate) async fn current(&self) -> Conn {
        match PINNED.try_with(Conn::clone) {
            Ok(c) => c,
            Err(_) => self.conn.read().await.clone(),
        }
    }

    /// A code to open the page with, in place of the token: it works once and
    /// for [`CODE_TTL`], as other users of the machine can read the command
    /// line of the browser it is handed to.
    fn new_code(&self) -> Result<String> {
        let code = new_token()?;
        let mut codes = self.codes.lock().unwrap();
        codes.retain(|(_, at)| at.elapsed() < CODE_TTL);
        codes.push((code.clone(), std::time::Instant::now()));
        Ok(code)
    }

    /// Whether the query's `token` is an unused code; it is used up by this.
    fn take_code(&self, query: Option<&str>) -> bool {
        let Some(given) = query_token(query) else { return false };
        let mut codes = self.codes.lock().unwrap();
        codes.retain(|(_, at)| at.elapsed() < CODE_TTL);
        let Some(i) = codes.iter().position(|(c, _)| same(c, given)) else { return false };
        codes.remove(i);
        true
    }
}

/// How long a code to open the page with works: a browser may have to start.
const CODE_TTL: std::time::Duration = std::time::Duration::from_secs(120);

pub(crate) struct Srv {
    conn: RwLock<Conn>,
    token: String,
    /// Codes from [`Srv::new_code`] not used yet.
    codes: std::sync::Mutex<Vec<(String, std::time::Instant)>>,
    port: u16,
    readonly: bool,
    prices: Prices,
    weight: Weighting,
    /// The namespace the page opens in; `None` = all. After a context switch,
    /// the new context's own.
    namespace: std::sync::Mutex<Option<String>>,
    /// Set to true when the server stops; long-lived streams watch it.
    shutdown: watch::Sender<bool>,
    forwards: forward::Forwards,
    /// Doctor and cost reports, kept a little so that opening the overview,
    /// doctor or cost again does not scan the cluster again.
    scans: std::sync::Mutex<Scans>,
    live: live::Live,
    /// metrics-server samples for the Right-size page, while it asks.
    rightsize: crate::rightsize::Samplers,
    /// The config file: aliases, hotkeys, plugins, skin and columns.
    settings: settings::Settings,
    /// A newer podlight release, if the update check found one.
    update: std::sync::Mutex<Option<crate::update::Update>>,
    /// Connections to a context begun ([`connect_to`]), so that the context
    /// picked last wins, not the one that logs in last.
    switches: std::sync::atomic::AtomicU64,
}

type S = State<Arc<Srv>>;

/// Check for a newer podlight while the server runs, for the page's header:
/// every hour of wall-clock time (GitHub itself at most every six hours), as
/// long as the config file (read each minute) and the environment allow it.
/// Stopping the server ends it.
async fn check_updates(srv: Arc<Srv>) {
    let mut stop = srv.shutdown.subscribe();
    let mut asked = None;
    let path = srv.settings.path();
    let read = path.clone();
    let start = tokio::task::spawn_blocking(move || {
        crate::update::Switch::read_at_start(read.as_deref(), crate::update::now())
    });
    let Ok(mut switch) = start.await else { return };
    loop {
        // The file is read off the runtime's threads.
        let (mut s, read) = (switch.clone(), path.clone());
        let Ok((s, on)) = tokio::task::spawn_blocking(move || {
            let on = s.on(read.as_deref(), crate::update::now());
            (s, on)
        })
        .await
        else {
            return;
        };
        switch = s;
        if !on {
            *srv.update.lock().unwrap() = None;
            asked = None;
        } else if crate::update::due(asked, crate::update::now()) {
            asked = Some(crate::update::now());
            let found = crate::update::check().await;
            *srv.update.lock().unwrap() = found;
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
            _ = stop.wait_for(|s| *s) => break,
        }
    }
}

/// Bind to loopback, start serving in the background, and return the URL.
pub async fn start(kube: Kube, opts: Options) -> Result<Running> {
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", opts.port)).await {
        Ok(l) => l,
        Err(_) if opts.port == DEFAULT_PORT => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?,
        Err(e) => return Err(e).with_context(|| format!("binding 127.0.0.1:{}", opts.port)),
    };
    let port = listener.local_addr()?.port();
    let token = new_token()?;
    let (resources, server_version) = tokio::join!(kube.discover(), kube.server_version());
    let srv = Arc::new(Srv {
        conn: RwLock::new(Conn {
            kube,
            resources: Arc::new(resources.unwrap_or_else(|_| k8s::builtin_resources())),
            server_version: server_version.unwrap_or_else(|_| "n/a".into()),
        }),
        token: token.clone(),
        codes: Default::default(),
        port,
        readonly: opts.readonly,
        prices: opts.prices,
        weight: opts.weight,
        namespace: std::sync::Mutex::new(opts.namespace),
        shutdown: watch::channel(false).0,
        forwards: forward::Forwards::default(),
        scans: Default::default(),
        live: live::Live::default(),
        rightsize: Default::default(),
        settings: settings::Settings::new(opts.config_path),
        update: Default::default(),
        switches: Default::default(),
    });
    tokio::spawn(check_updates(srv.clone()));
    tokio::spawn(live::poll(srv.clone(), srv.shutdown.subscribe()));
    let app = router(srv.clone());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(Running { url: format!("http://127.0.0.1:{port}/?token={token}"), task: task.abort_handle(), srv })
}

fn router(srv: Arc<Srv>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(|| async { ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], APP_JS) }))
        .route("/style.css", get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], STYLE) }))
        .route("/favicon.svg", get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], FAVICON) }))
        .route(
            "/vendor/xterm.js",
            get(|| async { ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], XTERM_JS) }),
        )
        .route("/vendor/xterm.css", get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], XTERM_CSS) }))
        .route(
            "/vendor/addon-fit.js",
            get(|| async { ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], XTERM_FIT) }),
        )
        .route("/api/info", get(info))
        .route("/api/context", post(switch_context))
        .route("/api/contexts", get(contexts::list))
        .route("/api/contexts/rename", post(contexts::rename))
        .route("/api/contexts/delete", post(contexts::delete))
        .route("/api/contexts/default", post(contexts::set_default))
        .route("/api/contexts/add", post(contexts::add))
        .route("/api/resources", get(resources))
        .route("/api/namespaces", get(namespaces))
        .route("/api/list", get(list))
        .route("/api/list/watch", get(listwatch::list))
        .route("/api/object", get(object))
        .route("/api/events", get(events_list))
        .route("/api/logs", get(logs))
        .route("/api/doctor", get(doctor_report))
        .route("/api/cost", get(cost_report))
        .route("/api/deprecations", get(deprecations_report))
        .route("/api/rightsize", get(rightsize_report))
        .route("/api/history", get(history_list))
        .route("/api/explain", get(explain_view))
        .route("/api/action", post(act::action))
        .route("/api/containers", get(act::containers_text))
        .route("/api/file", get(files::download))
        .route(
            "/api/file/upload",
            post(files::upload).layer(axum::extract::DefaultBodyLimit::max(files::MAX_BYTES + 4096)),
        )
        .route("/api/overview", get(overview))
        .route("/api/pulses", get(pulses_sample))
        .route("/api/xray", get(xray_tree))
        .route("/api/jq", post(jq_lines).layer(axum::extract::DefaultBodyLimit::max(JQ_MAX_BYTES)))
        .route("/api/term", get(terminal))
        .route("/api/forwards", get(forwards_list))
        .route("/api/forward", post(forward_start))
        .route("/api/forward/stop", post(forward_stop))
        .route("/api/bench", post(bench_run))
        .route("/api/helm", get(helm::list))
        .route("/api/helm/history", get(helm::history))
        .route("/api/helm/text", get(helm::text))
        .route("/api/helm/action", post(helm::action))
        .route("/api/helm/charts", get(helm::charts))
        .route("/api/helm/repos", get(helm::repos))
        .route("/api/helm/versions", get(helm::versions))
        .route("/api/helm/chart-values", get(helm::chart_values))
        .route("/api/helm/release-chart", get(helm::release_chart))
        .route("/api/relations", get(relate::relations))
        .route("/api/diff", get(revisions::diff))
        .route("/api/why", get(why::why))
        .route("/api/timeline", get(timeline::get))
        .route("/api/gitops", get(gitops::list))
        .route("/api/gitops/managed", get(gitops::managed))
        .route("/api/gitops/ask", get(gitops::ask))
        .route("/api/manager", get(gitops::manager))
        .route("/api/drain", get(act::drain_check))
        .route("/api/netpol", get(netpol::netpol))
        .route("/api/reach", get(netpol::reach))
        .route("/api/metrics", get(live::chart))
        .route("/api/prom", get(live::prom_charts))
        .route("/api/rbac", get(access::table))
        .route("/api/config", get(settings::get).put(settings::save))
        .route("/api/config/mcp", put(settings::save_mcp))
        .route("/api/config/theme", put(settings::save_theme))
        .route("/api/config/columns", put(settings::save_columns))
        .route("/api/plugin", post(settings::run))
        .route("/api/vulns", get(scan::scan))
        .route("/api/local/dir", get(local::dir))
        .route("/api/local/file", get(local::file))
        .route("/api/local/template", get(local::template))
        .route("/api/local/run", post(local::run))
        .layer(middleware::from_fn_with_state(srv.clone(), pin_context))
        .layer(middleware::from_fn_with_state(srv.clone(), forget_scans))
        .layer(middleware::from_fn_with_state(srv.clone(), guard))
        .with_state(srv)
}

/// 16 random bytes as hex.
pub(crate) fn new_token() -> Result<String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .context("reading /dev/urandom for the web UI token")?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Compare without stopping at the first difference.
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Cookies are shared by every port of a host, so the name carries the port.
fn cookie_name(port: u16) -> String {
    format!("podlight_{port}")
}

fn cookie_ok(headers: &HeaderMap, token: &str, port: u16) -> bool {
    let name = cookie_name(port);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .any(|c| c.trim().split_once('=').is_some_and(|(k, v)| k == name && same(v, token)))
}

/// Hosts the page may be reached as: loopback only, which stops DNS rebinding.
fn host_ok(host: &str, port: u16) -> bool {
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

/// Pure check of a request's access, apart from the response it leads to.
#[derive(Debug, PartialEq)]
enum Access {
    Allow,
    /// A valid `?token=` on the page: set the cookie and drop the token from the URL.
    SetCookie,
    BadHost,
    NoToken,
    BadOrigin,
}

fn query_token(query: Option<&str>) -> Option<&str> {
    query?.split('&').find_map(|kv| kv.strip_prefix("token="))
}

fn access(method: &Method, path: &str, query: Option<&str>, headers: &HeaderMap, token: &str, port: u16) -> Access {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or_default();
    if !host_ok(host, port) {
        return Access::BadHost;
    }
    if STATIC.contains(&path) {
        return Access::Allow;
    }
    if path == "/" && query_token(query).is_some_and(|t| same(t, token)) {
        return Access::SetCookie;
    }
    if !cookie_ok(headers, token, port) {
        return Access::NoToken;
    }
    // Cookies are not kept apart by port, so a page served on another
    // 127.0.0.1 port (a port-forwarded app, say) carries this one's cookie.
    // Browsers say where a request comes from: the API answers only the page
    // itself (same-origin) or one typed in the address bar (none). A client
    // that sends no such header (curl) still needs the token.
    let site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());
    if path.starts_with("/api/") && site.is_some_and(|s| s != "same-origin" && s != "none") {
        return Access::BadOrigin;
    }
    if method != Method::GET || path == "/api/term" {
        // Only the page itself may change things or open a terminal: a request
        // from another site carries that site's Origin (and, being
        // SameSite=Strict, no cookie). WebSockets are GETs, so the terminal
        // is checked by path.
        let origin = headers.get(header::ORIGIN).and_then(|o| o.to_str().ok());
        if origin != Some(format!("http://{host}").as_str()) {
            return Access::BadOrigin;
        }
    }
    Access::Allow
}

/// Requests from the page that change the cluster: kept doctor and cost
/// reports are dropped once one succeeds, so the next view scans anew.
/// (Changes made elsewhere, by MCP or the terminal UI, show within a minute.)
const CHANGES_CLUSTER: [&str; 5] =
    ["/api/action", "/api/helm/action", "/api/plugin", "/api/local/run", "/api/file/upload"];

/// Whether a request is about the cluster the page shows. The others are about
/// the page itself, its config file and the kubeconfig, and work whichever
/// context the server is on (a page finds out about a switch from them).
fn about_cluster(path: &str) -> bool {
    path.starts_with("/api/")
        && path != "/api/info"
        && path != "/api/context"
        && path != "/api/config"
        && !path.starts_with("/api/contexts")
        && !path.starts_with("/api/config/")
}

#[derive(Deserialize)]
struct PageContext {
    /// The context the page was drawn for.
    ctx: Option<String>,
}

/// Every tab of the page shares this server's one connection, so each request
/// says which context its page shows (`ctx`). When another tab has switched
/// since, it is refused: a delete confirmed on one cluster must not run on
/// another. One that changes something or opens a shell must say it.
fn other_context(method: &Method, uri: &axum::http::Uri, current: &str) -> bool {
    let ctx = Query::<PageContext>::try_from_uri(uri).ok().and_then(|q| q.0.ctx);
    match ctx {
        Some(c) => c != current,
        None => method != Method::GET || uri.path() == "/api/term",
    }
}

async fn pin_context(State(srv): S, req: Request, next: Next) -> Response {
    if !about_cluster(req.uri().path()) {
        return next.run(req).await;
    }
    let conn = srv.conn.read().await.clone();
    if other_context(req.method(), req.uri(), &conn.kube.context) {
        let now = &conn.kube.context;
        let error = format!("not done: podlight's web UI is on context {now} now, not the one this page shows");
        return (StatusCode::CONFLICT, Json(json!({ "error": error, "context": now }))).into_response();
    }
    PINNED.scope(conn, next.run(req)).await
}

async fn forget_scans(State(srv): S, req: Request, next: Next) -> Response {
    let changes = req.method() == Method::POST && CHANGES_CLUSTER.contains(&req.uri().path());
    let resp = next.run(req).await;
    if changes && resp.status().is_success() {
        *srv.scans.lock().unwrap() = Scans::default();
    }
    resp
}

async fn guard(State(srv): S, req: Request, next: Next) -> Response {
    let mut verdict = access(req.method(), req.uri().path(), req.uri().query(), req.headers(), &srv.token, srv.port);
    // A code is used up even when the browser has the cookie already.
    if matches!(verdict, Access::Allow | Access::NoToken)
        && req.method() == Method::GET
        && req.uri().path() == "/"
        && srv.take_code(req.uri().query())
    {
        verdict = Access::SetCookie;
    }
    let mut resp = match verdict {
        Access::Allow => next.run(req).await,
        Access::SetCookie => {
            let cookie = format!("{}={}; Path=/; HttpOnly; SameSite=Strict", cookie_name(srv.port), srv.token);
            let mut r = Redirect::to("/").into_response();
            if let Ok(v) = HeaderValue::from_str(&cookie) {
                r.headers_mut().insert(header::SET_COOKIE, v);
            }
            r
        }
        Access::BadHost => (StatusCode::FORBIDDEN, "podlight: unexpected Host header").into_response(),
        Access::BadOrigin => (StatusCode::FORBIDDEN, "podlight: request from another origin").into_response(),
        Access::NoToken if req.uri().path().starts_with("/api/") => {
            (StatusCode::UNAUTHORIZED, Json(json!({"error": "open the URL podlight printed (it carries the token)"})))
                .into_response()
        }
        Access::NoToken => (
            StatusCode::UNAUTHORIZED,
            Html("<!doctype html><title>podlight</title><p>Open the URL that podlight printed: it carries the access token.</p>"),
        )
            .into_response(),
    };
    let h = resp.headers_mut();
    // Styles allow 'unsafe-inline' because xterm.js injects its own <style>;
    // scripts stay 'self' only, and the page never inserts HTML from data.
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        ),
    );
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn index() -> Html<&'static str> {
    Html(INDEX)
}

/// An error as a JSON response.
pub(crate) struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        // The API server's message, not kube's dump of its whole Status.
        if let Some(kube::Error::Api(s)) = e.downcast_ref::<kube::Error>() {
            let code = StatusCode::from_u16(s.code).unwrap_or(StatusCode::BAD_GATEWAY);
            return ApiError(code, format!("{} ({})", s.message, s.reason));
        }
        ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}"))
    }
}

pub(crate) fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

type ApiResult = Result<Json<Value>, ApiError>;

/// A resource by its kubectl name (`deployments.apps`), else any name kubectl takes.
pub(crate) fn find_resource(list: &[Resource], q: &str) -> Option<Resource> {
    list.iter().find(|r| r.kubectl_name() == q).or_else(|| list.iter().find(|r| r.matches(q))).cloned()
}

fn resource_json(r: &Resource) -> Value {
    json!({
        "name": r.kubectl_name(),
        "plural": r.plural,
        "kind": r.kind,
        "group": r.group,
        "version": r.version,
        "namespaced": r.namespaced,
        "short": r.short_names,
        "singular": r.singular,
        "verbs": r.verbs,
    })
}

pub fn table_json(t: &TableData) -> Value {
    json!({
        "columns": t.columns.iter().map(|c| json!({"name": c.name, "priority": c.priority})).collect::<Vec<_>>(),
        "rows": t.rows.iter().map(|r| json!({"name": r.name, "namespace": r.namespace, "cells": r.cells})).collect::<Vec<_>>(),
    })
}

fn items_json(items: &[Item]) -> Vec<Value> {
    items
        .iter()
        .map(|i| match i {
            Item::Note(n) => json!({ "note": n }),
            Item::Cmd(c) => json!({ "cmd": c }),
        })
        .collect()
}

/// `ns` from the page: empty or `all` = every namespace.
fn ns_param(ns: &Option<String>) -> Option<String> {
    ns.clone().filter(|n| !n.is_empty() && n != "all")
}

/// How a Secret's values are decoded: the go-template kubectl line.
fn decoded_explain(cmds: &explain::Cmds, res: &Resource, ns: &str, name: &str) -> Vec<Item> {
    let mut items = vec![explain::note("The Secret's data, base64-decoded by podlight:")];
    items.extend(explain::object(cmds, res, Some(ns), name).split_off(4));
    items
}

/// How the Data tab reads a ConfigMap or Secret, and how it saves a change.
fn data_explain(cmds: &explain::Cmds, res: &Resource, ns: &str, name: &str) -> Vec<Item> {
    let mut items = if res.kind == "Secret" {
        let mut items = vec![explain::note("The Secret's data, base64-decoded by podlight:")];
        items.extend(
            explain::object(cmds, res, Some(ns), name)
                .into_iter()
                .filter(|i| matches!(i, Item::Cmd(c) if c.contains("base64decode"))),
        );
        items
    } else {
        explain::yaml(cmds, res, Some(ns), name)
    };
    items.extend(act::kubectl(cmds, "edit-data", res, Some(ns), name));
    items
}

/// Record that the page read something, as the TUI does when a view opens.
fn note_read(context: &str, title: &str, items: &[Item]) {
    let Some(cmd) = items.iter().find_map(|i| if let Item::Cmd(c) = i { Some(c) } else { None }) else { return };
    let words: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
    let verb = history::classify_command(&words).map(|c| c.1).unwrap_or_else(|| "get".into());
    history::add(context, history::Kind::Read, &verb, &format!("web: {title}"), cmd, "ok");
}

async fn info(State(srv): S) -> Json<Value> {
    let c = srv.current().await;
    let contexts: Vec<String> = c.kube.contexts().into_iter().map(|c| c.name).collect();
    let namespace = srv.namespace.lock().unwrap().clone().unwrap_or_default();
    Json(json!({
        "context": c.kube.context,
        "cluster": c.kube.cluster,
        "user": c.kube.user,
        "server_version": c.server_version,
        "version": env!("CARGO_PKG_VERSION"),
        "namespace": if namespace.is_empty() { "all".to_string() } else { namespace },
        "default_namespace": c.kube.default_ns,
        "readonly": srv.readonly,
        "contexts": contexts,
        "update": *srv.update.lock().unwrap(),
        // What the Terminal tab's debug mode adds when no image is typed.
        "debug_image": crate::app::debug_image(),
    }))
}

#[derive(Deserialize)]
struct ContextBody {
    name: String,
}

async fn switch_context(State(srv): S, Json(body): Json<ContextBody>) -> ApiResult {
    connect_to(&srv, &body.name).await?;
    let ns = srv.conn.read().await.kube.default_ns.clone();
    *srv.namespace.lock().unwrap() = Some(ns);
    history::add(&body.name, history::Kind::Command, "web: context", &body.name, "switch context", "ok");
    Ok(Json(json!({ "context": body.name })))
}

/// Point the page's connection at context `name` (a switch, or its own
/// context renamed in the kubeconfig: a new client records history under it).
/// A connection begun after this one (another pick, from this tab or
/// another) wins, even when this one logs in later: it is then refused.
pub(crate) async fn connect_to(srv: &Srv, name: &str) -> anyhow::Result<()> {
    use std::sync::atomic::Ordering;
    let ticket = srv.switches.fetch_add(1, Ordering::SeqCst) + 1;
    let kube = Kube::connect(Some(name.to_string())).await?;
    let (resources, version) = tokio::join!(kube.discover(), kube.server_version());
    let mut c = srv.conn.write().await;
    if srv.switches.load(Ordering::SeqCst) != ticket {
        anyhow::bail!("not switched to {name}: a context picked after it came first");
    }
    srv.rightsize.moved(&c.kube, &kube);
    *c = Conn {
        kube,
        resources: Arc::new(resources.unwrap_or_else(|_| k8s::builtin_resources())),
        server_version: version.unwrap_or_else(|_| "n/a".into()),
    };
    srv.live.reset(&c.kube.context);
    *srv.scans.lock().unwrap() = Scans::default();
    Ok(())
}

async fn resources(State(srv): S) -> Json<Value> {
    let c = srv.current().await;
    let mut list: Vec<&Resource> = c.resources.iter().filter(|r| r.can("list")).collect();
    list.sort_by(|a, b| a.plural.cmp(&b.plural).then(a.group.cmp(&b.group)));
    Json(Value::Array(list.into_iter().map(resource_json).collect()))
}

async fn namespaces(State(srv): S) -> ApiResult {
    let c = srv.current().await;
    let res = find_resource(&c.resources, "namespaces").ok_or_else(|| anyhow!("namespaces not found"))?;
    let q = ListQuery { resource: res, namespace: None, label_selector: None, field_selector: None };
    let mut names: Vec<String> = c.kube.list_table(&q).await?.rows.into_iter().map(|r| r.name).collect();
    names.sort();
    Ok(Json(json!(names)))
}

#[derive(Deserialize, Default)]
struct Target {
    res: Option<String>,
    ns: Option<String>,
    name: Option<String>,
    label: Option<String>,
    /// `yaml`, `describe` or `json`.
    view: Option<String>,
    container: Option<String>,
    previous: Option<bool>,
    all: Option<bool>,
    since: Option<i64>,
    warnings: Option<bool>,
    kind: Option<String>,
    weight: Option<String>,
    by_namespace: Option<bool>,
    /// Refreshes pass this so the history keeps one read per view.
    quiet: Option<bool>,
    /// Scan anew (the refresh button) rather than reuse a recent report.
    fresh: Option<bool>,
}

impl Target {
    fn resource(&self, list: &[Resource]) -> Result<Resource, ApiError> {
        let name = self.res.as_deref().ok_or_else(|| bad("missing res"))?;
        find_resource(list, name).ok_or_else(|| bad(format!("unknown resource {name:?}")))
    }

    fn name(&self) -> Result<&str, ApiError> {
        self.name.as_deref().filter(|n| !n.is_empty()).ok_or_else(|| bad("missing name"))
    }

    fn list_query(&self, list: &[Resource]) -> Result<ListQuery, ApiError> {
        let resource = self.resource(list)?;
        // `a,b`: several namespaces, listed one by one and merged.
        let namespace = ns_param(&self.ns)
            .filter(|_| resource.namespaced)
            .map(|n| k8s::namespace_set(&n))
            .transpose()
            .map_err(bad)?;
        let label_selector = self.label.clone().filter(|l| !l.is_empty());
        Ok(ListQuery { resource, namespace, label_selector, field_selector: None })
    }

    fn log_spec(&self, list: &[Resource]) -> Result<LogSpec, ApiError> {
        let res = self.resource(list)?;
        let name = self.name()?.to_string();
        let ns = ns_param(&self.ns).ok_or_else(|| bad("logs need a namespace"))?;
        let target = if res.kind == "Pod" {
            LogTarget::Pod { pod: name, container: self.container.clone().filter(|c| !c.is_empty()) }
        } else if k8s::has_pod_selector(&res.kind) {
            LogTarget::Workload { res, name }
        } else {
            return Err(bad(format!("{} has no logs", res.kind)));
        };
        Ok(LogSpec {
            ns,
            target,
            all_containers: self.all.unwrap_or(false),
            previous: self.previous.unwrap_or(false),
            since: self.since.filter(|s| *s > 0),
        })
    }

    fn event_query(&self) -> EventQuery {
        let object = match (&self.kind, &self.name) {
            (Some(k), Some(n)) if !k.is_empty() && !n.is_empty() => Some((k.clone(), n.clone())),
            _ => None,
        };
        EventQuery { namespace: ns_param(&self.ns), warnings_only: self.warnings.unwrap_or(false), object }
    }
}

async fn list(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let c = srv.current().await;
    let q = t.list_query(&c.resources)?;
    let (table, failed) = c.kube.list_table_parts(&q).await?;
    let (out, cols) = list_json(&srv, &c.kube, &q, table, failed).await;
    if !t.quiet.unwrap_or(false) {
        let items = explain::list(&explain::Cmds { context: &c.kube.context }, &q, &cols);
        note_read(&c.kube.context, &q.resource.plural, &items);
    }
    Ok(Json(out))
}

/// A list as the page shows it: CPU/MEM added, the config's columns picked;
/// and the columns shown, for the explain note.
async fn list_json(
    srv: &Srv,
    kube: &Kube,
    q: &ListQuery,
    mut table: TableData,
    failed: Vec<String>,
) -> (Value, Vec<String>) {
    srv.live.add_columns(kube, &q.resource.kind, q.namespace.as_deref(), &mut table).await;
    // TLS Secrets: when their certificates expire, as a wide column (cached
    // for 30s, so the page's refreshes do not list them each time).
    if doctor::is_secrets(&q.resource)
        && let Ok(e) = doctor::tls_expiry(kube, q.namespace.as_deref()).await
    {
        doctor::add_expires_column(&mut table, &e, jiff::Timestamp::now());
    }
    // Every column, before the config picks some, for the page's Columns… dialog.
    let all: Vec<Value> = table
        .columns
        .iter()
        .filter(|c| c.name != "NAMESPACE")
        .map(|c| json!({"name": c.name, "priority": c.priority}))
        .collect();
    let cfg = srv.settings.config();
    let saved = cfg.columns_for(&q.resource).map(|(k, _)| k.clone());
    cfg.apply_columns(&q.resource, &mut table);
    let cols: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    let mut out = table_json(&table);
    out["all_columns"] = json!(all);
    out["columns_key"] = json!(saved.clone().unwrap_or_else(|| q.resource.plural.clone()));
    out["columns_saved"] = json!(saved.is_some());
    // Namespaces of a set that could not be listed (forbidden...), as `ns: error`.
    out["failed"] = json!(failed);
    (out, cols)
}

async fn object(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let c = srv.current().await;
    let res = t.resource(&c.resources)?;
    let name = t.name()?;
    let ns = ns_param(&t.ns).filter(|_| res.namespaced);
    let ns = ns.as_deref();
    let cmds = explain::Cmds { context: &c.kube.context };
    let title = format!("{} {}{name}", res.kind, ns.map(|n| format!("{n}/")).unwrap_or_default());
    let (body, items) = match t.view.as_deref().unwrap_or("yaml") {
        "yaml" => (json!(c.kube.get_yaml(&res, ns, name).await?), explain::yaml(&cmds, &res, ns, name)),
        "describe" => (json!(c.kube.describe(&res, ns, name).await?), explain::describe(&cmds, &res, ns, name)),
        // Reading decoded values works in read-only mode, as in the terminal UI.
        "decoded" if res.kind == "Secret" && res.group.is_empty() => {
            let ns = ns.ok_or_else(|| bad("missing namespace"))?;
            (json!(c.kube.decoded_secret(ns, name).await?), decoded_explain(&cmds, &res, ns, name))
        }
        // A ConfigMap's or Secret's data as keys and text values, for the Data
        // tab (read-only mode reads it too, as Decoded did).
        "data" if act::data_kind(&res) => {
            let ns = ns.ok_or_else(|| bad("missing namespace"))?;
            let d = data::load(&c.kube, res.kind == "Secret", ns, name).await?;
            if !t.quiet.unwrap_or(false) {
                note_read(&c.kube.context, &title, &data_explain(&cmds, &res, ns, name));
            }
            return Ok(Json(json!({
                "secret": d.secret,
                "resource_version": d.resource_version,
                "immutable": d.immutable,
                "text": d.text,
                "binary": d.binary,
            })));
        }
        // The page reads fields (a pod's containers) from this; it is not shown as a view.
        "json" => return Ok(Json(c.kube.get_json(&res, ns, name).await?)),
        other => return Err(bad(format!("unknown view {other:?}"))),
    };
    if !t.quiet.unwrap_or(false) {
        note_read(&c.kube.context, &title, &items);
    }
    Ok(Json(json!({ "text": body })))
}

async fn events_list(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let c = srv.current().await;
    let q = t.event_query();
    let table = events::list(&c.kube, &q).await?;
    if !t.quiet.unwrap_or(false) {
        let items = explain::events(&explain::Cmds { context: &c.kube.context }, &q);
        note_read(&c.kube.context, "events", &items);
    }
    Ok(Json(table_json(&table)))
}

/// Stops the log task when the page closes the stream.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Log lines as server-sent events: `lines` carries a JSON array of lines (each
/// starting with its timestamp), `failed` an error, `end` the end of the stream.
async fn logs(
    State(srv): S,
    Query(t): Query<Target>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let (kube, spec) = {
        let c = srv.current().await;
        (c.kube.clone(), t.log_spec(&c.resources)?)
    };
    let items = explain::logs(&explain::Cmds { context: &kube.context }, &spec);
    note_read(&kube.context, &spec.title(), &items);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let mut stop = srv.shutdown.subscribe();
    let task = tokio::spawn(async move {
        let send = |lines: Vec<String>| {
            let ev = Event::default().event("lines").data(serde_json::to_string(&lines).unwrap_or_default());
            tx.send(ev).is_ok()
        };
        let end = tokio::select! {
            r = kube.stream_logs(&spec, send) => match r {
                Ok(()) => Event::default().event("end").data(""),
                Err(e) => Event::default().event("failed").data(format!("{e:#}")),
            },
            _ = stop.changed() => Event::default().event("failed").data("the web UI stopped"),
        };
        let _ = tx.send(end);
    });
    let guard = AbortOnDrop(task.abort_handle());
    let stream = futures::stream::unfold((rx, guard), |(mut rx, guard)| async move {
        rx.recv().await.map(|ev| (Ok(ev), (rx, guard)))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// How long a doctor or cost report is reused when a view opens again, as
/// the terminal UI refreshes its overview; the refresh button scans anew.
const SCAN_REUSE: std::time::Duration = std::time::Duration::from_secs(60);

/// Reports by context and namespace (`None` = all), with when they were made.
#[derive(Default)]
struct Scans {
    doctor: HashMap<(String, Option<String>), (std::time::Instant, doctor::Report)>,
    cost: HashMap<(String, Option<String>), (std::time::Instant, cost::CostReport)>,
}

/// A kept report for `key`, if recent.
fn kept<T: Clone>(
    map: &HashMap<(String, Option<String>), (std::time::Instant, T)>,
    key: &(String, Option<String>),
) -> Option<T> {
    map.get(key).filter(|(at, _)| at.elapsed() < SCAN_REUSE).map(|(_, r)| r.clone())
}

/// Keep a report: only a complete one (a report with skipped kinds comes
/// from a failed list, and is tried again next time), only for the context
/// still in use (a switch during the scan would mix clusters), dropping old ones.
fn keep<T>(
    srv: &Srv,
    map: impl FnOnce(&mut Scans) -> &mut HashMap<(String, Option<String>), (std::time::Instant, T)>,
    key: (String, Option<String>),
    complete: bool,
    report: T,
) {
    let current = srv.conn.try_read().map(|c| c.kube.context == key.0).unwrap_or(false);
    if !complete || !current {
        return;
    }
    let mut scans = srv.scans.lock().unwrap();
    let map = map(&mut scans);
    map.retain(|_, (at, _)| at.elapsed() < SCAN_REUSE);
    map.insert(key, (std::time::Instant::now(), report));
}

/// A doctor report for `ns`: the kept one if recent and not `fresh`. True
/// when it scanned the cluster (for the history).
async fn doctor_scan(srv: &Srv, kube: &Kube, ns: Option<&str>, fresh: bool) -> (doctor::Report, bool) {
    let key = (kube.context.clone(), ns.map(str::to_string));
    if !fresh && let Some(r) = kept(&srv.scans.lock().unwrap().doctor, &key) {
        return (r, false);
    }
    let r = doctor::run(kube, ns).await;
    keep(srv, |s| &mut s.doctor, key, r.skipped.is_empty(), r.clone());
    (r, true)
}

/// A cost report for `ns`, with usage averaged over the metrics the server
/// keeps: the kept one if recent and not `fresh`. True when it scanned.
async fn cost_scan(srv: &Srv, kube: &Kube, ns: Option<&str>, fresh: bool) -> (cost::CostReport, bool) {
    let key = (kube.context.clone(), ns.map(str::to_string));
    if !fresh && let Some(r) = kept(&srv.scans.lock().unwrap().cost, &key) {
        return (r, false);
    }
    let r = cost::run(kube, ns, srv.prices.clone(), srv.live.averages(&kube.context, ns)).await;
    // Without usage (metrics-server failed this once) it is not kept either.
    keep(srv, |s| &mut s.cost, key, r.skipped.is_empty() && r.has_usage, r.clone());
    (r, true)
}

async fn doctor_report(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let kube = srv.current().await.kube;
    let ns = ns_param(&t.ns);
    let (mut report, scanned) = doctor_scan(&srv, &kube, ns.as_deref(), t.fresh.unwrap_or(false)).await;
    let weight = t.weight.as_deref().and_then(Weighting::parse).unwrap_or(srv.weight);
    report.weigh(weight);
    // The history records reads that reached the cluster, not a kept report.
    if scanned {
        let items = explain::scans(&explain::Cmds { context: &kube.context }, ns.as_deref(), "Doctor");
        note_read(&kube.context, "doctor", &items);
    }
    let table = table_json(&report.to_table());
    Ok(Json(json!({ "report": report, "table": table })))
}

async fn cost_report(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let kube = srv.current().await.kube;
    let ns = ns_param(&t.ns);
    let (report, scanned) = cost_scan(&srv, &kube, ns.as_deref(), t.fresh.unwrap_or(false)).await;
    if scanned {
        let items = explain::scans(&explain::Cmds { context: &kube.context }, ns.as_deref(), "Cost");
        note_read(&kube.context, "cost", &items);
    }
    let table = table_json(&report.to_table(t.by_namespace.unwrap_or(false)));
    let money = |v: f64| report.prices.fmt(v);
    let summary = json!({
        "nodes": report.cluster.nodes,
        "capacity": money(report.cluster.capacity_monthly),
        "requested": money(report.cluster.requested_monthly),
        "used": report.cluster.used_monthly.map(money),
        "total": money(report.total.monthly),
        "basis": report.usage_basis,
    });
    Ok(Json(json!({ "summary": summary, "table": table, "skipped": report.skipped })))
}

/// Deprecated APIs: what the target version removes that is still used.
async fn deprecations_report(
    State(srv): S,
    Query(t): Query<Target>,
    Query(raw): Query<HashMap<String, String>>,
) -> ApiResult {
    let kube = srv.current().await.kube;
    let ns = ns_param(&t.ns);
    let target = raw.get("target").map(|v| v.trim()).filter(|v| !v.is_empty());
    let cmds = explain::Cmds { context: &kube.context };
    note_read(&kube.context, "deprecations", &crate::deprecations::explain(&cmds, ns.as_deref()));
    let r = crate::deprecations::run(&kube, target, ns.as_deref()).await?;
    let table = table_json(&r.to_table());
    Ok(Json(json!({ "title": r.title(), "summary": r.summary(), "report": r, "table": table })))
}

/// The window asked for (`window=1d`), else the default.
fn rightsize_window(raw: &HashMap<String, String>) -> Result<jiff::SignedDuration, ApiError> {
    match raw.get("window").map(|v| v.trim()).filter(|v| !v.is_empty()) {
        Some(w) => crate::rightsize::parse_window(w).map_err(|e| bad(format!("window: {e}"))),
        None => Ok(crate::rightsize::DEFAULT_WINDOW),
    }
}

/// Right-size: requests suggested from measured usage. Without Prometheus,
/// metrics-server is sampled every 15 s while the page keeps asking.
async fn rightsize_report(
    State(srv): S,
    Query(t): Query<Target>,
    Query(raw): Query<HashMap<String, String>>,
) -> ApiResult {
    let kube = srv.current().await.kube;
    let ns = ns_param(&t.ns);
    let window = rightsize_window(&raw)?;
    let r =
        crate::rightsize::run(&kube, ns.as_deref(), window, &srv.rightsize.of(&kube, ns.as_deref()), &srv.prices).await;
    let cmds = explain::Cmds { context: &kube.context };
    note_read(
        &kube.context,
        "rightsize",
        &crate::rightsize::explain(&cmds, metrics::api_path(&kube), ns.as_deref(), window, Some(&r.basis), None),
    );
    let table = table_json(&r.to_table());
    Ok(Json(json!({ "title": r.title(), "summary": r.summary(), "report": r, "table": table })))
}

async fn history_list(Query(t): Query<Target>) -> Json<Value> {
    let kind = t.kind.as_deref().and_then(history::Kind::parse);
    Json(json!({ "table": table_json(&history::table(kind)), "file": history::file() }))
}

/// ctrl-k on the page: the API request and kubectl command behind a view.
async fn explain_view(
    State(srv): S,
    Query(t): Query<Target>,
    Query(hq): Query<helm::HelmQuery>,
    Query(raw): Query<HashMap<String, String>>,
) -> ApiResult {
    let c = srv.current().await;
    let cmds = explain::Cmds { context: &c.kube.context };
    let ns = ns_param(&t.ns);
    let what = raw.get("what").map(String::as_str).unwrap_or("list");
    let (title, items) = match what {
        "list" => {
            let q = t.list_query(&c.resources)?;
            let mut items = explain::list(&cmds, &q, &[]);
            // The page watches the lists it can (`/api/list/watch`).
            if raw.get("live").is_some_and(|l| l == "1") {
                items.extend(explain::watch(&cmds, &q));
            }
            if let Some(name) = t.name.as_deref().filter(|n| !n.is_empty()) {
                items.push(explain::note(""));
                items.extend(explain::object(&cmds, &q.resource, ns.as_deref(), name));
            }
            (q.resource.plural.clone(), items)
        }
        "yaml" | "describe" => {
            let res = t.resource(&c.resources)?;
            let name = t.name()?;
            let ns = ns.as_deref().filter(|_| res.namespaced);
            let items = if what == "yaml" {
                explain::yaml(&cmds, &res, ns, name)
            } else {
                explain::describe(&cmds, &res, ns, name)
            };
            (format!("{} {name}", res.kind), items)
        }
        "logs" => {
            let spec = t.log_spec(&c.resources)?;
            let mut items = explain::logs(&cmds, &spec);
            let jq = raw.get("jq").map(|j| j.trim()).filter(|j| !j.is_empty());
            items.extend(explain::log_json(jq, raw.get("pretty").is_some_and(|p| p == "true")));
            (spec.title(), items)
        }
        "events" => ("events".into(), explain::events(&cmds, &t.event_query())),
        "diff" => {
            let req = revisions::DiffQuery::from_raw(&raw).request()?;
            (format!("diff {}/{}", req.kind.short(), req.name), crate::revdiff::explain(&cmds, &req))
        }
        "why" => {
            let (kind, ns, name) = why::WhyQuery::from_raw(&raw).target()?;
            (format!("why {}/{name}", kind.kubectl()), crate::why::explain(&cmds, kind, &ns, &name))
        }
        "drain" => {
            let node = t.name.clone().filter(|n| !n.is_empty()).ok_or_else(|| bad("missing name"))?;
            (format!("drain {node}"), crate::drain::explain(&cmds, &node))
        }
        "netpol" => {
            let (ns, pod) = netpol::netpol_target(&raw)?;
            let title = pod.as_deref().map(|p| format!("netpol pod/{p}")).unwrap_or_else(|| format!("netpol {ns}"));
            (title, crate::netpol::explain(&cmds, &ns, pod.as_deref()))
        }
        "reach" => {
            let (from, to, port) = netpol::reach_target(&raw)?;
            let title = format!("reach {}/{} → {}/{} {port}", from.0, from.1, to.0, to.1);
            (title, crate::netpol::explain_reach(&cmds, (&from.0, &from.1), (&to.0, &to.1)))
        }
        "doctor" => ("doctor".into(), explain::scans(&cmds, ns.as_deref(), "Doctor")),
        "timeline" => ("timeline".into(), crate::timeline::explain(&cmds, &timeline::query(&raw)?)),
        "gitops" => ("gitops".into(), crate::gitops::explain_list(&cmds, ns.as_deref())),
        "deprecations" => ("deprecated APIs".into(), crate::deprecations::explain(&cmds, ns.as_deref())),
        "rightsize" => {
            let window = rightsize_window(&raw)?;
            let basis = (raw.get("source").map(String::as_str) == Some("metrics-server"))
                .then(|| crate::rightsize::Basis::metrics_server(Default::default(), 0, String::new(), None));
            (
                "right-size".into(),
                crate::rightsize::explain(
                    &cmds,
                    metrics::api_path(&c.kube),
                    ns.as_deref(),
                    window,
                    basis.as_ref(),
                    None,
                ),
            )
        }
        "overview" => ("overview".into(), explain::scans(&cmds, ns.as_deref(), "Overview")),
        "pulses" => ("pulses".into(), explain::scans(&cmds, ns.as_deref(), "Pulses")),
        "xray" => ("xray".into(), explain::xray(&cmds, ns.as_deref())),
        "forwards" => {
            let mut items = vec![explain::note(
                "podlight listens on 127.0.0.1 and opens a port-forward stream to the pod for each connection, as kubectl does:",
            )];
            items.extend(srv.forwards.kubectl(&cmds));
            ("port-forwards".into(), items)
        }
        "term" => {
            let q = term::TermQuery {
                mode: raw.get("mode").cloned().unwrap_or_else(|| "shell".into()),
                ns: ns.clone().unwrap_or_default(),
                pod: t.name.clone().unwrap_or_default(),
                container: t.container.clone(),
                image: raw.get("image").cloned(),
            };
            let target = q.container.clone().filter(|c| !c.is_empty());
            let note = match q.mode.as_str() {
                "debug" => {
                    "An ephemeral container is added to the pod, then attached to, over the API's attach WebSocket:"
                }
                "attach" => "The page attaches to the container's main process over the API's attach WebSocket:",
                _ => "The page runs a shell over the API's exec WebSocket:",
            };
            (format!("terminal {}", q.pod), vec![explain::note(note), q.kubectl(&cmds, target.as_deref())])
        }
        "decoded" => {
            let res = t.resource(&c.resources)?;
            let name = t.name()?;
            (format!("Secret {name} (decoded)"), decoded_explain(&cmds, &res, ns.as_deref().unwrap_or_default(), name))
        }
        "data" => {
            let res = t.resource(&c.resources)?;
            let name = t.name()?;
            (format!("data of {} {name}", res.kind), data_explain(&cmds, &res, ns.as_deref().unwrap_or_default(), name))
        }
        "action" => {
            let res = t.resource(&c.resources)?;
            let ns = ns.as_deref().filter(|_| res.namespaced);
            act::explain(&cmds, raw.get("verb").map(String::as_str).unwrap_or_default(), &res, ns, t.name()?)
        }
        "edit" => {
            let res = t.resource(&c.resources)?;
            let ns = ns.as_deref().filter(|_| res.namespaced);
            let name = t.name()?;
            (format!("edit {} {name}", res.kind), act::kubectl(&cmds, "apply", &res, ns, name))
        }
        "files" => (
            format!("files of {}", t.name.clone().unwrap_or_default()),
            files::explain(
                &cmds,
                ns.as_deref().unwrap_or_default(),
                t.name.as_deref().unwrap_or_default(),
                t.container.clone().filter(|c| !c.is_empty()),
                raw.get("path").map(String::as_str).filter(|p| !p.is_empty()).unwrap_or("/PATH"),
            ),
        ),
        "metrics" => {
            let kind = raw.get("kind").map(String::as_str).unwrap_or("cluster");
            let key = match (kind, ns.clone(), t.name.clone().filter(|n| !n.is_empty())) {
                ("pod", Some(ns), Some(n)) => metrics::MetricKey::Pod(ns, n),
                ("node", _, Some(n)) => metrics::MetricKey::Node(n),
                _ => metrics::MetricKey::Cluster,
            };
            ("metrics".into(), live::explain_metrics(&cmds, metrics::api_path(&c.kube), &key))
        }
        "prom" => {
            let res = t.resource(&c.resources)?;
            let name = t.name()?;
            (
                format!("Prometheus history of {} {name}", res.kind),
                live::explain_prom(&res.kind, ns.as_deref().unwrap_or_default(), name),
            )
        }
        "rbac" => {
            let rq: access::RbacQuery =
                serde_json::from_value(json!(raw)).map_err(|e| bad(format!("bad RBAC query: {e}")))?;
            access::explain(&cmds, &rq)?
        }
        "vulns" => {
            let res = t.resource(&c.resources)?;
            let name = t.name()?;
            let obj = c.kube.get_json(&res, ns.as_deref().filter(|_| res.namespaced), name).await?;
            (
                format!("vulnerabilities of {} {name}", res.kind),
                scan::explain(&crate::containers::images(&obj, &res.kind)),
            )
        }
        "config" => (
            "config file".into(),
            vec![
                explain::note("The page reads the same config file as the terminal UI:"),
                explain::Item::Cmd(format!(
                    "${{EDITOR:-vi}} {}",
                    srv.settings.path().map(|p| explain::q(&p.display().to_string())).unwrap_or_default()
                )),
                explain::note(
                    "The theme picker (and theme NAME in Find a resource) writes only the file's theme: line, also in read-only mode: no cluster changes. The terminal UI's :theme saves the same line.",
                ),
                explain::note(
                    "The MCP server card writes only the file's mcp: section; running MCP servers read it again within 2 seconds. Every tool:",
                ),
                explain::Item::Cmd("podlight mcp --list".into()),
            ],
        ),
        "local" => (
            "local manifests".into(),
            local::explain(
                &cmds,
                raw.get("verb").map(String::as_str).unwrap_or("apply"),
                raw.get("path").map(String::as_str),
            ),
        ),
        "helm" => helm::explain(&cmds, raw.get("view").map(String::as_str).unwrap_or("list"), &hq)?,
        "relations" => {
            let res = t.resource(&c.resources)?;
            let name = t.name()?;
            let (used_by, xray) = relate::kinds(&res.kind);
            let ns = ns.as_deref().filter(|_| res.namespaced);
            (format!("relations of {} {name}", res.kind), explain::relations(&cmds, &res, ns, name, used_by, xray))
        }
        "cost" => ("cost".into(), explain::scans(&cmds, ns.as_deref(), "Cost")),
        "contexts" => {
            ("contexts".into(), explain::contexts(raw.get("name").map(String::as_str).filter(|n| !n.is_empty())))
        }
        "history" => (
            "history".into(),
            vec![explain::note(format!(
                "History is podlight's own log: in memory, and in {} (one JSON object per line).",
                history::file()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "no file (PODLIGHT_HISTORY=off)".into())
            ))],
        ),
        other => return Err(bad(format!("nothing to explain for {other:?}"))),
    };
    Ok(Json(json!({ "title": title, "items": items_json(&items) })))
}

/// Overview: health, cluster usage, nodes, cost and the problems, in one call.
async fn overview(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let kube = srv.current().await.kube;
    let ns = ns_param(&t.ns);
    let fresh = t.fresh.unwrap_or(false);
    let ((mut report, doctor_scanned), (cost, cost_scanned), snap) = tokio::join!(
        doctor_scan(&srv, &kube, ns.as_deref(), fresh),
        cost_scan(&srv, &kube, ns.as_deref(), fresh),
        metrics::fetch(&kube, &PodScope::None),
    );
    report.weigh(t.weight.as_deref().and_then(Weighting::parse).unwrap_or(srv.weight));
    // The history records reads that reached the cluster, not a kept report.
    if (doctor_scanned || cost_scanned) && !t.quiet.unwrap_or(false) {
        let items = explain::scans(&explain::Cmds { context: &kube.context }, ns.as_deref(), "Overview");
        note_read(&kube.context, "overview", &items);
    }
    let count = |s: doctor::Severity| report.count(s);
    let kind = |k: &str| report.kinds.iter().find(|x| x.kind == k);
    let mut weakest: Vec<_> = report.kinds.iter().filter(|k| k.objects > 0 && k.score < 100.0).collect();
    weakest.sort_by(|a, b| a.score.total_cmp(&b.score));
    let usage = |used: f64, total: f64, fmt: fn(f64) -> String| json!({ "used": fmt(used), "total": fmt(total), "pct": metrics::pct(used, total) });
    let (nodes, cluster) = match &snap {
        Ok(snap) => {
            let mut names: Vec<&String> = snap.node_alloc.keys().collect();
            names.sort();
            let nodes: Vec<Value> = names
                .into_iter()
                .map(|n| {
                    let alloc = snap.node_alloc[n];
                    let used = snap.nodes.get(n).copied().unwrap_or_default();
                    json!({
                        "name": n,
                        "cpu": usage(used.cpu, alloc.cpu, metrics::fmt_cpu),
                        "mem": usage(used.mem, alloc.mem, metrics::fmt_mem),
                    })
                })
                .collect();
            let (u, a) = (snap.cluster_usage(), snap.cluster_alloc());
            (
                nodes,
                json!({ "cpu": usage(u.cpu, a.cpu, metrics::fmt_cpu), "mem": usage(u.mem, a.mem, metrics::fmt_mem) }),
            )
        }
        Err(e) => (Vec::new(), json!({ "error": format!("metrics-server: {e:#}") })),
    };
    let mut problems = report.clone();
    problems.findings.retain(|f| f.severity >= doctor::Severity::Warn);
    let money = |v: f64| cost.prices.fmt(v);
    Ok(Json(json!({
        "health": {
            "grade": report.grade,
            "score": report.score,
            "weighting": report.weighting,
            "errors": count(doctor::Severity::Error),
            "warnings": count(doctor::Severity::Warn),
            "weakest": weakest.iter().take(4).map(|k| json!({"kind": k.kind, "score": k.score, "error": k.error, "warn": k.warn})).collect::<Vec<_>>(),
        },
        "cluster": {
            "nodes": kind("Node").map_or(0, |k| k.objects),
            "not_ready": report.findings.iter().filter(|f| f.kind == "Node" && f.check == "not-ready").count(),
            "pods": kind("Pod").map_or(0, |k| k.objects),
            "failing_pods": kind("Pod").map_or(0, |k| k.error),
            "usage": cluster,
        },
        "nodes": nodes,
        "cost": {
            "total": money(cost.total.monthly),
            "idle": cost.total.idle_monthly.map(money),
            "basis": cost.usage_basis,
        },
        "problems": table_json(&problems.to_table()),
    })))
}

/// One pulses sample: per kind, how many objects are healthy, and cluster usage.
async fn pulses_sample(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let kube = srv.current().await.kube;
    let ns = ns_param(&t.ns);
    let (sample, snap) = tokio::join!(pulses::sample(&kube, ns.as_deref()), metrics::fetch(&kube, &PodScope::None));
    if !t.quiet.unwrap_or(false) {
        let items = explain::scans(&explain::Cmds { context: &kube.context }, ns.as_deref(), "Pulses");
        note_read(&kube.context, "pulses", &items);
    }
    let kinds: Vec<Value> = pulses::KINDS
        .iter()
        .zip(sample.counts)
        .map(|((title, res, _), c)| {
            json!({ "title": title, "res": res, "ok": c.as_ref().map(|c| c.ok), "total": c.as_ref().map(|c| c.total) })
        })
        .collect();
    let usage = snap.ok().map(|s| {
        let (u, a) = (s.cluster_usage(), s.cluster_alloc());
        json!({ "cpu": metrics::pct(u.cpu, a.cpu), "mem": metrics::pct(u.mem, a.mem) })
    });
    Ok(Json(json!({ "kinds": kinds, "usage": usage, "at": jiff::Timestamp::now() })))
}

/// The xray tree of a namespace (all for none): every workload, or every
/// object of `kind` (Deployment, Service...), each node with its health.
async fn xray_tree(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let kube = srv.current().await.kube;
    let ns = ns_param(&t.ns);
    if ns.as_deref().is_some_and(|n| n.contains(',')) {
        return Err(bad("xray shows one namespace or all, not several"));
    }
    let kind = t.kind.clone().filter(|k| !k.is_empty());
    if !t.quiet.unwrap_or(false) {
        let items = explain::xray(&explain::Cmds { context: &kube.context }, ns.as_deref());
        note_read(&kube.context, "xray", &items);
    }
    let objects = crate::xray::fetch(&kube, ns.as_deref()).await?;
    let roots = crate::xray::build(&objects, kind.as_deref(), None, ns.is_none()).map_err(|e| bad(format!("{e:#}")))?;
    Ok(Json(json!({ "roots": roots, "no_access": objects.no_access })))
}

/// The most a page may send to `/api/jq`: its log lines, up to its cap.
const JQ_MAX_BYTES: usize = 64 << 20;

#[derive(Deserialize)]
struct JqBody {
    lines: Vec<String>,
    #[serde(default)]
    tagged: bool,
    #[serde(default)]
    pretty: bool,
    #[serde(default)]
    jq: String,
    #[serde(default)]
    filter: String,
}

/// The logs tab's JSON view: lines (as shown) through pretty JSON and a jq
/// filter, then the line filter, as the terminal UI shapes them.
async fn jq_lines(Json(b): Json<JqBody>) -> ApiResult {
    let expr = Some(b.jq.trim().to_string()).filter(|e| !e.is_empty());
    let s = crate::logjson::summarize(b.lines, b.tagged, b.pretty, expr, b.filter).await;
    // Busy is not the filter's fault: the page tries again.
    let busy = |e: &str| e == crate::logjson::BUSY;
    let s = s.map_err(|e| if busy(&e) { ApiError(StatusCode::TOO_MANY_REQUESTS, e) } else { bad(e) })?;
    Ok(Json(json!({ "text": s.text, "entries": s.entries, "not_json": s.not_json, "errors": s.errors })))
}

/// A terminal over a WebSocket: shell, attach or debug. Refused in read-only mode.
async fn terminal(State(srv): S, Query(q): Query<term::TermQuery>, ws: WebSocketUpgrade) -> Response {
    if srv.readonly {
        return ApiError(StatusCode::FORBIDDEN, "read-only mode: shells are disabled (--readonly)".into())
            .into_response();
    }
    if let Err(e) = q.check() {
        return bad(e.to_string()).into_response();
    }
    let kube = srv.current().await.kube;
    let stop = srv.shutdown.subscribe();
    ws.on_upgrade(move |socket| term::run(kube, q, socket, stop))
}

async fn forwards_list(State(srv): S) -> Json<Value> {
    Json(json!(srv.forwards.infos()))
}

#[derive(Deserialize)]
struct ForwardBody {
    res: String,
    ns: String,
    name: String,
    /// `LOCAL:REMOTE` pairs; empty = the annotation or the first port.
    #[serde(default)]
    ports: String,
}

/// Port-forwarding works in read-only mode, as in the terminal UI: it reads.
async fn forward_start(State(srv): S, Json(b): Json<ForwardBody>) -> ApiResult {
    let c = srv.current().await;
    let res = find_resource(&c.resources, &b.res).ok_or_else(|| bad(format!("unknown resource {:?}", b.res)))?;
    let started = srv.forwards.start(&c.kube, &res.kind, &b.ns, &b.name, &b.ports).await?;
    let cmds = explain::Cmds { context: &c.kube.context };
    for f in &started {
        // The pod, even for a Service: `remote` is a pod port (see `Forward::kubectl`).
        let cmd = cmds.kubectl(&format!(
            "port-forward -n {} pod/{} {}:{}",
            explain::q(&b.ns),
            explain::q(&f.pod),
            f.local,
            f.remote
        ));
        if let Item::Cmd(cmd) = cmd {
            history::add(
                &c.kube.context,
                history::Kind::Command,
                "port-forward",
                &format!("web: {}", f.target),
                &cmd,
                "ok",
            );
        }
    }
    Ok(Json(json!(started)))
}

#[derive(Deserialize)]
struct IdBody {
    id: u64,
}

async fn forward_stop(State(srv): S, Json(b): Json<IdBody>) -> ApiResult {
    let what = srv.forwards.stop(b.id).ok_or_else(|| bad("no such port-forward"))?;
    Ok(Json(json!({ "message": format!("Stopped {what}") })))
}

#[derive(Deserialize)]
struct BenchBody {
    id: u64,
    #[serde(default)]
    requests: Option<usize>,
    #[serde(default)]
    concurrency: Option<usize>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

/// HTTP benchmark through a port-forward, as `b` in the terminal UI's `:pf`.
async fn bench_run(State(srv): S, Json(b): Json<BenchBody>) -> ApiResult {
    let port = srv.forwards.local_port(b.id).ok_or_else(|| bad("no such port-forward"))?;
    let mut words = Vec::new();
    if let Some(n) = b.requests {
        words.push(format!("requests={n}"));
    }
    if let Some(c) = b.concurrency {
        words.push(format!("concurrency={c}"));
    }
    if let Some(m) = b.method.filter(|m| !m.is_empty()) {
        words.push(format!("method={m}"));
    }
    if let Some(p) = b.path.filter(|p| !p.is_empty()) {
        if p.contains(char::is_whitespace) {
            return Err(bad("the path cannot contain spaces"));
        }
        words.push(format!("path={p}"));
    }
    let spec = crate::bench::Spec::parse(port, &words.join(" ")).map_err(|e| bad(e.to_string()))?;
    spec.check_readonly(srv.readonly).map_err(|e| bad(e.to_string()))?;
    let outcome = crate::bench::run(spec.clone()).await;
    Ok(Json(json!({ "report": crate::bench::report(&spec, &outcome) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(header::HeaderName::from_static(k), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn check(method: Method, path: &str, query: Option<&str>, pairs: &[(&'static str, &str)]) -> Access {
        access(&method, path, query, &headers(pairs), TOKEN, 7777)
    }

    #[test]
    fn tokens() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "abcd"));
        let t = new_token().unwrap();
        assert_eq!(t.len(), 32);
        assert_ne!(t, new_token().unwrap());
    }

    #[test]
    fn access_rules() {
        let host = ("host", "127.0.0.1:7777");
        let cookie = ("cookie", "other=1; podlight_7777=0123456789abcdef0123456789abcdef");
        let origin = ("origin", "http://127.0.0.1:7777");
        // DNS rebinding: any other host name, or another port, is refused.
        assert_eq!(check(Method::GET, "/api/info", None, &[("host", "evil.test:7777"), cookie]), Access::BadHost);
        assert_eq!(check(Method::GET, "/", None, &[("host", "127.0.0.1:7778")]), Access::BadHost);
        // Static files need no token; the page and the API do.
        assert_eq!(check(Method::GET, "/app.js", None, &[host]), Access::Allow);
        assert_eq!(check(Method::GET, "/", None, &[host]), Access::NoToken);
        assert_eq!(check(Method::GET, "/api/info", None, &[host]), Access::NoToken);
        // The token works on the page only, and is traded for the cookie.
        let q = Some("token=0123456789abcdef0123456789abcdef");
        assert_eq!(check(Method::GET, "/", q, &[host]), Access::SetCookie);
        assert_eq!(check(Method::GET, "/", Some("token=wrong"), &[host]), Access::NoToken);
        assert_eq!(check(Method::GET, "/api/info", q, &[host]), Access::NoToken);
        // A cookie for another port's server is not this one's.
        let other_port = ("cookie", "podlight_7778=0123456789abcdef0123456789abcdef");
        assert_eq!(check(Method::GET, "/api/info", None, &[host, other_port]), Access::NoToken);
        assert_eq!(check(Method::GET, "/api/info", None, &[("host", "localhost:7777"), cookie]), Access::Allow);
        // Writes must come from the page's own origin.
        assert_eq!(check(Method::POST, "/api/action", None, &[host, cookie]), Access::BadOrigin);
        let evil = ("origin", "http://evil.test");
        assert_eq!(check(Method::POST, "/api/action", None, &[host, cookie, evil]), Access::BadOrigin);
        assert_eq!(check(Method::POST, "/api/action", None, &[host, cookie, origin]), Access::Allow);
        // A terminal is a GET (a WebSocket), but needs the page's origin too.
        assert_eq!(check(Method::GET, "/api/term", None, &[host, cookie]), Access::BadOrigin);
        assert_eq!(check(Method::GET, "/api/term", None, &[host, cookie, origin]), Access::Allow);
        assert_eq!(check(Method::GET, "/vendor/xterm.js", None, &[host]), Access::Allow);
        // A page on another 127.0.0.1 port sends the cookie too, but its
        // requests are same-site, not same-origin.
        let from_other_port = ("sec-fetch-site", "same-site");
        assert_eq!(check(Method::GET, "/api/vulns", None, &[host, cookie, from_other_port]), Access::BadOrigin);
        assert_eq!(
            check(Method::GET, "/api/info", None, &[host, cookie, ("sec-fetch-site", "cross-site")]),
            Access::BadOrigin
        );
        assert_eq!(
            check(Method::GET, "/api/info", None, &[host, cookie, ("sec-fetch-site", "same-origin")]),
            Access::Allow
        );
    }

    #[test]
    fn requests_name_their_page_s_context() {
        let other = |m: Method, uri: &str| other_context(&m, &uri.parse().unwrap(), "dev/a b");
        assert!(!other(Method::POST, "/api/action?ctx=dev%2Fa%20b"));
        assert!(other(Method::POST, "/api/action?ctx=prod"), "another tab switched");
        assert!(other(Method::GET, "/api/list?res=pods&ctx=prod"));
        assert!(other(Method::POST, "/api/action"), "a change must name it");
        assert!(other(Method::GET, "/api/term?pod=web"), "and so must a shell");
        assert!(!other(Method::GET, "/api/list?res=pods"));
        for path in
            ["/api/action", "/api/helm/action", "/api/term", "/api/file/upload", "/api/local/run", "/api/plugin"]
        {
            assert!(about_cluster(path), "{path}");
        }
        for path in ["/", "/app.js", "/api/info", "/api/context", "/api/contexts/rename", "/api/config/theme"] {
            assert!(!about_cluster(path), "{path}");
        }
    }

    #[test]
    fn params() {
        assert_eq!(ns_param(&None), None);
        assert_eq!(ns_param(&Some("all".into())), None);
        assert_eq!(ns_param(&Some(String::new())), None);
        assert_eq!(ns_param(&Some("default".into())), Some("default".into()));
        let list = k8s::builtin_resources();
        assert_eq!(find_resource(&list, "pods").map(|r| r.kind), Some("Pod".into()));
        assert_eq!(find_resource(&list, "deployments.apps").map(|r| r.kind), Some("Deployment".into()));
        assert_eq!(find_resource(&list, "deploy").map(|r| r.kind), Some("Deployment".into()));
        assert!(find_resource(&list, "nope").is_none());
    }
}
