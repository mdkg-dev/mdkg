//! `xtask check` and `xtask test`: the gates a change passes, in a
//! fixed order, stopping at the first failure except in the test
//! group, which runs every command and then fails.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mdkg_api::guard::{CargoMetadata, ClippyScope, GuardData};

mod runner;

use crate::affected::{Plan, Report};
use crate::env::{self, Chain, GIT_ISOLATION, GitSeed, LinkedTmp};
use crate::machine::{Flags, Machine};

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
    ) -> Result<()> {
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

/// Runs every step's build, then, under the lock `lock` takes (once, and
/// only when a test is left to run), every test whose build passed. A
/// failure never stops the group: every independent command runs, and the
/// answer is whether all passed. `exec` receives the held lock for tests.
fn run_group<L>(
    steps: &[Step],
    mut exec: impl FnMut(&[String], Option<&L>) -> bool,
    lock: impl FnOnce() -> Result<L>,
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
    if ready.is_empty() {
        return Ok(passed);
    }
    let held = lock()?;
    for test in ready {
        passed &= exec(test, Some(&held));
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

/// Run the release scanner on the committed export. A public source checkout
/// has neither the private exporter nor its policy.
fn check_public_export(ctx: &Ctx) -> Result<()> {
    const EXPORTER: &str = "scripts/export-public.sh";
    let scripts = mdkg_git::history::blobs_under(&ctx.root, "HEAD", "scripts")
        .map_err(|e| format!("list the export tools at HEAD: {e}"))?
        .ok_or_else(|| Failure::Gate("can't list the export tools at HEAD".into()))?;
    let has = |path: &str| scripts.iter().any(|blob| blob.path == path.as_bytes());
    match (has(EXPORTER), has(crate::export::POLICY)) {
        (false, false) => return Ok(()),
        (true, true) => {}
        _ => {
            return Err(Failure::Gate(
                "incomplete public export tools at HEAD".into(),
            ));
        }
    }
    step("public export of HEAD");
    let tmp =
        env::PrivateTmp::in_temp_dir().map_err(|e| format!("create public export folder: {e}"))?;
    let mut export = ctx.child(ctx.root.join(EXPORTER));
    export
        .env_remove("MDKG_EXPORT_XTASK_ROOT")
        .arg(tmp.path.join("export"));
    run(export)
}

/// Run just the architecture guard, using the same inputs as `xtask check`.
pub fn guard_only(root: &Path) -> Result<()> {
    let ctx = Ctx::for_checkout(root)?;
    guard(&ctx, None, &metadata(&ctx)?)
}

pub(crate) fn metadata(ctx: &Ctx) -> Result<Vec<u8>> {
    capture(&mut ctx.cargo(&["metadata", "--no-deps", "--format-version", "1", "--locked"]))
}

/// Run the guard with the same metadata the caller uses to select packages.
pub(crate) fn guard(ctx: &Ctx, base: Option<&str>, metadata: &[u8]) -> Result<()> {
    let report = guard_report(ctx, base, metadata)?;
    print_guard(&report);
    Ok(())
}

/// The architecture guard, in process, against the base when one is given.
fn guard_report(
    ctx: &Ctx,
    base: Option<&str>,
    metadata: &[u8],
) -> Result<mdkg_api::Report<GuardData>> {
    let file = PrivateFile::write(&ctx.root, metadata)?;
    let request = mdkg_api::guard::GuardRequest {
        cargo_metadata: Some(file.rel.clone()),
        base: base.map(str::to_owned),
        ..Default::default()
    };
    let report = mdkg_api::guard::check_repository(&ctx.root, &request);
    if report.failure.is_some() {
        print_guard(&report);
        return Err(Failure::Gate("the architecture guard failed".into()));
    }
    Ok(report)
}

fn print_guard(report: &mdkg_api::Report<GuardData>) {
    if let Some(data) = &report.data {
        for check in &data.checks {
            let counts = check
                .counts
                .iter()
                .map(|(lint, n)| format!("{lint}={n}"))
                .collect::<Vec<_>>();
            let counts = if counts.is_empty() {
                String::new()
            } else {
                format!(": {}", counts.join(", "))
            };
            println!(
                "{}: {} ({}){counts}",
                check.name,
                check.status.replace('_', " "),
                check.baseline
            );
        }
        println!("{} violation(s)", data.violations);
    }
    for d in &report.diagnostics {
        let place = match (&d.path, d.line) {
            (Some(path), Some(line)) => format!("{path}:{line}: "),
            (Some(path), None) => format!("{path}: "),
            _ => String::new(),
        };
        eprintln!("{place}{}", d.message);
    }
}

/// Rustc flags for the product Clippy pass: deny warnings, keep File lock
/// expectations on the all-targets pass, and force-warn disallowed methods plus
/// any report-only lints configured in `guard/clippy-lints.toml` so
/// `clippy-lints` is measured from the same single Clippy pass.
fn product_clippy_rustc_args(report_lints: &[String]) -> Vec<String> {
    let mut args = vec![
        "-D".to_owned(),
        "warnings".to_owned(),
        // The all-targets profile checks File lock expectations.
        "-A".to_owned(),
        "unfulfilled_lint_expectations".to_owned(),
        "--force-warn".to_owned(),
        "clippy::disallowed_methods".to_owned(),
    ];
    for lint in report_lints {
        if lint != "clippy::disallowed_methods" {
            args.push("--force-warn".to_owned());
            args.push(lint.clone());
        }
    }
    args
}

#[derive(serde::Deserialize)]
pub(crate) struct ProductMetadata {
    #[serde(flatten)]
    guard: CargoMetadata,
    #[serde(default)]
    target_directory: Option<PathBuf>,
}

pub(crate) const PRODUCT_TARGETS: &[&str] = &["--lib", "--bins"];

/// Complete the pre-build guard result with the primary product pass.
fn finish_clippy_lints(
    lints: &[String],
    report: &mut mdkg_api::Report<GuardData>,
    messages: &str,
) -> Result<()> {
    let Some(check) = report
        .data
        .as_mut()
        .and_then(|data| data.checks.iter_mut().find(|c| c.name == "clippy-lints"))
    else {
        return Ok(());
    };
    check.counts = mdkg_api::guard::measured_clippy_lints(lints, messages)
        .map_err(|e| format!("clippy-lints: {e}"))?;
    check.status = "passed".to_owned();
    report.diagnostics.retain(|d| {
        d.code != mdkg_api::Code::GuardNotMeasured || d.path.as_ref() != Some(&check.baseline)
    });
    Ok(())
}

/// Keep the workspace's all-targets Clippy policy for File locks. The
/// product profile measures the target-scoped methods for the guard and feeds
/// the same JSON messages into `clippy-lints` with zero extra Clippy passes.
pub(crate) fn product_clippy<S: AsRef<OsStr>>(
    ctx: &Ctx,
    packages: &[S],
    targets: &[&str],
    metadata: &ProductMetadata,
    scope: ClippyScope<'_>,
    report: Option<&mut mdkg_api::Report<GuardData>>,
) -> Result<()> {
    let measure_lints = report.is_some() && !matches!(scope, ClippyScope::AdditionalFeatures);
    let report_lints = if measure_lints {
        mdkg_api::guard::clippy_lint_names(&ctx.root).map_err(|e| format!("clippy-lints: {e}"))?
    } else {
        Vec::new()
    };
    let rustc_args = product_clippy_rustc_args(&report_lints);
    let mut cargo = ctx.cargo(&["clippy"]);
    let output = cargo
        .args(packages)
        .args(targets)
        .args(["--locked", "--message-format=json", "--quiet", "--"])
        .args(&rustc_args)
        .env("CLIPPY_CONF_DIR", ctx.root.join("guard/product-clippy"))
        .env(
            "CARGO_TARGET_DIR",
            metadata
                .target_directory
                .as_deref()
                .map_or_else(|| ctx.root.join("target"), Path::to_path_buf)
                .join("product-clippy"),
        )
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("product Clippy: {e}"))?;
    let messages =
        std::str::from_utf8(&output.stdout).map_err(|e| format!("product Clippy: {e}"))?;
    if !output.status.success() {
        for line in messages.lines() {
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(line)
                && event["message"]["level"] == "error"
                && let Some(text) = event["message"]["rendered"].as_str()
            {
                eprint!("{text}");
            }
        }
        return Err(Failure::Gate("product Clippy failed".to_owned()));
    }
    let violations =
        mdkg_api::guard::check_product_clippy(&ctx.root, &metadata.guard, messages, scope)
            .map_err(|e| format!("product Clippy: {e}"))?;
    for violation in &violations {
        let path = violation.path.as_deref().unwrap_or_default();
        let line = violation
            .line
            .map(|line| format!(":{line}"))
            .unwrap_or_default();
        eprintln!("{path}{line}: {}", violation.message);
    }
    if !violations.is_empty() {
        return Err(Failure::Gate(
            "product Clippy call allowances failed".to_owned(),
        ));
    }
    if measure_lints && let Some(report) = report {
        finish_clippy_lints(&report_lints, report, messages)?;
    }
    Ok(())
}

/// The guard's metadata input: a new file under `target/xtask/`, reached
/// from the checkout through no-follow opens and made exclusively (never
/// an existing file or a link), so a link planted on the way can't send
/// the write outside the checkout. Removed on drop.
#[derive(Debug)]
struct PrivateFile {
    folder: std::os::fd::OwnedFd,
    name: String,
    /// Its path from the checkout's top.
    rel: String,
}

impl PrivateFile {
    fn write(root: &Path, bytes: &[u8]) -> Result<PrivateFile> {
        use rustix::fs::{CWD, Mode, OFlags};
        use std::io::Write as _;
        let refuse = |e: rustix::io::Errno| {
            Failure::Gate(format!(
                "{}/target/xtask: {e} (a link or a non-folder there is refused)",
                root.display()
            ))
        };
        let folder_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut folder =
            rustix::fs::openat(CWD, root, folder_flags, Mode::empty()).map_err(refuse)?;
        for part in ["target", "xtask"] {
            match rustix::fs::mkdirat(&folder, part, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(refuse(e)),
            }
            folder =
                rustix::fs::openat(&folder, part, folder_flags, Mode::empty()).map_err(refuse)?;
        }
        let file_flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        // Concurrent runners in different PID namespaces can share the same PID.
        for attempt in 0..128 {
            let name = format!("cargo-metadata.{}.{attempt}.json", std::process::id());
            let fd = match rustix::fs::openat(
                &folder,
                name.as_str(),
                file_flags,
                Mode::from_raw_mode(0o600),
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::EXIST) => continue,
                Err(error) => return Err(refuse(error)),
            };
            let made = PrivateFile {
                folder,
                rel: format!("target/xtask/{name}"),
                name,
            };
            std::fs::File::from(fd)
                .write_all(bytes)
                .map_err(|e| Failure::Gate(format!("{}: {e}", made.rel)))?;
            return Ok(made);
        }
        Err("could not reserve private cargo metadata file"
            .to_owned()
            .into())
    }
}

impl Drop for PrivateFile {
    fn drop(&mut self) {
        let _ = rustix::fs::unlinkat(
            &self.folder,
            self.name.as_str(),
            rustix::fs::AtFlags::empty(),
        );
    }
}

/// The template root's coverage, from the graph's config. A tree with no
/// graph config has nothing to check.
fn template_coverage(root: &Path) -> Result<()> {
    let path = root.join(".mdkg/config.json");
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("template coverage skipped: no .mdkg/config.json");
            return Ok(());
        }
        Err(e) => return Err(Failure::Gate(format!("{}: {e}", path.display()))),
    };
    let config: serde_json::Value =
        serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    crate::template::coverage(&config)?;
    Ok(())
}

