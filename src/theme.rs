//! Color themes for the terminal UI and the web UI. A theme is a palette of
//! roles (text, muted, ok, warn, error, ...) that `ui.rs` draws with, picked by
//! name (`theme:` in the config file, `:theme` in the TUI, the web UI's
//! settings); the config's `skin:` colors override single roles on top.

use std::sync::RwLock;

use ratatui::style::Color;

/// Every color the UI draws with, by what it means.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// The screen's background; None leaves the terminal's own.
    pub bg: Option<Color>,
    /// Text, where nothing else is said.
    pub text: Color,
    /// Headers, counts, emphasis.
    pub bright: Color,
    /// Secondary details: ages, reasons, chart axes.
    pub muted: Color,
    /// Borders and the least important text.
    pub dim: Color,
    pub accent: Color,
    /// Rows that look fine (the accent, except in mono).
    pub healthy: Color,
    /// Key hints.
    pub key: Color,
    /// Field labels.
    pub label: Color,
    /// Rows marked for a bulk action.
    pub mark: Color,
    pub ok: Color,
    pub warn: Color,
    pub error: Color,
    /// The views underneath in the footer.
    pub info: Color,
    /// The logo, the current view in the footer, search matches.
    pub highlight: Color,
    pub chart_cpu: Color,
    pub chart_mem: Color,
    /// Text on accent, highlight, ok/warn/error backgrounds.
    pub on_light: Color,
    /// Text on info, key and error badges.
    pub on_dark: Color,
    /// Web UI only: card and border colors (None: the page's own).
    pub panel: Option<Color>,
    pub line: Option<Color>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The terminal's own 16 colors and background.
    Terminal,
    Dark,
    Light,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Terminal => "terminal",
            Kind::Dark => "dark",
            Kind::Light => "light",
        }
    }
}

pub struct Theme {
    pub name: &'static str,
    pub kind: Kind,
    pub about: &'static str,
    pub palette: Palette,
}

