//! Each named-path commit is compared with `git commit -- <file>...` made
//! on a twin repository: the same tree, the same index, the same status
//! after it, and a repository `git fsck` passes. Then the contract
//! KCOMMITCAS adds (B0 §6): the expected head binds repository, worktree,
//! branch and commit; every named operation reaches the check; three
//! outcomes by type; and `settle` after a crash.

use super::*;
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
    ok(&nested, &["init", "-q"]);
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
    };
    FAIL_SWAP.with(|f| f.set(true));
    let result = commit_at(&dir, &request, &mut |_| Ok(()), &mut |p| {
        prepared = Some(p.commit.to_owned());
        Ok(())
    });
    FAIL_SWAP.with(|f| f.set(false));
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
