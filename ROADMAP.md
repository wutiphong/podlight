# podlight roadmap

This file tracks what podlight already has and what is planned next. Update it in the same commit as each finished feature: move the item from the roadmap to the done table, and add its commit.

Status: `todo` · `doing` · `done`

A planned feature gets a spec in [docs/specs](docs/specs/README.md) before its code, and its row links to it.

## Done

All features below are tested on a kind cluster and pushed to `main`.

| Group | Feature | Keys / command | Commit |
|---|---|---|---|
| Browsing | Browse any resource, including CRDs (via discovery), by short name | `:po` `:deploy` `:svc all` | initial |
| Browsing | Drill down: ns → pods, workload/svc → pods, node → pods, pod → containers | `enter` | initial |
| Browsing | Filter, sort (name/age/cpu/mem), wide columns | `/` `N` `A` `C` `M` `w` | initial |
| Browsing | Switch context / namespace | `:ctx` `0` | initial |
| Browsing | Relations: jump to owner, pods using a ConfigMap/Secret/PVC/SA, xray tree | `o` `U` `X` | `a239de7` |
| Browsing | Filter forms: faults only, inverse, fuzzy, label selector | `ctrl-z` `/!` `/-f` `/-l` | `7a1432e` |
| Browsing | Copy name, namespace/name, or a whole text view to the clipboard (OSC 52) | `Y` `ctrl-y` | `8354271` |
| Actions | Describe, YAML, edit, delete | `d` `y` `e` `ctrl-d` | initial |
| Actions | Scale deploy/sts/rs | `s` | port-forward + scale |
| Actions | Rollout restart deploy/sts/ds | `r` | `61c3a75` |
| Actions | Mark rows, then delete/restart/cordon them together | `space` | `61c3a75` |
| Actions | Node cordon / uncordon / drain (Eviction API) | `c` `u` `n` | `61c3a75` |
| Actions | CronJob trigger now / suspend / resume | `t` `s` | `61c3a75` |
| Actions | Show decoded Secret values | `x` | `61c3a75` |
| Actions | Roll a deployment back to the previous revision, or to a chosen ReplicaSet | `u` | `f947f2e` |
| Helm | Releases: list, history, values, manifest, rollback, uninstall (read from Secrets, no helm needed to browse) | `:helm` `v` `m` `r` `ctrl-d` | `9a4cd4e` |
| Logs | Stream logs, follow, previous, search, wrap | `l` `p` `f` `/` `w` | initial |
| Logs | Logs of all containers in a pod | `a` | `61c3a75` |
| Logs | Logs of every pod of a workload (up to 20 pods) | `l` on deploy/sts/ds/rs/job/svc | `61c3a75` |
| Logs | Timestamps and time window (tail 500, 1m–1h) | `t` `0`–`5` | `61c3a75` |
| Logs | Save log/YAML/describe to a file | `ctrl-s` | `61c3a75` |
| Shell | Shell into a container (kubectl exec) | `s` | initial |
| Shell | Attach and ephemeral debug container | `T` `D` | `8478e60` |
| Shell | Node shell through a temporary privileged pod | `s` on a node | `78783a7` |
| Port-forward | Port-forward pod/container/service, built in (no kubectl) | `F` `:pf` | port-forward + scale |
| Metrics | CPU/MEM columns and header gauge | automatic | CPU/MEM charts |
| Metrics | Pod/node/cluster charts, last 15 minutes | `m` `:top` | CPU/MEM charts |
| Metrics | Fetch metrics only for the namespace on screen | automatic | metrics scope |
| Reports | Doctor: health scan graded A–F | `:doctor` `podlight doctor` | `fa85ebb` |
| Reports | Cost: monthly cost and idle share (OpenCost-like) | `:cost` `podlight cost` | `5de9d43` |
| UX | Command palette: search every command and row action, with its key | `ctrl-p` | `edf6dcc` |
| UX | Overview home: doctor grade, cost, nodes, problem list | `:overview` | `c344362` |
| UX | Details pane beside the table: facts, containers, conditions, events, doctor | `i` | `d25daa2` |
| UX | `--readonly` mode: refuses every change to the cluster, READ-ONLY badge | `--readonly` | `c628095` |
| UX | Command history: back / forward, previous command, recall at `:` | `[` `]` `-` | `e4e5f7b` |
| Browsing | Events view (newest first, warnings only), events of any object, WARN column on pods | `:events` `:warnings` `E` `W` | `dd96582` |
| Actions | Set container image, resize CPU/memory (pods in place) | `I` `R` | `ef11017` |
| Port-forward | Auto-forward from the `podlight.io/port-forwards` annotation, several pairs per prompt, open in a browser | `F` `:pf` `enter` | `5fa370a` |
| Browsing | RBAC: role rules, binding subjects, ServiceAccount policies, who-can | `enter` `:who-can` | `f3ff5d7` |
| UX | Config file: aliases, hotkeys, plugins, skin, custom columns | `~/.config/podlight/config.yaml` | `e2a8dff` |
| Actions | Kubeconfig from a ServiceAccount (TokenRequest), force finalize | `K` `ctrl-x` | `66381a8` |
| Shell | Save a table as CSV, copy files in and out of pods (kubectl cp) | `ctrl-s` `ctrl-t` | `1a8d733` |
| Port-forward | HTTP benchmark through a port-forward: throughput, status codes, latency percentiles | `b` in `:pf` | `78492d2` |
| UX | Pulses: live per-kind health cards with fault trends, cluster CPU/MEM | `:pulses` | `7d5e317` |
| UX | Explain a view: the API call and the kubectl/helm commands that fetch the same data | `ctrl-k` `:kubectl` | `f39b152` |
| UX | Activity history of reads, writes and commands, kept across sessions, filtered by kind | `:history` `t` | `bc601d5` |
| Manifests | Browse local manifests (view, diff, apply, edit), create from templates | `:dir` `:new` | `45f135c` |
| Security | Image vulnerability scan with trivy or grype, per-image severity counts and findings | `V` | `f5a7bf2` |
| Metrics | Prometheus history charts (CPU, memory, network) over a chosen range, auto-detected or PODLIGHT_PROMETHEUS_URL | `H` | `19c19e2` |
| Web | Web UI, phase 1: local server (127.0.0.1, token), any resource with YAML/describe/events/logs, restart/scale/delete, events, doctor, cost, history, kubectl explain | `podlight web` `--web` `:web` | `d4db9d8` |
| Web | Web UI, phase 2: overview home page, pulses, terminals (shell, attach, ephemeral debug) over WebSocket with xterm.js, port-forwards with open and HTTP benchmark | Overview, Pulses, Terminal tab, Port-forwards | `51c0571` |
| Web | Web UI, phase 3: Helm releases (history, values, manifest, rollback, uninstall) and relations (owner, used-by, xray) | Helm releases, Relations tab | `a38b54f` |
| Web | Web UI, phase 4: edit YAML in the page, rollout undo, set image, resources, cordon/uncordon/drain, CronJob trigger/suspend/resume, force finalize, ServiceAccount kubeconfig, decoded secrets, file download/upload; confirms show the kubectl command | More…, Edit, Decoded, Files tabs | `644671a` |
| Web | Web UI, phase 5: live CPU/MEM columns on pods and nodes, Metrics tab charts with requests/limits, cluster charts, Prometheus history charts | Metrics, History tabs, Cluster metrics | `e0e3fdb` |
| Web | Web UI, phase 6: RBAC rules, subjects, policies and who-can; image vulnerability scans; local manifests (browse, diff, apply) and templates | Rules/Subjects/Policies, Vulns tabs, Who can, Manifests | `6f4bcb6` |
| Web | Web UI, phase 7: the config file in the page: aliases, hotkeys, plugins, skin colours, custom columns, and a Config page that edits it | Find a resource, Plugins…, Config | `7bff4e4` |
| AI | MCP server for AI agents: 50 tools covering every feature (read-only hides writes), HTTP on 127.0.0.1 with a persistent token, or stdio; live call log view and history | `:mcp` `--mcp` `podlight mcp` | `8845e9c` |
| AI | MCP config: `mcp.readonly`, `mcp.port`, and which tools are on (`mcp.tools` / `mcp.disable`: names, `prefix*`, `read`, `write`), checked for typos; `podlight mcp --list` | config `mcp:` | `833bfff` |
| AI | MCP tools view: turn each tool on or off, all write tools off, MCP read-only; saved to the config's `mcp:` section and applied to the running server | `:mcp tools` `t` | `6020565` |
| AI | MCP: tool switches on the web Config page; running servers re-read the config and send `tools/list_changed` (HTTP event stream, stdio); checked with Claude Code 2.1.337 | Config page | `30f1abb` |
| Actions | CPU/memory form instead of a one-line prompt: a field per request and limit for each container, step through common values, limit = request, checked as you type (TUI `R` and the web UI) | `R` | `07e8706` |
| Web | CPU/memory form laid out as a card per container: steppers, common values to click, the old value beside a changed one, problems in place, and the kubectl command for the new values | Resources… | `026483e` |
| Security | Review fixes, batch 1: a write on one object refuses an empty, `.` or `..` name (an empty name reached the collection, so delete removed every pod in the namespace); a 60s read timeout on ordinary requests (a dropped connection left views loading forever), with a separate client for logs, exec and port-forwards; the CPU/memory form closes on a context switch; `--` before the image given to trivy or grype | — | `adbade7` |
| Security | Review fixes, batch 2: the web UI and MCP read manifests only under the start directory (or `$PODLIGHT_MANIFEST_ROOT`) and never in hidden directories such as `.docker`; the MCP log file keeps no answers that can hold secret values, cuts long arguments, is 0600 and rotates at 4 MiB; `ctrl-s` saves to a private `saved` folder in the state directory instead of the shared temp directory; the web API refuses requests from other 127.0.0.1 ports (`Sec-Fetch-Site`) and port-forward links use the other loopback name so the app does not get the cookie; the MCP token file is created 0600; release build jobs are read-only, actions pinned to commit SHAs, Dependabot keeps them current | — | `293ddaf` |
| Reliability | Review fixes, batch 3: a panic in a background task ends the TUI with the terminal restored instead of drawing over a broken one; `enter` cannot answer a confirm in its first 400 ms (type-ahead), `y` always can; a context switch clears the details pane, the last doctor report, the overview underneath and late metrics of the old cluster, and says when the MCP server stays on another context; a list answer older than the newest request is dropped; the web UI copies its connection out of the lock before calling the cluster; RBAC policies and who-can work with partial (namespace-only) access and show `resourceNames`; benchmarks send only GET/HEAD in read-only mode; `--` before the object name for `kubectl describe`; port-forward accept errors back off; key specs with Unicode no longer panic; prices must be finite | — | `6abd828` |
| Performance | Review fixes, batch 4: list polling backs off to five times the last load time on big or slow clusters; metrics polls reuse node allocatable for 60s instead of listing full Nodes every 2s; the doctor lists ConfigMaps as metadata only and leaves out Helm, ServiceAccount-token and bootstrap Secrets server-side; Helm release lists fetch only labels, then the newest revision of each release, instead of every revision; the history file rotates at 4 MiB; plugin, diff, apply and copy output is capped at 8 MiB per stream (the child is killed past it) and background commands get a closed stdin | — | `462bcd9` |
| Infra | Automatic security checks: `security.yml` runs cargo audit and zizmor weekly, on dependency or workflow changes, and gates every release; release builds drop the shared cache and attest each archive (build provenance); before the tap token is used the release job verifies checksums, attestations and that the formula points only at this release; Dependabot alerts, security updates and secret scanning with push protection turned on | — | `ff7f00e` |
| Reliability | Review fixes, batch 5: MCP `exec` keeps at most 8 MiB of each stream and then stops the command; a context switch in the TUI says when the web UI stays on another context, as it did for the MCP server; pod lists reuse their warning-event counts for 30s instead of listing every warning event on each refresh; Pulses counts Events from one item plus `remainingItemCount` and downloads only warnings, and a slow sample waits five times as long before the next; the README warns about plugins that run a shell, with a safe pattern (tested) | — | `cb978a3` |
| UI | Color themes: 11 built-in (terminal default, 5 dark, 3 light, high-contrast, mono), `theme:` in the config with `skin:` over it; `:theme` previews live and saves, `esc` restores; the web UI's Config page picks and saves the same themes (allowed in read-only) and colors the page from them; every `ui.rs` color is a palette role; a test keeps text 4.5:1 and status 3:1 against each background | — | `cd3c490` |
| UI | 12 more themes from editors and IDEs (one-dark, monokai, github-dark, solarized-dark, rose-pine, everforest-dark, kanagawa, night-owl, darcula; one-light, gruvbox-light, rose-pine-dawn), colors taken from each theme's published palette and held to the same contrast test; mono's one accent now marks errors while healthy rows stay plain | — | `af2616f` |
| UI | 16 more themes (ayu dark/mirage/light, catppuccin frappé/macchiato, tokyo-night-storm, nightfox, dayfox, sonokai, iceberg dark/light, flexoki dark/light, cobalt2, poimandres, oxocarbon), 39 in all; THIRD_PARTY_THEMES.md credits every borrowed theme with its copyright and license (all MIT, Darcula Apache-2.0 with JetBrains' NOTICE), ships in the release archive and Homebrew prefix, and a test fails when a theme is missing from it | — | `1c6f758` |
| UI | `green-screen` theme (green phosphor: brighter is more urgent); `:theme`, its names (`:theme ca` → catppuccin-mocha), `history`, `web`, `mcp` and `kubectl` in the `:` autocomplete; the web UI's help lists themes and Find a resource takes `theme [NAME]` and finds Config by "theme" | — | `0e7fe19` |
| UI | `amber-screen` theme: amber phosphor, brighter is more urgent, like green-screen | — | `aa1ae20` |
| UI | `:theme` shows a sample screen beside the list (pods healthy, selected, warning, failing, completed and marked; a doctor list; CPU/MEM charts; footer badges; a search match), drawn by the real views' color rules in the theme under the cursor | — | `b0f136a` |
| UI | Theme review fixes: the web page keeps its own colors under terminal/mono (no ANSI label/key/mark on the light page); the web UI and MCP server use `--config` like the TUI; `:theme NAME` on the Themes view keeps the cursor on NAME; `dim` held to 3:1 and fainter than `muted` in every theme; MCP badge color a skin can't change; new `:` completions after the old ones (`:h` stays helm); web ctrl-k notes the theme picker; MCP `list_themes`/`set_theme`; the theme line keeps CRLF, a comment and a quoted key; an unknown theme warns and falls back to terminal instead of dropping the whole config | — | `2e8c21a` |
| UI | Web Config page: a sample of every theme (pods table with selected, warning and failing rows, keys, badges, a button) built from the page's own styles in that theme's colors; click one to use and save it | — | `b2d33dc` |
| Infra | Stricter release gates: the tag must be on `main`, and the tagged source must pass fmt, clippy and tests; `cargo deny` (`deny.toml`: advisories, yanked crates, allowed licenses, crates.io only) next to cargo audit; CodeQL (Rust and workflows, `security-extended`) on every push, pull request and weekly, and no open code scanning alert for the tag; each binary checked for its CPU and version; archives checked for exactly the expected files before anything is published; `brew install`, `brew test` and `brew audit --strict` of the new formula on macOS and Linux before the tap job (in the `release` environment) pushes it. serde_json 1.0.157 for RUSTSEC-2026-0649/0650/0659 | — | `bc68601` |
| Security | serde_yaml's time grows with the square of `[`/`{` nesting (64 KiB took seconds; the 2 MiB `PUT /api/config` accepts would take hours): the config refuses more than 1 MiB or 4096 brackets before parsing. Tests that alias bombs and deep JSON/YAML stay refused, the basis on which CodeQL's two `rust/unsafe-deserialization` alerts were dismissed | — | `e80bbcb` |
| UI | Regex row filter: `/-r regex` and `/!-r regex` (any case) in the terminal UI and the web UI's filter box; a pattern that does not compile hides nothing and says why (TUI title, red box with a tooltip on the web). The regex crate runs in linear time, and the last pattern is cached since tables filter every frame | `/-r` | `9b76505` |
| UI | The `/` filter is a regex by default (`/\b0/\d+`, `/!\b0/\d+`), any case, in the terminal and web UI; text that is not a valid regex is matched as written, so a half-typed pattern never blanks the table. Replaces `-r`, which was never released | `/` | `b896a29` |
| Infra | jiff instead of chrono for every timestamp (chrono is marked unmaintained, RUSTSEC-2026-0543; kube and k8s-openapi already use jiff), so `deny.toml` ignores no advisory; ten crates fewer in `Cargo.lock`. History and MCP log files written before still read (a test pins it) | — | `bdda1ad` |
| Infra | Release builds both macOS targets in one job, and installs, tests and audits the formula from the job's own archives (`file://`) on macOS and x86_64 Linux before anything is published, instead of after; `workflow_dispatch` runs it as a dry run that publishes nothing | — | `1bfa9ae` |
| UI | Log filter: `/` keeps the matching lines (a regex, any case; `/!text` the others), the title counts them, `Y` and `ctrl-s` take only those; YAML and describe search with the same rules; web UI log filter and MCP `logs` `filter` too | `/` | `1e2e289` |
| Browsing | Sort by any column: `>`/`<` step through the columns on screen, `S` reverses, the header marks the sorted column; ages, quantities and numbers in text sort by value, empty cells last; MCP `list_resources` `sort` | `<` `>` `S` | `921c4b6` |
| Actions | Kill pods: `K` deletes the marked or selected pods at once (grace period 0) after a confirmation, for pods stuck in Terminating; web UI More… → Kill, MCP `kill_pod` | `K` | `b9681cf` |
| Browsing | Workloads view: deployments, statefulsets, daemonsets, jobs and cronjobs in one table (READY, STATUS, INFO), each row with its kind's keys; MCP `list_workloads` | `:workloads` `:wl` | `b0eebf8` |
| Browsing | Favorite namespaces on `1`–`9`: the config's `favorites`, or the namespaces visited with this context; listed in the header and `ctrl-p` | `1`–`9` | `a679536` |
| Helm | Install a chart from the added repositories, edit a release's values and upgrade it (same or another chart version), manage repositories; TUI, web UI and MCP ([spec](docs/specs/44-helm-install.md)) | `:charts` `:repos` `e` `U` `i` | `e1228b1` |
| Columns | Show, hide and order a list's columns from the screen, saved to the config's `columns:`; TUI and web UI ([spec](docs/specs/45-columns-picker.md)) | `O`, Columns… | `8847a36` |
| Edit data | Edit ConfigMap and Secret data as plain keys and values (Secrets decoded), sending only changed keys with the resourceVersion read; TUI, web UI and MCP `edit_data` ([spec](docs/specs/46-edit-data.md)) | `v`, Data tab | `0a3ddc0` |
| Namespaces | Several namespaces at once, merged with a NAMESPACE column; TUI, web UI and MCP ([spec](docs/specs/47-several-namespaces.md)) | `:pods a,b`, `-n a,b` | `7962797` |
| Contexts | Manage kubeconfig contexts without kubectl: rename, delete (with orphaned cluster and user), set kubectl's default, add another kubeconfig's contexts; TUI and web UI ([spec](docs/specs/48-contexts.md)) | `:ctx` `R` `ctrl-d` `D` `a` | `b381bab` |
| Live lists | Resource lists watch the API server (`kubectl get -w`) instead of polling: changes show within a second, AGE keeps counting, polling stays for lists that cannot be watched or with `watch: false`; TUI and web UI ([spec](docs/specs/49-watch.md)) | `ctrl-r` | `30c95b6` |
| Mouse | The terminal UI takes the mouse when turned on (`mouse: true`, `:mouse`): wheel scrolls, click selects, header click sorts, double click opens, right click opens the action menu ([spec](docs/specs/50-mouse.md)) | `:mouse` | `240e4e8` |
| Xray view | Every workload of a namespace as a live tree colored by health, broken branches open, each node with its kind's keys (`:xray [kind] [ns\|all]`, `X`); web Xray page and MCP `xray` tool ([spec](docs/specs/51-xray.md)) | `:xray` `X` | `e478be0` |
| JSON logs | JSON lines laid out as indented JSON, and a jq filter over them (built-in jaq engine); web logs tab and MCP `logs` too ([spec](docs/specs/52-log-json.md)) | `J` `\|` | `212a9ad` |
| Start view | The first view as a `:` command: `start:` in the config file, or `-c` for one run, on top of the overview; commands that do not open a view are refused ([spec](docs/specs/53-start-view.md)) | `start:` `-c` | `107800d` |
| Update check | At most every six hours (and again after an upgrade), ask GitHub for a newer release; a footer badge and the header show it, and a flash says how to upgrade (brew or the release page); TUI and web UI, off with `update_check: false` ([spec](docs/specs/54-update-check.md)) | `update_check:` | `69628af`, badge `24526f8` |
| Autocomplete | The `:` prompt lists the candidates for the word being typed (commands, aliases, resources, then namespaces, contexts, kinds, themes, verbs); `tab`/`shift-tab` walk them ([spec](docs/specs/55-autocomplete.md)) | `:` `tab` | `f3f477d` |
| Lists in pages | Lists are read in pages of 500 (`limit`/`continue`, as kubectl): the first rows show at once with `loading … of ~N`, the watch starts once the list is whole; web UI and MCP page too ([spec](docs/specs/56-list-paging.md)) | automatic | `13065f5` |
| Certificates | Doctor reads `kubernetes.io/tls` Secrets and reports certificates expired (error), expiring within 14 days (warn) or 30 days (info, not for cert-manager Secrets), not valid yet or unreadable, and cert-manager Certificates that are not Ready; the Secret list's wide columns add EXPIRES; TUI, web UI and MCP ([spec](docs/specs/59-cert-expiry.md)) | `:doctor` `w` | `66de69e` |
| Revision diff | What changed between two revisions: a Deployment's, StatefulSet's or DaemonSet's pod template (`=`, a ReplicaSet against the current one, two marked against each other), a Helm release's values or manifest (`=` in its history), any two by number (`:diff`); `u` in the diff rolls back to the older side; web Revisions tab and Helm Diff, MCP `diff_revisions` ([spec](docs/specs/57-revision-diff.md)) | `=` `:diff` | `7b745fa` |
| Why not running | Why a pod or workload is not running: the scheduler's message and each node's taints, selector, affinity, cordon and free CPU/memory against the requests, unbound PVCs, missing ConfigMaps, Secrets or keys, image pulls and pull secrets, crashes (exit code named, OOMKilled with the limit, the last 20 log lines), failing probes, stuck deletions, evictions; on a workload, FailedCreate (quota), a stuck rollout, a failed Job, then its unready pods; each finding with the key to press next; web Why tab, MCP `why` ([spec](docs/specs/58-why.md)) | `!` | `4f1a29b` |
| Kustomize | `:dir` marks directories holding a kustomization `kustomize`: `y` builds it (`kubectl kustomize`), `d` diffs it against the cluster (`diff -k`), `a` applies it (`apply -k`) after a confirm that counts its objects; `ctrl-p` offers the same for the directory shown; web Build/Diff/Apply, MCP `read_manifest`, `diff_manifest`, `apply_manifest` take one ([spec](docs/specs/64-kustomize.md)) | `y` `d` `a` | `7da6ca8` |
| Notifications | New Warning events (BackOff, Failed, FailedScheduling, FailedMount, Unhealthy, Evicted, OOMKilling, FailedCreate, NodeNotReady) in the namespace on screen, told by the terminal bell, OSC 9 or the desktop notifier (osascript, notify-send; OSC 9 over SSH); one per object and reason every 10 minutes, joined within 15 seconds; footer mark, `:notify save` writes the `notify:` line ([spec](docs/specs/63-notifications.md)) | `:notify` `notify:` | `e30dc3b` |
| Deprecated APIs | Before an upgrade, what the next Kubernetes (or a version given) removes that is still used: the deployed manifest of each Helm release, last-applied annotations (metadata-only lists) and `apiserver_requested_deprecated_apis` from `/metrics` with request counts, against a built-in table from the deprecation guide (checked through 1.37) with each replacement and what changes; enter opens the release or the object; web Deprecated APIs page, MCP `deprecated_apis` ([spec](docs/specs/60-deprecated-apis.md)) | `:deprecations` | `ba8f45e` |
| NetworkPolicy map | The policies that select a pod, both ways, with their rules written out and deny-all warned; whether pod A may reach pod B on a port (A's egress and B's ingress), with what each policy allows and what is missing; enter on a policy lists the pods it selects; selectors, namespace and ipBlock peers, named ports, endPort and protocols worked out from the policies, not tried; web Network tab and Reach form, MCP `network_policies`, `can_reach` ([spec](docs/specs/62-netpol.md)) | `:policies` `:reach` | `9a7750d` |
| Right-sizing | Each container's CPU and memory requests suggested from measured usage: Prometheus over a window (p95 of the CPU rate, memory maximum, pods joined by the highest), else metrics-server sampled every 15 s while open (`~`, nothing before 2 minutes); usage × 1.15 rounded, ok within 20%, a short memory limit raised; monthly saving priced as `:cost`, HPA on CPU noted; enter or `R` opens the CPU/memory form prefilled; web Right-size page with Apply…, MCP `rightsize` ([spec](docs/specs/61-rightsize.md)) | `:rightsize` `R` | `68af9ec` |
| Kubernetes 1.38 | The `metrics.k8s.io/v1` API where the cluster serves it, else `v1beta1`; requests and limits set for the whole pod (`spec.resources`) count in cost, node room, the doctor, charts and right-sizing, and the CPU/memory form says what they are; deprecated APIs checked through 1.38 ([spec](docs/specs/65-kubernetes-1.38.md)) | automatic | `6890b3e` |
| Drain check | What a drain would do, before it starts: pods a PodDisruptionBudget refuses (the API server's eviction rules) or lets go in turns, pods nothing recreates, volumes only this node can use, workloads that go down, temporary data, and replacements no other node has room for; web More… → Drain, MCP `drain_check` ([spec](docs/specs/66-drain-check.md)) | `n` on a node | `799bd9f` |
| GitOps | Argo CD Applications and Flux Kustomizations and HelmReleases in one list with sync, health, revision and error, failing first; why one fails, what it manages; sync, refresh, suspend and resume; before a change by hand, who manages the object and what becomes of the change; web page and tabs, MCP `gitops` and `gitops_action` ([spec](docs/specs/67-gitops.md)) | `:gitops` `!` `s` `z` | `317daa7` |
| Request path | Where a request stops on its way to a pod: GatewayClass, Gateway, listener, attachment, Service and ready pods for a Gateway or a route, class, address, certificates and Services for an Ingress, with each broken step in words; the doctor reports routes and Gateways their controller refuses, and ingress-nginx, which is no longer maintained ([spec](docs/specs/68-gateway-api.md)) | `!` | `f49c7df` |
| Autoscaling | Why a HorizontalPodAutoscaler or a KEDA ScaledObject does not scale: what each metric asks for, no metrics, requests not set, a missing target, two on one workload, held at its maximum, paused, scaled to zero; a note when scaling by hand what an autoscaler controls; doctor `hpa-broken` ([spec](docs/specs/70-autoscaling.md)) | `!` `s` | `f49c7df` |
| Timeline | What changed before it broke, for an object, a namespace or all: events, rollouts, Helm revisions, edits by hand, GitOps syncs, restarts and nodes in order of time, with the diff of a change; TUI, web UI and MCP ([spec](docs/specs/69-timeline.md)) | `:timeline` `W` | `917af1d` |
| Infra | CI: fmt, clippy, test | GitHub Actions | `44e22c3` |

## Roadmap

Items come from comparing podlight with other Kubernetes tools, most worthwhile first.

Every comparison item is done: P1 items 1–8, P2 items 9–14 and P3 items 15–21 (see the table above). New ideas go in a table here.

### Next features (2026-12-09)

Items 39–59 are done (in the table above).

### Next features (2026-12-13)

Items 60–64 are done (in the table above).

### Next features (2026-12-20)

From another comparison with other Kubernetes tools and with what Kubernetes 1.36 to 1.38 added, in the order they are planned. Items 65 to 70 are done (in the table above).

### Web UI: the rest of the terminal UI

Done: phases 1–7 (items 30–38) are in the table above, and the page now covers the terminal UI's features.

### Release: public repo and Homebrew

Underway: `v0.1.0-alpha.1` is out. The release workflow (`release.yml`) and `packaging/homebrew/formula.sh` already exist; these are the steps around them, in order.

| # | Feature | Priority | Status |
|---|---|---|---|
| 22 | Pre-public check: no secrets, kubeconfigs or internal hosts in history; ask GitHub Support to purge dangling commits from the rewrites if wanted. Checked 2026-12-06: `main` is clean (no tokens, keys or kubeconfigs, noreply email only), but commits from before the email rewrite (personal email as author) can still be fetched from GitHub by SHA, and would be public with the repository. Fixed by moving the old repository aside (`podlight-old`, private) and pushing only the clean `main` to a new `wutiphong/podlight`; the old commits are not in it | P1 | done |
| 23 | Make the repository public (Release assets must be downloadable before `brew` can fetch them); add description, topics and a screenshot or GIF to the README | P1 | done (2026-12-06) |
| 24 | Create the public tap repository `wutiphong/homebrew-tap` | P1 | done (2026-12-06) |
| 25 | Add a `TAP_GITHUB_TOKEN` secret (fine-grained, write access to the tap only) so the release workflow commits the formula | P2 | done (2026-12-06) |
| 26 | First release as an alpha, `v0.1.0-alpha.1` (a pre-release on GitHub): tag matching `Cargo.toml`, check the GitHub Release and the generated `podlight.rb`; `v0.1.0` once the alpha has been used for a while | P1 | done (2026-12-06): pre-release with four archives and `podlight.rb`, formula committed to the tap by the workflow |
| 27 | Verify `brew install wutiphong/tap/podlight` on macOS and Linux, and `brew audit --strict` on the formula. Checked locally 2026-12-06 from a workflow-style archive: install, `brew test` and `brew audit --strict` pass on macOS arm64 (the formula no longer repeats the version the URL gives), and the x86_64 macOS cross-build runs | P1 | done: macOS arm64 2026-12-06 (`brew install wutiphong/tap/podlight`, `brew test` and `brew audit --strict` pass on the released formula). Linux 2026-12-12: the formula installed on Ubuntu 22.04 (`homebrew/brew`), but the binaries needed glibc 2.39 and did not start there; they are now built in AlmaLinux 8 (glibc 2.28) and checked for it (`a91cf13`), and run on Ubuntu 22.04, Debian 11 and Rocky 8. The release workflow installs, tests and audits the formula on x86_64 Linux |
| 28 | Publish to crates.io for `cargo install podlight` (the name is free) | P3 | todo |
| 29 | Submit to homebrew-core for plain `brew install podlight` (needs a source-build formula and enough users) | P3 | todo |

## Known limitations

- [x] Doctor: the overall score averages by resource kind, so it can run high (e.g. namespace `default` gets a B while a pod is crashing). It should offer weighting by object count. Fixed: the score can also be weighted by object (`--weight objects`, config `doctor.weight`, `W`), and reports show both (`42ab84f`)
- [x] Doctor: too many info findings in `kube-system`. Fixed: all-namespace scans keep system namespaces to real failures and say how many findings they hid; `-n kube-system` shows all (`d2fc39c`)
- [x] Cost: usage is measured once when the report runs, not averaged over time. Fixed: the TUI averages the metrics history it keeps (up to 15 minutes), the CLI averages over `--sample DURATION`, and reports state the basis (`da17afc`)
- [x] Multi-pod logs are ordered by arrival, not by timestamp. Fixed: batches are merged into the view by their API-server timestamps (`3035ec3`)
- [x] `r` means two things: restart on workloads, drain on nodes. Fixed: drain moved to `n`; `r` on a node only points there (`4c626ff`)
- [x] Describe still calls `kubectl`, so kubectl must be installed. Fixed: a built-in describe is used when kubectl is not installed (`PODLIGHT_DESCRIBE` picks either) (`d9fba7f`)
- [x] Helm rollback / uninstall call the `helm` CLI and had only been tested against a stub, not real helm. Checked 2026-12-12 with helm v4.3.3 on kind and a local chart: rollback to the previous revision and to a chosen one, and uninstall, from the terminal UI, the web UI (`/api/helm/action`, refused with `--readonly`) and MCP (`helm_rollback`, `helm_uninstall`, refused read-only). The terminal UI's lists did not reload after them; fixed (`cafee54`)
- [x] Web UI: `:web stop` stopped new connections, but a log stream already open kept going until its page closed it. Fixed: stopping the server ends its log streams, terminals and port-forwards (`51c0571`)
- [x] Web UI: doctor and cost ran a fresh scan on each load; cost used one metrics sample, not the averaged history the terminal UI keeps. Fixed: the web server keeps each namespace's doctor and cost report for a minute (the refresh button and actions scan anew; reports with failed lists are not kept), and a namespace's cost averages the pod usage it polls. The MCP cost tool can average usage too (`sample_seconds`, 10 to 30 s) (`95db373`, `14f06c2`, `df8f63d`, `c808ba8`)
- [x] Helm: the release list trusted the name and namespace inside the release payload, which anyone able to create a Secret controls, passed the name to `helm` where it could be read as a flag, and gunzipped it with no size limit. Fixed: identity comes from the storage Secret, `--` precedes positional arguments, and decoding stops at 32 MiB (`8ff7a8a`)
- [x] API paths did not escape object names, so deleting a Role named `ns-admin?` deleted `ns-admin`. Fixed: names and namespaces are percent-encoded (`b6dd856`)
- [x] A confirm or input prompt opened during a context switch ran against the new cluster once the switch landed. Fixed: the switch cancels it, and late prompts from tasks of the old connection are dropped (`58fc171`)
- [x] `podlight doctor` graded A and exited 0 when it could not list anything (expired token, API server down). Fixed: it grades `?` and exits 2 (`0caa690`)
- [x] Tables filtered and sorted every row on each frame and key press (`TableView::visible`), so typing a filter in a list of many thousands lagged. Fixed: the shown rows are kept until the data (whose every change bumps a version), the filter, the faults toggle, the doctor level or the sort changes, and watched lists rewrite AGE cells only when one moved on (`e00317c`)
- [x] Local manifests (`manifests::objects_in`, the files in the browsed folder) and the web UI's YAML edit (`web/act.rs` `put_yaml`) handed YAML straight to serde_yaml, whose time grows with the square of `[`/`{` nesting, so a crafted file could stall the view. Fixed: `yamlsafe` refuses text over 8 MiB or nested past 1000 (a cheap first filter: brackets in quotes can fool a count), and every parse runs on its own thread for at most 2 seconds; at most two past their time may still run per source, and files in a browsed folder are counted apart from the user's own edits (ConfigMap/Secret data, Helm values, the web YAML edit). Files are read only if regular and within the size, and the web and MCP parse off the async workers. The terminal UI still waits up to 2 seconds for a slow edit it checks (`962f33b`, `d4b0e75`, and the pools in the commit after)
- [x] List views loaded the whole collection (no `limit`/`continue` paging), so a namespace with tens of thousands of objects waited for one large response. Fixed: lists are read in pages of 500 and the first rows show at once (`13065f5`)
- [x] Connecting ran the kubeconfig's login plugin (`exec`, as EKS and GKE use) 6 times where kubectl runs it once, so a plugin that took 2 s made podlight start, or switch context, about 12 s late: kube-rs runs it 3 times for each client it builds, and podlight builds two. Fixed: podlight runs it once itself and shares the token, renewed before it expires, between both clients (`9cb1c5f`)
- [x] A jq filter that never ends was given up after 10 s, but its thread ran on until podlight exited, keeping a CPU core and perhaps more and more memory, as jaq cannot be stopped from outside; and the terminal UI ran later lines on its own thread. Fixed: filters run in a process of their own, ended after 10 s, 1 GiB of memory or 128 MiB of output, also for new lines in the terminal UI (`ef2f068`)
- [x] `rightsize` with metrics-server stayed at Waiting while two clients of the same web or MCP server asked for different namespaces in turn: they shared one sampler, which starts over when the namespace changes. Fixed: the servers keep one for each context and namespace (`44be41a`)
- [x] A plugin whose own `sh -c` script names a shell variable (`$HOME`, or `$NAMES` beside `$NAME`) could have the web page's or an MCP client's text put into the script and run, as they gave the variables themselves, of any name, and names matched by their beginning; a column's text could run the same way. Fixed: they only say which object, and podlight reads its row from the API server; a shell's script takes plain values only, whoever the row is from; and a name has to match whole (`41e75db`)
- [x] Web UI: in Manage…, a tab left on a context another tab switched away from marked the server's context as "this page", not the one the tab shows. Fixed: the tab marks its own, and the server's as "another tab" (`4df299c`)
