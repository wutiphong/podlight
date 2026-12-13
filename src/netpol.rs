//! `netpol`: what the NetworkPolicies say about a pod. A pod is isolated in a
//! direction (ingress, egress) as soon as one policy of its namespace selects
//! it for that direction, and then only what some rule of some selecting
//! policy allows gets through (the union). This works that out for one pod
//! (the policies that apply and their rules, written out) and for a
//! connection from pod A to pod B on a port: allowed when A's egress allows
//! B and B's ingress allows A.
//!
//! Everything is a pure function over what [`run_pod`], [`run_reach`] and
//! [`run_namespace`] fetched, so the rules are tested from fixtures. It is
//! what the policies say, not a test: the network plugin must enforce them.

use std::{collections::BTreeMap, net::IpAddr};

use anyhow::{Result, anyhow};
use k8s_openapi::{
    api::{
        core::v1::{Namespace, Pod, Service},
        networking::v1::{NetworkPolicy, NetworkPolicyPeer, NetworkPolicyPort},
    },
    apimachinery::pkg::{apis::meta::v1::LabelSelector, util::intstr::IntOrString},
};
use kube::{Api, api::ListParams};
use serde::Serialize;

use crate::{
    explain::{Cmds, Item, note, q},
    k8s::{Kube, short_error},
};

/// Said at the top of every answer: policies do nothing without a plugin
/// that enforces them, and that cannot be told from the API.
pub const ENFORCED_NOTE: &str =
    "Worked out from the NetworkPolicies, not tried: the cluster's network plugin must enforce them.";

/// The label the API server puts on every namespace (since 1.21), so a
/// namespaceSelector can name one.
const NS_NAME_LABEL: &str = "kubernetes.io/metadata.name";

/// Pods named per policy in the namespace summary; the rest are counted.
const MAX_PODS_NAMED: usize = 10;

pub type Labels = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Ingress,
    Egress,
}

impl Direction {
    pub fn word(self) -> &'static str {
        match self {
            Direction::Ingress => "ingress",
            Direction::Egress => "egress",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Direction::Ingress => "Ingress",
            Direction::Egress => "Egress",
        }
    }

    /// The peer's side of a rule.
    fn peer_word(self) -> &'static str {
        match self {
            Direction::Ingress => "from",
            Direction::Egress => "to",
        }
    }
}

/// A port a container declares, for named ports.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ContainerPort {
    pub name: String,
    pub port: i32,
    pub protocol: String,
}

/// What the rules need of a pod.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PodInfo {
    pub namespace: String,
    pub name: String,
    pub labels: Labels,
    /// Empty while the pod has no IP yet.
    pub ips: Vec<String>,
    pub ports: Vec<ContainerPort>,
    pub host_network: bool,
}

impl PodInfo {
    pub fn from_pod(p: &Pod) -> Self {
        let status = p.status.as_ref();
        let mut ips: Vec<String> =
            status.and_then(|s| s.pod_ips.as_ref()).into_iter().flatten().map(|i| i.ip.clone()).collect();
        if ips.is_empty() {
            ips.extend(status.and_then(|s| s.pod_ip.clone()).filter(|ip| !ip.is_empty()));
        }
        let spec = p.spec.as_ref();
        // Sidecars (init containers that keep running) serve ports too.
        let containers = spec.into_iter().flat_map(|s| s.containers.iter().chain(s.init_containers.iter().flatten()));
        let ports = containers
            .flat_map(|c| c.ports.iter().flatten())
            .map(|cp| ContainerPort {
                name: cp.name.clone().unwrap_or_default(),
                port: cp.container_port,
                protocol: cp.protocol.clone().unwrap_or_else(|| "TCP".into()),
            })
            .collect();
        PodInfo {
            namespace: p.metadata.namespace.clone().unwrap_or_default(),
            name: p.metadata.name.clone().unwrap_or_default(),
            labels: p.metadata.labels.clone().unwrap_or_default(),
            ips,
            ports,
            host_network: spec.and_then(|s| s.host_network) == Some(true),
        }
    }

    pub fn id(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }
}

/// What was fetched: the policies of the namespaces involved and their
/// namespaces' labels.
#[derive(Default)]
pub struct World {
    pub policies: Vec<NetworkPolicy>,
    pub namespaces: BTreeMap<String, Labels>,
    /// What could not be read, said with the answer.
    pub notes: Vec<String>,
}

impl World {
    /// A namespace's labels, with the name label the API server sets (so a
    /// namespace read without permission still matches by name).
    fn ns_labels(&self, ns: &str) -> Labels {
        let mut l = self.namespaces.get(ns).cloned().unwrap_or_default();
        l.entry(NS_NAME_LABEL.into()).or_insert_with(|| ns.to_string());
        l
    }

    /// The policies that select `pod` for `dir`, by name.
    pub fn selecting(&self, pod: &PodInfo, dir: Direction) -> Vec<&NetworkPolicy> {
        let mut v: Vec<&NetworkPolicy> =
            self.policies.iter().filter(|p| selects(p, pod) && applies_to(p, dir)).collect();
        v.sort_by_key(|p| name(p));
        v
    }
}

fn name(p: &NetworkPolicy) -> &str {
    p.metadata.name.as_deref().unwrap_or_default()
}

fn namespace(p: &NetworkPolicy) -> &str {
    p.metadata.namespace.as_deref().unwrap_or_default()
}

/// The directions a policy isolates, as (ingress, egress). Without
/// `policyTypes` (the API server fills it in on create, so this is for
/// objects from elsewhere): Ingress, plus Egress when it has egress rules.
pub fn policy_types(p: &NetworkPolicy) -> (bool, bool) {
    let spec = p.spec.as_ref();
    match spec.and_then(|s| s.policy_types.as_ref()) {
        Some(t) => (t.iter().any(|t| t == "Ingress"), t.iter().any(|t| t == "Egress")),
        None => (true, spec.and_then(|s| s.egress.as_ref()).is_some_and(|e| !e.is_empty())),
    }
}

fn applies_to(p: &NetworkPolicy, dir: Direction) -> bool {
    let (i, e) = policy_types(p);
    if dir == Direction::Ingress { i } else { e }
}

/// Whether the policy selects the pod: same namespace, and its podSelector
/// (empty or missing: every pod) matches the pod's labels.
pub fn selects(p: &NetworkPolicy, pod: &PodInfo) -> bool {
    namespace(p) == pod.namespace
        && selector_matches(p.spec.as_ref().and_then(|s| s.pod_selector.as_ref()), &pod.labels)
}

// ----- label selectors -----

/// A label selector against labels: every matchLabels pair and every
/// matchExpressions requirement (In, NotIn, Exists, DoesNotExist). Missing or
/// empty matches everything.
pub fn selector_matches(sel: Option<&LabelSelector>, labels: &Labels) -> bool {
    let Some(sel) = sel else { return true };
    sel.match_labels.iter().flatten().all(|(k, v)| labels.get(k) == Some(v))
        && sel.match_expressions.iter().flatten().all(|r| {
            matches!(r.operator.as_str(), "In" | "NotIn" | "Exists" | "DoesNotExist")
                && crate::why::requirement_ok(
                    &r.operator,
                    r.values.as_deref().unwrap_or_default(),
                    labels.get(&r.key).map(String::as_str),
                )
        })
}

