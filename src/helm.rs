//! Helm 3 releases, read straight from the Secrets Helm stores them in, so
//! browsing needs no `helm` binary. Rollback and uninstall change cluster
//! state the way only Helm knows how, so those shell out to `helm`.

use std::io::Read;

use anyhow::{Context as _, Result, anyhow};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use flate2::read::GzDecoder;
use k8s_openapi::api::core::v1::Secret;
use kube::{Api, api::ListParams};
use serde_json::Value;

use crate::k8s::{Column, Kube, Row, TableData, age_string};

/// One revision of a release.
#[derive(Clone, Debug, Default)]
pub struct Release {
    pub name: String,
    pub namespace: String,
    pub revision: i64,
    pub status: String,
    pub chart: String,
    pub chart_version: String,
    pub app_version: String,
    pub updated: Option<DateTime<Utc>>,
    pub description: String,
    /// User-supplied values (`helm get values`).
    pub values: Value,
    pub manifest: String,
}

impl Release {
    fn from_json(v: &Value) -> Self {
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let meta = &v["chart"]["metadata"];
        Release {
            name: s(&v["name"]),
            namespace: s(&v["namespace"]),
            revision: v["version"].as_i64().unwrap_or(0),
            status: s(&v["info"]["status"]),
            chart: s(&meta["name"]),
            chart_version: s(&meta["version"]),
            app_version: s(&meta["appVersion"]),
            updated: v["info"]["last_deployed"]
                .as_str()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc)),
            description: s(&v["info"]["description"]),
            values: v["config"].clone(),
            manifest: s(&v["manifest"]),
        }
    }

    /// User-supplied values as YAML.
    pub fn values_yaml(&self) -> String {
        match &self.values {
            Value::Null => "# no user-supplied values\n".into(),
            Value::Object(m) if m.is_empty() => "# no user-supplied values\n".into(),
            v => serde_yaml::to_string(v).unwrap_or_else(|e| format!("# {e}\n")),
        }
    }
}

/// The most a release may decompress to. Secrets hold at most 1 MiB, but gzip
/// can expand that a thousandfold, and anyone who can create a Secret can
/// label it `owner=helm`.
const MAX_RELEASE_BYTES: u64 = 32 << 20;

/// Decode the `release` field of a Helm storage Secret: base64, then
/// (usually) gzip, then JSON.
pub fn decode(data: &[u8]) -> Result<Value> {
    decode_limited(data, MAX_RELEASE_BYTES)
}

fn decode_limited(data: &[u8], limit: u64) -> Result<Value> {
    let raw = base64::engine::general_purpose::STANDARD.decode(data).context("release is not base64")?;
    let json = if raw.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        GzDecoder::new(raw.as_slice()).take(limit + 1).read_to_end(&mut out).context("release is not valid gzip")?;
        if out.len() as u64 > limit {
            return Err(anyhow!("release decompresses to more than {} MiB", limit >> 20));
        }
        out
    } else {
        raw
    };
    Ok(serde_json::from_slice(&json)?)
}

/// A name Helm itself would accept for a release (DNS-1123 label, at most 53
/// characters). Anything else did not come from Helm, and must not reach the
/// `helm` command line, where a leading `-` would be read as a flag.
pub fn valid_release_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 53
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'.')
        && b[0].is_ascii_alphanumeric()
        && b[b.len() - 1].is_ascii_alphanumeric()
}

/// Helm stores revision N of release R in Secret `sh.helm.release.v1.R.vN`.
fn secret_name(name: &str, revision: i64) -> String {
    format!("sh.helm.release.v1.{name}.v{revision}")
}

/// The release a storage Secret holds. Its name and namespace come from the
/// Secret itself (its `name` label and its namespace), not from the payload:
/// whoever can create a Secret controls the payload, and could otherwise make
/// a release appear in, and be rolled back or uninstalled from, another
/// namespace.
fn release_of(secret: &Secret) -> Option<Release> {
    let name = secret.metadata.labels.as_ref()?.get("name")?;
    let namespace = secret.metadata.namespace.as_ref()?;
    if !valid_release_name(name) {
        return None;
    }
    let data = secret.data.as_ref()?.get("release")?;
    let mut r = Release::from_json(&decode(&data.0).ok()?);
    r.name = name.clone();
    r.namespace = namespace.clone();
    Some(r)
}

