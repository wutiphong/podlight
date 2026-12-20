//! The Timeline page and an object's Timeline tab (`/api/timeline`).

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Query, State},
};
use serde_json::json;

use super::{ApiError, ApiResult, S, bad, note_read, ns_param, table_json};
use crate::{explain::Cmds, timeline};

/// `ns`, or an object as `kind`, `ns` and `name`, and `window`.
pub fn query(raw: &HashMap<String, String>) -> Result<timeline::Query, ApiError> {
    let get = |k: &str| raw.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
    let window = match get("window") {
        Some(w) => crate::rightsize::parse_window(w).map_err(|e| bad(format!("window: {e}")))?,
        None => timeline::DEFAULT_WINDOW,
    };
    let ns = ns_param(&raw.get("ns").cloned());
    let object = get("name").map(|name| {
        let kind = get("kind").ok_or_else(|| bad("missing kind"))?;
        Ok::<_, ApiError>((kind.to_string(), ns.clone().unwrap_or_default(), name.to_string()))
    });
    Ok(match object.transpose()? {
        Some(o) => timeline::Query { namespace: None, object: Some(o), window },
        None => timeline::Query { namespace: ns, object: None, window },
    })
}

pub async fn get(State(srv): S, Query(raw): Query<HashMap<String, String>>) -> ApiResult {
    let kube = srv.current().await.kube;
    let q = query(&raw)?;
    note_read(&kube.context, "timeline", &timeline::explain(&Cmds { context: &kube.context }, &q));
    let r = timeline::run(&kube, &q).await?;
    Ok(Json(
        json!({ "title": r.title, "notes": r.notes, "entries": r.entries, "table": table_json(&r.to_table(None)) }),
    ))
}
