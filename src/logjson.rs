//! JSON log lines: laid out as indented JSON, and run through a jq filter
//! (the `jaq` engine, so no `jq` binary is needed). The terminal UI, the web
//! UI (`/api/jq`) and the MCP `logs` tool all shape lines here.

use jaq_core::data::JustLut;
use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Ctx, Vars, unwrap_valr};
use jaq_json::Val;
use std::rc::Rc;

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

/// The code of a jq expression with string text and comments blanked out,
/// so `"def"` and `# def` are not taken for code; the code of an
/// interpolation (`"\(...)"`) is kept, and a `"` in a comment starts no
/// string. Also how deeply `(`, `[`, `{` and interpolations nest.
fn code_of(expr: &str) -> (String, usize) {
    let mut code = String::new();
    let (mut in_str, mut esc, mut comment) = (false, false, false);
    let (mut depth, mut deepest) = (0usize, 0usize);
    // For each interpolation open around this point, the `(` open inside it.
    let mut interp: Vec<usize> = Vec::new();
    for c in expr.chars() {
        if comment {
            // jaq may continue a comment past a newline, never end it sooner.
            comment = c != '\n';
            code.push(' ');
            continue;
        }
        if in_str {
            match c {
                '(' if esc => {
                    esc = false;
                    in_str = false;
                    interp.push(0);
                    depth += 1;
                }
                _ if esc => esc = false,
                '\\' => esc = true,
                '"' => in_str = false,
                _ => {}
            }
            deepest = deepest.max(depth);
            code.push(' ');
            continue;
        }
        match c {
            '"' => in_str = true,
            '#' => comment = true,
            '(' | '[' | '{' => {
                depth += 1;
                if c == '('
                    && let Some(open) = interp.last_mut()
                {
                    *open += 1;
                }
            }
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                if c == ')' {
                    match interp.last_mut() {
                        Some(0) => {
                            // The end of the interpolation: back in its string.
                            interp.pop();
                            in_str = true;
                        }
                        Some(open) => *open -= 1,
                        None => {}
                    }
                }
            }
            _ => {}
        }
        deepest = deepest.max(depth);
        code.push(if comment { ' ' } else { c });
    }
    (code, deepest)
}

