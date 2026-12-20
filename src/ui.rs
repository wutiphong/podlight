//! Rendering. Layout: header (info, key hints, logo), optional
//! prompt, main view, and a footer with breadcrumbs and flash messages.

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    symbols::Marker,
    text::{Line, Span},
    widgets::{Axis, Block, BorderType, Borders, Cell, Chart, Clear, Dataset, GraphType, Paragraph, Row, Table, Wrap},
};

use crate::{
    app::{
        App, DetailsPane, Level, MetricsView, Mode, OverviewView, Source, TableView, TextKind, TextView, View,
        restartable, scalable,
    },
    cost::CostReport,
    doctor::{self, Report, Severity},
    k8s::has_pod_selector,
    metrics::{MetricKey, Metrics, fmt_cpu, fmt_mem, pct},
};

// Colors come from the theme (config `theme:`, `:theme`) with the skin over it.
fn pal() -> crate::theme::Palette {
    crate::theme::current()
}
fn accent() -> Color {
    pal().accent
}
fn key_color() -> Color {
    pal().key
}
fn label_color() -> Color {
    pal().label
}
/// Rows marked for a bulk action.
fn mark() -> Color {
    pal().mark
}

/// Clears a popup's area to the theme's background (`Clear` alone would
/// leave the terminal's under a theme that paints its own).
fn clear(f: &mut Frame, r: Rect) {
    f.render_widget(Clear, r);
    let p = pal();
    if let Some(bg) = p.bg {
        f.render_widget(Block::new().style(Style::new().bg(bg).fg(p.text)), r);
    }
}

const LOGO_LETTERS: [[&str; 6]; 8] = [
    [" ____  ", "|  _ \\ ", "| |_) |", "|  __/ ", "|_|    ", "       "],
    ["       ", "  ___  ", " / _ \\ ", "| (_) |", " \\___/ ", "       "],
    ["     _ ", "  __| |", " / _` |", "| (_| |", " \\__,_|", "       "],
    [" _ ", "| |", "| |", "| |", "|_|", "   "],
    [" _ ", "(_)", "| |", "| |", "|_|", "   "],
    ["       ", "  __ _ ", " / _` |", "| (_| |", " \\__, |", " |___/ "],
    [" _     ", "| |__  ", "| '_ \\ ", "| | | |", "|_| |_|", "       "],
    [" _   ", "| |_ ", "| __|", "| |_ ", " \\__|", "     "],
];

/// Narrower than this, the details pane is not shown.
const DETAILS_MIN_WIDTH: u16 = 120;

pub fn draw(f: &mut Frame, app: &mut App) {
    app.details_visible = false;
    app.details_area = None;
    app.palette_area = None;
    // A theme with its own background paints the whole screen first; text
    // drawn without a color then takes the theme's.
    let p = pal();
    if let Some(bg) = p.bg {
        f.render_widget(Block::new().style(Style::new().bg(bg).fg(p.text)), f.area());
    }
    let prompt = matches!(app.mode, Mode::Command(_) | Mode::Filter | Mode::Input { .. } | Mode::Jq { .. });
    let [header, prompt_area, main, footer] = Layout::vertical([
        Constraint::Length(8),
        Constraint::Length(if prompt { 3 } else { 0 }),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(f.area());

    draw_header(f, app, header);
    if prompt {
        draw_prompt(f, app, prompt_area);
    }

    // Help is an overlay; draw the view underneath it.
    let base = app.views.iter().rposition(|v| !matches!(v, View::Help));
    if let Some(i) = base {
        match &mut app.views[i] {
            View::Table(t) if t.cost.is_some() && matches!(t.source, Source::Cost { .. }) => {
                let [top, rest] = Layout::vertical([Constraint::Length(4), Constraint::Fill(1)]).areas(main);
                let by_ns = matches!(t.source, Source::Cost { by_namespace: true, .. });
                draw_cost_summary(f, t.cost.as_ref().unwrap(), by_ns, top);
                draw_table(f, t, rest);
            }
            View::Table(t) if t.timeline.is_some() && matches!(t.source, Source::Timeline(_)) => {
                let lines = t.timeline.as_ref().map(|r| r.notes.clone()).unwrap_or_default();
                let h = (wrapped(&lines, main.width.saturating_sub(2)) + 2).min(main.height / 2);
                let [top, rest] = Layout::vertical([Constraint::Length(h), Constraint::Fill(1)]).areas(main);
                draw_notes(f, " How far back ", &lines, top);
                draw_table(f, t, rest);
            }
            View::Table(t) if t.deprecations.is_some() && matches!(t.source, Source::Deprecations { .. }) => {
                let lines = t.deprecations.as_ref().map(|r| r.summary()).unwrap_or_default();
                let h = (lines.len() as u16 + 2).min(main.height / 2);
                let [top, rest] = Layout::vertical([Constraint::Length(h), Constraint::Fill(1)]).areas(main);
                draw_deprecations_summary(f, &lines, top);
                draw_table(f, t, rest);
            }
            View::Table(t)
                if matches!(t.source, Source::Rightsize { .. })
                    && t.rightsize.as_ref().is_some_and(|l| l.report.is_some()) =>
            {
                let lines =
                    t.rightsize.as_ref().and_then(|l| l.report.as_ref()).map(|r| r.summary()).unwrap_or_default();
                let h = (lines.len() as u16 + 2).min(main.height / 2);
                let [top, rest] = Layout::vertical([Constraint::Length(h), Constraint::Fill(1)]).areas(main);
                draw_notes(f, " Usage ", &lines, top);
                draw_table(f, t, rest);
            }
            View::Table(t) => match &t.report {
                Some(r) if matches!(t.source, Source::Doctor { .. }) => {
                    let h = doctor_summary_height(r).min(main.height / 2);
                    let [top, rest] = Layout::vertical([Constraint::Length(h), Constraint::Fill(1)]).areas(main);
                    draw_doctor_summary(f, r, t.min_level, top);
                    draw_table(f, t, rest);
                }
                // The theme list with a sample screen in the theme being previewed.
                _ if matches!(t.source, Source::Themes) && main.width >= 100 => {
                    let w = (main.width / 2).clamp(60, 76);
                    let [left, right] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(w)]).areas(main);
                    draw_table(f, t, left);
                    draw_theme_preview(f, right);
                }
                _ if app.show_details && main.width >= DETAILS_MIN_WIDTH && matches!(t.source, Source::List(_)) => {
                    app.details_visible = true;
                    let w = (main.width * 2 / 5).clamp(44, 72);
                    let [left, right] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(w)]).areas(main);
                    draw_table(f, t, left);
                    app.details_area = Some(right);
                    draw_details(f, app.details.as_mut(), &app.metrics, app.last_report.as_ref(), right);
                }
                _ => draw_table(f, t, main),
            },
            View::Text(t) => draw_text(f, t, main),
            View::Metrics(m) => draw_metrics(f, &app.metrics, m, main),
            View::Overview(o) => draw_overview(f, &app.metrics, &app.kube.context, o, main),
            View::Pulses(p) => draw_pulses(f, &app.metrics, p, main),
            View::Help => {}
        }
    }
    draw_footer(f, app, footer);

    if matches!(app.views.last(), Some(View::Help)) {
        draw_help(f, main, &mut app.help_scroll);
    }
    if let Mode::Confirm { message, .. } = &app.mode {
        draw_confirm(f, message);
    }
    if let Mode::Palette { query, selected } = &app.mode {
        app.palette_area = draw_palette(f, app, query, *selected, main);
    }
    if let Mode::Resources(form) = &app.mode {
        draw_resources(f, form);
    }
    if let Mode::Columns(p) = &app.mode {
        draw_column_picker(f, p);
    }
    if let Mode::Command(input) = &app.mode {
        draw_completions(f, app, input, prompt_area, main);
    }
}

