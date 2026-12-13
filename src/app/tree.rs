//! The xray view (`:xray`, `X`): a table whose rows are the visible lines of
//! a tree of workloads, pods, containers and what they use. Which nodes are
//! open, the filter and `ctrl-z` decide the lines; the cursor stays on its
//! node (by path) as the tree is listed again.

use std::collections::HashSet;

use crate::xray::{Health, Node};

use super::*;

/// Between the parts of a node's path (kinds and names hold `/`).
const SEP: char = '\u{1f}';

/// How often the view lists again while it is on top.
pub(super) const XRAY_EVERY: Duration = Duration::from_secs(5);

/// One visible line, in the order of the table's rows.
#[derive(Clone, Debug)]
pub struct XLine {
    /// The node's path from its root, which keeps it open and selected.
    pub path: String,
    pub kind: String,
    pub namespace: Option<String>,
    pub name: String,
    /// A container's pod.
    pub pod: Option<String>,
    pub health: Health,
    pub has_children: bool,
    pub open: bool,
    /// The tree prefix (`│  ├─ `) and the open/closed mark.
    pub prefix: String,
    pub label: String,
    pub status: String,
}

#[derive(Default)]
pub struct XrayState {
    pub roots: Vec<Node>,
    pub lines: Vec<XLine>,
    /// What could not be listed, for the title.
    pub no_access: Vec<String>,
    open: HashSet<String>,
    /// Every path shown so far, the ones the user closed, and the ones that
    /// had problems last time: a node opens by itself when it is new or its
    /// problems begin, unless the user closed it.
    seen: HashSet<String>,
    closed: HashSet<String>,
    troubled: HashSet<String>,
    /// Opened with `X` on one object: everything starts open.
    open_all: bool,
    /// What the lines were built from: (filter, faults, open/close changes, tree version).
    built: Option<(String, bool, u64, u64)>,
    changes: u64,
    version: u64,
}

impl XrayState {
    pub fn new(open_all: bool) -> Self {
        XrayState { open_all, ..Default::default() }
    }

    /// A new tree: open the new nodes that have problems below them (all of
    /// them for a single object), keep the rest as they were.
    pub fn set_roots(&mut self, roots: Vec<Node>, no_access: Vec<String>) {
        fn walk(n: &Node, parent: &str, x: &mut XrayState, troubled: &mut HashSet<String>) {
            let path = format!("{parent}{SEP}{}", n.key());
            let new = x.seen.insert(path.clone());
            let began = n.problems > 0 && !x.troubled.contains(&path);
            if !n.children.is_empty() && !x.closed.contains(&path) && ((new && x.open_all) || began) {
                x.open.insert(path.clone());
            }
            if n.problems > 0 {
                troubled.insert(path.clone());
            }
            for c in &n.children {
                walk(c, &path, x, troubled);
            }
        }
        let mut troubled = HashSet::new();
        for r in &roots {
            walk(r, &root_prefix(r), self, &mut troubled);
        }
        self.troubled = troubled;
        // Forget the nodes that are gone, so the sets do not grow for ever.
        let mut now = HashSet::new();
        fn paths(n: &Node, parent: &str, out: &mut HashSet<String>) {
            let p = format!("{parent}{SEP}{}", n.key());
            for c in &n.children {
                paths(c, &p, out);
            }
            out.insert(p);
        }
        for r in &roots {
            paths(r, &root_prefix(r), &mut now);
        }
        self.seen.retain(|p| now.contains(p));
        self.open.retain(|p| now.contains(p));
        self.closed.retain(|p| now.contains(p));
        self.roots = roots;
        self.no_access = no_access;
        self.version += 1;
    }

    fn line_at(&self, i: usize) -> Option<&XLine> {
        self.lines.get(i)
    }

    /// Open or close the node at `path`; `None` when it has no children.
    fn set_open(&mut self, path: &str, open: bool) {
        if open {
            self.open.insert(path.to_string());
            self.closed.remove(path);
        } else {
            self.open.remove(path);
            self.closed.insert(path.to_string());
        }
        self.changes += 1;
    }

