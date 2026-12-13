# 57. Diff between revisions

Status: approved · Roadmap: #57 · Branch: `feat/troubleshoot`

## Goal

When a rollout breaks something, the first question is what changed. podlight can roll a Deployment or a Helm release back, but it cannot show what the rollback would undo. This shows the difference between two revisions as a diff, so the change that broke things can be found before rolling back, or instead of it.

## Behavior

### What is compared

- **Deployment**: the pod template of its ReplicaSets (owned by it, by uid), ordered by `deployment.kubernetes.io/revision`.
- **StatefulSet and DaemonSet**: the pod template stored in their ControllerRevisions (owned by them), ordered by `revision`.
- **Helm release**: a revision's user-supplied values and its rendered manifest, from the release storage Secrets podlight already decodes (`helm.rs`).

Each side is written as YAML with keys sorted. The template is left out of the comparison where it changes on every revision without meaning anything:

- the `pod-template-hash` label;
- the `deployment.kubernetes.io/revision` annotation;
- `controller-revision-hash`.

The `kubectl.kubernetes.io/restartedAt` annotation stays, because a restart is a real change.

The diff is a line diff (unified, 3 lines of context, `@@` hunk headers), made in-process with the `similar` crate (Apache-2.0). Large Helm manifests are compared resource by resource: each `---` document is keyed by kind, namespace and name, so a moved document is not shown as removed and added.

### Terminal UI

- **`=` on a Deployment, StatefulSet or DaemonSet row**: the current revision against the one before it.
- **`=` on a ReplicaSet row**: that ReplicaSet's template against its Deployment's current one. This is what `u` (roll back to this ReplicaSet) would change.
- **`=` on a Helm history row**: that revision against the one before it. A prompt asks `values` or `manifest`, with `values` first. On revision 1 it says there is nothing before it.
- **Two marked rows (`space`) of the same list, then `=`**: compares those two, older on the left. Three or more marked rows: a flash says to mark two.
- **`:diff KIND/NAME [FROM [TO]]`**: compares any two revisions by number, e.g. `:diff deploy/web 3 5`. With one number, that revision against the current one. With none, the same as `=`.

The diff opens as a text view titled `Diff(deploy/web 4→5)`. Lines starting with `+` use the palette's ok color, `-` its error color, and `@@` its muted color. Search (`/`), wrap, `Y`/`ctrl-y` and `ctrl-s` work as in other text views. When the two sides are the same, the view says `no difference in the pod template` (or in the values or manifest).

From the diff view, `u` rolls back to the left-hand (older) revision, through the existing confirm. This works for Deployments and Helm only. StatefulSets and DaemonSets have no rollback in podlight, so the flash says so.

### Web UI

- An object page for a Deployment, StatefulSet or DaemonSet gets a **Revisions** tab. It lists revisions (number, age, change cause, image), and each one has a **Diff** button against the one before it. Two checkboxes compare any pair.
- The Helm history page gets a **Diff** button per revision, with a values/manifest switch.
- The diff is drawn with the same colors, through the theme's CSS variables.

### MCP

- A new read tool, `diff_revisions`:
  - arguments: kind (`deployment`, `statefulset`, `daemonset` or `helm`), namespace, name, optional `from` and `to` revision numbers (default: the current one and the one before), and for Helm `part`: `values` or `manifest`;
  - it returns the unified diff as text, with a header naming the two revisions.
- `helm_history` and `get` already list the revisions, so no new list tool is needed.

## Surfaces

- [ ] Terminal UI: `=` on the rows above, `:diff`, and `u` in the diff view. `=` is free in table views; user hotkeys and plugin keys still win.
- [ ] `ctrl-p` palette: "Diff with previous revision" on those rows.
- [ ] `draw_help`: `=` and `:diff`.
- [ ] `ctrl-k` explain: the list requests (ReplicaSets or ControllerRevisions with the owner's labels, or the Helm Secrets), plus the nearest kubectl/helm command:
  - `kubectl rollout history deploy/web --revision=4` (one per side);
  - `helm get values web --revision 4` and `helm diff revision` (a plugin, so named as such).
- [ ] Read-only mode: the diff only reads. `u` from the diff view is refused, as `u` is anywhere.
- [ ] Web UI: the Revisions tab, the Helm Diff button and the endpoint `GET /api/diff`.
- [ ] MCP: `diff_revisions` (read).
- [ ] README: Features and Keys.
- [ ] Config file: none.

## Acceptance criteria

1. Unit tests:
   - a template diff leaves out the hash label, the revision annotation and `controller-revision-hash`, and keeps `restartedAt`;
   - keys are sorted, so field order does not show as a change;
   - Helm manifests are matched by kind, namespace and name, so reordered documents give no diff and a removed document shows as removed;
   - equal sides give the "no difference" text.
2. On kind:
   - `kubectl set image deploy/web` twice, then `=` on the Deployment shows the image line changed between the last two revisions;
   - `=` on the older ReplicaSet shows the change back;
   - `u` in that view rolls back after the confirm.
3. A StatefulSet whose env var was changed shows that env var in the diff.
4. A Helm release upgraded with a changed value: `=` on its newest history row, `values`, shows that value. `manifest` shows the changed resource.
5. The web Revisions tab and the MCP `diff_revisions` give the same diff as the TUI.

## Edge cases

- **Revisions trimmed by `revisionHistoryLimit`**: only the revisions that still exist can be compared; a missing number says `revision 2 is no longer kept (revisionHistoryLimit)`.
- **A Deployment with one ReplicaSet**: `nothing to compare: web has one revision`.
- **Two ReplicaSets with the same template** (a rollback reuses the old ReplicaSet, and Kubernetes renumbers it): numbers come from the annotation as it is now, as `kubectl rollout history` shows them.
- **Helm revision Secrets** are listed one release at a time, as the history view already does, never all of them.
- **A very long manifest diff** (over 20,000 lines): it is shown, and the title says how many lines changed. Nothing is cut.

## Out of scope

- Diffing a live object against its last-applied configuration or a local file (local manifests already diff through `kubectl diff`).
- A side-by-side layout; the diff is unified.
- Rollback for StatefulSets and DaemonSets.

## Notes

- ControllerRevision `data` holds a patch with `spec.template` (`$patch: replace`); the template is read from it.
- `similar` is new. It is Apache-2.0 (allowed in `deny.toml`) and has no dependencies with the features used.
