//! Each named-path commit is compared with `git commit -- <file>...` made
//! on a twin repository: the same tree, the same index, the same status
//! after it, and a repository `git fsck` passes. Then the contract
//! KCOMMITCAS adds (B0 §6): the expected head binds repository, worktree,
//! branch and commit; every named operation reaches the check; three
//! outcomes by type; and `settle` after a crash.

use super::*;
use crate::plumbing::{
    AFTER_RELEASE, FAIL_CLEANUP, FAIL_SWAP, FailSwap, LOCKS_AT_ROLLBACK, SHORT_WRITE,
};
use std::process::Command;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn run(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = run(dir, args);
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn ident() -> Ident {
    Ident {
        name: "Graph Test".into(),
        email: "graph@example.invalid".into(),
        offset_minutes: 60,
        reflog_seconds: None,
    }
}

/// A repository whose linked worktree `wt` is on the branch `mdkg-graph`,
/// with nodes, a config and a code file committed. Every commit is dated,
/// so two fixtures of one format are the same commits. The main worktree
/// is on `main`, at the same tip.
fn fixture(format: &str, name: &str) -> (Scratch, PathBuf) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("mdkg-git-commit-{}-{n}-{name}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).unwrap();
    let scratch = Scratch(root.clone());
    let main = root.join("main");
    std::fs::create_dir(&main).unwrap();
    ok(
        &main,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ],
    );
    for (path, text) in [
        (".mdkg/work/a.md", "a\n"),
        (".mdkg/work/b.md", "b\n"),
        (".mdkg/design/only.md", "only\n"),
        (".mdkg/config.json", "{}\n"),
        ("src/x.rs", "fn x() {}\n"),
    ] {
        let file = main.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    ok(&main, &["add", "-A"]);
    ok(&main, &["commit", "-q", "-m", "start"]);
    ok(
        &main,
        &["worktree", "add", "-q", "-b", "mdkg-graph", "../wt"],
    );
    (scratch, root.join("wt"))
}

/// `git commit -- <names>` in `dir`.
fn git_commit(dir: &Path, names: &[&str]) {
    let mut args = vec!["commit", "-q", "--no-verify", "-m", "by git", "--"];
    args.extend(names);
    ok(dir, &args);
}

/// Each name as a write, or a delete when nothing is on disk there: what
/// `git commit -- <names>` does with them.
fn ops(dir: &Path, names: &[&str]) -> Vec<Named> {
    names
        .iter()
        .map(|name| Named {
            path: PathBuf::from(name),
            op: if std::fs::symlink_metadata(dir.join(name)).is_ok() {
                Op::Write
            } else {
                Op::Delete
            },
        })
        .collect()
}

/// A commit of `named` at the head `expected`, with `check`.
fn commit_with(
    dir: &Path,
    expected: &ExpectedHead,
    named: &[Named],
    message: &str,
    check: &mut Check<'_>,
) -> Result<Committed, Stopped> {
    let request = Request {
        expected,
        named,
        message,
        ident: &ident(),
        max_bytes: u64::MAX,
        require_changed_tree: false,
    };
    commit_at(dir, &request, check, &mut |_| Ok(()))
}

/// A commit of `names` at the head the worktree is on now, every named
/// operation allowed.
fn ours(dir: &Path, names: &[&str]) -> Result<Committed, Stopped> {
    let expected = expected_head(dir)?;
    commit_with(dir, &expected, &ops(dir, names), "by mdkg\n", &mut |_| {
        Ok(())
    })
}

/// What can be compared between the twins: HEAD's tree, the index and
/// the status.
fn state(dir: &Path) -> (String, String, String) {
    (
        ok(dir, &["rev-parse", "HEAD^{tree}"]),
        ok(dir, &["ls-files", "-s"]),
        ok(dir, &["status", "--porcelain=v1", "--untracked-files=all"]),
    )
}

/// Every file under the repository's common folder (refs, logs, every
/// worktree's HEAD and index, objects), by its path, with its bytes.
fn git_files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(at: &Path, base: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            if meta.is_dir() {
                walk(&path, base, out);
            } else if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.insert(rel, target.into_os_string().into_encoded_bytes());
            } else {
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    let common = checkout_for(dir).unwrap().common;
    let mut out = BTreeMap::new();
    walk(&common, &common, &mut out);
    out
}

/// Applies the same edits to both twins.
fn edit(dirs: [&Path; 2], f: impl Fn(&Path)) {
    for dir in dirs {
        f(dir);
    }
}

fn refused(result: Result<Committed, Stopped>) -> String {
    match result {
        Err(Stopped::Refused(e)) => e.to_string(),
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn a_named_path_commit_is_the_one_git_commits() {
    for format in ["sha1", "sha256"] {
        let (_a, ours_dir) = fixture(format, "ours");
        let (_b, git_dir) = fixture(format, "git");
        let before = ok(&ours_dir, &["rev-parse", "HEAD"]);
        assert_eq!(before, ok(&git_dir, &["rev-parse", "HEAD"]));
        edit([&ours_dir, &git_dir], |d| {
            // Changed, new in a new folder, deleted (leaving its folder
            // empty), made executable, and an unnamed change left alone.
            std::fs::write(d.join(".mdkg/work/a.md"), "a, edited\n").unwrap();
            std::fs::create_dir_all(d.join(".mdkg/new")).unwrap();
            std::fs::write(d.join(".mdkg/new/c.md"), "c\n").unwrap();
            std::fs::remove_file(d.join(".mdkg/design/only.md")).unwrap();
            let b = d.join(".mdkg/work/b.md");
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(d.join("src/x.rs"), "fn y() {}\n").unwrap();
            std::fs::write(d.join(".mdkg/untracked.md"), "u\n").unwrap();
        });
        // git can't name a file it doesn't know yet without adding it.
        ok(&git_dir, &["add", "--", ".mdkg/new/c.md"]);
        let names = [
            ".mdkg/work/a.md",
            ".mdkg/new/c.md",
            ".mdkg/design/only.md",
            ".mdkg/work/b.md",
        ];
        let made = ours(&ours_dir, &names).expect("committed");
        git_commit(&git_dir, &names);
        let commit = made.commit.expect("a commit");
        assert_eq!(made.parent, before);
        assert_eq!(made.branch, "refs/heads/mdkg-graph");
        assert_eq!(made.tree, ok(&ours_dir, &["rev-parse", "HEAD^{tree}"]));
        assert_eq!(ok(&ours_dir, &["rev-parse", "HEAD"]), commit);
        assert_eq!(ok(&ours_dir, &["rev-parse", "HEAD^"]), before);
        assert_eq!(state(&ours_dir), state(&git_dir), "{format}");
        let (.., status) = state(&ours_dir);
        // `ok` trims the first line's leading space: " M src/x.rs".
        assert_eq!(status, "M src/x.rs\n?? .mdkg/untracked.md");
        assert_eq!(
            ok(&ours_dir, &["log", "-1", "--format=%an <%ae>%n%B"]),
            "Graph Test <graph@example.invalid>\nby mdkg"
        );
        assert_eq!(ok(&ours_dir, &["fsck", "--strict", "--no-dangling"]), "");
        // Nothing left to commit: no commit, nothing changed. The deleted
        // file is in neither HEAD nor the index now, so naming it again is
        // refused, as git refuses a path that matches nothing.
        let present = [".mdkg/work/a.md", ".mdkg/new/c.md", ".mdkg/work/b.md"];
        let again = ours(&ours_dir, &present).expect("committed");
        assert_eq!(again.commit, None);
        assert_eq!(again.tree, made.tree);
        assert_eq!(ok(&ours_dir, &["rev-parse", "HEAD"]), commit);
    }
}

#[test]
fn a_staged_change_to_a_named_file_is_replaced_by_its_worktree_copy() {
    let (_a, ours_dir) = fixture("sha1", "ours");
    let (_b, git_dir) = fixture("sha1", "git");
    edit([&ours_dir, &git_dir], |d| {
        std::fs::write(d.join(".mdkg/work/a.md"), "staged\n").unwrap();
        ok(d, &["add", "--", ".mdkg/work/a.md"]);
        std::fs::write(d.join(".mdkg/work/a.md"), "a\n").unwrap();
    });
    // The worktree copy is HEAD's: only the index changes, no commit.
    let made = ours(&ours_dir, &[".mdkg/work/a.md"]).expect("committed");
    assert_eq!(made.commit, None);
    ok(&git_dir, &["reset", "-q", "--", ".mdkg/work/a.md"]);
    assert_eq!(state(&ours_dir), state(&git_dir));
    assert_eq!(
        ok(
            &ours_dir,
            &["status", "--porcelain=v1", "--untracked-files=all"]
        ),
        ""
    );
}

#[test]
fn refusals_change_nothing() {
    let (_a, dir) = fixture("sha1", "ours");
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let before = state(&dir);
    let head = ok(&dir, &["rev-parse", "HEAD"]);
    let refuses = |names: &[&str], says: &str| {
        let e = refused(ours(&dir, names));
        assert!(e.contains(says), "{names:?}: {e}");
        assert_eq!(state(&dir), before);
        assert_eq!(ok(&dir, &["rev-parse", "HEAD"]), head);
    };
    refuses(&[".mdkg/work/none.md"], "matches no file");
    std::fs::create_dir(dir.join(".mdkg/folder")).unwrap();
    refuses(&[".mdkg/folder"], "is not a file");
    // git's index lock taken.
    let git_dir = PathBuf::from(ok(&dir, &["rev-parse", "--absolute-git-dir"]));
    let lock = git_dir.join("index.lock");
    std::fs::write(&lock, "").unwrap();
    refuses(&[".mdkg/work/a.md"], "index.lock is taken");
    std::fs::remove_file(&lock).unwrap();
    // A detached HEAD.
    ok(&dir, &["checkout", "-q", "--detach"]);
    refuses(&[".mdkg/work/a.md"], "detached");
    ok(&dir, &["checkout", "-q", "mdkg-graph"]);
    assert_eq!(state(&dir), before);
}

/// R5: each layout the module lists as one it doesn't write returns the
/// typed `Unsupported`, with nothing changed, never a hand-off to git.
#[test]
fn each_unsupported_layout_returns_unsupported_and_changes_nothing() {
    type Setup = fn(&Path);
    let cases: [(&str, Setup, &[&str]); 10] = [
        // F7: the reader dissolves the link; the split is seen first.
        (
            "a split index",
            |d| {
                ok(d, &["update-index", "--split-index"]);
            },
            &[".mdkg/work/a.md"],
        ),
        // F8: a staged file where the named path's folder now is.
        (
            "a staged file where a folder above goes",
            |d| {
                std::fs::write(d.join(".mdkg/new"), "file\n").unwrap();
                ok(d, &["add", "--", ".mdkg/new"]);
                std::fs::remove_file(d.join(".mdkg/new")).unwrap();
                std::fs::create_dir(d.join(".mdkg/new")).unwrap();
                std::fs::write(d.join(".mdkg/new/c.md"), "c\n").unwrap();
            },
            &[".mdkg/new/c.md"],
        ),
        // F8: HEAD's file where the named path's folder now is.
        (
            "HEAD's file where a folder above goes",
            |d| {
                std::fs::remove_file(d.join(".mdkg/config.json")).unwrap();
                std::fs::create_dir(d.join(".mdkg/config.json")).unwrap();
                std::fs::write(d.join(".mdkg/config.json/x.md"), "x\n").unwrap();
            },
            &[".mdkg/config.json/x.md"],
        ),
        (
            "a carriage return",
            |d| std::fs::write(d.join(".mdkg/work/a.md"), "crlf\r\n").unwrap(),
            &[".mdkg/work/a.md"],
        ),
        (
            "attributes that may convert",
            |d| std::fs::write(d.join(".gitattributes"), "*.md text\n").unwrap(),
            &[".mdkg/work/a.md"],
        ),
        ("a folder in HEAD", |_| {}, &[".mdkg/work"]),
        (
            "an index of version 4",
            |d| {
                ok(d, &["update-index", "--index-version", "4"]);
            },
            &[".mdkg/work/a.md"],
        ),
        (
            "an intent to add (an index entry the reader leaves out)",
            |d| {
                std::fs::write(d.join("src/new.rs"), "fn new() {}\n").unwrap();
                ok(d, &["add", "-N", "--", "src/new.rs"]);
            },
            &[".mdkg/work/a.md"],
        ),
        (
            "index.skipHash",
            |d| {
                ok(d, &["config", "index.skipHash", "true"]);
            },
            &[".mdkg/work/a.md"],
        ),
        (
            "symbolic links switched off",
            |d| {
                ok(d, &["config", "core.symlinks", "false"]);
            },
            &[".mdkg/work/a.md"],
        ),
    ];
    for (label, setup, names) in cases {
        let (_a, dir) = fixture("sha1", "ours");
        let expected = expected_head(&dir).unwrap();
        std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
        setup(&dir);
        // A new request: config read again, as a long-running caller
        // makes its reads fresh at each request ([`crate::fresh_reads`]).
        crate::fresh_reads();
        let files = git_files(&dir);
        let result = commit_with(&dir, &expected, &ops(&dir, names), "m\n", &mut |_| Ok(()));
        let why = match result {
            Err(Stopped::Unsupported(why)) => why,
            other => panic!("{label}: {other:?}"),
        };
        assert!(!why.is_empty(), "{label}");
        assert_eq!(git_files(&dir), files, "{label}");
    }
    // An unborn branch has no expected head to bind.
    let (_a, dir) = fixture("sha1", "ours");
    ok(&dir, &["checkout", "-q", "--orphan", "fresh"]);
    let why = match expected_head(&dir) {
        Err(Stopped::Unsupported(why)) => why,
        other => panic!("unborn: {other:?}"),
    };
    assert!(why.contains("unborn"), "{why}");
}

/// The R1 oracle, and each other way the head can fail to bind: another
/// repository, another worktree, a detached HEAD, another branch at the
/// same tip, a moved tip. Each refuses before anything is written: every
/// ref, index, log and object is byte-identical after.
#[test]
fn an_expected_head_that_does_not_bind_refuses_and_writes_nothing() {
    let named = |dir: &Path| ops(dir, &[".mdkg/work/a.md"]);
    let bound = |dir: &Path, expected: &ExpectedHead, says: &str| {
        std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
        let files = git_files(dir);
        let e = refused(commit_with(dir, expected, &named(dir), "m\n", &mut |_| {
            panic!("the check runs only once the head binds")
        }));
        assert!(e.contains(says), "{says}: {e}");
        assert_eq!(git_files(dir), files, "{says}");
    };

    // Another branch at the same tip: main is where mdkg-graph is.
    let (_a, dir) = fixture("sha1", "ours");
    let mut expected = expected_head(&dir).unwrap();
    assert_eq!(expected.branch, "refs/heads/mdkg-graph");
    let main = dir.join("../main");
    assert_eq!(ok(&main, &["rev-parse", "main"]), expected.commit);
    expected.branch = "refs/heads/main".into();
    bound(&dir, &expected, "refs/heads/main");

    // HEAD moved to another branch at the same tip after the head was read.
    let expected = expected_head(&dir).unwrap();
    ok(&dir, &["checkout", "-q", "-b", "twin"]);
    bound(&dir, &expected, "refs/heads/twin");
    ok(&dir, &["checkout", "-q", "mdkg-graph"]);

    // A detached HEAD at the same commit.
    ok(&dir, &["checkout", "-q", "--detach"]);
    bound(&dir, &expected, "detached");
    ok(&dir, &["checkout", "-q", "mdkg-graph"]);

    // Another worktree of the same repository: the main one, read there.
    let mut other = expected_head(&main).unwrap();
    assert_eq!(other.repository, expected.repository);
    assert_ne!(other.git_dir, expected.git_dir);
    other.branch = expected.branch.clone();
    bound(&dir, &other, "worktree");

    // Another repository with the same history.
    let (_b, elsewhere) = fixture("sha1", "elsewhere");
    let foreign = expected_head(&elsewhere).unwrap();
    assert_eq!(foreign.commit, expected.commit);
    assert_eq!(foreign.branch, expected.branch);
    bound(&dir, &foreign, "another repository");

    // The tip moved since the head was read.
    let head = expected.commit.clone();
    let tree = ok(&dir, &["rev-parse", "HEAD^{tree}"]);
    let moved = ok(
        &dir,
        &["commit-tree", &tree, "-p", &head, "-m", "elsewhere"],
    );
    let checkout = checkout_for(&dir).unwrap();
    plumbing::update_ref(
        &checkout.common,
        "refs/heads/mdkg-graph",
        Some(&moved),
        &head,
        None,
        Some(&ident()),
    )
    .unwrap();
    bound(&dir, &expected, "moved");
    assert_eq!(ok(&dir, &["rev-parse", "HEAD"]), moved);
}

/// The R2 oracle: a tracked file deleted with no lease is refused
/// through the check, which sees the delete with HEAD's copy; nothing is
/// written.
#[test]
fn an_unleased_tracked_file_deletion_is_refused_through_the_check() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    std::fs::remove_file(dir.join(".mdkg/work/a.md")).unwrap();
    std::fs::write(dir.join(".mdkg/work/b.md"), "b, leased\n").unwrap();
    let files = git_files(&dir);
    let named = [
        Named {
            path: ".mdkg/work/a.md".into(),
            op: Op::Delete,
        },
        Named {
            path: ".mdkg/work/b.md".into(),
            op: Op::Write,
        },
    ];
    let leased = [PathBuf::from(".mdkg/work/b.md")];
    let mut seen = Vec::new();
    let e = refused(commit_with(&dir, &expected, &named, "m\n", &mut |s| {
        seen.push((
            s.path.to_path_buf(),
            s.operation,
            s.data.map(<[u8]>::to_vec),
            s.mode,
            s.head.map(<[u8]>::to_vec),
            s.head_mode,
        ));
        if leased.iter().any(|p| p == s.path) {
            Ok(())
        } else {
            Err(failure(format!("{}: no lease", s.path.display())))
        }
    }));
    assert!(e.contains("a.md: no lease"), "{e}");
    assert_eq!(
        seen,
        vec![(
            PathBuf::from(".mdkg/work/a.md"),
            Operation::Delete,
            None,
            None,
            Some(b"a\n".to_vec()),
            Some(FileMode::Regular),
        )]
    );
    assert_eq!(git_files(&dir), files);
}

/// R2: a missing path not named a delete is refused, and so is a delete
/// of a file still on disk; neither reaches the check.
#[test]
fn a_delete_must_be_named_and_a_named_delete_must_be_gone() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    std::fs::remove_file(dir.join(".mdkg/work/a.md")).unwrap();
    let files = git_files(&dir);
    let one = |path: &str, op| {
        [Named {
            path: path.into(),
            op,
        }]
    };
    let e = refused(commit_with(
        &dir,
        &expected,
        &one(".mdkg/work/a.md", Op::Write),
        "m\n",
        &mut |_| panic!("no check"),
    ));
    assert!(e.contains("isn't named a delete"), "{e}");
    let e = refused(commit_with(
        &dir,
        &expected,
        &one(".mdkg/work/b.md", Op::Delete),
        "m\n",
        &mut |_| panic!("no check"),
    ));
    assert!(e.contains("named a delete"), "{e}");
    assert_eq!(git_files(&dir), files);
}

/// R2: a change of mode alone reaches the check as one, and commits.
#[test]
fn a_mode_only_change_reaches_the_check() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let b = dir.join(".mdkg/work/b.md");
    std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "a, edited\n").unwrap();
    std::fs::write(dir.join(".mdkg/work/new.md"), "new\n").unwrap();
    let names = [".mdkg/work/a.md", ".mdkg/work/b.md", ".mdkg/work/new.md"];
    let mut seen = Vec::new();
    let made = commit_with(&dir, &expected, &ops(&dir, &names), "m\n", &mut |s| {
        seen.push((s.path.to_path_buf(), s.operation, s.mode, s.head_mode));
        Ok(())
    })
    .expect("committed");
    assert!(made.commit.is_some());
    assert_eq!(
        seen,
        vec![
            (
                PathBuf::from(".mdkg/work/a.md"),
                Operation::Modify,
                Some(FileMode::Regular),
                Some(FileMode::Regular)
            ),
            (
                PathBuf::from(".mdkg/work/b.md"),
                Operation::ModeChange,
                Some(FileMode::Executable),
                Some(FileMode::Regular)
            ),
            (
                PathBuf::from(".mdkg/work/new.md"),
                Operation::Add,
                Some(FileMode::Regular),
                None
            ),
        ]
    );
    assert_eq!(
        ok(&dir, &["ls-tree", "HEAD", ".mdkg/work/b.md"])
            .split(' ')
            .next(),
        Some("100755")
    );
}

