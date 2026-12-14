//! Local verification of the index, worktree, and optional committed changes.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use mdkg_api::guard::ClippyScope;
use serde::Deserialize;

use crate::check::{self, Ctx, Failure};
use crate::env::PrivateTmp;

type Result<T> = std::result::Result<T, Failure>;

struct Changes {
    base: String,
    paths: BTreeSet<PathBuf>,
    untracked: BTreeSet<PathBuf>,
}

fn changes(git: &impl Fn() -> Command, base: Option<&str>) -> Result<Changes> {
    // No rename folding: both the old and new package need checking.
    let status = check::capture(git().args([
        "status",
        "--porcelain=v1",
        "--no-renames",
        "--untracked-files=all",
        "-z",
    ]))?;
    let mut paths = BTreeSet::new();
    let mut untracked = BTreeSet::new();
    for row in status.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let path = row
            .get(3..)
            .filter(|p| !p.is_empty() && row[2] == b' ')
            .ok_or("invalid git status record".to_owned())?;
        let path = PathBuf::from(OsStr::from_bytes(path));
        if &row[..2] == b"??" {
            untracked.insert(path.clone());
        }
        paths.insert(path);
    }
    let revision = base.unwrap_or(if paths.is_empty() { "main" } else { "HEAD" });
    let id = check::capture(git().args([
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{revision}^{{commit}}"),
    ]))?;
    let base = std::str::from_utf8(&id)
        .map_err(|e| e.to_string())?
        .trim()
        .to_owned();
    let committed = check::capture(git().args([
        "diff",
        "--no-renames",
        "--name-only",
        "-z",
        &base,
        "HEAD",
        "--",
    ]))?;
    paths.extend(
        committed
            .split(|&b| b == 0)
            .filter(|r| !r.is_empty())
            .map(|r| PathBuf::from(OsStr::from_bytes(r))),
    );
    Ok(Changes {
        base,
        paths,
        untracked,
    })
}

#[derive(Deserialize)]
struct Workspace {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Target>,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
}

#[derive(Default)]
struct Selection {
    touched: BTreeSet<String>,
    pure_packages: BTreeSet<String>,
    pure_sources: Vec<PathBuf>,
    // Package, target kind, and name, as in the affected nextest plan.
    tests: BTreeSet<(String, String, String)>,
}

impl Selection {
    fn whole_package(&mut self, package: &str) {
        self.tests
            .insert((package.into(), "package".into(), String::new()));
    }

    fn test_packages(&self) -> BTreeSet<String> {
        self.tests.iter().map(|(pkg, _, _)| pkg.clone()).collect()
    }

    fn target_flags(&self) -> BTreeSet<String> {
        if self.tests.iter().any(|(_, kind, _)| kind == "package") {
            return BTreeSet::new();
        }
        self.tests
            .iter()
            .map(|(_, kind, name)| {
                if name.is_empty() {
                    format!("--{kind}")
                } else {
                    format!("--{kind}={name}")
                }
            })
            .collect()
    }

    fn test_filter(&self) -> Option<String> {
        self.tests
            .iter()
            .any(|(_, kind, _)| kind != "package")
            .then(|| crate::affected::nextest_filter(&self.tests))
    }
}

fn rust(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("rs"))
}

fn is_lib(kind: &str) -> bool {
    kind.ends_with("lib") || kind == "proc-macro"
}

fn test_data(pkg: &Package, dir: &Path, path: &Path) -> bool {
    if path.starts_with(dir.join("tests")) {
        return true;
    }
    if !path.ends_with("Cargo.toml") {
        return false;
    }
    path.starts_with(dir.join("fixtures"))
        || pkg.targets.iter().any(|t| {
            t.kind.iter().any(|k| k == "test")
                && t.src_path
                    .parent()
                    .is_some_and(|parent| parent != dir && path.starts_with(parent))
        })
}

fn library_input(pkg: &Package, dir: &Path, path: &Path) -> bool {
    let standard = path.starts_with(dir.join("src")) || path == dir.join("build.rs");
    pkg.targets.iter().any(|t| {
        t.kind.iter().any(|k| is_lib(k))
            && (standard
                || t.src_path
                    .parent()
                    .is_some_and(|parent| path.starts_with(parent)))
    })
}

fn select(root: &Path, paths: &BTreeSet<PathBuf>, workspace: &Workspace) -> Result<Selection> {
    let mut selected = Selection::default();
    let mut propagate = Vec::new();
    let mut outside = Vec::new();
    for path in paths {
        // These apply to every member even when the workspace root is a package.
        if matches!(
            path.to_str(),
            Some("Cargo.toml" | "Cargo.lock" | ".cargo/config.toml")
        ) {
            outside.push(path.as_path());
            continue;
        }
        let absolute = root.join(path);
        let owner = workspace
            .packages
            .iter()
            .filter_map(|p| Some((p, p.manifest_path.parent()?)))
            .filter(|(_, dir)| absolute.starts_with(dir))
            .max_by_key(|(_, dir)| dir.components().count());
        let Some((pkg, dir)) = owner else {
            outside.push(path.as_path());
            continue;
        };
        let manifest = absolute == pkg.manifest_path;
        let fixture = test_data(pkg, dir, &absolute);
        if path.ends_with("Cargo.toml") && !manifest && !fixture {
            outside.push(path.as_path());
            continue;
        }
        selected.touched.insert(pkg.name.clone());
        let target = pkg.targets.iter().find(|t| {
            t.kind.iter().any(|k| k == "test")
                && (absolute == t.src_path
                    || (t.src_path.ends_with("main.rs")
                        && t.src_path
                            .parent()
                            .is_some_and(|parent| parent != dir && absolute.starts_with(parent))))
        });
        if let Some(t) = target {
            selected
                .tests
                .insert((pkg.name.clone(), "test".into(), t.name.clone()));
        } else {
            // A manifest can remove the library, leaving only its consumers as evidence.
            // Fast-check leaves feature unification across unrelated packages to full CI.
            if manifest || (!fixture && library_input(pkg, dir, &absolute)) {
                propagate.push(&pkg.name);
            }
            if absolute
                .strip_prefix(dir.join("src"))
                .is_ok_and(|src| pure_source(&pkg.name, src))
            {
                selected.pure_packages.insert(pkg.name.clone());
                selected.pure_sources.push(path.clone());
            }
            selected.whole_package(&pkg.name);
        }
    }

    if !outside.is_empty() {
        select_outside(root, &outside, workspace, &mut selected)?;
    }
    let mut visited = BTreeSet::new();
    while let Some(name) = propagate.pop() {
        if !visited.insert(name) {
            continue;
        }
        for pkg in &workspace.packages {
            if pkg
                .dependencies
                .iter()
                .any(|d| d.path.is_some() && &d.name == name)
            {
                selected.whole_package(&pkg.name);
                propagate.push(&pkg.name);
            }
        }
    }
    // A wider change may cover a target selected by another path.
    let whole: BTreeSet<_> = selected
        .tests
        .iter()
        .filter(|(_, kind, _)| kind == "package")
        .map(|(pkg, _, _)| pkg.clone())
        .collect();
    selected
        .tests
        .retain(|(pkg, kind, _)| kind == "package" || !whole.contains(pkg));
    Ok(selected)
}

