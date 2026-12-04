# podlight roadmap

This file tracks what podlight already has and what is planned next. Update it in the same commit as each finished feature: move the item from the roadmap to the done table, and add its commit.

Status: `todo` · `doing` · `done`

## Done

All features below are tested on a kind cluster and pushed to `main`.

| Group | Feature | Keys / command | Commit |
|---|---|---|---|
| Browsing | Browse any resource, including CRDs (via discovery), by short name | `:po` `:deploy` `:svc all` | initial |
| Browsing | Drill down: ns → pods, workload/svc → pods, node → pods, pod → containers | `enter` | initial |
| Browsing | Filter, sort (name/age/cpu/mem), wide columns | `/` `N` `A` `C` `M` `w` | initial |
| Browsing | Switch context / namespace | `:ctx` `0` | initial |
| Browsing | Relations: jump to owner, pods using a ConfigMap/Secret/PVC/SA, xray tree | `o` `U` `X` | `399bac0` |
| Browsing | Filter forms: faults only, inverse, fuzzy, label selector | `ctrl-z` `/!` `/-f` `/-l` | `da69868` |
| Browsing | Copy name, namespace/name, or a whole text view to the clipboard (OSC 52) | `Y` `ctrl-y` | `55a5ae7` |
| Actions | Describe, YAML, edit, delete | `d` `y` `e` `ctrl-d` | initial |
| Actions | Scale deploy/sts/rs | `s` | port-forward + scale |
| Actions | Rollout restart deploy/sts/ds | `r` | `d123007` |
| Actions | Mark rows, then delete/restart/cordon them together | `space` | `d123007` |
| Actions | Node cordon / uncordon / drain (Eviction API) | `c` `u` `n` | `d123007` |
| Actions | CronJob trigger now / suspend / resume | `t` `s` | `d123007` |
| Actions | Show decoded Secret values | `x` | `d123007` |
| Actions | Roll a deployment back to the previous revision, or to a chosen ReplicaSet | `u` | `f500e4a` |
| Helm | Releases: list, history, values, manifest, rollback, uninstall (read from Secrets, no helm needed to browse) | `:helm` `v` `m` `r` `ctrl-d` | `0191bd7` |
| Logs | Stream logs, follow, previous, search, wrap | `l` `p` `f` `/` `w` | initial |
| Logs | Logs of all containers in a pod | `a` | `d123007` |
| Logs | Logs of every pod of a workload (up to 20 pods) | `l` on deploy/sts/ds/rs/job/svc | `d123007` |
| Logs | Timestamps and time window (tail 500, 1m–1h) | `t` `0`–`5` | `d123007` |
| Logs | Save log/YAML/describe to a file | `ctrl-s` | `d123007` |
| Shell | Shell into a container (kubectl exec) | `s` | initial |
| Shell | Attach and ephemeral debug container | `T` `D` | `f17603b` |
| Shell | Node shell through a temporary privileged pod | `s` on a node | `e4ba596` |
| Port-forward | Port-forward pod/container/service, built in (no kubectl) | `F` `:pf` | port-forward + scale |
| Metrics | CPU/MEM columns and header gauge | automatic | CPU/MEM charts |
| Metrics | Pod/node/cluster charts, last 15 minutes | `m` `:top` | CPU/MEM charts |
| Metrics | Fetch metrics only for the namespace on screen | automatic | metrics scope |
| Reports | Doctor: health scan graded A–F | `:doctor` `podlight doctor` | `862f152` |
| Reports | Cost: monthly cost and idle share (OpenCost-like) | `:cost` `podlight cost` | `884420b` |
| UX | Command palette: search every command and row action, with its key | `ctrl-p` | `c51419e` |
| UX | Overview home: doctor grade, cost, nodes, problem list | `:overview` | `054ac46` |
| UX | Details pane beside the table: facts, containers, conditions, events, doctor | `i` | `d42bce5` |
| UX | `--readonly` mode: refuses every change to the cluster, READ-ONLY badge | `--readonly` | `ba18f5c` |
| UX | Command history: back / forward, previous command, recall at `:` | `[` `]` `-` | `985f6bb` |
| Browsing | Events view (newest first, warnings only), events of any object, WARN column on pods | `:events` `:warnings` `E` `W` | `b6d2627` |
| Actions | Set container image, resize CPU/memory (pods in place) | `I` `R` | `9782c57` |
| Port-forward | Auto-forward from the `podlight.io/port-forwards` annotation, several pairs per prompt, open in a browser | `F` `:pf` `enter` | `ccddea5` |
| Browsing | RBAC: role rules, binding subjects, ServiceAccount policies, who-can | `enter` `:who-can` | `95bd839` |
| UX | Config file: aliases, hotkeys, plugins, skin, custom columns | `~/.config/podlight/config.yaml` | `48a6d3d` |
| Actions | Kubeconfig from a ServiceAccount (TokenRequest), force finalize | `K` `ctrl-x` | `a62823b` |
| Shell | Save a table as CSV, copy files in and out of pods (kubectl cp) | `ctrl-s` `ctrl-t` | `a10a278` |
| Port-forward | HTTP benchmark through a port-forward: throughput, status codes, latency percentiles | `b` in `:pf` | `5f99b50` |
| UX | Pulses: live per-kind health cards with fault trends, cluster CPU/MEM | `:pulses` | `30f4512` |
| UX | Explain a view: the API call and the kubectl/helm commands that fetch the same data | `ctrl-k` `:kubectl` | `bd32182` |
| UX | Activity history of reads, writes and commands, kept across sessions, filtered by kind | `:history` `t` | `6dfe49d` |
| Manifests | Browse local manifests (view, diff, apply, edit), create from templates | `:dir` `:new` | `6f3844f` |
| Security | Image vulnerability scan with trivy or grype, per-image severity counts and findings | `V` | `30c5547` |
| Metrics | Prometheus history charts (CPU, memory, network) over a chosen range, auto-detected or PODLIGHT_PROMETHEUS_URL | `H` | `77aec4c` |
| Infra | CI: fmt, clippy, test | GitHub Actions | `a754e39` |

