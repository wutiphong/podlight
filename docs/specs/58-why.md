# 58. Why a pod is not running

Status: done · Roadmap: #58 · Branch: `feat/troubleshoot`

## Goal

When a pod is Pending, crash-looping or not Ready, the answer is spread over its status, its events, the scheduler's message, the nodes' free capacity, its previous logs and the objects it refers to. Today the user reads describe, events and logs and puts it together. This puts it together for them: one view that says what is wrong, shows the evidence, and points at the key that fixes it. AI agents get the same through MCP.

## Behavior

### What is checked, for a pod

Each check that finds something gives a **finding**: a one-line title, the evidence (status fields, event messages, numbers), and a next step when there is one. They are ordered by what blocks the pod first.

1. **Pending, not scheduled.**
   - The scheduler's last `FailedScheduling` event message, as it is: `0/3 nodes are available: 1 Insufficient cpu, 2 node(s) had untolerated taint {...}`.
   - Worked out from the nodes:
     - for each node, its free CPU and memory (allocatable minus the requests of the pods on it that are not finished), against the pod's requests;
     - taints the pod does not tolerate;
     - a `nodeSelector` or required node affinity it does not match;
     - cordoned (unschedulable) nodes.
   - It ends with one line per node, e.g. `kind-worker: needs 2 CPU, 0.4 free`. The number of nodes listed is capped at 20, the rest summed.
   - Pod (anti-)affinity, topology spread and host ports are not worked out per node: a node that passes the checks above says `fits, as far as podlight checks`, and the scheduler's message tells the rest.
   - A PersistentVolumeClaim of the pod that is not Bound: its phase, its storage class, and whether that class exists. A claim whose class binds `WaitForFirstConsumer` is left out while the pod is not scheduled: it binds once the pod has a node.
2. **Scheduled, containers not created.**
   - `CreateContainerConfigError` naming a ConfigMap or Secret, or a key in one, that does not exist (checked against the API, so `not found` versus `key missing` is said).
   - A volume that will not mount (`FailedMount` and `FailedAttachVolume` events).
3. **Images.** `ErrImagePull` or `ImagePullBackOff`: the kubelet's message. When it says not found, unauthorized or denied, it adds the pod's `imagePullSecrets` and whether each one exists.
4. **Crashes.** A container restarting or in `CrashLoopBackOff`:
   - the last termination's reason, exit code and when it happened;
   - `OOMKilled` with the memory limit, and the last memory reading when metrics-server has one;
   - exit codes with a common meaning are named (1 application error, 126/127 command not found or not executable, 137 killed, 139 segfault, 143 terminated);
   - the last 20 lines of the log of the run that ended: while the container waits to restart the kubelet still serves that run as the current log (`--previous` would be the run before), so the current log is read then, and `--previous` once it runs again.
   - An init container still running while the pod is Pending is said too (`Waiting for init container X`).
5. **Not Ready.** Readiness or liveness probe failures from `Unhealthy` events, with the probe (path, port, command) and how often it failed.
6. **Stuck terminating.** `deletionTimestamp` (which the API server sets to the deletion time plus the grace period) more than a minute past: the finalizers still on it, and whether its node is NotReady. While a pod is being deleted only this is checked, since its containers stopping is expected; within the minute it says `Terminating, within its grace period`.
7. **Finished badly.** `Failed`/`Evicted` with `status.reason` and `status.message` (for example, the node was low on ephemeral storage).

When nothing is found: `Nothing wrong found: Running, 2/2 ready, 0 restarts`.

### For a workload

On a Deployment, StatefulSet, DaemonSet, ReplicaSet or Job:

- its rollout state: `Progressing=False` (`ProgressDeadlineExceeded`), replicas wanted against ready, and a Job's `BackoffLimitExceeded` or deadline;
- pods that could not be created: `FailedCreate` events on it or on its ReplicaSet, for example a ResourceQuota or LimitRange refusal, an admission webhook denial, or a missing ServiceAccount;
- then the checks above for each of its pods that is not Ready, at most 5. When there are more, the title says how many.

### Terminal UI

