//! The walker on fixture repositories made with git (no inherited
//! environment but PATH), against what `git status --porcelain=v1 -z
//! --untracked-files=all --ignored=matching` gave once for the same layout
//! (Git 2.50.1, captured 2026-11-26), and its structural properties: the
//! budget, the anchoring seams, the descriptors it holds, and the
//! whole-tree mode.

use std::ops::ControlFlow;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{
    AFTER_OPEN, Anchor, BEFORE_FOLDER, BEFORE_RULES, CHECKOUT_CLASSES, Changes, Class, Excludes,
    Kind, Walk, Walked, changes, everywhere, walk,
};
use crate::status::{Budget, Conversion, Layout, Limit, Place, Refusal};

struct Repo(PathBuf);

/// A name no other fixture shares.
fn unique() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

impl Repo {
    fn new(name: &str) -> Repo {
        let base = std::env::temp_dir().join(format!("git-walk-{name}-{}", unique()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("repo")).unwrap();
        let repo = Repo(base.canonicalize().unwrap().join("repo"));
        repo.git(&["-c", "init.templateDir=", "init", "--quiet", "-b", "main"]);
        repo
    }

    fn git(&self, args: &[&str]) {
        git_in(&self.0, args);
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", "fixture"]);
    }

    fn checkout(&self) -> crate::Checkout {
        crate::fresh_reads();
        crate::checked_worktree(&self.0).unwrap()
    }

    /// The whole checkout's changes, with no process started.
    fn changes(&self, budget: &Budget) -> Result<Changes, Refusal> {
        let checkout = self.checkout();
        let runs = crate::git_runs();
        let found = changes(&checkout, Conversion::Exact, CHECKOUT_CLASSES, budget);
        assert_eq!(crate::git_runs(), runs, "the walk started git");
        found
    }

    /// Every entry a walk keeps, as (path, class), sorted.
    fn entries(
        &self,
        scope: &dyn Fn(&Path) -> Place,
        budget: &Budget,
    ) -> Result<Vec<(String, Class)>, Refusal> {
        let checkout = self.checkout();
        collect(Anchor::Checkout(&checkout), scope, CHECKOUT_CLASSES, budget)
    }

    fn sibling(&self, name: &str) -> PathBuf {
        self.0.parent().unwrap().join(name)
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn git_in(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| name == "PATH"))
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// What `git status --porcelain=v1 -z --untracked-files=all
/// --ignored=matching` lists in `dir` beside the tracked changes, as the
/// walker's classes, sorted: a trailing slash is a folder (a nested
/// repository when untracked, an ignored folder when ignored).
fn git_lists(dir: &Path) -> Vec<(String, Class)> {
    let out = Command::new("git")
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| name == "PATH"))
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ])
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git status: {out:?}");
    let mut listed: Vec<(String, Class)> = out
        .stdout
        .split(|b| *b == 0)
        .filter_map(|record| {
            let (code, path) = (record.get(..3)?, record.get(3..)?);
            let path = String::from_utf8_lossy(path).into_owned();
            let folder = path.strip_suffix('/').map(str::to_owned);
            Some(match (code, folder) {
                (b"?? ", Some(folder)) => (folder, Class::Nested),
                (b"?? ", None) => (path, Class::Untracked),
                (b"!! ", Some(folder)) => (folder, Class::IgnoredFolder),
                (b"!! ", None) => (path, Class::Ignored),
                _ => return None,
            })
        })
        .collect();
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    listed
}

fn fifo(path: &Path) {
    let made = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(made.success(), "mkfifo {}", path.display());
}

fn shown(p: &Path) -> String {
    String::from_utf8_lossy(p.as_os_str().as_bytes()).into_owned()
}

fn names(v: &[PathBuf]) -> Vec<String> {
    v.iter().map(|p| shown(p)).collect()
}

