//! A small HTTP load test against a local port-forward: N requests over C
//! connections, each a plain HTTP/1.1 request with `Connection: close`.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub port: u16,
    pub requests: usize,
    pub concurrency: usize,
    pub method: String,
    pub path: String,
}

impl Spec {
    /// The prompt's text for this spec.
    pub fn prompt_text(&self) -> String {
        format!("requests={} concurrency={} method={} path={}", self.requests, self.concurrency, self.method, self.path)
    }

    /// Parse `requests=200 concurrency=10 method=GET path=/health`; missing keys keep defaults.
    pub fn parse(port: u16, input: &str) -> Result<Self> {
        let mut s = Spec { port, requests: 200, concurrency: 10, method: "GET".into(), path: "/".into() };
        for word in input.split_whitespace() {
            let (k, v) = word.split_once('=').ok_or_else(|| anyhow!("expected key=value, got {word:?}"))?;
            match k {
                "requests" | "n" => s.requests = v.parse().map_err(|_| anyhow!("bad requests {v:?}"))?,
                "concurrency" | "c" => s.concurrency = v.parse().map_err(|_| anyhow!("bad concurrency {v:?}"))?,
                "method" | "m" => s.method = v.to_uppercase(),
                "path" | "p" => s.path = v.to_string(),
                _ => bail!("unknown setting {k:?} (requests, concurrency, method, path)"),
            }
        }
        if !(1..=100_000).contains(&s.requests) || !(1..=1_000).contains(&s.concurrency) {
            bail!("requests must be 1-100000 and concurrency 1-1000");
        }
        if !s.path.starts_with('/') {
            s.path.insert(0, '/');
        }
        Ok(s)
    }

    /// In read-only mode a benchmark may only read: GET or HEAD, since 200
    /// DELETEs or POSTs through a port-forward change the app's data.
    pub fn check_readonly(&self, readonly: bool) -> Result<()> {
        if readonly && !matches!(self.method.as_str(), "GET" | "HEAD") {
            bail!("read-only mode: a benchmark may only send GET or HEAD, not {}", self.method);
        }
        Ok(())
    }
}

/// One request: the status code and bytes received, or an error.
async fn one(spec: &Spec) -> Result<(u16, usize)> {
    let mut sock = TcpStream::connect(("127.0.0.1", spec.port)).await?;
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: localhost:{}\r\nUser-Agent: podlight-bench\r\nConnection: close\r\n\r\n",
        spec.method, spec.path, spec.port
    );
    sock.write_all(req.as_bytes()).await?;
    let buf = read_response(&mut sock, spec.method == "HEAD").await?;
    let line = final_response(&buf).split(|b| *b == b'\n').next().unwrap_or_default();
    let status = std::str::from_utf8(line)
        .ok()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| anyhow!("no HTTP status line"))?;
    Ok((status, buf.len()))
}

/// Read one response, stopping at the end of its body (Content-Length or the last
/// chunk) rather than waiting for the server to close, which a port-forward can
/// pass on late.
async fn read_response(sock: &mut TcpStream, head_only: bool) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            return Ok(buf);
        }
        buf.extend_from_slice(&chunk[..n]);
        if body_complete(&buf, head_only) {
            return Ok(buf);
        }
    }
}

/// The response after any interim ones (`100 Continue`, `103 Early Hints`):
/// a server may send those first, and the request is answered only by the
/// final one. Empty while only interim responses have arrived.
fn final_response(mut buf: &[u8]) -> &[u8] {
    loop {
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { return buf };
        // The status line only: without a reason phrase (`HTTP/1.1 103\r\n`),
        // splitting the whole head would run the code into the next header.
        let line = buf[..end].split(|b| *b == b'\n').next().unwrap_or_default();
        let status = line.split(|b| b.is_ascii_whitespace()).filter(|t| !t.is_empty()).nth(1).unwrap_or_default();
        // 101 Switching Protocols is final: nothing HTTP follows it.
        if status.len() != 3 || status[0] != b'1' || status == b"101" {
            return buf;
        }
        buf = &buf[end + 4..];
    }
}

/// Whether `buf` holds a whole response, judged by its headers. The answer
/// to a HEAD request (`head_only`) has no body, whatever its Content-Length says.
fn body_complete(buf: &[u8], head_only: bool) -> bool {
    let buf = final_response(buf);
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { return false };
    if head_only {
        return true;
    }
    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
    let body = &buf[end + 4..];
    let header = |name: &str| head.lines().find_map(|l| l.strip_prefix(name).map(|v| v.trim().to_string()));
    if let Some(len) = header("content-length:").and_then(|v| v.parse::<usize>().ok()) {
        return body.len() >= len;
    }
    if header("transfer-encoding:").is_some_and(|v| v.contains("chunked")) {
        return body.ends_with(b"0\r\n\r\n");
    }
    // 1xx, 204 and 304 have no body.
    let status = head.split_whitespace().nth(1).unwrap_or("");
    status.starts_with('1') || status == "204" || status == "304"
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub elapsed: Duration,
    pub latencies: Vec<Duration>,
    pub statuses: BTreeMap<u16, usize>,
    pub errors: BTreeMap<String, usize>,
    pub bytes: usize,
}