/// R3: the bytes committed are the bytes the check saw; a file that
/// changes after it was read, before the commit is written, refuses.
#[test]
fn a_file_changed_while_it_was_read_refuses() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let a = dir.join(".mdkg/work/a.md");
    std::fs::write(&a, "checked\n").unwrap();
    let files = git_files(&dir);
    let e = refused(commit_with(
        &dir,
        &expected,
        &ops(&dir, &[".mdkg/work/a.md"]),
        "m\n",
        &mut |s| {
            assert_eq!(s.data, Some(&b"checked\n"[..]));
            // Same size, a later time: what an editor saving it again does.
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(&a, "changed\n").unwrap();
            Ok(())
        },
    ));
    assert!(e.contains("changed while it was read"), "{e}");
    assert_eq!(git_files(&dir), files);
    // Committed now, the blob is the one the check saw.
    let mut saw = Vec::new();
    let made = commit_with(
        &dir,
        &expected,
        &ops(&dir, &[".mdkg/work/a.md"]),
        "m\n",
        &mut |s| {
            saw = s.data.unwrap().to_vec();
            Ok(())
        },
    )
    .expect("committed");
    assert!(made.commit.is_some());
    assert_eq!(ok(&dir, &["show", "HEAD:.mdkg/work/a.md"]), "changed");
    assert_eq!(saw, b"changed\n");
}

/// The byte limit a caller passes bounds what's read.
#[test]
fn named_files_over_the_byte_limit_refuse() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "0123456789\n").unwrap();
    let files = git_files(&dir);
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let request = Request {
        expected: &expected,
        named: &named,
        message: "m\n",
        ident: &ident(),
        max_bytes: 8,
        require_changed_tree: false,
    };
    let e = refused(commit_at(
        &dir,
        &request,
        &mut |_| panic!("not read"),
        &mut |_| Ok(()),
    ));
    assert!(e.contains("limit of 8 bytes"), "{e}");
    assert_eq!(git_files(&dir), files);
}

/// R4: a path in a nested git folder, or with a `.git` component, is
/// refused before it's read.
#[test]
fn a_path_in_a_nested_git_folder_is_refused() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let nested = dir.join(".mdkg/scratch");
    std::fs::create_dir_all(&nested).unwrap();
    crate::test_git::init(&nested, "main");
    std::fs::write(nested.join("f.md"), "f\n").unwrap();
    std::fs::write(nested.join(".git/description"), "planted\n").unwrap();
    std::fs::create_dir_all(dir.join(".mdkg/x/.GIT")).unwrap();
    std::fs::write(dir.join(".mdkg/x/.GIT/HEAD"), "ref: refs/heads/main\n").unwrap();
    let files = git_files(&dir);
    for (path, says) in [
        (".mdkg/scratch/f.md", "a nested repository"),
        (".mdkg/scratch/.git/description", ".git"),
        (".mdkg/x/.GIT/HEAD", ".git"),
    ] {
        let e = refused(commit_with(
            &dir,
            &expected,
            &ops(&dir, &[path]),
            "m\n",
            &mut |_| panic!("{path}: not read"),
        ));
        assert!(e.contains(says), "{path}: {e}");
    }
    assert_eq!(git_files(&dir), files);
}

/// R4: index entries the request doesn't name keep their path, mode,
/// object, stage and flags: a staged change, a staged add, a
/// skip-worktree bit, an assume-unchanged bit. (An intent to add is a
/// layout the index reader leaves out: unsupported.)
#[test]
fn unnamed_index_entries_stay_as_they_were() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    std::fs::write(dir.join("src/x.rs"), "fn staged() {}\n").unwrap();
    ok(&dir, &["add", "--", "src/x.rs"]);
    std::fs::write(dir.join("src/x.rs"), "fn unstaged() {}\n").unwrap();
    std::fs::write(dir.join("src/new.rs"), "fn new() {}\n").unwrap();
    ok(&dir, &["add", "--", "src/new.rs"]);
    ok(
        &dir,
        &["update-index", "--skip-worktree", ".mdkg/config.json"],
    );
    ok(
        &dir,
        &["update-index", "--assume-unchanged", ".mdkg/work/b.md"],
    );
    std::fs::write(dir.join(".mdkg/work/a.md"), "a, edited\n").unwrap();
    let unnamed = |dir: &Path| {
        let keep = |out: String| {
            out.lines()
                .filter(|l| !l.ends_with(".mdkg/work/a.md"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        (
            keep(ok(dir, &["ls-files", "-s"])),
            keep(ok(dir, &["ls-files", "-v"])),
            keep(ok(dir, &["ls-files", "--eol"])),
        )
    };
    let before = unnamed(&dir);
    let made = commit_with(
        &dir,
        &expected,
        &ops(&dir, &[".mdkg/work/a.md"]),
        "m\n",
        &mut |_| Ok(()),
    )
    .expect("committed");
    assert!(made.commit.is_some());
    assert_eq!(unnamed(&dir), before);
    assert_eq!(
        ok(&dir, &["diff", "--cached", "--name-only", "--", "src/x.rs"]),
        "src/x.rs"
    );
}

/// The R5 oracle: a fault after the objects are published is `Failed`,
/// not a refusal: the objects are there, every ref and the index as they
/// were, and the message says objects may remain.
#[test]
fn a_fault_after_publication_fails_with_refs_and_index_unchanged() {
    let (_a, dir) = fixture("sha1", "ours");
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    std::fs::write(dir.join(".mdkg/work/new.md"), "new\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let named = ops(&dir, &[".mdkg/work/a.md", ".mdkg/work/new.md"]);
    let before = state(&dir);
    let not_objects = |files: BTreeMap<PathBuf, Vec<u8>>| {
        files
            .into_iter()
            .filter(|(p, _)| !p.starts_with("objects"))
            .collect::<BTreeMap<_, _>>()
    };
    let files = not_objects(git_files(&dir));
    let mut prepared = None;
    let request = Request {
        expected: &expected,
        named: &named,
        message: "m\n",
        ident: &ident(),
        max_bytes: u64::MAX,
        require_changed_tree: false,
    };
    FAIL_SWAP.with(|f| f.set(Some(FailSwap::Before)));
    let result = commit_at(&dir, &request, &mut |_| Ok(()), &mut |p| {
        prepared = Some(p.commit.to_owned());
        Ok(())
    });
    FAIL_SWAP.with(|f| f.set(None));
    let e = match result {
        Err(Stopped::Failed(e)) => e.to_string(),
        other => panic!("not failed: {other:?}"),
    };
    assert!(e.contains("injected"), "{e}");
    assert!(e.contains("objects may remain"), "{e}");
    // F5: git's index lock was still held with the new index in place,
    // so no git writer could stage anything the rollback then overwrote.
    assert_eq!(INDEX_LOCK_AT_SWAP.with(std::cell::Cell::get), Some(true));
    let git_dir = checkout_for(&dir).unwrap().git_dir;
    assert!(!git_dir.join("index.lock").exists(), "released at the end");
    let commit = prepared.expect("prepared before publication");
    assert_eq!(ok(&dir, &["cat-file", "-t", &commit]), "commit");
    assert_eq!(not_objects(git_files(&dir)), files);
    assert_eq!(state(&dir), before);
    // Nothing left half done: the same commit goes through now.
    let made = commit_with(&dir, &expected, &named, "m\n", &mut |_| Ok(())).expect("committed");
    assert!(made.commit.is_some());
    assert_eq!(
        ok(&dir, &["status", "--porcelain=v1", "--untracked-files=all"]),
        ""
    );
}

/// The hook before publication sees the commit about to be made, and
/// its refusal writes nothing.
#[test]
fn the_hook_before_publication_can_refuse() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let files = git_files(&dir);
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let request = Request {
        expected: &expected,
        named: &named,
        message: "m\n",
        ident: &ident(),
        max_bytes: u64::MAX,
        require_changed_tree: false,
    };
    let mut seen = None;
    let e = refused(commit_at(&dir, &request, &mut |_| Ok(()), &mut |p| {
        seen = Some((p.parent.to_owned(), p.branch.to_owned(), p.tree.to_owned()));
        Err(failure("no pending receipt"))
    }));
    assert!(e.contains("no pending receipt"), "{e}");
    let (parent, branch, tree) = seen.unwrap();
    assert_eq!(parent, expected.commit);
    assert_eq!(branch, expected.branch);
    assert_eq!(tree.len(), 40);
    assert_eq!(git_files(&dir), files);
}

/// R6: `settle` after a commit that landed: applied.
#[test]
fn settle_answers_applied_for_a_commit_that_landed() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let message = "graph: a\n\nbody\n";
    let mut receipt = None;
    let request = Request {
        expected: &expected,
        named: &named,
        message,
        ident: &ident(),
        max_bytes: u64::MAX,
        require_changed_tree: false,
    };
    let made = commit_at(&dir, &request, &mut |_| Ok(()), &mut |p| {
        receipt = Some(p.tree.to_owned());
        Ok(())
    })
    .expect("committed");
    let tree = receipt.unwrap();
    assert_eq!(tree, made.tree);
    let digest = message_digest(message);
    assert_eq!(
        settle(&dir, &expected, &tree, &digest).unwrap(),
        Settled::Applied(made.commit.unwrap())
    );
    // Another message, or another tree, on the same parent: not ours.
    assert_eq!(
        settle(&dir, &expected, &tree, &message_digest("other\n")).unwrap(),
        Settled::Moved
    );
    assert_eq!(
        settle(&dir, &expected, &expected.commit, &digest).unwrap(),
        Settled::Moved
    );
}

/// R6: `settle` when nothing happened: the tip is still the expected one.
#[test]
fn settle_answers_not_applied_for_an_unmoved_tip() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let tree = ok(&dir, &["rev-parse", "HEAD^{tree}"]);
    let before = git_files(&dir);
    assert_eq!(
        settle(&dir, &expected, &tree, &message_digest("m\n")).unwrap(),
        Settled::NotApplied
    );
    assert_eq!(git_files(&dir), before, "settle reads only");
}

