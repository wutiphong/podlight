//! Changing the kubeconfig's contexts: rename, delete, set kubectl's default,
//! and add the contexts of another kubeconfig file (`:ctx`).
//!
//! Files are edited as YAML values, not rebuilt from kube-rs's typed
//! `Kubeconfig`, so fields podlight does not know (`preferences`,
//! `extensions`) and the order of entries stay as they are. Every change
//! re-reads the file, checks the context is still what the view showed, saves
//! a backup the first time a file changes in this run, and writes atomically.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context as _, Result, anyhow, bail};
use serde_yaml::{Mapping, Value};

/// The biggest kubeconfig read. Real ones are a few KiB to a few hundred.
const MAX_MAIN: u64 = 16 << 20;
/// The biggest file `a` adds.
const MAX_ADDED: u64 = 1 << 20;
/// The most `[` and `{` accepted (serde_yaml slows with the square of their
/// nesting); a YAML kubeconfig has almost none, a JSON one a few per entry.
const MAX_BRACKETS: usize = 50_000;

/// The kubeconfig files, in kubectl's order: `$KUBECONFIG`, else `~/.kube/config`.
pub fn files() -> Vec<PathBuf> {
    if let Some(v) = std::env::var_os("KUBECONFIG").filter(|v| !v.is_empty()) {
        let list: Vec<PathBuf> = std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()).collect();
        if !list.is_empty() {
            return list;
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    vec![home.join(".kube").join("config")]
}

/// A context as the files define it now.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub cluster: String,
    pub user: String,
    pub namespace: String,
    /// The file that defines it (the first one, when several do).
    pub file: PathBuf,
    /// kubectl's `current-context`.
    pub default: bool,
}

/// Every context of the kubeconfig files, read now.
pub fn list() -> Result<Vec<Entry>> {
    let docs = read_all()?;
    let current = docs.iter().find_map(|(_, d)| str_of(d, "current-context")).unwrap_or_default();
    let mut out: Vec<Entry> = Vec::new();
    for (file, doc) in &docs {
        for item in section(doc, "contexts") {
            let name = name_of(item);
            if name.is_empty() || out.iter().any(|e| e.name == name) {
                continue;
            }
            let c = &item["context"];
            out.push(Entry {
                default: name == current,
                name,
                cluster: c["cluster"].as_str().unwrap_or_default().to_string(),
                user: c["user"].as_str().unwrap_or_default().to_string(),
                namespace: c["namespace"].as_str().unwrap_or_default().to_string(),
                file: file.clone(),
            });
        }
    }
    Ok(out)
}

/// The path as the user would write it (`~/.kube/config`).
pub fn short(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// `~/x` → `$HOME/x`; other paths as they are.
pub fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(rest),
        None => PathBuf::from(path),
    }
}

// ------------------------------------------------------------------ changes

/// Rename `old` (as `seen`) to `new` in the file that defines it.
pub fn rename(seen: &Entry, new: &str) -> Result<String> {
    let _lock = edit_lock();
    let new = new.trim();
    if new.is_empty() {
        bail!("give the new name");
    }
    if new == seen.name {
        bail!("that is its name already");
    }
    if list()?.iter().any(|e| e.name == new) {
        bail!("there is a context named {new} already");
    }
    let mut doc = fresh(seen)?;
    rename_in(&mut doc, &seen.name, new)?;
    write(&seen.file, &doc)?;
    follow_current(seen, &Value::String(new.into()))?;
    Ok(format!("Renamed context {} to {new} in {}{}", seen.name, short(&seen.file), backup_note(&seen.file)))
}

/// What deleting `seen` removes besides it: its cluster and user when no
/// other context uses them and its file defines them.
pub fn delete_plan(seen: &Entry) -> Result<(Option<String>, Option<String>, Vec<String>)> {
    let doc = fresh(seen)?;
    let others = list()?;
    let users_of = |pick: fn(&Entry) -> &str, v: &str| -> Vec<String> {
        others.iter().filter(|e| e.name != seen.name && pick(e) == v).map(|e| e.name.clone()).collect()
    };
    let mut kept = Vec::new();
    let cluster = match users_of(|e| e.cluster.as_str(), &seen.cluster) {
        u if u.is_empty() => Some(seen.cluster.clone()).filter(|c| has(&doc, "clusters", c)),
        u => {
            kept.push(format!("cluster {} stays: {} uses it", seen.cluster, u.join(", ")));
            None
        }
    };
    let user = match users_of(|e| e.user.as_str(), &seen.user) {
        u if u.is_empty() => Some(seen.user.clone()).filter(|c| has(&doc, "users", c)),
        u => {
            kept.push(format!("user {} stays: {} uses it", seen.user, u.join(", ")));
            None
        }
    };
    Ok((cluster, user, kept))
}

