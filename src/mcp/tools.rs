//! The MCP tools: each podlight feature as a tool an agent can call, built on
//! the same modules as the terminal and web UIs. Tools that change the
//! cluster or run something in it are `write` tools: hidden and refused in
//! read-only mode, and marked destructive so clients ask before using them.

use std::time::Duration;

use jiff::Timestamp;
use k8s_openapi::api::core::v1::Pod;
use kube::{Api, api::AttachParams};
use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;

use super::Srv;
use crate::{
    bench, config, containers, cost, doctor,
    events::{self, EventQuery},
    gitops, helm, history,
    k8s::{self, Kube, ListQuery, LogSpec, LogTarget, Resource, TableData},
    manifests, metrics, netpol, prom, pulses, rbac, relations, revdiff, vulns,
    web::{act, files, local, settings},
    why,
};

/// Longest answer sent back; the rest is cut with a note.
const MAX_ANSWER: usize = 200_000;
/// Rows a table answer shows unless the call asks for fewer or more.
const DEFAULT_ROWS: usize = 500;

type Out = Result<String, String>;

struct Tool {
    name: &'static str,
    description: &'static str,
    /// Properties of the input object, and which are required.
    props: Value,
    required: &'static [&'static str],
    /// Changes the cluster or runs something: hidden and refused in read-only mode.
    write: bool,
}

fn t(
    name: &'static str,
    description: &'static str,
    props: Value,
    required: &'static [&'static str],
    write: bool,
) -> Tool {
    Tool { name, description, props, required, write }
}

fn str_p(d: &str) -> Value {
    json!({ "type": "string", "description": d })
}
/// The cost tool's sampling window: none (one reading) by default or for 0,
/// at least 10 s (two polls), at most 30 s, so that with the listing after it
/// the call usually answers within the 60 s many MCP clients wait.
fn cost_window(secs: Option<i64>) -> Option<Duration> {
    let secs = match secs.unwrap_or(0) {
        ..=0 => 0,
        s => s.clamp(10, 30),
    };
    (secs > 0).then(|| Duration::from_secs(secs as u64))
}

fn int_p(d: &str) -> Value {
    json!({ "type": "integer", "description": d })
}
fn bool_p(d: &str) -> Value {
    json!({ "type": "boolean", "description": d })
}
fn enum_p(d: &str, values: &[&str]) -> Value {
    json!({ "type": "string", "description": d, "enum": values })
}

const NS_ANY: &str = "Namespace; omit or \"all\" for every namespace";
const NS_SET: &str = "Namespace, or several comma-separated (a,b: listed one by one and merged, at most 20); omit or \"all\" for every namespace";
const NS_ONE: &str = "Namespace (defaults to podlight's namespace)";
const RES: &str = "Resource as kubectl names it: pods, deploy, deployments.apps, svc, nodes, a CRD plural...";

/// resource + name + namespace, the target of most object tools.
fn object(extra: Value) -> Value {
    let mut m = json!({ "resource": str_p(RES), "name": str_p("Object name"), "namespace": str_p(NS_ONE) });
    if let (Some(m), Some(e)) = (m.as_object_mut(), extra.as_object()) {
        m.extend(e.clone());
    }
    m
}