/// The candidates for the word being typed at the `:` prompt, in a box just
/// under it, over the view; the highlighted one is what `tab` filled in.
fn draw_completions(f: &mut Frame, app: &App, input: &str, prompt: Rect, main: Rect) {
    let (_, list) = app.shown_completions(input);
    let rows = list.len().min(crate::app::MAX_COMPLETIONS).min(main.height.saturating_sub(2) as usize);
    if rows == 0 {
        return;
    }
    let selected = app.completion_index(input).min(list.len() - 1);
    // The rows shown keep the highlighted one in view.
    let first = selected.saturating_sub(rows - 1);
    let text_w = list.iter().map(|c| c.text.chars().count()).max().unwrap_or(0).min(40);
    let note_w = list.iter().map(|c| c.note.chars().count()).max().unwrap_or(0).min(40);
    let width = ((text_w + note_w + 5) as u16).min(main.width).max(20.min(main.width));
    let x = prompt.x + 3.min(prompt.width.saturating_sub(width));
    let area = Rect { x, y: main.y, width, height: rows as u16 + 2 };
    let lines: Vec<Line> = list
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, c)| {
            let style = if i == selected { Style::new().bg(pal().highlight).fg(pal().on_light) } else { Style::new() };
            Line::from(vec![
                Span::styled(format!(" {:<text_w$} ", c.text), style.bold()),
                Span::styled(format!("{} ", c.note), if i == selected { style } else { Style::new().fg(pal().muted) }),
            ])
        })
        .collect();
    let more = if list.len() > rows { format!(" {} of {} · tab ", selected + 1, list.len()) } else { " tab ".into() };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(pal().dim))
        .title_bottom(Line::styled(more, Style::new().fg(pal().muted)).right_aligned());
    clear(f, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// The column picker: one line per column, a checkbox, the cursor reversed.
fn draw_column_picker(f: &mut Frame, p: &crate::app::ColPicker) {
    let width = p.items.iter().map(|i| i.0.chars().count()).max().unwrap_or(0).max(20) as u16 + 16;
    let height = (p.items.len() as u16 + 4).min(f.area().height);
    let r = centered(f.area(), width.max(44), height);
    clear(f, r);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(pal().accent))
        .title(Line::from(format!(" Columns: {} ", p.key)).alignment(Alignment::Center).bold())
        .title_bottom(
            Line::from(" space show/hide · J/K move · enter save · r reset · esc cancel ")
                .alignment(Alignment::Center)
                .fg(pal().dim),
        );
    let inner = block.inner(r);
    f.render_widget(block, r);
    let rows = inner.height as usize;
    let first = p.cursor.saturating_sub(rows.saturating_sub(1));
    let lines: Vec<Line> = p
        .items
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, (name, shown, wide))| {
            let mark = if *shown { "[x]" } else { "[ ]" };
            let tag = if *wide { "  wide" } else { "" };
            let mut style = if *shown { Style::new() } else { Style::new().fg(pal().muted) };
            if i == p.cursor {
                style = style.reversed();
            }
            Line::from(vec![
                Span::styled(format!(" {mark} {name}"), style),
                Span::styled(tag, Style::new().fg(pal().dim)),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

/// The CPU/memory form: a grid of containers × request/limit, with the
/// focused field reversed, changed values in the accent colour and wrong ones red.
fn draw_resources(f: &mut Frame, form: &crate::app::ResForm) {
    const W: usize = 13;
    let name_w = form.rows.iter().map(|r| r.name.chars().count()).max().unwrap_or(0).clamp(9, 24);
    let width = (name_w + 2 + 4 * (W + 1) + 4) as u16;
    let height = form.rows.len() as u16 + 11 + 2 * form.whole.is_some() as u16 + 2 * form.managed.is_some() as u16;
    let r = centered(f.area(), width.max(84), height);
    clear(f, r);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(format!(" CPU and memory: {} ", form.target)).alignment(Alignment::Center).bold());

    let pad = |s: &str, w: usize| format!("{s:<w$}");
    let mut lines: Vec<Line> = Vec::new();
    if let Some(m) = &form.managed {
        // Two rows: who manages it, then what becomes of the change.
        let (who, then) = m.split_once(": ").unwrap_or((m, ""));
        let style = Style::new().fg(pal().warn);
        lines.push(Line::styled(who.to_string(), style));
        lines.push(Line::styled(format!("  {then}"), style));
    }
    if let Some(w) = &form.whole {
        let style = Style::new().fg(pal().warn);
        lines.push(Line::styled(format!("The whole pod sets {w} (request/limit)."), style));
        lines.push(Line::styled("Its requests replace these, its limits cap them all; change it in YAML (e).", style));
    }
    lines.push(Line::from(vec![
        Span::styled(pad("CONTAINER", name_w + 2), Style::new().fg(label_color()).bold()),
        Span::styled(pad("CPU REQUEST", W + 1), Style::new().fg(label_color()).bold()),
        Span::styled(pad("CPU LIMIT", W + 1), Style::new().fg(label_color()).bold()),
        Span::styled(pad("MEM REQUEST", W + 1), Style::new().fg(label_color()).bold()),
        Span::styled(pad("MEM LIMIT", W), Style::new().fg(label_color()).bold()),
    ]));
    for (i, row) in form.rows.iter().enumerate() {
        let orig = form.orig.get(i);
        let mut spans = vec![Span::raw(pad(&row.name.chars().take(name_w).collect::<String>(), name_w + 2))];
        for (c, v) in row.fields().into_iter().enumerate() {
            let focused = i == form.row && c == form.col;
            let changed = orig.is_some_and(|o| o.fields()[c].trim() != v.trim());
            let bad = !v.is_empty() && crate::containers::quantity(v).is_none();
            let text = if v.is_empty() && !focused { "-".to_string() } else { v.clone() };
            let text = if focused && !form.fresh { format!("{text}▏") } else { text };
            let mut style = if v.is_empty() { Style::new().dim() } else { Style::new() };
            if changed {
                style = style.fg(accent()).bold();
            }
            if bad {
                style = style.fg(pal().error).bold();
            }
            if focused {
                style = style.reversed();
            }
            spans.push(Span::styled(pad(&format!(" {text}"), W), style));
            spans.push(Span::raw(" "));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::raw(""));
    let problems = form.problems();
    let (status, color) = match problems.first() {
        Some(p) => (p.clone(), pal().error),
        None => match form.changed() {
            0 => ("No changes yet".to_string(), pal().dim),
            n => (format!("{n} value{} changed", if n == 1 { "" } else { "s" }), accent()),
        },
    };
    lines.push(Line::styled(status, Style::new().fg(color)));
    let applies = if form.kind == "Pod" {
        "A pod is resized in place, without a restart where the runtime allows it."
    } else {
        "The pods are replaced with the new values, as a rolling update."
    };
    lines.push(Line::styled(applies, Style::new().dim()));
    lines.push(Line::styled(
        "CPU: 100m = 0.1 core, 1 = one core.  Memory: 128Mi, 1Gi.  Empty (-) = not set.",
        Style::new().dim(),
    ));
    lines.push(Line::raw(""));
    let key = |k: &str, what: &str| {
        vec![Span::styled(format!("<{k}>"), Style::new().fg(key_color()).bold()), Span::raw(format!(" {what}  "))]
    };
    lines.push(Line::from(
        [key("←↑↓→ tab", "move"), key("type", "value"), key("+ -", "step"), key("=", "limit = request")].concat(),
    ));
    lines.push(Line::from(
        [key("del", "unset"), key("ctrl-r", "reset"), key("enter", "apply"), key("esc", "cancel")].concat(),
    ));
    f.render_widget(Paragraph::new(lines).block(block.padding(ratatui::widgets::Padding::horizontal(1))), r);
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    // Key hints come in columns of up to 8 rows, HINT_W wide. On a narrow
    // terminal the logo goes first, then whole columns (ctrl-p and ? list
    // everything), rather than squeezing the columns into each other.
    const HINT_W: u16 = 24;
    let hints_list: Vec<(String, String)> = key_hints(app).into_iter().map(|(k, d)| (k.into(), d.into())).collect();
    let mut cols = hints_list.chunks(8).map(<[_]>::to_vec).collect::<Vec<_>>();
    // In lists, the namespaces on 1-9 get a column of their own, second.
    if matches!(app.views.last(), Some(View::Table(t)) if matches!(t.source, Source::List(_) | Source::Workloads { .. } | Source::Xray { name: None, .. }))
    {
        let favs: Vec<(String, String)> =
            app.favorite_keys().into_iter().take(8).map(|(c, ns)| (c.to_string(), ns)).collect();
        if !favs.is_empty() {
            cols.insert(1.min(cols.len()), favs);
        }
    }
    let need = cols.len() as u16 * HINT_W;
    let logo_w = LOGO_LETTERS.iter().map(|l| l[0].len() as u16).sum::<u16>() + 1;
    let logo_w = if area.width >= 42 + need + logo_w { logo_w } else { 0 };
    let [info, hints, logo] =
        Layout::horizontal([Constraint::Length(42), Constraint::Fill(1), Constraint::Length(logo_w)]).areas(area);

    let ns = app.namespace.as_deref().unwrap_or("all");
    let kv = |k: &str, v: &str| {
        Line::from(vec![
            Span::styled(format!(" {k:<12}"), Style::new().fg(label_color()).bold()),
            Span::raw(v.to_string()),
        ])
    };
    let lines = vec![
        kv("Context:", &app.kube.context),
        kv("Cluster:", &app.kube.cluster),
        kv("User:", &app.kube.user),
        kv("Namespace:", ns),
        kv("K8s Rev:", &app.server_version),
        // Turned off later in the config file: no longer shown.
        Line::from(match app.update_shown() {
            // `v0.1.0-alpha.14 → alpha.15`; when the core differs, only the new one fits.
            Some(u) => {
                let short = short_update(&u.version);
                let label = Span::styled(format!(" {:<12}", "Podlight:"), Style::new().fg(label_color()).bold());
                let new = Style::new().fg(pal().warn).bold();
                if short.len() < u.version.len() {
                    vec![
                        label,
                        Span::raw(concat!("v", env!("CARGO_PKG_VERSION"))),
                        Span::styled(format!(" → {short}"), new),
                    ]
                } else {
                    vec![label, Span::styled(format!("{} is out", u.version), new)]
                }
            }
            None => kv("Podlight:", concat!("v", env!("CARGO_PKG_VERSION"))).spans,
        }),
        gauge_line("CPU:", &app.metrics, |u| u.cpu),
        gauge_line("MEM:", &app.metrics, |u| u.mem),
    ];
    f.render_widget(Paragraph::new(lines), info);

    let fit = (hints.width / HINT_W) as usize;
    let col_areas = Layout::horizontal(cols.iter().take(fit).map(|_| Constraint::Length(HINT_W))).split(hints);
    for (chunk, a) in cols.iter().zip(col_areas.iter()) {
        let lines = chunk
            .iter()
            .map(|(k, d)| {
                // A long namespace is cut to the column.
                let d: String = d.chars().take((HINT_W as usize).saturating_sub(k.len() + 4)).collect();
                Line::from(vec![
                    Span::styled(format!("<{k}>"), Style::new().fg(key_color()).bold()),
                    Span::raw(format!(" {d}")),
                ])
            })
            .collect::<Vec<_>>();
        f.render_widget(Paragraph::new(lines), *a);
    }

    let logo_lines = (0..6)
        .map(|row| {
            let s: String = LOGO_LETTERS.iter().map(|l| l[row]).collect();
            Line::styled(s, Style::new().fg(pal().highlight).bold())
        })
        .collect::<Vec<_>>();
    if logo.width > 0 {
        f.render_widget(Paragraph::new(logo_lines), logo);
    }
}

fn key_hints(app: &App) -> Vec<(&'static str, &'static str)> {
    let mut h = vec![("ctrl-p", "actions"), (":", "command"), ("/", "filter"), ("?", "help")];
    match app.views.last() {
        Some(View::Table(t)) => match &t.source {
            Source::List(q) => {
                let kind = q.resource.kind.as_str();
                let enter = if kind == "NetworkPolicy" { "pods it selects" } else { "view" };
                h.extend([("enter", enter), ("d", "describe"), ("y", "yaml"), ("e", "edit")]);
                if kind == "Pod" {
                    h.extend([("l", "logs"), ("p", "logs-prev"), ("a", "all-containers"), ("s", "shell")]);
                    h.extend([("T", "attach"), ("D", "debug")]);
                } else if has_pod_selector(kind) {
                    h.push(("l", "logs"));
                }
                if scalable(kind) {
                    h.push(("s", "scale"));
                }
                if crate::containers::editable(kind) {
                    h.extend([("I", "image"), ("R", "resources"), ("V", "vuln scan")]);
                }
                if restartable(kind) {
                    h.push(("r", "restart"));
                }
                if matches!(kind, "Deployment" | "ReplicaSet") {
                    h.push(("u", "rollback"));
                }
                if crate::revdiff::Kind::of(kind).is_some() {
                    h.push(("=", "diff"));
                }
                if crate::why::Kind::of_resource(&q.resource.group, kind).is_some() {
                    h.push(("!", "why"));
                }
                match kind {
                    "Node" => h.extend([("s", "node shell"), ("c", "cordon"), ("u", "uncordon"), ("n", "drain")]),
                    "CronJob" => h.extend([("t", "trigger"), ("s", "suspend/resume")]),
                    "Secret" if q.resource.group.is_empty() => h.extend([("x", "decode"), ("v", "edit data")]),
                    "ConfigMap" if q.resource.group.is_empty() => h.push(("v", "edit data")),
                    _ => {}
                }
                if crate::relations::xrayable(kind) {
                    h.push(("X", "xray"));
                }
                if crate::relations::has_users(kind) {
                    h.push(("U", "used by"));
                }
                h.extend([("o", "owner"), ("E", "events"), ("Y", "copy"), ("space", "mark"), ("i", "details")]);
                if kind == "Pod" || kind == "Service" {
                    h.push(("F", "port-fwd"));
                }
                if kind == "Pod" || kind == "Node" {
                    h.extend([("m", "metrics"), ("C", "sort cpu"), ("M", "sort mem")]);
                }
                h.extend([("ctrl-d", "delete"), ("0", "all ns"), ("w", "wide")]);
                h.extend([("N", "sort name"), ("A", "sort age"), ("</>", "sort column"), ("esc", "back")]);
            }
            Source::Xray { .. } => {
                h.extend([("→/←", "open/close"), ("enter", "open/close"), ("*", "open all below")]);
                h.extend([("ctrl-z", "problems only"), ("d", "describe"), ("y", "yaml"), ("l", "logs")]);
                h.extend([("s", "shell/scale"), ("ctrl-d", "delete"), ("ctrl-s", "save tree"), ("esc", "back")]);
            }
            Source::Containers { .. } => {
                h.extend([("enter/l", "logs"), ("p", "logs-prev"), ("a", "all-containers"), ("s", "shell")]);
                h.extend([("T", "attach"), ("D", "debug")]);
                h.push(("F", "port-fwd"));
                h.extend([("d", "describe pod"), ("y", "pod yaml"), ("esc", "back")]);
            }
            Source::Contexts => h.extend([
                ("enter", "switch"),
                ("R", "rename"),
                ("ctrl-d", "delete"),
                ("D", "kubectl default"),
                ("a", "add file"),
                ("esc", "back"),
            ]),
            Source::History(_) => {
                h.extend([("t", "all/read/write/command"), ("enter", "details"), ("/", "filter"), ("esc", "back")])
            }
            Source::Mcp => h.extend([
                ("enter", "call in full"),
                ("t", "tools"),
                ("i", "connect"),
                ("c", "copy add-command"),
                ("esc", "back"),
            ]),
            Source::Themes => h.extend([("j/k", "preview"), ("enter", "use and save"), ("esc", "back")]),
            Source::McpTools => h.extend([
                ("enter", "on/off"),
                ("r", "read-only"),
                ("W", "writes off/on"),
                ("a", "all on"),
                ("esc", "back"),
            ]),
            Source::PortForwards => {
                h.extend([("enter", "open in browser"), ("b", "benchmark"), ("ctrl-d", "stop"), ("esc", "back")])
            }
            Source::Helm { .. } => {
                h.extend([("enter", "history"), ("v", "values"), ("m", "manifest"), ("r", "rollback")]);
                h.extend([("e", "edit values"), ("U", "upgrade"), ("i", "install")]);
                h.extend([("ctrl-d", "uninstall"), ("ctrl-r", "refresh"), ("esc", "back")]);
            }
            Source::Charts { .. } => {
                h.extend([("enter", "install"), ("v", "values"), ("ctrl-r", "refresh"), ("esc", "back")])
            }
            Source::Repos => {
                h.extend([("a", "add"), ("u", "update"), ("ctrl-d", "remove"), ("ctrl-r", "refresh"), ("esc", "back")])
            }
            Source::HelmVersions { .. } => h.extend([("enter", "upgrade to"), ("esc", "back")]),
            Source::Workloads { .. } => {
                h.extend([("enter", "pods/yaml"), ("l", "logs"), ("d", "describe"), ("y", "yaml"), ("r", "restart")]);
                h.extend([("s", "scale/suspend"), ("t", "run cronjob"), ("X", "xray"), ("ctrl-d", "delete")]);
                h.extend([("esc", "back")]);
            }
            Source::Gitops { .. } => {
                h.extend([
                    ("enter", "managed"),
                    ("!", "why"),
                    ("s", "sync"),
                    ("r", "refresh"),
                    ("z", "suspend/resume"),
                ]);
                h.extend([("d", "describe"), ("y", "yaml"), ("esc", "back")]);
            }
            Source::Timeline(_) => {
                h.extend([("c", "changes only"), ("W", "warnings only"), ("enter/d", "describe"), ("=", "diff")]);
                h.extend([("y", "yaml"), ("!", "why"), ("ctrl-r", "read again"), ("esc", "back")]);
            }
            Source::GitopsManaged { .. } => {
                h.extend([("enter", "pods/yaml"), ("d", "describe"), ("y", "yaml"), ("!", "why"), ("esc", "back")])
            }
            Source::Deprecations { .. } => {
                h.extend([("enter", "release/yaml"), ("d", "describe"), ("ctrl-r", "check again"), ("esc", "back")])
            }
            Source::Rightsize { .. } => {
                h.extend([("enter/R", "resize"), ("d", "describe"), ("y", "yaml"), ("ctrl-r", "read again")]);
                h.extend([("esc", "back")]);
            }
            Source::UsedBy { .. } => {
                h.extend([("enter", "containers"), ("l", "logs"), ("d", "describe"), ("esc", "back")])
            }
            Source::Rbac(_) => h.extend([("enter", "follow"), ("esc", "back")]),
            Source::Dir(_) if t.selected().is_some_and(|r| r.cells.get(1).is_some_and(|c| c == "kustomize")) => {
                h.extend([("enter", "open"), ("y", "build"), ("d", "diff -k"), ("a", "apply -k"), ("esc", "back")])
            }
            Source::Dir(_) => {
                h.extend([("enter", "open"), ("a", "apply"), ("d", "diff"), ("e", "edit"), ("esc", "back")])
            }
            Source::Events(_) => h.extend([("enter", "go to object"), ("W", "warnings only"), ("esc", "back")]),
            Source::HelmHistory { .. } => {
                h.extend([("enter/v", "values"), ("m", "manifest"), ("=", "diff"), ("space", "mark")]);
                h.extend([("r", "rollback to"), ("esc", "back")]);
            }
            Source::Cost { .. } => {
                h.extend([("enter", "open"), ("b", "group by"), ("C", "sort cost"), ("M", "sort idle")]);
                h.extend([("ctrl-r", "refresh"), ("esc", "back")]);
            }
            Source::Doctor { .. } => h.extend([
                ("enter/d", "describe"),
                ("y", "yaml"),
                ("!", "why"),
                ("v", "level"),
                ("W", "weighting"),
                ("ctrl-r", "rescan"),
                ("esc", "back"),
            ]),
        },
        Some(View::Text(t)) => {
            h.extend([("j/k", "scroll"), ("g/G", "top/bottom")]);
            h.extend(if t.kind == TextKind::Logs { [("/", "filter lines")] } else { [("n/N", "next/prev")] });
            h.extend([("w", "wrap"), ("ctrl-s", "save"), ("esc", "back")]);
            if t.kind == TextKind::Diff {
                h.push(("u", "rollback"));
            }
            if t.kind == TextKind::Why {
                h.push(("ctrl-r", "check again"));
            }
            if t.kind == TextKind::Drain {
                h.extend([("enter", "drain"), ("ctrl-r", "check again")]);
            }
            if t.kind == TextKind::NetPol {
                h.push(("ctrl-r", "work out again"));
            }
            if t.kind == TextKind::Logs {
                h.extend([("f", "follow"), ("t", "timestamps"), ("0-5", "tail/1m/5m/15m/30m/1h")]);
                h.extend([("J", "json"), ("|", "jq")]);
            }
        }
        Some(View::Metrics(_)) => h.push(("esc", "back")),
        Some(View::Pulses(_)) => h.extend([("arrows", "select"), ("enter", "open faults"), ("esc", "back")]),
        Some(View::Overview(_)) => {
            h.extend([("enter/d", "describe"), ("y", "yaml"), ("D", "doctor report"), ("$", "cost report")]);
            h.extend([(":pods", "pods"), ("ctrl-r", "rescan")]);
        }
        _ => h.push(("esc", "close")),
    }
    h.push(("ctrl-c", "quit"));
    h
}

fn draw_prompt(f: &mut Frame, app: &App, area: Rect) {
    let (icon, text, hint) = match &app.mode {
        Mode::Command(s) => (":".to_string(), s.clone(), app.command_suggestion(s).map(|c| c[s.len()..].to_string())),
        Mode::Input { prompt, buf, .. } => (format!("{prompt}:"), buf.clone(), None),
        Mode::Jq { buf, .. } => ("jq>".to_string(), buf.clone(), None),
        _ => {
            let s = match app.views.last() {
                Some(View::Table(t)) => t.filter.clone(),
                Some(View::Text(t)) => t.search.clone(),
                _ => String::new(),
            };
            ("/".to_string(), s, None)
        }
    };
    let prefix = format!(" {icon} ");
    let line = Line::from(vec![
        Span::styled(prefix.clone(), Style::new().fg(accent()).bold()),
        Span::raw(text.clone()),
        Span::styled(hint.unwrap_or_default(), Style::new().fg(pal().dim)),
    ]);
    let block = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(accent()));
    f.render_widget(Paragraph::new(line).block(block), area);
    let col = 1 + prefix.chars().count() + text.chars().count();
    f.set_cursor_position((area.x + col as u16, area.y + 1));
}

fn status_color(cols: &[usize], t: &TableView, row: &crate::k8s::Row) -> Color {
    let col =
        |name: &str| cols.iter().copied().find(|&i| t.data.columns[i].name == name).and_then(|i| row.cells.get(i));
    if let Some(level) = col("LEVEL").and_then(|l| Severity::from_label(l)) {
        return severity_color(level);
    }
    if col("TYPE").is_some_and(|t| t == "Warning") {
        return pal().warn;
    }
    match col("WHAT").map(String::as_str) {
        Some("change") => return accent(),
        Some("warning") => return pal().error,
        Some("info") => return pal().muted,
        _ => {}
    }
    // Argo CD and Flux objects, and what they manage.
    if let (Some(sync), Some(health)) = (col("SYNC"), col("HEALTH")) {
        // What one manages may have a message while healthy.
        let message = col("TOOL").is_some() && col("MESSAGE").is_some_and(|m| !m.is_empty());
        return match health.as_str() {
            "Degraded" | "Missing" => pal().error,
            "Progressing" => pal().warn,
            _ if message => pal().error,
            _ if sync == "OutOfSync" || health == "Unknown" => pal().warn,
            _ => pal().healthy,
        };
    }
    let status = col("STATUS").or_else(|| col("STATE")).map(String::as_str).unwrap_or("");
    let (bad, pending) = (crate::app::BAD_STATUS, crate::app::PENDING_STATUS);
    if bad.iter().any(|b| status.contains(b)) {
        return pal().error;
    }
    if pending.iter().any(|p| status.contains(p)) {
        return pal().warn;
    }
    if ["Completed", "Succeeded", "Terminated"].contains(&status) {
        return pal().dim;
    }
    // A running pod with unready containers.
    if let Some((a, b)) = col("READY").and_then(|r| r.split_once('/'))
        && a != b
        && status == "Running"
    {
        return pal().warn;
    }
    if col("READY").is_some_and(|r| r == "false") {
        return pal().warn;
    }
    pal().healthy
}

fn draw_table(f: &mut Frame, t: &mut TableView, area: Rect) {
    t.hit = None;
    let vis = t.visible();
    let cols = t.visible_columns();
    let mut title = vec![
        Span::styled(format!(" {}", t.title()), Style::new().fg(accent()).bold()),
        Span::styled(format!("[{}] ", vis.len()), Style::new().fg(pal().bright).bold()),
    ];
    if let Some(how) = t.refresh_label() {
        let color = match t.live {
            crate::app::Live::Watching => pal().healthy,
            crate::app::Live::Reconnecting => pal().warn,
            crate::app::Live::Poll => pal().muted,
        };
        title.push(Span::styled(format!("{how} "), Style::new().fg(color)));
    }
    if !t.filter.is_empty() {
        title.push(Span::styled(format!("</{}> ", t.filter), Style::new().fg(label_color())));
    }
    if t.faults {
        title.push(Span::styled("<faults> ", Style::new().fg(pal().error).bold()));
    }
    if !t.marked.is_empty() {
        title.push(Span::styled(format!("({} marked) ", t.marked.len()), Style::new().fg(mark()).bold()));
    }
    if let Some((k, desc)) = &t.sort {
        let k = k.column().to_lowercase();
        title.push(Span::styled(format!("↕{k}{} ", if *desc { "↓" } else { "↑" }), Style::new().fg(pal().muted)));
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(title).alignment(Alignment::Center));

    if let Some(err) = &t.error {
        let p = Paragraph::new(format!("Error: {err}"))
            .style(Style::new().fg(pal().error))
            .wrap(Wrap { trim: true })
            .block(block);
        return f.render_widget(p, area);
    }
    if !t.loaded {
        return f.render_widget(Paragraph::new(" Loading...").fg(pal().dim).block(block), area);
    }

    // The sorted column's header carries an arrow.
    let sorted = t.sort.as_ref().map(|(k, desc)| (k.column(), *desc));
    let mut widths: Vec<usize> = cols
        .iter()
        .map(|&i| {
            let name = &t.data.columns[i].name;
            name.chars().count() + usize::from(sorted.is_some_and(|(c, _)| c == name))
        })
        .collect();
    for &r in vis.iter() {
        for (w, &c) in widths.iter_mut().zip(&cols) {
            let len = t.data.rows[r].cells.get(c).map_or(0, |s| s.chars().count());
            *w = (*w).max(len.min(60));
        }
    }
    // Inside the borders, with two spaces between columns.
    let room = (area.width as usize).saturating_sub(2).saturating_sub(2 * widths.len().saturating_sub(1));
    fit_widths(&mut widths, room);
    let header = Row::new(cols.iter().map(|&i| {
        let name = &t.data.columns[i].name;
        match sorted {
            Some((c, desc)) if c == name => Cell::from(format!("{name}{}", if desc { "↓" } else { "↑" })),
            _ => Cell::from(name.clone()),
        }
    }))
    .style(Style::new().fg(pal().bright).bold());
    let xray = t.xray.as_deref();
    let rows = vis.iter().map(|&r| {
        let row = &t.data.rows[r];
        if let Some(line) = xray.and_then(|x| x.lines.get(r)) {
            return xray_row(line);
        }
        let marked = t.marked.contains(&(row.namespace.clone(), row.name.clone()));
        let style = if marked {
            Style::new().fg(mark()).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(status_color(&cols, t, row))
        };
        Row::new(cols.iter().map(|&c| Cell::from(row.cells.get(c).cloned().unwrap_or_default()))).style(style)
    });
    let inner = block.inner(area);
    let table = Table::new(rows, widths.iter().map(|&w| Constraint::Length(w as u16)))
        .header(header)
        .column_spacing(2)
        .block(block)
        .row_highlight_style(Style::new().bg(accent()).fg(pal().on_light).add_modifier(Modifier::BOLD));
    f.render_stateful_widget(table, area, &mut t.state);
    let names = cols.iter().map(|&i| t.data.columns[i].name.clone()).collect();
    let widths: Vec<u16> = widths.iter().map(|&w| w as u16).collect();
    t.hit = Some(crate::app::TableHit::new(inner, t.state.offset(), names, &widths));
}

/// A line of the xray tree: the branches dim, the health mark and status in
/// the node's color.
fn xray_row(l: &crate::app::XLine) -> Row<'static> {
    use crate::xray::Health;
    let color = match l.health {
        Health::Ok => pal().healthy,
        Health::Warn => pal().warn,
        Health::Error => pal().error,
        Health::Muted => pal().muted,
    };
    let tree = Line::from(vec![
        Span::styled(l.prefix.clone(), Style::new().fg(pal().dim)),
        Span::styled("● ", Style::new().fg(color)),
        Span::styled(l.label.clone(), Style::new().fg(pal().bright)),
    ]);
    let status = Style::new().fg(if l.health.is_problem() { color } else { pal().muted });
    Row::new([Cell::from(tree), Cell::from(Span::styled(l.status.clone(), status))])
}

/// Narrow the widest columns first until they fit in `room`, so a long
/// TARGET or DETAIL gives way before a short TIME or STATUS is cut (ratatui
/// would squeeze every column). No column goes below `MIN_COL`.
fn fit_widths(widths: &mut [usize], room: usize) {
    const MIN_COL: usize = 6;
    let mut total: usize = widths.iter().sum();
    while total > room {
        let Some(widest) = widths.iter_mut().max_by_key(|w| **w) else { return };
        if *widest <= MIN_COL {
            return;
        }
        *widest -= 1;
        total -= 1;
    }
}

/// Color `key:` prefixes in YAML / describe output.
/// A diff line: added in the ok color, removed in the error color, hunk and
/// file headers muted.
fn diff_span(line: String) -> Span<'static> {
    let style = if line.starts_with("+++ ") || line.starts_with("--- ") || line.starts_with("@@") {
        Style::new().fg(pal().muted)
    } else if line.starts_with('+') {
        Style::new().fg(pal().ok)
    } else if line.starts_with('-') {
        Style::new().fg(pal().error)
    } else {
        Style::new()
    };
    Span::styled(line, style)
}

