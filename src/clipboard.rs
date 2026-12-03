//! Copy text to the clipboard. OSC 52 works over SSH and in most modern
//! terminals (inside tmux it needs `set-clipboard on`); a local clipboard
//! tool, when one is installed, covers terminals that ignore OSC 52.

use std::io::Write;

use anyhow::{Result, anyhow};
use base64::Engine as _;

/// The OSC 52 sequence that sets the system clipboard to `text`.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64::engine::general_purpose::STANDARD.encode(text))
}

pub fn copy(text: &str) -> Result<()> {
    let mut out = std::io::stdout();
    out.write_all(osc52(text).as_bytes())?;
    out.flush()?;
    // Over SSH a local tool would fill the remote machine's clipboard: rely on OSC 52 there.
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return Ok(());
    }
    let tools: &[(&str, &[&str])] = &[
        ("pbcopy", &[]),
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (tool, args) in tools {
        let child = std::process::Command::new(tool)
            .args(*args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let Ok(mut child) = child else { continue };
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        return match child.wait()?.success() {
            true => Ok(()),
            false => Err(anyhow!("{tool} failed")),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes_osc52() {
        assert_eq!(super::osc52("web"), "\x1b]52;c;d2Vi\x07");
    }
}
