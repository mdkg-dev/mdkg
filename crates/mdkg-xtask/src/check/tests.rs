use mdkg_api::guard::ClippyScope;

use super::architecture::product_clippy_rustc_args;
use super::*;
use crate::env::LinkedTmp;

#[test]
fn the_built_mdkg_scan_uses_the_runs_probe_bound() {
    let json = concat!(
        r#"{"reason":"compiler-artifact","target":{"name":"mdkg","kind":["lib"]},"executable":null}"#,
        "\n",
        r#"{"reason":"compiler-artifact","target":{"name":"mdkg","kind":["bin"]},"executable":"/t/x86/debug/mdkg"}"#,
        "\n",
        r#"{"reason":"build-finished","success":true}"#,
        "\n",
    );
    let fixture = env::PrivateTmp::in_temp_dir().unwrap();
    let mut ctx = Ctx::for_test_checkout(&fixture.path).unwrap();
    ctx.probe_timeout = Duration::from_secs(2);
    let mut scanned = None;
    scan_built_mdkg(
        &ctx,
        |cargo| {
            assert_eq!(cargo.get_program(), "cargo");
            assert!(cargo.get_args().any(|arg| arg == "--message-format=json"));
            Ok(json.as_bytes().to_vec())
        },
        |bin, path, timeout| {
            assert_eq!(path, ctx.path);
            scanned = Some((bin.to_path_buf(), timeout));
            Ok(())
        },
    )
    .expect("scan built mdkg");
    assert_eq!(
        scanned,
        Some((PathBuf::from("/t/x86/debug/mdkg"), Duration::from_secs(2)))
    );
    assert_eq!(export::built_executable(json.as_bytes(), "other"), None);
}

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
    let ctx = Ctx::for_test_checkout(root).unwrap();
    let source = root.join("src/main.rs");
    fs::write(&source, "fn main() {}\n").unwrap();
    ctx.run(&["generate-lockfile", "--offline"]).unwrap();
    let mut metadata: ProductMetadata = serde_json::from_slice(&metadata(&ctx).unwrap()).unwrap();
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
        None,
    );
    assert_eq!(result.unwrap_err().code(), 75);
    assert_eq!(
        Failure::acquisition(Path::new("fixture.lock"), LockError::Reentrant).code(),
        1
    );
    // Regression: a failed test (including a child exit of 75) stays a failed group.
    assert!(!run_group(&[step], |_, guard| guard.is_none(), || Ok(()), None).unwrap());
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
        None,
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
        None,
    )
    .unwrap();
    assert!(!passed);
}

#[test]
fn a_locked_check_runs_even_when_no_test_build_passes() {
    use std::cell::Cell;

    struct Held<'a>(&'a Cell<bool>);
    impl Drop for Held<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }

    let held = Cell::new(false);
    let ran = Cell::new(false);
    let step = Step::built(Some(vec!["build".into()]), vec!["test".into()]);
    let passed = run_group(
        &[step],
        |_, guard| {
            assert!(guard.is_none());
            false
        },
        || {
            held.set(true);
            Ok(Held(&held))
        },
        Some(&|guard: &Held<'_>| {
            assert!(guard.0.get());
            ran.set(true);
            Ok(())
        }),
    )
    .expect("group");
    assert!(!passed);
    assert!(ran.get());
    assert!(!held.get());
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
