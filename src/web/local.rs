//! Local manifests on the page, as `:dir` and `:new` in the terminal UI:
//! browse a directory, read a manifest, diff or apply it with kubectl, and
//! start from a template.
//!
//! The page and the MCP tools reach only manifest files (`.yaml`, `.yml`,
//! `.json`) and kustomization directories (built, diffed and applied with
//! kubectl's built-in kustomize) under [`root`], the directory podlight started in (or
//! `$PODLIGHT_MANIFEST_ROOT`), and never inside a hidden directory such as
//! `.docker` or `.config`: credential files are JSON or YAML too, and an
//! agent can be talked into asking for them. Diff only reads; apply is
//! refused in read-only mode.

use std::path::{Path, PathBuf};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::{ApiError, ApiResult, S, act::writable, bad, table_json};
use crate::{
    explain::{Cmds, Item, note, q},
    history,
    k8s::Kube,
    manifests,
};

fn is_manifest(p: &Path) -> bool {
    matches!(p.extension().and_then(|e| e.to_str()), Some("yaml" | "yml" | "json"))
}

/// The directory manifests are read from: `$PODLIGHT_MANIFEST_ROOT`, else the
/// one podlight started in. Fixed at first use.
pub fn root() -> Result<&'static Path, ApiError> {
    static ROOT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let start =
            std::env::var_os("PODLIGHT_MANIFEST_ROOT").map(PathBuf::from).or_else(|| std::env::current_dir().ok())?;
        std::fs::canonicalize(start).ok()
    })
    .as_deref()
    .ok_or_else(|| bad("no manifest directory: the start directory is gone"))
}

/// An absolute, existing path under [`root`]; `None` = the root.
pub fn resolve(path: Option<&str>) -> Result<PathBuf, ApiError> {
    within(root()?, path)
}

fn within(root: &Path, path: Option<&str>) -> Result<PathBuf, ApiError> {
    let p = match path.filter(|p| !p.trim().is_empty()) {
        Some(p) => root.join(p.trim()),
        None => root.to_path_buf(),
    };
    let p = std::fs::canonicalize(&p).map_err(|e| bad(format!("{}: {e}", p.display())))?;
    let Ok(rest) = p.strip_prefix(root) else {
        return Err(bad(format!("{} is outside {}, where podlight reads manifests", p.display(), root.display())));
    };
    if rest.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return Err(bad(format!("{} is in a hidden directory", p.display())));
    }
    Ok(p)
}

pub fn manifest_file(path: Option<&str>) -> Result<PathBuf, ApiError> {
    file_within(root()?, path)
}

fn file_within(root: &Path, path: Option<&str>) -> Result<PathBuf, ApiError> {
    let p = within(root, path)?;
    if !p.is_file() || !is_manifest(&p) {
        return Err(bad(format!("{} is not a .yaml, .yml or .json file", p.display())));
    }
    Ok(p)
}

/// What a manifest path names: a file, or a directory holding a kustomization.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    File(PathBuf),
    Kustomize(PathBuf),
}

/// A manifest file or kustomization directory under [`root`], with the same
/// checks as [`manifest_file`].
pub fn target(path: Option<&str>) -> Result<Target, ApiError> {
    target_within(root()?, path)
}

fn target_within(root: &Path, path: Option<&str>) -> Result<Target, ApiError> {
    let p = within(root, path)?;
    if manifests::is_kustomization(&p) {
        return Ok(Target::Kustomize(p));
    }
    if !p.is_file() || !is_manifest(&p) {
        return Err(bad(format!("{} is not a .yaml, .yml or .json file, nor a kustomization directory", p.display())));
    }
    Ok(Target::File(p))
}

#[derive(Deserialize)]
pub struct DirQuery {
    path: Option<String>,
}

pub async fn dir(Query(q): Query<DirQuery>) -> ApiResult {
    let p = resolve(q.path.as_deref())?;
    if !p.is_dir() {
        return Err(bad(format!("{} is not a directory", p.display())));
    }
    // Reading and parsing every file is blocking work: off the async workers.
    let dir = p.clone();
    let t = tokio::task::spawn_blocking(move || listing(&dir)).await.map_err(|e| bad(e.to_string()))??;
    let kustomize = manifests::is_kustomization(&p);
    Ok(Json(json!({ "path": p.display().to_string(), "table": table_json(&t), "kustomize": kustomize })))
}

