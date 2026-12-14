use super::*;

/// R6 and R5: the child sees exactly releasing.md's variables, resolved
/// before clearing, in the export it committed, with a fresh HOME holding
/// CI's identity and a Cargo home linking only the download caches; the
/// caller's settings reach nothing, and the fresh homes go afterwards.
pub(super) fn a_one_file_export_runs_with_exactly_the_listed_environment(world: &World) {
    let out = world.run();
    assert_eq!(code(&out), Some(0), "{}", shown(&out));
    let child = world.child().expect("the child ran");
    let names: Vec<&str> = child
        .keys()
        .filter(|k| !k.starts_with('@'))
        .map(String::as_str)
        .collect();
    assert_eq!(
        names,
        [
            "CARGO_BUILD_JOBS",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "CI",
            "FIRST_LAUNCH_DIR",
            "FIRST_LAUNCH_WAIT",
            "GIT_CONFIG_NOSYSTEM",
            "HOME",
            "LANG",
            "MDKG_MACHINE_PROFILE",
            "MDKG_NODE24",
            "MDKG_TS_CLI",
            "NEXTEST_TEST_THREADS",
            "PATH",
            "RUSTUP_HOME",
        ],
        "{child:?}"
    );
    let seed = Path::new(&child["HOME"]).parent().unwrap().to_owned();
    assert_eq!(
        seed.parent().unwrap(),
        std::fs::canonicalize("/tmp").unwrap()
    );
    let name = seed.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("mci."), "{seed:?}");
    let dir = world.dir.display().to_string();
    let expect = [
        (
            "@args",
            "run --quiet --locked -p mdkg-xtask -- check".to_owned(),
        ),
        ("@cwd", dir.clone()),
        ("@git", "true".to_owned()),
        // Only the download caches; no config, credentials or programs.
        ("@cargo", "git registry".to_owned()),
        (
            "@gitconfig",
            format!(
                "{:?}",
                "[user]\n\tname = mdkg CI\n\temail = ci@mdkg.invalid\n\tuseConfigOnly = true\n[init]\n\tdefaultBranch = main\n"
            ),
        ),
        ("CARGO_HOME", seed.join("cargo").display().to_string()),
        ("CARGO_TARGET_DIR", format!("{dir}/target")),
        ("CI", "true".to_owned()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
        ("MDKG_NODE24", world.oracle.0.display().to_string()),
        ("MDKG_TS_CLI", world.oracle.1.display().to_string()),
        ("MDKG_MACHINE_PROFILE", world.profile.display().to_string()),
        ("RUSTUP_HOME", "/opt/rustup".to_owned()),
        ("CARGO_BUILD_JOBS", "2".to_owned()),
        ("NEXTEST_TEST_THREADS", "3".to_owned()),
        ("LANG", "C".to_owned()),
        (
            "FIRST_LAUNCH_DIR",
            world.home.join("fl").display().to_string(),
        ),
        ("FIRST_LAUNCH_WAIT", "5".to_owned()),
    ];
    for (name, value) in expect {
        assert_eq!(child[name], value, "{name}");
    }
    assert!(
        child["PATH"].starts_with(&world.bin.display().to_string()),
        "{}",
        child["PATH"]
    );
    assert!(child.values().all(|v| !v.contains("poison")), "{child:?}");
    assert!(!seed.exists(), "the fresh homes are removed");
}

/// R3 through the entry point: a refusal returns its exit code, starts no
/// child and leaves no `.git`.
pub(super) fn refusals_start_no_child(world: &World) {
    // The first launch of a new program can be slow (XProtect): warm up.
    let _ = Command::new(XTASK).arg("--help").output();
    type Setup = fn(&World);
    let cases: [(&str, i32, Setup); 3] = [
        ("no receipt", 10, |w| {
            std::fs::remove_file(&w.receipt).unwrap()
        }),
        ("a link in the export", 14, |w| {
            w.receipt_for(&w.head);
            std::os::unix::fs::symlink("README.md", w.dir.join("link")).unwrap();
        }),
        ("one changed byte", 15, |w| {
            std::fs::remove_file(w.dir.join("link")).unwrap();
            write(&w.dir.join("README.md"), b"hellp\n");
        }),
    ];
    for (case, want, setup) in cases {
        setup(world);
        let out = world.run();
        assert_eq!(code(&out), Some(want), "{case}: {}", shown(&out));
        assert!(world.child().is_none(), "{case}: the child ran");
        assert!(!world.dir.join(".git").exists(), "{case}: .git left");
    }
    let out = world
        .command(&["--receipt".as_ref(), world.receipt.as_os_str()])
        .output()
        .unwrap();
    assert_eq!(code(&out), Some(2), "--receipt alone: {}", shown(&out));
}

