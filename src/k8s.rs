//! Thin layer over kube-rs: connection, discovery, and generic resource access.
//!
//! Listing uses the API server's `Table` representation (the same one kubectl
//! uses), so every resource type — including CRDs — gets sensible columns
//! without per-type code.

use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Utc};
use futures::{AsyncBufReadExt, StreamExt, future::join_all};
use k8s_openapi::{
    api::core::v1::{Pod, Service},
    apimachinery::pkg::util::intstr::IntOrString,
};
use kube::{
    Api, Client, Config,
    api::{ListParams, LogParams},
    config::{KubeConfigOptions, Kubeconfig},
};
use serde_json::Value;

/// A listable API resource discovered from the cluster.
#[derive(Clone, Debug)]
pub struct Resource {
    pub plural: String,
    pub singular: String,
    pub kind: String,
    pub group: String,
    pub version: String,
    pub namespaced: bool,
    pub short_names: Vec<String>,
    pub verbs: Vec<String>,
}

impl Resource {
    fn new(plural: &str, kind: &str, group: &str, version: &str, namespaced: bool, short: &[&str]) -> Self {
        Self {
            plural: plural.into(),
            singular: kind.to_lowercase(),
            kind: kind.into(),
            group: group.into(),
            version: version.into(),
            namespaced,
            short_names: short.iter().map(|s| s.to_string()).collect(),
            verbs: ["get", "list", "delete", "update"].iter().map(|s| s.to_string()).collect(),
        }
    }

    pub fn base_path(&self, ns: Option<&str>) -> String {
        let prefix = if self.group.is_empty() {
            format!("/api/{}", self.version)
        } else {
            format!("/apis/{}/{}", self.group, self.version)
        };
        match ns {
            Some(ns) if self.namespaced => format!("{prefix}/namespaces/{ns}/{}", self.plural),
            _ => format!("{prefix}/{}", self.plural),
        }
    }

    pub fn object_path(&self, ns: Option<&str>, name: &str) -> String {
        format!("{}/{}", self.base_path(ns), name)
    }

    /// Name as kubectl understands it, e.g. `deployments.apps`.
    pub fn kubectl_name(&self) -> String {
        if self.group.is_empty() {
            self.plural.clone()
        } else {
            format!("{}.{}", self.plural, self.group)
        }
    }

    pub fn matches(&self, q: &str) -> bool {
        let q = q.to_lowercase();
        self.plural == q
            || self.singular == q
            || self.kind.to_lowercase() == q
            || self.short_names.contains(&q)
            || self.kubectl_name() == q
    }

    pub fn can(&self, verb: &str) -> bool {
        self.verbs.iter().any(|v| v == verb)
    }
}

/// Fallback resource list used when discovery fails.
pub fn builtin_resources() -> Vec<Resource> {
    vec![
        Resource::new("pods", "Pod", "", "v1", true, &["po"]),
        Resource::new("services", "Service", "", "v1", true, &["svc"]),
        Resource::new("configmaps", "ConfigMap", "", "v1", true, &["cm"]),
        Resource::new("secrets", "Secret", "", "v1", true, &[]),
        Resource::new("namespaces", "Namespace", "", "v1", false, &["ns"]),
        Resource::new("nodes", "Node", "", "v1", false, &["no"]),
        Resource::new("events", "Event", "", "v1", true, &["ev"]),
        Resource::new("persistentvolumeclaims", "PersistentVolumeClaim", "", "v1", true, &["pvc"]),
        Resource::new("persistentvolumes", "PersistentVolume", "", "v1", false, &["pv"]),
        Resource::new("serviceaccounts", "ServiceAccount", "", "v1", true, &["sa"]),
        Resource::new("deployments", "Deployment", "apps", "v1", true, &["deploy"]),
        Resource::new("statefulsets", "StatefulSet", "apps", "v1", true, &["sts"]),
        Resource::new("daemonsets", "DaemonSet", "apps", "v1", true, &["ds"]),
        Resource::new("replicasets", "ReplicaSet", "apps", "v1", true, &["rs"]),
        Resource::new("jobs", "Job", "batch", "v1", true, &[]),
        Resource::new("cronjobs", "CronJob", "batch", "v1", true, &["cj"]),
        Resource::new("ingresses", "Ingress", "networking.k8s.io", "v1", true, &["ing"]),
    ]
}