/// The selector's requirements as kubectl writes them (`app=web`,
/// `tier in (a,b)`, `!debug`).
fn requirements(sel: Option<&LabelSelector>) -> Vec<String> {
    let Some(sel) = sel else { return Vec::new() };
    let mut out: Vec<String> = sel.match_labels.iter().flatten().map(|(k, v)| format!("{k}={v}")).collect();
    for r in sel.match_expressions.iter().flatten() {
        let values = r.values.as_deref().unwrap_or_default().join(",");
        out.push(match r.operator.as_str() {
            "In" => format!("{} in ({values})", r.key),
            "NotIn" => format!("{} notin ({values})", r.key),
            "Exists" => r.key.clone(),
            "DoesNotExist" => format!("!{}", r.key),
            op => format!("{} {op} ({values})", r.key),
        });
    }
    out
}

/// A selector as a `-l` label selector query (empty: everything), to list
/// the pods a policy selects.
pub fn selector_query(sel: Option<&LabelSelector>) -> String {
    requirements(sel).join(",")
}

/// A selector for reading; `None` when it selects everything.
fn selector_text(sel: Option<&LabelSelector>) -> Option<String> {
    let r = requirements(sel);
    (!r.is_empty()).then(|| r.join(", "))
}

fn labels_text(l: &Labels) -> String {
    if l.is_empty() {
        "no labels".into()
    } else {
        l.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
    }
}

// ----- peers -----

/// A peer as words: `pods app=web in shop`, `every pod in namespaces
/// team=shop`, `10.0.0.0/8 except 10.1.0.0/16`.
fn peer_text(peer: &NetworkPolicyPeer, policy_ns: &str) -> String {
    if let Some(b) = &peer.ip_block {
        let except = b.except.as_deref().unwrap_or_default();
        return if except.is_empty() { b.cidr.clone() } else { format!("{} except {}", b.cidr, except.join(", ")) };
    }
    let pods = match selector_text(peer.pod_selector.as_ref()) {
        Some(s) => format!("pods {s}"),
        None => "every pod".into(),
    };
    match &peer.namespace_selector {
        None => format!("{pods} in {policy_ns}"),
        Some(ns) => match selector_text(Some(ns)) {
            Some(s) => format!("{pods} in namespaces {s}"),
            None => format!("{pods} in every namespace"),
        },
    }
}

/// Whether a peer covers pod `other` (whose namespace has `ns_labels`).
fn peer_matches(peer: &NetworkPolicyPeer, policy_ns: &str, other: &PodInfo, ns_labels: &Labels) -> bool {
    if let Some(b) = &peer.ip_block {
        let except = b.except.as_deref().unwrap_or_default();
        return other.ips.iter().any(|ip| {
            cidr_contains(&b.cidr, ip) == Some(true) && !except.iter().any(|x| cidr_contains(x, ip) == Some(true))
        });
    }
    let ns_ok = match &peer.namespace_selector {
        None => other.namespace == policy_ns,
        Some(sel) => selector_matches(Some(sel), ns_labels),
    };
    // A peer with neither selector nor ipBlock is refused by the API server.
    let any = peer.pod_selector.is_some() || peer.namespace_selector.is_some();
    any && ns_ok && selector_matches(peer.pod_selector.as_ref(), &other.labels)
}

/// An address as bits, with the family's width.
fn ip_bits(ip: IpAddr) -> (u128, u32) {
    match ip {
        IpAddr::V4(a) => (u32::from(a) as u128, 32),
        IpAddr::V6(a) => (u128::from(a), 128),
    }
}

/// Whether `cidr` (`10.0.0.0/8`, `fd00::/8`, or one address) holds `ip`;
/// `None` when either does not parse. IPv4 never matches IPv6.
pub fn cidr_contains(cidr: &str, ip: &str) -> Option<bool> {
    let (net, prefix) = match cidr.split_once('/') {
        Some((a, p)) => (a.trim().parse::<IpAddr>().ok()?, Some(p.trim().parse::<u32>().ok()?)),
        None => (cidr.trim().parse::<IpAddr>().ok()?, None),
    };
    let ip = ip.trim().parse::<IpAddr>().ok()?;
    let ((n, width), (a, w2)) = (ip_bits(net), ip_bits(ip));
    let prefix = prefix.unwrap_or(width);
    if prefix > width {
        return None;
    }
    if width != w2 {
        return Some(false);
    }
    if prefix == 0 {
        return Some(true);
    }
    Some((n ^ a) >> (width - prefix) == 0)
}

// ----- ports -----

fn protocol(p: &NetworkPolicyPort) -> &str {
    p.protocol.as_deref().unwrap_or("TCP")
}

fn port_text(p: &NetworkPolicyPort) -> String {
    let proto = protocol(p);
    match (&p.port, p.end_port) {
        (None, _) => format!("every {proto} port"),
        (Some(IntOrString::Int(n)), Some(end)) if end > *n => format!("{proto} {n}-{end}"),
        (Some(IntOrString::Int(n)), _) => format!("{proto} {n}"),
        (Some(IntOrString::String(s)), _) => format!("{proto} port named {s}"),
    }
}

fn ports_text(ports: &[NetworkPolicyPort]) -> String {
    if ports.is_empty() { "any port".into() } else { ports.iter().map(port_text).collect::<Vec<_>>().join(", ") }
}

/// Whether one port entry covers `port`/`proto` on the destination pod `dest`:
/// a number (with endPort, a range), a name resolved against `dest`'s
/// container ports, or none (every port of the protocol).
fn port_matches(p: &NetworkPolicyPort, dest: &PodInfo, port: i32, proto: &str) -> bool {
    if !protocol(p).eq_ignore_ascii_case(proto) {
        return false;
    }
    match &p.port {
        None => true,
        Some(IntOrString::Int(n)) => port >= *n && port <= p.end_port.unwrap_or(*n).max(*n),
        Some(IntOrString::String(name)) => {
            dest.ports.iter().any(|c| &c.name == name && c.port == port && c.protocol.eq_ignore_ascii_case(proto))
        }
    }
}

/// An empty list of ports means every port.
fn ports_match(ports: &[NetworkPolicyPort], dest: &PodInfo, port: i32, proto: &str) -> bool {
    ports.is_empty() || ports.iter().any(|p| port_matches(p, dest, port, proto))
}

// ----- rules -----

/// One rule of a policy in one direction: its peers (empty: everywhere)
/// and ports (empty: every port).
struct Rule<'a> {
    peers: &'a [NetworkPolicyPeer],
    ports: &'a [NetworkPolicyPort],
}

fn rules(p: &NetworkPolicy, dir: Direction) -> Vec<Rule<'_>> {
    let Some(spec) = p.spec.as_ref() else { return Vec::new() };
    match dir {
        Direction::Ingress => spec
            .ingress
            .iter()
            .flatten()
            .map(|r| Rule {
                peers: r.from.as_deref().unwrap_or_default(),
                ports: r.ports.as_deref().unwrap_or_default(),
            })
            .collect(),
        Direction::Egress => spec
            .egress
            .iter()
            .flatten()
            .map(|r| Rule { peers: r.to.as_deref().unwrap_or_default(), ports: r.ports.as_deref().unwrap_or_default() })
            .collect(),
    }
}

