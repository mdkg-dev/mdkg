# Git parity fixtures

The mdkg-git maintainers own these fixtures. The 25 repositories and
probe cases were recorded from `600eddd1319a5831afd7f290fa40fca9f193ec76`
with Git 2.50.1 (Apple Git-155) in the harness's scrubbed configuration.

- `repositories.tar.gz` holds the worktrees, indexes, refs, object stores,
  and two local clone sources. Extraction relocates Git's absolute paths
  and reattaches the symlink-ancestor fixture's outside link.
- `cases.tsv` and `config-writes.tsv.gz` hold one row per suite, primitive,
  repository, and label. The path field records in-process (`I`), fallback
  (`F`), either (`E`), excluded (`X`), invariant (`U`), or a non-UTF-8
  filename alternate (`N`). The outcome field records a value (`V`),
  absence (`A`), or refusal (`R`). Text escapes backslash, carriage
  return, newline, tab, and NUL. Config write rows are compressed to keep
  the full byte comparisons for files larger than 1 MiB.
- `inputs.tsv` holds object names read from Git, raw prepared commit
  bytes, and the reftable ref listing used after verifying its store
  stayed byte-for-byte intact.
- `transport.tsv` holds exit codes and raw output for hardened one-shot
  requests. `batch.tsv` holds the hex-encoded requests and raw replies
  from Git's reftable `cat-file --batch-command`. The `cfg(test)` code replays
  the bytes through mdkg-git's batch parser and compares the ObjectReader
  result against the separate outcome fixture.
- `non-utf8-cases.tsv` holds the five alternate named-commit states.
  `non-utf8.tsv` holds Git's exit codes and resulting commit IDs. Both
  were captured on 2026-11-23 using Git's files backend in `rust:1-bookworm`,
  with the literal byte name `refs/heads/caf\xe9`. The suite requires all
  five rows and selects the native states when its scratch filesystem
  supports the name.
- `intent-to-add.index` is the `plain` repository's index after `git add -N
  ita.md`, captured with Git 2.50.1 (Apple Git-155) on 2026-11-25. The
  worktree suite writes it over a copy of `plain`, with `ita.md` holding
  `ita\n`, for the `tracked: intent-to-add` row.

Commit write fixtures use timestamp `1700000000`. The probes verify the
actual object IDs and current timestamps before normalizing the new IDs
to that second. Named-commit checks compare refs, reflogs, HEAD and index
against the capture and require the worktree files to remain byte-identical.

Run `cargo test --locked -p mdkg-git --lib gitparity::` for the suite.
To validate with Git absent from `PATH`, build with `cargo test --locked
-p mdkg-git --lib --no-run` and run the printed executable by absolute
path with `PATH` set to an empty directory and `gitparity::` as its filter.

## Record a replacement

Run the literal-name recorder on Linux. Mount the checkout read-only and
give the test a fresh output directory.

```sh
worktree="$(pwd -P)"
out="$(mktemp -d)"
docker run --rm \
  --mount "type=bind,source=$worktree,target=/src,readonly" \
  --mount "type=bind,source=$out,target=/out" \
  --workdir /src \
  -e CARGO_TARGET_DIR=/tmp/mdkg-target \
  -e CARGO_BUILD_JOBS=3 \
  -e CARGO_INCREMENTAL=0 \
  -e MDKG_GITPARITY_RECORD=/out \
  rust:1-bookworm \
  cargo test --locked -p mdkg-git --lib gitparity::record::record_non_utf8 -- --ignored --exact
```

The ignored test unpacks the corpus onto the container filesystem and
checks that it accepts the literal byte name. It drives the same five
named-path cases on independent files-backend copies, with scrubbed Git
config and fixed author and committer timestamps. It reads Git's exit
code, HEAD commit, index and refs, and checks the loose ref directly for
each successful commit.

The recorder normalizes the artifacts as it writes them. It preserves
raw name and HEAD bytes through lossless escaping, strips signature
seconds from the commit summary while keeping the zone, and projects
reflogs to their old and new object IDs and messages. The resulting
object IDs remain the ones Git wrote at the fixed timestamp.

Review the five rows in each output file and copy both TSVs into this
directory together. Run the normal offline suite on the replacement,
including on Linux to exercise selection of the literal-name fixture.

To refresh the batch input, use a fresh absolute output directory with
Git 2.45 or newer and reftable support. Set `MDKG_GITPARITY_RECORD` to
that directory and run `cargo test --locked -p mdkg-git --lib
gitparity::record::record_batch -- --ignored --exact`. The recorder
reads the frozen reftable repo and hex-encodes each request and stdout.
It records the object probes, history ref names, and the full object IDs
returned by Git so history can replay both ref and object lookups.
Copy the resulting `batch.tsv` into this directory and rerun the suite
with an empty `PATH`.

The `status::walk::walk` rows were recorded as `status::unlisted`, the loop
the walker replaced (task 1a04), which asked git the same question. The
unborn repository's rows were recorded on
2026-11-25 with Git 2.50.1 (Apple Git-155), once `tracked` answered an
unborn HEAD in process. Set `MDKG_GITPARITY_RECORD` to a fresh
absolute output directory and run `cargo test --locked -p mdkg-git --lib
gitparity::record::record_unborn_unlisted -- --ignored --exact`. It runs
`git status --porcelain=v1 -z --untracked-files=all --ignored` for each
path set in each status home's scrubbed child, as the live comparator
did, and writes `unborn-unlisted.tsv`; its rows replace those rows of
`cases.tsv`.