/// R6: `settle` when the branch moved some other way: moved. A worktree
/// of another repository refuses.
#[test]
fn settle_answers_moved_for_any_other_tip() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let first = ours(&dir, &[".mdkg/work/a.md"]).expect("committed");
    std::fs::write(dir.join(".mdkg/work/a.md"), "again\n").unwrap();
    ours(&dir, &[".mdkg/work/a.md"]).expect("committed");
    // The commit that matched is no longer the tip: the parent differs.
    assert_eq!(
        settle(&dir, &expected, &first.tree, &message_digest("by mdkg\n")).unwrap(),
        Settled::Moved
    );
    let (_b, elsewhere) = fixture("sha1", "elsewhere");
    match settle(&elsewhere, &expected, &first.tree, "x") {
        Err(Stopped::Refused(e)) => assert!(e.to_string().contains("another repository")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_linked_commit_logs_head_and_its_alias_without_creating_an_absent_branch_log() {
    let (_a, ours_dir) = fixture("sha1", "ours");
    let (_b, git_dir) = fixture("sha1", "git");
    let path = ".mdkg/work/a.md";
    let alias = "refs/heads/alias";
    let branch = "refs/heads/mdkg-graph";
    let ours_checkout = checkout_for(&ours_dir).unwrap();
    let git_checkout = checkout_for(&git_dir).unwrap();
    for (dir, checkout) in [(&ours_dir, &ours_checkout), (&git_dir, &git_checkout)] {
        ok(dir, &["symbolic-ref", "-m", "alias", alias, branch]);
        ok(dir, &["symbolic-ref", "HEAD", alias]);
        ok(dir, &["config", "core.logAllRefUpdates", "false"]);
        std::fs::remove_file(checkout.common.join("logs").join(branch)).unwrap();
        std::fs::write(dir.join(path), "edited\n").unwrap();
    }
    let main_log = ours_checkout.common.join("logs/HEAD");
    let main_before = std::fs::read(&main_log).unwrap();
    let message = "  subject\t words  \n\nbody\n";
    let who = Ident {
        offset_minutes: -(3 * 60 + 30),
        ..ident()
    };
    let expected = expected_head(&ours_dir).unwrap();
    let named = ops(&ours_dir, &[path]);
    let request = Request {
        expected: &expected,
        named: &named,
        message,
        ident: &who,
        max_bytes: u64::MAX,
        require_changed_tree: false,
    };
    let made = commit_at(&ours_dir, &request, &mut |_| Ok(()), &mut |_| Ok(()))
        .unwrap()
        .commit
        .unwrap();
    let seconds = ok(&ours_dir, &["show", "-s", "--format=%ct", &made]);
    let date = format!("{seconds} -0330");
    let output = crate::command(&git_dir)
        .env("GIT_AUTHOR_NAME", &who.name)
        .env("GIT_AUTHOR_EMAIL", &who.email)
        .env("GIT_COMMITTER_NAME", &who.name)
        .env("GIT_COMMITTER_EMAIL", &who.email)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "-q", "--cleanup=verbatim", "-F", "-", "--", path])
        .run(Some(message.as_bytes()))
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(ok(&git_dir, &["rev-parse", "HEAD"]), made);
    assert_eq!(std::fs::read(main_log).unwrap(), main_before);
    for (left, right) in [
        (
            ours_checkout.git_dir.join("logs/HEAD"),
            git_checkout.git_dir.join("logs/HEAD"),
        ),
        (
            ours_checkout.common.join("logs").join(alias),
            git_checkout.common.join("logs").join(alias),
        ),
    ] {
        assert_eq!(
            std::fs::read(&left).unwrap(),
            std::fs::read(&right).unwrap(),
            "{left:?}"
        );
    }
    assert!(!ours_checkout.common.join("logs").join(branch).exists());
}

#[test]
fn a_failed_branch_reflog_open_leaves_the_named_commit_unpublished() {
    for replace_head in [false, true] {
        let (_scratch, dir) = fixture("sha1", "ours");
        let checkout = checkout_for(&dir).unwrap();
        let branch = "refs/heads/mdkg-graph";
        let branch_log = checkout.common.join("logs").join(branch);
        let head_log = checkout.git_dir.join("logs/HEAD");
        std::fs::remove_file(&branch_log).unwrap();
        let missing = Path::new("absent-parent/log");
        std::os::unix::fs::symlink(missing, &branch_log).unwrap();
        if replace_head {
            std::fs::remove_file(&head_log).unwrap();
            std::fs::create_dir_all(head_log.join("nested/empty")).unwrap();
        }
        let named = ".mdkg/work/a.md";
        std::fs::write(dir.join(named), "a newly edited blob\n").unwrap();
        let snapshot = || {
            (
                std::fs::read(checkout.git_dir.join("index")).unwrap(),
                std::fs::read(checkout.git_dir.join("HEAD")).unwrap(),
                std::fs::read(checkout.common.join(branch)).unwrap(),
                std::fs::read(checkout.common.join("logs/HEAD")).unwrap(),
                std::fs::read(&head_log).ok(),
                ok(&dir, &["count-objects", "-v"]),
            )
        };
        let before = snapshot();
        let error = refused(ours(&dir, &[named]));
        assert!(error.contains(&format!("/logs/{branch}:")), "{error}");
        assert_eq!(snapshot(), before);
        assert_eq!(std::fs::read_link(&branch_log).unwrap(), missing);
        if replace_head {
            assert!(head_log.join("nested/empty").is_dir());
        }
        for lock in [
            checkout.git_dir.join("index.lock"),
            checkout.git_dir.join("HEAD.lock"),
            checkout.git_dir.join("logs/HEAD.lock"),
            checkout.common.join(format!("{branch}.lock")),
        ] {
            assert!(!lock.exists(), "{lock:?}");
        }
    }
}

#[test]
fn a_missing_blob_in_a_reused_subtree_refuses_before_any_publication() {
    let (_scratch, dir) = fixture("sha1", "ours");
    let checkout = checkout_for(&dir).unwrap();
    let missing = ok(&dir, &["rev-parse", "HEAD:.mdkg/design/only.md"]);
    std::fs::remove_file(
        checkout
            .common
            .join("objects")
            .join(&missing[..2])
            .join(&missing[2..]),
    )
    .unwrap();
    let named = ".mdkg/work/a.md";
    let edited = "a new blob\n";
    std::fs::write(dir.join(named), edited).unwrap();
    let files = [
        checkout.git_dir.join("index"),
        checkout.git_dir.join("logs/HEAD"),
        checkout.common.join("logs/refs/heads/mdkg-graph"),
        checkout.common.join("refs/heads/mdkg-graph"),
    ];
    let snapshot = || files.each_ref().map(|path| std::fs::read(path).unwrap());
    let before = snapshot();
    let error = refused(ours(&dir, &[named]));
    assert!(error.contains(&missing), "{error}");
    assert_eq!(snapshot(), before);
    let repo = objects::repo_for(&checkout).unwrap().unwrap();
    let new_blob = plumbing::hash(&repo, gix::object::Kind::Blob, edited.as_bytes()).unwrap();
    assert!(!repo.has_object(new_blob));
}

#[test]
fn the_check_sees_each_file_with_head_s_copy_and_can_refuse() {
    let (_a, dir) = fixture("sha1", "ours");
    std::fs::write(dir.join(".mdkg/work/a.md"), "a\nadded\n").unwrap();
    std::fs::write(dir.join(".mdkg/work/new.md"), "new\n").unwrap();
    let before = state(&dir);
    let expected = expected_head(&dir).unwrap();
    let mut seen = Vec::new();
    let named = ops(&dir, &[".mdkg/work/a.md", ".mdkg/work/new.md"]);
    let e = refused(commit_with(&dir, &expected, &named, "m\n", &mut |s| {
        seen.push((
            s.path.to_path_buf(),
            s.data.map(<[u8]>::to_vec),
            s.head.map(<[u8]>::to_vec),
        ));
        if s.path.ends_with("new.md") {
            return Err(failure("refused by the check"));
        }
        Ok(())
    }));
    assert!(e.contains("refused by the check"), "{e}");
    assert_eq!(
        seen,
        vec![
            (
                named[0].path.clone(),
                Some(b"a\nadded\n".to_vec()),
                Some(b"a\n".to_vec())
            ),
            (named[1].path.clone(), Some(b"new\n".to_vec()), None),
        ]
    );
    assert_eq!(state(&dir), before);
}

#[test]
fn a_racily_clean_change_elsewhere_stays_visible() {
    let (_a, dir) = fixture("sha1", "ours");
    ok(&dir, &["config", "core.trustctime", "false"]);
    // A same-size edit of an unnamed file that keeps its indexed mtime: its
    // stat data matches the entry, and only the index being no newer than
    // the entry makes git look at its contents.
    let x = dir.join("src/x.rs");
    let stamp = dir.join("../stamp");
    let touch = |args: &[&str]| {
        assert!(Command::new("touch").args(args).status().unwrap().success());
    };
    touch(&["-r", x.to_str().unwrap(), stamp.to_str().unwrap()]);
    std::fs::write(&x, "fn z() {}\n").unwrap();
    touch(&["-r", stamp.to_str().unwrap(), x.to_str().unwrap()]);
    let git_dir = PathBuf::from(ok(&dir, &["rev-parse", "--absolute-git-dir"]));
    touch(&[
        "-t",
        "200001010000",
        git_dir.join("index").to_str().unwrap(),
    ]);
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    // The new index lands in a later second than every entry, so git
    // trusts the stat data it keeps.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    ours(&dir, &[".mdkg/work/a.md"]).expect("committed");
    assert_eq!(
        ok(&dir, &["status", "--porcelain=v1", "--untracked-files=all"]),
        "M src/x.rs"
    );
    assert!(
        !run(&dir, &["diff", "--quiet", "--", "src/x.rs"])
            .status
            .success(),
        "git diff sees the edit"
    );
}

/// A single named write of `path`, with no check expected to run.
fn write_of(path: &str) -> [Named; 1] {
    [Named {
        path: path.into(),
        op: Op::Write,
    }]
}

/// F1: a path that isn't plain and relative, or that goes through a
/// linked folder, is refused before any attribute or file is read for it.
#[test]
fn a_path_not_plain_and_relative_is_refused_before_any_read() {
    let (scratch, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    // Outside the worktree: attributes that would convert, and a file.
    let outside = scratch.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join(".gitattributes"), "*.md text\n").unwrap();
    std::fs::write(outside.join("a.md"), "outside\n").unwrap();
    std::os::unix::fs::symlink(&outside, dir.join(".mdkg/link")).unwrap();
    let files = git_files(&dir);
    for (path, says) in [
        ("", "is empty"),
        ("/etc/a.md", "isn't relative"),
        ("../outside/a.md", ". or .."),
        (".mdkg/../src/x.rs", ". or .."),
        (".mdkg/./work/a.md", ". or .."),
        (".mdkg//work/a.md", "empty segment"),
        (".mdkg/work/a.md/", "empty segment"),
        (".mdkg/link/a.md", "a folder above it is a link"),
    ] {
        let e = refused(commit_with(
            &dir,
            &expected,
            &write_of(path),
            "m\n",
            &mut |_| panic!("{path:?}: not read"),
        ));
        assert!(e.contains(says), "{path:?}: {e}");
    }
    assert_eq!(git_files(&dir), files);
}

/// F2: an update of the index alone (the named file is HEAD's copy, over
/// a staged change) still checks the branch under its lock: a branch that
/// moved meanwhile refuses, and the index stays as it was.
#[test]
fn an_index_only_update_refuses_a_branch_that_moved() {
    let (_a, dir) = fixture("sha1", "ours");
    std::fs::write(dir.join(".mdkg/work/a.md"), "staged\n").unwrap();
    ok(&dir, &["add", "--", ".mdkg/work/a.md"]);
    std::fs::write(dir.join(".mdkg/work/a.md"), "a\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let index = ok(&dir, &["ls-files", "-s"]);
    let head = expected.commit.clone();
    let tree = ok(&dir, &["rev-parse", "HEAD^{tree}"]);
    let moved = ok(
        &dir,
        &["commit-tree", &tree, "-p", &head, "-m", "elsewhere"],
    );
    let common = checkout_for(&dir).unwrap().common;
    let e = refused(commit_with(
        &dir,
        &expected,
        &ops(&dir, &[".mdkg/work/a.md"]),
        "m\n",
        &mut |s| {
            assert_eq!(s.operation, Operation::Unchanged);
            // Another writer advances the branch after the head was read.
            plumbing::update_ref(
                &common,
                "refs/heads/mdkg-graph",
                Some(&moved),
                &head,
                None,
                Some(&ident()),
            )
            .unwrap();
            Ok(())
        },
    ));
    assert!(e.contains("moved"), "{e}");
    assert_eq!(ok(&dir, &["ls-files", "-s"]), index);
    assert_eq!(ok(&dir, &["rev-parse", "HEAD"]), moved);
}

/// F3: the last look before publication sees a late `chmod`, a save that
/// puts the old modification time back, and a deleted file come back.
#[test]
fn a_late_change_of_mode_times_or_absence_refuses() {
    use std::os::unix::fs::PermissionsExt as _;
    type Late = fn(&Path);
    let cases: [(&str, Late, &[&str], &str); 3] = [
        (
            "chmod",
            |a| std::fs::set_permissions(a, std::fs::Permissions::from_mode(0o755)).unwrap(),
            &[".mdkg/work/a.md"],
            "changed while it was read",
        ),
        (
            "a save keeping the old modification time",
            |a| {
                let was = std::fs::metadata(a).unwrap().modified().unwrap();
                std::fs::write(a, "EDITED\n").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(a)
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(was))
                    .unwrap();
            },
            &[".mdkg/work/a.md"],
            "changed while it was read",
        ),
        (
            "a deleted file restored",
            |a| std::fs::write(a.with_file_name("b.md"), "b\n").unwrap(),
            &[".mdkg/work/a.md", ".mdkg/work/b.md"],
            "is back in the worktree",
        ),
    ];
    for (label, late, names, says) in cases {
        let (_a, dir) = fixture("sha1", "ours");
        let expected = expected_head(&dir).unwrap();
        let a = dir.join(".mdkg/work/a.md");
        std::fs::write(&a, "edited\n").unwrap();
        std::fs::remove_file(dir.join(".mdkg/work/b.md")).unwrap();
        let named = ops(&dir, names);
        let not_objects = |files: BTreeMap<PathBuf, Vec<u8>>| {
            files
                .into_iter()
                .filter(|(p, _)| !p.starts_with("objects"))
                .collect::<BTreeMap<_, _>>()
        };
        let files = not_objects(git_files(&dir));
        let request = Request {
            expected: &expected,
            named: &named,
            message: "m\n",
            ident: &ident(),
            max_bytes: u64::MAX,
            require_changed_tree: false,
        };
        let e = refused(commit_at(&dir, &request, &mut |_| Ok(()), &mut |_| {
            late(&a);
            Ok(())
        }));
        assert!(e.contains(says), "{label}: {e}");
        assert_eq!(not_objects(git_files(&dir)), files, "{label}");
    }
}

