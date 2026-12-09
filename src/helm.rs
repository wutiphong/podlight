//! Helm 3 releases, read straight from the Secrets Helm stores them in, so
//! browsing needs no `helm` binary. Install, upgrade, rollback, uninstall and
//! the chart repositories change state the way only Helm knows how, so those
//! shell out to `helm`.

use std::io::Read;

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use flate2::read::GzDecoder;
use jiff::Timestamp;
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
    pub updated: Option<Timestamp>,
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
            updated: v["info"]["last_deployed"].as_str().and_then(|t| t.parse::<Timestamp>().ok()),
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
    run(kube, args, None, true).await
}

/// [`cli`] with `input` on helm's stdin (values passed as `-f -`, so they
/// never sit in a file).
pub async fn cli_input(kube: &Kube, args: &[String], input: &str) -> Result<String> {
    run(kube, args, Some(input), true).await
}

/// Run `helm` on its local state only (repositories, chart search), without
/// `--kube-context`. Writes (`repo add`) are still recorded in the context's history.
pub async fn local(kube: &Kube, args: &[String]) -> Result<String> {
    run(kube, args, None, false).await
}

pub const NOT_ON_PATH: &str = "helm is not on PATH";

async fn run(kube: &Kube, args: &[String], input: Option<&str>, cluster: bool) -> Result<String> {
    use tokio::io::AsyncWriteExt as _;
    let mut line = vec!["helm".to_string()];
    if cluster {
        line.extend(["--kube-context".to_string(), kube.context.clone()]);
    }
    line.extend(args.iter().cloned());
    let mut cmd = tokio::process::Command::new(&line[0]);
    cmd.args(&line[1..])
        .stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Only reads may be cut short: a write killed halfway leaves the
        // release pending (when a web request or an MCP call is dropped).
        .kill_on_drop(matches!(args.first().map(String::as_str), Some("search" | "show")));
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(anyhow!(NOT_ON_PATH)),
        Err(e) => return Err(anyhow!("running helm: {e}")),
    };
    // Fed alongside the wait: helm may fail (a wrong chart) before it reads
    // stdin, and its own error matters more than the broken pipe.
    let feed = match (input, child.stdin.take()) {
        (Some(text), Some(mut stdin)) => {
            let text = text.to_string();
            Some(tokio::spawn(async move {
                let _ = stdin.write_all(text.as_bytes()).await;
            }))
        }
        _ => None,
    };
    let out = child.wait_with_output().await.context("running helm")?;
    if let Some(f) = feed {
        let _ = f.await;
    }
    let result = if out.status.success() { "ok".to_string() } else { out.status.to_string() };
    // Reads of the local state are not worth a history line; everything else is.
    if cluster
        || !matches!(args.first().map(String::as_str), Some("search" | "show"))
            && args.get(1).map(String::as_str) != Some("list")
    {
        crate::history::add_command(&kube.context, &line, &result);
    }
    if !out.status.success() {
        return Err(anyhow!("{}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A chart in one of the added repositories (`helm search repo -o json`).
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Chart {
    /// `repo/chart`.
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub description: String,
}

/// An added chart repository (`helm repo list -o json`).
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Repo {
    pub name: String,
    pub url: String,
}

/// helm says this, and fails, when there is nothing to list or search.
fn no_repos(e: &anyhow::Error) -> bool {
    let e = e.to_string();
    e.contains("no repositories")
}

/// The added repositories (none is an empty list, not an error).
pub async fn repos(kube: &Kube) -> Result<Vec<Repo>> {
    match local(kube, &["repo", "list", "-o", "json"].map(String::from)).await {
        Ok(out) => parse_json_list(&out),
        Err(e) if no_repos(&e) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Charts whose name or description holds `term` (every chart when empty),
/// newest version of each; with `versions`, every version.
pub async fn search(kube: &Kube, term: &str, versions: bool) -> Result<Vec<Chart>> {
    let mut args = vec!["search".to_string(), "repo".into(), "-o".into(), "json".into()];
    if versions {
        args.push("--versions".into());
    }
    if !term.is_empty() {
        args.extend(["--".into(), term.into()]);
    }
    match local(kube, &args).await {
        Ok(out) => parse_json_list(&out),
        Err(e) if no_repos(&e) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Every version of `chart` (`repo/chart`), newest first, as helm lists them.
pub async fn versions(kube: &Kube, chart: &str) -> Result<Vec<Chart>> {
    let short = chart.rsplit('/').next().unwrap_or(chart);
    Ok(search(kube, short, true).await?.into_iter().filter(|c| c.name == chart).collect())
}

/// A chart's default values.
pub async fn show_values(kube: &Kube, chart: &str, version: Option<&str>) -> Result<String> {
    let mut args = vec!["show".to_string(), "values".into()];
    if let Some(v) = version.filter(|v| !v.is_empty()) {
        args.extend(["--version".into(), v.into()]);
    }
    args.extend(["--".into(), chart.into()]);
    local(kube, &args).await
}

fn parse_json_list<T: serde::de::DeserializeOwned>(out: &str) -> Result<Vec<T>> {
    if out.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(out).context("reading helm's JSON output")
}

/// The `repo/chart` references for a release's chart: one per added
/// repository that has a chart of that name (the release does not record
/// which repository it came from).
pub fn chart_refs(hits: &[Chart], chart: &str) -> Vec<String> {
    let mut refs: Vec<String> = Vec::new();
    for c in hits.iter().filter(|c| c.name.rsplit_once('/').is_some_and(|(_, n)| n == chart)) {
        if !refs.contains(&c.name) {
            refs.push(c.name.clone());
        }
    }
    refs
}

/// The repositories that have `chart`, as `repo/chart`.
pub async fn find_chart(kube: &Kube, chart: &str) -> Result<Vec<String>> {
    Ok(chart_refs(&search(kube, chart, false).await?, chart))
}

/// A release status during which helm refuses another operation.
pub fn busy(status: &str) -> bool {
    status.starts_with("pending-")
}

/// What `helm install` / `helm upgrade` is asked to do.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub install: bool,
    pub ns: String,
    pub name: String,
    /// `repo/chart`, `oci://...`, a path or a URL.
    pub chart: String,
    /// Empty: the newest (install) or helm's default.
    pub version: String,
    /// The values, in full (they replace the release's current ones).
    pub values: String,
}

impl Change {
    /// The arguments after `helm --kube-context X`; values come on stdin (`-f -`).
    pub fn args(&self) -> Result<Vec<String>> {
        if !valid_release_name(&self.name) {
            return Err(anyhow!(
                "{:?} is not a valid release name (lowercase letters, digits, - and ., at most 53)",
                self.name
            ));
        }
        if self.ns.is_empty() || self.ns.starts_with('-') {
            return Err(anyhow!("a namespace is needed"));
        }
        if self.chart.trim().is_empty() {
            return Err(anyhow!("a chart is needed"));
        }
        let mut a = vec![if self.install { "install" } else { "upgrade" }.to_string(), "-n".into(), self.ns.clone()];
        if self.install {
            // Harmless when the namespace exists.
            a.push("--create-namespace".into());
        } else {
            // The values given are complete: without this, helm keeps the old
            // ones when the new ones are empty.
            a.push("--reset-values".into());
        }
        if !self.version.is_empty() {
            a.extend(["--version".into(), self.version.clone()]);
        }
        // `--` ends the flags, so neither the name nor the chart can be read as one.
        a.extend(["-f".into(), "-".into(), "--".into(), self.name.clone(), self.chart.trim().to_string()]);
        Ok(a)
    }

    /// The command as a person would type it (for confirms and ctrl-k).
    pub fn command(&self, context: &str) -> String {
        let args = self.args().unwrap_or_default();
        let mut line = format!("helm --kube-context {} ", crate::explain::q(context));
        line.push_str(
            &args
                .iter()
                .map(|a| if a == "-" { "values.yaml".to_string() } else { crate::explain::q(a) })
                .collect::<Vec<_>>()
                .join(" "),
        );
        line
    }

    /// Run it: the flash text on success.
    pub async fn run(&self, kube: &Kube) -> Result<String> {
        let values = check_values(&self.values)?;
        cli_input(kube, &self.args()?, &values).await?;
        let verb = if self.install { "Installed" } else { "Upgraded" };
        Ok(format!("{verb} {} in {}", self.name, self.ns))
    }
}

/// The biggest values text accepted (the API server takes 1 MiB per release
/// Secret, compressed, so real ones are far smaller).
const MAX_VALUES: usize = 4 << 20;
/// The most `[` and `{` in a values text.
const MAX_VALUE_BRACKETS: usize = 8192;

/// Values must parse as a YAML mapping (or be empty); returns them as given.
pub fn check_values(text: &str) -> Result<String> {
    // serde_yaml slows with the square of `[`/`{` nesting: cap the text and
    // every bracket in it before it parses (real values files have hundreds).
    if text.len() > MAX_VALUES {
        bail!("the values are {} bytes; the limit is {MAX_VALUES}", text.len());
    }
    let brackets = text.bytes().filter(|b| matches!(b, b'[' | b'{')).count();
    if brackets > MAX_VALUE_BRACKETS {
        bail!("the values have {brackets} [ and {{; the limit is {MAX_VALUE_BRACKETS}");
    }
    match serde_yaml::from_str::<serde_yaml::Value>(text) {
        Ok(serde_yaml::Value::Mapping(_) | serde_yaml::Value::Null) => Ok(text.to_string()),
        Ok(_) => Err(anyhow!("the values must be a YAML mapping (key: value)")),
        Err(e) => Err(anyhow!("the values are not valid YAML: {e}")),
    }
}

/// Add a chart repository.
pub async fn repo_add(kube: &Kube, name: &str, url: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('-') || name.contains('/') {
        return Err(anyhow!("{name:?} is not a repository name"));
    }
    // OCI registries are not repositories: their charts are used as `oci://` references.
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(anyhow!("{url:?} is not a repository URL (http:// or https://)"));
    }
    local(kube, &["repo", "add", "--", name, url].map(String::from)).await.map(|_| ())
}

/// Remove a chart repository.
pub async fn repo_remove(kube: &Kube, name: &str) -> Result<()> {
    local(kube, &["repo", "remove", "--", name].map(String::from)).await.map(|_| ())
}

/// Fetch the newest index of every repository.
pub async fn repo_update(kube: &Kube) -> Result<()> {
    local(kube, &["repo", "update"].map(String::from)).await.map(|_| ())
}

/// The charts view.
pub fn charts_table(charts: Vec<Chart>) -> TableData {
    let rows = charts
        .into_iter()
        .map(|c| Row {
            cells: vec![c.name.clone(), c.version, c.app_version, c.description],
            name: c.name,
            ..Default::default()
        })
        .collect();
    TableData { columns: columns(&["NAME", "CHART VERSION", "APP VERSION", "DESCRIPTION"]), rows }
}

/// The versions view; the release's current version is marked.
pub fn versions_table(charts: Vec<Chart>, current: &str) -> TableData {
    let rows = charts
        .into_iter()
        .map(|c| {
            let mark = if c.version == current { "current" } else { "" };
            // Every row has the same chart, so the version names it.
            Row {
                cells: vec![c.name, c.version.clone(), c.app_version, mark.into()],
                name: c.version,
                ..Default::default()
            }
        })
        .collect();
    TableData { columns: columns(&["CHART", "VERSION", "APP VERSION", "NOW"]), rows }
}

/// The repositories view.
pub fn repos_table(repos: Vec<Repo>) -> TableData {
    let rows = repos
        .into_iter()
        .map(|r| Row { cells: vec![r.name.clone(), r.url], name: r.name, ..Default::default() })
        .collect();
    TableData { columns: columns(&["NAME", "URL"]), rows }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{Compression, write::GzEncoder};

    use super::*;

    fn change(install: bool, name: &str, chart: &str, version: &str) -> Change {
        Change {
            install,
            ns: "apps".into(),
            name: name.into(),
            chart: chart.into(),
            version: version.into(),
            values: String::new(),
        }
    }

    #[test]
    fn install_and_upgrade_arguments() {
        assert_eq!(
            change(true, "web", "bitnami/nginx", "15.0.0").args().unwrap(),
            [
                "install",
                "-n",
                "apps",
                "--create-namespace",
                "--version",
                "15.0.0",
                "-f",
                "-",
                "--",
                "web",
                "bitnami/nginx"
            ]
        );
        assert_eq!(
            change(false, "web", "oci://r.io/c/nginx", "").args().unwrap(),
            ["upgrade", "-n", "apps", "--reset-values", "-f", "-", "--", "web", "oci://r.io/c/nginx"]
        );
        assert!(change(true, "--set=x", "bitnami/nginx", "").args().is_err());
        assert!(change(true, "Web", "bitnami/nginx", "").args().is_err());
        assert!(change(true, "web", " ", "").args().is_err());
        let mut c = change(false, "web", "a/b", "1");
        c.ns = "-n".into();
        assert!(c.args().is_err());
        assert_eq!(
            change(false, "web", "a/b", "1").command("kind"),
            "helm --kube-context kind upgrade -n apps --reset-values --version 1 -f values.yaml -- web a/b"
        );
    }

    #[test]
    fn values_must_be_a_mapping() {
        assert!(check_values("replicaCount: 2\nimage:\n  tag: x\n").is_ok());
        assert!(check_values("# no user-supplied values\n").is_ok());
        assert!(check_values("").is_ok());
        assert!(check_values("- a\n- b\n").is_err());
        assert!(check_values("a: [1\n").is_err());
    }

    #[test]
    fn finds_the_repositories_of_a_chart() {
        let out = r#"[{"name":"bitnami/nginx","version":"15.0.0","app_version":"1.25","description":"NGINX"},
            {"name":"other/nginx","version":"1.0.0","app_version":"","description":""},
            {"name":"bitnami/nginx-ingress","version":"2.0.0","app_version":"","description":"no"}]"#;
        let hits: Vec<Chart> = parse_json_list(out).unwrap();
        assert_eq!(chart_refs(&hits, "nginx"), ["bitnami/nginx", "other/nginx"]);
        assert_eq!(chart_refs(&hits[..1], "nginx"), ["bitnami/nginx"]);
        assert!(chart_refs(&hits, "redis").is_empty());
        let repos: Vec<Repo> =
            parse_json_list(r#"[{"name":"bitnami","url":"https://charts.bitnami.com/bitnami"}]"#).unwrap();
        assert_eq!(repos[0].name, "bitnami");
        assert!(parse_json_list::<Repo>("").unwrap().is_empty());
        assert!(busy("pending-upgrade") && !busy("deployed"));
    }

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
