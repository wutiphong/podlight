//! Completion at the `:` prompt: the candidates for the word being typed
//! (a command, then its arguments), shown in a list under the prompt and
//! filled in with `tab`.

use super::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// How long the cluster's namespace names are reused before reading them again.
const NS_FRESH: Duration = Duration::from_secs(30);

/// Most rows the list under the prompt shows.
pub const MAX_SHOWN: usize = 8;

/// A word that completes the one being typed, and what it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub text: String,
    pub note: String,
}

/// `tab` walking the candidates: the input before the first `tab`, and the
/// one filled in now.
pub struct Cycle {
    pub base: String,
    pub index: usize,
    /// The input as `tab` left it, to tell whether the user typed since.
    pub filled: String,
    /// The list being walked and where its word starts, as it was at the
    /// first `tab`, so namespaces arriving meanwhile do not shift it.
    pub start: usize,
    pub list: Vec<Candidate>,
}

/// The verbs `:who-can` takes.
const VERBS: [&str; 10] =
    ["get", "list", "watch", "create", "update", "patch", "delete", "deletecollection", "impersonate", "*"];

/// Commands whose first argument is a namespace (or `all`).
const NS_COMMANDS: [&str; 22] = [
    "gitops",
    "events",
    "event",
    "ev",
    "warnings",
    "warn",
    "helm",
    "releases",
    "hr",
    "workloads",
    "workload",
    "wl",
    "doctor",
    "dr",
    "overview",
    "home",
    "o",
    "pulses",
    "pulse",
    "pu",
    "cost",
    "costs",
];

/// What a word is, given the command and the words before it.
enum Slot {
    Command,
    Namespace {
        several: bool,
    },
    /// `:xray`'s first word: a kind or a namespace.
    XrayFirst,
    Fixed(&'static [(&'static str, &'static str)]),
    Contexts,
    Themes,
    Verbs,
    Resources,
    /// `:policies`' first word: a pod, `all` or `-n`.
    NetpolFirst,
    /// A pod of the pod list on screen (`:reach`).
    Pods,
    None,
}

/// What completion draws from: the config's aliases, the resources, and the
/// cluster's namespaces and contexts.
pub struct Sources<'a> {
    pub aliases: &'a HashMap<String, String>,
    pub resources: &'a [Resource],
    pub namespaces: Cow<'a, [String]>,
    pub contexts: Cow<'a, [String]>,
    /// The pods of the pod list in the view stack (`ns/name` outside the
    /// current namespace), for `:policies` and `:reach`.
    pub pods: Cow<'a, [String]>,
}

