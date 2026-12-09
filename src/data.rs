//! Editing a ConfigMap's or Secret's data as plain keys and values: the text
//! the editor shows, reading it back, what changed, and the one merge patch
//! that sends only those changes (refused by the API server if the object
//! changed meanwhile).

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use serde_json::{Value, json};

use crate::k8s::Kube;

/// The data of one ConfigMap or Secret, as read.
#[derive(Clone, Debug, PartialEq)]
pub struct Data {
    pub secret: bool,
    pub ns: String,
    pub name: String,
    pub resource_version: String,
    pub immutable: bool,
    /// Keys whose values are text (a Secret's decoded).
    pub text: BTreeMap<String, String>,
    /// Keys left out because they are not text, with their size in bytes
    /// (a Secret value that is not UTF-8, a ConfigMap's `binaryData`).
    pub binary: BTreeMap<String, usize>,
}

impl Data {
    pub fn kind(&self) -> &'static str {
        if self.secret { "Secret" } else { "ConfigMap" }
    }

    /// Read it from the object's JSON.
    pub fn from_json(secret: bool, v: &Value) -> Result<Data> {
        let meta = &v["metadata"];
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let mut d = Data {
            secret,
            ns: s(&meta["namespace"]),
            name: s(&meta["name"]),
            resource_version: s(&meta["resourceVersion"]),
            immutable: v["immutable"].as_bool().unwrap_or(false),
            text: BTreeMap::new(),
            binary: BTreeMap::new(),
        };
        for (k, val) in v["data"].as_object().into_iter().flatten() {
            let raw = val.as_str().unwrap_or_default();
            if secret {
                let bytes = base64::engine::general_purpose::STANDARD.decode(raw).context("a value is not base64")?;
                match String::from_utf8(bytes) {
                    Ok(t) => {
                        d.text.insert(k.clone(), t);
                    }
                    Err(e) => {
                        d.binary.insert(k.clone(), e.as_bytes().len());
                    }
                }
            } else {
                d.text.insert(k.clone(), raw.to_string());
            }
        }
        for (k, val) in v["binaryData"].as_object().into_iter().flatten() {
            let len =
                base64::engine::general_purpose::STANDARD.decode(val.as_str().unwrap_or_default()).map(|b| b.len());
            d.binary.insert(k.clone(), len.unwrap_or(0));
        }
        Ok(d)
    }

    /// The text the editor opens: a header, binary keys as comments, then the
    /// values as a YAML mapping (quoted where YAML would read them otherwise,
    /// blocks for multi-line values), so text saved unchanged reads back the same.
    pub fn editor_text(&self) -> String {
        let what = if self.secret { "values are shown decoded and encoded again on save" } else { "values are text" };
        let mut out = format!(
            "# {} {}/{}: edit, add or delete keys; {what}.\n\
             # Quote a value to keep it exactly as typed (1.10 unquoted reads as 1.1).\n",
            self.kind(),
            self.ns,
            self.name
        );
        for (k, len) in &self.binary {
            out.push_str(&format!("# not shown, binary: {k} ({len} bytes), kept as it is\n"));
        }
        if !self.text.is_empty() {
            out.push_str(&serde_yaml::to_string(&self.text).unwrap_or_default());
        }
        out
    }

    /// The changes to make the data `new`.
    pub fn changes(&self, new: &BTreeMap<String, String>) -> Result<Changes> {
        let mut c = Changes::default();
        for (k, v) in new {
            if self.binary.contains_key(k) {
                bail!("{k} holds binary data and cannot be set here");
            }
            match self.text.get(k) {
                None => c.added.push(k.clone()),
                Some(old) if old != v => c.changed.push(k.clone()),
                Some(_) => {}
            }
        }
        c.removed = self.text.keys().filter(|k| !new.contains_key(*k)).cloned().collect();
        Ok(c)
    }

    /// The merge patch for `changes` to the values `new`: only those keys,
    /// `null` for removed ones, and the resourceVersion, so a change made
    /// meanwhile makes the API server refuse it.
    pub fn patch(&self, changes: &Changes, new: &BTreeMap<String, String>) -> Value {
        let mut data = serde_json::Map::new();
        for k in changes.added.iter().chain(&changes.changed) {
            let v = &new[k];
            let v = if self.secret { base64::engine::general_purpose::STANDARD.encode(v) } else { v.clone() };
            data.insert(k.clone(), Value::String(v));
        }
        for k in &changes.removed {
            data.insert(k.clone(), Value::Null);
        }
        json!({ "metadata": { "resourceVersion": self.resource_version }, "data": data })
    }
}

/// Keys added, changed and removed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Changes {
    pub changed: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.added.is_empty() && self.removed.is_empty()
    }

    /// "1 changed (password), 1 added (port), 0 removed".
    pub fn summary(&self) -> String {
        let part = |n: &str, v: &[String]| {
            if v.is_empty() { format!("0 {n}") } else { format!("{} {n} ({})", v.len(), v.join(", ")) }
        };
        format!(
            "{}, {}, {}",
            part("changed", &self.changed),
            part("added", &self.added),
            part("removed", &self.removed)
        )
    }
}

/// A valid data key: letters, digits, `-`, `_` and `.`.
/// A core v1 ConfigMap or Secret (not a CRD of the same kind in another group).
pub fn editable(res: &crate::k8s::Resource) -> bool {
    res.group.is_empty() && matches!(res.kind.as_str(), "ConfigMap" | "Secret")
}

