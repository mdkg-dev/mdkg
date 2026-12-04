# mdkg-first-launch

An optional Cargo target runner for local development.

On macOS the system scans each new program at its first launch, one at a
time. nextest's list phase starts every new test program at once, and a
burst of them makes every new program on the machine wait. So a test
program in a `deps` folder that hasn't been seen (by device, inode and
modification time) runs `--list --format terse` alone under a machine-wide
lock first, then runs unchanged. A program seen before costs two `stat`s
and an `exec`. The runner never writes to stdout, and anything that goes
wrong warns and still runs the program.

- **Install:** `cargo install --locked --path crates/mdkg-first-launch`.
  On macOS, `xtask check` and `xtask test` build their own private runner
  from the checkout. For plain Cargo commands, see the opt-in in
  [CONTRIBUTING.md](../../CONTRIBUTING.md).
- **Markers:** `<target>/<profile>/.first-launch/`, beside `deps/`.
- **The lock:** `lock` in the folder `FIRST_LAUNCH_DIR` names, else in the
  machine profile's `first_launch_dir`, else `first-launch/lock` in the
  account's cache folder. On macOS it comes from `getconf
  DARWIN_USER_CACHE_DIR`. On Linux it is `$XDG_CACHE_HOME` or `$HOME/.cache`.
  The folder is found on first launches only and shared with other
  repositories' runners.
  `FIRST_LAUNCH_WAIT` bounds the wait (default 120 s).
- **Chaining:** `FIRST_LAUNCH_NEXT` names a runner to run the command
  through, split on whitespace as cargo splits a runner; the next runner
  doesn't see it.
