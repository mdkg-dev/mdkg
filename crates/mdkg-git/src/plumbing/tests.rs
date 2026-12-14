//! Each shape [`answer`] reads is compared with what git prints and exits
//! with on the same repository; each write with the object or ref git
//! writes.

use super::*;
use std::path::PathBuf;
use std::process::Command;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status()
            .ok();
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn git_in(dir: &Path, args: &[&str], input: Option<&[u8]>) -> std::process::Output {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "T")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "T")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.unwrap_or_default()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = git_in(dir, args, None);
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Fixture {
    _scratch: Scratch,
    top: PathBuf,
    common: PathBuf,
    /// The graph branch's commits, oldest first.
    commits: Vec<String>,
}

const GRAPH: &str = "refs/heads/mdkg-graph";

/// A repository with a graph branch of three commits (the second's
/// subject carries a request marker, the third's body a copy of it), a
/// pending ref, a symbolic ref chain and a linked worktree.
fn fixture(format: &str) -> Fixture {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mdkg-plumbing-{}-{id}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let scratch = Scratch(dir.clone());
    let top = dir.join("repo");
    std::fs::create_dir(&top).unwrap();
    ok(
        &top,
        &[
            "init",
            "-q",
            "-b",
            "trunk",
            &format!("--object-format={format}"),
        ],
    );
    std::fs::write(top.join("code.rs"), "fn main() {}\n").unwrap();
    ok(&top, &["add", "code.rs"]);
    ok(&top, &["commit", "-q", "-m", "code"]);
    ok(&top, &["checkout", "-q", "--orphan", "mdkg-graph"]);
    ok(&top, &["rm", "-q", "-r", "--cached", "."]);
    std::fs::remove_file(top.join("code.rs")).unwrap();
    let write = |p: &str, text: &str| {
        let path = top.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let mut commits = Vec::new();
    write(".mdkg/config.json", "{\"graph_id\": \"g\"}\n");
    write(".mdkg/work/a.md", "alpha\n");
    write(".mdkg/work/sub/b.md", "beta\n");
    write(".mdkg/design/d.md", "design\n");
    write(".mdkgx/other.md", "not under .mdkg\n");
    ok(&top, &["add", "-A"]);
    ok(&top, &["commit", "-q", "-m", "mdkg: init"]);
    commits.push(ok(&top, &["rev-parse", "HEAD"]));
    write(".mdkg/work/a.md", "alpha two\n");
    write(".mdkg/work/c.md", "gamma\n");
    ok(&top, &["add", "-A"]);
    ok(
        &top,
        &[
            "commit",
            "-q",
            "-m",
            "mdkg: new task [req-1 fp-1]\n\nTrailer: x",
        ],
    );
    commits.push(ok(&top, &["rev-parse", "HEAD"]));
    std::fs::remove_file(top.join(".mdkg/work/sub/b.md")).unwrap();
    ok(&top, &["add", "-A"]);
    ok(
        &top,
        &[
            "commit",
            "-q",
            "-m",
            "  \n\nmdkg: a long\nsubject   \n\nbody names [req-1 fp-1] too",
        ],
    );
    commits.push(ok(&top, &["rev-parse", "HEAD"]));
    ok(&top, &["checkout", "-q", "trunk"]);
    ok(
        &top,
        &["update-ref", "refs/mdkg/pending/req-1", &commits[1]],
    );
    ok(
        &top,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/alias2"],
    );
    ok(&top, &["symbolic-ref", "refs/heads/alias2", GRAPH]);
    ok(
        &top,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            dir.join("side").to_str().unwrap(),
        ],
    );
    let common = top.join(".git");
    Fixture {
        _scratch: scratch,
        top,
        common,
        commits,
    }
}

/// Asserts [`answer`] answers `args` as git does: the same exit code and
/// output.
fn same(f: &Fixture, args: &[&str], input: Option<&[u8]>) {
    let ours = answer(&f.common, args, input)
        .unwrap()
        .unwrap_or_else(|| panic!("{args:?} wasn't answered in-process"));
    let theirs = git_in(&f.top, args, input);
    assert_eq!(
        (ours.code, String::from_utf8_lossy(&ours.stdout)),
        (
            theirs.status.code().unwrap(),
            String::from_utf8_lossy(&theirs.stdout)
        ),
        "{args:?}"
    );
}

/// Names `check-ref-format` is compared with git on: every rule's
/// refusal, and names the rules allow that look like revision syntax.
const CHECK_REF_FORMAT_NAMES: &[&str] = &[
    GRAPH,
    "refs/mdkg/pending/req-1",
    "refs/heads/feature/attached@review",
    "refs/heads/release@stable",
    "refs/heads/release{stable}",
    "refs/heads/{}",
    "refs/heads/@",
    "refs/heads/deadbeef",
    "refs/heads/caf\u{e9}",
    "refs/heads/a..b",
    "refs/heads/x.lock",
    "refs/heads/x.lock/y",
    "refs/heads/.x",
    "refs/heads/x/.y",
    "refs/heads/x.",
    "refs/heads//x",
    "refs/heads/x/",
    "/refs/heads/x",
    "refs/heads/a@{b",
    "refs/heads/a b",
    "refs/heads/a*b",
    "refs/heads/a?b",
    "refs/heads/a[b",
    "refs/heads/a~b",
    "refs/heads/a^b",
    "refs/heads/a:b",
    "refs/heads/a\\b",
    "refs/heads/a\tb",
    "refs/heads/a\u{7f}b",
    "mdkg-graph",
    "@",
    "a/@",
    "",
];

/// Asserts `args` goes to git.
fn to_git(f: &Fixture, args: &[&str], input: Option<&[u8]>) {
    assert!(
        answer(&f.common, args, input).unwrap().is_none(),
        "{args:?} was answered in-process"
    );
}

