//! `xtask check` and `xtask test`: the gates a change passes, in a
//! fixed order, stopping at the first failure except in the test
//! group, which runs every command and then fails.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

mod architecture;
mod export;
mod pipeline;
mod runner;
#[cfg(test)]
mod tests;

pub use architecture::guard_only;
pub(crate) use architecture::{PRODUCT_TARGETS, ProductMetadata, guard, metadata, product_clippy};
use export::scan_built_mdkg;
use pipeline::focused_step;
pub use pipeline::{Affected, CheckOptions, check, machine, plan, test};

#[cfg(test)]
use architecture::{PrivateFile, finish_clippy_lints};
#[cfg(test)]
use pipeline::full_tests;

use crate::env::{self, Chain, GIT_ISOLATION, GitSeed};
use crate::machine::{Flags, Machine};
use crate::release_gate::DEFAULT_PROBE_TIMEOUT_SECS;

/// Why a run stopped: a gate failed (exit 1), the test lock was busy (exit
/// 75), the local checks passed with selected suites left to another runner
/// (exit 3), or `--ci-env` refused its input or passed its child's exit on
/// (its own code, [`crate::ci_env`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Gate(String),
    Busy(String),
    Incomplete(String),
    Exit(u8, String),
}

impl Failure {
    fn acquisition(path: &Path, error: mdkg_api::host::LockError) -> Self {
        let message = format!("the test lock {}: {error}", path.display());
        match error {
            mdkg_api::host::LockError::TimedOut => Self::Busy(message),
            _ => Self::Gate(message),
        }
    }

