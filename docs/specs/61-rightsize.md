# 61. Right-sizing

Status: done · Roadmap: #61 · Branch: `feat/insights`

## Goal

Requests are usually guessed once and never revisited. Requests set too high waste money; cost (`:cost`) already shows the idle share. Requests set too low get pods evicted or throttled. This suggests each container's CPU and memory requests from what it actually used, and applies them through the CPU/memory form podlight already has.

## Behavior

### Where usage comes from

- **Prometheus** (found as the `H` charts find it, or `PODLIGHT_PROMETHEUS_URL`), over a window of 7 days by default (`:rightsize -w 1d`), at most 30 days. Per container:
  - CPU: the 95th percentile of the 5-minute rate, `quantile_over_time(0.95, rate(container_cpu_usage_seconds_total{...}[5m])[W:5m])`.
  - Memory: the maximum of `container_memory_working_set_bytes` over the window.
  - The pods of a workload are joined by taking the highest of them. Its pods now are found by owner references (ReplicaSet → Deployment); pods replaced within the window, which Prometheus still has, by the names their controller gives (`NAME-HASH-xxxxx`, `NAME-N`, `NAME-xxxxx`, where the pod-template-hash (1 to 10 characters) and the 5-character suffix use only the characters Kubernetes generates them from, `bcdfghjklmnpqrstvwxz2456789`, so a Job's `web-migrate-k2x9p` is not taken for Deployment `web`). When several workloads' names fit a pod, the longest name wins (`web-agent-x7k2p` goes to DaemonSet `web-agent`, not Deployment `web`).
  - When Prometheus is found but a query fails, or both queries answer with no series for the scope (it does not scrape the cAdvisor metrics), metrics-server is used and the box above the table says why.
- **Without Prometheus**: metrics-server. The view samples container usage every 15 seconds while it is open, from when it opened (CPU: the p95 of the samples; memory: their maximum). Suggestions show `~` (`~10m`), the WINDOW column the time sampled (`~ 4m`), and the title says suggestions get better with Prometheus. Nothing is suggested before 2 minutes of samples.
- The web and MCP servers each keep such a sampler for every context and namespace asked for (32 at most; the one asked for longest ago goes first), so clients that ask for different namespaces in turn each get their samples; a switch to another context drops them, and samples that nobody asked for for an hour are dropped. The time between two stretches of sampling does not count as sampled. A sampler starts with the first request and samples while requests keep coming, stopping 10 minutes after the last (the page asks again every 15 seconds while it shows metrics-server suggestions; an agent calls the tool again after 2 minutes).

### The suggestion

- **CPU request**: p95 × 1.15, rounded up to 5m (below 100m) or 10m, at least 10m.
- **Memory request**: max × 1.15, rounded up to 1Mi (below 128Mi) or 8Mi, at least 16Mi.
- **Memory limit**: when the container has one below the suggested request, or below max × 1.3, the suggestion raises it to max × 1.3, rounded the same way. A higher limit is kept.
- **CPU limit**: never changed. A suggested CPU request above the container's CPU limit is capped at the limit, and the row notes `at its CPU limit: throttled, raise the limit to know its need` (a throttled container's usage says less than its need).
- A request within 20% of the suggestion is shown as `ok`, and nothing is suggested.

### Terminal UI

- `:rightsize [ns|all] [-w WINDOW]` (alias `:rs-suggest`) opens a table of the containers of Deployments, StatefulSets and DaemonSets in scope, one row per workload and container:
  - WORKLOAD, CONTAINER, PODS;
  - CPU REQ, CPU P95, CPU SUGGEST;
  - MEM REQ, MEM MAX, MEM SUGGEST, MEM LIM;
  - SAVING: the monthly cost difference for all its pods, priced as `:cost` prices them, with a minus sign for raises;
  - WINDOW: the window used (`7d`, `3d of 7d`) or the time sampled (`~ 4m`); NOTE (`HPA scales on CPU`).
- A box above the table says where the usage came from, and how many containers would change and the total saving.
- Rows that would change come first, then by saving.
- `enter` or `R` opens the existing CPU/memory form for that workload with the suggested values filled in for that container, each beside the old value as the form already shows changes. Applying goes through the form, so read-only mode refuses it there.
- `ctrl-r` reads again (the metrics-server samples so far are kept). `d` describes the workload, `y` shows its YAML.

### Web UI

A **Right-size** page with the same table and a window field. Clicking a row shows its values (now, used, suggested); its **Apply…** button opens the existing CPU/memory form card for the workload with the values filled in (hidden in read-only mode).

### MCP

A read tool, `rightsize`, with arguments namespace (optional) and window (optional). It returns the rows with current values, usage, suggestions and the source (prometheus or metrics-server and its duration). Agents apply with the existing `set_resources` tool; its description says so.

## Surfaces

- [ ] Terminal UI: `:rightsize`, `enter`/`R`, `ctrl-r`.
- [ ] `ctrl-p` palette: "Right-size requests".
- [ ] `draw_help`: the command and keys.
- [ ] `ctrl-k` explain: the PromQL queries (or the metrics-server request), and a `kubectl set resources` line for the selected row's suggestion.
- [ ] Read-only mode: the view reads. Applying goes through the form, which `denied()` already guards.
- [ ] Web UI: the page and its endpoint `GET /api/rightsize`.
- [ ] MCP: `rightsize` (read).
- [ ] README: Features.
- [ ] Config file: none. The margins and rounding are fixed.

## Acceptance criteria

1. Unit tests:
   - the rounding and minimums;
   - the 20% "ok" band;
   - the memory-limit rule (below the request, below max × 1.3, a higher limit kept);
   - pods joined by maximum;
   - the saving sign;
   - parsing of Prometheus vector results;
   - no suggestion before 2 minutes of metrics-server samples.
2. On kind (metrics-server, no Prometheus): a Deployment requesting 500m CPU and 512Mi, which idles, shows a `~` suggestion near the minimums after 2 minutes. `enter` opens the form with those values, and applying changes the Deployment.
3. The PromQL path is checked against a Prometheus on kind if one can be installed with one manifest. Otherwise it is checked with recorded responses in unit tests.
4. The web page and the MCP tool give the same rows.

## Edge cases

- **Containers without a request**: CPU REQ shows `-` and the suggestion is shown, never `ok`.
- **Init and ephemeral containers**: left out.
- **A workload younger than the window**: the window used is shown in WINDOW (`3d of 7d`).
- **CronJobs and Jobs**: left out; their usage comes in bursts that a p95 over days hides.
- **Only one resource measured** (Prometheus has the CPU series of a container but not its memory, or the reverse): only the measured resource gets a suggestion; the other shows `-` (not `ok`, and never a cut to the minimum).
- **A workload with an HPA on CPU**: the row notes `HPA scales on CPU`, because a lower request makes it scale out sooner.

## Out of scope

- Applying suggestions to many workloads at once.
- Vertical Pod Autoscaler objects (reading or writing them).
- Node right-sizing.

## Notes

- Prometheus needs only the cAdvisor metrics most installs scrape. The same queries already work for `H`.
