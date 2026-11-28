# Scoping test runs: the affected planner

The affected planner reads the paths that differ between two commits and
says which tests they need. When it can't account for a change, it says
to run everything. It keeps test runs small while you iterate; run the
full suite before you ask for a merge.

**What moved in 0.7.5.** mdkg no longer has an `affected` command, a
`/v1/affected` route or an `affected.select` operation. This repository's
check runner still uses `mdkg-affected`, an internal library without a
stable API:

```sh
cargo run --quiet --locked -p mdkg-xtask -- check --affected <base> [--main <ref>]
```

It plans `<base>..HEAD` in process (no mdkg executable starts, so no
`MDKG_BIN` is needed) and runs the gates the plan selects (see
[Running the gates](#running-the-gates)). The rules below, in
`.mdkg/config.json`'s `affected` section, still apply.

The selection is based on committed paths, explicit config rules, and Go/Rust
dependency graphs. Graph documents in format 0.7 are ordinary changed paths: a
rule may select their checks, and an unmapped document requests a full run.
The 0.7.0 fixture checks are in
[`crates/mdkg-xtask/tests/affected.rs`](../crates/mdkg-xtask/tests/affected.rs):
`v07_graph_document_rules_select_checks` and `unmapped_v07_graph_document_is_full`.

## Merges of main

A branch that merges main gets every file main changed since `--base` in
its diff. Main's own runs already tested those changes, so `affected`
skips a changed path whose content at the head is exactly what main had
where the two last met: its mode and blob at the head equal those at a
merge base of the head and main, or it is absent at both. A rename or copy
is skipped only when both its paths match. Skipped paths leave `paths` and
are listed in `data.from_main` (path, status, old path), and `data.main`
names the ref, its commit and the merge bases, so a reviewer can audit the
selection. A path the branch changed itself, including a conflict
resolution that differs from main's version or a mode change, stays in
`paths` and is judged as before; a global file the branch changed still
makes the run full.

Main is `--main <ref>` (any revision, such as `origin/main` when main
lands as a pull request on a host and the local branch hasn't been
updated), else the branch `git config mdkg.mainRef` names (read from the
repository's own config file only, never the environment or a worktree's
config), else the branch `main`. When none of them resolves, nothing is
skipped, and `data.main` is absent.

In the verified mode `xtask check --affected` uses,
only an explicit `--main` naming a branch or remote-tracking ref
(`refs/heads/*`, `refs/remotes/*`) skips anything, so no ambient setting
can shrink a verified selection: without `--main` the answer is the one
without the rule, and a SHA or tag is refused in `data.main.detail`.
`cargo run --quiet --locked -p mdkg-xtask -- check --affected <base>
--main main` passes it through and prints `affected main:` with the ref,
its commit and the `from_main` count.

mdkg never requires a main branch. Any doubt skips nothing and `data.main.detail` says why: an
explicit ref that names no commit, a shallow clone, no shared history, a
git error, or a head that is on main itself (main's own range is never
skipped, since main's runs are what the rule relies on). With a stale
local main, main's newer changes don't match, so they are judged as the
branch's own and the run is less selective.

What a selective run then misses is the combination: main's change next
to the branch's own, or a branch that sets a path back to main's version
(it counts as main's). A full run of the merged result, at integration,
covers it. `a_lane_merging_main_stays_selective_for_its_own_change` and
the other `*main*` cases in `crates/mdkg-xtask/tests/affected.rs` cover
the rule, its conflict and mode cases, the no-main fallback, the
verified-mode rule and the config-only default.


## Reading a plan

`check --affected` asks for the verified plan: unresolvable revisions,
incomplete ancestry, partial clones, unreadable configuration or
snapshots, and unavailable required metadata or adapters fail with a
named diagnostic and a corrective hint, and the run stops. A verified
global or unmapped change can still request a full run. The planner's
answer has a `mode`:

- `full`: every gate runs. `reasons` says why (a global file, a path
  nothing maps, ...).
- `selective`: only what `selected` lists runs.
  - Rust: `selected.rust_targets` is the plan, each target with its
    package, kind (`test`, `bin`, `lib`, or `package` for every target of
    its package) and the grouped cargo arguments. `selected.rust` names
    the packages; a target rule can select one test of a package, so a
    prose edit under `docs/` selects only `--test commands_doc --test
    schemas` of `mdkg` here, although `rust` says `mdkg`. The runner
    turns the plan into one grouped `cargo nextest` invocation, plus
    `cargo test --doc` for a whole-package scope.
  - Go: `selected.go` has one entry per module, its folder and packages.
    This repository's runner handles Rust, so it refuses a Go selection.
  - Suites in `selected.suites` are names from the config's rules; a
    suite the runner doesn't run leaves the result incomplete (exit 3).
  - An empty selection means only paths that need no tests changed.

On a long-lived branch that hands off its commits one at a time (a lane),
plan from the head its last handoff named, not the merge base with main:
that merge base can be far back and selects the whole workspace. In a
review chain, plan from the parent of the chain's first commit, and give
the reviewer the same selection.

The checkout is never read: uncommitted, staged or untracked files don't
count, so commit first to include them.

It reads only the two commits, never your checkout: uncommitted, staged
or untracked files don't count, so commit first to include them. The Go
and Rust graphs come from the head's tree, written from git's objects into
a private temporary folder that's removed afterwards. A head with a
symlink, or with paths a disk could merge (differing only in case, say),
isn't written, and the answer is `full`. Nothing is downloaded: `go list`
runs with no go env file (`GOENV=off`), modules on, `GOPROXY=off`, no
private-module exceptions, `GOTOOLCHAIN=local` and no VCS stamping, with
a private `HOME` with go's telemetry off and your module cache passed on
(a Go installed by a version manager that looks under `HOME` won't run
there, so the answer is `full`), and lists packages as linux/amd64 (v1) with cgo on, on every
machine, and `cargo metadata` with `--offline`
and no rustup auto-install, so a module cache or toolchain you don't have
makes the answer `full` (`adapter_failed`).

The snapshot goes in the first of these that takes a new folder, so a
read-only sandbox (a Codex reviewer's, say) still gets a selection:

1. the temporary folder (`$TMPDIR`);
2. the per-user cache: `$XDG_CACHE_HOME/mdkg/affected`, else
   `~/Library/Caches/mdkg/affected` on macOS and `~/.cache/mdkg/affected`
   elsewhere;
3. `$CARGO_TARGET_DIR/mdkg-affected`: a sandbox that lets cargo build
   grants its target folder, often as the only writable one.

`data.snapshot.place` names the one used (`temp`, `user_cache` or
`cargo_target_dir`) and `data.snapshot.skipped` lists each place passed
over with why. When the snapshot isn't written the answer is `full`, with an
`adapter_failed` reason, `place` is `null`, and `data.snapshot.error` says
why: every place refused a folder (each is in `skipped`), the head's
tree was refused before any place was tried (a symlink in it, say;
`skipped` is empty), or writing it failed in the place that took the
folder (a full disk, say; that place isn't in `skipped`, and the folder
is removed). In the verified mode the plan fails with that same
error. A head
with no `Cargo.toml`, `go.mod` or content selector needs no snapshot, and
`data.snapshot` is left out.

The committed head's config is checked with mdkg's format/version guard;
an unsupported version or malformed 0.7 graph identity requests a full run
(`config_invalid`). Missing or invalid uncommitted checkout config cannot
override the committed decision. These cases are covered by
`invalid_committed_graph_configs_fail_closed` and
`checkout_config_never_changes_the_committed_decision` in the same test file.

## What it maps

- **Go:** every `go.mod` module (outside `testdata`, `vendor`, and `.` or
  `_` folders). A case variant such as `GO.MOD` is discovered but refused
  before any Go command runs, on every host. A `.go` file maps to its folder's
  package and any packages embedding that file. A package's
  dependents are its importers, transitively, plus every package whose
  tests import one of those. Files build constraints exclude (another
  OS, a tag) count too: their imports are read from their source. A
  folder whose every Go file is excluded (an `integration`-tagged test
  package, the module's own top folder included) makes the answer `full`
  when the change reaches anything it imports. Files marked `//go:build ignore` never build and don't count. Other files map to a package when they sit directly in
  its folder (except a module's top folder), under its `testdata/`, or
  among its embedded files. Removing a path beneath a package with embeds
  requests a full run because the head cannot prove its former owners.
  A build-excluded file importing `embed`, a duplicate package import path
  across modules, or an incomplete package is `adapter_failed`.
- **Rust:** the workspace members from `cargo metadata --no-deps
  --offline`. A file maps to a member when it lies in the folder holding
  one of the member's targets (`src/`, `tests/`, `src/bin/`), is a `.rs`
  file beside a target at the member's top (`build.rs`, a top-level
  `lib.rs`), or is a `.rs` file under the folder of a target outside the
  member (only beside it, when that's the repository's top); a path
  several members claim selects them all. A target whose file is missing
  at the head makes the answer `full`, and so does a non-`.rs` file under
  an outside target's folder (the target can `include_str!` it). A
  `.rs` file another crate's target reaches through a literal `#[path]`
  or `include!` selects that crate too (below); any other way of reading
  another crate's folder needs a rule naming the including crate.
  `cargo metadata` runs with a private `CARGO_HOME`.
- **Rust test files:** a changed `.rs` file that only integration tests
  reach selects just those test targets, with no rule. `affected` reads
  every workspace target's module tree from the head: its `mod`
  declarations (with `#[path]`, and inline modules), and `include!`,
  `include_str!` and `include_bytes!` with literal paths. A test's own
  root selects that test; a shared helper such as `tests/common/temp.rs`
  selects every test whose tree reaches it, in any crate. Dependent
  crates aren't selected, because the file is in no library or binary.
  A `mod` under `#[cfg]` counts, so the reading errs towards more tests.
  A file counts only under its exact tracked spelling, never by asking
  the filesystem: a path a tree names that isn't exactly a tracked path
  (another case or Unicode form, which some volumes open, or a file this
  host can't open) makes the tree uncertain, so the plan is the same on
  every host.
  A tree it can't read soundly (a module a macro names, a `cfg_attr`
  path, an include with a computed path, a `mod` whose file is missing,
  or a `mod` inside a function or macro body) counts as reaching every
  file in the repository, since a computed path can climb out of its
  root's folder; for a file that isn't `.rs`, its crate then runs whole
  beside the file's own. This widening applies only to files the Rust
  adapter maps to a member, by the **Rust** ownership rules above, and
  matching Rust target rules can still narrow a mapped crate's fallback
  ([Rules](#rules)). A file the adapter doesn't map (a crate's
  `README.md`, say, which lies outside its target folders) is left to
  the rules wherever it sits, so a file a test reads needs a rule that
  selects that test; the exception is a non-`.rs` file under the folder of
  a target outside its member, which is `full` (see **Rust** above). The whole-crate fallback stays,
  with the reason in its warning, when a library, binary, example or
  build script reaches the file, when it isn't a `.rs` file (a test may
  read it at run time), when it was deleted, or when no tree reaches it.
  A test that reads a `.rs` file at run time, rather than through `mod`
  or `include!`, isn't seen by this reading: give that file a rule naming
  the test.
  `rust_test_files_select_the_tests_whose_module_trees_reach_them` covers
  these cases.
- **Rust manifests:** before Cargo runs, every committed `Cargo.toml` is parsed
  with decoded TOML keys, including Cargo's legacy `project`,
  `dev_dependencies` and `build_dependencies` aliases. Case variants of
  `Cargo.toml` are refused before Cargo runs, even on a case-sensitive host.
  Any file named `Cargo.toml` in any ASCII casing, at any depth, is global,
  including fixtures under `testdata/` or examples under `docs/`. This also
  covers deletion and rename, even when the head has no Rust adapter.
  Patch/replace tables, paths leaving the snapshot,
  malformed manifests, a top-level `.cargo/config` or
  `.cargo/config.toml` that sets anything but `target.<triple>.runner` and
  `-C` options in `target.<triple>.rustflags`, and toolchain files
  naming a `path` request a full run. (Those two settings change how test
  programs are built and started, not which code they contain; a change
  to the file still selects everything.) The `-C` options must be ones
  that name no file: `codegen-units`, `debug-assertions`, `debuginfo`,
  `embed-bitcode`, `force-frame-pointers`, `force-unwind-tables`, `lto`,
  `opt-level`, `overflow-checks`, `panic`, `split-debuginfo`, `strip`,
  `target-cpu` and `target-feature`; any other, such as `link-arg`, `linker`, `llvm-args` or `profile-use`,
  requests a full run. The runner may name a command on `PATH`, an
  absolute path or a file under `.cargo/`; a runner naming another
  repository file requests a full run, since a change to that file would
  otherwise select only its own rule. A workspace root other than the top
  or a path dependency on any nonmember also requests a full run because
  `--no-deps` cannot show the missing edges.
- **Submodules:** a changed gitlink at either revision requests a full run,
  including deletion, rename and type changes. Rules cannot override this:
  the submodule's own code and tests are absent from the snapshot.

The `review_*` and `round3_*` cases in `crates/mdkg-xtask/tests/affected.rs` exercise these
adapter boundaries. The Rust preflight cases use a Cargo sentinel to check
that rejected manifests and toolchain files never invoke Cargo.
`root_manifest_case_variants_override_none_rules_before_cargo` and
`removed_case_variant_manifests_override_none_rules_without_an_adapter` cover
root discovery and removal under a `select: none` rule.
The `round5_*` tests cover Go manifest preflight, built-in global case variants,
and preserved case-sensitive matching for user-defined global globs.

### Known limits

- A cargo config outside the repository that patches dependencies into
  it (yours in `~/.cargo`, or one in a folder above the checkout) changes
  the real build but not the answer; so can a `rust-toolchain.toml` in a
  folder above the snapshot's place (your temporary folder, user cache or
  `$CARGO_TARGET_DIR`).
- A cgo `#include` reaching into another package's folder, or a test
  reading another package's files at run time, needs a rule. A Rust
  `#[path]` or `include!` with a literal path is followed.
- A dependency on a named registry, or a Go module or toolchain you don't
  have cached, makes the answer `full`. Anything else in a crate's folder (a README, a `fixtures/` folder)
  needs a rule. Dependents follow `path` dependencies; dev-dependencies
  end the walk.
- **Global files** run everything: any `go.mod`, `go.sum`, `Cargo.toml`
  (features unify across the workspace) or `Cargo.lock`; at the top level
  only, `go.work`, `go.work.sum`, `.go-version`, `rust-toolchain`, `rust-toolchain.toml`,
  `.tool-versions`, `.cargo/config`, `.cargo/config.toml` and
  `.mdkg/config.json`; anything under `.github/workflows/`; and whatever
  the config adds. Built-in global paths match ignoring ASCII case, including
  directory components, regardless of the host filesystem. User-defined
  `global` globs and rule `paths` still match case-sensitively. Two kinds
  of edit to a built-in global file are narrowed instead (see
  [Narrowed global files](#narrowed-global-files)).
- **Everything else** needs a rule, or the answer is `full`.

## Rules

In `.mdkg/config.json`:

```json
"affected": {
  "version": 1,
  "global": ["scripts/ci/**"],
  "rules": [
    {"paths": ["**/*.md", "docs/**"], "select": "none"},
    {"paths": ["migrations/**"], "select": {"go": ["./internal/repositories"], "suites": ["migrations"]}},
    {"paths": ["api/**/*.proto"], "select": "all"}
  ]
}
```

- `paths` are globs relative to the repository's top, matched against the
  whole path and case-sensitively: `**` as a whole segment matches any
  number of folders (zero included); `*` and `?` stay within one folder
  (so `a**b` is `a*b`); everything else matches itself. There are no
  escapes, classes or braces. A leading `/` or `\`, a trailing `/`, or
  an empty, `.` or `..` segment is invalid.
- A path selector can also be an object such as
  `{"glob": "src/**/*.rs", "contains": ["git::", "new(&config.git)"]}`.
  Its glob must match, and the file must contain at least one literal string
  (case-sensitive, without regex syntax). Selectors in `paths` are alternatives.
  Content comes from the head commit's snapshot, including repositories
  without a language manifest; checkout edits cannot change a match. When the
  head does not match, the committed base blob is checked too, so a modification
  removing the last literal still selects the rule's tests. A deleted
  or renamed-away path conservatively matches its glob without a content check.
  An unreadable snapshot or matching file makes the run full, rather than
  silently dropping tests. Empty literals, empty lists and unknown keys are
  invalid. Existing string globs keep their meaning.
- `select` is `all`, `none` (no tests needed), or named targets: Go
  package patterns (`.`, `./...`, `./dir`, `./dir/...`) that must match a
  package folder `go list` found, workspace crate names, and suite names
  (letters, digits, `.`, `_` and `-`). Targets are taken as named, with
  no dependents added.
- Rust target rules add `rust_targets` beside `rust`, without changing
  `affected.version`. For example:

  ```json
  {"paths": ["crates/cli/src/query/**"], "select": {"rust_targets": [
    {"package": "cli", "test": "query"},
    {"package": "cli", "lib": true}
  ]}}
  ```

  A target rule asserts that only the named targets exercise those paths:
  list every integration, `lib` and `bin` target that covers them, or use
  `rust` for the whole package. `lib: true` excludes documentation tests;
  use `"rust": ["cli"]` when those are required for the example above.

  A target needs a workspace package and exactly one of `test` (an integration
  target name from Cargo metadata), `bin` (binary unit tests), or `lib: true`.
  Unknown packages (in any target of the rule) and malformed entries fail closed. Cargo metadata is still offline.
  A target the head doesn't have (an older head than the shared config, say)
  is skipped with a `data.warnings` entry, and the rule's other targets still
  run; when none of a rule's targets exist at the head, its packages' whole
  tests run instead.
  A matching target rule narrows that package's tests; every dependent package
  remains selected. A dependent without an explicit target in the matching
  rules runs whole-crate tests. A matching `rust` whole-package rule, or any
  unmapped changed source path in that package, wins over finer targets when
  selections combine. Cargo receives every selected package together to
  preserve feature unification. Filters apply across that package set, so
  the union may also run another selected package's same-named target, even
  when that extra target is unconfigured or marked `test = false`. This is
  known over-selection; configured scopes still receive the checks below. A
  whole-package fallback runs the combined package set without target filters,
  replacing the fine plan conservatively. In 0.7.1, rules cannot select opt-in
  targets marked `test = false` or guarded by nonempty `required-features`.
  Such a rule returns `ok: false`, no `data`,
  a nonzero exit and `config.invalid` with a hint to remove the target entry
  or enable default testing without a feature gate. This validation precedes path selection, so
  neither an unrelated path nor a full-run global file hides the refusal.
  `rust_target_opt_in_rules_are_refused_before_selective_full_and_no_change_decisions`
  covers those cases; `rust_target_opt_in_library_and_binary_rules_are_refused`
  covers library and binary targets.
  `rust_target_feature_gated_rules_are_refused_even_with_default_features` covers
  feature gates, including ones enabled by default. Opt-in support is deferred.
  `rust_target_grouped_invocation_preserves_feature_unified_tests`
  executes the plan and checks feature-gated unit tests still run.
  `rust_target_rules_do_not_drop_uncovered_dependents` and
  `rust_target_whole_crate_fallback_dominates_default_scopes_across_paths` cover
  these safeguards.
- `rust_tests_containing` names literal strings (nonempty, matched byte for
  byte) and selects every default integration test whose module tree
  holds a file containing one of them, in any crate: the test's own file
  or a helper it reaches through `mod`, `#[path]` or `include!`. The set
  is derived from the head's sources, so a new test using the same
  helper pattern is selected with no rule edit. A tree that can't be read
  soundly counts as containing them, and so does a file that can't be
  read. Only integration tests are in the set; unit tests (`lib` and
  `bin` targets) aren't read. The tests it adds never count as a
  package's finer targets: a path that only such a rule names keeps its
  whole-crate fallback and the warning, so the path's own tests still
  run:

  ```json
  {"paths": ["src/git/**"], "select": {"rust_tests_containing": ["join(\"git\")"]}}
  ```

  `rust_tests_containing_selects_the_tests_whose_sources_hold_a_literal`
  covers it.
- Paths mapped by the Rust adapter but lacking a test-target rule keep the
  whole-crate fallback, unless their test targets can be derived (Rust
  test files, above). `data.warnings` names the path and fallback packages,
  and says why no finer targets were derived; `check --affected` prints
  it as an `affected fallback:` line. This is selective, not a full-run
  reason. Paths no adapter or rule accounts for still request a full run.
- Every matching rule applies, and `all` wins. `none` only says a path
  needs no tests: it never drops an adapter's selection or any reason
  for a full run.
- A target that names nothing (a package that doesn't exist) makes the
  answer `full` when its rule matches a changed path, so a stale rule
  fails closed.
- The section is strict: unknown keys, an empty list, an empty `select`
  object, or a `version` other than 1 make the answer `full`
  (`config_invalid`).
- The config is a global file: a change to it runs everything, unless
  the change is confined to these rules (below).

## Narrowed global files

Two edits to a built-in global file can't change what every test does,
so they don't force a full run. `affected` parses the file at the base
and at the head and compares the parsed values, so formatting, key order
and comments never count. When either side doesn't parse, or anything
else differs, the file stays global and the run is full. Only a plain
modification of a regular file up to 16 MiB counts (not a rename, a mode
change or a case variant of the name), and a user-defined `global` glob
matching the file still wins.

- **`.mdkg/config.json`, its `affected` rules only.** Every other key of
  the config, and `affected.version` and `affected.global`, must be equal,
  and both sides' `affected` sections must be valid. The rules are
  compared as a set of parsed rules, so reordering them changes nothing.
  The config then selects what the rules matching `.mdkg/config.json`
  name (the tests of `affected` itself, say), plus the targets of every
  rule the range added, changed or removed: a changed rule counts as its
  old version removed and its new one added.
- **A Cargo manifest or `Cargo.lock`, versions only.** A `Cargo.toml` may
  differ only in its package's `version`, `workspace.package.version`, and
  the `version` requirement of `path` dependencies (in any dependency
  table, `target.*` and `workspace.dependencies` included): Cargo builds
  the code at the path either way. A `Cargo.lock` may differ only in the
  versions of local packages (entries without a `source`) and in
  dependency lists naming those exact versions. A registry dependency's
  requirement, a feature, or anything else keeps the file global. The
  manifest then selects what the rules matching it name: a version bump
  changes `CARGO_PKG_VERSION`, so name the tests that read the version.

A narrowed file that no rule matches still requests a full run
(`global_file`, saying which rule is missing), so nothing changes until a
repository names the tests these edits need.

A removed rule's targets still run because the rule was the evidence that
those targets cover its paths. Once it's gone, the next change to those
paths selects something else (another rule's targets, a whole-crate
fallback, or a full run), and running the old targets once confirms they
pass at the head the range ends on, so a removal that hid a breakage is
caught in the range that made it. A changed rule runs its old and new
targets for the same reason.

A range that changes the rules is also judged under the base's rules:
every changed path must be accounted for by the base's rules on their
own as well as by the current ones, and both selections run. A rule the
range adds therefore can't exempt the range's own paths (a new
`"select": "none"` rule over a new script still leaves the script
`unmatched_path`), and `.mdkg/config.json` itself needs a matching rule
at the base. A rule takes effect for selection once it is in the base.

## When it says `full`

| Reason | Meaning |
|---|---|
| `base_missing`, `head_missing` | A revision names no commit (in a shallow clone, fetch it). |
| `base_not_ancestor` | The base isn't an ancestor of the head, or a shallow clone lacks the history. |
| `partial_clone` | Objects may be missing and would be fetched; use a full clone. |
| `global_file` | A file every test depends on changed, or a [narrowed](#narrowed-global-files) one that no rule names tests for. |
| `unmatched_path` | Nothing maps the path (add a rule if it needs no tests or names a suite), or it's a `.go` file no package builds here (build constraints, an ignored folder); no rule fixes the latter. |
| `rule_selects_all` | A rule says so. |
| `adapter_failed` | `go list` or `cargo metadata` failed or loaded a package incompletely, or the head's tree couldn't be written faithfully (a symlink, paths a disk would merge, a path git won't check out, over the size caps); the reason has the error. |
| `package_removed` | A deleted package's former importers need a full run. |
| `config_invalid` | The head has no `.mdkg/config.json`, it isn't a supported config object with valid format identity, the `affected` section is malformed, or a matching rule's target names nothing. |
| `unreadable_path` | A path isn't UTF-8, or git reported an unknown status. |

## Repository rules

This repository maps every source file and individual integration test
files in `.mdkg/config.json`. Crate module roots keep whole-package
coverage, and so do mdkg's shared test helpers
(`crates/mdkg-cli/tests/common/`). A new integration test file needs no
rule, since its targets are derived. The credential scan reads every
tracked and unignored file at run time, so no selection promises to
cover it: `xtask check` runs it in every mode, affected runs included.
A newly added module without a rule warns and falls back; add its
integration coverage to the rules as the module grows. Docs
changes select `commands_doc` and `schemas`. Changes under `.mdkg/` (nodes,
skills, agents) select those two and also the tests that read this
repository's own graph: `recovery`, `setup` and the `mdkg` binary target,
which holds the credential check. `docs/concepts.md` and
local templates also select the graph `format07` target, which checks the
generated headings table and template behavior. Local templates additionally
select `mdkg`'s `templates` test, whose private fixture uses the configured active set's
14 supported node-type templates, checks dependency preservation and rejects
malformed task data. Partial overrides use bundled defaults for absent kinds.
Other spec, loop and skill template files are not exercised by this fixture.
Shared schema/default inputs
keep whole-package coverage. The configuration is a global file, except
that a change to its `affected` rules alone selects the config's own
rule (the planner's tests in `mdkg-xtask`, the `templates` test and the
binary's unit tests) (beside what the `.mdkg/` rule selects) plus
the changed rules' targets, and a version-only change to `Cargo.toml`,
`crates/*/Cargo.toml` or `Cargo.lock` selects `version` and
`commands_doc` (see [Narrowed global files](#narrowed-global-files)).
Changes to `.config/nextest.toml`, `clippy.toml` and `.cargo/` select
everything because they can change how tests are built or run. For
plain Cargo commands on macOS, the first-launch runner is opt-in.

The git seam has one rule: a change to `crates/mdkg-git/src/`, or to any
source file that reaches git (it starts git itself, calls the
`mdkg-git` crate, or uses the coordinator's re-export of it, which
covers the signal handling that stops git), selects every test that puts a git shim on `PATH` (its source
writes a file named `git` with `join("git")`) or says `affected: git
seam` in a comment, because it depends on what the git mdkg starts
reports. The caller paths derive from content selectors, without a per-file
list or completeness guard. Rust sources containing the constructor literal
`Command::new(` are included conservatively: a configured executable need not
be named `git` in the source. Imports or type mentions alone do not match it.
`a_git_seam_change_selects_every_test_that_shims_git` checks additions, configured
executables and removals on a copy of the workspace.

## Running the gates

To run the local gates with the committed target plan:

```sh
cargo run --quiet --locked -p mdkg-xtask -- check --affected <base-ref>
```

On macOS, `xtask check` configures its test commands to use the installed
first-launch runner in both modes. See
[contributor setup](../CONTRIBUTING.md#build-and-test) for installation
and the opt-in for plain Cargo commands.

Omit `--affected` for the full gate run. Both modes run the architecture
guard (against the plan's base in affected mode), the credential scan,
xtask's and the cargo runner's own tests, `cargo fmt --check`,
cargo-machete and, after the tests, the workflow pins and the third-party
notices, whatever the plan selects. Selective mode lints the
selected packages and runs one grouped `cargo nextest` invocation, plus
`cargo test --doc` for a whole-package scope; build jobs and test
threads come from the machine's profile (`xtask machine` prints them),
never from constants. An empty Rust selection launches no Cargo test or
clippy process. The full run uses cargo-nextest for the tests and
`cargo test --workspace --doc` for the doctests; a missing cargo-nextest
or cargo-machete stops the gate with an install hint. Both modes run the
Cargo tests with `TMPDIR` set to a link xtask makes to a short folder
under `/tmp`, on macOS and Linux alike, and remove both at exit.

Affected mode starts children with no inherited `GIT_*` variable, no
global or system git config, and only the file transport. It proves the
checkout is exactly its committed head before it plans and again after
the tests, in process (`mdkg_git::committed::verify`, which starts no
`git`): a worktree top other than the checkout, a HEAD other than the
plan's, assume-unchanged or skip-worktree index flags, an untracked file
the ignore rules don't ignore, or a tracked file whose raw bytes, type or
executable bit differ from HEAD's is refused, and a layout the in-process
reads can't answer is refused rather than handed to git. These are
pre/post observations: a write restored during the run is not detected.
Ignored files, including ignored build configuration, are not verified.
The plan is refused before anything runs when the planner failed, names
a package or target that isn't a plain name, or selects a target outside
its package selection. A `full` decision runs every local gate and
reports platform, quint, release and scripts checks as outstanding with
exit 3, even without explicit suite labels. The lint suite runs Clippy for its selected packages; a
clippy.toml change requests full gates so new crates are covered
automatically. Selected scripts, platform (Ubuntu CI), quint, release
and other unhandled suites return an explicit incomplete result with
exit 3 after the local checks. This mode is for iteration; full
validation before integration remains required.

xtask's own tests carry the runner's fixture plans (captured once from
the earlier shell runner's self-test): grouped and whole-package
selections, doctests, empty selections, legacy plans, refused plans and
the machine's thread settings. The template-root check runs on every
gate run: a configured template root must have an affected-test or
full-coverage rule, so the configuration gate catches the mismatch
before integration.

The credential scan (`cargo run --quiet --locked -p mdkg-xtask --
credentials`) reads every tracked file, every untracked file git doesn't
ignore, and each link's text, unfollowed, with mdkg-api's one detector;
its exceptions are `guard/credential-allowlist.toml`. The publishing
exporter keeps its own scanner, `scripts/leak-scan.py`, for the public
export.
