//! Historical charts from Prometheus. Prometheus is reached through the API
//! server's service proxy (found by looking for a Prometheus service), or at
//! `PODLIGHT_PROMETHEUS_URL` (plain http, e.g. a port-forward).

use anyhow::{Context, Result, anyhow, bail};
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::k8s::Kube;

#[derive(Clone, Debug, PartialEq)]
pub enum Endpoint {
    /// `http://host:port/base`.
    Url { host: String, port: u16, base: String },
    /// A Service, reached through `/api/v1/namespaces/NS/services/NAME:PORT/proxy`.
    Service { ns: String, name: String, port: String },
}

impl Endpoint {
    pub fn describe(&self) -> String {
        match self {
            Endpoint::Url { host, port, base } => format!("http://{}{base}", host_port(host, *port)),
            Endpoint::Service { ns, name, port } => format!("service {ns}/{name}:{port}"),
        }
    }
}

/// `host:port`, with an IPv6 address in brackets (`[::1]:9090`).
pub fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

pub fn parse_url(url: &str) -> Result<Endpoint> {
    let rest = match url.strip_prefix("http://") {
        Some(r) => r,
        None if url.starts_with("https://") => {
            bail!("https is not supported for PODLIGHT_PROMETHEUS_URL: use a port-forward (http://localhost:9090)")
        }
        None => bail!("PODLIGHT_PROMETHEUS_URL must start with http://"),
    };
    let (hostport, base) = rest.split_once('/').map(|(h, b)| (h, format!("/{b}"))).unwrap_or((rest, String::new()));
    // An IPv6 address is in brackets (`[::1]:9090`); its colons are not the port's.
    let (host, port) = match hostport.strip_prefix('[') {
        Some(v6) => {
            let (h, rest) = v6.split_once(']').ok_or_else(|| anyhow!("bad address in {url}"))?;
            let port = match rest.strip_prefix(':') {
                Some(p) => p.parse().map_err(|_| anyhow!("bad port in {url}"))?,
                None if rest.is_empty() => 80,
                None => bail!("bad address in {url}"),
            };
            (h.to_string(), port)
        }
        None => match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().map_err(|_| anyhow!("bad port in {url}"))?),
            None => (hostport.to_string(), 80),
        },
    };
    Ok(Endpoint::Url { host, port, base: base.trim_end_matches('/').to_string() })
}

/// The most likely Prometheus server among the cluster's services.
pub fn pick_service(services: &[Value]) -> Option<Endpoint> {
    const NOT: [&str; 7] = ["alertmanager", "operator", "exporter", "pushgateway", "kube-state", "adapter", "blackbox"];
    let mut best: Option<(i32, Endpoint)> = None;
    for svc in services {
        let name = svc["metadata"]["name"].as_str().unwrap_or_default();
        let ns = svc["metadata"]["namespace"].as_str().unwrap_or_default();
        let label = svc["metadata"]["labels"]["app.kubernetes.io/name"].as_str().unwrap_or_default();
        if !(name.contains("prometheus") || label == "prometheus") || NOT.iter().any(|n| name.contains(n)) {
            continue;
        }
        let ports = svc["spec"]["ports"].as_array().cloned().unwrap_or_default();
        let port = ports
            .iter()
            .find(|p| p["port"] == 9090 || p["name"] == "web" || p["name"] == "http-web")
            .or(ports.first())
            .and_then(|p| p["port"].as_i64());
        let Some(port) = port else { continue };
        let score = match name {
            "prometheus-operated" => 1, // headless; works, but prefer a ClusterIP service
            n if n.ends_with("prometheus-server") || n.ends_with("-prometheus") || n == "prometheus" => 3,
            _ => 2,
        };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            let ep = Endpoint::Service { ns: ns.into(), name: name.into(), port: port.to_string() };
            best = Some((score, ep));
        }
    }
    best.map(|(_, ep)| ep)
}

/// `PODLIGHT_PROMETHEUS_URL`, else a Prometheus service in the cluster.
pub async fn locate(kube: &Kube) -> Result<Endpoint> {
    if let Ok(url) = std::env::var("PODLIGHT_PROMETHEUS_URL")
        && !url.trim().is_empty()
    {
        return parse_url(url.trim());
    }
    let req = http::Request::get("/api/v1/services").body(Vec::new())?;
    let v: Value = serde_json::from_str(&kube.client.request_text(req).await?)?;
    let items = v["items"].as_array().cloned().unwrap_or_default();
    pick_service(&items).ok_or_else(|| anyhow!("no Prometheus service found; set PODLIGHT_PROMETHEUS_URL"))
}

