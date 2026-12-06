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
    /// The footer's MCP badge: the theme's key color, which a skin's `key`
    /// does not change, so the badge's text stays readable on it.
    pub badge: Color,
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
    badge: Color::Magenta,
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
        badge: rgb(key),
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

/// The built-in themes. Every one taken from another project is credited, with
/// its copyright and license, in `THIRD_PARTY_THEMES.md` (a test checks it).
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
            [0xd8dee9, 0xeceff4, 0xaeb7c6, 0x6f7d98],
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
            [0xc0caf5, 0xe0e6ff, 0xa9b1d6, 0x5c6692],
            [0x7aa2f7, 0xbb9af7, 0xe0af68, 0xff9e64],
            [0x9ece6a, 0xe0af68, 0xf7768e, 0x2ac3de],
            [0xe0af68, 0x7dcfff, 0xbb9af7],
            [0x1a1b26, 0x1a1b26],
        ),
    },
    Theme {
        name: "one-dark",
        kind: Kind::Dark,
        about: "One Dark",
        palette: rgb_palette(
            0x282c34,
            0x21252b,
            0x3e4452,
            [0xabb2bf, 0xdcdfe4, 0x8b92a0, 0x6d7685],
            [0x61afef, 0xc678dd, 0xe5c07b, 0xd19a66],
            [0x98c379, 0xe5c07b, 0xe06c75, 0x56b6c2],
            [0xe5c07b, 0x56b6c2, 0xc678dd],
            [0x282c34, 0x282c34],
        ),
    },
    Theme {
        name: "monokai",
        kind: Kind::Dark,
        about: "Monokai",
        palette: rgb_palette(
            0x272822,
            0x1e1f1c,
            0x3e3d32,
            [0xf8f8f2, 0xffffff, 0xcfcfc2, 0x75715e],
            [0x66d9ef, 0xf92672, 0xe6db74, 0xae81ff],
            [0xa6e22e, 0xfd971f, 0xf92672, 0xae81ff],
            [0xe6db74, 0x66d9ef, 0xae81ff],
            [0x272822, 0x272822],
        ),
    },
    Theme {
        name: "github-dark",
        kind: Kind::Dark,
        about: "GitHub dark",
        palette: rgb_palette(
            0x0d1117,
            0x161b22,
            0x30363d,
            [0xe6edf3, 0xffffff, 0x8d96a0, 0x6e7681],
            [0x4493f8, 0xab7df8, 0xd29922, 0xdb61a2],
            [0x3fb950, 0xd29922, 0xf85149, 0x4493f8],
            [0xd29922, 0x4493f8, 0xab7df8],
            [0x0d1117, 0x0d1117],
        ),
    },
    Theme {
        name: "solarized-dark",
        kind: Kind::Dark,
        about: "Solarized dark",
        palette: rgb_palette(
            0x002b36,
            0x073642,
            0x0a4555,
            [0x839496, 0x93a1a1, 0x657b83, 0x5d757c],
            [0x268bd2, 0xd33682, 0xb58900, 0x6c71c4],
            [0x859900, 0xb58900, 0xdc322f, 0x2aa198],
            [0xb58900, 0x2aa198, 0xd33682],
            [0x002b36, 0x002b36],
        ),
    },
    Theme {
        name: "rose-pine",
        kind: Kind::Dark,
        about: "Rosé Pine",
        palette: rgb_palette(
            0x191724,
            0x1f1d2e,
            0x403d52,
            [0xe0def4, 0xe0def4, 0x908caa, 0x6e6a86],
            [0xc4a7e7, 0x9ccfd8, 0xf6c177, 0xebbcba],
            [0x9ccfd8, 0xf6c177, 0xeb6f92, 0x31748f],
            [0xf6c177, 0x9ccfd8, 0xc4a7e7],
            [0x191724, 0x191724],
        ),
    },
    Theme {
        name: "everforest-dark",
        kind: Kind::Dark,
        about: "Everforest dark",
        palette: rgb_palette(
            0x2d353b,
            0x343f44,
            0x475258,
            [0xd3c6aa, 0xd3c6aa, 0x9da9a0, 0x7a8478],
            [0x7fbbb3, 0xd699b6, 0xdbbc7f, 0xe69875],
            [0xa7c080, 0xdbbc7f, 0xe67e80, 0x83c092],
            [0xdbbc7f, 0x83c092, 0xd699b6],
            [0x2d353b, 0x2d353b],
        ),
    },
    Theme {
        name: "kanagawa",
        kind: Kind::Dark,
        about: "Kanagawa",
        palette: rgb_palette(
            0x1f1f28,
            0x16161d,
            0x363646,
            [0xdcd7ba, 0xdcd7ba, 0xc8c093, 0x727169],
            [0x7e9cd8, 0x957fb8, 0xe6c384, 0xd27e99],
            [0x98bb6c, 0xff9e3b, 0xe46876, 0x7fb4ca],
            [0xe6c384, 0x7fb4ca, 0x957fb8],
            [0x1f1f28, 0x1f1f28],
        ),
    },
    Theme {
        name: "night-owl",
        kind: Kind::Dark,
        about: "Night Owl",
        palette: rgb_palette(
            0x011627,
            0x0b2942,
            0x1d3b53,
            [0xd6deeb, 0xffffff, 0x5f7e97, 0x4c657b],
            [0x82aaff, 0xc792ea, 0xecc48d, 0xf78c6c],
            [0xaddb67, 0xecc48d, 0xef5350, 0x7fdbca],
            [0xecc48d, 0x7fdbca, 0xc792ea],
            [0x011627, 0x011627],
        ),
    },
    Theme {
        name: "darcula",
        kind: Kind::Dark,
        about: "Darcula",
        palette: rgb_palette(
            0x2b2b2b,
            0x3c3f41,
            0x515151,
            [0xa9b7c6, 0xa9b7c6, 0x808080, 0x707477],
            [0x6897bb, 0x9876aa, 0xffc66d, 0xcc7832],
            [0x6a8759, 0xcc7832, 0xff6b68, 0x6897bb],
            [0xffc66d, 0x6897bb, 0x9876aa],
            [0x2b2b2b, 0x2b2b2b],
        ),
    },
    Theme {
        name: "ayu-dark",
        kind: Kind::Dark,
        about: "ayu dark",
        palette: rgb_palette(
            0x0d1017,
            0x0b0e14,
            0x1b1f29,
            [0xbfbdb6, 0xfcf8ec, 0x677189, 0x5a6673],
            [0xe6b450, 0xd2a6ff, 0xffb454, 0xff8f40],
            [0xaad94c, 0xffb454, 0xf07178, 0x59c2ff],
            [0xffb454, 0x95e6cb, 0xd2a6ff],
            [0x0d1017, 0x0d1017],
        ),
    },
    Theme {
        name: "ayu-mirage",
        kind: Kind::Dark,
        about: "ayu mirage",
        palette: rgb_palette(
            0x1f2430,
            0x181c26,
            0x171b24,
            [0xcccac2, 0xfefaec, 0x7e8798, 0x6e7c8f],
            [0xffcc66, 0xdfbfff, 0xffcd66, 0xffa659],
            [0xd5ff80, 0xffcd66, 0xf28779, 0x73d0ff],
            [0xffcd66, 0x95e6cb, 0xdfbfff],
            [0x1f2430, 0x1f2430],
        ),
    },
    Theme {
        name: "catppuccin-frappe",
        kind: Kind::Dark,
        about: "Catppuccin Frappé",
        palette: rgb_palette(
            0x303446,
            0x292c3c,
            0x414559,
            [0xc6d0f5, 0xc6d0f5, 0xa5adce, 0x777d97],
            [0x8caaee, 0xca9ee6, 0xe5c890, 0xef9f76],
            [0xa6d189, 0xe5c890, 0xe78284, 0x85c1dc],
            [0xe5c890, 0x99d1db, 0xca9ee6],
            [0x303446, 0x303446],
        ),
    },
    Theme {
        name: "catppuccin-macchiato",
        kind: Kind::Dark,
        about: "Catppuccin Macchiato",
        palette: rgb_palette(
            0x24273a,
            0x1e2030,
            0x363a4f,
            [0xcad3f5, 0xcad3f5, 0xa5adcb, 0x6e738d],
            [0x8aadf4, 0xc6a0f6, 0xeed49f, 0xf5a97f],
            [0xa6da95, 0xeed49f, 0xed8796, 0x7dc4e4],
            [0xeed49f, 0x91d7e3, 0xc6a0f6],
            [0x24273a, 0x24273a],
        ),
    },
    Theme {
        name: "tokyo-night-storm",
        kind: Kind::Dark,
        about: "Tokyo Night Storm",
        palette: rgb_palette(
            0x24283b,
            0x1f2335,
            0x414868,
            [0xc0caf5, 0xc0caf5, 0xa9b1d6, 0x66709f],
            [0x7aa2f7, 0xbb9af7, 0xe0af68, 0xff9e64],
            [0x9ece6a, 0xe0af68, 0xf7768e, 0x2ac3de],
            [0xe0af68, 0x7dcfff, 0xbb9af7],
            [0x24283b, 0x24283b],
        ),
    },
    Theme {
        name: "nightfox",
        kind: Kind::Dark,
        about: "Nightfox",
        palette: rgb_palette(
            0x192330,
            0x131a24,
            0x39506d,
            [0xcdcecf, 0xd6d6d7, 0xaeafb0, 0x738091],
            [0x719cd6, 0x9d79d6, 0xdbc074, 0xf4a261],
            [0x81b29a, 0xdbc074, 0xc94f6d, 0x63cdcf],
            [0xdbc074, 0x63cdcf, 0x9d79d6],
            [0x192330, 0x192330],
        ),
    },
    Theme {
        name: "sonokai",
        kind: Kind::Dark,
        about: "Sonokai",
        palette: rgb_palette(
            0x2c2e34,
            0x33353f,
            0x414550,
            [0xe2e2e3, 0xe2e2e3, 0x7f8490, 0x70778b],
            [0x76cce0, 0xb39df3, 0xe7c664, 0xf39660],
            [0x9ed072, 0xe7c664, 0xfc5d7c, 0x76cce0],
            [0xe7c664, 0x76cce0, 0xb39df3],
            [0x2c2e34, 0x2c2e34],
        ),
    },
    Theme {
        name: "iceberg-dark",
        kind: Kind::Dark,
        about: "Iceberg dark",
        palette: rgb_palette(
            0x161821,
            0x1e2132,
            0x444b71,
            [0xc6c8d1, 0xeff0f4, 0x6b7089, 0x596294],
            [0x84a0c6, 0xa093c7, 0xe2a478, 0x89b8c2],
            [0xb4be82, 0xe2a478, 0xe27878, 0x89b8c2],
            [0xe2a478, 0x89b8c2, 0xa093c7],
            [0x161821, 0x161821],
        ),
    },
    Theme {
        name: "flexoki-dark",
        kind: Kind::Dark,
        about: "Flexoki dark",
        palette: rgb_palette(
            0x100f0f,
            0x1c1b1a,
            0x343331,
            [0xcecdc3, 0xe6e4d9, 0x878580, 0x61605d],
            [0x4385be, 0x8b7ec8, 0xd0a215, 0xda702c],
            [0x879a39, 0xd0a215, 0xd14d41, 0x3aa99f],
            [0xd0a215, 0x3aa99f, 0x8b7ec8],
            [0x100f0f, 0x100f0f],
        ),
    },
    Theme {
        name: "cobalt2",
        kind: Kind::Dark,
        about: "Cobalt2",
        palette: rgb_palette(
            0x193549,
            0x15232d,
            0x0d3a58,
            [0xffffff, 0xffffff, 0xaaaaaa, 0x0078f6],
            [0xffc600, 0xfb94ff, 0xffc600, 0xff9d00],
            [0x3ad900, 0xffc600, 0xff628c, 0x80fcff],
            [0xffc600, 0x80fcff, 0xfb94ff],
            [0x193549, 0x193549],
        ),
    },
    Theme {
        name: "poimandres",
        kind: Kind::Dark,
        about: "Poimandres",
        palette: rgb_palette(
            0x1b1e28,
            0x171922,
            0x303340,
            [0xa6accd, 0xe4f0fb, 0x767c9d, 0x566c80],
            [0x5de4c7, 0xfcc5e9, 0xfffac2, 0xadd7ff],
            [0x5de4c7, 0xfffac2, 0xd0679d, 0x89ddff],
            [0xfffac2, 0x89ddff, 0xfcc5e9],
            [0x1b1e28, 0x1b1e28],
        ),
    },
    Theme {
        name: "oxocarbon",
        kind: Kind::Dark,
        about: "Oxocarbon",
        palette: rgb_palette(
            0x161616,
            0x2a2a2a,
            0x404040,
            [0xd5d5d5, 0xf3f3f3, 0xa2a2a2, 0x646464],
            [0x78a9ff, 0xbe95ff, 0x82cfff, 0xff7eb6],
            [0x42be65, 0x82cfff, 0xee5396, 0x3ddbd9],
            [0x82cfff, 0x3ddbd9, 0xbe95ff],
            [0x161616, 0x161616],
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
            [0x586e75, 0x073642, 0x657b83, 0x819292],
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
            [0x4c4f69, 0x2c2f45, 0x6c6f85, 0x858a9e],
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
        name: "one-light",
        kind: Kind::Light,
        about: "One Light",
        palette: rgb_palette(
            0xfafafa,
            0xf0f0f0,
            0xdbdbdc,
            [0x383a42, 0x232324, 0x696c77, 0x909198],
            [0x4078f2, 0xa626a4, 0xc18401, 0x0184bc],
            [0x50a14f, 0xc18401, 0xe45649, 0x0184bc],
            [0xc18401, 0x0184bc, 0xa626a4],
            [0xfafafa, 0xfafafa],
        ),
    },
    Theme {
        name: "gruvbox-light",
        kind: Kind::Light,
        about: "Gruvbox light",
        palette: rgb_palette(
            0xfbf1c7,
            0xebdbb2,
            0xd5c4a1,
            [0x3c3836, 0x282828, 0x7c6f64, 0x928374],
            [0x076678, 0x8f3f71, 0xb57614, 0xaf3a03],
            [0x79740e, 0xb57614, 0x9d0006, 0x427b58],
            [0xb57614, 0x427b58, 0x8f3f71],
            [0xfbf1c7, 0xfbf1c7],
        ),
    },
    Theme {
        name: "rose-pine-dawn",
        kind: Kind::Light,
        about: "Rosé Pine Dawn, adjusted for contrast",
        palette: rgb_palette(
            0xfaf4ed,
            0xfffaf3,
            0xdfdad9,
            [0x464261, 0x464261, 0x797593, 0x908b9e],
            [0x907aa9, 0x56949f, 0xc77c15, 0xd2716c],
            [0x286983, 0xc77c15, 0xb4637a, 0x56949f],
            [0xc77c15, 0x56949f, 0x907aa9],
            [0xfaf4ed, 0xfaf4ed],
        ),
    },
    Theme {
        name: "ayu-light",
        kind: Kind::Light,
        about: "ayu light, accents darkened for contrast",
        palette: rgb_palette(
            0xf8f9fa,
            0xebeef0,
            0xdcdfe2,
            [0x5c6166, 0x020a12, 0x828e9f, 0x8f9094],
            [0xee6606, 0xa37acc, 0xbd8400, 0xea684f],
            [0x759c00, 0xbd8400, 0xef6363, 0x1999db],
            [0xbd8400, 0x3aa17f, 0xa37acc],
            [0xf8f9fa, 0xf8f9fa],
        ),
    },
    Theme {
        name: "dayfox",
        kind: Kind::Light,
        about: "Dayfox",
        palette: rgb_palette(
            0xf6f2ee,
            0xe4dcd4,
            0xaab0ad,
            [0x3d2b5a, 0x302b5d, 0x643f61, 0x837a72],
            [0x2848a9, 0x6e33ce, 0xac5402, 0x955f61],
            [0x396847, 0xac5402, 0xa5222f, 0x287980],
            [0xac5402, 0x287980, 0x6e33ce],
            [0xf6f2ee, 0xf6f2ee],
        ),
    },
    Theme {
        name: "iceberg-light",
        kind: Kind::Light,
        about: "Iceberg light, accents darkened for contrast",
        palette: rgb_palette(
            0xe8e9ec,
            0xdcdfe7,
            0x9fa7bd,
            [0x33374c, 0x262a3f, 0x69708d, 0x7984a3],
            [0x2d539e, 0x7759b4, 0xc17138, 0x3f83a6],
            [0x668e3d, 0xc17138, 0xcc517a, 0x3f83a6],
            [0xc17138, 0x3f83a6, 0x7759b4],
            [0xe8e9ec, 0xe8e9ec],
        ),
    },
    Theme {
        name: "flexoki-light",
        kind: Kind::Light,
        about: "Flexoki light",
        palette: rgb_palette(
            0xfffcf0,
            0xf2f0e5,
            0xcecdc3,
            [0x100f0f, 0x100f0f, 0x6f6e69, 0x959284],
            [0x205ea6, 0x5e409d, 0xad8301, 0xbc5215],
            [0x66800b, 0xad8301, 0xaf3029, 0x24837b],
            [0xad8301, 0x24837b, 0x5e409d],
            [0xfffcf0, 0xfffcf0],
        ),
    },
    Theme {
        name: "green-screen",
        kind: Kind::Dark,
        about: "green phosphor terminal: brighter means more urgent",
        palette: Palette {
            // Healthy rows stay the plain text green, so the paler, brighter
            // warnings and errors glow out of the screen.
            healthy: rgb(0x33dd55),
            ..rgb_palette(
                0x0a140a,
                0x0c1a0c,
                0x1e5c1e,
                [0x33dd55, 0x66ff88, 0x22aa44, 0x1a7a2a],
                [0x33ff66, 0x66ff88, 0x99ff99, 0xccffcc],
                [0x33dd55, 0x99ff99, 0xd8ffd8, 0x22aa44],
                [0xccffcc, 0x33ff66, 0x99ff99],
                [0x0a140a, 0x0a140a],
            )
        },
    },
    Theme {
        name: "amber-screen",
        kind: Kind::Dark,
        about: "amber phosphor terminal: brighter means more urgent",
        palette: Palette {
            // As green-screen: healthy rows in the plain amber, warnings and
            // errors paler and brighter.
            healthy: rgb(0xe8a000),
            ..rgb_palette(
                0x140c02,
                0x1a1004,
                0x5c3a0a,
                [0xe8a000, 0xffc040, 0xb07800, 0x825700],
                [0xffb000, 0xffc040, 0xffd080, 0xffe0b0],
                [0xe8a000, 0xffd080, 0xfff0d8, 0xb07800],
                [0xffe0b0, 0xffb000, 0xffd080],
                [0x140c02, 0x140c02],
            )
        },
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
            badge: Color::LightMagenta,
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
        about: "black and white; its one accent marks what is wrong",
        palette: Palette {
            bg: None,
            text: Color::Reset,
            bright: Color::White,
            muted: Color::Gray,
            dim: Color::DarkGray,
            accent: Color::Cyan,
            healthy: Color::Reset,
            key: Color::White,
            badge: Color::White,
            label: Color::Gray,
            mark: Color::Cyan,
            ok: Color::Gray,
            warn: Color::White,
            error: Color::Cyan,
            info: Color::Gray,
            highlight: Color::White,
            chart_cpu: Color::White,
            chart_mem: Color::Gray,
            on_light: Color::Black,
            on_dark: Color::Black,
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
    // A terminal theme's colors are ANSI names the page can't match to its own
    // light or dark look, so it keeps the page's colors (the caller adds the
    // skin's, as before themes).
    if kind == Kind::Terminal {
        return Vec::new();
    }
    let c = crate::config::css_color;
    let mut v = vec![("key", c(p.key)), ("label", c(p.label)), ("mark", c(p.mark))];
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
    fn borrowed_themes_are_credited() {
        let credits = include_str!("../THIRD_PARTY_THEMES.md");
        for t in THEMES
            .iter()
            .filter(|t| !["terminal", "high-contrast", "mono", "green-screen", "amber-screen"].contains(&t.name))
        {
            let row = credits.lines().find(|l| l.starts_with('|') && l.contains(&format!("`{}`", t.name)));
            let row = row.unwrap_or_else(|| panic!("{} is not credited in THIRD_PARTY_THEMES.md", t.name));
            assert!(row.contains("MIT") || row.contains("Apache-2.0"), "{} has no license in its row", t.name);
        }
    }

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
            for (role, c) in [
                ("muted", p.muted),
                ("dim", p.dim),
                ("accent", p.accent),
                ("ok", p.ok),
                ("warn", p.warn),
                ("error", p.error),
            ] {
                assert!(contrast(c, bg) >= 3.0, "{}: {role} {:.2}", t.name, contrast(c, bg));
            }
            // Text on colored backgrounds: the selected row, the current view
            // and search matches, and the footer's badges.
            for (role, fg, back) in [
                ("selection", p.on_light, p.accent),
                ("highlight", p.on_light, p.highlight),
                ("error badge", p.on_dark, p.error),
                ("key badge", p.on_dark, p.badge),
                ("info badge", p.on_dark, p.info),
            ] {
                assert!(contrast(fg, back) >= 3.0, "{}: {role} {:.2}", t.name, contrast(fg, back));
            }
            // Dim (completed rows, info findings) still reads as fainter than muted.
            assert!(contrast(p.dim, bg) <= contrast(p.muted, bg), "{}: dim is not fainter than muted", t.name);
            assert_eq!(t.kind == Kind::Light, luminance(bg) > 0.5, "{}: kind", t.name);
        }
    }
}
