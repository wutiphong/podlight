//! The config file in the page: its aliases, hotkeys, skin colours and custom
//! columns apply to the page as they do to the terminal UI, its plugins run
//! from an object's panel, and the Config page shows and edits the file.
//!
//! The file is read again whenever the page asks for it, so edits made
//! elsewhere show up on reload. Saving and running a plugin marked
//! `dangerous` are refused in read-only mode: a saved plugin could change
//! the cluster.

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, S, act::writable, bad, find_resource};
use crate::{
    config::{self, Config},
    doctor, events,
    explain::q,
    history,
    k8s::{self, Kube, Resource},
    metrics, theme,
};

/// How long a plugin may run from the page.
const PLUGIN_TIMEOUT: Duration = Duration::from_secs(60);
/// How much of a plugin's output the page gets.
const MAX_OUTPUT: usize = 1 << 20;

/// The config as last read, and the error if it did not parse.
pub struct Settings {
    /// The file: `--config` or the default, as the terminal UI reads.
    path: Option<PathBuf>,
    state: std::sync::Mutex<(Arc<Config>, Option<String>)>,
    /// Plugin commands shown for a confirm, newest last.
    planned: std::sync::Mutex<Vec<Planned>>,
}

/// A plugin's command as a confirm showed it. The one confirmed is the one that
/// runs: its object may have changed since (a pod moved to another node).
#[derive(Clone)]
struct Planned {
    id: String,
    context: String,
    plugin: config::Plugin,
    cmd: Vec<String>,
}

/// How many confirms are remembered at once.
const MAX_PLANNED: usize = 32;

impl Settings {
    pub fn new(path: Option<PathBuf>) -> Self {
        let s = Settings { path, state: std::sync::Mutex::new((Arc::default(), None)), planned: Default::default() };
        s.reload();
        s
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.path.clone()
    }

    /// Remember a command that a confirm is about to show; its id runs it.
    fn plan(&self, context: &str, plugin: config::Plugin, cmd: Vec<String>) -> anyhow::Result<String> {
        let id = super::new_token()?;
        let mut planned = self.planned.lock().unwrap_or_else(|e| e.into_inner());
        if planned.len() >= MAX_PLANNED {
            planned.remove(0);
        }
        planned.push(Planned { id: id.clone(), context: context.into(), plugin, cmd });
        Ok(id)
    }

    /// The command shown under `id`, once, and only for the context it was for.
    fn take_planned(&self, id: &str, context: &str) -> Option<(config::Plugin, Vec<String>)> {
        let mut planned = self.planned.lock().unwrap_or_else(|e| e.into_inner());
        let at = planned.iter().position(|p| p.id == id && p.context == context)?;
        let p = planned.remove(at);
        Some((p.plugin, p.cmd))
    }

    /// Read the file again; a broken file keeps the empty config and reports why.
    pub fn reload(&self) -> (Arc<Config>, Option<String>) {
        let next = match Config::read(self.path.as_deref()) {
            Ok(c) => (Arc::new(c), None),
            Err(e) => (Arc::default(), Some(format!("{e:#}"))),
        };
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
        next
    }

    pub fn config(&self) -> Arc<Config> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0.clone()
    }
}

