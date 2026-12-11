//! Local manifests: browse a directory of YAML files, and starter templates
//! for new resources.

use std::path::Path;

use anyhow::Result;
use jiff::Timestamp;
use serde::Deserialize as _;

use crate::k8s::{Column, Row, TableData, age_string};

fn is_manifest(p: &Path) -> bool {
    matches!(p.extension().and_then(|e| e.to_str()), Some("yaml" | "yml" | "json"))
}

/// `Kind/name` of every document in a YAML (or JSON) file; none for a file
/// past [`crate::yamlsafe`]'s limits, which could stall the view.
pub fn objects_in(text: &str) -> Vec<String> {
    if crate::yamlsafe::check(text).is_err() {
        return Vec::new();
    }
    serde_yaml::Deserializer::from_str(text)
        .filter_map(|doc| {
            let v = serde_yaml::Value::deserialize(doc).ok()?;
            let kind = v.get("kind")?.as_str()?.to_string();
            if kind == "List" {
                return None;
            }
            let name = v.get("metadata").and_then(|m| m.get("name")).and_then(|n| n.as_str()).unwrap_or("?");
            Some(format!("{kind}/{name}"))
        })
        .collect()
}

/// The directory as a table: subdirectories first, then manifest files with
/// the objects they hold. Row names are full paths.
pub fn list_dir(dir: &Path) -> Result<TableData> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let meta = entry.metadata()?;
        let modified: Option<Timestamp> = meta.modified().ok().and_then(|t| Timestamp::try_from(t).ok());
        if meta.is_dir() {
            dirs.push(Row {
                name: path.display().to_string(),
                created: modified,
                cells: vec![
                    format!("{name}/"),
                    "dir".into(),
                    String::new(),
                    modified.map(age_string).unwrap_or_default(),
                ],
                ..Default::default()
            });
        } else if is_manifest(&path) {
            // A file past the size limit is listed without reading it.
            let small = entry.metadata().is_ok_and(|m| m.len() <= crate::yamlsafe::MAX_BYTES as u64);
            let objects = if small {
                std::fs::read_to_string(&path).map(|t| objects_in(&t)).unwrap_or_default()
            } else {
                Vec::new()
            };
            files.push(Row {
                name: path.display().to_string(),
                created: modified,
                cells: vec![
                    name,
                    objects.len().to_string(),
                    objects.join(", "),
                    modified.map(age_string).unwrap_or_default(),
                ],
                ..Default::default()
            });
        }
    }
    dirs.sort_by(|a, b| a.cells[0].cmp(&b.cells[0]));
    files.sort_by(|a, b| a.cells[0].cmp(&b.cells[0]));
    let mut rows = Vec::new();
    if let Some(parent) = dir.parent() {
        rows.push(Row {
            name: parent.display().to_string(),
            cells: vec!["../".into(), "dir".into(), String::new(), String::new()],
            ..Default::default()
        });
    }
    rows.extend(dirs);
    rows.extend(files);
    let columns = ["NAME", "OBJECTS", "CONTENTS", "MODIFIED"].map(|n| Column { name: n.into(), priority: 0 }).to_vec();
    Ok(TableData { columns, rows })
}

/// Kinds `template` knows.
pub const TEMPLATE_KINDS: [&str; 10] =
    ["deployment", "service", "configmap", "secret", "job", "cronjob", "ingress", "pvc", "namespace", "serviceaccount"];

/// A starter manifest for `kind` in `ns`.
pub fn template(kind: &str, ns: &str) -> Option<String> {
    let t = match kind.to_lowercase().as_str() {
        "deployment" | "deploy" => format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: my-app\n  namespace: {ns}\n  labels:\n    app: my-app\n\
             spec:\n  replicas: 1\n  selector:\n    matchLabels:\n      app: my-app\n  template:\n    metadata:\n      \
             labels:\n        app: my-app\n    spec:\n      containers:\n        - name: app\n          image: nginx:1.27\n          \
             ports:\n            - containerPort: 80\n          resources:\n            requests:\n              cpu: 50m\n              \
             memory: 64Mi\n            limits:\n              memory: 128Mi\n"
        ),
        "service" | "svc" => format!(
            "apiVersion: v1\nkind: Service\nmetadata:\n  name: my-app\n  namespace: {ns}\nspec:\n  selector:\n    app: my-app\n  \
             ports:\n    - port: 80\n      targetPort: 80\n"
        ),
        "configmap" | "cm" => format!(
            "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: my-config\n  namespace: {ns}\ndata:\n  LOG_LEVEL: info\n"
        ),
        "secret" => format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: my-secret\n  namespace: {ns}\ntype: Opaque\nstringData:\n  \
             password: change-me\n"
        ),
        "job" => format!(
            "apiVersion: batch/v1\nkind: Job\nmetadata:\n  name: my-job\n  namespace: {ns}\nspec:\n  backoffLimit: 2\n  \
             template:\n    spec:\n      restartPolicy: Never\n      containers:\n        - name: job\n          image: busybox:1.37\n          \
             command: [\"sh\", \"-c\", \"echo hello\"]\n"
        ),
        "cronjob" | "cj" => format!(
            "apiVersion: batch/v1\nkind: CronJob\nmetadata:\n  name: my-cronjob\n  namespace: {ns}\nspec:\n  schedule: \"*/15 * * * *\"\n  \
             jobTemplate:\n    spec:\n      template:\n        spec:\n          restartPolicy: OnFailure\n          containers:\n            \
             - name: job\n              image: busybox:1.37\n              command: [\"sh\", \"-c\", \"date\"]\n"
        ),
        "ingress" | "ing" => format!(
            "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata:\n  name: my-app\n  namespace: {ns}\nspec:\n  rules:\n    \
             - host: my-app.example.com\n      http:\n        paths:\n          - path: /\n            pathType: Prefix\n            \
             backend:\n              service:\n                name: my-app\n                port:\n                  number: 80\n"
        ),
        "pvc" | "persistentvolumeclaim" => format!(
            "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: my-data\n  namespace: {ns}\nspec:\n  accessModes:\n    \
             - ReadWriteOnce\n  resources:\n    requests:\n      storage: 1Gi\n"
        ),
        "namespace" | "ns" => "apiVersion: v1\nkind: Namespace\nmetadata:\n  name: my-namespace\n".to_string(),
        "serviceaccount" | "sa" => {
            format!("apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: my-sa\n  namespace: {ns}\n")
        }
        _ => return None,
    };
    Some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_are_valid_manifests() {
        for kind in TEMPLATE_KINDS {
            let t = template(kind, "apps").unwrap();
            let objs = objects_in(&t);
            assert_eq!(objs.len(), 1, "{kind}: {t}");
            if kind != "namespace" {
                assert!(t.contains("namespace: apps"), "{kind}");
            }
        }
        assert!(template("widget", "apps").is_none());
    }

    #[test]
    fn lists_objects_and_dirs() {
        assert_eq!(
            objects_in("kind: ConfigMap\nmetadata: {name: a}\n---\nkind: Service\nmetadata: {name: b}\n"),
            ["ConfigMap/a", "Service/b"]
        );
        let dir = std::env::temp_dir().join(format!("podlight-manifests-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("app.yaml"), template("service", "x").unwrap()).unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let t = list_dir(&dir).unwrap();
        let names: Vec<&str> = t.rows.iter().map(|r| r.cells[0].as_str()).collect();
        assert_eq!(names, ["../", "sub/", "app.yaml"]);
        assert_eq!(t.rows[2].cells[2], "Service/my-app");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
