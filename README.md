# podlight

A terminal UI for Kubernetes, written in Rust (ratatui + kube-rs).

```
cargo run --release -- [--context NAME] [-n NAMESPACE | -A] [-c RESOURCE]
```

It reads your kubeconfig (`$KUBECONFIG` or `~/.kube/config`). `kubectl` must be on `PATH` for describe, edit, and shell.

## Features

- Lists any resource the cluster serves, CRDs included. It uses the API server's Table format, so columns match `kubectl get`.
- Resources are found through API discovery, so short names work: `:po`, `:deploy`, `:svc`, `:ns`, `:no`, `:cm`.
- Refreshes every 2 seconds and keeps your selection.
- Drill down with Enter: namespace → pods, deployment/sts/ds/rs/job/service → its pods (by selector), node → pods on it, pod → containers.
- Logs: streaming with follow, previous logs, search, and wrap.
- Describe, YAML (without managedFields), edit, shell (`kubectl exec`), and delete with a confirmation.
- Scale deployments, statefulsets and replicasets through the `/scale` subresource. The prompt shows the current replica count.
- Port-forward pods, containers or services. It runs inside podlight, with no kubectl process. For a service it picks a running pod behind it and resolves named target ports. `:pf` lists active forwards, and `ctrl-d` stops one.
- CPU/MEM from metrics-server:
  - The header shows cluster usage as a percentage of allocatable, with a sparkline.
  - Pod tables get `CPU`/`MEM` columns, and node tables get `CPU`/`%CPU`/`MEM`/`%MEM`.
  - `m` opens line charts for a pod (with request/limit lines) or a node (with allocatable). `:top` does the same for the whole cluster.
  - History is sampled every 5 seconds, and the last 15 minutes are kept.
  - Pod metrics are fetched only for what is on screen: the namespace of the pod list, containers view or pod chart. Other views fetch node metrics only, and switching views fetches again right away.
  - Without metrics-server, the header shows `n/a` and everything else works as before.
- **Doctor** scans the cluster for problems and risky configuration and grades it from A to F. Open it with `:doctor [ns|all]` in the UI, or run `podlight doctor` from the shell (details below).
- Filter rows, sort by name or age, wide columns, and switch between contexts.
- Rows are colored by status: red for errors, yellow for pending, gray for completed.

## Keys

| Key | Action |
| --- | --- |
| `:pods`, `:deploy kube-system`, `:svc all` | open a resource (with an optional namespace) |
| `:ctx` / `:ctx NAME` | list or switch contexts |
| `/` | filter the table or search text |
| `enter` | drill down |
| `d` `y` `e` | describe, YAML, edit |
| `l` `p` `s` | logs, previous logs, shell (pods and containers) |
| `s` | scale (deploy, sts, rs) |
| `F` | port-forward (pods, containers, services) and prompt for `LOCAL:REMOTE` |
| `:pf` | list active port-forwards (`ctrl-d` stops one) |
| `m` | CPU/MEM charts for a pod or node |
| `:top` | cluster CPU/MEM charts |
| `C` `M` | sort pods or nodes by CPU or memory |
| `:doctor [ns\|all]` | health scan. `v` cycles the levels shown; Enter or `d` describes the object, `y` shows its YAML; `ctrl-r` rescans |
| `ctrl-d` | delete |
| `0` | all namespaces |
| `N` `A` `w` | sort by name, sort by age, wide columns |
| `j/k` `g/G` `PgUp/PgDn` | move |
| `f` `w` `n/N` | in text views: follow, wrap, next/previous match |
| `esc` | clear the filter, or go back |
| `?` | help |
| `:q`, `ctrl-c` | quit |

## Doctor

`podlight doctor` checks the current namespace (`-n NS`, `-A` for all) plus the nodes. It prints a report and exits with status 1 if it found any error, so it can gate a CI pipeline. Use `-o json` for machine-readable output.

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
| PersistentVolumeClaim | volume lost | claim not bound | not mounted by any pod |
| ConfigMap, Secret | | | not referenced by any pod (or by an ingress, for secrets) |
| Job, CronJob | | job failed | cronjob suspended |
| Node | not Ready; memory, disk or PID pressure | cordoned; CPU or memory at 90% or more of allocatable | |

Scoring: each object counts 100 if it has no findings or only info, 50 if its worst finding is a warning, and 0 if it has an error. A kind's score is the average over its objects. The overall score is the average of the kind scores, and the grade comes from it: A ≥ 90, B ≥ 80, C ≥ 70, D ≥ 60, E ≥ 50, F below that. Kinds that RBAC does not let you list are skipped and shown as skipped.

## Layout

- `src/k8s.rs`: connection, discovery, Table listing, YAML, delete, describe, log streaming
- `src/app.rs`: state, view stack, key handling, background tasks
- `src/ui.rs`: rendering (header, tables, text views, popups)
- `src/doctor.rs`: health checks, scoring, and the text report
- `src/main.rs`: arguments, event loop, and suspending the terminal for shell and edit