fn select_outside(
    root: &Path,
    paths: &[&Path],
    workspace: &Workspace,
    selected: &mut Selection,
) -> Result<()> {
    let config = fs::read_to_string(root.join(".mdkg/config.json"))
        .map_err(|e| format!("read .mdkg/config.json: {e}"))?;
    let Some(plan) = mdkg_affected::rust_rule_selection(&config, paths.iter().copied())? else {
        if workspace.packages.is_empty() {
            return Err("full test selection has no workspace packages"
                .to_owned()
                .into());
        }
        for pkg in &workspace.packages {
            selected.touched.insert(pkg.name.clone());
            selected.whole_package(&pkg.name);
        }
        return Ok(());
    };
    for target in plan.rust_targets {
        let pkg = workspace
            .packages
            .iter()
            .find(|p| p.name == target.package)
            .ok_or_else(|| format!("affected rules name unknown package {}", target.package))?;
        selected.touched.insert(pkg.name.clone());
        if target.kind == "package" {
            selected.whole_package(&pkg.name);
            continue;
        }
        let name = target.name.unwrap_or_default();
        if !pkg.targets.iter().any(|t| {
            t.kind.iter().any(|k| match target.kind.as_str() {
                "lib" => is_lib(k),
                _ => k == &target.kind && t.name == name,
            })
        }) {
            return Err(format!(
                "affected rules name unknown {} target {name} in {}",
                target.kind, pkg.name
            )
            .into());
        }
        selected.tests.insert((target.package, target.kind, name));
    }
    Ok(())
}

fn named_args(flag: &str, names: &BTreeSet<String>) -> Vec<String> {
    names
        .iter()
        .flat_map(|s| [flag.to_owned(), s.clone()])
        .collect()
}

enum ClippyPlan<'a> {
    Workspace,
    Packages {
        names: Vec<&'a str>,
        targets: &'static [&'static str],
    },
}

impl ClippyPlan<'_> {
    fn args(&self) -> (Vec<String>, &[&str], ClippyScope<'_>) {
        match self {
            Self::Workspace => (
                vec!["--workspace".to_owned()],
                check::PRODUCT_TARGETS,
                ClippyScope::Workspace,
            ),
            Self::Packages { names, targets } => (
                names
                    .iter()
                    .flat_map(|&name| ["-p".to_owned(), name.to_owned()])
                    .collect(),
                targets,
                ClippyScope::Packages(names),
            ),
        }
    }
}

fn clippy_plan<'a>(
    paths: &BTreeSet<PathBuf>,
    workspace: &'a Workspace,
    selection: &Selection,
) -> Option<ClippyPlan<'a>> {
    // Product Clippy policy and allowances apply to every package.
    if paths.iter().any(|path| {
        path == Path::new("guard.toml")
            || path == Path::new("guard/clippy-expect.toml")
            || path == Path::new("guard/spawn-allowlist.toml")
            || path.starts_with("guard/product-clippy")
    }) {
        return Some(ClippyPlan::Workspace);
    }
    let mut packages = BTreeSet::new();
    let (mut lib, mut bins) = (false, false);
    for package in workspace
        .packages
        .iter()
        .filter(|p| selection.touched.contains(&p.name))
    {
        for kind in package.targets.iter().flat_map(|t| &t.kind) {
            match kind.as_str() {
                "bin" => bins = true,
                kind if is_lib(kind) => lib = true,
                _ => continue,
            }
            packages.insert(package.name.as_str());
        }
    }
    let targets: &[_] = match (lib, bins) {
        (true, true) => check::PRODUCT_TARGETS,
        (true, false) => &["--lib"],
        (false, true) => &["--bins"],
        (false, false) => return None,
    };
    Some(ClippyPlan::Packages {
        names: packages.into_iter().collect(),
        targets,
    })
}

fn fmt(ctx: &Ctx, root: &Path, paths: &BTreeSet<PathBuf>) -> Result<()> {
    let existing: Vec<_> = paths
        .iter()
        .filter(|p| rust(p) && root.join(p).is_file())
        .map(|p| root.join(p))
        .collect();
    if existing.is_empty() {
        return Ok(());
    }
    let tool = if ctx.has_tool("rustfmt") {
        PathBuf::from("rustfmt")
    } else {
        let sysroot = check::capture(ctx.child("rustc").args(["--print", "sysroot"]))?;
        Path::new(
            std::str::from_utf8(&sysroot)
                .map_err(|e| e.to_string())?
                .trim(),
        )
        .join("bin/rustfmt")
    };
    let mut cmd = ctx.child(tool);
    cmd.args([
        "--check",
        "--edition",
        "2024",
        "--config",
        "skip_children=true",
    ])
    .args(existing);
    check::run(cmd)
}

#[derive(Default)]
struct Timings {
    fmt: Duration,
    clippy: Duration,
    guard: Duration,
    test_build: Duration,
    lock_wait: Duration,
    test_exec: Duration,
    mutate: Duration,
}

fn timed<T>(elapsed: &mut Duration, run: impl FnOnce() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    let result = run();
    *elapsed += start.elapsed();
    result
}

/// Run against the actual working files. Always emit timings, including failed stages.
pub fn run(root: &Path, base: Option<&str>, mutate: bool) -> Result<()> {
    let start = Instant::now();
    let mut t = Timings::default();
    let result = verify(root, base, mutate, &mut t);
    println!(
        "fast-check seconds  fmt={:.3} clippy={:.3} guard={:.3} test_build={:.3} lock_wait={:.3} test_exec={:.3} mutate={:.3} total={:.3}",
        t.fmt.as_secs_f64(),
        t.clippy.as_secs_f64(),
        t.guard.as_secs_f64(),
        t.test_build.as_secs_f64(),
        t.lock_wait.as_secs_f64(),
        t.test_exec.as_secs_f64(),
        t.mutate.as_secs_f64(),
        start.elapsed().as_secs_f64()
    );
    result
}

fn verify(root: &Path, base: Option<&str>, mutate: bool, t: &mut Timings) -> Result<()> {
    let mut ctx = Ctx::for_checkout(root)?;
    verify_with_ctx(&mut ctx, root, base, mutate, t)
}

