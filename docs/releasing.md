# Releasing mdkg

How a version goes out: the one-time setup, the gates, and the publish
steps in order. Every publish step is the maintainer's to run. Nothing
publishes without a tag the maintainer pushes, or an approval the
maintainer gives.

## Where each channel comes from

| Channel | Built by | Published by | Needs |
|---|---|---|---|
| GitHub Release (archives, `sha256.sum`, installers) | `release.yml` (cargo-dist), on a `v*` tag | the same workflow | nothing beyond `GITHUB_TOKEN` |
| Shell installer | `release.yml` | attached to the GitHub Release | — |
| Homebrew (`mdkg-dev/homebrew-tap`) | `release.yml` | its `publish-homebrew-formula` job | secret `HOMEBREW_TAP_TOKEN` |
| npm `mdkg` | `release.yml` (attached to the GitHub Release) | `publish.yml`'s `npm` job, on the same tag, after approval | the `npm` environment and npm trusted publishing |
| PyPI `mdkg` | `pypi.yml` (maturin), on the same tag | its `publish` job, after approval | the `pypi` environment and PyPI trusted publishing |
| crates.io `mdkg` and its library crates | `publish.yml`'s `crates-verify` job, on the same tag | its `crates-io` job, after approval | the `crates-io` environment and crates.io trusted publishing |

No registry token is stored: npm, PyPI and crates.io each exchange the
job's GitHub OIDC token for a short-lived one. Only `HOMEBREW_TAP_TOKEN`
remains a long-lived secret.

Targets: macOS arm64 and x86_64, and Linux x86_64 and arm64, each with
glibc and musl. Windows and the PowerShell installer are not built yet
(see `dist-workspace.toml`), and the macOS binaries aren't notarized.

## One-time setup

1. **Repositories:** `mdkg-dev/mdkg`, and `mdkg-dev/homebrew-tap` (public,
   with a README so it has a `main` branch).
2. **`HOMEBREW_TAP_TOKEN`:** a fine-grained personal access token with
   access to `mdkg-dev/homebrew-tap` only, Contents read and write. Store
   it as an Actions secret on `mdkg-dev/mdkg`.
3. **npm:**
   - On npmjs.com, in the `mdkg` package's settings, add a trusted
     publisher: GitHub Actions, organization `mdkg-dev`, repository
     `mdkg`, workflow `publish.yml`, environment `npm`, with direct
     publishing (`npm publish`) allowed, not only staged publishing.
     Then, under publishing access, require two-factor authentication
     and disallow tokens; trusted publishing still works.
   - On GitHub, create the environment `npm` on `mdkg-dev/mdkg`, as for
     `pypi` below.
   - Delete any `NPM_TOKEN` Actions secret, and revoke every npm token
     that can publish `mdkg`.
4. **PyPI:**
   - On pypi.org, add a trusted publisher to the `mdkg` project: owner
     `mdkg-dev`, repository `mdkg`, workflow `pypi.yml`, environment
     `pypi`. If the project doesn't exist yet, add it as a *pending*
     publisher. No token is stored.
   - On GitHub, create the environment `pypi` on `mdkg-dev/mdkg` with
     yourself as a required reviewer, and deployments limited to tags
     matching `v*`. Every PyPI upload then waits for your approval.
5. **crates.io:** trusted publishing works only for a crate that exists,
   so the first version of a new crate is published by hand (`cargo
   login` with a short-lived token, `cargo publish -p <crate> --locked`,
   then revoke the token).
   - On crates.io, in the settings of all sixteen publishable crates,
     in the order derived by `scripts/publish-crates.py` (`--plan` prints
     it): mdkg-format, mdkg-git, mdkg-graph, mdkg-index, mdkg-lock,
     mdkg-log, mdkg-coord, mdkg-ops, mdkg-session, mdkg-coord-sqlite,
     mdkg-api, mdkg-run, mdkg-wire, mdkg-presence, mdkg-serve, mdkg, add a
     trusted publisher: GitHub, owner `mdkg-dev`, repository `mdkg`,
     workflow `publish.yml`, environment `crates-io`.
   - On GitHub, create the environment `crates-io` on `mdkg-dev/mdkg`, as
     for `pypi`.
   - For 0.7.1, the five new crate names (mdkg-git, mdkg-ops,
     mdkg-presence, mdkg-serve and mdkg-wire) were created as 0.0.1
     placeholders on 2026-11-02. Set up all thirteen trusted publishers
     before approving the 0.7.1 job; no local publication is needed.
   - 0.7.5 adds three crate names: mdkg-lock, mdkg-api and
     mdkg-session. Each needs a first version on crates.io (a
     placeholder, as for 0.7.1) and its trusted publisher before the
     0.7.5 `crates-io` job is approved.
   - Until `publish.yml` is on `mdkg-dev/mdkg`'s default branch,
     crates.io shows "Workflow file not found" beside each entry. It only
     means crates.io can't see the file there yet; the entry is saved.
     Push public `main` (below) before the tag, and the warning goes.
   - After all sixteen entries are configured, delete any
     `CARGO_REGISTRY_TOKEN` secret, run `cargo logout` and revoke the
     local API tokens that can publish these crates.
