//! The path of a request from outside to a pod, and the first broken step:
//! GatewayClass → Gateway → listener → route → Service → ready endpoints
//! (Gateway API), or IngressClass → Ingress → Service → endpoints. Read from
//! the objects and their conditions as JSON; no request is sent. Pure checks
//! over a [`World`], and a thin fetch part.

use std::collections::{BTreeSet, HashMap};

use anyhow::{Result, anyhow, bail};
use futures::future::join_all;
use jiff::Timestamp;
use serde_json::Value;

use crate::{
    explain::{Cmds, Item, note, q},
    gitops::served,
    k8s::{Kube, encode, short_error},
    why::{Finding, Lookup, Severity, mark, next},
    x509,
};

pub const GATEWAY: &str = "gateway.networking.k8s.io";
pub const NGINX: &str = "k8s.io/ingress-nginx";
/// What is wrong with ingress-nginx.
pub const NGINX_NOTE: &str = "ingress-nginx is no longer maintained: no security fixes since March 2026";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Gateway,
    HTTPRoute,
    GRPCRoute,
    TLSRoute,
    TCPRoute,
    UDPRoute,
    Ingress,
}

pub const ROUTES: [Kind; 5] = [Kind::HTTPRoute, Kind::GRPCRoute, Kind::TLSRoute, Kind::TCPRoute, Kind::UDPRoute];

impl Kind {
    const ALL: [Kind; 7] = [
        Kind::Gateway,
        Kind::HTTPRoute,
        Kind::GRPCRoute,
        Kind::TLSRoute,
        Kind::TCPRoute,
        Kind::UDPRoute,
        Kind::Ingress,
    ];

    pub fn of(group: &str, kind: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.group() == group && k.name() == kind)
    }

    pub fn parse(s: &str) -> Option<Kind> {
        let s = s.to_ascii_lowercase();
        if s == "ing" {
            return Some(Kind::Ingress);
        }
        Kind::ALL.into_iter().find(|k| k.lower() == s || k.plural() == s)
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Gateway => "Gateway",
            Kind::HTTPRoute => "HTTPRoute",
            Kind::GRPCRoute => "GRPCRoute",
            Kind::TLSRoute => "TLSRoute",
            Kind::TCPRoute => "TCPRoute",
            Kind::UDPRoute => "UDPRoute",
            Kind::Ingress => "Ingress",
        }
    }

    pub fn lower(self) -> &'static str {
        match self {
            Kind::Gateway => "gateway",
            Kind::HTTPRoute => "httproute",
            Kind::GRPCRoute => "grpcroute",
            Kind::TLSRoute => "tlsroute",
            Kind::TCPRoute => "tcproute",
            Kind::UDPRoute => "udproute",
            Kind::Ingress => "ingress",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            Kind::Gateway => "gateways",
            Kind::HTTPRoute => "httproutes",
            Kind::GRPCRoute => "grpcroutes",
            Kind::TLSRoute => "tlsroutes",
            Kind::TCPRoute => "tcproutes",
            Kind::UDPRoute => "udproutes",
            Kind::Ingress => "ingresses",
        }
    }

    pub fn group(self) -> &'static str {
        if self == Kind::Ingress { "networking.k8s.io" } else { GATEWAY }
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn or<'a>(v: &'a Value, default: &'a str) -> &'a str {
    v.as_str().filter(|v| !v.is_empty()).unwrap_or(default)
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn words<'a>(v: impl Iterator<Item = &'a str>, none: &str) -> String {
    let all: Vec<&str> = v.collect();
    if all.is_empty() { none.to_string() } else { all.join(", ") }
}

/// (namespace, name).
type Key = (String, String);

fn key(ns: &str, name: &str) -> Key {
    (ns.to_string(), name.to_string())
}

/// A TLS Secret, without its contents: its certificate's dates.
#[derive(Clone, Debug)]
pub struct Tls {
    pub cert: Option<x509::Cert>,
}

/// What the checks read besides the object itself.
#[derive(Default)]
pub struct World {
    /// GatewayClasses or IngressClasses; `Err` when they cannot be listed.
    pub classes: Option<Result<Vec<Value>, String>>,
    pub gateways: HashMap<Key, Lookup<Value>>,
    pub services: HashMap<Key, Lookup<Value>>,
    /// The EndpointSlices of each Service.
    pub slices: HashMap<Key, Result<Vec<Value>, String>>,
    /// ReferenceGrants by the namespace they are in.
    pub grants: HashMap<String, Result<Vec<Value>, String>>,
    pub secrets: HashMap<Key, Lookup<Tls>>,
    /// Routes that may attach to the Gateway asked about, as (kind, route).
    pub routes: Vec<(Kind, Value)>,
    /// The kinds of route that could not be listed everywhere, with why.
    pub unread: Vec<String>,
}

// ----- steps -----

/// One step of the path.
#[derive(Clone, Debug)]
struct Step {
    severity: Severity,
    /// `Gateway`, `Listener`, `Route`...
    what: &'static str,
    name: String,
    text: String,
    evidence: Vec<String>,
}

impl Step {
    fn new(severity: Severity, what: &'static str, name: impl Into<String>, text: impl Into<String>) -> Step {
        Step { severity, what, name: name.into(), text: text.into(), evidence: Vec::new() }
    }

    fn with(mut self, evidence: Vec<String>) -> Step {
        self.evidence = evidence.into_iter().filter(|l| !l.trim().is_empty()).collect();
        self
    }

    fn line(&self) -> String {
        format!("{} {:<13} {}  {}", mark(self.severity), self.what, self.name, self.text)
    }
}

/// A condition as its controller last said it: status, reason and message, or
/// that it is about an older version of the object.
enum Said<'a> {
    True,
    False(&'a str, &'a str),
    /// No controller has said anything, or only `Unknown`.
    Nothing,
    Stale,
}

fn said<'a>(conditions: &'a Value, kind: &str, generation: &Value) -> Said<'a> {
    let Some(c) = list(conditions).find(|c| c["type"] == kind) else { return Said::Nothing };
    if let (Some(seen), Some(now)) = (c["observedGeneration"].as_i64(), generation.as_i64())
        && seen < now
    {
        return Said::Stale;
    }
    match s(&c["status"]) {
        "True" => Said::True,
        "False" => Said::False(s(&c["reason"]), s(&c["message"])),
        _ => Said::Nothing,
    }
}

/// Ends the text of a backend that gets nothing.
const NO_WEIGHT: &str = " (weight 0: gets no requests)";
const STALE: &str = "its status is about an older version: the controller has not looked at the last change yet";
const NOBODY: &str = "no controller has picked it up";

/// A step from one condition that should be True; `None` when it is.
fn expect(
    conditions: &Value,
    kind: &str,
    generation: &Value,
    what: &'static str,
    name: &str,
    must: bool,
) -> Option<Step> {
    match said(conditions, kind, generation) {
        Said::True => None,
        Said::False(reason, message) => Some(
            Step::new(Severity::Error, what, name, format!("{kind} is False: {reason}")).with(vec![message.into()]),
        ),
        Said::Stale => Some(Step::new(Severity::Warn, what, name, STALE)),
        Said::Nothing if must => Some(Step::new(Severity::Error, what, name, NOBODY)),
        Said::Nothing => None,
    }
}

fn class_step(w: &World, name: &str) -> Step {
    const WHAT: &str = "GatewayClass";
    match &w.classes {
        Some(Ok(all)) => match all.iter().find(|c| c["metadata"]["name"] == name) {
            None => Step::new(Severity::Error, WHAT, name, "does not exist"),
            Some(c) => {
                let generation = &c["metadata"]["generation"];
                expect(&c["status"]["conditions"], "Accepted", generation, WHAT, name, true)
                    .map(|s| s.with(vec![format!("controller: {}", self::s(&c["spec"]["controllerName"]))]))
                    .unwrap_or_else(|| Step::new(Severity::Ok, WHAT, name, "accepted"))
            }
        },
        Some(Err(e)) => Step::new(Severity::Info, WHAT, name, format!("not readable ({e})")),
        None => Step::new(Severity::Info, WHAT, name, "not read"),
    }
}

