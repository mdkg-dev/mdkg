use super::*;
use crate::cache::{Cache, discard_materialized};
use mdkg_format::Uuid7;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::{Command, Stdio};
use std::sync::Barrier;
use std::thread;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("mdkg-sweep-{}", Uuid7::now()));
        fs::create_dir(&root).unwrap();
        Self(root.canonicalize().unwrap())
    }

    fn leaf(&self) -> PathBuf {
        materialized_folder(&self.0)
    }

    fn marked(&self) -> PathBuf {
        let root = self.leaf();
        let copy = Materialized::create(&root, &self.0).unwrap();
        let copy = copy.publish(marker(&root), true, exclusive).unwrap();
        copy.place("nodes/keep", b"present", 0o444).unwrap();
        root
    }

    fn sweep(&self) {
        sweep_materialized(&self.0);
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn marker(root: &Path) -> String {
    marker_name(root.file_name().unwrap()).unwrap()
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

#[test]
fn doctor_can_drop_the_cache_before_validation() {
    let t = Temp::new();
    let repo = t.0.join("repo");
    crate::test_git::init(&repo, "main");
    let root = t.leaf();
    fs::create_dir(repo.join(".mdkg")).unwrap();
    fs::write(repo.join(".mdkg/config.json"), "{}").unwrap();
    let key = marker(&root);
    fs::write(repo.join(&key), "reserved").unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["add", "."]);
    crate::test_git::commit(&repo, &["-qm", "fixture"]);
    let tip = git(&["rev-parse", "HEAD"]);
    let cache = Cache::open_read_only(&repo).unwrap();
    assert!(
        cache
            .materialize(&tip, std::slice::from_ref(&key), &root)
            .is_err()
    );
    assert!(!root.exists());
    let alias = t.0.join("alias");
    symlink(&t.0, &alias).unwrap();
    let into = alias.join(root.file_name().unwrap());
    let paths = [".mdkg".into()];
    drop(cache.materialize(&tip, &paths, &into).unwrap());
    assert!(cache.materialize(&tip, &paths, &into).is_err());
    assert_eq!(
        store_work::work_dir(&root).unwrap(),
        Some(store_work::under(&repo.join(".git"), ""))
    );
    t.sweep();
    assert_eq!(fs::read(root.join(".mdkg/config.json")).unwrap(), b"{}");
    discard_materialized(&into).unwrap();
    assert!(!root.exists());
    fs::create_dir(&root).unwrap();
    assert!(discard_materialized(&root).is_err());
    assert!(root.is_dir());
}

#[test]
fn replacement_never_redirects_placement_or_owner_cleanup() {
    let t = Temp::new();
    let root = t.leaf();
    create(&root, &t.0, std::iter::empty()).unwrap();
    let original = t.0.join("original");
    fs::rename(&root, &original).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(root.join("sentinel"), b"keep").unwrap();
    place(&root, "nodes/data", b"ours", 0o444).unwrap();
    assert!(original.join("nodes/data").exists());
    assert!(!root.join("nodes").exists());
    assert!(discard_materialized(&root).is_err());
    assert_eq!(fs::read(root.join("sentinel")).unwrap(), b"keep");
    assert!(original.join(marker(&root)).exists());
}

#[test]
fn marker_collision_and_partial_copy_never_touch_existing_entries() {
    let t = Temp::new();
    let root = t.leaf();
    let copy = Materialized::create(&root, &t.0).unwrap();
    let key = root.join(marker(&root));
    fs::write(&key, b"keep").unwrap();
    assert!(copy.publish(marker(&root), true, exclusive).is_err());
    assert_eq!(fs::read(&key).unwrap(), b"keep");

    let fresh = t.leaf();
    create(&fresh, &t.0, std::iter::empty()).unwrap();
    let outside = t.0.join("sentinel");
    fs::write(&outside, b"keep").unwrap();
    symlink(&outside, fresh.join("link")).unwrap();
    assert!(place(&fresh, "link", b"replace", 0o444).is_err());
    discard_materialized(&fresh).unwrap();
    assert!(!fresh.exists());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
}

#[test]
fn a_sweep_before_publication_cannot_claim_the_new_directory() {
    let t = Temp::new();
    if ran_in_child(
        &t,
        "a_sweep_before_publication_cannot_claim_the_new_directory",
    ) {
        return;
    }
    let root = t.leaf();
    let copy = Materialized::create(&root, &t.0).unwrap();
    let start = Barrier::new(2);
    thread::scope(|scope| {
        let sweep = scope.spawn(|| {
            start.wait();
            t.sweep();
        });
        start.wait();
        sweep.join().unwrap();
    });
    assert!(root.is_dir());
    let copy = copy.publish(marker(&root), true, exclusive).unwrap();
    t.sweep();
    assert!(root.join(marker(&root)).exists());
    drop(copy);
    t.sweep();
    assert!(!root.exists());
}

#[test]
fn two_verified_sweepers_can_only_remove_once() {
    let t = Temp::new();
    if ran_in_child(&t, "two_verified_sweepers_can_only_remove_once") {
        return;
    }
    let root = t.marked();
    let name = root.file_name().unwrap();
    let dir = File::open(&t.0).unwrap();
    let barrier = Barrier::new(2);
    let compete = || {
        probe(&dir, name, || {
            barrier.wait();
        })
        .is_ok()
    };
    thread::scope(|scope| {
        let other = scope.spawn(compete);
        let won = compete();
        assert_ne!(won, other.join().unwrap());
    });
    assert!(!root.exists());
}

#[test]
fn replacement_after_inspection_spares_both_inodes() {
    for replace_marker in [true, false] {
        let t = Temp::new();
        let root = t.marked();
        let dir = File::open(&t.0).unwrap();
        let key = root.join(marker(&root));
        let original = t.0.join("original");
        // The probe pauses after inspection and resumes only once the
        // replacement is in place. A premature refusal must fail, not hang.
        let result = probe(&dir, root.file_name().unwrap(), || {
            if replace_marker {
                fs::rename(&key, &original).unwrap();
                fs::write(&key, []).unwrap();
                chmod(&key, 0o600);
            } else {
                fs::rename(&root, &original).unwrap();
                fs::create_dir(&root).unwrap();
                fs::write(root.join("replacement"), []).unwrap();
            }
        });
        assert!(result.is_err());
        if replace_marker {
            assert!(root.join("nodes/keep").exists() && original.exists() && key.exists());
        } else {
            assert!(original.join("nodes/keep").exists() && root.join("replacement").exists());
        }
    }
}

#[test]
fn unreadable_malformed_and_unknown_entries_are_kept() {
    let t = Temp::new();
    let outside = t.0.join("sentinel");
    fs::write(&outside, "unchanged").unwrap();
    for case in [
        "missing",
        "full",
        "mode",
        "unreadable",
        "links",
        "symlink",
        "fifo",
        "uuid",
        "version",
        "public",
        "closed",
    ] {
        let mut root = t.marked();
        let key = root.join(marker(&root));
        match case {
            "missing" => fs::remove_file(key).unwrap(),
            "full" => fs::write(key, "unexpected").unwrap(),
            "mode" => chmod(&key, 0o644),
            "unreadable" => chmod(&key, 0),
            "links" => fs::hard_link(key, t.0.join("another")).unwrap(),
            "symlink" => {
                fs::remove_file(&key).unwrap();
                symlink(&outside, key).unwrap();
            }
            "fifo" => {
                fs::remove_file(&key).unwrap();
                assert!(Command::new("mkfifo").arg(key).status().unwrap().success());
            }
            "uuid" => fs::rename(key, root.join(marker(&t.leaf()))).unwrap(),
            "version" => {
                let unknown =
                    t.0.join(format!("{MATERIALIZED_PREFIX}v2-{}", Uuid7::now()));
                fs::rename(&root, &unknown).unwrap();
                root = unknown;
            }
            "public" => chmod(&root, 0o755),
            "closed" => chmod(&root, 0),
            _ => unreachable!(),
        }
        t.sweep();
        if case == "closed" {
            chmod(&root, 0o700);
        }
        assert!(root.join("nodes/keep").exists(), "{case}");
    }
    assert_eq!(fs::read(&outside).unwrap(), b"unchanged");
}

#[test]
fn untrusted_or_unavailable_locks_leave_readable_unmarked_copies() {
    let t = Temp::new();
    for local in [false, true] {
        let root = t.leaf();
        let copy = Materialized::create(&root, &t.0).unwrap();
        let copy = copy
            .publish(marker(&root), local, |_| {
                assert!(local);
                Err(TryLockError::Error(io::ErrorKind::Unsupported.into()))
            })
            .unwrap();
        copy.place("file", b"ok", 0o444).unwrap();
        assert!(!root.join(marker(&root)).exists());
        t.sweep();
        assert_eq!(fs::read(root.join("file")).unwrap(), b"ok");
        copy.remove().unwrap();
        assert!(!root.exists());
    }
    let root = t.leaf();
    let copy = Materialized::create(&root, &t.0).unwrap();
    let holder = File::open(&root).unwrap();
    exclusive(&holder).unwrap();
    assert!(copy.publish(marker(&root), true, exclusive).is_err());
    assert!(root.is_dir() && !root.join(marker(&root)).exists());
}

#[test]
fn interrupted_removal_keeps_the_marker_until_retry() {
    let t = Temp::new();
    if ran_in_child(&t, "interrupted_removal_keeps_the_marker_until_retry") {
        return;
    }
    let root = t.marked();
    let deep = root.join("deep");
    fs::create_dir_all(deep.join("sub/".repeat(65))).unwrap();
    t.sweep();
    assert!(root.join(marker(&root)).is_file());
    fs::remove_dir_all(deep).unwrap();
    t.sweep();
    assert!(!root.exists());
}

#[test]
fn foreign_devices_are_refused() {
    let t = Temp::new();
    let root = t.marked();
    let dir = File::open(&root).unwrap();
    let mut stat = named(&dir, OsStr::new(&marker(&root))).unwrap();
    let leaf = fstat(&dir).unwrap();
    assert!(marker_valid(&stat, &leaf));
    stat.st_dev ^= 1;
    assert!(!marker_valid(&stat, &leaf));
}

#[test]
fn lock_ends_at_last_close_even_while_an_exec_child_lives() {
    use rustix::io::{FdFlags, fcntl_getfd};
    let t = Temp::new();
    if ran_in_child(&t, "lock_ends_at_last_close_even_while_an_exec_child_lives") {
        return;
    }
    let root = t.leaf();
    create(&root, &t.0, std::iter::empty()).unwrap();
    let copy = store_work::placement(&root).unwrap();
    for fd in [&copy.parent, &copy.dir, &copy.dir.try_clone().unwrap()] {
        assert!(fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC));
    }
    let mut child = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.as_mut().unwrap(), "ready").unwrap();
    let mut reply = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut reply)
        .unwrap();
    assert_eq!(reply, "ready\n");
    // Simulate termination during a placement, which leaves the marked tree.
    assert!(discard_materialized(&root).is_err());
    drop(copy);
    t.sweep();
    let removed = !root.exists();
    assert!(child.wait().unwrap().success());
    assert!(removed);
}

