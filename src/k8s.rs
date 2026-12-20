//! Thin layer over kube-rs: connection, discovery, and generic resource access.
//!
//! Listing uses the API server's `Table` representation (the same one kubectl
//! uses), so every resource type — including CRDs — gets sensible columns
//! without per-type code.

use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::{AsyncBufReadExt, StreamExt, future::join_all};
use jiff::Timestamp;
use k8s_openapi::{
    api::{
        apps::v1::{Deployment, ReplicaSet},
        batch::v1::{CronJob, Job},
        core::v1::{Container, Node, Pod, PodSpec, Secret, Service},
    },
    apimachinery::pkg::{
        apis::meta::v1::{ObjectMeta, OwnerReference},
        util::intstr::IntOrString,
    },
};
use kube::{
    Api, Client, Config,
    api::{EvictParams, ListParams, LogParams, Patch, PatchParams, PostParams},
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
    pub(crate) fn new(plural: &str, kind: &str, group: &str, version: &str, namespaced: bool, short: &[&str]) -> Self {
        Self {
            plural: plural.into(),
            singular: kind.to_lowercase(),
            kind: kind.into(),
            group: group.into(),
            version: version.into(),
            namespaced,
            short_names: short.iter().map(|s| s.to_string()).collect(),
            verbs: ["get", "list", "watch", "delete", "update"].iter().map(|s| s.to_string()).collect(),
        }
    }

    pub fn base_path(&self, ns: Option<&str>) -> String {
        let prefix = if self.group.is_empty() {
            format!("/api/{}", self.version)
        } else {
            format!("/apis/{}/{}", self.group, self.version)
        };
        match ns {
            Some(ns) if self.namespaced => format!("{prefix}/namespaces/{}/{}", url_escape(ns), self.plural),
            _ => format!("{prefix}/{}", self.plural),
        }
    }

    /// The object's API path. The name is escaped: RBAC objects may be named
    /// with `?` or `#`, which would otherwise end the path, so a request for
    /// `ns-admin?` would reach `ns-admin`.
    pub fn object_path(&self, ns: Option<&str>, name: &str) -> String {
        format!("{}/{}", self.base_path(ns), url_escape(name))
    }

    /// [`Self::object_path`] for a request on one object, refusing a name that
    /// would not name one: an empty name leaves `.../pods/`, which the API
    /// server serves as the collection, so a DELETE there removes every pod
    /// in the namespace. `.` and `..` would move up the path.
    pub fn one_path(&self, ns: Option<&str>, name: &str) -> Result<String> {
        if name.trim().is_empty() || name == "." || name == ".." {
            bail!("{name:?} is not a {} name", self.kind);
        }
        Ok(self.object_path(ns, name))
    }

    /// Name as kubectl understands it, e.g. `deployments.apps`.
    pub fn kubectl_name(&self) -> String {
        if self.group.is_empty() { self.plural.clone() } else { format!("{}.{}", self.plural, self.group) }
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
        Resource::new("roles", "Role", "rbac.authorization.k8s.io", "v1", true, &[]),
        Resource::new("clusterroles", "ClusterRole", "rbac.authorization.k8s.io", "v1", false, &["cr"]),
        Resource::new("rolebindings", "RoleBinding", "rbac.authorization.k8s.io", "v1", true, &["rb"]),
        Resource::new("clusterrolebindings", "ClusterRoleBinding", "rbac.authorization.k8s.io", "v1", false, &["crb"]),
    ]
}

#[derive(Clone, Debug)]
pub struct ContextInfo {
    pub name: String,
    pub cluster: String,
    pub user: String,
    pub namespace: String,
}

/// The most of a child's stdout, and of its stderr, kept by [`output_capped`].
pub const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

/// Like `Command::output`, keeping at most [`OUTPUT_LIMIT`] bytes of each
/// stream: a plugin or diff that prints without end would otherwise grow
/// podlight's memory until it is killed. Past the limit the child is killed
/// and the cut output ends with a note. stdin is closed.
pub async fn output_capped(cmd: &[String]) -> std::io::Result<std::process::Output> {
    output_capped_at(cmd, OUTPUT_LIMIT).await
}

async fn output_capped_at(cmd: &[String], limit: usize) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    use tokio::io::{AsyncRead, AsyncReadExt as _};
    let (program, args) = cmd.split_first().ok_or_else(|| std::io::Error::other("empty command"))?;
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let full = tokio::sync::Notify::new();
    // Read up to the limit, then close the pipe: the child is killed, and
    // anything it started that still writes there gets SIGPIPE instead of
    // blocking or running on (draining it would never end for one that
    // outlives the kill, like `yes` under `sh -c`).
    let read = |r: Option<Box<dyn AsyncRead + Unpin + Send>>| {
        let full = &full;
        async move {
            let mut buf = Vec::new();
            let Some(mut r) = r else { return Ok::<_, std::io::Error>(buf) };
            (&mut r).take(limit as u64).read_to_end(&mut buf).await?;
            if buf.len() >= limit {
                full.notify_one();
                drop(r);
                buf.extend_from_slice(b"\n[output cut]\n");
            }
            Ok(buf)
        }
    };
    let stdout = child.stdout.take().map(|r| Box::new(r) as Box<dyn AsyncRead + Unpin + Send>);
    let stderr = child.stderr.take().map(|r| Box::new(r) as Box<dyn AsyncRead + Unpin + Send>);
    let reads = async { tokio::join!(read(stdout), read(stderr)) };
    tokio::pin!(reads);
    let (out, err) = tokio::select! {
        r = &mut reads => r,
        _ = full.notified() => {
            let _ = child.start_kill();
            reads.await
        }
    };
    let status = child.wait().await?;
    Ok(std::process::Output { status, stdout: out?, stderr: err? })
}

/// How long an ordinary request may go without receiving anything.
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Up to three retries, 100 ms to 1 s apart (Retry-After ignored), of what a
/// retry cannot make worse: 429 for any request (API priority and fairness
/// refused it unprocessed) and 503 for reads. Never 504, which comes after
/// the server's own timeout of about a minute, and never a write that may
/// have been applied. A request that keeps failing fails within seconds. A
/// PodDisruptionBudget refusing an eviction is also a 429, so a blocked
/// eviction is reported a second or two later.
#[derive(Clone)]
struct ShortRetry(kube::client::retry::RetryPolicy);

fn short_retry() -> ShortRetry {
    use std::time::Duration;
    ShortRetry(
        kube::client::retry::RetryPolicy::new(Duration::from_millis(100), Duration::from_secs(1), 3, false)
            .expect("valid retry policy"),
    )
}

/// Whether a request that got `status` may be sent again.
fn retryable(method: &http::Method, status: http::StatusCode) -> bool {
    status == http::StatusCode::TOO_MANY_REQUESTS
        || (status == http::StatusCode::SERVICE_UNAVAILABLE
            && matches!(*method, http::Method::GET | http::Method::HEAD))
}

impl<Res> tower::retry::Policy<http::Request<kube::client::Body>, http::Response<Res>, tower::BoxError> for ShortRetry {
    type Future = tokio::time::Sleep;

    fn retry(
        &mut self,
        req: &mut http::Request<kube::client::Body>,
        result: &mut Result<http::Response<Res>, tower::BoxError>,
    ) -> Option<Self::Future> {
        match result {
            Ok(res) if retryable(req.method(), res.status()) => self.0.retry(req, result),
            _ => None,
        }
    }

    fn clone_request(&mut self, req: &http::Request<kube::client::Body>) -> Option<http::Request<kube::client::Body>> {
        tower::retry::Policy::<_, http::Response<Res>, tower::BoxError>::clone_request(&mut self.0, req)
    }
}

/// The `Accept` header that asks for objects as kubectl's table rows.
const TABLE: &str = "application/json;as=Table;v=v1;g=meta.k8s.io,application/json";