#[test]
fn reads_answer_as_git_does() {
    for format in ["sha1", "sha256"] {
        let f = fixture(format);
        let [c0, c1, c2] = [&f.commits[0], &f.commits[1], &f.commits[2]];
        let tree = ok(&f.top, &["rev-parse", &format!("{c2}^{{tree}}")]);
        let blob = ok(&f.top, &["rev-parse", &format!("{c2}:.mdkg/work/a.md")]);
        // A symbolic ref to a branch yet to be born.
        ok(
            &f.top,
            &["symbolic-ref", "refs/heads/unborn", "refs/heads/nothing"],
        );
        // Every name, valid or not, is judged here as git judges it
        // (STRICTGITREADS): `@` and braces included.
        for name in CHECK_REF_FORMAT_NAMES {
            same(&f, &["check-ref-format", name], None);
        }
        same(&f, &["rev-parse", "--show-object-format"], None);
        for name in [
            GRAPH,
            "refs/heads/alias",
            "refs/heads/alias2",
            "refs/heads/unborn",
            "refs/heads/missing",
        ] {
            same(&f, &["symbolic-ref", "-q", name], None);
        }
        for spec in [
            format!("{GRAPH}^{{commit}}"),
            "refs/mdkg/pending/req-1^{commit}".into(),
            "refs/mdkg/pending/req-1".into(),
            "refs/mdkg/pending/none".into(),
            "refs/mdkg/pending/none^{commit}".into(),
            format!("{c2}^{{commit}}"),
            format!("{c2}^1^{{commit}}"),
            format!("{c0}^1^{{commit}}"),
            format!("{c2}^1"),
            format!("{c0}^1"),
            format!("{c2}:.mdkg/work/a.md"),
            format!("{c2}:.mdkg/work/sub/b.md"),
            format!("{c1}:.mdkg/work/sub/b.md"),
            format!("{c2}:.mdkg/work"),
            format!("{tree}^{{commit}}"),
            "4".repeat(c0.len()),
        ] {
            same(
                &f,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &spec,
                ],
                None,
            );
            same(&f, &["rev-parse", "--verify", "--quiet", &spec], None);
        }
        same(&f, &["rev-parse", &format!("{c2}^{{tree}}")], None);
        for treeish in [c2.clone(), format!("{c2}^{{tree}}"), tree.clone()] {
            same(&f, &["ls-tree", "--full-tree", "-z", &treeish], None);
        }
        for specs in [&[".mdkg"][..], &[".mdkg/work", ".mdkg"], &[".mdkg/design/"]] {
            let mut args = vec![
                "ls-tree",
                "-r",
                "-z",
                "-l",
                "--full-tree",
                "--end-of-options",
                c1.as_str(),
                "--",
            ];
            args.extend(specs);
            same(&f, &args, None);
        }
        same(
            &f,
            &[
                "ls-tree",
                "-r",
                "-z",
                "--name-only",
                c1,
                "--",
                ":(literal).mdkg/work/",
            ],
            None,
        );
        same(&f, &["cat-file", "commit", c1], None);
        same(&f, &["cat-file", "-e", c1], None);
        same(&f, &["cat-file", "-e", &"0".repeat(c1.len())], None);
        let list = format!("{blob}\n{tree}\n{}\n", "1".repeat(c1.len()));
        same(
            &f,
            &["cat-file", "--batch-check=%(objecttype) %(objectsize)"],
            Some(list.as_bytes()),
        );
        same(&f, &["cat-file", "--batch"], Some(list.as_bytes()));
        for (a, b) in [(c0, c1), (c1, c2), (c0, c2)] {
            same(
                &f,
                &[
                    "diff-tree",
                    "-r",
                    "-z",
                    "--no-renames",
                    "--name-only",
                    "--no-commit-id",
                    a,
                    b,
                ],
                None,
            );
            same(
                &f,
                &[
                    "diff-tree",
                    "-r",
                    "-z",
                    "--no-renames",
                    "--name-only",
                    "--end-of-options",
                    a,
                    b,
                    "--",
                    ".mdkg/work",
                ],
                None,
            );
        }
        same(
            &f,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-only",
                "--no-commit-id",
                "--root",
                c0,
            ],
            None,
        );
        let range = format!("{c0}..{c2}");
        for spec in [range.as_str(), c2.as_str(), GRAPH] {
            for first_parent in [true, false] {
                let mut args = vec!["log", "--no-show-signature", "--fixed-strings"];
                if first_parent {
                    args.push("--first-parent");
                }
                args.extend(["--grep=[req-1 ", "--format=%H%x00%s%x00", spec, "--"]);
                same(&f, &args, None);
            }
            same(
                &f,
                &[
                    "log",
                    "--fixed-strings",
                    "--format=%H%x00%s",
                    "--grep=[req-1 ",
                    spec,
                    "--",
                ],
                None,
            );
        }
        for c in [c0, c1, c2] {
            same(
                &f,
                &["log", "-1", "--no-show-signature", "--format=%s", c, "--"],
                None,
            );
            same(&f, &["rev-list", "--parents", "-n", "1", c], None);
        }
        same(
            &f,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)",
                "refs/mdkg/pending/",
            ],
            None,
        );
        same(
            &f,
            &["for-each-ref", "--format=%(refname)", "refs/heads/"],
            None,
        );
        same(&f, &["merge-base", "--is-ancestor", c0, c2], None);
        same(&f, &["merge-base", "--is-ancestor", c2, c0], None);
    }
}

#[test]
fn what_git_must_answer_goes_to_git() {
    let f = fixture("sha1");
    let c = &f.commits[0];
    // An option, which git reads as one.
    to_git(&f, &["check-ref-format", "--branch"], None);
    to_git(&f, &["cat-file", "commit", &"2".repeat(40)], None);
    to_git(&f, &["rev-parse", "nothing^{tree}"], None);
    to_git(&f, &["ls-tree", "--full-tree", "-z", "HEAD"], None);
    // A pathspec with magic or wildcards.
    to_git(
        &f,
        &[
            "ls-tree",
            "-r",
            "-z",
            "-l",
            "--full-tree",
            "--end-of-options",
            c,
            "--",
            ".mdkg/*.md",
        ],
        None,
    );
    // A repository shared with a group: git gives its files the shared
    // permissions.
    ok(&f.top, &["config", "core.sharedRepository", "group"]);
    // A repository is kept open, its config read once, until the next
    // fresh read (a served request's start).
    crate::fresh_reads();
    to_git(&f, &["mktree", "-z"], Some(b""));
    to_git(
        &f,
        &["hash-object", "-w", "--no-filters", "--stdin"],
        Some(b"x"),
    );
    assert_eq!(
        update_ref(
            &f.common,
            "refs/mdkg/pending/x",
            Some(c),
            &"0".repeat(40),
            None,
            None
        )
        .unwrap(),
        Updated::Git
    );
    ok(&f.top, &["config", "--unset", "core.sharedRepository"]);
    crate::fresh_reads();
    // Grafts change the history git reads.
    std::fs::create_dir_all(f.common.join("info")).unwrap();
    std::fs::write(f.common.join("info/grafts"), "").unwrap();
    to_git(&f, &["rev-parse", "--show-object-format"], None);
}

