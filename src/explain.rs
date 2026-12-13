//! "How did this get on screen?": for each view, the API requests podlight
//! makes and the kubectl (or helm) commands that fetch the same data, so a
//! view can be reproduced or scripted outside podlight.

use crate::{
    events::EventQuery,
    k8s::{ListQuery, LogSpec, LogTarget, Resource},
    rbac,
};

/// A line of the explanation: prose, or a command to copy.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Note(String),
    Cmd(String),
}

pub fn note(s: impl Into<String>) -> Item {
    Item::Note(s.into())
}

/// Quote a shell word when it needs it.
pub fn q(s: &str) -> String {
    let plain = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "._/:=,@-+%".contains(c));
    if plain { s.to_string() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

/// Builds commands for one kubeconfig context.
pub struct Cmds<'a> {
    pub context: &'a str,
}

impl Cmds<'_> {
    pub fn kubectl(&self, args: &str) -> Item {
        Item::Cmd(format!("kubectl --context {} {args}", q(self.context)))
    }

    pub fn helm(&self, args: &str) -> Item {
        Item::Cmd(format!("helm --kube-context {} {args}", q(self.context)))
    }

    /// `helm` on its local state (repositories, charts), without a context.
    pub fn helm_local(&self, args: &str) -> Item {
        Item::Cmd(format!("helm {args}"))
    }

    /// `kubectl get --raw` for an API path.
    pub fn raw(&self, path: &str) -> Item {
        self.kubectl(&format!("get --raw {}", q(path)))
    }
}

/// `-n NS`, `-A`, or nothing for cluster-scoped resources.
pub fn ns_flag(namespaced: bool, ns: Option<&str>) -> String {
    match ns {
        _ if !namespaced => String::new(),
        Some(ns) => format!(" -n {}", q(ns)),
        None => " -A".into(),
    }
}

/// A resource list (`:pods`, `:deploy all`, drill-downs with selectors).
pub fn list(c: &Cmds, l: &ListQuery, columns: &[String]) -> Vec<Item> {
    let res = &l.resource;
    let set = crate::k8s::namespaces(l.namespace.as_deref());
    if res.namespaced && set.len() > 1 {
        // kubectl has no flag for several namespaces: one list each, merged by podlight.
        let mut out = vec![note(format!(
            "Several namespaces: podlight lists each ({}) and merges the rows. With kubectl, one each:",
            set.join(", ")
        ))];
        for ns in &set {
            let one = ListQuery { namespace: Some(ns.to_string()), ..l.clone() };
            out.extend(list(c, &one, columns).into_iter().filter(|i| matches!(i, Item::Cmd(_))));
        }
        return out;
    }
    let ns = l.namespace.as_deref().filter(|_| res.namespaced);
    let mut path = res.base_path(ns);
    let mut sel = String::new();
    let mut query = Vec::new();
    if let Some(ls) = &l.label_selector {
        sel.push_str(&format!(" -l {}", q(ls)));
        query.push(format!("labelSelector={}", crate::k8s::url_escape(ls)));
    }
    if let Some(fs) = &l.field_selector {
        sel.push_str(&format!(" --field-selector {}", q(fs)));
        query.push(format!("fieldSelector={}", crate::k8s::url_escape(fs)));
    }
    // The raw request below has no limit, so it prints the whole list at once.
    let raw = if query.is_empty() { path.clone() } else { format!("{path}?{}", query.join("&")) };
    query.push(format!("limit={}", crate::k8s::PAGE_SIZE));
    path = format!("{path}?{}", query.join("&"));
    let mut out = vec![
        note(format!("The rows are a list from the API server, GET {path},")),
        note("asked for as a Table, the same server-side columns `kubectl get` prints."),
        note(format!(
            "Read in pages of {}: each later page passes the `continue` token the last one returned (kubectl reads in the same pages, --chunk-size {}).",
            crate::k8s::PAGE_SIZE,
            crate::k8s::PAGE_SIZE
        )),
        note(""),
        note("Same table with kubectl:"),
        c.kubectl(&format!("get {}{}{sel}", res.kubectl_name(), ns_flag(res.namespaced, l.namespace.as_deref()))),
        note("The raw API response (JSON), whole:"),
        c.raw(&raw),
    ];
    let has = |name: &str| columns.iter().any(|c| c == name);
    if has("CPU") || has("MEM") {
        out.push(note(""));
        out.push(note("CPU and MEM come from metrics-server, polled every 5 seconds:"));
        let what = if res.kind == "Node" { "nodes".to_string() } else { "pods".to_string() };
        let nsf = if res.kind == "Node" { String::new() } else { ns_flag(true, l.namespace.as_deref()) };
        out.push(c.kubectl(&format!("top {what}{nsf}")));
    }
    if has("WARN") {
        out.push(note(""));
        out.push(note("WARN counts each pod's Warning events of the last hour:"));
        out.push(c.kubectl(&format!(
            "get events{} --field-selector type=Warning,involvedObject.kind=Pod",
            ns_flag(true, l.namespace.as_deref())
        )));
    }
    if has("EXPIRES") {
        out.push(note(""));
        out.push(note("EXPIRES reads the first certificate in each TLS Secret's tls.crt:"));
        out.push(c.kubectl(&format!(
            "get secrets{} --field-selector type=kubernetes.io/tls -o yaml",
            ns_flag(true, l.namespace.as_deref())
        )));
        out.push(tls_enddate(c, l.namespace.as_deref()));
    }
    out
}

