//! Changes made from the page: every action the terminal UI offers on an
//! object, with the kubectl command that does the same. Every one of them is
//! refused in read-only mode, as `App::denied` refuses them in the terminal.

use axum::{Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, S, bad, find_resource, ns_param};
use crate::{
    containers,
    explain::{self, Cmds, Item, note, q},
    gitops,
    k8s::{Kube, Resource},
};

/// Kinds a rolling restart applies to.
pub fn restartable(kind: &str) -> bool {
    matches!(kind, "Deployment" | "StatefulSet" | "DaemonSet")
}

/// Kinds with a `/scale` subresource podlight offers.
pub fn scalable(kind: &str) -> bool {
    matches!(kind, "Deployment" | "StatefulSet" | "ReplicaSet" | "ReplicationController")
}

/// ConfigMaps and Secrets: the kinds whose data the Data tab edits.
pub fn data_kind(res: &Resource) -> bool {
    crate::data::editable(res)
}

/// Refuse a change in read-only mode.
pub fn writable(readonly: bool) -> Result<(), ApiError> {
    if readonly {
        return Err(ApiError(StatusCode::FORBIDDEN, "read-only mode: changes are disabled (--readonly)".into()));
    }
    Ok(())
}

#[derive(Deserialize, Default)]
pub struct ActionBody {
    pub verb: String,
    pub res: String,
    pub ns: Option<String>,
    pub name: String,
    pub replicas: Option<i64>,
    /// `name=image, ...` for `image`, `name: cpu=…` lines for `resources`,
    /// the object's YAML for `apply`.
    pub text: Option<String>,
    /// Token lifetime for `kubeconfig`.
    pub hours: Option<i64>,
    /// `edit-data`: the resourceVersion the page read the data at.
    pub version: Option<String>,
}

/// Whether `verb` applies to `kind` (the page offers only these).
pub fn applies(verb: &str, res: &Resource) -> bool {
    let kind = res.kind.as_str();
    if gitops::Verb::parse(verb).is_some() && gitops::Kind::of(&res.group, kind).is_some() {
        return true;
    }
    match verb {
        "delete" => res.can("delete"),
        "kill" => kind == "Pod" && res.can("delete"),
        "apply" => res.can("update"),
        "scale" => scalable(kind),
        "restart" => restartable(kind),
        "rollback" => matches!(kind, "Deployment" | "ReplicaSet"),
        "image" | "resources" => containers::editable(kind),
        "cordon" | "uncordon" | "drain" => kind == "Node",
        "trigger" | "suspend" | "resume" => kind == "CronJob",
        "finalize" => res.can("patch"),
        "kubeconfig" => kind == "ServiceAccount",
        "edit-data" => data_kind(res),
        _ => false,
    }
}