fn gateway_step(gw: &Value, label: &str) -> Step {
    const WHAT: &str = "Gateway";
    let (st, generation) = (&gw["status"], &gw["metadata"]["generation"]);
    let addresses = words(list(&st["addresses"]).map(|a| s(&a["value"])), "");
    if let Some(step) = expect(&st["conditions"], "Accepted", generation, WHAT, label, true) {
        return step;
    }
    if let Some(step) = expect(&st["conditions"], "Programmed", generation, WHAT, label, false) {
        return step;
    }
    if let Said::Nothing = said(&st["conditions"], "Programmed", generation) {
        let c = list(&st["conditions"]).find(|c| c["type"] == "Programmed").unwrap_or(&Value::Null);
        return Step::new(Severity::Warn, WHAT, label, "accepted, but not set up yet")
            .with(vec![s(&c["message"]).into()]);
    }
    if addresses.is_empty() {
        return Step::new(Severity::Warn, WHAT, label, "has no address yet");
    }
    Step::new(Severity::Ok, WHAT, label, format!("programmed, {addresses}"))
}

/// The certificate a listener or an Ingress serves.
fn secret_step(w: &World, ns: &str, name: &str, now: Timestamp) -> Option<Step> {
    const WHAT: &str = "TLS Secret";
    let label = format!("{ns}/{name}");
    match w.secrets.get(&key(ns, name))? {
        Lookup::Missing => Some(Step::new(Severity::Error, WHAT, label, "does not exist")),
        Lookup::Error(e) => Some(Step::new(Severity::Info, WHAT, label, format!("not readable ({e})"))),
        Lookup::Found(Tls { cert: None }) => {
            Some(Step::new(Severity::Error, WHAT, label, "has no readable certificate in tls.crt"))
        }
        Lookup::Found(Tls { cert: Some(c) }) if c.not_after <= now => Some(Step::new(
            Severity::Error,
            WHAT,
            label,
            format!("its certificate expired on {}", c.not_after.strftime("%Y-%m-%d")),
        )),
        Lookup::Found(_) => None,
    }
}

fn listener_label(l: &Value) -> String {
    format!("{} :{}", s(&l["name"]), l["port"])
}

/// Whether a listener works, and the certificates it serves.
fn listener_steps(w: &World, gw: &Value, l: &Value, now: Timestamp) -> Vec<Step> {
    const WHAT: &str = "Listener";
    let (name, label) = (s(&l["name"]), listener_label(l));
    let gw_ns = s(&gw["metadata"]["namespace"]);
    let status = list(&gw["status"]["listeners"]).find(|x| x["name"] == name).unwrap_or(&Value::Null);
    let (conditions, generation) = (&status["conditions"], &gw["metadata"]["generation"]);
    let mut out = Vec::new();
    if let Some(c) = list(conditions).find(|c| c["type"] == "Conflicted" && c["status"] == "True") {
        out.push(
            Step::new(Severity::Error, WHAT, &label, format!("conflicts with another listener: {}", s(&c["reason"])))
                .with(vec![s(&c["message"]).into()]),
        );
    }
    for kind in ["Accepted", "ResolvedRefs", "Programmed"] {
        // One is enough: the next ones follow from it.
        if out.is_empty() {
            out.extend(expect(conditions, kind, generation, WHAT, &label, false));
        }
    }
    for r in list(&l["tls"]["certificateRefs"]).filter(|r| or(&r["kind"], "Secret") == "Secret") {
        out.extend(secret_step(w, or(&r["namespace"], gw_ns), s(&r["name"]), now));
    }
    if status.is_null() && out.is_empty() {
        out.push(Step::new(Severity::Info, WHAT, label, "its controller says nothing about it"));
    } else if out.iter().all(|s| s.severity < Severity::Warn) {
        let host = or(&l["hostname"], "any host");
        let routes = match status["attachedRoutes"].as_i64() {
            Some(1) => ", 1 route".to_string(),
            Some(n) => format!(", {n} routes"),
            None => String::new(),
        };
        out.insert(0, Step::new(Severity::Ok, WHAT, label, format!("{} {host}{routes}", s(&l["protocol"]))));
    }
    out
}

/// One parent of a route: (kind, namespace, name), with the defaults filled in.
fn parent_of(r: &Value, route_ns: &str) -> (String, String, String) {
    (or(&r["kind"], "Gateway").into(), or(&r["namespace"], route_ns).into(), s(&r["name"]).into())
}

fn same_parent(a: &Value, b: &Value, route_ns: &str) -> bool {
    parent_of(a, route_ns) == parent_of(b, route_ns) && a["sectionName"] == b["sectionName"] && a["port"] == b["port"]
}

/// Whether a route is attached to one parent: its Accepted condition, said in
/// words with what the listeners want beside what the route has.
fn attach_step(route: &Value, parent: &Value, gw: Option<&Value>) -> Step {
    const WHAT: &str = "Attached";
    let ns = s(&route["metadata"]["namespace"]);
    let (_, gw_ns, gw_name) = parent_of(parent, ns);
    let section = s(&parent["sectionName"]);
    let label =
        format!("{gw_ns}/{gw_name}{}", if section.is_empty() { String::new() } else { format!(" ({section})") });
    let Some(st) = list(&route["status"]["parents"]).find(|p| same_parent(&p["parentRef"], parent, ns)) else {
        return Step::new(Severity::Error, WHAT, label, NOBODY);
    };
    let (reason, message) = match said(&st["conditions"], "Accepted", &route["metadata"]["generation"]) {
        Said::True => return Step::new(Severity::Ok, WHAT, label, "accepted"),
        Said::Stale => return Step::new(Severity::Warn, WHAT, label, STALE),
        Said::Nothing => return Step::new(Severity::Error, WHAT, label, NOBODY),
        Said::False(r, m) => (r, m),
    };
    let listeners: Vec<&Value> = gw
        .into_iter()
        .flat_map(|g| list(&g["spec"]["listeners"]))
        .filter(|l| section.is_empty() || l["name"] == section)
        .collect();
    let (text, mut evidence) = match reason {
        "NotAllowedByListeners" => {
            let allowed = listeners.iter().map(|l| {
                let a = &l["allowedRoutes"];
                let kinds = words(list(&a["kinds"]).map(|k| s(&k["kind"])), "");
                let kinds = if kinds.is_empty() { String::new() } else { format!(", kinds {kinds}") };
                let from = match or(&a["namespaces"]["from"], "Same") {
                    "Same" => format!("routes in namespace {gw_ns} only"),
                    "Selector" => format!("namespaces with the labels {}", a["namespaces"]["selector"]),
                    "None" => "no routes".into(),
                    _ => "routes of every namespace".into(),
                };
                format!("listener {} takes {from}{kinds}", listener_label(l))
            });
            (format!("no listener takes this route (it is in namespace {ns})"), allowed.collect::<Vec<_>>())
        }
        "NoMatchingListenerHostname" => {
            let mut ev = vec![format!("the route's: {}", words(list(&route["spec"]["hostnames"]).map(s), "any"))];
            ev.extend(
                listeners.iter().map(|l| format!("listener {}: {}", listener_label(l), or(&l["hostname"], "any host"))),
            );
            ("no listener has one of its hostnames".into(), ev)
        }
        "NoMatchingParent" if gw.is_none() => ("the parent has no listener of that name or port".into(), vec![]),
        "NoMatchingParent" => {
            let have = gw.into_iter().flat_map(|g| list(&g["spec"]["listeners"])).map(listener_label);
            (
                "the Gateway has no listener of that name or port".into(),
                vec![format!("it has: {}", have.collect::<Vec<_>>().join(", "))],
            )
        }
        r => (format!("not accepted: {r}"), vec![]),
    };
    evidence.push(message.to_string());
    Step::new(Severity::Error, WHAT, label, text).with(evidence)
}

/// Whether a ReferenceGrant in the target's namespace lets a route of `kind`
/// in `from_ns` name this Service.
pub fn granted(grants: &[Value], kind: &str, from_ns: &str, service: &str) -> bool {
    grants.iter().any(|g| {
        let from =
            list(&g["spec"]["from"]).any(|f| f["group"] == GATEWAY && f["kind"] == kind && f["namespace"] == from_ns);
        let to = list(&g["spec"]["to"]).any(|t| {
            s(&t["group"]).is_empty()
                && t["kind"] == "Service"
                && t["name"].as_str().is_none_or(|n| n.is_empty() || n == service)
        });
        from && to
    })
}