pub async fn run(spec: Spec) -> Outcome {
    let spec = Arc::new(spec);
    let next = Arc::new(AtomicUsize::new(0));
    let start = Instant::now();
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..spec.concurrency.min(spec.requests) {
        let (spec, next) = (spec.clone(), next.clone());
        workers.spawn(async move {
            let mut out = Vec::new();
            while next.fetch_add(1, Ordering::Relaxed) < spec.requests {
                let t = Instant::now();
                let r = match tokio::time::timeout(TIMEOUT, one(&spec)).await {
                    Ok(r) => r.map_err(|e| e.to_string()),
                    Err(_) => Err(format!("timed out after {}s", TIMEOUT.as_secs())),
                };
                out.push((t.elapsed(), r));
            }
            out
        });
    }
    let mut o = Outcome::default();
    while let Some(Ok(results)) = workers.join_next().await {
        for (latency, r) in results {
            match r {
                Ok((status, bytes)) => {
                    o.latencies.push(latency);
                    *o.statuses.entry(status).or_default() += 1;
                    o.bytes += bytes;
                }
                Err(e) => *o.errors.entry(e).or_default() += 1,
            }
        }
    }
    o.elapsed = start.elapsed();
    o.latencies.sort();
    o
}

fn ms(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms < 10.0 { format!("{ms:.2}ms") } else { format!("{ms:.0}ms") }
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let i = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

/// The report shown in a text view.
pub fn report(spec: &Spec, o: &Outcome) -> String {
    let done = o.latencies.len();
    let failed: usize = o.errors.values().sum();
    let secs = o.elapsed.as_secs_f64().max(1e-9);
    let mut lines = vec![
        format!("Target       {} http://localhost:{}{}", spec.method, spec.port, spec.path),
        format!("Requests     {} over {} connections", spec.requests, spec.concurrency),
        format!("Duration     {:.2}s", secs),
        format!("Throughput   {:.1} requests/s", (done + failed) as f64 / secs),
        format!("Received     {:.1} KiB", o.bytes as f64 / 1024.0),
        String::new(),
        "Status codes".into(),
    ];
    lines.extend(o.statuses.iter().map(|(code, n)| format!("  {code}  {n}")));
    if o.statuses.is_empty() {
        lines.push("  none".into());
    }
    if failed > 0 {
        lines.push(String::new());
        lines.push(format!("Errors       {failed}"));
        lines.extend(o.errors.iter().map(|(e, n)| format!("  {n} × {e}")));
    }
    if done > 0 {
        let l = &o.latencies;
        lines.push(String::new());
        lines.push("Latency".into());
        for (name, p) in [("min", 0.0), ("p50", 50.0), ("p90", 90.0), ("p99", 99.0), ("max", 100.0)] {
            let d = percentile(l, p);
            let bar = "█".repeat(((d.as_secs_f64() / l[l.len() - 1].as_secs_f64().max(1e-9)) * 40.0).round() as usize);
            lines.push(format!("  {name:<4} {:>9}  {bar}", ms(d)));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_benchmarks_only_read() {
        let get = Spec::parse(1, "").unwrap();
        assert!(get.check_readonly(true).is_ok());
        let delete = Spec::parse(1, "method=delete").unwrap();
        assert!(delete.check_readonly(true).is_err());
        assert!(delete.check_readonly(false).is_ok());
    }

    #[test]
    fn parses_spec() {
        let s = Spec::parse(8080, "requests=50 concurrency=5 method=post path=health").unwrap();
        assert_eq!((s.requests, s.concurrency, s.method.as_str(), s.path.as_str()), (50, 5, "POST", "/health"));
        let d = Spec::parse(8080, "").unwrap();
        assert_eq!(Spec::parse(8080, &d.prompt_text()).unwrap(), d);
        assert!(Spec::parse(8080, "requests=0").is_err());
        assert!(Spec::parse(8080, "rps=10").is_err());
    }

    #[test]
    fn knows_when_a_body_is_complete() {
        assert!(!body_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc", false));
        assert!(body_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabcde", false));
        assert!(!body_complete(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n", false));
        assert!(body_complete(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n", false));
        assert!(body_complete(b"HTTP/1.1 204 No Content\r\n\r\n", false));
        assert!(!body_complete(b"HTTP/1.1 200 OK\r\n\r\nuntil close", false));
        // HEAD: the headers are the whole answer, Content-Length or not.
        assert!(body_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n", true));
        assert!(!body_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n", true));
        // An interim response is not the answer: read on to the final one.
        let hints = b"HTTP/1.1 103 Early Hints\r\nLink: </app.css>\r\n\r\n";
        assert!(!body_complete(hints, false));
        assert!(!body_complete(hints, true));
        let full = [&hints[..], b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"].concat();
        assert!(body_complete(&full, false));
        assert!(final_response(&full).starts_with(b"HTTP/1.1 200 OK"));
        // An interim response without a reason phrase is still interim.
        let bare = b"HTTP/1.1 103\r\nLink: </app.css>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        assert!(final_response(bare).starts_with(b"HTTP/1.1 200 OK"));
        assert!(!body_complete(b"HTTP/1.1 103\r\nLink: </app.css>\r\n\r\n", false));
    }

    #[tokio::test]
    async fn benchmarks_a_local_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").await;
                });
            }
        });
        let spec = Spec::parse(port, "requests=30 concurrency=4").unwrap();
        let o = run(spec.clone()).await;
        assert_eq!(o.statuses.get(&204), Some(&30));
        assert!(o.errors.is_empty());
        let text = report(&spec, &o);
        assert!(text.contains("204  30") && text.contains("p99"));
    }
}