/// A line of a why view: a finding's title in its severity's color, a
/// workload's pod header in the accent, the next step in the key color.
fn why_span(line: String) -> Span<'static> {
    use crate::why::{Severity, mark};
    let p = pal();
    let starts = |s: Severity| line.starts_with(&format!("{} ", mark(s)));
    let style = if starts(Severity::Error) {
        Style::new().fg(p.error).bold()
    } else if starts(Severity::Warn) {
        Style::new().fg(p.warn).bold()
    } else if starts(Severity::Ok) {
        Style::new().fg(p.ok).bold()
    } else if starts(Severity::Info) {
        Style::new().fg(p.info).bold()
    } else if line.starts_with("▸ ") {
        Style::new().fg(accent()).bold()
    } else if line.starts_with("  → ") {
        Style::new().fg(key_color())
    } else {
        Style::new()
    };
    Span::styled(line, style)
}

/// A line of a NetworkPolicy view: what allows in the ok color, what
/// denies in the error one, warnings in the warn one, a direction's or
/// the answer's head line bold.
fn netpol_span(line: String) -> Span<'static> {
    let p = pal();
    let body = line.trim_start();
    let style = if body.starts_with("✓ ") {
        Style::new().fg(p.ok).bold()
    } else if body.starts_with("✗ ") {
        Style::new().fg(p.error).bold()
    } else if body.starts_with("▲ ") {
        Style::new().fg(p.warn)
    } else if body.starts_with("• ") {
        Style::new()
    } else if !line.is_empty() && !line.starts_with(' ') {
        Style::new().fg(accent()).bold()
    } else {
        Style::new().fg(key_color())
    };
    Span::styled(line, style)
}