    pub fn code(&self) -> u8 {
        match self {
            Failure::Gate(_) => 1,
            Failure::Busy(_) => 75,
            Failure::Incomplete(_) => 3,
            Failure::Exit(code, _) => *code,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Failure::Gate(m) | Failure::Busy(m) | Failure::Incomplete(m) | Failure::Exit(_, m) => m,
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure::Gate(message)
    }
}

type Result<T, E = Failure> = std::result::Result<T, E>;

/// The checkout is exactly its HEAD (and `expected`, when given), by
/// mdkg-git's strict in-process read.
fn verify_clean(root: &Path, expected: Option<&str>) -> Result<String> {
    mdkg_git::committed::verify(root, expected).map_err(|e| Failure::Gate(e.to_string()))
}

fn plan_for_check(root: &Path, base: &str, main: Option<&str>) -> Result<Affected> {
    verify_clean(root, None)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let affected = plan(root, &path, base, main)?;
    verify_clean(root, Some(affected.report.data()?.head_sha()?))?;
    Ok(affected)
}

/// The one place xtask starts a process.
pub(crate) fn command(program: impl AsRef<OsStr>) -> Command {
    Command::new(program)
}

fn step(name: &str) {
    println!("\n== {name}");
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The process environment's variable `name`: xtask's one owner of such reads
/// (guard/clippy-expect.toml), which the credential gate uses too.
pub(crate) fn var_os(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

enum GitEnv {
    Inherit,
    Isolated,
    Seeded(GitSeed),
}

/// A run's settings: the checkout, the machine's limits and what every
/// child sees.
pub(crate) struct Ctx {
    root: PathBuf,
    machine: Machine,
    /// The trusted PATH every child gets.
    path: OsString,
    probe_timeout: Duration,
    git_env: GitEnv,
    /// The test commands' runner settings (macOS).
    chain: Chain,
    /// Keeps the private runner executable alive while Cargo children use it.
    runner: Option<runner::PrivateRunner>,
}

impl Ctx {
    fn new(root: &Path, flags: &Flags, git_env: GitEnv) -> Result<Ctx> {
        let machine = Machine::load(flags, &var_os)?;
        machine
            .lock
            .check_reentrancy(std::env::var_os("MDKG_TEST_LOCK_HELD").as_deref())
            .map_err(|e| Failure::Gate(e.to_string()))?;
        if let Some(nice) = machine.nice.value {
            rustix::process::setpriority_process(None, nice)
                .map_err(|e| format!("profile build_nice: {e}"))?;
        }
        let path = env::trusted_path(root, &std::env::var_os("PATH").unwrap_or_default());
        let caller = Chain {
            arm: var(env::ARM_RUNNER),
            x86: var(env::X86_RUNNER),
            next: var("FIRST_LAUNCH_NEXT"),
            notes: Vec::new(),
        };
        Ok(Ctx {
            root: root.to_owned(),
            machine,
            path,
            probe_timeout: DEFAULT_PROBE_TIMEOUT_SECS.duration(),
            git_env,
            chain: caller,
            runner: None,
        })
    }

    pub(crate) fn for_checkout(root: &Path) -> Result<Self> {
        Self::new(root, &Flags::default(), GitEnv::Inherit)
    }

    #[cfg(test)]
    pub(crate) fn for_test_checkout(root: &Path) -> Result<Self> {
        let machine = Machine::load(&Flags::default(), &|name| {
            (name == "XDG_STATE_HOME").then(|| root.to_path_buf().into_os_string())
        })?;
        machine
            .lock
            .check_reentrancy(None)
            .map_err(|e| Failure::Gate(e.to_string()))?;
        Ok(Ctx {
            root: root.to_owned(),
            machine,
            path: env::trusted_path(root, &var_os("PATH").unwrap_or_default()),
            probe_timeout: DEFAULT_PROBE_TIMEOUT_SECS.duration(),
            git_env: GitEnv::Isolated,
            chain: Chain::default(),
            runner: None,
        })
    }

    pub(crate) fn has_tool(&self, name: &str) -> bool {
        on_path(&self.path, name)
    }

    pub(crate) fn prepare_focused(&mut self, args: &[String]) -> Result<Vec<String>> {
        self.prepare_runner()?;
        let step = focused_step(args, self.machine.test_threads.value.as_deref());
        if let Some(build) = step.build {
            run(self.test_cargo(&build))?;
        }
        Ok(step.test)
    }

    /// `program` in the checkout, with the trusted PATH, the build jobs
    /// and Git configuration for this run.
    pub(crate) fn child(&self, program: impl AsRef<OsStr>) -> Command {
        let mut child = command(program);
        child.current_dir(&self.root).env("PATH", &self.path);
        if let Some(jobs) = &self.machine.jobs.value {
            child.env("CARGO_BUILD_JOBS", jobs);
        }
        let isolate_git = !matches!(self.git_env, GitEnv::Inherit);
        for (name, _) in std::env::vars_os() {
            if package_var(&name) || (isolate_git && name.as_bytes_starts_with(b"GIT_")) {
                child.env_remove(name);
            }
        }
        match &self.git_env {
            GitEnv::Inherit => {}
            GitEnv::Isolated => {
                child.envs(GIT_ISOLATION.iter().copied());
            }
            GitEnv::Seeded(seed) => {
                child
                    .env("GIT_CONFIG_GLOBAL", &seed.path)
                    .env("GIT_CONFIG_NOSYSTEM", "1");
            }
        }
        child
    }

    fn cargo<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut cargo = self.child("cargo");
        cargo.args(args);
        cargo
    }

    /// A test command: the runner chain on top.
    pub(crate) fn test_cargo<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut cargo = self.cargo(args);
        for (name, value) in [
            (env::ARM_RUNNER, &self.chain.arm),
            (env::X86_RUNNER, &self.chain.x86),
            ("FIRST_LAUNCH_NEXT", &self.chain.next),
        ] {
            if let Some(value) = value {
                cargo.env(name, value);
            }
        }
        cargo
    }

    /// Runs a cargo command to its end, failing the step on a failure.
    pub(crate) fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<()> {
        run(self.cargo(args))
    }

    /// The test lock, held until the test group ends.
    pub(crate) fn test_lock(&self, entry_point: &str) -> Result<mdkg_api::host::TestLock> {
        let spec = &self.machine.lock;
        let sha = mdkg_git::source::SourceRepo::at_checkout_root(&self.root)
            .and_then(|repo| repo.head_commit())
            .map_err(|e| Failure::Gate(format!("read HEAD for the test lock: {e}")))?
            .unwrap_or_default();
        let parent_lock = std::env::var_os("MDKG_TEST_LOCK_HELD");
        let lock =
            mdkg_api::host::take_machine_test_lock(spec, entry_point, &sha, parent_lock.as_deref())
                .map_err(|e| Failure::acquisition(&spec.path, e))?;
        println!("test lock: {}", lock.path().display());
        println!("test lock held: {}", lock.identity());
        Ok(lock)
    }

    /// Builds, then runs each step's test under the test lock: see
    /// [`run_group`].
    fn test_group(
        &self,
        entry_point: &str,
        steps: &[Step],
        extra: &[(&str, &OsStr)],
        private_rules: Option<&crate::leaks::Rules>,
    ) -> Result<()> {
        let scan = |_: &mdkg_api::host::TestLock| {
            private_rules.map_or(Ok(()), |rules| {
                scan_built_mdkg(self, capture, |bin, path, timeout| {
                    crate::leaks::scan_bin(rules, bin, path, timeout)
                })
            })
        };
        let passed = run_group::<mdkg_api::host::TestLock>(
            steps,
            |args, lock| {
                println!("cargo {}", args.join(" "));
                let mut cargo = self.test_cargo(args);
                if let Some(lock) = lock {
                    cargo.env("MDKG_TEST_LOCK_HELD", lock.marker());
                    cargo.envs(extra.iter().copied());
                }
                status(cargo).is_ok_and(|s| s.success())
            },
            || self.test_lock(entry_point),
            private_rules.map(|_| &scan as &LockedCheck<'_, _>),
        )?;
        if !passed {
            return Err(Failure::Gate("tests failed".into()));
        }
        Ok(())
    }
}

/// One test command, and the build (`--no-run`) that comes before the
/// test lock, if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    build: Option<Vec<String>>,
    test: Vec<String>,
}

impl Step {
    fn built(build: Option<Vec<String>>, test: Vec<String>) -> Step {
        Step { build, test }
    }
}

type LockedCheck<'a, L> = dyn Fn(&L) -> Result<()> + 'a;

/// Runs every step's build, then runs the ready tests and optional final
/// check under the same lock. Every independent command runs. The lock
/// is acquired only when a test or final check is ready.
fn run_group<L>(
    steps: &[Step],
    mut exec: impl FnMut(&[String], Option<&L>) -> bool,
    lock: impl FnOnce() -> Result<L>,
    finish: Option<&LockedCheck<'_, L>>,
) -> Result<bool> {
    let mut passed = true;
    let mut ready = Vec::new();
    for step in steps {
        let built = step.build.as_ref().is_none_or(|build| exec(build, None));
        passed &= built;
        if built {
            ready.push(&step.test);
        }
    }
    if ready.is_empty() && finish.is_none() {
        return Ok(passed);
    }
    let held = lock()?;
    for test in ready {
        passed &= exec(test, Some(&held));
    }
    if let Some(finish) = finish {
        finish(&held)?;
    }
    drop(held);
    Ok(passed)
}

/// A variable `cargo run` sets for the package it runs (xtask itself),
/// which no child should take as its own: cargo-machete, for one, reads
/// `CARGO_PKG_NAME` as "not started by cargo" and misreads its arguments.
fn package_var(name: &OsString) -> bool {
    [b"CARGO_PKG_".as_slice(), b"CARGO_MANIFEST_".as_slice()]
        .iter()
        .any(|prefix| name.as_bytes_starts_with(prefix))
        || [
            "CARGO_CRATE_NAME",
            "CARGO_BIN_NAME",
            "CARGO_PRIMARY_PACKAGE",
        ]
        .iter()
        .any(|exact| name == exact)
}

/// Bytes-level prefix test for an OsString's name.
trait StartsWith {
    fn as_bytes_starts_with(&self, prefix: &[u8]) -> bool;
}

impl StartsWith for OsString {
    fn as_bytes_starts_with(&self, prefix: &[u8]) -> bool {
        use std::os::unix::ffi::OsStrExt as _;
        self.as_bytes().starts_with(prefix)
    }
}

pub(crate) fn output(command: &mut Command) -> std::io::Result<std::process::Output> {
    command.output()
}

pub(crate) fn capture(command: &mut Command) -> Result<Vec<u8>> {
    let out =
        output(command).map_err(|e| format!("{}: {e}", command.get_program().to_string_lossy()))?;
    if !out.status.success() {
        return Err(format!(
            "{} failed ({}): {}",
            command.get_program().to_string_lossy(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out.stdout)
}

pub(crate) fn status(mut command: Command) -> std::io::Result<std::process::ExitStatus> {
    command.status()
}

pub(crate) fn run(command: Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let args: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    match status(command) {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(Failure::Gate(format!(
            "{program} {} failed ({s})",
            args.join(" ")
        ))),
        Err(e) => Err(Failure::Gate(format!("{program}: {e}"))),
    }
}

/// Whether `name` is an executable file on `path`.
fn on_path(path: &OsStr, name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::env::split_paths(path).any(|dir| {
        std::fs::metadata(dir.join(name))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// cargo-nextest runs the tests and cargo-machete the unused-dependency
/// guard; a guard that skips isn't one, so both are required.
fn require_tools(ctx: &Ctx) -> Result<()> {
    if !on_path(&ctx.path, "cargo-nextest") {
        return Err(Failure::Gate(
            "cargo-nextest is required to run the tests: brew install cargo-nextest".into(),
        ));
    }
    if !on_path(&ctx.path, "cargo-machete") {
        return Err(Failure::Gate(
            "cargo-machete is required for the unused-dependency check: cargo install cargo-machete --version 0.9.2 --locked".into(),
        ));
    }
    if !on_path(&ctx.path, "cargo-deny") {
        return Err(Failure::Gate(
            "cargo-deny is required for dependency policy: cargo install cargo-deny --version 0.22.0 --locked".into(),
        ));
    }
    Ok(())
}