fn describe(path: Option<PathBuf>, cfg: &Config, error: Option<String>) -> Value {
    let text = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
    let plugins: Vec<Value> = cfg
        .plugins
        .iter()
        .map(|p| {
            json!({
                "name": p.name, "key": p.key, "scopes": p.scopes, "command": p.command, "args": p.args,
                "confirm": p.confirm, "background": p.background, "dangerous": p.dangerous,
            })
        })
        .collect();
    // The skin's own colors, for the card that lists them.
    let skin: serde_json::Map<String, Value> =
        [("accent", &cfg.skin.accent), ("key", &cfg.skin.key), ("label", &cfg.skin.label), ("mark", &cfg.skin.mark)]
            .into_iter()
            .filter_map(|(k, v)| {
                let c = <ratatui::style::Color as std::str::FromStr>::from_str(v.as_deref()?).ok()?;
                Some((k.to_string(), config::css_color(c).into()))
            })
            .collect();
    // Every theme as CSS variables with this config's skin over it, so the
    // page can preview one without asking again.
    let css = |t: &theme::Theme| -> Value {
        if t.kind == theme::Kind::Terminal {
            return Value::Object(skin.clone());
        }
        let p = cfg.palette_of(t).unwrap_or(t.palette);
        theme::css(t.kind, &p).into_iter().map(|(k, v)| (k.to_string(), Value::from(v))).collect()
    };
    let current = cfg.palette().map(|(t, _)| t.name).unwrap_or("terminal");
    let themes: Vec<Value> = theme::THEMES
        .iter()
        .map(|t| json!({ "name": t.name, "kind": t.kind.label(), "about": t.about, "css": css(t) }))
        .collect();
    json!({
        "path": path.map(|p| p.display().to_string()),
        "exists": text.is_some(),
        "text": text.unwrap_or_default(),
        "error": error,
        "aliases": cfg.aliases,
        "hotkeys": cfg.hotkeys,
        "plugins": plugins,
        "columns": cfg.columns,
        "skin": skin,
        "theme": current,
        "theme_problem": cfg.theme_problem(),
        "themes": themes,
        "mcp": {
            "readonly": cfg.mcp.readonly,
            "port": cfg.mcp.port,
            "tools": cfg.mcp.tools,
            "disable": cfg.mcp.disable,
            "enabled": crate::mcp::tools::enabled(&cfg.mcp.tools, &cfg.mcp.disable),
            "total": crate::mcp::tools::catalog().len(),
            "catalog": crate::mcp::tools::catalog().into_iter().map(|(name, write, description)| json!({
                "name": name,
                "write": write,
                "description": description.split(". ").next().unwrap_or_default().trim_end_matches('.'),
            })).collect::<Vec<_>>(),
        },
    })
}

/// GET /api/config: read the file again and describe it.
pub async fn get(State(srv): S) -> ApiResult {
    let (cfg, error) = srv.settings.reload();
    Ok(Json(describe(srv.settings.path(), &cfg, error)))
}

#[derive(Deserialize)]
pub struct SaveBody {
    text: String,
    /// The text the page loaded and edited (`""` for a file not there yet).
    base: String,
}

/// Whether the file still reads as the page loaded it. The terminal UI
/// (themes, columns, MCP tools) and editors write it too, and saving the
/// page's copy over their change would undo it.
fn unchanged(path: &std::path::Path, base: &str) -> Result<(), ApiError> {
    let now = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(bad(format!("{}: {e}", path.display()))),
    };
    // A textarea gives line breaks as \n only.
    if now.replace("\r\n", "\n") == base.replace("\r\n", "\n") {
        return Ok(());
    }
    let msg = "not saved: the file changed since this page loaded it. Copy your edit, reload Config and make it again";
    Err(ApiError(StatusCode::CONFLICT, msg.into()))
}

/// PUT /api/config: check the new text, then write it.
pub async fn save(State(srv): S, Json(b): Json<SaveBody>) -> ApiResult {
    writable(srv.readonly)?;
    Config::parse(&b.text).map_err(|e| bad(format!("not saved: {e:#}")))?;
    let path = srv.settings.path().ok_or_else(|| bad("no config path: set PODLIGHT_CONFIG or HOME"))?;
    unchanged(&path, &b.base)?;
    config::write_file(&path, &b.text).map_err(|e| bad(format!("{e:#}")))?;
    let (cfg, error) = srv.settings.reload();
    Ok(Json(describe(srv.settings.path(), &cfg, error)))
}

#[derive(Deserialize)]
pub struct ThemeBody {
    name: String,
}

/// PUT /api/config/theme: set the file's `theme:` line only. Allowed in
/// read-only mode: it changes colors, not the cluster, and nothing else in
/// the file.
pub async fn save_theme(State(srv): S, Json(b): Json<ThemeBody>) -> ApiResult {
    let t =
        theme::find(&b.name).ok_or_else(|| bad(format!("unknown theme {:?} (one of: {})", b.name, theme::names())))?;
    let path = srv.settings.path().ok_or_else(|| bad("no config path: set PODLIGHT_CONFIG or HOME"))?;
    config::save_theme(&path, t.name).map_err(|e| bad(format!("{e:#}")))?;
    let (cfg, error) = srv.settings.reload();
    Ok(Json(describe(srv.settings.path(), &cfg, error)))
}

#[derive(Deserialize)]
pub struct ColumnsBody {
    /// The list's resource, as the page names it.
    resource: String,
    /// The columns to show, in order; `null` removes the entry (kubectl's columns).
    columns: Option<Vec<String>>,
}

