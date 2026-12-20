//! Copy a file between a container and the browser, through the exec API
//! (`cat` out, `cat >` in), so kubectl is not needed. Only single files: a
//! directory needs tar in the container, which `kubectl cp` covers.
//! Both run a command in the container, so read-only mode refuses them, as
//! it refuses copying in the terminal UI.

use anyhow::{Result, anyhow, bail};
use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use k8s_openapi::api::core::v1::Pod;
use kube::{Api, api::AttachParams};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{ApiError, ApiResult, S, act::writable, bad};
use crate::{
    explain::{self, Cmds, Item, q},
    history,
    k8s::Kube,
};

/// The largest file copied either way.
pub const MAX_BYTES: usize = 64 << 20;

#[derive(Deserialize)]
pub struct FileQuery {
    pub ns: String,
    pub pod: String,
    pub container: Option<String>,
    pub path: String,
}

impl FileQuery {
    pub fn check(&self) -> Result<(), ApiError> {
        if self.ns.is_empty() || self.pod.is_empty() {
            return Err(bad("missing namespace or pod"));
        }
        if !self.path.starts_with('/') || self.path.ends_with('/') || self.path.contains('\0') {
            return Err(bad("give the file's absolute path in the container, e.g. /etc/nginx/nginx.conf"));
        }
        Ok(())
    }

    fn container(&self) -> Option<&str> {
        self.container.as_deref().filter(|c| !c.is_empty())
    }

    /// `kubectl cp` doing the same copy.
    pub fn kubectl(&self, c: &Cmds, upload: bool) -> Item {
        let remote = format!("{}/{}:{}", self.ns, self.pod, self.path);
        let local = format!("./{}", file_name(&self.path));
        let cflag = self.container().map(|c| format!(" -c {}", q(c))).unwrap_or_default();
        if upload {
            c.kubectl(&format!("cp {} {}{cflag}", q(&local), q(&remote)))
        } else {
            c.kubectl(&format!("cp {} {}{cflag}", q(&remote), q(&local)))
        }
    }
}

/// The last part of a path, safe as a download's file name.
fn file_name(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or_default();
    let clean: String =
        base.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if clean.is_empty() || clean.chars().all(|c| c == '.') { "download".into() } else { clean }
}

fn params(container: Option<&str>) -> AttachParams {
    AttachParams {
        container: container.map(str::to_string),
        stdin: false,
        stdout: true,
        stderr: true,
        tty: false,
        ..Default::default()
    }
}

fn upload_params(container: Option<&str>) -> AttachParams {
    AttachParams { stdin: true, max_stdin_buf_size: Some(64 << 10), ..params(container) }
}

/// Wait for the command's status; an error carries what it printed on stderr.
async fn finish(mut proc: kube::api::AttachedProcess, mut stderr: Vec<u8>) -> Result<()> {
    if let Some(mut e) = proc.stderr() {
        let _ = e.read_to_end(&mut stderr).await;
    }
    let status = match proc.take_status() {
        Some(s) => s.await,
        None => None,
    };
    let _ = proc.join().await;
    match status {
        Some(s) if s.status.as_deref() != Some("Success") => {
            let err = String::from_utf8_lossy(&stderr).trim().to_string();
            bail!("{}", if err.is_empty() { s.message.unwrap_or_else(|| "failed".into()) } else { err })
        }
        _ => Ok(()),
    }
}

/// The API server's message, without kube's wrapping of it.
fn exec_error(e: kube::Error) -> anyhow::Error {
    anyhow!("{}", crate::k8s::short_error(e))
}

pub async fn read_file(kube: &Kube, f: &FileQuery) -> Result<Vec<u8>> {
    let api: Api<Pod> = Api::namespaced(kube.stream.clone(), &f.ns);
    let mut proc = api.exec(&f.pod, ["cat", "--", &f.path], &params(f.container())).await.map_err(exec_error)?;
    let mut out = Vec::new();
    let mut stdout = proc.stdout().ok_or_else(|| anyhow!("no output stream"))?;
    (&mut stdout).take(MAX_BYTES as u64 + 1).read_to_end(&mut out).await?;
    if out.len() > MAX_BYTES {
        proc.abort();
        bail!("{} is larger than {} MiB", f.path, MAX_BYTES >> 20);
    }
    drop(stdout);
    finish(proc, Vec::new()).await?;
    Ok(out)
}

/// The upload's script: the bytes go to a file beside the target first, and
/// over the target only once all `$2` of them are there, so an upload cut
/// short (a dropped connection, a timeout) leaves the old file as it was.
/// `cat >` keeps the target's owner, mode and inode (a mounted file cannot be
/// renamed over). Where no file can be made beside it, it is written in place.
/// The file beside it is made new (noclobber, so a link someone put at that
/// name in a shared directory such as /tmp is not followed) and private to its
/// owner, as the bytes may be a key or a password.
const UPLOAD_SCRIPT: &str = r#"tmp="$1.podlight-upload"
rm -f "$tmp" 2>/dev/null
if (umask 077; set -C; : > "$tmp") 2>/dev/null; then
  head -c "$2" > "$tmp" && [ "$(wc -c < "$tmp")" -eq "$2" ] && cat "$tmp" > "$1"
  rc=$?
  rm -f "$tmp"
  [ "$rc" -eq 0 ] || exit "$rc"
