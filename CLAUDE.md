# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

podlight is a terminal UI for Kubernetes in Rust (edition 2024, ratatui + crossterm + kube-rs on tokio). It is a single binary crate with no lib target and no workspace.

## Commands

CI (`.github/workflows/ci.yml`) runs these three, and all must pass:

```sh
cargo fmt --all --check                               # rustfmt.toml: max_width 120, use_small_heuristics Max
cargo clippy --locked --all-targets -- -D warnings    # any warning fails CI
cargo test --locked
```

- Run one test: `cargo test <substring>`, e.g. `cargo test doctor::tests::` or `cargo test weighting`. Tests are unit tests in `#[cfg(test)]` modules inside each `src/*.rs`, and none of them need a cluster.
- Run the TUI: `cargo run --release -- [--context NAME] [-n NS | -A] [-c RESOURCE] [--readonly]`
- Headless subcommands: `cargo run -- doctor [-o json]` (exits 1 when it finds errors), `cargo run -- cost [--sample 5m] [--by-namespace]`, `cargo run -- web` and `cargo run -- mcp [--stdio] [--readonly]`.
- Features are checked by hand against a kind cluster. There is no automated end-to-end harness.
- Releases: pushing a `vX.Y.Z` tag that matches `Cargo.toml` runs `.github/workflows/release.yml`, which builds four targets, publishes the GitHub Release, and generates the Homebrew formula with `packaging/homebrew/formula.sh` (README "Releasing").

## Architecture

**Event loop (`main.rs`).** Arguments are parsed by hand into `Args` (no clap). `doctor` and `cost` print a report and exit, and `web` serves the web UI until ctrl-c. Otherwise `run()` uses `tokio::select!` over three sources: terminal key events go to `App::on_key`, `Msg`s from background tasks go to `App::on_msg`, and a 2s tick goes to `App::tick`. It redraws through `ui::draw` on every iteration. Interactive child processes (kubectl edit, exec, attach, debug, `$EDITOR`, plugins) work like this: code sets `app.external = Some(argv)`, the loop drops the `EventStream` so it doesn't steal keystrokes, restores the terminal, runs the child, re-enters the TUI, and then calls `app.external_done(ok)`.