/// The directory's table without the way up out of [`root`].
pub fn listing(dir: &Path) -> Result<crate::k8s::TableData, ApiError> {
    let mut t = manifests::list_dir(dir).map_err(|e| bad(format!("{}: {e}", dir.display())))?;
    let root = root()?;
    t.rows.retain(|r| Path::new(&r.name).starts_with(root));
    Ok(t)
}

pub async fn file(Query(q): Query<DirQuery>) -> ApiResult {
    let p = manifest_file(q.path.as_deref())?;
    let read = p.clone();
    let (text, objects) = tokio::task::spawn_blocking(move || {
        let text = crate::yamlsafe::read_file(&read).map_err(|e| bad(format!("{}: {e}", read.display())))?;
        // Shown even when its objects cannot be read; the page says why.
        let objects = manifests::objects_in(&text);
        Ok::<_, ApiError>((text, objects))
    })
    .await
    .map_err(|e| bad(e.to_string()))??;
    let (objects, objects_error) = match objects {
        Ok(o) => (o, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    Ok(Json(
        json!({ "path": p.display().to_string(), "text": text, "objects": objects, "objects_error": objects_error }),
    ))
}

#[derive(Deserialize)]
pub struct TemplateQuery {
    kind: Option<String>,
    ns: Option<String>,
}

pub async fn template(Query(q): Query<TemplateQuery>) -> ApiResult {
    let kinds = manifests::TEMPLATE_KINDS;
    let Some(kind) = q.kind.filter(|k| !k.is_empty()) else {
        return Ok(Json(json!({ "kinds": kinds })));
    };
    let ns = super::ns_param(&q.ns).unwrap_or_else(|| "default".into());
    let text = manifests::template(&kind, &ns).ok_or_else(|| bad(format!("no template for {kind:?}")))?;
    Ok(Json(json!({ "kinds": kinds, "text": text })))
}

#[derive(Deserialize)]
pub struct RunBody {
    /// `apply`, `diff`, or `build` (a kustomization only).
    verb: String,
    /// A manifest file or kustomization directory, or else
    path: Option<String>,
    /// the manifest itself (a template being edited).
    text: Option<String>,
}

/// `kubectl apply|diff -f FILE` (or `-f -` with the text on stdin).
fn command(kube: &Kube, verb: &str, file: Option<&Path>) -> Vec<String> {
    let mut cmd = kube.kubectl_base();
    cmd.extend([verb.to_string(), "-f".into(), file.map(|p| p.display().to_string()).unwrap_or_else(|| "-".into())]);
    cmd
}

fn kustomize_verb(verb: &str) -> Option<manifests::Kustomize> {
    match verb {
        "build" => Some(manifests::Kustomize::Build),
        "diff" => Some(manifests::Kustomize::Diff),
        "apply" => Some(manifests::Kustomize::Apply),
        _ => None,
    }
}

pub fn explain(c: &Cmds, verb: &str, path: Option<&str>) -> Vec<Item> {
    let mut items = vec![note("podlight runs kubectl for this:")];
    let path = path.filter(|p| !p.trim().is_empty());
    if let Some(Ok(Target::Kustomize(dir))) = path.map(|p| target(Some(p))) {
        let verb = kustomize_verb(verb).unwrap_or(manifests::Kustomize::Apply);
        items.push(note("A kustomization, built with kubectl's built-in kustomize:"));
        items.push(c.kubectl(&verb.args(&q(&dir.display().to_string())).join(" ")));
        return items;
    }
    let f = path.map(q).unwrap_or_else(|| "-".into());
    match verb {
        "apply" => items.push(c.kubectl(&format!("apply -f {f}"))),
        _ => items.push(c.kubectl(&format!("diff -f {f}"))),
    }
    items
}

pub async fn run(State(srv): S, Json(b): Json<RunBody>) -> ApiResult {
    if !matches!(b.verb.as_str(), "apply" | "diff" | "build") {
        return Err(bad("verb must be apply, diff or build"));
    }
    if b.verb == "apply" {
        writable(srv.readonly)?;
    }
    let target = match (&b.path, &b.text) {
        (Some(p), _) if !p.is_empty() => Some(target(Some(p))?),
        (_, Some(t)) if !t.trim().is_empty() => None,
        _ => return Err(bad("give a manifest file or its text")),
    };
    let kube = srv.conn.read().await.kube.clone();
    let text = match target {
        Some(Target::Kustomize(dir)) => {
            let verb = kustomize_verb(&b.verb).ok_or_else(|| bad("verb must be apply, diff or build"))?;
            kustomize_run(&kube, verb, &dir).await?
        }
        _ if b.verb == "build" => return Err(bad("build is for a kustomization directory")),
        Some(Target::File(f)) => kubectl_run(&kube, &b.verb, Some(&f), None).await?,
        None => kubectl_run(&kube, &b.verb, None, b.text.as_deref()).await?,
    };
    Ok(Json(json!({ "output": text })))
}

/// `kubectl apply|diff -f FILE`, or `-f -` with `text` on stdin; recorded in history.
pub async fn kubectl_run(kube: &Kube, verb: &str, file: Option<&Path>, text: Option<&str>) -> Result<String, ApiError> {
    let cmd = command(kube, verb, file);
    run_kubectl(kube, &cmd, verb == "diff", if file.is_none() { text } else { None }).await
}

/// `kubectl kustomize DIR`, `diff -k DIR` or `apply -k DIR`; recorded in history.
pub async fn kustomize_run(kube: &Kube, verb: manifests::Kustomize, dir: &Path) -> Result<String, ApiError> {
    let cmd = verb.command(kube.kubectl_base(), dir);
    run_kubectl(kube, &cmd, verb == manifests::Kustomize::Diff, None).await
}

/// Run `cmd` with `stdin` on its input; a diff's exit 1 (differences) is no error.
async fn run_kubectl(kube: &Kube, cmd: &[String], diff: bool, stdin: Option<&str>) -> Result<String, ApiError> {
    let mut child = tokio::process::Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, format!("kubectl: {e} (is it installed?)")))?;
    if let (Some(text), Some(mut w)) = (stdin, child.stdin.take()) {
        w.write_all(text.as_bytes()).await.map_err(|e| bad(e.to_string()))?;
    }
    // Close stdin: kubectl must not wait on it.
    drop(child.stdin.take());
    let out = child.wait_with_output().await.map_err(|e| bad(e.to_string()))?;
    let code = out.status.code();
    // kubectl diff exits 1 when there are differences.
    let ok = code == Some(0) || (diff && code == Some(1));
    history::add_command(&kube.context, cmd, if ok { "ok" } else { "failed" });
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if !ok {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ApiError(
            StatusCode::BAD_GATEWAY,
            if err.is_empty() { format!("kubectl exited {code:?}") } else { err },
        ));
    }
    Ok(if diff && code == Some(0) { "No differences with the cluster.".to_string() } else { stdout })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_manifests_under_the_root() {
        let base = std::env::temp_dir().join(format!("podlight-local-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(root.join(".docker")).unwrap();
        std::fs::write(root.join("a.yaml"), "kind: ConfigMap\nmetadata:\n  name: x\n").unwrap();
        std::fs::write(root.join("id_rsa"), "key").unwrap();
        std::fs::write(root.join(".docker/config.json"), "{}").unwrap();
        std::fs::write(base.join("outside.yaml"), "kind: ConfigMap\n").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let file = |p: &str| file_within(&root, Some(p));
        assert!(file("a.yaml").is_ok());
        assert!(file(root.join("a.yaml").to_str().unwrap()).is_ok());
        assert!(file("id_rsa").is_err(), "not a manifest");
        assert!(file(".").is_err(), "a directory");
        assert!(file(".docker/config.json").is_err(), "hidden directory");
        assert!(file("../outside.yaml").is_err(), "outside the root");
        assert!(file(base.join("outside.yaml").to_str().unwrap()).is_err(), "outside the root");
        assert!(within(&root, None).is_ok());
        assert!(within(&root, Some("..")).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn kustomizations_only_under_the_root() {
        let base = std::env::temp_dir().join(format!("podlight-local-k-{}", std::process::id()));
        let root = base.join("root");
        for d in [root.join("overlay"), root.join(".hidden/overlay"), base.join("outside")] {
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("kustomization.yaml"), "resources: []\n").unwrap();
        }
        std::fs::create_dir_all(root.join("plain")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let t = |p: &str| target_within(&root, Some(p));
        assert!(matches!(t("overlay"), Ok(Target::Kustomize(p)) if p == root.join("overlay")));
        assert!(matches!(t(root.join("overlay").to_str().unwrap()), Ok(Target::Kustomize(_))));
        assert!(t("plain").is_err(), "a plain directory");
        assert!(t(".hidden/overlay").is_err(), "hidden directory");
        assert!(t("../outside").is_err(), "outside the root");
        assert!(t(base.join("outside").to_str().unwrap()).is_err(), "outside the root");
        std::fs::write(root.join("a.yaml"), "kind: ConfigMap\n").unwrap();
        assert!(matches!(t("a.yaml"), Ok(Target::File(_))));
        assert!(t("overlay/kustomization.yaml").is_ok(), "the file itself is a manifest");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
