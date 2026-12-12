//! The update check: at most every six hours, ask GitHub for podlight's releases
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
const FRESH_SECS: i64 = 6 * 3600;
/// How often (wall-clock seconds) a process that stays open calls [`check`]
/// again. Most calls end at the answer it keeps or the saved one; a failed
/// check is retried then.
const RECHECK_SECS: i64 = 3600;

/// Wall-clock seconds, which keep counting while a laptop sleeps.
pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Whether a process that last asked at `asked` (or never) should call
/// [`check`] again; a time in the future (a clock set back) is due too.
pub fn due(asked: Option<i64>, now: i64) -> bool {
    asked.is_none_or(|t| now < t || now - t >= RECHECK_SECS)
}

/// How often (seconds) a process that stays open reads `update_check` from
/// the config file again.
const SWITCH_READ_SECS: i64 = 60;

/// `update_check` in the config file, followed by a process that stays open
/// (the terminal UI, the web server): the file is read again each minute.
/// Only that line is read, so a mistake elsewhere in the file does not turn
/// the check back on; a file that is not YAML keeps the last value read
/// (and starts off), so a check turned off stays off.
#[derive(Debug, Clone)]
pub struct Switch {
    file_on: bool,
    read_at: Option<i64>,
}

impl Switch {
    /// Read from the file at start; off when it is not YAML.
    pub fn read_at_start(path: Option<&Path>, now: i64) -> Self {
        let mut s = Switch { file_on: false, read_at: Some(now) };
        s.read(crate::config::Config::read_update_check(path));
        s
    }

    /// The last value read, the environment included.
    pub fn is_on(&self) -> bool {
        enabled(Some(self.file_on))
    }

    /// Read the file again if a minute has passed (or the clock went back),
    /// then [`Switch::is_on`].
    pub fn on(&mut self, path: Option<&Path>, now: i64) -> bool {
        if self.read_at.is_none_or(|t| now < t || now - t >= SWITCH_READ_SECS) {
            self.read_at = Some(now);
            self.read(crate::config::Config::read_update_check(path));
        }
        self.is_on()
    }

    fn read(&mut self, read: Result<Option<bool>>) {
        if let Ok(update_check) = read {
            self.file_on = update_check != Some(false);
        }
    }
}

/// Whether a new answer is news to say in a flash: an update, and not the
/// version already said.
pub fn news(said: Option<&str>, new: Option<&Update>) -> bool {
    new.is_some_and(|n| said != Some(n.version.as_str()))
}
const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// A newer release than the one running.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Update {
    /// `v0.1.0-alpha.15`.
    pub version: String,
    /// Its release page.
    pub url: String,
    /// How to upgrade: `brew upgrade podlight`, `cargo install ...`, or the release page.
    pub hint: String,
}

/// Whether to check: not turned off in the config file or the environment.
pub fn enabled(config: Option<bool>) -> bool {
    let env_off = std::env::var("PODLIGHT_NO_UPDATE_CHECK").is_ok_and(|v| !matches!(v.as_str(), "" | "0" | "false"));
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

/// The newest release in GitHub's list, drafts skipped, and pre-releases
/// counted only when `pre` (for a build that is a pre-release itself).
fn pick(releases: &Value, pre: bool) -> Option<String> {
    releases
        .as_array()?
        .iter()
        .filter(|r| r["draft"] != true && (pre || r["prerelease"] != true))
        .filter_map(|r| r["tag_name"].as_str())
        .filter_map(|t| Version::parse(t).map(|v| (v, t)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, t)| t.to_string())
}

/// The last check, saved so that GitHub is asked at most every six hours. Both
/// answers are kept, so a stable build can use a pre-release build's check
/// (and the other way round) without hearing of the wrong kind of release.
#[derive(Serialize, Deserialize)]
struct Saved {
    /// The file's format; required, so the one before it (without) is asked again.
    v: u32,
    /// Unix seconds.
    checked: i64,
    /// The newest stable release then, if any.
    stable: Option<String>,
    /// The newest release counting pre-releases.
    any: Option<String>,
    /// The version that checked. A newer one (just upgraded) asks again, so a
    /// release out since the last check is not hidden until it expires.
    #[serde(default)]
    by: Option<String>,
}

impl Saved {
    /// Checked less than six hours ago by this version or a newer one (an
    /// older second install keeps it); a time in the future (a clock set
    /// back) is stale.
    fn fresh(&self, now: i64, current: &str) -> bool {
        let by = self.by.as_deref().and_then(Version::parse);
        let by_newer_or_same = by.zip(Version::parse(current)).is_some_and(|(by, cur)| cur <= by);
        now >= self.checked && now - self.checked < FRESH_SECS && by_newer_or_same
    }

    /// The answer for a build of `current`.
    fn latest_for(self, current: &str) -> Option<String> {
        if is_pre(current) { self.any } else { self.stable }
    }
}

fn is_pre(version: &str) -> bool {
    Version::parse(version).is_some_and(|v| !v.pre.is_empty())
}

fn saved_path() -> Option<PathBuf> {
    crate::mcp::log::state_dir().map(|d| d.join("update.json"))
}

fn read_saved(path: &Path) -> Option<Saved> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Written as the other state files are: the directory 0700, the file 0600.
fn write_saved(path: &Path, s: &Saved) {
    if let Ok(text) = serde_json::to_string(s) {
        let _ = crate::mcp::write_private(&path.to_path_buf(), &text);
    }
}

fn release_url(tag: &str) -> String {
    format!("https://github.com/{REPO}/releases/tag/{tag}")
}

/// Where `cargo install` puts binaries: `$CARGO_HOME/bin`, else `~/.cargo/bin`.
fn cargo_bin() -> Option<PathBuf> {
    let home = std::env::var_os("CARGO_HOME").filter(|h| !h.is_empty()).map(PathBuf::from).or_else(|| {
        let user = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|h| !h.is_empty())?;
        Some(PathBuf::from(user).join(".cargo"))
    })?;
    Some(home.join("bin"))
}