/// The question before deleting `seen`: what goes with it, and what stays.
pub fn delete_question(seen: &Entry) -> Result<String> {
    let (cluster, user, kept) = delete_plan(seen)?;
    let also: Vec<String> =
        [cluster.map(|c| format!("cluster {c}")), user.map(|u| format!("user {u}"))].into_iter().flatten().collect();
    let mut msg = format!("Delete context {} from {}?", seen.name, short(&seen.file));
    match also.len() {
        0 => {}
        1 => msg.push_str(&format!(" Its {} goes too (no other context uses it).", also[0])),
        _ => msg.push_str(&format!(" Its {} go too (no other context uses them).", also.join(" and "))),
    }
    for k in kept {
        msg.push_str(&format!(" The {k}."));
    }
    Ok(msg)
}

/// Delete `seen`, with the cluster and user [`delete_plan`] gives.
pub fn delete(seen: &Entry) -> Result<String> {
    let _lock = edit_lock();
    let (cluster, user, _) = delete_plan(seen)?;
    let mut doc = fresh(seen)?;
    remove(&mut doc, "contexts", &seen.name);
    if let Some(c) = &cluster {
        remove(&mut doc, "clusters", c);
    }
    if let Some(u) = &user {
        remove(&mut doc, "users", u);
    }
    if str_of(&doc, "current-context").as_deref() == Some(seen.name.as_str()) {
        doc["current-context"] = Value::String(String::new());
    }
    write(&seen.file, &doc)?;
    follow_current(seen, &Value::String(String::new()))?;
    let also: Vec<String> =
        [cluster.map(|c| format!("cluster {c}")), user.map(|u| format!("user {u}"))].into_iter().flatten().collect();
    let also = if also.is_empty() { String::new() } else { format!(" (and {})", also.join(", ")) };
    Ok(format!("Deleted context {}{also} from {}{}", seen.name, short(&seen.file), backup_note(&seen.file)))
}

/// Every other file whose `current-context` names `seen` gets `to` (the new
/// name, or empty): kubectl falls through to the next file that sets one.
fn follow_current(seen: &Entry, to: &Value) -> Result<()> {
    for (f, mut d) in read_all()? {
        if f != seen.file && str_of(&d, "current-context").as_deref() == Some(seen.name.as_str()) {
            d["current-context"] = to.clone();
            write(&f, &d)?;
        }
    }
    Ok(())
}

/// Make `seen` kubectl's `current-context`, in the file kubectl reads it from.
pub fn set_default(seen: &Entry) -> Result<String> {
    let _lock = edit_lock();
    fresh(seen)?;
    // Where kubectl writes it: the file that sets it now, else the first
    // file that exists, else (none exists) the last one, which is created.
    let file = match current_file()? {
        Some(f) => f,
        None => {
            let all = files();
            all.iter().find(|f| f.exists()).cloned().unwrap_or_else(|| all.last().cloned().unwrap_or_default())
        }
    };
    let mut doc = if file.exists() { read(&file, MAX_MAIN)? } else { Value::Null };
    if !doc.is_mapping() {
        doc = Value::Mapping(Mapping::new());
    }
    doc["current-context"] = Value::String(seen.name.clone());
    write(&file, &doc)?;
    Ok(format!("kubectl now uses context {} ({}){}", seen.name, short(&file), backup_note(&file)))
}

/// What adding the kubeconfig at `path` brings in, read now.
#[derive(Debug, Default, PartialEq)]
pub struct Added {
    /// New contexts as (name, cluster, user).
    pub contexts: Vec<(String, String, String)>,
    /// Entries renamed for a clash, as "kind old → new".
    pub renamed: Vec<String>,
    /// Contexts already there, identical.
    pub same: Vec<String>,
}