fn all() -> Vec<Tool> {
    vec![
        // ----- cluster and discovery -----
        t(
            "cluster_info",
            "The context, cluster, API server version, default namespace and whether podlight is read-only.",
            json!({}),
            &[],
            false,
        ),
        t("list_contexts", "Kubeconfig contexts; the current one is marked.", json!({}), &[], false),
        t(
            "use_context",
            "Switch this MCP server to another kubeconfig context (the terminal UI keeps its own).",
            json!({ "name": str_p("Context name") }),
            &["name"],
            false,
        ),
        t(
            "api_resources",
            "Resource kinds the cluster serves (kubectl api-resources), CRDs included.",
            json!({ "filter": str_p("Only names or kinds containing this") }),
            &[],
            false,
        ),
        // ----- reading objects -----
        t(
            "list_resources",
            "List objects with kubectl's columns (kubectl get). Pods and nodes also get live CPU/MEM from metrics-server.",
            json!({
                "resource": str_p(RES), "namespace": str_p(NS_SET),
                "label_selector": str_p("e.g. app=web,tier!=db"), "field_selector": str_p("e.g. status.phase=Running"),
                "limit": int_p("Rows to show (default 500)"),
                "sort": str_p("Sort by this column, e.g. RESTARTS, AGE, CPU (`-` in front: descending; empty cells go last)"),
            }),
            &["resource"],
            false,
        ),
        t(
            "list_workloads",
            "Deployments, statefulsets, daemonsets, jobs and cronjobs in one table: kind, name, ready, status (Running, NotReady, ScaledDown, Complete, Failed, Suspended...), info, age.",
            json!({ "namespace": str_p(NS_SET) }),
            &[],
            false,
        ),
        t(
            "get",
            "An object as YAML (managedFields left out) or JSON (kubectl get -o yaml).",
            object(json!({ "format": enum_p("yaml (default) or json", &["yaml", "json"]) })),
            &["resource", "name"],
            false,
        ),
        t(
            "describe",
            "kubectl describe of an object (kubectl if installed, else podlight's own).",
            object(json!({})),
            &["resource", "name"],
            false,
        ),
        t(
            "events",
            "Events, newest first; optionally only warnings, or only those about one object.",
            json!({
                "namespace": str_p(NS_ANY), "warnings_only": bool_p("Only Warning events"),
                "kind": str_p("Only events about this kind (with name)"), "name": str_p("Only events about this object"),
            }),
            &[],
            false,
        ),
        t(
            "logs",
            "Recent logs of a pod, or of every pod of a workload (deployment, statefulset, daemonset, job, service...), merged by time.",
            json!({
                "namespace": str_p(NS_ONE), "pod": str_p("Pod name (or give resource + name)"),
                "resource": str_p("Workload resource, e.g. deploy"), "name": str_p("Workload name"),
                "container": str_p("Container (default: the pod's default)"), "all_containers": bool_p("Every container"),
                "previous": bool_p("The previous (crashed) container's logs"), "tail": int_p("Lines (default 200, max 5000)"),
                "since_seconds": int_p("Only lines newer than this"), "timestamps": bool_p("Keep timestamps (default true)"),
                "filter": str_p("Only the lines, among the last `tail`, matching this regex, any case (`!` in front: lines without a match)"),
                "jq": str_p("A jq filter run on each JSON line after `filter`, e.g. `select(.level==\"error\") | .msg`; strings come out raw (jq -r), lines that are not JSON are skipped"),
                "pretty_json": bool_p("Indent JSON lines (and jq's JSON outputs)"),
            }),
            &[],
            false,
        ),
        t(
            "containers",
            "A pod's containers: image, state, restarts, ports, requests and limits.",
            json!({ "namespace": str_p(NS_ONE), "pod": str_p("Pod name") }),
            &["pod"],
            false,
        ),
        t(
            "decode_secret",
            "A Secret's values, base64-decoded.",
            json!({ "namespace": str_p(NS_ONE), "name": str_p("Secret name") }),
            &["name"],
            false,
        ),
        t(
            "relations",
            "An object's owner, the pods that use it (ConfigMap, Secret, PVC, ServiceAccount) and its xray tree (workload → pods → what they reference).",
            object(json!({})),
            &["resource", "name"],
            false,
        ),
        // ----- health, usage, cost -----
        t(
            "xray",
            "A namespace's workloads as a tree down to pods and containers, the ConfigMaps, Secrets and PVCs they use (missing ones flagged) and the Services and Ingresses that reach them, each line with [warn] or [error] when unhealthy: finds what is broken in one call.",
            json!({
                "namespace": str_p(NS_ANY),
                "resource": str_p("Only this kind as roots: deployments, statefulsets, daemonsets, replicasets, jobs, cronjobs, services or pods (default: every workload)"),
                "name": str_p("Only this object (needs resource)"),
            }),
            &[],
            false,
        ),
        t(
            "why",
            "Call this first when a pod or workload is unhealthy (Pending, CrashLoopBackOff, not Ready, stuck terminating, failed, a rollout that does not finish): why it is not running, as findings ordered by what blocks it first, each with its evidence (the scheduler's message and each node's free CPU and memory, missing ConfigMaps, Secrets or keys, image pull errors and pull secrets, the last exit code and its meaning, OOMKilled with the limit, the previous container's last 20 log lines, failing probes, finalizers, FailedCreate events such as a full ResourceQuota) and the tool to call next. A workload's own state comes first, then each pod that is not ready (at most 5). Secret values are never read out; only whether a Secret and key exist. For an Argo CD Application or a Flux Kustomization or HelmRelease: why it does not sync (the failed sync and each refused resource, conditions, resources out of sync or unhealthy, a source or dependency that is not ready). For a Gateway, route or Ingress: the path of a request from class to ready pods, step by step, and each broken step. For a HorizontalPodAutoscaler or KEDA ScaledObject: what each metric asks for and why it does not scale. The timeline tool shows what changed before.",
            json!({
                "kind": enum_p("What to explain", &["pod", "deployment", "statefulset", "daemonset", "replicaset", "job", "application", "kustomization", "helmrelease", "gateway", "httproute", "grpcroute", "tlsroute", "tcproute", "udproute", "ingress", "horizontalpodautoscaler", "scaledobject"]),
                "namespace": str_p(NS_ONE), "name": str_p("Object name"),
            }),
            &["kind", "name"],
            false,
        ),
        t(
            "timeline",
            "What changed before something broke, newest first: events, new revisions of workloads with the images that changed, the last change by each writer of an object (who, when, which fields; never values), Helm revisions, Argo CD and Flux syncs, container exits with their code, node conditions, and changes made from podlight. Of a namespace, or of one object with what belongs to it (give kind and name). Only what the cluster still has: events live about an hour, and of changes only the last by each writer is known. After why says what is broken, this shows what came before.",
            json!({
                "namespace": str_p(NS_ANY), "kind": str_p("Kind of the object, e.g. Deployment"), "name": str_p("Object name"),
                "window": str_p("How far back: 15m, 1h (default), 6h, 1d, at most 30d"),
                "only": enum_p("Only these rows", &["change", "warning"]),
            }),
            &[],
            false,
        ),
        t(
            "gitops",
            "Argo CD Applications and Flux Kustomizations and HelmReleases, failing ones first: sync, health, revision, whether suspended (manual: Argo CD without automated sync) and the error message. For one that fails call why with its kind. Read from the cluster; neither tool's server is used.",
            json!({ "namespace": str_p(NS_ANY) }),
            &[],
            false,
        ),
        t(
            "drain_check",
            "What draining a node would do, from reads only: the pods the Eviction API would refuse now (PodDisruptionBudgets), pods nothing recreates, data lost with them, workloads whose only ready pods are there, and replacements no other node has room for. Call it before draining a node.",
            json!({ "name": str_p("Node") }),
            &["name"],
            false,
        ),
        t(
            "network_policies",
            "The NetworkPolicies that apply to a pod: whether it is isolated for ingress and for egress, each policy that selects it, and each rule written out (from/to which pods, namespaces or IP blocks, on which ports), with a warning for a policy that denies all. Without a pod: every policy of the namespace, the pods it selects now, its rules, and the pods no policy selects. Worked out from the policies; the network plugin must enforce them.",
            json!({
                "namespace": str_p(NS_ONE),
                "pod": str_p("Pod name (or ns/name); omit for every policy of the namespace"),
            }),
            &[],
            false,
        ),
        t(
            "can_reach",
            "Whether pod A may open a connection to pod B on a port, worked out from the NetworkPolicies (nothing is sent): allowed only when A's egress and B's ingress both allow it. Returns allowed or denied, and per direction the policies that decide it and, on denial, what each allows and what is missing (A's labels, namespace, IP, or the port). Takes pods, not Services; for a Service, name one of its pods.",
            json!({
                "from": str_p("Pod A, as ns/name (or name, in the namespace)"),
                "to": str_p("Pod B, as ns/name (or name, in the namespace)"),
                "port": str_p("Port on B: a number, or a container port's name"),
                "protocol": enum_p("TCP (default), UDP or SCTP", &["TCP", "UDP", "SCTP"]),
                "namespace": str_p(NS_ONE),
            }),
            &["from", "to", "port"],
            false,
        ),
        t(
            "doctor",
            "Scan for problems (crash loops, pending pods, missing probes and limits, bad images, unready workloads, TLS certificates expired or expiring within 30 days, cert-manager Certificates not ready...) with a score and grade.",
            json!({ "namespace": str_p(NS_ANY), "format": enum_p("text (default) or json", &["text", "json"]) }),
            &[],
            false,
        ),
        t(
            "cost",
            "Monthly cost estimate per workload (or per namespace) from requests and live usage. Usage is one metrics-server reading, or with sample_seconds an average of readings taken every 5 s for that long (the call takes that long; metrics-server refreshes about every 15 s, so 30 gives the best average).",
            json!({
                "namespace": str_p(NS_ANY), "by_namespace": bool_p("Group by namespace"), "format": enum_p("text (default) or json", &["text", "json"]),
                "sample_seconds": int_p("Average usage over this many seconds: default 0 (one reading), 10 to 30"),
            }),
            &[],
            false,
        ),
        t(
            "rightsize",
            "Suggest each container's CPU and memory requests from measured usage, for the Deployments, StatefulSets and DaemonSets in scope. From Prometheus when found (CPU p95 of the 5-minute rate and memory maximum over the window, pods of a workload joined by the highest); else from metrics-server, sampled every 15 s from the first call for as long as calls keep coming (nothing is suggested before 2 minutes of samples: call again later). Request = usage x 1.15 rounded up (CPU at least 10m, memory at least 16Mi); within 20% is ok; a memory limit below the request or max x 1.3 is raised. Each row has current values, usage, suggestion, state, monthly saving (negative for a raise) and the window; the answer names the source. Apply a suggestion with set_resources.",
            json!({
                "namespace": str_p(NS_ANY),
                "window": str_p("Prometheus history to use, e.g. 1d or 7d (default 7d, at most 30d)"),
            }),
            &[],
            false,
        ),
        t(
            "deprecated_apis",
            "Before a Kubernetes upgrade: what the target version (default: the release after the server's) removes that is still used here. Checks the deployed manifest of each Helm release, the kubectl last-applied-configuration of each kind the table names, and the API server's apiserver_requested_deprecated_apis metric (clients still calling them; needs permission to read /metrics). Each row has the API, the release that removes it, the replacement and what changes; the answer also names the newest Kubernetes the built-in table was checked against and the checks that could not run.",
            json!({
                "target_version": str_p("Kubernetes version to upgrade to, e.g. 1.34 (default: the release after the server's)"),
                "namespace": str_p(NS_ANY),
            }),
            &[],
            false,
        ),
        t(
            "top",
            "Live CPU and memory of nodes or pods from metrics-server (kubectl top), busiest first.",
            json!({
                "kind": enum_p("nodes or pods", &["nodes", "pods"]), "namespace": str_p(NS_ANY), "sort": enum_p("cpu (default) or mem", &["cpu", "mem"]),
            }),
            &["kind"],
            false,
        ),
        t(
            "pulses",
            "How many pods, workloads, jobs, PVCs, nodes are healthy, and recent warning events.",
            json!({ "namespace": str_p(NS_ANY) }),
            &[],
            false,
        ),
        t(
            "prometheus",
            "CPU, memory and network history of a pod, workload, namespace or node from Prometheus (found through the service proxy, or PODLIGHT_PROMETHEUS_URL): min/avg/max/last per chart.",
            json!({
                "kind": enum_p("Object kind", &["Pod", "Deployment", "StatefulSet", "DaemonSet", "ReplicaSet", "Job", "Namespace", "Node"]),
                "name": str_p("Object name"), "namespace": str_p(NS_ONE), "range": str_p("30m, 1h (default), 6h, 1d, 7d"),
            }),
            &["kind", "name"],
            false,
        ),
        // ----- RBAC, helm, images -----
        t(
            "rbac",
            "RBAC: a Role/ClusterRole's rules, a binding's subjects, what a ServiceAccount/User/Group may do (policies), or who may do something (who_can).",
            json!({
                "view": enum_p("What to show", &["rules", "binding", "policies", "who_can"]),
                "kind": str_p("Role, ClusterRole, RoleBinding, ClusterRoleBinding, ServiceAccount, User or Group"),
                "name": str_p("Its name"), "namespace": str_p("Namespace (Role, RoleBinding, ServiceAccount; who_can: omit for all)"),
                "verb": str_p("who_can: verb, e.g. delete"), "verb_resource": str_p("who_can: resource, e.g. pods, deployments.apps, pods/log"),
            }),
            &["view"],
            false,
        ),
        t(
            "helm_releases",
            "Helm releases (read from helm's storage Secrets; no helm binary needed).",
            json!({ "namespace": str_p(NS_ANY) }),
            &[],
            false,
        ),
        t(
            "helm_history",
            "A Helm release's revisions.",
            json!({ "namespace": str_p(NS_ONE), "name": str_p("Release") }),
            &["name"],
            false,
        ),
        t(
            "helm_get",
            "A Helm release revision's user-supplied values or rendered manifest.",
            json!({
                "namespace": str_p(NS_ONE), "name": str_p("Release"), "part": enum_p("values or manifest", &["values", "manifest"]),
                "revision": int_p("Revision (default: the latest)"),
            }),
            &["name", "part"],
            false,
        ),
        t(
            "diff_revisions",
            "What changed between two revisions, as a unified diff: a Deployment's, StatefulSet's or DaemonSet's pod template (from its ReplicaSets or ControllerRevisions, without the per-revision hash label and revision annotation), or a Helm release's values or rendered manifest (compared document by document). Revision numbers are those of kubectl rollout history and helm_history.",
            json!({
                "kind": enum_p("What has the revisions", &["deployment", "statefulset", "daemonset", "helm"]),
                "namespace": str_p(NS_ONE), "name": str_p("Workload or release name"),
                "from": int_p("Older revision (default: the one before `to`)"),
                "to": int_p("Newer revision (default: the current one)"),
                "part": enum_p("Helm only: values (default) or manifest", &["values", "manifest"]),
            }),
            &["kind", "name"],
            false,
        ),
        t(
            "scan_images",
            "Scan a workload's or pod's images for vulnerabilities with trivy or grype on this machine (slow: may pull images).",
            object(json!({})),
            &["resource", "name"],
            false,
        ),
        // ----- local manifests -----
        t(
            "list_manifests",
            "The .yaml/.yml/.json files of a directory under the one podlight started in, and the objects in each. Subdirectories are marked dir, or kustomize when they hold a kustomization (kustomization.yaml, .yml or Kustomization).",
            json!({ "path": str_p("Directory, relative to where podlight started or absolute under it (default: that directory). Hidden directories are not readable.") }),
            &[],
            false,
        ),
        t(
            "read_manifest",
            "A local manifest file (.yaml, .yml or .json only) under the directory podlight started in, or a kustomization directory there, built with kubectl kustomize (Secret values in the build read <redacted>; a kustomization that reads hidden files or files outside that directory is refused).",
            json!({ "path": str_p("File or kustomization directory, relative to where podlight started or absolute under it") }),
            &["path"],
            false,
        ),
        t(
            "manifest_template",
            "A starter manifest for a kind.",
            json!({
                "kind": enum_p("Kind", &manifests::TEMPLATE_KINDS), "namespace": str_p(NS_ONE),
            }),
            &["kind"],
            false,
        ),
        t(
            "diff_manifest",
            "kubectl diff of a manifest (text, a local file, or a kustomization directory with diff -k) against the cluster.",
            json!({ "text": str_p("Manifest YAML"), "path": str_p("Or a local manifest file or kustomization directory") }),
            &[],
            false,
        ),
        // ----- history, port-forwards, plugins -----
        t(
            "history",
            "podlight's activity history: what it read, wrote and ran, from the TUI, web UI and MCP.",
            json!({
                "kind": enum_p("Only one kind", &["read", "write", "command"]), "limit": int_p("Entries (default 100)"),
            }),
            &[],
            false,
        ),
        t("port_forwards", "Port-forwards this MCP server started.", json!({}), &[], false),
        t(
            "port_forward",
            "Forward local ports to a pod or service (LOCAL:REMOTE pairs; empty uses the podlight.io/port-forwards annotation, else the first port). Lives until stopped or the server stops.",
            json!({
                "kind": enum_p("pod or service", &["pod", "service"]), "namespace": str_p(NS_ONE), "name": str_p("Pod or service name"),
                "ports": str_p("e.g. 8080:80 or :80 (a free local port)"),
            }),
            &["kind", "name"],
            false,
        ),
        t(
            "stop_port_forward",
            "Stop a port-forward by id.",
            json!({ "id": int_p("Id from port_forwards") }),
            &["id"],
            false,
        ),
        t(
            "http_benchmark",
            "A small HTTP load test against a port-forward.",
            json!({
                "id": int_p("Port-forward id"), "requests": int_p("Total requests (default 200)"),
                "concurrency": int_p("Connections (default 10)"), "method": str_p("GET (default)"), "path": str_p("/ (default)"),
            }),
            &["id"],
            false,
        ),
        t("list_plugins", "Plugins from the config file, with the kinds they apply to.", json!({}), &[], false),
        t("list_themes", "podlight's built-in color themes, with the one the config file uses.", json!({}), &[], false),
        // Writes only the config file's theme: line, no cluster, so it is not
        // a write tool (the web UI allows it in read-only mode too).
        t(
            "set_theme",
            "Use a color theme in podlight: writes theme: NAME into the config file (no cluster change). The web UI shows it on its next load, the terminal UI from its next start.",
            json!({ "name": str_p("Theme name (see list_themes)") }),
            &["name"],
            false,
        ),
        // ----- changes (write) -----
        t("delete", "Delete an object.", object(json!({})), &["resource", "name"], true),
        t(
            "scale",
            "Set the replicas of a Deployment, StatefulSet, ReplicaSet or ReplicationController.",
            object(json!({ "replicas": int_p("Replicas, 0 or more") })),
            &["resource", "name", "replicas"],
            true,
        ),
        t(
            "restart",
            "Rolling restart of a Deployment, StatefulSet or DaemonSet (kubectl rollout restart).",
            object(json!({})),
            &["resource", "name"],
            true,
        ),
        t(
            "rollback",
            "Roll a Deployment back to its previous revision, or give a Deployment the pod template of one of its ReplicaSets (resource replicasets).",
            object(json!({})),
            &["resource", "name"],
            true,
        ),
        t(
            "set_image",
            "Change container images (kubectl set image).",
            object(
                json!({ "images": json!({ "type": "object", "description": "container name → image", "additionalProperties": { "type": "string" } }) }),
            ),
            &["resource", "name", "images"],
            true,
        ),
        t(
            "set_resources",
            "Change container requests/limits; a pod is resized in place. Format: \"app cpu=100m/500m mem=64Mi/128Mi; sidecar cpu=-/-\" (request/limit, - removes; without /LIM the limit stays as it is). What a pod sets for all its containers together (spec.resources) is changed with replace_object: its requests replace the sum of the containers', and its limits cap them all, while each container's own limit still applies. Suggested requests from measured usage come from the rightsize tool.",
            object(json!({ "resources": str_p("name cpu=REQ/LIM mem=REQ/LIM; ...") })),
            &["resource", "name", "resources"],
            true,
        ),
        t(
            "edit_data",
            "Change a ConfigMap's or Secret's data as plain text: set keys (added or changed; a Secret's values are base64-encoded for you) and remove keys. Only those keys are sent, as a merge patch that the API server refuses if the object changed meanwhile; binary keys cannot be changed. Returns what changed.",
            json!({
                "kind": enum_p("Which kind", &["configmap", "secret"]),
                "namespace": str_p(NS_ONE),
                "name": str_p("ConfigMap or Secret"),
                "set": str_p("Keys to add or change, as a YAML mapping of keys to plain-text values, one per line (key: value); quote a value to keep it exactly (1.10 unquoted reads as 1.1)"),
                "remove": str_p("Keys to remove, comma-separated"),
            }),
            &["kind", "name"],
            true,
        ),
        t(
            "gitops_action",
            "On an Argo CD Application or a Flux Kustomization or HelmRelease: sync (Flux: reconcile, its source first) what Git says now, refresh (Argo CD: compare with Git again), suspend or resume applying changes. Never prunes in Argo CD; a Flux Kustomization with spec.prune deletes what left Git.",
            json!({
                "action": enum_p("What to do", &["sync", "refresh", "suspend", "resume"]),
                "kind": enum_p("Which kind", &["application", "kustomization", "helmrelease"]),
                "namespace": str_p(NS_ONE), "name": str_p("Object name"),
            }),
            &["action", "kind", "name"],
            true,
        ),
        t(
            "node",
            "Cordon, uncordon or drain a node (drain evicts its pods; DaemonSet and static pods stay). Call drain_check before a drain and tell the user what it found.",
            json!({ "action": enum_p("What to do", &["cordon", "uncordon", "drain"]), "name": str_p("Node") }),
            &["action", "name"],
            true,
        ),
        t(
            "cronjob",
            "Trigger a CronJob now (creates a Job), or suspend/resume its schedule.",
            json!({ "action": enum_p("What to do", &["trigger", "suspend", "resume"]), "namespace": str_p(NS_ONE), "name": str_p("CronJob") }),
            &["action", "name"],
            true,
        ),
        t(
            "kill_pod",
            "Delete a pod at once (grace period 0, like kubectl delete --force --grace-period=0), for a pod stuck terminating.",
            json!({ "name": str_p("Pod name"), "namespace": str_p(NS_ONE) }),
            &["name"],
            true,
        ),
        t(
            "force_finalize",
            "Remove the finalizers of an object stuck deleting (what they wait for is skipped).",
            object(json!({})),
            &["resource", "name"],
            true,
        ),
        t(
            "replace_object",
            "Replace an object with edited YAML (as kubectl edit saves it). Keep kind, name, namespace and metadata.resourceVersion; a change made meanwhile is refused.",
            object(json!({ "yaml": str_p("The whole object") })),
            &["resource", "name", "yaml"],
            true,
        ),
        t(
            "apply_manifest",
            "kubectl apply of a manifest (text, a local file, or a kustomization directory with apply -k).",
            json!({ "text": str_p("Manifest YAML"), "path": str_p("Or a local manifest file or kustomization directory") }),
            &[],
            true,
        ),
        t(
            "helm_charts",
            "Charts in the added Helm repositories (helm search repo): name, chart version, app version, description.",
            json!({ "term": str_p("Search term (name or description); omit for every chart") }),
            &[],
            false,
        ),
        t("helm_repos", "The added Helm chart repositories (helm repo list).", json!({}), &[], false),
        t(
            "helm_install",
            "helm install of a chart as a new release (namespace created if missing). Values are YAML text.",
            json!({
                "namespace": str_p(NS_ONE), "name": str_p("Release name"),
                "chart": str_p("Chart: repo/chart (see helm_charts), oci://..., a path or a URL"),
                "version": str_p("Chart version (default: the newest)"),
                "values": str_p("Values as YAML (default: the chart's defaults)"),
            }),
            &["name", "chart"],
            true,
        ),
        t(
            "helm_upgrade",
            "helm upgrade of a release. The values given replace the current ones (no --reuse-values); omit values to keep the current user-supplied values.",
            json!({
                "namespace": str_p(NS_ONE), "name": str_p("Release"),
                "chart": str_p("Chart reference (default: the release's chart, when exactly one added repository has it)"),
                "version": str_p("Chart version (default: the release's current one)"),
                "values": str_p("Values as YAML (default: the current user-supplied values)"),
            }),
            &["name"],
            true,
        ),
        t(
            "helm_repo_add",
            "helm repo add: add a chart repository.",
            json!({ "name": str_p("Repository name"), "url": str_p("Repository URL (https://...)") }),
            &["name", "url"],
            true,
        ),
        t(
            "helm_rollback",
            "helm rollback of a release (to the previous revision, or one given).",
            json!({ "namespace": str_p(NS_ONE), "name": str_p("Release"), "revision": int_p("Revision") }),
            &["name"],
            true,
        ),
        t(
            "helm_uninstall",
            "helm uninstall of a release.",
            json!({ "namespace": str_p(NS_ONE), "name": str_p("Release") }),
            &["name"],
            true,
        ),
        t(
            "exec",
            "Run a command in a container and return its output (no terminal, no stdin; kubectl exec).",
            json!({
                "namespace": str_p(NS_ONE), "pod": str_p("Pod"), "container": str_p("Container (default: the pod's default)"),
                "command": { "type": "array", "items": { "type": "string" }, "description": "argv, e.g. [\"sh\", \"-c\", \"env | sort\"]" },
                "timeout_seconds": int_p("Default 60, max 600"),
            }),
            &["pod", "command"],
            true,
        ),
        t(
            "read_pod_file",
            "A file from a container (cat through exec), as text.",
            json!({
                "namespace": str_p(NS_ONE), "pod": str_p("Pod"), "container": str_p("Container"), "path": str_p("Absolute path"),
            }),
            &["pod", "path"],
            true,
        ),
        t(
            "write_pod_file",
            "Write text to a file in a container (through exec).",
            json!({
                "namespace": str_p(NS_ONE), "pod": str_p("Pod"), "container": str_p("Container"), "path": str_p("Absolute path"),
                "content": str_p("File content"),
            }),
            &["pod", "path", "content"],
            true,
        ),
        t(
            "serviceaccount_kubeconfig",
            "A kubeconfig that signs in as a ServiceAccount, with a short-lived token.",
            json!({
                "namespace": str_p(NS_ONE), "name": str_p("ServiceAccount"), "hours": int_p("Token lifetime (default 1, max 8760)"),
            }),
            &["name"],
            true,
        ),
        t(
            "run_plugin",
            "Run a config-file plugin on this machine without a terminal (a minute at most). Plugins marked dangerous count as changes.",
            json!({
                "name": str_p("Plugin name (see list_plugins)"),
                "resource": str_p("Resource of the object to run it on, one of the plugin's scopes"),
                "namespace": str_p(NS_ONE),
                "object": str_p("The object's name: the plugin's $NAME, $NAMESPACE, $IMAGE... are read from it. Not needed by a plugin that uses none"),
                "container": str_p("For a plugin of containers: the container, with object the pod (resource pods)"),
            }),
            &["name"],
            false,
        ),
    ]
}