/// One TLS Secret's certificate end date, with openssl (SECRET and, for
/// all namespaces, NAMESPACE to fill in).
fn tls_enddate(c: &Cmds, ns: Option<&str>) -> Item {
    Item::Cmd(format!(
        "kubectl --context {} get secret SECRET -n {} -o jsonpath={} | base64 -d | openssl x509 -noout -enddate",
        q(c.context),
        q(ns.unwrap_or("NAMESPACE")),
        q(r"{.data.tls\.crt}")
    ))
}

/// How a live list keeps up: a watch from the list's `resourceVersion`
/// (one per namespace of a set), as `kubectl get -w` does.
pub fn watch(c: &Cmds, l: &ListQuery) -> Vec<Item> {
    let mut out = watch_intro();
    out.extend(watch_requests(c, l));
    out
}

/// The note that opens [`watch`].
pub fn watch_intro() -> Vec<Item> {
    vec![
        note(""),
        note("Live: after the list, podlight watches it from the list's resourceVersion (RV), so each change"),
        note("updates one row; it lists again every 5 minutes and when the watch ends:"),
    ]
}

/// [`watch`]'s requests and kubectl commands, without the note.
pub fn watch_requests(c: &Cmds, l: &ListQuery) -> Vec<Item> {
    let res = &l.resource;
    let set = crate::k8s::namespaces(l.namespace.as_deref());
    let one: Vec<ListQuery> = if res.namespaced && set.len() > 1 {
        set.iter().map(|ns| ListQuery { namespace: Some(ns.to_string()), ..l.clone() }).collect()
    } else {
        vec![l.clone()]
    };
    let mut out = Vec::new();
    for q in &one {
        out.push(note(format!("GET {}", crate::watch::explain_path(q))));
    }
    out.push(note("Watch with kubectl:"));
    for q in &one {
        let ns = q.namespace.as_deref().filter(|_| res.namespaced);
        let sel: String = [
            q.label_selector.as_ref().map(|s| format!(" -l {}", self::q(s))),
            q.field_selector.as_ref().map(|s| format!(" --field-selector {}", self::q(s))),
        ]
        .into_iter()
        .flatten()
        .collect();
        out.push(c.kubectl(&format!("get {}{}{sel} -w", res.kubectl_name(), ns_flag(res.namespaced, ns))));
    }
    out
}

