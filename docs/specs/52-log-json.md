# 52. JSON in logs: pretty-print and jq

Status: done · Roadmap: #52 · Branch: `feat/log-json`

## Goal

Many services log one JSON object per line. Read raw, a line like
`{"ts":"…","level":"error","msg":"…","req":{"id":"…","path":"/api"}}` is hard to scan, and finding the field that matters means reading every line. This feature lays those lines out as indented JSON, and runs a jq filter over them (`.msg`, `select(.level=="error")`, `{level, path: .req.path}`) without leaving the log view, without kubectl or a `jq` binary.

## Behavior

### Which lines are JSON

- A line is JSON when its text, with the timestamp and the `[container] ` or `[pod/container] ` tag of a multi-container log taken off, parses as a JSON object or array. Leading and trailing spaces are ignored.
- A tag is taken off only in a log that has them (every container of a pod, or a workload's pods), and only when it reads as a pod or container name (lowercase letters, digits, `-`, `.`, `/`). So `[INFO] {"a":1}` in a one-container log stays text.
- Other lines, including a line where JSON comes after some text (`INFO {"a":1}`), are plain text and stay as they are.
- The timestamp (when `t` shows it) and the tag stay at the start of the first row of a pretty line.

### `J`: pretty JSON (logs view)

- `J` turns pretty JSON on or off. Each JSON line is drawn as indented JSON over several rows, 2 spaces per level, with keys, strings, numbers, booleans and `null` in the theme's colors.
- Text lines are drawn as before.
- The title shows `[… json]` while it is on, and a flash says `Pretty JSON on` or `Pretty JSON off`.
- Scrolling, paging, `g`/`G` and follow move by screen row, so a long object can be read part by part. The line on top stays on top when `J` toggles, and with follow off, new lines keep both the line and the row within it on top.
- `/` still matches the original line, so a matching JSON line shows all its rows. The highlight marks matches inside the pretty rows.
- `w` (wrap) still applies to each row.
- `Y` and `ctrl-s` take the text as shown, pretty or not. As without `J`, `ctrl-s` keeps the timestamps even when they are hidden.
- The choice lasts for the session: a log view opened later starts the way the last one was left. It is not saved to the config file.

### `|`: jq filter (logs view)

- `|` opens a prompt `jq> ` at the bottom, holding the current expression (empty the first time). `enter` applies it, `esc` cancels, and an empty expression turns jq off.
- While a jq filter is on:
  - Each JSON line is run through the expression.
  - Every value it outputs is one entry in the view, in the order of the lines. This is jq's own model: `select(...)` drops lines, `.a, .b` gives two entries for one line, `.[]` on an array gives one per element.
  - A string output is shown without quotes, as `jq -r` does, so `.msg` reads as plain text.
  - Other values are shown as compact JSON on one row, or indented when `J` is on.
  - The timestamp (when shown) and the container tag of the source line stay in front of each output.
  - Text lines (not JSON) are hidden, as `jq` would reject them. The title says how many were hidden.
  - A line where the expression fails at run time, such as `.a.b` where `.a` is a string, is skipped like jq's `?`, and counted.
  - New lines from the stream go through the filter as they arrive, and follow keeps working.
  - `/` filters the jq output, not the source line.
- The title shows `jq: <expr>`, then `N outputs from M lines` and, when there are any, `K not JSON` and `E errors`.
- A syntax error or an unknown function is caught when `enter` is pressed. The flash shows the error (`jq: unexpected token at 7`), and the prompt stays open with the text, so it can be fixed.
- `esc` on the view clears the `/` filter first, as it does today, then the jq filter, then closes the view.
- `ctrl-k` (explain) shows the same `kubectl logs ... | jq -r '<expr>'` pipeline.
- The expression is kept per log view, and the last few are kept as history (`↑`/`↓` in the prompt), as `:` commands are.

### Limits

- The jq language is the one the `jaq` crates implement: paths, `select`, `map`, `keys`, `has`, `test`/regex, `tostring`, arithmetic, `if`, `reduce`, object and array construction, string interpolation, `@base64`, `@sh`, `@json`, and so on. `@csv` and `@tsv`, which jaq keeps in its command line tool, are defined by podlight as jq has them.
- `def` is refused (`jq: def is not supported`) wherever the word stands, in a string or a comment too: a filter that calls itself without end overflows the stack and would end podlight instead of failing, and the word is looked for in the raw text so that no string, interpolation or comment form can hide a definition.
- A filter is at most 1000 bytes, with `(`, `[`, `{` and interpolations nested at most 64 deep: jaq parses and runs a filter by recursion, so a longer or deeper one could overflow the stack of the thread it runs on.
- A filter runs in a process of its own: podlight starts itself again (`podlight __jq`, with an empty environment), gives it the lines on stdin and reads the rows back. Nothing inside a process can stop a filter that never ends (`last(range(1e12))`, `until(false; .)`), but a process can be ended: after 10 s, past 1 GiB of memory (`[range(1e12)]`) or 128 MiB of output, with an error that says which. It watches its own time and memory, so it does not outlive a podlight that was killed, and one that overflows its stack ends only itself.
- In the terminal UI, `enter` runs the filter on all the view's lines, and on an empty object `{}` (so a view with no JSON lines yet still tries it), and applies it when that is done; one that fails is refused and the prompt comes back with it. A filter given in the same view (or the filter turned off) meanwhile wins. Lines that come later, and all of them when `J` or `t` changes how they look, are run the same way, at most 5 times a second; until then they are counted as `N running` in the title. If that fails, the filter is turned off with the reason. The screen never waits for jq.
- JSON nested more than 128 levels deep is not parsed: such a line is text, `fromjson` fails on it, and a jq output nested deeper counts as an error. The parser and the layout recurse once per level, so a line of 200,000 `[` would otherwise overflow the stack.
- `env` and `$ENV` are not defined, so a filter cannot read podlight's environment (the MCP server runs filters from agents). `stderr` gives nothing instead of writing over the terminal UI, and `halt`/`halt_error` fail like any other error instead of ending podlight.
- Functions that need more than one line, `input`/`inputs` and `--slurp`, aren't supported. The view stays line by line.
- A line over 1 MiB is not parsed as JSON. The filter sees the lines the view keeps: the last 10,000 in the terminal UI and 20,000 in the web UI, the existing caps.

## Surfaces

- [x] Terminal UI:
  - `J` and `|` in logs only. `J` is the row-move key in some other views, but not in text views.
  - Hotkeys and plugin keys from the config still take precedence.
  - Key hints: `J json`, `| jq`.
- [x] `ctrl-p` palette: "Logs: pretty JSON on/off" and "Logs: jq filter…" when a log view is open.
- [x] `draw_help`: `J` pretty JSON, `|` jq filter, in the logs section.
- [x] `ctrl-k` explain: the log request, then a note that the filter runs in podlight like piping to `jq -r '<expr>'` (or to `jq .` for pretty only).
- [x] Read-only mode: nothing to refuse, it only reads.
- [x] Web UI:
  - Logs tab gets a `pretty JSON` checkbox and a `jq` input next to the filter box. `enter` or leaving the field applies the expression.
  - While either is on, the page sends its lines (as shown), the expression, the checkbox and the line filter to a new `/api/jq` endpoint, one request at a time and at most about four a second. A reply for settings changed since is dropped. The endpoint shapes them with the same Rust code, so the TUI, web and MCP read JSON and jq the same way, and returns the text and the counts.
  - Errors show under the input, and the lines are shown without the refused expression until it is changed.
- [x] MCP:
  - The `logs` tool gets `jq` (an expression, run after `filter`, with the same rules). A filter that does not compile is refused before the logs are read. The answer ends with how many lines were skipped as not JSON or failed.
  - It also gets `pretty_json` (bool, default false).
  - The tool stays read-only.
- [x] README: Features (logs) and Keys sections, the web logs line, and the MCP `logs` parameters.
- [x] Config file: none.

## Acceptance criteria

1. Unit tests for JSON detection:
   - `{"a":1}` is JSON.
   - So is `2026-12-11T10:00:00.000000000Z {"a":1}` with its timestamp, and `[app] {"a":1}` with its tag.
   - `INFO {"a":1}`, `{broken`, `"just a string"` and `42` are not JSON.
2. A unit test of pretty rows: an object with a nested object and an array gives the expected indented rows, and the tag stays in front of the first row.
3. Unit tests for jq over lines:
   - `.msg` gives raw strings.
   - `select(.level=="error")` drops the other lines.
   - `.a, .b` gives two entries for one line.
   - Text lines are counted as not JSON.
   - A run-time error is counted and skipped.
   - A syntax error is returned when compiling, with no output.
4. On kind, a pod that logs JSON. Test with a busybox loop printing objects with level, msg and a nested `req`, plus a plain text line now and then:
   - `l`, then `J`: objects are indented and colored, the text lines are unchanged, and follow still sticks to the bottom.
   - `|` `select(.level=="error") | .msg` shows only the error messages, and the title counts the hidden text lines.
   - `/` over that narrows further. `esc` clears `/`, then jq, then closes the view.
   - `|` `.req.` shows the syntax error in the flash, and the prompt stays open.
   - `Y` copies what is shown.
5. The web logs tab with `pretty JSON` and the same jq expression shows the same lines as the TUI.
6. The MCP `logs` tool with `jq: ".msg"` returns the messages only.

## Edge cases

- The line is JSON but huge: it is pretty-printed in full (it can be scrolled). Only lines over 1 MiB are left as text.
- A JSON line with the `[pod/container]` tag of a workload's logs: the tag stays, so you still see which pod it came from.
- `J` with a `/` filter that matches nothing: the existing "No line matches the filter" message.
- jq output is `null` (e.g. `.missing`): shown as `null`, as jq does. `select(.x != null)` drops it.
- An expression that gives nothing for every line: the view shows "No line gives output for the jq filter (esc clears it)".
- A JSON line arriving split over two log lines (a multi-line JSON dump): each part is not JSON alone, so both are text. We don't join lines.
- jq with an endless expression (`repeat(1)`, `range(1e9)`): a line that gives more than 1000 outputs counts as an error, so these end. One that computes for long without giving output is stopped after 10 s. The web UI and MCP run at most 4 filters at once and refuse more.
- podlight was upgraded while it runs: its program on disk is gone or of another version, so a filter is refused with "start podlight again".

- A one-pod workload, or every container of a one-container pod, is not tagged, yet its lines are read as if they might be: a line starting with a lowercase `[name] ` followed by JSON loses that word in front. Logs rarely start that way.
- A filter that builds a value nested very deep and then walks it inside jaq (`reduce range(1e6) as $i (null; [.]) | tojson`) can still overflow the stack (256 MiB): its process ends, with "the filter stopped".

## Out of scope

- JSON that is not the whole line (`INFO {"a":1}`), logfmt (`level=info msg=...`) and other structured formats: perhaps later as a "parse as" choice.
- A table view of fields (picking keys as columns).
- Saving jq expressions in the config file as named filters.
- Slurp mode (`-s`) and other jq flags.
- Pretty-printing JSON in YAML/describe views.

## Notes

- **jq engine.** The plan is the `jaq` crates (`jaq-core`, `jaq-std`, `jaq-json`): pure Rust, MIT, and widely used as a jq clone. That means no `jq` binary is needed, and the TUI, web and MCP share one implementation. The cost is one more dependency tree in the binary. The other way, running an installed `jq`, would mean one process per batch and a dependency on PATH; it is not chosen. The exact crate version is pinned when the code starts. Its license goes in the release's dependency licenses as the other crates' do.
- **Coloring.** Pretty rows are colored with the existing `colorize` roles (keys as labels, strings, numbers), so every theme covers them.
- **Performance.** Each line's shape (parsed, laid out, run through jq) is cached by its text, so a new batch of lines parses and runs jq only on the new lines. The screen's rows are put together from the cache when the lines, `J`, the expression, timestamps or `/` change, not on every frame. The web page sends all its lines on each request, so it is limited to a few requests a second.
- **Scroll model.** `scroll` counts source lines shown. With `J` or jq it counts display rows: `shown()` gives the source line of each row (repeated for a line of several rows), so the anchor stays a source line and toggling keeps the place.
- `Y` and `ctrl-s` take the rows as shown. `ctrl-s` reports lines, or jq outputs while a filter is on.