/// The selection of an affected run: the planner's answer, its report and
/// its plan.
#[derive(Debug)]
pub struct Affected {
    pub answer: mdkg_affected::AffectedData,
    pub report: Report,
    pub plan: Plan,
}

/// The selection `check --affected <base>` makes for `base..HEAD` in the
/// checkout at `root`, planned in this process (no mdkg executable
/// starts). The planner's programs are found on the caller's `path`
/// trimmed as every child's is ([`env::trusted_path`]), so none planted in
/// the checkout runs.
pub fn plan(root: &Path, path: &OsStr, base: &str, main: Option<&str>) -> Result<Affected> {
    let trusted = env::trusted_path(root, path);
    let selected = crate::affected::select(root, base, "HEAD", main, true, &trusted).map_err(|error| {
        let shown = mdkg_api::envelope::DiagnosticOut::from(&*error.diagnostic);
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&shown).unwrap_or_else(|_| error.to_string())
        );
        Failure::Gate(
            "affected verification failed; fix its diagnostic before treating the change as verified".into(),
        )
    })?;
    let report = crate::affected::report(&selected)?;
    let data = report.data()?;
    let plan = data.plan()?;
    for note in data.notes(&plan) {
        eprintln!("{note}");
    }
    Ok(Affected {
        answer: selected,
        report,
        plan,
    })
}