/// A Service as a backend: it exists, has the port, and has a ready endpoint.
fn service_step(w: &World, ns: &str, name: &str, port: &Value, udp: bool, label: String) -> Step {
    const WHAT: &str = "Backend";
    let svc = match w.services.get(&key(ns, name)) {
        Some(Lookup::Found(v)) => v,
        Some(Lookup::Missing) => {
            return Step::new(Severity::Error, WHAT, label, format!("Service {ns}/{name} does not exist"));
        }
        Some(Lookup::Error(e)) => return Step::new(Severity::Info, WHAT, label, format!("Service not readable ({e})")),
        None => return Step::new(Severity::Info, WHAT, label, "not read"),
    };
    // It may list no ports.
    if svc["spec"]["type"] == "ExternalName" {
        return Step::new(
            Severity::Ok,
            WHAT,
            label,
            format!("outside the cluster: {}", s(&svc["spec"]["externalName"])),
        );
    }
    let chosen = list(&svc["spec"]["ports"]).find(|p| match port {
        Value::String(n) => p["name"] == n.as_str(),
        Value::Null => true,
        // One number may be there for TCP and for UDP.
        n => p["port"] == *n && (p["protocol"] == "UDP") == udp,
    });
    let Some(chosen) = chosen else {
        let ports = list(&svc["spec"]["ports"]).map(|p| match s(&p["name"]) {
            "" => p["port"].to_string(),
            n => format!("{} ({n})", p["port"]),
        });
        let have = ports.collect::<Vec<_>>().join(", ");
        let port = port.as_str().map_or_else(|| port.to_string(), str::to_string);
        return Step::new(Severity::Error, WHAT, label, format!("Service {name} has no port {port}"))
            .with(vec![format!("it has: {}", if have.is_empty() { "none" } else { &have })]);
    };
    let slices = match w.slices.get(&key(ns, name)) {
        Some(Ok(v)) => v,
        Some(Err(e)) => return Step::new(Severity::Info, WHAT, label, format!("endpoints not readable ({e})")),
        None => return Step::new(Severity::Info, WHAT, label, "endpoints not read"),
    };
    let endpoints: Vec<&Value> = slices.iter().flat_map(|x| list(&x["endpoints"])).collect();
    // Ready unless said otherwise, as kube-proxy reads it.
    let ready = endpoints.iter().filter(|e| e["conditions"]["ready"] != false).count();
    if ready == 0 {
        let pods: BTreeSet<&str> =
            endpoints.iter().map(|e| s(&e["targetRef"]["name"])).filter(|n| !n.is_empty()).collect();
        let selector = svc["spec"]["selector"].as_object();
        let mut ev: Vec<String> = pods.iter().take(5).map(|p| format!("not ready: pod {ns}/{p}")).collect();
        if endpoints.is_empty() {
            ev.push(match selector {
                Some(sel) => {
                    let sel: Vec<String> = sel.iter().map(|(k, v)| format!("{k}={}", s(v))).collect();
                    format!("no pod has the labels {}", sel.join(","))
                }
                None => "the Service has no selector, and nobody made endpoints for it".into(),
            });
        }
        return Step::new(Severity::Error, WHAT, label, format!("Service {name} has no ready pod")).with(ev);
    }
    // Pods without the target port are ready endpoints of a slice that lacks it.
    let serves = |x: &&Value| list(&x["ports"]).any(|p| s(&p["name"]) == s(&chosen["name"]));
    let ready = slices
        .iter()
        .filter(serves)
        .flat_map(|x| list(&x["endpoints"]))
        .filter(|e| e["conditions"]["ready"] != false)
        .count();
    if ready == 0 {
        let target = &chosen["targetPort"];
        let target = target.as_str().map_or_else(|| target.to_string(), str::to_string);
        return Step::new(
            Severity::Error,
            WHAT,
            label,
            format!("no ready pod has the target port {target} of Service {name}"),
        )
        .with(vec!["a targetPort by name must be the name of a container port".into()]);
    }
    Step::new(Severity::Ok, WHAT, label, format!("{ready} ready {}", if ready == 1 { "pod" } else { "pods" }))
}

/// The backends of each rule of a route.
fn backend_steps(w: &World, kind: Kind, route: &Value) -> Vec<Step> {
    let ns = s(&route["metadata"]["namespace"]);
    let rules: Vec<&Value> = list(&route["spec"]["rules"]).collect();
    let mut out = Vec::new();
    for (i, rule) in rules.iter().enumerate() {
        let rule_name = if rules.len() > 1 { format!("rule {} → ", i + 1) } else { String::new() };
        let refs: Vec<&Value> = list(&rule["backendRefs"]).collect();
        if refs.is_empty() {
            let redirects = list(&rule["filters"]).any(|f| f["type"] == "RequestRedirect");
            let name = format!("rule {}", i + 1);
            out.push(if redirects {
                Step::new(Severity::Ok, "Backend", name, "redirects")
            } else {
                Step::new(Severity::Warn, "Backend", name, "names no backend: such requests get an error")
            });
            continue;
        }
        if refs.iter().all(|r| r["weight"] == 0) {
            out.push(Step::new(Severity::Error, "Backend", format!("rule {}", i + 1), "every backend has weight 0"));
        }
        for r in refs {
            let (target_ns, name) = (or(&r["namespace"], ns), s(&r["name"]));
            let at = if target_ns == ns { String::new() } else { format!("{target_ns}/") };
            let port = r["port"].as_i64().map(|p| format!(":{p}")).unwrap_or_default();
            let label = format!("{rule_name}{at}{name}{port}");
            if or(&r["kind"], "Service") != "Service" || !s(&r["group"]).is_empty() {
                out.push(Step::new(Severity::Info, "Backend", label, format!("a {}: not followed", s(&r["kind"]))));
                continue;
            }
            if target_ns != ns {
                match w.grants.get(target_ns) {
                    Some(Ok(g)) if !granted(g, kind.name(), ns, name) => {
                        out.push(
                            Step::new(
                                Severity::Error,
                                "Backend",
                                label,
                                format!("no ReferenceGrant in {target_ns} lets this route name the Service"),
                            )
                            .with(vec![format!("needed: from {} in {ns}, to Service {name}", kind.name())]),
                        );
                        continue;
                    }
                    Some(Err(e)) => {
                        out.push(Step::new(Severity::Info, "ReferenceGrant", target_ns, format!("not readable ({e})")))
                    }
                    _ => {}
                }
            }
            let mut step = service_step(w, target_ns, name, &r["port"], kind == Kind::UDPRoute, label);
            if r["weight"] == 0 {
                step.severity = step.severity.min(Severity::Info);
                step.text.push_str(NO_WEIGHT);
            }
            out.push(step);
        }
    }
    out
}

// ----- findings -----

/// The path as the first finding, then one for each broken step.
fn findings(target: &str, title: String, steps: Vec<Step>) -> Vec<Finding> {
    let worst = steps.iter().map(|s| s.severity).max().unwrap_or(Severity::Ok);
    let finding = |check, severity, title: String, evidence| Finding {
        object: target.to_string(),
        check,
        severity,
        title,
        evidence,
        next: None,
    };
    let lines = steps.iter().map(Step::line).collect();
    let mut out = vec![finding("path", if worst == Severity::Info { Severity::Ok } else { worst }, title, lines)];
    let mut broken: Vec<&Step> = steps.iter().filter(|s| s.severity >= Severity::Warn).collect();
    // In the order of the path: the first one is where a request stops.
    broken.sort_by_key(|s| std::cmp::Reverse(s.severity));
    for s in broken {
        let mut f = finding("step", s.severity, format!("{} {}: {}", s.what, s.name, s.text), s.evidence.clone());
        if s.text.ends_with("has no ready pod") {
            f.next = next(
                "`!` on the pods or their workload says why they are not ready",
                "the Why tab of the pods or their workload",
                "why on the pods or their workload",
            );
        }
        out.push(f);
    }
    out
}

fn verdict(what: &str, broken: bool, partly: bool, warned: bool) -> String {
    match (broken, partly, warned) {
        (true, ..) => format!("{what}: requests do not reach a pod"),
        (_, true, _) => format!("{what}: some requests do not reach a pod"),
        (.., true) => format!("{what}: requests may not reach a pod"),
        _ => format!("{what}: requests reach a ready pod, as far as the objects say"),
    }
}