/// Whether a config pattern (`name`, `prefix*`, `read`, `write`, `all`) names a tool.
fn pattern_matches(p: &str, t: &Tool) -> bool {
    match p {
        "all" | "*" => true,
        "read" => !t.write,
        "write" => t.write,
        _ => match p.strip_suffix('*') {
            Some(prefix) => t.name.starts_with(prefix),
            None => t.name == p,
        },
    }
}

/// Every pattern must name at least one tool, so a typo is not silently ignored.
pub fn check_patterns(patterns: &[String]) -> Result<(), String> {
    let tools = all();
    for p in patterns {
        if !tools.iter().any(|t| pattern_matches(p, t)) {
            return Err(format!("{p:?} names no tool (a tool name, prefix*, read or write; see podlight mcp --list)"));
        }
    }
    Ok(())
}

/// The names of the tools the config leaves on: those in `allow` (all when
/// empty), minus those in `disable`.
pub fn enabled(allow: &[String], disable: &[String]) -> std::collections::BTreeSet<&'static str> {
    all()
        .iter()
        .filter(|t| allow.is_empty() || allow.iter().any(|p| pattern_matches(p, t)))
        .filter(|t| !disable.iter().any(|p| pattern_matches(p, t)))
        .map(|t| t.name)
        .collect()
}

/// Every tool with whether it changes the cluster, for `podlight mcp --list`.
pub fn catalog() -> Vec<(&'static str, bool, &'static str)> {
    all().into_iter().map(|t| (t.name, t.write, t.description)).collect()
}

/// The tools a client sees: those the config enables, without writes in read-only mode.
pub fn list(srv: &Srv) -> Vec<Value> {
    all()
        .into_iter()
        .filter(|t| srv.is_enabled(t.name) && !(srv.readonly() && t.write))
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": { "type": "object", "properties": t.props, "required": t.required },
                "annotations": {
                    "readOnlyHint": !t.write && !matches!(t.name, "port_forward" | "stop_port_forward" | "use_context" | "run_plugin"),
                    "destructiveHint": t.write || t.name == "run_plugin",
                    "openWorldHint": false,
                },
            })
        })
        .collect()
}

// ---------- arguments ----------

struct Args<'a>(&'a Map<String, Value>);

impl Args<'_> {
    fn opt(&self, k: &str) -> Option<String> {
        match self.0.get(k)? {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
    /// Text whose line breaks and indentation count (YAML): as given, not
    /// trimmed. A `|` block that ends the text keeps its last line break.
    fn text(&self, k: &str) -> Option<String> {
        self.0.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string)
    }
    fn req(&self, k: &str) -> Result<String, String> {
        self.opt(k).ok_or_else(|| format!("missing argument {k:?}"))
    }
    fn int(&self, k: &str) -> Option<i64> {
        match self.0.get(k)? {
            // `30.0` is 30, as some clients send whole numbers.
            Value::Number(n) => {
                n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 1e15).map(|f| f as i64))
            }
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    fn flag(&self, k: &str) -> bool {
        matches!(self.0.get(k), Some(Value::Bool(true))) || self.opt(k).is_some_and(|v| v == "true")
    }
    /// Like [`Self::ns_any`], and several comma-separated (`a,b`) made plain.
    fn ns_set(&self) -> Result<Option<String>, String> {
        self.opt("namespace").filter(|n| n != "all" && n != "*").map(|n| k8s::namespace_set(&n)).transpose()
    }
    /// A namespace where "all" or none means every namespace.
    /// Refuses several (`a,b`): only lists take a set.
    fn ns_any(&self) -> Result<Option<String>, String> {
        let ns = self.opt("namespace").filter(|n| n != "all" && n != "*");
        if ns.as_deref().is_some_and(|n| n.contains(',')) {
            return Err("one namespace or all here, not several".into());
        }
        Ok(ns)
    }
}