impl Added {
    pub fn summary(&self) -> String {
        let mut s = match self.contexts.len() {
            0 => "nothing new".to_string(),
            n => format!(
                "{n} context{} ({})",
                if n == 1 { "" } else { "s" },
                self.contexts
                    .iter()
                    .map(|(n, c, u)| format!("{n}: cluster {c}, user {u}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        };
        if !self.renamed.is_empty() {
            s.push_str(&format!(", renamed for clashes: {}", self.renamed.join(", ")));
        }
        if !self.same.is_empty() {
            s.push_str(&format!(", already there: {}", self.same.join(", ")));
        }
        s
    }
}

/// The file that `a` adds to: the first kubeconfig file.
pub fn main_file() -> PathBuf {
    files().remove(0)
}

/// Read the kubeconfig at `path` and work out what adding it does.
pub fn add_plan(path: &Path) -> Result<Added> {
    not_main(path)?;
    add_doc(&read_added(path)?)
}

/// Add the kubeconfig at `path` to the first file.
pub fn add(path: &Path) -> Result<(Added, String)> {
    not_main(path)?;
    add_doc_write(&read_added(path)?, &short(path))
}

/// What adding pasted kubeconfig text does (the web UI).
pub fn add_text_plan(text: &str) -> Result<Added> {
    add_doc(&parse_pasted(text)?)
}

/// Add pasted kubeconfig text to the first file (the web UI).
pub fn add_text(text: &str) -> Result<(Added, String)> {
    add_doc_write(&parse_pasted(text)?, "the pasted kubeconfig")
}

/// Pasted text, checked as [`read_added`] checks a file. Its relative file
/// paths have nothing to be relative to, so they are refused.
fn parse_pasted(text: &str) -> Result<Value> {
    if text.len() as u64 > MAX_ADDED {
        bail!("the text is {} bytes; the limit is {MAX_ADDED}", text.len());
    }
    let doc = parse(text, "the pasted text")?;
    check_kubeconfig(&doc, "the pasted text")?;
    if let Some(field) = relative_path(&doc) {
        bail!("{field} is a relative file path, which pasted text cannot resolve: make it absolute, or embed the data");
    }
    Ok(doc)
}

/// Refuse a file that is one of the kubeconfig files: the first is the one
/// added to, and another one's names all count as taken, so each of its
/// contexts would come in again as a `-2` copy of itself.
fn not_main(path: &Path) -> Result<()> {
    let Ok(a) = path.canonicalize() else { return Ok(()) };
    let all = files();
    match all.iter().position(|f| f.canonicalize().is_ok_and(|b| b == a)) {
        Some(0) => bail!("{} is the kubeconfig itself", short(path)),
        Some(_) => bail!("{} is read already (it is in $KUBECONFIG): its contexts are there", short(path)),
        None => Ok(()),
    }
}

fn add_doc(incoming: &Value) -> Result<Added> {
    let (mut doc, _) = add_docs()?;
    add_into(&mut doc, incoming, &taken_elsewhere()?)
}

fn add_doc_write(incoming: &Value, from: &str) -> Result<(Added, String)> {
    let _lock = edit_lock();
    let (mut doc, main) = add_docs()?;
    let added = add_into(&mut doc, incoming, &taken_elsewhere()?)?;
    if added.contexts.is_empty() {
        let msg = format!("Nothing added from {from}: {}", added.summary());
        return Ok((added, msg));
    }
    write(&main, &doc)?;
    let msg = format!("Added {} to {}{}", added.summary(), short(&main), backup_note(&main));
    Ok((added, msg))
}

fn add_docs() -> Result<(Value, PathBuf)> {
    let main = main_file();
    let mut doc = if main.exists() { read(&main, MAX_MAIN)? } else { Value::Null };
    if !doc.is_mapping() {
        doc = serde_yaml::from_str("apiVersion: v1\nkind: Config\nclusters: []\ncontexts: []\nusers: []\n")?;
    }
    Ok((doc, main))
}

/// The other files' names, which the first file must not shadow.
fn taken_elsewhere() -> Result<[HashSet<String>; 3]> {
    let mut taken: [HashSet<String>; 3] = Default::default();
    let main = main_file();
    for (_, doc) in read_all()?.iter().filter(|(f, _)| *f != main) {
        for (i, s) in SECTIONS.iter().enumerate() {
            taken[i].extend(section(doc, s).iter().map(name_of));
        }
    }
    Ok(taken)
}

fn read_added(path: &Path) -> Result<Value> {
    if path.is_dir() {
        bail!("{} is a folder", short(path));
    }
    let mut doc = read(path, MAX_ADDED)?;
    check_kubeconfig(&doc, &short(path))?;
    let dir = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    absolute_paths(&mut doc, dir.parent().unwrap_or(Path::new("/")));
    Ok(doc)
}

fn check_kubeconfig(doc: &Value, what: &str) -> Result<()> {
    if SECTIONS.iter().all(|s| section(doc, s).is_empty()) {
        bail!("{what} is not a kubeconfig: no contexts, clusters or users");
    }
    if section(doc, "contexts").is_empty() {
        bail!("{what} has no contexts");
    }
    Ok(())
}

// --------------------------------------------------------------- pure parts

const SECTIONS: [&str; 3] = ["clusters", "users", "contexts"];

fn section<'a>(doc: &'a Value, name: &str) -> &'a [Value] {
    doc[name].as_sequence().map(Vec::as_slice).unwrap_or_default()
}

fn section_mut<'a>(doc: &'a mut Value, name: &str) -> &'a mut Vec<Value> {
    if !doc[name].is_sequence() {
        doc[name] = Value::Sequence(Vec::new());
    }
    doc[name].as_sequence_mut().expect("just made a sequence")
}

