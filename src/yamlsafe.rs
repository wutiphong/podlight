//! YAML read from files and editors, with limits that keep a crafted text
//! from stalling podlight. serde_yaml's time grows with the square of how
//! deep `[` and `{` nest when they follow a key (`{a: {a: ...` 64,000 deep
//! takes ten seconds; 256 KiB of text), while many shallow brackets, as in a
//! JSON manifest, stay fast.
//!
//! Telling how deep YAML really nests needs a parser (a bracket in quotes or a
//! comment does not count, and only YAML's own rules say where quotes are), so
//! the depth check below is a cheap first filter, not the guarantee. The
//! guarantee is time: every parse runs on its own thread and gives up after
//! [`TIMEOUT`].

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::de::DeserializeOwned;

/// The deepest `[`/`{` nesting accepted, counted plainly. A first filter for
/// the plainest attack, set well above real files, which may hold unbalanced
/// brackets in strings and comments; the time limit catches what it misses.
pub const MAX_DEPTH: usize = 1000;
/// The largest text accepted.
pub const MAX_BYTES: usize = 8 << 20;
/// How long a parse may take.
pub const TIMEOUT: Duration = Duration::from_secs(2);
/// Parses past their time keep running to their end on their thread; at most
/// this many such per pool, so crafted texts cannot pile up threads.
const MAX_OVERDUE: usize = 2;

/// Where a text comes from. Each has its own count of parses past their
/// time, so files in a browsed folder cannot keep the user's own edits
/// (ConfigMap data, Helm values, the web UI's YAML) from being read.
pub struct Pool {
    overdue: AtomicUsize,
}

impl Pool {
    const fn new() -> Self {
        Self { overdue: AtomicUsize::new(0) }
    }
}

/// Files read from disk: manifests in a browsed folder.
pub static FILES: Pool = Pool::new();
/// Text the user edits: ConfigMap and Secret data, Helm values, an object's YAML.
pub static EDITS: Pool = Pool::new();

/// Helm releases' manifests, which anyone who can create Secrets in a
/// namespace may write.
pub static HELM: Pool = Pool::new();

/// A parse's state, between its thread and the caller waiting for it.
const RUNNING: u8 = 0;
const DONE: u8 = 1;
const OVERDUE: u8 = 2;