fn colorize(line: &str) -> Vec<Span<'static>> {
    let trimmed = line.trim_start();
    let body = trimmed.strip_prefix("- ").unwrap_or(trimmed);
    let indent = line.len() - body.len();
    if let Some(pos) = body.find(':') {
        let key = &body[..pos];
        let after = &body[pos + 1..];
        if !key.is_empty() && key.len() < 50 && !key.contains('"') && (after.is_empty() || after.starts_with(' ')) {
            return vec![
                Span::raw(line[..indent].to_string()),
                Span::styled(format!("{key}:"), Style::new().fg(accent())),
                Span::styled(after.to_string(), Style::new().fg(pal().bright)),
            ];
        }
    }
    vec![Span::styled(line.to_string(), Style::new().fg(pal().bright))]
}

/// A newer version as the header has room for: only its pre-release part
/// when the rest is the running version's (`v0.1.0-alpha.15` → `alpha.15`).
fn short_update(v: &str) -> &str {
    let current = concat!("v", env!("CARGO_PKG_VERSION"));
    match (v.split_once('-'), current.split_once('-')) {
        (Some((core, pre)), Some((cur, _))) if core == cur => pre,
        _ => v,
    }
}

/// A row of the logs' JSON view, colored by what each piece is.
fn json_spans(row: &crate::logjson::Row) -> Vec<Span<'static>> {
    use crate::logjson::Tok;
    row.iter()
        .map(|(s, tok)| {
            let s = s.replace('\t', "    ");
            match tok {
                Tok::Plain => Span::raw(s),
                Tok::Key => Span::styled(s, Style::new().fg(accent())),
                Tok::Str => Span::styled(s, Style::new().fg(pal().ok)),
                Tok::Num => Span::styled(s, Style::new().fg(pal().info)),
                Tok::Lit => Span::styled(s, Style::new().fg(pal().warn)),
                Tok::Punct => Span::styled(s, Style::new().fg(pal().muted)),
            }
        })
        .collect()
}

