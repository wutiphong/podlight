# 67. GitOps: Argo CD and Flux

Status: done · Roadmap: #67 · Branch: `feat/gitops`

## Goal

Many clusters are run from Git by Argo CD or Flux. podlight shows their objects only as plain custom resources: no view says what is out of sync, why a sync failed, or that the Deployment about to be scaled by hand is put back by a controller a minute later. This adds one view for both tools, the actions people use daily, and a warning before changing something GitOps manages.

It talks to the Kubernetes API only. It needs neither tool's CLI, server or login.

## Behavior

### What is read

| Tool | Kinds |
|---|---|
| Argo CD | `argoproj.io` Application |
| Flux | `kustomize.toolkit.fluxcd.io` Kustomization, `helm.toolkit.fluxcd.io` HelmRelease, and the `source.toolkit.fluxcd.io` sources they name |

Each kind is read in the version discovery gives. With neither tool in the cluster the view says so.

### The list

`:gitops [ns|all]`: TOOL, KIND, NAME, SYNC, HEALTH, REVISION, SUSPENDED, AGE, MESSAGE. Failing ones first, then out of sync, then the rest by name. It is read again every few seconds.

| Column | Argo CD | Flux |
|---|---|---|
| SYNC | `status.sync.status` | `Synced` when the last applied revision is the last attempted one and Ready is True; `OutOfSync` otherwise; `Unknown` before the first run |
| HEALTH | `status.health.status` | from the Ready, Reconciling and Stalled conditions: `Healthy`, `Progressing`, `Degraded` |
| SUSPENDED | automated sync is off | `spec.suspend` |
| MESSAGE | the failed operation's message, else the first error condition's, else the health message | the Ready condition's message when it is not True |

### Why one fails

`!` on a row opens the findings view that `!` has elsewhere, worst first, each with its evidence and the next step:

- the last sync failed: its message, when it was, and each resource that failed with its own message;
- error and warning conditions (Argo CD) or Ready/Stalled reasons (Flux);
- resources that are out of sync or not healthy, by kind and name (at most 20, the rest counted);
- Flux: a source that is not ready, with its own message, and a `dependsOn` that is not ready;
- suspended, or automated sync off, with a revision waiting.

`enter` lists the resources it manages with their sync and health; from there `enter`, `d`, `y` and `!` work on the object. Flux says only which resources, not the state of each. `v` on a HelmRelease opens the Helm release it installs.

### Actions

| Key | Action | Argo CD | Flux |
|---|---|---|---|
| `s` | sync / reconcile now | sets `operation.sync` (no prune), as its CLI does in core mode | sets `reconcile.fluxcd.io/requestedAt`, on the source first and then on the object |
| `r` | compare with Git again | sets `argocd.argoproj.io/refresh: normal` | not offered: says to use `s` |
| `z` | suspend / resume | `spec.syncPolicy.automated.enabled` | `spec.suspend` |

`ctrl-r` only reloads the view, as everywhere. `s` and `z` ask first and say what will happen; `r` asks only when automated sync is on, as a difference it finds is then applied. A sync is refused while another operation runs. podlight never asks Argo CD to prune: the confirm says how many resources wait for it. A Flux Kustomization with `spec.prune` deletes what left Git on every reconcile, and the confirm says that.

### A warning before changing what GitOps manages

Before podlight changes an object (edit, scale, set image, resources, ConfigMap and Secret data, rollback, delete, and Helm upgrade, rollback and uninstall), it looks at who manages it:

- Argo CD: the annotation `argocd.argoproj.io/tracking-id` when it names that same object;
- Flux: the labels `kustomize.toolkit.fluxcd.io/name` and `/namespace`, or `helm.toolkit.fluxcd.io/name` and `/namespace`.

The confirm, form or editor then says: `Managed by Argo CD application shop: it will put this back (self-heal is on)`, or `... until the next sync` when nothing would undo it at once. It never blocks. An object owned by a managed one (a ReplicaSet, a pod) is not looked up further. `e` asks only when the object is managed.

## Surfaces

- [x] Terminal UI: `:gitops`; `enter`, `!`, `s`, `z`, `r` on its rows; the warning in confirms and forms
- [x] `ctrl-p` palette entries
- [x] `draw_help` line and key hints
- [x] `ctrl-k` explain: the lists, and the `kubectl patch`/`annotate` behind each action
- [x] Read-only mode: refuses sync, refresh, suspend and resume; README list
- [x] Web UI: a **GitOps** page, findings, the actions, and the warning in confirms
- [x] MCP tools: `gitops` (read: the list; `why` takes the three kinds) and `gitops_action` (write); write tools return the warning
- [x] README Features/Keys sections
- [x] Config file options: none

## Acceptance criteria

1. Unit tests for SYNC, HEALTH, SUSPENDED and MESSAGE of each kind, from real objects: healthy, out of sync, failed, progressing, suspended, never run.
2. Unit tests for the findings, and for who manages an object, with a tracking-id that names another object giving nobody.
3. On kind with Argo CD installed: a healthy application, one out of sync, and one with a manifest the API server refuses. Sync, suspend and resume do what Argo CD's own page shows.
4. On kind with Flux installed: a Kustomization and a HelmRelease that work, one whose source cannot be fetched, and one waiting on `dependsOn`. Reconcile, suspend and resume are confirmed from the objects' status.
5. Scaling a Deployment that each tool manages shows the warning; one that nobody manages does not.
6. With `--readonly` every action is refused in the terminal UI, the web UI and MCP.

## Edge cases

- **A sync being tried again** is Running for Argo CD; with a retry counted it shows as failed, with its message, and another sync is refused until it ends.
- **`app.kubernetes.io/instance` alone** is not taken as proof of Argo CD: Helm charts set it too. Argo CD set to track by label only gives no warning.
- **Applications in other namespaces** are listed like any other.
- **An Application for another cluster**: listed; its resources are named but cannot be opened, and the view says so.
- **An Application made by an ApplicationSet or by another Application**: suspending it may be undone; the confirm says who owns it.
- **An Argo CD older than `automated.enabled`**: the field is unknown to it and is dropped. podlight reads the object back and says when it did not stick.
- **The lookup for the warning fails or takes over 2 s**: the confirm opens without it.

## Out of scope

- Argo Rollouts and Workflows, ApplicationSets as rows, Flux image automation and notifications.
- Pruning, sync of chosen resources, rollback to an older Application revision, and diffs against Git: they need the tool's own server.
- Creating or deleting Applications, Kustomizations and HelmReleases other than by YAML.

## Notes

Checked against the Argo CD types on its main branch (release v3.6.7) and the Flux v2.10.2 API documents on 2026-12-20.