6. Optionally, protect `main` and require the CI workflow's check,
   `check (ubuntu-24.04)`. With that rule, a commit reaches `main` only
   once it has passed on it; see "Updating public main". CI runs on
   Ubuntu only: macOS is verified by the local full check at the release
   wave (see "Gates before a release"), not by CI.
7. **The `gh` login** that pushes the release needs the `workflow`
   scope, since a release commit usually changes `.github/workflows/`:
   `gh auth refresh -h github.com -s workflow`, then check that `gh auth
   status` lists it. Without it GitHub refuses the push.

## Gates before a release

- [ ] `cargo run --quiet --locked -p mdkg-xtask -- check` (`xtask
      check`) passes on main, and CI is green.
- [ ] The CI-like run passes at the release commit. This is the gate
      before a release candidate: it runs every check on a fresh public
      export of HEAD, in CI's environment rather than yours. See "The
      CI-like local run" below.
- [ ] The Linux leg passes at the release commit: public CI on a
      release branch (see "Updating public main"), or a private Linux
      runner. A macOS run can't stand in for it (see below).
- [ ] The macOS leg passes at the release commit: the local full check
      (`xtask check`) on a Mac at the release wave. CI doesn't run on
      macOS, so this is the only macOS check before the release
      workflows build the darwin binaries.
- [ ] `crates/mdkg-cli/Cargo.toml` has the version being tagged, and
      `CHANGELOG.md` has its section.
- [ ] `mdkg --version` from a release build prints `mdkg <version> (commit …)`.
- [ ] The release workflow's `plan` job passed on the last pull request,
      or `dist plan` passes locally (cargo-dist 0.32.0).
- [ ] `mdkg anchor` has been run and its `.mdkg/anchors/` file committed,
      so the release commit pins the repository's own work log.

### The CI-like local run

Tests pass on a developer's machine that fail on CI because of the
environment: a git identity in `~/.gitconfig`, this repository's own
`.mdkg` graph, the shell tools of one platform. The CI-like run takes
them away. It is one command, run in the development checkout at the
release commit:

```
cargo run --quiet --locked -p mdkg-xtask -- check --ci-env <dir> --receipt <file>
```

`<dir>` is a public export of HEAD with a fresh graph, and `<file>` is its
export receipt (`mdkg.export.receipt.v1`: the exported head and the tree's
digest). The host check writes both: its configured command names the
`{export}` and `{receipt}` placeholders, the export goes into a short
folder under `/tmp` (the tests' Unix socket paths must fit: `--ci-env`
refuses a `<dir>` longer than 64 bytes), and the receipt into the run's
results folder, never inside the export.

Before anything is built, `--ci-env` checks, in process:
- the receipt is a regular file of the one schema, naming this
  checkout's HEAD, and the checkout is exactly HEAD;
- the export holds only regular files and folders (no link, `.git`,
  FIFO, socket or device), nothing its own `.gitignore` files ignore, and
  exactly the tree the receipt's digest names;