/// An entry's name; kubectl reads a bare `name: 2024` as text too.
fn name_of(item: &Value) -> String {
    match &item["name"] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn str_of(doc: &Value, key: &str) -> Option<String> {
    doc[key].as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn has(doc: &Value, sec: &str, name: &str) -> bool {
    section(doc, sec).iter().any(|i| name_of(i) == name)
}

fn remove(doc: &mut Value, sec: &str, name: &str) {
    section_mut(doc, sec).retain(|i| name_of(i) != name);
}

fn rename_in(doc: &mut Value, old: &str, new: &str) -> Result<()> {
    let item = section_mut(doc, "contexts")
        .iter_mut()
        .find(|i| name_of(i) == old)
        .ok_or_else(|| anyhow!("context {old} is not in the file any more"))?;
    item["name"] = Value::String(new.into());
    if str_of(doc, "current-context").as_deref() == Some(old) {
        doc["current-context"] = Value::String(new.into());
    }
    Ok(())
}

/// Copy `incoming`'s clusters, users and contexts into `doc`. A name `doc`
/// (or `taken`, the other files' names per section) has with other content
/// gets `-2`, `-3`...; an identical entry is not copied twice.
fn add_into(doc: &mut Value, incoming: &Value, taken: &[HashSet<String>; 3]) -> Result<Added> {
    let mut added = Added::default();
    let mut maps: [Vec<(String, String)>; 2] = Default::default();
    for (i, sec) in SECTIONS.iter().enumerate() {
        for item in section(incoming, sec) {
            let mut item = item.clone();
            let name = name_of(&item);
            if name.is_empty() {
                continue;
            }
            if *sec == "contexts" {
                // Point at the clusters and users as they were named here.
                for (field, map) in [("cluster", &maps[0]), ("user", &maps[1])] {
                    let r = item["context"][field].as_str().unwrap_or_default().to_string();
                    if let Some((_, to)) = map.iter().find(|(from, _)| *from == r) {
                        item["context"][field] = Value::String(to.clone());
                    }
                }
            }
            // Already there: under its name, or under a `-N` name an earlier add gave it.
            let twin = section(doc, sec).iter().map(name_of).find(|n| {
                (*n == name || n.strip_prefix(&format!("{name}-")).is_some_and(|d| d.parse::<u32>().is_ok()))
                    && section(doc, sec).iter().find(|e| name_of(e) == *n).is_some_and(|e| {
                        let mut renamed = item.clone();
                        renamed["name"] = Value::String(n.clone());
                        *e == renamed
                    })
            });
            let existing = section(doc, sec).iter().find(|e| name_of(e) == name);
            let final_name = match (twin, existing) {
                (Some(t), _) => {
                    if *sec == "contexts" {
                        added.same.push(t.clone());
                    } else {
                        maps[i].push((name.clone(), t));
                        continue;
                    }
                    None
                }
                (None, existing) => match existing {
                    None if !taken[i].contains(&name) => Some(name.clone()),
                    _ => {
                        let new = (2..)
                            .map(|n| format!("{name}-{n}"))
                            .find(|n| !has(doc, sec, n) && !taken[i].contains(n) && !has(incoming, sec, n))
                            .expect("a free name");
                        added.renamed.push(format!("{} {name} → {new}", &sec[..sec.len() - 1]));
                        Some(new)
                    }
                },
            };
            if *sec != "contexts" {
                let to = final_name.clone().unwrap_or_else(|| name.clone());
                maps[i].push((name.clone(), to));
            }
            if let Some(n) = final_name {
                item["name"] = Value::String(n.clone());
                if *sec == "contexts" {
                    let c = &item["context"];
                    let field = |f: &str| c[f].as_str().unwrap_or_default().to_string();
                    added.contexts.push((n, field("cluster"), field("user")));
                }
                section_mut(doc, sec).push(item);
            }
        }
    }
    Ok(added)
}

/// The first relative file path in a kubeconfig, as "cluster NAME: field".
fn relative_path(doc: &Value) -> Option<String> {
    let rel = |v: &Value| v.as_str().is_some_and(|p| !p.is_empty() && Path::new(p).is_relative());
    for c in section(doc, "clusters") {
        if rel(&c["cluster"]["certificate-authority"]) {
            return Some(format!("cluster {}: certificate-authority", name_of(c)));
        }
    }
    for u in section(doc, "users") {
        for f in ["client-certificate", "client-key", "tokenFile"] {
            if rel(&u["user"][f]) {
                return Some(format!("user {}: {f}", name_of(u)));
            }
        }
        let cmd = &u["user"]["exec"]["command"];
        if rel(cmd) && cmd.as_str().is_some_and(|c| c.contains('/')) {
            return Some(format!("user {}: exec command", name_of(u)));
        }
    }
    None
}

/// File paths in an added kubeconfig, relative to it, made absolute. Fields
/// are looked up without indexing, which would add the missing ones (as
/// nulls, or a `user:` key on every cluster) to what is written.
fn absolute_paths(doc: &mut Value, base: &Path) {
    fn at<'a>(v: &'a mut Value, path: &[&str]) -> Option<&'a mut Value> {
        path.iter().try_fold(v, |v, k| v.as_mapping_mut()?.get_mut(*k))
    }
    let fix = |v: Option<&mut Value>| {
        let Some(v) = v else { return };
        if let Some(p) = v.as_str().filter(|p| !p.is_empty() && Path::new(p).is_relative()) {
            *v = Value::String(base.join(p).display().to_string());
        }
    };
    for c in at(doc, &["clusters"]).and_then(Value::as_sequence_mut).into_iter().flatten() {
        fix(at(c, &["cluster", "certificate-authority"]));
    }
    for u in at(doc, &["users"]).and_then(Value::as_sequence_mut).into_iter().flatten() {
        for f in ["client-certificate", "client-key", "tokenFile"] {
            fix(at(u, &["user", f]));
        }
        // A command given as a relative path (`./bin/token`), not a name on PATH.
        if let Some(cmd) = at(u, &["user", "exec", "command"]).filter(|c| c.as_str().is_some_and(|c| c.contains('/'))) {
            fix(Some(cmd));
        }
    }
}