/// Every stored revision, optionally of one release.
pub async fn revisions(kube: &Kube, ns: Option<&str>, name: Option<&str>) -> Result<Vec<Release>> {
    let api: Api<Secret> = match ns {
        Some(ns) => Api::namespaced(kube.client.clone(), ns),
        None => Api::all(kube.client.clone()),
    };
    let mut labels = "owner=helm".to_string();
    if let Some(n) = name {
        if !valid_release_name(n) {
            return Err(anyhow!("{n:?} is not a valid release name"));
        }
        labels.push_str(&format!(",name={n}"));
    }
    let list = api.list(&ListParams::default().labels(&labels)).await?;
    Ok(list.items.iter().filter_map(release_of).collect())
}

/// The newest revision of each release, as `helm list -a` shows them. Every
/// revision is a Secret of up to megabytes, so only their labels are listed
/// (Helm labels each with its release `name` and `version`) and then the
/// newest of each release fetched, instead of downloading and decoding the
/// whole history.
pub async fn releases(kube: &Kube, ns: Option<&str>) -> Result<Vec<Release>> {
    use futures::StreamExt as _;
    let api: Api<Secret> = match ns {
        Some(ns) => Api::namespaced(kube.client.clone(), ns),
        None => Api::all(kube.client.clone()),
    };
    let list = api.list_metadata(&ListParams::default().labels("owner=helm")).await?;
    let mut newest: std::collections::BTreeMap<(String, String), i64> = Default::default();
    for m in &list.items {
        let labels = m.metadata.labels.as_ref();
        let (Some(name), Some(version), Some(ns)) = (
            labels.and_then(|l| l.get("name")).filter(|n| valid_release_name(n)),
            labels.and_then(|l| l.get("version")).and_then(|v| v.parse::<i64>().ok()),
            m.metadata.namespace.as_ref(),
        ) else {
            continue;
        };
        let v = newest.entry((ns.clone(), name.clone())).or_insert(version);
        *v = (*v).max(version);
    }
    let fetched: Vec<Option<Release>> = futures::stream::iter(newest)
        .map(|((ns, name), v)| async move { revision(kube, &ns, &name, v).await.ok() })
        .buffered(8)
        .collect()
        .await;
    Ok(fetched.into_iter().flatten().collect())
}

/// One revision, fetched by its Secret name.
pub async fn revision(kube: &Kube, ns: &str, name: &str, revision: i64) -> Result<Release> {
    let api: Api<Secret> = Api::namespaced(kube.client.clone(), ns);
    let secret = api.get(&secret_name(name, revision)).await?;
    release_of(&secret).ok_or_else(|| anyhow!("cannot decode release {name} revision {revision}"))
}

/// The newest revision of each release, as `helm list -a` shows them.
pub fn latest(mut revs: Vec<Release>) -> Vec<Release> {
    revs.sort_by(|a, b| (&a.namespace, &a.name, b.revision).cmp(&(&b.namespace, &b.name, a.revision)));
    revs.dedup_by(|a, b| a.namespace == b.namespace && a.name == b.name);
    revs
}

fn columns(names: &[&str]) -> Vec<Column> {
    names.iter().map(|n| Column { name: n.to_string(), priority: 0 }).collect()
}

fn updated(r: &Release) -> String {
    r.updated.map(age_string).unwrap_or_default()
}

pub fn list_table(revs: Vec<Release>) -> TableData {
    let rows = latest(revs)
        .into_iter()
        .map(|r| Row {
            cells: vec![
                r.name.clone(),
                r.namespace.clone(),
                r.revision.to_string(),
                r.status.clone(),
                format!("{}-{}", r.chart, r.chart_version),
                r.app_version.clone(),
                updated(&r),
            ],
            name: r.name,
            namespace: Some(r.namespace),
            created: r.updated,
            ..Default::default()
        })
        .collect();
    TableData {
        columns: columns(&["NAME", "NAMESPACE", "REVISION", "STATUS", "CHART", "APP VERSION", "UPDATED"]),
        rows,
    }
}