#[derive(Clone, Debug)]
pub struct ContextInfo {
    pub name: String,
    pub cluster: String,
    pub user: String,
    pub namespace: String,
}

/// A connection to one kubeconfig context.
#[derive(Clone)]
pub struct Kube {
    pub client: Client,
    pub context: String,
    pub cluster: String,
    pub user: String,
    pub default_ns: String,
    kubeconfig: Arc<Kubeconfig>,
}

impl Kube {
    pub async fn connect(context: Option<String>) -> Result<Self> {
        let kc = Kubeconfig::read().context("reading kubeconfig")?;
        let ctx = context
            .or_else(|| kc.current_context.clone())
            .ok_or_else(|| anyhow!("kubeconfig has no current-context; pass --context"))?;
        let named = kc
            .contexts
            .iter()
            .find(|c| c.name == ctx)
            .ok_or_else(|| anyhow!("context {ctx:?} not found in kubeconfig"))?;
        let (cluster, user) = named
            .context
            .as_ref()
            .map(|c| (c.cluster.clone(), c.user.clone().unwrap_or_default()))
            .unwrap_or_default();
        let opts = KubeConfigOptions { context: Some(ctx.clone()), ..Default::default() };
        let config = Config::from_custom_kubeconfig(kc.clone(), &opts)
            .await
            .with_context(|| format!("loading context {ctx}"))?;
        let default_ns = config.default_namespace.clone();
        let client = Client::try_from(config)?;
        Ok(Self { client, context: ctx, cluster, user, default_ns, kubeconfig: Arc::new(kc) })
    }

    pub fn contexts(&self) -> Vec<ContextInfo> {
        self.kubeconfig
            .contexts
            .iter()
            .map(|c| {
                let ctx = c.context.as_ref();
                ContextInfo {
                    name: c.name.clone(),
                    cluster: ctx.map(|c| c.cluster.clone()).unwrap_or_default(),
                    user: ctx.and_then(|c| c.user.clone()).unwrap_or_default(),
                    namespace: ctx.and_then(|c| c.namespace.clone()).unwrap_or_default(),
                }
            })
            .collect()
    }

    pub async fn server_version(&self) -> Result<String> {
        Ok(self.client.apiserver_version().await?.git_version)
    }

    /// Discover all listable resources: core group first, then every group's preferred version.
    pub async fn discover(&self) -> Result<Vec<Resource>> {
        let mut out = Vec::new();
        let core = self.client.list_core_api_resources("v1").await?;
        push_resources(&mut out, "", "v1", core.resources);

        let groups = self.client.list_api_groups().await?;
        let futs = groups.groups.iter().filter_map(|g| {
            let pv = g.preferred_version.as_ref().or(g.versions.first())?;
            let gv = pv.group_version.clone();
            let (group, version) = (g.name.clone(), pv.version.clone());
            let client = self.client.clone();
            Some(async move { (group, version, client.list_api_group_resources(&gv).await) })
        });
        for (group, version, res) in join_all(futs).await {
            // Aggregated APIs may be down; skip them rather than fail discovery.
            if let Ok(list) = res {
                push_resources(&mut out, &group, &version, list.resources);
            }
        }
        Ok(out)
    }

    async fn get_text(&self, path: &str, accept: &str) -> Result<String> {
        let req = http::Request::get(path)
            .header(http::header::ACCEPT, accept)
            .body(Vec::new())?;
        Ok(self.client.request_text(req).await?)
    }

    pub async fn list_table(&self, q: &ListQuery) -> Result<TableData> {
        let mut path = q.resource.base_path(q.namespace.as_deref());
        let mut params = Vec::new();
        if let Some(l) = &q.label_selector {
            params.push(format!("labelSelector={}", encode(l)));
        }
        if let Some(f) = &q.field_selector {
            params.push(format!("fieldSelector={}", encode(f)));
        }
        if !params.is_empty() {
            path = format!("{path}?{}", params.join("&"));
        }
        let accept = "application/json;as=Table;v=v1;g=meta.k8s.io,application/json";
        let body: Value = serde_json::from_str(&self.get_text(&path, accept).await?)?;
        let mut table = if body["kind"] == "Table" { parse_table(&body) } else { parse_list(&body) };
        // Show the namespace column when listing across namespaces.
        if q.resource.namespaced && q.namespace.is_none() {
            table.columns.insert(0, Column { name: "NAMESPACE".into(), priority: 0 });
            for r in &mut table.rows {
                r.cells.insert(0, r.namespace.clone().unwrap_or_default());
            }
        }
        Ok(table)
    }