fn verify_with_ctx(
    ctx: &mut Ctx,
    root: &Path,
    base: Option<&str>,
    mutate: bool,
    t: &mut Timings,
) -> Result<()> {
    let changes = changes(&|| ctx.child("git"), base)?;
    timed(&mut t.fmt, || fmt(ctx, root, &changes.paths))?;
    let bytes = check::metadata(ctx)?;
    let workspace = serde_json::from_slice(&bytes).map_err(|e| format!("cargo metadata: {e}"))?;
    let selection = select(root, &changes.paths, &workspace)?;
    if let Some(plan) = clippy_plan(&changes.paths, &workspace, &selection) {
        let metadata =
            serde_json::from_slice(&bytes).map_err(|e| format!("cargo metadata: {e}"))?;
        let (packages, targets, scope) = plan.args();
        timed(&mut t.clippy, || {
            check::product_clippy(ctx, &packages, targets, &metadata, scope, None)
        })?;
    }
    timed(&mut t.guard, || {
        check::guard(ctx, Some(&changes.base), &bytes)
    })?;
    if selection.tests.is_empty() {
        return Ok(());
    }
    let packages = selection.test_packages();
    let consumers = &packages - &selection.touched;
    if !consumers.is_empty() {
        println!(
            "fast-check tests  touched={:?} additional_local_consumers={consumers:?}",
            selection.touched
        );
    }
    let mut args = named_args("-p", &packages);
    args.extend(selection.target_flags());
    if let Some(filter) = selection.test_filter() {
        args.extend(["-E".into(), filter]);
    }
    args.push("--locked".into());
    let mut test = timed(&mut t.test_build, || ctx.prepare_focused(&args))?;
    test.extend(["--no-tests=fail", "--retries=0", "--color=never"].map(String::from));
    let lock = timed(&mut t.lock_wait, || {
        ctx.test_lock("xtask fast-check")
            .map_err(|e| Failure::Gate(e.message().to_owned()))
    })?;
    timed(&mut t.test_exec, || {
        let result = check::output(
            ctx.test_cargo(&test)
                .env("MDKG_TEST_LOCK_HELD", lock.marker()),
        )
        .map_err(|e| format!("nextest: {e}"))?;
        let stderr = String::from_utf8_lossy(&result.stderr);
        eprint!("{stderr}");
        nextest_result(result.status.success(), &stderr)
    })?;
    if mutate && !selection.pure_packages.is_empty() {
        timed(&mut t.mutate, || {
            mutation(ctx, &changes, &selection, lock.marker())
        })?;
    }
    Ok(())
}

// The footer is also evidence that a child's successful exit really ran tests.
fn test_summary(log: &str) -> Option<(usize, &str)> {
    let line = log
        .lines()
        .rev()
        .find_map(|line| line.trim_start().strip_prefix("Summary "))?;
    let (_, counts) = line.split_once(']')?;
    let (number, counts) = counts.trim_start().split_once(' ')?;
    let count = number.split('/').next()?.parse().ok()?;
    let result = counts
        .strip_prefix("tests run:")
        .or_else(|| counts.strip_prefix("test run:"))?;
    Some((count, result))
}

fn nextest_result(success: bool, log: &str) -> Result<()> {
    if !success {
        return Err("focused nextest failed (see diagnostics above)"
            .to_owned()
            .into());
    }
    match test_summary(log) {
        Some((ran @ 1.., stats))
            if summary_count(stats, "passed") == Some(ran)
                && !stats.contains("timed out")
                && !stats.contains("failed") =>
        {
            Ok(())
        }
        _ => Err("focused nextest has no successful nonempty test run"
            .to_owned()
            .into()),
    }
}

fn summary_count(stats: &str, label: &str) -> Option<usize> {
    stats.split(',').find_map(|stat| {
        let mut words = stat.split_whitespace();
        let count = words.next()?.parse().ok()?;
        (words.next()? == label).then_some(count)
    })
}

fn pure_source(pkg_name: &str, src_rel: &Path) -> bool {
    rust(src_rel)
        && src_rel.file_name() != Some(OsStr::new("tests.rs"))
        && !src_rel.iter().any(|part| part == "tests")
        && (matches!(pkg_name, "mdkg-format" | "mdkg-coord" | "mdkg-guard")
            || (pkg_name == "mdkg-api"
                && (src_rel == Path::new("guard.rs") || src_rel.starts_with("guard"))))
}

fn mutation(ctx: &Ctx, changes: &Changes, selection: &Selection, marker: &str) -> Result<()> {
    if !ctx.has_tool("cargo-mutants") {
        println!(
            r#"{{"stage":"mutate","status":"skipped","reason":"cargo-mutants absent from PATH"}}"#
        );
        return Err(Failure::Incomplete(
            "mutation testing was requested but cargo-mutants is unavailable".into(),
        ));
    }
    let temp = PrivateTmp::in_temp_dir().map_err(|e| format!("mutation output directory: {e}"))?;
    let diff = temp.path.join("changes.diff");
    let mut tracked = ctx.child("git");
    tracked
        .args([
            "--literal-pathspecs",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &changes.base,
            "--",
        ])
        .args(&selection.pure_sources);
    let mut patch = check::capture(&mut tracked)?;
    for path in selection
        .pure_sources
        .iter()
        .filter(|p| changes.untracked.contains(*p))
    {
        let new = check::output(
            ctx.child("git")
                .args([
                    "diff",
                    "--no-index",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--",
                    "/dev/null",
                ])
                .arg(path),
        )
        .map_err(|e| format!("untracked mutation diff: {e}"))?;
        // --no-index exits 1 for a difference, including a new file.
        if new.status.code() != Some(1) {
            return Err(format!("cannot diff {}: {}", path.display(), new.status).into());
        }
        patch.extend(new.stdout);
    }
    fs::write(&diff, patch).map_err(|e| format!("mutation diff: {e}"))?;
    let command = || {
        let mut cmd = ctx.test_cargo(&["mutants", "--in-diff"]);
        cmd.arg(&diff)
            .args(named_args("-p", &selection.pure_packages))
            .env("MDKG_TEST_LOCK_HELD", marker);
        cmd
    };
    let list = check::capture(command().args(["--list", "--json"]))
        .map_err(|e| Failure::Gate(format!("cargo mutants --list: {}", e.message())))?;
    let listed = listed_mutants(&list, std::io::stdout().lock())?;
    if listed == 0 {
        return Ok(());
    }
    let mut cmd = command();
    cmd.args([
        "--test-tool=nextest",
        "--baseline=run",
        "--cargo-arg=--locked",
        "--cargo-test-arg=--no-tests=fail",
        "--cargo-test-arg=--retries=0",
        "--cargo-arg=--color=never",
        "--output",
    ]);
    cmd.arg(&temp.path);
    cmd.args(named_args("--test-package", &selection.test_packages()));
    for flag in selection.target_flags() {
        cmd.arg(format!("--cargo-arg={flag}"));
    }
    if let Some(filter) = selection.test_filter() {
        cmd.arg(format!("--cargo-test-arg=--filterset={filter}"));
    }
    let result = check::run(cmd);
    let dir = temp.path.join("mutants.out");
    let report = fs::read(dir.join("outcomes.json"))
        .map_err(|e| format!("inconclusive mutation run: outcomes.json: {e}"))?;
    let report: MutationReport =
        serde_json::from_slice(&report).map_err(|e| format!("mutation outcomes: {e}"))?;
    let (caught, unviable) = report.verify(&dir, listed)?;
    result?;
    println!("mutation testing: {caught} caught, {unviable} unviable");
    Ok(())
}