/// `xtask check`'s options.
#[derive(Debug, Default)]
pub struct CheckOptions {
    pub affected: Option<String>,
    pub main: Option<String>,
    pub flags: Flags,
}

/// The full check, or an affected one: returns the final line.
pub fn check(root: &Path, options: &CheckOptions) -> Result<()> {
    let git_env = if options.affected.is_some() {
        GitEnv::Isolated
    } else {
        GitEnv::Seeded(
            GitSeed::new().map_err(|e| format!("can't seed the full check's Git config: {e}"))?,
        )
    };
    let mut ctx = Ctx::new(root, &options.flags, git_env)?;
    let affected = match &options.affected {
        Some(base) => {
            verify_clean(root, None)?;
            let path = std::env::var_os("PATH").unwrap_or_default();
            let affected = plan(root, &path, base, options.main.as_deref())?;
            verify_clean(root, Some(affected.report.data()?.head_sha()?))?;
            Some(affected)
        }
        None => None,
    };
    let selection = match affected.as_ref().map(|a| &a.plan) {
        Some(Plan::Selective(selection)) => Some(selection),
        _ => None,
    };

    step("guard baseline ratchet");
    let base = match &affected {
        Some(a) => Some(a.report.data()?.base_sha()?.to_owned()),
        None => None,
    };
    let bytes = metadata(&ctx)?;
    let mut guard_report = guard_report(&ctx, base.as_deref(), &bytes)?;
    let metadata: ProductMetadata =
        serde_json::from_slice(&bytes).map_err(|e| format!("cargo metadata: {e}"))?;

    require_tools(&ctx)?;
    // Every mode, whatever the plan selects, before any build (§4).
    step("shipped credential scan");
    crate::credentials::check(root)?;
    check_public_export(&ctx)?;

    step("cargo-deny");
    ctx.run(&[
        "deny",
        "--offline",
        "--locked",
        "--config",
        "deny.toml",
        "check",
        "--hide-inclusion-graph",
        "bans",
        "licenses",
        "sources",
    ])?;

    ctx.prepare_runner()?;
    for note in &ctx.chain.notes {
        println!("{note}");
    }

    step("self-tests");
    template_coverage(root)?;
    let threads = ctx.machine.test_threads.value.clone();
    let mut selftest: Vec<String> = [
        "nextest",
        "run",
        "-p",
        "mdkg-xtask",
        "-p",
        "mdkg-first-launch",
    ]
    .map(String::from)
    .to_vec();
    let mut build = selftest.clone();
    build.push("--no-run".into());
    selftest.extend(threads.as_ref().map(|t| format!("--test-threads={t}")));
    ctx.test_group("xtask check", &[Step::built(Some(build), selftest)], &[])?;

    step("cargo fmt --check");
    ctx.run(&["fmt", "--all", "--check"])?;

    step("cargo clippy");
    match selection {
        Some(selection) => {
            if let Some(args) = selection.clippy() {
                ctx.run(&args)?;
                let names: Vec<_> = selection.packages.iter().map(String::as_str).collect();
                product_clippy(
                    &ctx,
                    &selection.clippy_packages(),
                    PRODUCT_TARGETS,
                    &metadata,
                    ClippyScope::Packages(&names),
                    Some(&mut guard_report),
                )?;
            }
        }
        None => {
            ctx.run(&[
                "clippy",
                "--workspace",
                "--all-targets",
                "--quiet",
                "--",
                "-D",
                "warnings",
            ])?;
            product_clippy(
                &ctx,
                &["--workspace"],
                PRODUCT_TARGETS,
                &metadata,
                ClippyScope::Workspace,
                Some(&mut guard_report),
            )?;
            // The Linux pip wheels build without FIDO2: lint the stub
            // backend and the hint only that build compiles.
            ctx.run(&[
                "clippy",
                "-p",
                "mdkg-presence",
                "--no-default-features",
                "--all-targets",
                "--quiet",
                "--",
                "-D",
                "warnings",
            ])?;
            product_clippy(
                &ctx,
                &["-p", "mdkg-presence", "--no-default-features"],
                PRODUCT_TARGETS,
                &metadata,
                ClippyScope::AdditionalFeatures,
                Some(&mut guard_report),
            )?;
        }
    }

    print_guard(&guard_report);

    step("unused dependencies (cargo-machete)");
    ctx.run(&["machete"])?;

    step("tests: nextest, then doctests");
    let tmp = LinkedTmp::new().map_err(|e| format!("can't make the symlinked TMPDIR: {e}"))?;
    println!("TMPDIR={} (a symlink)", tmp.linked.display());
    let mut extra: Vec<(&str, &OsStr)> = vec![("TMPDIR", tmp.linked.as_os_str())];
    if let Some((node, cli)) = ctx.machine.oracle() {
        extra.push(("MDKG_ORACLE_NODE", node.as_os_str()));
        extra.push(("MDKG_ORACLE_CLI", cli.as_os_str()));
    }
    let steps = match selection {
        Some(selection) => {
            let mut build = selection.build();
            selection
                .tests(threads.as_deref())
                .into_iter()
                .map(|test| Step::built(build.take(), test))
                .collect()
        }
        None => full_tests(affected.is_some(), threads.as_deref()),
    };
    ctx.test_group("xtask check", &steps, &extra)?;
    drop(tmp);

    // The release workflows publish: every action pinned by commit, and
    // dist installed at a fixed version.
    step("pinned workflows");
    crate::pins::check(root)?;

    // Every release archive and wheel carries the notices; they must match
    // the locked dependencies.
    step("third-party notices");
    crate::notices::check_with(root, &|name| ctx.child(name))?;

    match &affected {
        Some(a) => {
            verify_clean(root, Some(a.report.data()?.head_sha()?))?;
            println!(
                "Committed head observed before and after; writes restored during the run are not detected."
            );
            let incomplete = a.report.data()?.incomplete_suites();
            if !incomplete.is_empty() {
                return Err(Failure::Incomplete(format!(
                    "local checks passed; incomplete selected suites: {}",
                    incomplete.join(", ")
                )));
            }
            step("local checks passed");
        }
        None => step("all checks passed"),
    }
    Ok(())
}