pub fn check_route(kind: Kind, route: &Value, w: &World, now: Timestamp) -> Vec<Finding> {
    let ns = s(&route["metadata"]["namespace"]);
    let what = format!("{} {ns}/{}", kind.name(), s(&route["metadata"]["name"]));
    let target = format!("{}/{}", kind.lower(), s(&route["metadata"]["name"]));
    let mut steps = Vec::new();
    let (mut parents, mut dead) = (0, 0);
    for p in list(&route["spec"]["parentRefs"]) {
        let (pkind, gw_ns, gw_name) = parent_of(p, ns);
        let label = format!("{gw_ns}/{gw_name}");
        if pkind == "Service" {
            steps.push(Step::new(Severity::Info, "Parent", label, "a Service (service mesh): not followed"));
            continue;
        }
        if pkind != "Gateway" {
            // A ListenerSet, or a controller's own kind: only what the route's status says.
            parents += 1;
            let mut step = attach_step(route, p, None);
            step.name = format!("{pkind} {}", step.name);
            if step.severity == Severity::Ok {
                step.severity = Severity::Info;
                step.text.push_str("; what is behind it is not looked at");
            }
            dead += usize::from(step.severity == Severity::Error);
            steps.push(step);
            continue;
        }
        parents += 1;
        let from = steps.len();
        let (mut listeners, mut broken_listeners) = (0, 0);
        match w.gateways.get(&key(&gw_ns, &gw_name)) {
            Some(Lookup::Found(gw)) => {
                steps.push(class_step(w, s(&gw["spec"]["gatewayClassName"])));
                steps.push(gateway_step(gw, &label));
                let attached = attach_step(route, p, Some(gw));
                if attached.severity == Severity::Ok {
                    let section = s(&p["sectionName"]);
                    let on = list(&gw["spec"]["listeners"])
                        .filter(|l| if section.is_empty() { takes(l, route) } else { l["name"] == section })
                        .filter(|l| p["port"].is_null() || p["port"] == l["port"]);
                    for l in on {
                        let found = listener_steps(w, gw, l, now);
                        listeners += 1;
                        broken_listeners += usize::from(found.iter().any(|s| s.severity == Severity::Error));
                        steps.extend(found);
                    }
                }
                steps.push(attached);
            }
            Some(Lookup::Missing) => steps.push(Step::new(Severity::Error, "Gateway", label, "does not exist")),
            Some(Lookup::Error(e)) => {
                steps.push(Step::new(Severity::Info, "Gateway", label, format!("not readable ({e})")));
                steps.push(attach_step(route, p, None));
            }
            None => steps.push(attach_step(route, p, None)),
        }
        // Of a Gateway's listeners one that is not known to be broken is enough.
        let own = &steps[from..];
        let gate = own.iter().any(|s| s.severity == Severity::Error && !matches!(s.what, "Listener" | "TLS Secret"));
        let no_listener = listeners > 0 && broken_listeners == listeners;
        dead += usize::from(gate || no_listener);
    }
    if parents == 0 && steps.is_empty() {
        steps.push(Step::new(Severity::Error, "Parent", "-", "the route names no Gateway"));
        dead = 1;
    }
    let backends = backend_steps(w, kind, route);
    let bad = backends.iter().filter(|s| s.severity == Severity::Error).count();
    let good = backends
        .iter()
        .filter(|s| matches!(s.severity, Severity::Ok | Severity::Info) && !s.text.ends_with(NO_WEIGHT))
        .count();
    // What the controller says of the backends, when the checks above found nothing.
    let refs = list(&route["status"]["parents"]).find_map(|p| {
        match said(&p["conditions"], "ResolvedRefs", &route["metadata"]["generation"]) {
            Said::False(r, m) => Some((r.to_string(), m.to_string())),
            _ => None,
        }
    });
    let mut unresolved = false;
    steps.extend(backends);
    if let Some((reason, message)) = refs.filter(|_| bad == 0) {
        unresolved = true;
        steps
            .push(Step::new(Severity::Error, "References", "-", format!("not resolved: {reason}")).with(vec![message]));
    }
    let broken = (dead > 0 && dead >= parents) || (bad > 0 && good == 0);
    let partly = unresolved || steps.iter().any(|s| s.severity == Severity::Error);
    let warned = steps.iter().any(|s| s.severity == Severity::Warn);
    findings(&target, verdict(&what, broken, partly, warned), steps)
}

/// Whether a listener may take a route that names no listener, by protocol and
/// hostname (the controller's word is the route's Accepted condition).
fn takes(l: &Value, route: &Value) -> bool {
    let protocol = match s(&route["kind"]) {
        "TCPRoute" => &["TCP", "TLS"][..],
        "UDPRoute" => &["UDP"],
        "TLSRoute" => &["TLS"],
        _ => &["HTTP", "HTTPS"],
    };
    if !protocol.contains(&s(&l["protocol"])) {
        return false;
    }
    let host = s(&l["hostname"]);
    let mut names = list(&route["spec"]["hostnames"]).map(s).peekable();
    host.is_empty() || names.peek().is_none() || names.any(|n| hosts_meet(host, n))
}

/// Whether two hostnames, each perhaps a `*.` wildcard, have a name in common.
fn hosts_meet(a: &str, b: &str) -> bool {
    let covers = |wild: &str, name: &str| {
        wild.strip_prefix('*').is_some_and(|suffix| name.len() > suffix.len() && name.ends_with(suffix))
    };
    a.eq_ignore_ascii_case(b) || covers(a, b) || covers(b, a)
}

pub fn check_gateway(gw: &Value, w: &World, now: Timestamp) -> Vec<Finding> {
    let (ns, name) = (s(&gw["metadata"]["namespace"]), s(&gw["metadata"]["name"]));
    let label = format!("{ns}/{name}");
    let mut steps = vec![class_step(w, s(&gw["spec"]["gatewayClassName"])), gateway_step(gw, &label)];
    for l in list(&gw["spec"]["listeners"]) {
        steps.extend(listener_steps(w, gw, l, now));
    }
    let dead = steps[..2].iter().any(|s| s.severity == Severity::Error);
    let listeners_bad = steps[2..].iter().any(|s| s.severity == Severity::Error);
    let title = match (dead, listeners_bad, steps.iter().any(|s| s.severity == Severity::Warn)) {
        (true, ..) => format!("Gateway {label}: takes no requests"),
        (_, true, _) => format!("Gateway {label}: some listeners take no requests"),
        (.., true) => format!("Gateway {label}: may take no requests"),
        _ => format!("Gateway {label}: takes requests"),
    };
    let target = format!("gateway/{name}");
    let mut out = findings(&target, title, steps);
    let mut lines = Vec::new();
    let mut refused = false;
    for (kind, r) in &w.routes {
        let rns = s(&r["metadata"]["namespace"]);
        for p in list(&r["spec"]["parentRefs"]) {
            let (pkind, pns, pname) = parent_of(p, rns);
            if pkind != "Gateway" || (pns.as_str(), pname.as_str()) != (ns, name) {
                continue;
            }
            let step = attach_step(r, p, Some(gw));
            refused |= step.severity == Severity::Error;
            let section = or(&p["sectionName"], "any listener");
            lines.push(format!(
                "{} {} {rns}/{} on {section}: {}",
                mark(step.severity),
                kind.name(),
                s(&r["metadata"]["name"]),
                step.text
            ));
        }
    }
    if !lines.is_empty() {
        let severity = if refused { Severity::Warn } else { Severity::Ok };
        let title = format!("{} {} it", lines.len(), if lines.len() == 1 { "route names" } else { "routes name" });
        out.push(Finding { object: target.clone(), check: "routes", severity, title, evidence: lines, next: None });
    }
    if !w.unread.is_empty() {
        out.push(Finding {
            object: target,
            check: "unread",
            severity: Severity::Info,
            title: format!("not every route could be read: only those in namespace {ns}, if any"),
            evidence: w.unread.clone(),
            next: None,
        });
    }
    out
}

/// The IngressClass of an Ingress: named, by the old annotation, or the default.
pub fn ingress_class(ing: &Value, classes: &[Value]) -> Option<String> {
    let named = ing["spec"]["ingressClassName"].as_str();
    let old = ing["metadata"]["annotations"]["kubernetes.io/ingress.class"].as_str();
    named.or(old).map(str::to_string).or_else(|| {
        let default =
            |c: &&Value| c["metadata"]["annotations"]["ingressclass.kubernetes.io/is-default-class"] == "true";
        classes.iter().find(default).map(|c| s(&c["metadata"]["name"]).to_string())
    })
}