impl Sources<'_> {
    /// The candidates for the last word of `input`, and where that word starts.
    pub fn completions(&self, input: &str) -> (usize, Vec<Candidate>) {
        let start = input.rfind(' ').map(|i| i + 1).unwrap_or(0);
        let mut before: Vec<String> = input[..start].split_whitespace().map(str::to_string).collect();
        // An alias's arguments complete as those of what it stands for.
        if let Some(first) = before.first()
            && let Some(target) = self.aliases.get(first)
        {
            let mut words: Vec<String> = target.split_whitespace().map(str::to_string).collect();
            words.extend(before.drain(1..));
            before = words;
        }
        let slot = self.slot(&before);
        let word = &input[start..];
        // In a namespace set (`shop,s`), the part after the last comma completes alone.
        let (start, word, taken) = match slot {
            Slot::Namespace { several: true } if word.contains(',') => {
                let cut = word.rfind(',').unwrap_or(0) + 1;
                let taken: Vec<&str> = word[..cut].split(',').filter(|s| !s.is_empty()).collect();
                (start + cut, &word[cut..], taken)
            }
            _ => (start, word, Vec::new()),
        };
        let mut all: Vec<Candidate> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut add = |text: &str, note: &str| {
            if seen.insert(text.to_string()) {
                all.push(Candidate { text: text.to_string(), note: note.to_string() });
            }
        };
        let in_set = !taken.is_empty();
        let namespaces = |add: &mut dyn FnMut(&str, &str)| {
            if !in_set {
                add("all", "every namespace");
            }
            for ns in self.namespaces.iter() {
                if !taken.contains(&ns.as_str()) {
                    add(ns, "namespace");
                }
            }
        };
        match slot {
            Slot::Command => {
                for c in super::commands::BUILTIN_COMMANDS {
                    add(c, "command");
                }
                let mut aliases: Vec<_> = self.aliases.iter().collect();
                aliases.sort();
                for (a, target) in aliases {
                    add(a, &format!("alias → {target}"));
                }
                for r in self.resources {
                    add(&r.plural, "resource");
                    if !r.singular.is_empty() {
                        add(&r.singular, &format!("resource: {}", r.plural));
                    }
                    for s in &r.short_names {
                        add(s, &format!("resource: {}", r.plural));
                    }
                }
                for c in super::commands::LATE_COMMANDS {
                    add(c, "command");
                }
            }
            Slot::Namespace { .. } => namespaces(&mut add),
            Slot::XrayFirst => {
                for (_, plural) in crate::xray::ROOT_KINDS {
                    let res = self.resources.iter().find(|r| r.plural == plural);
                    let name = res.and_then(|r| r.short_names.first()).map(String::as_str).unwrap_or(plural);
                    add(name, &format!("kind: {plural}"));
                }
                namespaces(&mut add);
            }
            Slot::Fixed(list) => list.iter().for_each(|(w, n)| add(w, n)),
            Slot::Contexts => {
                for c in self.contexts.iter() {
                    add(c, "context");
                }
                add("add", "add a kubeconfig's contexts");
            }
            Slot::Themes => crate::theme::THEMES.iter().for_each(|t| add(t.name, "theme")),
            Slot::Verbs => VERBS.iter().for_each(|v| add(v, "verb")),
            Slot::Resources => self.resources.iter().for_each(|r| add(&r.plural, "resource")),
            Slot::NetpolFirst => {
                self.pods.iter().for_each(|p| add(p, "pod"));
                add("all", "every namespace's policies");
                add("-n", "a namespace");
            }
            Slot::Pods => self.pods.iter().for_each(|p| add(p, "pod")),
            Slot::None => {}
        }
        (start, rank(all, word))
    }

    /// What the next word is, after `before` (with an alias expanded).
    fn slot(&self, before: &[String]) -> Slot {
        let Some(cmd) = before.first().map(String::as_str) else { return Slot::Command };
        let pos = before.len();
        // A resource of that name wins, as when the command runs.
        // A resource of that name, as `run_command` finds one: by name, else
        // as a prefix of a plural (`:deplo`), unless it is a command.
        let resource = |name: &str| {
            let lower = name.to_lowercase();
            self.resources.iter().any(|r| r.matches(name))
                || (!super::commands::BUILTIN_COMMANDS.contains(&name)
                    && !super::commands::LATE_COMMANDS.contains(&name)
                    && self.resources.iter().any(|r| r.plural.starts_with(&lower)))
        };
        match (cmd, pos) {
            ("theme" | "themes", 1) => Slot::Themes,
            ("ctx" | "context" | "contexts", 1) => Slot::Contexts,
            ("mouse", 1) if !resource("mouse") => Slot::Fixed(&[("on", "take the mouse"), ("off", "leave the mouse")]),
            ("web" | "webui", 1) => Slot::Fixed(&[("stop", "stop the web UI")]),
            ("notify", 1) => Slot::Fixed(&[
                ("off", "no notifications"),
                ("bell", "the terminal bell"),
                ("terminal", "the terminal's notification (OSC 9)"),
                ("desktop", "the desktop's notifier"),
                ("save", "keep it in the config file"),
            ]),
            ("mcp", 1) => Slot::Fixed(&[
                ("ro", "start it read-only"),
                ("tools", "turn tools on or off"),
                ("info", "how to connect a client"),
                ("log", "the calls"),
                ("stop", "stop the MCP server"),
            ]),
            ("history" | "hist" | "audit", 1) => Slot::Fixed(&[
                ("read", "views opened"),
                ("write", "changes to the cluster"),
                ("command", ": commands"),
                ("all", "everything"),
            ]),
            // A version (not completed) or the namespace, then the namespace.
            ("deprecations" | "deprecated", 1) => Slot::Namespace { several: false },
            ("deprecations" | "deprecated", 2) if crate::deprecations::Minor::parse(&before[1]).is_some() => {
                Slot::Namespace { several: false }
            }
            // `[ns|all] [-w WINDOW]`, in either order.
            ("rightsize" | "rs-suggest", _) if before.last().is_some_and(|w| w == "-w") => {
                Slot::Fixed(&[("1d", "one day of Prometheus history"), ("7d", "the default"), ("30d", "the most")])
            }
            ("timeline", _) if before.last().is_some_and(|w| w == "-s") => {
                Slot::Fixed(&[("1h", "the default"), ("6h", "six hours"), ("1d", "a day"), ("7d", "a week")])
            }
            ("timeline", 1) => Slot::Namespace { several: false },
            ("timeline", 2) if before[1] != "-s" => Slot::Fixed(&[("-s", "how far back, e.g. -s 6h")]),
            ("rightsize" | "rs-suggest", 1) => Slot::Namespace { several: false },
            ("rightsize" | "rs-suggest", 2) if before[1] != "-w" => {
                Slot::Fixed(&[("-w", "the window of Prometheus history (default 7d)")])
            }
            ("rightsize" | "rs-suggest", 3) if before[1] == "-w" => Slot::Namespace { several: false },
            ("rightsize" | "rs-suggest", _) => Slot::None,
            ("policies", _) if before.last().is_some_and(|w| w == "-n") => Slot::Namespace { several: false },
            ("policies", 1) => Slot::NetpolFirst,
            ("policies", 2) if before[1] != "-n" && before[1] != "all" => Slot::Fixed(&[("-n", "the pod's namespace")]),
            ("policies", _) => Slot::None,
            ("reach", 1 | 2) if !resource("reach") => Slot::Pods,
            ("who-can" | "whocan" | "can", 1) => Slot::Verbs,
            ("who-can" | "whocan" | "can", 2) => Slot::Resources,
            ("who-can" | "whocan" | "can", 3) => Slot::Namespace { several: false },
            ("xray", 1) if !resource("xray") => Slot::XrayFirst,
            ("xray", 2) if !resource("xray") => {
                let kind = &before[1];
                let is_kind = crate::xray::ROOT_KINDS
                    .iter()
                    .any(|(_, p)| self.resources.iter().any(|r| r.plural == *p && r.matches(kind)));
                if is_kind { Slot::Namespace { several: false } } else { Slot::None }
            }
            // As `run_command` reads them: these before any resource of the
            // name (`events` is one), except `workloads` (Kueue has one).
            (c, 1) if NS_COMMANDS.contains(&c) && !(matches!(c, "workloads" | "workload") && resource(c)) => {
                Slot::Namespace { several: matches!(c, "workloads" | "workload" | "wl") }
            }
            (c, 1) if resource(c) => Slot::Namespace { several: true },
            _ => Slot::None,
        }
    }

    /// Whether a word filled in after `before` is followed by more words.
    fn takes_more(&self, before: &str, word: &str) -> bool {
        !self.completions(&format!("{before}{word} ")).1.is_empty()
    }

    /// `tab` (`back`: `shift-tab`): the input with the next candidate filled
    /// in, and the walk to continue on the next `tab` (none when there was
    /// only one candidate, so the next `tab` completes the next word);
    /// `None` when nothing completes.
    pub fn cycle(&self, input: &str, walk: Option<&Cycle>, back: bool) -> Option<(String, Option<Cycle>)> {
        let walk = walk.filter(|c| c.filled == input);
        let (base, start, list) = match walk {
            Some(c) => (c.base.clone(), c.start, c.list.clone()),
            None => {
                let (start, list) = self.completions(input);
                (input.to_string(), start, list)
            }
        };
        if list.is_empty() {
            return None;
        }
        let n = list.len();
        let index = match walk {
            Some(c) if back => (c.index + n - 1) % n,
            Some(c) => (c.index + 1) % n,
            None if back => n - 1,
            None => 0,
        };
        let space = if self.takes_more(&base[..start], &list[index].text) { " " } else { "" };
        let filled = format!("{}{}{space}", &base[..start], list[index].text);
        let walk = (n > 1).then(|| Cycle { base, index, filled: filled.clone(), start, list });
        Some((filled, walk))
    }
}