#[derive(Deserialize)]
struct Mutant {
    file: String,
}

fn listed_mutants(json: &[u8], mut notice: impl Write) -> Result<usize> {
    let mutants: Vec<Mutant> = serde_json::from_slice(json)
        .map_err(|e| format!("cargo mutants --list returned invalid JSON: {e}"))?;
    if mutants.iter().any(|mutant| mutant.file.is_empty()) {
        return Err("cargo mutants --list returned an empty file name"
            .to_owned()
            .into());
    }
    if mutants.is_empty() {
        writeln!(
            notice,
            r#"{{"stage":"mutate","status":"skipped","reason":"no-mutable-changes"}}"#
        )
        .map_err(|e| format!("write mutation skip notice: {e}"))?;
    }
    Ok(mutants.len())
}

#[derive(Deserialize)]
struct MutationReport {
    total_mutants: usize,
    outcomes: Vec<MutationOutcome>,
}

#[derive(Deserialize)]
struct MutationOutcome {
    scenario: Scenario,
    summary: String,
    log_path: PathBuf,
    phase_results: Vec<PhaseResult>,
}

#[derive(Deserialize)]
enum Scenario {
    Baseline,
    Mutant(Mutant),
}

#[derive(Deserialize)]
struct PhaseResult {
    phase: String,
    process_status: ProcessStatus,
}

#[derive(PartialEq, Deserialize)]
enum ProcessStatus {
    Success,
    Failure(i32),
    Timeout,
    Signalled(i32),
    Other,
}

impl PhaseResult {
    fn is(&self, phase: &str, status: ProcessStatus) -> bool {
        self.phase == phase && self.process_status == status
    }
}

