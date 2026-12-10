# 51. Xray view: a live tree of a namespace

Status: done · Roadmap: #51 · Branch: `feat/xray`

## Goal

`X` today draws a text tree for one object: what it owns and what its pods use. To find what is broken in a namespace you still open each workload in turn, and from the text you cannot act on a pod or container. The xray view shows every workload of a namespace as one tree, colors each node by health so the broken branch stands out, opens the broken branches by itself, and lets you act on any node with the keys its kind has in its own list (logs, describe, shell...).

## Behavior

**Opening it.**
- `:xray` shows every workload of the current namespace: Deployments, StatefulSets, DaemonSets, CronJobs, and the Jobs, ReplicaSets and Pods that no workload owns.
- `:xray KIND [ns|all]` shows one kind, as roots: `:xray deploy`, `:xray sts demo`, `:xray svc all`. KIND takes the names `:` takes (`deploy`, `deployments`, `sts`, `ds`, `rs`, `job`, `cj`, `svc`, `po`); a kind xray cannot start from is refused with the kinds it can.
- `X` on a row (as today) opens the same view with that one object as the only root, fully open. It replaces the text tree.
- With `all`, the roots are grouped under one node per namespace.

**The tree.** The same relations as today's `X`:
- Deployment → its ReplicaSets that have pods (newest revision first; older ones scaled to 0 are one line) → Pods; StatefulSet, DaemonSet, ReplicaSet, Job → Pods; CronJob → its Jobs → Pods.
- Pod → its containers (init containers included), then the ConfigMaps, Secrets and PVCs it references.
- Under each root, the Services that select its pods, and under each Service the Ingresses that route to it. A Service root lists its Ingresses and the pods it selects.

Each line is the tree prefix, a colored health mark, the kind, the name and a short status:

```
● Deployment web                 3/3 ready
├─ ● ReplicaSet web-7bdcc56bd    revision 4
│  ├─ ● Pod web-7bdcc56bd-5kgbj   Running 1/1
│  │  ├─ ● Container nginx         running, nginx:1.27-alpine
│  │  └─ ● ConfigMap web-config
│  └─ ...
└─ ● Service web                 ClusterIP 10.96.12.4
   └─ ● Ingress web
```

**Health** (the mark's color, using the theme's healthy / warn / error / muted roles):
- Deployment, StatefulSet, DaemonSet, ReplicaSet: all desired replicas ready → healthy; some ready → warn; none ready while some are desired → error.
- Job: complete → healthy; running → muted; failed → error. CronJob: suspended → muted; its newest Job failed → error.
- Pod: running and ready, or succeeded → healthy; pending or running but not ready → warn; a container waiting with a failure reason (CrashLoopBackOff, ImagePullBackOff, ErrImagePull, CreateContainerConfigError and the like), or the pod failed → error.
- Container: running and ready → healthy; waiting or terminated with a failure reason → error; otherwise warn.
- ConfigMap, Secret, PVC: exists → healthy; does not exist → error ("not found"), or muted when the reference is `optional` or the Secret is only an `imagePullSecret` (the kubelet only logs a warning for a missing one); a PVC not bound → warn.
- What is left over is not a problem now: failed or evicted pods of a workload with all its replicas ready (or of a completed Job), and older failed Jobs of a CronJob whose newest Job did not fail, are muted.
- Service: selects no ready pod → error. Ingress: muted (no health of its own).
- A parent whose subtree has problems says so: `● Deployment bad-image  0/2 ready · 4 problems`.

**Open and closed.** On opening, branches with a warn or error node are open down to it, healthy branches are closed to one line. A branch whose problems begin later opens by itself too, unless the user closed it. A view opened with `X` (one root) starts fully open. Under a filter or `ctrl-z` the matches decide what is open: `→` and `enter` do not open or close, `←` goes to the parent.

