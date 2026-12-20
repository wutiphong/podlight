//! Notifications: new Warning events (crash loops, failed mounts, evictions)
//! in the namespace on screen, told through the terminal bell, the terminal's
//! own notification (OSC 9) or the desktop's notifier.
//!
//! The rules (which reasons, grouping, the text) are here as plain functions
//! and [`Grouper`]; [`watch`] is the thin loop that reads the events.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use futures::{AsyncBufReadExt, StreamExt};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::Value;

use crate::k8s::{Kube, encode};

/// The `notify:` setting.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    /// The terminal bell (BEL).
    Bell,
    /// The terminal's notification escape, OSC 9.
    Terminal,
    /// The local notifier: osascript on macOS, notify-send on Linux.
    Desktop,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Off, Mode::Bell, Mode::Terminal, Mode::Desktop];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Bell => "bell",
            Mode::Terminal => "terminal",
            Mode::Desktop => "desktop",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.name() == s)
    }
}

/// The reasons that notify; the others are too frequent to be useful.
pub const REASONS: [&str; 9] = [
    "BackOff",
    "Failed",
    "FailedScheduling",
    "FailedMount",
    "Unhealthy",
    "Evicted",
    "OOMKilling",
    "FailedCreate",
    "NodeNotReady",
];

/// One object and reason notify at most once in this long.
pub const REPEAT: Duration = Duration::from_secs(10 * 60);
/// At most one notification in this long; more are joined.
pub const JOIN: Duration = Duration::from_secs(15);
/// The longest notification text, in characters.
pub const MAX_TEXT: usize = 200;

pub fn notifies(reason: &str) -> bool {
    REASONS.contains(&reason)
}

/// A Warning event worth telling.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub namespace: String,
    pub kind: String,
    pub name: String,
    pub reason: String,
    pub message: String,
    pub time: Option<Timestamp>,
}

impl Problem {
    /// From a core/v1 Event.
    pub fn from_event(e: &Value) -> Option<Problem> {
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let obj = &e["involvedObject"];
        let name = s(&obj["name"]);
        if name.is_empty() {
            return None;
        }
        let namespace =
            Some(s(&obj["namespace"])).filter(|n| !n.is_empty()).unwrap_or_else(|| s(&e["metadata"]["namespace"]));
        Some(Problem {
            namespace,
            kind: s(&obj["kind"]),
            name,
            reason: s(&e["reason"]),
            message: s(&e["message"]),
            time: crate::events::event_time(e),
        })
    }

    fn key(&self) -> (String, String, String, String) {
        (self.namespace.clone(), self.kind.clone(), self.name.clone(), self.reason.clone())
    }
}

/// Decides what to tell and when: only the reasons that notify, only events
/// since `since`, one per object and reason every [`REPEAT`], and at most one
/// notification every [`JOIN`].
#[derive(Debug)]
pub struct Grouper {
    since: Timestamp,
    seen: HashMap<(String, String, String, String), Instant>,
    pending: Vec<Problem>,
    last_sent: Option<Instant>,
}

impl Grouper {
    pub fn new(since: Timestamp) -> Self {
        Grouper { since, seen: HashMap::new(), pending: Vec::new(), last_sent: None }
    }

    /// Events before `since` no longer count (the watch started again). What
    /// was told stays told; what was waiting is dropped and forgotten, so the
    /// next event of it is told.
    pub fn restart(&mut self, since: Timestamp) {
        self.since = since;
        for p in self.pending.drain(..) {
            self.seen.remove(&p.key());
        }
    }

    /// Take an event; true when it will be told.
    pub fn add(&mut self, p: Problem, now: Instant) -> bool {
        if !notifies(&p.reason) || p.time.is_none_or(|t| t < self.since) {
            return false;
        }
        self.seen.retain(|_, at| now.duration_since(*at) < REPEAT);
        let key = p.key();
        if self.seen.contains_key(&key) {
            return false;
        }
        self.seen.insert(key, now);
        self.pending.push(p);
        true
    }

    /// The notification to send now, if any.
    pub fn due(&mut self, now: Instant) -> Option<String> {
        if self.pending.is_empty() || self.last_sent.is_some_and(|t| now.duration_since(t) < JOIN) {
            return None;
        }
        self.last_sent = Some(now);
        Some(text(&std::mem::take(&mut self.pending)))
    }
}