impl App {
    /// What completes `input`. The contexts are read from the kubeconfig only
    /// for `:ctx`, once per prompt, as this runs on every frame it is open.
    fn sources(&self, input: &str) -> Sources<'_> {
        let first = input.split_whitespace().next().unwrap_or_default();
        let cmd = self.config.aliases.get(first).and_then(|a| a.split_whitespace().next()).unwrap_or(first);
        let contexts = if input.contains(' ') && matches!(cmd, "ctx" | "context" | "contexts") {
            let mut cache = self.ctx_names.borrow_mut();
            Cow::Owned(cache.get_or_insert_with(|| self.kube.contexts().into_iter().map(|c| c.name).collect()).clone())
        } else {
            Cow::Borrowed(&[][..])
        };
        let pods = if input.contains(' ') && matches!(cmd, "policies" | "reach") {
            Cow::Owned(self.pod_names())
        } else {
            Cow::Borrowed(&[][..])
        };
        Sources {
            aliases: &self.config.aliases,
            resources: &self.resources,
            namespaces: self.namespace_names(),
            contexts,
            pods,
        }
    }

    /// The candidates for the last word of `input`, and where that word starts.
    pub fn completions(&self, input: &str) -> (usize, Vec<Candidate>) {
        self.sources(input).completions(input)
    }

    /// The list on screen: while `tab` walks it, the list being walked, so the
    /// highlight is the candidate filled in.
    pub fn shown_completions(&self, input: &str) -> (usize, Vec<Candidate>) {
        match self.cmd_cycle.as_ref().filter(|c| c.filled == input) {
            Some(c) => (c.start, c.list.clone()),
            None => self.completions(input),
        }
    }

    /// The pods of the topmost pod list, by name in the current namespace and
    /// as `ns/name` in others.
    fn pod_names(&self) -> Vec<String> {
        let ns = self.one_namespace();
        let list = self.views.iter().rev().find_map(|v| match v {
            View::Table(t) => match &t.source {
                Source::List(q) if q.resource.kind == "Pod" && q.resource.group.is_empty() => Some((t, q)),
                _ => None,
            },
            _ => None,
        });
        let Some((t, q)) = list else { return Vec::new() };
        t.data
            .rows
            .iter()
            .map(|r| match r.namespace.as_ref().or(q.namespace.as_ref()) {
                Some(n) if *n != ns => format!("{n}/{}", r.name),
                _ => r.name.clone(),
            })
            .collect()
    }

    /// The cluster's namespaces when read, else those visited and the favorites.
    fn namespace_names(&self) -> Cow<'_, [String]> {
        if let Some((_, names)) = &self.ns_names
            && !names.is_empty()
        {
            return Cow::Borrowed(names);
        }
        let mut names: Vec<String> = self
            .recent_ns
            .iter()
            .chain(&self.config.favorites)
            .chain(self.namespace.iter())
            .filter(|n| !n.contains(','))
            .cloned()
            .collect();
        names.sort();
        names.dedup();
        Cow::Owned(names)
    }

    /// Read the cluster's namespace names for completion, unless read lately.
    pub(super) fn refresh_ns_names(&mut self) {
        if self.ns_names.as_ref().is_some_and(|(at, _)| at.elapsed() < NS_FRESH) {
            return;
        }
        // Marked as read now, so a second `:` does not ask again while this one runs.
        let names = self.ns_names.take().map(|(_, n)| n).unwrap_or_default();
        self.ns_names = Some((Instant::now(), names));
        let kube = self.kube.clone();
        self.spawn(async move {
            let result = kube.namespace_names().await.map_err(|e| e.to_string());
            Msg::NsNames { context: kube.context.clone(), result }
        });
    }

    /// `tab` (`back`: `shift-tab`) at the `:` prompt: fill in the next candidate.
    pub(super) fn cycle_completion(&mut self, input: &mut String, back: bool) {
        let base = self.cmd_cycle.as_ref().filter(|c| c.filled == *input).map(|c| c.base.clone());
        let sources = self.sources(base.as_deref().unwrap_or(input));
        match sources.cycle(input, self.cmd_cycle.as_ref(), back) {
            Some((filled, walk)) => {
                *input = filled;
                self.cmd_cycle = walk;
            }
            None => self.cmd_cycle = None,
        }
    }

    /// The candidate highlighted in the list: the one `tab` filled in, else the first.
    pub fn completion_index(&self, input: &str) -> usize {
        self.cmd_cycle.as_ref().filter(|c| c.filled == input).map(|c| c.index).unwrap_or(0)
    }
}