/// The full run's builds and test commands. nextest runs every test in
/// one pool, `--no-fail-fast`, on the wave-check profile (retries, flaky
/// tests named) unless NEXTEST_PROFILE names another; an affected run
/// whose plan came back full keeps the default profile. Doctests stay on
/// cargo test. The version line's "no FIDO2" follows mdkg-presence's
/// resolved feature, so rebuilds check that build, one with no FIDO2 (the
/// Linux pip wheels'), and mdkg-presence's backend test there.
fn full_tests(affected: bool, threads: Option<&str>) -> Vec<Step> {
    let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
    let profile = var("NEXTEST_PROFILE")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| if affected { "default" } else { "wave-check" }.to_owned());
    let workspace = "nextest run --workspace --exclude mdkg-xtask --exclude mdkg-first-launch";
    let mut nextest = words(&format!("{workspace} --no-fail-fast --profile"));
    nextest.push(profile);
    nextest.extend(threads.map(|t| format!("--test-threads={t}")));
    let fido2 = "test -p mdkg -p mdkg-serve --no-default-features --features mdkg-serve/fido2 --test version";
    let no_fido2 = "test -p mdkg --no-default-features --test version";
    let presence = "test -p mdkg-presence --no-default-features --lib";
    vec![
        Step::built(Some(words(&format!("{workspace} --no-run"))), nextest),
        Step::built(None, words("test --workspace --doc --no-fail-fast")),
        Step::built(
            Some(words(&format!("{fido2} --no-run"))),
            words(&format!("{fido2} --no-fail-fast")),
        ),
        Step::built(
            Some(words(&format!("{no_fido2} --no-run"))),
            words(&format!("{no_fido2} --no-fail-fast")),
        ),
        Step::built(
            Some(words(&format!("{presence} --no-run"))),
            words(&format!("{presence} --no-fail-fast fido2::")),
        ),
    ]
}

