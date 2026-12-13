# 60. Deprecated APIs before a cluster upgrade

Status: approved · Roadmap: #60 · Branch: `feat/insights`

## Goal

Before a cluster is upgraded, the user needs to know what will break: manifests, Helm charts and clients still written against an API version the next Kubernetes removes. The API server converts stored objects to every version it serves, so listing objects does not tell how they were written. This view gathers the signals that do tell, against a table of removed APIs, for the version the user is about to upgrade to.

## Behavior

### The table

- podlight embeds the list of removed APIs from the official deprecation guide (kubernetes.io/docs/reference/using-api/deprecation-guide). Each row holds:
  - the group/version and kind;
  - the release that removes it;
  - the replacement version;
  - a note when the replacement changes fields, e.g. HPA `autoscaling/v2beta2` → `v2`.
- It covers every removal from 1.16 up to the newest Kubernetes release at the time of writing. The implementer checks the guide then.
- The view names the newest version the table was checked against: `table checked through Kubernetes 1.35`. A target newer than that says so: `removals after 1.35 are not known to this podlight`.

### The target version

- By default, the next minor after the server's version (from `/version`).
- `:deprecations 1.34` picks one.
- Every removal at or before the target counts. An upgrade that skips minors is covered, and so is an API already removed that something still uses (a Helm release that no longer upgrades).

### What is checked

1. **Helm releases.** The deployed revision's manifest of every release in scope, decoded as the Helm views already do. Each document's `apiVersion`/`kind` is matched against the table. This is the strongest signal: `helm upgrade` fails on it.
2. **Last-applied configuration.** For each kind in the table that the cluster still serves, a metadata-only list (`PartialObjectMetadata`). It reads the `kubectl.kubernetes.io/last-applied-configuration` annotation's `apiVersion`, which is what the user last applied.
3. **Clients still calling them.** The API server's own metric, `apiserver_requested_deprecated_apis{group,version,resource,removed_release}`, read from `GET /metrics`. It needs permission to read `/metrics`. Without it, the view says so and the other checks still run.

Server-side apply's managed fields are not read; their `apiVersion` is often the conversion target, not what the client sent.

### Terminal UI

- `:deprecations [VERSION] [ns|all]` (alias `:deprecated`) opens a table: SOURCE (helm, applied, requests), OBJECT (kind/namespace/name, or the resource for requests), API, REMOVED IN, REPLACE WITH, NOTE.
- Sorted by removal version, then source.
- The title gives the target and the table's version: `Deprecated APIs → 1.34 (table checked through 1.35)`.
- An empty result says `nothing found that 1.34 removes`, and lists which checks ran.
- `enter` on a helm row opens the release, and on an applied row the object's YAML. `d` on an applied row describes it.

### Web UI

A **Deprecated APIs** page under the cluster menu: the same table, and a target version field.

### MCP

A read tool, `deprecated_apis`, with arguments target version (optional) and namespace (optional). It returns the rows as JSON, and also the table version and the checks that could not run.

## Surfaces

- [ ] Terminal UI: `:deprecations`, `enter`/`d` on rows.
- [ ] `ctrl-p` palette: "Deprecated APIs".
- [ ] `draw_help`: the command.
- [ ] `ctrl-k` explain: the requests (Helm Secrets, metadata lists, `GET /metrics`) and the nearest kubectl commands:
  - `kubectl get --raw /metrics | grep apiserver_requested_deprecated_apis`;
  - `kubectl get KIND -A -o jsonpath=...last-applied...`;
  - `helm get manifest`.
- [ ] Read-only mode: only reads.
- [ ] Web UI: the page and its endpoint `GET /api/deprecations`.
- [ ] MCP: `deprecated_apis` (read).
- [ ] README: Features, and a line in "Releasing" that a podlight release checks the table against the deprecation guide when a new Kubernetes minor is out.
- [ ] Config file: none.

## Acceptance criteria

1. Unit tests:
   - table lookup (removed at, before or after the target; a group/version never removed);
   - the default target from a server version (`v1.33.4+k3s1` → 1.34);
   - matching a Helm manifest's documents;
   - reading `apiVersion` from a last-applied annotation, including invalid JSON (ignored);
   - parsing the metric lines with their labels.
2. On kind:
   - a Helm release whose manifest holds a `policy/v1beta1` PodDisruptionBudget (a release Secret written by the test, since a current cluster refuses to install one) shows as a helm row;
   - an object applied with a last-applied annotation edited to an old `apiVersion` shows as an applied row;
   - `kubectl get --raw /apis/flowcontrol.apiserver.k8s.io/v1beta3/...`, when the kind version still serves it, shows as a requests row. Otherwise this is checked through a unit test only.
3. The web page and the MCP tool give the same rows.

## Edge cases

- **A cluster with thousands of Helm releases**: releases are read one Secret per release (the deployed one, by label `status=deployed`), not every revision.
- **A kind the cluster no longer serves**: its metadata list is skipped. Helm rows still find it.
- **The `/metrics` counters** count since the API server started, so a client fixed since then still shows until a restart. The row says the count and that it is a counter.
- **CRDs' own deprecated versions** (a CRD marking a version deprecated): not in the table. Shown when `GET /metrics` reports them, since that metric covers CRDs too.

## Out of scope

- Local manifest files.
- Rewriting manifests to the new version.
- Checking a cluster's add-ons (CNI, ingress controller) for compatibility.

## Notes

- The table is code (`src/deprecations.rs`), not fetched at run time, so podlight works offline. It needs a look with each Kubernetes minor release.
