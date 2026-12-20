	# 66. What a drain would do, before it starts

Status: approved · Roadmap: #66 · Branch: `feat/k8s-1.38-and-drain-check`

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
✖ Drain of worker-2 would stop: 2 of 14 pods cannot be evicted now

✖ refused      shop/db-0             PodDisruptionBudget db allows 0 disruptions (2 of 2 needed are healthy)
✖ lost         shop/debug            no controller: nothing recreates it
! data         shop/cache-7f9…       emptyDir "cache" is deleted with the pod
! down         shop/web              its only ready pod is here: down until the new one is ready
! no room      shop/api-6c…          needs 2 CPU; the most free on another node is 1.2 (worker-1)
  stays        3 DaemonSet pods, 1 static pod
```

### The checks

Pods are sorted as the drain sorts them: DaemonSet and static pods stay, every other pod on the node is evicted.

| Finding | Level | When |
|---|---|---|
| `refused` | error | the Eviction API would refuse the pod now (below) |
| `lost` | error | the pod has no controller and has not finished |
| `local data` | error | it mounts a PersistentVolume that only this node can use, so its replacement cannot start elsewhere |
| `no room` | warn | no other node would take its replacement (below) |
| `down` | warn | every ready pod of its controller is on this node |
| `data` | warn | it has an `emptyDir` volume; its content is deleted |

**Refused** follows the API server's eviction code (read at v1.38.0):

1. A pod that is Pending, finished or already being deleted is never refused.
2. A pod selected by more than one PodDisruptionBudget is always refused.
3. A pod that is not ready is let go when its budget has `unhealthyPodEvictionPolicy: AlwaysAllow`, or when enough pods are healthy (`currentHealthy >= desiredHealthy`, and `desiredHealthy` above 0).
4. Otherwise each pod uses one of the budget's `disruptionsAllowed`. With 3 pods here and 1 allowed, the finding is for the budget: `1 of 3 can go now; drain again once its replacement is ready`.

**No room** looks at the other nodes for each pod that has a controller, with the checks of "why not running" (`node_misfits`): cordon, taints, node selector, required node affinity, and free CPU, memory and pod slots from requests. The pods are placed one after another, the largest first, and each takes its room, so ten pods are not promised the same free CPU.

### Web UI

More… → **Drain** shows the same report above its confirm. The confirm button stays usable.

### MCP

A read tool, `drain_check` (argument: node), returns the verdict, the findings and the checks that could not run. The description of the node tool tells the agent to call it before a drain.

## Surfaces

- [ ] Terminal UI: `n` opens the view; `enter`, `ctrl-r`, `Y`, `ctrl-s` and `/` in it
- [ ] `ctrl-p` palette: the node's Drain entry opens the view
- [ ] `draw_help` line and key hints
- [ ] `ctrl-k` explain: pods of the node, all pods, nodes and budgets, and `kubectl drain NODE --ignore-daemonsets --delete-emptydir-data --force --dry-run=server`
- [ ] Read-only mode: the check is allowed, the drain refused as today
- [ ] Web UI: `GET /api/drain`, the report in the confirm, explain
- [ ] MCP tool: `drain_check` (read)
- [ ] README Features/Keys sections
- [ ] Config file options: none

## Acceptance criteria

1. Unit tests for `refused`, one for each rule above, with an empty selector (selects every pod of the namespace) and a missing one (selects none).
2. Unit tests for `lost`, `local data`, `data` and `down`, and for what stays.
3. Unit tests for `no room`: a taint, a node selector, two pods competing for one free place, and a cluster with one node.
4. On a kind cluster with three nodes: a budget that allows none, a budget that allows one of two pods, a bare pod, an `emptyDir` pod and a pod too large for the other nodes each show their finding. The drain then refuses exactly the pods the report said.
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