pub fn check_ingress(ing: &Value, w: &World, now: Timestamp) -> Vec<Finding> {
    const CLASS: &str = "IngressClass";
    let (ns, name) = (s(&ing["metadata"]["namespace"]), s(&ing["metadata"]["name"]));
    let mut steps = Vec::new();
    let mut nginx = false;
    let mut dead = false;
    let taken = list(&ing["status"]["loadBalancer"]["ingress"]).next().is_some();
    match &w.classes {
        Some(Ok(classes)) => match ingress_class(ing, classes) {
            // Some controllers take an Ingress without any class: one with an address is taken.
            None if taken => {
                // With classes around, the address may be from before it lost its own.
                let (severity, text) = if classes.is_empty() {
                    (Severity::Info, "none is named, and the cluster has none; a controller took it anyway")
                } else {
                    (Severity::Warn, "none is named, and none is the default; its address may be an old one")
                };
                steps.push(Step::new(severity, CLASS, "-", text));
            }
            None => {
                dead = true;
                steps.push(Step::new(
                    Severity::Error,
                    CLASS,
                    "-",
                    "none is named, and the cluster has no default one: no controller takes it",
                ));
            }
            Some(c) => match classes.iter().find(|x| x["metadata"]["name"] == c.as_str()) {
                Some(found) => {
                    let controller = s(&found["spec"]["controller"]);
                    nginx = controller == NGINX;
                    steps.push(Step::new(Severity::Ok, CLASS, c, format!("controller {controller}")));
                }
                // The annotation may name a class a controller knows without an object.
                None if ing["spec"]["ingressClassName"].is_null() => {
                    steps.push(Step::new(
                        Severity::Info,
                        CLASS,
                        c,
                        "from the annotation; no IngressClass of that name",
                    ));
                }
                None => {
                    dead = true;
                    steps.push(Step::new(Severity::Error, CLASS, c, "does not exist"));
                }
            },
        },
        Some(Err(e)) => steps.push(Step::new(Severity::Info, CLASS, "-", format!("not readable ({e})"))),
        None => {}
    }
    let at = list(&ing["status"]["loadBalancer"]["ingress"])
        .map(|i| or(&i["ip"], s(&i["hostname"])))
        .filter(|a| !a.is_empty());
    let at: Vec<&str> = at.collect();
    steps.push(if at.is_empty() {
        Step::new(
            Severity::Warn,
            "Ingress",
            format!("{ns}/{name}"),
            "has no address: no controller has taken it, or it does not say",
        )
    } else {
        Step::new(Severity::Ok, "Ingress", format!("{ns}/{name}"), at.join(", "))
    });
    for t in list(&ing["spec"]["tls"]) {
        if let Some(sec) = t["secretName"].as_str().filter(|n| !n.is_empty()) {
            steps.extend(secret_step(w, ns, sec, now));
        }
    }
    let mut backends = Vec::new();
    let mut add = |host: &str, path: &str, b: &Value| {
        let label = format!("{host}{path}");
        let svc = &b["service"];
        backends.push(if svc.is_null() {
            Step::new(Severity::Info, "Backend", label, format!("a {}: not followed", s(&b["resource"]["kind"])))
        } else {
            let port = if svc["port"]["name"].is_string() { &svc["port"]["name"] } else { &svc["port"]["number"] };
            let p = port.as_str().map_or_else(|| port.to_string(), str::to_string);
            let label = format!("{label} → {}:{p}", s(&svc["name"]));
            service_step(w, ns, s(&svc["name"]), port, false, label)
        });
    };
    for r in list(&ing["spec"]["rules"]) {
        for p in list(&r["http"]["paths"]) {
            add(or(&r["host"], "*"), or(&p["path"], "/"), &p["backend"]);
        }
    }
    if !ing["spec"]["defaultBackend"].is_null() {
        add("", "default", &ing["spec"]["defaultBackend"]);
    }
    let bad = backends.iter().filter(|s| s.severity == Severity::Error).count();
    let all = backends.len();
    steps.extend(backends);
    let warned = steps.iter().any(|s| s.severity == Severity::Warn);
    let errors = steps.iter().any(|s| s.severity == Severity::Error);
    let title = verdict(&format!("Ingress {ns}/{name}"), dead || (bad > 0 && bad == all), errors, warned);
    let target = format!("ingress/{name}");
    let mut out = findings(&target, title, steps);
    if nginx {
        let mut f = Finding {
            object: target,
            check: "nginx",
            severity: Severity::Warn,
            title: NGINX_NOTE.into(),
            evidence: vec!["move to a Gateway API controller or another Ingress controller".into()],
            next: None,
        };
        f.next = next(
            "`:doctor all` counts the Ingresses that use it",
            "Doctor counts the Ingresses that use it",
            "doctor counts the Ingresses that use it",
        );
        out.push(f);
    }
    out
}

// ----- doctor -----

/// A route or a Gateway that its controller refuses, for the doctor.
pub fn doctor(kind: Kind, o: &Value, now: Timestamp) -> Vec<(&'static str, String)> {
    let generation = &o["metadata"]["generation"];
    let mut out = Vec::new();
    if kind == Kind::Gateway {
        for t in ["Accepted", "Programmed"] {
            let Some(c) = list(&o["status"]["conditions"]).find(|c| c["type"] == t && c["status"] != "True") else {
                continue;
            };
            // New ones take a moment. A condition nobody set yet carries the epoch.
            let at = |v: &Value| s(v).parse::<Timestamp>().ok().filter(|t| t.as_second() > 0);
            let since = at(&c["lastTransitionTime"]).or_else(|| at(&o["metadata"]["creationTimestamp"]));
            if since.is_some_and(|s| now.duration_since(s).as_secs() > 300) {
                out.push((
                    "gateway-not-ready",
                    format!("{t} is {}: {} {}", s(&c["status"]), s(&c["reason"]), s(&c["message"])),
                ));
                break;
            }
        }
        return out;
    }
    for p in list(&o["status"]["parents"]) {
        for t in ["Accepted", "ResolvedRefs"] {
            if let Said::False(reason, message) = said(&p["conditions"], t, generation) {
                out.push((
                    "route-broken",
                    format!("on {}: {t} is False: {reason} ({message})", s(&p["parentRef"]["name"])),
                ));
                break;
            }
        }
    }
    out
}

/// Every object of `kind` in `ns` (`None`: all); empty when the cluster has no such kind.
pub async fn list_kind(kube: &Kube, kind: Kind, ns: Option<&str>) -> Result<Vec<Value>, String> {
    let Some(v) = served(kube, kind.group(), kind.plural()).await.map_err(|e| e.to_string())? else {
        return Ok(Vec::new());
    };
    items(kube, &path(kind.group(), &v, ns, kind.plural(), None)).await
}

pub async fn ingress_classes(kube: &Kube) -> Result<Vec<Value>, String> {
    items(kube, "/apis/networking.k8s.io/v1/ingressclasses").await
}

// ----- fetching -----

fn path(group: &str, version: &str, ns: Option<&str>, plural: &str, name: Option<&str>) -> String {
    let base = if group.is_empty() { format!("/api/{version}") } else { format!("/apis/{group}/{version}") };
    let ns = ns.map(|n| format!("/namespaces/{}", encode(n))).unwrap_or_default();
    let name = name.map(|n| format!("/{}", encode(n))).unwrap_or_default();
    format!("{base}{ns}/{plural}{name}")
}

async fn items(kube: &Kube, path: &str) -> Result<Vec<Value>, String> {
    match kube.get_value(path).await {
        Ok(mut v) => Ok(match v["items"].take() {
            Value::Array(a) => a,
            _ => Vec::new(),
        }),
        Err(e) => Err(short_error(e)),
    }
}

async fn lookup(kube: &Kube, path: &str) -> Lookup<Value> {
    match kube.get_value(path).await {
        Ok(v) => Lookup::Found(v),
        Err(kube::Error::Api(st)) if st.code == 404 => Lookup::Missing,
        Err(e) => Lookup::Error(short_error(e)),
    }
}

async fn secret(kube: &Kube, k: &Key) -> Lookup<Tls> {
    match lookup(kube, &path("", "v1", Some(&k.0), "secrets", Some(&k.1))).await {
        Lookup::Found(v) => {
            use base64::Engine as _;
            let pem = base64::engine::general_purpose::STANDARD.decode(s(&v["data"]["tls.crt"])).unwrap_or_default();
            Lookup::Found(Tls { cert: x509::first_pem(&pem) })
        }
        Lookup::Missing => Lookup::Missing,
        Lookup::Error(e) => Lookup::Error(e),
    }
}

