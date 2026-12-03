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
| Browsing | Relations: jump to owner, pods using a ConfigMap/Secret/PVC/SA, xray tree | `o` `U` `X` | `05bbb8c` |
| Browsing | Filter forms: faults only, inverse, fuzzy, label selector | `ctrl-z` `/!` `/-f` `/-l` | `ead92a4` |
| Browsing | Copy name, namespace/name, or a whole text view to the clipboard (OSC 52) | `Y` `ctrl-y` | `e631eee` |
| Actions | Describe, YAML, edit, delete | `d` `y` `e` `ctrl-d` | initial |
| Actions | Scale deploy/sts/rs | `s` | port-forward + scale |
| Actions | Rollout restart deploy/sts/ds | `r` | `49f8d0a` |
| Actions | Mark rows, then delete/restart/cordon them together | `space` | `49f8d0a` |
| Actions | Node cordon / uncordon / drain (Eviction API) | `c` `u` `r` | `49f8d0a` |
| Actions | CronJob trigger now / suspend / resume | `t` `s` | `49f8d0a` |
| Actions | Show decoded Secret values | `x` | `49f8d0a` |
| Actions | Roll a deployment back to the previous revision, or to a chosen ReplicaSet | `u` | `cf6a1b1` |
| Helm | Releases: list, history, values, manifest, rollback, uninstall (read from Secrets, no helm needed to browse) | `:helm` `v` `m` `r` `ctrl-d` | `83aac8f` |
| Logs | Stream logs, follow, previous, search, wrap | `l` `p` `f` `/` `w` | initial |
| Logs | Logs of all containers in a pod | `a` | `49f8d0a` |
| Logs | Logs of every pod of a workload (up to 20 pods) | `l` on deploy/sts/ds/rs/job/svc | `49f8d0a` |
| Logs | Timestamps and time window (tail 500, 1m–1h) | `t` `0`–`5` | `49f8d0a` |
| Logs | Save log/YAML/describe to a file | `ctrl-s` | `49f8d0a` |
| Shell | Shell into a container (kubectl exec) | `s` | initial |
| Shell | Attach and ephemeral debug container | `T` `D` | `7c61309` |
| Shell | Node shell through a temporary privileged pod | `s` on a node | `b441d9c` |
| Port-forward | Port-forward pod/container/service, built in (no kubectl) | `F` `:pf` | port-forward + scale |
| Metrics | CPU/MEM columns and header gauge | automatic | CPU/MEM charts |
| Metrics | Pod/node/cluster charts, last 15 minutes | `m` `:top` | CPU/MEM charts |
| Metrics | Fetch metrics only for the namespace on screen | automatic | metrics scope |
| Reports | Doctor: health scan graded A–F | `:doctor` `podlight doctor` | `6164d28` |
| Reports | Cost: monthly cost and idle share (OpenCost-like) | `:cost` `podlight cost` | `b368f63` |
| UX | Command palette: search every command and row action, with its key | `ctrl-p` | `6ad3b93` |
| UX | Overview home: doctor grade, cost, nodes, problem list | `:overview` | `c1805fc` |
| UX | Details pane beside the table: facts, containers, conditions, events, doctor | `i` | `354dbd9` |
| UX | `--readonly` mode: refuses every change to the cluster, READ-ONLY badge | `--readonly` | `28413a7` |
| UX | Command history: back / forward, previous command, recall at `:` | `[` `]` `-` | "Add command history" |
| Browsing | Events view (newest first, warnings only), events of any object, WARN column on pods | `:events` `:warnings` `E` `W` | "Add events view and pod warning marker" |
| Actions | Set container image, resize CPU/memory (pods in place) | `I` `R` | "Add set image and resize resources" |
| Port-forward | Auto-forward from the `podlight.io/port-forwards` annotation, several pairs per prompt, open in a browser | `F` `:pf` `enter` | "Add annotation auto-forward and open in browser" |
| Browsing | RBAC: role rules, binding subjects, ServiceAccount policies, who-can | `enter` `:who-can` | "Add RBAC views and who-can" |
| UX | Config file: aliases, hotkeys, plugins, skin, custom columns | `~/.config/podlight/config.yaml` | "Add config file" |
| Infra | CI: fmt, clippy, test | GitHub Actions | `20bc73c` |

## Roadmap

Items come from comparing podlight with other Kubernetes tools, most worthwhile first.

| # | Feature | Priority | Status |
|---|---|---|---|
| 15 | Pulses: cluster activity dashboard | P3 | todo |
| 16 | Image vulnerability scan | P3 | todo |
| 17 | HTTP benchmark through a port-forward / service | P3 | todo |
| 18 | Screen dump, copy files in and out of pods | P3 | todo |
| 19 | Open local manifests and apply them, create resources from templates | P3 | todo |
| 20 | Historical charts from Prometheus with a time range | P3 | todo |
| 21 | Kubeconfig from a ServiceAccount, force finalize | P3 | todo |

P1 items 1–8 are done (see the table above).

## Known limitations

- [ ] Doctor: the overall score averages by resource kind, so it can run high (e.g. namespace `default` gets a B while a pod is crashing). It should offer weighting by object count.
- [ ] Doctor: too many info findings in `kube-system`.
- [ ] Cost: usage is measured once when the report runs, not averaged over time.
- [ ] Multi-pod logs are ordered by arrival, not by timestamp.
- [ ] `r` means two things: restart on workloads, drain on nodes.
- [ ] Describe still calls `kubectl`, so kubectl must be installed.
- [ ] Helm rollback / uninstall call the `helm` CLI and have only been tested against a stub, not real helm.