    /// Open `path` and everything below it.
    fn open_below(&mut self, path: &str) {
        fn walk(n: &Node, here: &str, target: &str, inside: bool, open: &mut HashSet<String>) {
            let p = format!("{here}{SEP}{}", n.key());
            let inside = inside || p == target;
            if inside && !n.children.is_empty() {
                open.insert(p.clone());
            }
            for c in &n.children {
                walk(c, &p, target, inside, open);
            }
        }
        for r in &self.roots {
            walk(r, &root_prefix(r), path, false, &mut self.open);
        }
        self.changes += 1;
    }
}

/// Roots of different namespaces may share a kind and name.
fn root_prefix(r: &Node) -> String {
    r.namespace.clone().unwrap_or_default()
}

/// The lines to show: open nodes' children, or with a filter or `ctrl-z`,
/// every matching node with its ancestors (open, so the matches show).
pub(super) fn flatten(x: &XrayState, filter: Option<&regex::Regex>, faults: bool) -> Vec<XLine> {
    struct Walk<'a> {
        x: &'a XrayState,
        filter: Option<&'a regex::Regex>,
        faults: bool,
        out: Vec<XLine>,
    }
    impl Walk<'_> {
        /// Does this subtree have a node to show under the filter / `ctrl-z`?
        fn keep(&self, n: &Node) -> bool {
            let me = self.filter.is_none_or(|re| re.is_match(&n.label()) || re.is_match(&n.status))
                && (!self.faults || n.health.is_problem());
            me || n.children.iter().any(|c| self.keep(c))
        }

        fn node(&mut self, n: &Node, parent: &str, prefix: &str, last: bool, root: bool) {
            let path = format!("{parent}{SEP}{}", n.key());
            let narrowed = self.filter.is_some() || self.faults;
            let kids: Vec<&Node> = n.children.iter().filter(|c| !narrowed || self.keep(c)).collect();
            let has_children = !n.children.is_empty();
            let open = has_children && (self.x.open.contains(&path) || (narrowed && !kids.is_empty()));
            let mark = if !has_children {
                "  "
            } else if open {
                "▾ "
            } else {
                "▸ "
            };
            let branch =
                if root { String::new() } else { format!("{prefix}{}", if last { "└─ " } else { "├─ " }) };
            self.out.push(XLine {
                path: path.clone(),
                kind: n.kind.clone(),
                namespace: n.namespace.clone(),
                name: n.name.clone(),
                pod: n.pod.clone(),
                health: n.health,
                has_children,
                open,
                prefix: format!("{branch}{mark}"),
                label: if n.kind.is_empty() { n.status.clone() } else { n.label() },
                status: if n.kind.is_empty() { String::new() } else { n.status_text() },
            });
            if open {
                let next = if root { String::new() } else { format!("{prefix}{}", if last { "   " } else { "│  " }) };
                for (i, c) in kids.iter().enumerate() {
                    self.node(c, &path, &next, i + 1 == kids.len(), false);
                }
            }
        }
    }
    let mut w = Walk { x, filter, faults, out: Vec::new() };
    for r in &x.roots {
        if (filter.is_some() || faults) && !w.keep(r) {
            continue;
        }
        w.node(r, &root_prefix(r), "", true, true);
    }
    w.out
}

/// The filter as the tree reads it: a regex in any case, or the text itself.
fn tree_filter(f: &str) -> Option<regex::Regex> {
    if f.is_empty() {
        return None;
    }
    regex::RegexBuilder::new(f)
        .case_insensitive(true)
        .build()
        .or_else(|_| regex::RegexBuilder::new(&regex::escape(f)).case_insensitive(true).build())
        .ok()
}

/// Rebuild the rows of an xray table when what they show has changed,
/// keeping the cursor on its node (or its nearest ancestor).
pub(super) fn sync(t: &mut TableView) {
    let filter = t.filter.clone();
    let faults = t.faults;
    let Some(x) = t.xray.as_mut() else { return };
    let sig = (filter.clone(), faults, x.changes, x.version);
    if x.built.as_ref() == Some(&sig) {
        return;
    }
    let at = t.state.selected().and_then(|i| x.line_at(i)).map(|l| l.path.clone());
    x.lines = flatten(x, tree_filter(&filter).as_ref(), faults);
    x.built = Some(sig);
    *t.data = TableData {
        columns: ["TREE", "STATUS"].map(|n| k8s::Column { name: n.into(), priority: 0 }).to_vec(),
        rows: x
            .lines
            .iter()
            .map(|l| Row {
                name: l.name.clone(),
                namespace: l.namespace.clone(),
                cells: vec![format!("{}● {}", l.prefix, l.label), l.status.clone()],
                ..Default::default()
            })
            .collect(),
    };
    let lines = &x.lines;
    let i = at.and_then(|mut p| {
        loop {
            if let Some(i) = lines.iter().position(|l| l.path == p) {
                return Some(i);
            }
            p = p.rsplit_once(SEP).map(|(a, _)| a.to_string())?;
        }
    });
    let n = lines.len();
    t.state.select(Some(i.unwrap_or(0).min(n.saturating_sub(1))));
}