/// The notification for one problem or several, cleaned and cut to [`MAX_TEXT`].
pub fn text(problems: &[Problem]) -> String {
    let t = match problems {
        [] => String::new(),
        [p] => {
            let at = if p.namespace.is_empty() { String::new() } else { format!(" in {}", p.namespace) };
            format!("podlight: {}{at}: {} — {}", p.name, p.reason, p.message)
        }
        many => {
            let mut namespaces: Vec<&str> = Vec::new();
            for p in many {
                if !p.namespace.is_empty() && !namespaces.contains(&p.namespace.as_str()) {
                    namespaces.push(&p.namespace);
                }
            }
            let at = if namespaces.is_empty() { String::new() } else { format!(" in {}", namespaces.join(", ")) };
            let list: Vec<String> = many.iter().map(|p| format!("{} {}", p.name, p.reason)).collect();
            format!("podlight: {} new problems{at}: {}", many.len(), list.join(", "))
        }
    };
    cut(&clean(&t), MAX_TEXT)
}

/// Text from the cluster made safe for a terminal or a notifier: control
/// characters (escape, BEL, C1 codes) removed, line breaks and tabs made
/// spaces, runs of spaces made one.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c.is_control() || (c == ' ' && out.ends_with(' ')) {
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// At most `max` characters, the last one `…` when cut.
pub fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// The terminal notification escape for `text`.
pub fn osc9(text: &str) -> String {
    format!("\x1b]9;{}\x07", clean(text))
}

/// The local notifier's program, when one is installed.
pub fn notifier() -> Option<&'static str> {
    let name = if cfg!(target_os = "macos") { "osascript" } else { "notify-send" };
    crate::k8s::on_path(name).then_some(name)
}

/// How a mode is carried out here: `desktop` becomes `terminal` over SSH
/// (the notifier would show it on the remote machine) or without a
/// notifier, with the reason to tell the user.
pub fn effective(mode: Mode, ssh: bool, notifier: Option<&str>) -> (Mode, Option<String>) {
    match mode {
        Mode::Desktop if ssh => (
            Mode::Terminal,
            Some(
                "Over SSH a desktop notification would show on the remote machine: using the terminal's (OSC 9)".into(),
            ),
        ),
        Mode::Desktop if notifier.is_none() => {
            let tool = if cfg!(target_os = "macos") { "osascript" } else { "notify-send" };
            (Mode::Terminal, Some(format!("No {tool} found: using the terminal's notifications (OSC 9)")))
        }
        m => (m, None),
    }
}

/// The notifier's command line. The text is an argument, never shell or
/// AppleScript source: osascript reads it as `item 1 of argv`.
pub fn desktop_argv(notifier: &str, text: &str) -> Vec<String> {
    let text = clean(text);
    match notifier {
        "osascript" => vec![
            "osascript".into(),
            "-e".into(),
            "on run argv".into(),
            "-e".into(),
            "display notification (item 1 of argv) with title \"podlight\"".into(),
            "-e".into(),
            "end run".into(),
            text,
        ],
        other => vec![other.into(), "--".into(), "podlight".into(), text],
    }
}

/// The watch request for Warning events in `ns` (all when `None`), from `rv`.
pub fn watch_path(ns: Option<&str>, rv: &str) -> String {
    let base = match ns {
        Some(ns) => format!("/api/v1/namespaces/{}/events", encode(ns)),
        None => "/api/v1/events".into(),
    };
    format!(
        "{base}?watch=1&fieldSelector={}&resourceVersion={}&allowWatchBookmarks=true&timeoutSeconds=300",
        encode("type=Warning"),
        encode(rv)
    )
}

/// The resourceVersion to watch from: now.
async fn current_version(kube: &Kube, ns: Option<&str>) -> anyhow::Result<String> {
    let base = match ns {
        Some(ns) => format!("/api/v1/namespaces/{}/events", encode(ns)),
        None => "/api/v1/events".into(),
    };
    let req = http::Request::get(format!("{base}?limit=1&fieldSelector={}", encode("type=Warning"))).body(Vec::new())?;
    let v: Value = serde_json::from_str(&kube.client.request_text(req).await?)?;
    Ok(v["metadata"]["resourceVersion"].as_str().unwrap_or_default().to_string())
}