**State (`app.rs` and `src/app/`).** `app.rs` defines `App`, the view types and the core methods (spawn, push/pop, tick, `denied`, `confirm`); the rest of `impl App` is split by concern into `app/keys.rs` (every `on_*_key`), `app/commands.rs` (`:` commands, completion, history, the `ctrl-p` palette), `app/actions.rs` (bulk operations, shells, forms, `run_input`/`run_action`), `app/load.rs` (opening views and loading their data), `app/msg.rs` (`on_msg`), `app/how.rs` (the `ctrl-k` explain items), `app/charts.rs` (Helm install and upgrade: finding a release's chart, values in the editor) and `app/servers.rs` (`:web`, `:mcp` and the MCP tools view). The submodules see `App`'s private fields; their methods are `pub(super)`. `App` holds everything: the kube client, discovered resources, a **view stack** `views: Vec<View>` (Table, Text, Metrics, Overview, Pulses, Help), the current `Mode` (prompt, confirm, palette, and so on), the flash message and port-forwards. New views are pushed on top and `esc` pops them; the overview is the bottom of the stack.
- Async work goes through `App::spawn(fut)`, which runs a future returning a `Msg` and sends it over the mpsc channel. Results carry the `id` of the view that asked for them (`next_id`), and `on_msg` uses that id to find the view. A result for a view that has since been popped is dropped.
- Things that change the cluster are `Action` variants. When one needs confirmation, it goes through a confirm `Mode` before it runs.
- **Read-only mode.** Every path that changes the cluster or runs a command in it must call `self.denied()` first. Any new mutating action needs this guard, and the README's `--readonly` list needs to say what it refuses.

**Kubernetes access (`k8s.rs`).**
- List views request the API server's `Table` representation (`Accept: application/json;as=Table;...`), so every kind, including CRDs found through discovery, gets kubectl's columns without per-kind code. Add per-kind logic only when the generic path cannot do the job.
- `Kube` holds two clients built the same way. `client` has a 60s read timeout and is for ordinary requests. `stream` has none and is for connections that may stay quiet: followed logs, exec, attach, file copies and port-forwards. Write requests for one object take their path from `Resource::one_path`, which refuses an empty name (`.../pods/` is the collection, so a DELETE there removes every pod).
- `login.rs` runs the kubeconfig's login plugin (`exec`) once per connection and takes it out of the config, as kube would run it three times for each client. A certificate goes into the config; a token goes into a `Login` that both clients share through `LoginLayer`, which runs the plugin again when the token is about to expire.
- The client is built with a tower layer, `history::AuditLayer`, that records every request that is not a GET. Writes therefore appear in history whichever code path sent them, so don't add separate logging for them.
- `kubectl` is needed only for edit, shell, attach, debug, copy, and apply/diff of local manifests. `helm` is needed only for install, upgrade, rollback, uninstall, chart search and repositories. Everything else talks to the API directly: Helm releases are decoded from their storage Secrets (`helm.rs`), and when kubectl is missing, describe uses a built-in version (`describe.rs`, `PODLIGHT_DESCRIBE` picks which).

**Rendering (`ui.rs`).** This is pure drawing from `&App`/`&mut App`. Help is an overlay drawn on top of the view beneath it. `draw_help` holds the hand-written list of every command and key.

**Feature modules.** Each one computes its data and usually renders its own text report, and `app.rs` wires it in:
- `doctor` and `cost`: these are shared by the TUI and the CLI subcommands. Both produce a serde report with a `render_text`.
- `metrics`: metrics-server polling and the averaged history.
- `prom`: Prometheus charts.
- `pulses`, `relations`, `rbac`, `events`, `containers`, `manifests`, `vulns`, `bench`, `clipboard` (OSC 52), `x509` (the DER reader behind doctor's TLS certificate checks and the Secret list's EXPIRES column).
- `notify`: the rules behind `:notify` (which Warning reasons, grouping, the text, OSC 9, the desktop notifier's argv) and a thin event watch; `app/notify.rs` wires it in (scope from the view on top, BEL/OSC 9 written to stdout between frames).
- `revdiff`: the diff between two revisions of a workload (ReplicaSet or ControllerRevision pod templates) or a Helm release (values, or the manifest document by document), with the `similar` crate; `=` and `:diff` in the TUI, `web/revisions.rs` (`/api/diff`) and the MCP `diff_revisions` tool.
- `why`: why a pod or workload is not running: pure checks over the pod, its events, the nodes and the requests on them, PVCs, the ConfigMaps and Secrets it names (keys only), the crashed run's log and metrics, giving findings (title, evidence, the next step for the terminal, the page and MCP), and a thin fetch part; `!` in the TUI, `web/why.rs` (`/api/why`) and the MCP `why` tool.
- `deprecations`: the table of removed APIs from the official deprecation guide (`CHECKED_THROUGH` names the newest Kubernetes minor it was checked against; look again with each minor release) and the three checks against a target version: Helm releases' deployed manifests, last-applied annotations from metadata-only lists, and `apiserver_requested_deprecated_apis` from `GET /metrics`; `:deprecations` in the TUI, `/api/deprecations` on the web and the MCP `deprecated_apis` tool.
- `netpol`: what the NetworkPolicies say: pure rules (label selectors, isolation per direction with `policyTypes` defaulting, the union of rules, pod/namespace/ipBlock peers with CIDRs parsed by hand, named ports, `endPort`, protocols) giving a pod's policies, a namespace's, and whether pod A may reach pod B with what is missing, and a thin fetch part; `:policies`, `:reach` and `enter` on a NetworkPolicy in the TUI, `web/netpol.rs` (`/api/netpol`, `/api/reach`) and the MCP `network_policies` and `can_reach` tools.
- `rightsize`: requests suggested from measured usage: the pure rules (rounding, the 20% ok band, the memory-limit rule, pods joined by maximum, saving), the Prometheus instant queries (`prom::query`), the workload inventory, and a `Sampler` that polls metrics-server's container usage every 15 s while someone asks (the TUI view; `Srv::rightsize` in the web and MCP servers keeps one for each context and namespace); `:rightsize` in the TUI (`enter`/`R` prefill the CPU/memory form), `/api/rightsize` on the web and the MCP `rightsize` tool.
- `config`: the YAML config file with aliases, hotkeys, plugins, theme and skin, columns, doctor, mcp and notify.
- `theme`: the built-in color themes. `ui.rs` draws only with roles of the current `theme::Palette` (`pal().error`, `pal().muted`...), never a fixed `Color::`, so every theme covers every view; `theme::set` switches it live, and `theme::css` gives the web UI's CSS variables. A theme taken from another project needs its row (copyright, license) in `THIRD_PARTY_THEMES.md`; a test fails without it, and only MIT/Apache-2.0-style permissive sources are used.
- `explain`: the `ctrl-k` "kubectl equivalent" for each view.
- `history`: a JSON-lines activity log.
- `mcp`: the MCP server for AI agents, hand-rolled JSON-RPC (no SDK) over Streamable HTTP on 127.0.0.1 (bearer token persisted in the state dir) or stdio. `mcp/tools.rs` defines every tool and calls the same `k8s`, feature and `web::*` functions (`act::run`, `files`, `local::kubectl_run`, `settings::run_plugin`) the web UI uses; a tool marked `write` is hidden and refused in read-only mode, and the config file's `mcp` section (`McpConfig`: readonly, port, tools, disable) can make it read-only and turn tools off (`tools::enabled`, the server's `Policy`, changed live by `Running::apply` and by `Srv::watch_config`, which re-reads the file every 2s; a change a client can see sends `notifications/tools/list_changed` over the `GET /mcp` event stream or stdio). The TUI's `Source::McpTools` view edits that section through `config::save_mcp`, which rewrites only the `mcp:` block of the file. `mcp/log.rs` keeps the call log (memory plus `mcp.jsonl`) that the TUI's `Source::Mcp` view shows, refreshed through `log::subscribe`. A new feature should get an MCP tool too.
- `web`: the web UI. An axum server on 127.0.0.1, behind a token, Host and Origin guard. It serves a JSON API over the same `k8s` and feature modules, and the plain HTML/JS/CSS page in `src/web/` (embedded with `include_str!`, so there is no build step). It has its own `Kube` connection; `--readonly` refuses `/api/action`, `/api/helm/action`, `/api/term`, `/api/file*`, applying through `/api/local/run`, saving `/api/config` and plugins marked `dangerous` (`act::writable`); `/api/config/theme`, which writes only the `theme:` line, stays allowed. `web/term.rs` bridges a WebSocket to pod exec/attach (the page uses the vendored xterm.js in `src/web/vendor/`), `web/forward.rs` keeps the page's port-forwards, `web/helm.rs` and `web/relate.rs` serve Helm releases and an object's relations, `web/act.rs` runs every object action (with `act::kubectl` giving each one's kubectl command for its confirm), `web/files.rs` copies files through exec, and `web/live.rs` polls metrics-server into its own history (`Srv::live`) for the CPU/MEM columns and charts, and serves Prometheus charts. `web/access.rs` serves the RBAC views, `web/scan.rs` image scans, `web/local.rs` local manifests (it reads only `.yaml`/`.yml`/`.json` files, and has kubectl build kustomization directories), and `web/settings.rs` the config file (`Srv::settings`, read again on each `/api/config`: its columns apply to lists, its plugins run from the page). Long-lived streams watch `Srv::shutdown`, so stopping the server ends them.

## Conventions when adding a feature

- A new feature starts with a spec in `docs/specs/` (see its README; copy `TEMPLATE.md`). Write it first and ask the user to approve it; start the code only once it is approved. Keep the spec in step with the code on the same branch, and give it to `/code-review` with the diff. Bug fixes, refactors, docs and releases need no spec, and finished features get one only when their behavior changes substantially.

- A new view or action also needs:
  - its `explain` entry (the API request plus the equivalent kubectl/helm command)
  - an entry in the `ctrl-p` palette (`palette_items`)
  - a line in `draw_help` in `ui.rs`
  - the README Features/Keys sections
  - in the web UI, once the view is ported (`src/web.rs` endpoint, `src/web/app.js`), the same `explain` entry and the read-only check
- Hotkeys and plugin keys from the user config take precedence over built-in keys, so check for key collisions in `on_key`.
- `ROADMAP.md` must be updated in the same change as a finished feature: move the item into the Done table with its commit hash. Fixed known limitations are ticked with their commit.
- Commits use Conventional Commits with a scope, e.g. `feat(doctor): ...`, `fix(keys)!: ...`, `docs(roadmap): ...`.

## Branches, review and merging

- Every change goes on its own branch named after its commit type (`feat/...`, `fix/...`, `ci/...`, `docs/...`); nothing is committed straight to `main`.
- Before merging, run `/code-review` on the branch's diff against `main`: `low` or `medium` for docs-only changes, `high` for code, workflows and release changes (`max` and `ultra` only when asked). When the branch is ready, ask the user first, naming the level you would use, and start the review only once they say so (they may pick another level or skip it). Fix the real findings on the branch. Fixes get one more review; after that, review again only if the fixes changed behavior, and stop when the findings are edge cases that do not happen in real use or that need a deliberate effort to trigger: list them in the merge report instead of reviewing round after round. Code that has to read something open-ended (shell command lines, free-form input) invites endless findings, so keep it small and refuse what it cannot read rather than trying to read every form.
- Several features can share one branch and one review, so the user is asked and the review runs once per batch rather than per feature: each feature keeps its own commits (and its ROADMAP commit), the branch is named for the batch (`feat/sort-and-kill`), and its merge message lists the features. Fixes and docs changes needed by the batch go on the same branch.
- No pull request: merge locally with `git merge --no-ff` (one merge commit per branch, so `git log --first-parent main` reads one line per change or batch), push `main`, and delete the branch. The merge message's first line after the subject says what the branch brought, as a conventional commit with the ROADMAP number (`feat(prompt): autocomplete at the : prompt (#55)`), or `- ` bullets for a batch (a wrapped bullet continues on indented lines). `packaging/release-notes.sh` builds the release notes from that first paragraph only, so the edge cases left after review go in a later paragraph, and so do the review fixes of the branch's own feature (they were never released). Release commits follow the same flow; pushing a release tag is a separate decision.
- To try a change to `release.yml` without publishing, run it on the branch: `gh workflow run release.yml --ref BRANCH` builds and brew-checks the archives, and skips the release and tap jobs.
