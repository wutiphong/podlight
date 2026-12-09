# 47. Several namespaces at once

Status: done · Roadmap: #47 · Branch: `feat/columns-data-namespaces`

## Goal

Lists show one namespace or all of them. Teams often work across a few related namespaces (`shop`, `shop-db`, `shop-jobs`); all namespaces is too much and one is too little. This lets a list show a chosen set of namespaces together.

## Behavior

A namespace argument may be a comma-separated list: `:pods shop,shop-db`, `:deploy shop,shop-db,shop-jobs`, `:workloads a,b`, `-n shop,shop-db` on the command line, and the `ns` command / namespace switching with the same text.

- The list fetches each namespace (one Table request per namespace, at the same time) and merges the rows; the `NAMESPACE` column is shown, as for all namespaces.
- The header shows `Namespace: shop,shop-db`, and the view title `pods(shop,shop-db)`.
- Every row action works as today: it uses the row's own namespace.
- A namespace that fails (forbidden, an error) does not hide the others: its rows are left out and the flash names it ("shop-jobs: forbidden"); the list fails only if every namespace fails. A namespace that does not exist is not a failure: the API server lists it as empty, as `kubectl get -n` does.
- Spaces around commas are ignored, duplicates dropped, order kept. At most 20 namespaces; more is refused with a message (use all namespaces instead).
- `0` (all namespaces) and the favorites `1`–`9` replace the set; a favorite may itself be a set (`favorites: ["shop,shop-db"]`).
- Polling backs off on the slowest of the requests, as lists do now.
- The flash about namespaces left out comes when that list changes, not on every poll. `:workloads` names the kind too (`b (statefulsets): forbidden`), since other kinds of that namespace may show.
- Pod warnings (WARN) and pod metrics (CPU, MEM) are read one namespace at a time too, so a user allowed only in those namespaces keeps WARN. CPU and MEM still need node metrics (cluster-wide), as for one namespace.
- Where one namespace is needed (`:new`, the Helm install default, MCP tools on one object), a set in use means its first namespace. Views and MCP tools that take one namespace or all refuse a set given to them.

**Web UI.** The namespace box accepts the same comma-separated text (`shop,shop-db`), typed after its **several…** entry or in Find (`pods shop,shop-db`); the list endpoint takes `ns=a,b` (made plain as above, 400 on a bad one) and answers with the namespaces left out, shown as a message. The dropdown keeps single namespaces, plus the set in use. Pages that take one namespace or all (events, doctor, cost, overview, pulses, Helm, who-can) say so instead of loading.

**MCP.** `list_resources` and `list_workloads` accept a comma-separated `namespace`; both end with the namespaces left out. Tools that take one namespace or all (events, doctor, cost, pulses, Helm, who-can, top) and tools on one object refuse a set; a server started with `-n a,b` uses `a` where one namespace is needed.

## Surfaces

- [x] Terminal UI: `:RESOURCE a,b`, `:workloads a,b`, `-n a,b`, favorites; header and title
- [x] `ctrl-p` palette: nothing new (namespace commands already listed); the help line for `:<resource> [ns]` mentions `a,b`
- [x] `draw_help` line
- [x] `ctrl-k` explain: one `kubectl get ... -n NS` per namespace (kubectl has no multi-namespace flag), and the API request per namespace
- [x] Read-only mode: nothing changes (reads only)
- [x] Web UI: namespace box and `ns=a,b` on the list endpoint
- [x] MCP: comma-separated `namespace` in `list_resources` and `list_workloads`
- [x] README Features/Keys sections
- [x] Config file: favorites may hold a set (documented)

## Acceptance criteria

1. On kind with pods in `default` and `kube-system`: `:pods default,kube-system` lists both, with a NAMESPACE column; `l`, `d`, `ctrl-d` on a row act on that row's namespace.
2. `:pods default,nope`: rows of `default` (a missing namespace lists as empty). A namespace that fails (unit test with a failing list) is named in the flash while the others show.
3. When every namespace fails, the error view names each.
4. `0` then `:pods default, kube-system , default`: the set is `default,kube-system`.
5. 21 namespaces: refused with a message.
6. `-n default,kube-system` at start-up: the first list shows both.
7. `:workloads default,kube-system` works the same way.
8. Web: `ns=default,kube-system` lists both; Find `pods default,kube-system` opens it.
9. MCP: `list_resources` with `namespace: "default,kube-system"` lists both.
10. Unit tests: parsing the set (spaces, duplicates, order, empty parts, the cap) and merging rows with one namespace failing.

## Edge cases

- **Sorting and filtering** apply to the merged rows as one table.
- **Marked rows across namespaces**: bulk actions already carry each row's namespace.
- **Cluster-scoped resources** (`:nodes a,b`): the set is ignored, as a single namespace is today.
- **Views that take one namespace** (`:events`, `:helm`, `:doctor`, `:cost`): given a set, they open nothing and say "one namespace or all here", rather than quietly showing all namespaces or only the first.
- **A label or field selector** (`/-l`) applies to every namespace's request.

## Out of scope

- Several namespaces in `:events`, `:helm`, `:doctor`, `:cost` and `:pulses`
- A multi-select namespace picker (the dropdown in the web UI, a picker in the terminal)
- Saving a set under a name (favorites cover it)

## Notes

- `ListQuery.namespace` becomes the set (one namespace is a set of one, none is all); `list_table` runs one request per namespace and merges, the same way `workloads::list` merges kinds.