/// Watch Warning events in `ns` until `send` returns false, from now on:
/// started again from the last version when the watch ends, and from now
/// after a 410 Gone (nothing is replayed). Returns why it gave up when the
/// server refuses (no access).
pub async fn watch(kube: Kube, ns: Option<String>, send: impl Fn(Problem) -> bool) -> String {
    let mut rv: Option<String> = None;
    loop {
        let from = match &rv {
            Some(v) => v.clone(),
            None => match current_version(&kube, ns.as_deref()).await {
                Ok(v) => v,
                Err(e) => {
                    if let Some(kube::Error::Api(s)) = e.downcast_ref::<kube::Error>()
                        && s.code == 403
                    {
                        return s.message.clone();
                    }
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    continue;
                }
            },
        };
        rv = Some(from.clone());
        let Ok(req) = http::Request::get(watch_path(ns.as_deref(), &from)).body(Vec::new()) else {
            return "bad watch request".into();
        };
        let body = match kube.stream.request_stream(req).await {
            Ok(b) => b,
            Err(kube::Error::Api(s)) if s.code == 410 => {
                rv = None;
                continue;
            }
            Err(kube::Error::Api(s)) if s.code == 403 => return s.message,
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
        };
        // A stream that ends at once (an ERROR event that is not 410, a proxy
        // that cuts it) is not opened again straight away, or the API server
        // would be asked in a loop; one that ran until its timeout is.
        let opened = Instant::now();
        let mut lines = body.lines();
        while let Some(line) = lines.next().await {
            let Ok(line) = line else { break };
            let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
            let obj = &ev["object"];
            match ev["type"].as_str().unwrap_or_default() {
                "ERROR" => {
                    if obj["code"].as_i64() == Some(410) {
                        rv = None;
                    }
                    break;
                }
                "BOOKMARK" | "ADDED" | "MODIFIED" => {
                    if let Some(v) = obj["metadata"]["resourceVersion"].as_str() {
                        rv = Some(v.to_string());
                    }
                    if ev["type"] != "BOOKMARK"
                        && let Some(p) = Problem::from_event(obj)
                        && notifies(&p.reason)
                        && !send(p)
                    {
                        return String::new();
                    }
                }
                _ => {}
            }
        }
        if rv.is_some() && opened.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(name: &str, reason: &str, secs: i64) -> Problem {
        Problem {
            namespace: "shop".into(),
            kind: "Pod".into(),
            name: name.into(),
            reason: reason.into(),
            message: "Back-off restarting failed container app".into(),
            time: Some(Timestamp::from_second(1_000_000 + secs).unwrap()),
        }
    }

    fn grouper() -> Grouper {
        Grouper::new(Timestamp::from_second(1_000_000).unwrap())
    }

    #[test]
    fn only_some_reasons_notify() {
        for r in REASONS {
            assert!(notifies(r));
        }
        for r in ["FailedSync", "Pulling", "ProbeWarning", "backoff", ""] {
            assert!(!notifies(r), "{r}");
        }
        let mut g = grouper();
        let t0 = Instant::now();
        assert!(!g.add(problem("web-1", "FailedSync", 5), t0));
        assert!(g.due(t0).is_none());
    }

    #[test]
    fn older_events_are_ignored() {
        let mut g = grouper();
        let t0 = Instant::now();
        assert!(!g.add(problem("web-1", "BackOff", -1), t0));
        assert!(!g.add(Problem { time: None, ..problem("web-1", "BackOff", 0) }, t0));
        assert!(g.add(problem("web-1", "BackOff", 0), t0));
        // A restart from later forgets what was waiting and older events.
        g.restart(Timestamp::from_second(1_000_100).unwrap());
        assert!(g.due(t0).is_none());
        assert!(!g.add(problem("web-2", "BackOff", 50), t0));
    }

    #[test]
    fn a_restart_does_not_suppress_what_was_never_told() {
        let mut g = grouper();
        let t0 = Instant::now();
        assert!(g.add(problem("web-1", "BackOff", 1), t0));
        assert!(g.due(t0).is_some());
        // Waiting (within 15s of the last one) when the watch restarts.
        let t1 = t0 + Duration::from_secs(3);
        assert!(g.add(problem("web-2", "BackOff", 2), t1));
        g.restart(Timestamp::from_second(1_000_010).unwrap());
        let t2 = t0 + Duration::from_secs(60);
        // Never told, so its next event is; what was told stays told.
        assert!(g.add(problem("web-2", "BackOff", 30), t2));
        assert!(!g.add(problem("web-1", "BackOff", 30), t2));
        assert_eq!(g.due(t2).unwrap(), "podlight: web-2 in shop: BackOff — Back-off restarting failed container app");
    }

    #[test]
    fn one_per_object_and_reason_in_ten_minutes() {
        let mut g = grouper();
        let t0 = Instant::now();
        assert!(g.add(problem("web-1", "BackOff", 1), t0));
        assert_eq!(g.due(t0).unwrap(), "podlight: web-1 in shop: BackOff — Back-off restarting failed container app");
        let later = t0 + Duration::from_secs(9 * 60);
        assert!(!g.add(problem("web-1", "BackOff", 60), later), "the next back-off");
        assert!(g.due(later).is_none());
        // Another reason or another object is new.
        assert!(g.add(problem("web-1", "Unhealthy", 60), later));
        assert!(g.add(problem("web-2", "BackOff", 60), later));
        // After ten minutes it tells again.
        assert!(g.add(problem("web-1", "BackOff", 700), t0 + REPEAT));
    }

    #[test]
    fn joins_within_fifteen_seconds() {
        let mut g = grouper();
        let t0 = Instant::now();
        g.add(problem("web-1", "BackOff", 1), t0);
        assert!(g.due(t0).is_some());
        let t1 = t0 + Duration::from_secs(3);
        g.add(problem("web-2", "BackOff", 2), t1);
        g.add(problem("api-1", "Unhealthy", 2), t1);
        g.add(Problem { namespace: "pay".into(), ..problem("db-0", "FailedMount", 2) }, t1);
        assert!(g.due(t1).is_none(), "15s have not passed");
        assert!(g.due(t0 + Duration::from_secs(14)).is_none());
        assert_eq!(
            g.due(t0 + JOIN).unwrap(),
            "podlight: 3 new problems in shop, pay: web-2 BackOff, api-1 Unhealthy, db-0 FailedMount"
        );
        assert!(g.due(t0 + JOIN * 3).is_none(), "nothing waits");
    }

    #[test]
    fn text_is_cut_to_200_characters() {
        let long = Problem { message: "é".repeat(500), ..problem("web-1", "BackOff", 1) };
        let t = text(&[long]);
        assert_eq!(t.chars().count(), MAX_TEXT);
        assert!(t.ends_with('…'));
        assert_eq!(cut("short", 200), "short");
        let many: Vec<Problem> = (0..40).map(|i| problem(&format!("web-{i}"), "BackOff", 1)).collect();
        let t = text(&many);
        assert!(t.starts_with("podlight: 40 new problems in shop: web-0 BackOff, web-1 BackOff"));
        assert_eq!(t.chars().count(), MAX_TEXT);
    }

    #[test]
    fn osc9_strips_control_characters() {
        assert_eq!(osc9("podlight: web-1"), "\x1b]9;podlight: web-1\x07");
        let evil = "a\x1b]0;title\x07b\nc\td\u{9b}31m\r\n";
        assert_eq!(osc9(evil), "\x1b]9;a]0;titleb c d31m\x07");
        let t = text(&[Problem { message: "x\x07\x1b[2J  y".into(), ..problem("web-1", "BackOff", 1) }]);
        assert_eq!(t, "podlight: web-1 in shop: BackOff — x[2J y");
    }

    #[test]
    fn desktop_falls_back_to_terminal() {
        assert_eq!(effective(Mode::Desktop, false, Some("osascript")), (Mode::Desktop, None));
        let (m, why) = effective(Mode::Desktop, true, Some("osascript"));
        assert_eq!(m, Mode::Terminal);
        assert!(why.unwrap().contains("SSH"));
        let (m, why) = effective(Mode::Desktop, false, None);
        assert_eq!(m, Mode::Terminal);
        assert!(why.unwrap().starts_with("No "));
        assert_eq!(effective(Mode::Bell, true, None), (Mode::Bell, None));
        assert_eq!(effective(Mode::Off, true, None), (Mode::Off, None));
    }

    #[test]
    fn notifier_gets_the_text_as_an_argument() {
        let argv = desktop_argv("osascript", "it's \"quoted\"\n");
        assert_eq!(argv.last().unwrap(), "it's \"quoted\"");
        assert!(argv.iter().all(|a| !a.contains("quoted") || a == argv.last().unwrap()));
        assert_eq!(desktop_argv("notify-send", "-x"), ["notify-send", "--", "podlight", "-x"]);
    }

    #[test]
    fn modes_and_events() {
        assert_eq!(Mode::parse("desktop"), Some(Mode::Desktop));
        assert_eq!(Mode::parse("loud"), None);
        let e = serde_json::json!({
            "metadata": {"namespace": "shop"},
            "involvedObject": {"kind": "Pod", "name": "web-1"},
            "reason": "BackOff", "message": "m", "lastTimestamp": "2026-12-13T10:00:00Z"
        });
        let p = Problem::from_event(&e).unwrap();
        assert_eq!((p.namespace.as_str(), p.name.as_str(), p.reason.as_str()), ("shop", "web-1", "BackOff"));
        assert!(p.time.is_some());
        assert_eq!(
            watch_path(Some("shop"), "42"),
            "/api/v1/namespaces/shop/events?watch=1&fieldSelector=type%3DWarning&resourceVersion=42&allowWatchBookmarks=true&timeoutSeconds=300"
        );
    }
}
