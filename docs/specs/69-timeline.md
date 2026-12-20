# 69. Timeline: what changed before it broke

Status: done · Roadmap: #69 · Branch: `feat/timeline`

## Goal

"It worked an hour ago." The answer is spread over events, ReplicaSets, Helm revisions and the objects themselves. This puts what the cluster still remembers in one list, in order of time, so the change just before the first failure stands out.

## Behavior

### What is read

Nothing is recorded by podlight: everything comes from what the API server has when the view opens.

| Source | Gives |
|---|---|
| Events | warnings and normal events, with their count and first and last time (`×50 since 10:00`); of a node too, which are kept in `default` |
| ReplicaSets, ControllerRevisions | a new revision of a workload, with the images that changed |
| Managed fields | the last time each writer changed an object, who it was, and the fields it has set (`spec.replicas`, `data.LOG_LEVEL`), which may be more than that change touched; never the values |
| Helm releases | each revision kept: install, upgrade, rollback, its chart and status |
| Argo CD and Flux (#67) | syncs kept in their history |
| Pods | starts, restarts and their exit reason |
| Nodes | condition changes: NotReady, pressure |
| podlight's own history | the changes made from podlight in this context: API requests, `kubectl edit`, and Helm installs, upgrades, rollbacks and uninstalls |

### Terminal UI

- `:timeline [ns|all] [-s 1h]`: the last hour of a namespace by default (`15m`, `6h`, `1d`, `7d`).
- `:timeline` on a selected object, and "Timeline of this object" in the palette: that object, what it owns, the ConfigMaps and Secrets its pods or its template use, and its node. Of a pod, not the pods beside it.
- Newest first, columns TIME, WHAT (change, warning, info), OBJECT, TEXT, BY. A change made from podlight is one row, with its fields. Changes stand out in the accent color and failures in the error color.
- `c` shows only changes, `W` only warnings, `/` filters. `enter` describes the object; `=` diffs the revision a row made with the one before.
- `ctrl-r` reads again. The view does not refresh on its own, so it does not move while it is read.

A box above says how far back each source goes: `events since 13:02 (the cluster keeps them about an hour)`.

### Web UI and MCP

A **Timeline** page and a **Timeline** tab on objects. The read tool `timeline` takes a namespace, or an object, and a window; `why`'s description points to it.

## Surfaces

- [x] Terminal UI: `:timeline`, keys above
- [x] `ctrl-p` palette entries
- [x] `draw_help` line and key hints
- [x] `ctrl-k` explain: each list read
- [x] Read-only mode: only reads
- [x] Web UI: page and tab, `GET /api/timeline`
- [x] MCP tool: `timeline` (read)
- [x] README Features/Keys sections
- [x] Config file options: none

## Acceptance criteria

1. Unit tests for each source, the order, joining an event's repeats into one row, and the window's edges.
2. Unit tests for managed fields: field paths, a status-only writer left out, Secret values and keys' contents never shown.
3. On kind: change a ConfigMap, then set an image that does not exist, then roll back. The timeline shows the three changes with who made them, and the failures between them in the right order.
4. An object's timeline leaves out another workload's changes in the same namespace.
5. The web page and MCP give the same rows.

## Edge cases

- **Only the last change by each writer is known** from managed fields: two edits with the same tool show once. The box says so.
- **Writers that touch objects all the time** (status updates, leases, endpoints) are left out: only changes outside `status` count, and Leases, Events and EndpointSlices are not read.
- **A deleted object** is gone, with its managed fields; its events may still be there.
- **An object of a kind that is not read** shows its events only, and the box says so.
- **Kinds of one name** in several API groups are told apart: any but the usual one is shown with its group (`Gateway.networking.istio.io`).
- **Clocks**: times are the API server's and the nodes'; rows within a second of each other may be in either order.
- **A source that cannot be read** is named in the box; the others still show.
- **Large namespaces**: objects are read as metadata only, and at most 2,000 rows are kept, the newest; the box says when some were left out.

## Out of scope

- Recording changes while podlight runs, or keeping them on disk.
- Reading audit logs.
- Custom resources other than Gateways, HTTPRoutes, ScaledObjects, Certificates and the GitOps objects: their events show, their changes do not.
- Guessing the cause: the order is shown, the conclusion is the reader's.