/// Mark what `re` matches in a line, even across the spans it was split into.
fn highlight(spans: Vec<Span<'static>>, re: Option<&regex::Regex>) -> Vec<Span<'static>> {
    let Some(re) = re else { return spans };
    // Match the whole line, so a match may cross the spans `colorize` made.
    let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
    let hits: Vec<_> = re.find_iter(&text).filter(|m| !m.is_empty()).map(|m| m.range()).collect();
    if hits.is_empty() {
        return spans;
    }
    let hl = Style::new().bg(pal().highlight).fg(pal().on_light);
    let mut out = Vec::new();
    let mut at = 0;
    for s in spans {
        let (start, end) = (at, at + s.content.len());
        at = end;
        let mut pos = start;
        for r in hits.iter().filter(|r| r.start < end && r.end > start) {
            let (a, b) = (r.start.max(start), r.end.min(end));
            if a > pos {
                out.push(Span::styled(text[pos..a].to_string(), s.style));
            }
            out.push(Span::styled(text[a..b].to_string(), hl));
            pos = b;
        }
        if pos < end {
            out.push(Span::styled(text[pos..end].to_string(), s.style));
        }
    }
    out
}

fn draw_text(f: &mut Frame, t: &mut TextView, area: Rect) {
    let mut flags = Vec::new();
    let window;
    if t.kind == TextKind::Logs {
        flags.push(if t.follow { "follow:on" } else { "follow:off" });
        if t.timestamps {
            flags.push("timestamps");
        }
        if t.pretty {
            flags.push("json");
        }
        window = match t.log.as_ref().and_then(|l| l.since) {
            Some(s) if s % 3600 == 0 => format!("since:{}h", s / 3600),
            Some(s) => format!("since:{}m", s / 60),
            None => format!("tail:{}", crate::k8s::TAIL_LINES),
        };
        flags.push(&window);
    }
    if t.wrap {
        flags.push("wrap");
    }
    let mut title = vec![Span::styled(format!(" {} ", t.title), Style::new().fg(accent()).bold())];
    if !flags.is_empty() {
        title.push(Span::styled(format!("[{}] ", flags.join(" ")), Style::new().fg(pal().muted)));
    }
    let filter = t.line_filter();
    let shown = t.shown();
    let json = t.json_mode().then(|| t.json_rows());
    if let Some(jq) = &t.jq {
        title.push(Span::styled(format!("jq: {jq} "), Style::new().fg(label_color())));
    }
    if !t.search.is_empty() {
        title.push(Span::styled(format!("</{}> ", t.search), Style::new().fg(label_color())));
    }
    if t.kind == TextKind::Logs && (filter.is_some() || t.jq.is_some()) {
        let n = json.as_ref().map(|j| j.shaped.entries.len()).unwrap_or(shown.len());
        // jq may give several outputs for a line, or none.
        let mut count = match &t.jq {
            Some(_) => format!("{n} outputs from {} lines", t.lines.len()),
            None => format!("{n} of {} lines", t.lines.len()),
        };
        if let Some(j) = json.as_ref().filter(|_| t.jq.is_some()) {
            if j.shaped.not_json > 0 {
                count.push_str(&format!(" · {} not JSON", j.shaped.not_json));
            }
            if j.shaped.errors > 0 {
                count.push_str(&format!(" · {} errors", j.shaped.errors));
            }
            if j.waiting > 0 {
                count.push_str(&format!(" · {} running", j.waiting));
            }
        }
        title.push(Span::styled(format!("{count} "), Style::new().fg(pal().muted)));
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(title).alignment(Alignment::Center));
    let inner = block.inner(area);
    t.height = inner.height as usize;
    let max = t.max_scroll_of(shown.len());
    if t.follow {
        t.scroll = max;
    }
    t.scroll = t.scroll.min(max);

    // `!x` marks nothing: the lines on screen are the ones without a match.
    let mark = filter.as_ref().filter(|f| !f.not).map(|f| &f.re);
    let start = t.scroll.min(shown.len());
    let mut lines: Vec<Line> = match &json {
        Some(j) => {
            (start..shown.len()).take(t.height).map(|k| Line::from(highlight(json_spans(j.row(k)), mark))).collect()
        }
        None => shown[start..]
            .iter()
            .take(t.height)
            .map(|&i| {
                let l = t.display(&t.lines[i]).replace('\t', "    ");
                let spans = match t.kind {
                    TextKind::Logs => vec![Span::raw(l)],
                    TextKind::Diff => vec![diff_span(l)],
                    TextKind::Why | TextKind::Drain => vec![why_span(l)],
                    TextKind::NetPol => vec![netpol_span(l)],
                    _ => colorize(&l),
                };
                Line::from(highlight(spans, mark))
            })
            .collect(),
    };
    if t.kind == TextKind::Logs && shown.is_empty() && !t.lines.is_empty() {
        if json.as_ref().is_some_and(|j| j.waiting > 0) {
            lines.push(Line::styled("Running the jq filter...", Style::new().fg(pal().dim)));
        } else if filter.is_some() {
            lines.push(Line::styled("No line matches the filter (esc clears it)", Style::new().fg(pal().dim)));
        } else if t.jq.is_some() {
            let msg = "No line gives output for the jq filter (esc clears it)";
            lines.push(Line::styled(msg, Style::new().fg(pal().dim)));
        }
    }
    if t.loading && t.lines.is_empty() {
        lines.push(Line::styled("Loading...", Style::new().fg(pal().dim)));
    }
    if let Some(end) = &t.ended
        && t.scroll + t.height >= shown.len()
    {
        let color = if t.kind == TextKind::Logs && end == "stream closed" { pal().dim } else { pal().error };
        lines.push(Line::styled(format!("-- {end} --"), Style::new().fg(color)));
    }
    let mut p = Paragraph::new(lines).block(block);
    if t.wrap {
        p = p.wrap(Wrap { trim: false });
    }
    f.render_widget(p, area);
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = Vec::new();
    if app.readonly {
        spans.push(Span::styled(" READ-ONLY ", Style::new().bg(pal().error).fg(pal().on_dark).bold()));
        spans.push(Span::raw(" "));
    }
    if app.notify.mode != crate::notify::Mode::Off {
        // The themes without color or emoji get a letter.
        let plain = ["mono", "green-screen", "amber-screen"].contains(&crate::theme::current_name());
        spans.push(Span::styled(if plain { "N" } else { "🔔" }, Style::new().fg(pal().warn).bold()));
        spans.push(Span::raw(" "));
    }
    if let Some(m) = &app.mcp {
        let ro = if m.readonly() { " ro" } else { "" };
        let text = format!(" MCP{ro} {} ", crate::mcp::log::count());
        spans.push(Span::styled(text, Style::new().bg(pal().badge).fg(pal().on_dark).bold()));
        spans.push(Span::raw(" "));
    }
    for (i, v) in app.views.iter().enumerate() {
        let last = i + 1 == app.views.len();
        let style = if last {
            Style::new().bg(pal().highlight).fg(pal().on_light).bold()
        } else {
            Style::new().bg(pal().info).fg(pal().on_dark)
        };
        spans.push(Span::styled(format!(" <{}> ", v.crumb()), style));
        spans.push(Span::raw(" "));
    }
    if let Some(fl) = &app.flash {
        let color = match fl.level {
            Level::Info => pal().ok,
            Level::Warn => pal().warn,
            Level::Error => pal().error,
        };
        spans.push(Span::styled(format!(" {}", fl.text), Style::new().fg(color).bold()));
    }
    // A newer release, at the right end on every screen until podlight is
    // upgraded; left out where the footer is too narrow to spare it from the flash.
    let mut area = area;
    if let Some(u) = app.update_shown() {
        let text = format!(" ⬆ {} ", short_update(&u.version));
        let w = text.chars().count() as u16;
        if area.width >= 100 {
            let [rest, badge] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(w)]).areas(area);
            let style = Style::new().bg(pal().warn).fg(pal().on_light).bold();
            f.render_widget(Paragraph::new(Line::styled(text, style)), badge);
            area = rest;
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// A made-up screen drawn with the current palette by the same rules as the
/// real views (row colors as `status_color` gives them, the selection, the
/// footer's badges, a doctor list, charts), so a theme can be judged before it
/// is used.
fn draw_theme_preview(f: &mut Frame, area: Rect) {
    let p = pal();
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(Span::styled(" Preview ", Style::new().fg(accent()).bold())).alignment(Alignment::Center));
    let row =
        |cells: [&str; 5]| format!(" {:<7}{:<17}{:<6}{:<18}{:>4} ", cells[0], cells[1], cells[2], cells[3], cells[4]);
    let plain = |text: String, color: Color| Line::styled(text, Style::new().fg(color));
    let label = |l: &str, v: &str| {
        Line::from(vec![
            Span::styled(format!(" {l:<11}"), Style::new().fg(label_color()).bold()),
            Span::styled(v.to_string(), Style::new().fg(p.text)),
        ])
    };
    let hint = |k: &str, d: &str| {
        vec![
            Span::styled(format!("<{k}> "), Style::new().fg(key_color())),
            Span::styled(format!("{d}  "), Style::new().fg(p.text)),
        ]
    };
    let mut lines = vec![
        label("Context:", "prod-east"),
        label("Namespace:", "shop"),
        Line::from([vec![Span::raw(" ")], hint("l", "logs"), hint("d", "describe"), hint("s", "shell")].concat()),
        Line::from(vec![
            Span::styled(" CPU ", Style::new().fg(label_color()).bold()),
            Span::styled(" 42% ▂▃▅▆▇▆▅ ", Style::new().fg(p.chart_cpu)),
            Span::styled(" MEM ", Style::new().fg(label_color()).bold()),
            Span::styled(" 61% ▃▃▄▅▅▆▆", Style::new().fg(p.chart_mem)),
        ]),
        Line::raw(""),
        Line::styled(row(["NS", "NAME", "READY", "STATUS", "AGE"]), Style::new().fg(p.bright).bold()),
        plain(row(["shop", "web-7d9f-x2k", "1/1", "Running", "3d"]), p.healthy),
        Line::styled(
            row(["shop", "web-7d9f-q8n", "1/1", "Running", "3d"]),
            Style::new().bg(accent()).fg(p.on_light).add_modifier(Modifier::BOLD),
        ),
        plain(row(["shop", "api-5c4b-m1z", "0/1", "Running", "2h"]), p.warn),
        plain(row(["shop", "pay-66f8-t7r", "0/1", "CrashLoopBackOff", "15m"]), p.error),
        plain(row(["batch", "report-29401", "0/1", "Completed", "1h"]), p.dim),
        Line::styled(row(["shop", "cache-0", "1/1", "Running", "9d"]), Style::new().fg(mark()).bold()),
        Line::raw(""),
        Line::from(vec![
            Span::styled(" Doctor ", Style::new().fg(p.bright).bold()),
            Span::styled(" grade ", Style::new().fg(p.muted)),
            Span::styled("B", Style::new().fg(p.ok).bold()),
        ]),
        plain(" ERROR  pay      0/2 replicas available".into(), p.error),
        plain(" WARN   api      no readiness probe".into(), p.warn),
        plain(" info   web      no PodDisruptionBudget".into(), p.dim),
        Line::raw(""),
        Line::from(vec![
            Span::styled(" image: ", Style::new().fg(p.muted)),
            Span::styled("shop/pay", Style::new().fg(p.text)),
            Span::styled(":1.4", Style::new().bg(p.highlight).fg(p.on_light)),
            Span::styled("  (search match)", Style::new().fg(p.muted)),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled(" READ-ONLY ", Style::new().bg(p.error).fg(p.on_dark).bold()),
            Span::raw(" "),
            Span::styled(" MCP 3 ", Style::new().bg(p.badge).fg(p.on_dark).bold()),
            Span::raw(" "),
            Span::styled(" <deploy> ", Style::new().bg(p.info).fg(p.on_dark)),
            Span::raw(" "),
            Span::styled(" <pods> ", Style::new().bg(p.highlight).fg(p.on_light).bold()),
            Span::styled(" Restarted web ", Style::new().fg(p.ok).bold()),
            Span::styled(" ⬆ alpha.15 ", Style::new().bg(p.warn).fg(p.on_light).bold()),
        ]),
    ];
    lines.truncate(area.height.saturating_sub(2) as usize);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

/// Help: every section, in two columns when the terminal is wide enough, and
/// scrolled (j/k) when it is still taller than the screen.
fn draw_help(f: &mut Frame, area: Rect, scroll: &mut u16) {
    let sections: [(&str, &[(&str, &str)]); 5] = [
        (
            "GENERAL",
            &[
                (":<resource> [ns]", "open resource (e.g. :deploy, :po kube-system, :svc all, :po a,b for several)"),
                (
                    ": tab / shift-tab",
                    "complete the word: commands, namespaces, contexts, kinds, themes (→ takes the dim rest)",
                ),
                (
                    ":ctx [name]",
                    "list / switch contexts (in the list: R rename, ctrl-d delete, D kubectl's default, a add)",
                ),
                (":ctx add PATH", "add the contexts of a kubeconfig file to yours"),
                (":theme [name]", "color themes with a sample screen: j/k previews, enter uses and saves"),
                (":overview [ns]", "home: health grade, cost, nodes, problems (D/$ for full reports)"),
                (":pulses [ns]", "live dashboard: health per kind, fault trends, cluster CPU/MEM"),
                (":top", "cluster CPU/MEM charts (metrics-server)"),
                (":doctor [ns|all]", "scan for problems and grade the cluster"),
                (":cost [ns|all]", "monthly cost estimate, usage averaged over time"),
                (
                    ":rightsize [ns|all] [-w 7d]",
                    "suggest CPU/memory requests from measured usage (Prometheus or metrics-server)",
                ),
                (
                    ":deprecations [1.34] [ns|all]",
                    "APIs the next (or given) Kubernetes removes: helm releases, last-applied, requests",
                ),
                (":helm [ns|all]", "helm releases: history, values, manifest, rollback, uninstall"),
                (":charts [term]", "charts in the added helm repositories; enter installs one"),
                (":repos", "helm chart repositories: a add, u update, ctrl-d remove"),
                (
                    ":timeline [ns|all] [-s 6h]",
                    "what changed and broke, newest first: of the selected object, or a namespace",
                ),
                (":gitops [ns|all]", "Argo CD and Flux: sync, health, why one fails; s sync, z suspend/resume"),
                (":workloads [ns|all]", "deployments, statefulsets, daemonsets, jobs and cronjobs in one table"),
                (
                    ":xray [kind] [ns|all]",
                    "workloads as a live tree by health (→/← open/close, * all, ctrl-z problems)",
                ),
                (":events [ns|all]", "events, newest first (:warnings for warnings only)"),
                (":who-can V R [ns]", "who may do verb V on resource R, through which binding"),
                (":pf", "active port-forwards"),
                (":dir [path]", "local manifests: view, diff, apply, edit"),
                (":new KIND", "starter manifest in $EDITOR, then offer to apply it"),
                (":diff KIND/NAME [A [B]]", "diff revisions (deploy, sts, ds, rs, helm): A against B, or the current"),
                (
                    ":policies [POD] [-n NS]",
                    "NetworkPolicies of a pod (or the one selected): isolation, rules; else the list",
                ),
                (
                    ":reach A B PORT[/PROTO]",
                    "may pod A reach pod B (ns/name or name), worked out from the NetworkPolicies",
                ),
                ("ctrl-p", "action menu: what you can do here, and every command (type to search)"),
                ("ctrl-k, :kubectl", "how this view gets its data: the API call and kubectl command"),
                (":history [kind]", "what podlight read, wrote and ran (kind: read, write, command)"),
                (":web [stop]", "open the web UI in the browser (127.0.0.1, token in the URL) / stop it"),
                (":mcp [ro|stop]", "MCP server for AI agents (127.0.0.1, token), and its live call log / stop it"),
                (":mcp tools", "turn MCP tools on or off, and MCP read-only (saved in the config file)"),
                (":q, ctrl-c", "quit"),
                ("/", "filter rows (a regex, any case; literal if not valid) / search text"),
                ("/!x  /-f x", "rows without a match / fuzzy match on name"),
                ("/-l sel", "reload with a label selector (esc restores)"),
                ("ctrl-z", "toggle faults only"),
                ("O", "lists: choose columns (space show/hide, J/K move, enter saves to the config)"),
                ("Y / ctrl-y", "copy the name / namespace/name (text views: Y copies it all)"),
                ("esc", "clear filter, go back"),
                ("?", "toggle help (j/k scrolls it)"),
                (":mouse [on|off]", "mouse (config mouse: true): wheel scrolls, click selects, click a header sorts"),
                (
                    ":notify [off|bell|terminal|desktop]",
                    "tell new warnings and crash loops in this namespace; :notify save keeps it (config notify:)",
                ),
                (
                    "",
                    "double click opens, right click: action menu; shift-drag selects text (iTerm2 option, Terminal fn)",
                ),
            ],
        ),
        (
            "TABLE",
            &[
                ("j/k ↑/↓ g/G", "move"),
                ("enter", "drill down (ns→pods, deploy→pods, pod→containers, netpol→the pods it selects, …)"),
                ("d / y / e", "describe / yaml / edit ($EDITOR via kubectl)"),
                ("ctrl-d", "delete (with confirmation)"),
                ("space", "mark rows; ctrl-d / r / c / u act on all marked (esc clears)"),
                ("0", "all namespaces"),
                ("1-9", "favorite namespaces (config favorites, else the ones visited; the first 8 in the header)"),
                ("N / A / w", "sort by name / age, toggle wide columns"),
                ("C / M", "sort by CPU / memory (pods, nodes)"),
                ("< / > / S", "sort by the previous / next column, reverse the order"),
                ("m", "CPU/MEM charts for the pod or node"),
                ("i", "show or hide the details pane (wide terminals)"),
                ("shift-↓/↑", "scroll the details pane"),
                ("ctrl-s", "save the table as CSV"),
                ("ctrl-r", "refresh now (lists again; lists are live: they watch the API server)"),
                ("[ / ] / -", "back / forward through commands, previous command"),
                ("up / down", "at the : prompt, recall earlier commands"),
            ],
        ),
        (
            "PODS & WORKLOADS",
            &[
                ("l / p", "logs / previous logs (pods, and all pods of a workload)"),
                ("a", "logs of every container in the pod"),
                ("s", "shell into container"),
                ("T / D", "attach to the container / add an ephemeral debug container"),
                ("F", "port-forward (pods, containers, services)"),
                ("ctrl-t", "pod, container: copy files in or out (kubectl cp)"),
                ("s", "scale (deploy, sts, rs)"),
                ("r", "rollout restart (deploy, sts, ds)"),
                ("u", "roll back a deploy (or its owner, to a replicaset)"),
                ("=", "diff revisions: deploy, sts, ds (last two), rs (against current; two marked: each other)"),
                ("!", "why is it not running: pod, deploy, sts, ds, rs, job, a pod's container (ctrl-r checks again)"),
                ("!", "gateway, *route, ingress: where a request stops; hpa, scaledobject: why it does not scale"),
                ("I / R", "set container image / CPU and memory form (requests and limits per container)"),
                ("V", "scan the images for vulnerabilities (trivy or grype)"),
                ("H", "Prometheus history charts (also namespaces and nodes)"),
                ("t / s", "cronjob: run now / suspend or resume"),
                ("c / u / n", "node: cordon / uncordon / drain (shows what it would do first; enter there drains)"),
                ("s", "node: root shell through a temporary privileged pod"),
                ("x", "secret: show decoded values"),
                ("v", "configmap/secret: edit the data as keys and values in $EDITOR (only changed keys are sent)"),
                ("K", "serviceaccount: write a kubeconfig with a fresh token"),
                ("E", "events of the selected object"),
                ("o / X / U", "jump to owner / xray tree / pods using a cm, secret, pvc, sa"),
                ("ctrl-x", "force finalize: remove the finalizers of an object stuck deleting"),
                ("K", "pods: kill, delete at once (grace period 0), for a pod stuck terminating"),
            ],
        ),
        (
            "IN A VIEW",
            &[
                (":pf", "enter opens in the browser, b benchmarks, ctrl-d stops"),
                (":doctor", "v lowest level shown, W score by kind or by object, ! why (pods, workloads)"),
                (":cost", "b group by namespace or workload, C / M sort by cost / idle"),
                (":rightsize", "enter or R opens the CPU/memory form with the suggestion, d describes, y YAML"),
                (":deprecations", "enter opens the helm release or the object's YAML, d describes it"),
                (":events", "enter jumps to the object, W warnings only on/off"),
                (":helm", "enter history; v values, m manifest, r roll back to a revision"),
                (":helm", "history: = diff with the one before (values or manifest), two marked: each other"),
                (":helm", "e edit values and upgrade, U upgrade to another version, i install a chart"),
                (":charts", "enter install (release, namespace, version, then values in $EDITOR), v values"),
                (":dir", "enter opens, d diff, a apply, e edit then apply"),
                (":dir", "kustomize rows: y build, d diff -k, a apply -k (ctrl-p: the directory shown)"),
                (":pulses", "arrows pick a card, enter opens that kind's faults"),
                (":history", "t all / reads / writes / commands, enter the full request"),
            ],
        ),
        (
            "TEXT & LOGS",
            &[
                ("j/k space g/G", "scroll"),
                ("/ n N", "search (a regex), next, previous; logs: / keeps matching lines, /!x the rest"),
                ("f / w / t", "follow logs / wrap lines / timestamps"),
                ("J / |", "logs: pretty JSON lines / a jq filter (.msg, select(.level==\"error\")); esc clears it"),
                ("0 1-5", "logs: last 500 lines / 1m 5m 15m 30m 1h"),
                ("u", "diff: roll back to the left-hand (older) revision (deploy, helm), after a confirm"),
                ("ctrl-s", "save to a private file (~/.local/state/podlight/saved, or $PODLIGHT_DUMP_DIR)"),
            ],
        ),
    ];
    const COL_W: u16 = 88;
    let section_lines = |(title, keys): &(&str, &[(&str, &str)])| -> Vec<Line<'static>> {
        let mut lines = vec![Line::styled(title.to_string(), Style::new().fg(label_color()).bold())];
        for (k, d) in keys.iter() {
            lines.push(Line::from(vec![
                Span::styled(format!("  {k:<18}"), Style::new().fg(key_color()).bold()),
                Span::raw(d.to_string()),
            ]));
        }
        lines
    };
    let total: usize = sections.iter().map(|s| s.1.len() + 1).sum();
    // Two columns when they fit side by side: whole sections, split near the middle.
    let mut columns: Vec<Vec<Line>> = vec![Vec::new()];
    if area.width >= COL_W * 2 + 3 {
        for s in &sections {
            let col = columns.last_mut().unwrap();
            if !col.is_empty() && col.len() + s.1.len().div_ceil(2) > total / 2 && columns.len() == 1 {
                columns.push(Vec::new());
            }
            columns.last_mut().unwrap().extend(section_lines(s));
        }
    } else {
        for s in &sections {
            columns[0].extend(section_lines(s));
        }
    }
    let content_h = columns.iter().map(Vec::len).max().unwrap_or(0) as u16;
    let width = (COL_W * columns.len() as u16 + 2 + (columns.len() as u16 - 1) * 2).min(area.width);
    let height = (content_h + 2).min(area.height);
    let visible = height.saturating_sub(2);
    *scroll = (*scroll).min(content_h.saturating_sub(visible));
    let r = centered(area, width, height);
    clear(f, r);
    let title = if content_h > visible {
        format!(" Help · j/k scroll ({}/{}) ", *scroll + visible, content_h)
    } else {
        " Help ".to_string()
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(title).alignment(Alignment::Center).bold());
    let inner = block.inner(r);
    f.render_widget(block, r);
    let n = columns.len() as u32;
    let areas = Layout::horizontal(vec![Constraint::Ratio(1, n); n as usize]).spacing(2).split(inner);
    for (col, a) in columns.into_iter().zip(areas.iter()) {
        f.render_widget(Paragraph::new(col).scroll((*scroll, 0)), *a);
    }
}

fn draw_confirm(f: &mut Frame, message: &str) {
    // A second line, if any, is the command it runs; long lines wrap.
    let width = (message.lines().map(|l| l.chars().count()).max().unwrap_or(0) as u16 + 8).max(30).min(f.area().width);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::new().fg(pal().error))
        .title(Line::from(" Confirm ").alignment(Alignment::Center).bold());
    let mut lines: Vec<Line> =
        message.lines().map(|l| Line::from(l.to_string()).alignment(Alignment::Center)).collect();
    lines.extend([
        Line::raw(""),
        Line::from(vec![
            Span::styled("<y>", Style::new().fg(key_color()).bold()),
            Span::raw(" yes    "),
            Span::styled("<n>", Style::new().fg(key_color()).bold()),
            Span::raw(" no"),
        ])
        .alignment(Alignment::Center),
    ]);
    // Counted as it wraps (at words), so the yes/no line always fits.
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    let rows = text.line_count(width.saturating_sub(2).max(1)) as u16;
    let r = centered(f.area(), width, rows + 2);
    clear(f, r);
    f.render_widget(text.block(block), r);
}

