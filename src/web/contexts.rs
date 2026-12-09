//! Managing kubeconfig contexts from the page: rename, delete, set kubectl's
//! default, add pasted kubeconfig text. They change local files only, but the
//! page can be driven by anything holding its token, so read-only mode
//! refuses them here.

use std::path::PathBuf;

use axum::{Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, S, act, bad};
use crate::kubeconfig::{self, Entry};

/// A kubeconfig error: "changed meanwhile" is a conflict, the rest bad requests.
fn err(e: anyhow::Error) -> ApiError {
    let msg = format!("{e:#}");
    if msg.contains("changed meanwhile") {
        ApiError(StatusCode::CONFLICT, msg)
    } else {
        ApiError(StatusCode::BAD_REQUEST, msg)
    }
}

/// Every context, read from the files now, with the page's own marked.
pub async fn list(State(srv): S) -> ApiResult {
    let current = srv.conn.read().await.kube.context.clone();
    let entries = kubeconfig::list().map_err(err)?;
    let several = kubeconfig::files().len() > 1;
    let items: Vec<_> = entries
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "cluster": e.cluster,
                "user": e.user,
                "namespace": e.namespace,
                "file": e.file.display().to_string(),
                "file_short": kubeconfig::short(&e.file),
                "default": e.default,
                "current": e.name == current,
            })
        })
        .collect();
    Ok(Json(json!({
        "contexts": items,
        "several_files": several,
        "main_file": kubeconfig::short(&kubeconfig::main_file()),
        "readonly": srv.readonly,
    })))
}

/// A context as the page saw it; the change is refused if it is no longer so.
#[derive(Deserialize)]
pub struct Seen {
    name: String,
    #[serde(default)]
    cluster: String,
    #[serde(default)]
    user: String,
    file: String,
    /// rename: the new name.
    #[serde(default)]
    to: String,
    /// delete: only say what it would remove.
    #[serde(default)]
    plan: bool,
}

impl Seen {
    fn entry(&self) -> Entry {
        Entry {
            name: self.name.clone(),
            cluster: self.cluster.clone(),
            user: self.user.clone(),
            namespace: String::new(),
            file: PathBuf::from(&self.file),
            default: false,
        }
    }
}

pub async fn rename(State(srv): S, Json(b): Json<Seen>) -> ApiResult {
    act::writable(srv.readonly)?;
    let new = b.to.trim().to_string();
    let message = kubeconfig::rename(&b.entry(), &new).map_err(err)?;
    // The page's own connection keeps going under the new name.
    let mut c = srv.conn.write().await;
    if c.kube.context == b.name {
        c.kube.context = new.clone();
    }
    Ok(Json(json!({ "message": message, "name": new })))
}

pub async fn delete(State(srv): S, Json(b): Json<Seen>) -> ApiResult {
    act::writable(srv.readonly)?;
    if srv.conn.read().await.kube.context == b.name {
        return Err(bad(format!("the page is on {}: switch to another context first", b.name)));
    }
    let seen = b.entry();
    if b.plan {
        let message = kubeconfig::delete_question(&seen).map_err(err)?;
        return Ok(Json(json!({ "message": message })));
    }
    let message = kubeconfig::delete(&seen).map_err(err)?;
    Ok(Json(json!({ "message": message })))
}

pub async fn set_default(State(srv): S, Json(b): Json<Seen>) -> ApiResult {
    act::writable(srv.readonly)?;
    let message = kubeconfig::set_default(&b.entry()).map_err(err)?;
    Ok(Json(json!({ "message": message })))
}

#[derive(Deserialize)]
pub struct AddBody {
    text: String,
    /// Only say what it would add.
    #[serde(default)]
    plan: bool,
}

pub async fn add(State(srv): S, Json(b): Json<AddBody>) -> ApiResult {
    act::writable(srv.readonly)?;
    if b.plan {
        let a = kubeconfig::add_text_plan(&b.text).map_err(err)?;
        let main = kubeconfig::short(&kubeconfig::main_file());
        let message = if a.contexts.is_empty() {
            format!("Nothing to add: {}", a.summary())
        } else {
            format!("Add {} to {main}?", a.summary())
        };
        return Ok(Json(json!({ "message": message, "count": a.contexts.len() })));
    }
    let (a, message) = kubeconfig::add_text(&b.text).map_err(err)?;
    let first = a.contexts.first().map(|c| c.0.clone());
    Ok(Json(json!({ "message": message, "first": first })))
}