/// Whether the text is within the size limit and, counted plainly (quotes and
/// comments included), the depth limit. A first filter: see the module doc.
pub fn check(text: &str) -> Result<(), String> {
    if text.len() > MAX_BYTES {
        return Err(format!("too large: {} bytes, the limit is {MAX_BYTES}", text.len()));
    }
    let (mut depth, mut deepest) = (0usize, 0usize);
    for b in text.bytes() {
        match b {
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if deepest > MAX_DEPTH {
        return Err(format!("nested too deep: [ and {{ nest {deepest} deep, the limit is {MAX_DEPTH}"));
    }
    Ok(())
}

/// Run `f` (a parse) on its own thread, waiting at most [`TIMEOUT`] for it.
/// Refused only while [`MAX_OVERDUE`] earlier parses of the pool are past
/// their time and still running.
pub fn bounded<T: Send + 'static>(pool: &'static Pool, f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    use std::sync::atomic::AtomicU8;
    use std::sync::mpsc::RecvTimeoutError;
    if pool.overdue.load(Ordering::SeqCst) >= MAX_OVERDUE {
        return Err("earlier YAML that took too long is still being read; try again later".into());
    }
    let state = std::sync::Arc::new(AtomicU8::new(RUNNING));
    let (tx, rx) = std::sync::mpsc::channel();
    let thread_state = state.clone();
    std::thread::Builder::new()
        .name("yaml".into())
        .spawn(move || {
            // Marked done even if `f` panics, so an overdue count is given back.
            struct Done(std::sync::Arc<AtomicU8>, &'static Pool);
            impl Drop for Done {
                fn drop(&mut self) {
                    if self.0.swap(DONE, Ordering::SeqCst) == OVERDUE {
                        self.1.overdue.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }
            let _done = Done(thread_state, pool);
            let _ = tx.send(f());
        })
        .map_err(|e| e.to_string())?;
    match rx.recv_timeout(TIMEOUT) {
        Ok(v) => Ok(v),
        Err(RecvTimeoutError::Disconnected) => Err("the YAML parser failed".into()),
        Err(RecvTimeoutError::Timeout) => {
            // Counted as overdue only if it has not finished meanwhile.
            if state.compare_exchange(RUNNING, OVERDUE, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                pool.overdue.fetch_add(1, Ordering::SeqCst);
            } else if let Ok(v) = rx.try_recv() {
                return Ok(v);
            }
            Err(format!("took longer than {}s to read", TIMEOUT.as_secs()))
        }
    }
}

/// Parse YAML the user edits within the limits. A parse error reads `not valid
/// YAML: ...`, a refusal says which limit it hit.
pub fn from_str<T: DeserializeOwned + Send + 'static>(text: &str) -> Result<T, String> {
    from_str_in(&EDITS, text)
}

pub fn from_str_in<T: DeserializeOwned + Send + 'static>(pool: &'static Pool, text: &str) -> Result<T, String> {
    check(text)?;
    let text = text.to_string();
    bounded(pool, move || serde_yaml::from_str(&text).map_err(|e| format!("not valid YAML: {e}")))?
}

/// Read a file of at most [`MAX_BYTES`]: a regular file (after links), read
/// through a bounded reader, so a link to `/dev/zero` or a FIFO named
/// `x.yaml` cannot hang or fill memory.
pub fn read_file(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_BYTES as u64 {
        return Err(format!("too large: {} bytes, the limit is {MAX_BYTES}", meta.len()));
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() > MAX_BYTES {
        return Err(format!("too large: over {MAX_BYTES} bytes"));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn deep_nesting_is_refused_fast() {
        let deep = "{a: ".repeat(64_000);
        let at = Instant::now();
        assert!(from_str::<serde_yaml::Value>(&deep).unwrap_err().contains("nest 64000 deep"));
        assert!(at.elapsed().as_millis() < 500, "refused before parsing");
        let ok = format!("{}1{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        // Many unbalanced brackets in strings, as a script in a ConfigMap may hold.
        assert!(check(&"- \"[INFO\"\n".repeat(500)).is_ok());
        assert!(check(&ok).is_ok());
        assert!(check(&format!("[{ok}]")).is_err());
    }

    static TEST: Pool = Pool::new();

    #[test]
    fn hidden_nesting_runs_out_of_time() {
        // Closing brackets in quotes and comments hide the nesting from the
        // count; the time limit still ends the parse.
        for text in ["{a: \"}\", b: ".repeat(40_000), "{a: #}\n".repeat(40_000)] {
            assert!(check(&text).is_ok(), "the count is fooled");
            let at = Instant::now();
            let err = from_str_in::<serde_yaml::Value>(&TEST, &text).unwrap_err();
            assert!(at.elapsed() < TIMEOUT + Duration::from_secs(1), "{err}");
        }
        // Two overdue in this pool: the next is refused at once, other pools are not.
        assert!(from_str_in::<serde_yaml::Value>(&TEST, "a: 1").unwrap_err().contains("still being read"));
        assert!(from_str::<serde_yaml::Value>("a: 1").is_ok(), "the user's edits have their own pool");
        let panicked = bounded(&TEST_PANIC, || -> u8 { panic!("boom") });
        assert_eq!(panicked.unwrap_err(), "the YAML parser failed");
    }

    static TEST_PANIC: Pool = Pool::new();

    #[test]
    fn many_shallow_brackets_are_fine() {
        // A JSON manifest: thousands of brackets, a few levels deep.
        let json = format!("{{\"items\": [{}{{}}]}}", "{\"a\": {\"b\": [1, 2]}},".repeat(20_000));
        assert!(from_str::<serde_yaml::Value>(&json).is_ok());
        assert!(check(&"x".repeat(MAX_BYTES + 1)).unwrap_err().starts_with("too large"));
        assert!(from_str::<serde_yaml::Value>("a: [").unwrap_err().starts_with("not valid YAML"));
        // Closing brackets never take the depth below zero.
        assert!(check(&format!("{}{}", "]".repeat(10_000), "[".repeat(10))).is_ok());
    }

    #[test]
    fn files_are_read_within_limits() {
        let dir = std::env::temp_dir().join(format!("podlight-yamlsafe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = dir.join("ok.yaml");
        std::fs::write(&ok, "a: 1\n").unwrap();
        assert_eq!(read_file(&ok).unwrap(), "a: 1\n");
        assert!(read_file(&dir).unwrap_err().contains("not a regular file"));
        #[cfg(unix)]
        {
            let zero = dir.join("zero.yaml");
            let _ = std::os::unix::fs::symlink("/dev/zero", &zero);
            assert!(read_file(&zero).unwrap_err().contains("not a regular file"), "a link to a device");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
