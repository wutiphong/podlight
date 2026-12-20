//! Copy text to the clipboard. OSC 52 works over SSH and in most modern
//! terminals (inside tmux it needs `set-clipboard on`); a local clipboard
//! tool, when one is installed, covers terminals that ignore OSC 52.

use std::io::Write;

use anyhow::Result;
use base64::Engine as _;

/// The OSC 52 sequence that sets the system clipboard to `text`.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64::engine::general_purpose::STANDARD.encode(text))
}

/// How the text reached the clipboard.
#[derive(Debug, PartialEq)]
pub enum Via {
    /// A local clipboard tool took it (and OSC 52 was sent too).
    Tool(&'static str),
    /// Only the OSC 52 sequence: the terminal sets the clipboard if it allows
    /// it, and says nothing either way. `Some(tool)` when a local tool failed.
    Terminal(Option<&'static str>),
}

impl Via {
    /// The flash after copying `what` ("12 lines", a name).
    pub fn message(&self, what: &str) -> String {
        match self {
            Via::Tool(tool) => format!("Copied {what} ({tool})"),
            Via::Terminal(None) => format!(
                "Sent {what} to the terminal's clipboard (OSC 52; if pasting fails, the terminal or tmux does not allow it)"
            ),
            Via::Terminal(Some(tool)) => {
                format!("{tool} failed; sent {what} to the terminal's clipboard instead (OSC 52)")
            }
        }
    }
}

pub fn copy(text: &str) -> Result<Via> {
    let mut out = std::io::stdout();
    out.write_all(osc52(text).as_bytes())?;
    out.flush()?;
    // Over SSH a local tool would fill the remote machine's clipboard: rely on OSC 52 there.
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return Ok(Via::Terminal(None));
    }
    // A tool for a display that is not there (wl-copy on an X11 desktop that
    // has wl-clipboard installed too) is skipped, and one that fails gives
    // way to the next.
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let tools: &[(&str, &[&str], bool)] = &[
        ("pbcopy", &[], cfg!(target_os = "macos")),
        ("wl-copy", &[], wayland),
        ("xclip", &["-selection", "clipboard"], x11),
        ("xsel", &["--clipboard", "--input"], x11),
    ];
    let mut failed = None;
    for (tool, args, _) in tools.iter().filter(|t| t.2) {
        let child = std::process::Command::new(tool)
            .args(*args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let Ok(mut child) = child else { continue };
        // Dropped after writing, so the tool sees the end of its input.
        let wrote = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        // OSC 52 went out already, so a failed tool still leaves that.
        let ok = child.wait().is_ok_and(|s| s.success()) && wrote;
        if ok {
            return Ok(Via::Tool(tool));
        }
        failed.get_or_insert(*tool);
    }
    Ok(Via::Terminal(failed))
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes_osc52() {
        assert_eq!(super::osc52("web"), "\x1b]52;c;d2Vi\x07");
    }

    #[test]
    fn says_how_it_copied() {
        use super::Via;
        assert_eq!(Via::Tool("pbcopy").message("web"), "Copied web (pbcopy)");
        assert!(Via::Terminal(None).message("3 lines").starts_with("Sent 3 lines to the terminal's clipboard (OSC 52"));
        assert!(Via::Terminal(Some("xclip")).message("web").starts_with("xclip failed; sent web"));
    }
}
