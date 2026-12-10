//! The update check: at most once a day, ask GitHub for podlight's releases
//! and say when a newer one exists, with how to upgrade. Nothing about the
//! user or the cluster is sent; `update_check: false` or
//! `PODLIGHT_NO_UPDATE_CHECK=1` turns it off.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const REPO: &str = "wutiphong/podlight";
const API: &str = "https://api.github.com/repos/wutiphong/podlight/releases?per_page=20";
const TIMEOUT: Duration = Duration::from_secs(5);
/// How long a saved result is used before GitHub is asked again.
const FRESH_SECS: i64 = 24 * 3600;
const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// A newer release than the one running.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Update {
    /// `v0.1.0-alpha.15`.
    pub version: String,
    /// Its release page.
    pub url: String,
    /// How to upgrade: `brew upgrade podlight`, or the release page.
    pub hint: String,
}

/// Whether to check: not turned off in the config file or the environment.
pub fn enabled(config: Option<bool>) -> bool {
    let env_off = std::env::var("PODLIGHT_NO_UPDATE_CHECK").is_ok_and(|v| !v.is_empty() && v != "0");
    config != Some(false) && !env_off
}

/// A version as semver orders it: `0.1.0-alpha.9 < 0.1.0-alpha.14 < 0.1.0`.
#[derive(Debug, PartialEq, Eq)]
struct Version {
    core: [u64; 3],
    pre: Vec<Ident>,
}

/// A pre-release part: numbers order below words, as in semver.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Ident {
    Num(u64),
    Word(String),
}

impl Version {
    fn parse(v: &str) -> Option<Version> {
        let v = v.trim().trim_start_matches('v');
        let v = v.split('+').next()?;
        let (core, pre) = match v.split_once('-') {
            Some((_, "")) => return None,
            Some((c, p)) => (c, p),
            None => (v, ""),
        };
        let mut nums = core.split('.').map(|n| n.parse::<u64>().ok());
        let core = [nums.next()??, nums.next()??, nums.next()??];
        if nums.next().is_some() {
            return None;
        }
        let pre = if pre.is_empty() {
            Vec::new()
        } else {
            pre.split('.')
                .map(|p| match p.parse() {
                    Ok(n) => Some(Ident::Num(n)),
                    Err(_) if !p.is_empty() => Some(Ident::Word(p.to_string())),
                    Err(_) => None,
                })
                .collect::<Option<_>>()?
        };
        Some(Version { core, pre })
    }
}

impl Ord for Version {
    fn cmp(&self, o: &Self) -> Ordering {
        self.core.cmp(&o.core).then_with(|| match (self.pre.is_empty(), o.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            // A release is newer than its pre-releases.
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => self.pre.cmp(&o.pre),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Whether `a` is a newer version than `b`; never for one that does not parse.
pub fn newer(a: &str, b: &str) -> bool {
    matches!((Version::parse(a), Version::parse(b)), (Some(a), Some(b)) if a > b)
}

/// The newest release in GitHub's list: drafts skipped, and pre-releases
/// too while the running version is a stable one.
fn pick(releases: &Value, current: &str) -> Option<String> {
    let stable = Version::parse(current).is_some_and(|v| v.pre.is_empty());
    releases
        .as_array()?
        .iter()
        .filter(|r| r["draft"] != true && !(stable && r["prerelease"] == true))
        .filter_map(|r| r["tag_name"].as_str())
        .filter_map(|t| Version::parse(t).map(|v| (v, t)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, t)| t.to_string())
}

/// The last check, saved so that GitHub is asked at most once a day.
#[derive(Serialize, Deserialize)]
struct Saved {
    /// Unix seconds.
    checked: i64,
    /// The newest release then, if any.
    latest: Option<String>,
}

impl Saved {
    /// Younger than a day; a time in the future (a clock set back) is stale.
    fn fresh(&self, now: i64) -> bool {
        now >= self.checked && now - self.checked < FRESH_SECS
    }
}

fn saved_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))?;
    Some(base.join("podlight").join("update.json"))
}

fn read_saved(path: &Path) -> Option<Saved> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_saved(path: &Path, s: &Saved) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_vec(s) {
        let _ = std::fs::write(path, text);
    }
}

fn release_url(tag: &str) -> String {
    format!("https://github.com/{REPO}/releases/tag/{tag}")
}

/// How to upgrade the binary at `exe`: brew for a Homebrew install, else the release page.
fn hint(exe: &Path, tag: &str) -> String {
    if exe.to_string_lossy().contains("/Cellar/podlight/") { "brew upgrade podlight".into() } else { release_url(tag) }
}

/// What to tell the user, given the newest release known.
fn update_for(latest: Option<String>, current: &str, exe: &Path) -> Option<Update> {
    let latest = latest.filter(|l| newer(l, current))?;
    let tag = format!("v{}", latest.trim_start_matches('v'));
    Some(Update { url: release_url(&tag), hint: hint(exe, &tag), version: tag })
}

