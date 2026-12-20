//! JSON log lines: laid out as indented JSON, and run through a jq filter
//! (the `jaq` engine, so no `jq` binary is needed). The terminal UI, the web
//! UI (`/api/jq`) and the MCP `logs` tool all shape lines here.
//!
//! A jq filter runs in a process of its own ([`shapes`] starts podlight again
//! as [`WORKER`]), as nothing inside a process can stop one that never ends:
//! past [`TIMEOUT`] or [`MAX_MEMORY`] the process is ended, and one that
//! overflows its stack ends only itself.

use jaq_core::data::JustLut;
use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Ctx, Vars, unwrap_valr};
use jaq_json::Val;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

/// A line longer than this is never parsed as JSON.
const MAX_JSON: usize = 1 << 20;
/// The longest jq filter compiled, and how deeply its brackets may nest.
const MAX_EXPR: usize = 1000;
const MAX_NESTING: usize = 64;
/// A line giving more outputs than this counts as an error, so `repeat(1)` ends.
const MAX_OUTPUTS: usize = 1000;
/// Filters left out: `env` reads podlight's environment (`$ENV` is not
/// defined either). `stderr_empty` (under `stderr`) would write over the
/// terminal UI, and `halt` would end it: both are replaced below, as is
/// `fromjson` (with a depth limit).
const LEFT_OUT: &[&str] = &["env", "halt", "stderr_empty", "fromjson"];

type D = JustLut<Val>;

/// `@csv` and `@tsv`, which jaq keeps in its command line tool, as jq has them.
const EXTRA_DEFS: &str = r#"
def @csv: map(if type == "string" then "\"" + (split("\"") | join("\"\"")) + "\""
  elif type == "number" or type == "boolean" then tostring
  elif . == null then ""
  else error("\(type) is not valid in a csv row") end) | join(",");
def @tsv: map(if type == "string" then gsub("\\\\"; "\\\\") | gsub("\t"; "\\t") | gsub("\n"; "\\n") | gsub("\r"; "\\r")
  elif type == "number" or type == "boolean" then tostring
  elif . == null then ""
  else error("\(type) is not valid in a tsv row") end) | join("\t");
"#;

/// JSON nested deeper than this is not parsed: the parser, the layout and
/// dropping a value all recurse once per level, so a line of 200,000 `[`
/// would overflow the stack. jq outputs nested deeper count as errors.
const MAX_DEPTH: usize = 128;

/// `stderr` gives nothing, `halt` fails like any other error, and `fromjson`
/// refuses JSON nested deeper than [`MAX_DEPTH`].
fn replaced() -> [jaq_core::native::Fun<D>; 3] {
    use jaq_core::native::{bome, run, v};
    use jaq_core::{Error, Exn};
    [
        run(("stderr_empty", v(0), |_| Box::new(core::iter::empty()))),
        run(("halt", v(1), |_| bome(Err(Error::str("halt is not available"))))),
        run(("fromjson", v(0), |cv| match &cv.1 {
            Val::TStr(b) | Val::BStr(b) if depth_ok(b) => Box::new(
                jaq_json::read::parse_many(b)
                    .map(|r| r.map_err(|e| Exn::from(Error::str(format!("cannot parse as JSON: {e}")))))
                    .collect::<Vec<_>>()
                    .into_iter(),
            ),
            Val::TStr(_) | Val::BStr(_) => bome(Err(Error::str(format!("JSON nested more than {MAX_DEPTH} deep")))),
            v => bome(Err(Error::str(format!("cannot parse {v} as JSON")))),
        })),
    ]
}

