use std::ffi::OsStr;
use std::path::Path;

use mdkg_api::guard::ClippyScope;

use super::architecture::{guard_report, print_guard};
use super::export::check_public_export;
use super::{
    Ctx, Failure, GitEnv, PRODUCT_TARGETS, ProductMetadata, Result, Step, metadata, plan_for_check,
    product_clippy, require_tools, step, var, var_os, verify_clean,
};
use crate::affected::{Plan, Report};
use crate::env::{self, GitSeed, LinkedTmp};
use crate::machine::{Flags, Machine};
use crate::release_gate::{DEFAULT_PROBE_TIMEOUT_SECS, ProbeTimeoutSecs};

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
#[derive(Debug)]
pub struct CheckOptions {
    pub affected: Option<String>,
    pub main: Option<String>,
    pub flags: Flags,
    pub probe_timeout_secs: ProbeTimeoutSecs,
}

impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            affected: None,
            main: None,
            flags: Flags::default(),
            probe_timeout_secs: DEFAULT_PROBE_TIMEOUT_SECS,
        }
    }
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
    ctx.probe_timeout = options.probe_timeout_secs.duration();
    let affected = match &options.affected {
        Some(base) => Some(plan_for_check(root, base, options.main.as_deref())?),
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
    let private_rules = check_public_export(&ctx)?;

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
    ctx.test_group(
        "xtask check",
        &[Step::built(Some(build), selftest)],
        &[],
        None,
    )?;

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
    ctx.test_group("xtask check", &steps, &extra, private_rules.as_ref())?;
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
pub(super) fn full_tests(affected: bool, threads: Option<&str>) -> Vec<Step> {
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
    ctx.test_group("xtask test", &[focused_step(args, threads)], &[], None)
}

/// `xtask test`'s build keeps nextest's arguments except run-only controls.
/// The run keeps the caller's arguments, with machine threads as a fallback
/// before the test programs' `--` separator.
pub(super) fn focused_step(args: &[String], threads: Option<&str>) -> Step {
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
