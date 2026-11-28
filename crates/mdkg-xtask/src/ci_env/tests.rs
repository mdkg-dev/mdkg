//! `--ci-env` in process: every refusal of xcheck.md §6.4's table, the R4
//! seam between the commit and the final inventory, and the commit itself.
//! The child's `cargo` is a link to `/usr/bin/false`, so a run that gets
//! past every check runs it and fails (exit 1, "exited with"); a refusal
//! never gets that far. The real child is `tests/ci_env.rs`'s.

use std::collections::HashMap;
use std::os::fd::AsFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use super::*;

static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A short folder under /tmp, removed on drop.
struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/xcu.{tag}.{:x}.{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Tmp(dir.canonicalize().unwrap())
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// rustix has no mkfifo on macOS and the workspace forbids unsafe code:
/// the system's mkfifo makes it, as export_receipt's tests do.
fn mkfifo(path: &Path) {
    let made = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo");
    assert!(made.success());
}

/// A checkout holding `files`, committed in process at `seconds`.
fn checkout(top: &Path, files: &[(&str, &[u8])], seconds: i64) -> String {
    for (path, bytes) in files {
        write(&top.join(path), bytes);
    }
    let fd = rustix::fs::openat(CWD, top, FOLDER, Mode::empty()).unwrap();
    let mut fresh = mdkg_git::commit::fresh::init(top, fd.as_fd()).unwrap();
    let mut sorted: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
    sorted.sort_unstable();
    for path in sorted {
        let full = top.join(path);
        let stat = rustix::fs::statat(CWD, &full, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        fresh
            .add(
                path.as_bytes(),
                false,
                &std::fs::read(&full).unwrap(),
                &stat,
            )
            .unwrap();
    }
    let ident = mdkg_git::plumbing::Ident {
        name: "Fixture".into(),
        email: "fixture@example.invalid".into(),
        offset_minutes: 0,
        reflog_seconds: None,
    };
    fresh.commit(&ident, seconds, "fixture\n").unwrap()
}

const OUTER_SECONDS: i64 = 1_750_000_000;

/// One case's world: this checkout, an export, its receipt, a profile, a
/// HOME, and the caller's environment.
struct World {
    base: Tmp,
    outer: PathBuf,
    head: String,
    dir: PathBuf,
    receipt: PathBuf,
    profile: PathBuf,
    vars: HashMap<String, OsString>,
}

impl World {
    fn new() -> World {
        let base = Tmp::new("w");
        let outer = base.0.join("o");
        std::fs::create_dir(&outer).unwrap();
        let head = checkout(
            &outer,
            &[
                ("crates/mdkg-xtask/Cargo.toml", b"[package]\n"),
                ("README.md", b"outer\n"),
            ],
            OUTER_SECONDS,
        );
        let dir = base.0.join("x");
        write(&dir.join("README.md"), b"hello\n");
        write(&dir.join("src/a.rs"), b"fn main() {}\n");
        let oracle = base.0.join("oracle");
        write(&oracle.join("node"), b"");
        write(&oracle.join("cli.js"), b"");
        std::fs::create_dir(base.0.join("bin")).unwrap();
        std::os::unix::fs::symlink("/usr/bin/false", base.0.join("bin/cargo")).unwrap();
        // The kernel lock never creates a configured lock file.
        write(&base.0.join("tests.lock"), b"");
        let profile = base.0.join("machine.json");
        std::fs::write(
            &profile,
            format!(
                r#"{{"test_lock": "{}", "oracle_node": "{}", "oracle_cli": "{}"}}"#,
                base.0.join("tests.lock").display(),
                oracle.join("node").display(),
                oracle.join("cli.js").display()
            ),
        )
        .unwrap();
        let mut vars = HashMap::new();
        for (name, value) in [
            ("HOME", base.0.join("h").into_os_string()),
            ("PATH", base.0.join("bin").into_os_string()),
            ("RUSTUP_HOME", "/opt/rustup".into()),
            ("MDKG_MACHINE_PROFILE", profile.clone().into_os_string()),
        ] {
            vars.insert(name.to_owned(), value);
        }
        let world = World {
            outer,
            head,
            receipt: base.0.join("receipt.json"),
            dir,
            profile,
            vars,
            base,
        };
        world.receipt_for(&world.head);
        world
    }

    fn base(&self) -> &Path {
        &self.base.0
    }

    fn set_profile(&self, text: &str) {
        std::fs::write(&self.profile, text).unwrap();
    }

    /// The receipt for the export as it is now, naming `head`.
    fn receipt_for(&self, head: &str) {
        self.receipt_of(&self.dir, head);
    }

    /// A receipt for the tree at `dir`, naming `head`.
    fn receipt_of(&self, dir: &Path, head: &str) {
        let digest = export_receipt::digest(dir, &Limits::default()).unwrap();
        let receipt = Receipt::new(head, &digest.hex).unwrap();
        let _ = std::fs::remove_file(&self.receipt);
        std::fs::write(&self.receipt, receipt.to_json()).unwrap();
    }

    fn run_with(&self, receipt: Option<&Path>) -> (Result<(), Failure>, Duration) {
        let started = Instant::now();
        let env = |name: &str| self.vars.get(name).cloned();
        let flags = Flags::default();
        let args = Args {
            dir: &self.dir,
            receipt,
            flags: &flags,
        };
        let result = run(&self.outer, &args, &env);
        (result, started.elapsed())
    }

    /// Runs, and checks the run was refused with `code` within a second,
    /// before its child, leaving no `.git` of its own.
    fn refused(&self, code: u8, case: &str) -> String {
        let (result, took) = self.run_with(Some(&self.receipt));
        let Err(Failure::Exit(got, message)) = result else {
            panic!("{case}: {result:?}");
        };
        assert_eq!(got, code, "{case}: {message}");
        assert!(!message.contains("exited with"), "{case}: {message}");
        assert!(took < Duration::from_secs(1), "{case}: {took:?}");
        message
    }

    /// Runs, and checks every check passed: the stand-in child ran.
    fn reached_the_child(&self) {
        let (result, _) = self.run_with(Some(&self.receipt));
        match result {
            Err(Failure::Exit(1, message)) if message.contains("exited with") => {}
            other => panic!("{other:?}"),
        }
    }

    /// Puts back the export every case starts from.
    fn reset(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        write(&self.dir.join("README.md"), b"hello\n");
        write(&self.dir.join("src/a.rs"), b"fn main() {}\n");
    }

    fn no_git(&self, case: &str) {
        assert!(
            std::fs::symlink_metadata(self.dir.join(".git")).is_err(),
            "{case}: a .git was left"
        );
    }
}

#[test]
fn a_good_export_reaches_its_run_with_its_commit() {
    let world = World::new();
    let before = mdkg_git::git_runs();
    world.reached_the_child();
    assert_eq!(mdkg_git::git_runs(), before, "no git started");
    // The commit stays for the run: CI's identity at HEAD's time, one
    // message, no parent, and the export's tree exactly.
    let head = mdkg_git::committed::verify(&world.dir, None).unwrap();
    let commit = mdkg_git::plumbing::commit_head(&world.dir, &head)
        .unwrap()
        .unwrap();
    assert!(commit.parents.is_empty());
    assert_eq!(commit.subject, format!("CI-like export of {}", world.head));
    assert_eq!(commit.committer_seconds, OUTER_SECONDS);
    // Same export, same commit; and the fresh homes are gone.
    std::fs::remove_dir_all(world.dir.join(".git")).unwrap();
    world.reached_the_child();
    assert_eq!(mdkg_git::committed::verify(&world.dir, None).unwrap(), head);
}

#[test]
fn receipt_refusals() {
    let mut world = World::new();
    let (result, _) = world.run_with(None);
    assert!(
        matches!(result, Err(Failure::Exit(exit::NO_RECEIPT, _))),
        "{result:?}"
    );
    std::fs::remove_file(&world.receipt).unwrap();
    world.refused(exit::NO_RECEIPT, "no file");

    let real = world.base().join("real.json");
    world.receipt_for(&world.head);
    std::fs::rename(&world.receipt, &real).unwrap();
    std::os::unix::fs::symlink(&real, &world.receipt).unwrap();
    world.refused(exit::INVALID, "a link");
    std::fs::remove_file(&world.receipt).unwrap();
    std::fs::create_dir(&world.receipt).unwrap();
    world.refused(exit::INVALID, "a folder");
    std::fs::remove_dir(&world.receipt).unwrap();
    mkfifo(&world.receipt);
    world.refused(exit::INVALID, "a FIFO");
    std::fs::remove_file(&world.receipt).unwrap();

    for (bytes, code, case) in [
        (vec![b' '; 5000], exit::INVALID, "over 4 KiB"),
        (b"{not json".to_vec(), exit::INVALID, "not JSON"),
        (
            format!(
                r#"{{"schema":"mdkg.export.receipt.v1","head":"{}"}}"#,
                world.head
            )
            .into_bytes(),
            exit::INVALID,
            "a missing key",
        ),
        (
            br#"{"schema":"mdkg.export.receipt.v2","anything":1}"#.to_vec(),
            exit::SCHEMA,
            "another schema",
        ),
    ] {
        std::fs::write(&world.receipt, &bytes).unwrap();
        world.refused(code, case);
    }

    world.receipt_for(&"0".repeat(40));
    let message = world.refused(exit::HEAD, "another head");
    assert!(message.contains(&world.head), "{message}");
    world.receipt_for(&world.head);
    write(&world.outer.join("untracked.txt"), b"x");
    world.refused(exit::HEAD, "a checkout that isn't exactly HEAD");
    std::fs::remove_file(world.outer.join("untracked.txt")).unwrap();
    world.vars.remove("HOME");
    world.refused(exit::NOT_CI, "no HOME");
    world.no_git("receipts");
}

#[test]
fn tree_refusals() {
    let world = World::new();
    type Plant = fn(&Path);
    let cases: [(&str, Plant); 11] = [
        ("a link", |d| {
            std::os::unix::fs::symlink("README.md", d.join("link")).unwrap();
        }),
        ("a FIFO", |d| {
            mkfifo(&d.join("src/fifo"));
        }),
        ("a socket", |d| {
            std::os::unix::net::UnixListener::bind(d.join("sock")).unwrap();
        }),
        ("a .git in any case", |d| {
            std::fs::create_dir(d.join("src/.GIT")).unwrap();
        }),
        ("git's NTFS short name", |d| {
            write(&d.join("src/git~1/x"), b"\n");
        }),
        ("an NTFS .git with a trailing space", |d| {
            write(&d.join(".git /x"), b"\n");
        }),
        ("an HFS .git with an ignorable code point", |d| {
            write(&d.join(".g\u{200c}it/x"), b"\n");
        }),
        ("an NTFS .git stream", |d| {
            write(&d.join("src/.git::$INDEX_ALLOCATION"), b"\n");
        }),
        (".gitignore in another case", |d| {
            write(&d.join("src/.GITIGNORE"), b"*.rs\n");
        }),
        ("an ignored file", |d| {
            write(&d.join(".gitignore"), b"/target/\n*.log\n!keep.log\n");
            write(&d.join("keep.log"), b"kept\n");
            write(&d.join("src/debug.log"), b"ignored\n");
        }),
        ("a file in an ignored folder", |d| {
            write(&d.join("src/.gitignore"), b"gen/\n");
            write(&d.join("src/gen/out.rs"), b"\n");
        }),
    ];
    for (case, plant) in cases {
        world.reset();
        plant(&world.dir);
        if case.contains("ignore") || case.contains("NTFS") || case.contains("HFS") {
            // The receipt matches the tree, so only the names or the rules
            // refuse it.
            world.receipt_for(&world.head);
            let message = world.refused(exit::TREE, case);
            assert!(
                message.contains("ignore") || message.contains("git refuses"),
                "{case}: {message}"
            );
        } else {
            world.refused(exit::TREE, case);
        }
        world.no_git(case);
    }
    // A negated pattern keeps a file, and a rule for what isn't there
    // ignores nothing.
    world.reset();
    write(
        &world.dir.join(".gitignore"),
        b"*.log\n!keep.log\n/target/\n",
    );
    write(&world.dir.join("keep.log"), b"kept\n");
    world.receipt_for(&world.head);
    world.reached_the_child();
}

#[test]
fn an_existing_git_is_refused_and_left_byte_for_byte() {
    let world = World::new();
    write(&world.dir.join(".git/HEAD"), b"ref: refs/heads/theirs\n");
    world.refused(exit::TREE, "a .git already there");
    assert_eq!(
        std::fs::read(world.dir.join(".git/HEAD")).unwrap(),
        b"ref: refs/heads/theirs\n"
    );
    assert_eq!(
        std::fs::read_dir(world.dir.join(".git")).unwrap().count(),
        1
    );
}

#[test]
fn the_export_root_and_empty_trees() {
    let mut world = World::new();
    let real = world.base().join("real");
    std::fs::rename(&world.dir, &real).unwrap();
    world.receipt_of(&real, &world.head);
    std::os::unix::fs::symlink(&real, &world.dir).unwrap();
    world.refused(exit::TREE, "<dir> a link");
    std::fs::remove_file(&world.dir).unwrap();
    std::fs::create_dir_all(world.dir.join("empty")).unwrap();
    world.refused(exit::TREE, "no regular file");
    world.no_git("roots");
    world.dir = world.base().join("missing");
    world.refused(exit::TREE, "no folder there");
}

/// Exit 15 for a changed byte, a changed mode, an added and a removed
/// file, its message naming both digests and the file count.
#[test]
fn digest_mismatches() {
    let world = World::new();
    let receipted = export_receipt::digest(&world.dir, &Limits::default()).unwrap();
    type Change = fn(&Path);
    let cases: [(&str, Change); 4] = [
        ("one changed byte", |d| {
            write(&d.join("README.md"), b"hellp\n")
        }),
        ("a changed mode", |d| {
            let exe = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(d.join("src/a.rs"), exe).unwrap();
        }),
        ("an added file", |d| write(&d.join("new.txt"), b"")),
        ("a removed file", |d| {
            std::fs::remove_file(d.join("src/a.rs")).unwrap();
        }),
    ];
    for (case, change) in cases {
        world.reset();
        change(&world.dir);
        let message = world.refused(exit::DIGEST, case);
        assert!(message.contains(&receipted.hex), "{case}: {message}");
        assert!(message.contains("files"), "{case}: {message}");
        world.no_git(case);
    }
    world.reset();
    world.reached_the_child();
}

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

/// R6's environment, as planned: exactly the listed names, whatever the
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
    assert!(plan.seed.starts_with("/tmp"));
    assert_eq!(plan.env[OsStr::new("HOME")], plan.seed.join("home"));
}

/// R6: `user.useConfigOnly` reaches the child through the fresh HOME's
/// `.gitconfig`, never through the command scope (`GIT_CONFIG_COUNT`),
/// which the launcher refuses to run under (wave rc1-w1 at 9cd7a1bf).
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

/// R4: the bytes committed are the bytes hashed, and a tree that differs
/// from that commit before the run is refused: a file changed after the
/// commit, an ignored file added under `target/`, a file removed, the
/// run's `.git` removed, its branch moved.
#[test]
fn a_change_between_the_commit_and_the_run_is_refused() {
    let world = World::new();
    type Change = fn(&Path);
    let cases: [(&str, Change); 5] = [
        ("a changed file", |d| {
            write(&d.join("README.md"), b"hellp\n")
        }),
        ("an ignored file added", |d| {
            write(&d.join("target/debug/x"), b"");
        }),
        ("a removed file", |d| {
            std::fs::remove_file(d.join("src/a.rs")).unwrap();
        }),
        ("the run's .git removed", |d| {
            std::fs::remove_dir_all(d.join(".git")).unwrap();
        }),
        ("its branch moved", |d| {
            let head = std::fs::read_to_string(d.join(".git/HEAD")).unwrap();
            let branch = head.trim().strip_prefix("ref: ").unwrap().to_owned();
            write(
                &d.join(".git").join(branch),
                format!("{}\n", "1".repeat(40)).as_bytes(),
            );
        }),
    ];
    for (case, change) in cases {
        world.reset();
        write(&world.dir.join(".gitignore"), b"/target/\n");
        world.receipt_for(&world.head);
        let dir = world.dir.clone();
        AFTER_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || change(&dir))));
        let message = world.refused(exit::CHANGED, case);
        AFTER_COMMIT.with(|hook| *hook.borrow_mut() = None);
        assert!(
            message.contains("changed before its run"),
            "{case}: {message}"
        );
        world.no_git(case);
    }
    world.reset();
    write(&world.dir.join(".gitignore"), b"/target/\n");
    world.receipt_for(&world.head);
    world.reached_the_child();
}