/// Whether a jq expression defines its own filters: `def` is refused, as a
/// filter that calls itself without end overflows the stack instead of failing.
fn defines(code: &str) -> bool {
    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$')).any(|w| w == "def")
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

/// A jq output as rows: a string as it is (as `jq -r`), anything else as JSON.
fn output_rows(v: &Val, pretty: bool) -> Vec<Row> {
    match v {
        Val::TStr(s) | Val::BStr(s) => {
            String::from_utf8_lossy(s).split('\n').map(|l| vec![(l.to_string(), Tok::Plain)]).collect()
        }
        v => rows(v, pretty),
    }
}

/// A compiled jq filter.
pub struct Jq {
    pub expr: String,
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
        let (code, nesting) = code_of(expr);
        if nesting > MAX_NESTING {
            return Err(format!("the filter nests more than {MAX_NESTING} deep"));
        }
        if defines(&code) {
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
        Ok(Jq { expr: expr.to_string(), filter })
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
    pub rows: Rc<Vec<Row>>,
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
    Pretty(Rc<Vec<Row>>),
    /// With a jq filter: not JSON, or the filter failed on it.
    NotJson,
    Failed,
    /// With a jq filter: each output as one line of text (for the `/`
    /// filter) and as rows.
    Outs(Vec<(String, Rc<Vec<Row>>)>),
}

/// Shape one line (as shown). `tagged`: the log's lines start with a
/// `[container]` tag, which then stays in front of the JSON.
pub fn shape_line(line: &str, tagged: bool, pretty: bool, jq: Option<&Jq>) -> Shape {
    let (prefix, body) = if tagged { split(line) } else { line.split_at(line.len() - strip_ts(line).len()) };
    let with = |mut rows: Vec<Row>| {
        if !prefix.is_empty() {
            rows[0].insert(0, (prefix.to_string(), Tok::Plain));
        }
        Rc::new(rows)
    };
    let Some(jq) = jq else {
        return match parse(body).filter(|_| pretty) {
            Some(v) => Shape::Pretty(with(rows(&v, true))),
            None => Shape::Text,
        };
    };
    let Some(v) = parse(body) else { return Shape::NotJson };
    match jq.run(v) {
        Err(_) => Shape::Failed,
        Ok(outs) => Shape::Outs(
            outs.iter()
                .map(|o| {
                    let flat = output_rows(o, false).iter().map(row_text).collect::<Vec<_>>().join(" ");
                    (format!("{prefix}{flat}"), with(output_rows(o, pretty)))
                })
                .collect(),
        ),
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
                s.entries.push(Entry { line: i, rows: Rc::new(vec![vec![(line.to_string(), Tok::Plain)]]) })
            }
            Shape::Pretty(rows) if keep(line) => s.entries.push(Entry { line: i, rows: rows.clone() }),
            Shape::Text | Shape::Pretty(_) => {}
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

/// How long the web UI and MCP wait for a jq filter.
pub const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Shaping jobs of the web UI and MCP at once. A job past its timeout keeps
/// its place until it ends, so an endless filter holds at most these threads.
const MAX_JOBS: usize = 2;
static JOBS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Frees a job's place when its thread ends, however it ends.
struct JobSlot;

impl Drop for JobSlot {
    fn drop(&mut self) {
        JOBS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// [`shape`] on its own thread (with a large stack, for deep values), so a
/// costly jq filter does not hold an async worker, giving up after
/// [`TIMEOUT`]. The thread then runs to its end; at most [`MAX_JOBS`] run at
/// once, and more are refused. `filter` is the line filter (`/`), picking
/// among outputs.
pub async fn summarize(
    lines: Vec<String>,
    tagged: bool,
    pretty: bool,
    expr: Option<String>,
    filter: String,
) -> Result<Summary, String> {
    use std::sync::atomic::Ordering;
    if JOBS.fetch_add(1, Ordering::SeqCst) >= MAX_JOBS {
        JOBS.fetch_sub(1, Ordering::SeqCst);
        return Err("jq: earlier filters are still running; try again later".into());
    }
    let slot = JobSlot;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new().name("jq".into()).stack_size(256 << 20).spawn(move || {
        let _slot = slot;
        let run = || {
            let jq = expr.as_deref().map(Jq::compile).transpose().map_err(|e| format!("jq: {e}"))?;
            let f = crate::app::LineFilter::parse(&filter);
            let s = shape(lines.iter().map(String::as_str), tagged, pretty, jq.as_ref(), |l| {
                f.as_ref().is_none_or(|f| f.hit(l))
            });
            Ok(Summary { text: s.text(), entries: s.entries.len(), not_json: s.not_json, errors: s.errors })
        };
        let _ = tx.send(run());
    });
    if let Err(e) = spawned {
        return Err(format!("jq: {e}"));
    }
    match tokio::time::timeout(TIMEOUT, rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err("jq: the filter stopped".into()),
        Err(_) => Err(format!("jq: the filter took longer than {}s", TIMEOUT.as_secs())),
    }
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
        assert!(Jq::compile(r#""def \(.a)""#).is_ok());
        assert!(Jq::compile(".define").is_ok());
        // The code of an interpolation is code, a comment is not.
        assert_eq!(Jq::compile(r#""\(def f: [f]; f)""#).err().unwrap(), "def is not supported");
        assert_eq!(Jq::compile(r#""a\("b\(def f: [f]; f)")""#).err().unwrap(), "def is not supported");
        assert!(Jq::compile(r#""\((.a)) def""#).is_ok());
        assert_eq!(Jq::compile("# \"\ndef f: [f]; f").err().unwrap(), "def is not supported");
        assert!(Jq::compile(".a # def").is_ok());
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