- the run is CI-like: the 0.6.0 oracle is set (`MDKG_NODE24` and
  `MDKG_TS_CLI`, or the profile's `oracle_node` and `oracle_cli`), and
  the machine profile names its test lock and oracle by absolute paths,
  so the child resolves them as you do, and that lock file exists (a
  configured lock is provisioned, never made by its taker).

It then commits the export in process (no git starts) as `mdkg CI
<ci@mdkg.invalid>` at HEAD's committer time, makes a fresh HOME (holding
CI's `git config --global` identity and `user.useConfigOnly=true`: on
macOS, git otherwise makes up an identity from the account and host name,
where Linux's git refuses to commit) and Cargo home (linking only your
download caches: `registry`, `git`, `.package-cache`,
`.package-cache-mutate`, `.global-cache`; your `config.toml`,
credentials and installed binaries stay out), checks the export once more,
and runs `xtask check` in it with only these variables:
- `HOME` and `CARGO_HOME` (the fresh ones), `CARGO_TARGET_DIR=<dir>/target`
  (nothing compiled before is reused), your `RUSTUP_HOME` and your `PATH`
  without entries inside `<dir>`;
- `CI=true` and `GIT_CONFIG_NOSYSTEM=1`, and no command-scope git config
  (`GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_<n>`, `GIT_CONFIG_VALUE_<n>`): the
  launcher refuses to run under one, so its tests would fail;
- `MDKG_NODE24`, `MDKG_TS_CLI` and `MDKG_MACHINE_PROFILE`, as resolved;
  `CARGO_BUILD_JOBS` and `NEXTEST_TEST_THREADS` as resolved, and
  `FIRST_LAUNCH_DIR` and `FIRST_LAUNCH_WAIT` when set;
- of the rest of your environment, at most `USER`, `LOGNAME`, `LANG`,
  `LC_ALL`, `TERM` and `RUST_TEST_THREADS`. No other variable,
  credentials included, reaches the tests.

The outer run never holds the machine test lock (the inner check takes it
for its tests), so never run it under a `lockf` of that lock. Its exit
codes: the inner check's 0, 1, 3 or 75 (the test lock was busy); 1 when
the export's xtask didn't build; 128 + N for a child ended by signal N;
and, before anything runs, 10 (no receipt), 11 (an invalid receipt), 12
(another schema), 13 (another head, or a checkout that isn't exactly
HEAD), 14 (a refused tree entry, invalid guard configuration, export
policy or script baseline, a baseline over 1 MiB, or a source repository
read failure while computing script exclusions), 15 (a digest mismatch), 16 (a
budget: `ci_env_max_entries`, `ci_env_max_bytes` in the profile), 17 (the
export changed during the run), 18 (not CI-like: among others, the host
cannot resolve `/tmp`, no `cargo` on the PATH outside the export, or a
configured test lock that isn't one regular file) or 19 (a write failed
or no seed name was free).
The export's `.git` stays after a run; the host check removes the export.

It isolates the environment, not the disk. The tests still run as you,
so a test that names an absolute path (in your real home, say) can still
read it, and the toolchain in `RUSTUP_HOME` and the programs on `PATH`
are yours.

It builds everything from scratch, so it takes about as long as CI's
first run. Before it, the cheap `test-hygiene` check of the architecture
guard, which every `xtask check` runs, catches the commonest cases: a test
file that commits with no git identity in it, a path to this repository's
own `.mdkg` with no "skipped" guard, and `env`'s GNU-only `-C`, or `env`
running the `command` builtin.

**What it can't check is the operating system.** Code under
`cfg(target_os = "linux")`, Linux's socket errors (`ECONNRESET` where
macOS gives EOF) and GNU tools only show up on Linux. Running clippy for
Linux from macOS (`cargo clippy --target x86_64-unknown-linux-gnu`) isn't
cheap: it needs that target's standard library installed, and the
workspace's C dependencies (`ring`, bundled SQLite in `libsqlite3-sys`,
and `hidapi`, which finds `libudev` through `pkg-config`) need a Linux C
toolchain and sysroot to build. So the Linux leg runs on Linux.

## Local preparation

For an offline preparation run, install the pinned cargo-dist version and
a maturin version satisfying `pyproject.toml` beforehand, and populate
the dependency caches. Work in a **clean exported checkout outside the
active development checkout**: internally, `scripts/export-public.sh <out>`
creates the export described in the release checklist; for a public-source
rehearsal, use a separate clean checkout of the release source. The export
must contain the committed release changes, and have its own clean Git
commit before building, so the binary records that source's commit.
No login, upload or registry access is part of local preparation.