else
  head -c "$2" > "$1" || exit 1
fi
wc -c < "$1""#;

/// Upload without relying on closing stdin, which can end the exec session
/// before the last bytes reach the container: `head -c SIZE` exits once it has
/// them all, and prints back the size written, which must match.
pub async fn write_file(kube: &Kube, f: &FileQuery, data: &[u8]) -> Result<()> {
    let api: Api<Pod> = Api::namespaced(kube.stream.clone(), &f.ns);
    let size = data.len().to_string();
    // The path and size are arguments ($1, $2), never part of the script.
    let cmd = ["sh", "-c", UPLOAD_SCRIPT, "sh", &f.path, &size];
    let mut proc = api.exec(&f.pod, cmd, &upload_params(f.container())).await.map_err(exec_error)?;
    let mut stdin = proc.stdin().ok_or_else(|| anyhow!("no input stream"))?;
    let mut stdout = proc.stdout().ok_or_else(|| anyhow!("no output stream"))?;
    let mut stderr = proc.stderr().ok_or_else(|| anyhow!("no error stream"))?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    // A minute, plus ten seconds per MiB.
    let limit = std::time::Duration::from_secs(60 + 10 * (data.len() as u64 >> 20));
    let io = async {
        let write = async {
            stdin.write_all(data).await?;
            stdin.flush().await
        };
        let (w, _, _) = tokio::join!(write, stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
        w
    };
    match tokio::time::timeout(limit, io).await {
        Ok(r) => r?,
        Err(_) => {
            proc.abort();
            bail!("the upload did not finish within {}s", limit.as_secs());
        }
    }
    drop(stdin);
    let status = match proc.take_status() {
        Some(s) => s.await,
        None => None,
    };
    if let Some(s) = status.filter(|s| s.status.as_deref() != Some("Success")) {
        let e = String::from_utf8_lossy(&err).trim().to_string();
        bail!("{}", if e.is_empty() { s.message.unwrap_or_else(|| "failed".into()) } else { e });
    }
    let written = String::from_utf8_lossy(&out).trim().to_string();
    if written != size {
        bail!("only {written} of {size} bytes arrived; try again");
    }
    Ok(())
}

pub fn record(kube: &Kube, f: &FileQuery, upload: bool, result: &str) {
    if let Item::Cmd(cmd) = f.kubectl(&Cmds { context: &kube.context }, upload) {
        history::add(
            &kube.context,
            history::Kind::Command,
            "cp",
            &format!("web: pods {}/{} {}", f.ns, f.pod, f.path),
            &cmd,
            result,
        );
    }
}

pub async fn download(State(srv): S, Query(f): Query<FileQuery>) -> Response {
    let run = async {
        writable(srv.readonly)?;
        f.check()?;
        let kube = srv.current().await.kube;
        let out = read_file(&kube, &f).await;
        record(&kube, &f, false, out.as_ref().map(|_| "ok".to_string()).unwrap_or_else(|e| e.to_string()).as_str());
        out.map_err(|e| ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}")))
    };
    match run.await {
        Ok(bytes) => {
            let disposition = format!("attachment; filename=\"{}\"", file_name(&f.path));
            let mut r = bytes.into_response();
            let h = r.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
            if let Ok(v) = HeaderValue::from_str(&disposition) {
                h.insert(header::CONTENT_DISPOSITION, v);
            }
            r
        }
        Err(e) => e.into_response(),
    }
}

pub async fn upload(State(srv): S, Query(f): Query<FileQuery>, body: Bytes) -> ApiResult {
    writable(srv.readonly)?;
    f.check()?;
    if body.len() > MAX_BYTES {
        return Err(bad(format!("files up to {} MiB", MAX_BYTES >> 20)));
    }
    let kube = srv.current().await.kube;
    let out = write_file(&kube, &f, &body).await;
    record(&kube, &f, true, out.as_ref().map(|_| "ok".to_string()).unwrap_or_else(|e| e.to_string()).as_str());
    out.map_err(|e| ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    Ok(Json(json!({ "message": format!("Uploaded {} bytes to {}", body.len(), f.path) })))
}

/// `what=files`: the kubectl cp for a download and an upload.
pub fn explain(c: &Cmds, ns: &str, pod: &str, container: Option<String>, path: &str) -> Vec<Item> {
    let f = FileQuery { ns: ns.into(), pod: pod.into(), container, path: path.into() };
    vec![
        explain::note("The page runs cat in the container through the exec API, as kubectl cp runs tar:"),
        f.kubectl(c, false),
        f.kubectl(c, true),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_paths_and_names() {
        let f = |path: &str| FileQuery { ns: "a".into(), pod: "p".into(), container: None, path: path.into() };
        assert!(f("/etc/hosts").check().is_ok());
        for bad in ["etc/hosts", "/tmp/", "", "/a\0b"] {
            assert!(f(bad).check().is_err(), "{bad:?}");
        }
        assert_eq!(file_name("/etc/nginx/nginx.conf"), "nginx.conf");
        assert_eq!(file_name("/tmp/a b\"c"), "a_b_c");
        assert_eq!(file_name("/.."), "download");
    }
}