/// PUT /api/config/columns: set or remove one list's entry in the file's
/// `columns:` section only, as the terminal UI's `O` does. Allowed in
/// read-only mode: it changes how a list looks, not the cluster.
pub async fn save_columns(State(srv): S, Json(b): Json<ColumnsBody>) -> ApiResult {
    let res = {
        let c = srv.current().await;
        super::find_resource(&c.resources, &b.resource)
            .ok_or_else(|| bad(format!("unknown resource {:?}", b.resource)))?
    };
    let cols: Option<Vec<String>> = match b.columns {
        Some(list) => {
            let list: Vec<String> =
                list.into_iter().map(|c| c.trim().to_string()).filter(|c| !c.is_empty() && c != "NAMESPACE").collect();
            if list.is_empty() {
                return Err(bad("keep at least one column"));
            }
            Some(list)
        }
        None => None,
    };
    let path = srv.settings.path().ok_or_else(|| bad("no config path: set PODLIGHT_CONFIG or HOME"))?;
    let current = srv.settings.reload().0;
    let key = current.columns_for(&res).map(|(k, _)| k.clone()).unwrap_or_else(|| res.plural.clone());
    config::save_columns(&path, &key, cols.as_deref()).map_err(|e| bad(format!("{e:#}")))?;
    srv.settings.reload();
    let what = if cols.is_some() { "Columns" } else { "Default columns" };
    Ok(Json(json!({ "message": format!("{what} for {key}, saved to {}", path.display()), "key": key })))
}

#[derive(Deserialize)]
pub struct McpBody {
    readonly: bool,
    /// The tools to leave on, by name; the rest are turned off.
    on: Vec<String>,
}

/// PUT /api/config/mcp: turn MCP tools on or off, and MCP read-only, in the
/// file's `mcp:` section only (the rest of the file is kept as written).
/// Running MCP servers pick it up from the file.
pub async fn save_mcp(State(srv): S, Json(b): Json<McpBody>) -> ApiResult {
    writable(srv.readonly)?;
    let path = srv.settings.path().ok_or_else(|| bad("no config path: set PODLIGHT_CONFIG or HOME"))?;
    let catalog = crate::mcp::tools::catalog();
    let mut on = std::collections::BTreeSet::new();
    for name in &b.on {
        let (tool, _, _) =
            catalog.iter().find(|(n, _, _)| n == name).ok_or_else(|| bad(format!("no MCP tool {name:?}")))?;
        on.insert(*tool);
    }
    // Start from the file as it is now, so its port is kept.
    let current = Config::read(Some(&path)).map_err(|e| bad(format!("not saved: {e:#}")))?.mcp;
    let mcp = config::McpConfig { readonly: b.readonly, ..current }.with_enabled(&on);
    config::save_mcp(&path, &mcp).map_err(|e| bad(format!("{e:#}")))?;
    let (cfg, error) = srv.settings.reload();
    Ok(Json(describe(srv.settings.path(), &cfg, error)))
}

/// A plugin and the row to run it on. The caller (the page, an MCP client)
/// only says which object that is: the values of the plugin's variables are read
/// from the API server, as any text a caller gave could end up in a command.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct PluginBody {
    pub name: String,
    pub res: String,
    pub ns: String,
    pub object: String,
    /// The row is this container of the pod `object` (plugins of `containers`).
    pub container: String,
    /// The page's confirm: `plan` gives the command and an id instead of running
    /// it, and `planned` is that id, to run what was shown.
    pub plan: bool,
    pub planned: String,
}

pub async fn plugin_command(
    cfg: &Config,
    b: &PluginBody,
    kube: &Kube,
    resources: &[Resource],
) -> Result<(config::Plugin, Vec<String>), ApiError> {
    let p = cfg.plugins.iter().find(|p| p.name == b.name).ok_or_else(|| bad(format!("no plugin {:?}", b.name)))?;
    let vars = if b.object.is_empty() {
        if p.needs_row() {
            return Err(bad(format!("plugin {} runs on an object: say which resource, namespace and object", p.name)));
        }
        vec![("CONTEXT".to_string(), kube.context.clone())]
    } else {
        object_vars(p, b, kube, resources).await?
    };
    let refs: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    Ok((p.clone(), p.command_line(&refs).map_err(bad)?))
}