From that exported checkout, explicitly set `CARGO_TARGET_DIR` to its own
`target/`, overriding any user Cargo `build.target-dir` setting. cargo-dist
0.32.0 writes `target/distrib` there even with a target-dir override and may
replace its previous artifacts.
The channel acceptance runner also reads `target/distrib`, `target/package`
and `target/wheels` from this checkout. Keep all preparation artifacts in
the same checkout.

Resolve and export the Cargo home before building so Cargo and the remap
flags use the same absolute path, including for a relative or symlinked
`CARGO_HOME` override. Map it to `/cargo` after the broader directory maps.
The steps run in a subshell with `set -eu`: the first failure, including a
Cargo home that doesn't resolve, stops them without closing your shell.

```sh
cd <out>
(
set -eu
export CARGO_TARGET_DIR="$PWD/target" CARGO_NET_OFFLINE=true
CARGO_HOME="$(CDPATH= cd -P -- "${CARGO_HOME:-$HOME/.cargo}" && pwd -P)"
export CARGO_HOME
RUSTUP_HOME_DIR="${RUSTUP_HOME:-$HOME/.rustup}"
SYSROOT_DIR="$(rustc --print sysroot)"
SEP="$(printf '\037')"
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=${HOME}=/build${SEP}--remap-path-prefix=${PWD}=/workspace${SEP}--remap-path-prefix=${RUSTUP_HOME_DIR}=/rustup${SEP}--remap-path-prefix=${SYSROOT_DIR}=/rustup${SEP}--remap-path-prefix=${CARGO_HOME}=/cargo"
export CC_SHELL_ESCAPED_FLAGS=1
export CFLAGS="\"-ffile-prefix-map=${HOME}=/build\" \"-ffile-prefix-map=${PWD}=/workspace\" \"-ffile-prefix-map=${RUSTUP_HOME_DIR}=/rustup\" \"-ffile-prefix-map=${SYSROOT_DIR}=/rustup\" \"-ffile-prefix-map=${CARGO_HOME}=/cargo\""
# Keep the machine's CARGO_BUILD_JOBS setting; run one Cargo command at a time.
cargo build --release --locked --offline -p mdkg
target/release/mdkg --version
dist plan
dist generate --check
dist build --artifacts=all --target aarch64-apple-darwin
cargo package --workspace --locked --offline
maturin build --release --locked --offline --jobs "${CARGO_BUILD_JOBS:-4}" --out target/wheels
maturin sdist --out target/wheels
)
```

Choose the dist target matching the host. This checks only that target;
the release matrix still needs its other platform results. Run one Cargo
build at a time. Missing cached registry data is a failed offline gate,
and `cargo package --no-verify` does not replace package verification.
An older maturin may create diagnostic artifacts, but does not qualify
the backend version declared by the project. Install local artifacts in
temporary prefixes and exercise the CLI before publication; a generated
Homebrew formula checked with an emulator still needs real Homebrew
qualification. Registry resolution, remote URLs and attestations need
their own post-publication checks.

Cargo's publication dry run is the separate pre-publication gate below.
It may need registry metadata reads even when build dependencies are
cached, so dependency caches alone do not guarantee an offline run can
pass. An optional `cargo publish --workspace --dry-run --locked --offline`
probe must record that refusal as unqualified; it does not replace the
registry-qualified dry run. Run the latter with the required registry
access before tagging, without `CARGO_NET_OFFLINE=true` inherited from
this preparation shell.

## Updating public main

The first release started `mdkg-dev/mdkg`'s history from an export made
with `--init`. Every later release adds a commit to that history and
keeps the public repository's own `.mdkg` graph: another `--init` export
would start a new graph, with a new identity, beside it.

1. **Export without `--init`**, from the development repository, into a
   new folder. It must exit 0:

   ```sh
   scripts/export-public.sh --rev <release commit> <export>
   ```

2. **Lay it over public `main`** on a release branch, keeping the top
   `.git` and `.mdkg`. The leading `/` anchors both excludes to the top:
   the conformance fixtures under `conformance/` have `.mdkg` folders of
   their own, which must ship. `--delete` removes files the release
   dropped:

   ```sh
   cd <clean clone of mdkg-dev/mdkg>
   git switch main && git pull --ff-only
   git switch -c release-<version>
   rsync -a --delete --exclude /.git --exclude /.mdkg <export>/ ./
   git status                # .mdkg untouched; read every deletion
   git add -A
   git commit -m "mdkg <version>"
   ```

   Commit with the same public identity as the earlier releases (a
   GitHub no-reply address).