/// An error as one line: the API server's message rather than kube's dump of it.
fn e(err: impl Into<anyhow::Error>) -> String {
    let err = err.into();
    if let Some(kube::Error::Api(s)) = err.downcast_ref::<kube::Error>() {
        return format!("{} ({}, {})", s.message, s.reason, s.code);
    }
    format!("{err:#}")
}

fn api_err(err: crate::web::ApiError) -> String {
    err.1
}

/// The server's connection and the namespace an object tool works in when
/// none is given, read together: a `use_context` switches both, and a call
/// must not act on one cluster in the namespace of another.
async fn connection(srv: &Srv) -> (Kube, String) {
    let k = srv.kube.read().await;
    let ns = srv.namespace.read().await.clone();
    // The server's namespace may be a set (`-n a,b`): its first one.
    let home = match ns.as_deref().and_then(|n| k8s::namespaces(Some(n)).first().map(|f| f.to_string())) {
        Some(n) => n,
        None => k.default_ns.clone(),
    };
    (k.clone(), home)
}

/// The namespace an object tool works in: the argument, else podlight's (`home`).
/// "all" is refused rather than read as `home`: a delete or an exec asked for
/// "all" namespaces must not act on an object of that name in the default one.
fn ns_one(home: &str, a: &Args<'_>) -> Result<String, String> {
    Ok(match a.opt("namespace") {
        Some(n) if n == "all" || n == "*" => {
            return Err("give one namespace here (or none for podlight's), not all".into());
        }
        Some(n) if n.contains(',') => return Err("one namespace here, not several".into()),
        Some(n) => n,
        None => home.to_string(),
    })
}

async fn resource(srv: &Srv, name: &str) -> Result<Resource, String> {
    let list = srv.resources.read().await;
    crate::web::find_resource(&list, name).ok_or_else(|| format!("unknown resource {name:?} (see api_resources)"))
}

/// The object an object tool names: (resource, namespace if namespaced, name).
async fn target(srv: &Srv, home: &str, a: &Args<'_>) -> Result<(Resource, Option<String>, String), String> {
    let res = resource(srv, &a.req("resource")?).await?;
    let ns = if res.namespaced { Some(ns_one(home, a)?) } else { None };
    Ok((res, ns, a.req("name")?))
}

/// A table as kubectl prints it: padded columns, a NAMESPACE column when rows have one.
pub fn table_text(t: &TableData, limit: usize) -> String {
    let with_ns = t.rows.iter().any(|r| r.namespace.is_some()) && !t.columns.iter().any(|c| c.name == "NAMESPACE");
    let cut = |s: &str| {
        let s = s.replace('\n', " ");
        if s.chars().count() > 80 { format!("{}…", s.chars().take(79).collect::<String>()) } else { s }
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut head: Vec<String> = t.columns.iter().map(|c| c.name.clone()).collect();
    if with_ns {
        head.insert(0, "NAMESPACE".into());
    }
    rows.push(head);
    for r in t.rows.iter().take(limit) {
        let mut cells: Vec<String> = r.cells.iter().map(|c| cut(c)).collect();
        if with_ns {
            cells.insert(0, r.namespace.clone().unwrap_or_default());
        }
        rows.push(cells);
    }
    let n = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..n)
        .map(|i| rows.iter().map(|r| r.get(i).map(|c| c.chars().count()).unwrap_or(0)).max().unwrap_or(0))
        .collect();
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| {
            r.iter()
                .enumerate()
                .map(|(i, c)| if i + 1 == r.len() { c.clone() } else { format!("{c:<w$}", w = widths[i]) })
                .collect::<Vec<_>>()
                .join("   ")
                .trim_end()
                .to_string()
        })
        .collect();
    if t.rows.is_empty() {
        out = vec!["No resources found.".into()];
    } else if t.rows.len() > limit {
        out.push(format!("… {} more rows (raise limit, or filter with a selector)", t.rows.len() - limit));
    }
    out.join("\n")
}

fn cap(mut s: String) -> String {
    if s.len() > MAX_ANSWER {
        let mut end = MAX_ANSWER;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        let total = s.len();
        s.truncate(end);
        s.push_str(&format!("\n… cut at {MAX_ANSWER} of {total} bytes; ask for less (tail, selectors, limit)"));
    }
    s
}

/// Run a tool. Errors come back as the tool's error text.
pub async fn call(srv: &Srv, name: &str, args: &Value) -> Out {
    let Some(tool) = all().into_iter().find(|t| t.name == name) else {
        return Err(format!("unknown tool {name:?}"));
    };
    if !srv.is_enabled(tool.name) {
        return Err(format!("the tool {name} is turned off in podlight's config file (mcp.tools / mcp.disable)"));
    }
    if tool.write && srv.readonly() {
        return Err(
            "read-only mode: podlight's MCP server refuses changes (--readonly, :mcp ro or mcp.readonly in the config)"
                .into(),
        );
    }
    let empty = Map::new();
    let a = Args(args.as_object().unwrap_or(&empty));
    run(srv, name, &a).await.map(cap)
}