/// A rule in words: `from pods app=frontend in namespaces team=shop, on TCP 8080`.
fn rule_text(r: &Rule, dir: Direction, policy_ns: &str) -> String {
    let peers = if r.peers.is_empty() {
        "anywhere".to_string()
    } else {
        r.peers.iter().map(|p| peer_text(p, policy_ns)).collect::<Vec<_>>().join(" or ")
    };
    format!("{} {peers}, on {}", dir.peer_word(), ports_text(r.ports))
}

// ----- one pod -----

/// A policy that selects the pod, and its rules in one direction (none:
/// it allows nothing that way).
#[derive(Clone, Debug, Serialize)]
pub struct PolicyRules {
    pub name: String,
    pub rules: Vec<String>,
}

/// One direction of a pod.
#[derive(Clone, Debug, Serialize)]
pub struct Side {
    pub direction: Direction,
    /// Some policy selects the pod for this direction.
    pub isolated: bool,
    pub policies: Vec<PolicyRules>,
}

/// The policies that apply to a pod, both ways.
#[derive(Clone, Debug, Serialize)]
pub struct PodReport {
    pub pod: PodInfo,
    pub ingress: Side,
    pub egress: Side,
    pub notes: Vec<String>,
}

fn side(world: &World, pod: &PodInfo, dir: Direction) -> Side {
    let policies: Vec<PolicyRules> = world
        .selecting(pod, dir)
        .into_iter()
        .map(|p| PolicyRules {
            name: name(p).to_string(),
            rules: rules(p, dir).iter().map(|r| rule_text(r, dir, namespace(p))).collect(),
        })
        .collect();
    Side { direction: dir, isolated: !policies.is_empty(), policies }
}

pub fn pod_report(world: &World, pod: &PodInfo) -> PodReport {
    PodReport {
        pod: pod.clone(),
        ingress: side(world, pod, Direction::Ingress),
        egress: side(world, pod, Direction::Egress),
        notes: world.notes.clone(),
    }
}

/// Lines about the pod itself that change what the rules mean.
fn pod_notes(pod: &PodInfo, who: &str) -> Vec<String> {
    let mut out = Vec::new();
    if pod.host_network {
        out.push(format!("▲ {who} uses the host network: NetworkPolicies do not apply to it"));
    } else if pod.ips.is_empty() {
        out.push(format!("▲ {who} has no IP yet: ipBlock rules cannot match it"));
    }
    out
}

impl PodReport {
    pub fn title(&self) -> String {
        format!("NetPol(pod/{})", self.pod.name)
    }

    pub fn render(&self) -> String {
        let p = &self.pod;
        let mut out = vec![format!("▲ {ENFORCED_NOTE}")];
        out.extend(self.notes.iter().map(|n| format!("▲ {n}")));
        out.push(String::new());
        let ip = if p.ips.is_empty() { "no IP yet".to_string() } else { format!("IP {}", p.ips.join(", ")) };
        out.push(format!("Pod {} · {} · {ip}", p.id(), labels_text(&p.labels)));
        out.extend(pod_notes(p, "it"));
        for s in [&self.ingress, &self.egress] {
            out.push(String::new());
            let dir = s.direction.word();
            if p.host_network {
                out.push(format!("{}: not isolated (host network): all {dir} allowed", s.direction.title()));
            } else if !s.isolated {
                out.push(format!(
                    "{}: not isolated (no policy selects it for {dir}): all {dir} allowed",
                    s.direction.title()
                ));
                continue;
            } else {
                let n = s.policies.len();
                out.push(format!(
                    "{}: isolated by {n} {}; allowed is what any of their rules allows",
                    s.direction.title(),
                    if n == 1 { "policy" } else { "policies" }
                ));
            }
            for pol in &s.policies {
                out.push(format!("  {}", pol.name));
                if pol.rules.is_empty() {
                    out.push(format!("    ▲ denies all {dir}"));
                }
                for r in &pol.rules {
                    out.push(format!("    • {r}"));
                }
            }
        }
        out.join("\n")
    }
}

// ----- a namespace -----

