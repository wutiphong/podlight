# 28. Publish to crates.io

Status: approved · Roadmap: #28 · Branch: `feat/crates-io`

## Goal

People who do not use Homebrew (Windows, FreeBSD, Linux without glibc 2.28, or anyone who prefers Cargo) have to build from a git clone today. Publishing the crate lets them run `cargo install podlight`, and `cargo binstall podlight` fetches the prebuilt archive from the GitHub Release instead of compiling. It also keeps the `podlight` name, which is free today.

## Behavior

**Installing.**

- `cargo install podlight --locked` builds the newest stable version from crates.io.
- While every version is a pre-release (`0.1.0-alpha.N`), Cargo skips it unless the version is given: `cargo install podlight --locked --version 0.1.0-alpha.20`. The README says so.
- `cargo binstall podlight` (with `--version` while in alpha) downloads `podlight-vX-TARGET.tar.gz` from the release named `vX` and puts the `podlight` binary in Cargo's bin folder. Targets without an archive (Windows, musl, FreeBSD) fall back to building from source, which is binstall's own behavior.

**The package.** Only what the build needs, plus the files the license and the crates.io page need:

- `src/**` (including the embedded web page and the vendored xterm.js)
- `Cargo.toml`, `Cargo.lock`
- `README.md`, `LICENSE`, `THIRD_PARTY_THEMES.md`

`CLAUDE.md`, `.github/`, `docs/` (specs and screenshots), `packaging/`, `ROADMAP.md`, `SECURITY.md`, `deny.toml` and `rustfmt.toml` stay out.

**Cargo.toml.**

- `include` with the list above.
- `rust-version`: the oldest toolchain that builds the crate with the locked dependencies, at least 1.95 (one dependency needs it). Found by building with that toolchain, not guessed.
- `keywords`: `kubernetes`, `k8s`, `tui`, `terminal`, `mcp`.
- `categories`: `command-line-utilities`, `development-tools`.
- `readme = "README.md"`. No `homepage`: Cargo warns that it repeats `repository`.
- `[package.metadata.binstall]`:
  - `pkg-url = "{ repo }/releases/download/v{ version }/{ name }-v{ version }-{ target }.tar.gz"`
  - `pkg-fmt = "tgz"`
  - `bin-dir = "{ bin }{ binary-ext }"`, because the archive is flat.

**Upgrade hint (`src/update.rs`).** The update badge's hint today is `brew upgrade podlight` for a binary under `/Cellar/podlight/`, otherwise the release page. A binary in Cargo's bin folder gets `cargo install podlight --locked`, and `--version X` is added when the new version is a pre-release. Cargo's bin folder is `$CARGO_HOME/bin` when `CARGO_HOME` is set, otherwise `~/.cargo/bin`.

**CI (`ci.yml`).** A step runs `cargo publish --dry-run --locked`. It packages the crate and builds it from the package, so a file left out of `include` fails the pull request, not the release.

**Release (`release.yml`).** A new job, `publish to crates.io`:

- needs `release` (the GitHub Release and its archives exist first, so binstall finds them);
- runs only on a `v*` tag, in the existing `release` environment, so the one approval that lets the tap update also lets this job publish;
- gets a short-lived token through crates.io Trusted Publishing: `rust-lang/crates-io-auth-action`, pinned by SHA, with `id-token: write`; no crates.io token is stored in GitHub;
- first asks crates.io whether this version is already there and, if so, says so and succeeds without publishing, so the job can be re-run and the first, manual publish does not fail it;
- runs `cargo publish --locked`.

**First publish (done once, by the maintainer).** Trusted Publishing can be set up only for a crate that already exists, so for the first release with this change (alpha.20):

1. Log in to crates.io with GitHub and verify the email.
2. After the tag's release is published, before approving the `release` environment: `cargo login`, then `cargo publish --locked` from the tag.
3. In the crate's settings on crates.io, add a Trusted Publisher: repository `wutiphong/podlight`, workflow `release.yml`, environment `release`.
4. Revoke the token.
5. Approve the environment. The job sees alpha.20 on crates.io and skips. From the next release on, it publishes.

The README "Releasing" section describes the job and these steps.

## Surfaces

- [ ] Terminal UI: no new keys. The update badge's hint changes for Cargo installs (see Behavior).
- [ ] `ctrl-p` palette entry: none, nothing new to open.
- [ ] `draw_help` line and key hints: none.
- [ ] `ctrl-k` explain entry: none, no new request.
- [ ] Read-only mode: nothing changes the cluster.
- [ ] Web UI: none. The web page shows the same hint text, so it follows.
- [ ] MCP tool: none, nothing to call.
- [x] README: an Install line for `cargo install` and `cargo binstall` (with the `--version` note), and the Releasing section.
- [ ] Config file options: none.

## Acceptance criteria

1. `cargo package --list --locked` lists only the files named under "The package".
2. `cargo publish --dry-run --locked` passes locally and in CI.
3. The packaged `.crate`, unpacked in a clean Linux container, builds with `cargo install --path . --locked` and runs `podlight --version`.
4. The same build works with the toolchain named in `rust-version`.
5. Unit tests for the hint:
   - a binary under `~/.cargo/bin` gets `cargo install podlight --locked --version 0.1.0-alpha.21` for a pre-release;
   - it gets `cargo install podlight --locked` for a stable version;
   - a binary under `$CARGO_HOME/bin` gets the same;
   - a Homebrew binary still gets `brew upgrade podlight`;
   - any other path still gets the release page.
6. `release.yml` run on the branch (`gh workflow run release.yml --ref feat/crates-io`) still passes. The publish job is skipped there, because it is not a tag.
7. After alpha.20 is published, `cargo binstall podlight --version 0.1.0-alpha.20` installs the release archive on macOS and in a Linux container (the log says it downloaded, not compiled), and the binary prints that version.
8. On alpha.21, the publish job publishes after approval, and crates.io shows the version.

## Edge cases

- **Version already on crates.io** (re-run, or the manual first publish): the job skips with a message and succeeds.
- **The crates.io check itself fails** (network): the job fails and can be re-run. It does not guess.
- **Publish fails after the GitHub Release exists**: the release and tap are not rolled back. The job is re-run, or the version is published by hand.
- **binstall users get the `cargo install` hint.** Both install into the same folder and cannot be told apart. `cargo install` works for either; it only builds instead of downloading.
- **Cargo installs under `CARGO_INSTALL_ROOT` or `--root`**: get the release-page hint, like any other path.
- **Screenshots on the crates.io page**: the README's relative image links rely on crates.io resolving them against the GitHub repository. If they show broken after the first publish, the README switches to absolute URLs in a follow-up fix.
- **A published version cannot be replaced or reused.** A bad one is yanked and a new version released.

## Out of scope

- Windows, musl or FreeBSD archives in the release (binstall builds from source there).
- `cargo-dist` or another release tool. The current workflow stays.
- Making podlight a library crate. It stays a single binary.
- homebrew-core (#29).

## Notes

- Archive names come from `release.yml`'s Package step: `podlight-v$VERSION-$TARGET.tar.gz`, flat, with the binary at the top level.
- Trusted Publishing needs the job's `id-token: write` permission. The crates.io publisher entry names the environment `release`, so only that job, after approval, can get a token.
- crates.io allows a crate to be deleted only shortly after publishing and while it has few downloads. Otherwise versions can only be yanked.
