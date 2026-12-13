# 64. Kustomize in local manifests

Status: done · Roadmap: #64 · Branch: `feat/insights`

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
- It offers **Build**, **Diff** and **Apply** on them (and, through a button above the table, on the directory shown when it is one), the same calls behind the same checks as files: the start-directory root, no hidden directories, and read-only refusing Apply.

### MCP

- `list_manifests` marks kustomize directories.
- `read_manifest` on such a directory returns the built YAML.
- `diff_manifest` and `apply_manifest` accept a kustomize directory as `path` (`diff -k`, `apply -k`); `apply_manifest` refuses it in read-only mode as it refuses files.

## Surfaces

- [x] Terminal UI: `y`, `d`, `a` on kustomize rows.
- [x] `ctrl-p` palette: the row actions, as for files.
- [x] `draw_help`: a line for kustomize rows.
- [x] `ctrl-k` explain: `kubectl kustomize DIR`, `kubectl diff -k DIR` and `kubectl apply -k DIR`.
- [x] Read-only mode: Apply is refused (TUI `denied()`, web `act::writable`, MCP write tool).
- [x] Web UI: Build, Diff and Apply on kustomize directories.
- [x] MCP: `list_manifests`, `read_manifest`, `diff_manifest` and `apply_manifest`, extended.
- [x] README: the local manifests section.
- [x] Config file: none.

## Acceptance criteria

1. Unit tests:
   - finding a kustomization under each of its three names;
   - a plain directory staying `dir`;
   - the command lines built for build, diff and apply, with `--context` as other kubectl calls get it (podlight passes no `--kubeconfig`: kubectl reads the same `$KUBECONFIG` podlight does);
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
- **Files outside the overlay** (`../base`): kubectl's default load restrictor allows only paths under the kustomization root, so a `../base` reference is kubectl's to accept or refuse. For web and MCP, podlight also checks what the kustomization reads (below).
- **Hidden files and files outside the start directory, for web and MCP.** A generator inlines files into the build (`secretGenerator` with `envs: [.env]`, `files: [creds=.secrets/creds.json]`), which `read_manifest` would refuse to read. Before a build, diff or apply from the page or an agent, podlight reads the kustomization and refuses when a path it names has a component starting with `.` or resolves (links followed) outside the start directory or into a hidden one: generator `files` (also as `key=path`), `envs` and `env`; `patches`/`patchesJson6902`/`replacements` paths, `patchesStrategicMerge`, `crds`, `configurations` and `openapi`; and the local `resources`, `bases` and `components`, whose kustomizations are checked the same way (remote ones are skipped: they cannot name local files; a `file:` URL is refused). The error says which file and through which field, e.g. `kustomization overlays/prod reads hidden file .env through secretGenerator; podlight's web UI and MCP do not read hidden files`. A kustomization using `generators`, `transformers` or `validators` is refused outright: their configurations can read files in ways podlight does not follow. A generator may still inline a non-hidden file of any type under the start directory (a `configMapGenerator` of `app.properties` is its usual use), so the guarantee is about hidden files and the outside, not file types; Secret values in a build are shown as `<redacted>`. The terminal UI is the local user and is not limited.
- **Secrets in a build, for web and MCP**: the values under `data` and `stringData` of every `kind: Secret` document in the built YAML read `<redacted>` (the keys stay). Diff and apply output is kubectl's (its diff already masks Secret values).
- **A build that fails**: the text view shows kubectl's error, and `a` refuses to confirm.
- **The context changes while `a` builds** (`:ctx` before the confirm comes up): the confirm is for the context the build started on, so it is not shown, and nothing is applied; a flash says the kustomization was built for another context. The same check runs again when the apply starts.
- **Without kubectl**: `y` and `d` show, and `a` flashes, that kubectl was not found on PATH (file diff and apply now say the same).

## Out of scope

- The standalone `kustomize` binary, Helm-chart inflation (`helmCharts:`, which needs `--enable-helm`), and editing kustomizations.
- Overlays found deeper than the directory shown; the user opens directories as today.
