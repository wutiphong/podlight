# 46. Edit ConfigMap and Secret data as keys and values

Status: done · Roadmap: #46 · Branch: `feat/columns-data-namespaces`

## Goal

Changing one value of a ConfigMap or Secret today means editing the whole object's YAML, and for a Secret encoding the value in base64 by hand. This edits just the data, as plain keys and values, and changes only the keys that were changed.

## Behavior

**Terminal UI.** On a ConfigMap or Secret row, `v` (values) opens the data in `$EDITOR` as a YAML mapping of plain text:

```yaml
# Secret shop/db-credentials: edit, add or delete keys; values are plain text.
username: app
password: s3cret
config.json: |
  {"pool": 10}
```

- A Secret's values are shown decoded; they are encoded again when saved.
- Multi-line values use `|` blocks, so files kept in a ConfigMap edit naturally.
- On save, podlight compares with what it showed and asks: "Update Secret db-credentials: 1 changed (password), 1 added (port), 0 removed?". `y` sends one request with only those changes; nothing changed → "No change".
- The request carries the object's `resourceVersion`, so if the object changed since it was opened, it is refused ("changed meanwhile; press v again") rather than overwriting someone else's change.
- The file the editor opens is private (mode 0600) and deleted as soon as the editor exits, as for Helm values.

**Values that are not text** — a Secret value that is not valid UTF-8, and a ConfigMap's `binaryData` — are not in the file: a comment lists them (`# not shown, binary: keystore.jks (2.1 KiB)`), and they are kept as they are. Deleting or adding a key of that name in the file is refused.

**Web UI.** A ConfigMap's or Secret's detail gets a **Data** tab (it replaces the Secret's **Decoded** tab, showing the same decoded values; read-only mode shows them without editing): one row per key with the key name and a text area for its value, **Add key**, a delete button per row, and **Save…**, which shows the same summary and sends the same request. Binary keys show as read-only rows.

**MCP.** A write tool `edit_data`: `kind` (configmap or secret), `namespace`, `name`, `set` (a YAML mapping of keys to plain-text values) and `remove` (comma-separated keys). It returns the summary of what changed. Read-only hides it.

## Surfaces

- [x] Terminal UI: `v` on ConfigMap and Secret rows (free on those rows; user hotkeys still win)
- [x] `ctrl-p` palette entry "Edit data (keys and values)"
- [x] `draw_help` line and the row hints
- [x] `ctrl-k` explain: the GET, and the PATCH it sends; the nearest kubectl (`kubectl create secret generic ... --dry-run=client -o yaml | kubectl apply -f -` or `kubectl patch`)
- [x] Read-only mode: refused (`denied()`), and in the README `--readonly` list
- [x] Web UI: the Data tab, through `/api/action` with a new verb, refused read-only (`act::writable`)
- [x] MCP tool `edit_data` (write)
- [x] README Features/Keys sections
- [x] Config file: none

## Acceptance criteria

1. A ConfigMap with `a: 1` and a multi-line `app.conf`: `v`, change `a`, save, confirm: only `a` changed (the object's other fields and `app.conf` byte for byte the same).
2. A Secret: `v` shows decoded values; change one, add one, delete one; the summary lists each; after `y`, `x` (decoded view) shows the new data, and the stored values are base64 of what was typed.
3. Save with nothing changed: "No change", no request.
4. Change the object elsewhere (kubectl) while the editor is open, then save: refused as changed meanwhile, nothing written.
5. A Secret with a binary value: it is listed in the comment and unchanged after an edit of another key.
6. Invalid YAML, or a value that is not a string (a list), is refused with the reason; nothing is written.
7. `--readonly`: `v` is refused in the TUI, the Data tab is read-only on the web, and MCP has no `edit_data`.
8. An `immutable: true` ConfigMap or Secret: refused before the editor opens.
9. Unit tests: building the editor text (decoding, binary keys left out, multi-line), reading it back, the change summary, and the patch body.

## Edge cases

- **Numbers and booleans in the file** (`port: 5432`, `debug: true`) are taken as their text (`"5432"`, `"true"`), since ConfigMap and Secret values are strings; as YAML reads them, so an unquoted `1.10` becomes `1.1`. Values that YAML would read as something else are written quoted, so existing values keep their exact text, and the file's header says to quote new ones. A list or a mapping as a value is refused.
- **Key names** must be valid data keys (letters, digits, `-`, `_`, `.`); others are refused with the key named.
- **A Secret's `stringData`** is not used: everything is written to `data`.
- **Service-account token Secrets** are edited like others; the token controller may write them back, which is the cluster's behavior, not podlight's.
- **Values with trailing newlines**: a `|` block keeps one trailing newline and `|-` none; the file uses whichever matches the value, so a value read and saved unchanged stays byte for byte the same.

## Out of scope

- An in-terminal form (the editor handles multi-line values far better)
- Editing other kinds' fields in this way, and `stringData`
- Creating a new ConfigMap or Secret (`:new` covers it)

## Notes

- One request: a JSON merge patch on `data` (and `binaryData` untouched) with `metadata.resourceVersion` set, so the API server refuses it on conflict; removed keys are `null` in the patch.