/// How long a request to `PODLIGHT_PROMETHEUS_URL` may take, as the API
/// client's read timeout bounds one through the service proxy.
const URL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Plain HTTP/1.1 GET, the whole body, within [`URL_TIMEOUT`]: a server that
/// takes the connection and never answers must not hold the view (or a web
/// or MCP request) for good.
async fn http_get(host: &str, port: u16, path: &str) -> Result<String> {
    let buf = tokio::time::timeout(URL_TIMEOUT, async {
        let mut sock = tokio::net::TcpStream::connect((host, port)).await.with_context(|| host_port(host, port))?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
            host_port(host, port)
        );
        sock.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await?;
        anyhow::Ok(buf)
    })
    .await
    .map_err(|_| anyhow!("{} did not answer within {}s", host_port(host, port), URL_TIMEOUT.as_secs()))??;
    // Split and join the chunks as bytes, and decode text only then: a chunk
    // may end inside a multi-byte character.
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("bad HTTP response"))?;
    let (head, body) = (String::from_utf8_lossy(&buf[..end]), &buf[end + 4..]);
    let body =
        if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(body) } else { body.to_vec() };
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// A chunked body's data. A chunk's size line may carry extensions
/// (`1a;name=value`), which are ignored.
fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
        let line = String::from_utf8_lossy(&rest[..eol]);
        let size = line.split(';').next().unwrap_or_default().trim();
        let after = &rest[eol + 2..];
        let Ok(n) = usize::from_str_radix(size, 16) else { break };
        if n == 0 || after.len() < n {
            break;
        }
        out.extend_from_slice(&after[..n]);
        rest = after[n..].strip_prefix(b"\r\n").unwrap_or(&after[n..]);
    }
    out
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A range query; one series of (unix seconds, value), summed over whatever
/// series came back.
pub async fn query_range(
    kube: &Kube,
    ep: &Endpoint,
    query: &str,
    start: Timestamp,
    end: Timestamp,
    step: SignedDuration,
) -> Result<Vec<(i64, f64)>> {
    let qs = format!(
        "query={}&start={}&end={}&step={}",
        encode(query),
        start.as_second(),
        end.as_second(),
        step.as_secs().max(1)
    );
    parse_matrix(&get(kube, ep, &format!("query_range?{qs}")).await?)
}

/// GET `/api/v1/{what}` from Prometheus, the body.
async fn get(kube: &Kube, ep: &Endpoint, what: &str) -> Result<String> {
    Ok(match ep {
        Endpoint::Url { host, port, base } => http_get(host, *port, &format!("{base}/api/v1/{what}")).await?,
        Endpoint::Service { ns, name, port } => {
            let path = format!("/api/v1/namespaces/{ns}/services/{name}:{port}/proxy/api/v1/{what}");
            kube.client.request_text(http::Request::get(path).body(Vec::new())?).await?
        }
    })
}

/// The path (on the API server for a Service, else on Prometheus itself)
/// of an instant query, for the `ctrl-k` explanations.
pub fn query_path(ep: &Endpoint, query: &str) -> String {
    let what = format!("/api/v1/query?query={}", encode(query));
    match ep {
        Endpoint::Url { base, .. } => format!("{base}{what}"),
        Endpoint::Service { ns, name, port } => format!("/api/v1/namespaces/{ns}/services/{name}:{port}/proxy{what}"),
    }
}

/// One series of an instant query: its labels and value.
pub type Sample = (std::collections::BTreeMap<String, String>, f64);

/// An instant query (`/api/v1/query`) now: each series with its labels.
pub async fn query(kube: &Kube, ep: &Endpoint, query: &str) -> Result<Vec<Sample>> {
    parse_vector(&get(kube, ep, &format!("query?query={}", encode(query))).await?)
}

fn parse_body(body: &str) -> Result<Value> {
    let v: Value = serde_json::from_str(body).with_context(|| {
        let first = body.lines().next().unwrap_or_default();
        format!("not a Prometheus response: {}", first.chars().take(120).collect::<String>())
    })?;
    if v["status"] != "success" {
        bail!("{}: {}", v["errorType"].as_str().unwrap_or("error"), v["error"].as_str().unwrap_or("query failed"));
    }
    Ok(v)
}

