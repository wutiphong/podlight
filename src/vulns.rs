//! Image vulnerability scans, by running trivy or grype when one is installed.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

/// A scanner podlight knows how to drive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scanner {
    Trivy,
    Grype,
}

impl Scanner {
    pub fn name(self) -> &'static str {
        match self {
            Scanner::Trivy => "trivy",
            Scanner::Grype => "grype",
        }
    }

    /// `PODLIGHT_SCANNER` if set (trivy or grype), else the first one on PATH.
    pub fn find() -> Option<Self> {
        let pick = |name: &str| match name {
            "trivy" => Some(Scanner::Trivy),
            "grype" => Some(Scanner::Grype),
            _ => None,
        };
        if let Ok(name) = std::env::var("PODLIGHT_SCANNER") {
            return pick(name.trim());
        }
        [Scanner::Trivy, Scanner::Grype].into_iter().find(|s| crate::k8s::on_path(s.name()))
    }

    fn args(self, image: &str) -> Vec<String> {
        let a: &[&str] = match self {
            Scanner::Trivy => &["image", "--quiet", "--format", "json", "--scanners", "vuln"],
            Scanner::Grype => &["-q", "-o", "json"],
        };
        // `--` ends the options: the image comes from the cluster, and one named
        // like `--output=~/.zshrc` must not become a flag of the scanner.
        a.iter().map(|s| s.to_string()).chain(["--".to_string(), image.to_string()]).collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Vuln {
    pub id: String,
    pub severity: String,
    pub package: String,
    pub installed: String,
    pub fixed: String,
    pub title: String,
}

const SEVERITIES: [&str; 5] = ["CRITICAL", "HIGH", "MEDIUM", "LOW", "UNKNOWN"];

pub fn rank(sev: &str) -> usize {
    SEVERITIES.iter().position(|s| *s == sev).unwrap_or(SEVERITIES.len() - 1)
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

pub fn parse_trivy(json: &str) -> Result<Vec<Vuln>> {
    let v: Value = serde_json::from_str(json)?;
    let results = v["Results"].as_array().cloned().unwrap_or_default();
    Ok(results
        .iter()
        .flat_map(|r| r["Vulnerabilities"].as_array().cloned().unwrap_or_default())
        .map(|x| Vuln {
            id: s(&x["VulnerabilityID"]),
            severity: s(&x["Severity"]).to_uppercase(),
            package: s(&x["PkgName"]),
            installed: s(&x["InstalledVersion"]),
            fixed: s(&x["FixedVersion"]),
            title: s(&x["Title"]),
        })
        .collect())
}

pub fn parse_grype(json: &str) -> Result<Vec<Vuln>> {
    let v: Value = serde_json::from_str(json)?;
    let matches = v["matches"].as_array().ok_or_else(|| anyhow!("no matches in grype output"))?;
    Ok(matches
        .iter()
        .map(|m| {
            let x = &m["vulnerability"];
            let fixed = x["fix"]["versions"]
                .as_array()
                .map(|a| a.iter().map(s).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            Vuln {
                id: s(&x["id"]),
                severity: s(&x["severity"]).to_uppercase(),
                package: s(&m["artifact"]["name"]),
                installed: s(&m["artifact"]["version"]),
                fixed,
                title: s(&x["description"]),
            }
        })
        .collect())
}

/// Source schemes with which the scanner reads this machine's files instead
/// of an image (`grype dir:/home/me`). The image name comes from the cluster,
/// where anyone who can create a pod chooses it and the API server does not
/// check its form.
const LOCAL_SCHEMES: [&str; 8] =
    ["dir", "file", "sbom", "purl", "docker-archive", "oci-archive", "oci-dir", "singularity"];

/// Whether an image name would be read as a local source: a scheme of
/// [`LOCAL_SCHEMES`], or a path (`/home/me`, `./x`, `~/x`), which grype scans
/// as a directory or file when given no scheme.
fn local_source(image: &str) -> bool {
    let image = image.trim();
    image.starts_with(['/', '.', '~', '\\'])
        || image
            .split_once(':')
            .is_some_and(|(scheme, _)| LOCAL_SCHEMES.contains(&scheme.trim().to_ascii_lowercase().as_str()))
}

/// Scan one image; slow (the scanner may pull the image and its database).
pub async fn scan(scanner: Scanner, image: &str) -> Result<Vec<Vuln>> {
    // Given no scheme, grype looks on this machine first: a name that is
    // also a file or directory here (relative to where podlight runs) would
    // be scanned as that.
    let on_disk = scanner == Scanner::Grype && std::path::Path::new(image).exists();
    if local_source(image) || on_disk {
        bail!("not scanned: {} would read {image:?} as local files, not an image", scanner.name());
    }
    let out = tokio::process::Command::new(scanner.name())
        .args(scanner.args(image))
        .output()
        .await
        .map_err(|e| anyhow!("{}: {e}", scanner.name()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed");
        bail!("{} exited with {}: {line}", scanner.name(), out.status);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    match scanner {
        Scanner::Trivy => parse_trivy(&text),
        Scanner::Grype => parse_grype(&text),
    }
}

fn cut(s: &str, n: usize) -> String {
    let line = s.lines().next().unwrap_or_default();
    if line.chars().count() > n { format!("{}…", line.chars().take(n - 1).collect::<String>()) } else { line.into() }
}

/// The report for every image: severity counts, then findings, worst first.
pub fn report(scanner: Scanner, results: &[(String, Result<Vec<Vuln>, String>)]) -> String {
    let mut out = vec![format!("Scanned with {}", scanner.name()), String::new()];
    for (image, r) in results {
        out.push(format!("Image {image}"));
        let vulns = match r {
            Ok(v) => v,
            Err(e) => {
                out.push(format!("  scan failed: {e}"));
                out.push(String::new());
                continue;
            }
        };
        let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
        for v in vulns {
            *counts.entry(rank(&v.severity)).or_default() += 1;
        }
        let summary: Vec<String> =
            SEVERITIES.iter().enumerate().map(|(i, s)| format!("{s} {}", counts.get(&i).unwrap_or(&0))).collect();
        out.push(format!("  {}  (total {})", summary.join("  "), vulns.len()));
        let mut sorted: Vec<&Vuln> = vulns.iter().collect();
        sorted.sort_by(|a, b| rank(&a.severity).cmp(&rank(&b.severity)).then(a.id.cmp(&b.id)));
        sorted.dedup_by(|a, b| a.id == b.id && a.package == b.package);
        if !sorted.is_empty() {
            out.push(format!(
                "  {:<9} {:<20} {:<22} {:<18} {:<18} TITLE",
                "SEVERITY", "ID", "PACKAGE", "INSTALLED", "FIXED"
            ));
        }
        for v in sorted {
            let fixed = if v.fixed.is_empty() { "-" } else { &v.fixed };
            out.push(format!(
                "  {:<9} {:<20} {:<22} {:<18} {:<18} {}",
                v.severity,
                v.id,
                cut(&v.package, 22),
                cut(&v.installed, 18),
                cut(fixed, 18),
                cut(&v.title, 80)
            ));
        }
        out.push(String::new());
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIVY: &str = r#"{"Results":[{"Target":"alpine","Vulnerabilities":[
        {"VulnerabilityID":"CVE-1","PkgName":"libssl","InstalledVersion":"3.0","FixedVersion":"3.1","Severity":"HIGH","Title":"bad"},
        {"VulnerabilityID":"CVE-2","PkgName":"zlib","InstalledVersion":"1.2","Severity":"CRITICAL","Title":"worse"}]},
        {"Target":"app","Vulnerabilities":null}]}"#;

    const GRYPE: &str = r#"{"matches":[{"vulnerability":{"id":"GHSA-1","severity":"Medium","description":"meh",
        "fix":{"versions":["2.0"]}},"artifact":{"name":"lodash","version":"1.0"}}]}"#;

    #[test]
    fn local_sources_are_not_images() {
        for image in [
            "dir:/home/me",
            "file:/etc/passwd",
            "sbom:./x.json",
            "purl:./purls.txt",
            "Docker-Archive:/tmp/a.tar",
            "oci-dir:/x",
            "/home/me",
            "./secrets",
            "../x",
            "~/.ssh",
        ] {
            assert!(local_source(image), "{image}");
        }
        for image in ["nginx:1.27", "localhost:5000/app:1", "docker:24-dind", "registry.k8s.io/pause:3.9", "alpine"] {
            assert!(!local_source(image), "{image}");
        }
    }

    #[test]
    fn parses_scanner_output() {
        let t = parse_trivy(TRIVY).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!((t[1].id.as_str(), t[1].severity.as_str(), t[1].fixed.as_str()), ("CVE-2", "CRITICAL", ""));
        let g = parse_grype(GRYPE).unwrap();
        assert_eq!((g[0].severity.as_str(), g[0].package.as_str(), g[0].fixed.as_str()), ("MEDIUM", "lodash", "2.0"));

        let text = report(Scanner::Trivy, &[("alpine".into(), Ok(t)), ("x".into(), Err("pull failed".into()))]);
        assert!(text.contains("CRITICAL 1  HIGH 1  MEDIUM 0"));
        assert!(text.find("CVE-2").unwrap() < text.find("CVE-1").unwrap(), "worst first");
        assert!(text.contains("scan failed: pull failed"));
    }
}
