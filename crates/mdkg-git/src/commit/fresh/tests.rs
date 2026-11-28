use std::os::fd::AsFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;

/// The commit and tree git itself wrote for [`v1`], recorded once on
/// 2026-11-25 (git 2.50: `git init -b main`, `git add -A`, then a commit
/// with `-m` given [`MESSAGE`] without its line feed), with
/// GIT_AUTHOR_NAME and GIT_COMMITTER_NAME set to `mdkg CI`,
/// GIT_AUTHOR_EMAIL and GIT_COMMITTER_EMAIL to `ci@mdkg.invalid`, and both
/// dates to [`SECONDS`] at `+0000`.
const GIT_COMMIT: &str = "9870ae6f906a3b64d774218da2ed9a8e198d2312";
const GIT_TREE: &str = "9e30f8525ddb52e612ac8d0f0280c017951b1d46";
const SECONDS: i64 = 1_700_000_000;
const MESSAGE: &str = "CI-like export of 0123456789abcdef0123456789abcdef01234567\n";

fn ident() -> Ident {
    Ident {
        name: "mdkg CI".into(),
        email: "ci@mdkg.invalid".into(),
        offset_minutes: 0,
        reflog_seconds: None,
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mdkg-fresh-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir.canonicalize().unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The spec vector V1's tree (docs/design/xcheck.md §6.1).
fn v1(top: &Path) -> Vec<(&'static str, bool)> {
    std::fs::create_dir_all(top.join("bin")).unwrap();
    std::fs::create_dir_all(top.join("src")).unwrap();
    std::fs::write(top.join("README.md"), b"hello\n").unwrap();
    std::fs::write(top.join("bin/tool"), b"tool\n").unwrap();
    std::fs::set_permissions(top.join("bin/tool"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(top.join("src/a.rs"), b"").unwrap();
    vec![
        ("README.md", false),
        ("bin/tool", true),
        ("src/a.rs", false),
    ]
}

fn held(top: &Path) -> OwnedFd {
    rustix::fs::openat(rustix::fs::CWD, top, FOLDER, Mode::empty()).unwrap()
}

/// `files` staged from their bytes and `lstat`s, then committed.
fn commit_all(top: &Path, files: &[(&str, bool)]) -> (Fresh, String) {
    let fd = held(top);
    let mut fresh = init(top, fd.as_fd()).unwrap();
    for (path, executable) in files {
        let bytes = std::fs::read(top.join(path)).unwrap();
        let stat =
            rustix::fs::statat(rustix::fs::CWD, top.join(path), AtFlags::SYMLINK_NOFOLLOW).unwrap();
        fresh
            .add(path.as_bytes(), *executable, &bytes, &stat)
            .unwrap();
    }
    let id = fresh.commit(&ident(), SECONDS, MESSAGE).unwrap();
    (fresh, id)
}

/// git's own answer in `top`, with no user or system config.
fn git(top: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", top)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(top)
        .args(args)
        .output()
        .unwrap()
}

/// The commit is the one git writes for the same tree, identity, time and
/// message, and git's fsck and status find nothing to report (root's D2
/// (a) on task-01a21113-30d6). No git starts while it is written.
#[test]
fn a_fresh_commit_is_the_one_git_writes_and_git_accepts_it() {
    let scratch = Scratch::new("v1");
    let files = v1(&scratch.0);
    let before = crate::git_runs();
    let (fresh, id) = crate::children::without_spawn(|| commit_all(&scratch.0, &files)).unwrap();
    assert_eq!(crate::git_runs(), before);
    assert_eq!(id, GIT_COMMIT);
    drop(fresh);
    let git_dir = scratch.0.join(".git");
    for absent in ["hooks", "description", "info", "logs"] {
        assert!(!git_dir.join(absent).exists(), "{absent}");
    }
    assert_eq!(
        std::fs::read(git_dir.join("HEAD")).unwrap(),
        b"ref: refs/heads/main\n"
    );
    assert_eq!(
        std::fs::read_to_string(git_dir.join("refs/heads/main")).unwrap(),
        format!("{GIT_COMMIT}\n")
    );

    let fsck = git(&scratch.0, &["fsck", "--strict", "--no-dangling"]);
    assert!(fsck.status.success(), "{fsck:?}");
    assert!(fsck.stdout.is_empty() && fsck.stderr.is_empty(), "{fsck:?}");
    let status = git(
        &scratch.0,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    assert!(status.status.success(), "{status:?}");
    assert!(
        status.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
    let tree = git(&scratch.0, &["rev-parse", "HEAD^{tree}"]);
    assert_eq!(String::from_utf8_lossy(&tree.stdout).trim(), GIT_TREE);
    let modes = git(&scratch.0, &["ls-files", "--stage"]);
    let modes = String::from_utf8_lossy(&modes.stdout);
    assert!(
        modes.contains("100755 ") && modes.contains("\tbin/tool"),
        "{modes}"
    );
    // The index's stat data is what was staged, so git reads no file again.
    let diff = git(&scratch.0, &["diff-files", "--quiet"]);
    assert!(diff.status.success(), "{diff:?}");
}

/// A `.git` already there, even a link, is refused and left as it was.
#[test]
fn an_existing_git_is_refused_and_left_alone() {
    let scratch = Scratch::new("exists");
    v1(&scratch.0);
    let git_dir = scratch.0.join(".git");
    std::fs::create_dir(&git_dir).unwrap();
    std::fs::write(git_dir.join("keep"), b"theirs").unwrap();
    let fd = held(&scratch.0);
    let err = init(&scratch.0, fd.as_fd()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
    assert_eq!(std::fs::read(git_dir.join("keep")).unwrap(), b"theirs");
    assert_eq!(std::fs::read_dir(&git_dir).unwrap().count(), 1);

    std::fs::remove_dir_all(&git_dir).unwrap();
    let elsewhere = Scratch::new("elsewhere");
    std::os::unix::fs::symlink(&elsewhere.0, &git_dir).unwrap();
    let err = init(&scratch.0, fd.as_fd()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
    assert_eq!(std::fs::read_dir(&elsewhere.0).unwrap().count(), 0);
}

/// `remove` takes back only the `.git` it made.
#[test]
fn remove_takes_back_only_its_own_git() {
    let scratch = Scratch::new("remove");
    let files = v1(&scratch.0);
    let (fresh, _) = commit_all(&scratch.0, &files);
    assert!(fresh.remove().unwrap());
    assert!(!scratch.0.join(".git").exists());

    let (fresh, _) = commit_all(&scratch.0, &files);
    let git_dir = scratch.0.join(".git");
    std::fs::rename(&git_dir, scratch.0.join("moved")).unwrap();
    std::fs::create_dir(&git_dir).unwrap();
    assert!(!fresh.remove().unwrap());
    assert!(git_dir.is_dir() && scratch.0.join("moved/HEAD").is_file());
}

/// Files are staged once each, in git's order, and a commit needs one.
#[test]
fn staging_out_of_order_or_empty_is_refused() {
    let scratch = Scratch::new("order");
    v1(&scratch.0);
    let fd = held(&scratch.0);
    let mut fresh = init(&scratch.0, fd.as_fd()).unwrap();
    assert!(fresh.commit(&ident(), SECONDS, MESSAGE).is_err());
    let stat = rustix::fs::fstat(&fd).unwrap();
    fresh.add(b"b", false, b"", &stat).unwrap();
    assert!(fresh.add(b"a", false, b"", &stat).is_err());
    assert!(fresh.add(b"b", false, b"", &stat).is_err());
    let odd = Ident {
        name: "<odd>".into(),
        ..ident()
    };
    assert!(fresh.commit(&odd, SECONDS, MESSAGE).is_err());
}

/// Every name git's fsck refuses as `.git` in any form (`hasDotgit`), and
/// names it accepts (review 1 F3), after git's `is_hfs_dotgit` and
/// `is_ntfs_dotgit` rules.
#[test]
fn git_protected_names_are_the_ones_git_refuses() {
    for name in [
        ".git",
        ".GIT",
        ".Git",
        "git~1",
        "GIT~1",
        ".git.",
        ".git ",
        ".git. . ",
        "git~1.",
        ".git:$INDEX_ALLOCATION",
        "git~1:stream",
        ".git\\x",
        "x\\.git",
        ".g\u{200C}it",
        "\u{FEFF}.git",
        ".git\u{206F}",
        ".GI\u{202A}T",
        ".",
        "..",
        "",
    ] {
        assert!(git_protected(name.as_bytes()), "{name:?}");
    }
    for name in [
        ".gitignore",
        ".gitattributes",
        ".gitmodules",
        "git",
        "git~2",
        ".git.x",
        ".git-x",
        ".gitx",
        "a.git",
        "git~10",
        ".g it",
        "\u{200B}.git",
    ] {
        assert!(!git_protected(name.as_bytes()), "{name:?}");
    }
    assert!(!git_protected(b".git\xff"));
    // `add` refuses them in any component, before writing anything.
    let scratch = Scratch::new("protected");
    v1(&scratch.0);
    let fd = held(&scratch.0);
    let mut fresh = init(&scratch.0, fd.as_fd()).unwrap();
    let stat = rustix::fs::fstat(&fd).unwrap();
    let err = fresh.add(b"src/git~1/x", false, b"", &stat).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    let objects = scratch.0.join(".git/objects");
    assert_eq!(
        std::fs::read_dir(&objects).unwrap().count(),
        2,
        "only info and pack"
    );
}

/// A failure after the claim takes back the `.git` it made, so a retry
/// can claim it again (review 1 F6).
#[test]
fn a_failed_layout_leaves_no_git() {
    let scratch = Scratch::new("layout");
    v1(&scratch.0);
    let fd = held(&scratch.0);
    LAYOUT_FAILS.with(|f| f.set(true));
    let err = init(&scratch.0, fd.as_fd()).unwrap_err();
    LAYOUT_FAILS.with(|f| f.set(false));
    assert!(err.to_string().contains("layout"), "{err}");
    assert!(std::fs::symlink_metadata(scratch.0.join(".git")).is_err());
    init(&scratch.0, fd.as_fd()).unwrap();
}

/// The index's 32-bit stat fields, from a real `fstat` on any platform
/// (wave rc1-w4: Linux's `_nsec` fields are `u64`, macOS's `i64`). Times
/// and sizes that don't fit are refused naming the file and field, before
/// any blob is written; a 64-bit inode keeps git's low 32 bits.
#[test]
fn stat_fields_that_overflow_the_index_are_refused_not_cut() {
    let scratch = Scratch::new("stat");
    let top = &scratch.0;
    std::fs::write(top.join("a"), b"a\n").unwrap();
    let file = std::fs::File::open(top.join("a")).unwrap();
    let real = rustix::fs::fstat(&file).unwrap();

    let kept = index_stat(b"a", &real).unwrap();
    assert_eq!(kept.size, 2);
    let mut wide = real;
    wide.st_ino = (1 << 40) + 5;
    assert_eq!(index_stat(b"a", &wide).unwrap().ino, 5);

    let mut before_1970 = real;
    before_1970.st_mtime = -1;
    let mut too_big = real;
    too_big.st_size = 1 << 32;
    for (stat, field) in [(before_1970, "mtime"), (too_big, "size")] {
        let e = index_stat(b"a", &stat).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            e.to_string(),
            format!("a: its {field} doesn't fit the index's 32-bit field")
        );
    }

    let mut fresh = init(top, held(top).as_fd()).unwrap();
    let e = fresh.add(b"a", false, b"a\n", &too_big).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    let objects = top.join(".git/objects");
    let loose = std::fs::read_dir(&objects)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().len() == 2)
        .count();
    assert_eq!(loose, 0, "a refused file wrote no blob");
}