/// Whether JSON text stays within [`MAX_DEPTH`] levels of `[` and `{`
/// (outside strings), counted without parsing it.
fn depth_ok(b: &[u8]) -> bool {
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    for &c in b {
        if in_str {
            match c {
                _ if esc => esc = false,
                b'\\' => esc = true,
                b'"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return false;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    true
}

/// How deep a value is nested, walked without recursion.
fn depth(v: &Val) -> usize {
    let mut max = 0;
    let mut stack = vec![(v, 0)];
    while let Some((v, d)) = stack.pop() {
        max = max.max(d);
        match v {
            Val::Arr(a) => stack.extend(a.iter().map(|x| (x, d + 1))),
            Val::Obj(o) => stack.extend(o.values().map(|x| (x, d + 1))),
            _ => {}
        }
    }
    max
}

/// Drop a value without recursion, for one nested too deep to drop the usual way.
fn dismantle(v: Val) {
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v {
            Val::Arr(a) => {
                if let Ok(a) = jaq_json::Rc::try_unwrap(a) {
                    stack.extend(a);
                }
            }
            Val::Obj(o) => {
                if let Ok(o) = jaq_json::Rc::try_unwrap(o) {
                    stack.extend(o.into_iter().flat_map(|(k, v)| [k, v]));
                }
            }
            _ => {}
        }
    }
}

/// How deeply `(`, `[` and `{` nest in a jq expression, counted over its
/// raw text: brackets inside strings and comments count too, so no string
/// or comment form can hide a deep filter from the count.
fn nesting(expr: &str) -> usize {
    let (mut depth, mut deepest) = (0usize, 0usize);
    for c in expr.chars() {
        match c {
            '(' | '[' | '{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

/// Whether a jq expression may define its own filters: `def` is refused, as
/// a filter that calls itself without end overflows the stack instead of
/// failing. The word is looked for in the raw text, strings and comments
/// included: jq has no eval, so a definition must spell `def` out, and no
/// way of hiding it (an interpolation, a comment carried past its line) is
/// left to read.
fn defines(expr: &str) -> bool {
    expr.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$')).any(|w| w == "def")
}

/// What a piece of a row is, for its color.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tok {
    Plain,
    Key,
    Str,
    Num,
    /// `true`, `false`, `null`.
    Lit,
    Punct,
}

/// One row on screen, in colored pieces.
pub type Row = Vec<(String, Tok)>;

pub fn row_text(r: &Row) -> String {
    r.iter().map(|(s, _)| s.as_str()).collect()
}

/// Split a log line (as shown) into what goes before the JSON, the timestamp
/// and the `[container] ` or `[pod/container] ` tag, and the rest.
pub fn split(line: &str) -> (&str, &str) {
    let rest = crate::k8s::strip_timestamp(line);
    let rest = match rest.strip_prefix('[').and_then(|r| r.split_once("] ")) {
        Some((tag, after))
            if !tag.is_empty()
                && tag.len() < 256
                && tag
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '/')) =>
        {
            after
        }
        _ => rest,
    };
    line.split_at(line.len() - rest.len())
}

/// The JSON object or array a line's body is, if it is one.
pub fn parse(body: &str) -> Option<Val> {
    let b = body.trim();
    if b.len() > MAX_JSON || !(b.starts_with('{') || b.starts_with('[')) || !depth_ok(b.as_bytes()) {
        return None;
    }
    jaq_json::read::parse_single(b.as_bytes()).ok().filter(|v| matches!(v, Val::Obj(_) | Val::Arr(_)))
}

fn quoted(bytes: &[u8]) -> String {
    serde_json::to_string(&String::from_utf8_lossy(bytes)).unwrap_or_default()
}

/// A value as JSON rows: indented by 2 spaces when `pretty`, else on one row.
pub fn rows(v: &Val, pretty: bool) -> Vec<Row> {
    let mut out = vec![Row::new()];
    write(v, 0, pretty, &mut out);
    out
}

fn push(out: &mut [Row], s: impl Into<String>, t: Tok) {
    out.last_mut().expect("a row").push((s.into(), t));
}

fn newline(out: &mut Vec<Row>, level: usize) {
    out.push(vec![("  ".repeat(level), Tok::Plain)]);
}

fn write(v: &Val, level: usize, pretty: bool, out: &mut Vec<Row>) {
    match v {
        Val::Null => push(out, "null", Tok::Lit),
        Val::Bool(b) => push(out, b.to_string(), Tok::Lit),
        Val::Num(n) => push(out, n.to_string(), Tok::Num),
        Val::TStr(s) | Val::BStr(s) => push(out, quoted(s), Tok::Str),
        Val::Arr(a) => {
            if a.is_empty() {
                return push(out, "[]", Tok::Punct);
            }
            push(out, "[", Tok::Punct);
            for (i, x) in a.iter().enumerate() {
                if pretty {
                    newline(out, level + 1);
                }
                write(x, level + 1, pretty, out);
                if i + 1 < a.len() {
                    push(out, ",", Tok::Punct);
                }
            }
            if pretty {
                newline(out, level);
            }
            push(out, "]", Tok::Punct);
        }
        Val::Obj(o) => {
            if o.is_empty() {
                return push(out, "{}", Tok::Punct);
            }
            push(out, "{", Tok::Punct);
            for (i, (k, x)) in o.iter().enumerate() {
                if pretty {
                    newline(out, level + 1);
                }
                let key = match k {
                    Val::TStr(s) | Val::BStr(s) => quoted(s),
                    k => k.to_string(),
                };
                push(out, key, Tok::Key);
                push(out, if pretty { ": " } else { ":" }, Tok::Punct);
                write(x, level + 1, pretty, out);
                if i + 1 < o.len() {
                    push(out, ",", Tok::Punct);
                }
            }
            if pretty {
                newline(out, level);
            }
            push(out, "}", Tok::Punct);
        }
    }
}

/// A compiled jq filter.
pub struct Jq {
    filter: jaq_core::Filter<D>,
}

impl Jq {
    pub fn compile(expr: &str) -> Result<Jq, String> {
        // jaq parses, compiles and runs a filter by recursion, once per level
        // of nesting or pipe: a long or deep one would overflow the stack of
        // the thread it is compiled on (an async worker's is 2 MiB).
        if expr.len() > MAX_EXPR {
            return Err(format!("the filter is {} bytes; the limit is {MAX_EXPR}", expr.len()));
        }
        if nesting(expr) > MAX_NESTING {
            return Err(format!("the filter nests more than {MAX_NESTING} deep"));
        }
        if defines(expr) {
            return Err("def is not supported".into());
        }
        let extra = jaq_core::load::parse(EXTRA_DEFS, |p| p.defs()).expect("the extra definitions parse");
        let defs = jaq_core::defs().chain(jaq_std::defs()).chain(jaq_json::defs()).chain(extra);
        let funs = jaq_core::funs()
            .chain(jaq_std::funs())
            .chain(jaq_json::funs())
            .filter(|f: &jaq_core::native::Fun<D>| !LEFT_OUT.contains(&f.0))
            .chain(replaced());
        let arena = Arena::default();
        let at = |rest: &str| expr.len().saturating_sub(rest.len());
        let modules = Loader::new(defs).load(&arena, File { code: expr, path: () }).map_err(|errs| {
            let mut msg = Vec::new();
            for (_, e) in errs {
                match e {
                    jaq_core::load::Error::Io(v) => msg.extend(v.into_iter().map(|(_, e)| e)),
                    jaq_core::load::Error::Lex(v) => {
                        msg.extend(v.into_iter().map(|(x, s)| format!("expected {} at {}", x.as_str(), at(s))))
                    }
                    jaq_core::load::Error::Parse(v) => msg.extend(v.into_iter().map(|(x, s)| {
                        if s.is_empty() {
                            format!("expected {} at the end", x.as_str())
                        } else {
                            format!("expected {} at {}", x.as_str(), at(s))
                        }
                    })),
                }
            }
            msg.join("; ")
        })?;
        let filter = jaq_core::Compiler::default().with_funs(funs).compile(modules).map_err(|errs| {
            errs.into_iter()
                .flat_map(|(_, v)| v)
                .map(|(name, u)| format!("undefined {} {name}", u.as_str()))
                .collect::<Vec<_>>()
                .join("; ")
        })?;
        Ok(Jq { filter })
    }

    /// The outputs for one input, or the first error.
    pub fn run(&self, v: Val) -> Result<Vec<Val>, String> {
        let ctx = Ctx::<D>::new(&self.filter.lut, Vars::new([]));
        let mut out = Vec::new();
        for r in self.filter.id.run((ctx, v)).map(unwrap_valr) {
            let v = r.map_err(|e| e.to_string())?;
            if depth(&v) > MAX_DEPTH {
                dismantle(v);
                out.into_iter().for_each(dismantle);
                return Err(format!("an output nested more than {MAX_DEPTH} deep"));
            }
            out.push(v);
            if out.len() > MAX_OUTPUTS {
                return Err(format!("more than {MAX_OUTPUTS} outputs"));
            }
        }
        Ok(out)
    }
}

/// One line's place on screen: rows from the log line at `line`.
pub struct Entry {
    pub line: usize,
    pub rows: Arc<Vec<Row>>,
}

#[derive(Default)]
pub struct Shaped {
    pub entries: Vec<Entry>,
    /// Lines a jq filter skipped: not JSON, or it failed on them.
    pub not_json: usize,
    pub errors: usize,
}

impl Shaped {
    /// The text shown, a row per line.
    pub fn text(&self) -> String {
        self.entries.iter().flat_map(|e| e.rows.iter().map(row_text)).collect::<Vec<_>>().join("\n")
    }
}

/// What one line becomes, before the `/` filter picks among lines.
pub enum Shape {
    /// Shown as it is.
    Text,
    /// A JSON line, indented.
    Pretty(Arc<Vec<Row>>),
    /// With a jq filter: not JSON, or the filter failed on it.
    NotJson,
    Failed,
    /// With a jq filter: each output as one line of text (for the `/`
    /// filter) and as rows.
    Outs(Vec<(String, Arc<Vec<Row>>)>),
    /// With a jq filter: not run on it yet.
    Waiting,
}

/// Shape one line (as shown). `tagged`: the log's lines start with a
/// `[container]` tag, which then stays in front of the JSON.
pub fn shape_line(line: &str, tagged: bool, pretty: bool, jq: Option<&Jq>) -> Shape {
    if let Some(jq) = jq {
        return lay_out(line, tagged, pretty, run_line(line, tagged, jq));
    }
    let (prefix, body) = parts(line, tagged);
    match parse(body).filter(|_| pretty) {
        Some(v) => Shape::Pretty(after(prefix, rows(&v, true))),
        None => Shape::Text,
    }
}

/// What stays in front of a line's JSON, and the rest.
fn parts(line: &str, tagged: bool) -> (&str, &str) {
    if tagged { split(line) } else { line.split_at(line.len() - strip_ts(line).len()) }
}

fn after(prefix: &str, mut rows: Vec<Row>) -> Arc<Vec<Row>> {
    if !prefix.is_empty() {
        rows[0].insert(0, (prefix.to_string(), Tok::Plain));
    }
    Arc::new(rows)
}

/// What a jq filter gives for a line, as short as it can be said: the jq
/// process sends these, and podlight lays them out.
#[derive(Serialize, Deserialize)]
enum Outcome {
    NotJson,
    Failed,
    Outs(Vec<Output>),
}

#[derive(Serialize, Deserialize)]
enum Output {
    /// A string, shown as it is.
    Str(String),
    /// Anything else, as JSON on one line.
    Json(String),
}

fn run_line(line: &str, tagged: bool, jq: &Jq) -> Outcome {
    let Some(v) = parse(parts(line, tagged).1) else { return Outcome::NotJson };
    let output = |o: Val| match &o {
        Val::TStr(s) | Val::BStr(s) => Output::Str(String::from_utf8_lossy(s).into_owned()),
        v => Output::Json(rows(v, false).iter().map(row_text).collect()),
    };
    match jq.run(v) {
        Err(_) => Outcome::Failed,
        Ok(outs) => Outcome::Outs(outs.into_iter().map(output).collect()),
    }
}

/// An [`Outcome`] on screen.
fn lay_out(line: &str, tagged: bool, pretty: bool, outcome: Outcome) -> Shape {
    let prefix = parts(line, tagged).0;
    let plain = |s: &str| s.split('\n').map(|l| vec![(l.to_string(), Tok::Plain)]).collect();
    let output = |o: Output| match o {
        Output::Str(s) => (format!("{prefix}{}", s.replace('\n', " ")), after(prefix, plain(&s))),
        Output::Json(s) => {
            let v = depth_ok(s.as_bytes()).then(|| jaq_json::read::parse_single(s.as_bytes()).ok()).flatten();
            (format!("{prefix}{s}"), after(prefix, v.map_or_else(|| plain(&s), |v| rows(&v, pretty))))
        }
    };
    match outcome {
        Outcome::NotJson => Shape::NotJson,
        Outcome::Failed => Shape::Failed,
        Outcome::Outs(outs) => Shape::Outs(outs.into_iter().map(output).collect()),
    }
}

fn strip_ts(line: &str) -> &str {
    crate::k8s::strip_timestamp(line)
}

/// Put shaped lines on screen. Without a jq filter, `keep` (the `/` filter)
/// picks lines by their text; with one, it picks among outputs (as one line),
/// and lines that are not JSON or fail are counted.
pub fn assemble<'a, S: std::ops::Deref<Target = Shape>>(
    lines: impl IntoIterator<Item = (&'a str, S)>,
    keep: impl Fn(&str) -> bool,
) -> Shaped {
    let mut s = Shaped::default();
    for (i, (line, shape)) in lines.into_iter().enumerate() {
        match &*shape {
            Shape::Text if keep(line) => {
                s.entries.push(Entry { line: i, rows: Arc::new(vec![vec![(line.to_string(), Tok::Plain)]]) })
            }
            Shape::Pretty(rows) if keep(line) => s.entries.push(Entry { line: i, rows: rows.clone() }),
            Shape::Text | Shape::Pretty(_) | Shape::Waiting => {}
            Shape::NotJson => s.not_json += 1,
            Shape::Failed => s.errors += 1,
            Shape::Outs(outs) => {
                for (flat, rows) in outs {
                    if keep(flat) {
                        s.entries.push(Entry { line: i, rows: rows.clone() });
                    }
                }
            }
        }
    }
    s
}

/// Shape lines (as shown, timestamps already taken off or kept) for the
/// screen: [`shape_line`] on each, then [`assemble`].
pub fn shape<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    tagged: bool,
    pretty: bool,
    jq: Option<&Jq>,
    keep: impl Fn(&str) -> bool,
) -> Shaped {
    assemble(lines.into_iter().map(|l| (l, Box::new(shape_line(l, tagged, pretty, jq)))), keep)
}

/// Shaped lines as the web UI and MCP send them back.
pub struct Summary {
    pub text: String,
    pub entries: usize,
    pub not_json: usize,
    pub errors: usize,
}

/// How long a jq filter may take over the lines it is given.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The memory its process may use.
const MAX_MEMORY: u64 = 1 << 30;
/// The most it may give back.
const MAX_OUTPUT: u64 = 128 << 20;
/// Filters of the web UI and MCP that run at once; more are refused.
static JOBS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// The refusal, which says nothing about the filter itself.
pub const BUSY: &str = "jq: other filters are running; try again in a moment";

/// podlight's first argument when it is the jq process.
pub const WORKER: &str = "__jq";
/// How that process ends when it stops itself.
const TOOK_TOO_LONG: i32 = 124;
const USED_TOO_MUCH: i32 = 125;

/// What the jq process is given on stdin, as JSON. It answers on stdout with
/// `Result<Vec<Outcome>, String>`.
#[derive(Serialize, Deserialize)]
struct Job {
    /// The program may have been replaced (an upgrade) while podlight runs.
    version: String,
    lines: Vec<String>,
    tagged: bool,
    expr: String,
}

impl Job {
    fn run(&self) -> Result<Vec<Outcome>, String> {
        let jq = Jq::compile(&self.expr).map_err(|e| format!("jq: {e}"))?;
        Ok(self.lines.iter().map(|l| run_line(l, self.tagged, &jq)).collect())
    }
}

/// The jq process: one [`Job`], on a thread with a large stack (for deep
/// values), while this one watches the time and the memory. It stops by itself,
/// so it does not outlive a podlight that was killed.
pub fn worker() -> ! {
    use std::io::{Read as _, Write as _};
    let job = std::thread::Builder::new().stack_size(256 << 20).spawn(|| {
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).ok()?;
        let job: Result<Job, _> = serde_json::from_slice(&input);
        let answer = match job {
            Ok(job) if job.version == env!("CARGO_PKG_VERSION") => job.run(),
            _ => Err("jq: podlight was updated since it started: start it again".into()),
        };
        std::io::stdout().write_all(&serde_json::to_vec(&answer).ok()?).ok()
    });
    let Ok(job) = job else { std::process::exit(1) };
    let started = std::time::Instant::now();
    while !job.is_finished() {
        std::thread::sleep(Duration::from_millis(if started.elapsed() < Duration::from_millis(100) { 1 } else { 100 }));
        // A little later than podlight gives up.
        if started.elapsed() > TIMEOUT + Duration::from_secs(2) {
            std::process::exit(TOOK_TOO_LONG);
        }
        if started.elapsed() > Duration::from_millis(100) && memory_used().is_some_and(|m| m > MAX_MEMORY) {
            std::process::exit(USED_TOO_MUCH);
        }
    }
    std::process::exit(if matches!(job.join(), Ok(Some(()))) { 0 } else { 1 });
}

