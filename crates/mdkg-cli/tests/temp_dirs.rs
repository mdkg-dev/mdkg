//! Fixture allocation must preserve existing candidates and isolate callers.

#[path = "common/temp.rs"]
mod temp;

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

#[test]
fn existing_directory_and_file_are_preserved() {
    let parent = Scratch(temp::dir("mdkg-temp-collision"));
    let first = temp::create_in(&parent.0, "candidate", &AtomicU64::new(0)).unwrap();
    fs::write(first.join("sentinel"), "owned by another fixture").unwrap();
    let second = parent.0.join(format!("candidate-{}-1", std::process::id()));
    fs::write(&second, "also occupied").unwrap();
    let reserved = temp::create_in(&parent.0, "candidate", &AtomicU64::new(0)).unwrap();
    assert_ne!(reserved.as_path(), first.as_path());
    assert_ne!(reserved.as_path(), second);
    assert!(reserved.is_dir());
    assert_eq!(
        fs::read_to_string(first.join("sentinel")).unwrap(),
        "owned by another fixture"
    );
    assert_eq!(fs::read_to_string(second).unwrap(), "also occupied");
}

#[test]
fn parallel_callers_own_distinct_directories() {
    // Each of the 64 live fixtures holds two descriptors. Leave room for
    // the harness and teardown under launchd's soft limit of 256.
    const CALLERS: usize = 16;
    const PER_CALLER: usize = 4;
    let dirs: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..CALLERS)
            .map(|_| {
                scope.spawn(|| {
                    (0..PER_CALLER)
                        .map(|_| Scratch(temp::dir("mdkg-temp-parallel")))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    let unique: HashSet<_> = dirs.iter().map(|d| d.0.as_path()).collect();
    assert_eq!(unique.len(), CALLERS * PER_CALLER);
    assert!(dirs.iter().all(|d| d.0.is_dir()));
}

#[test]
fn allocation_rolls_back_after_child_open_hits_the_descriptor_limit() {
    use rustix::io::Errno;
    use rustix::process::{Resource, getrlimit, setrlimit};

    const CHILD: &str = "MDKG_TEST_TEMP_DIRS_NOFILE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // The descriptor limit is process-wide. Change it only in this child.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "allocation_rolls_back_after_child_open_hits_the_descriptor_limit",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run isolated descriptor-limit test");
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let parent = Scratch(temp::dir("mdkg-temp-open-failure"));
    let mut limit = getrlimit(Resource::Nofile);
    limit.current = Some(limit.current.unwrap_or(32).min(32));
    setrlimit(Resource::Nofile, limit).expect("lower child descriptor limit");
    let source = fs::File::open(&parent.0).unwrap();
    let mut held = Vec::new();
    let exhausted = loop {
        match source.try_clone() {
            Ok(fd) => held.push(fd),
            Err(error) => break error,
        }
    };
    assert_eq!(exhausted.raw_os_error(), Some(Errno::MFILE.raw_os_error()));
    // The allocator can open the parent and mkdirat, then runs out of fds.
    drop(held.pop().expect("one slot for the allocator's parent"));
    let next = AtomicU64::new(0);
    let error = temp::create_in(&parent.0, "candidate", &next).unwrap_err();
    drop(held);
    assert_eq!(next.load(Ordering::Relaxed), 1);
    assert_eq!(error.raw_os_error(), Some(Errno::MFILE.raw_os_error()));
    assert!(fs::read_dir(&parent.0).unwrap().next().is_none());
}

#[test]
fn non_collision_errors_are_returned() {
    let parent = Scratch(temp::dir("mdkg-temp-error"));
    let error =
        temp::create_in(&parent.0.join("missing"), "candidate", &AtomicU64::new(0)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn cleanup_removes_read_only_graph_cache() {
    let scratch = Scratch(temp::dir("mdkg-temp-cache"));
    let cache = scratch.0.join(".git/mdkg/graph/cache");
    let nested = cache.join(".mdkg");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("node.md"), "node").unwrap();
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
    let root = scratch.0.clone();
    drop(scratch);
    assert!(!root.try_exists().unwrap(), "left {}", root.display());
}

#[test]
fn cleanup_preserves_external_links() {
    let outside = Scratch(temp::dir("mdkg-temp-sentinel"));
    let file = outside.0.join("sentinel");
    fs::write(&file, "keep").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&outside.0, fs::Permissions::from_mode(0o555)).unwrap();

    let scratch = Scratch(temp::dir("mdkg-temp-links"));
    symlink(&outside.0, scratch.0.join("dir-link")).unwrap();
    symlink(&file, scratch.0.join("file-link")).unwrap();
    symlink("missing", scratch.0.join("dangling")).unwrap();
    fs::hard_link(&file, scratch.0.join("hard-link")).unwrap();
    let root = scratch.0.clone();
    drop(scratch);

    assert!(!root.try_exists().unwrap());
    assert_eq!(
        fs::metadata(&outside.0).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o444
    );
    assert_eq!(fs::read_to_string(file).unwrap(), "keep");
}

#[test]
fn cleanup_failure_names_the_fixture() {
    let parent = Scratch(temp::dir("mdkg-temp-failure"));
    let outside = Scratch(temp::dir("mdkg-temp-untouched"));
    fs::write(outside.0.join("sentinel"), "keep").unwrap();
    let fixture = Scratch(temp::create_in(&parent.0, "fixture", &AtomicU64::new(0)).unwrap());
    let saved = parent.0.join("saved");
    fs::rename(&fixture.0, &saved).unwrap();
    symlink(&outside.0, &fixture.0).unwrap();
    let error = std::panic::catch_unwind(|| fixture.0.cleanup());
    fs::remove_file(&fixture.0).unwrap();
    fs::rename(&saved, &fixture.0).unwrap();
    let error = error.expect_err("a symlink cannot replace a fixture directory");
    let message = error.downcast_ref::<String>().unwrap();
    assert!(message.contains(fixture.0.to_str().unwrap()), "{message}");
    assert_eq!(
        fs::read_to_string(outside.0.join("sentinel")).unwrap(),
        "keep"
    );
}

#[test]
fn cleanup_refuses_a_link_in_the_fixture_parent() {
    let parent = Scratch(temp::dir("mdkg-temp-parent"));
    let outside = Scratch(temp::dir("mdkg-temp-outside"));
    fs::create_dir(outside.0.join("fixture")).unwrap();
    let sentinel = outside.0.join("fixture/sentinel");
    fs::write(&sentinel, "keep").unwrap();
    symlink(&outside.0, parent.0.join("link")).unwrap();
    let path = parent.0.join("link/fixture");
    assert!(std::panic::catch_unwind(|| parent.0.cleanup_inside(&path)).is_err());
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
}

#[test]
fn cleanup_refuses_a_real_sibling_fixture() {
    let owner = Scratch(temp::dir("mdkg-temp-owner"));
    let sibling = Scratch(temp::dir("mdkg-temp-sibling"));
    let sentinel = sibling.0.join("sentinel");
    fs::write(&sentinel, "keep").unwrap();
    fs::set_permissions(&sibling.0, fs::Permissions::from_mode(0o555)).unwrap();

    let error = std::panic::catch_unwind(|| owner.0.cleanup_inside(&sibling.0));
    assert!(error.is_err(), "accepted a sibling fixture");
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
    assert_eq!(
        fs::metadata(&sibling.0).unwrap().permissions().mode() & 0o777,
        0o555
    );
}

#[test]
fn cleanup_uses_the_explicit_allocation_parent() {
    let parent = Scratch(temp::dir("mdkg-temp-allocation-parent"));
    let alias = parent.0.join("alias");
    let actual = parent.0.join("actual");
    fs::create_dir(&actual).unwrap();
    symlink(&actual, &alias).unwrap();
    let fixture = Scratch(temp::create_in(&alias, "staging", &AtomicU64::new(0)).unwrap());
    let staging = actual.join(fixture.0.file_name().unwrap());
    fs::write(staging.join("generated"), b"fixture").unwrap();
    drop(fixture);
    assert!(!staging.try_exists().unwrap());
    assert!(actual.is_dir());
}