const fn rgb(c: u32) -> Color {
    Color::Rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

/// The terminal's own colors: what podlight always used.
pub const TERMINAL: Palette = Palette {
    bg: None,
    text: Color::Reset,
    bright: Color::White,
    muted: Color::Gray,
    dim: Color::DarkGray,
    accent: Color::Cyan,
    healthy: Color::Cyan,
    key: Color::Magenta,
    label: Color::Yellow,
    mark: Color::LightMagenta,
    ok: Color::Green,
    warn: Color::Yellow,
    error: Color::Red,
    info: Color::Blue,
    highlight: Color::LightYellow,
    chart_cpu: Color::Cyan,
    chart_mem: Color::Magenta,
    on_light: Color::Black,
    on_dark: Color::White,
    panel: None,
    line: None,
};

/// A palette in 24-bit colors with its own background.
#[allow(clippy::too_many_arguments)]
const fn rgb_palette(
    bg: u32,
    panel: u32,
    line: u32,
    [text, bright, muted, dim]: [u32; 4],
    [accent, key, label, mark]: [u32; 4],
    [ok, warn, error, info]: [u32; 4],
    [highlight, chart_cpu, chart_mem]: [u32; 3],
    [on_light, on_dark]: [u32; 2],
) -> Palette {
    Palette {
        bg: Some(rgb(bg)),
        text: rgb(text),
        bright: rgb(bright),
        muted: rgb(muted),
        dim: rgb(dim),
        accent: rgb(accent),
        healthy: rgb(accent),
        key: rgb(key),
        label: rgb(label),
        mark: rgb(mark),
        ok: rgb(ok),
        warn: rgb(warn),
        error: rgb(error),
        info: rgb(info),
        highlight: rgb(highlight),
        chart_cpu: rgb(chart_cpu),
        chart_mem: rgb(chart_mem),
        on_light: rgb(on_light),
        on_dark: rgb(on_dark),
        panel: Some(rgb(panel)),
        line: Some(rgb(line)),
    }
}

pub const THEMES: &[Theme] = &[
    Theme { name: "terminal", kind: Kind::Terminal, about: "your terminal's colors (default)", palette: TERMINAL },
    Theme {
        name: "dracula",
        kind: Kind::Dark,
        about: "Dracula",
        palette: rgb_palette(
            0x282a36,
            0x303241,
            0x44475a,
            [0xf8f8f2, 0xffffff, 0xbfc2d4, 0x6272a4],
            [0x8be9fd, 0xff79c6, 0xf1fa8c, 0xbd93f9],
            [0x50fa7b, 0xffb86c, 0xff5555, 0x6272a4],
            [0xf1fa8c, 0x8be9fd, 0xff79c6],
            [0x282a36, 0x282a36],
        ),
    },
    Theme {
        name: "nord",
        kind: Kind::Dark,
        about: "Nord",
        palette: rgb_palette(
            0x2e3440,
            0x3b4252,
            0x434c5e,
            [0xd8dee9, 0xeceff4, 0xaeb7c6, 0x616e88],
            [0x88c0d0, 0xb48ead, 0xebcb8b, 0xd08770],
            [0xa3be8c, 0xebcb8b, 0xbf616a, 0x5e81ac],
            [0xebcb8b, 0x88c0d0, 0xb48ead],
            [0x2e3440, 0x2e3440],
        ),
    },
    Theme {
        name: "gruvbox-dark",
        kind: Kind::Dark,
        about: "Gruvbox dark",
        palette: rgb_palette(
            0x282828,
            0x32302f,
            0x504945,
            [0xebdbb2, 0xfbf1c7, 0xbdae93, 0x928374],
            [0x8ec07c, 0xd3869b, 0xfabd2f, 0xfe8019],
            [0xb8bb26, 0xfabd2f, 0xfb4934, 0x458588],
            [0xfabd2f, 0x8ec07c, 0xd3869b],
            [0x282828, 0x282828],
        ),
    },
    Theme {
        name: "catppuccin-mocha",
        kind: Kind::Dark,
        about: "Catppuccin Mocha",
        palette: rgb_palette(
            0x1e1e2e,
            0x181825,
            0x45475a,
            [0xcdd6f4, 0xf5e0dc, 0xa6adc8, 0x6c7086],
            [0x89b4fa, 0xcba6f7, 0xf9e2af, 0xf5c2e7],
            [0xa6e3a1, 0xf9e2af, 0xf38ba8, 0x74c7ec],
            [0xf9e2af, 0x89dceb, 0xcba6f7],
            [0x1e1e2e, 0x1e1e2e],
        ),
    },
    Theme {
        name: "tokyo-night",
        kind: Kind::Dark,
        about: "Tokyo Night",
        palette: rgb_palette(
            0x1a1b26,
            0x16161e,
            0x292e42,
            [0xc0caf5, 0xe0e6ff, 0xa9b1d6, 0x565f89],
            [0x7aa2f7, 0xbb9af7, 0xe0af68, 0xff9e64],
            [0x9ece6a, 0xe0af68, 0xf7768e, 0x2ac3de],
            [0xe0af68, 0x7dcfff, 0xbb9af7],
            [0x1a1b26, 0x1a1b26],
        ),
    },
    Theme {
        name: "solarized-light",
        kind: Kind::Light,
        about: "Solarized light, accents darkened for contrast",
        palette: rgb_palette(
            0xfdf6e3,
            0xeee8d5,
            0xddd6c1,
            [0x586e75, 0x073642, 0x657b83, 0x93a1a1],
            [0x268bd2, 0xd33682, 0xab8100, 0x6c71c4],
            [0x7c8f00, 0xab8100, 0xdc322f, 0x268bd2],
            [0xab8100, 0x27958d, 0xd33682],
            [0xfdf6e3, 0xfdf6e3],
        ),
    },
    Theme {
        name: "catppuccin-latte",
        kind: Kind::Light,
        about: "Catppuccin Latte, accents darkened for contrast",
        palette: rgb_palette(
            0xeff1f5,
            0xe6e9ef,
            0xccd0da,
            [0x4c4f69, 0x2c2f45, 0x6c6f85, 0x9ca0b0],
            [0x1e66f5, 0x8839ef, 0xb67418, 0xe23fb6],
            [0x3c9628, 0xb67418, 0xd20f39, 0x6078fd],
            [0xb67418, 0x038cc2, 0x8839ef],
            [0xeff1f5, 0xeff1f5],
        ),
    },
    Theme {
        name: "github-light",
        kind: Kind::Light,
        about: "GitHub light",
        palette: rgb_palette(
            0xffffff,
            0xf6f8fa,
            0xd0d7de,
            [0x1f2328, 0x0d1117, 0x656d76, 0x8c959f],
            [0x0969da, 0x8250df, 0x9a6700, 0xbf3989],
            [0x1a7f37, 0x9a6700, 0xd1242f, 0x0550ae],
            [0x9a6700, 0x0969da, 0x8250df],
            [0xffffff, 0xffffff],
        ),
    },
    Theme {
        name: "high-contrast",
        kind: Kind::Dark,
        about: "bright colors on black",
        palette: Palette {
            bg: Some(Color::Black),
            text: Color::White,
            bright: Color::White,
            muted: Color::Gray,
            dim: Color::Gray,
            accent: Color::LightCyan,
            healthy: Color::LightCyan,
            key: Color::LightMagenta,
            label: Color::LightYellow,
            mark: Color::LightBlue,
            ok: Color::LightGreen,
            warn: Color::LightYellow,
            error: Color::LightRed,
            info: Color::LightBlue,
            highlight: Color::LightYellow,
            chart_cpu: Color::LightCyan,
            chart_mem: Color::LightMagenta,
            on_light: Color::Black,
            on_dark: Color::Black,
            panel: Some(Color::Black),
            line: Some(Color::Gray),
        },
    },
    Theme {
        name: "mono",
        kind: Kind::Terminal,
        about: "black and white, one accent; status by its words, not color",
        palette: Palette {
            bg: None,
            text: Color::Reset,
            bright: Color::White,
            muted: Color::Gray,
            dim: Color::DarkGray,
            accent: Color::Cyan,
            healthy: Color::Reset,
            key: Color::White,
            label: Color::Gray,
            mark: Color::Cyan,
            ok: Color::Gray,
            warn: Color::White,
            error: Color::White,
            info: Color::DarkGray,
            highlight: Color::White,
            chart_cpu: Color::White,
            chart_mem: Color::Gray,
            on_light: Color::Black,
            on_dark: Color::White,
            panel: None,
            line: None,
        },
    },
];

pub fn find(name: &str) -> Option<&'static Theme> {
    let name = name.trim();
    let name = if name.eq_ignore_ascii_case("default") { "terminal" } else { name };
    THEMES.iter().find(|t| t.name.eq_ignore_ascii_case(name))
}