fn usage_color(p: f64) -> Color {
    match p {
        p if p >= 90.0 => pal().error,
        p if p >= 70.0 => pal().warn,
        _ => pal().ok,
    }
}

/// Unicode sparkline of the last `width` values scaled to `max`.
fn sparkline(values: &[f64], max: f64, width: usize) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let start = values.len().saturating_sub(width);
    values[start..]
        .iter()
        .map(|v| {
            let r = if max > 0.0 { (v / max).clamp(0.0, 1.0) } else { 0.0 };
            BARS[((r * 7.0).round() as usize).min(7)]
        })
        .collect()
}

/// Header line: cluster utilisation as a percentage of allocatable, with a trend.
fn gauge_line(label: &str, m: &Metrics, pick: fn(&crate::metrics::Usage) -> f64) -> Line<'static> {
    let head = Span::styled(format!(" {label:<12}"), Style::new().fg(label_color()).bold());
    if !m.ready() {
        let text = if m.available.is_none() { "..." } else { "n/a (no metrics-server)" };
        return Line::from(vec![head, Span::styled(text, Style::new().fg(pal().dim))]);
    }
    let total = pick(&m.latest.cluster_alloc());
    let used = pick(&m.latest.cluster_usage());
    let p = pct(used, total).unwrap_or(0.0);
    let hist: Vec<f64> = m
        .samples(&MetricKey::Cluster)
        .map(|h| h.iter().map(|s| pct(pick(&s.usage), total).unwrap_or(0.0)).collect())
        .unwrap_or_default();
    Line::from(vec![
        head,
        Span::styled(format!("{p:>3.0}% "), Style::new().fg(usage_color(p)).bold()),
        Span::styled(sparkline(&hist, 100.0, 20), Style::new().fg(usage_color(p))),
    ])
}

fn draw_metrics(f: &mut Frame, m: &Metrics, v: &MetricsView, area: Rect) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(format!(" Metrics {} ", v.title)).alignment(Alignment::Center).fg(accent()).bold());
    let inner = block.inner(area);
    f.render_widget(block, area);

    let samples = m.samples(&v.key);
    if samples.is_none_or(|s| s.is_empty()) {
        let msg = match (&m.error, m.available) {
            (Some(e), _) => e.clone(),
            (None, None) => "Waiting for metrics-server...".into(),
            _ => "No metrics for this object yet (metrics-server reports every ~15s).".into(),
        };
        let color = if m.error.is_some() { pal().error } else { pal().dim };
        return f.render_widget(Paragraph::new(msg).fg(color).wrap(Wrap { trim: true }), inner);
    }
    let samples = samples.unwrap();

    // Capacity lines: allocatable for nodes/cluster, requests/limits for pods.
    let alloc = match &v.key {
        MetricKey::Cluster => Some(m.latest.cluster_alloc()),
        MetricKey::Node(n) => m.latest.node_alloc.get(n).copied(),
        MetricKey::Pod(..) => None,
    };
    let b = v.bounds.unwrap_or_default();
    let cpu_refs = [
        ("request", b.cpu_req, pal().warn),
        ("limit", b.cpu_lim, pal().error),
        ("allocatable", alloc.map(|a| a.cpu), pal().error),
    ];
    let mem_refs = [
        ("request", b.mem_req, pal().warn),
        ("limit", b.mem_lim, pal().error),
        ("allocatable", alloc.map(|a| a.mem), pal().error),
    ];

    let [top, bottom] = Layout::vertical([Constraint::Fill(1), Constraint::Fill(1)]).areas(inner);
    let now = jiff::Timestamp::now();
    let points = |pick: fn(&crate::metrics::Usage) -> f64, scale: f64| -> Vec<(f64, f64)> {
        samples
            .iter()
            .map(|s| (-(now.duration_since(s.at).as_millis() as f64) / 1000.0, pick(&s.usage) / scale))
            .collect()
    };
    let mib = 1024.0 * 1024.0;
    chart(f, top, "CPU", &points(|u| u.cpu, 1.0), &cpu_refs, 1.0, pal().chart_cpu, fmt_cpu);
    chart(f, bottom, "MEM", &points(|u| u.mem, mib), &mem_refs, mib, pal().chart_mem, fmt_mem);
}

#[allow(clippy::too_many_arguments)]
fn chart(
    f: &mut Frame,
    area: Rect,
    name: &str,
    data: &[(f64, f64)],
    refs: &[(&str, Option<f64>, Color)],
    scale: f64,
    color: Color,
    fmt: fn(f64) -> String,
) {
    let vals: Vec<f64> = data.iter().map(|p| p.1).collect();
    let cur = vals.last().copied().unwrap_or(0.0);
    let max = vals.iter().copied().fold(0.0, f64::max);
    let avg = vals.iter().sum::<f64>() / vals.len().max(1) as f64;
    let window = data.first().map(|p| -p.0).unwrap_or(0.0).max(60.0);

    // Only draw reference lines that are in the same ballpark as usage,
    // otherwise a huge node capacity would flatten the graph to zero.
    let refs: Vec<(&str, f64, Color)> = refs.iter().filter_map(|(n, v, c)| v.map(|v| (*n, v / scale, *c))).collect();
    let shown: Vec<&(&str, f64, Color)> = refs.iter().filter(|r| r.1 <= max.max(1e-9) * 4.0).collect();
    let y_max = shown.iter().map(|r| r.1).fold(max, f64::max).max(1e-6) * 1.15;

    let ref_lines: Vec<Vec<(f64, f64)>> = shown.iter().map(|r| vec![(-window, r.1), (0.0, r.1)]).collect();
    let mut datasets = vec![
        Dataset::default()
            .name(format!("{name} usage"))
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(Style::new().fg(color))
            .data(data),
    ];
    for (r, pts) in shown.iter().zip(&ref_lines) {
        datasets.push(
            Dataset::default()
                .name(format!("{} {}", r.0, fmt(r.1 * scale)))
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::new().fg(r.2))
                .data(pts),
        );
    }

    let mut title = vec![
        Span::styled(format!(" {name} "), Style::new().fg(color).bold()),
        Span::raw(format!("now {}  avg {}  max {} ", fmt(cur * scale), fmt(avg * scale), fmt(max * scale))),
    ];
    for (n, v, c) in &refs {
        let p = pct(cur, *v).map(|p| format!(" ({p:.0}%)")).unwrap_or_default();
        title.push(Span::styled(format!(" {n} {}{p} ", fmt(v * scale)), Style::new().fg(*c)));
    }
    let x_labels = vec![
        Span::raw(format!("-{}s", window.round() as i64)),
        Span::raw(format!("-{}s", (window / 2.0).round() as i64)),
        Span::raw("now"),
    ];
    let y_labels = vec![Span::raw(fmt(0.0)), Span::raw(fmt(y_max * scale / 2.0)), Span::raw(fmt(y_max * scale))];
    // The title already carries the legend; the box would hide the newest points.
    let chart = Chart::new(datasets)
        .legend_position(None)
        .block(Block::new().borders(Borders::TOP).border_style(Style::new().fg(pal().dim)).title(Line::from(title)))
        .x_axis(Axis::default().bounds([-window, 0.0]).labels(x_labels).style(Style::new().fg(pal().muted)))
        .y_axis(Axis::default().bounds([0.0, y_max]).labels(y_labels).style(Style::new().fg(pal().muted)));
    f.render_widget(chart, area);
}

fn severity_color(s: Severity) -> Color {
    match s {
        Severity::Error => pal().error,
        Severity::Warn => pal().warn,
        Severity::Info => pal().dim,
    }
}

fn grade_color(g: char) -> Color {
    match g {
        'A' | 'B' => pal().ok,
        'C' | 'D' => pal().warn,
        _ => pal().error,
    }
}

/// Kinds are laid out two per line.
fn doctor_summary_height(r: &Report) -> u16 {
    let kind_lines = r.kinds.len().div_ceil(2) as u16;
    let skipped = u16::from(!r.skipped.is_empty()) + u16::from(r.hidden_system > 0);
    2 + 1 + kind_lines + skipped
}

fn draw_doctor_summary(f: &mut Frame, r: &Report, min: Severity, area: Rect) {
    let scope = r.namespace.as_deref().unwrap_or("all namespaces");
    let title = Line::from(vec![
        Span::styled(" Doctor ", Style::new().fg(accent()).bold()),
        Span::styled(
            format!("{scope} · scanned {} ", crate::history::local(r.generated, "%H:%M:%S")),
            Style::new().fg(pal().muted),
        ),
    ]);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(title.alignment(Alignment::Center));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let shown = match min {
        Severity::Info => "all",
        Severity::Warn => "warn+",
        Severity::Error => "errors",
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(format!(" Grade {} ", r.grade), Style::new().fg(pal().on_light).bg(grade_color(r.grade)).bold()),
        Span::styled(format!(" {:.0}% ", r.score), Style::new().fg(grade_color(r.grade)).bold()),
        Span::styled(format!("{} (W)   ", r.weighting.label()), Style::new().fg(pal().muted)),
        Span::styled(format!("{} errors  ", r.count(Severity::Error)), Style::new().fg(pal().error)),
        Span::styled(format!("{} warnings  ", r.count(Severity::Warn)), Style::new().fg(pal().warn)),
        Span::styled(format!("{} info", r.count(Severity::Info)), Style::new().fg(pal().dim)),
        Span::styled(format!("   showing: {shown} (v)"), Style::new().fg(pal().muted)),
    ])];

    let half = (inner.width as usize / 2).max(40);
    let cell = |k: &crate::doctor::KindScore| -> Vec<Span<'static>> {
        let bar_w = 10;
        let filled = ((k.score / 100.0) * bar_w as f64).round() as usize;
        let c = grade_color(crate::doctor::grade(k.score));
        let text = format!(" {:<22}", k.kind);
        let counts = format!(" {:>4.0}% {:>3} obj {:>2}E {:>2}W", k.score, k.objects, k.error, k.warn);
        let used = text.len() + bar_w + counts.len();
        vec![
            Span::raw(text),
            Span::styled("█".repeat(filled), Style::new().fg(c)),
            Span::styled("░".repeat(bar_w - filled), Style::new().fg(pal().dim)),
            Span::styled(counts, Style::new().fg(pal().muted)),
            Span::raw(" ".repeat(half.saturating_sub(used))),
        ]
    };
    for pair in r.kinds.chunks(2) {
        let mut spans = cell(&pair[0]);
        if let Some(k) = pair.get(1) {
            spans.extend(cell(k));
        }
        lines.push(Line::from(spans));
    }
    if !r.skipped.is_empty() {
        let s = r.skipped.iter().map(|(k, why)| format!("{k}: {why}")).collect::<Vec<_>>().join("; ");
        lines.push(Line::styled(format!(" skipped: {s}"), Style::new().fg(pal().error)));
    }
    if r.hidden_system > 0 {
        let msg = format!(
            " {} info and configuration findings in system namespaces hidden (:doctor kube-system shows them)",
            r.hidden_system
        );
        lines.push(Line::styled(msg, Style::new().fg(pal().dim)));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// The rows `lines` take in [`draw_notes`] at a width, broken between words.
fn wrapped(lines: &[String], width: u16) -> u16 {
    let width = usize::from(width.max(1));
    let rows = |l: &String| {
        // Each line starts with a space.
        let (mut rows, mut at) = (1, 0);
        for w in l.split(' ') {
            let n = Line::from(w).width();
            if at > 0 && at + 1 + n > width {
                rows += 1;
                at = 0;
            }
            at += n + 1;
            rows += (at - 1) / width;
            at = (at - 1) % width + 1;
        }
        rows
    };
    lines.iter().map(rows).sum::<usize>().min(u16::MAX.into()) as u16
}

/// Lines in a box above a table: where its data comes from, what is missing.
fn draw_notes(f: &mut Frame, title: &'static str, lines: &[String], area: Rect) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(Span::styled(title, Style::new().fg(accent()).bold())).alignment(Alignment::Center));
    let text: Vec<Line> = lines
        .iter()
        .map(|l| {
            let color = if l.starts_with("metrics-server:") || l.contains(": not listed") || l.starts_with("not read") {
                pal().error
            } else if l.starts_with("suggestions") {
                pal().warn
            } else {
                pal().muted
            };
            Line::from(Span::styled(format!(" {l}"), Style::new().fg(color)))
        })
        .collect();
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }).block(block), area);
}