/// `xtask test <nextest args>`: a lane's focused run with the machine's
/// limits, built first, then run under the test lock.
pub fn test(root: &Path, args: &[String]) -> Result<()> {
    let mut ctx = Ctx::new(root, &Flags::default(), GitEnv::Inherit)?;
    ctx.prepare_runner()?;
    for note in &ctx.chain.notes {
        println!("{note}");
    }
    let threads = ctx.machine.test_threads.value.as_deref();
    ctx.test_group("xtask test", &[focused_step(args, threads)], &[])
}

/// `xtask test`'s build keeps nextest's arguments except run-only controls.
/// The run keeps the caller's arguments, with machine threads as a fallback
/// before the test programs' `--` separator.
fn focused_step(args: &[String], threads: Option<&str>) -> Step {
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let (options, program_args) = args.split_at(split);
    let mut build = vec!["nextest".into(), "run".into()];
    let mut test = build.clone();
    let mut given_threads = false;
    let mut options_iter = options.iter().peekable();
    while let Some(arg) = options_iter.next() {
        let (name, attached) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(name, _)| (name, true));
        // Nextest 0.9.150's TestRunnerOpts and InterceptorOpt define the
        // --no-run conflicts. Thread and retry overrides are ignored on a build.
        let separate_value = match name {
            "--no-run" | "--fail-fast" | "--ff" | "--no-fail-fast" | "--nff" => continue,
            "--max-fail" | "--debugger" | "--tracer" | "--retries" => !attached,
            "--test-threads" | "--jobs" => {
                given_threads = true;
                !attached
            }
            _ => {
                // A thread count can be attached to shared switches, e.g. -vj2.
                let Some(value) = arg
                    .strip_prefix('-')
                    .and_then(|short| short.trim_start_matches(['r', 'v']).strip_prefix('j'))
                else {
                    build.push(arg.clone());
                    continue;
                };
                given_threads = true;
                let prefix_end = arg.len() - value.len() - 1;
                if prefix_end > 1 {
                    build.push(arg[..prefix_end].into());
                }
                value.is_empty()
            }
        };
        if separate_value {
            // A missing value must leave the following build option intact.
            // Nextest also accepts negative thread counts relative to CPU count.
            options_iter.next_if(|value| {
                !value.starts_with('-') || *value == "-" || value.parse::<i64>().is_ok()
            });
        }
    }
    build.push("--no-run".into());
    test.extend(options.iter().cloned());
    if !given_threads && let Some(threads) = threads {
        test.push(format!("--test-threads={threads}"));
    }
    test.extend(program_args.iter().cloned());
    Step::built(Some(build), test)
}