/// A connection to one kubeconfig context.
#[derive(Clone)]
pub struct Kube {
    /// For ordinary requests: one that gets no bytes for [`READ_TIMEOUT`] fails,
    /// so a dropped connection (VPN, load balancer) shows an error instead of
    /// leaving a view loading forever.
    pub client: Client,
    /// For connections that may stay quiet for long: followed logs, exec and
    /// attach terminals, file copies and port-forwards. No read timeout.
    pub stream: Client,
    pub context: String,
    pub cluster: String,
    pub user: String,
    pub default_ns: String,
    kubeconfig: Arc<Kubeconfig>,
    /// Node allocatable, which changes rarely, kept between metrics polls
    /// ([`crate::metrics::fetch`]) so they need not list full Node objects.
    pub(crate) node_alloc: crate::metrics::AllocCache,
    /// The metrics API version the cluster serves ([`crate::metrics::api`]).
    pub(crate) metrics_api: crate::metrics::VersionCache,
    /// The versions of API groups that may not be installed ([`crate::gitops::served`]).
    pub(crate) groups: crate::gitops::GroupCache,
    /// Argo CD's names for other clusters ([`crate::gitops::elsewhere`]).
    pub(crate) clusters: crate::gitops::GroupCache,
    /// Warning counts for pod lists ([`crate::events::pod_warnings`]).
    pub(crate) pod_warnings: crate::events::WarnCache,
    /// TLS Secrets' expiry for Secret lists ([`crate::doctor::tls_expiry`]).
    pub(crate) tls_expiry: crate::doctor::ExpiryCache,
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
        let (cluster, user) =
            named.context.as_ref().map(|c| (c.cluster.clone(), c.user.clone().unwrap_or_default())).unwrap_or_default();
        let opts = KubeConfigOptions { context: Some(ctx.clone()), ..Default::default() };
        let config = Config::from_custom_kubeconfig(kc.clone(), &opts)
            .await
            .with_context(|| format!("loading context {ctx}"))?;
        let default_ns = config.default_namespace.clone();
        // A short retry ([`ShortRetry`]: 429 for any request, 503 for reads)
        // instead of kube's default, which retries 429, 503 and 504 up to 15
        // times with backoff up to 1000 s: a down aggregated API
        // (metrics-server answering 503) held a request for many minutes.
        let mut config = config;
        config.default_retry = false;
        // Names podlight in the managed fields of what it changes (else "unknown").
        let agent = concat!("podlight/", env!("CARGO_PKG_VERSION"));
        config.headers.push((http::header::USER_AGENT, http::HeaderValue::from_static(agent)));
        // Run here, once: kube would run the login plugin three times per client.
        let login = crate::login::take(&mut config).await?;
        // Every write request is recorded in the activity history.
        let build = |config: Config| -> Result<Client> {
            Ok(kube::client::ClientBuilder::try_from(config)?
                // Retry needs a service it can clone; the buffer gives one. The
                // audit wraps the retries, so a retried write is recorded once.
                .with_layer(
                    &tower::ServiceBuilder::new()
                        .layer(tower::retry::RetryLayer::new(short_retry()))
                        .layer(crate::login::LoginLayer(login.clone()))
                        .layer(tower::buffer::BufferLayer::new(1024)),
                )
                .with_layer(&crate::history::AuditLayer { context: ctx.clone() })
                .build())
        };
        let stream = build(config.clone())?;
        let mut timed = config;
        timed.read_timeout = Some(READ_TIMEOUT);
        let client = build(timed)?;
        Ok(Self {
            client,
            stream,
            context: ctx,
            cluster,
            user,
            default_ns,
            kubeconfig: Arc::new(kc),
            node_alloc: Default::default(),
            metrics_api: Default::default(),
            groups: Default::default(),
            clusters: Default::default(),
            pod_warnings: Default::default(),
            tls_expiry: Default::default(),
        })
    }

    /// A client for tests that never reaches a cluster.
    #[cfg(test)]
    pub fn offline() -> Result<Self> {
        let config = kube::Config::new("http://127.0.0.1:9".parse()?);
        Ok(Kube {
            client: Client::try_from(config.clone())?,
            stream: Client::try_from(config)?,
            context: "test".into(),
            cluster: "test".into(),
            user: "test".into(),
            default_ns: "default".into(),
            kubeconfig: Arc::new(Kubeconfig::default()),
            node_alloc: Default::default(),
            metrics_api: Default::default(),
            groups: Default::default(),
            clusters: Default::default(),
            pod_warnings: Default::default(),
            tls_expiry: Default::default(),
        })
    }

    /// The cluster's namespace names, sorted (metadata only).
    pub async fn namespace_names(&self) -> Result<Vec<String>> {
        let api: Api<k8s_openapi::api::core::v1::Namespace> = Api::all(self.client.clone());
        let list = api.list_metadata(&ListParams::default()).await?;
        let mut names: Vec<String> = list.items.into_iter().filter_map(|n| n.metadata.name).collect();
        names.sort();
        Ok(names)
    }

    /// The kubeconfig's contexts, read from its files now (`:ctx` may have
    /// changed them); what was read at connect when they cannot be read.
    pub fn contexts(&self) -> Vec<ContextInfo> {
        if let Ok(list) = crate::kubeconfig::list() {
            return list
                .into_iter()
                .map(|e| ContextInfo { name: e.name, cluster: e.cluster, user: e.user, namespace: e.namespace })
                .collect();
        }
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

    pub async fn get_text(&self, path: &str, accept: &str) -> Result<String> {
        let req = http::Request::get(path).header(http::header::ACCEPT, accept).body(Vec::new())?;
        Ok(self.client.request_text(req).await?)
    }

    /// A list as a table; for several namespaces (`a,b`), one request each,
    /// merged. Namespaces that failed are left out (see [`Self::list_table_parts`]).
    pub async fn list_table(&self, q: &ListQuery) -> Result<TableData> {
        Ok(self.list_table_parts(q).await?.0)
    }

    /// [`Self::list_table`], and the namespaces that failed, as `ns: error`;
    /// an error only when every one failed.
    pub async fn list_table_parts(&self, q: &ListQuery) -> Result<(TableData, Vec<String>)> {
        let (t, _, failed) = self.list_table_versions(q).await?;
        Ok((t, failed))
    }

    /// [`Self::list_table_parts`], and where to watch it from: each namespace
    /// listed (one, a set's, or `None` for all or a cluster-scoped kind) with
    /// the list's `resourceVersion`. A list cut short by a failed page is an error.
    pub async fn list_table_versions(&self, q: &ListQuery) -> Result<(TableData, Versions, Vec<String>)> {
        let l = self.list_table_paged(q, None).await?;
        if let Some(e) = l.incomplete {
            bail!("{e}");
        }
        Ok((l.table, l.versions, l.failed))
    }

    /// The list read in pages of [`PAGE_SIZE`]. For one namespace, all of them
    /// or a cluster-scoped kind, `on_page` sees each page but the last. Each of
    /// a set's namespaces is read in pages too, without progress, and merged;
    /// one cut short counts as failed.
    pub async fn list_table_paged(&self, q: &ListQuery, on_page: Option<&OnPage<'_>>) -> Result<Listed> {
        let set = namespaces(q.namespace.as_deref());
        if !q.resource.namespaced || set.len() < 2 {
            let (table, rv, incomplete, restarted) = self.list_table_one(q, on_page).await?;
            let ns = if q.resource.namespaced { q.namespace.clone() } else { None };
            return Ok(Listed { table, versions: vec![(ns, rv)], failed: Vec::new(), incomplete, restarted });
        }
        let lists = futures::future::join_all(set.iter().map(|ns| {
            let q = ListQuery { namespace: Some(ns.to_string()), ..q.clone() };
            async move {
                match self.list_table_one(&q, None).await {
                    Ok((_, _, Some(e), _)) => Err(anyhow!("{e}")),
                    other => other,
                }
            }
        }))
        .await;
        let versions = set
            .iter()
            .zip(&lists)
            .filter_map(|(ns, l)| l.as_ref().ok().map(|(_, rv, _, _)| (Some(ns.to_string()), rv.clone())));
        let versions: Versions = versions.collect();
        let restarted = lists.iter().any(|l| matches!(l, Ok((_, _, _, true))));
        let lists = lists.into_iter().map(|l| l.map(|(t, ..)| t)).collect();
        let (table, failed) = merge_lists(&set, lists)?;
        Ok(Listed { table, versions, failed, incomplete: None, restarted })
    }

    /// One namespace (or all, or a cluster-scoped kind), in pages: the table,
    /// its `resourceVersion`, why it was cut short if a later page failed, and
    /// whether it was read again whole after its `continue` token expired.
    async fn list_table_one(
        &self,
        q: &ListQuery,
        on_page: Option<&OnPage<'_>>,
    ) -> Result<(TableData, String, Option<String>, bool)> {
        let mut params = Vec::new();
        if let Some(l) = &q.label_selector {
            params.push(format!("labelSelector={}", encode(l)));
        }
        if let Some(f) = &q.field_selector {
            params.push(format!("fieldSelector={}", encode(f)));
        }
        let base = q.resource.base_path(q.namespace.as_deref());
        let fetch = |cont: Option<String>, limit: bool| {
            let mut params = params.clone();
            if limit {
                params.push(format!("limit={PAGE_SIZE}"));
            }
            if let Some(c) = cont {
                params.push(format!("continue={}", encode(&c)));
            }
            let path = if params.is_empty() { base.clone() } else { format!("{base}?{}", params.join("&")) };
            async move {
                match self.get_text(&path, TABLE).await {
                    Ok(text) => serde_json::from_str::<Value>(&text).map_err(|e| PageError::Other(e.into())),
                    Err(e) => Err(match e.downcast_ref::<kube::Error>() {
                        Some(kube::Error::Api(a)) if a.code == 410 => PageError::Gone,
                        _ => PageError::Other(e),
                    }),
                }
            }
        };
        let ns_column = q.resource.namespaced && q.namespace.is_none();
        let progress = |page: &TableData, first: bool, remaining: Option<u64>| {
            if let Some(f) = on_page {
                let page = page.clone();
                f(if ns_column { with_ns_column(page) } else { page }, first, remaining);
            }
        };
        let read = read_pages(fetch, progress).await?;
        let table = if ns_column { with_ns_column(read.table) } else { read.table };
        Ok((table, read.rv, read.incomplete, read.restarted))
    }

    pub async fn get_json(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<Value> {
        let text = self.get_text(&res.one_path(ns, name)?, "application/json").await?;
        Ok(serde_json::from_str(&text)?)
    }

    /// One object as its row of a list: the API server's columns and its cells.
    pub async fn get_row(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<TableData> {
        let text = self.get_text(&res.one_path(ns, name)?, TABLE).await?;
        let v: Value = serde_json::from_str(&text)?;
        // A server that has no Table for it gives the object.
        Ok(if v["kind"] == "Table" { parse_table(&v) } else { parse_list(&serde_json::json!({ "items": [v] })) })
    }

    pub async fn get_yaml(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<String> {
        let mut v = self.get_json(res, ns, name).await?;
        if let Some(meta) = v.get_mut("metadata").and_then(Value::as_object_mut) {
            meta.remove("managedFields");
        }
        Ok(serde_yaml::to_string(&v)?)
    }

    pub async fn delete(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<()> {
        self.delete_with(res, ns, name, None).await
    }

    /// Kill a pod: delete it with a grace period of 0, as `kubectl delete
    /// --force --grace-period=0` does. The API server removes it at once,
    /// without waiting for the kubelet to stop its containers.
    pub async fn kill_pod(&self, ns: &str, name: &str) -> Result<()> {
        let pods = builtin_resources().into_iter().find(|r| r.kind == "Pod").context("no pods resource")?;
        self.delete_with(&pods, Some(ns), name, Some(0)).await
    }

    async fn delete_with(&self, res: &Resource, ns: Option<&str>, name: &str, grace: Option<i64>) -> Result<()> {
        let mut body = serde_json::json!({
            "kind": "DeleteOptions", "apiVersion": "v1", "propagationPolicy": "Background"
        });
        if let Some(g) = grace {
            body["gracePeriodSeconds"] = g.into();
        }
        let req = http::Request::delete(res.one_path(ns, name)?)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body)?)?;
        self.client.request_text(req).await?;
        Ok(())
    }

    /// Set replicas through the `/scale` subresource.
    pub async fn scale(&self, res: &Resource, ns: Option<&str>, name: &str, replicas: i64) -> Result<()> {
        let body = serde_json::json!({ "spec": { "replicas": replicas } });
        let req = http::Request::patch(format!("{}/scale", res.one_path(ns, name)?))
            .header(http::header::CONTENT_TYPE, "application/merge-patch+json")
            .body(serde_json::to_vec(&body)?)?;
        self.client.request_text(req).await?;
        Ok(())
    }

    /// Resolve a port-forward target to a pod, its default remote port, and the
    /// object's `podlight.io/port-forwards` annotation if it has one.
    ///
    /// For a service this picks a running pod behind it and maps the service's
    /// first port to the pod's target port (resolving named ports).
    pub async fn resolve_forward(
        &self,
        kind: &str,
        ns: &str,
        name: &str,
        container: Option<&str>,
    ) -> Result<(String, Option<u16>, Option<String>)> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), ns);
        let auto = |meta: &ObjectMeta| meta.annotations.as_ref().and_then(|a| a.get(AUTO_FORWARD_ANNOTATION).cloned());
        if kind != "Service" {
            let pod = pods.get(name).await?;
            let annotation = auto(&pod.metadata);
            let containers: Vec<_> = pod.spec.iter().flat_map(serving_containers).cloned().collect();
            let c = match container {
                Some(n) => containers.iter().find(|c| c.name == n),
                None => containers.iter().find(|c| c.ports.as_ref().is_some_and(|p| !p.is_empty())),
            };
            let port = c.and_then(|c| c.ports.as_ref()).and_then(|p| p.first()).map(|p| p.container_port as u16);
            return Ok((name.to_string(), port, annotation));
        }

        let svc = Api::<Service>::namespaced(self.client.clone(), ns).get(name).await?;
        let annotation = auto(&svc.metadata);
        let spec = svc.spec.ok_or_else(|| anyhow!("service {name} has no spec"))?;
        let selector =
            spec.selector.filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("service {name} has no selector"))?;
        let labels = selector.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
        let list = pods.list(&ListParams::default().labels(&labels)).await?;
        let pod = pick_forward_pod(list.items).ok_or_else(|| anyhow!("no running pod behind service {name}"))?;
        let pod_name = pod.metadata.name.clone().unwrap_or_default();
        let port = spec.ports.unwrap_or_default().into_iter().next().and_then(|p| match p.target_port {
            Some(IntOrString::Int(n)) => Some(n as u16),
            Some(IntOrString::String(named)) => pod
                .spec
                .iter()
                .flat_map(serving_containers)
                .flat_map(|c| c.ports.iter().flatten())
                .find(|cp| cp.name.as_deref() == Some(named.as_str()))
                .map(|cp| cp.container_port as u16),
            None => Some(p.port as u16),
        });
        Ok((pod_name, port, annotation))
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
        let std_listener =
            std::net::TcpListener::bind(("127.0.0.1", local)).with_context(|| format!("binding 127.0.0.1:{local}"))?;
        std_listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(std_listener)?;
        let api: Api<Pod> = Api::namespaced(self.stream.clone(), ns);
        let pod = pod.to_string();
        let on_error = Arc::new(on_error);
        Ok(tokio::spawn(async move {
            // Dropping the JoinSet (when this task is aborted) aborts all connections.
            let mut conns = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut sock, _) = match accepted {
                            Ok(conn) => conn,
                            Err(err) => {
                                // Out of file descriptors, say: report it and back
                                // off, rather than retrying in a busy loop.
                                on_error(format!("port-forward to {pod}: accept failed: {err}"));
                                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                                continue;
                            }
                        };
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

    /// `kubectl describe` when kubectl is installed, else the built-in one.
    /// `PODLIGHT_DESCRIBE=builtin` or `=kubectl` picks one.
    pub async fn describe(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<String> {
        let ns = ns.filter(|_| res.namespaced);
        let use_kubectl = match std::env::var("PODLIGHT_DESCRIBE").as_deref() {
            Ok("builtin") => false,
            Ok("kubectl") => true,
            _ => on_path("kubectl"),
        };
        if !use_kubectl {
            let (obj, events) =
                tokio::join!(self.get_json(res, ns, name), crate::events::for_object(self, ns, &res.kind, name));
            // Events are a bonus: describe the object even if they can't be listed.
            return Ok(crate::describe::render(&obj?, &events.unwrap_or_default()));
        }
        let mut cmd = tokio::process::Command::new("kubectl");
        cmd.args(["--context", &self.context, "describe", &res.kubectl_name()]);
        if let (Some(ns), true) = (ns, res.namespaced) {
            cmd.args(["-n", ns]);
        }
        // `--` ends the flags: an RBAC object may be named like `--token=x`.
        cmd.args(["--", name]);
        let out = cmd.output().await.context("running kubectl (is it on PATH?)")?;
        if !out.status.success() {
            return Err(anyhow!("{}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// The (pod, container) pairs a log request covers.
    pub async fn log_sources(&self, spec: &LogSpec) -> Result<Vec<(String, String)>> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), &spec.ns);
        let pods = match &spec.target {
            LogTarget::Pod { pod, container: Some(c) } => return Ok(vec![(pod.clone(), c.clone())]),
            LogTarget::Pod { pod, container: None } => vec![api.get(pod).await?],
            LogTarget::Workload { res, name } => {
                let obj = self.get_json(res, Some(&spec.ns), name).await?;
                let sel = selector_of(&res.kind, &obj).ok_or_else(|| anyhow!("{} {name} has no selector", res.kind))?;
                let mut pods = api.list(&ListParams::default().labels(&sel)).await?.items;
                if pods.is_empty() {
                    return Err(anyhow!("{} {name} has no pods", res.kind));
                }
                pods.sort_by(|a, b| a.metadata.name.cmp(&b.metadata.name));
                pods.truncate(MAX_LOG_PODS);
                pods
            }
        };
        let mut out = Vec::new();
        for p in pods {
            let name = p.metadata.name.clone().unwrap_or_default();
            let ann = p.metadata.annotations.as_ref().and_then(|a| a.get("kubectl.kubernetes.io/default-container"));
            let containers: Vec<String> = p.spec.iter().flat_map(|s| &s.containers).map(|c| c.name.clone()).collect();
            if spec.all_containers {
                out.extend(containers.into_iter().map(|c| (name.clone(), c)));
            } else if let Some(c) = ann.cloned().or_else(|| containers.into_iter().next()) {
                out.push((name, c));
            }
        }
        Ok(out)
    }

    /// Stream logs for `spec`, calling `on_lines` with batches of lines until it
    /// returns false. Lines start with the RFC 3339 timestamp the API server adds
    /// (see [`strip_timestamp`]); with several sources each line is also tagged
    /// with its pod and container.
    pub async fn stream_logs(&self, spec: &LogSpec, on_lines: impl Fn(Vec<String>) -> bool) -> Result<()> {
        let sources = self.log_sources(spec).await?;
        let api: Api<Pod> = Api::namespaced(self.stream.clone(), &spec.ns);
        let multi_pod = sources.iter().any(|(p, _)| *p != sources[0].0);
        let tagged = sources.len() > 1;
        let stream = |pod: String, container: String| {
            let api = api.clone();
            let on_lines = &on_lines;
            async move {
                let lp = LogParams {
                    container: Some(container.clone()),
                    follow: !spec.previous,
                    previous: spec.previous,
                    since_seconds: spec.since,
                    tail_lines: if spec.since.is_some() { None } else { Some(TAIL_LINES) },
                    timestamps: true,
                    ..Default::default()
                };
                let tag = if multi_pod { format!("[{pod}/{container}] ") } else { format!("[{container}] ") };
                let res: Result<()> = async {
                    // Split on bytes, not `lines()`: one byte that is not UTF-8
                    // (Latin-1 text, binary output) would end the stream with an error.
                    let reader = Box::pin(api.log_stream(&pod, &lp).await?);
                    let lines = futures::stream::unfold(reader, |mut r| async move {
                        let mut buf = Vec::new();
                        match r.read_until(b'\n', &mut buf).await {
                            Ok(0) => None,
                            Ok(_) => {
                                if buf.last() == Some(&b'\n') {
                                    buf.pop();
                                }
                                Some((Ok(log_line(buf)), r))
                            }
                            Err(e) => Some((Err(e), r)),
                        }
                    });
                    let mut lines = std::pin::pin!(lines.ready_chunks(256));
                    while let Some(batch) = lines.next().await {
                        let mut batch = batch.into_iter().collect::<Result<Vec<_>, std::io::Error>>()?;
                        if tagged {
                            for l in &mut batch {
                                // Keep the timestamp first: "<ts> [tag] message".
                                let (ts, msg) = l.split_once(' ').unwrap_or(("", l.as_str()));
                                *l = format!("{ts} {tag}{msg}");
                            }
                        }
                        if !on_lines(batch) {
                            break;
                        }
                    }
                    Ok(())
                }
                .await;
                match res {
                    Err(e) if tagged => {
                        on_lines(vec![format!("{tag}-- {e} --")]);
                        Ok(())
                    }
                    r => r,
                }
            }
        };
        let results = join_all(sources.into_iter().map(|(p, c)| stream(p, c))).await;
        results.into_iter().collect()
    }

    /// The last `tail` lines for `spec`, without following: one request per
    /// source, merged by timestamp and tagged as [`Kube::stream_logs`] tags them.
    pub async fn fetch_logs(&self, spec: &LogSpec, tail: i64) -> Result<Vec<String>> {
        let sources = self.log_sources(spec).await?;
        let api: Api<Pod> = Api::namespaced(self.client.clone(), &spec.ns);
        let multi_pod = sources.iter().any(|(p, _)| *p != sources[0].0);
        let tagged = sources.len() > 1;
        let fetch = |pod: String, container: String| {
            let api = api.clone();
            async move {
                let lp = LogParams {
                    container: Some(container.clone()),
                    previous: spec.previous,
                    since_seconds: spec.since,
                    tail_lines: Some(tail),
                    timestamps: true,
                    ..Default::default()
                };
                let tag = if multi_pod { format!("[{pod}/{container}] ") } else { format!("[{container}] ") };
                match logs_text(&api, &pod, &lp).await {
                    Ok(text) => text
                        .lines()
                        .map(|l| {
                            if !tagged {
                                return l.to_string();
                            }
                            let (ts, msg) = l.split_once(' ').unwrap_or(("", l));
                            format!("{ts} {tag}{msg}")
                        })
                        .collect(),
                    Err(e) if tagged => vec![format!("{tag}-- {} --", short_error(e))],
                    Err(e) => vec![format!("-- {} --", short_error(e))],
                }
            }
        };
        let mut lines = Vec::new();
        for batch in join_all(sources.into_iter().map(|(p, c)| fetch(p, c))).await {
            merge_log_lines(&mut lines, batch);
        }
        let skip = lines.len().saturating_sub(tail.max(0) as usize);
        Ok(lines.split_off(skip))
    }

    /// GET a path as JSON, with the error as the API server gave it.
    pub async fn get_value(&self, path: &str) -> Result<Value, kube::Error> {
        let req = http::Request::get(path)
            .header(http::header::ACCEPT, "application/json")
            .body(Vec::new())
            .map_err(kube::Error::HttpError)?;
        self.client.request(req).await
    }

    /// GET a list as metadata only (names, labels, owners, managed fields).
    pub async fn get_meta_list(&self, path: &str) -> Result<Value, kube::Error> {
        const ACCEPT: &str = "application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1,application/json";
        let req = http::Request::get(path)
            .header(http::header::ACCEPT, ACCEPT)
            .body(Vec::new())
            .map_err(kube::Error::HttpError)?;
        self.client.request(req).await
    }

    /// Merge-patch the object at `path`; gives it as it is after.
    pub async fn patch_value(&self, path: &str, body: &Value) -> Result<Value, kube::Error> {
        let req = http::Request::patch(path)
            .header(http::header::CONTENT_TYPE, "application/merge-patch+json")
            .body(body.to_string().into_bytes())
            .map_err(kube::Error::HttpError)?;
        self.client.request(req).await
    }

    /// Merge-patch any object.
    async fn merge_patch(&self, res: &Resource, ns: Option<&str>, name: &str, body: Value) -> Result<()> {
        let req = http::Request::patch(res.one_path(ns, name)?)
            .header(http::header::CONTENT_TYPE, "application/merge-patch+json")
            .body(serde_json::to_vec(&body)?)?;
        self.client.request_text(req).await?;
        Ok(())
    }

    /// Rolling restart, as `kubectl rollout restart` does it: bump an
    /// annotation on the pod template.
    pub async fn restart(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<()> {
        let now = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
        let body = serde_json::json!({
            "spec": { "template": { "metadata": { "annotations": { "kubectl.kubernetes.io/restartedAt": now } } } }
        });
        self.merge_patch(res, ns, name, body).await
    }

    /// Roll a Deployment back, like `kubectl rollout undo`: copy the pod template
    /// of an older ReplicaSet back into the Deployment. With `to_rs` that
    /// ReplicaSet is the target (and its owner the Deployment); otherwise the
    /// one with the highest revision below the current one. Returns the
    /// Deployment's name and the revision rolled back to.
    pub async fn rollout_undo(&self, ns: &str, deploy: Option<&str>, to_rs: Option<&str>) -> Result<(String, i64)> {
        let rs_api: Api<ReplicaSet> = Api::namespaced(self.client.clone(), ns);
        let target_rs = match to_rs {
            Some(n) => Some(rs_api.get(n).await?),
            None => None,
        };
        let deploy = match (deploy, &target_rs) {
            (Some(d), _) => d.to_string(),
            (None, Some(rs)) => controller_of(&rs.metadata)
                .filter(|o| o.kind == "Deployment")
                .map(|o| o.name.clone())
                .ok_or_else(|| anyhow!("ReplicaSet {} is not owned by a Deployment", to_rs.unwrap_or_default()))?,
            (None, None) => return Err(anyhow!("nothing to roll back")),
        };
        let dep = Api::<Deployment>::namespaced(self.client.clone(), ns).get(&deploy).await?;
        let uid = dep.metadata.uid.clone().unwrap_or_default();
        let current = revision_of(&dep.metadata);
        let target = match target_rs {
            Some(rs) => rs,
            None => {
                let owned = rs_api
                    .list(&ListParams::default())
                    .await?
                    .items
                    .into_iter()
                    .filter(|rs| controller_of(&rs.metadata).is_some_and(|o| o.uid == uid));
                owned
                    .filter(|rs| revision_of(&rs.metadata) < current)
                    .max_by_key(|rs| revision_of(&rs.metadata))
                    .ok_or_else(|| anyhow!("Deployment {deploy} has no earlier revision"))?
            }
        };
        let revision = revision_of(&target.metadata);
        if revision == current {
            return Err(anyhow!("Deployment {deploy} already runs this revision ({revision})"));
        }
        let mut template = serde_json::to_value(target.spec.template.unwrap_or_default())?;
        // The ReplicaSet controller adds this label; the Deployment's template must not carry it.
        if let Some(labels) = template["metadata"]["labels"].as_object_mut() {
            labels.remove("pod-template-hash");
        }
        let patch = serde_json::json!([{ "op": "replace", "path": "/spec/template", "value": template }]);
        let res = Resource::new("deployments", "Deployment", "apps", "v1", true, &[]);
        let req = http::Request::patch(res.one_path(Some(ns), &deploy)?)
            .header(http::header::CONTENT_TYPE, "application/json-patch+json")
            .body(serde_json::to_vec(&patch)?)?;
        self.client.request_text(req).await?;
        Ok((deploy, revision))
    }

    /// A kubeconfig that signs in as a ServiceAccount with a token from the
    /// TokenRequest API, valid for `hours`, for this context's cluster.
    pub async fn sa_kubeconfig(&self, ns: &str, sa: &str, hours: i64) -> Result<String> {
        let body = serde_json::json!({
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "TokenRequest",
            "spec": { "expirationSeconds": hours * 3600 },
        });
        let req = http::Request::post(format!("/api/v1/namespaces/{ns}/serviceaccounts/{sa}/token"))
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body)?)?;
        let resp: Value = serde_json::from_str(&self.client.request_text(req).await?)?;
        let token = resp["status"]["token"].as_str().ok_or_else(|| anyhow!("the API returned no token"))?;
        let cluster = self
            .kubeconfig
            .clusters
            .iter()
            .find(|c| c.name == self.cluster)
            .and_then(|c| c.cluster.clone())
            .ok_or_else(|| anyhow!("cluster {} not found in kubeconfig", self.cluster))?;
        let user = format!("{ns}-{sa}");
        let context = format!("{user}@{}", self.cluster);
        let config = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Config",
            "clusters": [{ "name": self.cluster, "cluster": serde_json::to_value(&cluster)? }],
            "users": [{ "name": user, "user": { "token": token } }],
            "contexts": [{ "name": context, "context": { "cluster": self.cluster, "user": user, "namespace": ns } }],
            "current-context": context,
        });
        Ok(serde_yaml::to_string(&config)?)
    }

    /// Remove the finalizers of an object that is being deleted, so the
    /// deletion completes. Returns the finalizers removed.
    pub async fn force_finalize(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<Vec<String>> {
        let obj = self.get_json(res, ns, name).await?;
        if obj["metadata"]["deletionTimestamp"].is_null() {
            return Err(anyhow!("{} {name} is not being deleted: delete it first", res.kind));
        }
        let finalizers: Vec<String> = obj["metadata"]["finalizers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f.as_str().map(str::to_string))
            .collect();
        if finalizers.is_empty() {
            return Err(anyhow!("{} {name} has no finalizers", res.kind));
        }
        self.merge_patch(res, ns, name, serde_json::json!({ "metadata": { "finalizers": null } })).await?;
        Ok(finalizers)
    }

    /// Mark a node (un)schedulable.
    pub async fn cordon(&self, node: &str, on: bool) -> Result<()> {
        let body = serde_json::json!({ "spec": { "unschedulable": on } });
        Api::<Node>::all(self.client.clone()).patch(node, &PatchParams::default(), &Patch::Merge(&body)).await?;
        Ok(())
    }

    /// Cordon a node and evict its pods, skipping DaemonSet and static pods as
    /// `kubectl drain --ignore-daemonsets` does. Evictions respect
    /// PodDisruptionBudgets; refused ones are returned as errors.
    pub async fn drain(&self, node: &str) -> Result<DrainResult> {
        self.cordon(node, true).await?;
        let lp = ListParams::default().fields(&format!("spec.nodeName={node}"));
        let pods = Api::<Pod>::all(self.client.clone()).list(&lp).await?.items;
        let mut result = DrainResult::default();
        let mut targets = Vec::new();
        for p in pods {
            if crate::drain::stays(&p).is_some() {
                result.skipped += 1;
            } else {
                targets.push((p.metadata.namespace.unwrap_or_default(), p.metadata.name.unwrap_or_default()));
            }
        }
        let evictions = targets.iter().map(|(ns, name)| async move {
            let api: Api<Pod> = Api::namespaced(self.client.clone(), ns);
            api.evict(name, &EvictParams::default()).await.map_err(|e| format!("{ns}/{name}: {}", short_error(e)))
        });
        for r in join_all(evictions).await {
            match r {
                Ok(_) => result.evicted += 1,
                Err(e) => result.failed.push(e),
            }
        }
        Ok(result)
    }

    /// Create a Job from a CronJob's template now, like `kubectl create job --from=cronjob/NAME`.
    pub async fn trigger_cronjob(&self, ns: &str, name: &str) -> Result<String> {
        let cj = Api::<CronJob>::namespaced(self.client.clone(), ns).get(name).await?;
        let tmpl = cj.spec.job_template;
        let suffix = format!("manual-{}", Timestamp::now().strftime("%m%d%H%M%S"));
        let base: String = name.chars().take(63 - suffix.len() - 1).collect();
        let job_name = format!("{}-{suffix}", base.trim_end_matches('-'));
        let meta = tmpl.metadata.unwrap_or_default();
        let mut annotations = meta.annotations.unwrap_or_default();
        annotations.insert("cronjob.kubernetes.io/instantiate".into(), "manual".into());
        let job = Job {
            metadata: ObjectMeta {
                name: Some(job_name.clone()),
                namespace: Some(ns.into()),
                labels: meta.labels,
                annotations: Some(annotations),
                owner_references: Some(vec![OwnerReference {
                    api_version: "batch/v1".into(),
                    kind: "CronJob".into(),
                    name: name.into(),
                    uid: cj.metadata.uid.unwrap_or_default(),
                    controller: Some(true),
                    block_owner_deletion: Some(true),
                }]),
                ..Default::default()
            },
            spec: tmpl.spec,
            ..Default::default()
        };
        Api::<Job>::namespaced(self.client.clone(), ns).create(&PostParams::default(), &job).await?;
        Ok(job_name)
    }

    pub async fn suspend_cronjob(&self, ns: &str, name: &str, suspend: bool) -> Result<()> {
        let body = serde_json::json!({ "spec": { "suspend": suspend } });
        Api::<CronJob>::namespaced(self.client.clone(), ns)
            .patch(name, &PatchParams::default(), &Patch::Merge(&body))
            .await?;
        Ok(())
    }

    /// A Secret's data, base64-decoded, as YAML-like text.
    pub async fn decoded_secret(&self, ns: &str, name: &str) -> Result<String> {
        let sec = Api::<Secret>::namespaced(self.client.clone(), ns).get(name).await?;
        let ty = sec.type_.unwrap_or_else(|| "Opaque".into());
        let mut out = format!("# Secret {ns}/{name} (type {ty}), values decoded\n");
        let data = sec.data.unwrap_or_default();
        if data.is_empty() {
            out.push_str("# (no data)\n");
        }
        for (k, v) in data {
            out.push_str(&decoded_entry(&k, &v.0));
        }
        Ok(out)
    }

    /// Container to use when none is given: the kubectl default-container annotation, else the first.
    pub async fn default_container(&self, ns: &str, pod: &str) -> Result<Option<String>> {
        let p = Api::<Pod>::namespaced(self.client.clone(), ns).get(pod).await?;
        let ann =
            p.metadata.annotations.as_ref().and_then(|a| a.get("kubectl.kubernetes.io/default-container").cloned());
        Ok(ann.or_else(|| p.spec.and_then(|s| s.containers.first().map(|c| c.name.clone()))))
    }

    /// What the details pane shows for one object: key facts, conditions,
    /// containers (pods) and the latest events.
    pub async fn details(&self, res: &Resource, ns: Option<&str>, name: &str) -> Result<Details> {
        let ns = if res.namespaced { ns } else { None };
        let fields = format!("involvedObject.name={name},involvedObject.kind={}", res.kind);
        let events_path = match ns {
            Some(ns) => format!("/api/v1/namespaces/{ns}/events"),
            None => "/api/v1/events".to_string(),
        };
        let events_req =
            http::Request::get(format!("{events_path}?fieldSelector={}", url_escape(&fields))).body(Vec::new())?;
        let (obj, events) = tokio::join!(self.get_json(res, ns, name), self.client.request_text(events_req));
        let obj = obj?;
        // Events are a bonus: a missing permission must not hide the rest.
        let events: Value = events.ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        Ok(Details::from_json(&res.kind, &obj, &events))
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
        let mut short_names = r.short_names.unwrap_or_default();
        // The API gives RBAC kinds no short names; add the common ones.
        let extra = match (group, r.kind.as_str()) {
            ("rbac.authorization.k8s.io", "ClusterRole") => Some("cr"),
            ("rbac.authorization.k8s.io", "RoleBinding") => Some("rb"),
            ("rbac.authorization.k8s.io", "ClusterRoleBinding") => Some("crb"),
            _ => None,
        };
        short_names.extend(extra.map(String::from));
        out.push(Resource {
            singular: if r.singular_name.is_empty() { r.kind.to_lowercase() } else { r.singular_name },
            plural: r.name,
            kind: r.kind,
            group: group.into(),
            version: version.into(),
            namespaced: r.namespaced,
            short_names,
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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub name: String,
    pub namespace: Option<String>,
    pub created: Option<Timestamp>,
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

fn meta_of(obj: &Value) -> (String, Option<String>, Option<Timestamp>) {
    let m = &obj["metadata"];
    (
        m["name"].as_str().unwrap_or_default().to_string(),
        m["namespace"].as_str().map(str::to_string),
        m["creationTimestamp"].as_str().and_then(|s| s.parse().ok()),
    )
}

/// Where lists were read from: (namespace, `resourceVersion`) per request.
pub type Versions = Vec<(Option<String>, String)>;

/// Rows a list asks for at once; kubectl's `--chunk-size` default.
pub const PAGE_SIZE: usize = 500;
/// The most pages a list is read in: 5 million rows at [`PAGE_SIZE`].
const MAX_PAGES: usize = 10_000;

/// Told each page of a list but the last (its rows only, `true` for the
/// first), with the server's count of those still to come when it gives one.
pub type OnPage<'a> = dyn Fn(TableData, bool, Option<u64>) + Send + Sync + 'a;

/// A list read in pages.
pub struct Listed {
    pub table: TableData,
    pub versions: Versions,
    pub failed: Vec<String>,
    /// Why a later page failed: the rows are those before it, and the list
    /// cannot be watched.
    pub incomplete: Option<String>,
    /// The `continue` token expired, so it was read again whole.
    pub restarted: bool,
}

/// A page's error: the `continue` token expired (410), or anything else.
pub(crate) enum PageError {
    Gone,
    Other(anyhow::Error),
}

pub(crate) struct ReadPages {
    pub table: TableData,
    pub rv: String,
    pub incomplete: Option<String>,
    pub restarted: bool,
}

/// Read a list in pages with `fetch(continue, limit)`. Every page is of the
/// first page's snapshot, so its `resourceVersion` is the list's. A token
/// that expired starts over once, whole; another error on a later page keeps
/// the rows so far and says why.
pub(crate) async fn read_pages<F, Fut>(fetch: F, progress: impl Fn(&TableData, bool, Option<u64>)) -> Result<ReadPages>
where
    F: Fn(Option<String>, bool) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<Value, PageError>>,
{
    let parse = |b: &Value| if b["kind"] == "Table" { parse_table(b) } else { parse_list(b) };
    let next = |b: &Value| b["metadata"]["continue"].as_str().filter(|c| !c.is_empty()).map(str::to_string);
    let remaining = |b: &Value| b["metadata"]["remainingItemCount"].as_u64();
    let first = match fetch(None, true).await {
        Ok(b) => b,
        Err(PageError::Gone) => bail!("the list expired"),
        Err(PageError::Other(e)) => return Err(e),
    };
    let rv = first["metadata"]["resourceVersion"].as_str().unwrap_or_default().to_string();
    let mut table = parse(&first);
    let mut cont = next(&first);
    let mut left = remaining(&first);
    let cut = |table, why: String| ReadPages { table, rv: rv.clone(), incomplete: Some(why), restarted: false };
    if cont.is_some() {
        progress(&table, true, left);
    }
    let mut pages = 1usize;
    while let Some(c) = cont {
        match fetch(Some(c.clone()), true).await {
            Ok(page) => {
                let rows = parse(&page);
                let again = next(&page);
                // A server that keeps paging without progress (the same token
                // again, or more pages than any list needs) would never end it.
                // An empty page with a new token is allowed: a server may filter after paging.
                pages += 1;
                if again.as_deref() == Some(c.as_str()) || pages > MAX_PAGES {
                    return Ok(cut(table, "the server kept paging without progress".into()));
                }
                left = remaining(&page);
                if again.is_some() {
                    progress(&rows, false, left);
                }
                table.rows.extend(rows.rows);
                cont = again;
            }
            Err(PageError::Gone) => match fetch(None, false).await {
                Ok(whole) => {
                    let rv = whole["metadata"]["resourceVersion"].as_str().unwrap_or_default().to_string();
                    return Ok(ReadPages { table: parse(&whole), rv, incomplete: None, restarted: true });
                }
                // The whole list failed too: the rows so far, as for any later page.
                Err(PageError::Gone) => return Ok(cut(table, "the list expired".into())),
                Err(PageError::Other(e)) => return Ok(cut(table, format!("{e:#}"))),
            },
            Err(PageError::Other(e)) => return Ok(cut(table, format!("{e:#}"))),
        }
    }
    Ok(ReadPages { table, rv, incomplete: None, restarted: false })
}

/// A list across namespaces gets a NAMESPACE column first.
fn with_ns_column(mut table: TableData) -> TableData {
    table.columns.insert(0, Column { name: "NAMESPACE".into(), priority: 0 });
    for r in &mut table.rows {
        r.cells.insert(0, r.namespace.clone().unwrap_or_default());
    }
    table
}

pub(crate) fn parse_table(v: &Value) -> TableData {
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
    let columns = vec![Column { name: "NAME".into(), priority: 0 }, Column { name: "AGE".into(), priority: 0 }];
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

pub fn age_string(t: Timestamp) -> String {
    let s = Timestamp::now().duration_since(t).as_secs().max(0);
    match s {
        s if s < 120 => format!("{s}s"),
        s if s < 3600 * 2 => format!("{}m", s / 60),
        s if s < 86400 * 2 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

/// The lists of several namespaces as one table with a NAMESPACE column, and
/// the ones that failed (`ns: error`); an error only when every one failed.
fn merge_lists(set: &[&str], lists: Vec<Result<TableData>>) -> Result<(TableData, Vec<String>)> {
    let mut merged: Option<TableData> = None;
    let mut errors = Vec::new();
    for (ns, list) in set.iter().zip(lists) {
        match list {
            Ok(t) => match &mut merged {
                None => merged = Some(t),
                Some(m) => m.rows.extend(t.rows),
            },
            Err(e) => errors.push(format!("{ns}: {e:#}")),
        }
    }
    let Some(mut table) = merged else { bail!("{}", errors.join("; ")) };
    // As for all namespaces: rows say which one they are from.
    table.columns.insert(0, Column { name: "NAMESPACE".into(), priority: 0 });
    for r in &mut table.rows {
        r.cells.insert(0, r.namespace.clone().unwrap_or_default());
    }
    Ok((table, errors))
}

/// Most namespaces one list fetches at once.
pub const MAX_NAMESPACES: usize = 20;

/// The namespaces of a namespace argument: `a,b` is several, `a` one, none all.
pub fn namespaces(ns: Option<&str>) -> Vec<&str> {
    ns.map(|n| n.split(',').map(str::trim).filter(|s| !s.is_empty()).collect()).unwrap_or_default()
}

/// A namespace argument as typed (`a, b ,a`) made plain (`a,b`): spaces and
/// empty parts dropped, duplicates removed, order kept, at most
/// [`MAX_NAMESPACES`].
pub fn namespace_set(text: &str) -> std::result::Result<String, String> {
    let mut set: Vec<&str> = Vec::new();
    for n in namespaces(Some(text)) {
        if !set.contains(&n) {
            set.push(n);
        }
    }
    if set.is_empty() {
        return Err("no namespace given".into());
    }
    if set.len() > MAX_NAMESPACES {
        return Err(format!("{} namespaces; at most {MAX_NAMESPACES} at once (or all of them)", set.len()));
    }
    if let Some(bad) = set.iter().find(|n| n.starts_with('-') || n.contains(['/', ' ', '?', '#'])) {
        return Err(format!("{bad:?} is not a namespace"));
    }
    Ok(set.join(","))
}

pub fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The owner reference that is the controller.
pub(crate) fn controller_of(meta: &ObjectMeta) -> Option<&OwnerReference> {
    meta.owner_references.as_ref()?.iter().find(|o| o.controller == Some(true))
}

/// The `deployment.kubernetes.io/revision` annotation, 0 when absent.
pub(crate) fn revision_of(meta: &ObjectMeta) -> i64 {
    meta.annotations
        .as_ref()
        .and_then(|a| a.get("deployment.kubernetes.io/revision"))
        .and_then(|r| r.parse().ok())
        .unwrap_or(0)
}

/// Annotation listing port-forwards to start without asking: `8080:80, 9090`.
pub const AUTO_FORWARD_ANNOTATION: &str = "podlight.io/port-forwards";

/// Parse `local:remote` pairs separated by commas or spaces; a lone port forwards to itself.
pub fn parse_port_pairs(text: &str) -> Result<Vec<(u16, u16)>> {
    text.split([',', ' '])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (l, r) = p.split_once(':').unwrap_or((p, p));
            match (l.trim().parse::<u16>(), r.trim().parse::<u16>()) {
                (Ok(l), Ok(r)) if l > 0 && r > 0 => Ok((l, r)),
                _ => Err(anyhow!("expected LOCAL:REMOTE ports, got {p:?}")),
            }
        })
        .collect()
}

/// Percent-encode a query value (selectors only need a few characters escaped).
pub(crate) fn url_escape(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => c.to_string(),
            c => c.to_string().bytes().map(|b| format!("%{b:02X}")).collect(),
        })
        .collect()
}

/// Facts about one object for the details pane.
#[derive(Clone, Debug, Default)]
pub struct Details {
    pub facts: Vec<(String, String)>,
    /// (type, status, reason and message)
    pub conditions: Vec<(String, String, String)>,
    /// (name, ready, restarts, state)
    pub containers: Vec<(String, bool, i64, String)>,
    /// (age, type, reason, message), newest first
    pub events: Vec<(String, String, String, String)>,
}

impl Details {
    pub fn from_json(kind: &str, obj: &Value, events: &Value) -> Self {
        let mut d = Details::default();
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let mut fact = |k: &str, v: String| {
            if !v.is_empty() {
                d.facts.push((k.to_string(), v));
            }
        };
        let meta = &obj["metadata"];
        if let Some(t) = meta["creationTimestamp"].as_str().and_then(parse_time) {
            fact("Age", age_string(t));
        }
        if let Some(o) = meta["ownerReferences"].as_array().and_then(|o| o.first()) {
            fact("Owner", format!("{}/{}", s(&o["kind"]), s(&o["name"])));
        }
        let (spec, status) = (&obj["spec"], &obj["status"]);
        match kind {
            "Pod" => {
                fact("Node", s(&spec["nodeName"]));
                fact("IP", s(&status["podIP"]));
                fact("QoS", s(&status["qosClass"]));
                let images: Vec<String> =
                    spec["containers"].as_array().into_iter().flatten().map(|c| s(&c["image"])).collect();
                fact("Images", images.join(", "));
            }
            "Node" => {
                let info = &status["nodeInfo"];
                fact("Kubelet", s(&info["kubeletVersion"]));
                fact("OS", s(&info["osImage"]));
                fact("Runtime", s(&info["containerRuntimeVersion"]));
                let ip = status["addresses"].as_array().into_iter().flatten().find(|a| a["type"] == "InternalIP");
                fact("IP", ip.map(|a| s(&a["address"])).unwrap_or_default());
                if spec["unschedulable"].as_bool() == Some(true) {
                    fact("Scheduling", "disabled (cordoned)".into());
                }
            }
            "Deployment" | "StatefulSet" | "ReplicaSet" => {
                let want = spec["replicas"].as_i64().unwrap_or(1);
                let ready = status["readyReplicas"].as_i64().unwrap_or(0);
                fact(
                    "Replicas",
                    format!("{ready}/{want} ready, {} updated", status["updatedReplicas"].as_i64().unwrap_or(0)),
                );
                fact("Strategy", s(&spec["strategy"]["type"]));
                let images: Vec<String> = spec["template"]["spec"]["containers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| s(&c["image"]))
                    .collect();
                fact("Images", images.join(", "));
            }
            "DaemonSet" => {
                fact(
                    "Pods",
                    format!(
                        "{}/{} ready",
                        status["numberReady"].as_i64().unwrap_or(0),
                        status["desiredNumberScheduled"].as_i64().unwrap_or(0)
                    ),
                );
            }
            "Service" => {
                fact("Type", s(&spec["type"]));
                fact("ClusterIP", s(&spec["clusterIP"]));
                let ports: Vec<String> = spec["ports"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| format!("{}→{}", p["port"], p["targetPort"].to_string().trim_matches('"')))
                    .collect();
                fact("Ports", ports.join(", "));
                if let Some(sel) = selector_of(kind, obj) {
                    fact("Selector", sel);
                }
            }
            "CronJob" => {
                fact("Schedule", s(&spec["schedule"]));
                fact("Suspended", spec["suspend"].as_bool().unwrap_or(false).to_string());
                fact("Last run", s(&status["lastScheduleTime"]));
            }
            "PersistentVolumeClaim" => {
                fact("Phase", s(&status["phase"]));
                fact("Volume", s(&spec["volumeName"]));
                fact("Size", s(&status["capacity"]["storage"]));
                fact("Class", s(&spec["storageClassName"]));
            }
            _ => {}
        }
        if let Some(labels) = meta["labels"].as_object() {
            let l: Vec<String> =
                labels.iter().take(4).map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default())).collect();
            fact("Labels", l.join(" "));
        }

        for c in status["conditions"].as_array().into_iter().flatten() {
            let why = [s(&c["reason"]), s(&c["message"])].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>();
            d.conditions.push((s(&c["type"]), s(&c["status"]), why.join(": ")));
        }
        for c in status["containerStatuses"].as_array().into_iter().flatten() {
            let st = &c["state"];
            let state = if st["running"].is_object() {
                "running".to_string()
            } else if st["waiting"].is_object() {
                format!("waiting: {}", s(&st["waiting"]["reason"]))
            } else if st["terminated"].is_object() {
                format!("terminated: {}", s(&st["terminated"]["reason"]))
            } else {
                "unknown".into()
            };
            d.containers.push((
                s(&c["name"]),
                c["ready"].as_bool().unwrap_or(false),
                c["restartCount"].as_i64().unwrap_or(0),
                state,
            ));
        }

        let mut evs: Vec<(Timestamp, &Value)> = events["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| Some((crate::events::event_time(e)?, e)))
            .collect();
        evs.sort_by_key(|e| std::cmp::Reverse(e.0));
        for (t, e) in evs.into_iter().take(8) {
            let count =
                Some(crate::events::event_count(e)).filter(|c| *c > 1).map(|c| format!(" (x{c})")).unwrap_or_default();
            d.events.push((
                age_string(t),
                s(&e["type"]),
                s(&e["reason"]),
                format!("{}{count}", s(&e["message"]).trim()),
            ));
        }
        d
    }
}

pub(crate) fn parse_time(s: &str) -> Option<Timestamp> {
    s.parse::<Timestamp>().ok()
}

/// Lines fetched when a log view opens without a time window.
pub const TAIL_LINES: i64 = 500;
/// Pods streamed at most for one workload's logs.
pub const MAX_LOG_PODS: usize = 20;

/// What a log view streams.
#[derive(Clone)]
pub struct LogSpec {
    pub ns: String,
    pub target: LogTarget,
    /// Every container rather than the default one.
    pub all_containers: bool,
    pub previous: bool,
    /// Only lines newer than this many seconds; `None` = the last [`TAIL_LINES`].
    pub since: Option<i64>,
}

impl LogSpec {
    /// Whether lines may carry a `[container]` or `[pod/container]` tag:
    /// every container of a pod, or a workload's pods.
    pub fn tagged(&self) -> bool {
        self.all_containers || matches!(self.target, LogTarget::Workload { .. })
    }
}

#[derive(Clone)]
pub enum LogTarget {
    /// One pod; `None` = its default container (or all, with `all_containers`).
    Pod { pod: String, container: Option<String> },
    /// Every pod a workload selects.
    Workload { res: Resource, name: String },
}

impl LogSpec {
    pub fn title(&self) -> String {
        let ns = &self.ns;
        let what = match &self.target {
            LogTarget::Pod { pod, container: Some(c) } => format!("{ns}/{pod}:{c}"),
            LogTarget::Pod { pod, container: None } if self.all_containers => format!("{ns}/{pod} (all containers)"),
            LogTarget::Pod { pod, container: None } => format!("{ns}/{pod}"),
            LogTarget::Workload { res, name } => format!("{} {ns}/{name}", res.kind),
        };
        if self.previous { format!("Logs(previous) {what}") } else { format!("Logs {what}") }
    }
}

/// Kinds whose pods can be found through a label selector.
pub fn has_pod_selector(kind: &str) -> bool {
    matches!(
        kind,
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" | "Service" | "ReplicationController"
    )
}

/// Split the RFC 3339 timestamp off a log line fetched with `timestamps=true`.
pub fn strip_timestamp(line: &str) -> &str {
    match line.split_once(' ') {
        Some((ts, rest)) if ts.len() >= 20 && ts.ends_with('Z') && ts.as_bytes()[0].is_ascii_digit() => rest,
        _ => line,
    }
}

/// Whether `name` is an executable on PATH.
pub fn on_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

/// The time a log line was written, from the timestamp `timestamps=true` adds.
/// Fractions vary in length (RFC 3339 nano trims zeros), so compare parsed
/// times, not strings.
pub fn log_time(line: &str) -> Option<Timestamp> {
    let (ts, _) = line.split_once(' ')?;
    ts.parse::<Timestamp>().ok()
}

/// Add `batch` to `lines` in time order. Each source's lines already arrive in
/// order, but several sources interleave by arrival, so merge the batch into
/// the tail it overlaps. Lines without a timestamp (stream errors) sort last.
pub fn merge_log_lines(lines: &mut Vec<String>, mut batch: Vec<String>) {
    let key = |l: &str| log_time(l).unwrap_or(Timestamp::MAX);
    batch.sort_by_cached_key(|l| key(l));
    let Some(first) = batch.first().map(|l| key(l)) else { return };
    // Fast path: the batch comes after everything shown.
    if lines.last().is_none_or(|l| key(l) <= first) {
        lines.extend(batch);
        return;
    }
    let mut start = lines.len();
    while start > 0 && key(&lines[start - 1]) > first {
        start -= 1;
    }
    let tail: Vec<String> = lines.drain(start..).collect();
    let (mut a, mut b) = (tail.into_iter().peekable(), batch.into_iter().peekable());
    loop {
        let take_a = match (a.peek(), b.peek()) {
            (Some(x), Some(y)) => key(x) <= key(y),
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        lines.push(if take_a { a.next() } else { b.next() }.unwrap_or_default());
    }
}

#[derive(Default)]
pub struct DrainResult {
    pub evicted: usize,
    /// DaemonSet and static pods, left in place.
    pub skipped: usize,
    pub failed: Vec<String>,
}

/// One log line from its bytes: without the `\r` of a CRLF ending, and read
/// lossily when it is not UTF-8.
fn log_line(mut bytes: Vec<u8>) -> String {
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// A pod's log without following, as text. `Api::logs` fails the whole
/// request when one byte is not UTF-8; this reads such bytes lossily.
pub async fn logs_text(api: &Api<Pod>, pod: &str, lp: &LogParams) -> kube::Result<String> {
    use futures::AsyncReadExt as _;
    let mut buf = Vec::new();
    Box::pin(api.log_stream(pod, lp).await?).read_to_end(&mut buf).await.map_err(kube::Error::ReadEvents)?;
    Ok(String::from_utf8(buf).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

pub fn short_error(e: kube::Error) -> String {
    match e {
        kube::Error::Api(s) => s.message.clone(),
        e => e.to_string(),
    }
}

/// One `key: value` entry of a decoded secret; multi-line values become a block.
fn decoded_entry(key: &str, value: &[u8]) -> String {
    match std::str::from_utf8(value) {
        Ok(s) if s.contains('\n') => {
            let body: String = s.trim_end_matches('\n').lines().map(|l| format!("  {l}\n")).collect();
            format!("{key}: |\n{body}")
        }
        Ok(s) => format!("{key}: {s}\n"),
        Err(_) => format!("{key}: <binary, {} bytes>\n", value.len()),
    }
}

/// The object's pod selector as a `labelSelector` query. A Service's or
/// ReplicationController's is a plain map; the others' is a LabelSelector,
/// whose `matchExpressions` count too: left out, the query would select the
/// pods of other workloads (a canary's beside the stable one's), and one with
/// only expressions would seem to have no selector.
pub fn selector_of(kind: &str, obj: &Value) -> Option<String> {
    let sel = &obj["spec"]["selector"];
    let query = match kind {
        "Service" | "ReplicationController" => sel
            .as_object()?
            .iter()
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(","),
        _ => {
            let sel: k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector =
                serde_json::from_value(sel.clone()).ok()?;
            crate::netpol::selector_query(Some(&sel))
        }
    };
    (!query.is_empty()).then_some(query)
}

/// The pod a Service's port-forward goes to: a running one, preferring one
/// that is Ready and not being deleted (as the Service itself would send
/// traffic), so a crash-looping or terminating pod is not picked while a
/// healthy one is there.
fn pick_forward_pod(pods: Vec<Pod>) -> Option<Pod> {
    let rank = |p: &Pod| {
        let ready = p
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"));
        let deleting = p.metadata.deletion_timestamp.is_some();
        (!deleting, ready)
    };
    pods.into_iter()
        .filter(|p| p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running"))
        .enumerate()
        // The best rank; the first listed among equals.
        .max_by_key(|(i, p)| (rank(p), std::cmp::Reverse(*i)))
        .map(|(_, p)| p)
}

/// The containers that serve a pod's ports: its containers, then its native
/// sidecars (init containers with `restartPolicy: Always`), whose named ports a
/// Service's targetPort reaches as the API server resolves it.
pub fn serving_containers(spec: &PodSpec) -> impl Iterator<Item = &Container> {
    let sidecars = spec.init_containers.iter().flatten().filter(|c| c.restart_policy.as_deref() == Some("Always"));
    spec.containers.iter().chain(sidecars)
}

/// Rows describing a pod's containers (init containers first).
pub fn container_rows(pod: &Value) -> TableData {
    let columns = ["NAME", "TYPE", "IMAGE", "READY", "STATE", "RESTARTS", "PORTS"]
        .iter()
        .map(|n| Column { name: n.to_string(), priority: 0 })
        .collect();
    let statuses = |key: &str| -> Vec<Value> { pod["status"][key].as_array().cloned().unwrap_or_default() };
    let mut rows = Vec::new();
    for (spec_key, status_key, typ) in
        [("initContainers", "initContainerStatuses", "init"), ("containers", "containerStatuses", "main")]
    {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_forward_picks_a_ready_pod() {
        let pod = |name: &str, phase: &str, ready: bool, deleting: bool| -> Pod {
            let mut v = serde_json::json!({
                "metadata": {"name": name},
                "status": {"phase": phase, "conditions": [{"type": "Ready", "status": if ready { "True" } else { "False" }}]},
            });
            if deleting {
                v["metadata"]["deletionTimestamp"] = "2026-12-20T00:00:00Z".into();
            }
            serde_json::from_value(v).unwrap()
        };
        let name = |p: Option<Pod>| p.and_then(|p| p.metadata.name);
        let pods = vec![
            pod("pending", "Pending", false, false),
            pod("crashing", "Running", false, false),
            pod("leaving", "Running", true, true),
            pod("ok-1", "Running", true, false),
            pod("ok-2", "Running", true, false),
        ];
        assert_eq!(name(pick_forward_pod(pods)), Some("ok-1".into()));
        // Only unready ones: still one that runs.
        let pods = vec![pod("pending", "Pending", true, false), pod("crashing", "Running", false, false)];
        assert_eq!(name(pick_forward_pod(pods)), Some("crashing".into()));
        assert_eq!(name(pick_forward_pod(vec![pod("pending", "Pending", true, false)])), None);
    }

    #[test]
    fn selectors_keep_their_expressions() {
        let svc = serde_json::json!({ "spec": { "selector": { "app": "web" } } });
        assert_eq!(selector_of("Service", &svc).as_deref(), Some("app=web"));
        let dep = serde_json::json!({ "spec": { "selector": {
            "matchLabels": { "app": "web" },
            "matchExpressions": [{ "key": "track", "operator": "NotIn", "values": ["canary"] }],
        } } });
        assert_eq!(selector_of("Deployment", &dep).as_deref(), Some("app=web,track notin (canary)"));
        let only = serde_json::json!({ "spec": { "selector": {
            "matchExpressions": [{ "key": "app", "operator": "In", "values": ["web", "api"] }],
        } } });
        assert_eq!(selector_of("StatefulSet", &only).as_deref(), Some("app in (web,api)"));
        assert_eq!(selector_of("Deployment", &serde_json::json!({ "spec": { "selector": {} } })), None);
        assert_eq!(selector_of("Service", &serde_json::json!({ "spec": {} })), None);
    }

    /// A list of `n` pods as Table pages of 2, with `fail` at a page index.
    fn pages(
        n: usize,
        fail: Option<(usize, bool)>,
    ) -> impl Fn(Option<String>, bool) -> std::future::Ready<std::result::Result<Value, PageError>> {
        move |cont: Option<String>, limit: bool| {
            let at: usize = cont.as_deref().map(|c| c.parse().unwrap()).unwrap_or(0);
            if let Some((page, gone)) = fail
                && limit
                && at / 2 == page
            {
                return std::future::ready(Err(if gone { PageError::Gone } else { PageError::Other(anyhow!("boom")) }));
            }
            let end = if limit { (at + 2).min(n) } else { n };
            let rows: Vec<Value> = (at..end)
                .map(|i| serde_json::json!({ "cells": [format!("p{i}")], "object": { "metadata": { "name": format!("p{i}"), "namespace": "ns" } } }))
                .collect();
            let mut meta = serde_json::json!({ "resourceVersion": if limit { "7" } else { "9" } });
            if limit && end < n {
                meta["continue"] = Value::from(end.to_string());
                meta["remainingItemCount"] = Value::from((n - end) as u64);
            }
            std::future::ready(Ok(serde_json::json!({
                "kind": "Table",
                "metadata": meta,
                "columnDefinitions": [{ "name": "Name", "priority": 0 }],
                "rows": rows,
            })))
        }
    }

    #[tokio::test]
    async fn lists_are_read_in_pages() {
        let seen = std::sync::Mutex::new(Vec::new());
        let r = read_pages(pages(5, None), |t: &TableData, first, left| {
            seen.lock().unwrap().push((t.rows.len(), first, left))
        })
        .await
        .unwrap();
        let names: Vec<_> = r.table.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["p0", "p1", "p2", "p3", "p4"]);
        assert_eq!(r.rv, "7", "the first page's version");
        assert_eq!(*seen.lock().unwrap(), [(2, true, Some(3)), (2, false, Some(1))], "each page but the last, alone");
        assert!(r.incomplete.is_none() && !r.restarted);

        // An expired token starts over once, whole.
        let r = read_pages(pages(5, Some((1, true))), |_: &TableData, _, _| {}).await.unwrap();
        assert_eq!((r.table.rows.len(), r.rv.as_str(), r.restarted), (5, "9", true));

        // Another error keeps the rows so far.
        let r = read_pages(pages(5, Some((1, false))), |_: &TableData, _, _| {}).await.unwrap();
        assert_eq!(r.table.rows.len(), 2);
        assert_eq!(r.incomplete.as_deref(), Some("boom"));

        // One page: no progress, no continue.
        let seen = std::sync::Mutex::new(0);
        let r = read_pages(pages(2, None), |_: &TableData, _, _| *seen.lock().unwrap() += 1).await.unwrap();
        assert_eq!((r.table.rows.len(), *seen.lock().unwrap()), (2, 0));
        // A first page that fails is an error.
        assert!(read_pages(pages(5, Some((0, false))), |_: &TableData, _, _| {}).await.is_err());

        // A server that repeats its token never ends the list: cut short.
        let repeat = |_: Option<String>, _: bool| {
            std::future::ready(Ok::<_, PageError>(serde_json::json!({
                "kind": "Table",
                "metadata": { "resourceVersion": "1", "continue": "same" },
                "columnDefinitions": [{ "name": "Name", "priority": 0 }],
                "rows": [{ "cells": ["x"], "object": { "metadata": { "name": "x" } } }],
            })))
        };
        let r = read_pages(repeat, |_: &TableData, _, _| {}).await.unwrap();
        assert_eq!((r.table.rows.len(), r.incomplete.is_some()), (1, true), "the first page only");

        // The token expired and the whole list failed too: the rows so far.
        let expired = pages(5, Some((1, true)));
        let flaky = move |cont: Option<String>, limit: bool| {
            if limit { expired(cont, limit) } else { std::future::ready(Err(PageError::Other(anyhow!("down")))) }
        };
        let r = read_pages(flaky, |_: &TableData, _, _| {}).await.unwrap();
        assert_eq!((r.table.rows.len(), r.incomplete.as_deref()), (2, Some("down")));
    }

    #[test]
    fn log_lines_read_any_bytes() {
        assert_eq!(log_line(b"plain".to_vec()), "plain");
        assert_eq!(log_line(b"crlf\r".to_vec()), "crlf");
        // Latin-1 "café": read lossily instead of failing the stream.
        assert_eq!(log_line(b"caf\xe9".to_vec()), "caf\u{fffd}");
    }

    #[test]
    fn retries_only_what_is_safe() {
        use http::{Method, StatusCode};
        assert!(retryable(&Method::GET, StatusCode::TOO_MANY_REQUESTS));
        assert!(retryable(&Method::POST, StatusCode::TOO_MANY_REQUESTS), "429: not processed");
        assert!(retryable(&Method::GET, StatusCode::SERVICE_UNAVAILABLE));
        assert!(!retryable(&Method::POST, StatusCode::SERVICE_UNAVAILABLE), "a write may have been applied");
        assert!(!retryable(&Method::GET, StatusCode::GATEWAY_TIMEOUT), "504 comes after a minute");
        assert!(!retryable(&Method::GET, StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[test]
    fn namespace_sets() {
        assert_eq!(namespace_set("a, b ,a,,c").unwrap(), "a,b,c");
        assert_eq!(namespace_set("prod").unwrap(), "prod");
        assert!(namespace_set(" , ").is_err());
        assert!(namespace_set("a,-n").is_err());
        let many: Vec<String> = (0..21).map(|i| format!("n{i}")).collect();
        assert!(namespace_set(&many.join(",")).is_err());
        assert!(namespace_set(&many[..20].join(",")).is_ok());
        assert_eq!(namespaces(Some("a,b")), ["a", "b"]);
        let t = |ns: &str| TableData {
            columns: vec![Column { name: "NAME".into(), priority: 0 }],
            rows: vec![Row {
                name: "x".into(),
                namespace: Some(ns.into()),
                cells: vec!["x".into()],
                ..Default::default()
            }],
        };
        let (m, failed) =
            merge_lists(&["a", "b", "c"], vec![Ok(t("a")), Err(anyhow!("forbidden")), Ok(t("c"))]).unwrap();
        assert_eq!(m.columns[0].name, "NAMESPACE");
        assert_eq!(m.rows.iter().map(|r| r.cells[0].as_str()).collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(failed, ["b: forbidden"]);
        let all = merge_lists(&["a", "b"], vec![Err(anyhow!("x")), Err(anyhow!("y"))]).unwrap_err().to_string();
        assert_eq!(all, "a: x; b: y");
        assert!(namespaces(None).is_empty());
    }

    #[tokio::test]
    async fn child_output_is_capped() {
        let sh = |c: &str| vec!["sh".to_string(), "-c".to_string(), c.to_string()];
        let o = output_capped_at(&sh("echo hi; echo err >&2"), 1024).await.unwrap();
        assert_eq!((o.stdout.as_slice(), o.stderr.as_slice()), (&b"hi\n"[..], &b"err\n"[..]));
        // Endless output: cut, and the child is killed instead of hanging,
        // also when the writer is a grandchild (`; true` keeps sh from exec'ing
        // yes, as dash on Linux never does).
        for script in ["yes", "yes; true"] {
            let o = tokio::time::timeout(std::time::Duration::from_secs(10), output_capped_at(&sh(script), 4096))
                .await
                .expect("endless output must not hang")
                .unwrap();
            assert!(o.stdout.starts_with(b"y\ny\n") && String::from_utf8_lossy(&o.stdout).ends_with("[output cut]\n"));
            // Under `; true` the shell may end by itself, with success, when
            // yes gets SIGPIPE before the kill arrives.
            assert!(script != "yes" || !o.status.success());
        }
    }

    #[test]
    fn escapes_names_in_paths() {
        let roles = Resource::new("roles", "Role", "rbac.authorization.k8s.io", "v1", true, &[]);
        // `?` would start the query string, so the API server would see `ns-admin`.
        assert_eq!(
            roles.object_path(Some("team"), "ns-admin?"),
            "/apis/rbac.authorization.k8s.io/v1/namespaces/team/roles/ns-admin%3F"
        );
        assert_eq!(
            roles.object_path(Some("team"), "a#b"),
            "/apis/rbac.authorization.k8s.io/v1/namespaces/team/roles/a%23b"
        );
        assert_eq!(
            roles.object_path(Some("team"), "web-1.x"),
            "/apis/rbac.authorization.k8s.io/v1/namespaces/team/roles/web-1.x"
        );
    }

    #[test]
    fn refuses_names_that_reach_the_collection() {
        let pods = Resource::new("pods", "Pod", "", "v1", true, &[]);
        // `.../pods/` is the collection: a DELETE there removes every pod.
        for name in ["", " ", ".", ".."] {
            assert!(pods.one_path(Some("prod"), name).is_err(), "{name:?}");
        }
        assert_eq!(pods.one_path(Some("prod"), "web-1").unwrap(), "/api/v1/namespaces/prod/pods/web-1");
    }

    #[test]
    fn parses_port_pairs() {
        assert_eq!(parse_port_pairs("8080:80, 9090").unwrap(), [(8080, 80), (9090, 9090)]);
        assert_eq!(parse_port_pairs(" 3000:3000 ").unwrap(), [(3000, 3000)]);
        assert!(parse_port_pairs("http").is_err());
        assert!(parse_port_pairs("0:80").is_err());
    }

    #[test]
    fn merges_logs_by_time() {
        let mut lines =
            vec!["2026-01-01T00:00:01.5Z [a] one".to_string(), "2026-01-01T00:00:03Z [a] three".to_string()];
        // A second source's backlog arrives after the first's.
        merge_log_lines(
            &mut lines,
            vec![
                "2026-01-01T00:00:00.25Z [b] zero".into(),
                "2026-01-01T00:00:01.123456789Z [b] one-ish".into(),
                "2026-01-01T00:00:02Z [b] two".into(),
            ],
        );
        merge_log_lines(&mut lines, vec!["[b] -- stream closed --".into()]);
        merge_log_lines(&mut lines, vec!["2026-01-01T00:00:04Z [a] four".into()]);
        let msgs: Vec<&str> = lines.iter().map(|l| l.rsplit("] ").next().unwrap()).collect();
        assert_eq!(msgs, ["zero", "one-ish", "one", "two", "three", "four", "-- stream closed --"]);
    }

    #[test]
    fn strips_log_timestamps() {
        assert_eq!(strip_timestamp("2026-12-04T00:01:11.123456789Z hello world"), "hello world");
        assert_eq!(strip_timestamp("2026-12-04T00:01:11Z [app] x"), "[app] x");
        // Not a timestamp: left alone.
        assert_eq!(strip_timestamp("hello world"), "hello world");
        assert_eq!(strip_timestamp("[app] -- stream error --"), "[app] -- stream error --");
    }

    #[test]
    fn decodes_secret_entries() {
        assert_eq!(decoded_entry("user", b"admin"), "user: admin\n");
        assert_eq!(decoded_entry("cert", b"line1\nline2\n"), "cert: |\n  line1\n  line2\n");
        assert_eq!(decoded_entry("key", &[0xff, 0xfe, 0x00]), "key: <binary, 3 bytes>\n");
    }

    #[test]
    fn pod_details() {
        let pod = serde_json::json!({
            "metadata": {"name": "web-1", "ownerReferences": [{"kind": "ReplicaSet", "name": "web-6c7"}]},
            "spec": {"nodeName": "n1", "containers": [{"name": "app", "image": "nginx:1.27"}]},
            "status": {
                "podIP": "10.0.0.5",
                "conditions": [{"type": "Ready", "status": "False", "reason": "ContainersNotReady"}],
                "containerStatuses": [{"name": "app", "ready": false, "restartCount": 4,
                    "state": {"waiting": {"reason": "CrashLoopBackOff"}}}]
            }
        });
        let events = serde_json::json!({"items": [
            {"type": "Normal", "reason": "Pulled", "message": "pulled", "lastTimestamp": "2026-01-01T00:00:00Z"},
            {"type": "Warning", "reason": "BackOff", "message": "back-off", "count": 7, "lastTimestamp": "2026-01-02T00:00:00Z"}
        ]});
        let d = Details::from_json("Pod", &pod, &events);
        assert!(d.facts.contains(&("Owner".into(), "ReplicaSet/web-6c7".into())));
        assert!(d.facts.contains(&("Images".into(), "nginx:1.27".into())));
        assert_eq!(d.conditions[0], ("Ready".into(), "False".into(), "ContainersNotReady".into()));
        assert_eq!(d.containers[0], ("app".into(), false, 4, "waiting: CrashLoopBackOff".into()));
        // Newest first, repeat count shown.
        assert_eq!(d.events[0].2, "BackOff");
        assert_eq!(d.events[0].3, "back-off (x7)");
    }

    #[test]
    fn escapes_selectors() {
        assert_eq!(
            url_escape("involvedObject.name=a,involvedObject.kind=Pod"),
            "involvedObject.name%3Da%2CinvolvedObject.kind%3DPod"
        );
    }

    #[test]
    fn log_titles() {
        let spec = LogSpec {
            ns: "default".into(),
            target: LogTarget::Pod { pod: "web-1".into(), container: None },
            all_containers: true,
            previous: false,
            since: None,
        };
        assert_eq!(spec.title(), "Logs default/web-1 (all containers)");
    }
}