/// F3: with nothing to commit, the named file is still checked again
/// before the answer: one changed after it was read refuses.
#[test]
fn a_no_change_answer_rechecks_the_files_read() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let a = dir.join(".mdkg/work/a.md");
    let e = refused(commit_with(
        &dir,
        &expected,
        &ops(&dir, &[".mdkg/work/a.md"]),
        "m\n",
        &mut |s| {
            assert_eq!(s.operation, Operation::Unchanged);
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(&a, "b\n").unwrap();
            Ok(())
        },
    ));
    assert!(e.contains("changed while it was read"), "{e}");
}

/// F6: a HEAD naming a branch whose name isn't UTF-8 refuses, typed, and
/// no git process is started to read it.
#[test]
fn a_non_utf8_branch_name_refuses_without_starting_git() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let git_dir = checkout_for(&dir).unwrap().git_dir;
    std::fs::write(git_dir.join("HEAD"), b"ref: refs/heads/caf\xe9\n").unwrap();
    crate::fresh_reads();
    let started = crate::children::starts(crate::children::Kind::Git).started;
    for result in [
        expected_head(&dir).map(|_| ()),
        commit_with(
            &dir,
            &expected,
            &ops(&dir, &[".mdkg/work/a.md"]),
            "m\n",
            &mut |_| panic!("not read"),
        )
        .map(|_| ()),
    ] {
        match result {
            Err(Stopped::Refused(e)) => assert!(e.to_string().contains("UTF-8"), "{e}"),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(
        crate::children::starts(crate::children::Kind::Git).started,
        started
    );
}

/// F10: a tracked link deleted, or replaced by a file, reaches the check
/// with HEAD's copy (its target) and its mode.
#[test]
fn the_check_sees_head_s_link_target_and_mode() {
    let (_a, dir) = fixture("sha1", "ours");
    std::os::unix::fs::symlink("a.md", dir.join(".mdkg/work/link")).unwrap();
    std::os::unix::fs::symlink("b.md", dir.join(".mdkg/work/link2")).unwrap();
    ok(&dir, &["add", "--", ".mdkg/work/link", ".mdkg/work/link2"]);
    ok(&dir, &["commit", "-q", "-m", "links"]);
    let expected = expected_head(&dir).unwrap();
    std::fs::remove_file(dir.join(".mdkg/work/link")).unwrap();
    std::fs::remove_file(dir.join(".mdkg/work/link2")).unwrap();
    std::fs::write(dir.join(".mdkg/work/link2"), "a file now\n").unwrap();
    let mut seen = Vec::new();
    commit_with(
        &dir,
        &expected,
        &ops(&dir, &[".mdkg/work/link", ".mdkg/work/link2"]),
        "m\n",
        &mut |s| {
            seen.push((s.operation, s.head.map(<[u8]>::to_vec), s.head_mode));
            Ok(())
        },
    )
    .expect("committed");
    assert_eq!(
        seen,
        vec![
            (
                Operation::Delete,
                Some(b"a.md".to_vec()),
                Some(FileMode::Symlink)
            ),
            (
                Operation::Modify,
                Some(b"b.md".to_vec()),
                Some(FileMode::Symlink)
            ),
        ]
    );
}

/// F11: the racy-clean recheck of unnamed files reads within the commit's
/// byte limit and never through a linked folder; what it can't read so is
/// smudged unread (git hashes it again), its object and mode kept.
#[test]
fn the_racy_recheck_stays_within_the_budget_and_off_links() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let git_dir = checkout_for(&dir).unwrap().git_dir;
    // src/x.rs reached through a link to a copy with the same contents.
    std::fs::rename(dir.join("src"), dir.join("src-real")).unwrap();
    std::os::unix::fs::symlink("src-real", dir.join("src")).unwrap();
    // Every entry no older than the index: all are racily clean.
    assert!(
        Command::new("touch")
            .args(["-t", "200001010000"])
            .arg(git_dir.join("index"))
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let entry = |path: &str| ok(&dir, &["ls-files", "-s", "--", path]);
    let kept = [entry("src/x.rs"), entry(".mdkg/work/b.md")];
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    // The named file (7 bytes) and HEAD's copy (2): nothing left over.
    let request = Request {
        expected: &expected,
        named: &named,
        message: "m\n",
        ident: &ident(),
        max_bytes: 9,
        require_changed_tree: false,
    };
    commit_at(&dir, &request, &mut |_| Ok(()), &mut |_| Ok(())).expect("committed");
    let size = |path: &str| {
        ok(&dir, &["ls-files", "--debug", "--", path])
            .lines()
            .find_map(|l| l.trim().strip_prefix("size: "))
            .map(|s| s.split_whitespace().next().unwrap().to_owned())
            .unwrap()
    };
    assert_eq!(size("src/x.rs"), "0", "behind a link: smudged unread");
    assert_eq!(
        size(".mdkg/work/b.md"),
        "0",
        "past the budget: smudged unread"
    );
    assert_eq!([entry("src/x.rs"), entry(".mdkg/work/b.md")], kept);
}

/// F12: `settle` compares the branch before reading any object: a branch
/// still at the expected commit is NotApplied even when that object can't
/// be read, and a tip that can't be read is an error, never Moved.
#[test]
fn settle_compares_the_ref_before_reading_objects() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let checkout = checkout_for(&dir).unwrap();
    let loose = |id: &str| {
        checkout
            .common
            .join("objects")
            .join(&id[..2])
            .join(&id[2..])
    };
    let tree = ok(&dir, &["rev-parse", "HEAD^{tree}"]);
    // A tip whose object is gone.
    let moved = ok(
        &dir,
        &["commit-tree", &tree, "-p", &expected.commit, "-m", "gone"],
    );
    plumbing::update_ref(
        &checkout.common,
        "refs/heads/mdkg-graph",
        Some(&moved),
        &expected.commit,
        None,
        Some(&ident()),
    )
    .unwrap();
    std::fs::remove_file(loose(&moved)).unwrap();
    crate::fresh_reads();
    match settle(&dir, &expected, &tree, &message_digest("gone\n")) {
        Err(Stopped::Refused(e)) => assert!(e.to_string().contains(&moved), "{e}"),
        other => panic!("{other:?}"),
    }
    // Back at the expected commit, whose own object is gone too.
    plumbing::update_ref(
        &checkout.common,
        "refs/heads/mdkg-graph",
        Some(&expected.commit),
        &moved,
        None,
        Some(&ident()),
    )
    .unwrap();
    std::fs::remove_file(loose(&expected.commit)).unwrap();
    crate::fresh_reads();
    assert_eq!(
        settle(&dir, &expected, &tree, &message_digest("m\n")).unwrap(),
        Settled::NotApplied
    );
}

// KCOMMITGAPS (docs/design/kcommitgaps.md): R1 require_changed_tree, R2
// the failed swap classified and settled, R3 one spelling only.

/// The typed reason a commit refused.
fn refusal_of(result: Result<Committed, Stopped>) -> Refusal {
    match result {
        Err(Stopped::Refused(e)) => e
            .get_ref()
            .and_then(|e| e.downcast_ref::<Refusal>())
            .cloned()
            .unwrap_or_else(|| panic!("an untyped refusal: {e}")),
        other => panic!("not refused: {other:?}"),
    }
}

fn unsettled_of(result: Result<Committed, Stopped>) -> Unsettled {
    match result {
        Err(Stopped::Unsettled(left)) => *left,
        other => panic!("not unsettled: {other:?}"),
    }
}

/// `commit_at` with `require_changed_tree` as given, every check passed.
fn commit_req(
    dir: &Path,
    expected: &ExpectedHead,
    named: &[Named],
    require_changed_tree: bool,
    before_publish: &mut BeforePublish<'_>,
) -> Result<Committed, Stopped> {
    let request = Request {
        expected,
        named,
        message: "m\n",
        ident: &ident(),
        max_bytes: u64::MAX,
        require_changed_tree,
    };
    commit_at(dir, &request, &mut |_| Ok(()), before_publish)
}

/// Every git file but the objects.
fn not_objects(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    git_files(dir)
        .into_iter()
        .filter(|(p, _)| !p.starts_with("objects"))
        .collect()
}

/// A commit object other than the fixture's tip, written by git.
fn other_commit(dir: &Path) -> String {
    ok(
        dir,
        &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "other"],
    )
}

/// The faults a test sets, cleared when it ends (pass or panic).
struct Faults;

impl Faults {
    fn swap(swap: FailSwap) -> Self {
        FAIL_SWAP.with(|f| f.set(Some(swap)));
        Self
    }
}

impl Drop for Faults {
    fn drop(&mut self) {
        FAIL_SWAP.with(|f| f.set(None));
        FAIL_RESTORE.with(|f| f.set(false));
        FAIL_CLEANUP.with(|f| f.set(false));
        SHORT_WRITE.with(|f| f.set(None));
        AFTER_RELEASE.with(|w| w.borrow_mut().take());
    }
}

/// A second writer, run after the failed transaction released its locks.
fn after_release(writer: impl FnOnce() + 'static) {
    AFTER_RELEASE.with(|w| *w.borrow_mut() = Some(Box::new(writer)));
}

const BRANCH: &str = "refs/heads/mdkg-graph";

/// R1: an unchanged file refuses TreeUnchanged, writing nothing.
#[test]
fn require_changed_tree_refuses_an_unchanged_file() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let files = git_files(&dir);
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let made = commit_req(&dir, &expected, &named, true, &mut |_| {
        panic!("no commit to publish")
    });
    assert_eq!(refusal_of(made), Refusal::TreeUnchanged);
    assert_eq!(git_files(&dir), files);
}

/// R1: a staged-only file named a delete leaves HEAD's tree, so it
/// refuses before git's index lock is tried (a sentinel lock stays as it
/// was) and before `before_publish`; off, the index alone changes.
#[test]
fn require_changed_tree_refuses_a_staged_only_delete_before_the_index_lock() {
    let (_a, dir) = fixture("sha1", "ours");
    std::fs::write(dir.join(".mdkg/work/new.md"), "new\n").unwrap();
    ok(&dir, &["add", ".mdkg/work/new.md"]);
    std::fs::remove_file(dir.join(".mdkg/work/new.md")).unwrap();
    let expected = expected_head(&dir).unwrap();
    let named = ops(&dir, &[".mdkg/work/new.md"]);
    assert_eq!(named[0].op, Op::Delete);
    let lock = checkout_for(&dir).unwrap().git_dir.join("index.lock");
    std::fs::write(&lock, "a sentinel lock\n").unwrap();
    let files = git_files(&dir);
    let made = commit_req(&dir, &expected, &named, true, &mut |_| {
        panic!("before_publish ran")
    });
    assert_eq!(refusal_of(made), Refusal::TreeUnchanged);
    assert_eq!(git_files(&dir), files);
    assert_eq!(std::fs::read(&lock).unwrap(), b"a sentinel lock\n");
    // Off: today's answer, the index alone updated.
    std::fs::remove_file(&lock).unwrap();
    let made = commit_req(&dir, &expected, &named, false, &mut |_| Ok(())).unwrap();
    assert_eq!(made.commit, None);
    assert_eq!(ok(&dir, &["ls-files", "--", ".mdkg/work/new.md"]), "");
}

/// R2: a swap the transaction is known to have made (its commit returned
/// success) is the commit, whatever is reported after it.
#[test]
fn a_swap_known_made_returns_the_commit() {
    let (_a, dir) = fixture("sha1", "ours");
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let faults = Faults::swap(FailSwap::After);
    let made = commit_req(&dir, &expected, &named, true, &mut |_| Ok(())).unwrap();
    drop(faults);
    let commit = made.commit.unwrap();
    assert_eq!(ok(&dir, &["rev-parse", BRANCH]), commit);
    assert_eq!(ok(&dir, &["reflog", "-1", "--format=%H", BRANCH]), commit);
    assert_eq!(ok(&dir, &["status", "--porcelain=v1"]), "");
}

/// R2/B1: a branch log this commit created is removed again when the swap
/// fails with the branch unmoved: every file but the objects as it was.
#[test]
fn a_failed_swap_removes_a_branch_log_it_created() {
    let (_a, dir) = fixture("sha1", "ours");
    let common = checkout_for(&dir).unwrap().common;
    std::fs::remove_file(common.join("logs").join(BRANCH)).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let files = not_objects(&dir);
    let faults = Faults::swap(FailSwap::Before);
    let made = commit_req(&dir, &expected, &named, true, &mut |_| Ok(()));
    drop(faults);
    match made {
        Err(Stopped::Failed(e)) => assert!(e.to_string().contains("injected"), "{e}"),
        other => panic!("not failed: {other:?}"),
    }
    assert!(!common.join("logs").join(BRANCH).exists());
    assert_eq!(not_objects(&dir), files);
}