/// The series of an instant query's vector result; NaN and infinite values
/// are left out.
pub fn parse_vector(body: &str) -> Result<Vec<Sample>> {
    let v = parse_body(body)?;
    if v["data"]["resultType"] != "vector" {
        bail!("expected a vector result, got {}", v["data"]["resultType"]);
    }
    let mut out = Vec::new();
    for series in v["data"]["result"].as_array().into_iter().flatten() {
        let val = series["value"][1].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(f64::NAN);
        if !val.is_finite() {
            continue;
        }
        let labels = series["metric"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
            .collect();
        out.push((labels, val));
    }
    Ok(out)
}

pub fn parse_matrix(body: &str) -> Result<Vec<(i64, f64)>> {
    let v = parse_body(body)?;
    let mut sum: std::collections::BTreeMap<i64, f64> = Default::default();
    for series in v["data"]["result"].as_array().into_iter().flatten() {
        for p in series["values"].as_array().into_iter().flatten() {
            let t = p[0].as_f64().unwrap_or_default() as i64;
            let val = p[1].as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(f64::NAN);
            if val.is_finite() {
                *sum.entry(t).or_default() += val;
            }
        }
    }
    Ok(sum.into_iter().collect())
}

/// `30m`, `1h`, `6h`, `1d`, `7d`.
pub fn parse_range(s: &str) -> Result<SignedDuration> {
    let s = s.trim();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: i64 = n.parse().map_err(|_| anyhow!("expected a range like 30m, 1h, 6h, 1d, 7d"))?;
    let hours = |per: i64| n.checked_mul(per).and_then(SignedDuration::try_from_hours);
    // A number too large for a duration is out of range, not a panic.
    let d = match unit {
        "m" => SignedDuration::try_from_mins(n),
        "h" | "" => hours(1),
        "d" => hours(24),
        "w" => hours(24 * 7),
        _ => bail!("unknown unit {unit:?}: use m, h, d or w"),
    };
    let d = d.unwrap_or(SignedDuration::MAX);
    if d < SignedDuration::from_mins(5) || d > SignedDuration::from_hours(24 * 90) {
        bail!("range must be between 5m and 90d");
    }
    Ok(d)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    Cores,
    Bytes,
    BytesPerSec,
}

pub fn fmt(v: f64, unit: Unit) -> String {
    let bytes = |v: f64| {
        let units = ["B", "Ki", "Mi", "Gi", "Ti"];
        let mut v = v;
        let mut i = 0;
        while v.abs() >= 1024.0 && i < units.len() - 1 {
            v /= 1024.0;
            i += 1;
        }
        if v.abs() < 10.0 && i > 0 { format!("{v:.1}{}", units[i]) } else { format!("{v:.0}{}", units[i]) }
    };
    match unit {
        Unit::Cores if v < 1.0 => format!("{:.0}m", v * 1000.0),
        Unit::Cores => format!("{v:.2}"),
        Unit::Bytes => bytes(v),
        Unit::BytesPerSec => format!("{}/s", bytes(v)),
    }
}

/// The charts for an object: (title, unit, PromQL).
pub fn queries(kind: &str, ns: &str, name: &str) -> Option<Vec<(&'static str, Unit, String)>> {
    let sel = match kind {
        "Pod" => format!(r#"namespace="{ns}",pod="{name}""#),
        "Deployment" => format!(r#"namespace="{ns}",pod=~"{name}-[a-z0-9]+-[a-z0-9]+""#),
        "StatefulSet" => format!(r#"namespace="{ns}",pod=~"{name}-[0-9]+""#),
        "DaemonSet" | "ReplicaSet" | "Job" => format!(r#"namespace="{ns}",pod=~"{name}-[a-z0-9]+""#),
        "Namespace" => format!(r#"namespace="{name}""#),
        "Node" => {
            let n = format!(r#"node="{name}""#);
            let i = format!(r#"instance=~"{name}(:[0-9]+)?""#);
            let both = |metric: &str, rate: bool| {
                let one = |l: &str| {
                    if rate {
                        format!(r#"sum(rate({metric}{{{l},id="/"}}[5m]))"#)
                    } else {
                        format!(r#"sum({metric}{{{l},id="/"}})"#)
                    }
                };
                format!("{} or {}", one(&n), one(&i))
            };
            return Some(vec![
                ("CPU", Unit::Cores, both("container_cpu_usage_seconds_total", true)),
                ("Memory (working set)", Unit::Bytes, both("container_memory_working_set_bytes", false)),
                ("Network receive", Unit::BytesPerSec, both("container_network_receive_bytes_total", true)),
            ]);
        }
        _ => return None,
    };
    Some(vec![
        ("CPU", Unit::Cores, format!(r#"sum(rate(container_cpu_usage_seconds_total{{{sel},container!=""}}[5m]))"#)),
        (
            "Memory (working set)",
            Unit::Bytes,
            format!(r#"sum(container_memory_working_set_bytes{{{sel},container!=""}})"#),
        ),
        (
            "Network receive",
            Unit::BytesPerSec,
            format!(r#"sum(rate(container_network_receive_bytes_total{{{sel}}}[5m]))"#),
        ),
        (
            "Network transmit",
            Unit::BytesPerSec,
            format!(r#"sum(rate(container_network_transmit_bytes_total{{{sel}}}[5m]))"#),
        ),
    ])
}

/// Points across the chart's width; ~one per column.
pub const WIDTH: usize = 100;
const HEIGHT: usize = 8;

/// A block chart, `HEIGHT` rows tall, with the y scale on the left and time below.
pub fn render(title: &str, unit: Unit, points: &[(i64, f64)], start: Timestamp, end: Timestamp) -> Vec<String> {
    let mut out = vec![title.to_string()];
    if points.is_empty() {
        out.push("  no data in this range".into());
        return out;
    }
    let (t0, t1) = (start.as_second(), end.as_second().max(start.as_second() + 1));
    // Bucket into columns; a column with no sample stays empty.
    let mut cols: Vec<Option<f64>> = vec![None; WIDTH];
    for (t, v) in points.iter().filter(|(t, _)| (t0..=t1).contains(t)) {
        let c = (((t - t0) as f64 / (t1 - t0) as f64) * (WIDTH - 1) as f64).round() as usize;
        if let Some(slot) = cols.get_mut(c) {
            *slot = Some(slot.map_or(*v, |o: f64| o.max(*v)));
        }
    }
    // Bridge short gaps (fewer samples than columns) with the previous value.
    let mut last_seen: Option<(usize, f64)> = None;
    for c in 0..WIDTH {
        let Some(v) = cols[c] else { continue };
        if let Some((p, pv)) = last_seen
            && c - p <= 3
        {
            cols[p + 1..c].iter_mut().for_each(|x| *x = Some(pv));
        }
        last_seen = Some((c, v));
    }
    let vals: Vec<f64> = points.iter().map(|p| p.1).collect();
    let max = vals.iter().cloned().fold(f64::MIN, f64::max);
    let min = vals.iter().cloned().fold(f64::MAX, f64::min);
    let avg = vals.iter().sum::<f64>() / vals.len() as f64;
    let last = vals[vals.len() - 1];
    out[0] = format!(
        "{title}   now {}  avg {}  min {}  max {}",
        fmt(last, unit),
        fmt(avg, unit),
        fmt(min, unit),
        fmt(max, unit)
    );
    let top = if max > 0.0 { max * 1.05 } else { 1.0 };
    const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    for row in (0..HEIGHT).rev() {
        let label = match row {
            r if r == HEIGHT - 1 => fmt(top, unit),
            r if r == HEIGHT / 2 => fmt(top / 2.0, unit),
            0 => fmt(0.0, unit),
            _ => String::new(),
        };
        let line: String = cols
            .iter()
            .map(|c| match c {
                None => ' ',
                Some(v) => {
                    let eighths = ((v / top) * (HEIGHT * 8) as f64).round() as i64 - (row * 8) as i64;
                    BLOCKS[eighths.clamp(0, 8) as usize]
                }
            })
            .collect();
        out.push(format!("{label:>9} ┤{line}"));
    }
    out.push(format!("{:>9} └{}", "", "─".repeat(WIDTH)));
    let at = |t: i64| {
        let fmt = if t1 - t0 > 86_400 { "%m-%d %H:%M" } else { "%H:%M" };
        Timestamp::from_second(t).map(|d| crate::history::local(d, fmt)).unwrap_or_default()
    };
    let (a, b, c) = (at(t0), at((t0 + t1) / 2), at(t1));
    let gap = (WIDTH - a.len() - b.len() - c.len()) / 2;
    out.push(format!(
        "{:>9}  {a}{}{b}{}{c}",
        "",
        " ".repeat(gap),
        " ".repeat(WIDTH - a.len() - b.len() - c.len() - gap)
    ));
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finds_prometheus() {
        let svc = |ns: &str, name: &str, port: i64| json!({"metadata": {"namespace": ns, "name": name}, "spec": {"ports": [{"name": "http", "port": port}]}});
        let all = [
            svc("monitoring", "prometheus-operated", 9090),
            svc("monitoring", "kube-prometheus-stack-alertmanager", 9093),
            svc("monitoring", "kube-prometheus-stack-prometheus", 9090),
            svc("monitoring", "prometheus-node-exporter", 9100),
        ];
        assert_eq!(
            pick_service(&all),
            Some(Endpoint::Service {
                ns: "monitoring".into(),
                name: "kube-prometheus-stack-prometheus".into(),
                port: "9090".into()
            })
        );
        assert_eq!(pick_service(&all[1..2]), None);
        assert_eq!(
            parse_url("http://localhost:9090/prom/").unwrap(),
            Endpoint::Url { host: "localhost".into(), port: 9090, base: "/prom".into() }
        );
        assert!(parse_url("https://prom.example.com").is_err());
        let v6 = parse_url("http://[::1]:9090").unwrap();
        assert_eq!(v6, Endpoint::Url { host: "::1".into(), port: 9090, base: String::new() });
        assert_eq!(parse_url(&v6.describe()).unwrap(), v6);
        assert_eq!(parse_url("http://[fd00::1]/prom").unwrap().describe(), "http://[fd00::1]:80/prom");
        assert!(parse_url("http://[::1:9090").is_err());
    }

    #[test]
    fn parses_ranges_and_matrix() {
        assert_eq!(parse_range("30m").unwrap(), SignedDuration::from_mins(30));
        assert_eq!(parse_range("7d").unwrap(), SignedDuration::from_hours(24 * 7));
        assert!(parse_range("1m").is_err() && parse_range("abc").is_err());
        let body = r#"{"status":"success","data":{"resultType":"matrix","result":[
            {"metric":{"pod":"a"},"values":[[100,"1"],[160,"2"]]},
            {"metric":{"pod":"b"},"values":[[100,"0.5"],[160,"NaN"]]}]}}"#;
        assert_eq!(parse_matrix(body).unwrap(), [(100, 1.5), (160, 2.0)]);
        let err = r#"{"status":"error","errorType":"bad_data","error":"parse error"}"#;
        assert_eq!(parse_matrix(err).unwrap_err().to_string(), "bad_data: parse error");
        assert_eq!(dechunk(b"4\r\nabcd\r\n2\r\nef\r\n0\r\n\r\n"), b"abcdef");
        // A chunk that ends inside a character, and a size line with an extension.
        let split = [b"2\r\na\xc3\r\n3;x=y\r\n\xa9bc\r\n0\r\n\r\n".as_slice()].concat();
        assert_eq!(String::from_utf8(dechunk(&split)).unwrap(), "a\u{e9}bc");
        // A number too large for a duration is refused, not a panic.
        for big in ["9223372036854775807h", "99999999999999999d", "9223372036854775807m", "999999999999999999w"] {
            assert!(parse_range(big).is_err(), "{big}");
        }
        assert_eq!(fmt(0.25, Unit::Cores), "250m");
        assert_eq!(fmt(64.0 * 1024.0 * 1024.0, Unit::Bytes), "64Mi");
    }

    #[test]
    fn renders_a_chart() {
        let start = Timestamp::from_second(0).unwrap();
        let end = Timestamp::from_second(3600).unwrap();
        let pts: Vec<(i64, f64)> = (0..=60).map(|i| (i * 60, i as f64 / 60.0)).collect();
        let lines = render("CPU", Unit::Cores, &pts, start, end);
        assert!(lines[0].contains("now 1.00") && lines[0].contains("min 0m"));
        assert_eq!(lines.len(), 1 + HEIGHT + 2);
        assert!(lines[1].contains('▅') && lines[8].ends_with('█'), "{lines:?}");
        assert!(!lines[8].trim_end().contains("█ █"), "short gaps are bridged: {lines:?}");
        assert!(render("CPU", Unit::Cores, &[], start, end)[1].contains("no data"));
    }
}
