//! A built-in `describe`, for when kubectl is not installed: the object's
//! metadata, a section per well-known kind (pods, workloads, services, nodes),
//! spec and status for anything else, and its events.

use jiff::Timestamp;
use serde_json::Value;

use crate::k8s::{age_string, parse_time};

fn s(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

/// Lines of `key: value` pairs, aligned like kubectl.
struct Out {
    lines: Vec<String>,
}

impl Out {
    fn field(&mut self, indent: usize, key: &str, value: impl AsRef<str>) {
        let pad = " ".repeat(indent);
        let key = format!("{key}:");
        let w = 22usize.saturating_sub(indent).max(key.len() + 1);
        self.lines.push(format!("{pad}{key:<w$}{}", value.as_ref()).trim_end().to_string());
    }

    /// A field whose value is a map, one `k=v` per line.
    fn map(&mut self, indent: usize, key: &str, m: &Value) {
        let pairs: Vec<String> =
            m.as_object().map(|o| o.iter().map(|(k, v)| format!("{k}={}", s(v))).collect()).unwrap_or_default();
        if pairs.is_empty() {
            return self.field(indent, key, "<none>");
        }
        self.field(indent, key, &pairs[0]);
        let w = 22usize.max(indent + key.len() + 2);
        for p in &pairs[1..] {
            self.lines.push(format!("{}{p}", " ".repeat(w)));
        }
    }

    fn blank(&mut self) {
        self.lines.push(String::new());
    }

    fn head(&mut self, indent: usize, title: &str) {
        self.lines.push(format!("{}{title}:", " ".repeat(indent)));
    }

    /// A small table with a header row.
    fn table(&mut self, indent: usize, header: &[&str], rows: Vec<Vec<String>>) {
        let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
        for r in &rows {
            for (i, c) in r.iter().enumerate() {
                widths[i] = widths[i].max(c.chars().count());
            }
        }
        let line = |cells: Vec<String>| {
            let mut out = " ".repeat(indent);
            for (i, c) in cells.iter().enumerate() {
                if i + 1 == cells.len() {
                    out.push_str(c);
                } else {
                    out.push_str(&format!("{c:<w$}  ", w = widths[i]));
                }
            }
            out.trim_end().to_string()
        };
        self.lines.push(line(header.iter().map(|h| h.to_string()).collect()));
        self.lines.push(line(widths.iter().map(|w| "-".repeat(*w)).collect()));
        for r in rows {
            self.lines.push(line(r));
        }
    }

    /// Any JSON value as indented YAML-ish text.
    fn value(&mut self, indent: usize, key: &str, v: &Value) {
        let pad = " ".repeat(indent);
        match v {
            Value::Object(o) if o.is_empty() => self.lines.push(format!("{pad}{key}: {{}}")),
            Value::Object(o) => {
                self.lines.push(format!("{pad}{key}:"));
                for (k, v) in o {
                    self.value(indent + 2, k, v);
                }
            }
            Value::Array(a) if a.is_empty() => self.lines.push(format!("{pad}{key}: []")),
            Value::Array(a) if a.iter().all(|x| !x.is_object() && !x.is_array()) => {
                self.lines.push(format!("{pad}{key}: {}", a.iter().map(s).collect::<Vec<_>>().join(", ")))
            }
            Value::Array(a) => {
                self.lines.push(format!("{pad}{key}:"));
                for (i, x) in a.iter().enumerate() {
                    self.value(indent + 2, &format!("[{i}]"), x);
                }
            }
            v => self.lines.push(format!("{pad}{key}: {}", s(v))),
        }
    }
}

fn when(v: &Value) -> String {
    match v.as_str().and_then(parse_time) {
        Some(t) => format!("{} ({} ago)", t.strftime("%a, %d %b %Y %H:%M:%S %z"), age_string(t)),
        None => "<unknown>".into(),
    }
}

/// The size of a base64 value once decoded, as kubectl's describe gives it:
/// the `=` padding at its end holds no data.
fn decoded_len(b64: &str) -> usize {
    let b64 = b64.trim_end();
    let pad = b64.bytes().rev().take_while(|b| *b == b'=').count().min(2);
    (b64.len() * 3 / 4).saturating_sub(pad)
}

fn containers(out: &mut Out, title: &str, specs: &Value, statuses: &Value) {
    let Some(list) = specs.as_array().filter(|l| !l.is_empty()) else { return };
    out.head(0, title);
    for c in list {
        let name = s(&c["name"]);
        let st = statuses.as_array().and_then(|a| a.iter().find(|x| x["name"] == name.as_str()));
        out.head(2, &name);
        out.field(4, "Image", s(&c["image"]));
        if let Some(cmd) = c["command"].as_array() {
            out.field(4, "Command", cmd.iter().map(s).collect::<Vec<_>>().join(" "));
        }
        if let Some(args) = c["args"].as_array() {
            out.field(4, "Args", args.iter().map(s).collect::<Vec<_>>().join(" "));
        }
        let ports: Vec<String> = c["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| format!("{}/{}", s(&p["containerPort"]), p["protocol"].as_str().unwrap_or("TCP")))
            .collect();
        if !ports.is_empty() {
            out.field(4, "Ports", ports.join(", "));
        }
        if let Some(st) = st {
            let state = st["state"].as_object().and_then(|o| o.iter().next());
            if let Some((phase, detail)) = state {
                let mut text = phase[..1].to_uppercase() + &phase[1..];
                if let Some(r) = detail["reason"].as_str() {
                    text = format!("{text} ({r})");
                }
                out.field(4, "State", text);
                if detail["startedAt"].is_string() {
                    out.field(6, "Started", when(&detail["startedAt"]));
                }
                if let Some(code) = detail["exitCode"].as_i64() {
                    out.field(6, "Exit Code", code.to_string());
                }
            }
            if let Some((_, last)) = st["lastState"].as_object().and_then(|o| o.iter().next()) {
                let reason = last["reason"].as_str().unwrap_or("Terminated");
                out.field(4, "Last State", format!("{reason}, exit code {}", s(&last["exitCode"])));
            }
            out.field(4, "Ready", s(&st["ready"]));
            out.field(4, "Restart Count", s(&st["restartCount"]));
        }
        for which in ["limits", "requests"] {
            let r = &c["resources"][which];
            if r.as_object().is_some_and(|o| !o.is_empty()) {
                let title = which[..1].to_uppercase() + &which[1..];
                out.map(4, &title, r);
            }
        }
        for (key, probe) in
            [("Liveness", "livenessProbe"), ("Readiness", "readinessProbe"), ("Startup", "startupProbe")]
        {
            let p = &c[probe];
            if p.is_object() {
                let how = if p["httpGet"].is_object() {
                    format!("http-get {}:{}", s(&p["httpGet"]["path"]), s(&p["httpGet"]["port"]))
                } else if p["tcpSocket"].is_object() {
                    format!("tcp-socket :{}", s(&p["tcpSocket"]["port"]))
                } else if let Some(cmd) = p["exec"]["command"].as_array() {
                    format!("exec [{}]", cmd.iter().map(s).collect::<Vec<_>>().join(" "))
                } else {
                    "probe".into()
                };
                out.field(4, key, format!("{how} period={}s", p["periodSeconds"].as_i64().unwrap_or(10)));
            }
        }
        let env: Vec<String> = c["env"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| {
                let v = if e["value"].is_string() {
                    s(&e["value"])
                } else if let Some(r) = e["valueFrom"].as_object().and_then(|o| o.iter().next()) {
                    format!("<from {}>", r.0)
                } else {
                    String::new()
                };
                format!("{}={v}", s(&e["name"]))
            })
            .collect();
        if !env.is_empty() {
            out.head(4, "Environment");
            for e in env {
                out.lines.push(format!("      {e}"));
            }
        }
    }
}

fn conditions(out: &mut Out, status: &Value) {
    let Some(list) = status["conditions"].as_array().filter(|l| !l.is_empty()) else { return };
    out.head(0, "Conditions");
    let rows = list.iter().map(|c| vec![s(&c["type"]), s(&c["status"]), s(&c["reason"]), s(&c["message"])]).collect();
    out.table(2, &["Type", "Status", "Reason", "Message"], rows);
}

fn pod_template(out: &mut Out, spec: &Value) {
    out.head(0, "Pod Template");
    out.map(2, "Labels", &spec["metadata"]["labels"]);
    let p = &spec["spec"];
    if let Some(sa) = p["serviceAccountName"].as_str() {
        out.field(2, "Service Account", sa);
    }
    let mut inner = Out { lines: Vec::new() };
    containers(&mut inner, "Init Containers", &p["initContainers"], &Value::Null);
    containers(&mut inner, "Containers", &p["containers"], &Value::Null);
    out.lines.extend(inner.lines.into_iter().map(|l| format!("  {l}")));
}

fn selector(sel: &Value) -> String {
    let m = if sel["matchLabels"].is_object() { &sel["matchLabels"] } else { sel };
    m.as_object()
        .map(|o| o.iter().map(|(k, v)| format!("{k}={}", s(v))).collect::<Vec<_>>().join(","))
        .unwrap_or_default()
}

/// The describe text for `obj`, with its events (newest last, like kubectl).
pub fn render(obj: &Value, events: &[Value]) -> String {
    let mut out = Out { lines: Vec::new() };
    let meta = &obj["metadata"];
    let kind = obj["kind"].as_str().unwrap_or("");
    let spec = &obj["spec"];
    let status = &obj["status"];
    out.field(0, "Name", s(&meta["name"]));
    if meta["namespace"].is_string() {
        out.field(0, "Namespace", s(&meta["namespace"]));
    }
    out.field(0, "Kind", format!("{kind} ({})", s(&obj["apiVersion"])));
    out.map(0, "Labels", &meta["labels"]);
    let annotations: serde_json::Map<String, Value> = meta["annotations"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.as_str() != "kubectl.kubernetes.io/last-applied-configuration")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.map(0, "Annotations", &Value::Object(annotations));
    out.field(0, "Created", when(&meta["creationTimestamp"]));
    if meta["deletionTimestamp"].is_string() {
        out.field(0, "Deleting since", when(&meta["deletionTimestamp"]));
        if let Some(f) = meta["finalizers"].as_array() {
            out.field(0, "Finalizers", f.iter().map(s).collect::<Vec<_>>().join(", "));
        }
    }
    if let Some(o) = meta["ownerReferences"].as_array().and_then(|a| a.iter().find(|o| o["controller"] == true)) {
        out.field(0, "Controlled By", format!("{}/{}", s(&o["kind"]), s(&o["name"])));
    }

    match kind {
        "Pod" => {
            out.field(0, "Node", spec["nodeName"].as_str().unwrap_or("<none>"));
            out.field(0, "Service Account", s(&spec["serviceAccountName"]));
            if status["startTime"].is_string() {
                out.field(0, "Start Time", when(&status["startTime"]));
            }
            let phase = s(&status["phase"]);
            let reason = status["reason"].as_str().map(|r| format!(" ({r})")).unwrap_or_default();
            out.field(0, "Status", format!("{phase}{reason}"));
            out.field(0, "IP", status["podIP"].as_str().unwrap_or("<none>"));
            out.field(0, "QoS Class", s(&status["qosClass"]));
            containers(&mut out, "Init Containers", &spec["initContainers"], &status["initContainerStatuses"]);
            containers(&mut out, "Containers", &spec["containers"], &status["containerStatuses"]);
            conditions(&mut out, status);
            let vols: Vec<Vec<String>> = spec["volumes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| {
                    let (ty, detail) = v
                        .as_object()
                        .and_then(|o| o.iter().find(|(k, _)| k.as_str() != "name"))
                        .map(|(k, d)| {
                            let d = ["name", "claimName", "secretName", "path"]
                                .iter()
                                .find_map(|f| d[*f].as_str())
                                .unwrap_or("")
                                .to_string();
                            (k.clone(), d)
                        })
                        .unwrap_or_default();
                    vec![s(&v["name"]), ty, detail]
                })
                .collect();
            if !vols.is_empty() {
                out.head(0, "Volumes");
                out.table(2, &["Name", "Type", "Source"], vols);
            }
            if let Some(t) = spec["tolerations"].as_array().filter(|t| !t.is_empty()) {
                let tols: Vec<String> = t
                    .iter()
                    .map(|t| {
                        let mut x = s(&t["key"]);
                        if t["value"].is_string() {
                            x = format!("{x}={}", s(&t["value"]));
                        }
                        if t["effect"].is_string() {
                            x = format!("{x}:{}", s(&t["effect"]));
                        }
                        if x.is_empty() { "<all>".into() } else { x }
                    })
                    .collect();
                out.field(0, "Tolerations", tols.join(", "));
            }
        }
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" => {
            out.field(0, "Selector", selector(&spec["selector"]));
            if kind == "DaemonSet" {
                out.field(
                    0,
                    "Pods",
                    format!(
                        "{} desired, {} current, {} ready, {} updated",
                        s(&status["desiredNumberScheduled"]),
                        s(&status["currentNumberScheduled"]),
                        s(&status["numberReady"]),
                        s(&status["updatedNumberScheduled"])
                    ),
                );
            } else {
                let n = |v: &Value| v.as_i64().unwrap_or(0);
                out.field(
                    0,
                    "Replicas",
                    format!(
                        "{} desired, {} updated, {} total, {} ready, {} available",
                        spec["replicas"].as_i64().unwrap_or(1),
                        n(&status["updatedReplicas"]),
                        n(&status["replicas"]),
                        n(&status["readyReplicas"]),
                        n(&status["availableReplicas"])
                    ),
                );
            }
            if let Some(t) = spec["strategy"]["type"].as_str().or(spec["updateStrategy"]["type"].as_str()) {
                out.field(0, "Strategy", t);
            }
            pod_template(&mut out, &spec["template"]);
            conditions(&mut out, status);
        }
        "Service" => {
            out.field(0, "Type", s(&spec["type"]));
            out.field(0, "Selector", selector(&spec["selector"]));
            out.field(0, "Cluster IP", s(&spec["clusterIP"]));
            if let Some(ing) = status["loadBalancer"]["ingress"].as_array() {
                let addrs: Vec<String> =
                    ing.iter().map(|i| i["ip"].as_str().or(i["hostname"].as_str()).unwrap_or("").to_string()).collect();
                out.field(0, "LoadBalancer", addrs.join(", "));
            }
            let ports: Vec<Vec<String>> = spec["ports"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| {
                    vec![
                        p["name"].as_str().unwrap_or("<unset>").to_string(),
                        format!("{}/{}", s(&p["port"]), p["protocol"].as_str().unwrap_or("TCP")),
                        s(&p["targetPort"]),
                        p["nodePort"].as_i64().map(|n| n.to_string()).unwrap_or_default(),
                    ]
                })
                .collect();
            if !ports.is_empty() {
                out.head(0, "Ports");
                out.table(2, &["Name", "Port", "Target", "NodePort"], ports);
            }
        }
        "Node" => {
            let roles: Vec<String> = meta["labels"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, _)| k.strip_prefix("node-role.kubernetes.io/").map(str::to_string))
                .collect();
            out.field(0, "Roles", if roles.is_empty() { "<none>".into() } else { roles.join(",") });
            out.field(0, "Unschedulable", spec["unschedulable"].as_bool().unwrap_or(false).to_string());
            let taints: Vec<String> = spec["taints"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|t| format!("{}:{}", s(&t["key"]), s(&t["effect"])))
                .collect();
            out.field(0, "Taints", if taints.is_empty() { "<none>".into() } else { taints.join(", ") });
            conditions(&mut out, status);
            let addrs: Vec<String> = status["addresses"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| format!("{}={}", s(&a["type"]), s(&a["address"])))
                .collect();
            out.field(0, "Addresses", addrs.join(", "));
            out.map(0, "Capacity", &status["capacity"]);
            out.map(0, "Allocatable", &status["allocatable"]);
            let info = &status["nodeInfo"];
            out.head(0, "System Info");
            for (k, f) in [
                ("OS Image", "osImage"),
                ("Kernel Version", "kernelVersion"),
                ("Architecture", "architecture"),
                ("Container Runtime", "containerRuntimeVersion"),
                ("Kubelet Version", "kubeletVersion"),
            ] {
                out.field(2, k, s(&info[f]));
            }
        }
        "ConfigMap" | "Secret" => {
            if kind == "Secret" {
                out.field(0, "Type", s(&obj["type"]));
            }
            out.head(0, "Data");
            for (k, v) in obj["data"].as_object().into_iter().flatten() {
                let len = v.as_str().map(|x| if kind == "Secret" { decoded_len(x) } else { x.len() }).unwrap_or(0);
                out.field(2, k, format!("{len} bytes"));
            }
        }
        _ => {
            for key in ["spec", "status", "data", "rules", "subjects", "roleRef"] {
                if !obj[key].is_null() {
                    out.value(0, &(key[..1].to_uppercase() + &key[1..]), &obj[key]);
                }
            }
        }
    }

    out.blank();
    if events.is_empty() {
        out.field(0, "Events", "<none>");
    } else {
        out.head(0, "Events");
        let mut evs: Vec<&Value> = events.iter().collect();
        evs.sort_by_key(|e| crate::events::event_time(e));
        let rows = evs
            .into_iter()
            .map(|e| {
                let t: Option<Timestamp> = crate::events::event_time(e);
                let count = e["count"].as_i64().unwrap_or(1);
                let age = t.map(age_string).unwrap_or_default();
                let age = if count > 1 { format!("{age} (x{count})") } else { age };
                let from = e["source"]["component"].as_str().or(e["reportingComponent"].as_str()).unwrap_or("");
                vec![s(&e["type"]), s(&e["reason"]), age, from.to_string(), s(&e["message"]).trim().to_string()]
            })
            .collect();
        out.table(2, &["Type", "Reason", "Age", "From", "Message"], rows);
    }
    out.lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn secret_sizes_leave_out_the_padding() {
        // "a", "ab", "abc", "abc\n": 1, 2, 3 and 4 bytes.
        for (b64, n) in [("YQ==", 1), ("YWI=", 2), ("YWJj", 3), ("YWJjCg==", 4), ("", 0)] {
            assert_eq!(decoded_len(b64), n, "{b64}");
        }
        let secret =
            json!({"kind": "Secret", "metadata": {"name": "db"}, "type": "Opaque", "data": {"password": "YWJjCg=="}});
        let text = render(&secret, &[]);
        assert!(text.lines().any(|l| l.trim_start().starts_with("password:") && l.ends_with(" 4 bytes")), "{text}");
    }

    #[test]
    fn describes_a_pod() {
        let pod = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-1", "namespace": "shop", "labels": {"app": "web", "tier": "front"},
                "creationTimestamp": "2026-01-01T00:00:00Z",
                "ownerReferences": [{"kind": "ReplicaSet", "name": "web-abc", "controller": true}]},
            "spec": {"nodeName": "n1", "serviceAccountName": "default",
                "containers": [{"name": "app", "image": "nginx:1.27", "ports": [{"containerPort": 80}],
                    "resources": {"requests": {"cpu": "50m"}},
                    "readinessProbe": {"httpGet": {"path": "/", "port": 80}}}],
                "volumes": [{"name": "data", "persistentVolumeClaim": {"claimName": "web-data"}}]},
            "status": {"phase": "Running", "podIP": "10.0.0.5", "qosClass": "Burstable",
                "containerStatuses": [{"name": "app", "ready": true, "restartCount": 2,
                    "state": {"running": {"startedAt": "2026-01-01T00:01:00Z"}},
                    "lastState": {"terminated": {"reason": "OOMKilled", "exitCode": 137}}}],
                "conditions": [{"type": "Ready", "status": "True"}]}
        });
        let ev = json!({"type": "Warning", "reason": "BackOff", "count": 3, "message": "Back-off restarting",
            "lastTimestamp": "2026-01-01T00:02:00Z", "source": {"component": "kubelet"}});
        let text = render(&pod, &[ev]);
        for want in [
            "Name:                 web-1",
            "Labels:               app=web",
            "                      tier=front",
            "Controlled By:        ReplicaSet/web-abc",
            "Node:                 n1",
            "    Image:            nginx:1.27",
            "    Ports:            80/TCP",
            "    State:            Running",
            "    Last State:       OOMKilled, exit code 137",
            "    Restart Count:    2",
            "    Requests:         cpu=50m",
            "    Readiness:        http-get /:80 period=10s",
            "  data  persistentVolumeClaim  web-data",
            "  Warning  BackOff",
        ] {
            assert!(text.contains(want), "missing {want:?} in:\n{text}");
        }
    }

    #[test]
    fn describes_other_kinds_generically() {
        let obj = json!({"apiVersion": "example.com/v1", "kind": "Widget",
            "metadata": {"name": "w"}, "spec": {"size": 3, "colors": ["red", "blue"], "nested": {"a": {"b": 1}}}});
        let text = render(&obj, &[]);
        assert!(text.contains("Kind:                 Widget (example.com/v1)"), "{text}");
        assert!(text.contains("Spec:\n  colors: red, blue\n  nested:\n    a:\n      b: 1\n  size: 3"), "{text}");
        assert!(text.contains("Events:               <none>"), "{text}");
    }
}