    pub async fn get_json(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<Value> {
        let text = self.get_text(&res.object_path(ns, name), "application/json").await?;
        Ok(serde_json::from_str(&text)?)
    }

    pub async fn get_yaml(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<String> {
        let mut v = self.get_json(res, ns, name).await?;
        if let Some(meta) = v.get_mut("metadata").and_then(Value::as_object_mut) {
            meta.remove("managedFields");
        }
        Ok(serde_yaml::to_string(&v)?)
    }

    pub async fn delete(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<()> {
        let body = serde_json::json!({
            "kind": "DeleteOptions", "apiVersion": "v1", "propagationPolicy": "Background"
        });
        let req = http::Request::delete(res.object_path(ns, name))
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body)?)?;
        self.client.request_text(req).await?;
        Ok(())
    }

    /// Set replicas through the `/scale` subresource.
    pub async fn scale(&self, res: &Resource, ns: Option<&str>, name: &str, replicas: i64) -> Result<()> {
        let body = serde_json::json!({ "spec": { "replicas": replicas } });
        let req = http::Request::patch(format!("{}/scale", res.object_path(ns, name)))
            .header(http::header::CONTENT_TYPE, "application/merge-patch+json")
            .body(serde_json::to_vec(&body)?)?;
        self.client.request_text(req).await?;
        Ok(())
    }

    /// Resolve a port-forward target to a pod and its default remote port.
    ///
    /// For a service this picks a running pod behind it and maps the service's
    /// first port to the pod's target port (resolving named ports).
    pub async fn resolve_forward(
        &self,
        kind: &str,
        ns: &str,
        name: &str,
        container: Option<&str>,
    ) -> Result<(String, Option<u16>)> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), ns);
        if kind != "Service" {
            let pod = pods.get(name).await?;
            let containers = pod.spec.map(|s| s.containers).unwrap_or_default();
            let c = match container {
                Some(n) => containers.iter().find(|c| c.name == n),
                None => containers.iter().find(|c| c.ports.as_ref().is_some_and(|p| !p.is_empty())),
            };
            let port = c
                .and_then(|c| c.ports.as_ref())
                .and_then(|p| p.first())
                .map(|p| p.container_port as u16);
            return Ok((name.to_string(), port));
        }

        let svc = Api::<Service>::namespaced(self.client.clone(), ns).get(name).await?;
        let spec = svc.spec.ok_or_else(|| anyhow!("service {name} has no spec"))?;
        let selector = spec
            .selector
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("service {name} has no selector"))?;
        let labels = selector.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
        let list = pods.list(&ListParams::default().labels(&labels)).await?;
        let pod = list
            .items
            .into_iter()
            .find(|p| p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running"))
            .ok_or_else(|| anyhow!("no running pod behind service {name}"))?;
        let pod_name = pod.metadata.name.clone().unwrap_or_default();
        let port = spec.ports.unwrap_or_default().into_iter().next().and_then(|p| match p.target_port {
            Some(IntOrString::Int(n)) => Some(n as u16),
            Some(IntOrString::String(named)) => pod
                .spec
                .iter()
                .flat_map(|s| &s.containers)
                .flat_map(|c| c.ports.iter().flatten())
                .find(|cp| cp.name.as_deref() == Some(named.as_str()))
                .map(|cp| cp.container_port as u16),
            None => Some(p.port as u16),
        });
        Ok((pod_name, port))
    }

    /// Listen on 127.0.0.1:`local` and forward each connection to `pod`:`remote`.
    ///
    /// Binding happens immediately so errors surface to the caller; aborting the
    /// returned task closes the listener and every open connection.
    pub fn start_forward(
        &self,
        ns: &str,
        pod: &str,
        local: u16,
        remote: u16,
        on_error: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<tokio::task::JoinHandle<()>> {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", local))
            .with_context(|| format!("binding 127.0.0.1:{local}"))?;
        std_listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(std_listener)?;
        let api: Api<Pod> = Api::namespaced(self.client.clone(), ns);
        let pod = pod.to_string();
        let on_error = Arc::new(on_error);
        Ok(tokio::spawn(async move {
            // Dropping the JoinSet (when this task is aborted) aborts all connections.
            let mut conns = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((mut sock, _)) = accepted else { continue };
                        let (api, pod, on_error) = (api.clone(), pod.clone(), on_error.clone());
                        conns.spawn(async move {
                            let res: Result<()> = async {
                                let mut pf = api.portforward(&pod, &[remote]).await?;
                                let mut upstream = pf
                                    .take_stream(remote)
                                    .ok_or_else(|| anyhow!("no stream for port {remote}"))?;
                                tokio::io::copy_bidirectional(&mut sock, &mut upstream).await.ok();
                                drop(upstream);
                                pf.join().await?;
                                Ok(())
                            }
                            .await;
                            if let Err(e) = res {
                                on_error(format!("port-forward {pod}:{remote}: {e}"));
                            }
                        });
                    }
                    Some(_) = conns.join_next(), if !conns.is_empty() => {}
                }
            }
        }))
    }

    /// `kubectl describe` has no API equivalent, so shell out to it.
    pub async fn describe(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<String> {
        let mut cmd = tokio::process::Command::new("kubectl");
        cmd.args(["--context", &self.context, "describe", &res.kubectl_name(), name]);
        if let (Some(ns), true) = (ns, res.namespaced) {
            cmd.args(["-n", ns]);
        }
        let out = cmd.output().await.context("running kubectl (is it on PATH?)")?;
        if !out.status.success() {
            return Err(anyhow!("{}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Stream a container's logs, calling `on_lines` with batches of lines.
    pub async fn stream_logs(
        &self,
        ns: &str,
        pod: &str,
        container: Option<String>,
        previous: bool,
        mut on_lines: impl FnMut(Vec<String>) -> bool,
    ) -> Result<()> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), ns);
        let lp = LogParams {
            container,
            follow: !previous,
            previous,
            tail_lines: Some(500),
            ..Default::default()
        };
        let mut lines = api.log_stream(pod, &lp).await?.lines().ready_chunks(256);
        while let Some(batch) = lines.next().await {
            let batch = batch.into_iter().collect::<Result<Vec<_>, _>>()?;
            if !on_lines(batch) {
                break;
            }
        }
        Ok(())
    }

    /// Container to use when none is given: the kubectl default-container annotation, else the first.
    pub async fn default_container(&self, ns: &str, pod: &str) -> Result<Option<String>> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), ns);
        let p = api.get(pod).await?;
        let ann = p
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get("kubectl.kubernetes.io/default-container").cloned());
        Ok(ann.or_else(|| p.spec.and_then(|s| s.containers.first().map(|c| c.name.clone()))))
    }

    /// kubectl prefix args for this context, used for interactive commands.
    pub fn kubectl_base(&self) -> Vec<String> {
        vec!["kubectl".into(), "--context".into(), self.context.clone()]
    }
}

