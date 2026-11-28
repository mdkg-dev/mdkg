use mdkg_api::host::{LockError, LockSpec, machine_test_lock, take_machine_test_lock};
use std::fs::{self, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let parent = std::env::temp_dir();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("mdkg-lock-test-{}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::File::create_new(path.join("test.lock"))
                        .expect("pre-provision the required fixture lock");
                    return Self(path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("create test directory: {e}"),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn spec(path: PathBuf, wait: Duration) -> LockSpec {
    LockSpec {
        path,
        wait,
        slots: 1,
        required: true,
        configured_path: true,
        configured_wait: true,
        configured_slots: true,
    }
}

fn append(path: &Path, record: &str) {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open the append log")
        .write_all(record.as_bytes())
        .expect("append the fixture record");
}

fn child(dir: &Path, role: &str) -> Child {
    let mut child = Command::new(std::env::current_exe().expect("find the fixture binary"))
        .args(["--exact", "fixture_child", "--nocapture", "--quiet"])
        .env("MDKG_LOCK_FIXTURE_DIR", dir)
        .env("MDKG_LOCK_FIXTURE_ROLE", role)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the fixture child");
    let mut stdout = BufReader::new(child.stdout.take().expect("fixture stdout pipe"));
    assert!(
        stdout
            .by_ref()
            .lines()
            .any(|line| line.expect("read fixture stdout") == "fixture-started")
    );
    child.stdout = Some(stdout.into_inner());
    child
}

#[test]
fn clippy_rejects_the_three_out_of_owner_lock_methods() {
    let dir = Temp::new();
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = crate_dir.join("../..");
    let manifest = fs::read_to_string(workspace.join("Cargo.toml"))
        .unwrap()
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    let policy = manifest["workspace"]["lints"]["clippy"]["disallowed_methods"].as_str();
    assert_eq!(policy, Some("deny"), "workspace machine-lock policy");
    // clippy-driver bypasses Cargo, so forward the manifest's lint level.
    let lint = format!("--{}=clippy::disallowed_methods", policy.unwrap());
    let exe = std::env::current_exe().unwrap();
    let deps = exe.parent().unwrap();
    let mut libraries: Vec<_> = fs::read_dir(deps)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("librustix-") && name.ends_with(".rlib"))
        })
        .collect();
    libraries.sort_unstable();
    let expected = [
        "use of a disallowed method `std::fs::File::lock`",
        "use of a disallowed method `std::fs::File::try_lock`",
        "use of a disallowed method `rustix::fs::flock`",
    ];
    let mut failures = Vec::new();
    let mut dependency = std::ffi::OsString::from("dependency=");
    dependency.push(deps);
    for library in libraries {
        // Another workspace target can have built rustix with different
        // features. Only a build reporting all three lints is evidence.
        let mut rustix = std::ffi::OsString::from("rustix=");
        rustix.push(&library);
        let output = Command::new("clippy-driver")
            .env("CLIPPY_CONF_DIR", &workspace)
            .args([
                "--edition=2024",
                "--crate-type=lib",
                "--emit=metadata",
                "--error-format=json",
            ])
            .arg(&lint)
            .arg("-o")
            .arg(dir.path().join("fixture.rmeta"))
            .arg("-L")
            .arg(&dependency)
            .arg("--extern")
            .arg(rustix)
            .arg(crate_dir.join("tests/fixtures/machine_lock_disallowed.rs"))
            .output()
            .expect("run the repository's Clippy toolchain");
        let diagnostics: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let methods: Vec<_> = diagnostics
            .iter()
            .filter(|item| {
                item["level"] == "error" && item["code"]["code"] == "clippy::disallowed_methods"
            })
            .filter_map(|item| item["message"].as_str())
            .collect();
        if !output.status.success() && methods == expected {
            return;
        }
        failures.push((
            library,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    panic!("Clippy fixture did not report all three lock methods: {failures:#?}");
}

#[test]
fn fixture_child() {
    let Some(dir) = std::env::var_os("MDKG_LOCK_FIXTURE_DIR").map(PathBuf::from) else {
        return;
    };
    let role = std::env::var("MDKG_LOCK_FIXTURE_ROLE").unwrap();
    println!("fixture-started");
    std::io::stdout().flush().unwrap();
    if role == "timeout" {
        let outcome = take_machine_test_lock(
            &spec(dir.join("test.lock"), Duration::from_millis(100)),
            &role,
            "fixture",
            None,
        );
        assert!(matches!(outcome, Err(LockError::TimedOut)));
        return;
    }
    if role == "daemon" {
        assert_eq!(
            std::io::stdin().lock().lines().next().unwrap().unwrap(),
            "stop"
        );
        return;
    }
    let lock = take_machine_test_lock(
        &spec(dir.join("test.lock"), Duration::from_secs(10)),
        &role,
        "fixture",
        None,
    )
    .unwrap();
    let log = dir.join("append.log");
    append(&log, &format!("{role} start\n"));
    append(&log, &format!("{role} end\n"));
    drop(lock);
}

#[test]
fn concurrent_processes_serialize_in_append_order_and_keep_the_inode() {
    let dir = Temp::new();
    let path = dir.path().join("test.lock");
    let log = dir.path().join("append.log");
    let spec = spec(path.clone(), Duration::from_secs(10));
    let first = take_machine_test_lock(&spec, "a", "fixture", None).unwrap();
    let inode = first.identity().to_owned();
    append(&log, "a start\n");
    let mut b = child(dir.path(), "b");
    let mut c = child(dir.path(), "c");
    assert_eq!(fs::read_to_string(&log).unwrap(), "a start\n");
    append(&log, "a end\n");
    drop(first);
    assert!(b.wait().unwrap().success());
    assert!(c.wait().unwrap().success());
    let records = fs::read_to_string(&log).unwrap();
    assert!(matches!(
        records.as_str(),
        "a start\na end\nb start\nb end\nc start\nc end\n"
            | "a start\na end\nc start\nc end\nb start\nb end\n"
    ));
    assert_eq!(
        take_machine_test_lock(&spec, "verify", "fixture", None)
            .unwrap()
            .identity(),
        inode
    );
}

#[test]
fn execed_daemon_does_not_keep_lock_and_nested_calls_refuse() {
    let dir = Temp::new();
    let spec = spec(dir.path().join("test.lock"), Duration::from_millis(100));
    let first = take_machine_test_lock(&spec, "outer", "fixture", None).unwrap();
    let marker = Some(std::ffi::OsStr::new(first.identity()));
    assert!(matches!(
        spec.check_reentrancy(marker),
        Err(LockError::Reentrant)
    ));
    assert!(matches!(
        take_machine_test_lock(
            &spec,
            "nested",
            "fixture",
            Some(std::ffi::OsStr::new(first.identity()))
        ),
        Err(LockError::Reentrant)
    ));
    let mut daemon = child(dir.path(), "daemon");
    drop(first);
    let second = take_machine_test_lock(&spec, "next", "fixture", None);
    writeln!(daemon.stdin.take().unwrap(), "stop").unwrap();
    assert!(daemon.wait().unwrap().success());
    assert!(second.is_ok(), "{second:?}");
}

#[test]
fn a_timed_out_waiter_never_publishes_a_holder_and_a_third_can_enter() {
    let dir = Temp::new();
    let path = dir.path().join("test.lock");
    let spec = spec(path.clone(), Duration::from_millis(50));
    let first = take_machine_test_lock(&spec, "first", "fixture", None).unwrap();
    let before = fs::read_to_string(&path).unwrap();
    assert!(before.starts_with(&format!(
        "mdkg-machine-test-lock-v1\npid={}\n",
        std::process::id()
    )));
    assert!(before.contains("entry_point=\"first\"\nsha=\"fixture\"\nstarted_unix_ms="));
    assert!(matches!(
        take_machine_test_lock(&spec, "abandoned", "different-sha", None),
        Err(LockError::TimedOut)
    ));
    drop(first);
    let lock = mdkg_lock::take(&spec.path, Duration::from_secs(10)).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    drop(lock);
}

#[test]
fn deliberate_legacy_unlink_after_recheck_can_split_the_inode() {
    let dir = Temp::new();
    let path = dir.path().join("test.lock");
    let spec = spec(path.clone(), Duration::from_secs(2));
    let first = take_machine_test_lock(&spec, "first", "fixture", None).unwrap();
    fs::remove_file(&path).unwrap();
    fs::File::create_new(&path).unwrap();
    let replacement = take_machine_test_lock(&spec, "replacement", "fixture", None).unwrap();
    assert_ne!(first.identity(), replacement.identity());
}

#[test]
fn profile_selected_as_a_lock_stays_intact_through_both_names() {
    for hardlink in [false, true] {
        let dir = Temp::new();
        let profile = dir.path().join("machine.json");
        let lock = if hardlink {
            dir.path().join("alias.lock")
        } else {
            profile.clone()
        };
        let json = serde_json::json!({ "test_lock": lock }).to_string();
        fs::write(&profile, &json).unwrap();
        if hardlink {
            fs::hard_link(&profile, &lock).unwrap();
        }
        let resolved = machine_test_lock(|name| {
            (name == "MDKG_MACHINE_PROFILE").then(|| profile.clone().into_os_string())
        })
        .unwrap();
        let acquired = take_machine_test_lock(&resolved, "fixture", "sha", None);
        assert_eq!(fs::read_to_string(&profile).unwrap(), json);
        assert!(
            matches!(&acquired, Err(LockError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData),
            "hardlink={hardlink}: {acquired:?}"
        );
    }
}

#[test]
fn sanitized_check_uses_its_explicit_profile_and_bad_settings_refuse() {
    let dir = Temp::new();
    let default =
        machine_test_lock(|name| (name == "XDG_STATE_HOME").then(|| dir.path().into())).unwrap();
    assert_eq!(default.path, dir.path().join("mdkg/machine-tests.lock"));
    assert_eq!(default.wait, Duration::from_secs(600));
    let file = dir.path().join("machine.json");
    let path = dir.path().join("test.lock");
    fs::write(
        &file,
        serde_json::json!({ "test_lock": path, "test_lock_required": true }).to_string(),
    )
    .unwrap();
    let loaded = machine_test_lock(|name| match name {
        "MDKG_MACHINE_PROFILE" => Some(file.clone().into_os_string()),
        "HOME" => Some(dir.path().join("isolated").into_os_string()),
        _ => None,
    })
    .unwrap();
    assert_eq!(loaded.path, path);
    assert_eq!(loaded.wait, Duration::from_secs(600));
    assert!(machine_test_lock(|_| None).is_err());
    for settings in [
        r#"{"test_lock_required":true,"test_lock":null}"#,
        r#"{"test_lock_wait_s":0}"#,
        r#"{"test_lock_wait_s":1.0}"#,
        r#"{"test_lock":"relative"}"#,
        r#"{"test_lock_wait_s":1234567890123456789012}"#,
        r#"{"test_lock_required":false,"other":+1}"#,
        r#"{"test_lock_required":false,"other":"\u+aaa"}"#,
    ] {
        fs::write(&file, settings).unwrap();
        assert!(
            machine_test_lock(
                |name| (name == "MDKG_MACHINE_PROFILE").then(|| file.clone().into_os_string())
            )
            .is_err(),
            "{settings}"
        );
    }
}

#[test]
fn required_and_configured_paths_must_exist_but_first_default_creators_converge() {
    let dir = Temp::new();
    let path = dir.path().join("absent/test.lock");
    let mut settings = spec(path.clone(), Duration::from_secs(5));
    for required in [true, false] {
        settings.required = required;
        assert!(settings.identities().is_err());
        assert!(
            matches!(take_machine_test_lock(&settings, "missing", "fixture", None),
            Err(LockError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound)
        );
        assert!(!path.parent().unwrap().exists());
    }
    settings.configured_path = false;
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let enter = || {
            start.wait();
            take_machine_test_lock(&settings, "creator", "fixture", None)
                .unwrap()
                .identity()
                .to_owned()
        };
        let other = scope.spawn(enter);
        assert_eq!(enter(), other.join().unwrap());
    });
}

#[test]
fn aliases_are_refused_even_when_the_target_is_an_empty_valid_lock() {
    let dir = Temp::new();
    let target = dir.path().join("test.lock");
    let alias = dir.path().join("alias");
    for hard in [false, true] {
        if hard {
            fs::hard_link(&target, &alias).unwrap();
        } else {
            std::os::unix::fs::symlink(&target, &alias).unwrap();
        }
        let settings = spec(alias.clone(), Duration::from_secs(2));
        assert!(settings.identities().is_err());
        assert!(take_machine_test_lock(&settings, "alias", "fixture", None).is_err());
        assert!(mdkg_lock::take(&alias, settings.wait).is_err());
        assert_eq!(fs::metadata(&target).unwrap().len(), 0);
        fs::remove_file(&alias).unwrap();
    }
}

#[test]
fn queued_process_timeout_leaves_the_holder_intact() {
    let dir = Temp::new();
    let settings = spec(dir.path().join("test.lock"), Duration::from_secs(5));
    let first = take_machine_test_lock(&settings, "holder", "fixture", None).unwrap();
    let record = fs::read(&settings.path).unwrap();
    assert!(child(dir.path(), "timeout").wait().unwrap().success());
    assert_eq!(fs::read(&settings.path).unwrap(), record);
    assert!(!dir.path().join("append.log").exists());
    let id = first.identity().to_owned();
    drop(first);
    assert_eq!(
        take_machine_test_lock(&settings, "next", "fixture", None)
            .unwrap()
            .identity(),
        id
    );
}

#[test]
fn nonregular_entries_refuse_without_opening_a_fifo() {
    let dir = Temp::new();
    let fifo = dir.path().join("pipe");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    // Regression controls for ordinary admission failures. Preflight must agree.
    for path in [fifo.as_path(), dir.path()] {
        let settings = spec(path.to_owned(), Duration::from_secs(1));
        assert!(settings.identities().is_err());
        assert!(take_machine_test_lock(&settings, "invalid", "fixture", None).is_err());
        assert!(
            machine_test_lock(|name| (name == "MDKG_MACHINE_PROFILE").then(|| path.into()))
                .is_err()
        );
    }
}

fn slots(dir: &Temp, count: u32, wait: Duration) -> (LockSpec, Vec<PathBuf>) {
    let mut settings = spec(dir.path().join("test.lock"), wait);
    settings.slots = count;
    let paths = settings.slot_paths().expect("name the fixture slots");
    for path in &paths[1..] {
        fs::File::create_new(path).expect("pre-provision a fixture slot");
    }
    (settings, paths)
}

// D2: the marker names slot 0, so a child of any count refuses, even with
// a slot free; a parent holding slot 2 is caught by a count-2 child.
#[test]
fn the_marker_names_slot_zero_and_refuses_at_every_count() {
    let dir = Temp::new();
    let (three, paths) = slots(&dir, 3, Duration::from_millis(100));
    let h0 = mdkg_lock::take(&paths[0], Duration::from_secs(5)).unwrap();
    let h1 = mdkg_lock::take(&paths[1], Duration::from_secs(5)).unwrap();
    let parent = take_machine_test_lock(&three, "parent", "fixture", None).unwrap();
    assert_eq!(parent.path(), paths[2]);
    assert_eq!(parent.marker(), three.identities().unwrap()[0]);
    drop((h0, h1));
    let marker = Some(std::ffi::OsStr::new(parent.marker()));
    let mut two = three.clone();
    two.slots = 2;
    for child in [&three, &two] {
        assert!(matches!(
            child.check_reentrancy(marker),
            Err(LockError::Reentrant)
        ));
        assert!(matches!(
            take_machine_test_lock(child, "nested", "fixture", marker),
            Err(LockError::Reentrant)
        ));
    }
    // At one slot the marker is today's value: the held file's identity.
    let mut one = three.clone();
    one.slots = 1;
    drop(parent);
    let single = take_machine_test_lock(&one, "one", "fixture", None).unwrap();
    assert_eq!(single.marker(), single.identity());
}

// D4: above one slot, every slot is inspected before any is tried.
#[test]
fn every_slot_is_inspected_before_any_take() {
    for case in ["symlink", "hardlink", "fifo", "missing", "foreign"] {
        let dir = Temp::new();
        let (settings, paths) = slots(&dir, 3, Duration::from_secs(2));
        let bad = &paths[2];
        fs::remove_file(bad).unwrap();
        match case {
            "symlink" => std::os::unix::fs::symlink(&paths[1], bad).unwrap(),
            "hardlink" => fs::hard_link(&paths[1], bad).unwrap(),
            "fifo" => assert!(Command::new("mkfifo").arg(bad).status().unwrap().success()),
            "missing" => {}
            _ => fs::write(bad, "not a lock").unwrap(),
        }
        // F2: the preflight refuses what a take refuses.
        assert!(settings.identities().is_err(), "{case}");
        let before: Vec<_> = paths[..2].iter().map(|p| fs::read(p).unwrap()).collect();
        let taken = take_machine_test_lock(&settings, "inspect", "fixture", None);
        let kind = match &taken {
            Err(LockError::Io(e)) => e.kind(),
            other => panic!("{case}: {other:?}"),
        };
        let expected = if case == "missing" {
            std::io::ErrorKind::NotFound
        } else {
            std::io::ErrorKind::InvalidData
        };
        assert_eq!(kind, expected, "{case}");
        let after: Vec<_> = paths[..2].iter().map(|p| fs::read(p).unwrap()).collect();
        assert_eq!(after, before, "{case}");
        if case == "missing" {
            assert!(!bad.exists());
        }
        if case == "foreign" {
            assert_eq!(fs::read_to_string(bad).unwrap(), "not a lock");
        }
    }
}

// D15: at one slot, content is checked only under the lock, as today: a
// foreign file held throughout times out, and a free header prefix refuses
// without a write.
#[test]
fn at_one_slot_content_is_refused_only_under_the_lock() {
    let dir = Temp::new();
    let path = dir.path().join("test.lock");
    fs::write(&path, "mdkg-").unwrap();
    let settings = spec(path.clone(), Duration::from_millis(100));
    assert!(matches!(
        take_machine_test_lock(&settings, "prefix", "fixture", None),
        Err(LockError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "mdkg-");
    fs::write(&path, "not a lock").unwrap();
    let held = mdkg_lock::take(&path, Duration::from_secs(5)).unwrap();
    assert!(matches!(
        take_machine_test_lock(&settings, "foreign", "fixture", None),
        Err(LockError::TimedOut)
    ));
    drop(held);
    assert_eq!(fs::read_to_string(&path).unwrap(), "not a lock");
}