/// Above the deprecated APIs: the table's reach, an empty result, and which checks ran.
fn draw_deprecations_summary(f: &mut Frame, lines: &[String], area: Rect) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(Span::styled(" Checks ", Style::new().fg(accent()).bold())).alignment(Alignment::Center));
    let text: Vec<Line> = lines
        .iter()
        .map(|l| {
            let color = if l.contains(": not checked") || l.starts_with("removals after") {
                pal().warn
            } else if l.starts_with("nothing found") {
                pal().healthy
            } else {
                pal().muted
            };
            Line::from(Span::styled(format!(" {l}"), Style::new().fg(color)))
        })
        .collect();
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }).block(block), area);
}

fn draw_cost_summary(f: &mut Frame, r: &CostReport, by_ns: bool, area: Rect) {
    let p = &r.prices;
    let scope = r.namespace.as_deref().unwrap_or("all namespaces");
    let title = Line::from(vec![
        Span::styled(" Cost ", Style::new().fg(accent()).bold()),
        Span::styled(
            format!("{scope} · {} ", crate::history::local(r.generated, "%H:%M:%S")),
            Style::new().fg(pal().muted),
        ),
    ]);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(title.alignment(Alignment::Center));
    let label = |s: &str| Span::styled(s.to_string(), Style::new().fg(label_color()).bold());
    let money = |v: f64, c: Color| Span::styled(p.fmt(v), Style::new().fg(c).bold());
    let mut first = vec![label(" Monthly estimate  "), money(r.total.monthly, pal().bright), Span::raw("   ")];
    match r.total.idle_monthly {
        Some(idle) => {
            let share = if r.total.monthly > 0.0 { idle / r.total.monthly * 100.0 } else { 0.0 };
            first.extend([
                label("idle "),
                money(idle, if share >= 50.0 { pal().error } else { pal().warn }),
                Span::styled(format!(" ({share:.0}% requested but unused)   "), Style::new().fg(pal().muted)),
            ]);
        }
        None => first.push(Span::styled("idle n/a (no metrics-server)   ", Style::new().fg(pal().dim))),
    }
    first.extend([
        label("cluster capacity "),
        money(r.cluster.capacity_monthly, pal().bright),
        Span::styled(
            format!(" ({} node{})", r.cluster.nodes, if r.cluster.nodes == 1 { "" } else { "s" }),
            Style::new().fg(pal().muted),
        ),
    ]);
    let group = if by_ns { "namespace" } else { "workload" };
    let second = Line::styled(
        format!(
            " {}/vCPU-h · {}/GiB-h · {} h/month · grouped by {group} (b) · charged max(request, usage) · usage: {}",
            p.fmt_rate(p.cpu_hour),
            p.fmt_rate(p.mem_gib_hour),
            crate::cost::HOURS_PER_MONTH,
            r.usage_basis
        ),
        Style::new().fg(pal().dim),
    );
    f.render_widget(Paragraph::new(vec![Line::from(first), second]).block(block), area);
}

/// The action menu: a search box over the current view's actions and all commands.
/// Returns where its items were drawn and the index of the first one shown.
fn draw_palette(f: &mut Frame, app: &App, query: &str, selected: usize, area: Rect) -> Option<(Rect, usize)> {
    let items = app.palette_items(query);
    let w = area.width.saturating_sub(4).min(76);
    let list_h = (items.len() as u16).clamp(1, area.height.saturating_sub(5).max(3));
    let r = centered(area, w, list_h + 4);
    clear(f, r);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(" Actions ").alignment(Alignment::Center).bold())
        .title_bottom(Line::from(" ↑↓ move · enter run · esc close ").alignment(Alignment::Center).fg(pal().dim));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let [input, sep, list] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Fill(1)]).areas(inner);
    let input_line = Line::from(vec![
        Span::styled(" > ", Style::new().fg(accent()).bold()),
        Span::raw(query.to_string()),
        Span::styled("█", Style::new().fg(pal().muted)),
        if query.is_empty() {
            Span::styled(" type to search actions and commands", Style::new().fg(pal().dim))
        } else {
            Span::raw("")
        },
    ]);
    f.render_widget(Paragraph::new(input_line), input);
    f.render_widget(Paragraph::new("─".repeat(sep.width as usize)).fg(pal().dim), sep);
    if items.is_empty() {
        f.render_widget(Paragraph::new(" No matching action").fg(pal().dim), list);
        return None;
    }
    let height = list.height as usize;
    let first = selected.saturating_sub(height.saturating_sub(1));
    let width = list.width as usize;
    let lines: Vec<Line> = items
        .iter()
        .enumerate()
        .skip(first)
        .take(height)
        .map(|(i, it)| {
            let keys = format!("{} ", it.keys);
            let label: String = it.label.chars().take(width.saturating_sub(keys.len() + 2)).collect();
            let pad = width.saturating_sub(label.chars().count() + keys.chars().count() + 1);
            let line = Line::from(vec![
                Span::raw(format!(" {label}{}", " ".repeat(pad))),
                Span::styled(keys, Style::new().fg(key_color()).bold()),
            ]);
            if i == selected { line.style(Style::new().bg(accent()).fg(pal().on_light).bold()) } else { line }
        })
        .collect();
    let shown = Rect { height: list.height.min(lines.len() as u16), ..list };
    f.render_widget(Paragraph::new(lines), list);
    Some((shown, first))
}

fn card(title: &str) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent()))
        .title(Line::from(format!(" {title} ")).bold().fg(accent()))
}

/// The home screen: three summary cards, the nodes, then the problems to look at.
fn draw_pulses(f: &mut Frame, m: &Metrics, p: &crate::app::PulsesView, area: Rect) {
    use crate::pulses::{KINDS, fault_trend};
    let scope = p.namespace.as_deref().unwrap_or("all namespaces");
    let Some(last) = p.history.back() else {
        let msg = Paragraph::new(format!(" Sampling {scope}...")).fg(pal().dim).block(card("Pulses"));
        return f.render_widget(msg, area);
    };
    let cols = crate::app::PULSE_COLUMNS;
    let rows = KINDS.len().div_ceil(cols);
    let [usage_area, grid] = Layout::vertical([Constraint::Length(4), Constraint::Fill(1)]).areas(area);

    // Cluster CPU and memory, from metrics-server.
    let usage = vec![gauge_line("CPU", m, |u| u.cpu), gauge_line("MEM", m, |u| u.mem)];
    let title = format!("Pulses ({scope}) · every 5s · {} samples", p.history.len());
    f.render_widget(Paragraph::new(usage).block(card(&title)), usage_area);

    let row_areas = Layout::vertical(vec![Constraint::Ratio(1, rows as u32); rows]).split(grid);
    for (r, row_area) in row_areas.iter().enumerate() {
        let cells = Layout::horizontal(vec![Constraint::Ratio(1, cols as u32); cols]).split(*row_area);
        for (c, cell) in cells.iter().enumerate() {
            let i = r * cols + c;
            let Some((name, _, _)) = KINDS.get(i) else { continue };
            let count = last.counts.get(i).cloned().flatten();
            let trend = fault_trend(&p.history, i);
            let max = trend.iter().cloned().fold(1.0, f64::max);
            let (faults, color) = match &count {
                Some(c) if c.faults() > 0 => (c.faults(), pal().error),
                Some(_) => (0, pal().ok),
                None => (0, pal().dim),
            };
            let label = match (*name == "Events", faults == 1) {
                (true, true) => "warning (5m)",
                (true, false) => "warnings (5m)",
                (false, true) => "fault",
                (false, false) => "faults",
            };
            let mut lines = vec![match &count {
                Some(c) if *name == "Events" => Line::from(vec![
                    Span::styled(format!(" {faults}"), Style::new().fg(color).bold()),
                    Span::raw(format!(" {label} · {} events", c.total)),
                ]),
                Some(c) => Line::from(vec![
                    Span::styled(format!(" {}/{}", c.ok, c.total), Style::new().fg(color).bold()),
                    Span::raw(" ok · "),
                    Span::styled(format!("{faults} {label}"), Style::new().fg(color)),
                ]),
                None => Line::styled(" not readable", Style::new().fg(pal().dim)),
            }];
            lines.push(Line::raw(""));
            let w = cell.width.saturating_sub(4) as usize;
            lines.push(Line::styled(format!(" {}", sparkline(&trend, max, w)), Style::new().fg(color)));
            let selected = i == p.selected;
            let block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(if selected { key_color() } else { color }))
                .title(Span::styled(format!(" {name} "), Style::new().fg(label_color()).bold()));
            f.render_widget(Paragraph::new(lines).block(block), *cell);
        }
    }
}