- `!` on a pod row, a workload row (the kinds above), in a pod's containers view, or on a doctor finding about one of those kinds opens a text view titled `Why(pod/web-7d9c)`. Lines are wrapped, since event messages are long.
- Each finding is a block: the title in the warning or error color, then its evidence indented, then `→ next step`. Next steps name podlight's keys, for example:
  - `R` to raise the memory limit;
  - `l` for the log, `p` for the previous container's;
  - `:events`;
  - `u` to roll back a Deployment whose new pods crash.
- The view loads once. `ctrl-r` checks again.
- `!` is free in tables; user hotkeys and plugin keys still win.

### Web UI

Pods and the workload kinds above get a **Why** tab with the same findings: the title in color, the evidence, and the next step written for the page (its button names instead of keys).

### MCP

A new read tool, `why`, with arguments kind, namespace and name. It returns the findings as text, then as JSON (object, check, title, severity, evidence lines, next step naming MCP tools). Its description tells agents to call it first when a pod or workload is unhealthy.

## Surfaces

- [x] Terminal UI: `!` and `ctrl-r` in the view.
- [x] `ctrl-p` palette: "Why is it not running" on those rows.
- [x] `draw_help`: `!`.
- [x] `ctrl-k` explain: the requests made (the pod, its events, the nodes and their pods, the PVCs, ConfigMaps and Secrets named, the previous log), and the kubectl commands that show the same, e.g. `kubectl describe pod`, `kubectl get events --field-selector involvedObject.name=...`, `kubectl logs --previous --tail 20` and `kubectl describe nodes`.
- [x] Read-only mode: it only reads. It reads whether a named Secret and key exist, but never shows their values.
- [x] Web UI: the Why tab and its endpoint `GET /api/why`.
- [x] MCP: `why` (read).
- [x] README: Features and Keys.
- [x] Config file: none.

## Acceptance criteria

1. Unit tests on each check, from fixtures (pods, events, nodes):
   - free capacity per node, counting only unfinished pods;
   - untolerated taints;
   - an unmatched node selector or affinity;
   - an unbound PVC;
   - a missing ConfigMap compared with a missing key;
   - an image pull with a missing pull secret;
   - OOMKilled with the limit;
   - exit-code names;
   - probe failures;
   - stuck termination with finalizers;
   - evicted;
   - the "nothing wrong" line;
   - a workload's `FailedCreate` quota event.
2. On kind, each of these pods gives the expected first finding:
   - requests of 100 CPU;
   - a nodeSelector no node has;
   - a ConfigMap that does not exist;
   - an image tag that does not exist;
   - a command that exits 1;
   - a 20Mi limit with a process that allocates more;
   - a readiness probe on a closed port;
   - a pod with a finalizer, then deleted;
   - a Deployment in a namespace whose ResourceQuota is full.
3. The web Why tab and the MCP `why` tool give the same findings as the TUI for those pods.

## Edge cases

- **A container whose log is gone** (an evicted pod, a node shut down or lost, `ContainerStatusUnknown`): its log is not read. A log read that gets no answer in 10 s (a kubelet that cannot be reached) is given up, and the finding says so.
- **No permission to list nodes** (a namespace-scoped user): the Pending check gives the scheduler's message only, and says the per-node numbers need permission to list nodes.
- **No permission on Secrets**: `cannot check Secret x: forbidden`, and the check goes on.
- **Events are gone** (kept about an hour by default): findings that need them say `no recent events`, and the status checks still run.
- **Many pods on many nodes**: the pods of all nodes are listed once with a field selector on `spec.nodeName` set and phases not finished, not node by node.
- **Init containers** are checked like containers, and named as init containers.
- **Several reasons at once**: all are listed, the first by the order above.

## Out of scope

- Fixing anything by itself; it points at the key that does.
- Reading application logs beyond the previous container's last 20 lines.
- Network reachability, which is #62.

## Notes

- Doctor already flags `pending`, `oom-killed`, `container-failing` and `not-ready` on its list. This view explains one object in depth, and doctor's details pane can say `! for why`.
- The scheduler's message format changes between Kubernetes versions, so it is shown as it is rather than parsed; the per-node numbers are worked out by podlight.
