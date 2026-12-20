//! Port-forwards started from the page. They live as long as the web server
//! (stopping it stops them) and are listed, opened, benchmarked and stopped
//! from the page.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use anyhow::{Result, anyhow, bail};
use jiff::Timestamp;
use serde::Serialize;

use crate::{
    explain::{self, Item},
    k8s::{self, Kube},
};

/// Errors kept per forward.
const KEEP_ERRORS: usize = 20;

pub struct Forward {
    pub id: u64,
    pub ns: String,
    /// What was asked for, e.g. `Service/web`.
    pub target: String,
    pub pod: String,
    pub local: u16,
    pub remote: u16,
    pub started: Timestamp,
    errors: Arc<Mutex<VecDeque<String>>>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Serialize)]
pub struct ForwardInfo {
    pub id: u64,
    pub ns: String,
    pub target: String,
    pub pod: String,
    pub local: u16,
    pub remote: u16,
    pub url: String,
    pub started: Timestamp,
    pub errors: Vec<String>,
}

impl Forward {
    pub fn info(&self) -> ForwardInfo {
        ForwardInfo {
            id: self.id,
            ns: self.ns.clone(),
            target: self.target.clone(),
            pod: self.pod.clone(),
            local: self.local,
            remote: self.remote,
            url: format!("http://127.0.0.1:{}/", self.local),
            started: self.started,
            errors: self.errors.lock().map(|e| e.iter().cloned().collect()).unwrap_or_default(),
        }
    }

    /// `kubectl port-forward` for the same thing. It names the pod even for a
    /// Service: `remote` is a pod port, and kubectl would read the port after
    /// `svc/NAME` as one of the Service's ports.
    pub fn kubectl(&self, cmds: &explain::Cmds) -> Item {
        cmds.kubectl(&format!(
            "port-forward -n {} pod/{} {}:{}",
            explain::q(&self.ns),
            explain::q(&self.pod),
            self.local,
            self.remote
        ))
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

#[derive(Default)]
pub struct Forwards {
    next: std::sync::atomic::AtomicU64,
    list: Mutex<Vec<Forward>>,
}

impl Forwards {
    pub fn infos(&self) -> Vec<ForwardInfo> {
        self.list.lock().map(|l| l.iter().map(Forward::info).collect()).unwrap_or_default()
    }

    pub fn kubectl(&self, cmds: &explain::Cmds) -> Vec<Item> {
        self.list.lock().map(|l| l.iter().map(|f| f.kubectl(cmds)).collect()).unwrap_or_default()
    }

    pub fn local_port(&self, id: u64) -> Option<u16> {
        self.list.lock().ok()?.iter().find(|f| f.id == id).map(|f| f.local)
    }

    pub fn stop(&self, id: u64) -> Option<String> {
        let mut l = self.list.lock().ok()?;
        let i = l.iter().position(|f| f.id == id)?;
        let f = l.remove(i);
        f.stop();
        Some(format!("{} {}:{}", f.target, f.local, f.remote))
    }

    pub fn stop_all(&self) {
        if let Ok(mut l) = self.list.lock() {
            l.drain(..).for_each(|f| f.stop());
        }
    }

    /// Forward to a pod or service: the given `LOCAL:REMOTE` pairs, else the
    /// object's `podlight.io/port-forwards` annotation, else its first port.
    pub async fn start(&self, kube: &Kube, kind: &str, ns: &str, name: &str, ports: &str) -> Result<Vec<ForwardInfo>> {
        if !matches!(kind, "Pod" | "Service") {
            bail!("port-forward works on pods and services, not {kind}");
        }
        let (pod, default_port, annotation) = kube.resolve_forward(kind, ns, name, None).await?;
        let pairs = if !ports.trim().is_empty() {
            parse_pairs(ports)?
        } else if let Some(a) = annotation.filter(|a| !a.trim().is_empty()) {
            parse_pairs(&a)?
        } else {
            let remote = default_port.ok_or_else(|| anyhow!("{kind} {name} declares no port; give LOCAL:REMOTE"))?;
            vec![(0, remote)]
        };
        // All or nothing: a pair that fails stops the ones started before it,
        // so an error does not leave forwards running that the page never listed.
        let mut started: Vec<Forward> = Vec::new();
        let stop_started = |started: &[Forward]| started.iter().for_each(Forward::stop);
        for (local, remote) in pairs {
            let local = match if local == 0 { pick_local(remote) } else { Ok(local) } {
                Ok(l) => l,
                Err(e) => {
                    stop_started(&started);
                    return Err(e);
                }
            };
            let errors = Arc::new(Mutex::new(VecDeque::new()));
            let sink = errors.clone();
            let task = kube.start_forward(ns, &pod, local, remote, move |e| {
                if let Ok(mut q) = sink.lock() {
                    if q.len() >= KEEP_ERRORS {
                        q.pop_front();
                    }
                    q.push_back(format!("{} {e}", Timestamp::now().strftime("%H:%M:%S")));
                }
            });
            let task = match task {
                Ok(t) => t,
                Err(e) => {
                    stop_started(&started);
                    return Err(e);
                }
            };
            started.push(Forward {
                id: self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
                ns: ns.to_string(),
                target: format!("{kind}/{name}"),
                pod: pod.clone(),
                local,
                remote,
                started: Timestamp::now(),
                errors,
                task,
            });
        }
        let out = started.iter().map(Forward::info).collect();
        if let Ok(mut l) = self.list.lock() {
            l.extend(started);
        }
        Ok(out)
    }
}

/// `LOCAL:REMOTE` pairs; a bare `REMOTE` (or `:REMOTE`) picks the local port.
fn parse_pairs(text: &str) -> Result<Vec<(u16, u16)>> {
    let auto: Vec<&str> = text.split([',', ' ']).map(str::trim).filter(|p| !p.is_empty()).collect();
    auto.iter()
        .map(|p| match p.strip_prefix(':') {
            Some(r) => {
                r.parse::<u16>().ok().filter(|r| *r > 0).map(|r| (0, r)).ok_or_else(|| anyhow!("bad port {p:?}"))
            }
            None => k8s::parse_port_pairs(p).map(|v| v[0]),
        })
        .collect()
}

/// The remote port itself when it is free and not privileged, else any free port.
fn pick_local(remote: u16) -> Result<u16> {
    if remote >= 1024 && std::net::TcpListener::bind(("127.0.0.1", remote)).is_ok() {
        return Ok(remote);
    }
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs() {
        assert_eq!(parse_pairs("8080:80").unwrap(), [(8080, 80)]);
        assert_eq!(parse_pairs("9090, :80").unwrap(), [(9090, 9090), (0, 80)]);
        assert!(parse_pairs("x:80").is_err());
        assert!(parse_pairs(":0").is_err());
        let p = pick_local(80).unwrap();
        assert!(p != 80 && p > 0);
    }
}
