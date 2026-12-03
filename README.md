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
| `ctrl-d` | delete |
| `0` | all namespaces |
| `N` `A` `w` | sort by name, sort by age, wide columns |
| `j/k` `g/G` `PgUp/PgDn` | move |
| `f` `w` `n/N` | in text views: follow, wrap, next/previous match |
| `esc` | clear the filter, or go back |
| `?` | help |
| `:q`, `ctrl-c` | quit |

## Layout

- `src/k8s.rs`: connection, discovery, Table listing, YAML, delete, describe, log streaming
- `src/app.rs`: state, view stack, key handling, background tasks
- `src/ui.rs`: rendering (header, tables, text views, popups)
- `src/main.rs`: arguments, event loop, and suspending the terminal for shell and edit