impl MutationReport {
    fn verify(&self, dir: &Path, listed: usize) -> Result<(usize, usize)> {
        use ProcessStatus::{Failure as Exit, Success};

        let mut baseline = false;
        let mut caught = 0;
        let mut unviable = 0;
        for outcome in &self.outcomes {
            let phases = outcome.phase_results.as_slice();
            let tested = |status| {
                matches!(phases, [build, test]
                if build.is("Build", Success) && test.is("Test", status))
            };
            let is_baseline = match &outcome.scenario {
                Scenario::Baseline => true,
                Scenario::Mutant(m) if !m.file.is_empty() => false,
                _ => return Err("mutation outcome has an empty file name".to_owned().into()),
            };
            match (is_baseline, outcome.summary.as_str()) {
                (true, "Success") if !baseline && tested(Success) => {}
                // nextest exits 100 for a failed test and 101 for a build failure.
                (false, "CaughtMutant") if tested(Exit(100)) => {}
                (false, "Unviable") if matches!(phases, [build] if build.is("Build", Exit(101))) => {
                    unviable += 1;
                    continue;
                }
                (_, "MissedMutant") => return Err("surviving mutant".to_owned().into()),
                (_, "Timeout") => return Err("mutation timed out".to_owned().into()),
                (_, summary) => {
                    return Err(format!("inconclusive mutation outcome: {summary}").into());
                }
            }
            let log = fs::read_to_string(dir.join(&outcome.log_path))
                .map_err(|e| format!("read mutation test log: {e}"))?;
            if is_baseline {
                nextest_result(true, &log)?;
                baseline = true;
            } else {
                // cargo-mutants also labels a nextest build error or no-tests
                // exit during the Test phase as CaughtMutant. Require evidence
                // of an actual test failure in that scenario's own log.
                match test_summary(&log) {
                    Some((ran @ 1.., stats))
                        if summary_count(stats, "failed")
                            .is_some_and(|n| (1..=ran).contains(&n))
                            && !stats.contains("timed out")
                            && !stats.contains("timeout")
                            && !log
                                .lines()
                                .any(|line| line.trim_start().starts_with("TIMEOUT ")) =>
                    {
                        caught += 1
                    }
                    _ => {
                        return Err(
                            "inconclusive mutant: missing failed tests or a test timed out"
                                .to_owned()
                                .into(),
                        );
                    }
                }
            }
        }
        if !baseline
            || caught == 0
            || caught + unviable != self.total_mutants
            || listed != self.total_mutants
        {
            return Err(format!(
                "inconclusive mutation run: baseline passed={baseline}, {listed} listed, {} reported, {caught} caught, {unviable} unviable",
                self.total_mutants
            ).into());
        }
        Ok((caught, unviable))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "    Summary [   0.123s] 1 test run: 1 passed, 0 skipped";
    const FAIL: &str = "    Summary [   0.123s] 1/2 tests run: 0 passed, 1 failed, 1 skipped";
    const EMPTY: &str = "    Summary [   0.001s] 0 tests run: 0 passed, 0 skipped";

    fn package_with_targets(root: &Path, name: &str, targets: &[(&str, &str)]) -> Package {
        let mut package = fixture_package(root, name, &[]);
        package.targets = targets
            .iter()
            .map(|&(kind, source)| Target {
                name: name.into(),
                kind: vec![kind.into()],
                src_path: root.join("crates").join(name).join(source),
            })
            .collect();
        package
    }

    #[test]
    fn product_clippy_targets_follow_touched_packages() {
        let root = Path::new("/repo");
        let workspace = Workspace {
            packages: vec![
                package_with_targets(root, "lib-only", &[("lib", "src/lib.rs")]),
                package_with_targets(root, "bin-only", &[("bin", "src/main.rs")]),
                package_with_targets(
                    root,
                    "both",
                    &[("lib", "src/lib.rs"), ("bin", "src/main.rs")],
                ),
                fixture_package(root, "test-only", &["test"]),
            ],
        };
        for (name, source, expected_targets) in [
            ("lib-only", "src/lib.rs", &["--lib"][..]),
            ("bin-only", "src/main.rs", &["--bins"]),
            ("both", "src/lib.rs", &["--lib", "--bins"]),
        ] {
            let paths = [PathBuf::from(format!("crates/{name}/{source}"))].into();
            let selected = select(root, &paths, &workspace).unwrap();
            let plan = clippy_plan(&paths, &workspace, &selected).unwrap();
            let (packages, targets, scope) = plan.args();
            assert_eq!(packages, ["-p", name]);
            assert_eq!(targets, expected_targets);
            assert!(matches!(scope, ClippyScope::Packages(names) if names == [name]));
        }
        let paths = ["crates/test-only/tests/test.rs".into()].into();
        let selected = select(root, &paths, &workspace).unwrap();
        assert!(clippy_plan(&paths, &workspace, &selected).is_none());
    }

    #[test]
    fn product_clippy_widens_only_for_policy_changes() {
        let root = Path::new("/repo");
        let mut mdkg = fixture_package(root, "mdkg", &[]);
        mdkg.targets.push(Target {
            name: "mdkg".into(),
            kind: vec!["bin".into()],
            src_path: root.join("crates/mdkg/src/main.rs"),
        });
        let workspace = Workspace {
            packages: vec![mdkg],
        };
        let selected = Selection {
            touched: ["mdkg".to_owned()].into(),
            ..Selection::default()
        };
        for path in [
            "guard.toml",
            "guard/clippy-expect.toml",
            "guard/spawn-allowlist.toml",
            "guard/product-clippy/clippy.toml",
            "guard/product-clippy/nested/config.toml",
        ] {
            let paths = [PathBuf::from(path)].into();
            for selection in [&selected, &Selection::default()] {
                let plan = clippy_plan(&paths, &workspace, selection).unwrap();
                let (packages, targets, scope) = plan.args();
                assert_eq!(packages, ["--workspace"], "{path}");
                assert_eq!(targets, check::PRODUCT_TARGETS, "{path}");
                assert!(matches!(scope, ClippyScope::Workspace), "{path}");
            }
        }
        for path in ["guard/README.md", "guard/product-clippy-notes/README.md"] {
            let paths = [PathBuf::from(path), "crates/mdkg/src/main.rs".into()].into();
            let plan = clippy_plan(&paths, &workspace, &selected).unwrap();
            let (packages, targets, scope) = plan.args();
            assert_eq!(packages, ["-p", "mdkg"], "{path}");
            assert_eq!(targets, ["--bins"], "{path}");
            assert!(matches!(scope, ClippyScope::Packages(["mdkg"])), "{path}");
        }
    }

    #[test]
    fn verify_rejects_unlisted_directory_read_before_tests() {
        let fixture = PrivateTmp::in_temp_dir().unwrap();
        let root = &fixture.path;
        crate::test_git::init(root, "main");
        for (path, contents) in [
            (
                "Cargo.toml",
                "[workspace]\n[package]\nname = \"fast-check-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (".mdkg/config.json", "{}"),
            (
                "guard.toml",
                "baselines = \"guard\"\nchecks = [\"clippy-expect\"]\n",
            ),
            ("guard/clippy-expect.toml", ""),
            ("guard/spawn-allowlist.toml", ""),
            (
                "guard/product-clippy/clippy.toml",
                "disallowed-methods = [\"std::fs::read_dir\"]\n",
            ),
            ("src/main.rs", "fn main() {}\n"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        check::capture(
            check::command("cargo")
                .current_dir(root)
                .args(["generate-lockfile", "--offline"]),
        )
        .unwrap();
        check::capture(check::command("git").current_dir(root).args(["add", "."])).unwrap();
        crate::test_git::commit(root, &["-m", "base"]);
        fs::write(
            root.join("src/main.rs"),
            r#"fn main() -> std::io::Result<()> {
    drop(std::fs::read_dir(".")?);
    Ok(())
}

#[test]
fn smoke() {
    panic!("fast-check must fail before running this test");
}
"#,
        )
        .unwrap();

        let mut ctx = Ctx::for_test_checkout(root).unwrap();
        let mut timings = Timings::default();
        let failure = verify_with_ctx(&mut ctx, root, None, false, &mut timings).unwrap_err();
        assert_eq!(failure.code(), 1);
        assert_eq!(failure.message(), "product Clippy call allowances failed");
        assert_eq!(timings.test_build, Duration::ZERO);
        assert_eq!(timings.lock_wait, Duration::ZERO);
        assert_eq!(timings.test_exec, Duration::ZERO);
    }

    #[test]
    fn rust_edit_with_empty_selection_cannot_pass() {
        assert!(matches!(nextest_result(true, EMPTY), Err(Failure::Gate(_))));
        let tmp = PrivateTmp::in_temp_dir().unwrap();
        fs::create_dir(tmp.path.join(".mdkg")).unwrap();
        fs::write(tmp.path.join(".mdkg/config.json"), "{}").unwrap();
        assert!(matches!(
            select(
                &tmp.path,
                &[PathBuf::from("loose.rs")].into(),
                &Workspace { packages: vec![] }
            ),
            Err(Failure::Gate(_))
        ));
        assert!(nextest_result(true, PASS).is_ok());
    }

    #[test]
    fn timeout_or_compile_error_cannot_pass() {
        for log in [
            "TIMEOUT while running test",
            "error: could not compile package",
        ] {
            assert!(matches!(nextest_result(false, log), Err(Failure::Gate(_))));
        }
    }

    #[test]
    fn preflight_only_skips_an_empty_mutant_list() {
        let mut notice = Vec::new();
        for invalid in [b"[".as_slice(), b"null", b"{}", b"[null]", b"[{}]"] {
            assert!(matches!(
                listed_mutants(invalid, &mut notice),
                Err(Failure::Gate(_))
            ));
        }
        assert_eq!(
            listed_mutants(br#"[{"file":"src/lib.rs"}]"#, &mut notice).unwrap(),
            1
        );
        assert!(notice.is_empty());
        assert_eq!(listed_mutants(b"[]", &mut notice).unwrap(), 0);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&notice).unwrap(),
            serde_json::json!({"stage":"mutate","status":"skipped","reason":"no-mutable-changes"})
        );
    }

    #[test]
    fn verify_requires_a_tested_baseline_and_accounts_for_each_mutant() {
        use serde_json::json;
        let tmp = PrivateTmp::in_temp_dir().unwrap();
        let build = json!({"phase":"Build","process_status":"Success"});
        let test = |status| json!({"phase":"Test","process_status":status});
        let baseline = json!({"scenario":"Baseline", "summary":"Success", "log_path":"baseline.log",
            "phase_results":[build, test(json!("Success"))]});
        let caught = json!({"scenario":{"Mutant":{"file":"src/lib.rs"}}, "summary":"CaughtMutant",
            "log_path":"mutant.log", "phase_results":[build, test(json!({"Failure":100}))]});
        let mut unviable = caught.clone();
        unviable["summary"] = json!("Unviable");
        unviable["phase_results"] = json!([{"phase":"Build","process_status":{"Failure":101}}]);

        let verify = |outcomes, total: usize, listed: usize| {
            let report: MutationReport = serde_json::from_value(json!({
                "total_mutants":total, "outcomes":outcomes
            }))
            .unwrap();
            report.verify(&tmp.path, listed)
        };
        fs::write(tmp.path.join("baseline.log"), PASS).unwrap();
        fs::write(tmp.path.join("mutant.log"), FAIL).unwrap();
        assert_eq!(
            verify(json!([baseline, caught, unviable]), 2, 2).unwrap(),
            (1, 1)
        );
        for (outcomes, total, listed) in [
            (json!([baseline, unviable]), 1, 1),
            (json!([baseline, caught]), 2, 2),
            (json!([baseline, caught]), 1, 2),
            (json!([caught]), 1, 1),
            (json!([baseline, baseline, caught]), 1, 1),
        ] {
            assert!(matches!(
                verify(outcomes, total, listed),
                Err(Failure::Gate(_))
            ));
        }
        for summary in ["MissedMutant", "Timeout", "Success", "Failure", "unknown"] {
            let mut other = caught.clone();
            other["summary"] = json!(summary);
            assert!(
                matches!(
                    verify(json!([baseline, caught, other]), 2, 2),
                    Err(Failure::Gate(_))
                ),
                "{summary}"
            );
        }
        let mut no_tests = caught.clone();
        no_tests["phase_results"][1] = test(json!({"Failure":4}));
        assert!(matches!(
            verify(json!([baseline, no_tests]), 1, 1),
            Err(Failure::Gate(_))
        ));
        for log in [
            EMPTY,
            "build failed",
            "Summary [1s] 1 test run: 0 failed",
            "TIMEOUT [1s] sample\n    Summary [1s] 1 test run: 1 failed",
        ] {
            fs::write(tmp.path.join("mutant.log"), log).unwrap();
            assert!(
                matches!(
                    verify(json!([baseline, caught]), 1, 1),
                    Err(Failure::Gate(_))
                ),
                "{log}"
            );
        }
        fs::write(tmp.path.join("mutant.log"), FAIL).unwrap();
        let mut failed = baseline.clone();
        failed["summary"] = json!("Failure");
        failed["phase_results"][1] = test(json!({"Failure":100}));
        assert!(matches!(
            verify(json!([failed, caught]), 1, 1),
            Err(Failure::Gate(_))
        ));
        for log in [EMPTY, FAIL, "Summary [1s] 1 test run: incomplete"] {
            fs::write(tmp.path.join("baseline.log"), log).unwrap();
            assert!(
                matches!(
                    verify(json!([baseline, caught]), 1, 1),
                    Err(Failure::Gate(_))
                ),
                "{log}"
            );
        }
    }

    fn check_manifest(
        root: &Path,
        workspace: &Workspace,
        path: &str,
        name: &str,
        expected_targets: &[&str],
    ) -> Selection {
        let paths = [PathBuf::from(path)].into();
        let selected = select(root, &paths, workspace).unwrap();
        assert_eq!(selected.touched, [name.to_owned()].into());
        assert!(selected.pure_sources.is_empty() && selected.pure_packages.is_empty());
        let plan = clippy_plan(&paths, workspace, &selected).unwrap();
        let (packages, targets, scope) = plan.args();
        assert_eq!(packages, ["-p", name]);
        assert_eq!(targets, expected_targets);
        assert!(matches!(scope, ClippyScope::Packages(names) if names == [name]));
        selected
    }

    #[test]
    fn library_edits_reach_transitive_dependents_and_test_edits_stay_local() {
        let root = Path::new("/repo");
        let package = |name: &str, dependency: Option<&str>| {
            let dir = root.join(name);
            Package {
                name: name.into(),
                manifest_path: dir.join("Cargo.toml"),
                targets: vec![
                    Target {
                        name: name.into(),
                        kind: vec!["lib".into()],
                        src_path: dir.join("src/lib.rs"),
                    },
                    Target {
                        name: "cases".into(),
                        kind: vec!["test".into()],
                        src_path: dir.join("tests/cases/main.rs"),
                    },
                    Target {
                        name: "smoke".into(),
                        kind: vec!["test".into()],
                        src_path: dir.join("src/qa/main.rs"),
                    },
                ],
                dependencies: dependency
                    .into_iter()
                    .map(|d| Dependency {
                        name: d.into(),
                        path: Some(root.join(d)),
                    })
                    .collect(),
            }
        };
        let workspace = Workspace {
            packages: vec![
                package("mdkg-format", None),
                package("reader", Some("mdkg-format")),
                package("client", Some("reader")),
                package("other", None),
            ],
        };
        let selection =
            |path: &str| select(root, &[PathBuf::from(path)].into(), &workspace).unwrap();
        let api = selection("mdkg-format/src/lib.rs");
        assert_eq!(
            api.test_packages(),
            ["client", "mdkg-format", "reader"].map(String::from).into()
        );
        assert_eq!(api.touched, ["mdkg-format".to_owned()].into());
        assert_eq!(api.pure_packages, api.touched);

        let manifest = check_manifest(
            root,
            &workspace,
            "mdkg-format/Cargo.toml",
            "mdkg-format",
            &["--lib"],
        );
        assert_eq!(manifest.test_packages(), api.test_packages());
        assert!(manifest.test_filter().is_none());

        for path in [
            "mdkg-format/tests/cases/main.rs",
            "mdkg-format/src/qa/helper.rs",
            "mdkg-format/src/tests.rs",
            "mdkg-format/src/parse/tests.rs",
            "mdkg-format/src/parse/tests/nested/case.rs",
            "mdkg-format/src/data.json",
            "mdkg-format/build.rs",
            "mdkg-format/examples/demo.rs",
            "reader/src/lib.rs",
        ] {
            let selected = selection(path);
            assert!(
                selected.pure_sources.is_empty() && selected.pure_packages.is_empty(),
                "{path}"
            );
        }
        let path = "mdkg-format/src/parse/reader.rs";
        let mixed = select(
            root,
            &[PathBuf::from(path), "mdkg-format/src/parse/tests.rs".into()].into(),
            &workspace,
        )
        .unwrap();
        assert_eq!(mixed.pure_sources, [PathBuf::from(path)]);
        assert_eq!(mixed.pure_packages, api.touched);
        let test = selection("reader/tests/cases/nested.rs");
        assert_eq!(test.test_packages(), ["reader".to_owned()].into());
        assert_eq!(test.target_flags(), ["--test=cases".to_owned()].into());
        assert!(test.pure_packages.is_empty() && test.pure_sources.is_empty());
    }

    fn consumer_workspace(root: &Path, targets: &[(&str, &str)]) -> Workspace {
        let package = package_with_targets(root, "mdkg-format", targets);
        let mut consumer = package_with_targets(root, "consumer", &[("lib", "src/lib.rs")]);
        consumer.dependencies.push(Dependency {
            name: package.name.clone(),
            path: Some(root.join("crates/mdkg-format")),
        });
        Workspace {
            packages: vec![package, consumer, fixture_package(root, "other", &[])],
        }
    }

    #[test]
    fn binary_only_manifest_keeps_tests_local() {
        let root = Path::new("/repo");
        for name in ["tool", "mdkg-format"] {
            let bin = package_with_targets(root, name, &[("bin", "src/main.rs")]);
            let mut other = fixture_package(root, "other", &["smoke"]);
            other.dependencies.push(Dependency {
                name: name.into(),
                path: None,
            });
            let workspace = Workspace {
                packages: vec![bin, other],
            };
            let selected = check_manifest(
                root,
                &workspace,
                &format!("crates/{name}/Cargo.toml"),
                name,
                &["--bins"],
            );
            assert_eq!(selected.test_packages(), [name.to_owned()].into());

            let source = PathBuf::from(format!("crates/{name}/src/main.rs"));
            let code = select(root, &[source.clone()].into(), &workspace).unwrap();
            if name == "mdkg-format" {
                assert_eq!(code.pure_packages, selected.touched);
                assert_eq!(code.pure_sources, [source]);
            } else {
                assert!(code.pure_packages.is_empty() && code.pure_sources.is_empty());
            }
        }
    }

    #[test]
    fn removed_library_manifest_still_reaches_consumers() {
        let root = Path::new("/repo");
        let mut workspace = consumer_workspace(root, &[("bin", "src/main.rs")]);
        let mut client = fixture_package(root, "client", &["smoke"]);
        client.dependencies.push(Dependency {
            name: "consumer".into(),
            path: Some(root.join("crates/consumer")),
        });
        workspace.packages.push(client);
        let selected = check_manifest(
            root,
            &workspace,
            "crates/mdkg-format/Cargo.toml",
            "mdkg-format",
            &["--bins"],
        );
        assert_eq!(
            selected.test_packages(),
            ["client", "consumer", "mdkg-format"]
                .map(String::from)
                .into()
        );
        assert!(selected.test_filter().is_none());
    }

    #[test]
    fn mixed_and_proc_macro_manifests_expand_only_tests() {
        let root = Path::new("/repo");
        let mixed = consumer_workspace(root, &[("bin", "src/main.rs"), ("lib", "src/lib.rs")]);
        let macros = consumer_workspace(root, &[("proc-macro", "macros.rs")]);
        for (workspace, targets) in [(&mixed, &["--lib", "--bins"][..]), (&macros, &["--lib"])] {
            let selected = check_manifest(
                root,
                workspace,
                "crates/mdkg-format/Cargo.toml",
                "mdkg-format",
                targets,
            );
            assert_eq!(
                selected.test_packages(),
                ["consumer", "mdkg-format"].map(String::from).into()
            );
        }
    }

    #[test]
    fn library_inputs_outside_src_reach_consumers() {
        let root = Path::new("/repo");
        for (kind, source, input) in [
            ("lib", "src/lib.rs", "build.rs"),
            ("proc-macro", "macros.rs", "macros.rs"),
            ("proc-macro", "macros.rs", "fixtures/tokens.txt"),
            ("lib", "custom/lib.rs", "custom/data/schema.json"),
        ] {
            let workspace = consumer_workspace(root, &[(kind, source)]);
            let paths = [PathBuf::from("crates/mdkg-format").join(input)].into();
            let selected = select(root, &paths, &workspace).unwrap();
            assert_eq!(
                selected.test_packages(),
                ["consumer", "mdkg-format"].map(String::from).into(),
                "{input}"
            );
            assert_eq!(selected.touched, ["mdkg-format".to_owned()].into());
            assert!(selected.pure_packages.is_empty() && selected.pure_sources.is_empty());
        }
    }

    #[test]
    fn fixture_manifests_stay_with_the_owner() {
        let root = Path::new("/repo");
        let workspace =
            consumer_workspace(root, &[("proc-macro", "macros.rs"), ("test", "qa/main.rs")]);
        for path in [
            "crates/mdkg-format/tests/fixtures/ws/Cargo.toml",
            "crates/mdkg-format/fixtures/project/Cargo.toml",
            "crates/mdkg-format/qa/project/Cargo.toml",
        ] {
            let selected = check_manifest(root, &workspace, path, "mdkg-format", &["--lib"]);
            assert_eq!(selected.test_packages(), selected.touched, "{path}");
        }
        let paths = ["crates/mdkg-format/qa/main.rs".into()].into();
        let test = select(root, &paths, &workspace).unwrap();
        assert_eq!(test.test_packages(), ["mdkg-format".to_owned()].into());
        assert_eq!(
            test.target_flags(),
            ["--test=mdkg-format".to_owned()].into()
        );
    }

    fn fixture_package(root: &Path, package: &str, tests: &[&str]) -> Package {
        let dir = root.join("crates").join(package);
        Package {
            name: package.into(),
            manifest_path: dir.join("Cargo.toml"),
            targets: tests
                .iter()
                .map(|name| Target {
                    name: (*name).into(),
                    kind: vec!["test".into()],
                    src_path: dir.join("tests").join(format!("{name}.rs")),
                })
                .collect(),
            dependencies: vec![],
        }
    }

    #[test]
    fn api_mutation_diff_only_contains_guard_sources() {
        let root = Path::new("/repo");
        let workspace = Workspace {
            packages: vec![fixture_package(root, "mdkg-api", &[])],
        };
        let pure = [
            "crates/mdkg-api/src/guard.rs",
            "crates/mdkg-api/src/guard/hygiene.rs",
        ]
        .map(PathBuf::from);
        let other = [
            "crates/mdkg-api/src/guard/tests.rs",
            "crates/mdkg-api/src/guard/tests/x.rs",
            "crates/mdkg-api/src/pack.rs",
        ]
        .map(PathBuf::from);
        for path in &other {
            let s = select(root, &[path.clone()].into(), &workspace).unwrap();
            assert!(
                s.pure_packages.is_empty() && s.pure_sources.is_empty(),
                "{path:?}"
            );
        }
        let mixed = pure.iter().cloned().chain(other).collect();
        let s = select(root, &mixed, &workspace).unwrap();
        assert_eq!(s.pure_packages, ["mdkg-api".to_owned()].into());
        assert_eq!(BTreeSet::from_iter(s.pure_sources), pure.into());
    }

    #[test]
    fn non_package_edits_follow_all_matching_rules_and_keep_targets_qualified() {
        let tmp = PrivateTmp::in_temp_dir().unwrap();
        let root = &tmp.path;
        fs::create_dir(root.join(".mdkg")).unwrap();
        fs::write(root.join(".mdkg/config.json"), r#"{
            "affected": {"global": ["tools/**"], "rules": [
                {"paths": ["conformance/**"], "select": {"rust_targets": [{"package":"mdkg","test":"conformance"}]}},
                {"paths": [".config/nextest.toml"], "select": {"rust_targets": [{"package":"mdkg-xtask","test":"nextest_grace"}]}},
                {"paths": [".config/**"], "select": {"rust_targets": [{"package":"mdkg-xtask","test":"repo"}]}},
                {"paths": [".mdkg/work/**"], "select": "none"},
                {"paths": ["full"], "select": "all"},
                {"paths": ["docs/**"], "select": {"rust": ["mdkg"]}}
            ]}
        }"#).unwrap();
        let workspace = Workspace {
            packages: vec![
                fixture_package(root, "mdkg", &["conformance", "repo"]),
                fixture_package(root, "mdkg-xtask", &["nextest_grace", "repo"]),
                fixture_package(root, "other", &[]),
            ],
        };
        let plan = |paths: &[&str]| {
            select(root, &paths.iter().map(PathBuf::from).collect(), &workspace).unwrap()
        };
        let template = "conformance/base/.mdkg/templates/default/task.md";
        let nextest = ".config/nextest.toml";
        let none = ".mdkg/work/task-local.md";

        assert_eq!(
            plan(&[template]).test_packages(),
            ["mdkg".to_owned()].into()
        );
        assert_eq!(
            plan(&[template]).target_flags(),
            ["--test=conformance".to_owned()].into()
        );
        assert_eq!(
            plan(&[nextest]).test_packages(),
            ["mdkg-xtask".to_owned()].into()
        );
        assert_eq!(
            plan(&[nextest]).target_flags(),
            ["--test=nextest_grace", "--test=repo"]
                .map(String::from)
                .into()
        );
        let mixed = plan(&[template, nextest, none]);
        assert_eq!(
            mixed.test_filter().as_deref(),
            Some(
                "binary_id(=mdkg::conformance) or binary_id(=mdkg-xtask::nextest_grace) or binary_id(=mdkg-xtask::repo)"
            )
        );
        let mixed = plan(&["docs/readme.md", nextest]);
        assert!(mixed.target_flags().is_empty());
        assert_eq!(
            mixed.test_filter().as_deref(),
            Some(
                "package(=mdkg) or binary_id(=mdkg-xtask::nextest_grace) or binary_id(=mdkg-xtask::repo)"
            )
        );

        let skipped = plan(&[none]);
        assert!(skipped.tests.is_empty() && skipped.touched.is_empty());
        for path in [
            "unmapped.txt",
            "tools/local",
            "full",
            "Cargo.toml",
            "crates/removed/Cargo.toml",
        ] {
            let full = plan(&[template, none, path, "crates/mdkg/tests/repo.rs"]);
            assert_eq!(
                full.test_packages(),
                ["mdkg", "mdkg-xtask", "other"].map(String::from).into(),
                "{path}"
            );
            assert!(
                full.test_filter().is_none() && full.target_flags().is_empty(),
                "{path}"
            );
        }
    }

    #[test]
    fn unmatched_manifests_bypass_enclosing_packages() {
        let tmp = PrivateTmp::in_temp_dir().unwrap();
        let root = &tmp.path;
        fs::create_dir(root.join(".mdkg")).unwrap();
        fs::write(root.join(".mdkg/config.json"), "{}").unwrap();
        let mut top = fixture_package(root, "top", &[]);
        top.manifest_path = root.join("Cargo.toml");
        let workspace = Workspace {
            packages: vec![top, fixture_package(root, "member", &["smoke"])],
        };
        let plan = |path: &str| select(root, &[PathBuf::from(path)].into(), &workspace).unwrap();
        for path in [
            "Cargo.toml",
            "crates/removed/Cargo.toml",
            "crates/member/nested/Cargo.toml",
        ] {
            let full = plan(path);
            assert_eq!(
                full.test_packages(),
                ["member", "top"].map(String::from).into(),
                "{path}"
            );
            assert!(full.test_filter().is_none(), "{path}");
        }
        assert_eq!(
            plan("crates/member/Cargo.toml").test_packages(),
            ["member".to_owned()].into()
        );
    }

    #[test]
    fn clean_committed_staged_unstaged_and_untracked_paths() {
        let tmp = PrivateTmp::in_temp_dir().unwrap();
        crate::test_git::init(&tmp.path, "main");
        let command = || {
            let mut git = check::command("git");
            git.current_dir(&tmp.path);
            git
        };
        let git = |args: &[&str]| check::capture(command().args(args)).unwrap();
        fs::write(tmp.path.join("tracked.rs"), "").unwrap();
        git(&["add", "tracked.rs"]);
        crate::test_git::commit(&tmp.path, &["-m", "base"]);
        git(&["checkout", "-b", "feature"]);
        fs::write(tmp.path.join("committed.rs"), "committed").unwrap();
        git(&["add", "committed.rs"]);
        crate::test_git::commit(&tmp.path, &["-m", "feature"]);
        assert_eq!(
            changes(&command, None).unwrap().paths,
            [PathBuf::from("committed.rs")].into()
        );
        fs::write(tmp.path.join("staged.rs"), "staged").unwrap();
        git(&["add", "staged.rs"]);
        fs::write(tmp.path.join("tracked.rs"), "unstaged").unwrap();
        fs::write(tmp.path.join("untracked file.rs"), "new").unwrap();
        let dirty = changes(&command, None).unwrap();
        let mut expected: BTreeSet<_> = ["tracked.rs", "staged.rs", "untracked file.rs"]
            .map(PathBuf::from)
            .into();
        assert_eq!(dirty.paths, expected);
        assert_eq!(dirty.untracked, [PathBuf::from("untracked file.rs")].into());
        expected.insert("committed.rs".into());
        assert_eq!(changes(&command, Some("main")).unwrap().paths, expected);
    }
}