impl App {
    /// Keep the xray view on top in step with its tree, filter and open nodes.
    pub(super) fn sync_xray(&mut self) {
        if let Some(View::Table(t)) = self.views.last_mut() {
            sync(t);
        }
    }

    /// The tree's own keys; false lets the table and row keys have the key.
    pub(super) fn on_xray_key(&mut self, key: KeyEvent) -> bool {
        let Some(View::Table(t)) = self.views.last_mut() else { return false };
        let Some(i) = t.state.selected() else { return false };
        let Some(x) = t.xray.as_mut() else { return false };
        let Some(line) = x.line_at(i).cloned() else { return false };
        // Under a filter or ctrl-z the matches decide what is open.
        let narrowed = !t.filter.is_empty() || t.faults;
        let child_next = x.lines.get(i + 1).is_some_and(|l| l.path.starts_with(&format!("{}{SEP}", line.path)));
        match key.code {
            KeyCode::Right if line.has_children && !line.open && !narrowed => x.set_open(&line.path, true),
            // Open: on to its first child.
            KeyCode::Right if child_next => t.state.select(Some(i + 1)),
            KeyCode::Right => {}
            KeyCode::Enter if line.has_children && !narrowed => x.set_open(&line.path, !line.open),
            KeyCode::Enter if line.has_children => {}
            KeyCode::Left if line.open && !narrowed => x.set_open(&line.path, false),
            KeyCode::Left => {
                let parent = line.path.rsplit_once(SEP).map(|(a, _)| a);
                if let Some(p) = x.lines.iter().position(|l| Some(l.path.as_str()) == parent) {
                    t.state.select(Some(p));
                }
            }
            KeyCode::Char('*') => x.open_below(&line.path),
            // Rows are not marked here: actions take the node under the cursor.
            KeyCode::Char(' ') => {}
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let text = crate::xray::render_text(&x.roots);
                match dump_file(&t.title(), "txt", &text) {
                    Ok(path) => self.flash(Level::Info, format!("Saved the tree to {}", path.display())),
                    Err(e) => self.flash(Level::Error, format!("Saving: {e}")),
                }
            }
            _ => return false,
        }
        true
    }

    /// A key on a node: its kind's keys, as on a row of its own list.
    pub(super) fn on_xray_row_key(&mut self, key: KeyEvent, ns: Option<String>) {
        let Some(View::Table(t)) = self.views.last() else { return };
        let Some(line) = t.state.selected().and_then(|i| t.xray.as_ref()?.line_at(i)).cloned() else { return };
        let ns = line.namespace.clone().or(ns);
        match line.kind.as_str() {
            "Container" => {
                let (Some(ns), Some(pod)) = (ns, line.pod.clone()) else { return };
                self.on_container_key(key, ns, pod, line.name);
            }
            "" | "Namespace" => {}
            kind => {
                let Some(resource) = self.find_resource(kind) else { return };
                let q = ListQuery { resource, namespace: ns.clone(), label_selector: None, field_selector: None };
                // Cells as the table's TREE and STATUS, the way row keys read them
                // (a suspended CronJob's `s` resumes it).
                let status = if line.status.contains("· suspended") { "Suspended".to_string() } else { line.status };
                let row = Row { name: line.name, namespace: ns, cells: vec![line.label, status], ..Default::default() };
                self.on_object_key(key, &q, row);
            }
        }
    }

    /// The palette's entries for the node under the cursor.
    pub(super) fn xray_actions(&self) -> Vec<(KeyCode, KeyModifiers, &'static str, String)> {
        let (none, ctrl) = (KeyModifiers::NONE, KeyModifiers::CONTROL);
        let k = |c: char, keys: &'static str, d: String| (KeyCode::Char(c), none, keys, d);
        let mut a = vec![
            (KeyCode::Right, none, "→", "Open the node".to_string()),
            (KeyCode::Left, none, "←", "Close the node, or go to its parent".to_string()),
            k('*', "*", "Open everything below the node".into()),
            (KeyCode::Char('z'), ctrl, "ctrl-z", "Show only branches with problems".into()),
            (KeyCode::Char('s'), ctrl, "ctrl-s", "Save the tree as text".into()),
        ];
        let Some(View::Table(t)) = self.views.last() else { return a };
        let Some(line) = t.state.selected().and_then(|i| t.xray.as_ref()?.line_at(i)) else { return a };
        let (kind, name) = (line.kind.as_str(), line.name.as_str());
        match kind {
            "" | "Namespace" => {}
            "Container" => {
                a.push((KeyCode::Char('l'), none, "l", format!("Logs of container {name}")));
                a.push(k('p', "p", "Previous logs".into()));
                a.push(k('s', "s", format!("Shell into {name}")));
                a.push(k('T', "T", format!("Attach to {name}")));
                a.push(k('D', "D", format!("Debug {name} with an ephemeral container")));
                a.push(k('d', "d", "Describe the pod".into()));
                a.push(k('!', "!", "Why is the pod not running".into()));
            }
            _ => {
                a.push(k('d', "d", format!("Describe {kind} {name}")));
                if crate::why::Kind::of(kind).is_some() {
                    a.push(k('!', "!", format!("Why is {kind} {name} not running")));
                }
                a.push(k('y', "y", format!("YAML of {kind} {name}")));
                a.push(k('e', "e", format!("Edit {kind} {name}")));
                if kind == "Pod" {
                    a.push(k('l', "l", format!("Logs of {name}")));
                    a.push(k('s', "s", format!("Shell into {name}")));
                } else if k8s::has_pod_selector(kind) {
                    a.push(k('l', "l", format!("Logs of every pod of {name}")));
                }
                if restartable(kind) {
                    a.push(k('r', "r", format!("Rollout restart {name}")));
                }
                if scalable(kind) {
                    a.push(k('s', "s", format!("Scale {name}")));
                }
                if relations::has_users(kind) {
                    a.push(k('U', "U", format!("Pods that use {name}")));
                }
                a.push(k('E', "E", format!("Events of {name}")));
                a.push((KeyCode::Char('d'), ctrl, "ctrl-d", format!("Delete {kind} {name}")));
            }
        }
        a
    }

    /// The node under the cursor, as an action target.
    pub(super) fn xray_target(&self) -> Option<(Option<String>, String)> {
        let Some(View::Table(t)) = self.views.last() else { return None };
        let line = t.state.selected().and_then(|i| t.xray.as_ref()?.line_at(i))?;
        (!matches!(line.kind.as_str(), "" | "Namespace" | "Container"))
            .then(|| (line.namespace.clone(), line.name.clone()))
    }

    /// `:xray [KIND] [ns|all]`; false when refused.
    pub(super) fn open_xray(&mut self, args: &[&str]) -> bool {
        let mut args = args.iter().copied().peekable();
        // An exact kind name only: a namespace may start like a kind (`api`, `config`).
        let kind = match args.peek() {
            Some(a) if !matches!(*a, "all" | "-A" | "*") => match self.resources.iter().find(|r| r.matches(a)).cloned()
            {
                Some(r) if crate::xray::rootable(&r.kind) => {
                    args.next();
                    Some(r.kind)
                }
                Some(r) => {
                    let kinds: Vec<&str> = crate::xray::ROOT_KINDS.iter().map(|(_, p)| *p).collect();
                    self.flash(
                        Level::Error,
                        format!("xray cannot start from {}; it can from {}", r.kind, kinds.join(", ")),
                    );
                    return false;
                }
                // Not a kind: a namespace.
                None => None,
            },
            _ => None,
        };
        let Some(namespace) = self.ns_arg(args.next(), false) else { return false };
        self.views.truncate(1);
        self.push_table(Source::Xray { kind, namespace, name: None });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xray::Health;

    fn node(kind: &str, name: &str, health: Health, children: Vec<Node>) -> Node {
        let mut n = Node {
            kind: kind.into(),
            namespace: Some("app".into()),
            name: name.into(),
            pod: None,
            status: String::new(),
            health,
            problems: 0,
            children,
        };
        n.problems = n.children.iter().map(|c| c.problems + usize::from(c.health.is_problem())).sum();
        n
    }

    fn tree() -> Vec<Node> {
        let pod = |n: &str, h| node("Pod", n, h, vec![node("Container", "c", h, vec![])]);
        vec![
            node(
                "Deployment",
                "bad",
                Health::Error,
                vec![node("ReplicaSet", "bad-1", Health::Error, vec![pod("bad-a", Health::Error)])],
            ),
            node(
                "Deployment",
                "good",
                Health::Ok,
                vec![node("ReplicaSet", "good-1", Health::Ok, vec![pod("good-a", Health::Ok)])],
            ),
        ]
    }

    fn labels(x: &XrayState, f: Option<&str>, faults: bool) -> Vec<String> {
        let re = f.and_then(tree_filter);
        flatten(x, re.as_ref(), faults).into_iter().map(|l| format!("{}{}", l.prefix, l.label)).collect()
    }

    #[test]
    fn opens_only_branches_with_problems() {
        let mut x = XrayState::new(false);
        x.set_roots(tree(), vec![]);
        assert_eq!(
            labels(&x, None, false),
            [
                "▾ Deployment bad",
                "└─ ▾ ReplicaSet bad-1",
                "   └─ ▾ Pod bad-a",
                "      └─   Container c",
                "▸ Deployment good",
            ]
        );
        // From `X` on one object: all open.
        let mut all = XrayState::new(true);
        all.set_roots(tree(), vec![]);
        assert_eq!(labels(&all, None, false).len(), 8);
    }

    #[test]
    fn open_state_survives_a_new_tree() {
        let mut x = XrayState::new(false);
        x.set_roots(tree(), vec![]);
        x.set_open(&format!("app{SEP}Deployment/good"), true);
        x.set_open(&format!("app{SEP}Deployment/bad"), false);
        x.set_roots(tree(), vec![]);
        let l = labels(&x, None, false);
        assert_eq!(l[0], "▸ Deployment bad");
        assert_eq!(l[1], "▾ Deployment good");
    }

    #[test]
    fn a_branch_opens_when_its_problems_begin_unless_closed() {
        let healthy = |h| vec![node("Deployment", "web", h, vec![node("Pod", "web-a", h, vec![])])];
        let mut x = XrayState::new(false);
        x.set_roots(healthy(Health::Ok), vec![]);
        assert_eq!(labels(&x, None, false), ["▸ Deployment web"]);
        x.set_roots(healthy(Health::Error), vec![]);
        assert_eq!(labels(&x, None, false)[0], "▾ Deployment web");
        // Closed by the user while still broken: it stays closed.
        x.set_open(&format!("app{SEP}Deployment/web"), false);
        x.set_roots(healthy(Health::Error), vec![]);
        assert_eq!(labels(&x, None, false), ["▸ Deployment web"]);
    }

    #[test]
    fn filter_and_faults_keep_ancestors() {
        let mut x = XrayState::new(false);
        x.set_roots(tree(), vec![]);
        // good-a is in a closed branch: the filter opens the way to it.
        assert_eq!(
            labels(&x, Some("good-a"), false),
            ["▾ Deployment good", "└─ ▾ ReplicaSet good-1", "   └─ ▸ Pod good-a"]
        );
        let faults = labels(&x, None, true);
        assert!(faults.iter().all(|l| !l.contains("good")), "{faults:?}");
        assert!(faults.iter().any(|l| l.contains("Container c")));
    }

    #[test]
    fn cursor_stays_on_its_node_or_ancestor() {
        let mut t = TableView::new(1, Source::Xray { kind: None, namespace: Some("app".into()), name: None });
        let mut x = XrayState::new(false);
        x.set_roots(tree(), vec![]);
        t.xray = Some(Box::new(x));
        sync(&mut t);
        t.state.select(Some(2)); // Pod bad-a
        // The pod is gone: the cursor goes to its ReplicaSet.
        let mut gone = tree();
        gone[0].children[0].children.clear();
        t.xray.as_mut().unwrap().set_roots(gone, vec![]);
        sync(&mut t);
        let x = t.xray.as_ref().unwrap();
        assert_eq!(x.lines[t.state.selected().unwrap()].label, "ReplicaSet bad-1");
    }
}
