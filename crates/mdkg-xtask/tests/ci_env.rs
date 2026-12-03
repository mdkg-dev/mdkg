//! `xtask check --ci-env` through its real entry point, the built xtask,
//! with a fake child (xcheck.md §6.6). The refusals one by one are the
//! library's unit tests (`ci_env/tests.rs`); these are what only a real
//! process shows: the child's whole environment, its exit codes passed on,
//! the machine test lock held by the child alone, a group kill, and two
//! runs on one export.
//!
//! This test has its own main (no libtest). A copy of it named `cargo`,
//! first on the caller's PATH, is the fake child: it records its
//! arguments, working folder and environment in `.fake-child` in its
//! working folder (the export), then acts as the `mode` file beside it
//! says: `git-config` (probe a full check's Git environment),
//! `exit <n>`, `kill` (SIGKILL itself), `lock` (take the machine test
//! lock, say so in `.fake-locked`, and hold it until a `release` file
//! appears beside it), `hang` (write its pid to `.fake-pid` and sleep) or
//! `sleep` (one second, then exit 0).

#![allow(
    clippy::unwrap_used,
    reason = "test code with its own main: clippy's allow-unwrap-in-tests sees no #[test] here"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::AsFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use mdkg_api::export_receipt::{self, Limits, Receipt};

const XTASK: &str = env!("CARGO_BIN_EXE_mdkg-xtask");

type Case = fn();

const CASES: &[(&str, Case)] = &[
    (
        "full_check_git_children_use_the_seeded_identity",
        full_check_git_children_use_the_seeded_identity,
    ),
    (
        "a_one_file_export_runs_with_exactly_the_listed_environment",
        || a_one_file_export_runs_with_exactly_the_listed_environment(&World::new()),
    ),
    ("refusals_start_no_child", || {
        refusals_start_no_child(&World::new())
    }),
    ("the_child_exit_is_passed_on", || {
        the_child_exit_is_passed_on(&World::new())
    }),
    ("the_inner_check_is_the_only_lock_holder", || {
        the_inner_check_is_the_only_lock_holder(&World::new())
    }),
    ("a_killed_group_leaves_no_child", || {
        a_killed_group_leaves_no_child(&World::new())
    }),
    ("two_runs_on_one_export", || {
        two_runs_on_one_export(&World::new())
    }),
];

fn main() -> ExitCode {
    let me = std::env::args_os().next().unwrap_or_default();
    if Path::new(&me).file_name() == Some("cargo".as_ref()) {
        return fake();
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|a| a == name);
    if flag("--list") {
        if !flag("--ignored") {
            for (name, _) in CASES {
                println!("{name}: test");
            }
        }
        return ExitCode::SUCCESS;
    }
    if flag("--ignored") {
        return ExitCode::SUCCESS;
    }
    let exact = flag("--exact");
    let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let chosen = CASES.iter().filter(|(name, _)| {
        filters.is_empty()
            || filters.iter().any(|f| {
                if exact {
                    name == f
                } else {
                    name.contains(f.as_str())
                }
            })
    });
    let (mut ran, mut failed) = (0, 0);
    for (name, case) in chosen {
        ran += 1;
        let started = Instant::now();
        let result = std::panic::catch_unwind(case);
        let took = started.elapsed().as_secs_f32();
        if result.is_ok() {
            println!("test {name} ... ok ({took:.1}s)");
        } else {
            failed += 1;
            println!("test {name} ... FAILED ({took:.1}s)");
        }
    }
    println!("ci-env cases: {} passed, {failed} failed", ran - failed);
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(101)
    }
}