pub fn names() -> String {
    THEMES.iter().map(|t| t.name).collect::<Vec<_>>().join(", ")
}

struct Active {
    name: &'static str,
    palette: Palette,
}

static ACTIVE: RwLock<Active> = RwLock::new(Active { name: "terminal", palette: TERMINAL });

/// The palette drawing uses now.
pub fn current() -> Palette {
    ACTIVE.read().map(|a| a.palette).unwrap_or(TERMINAL)
}

/// The name of the theme in use.
pub fn current_name() -> &'static str {
    ACTIVE.read().map(|a| a.name).unwrap_or("terminal")
}

/// Use a theme (with the config's skin applied) from the next frame on.
pub fn set(name: &'static str, palette: Palette) {
    if let Ok(mut a) = ACTIVE.write() {
        *a = Active { name, palette };
    }
}

/// The palette as the web UI's CSS variables. A terminal theme sets only
/// the skin roles, keeping the page's own light and dark colors.
pub fn css(kind: Kind, p: &Palette) -> Vec<(&'static str, String)> {
    let c = crate::config::css_color;
    let mut v = vec![("key", c(p.key)), ("label", c(p.label)), ("mark", c(p.mark))];
    if kind == Kind::Terminal {
        return v;
    }
    v.extend([
        ("accent", c(p.accent)),
        ("on-accent", c(p.on_light)),
        ("text", c(p.text)),
        ("muted", c(p.muted)),
        ("ok", c(p.ok)),
        ("warn", c(p.warn)),
        ("bad", c(p.error)),
    ]);
    for (k, col) in [("bg", p.bg), ("panel", p.panel), ("line", p.line)] {
        if let Some(col) = col {
            v.push((k, c(col)));
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_are_found_by_name() {
        assert_eq!(find("Nord").unwrap().name, "nord");
        assert_eq!(find("default").unwrap().name, "terminal");
        assert!(find("neon").is_none());
        let mut names: Vec<_> = THEMES.iter().map(|t| t.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), THEMES.len(), "theme names are unique");
    }

    /// WCAG relative luminance of an sRGB color.
    fn luminance(c: Color) -> f64 {
        let Color::Rgb(r, g, b) = c else { panic!("not rgb: {c:?}") };
        let ch = |v: u8| {
            let v = v as f64 / 255.0;
            if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
    }

    fn contrast(a: Color, b: Color) -> f64 {
        let (x, y) = (luminance(a), luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn rgb_themes_keep_text_readable() {
        for t in THEMES {
            let p = t.palette;
            let Some(bg @ Color::Rgb(..)) = p.bg else { continue };
            // Body text: WCAG AA (4.5); status and accents, which are short and
            // also told by their words: 3.
            assert!(contrast(p.text, bg) >= 4.5, "{}: text", t.name);
            for (role, c) in
                [("muted", p.muted), ("accent", p.accent), ("ok", p.ok), ("warn", p.warn), ("error", p.error)]
            {
                assert!(contrast(c, bg) >= 3.0, "{}: {role} {:.2}", t.name, contrast(c, bg));
            }
            // Text on colored backgrounds: the selected row, the current view
            // and search matches, and the footer's badges.
            for (role, fg, back) in [
                ("selection", p.on_light, p.accent),
                ("highlight", p.on_light, p.highlight),
                ("error badge", p.on_dark, p.error),
                ("key badge", p.on_dark, p.key),
                ("info badge", p.on_dark, p.info),
            ] {
                assert!(contrast(fg, back) >= 3.0, "{}: {role} {:.2}", t.name, contrast(fg, back));
            }
            assert_eq!(t.kind == Kind::Light, luminance(bg) > 0.5, "{}: kind", t.name);
        }
    }
}
