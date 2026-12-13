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

/// `Kind/name` of every document in a YAML (or JSON) file, within
/// [`crate::yamlsafe`]'s limits (a file past them could stall the view).
pub fn objects_in(text: &str) -> Result<Vec<String>, String> {
    crate::yamlsafe::check(text)?;
    let text = text.to_string();
    crate::yamlsafe::bounded(&crate::yamlsafe::FILES, move || {
        serde_yaml::Deserializer::from_str(&text)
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
    })
}

/// The names kubectl reads a kustomization from.
pub const KUSTOMIZATION_FILES: [&str; 3] = ["kustomization.yaml", "kustomization.yml", "Kustomization"];

/// Whether `dir` is a kustomize overlay (or base): it holds a kustomization.
pub fn is_kustomization(dir: &Path) -> bool {
    dir.is_dir() && KUSTOMIZATION_FILES.iter().any(|f| dir.join(f).is_file())
}

/// What podlight does with a kustomization, through kubectl's built-in kustomize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kustomize {
    Build,
    Diff,
    Apply,
}

impl Kustomize {
    /// kubectl's arguments after its `--context`: `kustomize DIR`, `diff -k DIR`
    /// or `apply -k DIR`. No flag that lets the build do more (plugins, helm
    /// charts, a looser load restrictor) is passed.
    pub fn args(self, dir: &str) -> Vec<String> {
        match self {
            Kustomize::Build => vec!["kustomize".into(), dir.into()],
            Kustomize::Diff => vec!["diff".into(), "-k".into(), dir.into()],
            Kustomize::Apply => vec!["apply".into(), "-k".into(), dir.into()],
        }
    }

    /// The whole command line, after `base` (kubectl and its `--context`).
    pub fn command(self, base: Vec<String>, dir: &Path) -> Vec<String> {
        let mut cmd = base;
        cmd.extend(self.args(&dir.display().to_string()));
        cmd
    }
}

/// The directory as a table: subdirectories first (TYPE `dir`, or `kustomize`
/// for an overlay), then manifest files with the objects they hold. Row names
/// are full paths.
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
                    if is_kustomization(&path) { "kustomize" } else { "dir" }.into(),
                    String::new(),
                    modified.map(age_string).unwrap_or_default(),
                ],
                ..Default::default()
            });
        } else if is_manifest(&path) {
            // A file that cannot be read within the limits says why.
            let (count, contents) = match crate::yamlsafe::read_file(&path).and_then(|t| objects_in(&t)) {
                Ok(objects) => (objects.len().to_string(), objects.join(", ")),
                Err(e) => ("-".into(), format!("(not read: {e})")),
            };
            files.push(Row {
                name: path.display().to_string(),
                created: modified,
                cells: vec![name, count, contents, modified.map(age_string).unwrap_or_default()],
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
            let objs = objects_in(&t).unwrap();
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
            objects_in("kind: ConfigMap\nmetadata: {name: a}\n---\nkind: Service\nmetadata: {name: b}\n").unwrap(),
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

    #[test]
    fn finds_kustomizations() {
        let dir = std::env::temp_dir().join(format!("podlight-kustomize-{}", std::process::id()));
        for (i, file) in KUSTOMIZATION_FILES.iter().enumerate() {
            let d = dir.join(format!("k{i}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(file), "resources: []\n").unwrap();
            assert!(is_kustomization(&d), "{file}");
        }
        std::fs::create_dir_all(dir.join("plain")).unwrap();
        std::fs::write(dir.join("plain/app.yaml"), "kind: ConfigMap\n").unwrap();
        assert!(!is_kustomization(&dir.join("plain")));
        assert!(!is_kustomization(&dir.join("k0/kustomization.yaml")), "a file is not an overlay");
        let t = list_dir(&dir).unwrap();
        let types: Vec<(&str, &str)> =
            t.rows.iter().skip(1).map(|r| (r.cells[0].as_str(), r.cells[1].as_str())).collect();
        assert_eq!(types, [("k0/", "kustomize"), ("k1/", "kustomize"), ("k2/", "kustomize"), ("plain/", "dir")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn kustomize_command_lines() {
        let base = || vec!["kubectl".to_string(), "--context".into(), "kind-x".into()];
        let dir = Path::new("/repo/overlays/prod");
        let line = |k: Kustomize| k.command(base(), dir).join(" ");
        assert_eq!(line(Kustomize::Build), "kubectl --context kind-x kustomize /repo/overlays/prod");
        assert_eq!(line(Kustomize::Diff), "kubectl --context kind-x diff -k /repo/overlays/prod");
        assert_eq!(line(Kustomize::Apply), "kubectl --context kind-x apply -k /repo/overlays/prod");
    }
}