#[test]
fn objects_are_written_as_git_writes_them() {
    for format in ["sha1", "sha256"] {
        let f = fixture(format);
        let body = b"a new body\n";
        let ours = answer(
            &f.common,
            &["hash-object", "--no-filters", "--stdin"],
            Some(body),
        )
        .unwrap()
        .unwrap();
        let id = String::from_utf8(ours.stdout.clone()).unwrap();
        assert!(
            !f.common
                .join("objects")
                .join(&id[..2])
                .join(id[2..].trim())
                .exists()
        );
        same(&f, &["hash-object", "--stdin"], Some(body));
        same(&f, &["hash-object", "--no-filters", "--stdin"], Some(body));
        let written = answer(
            &f.common,
            &["hash-object", "-w", "--no-filters", "--stdin"],
            Some(body),
        )
        .unwrap()
        .unwrap();
        assert_eq!(written.stdout, ours.stdout);
        let id = id.trim();
        let path = f.common.join("objects").join(&id[..2]).join(&id[2..]);
        assert!(path.is_file());
        // git reads it back, and no temporary file is left beside it.
        assert_eq!(ok(&f.top, &["cat-file", "blob", id]), "a new body");
        assert_eq!(ok(&f.top, &["fsck", "--strict", "--no-dangling"]), "");
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("tmp_obj"))
            .collect();
        assert!(left.is_empty());
        // Read-only, as git leaves it.
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o222, 0, "{mode:o}");
        // Writing it again, as git does, writes nothing new.
        answer(
            &f.common,
            &["hash-object", "-w", "--no-filters", "--stdin"],
            Some(body),
        )
        .unwrap()
        .unwrap();
        // A tree: entries out of order, a folder among names that sort
        // around it (`a.b` before `a/` in git's order, after `a`).
        let sub = ok(&f.top, &["rev-parse", &format!("{}:.mdkg", f.commits[2])]);
        let mut input = Vec::new();
        for (mode, kind, oid, name) in [
            ("100644", "blob", id, "a.c"),
            ("040000", "tree", sub.as_str(), "a"),
            ("100755", "blob", id, "a.b"),
            ("120000", "blob", id, "link"),
        ] {
            input.extend_from_slice(format!("{mode} {kind} {oid}\t{name}").as_bytes());
            input.push(0);
        }
        let ours = answer(&f.common, &["mktree", "-z"], Some(&input))
            .unwrap()
            .unwrap();
        let theirs = git_in(&f.top, &["mktree", "-z"], Some(&input));
        assert_eq!(ours.stdout, theirs.stdout);
        assert_eq!(ok(&f.top, &["fsck", "--strict", "--no-dangling"]), "");
        // An entry naming a missing object, or one of another type, is
        // git's to refuse.
        let mut bad = Vec::new();
        bad.extend_from_slice(format!("100644 blob {}\tx", "3".repeat(id.len())).as_bytes());
        bad.push(0);
        to_git(&f, &["mktree", "-z"], Some(&bad));
        let mut bad = Vec::new();
        bad.extend_from_slice(format!("100644 blob {sub}\tx").as_bytes());
        bad.push(0);
        to_git(&f, &["mktree", "-z"], Some(&bad));
    }
}

/// Under a restrictive umask an object gets no permission the umask took
/// away (git's `0444`, masked): a graph blob stays private to its owner.
/// The umask is the process's: nextest runs each test in a process of
/// its own.
#[test]
fn an_object_keeps_the_umask() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture("sha1");
    let old = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    let written = answer(
        &f.common,
        &["hash-object", "-w", "--no-filters", "--stdin"],
        Some(b"a private body\n"),
    );
    rustix::process::umask(old);
    let written = written.unwrap().unwrap();
    let id = String::from_utf8(written.stdout).unwrap();
    let id = id.trim();
    let path = f.common.join("objects").join(&id[..2]).join(&id[2..]);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o400, "{mode:o}");
    assert_eq!(ok(&f.top, &["cat-file", "blob", id]), "a private body");
}

