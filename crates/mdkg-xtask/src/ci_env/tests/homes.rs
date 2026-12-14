use super::*;

#[test]
fn budgets_and_ci_settings() {
    let mut world = World::new();
    let profile = std::fs::read_to_string(&world.profile).unwrap();
    let with = |extra: &str| profile.replacen('{', &format!("{{{extra}, "), 1);
    world.set_profile(&with(r#""ci_env_max_entries": 2"#));
    world.refused(exit::BUDGET, "the entry budget");
    world.set_profile(&with(r#""ci_env_max_bytes": 3"#));
    world.refused(exit::BUDGET, "the byte budget");
    world.set_profile(&with(r#""ci_env_max_bytes": 0"#));
    world.refused(exit::NOT_CI, "an invalid budget");

    // A lock under ~/ moves under the child's HOME.
    let lock = world.base().join("tests.lock");
    world.set_profile(&profile.replacen(&format!("\"{}\"", lock.display()), "\"~/tests.lock\"", 1));
    let message = world.refused(exit::NOT_CI, "a ~/ lock");
    assert!(message.contains("absolute path"), "{message}");
    world.set_profile(&profile.replace("oracle_node", "elsewhere"));
    world.refused(exit::NOT_CI, "no oracle");
    world.set_profile(&profile);
    world.vars.insert("RUSTUP_HOME".into(), "relative".into());
    world.refused(exit::NOT_CI, "a relative RUSTUP_HOME");
    world
        .vars
        .insert("RUSTUP_HOME".into(), "/opt/rustup".into());
    std::fs::remove_file(&lock).unwrap();
    world.refused(exit::NOT_CI, "a configured lock that doesn't exist");
    // The kernel's taker refuses all but one regular file, after a build.
    std::fs::create_dir(&lock).unwrap();
    world.refused(exit::NOT_CI, "a configured lock that's a folder");
    std::fs::remove_dir(&lock).unwrap();
    let other = world.base().join("other.lock");
    std::fs::write(&other, b"").unwrap();
    std::os::unix::fs::symlink(&other, &lock).unwrap();
    world.refused(exit::NOT_CI, "a configured lock that's a link");
    std::fs::remove_file(&lock).unwrap();
    std::fs::hard_link(&other, &lock).unwrap();
    world.refused(exit::NOT_CI, "a configured lock with two names");
    std::fs::remove_file(&lock).unwrap();
    std::fs::remove_file(&other).unwrap();
    std::fs::write(&lock, b"").unwrap();
    let meta = std::fs::metadata(&lock).unwrap();
    let held = format!("{}:{}", meta.dev(), meta.ino());
    world.vars.insert("MDKG_TEST_LOCK_HELD".into(), held.into());
    world.refused(exit::NOT_CI, "under the machine test lock");
    world.vars.remove("MDKG_TEST_LOCK_HELD");

    // cargo comes from the PATH, outside the export, or not at all.
    world.vars.insert("PATH".into(), "".into());
    world.refused(exit::NOT_CI, "an empty PATH");
    world
        .vars
        .insert("PATH".into(), world.dir.join("src").into_os_string());
    world.refused(exit::NOT_CI, "a PATH only inside the export");
    let bin = world.base().join("bin");
    std::fs::remove_file(bin.join("cargo")).unwrap();
    world
        .vars
        .insert("PATH".into(), bin.clone().into_os_string());
    let message = world.refused(exit::NOT_CI, "no cargo on the PATH");
    assert!(message.contains("cargo"), "{message}");
    write(&world.dir.join("cargo"), b"");
    std::fs::set_permissions(
        world.dir.join("cargo"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink(world.dir.join("cargo"), bin.join("cargo")).unwrap();
    world.receipt_for(&world.head);
    let message = world.refused(exit::NOT_CI, "a cargo that resolves into the export");
    assert!(message.contains("into the export"), "{message}");
    std::fs::remove_file(bin.join("cargo")).unwrap();
    std::fs::remove_file(world.dir.join("cargo")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/false", bin.join("cargo")).unwrap();
    world.receipt_for(&world.head);
    world.reached_the_child();
    std::fs::remove_dir_all(world.dir.join(".git")).unwrap();

    // A <dir> over 64 bytes.
    let long = world.base().join("a".repeat(MAX_DIR_BYTES));
    std::fs::rename(&world.dir, &long).unwrap();
    world.dir = long;
    world.refused(exit::NOT_CI, "a long <dir>");
    world.no_git("settings");
}

/// The child gets exactly the listed environment names, whatever the
/// caller's environment holds (the child's own record is
/// `tests/ci_env.rs`'s golden).
#[test]
fn the_child_environment_is_exactly_the_listed_variables() {
    let mut world = World::new();
    for (name, value) in [
        ("RUSTFLAGS", "-C poison"),
        ("RUSTC_WRAPPER", "/poison"),
        ("GIT_DIR", "/poison"),
        ("CARGO_REGISTRIES_POISON_TOKEN", "poison"),
        ("LANG", "C"),
        ("CARGO_BUILD_JOBS", "2"),
        ("FIRST_LAUNCH_WAIT", "5"),
    ] {
        world.vars.insert(name.into(), value.into());
    }
    let env = |name: &str| world.vars.get(name).cloned();
    let flags = Flags::default();
    let args = Args {
        dir: &world.dir,
        receipt: None,
        flags: &flags,
    };
    let plan = Plan::resolve(&args, &env).unwrap();
    let names: Vec<&str> = plan.env.keys().map(|k| k.to_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "CARGO_BUILD_JOBS",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "CI",
            "FIRST_LAUNCH_WAIT",
            "GIT_CONFIG_NOSYSTEM",
            "HOME",
            "LANG",
            "MDKG_MACHINE_PROFILE",
            "MDKG_NODE24",
            "MDKG_TS_CLI",
            "PATH",
            "RUSTUP_HOME",
        ]
    );
    assert!(
        plan.env
            .values()
            .all(|v| !v.to_string_lossy().contains("poison"))
    );
    assert_eq!(
        plan.env[OsStr::new("CARGO_TARGET_DIR")],
        world.dir.join("target")
    );
    assert_eq!(
        plan.seed.parent().unwrap(),
        std::fs::canonicalize("/tmp").unwrap()
    );
    assert_eq!(plan.env[OsStr::new("HOME")], plan.seed.join("home"));
}

#[test]
fn unresolved_temp_directory_is_a_preflight_failure() {
    let world = World::new();
    let tmp = world.base().join("tmp");
    std::os::unix::fs::symlink("missing", &tmp).unwrap();
    let args = Args {
        dir: &world.dir,
        receipt: None,
        flags: &Flags::default(),
    };
    let result = Plan::resolve_in(&args, &|name| world.vars.get(name).cloned(), &tmp);
    let Err(Failure::Exit(exit::NOT_CI, message)) = result else {
        panic!("{result:?}");
    };
    assert!(
        message.contains(&format!("resolving {}", tmp.display())),
        "{message}"
    );
}

#[test]
fn planned_homes_have_no_symlink_components() {
    let world = World::new();
    // Model macOS's /tmp even on hosts where /tmp is a real directory.
    let tmp = world.base().join("tmp");
    let physical = world.base().join("physical");
    std::fs::create_dir(&physical).unwrap();
    std::os::unix::fs::symlink(&physical, &tmp).unwrap();
    let args = Args {
        dir: &world.dir,
        receipt: None,
        flags: &Flags::default(),
    };
    let plan = Plan::resolve_in(&args, &|name| world.vars.get(name).cloned(), &tmp).unwrap();
    let _seed = Seed::new(&plan.seed, None).unwrap();
    for name in ["HOME", "CARGO_HOME"] {
        let path = Path::new(&plan.env[OsStr::new(name)]);
        for ancestor in path.ancestors() {
            let metadata = std::fs::symlink_metadata(ancestor).unwrap();
            assert!(
                metadata.is_dir(),
                "{name} must be a directory without links at {ancestor:?}"
            );
        }
        assert!(path.starts_with(&physical), "{name}: {path:?}");
    }
}

/// `user.useConfigOnly` reaches the child through the fresh HOME's
/// `.gitconfig`, never through the command scope (`GIT_CONFIG_COUNT`),
/// which the launcher refuses to run under.
#[test]
fn use_config_only_is_in_the_fresh_home_not_the_environment() {
    let world = World::new();
    let env = |name: &str| world.vars.get(name).cloned();
    let flags = Flags::default();
    let args = Args {
        dir: &world.dir,
        receipt: None,
        flags: &flags,
    };
    let plan = Plan::resolve(&args, &env).unwrap();
    let scoped: Vec<&OsStr> = plan
        .env
        .keys()
        .map(OsString::as_os_str)
        .filter(|k| {
            k.to_str()
                .is_none_or(|k| k.starts_with("GIT_CONFIG") && k != "GIT_CONFIG_NOSYSTEM")
        })
        .collect();
    assert!(scoped.is_empty(), "{scoped:?}");
    assert_eq!(plan.env[OsStr::new("GIT_CONFIG_NOSYSTEM")], "1");
    let seed = Seed::new(&plan.seed, None).unwrap();
    let config = std::fs::read_to_string(seed.base.join("home/.gitconfig")).unwrap();
    let user: Vec<&str> = config
        .split('[')
        .find_map(|section| section.strip_prefix("user]"))
        .expect("a [user] section")
        .lines()
        .map(str::trim)
        .collect();
    assert!(user.contains(&"useConfigOnly = true"), "{config}");
    let base = seed.base.clone();
    drop(seed);
    assert!(!base.exists());
}