/// How to upgrade the binary at `exe`: brew for a Homebrew install, cargo
/// for one in Cargo's bin folder (`cargo_bin`), else the release page.
fn hint(exe: &Path, tag: &str, cargo_bin: Option<&Path>) -> String {
    if exe.to_string_lossy().contains("/Cellar/podlight/") {
        return "brew upgrade podlight".into();
    }
    let dir = exe.parent();
    let in_cargo =
        cargo_bin.is_some_and(|bin| dir == Some(bin) || dir.zip(bin.canonicalize().ok()).is_some_and(|(d, b)| d == b));
    if !in_cargo {
        return release_url(tag);
    }
    // Cargo skips pre-releases unless the version is named.
    match Version::parse(tag) {
        Some(v) if !v.pre.is_empty() => {
            format!("cargo install podlight --locked --version {}", tag.trim_start_matches('v'))
        }
        _ => "cargo install podlight --locked".into(),
    }
}

/// What to tell the user, given the newest release known.
fn update_for(latest: Option<String>, current: &str, exe: &Path, cargo_bin: Option<&Path>) -> Option<Update> {
    let latest = latest.filter(|l| newer(l, current))?;
    let tag = format!("v{}", latest.trim_start_matches('v'));
    Some(Update { url: release_url(&tag), hint: hint(exe, &tag, cargo_bin), version: tag })
}

/// The last answer, shared by everything in this process (the terminal UI
/// and its web server), with when GitHub gave it (wall-clock seconds, so a
/// laptop's sleep counts; for a saved result, when it was saved). Only an answer is kept: after a failure (offline at
/// launch), the next call tries again. The lock also makes callers at the
/// same moment wait for one check.
static CHECKED: tokio::sync::Mutex<Option<(i64, Option<Update>)>> = tokio::sync::Mutex::const_new(None);

/// The kept answer while GitHub gave it less than six hours ago.
fn kept_answer(kept: &Option<(i64, Option<Update>)>, now: i64) -> Option<Option<Update>> {
    kept.as_ref().filter(|(at, _)| now >= *at && now - at < FRESH_SECS).map(|(_, u)| u.clone())
}

/// Check for a newer release: the answer kept in this process while it is
/// younger than six hours, else the saved result when it is fresh, else
/// GitHub. A failure (offline, a timeout, the rate limit) is said nowhere
/// and gives the last answer, if any.
pub async fn check() -> Option<Update> {
    let mut kept = CHECKED.lock().await;
    if let Some(update) = kept_answer(&kept, now()) {
        return update;
    }
    match check_once().await {
        Ok((at, update)) => {
            *kept = Some((at, update.clone()));
            update
        }
        Err(()) => kept.as_ref().and_then(|(_, u)| u.clone()),
    }
}