3. **Run CI on the branch.** With `main` protected, a commit reaches it
   only after `check (ubuntu-24.04)` has passed on that commit. CI runs on pushes to `main` and on pull requests, so
   start it by hand on the branch. This is the release's Linux gate:

   ```sh
   git push origin release-<version>
   gh workflow run CI --ref release-<version>
   gh run watch               # the check is green
   ```

   The push needs the `workflow` scope on the `gh` login (one-time
   setup, step 7) whenever the release changes `.github/workflows/`.

4. **Fast-forward `main`** to the same commit, with no force:

   ```sh
   git push origin release-<version>:main
   ```

   Then check that `main` is that commit, and that the workflows on it
   (`publish.yml` among them) are the release's.

If CI fails, don't tag. Fix the problem in the development repository,
export again into a new folder, and repeat from step 2 (reset the branch
to `main` first, or make a new one).

## Publish steps

Run these from a clean checkout of `mdkg-dev/mdkg` at the commit being
released. `<version>` is the release's version, as in
`crates/mdkg-cli/Cargo.toml` (`0.7.2`, say).

1. **Check the crates locally.** This publishes nothing. Use a new,
   empty target folder:

   ```sh
   CARGO_TARGET_DIR="$(mktemp -d)" cargo publish --workspace --dry-run --locked
   ```

   A target folder that an earlier dry run used can hold a compiled
   registry crate of the same version (cargo treats a registry version
   as fixed and never rebuilds it), so the dry run would check that old
   copy, not this commit's. The `crates-verify` job starts from an empty
   folder.

   Every crate the binary depends on is published with it: crates.io
   refuses a crate whose path dependencies aren't on crates.io. The
   `mdkg-api` crate is published on crates.io with the binary, but it has no stable API yet. If this step
   fails, fix it before tagging.

2. **Tag the release,** on the commit public `main` now points at. This
   publishes the GitHub Release and Homebrew,
   starts the PyPI build, and starts the `Publish` workflow, which waits
   for the GitHub Release:

   ```sh
   git tag -a v<version> -m "mdkg <version>"
   git push origin v<version>
   ```

   Watch the `Release` workflow:
   - **plan, build, host:** these build the archives and checksums, then
     create the GitHub Release.
   - **publish-homebrew-formula:** this pushes `Formula/mdkg.rb` to the
     tap.

   If a publish job fails after `host`, rerun the failed jobs from the
   workflow page; once the GitHub Release exists, never re-tag. If a build
   fails before `host`, nothing is published yet:
   1. Cancel the tag's `PyPI` and `Publish` runs, which are waiting, so
      nothing of the bad tag is uploaded.
   2. Delete the tag: `git push origin :v<version>`, then `git tag -d v<version>`.
   3. Fix the problem and tag again.

3. **npm:** once the GitHub Release exists, the `Publish` workflow's
   `npm` job waits for approval in the `npm` environment. Approved, it
   checks that the release's `mdkg-npm-package.tar.gz` is the one the
   tag's `Release` run built, then publishes it with provenance, and
   it becomes npm's `latest` (a pre-release goes to `next`). Check it:
   `npm view mdkg version`. A rerun skips a version already on npm.

4. **PyPI:** the `PyPI` workflow builds the wheels and the sdist, then
   waits at `publish`. Approve it only after the GitHub Release and npm
   are out.

5. **The previous major's users:** retire the old npm versions as the
   release plan says, for example `npm deprecate mdkg@"<0.7.0" "<message>"`.
   It's safe only once the new version is live.

