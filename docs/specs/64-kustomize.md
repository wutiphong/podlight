# 64. Kustomize in local manifests

Status: approved · Roadmap: #64 · Branch: `feat/insights`

## Goal

Many repositories keep their manifests as kustomize overlays, not plain files. The local manifests view (`:dir`) can view, diff and apply single files, but an overlay is a directory that only means something once built. This lets `:dir` build an overlay, diff it against the cluster and apply it, with kubectl's built-in kustomize.

## Behavior

### Finding overlays

In `:dir`, a directory holding `kustomization.yaml`, `kustomization.yml` or `Kustomization` gets the TYPE `kustomize` instead of `dir`. When the directory `:dir` shows is itself an overlay, its title says `(kustomize)`, and the palette offers build, diff and apply for it (the keys below act on rows).

### Terminal UI

On a `kustomize` row:

- `enter` opens it as a directory, as today.
- `y` builds it: `kubectl kustomize DIR`. The output opens as a YAML text view titled `Kustomize(DIR)`.
- `d` diffs it: `kubectl diff -k DIR`. The output opens the same way as the file diff today, with "No differences with the cluster." when it is equal.
- `a` applies it, after a confirm: `Apply kustomization DIR (N objects) to CONTEXT?`. The count comes from building it first. Then `kubectl apply -k DIR` runs.
- `e` is not offered, because there is no single file to edit.

Read-only mode refuses `a`, as for files.

### Web UI

- The local manifests page shows `kustomize` directories.
- It offers **Build**, **Diff** and **Apply** on them, the same calls behind the same checks as files: the start-directory root, no hidden directories, and read-only refusing Apply.

### MCP

- `list_manifests` marks kustomize directories.
- `read_manifest` on such a directory returns the built YAML.
- `apply` accepts a kustomize directory, and refuses it in read-only mode as it refuses files.

## Surfaces

- [ ] Terminal UI: `y`, `d`, `a` on kustomize rows.
- [ ] `ctrl-p` palette: the row actions, as for files.
- [ ] `draw_help`: a line for kustomize rows.
- [ ] `ctrl-k` explain: `kubectl kustomize DIR`, `kubectl diff -k DIR` and `kubectl apply -k DIR`.
- [ ] Read-only mode: Apply is refused (TUI `denied()`, web `act::writable`, MCP write tool).
- [ ] Web UI: Build, Diff and Apply on kustomize directories.
- [ ] MCP: `list_manifests`, `read_manifest` and `apply`, extended.
- [ ] README: the local manifests section.
- [ ] Config file: none.

## Acceptance criteria

1. Unit tests:
   - finding a kustomization under each of its three names;
   - a plain directory staying `dir`;
   - the command lines built for build, diff and apply, with `--context` and `--kubeconfig` as other kubectl calls get them;
   - the web/MCP path checks refusing a kustomize directory outside the root or under a hidden directory.
2. On kind, a base with a Deployment and an overlay changing its replicas and adding a label:
   - `y` shows the merged YAML;
   - `d` shows the replicas change against a cluster running the base;
   - `a` applies it, and the cluster then has the overlay's replicas.
   - `--readonly` refuses `a`.
3. The web page and MCP do the same.

## Edge cases

- **Remote bases** (`resources: - github.com/...`): kubectl fetches them over the network, as it would on the command line. podlight passes no flags that allow more. The build shows kubectl's error when it fails.
- **Kustomize plugins and exec functions**: not enabled; kubectl's default leaves them off.
- **Files outside the overlay** (`../base`): kubectl's default load restrictor allows only paths under the kustomization root, so a `../base` reference is kubectl's to accept or refuse. podlight checks only that the overlay directory itself is under the start directory for web and MCP.
- **A build that fails**: the text view shows kubectl's error, and `a` refuses to confirm.
- **Without kubectl**: the flash says kustomize needs kubectl, as file diff and apply already say.

## Out of scope

- The standalone `kustomize` binary, Helm-chart inflation (`helmCharts:`, which needs `--enable-helm`), and editing kustomizations.
- Overlays found deeper than the directory shown; the user opens directories as today.