/// One policy of a namespace: what it selects and its rules.
#[derive(Clone, Debug, Serialize)]
pub struct PolicySummary {
    pub name: String,
    /// The podSelector, as `-l` takes it (empty: every pod).
    pub selector: String,
    pub pods: Vec<String>,
    /// `None` when the policy does not isolate that direction.
    pub ingress: Option<Vec<String>>,
    pub egress: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct NsReport {
    pub namespace: String,
    pub policies: Vec<PolicySummary>,
    /// Pods no policy selects: open both ways.
    pub unselected: Vec<String>,
    pub notes: Vec<String>,
}

pub fn ns_report(world: &World, ns: &str, pods: &[PodInfo]) -> NsReport {
    let mut policies: Vec<&NetworkPolicy> = world.policies.iter().filter(|p| namespace(p) == ns).collect();
    policies.sort_by_key(|p| name(p));
    let summaries = policies
        .iter()
        .map(|p| {
            let (i, e) = policy_types(p);
            let texts = |dir| rules(p, dir).iter().map(|r| rule_text(r, dir, ns)).collect::<Vec<_>>();
            PolicySummary {
                name: name(p).to_string(),
                selector: selector_query(p.spec.as_ref().and_then(|s| s.pod_selector.as_ref())),
                pods: pods.iter().filter(|pod| selects(p, pod)).map(|pod| pod.name.clone()).collect(),
                ingress: i.then(|| texts(Direction::Ingress)),
                egress: e.then(|| texts(Direction::Egress)),
            }
        })
        .collect();
    let unselected =
        pods.iter().filter(|pod| !policies.iter().any(|p| selects(p, pod))).map(|p| p.name.clone()).collect();
    NsReport { namespace: ns.to_string(), policies: summaries, unselected, notes: world.notes.clone() }
}

impl NsReport {
    pub fn render(&self) -> String {
        let mut out = vec![format!("▲ {ENFORCED_NOTE}")];
        out.extend(self.notes.iter().map(|n| format!("▲ {n}")));
        out.push(String::new());
        if self.policies.is_empty() {
            out.push(format!("No NetworkPolicy in {}: every pod is open both ways.", self.namespace));
            return out.join("\n");
        }
        out.push(format!("NetworkPolicies in {} ({})", self.namespace, self.policies.len()));
        for p in &self.policies {
            out.push(String::new());
            let what = if p.selector.is_empty() { "every pod".to_string() } else { format!("pods {}", p.selector) };
            let mut named: Vec<String> = p.pods.iter().take(MAX_PODS_NAMED).cloned().collect();
            if p.pods.len() > MAX_PODS_NAMED {
                named.push(format!("{} more", p.pods.len() - MAX_PODS_NAMED));
            }
            let list = if named.is_empty() { String::new() } else { format!(": {}", named.join(", ")) };
            out.push(format!("{} · selects {what} ({} now{list})", p.name, p.pods.len()));
            for (dir, rules) in [(Direction::Ingress, &p.ingress), (Direction::Egress, &p.egress)] {
                let Some(rules) = rules else { continue };
                if rules.is_empty() {
                    out.push(format!("  ▲ denies all {}", dir.word()));
                }
                for r in rules {
                    out.push(format!("  • {} {r}", dir.word()));
                }
            }
        }
        if !self.unselected.is_empty() {
            out.push(String::new());
            out.push(format!("Not selected by any policy (open both ways): {}", self.unselected.join(", ")));
        }
        out.join("\n")
    }
}

// ----- pod A to pod B -----

/// One direction's say in a connection.
#[derive(Clone, Debug, Serialize)]
pub struct Verdict {
    pub direction: Direction,
    /// The pod whose policies decide (A for egress, B for ingress).
    pub pod: String,
    pub isolated: bool,
    pub allowed: bool,
    /// The policies that select the pod this way.
    pub policies: Vec<String>,
    /// What allows it, or on denial what each policy allows and what is missing.
    pub reasons: Vec<String>,
}

/// Whether pod A may reach pod B on a port, worked out from the policies.
#[derive(Clone, Debug, Serialize)]
pub struct Reach {
    pub from: String,
    pub to: String,
    pub port: i32,
    /// The container port's name, when the port was given by name.
    pub port_name: Option<String>,
    pub protocol: String,
    pub allowed: bool,
    pub egress: Verdict,
    pub ingress: Verdict,
    pub notes: Vec<String>,
}

/// What `other` is, as far as the peers of a rule ask: its labels, its
/// namespace, its IP.
fn peer_facts(peers: &[NetworkPolicyPeer], policy_ns: &str, other: &PodInfo, who: &str, ns_labels: &Labels) -> String {
    let mut facts = Vec::new();
    if peers.iter().any(|p| p.pod_selector.is_some()) {
        facts.push(format!("has {}", labels_text(&other.labels)));
    }
    let by_ns = peers.iter().any(|p| p.namespace_selector.is_some());
    let other_ns =
        peers.iter().any(|p| p.ip_block.is_none() && p.namespace_selector.is_none()) && other.namespace != policy_ns;
    if by_ns {
        // The name label is implied by the name.
        let mut shown = ns_labels.clone();
        shown.remove(NS_NAME_LABEL);
        facts.push(format!("is in namespace {} ({})", other.namespace, labels_text(&shown)));
    } else if other_ns {
        facts.push(format!("is in namespace {}", other.namespace));
    }
    if peers.iter().any(|p| p.ip_block.is_some()) {
        facts.push(if other.ips.is_empty() {
            "has no IP yet".to_string()
        } else {
            format!("has IP {}", other.ips.join(", "))
        });
    }
    format!("{who} {}", facts.join(", "))
}

/// The say of `subject`'s policies in `dir` on traffic with `other`, to the
/// destination pod `dest` (B either way) on `port`/`proto`.
#[allow(clippy::too_many_arguments)]
fn verdict(
    world: &World,
    dir: Direction,
    subject: &PodInfo,
    other: &PodInfo,
    other_name: &str,
    dest: &PodInfo,
    port: i32,
    proto: &str,
) -> Verdict {
    let mut v = Verdict {
        direction: dir,
        pod: subject.id(),
        isolated: false,
        allowed: true,
        policies: Vec::new(),
        reasons: Vec::new(),
    };
    if subject.host_network {
        v.reasons.push(format!("{} uses the host network: NetworkPolicies do not apply to it", subject.id()));
        return v;
    }
    let selecting = world.selecting(subject, dir);
    if selecting.is_empty() {
        v.reasons.push(format!("not isolated: no policy selects {} for {}", subject.id(), dir.word()));
        return v;
    }
    v.isolated = true;
    v.policies = selecting.iter().map(|p| name(p).to_string()).collect();
    let ns_labels = world.ns_labels(&other.namespace);
    let mut allowed_by = Vec::new();
    let mut missing = Vec::new();
    for p in &selecting {
        let rs = rules(p, dir);
        if rs.is_empty() {
            missing.push(format!("policy {} denies all {}", name(p), dir.word()));
        }
        for r in &rs {
            let peers_ok =
                r.peers.is_empty() || r.peers.iter().any(|x| peer_matches(x, namespace(p), other, &ns_labels));
            let ports_ok = ports_match(r.ports, dest, port, proto);
            let text = rule_text(r, dir, namespace(p));
            if peers_ok && ports_ok {
                allowed_by.push(format!("policy {} allows {text}", name(p)));
                continue;
            }
            let mut why = Vec::new();
            if !peers_ok {
                why.push(peer_facts(r.peers, namespace(p), other, other_name, &ns_labels));
            }
            if !ports_ok {
                why.push(format!("the port is {proto} {port}"));
            }
            missing.push(format!("policy {} allows only {text}; {}", name(p), why.join("; ")));
        }
    }
    v.allowed = !allowed_by.is_empty();
    v.reasons = if v.allowed { allowed_by } else { missing };
    v
}

/// Whether `a` may reach `b` on `port`/`proto` (`port_name`: how it was asked).
pub fn reach(world: &World, a: &PodInfo, b: &PodInfo, port: i32, port_name: Option<String>, proto: &str) -> Reach {
    let proto = proto.to_uppercase();
    let egress = verdict(world, Direction::Egress, a, b, "B", b, port, &proto);
    let ingress = verdict(world, Direction::Ingress, b, a, "A", b, port, &proto);
    let mut notes = world.notes.clone();
    for (who, p) in [("A", a), ("B", b)] {
        if p.host_network {
            notes.push(format!("{who} ({}) uses the host network: NetworkPolicies do not apply to it, and its traffic comes from the node's IP", p.id()));
        } else if p.ips.is_empty() {
            notes.push(format!("{who} ({}) has no IP yet: ipBlock rules cannot match it", p.id()));
        }
    }
    Reach {
        from: a.id(),
        to: b.id(),
        port,
        port_name,
        protocol: proto,
        allowed: egress.allowed && ingress.allowed,
        egress,
        ingress,
        notes,
    }
}

impl Reach {
    pub fn title(&self) -> String {
        format!("Reach({} → {} {})", self.from, self.to, self.port_text())
    }

    fn port_text(&self) -> String {
        match &self.port_name {
            Some(n) => format!("{} {} ({n})", self.protocol, self.port),
            None => format!("{} {}", self.protocol, self.port),
        }
    }

    pub fn render(&self) -> String {
        let mut out = vec![format!("▲ {ENFORCED_NOTE}")];
        out.extend(self.notes.iter().map(|n| format!("▲ {n}")));
        out.push(String::new());
        let (mark, word) = if self.allowed { ("✓", "allowed") } else { ("✗", "denied") };
        out.push(format!("{mark} {word}: A {} → B {} on {}", self.from, self.to, self.port_text()));
        for (who, v) in [("A's", &self.egress), ("B's", &self.ingress)] {
            out.push(String::new());
            let state = match (v.isolated, v.allowed) {
                (false, _) => "allowed".to_string(),
                (true, true) => format!("allowed (isolated by {})", v.policies.join(", ")),
                (true, false) => format!("denied (isolated by {}; no rule allows it)", v.policies.join(", ")),
            };
            out.push(format!("{who} {} ({}): {state}", v.direction.word(), v.pod));
            let mark = if v.allowed { "✓" } else { "✗" };
            for r in &v.reasons {
                out.push(format!("  {mark} {r}"));
            }
        }
        out.join("\n")
    }
}

// ----- arguments -----

/// `ns/name` or `name` (in `default_ns`).
pub fn parse_target(s: &str, default_ns: &str) -> (String, String) {
    match s.split_once('/') {
        Some((ns, name)) if !ns.is_empty() => (ns.to_string(), name.to_string()),
        Some((_, name)) => (default_ns.to_string(), name.to_string()),
        None => (default_ns.to_string(), s.to_string()),
    }
}

/// `8080`, `8080/udp`, `http` or `http/TCP` as (port or name, protocol).
pub fn parse_port(s: &str) -> Result<(String, String), String> {
    let (port, proto) = match s.split_once('/') {
        Some((p, proto)) => (p, proto.to_uppercase()),
        None => (s, "TCP".to_string()),
    };
    if !matches!(proto.as_str(), "TCP" | "UDP" | "SCTP") {
        return Err(format!("protocol must be TCP, UDP or SCTP, not {proto:?}"));
    }
    if port.is_empty() {
        return Err("a port is needed: a number or a container port's name".into());
    }
    if let Ok(n) = port.parse::<i64>() {
        if !(1..=65535).contains(&n) {
            return Err(format!("port {n} is out of range (1-65535)"));
        }
    } else if !port.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(format!("{port:?} is neither a port number nor a port name"));
    }
    Ok((port.to_string(), proto))
}