// A concurrent fork in another test can briefly hold our lock until exec.
// Isolate tests of immediate release, process-wide umask and signal cleanup.
fn ran_in_child(t: &Temp, test: &str) -> bool {
    if std::env::current_dir()
        .unwrap()
        .ends_with("isolated-sweep-test")
    {
        return false;
    }
    let cwd = t.0.join("isolated-sweep-test");
    fs::create_dir(&cwd).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .current_dir(cwd)
        .args(["--exact", &format!("materialized::tests::{test}")])
        .output()
        .unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{out:?}"
    );
    true
}

#[test]
fn signal_drain_during_placement_and_restrictive_umask() {
    let t = Temp::new();
    if ran_in_child(&t, "signal_drain_during_placement_and_restrictive_umask") {
        return;
    }
    chmod(&t.0, 0o3777);
    let closed = t.leaf();
    let old = rustix::process::umask(Mode::from_raw_mode(0o777));
    let attempt = Materialized::create(&closed, &t.0);
    rustix::process::umask(old);
    match attempt {
        // A privileged reader can open even a mode-0000 directory.
        Ok(copy) => copy.remove().unwrap(),
        Err(_) => {
            assert_eq!(
                fs::metadata(&closed).unwrap().permissions().mode() & 0o777,
                0
            );
            chmod(&closed, 0o700);
            assert!(fs::read_dir(&closed).unwrap().next().is_none());
        }
    }
    let root = t.leaf();
    let old = rustix::process::umask(Mode::from_raw_mode(0o277));
    create(&root, &t.0, std::iter::empty()).unwrap();
    rustix::process::umask(old);
    chmod(&root, 0o2700);
    let idle = t.leaf();
    create(&idle, &t.0, std::iter::empty()).unwrap();
    let barrier = Barrier::new(2);
    thread::scope(|scope| {
        let signal = scope.spawn(|| {
            barrier.wait();
            store_work::discard_materialized_on_exit();
        });
        let active = store_work::placement(&root).unwrap();
        barrier.wait();
        signal.join().unwrap();
        assert!(!idle.exists());
        assert!(store_work::placement(&root).is_err());
        active.place("child/node", b"data", 0o444).unwrap();
        t.sweep();
        assert!(root.join("child/node").exists());
    });
    t.sweep();
    assert!(!root.exists());
}