6. **crates.io:** the `Publish` workflow's `crates-verify` job packages
   and verifies every crate (`cargo publish --workspace --dry-run
   --locked`); then its `crates-io` job waits for approval in the
   `crates-io` environment. Approved, it gets a 30-minute token from
   crates.io and runs `scripts/publish-crates.py`, which publishes one
   crate at a time in dependency order:

   1. `mdkg-format`
   2. `mdkg-git`
   3. `mdkg-graph`
   4. `mdkg-index`
   5. `mdkg-lock`
   6. `mdkg-log`
   7. `mdkg-coord`
   8. `mdkg-ops`
   9. `mdkg-session`
   10. `mdkg-coord-sqlite`
   11. `mdkg-api`
   12. `mdkg-run`
   13. `mdkg-wire`
   14. `mdkg-presence`
   15. `mdkg-serve`
   16. `mdkg` (the binary)

   `mdkg-api` is published on crates.io with the binary, but it has no stable API yet. A crate
   whose version is already there is skipped, so if the job stops part
   way, rerun it. When crates.io rate-limits a publish (HTTP 429), the
   script waits until the time crates.io names, if that's within 25
   minutes of the job's start (the token lasts 30); a longer wait fails
   the job with the time to rerun after. `scripts/publish-crates.py
   --plan` prints the order locally and publishes nothing; only
   `--publish` publishes.

7. **Verify each channel on a clean machine or container.** Each one must
   print the new version, then read a graph from the previous release:

   ```sh
   brew install mdkg-dev/tap/mdkg
   npm install --global mdkg
   curl --proto '=https' --tlsv1.2 -LsSf https://github.com/mdkg-dev/mdkg/releases/download/v<version>/mdkg-installer.sh | sh
   cargo install mdkg --locked
   pipx install mdkg
   ```

   Then, for each:

   ```sh
   mdkg --version
   cd <a 0.6 graph> && mdkg validate
   ```

   Check a downloaded archive against its checksum file, or against the
   release's `sha256.sum`:

   ```sh
   shasum -a 256 -c mdkg-aarch64-apple-darwin.tar.gz.sha256
   ```

   `gh attestation verify <archive> --repo mdkg-dev/mdkg` checks the
   build's attestation.

## If something goes wrong after publishing

- **A bad build:** publish a fixed patch release. Versions are never
  reused on npm, crates.io or PyPI.
- **npm:** `npm deprecate mdkg@<version> "<why; use the fix>"`.
  Unpublishing is possible only within 72 hours and blocks the version
  number for good.
- **crates.io:** `cargo yank --version <version> mdkg`, and the same for
  each library crate published with it. A yank keeps existing lockfiles
  working.
- **PyPI:** yank the release in the project's settings.
- **Homebrew:** revert the formula commit in `mdkg-dev/homebrew-tap`.
- **GitHub Release:** mark it a pre-release or delete it. The installers
  download from it.

## Changing the pipeline

- **`publish.yml` and `pypi.yml` are written by hand,** and pinned by the
  same script. `publish.yml` names the two jobs that can publish; only
  they have `id-token: write`, each behind its environment. The npm
  trusted publisher and each crate's name `publish.yml`, so renaming it
  means changing those entries first. npm publishes from it rather than
  from `release.yml` because cargo-dist 0.32's npm job reads an
  `NPM_TOKEN` secret, with no environment or OIDC option, so
  `dist-workspace.toml` leaves npm out of `publish-jobs`. It still builds
  the npm package, which the GitHub Release carries.
- **`release.yml` is generated, then pinned.** cargo-dist writes it with
  actions pinned by tag and dist installed by `curl | sh`;
  `cargo run -p mdkg-xtask -- pins` pins every action by commit and installs dist
  with `cargo install cargo-dist --version 0.32.0 --locked`, and
  `xtask check` fails on anything unpinned. `allow-dirty = ["ci"]` in
  `dist-workspace.toml` keeps `dist generate` from undoing the pins. To
  regenerate (after changing `dist-workspace.toml`, or upgrading
  cargo-dist): drop that line, run `dist generate`, put it back, run
  `cargo run -p mdkg-xtask -- pins`, and commit all three. A new action or
  tag needs a pin: `cargo run -p mdkg-xtask -- pins --resolve` looks each
  tag's commit up (read only); review it, add it to `PINS` in
  crates/mdkg-xtask/src/pins.rs, and run `pins` again.
  `xtask pins` replaces `pypa/gh-action-pypi-publish@release/v1` with
  the commit pinned for `v1.13.0`.
- **Adding Windows:** add `x86_64-pc-windows-msvc` to `targets` and
  `"powershell"` to `installers`, then run `dist generate`. First make
  `cargo run --quiet --locked -p mdkg-xtask -- check` pass on a Windows
  runner.