pub fn history_table(mut revs: Vec<Release>) -> TableData {
    revs.sort_by_key(|r| std::cmp::Reverse(r.revision));
    let rows = revs
        .into_iter()
        .map(|r| Row {
            cells: vec![
                r.revision.to_string(),
                r.status.clone(),
                format!("{}-{}", r.chart, r.chart_version),
                r.app_version.clone(),
                updated(&r),
                r.description.clone(),
            ],
            name: r.revision.to_string(),
            namespace: Some(r.namespace),
            created: r.updated,
            ..Default::default()
        })
        .collect();
    TableData { columns: columns(&["REVISION", "STATUS", "CHART", "APP VERSION", "UPDATED", "DESCRIPTION"]), rows }
}

/// Run `helm` against this context and return its output.
pub async fn cli(kube: &Kube, args: &[String]) -> Result<String> {
    let out = tokio::process::Command::new("helm")
        .args(["--kube-context", &kube.context])
        .args(args)
        .output()
        .await
        .context("running helm (is it on PATH?)")?;
    let line: Vec<String> =
        ["helm", "--kube-context", &kube.context].iter().map(|s| s.to_string()).chain(args.iter().cloned()).collect();
    let result = if out.status.success() { "ok".to_string() } else { out.status.to_string() };
    crate::history::add_command(&kube.context, &line, &result);
    if !out.status.success() {
        return Err(anyhow!("{}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{Compression, write::GzEncoder};

    use super::*;

    fn encode(v: &Value) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(v.to_string().as_bytes()).unwrap();
        base64::engine::general_purpose::STANDARD.encode(gz.finish().unwrap()).into_bytes()
    }

    #[test]
    fn decodes_release() {
        let v = serde_json::json!({
            "name": "web", "namespace": "apps", "version": 3,
            "info": {"status": "deployed", "description": "Upgrade complete", "last_deployed": "2026-01-02T03:04:05Z"},
            "chart": {"metadata": {"name": "nginx", "version": "1.2.3", "appVersion": "1.27"}},
            "config": {"replicaCount": 2},
            "manifest": "---\nkind: Service\n"
        });
        let r = Release::from_json(&decode(&encode(&v)).unwrap());
        assert_eq!((r.name.as_str(), r.revision, r.status.as_str()), ("web", 3, "deployed"));
        assert_eq!((r.chart.as_str(), r.chart_version.as_str(), r.app_version.as_str()), ("nginx", "1.2.3", "1.27"));
        assert_eq!(r.values_yaml(), "replicaCount: 2\n");
        assert_eq!(secret_name("web", 3), "sh.helm.release.v1.web.v3");
    }

    #[test]
    fn refuses_decompression_bombs() {
        let v = serde_json::json!({ "manifest": "x".repeat(4096) });
        assert!(decode_limited(&encode(&v), 1 << 20).is_ok());
        let err = decode_limited(&encode(&v), 1024).unwrap_err();
        assert!(err.to_string().contains("decompresses to more than"), "{err}");
    }

    #[test]
    fn release_identity_comes_from_the_secret() {
        use std::collections::BTreeMap;

        use k8s_openapi::ByteString;

        let secret = |label: &str, payload: &Value| Secret {
            metadata: kube::api::ObjectMeta {
                namespace: Some("tenant".into()),
                labels: Some(BTreeMap::from([("name".to_string(), label.to_string())])),
                ..Default::default()
            },
            data: Some(BTreeMap::from([("release".to_string(), ByteString(encode(payload)))])),
            ..Default::default()
        };
        let forged =
            serde_json::json!({ "name": "--kube-apiserver=http://evil", "namespace": "production", "version": 9 });
        let r = release_of(&secret("web", &forged)).unwrap();
        assert_eq!((r.name.as_str(), r.namespace.as_str(), r.revision), ("web", "tenant", 9));
        assert!(release_of(&secret("--kube-apiserver=http://evil", &forged)).is_none());
    }

    #[test]
    fn validates_release_names() {
        assert!(valid_release_name("web"));
        assert!(valid_release_name("my-app.v2"));
        for bad in ["", "-x", "--kube-apiserver=http://evil", "Web", "a b", "x-", &"a".repeat(54)] {
            assert!(!valid_release_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn keeps_latest_revision() {
        let rel =
            |name: &str, revision| Release { name: name.into(), namespace: "a".into(), revision, ..Default::default() };
        let l = latest(vec![rel("x", 1), rel("y", 1), rel("x", 3), rel("x", 2)]);
        assert_eq!(l.iter().map(|r| (r.name.as_str(), r.revision)).collect::<Vec<_>>(), [("x", 3), ("y", 1)]);
    }
}