#[test]
fn a_commit_is_the_one_git_commits() {
    for format in ["sha1", "sha256"] {
        let f = fixture(format);
        let tree = ok(
            &f.top,
            &["rev-parse", &format!("{}^{{tree}}", f.commits[2])],
        );
        let parent = &f.commits[2];
        let message = "mdkg: a write [req-2 fp]\n\nMdkg-Preimages: x\n";
        let ident = Ident {
            name: "Graph Test".into(),
            email: "graph@example.invalid".into(),
            offset_minutes: -(5 * 60 + 30),
            reflog_seconds: None,
        };
        // 2026-01-01T00:00:00Z.
        let at = 1_767_225_600;
        let ours = commit_tree_at(&f.common, &tree, &[parent], message, &ident, at)
            .unwrap()
            .unwrap();
        let out = Command::new("git")
            .current_dir(&f.top)
            .args(["commit-tree", "--no-gpg-sign", &tree, "-p", parent])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", &ident.name)
            .env("GIT_AUTHOR_EMAIL", &ident.email)
            .env("GIT_COMMITTER_NAME", &ident.name)
            .env("GIT_COMMITTER_EMAIL", &ident.email)
            .env("GIT_AUTHOR_DATE", format!("{at} -0530"))
            .env("GIT_COMMITTER_DATE", format!("{at} -0530"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write as _;
                c.stdin.take().unwrap().write_all(message.as_bytes())?;
                c.wait_with_output()
            })
            .unwrap();
        assert_eq!(ours, String::from_utf8(out.stdout).unwrap().trim());
        assert_eq!(ok(&f.top, &["fsck", "--strict", "--no-dangling"]), "");
        // A root commit, too.
        let root = commit_tree_at(&f.common, &tree, &[], "root\n", &ident, at)
            .unwrap()
            .unwrap();
        assert_eq!(
            ok(&f.top, &["rev-list", "--parents", "-n", "1", &root]),
            root
        );
        // Names ending in a period (e.g. `Pat Example Jr.`) are preserved by
        // git and written in-process with identical bytes.
        let jr = Ident {
            name: "Pat Example Jr.".into(),
            ..ident.clone()
        };
        let ours_jr = commit_tree_at(&f.common, &tree, &[parent], message, &jr, at)
            .unwrap()
            .unwrap();
        let git_jr = Command::new("git")
            .current_dir(&f.top)
            .args(["commit-tree", "--no-gpg-sign", &tree, "-p", parent])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", &jr.name)
            .env("GIT_AUTHOR_EMAIL", &jr.email)
            .env("GIT_COMMITTER_NAME", &jr.name)
            .env("GIT_COMMITTER_EMAIL", &jr.email)
            .env("GIT_AUTHOR_DATE", format!("{at} -0530"))
            .env("GIT_COMMITTER_DATE", format!("{at} -0530"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write as _;
                c.stdin.take().unwrap().write_all(message.as_bytes())?;
                c.wait_with_output()
            })
            .unwrap();
        assert_eq!(ours_jr, String::from_utf8(git_jr.stdout).unwrap().trim());
        // What git stores otherwise is git's to write.
        for odd in [
            "Name,", " Name", ",Name", "Name\"", "Na<me", "Na>me", "Na\nme", "",
        ] {
            let ident = Ident {
                name: odd.into(),
                ..ident.clone()
            };
            assert!(
                commit_tree_at(&f.common, &tree, &[], "m\n", &ident, at)
                    .unwrap()
                    .is_none()
            );
        }
        // A parent that isn't a commit.
        assert!(
            commit_tree_at(&f.common, &tree, &[&tree], "m\n", &ident, at)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn refs_update_as_git_updates_them() {
    let f = fixture("sha1");
    let [c0, c1, c2] = [&f.commits[0], &f.commits[1], &f.commits[2]];
    let zero = "0".repeat(40);
    let ident = Ident {
        name: "Graph Test".into(),
        email: "graph@example.invalid".into(),
        offset_minutes: 60,
        reflog_seconds: None,
    };
    // A ref created, which mustn't exist yet.
    let pending = "refs/mdkg/pending/req-2";
    assert_eq!(
        update_ref(
            &f.common,
            pending,
            Some(c2),
            &zero,
            Some("mdkg pending"),
            None
        )
        .unwrap(),
        Updated::Done
    );
    assert_eq!(ok(&f.top, &["rev-parse", pending]), *c2);
    assert!(update_ref(&f.common, pending, Some(c1), &zero, None, None).is_err());
    // Compare and swap: a stale old value is refused, the ref unchanged.
    assert!(update_ref(&f.common, GRAPH, Some(c0), c1, Some("m"), Some(&ident)).is_err());
    assert_eq!(ok(&f.top, &["rev-parse", GRAPH]), *c2);
    assert_eq!(
        update_ref(
            &f.common,
            GRAPH,
            Some(c1),
            c2,
            Some("mdkg refwrite"),
            Some(&ident)
        )
        .unwrap(),
        Updated::Done
    );
    assert_eq!(ok(&f.top, &["rev-parse", GRAPH]), *c1);
    // A branch's move is logged, as git logs it.
    let log = ok(&f.top, &["reflog", "show", "--format=%gs %gn <%ge>", GRAPH]);
    assert_eq!(
        log.lines().next(),
        Some("mdkg refwrite Graph Test <graph@example.invalid>")
    );
    // With no identity for its log, git makes the move.
    assert_eq!(
        update_ref(&f.common, GRAPH, Some(c2), c1, Some("m"), None).unwrap(),
        Updated::Git
    );
    // A delete, only from the old value; its log goes with it.
    assert!(update_ref(&f.common, pending, None, c1, None, None).is_err());
    assert_eq!(
        update_ref(&f.common, pending, None, c2, None, None).unwrap(),
        Updated::Done
    );
    assert!(
        git_in(&f.top, &["rev-parse", "--verify", "--quiet", pending], None)
            .stdout
            .is_empty()
    );
    // A packed ref's delete rewrites the packed refs, which gix renames
    // into place unflushed: git deletes it, and nothing is touched here.
    ok(&f.top, &["update-ref", "refs/mdkg/pending/req-3", c0]);
    ok(&f.top, &["pack-refs", "--all"]);
    let packed = std::fs::read(f.common.join("packed-refs")).unwrap();
    assert_eq!(
        update_ref(&f.common, "refs/mdkg/pending/req-3", None, c0, None, None).unwrap(),
        Updated::Git
    );
    assert_eq!(std::fs::read(f.common.join("packed-refs")).unwrap(), packed);
    assert_eq!(ok(&f.top, &["rev-parse", "refs/mdkg/pending/req-3"]), *c0);
    // A loose copy of a packed ref is no different: its delete rewrites
    // the packed refs too.
    ok(&f.top, &["update-ref", "refs/mdkg/pending/req-3", c1, c0]);
    assert_eq!(
        update_ref(&f.common, "refs/mdkg/pending/req-3", None, c1, None, None).unwrap(),
        Updated::Git
    );
    assert_eq!(std::fs::read(f.common.join("packed-refs")).unwrap(), packed);
    assert_eq!(ok(&f.top, &["rev-parse", "refs/mdkg/pending/req-3"]), *c1);
    // A loose ref beside the packed refs is deleted here, the packed refs
    // left as they were.
    ok(&f.top, &["update-ref", "refs/mdkg/pending/req-4", c0]);
    assert_eq!(
        update_ref(&f.common, "refs/mdkg/pending/req-4", None, c0, None, None).unwrap(),
        Updated::Done
    );
    assert_eq!(ok(&f.top, &["for-each-ref", "refs/mdkg/pending/req-4"]), "");
    assert_eq!(std::fs::read(f.common.join("packed-refs")).unwrap(), packed);
    // No lock file is left behind.
    assert!(!f.common.join(format!("{GRAPH}.lock")).exists());
    assert!(!f.common.join("packed-refs.lock").exists());
    assert_eq!(ok(&f.top, &["fsck", "--strict", "--no-dangling"]), "");
}

#[test]
fn checked_out_ref_appends_git_reflog_bytes_even_with_autocreation_off() {
    const CHILD: &str = "MDKG_TEST_EXPLICIT_REFLOG_DATE";
    let Some(mode) = std::env::var_os(CHILD) else {
        for (date, mode) in [
            ("1767225600 -0547", "in-process"),
            ("2026-01-01T03:04:05+05:30", "in-process"),
            ("@42 +0000", "in-process"),
            ("invalid date", "prepared"),
            ("2026-01-01 03:04:05", "git"),
            ("2026-01-01T03:04:05", "git"),
        ] {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "plumbing::tests::checked_out_ref_appends_git_reflog_bytes_even_with_autocreation_off"])
                .env(CHILD, mode)
                .env("GIT_COMMITTER_DATE", date)
                .env("TZ", "America/New_York")
                .status()
                .unwrap();
            assert!(status.success(), "{date}: {status}");
        }
        return;
    };
    let ours = fixture("sha1");
    let theirs = fixture("sha1");
    let [_, parent, tip] = &ours.commits[..] else {
        panic!("three commits");
    };
    let head = "logs/HEAD";
    let branch = "logs/refs/heads/mdkg-graph";
    let read_logs =
        |f: &Fixture| [head, branch].map(|log| std::fs::read(f.common.join(log)).unwrap());
    for f in [&ours, &theirs] {
        ok(&f.top, &["symbolic-ref", "HEAD", GRAPH]);
        ok(&f.top, &["config", "core.logAllRefUpdates", "false"]);
    }
    let ident = if mode == "prepared" {
        let raw = git_in(&ours.top, &["cat-file", "commit", tip], None);
        assert!(raw.status.success());
        prepared_commit_ident(&raw.stdout, tip.len()).unwrap()
    } else {
        Ident {
            name: "T".into(),
            email: "t@example.invalid".into(),
            offset_minutes: 0,
            reflog_seconds: None,
        }
    };
    for (old, new, message) in [
        (tip, parent, " \tmove  the\r\n\tref\t "),
        (parent, parent, "no-op"),
        (parent, tip, ""),
    ] {
        let before = read_logs(&ours);
        let updated = update_ref(
            &ours.common,
            GRAPH,
            Some(new),
            old,
            Some(message),
            Some(&ident),
        )
        .unwrap();
        let mut args = vec!["update-ref", "--no-deref"];
        if !message.is_empty() {
            args.extend(["-m", message]);
        }
        args.extend([GRAPH, new, old]);
        let run_git = |f: &Fixture| {
            let git = crate::common_command(&f.common)
                .env("GIT_COMMITTER_NAME", &ident.name)
                .env("GIT_COMMITTER_EMAIL", &ident.email)
                .args(&args);
            let git = if mode == "prepared" {
                // git_in dated the fixture's commit at this instant in UTC.
                git.env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            } else {
                git
            };
            let output = git.run(None).unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        if mode == "git" {
            assert_eq!(updated, Updated::Git);
            assert_eq!(read_logs(&ours), before);
            assert_eq!(&ok(&ours.top, &["rev-parse", "HEAD"]), old);
            run_git(&ours);
            let head_log = std::fs::read_to_string(ours.common.join(head)).unwrap();
            assert!(
                head_log
                    .lines()
                    .last()
                    .unwrap()
                    .contains(" 1767254645 -0500")
            );
        } else {
            assert_eq!(updated, Updated::Done);
        }
        run_git(&theirs);
        assert_eq!(read_logs(&ours), read_logs(&theirs), "{message:?}");
    }
}

#[test]
fn a_failed_reflog_open_leaves_all_ref_update_state_intact() {
    for blocked in ["logs/HEAD", "logs/refs/heads/mdkg-graph"] {
        for other_log_exists in [true, false] {
            let f = fixture("sha1");
            ok(&f.top, &["symbolic-ref", "HEAD", GRAPH]);
            let branch = f.common.join("logs").join(GRAPH);
            let head = f.common.join("logs/HEAD");
            let blocked = f.common.join(blocked);
            std::fs::remove_file(&blocked).unwrap();
            let missing = Path::new("absent-parent/log");
            std::os::unix::fs::symlink(missing, &blocked).unwrap();
            let other = if blocked == head { &branch } else { &head };
            if !other_log_exists {
                std::fs::remove_file(other).unwrap();
            }
            let read_other = || std::fs::read(other).ok();
            let before = read_other();
            let old = &f.commits[2];
            let new = &f.commits[1];
            let ident = Ident {
                name: "T".into(),
                email: "t@example.invalid".into(),
                offset_minutes: 0,
                reflog_seconds: None,
            };
            let error = update_ref(
                &f.common,
                GRAPH,
                Some(new),
                old,
                Some("refused"),
                Some(&ident),
            )
            .expect_err("the blocked log must refuse the update");
            assert!(
                error.to_string().contains(blocked.to_str().unwrap()),
                "{error}"
            );
            assert_eq!(read_other(), before);
            assert_eq!(std::fs::read_link(&blocked).unwrap(), missing);
            assert_eq!(&ok(&f.top, &["rev-parse", "HEAD"]), old);
            assert!(!f.common.join("HEAD.lock").exists());
            assert!(!f.common.join(format!("{GRAPH}.lock")).exists());
        }
    }
}

#[test]
fn a_reflog_replaces_an_empty_directory_tree_as_git_does() {
    let ours = fixture("sha1");
    let theirs = fixture("sha1");
    for f in [&ours, &theirs] {
        ok(&f.top, &["symbolic-ref", "HEAD", GRAPH]);
        let log = f.common.join("logs/HEAD");
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir_all(log.join("nested/empty")).unwrap();
    }
    let ident = Ident {
        name: "T".into(),
        email: "t@example.invalid".into(),
        offset_minutes: 0,
        reflog_seconds: None,
    };
    let old = &ours.commits[2];
    let new = &ours.commits[1];
    assert_eq!(
        update_ref(
            &ours.common,
            GRAPH,
            Some(new),
            old,
            Some("move"),
            Some(&ident)
        )
        .unwrap(),
        Updated::Done
    );
    ok(&theirs.top, &["update-ref", "-m", "move", GRAPH, new, old]);
    for f in [&ours, &theirs] {
        let log = std::fs::read_to_string(f.common.join("logs/HEAD")).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(log.starts_with(&format!("{old} {new} ")));
        assert!(log.ends_with("\tmove\n"));
        assert!(!f.common.join("logs/HEAD.lock").exists());
    }
}

/// A full id that's also a ref's name is git's to
/// answer, since git warns about it on its standard error; the same
/// commands are answered here once no ref has the name.
#[test]
fn a_full_id_that_names_a_ref_too_is_git_s() {
    for format in ["sha1", "sha256"] {
        let f = fixture(format);
        let [c0, c1, c2] = [&f.commits[0], &f.commits[1], &f.commits[2]];
        let shapes = |id: &str| -> Vec<Vec<String>> {
            [
                vec!["merge-base".to_owned(), id.to_owned(), c2.clone()],
                vec![
                    "merge-base".into(),
                    "--is-ancestor".into(),
                    id.into(),
                    c2.clone(),
                ],
                vec![
                    "rev-parse".into(),
                    "--verify".into(),
                    "--quiet".into(),
                    format!("{id}^{{commit}}"),
                ],
                vec!["rev-parse".into(), format!("{id}^{{tree}}")],
                vec![
                    "rev-list".into(),
                    "--parents".into(),
                    "-n".into(),
                    "1".into(),
                    id.into(),
                ],
            ]
            .into()
        };
        for name in [
            format!("refs/heads/{c0}"),
            format!("refs/tags/{c0}"),
            format!("refs/remotes/{c0}/HEAD"),
        ] {
            ok(&f.top, &["update-ref", &name, c1]);
            for args in shapes(c0) {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                to_git(&f, &args, None);
                let git = git_in(&f.top, &args, None);
                assert!(
                    String::from_utf8_lossy(&git.stderr).contains("ambiguous"),
                    "{name} {args:?}: {git:?}"
                );
            }
            ok(&f.top, &["update-ref", "-d", &name]);
        }
        for args in shapes(c0) {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            same(&f, &args, None);
        }
    }
}

/// A create git refuses is never made
/// here. A name that exists, even holding the new value, is refused; a
/// name that's a folder of another ref, or inside one, loose or packed, is
/// left to git, which refuses it. Each case writes nothing, and git, asked
/// the same create afterwards, refuses it too.
#[test]
fn a_create_git_refuses_is_never_made() {
    let f = fixture("sha1");
    let [c0, c2] = [&f.commits[0], &f.commits[2]];
    let zero = "0".repeat(40);
    let refs = |f: &Fixture| {
        ok(
            &f.top,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    };
    // Packed: an ancestor of one name, inside the other.
    ok(&f.top, &["update-ref", "refs/mdkg/packed/a", c0]);
    ok(&f.top, &["update-ref", "refs/mdkg/packed/b/inner", c0]);
    ok(&f.top, &["pack-refs", "--all"]);
    // Loose: the same two shapes.
    ok(&f.top, &["update-ref", "refs/mdkg/loose/a", c0]);
    ok(&f.top, &["update-ref", "refs/mdkg/loose/b/inner", c0]);
    // A ref that already holds the value the create would write.
    ok(&f.top, &["update-ref", "refs/mdkg/held", c2]);
    let before = refs(&f);
    let packed = std::fs::read(f.common.join("packed-refs")).unwrap();
    for (name, expect) in [
        ("refs/mdkg/packed/a/below", Some(Updated::Git)),
        ("refs/mdkg/packed/b", Some(Updated::Git)),
        ("refs/mdkg/loose/a/below", None),
        ("refs/mdkg/loose/b", Some(Updated::Git)),
        ("refs/mdkg/held", None),
    ] {
        let made = update_ref(&f.common, name, Some(c2), &zero, None, None);
        match expect {
            Some(updated) => assert_eq!(made.unwrap(), updated, "{name}"),
            None => assert!(made.is_err() || made.unwrap() == Updated::Git, "{name}"),
        }
        assert_eq!(refs(&f), before, "{name} wrote a ref");
        assert_eq!(std::fs::read(f.common.join("packed-refs")).unwrap(), packed);
        assert!(!f.common.join(format!("{name}.lock")).exists(), "{name}");
        let git = git_in(&f.top, &["update-ref", name, c2, &zero], None);
        assert!(!git.status.success(), "git takes {name}: {git:?}");
        assert_eq!(refs(&f), before, "git wrote {name}");
    }
    // A name with no conflict is still created here.
    assert_eq!(
        update_ref(&f.common, "refs/mdkg/packed/c", Some(c2), &zero, None, None).unwrap(),
        Updated::Done
    );
    assert_eq!(ok(&f.top, &["rev-parse", "refs/mdkg/packed/c"]), *c2);
    assert_eq!(ok(&f.top, &["fsck", "--strict", "--no-dangling"]), "");
}

#[test]
fn checked_out_branches_are_the_ones_git_lists() {
    let f = fixture("sha1");
    let listed = |f: &Fixture| -> Vec<String> {
        let out = git_in(&f.top, &["worktree", "list", "--porcelain", "-z"], None);
        let mut branches: Vec<String> = out
            .stdout
            .split(|&b| b == 0)
            .filter_map(|field| field.strip_prefix(b"branch "))
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        branches.sort();
        branches
    };
    let ours = |f: &Fixture| {
        let mut b = checked_out_branches(&f.common).unwrap().unwrap();
        b.sort();
        b
    };
    assert_eq!(ours(&f), listed(&f));
    assert_eq!(ours(&f), ["refs/heads/side", "refs/heads/trunk"]);
    // A detached worktree names no branch.
    let side = f.top.parent().unwrap().join("side");
    ok(&side, &["checkout", "-q", "--detach"]);
    assert_eq!(ours(&f), listed(&f));
}

#[test]
fn subjects_join_the_first_paragraph() {
    assert_eq!(subject(b"one\ntwo  \n\nthree\n"), b"one two");
    assert_eq!(subject(b"\n  \nfirst\n"), b"first");
    assert_eq!(subject(b""), b"");
}

/// One commit's parents and subject, as `rev-list --parents -n 1` and
/// `log -1 --format=%s` print them, read from that commit alone: with
/// its oldest ancestor gone from the object store, it's still read.
#[test]
fn a_commit_head_reads_no_ancestor() {
    let f = fixture("sha1");
    for commit in &f.commits {
        let head = commit_head(&f.top, commit).unwrap().expect("a commit");
        let listed = ok(&f.top, &["rev-list", "--parents", "-n", "1", commit]);
        assert_eq!(head.parents, listed.split(' ').skip(1).collect::<Vec<_>>());
        assert_eq!(
            head.subject,
            ok(&f.top, &["log", "-1", "--format=%s", commit])
        );
        assert_eq!(
            head.committer_seconds.to_string(),
            ok(&f.top, &["log", "-1", "--format=%ct", commit])
        );
    }
    let tree = ok(
        &f.top,
        &["rev-parse", &format!("{}^{{tree}}", f.commits[0])],
    );
    assert_eq!(commit_head(&f.top, &tree).unwrap(), None, "a tree");
    let root = &f.commits[0];
    let loose = f.common.join("objects").join(&root[..2]).join(&root[2..]);
    std::fs::remove_file(&loose).expect("the root commit is loose");
    crate::fresh_reads();
    let head = commit_head(&f.top, &f.commits[2])
        .unwrap()
        .expect("still read");
    assert_eq!(head.subject, "mdkg: a long subject");
    assert_eq!(head.parents, [f.commits[1].clone()]);
    assert_eq!(commit_head(&f.top, root).unwrap(), None, "gone");
}

/// Clears the injected ref swap failure and the post-release callback on drop.
struct SwapFaults;

impl Drop for SwapFaults {
    fn drop(&mut self) {
        FAIL_SWAP.with(|f| f.set(None));
        AFTER_RELEASE.with(|w| w.borrow_mut().take());
    }
}

/// `update` prepared and finished on `f`, with `swap` injected and
/// `writer` run after the failed transaction released its locks.
fn finish_with(
    f: &Fixture,
    update: &RefUpdate<'_>,
    swap: FailSwap,
    writer: Option<Box<dyn FnOnce()>>,
) -> Result<(), reflog::SwapFailed> {
    let repo = repo(&f.common).unwrap().unwrap();
    let store = ref_update_store(&repo);
    let prepared = prepare_ref_update(update, &repo, &store, |id| repo.has_object(id))
        .unwrap()
        .expect("written in process");
    let _faults = SwapFaults;
    FAIL_SWAP.with(|s| s.set(Some(swap)));
    AFTER_RELEASE.with(|w| *w.borrow_mut() = writer);
    prepared.finish()
}

/// B4: whether a failed update landed is judged per operation: a delete
/// landed when the ref is missing; an unchanged update (old equals new) is
/// expected at its old value, and its HEAD log line is taken back.
#[test]
fn a_failed_update_is_judged_by_what_its_operation_leaves() {
    let f = fixture("sha1");
    let [c0, _, c2] = [&f.commits[0], &f.commits[1], &f.commits[2]];
    let name = "refs/mdkg/pending/del";
    let ident = Ident {
        name: "T".into(),
        email: "t@example.invalid".into(),
        offset_minutes: 0,
        reflog_seconds: None,
    };
    let delete = RefUpdate {
        name,
        new: None,
        old: c0,
        message: "",
        ident: None,
        seconds: None,
        through_head: false,
    };
    // A delete whose transaction failed before committing: unmoved.
    ok(&f.top, &["update-ref", name, c0]);
    let failed = finish_with(&f, &delete, FailSwap::Before, None).unwrap_err();
    assert_eq!(failed.landed, reflog::Landed::Unmoved);
    assert_eq!(ok(&f.top, &["rev-parse", name]), *c0);
    // The locks taken again are held until the failure is dropped.
    drop(failed);
    // Another writer deletes it after the locks are released: a delete's
    // landed state, though never taken as this update's success.
    let top = f.top.clone();
    let (gone, at) = (name.to_owned(), c0.clone());
    let writer: Box<dyn FnOnce()> = Box::new(move || {
        ok(&top, &["update-ref", "-d", &gone, &at]);
    });
    let failed = finish_with(&f, &delete, FailSwap::Before, Some(writer)).unwrap_err();
    assert_eq!(failed.landed, reflog::Landed::Moved);
    assert!(!failed.completed);
    drop(failed);
    // A delete known made: done.
    ok(&f.top, &["update-ref", name, c0]);
    let _faults = SwapFaults;
    FAIL_SWAP.with(|s| s.set(Some(FailSwap::After)));
    assert_eq!(
        update_ref(&f.common, name, None, c0, None, None).unwrap(),
        Updated::Done
    );
    drop(_faults);
    assert!(
        git_in(&f.top, &["rev-parse", "--verify", "--quiet", name], None)
            .stdout
            .is_empty()
    );
    // An unchanged update of the branch HEAD names logs HEAD only; a
    // failed one leaves the branch at its value, which is expected, and
    // takes the HEAD line back.
    ok(&f.top, &["symbolic-ref", "HEAD", GRAPH]);
    let head_log = std::fs::read(f.common.join("logs/HEAD")).unwrap();
    let unchanged = RefUpdate {
        name: GRAPH,
        new: Some(c2),
        old: c2,
        message: "no-op",
        ident: Some(&ident),
        seconds: None,
        through_head: false,
    };
    let failed = finish_with(&f, &unchanged, FailSwap::Before, None).unwrap_err();
    assert_eq!(failed.landed, reflog::Landed::Unmoved);
    assert_eq!(failed.reflog, reflog::ReflogLeft::RolledBack);
    drop(failed);
    assert_eq!(std::fs::read(f.common.join("logs/HEAD")).unwrap(), head_log);
    // Through update_ref, a failure names what it left.
    let _faults = SwapFaults;
    FAIL_SWAP.with(|s| s.set(Some(FailSwap::Before)));
    let e = update_ref(&f.common, GRAPH, Some(c2), c2, Some("no-op"), Some(&ident)).unwrap_err();
    assert!(
        e.to_string().contains("its reflogs are as they were"),
        "{e}"
    );
    assert_eq!(std::fs::read(f.common.join("logs/HEAD")).unwrap(), head_log);
}

/// An update of the graph branch from its tip `c2` to `c1`, logged.
fn graph_update<'a>(f: &'a Fixture, ident: &'a Ident) -> RefUpdate<'a> {
    RefUpdate {
        name: GRAPH,
        new: Some(&f.commits[1]),
        old: &f.commits[2],
        message: "kcommitgaps",
        ident: Some(ident),
        seconds: None,
        through_head: false,
    }
}

fn test_ident() -> Ident {
    Ident {
        name: "T".into(),
        email: "t@example.invalid".into(),
        offset_minutes: 0,
        reflog_seconds: None,
    }
}

/// A second holder's lock file at `lock`, written after the failed
/// transaction released its locks.
fn hold(lock: PathBuf) -> Option<Box<dyn FnOnce()>> {
    Some(Box::new(move || {
        std::fs::write(&lock, "another holder\n").unwrap();
    }))
}

/// An empty folder the update replaced with a
/// new log stays saved, and that log stays, when a lock the transaction
/// held can't be taken again: nothing changes a reflog folder without
/// every lock.
#[test]
fn a_contended_lock_leaves_a_replaced_log_folder_saved() {
    let f = fixture("sha1");
    let ident = test_ident();
    let log = f.common.join("logs").join(GRAPH);
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir_all(log.join("nested/empty")).unwrap();
    let lock = f.common.join(format!("{GRAPH}.lock"));
    let failed = finish_with(
        &f,
        &graph_update(&f, &ident),
        FailSwap::Before,
        hold(lock.clone()),
    )
    .unwrap_err();
    assert_eq!(failed.landed, reflog::Landed::Unjudged);
    match &failed.reflog {
        reflog::ReflogLeft::MayHoldLine(why) => {
            assert!(why.contains("can't be locked again"), "{why}");
            assert!(why.contains("is kept at"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    drop(failed);
    let mut saved = log.clone().into_os_string();
    saved.push(".lock");
    let saved = PathBuf::from(saved);
    assert!(saved.join("previous/nested/empty").is_dir(), "{saved:?}");
    assert!(log.is_file());
    assert_eq!(std::fs::read(&lock).unwrap(), b"another holder\n");
    assert_eq!(ok(&f.top, &["rev-parse", GRAPH]), f.commits[2]);
}

/// For a packed branch the transaction also
/// holds the packed refs' lock; when another holder takes it after the
/// failed commit, the branch isn't read or judged and its log is left.
#[test]
fn a_contended_packed_refs_lock_leaves_a_packed_branch_unjudged() {
    let f = fixture("sha1");
    let ident = test_ident();
    ok(&f.top, &["pack-refs", "--all"]);
    assert!(!f.common.join(GRAPH).exists(), "the branch is packed");
    let log = f.common.join("logs").join(GRAPH);
    let before = std::fs::read(&log).unwrap();
    let lock = f.common.join("packed-refs.lock");
    let failed = finish_with(
        &f,
        &graph_update(&f, &ident),
        FailSwap::Before,
        hold(lock.clone()),
    )
    .unwrap_err();
    assert_eq!(failed.landed, reflog::Landed::Unjudged);
    match &failed.observed {
        Some(Err(why)) => assert!(why.contains("packed-refs"), "{why}"),
        other => panic!("judged: {other:?}"),
    }
    drop(failed);
    // The update's line stays: it wasn't taken back without the lock.
    let after = std::fs::read(&log).unwrap();
    assert!(after.starts_with(&before) && after.len() > before.len());
    assert_eq!(std::fs::read(&lock).unwrap(), b"another holder\n");
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(ok(&f.top, &["rev-parse", GRAPH]), f.commits[2]);
}

/// A failed update takes its locks again in
/// gix's order, the packed refs' lock first, so it never holds a ref's
/// lock while it waits for the packed refs': with another holder keeping
/// `packed-refs.lock`, the refusal comes with nothing held (the existing
/// packed-refs timeout bounds the wait; no sleep).
#[test]
fn a_contended_packed_refs_lock_is_waited_for_holding_nothing() {
    let f = fixture("sha1");
    let ident = test_ident();
    ok(&f.top, &["pack-refs", "--all"]);
    HELD_WHEN_REFUSED.with(|seen| seen.borrow_mut().push(PathBuf::from("unset")));
    let lock = f.common.join("packed-refs.lock");
    let failed = finish_with(
        &f,
        &graph_update(&f, &ident),
        FailSwap::Before,
        hold(lock.clone()),
    )
    .unwrap_err();
    assert_eq!(failed.landed, reflog::Landed::Unjudged);
    drop(failed);
    let held = HELD_WHEN_REFUSED.with(|seen| seen.borrow().clone());
    assert!(
        held.is_empty(),
        "held while waiting for packed-refs: {held:?}"
    );
    std::fs::remove_file(&lock).unwrap();
}

/// One order for every lock the transaction takes or
/// takes again, gix-ref 0.69.1's (`prepare`): the packed refs' lock, then
/// each symbolic link from HEAD, then the ref itself, for a direct update
/// of the branch HEAD names as for one through HEAD.
#[test]
fn a_failed_update_takes_its_locks_again_in_gix_s_order() {
    let f = fixture("sha1");
    let ident = test_ident();
    ok(&f.top, &["symbolic-ref", "HEAD", GRAPH]);
    ok(&f.top, &["pack-refs", "--all"]);
    let failed = finish_with(&f, &graph_update(&f, &ident), FailSwap::Before, None).unwrap_err();
    assert_eq!(failed.landed, reflog::Landed::Unmoved);
    let order: Vec<PathBuf> = LOCKS_AT_ROLLBACK.with(|seen| seen.borrow().clone());
    drop(failed);
    let names: Vec<String> = order
        .iter()
        .map(|p| p.strip_prefix(&f.common).unwrap_or(p).display().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "packed-refs.lock",
            "HEAD.lock",
            "refs/heads/mdkg-graph.lock"
        ],
        "{order:?}"
    );
}