/// The answer, with when GitHub gave it.
async fn check_once() -> Result<(i64, Option<Update>), ()> {
    let now = now();
    let path = saved_path();
    let read = path.clone();
    let saved = tokio::task::spawn_blocking(move || read.as_deref().and_then(read_saved)).await.ok().flatten();
    let (at, latest) = match saved.filter(|s| s.fresh(now, CURRENT)) {
        Some(s) => (s.checked, s.latest_for(CURRENT)),
        None => {
            // One limit for all of it, the system's certificates included.
            let (stable, any) = tokio::time::timeout(TIMEOUT, fetch()).await.map_err(|_| ())?.map_err(|_| ())?;
            let saved = Saved { v: 1, checked: now, stable, any, by: Some(CURRENT.into()) };
            let latest = if is_pre(CURRENT) { saved.any.clone() } else { saved.stable.clone() };
            if let Some(p) = path {
                let _ = tokio::task::spawn_blocking(move || write_saved(&p, &saved)).await;
            }
            (now, latest)
        }
    };
    let exe = std::env::current_exe().and_then(|p| p.canonicalize()).unwrap_or_default();
    Ok((at, update_for(latest, CURRENT, &exe, cargo_bin().as_deref())))
}

/// Ask GitHub for the releases; straight there, without the cluster's
/// settings, a token or anything about the user.
/// The newest stable release, and the newest counting pre-releases.
async fn fetch() -> Result<(Option<String>, Option<String>)> {
    use http_body_util::{BodyExt, Empty};
    // Reading the system's certificates can take a while (the macOS keychain).
    let certs = tokio::task::spawn_blocking(|| rustls_native_certs::load_native_certs().certs).await?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in certs {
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
    let list: Value = serde_json::from_slice(&body)?;
    Ok((pick(&list, false), pick(&list, true)))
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
        assert_eq!(pick(&list, true).as_deref(), Some("v0.1.0-alpha.15"));
        // A stable build only hears of stable releases, even from a result a pre-release build saved.
        assert_eq!(pick(&list, false).as_deref(), Some("v0.0.9"));
        assert_eq!(pick(&json!({"message": "rate limited"}), true), None);
        let saved =
            || Saved { v: 1, checked: 0, stable: Some("v0.0.9".into()), any: Some("v0.1.0-alpha.15".into()), by: None };
        assert_eq!(saved().latest_for("0.0.8").as_deref(), Some("v0.0.9"));
        assert_eq!(saved().latest_for("0.1.0-alpha.14").as_deref(), Some("v0.1.0-alpha.15"));
    }

    #[test]
    fn the_switch_follows_the_file() {
        if !enabled(None) {
            return; // PODLIGHT_NO_UPDATE_CHECK set where the tests run
        }
        let mut s = Switch { file_on: false, read_at: Some(100) };
        assert!(!s.is_on());
        s.read(Ok(None));
        assert!(s.is_on(), "the line removed");
        s.read(Ok(Some(false)));
        s.read(Err(anyhow::anyhow!("a typo")));
        assert!(!s.is_on(), "a broken file keeps the check off");
        // Read again each minute, or when the clock went back.
        let dir = std::env::temp_dir().join(format!("podlight-switch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        // Only the line is read: a bad hotkey does not turn the check on.
        std::fs::write(&path, "update_check: false\nhotkeys: {\"ctrl-??\": pods}\n").unwrap();
        assert!(crate::config::Config::read(Some(&path)).is_err());
        assert!(!Switch::read_at_start(Some(&path), 100).is_on());
        std::fs::write(&path, "update_check: [\n").unwrap();
        assert!(!Switch::read_at_start(Some(&path), 100).is_on(), "not YAML: off");
        assert!(Switch::read_at_start(Some(&dir.join("missing.yaml")), 100).is_on());
        std::fs::write(&path, "update_check: true\n").unwrap();
        let mut s = Switch { file_on: false, read_at: Some(100) };
        assert!(!s.on(Some(&path), 100 + SWITCH_READ_SECS - 1), "not read yet");
        assert!(s.on(Some(&path), 100 + SWITCH_READ_SECS));
        std::fs::write(&path, "update_check: false\n").unwrap();
        assert!(!s.on(Some(&path), 99));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_open_process_checks_again() {
        let u = |v: &str| Update { version: v.into(), url: String::new(), hint: String::new() };
        // Asked again every hour, and at once when never asked or the clock went back.
        assert!(due(None, 100));
        assert!(!due(Some(100), 100 + RECHECK_SECS - 1));
        assert!(due(Some(100), 100 + RECHECK_SECS));
        assert!(due(Some(100), 99));
        // The answer is kept for six hours of wall-clock time.
        let kept = Some((1_000, Some(u("v1.0.0"))));
        assert_eq!(kept_answer(&kept, 1_000 + FRESH_SECS - 1), Some(Some(u("v1.0.0"))));
        assert_eq!(kept_answer(&kept, 1_000 + FRESH_SECS), None);
        assert_eq!(kept_answer(&kept, 999), None);
        assert_eq!(kept_answer(&None, 1_000), None);
        // The flash: said for a new version, not again for the same one.
        assert!(news(None, Some(&u("v1.0.0"))));
        assert!(!news(Some("v1.0.0"), Some(&u("v1.0.0"))));
        assert!(news(Some("v1.0.0"), Some(&u("v1.0.1"))));
        assert!(!news(Some("v1.0.0"), None));
    }

    #[test]
    fn saved_results_last_six_hours() {
        let s = Saved { v: 1, checked: 1_000_000, stable: None, any: None, by: Some("0.1.0-alpha.17".into()) };
        assert!(s.fresh(1_000_000 + 3600, "0.1.0-alpha.17"));
        assert!(!s.fresh(1_000_000 + FRESH_SECS, "0.1.0-alpha.17"));
        assert!(!s.fresh(1_000_000 - 1, "0.1.0-alpha.17"), "a clock set back");
        assert!(!s.fresh(1_000_000 + 3600, "0.1.0-alpha.18"), "checked before an upgrade");
        assert!(s.fresh(1_000_000 + 3600, "0.1.0-alpha.16"), "checked by a newer install");
        let odd =
            Saved { by: Some("dev".into()), ..Saved { v: 1, checked: 1_000_000, stable: None, any: None, by: None } };
        assert!(!odd.fresh(1_000_000 + 3600, "0.1.0-alpha.17"), "a version that does not parse");
        let old = Saved { by: None, ..s };
        assert!(!old.fresh(1_000_000 + 3600, "0.1.0-alpha.17"), "saved before the version was");
        let dir = std::env::temp_dir().join(format!("podlight-update-{}", std::process::id()));
        let path = dir.join("update.json");
        assert!(read_saved(&path).is_none(), "missing");
        write_saved(&path, &Saved { v: 1, checked: 5, stable: Some("v1.0.0".into()), any: None, by: None });
        assert_eq!(read_saved(&path).and_then(|s| s.stable).as_deref(), Some("v1.0.0"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // A field added later is fine; the format before `v` is asked again.
        std::fs::write(&path, r#"{"v":1,"checked":5,"stable":null,"any":null,"etag":"x"}"#).unwrap();
        assert!(read_saved(&path).is_some(), "newer fields");
        std::fs::write(&path, r#"{"checked":5,"latest":"v1.0.0"}"#).unwrap();
        assert!(read_saved(&path).is_none(), "old format");
        std::fs::write(&path, "{broken").unwrap();
        assert!(read_saved(&path).is_none(), "broken");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upgrade_hint() {
        let brew = Path::new("/opt/homebrew/Cellar/podlight/0.1.0-alpha.14/bin/podlight");
        let bin = Some(Path::new("/home/me/.cargo/bin"));
        let u = update_for(Some("v0.1.0-alpha.15".into()), "0.1.0-alpha.14", brew, bin).unwrap();
        assert_eq!(u.hint, "brew upgrade podlight");
        assert_eq!(u.url, "https://github.com/wutiphong/podlight/releases/tag/v0.1.0-alpha.15");
        let other =
            update_for(Some("0.1.0-alpha.15".into()), "0.1.0-alpha.14", Path::new("/usr/local/bin/podlight"), bin);
        assert_eq!(other.unwrap().hint, "https://github.com/wutiphong/podlight/releases/tag/v0.1.0-alpha.15");
        assert_eq!(update_for(Some("v0.1.0-alpha.14".into()), "0.1.0-alpha.14", brew, bin), None, "not newer");
        assert_eq!(update_for(None, "0.1.0-alpha.14", brew, bin), None);
    }

    #[test]
    fn cargo_hint() {
        let exe = Path::new("/home/me/.cargo/bin/podlight");
        let bin = Some(Path::new("/home/me/.cargo/bin"));
        let hint_for =
            |latest: &str, exe: &Path, bin| update_for(Some(latest.into()), "0.1.0-alpha.20", exe, bin).unwrap().hint;
        assert_eq!(hint_for("v0.1.0-alpha.21", exe, bin), "cargo install podlight --locked --version 0.1.0-alpha.21");
        assert_eq!(hint_for("v0.1.0", exe, bin), "cargo install podlight --locked");
        let custom = Path::new("/opt/cargo/bin/podlight");
        assert_eq!(hint_for("v0.1.0", custom, Some(Path::new("/opt/cargo/bin"))), "cargo install podlight --locked");
        assert_eq!(hint_for("v0.1.0", custom, bin), "https://github.com/wutiphong/podlight/releases/tag/v0.1.0");
        assert_eq!(hint_for("v0.1.0", exe, None), "https://github.com/wutiphong/podlight/releases/tag/v0.1.0");
        let brew = Path::new("/home/linuxbrew/.linuxbrew/Cellar/podlight/0.1.0/bin/podlight");
        assert_eq!(hint_for("v0.1.1", brew, bin), "brew upgrade podlight");
    }
}
