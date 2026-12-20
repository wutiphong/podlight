//! Terminals in the page: shell (exec), attach, and an ephemeral debug
//! container, bridged between a WebSocket and the pod's exec/attach stream.
//!
//! Protocol: the page sends text frames `{"t":"in","d":"..."}` (keystrokes)
//! and `{"t":"resize","cols":N,"rows":N}`; the server sends the terminal's
//! output as binary frames, and status lines as text frames
//! `{"t":"info"|"exit"|"error","msg":"..."}`.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use axum::extract::ws::{Message, WebSocket};
use futures::{SinkExt, StreamExt};
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Api,
    api::{AttachParams, AttachedProcess, Patch, PatchParams, TerminalSize},
};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};

use crate::{explain, history, k8s::Kube};

/// What the shell runs: bash when the image has it, else sh.
const SHELL: &str = "export TERM=xterm-256color; command -v bash >/dev/null 2>&1 && exec bash || exec sh";

#[derive(Deserialize, Clone, Debug)]
pub struct TermQuery {
    /// `shell`, `attach` or `debug`.
    pub mode: String,
    pub ns: String,
    pub pod: String,
    pub container: Option<String>,
    /// Debug image (default `PODLIGHT_DEBUG_IMAGE`, else busybox; `/api/info` gives it).
    pub image: Option<String>,
}

impl TermQuery {
    pub fn check(&self) -> Result<()> {
        if !matches!(self.mode.as_str(), "shell" | "attach" | "debug") {
            bail!("mode must be shell, attach or debug");
        }
        if self.ns.is_empty() || self.pod.is_empty() {
            bail!("missing namespace or pod");
        }
        Ok(())
    }

    fn container(&self) -> Option<String> {
        self.container.clone().filter(|c| !c.is_empty())
    }

    fn image(&self) -> String {
        // Trimmed, as the page's confirm shows it.
        self.image
            .as_deref()
            .map(str::trim)
            .filter(|i| !i.is_empty())
            .map_or_else(crate::app::debug_image, String::from)
    }

    /// The kubectl command that opens the same terminal.
    /// `target` is the container, when known (else kubectl picks the default).
    pub fn kubectl(&self, cmds: &explain::Cmds, target: Option<&str>) -> explain::Item {
        let q = explain::q;
        let c = |name: Option<&str>| name.map(|n| format!(" -c {}", q(n))).unwrap_or_default();
        match self.mode.as_str() {
            "attach" => cmds.kubectl(&format!("attach -it -n {} {}{}", q(&self.ns), q(&self.pod), c(target))),
            "debug" => cmds.kubectl(&format!(
                "debug -it -n {} {} --image {}{} --profile general -- sh",
                q(&self.ns),
                q(&self.pod),
                q(&self.image()),
                target.map(|t| format!(" --target {}", q(t))).unwrap_or_default()
            )),
            _ => cmds.kubectl(&format!("exec -it -n {} {}{} -- sh", q(&self.ns), q(&self.pod), c(target))),
        }
    }
}

fn status(t: &str, msg: impl Into<String>) -> Message {
    Message::Text(json!({ "t": t, "msg": msg.into() }).to_string().into())
}

fn params(container: &str) -> AttachParams {
    AttachParams {
        container: Some(container.to_string()),
        stdin: true,
        stdout: true,
        stderr: false,
        tty: true,
        ..Default::default()
    }
}

/// 4 random hex digits for a debug container's name.
fn suffix() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    format!("{:04x}", (n ^ std::process::id()) & 0xffff)
}