/// R2: a failed swap whose old index can't be put back either is
/// Unsettled, read back: the branch at the expected commit, the new index
/// in place, the reflogs as they were, and each path's entries before.
#[test]
fn a_failed_swap_and_restore_is_unsettled_as_read_back() {
    let (_a, dir) = fixture("sha1", "ours");
    let checkout = checkout_for(&dir).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    std::fs::write(dir.join(".mdkg/work/new.md"), "new\n").unwrap();
    let old_a = ok(&dir, &["rev-parse", ":.mdkg/work/a.md"]);
    let expected = expected_head(&dir).unwrap();
    let named = ops(&dir, &[".mdkg/work/a.md", ".mdkg/work/new.md"]);
    let logs = |c: &Checkout| {
        (
            std::fs::read(c.git_dir.join("logs/HEAD")).unwrap(),
            std::fs::read(c.common.join("logs").join(BRANCH)).unwrap(),
        )
    };
    let logs_before = logs(&checkout);
    let faults = Faults::swap(FailSwap::Before);
    FAIL_RESTORE.with(|f| f.set(true));
    let left = unsettled_of(commit_req(&dir, &expected, &named, true, &mut |_| Ok(())));
    drop(faults);
    assert_eq!(left.branch, BRANCH);
    assert_eq!(left.expected, expected.commit);
    assert_eq!(left.branch_now, BranchNow::AtExpected);
    assert_eq!(left.index_now, IndexNow::Committed);
    assert_eq!(left.reflog, ReflogNow::RolledBack);
    assert!(left.restore.as_deref().unwrap().contains("injected"));
    assert_eq!(
        left.paths,
        vec![
            PathBefore {
                path: ".mdkg/work/a.md".into(),
                entries: vec![EntryBefore {
                    stage: 0,
                    mode: 0o100644,
                    id: old_a,
                }],
            },
            PathBefore {
                path: ".mdkg/work/new.md".into(),
                entries: vec![],
            },
        ]
    );
    // The real state.
    assert_eq!(ok(&dir, &["rev-parse", BRANCH]), expected.commit);
    assert_eq!(
        ok(&dir, &["rev-parse", ":.mdkg/work/new.md"]),
        ok(&dir, &["hash-object", ".mdkg/work/new.md"])
    );
    assert_eq!(logs(&checkout), logs_before);
    assert!(!checkout.git_dir.join("index.lock").exists());
}

/// B1: a second writer that moves the branch away and back after the
/// failed transaction released its locks: its lines survive in the log
/// this commit created, which is kept; the index goes back.
#[test]
fn a_second_writer_s_lines_survive_in_a_created_log() {
    let (_a, dir) = fixture("sha1", "ours");
    let common = checkout_for(&dir).unwrap().common;
    let log = common.join("logs").join(BRANCH);
    std::fs::remove_file(&log).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let parent = expected.commit.clone();
    let other = other_commit(&dir);
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let index_before = std::fs::read(checkout_for(&dir).unwrap().git_dir.join("index")).unwrap();
    let faults = Faults::swap(FailSwap::Before);
    let writer = dir.clone();
    after_release(move || {
        ok(
            &writer,
            &["update-ref", "-m", "away", BRANCH, &other, &parent],
        );
        ok(
            &writer,
            &["update-ref", "-m", "back", BRANCH, &parent, &other],
        );
    });
    let left = unsettled_of(commit_req(&dir, &expected, &named, true, &mut |_| Ok(())));
    drop(faults);
    assert_eq!(left.branch_now, BranchNow::AtExpected);
    assert!(matches!(left.reflog, ReflogNow::MayHoldLine(_)), "{left:?}");
    assert_eq!(left.index_now, IndexNow::Original);
    assert_eq!(left.restore, None);
    // The index went back while the branch, judged unmoved, was locked.
    assert_eq!(REF_LOCK_AT_RESTORE.with(std::cell::Cell::get), Some(true));
    let text = String::from_utf8(std::fs::read(&log).unwrap()).unwrap();
    assert!(
        text.contains("\taway\n") && text.contains("\tback\n"),
        "{text}"
    );
    assert_eq!(
        std::fs::read(checkout_for(&dir).unwrap().git_dir.join("index")).unwrap(),
        index_before
    );
}

/// B1: a second writer through an intermediate symbolic ref (HEAD ->
/// alias -> branch): every ref lock is taken again before any log is
/// judged, and that writer's lines in the alias's log survive.
#[test]
fn an_intermediate_symbolic_ref_s_log_is_judged_under_its_lock() {
    let (_a, dir) = fixture("sha1", "ours");
    let checkout = checkout_for(&dir).unwrap();
    let alias = "refs/heads/alias";
    ok(&dir, &["symbolic-ref", "-m", "alias", alias, BRANCH]);
    ok(&dir, &["symbolic-ref", "HEAD", alias]);
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let parent = expected.commit.clone();
    let other = other_commit(&dir);
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let faults = Faults::swap(FailSwap::Before);
    let writer = dir.clone();
    after_release(move || {
        ok(
            &writer,
            &["update-ref", "-m", "away", alias, &other, &parent],
        );
        ok(
            &writer,
            &["update-ref", "-m", "back", alias, &parent, &other],
        );
    });
    let left = unsettled_of(commit_req(&dir, &expected, &named, true, &mut |_| Ok(())));
    drop(faults);
    // Each lock file by its folder's real path (the store names some
    // through `..`).
    let real = |p: &Path| {
        p.parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join(p.file_name().unwrap())
    };
    let held: Vec<PathBuf> =
        LOCKS_AT_ROLLBACK.with(|seen| seen.borrow().iter().map(|p| real(p)).collect());
    for lock in [
        checkout.git_dir.join("HEAD.lock"),
        checkout.common.join(format!("{alias}.lock")),
        checkout.common.join(format!("{BRANCH}.lock")),
    ] {
        assert!(held.contains(&real(&lock)), "{lock:?} not held: {held:?}");
        assert!(!lock.exists(), "{lock:?} left behind");
    }
    assert_eq!(left.branch_now, BranchNow::AtExpected);
    assert!(matches!(left.reflog, ReflogNow::MayHoldLine(_)), "{left:?}");
    let text = String::from_utf8(std::fs::read(checkout.common.join("logs").join(alias)).unwrap())
        .unwrap();
    assert!(
        text.contains("\taway\n") && text.contains("\tback\n"),
        "{text}"
    );
}

/// B2: another writer that puts the branch on this very commit after the
/// failed transaction released its locks: not taken as this commit's
/// success, but Unsettled at the prepared commit, nothing more touched.
#[test]
fn the_same_target_from_another_writer_is_unsettled() {
    let (_a, dir) = fixture("sha1", "ours");
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let parent = expected.commit.clone();
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let prepared = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let faults = Faults::swap(FailSwap::Before);
    let (writer, seen) = (dir.clone(), prepared.clone());
    after_release(move || {
        let commit = seen.borrow().clone();
        ok(
            &writer,
            &["update-ref", "-m", "theirs", BRANCH, &commit, &parent],
        );
    });
    let left = unsettled_of(commit_req(&dir, &expected, &named, true, &mut |p| {
        *prepared.borrow_mut() = p.commit.to_owned();
        Ok(())
    }));
    drop(faults);
    assert_eq!(left.prepared, *prepared.borrow());
    assert_eq!(left.branch_now, BranchNow::AtPrepared);
    assert_eq!(left.index_now, IndexNow::Committed);
    assert_eq!(left.reflog, ReflogNow::Kept);
    assert_eq!(left.restore, None);
}

/// B1: a writer that moves the branch elsewhere: Unsettled, its line
/// kept, the new index left in place.
#[test]
fn a_branch_moved_elsewhere_is_unsettled_and_left_alone() {
    let (_a, dir) = fixture("sha1", "ours");
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let parent = expected.commit.clone();
    let other = other_commit(&dir);
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let faults = Faults::swap(FailSwap::Before);
    let (writer, to) = (dir.clone(), other.clone());
    after_release(move || {
        ok(
            &writer,
            &["update-ref", "-m", "elsewhere", BRANCH, &to, &parent],
        );
    });
    let left = unsettled_of(commit_req(&dir, &expected, &named, true, &mut |_| Ok(())));
    drop(faults);
    assert_eq!(left.branch_now, BranchNow::Elsewhere(other));
    assert!(matches!(left.reflog, ReflogNow::MayHoldLine(_)), "{left:?}");
    assert_eq!(left.index_now, IndexNow::Committed);
    assert_eq!(
        ok(&dir, &["reflog", "-1", "--format=%gs", BRANCH]),
        "elsewhere"
    );
}