// ------------------------------------------------------------------- files

fn read_all() -> Result<Vec<(PathBuf, Value)>> {
    let mut out = Vec::new();
    for f in files() {
        if f.exists() {
            out.push((f.clone(), read(&f, MAX_MAIN)?));
        }
    }
    Ok(out)
}

fn read(path: &Path, max: u64) -> Result<Value> {
    let size = std::fs::metadata(path).with_context(|| format!("reading {}", short(path)))?.len();
    if size > max {
        bail!("{} is {size} bytes; the limit is {max}", short(path));
    }
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", short(path)))?;
    parse(&text, &short(path))
}

fn parse(text: &str, what: &str) -> Result<Value> {
    let brackets = text.bytes().filter(|b| matches!(b, b'[' | b'{')).count();
    if brackets > MAX_BRACKETS {
        bail!("{what} has {brackets} [ and {{; the limit is {MAX_BRACKETS}");
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    let doc: Value = serde_yaml::from_str(text).with_context(|| format!("{what} is not a kubeconfig"))?;
    check_shape(&doc).map_err(|e| anyhow!("{what} is not a kubeconfig: {e}"))?;
    Ok(doc)
}

/// Refuse shapes the edits below would index wrongly: the file a mapping,
/// each section a list of mappings with a text name, and each entry's
/// `cluster`/`user`/`context` (and a user's `exec`) a mapping when present.
fn check_shape(doc: &Value) -> std::result::Result<(), String> {
    if doc.is_null() {
        return Ok(());
    }
    if !doc.is_mapping() {
        return Err("not a mapping".into());
    }
    for (sec, inner) in [("clusters", "cluster"), ("users", "user"), ("contexts", "context")] {
        let v = &doc[sec];
        if v.is_null() {
            continue;
        }
        let Some(list) = v.as_sequence() else { return Err(format!("{sec} is not a list")) };
        for item in list {
            let ok_inner = |v: &Value| v.is_null() || v.is_mapping();
            // A missing or odd name is skipped (as before), not refused.
            if !item.is_mapping() || !ok_inner(&item[inner]) {
                return Err(format!("an entry of {sec} is not a mapping with its {inner}"));
            }
            if sec == "users" && !ok_inner(&item["user"]["exec"]) {
                return Err(format!("user {}: exec is not a mapping", name_of(item)));
            }
        }
    }
    Ok(())
}

/// The context's file read now, refused if the context changed since `seen`.
fn fresh(seen: &Entry) -> Result<Value> {
    let doc = read(&seen.file, MAX_MAIN)?;
    let now = list()?.into_iter().find(|e| e.name == seen.name);
    match now {
        Some(e) if e.file == seen.file && e.cluster == seen.cluster && e.user == seen.user => Ok(doc),
        _ => bail!("the kubeconfig changed meanwhile; look again"),
    }
}

/// The first file that sets `current-context`, where kubectl reads it.
fn current_file() -> Result<Option<PathBuf>> {
    Ok(read_all()?.into_iter().find(|(_, d)| str_of(d, "current-context").is_some()).map(|(f, _)| f))
}

/// Held from reading a file to writing it, so two changes in this process
/// (the terminal UI and the web UI's handlers) cannot lose one another.
static EDIT: Mutex<()> = Mutex::new(());

fn edit_lock() -> std::sync::MutexGuard<'static, ()> {
    EDIT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Files backed up in this run, as (file, where its backup is).
static BACKED_UP: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(Vec::new());

fn backup_path(file: &Path) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(".podlight-backup");
    file.with_file_name(name)
}