/// `xtask machine`: each limit, its value and its source.
pub fn machine() -> Result<()> {
    let machine = Machine::load(&Flags::default(), &var_os)?;
    let identities = machine.lock.identities().map_err(|e| {
        Failure::Gate(format!(
            "the test lock {}: {e}",
            machine.lock.path.display()
        ))
    })?;
    for line in machine.describe() {
        // Each report field occupies one physical line, even for multiline paths.
        println!("{}", line.replace('\r', "\\r").replace('\n', "\\n"));
    }
    for identity in identities {
        println!("test lock inode: {identity}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_product_clippy_rejects_an_unlisted_directory_read() {
        use std::fs;

        let fixture = env::PrivateTmp::in_temp_dir().unwrap();
        let root = &fixture.path;
        fs::create_dir(root.join("src")).unwrap();
        fs::create_dir_all(root.join("guard/product-clippy")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\n[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            root.join("guard.toml"),
            "baselines = \"guard\"\nchecks = [\"clippy-expect\"]\n",
        )
        .unwrap();
        fs::write(root.join("guard/clippy-expect.toml"), "").unwrap();
        fs::write(root.join("guard/spawn-allowlist.toml"), "").unwrap();
        fs::write(
            root.join("guard/product-clippy/clippy.toml"),
            "disallowed-methods = [\"std::fs::read_dir\"]\n",
        )
        .unwrap();
        let ctx = Ctx {
            root: root.clone(),
            machine: Machine::load(&Flags::default(), &|name| {
                (name == "XDG_STATE_HOME").then(|| root.clone().into_os_string())
            })
            .unwrap(),
            path: env::trusted_path(root, &var_os("PATH").unwrap_or_default()),
            git_env: GitEnv::Isolated,
            chain: Chain::default(),
            runner: None,
        };
        let source = root.join("src/main.rs");
        fs::write(&source, "fn main() {}\n").unwrap();
        ctx.run(&["generate-lockfile", "--offline"]).unwrap();
        let mut metadata: ProductMetadata =
            serde_json::from_slice(&metadata(&ctx).unwrap()).unwrap();
        metadata.target_directory = Some(root.join("target"));
        let run = || {
            product_clippy(
                &ctx,
                &["-p", "fixture"],
                &["--bins"],
                &metadata,
                ClippyScope::Packages(&["fixture"]),
                None,
            )
        };
        run().unwrap();
        fs::write(
            source,
            "fn main() -> std::io::Result<()> { drop(std::fs::read_dir(\".\")?); Ok(()) }\n",
        )
        .unwrap();
        let failure = run().unwrap_err();
        assert_eq!(failure.code(), 1);
        assert_eq!(failure.message(), "product Clippy call allowances failed");
    }

    #[test]
    fn acquisition_fixture() {
        if std::env::var_os("MDKG_XTASK_ACQUISITION_FIXTURE").is_none() {
            return;
        }
        let ctx = Ctx::new(
            &crate::checkout().unwrap(),
            &Flags::default(),
            GitEnv::Inherit,
        )
        .unwrap();
        if let Err(failure) = ctx.test_lock("xtask test") {
            std::process::exit(i32::from(failure.code()));
        }
    }

    #[test]
    fn contention_returns_75_and_the_admitted_process_reports_its_held_inode() {
        use std::fs;
        let temp = LinkedTmp::new().unwrap();
        let path = temp.linked.join("test.lock");
        fs::File::create_new(&path).unwrap();
        let profile = temp.linked.join("machine.json");
        fs::write(
            &profile,
            serde_json::json!({
                "test_lock": path, "test_lock_required": true, "test_lock_wait_s": 1
            })
            .to_string(),
        )
        .unwrap();
        let spec = mdkg_api::host::machine_test_lock(|name| {
            (name == "MDKG_MACHINE_PROFILE").then(|| profile.clone().into())
        })
        .unwrap();
        let held = mdkg_api::host::take_machine_test_lock(&spec, "outer", "fixture", None).unwrap();
        let identity = held.identity().to_owned();
        let run = || {
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "check::tests::acquisition_fixture",
                    "--nocapture",
                ])
                .env_remove("MDKG_TEST_LOCK_HELD")
                .env("MDKG_MACHINE_PROFILE", &profile)
                .env("MDKG_XTASK_ACQUISITION_FIXTURE", "1")
                .output()
                .unwrap()
        };
        let busy = run();
        assert_eq!(busy.status.code(), Some(75), "{busy:?}");
        drop(held);
        let admitted = run();
        assert!(admitted.status.success(), "{admitted:?}");
        let out = String::from_utf8(admitted.stdout).unwrap();
        assert!(
            out.lines()
                .any(|line| line == format!("test lock held: {identity}")),
            "{out}"
        );
    }

    #[test]
    fn only_acquisition_timeout_makes_a_prepared_test_group_busy() {
        use mdkg_api::host::LockError;
        let step = Step::built(Some(vec!["prepare".into()]), vec!["test".into()]);
        let result = run_group::<()>(
            std::slice::from_ref(&step),
            |args, guard| {
                assert!(guard.is_none());
                assert_eq!(args, ["prepare"]);
                true
            },
            || {
                Err(Failure::acquisition(
                    Path::new("fixture.lock"),
                    LockError::TimedOut,
                ))
            },
        );
        assert_eq!(result.unwrap_err().code(), 75);
        assert_eq!(
            Failure::acquisition(Path::new("fixture.lock"), LockError::Reentrant).code(),
            1
        );
        // Regression: a failed test (including a child exit of 75) stays a failed group.
        assert!(!run_group(&[step], |_, guard| guard.is_none(), || Ok(())).unwrap());
    }

    #[test]
    fn the_full_run_builds_then_runs_every_group() {
        let steps = full_tests(false, Some("4"));
        assert_eq!(steps.iter().filter(|s| s.build.is_some()).count(), 4);
        assert!(
            steps
                .iter()
                .flat_map(|s| &s.build)
                .all(|b| b.last().map(String::as_str) == Some("--no-run"))
        );
        if var("NEXTEST_PROFILE").is_none() {
            assert_eq!(
                steps[0].test.join(" "),
                "nextest run --workspace --exclude mdkg-xtask --exclude mdkg-first-launch --no-fail-fast --profile wave-check --test-threads=4"
            );
            let affected = full_tests(true, None);
            assert_eq!(
                affected[0].test.join(" "),
                "nextest run --workspace --exclude mdkg-xtask --exclude mdkg-first-launch --no-fail-fast --profile default"
            );
        }
        assert_eq!(
            steps[1].test.join(" "),
            "test --workspace --doc --no-fail-fast"
        );
        assert_eq!(steps[4].test.last().map(String::as_str), Some("fido2::"));
    }

    /// F6: a failed build doesn't stop the group: the doctests and the
    /// other builds' tests still run, under the lock, and the group fails.
    #[test]
    fn a_failed_build_still_runs_the_rest_of_the_group() {
        let steps = full_tests(false, None);
        let mut ran: Vec<(String, bool)> = Vec::new();
        let mut locks = 0;
        let passed = run_group(
            &steps,
            |args, test| {
                ran.push((args.join(" "), test.is_some()));
                // The workspace nextest build fails to compile.
                args.join(" ") != "nextest run --workspace --exclude mdkg-xtask --exclude mdkg-first-launch --no-run"
            },
            || {
                locks += 1;
                Ok(())
            },
        )
        .unwrap();
        assert!(!passed);
        assert_eq!(locks, 1);
        let tests: Vec<&str> = ran
            .iter()
            .filter(|(_, t)| *t)
            .map(|(a, _)| a.as_str())
            .collect();
        assert_eq!(tests.len(), 4, "{ran:?}");
        assert!(tests[0].starts_with("test --workspace --doc"));
        assert!(tests.iter().all(|t| !t.starts_with("nextest")), "{ran:?}");
        assert_eq!(ran.iter().filter(|(_, t)| !*t).count(), 4);
        // Nothing to test: no lock.
        let passed = run_group(
            &steps[..1],
            |_, _| false,
            || -> Result<()> { panic!("locked") },
        )
        .unwrap();
        assert!(!passed);
    }

    /// F8: nextest's options, `--no-run` and the machine's thread count go
    /// before a `--`; what follows it stays the test programs'.
    #[test]
    fn focused_runs_keep_the_test_programs_arguments_last() {
        let args: Vec<String> = ["-p", "mdkg", "--test", "drift", "--", "--exact", "a::b"]
            .map(String::from)
            .to_vec();
        let step = focused_step(&args, Some("4"));
        assert_eq!(
            step.build.unwrap().join(" "),
            "nextest run -p mdkg --test drift --no-run"
        );
        assert_eq!(
            step.test.join(" "),
            "nextest run -p mdkg --test drift --test-threads=4 -- --exact a::b"
        );
        // A thread count the caller gave wins; one after `--` isn't nextest's.
        let given: Vec<String> = ["-j", "2", "--", "--test-threads", "9"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            focused_step(&given, Some("4")).test.join(" "),
            "nextest run -j 2 -- --test-threads 9"
        );
        let after: Vec<String> = ["--", "--test-threads=9"].map(String::from).to_vec();
        assert_eq!(
            focused_step(&after, Some("4")).test.join(" "),
            "nextest run --test-threads=4 -- --test-threads=9"
        );
        assert_eq!(focused_step(&[], None).test.join(" "), "nextest run");
    }

    #[test]
    fn focused_build_omits_run_only_options() {
        for (run_only, default_threads) in [
            (
                &["--no-fail-fast", "--test-threads", "-2", "--retries=1"][..],
                false,
            ),
            (&["--fail-fast", "-j2", "--retries", "1"], false),
            (&["--nff", "--jobs=2"], false),
            (&["--ff", "--test-threads=2"], false),
            (&["--max-fail", "all"], true),
            (&["--debugger", "rust-gdb --args"], true),
            (&["--tracer=strace -tt"], true),
        ] {
            let build_options = [
                "-p",
                "mdkg",
                "--test=drift",
                "-Ffeature",
                "--build-jobs",
                "4",
                "-E",
                "test(a)",
                "--filterset=test(b)",
                "name-filter",
            ];
            let program_args = ["--", "--exact", "a::b"];
            let args = [run_only, &build_options, &program_args].concat();
            let step = focused_step(
                &args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
                Some("4"),
            );
            assert_eq!(
                step.build.unwrap(),
                [["nextest", "run"].as_slice(), &build_options, &["--no-run"]].concat()
            );
            let threads: &[_] = if default_threads {
                &["--test-threads=4"]
            } else {
                &[]
            };
            assert_eq!(
                step.test,
                [
                    ["nextest", "run"].as_slice(),
                    run_only,
                    &build_options,
                    threads,
                    &program_args
                ]
                .concat()
            );
        }
        let options = ["-rj2", "-vpmdkg"].map(String::from);
        let step = focused_step(&options, Some("4"));
        assert_eq!(
            step.build.unwrap(),
            ["nextest", "run", "-r", "-vpmdkg", "--no-run"]
        );
        assert_eq!(step.test, ["nextest", "run", "-rj2", "-vpmdkg"]);
    }

    #[test]
    fn focused_build_preserves_rerun_scope() {
        for rerun in [
            &["--rerun", "latest"][..],
            &["--rerun=latest"],
            &["--run-id", "latest"],
            &["-R", "latest"],
            &["-Rlatest"],
            &["-vRlatest"],
        ] {
            let args = [rerun, &["--no-fail-fast"]].concat();
            let step = focused_step(
                &args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
                None,
            );
            assert_eq!(
                step.build.unwrap(),
                [["nextest", "run"].as_slice(), rerun, &["--no-run"]].concat()
            );
            assert_eq!(step.test, [["nextest", "run"].as_slice(), &args].concat());
        }
    }

    /// F1: the metadata write follows no link: a link at the old fixed
    /// path leaves its target alone, and a linked `target` is refused.
    #[test]
    fn the_metadata_file_follows_no_link() {
        let base = std::env::temp_dir().join(format!("xtask-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, outside) = (base.join("root"), base.join("outside"));
        std::fs::create_dir_all(root.join("target/xtask")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("precious");
        std::fs::write(&victim, b"keep me").unwrap();
        std::os::unix::fs::symlink(&victim, root.join("target/xtask/cargo-metadata.json")).unwrap();
        let file = PrivateFile::write(&root, b"{}").unwrap();
        let other = PrivateFile::write(&root, b"second run").unwrap();
        assert_ne!(other.rel, file.rel);
        assert_eq!(std::fs::read(root.join(&other.rel)).unwrap(), b"second run");
        drop(other);
        assert_eq!(std::fs::read(root.join(&file.rel)).unwrap(), b"{}");
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
        let rel = file.rel.clone();
        drop(file);
        assert!(!root.join(rel).exists());

        std::fs::remove_dir_all(root.join("target")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("target")).unwrap();
        let err = PrivateFile::write(&root, b"{}").unwrap_err();
        assert!(err.message().contains("link"), "{err:?}");
        assert!(!outside.join("xtask").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn children_drop_the_variables_cargo_run_set_for_xtask() {
        for name in [
            "CARGO_PKG_NAME",
            "CARGO_PKG_VERSION",
            "CARGO_CRATE_NAME",
            "CARGO_BIN_NAME",
            "CARGO_PRIMARY_PACKAGE",
        ] {
            assert!(package_var(&OsString::from(name)), "{name}");
        }
        let manifest = OsString::from(format!("CARGO_MANIFEST_{}", "DIR"));
        assert!(package_var(&manifest));
        for kept in [
            "CARGO",
            "CARGO_HOME",
            "CARGO_BUILD_JOBS",
            "CARGO_TARGET_DIR",
            "RUSTUP_TOOLCHAIN",
        ] {
            assert!(!package_var(&OsString::from(kept)), "{kept}");
        }
    }

    #[test]
    fn tools_are_found_on_the_path_without_running_them() {
        let path = std::env::join_paths(["/no/such", "/bin"]).unwrap();
        assert!(on_path(&path, "sh"));
        assert!(!on_path(&path, "no-such-tool-xtask"));
    }

    #[test]
    fn product_clippy_reuses_messages_for_clippy_lints_and_reports_unmeasured() {
        let lints = vec![
            "clippy::too_many_lines".to_owned(),
            "clippy::allow_attributes_without_reason".to_owned(),
        ];
        let args = product_clippy_rustc_args(&lints);
        assert_eq!(
            args,
            [
                "-D",
                "warnings",
                "-A",
                "unfulfilled_lint_expectations",
                "--force-warn",
                "clippy::disallowed_methods",
                "--force-warn",
                "clippy::too_many_lines",
                "--force-warn",
                "clippy::allow_attributes_without_reason",
            ]
        );

        let tmp = env::PrivateTmp::in_temp_dir().unwrap();
        let top = &tmp.path;
        std::fs::create_dir(top.join("guard")).unwrap();
        std::fs::write(
            top.join("guard.toml"),
            "baselines = \"guard\"\nchecks = [\"clippy-lints\"]\n",
        )
        .unwrap();
        std::fs::write(
            top.join("guard/clippy-lints.toml"),
            format!("lints = {lints:?}"),
        )
        .unwrap();
        let mut report = mdkg_api::guard::check_repository(top, &Default::default());
        assert_eq!(
            report.data.as_ref().unwrap().checks[0].status,
            "not_measured"
        );
        let messages = [
            serde_json::json!({
                "reason": "compiler-message",
                "message": {
                    "code": { "code": "clippy::too_many_lines" },
                    "spans": [{
                        "file_name": "crates/mdkg-api/src/lib.rs",
                        "is_primary": true,
                        "line_start": 10,
                        "column_start": 1
                    }]
                }
            })
            .to_string(),
            serde_json::json!({
                "reason": "build-finished",
                "success": true
            })
            .to_string(),
        ]
        .join("\n");
        finish_clippy_lints(&lints, &mut report, &messages).unwrap();
        let checks = &report.data.as_ref().unwrap().checks;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, "passed");
        assert_eq!(checks[0].counts.get("clippy::too_many_lines"), Some(&1));
        assert_eq!(
            checks[0]
                .counts
                .get("clippy::allow_attributes_without_reason"),
            Some(&0)
        );
        assert!(report.diagnostics.is_empty());
    }
}
