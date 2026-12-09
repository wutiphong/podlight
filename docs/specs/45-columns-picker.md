# 45. Show, hide and order columns from the screen

Status: approved · Roadmap: #45 · Branch: `feat/columns-data-namespaces`

## Goal

Which columns a list shows can be set only in the config file today (`columns: {pods: [NAME, STATUS, ...]}`). This lets the user pick and order them in the list itself, see the result at once, and keep it in the config file without editing YAML.

## Behavior

**Terminal UI.** In a resource list, `O` opens the column picker for that resource:

- A box over the list shows every column the API server gives for the resource (wide ones included, marked `wide`), in the current order, each with a checkbox: shown or hidden.
- `j`/`k` move, `space` shows or hides the column under the cursor, `J`/`K` move it down or up.
- The list behind the box follows every change, so the user sees the result while choosing.
- `enter` keeps the choice and saves it to the config file as the `columns:` entry of the resource (by its plural name, e.g. `pods`). The flash says where it was saved.
- `r` resets: the entry is removed from the config file and the server's default columns come back.
- `esc` cancels: the list goes back to what it was, nothing is saved.
- At least one column stays shown: hiding the last one is refused with a message.
- `NAMESPACE`, which podlight adds when listing several or all namespaces, is not in the picker; it is shown whenever it applies.

The config file is rewritten only in its `columns:` block (like `:mcp tools` rewrites only `mcp:`), after checking the whole file still reads. With no config file, one is created at the usual path.

**Web UI.** A list page gets a **Columns…** button: a dialog with the same checkboxes and up/down buttons, **Save** (writes the config as above, through a new `PUT /api/config/columns`), **Reset** and **Cancel**. Lists already follow the config's columns (the server applies them, keeping NAMESPACE first, and also sends every column so the dialog can offer the hidden ones).

## Surfaces

- [ ] Terminal UI: `O` in resource lists (free there; user hotkeys still win)
- [ ] `ctrl-p` palette entry "Choose columns"
- [ ] `draw_help` line and the picker's own key hints
- [ ] `ctrl-k` explain: a note that columns come from the API server's Table, and the config entry saved (no kubectl equivalent for picking columns; `kubectl get -o custom-columns=` named as the nearest)
- [ ] Read-only mode: allowed (it changes only the local config file, like `:theme` and `/api/config/theme`)
- [ ] Web UI: Columns… dialog and `PUT /api/config/columns`
- [ ] MCP tool: none (a display preference; MCP `list_resources` gives kubectl's columns, as an agent expects)
- [ ] README Features/Keys sections and the config section
- [ ] Config file: the existing `columns:` section, now written by podlight too

## Acceptance criteria

1. `:pods`, `O`, hide `IP` and `NODE`, move `AGE` up: the list shows the change at once; `enter` saves, and the config file has `columns: {pods: [...]}` in that order, with its other sections untouched.
2. Restart podlight: pods show the saved columns.
3. `esc` in the picker: the list is as before and the file unchanged.
4. `r`: the entry is gone from the file and all default columns are back.
5. Hiding the last shown column is refused.
6. A config file with a syntax error elsewhere: saving is refused ("would not read"), nothing is written.
7. `--readonly`: the picker works and saves.
8. Web: Columns… → hide one → Save: the list and the file change; Reset restores.
9. Unit tests: rewriting the `columns:` block (added, replaced, removed, file without one, other sections and comments outside it kept) and the picker's moves.

## Edge cases

- **Comments inside the `columns:` block** are lost when it is rewritten (it is written again from the parsed map). Comments elsewhere stay.
- **Columns that disappear**: a saved name the server no longer sends is skipped, as today.
- **A resource with a config entry under its kind or short name** (`Pod:` or `po:`): the picker reads it and saves back under the same key, so there is never a second entry for the same resource.
- **CRDs**: work the same; their columns are the CRD's printer columns.

## Out of scope

- Column widths, and sorting saved in the config
- Per-namespace or per-context column sets
- Columns of the non-resource views (helm, doctor, cost, events)

## Notes

- `apply_columns` already reorders and picks; the picker builds the same list and the view re-applies it live.
