	# 66. What a drain would do, before it starts

Status: done · Roadmap: #66 · Branch: `feat/k8s-1.38-and-drain-check`

## Goal

`n` on a node cordons it and evicts its pods after one yes/no question. What goes wrong is found out afterwards: a PodDisruptionBudget refuses, a pod nothing recreates is gone, data in an `emptyDir` is lost, or the pods have nowhere to go. The check says so first, from reads only.

## Behavior

### Terminal UI

- `n` on a node opens a **Drain NODE** view instead of asking at once. It shows `Checking...` and then the report. `ctrl-r` checks again.
- `enter` in the view asks `Drain node NAME? ...` as today, with the counts from the report (`2 pods will be refused, 1 is lost for good`). The drain itself does not change.
- Nothing is ever blocked: the user may drain in spite of the report.
- In read-only mode the report opens, and `enter` is refused.

The report starts with a verdict, then the findings, worst first, then what stays:

```
✗ A drain of worker-2 would stop: 1 of 14 pods cannot be evicted now
    checked 14:02:11

✗ refused     shop/db-0        PodDisruptionBudget db allows no disruption (2 healthy, 2 needed)
✗ lost        shop/debug       no controller: nothing recreates it
▲ no room     shop/api-6c…     no node takes its replacement now (worker-1: needs 2 CPU, 1.2 free)
▲ down        shop/web         its only ready pod is here: the Deployment is down until a new one is ready
▲ data        shop/cache-7f9…  temporary volume cache is deleted with the pod

  stays: 3 DaemonSet pods, 1 static pod
```

### The checks

Pods are sorted as the drain sorts them: DaemonSet and static pods stay, every other pod on the node is evicted.

| Finding | Level | When |
|---|---|---|
| `refused` | error | the Eviction API would refuse the pod now (below) |
| `in turns` | warn | a budget lets only some of its pods here go at a time (rule 4) |
| `lost` | error | the pod has no controller and has not finished |
| `local data` | error | it mounts a PersistentVolume that only this node can use, so its replacement cannot start elsewhere |
| `no room` | warn | no other node would take its replacement (below) |
| `down` | warn | every ready pod of its workload is on this node, and no budget keeps one of them |
| `data` | warn | it has an `emptyDir` volume; its content is deleted |

**Refused** follows the API server's eviction code (read at v1.38.0):

1. A pod that is Pending, finished or already being deleted is never refused.
2. A pod selected by more than one PodDisruptionBudget is always refused.
3. A pod that is not ready is let go when its budget has `unhealthyPodEvictionPolicy: AlwaysAllow`, or when enough pods are healthy (`currentHealthy >= desiredHealthy`, and `desiredHealthy` above 0).
4. Otherwise each pod uses one of the budget's `disruptionsAllowed`. With none allowed every pod is refused. With 3 pods here and 1 allowed, the finding is `in turns`, for the budget: the rest may be refused until the replacements are ready. It is not certain, as a refused eviction is asked again for a second or two, and a quick replacement is enough.

**No room** looks at the other nodes for each pod that has a controller, with the checks of "why not running" (`node_misfits`): cordon, taints, node selector, required node affinity, and free CPU, memory and pod slots from requests. The pods are placed one after another, the largest first, and each takes its room, so ten pods are not promised the same free CPU.

### Web UI

More… → **Drain** shows the same report above its confirm. The confirm button stays usable.

### MCP

A read tool, `drain_check` (argument: node), returns the verdict, the findings and the checks that could not run. The description of the node tool tells the agent to call it before a drain.

## Surfaces

- [x] Terminal UI: `n` opens the view; `enter`, `ctrl-r`, `Y`, `ctrl-s` and `/` in it
- [x] `ctrl-p` palette: the node's Drain entry opens the view
- [x] `draw_help` line and key hints
- [x] `ctrl-k` explain: pods of the node, all pods, nodes and budgets, and `kubectl drain NODE --ignore-daemonsets --delete-emptydir-data --force --dry-run=server`
- [x] Read-only mode: the check is allowed, the drain refused as today
- [x] Web UI: `GET /api/drain`, the report in the confirm, explain
- [x] MCP tool: `drain_check` (read); in read-only mode the web UI shows a **Drain check** button instead of More… → Drain
- [x] README Features/Keys sections
- [x] Config file options: none

## Acceptance criteria

1. Unit tests for `refused`, one for each rule above, with an empty selector (selects every pod of the namespace) and a missing one (selects none).
2. Unit tests for `lost`, `local data`, `data` and `down`, and for what stays.
3. Unit tests for `no room`: a taint, a node selector, two pods competing for one free place, and a cluster with one node.
4. On a kind cluster with three nodes: a budget that allows none, a budget that allows one of two pods, a bare pod, an `emptyDir` pod and a pod too large for the other nodes each show their finding. The drain then refuses every pod the report called `refused`, and no other except those `in turns`.
5. The web page and the MCP tool give the same findings.
6. With `--readonly` the report opens and the drain is refused in the terminal UI, the web UI and MCP.
7. A user who may not list PodDisruptionBudgets gets the other checks, and a verdict that says it is incomplete.

## Edge cases

- **The cluster changes between the report and the drain**: the report has the time it was made, and the drain still reports what was refused. It is not checked again on `enter`.
- **A check that could not read** (forbidden, timeout): named in the report, and the verdict never says the node is clear.
- **The budget's status is behind its spec** (`observedGeneration` lower than `generation`): the API server refuses evictions then, and so does the report.
- **A controller that no longer exists**: the pod counts as having one, since the garbage collector removes it shortly anyway.
- **A finished pod**: evicted without a finding.
- **A cluster autoscaler** may add a node for a `no room` pod: hence a warning, and the text says `no node now`.
- **Several marked nodes**: `n` takes the node under the cursor, as today.
- **A big cluster**: one list of all pods, as "why not running" does; the drain view is opened on request and does not refresh on its own.

## Out of scope

- Pod anti-affinity, topology spread and volume zones in `no room`. The report says it counts requests and node rules only.
- A drain that waits and tries again until the node is empty, a grace period, or leaving out bare pods.
- Asking the API server with dry-run evictions: they are write requests, need the permission to evict, and would fill the history.

## Notes

- API calls: pods of all namespaces, nodes, `policy/v1` PodDisruptionBudgets of all namespaces, and the PersistentVolumeClaims and PersistentVolumes that the node's pods mount.
- The fit check uses `pod_requests`, so #65 (requests of the whole pod) goes first on the branch.