/// The child's 0, 1, 3 and 75 are passed on; cargo's 101 and any other
/// code give 1; a signal N gives 128 + N.
pub(super) fn the_child_exit_is_passed_on(world: &World) {
    for (mode, want) in [
        ("exit 1", 1),
        ("exit 3", 3),
        ("exit 75", 75),
        ("exit 101", 1),
        ("exit 7", 1),
        ("kill", 128 + 9),
        ("exit 0", 0),
    ] {
        world.reset();
        world.mode(mode);
        let out = world.run();
        assert_eq!(code(&out), Some(want), "{mode}: {}", shown(&out));
        assert!(world.child().is_some(), "{mode}: no child");
        // The run's .git stays, pass or fail.
        assert!(world.dir.join(".git/HEAD").is_file(), "{mode}");
    }
}

/// R7: the outer never holds the machine test lock. The child takes it at
/// once, a second taker waits while the child holds it, and gets it once
/// the child lets go.
pub(super) fn the_inner_check_is_the_only_lock_holder(world: &World) {
    world.mode("lock");
    let mut outer = world.ci_env().stdout(Stdio::null()).spawn().unwrap();
    let locked = world.dir.join(".fake-locked");
    assert!(
        wait_for(&locked, Duration::from_secs(20)),
        "the child never locked"
    );
    std::thread::sleep(Duration::from_millis(50));
    let said = std::fs::read_to_string(&locked).unwrap();
    assert_eq!(
        said,
        world.lock.display().to_string(),
        "the child's lock: {said}"
    );
    let spec = mdkg_api::host::LockSpec {
        path: world.lock.clone(),
        wait: Duration::from_millis(300),
        // The fixture profile names no `test_lock_slots`: one slot.
        slots: 1,
        required: false,
        configured_path: true,
        configured_wait: true,
        configured_slots: false,
    };
    let second = mdkg_api::host::take_machine_test_lock(&spec, "second", "", None);
    assert!(
        matches!(second, Err(mdkg_api::host::LockError::TimedOut)),
        "{second:?}"
    );
    std::fs::write(world.bin.join("release"), b"").unwrap();
    let status = outer.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    let after = mdkg_api::host::take_machine_test_lock(&spec, "second", "", None);
    assert!(after.is_ok(), "{after:?}");
}

/// A group kill reaches the child: it shares the outer's process group.
pub(super) fn a_killed_group_leaves_no_child(world: &World) {
    world.mode("hang");
    let mut outer = world
        .ci_env()
        .process_group(0)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid_file = world.dir.join(".fake-pid");
    // The freshly copied fake cargo can need a first-exec assessment on macOS.
    assert!(
        wait_for(&pid_file, Duration::from_secs(60)),
        "the child never started"
    );
    std::thread::sleep(Duration::from_millis(50));
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let group = rustix::process::Pid::from_raw(i32::try_from(outer.id()).unwrap()).unwrap();
    rustix::process::kill_process_group(group, rustix::process::Signal::KILL).unwrap();
    let _ = outer.wait();
    let child = rustix::process::Pid::from_raw(pid).unwrap();
    let started = Instant::now();
    while rustix::process::test_kill_process(child).is_ok() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the child outlived its group"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Two runs on one export: one claims `.git` and runs, the other is
/// refused (14) and leaves the first's `.git` alone.
pub(super) fn two_runs_on_one_export(world: &World) {
    world.mode("sleep");
    let first = world.ci_env().stdout(Stdio::null()).spawn().unwrap();
    let second = world.ci_env().stdout(Stdio::null()).spawn().unwrap();
    let mut codes = [
        first.wait_with_output().unwrap().status.code(),
        second.wait_with_output().unwrap().status.code(),
    ];
    codes.sort_unstable();
    assert_eq!(codes, [Some(0), Some(14)]);
    assert!(world.dir.join(".git/HEAD").is_file());
}