/// Add an ephemeral container targeting `target` and wait for it to run.
async fn add_debug_container(
    api: &Api<Pod>,
    pod: &str,
    target: &str,
    image: &str,
    progress: &mut (impl SinkExt<Message> + Unpin),
) -> Result<String> {
    let name = format!("debugger-{}", suffix());
    let patch = json!({ "spec": { "ephemeralContainers": [{
        "name": name,
        "image": image,
        "command": ["sh"],
        "stdin": true,
        "tty": true,
        "targetContainerName": target,
    }]}});
    api.patch_ephemeral_containers(pod, &PatchParams::default(), &Patch::Strategic(patch)).await?;
    let _ = progress
        .send(status("info", format!("Added debug container {name} ({image}); waiting for it to start…")))
        .await;
    for _ in 0..60 {
        let p = api.get(pod).await?;
        let st = p.status.and_then(|s| s.ephemeral_container_statuses).unwrap_or_default();
        if let Some(s) = st.iter().find(|s| s.name == name) {
            let state = s.state.clone().unwrap_or_default();
            if state.running.is_some() {
                return Ok(name);
            }
            if let Some(t) = state.terminated {
                bail!("debug container exited: {}", t.reason.unwrap_or_default());
            }
            if let Some(w) = state.waiting
                && matches!(w.reason.as_deref(), Some("ErrImagePull" | "ImagePullBackOff" | "InvalidImageName"))
            {
                bail!("debug container cannot start: {}", w.message.or(w.reason).unwrap_or_default());
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Err(anyhow!("debug container {name} did not start within 60s"))
}

/// Run one terminal session until either side closes or the server stops.
pub async fn run(kube: Kube, q: TermQuery, socket: WebSocket, mut shutdown: watch::Receiver<bool>) {
    let (mut tx, mut rx) = socket.split();
    let api: Api<Pod> = Api::namespaced(kube.stream.clone(), &q.ns);
    let cmds = explain::Cmds { context: &kube.context };
    let opened: Result<(AttachedProcess, String)> = async {
        let target = match q.container() {
            Some(c) => c,
            None => {
                kube.default_container(&q.ns, &q.pod).await?.ok_or_else(|| anyhow!("{} has no containers", q.pod))?
            }
        };
        let proc = match q.mode.as_str() {
            "attach" => api.attach(&q.pod, &params(&target)).await?,
            "debug" => {
                let name = add_debug_container(&api, &q.pod, &target, &q.image(), &mut tx).await?;
                api.attach(&q.pod, &params(&name)).await?
            }
            _ => api.exec(&q.pod, ["sh", "-c", SHELL], &params(&target)).await?,
        };
        Ok((proc, target))
    }
    .await;
    let what = format!("pods {}/{}", q.ns, q.pod);
    let (mut proc, target) = match opened {
        Ok(p) => p,
        Err(e) => {
            history::add(
                &kube.context,
                history::Kind::Write,
                &q.mode,
                &what,
                &format!("web: {}", q.mode),
                &e.to_string(),
            );
            let _ = tx.send(status("error", format!("{e:#}"))).await;
            return;
        }
    };
    if let explain::Item::Cmd(cmd) = q.kubectl(&cmds, Some(&target)) {
        history::add(&kube.context, history::Kind::Write, &q.mode, &format!("{what} ({target})"), &cmd, "ok");
    }
    let (Some(mut stdin), Some(mut stdout)) = (proc.stdin(), proc.stdout()) else {
        let _ = tx.send(status("error", "no terminal streams")).await;
        return;
    };
    let mut resize = proc.terminal_size();
    let exit = proc.take_status();
    let mut buf = vec![0u8; 16 * 1024];
    let reason = loop {
        tokio::select! {
            n = stdout.read(&mut buf) => match n {
                Ok(0) | Err(_) => break None,
                Ok(n) => if tx.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() { break None },
            },
            msg = rx.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                    match v["t"].as_str() {
                        Some("in") => {
                            let d = v["d"].as_str().unwrap_or_default();
                            if stdin.write_all(d.as_bytes()).await.is_err() { break None }
                        }
                        Some("resize") => {
                            let size = TerminalSize {
                                width: v["cols"].as_u64().unwrap_or(80).clamp(1, 1000) as u16,
                                height: v["rows"].as_u64().unwrap_or(24).clamp(1, 1000) as u16,
                            };
                            if let Some(r) = resize.as_mut() { let _ = r.send(size).await; }
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Binary(b))) => if stdin.write_all(&b).await.is_err() { break None },
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break Some("closed"),
                Some(Ok(_)) => {}
            },
            _ = shutdown.changed() => break Some("the web UI stopped"),
        }
    };
    drop(stdin);
    let msg = match (reason, exit) {
        (Some(r), _) => r.to_string(),
        (None, Some(st)) => match tokio::time::timeout(Duration::from_secs(2), st).await {
            Ok(Some(s)) if s.status.as_deref() == Some("Success") => "exited".into(),
            Ok(Some(s)) => {
                let m = s.message.unwrap_or_default();
                let code = m.rsplit("exit code ").next().filter(|c| c.trim().parse::<i64>().is_ok());
                code.map(|c| format!("exited with code {}", c.trim())).unwrap_or_else(|| format!("exited: {m}"))
            }
            _ => "exited".into(),
        },
        (None, None) => "exited".into(),
    };
    proc.abort();
    let _ = tx.send(status("exit", msg)).await;
    let _ = tx.close().await;
}