## Roadmap

Items come from comparing podlight with other Kubernetes tools, most worthwhile first.

Every item so far is done: P1 items 1–8, P2 items 9–14 and P3 items 15–21 (see the table above). New ideas go in a table here.

## Known limitations

- [x] Doctor: the overall score averages by resource kind, so it can run high (e.g. namespace `default` gets a B while a pod is crashing). It should offer weighting by object count. Fixed: the score can also be weighted by object (`--weight objects`, config `doctor.weight`, `W`), and reports show both (`0c33429`)
- [x] Doctor: too many info findings in `kube-system`. Fixed: all-namespace scans keep system namespaces to real failures and say how many findings they hid; `-n kube-system` shows all (`8066615`)
- [x] Cost: usage is measured once when the report runs, not averaged over time. Fixed: the TUI averages the metrics history it keeps (up to 15 minutes), the CLI averages over `--sample DURATION`, and reports state the basis (`f1e4112`)
- [x] Multi-pod logs are ordered by arrival, not by timestamp. Fixed: batches are merged into the view by their API-server timestamps (`a167079`)
- [x] `r` means two things: restart on workloads, drain on nodes. Fixed: drain moved to `n`; `r` on a node only points there (`f83a9bc`)
- [x] Describe still calls `kubectl`, so kubectl must be installed. Fixed: a built-in describe is used when kubectl is not installed (`PODLIGHT_DESCRIBE` picks either) (`149ff15`)
- [ ] Helm rollback / uninstall call the `helm` CLI and have only been tested against a stub, not real helm.
- [x] Helm: the release list trusted the name and namespace inside the release payload, which anyone able to create a Secret controls, passed the name to `helm` where it could be read as a flag, and gunzipped it with no size limit. Fixed: identity comes from the storage Secret, `--` precedes positional arguments, and decoding stops at 32 MiB (`c82cb10`)
- [x] API paths did not escape object names, so deleting a Role named `ns-admin?` deleted `ns-admin`. Fixed: names and namespaces are percent-encoded (`ee008b0`)
- [x] A confirm or input prompt opened during a context switch ran against the new cluster once the switch landed. Fixed: the switch cancels it, and late prompts from tasks of the old connection are dropped (`835ec66`)
- [x] `podlight doctor` graded A and exited 0 when it could not list anything (expired token, API server down). Fixed: it grades `?` and exits 2 (`8875e81`)