/// B1: removing a log this commit created fails: reported, never dropped.
#[test]
fn a_cleanup_failure_on_a_created_log_is_unsettled() {
    let (_a, dir) = fixture("sha1", "ours");
    let common = checkout_for(&dir).unwrap().common;
    let log = common.join("logs").join(BRANCH);
    std::fs::remove_file(&log).unwrap();
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let faults = Faults::swap(FailSwap::Before);
    FAIL_CLEANUP.with(|f| f.set(true));
    let left = unsettled_of(commit_req(&dir, &expected, &named, true, &mut |_| Ok(())));
    drop(faults);
    assert_eq!(left.branch_now, BranchNow::AtExpected);
    match &left.reflog {
        ReflogNow::MayHoldLine(why) => assert!(why.contains("injected"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(left.index_now, IndexNow::Original);
    assert!(log.exists());
}

/// B3: a reflog append that writes half its line, before the transaction
/// commits: the appends are taken back under the transaction's own locks
/// and the index put back (Failed, every file but the objects as it was);
/// with the restore failing too, Unsettled.
#[test]
fn a_short_reflog_append_puts_everything_back() {
    for restore_fails in [false, true] {
        let (_a, dir) = fixture("sha1", "ours");
        std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
        let expected = expected_head(&dir).unwrap();
        let named = ops(&dir, &[".mdkg/work/a.md"]);
        let files = not_objects(&dir);
        let faults = Faults;
        SHORT_WRITE.with(|f| f.set(Some(1)));
        FAIL_RESTORE.with(|f| f.set(restore_fails));
        let made = commit_req(&dir, &expected, &named, true, &mut |_| Ok(()));
        drop(faults);
        if restore_fails {
            let left = unsettled_of(made);
            assert_eq!(left.branch_now, BranchNow::AtExpected);
            assert_eq!(left.reflog, ReflogNow::RolledBack);
            assert_eq!(left.index_now, IndexNow::Committed);
        } else {
            match made {
                Err(Stopped::Failed(e)) => assert!(e.to_string().contains("half"), "{e}"),
                other => panic!("not failed: {other:?}"),
            }
            assert_eq!(not_objects(&dir), files);
        }
        assert_eq!(ok(&dir, &["rev-parse", BRANCH]), expected.commit);
    }
}

/// A fixture with `core.ignoreCase` as given and `README.md` tracked.
fn case_fixture(ignore_case: bool) -> (Scratch, PathBuf) {
    let (scratch, dir) = fixture("sha1", "case");
    ok(
        &dir,
        &["config", "core.ignoreCase", &ignore_case.to_string()],
    );
    std::fs::write(dir.join("README.md"), "readme\n").unwrap();
    ok(&dir, &["add", "README.md"]);
    ok(&dir, &["commit", "-q", "-m", "readme"]);
    (scratch, dir)
}

/// A blob of `text`, staged at `path` in the index only.
fn stage_only(dir: &Path, path: &str, text: &str) {
    let blob = ok_input(dir, &["hash-object", "-w", "--stdin"], text);
    let info = format!("100644,{blob},{path}");
    ok(dir, &["update-index", "--add", "--cacheinfo", &info]);
}

// Resolve-undo (REUC) kept and recorded (docs/design/resolve-undo.md).

/// `git <args>` in `dir`, reading `input`.
fn ok_input(dir: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn index_path(dir: &Path) -> PathBuf {
    checkout_for(dir).unwrap().git_dir.join("index")
}

fn object_format(dir: &Path) -> gix::hash::Kind {
    match ok(dir, &["rev-parse", "--show-object-format"]).as_str() {
        "sha256" => gix::hash::Kind::Sha256,
        _ => gix::hash::Kind::Sha1,
    }
}

/// The data of the index's extension `signature`, found by the commit's
/// own walk.
fn extension(dir: &Path, signature: &[u8; 4]) -> Option<Vec<u8>> {
    let bytes = std::fs::read(index_path(dir)).unwrap();
    let kind = object_format(dir);
    let payload = &bytes[..bytes.len() - kind.len_in_bytes()];
    resolve_undo::walk(payload, kind, None)
        .unwrap()
        .into_iter()
        .find(|(found, _)| *found == signature)
        .map(|(_, data)| data.to_vec())
}

fn put(dir: &Path, path: &str, text: &str) {
    std::fs::write(dir.join(path), text).unwrap();
}

/// `path` in an unresolved merge conflict (MERGE_HEAD set): base, ours
/// and theirs each their own blob.
fn merge_conflict(dir: &Path, path: &str) {
    put(dir, path, "base\n");
    ok(dir, &["add", "--", path]);
    ok(dir, &["commit", "-q", "-m", "base"]);
    ok(dir, &["checkout", "-q", "-b", "side"]);
    put(dir, path, "theirs\n");
    ok(dir, &["commit", "-q", "-a", "-m", "theirs"]);
    ok(dir, &["checkout", "-q", "mdkg-graph"]);
    put(dir, path, "ours\n");
    ok(dir, &["commit", "-q", "-a", "-m", "ours"]);
    assert!(!run(dir, &["merge", "-q", "side"]).status.success());
}

/// A resolve-undo record for `path`: a merge conflict resolved with
/// `git add` and committed (git keeps the record across commits).
fn resolved(dir: &Path, path: &str) {
    merge_conflict(dir, path);
    put(dir, path, "fixed\n");
    ok(dir, &["add", "--", path]);
    ok(dir, &["commit", "-q", "--no-verify", "-m", "merged"]);
}

/// The index at `dir` with its payload changed by `change` (given the
/// payload and the offset and length of the extension `signature`'s
/// data), and its checksum made again.
fn retouch(dir: &Path, signature: &[u8; 4], change: impl FnOnce(&mut Vec<u8>, usize, usize)) {
    retouch_sealed(dir, signature, change, Trailer::Sealed);
}

/// The trailer a retouched index gets.
#[derive(Clone, Copy)]
enum Trailer {
    /// The checksum of the changed payload.
    Sealed,
    /// All zeros, as index.skipHash writes it.
    Zero,
    /// The original checksum, which the change no longer matches.
    Kept,
}

/// [`retouch`], with the trailer `trailer`.
fn retouch_sealed(
    dir: &Path,
    signature: &[u8; 4],
    change: impl FnOnce(&mut Vec<u8>, usize, usize),
    trailer: Trailer,
) {
    let path = index_path(dir);
    let mut bytes = std::fs::read(&path).unwrap();
    let kind = object_format(dir);
    let original = bytes.split_off(bytes.len() - kind.len_in_bytes());
    let (at, len) = {
        let walked = resolve_undo::walk(&bytes, kind, None).unwrap();
        let data = walked
            .iter()
            .find(|(found, _)| *found == signature)
            .map(|(_, data)| *data)
            .unwrap();
        (data.as_ptr() as usize - bytes.as_ptr() as usize, data.len())
    };
    change(&mut bytes, at, len);
    let mut hasher = gix::hash::hasher(kind);
    hasher.update(&bytes);
    let digest = hasher.try_finalize().unwrap();
    match trailer {
        Trailer::Sealed => bytes.extend_from_slice(digest.as_slice()),
        Trailer::Zero => bytes.resize(bytes.len() + kind.len_in_bytes(), 0),
        Trailer::Kept => bytes.extend_from_slice(&original),
    }
    std::fs::write(&path, bytes).unwrap();
}

/// The raw mode of the `nth` index entry named `name` (a version 2 entry,
/// found by its name) set to `mode`, and the checksum made again: modes
/// git's own writers never store.
fn set_entry_mode(dir: &Path, name: &str, nth: usize, mode: u32) {
    let path = index_path(dir);
    let mut bytes = std::fs::read(&path).unwrap();
    let kind = object_format(dir);
    bytes.truncate(bytes.len() - kind.len_in_bytes());
    let mut needle = name.as_bytes().to_vec();
    needle.push(0);
    let fixed = 40 + kind.len_in_bytes() + 2;
    let at = (fixed..bytes.len() - needle.len())
        .filter(|&at| {
            bytes[at..].starts_with(&needle)
                && u16::from_be_bytes([bytes[at - 2], bytes[at - 1]]) & 0x0fff == name.len() as u16
        })
        .nth(nth)
        .unwrap()
        - fixed;
    bytes[at + 24..at + 28].copy_from_slice(&mode.to_be_bytes());
    let mut hasher = gix::hash::hasher(kind);
    hasher.update(&bytes);
    bytes.extend_from_slice(hasher.try_finalize().unwrap().as_slice());
    std::fs::write(&path, bytes).unwrap();
}

/// `name` committed, then left as conflict stages 1 to 3 only, each its
/// own blob.
fn staged_conflict(d: &Path, name: &str) {
    put(d, name, "base\n");
    ok(d, &["add", "--", name]);
    ok(d, &["commit", "-q", "-m", name]);
    ok(d, &["update-index", "--force-remove", "--", name]);
    let blob = |text| ok_input(d, &["hash-object", "-w", "--stdin"], text);
    let (one, two, three) = (blob("one\n"), blob("two\n"), blob("three\n"));
    ok_input(
        d,
        &["update-index", "--index-info"],
        &format!("100644 {one} 1\t{name}\n100644 {two} 2\t{name}\n100644 {three} 3\t{name}\n"),
    );
}

/// R1: a commit of an unrelated named path keeps git's resolve-undo
/// record byte for byte, and leaves out the caches git rebuilds.
#[test]
fn unrelated_resolve_undo_survives_a_named_path_commit() {
    for format in ["sha1", "sha256"] {
        let (_a, dir) = fixture(format, "ours");
        ok(&dir, &["config", "core.untrackedCache", "true"]);
        resolved(&dir, "f.txt");
        ok(&dir, &["status", "--porcelain"]);
        crate::fresh_reads();
        assert!(extension(&dir, b"UNTR").is_some(), "{format}");
        let reuc = extension(&dir, b"REUC").expect("git's record");
        let listed = ok(&dir, &["ls-files", "--resolve-undo"]);
        assert!(listed.contains("f.txt"), "{listed}");
        let f_entry = ok(&dir, &["ls-files", "-s", "--", "f.txt"]);
        put(&dir, ".mdkg/work/a.md", "edited\n");
        let made = ours(&dir, &[".mdkg/work/a.md"]).unwrap();
        assert!(made.commit.is_some());
        // Read before git touches the index again.
        assert_eq!(extension(&dir, b"REUC"), Some(reuc), "{format}");
        assert_eq!(extension(&dir, b"UNTR"), None, "{format}");
        assert_eq!(extension(&dir, b"FSMN"), None, "{format}");
        assert_eq!(ok(&dir, &["ls-files", "--resolve-undo"]), listed);
        assert_eq!(ok(&dir, &["ls-files", "-s", "--", "f.txt"]), f_entry);
        let blob = ok(&dir, &["hash-object", ".mdkg/work/a.md"]);
        assert!(ok(&dir, &["ls-files", "-s", "--", ".mdkg/work/a.md"]).contains(&blob));
        assert_eq!(ok(&dir, &["rev-parse", "HEAD:.mdkg/work/a.md"]), blob);
        assert_eq!(ok(&dir, &["status", "--porcelain"]), "");
        assert!(extension(&dir, b"UNTR").is_some(), "{format}: rebuilt");
    }
}

/// A `git add` that resolves a conflict while the commit runs refuses
/// the commit, which leaves git's index as git wrote it; the retry keeps
/// git's record.
#[test]
fn a_git_add_during_the_commit_is_kept_and_the_retry_keeps_its_record() {
    let (_a, dir) = fixture("sha1", "ours");
    merge_conflict(&dir, "f.txt");
    put(&dir, "f.txt", "fixed\n");
    put(&dir, ".mdkg/work/a.md", "edited\n");
    let expected = expected_head(&dir).unwrap();
    let mut staged = None;
    let result = commit_with(
        &dir,
        &expected,
        &write_of(".mdkg/work/a.md"),
        "m\n",
        &mut |_| {
            if staged.is_none() {
                ok(&dir, &["add", "--", "f.txt"]);
                staged = Some(std::fs::read(index_path(&dir)).unwrap());
            }
            Ok(())
        },
    );
    assert!(refused(result).contains("the index changed"));
    assert_eq!(Some(std::fs::read(index_path(&dir)).unwrap()), staged);
    let reuc = extension(&dir, b"REUC").expect("git's record of f.txt");
    ours(&dir, &[".mdkg/work/a.md"]).unwrap();
    assert_eq!(extension(&dir, b"REUC"), Some(reuc));
    let f = ok(&dir, &["ls-files", "-s", "--", "f.txt"]);
    assert!(f.ends_with(" 0\tf.txt") && f.lines().count() == 1, "{f}");
}

/// R2: a named path's conflict stages the commit drops are recorded as
/// `git commit -- <path>` records them, byte for byte, for a write, a
/// delete and a path whose record keeps a slot; `git checkout -m` brings
/// the stages back.
#[test]
fn a_dropped_conflict_is_recorded_as_git_records_it() {
    type Setup = fn(&Path);
    let cases: [(&str, Setup); 3] = [
        // Stages 1 to 3 with no MERGE_HEAD, written by `update-index`: the
        // Linux leg's git 2.43 can't stash in a SHA-256 repository ("Cannot
        // save the current status"), so no stash pop builds them.
        ("a write", |d| {
            staged_conflict(d, "g.txt");
            put(d, "g.txt", "resolved\n");
        }),
        ("a delete", |d| {
            staged_conflict(d, "g.txt");
            std::fs::remove_file(d.join("g.txt")).unwrap();
        }),
        // B7: a record for g.txt, then stages 2 and 3 only.
        ("one slot kept", |d| {
            resolved(d, "g.txt");
            ok(d, &["update-index", "--force-remove", "--", "g.txt"]);
            let two = ok_input(d, &["hash-object", "-w", "--stdin"], "two\n");
            let three = ok_input(d, &["hash-object", "-w", "--stdin"], "three\n");
            ok_input(
                d,
                &["update-index", "--index-info"],
                &format!("100644 {two} 2\tg.txt\n100644 {three} 3\tg.txt\n"),
            );
            put(d, "g.txt", "resolved\n");
        }),
    ];
    for format in ["sha1", "sha256"] {
        for (label, setup) in cases {
            let (_a, ours_dir) = fixture(format, "ours");
            let (_b, git_dir) = fixture(format, "git");
            setup(&ours_dir);
            setup(&git_dir);
            let stages = ok(&ours_dir, &["ls-files", "-s", "--", "g.txt"]);
            let before = ok(&ours_dir, &["ls-files", "--resolve-undo"]);
            let slot_1 = |listed: &str| {
                listed
                    .lines()
                    .find(|l| l.ends_with(" 1\tg.txt"))
                    .map(str::to_owned)
            };
            if label == "one slot kept" {
                assert!(slot_1(&before).is_some(), "{format}: {before}");
            }
            ours(&ours_dir, &["g.txt"]).unwrap();
            git_commit(&git_dir, &["g.txt"]);
            let recorded = extension(&ours_dir, b"REUC");
            assert!(recorded.is_some(), "{format} {label}");
            assert_eq!(recorded, extension(&git_dir, b"REUC"), "{format} {label}");
            let after = ok(&ours_dir, &["ls-files", "--resolve-undo"]);
            if label == "one slot kept" {
                assert_eq!(slot_1(&after), slot_1(&before), "{format}");
                assert_ne!(after, before, "{format}: slots 2 and 3 are the new stages");
            }
            for dir in [&ours_dir, &git_dir] {
                ok(dir, &["checkout", "-m", "--", "g.txt"]);
            }
            let back = ok(&ours_dir, &["ls-files", "-s", "--", "g.txt"]);
            assert_eq!(back, ok(&git_dir, &["ls-files", "-s", "--", "g.txt"]));
            if label != "one slot kept" {
                assert_eq!(back, stages, "{format} {label}");
            }
        }
    }
}

/// Malformed index bytes: resolve-undo data git can't read either
/// refuses with its own diagnostic; any other confirmed format failure is
/// unsupported; a file that isn't a regular one stays refused. A new blob
/// is named each time, and nothing is written, not even an object.
#[test]
fn malformed_index_bytes_change_nothing() {
    type Setup = fn(&Path);
    let cases: [(&str, Setup); 3] = [
        ("a record cut short", |d| {
            retouch(d, b"REUC", |bytes, at, len| {
                bytes.remove(at + len - 1);
                let size = u32::try_from(len - 1).unwrap().to_be_bytes();
                bytes[at - 4..at].copy_from_slice(&size);
            });
        }),
        ("a REUC size past the end", |d| {
            retouch(d, b"REUC", |bytes, at, len| {
                let size = u32::try_from(len + 100).unwrap().to_be_bytes();
                bytes[at - 4..at].copy_from_slice(&size);
            });
        }),
        ("a TREE size past the end", |d| {
            retouch(d, b"TREE", |bytes, at, _| {
                bytes[at - 4..at].copy_from_slice(&u32::MAX.to_be_bytes());
            });
        }),
    ];
    for (n, (label, setup)) in cases.into_iter().enumerate() {
        let (_a, dir) = fixture("sha1", "ours");
        resolved(&dir, "f.txt");
        ok(&dir, &["write-tree"]);
        let expected = expected_head(&dir).unwrap();
        setup(&dir);
        put(&dir, ".mdkg/work/a.md", &format!("never stored {n}\n"));
        let files = git_files(&dir);
        let result = commit_with(
            &dir,
            &expected,
            &write_of(".mdkg/work/a.md"),
            "m\n",
            &mut |_| Ok(()),
        );
        match (label, result) {
            ("a TREE size past the end", Err(Stopped::Unsupported(why))) => {
                assert!(why.contains("malformed index"), "{why}");
            }
            (_, Err(Stopped::Refused(e))) if label != "a TREE size past the end" => {
                let text = e.to_string();
                assert!(
                    text.contains("resolve-undo") && text.contains("left as it was"),
                    "{label}: {text}"
                );
            }
            (_, other) => panic!("{label}: {other:?}"),
        }
        assert_eq!(git_files(&dir), files, "{label}");
    }
    // An index that isn't a regular file stays the reader's refusal.
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    let index = index_path(&dir);
    std::fs::rename(&index, index.with_extension("real")).unwrap();
    std::os::unix::fs::symlink("index.real", &index).unwrap();
    put(&dir, ".mdkg/work/a.md", "never stored\n");
    let files = git_files(&dir);
    let result = commit_with(
        &dir,
        &expected,
        &write_of(".mdkg/work/a.md"),
        "m\n",
        &mut |_| Ok(()),
    );
    assert!(matches!(result, Err(Stopped::Refused(_))), "{result:?}");
    assert_eq!(git_files(&dir), files);
}

/// A present index git wrote with no checksum (feature.manyFiles turns on
/// index.skipHash without setting it) is unsupported.
#[test]
fn an_index_without_its_checksum_is_unsupported() {
    let (_a, dir) = fixture("sha1", "ours");
    let expected = expected_head(&dir).unwrap();
    ok(&dir, &["config", "feature.manyFiles", "true"]);
    ok(&dir, &["config", "index.version", "2"]);
    ok(&dir, &["update-index", "--force-write-index"]);
    let bytes = std::fs::read(index_path(&dir)).unwrap();
    assert!(bytes[bytes.len() - 20..].iter().all(|b| *b == 0));
    crate::fresh_reads();
    put(&dir, ".mdkg/work/a.md", "never stored\n");
    let files = git_files(&dir);
    match commit_with(
        &dir,
        &expected,
        &write_of(".mdkg/work/a.md"),
        "m\n",
        &mut |_| Ok(()),
    ) {
        Err(Stopped::Unsupported(why)) => assert!(why.contains("without its checksum"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(git_files(&dir), files);
}

/// B6: with a quiet fsmonitor hook (git runs `/usr/bin/true` itself, no
/// daemon), the commit leaves FSMN out, so a change git's next status
/// makes is seen, and git writes FSMN again.
#[test]
fn a_quiet_fsmonitor_hook_cannot_hide_a_change_after_the_commit() {
    let (_a, dir) = fixture("sha1", "ours");
    ok(&dir, &["config", "core.fsmonitor", "/usr/bin/true"]);
    ok(&dir, &["config", "core.fsmonitorHookVersion", "1"]);
    ok(&dir, &["status", "--porcelain"]);
    crate::fresh_reads();
    assert!(extension(&dir, b"FSMN").is_some());
    put(&dir, ".mdkg/work/a.md", "edited\n");
    ours(&dir, &[".mdkg/work/a.md"]).unwrap();
    assert_eq!(extension(&dir, b"FSMN"), None);
    put(&dir, "src/x.rs", "fn changed_after() {}\n");
    let status = ok(&dir, &["status", "--porcelain"]);
    assert!(status.contains("M src/x.rs"), "{status}");
    assert!(extension(&dir, b"FSMN").is_some());
}

/// Indexes git writes that the walk must read: an extended-flags entry
/// (version 3), EOIE with IEOT, and the empty REUC `git checkout -m`
/// leaves, which is dropped on write.
#[test]
fn indexes_with_extended_flags_eoie_ieot_or_an_empty_reuc_commit() {
    let (_a, dir) = fixture("sha1", "ours");
    ok(&dir, &["update-index", "--skip-worktree", "--", "src/x.rs"]);
    assert_eq!(
        std::fs::read(index_path(&dir)).unwrap()[4..8],
        3u32.to_be_bytes()
    );
    put(&dir, ".mdkg/work/a.md", "edited\n");
    ours(&dir, &[".mdkg/work/a.md"]).unwrap();
    assert!(ok(&dir, &["ls-files", "-v", "--", "src/x.rs"]).starts_with("S "));

    let (_b, dir) = fixture("sha1", "ours");
    ok(&dir, &["config", "index.recordEndOfIndexEntries", "true"]);
    ok(&dir, &["config", "index.recordOffsetTable", "true"]);
    ok(&dir, &["config", "index.threads", "2"]);
    ok(&dir, &["update-index", "--force-write-index"]);
    crate::fresh_reads();
    assert!(extension(&dir, b"EOIE").is_some() && extension(&dir, b"IEOT").is_some());
    put(&dir, ".mdkg/work/a.md", "edited\n");
    ours(&dir, &[".mdkg/work/a.md"]).unwrap();

    let (_c, dir) = fixture("sha1", "ours");
    resolved(&dir, "g.txt");
    ok(&dir, &["checkout", "-m", "--", "g.txt"]);
    assert_eq!(extension(&dir, b"REUC"), Some(Vec::new()));
    put(&dir, ".mdkg/work/a.md", "edited\n");
    ours(&dir, &[".mdkg/work/a.md"]).unwrap();
    assert_eq!(extension(&dir, b"REUC"), None);
    assert_eq!(
        ok(&dir, &["ls-files", "-s", "--", "g.txt"]).lines().count(),
        3
    );
}

/// F1: a conflict stage of mode zero is recorded as git records it: `0`
/// and no object, so the record after it still reads. Byte-equal to
/// `git commit -- g.txt` on a twin.
#[test]
fn a_zero_mode_conflict_stage_is_recorded_as_git_records_it() {
    fn setup(d: &Path) {
        resolved(d, "f.txt");
        put(d, "g.txt", "base\n");
        ok(d, &["add", "--", "g.txt"]);
        ok(d, &["commit", "-q", "-m", "g"]);
        ok(d, &["update-index", "--force-remove", "--", "g.txt"]);
        let blob = |text| ok_input(d, &["hash-object", "-w", "--stdin"], text);
        let (one, two, three) = (blob("one\n"), blob("two\n"), blob("three\n"));
        ok_input(
            d,
            &["update-index", "--index-info"],
            &format!("100644 {one} 1\tg.txt\n100644 {two} 2\tg.txt\n100644 {three} 3\tg.txt\n"),
        );
        // Stage 2's mode made zero, the rest of the index (its REUC for
        // f.txt) as it was.
        let path = index_path(d);
        let kind = object_format(d);
        let mut file =
            gix::index::File::at(&path, kind, false, gix::index::decode::Options::default())
                .unwrap();
        let at = file
            .entry_index_by_path_and_stage(BStr::new("g.txt"), Stage::Ours)
            .unwrap();
        file.entries_mut()[at].mode = Mode::empty();
        let bytes = std::fs::read(&path).unwrap();
        let payload = &bytes[..bytes.len() - kind.len_in_bytes()];
        let walked = resolve_undo::walk(payload, kind, None).unwrap();
        let (_, data) = walked.iter().find(|(s, _)| *s == b"REUC").unwrap();
        let records = resolve_undo::decode(data, kind).unwrap();
        std::fs::write(
            &path,
            resolve_undo::encode_index(&file, &records, kind).unwrap(),
        )
        .unwrap();
        put(d, "g.txt", "resolved\n");
    }
    let (_a, ours_dir) = fixture("sha1", "ours");
    let (_b, git_dir) = fixture("sha1", "git");
    setup(&ours_dir);
    setup(&git_dir);
    assert!(ok(&ours_dir, &["ls-files", "-s", "--", "g.txt"]).contains("000000 "));
    ours(&ours_dir, &["g.txt"]).unwrap();
    git_commit(&git_dir, &["g.txt"]);
    let recorded = extension(&ours_dir, b"REUC");
    assert_eq!(recorded, extension(&git_dir, b"REUC"));
    let listed = ok(&ours_dir, &["ls-files", "--resolve-undo"]);
    assert!(
        listed.contains("\tf.txt") && listed.contains("\tg.txt"),
        "{listed}"
    );
}

/// F2: malformed REUC data refuses, with the index left as it was and no
/// hand-off to git, when its size field is cut short and when the index
/// has no checksum. A new blob is named, and nothing is written.
#[test]
fn malformed_reuc_refuses_with_no_checksum_or_a_cut_size() {
    type Setup = fn(&Path);
    let cases: [(&str, Setup); 3] = [
        ("a REUC size field cut short", |d| {
            retouch(d, b"REUC", |bytes, at, _| bytes.truncate(at - 2));
        }),
        ("a record cut short with no checksum", |d| {
            retouch_sealed(
                d,
                b"REUC",
                |bytes, at, len| {
                    bytes.remove(at + len - 1);
                    let size = u32::try_from(len - 1).unwrap().to_be_bytes();
                    bytes[at - 4..at].copy_from_slice(&size);
                },
                Trailer::Zero,
            );
        }),
        // V2 F2: the original checksum kept over a damaged record, so
        // gix's own read fails on it.
        ("a record cut short under its old checksum", |d| {
            retouch_sealed(
                d,
                b"REUC",
                |bytes, at, len| {
                    bytes.remove(at + len - 1);
                    let size = u32::try_from(len - 1).unwrap().to_be_bytes();
                    bytes[at - 4..at].copy_from_slice(&size);
                },
                Trailer::Kept,
            );
        }),
    ];
    for (n, (label, setup)) in cases.into_iter().enumerate() {
        let (_a, dir) = fixture("sha1", "ours");
        resolved(&dir, "f.txt");
        let expected = expected_head(&dir).unwrap();
        setup(&dir);
        put(
            &dir,
            ".mdkg/work/a.md",
            &format!("never stored either {n}\n"),
        );
        let files = git_files(&dir);
        let result = commit_with(
            &dir,
            &expected,
            &write_of(".mdkg/work/a.md"),
            "m\n",
            &mut |_| Ok(()),
        );
        let text = refused(result);
        assert!(
            text.contains("resolve-undo") && text.contains("left as it was"),
            "{label}: {text}"
        );
        assert_eq!(git_files(&dir), files, "{label}");
    }
}

/// V2 F1: conflict stages all of mode zero write no record, as git's
/// reader refuses the whole extension when such a record comes last.
/// With the path sorting first and last, git still lists every other
/// record, and the REUC is the one there before.
#[test]
fn all_zero_dropped_stages_write_no_record_first_or_last() {
    for name in ["a.txt", "z.txt"] {
        let (_a, dir) = fixture("sha1", "ours");
        resolved(&dir, "f.txt");
        staged_conflict(&dir, name);
        for nth in 0..3 {
            set_entry_mode(&dir, name, nth, 0);
        }
        let reuc = extension(&dir, b"REUC");
        let listed = ok(&dir, &["ls-files", "--resolve-undo"]);
        assert!(listed.contains("\tf.txt"), "{listed}");
        put(&dir, name, "resolved\n");
        ours(&dir, &[name]).unwrap();
        assert_eq!(extension(&dir, b"REUC"), reuc, "{name}");
        assert_eq!(ok(&dir, &["ls-files", "--resolve-undo"]), listed, "{name}");
    }
}

/// V2 F4: a conflict stage whose raw mode gix would change (100664 read
/// as 100644) is unsupported, before anything is written.
#[test]
fn a_stage_mode_gix_would_change_is_unsupported() {
    let (_a, dir) = fixture("sha1", "ours");
    resolved(&dir, "f.txt");
    staged_conflict(&dir, "g.txt");
    set_entry_mode(&dir, "g.txt", 1, 0o100664);
    let expected = expected_head(&dir).unwrap();
    put(&dir, "g.txt", "resolved\n");
    let files = git_files(&dir);
    match commit_with(&dir, &expected, &write_of("g.txt"), "m\n", &mut |_| Ok(())) {
        Err(Stopped::Unsupported(why)) => assert!(why.contains("mode 100664"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(git_files(&dir), files);
}

/// V3 F2: malformed REUC data refuses ahead of every unsupported layout,
/// config-driven ones included (index.skipHash, core.symlinks off), from
/// the head read and from the commit, so the commit is never handed to
/// git, which would drop the data.
#[test]
fn malformed_reuc_refuses_ahead_of_index_skip_hash() {
    malformed_reuc_refuses_ahead_of("index.skipHash", "true");
}

#[test]
fn malformed_reuc_refuses_ahead_of_symlinks_switched_off() {
    malformed_reuc_refuses_ahead_of("core.symlinks", "false");
}

fn malformed_reuc_refuses_ahead_of(key: &str, value: &str) {
    {
        let (_a, dir) = fixture("sha1", "ours");
        resolved(&dir, "f.txt");
        let expected = expected_head(&dir).unwrap();
        retouch(&dir, b"REUC", |bytes, at, len| {
            bytes.remove(at + len - 1);
            let size = u32::try_from(len - 1).unwrap().to_be_bytes();
            bytes[at - 4..at].copy_from_slice(&size);
        });
        ok(&dir, &["config", key, value]);
        crate::fresh_reads();
        put(&dir, ".mdkg/work/a.md", &format!("never stored by {key}\n"));
        let files = git_files(&dir);
        let reuc_refusal = |stopped: Stopped| match stopped {
            Stopped::Refused(e) => {
                let text = e.to_string();
                assert!(
                    text.contains("resolve-undo") && text.contains("left as it was"),
                    "{key}: {text}"
                );
            }
            other => panic!("{key}: {other:?}"),
        };
        reuc_refusal(expected_head(&dir).unwrap_err());
        reuc_refusal(
            commit_with(
                &dir,
                &expected,
                &write_of(".mdkg/work/a.md"),
                "m\n",
                &mut |_| Ok(()),
            )
            .unwrap_err(),
        );
        assert_eq!(git_files(&dir), files, "{key}");
        // Without the damage, the same setting is still unsupported.
        let (_b, clean) = fixture("sha1", "ours");
        resolved(&clean, "f.txt");
        ok(&clean, &["config", key, value]);
        crate::fresh_reads();
        assert!(
            matches!(expected_head(&clean), Err(Stopped::Unsupported(_))),
            "{key}"
        );
    }
}

/// `name` named as a write (or a delete when it's gone), at HEAD now.
fn commit_one(dir: &Path, name: &str) -> Result<Committed, Stopped> {
    let expected = expected_head(dir)?;
    commit_req(dir, &expected, &ops(dir, &[name]), false, &mut |_| Ok(()))
}

/// R3, on every host: the index holding both `README.md` and
/// `README.MD` refuses `README.md` (all spellings, not one match).
#[test]
fn an_index_holding_two_spellings_refuses_either() {
    let (_s, dir) = case_fixture(true);
    stage_only(&dir, "README.MD", "other\n");
    std::fs::write(dir.join("README.md"), "edited\n").unwrap();
    let files = git_files(&dir);
    assert_eq!(
        refusal_of(commit_one(&dir, "README.md")),
        Refusal::FoldsOnto {
            path: "README.md".into(),
            entry: "README.MD".into(),
            in_head: false,
        }
    );
    assert_eq!(git_files(&dir), files);
}

/// R3: a staged file `DOCS` refuses `docs/new.md` (a file where a folder
/// above the named path goes, spelled otherwise).
#[test]
fn a_staged_file_folding_onto_a_folder_refuses() {
    let (_s, dir) = case_fixture(true);
    stage_only(&dir, "DOCS", "a file\n");
    std::fs::create_dir(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs/new.md"), "new\n").unwrap();
    let files = git_files(&dir);
    assert_eq!(
        refusal_of(commit_one(&dir, "docs/new.md")),
        Refusal::FoldsOnto {
            path: "docs/new.md".into(),
            entry: "DOCS".into(),
            in_head: false,
        }
    );
    assert_eq!(git_files(&dir), files);
}

/// R3: `README.MD` named with `README.md` in HEAD refuses (HEAD first).
#[test]
fn a_name_folding_onto_head_refuses() {
    let (_s, dir) = case_fixture(true);
    std::fs::write(dir.join("README.MD"), "edited\n").unwrap();
    let files = git_files(&dir);
    assert_eq!(
        refusal_of(commit_one(&dir, "README.MD")),
        Refusal::FoldsOnto {
            path: "README.MD".into(),
            entry: "README.md".into(),
            in_head: true,
        }
    );
    assert_eq!(git_files(&dir), files);
}

/// R3: with core.ignoreCase on, a non-ASCII name refuses before any read.
#[test]
fn a_non_ascii_name_refuses_with_ignore_case_on() {
    let (_s, dir) = case_fixture(true);
    std::fs::write(dir.join("\u{e9}.md"), "e\n").unwrap();
    let files = git_files(&dir);
    assert_eq!(
        refusal_of(commit_one(&dir, "\u{e9}.md")),
        Refusal::NonAscii {
            path: "\u{e9}.md".into()
        }
    );
    assert_eq!(git_files(&dir), files);
}

/// R3: tracked `README.MD` renamed on the disk to `README.md`, then named
/// a delete as `README.MD`: the disk's other spelling refuses (on a
/// case-sensitive disk the name is truly gone; on a folding one it's
/// found as the other spelling).
#[test]
fn a_delete_of_a_name_the_disk_spells_otherwise_refuses() {
    let (_s, dir) = fixture("sha1", "case");
    ok(&dir, &["config", "core.ignoreCase", "true"]);
    std::fs::write(dir.join("README.MD"), "readme\n").unwrap();
    ok(&dir, &["add", "README.MD"]);
    ok(&dir, &["commit", "-q", "-m", "readme"]);
    std::fs::rename(dir.join("README.MD"), dir.join("README.md")).unwrap();
    let expected = expected_head(&dir).unwrap();
    let named = [Named {
        path: "README.MD".into(),
        op: Op::Delete,
    }];
    let files = git_files(&dir);
    let made = commit_req(&dir, &expected, &named, false, &mut |_| Ok(()));
    assert_eq!(
        refusal_of(made),
        Refusal::SpelledOtherwiseOnDisk {
            path: "README.MD".into(),
            disk: "README.md".into(),
        }
    );
    assert_eq!(git_files(&dir), files);
}

/// R3: an invalid core.ignoreCase refuses any commit, as git refuses
/// one. An include that could set it (which the in-process read doesn't
/// follow) leaves it unknown: a non-ASCII name refuses, the alias checks
/// run with core.ignoreCase off, and a plain ASCII name commits.
#[test]
fn a_case_setting_that_can_t_be_read_is_never_taken_as_off() {
    let (_s, dir) = case_fixture(true);
    ok(&dir, &["config", "core.ignoreCase", "maybe"]);
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let files = git_files(&dir);
    assert!(matches!(
        refusal_of(commit_one(&dir, ".mdkg/work/a.md")),
        Refusal::CaseConfig { .. }
    ));
    assert_eq!(git_files(&dir), files);

    let (_s, dir) = case_fixture(false);
    ok(&dir, &["config", "include.path", "other.cfg"]);
    std::fs::write(dir.join("\u{e9}.md"), "e\n").unwrap();
    std::fs::write(dir.join("README.MD"), "edited\n").unwrap();
    let files = git_files(&dir);
    assert!(matches!(
        refusal_of(commit_one(&dir, "\u{e9}.md")),
        Refusal::CaseConfig { .. }
    ));
    assert_eq!(
        refusal_of(commit_one(&dir, "README.MD")),
        Refusal::FoldsOnto {
            path: "README.MD".into(),
            entry: "README.md".into(),
            in_head: true,
        }
    );
    assert_eq!(git_files(&dir), files);
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    assert!(
        commit_one(&dir, ".mdkg/work/a.md")
            .unwrap()
            .commit
            .is_some()
    );
}

/// B6: on a case-sensitive host with core.ignoreCase off, tracked `A.md`
/// doesn't block a new `a.md` (no fold check runs).
#[cfg(not(target_vendor = "apple"))]
#[test]
fn a_case_sensitive_checkout_keeps_names_apart() {
    let (_s, dir) = fixture("sha1", "case");
    ok(&dir, &["config", "core.ignoreCase", "false"]);
    std::fs::write(dir.join("A.md"), "upper\n").unwrap();
    ok(&dir, &["add", "A.md"]);
    ok(&dir, &["commit", "-q", "-m", "upper"]);
    std::fs::write(dir.join("a.md"), "lower\n").unwrap();
    assert!(commit_one(&dir, "a.md").unwrap().commit.is_some());
    assert_eq!(
        ok(&dir, &["ls-files"])
            .lines()
            .filter(|l| l.ends_with(".md") && !l.contains('/'))
            .count(),
        2
    );
}

/// R3 on Apple, under each core.ignoreCase: `README.MD` named with only
/// `README.md` on the disk (untracked) refuses the disk's spelling.
#[cfg(target_vendor = "apple")]
#[test]
fn on_apple_a_name_the_disk_spells_otherwise_refuses() {
    for ignore_case in [true, false] {
        let (_s, dir) = fixture("sha1", "case");
        ok(
            &dir,
            &["config", "core.ignoreCase", &ignore_case.to_string()],
        );
        std::fs::write(dir.join("README.md"), "readme\n").unwrap();
        let files = git_files(&dir);
        assert_eq!(
            refusal_of(commit_one(&dir, "README.MD")),
            Refusal::SpelledOtherwiseOnDisk {
                path: "README.MD".into(),
                disk: "README.md".into(),
            },
            "ignoreCase {ignore_case}"
        );
        assert_eq!(git_files(&dir), files);
    }
}

/// R3 on Apple with core.ignoreCase off, under each precomposeUnicode:
/// names with more than one Unicode spelling refuse Precomposition; `K.md`
/// with the Kelvin sign's `\u{212a}.md` in HEAD refuses FoldsOnto; `文.md`
/// (one spelling) and an ASCII name commit.
#[cfg(target_vendor = "apple")]
#[test]
fn on_apple_names_with_two_unicode_spellings_refuse() {
    for precompose in ["true", "false"] {
        let (_s, dir) = fixture("sha1", "unicode");
        ok(&dir, &["config", "core.ignoreCase", "false"]);
        ok(&dir, &["config", "core.precomposeUnicode", precompose]);
        for name in [
            "\u{e9}.md",
            "e\u{301}.md",
            "\u{1f600}e\u{301}.md",
            "\u{212a}.md",
        ] {
            let files = git_files(&dir);
            assert_eq!(
                refusal_of(commit_one(&dir, name)),
                Refusal::Precomposition { path: name.into() },
                "{name:?}, precompose {precompose}"
            );
            assert_eq!(git_files(&dir), files);
        }
        // HEAD tracks the Kelvin sign's name, which the disk opens as K.md.
        ok(&dir, &["config", "core.precomposeUnicode", "false"]);
        stage_only(&dir, "\u{212a}.md", "kelvin\n");
        ok(&dir, &["commit", "-q", "-m", "kelvin"]);
        ok(&dir, &["update-index", "--force-remove", "\u{212a}.md"]);
        ok(&dir, &["config", "core.precomposeUnicode", precompose]);
        std::fs::write(dir.join("K.md"), "k\n").unwrap();
        let files = git_files(&dir);
        assert_eq!(
            refusal_of(commit_one(&dir, "K.md")),
            Refusal::FoldsOnto {
                path: "K.md".into(),
                entry: "\u{212a}.md".into(),
                in_head: true,
            },
            "precompose {precompose}"
        );
        assert_eq!(git_files(&dir), files);
        std::fs::remove_file(dir.join("K.md")).unwrap();
        // One spelling only: commits.
        std::fs::write(dir.join("\u{6587}.md"), "wen\n").unwrap();
        assert!(commit_one(&dir, "\u{6587}.md").unwrap().commit.is_some());
        std::fs::write(dir.join(".mdkg/work/a.md"), precompose).unwrap();
        assert!(
            commit_one(&dir, ".mdkg/work/a.md")
                .unwrap()
                .commit
                .is_some()
        );
    }
}

/// B5 on Apple: combining marks in another canonical order alias: HEAD
/// tracks `q\u{301}\u{323}.md`, and `q\u{323}\u{301}.md` (its canonical
/// order, which passes the name's own check) refuses FoldsOnto.
#[cfg(target_vendor = "apple")]
#[test]
fn on_apple_reordered_combining_marks_fold_onto_head() {
    let (_s, dir) = fixture("sha1", "unicode");
    ok(&dir, &["config", "core.ignoreCase", "false"]);
    ok(&dir, &["config", "core.precomposeUnicode", "false"]);
    let tracked = "q\u{301}\u{323}.md";
    let named = "q\u{323}\u{301}.md";
    stage_only(&dir, tracked, "q\n");
    ok(&dir, &["commit", "-q", "-m", "q"]);
    ok(&dir, &["update-index", "--force-remove", tracked]);
    std::fs::write(dir.join(named), "q again\n").unwrap();
    let files = git_files(&dir);
    assert_eq!(
        refusal_of(commit_one(&dir, named)),
        Refusal::FoldsOnto {
            path: named.into(),
            entry: tracked.into(),
            in_head: true,
        }
    );
    assert_eq!(git_files(&dir), files);
}

/// B1: a log is taken back only while it's the very file appended to and
/// ends with exactly this commit's line. Another writer that rewrites
/// that line in place (same length), or puts a byte-identical copy in the
/// log's place (another file), leaves it as it is, reported.
#[test]
fn a_log_rewritten_or_replaced_by_another_writer_is_left_alone() {
    for replace in [false, true] {
        let (_a, dir) = fixture("sha1", "ours");
        let log = checkout_for(&dir).unwrap().common.join("logs").join(BRANCH);
        std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
        let expected = expected_head(&dir).unwrap();
        let named = ops(&dir, &[".mdkg/work/a.md"]);
        let faults = Faults::swap(FailSwap::Before);
        let at = log.clone();
        after_release(move || {
            let mut bytes = std::fs::read(&at).unwrap();
            if replace {
                let copy = at.with_extension("copy");
                std::fs::write(&copy, &bytes).unwrap();
                std::fs::rename(&copy, &at).unwrap();
            } else {
                // The last line's message, same length, other bytes.
                let end = bytes.len() - 2;
                bytes[end] = if bytes[end] == b'x' { b'y' } else { b'x' };
                std::fs::write(&at, &bytes).unwrap();
            }
        });
        let left = unsettled_of(commit_req(&dir, &expected, &named, true, &mut |_| Ok(())));
        drop(faults);
        assert_eq!(left.branch_now, BranchNow::AtExpected);
        match &left.reflog {
            ReflogNow::MayHoldLine(why) => assert!(why.contains("changed since"), "{why}"),
            other => panic!("replace {replace}: {other:?}"),
        }
        assert_eq!(left.index_now, IndexNow::Original);
        // The log still ends with a line for the commit's move.
        let text = String::from_utf8(std::fs::read(&log).unwrap()).unwrap();
        assert!(
            text.lines().last().unwrap().starts_with(&expected.commit),
            "{text}"
        );
    }
}

/// V4 F2: every truncation point of git's REUC extension, its size field
/// kept or adjusted to what is left, under index.skipHash on and off, in a
/// version 2, 3 and 4 index of both hash formats: the head read never
/// answers Unsupported, and the commit refuses with the REUC refusal (the
/// index left as it was, no hand-off to git). An adjusted cut to zero
/// bytes leaves a valid empty REUC, so it isn't a truncation.
#[test]
fn every_truncation_of_reuc_refuses_the_commit() {
    let is_refusal = |stopped: &Stopped| match stopped {
        Stopped::Refused(e) => {
            let text = e.to_string();
            text.contains("resolve-undo") && text.contains("left as it was")
        }
        _ => false,
    };
    for format in ["sha1", "sha256"] {
        for version in [2u32, 3, 4] {
            let (_a, dir) = fixture(format, "ours");
            resolved(&dir, "f.txt");
            match version {
                3 => ok(&dir, &["update-index", "--skip-worktree", "--", "src/x.rs"]),
                4 => ok(&dir, &["update-index", "--index-version", "4"]),
                _ => String::new(),
            };
            let expected = expected_head(&dir).unwrap();
            put(&dir, ".mdkg/work/a.md", "edited\n");
            let path = index_path(&dir);
            let kind = object_format(&dir);
            let original = std::fs::read(&path).unwrap();
            assert_eq!(original[4..8], version.to_be_bytes(), "{format}");
            let payload = &original[..original.len() - kind.len_in_bytes()];
            let resolve_undo::Located::Found(data) = resolve_undo::locate(payload, kind) else {
                panic!("{format} v{version}: no REUC");
            };
            assert_eq!(resolve_undo::decode(data, kind).unwrap().len(), 1);
            let reuc_at = data.as_ptr() as usize - payload.as_ptr() as usize - 8;
            let extension = 8 + data.len();
            for skip in [false, true] {
                ok(
                    &dir,
                    &[
                        "config",
                        "index.skipHash",
                        if skip { "true" } else { "false" },
                    ],
                );
                crate::fresh_reads();
                for cut in 1..extension {
                    for adjusted in [false, true] {
                        if adjusted && cut <= 8 {
                            continue;
                        }
                        let mut bytes = payload[..reuc_at + cut].to_vec();
                        if adjusted {
                            let size = u32::try_from(cut - 8).unwrap().to_be_bytes();
                            bytes[reuc_at + 4..reuc_at + 8].copy_from_slice(&size);
                        }
                        if skip {
                            bytes.resize(bytes.len() + kind.len_in_bytes(), 0);
                        } else {
                            let mut hasher = gix::hash::hasher(kind);
                            hasher.update(&bytes);
                            bytes.extend_from_slice(hasher.try_finalize().unwrap().as_slice());
                        }
                        std::fs::write(&path, &bytes).unwrap();
                        let case = format!(
                            "{format} v{version} skipHash {skip} cut {cut} adjusted {adjusted}"
                        );
                        if let Err(stopped) = expected_head(&dir) {
                            assert!(is_refusal(&stopped), "{case}: {stopped:?}");
                        }
                        let made = commit_with(
                            &dir,
                            &expected,
                            &write_of(".mdkg/work/a.md"),
                            "m\n",
                            &mut |_| Ok(()),
                        );
                        assert!(made.as_ref().is_err_and(is_refusal), "{case}: {made:?}");
                        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{case}");
                    }
                }
            }
        }
    }
}

/// B1, the ruling of 2026-11-27: when a ref lock the failed transaction held
/// can't be taken again (another holder keeps it), the branch isn't read
/// or judged and nothing is undone: Unsettled with the branch unread, the
/// new index left in place (no restore tried), every log kept, and the
/// other holder's lock untouched.
#[test]
fn a_contended_ref_lock_leaves_the_swap_unjudged() {
    let (_a, dir) = fixture("sha1", "ours");
    let checkout = checkout_for(&dir).unwrap();
    let branch_lock = checkout.common.join(format!("{BRANCH}.lock"));
    std::fs::write(dir.join(".mdkg/work/a.md"), "edited\n").unwrap();
    let expected = expected_head(&dir).unwrap();
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let faults = Faults::swap(FailSwap::Before);
    let held = branch_lock.clone();
    after_release(move || std::fs::write(&held, "another holder\n").unwrap());
    REF_LOCK_AT_RESTORE.with(|held| held.set(None));
    let left = unsettled_of(commit_req(&dir, &expected, &named, true, &mut |_| Ok(())));
    drop(faults);
    match &left.branch_now {
        BranchNow::Unread(why) => assert!(why.contains("can't be locked again"), "{why}"),
        other => panic!("judged: {other:?}"),
    }
    match &left.reflog {
        ReflogNow::MayHoldLine(why) => assert!(why.contains("can't be locked again"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(left.index_now, IndexNow::Committed);
    assert_eq!(left.restore, None);
    assert_eq!(REF_LOCK_AT_RESTORE.with(std::cell::Cell::get), None);
    // The other holder's lock is as it left it; the branch didn't move;
    // the new index stays (the named file staged as committed).
    assert_eq!(std::fs::read(&branch_lock).unwrap(), b"another holder\n");
    std::fs::remove_file(&branch_lock).unwrap();
    assert_eq!(ok(&dir, &["rev-parse", BRANCH]), expected.commit);
    assert_eq!(
        ok(&dir, &["rev-parse", ":.mdkg/work/a.md"]),
        ok(&dir, &["hash-object", ".mdkg/work/a.md"])
    );
    for lock in [
        checkout.git_dir.join("HEAD.lock"),
        checkout.git_dir.join("index.lock"),
    ] {
        assert!(!lock.exists(), "{lock:?} left behind");
    }
}

/// KCOMMITGAPS F4 (review 1): a commit whose new index is the very bytes
/// of the old one (its file already staged as committed, the branch moved
/// back to the parent), with a failed swap and a successful restore, is
/// Failed: restored is restored, not Unsettled.
#[test]
fn a_restored_index_that_matches_the_new_one_is_failed() {
    let (_a, dir) = fixture("sha1", "ours");
    let file = dir.join(".mdkg/work/a.md");
    std::fs::write(&file, "edited\n").unwrap();
    // Old enough that the index never takes the file for racily clean.
    let past = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(past)
        .unwrap();
    let named = ops(&dir, &[".mdkg/work/a.md"]);
    let parent = expected_head(&dir).unwrap().commit;
    let made = commit_req(
        &dir,
        &expected_head(&dir).unwrap(),
        &named,
        true,
        &mut |_| Ok(()),
    )
    .unwrap()
    .commit
    .unwrap();
    // The branch back on the parent, the index and worktree kept.
    ok(&dir, &["update-ref", BRANCH, &parent, &made]);
    let index = checkout_for(&dir).unwrap().git_dir.join("index");
    let before = std::fs::read(&index).unwrap();
    let files = not_objects(&dir);
    let faults = Faults::swap(FailSwap::Before);
    let again = commit_req(
        &dir,
        &expected_head(&dir).unwrap(),
        &named,
        true,
        &mut |_| Ok(()),
    );
    drop(faults);
    match again {
        Err(Stopped::Failed(e)) => assert!(e.to_string().contains("injected"), "{e}"),
        other => panic!("not failed: {other:?}"),
    }
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert_eq!(not_objects(&dir), files);
}