/// The variables of the row that `b` names, as the terminal UI has them.
async fn object_vars(
    p: &config::Plugin,
    b: &PluginBody,
    kube: &Kube,
    resources: &[Resource],
) -> Result<Vec<(String, String)>, ApiError> {
    let res = find_resource(resources, &b.res).ok_or_else(|| {
        bad(format!(
            "unknown resource {:?} (a plugin for one of podlight's own views, such as helm, runs in the terminal UI only)",
            b.res
        ))
    })?;
    let in_container = !b.container.is_empty();
    let (scope, applies) = if in_container {
        ("containers", res.kind == "Pod" && p.applies(None, "containers"))
    } else {
        (res.plural.as_str(), p.applies(Some(&res), &res.plural))
    };
    if !applies {
        return Err(bad(format!("plugin {} is not for {scope} (its scopes: {})", p.name, p.scopes.join(", "))));
    }
    // Beside an object of no namespace it is the one the page shows.
    if b.ns.starts_with('-') || !b.ns.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return Err(bad(format!("{:?} is not a namespace", b.ns)));
    }
    let ns = res.namespaced.then_some(b.ns.as_str());
    if ns == Some("") {
        return Err(bad(format!("{} {} needs its namespace", res.kind, b.object)));
    }
    let table = if in_container {
        k8s::container_rows(&kube.get_json(&res, ns, &b.object).await?)
    } else {
        let mut table = kube.get_row(&res, ns, &b.object).await?;
        // podlight's own columns, when the plugin uses them.
        if matches!(res.kind.as_str(), "Pod" | "Node") && p.uses(&["CPU", "MEM"]) {
            let scope = ns.map_or(metrics::PodScope::None, |n| metrics::PodScope::Namespace(n.into()));
            // An error rather than a command with `$CPU` in it.
            let snap = metrics::fetch(kube, &scope).await.map_err(|e| bad(format!("plugin {}: {e}", p.name)))?;
            metrics::add_columns(&snap, &res.kind, &mut table);
        }
        if res.kind == "Pod" && p.uses(&["WARN"]) {
            events::add_warn_column(&mut table, &events::pod_warnings(kube, ns).await?);
        }
        if doctor::is_secrets(&res) && p.uses(&["EXPIRES"]) {
            let expiry = doctor::tls_expiry(kube, ns).await.map_err(bad)?;
            doctor::add_expires_column(&mut table, &expiry, jiff::Timestamp::now());
        }
        table
    };
    let name = if in_container { &b.container } else { &b.object };
    let row = table.rows.iter().find(|r| r.name == *name).ok_or_else(|| bad(format!("no {scope} {name:?}")))?;
    let own = vec![
        ("NAME".into(), name.clone()),
        ("NAMESPACE".into(), b.ns.clone()),
        ("CONTEXT".into(), kube.context.clone()),
        ("KIND".into(), if in_container { String::new() } else { res.kind.clone() }),
        ("RESOURCE".into(), if in_container { String::new() } else { res.plural.clone() }),
        ("POD".into(), b.object.clone()),
        ("CONTAINER".into(), b.container.clone()),
    ];
    Ok(config::row_vars(&table, row, own))
}

fn command_text(cmd: &[String]) -> String {
    cmd.iter().map(|w| q(w)).collect::<Vec<_>>().join(" ")
}

/// POST /api/plugin: run a config plugin without a terminal and return its
/// output, or only say what would run (`plan`).
pub async fn run(State(srv): S, Json(b): Json<PluginBody>) -> ApiResult {
    let c = srv.current().await;
    let context = &c.kube.context;
    let (p, cmd) = if b.planned.is_empty() {
        plugin_command(&srv.settings.config(), &b, &c.kube, &c.resources).await?
    } else {
        srv.settings
            .take_planned(&b.planned, context)
            .ok_or_else(|| bad("this confirm is no longer known: run the plugin again"))?
    };
    if p.dangerous {
        writable(srv.readonly)?;
    }
    if b.plan {
        let command = command_text(&cmd);
        return Ok(Json(json!({ "command": command, "id": srv.settings.plan(context, p, cmd)? })));
    }
    Ok(Json(run_plugin(&p, &cmd, context).await?))
}