**Keys:**
- `j`/`k`, `↑`/`↓`, `g`/`G`, page keys: move.
- `→` opens the node under the cursor (on an open node, moves to its first child), `enter` opens or closes it (on a node without children it does what `enter` does in that kind's list); `←` closes it, or on a closed node or leaf goes to its parent. `*` opens every node below the cursor, `ctrl-z` shows only branches with problems (as in lists).
- `/` filters by name and kind; a match keeps its ancestors so the tree still reads.
- On a node, the keys its kind has in its own list: `d` describe, `y` YAML, `e` edit, `l` logs (pods, containers, workloads), `s` shell (pods and containers), `ctrl-d` delete, `o` owner, `U` pods that use it, `E` events, and the rest. A container node acts on that container. Every key goes through the same `denied()` checks.
- `Y` copies the node's name, `ctrl-s` saves the whole tree (every node, with statuses and health words) as text, `ctrl-r` reloads, `esc` goes back. Sorting keys do nothing: the tree keeps its order.

**Live.** The view lists again every 5 seconds while it is on top (the tree is many lists joined, so it polls, as lists that cannot be watched do). Open and closed nodes, the cursor (by node identity) and the filter stay as they are; a node that is gone moves the cursor to its parent. The title shows `every 5s`.

**Loading and errors.** "Loading..." until the first answer. A kind the user cannot list (401, 403, or not served: 404) is left out, and the title says which (`no access: secrets`); missing Secret references are then muted instead of errors, since they cannot be checked, and objects whose owner kind could not be listed become roots. Any other failure (a timeout, a 500), and pods that cannot be listed, is an error for the whole view.

## Surfaces

- [x] Terminal UI: `:xray [KIND] [ns|all]`; `X` opens the view; the keys above (`→`, `←`, `*` are new in this view only; hotkeys and plugin keys still win)
- [x] `ctrl-p` palette: "Xray: every workload of this namespace as a tree" (`:xray`), and in the view its node's actions, as for a row
- [x] `draw_help` line: `:xray [kind] [ns|all]`, and the tree keys
- [x] `ctrl-k` explain: the list requests it sends (pods, replicasets, deployments, statefulsets, daemonsets, jobs, cronjobs, services, ingresses, configmaps and secrets as metadata only, PVCs), and `kubectl get deploy,sts,ds,rs,job,cj,po,svc,ing -n NS` with `kubectl get cm,secret,pvc -n NS`
- [x] Read-only mode: nothing new; node actions are the existing ones with their checks
- [x] Web UI: an **Xray** page (`GET /api/xray?kind=&ns=` returns the tree as JSON with health): a tree with open/close, the same colors and problem counts, a kind picker, live every 5s while shown; clicking a node opens the object's panel as clicking a row does. The Relations tab keeps its text tree. Its explain is the same as the TUI's.
- [x] MCP: an `xray` tool (namespace, optional kind and name) returning the tree as text with a health word on each line, so an agent can find what is broken in one call. Read-only.
- [x] README Features and Keys sections, and the web and MCP lines
- [x] Config file: none

## Acceptance criteria

On kind (namespaces `broken`, `demo`, `default`):

1. `:xray` in `broken`: `Deployment bad-image` is red with its problem count, open down to the pods and their `ErrImagePull`/`ImagePullBackOff` containers; `Job fails` is red.
2. `:xray` in `default`: `Deployment web` is green and closed; `→` opens it, `←` closes it.
3. `:xray deploy all`: one node per namespace, each with its Deployments.
4. On a pod node `l` shows its logs and `d` describes it; on a container node `s` opens a shell in that container; `ctrl-d` on a pod asks to delete that pod.
5. `kubectl scale deploy web --replicas 5`: within about 5 seconds the new pods appear under the open ReplicaSet; the cursor and open nodes stay.
6. A pod referencing a ConfigMap that does not exist (a test manifest): the ConfigMap node is red "not found" and the pod's branch opens.
7. `ctrl-z` leaves only the `bad-image` and `fails` branches in `broken`.
8. `X` on `Deployment web` in `:deploy` opens the view with only `web`, fully open.
9. `--readonly`: `ctrl-d` and `s` on nodes are refused as in lists.
10. Web UI: the Xray page shows the same tree for `broken` with the same colors; clicking a pod opens its panel.
11. MCP `xray` for `broken` names the failing pods and the reason.
12. Unit tests: building the tree from listed objects (ownership, Services by selector, Ingress backends, missing references), the health rules, problem counts, opening only unhealthy branches, keeping open nodes and the cursor across a reload.

## Edge cases

- A Job owned by a CronJob, and a ReplicaSet owned by a Deployment, are not roots; a Pod with an owner xray does not know (a custom controller) is listed as a root, with its owner's kind and name in its status.
- One Service selecting the pods of several workloads appears under each of them.
- Several thousand pods (`:xray all` on a big cluster): only the lines on screen are drawn; the tree is built off the UI thread on each poll.
- Two nodes with the same kind and name in different branches (a ConfigMap used by several pods) are different nodes: open/closed and the cursor are kept per path, not per object.
- A Secret's data is never read: Secrets are listed as metadata only.
- A node removed while its describe or logs view is open: that view shows its own error as today.

## Out of scope

- Custom resources and their controllers (Argo Rollouts, operators): their pods appear as roots with an unknown owner.
- HorizontalPodAutoscalers, PodDisruptionBudgets, NetworkPolicies, ServiceAccounts and RBAC in the tree.
- Nodes (where pods run) as a level of the tree.
- Watching instead of polling.

## Notes

- `src/xray.rs` lists the collections (`fetch`), builds a tree of typed nodes (kind, namespace, name, health, status, problems, children) for one or many roots (`build`), and renders it as text with `[warn]`/`[error]` words (`render_text`). `relations::xray` (the web Relations tab, the MCP `relations` tool) now renders from it. The TUI view (`src/app/tree.rs`) is a table whose rows are the tree's visible lines, so filter, the cursor, the mouse and row actions work as in lists.
- ConfigMaps and Secrets are listed with `Accept: application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1`, so no data is fetched.
- Node actions reuse the row actions: a node gives its kind's `Resource` and a `Row` (namespace, name), and the key goes to the same handler a list row uses.