/// The fake child: see the module's docs.
fn fake() -> ExitCode {
    let here = std::env::current_dir().unwrap();
    let bin = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let mode = std::fs::read_to_string(bin.join("mode")).unwrap_or_else(|_| "exit 0".into());
    let mode = mode.trim();
    if mode == "git-config" {
        let output = Command::new("git")
            .args(["config", "--local", "mdkg.graph.ref", "fixture"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let global = std::env::var("GIT_CONFIG_GLOBAL").unwrap();
        let system = std::env::var("GIT_CONFIG_NOSYSTEM").unwrap();
        let mut record = format!("{global}\n{system}\n");
        for args in [
            ["var", "GIT_AUTHOR_IDENT"],
            ["var", "GIT_COMMITTER_IDENT"],
            ["config", "init.defaultBranch"],
        ] {
            let output = Command::new("git").args(args).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            record.push_str(&String::from_utf8(output.stdout).unwrap());
        }
        std::fs::write(here.join(".fake-git-config"), record).unwrap();
        // Stop at the first gate, before any of the full check's builds.
        return ExitCode::from(1);
    }
    let mut record = String::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    record.push_str(&format!(
        "@args {}\n@cwd {}\n",
        args.join(" "),
        here.display()
    ));
    record.push_str(&format!("@git {}\n", here.join(".git/HEAD").is_file()));
    if let Some(cargo) = std::env::var_os("CARGO_HOME") {
        let mut listed: Vec<String> = std::fs::read_dir(&cargo)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        listed.sort();
        record.push_str(&format!("@cargo {}\n", listed.join(" ")));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let config =
            std::fs::read_to_string(Path::new(&home).join(".gitconfig")).unwrap_or_default();
        record.push_str(&format!("@gitconfig {config:?}\n"));
    }
    let vars: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (name, value) in &vars {
        record.push_str(&format!(
            "{}={}\n",
            name.to_string_lossy(),
            value.to_string_lossy()
        ));
    }
    std::fs::write(here.join(".fake-child"), record).unwrap();
    if let Some(code) = mode.strip_prefix("exit ") {
        return ExitCode::from(code.parse::<u8>().unwrap());
    }
    match mode {
        "kill" => {
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL)
                .unwrap();
            ExitCode::from(99)
        }
        "lock" => {
            let spec = mdkg_api::host::machine_test_lock(|name| std::env::var_os(name)).unwrap();
            match mdkg_api::host::take_machine_test_lock(&spec, "fake", "", None) {
                Ok(lock) => {
                    std::fs::write(here.join(".fake-locked"), spec.path.display().to_string())
                        .unwrap();
                    wait_for(&bin.join("release"), Duration::from_secs(30));
                    drop(lock);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    std::fs::write(here.join(".fake-locked"), format!("refused: {e}")).unwrap();
                    ExitCode::from(9)
                }
            }
        }
        "hang" => {
            std::fs::write(here.join(".fake-pid"), std::process::id().to_string()).unwrap();
            std::thread::sleep(Duration::from_secs(30));
            ExitCode::from(98)
        }
        "sleep" => {
            std::thread::sleep(Duration::from_secs(1));
            ExitCode::SUCCESS
        }
        other => panic!("fake child: unknown mode {other}"),
    }
}

fn full_check_git_children_use_the_seeded_identity() {
    let world = World::new_in(&std::env::temp_dir());
    let caller = world.home.join(".gitconfig");
    write(
        &caller,
        b"[user]\n\tname = Caller\n\temail = caller@example.invalid\n[init]\n\tdefaultBranch = caller\n",
    );
    let other = world.base.join("other");
    checkout(&other);
    let other_config = other.join(".git/config");
    let original = std::fs::read(&other_config).unwrap();
    world.mode("git-config");
    let result = world
        .command(&[])
        .env("TMPDIR", &world.base)
        .env("GIT_CONFIG_GLOBAL", &caller)
        .env("GIT_CONFIG_NOSYSTEM", "0")
        .env("GIT_DIR", other.join(".git"))
        .env("GIT_WORK_TREE", &other)
        .env("GIT_AUTHOR_NAME", "Caller")
        .env("GIT_COMMITTER_EMAIL", "caller@example.invalid")
        .output()
        .unwrap();
    assert_eq!(
        std::fs::read(other_config).unwrap(),
        original,
        "Git touched the caller's checkout"
    );
    assert!(
        std::fs::read_to_string(world.outer.join(".git/config"))
            .unwrap()
            .contains("ref = fixture")
    );
    let record = std::fs::read_to_string(world.outer.join(".fake-git-config"))
        .unwrap_or_else(|e| panic!("git child didn't record its config: {e}: {result:?}"));
    let mut lines = record.lines();
    let seeded = Path::new(lines.next().unwrap());
    assert!(
        seeded.starts_with(&world.base) && seeded != caller,
        "{record}"
    );
    assert_eq!(lines.next(), Some("1"), "{record}");
    for ident in lines.by_ref().take(2) {
        assert!(ident.starts_with("mdkg CI <ci@mdkg.invalid> "), "{record}");
    }
    assert_eq!(lines.next(), Some("main"), "{record}");
    assert!(!seeded.exists(), "seed leaked at {}", seeded.display());
}

/// Waits for `path` to exist, at most `limit`.
fn wait_for(path: &Path, limit: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// One case's world, under a short /tmp folder removed on drop: a
/// checkout committed in process, a one-file export with its receipt, a
/// machine profile, a HOME, a Cargo home and the fake child's folder.
struct World {
    base: PathBuf,
    outer: PathBuf,
    head: String,
    dir: PathBuf,
    receipt: PathBuf,
    bin: PathBuf,
    home: PathBuf,
    lock: PathBuf,
    oracle: (PathBuf, PathBuf),
    profile: PathBuf,
    cargo_home: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

impl World {
    fn new() -> World {
        Self::new_in(Path::new("/tmp"))
    }

    fn new_in(parent: &Path) -> World {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let base = parent.join(format!("xci.{:x}.{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let outer = base.join("o");
        let head = checkout(&outer);
        let dir = base.join("x");
        write(&dir.join("README.md"), b"hello\n");
        let bin = base.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), bin.join("cargo")).unwrap();
        std::fs::set_permissions(bin.join("cargo"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let home = base.join("h");
        std::fs::create_dir(&home).unwrap();
        let oracle = (base.join("node"), base.join("cli.js"));
        write(&oracle.0, b"");
        write(&oracle.1, b"");
        let cargo_home = base.join("cargo");
        for kept in ["registry/index", "git/db"] {
            std::fs::create_dir_all(cargo_home.join(kept)).unwrap();
        }
        write(
            &cargo_home.join("config.toml"),
            b"[build]\nrustc-wrapper = \"/poison\"\n",
        );
        write(&cargo_home.join("credentials.toml"), b"");
        write(&cargo_home.join("bin/cargo-poison"), b"");
        // The kernel lock never creates a configured lock file.
        write(&base.join("tests.lock"), b"");
        let world = World {
            receipt: base.join("receipt.json"),
            profile: base.join("machine.json"),
            lock: base.join("tests.lock"),
            base,
            outer,
            head,
            dir,
            bin,
            home,
            oracle,
            cargo_home,
        };
        std::fs::write(
            &world.profile,
            format!(
                r#"{{"test_lock": "{}", "test_lock_wait_s": 2, "oracle_node": "{}", "oracle_cli": "{}", "first_launch_dir": "~/fl"}}"#,
                world.lock.display(),
                world.oracle.0.display(),
                world.oracle.1.display()
            ),
        )
        .unwrap();
        world.receipt_for(&world.head);
        world
    }

    fn receipt_for(&self, head: &str) {
        let digest = export_receipt::digest(&self.dir, &Limits::default()).unwrap();
        let receipt = Receipt::new(head, &digest.hex).unwrap();
        std::fs::write(&self.receipt, receipt.to_json()).unwrap();
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.bin.join("mode"), mode).unwrap();
    }

    /// The caller's environment: what a person's shell might hold.
    fn env(&self) -> Vec<(&'static str, OsString)> {
        let path =
            std::env::join_paths([self.bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap();
        vec![
            ("HOME", self.home.clone().into()),
            ("PATH", path),
            ("RUSTUP_HOME", "/opt/rustup".into()),
            ("CARGO_HOME", self.cargo_home.clone().into()),
            ("MDKG_MACHINE_PROFILE", self.profile.clone().into()),
            ("CARGO_BUILD_JOBS", "2".into()),
            ("NEXTEST_TEST_THREADS", "3".into()),
            ("LANG", "C".into()),
            ("FIRST_LAUNCH_WAIT", "5".into()),
            // The caller's own settings, none of which may reach the run.
            ("RUSTFLAGS", "-C poison".into()),
            ("RUSTC_WRAPPER", "/poison".into()),
            ("GIT_CONFIG_PARAMETERS", "'user.name'='poison'".into()),
            ("CARGO_REGISTRIES_POISON_TOKEN", "poison".into()),
            ("MDKG_ACTOR", "poison".into()),
        ]
    }

    fn command(&self, args: &[&std::ffi::OsStr]) -> Command {
        let mut command = Command::new(XTASK);
        command
            .arg("check")
            .args(args)
            .current_dir(&self.outer)
            .env_clear()
            .envs(self.env())
            .stdin(Stdio::null());
        command
    }

    fn ci_env(&self) -> Command {
        self.command(&[
            "--ci-env".as_ref(),
            self.dir.as_os_str(),
            "--receipt".as_ref(),
            self.receipt.as_os_str(),
        ])
    }

    fn run(&self) -> Output {
        self.ci_env().output().unwrap()
    }

    /// What the fake child recorded, if it ran.
    fn child(&self) -> Option<BTreeMap<String, String>> {
        let text = std::fs::read_to_string(self.dir.join(".fake-child")).ok()?;
        Some(
            text.lines()
                .filter_map(|line| {
                    let (k, v) = line.split_once(if line.starts_with('@') { ' ' } else { '=' })?;
                    Some((k.to_owned(), v.to_owned()))
                })
                .collect(),
        )
    }

    /// Puts the export back as its receipt has it.
    fn reset(&self) {
        for left in [".git", ".fake-child", ".fake-locked", ".fake-pid"] {
            let path = self.dir.join(left);
            let _ = std::fs::remove_dir_all(&path);
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// A checkout of this repository's shape (xtask finds its top by
/// `crates/mdkg-xtask/Cargo.toml`), committed in process.
fn checkout(top: &Path) -> String {
    write(&top.join("crates/mdkg-xtask/Cargo.toml"), b"[package]\n");
    let fd = rustix::fs::openat(
        rustix::fs::CWD,
        top,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    let mut fresh = mdkg_git::commit::fresh::init(top, fd.as_fd()).unwrap();
    let path = top.join("crates/mdkg-xtask/Cargo.toml");
    let stat = rustix::fs::stat(&path).unwrap();
    fresh
        .add(
            b"crates/mdkg-xtask/Cargo.toml",
            false,
            b"[package]\n",
            &stat,
        )
        .unwrap();
    let ident = mdkg_git::plumbing::Ident {
        name: "Fixture".into(),
        email: "fixture@example.invalid".into(),
        offset_minutes: 0,
        reflog_seconds: None,
    };
    fresh.commit(&ident, 1_750_000_000, "fixture\n").unwrap()
}

fn code(out: &Output) -> Option<i32> {
    out.status.code()
}

fn shown(out: &Output) -> String {
    format!(
        "{:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// R6 and R5: the child sees exactly releasing.md's variables, resolved
/// before clearing, in the export it committed, with a fresh HOME holding
/// CI's identity and a Cargo home linking only the download caches; the
/// caller's settings reach nothing, and the fresh homes go afterwards.
fn a_one_file_export_runs_with_exactly_the_listed_environment(world: &World) {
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
    assert!(
        seed.starts_with("/tmp") && seed.to_string_lossy().contains("/mci."),
        "{seed:?}"
    );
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
fn refusals_start_no_child(world: &World) {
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
fn the_child_exit_is_passed_on(world: &World) {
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
fn the_inner_check_is_the_only_lock_holder(world: &World) {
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
fn a_killed_group_leaves_no_child(world: &World) {
    world.mode("hang");
    let mut outer = world
        .ci_env()
        .process_group(0)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid_file = world.dir.join(".fake-pid");
    assert!(
        wait_for(&pid_file, Duration::from_secs(20)),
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
fn two_runs_on_one_export(world: &World) {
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
