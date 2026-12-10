//! The mouse (`mouse: true` or `:mouse`): the wheel scrolls, a click picks a
//! row or sorts by a column, a double click opens, a right click opens the
//! action menu. Each one calls what the matching key does, after the user's
//! hotkeys and plugin keys, so those keep their meaning.

use crossterm::event::{KeyEventKind, KeyEventState, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Flex, Layout, Position, Rect};

use super::*;

/// Lines (or rows) one wheel step moves.
const WHEEL_STEP: usize = 3;
/// Two clicks on the same row within this time are a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Where a table was drawn last, for finding what a click lands on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableHit {
    /// The line of column headers.
    pub header: Rect,
    /// The rows below the header.
    pub rows: Rect,
    /// The index (in the visible rows) of the first row on screen.
    pub offset: usize,
    /// Each column on screen: its first and past-the-end x, and its name.
    pub cols: Vec<(u16, u16, String)>,
}

/// What a click on a table landed on.
#[derive(Debug, PartialEq)]
pub enum TableSpot {
    /// A column header, by name.
    Header(String),
    /// A row, by its index in the visible rows.
    Row(usize),
}

impl TableHit {
    /// Lay out a table drawn in `inner` (inside its border): a header line,
    /// then one line per row, the columns `widths` wide with two spaces
    /// between, placed (and squeezed when they do not fit) as ratatui's
    /// `Table` places them.
    pub fn new(inner: Rect, offset: usize, names: Vec<String>, widths: &[u16]) -> Self {
        let line = Rect { height: 1, ..inner };
        let rects =
            Layout::horizontal(widths.iter().map(|&w| Constraint::Length(w))).flex(Flex::Start).spacing(2).split(line);
        let cols = names
            .into_iter()
            .zip(rects.iter())
            .filter(|(_, r)| r.width > 0)
            .map(|(name, r)| (r.x, r.right(), name))
            .collect();
        let header = Rect { height: inner.height.min(1), ..inner };
        let rows = Rect { y: inner.y.saturating_add(1), height: inner.height.saturating_sub(1), ..inner };
        TableHit { header, rows, offset, cols }
    }

    /// The header or row at a point; `None` for borders, gaps and below the last row.
    pub fn at(&self, x: u16, y: u16, len: usize) -> Option<TableSpot> {
        let p = Position { x, y };
        if self.header.contains(p) {
            return self.cols.iter().find(|(a, b, _)| x >= *a && x < *b).map(|(_, _, n)| TableSpot::Header(n.clone()));
        }
        if self.rows.contains(p) {
            let i = self.offset + (y - self.rows.y) as usize;
            return (i < len).then_some(TableSpot::Row(i));
        }
        None
    }
}

/// The last left click on a row, to tell a double click.
pub(super) struct Click {
    at: Instant,
    view: u64,
    /// The row's identity and its index in the visible rows: both must
    /// match, as some tables have rows with the same namespace and name
    /// (a doctor object with several findings).
    row: (Option<String>, String),
    index: usize,
}

/// Is a click on `row` (at `index`) of view `view` the second of a double click?
fn is_double(last: Option<&Click>, view: u64, row: &(Option<String>, String), index: usize, now: Instant) -> bool {
    last.is_some_and(|c| {
        c.view == view && &c.row == row && c.index == index && now.duration_since(c.at) <= DOUBLE_CLICK
    })
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent { code, modifiers: KeyModifiers::NONE, kind: KeyEventKind::Press, state: KeyEventState::NONE }
}

impl App {
    pub fn on_mouse(&mut self, m: MouseEvent) {
        if matches!(m.kind, MouseEventKind::Down(_) | MouseEventKind::ScrollDown | MouseEventKind::ScrollUp) {
            self.pending_start = None;
        }
        // Releases, drags and moves do nothing (and are not asked for).
        let handled = matches!(
            m.kind,
            MouseEventKind::ScrollDown
                | MouseEventKind::ScrollUp
                | MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
        );
        if !self.mouse || !handled {
            return;
        }
        let before = self.read_signature();
        self.on_mouse_inner(m);
        self.sync_xray();
        self.remember_namespace();
        self.note_read(before);
        self.preview_theme();
    }