/// This process's resident memory in bytes, when it can be told.
fn memory_used() -> Option<u64> {
    let kib = if cfg!(target_os = "linux") {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
        line.split_whitespace().next()?.parse::<u64>().ok()?
    } else {
        let pid = std::process::id().to_string();
        let ps = std::process::Command::new("/bin/ps").args(["-o", "rss=", "-p", &pid]).output().ok()?;
        String::from_utf8_lossy(&ps.stdout).trim().parse::<u64>().ok()?
    };
    Some(kib * 1024)
}

/// Each line shaped with a jq filter, in a process of its own. Dropping this
/// ends the process.
pub async fn shapes(lines: Vec<String>, tagged: bool, pretty: bool, expr: String) -> Result<Vec<Shape>, String> {
    let job = Job { version: env!("CARGO_PKG_VERSION").into(), lines, tagged, expr };
    // The tests' program is not podlight.
    let outcomes = if cfg!(test) { job.run()? } else { run_apart(&job).await? };
    if outcomes.len() != job.lines.len() {
        return Err("jq: the filter stopped".into());
    }
    let shape = move || job.lines.iter().zip(outcomes).map(|(l, o)| lay_out(l, tagged, pretty, o)).collect();
    tokio::task::spawn_blocking(shape).await.map_err(|e| format!("jq: {e}"))
}