/// The Services a route or an Ingress names, as (namespace, name).
fn services_of(kind: Kind, o: &Value) -> BTreeSet<Key> {
    let ns = s(&o["metadata"]["namespace"]);
    let spec = &o["spec"];
    if kind == Kind::Ingress {
        let paths = list(&spec["rules"]).flat_map(|r| list(&r["http"]["paths"])).map(|p| &p["backend"]);
        let named = paths.chain([&spec["defaultBackend"]]).filter_map(|b| b["service"]["name"].as_str());
        return named.map(|n| key(ns, n)).collect();
    }
    list(&spec["rules"])
        .flat_map(|r| list(&r["backendRefs"]))
        .filter(|r| or(&r["kind"], "Service") == "Service" && s(&r["group"]).is_empty())
        .map(|r| key(or(&r["namespace"], ns), s(&r["name"])))
        .collect()
}

fn secrets_of(gw: &Value) -> Vec<Key> {
    let ns = s(&gw["metadata"]["namespace"]);
    let refs = list(&gw["spec"]["listeners"]).flat_map(|l| list(&l["tls"]["certificateRefs"]));
    refs.filter(|r| or(&r["kind"], "Secret") == "Secret").map(|r| key(or(&r["namespace"], ns), s(&r["name"]))).collect()
}

/// The findings for `why`.
pub async fn run(kube: &Kube, kind: Kind, ns: &str, name: &str) -> Result<Vec<Finding>> {
    if ns.trim().is_empty() || name.trim().is_empty() {
        bail!("a namespace and a name are needed");
    }
    let Some(v) = served(kube, kind.group(), kind.plural()).await? else {
        bail!("this cluster does not serve {}", kind.plural());
    };
    let o = kube.get_value(&path(kind.group(), &v, Some(ns), kind.plural(), Some(name))).await;
    let o = o.map_err(|e| anyhow!(short_error(e)))?;
    let now = Timestamp::now();
    let mut w = World::default();

    // Gateways first: what else to read hangs on them.
    let mut gateways: BTreeSet<Key> = BTreeSet::new();
    if kind == Kind::Gateway {
        w.gateways.insert(key(ns, name), Lookup::Found(o.clone()));
    } else if kind != Kind::Ingress {
        let parents = list(&o["spec"]["parentRefs"]).map(|p| parent_of(p, ns));
        gateways.extend(parents.filter(|p| p.0 == "Gateway").map(|(_, n, g)| (n, g)));
    }
    if !gateways.is_empty()
        && let Some(v) = served(kube, GATEWAY, "gateways").await?
    {
        let paths: Vec<String> =
            gateways.iter().map(|k| path(GATEWAY, &v, Some(&k.0), "gateways", Some(&k.1))).collect();
        let found = join_all(paths.iter().map(|p| lookup(kube, p))).await;
        w.gateways = gateways.into_iter().zip(found).collect();
    }
    let mut secrets: BTreeSet<Key> = w
        .gateways
        .values()
        .filter_map(|g| if let Lookup::Found(g) = g { Some(secrets_of(g)) } else { None })
        .flatten()
        .collect();
    if kind == Kind::Ingress {
        secrets.extend(list(&o["spec"]["tls"]).filter_map(|t| t["secretName"].as_str()).map(|n| key(ns, n)));
    }
    let services = if kind == Kind::Gateway { BTreeSet::new() } else { services_of(kind, &o) };
    let far: BTreeSet<String> = services.iter().map(|k| k.0.clone()).filter(|n| n != ns).collect();

    let classes = async {
        if kind == Kind::Ingress {
            return Some(ingress_classes(kube).await);
        }
        let v = served(kube, GATEWAY, "gatewayclasses").await.ok().flatten()?;
        Some(items(kube, &path(GATEWAY, &v, None, "gatewayclasses", None)).await)
    };
    let found = join_all(services.iter().map(|k| async move {
        let svc = path("", "v1", Some(&k.0), "services", Some(&k.1));
        let label = format!("kubernetes.io/service-name={}", k.1);
        let slices = path("discovery.k8s.io", "v1", Some(&k.0), "endpointslices", None);
        let slices = format!("{slices}?labelSelector={}", encode(&label));
        let (svc, slices) = futures::join!(lookup(kube, &svc), items(kube, &slices));
        (k.clone(), svc, slices)
    }));
    let grants = join_all(far.iter().map(|n| async move {
        let v = match served(kube, GATEWAY, "referencegrants").await {
            Ok(Some(v)) => v,
            // Without the kind nothing can be granted.
            Ok(None) => return (n.clone(), Ok(Vec::new())),
            Err(e) => return (n.clone(), Err(e.to_string())),
        };
        (n.clone(), items(kube, &path(GATEWAY, &v, Some(n), "referencegrants", None)).await)
    }));
    let secrets = join_all(secrets.iter().map(|k| async move { (k.clone(), secret(kube, k).await) }));
    let routes = async {
        if kind != Kind::Gateway {
            return (Vec::new(), Vec::new());
        }
        let all = join_all(ROUTES.map(|k| async move {
            match list_kind(kube, k, None).await {
                // Perhaps the Gateway's own namespace may be read.
                Err(e) => (k, list_kind(kube, k, Some(ns)).await.unwrap_or_default(), Some(e)),
                Ok(v) => (k, v, None),
            }
        }))
        .await;
        let unread = all.iter().filter_map(|(k, _, e)| e.as_ref().map(|e| format!("{}: {e}", k.plural()))).collect();
        (all.into_iter().flat_map(|(k, v, _)| v.into_iter().map(move |v| (k, v))).collect(), unread)
    };
    let (classes, found, grants, secrets, routes) = futures::join!(classes, found, grants, secrets, routes);
    w.classes = classes;
    for (k, svc, slices) in found {
        w.services.insert(k.clone(), svc);
        w.slices.insert(k, slices);
    }
    w.grants = grants.into_iter().collect();
    w.secrets = secrets.into_iter().collect();
    (w.routes, w.unread) = routes;
    Ok(match kind {
        Kind::Gateway => check_gateway(&o, &w, now),
        Kind::Ingress => check_ingress(&o, &w, now),
        _ => check_route(kind, &o, &w, now),
    })
}

