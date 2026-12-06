use std::path::PathBuf;

use super::*;

fn repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mdkg-migrate-gitops-{name}-{}",
        mdkg_format::Uuid7::now()
    ));
    crate::test_git::init(&dir, "main");
    let dir = std::fs::canonicalize(&dir).expect("canonical");
    git(&dir, &["commit", "--allow-empty", "-q", "-m", "base"]);
    dir
}

/// Runs git, as a named author for commits.
fn git(dir: &Path, args: &[&str]) {
    let mut all = vec![
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
    ];
    all.extend_from_slice(args);
    run(dir, &all, None).unwrap_or_else(|e| panic!("git {args:?}: {e}"));
}

/// A remote-tracking branch counts and a remote's symbolic `HEAD` doesn't,
/// a real local branch named `feat/HEAD` counts, and the branch HEAD is on
/// counts only once HEAD is detached.
#[test]
fn only_real_branches_other_than_head_s_have_the_commit() {
    let dir = repo("branches");
    let commit = head(&dir).expect("head");
    assert!(other_branches_with(&dir, &commit).expect("none").is_empty());

    git(&dir, &["branch", "feat/HEAD", &commit]);
    git(&dir, &["branch", "topic", &commit]);
    git(&dir, &["update-ref", "refs/remotes/origin/main", &commit]);
    git(
        &dir,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let listed = other_branches_with(&dir, &commit).expect("listed");
    assert_eq!(
        listed,
        [
            "refs/heads/feat/HEAD",
            "refs/heads/topic",
            "refs/remotes/origin/main",
        ]
    );

    // Detached, every branch with the commit is another branch.
    git(&dir, &["checkout", "-q", "--detach"]);
    let listed = other_branches_with(&dir, &commit).expect("detached");
    assert_eq!(
        listed,
        [
            "refs/heads/feat/HEAD",
            "refs/heads/main",
            "refs/heads/topic",
            "refs/remotes/origin/main",
        ]
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A branch without the commit (made before it) isn't listed.
#[test]
fn a_branch_from_before_the_commit_is_not_listed() {
    let dir = repo("before");
    git(&dir, &["branch", "old"]);
    git(&dir, &["commit", "--allow-empty", "-q", "-m", "migration"]);
    let commit = head(&dir).expect("head");
    git(&dir, &["branch", "new"]);
    assert_eq!(
        other_branches_with(&dir, &commit).expect("listed"),
        ["refs/heads/new"]
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A tracked path that isn't UTF-8 is set apart, never decoded lossily
/// into the paths the migration reads.
#[cfg(unix)]
#[test]
fn a_tracked_path_that_isn_t_utf8_is_set_apart() {
    use std::os::unix::ffi::OsStrExt;
    let dir = repo("tracked");
    let folder = dir.join(".mdkg/archive/a");
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join("a.md"), "x\n").expect("sidecar");
    let odd = std::ffi::OsStr::from_bytes(b"caf\xe9.zip");
    let odd_on_disk = match std::fs::write(folder.join(odd), "x\n") {
        Ok(()) => true,
        Err(e)
            if e.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error())
                || matches!(
                    e.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
                ) =>
        {
            false
        }
        Err(e) => panic!("create non-UTF-8 path: {e}"),
    };
    git(&dir, &["add", "-A"]);
    if !odd_on_disk {
        // `tracked` reads the index, which accepts the raw bytes even on a
        // filesystem (or in a sandbox) that refuses the name on disk.
        let oid =
            line(run(&dir, &["rev-parse", ":.mdkg/archive/a/a.md"], None).expect("staged blob"))
                .expect("blob id");
        let mut entry = format!("100644 {oid}\t.mdkg/archive/a/").into_bytes();
        entry.extend_from_slice(odd.as_bytes());
        entry.push(0);
        run(&dir, &["update-index", "-z", "--index-info"], Some(&entry)).expect("stage raw path");
    }
    let (paths, undecodable) = tracked(&dir).expect("tracked");
    assert_eq!(paths, [".mdkg/archive/a/a.md"]);
    assert_eq!(undecodable, [".mdkg/archive/a/caf\u{fffd}.zip"]);
    std::fs::remove_dir_all(&dir).ok();
}