fn push_resources(
    out: &mut Vec<Resource>,
    group: &str,
    version: &str,
    list: Vec<k8s_openapi::apimachinery::pkg::apis::meta::v1::APIResource>,
) {
    for r in list {
        if r.name.contains('/') || !r.verbs.iter().any(|v| v == "list") {
            continue; // subresource or not listable
        }
        out.push(Resource {
            singular: if r.singular_name.is_empty() { r.kind.to_lowercase() } else { r.singular_name },
            plural: r.name,
            kind: r.kind,
            group: group.into(),
            version: version.into(),
            namespaced: r.namespaced,
            short_names: r.short_names.unwrap_or_default(),
            verbs: r.verbs,
        });
    }
}

#[derive(Clone, Debug)]
pub struct ListQuery {
    pub resource: Resource,
    pub namespace: Option<String>,
    pub label_selector: Option<String>,
    pub field_selector: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Column {
    pub name: String,
    pub priority: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Row {
    pub name: String,
    pub namespace: Option<String>,
    pub created: Option<DateTime<Utc>>,
    pub cells: Vec<String>,
    /// Live usage from metrics-server (millicores, bytes), for sorting.
    pub cpu: Option<f64>,
    pub mem: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct TableData {
    pub columns: Vec<Column>,
    pub rows: Vec<Row>,
}

fn meta_of(obj: &Value) -> (String, Option<String>, Option<DateTime<Utc>>) {
    let m = &obj["metadata"];
    (
        m["name"].as_str().unwrap_or_default().to_string(),
        m["namespace"].as_str().map(str::to_string),
        m["creationTimestamp"].as_str().and_then(|s| s.parse().ok()),
    )
}

fn parse_table(v: &Value) -> TableData {
    let columns = v["columnDefinitions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Column {
            name: c["name"].as_str().unwrap_or_default().to_uppercase(),
            priority: c["priority"].as_i64().unwrap_or(0),
        })
        .collect();
    let rows = v["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let (name, namespace, created) = meta_of(&r["object"]);
            let cells = r["cells"].as_array().into_iter().flatten().map(cell_to_string).collect();
            Row { name, namespace, created, cells, ..Default::default() }
        })
        .collect();
    TableData { columns, rows }
}

/// Fallback for servers that ignore the Table accept header.
fn parse_list(v: &Value) -> TableData {
    let columns = vec![
        Column { name: "NAME".into(), priority: 0 },
        Column { name: "AGE".into(), priority: 0 },
    ];
    let rows = v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|o| {
            let (name, namespace, created) = meta_of(o);
            let age = created.map(age_string).unwrap_or_default();
            Row { cells: vec![name.clone(), age], name, namespace, created, ..Default::default() }
        })
        .collect();
    TableData { columns, rows }
}

