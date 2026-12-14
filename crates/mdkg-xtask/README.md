# mdkg-xtask

Development tooling, never published or shipped: this repository's check
runner, `cargo run --quiet --locked -p mdkg-xtask -- <command>`.

- `check [--affected <base> [--main <ref>]]`: the core gates (the
  architecture guard, the credential gate, the scan of HEAD's public export
  in the private checkout, the runner's and this crate's
  own tests, fmt, clippy, unused dependencies, the tests and doctests, the
  workflow pins and the license notices), with exit codes 0
  passed, 1 a gate failed, 2 usage, 3 local checks passed but a selected
  suite needs another runner, and 75 when the machine test lock wait expires.
- `check --ci-env <dir> --receipt <file>`: the CI-like run of a receipted
  public export (docs/releasing.md): the receipt and tree are verified and
  committed in process, then `check` runs in `<dir>` under a cleared
  environment. Refusals exit 10-19 before anything runs; a run passes the
  inner check's 0, 1, 3 or 75 on. The outer run never takes the test lock.
- `export-check [--rules <file>] [--receipt <file>] <out>`: the public
  export's content policy over a written export folder, and with `--rules`
  the private leak rules too (their `[[binary_fixture]]` pins are the only
  pin map: without them every binary file is refused). With `--receipt`,
  a wave's receipt check: this checkout must be exactly the receipt's head
  and `<out>` the tree it hashed, before the scan and after; refusals exit
  10-18 as `--ci-env`'s, findings exit 1. A room adds it as a host check
  marked `export_receipt: true`, run from the worktree at the head:
  `"argv": ["cargo", "run", "--quiet", "--locked", "-p", "mdkg-xtask",
  "--", "export-check", "--rules", "scripts/export-private-rules.toml",
  "--receipt", "{receipt}", "{export}"]`.
- `test <nextest args>`: a focused run, built first, then run under the
  machine test lock. A lock timeout exits 75.
- `machine`: each machine limit, its source, and the existing test lock’s device and inode.
- `credentials`: the credential gate: every tracked or unignored file, and
  each link's text, read for credential shapes; exceptions in
  `guard/credential-allowlist.toml`.
- `pins [--check | --resolve]`: pin the workflows' actions by commit and
  dist's install (after `dist generate`), check them, or look a tag up.
- `notices [--check]`: write `THIRD_PARTY_NOTICES.md`, or check it's
  current.
- `bench-calls …`: warm timings of mdkg read calls on a graph or a copy.
  A `--copy` holds no coordination store (none is copied: mdkg-api has no
  store-owned copy to another place), so its timings are of fresh
  coordination state, and its output and `--raw` rows say so.

Machine limits (build jobs, test threads, niceness, the test lock and its
wait, the 0.6.0 oracle) come from a flag, the environment, the machine
profile, or the default, in that order. The profile defaults to
`$XDG_CONFIG_HOME/mdkg/machine.json` (`~/.config/mdkg/machine.json` if
`XDG_CONFIG_HOME` is unset or relative). Set `MDKG_MACHINE_PROFILE` to use a
different file. The `test_lock` profile key overrides the default lock
`$XDG_STATE_HOME/mdkg/machine-tests.lock` (`~/.local/state/mdkg/machine-tests.lock`
if `XDG_STATE_HOME` is unset or relative).

On macOS, `check` and `test` build and warm a private copy of this checkout's
`mdkg-first-launch` before preparing tests. Supported downstream runners
chain through that copy.