/// Where the backup goes when the file's folder takes no new file (a folder
/// only root may write to holding a kubeconfig the user may): podlight's
/// state directory, named after the file and its folder (two files named
/// `config` in two folders do not share one).
fn backup_elsewhere(file: &Path) -> Option<PathBuf> {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    file.hash(&mut h);
    let mut name = std::ffi::OsString::from("kubeconfig-");
    name.push(file.file_name().unwrap_or_default());
    name.push(format!("-{:08x}.podlight-backup", h.finish() as u32));
    Some(crate::mcp::log::state_dir()?.join(name))
}

fn backup_note(file: &Path) -> String {
    let target = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let made = BACKED_UP.lock().unwrap().iter().find(|(f, _)| *f == target).map(|(_, b)| b.clone());
    let p = made.unwrap_or_else(|| backup_path(&target));
    if p.exists() { format!(" (backup: {})", short(&p)) } else { String::new() }
}

/// Whether an error means no new file can be made in the folder.
fn folder_locked(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Write `doc` over `file`: a backup first if this run has not made one,
/// then a temporary file beside it renamed over it, with the file's mode.
/// Where that cannot be done, the file is rewritten in place, as kubectl
/// writes it: a folder that takes no new file (the backup then goes to the
/// state directory), or a file mounted on its own.
fn write(file: &Path, doc: &Value) -> Result<()> {
    let text = serde_yaml::to_string(doc)?;
    // A symlinked kubeconfig: write where it points, keeping the link.
    let target = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let mode = file_mode(&target);
    if target.exists() {
        let mut done = BACKED_UP.lock().unwrap();
        if !done.iter().any(|(f, _)| *f == target) {
            let old = std::fs::read(&target)?;
            let beside = backup_path(&target);
            let at = match write_new(&beside, &old, 0o600) {
                Ok(()) => beside,
                Err(e) if folder_locked(&e) => {
                    let elsewhere = backup_elsewhere(&target).ok_or(e)?;
                    if let Some(dir) = elsewhere.parent() {
                        // Private, as the logs make it.
                        let mut mkdir = std::fs::DirBuilder::new();
                        mkdir.recursive(true);
                        #[cfg(unix)]
                        std::os::unix::fs::DirBuilderExt::mode(&mut mkdir, 0o700);
                        mkdir.create(dir)?;
                    }
                    write_new(&elsewhere, &old, 0o600)?;
                    elsewhere
                }
                Err(e) => return Err(e),
            };
            done.push((target.clone(), at));
        }
    } else if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir)?;
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = target.with_file_name(format!(
        ".{}.podlight-{}-{}",
        target.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if let Err(e) = write_new(&tmp, text.as_bytes(), mode) {
        let _ = std::fs::remove_file(&tmp);
        if folder_locked(&e) && target.is_file() {
            return std::fs::write(&target, text).with_context(|| format!("writing {}", short(file)));
        }
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        // A file mounted on its own (a container's bind mount of the
        // kubeconfig) cannot be replaced by a rename, only rewritten in place.
        if matches!(e.kind(), std::io::ErrorKind::ResourceBusy | std::io::ErrorKind::CrossesDevices) && target.is_file()
        {
            return std::fs::write(&target, text).with_context(|| format!("writing {}", short(file)));
        }
        return Err(e.into());
    }
    Ok(())
}

fn file_mode(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = std::fs::metadata(path) {
            return m.permissions().mode() & 0o777;
        }
    }
    let _ = path;
    0o600
}

fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, mode);
    let _ = mode;
    let mut f = opts.open(path).with_context(|| format!("writing {}", short(path)))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    #[cfg(unix)]
    {
        // The umask may have narrowed it.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = "apiVersion: v1
kind: Config
preferences: {colors: true}
current-context: a
clusters:
- name: ca
  cluster: {server: 'https://a'}
- name: shared
  cluster: {server: 'https://s'}
users:
- name: ua
  user: {token: x}
contexts:
- name: a
  context: {cluster: ca, user: ua}
- name: b
  context: {cluster: shared, user: ua}
";

    fn doc(s: &str) -> Value {
        serde_yaml::from_str(s).unwrap()
    }

    #[test]
    fn renames_and_follows_current() {
        let mut d = doc(MAIN);
        rename_in(&mut d, "a", "prod").unwrap();
        assert_eq!(str_of(&d, "current-context").as_deref(), Some("prod"));
        assert!(has(&d, "contexts", "prod") && !has(&d, "contexts", "a"));
        assert_eq!(d["preferences"]["colors"], Value::Bool(true), "unknown fields kept");
        assert!(rename_in(&mut d, "gone", "x").is_err());
    }

    #[test]
    fn adds_renaming_clashes_and_skipping_twins() {
        let mut d = doc(MAIN);
        let incoming = doc("clusters:
- name: ca
  cluster: {server: 'https://other'}
- name: shared
  cluster: {server: 'https://s'}
users:
- name: ua
  user: {token: x}
contexts:
- name: a
  context: {cluster: ca, user: ua}
- name: b
  context: {cluster: shared, user: ua}
- name: new
  context: {cluster: shared, user: ua}
");
        let added = add_into(&mut d, &incoming, &Default::default()).unwrap();
        // ca differs, so it comes in as ca-2 and context a (now pointing at ca-2) as a-2.
        assert_eq!(added.renamed, ["cluster ca → ca-2", "context a → a-2"]);
        assert_eq!(added.same, ["b"]);
        assert_eq!(
            added.contexts,
            [("a-2".into(), "ca-2".into(), "ua".into()), ("new".into(), "shared".into(), "ua".into())]
        );
        assert_eq!(section(&d, "clusters").len(), 3);
        assert_eq!(section(&d, "users").len(), 1);
        // Adding the same again changes nothing.
        let again = add_into(&mut d, &incoming, &Default::default()).unwrap();
        assert!(again.contexts.is_empty(), "{again:?}");
    }

    #[test]
    fn names_in_other_files_count_as_taken() {
        let mut d = doc(MAIN);
        let incoming = doc("clusters: [{name: x, cluster: {server: 'https://x'}}]
users: [{name: ux, user: {token: t}}]
contexts: [{name: c, context: {cluster: x, user: ux}}]
");
        let mut taken: [HashSet<String>; 3] = Default::default();
        taken[2].insert("c".into());
        let added = add_into(&mut d, &incoming, &taken).unwrap();
        assert_eq!(added.contexts[0].0, "c-2");
    }

    #[test]
    fn relative_paths_made_absolute() {
        let mut d = doc("clusters: [{name: x, cluster: {server: s, certificate-authority: ca.crt}}]
users:
- name: u
  user:
    client-key: /abs/key
    client-certificate: certs/c.crt
    exec: {command: ./bin/tok, args: [a]}
- name: v
  user: {exec: {command: aws}}
");
        absolute_paths(&mut d, Path::new("/home/me/dl"));
        assert_eq!(d["clusters"][0]["cluster"]["certificate-authority"], Value::String("/home/me/dl/ca.crt".into()));
        let u = &d["users"][0]["user"];
        assert_eq!(u["client-key"], Value::String("/abs/key".into()));
        assert_eq!(u["client-certificate"], Value::String("/home/me/dl/certs/c.crt".into()));
        assert_eq!(u["exec"]["command"], Value::String("/home/me/dl/./bin/tok".into()));
        assert_eq!(d["users"][1]["user"]["exec"]["command"], Value::String("aws".into()));
        assert!(d["users"][1]["user"].as_mapping().unwrap().get("client-key").is_none(), "no null fields added");
        assert!(d["users"][0].as_mapping().unwrap().get("cluster").is_none(), "no cluster key on a user");
        assert!(d["clusters"][0].as_mapping().unwrap().get("user").is_none(), "no user key on a cluster");
    }

    #[test]
    fn pasted_text_refuses_relative_paths() {
        let text = "clusters: [{name: x, cluster: {server: s, certificate-authority: ca.crt}}]
users: [{name: u, user: {token: t}}]
contexts: [{name: c, context: {cluster: x, user: u}}]
";
        let e = parse_pasted(text).unwrap_err().to_string();
        assert!(e.contains("cluster x: certificate-authority"), "{e}");
        assert!(parse_pasted(&text.replace("ca.crt", "/etc/ca.crt")).is_ok());
        assert!(parse_pasted("foo: bar").is_err());
    }

    #[test]
    fn odd_shapes_are_refused_not_indexed() {
        for bad in [
            "users: [alice]\ncontexts: [{name: c}]",
            "- a\n- b",
            "contexts: {a: 1}",
            "users: [{name: u, user: {exec: x}}]",
        ] {
            assert!(parse(bad, "f").is_err(), "{bad}");
        }
        assert!(parse("contexts: [{name: c, context: {cluster: x}}]", "f").is_ok());
        assert!(parse("", "f").unwrap().is_null());
        // kubectl takes a bare number as a name.
        let d = parse("contexts: [{name: 2024, context: {cluster: x}}]", "f").unwrap();
        assert!(has(&d, "contexts", "2024"));
    }

    #[test]
    fn writes_atomically_with_a_backup() {
        let dir = std::env::temp_dir().join(format!("podlight-kc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config");
        std::fs::write(&file, MAIN).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let mut d = doc(MAIN);
        rename_in(&mut d, "b", "c").unwrap();
        write(&file, &d).unwrap();
        let back = std::fs::read_to_string(backup_path(&file.canonicalize().unwrap())).unwrap();
        assert_eq!(back, MAIN);
        let now = doc(&std::fs::read_to_string(&file).unwrap());
        assert!(has(&now, "contexts", "c"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(file_mode(&file), 0o640);
            let b = std::fs::metadata(backup_path(&file.canonicalize().unwrap())).unwrap();
            assert_eq!(b.permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
