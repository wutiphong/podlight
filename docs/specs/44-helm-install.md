# 44. Helm install and upgrade

Status: approved · Roadmap: #44 · Branch: `feat/helm-install`

## Goal

Today podlight browses Helm releases and can roll them back or uninstall them, but a release can only be installed or changed with `helm` in another terminal. This adds the everyday writes: install a chart from a repository, edit a release's values and upgrade it (to the same or another chart version), and manage the chart repositories those come from.

## Behavior

All writes run the `helm` CLI with `--kube-context` of the current context, like rollback and uninstall do today (`helm::cli`). Browsing releases keeps reading their storage Secrets and still needs no `helm`.

**Releases view (`:helm`), new keys**

- `e` edit values and upgrade: opens `$VISUAL`/`$EDITOR` on the release's user-supplied values (what `v` shows). On save, if the file changed and parses as YAML, a confirm shows the command, then it runs `helm upgrade -n NS --version CURRENT -f - -- NAME CHART` with the values on stdin (they replace the old ones; no `--reuse-values`). Unchanged file: "No change", nothing runs. Invalid YAML: the error is flashed and nothing runs.
- `U` upgrade to another chart version: a picker lists the chart's versions from the repositories (`helm search repo CHART --versions`), newest first, the current one marked. Choosing one opens the values in the editor as `e` does, then the confirm and `helm upgrade` with that `--version`.
- `i` install: opens the chart picker (below).
- While a command runs, the flash says "Installing NAME…" / "Upgrading NAME…"; when it ends the list refreshes and the flash shows helm's result or its error.

**Finding the chart of a release.** A release records its chart's name and version but not the repository. `e` and `U` look the chart up with `helm search repo` and use `REPO/CHART` when exactly one repository has it. With none or several, a prompt asks for the chart reference, prefilled with the best guess; any reference helm accepts works (`repo/chart`, `oci://…`, a local path or URL).

**Charts view (`:charts [term]`)**

- Lists charts from the added repositories (`helm search repo [term]`): NAME (`repo/chart`), CHART VERSION, APP VERSION, DESCRIPTION. `/` filters as in every table.
- `enter` install: one prompt line asks for the release name, the namespace and the chart version, prefilled with the chart name, the current namespace and the latest version (the version may be left out). `--create-namespace` is always passed (harmless when the namespace exists), so there is no question for it. Then the editor opens on the chart's default values (`helm show values`); on exit the confirm shows what runs, and `helm install -n NS --create-namespace --version V -f - -- NAME CHART` gets the values on stdin. Leaving the editor without changes installs with the defaults, after the same confirm; the values then go in empty, so the release records no user-supplied values.
- `v` shows the chart's default values, read-only.

**Repositories view (`:repos`)**

- Lists `helm repo list`: NAME, URL.
- `a` add: a form for name and URL, then `helm repo add NAME URL`.
- `u` update the indexes of all repositories (`helm repo update`).
- `ctrl-d` remove the selected repository, after a confirm (`helm repo remove NAME`).

`:charts` and `:repos` give way to a cluster resource of the same name, as `:workloads` does.

## Surfaces

- [ ] Terminal UI: `e`, `U`, `i` in `:helm`; `:charts`, `:repos` with their keys (none collide with the built-in keys of those views; user hotkeys still win)
- [ ] `ctrl-p` palette entries for each key and command
- [ ] `draw_help` lines and key hints for the three views
- [ ] `ctrl-k` explain: each view's helm command (`helm search repo`, `helm repo list`), and for a release the `helm upgrade`/`helm install` line it would run
- [ ] Read-only mode: install, upgrade, repo add and repo remove are refused (`denied()`); `helm repo update`, the lists and `v` stay allowed. The README `--readonly` list names them.
- [ ] Web UI: the Helm page gets Install (chart search, form, values in a text area), Edit values / Upgrade on a release, and a Repositories tab; `act::writable` refuses the same things in read-only
- [ ] MCP tools: `helm_charts` and `helm_repos` (read), `helm_install`, `helm_upgrade` (write, values given as YAML text), `helm_repo_add` (write)
- [ ] README Features/Keys sections, and `src/helm.rs` in the file list
- [ ] Config file: none

## Acceptance criteria

1. On kind with a repository added, `:charts nginx` lists charts; `enter` with defaults installs a release that then appears in `:helm` with revision 1.
2. `e` on that release, change one value, save: after the confirm the release is at revision 2 and `v` shows the new value.
3. `e` and leave without changes: "No change", the revision stays.
4. `e` with broken YAML: the error is flashed, nothing is run, the revision stays.
5. `U` lists the chart's versions; picking an older one upgrades to it and CHART in the list shows that version.
6. A release whose chart is in no added repository: `e` prompts for the chart reference, prefilled.
7. `:repos`: add, update, and remove a repository; each shows in the list (or leaves it) afterwards.
8. `--readonly`: install, upgrade, repo add/remove are refused with the read-only message, in the TUI, the web UI and MCP.
9. Without `helm` on `PATH`: the three views and keys say "helm is not on PATH" instead of failing silently; browsing releases still works.
10. Every command run appears in history (it goes through `helm::cli`).
11. Unit tests: building the install/upgrade argument lists (release name validated with `valid_release_name`, `--` before positional names), choosing the repository for a chart (one, none, several), and parsing `helm search repo -o json` and `helm repo list -o json`.

## Edge cases

- **Release busy** (`pending-install`, `pending-upgrade`, `pending-rollback`): `e`/`U` refuse with "NAME has an operation in progress" instead of letting helm fail.
- **Release name taken** on install: helm's error is shown; no overwrite.
- **Values hold secrets.** The file the editor opens is created in the state directory with mode 0600 and deleted as soon as the editor exits (also when it fails, and on a context switch). helm gets the values on stdin (`-f -`), so they are never in a file while it runs.
- **Upgrade replaces values.** `e` passes the full edited values, not `--reuse-values`, so a deleted key really goes away. The confirm says so: "Upgrade NAME with the edited values (they replace the current ones)?".
- **Long installs.** No `--wait` by default, so helm returns once the objects are created; pods coming up are watched in the normal views. The UI stays usable while helm runs.
- **Chart picker with no repositories:** `:charts` says "No repositories: add one in :repos" rather than an empty table.
- **Stale index:** a chart missing from `:charts` is often an old index; the empty-result message mentions `u` in `:repos`.

## Out of scope

- `--wait`, `--atomic`, `--timeout` and other flags (maybe later as form fields)
- Previewing the change (rendered manifest diff) before upgrading
- OCI registry login, chart development (`helm package`, `dependency update`), `helm test`, helm plugins
- Searching Artifact Hub; only the added repositories are searched
- Installing without the `helm` binary

## Notes

- `helm search repo` and `helm repo list` read local files (the repository cache); they are not cluster requests, so they are not in the API request part of `ctrl-k`.
- Open question for approval: should `helm repo add/remove` be refused in `--readonly`? They change only local helm config, not the cluster. This spec refuses them, so read-only means "changes nothing".