    fn on_mouse_inner(&mut self, m: MouseEvent) {
        let p = Position { x: m.column, y: m.row };
        match m.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = m.kind == MouseEventKind::ScrollDown;
                self.wheel(p, down);
            }
            MouseEventKind::Down(MouseButton::Left) => self.left_click(p),
            MouseEventKind::Down(MouseButton::Right) => self.right_click(p),
            _ => {}
        }
    }

    fn wheel(&mut self, p: Position, down: bool) {
        let code = if down { KeyCode::Down } else { KeyCode::Up };
        match &self.mode {
            Mode::Palette { .. } | Mode::Columns(_) => {
                for _ in 0..WHEEL_STEP {
                    self.on_key_inner(key(code));
                }
            }
            Mode::Normal => {
                if self.details_area.is_some_and(|a| a.contains(p)) && matches!(self.views.last(), Some(View::Table(_)))
                {
                    let step = WHEEL_STEP as i32;
                    return self.scroll_details(if down { step } else { -step });
                }
                // A table moves its cursor in one step (each step sorts and
                // filters the rows again); other views take the arrow keys.
                if let Some(View::Table(t)) = self.views.last_mut() {
                    let step = WHEEL_STEP as isize;
                    return t.move_by(if down { step } else { -step });
                }
                for _ in 0..WHEEL_STEP {
                    self.on_view_key(key(code));
                }
            }
            // Typing and confirming are the keyboard's.
            _ => {}
        }
    }

    fn left_click(&mut self, p: Position) {
        match &self.mode {
            Mode::Palette { query, .. } => {
                let query = query.clone();
                let Some((area, first)) = self.palette_area else { return };
                if !area.contains(p) {
                    return;
                }
                let i = first + (p.y - area.y) as usize;
                if let Some(item) = self.palette_items(&query).into_iter().nth(i) {
                    self.mode = Mode::Normal;
                    self.run_palette(item.run);
                }
            }
            Mode::Normal => {
                let Some(spot) = self.table_spot(p) else { return };
                let Some(View::Table(t)) = self.views.last_mut() else { return };
                match spot {
                    TableSpot::Header(name) => toggle_sort(t, SortKey::Column(name)),
                    TableSpot::Row(i) => {
                        t.state.select(Some(i));
                        let Some(row) = t.selected().map(|r| t.row_key(r)) else { return };
                        let (view, now) = (t.id, Instant::now());
                        if is_double(self.last_click.as_ref(), view, &row, i, now) {
                            self.last_click = None;
                            self.on_view_key(key(KeyCode::Enter));
                        } else {
                            self.last_click = Some(Click { at: now, view, row, index: i });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn right_click(&mut self, p: Position) {
        if !matches!(self.mode, Mode::Normal) {
            return;
        }
        let Some(TableSpot::Row(i)) = self.table_spot(p) else { return };
        if let Some(View::Table(t)) = self.views.last_mut() {
            t.state.select(Some(i));
            self.last_click = None;
            self.mode = Mode::Palette { query: String::new(), selected: 0 };
        }
    }

    /// The header or row of the table on top under a point.
    fn table_spot(&self, p: Position) -> Option<TableSpot> {
        let Some(View::Table(t)) = self.views.last() else { return None };
        t.hit.as_ref()?.at(p.x, p.y, t.visible().len())
    }

    /// Scroll the details pane (`shift-↓`/`shift-↑`, or the wheel over it);
    /// drawing keeps it within the text.
    pub(super) fn scroll_details(&mut self, delta: i32) {
        if let Some(d) = &mut self.details {
            d.scroll = (i32::from(d.scroll) + delta).clamp(0, i32::from(u16::MAX)) as u16;
        }
    }

    /// `:mouse [on|off]`: turn the mouse on or off for this session (no
    /// argument toggles it).
    pub(super) fn set_mouse(&mut self, arg: Option<&str>) {
        let on = match arg {
            None => !self.mouse,
            Some("on" | "true") => true,
            Some("off" | "false") => false,
            Some(other) => return self.flash(Level::Error, format!("Usage: :mouse [on|off], not {other:?}")),
        };
        self.mouse = on;
        self.last_click = None;
        if self.mouse {
            self.flash(
                Level::Info,
                "Mouse on: wheel scrolls, click selects or sorts, double click opens, right click for actions. \
                 Shift-drag selects text (Option in iTerm2, Fn in macOS Terminal)",
            );
        } else {
            self.flash(Level::Info, "Mouse off: the terminal selects text again");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit() -> TableHit {
        // A bordered table at (0,0) 40x10: inner (1,1) 38x8.
        let inner = Rect { x: 1, y: 1, width: 38, height: 8 };
        TableHit::new(inner, 5, vec!["NAME".into(), "STATUS".into(), "AGE".into()], &[10, 8, 10])
    }

    #[test]
    fn clicks_find_header_and_rows() {
        let h = hit();
        // NAME at x 1..11, gap 11..13, STATUS 13..21, gap, AGE 23..33, then empty.
        assert_eq!(h.at(1, 1, 50), Some(TableSpot::Header("NAME".into())));
        assert_eq!(h.at(11, 1, 50), None);
        assert_eq!(h.at(20, 1, 50), Some(TableSpot::Header("STATUS".into())));
        assert_eq!(h.at(30, 1, 50), Some(TableSpot::Header("AGE".into())));
        assert_eq!(h.at(36, 1, 50), None);
        // Rows start under the header, shifted by the scroll offset.
        assert_eq!(h.at(3, 2, 50), Some(TableSpot::Row(5)));
        assert_eq!(h.at(30, 8, 50), Some(TableSpot::Row(11)));
        // Below the last row, on the border, outside.
        assert_eq!(h.at(3, 4, 7), None);
        assert_eq!(h.at(0, 3, 50), None);
        assert_eq!(h.at(3, 9, 50), None);
    }

    #[test]
    fn columns_that_do_not_fit_are_squeezed_as_drawn() {
        // 3 columns of 8 and two gaps of 2 in 20 cells: the table squeezes
        // them; the recorded ranges must be where they are drawn.
        let inner = Rect { x: 1, y: 1, width: 20, height: 3 };
        let names = vec!["A".to_string(), "B".into(), "C".into()];
        let h = TableHit::new(inner, 0, names.clone(), &[8, 8, 8]);
        let drawn = Layout::horizontal([Constraint::Length(8); 3])
            .flex(Flex::Start)
            .spacing(2)
            .split(Rect { height: 1, ..inner });
        assert_eq!(h.cols.len(), 3);
        for ((a, b, n), r) in h.cols.iter().zip(drawn.iter()) {
            assert_eq!((*a, *b), (r.x, r.right()), "{n}");
        }
        assert!(h.cols.iter().all(|(_, b, _)| *b <= inner.right()));
    }

    #[test]
    fn double_click_needs_same_row_and_time() {
        let t0 = Instant::now();
        let row = (Some("default".to_string()), "web-1".to_string());
        let last = Click { at: t0, view: 7, row: row.clone(), index: 2 };
        assert!(is_double(Some(&last), 7, &row, 2, t0 + Duration::from_millis(300)));
        assert!(!is_double(Some(&last), 7, &row, 2, t0 + Duration::from_millis(500)));
        assert!(!is_double(Some(&last), 8, &row, 2, t0 + Duration::from_millis(100)));
        let other = (Some("default".to_string()), "web-2".to_string());
        assert!(!is_double(Some(&last), 7, &other, 2, t0 + Duration::from_millis(100)));
        // Another row with the same identity (two findings of one object).
        assert!(!is_double(Some(&last), 7, &row, 3, t0 + Duration::from_millis(100)));
        assert!(!is_double(None, 7, &row, 2, t0));
    }
}