/// A port as asked, against B's container ports: (number, the name when given by name).
fn resolve_port(port: &str, proto: &str, b: &PodInfo) -> Result<(i32, Option<String>)> {
    if let Ok(n) = port.parse::<i32>() {
        return Ok((n, None));
    }
    b.ports
        .iter()
        .find(|c| c.name == port && c.protocol.eq_ignore_ascii_case(proto))
        .map(|c| (c.port, Some(port.to_string())))
        .ok_or_else(|| anyhow!("{} has no {proto} container port named {port}", b.id()))
}

// ----- fetching -----

/// A pod; for a missing pod that is a Service's name, a hint naming its pods.
async fn get_pod(kube: &Kube, ns: &str, name: &str) -> Result<Pod> {
    if name.is_empty() || ns.is_empty() {
        return Err(anyhow!("a pod is needed (ns/name or name)"));
    }
    let api: Api<Pod> = Api::namespaced(kube.client.clone(), ns);
    if let Some(p) = api.get_opt(name).await.map_err(|e| anyhow!(short_error(e)))? {
        return Ok(p);
    }
    let svc: Api<Service> = Api::namespaced(kube.client.clone(), ns);
    let Ok(Some(s)) = svc.get_opt(name).await else { return Err(anyhow!("pod {ns}/{name} not found")) };
    let sel = s.spec.and_then(|s| s.selector).unwrap_or_default();
    if sel.is_empty() {
        return Err(anyhow!("{ns}/{name} is a Service without a selector, not a pod: name one of the pods behind it"));
    }
    let q = sel.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
    let pods = api.list(&ListParams::default().labels(&q)).await.map(|l| l.items).unwrap_or_default();
    let names: Vec<String> = pods.iter().filter_map(|p| p.metadata.name.clone()).take(5).collect();
    Err(anyhow!(
        "{ns}/{name} is a Service, not a pod: name one of its pods{}",
        if names.is_empty() { " (it has none now)".to_string() } else { format!(", e.g. {}", names.join(", ")) }
    ))
}

async fn policies(kube: &Kube, ns: &str) -> Result<Vec<NetworkPolicy>> {
    let api: Api<NetworkPolicy> = Api::namespaced(kube.client.clone(), ns);
    let list =
        api.list(&ListParams::default()).await.map_err(|e| anyhow!("NetworkPolicies of {ns}: {}", short_error(e)))?;
    Ok(list.items)
}

/// The labels of `names`, read only when a policy has a namespaceSelector;
/// one that cannot be read keeps only its name label, and this is said.
async fn read_namespaces(kube: &Kube, world: &mut World, names: &[&str]) {
    let uses = world.policies.iter().any(|p| {
        let spec = p.spec.as_ref();
        let peers = spec
            .into_iter()
            .flat_map(|s| s.ingress.iter().flatten().flat_map(|r| r.from.iter().flatten()))
            .chain(spec.into_iter().flat_map(|s| s.egress.iter().flatten().flat_map(|r| r.to.iter().flatten())));
        peers.into_iter().any(|x| x.namespace_selector.is_some())
    });
    if !uses {
        return;
    }
    let api: Api<Namespace> = Api::all(kube.client.clone());
    for n in names {
        if world.namespaces.contains_key(*n) {
            continue;
        }
        match api.get(n).await {
            Ok(ns) => {
                world.namespaces.insert(n.to_string(), ns.metadata.labels.unwrap_or_default());
            }
            Err(e) => world.notes.push(format!(
                "namespace {n} could not be read ({}): only its {NS_NAME_LABEL} label is matched",
                short_error(e)
            )),
        }
    }
}

/// The policies that apply to one pod.
pub async fn run_pod(kube: &Kube, ns: &str, name: &str) -> Result<PodReport> {
    let pod = PodInfo::from_pod(&get_pod(kube, ns, name).await?);
    let world = World { policies: policies(kube, ns).await?, ..Default::default() };
    Ok(pod_report(&world, &pod))
}

/// Every policy of a namespace, with the pods it selects now.
pub async fn run_namespace(kube: &Kube, ns: &str) -> Result<NsReport> {
    let world = World { policies: policies(kube, ns).await?, ..Default::default() };
    let api: Api<Pod> = Api::namespaced(kube.client.clone(), ns);
    let pods = api.list(&ListParams::default()).await.map_err(|e| anyhow!("pods of {ns}: {}", short_error(e)))?;
    let pods: Vec<PodInfo> = pods.items.iter().map(PodInfo::from_pod).collect();
    Ok(ns_report(&world, ns, &pods))
}

/// Whether pod `from` may reach pod `to` on `port` (`8080`, `http`, `53/udp`).
pub async fn run_reach(kube: &Kube, from: (&str, &str), to: (&str, &str), port: &str) -> Result<Reach> {
    let (port, proto) = parse_port(port).map_err(|e| anyhow!(e))?;
    let (a, b) = futures::try_join!(get_pod(kube, from.0, from.1), get_pod(kube, to.0, to.1))?;
    let (a, b) = (PodInfo::from_pod(&a), PodInfo::from_pod(&b));
    let (port, port_name) = resolve_port(&port, &proto, &b)?;
    let mut world = World { policies: policies(kube, &a.namespace).await?, ..Default::default() };
    if b.namespace != a.namespace {
        world.policies.extend(policies(kube, &b.namespace).await?);
    }
    read_namespaces(kube, &mut world, &[&a.namespace, &b.namespace]).await;
    Ok(reach(&world, &a, &b, port, port_name, &proto))
}

// ----- explain -----

fn policies_path(ns: &str) -> String {
    format!("/apis/networking.k8s.io/v1/namespaces/{ns}/networkpolicies")
}

/// ctrl-k for `:netpol` on a pod (or, without one, a namespace's policies).
pub fn explain(c: &Cmds, ns: &str, pod: Option<&str>) -> Vec<Item> {
    let nsf = format!("-n {}", q(ns));
    let mut out = vec![note(match pod {
        Some(_) => "podlight reads the pod and the NetworkPolicies of its namespace, and works out which select it:",
        None => {
            "podlight reads the NetworkPolicies of the namespace and its pods, and works out which pods each selects:"
        }
    })];
    out.push(c.raw(&policies_path(ns)));
    match pod {
        Some(p) => out.push(c.kubectl(&format!("get pod {} {nsf} --show-labels", q(p)))),
        None => out.push(c.kubectl(&format!("get pods {nsf} --show-labels"))),
    }
    out.push(c.kubectl(&format!("get networkpolicy {nsf} -o yaml")));
    out.push(c.kubectl(&format!("describe networkpolicy {nsf}")));
    out.push(note(
        "A pod is isolated for ingress (egress) when any of them selects it with that policy type; then only what one of their rules allows gets through.",
    ));
    out
}