async fn run_apart(job: &Job) -> Result<Vec<Outcome>, String> {
    let exe = std::env::current_exe().map_err(|e| format!("jq: {e}"))?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg(WORKER).env_clear();
    // What the local time is, for `localtime` and `strflocaltime`.
    cmd.envs(["TZ", "TZDIR"].into_iter().filter_map(|k| Some((k, std::env::var_os(k)?))));
    let input = serde_json::to_vec(job).map_err(|e| format!("jq: {e}"))?;
    let out = run_limited(cmd, input, TIMEOUT, MAX_OUTPUT).await?;
    serde_json::from_slice(&out).map_err(|e| format!("jq: {e}"))?
}

/// Run `cmd` with `input` on stdin and give its stdout, within a time and an
/// amount of output; past either it is killed.
async fn run_limited(
    mut cmd: tokio::process::Command,
    input: Vec<u8>,
    limit: Duration,
    max_output: u64,
) -> Result<Vec<u8>, String> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let spawned = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn();
    let mut child = spawned.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "jq: podlight's program is gone (updated?): start podlight again".to_string(),
        _ => format!("jq: {e}"),
    })?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let run = async {
        let write = async {
            if let Some(mut w) = stdin {
                // One that ended early closed it: its exit says why.
                let _ = w.write_all(&input).await;
            }
        };
        let read = async {
            let mut out = Vec::new();
            if let Some(r) = stdout {
                r.take(max_output + 1).read_to_end(&mut out).await?;
            }
            std::io::Result::Ok(out)
        };
        let (out, ()) = tokio::join!(read, write);
        let out = out?;
        if out.len() as u64 > max_output {
            return Ok((out, None));
        }
        Ok::<_, std::io::Error>((out, Some(child.wait().await?)))
    };
    let too_long = || format!("jq: the filter took longer than {}s", limit.as_secs());
    let (out, status) = match tokio::time::timeout(limit, run).await {
        Ok(r) => r.map_err(|e| format!("jq: {e}"))?,
        Err(_) => return Err(too_long()),
    };
    match status {
        None => Err(format!("jq: the filter gives more than {} MiB", max_output >> 20)),
        Some(s) if s.success() => Ok(out),
        Some(s) => Err(match s.code() {
            Some(TOOK_TOO_LONG) => too_long(),
            Some(USED_TOO_MUCH) => format!("jq: the filter used more than {} MiB of memory", MAX_MEMORY >> 20),
            // A signal: its stack overflowed, or the system was out of memory.
            _ => "jq: the filter stopped".into(),
        }),
    }
}