fn cell_to_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(cell_to_string).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

pub fn age_string(t: DateTime<Utc>) -> String {
    let s = (Utc::now() - t).num_seconds().max(0);
    match s {
        s if s < 120 => format!("{s}s"),
        s if s < 3600 * 2 => format!("{}m", s / 60),
        s if s < 86400 * 2 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Label selector string (`a=b,c=d`) from a workload's spec.
pub fn selector_of(kind: &str, obj: &Value) -> Option<String> {
    let sel = match kind {
        "Service" | "ReplicationController" => &obj["spec"]["selector"],
        _ => &obj["spec"]["selector"]["matchLabels"],
    };
    let map = sel.as_object()?;
    if map.is_empty() {
        return None;
    }
    Some(
        map.iter()
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// Rows describing a pod's containers (init containers first).
pub fn container_rows(pod: &Value) -> TableData {
    let columns = ["NAME", "TYPE", "IMAGE", "READY", "STATE", "RESTARTS", "PORTS"]
        .iter()
        .map(|n| Column { name: n.to_string(), priority: 0 })
        .collect();
    let statuses = |key: &str| -> Vec<Value> {
        pod["status"][key].as_array().cloned().unwrap_or_default()
    };
    let mut rows = Vec::new();
    for (spec_key, status_key, typ) in [
        ("initContainers", "initContainerStatuses", "init"),
        ("containers", "containerStatuses", "main"),
    ] {
        let st = statuses(status_key);
        for c in pod["spec"][spec_key].as_array().into_iter().flatten() {
            let name = c["name"].as_str().unwrap_or_default().to_string();
            let s = st.iter().find(|s| s["name"] == c["name"]);
            let ready = s.and_then(|s| s["ready"].as_bool()).unwrap_or(false);
            let restarts = s.and_then(|s| s["restartCount"].as_i64()).unwrap_or(0);
            let state = s
                .and_then(|s| s["state"].as_object())
                .and_then(|m| m.iter().next())
                .map(|(k, v)| {
                    let reason = v["reason"].as_str().unwrap_or_default();
                    let k = k[..1].to_uppercase() + &k[1..];
                    if reason.is_empty() { k } else { reason.to_string() }
                })
                .unwrap_or_else(|| "Waiting".into());
            let ports = c["ports"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| {
                    format!(
                        "{}{}/{}",
                        p["name"].as_str().map(|n| format!("{n}:")).unwrap_or_default(),
                        p["containerPort"],
                        p["protocol"].as_str().unwrap_or("TCP")
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            rows.push(Row {
                cells: vec![
                    name.clone(),
                    typ.into(),
                    c["image"].as_str().unwrap_or_default().into(),
                    ready.to_string(),
                    state,
                    restarts.to_string(),
                    ports,
                ],
                name,
                ..Default::default()
            });
        }
    }
    TableData { columns, rows }
}
