# 55. Autocomplete at the `:` prompt

Status: done · Roadmap: #55 · Branch: `feat/autocomplete`

## Goal

The `:` prompt completes only a command's first word, and only to the first match. `:theme` also completes a theme name. Everything else must be typed in full and spelled right: namespaces, contexts, `:xray` kinds, `on`/`off`, `who-can` verbs. This feature shows every candidate in a list under the prompt as you type, for the command and for its arguments, and fills one in with `tab`.

## Behavior

### The list

- While the `:` prompt is open, a box under it lists up to 8 candidates for the word being typed. Each row is the candidate and a short note in muted text: `command`, `resource`, `alias → pods kube-system`, `namespace`, `context`, `theme`, `kind`.
- A candidate that is exactly the typed text comes first (`po`, pods' short name). Then come those that start with it, in their natural order, then those that contain it anywhere. Matching ignores case.
- The first candidate is highlighted, and the rest of it shows in dim text after the cursor, as the single suggestion does today.
- With nothing typed yet for a word, the list shows the first 8 for that position. With no candidate (free text, an unknown command), there is no box.
- The list never covers the prompt. When the screen is too short, it shows fewer rows.

### Keys

- `tab` fills in the highlighted candidate and a space after it, so the next word's list opens at once. A word nothing completes after gets no space.
- `shift-tab` and `tab` again before typing more move the highlight down and up the list, filling each in, as a shell's menu completion does.
- `→` at the end of the input fills in the highlighted candidate without a space, as today.
- `↑`/`↓` keep walking the command history, as today. The list follows what the history fills in.
- `enter` runs the input as typed. It does not take the highlighted candidate, so `:po` + `enter` still opens pods, as today.
- `esc` closes the prompt, as today.

### What completes

The first word:
- built-in commands
- config aliases
- resources (plural, singular and short names), with CRDs once discovery has finished

Arguments, by command:

| Command | Word 2 | Word 3+ |
|---|---|---|
| any resource, `events`, `warnings`, `helm`, `workloads`, `doctor`, `overview`, `pulses`, `cost` | a namespace or `all` | — |
| `xray` | a root kind (each by its first short name, else its plural: `deploy`, `sts`, `ds`, `rs`, `jobs`, `cj`, `svc`, `po`) or a namespace or `all` | after a kind: a namespace or `all` |
| `ctx` / `contexts` | a context name, or `add` | — |
| `theme` / `themes` | a theme name | — |
| `mouse` | `on`, `off` | — |
| `web` | `stop` | — |
| `mcp` | `ro`, `stop` | — |
| `who-can` / `can` | a verb (`get`, `list`, `watch`, `create`, `update`, `patch`, `delete`, `deletecollection`, `impersonate`, `*`) | word 3: a resource; word 4: a namespace or `all` |

- In a namespace set (`:pods shop,shop-db`), the word after the last comma completes as a namespace on its own.
- Where several namespaces are allowed (resources, `workloads`), the namespaces already in the set are left out. `events`, `helm` and the other commands take one, so they get no set, as when they run.
- After a context switch, the namespaces are the new cluster's: the list read before is dropped, and so is a reply from the old cluster.
- The contexts are read from the kubeconfig when the prompt opens, not on every frame.
- An alias completes its own first word. Its arguments complete as those of the command it expands to.

### Namespaces

- The namespace candidates are the cluster's namespaces, from one `GET /api/v1/namespaces` (metadata only) when the prompt opens. It is reused for 30 seconds and read again after that.
- Until the list arrives, and if it is refused (403), the candidates are the namespaces visited and the favorites, so it works without list permission.

## Surfaces

- [x] Terminal UI: the list box, `tab`/`shift-tab`/`→`, and the namespace read.
- [x] `ctrl-p` palette: none. The palette already lists commands.
- [x] `draw_help`: one line in the help about `tab` completing at the `:` prompt.
- [x] `ctrl-k` explain: none. It is not a view; the namespace read is the one `:ns` already shows.
- [x] Read-only mode: nothing to refuse.
- [x] Web UI: none in this item (its command box and palette are their own). Perhaps later.
- [x] MCP: none. Agents call tools with full names.
- [x] README: the Keys section (prompt keys) and a line under Features.
- [x] Config file: none.

## Acceptance criteria

1. Unit tests for candidates:
   - `:dep` gives `deployments` (resource) first.
   - `:ns` lists commands and resources starting with `ns` before those that only contain it.
   - `:pods k` gives namespaces starting with `k`, and `all` when typing `a`.
   - `:pods shop,s` gives namespaces with `s`, without `shop`.
   - `:xray d` gives `deploy` and `ds` (kinds) before namespaces starting with `d`.
   - `:xray deploy ` gives namespaces.
   - `:ctx ` gives the kubeconfig's contexts and `add`.
   - `:theme n` gives `nord`.
   - `:mouse o` gives `on`, `off`.
   - `:who-can del` gives `delete`, `deletecollection`, and `:who-can delete po` gives `pods`.
   - An alias `sys: pods kube-system` completes as `sys`, and `:dp ` (with `dp: deployments`) gives namespaces.
   - Free text (`:new` arguments, the third word of `:pods`) gives nothing.
2. Unit tests for the keys: `tab` fills in and adds a space, `tab` again moves to the next candidate, `shift-tab` back, `enter` runs the typed text, `↑` still walks history.
3. On kind:
   - `:` shows the list.
   - `:po` + `tab` + `tab` fills in `pods ` then the next candidate.
   - `:pods ` lists the cluster's namespaces, including one created after podlight started (after 30 s).
   - `:xray dep` + `tab` + `de` + `tab` gives `xray deploy demo`.
   - In a narrow 20-row terminal the box shows fewer rows and the prompt stays visible.

## Edge cases

- Hundreds of namespaces or resources: only 8 rows show. Typing narrows them, and the order is stable, so `tab` steps through the same order each time.
- A context name with characters that are awkward to type (`arn:aws:eks:...`): substring matching finds it from any part, `eks` for example.
- The namespace read fails for a reason other than 403 (timeout): the fallback list, without an error flash. The prompt is not the place for one.
- The input has a space at the end: completion is for the next (empty) word.
- `:` followed by `!` or other text that is not a command: no list.

## Out of scope

- Completing object names (`:pods kube-system coredns-…`): commands do not take object names.
- Completion in the `/` filter, the jq prompt and the action forms.
- Fuzzy matching beyond prefix and substring (the `ctrl-p` palette has fuzzy).
- The web UI's command box.

## Notes

- `command_suggestion` becomes `completions(&input) -> (word_start, Vec<Candidate>)`. The ghost text, the box and `tab` all use it.
- The cycling state (the highlighted index, the text before the first `tab`, and what `tab` filled in) is kept in `App::cmd_cycle`. It counts only while the input is still what `tab` left there, so typing starts over.
- The candidates come from `complete::Sources` (aliases, resources, namespaces, contexts), so they are unit tested without a cluster. The contexts are read from the kubeconfig only when the command is `:ctx`, as completion runs on every frame the prompt is open.
- The namespace list is fetched with the metadata-only list that `:ns` uses, through `App::spawn`, and kept with its time.