/// [`shape`] for the web UI and MCP: with a jq filter in its own process
/// ([`shapes`]). `filter` is the line filter (`/`), picking among outputs.
pub async fn summarize(
    lines: Vec<String>,
    tagged: bool,
    pretty: bool,
    expr: Option<String>,
    filter: String,
) -> Result<Summary, String> {
    let shapes = match expr {
        Some(expr) => {
            let _job = JOBS.try_acquire().map_err(|_| BUSY)?;
            Some(shapes(lines.clone(), tagged, pretty, expr).await?)
        }
        None => None,
    };
    let done = tokio::task::spawn_blocking(move || {
        let f = crate::app::LineFilter::parse(&filter);
        let keep = |l: &str| f.as_ref().is_none_or(|f| f.hit(l));
        let all = lines.iter().map(String::as_str);
        let s = match &shapes {
            Some(shapes) => assemble(all.zip(shapes), keep),
            None => shape(all, tagged, pretty, None, keep),
        };
        Summary { text: s.text(), entries: s.entries.len(), not_json: s.not_json, errors: s.errors }
    });
    done.await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(rows: &[Row]) -> Vec<String> {
        rows.iter().map(row_text).collect()
    }

    fn lines(s: &Shaped) -> Vec<String> {
        s.entries.iter().flat_map(|e| text(&e.rows)).collect()
    }

    #[tokio::test]
    async fn a_process_that_does_not_end_is_stopped() {
        let sh = |script: &str| {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", script]);
            c
        };
        let (short, long) = (Duration::from_millis(300), Duration::from_secs(20));
        // More input than a pipe holds, given and read at once.
        let input = vec![b'x'; 1 << 20];
        assert_eq!(run_limited(sh("cat"), input.clone(), long, 2 << 20).await.unwrap(), input);
        let started = std::time::Instant::now();
        assert!(run_limited(sh("exec sleep 30"), vec![], short, 10).await.unwrap_err().contains("took longer"));
        assert!(run_limited(sh("exec yes"), vec![], long, 1 << 20).await.unwrap_err().contains("more than 1 MiB"));
        assert!(started.elapsed() < Duration::from_secs(10));
        // One that stops itself says why, also when it did not read its input.
        let end =
            async |code: i32| run_limited(sh(&format!("exit {code}")), input.clone(), long, 10).await.unwrap_err();
        assert!(end(TOOK_TOO_LONG).await.contains("took longer"));
        assert!(end(USED_TOO_MUCH).await.contains("1024 MiB of memory"));
        assert!(end(1).await.contains("the filter stopped"));
        let gone = run_limited(tokio::process::Command::new("/nonexistent/podlight"), vec![], long, 10).await;
        assert!(gone.unwrap_err().contains("start podlight again"));
        assert!(memory_used().is_some_and(|m| m > 1 << 20));
    }

    #[tokio::test]
    async fn summaries() {
        let lines = || vec![r#"{"a":1}"#.to_string(), "plain".into(), r#"{"a":2}"#.into()];
        let s = summarize(lines(), false, false, Some(".a".into()), "2".into()).await.unwrap();
        assert_eq!((s.text.as_str(), s.entries, s.not_json), ("2", 1, 1));
        let s = summarize(lines(), false, true, None, "!plain".into()).await.unwrap();
        assert_eq!((s.entries, s.text.lines().count()), (2, 6));
        assert!(summarize(lines(), false, false, Some("nosuchfn".into()), String::new()).await.is_err());
        // The process's answer reads back as it was.
        let jq = r#"., {a: [1.50, "x\ny", null, {}]}, "two\nrows", nan, 123456789012345678901234567890"#;
        let job = Job { version: String::new(), lines: lines(), tagged: false, expr: jq.into() };
        let answer = serde_json::to_vec(&job.run()).unwrap();
        let back: Result<Vec<Outcome>, String> = serde_json::from_slice(&answer).unwrap();
        let jq = Jq::compile(jq).unwrap();
        for pretty in [true, false] {
            for (line, outcome) in
                job.lines.iter().zip(serde_json::from_slice::<Result<Vec<Outcome>, String>>(&answer).unwrap().unwrap())
            {
                let (a, b) = (lay_out(line, false, pretty, outcome), shape_line(line, false, pretty, Some(&jq)));
                let text = |s: Shape| assemble([("", Box::new(s))], |_| true).text();
                assert_eq!(text(a), text(b));
            }
        }
        let s = assemble(
            job.lines.iter().zip(back.unwrap()).map(|(l, o)| (l.as_str(), Box::new(lay_out(l, false, true, o)))),
            |l| l.contains("rows") || l.contains("1234"),
        );
        assert_eq!(s.text().lines().take(3).collect::<Vec<_>>(), ["two", "rows", "123456789012345678901234567890"]);
    }

    #[test]
    fn json_lines() {
        let body = |l: &'static str| parse(split(l).1).is_some();
        assert!(body(r#"{"a":1}"#));
        assert!(body(r#"  [1, 2]  "#));
        assert!(body(r#"2026-12-11T10:00:00.000000000Z {"a":1}"#));
        assert!(body(r#"[app] {"a":1}"#));
        assert!(body(r#"2026-12-11T10:00:00.000000000Z [web-1/app] {"a":1}"#));
        for no in [r#"INFO {"a":1}"#, "{broken", r#""just a string""#, "42", "", "[app] plain"] {
            assert!(!body(no), "{no}");
        }
        assert_eq!(split(r#"[app] {"a":1}"#), ("[app] ", r#"{"a":1}"#));
        assert_eq!(split("[1, 2]"), ("", "[1, 2]"));
        // Only a pod or container name is a tag, and only in a tagged log.
        assert!(!body(r#"[INFO] {"a":1}"#));
        let jq = Jq::compile(".a").unwrap();
        let s = shape([r#"[info] {"a":1}"#, r#"{"a":2}"#], false, false, Some(&jq), |_| true);
        assert_eq!((lines(&s), s.not_json), (vec!["2".to_string()], 1));
        let s = shape([r#"2026-12-11T10:00:00.000000000Z {"a":3}"#], false, false, Some(&jq), |_| true);
        assert_eq!(lines(&s), ["2026-12-11T10:00:00.000000000Z 3"]);
    }

    #[test]
    fn pretty_rows() {
        let v = parse(r#"{"level":"error","req":{"id":7,"ok":true},"tags":["a",null],"e":{},"f":[]}"#).unwrap();
        assert_eq!(
            text(&rows(&v, true)),
            [
                "{",
                r#"  "level": "error","#,
                r#"  "req": {"#,
                r#"    "id": 7,"#,
                r#"    "ok": true"#,
                "  },",
                r#"  "tags": ["#,
                r#"    "a","#,
                "    null",
                "  ],",
                r#"  "e": {},"#,
                r#"  "f": []"#,
                "}",
            ]
        );
        assert_eq!(
            text(&rows(&v, false)),
            [r#"{"level":"error","req":{"id":7,"ok":true},"tags":["a",null],"e":{},"f":[]}"#]
        );
        let s = shape([r#"[app] {"a":1}"#, "plain"], true, true, None, |_| true);
        assert_eq!(lines(&s), ["[app] {", r#"  "a": 1"#, "}", "plain"]);
        assert_eq!(s.entries.iter().map(|e| e.line).collect::<Vec<_>>(), [0, 1]);
        // The filter sees the line as it came.
        let s = shape([r#"{"a":1}"#, r#"{"b":2}"#], true, true, None, |l| l.contains("\"b\""));
        assert_eq!(lines(&s), ["{", r#"  "b": 2"#, "}"]);
    }

    #[test]
    fn jq_over_lines() {
        let src = [
            r#"[app] {"level":"error","msg":"boom"}"#,
            "plain text",
            r#"{"level":"info","msg":"fine","a":1,"b":"x"}"#,
            r#"{"level":"error","msg":"again","a":"str"}"#,
        ];
        let jq = Jq::compile(r#"select(.level=="error") | .msg"#).unwrap();
        let s = shape(src, true, false, Some(&jq), |_| true);
        assert_eq!(lines(&s), ["[app] boom", "again"]);
        assert_eq!((s.not_json, s.errors), (1, 0));

        let jq = Jq::compile(".a, .b").unwrap();
        let s = shape(src[2..3].iter().copied(), true, false, Some(&jq), |_| true);
        assert_eq!(lines(&s), ["1", "x"]);
        assert_eq!(s.entries.len(), 2);

        // `.a.b` fails on a string: that line is skipped and counted.
        let jq = Jq::compile(".a.b").unwrap();
        let s = shape(src[2..].iter().copied(), true, false, Some(&jq), |_| true);
        assert_eq!((lines(&s), s.errors), (vec![], 2));

        let jq = Jq::compile("{msg}").unwrap();
        let s = shape(src[..1].iter().copied(), true, true, Some(&jq), |_| true);
        assert_eq!(lines(&s), ["[app] {", r#"  "msg": "boom""#, "}"]);

        // The `/` filter picks among outputs.
        let jq = Jq::compile(".msg").unwrap();
        let s = shape(src, true, false, Some(&jq), |l| l.contains("ga"));
        assert_eq!(lines(&s), ["again"]);

        let jq = Jq::compile("[.msg, .a, .x, true] | @csv, @tsv").unwrap();
        let s = shape([r#"{"msg":"a \"q\"\tb","a":1.5}"#], true, false, Some(&jq), |_| true);
        assert_eq!(lines(&s), ["\"a \"\"q\"\"\tb\",1.5,,true", "a \"q\"\\tb\t1.5\t\ttrue"]);

        let jq = Jq::compile("repeat(1)").unwrap();
        assert_eq!(shape(src[..1].iter().copied(), true, false, Some(&jq), |_| true).errors, 1);
    }

    #[test]
    fn deep_json_is_refused() {
        let deep = "[".repeat(200_000);
        assert!(parse(&deep).is_none());
        let ok = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse(&ok).is_some());
        assert!(depth_ok(br#"{"a":"[[[[[[\"]]"}"#));
        // A filter making a deep value fails instead of overflowing the stack.
        let jq = Jq::compile("reduce range(100000) as $i (null; [.])").unwrap();
        assert!(jq.run(Val::Null).is_err());
        let jq = Jq::compile("fromjson").unwrap();
        assert!(jq.run(Val::utf8_str(deep.into_bytes())).is_err());
        assert!(jq.run(Val::utf8_str(b"[1]".to_vec())).is_ok());
        assert_eq!(Jq::compile("def f: [f]; f").err().unwrap(), "def is not supported");
        assert!(Jq::compile(".define").is_ok());
        // The word is refused anywhere, so no string or comment form hides it.
        for hidden in
            [r#""\(def f: [f]; f)""#, r#""a\("b\(def f: [f]; f)")""#, "# \"\ndef f: [f]; f", "# \\\n\"\ndef f: [f]; f"]
        {
            assert_eq!(Jq::compile(hidden).err().unwrap(), "def is not supported", "{hidden}");
        }
        assert!(Jq::compile(r#""def \(.a)""#).is_err() && Jq::compile(".a # def").is_err());
        // Long or deep filters are refused before jaq recurses through them.
        assert!(Jq::compile(&format!(".{}", "|.".repeat(600))).err().unwrap().contains("the limit is 1000"));
        let deep = format!("{}.{}", "(".repeat(65), ")".repeat(65));
        assert_eq!(Jq::compile(&deep).err().unwrap(), "the filter nests more than 64 deep");
        assert!(Jq::compile(&format!("{}.{}", "(".repeat(64), ")".repeat(64))).is_ok());
    }

    #[test]
    fn jq_errors() {
        assert!(Jq::compile(".req.").is_err());
        assert!(Jq::compile("nosuchfn").err().unwrap().contains("nosuchfn"));
        assert!(Jq::compile("env").is_err());
        assert!(Jq::compile("$ENV").is_err());
        for ok in [
            "halt_error",
            "stderr",
            "map(.a)",
            "keys",
            r#"test("a")"#,
            "@csv",
            r#""\(.a) x""#,
            "debug",
            "now",
            "tostring",
        ] {
            assert!(Jq::compile(ok).is_ok(), "{ok}: {:?}", Jq::compile(ok).err());
        }
    }
}