pub fn valid_key(k: &str) -> bool {
    !k.is_empty() && k.len() <= 253 && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Read the editor's text back: a mapping of keys to text values. Numbers
/// and booleans become their text; lists and mappings are refused.
pub fn parse(text: &str) -> Result<BTreeMap<String, String>> {
    let v: serde_yaml::Value = serde_yaml::from_str(text).map_err(|e| anyhow!("not valid YAML: {e}"))?;
    let map = match v {
        serde_yaml::Value::Null => return Ok(BTreeMap::new()),
        serde_yaml::Value::Mapping(m) => m,
        _ => bail!("the data must be a mapping of keys to values (key: value)"),
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let key = match k {
            serde_yaml::Value::String(s) => s,
            serde_yaml::Value::Number(n) => n.to_string(),
            serde_yaml::Value::Bool(b) => b.to_string(),
            _ => bail!("a key must be text"),
        };
        if !valid_key(&key) {
            bail!("{key:?} is not a valid key (letters, digits, -, _ and .)");
        }
        let value = match v {
            serde_yaml::Value::String(s) => s,
            serde_yaml::Value::Number(n) => n.to_string(),
            serde_yaml::Value::Bool(b) => b.to_string(),
            serde_yaml::Value::Null => String::new(),
            _ => bail!("the value of {key} must be text, not a list or a mapping"),
        };
        out.insert(key, value);
    }
    Ok(out)
}

fn path(secret: bool, ns: &str, name: &str) -> Result<String> {
    if ns.is_empty() || name.is_empty() {
        bail!("a namespace and a name are needed");
    }
    let plural = if secret { "secrets" } else { "configmaps" };
    Ok(format!("/api/v1/namespaces/{}/{plural}/{}", crate::k8s::encode(ns), crate::k8s::encode(name)))
}

/// Read a ConfigMap's or Secret's data.
pub async fn load(kube: &Kube, secret: bool, ns: &str, name: &str) -> Result<Data> {
    let text = kube.get_text(&path(secret, ns, name)?, "application/json").await?;
    Data::from_json(secret, &serde_json::from_str(&text)?)
}

/// Send the changes; returns the summary.
pub async fn apply(kube: &Kube, d: &Data, new: &BTreeMap<String, String>) -> Result<String> {
    if d.immutable {
        bail!("{} {} is immutable", d.kind(), d.name);
    }
    let changes = d.changes(new)?;
    if changes.is_empty() {
        return Ok("No change".into());
    }
    let req = http::Request::patch(path(d.secret, &d.ns, &d.name)?)
        .header(http::header::CONTENT_TYPE, "application/merge-patch+json")
        .body(serde_json::to_vec(&d.patch(&changes, new))?)?;
    match kube.client.request_text(req).await {
        Ok(_) => Ok(format!("Updated {} {}: {}", d.kind(), d.name, changes.summary())),
        Err(kube::Error::Api(e)) if e.code == 409 => {
            bail!("{} {} changed meanwhile; open it again", d.kind(), d.name)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> Data {
        let b = |s: &[u8]| base64::engine::general_purpose::STANDARD.encode(s);
        let v = json!({
            "metadata": {"namespace": "shop", "name": "db", "resourceVersion": "42"},
            "data": {"user": b(b"app"), "conf": b(b"a=1\nb=2\n"), "port": b(b"5432"), "jks": b(&[0xff, 0xfe, 0])},
        });
        Data::from_json(true, &v).unwrap()
    }

    #[test]
    fn editor_text_reads_back_the_same() {
        let d = secret();
        assert_eq!(d.binary["jks"], 3);
        let text = d.editor_text();
        assert!(text.contains("# not shown, binary: jks (3 bytes)"));
        assert!(text.contains("conf: |"), "multi-line values are blocks: {text}");
        assert_eq!(parse(&text).unwrap(), d.text, "unchanged text, unchanged values");
        assert!(d.changes(&parse(&text).unwrap()).unwrap().is_empty());
    }

    #[test]
    fn changes_and_patch() {
        let d = secret();
        let new = parse("user: admin\nconf: |\n  a=1\n  b=2\nhost: db.local\n").unwrap();
        let c = d.changes(&new).unwrap();
        assert_eq!(c.changed, ["user"]);
        assert_eq!(c.added, ["host"]);
        assert_eq!(c.removed, ["port"]);
        assert_eq!(c.summary(), "1 changed (user), 1 added (host), 1 removed (port)");
        let p = d.patch(&c, &new);
        assert_eq!(p["metadata"]["resourceVersion"], "42");
        assert_eq!(p["data"]["user"], "YWRtaW4=");
        assert_eq!(p["data"]["port"], Value::Null);
        assert!(p["data"].get("conf").is_none(), "unchanged keys are not sent");
        assert!(d.changes(&parse("jks: x\n").unwrap()).is_err(), "binary keys cannot be set");
    }

    #[test]
    fn parse_takes_text_only() {
        assert_eq!(parse("port: 5432\ndebug: true\nempty:\n").unwrap()["port"], "5432");
        assert!(parse("a: [1, 2]\n").is_err());
        assert!(parse("- a\n").is_err());
        assert!(parse("bad key: x\n").is_err());
        assert!(parse("a: [1\n").is_err());
        assert!(parse("# only comments\n").unwrap().is_empty());
        let cm = Data::from_json(false, &json!({"metadata": {"name": "c", "namespace": "n"}, "data": {"a": "1"}, "binaryData": {"b": "AAE="}, "immutable": true})).unwrap();
        assert_eq!(cm.text["a"], "1");
        assert_eq!(cm.binary["b"], 2);
        assert!(cm.immutable);
        assert!(
            cm.patch(&cm.changes(&parse("a: 2\n").unwrap()).unwrap(), &parse("a: 2\n").unwrap())["data"]["a"] == "2"
        );
    }
}
