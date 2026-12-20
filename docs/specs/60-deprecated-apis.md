# 60. Deprecated APIs before a cluster upgrade

Status: done · Roadmap: #60 · Branch: `feat/insights`

## Goal

Before a cluster is upgraded, the user needs to know what will break: manifests, Helm charts and clients still written against an API version the next Kubernetes removes. The API server converts stored objects to every version it serves, so listing objects does not tell how they were written. This view gathers the signals that do tell, against a table of removed APIs, for the version the user is about to upgrade to.

## Behavior

### The table

- podlight embeds the list of removed APIs from the official deprecation guide (kubernetes.io/docs/reference/using-api/deprecation-guide). Each row holds:
  - the group/version and kind;
  - the release that removes it;
  - the replacement version;
  - a note when the replacement changes fields, e.g. HPA `autoscaling/v2beta2` → `v2`.
- It covers every removal from 1.16 up to the newest Kubernetes release at the time of writing. The implementer checks the guide then. Checked against the guide of Kubernetes 1.37 (2026-12-13), whose newest removal is in 1.32.
- Where the guide's replacement was itself removed since, the row names today's: `flowcontrol.apiserver.k8s.io/v1beta1` → `v1` (not `v1beta2`), and PodSecurityPolicy → Pod Security Admission (no API).
- The view names the newest version the table was checked against: `table checked through 1.37`. A target newer than that says so: `removals after 1.37 are not known to this podlight`.

### The target version

- By default, the next minor after the server's version (from `/version`).
- `:deprecations 1.34` picks one.
- Every removal at or before the target counts. An upgrade that skips minors is covered, and so is an API already removed that something still uses (a Helm release that no longer upgrades).

### What is checked

1. **Helm releases.** The deployed revision's manifest of every release in scope, decoded as the Helm views already do. Each document's `apiVersion`/`kind` is matched against the table. This is the strongest signal: `helm upgrade` fails on it. A document that is not readable as YAML, or is past the parser's limits (`yamlsafe`), is skipped, and the check's line says how many were.
2. **Last-applied configuration.** For each kind in the table that the cluster still serves, a metadata-only list (`PartialObjectMetadata`). It reads the `kubectl.kubernetes.io/last-applied-configuration` annotation's `apiVersion`, which is what the user last applied. Events are not listed: components write them, nobody applies them, and there are many. Cluster-scoped kinds are listed only for all namespaces. A kind that cannot be listed (403) is named in the check's line, and the others still count.
3. **Clients still calling them.** The API server's own metric, `apiserver_requested_deprecated_apis{group,version,resource,removed_release}`, read from `GET /metrics`. It needs permission to read `/metrics`. Without it, the view says so and the other checks still run. That metric is a gauge set to 1, so the count comes from `apiserver_request_total` for the same group, version and resource. It is cluster-wide whatever the namespace. A deprecated API with no removal release set (CRD versions marked deprecated, core `v1` Endpoints since 1.33) shows with REMOVED IN `not planned`, after the others.

Server-side apply's managed fields are not read; their `apiVersion` is often the conversion target, not what the client sent.

### Terminal UI

- `:deprecations [VERSION] [ns|all]` (alias `:deprecated`) opens a table: SOURCE (helm, applied, requests), OBJECT (kind/namespace/name, `release NS/NAME: Kind/name` for helm, or the resource for requests), API, REMOVED IN, REPLACE WITH, NOTE. Without `ns|all` it takes the namespace on screen, as `:doctor` does.
- Sorted by removal version, then source.
- The title gives the target and the table's version: `Deprecated APIs → 1.34 (table checked through 1.37)`.
- A box above the table lists which checks ran (and what they read, or why not). An empty result says `nothing found that 1.34 removes` there.
- `enter` on a helm row opens the release, and on an applied row the object's YAML. `d` on an applied row describes it.

### Web UI

A **Deprecated APIs** page under the cluster menu: the same table, and a target version field.

### MCP

A read tool, `deprecated_apis`, with arguments target version (optional) and namespace (optional). It returns the rows as JSON, and also the table version and the checks that could not run.

## Surfaces

- [x] Terminal UI: `:deprecations`, `enter`/`d` on rows.
- [x] `ctrl-p` palette: "Deprecated APIs".
- [x] `draw_help`: the command.
- [x] `ctrl-k` explain: the requests (Helm Secrets, metadata lists, `GET /metrics`) and the nearest kubectl commands:
  - `kubectl get --raw /metrics | grep apiserver_requested_deprecated_apis`;
  - `kubectl get KIND -A -o jsonpath=...last-applied...`;
  - `helm get manifest`.
- [x] Read-only mode: only reads.
- [x] Web UI: the page and its endpoint `GET /api/deprecations`.
- [x] MCP: `deprecated_apis` (read).
- [x] README: Features, and a line in "Releasing" that a podlight release checks the table against the deprecation guide when a new Kubernetes minor is out.
- [x] Config file: none.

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
   - `kubectl get --raw /apis/flowcontrol.apiserver.k8s.io/v1beta3/...`, when the kind version still serves it, shows as a requests row. Otherwise this is checked through a unit test only. (kind 1.37 no longer serves it; its deprecated core `v1` Endpoints showed as a `not planned` requests row.)
3. The web page and the MCP tool give the same rows.

## Edge cases

- **A cluster with thousands of Helm releases**: releases are read one Secret per release (the deployed one, by label `status=deployed`), not every revision.
- **A kind the cluster no longer serves**: its metadata list is skipped. Helm rows still find it.
- **The `/metrics` counters** count since the API server started, so a client fixed since then still shows until a restart. The row says the count (from `apiserver_request_total`) and that it is a counter.
- **CRDs' own deprecated versions** (a CRD marking a version deprecated): not in the table. Shown when `GET /metrics` reports them, since that metric covers CRDs too.

## Out of scope

- Local manifest files.
- Rewriting manifests to the new version.
- Checking a cluster's add-ons (CNI, ingress controller) for compatibility.

## Notes

- The table is code (`src/deprecations.rs`), not fetched at run time, so podlight works offline. It needs a look with each Kubernetes minor release.