fn collect(
    anchor: Anchor<'_>,
    scope: &dyn Fn(&Path) -> Place,
    want: &[Class],
    budget: &Budget,
) -> Result<Vec<(String, Class)>, Refusal> {
    let how = Walk {
        scope,
        want,
        excludes: Excludes::Refuse,
    };
    let mut out = Vec::new();
    walk(anchor, &how, budget, &mut |e| {
        out.push((shown(e.path), e.class));
        ControlFlow::Continue(())
    })?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// A scope of one path, placed as a lease's caller places it.
fn one(asked: &'static str) -> impl Fn(&Path) -> Place {
    move |rel: &Path| {
        let asked = Path::new(asked);
        if rel.starts_with(asked) {
            Place::Under
        } else if asked.starts_with(rel) {
            Place::Above
        } else {
            Place::Outside
        }
    }
}

/// The layout every class is judged on, as the capture made it.
fn classes_fixture() -> Repo {
    let repo = Repo::new("classes");
    repo.write(".gitignore", "*.log\n/target/\nbuild/\n!keep.log\n");
    repo.write("a.txt", "a\n");
    repo.write("src/lib.rs", "l\n");
    repo.write("sub/.gitignore", "local\n");
    repo.write("tracked.log", "t\n");
    repo.git(&["add", ".gitignore", "a.txt", "src/lib.rs", "sub/.gitignore"]);
    repo.git(&["add", "-f", "tracked.log"]);
    repo.git(&["commit", "--quiet", "-m", "base"]);
    for (name, text) in [
        ("new.txt", "n\n"),
        ("src/new.rs", "n\n"),
        ("deep/er/x.txt", "x\n"),
        ("x.log", "x\n"),
        ("keep.log", "k\n"),
        ("target/debug/out", "o\n"),
        ("sub/local", "l\n"),
        ("sub/kept", "k\n"),
        ("fake/a.txt", "a\n"),
        ("excluded-here", "e\n"),
        ("rules.txt", "hidden\n"),
        ("linkdir/hidden", "h\n"),
        ("nested/f", "f\n"),
    ] {
        repo.write(name, text);
    }
    for dir in ["build", "empty/inner", "fake/.git"] {
        std::fs::create_dir_all(repo.0.join(dir)).unwrap();
    }
    git_in(
        &repo.0.join("nested"),
        &["-c", "init.templateDir=", "init", "--quiet"],
    );
    std::os::unix::fs::symlink("a.txt", repo.0.join("ln")).unwrap();
    std::os::unix::fs::symlink("../rules.txt", repo.0.join("linkdir/.gitignore")).unwrap();
    repo.write(".git/info/exclude", "excluded-here\n");
    repo
}

/// R2: each class as git's `--ignored=matching` read lists it: an ignored
/// folder (`target/`, the empty `build/`) as one entry, a nested repository
/// as one, a `.git` that isn't a repository's (`fake/.git`, empty) leaving
/// its folder an ordinary one, an empty folder as nothing, a linked
/// `.gitignore` read as absent, a negated pattern, a deeper list,
/// `info/exclude`, and a tracked file a rule matches staying tracked.
#[test]
fn every_class_is_listed_as_git_lists_it() {
    let repo = classes_fixture();
    let found = repo.changes(&Budget::DEFAULT).expect("a plain layout");
    // `git status --porcelain=v1 -z --untracked-files=all
    // --ignored=matching` for this layout, captured once (Git 2.50.1):
    // `??` for these,
    assert_eq!(
        names(&found.untracked),
        [
            "deep/er/x.txt",
            "fake/a.txt",
            "keep.log",
            "linkdir/.gitignore",
            "linkdir/hidden",
            "ln",
            "new.txt",
            "rules.txt",
            "src/new.rs",
            "sub/kept",
        ]
    );
    // `?? nested/`,
    assert_eq!(names(&found.nested), ["nested"]);
    // and `!!` for these (`build/` and `target/` as folders).
    assert_eq!(
        names(&found.ignored),
        ["build", "excluded-here", "sub/local", "target", "x.log"]
    );
    assert!(found.tracked.staged.is_empty() && found.tracked.unstaged.is_empty());
    assert_eq!(repo.changes(&Budget::DEFAULT).unwrap(), found, "twice");
}

/// R2's exception: an ignored folder that holds the caller's scope is
/// entered along it, everything in it ignored; a sibling path in it, or an
/// empty folder in it, lists nothing. A nested repository around the scope
/// is named, never entered. Nothing outside the scope is read.
#[test]
fn an_ignored_folder_around_the_scope_is_entered_along_it() {
    let repo = classes_fixture();
    std::fs::create_dir_all(repo.0.join("target/release")).unwrap();
    let walked = |asked| repo.entries(&one(asked), &Budget::DEFAULT).unwrap();
    assert_eq!(walked("target"), [("target".into(), Class::IgnoredFolder)]);
    assert_eq!(
        walked("target/debug/out"),
        [("target/debug/out".into(), Class::Ignored)]
    );
    assert_eq!(
        walked("target/debug"),
        [("target/debug/out".into(), Class::Ignored)]
    );
    assert_eq!(walked("target/debug/other"), []);
    assert_eq!(walked("target/release"), []);
    assert_eq!(walked("nested/f"), [("nested".into(), Class::Nested)]);
    // The top's 19 entries and `src`'s 2: no other folder is read.
    let read = |entries| {
        repo.entries(
            &one("src"),
            &Budget {
                entries,
                ..Budget::DEFAULT
            },
        )
    };
    assert_eq!(read(21).unwrap(), [("src/new.rs".into(), Class::Untracked)]);
    assert!(matches!(
        read(20),
        Err(Refusal::Incomplete {
            limit: Limit::Entries,
            ..
        })
    ));
}

/// R8 (Fable's prediction): 20,000 files in an ignored `target/` audit clean
/// within budget, and nothing inside `target/` is read: the entry budget
/// that passes is the top's own entries and `src`'s.
#[test]
fn a_large_ignored_folder_is_never_read() {
    let repo = Repo::new("target");
    repo.write(".gitignore", "/target/\n");
    repo.write("src/lib.rs", "l\n");
    repo.commit();
    for d in 0..20 {
        let dir = repo.0.join(format!("target/debug/d{d}"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..1000 {
            std::fs::write(dir.join(format!("f{f}")), "").unwrap();
        }
    }
    let audit = |entries| {
        let checkout = repo.checkout();
        let runs = crate::git_runs();
        let found = changes(
            &checkout,
            Conversion::Changed,
            &[Class::Untracked, Class::Nested],
            &Budget {
                entries,
                ..Budget::DEFAULT
            },
        );
        assert_eq!(crate::git_runs(), runs, "the audit started git");
        found
    };
    // The top holds `.git`, `.gitignore`, `src` and `target`; `src` holds
    // `lib.rs`.
    let clean = audit(5).expect("within budget");
    assert!(clean.untracked.is_empty() && clean.nested.is_empty() && clean.ignored.is_empty());
    assert!(matches!(
        audit(4),
        Err(Refusal::Incomplete {
            limit: Limit::Entries,
            ..
        })
    ));
}

/// R3: each walk limit admits exactly its units; one past it refuses with
/// that limit, never a partial answer.
#[test]
fn each_walk_limit_refuses_one_past_it() {
    let repo = Repo::new("budget");
    repo.write(".gitignore", "*.log\nx\n");
    repo.write("a/b/c/tracked", "t\n");
    repo.commit();
    repo.write("a/b/c/new", "n\n");
    repo.write("top", "t\n");
    let limit = |budget: Budget| match repo.changes(&budget) {
        Err(Refusal::Incomplete { limit, .. }) => Some(limit),
        Ok(_) => None,
        Err(e) => panic!("{e}"),
    };
    let base = Budget::DEFAULT;
    // The top's `.git`, `.gitignore`, `a` and `top`; `a`'s `b`, `b`'s `c`,
    // and `c`'s two files.
    assert_eq!(limit(Budget { entries: 8, ..base }), None);
    assert_eq!(limit(Budget { entries: 7, ..base }), Some(Limit::Entries));
    assert_eq!(limit(Budget { depth: 3, ..base }), None);
    assert_eq!(limit(Budget { depth: 2, ..base }), Some(Limit::Depth));
    // The two untracked files.
    assert_eq!(limit(Budget { names: 2, ..base }), None);
    assert_eq!(limit(Budget { names: 1, ..base }), Some(Limit::Names));
    // A blank CRLF line holds no pattern (review V2 F20).
    let crlf = Repo::new("budget-crlf");
    // A byte-order mark before a comment, and a line of only a tab, hold
    // none either (review V3 F24).
    crlf.write(".gitignore", "\u{feff}# notes\r\n*.log\r\n\r\n \r\n\t\r\n");
    crlf.commit();
    crlf.write("x.log", "x\n");
    assert!(
        crlf.changes(&Budget {
            patterns: 1,
            ..Budget::DEFAULT
        })
        .is_ok()
    );
    // `*.log\nx\n`: 8 bytes, 2 patterns.
    assert_eq!(
        limit(Budget {
            rule_bytes: 8,
            ..base
        }),
        None
    );
    assert_eq!(
        limit(Budget {
            rule_bytes: 7,
            ..base
        }),
        Some(Limit::RuleBytes)
    );
    assert_eq!(
        limit(Budget {
            patterns: 2,
            ..base
        }),
        None
    );
    assert_eq!(
        limit(Budget {
            patterns: 1,
            ..base
        }),
        Some(Limit::Patterns)
    );
}

/// R6: the whole-tree mode lists every regular file and link (a
/// `.gitignore` there is a file and hides nothing), never follows a link,
/// opens a leaf only as the file listed, refuses a FIFO, checks the
/// folder's identity when given, and keeps to the same budget.
#[test]
fn the_whole_tree_mode_lists_every_file_and_refuses_a_special_one() {
    let base = std::env::temp_dir().join(format!("git-walk-tree-{}", unique()));
    std::fs::create_dir_all(base.join("export/sub/deeper")).unwrap();
    let root = base.canonicalize().unwrap().join("export");
    std::fs::write(root.join(".gitignore"), "*\n").unwrap();
    std::fs::write(root.join("a.key"), "k\n").unwrap();
    std::fs::write(root.join("sub/deeper/b"), "b\n").unwrap();
    std::os::unix::fs::symlink("/etc", root.join("sub/out")).unwrap();
    let id = {
        use std::os::unix::fs::MetadataExt as _;
        let m = std::fs::symlink_metadata(&root).unwrap();
        (m.dev(), m.ino())
    };
    let tree = |id, budget: &Budget| {
        collect(
            Anchor::Tree { folder: &root, id },
            &everywhere,
            &[Class::File],
            budget,
        )
    };
    let runs = crate::git_runs();
    assert_eq!(
        tree(Some(id), &Budget::DEFAULT).unwrap(),
        [
            (".gitignore".into(), Class::File),
            ("a.key".into(), Class::File),
            ("sub/deeper/b".into(), Class::File),
            ("sub/out".into(), Class::File),
        ]
    );
    assert_eq!(crate::git_runs(), runs, "a tree walk started git");
    assert!(matches!(
        tree(Some((id.0, id.1 + 1)), &Budget::DEFAULT),
        Err(Refusal::Moved { .. })
    ));
    // The root's three entries, `sub`'s two and `deeper`'s one.
    let entries = |entries| Budget {
        entries,
        ..Budget::DEFAULT
    };
    assert!(tree(None, &entries(6)).is_ok());
    assert!(matches!(
        tree(None, &entries(5)),
        Err(Refusal::Incomplete {
            limit: Limit::Entries,
            ..
        })
    ));
    let how = Walk {
        scope: &everywhere,
        want: &[Class::File],
        excludes: Excludes::Refuse,
    };
    let mut seen = Vec::new();
    walk(
        Anchor::Tree {
            folder: &root,
            id: None,
        },
        &how,
        &Budget::DEFAULT,
        &mut |e| {
            match e.kind {
                Kind::File => {
                    let fd = e.open_leaf().expect("the listed file");
                    let mut text = String::new();
                    std::io::Read::read_to_string(&mut std::fs::File::from(fd), &mut text).unwrap();
                    seen.push(text);
                }
                Kind::Link => {
                    assert!(e.open_leaf().is_err(), "a link isn't opened as a file");
                    let text = e.read_link(4096).unwrap().expect("a short link");
                    seen.push(String::from_utf8(text).unwrap());
                }
                Kind::Folder => unreachable!("folders aren't listed"),
            }
            ControlFlow::Continue(())
        },
    )
    .unwrap();
    seen.sort();
    assert_eq!(seen, ["*\n", "/etc", "b\n", "k\n"]);
    fifo(&root.join("sub/pipe"));
    assert_eq!(
        tree(None, &Budget::DEFAULT),
        Err(Refusal::Special {
            at: "sub/pipe".into()
        })
    );
    std::fs::remove_dir_all(&base).unwrap();
}

/// The whole-tree top is opened as the export digest opens its root
/// (review 1 F1): a link named with a trailing slash, which `O_NOFOLLOW`
/// follows on Darwin, refuses; a final `.` or `..` refuses; a folder named
/// with trailing slashes is the folder.
#[test]
fn the_whole_tree_top_is_never_reached_through_a_link() {
    let base = std::env::temp_dir().join(format!("git-walk-top-{}", unique()));
    std::fs::create_dir_all(base.join("export")).unwrap();
    let base = base.canonicalize().unwrap();
    std::fs::write(base.join("export/a"), "a\n").unwrap();
    std::os::unix::fs::symlink("export", base.join("link")).unwrap();
    let tree = |folder: &Path| {
        collect(
            Anchor::Tree { folder, id: None },
            &everywhere,
            &[Class::File],
            &Budget::DEFAULT,
        )
    };
    let named = |name: &str| PathBuf::from(format!("{}/{name}", base.display()));
    assert_eq!(
        tree(&named("export//")).unwrap(),
        [("a".into(), Class::File)]
    );
    for name in [
        "link",
        "link/",
        "link//",
        "export/.",
        "export/..",
        "export/sub/..",
    ] {
        assert!(
            matches!(tree(&named(name)), Err(Refusal::Unreadable { .. })),
            "{name}"
        );
    }
    std::fs::remove_dir_all(&base).unwrap();
}

/// R1's seams: a folder swapped for a link before it's opened refuses; one
/// swapped once it's held is still read through the descriptor held (its
/// own `.gitignore` and files, never the link's target); a `.gitignore`
/// swapped for a FIFO is [`Layout::IgnoreFile`], never waited on; a folder
/// is listed through the descriptor it was opened with; a leaf swapped
/// after the listing refuses its open.
#[test]
fn swaps_are_refused_or_read_through_the_held_folder() {
    let repo = Repo::new("swaps");
    repo.write("keep", "k\n");
    repo.commit();
    repo.write("dir/.gitignore", "hidden\n");
    repo.write("dir/hidden", "h\n");
    repo.write("dir/shown", "s\n");
    let outside = repo.sibling("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("other"), "o\n").unwrap();
    let (dir, moved) = (repo.0.join("dir"), repo.sibling("moved"));
    let swap = {
        let (dir, moved, outside) = (dir.clone(), moved.clone(), outside.clone());
        move || {
            std::fs::rename(&dir, &moved).unwrap();
            std::os::unix::fs::symlink(&outside, &dir).unwrap();
        }
    };
    let restore = || {
        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(&moved, &dir).unwrap();
    };
    let seam = |swap: Box<dyn Fn()>| -> Box<dyn FnMut(&Path)> {
        Box::new(move |rel: &Path| {
            if rel == Path::new("dir") {
                swap();
            }
        })
    };

    BEFORE_FOLDER.with(|s| *s.borrow_mut() = Some(seam(Box::new(swap.clone()))));
    let before = repo.entries(&everywhere, &Budget::DEFAULT);
    BEFORE_FOLDER.with(|s| *s.borrow_mut() = None);
    assert!(
        matches!(&before, Err(Refusal::Unreadable { at, .. }) if at == Path::new("dir")),
        "{before:?}"
    );
    restore();

    let held = [
        ("dir/.gitignore".to_owned(), Class::Untracked),
        ("dir/hidden".to_owned(), Class::Ignored),
        ("dir/shown".to_owned(), Class::Untracked),
    ];
    BEFORE_RULES.with(|s| *s.borrow_mut() = Some(seam(Box::new(swap.clone()))));
    let read = repo.entries(&everywhere, &Budget::DEFAULT);
    BEFORE_RULES.with(|s| *s.borrow_mut() = None);
    assert_eq!(read.unwrap(), held, "its rules through the folder held");
    restore();
    AFTER_OPEN.with(|s| *s.borrow_mut() = Some(seam(Box::new(swap))));
    let read = repo.entries(&everywhere, &Budget::DEFAULT);
    AFTER_OPEN.with(|s| *s.borrow_mut() = None);
    assert_eq!(read.unwrap(), held, "its listing through the folder held");
    restore();

    let rules = dir.join(".gitignore");
    let to_fifo = move || {
        std::fs::remove_file(&rules).unwrap();
        fifo(&rules);
    };
    BEFORE_RULES.with(|s| *s.borrow_mut() = Some(seam(Box::new(to_fifo))));
    let read = repo.entries(&everywhere, &Budget::DEFAULT);
    BEFORE_RULES.with(|s| *s.borrow_mut() = None);
    assert_eq!(
        read,
        Err(Refusal::Unanswered {
            layout: Layout::IgnoreFile,
            at: "dir/.gitignore".into()
        })
    );
    std::fs::remove_file(dir.join(".gitignore")).unwrap();

    let checkout = repo.checkout();
    let how = Walk {
        scope: &everywhere,
        want: &[Class::Untracked],
        excludes: Excludes::Refuse,
    };
    // Allocate the replacement while the listed file still exists. Unlinking
    // the original first can let the filesystem reuse its inode number.
    let replacement = repo.sibling("replacement-leaf");
    std::fs::write(&replacement, "another\n").unwrap();
    let mut refused = 0;
    walk(
        Anchor::Checkout(&checkout),
        &how,
        &Budget::DEFAULT,
        &mut |e| {
            if e.path == Path::new("dir/shown") {
                std::fs::rename(&replacement, dir.join("shown")).unwrap();
                refused += usize::from(e.open_leaf().is_err());
            }
            ControlFlow::Continue(())
        },
    )
    .unwrap();
    assert_eq!(refused, 1, "another inode in the listed file's place");
}

#[test]
fn a_replacement_real_directory_is_refused_after_listing() {
    let repo = Repo::new("real-directory-swap");
    repo.write("keep", "k\n");
    repo.commit();
    repo.write("folder/leaf", "original\n");
    let original = repo.0.join("folder");
    let parked = repo.sibling("parked");
    BEFORE_FOLDER.with(|swap| {
        *swap.borrow_mut() = Some(Box::new(move |rel| {
            if rel == Path::new("folder") {
                std::fs::rename(&original, &parked).unwrap();
                std::fs::create_dir(&original).unwrap();
            }
        }));
    });
    let result = repo.entries(&everywhere, &Budget::DEFAULT);
    BEFORE_FOLDER.with(|swap| swap.borrow_mut().take());
    assert!(matches!(result, Err(Refusal::Unreadable { at, .. }) if at == Path::new("folder")));
}

/// The descriptors a walk holds are released however it ends (a full walk,
/// a sink's stop, a refusal), and at most the top and one per folder level
/// are held while it runs.
#[test]
fn a_walk_releases_its_descriptors_however_it_ends() {
    let repo = classes_fixture();
    let open = || std::fs::read_dir("/dev/fd").unwrap().count();
    let checkout = repo.checkout();
    let how = Walk {
        scope: &everywhere,
        want: CHECKOUT_CLASSES,
        excludes: Excludes::Refuse,
    };
    // The thread's repository cache opens its object store once, outside
    // any walk's count.
    walk(
        Anchor::Checkout(&checkout),
        &how,
        &Budget::DEFAULT,
        &mut |_| ControlFlow::Continue(()),
    )
    .unwrap();
    let before = open();
    let mut deepest = 0;
    let done = walk(
        Anchor::Checkout(&checkout),
        &how,
        &Budget::DEFAULT,
        &mut |_| {
            deepest = deepest.max(open());
            ControlFlow::Continue(())
        },
    );
    assert_eq!(done, Ok(Walked::Done));
    assert_eq!(open(), before);
    // `deep/er/x.txt` is the deepest: the top, `deep` and `er`.
    assert!(deepest <= before + 3, "{deepest} open, {before} before");
    let stopped = walk(
        Anchor::Checkout(&checkout),
        &how,
        &Budget::DEFAULT,
        &mut |_| ControlFlow::Break(()),
    );
    assert_eq!(stopped, Ok(Walked::Stopped));
    assert_eq!(open(), before);
    let refused = walk(
        Anchor::Checkout(&checkout),
        &how,
        &Budget {
            entries: 3,
            ..Budget::DEFAULT
        },
        &mut |_| ControlFlow::Continue(()),
    );
    assert!(refused.is_err());
    assert_eq!(open(), before);
}

/// R4: a configured excludes file refuses, typed and with no process
/// started; under [`Excludes::Read`] its rules apply.
#[test]
fn an_excludes_file_refuses_unless_the_caller_reads_it() {
    let repo = Repo::new("excludes");
    repo.write("a", "a\n");
    repo.commit();
    repo.write("secret.env", "s\n");
    let rules = repo.sibling("ignore");
    std::fs::write(&rules, "*.env\n").unwrap();
    repo.git(&["config", "core.excludesFile", rules.to_str().unwrap()]);
    assert_eq!(
        repo.changes(&Budget::DEFAULT),
        Err(Refusal::Unanswered {
            layout: Layout::ExcludesFile,
            at: PathBuf::new()
        })
    );
    let checkout = repo.checkout();
    let how = Walk {
        scope: &everywhere,
        want: CHECKOUT_CLASSES,
        excludes: Excludes::Read(Some(&rules)),
    };
    let mut out = Vec::new();
    walk(
        Anchor::Checkout(&checkout),
        &how,
        &Budget::DEFAULT,
        &mut |e| {
            out.push((shown(e.path), e.class));
            ControlFlow::Continue(())
        },
    )
    .unwrap();
    assert_eq!(out, [("secret.env".to_owned(), Class::Ignored)]);
    // An include isn't followed by the isolated read, and could set one
    // (review 1 F5), also when it is added after a first read on this
    // thread (review V2 F5): the read cache isn't cleared here.
    let repo = Repo::new("excludes-included");
    repo.write("a", "a\n");
    repo.commit();
    assert!(repo.changes(&Budget::DEFAULT).is_ok());
    let checkout = crate::checked_worktree(&repo.0).unwrap();
    let included = repo.sibling("more.cfg");
    std::fs::write(
        &included,
        format!("[core]\n\texcludesFile = {}\n", rules.display()),
    )
    .unwrap();
    repo.git(&["config", "include.path", included.to_str().unwrap()]);
    assert_eq!(
        changes(
            &checkout,
            Conversion::Exact,
            CHECKOUT_CLASSES,
            &Budget::DEFAULT
        ),
        Err(Refusal::Unanswered {
            layout: Layout::ExcludesFile,
            at: PathBuf::new()
        })
    );
    assert_eq!(
        repo.changes(&Budget::DEFAULT),
        Err(Refusal::Unanswered {
            layout: Layout::ExcludesFile,
            at: PathBuf::new()
        })
    );
}

/// Nested repositories as git tells them: a fresh one with an unborn HEAD
/// and a linked worktree (a `.git` file naming its git folder) are one
/// entry each; an empty `.git` file, a malformed one and an empty `.git`
/// folder leave their folder an ordinary one; a folder the index holds
/// paths in is entered even with a repository in it; an ignored one is one
/// ignored folder.
#[test]
fn nested_repositories_are_told_as_git_tells_them() {
    let repo = Repo::new("nested");
    repo.write(".gitignore", "/skipped/\n/linked-ignored/\n");
    repo.write("tracked/a", "a\n");
    repo.commit();
    repo.git(&["branch", "side"]);
    for dir in ["fresh", "skipped", "tracked"] {
        std::fs::create_dir_all(repo.0.join(dir)).unwrap();
        git_in(
            &repo.0.join(dir),
            &["-c", "init.templateDir=", "init", "--quiet"],
        );
    }
    repo.git(&["worktree", "add", "--quiet", "linked", "side"]);
    repo.write("empty-file/.git", "");
    repo.write("empty-file/x", "x\n");
    repo.write("malformed/.git", "not a gitdir line\n");
    repo.write("malformed/x", "x\n");
    std::fs::create_dir_all(repo.0.join("empty-dir/.git")).unwrap();
    repo.write("empty-dir/x", "x\n");
    repo.write("tracked/new", "n\n");
    let found = repo.changes(&Budget::DEFAULT).unwrap();
    assert_eq!(names(&found.nested), ["fresh", "linked"]);
    assert_eq!(
        names(&found.untracked),
        ["empty-dir/x", "empty-file/x", "malformed/x", "tracked/new"]
    );
    assert_eq!(names(&found.ignored), ["skipped"]);
}

/// A nested repository's marker that git would follow a link to is never
/// followed (review 1 F7): a `.git` link, `objects/` or `refs/` as a link,
/// a `commondir` link, and a `.git` file naming a link each refuse as
/// [`Layout::NestedLink`]. A `.git` file without git's exact `gitdir: `
/// leaves its folder an ordinary one, as git's `read_gitfile_gently` reads
/// it.
#[test]
fn nested_markers_git_would_follow_are_refused() {
    let real = Repo::new("marker-target");
    real.write("a", "a\n");
    real.commit();
    let real_git = real.0.join(".git");
    let refused = |name: &str, make: &dyn Fn(&Path)| {
        let repo = Repo::new(name);
        repo.write("a", "a\n");
        repo.commit();
        std::fs::create_dir_all(repo.0.join("sub")).unwrap();
        make(&repo.0.join("sub"));
        repo.changes(&Budget::DEFAULT)
    };
    let link = |target: &Path, at: &Path| std::os::unix::fs::symlink(target, at).unwrap();
    let git_folder = |sub: &Path| {
        let git = sub.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        git
    };
    let nested_link = Err(Refusal::Unanswered {
        layout: Layout::NestedLink,
        at: "sub/.git".into(),
    });
    assert_eq!(
        refused("git-link", &|sub| link(&real_git, &sub.join(".git"))),
        nested_link
    );
    for marker in ["objects", "refs"] {
        let made = refused(&format!("{marker}-link"), &|sub| {
            let git = git_folder(sub);
            std::fs::remove_dir(git.join(marker)).unwrap();
            link(&real_git.join(marker), &git.join(marker));
        });
        assert_eq!(made, nested_link, "{marker}");
    }
    let made = refused("commondir-link", &|sub| {
        let git = git_folder(sub);
        std::fs::write(sub.join("common-text"), format!("{}\n", real_git.display())).unwrap();
        link(&sub.join("common-text"), &git.join("commondir"));
    });
    assert_eq!(made, nested_link);
    // A trailing slash, which makes `O_NOFOLLOW` follow a final link on
    // Darwin, and a final `.` (review V2 F7).
    for target in ["alias", "alias/", "alias//", "alias/."] {
        let made = refused("gitdir-link", &|sub| {
            link(&real_git, &sub.join("alias"));
            std::fs::write(sub.join(".git"), format!("gitdir: {target}\n")).unwrap();
        });
        assert_eq!(made, nested_link, "{target}");
    }
    let repo = Repo::new("gitdir-loose");
    repo.write("a", "a\n");
    repo.commit();
    repo.write("sub/.git", &format!("gitdir:{}\n", real_git.display()));
    repo.write("sub/x", "x\n");
    let found = repo.changes(&Budget::DEFAULT).unwrap();
    assert!(found.nested.is_empty());
    assert_eq!(names(&found.untracked), ["sub/x"]);
    assert_eq!(git_lists(&repo.0), [("sub/x".to_owned(), Class::Untracked)]);
    repo.write("sub/.git", &format!("gitdir: {}\r\n", real_git.display()));
    assert_eq!(
        names(&repo.changes(&Budget::DEFAULT).unwrap().nested),
        ["sub"]
    );
    assert_eq!(git_lists(&repo.0), [("sub".to_owned(), Class::Nested)]);
}

/// In an ignored folder entered along the scope, a nested repository under
/// the scope stays ignored, one entry (review 1 F13); one above the scope
/// is the nested repository the scope is in. [`super::Entry::holds`]
/// keeps to the depth budget (review 1 F8).
#[test]
fn a_nested_repository_in_an_ignored_folder_stays_ignored() {
    let repo = classes_fixture();
    std::fs::create_dir_all(repo.0.join("target/inner/a/b")).unwrap();
    git_in(
        &repo.0.join("target/inner"),
        &["-c", "init.templateDir=", "init", "--quiet"],
    );
    std::fs::write(repo.0.join("target/inner/a/b/c"), "c\n").unwrap();
    let walked = |asked| repo.entries(&one(asked), &Budget::DEFAULT).unwrap();
    assert_eq!(
        walked("target/inner"),
        [("target/inner".into(), Class::IgnoredFolder)]
    );
    assert_eq!(
        walked("target/inner/a/b/c"),
        [("target/inner".into(), Class::Nested)]
    );
    // `target/inner` is two folders down; `a/b/c` opens two more.
    let holds = |depth| {
        let checkout = repo.checkout();
        let scope = one("target/inner/a/b/c");
        let how = Walk {
            scope: &scope,
            want: CHECKOUT_CLASSES,
            excludes: Excludes::Refuse,
        };
        let mut held = None;
        walk(
            Anchor::Checkout(&checkout),
            &how,
            &Budget {
                depth,
                ..Budget::DEFAULT
            },
            &mut |e| {
                held = Some(e.holds(Path::new("a/b/c")));
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        held.expect("the nested repository")
    };
    assert_eq!(holds(4), Ok(true));
    assert!(matches!(
        holds(3),
        Err(Refusal::Incomplete {
            limit: Limit::Depth,
            ..
        })
    ));
}

/// Names as git reads them where it precomposes and folds case (macOS's
/// defaults at `git init`): a decomposed name is listed precomposed on
/// macOS (as the disk spells it elsewhere, where git ignores the setting),
/// and a file the index lists in another case is tracked.
#[test]
fn names_are_precomposed_and_folded_as_the_config_asks() {
    let repo = Repo::new("names");
    repo.write("Mixed.rs", "m\n");
    repo.commit();
    repo.git(&["config", "core.precomposeUnicode", "true"]);
    repo.git(&["config", "core.ignoreCase", "true"]);
    std::fs::rename(repo.0.join("Mixed.rs"), repo.0.join("x")).unwrap();
    std::fs::rename(repo.0.join("x"), repo.0.join("mixed.rs")).unwrap();
    repo.write("cafe\u{301}.md", "d\n");
    let walked = repo.entries(&everywhere, &Budget::DEFAULT).unwrap();
    // Git's own answer on each platform: it precomposes only on macOS, the
    // one platform it builds that for, and folds case everywhere (V7 F27).
    assert_eq!(walked, git_lists(&repo.0));
    let name = if cfg!(target_os = "macos") {
        "caf\u{e9}.md"
    } else {
        "cafe\u{301}.md"
    };
    assert_eq!(walked, [(name.to_owned(), Class::Untracked)]);
}

/// A skip-worktree `.gitignore` the disk lacks is read from the index's
/// blob, as git reads it.
#[test]
fn a_skip_worktree_gitignore_is_read_from_the_index() {
    let repo = Repo::new("skipped");
    repo.write("sub/.gitignore", "*.tmp\n");
    repo.write("sub/a", "a\n");
    repo.commit();
    repo.git(&["update-index", "--skip-worktree", "sub/.gitignore"]);
    std::fs::remove_file(repo.0.join("sub/.gitignore")).unwrap();
    repo.write("sub/x.tmp", "t\n");
    repo.write("sub/y", "y\n");
    let found = repo.changes(&Budget::DEFAULT).unwrap();
    assert_eq!(names(&found.untracked), ["sub/y"]);
    assert_eq!(names(&found.ignored), ["sub/x.tmp"]);
    // Under core.ignoreCase, a folder spelled in another case still finds
    // its indexed rules (review 1 F14).
    repo.git(&["config", "core.ignoreCase", "true"]);
    std::fs::rename(repo.0.join("sub"), repo.0.join("tmp-name")).unwrap();
    std::fs::rename(repo.0.join("tmp-name"), repo.0.join("SUB")).unwrap();
    let found = repo.changes(&Budget::DEFAULT).unwrap();
    assert_eq!(names(&found.untracked), ["SUB/y"]);
    assert_eq!(names(&found.ignored), ["SUB/x.tmp"]);
}

/// Generated trees (a fixed-seed generator: folders, files, links in and
/// out, ignore patterns with negation, an ignored folder, nested
/// repositories, depth), with git as the oracle: every path and its class
/// is what `git status --ignored=matching` lists (review 1 F16). And their
/// structure: two walks are equal, the streamed entries are the collected
/// ones, and the entry budget that passes at L refuses at L - 1.
#[test]
fn generated_trees_walk_the_same_and_refuse_only_past_their_budget() {
    let mut seed: u64 = 0x5eed_1a04;
    let mut next = move |n: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % n
    };
    for round in 0..6 {
        let repo = Repo::new(&format!("gen{round}"));
        repo.write(".gitignore", "*.o\n/out/\n!keep.o\n");
        repo.write("tracked", "t\n");
        repo.commit();
        let mut folders = vec![PathBuf::new()];
        for i in 0..(20 + next(40)) {
            let parent = folders[next(folders.len() as u64) as usize].clone();
            let at = |name: String| repo.0.join(parent.join(name));
            match next(6) {
                0 if parent.components().count() < 5 => {
                    let dir = parent.join(format!("d{i}"));
                    std::fs::create_dir_all(repo.0.join(&dir)).unwrap();
                    folders.push(dir);
                }
                1 => std::fs::write(at(format!("f{i}.o")), "").unwrap(),
                2 => std::fs::write(at("keep.o".into()), "").unwrap(),
                3 => std::os::unix::fs::symlink(
                    if next(2) == 0 { "/" } else { "tracked" },
                    at(format!("l{i}")),
                )
                .unwrap(),
                4 => {
                    std::fs::create_dir_all(repo.0.join("out")).unwrap();
                    std::fs::write(repo.0.join(format!("out/o{i}")), "").unwrap();
                }
                5 if next(3) == 0 => {
                    let dir = repo.0.join(parent.join(format!("n{i}")));
                    std::fs::create_dir_all(&dir).unwrap();
                    git_in(&dir, &["-c", "init.templateDir=", "init", "--quiet"]);
                    std::fs::write(dir.join("inside"), "").unwrap();
                }
                _ => std::fs::write(at(format!("f{i}")), "").unwrap(),
            }
        }
        let first = repo.entries(&everywhere, &Budget::DEFAULT).unwrap();
        assert_eq!(first, git_lists(&repo.0), "round {round} against git");
        assert_eq!(repo.entries(&everywhere, &Budget::DEFAULT).unwrap(), first);
        let collected = repo.changes(&Budget::DEFAULT).unwrap();
        let mut from_changes: Vec<String> = names(&collected.untracked)
            .into_iter()
            .chain(names(&collected.ignored))
            .chain(names(&collected.nested))
            .collect();
        from_changes.sort();
        let streamed: Vec<String> = first.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(streamed, from_changes, "round {round}");
        let with = |entries| {
            repo.entries(
                &everywhere,
                &Budget {
                    entries,
                    ..Budget::DEFAULT
                },
            )
        };
        let mut least = 1;
        while with(least).is_err() {
            least += 1;
        }
        assert_eq!(with(least).unwrap(), first, "round {round}");
        assert!(
            matches!(
                with(least - 1),
                Err(Refusal::Incomplete {
                    limit: Limit::Entries,
                    ..
                })
            ),
            "round {round}"
        );
    }
}

/// An ignored folder the index holds paths in is read whole, as git's
/// `--ignored=matching` read lists it: its untracked file is ignored, and an
/// untracked folder in it (even an empty one) is one ignored folder
/// (captured once, Git 2.50.1).
#[test]
fn an_ignored_folder_the_index_holds_paths_in_is_read_as_git_reads_it() {
    let repo = Repo::new("tracked-ignored");
    repo.write(".gitignore", "vendor/\n");
    repo.write("vendor/kept", "t\n");
    repo.git(&["add", ".gitignore"]);
    repo.git(&["add", "-f", "vendor/kept"]);
    repo.git(&["commit", "--quiet", "-m", "fixture"]);
    repo.write("vendor/new", "x\n");
    repo.write("vendor/sub/deeper/y", "y\n");
    std::fs::create_dir_all(repo.0.join("vendor/empty")).unwrap();
    let found = repo.changes(&Budget::DEFAULT).unwrap();
    assert!(found.untracked.is_empty() && found.nested.is_empty());
    assert_eq!(
        names(&found.ignored),
        ["vendor/empty", "vendor/new", "vendor/sub"]
    );
}

/// CREDTREE (docs/design/xcheck.md §4.1): a link's text is read bounded,
/// `None` once it's longer than the limit and whole at the limit, with no
/// allocation a huge limit asks for; a file opens only as the one its stat
/// saw, so another regular file renamed over it, or a FIFO with no writer,
/// refuses without waiting; and a top handed to `walk_tree_from` is walked
/// as `Anchor::Tree` walks it.
#[test]
fn leaves_read_bounded_and_checked_and_a_held_top_walks() {
    use std::os::fd::AsFd as _;
    let base = std::env::temp_dir().join(format!("git-walk-leaf-{}", unique()));
    std::fs::create_dir_all(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let text = "t".repeat(300);
    std::os::unix::fs::symlink(&text, base.join("long")).unwrap();
    std::fs::write(base.join("f"), "one\n").unwrap();
    let top = super::open_tree(&base, None).unwrap();
    let at = Path::new("long");
    let read = |max| super::read_link_at(top.as_fd(), "long".as_ref(), at, max).unwrap();
    assert_eq!(read(299), None);
    assert_eq!(read(300).as_deref(), Some(text.as_bytes()));
    assert_eq!(read(u64::MAX).as_deref(), Some(text.as_bytes()));
    let not_link = super::read_link_at(top.as_fd(), "f".as_ref(), Path::new("f"), 10);
    assert!(
        not_link.unwrap_err().to_string().contains("replaced"),
        "a file isn't a link"
    );

    let stat = |name: &str| {
        use std::os::unix::fs::MetadataExt as _;
        let m = std::fs::symlink_metadata(base.join(name)).unwrap();
        (m.dev(), m.ino())
    };
    let seen = stat("f");
    assert!(super::open_file(top.as_fd(), "f".as_ref(), Path::new("f"), seen).is_ok());
    std::fs::write(base.join("g"), "two\n").unwrap();
    std::fs::rename(base.join("g"), base.join("f")).unwrap();
    let swapped = super::open_file(top.as_fd(), "f".as_ref(), Path::new("f"), seen);
    assert!(swapped.unwrap_err().to_string().contains("it was replaced"));
    std::fs::remove_file(base.join("f")).unwrap();
    let made = Command::new("mkfifo")
        .arg(base.join("f"))
        .status()
        .expect("run mkfifo");
    assert!(made.success());
    let fifo = super::open_file(top.as_fd(), "f".as_ref(), Path::new("f"), seen);
    assert!(fifo.unwrap_err().to_string().contains("it was replaced"));
    std::fs::remove_file(base.join("f")).unwrap();

    // F2: only one plain name, so no folder (nor a link to one outside)
    // is resolved on the way.
    let outside = base.with_extension("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("g"), "out\n").unwrap();
    std::os::unix::fs::symlink(&outside, base.join("sub")).unwrap();
    std::os::unix::fs::symlink("text", outside.join("l")).unwrap();
    let out_id = stat("sub/g");
    for name in ["sub/g", "", ".", "..", "/etc/hosts"] {
        let opened = super::open_file(top.as_fd(), name.as_ref(), Path::new(name), out_id);
        assert!(
            opened.unwrap_err().to_string().contains("not one name"),
            "{name:?} opened"
        );
    }
    let through = super::read_link_at(top.as_fd(), "sub/l".as_ref(), Path::new("sub/l"), 99);
    assert!(through.unwrap_err().to_string().contains("not one name"));
    std::fs::remove_file(base.join("sub")).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();

    let how = Walk {
        scope: &everywhere,
        want: &[Class::File],
        excludes: Excludes::Refuse,
    };
    let mut names = Vec::new();
    let walked = super::walk_tree_from(top, &base, &how, &Budget::DEFAULT, &mut |e| {
        names.push(e.path.to_string_lossy().into_owned());
        ControlFlow::Continue(())
    });
    assert_eq!(walked, Ok(Walked::Done));
    assert_eq!(names, ["long"]);
    std::fs::remove_dir_all(&base).unwrap();
}