/// The candidate that is exactly `word` first (`po`, pods' short name), then
/// those starting with it, then those containing it, any case, each group in
/// its own order.
fn rank(all: Vec<Candidate>, word: &str) -> Vec<Candidate> {
    let w = word.to_lowercase();
    let (mut first, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|c| c.text.to_lowercase().starts_with(&w));
    if let Some(i) = first.iter().position(|c| c.text.to_lowercase() == w) {
        let exact = first.remove(i);
        first.insert(0, exact);
    }
    first.extend(rest.into_iter().filter(|c| c.text.to_lowercase().contains(&w)));
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(plural: &str, kind: &str, short: &[&str]) -> Resource {
        Resource::new(plural, kind, "", "v1", true, short)
    }

    #[test]
    fn singular_names() {
        with(|s| assert!(texts(s, "deploymen").contains(&"deployment".to_string()), "{:?}", texts(s, "deploymen")));
    }

    fn texts(s: &Sources, input: &str) -> Vec<String> {
        s.completions(input).1.into_iter().map(|c| c.text).collect()
    }

    fn with<R>(f: impl FnOnce(&Sources) -> R) -> R {
        let mut aliases = HashMap::new();
        aliases.insert("sys".to_string(), "pods kube-system".to_string());
        aliases.insert("dp".to_string(), "deployments".to_string());
        let resources = vec![
            res("pods", "Pod", &["po"]),
            res("deployments", "Deployment", &["deploy"]),
            res("daemonsets", "DaemonSet", &["ds"]),
            res("namespaces", "Namespace", &["ns"]),
            res("services", "Service", &["svc"]),
            res("dnsrecords", "DNSRecord", &[]),
        ];
        let s = Sources {
            aliases: &aliases,
            resources: &resources,
            namespaces: Cow::Owned(["default", "demo", "kube-system", "shop", "shop-db"].map(String::from).to_vec()),
            contexts: Cow::Owned(vec!["kind-a".into(), "arn:aws:eks:us-1:cluster/prod".into()]),
            pods: Cow::Owned(vec!["web-1".into(), "api-0".into(), "ops/probe".into()]),
        };
        f(&s)
    }

    #[test]
    fn netpol_and_reach() {
        with(|s| {
            assert_eq!(texts(s, "reac"), ["reach"]);
            assert_eq!(texts(s, "reach "), ["web-1", "api-0", "ops/probe"]);
            assert_eq!(texts(s, "reach web-1 a"), ["api-0"]);
            assert!(texts(s, "reach web-1 api-0 ").is_empty());
            assert_eq!(texts(s, "policies "), ["web-1", "api-0", "ops/probe", "all", "-n"]);
            assert_eq!(texts(s, "policies web-1 "), ["-n"]);
            assert_eq!(texts(s, "policies web-1 -n sh"), ["shop", "shop-db"]);
            assert_eq!(texts(s, "policies -n sh"), ["shop", "shop-db"]);
            assert!(texts(s, "policies all ").is_empty());
        });
    }

    #[test]
    fn first_word() {
        with(|s| {
            assert_eq!(texts(s, "dep")[0], "deployments");
            assert!(texts(s, "dep").contains(&"deprecations".to_string()));
            assert_eq!(texts(s, "depr"), ["deprecations"]);
            assert_eq!(texts(s, "deprecations "), texts(s, "doctor "));
            assert_eq!(texts(s, "deprecations 1.34 ")[0], "all");
            assert!(texts(s, "deprecations shop ").is_empty());
            assert_eq!(texts(s, "rig"), ["rightsize"]);
            assert_eq!(texts(s, "rightsize "), texts(s, "doctor "));
            assert_eq!(texts(s, "rightsize shop "), ["-w"]);
            assert_eq!(texts(s, "rightsize -w "), ["1d", "7d", "30d"]);
            assert_eq!(texts(s, "rightsize -w 1d ")[0], "all");
            // Those starting with the text come before those containing it.
            let ns = texts(s, "ns");
            let pos = |w: &str| ns.iter().position(|t| t == w).unwrap();
            assert!(pos("ns") < pos("dnsrecords"));
            assert_eq!(
                s.completions("sy").1[0],
                Candidate { text: "sys".into(), note: "alias → pods kube-system".into() }
            );
            assert!(texts(s, "").len() > MAX_SHOWN);
        });
    }

    #[test]
    fn arguments() {
        with(|s| {
            assert_eq!(texts(s, "pods k"), ["kube-system"]);
            assert_eq!(texts(s, "pods a")[0], "all");
            let (at, set) = s.completions("pods shop,s");
            assert_eq!((at, set[0].text.as_str()), (10, "shop-db"), "shop is in the set already");
            assert!(!set.iter().any(|c| c.text == "shop" || c.text == "all"));
            let x = texts(s, "xray d");
            assert_eq!(&x[..3], ["deploy", "ds", "default"]);
            assert_eq!(texts(s, "xray deploy de"), ["default", "demo"]);
            assert!(texts(s, "xray demo ").is_empty(), "after a namespace");
            assert_eq!(texts(s, "ctx "), ["kind-a", "arn:aws:eks:us-1:cluster/prod", "add"]);
            assert_eq!(texts(s, "ctx eks"), ["arn:aws:eks:us-1:cluster/prod"]);
            assert_eq!(texts(s, "theme nor"), ["nord"]);
            assert_eq!(texts(s, "mouse o"), ["on", "off"]);
            assert_eq!(texts(s, "who-can del"), ["delete", "deletecollection"]);
            assert_eq!(texts(s, "who-can delete po"), ["pods"]);
            assert_eq!(texts(s, "who-can delete pods sh"), ["shop", "shop-db"]);
            assert_eq!(texts(s, "dp sh"), ["shop", "shop-db"], "an alias's arguments");
            assert!(texts(s, "pods demo x").is_empty(), "a third word");
            assert!(texts(s, "new x").is_empty(), "free text");
            // `:events` takes one namespace, though `events` is a resource too.
            let (at, one) = s.completions("events shop,");
            assert_eq!((at, one.first().map(|c| c.text.as_str())), (7, None), "no set: {one:?}");
        });
    }

    #[test]
    fn tab_walks_the_candidates() {
        with(|s| {
            // The exact word first: `po` is pods' short name.
            let (a, walk) = s.cycle("po", None, false).unwrap();
            assert_eq!(a, "po ", "a space, as namespaces follow");
            let walk = walk.unwrap();
            let (b, walk) = s.cycle(&a, Some(&walk), false).unwrap();
            assert_eq!(b, "portforwards", "no space: nothing follows");
            let walk = walk.unwrap();
            let (c, _) = s.cycle(&b, Some(&walk), true).unwrap();
            assert_eq!(c, "po ", "shift-tab goes back");
            // Typing after a tab starts over from what is typed.
            let (d, _) = s.cycle("pods sh", Some(&walk), false).unwrap();
            assert_eq!(d, "pods shop");
            assert_eq!(s.cycle("theme nor", None, false).unwrap().0, "theme nord", "nothing follows");
            // One candidate: no walk, so the next tab completes the next word.
            let (e, walk) = s.cycle("who-can deletec", None, false).unwrap();
            assert_eq!((e.as_str(), walk.is_none()), ("who-can deletecollection ", true));
            assert_eq!(s.cycle(&e, None, false).unwrap().0, "who-can deletecollection pods ");
            // The words of :mcp and :history, a plural's prefix, a singular.
            assert!(texts(s, "mcp t").contains(&"tools".to_string()));
            assert_eq!(texts(s, "history w"), ["write"]);
            assert_eq!(texts(s, "deplo kube-"), ["kube-system"]);
            assert!(s.cycle("pods demo x", None, false).is_none());
        });
    }
}