/// ctrl-k for `:reach`.
pub fn explain_reach(c: &Cmds, from: (&str, &str), to: (&str, &str)) -> Vec<Item> {
    let mut out = vec![note("podlight reads both pods (labels, IPs, container ports):")];
    out.push(c.kubectl(&format!("get pod {} -n {} -o wide --show-labels", q(from.1), q(from.0))));
    out.push(c.kubectl(&format!("get pod {} -n {} -o wide --show-labels", q(to.1), q(to.0))));
    out.push(note("the NetworkPolicies of their namespaces (A's egress, B's ingress):"));
    let mut namespaces = vec![from.0];
    if to.0 != from.0 {
        namespaces.push(to.0);
    }
    for ns in &namespaces {
        out.push(c.raw(&policies_path(ns)));
        out.push(c.kubectl(&format!("get networkpolicy -n {} -o yaml", q(ns))));
    }
    out.push(c.kubectl(&format!("describe networkpolicy -n {}", q(to.0))));
    out.push(note("and, when a policy has a namespaceSelector, the namespaces' labels:"));
    out.push(c.kubectl(&format!(
        "get namespace {} --show-labels",
        namespaces.iter().map(|n| q(n)).collect::<Vec<_>>().join(" ")
    )));
    out.push(note("Nothing is sent between the pods: the answer is what the policies say."));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(ns: &str, name: &str, spec: serde_json::Value) -> NetworkPolicy {
        serde_json::from_value(json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
            "metadata": { "name": name, "namespace": ns }, "spec": spec,
        }))
        .unwrap()
    }

    fn pod(ns: &str, name: &str, labels: &[(&str, &str)], ip: &str) -> PodInfo {
        PodInfo {
            namespace: ns.into(),
            name: name.into(),
            labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            ips: if ip.is_empty() { vec![] } else { vec![ip.into()] },
            ports: vec![ContainerPort { name: "http".into(), port: 8080, protocol: "TCP".into() }],
            host_network: false,
        }
    }

    fn world(policies: Vec<NetworkPolicy>) -> World {
        let mut namespaces = BTreeMap::new();
        namespaces.insert("shop".to_string(), Labels::from([("team".to_string(), "shop".to_string())]));
        namespaces.insert("ops".to_string(), Labels::from([("team".to_string(), "ops".to_string())]));
        World { policies, namespaces, notes: vec![] }
    }

    fn frontend() -> PodInfo {
        pod("shop", "frontend-1", &[("app", "frontend")], "10.244.0.5")
    }
    fn batch() -> PodInfo {
        pod("shop", "batch-1", &[("app", "batch")], "10.244.0.6")
    }
    fn api() -> PodInfo {
        pod("shop", "api-1", &[("app", "api")], "10.244.0.7")
    }

    fn deny_all() -> NetworkPolicy {
        policy("shop", "deny-all", json!({ "podSelector": {}, "policyTypes": ["Ingress"] }))
    }
    fn allow_frontend() -> NetworkPolicy {
        policy(
            "shop",
            "api-allow",
            json!({
                "podSelector": { "matchLabels": { "app": "api" } },
                "policyTypes": ["Ingress"],
                "ingress": [{ "from": [{ "podSelector": { "matchLabels": { "app": "frontend" } } }], "ports": [{ "port": 80 }] }],
            }),
        )
    }

    fn can(w: &World, a: &PodInfo, b: &PodInfo, port: i32, proto: &str) -> bool {
        reach(w, a, b, port, None, proto).allowed
    }

    #[test]
    fn no_policy_allows() {
        let w = world(vec![]);
        let r = reach(&w, &batch(), &api(), 80, None, "TCP");
        assert!(r.allowed);
        assert!(!r.ingress.isolated && !r.egress.isolated);
        let report = pod_report(&w, &api());
        assert!(report.render().contains("Ingress: not isolated"), "{}", report.render());
    }

    #[test]
    fn isolating_policy_with_no_rules_denies() {
        let w = world(vec![deny_all()]);
        let r = reach(&w, &frontend(), &api(), 80, None, "TCP");
        assert!(!r.allowed);
        assert!(r.egress.allowed, "egress is not isolated");
        assert_eq!(r.ingress.reasons, ["policy deny-all denies all ingress"]);
        let text = pod_report(&w, &api()).render();
        assert!(text.contains("▲ denies all ingress"), "{text}");
        assert!(text.contains("Egress: not isolated"), "{text}");
    }

    #[test]
    fn allow_from_frontend_on_80() {
        let w = world(vec![deny_all(), allow_frontend()]);
        assert!(can(&w, &frontend(), &api(), 80, "TCP"));
        assert!(!can(&w, &frontend(), &api(), 81, "TCP"));
        let r = reach(&w, &batch(), &api(), 80, None, "TCP");
        assert!(!r.allowed);
        assert!(
            r.ingress.reasons.iter().any(|x| x
                == "policy api-allow allows only from pods app=frontend in shop, on TCP 80; A has app=batch"),
            "{:?}",
            r.ingress.reasons
        );
        let text = r.render();
        assert!(text.contains("✗ denied: A shop/batch-1 → B shop/api-1 on TCP 80"), "{text}");
        // A wrong port says so.
        let r = reach(&w, &frontend(), &api(), 81, None, "TCP");
        assert!(r.ingress.reasons.iter().any(|x| x.ends_with("the port is TCP 81")), "{:?}", r.ingress.reasons);
    }

    #[test]
    fn union_of_two_policies() {
        let batch_too = policy(
            "shop",
            "api-allow-batch",
            json!({
                "podSelector": { "matchLabels": { "app": "api" } },
                "ingress": [{ "from": [{ "podSelector": { "matchLabels": { "app": "batch" } } }] }],
            }),
        );
        let w = world(vec![allow_frontend(), batch_too]);
        assert!(can(&w, &frontend(), &api(), 80, "TCP"));
        assert!(can(&w, &batch(), &api(), 9999, "TCP"), "the second policy allows any port");
        assert!(!can(&w, &frontend(), &api(), 9999, "TCP"));
        let other = pod("shop", "x", &[("app", "x")], "10.244.0.9");
        assert!(!can(&w, &other, &api(), 80, "TCP"));
        let r = reach(&w, &batch(), &api(), 9999, None, "TCP");
        assert_eq!(r.ingress.policies, ["api-allow", "api-allow-batch"]);
    }

    #[test]
    fn namespace_selector_alone() {
        let p = policy(
            "shop",
            "from-ops",
            json!({
                "podSelector": {},
                "ingress": [{ "from": [{ "namespaceSelector": { "matchLabels": { "team": "ops" } } }] }],
            }),
        );
        let w = world(vec![p]);
        let ops = pod("ops", "probe", &[("app", "probe")], "10.244.1.2");
        assert!(can(&w, &ops, &api(), 80, "TCP"));
        assert!(!can(&w, &frontend(), &api(), 80, "TCP"), "shop is not team=ops");
        let r = reach(&w, &frontend(), &api(), 80, None, "TCP");
        assert!(r.ingress.reasons[0].contains("is in namespace shop (team=shop)"), "{:?}", r.ingress.reasons);
        // A namespace not read is matched by its name label.
        let by_name = policy(
            "shop",
            "from-mon",
            json!({
                "podSelector": {},
                "ingress": [{ "from": [{ "namespaceSelector": { "matchLabels": { "kubernetes.io/metadata.name": "mon" } } }] }],
            }),
        );
        let w = world(vec![by_name]);
        assert!(can(&w, &pod("mon", "m", &[], "10.244.2.2"), &api(), 80, "TCP"));
    }

    #[test]
    fn pod_selector_alone_is_the_policy_namespace() {
        let w = world(vec![allow_frontend()]);
        let elsewhere = pod("ops", "frontend-x", &[("app", "frontend")], "10.244.1.3");
        assert!(!can(&w, &elsewhere, &api(), 80, "TCP"));
        let r = reach(&w, &elsewhere, &api(), 80, None, "TCP");
        assert!(r.ingress.reasons[0].ends_with("A has app=frontend, is in namespace ops"), "{:?}", r.ingress.reasons);
    }

    #[test]
    fn pod_and_namespace_selectors_together() {
        let p = policy(
            "shop",
            "both",
            json!({
                "podSelector": { "matchLabels": { "app": "api" } },
                "ingress": [{ "from": [{
                    "namespaceSelector": { "matchLabels": { "team": "ops" } },
                    "podSelector": { "matchLabels": { "app": "probe" } },
                }] }],
            }),
        );
        let w = world(vec![p]);
        assert!(can(&w, &pod("ops", "p", &[("app", "probe")], "10.1.1.1"), &api(), 80, "TCP"));
        assert!(!can(&w, &pod("ops", "q", &[("app", "other")], "10.1.1.2"), &api(), 80, "TCP"));
        assert!(!can(&w, &pod("shop", "p", &[("app", "probe")], "10.1.1.3"), &api(), 80, "TCP"));
        let text = pod_report(&w, &api()).render();
        assert!(text.contains("• from pods app=probe in namespaces team=ops, on any port"), "{text}");
    }

    #[test]
    fn match_expressions() {
        let labels =
            |pairs: &[(&str, &str)]| -> Labels { pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() };
        let sel: LabelSelector = serde_json::from_value(json!({
            "matchLabels": { "app": "web" },
            "matchExpressions": [
                { "key": "tier", "operator": "In", "values": ["a", "b"] },
                { "key": "env", "operator": "NotIn", "values": ["prod"] },
                { "key": "team", "operator": "Exists" },
                { "key": "debug", "operator": "DoesNotExist" },
            ],
        }))
        .unwrap();
        let ok = labels(&[("app", "web"), ("tier", "a"), ("team", "x")]);
        assert!(selector_matches(Some(&sel), &ok));
        let mut l = ok.clone();
        l.insert("tier".into(), "c".into());
        assert!(!selector_matches(Some(&sel), &l), "In");
        let mut l = ok.clone();
        l.insert("env".into(), "prod".into());
        assert!(!selector_matches(Some(&sel), &l), "NotIn");
        let mut l = ok.clone();
        l.remove("team");
        assert!(!selector_matches(Some(&sel), &l), "Exists");
        let mut l = ok.clone();
        l.insert("debug".into(), "1".into());
        assert!(!selector_matches(Some(&sel), &l), "DoesNotExist");
        assert!(selector_matches(None, &Labels::new()));
        assert!(selector_matches(Some(&LabelSelector::default()), &Labels::new()));
        assert_eq!(selector_query(Some(&sel)), "app=web,tier in (a,b),env notin (prod),team,!debug");
        // A label selector's operators only: Gt belongs to node selectors.
        let gt: LabelSelector =
            serde_json::from_value(json!({ "matchExpressions": [{ "key": "n", "operator": "Gt", "values": ["1"] }] }))
                .unwrap();
        assert!(!selector_matches(Some(&gt), &labels(&[("n", "5")])));
    }

    #[test]
    fn ip_block_with_except() {
        let p = policy(
            "shop",
            "cidr",
            json!({
                "podSelector": { "matchLabels": { "app": "api" } },
                "ingress": [{ "from": [{ "ipBlock": { "cidr": "10.244.0.0/16", "except": ["10.244.0.0/30", "10.244.0.6/32"] } }] }],
            }),
        );
        let w = world(vec![p]);
        assert!(can(&w, &frontend(), &api(), 80, "TCP"), "10.244.0.5 is inside and not excepted");
        assert!(!can(&w, &batch(), &api(), 80, "TCP"), "10.244.0.6 is excepted");
        assert!(!can(&w, &pod("shop", "x", &[], "10.244.0.2"), &api(), 80, "TCP"), "inside the /30");
        assert!(!can(&w, &pod("shop", "x", &[], "10.245.0.2"), &api(), 80, "TCP"), "outside");
        let no_ip = pod("shop", "new", &[], "");
        let r = reach(&w, &no_ip, &api(), 80, None, "TCP");
        assert!(!r.allowed);
        assert!(r.ingress.reasons[0].ends_with("A has no IP yet"), "{:?}", r.ingress.reasons);
        assert!(r.notes.iter().any(|n| n.contains("no IP yet")));
        assert!(pod_report(&w, &api()).render().contains("from 10.244.0.0/16 except 10.244.0.0/30, 10.244.0.6/32"));
    }

    #[test]
    fn cidrs() {
        assert_eq!(cidr_contains("10.0.0.0/8", "10.200.1.1"), Some(true));
        assert_eq!(cidr_contains("10.0.0.0/8", "11.0.0.1"), Some(false));
        assert_eq!(cidr_contains("0.0.0.0/0", "192.168.1.1"), Some(true));
        assert_eq!(cidr_contains("192.168.1.7/32", "192.168.1.7"), Some(true));
        assert_eq!(cidr_contains("192.168.1.7", "192.168.1.8"), Some(false));
        assert_eq!(cidr_contains("fd00::/8", "fd12:3456::1"), Some(true));
        assert_eq!(cidr_contains("fd00::/8", "fe80::1"), Some(false));
        assert_eq!(cidr_contains("::/0", "2001:db8::1"), Some(true));
        assert_eq!(cidr_contains("2001:db8::/32", "2001:db8:ffff::1"), Some(true));
        assert_eq!(cidr_contains("10.0.0.0/8", "fd00::1"), Some(false), "families differ");
        assert_eq!(cidr_contains("10.0.0.0/33", "10.0.0.1"), None);
        assert_eq!(cidr_contains("nonsense", "10.0.0.1"), None);
        assert_eq!(cidr_contains("10.0.0.0/8", "nope"), None);
    }

    #[test]
    fn named_ports_and_end_port() {
        let p = policy(
            "shop",
            "ports",
            json!({
                "podSelector": { "matchLabels": { "app": "api" } },
                "ingress": [{ "ports": [{ "port": "http" }, { "port": 9000, "endPort": 9010 }] }],
            }),
        );
        let w = world(vec![p]);
        // api-1 names 8080 `http`.
        assert!(can(&w, &batch(), &api(), 8080, "TCP"));
        assert!(!can(&w, &batch(), &api(), 80, "TCP"));
        assert!(can(&w, &batch(), &api(), 9000, "TCP"));
        assert!(can(&w, &batch(), &api(), 9010, "TCP"));
        assert!(!can(&w, &batch(), &api(), 9011, "TCP"));
        // The name resolves on the destination: a pod without it is not covered.
        let mut bare = api();
        bare.ports.clear();
        assert!(!can(&w, &batch(), &bare, 8080, "TCP"));
        let text = pod_report(&w, &api()).render();
        assert!(text.contains("from anywhere, on TCP port named http, TCP 9000-9010"), "{text}");
        // Asked by name.
        assert_eq!(resolve_port("http", "TCP", &api()).unwrap(), (8080, Some("http".into())));
        assert!(resolve_port("grpc", "TCP", &api()).is_err());
        assert!(resolve_port("http", "UDP", &api()).is_err());
    }

    #[test]
    fn udp_is_not_tcp() {
        let p = policy(
            "shop",
            "dns",
            json!({
                "podSelector": { "matchLabels": { "app": "api" } },
                "ingress": [{ "ports": [{ "port": 53, "protocol": "UDP" }] }],
            }),
        );
        let w = world(vec![p]);
        assert!(can(&w, &batch(), &api(), 53, "UDP"));
        assert!(can(&w, &batch(), &api(), 53, "udp"));
        assert!(!can(&w, &batch(), &api(), 53, "TCP"));
        // No protocol is TCP.
        let w = world(vec![allow_frontend()]);
        assert!(!can(&w, &frontend(), &api(), 80, "UDP"));
    }

    #[test]
    fn egress_denied_while_ingress_allowed() {
        let lock = policy(
            "shop",
            "frontend-egress",
            json!({
                "podSelector": { "matchLabels": { "app": "frontend" } },
                "policyTypes": ["Egress"],
                "egress": [{ "to": [{ "podSelector": { "matchLabels": { "app": "db" } } }], "ports": [{ "port": 5432 }] }],
            }),
        );
        let w = world(vec![allow_frontend(), lock]);
        let r = reach(&w, &frontend(), &api(), 80, None, "TCP");
        assert!(r.ingress.allowed);
        assert!(!r.egress.allowed);
        assert!(!r.allowed);
        assert_eq!(
            r.egress.reasons,
            [
                "policy frontend-egress allows only to pods app=db in shop, on TCP 5432; B has app=api; the port is TCP 80"
            ]
        );
        let text = r.render();
        assert!(text.contains("A's egress (shop/frontend-1): denied"), "{text}");
        assert!(text.contains("B's ingress (shop/api-1): allowed (isolated by api-allow)"), "{text}");
        let db = pod("shop", "db-0", &[("app", "db")], "10.244.0.8");
        assert!(can(&w, &frontend(), &db, 5432, "TCP"));
    }

    #[test]
    fn policy_types_default() {
        let ingress_only = policy("shop", "a", json!({ "podSelector": {} }));
        assert_eq!(policy_types(&ingress_only), (true, false));
        let with_egress = policy("shop", "b", json!({ "podSelector": {}, "egress": [{}] }));
        assert_eq!(policy_types(&with_egress), (true, true));
        let empty_egress = policy("shop", "c", json!({ "podSelector": {}, "egress": [] }));
        assert_eq!(policy_types(&empty_egress), (true, false));
        let explicit = policy("shop", "d", json!({ "podSelector": {}, "policyTypes": ["Egress"] }));
        assert_eq!(policy_types(&explicit), (false, true));
        // Without policyTypes, a policy with only egress rules still isolates ingress.
        let w = world(vec![with_egress]);
        assert!(!can(&w, &batch(), &api(), 80, "TCP"));
        let r = reach(&w, &batch(), &api(), 80, None, "TCP");
        assert!(r.egress.allowed, "egress: [{{}}] allows everything");
    }

    #[test]
    fn other_namespaces_policies_do_not_select() {
        let w = world(vec![policy("ops", "deny", json!({ "podSelector": {} }))]);
        assert!(can(&w, &batch(), &api(), 80, "TCP"));
    }

    #[test]
    fn host_network() {
        let w = world(vec![deny_all()]);
        let mut b = api();
        b.host_network = true;
        let r = reach(&w, &frontend(), &b, 80, None, "TCP");
        assert!(r.allowed);
        assert!(r.ingress.reasons[0].contains("host network"));
        assert!(r.notes.iter().any(|n| n.contains("B (shop/api-1) uses the host network")));
        assert!(pod_report(&w, &b).render().contains("Ingress: not isolated (host network)"));
    }

    #[test]
    fn namespace_report() {
        let w = world(vec![deny_all(), allow_frontend()]);
        let pods = [frontend(), api(), batch()];
        let r = ns_report(&w, "shop", &pods);
        assert_eq!(r.policies.len(), 2);
        assert_eq!(r.policies[0].name, "api-allow");
        assert_eq!(r.policies[0].pods, ["api-1"]);
        assert_eq!(r.policies[0].selector, "app=api");
        assert_eq!(r.policies[1].pods.len(), 3);
        assert!(r.unselected.is_empty());
        let text = r.render();
        assert!(text.contains("deny-all · selects every pod (3 now: frontend-1, api-1, batch-1)"), "{text}");
        assert!(text.contains("  ▲ denies all ingress"), "{text}");
        let none = ns_report(&world(vec![]), "shop", &pods).render();
        assert!(none.contains("No NetworkPolicy in shop"), "{none}");
    }

    #[test]
    fn arguments() {
        assert_eq!(parse_target("shop/web", "default"), ("shop".into(), "web".into()));
        assert_eq!(parse_target("web", "default"), ("default".into(), "web".into()));
        assert_eq!(parse_port("80").unwrap(), ("80".into(), "TCP".into()));
        assert_eq!(parse_port("53/udp").unwrap(), ("53".into(), "UDP".into()));
        assert_eq!(parse_port("http").unwrap(), ("http".into(), "TCP".into()));
        assert!(parse_port("0").is_err());
        assert!(parse_port("70000").is_err());
        assert!(parse_port("80/icmp").is_err());
        assert!(parse_port("a b").is_err());
    }

    #[test]
    fn pod_info_from_a_pod() {
        let p: Pod = serde_json::from_value(json!({
            "metadata": { "name": "web", "namespace": "shop", "labels": { "app": "web" } },
            "spec": {
                "containers": [{ "name": "c", "ports": [{ "name": "http", "containerPort": 8080 }, { "containerPort": 53, "protocol": "UDP" }] }],
                "initContainers": [{ "name": "side", "restartPolicy": "Always", "ports": [{ "name": "metrics", "containerPort": 9090 }] }],
            },
            "status": { "podIP": "10.0.0.1", "podIPs": [{ "ip": "10.0.0.1" }, { "ip": "fd00::1" }] },
        }))
        .unwrap();
        let i = PodInfo::from_pod(&p);
        assert_eq!(i.id(), "shop/web");
        assert_eq!(i.ips, ["10.0.0.1", "fd00::1"]);
        assert_eq!(i.ports.len(), 3);
        assert_eq!(i.ports[1], ContainerPort { name: String::new(), port: 53, protocol: "UDP".into() });
        assert!(!i.host_network);
    }
}