/// The contexts view (`:ctx`, the web UI's Manage contexts): the kubectl
/// config commands its changes match. No API request: they edit local files.
pub fn contexts(selected: Option<&str>) -> Vec<Item> {
    let sel = selected.map(q).unwrap_or_else(|| "NAME".into());
    vec![
        note("Contexts are read from your kubeconfig files ($KUBECONFIG, else ~/.kube/config):"),
        Item::Cmd("kubectl config get-contexts".into()),
        note(
            "Rename, delete, set as default and add edit those files (no API request; a backup is kept as FILE.podlight-backup). The same with kubectl:",
        ),
        Item::Cmd(format!("kubectl config rename-context {sel} NEW")),
        Item::Cmd(format!("kubectl config delete-context {sel}")),
        note("Delete also removes its cluster and user when no other context uses them:"),
        Item::Cmd("kubectl config delete-cluster CLUSTER; kubectl config delete-user USER".into()),
        Item::Cmd(format!("kubectl config use-context {sel}")),
        note("Add copies another kubeconfig's contexts, clusters and users in:"),
        Item::Cmd(
            "KUBECONFIG=~/.kube/config:FILE kubectl config view --flatten > merged && mv merged ~/.kube/config".into(),
        ),
    ]
}

/// Commands for one object (the selected row).
pub fn object(c: &Cmds, res: &Resource, ns: Option<&str>, name: &str) -> Vec<Item> {
    let nsf = ns_flag(res.namespaced, ns);
    let r = res.kubectl_name();
    let mut out = vec![
        note(format!("Selected: {} {name}", res.kind)),
        c.kubectl(&format!("describe {r} {}{nsf}", q(name))),
        c.kubectl(&format!("get {r} {}{nsf} -o yaml", q(name))),
        c.kubectl(&format!(
            "get events{} --field-selector involvedObject.kind={},involvedObject.name={}",
            ns_flag(true, ns),
            res.kind,
            q(name)
        )),
    ];
    match res.kind.as_str() {
        "Pod" => {
            out.push(c.kubectl(&format!("logs {}{nsf} --tail 500 --timestamps -f", q(name))));
            out.push(c.kubectl(&format!("top pod {}{nsf} --containers", q(name))));
        }
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" => {
            out.push(c.kubectl(&format!("logs {}/{}{nsf} --all-pods --prefix --tail 500 -f", res.singular, q(name))));
        }
        "Node" => out.push(c.kubectl(&format!("top node {}", q(name)))),
        "Secret" if res.group.is_empty() => out.push(c.kubectl(&format!(
            "get secret {}{nsf} -o go-template={}",
            q(name),
            q(r#"{{range $k, $v := .data}}{{$k}}: {{$v | base64decode}}{{"\n"}}{{end}}"#)
        ))),
        _ => {}
    }
    if crate::data::editable(res) {
        out.push(note(
            "v sends only the changed keys as a merge patch, with the resourceVersion read (refused if the object changed meanwhile); the nearest kubectl:",
        ));
        let value = if res.kind == "Secret" { "BASE64" } else { "VALUE" };
        out.push(c.kubectl(&format!(
            "patch {r} {}{nsf} --type merge -p {}",
            q(name),
            q(&format!(r#"{{"data":{{"KEY":"{value}","REMOVED":null}}}}"#))
        )));
    }
    out
}

pub fn yaml(c: &Cmds, res: &Resource, ns: Option<&str>, name: &str) -> Vec<Item> {
    vec![
        note(format!("GET {} (managedFields left out)", res.object_path(ns.filter(|_| res.namespaced), name))),
        c.kubectl(&format!("get {} {}{} -o yaml", res.kubectl_name(), q(name), ns_flag(res.namespaced, ns))),
    ]
}

pub fn describe(c: &Cmds, res: &Resource, ns: Option<&str>, name: &str) -> Vec<Item> {
    vec![
        note(
            "kubectl describe when kubectl is installed, else podlight's built-in describe (the object + its events):",
        ),
        c.kubectl(&format!("describe {} {}{}", res.kubectl_name(), q(name), ns_flag(res.namespaced, ns))),
    ]
}

pub fn logs(c: &Cmds, spec: &LogSpec) -> Vec<Item> {
    let mut flags = String::new();
    if spec.all_containers {
        flags.push_str(" --all-containers --prefix");
    }
    if spec.previous {
        flags.push_str(" --previous");
    }
    match spec.since {
        Some(s) => flags.push_str(&format!(" --since {s}s")),
        None => flags.push_str(" --tail 500"),
    }
    flags.push_str(" --timestamps");
    if !spec.previous {
        flags.push_str(" -f");
    }
    let ns = format!(" -n {}", q(&spec.ns));
    let cmd = match &spec.target {
        LogTarget::Pod { pod, container: Some(ct) } => format!("logs {}{ns} -c {}{flags}", q(pod), q(ct)),
        LogTarget::Pod { pod, container: None } => format!("logs {}{ns}{flags}", q(pod)),
        LogTarget::Workload { res, name } => {
            format!("logs {}/{}{ns} --all-pods --prefix --max-log-requests 20{flags}", res.singular, q(name))
        }
    };
    let mut out = vec![note("Streamed from the pods' log endpoint, merged by timestamp:"), c.kubectl(&cmd)];
    if let LogTarget::Workload { .. } = spec.target {
        out.push(note("(--all-pods needs kubectl 1.31+; older: kubectl logs -l <the workload's selector> --prefix)"));
    }
    out.push(note(
        "A line filter runs in podlight, not on the server: like piping to grep -iP PATTERN (grep -viP for !).",
    ));
    out
}

/// The logs' JSON view, when it is on: what it is like on the command line.
pub fn log_json(jq: Option<&str>, pretty: bool) -> Option<Item> {
    match jq {
        Some(expr) => {
            let q = expr.replace('\'', "'\\''");
            Some(note(format!(
                "The jq filter runs in podlight (jaq), on each JSON line: like piping to jq -r '{q}' (lines that are not JSON are skipped)."
            )))
        }
        None if pretty => Some(note("Pretty JSON is laid out in podlight: like piping each JSON line to jq .")),
        None => None,
    }
}

pub fn events(c: &Cmds, ev: &EventQuery) -> Vec<Item> {
    let mut fields = Vec::new();
    if ev.warnings_only {
        fields.push("type=Warning".to_string());
    }
    if let Some((kind, name)) = &ev.object {
        fields.push(format!("involvedObject.kind={kind}"));
        fields.push(format!("involvedObject.name={name}"));
    }
    let fs = if fields.is_empty() { String::new() } else { format!(" --field-selector {}", q(&fields.join(","))) };
    vec![
        note("Events from the core API, newest first:"),
        c.kubectl(&format!("get events{}{fs} --sort-by=.lastTimestamp", ns_flag(true, ev.namespace.as_deref()))),
    ]
}

pub fn rbac(c: &Cmds, r: &rbac::Query) -> Vec<Item> {
    let nsf = |ns: &Option<String>| ns_flag(ns.is_some(), ns.as_deref());
    match r {
        rbac::Query::Rules { kind, ns, name } => {
            vec![c.kubectl(&format!("describe {} {}{}", kind.to_lowercase(), q(name), nsf(ns)))]
        }
        rbac::Query::Binding { kind, ns, name } => {
            vec![c.kubectl(&format!("describe {} {}{}", kind.to_lowercase(), q(name), nsf(ns)))]
        }
        rbac::Query::Policies { kind, ns, name } => {
            let who = match kind.as_str() {
                "ServiceAccount" => format!("--as system:serviceaccount:{}:{name}", ns.as_deref().unwrap_or("default")),
                "Group" => format!("--as anyone --as-group {}", q(name)),
                _ => format!("--as {}", q(name)),
            };
            vec![
                note("podlight walks every RoleBinding and ClusterRoleBinding that names the subject:"),
                c.kubectl("get rolebindings,clusterrolebindings -A -o wide"),
                note("What the API server would allow it (impersonation needs permission):"),
                c.kubectl(&format!("auth can-i --list {who}{}", nsf(ns))),
            ]
        }
        rbac::Query::WhoCan { verb, resource, ns } => vec![
            note("kubectl has no who-can; podlight reads every binding and the rules of the roles they grant:"),
            c.kubectl("get rolebindings,clusterrolebindings -A -o wide"),
            c.kubectl("get roles,clusterroles -A -o yaml"),
            note("Check one subject:"),
            c.kubectl(&format!("auth can-i {} {} --as <user>{}", q(verb), q(resource), nsf(ns))),
            note("(the krew plugin `kubectl who-can` gives the same answer)"),
        ],
    }
}

/// The Helm release list.
pub fn helm_list(c: &Cmds, ns: Option<&str>) -> Vec<Item> {
    vec![
        note(
            "Releases are read from helm's storage Secrets (labels of all, then the newest revision of each); no helm binary is needed:",
        ),
        c.helm(&format!("list -a{}", ns_flag(true, ns))),
        c.kubectl(&format!("get secrets -l owner=helm{}", ns_flag(true, ns))),
    ]
}

/// The workloads view: one Table request per kind, merged by podlight.
pub fn workloads(c: &Cmds, ns: Option<&str>) -> Vec<Item> {
    vec![
        note("Each kind is listed (as a Table, like kubectl get) and the rows are merged into one table:"),
        c.kubectl(&format!("get deployments,statefulsets,daemonsets,jobs,cronjobs{}", ns_flag(true, ns))),
    ]
}

/// The xray view: the lists it joins into a tree, every 5 seconds.
pub fn xray(c: &Cmds, ns: Option<&str>) -> Vec<Item> {
    let mut out = vec![note(
        "podlight lists these and joins them by owner references, Service selectors, Ingress backends and pod \
         spec references; ConfigMaps and Secrets as metadata only (as=PartialObjectMetadataList), so no data is read:",
    )];
    for (_, group, plural) in crate::xray::LISTS {
        out.push(note(format!("GET {}", crate::xray::list_path(group, plural, ns))));
    }
    out.push(note("The same objects with kubectl:"));
    let nsf = ns_flag(true, ns);
    out.push(c.kubectl(&format!(
        "get deployments,statefulsets,daemonsets,replicasets,jobs,cronjobs,pods,services,ingresses{nsf}"
    )));
    out.push(c.kubectl(&format!("get configmaps,secrets,persistentvolumeclaims{nsf}")));
    out
}

/// The charts view: a search of the added repositories' local indexes.
pub fn charts(c: &Cmds, term: &str, row: Option<(&str, &str)>) -> Vec<Item> {
    let mut out = vec![
        note("Charts come from the indexes of the added repositories (local files; no cluster request):"),
        c.helm_local(format!("search repo {}", if term.is_empty() { String::new() } else { q(term) }).trim_end()),
    ];
    if let Some((chart, version)) = row {
        out.push(note("Enter installs the selected chart, with the values you edit, as:"));
        out.push(c.helm(&format!(
            "install RELEASE {} --version {} -n NAMESPACE --create-namespace -f values.yaml",
            q(chart),
            q(version)
        )));
    }
    out
}

/// The repositories view.
pub fn repos(c: &Cmds) -> Vec<Item> {
    vec![
        note("Repositories are helm's local configuration:"),
        c.helm_local("repo list"),
        note("a, u and ctrl-d run:"),
        c.helm_local("repo add NAME URL"),
        c.helm_local("repo update"),
        c.helm_local("repo remove NAME"),
    ]
}

/// The versions of a release's chart, and the upgrade enter runs.
pub fn helm_versions(c: &Cmds, ns: &str, name: &str, chart: &str, version: Option<&str>) -> Vec<Item> {
    let mut out = vec![c.helm_local(&format!("search repo {} --versions", q(chart)))];
    if let Some(v) = version {
        out.push(note(
            "Enter upgrades the release to this version, with the values you edit (they replace the current ones):",
        ));
        out.push(c.helm(&format!("upgrade {} {} --version {} -n {} -f values.yaml", q(name), q(chart), q(v), q(ns))));
    }
    out
}

/// One release's revisions.
pub fn helm_history(c: &Cmds, ns: &str, name: &str) -> Vec<Item> {
    vec![
        c.helm(&format!("history {} -n {}", q(name), q(ns))),
        c.kubectl(&format!("get secrets -n {} -l owner=helm,name={}", q(ns), q(name))),
    ]
}

/// A revision's user-supplied values, or its rendered manifest.
pub fn helm_text(c: &Cmds, ns: &str, name: &str, revision: i64, manifest: bool) -> Vec<Item> {
    let sub = if manifest { "manifest" } else { "values --all" };
    vec![
        note("Decoded from the release's Secret (helm's own storage):"),
        c.helm(&format!("get {sub} {} -n {} --revision {revision}", q(name), q(ns))),
        c.kubectl(&format!("get secret sh.helm.release.v1.{name}.v{revision} -n {} -o yaml", q(ns))),
    ]
}

/// A diff between two revisions of a Deployment, StatefulSet or DaemonSet
/// (`owner`, as kubectl names it); `None` for revisions not known yet.
pub fn revision_diff(
    c: &Cmds,
    owner: &str,
    ns: &str,
    name: &str,
    selector: Option<&str>,
    from: Option<i64>,
    to: Option<i64>,
) -> Vec<Item> {
    let plural = if owner == "deployment" { "replicasets" } else { "controllerrevisions" };
    let sel = selector.map(|s| format!(" -l {}", q(s))).unwrap_or_default();
    let query = selector.map(|s| format!("?labelSelector={}", crate::k8s::url_escape(s))).unwrap_or_default();
    let rev = |r: Option<i64>, word: &str| r.map(|r| r.to_string()).unwrap_or_else(|| word.into());
    vec![
        note(format!(
            "podlight lists the {plural} with the {owner}'s selector, keeps those it owns (by uid), and diffs the pod templates of two revisions, without the hash label and the revision annotation:"
        )),
        c.kubectl(&format!("get {plural}{sel} -n {} -o yaml", q(ns))),
        c.raw(&format!("/apis/apps/v1/namespaces/{ns}/{plural}{query}")),
        note("The nearest kubectl, one command per side:"),
        c.kubectl(&format!("rollout history {owner}/{} -n {} --revision={}", q(name), q(ns), rev(from, "PREVIOUS"))),
        c.kubectl(&format!("rollout history {owner}/{} -n {} --revision={}", q(name), q(ns), rev(to, "CURRENT"))),
    ]
}

/// A diff between two revisions of a Helm release: values or manifest.
pub fn helm_diff(c: &Cmds, ns: &str, name: &str, from: Option<i64>, to: Option<i64>, manifest: bool) -> Vec<Item> {
    let sub = if manifest { "manifest" } else { "values" };
    let rev = |r: Option<i64>, word: &str| r.map(|r| r.to_string()).unwrap_or_else(|| word.into());
    let (from, to) = (rev(from, "PREVIOUS"), rev(to, "CURRENT"));
    vec![
        note(format!(
            "podlight lists the release's storage Secrets (labels only), decodes the two revisions and diffs their {sub}{}:",
            if manifest { " document by document (by kind, namespace and name)" } else { "" }
        )),
        c.kubectl(&format!("get secrets -n {} -l owner=helm,name={} --show-labels", q(ns), q(name))),
        note("The nearest helm, one command per side:"),
        c.helm(&format!("get {sub} {} -n {} --revision {from}", q(name), q(ns))),
        c.helm(&format!("get {sub} {} -n {} --revision {to}", q(name), q(ns))),
        note("The helm-diff plugin (not part of helm) shows it in one command:"),
        c.helm(&format!("diff revision {} {from} {to} -n {}", q(name), q(ns))),
    ]
}

/// An object's relations: its owner, the pods that use it, its xray tree.
pub fn relations(c: &Cmds, res: &Resource, ns: Option<&str>, name: &str, used_by: bool, xray: bool) -> Vec<Item> {
    let nsf = ns_flag(res.namespaced, ns);
    let mut out = vec![
        note("Owner: the controller in metadata.ownerReferences:"),
        c.kubectl(&format!(
            "get {} {}{nsf} -o jsonpath={}",
            res.kubectl_name(),
            q(name),
            q("{.metadata.ownerReferences}")
        )),
    ];
    if used_by {
        out.push(note(format!(
            "Used by: podlight reads every pod in the namespace and keeps those whose spec references {} {name}:",
            res.kind
        )));
        out.push(c.kubectl(&format!("get pods{} -o yaml", ns_flag(true, ns))));
    }
    if xray {
        out.extend(self::xray(c, ns));
    }
    out
}

/// Lists behind the doctor, cost, pulses and overview views.
pub fn scans(c: &Cmds, ns: Option<&str>, what: &str) -> Vec<Item> {
    let nsf = ns_flag(true, ns);
    let mut out =
        vec![note(format!("{what} is computed by podlight from these lists; no single kubectl command prints it:"))];
    match what {
        "Cost" => {
            out.push(c.kubectl(&format!("get pods,replicasets,jobs{nsf} -o yaml")));
            out.push(c.kubectl("get nodes -o yaml"));
            out.push(c.kubectl(&format!("top pods{nsf}")));
        }
        "Pulses" => {
            out.push(c.kubectl(&format!("get pods,deployments,statefulsets,daemonsets,jobs,pvc,events{nsf}")));
            out.push(c.kubectl("get nodes"));
            out.push(c.kubectl("top nodes"));
        }
        _ => {
            out.push(c.kubectl(&format!(
                "get pods,deployments,statefulsets,daemonsets,jobs,cronjobs,services,configmaps,secrets,pvc,ingresses{nsf} -o yaml"
            )));
            out.push(c.kubectl("get nodes -o yaml"));
            out.push(c.kubectl(&format!("top pods{nsf}")));
            out.push(c.kubectl("top nodes"));
            out.push(note("cert-manager Certificates, when the cluster serves them:"));
            out.push(c.kubectl(&format!("get certificates.cert-manager.io{nsf} -o yaml")));
            out.push(note("A TLS Secret's certificate end date:"));
            out.push(tls_enddate(c, ns));
        }
    }
    out
}

/// The explanation as text-view lines: notes as they are, commands indented.
pub fn render(title: &str, items: &[Item]) -> String {
    let mut lines = vec![format!("How this view gets its data: {title}"), String::new()];
    for i in items {
        match i {
            Item::Note(n) => lines.push(n.clone()),
            Item::Cmd(c) => lines.push(format!("  {c}")),
        }
    }
    lines.push(String::new());
    lines.push("Y copies this page; ctrl-s saves it.".into());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmds() -> Cmds<'static> {
        Cmds { context: "kind-dev" }
    }

    fn cmd_lines(items: &[Item]) -> Vec<&str> {
        items.iter().filter_map(|i| if let Item::Cmd(c) = i { Some(c.as_str()) } else { None }).collect()
    }

    #[test]
    fn explains_tls_expiry() {
        let secrets = Resource::new("secrets", "Secret", "", "v1", true, &[]);
        let q1 =
            ListQuery { resource: secrets, namespace: Some("shop".into()), label_selector: None, field_selector: None };
        let items = list(&cmds(), &q1, &["NAME".to_string(), "EXPIRES".into()]);
        let cmds_ = cmd_lines(&items);
        assert!(cmds_.contains(
            &"kubectl --context kind-dev get secrets -n shop --field-selector type=kubernetes.io/tls -o yaml"
        ));
        assert!(cmds_.contains(
            &r"kubectl --context kind-dev get secret SECRET -n shop -o jsonpath='{.data.tls\.crt}' | base64 -d | openssl x509 -noout -enddate"
        ));
        let doctor = scans(&cmds(), None, "Doctor");
        let cmds_ = cmd_lines(&doctor);
        assert!(cmds_.contains(&"kubectl --context kind-dev get certificates.cert-manager.io -A -o yaml"));
        assert!(cmds_.iter().any(|c| c.contains("SECRET -n NAMESPACE") && c.ends_with("-enddate")));
    }

    #[test]
    fn explains_lists() {
        let pods = Resource::new("pods", "Pod", "", "v1", true, &["po"]);
        let q1 = ListQuery {
            resource: pods,
            namespace: Some("shop".into()),
            label_selector: Some("app=web".into()),
            field_selector: None,
        };
        let cols = ["NAME".to_string(), "CPU".into(), "WARN".into()];
        let items = list(&cmds(), &q1, &cols);
        let cmds_ = cmd_lines(&items);
        assert_eq!(cmds_[0], "kubectl --context kind-dev get pods -n shop -l app=web");
        assert_eq!(
            cmds_[1],
            "kubectl --context kind-dev get --raw '/api/v1/namespaces/shop/pods?labelSelector=app%3Dweb'"
        );
        assert_eq!(cmds_[2], "kubectl --context kind-dev top pods -n shop");
        assert!(cmds_[3].contains("type=Warning,involvedObject.kind=Pod"));

        let deploys = Resource::new("deployments", "Deployment", "apps", "v1", true, &["deploy"]);
        let all = ListQuery { resource: deploys.clone(), namespace: None, label_selector: None, field_selector: None };
        assert_eq!(cmd_lines(&list(&cmds(), &all, &[]))[0], "kubectl --context kind-dev get deployments.apps -A");
        let nodes = Resource::new("nodes", "Node", "", "v1", false, &["no"]);
        let n =
            ListQuery { resource: nodes, namespace: Some("shop".into()), label_selector: None, field_selector: None };
        assert_eq!(cmd_lines(&list(&cmds(), &n, &[]))[0], "kubectl --context kind-dev get nodes");

        let obj = object(&cmds(), &deploys, Some("shop"), "web");
        assert!(
            cmd_lines(&obj)
                .contains(&"kubectl --context kind-dev logs deployment/web -n shop --all-pods --prefix --tail 500 -f")
        );
    }

    #[test]
    fn explains_logs_and_quotes() {
        let spec = LogSpec {
            ns: "shop".into(),
            target: LogTarget::Pod { pod: "web-1".into(), container: Some("app".into()) },
            all_containers: false,
            previous: true,
            since: Some(300),
        };
        assert_eq!(
            cmd_lines(&logs(&cmds(), &spec))[0],
            "kubectl --context kind-dev logs web-1 -n shop -c app --previous --since 300s --timestamps"
        );
        assert_eq!(q("it's here"), r"'it'\''s here'");
        assert_eq!(q("arn:aws:eks:us-east-1:1:cluster/x"), "arn:aws:eks:us-east-1:1:cluster/x");
        let ev = EventQuery { namespace: None, warnings_only: true, object: None };
        assert_eq!(
            cmd_lines(&events(&cmds(), &ev))[0],
            "kubectl --context kind-dev get events -A --field-selector type=Warning --sort-by=.lastTimestamp"
        );
        let text = render("Pods", &[note("x"), Item::Cmd("kubectl get pods".into())]);
        assert!(text.contains("\n  kubectl get pods\n"));
    }
}
