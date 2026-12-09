# 49. Live lists with the watch API

Status: done · Roadmap: #49 · Branch: `feat/watch`

## Goal

Lists refresh by listing the whole collection again every 2 seconds or more (backing off when a list is slow). A change shows up late, and a namespace with thousands of objects costs one large response per refresh for podlight and for the API server. Watching the list instead (`kubectl get -w`) shows each change as it happens and sends only what changed.

## Behavior

**Terminal UI.** A resource list (`:pods`, `:deploy`, any CRD, a namespace set, label or field filters) loads as today, then watches from the list's `resourceVersion`:

- Each event changes one row: ADDED inserts it where the server would list it (by namespace and name; workloads by kind first), MODIFIED replaces its cells, DELETED removes it. Sorting, the filter, marks and the cursor stay as they are (the cursor stays on its object; a deleted row moves it to the next one).
- The events come as Table rows (the same `Accept: application/json;as=Table` request with `watch=1`), so every kind, CRDs included, keeps kubectl's columns with no per-kind code.
- **AGE** is worked out locally from each row's creation time on every tick, so it keeps counting (only where the cell already reads as the age since creation: a CRD's Age column may come from another field; a clock behind the API server's shows `0s`). Other relative times the server writes into cells (a Job's DURATION, a CronJob's LAST SCHEDULE) change when the object does, and at each resync.
- **Resync:** the list is fetched again every 5 minutes, and whenever the watch ends: the server closes it (`timeoutSeconds`, about 5 minutes), the connection drops, or the server answers 410 Gone (the version is too old). The rows are replaced in place, as a poll does now. After a dropped connection the title shows `reconnecting` and it tries again after 1s, then 2s (listing again every 2s while the API server cannot be reached).
- Bookmarks (`allowWatchBookmarks=true`) are asked for, so the server can keep a quiet watch open; each new watch starts from a fresh list.
- **Decorations stay polled** (one events list at a time; a failed refresh keeps the last WARN counts): CPU/MEM (metrics-server has no watch, and its 5s samples are applied as they come) and the pod WARN column (warning events, cached 30s) are refreshed on their own every 5s and applied to the rows, without listing again.
- **Several namespaces** (`:pods a,b`): one watch per namespace. **`:workloads`:** one watch per kind (and per namespace of a set).
- **Only the view on top watches.** A list that another view covers stops its watch, and when it is on top again it lists again and watches. At most one list's watches run at a time.
- **Header:** the list's title shows `live` while watching, `reconnecting` after a drop, or `every Ns` when it polls. `ctrl-r` lists again at once (and restarts the watch).
- **Falls back to polling, as today:** for a resource whose discovery verbs lack `watch`, when the server does not send Table watch events (older servers, some aggregated APIs: the first event is not a Table), after 3 failed watches in a row (with a flash saying why; `ctrl-r` tries watching again), and for every list when the config has `watch: false`. The built-in resources podlight knows before discovery answers allow `watch`.

Views that are not resource lists (events, Helm releases, doctor, cost, overview, metrics) keep polling as they do now.

## Surfaces

- [x] Terminal UI: no new keys; `ctrl-r` lists again and tries watching again. The title shows the mode.
- [x] `ctrl-p` palette: nothing new
- [x] `draw_help` line: the `ctrl-r` line says lists are live
- [x] `ctrl-k` explain: the list request plus the watch request (`GET ...?watch=1&resourceVersion=RV&allowWatchBookmarks=true&timeoutSeconds=300`, one per namespace of a set), and `kubectl get KIND -w`
- [x] Read-only mode: nothing changes (reads only)
- [x] Web UI: the resource list page watches too, through a server-sent event stream `GET /api/list/watch?res=&ns=`. The server lists, watches and keeps the rows, and sends the whole table as `/api/list` gives it (`table`): after a change at most once a second, and every 5 seconds for AGE and CPU/MEM. Browser and server are on the same machine, so only the API server traffic needed to shrink. `reconnecting` while it retries; `poll` (cannot watch, or `watch: false`) and `failed` make the page poll every 5 seconds as before; a list that cannot be watched is refused with 400. The title shows `● live`. The stream ends when the page leaves the list, unticks auto, is hidden (a tab in the background; it lists again and watches when shown), or the server stops (`Srv::shutdown`). Its explain has the watch entry while the page watches.
- [x] MCP: none. Tools answer once; an agent that wants changes lists again.
- [x] README Features section, keys table, config example, and the "no paging" known limitation in ROADMAP updated
- [x] Config file: `watch: false` turns watching off (lists poll as before)

## Acceptance criteria

On kind:

1. `:pods` shows `live`. `kubectl scale deploy web --replicas 5` in another shell: the new pods appear within about a second, their STATUS changes as they start; scaling down removes them. No full list requests meanwhile (history of requests, or `-v` server log).
2. AGE keeps counting on a quiet list.
3. Sort by name, filter `/web`, mark a row: a change to another pod keeps sort, filter, mark and cursor.
4. Stop the API server's connection (restart the kind control-plane container): the title shows `reconnecting`, then `live` again with the rows right.
5. A watch older than the server's history (simulate a 410 in a unit test): the list is fetched again.
6. `:pods default,kube-system`: changes in both namespaces show.
7. Opening a pod's YAML over the list stops its watch; esc lists again and watches.
8. `watch: false` in the config: lists poll as before, title shows `every 2s`.
9. A resource without the `watch` verb (unit test with discovery verbs): polls.
10. Web UI: the pods page updates live on scale; leaving the page closes the stream (server side: the stream task ends).
11. Unit tests: applying ADDED/MODIFIED/DELETED/BOOKMARK events to a table (keyed by namespace and name, with the NAMESPACE column for all namespaces and sets); local AGE.

## Edge cases

- A MODIFIED event for a row the table does not have (missed while reconnecting): it is added. A DELETED for a missing row: ignored.
- Column definitions in a watch event that differ from the list's (the server changed version): list again.
- An ERROR event other than 410: treated as a dropped watch (backoff, then list again).
- The CPU/MEM and WARN columns on new rows are empty until the next 5s refresh.
- Thousands of events a second (a big rollout): events are applied in batches at most every 100ms, and the screen redraws once per batch.
- A metrics sample (every 5s) relisted a polled pod list to refresh CPU/MEM; a watched one only redraws its columns.
- The config file is read after the first list starts, so whether to watch is asked again when the list answers.
- A context switch, namespace switch, or filter change (`/-l`) ends the watches and starts new ones for the new list; events from an old watch are dropped (the view id and its load number, as lists do now).
- The web UI and the terminal UI each have their own watches.

## Out of scope

- Paging the first list (`limit`/`continue`): a namespace with tens of thousands of objects is still one large first response (ROADMAP known limitation).
- Watching the views that are not resource lists (events, Helm, doctor, cost, overview, relations).
- A watch-driven metrics or events stream.
- Keeping watches alive for lists under the top view.

## Notes

- The watch uses the `stream` client (no read timeout); `timeoutSeconds` is spread over 270–330s, so watches started together do not all end together.
- Code: `src/watch.rs` (the watch request, events, applying them), `src/app/live.rs` (the terminal UI's watches), `src/web/listwatch.rs` (the web stream).
- Row identity: `metadata.namespace` + `metadata.name` from each Table row's `object` (the default `includeObject=Metadata` already gives it).
- RBAC: `watch` needs its own verb; a user allowed `list` but not `watch` gets 403 on the watch, which counts as "cannot watch" and falls back to polling at once (no 3 tries, no retry loop).
