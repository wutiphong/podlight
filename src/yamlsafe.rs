//! YAML read from files and editors, with limits that keep a crafted text
//! from stalling podlight. serde_yaml's time grows with the square of how
//! deep `[` and `{` nest when they follow a key (`{a: {a: ...` 64,000 deep
//! takes ten seconds; 256 KiB of text), while many shallow brackets, as in a
//! JSON manifest, stay fast. So the nesting depth is limited, not the count.

use serde::de::DeserializeOwned;

/// The deepest `[`/`{` nesting accepted. Real manifests nest a few levels;
/// at this depth the worst shape parses in about a millisecond.
pub const MAX_DEPTH: usize = 256;
/// The largest text accepted.
pub const MAX_BYTES: usize = 8 << 20;

/// Whether the text is within the limits. Brackets are counted wherever they
/// are, in quotes and comments too: telling YAML's quotes apart would need a
/// parser, and an unbalanced bracket in a string only adds one level.
pub fn check(text: &str) -> Result<(), String> {
    if text.len() > MAX_BYTES {
        return Err(format!("{} bytes; the limit is {MAX_BYTES}", text.len()));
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
        return Err(format!("[ and {{ nest {deepest} deep; the limit is {MAX_DEPTH}"));
    }
    Ok(())
}

/// [`check`], then parse.
pub fn from_str<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    check(text)?;
    serde_yaml::from_str(text).map_err(|e| e.to_string())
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
        assert!(check(&ok).is_ok());
        assert!(check(&format!("[{ok}]")).is_err());
    }

    #[test]
    fn many_shallow_brackets_are_fine() {
        // A JSON manifest: thousands of brackets, a few levels deep.
        let json = format!("{{\"items\": [{}{{}}]}}", "{\"a\": {\"b\": [1, 2]}},".repeat(20_000));
        assert!(from_str::<serde_yaml::Value>(&json).is_ok());
        assert!(check(&"x".repeat(MAX_BYTES + 1)).is_err());
        // Closing brackets never take the depth below zero.
        assert!(check(&format!("{}{}", "]".repeat(10_000), "[".repeat(10))).is_ok());
    }
}