/// Run a plugin's command line without a terminal (stdin closed, a minute at
/// most), record it in history, and return its output. The caller checks read-only mode.
pub async fn run_plugin(p: &config::Plugin, cmd: &[String], context: &str) -> Result<Value, ApiError> {
    let context = context.to_string();
    let child = crate::k8s::output_capped(cmd);
    let line = command_text(cmd);
    let out = match tokio::time::timeout(PLUGIN_TIMEOUT, child).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(ApiError(StatusCode::BAD_GATEWAY, format!("{}: {e}", cmd[0]))),
        Err(_) => {
            history::add(&context, history::Kind::Command, "plugin", &p.name, &line, "timed out");
            return Err(ApiError(
                StatusCode::GATEWAY_TIMEOUT,
                format!(
                    "{} ran longer than {}s; plugins that need a terminal run in the terminal UI",
                    p.name,
                    PLUGIN_TIMEOUT.as_secs()
                ),
            ));
        }
    };
    let result = if out.status.success() { "ok".to_string() } else { out.status.to_string() };
    history::add(&context, history::Kind::Command, "plugin", &p.name, &line, &result);
    let text = |b: &[u8]| String::from_utf8_lossy(&b[..b.len().min(MAX_OUTPUT)]).to_string();
    Ok(json!({
        "ok": out.status.success(),
        "status": out.status.code(),
        "stdout": text(&out.stdout),
        "stderr": text(&out.stderr),
        "command": line,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_does_not_undo_another_change() {
        let path = std::env::temp_dir().join(format!("podlight-config-base-{}.yaml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(unchanged(&path, "").is_ok(), "not created yet");
        std::fs::write(&path, "theme: terminal\r\n").unwrap();
        assert!(unchanged(&path, "theme: terminal\n").is_ok(), "a textarea drops \\r");
        std::fs::write(&path, "theme: terminal\nmcp:\n  disable: [exec]\n").unwrap();
        let err = unchanged(&path, "theme: terminal\n").err().unwrap();
        assert!(err.0 == StatusCode::CONFLICT && err.1.contains("changed since"), "{}", err.1);
        assert!(unchanged(&path, "").is_err(), "created meanwhile");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_confirmed_command_runs_once_as_shown() {
        let s = Settings::new(None);
        let p: config::Plugin = serde_yaml::from_str("{name: drain, key: x, command: echo}").unwrap();
        let cmd = |n: usize| vec!["echo".to_string(), n.to_string()];
        let id = s.plan("one", p.clone(), cmd(0)).unwrap();
        assert!(s.take_planned(&id, "two").is_none(), "another context");
        assert_eq!(s.take_planned(&id, "one").unwrap().1, cmd(0));
        assert!(s.take_planned(&id, "one").is_none() && s.take_planned("", "one").is_none());
        // Old confirms make room for new ones.
        let ids: Vec<String> = (0..=MAX_PLANNED).map(|n| s.plan("one", p.clone(), cmd(n)).unwrap()).collect();
        assert!(s.take_planned(&ids[0], "one").is_none() && s.take_planned(&ids[1], "one").is_some());
    }

    #[tokio::test]
    async fn a_plugin_runs_only_on_an_object_it_is_for() {
        let cfg = Config::parse(
            "plugins:\n  - {name: echo, key: f5, scopes: [pods], command: echo, args: [$NAMESPACE/$NAME]}\n  - {name: ctx, key: f6, command: echo, args: [$CONTEXT, $1]}\n",
        )
        .unwrap();
        let mut kube = Kube::offline().unwrap();
        kube.context = "kind-test".into();
        let body = |name: &str, res: &str, ns: &str, object: &str| PluginBody {
            name: name.into(),
            res: res.into(),
            ns: ns.into(),
            object: object.into(),
            ..Default::default()
        };
        let run = async |b: PluginBody| plugin_command(&cfg, &b, &kube, &k8s::builtin_resources()).await;
        // One that uses no row needs no object; a name podlight does not know stays.
        assert_eq!(run(body("ctx", "", "", "")).await.ok().unwrap().1, ["echo", "kind-test", "$1"]);
        for (b, why) in [
            (body("nope", "", "", ""), "no plugin"),
            (body("echo", "", "", ""), "say which"),
            (body("echo", "nodes", "", "n1"), "is not for nodes"),
            (body("echo", "what", "a", "b"), "unknown resource"),
            (body("echo", "pods", "", "web"), "needs its namespace"),
            (body("echo", "pods", "a/b", "web"), "is not a namespace"),
            (body("echo", "pods", "-A", "web"), "is not a namespace"),
        ] {
            let e = run(b).await.err().unwrap().1;
            assert!(e.contains(why), "{e}");
        }
        // The row is read from the API server, never taken from the caller.
        assert!(run(body("echo", "pods", "shop", "web")).await.is_err());
    }
}
