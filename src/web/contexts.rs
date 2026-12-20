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

/// Run kubeconfig file work off the async threads: it reads, parses and
/// fsyncs files, which can be slow (a network home folder, a busy disk).
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| bad(e.to_string()))?.map_err(err)
}

/// Every context, read from the files now, with the server's marked (the page
/// marks its own, which another tab may have switched the server away from).
pub async fn list(State(srv): S) -> ApiResult {
    let current = srv.conn.read().await.kube.context.clone();
    let entries = blocking(kubeconfig::list).await?;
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
    let (seen, to) = (b.entry(), new.clone());
    let message = blocking(move || kubeconfig::rename(&seen, &to)).await?;
    // The page's own context: connect again under the new name, so its
    // header, kubectl commands and history all use it.
    if srv.conn.read().await.kube.context == b.name {
        crate::web::connect_to(&srv, &new)
            .await
            .map_err(|e| bad(format!("renamed, but connecting again failed: {e:#}")))?;
    }
    Ok(Json(json!({ "message": message, "name": new })))
}

pub async fn delete(State(srv): S, Json(b): Json<Seen>) -> ApiResult {
    act::writable(srv.readonly)?;
    {
        let c = srv.conn.read().await;
        if c.kube.context == b.name {
            return Err(bad(format!("the page is on {}: switch to another context first", b.name)));
        }
        // The page's context renamed elsewhere (the terminal UI): its old name is
        // gone, so a context with its cluster and user may be the one it is on.
        let own_listed = blocking(kubeconfig::list).await?.iter().any(|e| e.name == c.kube.context);
        if !own_listed && b.cluster == c.kube.cluster && b.user == c.kube.user {
            return Err(bad(format!(
                "the page's context {} was renamed; {} may be it. Switch the page to another context first",
                c.kube.context, b.name
            )));
        }
    }
    let seen = b.entry();
    if b.plan {
        let message = blocking(move || kubeconfig::delete_question(&seen)).await?;
        return Ok(Json(json!({ "message": message })));
    }
    let message = blocking(move || kubeconfig::delete(&seen)).await?;
    Ok(Json(json!({ "message": message })))
}

pub async fn set_default(State(srv): S, Json(b): Json<Seen>) -> ApiResult {
    act::writable(srv.readonly)?;
    let seen = b.entry();
    let message = blocking(move || kubeconfig::set_default(&seen)).await?;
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
        let text = b.text.clone();
        let a = blocking(move || kubeconfig::add_text_plan(&text)).await?;
        let main = kubeconfig::short(&kubeconfig::main_file());
        let message = if a.contexts.is_empty() {
            format!("Nothing to add: {}", a.summary())
        } else {
            format!("Add {} to {main}?", a.summary())
        };
        return Ok(Json(json!({ "message": message, "count": a.contexts.len() })));
    }
    let (a, message) = blocking(move || kubeconfig::add_text(&b.text)).await?;
    let first = a.contexts.first().map(|c| c.0.clone());
    Ok(Json(json!({ "message": message, "first": first })))
}
