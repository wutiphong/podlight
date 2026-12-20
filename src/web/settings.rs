//! The config file in the page: its aliases, hotkeys, skin colours and custom
//! columns apply to the page as they do to the terminal UI, its plugins run
//! from an object's panel, and the Config page shows and edits the file.
//!
//! The file is read again whenever the page asks for it, so edits made
//! elsewhere show up on reload. Saving and running a plugin marked
//! `dangerous` are refused in read-only mode: a saved plugin could change
//! the cluster.

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use axum::{Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, S, act::writable, bad};
use crate::{
    config::{self, Config},
    explain::{Item, note, q},
    history, theme,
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
}

impl Settings {
    pub fn new(path: Option<PathBuf>) -> Self {
        let s = Settings { path, state: std::sync::Mutex::new((Arc::default(), None)) };
        s.reload();
        s
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.path.clone()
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
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| bad(format!("{}: {e}", dir.display())))?;
    }
    std::fs::write(&path, &b.text).map_err(|e| bad(format!("{}: {e}", path.display())))?;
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

#[derive(Deserialize)]
pub struct PluginBody {
    pub name: String,
    /// `$NAME`, `$NAMESPACE`, the row's columns...; `CONTEXT` is always the server's.
    #[serde(default)]
    pub vars: HashMap<String, String>,
}

pub fn plugin_command(cfg: &Config, b: &PluginBody, context: &str) -> Result<(config::Plugin, Vec<String>), ApiError> {
    let p = cfg.plugins.iter().find(|p| p.name == b.name).ok_or_else(|| bad(format!("no plugin {:?}", b.name)))?;
    let mut vars: Vec<(&str, &str)> =
        b.vars.iter().filter(|(k, _)| k.as_str() != "CONTEXT").map(|(k, v)| (k.as_str(), v.as_str())).collect();
    vars.push(("CONTEXT", context));
    // Every documented variable is filled, if only with "", so `$NAMESPACE` is never read as `$NAME`.
    for k in ["NAME", "NAMESPACE", "KIND", "RESOURCE", "POD", "CONTAINER"] {
        if !b.vars.contains_key(k) {
            vars.push((k, ""));
        }
    }
    let cmd = p.command_line(&vars).map_err(bad)?;
    Ok((p.clone(), cmd))
}

pub fn explain(cfg: &Config, name: &str, vars: HashMap<String, String>, context: &str) -> Vec<Item> {
    match plugin_command(cfg, &PluginBody { name: name.into(), vars }, context) {
        Ok((p, cmd)) => vec![
            note(format!("Plugin {:?} from the config file runs on this machine:", p.name)),
            Item::Cmd(cmd.iter().map(|w| q(w)).collect::<Vec<_>>().join(" ")),
        ],
        Err(e) => vec![note(e.1)],
    }
}

/// POST /api/plugin: run a config plugin without a terminal and return its output.
pub async fn run(State(srv): S, Json(b): Json<PluginBody>) -> ApiResult {
    let context = srv.current().await.kube.context;
    let (p, cmd) = plugin_command(&srv.settings.config(), &b, &context)?;
    if p.dangerous {
        writable(srv.readonly)?;
    }
    Ok(Json(run_plugin(&p, &cmd, &context).await?))
}

/// Run a plugin's command line without a terminal (stdin closed, a minute at
/// most), record it in history, and return its output. The caller checks read-only mode.
pub async fn run_plugin(p: &config::Plugin, cmd: &[String], context: &str) -> Result<Value, ApiError> {
    let context = context.to_string();
    let child = crate::k8s::output_capped(cmd);
    let line = cmd.iter().map(|w| q(w)).collect::<Vec<_>>().join(" ");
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
    fn fills_plugin_vars_but_not_context() {
        let cfg = Config::parse(
            "plugins:\n  - name: echo\n    key: ctrl-e\n    scopes: [pods]\n    command: echo\n    args: [$NAMESPACE/$NAME, $CONTEXT]\n",
        )
        .unwrap();
        let vars = HashMap::from([
            ("NAME".to_string(), "web-1".to_string()),
            ("NAMESPACE".to_string(), "default".to_string()),
            ("CONTEXT".to_string(), "evil".to_string()),
        ]);
        let (_, cmd) = plugin_command(&cfg, &PluginBody { name: "echo".into(), vars }, "kind-test").ok().unwrap();
        assert_eq!(cmd, ["echo", "default/web-1", "kind-test"]);
        let (_, cmd) =
            plugin_command(&cfg, &PluginBody { name: "echo".into(), vars: HashMap::new() }, "x").ok().unwrap();
        assert_eq!(cmd, ["echo", "/", "x"], "missing variables are empty");
        assert!(plugin_command(&cfg, &PluginBody { name: "nope".into(), vars: HashMap::new() }, "x").is_err());
    }
}