/// The final inventory's walk, at the deepest tree the format allows,
/// stays within depth + 2 descriptors: at each file's callback it holds
/// the root and the folders above the file (64 at depth 64), and this run
/// holds no second descriptor of the root beside them (review 1 F7: 65).
#[test]
fn the_final_inventory_holds_at_most_depth_plus_two_descriptors() {
    use std::os::unix::fs::MetadataExt as _;
    let world = World::new();
    // By inode alone: macOS's /dev/fd reports its own device for a folder.
    let id = |p: &Path| std::fs::metadata(p).unwrap().ino();
    let mut chain = vec![id(&world.dir)];
    let mut deep = world.dir.clone();
    for _ in 1..export_receipt::MAX_DEPTH {
        deep.push("d");
        std::fs::create_dir(&deep).unwrap();
        chain.push(id(&deep));
    }
    write(&deep.join("f"), b"\n");
    chain.push(id(&deep.join("f")));
    world.receipt_for(&world.head);
    let most = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let seen = std::rc::Rc::clone(&most);
    FINAL_FILE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            // Each open descriptor, by its file: /dev/fd/N stats it.
            let open = (0..4096)
                .filter_map(|n| std::fs::metadata(format!("/dev/fd/{n}")).ok())
                .filter(|m| chain.contains(&m.ino()))
                .count();
            seen.set(seen.get().max(open));
        }));
    });
    world.reached_the_child();
    FINAL_FILE.with(|hook| *hook.borrow_mut() = None);
    assert!(most.get() > 0, "the hook ran");
    assert!(
        most.get() <= export_receipt::MAX_DEPTH,
        "{} descriptors at depth {}",
        most.get(),
        export_receipt::MAX_DEPTH
    );
}
