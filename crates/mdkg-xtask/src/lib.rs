//! This repository's check runner: `cargo run --quiet --locked -p
//! mdkg-xtask -- check` runs the gates a change passes before it merges,
//! with the machine's limits from its profile, never from constants.
//!
//! - `check --ci-env <dir> --receipt <file>`: the CI-like run of a
//!   receipted export ([`ci_env`]), with its own exit codes for each
//!   refusal (10-19).
//! - `check [--affected <base> [--main <ref>]]`: every gate (the
//!   guard, the credential scan, the private checkout's public export of HEAD,
//!   the runner's and this crate's own tests,
//!   fmt, clippy, unused dependencies, the tests and doctests, the pins and
//!   the notices), in a fixed order, with these exit codes: 0 passed, 1 a
//!   gate failed, 2 usage, 3 the local checks passed but a selected
//!   suite needs another runner.
//! - `fast-check [--base <sha>] [--mutate]`: check local and committed
//!   changes, run affected tests under the machine lock, and optionally
//!   require diff-scoped mutation testing of touched pure packages.
//! - `test <nextest args>`: a lane's focused run, built first, then run
//!   under the machine test lock.
//! - `machine`: each limit, its value and where it came from.
//! - `credentials`, `pins`, `notices`, `bench-calls`: the helpers ported
//!   from Python ([`credentials`], [`pins`], [`notices`], [`bench`]).
//! - `export-paths --rev <commit>`, `export-project --rev <commit> <out>`
//!   and `export-check [--rules <file>] [--receipt <file>] <out>`: the
//!   public export's path rules, projected rewrites, and content policy
//!   checks ([`export`]); `--receipt` binds the check to a wave's
//!   receipted export ([`ci_env::receipted`]).
//! - `leaks --rules <file> --tree <dir> (--bin <path> | --corpus <file> |
//!   --tree-only)`: the private leak check over a tree and an MCP corpus
//!   ([`leaks`]).
//! - `release-gate check` and `release-gate verify`: the single-host
//!   pre-release gate and its receipt ([`release_gate`]).

pub mod affected;
pub mod bench;
pub mod check;
pub mod ci_env;
pub mod credentials;
pub mod env;
pub mod export;
pub mod fast_check;
pub mod leaks;
pub mod machine;
pub mod notices;
pub mod pins;
pub mod release_gate;
mod strict_json;
pub mod template;
#[cfg(test)]
#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;

/// The checkout xtask runs in: the git worktree holding the current
/// folder, which `cargo run -p mdkg-xtask` requires to be in this
/// workspace. Found at run time by mdkg-git's `toplevel` with no git
/// allowed to start (a layout only git can read is refused), so no build
/// path is compiled in.
pub fn checkout() -> Result<std::path::PathBuf, String> {
    let here = std::env::current_dir().map_err(|e| format!("the current folder: {e}"))?;
    let top = mdkg_git::children::without_spawn(|| mdkg_git::toplevel(&here))
        .and_then(|found| found)
        .map_err(|e| format!("{}: {e}", here.display()))?;
    if !top.join("crates/mdkg-xtask/Cargo.toml").is_file() {
        return Err(format!(
            "{}: not this repository's checkout (no crates/mdkg-xtask)",
            top.display()
        ));
    }
    Ok(top)
}
