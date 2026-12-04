//! Image vulnerability scans from the page, with trivy or grype on this
//! machine, as `V` in the terminal UI. Scans only read, so read-only mode
//! allows them.

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde_json::json;

use super::{ApiError, ApiResult, S, Target, note_read};
use crate::{
    containers,
    explain::{self, Item, note},
    vulns,
};

/// The scanner command for each image.
pub fn explain(images: &[String]) -> Vec<Item> {
    let Some(scanner) = vulns::Scanner::find() else {
        return vec![note("No scanner found: install trivy or grype (or set PODLIGHT_SCANNER).")];
    };
    let mut items = vec![note(format!("podlight runs {} on this machine for each image:", scanner.name()))];
    for i in images {
        items.push(Item::Cmd(match scanner {
            vulns::Scanner::Trivy => format!("trivy image --scanners vuln {}", explain::q(i)),
            vulns::Scanner::Grype => format!("grype {}", explain::q(i)),
        }));
    }
    items
}

pub async fn scan(State(srv): S, Query(t): Query<Target>) -> ApiResult {
    let scanner = vulns::Scanner::find().ok_or_else(|| {
        ApiError(
            StatusCode::NOT_IMPLEMENTED,
            "No scanner found: install trivy or grype (or set PODLIGHT_SCANNER)".into(),
        )
    })?;
    let (kube, res) = {
        let c = srv.conn.read().await;
        (c.kube.clone(), t.resource(&c.resources)?)
    };
    if !containers::editable(&res.kind) {
        return Err(super::bad(format!("{} has no images to scan", res.kind)));
    }
    let name = t.name()?.to_string();
    let ns = super::ns_param(&t.ns).filter(|_| res.namespaced);
    let obj = kube.get_json(&res, ns.as_deref(), &name).await?;
    let images = containers::images(&obj, &res.kind);
    note_read(&kube.context, &format!("vulnerabilities {} {name}", res.kind), &explain(&images));
    let results = futures::future::join_all(images.iter().map(|i| vulns::scan(scanner, i))).await;
    let out: Vec<_> = images
        .iter()
        .zip(results)
        .map(|(image, r)| match r {
            Ok(mut v) => {
                v.sort_by(|a, b| vulns::rank(&a.severity).cmp(&vulns::rank(&b.severity)).then(a.id.cmp(&b.id)));
                v.dedup_by(|a, b| a.id == b.id && a.package == b.package);
                let rows: Vec<_> = v
                    .iter()
                    .map(|x| {
                        json!({
                            "severity": x.severity, "id": x.id, "package": x.package,
                            "installed": x.installed, "fixed": x.fixed, "title": x.title,
                        })
                    })
                    .collect();
                json!({ "image": image, "vulns": rows })
            }
            Err(e) => json!({ "image": image, "error": format!("{e:#}") }),
        })
        .collect();
    Ok(Json(json!({ "scanner": scanner.name(), "images": out })))
}
