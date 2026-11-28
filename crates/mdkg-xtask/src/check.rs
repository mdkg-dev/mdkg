//! `xtask check` and `xtask test`: the gates a change passes, in a
//! fixed order, stopping at the first failure except in the test
//! group, which runs every command and then fails.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mdkg_api::guard::ClippyScope;

mod runner;

use crate::affected::{Plan, Report};
use crate::env::{self, Chain, GIT_ISOLATION, LinkedTmp};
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

/// A run's settings: the checkout, the machine's limits and what every
/// child sees.
struct Ctx {
    root: PathBuf,
    machine: Machine,
    /// The trusted PATH every child gets.
    path: OsString,
    /// Whether children get git's isolation (affected runs).
    git_isolated: bool,
    /// The test commands' runner settings (macOS).
    chain: Chain,
    /// Keeps the private runner executable alive while Cargo children use it.
    runner: Option<runner::PrivateRunner>,
}

impl Ctx {
    fn new(root: &Path, flags: &Flags, git_isolated: bool) -> Result<Ctx> {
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
            git_isolated,
            chain: caller,
            runner: None,
        })
    }

    /// `program` in the checkout, with the trusted PATH, the build jobs
    /// and, in affected runs, git's isolation.
    fn child(&self, program: impl AsRef<OsStr>) -> Command {
        let mut child = command(program);
        child.current_dir(&self.root).env("PATH", &self.path);
        if let Some(jobs) = &self.machine.jobs.value {
            child.env("CARGO_BUILD_JOBS", jobs);
        }
        for (name, _) in std::env::vars_os() {
            if package_var(&name) || (self.git_isolated && name.as_bytes_starts_with(b"GIT_")) {
                child.env_remove(name);
            }
        }
        if self.git_isolated {
            child.envs(GIT_ISOLATION.iter().copied());
        }
        child
    }

    fn cargo<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut cargo = self.child("cargo");
        cargo.args(args);
        cargo
    }

    /// A test command: the runner chain on top.
    fn test_cargo<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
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
    fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<()> {
        run(self.cargo(args))
    }

    /// The test lock, held until the test group ends.
    fn test_lock(&self, entry_point: &str) -> Result<mdkg_api::host::TestLock> {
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

fn status(mut command: Command) -> std::io::Result<std::process::ExitStatus> {
    command.status()
}

fn run(command: Command) -> Result<()> {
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

/// The architecture guard, in process, against the base when one is given.
fn guard(ctx: &Ctx, base: Option<&str>) -> Result<mdkg_api::guard::CargoMetadata> {
    let metadata = ctx
        .cargo(&["metadata", "--no-deps", "--format-version", "1", "--locked"])
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    if !metadata.status.success() {
        return Err(Failure::Gate("cargo metadata failed".into()));
    }
    let file = PrivateFile::write(&ctx.root, &metadata.stdout)?;
    let request = mdkg_api::guard::GuardRequest {
        cargo_metadata: Some(file.rel.clone()),
        base: base.map(str::to_owned),
        ..Default::default()
    };
    let report = mdkg_api::guard::check_repository(&ctx.root, &request);
    if let Some(data) = &report.data {
        for check in &data.checks {
            println!(
                "{}: {} ({})",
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
    if report.failure.is_some() {
        return Err(Failure::Gate("the architecture guard failed".into()));
    }
    serde_json::from_slice(&metadata.stdout).map_err(|e| format!("cargo metadata: {e}").into())
}

/// Keep the workspace's all-targets Clippy policy for File locks. The
/// product profile measures the target-scoped methods for the guard.
fn product_clippy<S: AsRef<OsStr>>(
    ctx: &Ctx,
    packages: &[S],
    metadata: &mdkg_api::guard::CargoMetadata,
    scope: ClippyScope<'_>,
) -> Result<()> {
    let mut cargo = ctx.cargo(&["clippy"]);
    let output = cargo
        .args(packages)
        .args([
            "--lib",
            "--bins",
            "--locked",
            "--message-format=json",
            "--quiet",
            "--",
            "-D",
            "warnings",
            // The all-targets profile checks File lock expectations.
            "-A",
            "unfulfilled_lint_expectations",
            "--force-warn",
            "clippy::disallowed_methods",
        ])
        .env("CLIPPY_CONF_DIR", ctx.root.join("guard/product-clippy"))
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
    let violations = mdkg_api::guard::check_product_clippy(&ctx.root, metadata, messages, scope)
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
        let name = format!("cargo-metadata.{}.json", std::process::id());
        let file_flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(
            &folder,
            name.as_str(),
            file_flags,
            Mode::from_raw_mode(0o600),
        )
        .map_err(refuse)?;
        let made = PrivateFile {
            folder,
            rel: format!("target/xtask/{name}"),
            name,
        };
        std::fs::File::from(fd)
            .write_all(bytes)
            .map_err(|e| Failure::Gate(format!("{}: {e}", made.rel)))?;
        Ok(made)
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
    let mut ctx = Ctx::new(root, &options.flags, options.affected.is_some())?;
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
    let metadata = guard(&ctx, base.as_deref())?;

    require_tools(&ctx)?;
    // Every mode, whatever the plan selects, before any build (§4).
    step("shipped credential scan");
    crate::credentials::check(root)?;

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
                    &metadata,
                    ClippyScope::Packages(&names),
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
            product_clippy(&ctx, &["--workspace"], &metadata, ClippyScope::Workspace)?;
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
                &metadata,
                ClippyScope::AdditionalFeatures,
            )?;
        }
    }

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
    crate::notices::check(root)?;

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
    let mut nextest = words("nextest run --workspace --no-fail-fast --profile");
    nextest.push(profile);
    nextest.extend(threads.map(|t| format!("--test-threads={t}")));
    let fido2 = "test -p mdkg -p mdkg-serve --no-default-features --features mdkg-serve/fido2 --test version";
    let no_fido2 = "test -p mdkg --no-default-features --test version";
    let presence = "test -p mdkg-presence --no-default-features --lib";
    vec![
        Step::built(Some(words("nextest run --workspace --no-run")), nextest),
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
    let mut ctx = Ctx::new(root, &Flags::default(), false)?;
    ctx.prepare_runner()?;
    for note in &ctx.chain.notes {
        println!("{note}");
    }
    let threads = ctx.machine.test_threads.value.as_deref();
    ctx.test_group("xtask test", &[focused_step(args, threads)], &[])
}

/// `xtask test`'s build and run: nextest's own options go before a `--`
/// (what follows it is the test programs' arguments), so `--no-run` and
/// the machine's `--test-threads` go there too, the latter only when the
/// caller gave no thread count.
fn focused_step(args: &[String], threads: Option<&str>) -> Step {
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let (options, program_args) = args.split_at(split);
    let mut build: Vec<String> = vec!["nextest".into(), "run".into()];
    build.extend(options.iter().cloned());
    let mut test = build.clone();
    build.push("--no-run".into());
    let given = options.iter().any(|a| {
        a == "-j" || a.starts_with("--test-threads") || (a.starts_with("-j") && a.len() > 2)
    });
    if !given && let Some(threads) = threads {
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
    fn acquisition_fixture() {
        if std::env::var_os("MDKG_XTASK_ACQUISITION_FIXTURE").is_none() {
            return;
        }
        let ctx = Ctx::new(&crate::checkout().unwrap(), &Flags::default(), false).unwrap();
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
                "nextest run --workspace --no-fail-fast --profile wave-check --test-threads=4"
            );
            let affected = full_tests(true, None);
            assert_eq!(
                affected[0].test.join(" "),
                "nextest run --workspace --no-fail-fast --profile default"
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
                args.join(" ") != "nextest run --workspace --no-run"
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
}