/// The kubectl command that does what `verb` does.
pub fn kubectl(c: &Cmds, verb: &str, res: &Resource, ns: Option<&str>, name: &str) -> Vec<Item> {
    let r = res.kubectl_name();
    let n = q(name);
    let nsf = explain::ns_flag(res.namespaced, ns);
    let single = &res.singular;
    if let Some((verb, kind)) = gitops::Verb::parse(verb).zip(gitops::Kind::of(&res.group, &res.kind)) {
        return gitops::explain_action(c, kind, ns.unwrap_or_default(), name, verb);
    }
    match verb {
        "delete" => vec![c.kubectl(&format!("delete {r} {n}{nsf}"))],
        "kill" => vec![c.kubectl(&format!("delete {r} {n}{nsf} --force --grace-period=0"))],
        "apply" => vec![
            note("The page sends the edited object back whole (PUT); a change made since you loaded it is refused:"),
            c.kubectl(&format!("edit {r} {n}{nsf}")),
        ],
        "scale" => vec![c.kubectl(&format!("scale {r} {n}{nsf} --replicas=N"))],
        "restart" => vec![c.kubectl(&format!("rollout restart {single}/{n}{nsf}"))],
        "rollback" if res.kind == "ReplicaSet" => vec![
            note("The owning Deployment gets this ReplicaSet's pod template back:"),
            c.kubectl(&format!("rollout undo deployment/OWNER{nsf} --to-revision=REVISION_OF_{n}")),
        ],
        "rollback" => vec![c.kubectl(&format!("rollout undo deployment/{n}{nsf}"))],
        "image" => vec![c.kubectl(&format!("set image {single}/{n}{nsf} CONTAINER=IMAGE"))],
        "resources" if res.kind == "Pod" => vec![
            note("A pod is resized in place, through its resize subresource:"),
            c.kubectl(&format!(
                "patch pod {n}{nsf} --subresource resize -p {}",
                q(r#"{"spec":{"containers":[{"name":"CONTAINER","resources":{...}}]}}"#)
            )),
        ],
        "resources" => {
            vec![
                c.kubectl(&format!(
                    "set resources {single}/{n}{nsf} -c CONTAINER --requests=cpu=…,memory=… --limits=…"
                )),
            ]
        }
        "cordon" | "uncordon" => vec![c.kubectl(&format!("{verb} {n}"))],
        "drain" => vec![c.kubectl(&format!("drain {n} --ignore-daemonsets --delete-emptydir-data --force"))],
        "trigger" => vec![c.kubectl(&format!("create job --from=cronjob/{n} {}-manual{nsf}", name))],
        "suspend" | "resume" => vec![c.kubectl(&format!(
            "patch cronjob {n}{nsf} -p {}",
            q(&format!(r#"{{"spec":{{"suspend":{}}}}}"#, verb == "suspend"))
        ))],
        "finalize" => vec![
            note("Removes the finalizers of an object that is being deleted, so the deletion completes:"),
            c.kubectl(&format!("patch {r} {n}{nsf} --type=merge -p {}", q(r#"{"metadata":{"finalizers":null}}"#))),
        ],
        "edit-data" => vec![
            note(
                "Only the changed keys are sent, as a merge patch with the resourceVersion read (refused if the object changed meanwhile); the nearest kubectl:",
            ),
            c.kubectl(&format!(
                "patch {r} {n}{nsf} --type merge -p {}",
                q(&format!(
                    r#"{{"data":{{"KEY":"{}","REMOVED":null}}}}"#,
                    if res.kind == "Secret" { "BASE64" } else { "VALUE" }
                ))
            )),
        ],
        "kubeconfig" => vec![
            note("A token from the TokenRequest API, put in a kubeconfig for this cluster:"),
            c.kubectl(&format!("create token {n}{nsf} --duration=HOURSh")),
        ],
        _ => vec![],
    }
}

pub async fn action(State(srv): S, Json(b): Json<ActionBody>) -> ApiResult {
    writable(srv.readonly)?;
    let c = srv.current().await;
    let res = find_resource(&c.resources, &b.res).ok_or_else(|| bad(format!("unknown resource {:?}", b.res)))?;
    Ok(Json(run(&c.kube, &res, &b).await?))
}

/// Run `b.verb` on the object; the answer has a `message`. The caller checks read-only mode.
pub async fn run(k: &Kube, res: &Resource, b: &ActionBody) -> Result<Value, ApiError> {
    let res = res.clone();
    if !applies(&b.verb, &res) {
        return Err(bad(format!("{} does not apply to {}", b.verb, res.kind)));
    }
    let ns = ns_param(&b.ns).filter(|_| res.namespaced);
    let ns = ns.as_deref();
    let name = b.name.as_str();
    if res.namespaced && ns.is_none() {
        return Err(bad("missing namespace"));
    }
    let what = format!("{} {}{name}", res.kind, ns.map(|n| format!("{n}/")).unwrap_or_default());
    let text = || b.text.as_deref().filter(|t| !t.trim().is_empty()).ok_or_else(|| bad("nothing given"));
    if let Some((verb, kind)) = gitops::Verb::parse(&b.verb).zip(gitops::Kind::of(&res.group, &res.kind)) {
        let message =
            gitops::act(k, kind, ns.unwrap_or_default(), name, verb).await.map_err(|e| bad(format!("{e:#}")))?;
        return Ok(json!({ "message": message }));
    }
    let out = match b.verb.as_str() {
        "delete" => {
            k.delete(&res, ns, name).await?;
            json!({ "message": format!("Deleted {what}") })
        }
        "kill" => {
            k.kill_pod(ns.unwrap_or_default(), name).await?;
            json!({ "message": format!("Killed {what}") })
        }
        "scale" => {
            let n = b.replicas.filter(|n| *n >= 0).ok_or_else(|| bad("replicas must be 0 or more"))?;
            k.scale(&res, ns, name, n).await?;
            json!({ "message": format!("Scaled {what} to {n}") })
        }
        "restart" => {
            k.restart(&res, ns, name).await?;
            json!({ "message": format!("Restarted {what}") })
        }
        "rollback" => {
            let ns = ns.unwrap_or_default();
            let (deploy, rs) = if res.kind == "Deployment" { (Some(name), None) } else { (None, Some(name)) };
            let (d, rev) = k.rollout_undo(ns, deploy, rs).await?;
            json!({ "message": format!("Rolled back Deployment {d} to revision {rev}") })
        }
        "image" | "resources" => {
            let image = b.verb == "image";
            let obj = k.get_json(&res, ns, name).await?;
            let names = containers::container_names(&obj, &res.kind);
            let patches = if image {
                containers::parse_images(text()?, &names)
            } else {
                containers::parse_resources(text()?, &names)
            }
            .map_err(|e| bad(e.to_string()))?;
            containers::patch(k, &res, ns, name, patches, !image).await?;
            json!({ "message": format!("Updated the {} of {what}", b.verb) })
        }
        "cordon" | "uncordon" => {
            k.cordon(name, b.verb == "cordon").await?;
            json!({ "message": format!("{} {name}", if b.verb == "cordon" { "Cordoned" } else { "Uncordoned" }) })
        }
        "drain" => {
            let r = k.drain(name).await?;
            let mut msg = format!("Drained {name}: {} evicted, {} DaemonSet/static pods left", r.evicted, r.skipped);
            if !r.failed.is_empty() {
                msg =
                    format!("Drain {name}: {} evicted, {} refused: {}", r.evicted, r.failed.len(), r.failed.join("; "));
            }
            json!({ "message": msg, "warn": !r.failed.is_empty() })
        }
        "trigger" => {
            let job = k.trigger_cronjob(ns.unwrap_or_default(), name).await?;
            json!({ "message": format!("Created Job {job} from CronJob {name}") })
        }
        "suspend" | "resume" => {
            k.suspend_cronjob(ns.unwrap_or_default(), name, b.verb == "suspend").await?;
            json!({ "message": format!("{} CronJob {name}", if b.verb == "suspend" { "Suspended" } else { "Resumed" }) })
        }
        "finalize" => {
            let removed = k.force_finalize(&res, ns, name).await?;
            json!({ "message": format!("Removed the finalizers of {what}: {}", removed.join(", ")) })
        }
        "kubeconfig" => {
            let hours = b.hours.filter(|h| (1..=24 * 365).contains(h)).ok_or_else(|| bad("hours must be 1 to 8760"))?;
            let ns = ns.unwrap_or_default();
            let yaml = k.sa_kubeconfig(ns, name, hours).await?;
            json!({
                "message": format!("Kubeconfig for {ns}/{name}, valid {hours}h"),
                "file": format!("kubeconfig-{}-{ns}-{name}.yaml", k.cluster),
                "yaml": yaml,
            })
        }
        "edit-data" => {
            // The whole data as the page has it now (a YAML or JSON mapping), sent
            // as changes to what the page read: an empty mapping removes every key.
            let version = b.version.as_deref().filter(|v| !v.is_empty()).ok_or_else(|| bad("missing version"))?;
            // No text is not "remove every key": the page always sends a mapping (`{}` for none).
            let text = b.text.as_deref().filter(|t| !t.trim().is_empty()).ok_or_else(|| bad("missing text"))?;
            // Parsed on a blocking thread, so a slow text does not hold an async worker.
            let owned = text.to_string();
            let new = tokio::task::spawn_blocking(move || crate::data::parse(&owned))
                .await
                .map_err(|e| bad(e.to_string()))?
                .map_err(|e| bad(e.to_string()))?;
            let mut d = crate::data::load(k, res.kind == "Secret", ns.unwrap_or_default(), name).await?;
            if d.resource_version != version {
                return Err(ApiError(
                    StatusCode::CONFLICT,
                    format!("{what} changed since you loaded it: reload, then edit again"),
                ));
            }
            // The API server checks it again, for a change made between the two requests.
            d.resource_version = version.to_string();
            let message = crate::data::apply(k, &d, &new).await.map_err(|e| bad(format!("{e:#}")))?;
            json!({ "message": message })
        }
        "apply" => {
            put_yaml(k, &res, ns, name, text()?).await?;
            json!({ "message": format!("Saved {what}") })
        }
        other => return Err(bad(format!("unknown action {other:?}"))),
    };
    Ok(out)
}

#[derive(Deserialize)]
pub struct NodeQuery {
    #[serde(default)]
    name: String,
}

/// What a drain of a node would do (`/api/drain`); only reads.
pub async fn drain_check(State(srv): S, axum::extract::Query(b): axum::extract::Query<NodeQuery>) -> ApiResult {
    if b.name.is_empty() {
        return Err(bad("missing name"));
    }
    let kube = srv.current().await.kube;
    let c = Cmds { context: &kube.context };
    super::note_read(&kube.context, &format!("drain check {}", b.name), &crate::drain::explain(&c, &b.name));
    let r = crate::drain::run(&kube, &b.name).await?;
    let (severity, verdict) = r.verdict();
    Ok(Json(json!({ "severity": severity, "verdict": verdict, "text": r.render(), "report": r })))
}

/// The current images or resources, in the form `image` / `resources` take.
pub async fn containers_text(State(srv): S, axum::extract::Query(b): axum::extract::Query<ActionBody>) -> ApiResult {
    let c = srv.current().await;
    let res = find_resource(&c.resources, &b.res).ok_or_else(|| bad(format!("unknown resource {:?}", b.res)))?;
    if !containers::editable(&res.kind) {
        return Err(bad(format!("{} has no containers to edit", res.kind)));
    }
    let ns = ns_param(&b.ns).filter(|_| res.namespaced);
    let obj = c.kube.get_json(&res, ns.as_deref(), &b.name).await?;
    if b.verb == "image" {
        return Ok(Json(json!({ "text": containers::images_text(&obj, &res.kind) })));
    }
    // The resources form: a row per container, and the steps `+`/`-` move through.
    Ok(Json(json!({
        "text": containers::resources_text(&obj, &res.kind),
        "rows": containers::resource_rows(&obj, &res.kind),
        "whole": containers::whole_pod(&obj, &res.kind),
        "steps": { "cpu": containers::CPU_STEPS, "mem": containers::MEM_STEPS },
    })))
}

/// The page's edited YAML must still be this object: same kind, name and namespace.
fn check_edit(res: &Resource, ns: Option<&str>, name: &str, obj: &Value) -> Result<(), String> {
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let api_version = if res.group.is_empty() { res.version.clone() } else { format!("{}/{}", res.group, res.version) };
    if s(&obj["kind"]) != res.kind {
        return Err(format!("kind must stay {}", res.kind));
    }
    if s(&obj["apiVersion"]) != api_version {
        return Err(format!("apiVersion must stay {api_version}"));
    }
    if s(&obj["metadata"]["name"]) != name {
        return Err(format!("metadata.name must stay {name}"));
    }
    let obj_ns = obj["metadata"]["namespace"].as_str();
    if res.namespaced && obj_ns.is_some_and(|n| Some(n) != ns) {
        return Err(format!("metadata.namespace must stay {}", ns.unwrap_or_default()));
    }
    if obj["metadata"]["resourceVersion"].as_str().is_none_or(str::is_empty) {
        return Err("keep metadata.resourceVersion: it is how a change made meanwhile is caught".into());
    }
    Ok(())
}

pub async fn put_yaml(k: &Kube, res: &Resource, ns: Option<&str>, name: &str, yaml: &str) -> Result<(), ApiError> {
    // Parsed on a blocking thread, so a slow text does not hold an async worker.
    let text = yaml.to_string();
    let obj: Value = tokio::task::spawn_blocking(move || crate::yamlsafe::from_str(&text))
        .await
        .map_err(|e| bad(e.to_string()))?
        .map_err(bad)?;
    check_edit(res, ns, name, &obj).map_err(bad)?;
    let req = http::Request::put(res.one_path(ns, name).map_err(|e| bad(e.to_string()))?)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&obj).map_err(|e| bad(e.to_string()))?)
        .map_err(|e| bad(e.to_string()))?;
    match k.client.request_text(req).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 409 => Err(ApiError(
            StatusCode::CONFLICT,
            format!("{} {name} changed since you loaded it: reload, then edit again ({})", res.kind, e.message),
        )),
        Err(e) => Err(ApiError(StatusCode::BAD_GATEWAY, e.to_string())),
    }
}

/// `what=action&verb=…`: the kubectl command behind an action, for its confirm.
pub fn explain(c: &Cmds, verb: &str, res: &Resource, ns: Option<&str>, name: &str) -> (String, Vec<Item>) {
    (format!("{verb} {} {name}", res.kind), kubectl(c, verb, res, ns, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::k8s::builtin_resources;

    fn res(kind: &str) -> Resource {
        builtin_resources().into_iter().find(|r| r.kind == kind).unwrap()
    }

    #[test]
    fn verbs_by_kind() {
        assert!(applies("rollback", &res("Deployment")) && !applies("rollback", &res("StatefulSet")));
        assert!(applies("drain", &res("Node")) && !applies("drain", &res("Pod")));
        assert!(applies("trigger", &res("CronJob")) && !applies("suspend", &res("Job")));
        assert!(applies("image", &res("Pod")) && !applies("image", &res("ConfigMap")));
        assert!(applies("kubeconfig", &res("ServiceAccount")));
        assert!(applies("edit-data", &res("ConfigMap")) && applies("edit-data", &res("Secret")));
        assert!(!applies("edit-data", &res("Pod")));
        assert!(!applies("nope", &res("Pod")));
        assert!(restartable("Deployment") && !restartable("Pod"));
        assert!(scalable("StatefulSet") && !scalable("DaemonSet"));
    }

    #[test]
    fn edits_keep_identity() {
        let d = res("Deployment");
        let obj = |kind: &str, name: &str, ns: &str, rv: &str| json!({"apiVersion": "apps/v1", "kind": kind, "metadata": {"name": name, "namespace": ns, "resourceVersion": rv}});
        assert!(check_edit(&d, Some("a"), "web", &obj("Deployment", "web", "a", "7")).is_ok());
        assert!(check_edit(&d, Some("a"), "web", &obj("Deployment", "other", "a", "7")).is_err());
        assert!(check_edit(&d, Some("a"), "web", &obj("Deployment", "web", "b", "7")).is_err());
        assert!(check_edit(&d, Some("a"), "web", &obj("StatefulSet", "web", "a", "7")).is_err());
        assert!(check_edit(&d, Some("a"), "web", &obj("Deployment", "web", "a", "")).is_err());
    }

    #[test]
    fn explains_each_verb() {
        let c = Cmds { context: "kind" };
        for (verb, kind) in [
            ("delete", "Pod"),
            ("kill", "Pod"),
            ("drain", "Node"),
            ("suspend", "CronJob"),
            ("kubeconfig", "ServiceAccount"),
            ("edit-data", "Secret"),
        ] {
            let items = kubectl(&c, verb, &res(kind), Some("a"), "x");
            assert!(items.iter().any(|i| matches!(i, Item::Cmd(_))), "{verb}");
        }
    }
}