async fn run(srv: &Srv, name: &str, a: &Args<'_>) -> Out {
    let (kube, home) = connection(srv).await;
    let home = home.as_str();
    let k = &kube;
    match name {
        "cluster_info" => {
            let version = k.server_version().await.unwrap_or_else(|e| format!("unknown ({e})"));
            Ok([
                format!("context: {}", k.context),
                format!("cluster: {}", k.cluster),
                format!("user: {}", k.user),
                format!("server version: {version}"),
                format!("default namespace: {}", srv.namespace.read().await.clone().unwrap_or(k.default_ns.clone())),
                format!("read-only: {}", srv.readonly()),
                format!("resource kinds: {}", srv.resources.read().await.len()),
            ]
            .join("\n"))
        }
        "list_contexts" => {
            let lines: Vec<String> = k
                .contexts()
                .into_iter()
                .map(|c| {
                    let mark = if c.name == k.context { "*" } else { " " };
                    format!("{mark} {}   cluster={} user={} namespace={}", c.name, c.cluster, c.user, c.namespace)
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "use_context" => {
            let name = a.req("name")?;
            let ticket = srv.begin_switch();
            let next = Kube::connect(Some(name.clone())).await.map_err(e)?;
            let resources = next.discover().await.unwrap_or_else(|_| k8s::builtin_resources());
            let ns = next.default_ns.clone();
            if !srv.switch(next, resources, ticket).await {
                return Err(format!("not switched to {name}: a use_context called after this one came first"));
            }
            history::add(&name, history::Kind::Command, "mcp use_context", &name, &format!("use_context {name}"), "ok");
            Ok(format!("Now using context {name}; tools given no namespace use {ns}"))
        }
        "api_resources" => {
            let f = a.opt("filter").map(|f| f.to_lowercase());
            let list = srv.resources.read().await;
            let mut out = vec!["NAME   SHORTNAMES   KIND   NAMESPACED   VERBS".to_string()];
            for r in list.iter() {
                if f.as_ref().is_some_and(|f| !r.kubectl_name().contains(f) && !r.kind.to_lowercase().contains(f)) {
                    continue;
                }
                out.push(format!(
                    "{}   {}   {}   {}   {}",
                    r.kubectl_name(),
                    r.short_names.join(","),
                    r.kind,
                    r.namespaced,
                    r.verbs.join(",")
                ));
            }
            Ok(out.join("\n"))
        }
        "list_resources" => {
            let res = resource(srv, &a.req("resource")?).await?;
            let namespace = if res.namespaced { a.ns_set()? } else { None };
            let q = ListQuery {
                resource: res.clone(),
                namespace: namespace.clone(),
                label_selector: a.opt("label_selector"),
                field_selector: a.opt("field_selector"),
            };
            let (mut t, failed) = k.list_table_parts(&q).await.map_err(e)?;
            if matches!(res.kind.as_str(), "Pod" | "Node") {
                let scope = match (res.kind.as_str(), &namespace) {
                    ("Node", _) => metrics::PodScope::None,
                    // A set (`a,b`) is fetched one namespace at a time by metrics::fetch.
                    (_, Some(ns)) => metrics::PodScope::Namespace(ns.clone()),
                    _ => metrics::PodScope::All,
                };
                if let Ok(snap) = metrics::fetch(k, &scope).await {
                    metrics::add_columns(&snap, &res.kind, &mut t);
                }
            }
            if let Some(by) = a.opt("sort") {
                let (desc, by) = match by.strip_prefix('-') {
                    Some(b) => (true, b.trim()),
                    None => (false, by.as_str()),
                };
                let Some(c) = t.columns.iter().position(|c| c.name.eq_ignore_ascii_case(by)) else {
                    let names: Vec<_> = t.columns.iter().map(|c| c.name.as_str()).collect();
                    return Err(format!("no column {by:?}; columns: {}", names.join(", ")));
                };
                let cell = |r: &crate::k8s::Row| r.cells.get(c).cloned().unwrap_or_default();
                let mode = crate::app::CellOrder::of(t.rows.iter().filter_map(|r| r.cells.get(c)));
                t.rows.sort_by(|x, y| crate::app::compare_cells(mode, &cell(x), &cell(y), desc));
            }
            history::add(&k.context, history::Kind::Read, "mcp list", &res.plural, "", "ok");
            let text = table_text(&t, a.int("limit").map(|l| l.max(1) as usize).unwrap_or(DEFAULT_ROWS));
            Ok(if failed.is_empty() { text } else { format!("{text}\nLeft out: {}", failed.join("; ")) })
        }
        "list_workloads" => {
            // Like the TUI, a kind the cluster does not serve is left out.
            let mut resources = Vec::new();
            for (_, plural) in crate::workloads::KINDS {
                if let Ok(r) = resource(srv, plural).await {
                    resources.push(r);
                }
            }
            if resources.is_empty() {
                return Err("no workload kind is served by this cluster".into());
            }
            let (t, failed) = crate::workloads::list(k, resources, a.ns_set()?).await.map_err(e)?;
            history::add(&k.context, history::Kind::Read, "mcp list", "workloads", "", "ok");
            let text = table_text(&t, DEFAULT_ROWS);
            Ok(if failed.is_empty() { text } else { format!("{text}\nLeft out: {}", failed.join("; ")) })
        }
        "get" => {
            let (res, ns, name) = target(srv, home, a).await?;
            if a.opt("format").as_deref() == Some("json") {
                let v = k.get_json(&res, ns.as_deref(), &name).await.map_err(e)?;
                serde_json::to_string_pretty(&v).map_err(e)
            } else {
                k.get_yaml(&res, ns.as_deref(), &name).await.map_err(e)
            }
        }
        "describe" => {
            let (res, ns, name) = target(srv, home, a).await?;
            k.describe(&res, ns.as_deref(), &name).await.map_err(e)
        }
        "events" => {
            let object = match (a.opt("kind"), a.opt("name")) {
                (Some(kind), Some(name)) => {
                    // Events name kinds as Kind (Pod), not as resources.
                    let kind = match resource(srv, &kind).await {
                        Ok(r) => r.kind,
                        Err(_) => kind,
                    };
                    Some((kind, name))
                }
                _ => None,
            };
            let q = EventQuery { namespace: a.ns_any()?, warnings_only: a.flag("warnings_only"), object };
            let t = events::list(k, &q).await.map_err(e)?;
            Ok(table_text(&t, a.int("limit").map(|l| l.max(1) as usize).unwrap_or(DEFAULT_ROWS)))
        }
        "logs" => {
            let ns = ns_one(home, a)?;
            let target = match (a.opt("pod"), a.opt("resource"), a.opt("name")) {
                (Some(pod), _, _) => LogTarget::Pod { pod, container: a.opt("container") },
                (None, Some(r), Some(name)) => {
                    let res = resource(srv, &r).await?;
                    if res.kind == "Pod" {
                        LogTarget::Pod { pod: name, container: a.opt("container") }
                    } else if k8s::has_pod_selector(&res.kind) {
                        LogTarget::Workload { res, name }
                    } else {
                        return Err(format!("{} has no logs", res.kind));
                    }
                }
                _ => return Err("give pod, or resource and name".into()),
            };
            let spec = LogSpec {
                ns,
                target,
                all_containers: a.flag("all_containers"),
                previous: a.flag("previous"),
                since: a.int("since_seconds").filter(|s| *s > 0),
            };
            let tail = a.int("tail").unwrap_or(200).clamp(1, 5000);
            let expr = a.opt("jq").map(|q| q.trim().to_string()).filter(|q| !q.is_empty());
            // Checked before the request; compiled again after it, as a filter is not Send.
            if let Some(q) = &expr {
                crate::logjson::Jq::compile(q).map_err(|e| format!("jq: {e}"))?;
            }
            let lines = k.fetch_logs(&spec, tail).await.map_err(e)?;
            let keep_ts = !matches!(a.0.get("timestamps"), Some(Value::Bool(false)));
            // Matched as returned: with the timestamp unless `timestamps` is false.
            let fetched = lines.len();
            let filter = a.opt("filter").and_then(|f| crate::app::LineFilter::parse(&f));
            let lines: Vec<&str> = lines
                .iter()
                .map(|l| if keep_ts { l.as_str() } else { k8s::strip_timestamp(l) })
                .filter(|l| filter.as_ref().is_none_or(|f| f.hit(l)))
                .collect();
            let pretty = a.flag("pretty_json");
            if expr.is_none() && !pretty || lines.is_empty() {
                return Ok(match (lines.is_empty(), &filter) {
                    (true, Some(_)) => format!("(none of the last {fetched} lines matches the filter)"),
                    (true, None) => "(no log lines)".into(),
                    _ => lines.join("\n"),
                });
            }
            let lines: Vec<String> = lines.into_iter().map(str::to_string).collect();
            let n = lines.len();
            let s = crate::logjson::summarize(lines, spec.tagged(), pretty, expr, String::new()).await?;
            let mut out = s.text;
            if s.entries == 0 {
                out = format!("(the jq filter gives no output for the last {n} lines)");
            }
            if s.not_json + s.errors > 0 {
                out.push_str(&format!("\n(skipped: {} not JSON, {} where the jq filter failed)", s.not_json, s.errors));
            }
            Ok(out)
        }
        "containers" => {
            let ns = ns_one(home, a)?;
            let pods = resource(srv, "pods").await?;
            let pod = k.get_json(&pods, Some(&ns), &a.req("pod")?).await.map_err(e)?;
            Ok(table_text(&k8s::container_rows(&pod), DEFAULT_ROWS))
        }
        "decode_secret" => {
            let ns = ns_one(home, a)?;
            k.decoded_secret(&ns, &a.req("name")?).await.map_err(e)
        }
        "relations" => {
            let (res, ns, name) = target(srv, home, a).await?;
            let obj = k.get_json(&res, ns.as_deref(), &name).await.map_err(e)?;
            let mut out = Vec::new();
            let refs = obj["metadata"]["ownerReferences"].as_array().cloned().unwrap_or_default();
            match refs.iter().find(|r| r["controller"] == true).or(refs.first()) {
                Some(o) => out.push(format!(
                    "Owner: {} {}",
                    o["kind"].as_str().unwrap_or(""),
                    o["name"].as_str().unwrap_or("")
                )),
                None => out.push("Owner: none".into()),
            }
            let n = ns.clone().unwrap_or_default();
            if relations::has_users(&res.kind) {
                out.push(String::new());
                out.push("Used by:".into());
                out.push(match relations::used_by(k, &n, &res.kind, &name).await {
                    Ok(t) => table_text(&t, DEFAULT_ROWS),
                    Err(err) => e(err),
                });
            }
            if relations::xrayable(&res.kind) {
                out.push(String::new());
                out.push("Xray:".into());
                out.push(match relations::xray(k, &n, &res.kind, &name).await {
                    Ok(t) => t,
                    Err(err) => e(err),
                });
            }
            Ok(out.join("\n"))
        }
        "xray" => {
            let ns = a.ns_any()?;
            let kind = match a.opt("resource") {
                Some(r) => Some(resource(srv, &r).await?.kind),
                None => None,
            };
            let name = a.opt("name");
            if name.is_some() && kind.is_none() {
                return Err("name needs resource".into());
            }
            let objects = crate::xray::fetch(k, ns.as_deref()).await.map_err(e)?;
            let roots = crate::xray::build(&objects, kind.as_deref(), name.as_deref(), ns.is_none()).map_err(e)?;
            let mut text = crate::xray::render_text(&roots);
            if text.is_empty() {
                text = "No workloads.".into();
            }
            if !objects.no_access.is_empty() {
                text.push_str(&format!("\n\nNot listed (no access): {}", objects.no_access.join(", ")));
            }
            Ok(text)
        }
        "doctor" => {
            let mut r = doctor::run(k, a.ns_any()?.as_deref()).await;
            r.weigh(srv.weight);
            if a.opt("format").as_deref() == Some("json") {
                serde_json::to_string_pretty(&r).map_err(e)
            } else {
                Ok(doctor::render_text(&r, false))
            }
        }
        "cost" => {
            let ns = a.ns_any()?;
            // A failed sampling falls back to one reading, as the CLI does,
            // and the report says why.
            let (averaged, failed) = match cost_window(a.int("sample_seconds")) {
                Some(window) => match cost::sample_usage(k, ns.as_deref(), window).await {
                    Ok(avg) => (Some(avg), None),
                    Err(err) => (None, Some(err)),
                },
                None => (None, None),
            };
            let mut r = cost::run(k, ns.as_deref(), srv.prices.clone(), averaged).await;
            if let Some(err) = failed {
                r.sampling_error = Some(format!("{err:#}"));
            }
            if a.opt("format").as_deref() == Some("json") {
                serde_json::to_string_pretty(&r).map_err(e)
            } else {
                Ok(cost::render_text(&r, a.flag("by_namespace")))
            }
        }
        "top" => {
            let pods = a.req("kind")? == "pods";
            let res = resource(srv, if pods { "pods" } else { "nodes" }).await?;
            let namespace = if pods { a.ns_any()? } else { None };
            let scope = match (&namespace, pods) {
                (_, false) => metrics::PodScope::None,
                (Some(ns), true) => metrics::PodScope::Namespace(ns.clone()),
                (None, true) => metrics::PodScope::All,
            };
            let snap = metrics::fetch(k, &scope).await.map_err(|err| format!("metrics-server: {}", e(err)))?;
            let q = ListQuery { resource: res.clone(), namespace, label_selector: None, field_selector: None };
            let mut t = k.list_table(&q).await.map_err(e)?;
            metrics::add_columns(&snap, &res.kind, &mut t);
            let by_mem = a.opt("sort").as_deref() == Some("mem");
            t.rows.sort_by(|x, y| {
                let (vx, vy) = if by_mem { (x.mem, y.mem) } else { (x.cpu, y.cpu) };
                vy.unwrap_or(-1.0).total_cmp(&vx.unwrap_or(-1.0))
            });
            let keep: Vec<usize> = t
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    matches!(c.name.as_str(), "NAME" | "STATUS" | "CPU" | "%CPU" | "MEM" | "%MEM" | "NODE")
                })
                .map(|(i, _)| i)
                .collect();
            t.columns = keep.iter().map(|&i| t.columns[i].clone()).collect();
            for r in &mut t.rows {
                r.cells = keep.iter().map(|&i| r.cells.get(i).cloned().unwrap_or_default()).collect();
            }
            Ok(table_text(&t, DEFAULT_ROWS))
        }
        "pulses" => {
            let s = pulses::sample(k, a.ns_any()?.as_deref()).await;
            let lines: Vec<String> = pulses::KINDS
                .iter()
                .zip(&s.counts)
                .map(|((title, _, _), c)| match c {
                    Some(c) if *title == "Events" => format!("{title}: {} recent warnings of {}", c.faults(), c.total),
                    Some(c) => format!("{title}: {}/{} healthy", c.ok, c.total),
                    None => format!("{title}: could not list"),
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "prometheus" => {
            let kind = a.req("kind")?;
            let name = a.req("name")?;
            let ns = ns_one(home, a)?;
            let queries = prom::queries(&kind, &ns, &name).ok_or_else(|| format!("no Prometheus charts for {kind}"))?;
            let range = prom::parse_range(a.opt("range").as_deref().unwrap_or("1h")).map_err(e)?;
            let ep = prom::locate(k).await.map_err(e)?;
            let end = Timestamp::now();
            let start = end - range;
            let step = range / prom::WIDTH as i32;
            let runs = queries.iter().map(|(_, _, q)| prom::query_range(k, &ep, q, start, end, step));
            let results = futures::future::join_all(runs).await;
            let mut out = vec![format!(
                "Prometheus {}, {} to {}",
                ep.describe(),
                start.strftime("%H:%M"),
                end.strftime("%H:%M UTC")
            )];
            for ((title, unit, query), r) in queries.iter().zip(results) {
                out.push(String::new());
                out.push(format!("{title}  ({query})"));
                match r {
                    Ok(p) if p.is_empty() => out.push("  no data".into()),
                    Ok(p) => {
                        let vals: Vec<f64> = p.iter().map(|(_, v)| *v).collect();
                        let (min, max) = vals.iter().fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
                        let avg = vals.iter().sum::<f64>() / vals.len() as f64;
                        let f = |v: f64| prom::fmt(v, *unit);
                        out.push(format!(
                            "  last {}  avg {}  min {}  max {}  ({} points)",
                            f(*vals.last().unwrap_or(&0.0)),
                            f(avg),
                            f(min),
                            f(max),
                            vals.len()
                        ));
                    }
                    Err(err) => out.push(format!("  error: {}", e(err))),
                }
            }
            Ok(out.join("\n"))
        }
        "rbac" => {
            let view = a.req("view")?;
            let q = match view.as_str() {
                "who_can" => {
                    rbac::Query::WhoCan { verb: a.req("verb")?, resource: a.req("verb_resource")?, ns: a.ns_any()? }
                }
                v => {
                    let kind = a.req("kind")?;
                    let name = a.req("name")?;
                    let ns = a.ns_any()?;
                    match v {
                        "rules" => rbac::Query::Rules { ns: ns.filter(|_| kind == "Role"), kind, name },
                        "binding" => rbac::Query::Binding { ns: ns.filter(|_| kind == "RoleBinding"), kind, name },
                        "policies" => rbac::Query::Policies { ns: ns.filter(|_| kind == "ServiceAccount"), kind, name },
                        other => return Err(format!("unknown view {other:?}")),
                    }
                }
            };
            let t = rbac::run(k, &q).await.map_err(e)?;
            Ok(format!("{}\n{}", q.title(), table_text(&t, DEFAULT_ROWS)))
        }
        "helm_releases" => {
            let revs = helm::releases(k, a.ns_any()?.as_deref()).await.map_err(e)?;
            Ok(table_text(&helm::list_table(helm::latest(revs)), DEFAULT_ROWS))
        }
        "helm_history" => {
            let ns = ns_one(home, a)?;
            let revs = helm::revisions(k, Some(&ns), Some(&a.req("name")?)).await.map_err(e)?;
            Ok(table_text(&helm::history_table(revs), DEFAULT_ROWS))
        }
        "helm_get" => {
            let ns = ns_one(home, a)?;
            let name = a.req("name")?;
            let rel = match a.int("revision") {
                Some(r) => helm::revision(k, &ns, &name, r).await.map_err(e)?,
                None => helm::revisions(k, Some(&ns), Some(&name))
                    .await
                    .map_err(e)?
                    .into_iter()
                    .max_by_key(|r| r.revision)
                    .ok_or_else(|| format!("no release {name} in {ns}"))?,
            };
            Ok(if a.req("part")? == "manifest" { rel.manifest } else { rel.values_yaml() })
        }
        "network_policies" => {
            let ns = ns_one(home, a)?;
            match a.opt("pod") {
                Some(p) => {
                    let (ns, p) = netpol::parse_target(&p, &ns);
                    let r = netpol::run_pod(k, &ns, &p).await.map_err(e)?;
                    let json = serde_json::to_string_pretty(&r).map_err(e)?;
                    Ok(format!("{}\n\n{}\n\nJSON:\n{json}", r.title(), r.render()))
                }
                None => {
                    let r = netpol::run_namespace(k, &ns).await.map_err(e)?;
                    let json = serde_json::to_string_pretty(&r).map_err(e)?;
                    Ok(format!("{}\n\nJSON:\n{json}", r.render()))
                }
            }
        }
        "can_reach" => {
            let ns = ns_one(home, a)?;
            let mut port = a.req("port")?;
            if let Some(proto) = a.opt("protocol").filter(|_| !port.contains('/')) {
                port = format!("{port}/{proto}");
            }
            let (from, to) = (netpol::parse_target(&a.req("from")?, &ns), netpol::parse_target(&a.req("to")?, &ns));
            let r = netpol::run_reach(k, (&from.0, &from.1), (&to.0, &to.1), &port).await.map_err(e)?;
            let json = serde_json::to_string_pretty(&r).map_err(e)?;
            Ok(format!("{}\n\n{}\n\nJSON:\n{json}", r.title(), r.render()))
        }
        "rightsize" => {
            let ns = a.ns_any()?;
            let window = match a.opt("window") {
                Some(w) => crate::rightsize::parse_window(&w).map_err(|err| format!("window: {err}"))?,
                None => crate::rightsize::DEFAULT_WINDOW,
            };
            let r =
                crate::rightsize::run(k, ns.as_deref(), window, &srv.rightsize.of(k, ns.as_deref()), &srv.prices).await;
            let json = serde_json::to_string_pretty(&r).map_err(e)?;
            Ok(format!("{}\n\nJSON:\n{json}", r.render_text()))
        }
        "deprecated_apis" => {
            let ns = a.ns_any()?;
            let r = crate::deprecations::run(k, a.opt("target_version").as_deref(), ns.as_deref()).await.map_err(e)?;
            let json = serde_json::to_string_pretty(&r).map_err(e)?;
            Ok(format!("{}\n\nJSON:\n{json}", r.render_text()))
        }
        "why" => {
            let kind = a.req("kind")?;
            let kind = why::Kind::parse(&kind).ok_or_else(|| {
                format!("kind must be pod, deployment, statefulset, daemonset, replicaset or job, not {kind:?}")
            })?;
            let r = why::run(k, kind, &ns_one(home, a)?, &a.req("name")?).await.map_err(e)?;
            let s = why::Surface::Mcp;
            Ok(format!("{}\n\n{}\n\nJSON:\n{}", r.title(), r.render(s), r.to_json(s)))
        }
        "timeline" => {
            use crate::timeline::{DEFAULT_WINDOW, Query, What, run};
            let window = match a.opt("window") {
                Some(w) => crate::rightsize::parse_window(&w).map_err(|err| format!("window: {err}"))?,
                None => DEFAULT_WINDOW,
            };
            let q = match a.opt("name") {
                Some(name) => {
                    let kind = a.req("kind")?;
                    let list = srv.resources.read().await;
                    let res = crate::web::find_resource(&list, &kind)
                        .or_else(|| list.iter().find(|r| r.kind.eq_ignore_ascii_case(&kind)).cloned())
                        .ok_or_else(|| format!("unknown kind {kind:?}"))?;
                    let ns = if res.namespaced { ns_one(home, a)? } else { String::new() };
                    Query {
                        namespace: None,
                        object: Some((crate::timeline::kind_in(&res.group, &res.kind), ns, name)),
                        window,
                    }
                }
                None => Query { namespace: a.ns_any()?, object: None, window },
            };
            let only = match a.opt("only").as_deref() {
                None => None,
                Some("change") => Some(What::Change),
                Some("warning") => Some(What::Warning),
                Some(o) => return Err(format!("only must be change or warning, not {o:?}")),
            };
            let resources = srv.resources.read().await.clone();
            let r = run(k, &resources, &q).await.map_err(e)?;
            let notes: Vec<String> = r.notes.iter().map(|n| format!("- {n}")).collect();
            Ok(format!("{}\n{}\n\n{}", r.title, notes.join("\n"), r.to_lines(only, 300)))
        }
        "gitops" => {
            let ns = a.ns_any()?;
            let (entries, failed) = gitops::entries(k, ns.as_deref()).await.map_err(e)?;
            let all = ns.as_deref().is_none_or(|n| n.contains(','));
            let mut out = table_text(&gitops::table(entries, all, jiff::Timestamp::now()), usize::MAX);
            for f in failed {
                out.push_str(&format!("\nnot listed: {f}"));
            }
            Ok(out)
        }
        "drain_check" => {
            let r = crate::drain::run(k, &a.req("name")?).await.map_err(e)?;
            let json = serde_json::to_string_pretty(&r).map_err(e)?;
            Ok(format!("{}\n\nJSON:\n{json}", r.render()))
        }
        "diff_revisions" => {
            use revdiff::{Kind, Part};
            let kind = a.req("kind")?;
            let kind = match Kind::parse(&kind) {
                Some(k @ (Kind::Deployment | Kind::StatefulSet | Kind::DaemonSet | Kind::Helm)) => k,
                _ => return Err(format!("kind must be deployment, statefulset, daemonset or helm, not {kind:?}")),
            };
            let part = match (kind, a.opt("part").map(|p| Part::parse(&p))) {
                (Kind::Helm, None | Some(Some(Part::Values))) => Part::Values,
                (Kind::Helm, Some(Some(Part::Manifest))) => Part::Manifest,
                (Kind::Helm, Some(_)) => return Err("part must be values or manifest".into()),
                (_, Some(_)) => return Err("part is for Helm releases only".into()),
                (_, None) => Part::Template,
            };
            let req = revdiff::Request {
                kind,
                ns: ns_one(home, a)?,
                name: a.req("name")?,
                from: a.int("from"),
                to: a.int("to"),
                part,
                other: None,
            };
            Ok(revdiff::diff(k, &req).await.map_err(e)?.text)
        }
        "scan_images" => {
            let scanner =
                vulns::Scanner::find().ok_or("no scanner found: install trivy or grype (or set PODLIGHT_SCANNER)")?;
            let (res, ns, name) = target(srv, home, a).await?;
            if !containers::editable(&res.kind) {
                return Err(format!("{} has no images to scan", res.kind));
            }
            let obj = k.get_json(&res, ns.as_deref(), &name).await.map_err(e)?;
            let images = containers::images(&obj, &res.kind);
            let results = futures::future::join_all(images.iter().map(|i| vulns::scan(scanner, i))).await;
            let results: Vec<_> = images.into_iter().zip(results.into_iter().map(|r| r.map_err(e))).collect();
            Ok(vulns::report(scanner, &results))
        }
        "list_manifests" => {
            let dir = local::resolve(a.opt("path").as_deref()).map_err(api_err)?;
            // Reading and parsing every file is blocking work: off the async workers.
            let read = dir.clone();
            let t = tokio::task::spawn_blocking(move || local::listing(&read))
                .await
                .map_err(|err| err.to_string())?
                .map_err(api_err)?;
            Ok(format!("{}\n{}", dir.display(), table_text(&t, DEFAULT_ROWS)))
        }
        "read_manifest" => match local::target(Some(&a.req("path")?)).map_err(api_err)? {
            local::Target::File(p) => crate::yamlsafe::read_file(&p).map_err(|err| format!("{}: {err}", p.display())),
            local::Target::Kustomize(dir) => {
                local::kustomize_run(k, manifests::Kustomize::Build, &dir).await.map_err(api_err)
            }
        },
        "manifest_template" => {
            let kind = a.req("kind")?;
            let ns = ns_one(home, a)?;
            manifests::template(&kind, &ns).ok_or_else(|| format!("no template for {kind:?}"))
        }
        "diff_manifest" | "apply_manifest" => {
            let verb = if name == "diff_manifest" { "diff" } else { "apply" };
            let file = match a.opt("path").map(|p| local::target(Some(&p))).transpose().map_err(api_err)? {
                Some(local::Target::Kustomize(dir)) => {
                    let verb =
                        if name == "diff_manifest" { manifests::Kustomize::Diff } else { manifests::Kustomize::Apply };
                    return local::kustomize_run(k, verb, &dir).await.map_err(api_err);
                }
                Some(local::Target::File(p)) => Some(p),
                None => None,
            };
            let text = a.text("text");
            if file.is_none() && text.is_none() {
                return Err("give text or path".into());
            }
            local::kubectl_run(k, verb, file.as_deref(), text.as_deref()).await.map_err(api_err)
        }
        "history" => {
            let kind = a.opt("kind").and_then(|k| history::Kind::parse(&k));
            let limit = a.int("limit").unwrap_or(100).max(1) as usize;
            let lines: Vec<String> = history::entries(kind)
                .into_iter()
                .take(limit)
                .map(|h| {
                    format!(
                        "{}  {:<7} {:<16} {}  [{}] {}",
                        history::local_time(h.at),
                        h.kind.name(),
                        h.verb,
                        h.target,
                        h.result,
                        h.context
                    )
                })
                .collect();
            Ok(if lines.is_empty() { "No history.".into() } else { lines.join("\n") })
        }
        "port_forwards" => {
            let list = srv.forwards.infos();
            if list.is_empty() {
                return Ok("No port-forwards.".into());
            }
            serde_json::to_string_pretty(&list).map_err(e)
        }
        "port_forward" => {
            let kind = if a.req("kind")? == "service" { "Service" } else { "Pod" };
            let ns = ns_one(home, a)?;
            let started = srv
                .forwards
                .start(k, kind, &ns, &a.req("name")?, &a.opt("ports").unwrap_or_default())
                .await
                .map_err(e)?;
            serde_json::to_string_pretty(&started).map_err(e)
        }
        "stop_port_forward" => {
            let id = a.int("id").ok_or("missing argument \"id\"")? as u64;
            srv.forwards.stop(id).map(|what| format!("Stopped {what}")).ok_or_else(|| format!("no port-forward {id}"))
        }
        "http_benchmark" => {
            let id = a.int("id").ok_or("missing argument \"id\"")? as u64;
            let port = srv.forwards.local_port(id).ok_or_else(|| format!("no port-forward {id}"))?;
            let mut words = Vec::new();
            for key in ["requests", "concurrency", "method", "path"] {
                if let Some(v) = a.opt(key) {
                    words.push(format!("{key}={v}"));
                }
            }
            let spec = bench::Spec::parse(port, &words.join(" ")).map_err(e)?;
            spec.check_readonly(srv.readonly()).map_err(e)?;
            let outcome = bench::run(spec.clone()).await;
            Ok(bench::report(&spec, &outcome))
        }
        "list_themes" => {
            let current = config::Config::read(srv.config_path.as_deref())
                .ok()
                .and_then(|c| c.palette().ok().map(|(t, _)| t.name))
                .unwrap_or("terminal");
            Ok(crate::theme::THEMES
                .iter()
                .map(|t| {
                    let mark = if t.name == current { "  (in use)" } else { "" };
                    format!("{}  {}  {}{mark}", t.name, t.kind.label(), t.about)
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "set_theme" => {
            let name = a.req("name")?;
            let th = crate::theme::find(&name)
                .ok_or_else(|| format!("no theme {name:?}; themes: {}", crate::theme::names()))?;
            let path = srv.config_path.as_ref().ok_or("no config file path: set PODLIGHT_CONFIG or HOME")?;
            config::save_theme(path, th.name).map_err(e)?;
            Ok(format!(
                "Theme {} saved to {}. The web UI shows it on its next load, the terminal UI from its next start.",
                th.name,
                path.display()
            ))
        }
        "list_plugins" => {
            let cfg = config::Config::read(srv.config_path.as_deref()).map_err(e)?;
            if cfg.plugins.is_empty() {
                return Ok("No plugins in the config file.".into());
            }
            let resources = srv.resources.read().await;
            let runs_here = |p: &config::Plugin| {
                let known = |s: &String| s == "all" || s == "containers" || resources.iter().any(|r| r.matches(s));
                !p.needs_row() || p.scopes.iter().any(known)
            };
            Ok(cfg
                .plugins
                .iter()
                .map(|p| {
                    format!(
                        "{}  scopes={}  command={} {}{}{}",
                        p.name,
                        p.scopes.join(","),
                        p.command,
                        p.args.join(" "),
                        if p.dangerous { "  (dangerous)" } else { "" },
                        if runs_here(p) { "" } else { "  (terminal UI only)" }
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "run_plugin" => {
            let cfg = config::Config::read(srv.config_path.as_deref()).map_err(e)?;
            let opt = |k: &str| a.opt(k).unwrap_or_default();
            // A namespace only for an object that is in one, as for the other tools.
            let cluster_wide = match opt("object").as_str() {
                "" => true,
                _ => resource(srv, &opt("resource")).await.is_ok_and(|r| !r.namespaced),
            };
            let body = settings::PluginBody {
                name: a.req("name")?,
                res: opt("resource"),
                ns: if cluster_wide { String::new() } else { ns_one(home, a)? },
                object: opt("object"),
                container: opt("container"),
                ..Default::default()
            };
            let resources = srv.resources.read().await.clone();
            let (p, cmd) = settings::plugin_command(&cfg, &body, k, &resources).await.map_err(api_err)?;
            if p.dangerous && srv.readonly() {
                return Err(format!("{} is marked dangerous: refused in read-only mode", p.name));
            }
            let out = settings::run_plugin(&p, &cmd, &k.context).await.map_err(api_err)?;
            let text = [out["stdout"].as_str().unwrap_or(""), out["stderr"].as_str().unwrap_or("")]
                .iter()
                .filter(|s| !s.trim().is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            let status = if out["ok"] == true { "ok".to_string() } else { format!("exit {}", out["status"]) };
            Ok(format!("$ {}\n{status}\n{text}", out["command"].as_str().unwrap_or("")))
        }
        // ----- writes, through the web UI's action code -----
        "delete" | "scale" | "restart" | "rollback" | "set_image" | "set_resources" | "force_finalize"
        | "replace_object" => {
            let (res, ns, obj) = target(srv, home, a).await?;
            let verb = match name {
                "set_image" => "image",
                "set_resources" => "resources",
                "force_finalize" => "finalize",
                "replace_object" => "apply",
                v => v,
            };
            let text = match verb {
                "image" => {
                    let m =
                        a.0.get("images")
                            .and_then(Value::as_object)
                            .ok_or("images must map container names to images")?;
                    Some(
                        m.iter()
                            .map(|(c, i)| format!("{c}={}", i.as_str().unwrap_or_default()))
                            .collect::<Vec<_>>()
                            .join(", "),
                    )
                }
                "resources" => Some(a.req("resources")?),
                "apply" => Some(a.text("yaml").ok_or("missing argument \"yaml\"")?),
                _ => None,
            };
            let body = act::ActionBody {
                verb: verb.into(),
                res: res.kubectl_name(),
                ns: ns.clone(),
                name: obj,
                replicas: a.int("replicas"),
                text,
                hours: None,
                version: None,
            };
            action(k, &res, &body).await
        }
        "edit_data" => {
            let secret = match a.req("kind")?.to_ascii_lowercase().as_str() {
                "configmap" | "configmaps" | "cm" => false,
                "secret" | "secrets" => true,
                other => return Err(format!("kind must be configmap or secret, not {other:?}")),
            };
            let ns = ns_one(home, a)?;
            let name = a.req("name")?;
            let set = match a.0.get("set") {
                Some(Value::Object(m)) => Value::Object(m.clone()).to_string(),
                _ => a.text("set").unwrap_or_default(),
            };
            // Parsed on a blocking thread, so a slow text does not hold an async worker.
            let set = tokio::task::spawn_blocking(move || crate::data::parse(&set))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("set: {e:#}"))?;
            let remove: Vec<String> = a
                .opt("remove")
                .unwrap_or_default()
                .split(',')
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .collect();
            if set.is_empty() && remove.is_empty() {
                return Err("nothing to do: give set, remove or both".into());
            }
            let d = crate::data::load(k, secret, &ns, &name).await.map_err(e)?;
            let mut new = d.text.clone();
            for key in &remove {
                if set.contains_key(key) {
                    return Err(format!("{key} is both set and removed"));
                }
                if d.binary.contains_key(key) {
                    return Err(format!("{key} holds binary data and cannot be removed here"));
                }
                if new.remove(key).is_none() {
                    return Err(format!("{} {ns}/{name} has no key {key:?}", d.kind()));
                }
            }
            new.extend(set);
            let res = resource(srv, if secret { "secrets" } else { "configmaps" }).await?;
            let managed = gitops::managed_note(k, &res, &[(Some(ns), name)]).await;
            crate::data::apply(k, &d, &new).await.map(|out| with_note(out, managed)).map_err(e)
        }
        "kill_pod" => {
            let res = resource(srv, "pods").await?;
            let body = act::ActionBody {
                verb: "kill".into(),
                res: res.kubectl_name(),
                ns: Some(ns_one(home, a)?),
                name: a.req("name")?,
                ..Default::default()
            };
            action(k, &res, &body).await
        }
        "gitops_action" => {
            let kind = a.req("kind")?;
            let kind = gitops::Kind::parse(&kind)
                .ok_or_else(|| format!("kind must be application, kustomization or helmrelease, not {kind:?}"))?;
            let verb = a.req("action")?;
            let verb = gitops::Verb::parse(&verb)
                .ok_or_else(|| format!("action must be sync, refresh, suspend or resume, not {verb:?}"))?;
            gitops::act(k, kind, &ns_one(home, a)?, &a.req("name")?, verb).await.map_err(e)
        }
        "node" => {
            let res = resource(srv, "nodes").await?;
            let body = act::ActionBody {
                verb: a.req("action")?,
                res: "nodes".into(),
                name: a.req("name")?,
                ..Default::default()
            };
            action(k, &res, &body).await
        }
        "cronjob" => {
            let res = resource(srv, "cronjobs").await?;
            let body = act::ActionBody {
                verb: a.req("action")?,
                res: res.kubectl_name(),
                ns: Some(ns_one(home, a)?),
                name: a.req("name")?,
                ..Default::default()
            };
            action(k, &res, &body).await
        }
        "serviceaccount_kubeconfig" => {
            let res = resource(srv, "serviceaccounts").await?;
            let body = act::ActionBody {
                verb: "kubeconfig".into(),
                res: res.kubectl_name(),
                ns: Some(ns_one(home, a)?),
                name: a.req("name")?,
                hours: Some(a.int("hours").unwrap_or(1)),
                ..Default::default()
            };
            let out = act::run(k, &res, &body).await.map_err(api_err)?;
            Ok(format!("{}\n\n{}", out["message"].as_str().unwrap_or(""), out["yaml"].as_str().unwrap_or("")))
        }
        "helm_charts" => {
            let term = a.opt("term").unwrap_or_default();
            let charts = helm::search(k, &term, false).await.map_err(e)?;
            if charts.is_empty() {
                let repos = helm::repos(k).await.map_err(e)?;
                return Ok(if repos.is_empty() {
                    "No repositories: add one with helm_repo_add".into()
                } else {
                    format!("No chart matches {term:?} (the repository index may be old: helm repo update)")
                });
            }
            Ok(table_text(&helm::charts_table(charts), DEFAULT_ROWS))
        }
        "helm_repos" => {
            let repos = helm::repos(k).await.map_err(e)?;
            if repos.is_empty() {
                return Ok("No repositories".into());
            }
            Ok(table_text(&helm::repos_table(repos), DEFAULT_ROWS))
        }
        "helm_repo_add" => {
            let (repo, url) = (a.req("name")?, a.req("url")?);
            helm::repo_add(k, &repo, &url).await.map_err(e)?;
            Ok(format!("Added repository {repo}"))
        }
        "helm_install" | "helm_upgrade" => {
            let ns = ns_one(home, a)?;
            let release = a.req("name")?;
            // Values keep their indentation: not trimmed like other arguments.
            // Blank counts as omitted, as for every other argument.
            let values = a.text("values");
            let change = if name == "helm_install" {
                helm::Change {
                    install: true,
                    ns,
                    name: release,
                    chart: a.req("chart")?,
                    version: a.opt("version").unwrap_or_default(),
                    values: values.unwrap_or_default(),
                }
            } else {
                let rel = helm::releases(k, Some(&ns))
                    .await
                    .map_err(e)?
                    .into_iter()
                    .find(|r| r.name == release)
                    .ok_or_else(|| format!("no release {release:?} in {ns}"))?;
                if helm::busy(&rel.status) {
                    return Err(format!("{release} has an operation in progress ({})", rel.status));
                }
                let chart = match a.opt("chart") {
                    Some(c) => c,
                    None => match helm::find_chart(k, &rel.chart).await.map_err(e)?.as_slice() {
                        [one] => one.clone(),
                        [] => return Err(format!("chart {} is in no added repository: give chart", rel.chart)),
                        many => {
                            return Err(format!(
                                "chart {} is in several repositories ({}): give chart",
                                rel.chart,
                                many.join(", ")
                            ));
                        }
                    },
                };
                helm::Change {
                    install: false,
                    ns,
                    name: release,
                    chart,
                    version: a.opt("version").unwrap_or(rel.chart_version.clone()),
                    values: values.unwrap_or_else(|| rel.values_yaml()),
                }
            };
            let managed = if change.install { None } else { gitops::release_note(k, &change.ns, &change.name).await };
            change.run(k).await.map(|out| with_note(out, managed)).map_err(e)
        }
        "helm_rollback" | "helm_uninstall" => {
            let ns = ns_one(home, a)?;
            let release = a.req("name")?;
            if !helm::valid_release_name(&release) {
                return Err(format!("{release:?} is not a Helm release name"));
            }
            let mut argv = if name == "helm_rollback" {
                vec!["rollback".to_string(), "-n".into(), ns.clone(), "--".into(), release.clone()]
            } else {
                vec!["uninstall".to_string(), "-n".into(), ns.clone(), "--".into(), release.clone()]
            };
            if name == "helm_rollback"
                && let Some(r) = a.int("revision")
            {
                argv.push(r.to_string());
            }
            let managed = gitops::release_note(k, &ns, &release).await;
            let out = helm::cli(k, &argv).await.map_err(e)?;
            let out = if out.trim().is_empty() { format!("{name} {release}: done") } else { out };
            Ok(with_note(out, managed))
        }
        "exec" => {
            let ns = ns_one(home, a)?;
            let pod = a.req("pod")?;
            let command: Vec<String> =
                a.0.get("command")
                    .and_then(Value::as_array)
                    .map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    .filter(|v: &Vec<String>| !v.is_empty())
                    .ok_or("command must be a non-empty array of strings")?;
            let secs = a.int("timeout_seconds").unwrap_or(60).clamp(1, 600) as u64;
            exec(k, &ns, &pod, a.opt("container"), &command, Duration::from_secs(secs)).await
        }
        "read_pod_file" | "write_pod_file" => {
            let f = files::FileQuery {
                ns: ns_one(home, a)?,
                pod: a.req("pod")?,
                container: a.opt("container"),
                path: a.req("path")?,
            };
            f.check().map_err(api_err)?;
            if name == "read_pod_file" {
                let out = files::read_file(k, &f).await;
                files::record(
                    k,
                    &f,
                    false,
                    out.as_ref().map(|_| "ok".to_string()).unwrap_or_else(|err| err.to_string()).as_str(),
                );
                let bytes = out.map_err(e)?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            } else {
                let content = a.0.get("content").and_then(Value::as_str).ok_or("missing argument \"content\"")?;
                let out = files::write_file(k, &f, content.as_bytes()).await;
                files::record(
                    k,
                    &f,
                    true,
                    out.as_ref().map(|_| "ok".to_string()).unwrap_or_else(|err| err.to_string()).as_str(),
                );
                out.map_err(e)?;
                Ok(format!("Wrote {} bytes to {}", content.len(), f.path))
            }
        }
        other => Err(format!("unknown tool {other:?}")),
    }
}

/// An answer, and who manages the object changed when a GitOps tool does.
fn with_note(out: String, managed: Option<String>) -> String {
    match managed {
        Some(note) => format!("{}\n{note}", out.trim_end()),
        None => out,
    }
}

/// Ends with who manages the object, when a GitOps tool does: it may undo this.
async fn action(k: &Kube, res: &Resource, body: &act::ActionBody) -> Out {
    // Before the change: a deleted object cannot be asked.
    let ns = body.ns.clone().filter(|n| !n.is_empty() && res.namespaced);
    let ns_of = ns.clone();
    let managed = match &ns {
        Some(ns) if body.verb == "rollback" && res.kind == "ReplicaSet" => {
            gitops::rollback_note(k, res, ns, &body.name).await
        }
        _ => gitops::managed_note(k, res, &[(ns, body.name.clone())]).await,
    };
    let scaler = match &ns_of {
        Some(ns) if body.verb == "scale" => crate::autoscale::scale_note(k, &res.kind, ns, &body.name).await,
        _ => None,
    };
    let managed = match (scaler, managed) {
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (a, b) => a.or(b),
    };
    let out = act::run(k, res, body).await.map_err(api_err)?;
    let msg = with_note(out["message"].as_str().unwrap_or("done").to_string(), managed);
    Ok(if out["warn"] == true { format!("warning: {msg}") } else { msg })
}

/// Run `command` in a container without a terminal; stdout, then stderr, and the exit status.
async fn exec(k: &Kube, ns: &str, pod: &str, container: Option<String>, command: &[String], limit: Duration) -> Out {
    let api: Api<Pod> = Api::namespaced(k.stream.clone(), ns);
    let container = match container {
        Some(c) => Some(c),
        None => k.default_container(ns, pod).await.map_err(e)?,
    };
    let params = AttachParams {
        container: container.clone(),
        stdin: false,
        stdout: true,
        stderr: true,
        tty: false,
        ..Default::default()
    };
    let line = command.iter().map(|w| crate::explain::q(w)).collect::<Vec<_>>().join(" ");
    let detail = format!(
        "kubectl --context {} exec -n {ns} {pod}{} -- {line}",
        k.context,
        container.as_deref().map(|c| format!(" -c {c}")).unwrap_or_default()
    );
    let run = async {
        let mut proc = api.exec(pod, command, &params).await.map_err(k8s::short_error)?;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut so = proc.stdout().ok_or("no output stream")?;
        let mut se = proc.stderr().ok_or("no error stream")?;
        // At most OUTPUT_LIMIT of each stream: once one fills, stop reading
        // both and close the session (dropping it ends the command), so a
        // command that prints gigabytes cannot grow podlight's memory.
        let cap = k8s::OUTPUT_LIMIT as u64;
        let mut cut = false;
        {
            let (mut so, mut se) = ((&mut so).take(cap), (&mut se).take(cap));
            let a = so.read_to_end(&mut out);
            let b = se.read_to_end(&mut err);
            tokio::pin!(a, b);
            let (mut a_done, mut b_done) = (false, false);
            while !(a_done && b_done) && !cut {
                tokio::select! {
                    r = &mut a, if !a_done => { a_done = true; cut |= r.unwrap_or(0) as u64 >= cap; }
                    r = &mut b, if !b_done => { b_done = true; cut |= r.unwrap_or(0) as u64 >= cap; }
                }
            }
        }
        if cut {
            proc.abort();
            return Ok::<_, String>((out, err, None, true));
        }
        let status = match proc.take_status() {
            Some(s) => s.await,
            None => None,
        };
        let _ = proc.join().await;
        Ok::<_, String>((out, err, status, false))
    };
    let (out, err, status, cut) = match tokio::time::timeout(limit, run).await {
        Ok(r) => r?,
        Err(_) => {
            history::add(&k.context, history::Kind::Write, "exec", &format!("pods {ns}/{pod}"), &detail, "timed out");
            return Err(format!("the command ran longer than {}s", limit.as_secs()));
        }
    };
    let ok = status.as_ref().is_none_or(|s| s.status.as_deref() == Some("Success"));
    let code = status
        .as_ref()
        .and_then(|s| s.details.as_ref())
        .and_then(|d| d.causes.as_ref())
        .and_then(|c| c.iter().find(|c| c.reason.as_deref() == Some("ExitCode")))
        .and_then(|c| c.message.clone());
    let result = if cut {
        "output cut".to_string()
    } else if ok {
        "ok".to_string()
    } else {
        format!("exit {}", code.clone().unwrap_or_else(|| "?".into()))
    };
    history::add(&k.context, history::Kind::Write, "exec", &format!("pods {ns}/{pod}"), &detail, &result);
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        text.push_str(&format!("\n--- stderr ---\n{}", String::from_utf8_lossy(&err)));
    }
    if cut {
        text.push_str(&format!("\n[output cut at {} MiB; the command was stopped]", k8s::OUTPUT_LIMIT >> 20));
    }
    if !ok {
        let msg = status.and_then(|s| s.message).unwrap_or_default();
        return Err(format!("exit {}: {msg}\n{text}", code.unwrap_or_else(|| "?".into())));
    }
    Ok(text)
}

#[cfg(test)]
pub async fn namespace_of(srv: &Srv, args: &Value) -> Result<String, String> {
    ns_one(&connection(srv).await.1, &Args(args.as_object().unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::k8s::{Column, Row};

    #[test]
    fn yaml_text_is_not_trimmed() {
        let args = json!({ "set": "run.conf: |\n  a=1\n  b=2\n", "none": " \n" });
        let a = Args(args.as_object().unwrap());
        let set = crate::data::parse(&a.text("set").unwrap()).unwrap();
        assert_eq!(set["run.conf"], "a=1\nb=2\n", "the last line break stays");
        assert!(a.text("none").is_none() && a.text("missing").is_none());
    }

    #[test]
    fn cost_samples_only_when_told() {
        assert_eq!(cost_window(None), None);
        assert_eq!(cost_window(Some(0)), None);
        assert_eq!(cost_window(Some(-5)), None);
        assert_eq!(cost_window(Some(3)), Some(Duration::from_secs(10)), "two readings at least");
        assert_eq!(cost_window(Some(20)), Some(Duration::from_secs(20)));
        assert_eq!(cost_window(Some(9999)), Some(Duration::from_secs(30)));
        let m = json!({"a": 30.0, "b": 2.5, "c": "7"});
        let a = Args(m.as_object().unwrap());
        assert_eq!((a.int("a"), a.int("b"), a.int("c")), (Some(30), None, Some(7)));
    }

    #[test]
    fn tools_are_well_formed() {
        let tools = all();
        let mut names: Vec<&str> = tools.iter().map(|t| t.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), tools.len(), "unique names");
        for t in &tools {
            for r in t.required {
                assert!(t.props.get(r).is_some(), "{}: required {r} is a property", t.name);
            }
        }
    }

    #[test]
    fn config_patterns_turn_tools_off() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let every = enabled(&[], &[]);
        assert_eq!(every.len(), all().len());
        let reads = enabled(&s(&["read"]), &[]);
        assert!(reads.contains("logs") && !reads.contains("delete"));
        let some = enabled(&s(&["list_resources", "helm_*"]), &s(&["helm_uninstall"]));
        assert!(some.contains("list_resources") && some.contains("helm_get") && some.contains("helm_rollback"));
        assert!(!some.contains("helm_uninstall") && !some.contains("logs"));
        let no_writes = enabled(&[], &s(&["write"]));
        assert!(no_writes.contains("describe") && !no_writes.contains("exec"));
        assert!(check_patterns(&s(&["logs", "helm_*", "read", "write"])).is_ok());
        assert!(check_patterns(&s(&["log"])).is_err());
        assert!(check_patterns(&s(&["nope*"])).is_err());
    }

    #[test]
    fn tables_read_like_kubectl() {
        let col = |n: &str| Column { name: n.into(), priority: 0 };
        let t = TableData {
            columns: vec![col("NAME"), col("STATUS")],
            rows: vec![
                Row {
                    name: "a".into(),
                    namespace: Some("x".into()),
                    cells: vec!["a".into(), "Running".into()],
                    ..Default::default()
                },
                Row {
                    name: "bbb".into(),
                    namespace: Some("y".into()),
                    cells: vec!["bbb".into(), "Pending".into()],
                    ..Default::default()
                },
            ],
        };
        assert_eq!(
            table_text(&t, 10),
            "NAMESPACE   NAME   STATUS\nx           a      Running\ny           bbb    Pending"
        );
        assert!(table_text(&t, 1).ends_with("… 1 more rows (raise limit, or filter with a selector)"));
        assert_eq!(table_text(&TableData { columns: vec![col("NAME")], rows: vec![] }, 5), "No resources found.");
    }
}
