# 65. Kubernetes 1.38

Status: done · Roadmap: #65 · Branch: `feat/k8s-1.38-and-drain-check`

## Goal

Kubernetes 1.38 is out (2026-12-16). Two things it settles are not known to podlight: the metrics API is served as `metrics.k8s.io/v1`, and a pod can set its requests and limits for the whole pod (`spec.resources`, stable in 1.38). Today such a pod counts as having no requests, so the cost report, the node room in "why not running" and the doctor are wrong about it.

## Behavior

### Metrics API version

- podlight asks the cluster which versions it serves (`GET /apis/metrics.k8s.io`) and uses `v1` when it is there, else `v1beta1`. The fields podlight reads are the same in both.
- The answer is kept for the connection. It is asked again after a metrics request answers 404, so a metrics-server upgraded or installed while podlight runs is picked up.
- `ctrl-k` (and the web's kubectl explain) shows the version in use.
- Without the API, the message stays `metrics-server is not installed (metrics.k8s.io API not found)`.

### Requests and limits of the whole pod

For CPU and memory separately, a request set in `spec.resources` takes the place of what the containers add up to, as the scheduler counts it; the pod's overhead still comes on top. A resource not set there is counted from the containers as before.

| Where | Change |
|---|---|
| Why not running, node room (`pod_requests`) | counts the pod's own request |
| Cost | the same function, so the same numbers |
| Doctor | `no-requests` and `no-memory-limit` are not reported for a container when the pod sets that resource |
| Why, OOMKilled | when the container has no memory limit and the pod has one, names the pod's limit |
| Metrics view | the request and limit lines are the pod's |
| Right-sizing | a workload that sets a request or limit for the whole pod shows `pod` and a note instead of a suggestion for that resource; the summary says how many were left out |
| CPU/memory form (`R`, web) | still edits the containers; a line above says what the pod sets and that YAML (`e`) changes it. The MCP tool's description says the same |

### Deprecated APIs

The table is checked through 1.38. The deprecation guide and the 1.38 changelog (read 2026-12-20) list no API version of a built-in kind that stops being served, so no row is added. `metrics.k8s.io/v1alpha1` and `apidiscovery.k8s.io/v2beta1`, removed in 1.38, are not objects anyone applies.

## Surfaces

- [x] Terminal UI: no new keys
- [x] `ctrl-p` palette entry: none needed
- [x] `draw_help`: none needed
- [x] `ctrl-k` explain: the metrics version in use
- [x] Read-only mode: only reads change
- [x] Web UI: the same functions; the line above the CPU/memory form
- [x] MCP tool: none new; `rightsize` says which workloads were left out and why
- [x] README: the newest Kubernetes version tested
- [x] Config file options: none

## Acceptance criteria

1. Unit tests for the version choice: both served, only `v1beta1`, only `v1`, neither.
2. Unit tests for `pod_requests`: only CPU set on the pod, both set, with init containers and sidecars, with overhead, and a pod without `spec.resources` giving what it gave before.
3. Unit tests: the doctor reports neither `no-requests` nor `no-memory-limit` for a container covered by its pod, and still reports the resource that is not covered; right-sizing leaves the workload out with the reason.
4. On kind with 1.38: a pod with `spec.resources` shows the same requests in podlight's cost report as `kubectl describe node` gives it.
5. On kind with 1.38 and with the 1.37 cluster: CPU/MEM columns, charts and `:top` work, and the explain entry names the version the cluster serves.
6. On kind with 1.38, by hand: lists and watch, logs, shell, attach, port-forward, resize, drain, `:deprecations`, doctor, the web UI and MCP.

## Edge cases

- **A pod limit without a pod request**: the API server fills in the request, so podlight reads what is stored and adds no rule of its own.
- **`/apis/metrics.k8s.io` is forbidden or fails**: `v1beta1` is used, as today, and the metrics request gives its own error.
- **The version is listed but its requests fail** (metrics-server down): no switch to the other version; the error is shown.
- **A cluster older than pod requests**: the field is absent and nothing changes.
- **Hugepages** are not counted, as today.

## Out of scope

- A form for the pod's own requests and limits; editing YAML covers it.
- A suggested size for the whole pod.
- Pod groups and gang scheduling (beta, off by default in 1.38) and DRA devices.

## Notes

- `k8s-openapi` 0.29 describes 1.37, and has `spec.resources` already. Nothing here waits for a newer one.
- metrics-server 0.9.2 still serves only `v1beta1`; `v1` was checked through a local proxy that serves it as `v1` alone.
- There is no published `kindest/node` image for 1.38 yet (2026-12-20). `kind build node-image v1.38.0` builds one from the release's binaries; that image stays local.