/// Check for a newer release, from the saved result when it is fresh.
/// Any failure (offline, a timeout, the rate limit) is `None`, said nowhere.
pub async fn check() -> Option<Update> {
    let now = jiff::Timestamp::now().as_second();
    let path = saved_path();
    let latest = match path.as_deref().and_then(read_saved).filter(|s| s.fresh(now)) {
        Some(s) => s.latest,
        None => {
            let latest = fetch().await.ok()?;
            if let Some(p) = &path {
                write_saved(p, &Saved { checked: now, latest: latest.clone() });
            }
            latest
        }
    };
    let exe = std::env::current_exe().and_then(|p| p.canonicalize()).unwrap_or_default();
    update_for(latest, CURRENT, &exe)
}

/// Ask GitHub for the releases; straight there, without the cluster's
/// settings, a token or anything about the user.
async fn fetch() -> Result<Option<String>> {
    use http_body_util::{BodyExt, Empty};
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let https = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls).https_only().enable_http1().build();
    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build::<_, Empty<bytes::Bytes>>(https);
    let req = http::Request::get(API)
        .header(http::header::USER_AGENT, format!("podlight/{CURRENT}"))
        .header(http::header::ACCEPT, "application/vnd.github+json")
        .body(Empty::new())?;
    let res = tokio::time::timeout(TIMEOUT, client.request(req)).await??;
    if !res.status().is_success() {
        bail!("GitHub answered {}", res.status());
    }
    let body = tokio::time::timeout(TIMEOUT, res.into_body().collect()).await??.to_bytes();
    Ok(pick(&serde_json::from_slice(&body)?, CURRENT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_in_order() {
        let order = ["0.1.0-alpha.9", "v0.1.0-alpha.14", "0.1.0-beta.1", "0.1.0", "0.1.1", "0.2.0", "1.0.0"];
        for w in order.windows(2) {
            assert!(newer(w[1], w[0]), "{} > {}", w[1], w[0]);
            assert!(!newer(w[0], w[1]), "{} < {}", w[0], w[1]);
        }
        assert!(!newer("0.1.0", "v0.1.0"));
        for bad in ["", "garbage", "1.2", "1.2.3.4", "1.2.x", "1.2.3-", "1.2.3-a..b"] {
            assert!(!newer(bad, "0.0.1"), "{bad}");
        }
    }

    #[test]
    fn picks_the_newest_release() {
        let list = json!([
            { "tag_name": "v0.2.0-alpha.1", "draft": true, "prerelease": true },
            { "tag_name": "v0.1.0-alpha.15", "draft": false, "prerelease": true },
            { "tag_name": "v0.1.0-alpha.9", "draft": false, "prerelease": true },
            { "tag_name": "v0.0.9", "draft": false, "prerelease": false },
            { "tag_name": "nightly", "draft": false, "prerelease": true },
        ]);
        assert_eq!(pick(&list, "0.1.0-alpha.14").as_deref(), Some("v0.1.0-alpha.15"));
        // A stable build only hears of stable releases.
        assert_eq!(pick(&list, "0.0.8").as_deref(), Some("v0.0.9"));
        assert_eq!(pick(&json!({"message": "rate limited"}), "0.1.0"), None);
    }

    #[test]
    fn saved_results_last_a_day() {
        let s = Saved { checked: 1_000_000, latest: None };
        assert!(s.fresh(1_000_000 + 3600));
        assert!(!s.fresh(1_000_000 + FRESH_SECS));
        assert!(!s.fresh(1_000_000 - 1), "a clock set back");
        let dir = std::env::temp_dir().join(format!("podlight-update-{}", std::process::id()));
        let path = dir.join("update.json");
        assert!(read_saved(&path).is_none(), "missing");
        write_saved(&path, &Saved { checked: 5, latest: Some("v1.0.0".into()) });
        assert_eq!(read_saved(&path).and_then(|s| s.latest).as_deref(), Some("v1.0.0"));
        std::fs::write(&path, "{broken").unwrap();
        assert!(read_saved(&path).is_none(), "broken");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upgrade_hint() {
        let brew = Path::new("/opt/homebrew/Cellar/podlight/0.1.0-alpha.14/bin/podlight");
        let u = update_for(Some("v0.1.0-alpha.15".into()), "0.1.0-alpha.14", brew).unwrap();
        assert_eq!(u.hint, "brew upgrade podlight");
        assert_eq!(u.url, "https://github.com/wutiphong/podlight/releases/tag/v0.1.0-alpha.15");
        let other = update_for(Some("0.1.0-alpha.15".into()), "0.1.0-alpha.14", Path::new("/usr/local/bin/podlight"));
        assert_eq!(other.unwrap().hint, "https://github.com/wutiphong/podlight/releases/tag/v0.1.0-alpha.15");
        assert_eq!(update_for(Some("v0.1.0-alpha.14".into()), "0.1.0-alpha.14", brew), None, "not newer");
        assert_eq!(update_for(None, "0.1.0-alpha.14", brew), None);
    }
}