fn draw_overview(f: &mut Frame, m: &Metrics, context: &str, o: &mut OverviewView, area: Rect) {
    let (Some(r), Some(c)) = (o.doctor.as_ref(), o.cost.as_ref()) else {
        let p = Paragraph::new(" Scanning the cluster (health, cost)...").fg(pal().dim).block(card("Overview"));
        return f.render_widget(p, area);
    };
    let node_names: Vec<&String> = {
        let mut v: Vec<&String> = m.latest.node_alloc.keys().collect();
        v.sort();
        v
    };
    let nodes_h = (node_names.len().max(1) as u16 + 3).min(8);
    let [cards, nodes_area, problems_area] =
        Layout::vertical([Constraint::Length(7), Constraint::Length(nodes_h), Constraint::Fill(1)]).areas(area);
    let [health, cluster, cost] = Layout::horizontal([Constraint::Ratio(1, 3); 3]).areas(cards);
    let label = |s: &str| Span::styled(format!(" {s:<10}"), Style::new().fg(label_color()).bold());
    let gray = |s: String| Span::styled(s, Style::new().fg(pal().muted));

    // Health: grade, counts, weakest kinds.
    let count = |sev| r.findings.iter().filter(|x| x.severity == sev).count();
    let mut weakest: Vec<_> = r.kinds.iter().filter(|k| k.objects > 0 && k.score < 100.0).collect();
    weakest.sort_by(|a, b| a.score.total_cmp(&b.score));
    let mut lines = vec![
        Line::from(vec![
            Span::styled(format!(" {} ", r.grade), Style::new().bg(grade_color(r.grade)).fg(pal().on_light).bold()),
            Span::styled(format!(" {:.0}%  ", r.score), Style::new().bold()),
            Span::styled(format!("{} errors", count(Severity::Error)), Style::new().fg(pal().error)),
            Span::raw(" · "),
            Span::styled(format!("{} warnings", count(Severity::Warn)), Style::new().fg(pal().warn)),
        ]),
        Line::raw(""),
    ];
    for k in weakest.iter().take(3) {
        lines.push(Line::from(vec![
            Span::styled(format!(" {:<22}", k.kind), Style::new().fg(label_color()).bold()),
            gray(format!("{:>4.0}%  {}E {}W", k.score, k.error, k.warn)),
        ]));
    }
    if weakest.is_empty() {
        lines.push(Line::styled(" every kind scores 100%", Style::new().fg(pal().ok)));
    }
    let scope = o.namespace.as_deref().unwrap_or("all namespaces");
    f.render_widget(Paragraph::new(lines).block(card(&format!("Health · {scope}"))), health);

    // Cluster: nodes, pods, usage.
    let kind = |k: &str| r.kinds.iter().find(|x| x.kind == k);
    let not_ready = r.findings.iter().filter(|x| x.kind == "Node" && x.check == "not-ready").count();
    let nodes = kind("Node").map_or(0, |k| k.objects);
    let (pods, bad_pods) = kind("Pod").map_or((0, 0), |k| (k.objects, k.error));
    let lines = vec![
        Line::from(vec![label("Context"), Span::raw(context.to_string())]),
        Line::from(vec![
            label("Nodes"),
            Span::raw(nodes.to_string()),
            if not_ready > 0 {
                Span::styled(format!("  {not_ready} not ready"), Style::new().fg(pal().error))
            } else {
                gray("  all ready".into())
            },
        ]),
        Line::from(vec![
            label("Pods"),
            Span::raw(pods.to_string()),
            if bad_pods > 0 {
                Span::styled(format!("  {bad_pods} failing"), Style::new().fg(pal().error))
            } else {
                gray("  none failing".into())
            },
        ]),
        gauge_line("CPU:", m, |u| u.cpu),
        gauge_line("MEM:", m, |u| u.mem),
    ];
    f.render_widget(Paragraph::new(lines).block(card("Cluster")), cluster);

    // Cost: total, idle, most expensive namespaces.
    let p = &c.prices;
    let mut lines = vec![Line::from(vec![
        label("Monthly"),
        Span::styled(p.fmt(c.total.monthly), Style::new().bold()),
        gray(format!("  of {} capacity", p.fmt(c.cluster.capacity_monthly))),
    ])];
    lines.push(match c.total.idle_monthly {
        Some(idle) => {
            let share = if c.total.monthly > 0.0 { idle / c.total.monthly * 100.0 } else { 0.0 };
            let color = if share >= 50.0 { pal().error } else { pal().warn };
            Line::from(vec![
                label("Idle"),
                Span::styled(p.fmt(idle), Style::new().fg(color).bold()),
                gray(format!("  {share:.0}% requested but unused")),
            ])
        }
        None => Line::from(vec![label("Idle"), gray("n/a (no metrics-server)".into())]),
    });
    let top: Vec<_> = if o.namespace.is_some() { c.workloads.clone() } else { c.by_namespace() };
    for l in top.iter().take(3) {
        let name: String = l.name.chars().take(22).collect();
        lines.push(Line::from(vec![
            Span::styled(format!(" {name:<23}"), Style::new().fg(label_color()).bold()),
            gray(format!("{:>9}", p.fmt(l.monthly))),
        ]));
    }
    f.render_widget(Paragraph::new(lines).block(card("Cost")), cost);

    // Nodes.
    let header = Row::new(["NODE", "CPU%", "MEM%", "ISSUES"]).style(Style::new().fg(pal().bright).bold());
    let rows = node_names.iter().map(|n| {
        let (u, a) = (m.latest.nodes.get(*n), m.latest.node_alloc.get(*n));
        let p = |pick: fn(&crate::metrics::Usage) -> f64| {
            u.zip(a).and_then(|(u, a)| pct(pick(u), pick(a))).map_or("n/a".into(), |v| format!("{v:.0}%"))
        };
        let issues: Vec<&str> =
            r.findings.iter().filter(|x| x.kind == "Node" && x.name == **n).map(|x| x.check).collect();
        let color = if issues.is_empty() { pal().bright } else { pal().warn };
        let issues = if issues.is_empty() { "ok".to_string() } else { issues.join(", ") };
        Row::new([n.to_string(), p(|u| u.cpu), p(|u| u.mem), issues]).style(Style::new().fg(color))
    });
    let widths = [Constraint::Length(36), Constraint::Length(6), Constraint::Length(6), Constraint::Fill(1)];
    let title = if node_names.is_empty() {
        "Nodes (no metrics-server)".to_string()
    } else {
        format!("Nodes [{}]", node_names.len())
    };
    f.render_widget(Table::new(rows, widths).header(header).column_spacing(2).block(card(&title)), nodes_area);

    // Problems.
    let problems = o.problems();
    let block = card(&format!("Problems [{}]", problems.len()));
    if problems.is_empty() {
        let p = Paragraph::new(" No errors or warnings. Nice.").fg(pal().ok).block(block);
        return f.render_widget(p, problems_area);
    }
    let header = Row::new(["LEVEL", "KIND", "NAMESPACE", "NAME", "CHECK", "MESSAGE"])
        .style(Style::new().fg(pal().bright).bold());
    let rows: Vec<Row> = problems
        .iter()
        .map(|x| {
            Row::new([
                x.severity.label().to_string(),
                x.kind.to_string(),
                x.namespace.clone().unwrap_or_default(),
                x.name.clone(),
                x.check.to_string(),
                x.message.clone(),
            ])
            .style(Style::new().fg(severity_color(x.severity)))
        })
        .collect();
    let w = |get: &dyn Fn(&doctor::Finding) -> usize, head: usize| {
        Constraint::Length(problems.iter().map(|x| get(x)).max().unwrap_or(0).clamp(head, 40) as u16)
    };
    let widths = [
        Constraint::Length(5),
        w(&|x| x.kind.len(), 4),
        w(&|x| x.namespace.as_deref().map_or(0, str::len), 9),
        w(&|x| x.name.len(), 4),
        w(&|x| x.check.len(), 5),
        Constraint::Fill(1),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(2)
        .block(block)
        .row_highlight_style(Style::new().bg(accent()).fg(pal().on_light).add_modifier(Modifier::BOLD));
    f.render_stateful_widget(table, problems_area, &mut o.state);
}

/// The pane beside a list: facts, usage, conditions, containers, findings and events
/// for the selected object.
fn draw_details(f: &mut Frame, d: Option<&mut DetailsPane>, m: &Metrics, report: Option<&Report>, area: Rect) {
    let hint = || Line::from(" i hide ").fg(pal().dim);
    let Some(d) = d else {
        return f.render_widget(card("Details").title_bottom(hint()), area);
    };
    let (kind, ns, name) = &d.key;
    let block = card(&format!("{kind} {name}")).title_bottom(hint());
    let data = match &d.data {
        None => return f.render_widget(Paragraph::new(" Loading...").fg(pal().dim).block(block), area),
        Some(Err(e)) => {
            let p = Paragraph::new(format!(" {e}")).fg(pal().error).wrap(Wrap { trim: true }).block(block);
            return f.render_widget(p, area);
        }
        Some(Ok(data)) => data,
    };
    let width = area.width.saturating_sub(2) as usize;
    let head = |t: &str| Line::styled(format!(" {t}"), Style::new().fg(accent()).bold());
    let mut lines: Vec<Line> = Vec::new();
    for (k, v) in &data.facts {
        lines.push(Line::from(vec![
            Span::styled(format!(" {k:<10} "), Style::new().fg(label_color()).bold()),
            Span::raw(v.clone()),
        ]));
    }

    // Live usage, for pods and nodes with metrics history.
    let key = match kind.as_str() {
        "Pod" => ns.clone().map(|ns| MetricKey::Pod(ns, name.clone())),
        "Node" => Some(MetricKey::Node(name.clone())),
        _ => None,
    };
    if let Some(samples) = key.as_ref().and_then(|k| m.samples(k)).filter(|s| !s.is_empty()) {
        lines.push(Line::raw(""));
        lines.push(head("Usage (last 15m)"));
        let spark_w = width.saturating_sub(16).max(8);
        let cpu: Vec<f64> = samples.iter().map(|s| s.usage.cpu).collect();
        let mem: Vec<f64> = samples.iter().map(|s| s.usage.mem).collect();
        for (label, vals, now) in [
            ("CPU", &cpu, fmt_cpu(cpu.last().copied().unwrap_or(0.0))),
            ("MEM", &mem, fmt_mem(mem.last().copied().unwrap_or(0.0))),
        ] {
            let max = vals.iter().copied().fold(0.0, f64::max);
            lines.push(Line::from(vec![
                Span::styled(format!(" {label:<4}"), Style::new().fg(label_color()).bold()),
                Span::styled(format!("{now:>8} "), Style::new().bold()),
                Span::styled(sparkline(vals, max, spark_w), Style::new().fg(accent())),
            ]));
        }
    }

    if !data.containers.is_empty() {
        lines.push(Line::raw(""));
        lines.push(head("Containers"));
        for (c, ready, restarts, state) in &data.containers {
            let color = if *ready { pal().ok } else { pal().error };
            let restarts = if *restarts > 0 { format!("  {restarts} restarts") } else { String::new() };
            lines.push(Line::from(vec![
                Span::styled(if *ready { " ● " } else { " ○ " }, Style::new().fg(color)),
                Span::raw(c.clone()),
                Span::styled(format!("  {state}{restarts}"), Style::new().fg(pal().muted)),
            ]));
        }
    }

    if !data.conditions.is_empty() {
        lines.push(Line::raw(""));
        lines.push(head("Conditions"));
        let tw = data.conditions.iter().map(|c| c.0.len()).max().unwrap_or(0);
        for (t, status, why) in &data.conditions {
            // "True" is healthy for most conditions, but not for the node pressure ones.
            let bad_when_true = t.ends_with("Pressure") || t == "NetworkUnavailable";
            let ok = (status == "True") != bad_when_true;
            let color = if ok { pal().ok } else { pal().error };
            let mut spans = vec![Span::styled(format!(" {t:<tw$} {status:<6}"), Style::new().fg(color))];
            // The reason only: messages are long and the describe view has them.
            let reason = why.split(':').next().unwrap_or_default();
            if !ok && !reason.is_empty() {
                spans.push(Span::styled(reason.to_string(), Style::new().fg(pal().muted)));
            }
            lines.push(Line::from(spans));
        }
    }

    lines.push(Line::raw(""));
    lines.push(head("Events"));
    if data.events.is_empty() {
        lines.push(Line::styled(" none recently", Style::new().fg(pal().dim)));
    }
    for (age, ty, reason, msg) in &data.events {
        let color = if ty == "Warning" { pal().warn } else { pal().muted };
        // About two lines per event; describe has the full text.
        let limit = (width * 2).saturating_sub(age.len() + reason.len() + 4);
        let msg = if msg.chars().count() > limit {
            format!("{}…", msg.chars().take(limit.saturating_sub(1)).collect::<String>())
        } else {
            msg.clone()
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {age:>4} "), Style::new().fg(pal().dim)),
            Span::styled(format!("{reason} "), Style::new().fg(color).bold()),
            Span::raw(msg),
        ]));
    }

    let findings: Vec<_> = report
        .into_iter()
        .flat_map(|r| &r.findings)
        .filter(|x| x.severity >= Severity::Warn)
        .filter(|x| x.kind == kind && x.name == *name && (x.namespace == *ns || kind == "Node"))
        .collect();
    if !findings.is_empty() {
        lines.push(Line::raw(""));
        lines.push(head(if crate::why::Kind::of(kind).is_some() { "Doctor · ! for why" } else { "Doctor" }));
        for x in findings {
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {:<5} ", x.severity.label()),
                    Style::new().fg(severity_color(x.severity)).bold(),
                ),
                Span::raw(x.message.clone()),
            ]));
        }
    }

    // Scrolled by shift-↓/↑ or the wheel, counted in wrapped lines; no
    // further than the last line at the bottom of the pane.
    let inner = block.inner(area);
    let p = Paragraph::new(lines).wrap(Wrap { trim: false });
    let max = p.line_count(inner.width).saturating_sub(inner.height as usize);
    d.scroll = d.scroll.min(max.min(u16::MAX as usize) as u16);
    f.render_widget(p.scroll((d.scroll, 0)).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_of_notes_shows_its_last_line() {
        let lines: Vec<String> = [
            "events since 12-20 10:00 (the cluster keeps them about an hour)",
            "changes: the last one by each writer of an object; an earlier one by the same writer, and deleted objects, are not known",
            "a/very/long/word/that/does/not/fit/on/a/narrow/terminal/and/is/broken/wherever/it/is",
            "the end",
        ]
        .map(String::from)
        .to_vec();
        for width in 30..=200 {
            let h = wrapped(&lines, width - 2) + 2;
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, h)).unwrap();
            t.draw(|f| draw_notes(f, " T ", &lines, f.area())).unwrap();
            let shown: String = t.backend().buffer().content().iter().map(|c| c.symbol()).collect();
            assert!(shown.contains("the end"), "at {width} columns");
        }
    }

    #[test]
    fn a_wrapped_confirm_keeps_its_answers() {
        let drain = "Drain node worker-2? It is cordoned, then every pod except DaemonSet and static pods is evicted. \
                     As checked: 2 pods will be refused, 1 pod is lost for good.";
        for width in 40..=200 {
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            t.draw(|f| draw_confirm(f, drain)).unwrap();
            let text: String = t.backend().buffer().content().iter().map(|c| c.symbol()).collect();
            assert!(text.contains("<y> yes    <n> no"), "{width} columns");
        }
    }

    #[test]
    fn highlight_crosses_spans() {
        let spans = vec![Span::raw("image"), Span::raw(": "), Span::raw("nginx")];
        let re = regex::Regex::new("e: ng").unwrap();
        let out = highlight(spans.clone(), Some(&re));
        let text: Vec<_> = out.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(text, ["imag", "e", ": ", "ng", "inx"], "the match is cut at span edges");
        assert_eq!(out.iter().map(|s| s.content.len()).sum::<usize>(), "image: nginx".len());
        assert_eq!(highlight(spans.clone(), None), spans);
        let empty = regex::Regex::new("^").unwrap();
        assert_eq!(highlight(spans.clone(), Some(&empty)), spans, "empty matches mark nothing");
    }

    #[test]
    fn widest_columns_give_way_first() {
        // TIME, TYPE, VERB, TARGET, RESULT, CONTEXT, DETAIL in a narrow table.
        let mut w = vec![19, 7, 16, 60, 6, 18, 60];
        fit_widths(&mut w, 120);
        assert_eq!(w.iter().sum::<usize>(), 120);
        assert_eq!(&w[..3], &[19, 7, 16], "short columns keep their width");
        let mut w = vec![19, 60];
        fit_widths(&mut w, 10);
        assert_eq!(w, [6, 6], "never below the minimum");
        let mut w = vec![5, 9];
        fit_widths(&mut w, 40);
        assert_eq!(w, [5, 9], "room to spare: unchanged");
    }
}
