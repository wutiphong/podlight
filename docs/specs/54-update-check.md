# 54. Update check

Status: done · Roadmap: #54 · Branch: `feat/update-check`

## Goal

podlight ships often, and nothing tells a user that the binary they run is behind. This feature checks GitHub's releases at most every six hours and says when a newer version exists, with the command that upgrades it. Users who do not want podlight to talk to GitHub can turn it off.

## Behavior

### The check

- At startup the terminal UI and `podlight web` check for a newer release in the background. Nothing waits for it, and a failure (offline, timeout, GitHub's rate limit) is silent.
- The request is one `GET https://api.github.com/repos/wutiphong/podlight/releases?per_page=20`.
  - It goes straight to GitHub, not through the cluster's proxy settings, with a 5 s timeout and `User-Agent: podlight/<version>`.
  - It carries no token, no context, cluster or user name, and nothing else about the user.
- The newest release is the highest version among releases that are neither drafts nor (while the running version is a stable one) pre-releases. Versions compare as semver: `0.1.0-alpha.9 < 0.1.0-alpha.14 < 0.1.0`.
- The result and the time are saved to `update.json` in the state dir (`$XDG_STATE_HOME/podlight` or `~/.local/state/podlight`, made 0700, the file 0600 as the other state files). Within 6 hours of the last check, podlight uses the saved result and does not ask GitHub again, so many podlight processes do not mean many requests. The file also records the version that checked: a newer version (just upgraded) asks again, so a release that came out after the last check is not hidden by it; an older second install uses a newer one's result.
  - The file keeps both answers, the newest stable release and the newest counting pre-releases, so a stable build never hears of a pre-release that a pre-release build saved.
- A process that stays open checks again every hour; the terminal UI and the web server it starts (`--web`, `:web`) share one answer, kept in memory until 6 hours after GitHub gave it (a saved result counts from when it was saved), so an open podlight asks GitHub at most every 6 hours as well and sees a release at most about 7 hours late (6 hours, then the next hourly check). Only an answer is kept: after a failure (offline at launch), the next hourly check tries again, and the last answer, if any, stays shown meanwhile.
- The whole request, the system's certificates included, has one 5 s limit.

### What the user sees

When a newer version exists:

- Terminal UI:
  - The header's `Podlight:` line reads `v0.1.0-alpha.14 → alpha.15`, with the new version in the warning color. Only the pre-release part is shown when the rest is the same, so it fits the header; otherwise the line reads `v0.2.0 is out`.
  - The footer shows a badge, ` ⬆ alpha.15 `, in the warning color, at its right end. It stays on every screen until podlight is upgraded. Below 100 columns it is left out, so the flash keeps its room (the header still shows the update). The themes preview shows it too.
  - Once per run, a flash (a warning) says how to upgrade: `podlight v0.1.0-alpha.15 is out: brew upgrade podlight`. It stays 15 seconds rather than 5. A later check that finds the same version does not say it again; one that finds a newer version does. When another flash is showing (the web UI's URL, a warning), it waits until that one has gone instead of being dropped.
- How to upgrade is picked from where the binary is:
  - Under a Homebrew prefix (`/Cellar/podlight/` in its real path): `brew upgrade podlight`.
  - In Cargo's bin folder (`$CARGO_HOME/bin`, else `~/.cargo/bin`): `cargo install podlight --locked`, with `--version X` when the new version is a pre-release (added by #28).
  - Otherwise, the release page URL `https://github.com/wutiphong/podlight/releases/tag/v…`.
- Web UI: a badge, `⬆ v…`, in the warning color after the header's version, a link to the release page and its notes. When the page loads before GitHub has answered, it asks the server once more 8 seconds later.
- `podlight --version` prints the version as today and does not check.

When the running version is the newest, or the check failed: nothing changes on screen.

### Turning it off

- `update_check: false` in the config file, or `PODLIGHT_NO_UPDATE_CHECK=1` in the environment (any value but empty, `0` or `false`), stops every request and hides any saved result.
- `podlight doctor`, `cost` and `mcp` never check: they are run by scripts and agents, which should not reach the internet on their own.

## Surfaces

- [x] Terminal UI: the header line and the flash.
- [x] `ctrl-p` palette: none.
- [x] `draw_help`: none. The help lists keys and commands.
- [x] `ctrl-k` explain: none. This is not a view.
- [x] Read-only mode: nothing to refuse. It reads from GitHub and writes only podlight's own state file.
- [x] Web UI: `/api/info` gains `update: {version, url}` (or `null`); the header shows it.
- [x] MCP: none. The MCP server already reports its version in `serverInfo`, and `podlight mcp` must not reach the internet on its own, so a tool that asks GitHub would break that rule. A tool that only read `update.json` would give an agent nothing to act on.
- [x] README:
  - a short "Update check" paragraph: what is sent, where, how often, and how to turn it off
  - the config example
  - the environment variables list
- [x] Config file: `update_check` (bool, default true).

## Acceptance criteria

1. Unit tests for version order:
   - `0.1.0-alpha.9 < 0.1.0-alpha.14 < 0.1.0-beta.1 < 0.1.0 < 0.1.1 < 0.2.0`
   - A `v` prefix is accepted.
   - Garbage is never newer.
2. Unit tests for picking the newest release from a GitHub JSON sample:
   - Drafts are skipped.
   - Pre-releases are skipped for a stable running version and counted for a pre-release one.
3. Unit tests for the cache:
   - A result under 6 h old, saved by the same or a newer version, is used; one saved by an older version (before an upgrade) is not.
   - An older one asks again.
   - A file that is missing or broken asks again.
4. A unit test for the upgrade hint: a Homebrew Cellar path gives `brew upgrade podlight`, others the release URL.
5. By hand, with a binary built as an older version (`CARGO_PKG_VERSION` from an edited Cargo.toml, not committed):
   - The header shows `→ v0.1.0-alpha.14` and the flash appears.
   - `update.json` is written, and a second start within 6 h makes no request.
6. With `update_check: false` or `PODLIGHT_NO_UPDATE_CHECK=1`: no request (checked with the network off and no `update.json` written), and nothing shown.
7. `podlight web`: `/api/info` has `update`, and the header shows the link.

## Edge cases

- Offline or GitHub down: nothing shown, or the last answer stays. The next hourly check or the next start tries again, as there is no fresh saved result.
- GitHub's rate limit (60 requests an hour without a token): a 403, so the same as offline. With the 6 h cache a person cannot reach it.
- A saved result written by an older version (after an upgrade) is not used; GitHub is asked again at once.
- Two versions installed and run in turn: the newer one asks again once after the older one checked; the older one uses the newer one's result.
- The state dir cannot be written: the check still works and the result still shows; GitHub is asked again at the next start, or after 6 hours by a podlight left open.
- A clock set back: a saved time in the future counts as stale.
- A build from source (`cargo run`) that is ahead of the latest release: nothing shown.
- `update_check: false` added while podlight runs: the terminal UI and the web server read the file each minute, then clear the badge and stop checking. Removing it again checks at once. Only that line is read, so a mistake elsewhere in the file (a bad hotkey) does not turn the check back on, at start either; a file that is not YAML keeps the last value read, and starts off. A theme or columns change in the terminal UI does not read it at once: it waits for the minute.
- A laptop asleep: the hourly and six-hour times are wall-clock time, so a podlight open across a sleep checks again when it wakes.
- A saved `by` that is not a version: the result is not used.
- The repository moved: GitHub answers the old path with a redirect, which is not followed, so checks fail without a word. A release that moves it also changes `REPO`.
- `update.json` from a later podlight with more fields is read; the format from before `v` is asked again.

## Out of scope

- Upgrading itself (downloading or replacing the binary). The user runs brew or downloads the release.
- Release notes in the TUI.
- Checking other channels (crates.io, other package managers).
- A `:version` command or a "check now" key.

## Notes

- **HTTP client.** HTTPS through `hyper-util` and `hyper-rustls` with the system's root certificates. Both are already in the dependency tree through kube-rs, so no new crate enters the binary, only direct dependencies on crates it already has. `cargo deny` checks them as before.
- **Privacy.** Only the HTTP request itself reaches GitHub (its IP address and the user agent with podlight's version), as with downloading a release. The README says so, and says how to turn it off.
- **Where it runs.** A spawned task sends `Msg::Update(Option<Update>)` to the TUI. `podlight web` keeps the result in `Srv` for `/api/info`.