/// ctrl-k: what is read, and the kubectl commands that show the same.
pub fn explain(c: &Cmds, kind: Kind, ns: &str, name: &str) -> Vec<Item> {
    let nsf = format!("-n {}", q(ns));
    let r = format!("{}.{}", kind.plural(), kind.group());
    let mut out = vec![
        note("Worked out from the objects and the conditions their controller set; no request is sent:"),
        c.kubectl(&format!("get {r} {} {nsf} -o yaml", q(name))),
    ];
    if kind == Kind::Ingress {
        out.push(c.kubectl("get ingressclasses"));
    } else {
        out.push(c.kubectl("get gatewayclasses"));
    }
    if kind == Kind::Gateway {
        out.push(note("the routes that name it, and the certificates of its listeners:"));
        out.push(c.kubectl("get httproutes,grpcroutes,tlsroutes,tcproutes,udproutes -A"));
    } else {
        if kind != Kind::Ingress {
            out.push(c.kubectl("get gateways -A -o yaml"));
            out.push(c.kubectl("get referencegrants -A"));
        }
        out.push(note("the Services it names and their endpoints, and the certificates on the way:"));
        out.push(c.kubectl(&format!("get services,endpointslices {nsf}")));
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn cond(t: &str, status: &str, reason: &str) -> Value {
        json!({ "type": t, "status": status, "reason": reason, "message": "m", "observedGeneration": 1 })
    }

    fn gateway() -> Value {
        json!({
            "metadata": { "name": "public", "namespace": "infra", "generation": 1 },
            "spec": { "gatewayClassName": "eg", "listeners": [
                { "name": "http", "port": 80, "protocol": "HTTP", "hostname": "*.example.com" },
                { "name": "tls", "port": 443, "protocol": "HTTPS", "tls": { "certificateRefs": [{ "name": "cert" }] } },
            ] },
            "status": {
                "addresses": [{ "value": "10.0.0.1" }],
                "conditions": [cond("Accepted", "True", ""), cond("Programmed", "True", "")],
                "listeners": [
                    { "name": "http", "attachedRoutes": 1, "conditions": [cond("Accepted", "True", "")] },
                    { "name": "tls", "attachedRoutes": 0, "conditions": [cond("Accepted", "True", "")] },
                ],
            },
        })
    }

    /// shop/web on the http listener, accepted, to the Service web:80.
    fn route() -> Value {
        let parent = json!({ "name": "public", "namespace": "infra", "sectionName": "http" });
        json!({
            "kind": "HTTPRoute",
            "metadata": { "name": "web", "namespace": "shop", "generation": 1 },
            "spec": { "parentRefs": [parent.clone()], "hostnames": ["a.example.com"], "rules": [{ "backendRefs": [{ "name": "web", "port": 80 }] }] },
            "status": { "parents": [{ "parentRef": parent, "conditions": [cond("Accepted", "True", ""), cond("ResolvedRefs", "True", "")] }] },
        })
    }

    fn slice(ready: bool) -> Value {
        json!({ "ports": [{ "name": "http", "port": 8080 }], "endpoints": [{ "conditions": { "ready": ready }, "targetRef": { "name": "web-1" } }] })
    }

    fn world() -> World {
        let mut w = World {
            classes: Some(Ok(vec![
                json!({ "metadata": { "name": "eg" }, "status": { "conditions": [cond("Accepted", "True", "")] } }),
            ])),
            ..Default::default()
        };
        w.gateways.insert(key("infra", "public"), Lookup::Found(gateway()));
        for ns in ["shop", "far"] {
            let svc = json!({ "spec": { "selector": { "app": "web" }, "ports": [{ "name": "http", "port": 80 }] } });
            w.services.insert(key(ns, "web"), Lookup::Found(svc));
            w.slices.insert(key(ns, "web"), Ok(vec![slice(true)]));
        }
        w
    }

    fn at(v: &mut Value, path: &str, to: Value) {
        *v.pointer_mut(path).unwrap() = to;
    }

    /// The headline, and the broken steps in order.
    fn see(f: Vec<Finding>) -> (String, Vec<String>) {
        (f[0].title.clone(), f[1..].iter().map(|f| f.title.clone()).collect())
    }

    fn route_of(r: &Value, w: &World) -> (String, Vec<String>) {
        see(check_route(Kind::HTTPRoute, r, w, Timestamp::now()))
    }

    #[test]
    fn a_route_that_works() {
        let (title, broken) = route_of(&route(), &world());
        assert!(title.contains("requests reach a ready pod") && broken.is_empty(), "{title} {broken:?}");
    }

    #[test]
    fn the_first_broken_step() {
        let has = |r: &Value, w: &World, head: &str, step: &str| {
            let (title, broken) = route_of(r, w);
            assert!(title.contains(head), "{title}");
            assert!(broken[0].contains(step), "{broken:?}");
        };
        let none = "requests do not reach a pod";
        let mut w = world();
        w.classes = Some(Ok(vec![]));
        has(&route(), &w, none, "GatewayClass eg: does not exist");
        let mut w = world();
        w.gateways.insert(key("infra", "public"), Lookup::Missing);
        has(&route(), &w, none, "Gateway infra/public: does not exist");
        let with = |path: &str, to: Value| {
            let mut gw = gateway();
            at(&mut gw, path, to);
            let mut w = world();
            w.gateways.insert(key("infra", "public"), Lookup::Found(gw));
            w
        };
        has(&route(), &with("/status/conditions", json!([])), none, NOBODY);
        has(
            &route(),
            &with("/status/conditions/1", cond("Programmed", "False", "AddressNotAssigned")),
            none,
            "Programmed is False",
        );
        has(
            &route(),
            &with("/status/listeners/0/conditions/0", cond("Accepted", "False", "PortUnavailable")),
            none,
            "Listener http :80",
        );
        let w = with("/metadata/generation", json!(2));
        assert!(route_of(&route(), &w).1[0].contains("older version"));
        // Attachment, in words with what the listeners want.
        for (reason, words) in [
            ("NotAllowedByListeners", "no listener takes this route"),
            ("NoMatchingListenerHostname", "no listener has one of its hostnames"),
            ("NoMatchingParent", "no listener of that name"),
        ] {
            let mut r = route();
            at(&mut r, "/status/parents/0/conditions/0", cond("Accepted", "False", reason));
            has(&r, &world(), none, words);
        }
        let mut r = route();
        at(&mut r, "/status/parents", json!([]));
        has(&r, &world(), none, NOBODY);
        // Backends.
        let mut w = world();
        w.services.insert(key("shop", "web"), Lookup::Missing);
        has(&route(), &w, none, "Service shop/web does not exist");
        let mut r = route();
        at(&mut r, "/spec/rules/0/backendRefs/0/port", json!(81));
        has(&r, &world(), none, "has no port 81");
        let mut w = world();
        w.slices.insert(key("shop", "web"), Ok(vec![slice(false)]));
        has(&route(), &w, none, "has no ready pod");
        w.slices.insert(key("shop", "web"), Ok(vec![]));
        assert_eq!(
            check_route(Kind::HTTPRoute, &route(), &w, Timestamp::now())[1].evidence,
            ["no pod has the labels app=web"]
        );
    }

    #[test]
    fn some_requests() {
        let mut r = route();
        at(
            &mut r,
            "/spec/rules",
            json!([
                { "backendRefs": [{ "name": "web", "port": 80 }] },
                { "backendRefs": [{ "name": "cart", "port": 80 }] },
                { "filters": [{ "type": "RequestRedirect" }] },
            ]),
        );
        let mut w = world();
        w.services.insert(key("shop", "cart"), Lookup::Missing);
        let (title, broken) = route_of(&r, &w);
        assert!(title.contains("some requests do not"), "{title}");
        assert_eq!(broken, ["Backend rule 2 → cart:80: Service shop/cart does not exist"]);
        // A backend that gets nothing is no failure; all of them are.
        at(
            &mut r,
            "/spec/rules",
            json!([{ "backendRefs": [{ "name": "web", "port": 80 }, { "name": "cart", "port": 80, "weight": 0 }] }]),
        );
        assert!(route_of(&r, &w).1.is_empty());
        at(&mut r, "/spec/rules", json!([{ "backendRefs": [{ "name": "web", "port": 80, "weight": 0 }] }]));
        assert!(route_of(&r, &w).1[0].contains("weight 0"));
        // The controller knows something the checks do not see.
        let mut r = route();
        at(&mut r, "/status/parents/0/conditions/1", cond("ResolvedRefs", "False", "UnsupportedProtocol"));
        assert!(route_of(&r, &world()).1[0].contains("UnsupportedProtocol"));
        // One of two parents works; a Service parent is not followed.
        let mut r = route();
        let mesh = json!({ "kind": "Service", "name": "web" });
        let own = r["spec"]["parentRefs"][0].clone();
        let lost = json!({ "name": "gone", "namespace": "infra" });
        at(&mut r, "/spec/parentRefs", json!([own, lost, mesh]));
        let mut w = world();
        w.gateways.insert(key("infra", "gone"), Lookup::Missing);
        assert!(route_of(&r, &w).0.contains("some requests do not"));
    }

    #[test]
    fn what_is_not_known_to_be_broken() {
        let with = |f: &dyn Fn(&mut Value)| {
            let mut gw = gateway();
            f(&mut gw);
            let mut w = world();
            w.gateways.insert(key("infra", "public"), Lookup::Found(gw));
            w
        };
        // Listener statuses that are old, or not written at all.
        let w = with(&|gw| at(gw, "/status/listeners/0/conditions/0/observedGeneration", json!(0)));
        assert!(route_of(&route(), &w).0.contains("may not reach"), "{}", route_of(&route(), &w).0);
        let w = with(&|gw| at(gw, "/status/listeners", json!([])));
        assert!(route_of(&route(), &w).0.contains("requests reach a ready pod"));
        // One listener of two is broken: HTTPS fails, HTTP works.
        let mut both = route();
        both["spec"]["parentRefs"][0].as_object_mut().unwrap().remove("sectionName");
        both["status"]["parents"][0]["parentRef"].as_object_mut().unwrap().remove("sectionName");
        let mut w = world();
        w.secrets.insert(key("infra", "cert"), Lookup::Missing);
        assert!(route_of(&both, &w).0.contains("some requests do not"), "{}", route_of(&both, &w).0);
        // Accepted, and still being set up.
        let w = with(&|gw| at(gw, "/status/conditions/1", cond("Programmed", "Unknown", "Pending")));
        assert!(route_of(&route(), &w).1[0].contains("not set up yet"));
        // A parent of another kind still has a status.
        let mut other = route();
        at(&mut other, "/spec/parentRefs", json!([{ "kind": "ListenerSet", "name": "set" }]));
        at(
            &mut other,
            "/status/parents",
            json!([{ "parentRef": { "kind": "ListenerSet", "name": "set" }, "conditions": [cond("Accepted", "False", "NotAllowedByListeners")] }]),
        );
        assert!(route_of(&other, &world()).0.contains("do not reach a pod"));
        at(&mut other, "/status/parents/0/conditions/0", cond("Accepted", "True", ""));
        let f = check_route(Kind::HTTPRoute, &other, &world(), Timestamp::now());
        assert!(f[0].evidence[0].contains("is not looked at"), "{:?}", f[0].evidence);
        // Every request of the rule goes to the missing one.
        let mut r = route();
        at(
            &mut r,
            "/spec/rules",
            json!([{ "backendRefs": [{ "name": "web", "port": 80, "weight": 0 }, { "name": "cart", "port": 80 }] }]),
        );
        let mut w = world();
        w.services.insert(key("shop", "cart"), Lookup::Missing);
        assert!(route_of(&r, &w).0.contains("requests do not reach a pod"));
    }

    #[test]
    fn services_behind_a_route() {
        let mut w = world();
        w.slices.insert(
            key("shop", "web"),
            Ok(vec![json!({ "ports": null, "endpoints": [{ "conditions": { "ready": true } }] })]),
        );
        assert!(route_of(&route(), &w).1[0].contains("target port"), "{:?}", route_of(&route(), &w).1);
        let mut w = world();
        w.services.insert(
            key("shop", "web"),
            Lookup::Found(json!({ "spec": { "type": "ExternalName", "externalName": "x.example.com" } })),
        );
        assert!(route_of(&route(), &w).1.is_empty(), "it may list no ports");
        let both = json!({ "spec": { "ports": [{ "name": "udp", "port": 80, "protocol": "UDP" }, { "name": "http", "port": 80, "protocol": "TCP" }] } });
        w.services.insert(key("shop", "web"), Lookup::Found(both));
        assert!(route_of(&route(), &w).1.is_empty(), "the TCP port of that number");
    }

    #[test]
    fn reference_grants() {
        let grant = |from_ns: &str, kind: &str, to: Value| json!({ "spec": { "from": [{ "group": GATEWAY, "kind": kind, "namespace": from_ns }], "to": [to] } });
        let any = || json!({ "group": "", "kind": "Service" });
        let ok = |g: Value| granted(&[g], "HTTPRoute", "shop", "web");
        assert!(ok(grant("shop", "HTTPRoute", any())));
        assert!(ok(grant("shop", "HTTPRoute", json!({ "group": "", "kind": "Service", "name": "web" }))));
        assert!(!ok(grant("shop", "HTTPRoute", json!({ "group": "", "kind": "Service", "name": "other" }))));
        assert!(!ok(grant("shop", "HTTPRoute", json!({ "group": "", "kind": "Secret" }))));
        assert!(!ok(grant("else", "HTTPRoute", any())) && !ok(grant("shop", "GRPCRoute", any())));
        let mut r = route();
        at(&mut r, "/spec/rules/0/backendRefs/0", json!({ "name": "web", "namespace": "far", "port": 80 }));
        let mut w = world();
        w.grants.insert("far".into(), Ok(vec![]));
        assert!(route_of(&r, &w).1[0].contains("no ReferenceGrant in far"));
        w.grants.insert("far".into(), Ok(vec![grant("shop", "HTTPRoute", any())]));
        assert!(route_of(&r, &w).1.is_empty());
    }

    #[test]
    fn gateways_and_their_routes() {
        let mut w = world();
        w.secrets.insert(key("infra", "cert"), Lookup::Missing);
        let mut refused = route();
        at(&mut refused, "/status/parents/0/conditions/0", cond("Accepted", "False", "NoMatchingListenerHostname"));
        w.routes = vec![(Kind::HTTPRoute, route()), (Kind::HTTPRoute, refused)];
        let f = check_gateway(&gateway(), &w, Timestamp::now());
        assert!(f[0].title.contains("some listeners take no requests"), "{}", f[0].title);
        assert_eq!(f[1].title, "TLS Secret infra/cert: does not exist");
        let routes = f.last().unwrap();
        assert_eq!((routes.check, routes.severity, routes.evidence.len()), ("routes", Severity::Warn, 2));
        let cert = |days: i64| {
            let t = |d: i64| Timestamp::now() + jiff::SignedDuration::from_hours(24 * d);
            Lookup::Found(Tls {
                cert: Some(x509::Cert { not_before: t(-90), not_after: t(days), cn: None, dns: None }),
            })
        };
        w.secrets.insert(key("infra", "cert"), cert(-1));
        assert!(check_gateway(&gateway(), &w, Timestamp::now())[1].title.contains("expired on"));
        w.secrets.insert(key("infra", "cert"), cert(30));
        w.routes.truncate(1);
        assert!(check_gateway(&gateway(), &w, Timestamp::now())[0].title.ends_with("takes requests"));
    }

    #[test]
    fn hostnames() {
        assert!(hosts_meet("*.example.com", "a.example.com") && hosts_meet("a.example.com", "*.example.com"));
        assert!(hosts_meet("*.a.example.com", "*.example.com"));
        assert!(!hosts_meet("*.example.com", "example.com") && !hosts_meet("a.example.com", "b.example.com"));
    }

    #[test]
    fn ingresses() {
        let ing = |class: Value, svc: &str| {
            json!({
                "metadata": { "name": "web", "namespace": "shop" },
                "spec": { "ingressClassName": class, "rules": [{ "host": "a", "http": { "paths": [
                    { "path": "/", "backend": { "service": { "name": svc, "port": { "name": "http" } } } },
                ] } }] },
                "status": { "loadBalancer": { "ingress": [{ "ip": "10.0.0.1" }] } },
            })
        };
        let class = |name: &str, controller: &str, default: &str| {
            json!({
                "metadata": { "name": name, "annotations": { "ingressclass.kubernetes.io/is-default-class": default } },
                "spec": { "controller": controller },
            })
        };
        let mut w = world();
        w.services.insert(key("shop", "cart"), Lookup::Missing);
        w.classes = Some(Ok(vec![class("other", "x/y", "false")]));
        let run = |i: &Value, w: &World| see(check_ingress(i, w, Timestamp::now()));
        assert!(run(&ing(json!("other"), "web"), &w).1.is_empty());
        assert!(run(&ing(json!("other"), "cart"), &w).1[0].contains("does not exist"));
        assert!(run(&ing(json!("gone"), "web"), &w).0.contains("do not reach a pod"));
        assert!(run(&ing(Value::Null, "web"), &w).0.contains("may not reach"), "its address may be an old one");
        let none = World { classes: Some(Ok(vec![])), ..world() };
        assert!(run(&ing(Value::Null, "web"), &none).1.is_empty(), "a controller that needs no class");
        let mut idle = ing(Value::Null, "web");
        idle["status"] = json!({});
        assert!(run(&idle, &w).1[0].contains("no default one"));
        w.classes = Some(Ok(vec![class("nginx", NGINX, "true")]));
        assert_eq!(run(&ing(Value::Null, "web"), &w).1, [NGINX_NOTE]);
        let mut old = ing(Value::Null, "web");
        old["metadata"]["annotations"] = json!({ "kubernetes.io/ingress.class": "mine" });
        assert_eq!(ingress_class(&old, &[]).as_deref(), Some("mine"));
        assert!(run(&old, &w).1.is_empty(), "a class only its controller knows");
    }

    #[test]
    fn the_doctor() {
        let now = Timestamp::now();
        assert!(doctor(Kind::HTTPRoute, &route(), now).is_empty() && doctor(Kind::Gateway, &gateway(), now).is_empty());
        let mut r = route();
        at(&mut r, "/status/parents/0/conditions/1", cond("ResolvedRefs", "False", "BackendNotFound"));
        assert_eq!(doctor(Kind::HTTPRoute, &r, now)[0].0, "route-broken");
        let mut gw = gateway();
        let mut c = cond("Programmed", "False", "Pending");
        c["lastTransitionTime"] = json!((now - jiff::SignedDuration::from_secs(400)).to_string());
        at(&mut gw, "/status/conditions/1", c.clone());
        assert_eq!(doctor(Kind::Gateway, &gw, now)[0].0, "gateway-not-ready");
        c["lastTransitionTime"] = json!((now - jiff::SignedDuration::from_secs(30)).to_string());
        at(&mut gw, "/status/conditions/1", c);
        assert!(doctor(Kind::Gateway, &gw, now).is_empty(), "new ones take a moment");
    }
}
