# 50. Mouse in the terminal UI

Status: done · Roadmap: #50 · Branch: `feat/mouse`

## Goal

Everything in the terminal UI is done from the keyboard. Someone who has just started using it, or who has a hand on the mouse already, wants to scroll a long list or log, pick a row and sort a column without learning the keys first. The mouse is an extra way to do the things keys already do; no feature exists only for the mouse.

## Behavior

The mouse is off by default, so the terminal's plain drag-to-select keeps working as it does now. `mouse: true` in the config turns it on, and `:mouse` turns it on or off for this session (`:mouse on`, `:mouse off`, or no argument to toggle; a cluster kind named exactly `mouse` keeps the name) (the flash says which, and how to select text while it is on). What the pointer does depends on where it is:

**Wheel** (any view): scrolls by 3 lines, like pressing `↓`/`↑` three times.
- Tables (resource lists, `:workloads`, `:helm`, `:doctor`, `:cost`, `:pf`...): moves the cursor.
- Text views (YAML, describe, logs, explain): scrolls the text. In a followed log the wheel stops following, as `↑`/`↓` do (`G` follows again).
- Help overlay, palette (`ctrl-p`), `:theme` list, column picker: moves the selection or scrolls.
- Overview and pulses: move the selection, as `↓`/`↑` do there. Views without a selection or scroll (the CPU/MEM charts) ignore it.
- Over the details pane (`i`): scrolls the pane, not the table (the keyboard scrolls it with `shift-↓`/`shift-↑`, added for this). Scrolling counts wrapped lines and stops when the last line reaches the bottom of the pane.

**Left click:**
- On a table row: moves the cursor to it. A double click (the same row twice within 400ms) does what `enter` does on that row (drill down, open, describe; whatever `enter` does in that view).
- On a column header: sorts by that column; clicking the sorted column again reverses it (as `<`/`>` then `S`).
- On a palette item: runs it, as `enter` does. An action that needs confirming still opens its confirm.
- On the confirm dialog: nothing. Answering is keyboard only (`y`/`enter`/`esc`), so a stray click never deletes anything.

**Right click** on a table row: moves the cursor to it and opens the `ctrl-p` action menu for that row.

**Typing modes** (`:` prompt, `/` filter, input forms): clicks and the wheel do nothing; the keyboard owns them.

**Selecting text.** While the mouse is on, a plain drag no longer selects text in the terminal. Terminals let a modifier bypass the app: Shift-drag in most of them (Option-drag in iTerm2, Fn-drag in macOS Terminal). `Y` and `ctrl-y` still copy names. The flash for `:mouse` and the help line say so.

**Child processes** (edit, exec, attach, debug, `$EDITOR`, plugins): the mouse is released before the child starts and taken again when it ends, so a shell or editor gets its own mouse behavior. On exit and on a panic it is released too, so the terminal is never left sending mouse codes.

## Surfaces

- [x] Terminal UI: mouse events as above, off by default; `:mouse` toggles it for the session. One new key pair, `shift-↓`/`shift-↑` in lists with the details pane shown, to scroll the pane (user hotkeys still win over it). Clicks map to the same methods the keys call, so user hotkeys keep their meaning.
- [x] `ctrl-p` palette: "mouse on/off" entry (runs `:mouse`)
- [x] `draw_help` line: wheel, click, double click, right click, header click, and Shift-drag to select text; `:mouse`
- [x] `ctrl-k` explain: none. The mouse sends no API request; what a click runs has its own explain.
- [x] Read-only mode: nothing new. A click runs the same actions as keys, through the same `denied()` checks.
- [x] Web UI: none; the page already uses the mouse.
- [x] MCP: none (not a cluster feature).
- [x] README Features and Keys sections (a "Mouse" row, saying it is off until turned on), config example `mouse: true`
- [x] Config file: `mouse: true` (default false)

## Acceptance criteria

On kind, with `mouse: true` (or after `:mouse`):

1. `:pods`: the wheel moves the cursor 3 rows at a time and the list scrolls with it; clicking a row selects it; double click opens its containers, as `enter` does.
2. Clicking the STATUS header sorts by STATUS; clicking it again reverses the order; the title shows the sort as with `<`/`>`.
3. Right click on a pod opens the action menu for that pod; clicking "describe" in it opens describe.
4. A pod's YAML and a followed log scroll with the wheel; the wheel stops following, `G` follows again.
5. With the details pane open, the wheel over the pane scrolls the pane and leaves the table cursor where it is.
6. `ctrl-d` on a pod, then clicking anywhere: the confirm stays open; `esc` closes it.
7. `s` (shell) into a pod, then exit: the mouse works again in podlight; inside the shell the terminal's own mouse behavior worked.
8. Without `mouse` in the config the mouse is off: the wheel and clicks reach the terminal as before, plain drag selects text. `:mouse` turns it on (the flash says so) and off again. `mouse: true` starts with it on.
9. Quit with `q`, and kill podlight from another shell after a panic test: the terminal does not print mouse codes afterwards.
10. Unit tests: hit testing a click to the row and column under it (with a scrolled table, wide columns, a filter, and the header row), and double-click timing.

## Edge cases

- A click below the last row or on the border/title/footer: nothing.
- A double click whose second click lands on another row (the table moved under it, e.g. a live update): only selects that row, so a moving list never opens the wrong object. Two rows of one object (a doctor object with several findings) are different rows: both clicks must land on the same row.
- A live list update between the two clicks of a double click on the same object: still opens that object (the double click is matched by row identity, namespace/name, not by screen line).
- A click while a background load is running: acts on the rows shown.
- Header click on a column that is cut off at the right edge: sorts by it if any of its header text is visible. When the columns do not fit, the click ranges are worked out with the same layout the table is drawn with, so a squeezed header sorts its own column.
- Very wide wheel bursts (trackpads send many events): each is 3 lines; no acceleration.
- Terminals without mouse support ignore the request to enable it; keys work as before.

## Out of scope

- Dragging: resizing the details pane, dragging column borders, drag to mark rows (use `space`).
- Clicking the header bar (context, namespace favorites, cluster info) and the footer's key hints.
- Hover effects and tooltips.
- Clicking inside text views to place a cursor or select text (the terminal's own selection does that with Shift).
- Clicks on the overview's cards and charts (the wheel moves its selection; `enter` opens).

## Notes

- The mouse is taken with modes 1000 (clicks and the wheel) and 1006 (SGR encoding) only, not crossterm's `EnableMouseCapture`, which also asks for every move and would redraw the screen on each one; `DisableMouseCapture` gives it back. Events arrive as `Event::Mouse` (`MouseEventKind::{Down, ScrollUp, ScrollDown}`). `ratatui::restore()` does not release the mouse, so the exit, panic hook and child-process paths do it themselves.
- Hit testing uses the areas drawn last: `draw_table` records the header line, the rows, the first visible row and each column's x range in the view (`TableHit`), and `ui::draw` records the details pane and the palette's items in `App`. The wheel and clicks send the matching key to the view (`on_view_key`, after hotkeys and plugin keys).
- Off by default (decided with the maintainer): turning it on changes how text selection works in the terminal, so it is opt-in. The help line and README tell people it exists.
