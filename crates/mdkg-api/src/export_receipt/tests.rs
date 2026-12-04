//! The format freeze (V1, V2, `to_json`), and docs/design/xcheck.md
//! §6.6's XCHECK-E-1 cases: the walk's refusals, budgets and change
//! checks, and the receipt's two-step parse.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use super::*;

/// V1 (xcheck.md §6.1): frozen. Changing it is schema v2.
const V1: &str = "a0de15d1f14c0963154ba9c7a7884fe605499c69497fb50e2cd601c15048fcba";
/// V2, the ordering vector: frozen.
const V2: &str = "0fea5f204ffbe0fa9f85338a1ea0752e839589c7ec9ca1504bfd161a01bbe415";
/// What V2's tree would give if `a/` were visited before `a.txt`.
const V2_NAIVE_ORDER: &str = "523bde68cc94deacf2c63788c3f928be5740bcd6c29307e16d485877ba619d6b";

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        // Under /tmp, not the platform's long temporary folder: the socket
        // case's path must fit a Unix socket address (104 bytes on macOS).
        let dir = Path::new("/tmp").join(format!("mdkg-er-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).expect("scratch folder");
        Scratch(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn file(&self, rel: &str, bytes: &[u8], mode: u32) -> PathBuf {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(&path, bytes).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn v1_tree() -> Scratch {
    let tree = Scratch::new();
    tree.file("README.md", b"hello\n", 0o644);
    tree.file("bin/tool", b"tool\n", 0o755);
    tree.file("src/a.rs", b"", 0o644);
    tree
}

fn hex_of(tree: &Scratch) -> String {
    digest(tree.path(), &Limits::default()).expect("digest").hex
}

fn refusal(tree: &Scratch) -> Refusal {
    digest(tree.path(), &Limits::default()).expect_err("refused")
}

#[test]
fn v1_is_frozen() {
    let tree = v1_tree();
    let digested = digest(tree.path(), &Limits::default()).expect("digest");
    assert_eq!(
        digested.hex, V1,
        "V1 changed: that is schema v2, not an edit of v1"
    );
    assert_eq!((digested.files, digested.bytes), (3, 11));
}

#[test]
fn v2_is_byte_order_of_full_paths() {
    let tree = Scratch::new();
    tree.file("a.txt", b"1\n", 0o644);
    tree.file("a/b", b"2\n", 0o644);
    let got = hex_of(&tree);
    assert_ne!(
        got, V2_NAIVE_ORDER,
        "the walk visited a/ before a.txt: each folder must sort as `name/`"
    );
    assert_eq!(got, V2, "V2 changed: that is schema v2, not an edit of v1");
}

#[test]
fn the_visitor_sees_the_bytes_hashed_in_digest_order() {
    let tree = v1_tree();
    let mut seen = Vec::new();
    let digested = open(tree.path(), &Limits::default(), None, NEVER)
        .expect("open")
        .digest_each(
            &mut |file| {
                seen.push((file.path.to_vec(), file.executable, file.bytes.to_vec()));
                Ok(())
            },
            NEVER,
        )
        .expect("digest");
    assert_eq!(digested.hex, V1);
    assert_eq!(
        seen,
        vec![
            (b"README.md".to_vec(), false, b"hello\n".to_vec()),
            (b"bin/tool".to_vec(), true, b"tool\n".to_vec()),
            (b"src/a.rs".to_vec(), false, Vec::new()),
        ]
    );
}

#[test]
fn the_pre_pass_lists_every_entry_in_digest_order() {
    let tree = Scratch::new();
    tree.file("a.txt", b"1\n", 0o644);
    tree.file("a/b", b"2\n", 0o644);
    let opened = open(tree.path(), &Limits::default(), None, NEVER).expect("open");
    let paths: Vec<(Vec<u8>, Kind)> = opened.paths().map(|(p, k)| (p.to_vec(), k)).collect();
    assert_eq!(
        paths,
        vec![
            (b"a.txt".to_vec(), Kind::File),
            (b"a".to_vec(), Kind::Folder),
            (b"a/b".to_vec(), Kind::File),
        ]
    );
}

#[test]
fn only_the_owner_execute_bit_makes_a_file_executable() {
    let plain = Scratch::new();
    plain.file("x", b"x", 0o644);
    let plain = hex_of(&plain);
    for (mode, executable) in [
        (0o744, true),
        (0o654, false),
        (0o645, false),
        (0o611, false),
    ] {
        let tree = Scratch::new();
        tree.file("x", b"x", mode);
        assert_eq!(hex_of(&tree) != plain, executable, "mode {mode:o}");
    }
}

#[test]
fn empty_folders_add_nothing_and_content_may_hold_nul() {
    let bare = Scratch::new();
    bare.file("f", b"a\0b", 0o644);
    let with_folders = Scratch::new();
    with_folders.file("f", b"a\0b", 0o644);
    std::fs::create_dir_all(with_folders.path().join("empty/inner")).expect("folders");
    assert_eq!(hex_of(&bare), hex_of(&with_folders));
    let other = Scratch::new();
    other.file("f", b"a\0c", 0o644);
    assert_ne!(hex_of(&bare), hex_of(&other));
}

#[test]
fn names_are_raw_bytes() {
    let tree = Scratch::new();
    let name = OsStr::from_bytes(b"caf\xc3\xa9");
    std::fs::write(tree.path().join(name), b"x").expect("write");
    let mut seen = Vec::new();
    open(tree.path(), &Limits::default(), None, NEVER)
        .expect("open")
        .digest_each(
            &mut |file| {
                seen.push(file.path.to_vec());
                Ok(())
            },
            NEVER,
        )
        .expect("digest");
    // macOS may store a normalized name; the digest takes whatever the
    // directory gives, unchanged.
    let listed: Vec<Vec<u8>> = std::fs::read_dir(tree.path())
        .expect("list")
        .map(|e| e.expect("entry").file_name().as_bytes().to_vec())
        .collect();
    assert_eq!(seen, listed);
    let invalid = OsStr::from_bytes(b"\xff\xfe");
    match std::fs::write(tree.path().join(invalid), b"y") {
        Ok(()) => {
            let digested = digest(tree.path(), &Limits::default()).expect("a non-UTF-8 name");
            assert_eq!(digested.files, 2);
        }
        // APFS refuses names that aren't UTF-8 (EILSEQ).
        Err(e) => eprintln!("skipped the non-UTF-8 name: {e}"),
    }
}

#[test]
fn links_fifos_sockets_and_git_are_refused_unopened() {
    let link = Scratch::new();
    link.file("a", b"x", 0o644);
    std::os::unix::fs::symlink("a", link.path().join("b")).expect("link");
    assert!(
        matches!(refusal(&link), Refusal::Special { kind: Special::Link, path } if path == b"b")
    );

    // A FIFO opened for reading would block: the pre-pass never opens it.
    let fifo = Scratch::new();
    fifo.file("a", b"x", 0o644);
    // rustix has no mkfifo on macOS, and the workspace forbids unsafe code:
    // the system's mkfifo makes it, as doctor.rs's FIFO case does.
    let made = std::process::Command::new("mkfifo")
        .arg(fifo.path().join("pipe"))
        .status()
        .expect("mkfifo");
    assert!(made.success());
    assert!(matches!(
        refusal(&fifo),
        Refusal::Special {
            kind: Special::Fifo,
            ..
        }
    ));

    let socket = Scratch::new();
    socket.file("a", b"x", 0o644);
    let _listener =
        std::os::unix::net::UnixListener::bind(socket.path().join("s")).expect("socket");
    assert!(matches!(
        refusal(&socket),
        Refusal::Special {
            kind: Special::Socket,
            ..
        }
    ));

    for (rel, folder) in [(".git", true), ("sub/.GIT", true), ("sub/.Git", false)] {
        let git = Scratch::new();
        git.file("a", b"x", 0o644);
        if folder {
            std::fs::create_dir_all(git.path().join(rel)).expect("git folder");
        } else {
            git.file(rel, b"gitdir: elsewhere\n", 0o644);
        }
        assert!(
            matches!(
                refusal(&git),
                Refusal::Special {
                    kind: Special::Git,
                    ..
                }
            ),
            "{rel}"
        );
    }

    let root_link = Scratch::new();
    root_link.file("real/a", b"x", 0o644);
    std::os::unix::fs::symlink("real", root_link.path().join("linked")).expect("link");
    let refused = digest(&root_link.path().join("linked"), &Limits::default()).expect_err("a link");
    assert!(matches!(
        refused,
        Refusal::Special {
            kind: Special::NotAFolder,
            ..
        }
    ));
}

#[test]
fn devices_are_refused_by_the_classifier() {
    // `mknod` of a device needs root, so the classifier is tested alone.
    assert_eq!(classify(FileType::CharacterDevice), Err(Special::Device));
    assert_eq!(classify(FileType::BlockDevice), Err(Special::Device));
    assert_eq!(classify(FileType::Unknown), Err(Special::Other));
    assert_eq!(classify(FileType::RegularFile), Ok(Kind::File));
    assert_eq!(classify(FileType::Directory), Ok(Kind::Folder));
}

#[test]
fn a_tree_with_no_regular_file_is_refused() {
    let empty = Scratch::new();
    assert!(matches!(refusal(&empty), Refusal::NoFiles));
    std::fs::create_dir(empty.path().join("only-a-folder")).expect("folder");
    assert!(matches!(refusal(&empty), Refusal::NoFiles));
}

#[test]
fn only_the_callers_own_git_is_left_out() {
    let tree = v1_tree();
    let git = tree.path().join(".git");
    std::fs::create_dir(&git).expect("git");
    std::fs::write(git.join("HEAD"), b"ref: refs/heads/main\n").expect("head");
    let own = FileId::of(&rustix::fs::stat(&git).expect("stat"));
    let digested = open(tree.path(), &Limits::default(), Some(own), NEVER)
        .expect("open")
        .digest_each(&mut |_| Ok(()), NEVER)
        .expect("digest");
    assert_eq!(digested.hex, V1);

    let other = Scratch::new();
    other.file("x", b"x", 0o644);
    let other_id = FileId::of(&rustix::fs::stat(other.path().join("x")).expect("stat"));
    let refused =
        open(tree.path(), &Limits::default(), Some(other_id), NEVER).expect_err("not ours");
    assert!(matches!(
        refused,
        Refusal::Special {
            kind: Special::Git,
            ..
        }
    ));
}

#[test]
fn every_budget_refuses() {
    let tree = Scratch::new();
    for n in 0..5 {
        tree.file(&format!("f{n}"), b"12345", 0o644);
    }
    let entries = Limits {
        max_entries: 4,
        ..Limits::default()
    };
    assert!(matches!(
        open(tree.path(), &entries, None, NEVER),
        Err(Refusal::Budget(Budget::Entries))
    ));
    let bytes = Limits {
        max_bytes: 24,
        ..Limits::default()
    };
    assert!(matches!(
        open(tree.path(), &bytes, None, NEVER),
        Err(Refusal::Budget(Budget::Bytes))
    ));
    let exact = Limits {
        max_entries: 5,
        max_bytes: 25,
    };
    assert!(open(tree.path(), &exact, None, NEVER).is_ok());

    let deep = Scratch::new();
    let mut rel = String::new();
    for _ in 0..MAX_DEPTH - 1 {
        rel.push_str("d/");
    }
    deep.file(&format!("{rel}f"), b"x", 0o644);
    assert!(
        digest(deep.path(), &Limits::default()).is_ok(),
        "64 components fit"
    );
    deep.file(&format!("{rel}d/f"), b"x", 0o644);
    assert!(matches!(refusal(&deep), Refusal::Budget(Budget::Depth)));
}

/// Runs `change` on `README.md` between its first `fstat` and its read.
fn changed_during_read(change: impl Fn(&Path) + 'static) -> Refusal {
    let tree = v1_tree();
    let target = tree.path().join("README.md");
    // The file was just written. On Linux a write is stamped from the coarse
    // clock, so a same-size rewrite in the same tick would leave every time
    // as it was (the module's "What the second fstat can't see"; wave kf100's
    // Linux leg). Dated a day after the epoch, any later write moves mtime.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .expect("open")
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400))
        .expect("date the file");
    DURING_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |path: &[u8]| {
            if path == b"README.md" {
                change(&target);
            }
        }));
    });
    let result = digest(tree.path(), &Limits::default());
    DURING_READ.with(|hook| *hook.borrow_mut() = None);
    result.expect_err("a change during the read")
}

#[test]
fn a_file_changed_during_its_read_is_refused() {
    let grown = changed_during_read(|p| {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(p)
            .expect("open");
        file.write_all(b"more").expect("append");
    });
    assert!(
        matches!(
            grown,
            Refusal::Changed {
                what: "it grew",
                ..
            }
        ),
        "{grown}"
    );

    let truncated = changed_during_read(|p| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .expect("open")
            .set_len(2)
            .expect("truncate");
    });
    assert!(
        matches!(
            truncated,
            Refusal::Changed {
                what: "it ended early",
                ..
            }
        ),
        "{truncated}"
    );

    // Same size, same inode: only the second fstat's times see it.
    let rewritten = changed_during_read(|p| {
        use std::io::{Seek as _, Write as _};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .expect("open");
        file.seek(std::io::SeekFrom::Start(0)).expect("seek");
        file.write_all(b"HELLO\n").expect("rewrite");
    });
    assert!(
        matches!(
            rewritten,
            Refusal::Changed {
                what: "it was written during the read",
                ..
            }
        ),
        "{rewritten}"
    );
}

#[test]
fn a_file_replaced_after_the_pre_pass_is_refused() {
    let tree = v1_tree();
    let opened = open(tree.path(), &Limits::default(), None, NEVER).expect("open");
    let readme = tree.path().join("README.md");
    std::fs::remove_file(&readme).expect("remove");
    std::os::unix::fs::symlink("src/a.rs", &readme).expect("link in its place");
    let refused = opened
        .digest_each(&mut |_| Ok(()), NEVER)
        .expect_err("replaced");
    assert!(matches!(refused, Refusal::Changed { .. }), "{refused}");
}

#[test]
fn a_visitor_error_stops_the_walk() {
    let tree = v1_tree();
    let mut visits = 0;
    let refused = open(tree.path(), &Limits::default(), None, NEVER)
        .expect("open")
        .digest_each(
            &mut |_| {
                visits += 1;
                Err(io::Error::other("the blob write failed"))
            },
            NEVER,
        )
        .expect_err("stopped");
    assert_eq!(visits, 1);
    assert!(matches!(refused, Refusal::Visit { path, .. } if path == b"README.md"));
}

// Cancelling (EXPORTCANCEL).

/// A check that says stop from its `n`th consultation on, counting them.
fn cancel_at(n: usize) -> (std::rc::Rc<std::cell::Cell<usize>>, impl Fn() -> bool) {
    let asked = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = std::rc::Rc::clone(&asked);
    (asked, move || {
        seen.set(seen.get() + 1);
        seen.get() >= n
    })
}

/// The pre-pass asks before it opens the root for listing: nothing listed,
/// nothing read.
#[test]
fn a_cancel_stops_the_pre_pass_before_its_first_listing() {
    let tree = v1_tree();
    let (asked, check) = cancel_at(1);
    let refused = open(tree.path(), &Limits::default(), None, &check).expect_err("cancelled");
    assert_eq!(asked.get(), 1);
    assert!(matches!(
        refused,
        Refusal::Cancelled {
            entries: 0,
            bytes: 0
        }
    ));
}

/// Review 1 F1: a listing too large for one directory read is asked about
/// between its steps, so a cancel flipped once the first batch is in stops
/// the listing there, before the next batch is read.
#[test]
fn a_cancel_stops_a_listing_between_its_batches() {
    const NAMES: u64 = 4000;
    let tree = Scratch::new();
    for n in 0..NAMES {
        // About 48 bytes a directory entry: far more than one batch.
        std::fs::write(tree.path().join(format!("{n:024}")), b"").expect("write");
    }
    // Ask 1 is before the root is opened for listing; from then on the
    // listing is asked before each step.
    let (asked, check) = cancel_at(100);
    let refused = open(tree.path(), &Limits::default(), None, &check).expect_err("cancelled");
    assert_eq!(asked.get(), 100, "asked once more, then stopped");
    let Refusal::Cancelled { entries, bytes } = refused else {
        panic!("{refused:?}");
    };
    // At most "." and ".." came before the names: the listing stopped near
    // its 98th step, not after draining all of them.
    assert!((96..=98).contains(&entries), "{entries} of {NAMES} listed");
    assert_eq!(bytes, 0);
}

/// The digest walk asks before each entry in digest order (README.md, bin,
/// bin/tool, src, src/a.rs), before each file's payload read and before its
/// EOF read, stops at once, and returns no digest: the files visited before
/// the stop are all a caller sees (N3).
#[test]
fn a_cancel_stops_the_digest_walk_between_entries() {
    let tree = v1_tree();
    // README.md: 1 entry, 2 payload, 3 EOF; bin: 4; bin/tool: 5, 6, 7;
    // src: 8.
    let (asked, check) = cancel_at(8);
    let mut seen = Vec::new();
    let refused = open(tree.path(), &Limits::default(), None, NEVER)
        .expect("open")
        .digest_each(
            &mut |file| {
                seen.push(file.path.to_vec());
                Ok(())
            },
            &check,
        )
        .expect_err("cancelled");
    assert_eq!(
        asked.get(),
        8,
        "asked before each entry and read, then stopped"
    );
    assert_eq!(seen, vec![b"README.md".to_vec(), b"bin/tool".to_vec()]);
    // Three entries reached, and README.md's 6 bytes and bin/tool's 5 read.
    assert!(
        matches!(
            refused,
            Refusal::Cancelled {
                entries: 3,
                bytes: 11
            }
        ),
        "{refused:?}"
    );
    // Its own refusal, never a budget's.
    assert_eq!(
        refused.to_string(),
        "the walk was cancelled after 3 entries and 11 bytes read"
    );
    // The last entry, cancelled before it is opened: still no digest.
    let (_, check) = cancel_at(9);
    let refused = open(tree.path(), &Limits::default(), None, NEVER)
        .expect("open")
        .digest_each(&mut |_| Ok(()), &check)
        .expect_err("cancelled");
    assert!(matches!(
        refused,
        Refusal::Cancelled {
            entries: 4,
            bytes: 11
        }
    ));
}

/// Review 1 F2: a cancel flipped after a file's first read stops the walk
/// before its next read (the EOF read), with that file's bytes counted.
#[test]
fn a_cancel_stops_a_file_between_its_reads() {
    let tree = Scratch::new();
    tree.file("f", b"0123456789", 0o644);
    // 1 before the entry, 2 before the payload read, 3 before the EOF read.
    let (asked, check) = cancel_at(3);
    let mut visits = 0;
    let refused = open(tree.path(), &Limits::default(), None, NEVER)
        .expect("open")
        .digest_each(
            &mut |_| {
                visits += 1;
                Ok(())
            },
            &check,
        )
        .expect_err("cancelled");
    assert_eq!(asked.get(), 3);
    assert_eq!(visits, 0, "the file was never handed on");
    assert!(
        matches!(
            refused,
            Refusal::Cancelled {
                entries: 0,
                bytes: 10
            }
        ),
        "{refused:?}"
    );
}

/// Review 1 F2: a check that says stop only once the last file is read and
/// visited still gets no digest, from either pass.
#[test]
fn a_walk_that_saw_its_check_say_stop_returns_no_digest() {
    let tree = v1_tree();
    let stop = std::cell::Cell::new(false);
    let check = || stop.get();
    let refused = open(tree.path(), &Limits::default(), None, NEVER)
        .expect("open")
        .digest_each(
            &mut |file| {
                if file.path == b"src/a.rs" {
                    stop.set(true);
                }
                Ok(())
            },
            &check,
        )
        .expect_err("cancelled after the last visit");
    assert!(
        matches!(
            refused,
            Refusal::Cancelled {
                entries: 5,
                bytes: 11
            }
        ),
        "{refused:?}"
    );
    // The pre-pass's last ask comes after its last statat.
    let (asked, counting) = cancel_at(usize::MAX);
    open(tree.path(), &Limits::default(), None, &counting).expect("open");
    let (_, last) = cancel_at(asked.get());
    let refused = open(tree.path(), &Limits::default(), None, &last).expect_err("cancelled");
    assert!(
        matches!(
            refused,
            Refusal::Cancelled {
                entries: 5,
                bytes: 0
            }
        ),
        "{refused:?}"
    );
}

/// A check that never cancels leaves both passes as they were: V1, and the
/// same digest `digest` gives (R3).
#[test]
fn a_check_that_never_cancels_changes_nothing() {
    let tree = v1_tree();
    let (asked, check) = cancel_at(usize::MAX);
    let digested = open(tree.path(), &Limits::default(), None, &check)
        .expect("open")
        .digest_each(&mut |_| Ok(()), &check)
        .expect("digest");
    assert_eq!(digested, digest(tree.path(), &Limits::default()).unwrap());
    assert_eq!(digested.hex, V1);
    // At least once per entry in each pass.
    assert!(asked.get() >= 10, "{}", asked.get());
}

/// A walk cancelled at its deepest point, in either pass, closes every
/// descriptor it opened before it returns (R2): in the pre-pass while it
/// lists d8 (the root, eight folders and the listing's own descriptor),
/// in the walk while it reads f (the root, eight folders and f).
#[test]
fn a_cancelled_walk_holds_no_descriptor() {
    use std::os::unix::fs::MetadataExt as _;
    let tree = Scratch::new();
    // By inode alone: macOS's /dev/fd reports its own device for a folder.
    let id = |p: &Path| std::fs::metadata(p).unwrap().ino();
    let mut chain = vec![id(tree.path())];
    let mut deep = tree.path().to_path_buf();
    for _ in 0..8 {
        deep.push("d");
        std::fs::create_dir(&deep).unwrap();
        chain.push(id(&deep));
    }
    let file = tree.file("d/d/d/d/d/d/d/d/f", b"\n", 0o644);
    chain.push(id(&file));
    let held = || {
        (0..4096)
            .filter_map(|n| std::fs::metadata(format!("/dev/fd/{n}")).ok())
            .filter(|m| chain.contains(&m.ino()))
            .count()
    };
    for pass in ["pre-pass", "walk"] {
        let most = std::cell::Cell::new(0usize);
        let check = || {
            let now = held();
            most.set(most.get().max(now));
            now >= 10
        };
        let refused = if pass == "pre-pass" {
            open(tree.path(), &Limits::default(), None, &check).expect_err("cancelled")
        } else {
            open(tree.path(), &Limits::default(), None, NEVER)
                .expect("open")
                .digest_each(&mut |_| Ok(()), &check)
                .expect_err("cancelled")
        };
        assert!(
            matches!(refused, Refusal::Cancelled { .. }),
            "{pass}: {refused:?}"
        );
        assert_eq!(most.get(), 10, "{pass}: cancelled at its deepest point");
        assert_eq!(held(), 0, "{pass}: a descriptor stayed open");
    }
}

// The receipt.

fn receipt_json(head: &str, digest: &str) -> String {
    format!("{{\"schema\":\"{SCHEMA}\",\"head\":\"{head}\",\"tree_digest\":\"{digest}\"}}\n")
}

#[test]
fn to_json_writes_the_exact_bytes_and_round_trips() {
    let receipt = Receipt::new(HEAD, V1).expect("receipt");
    let json = receipt.to_json();
    assert_eq!(
        json,
        "{\"schema\":\"mdkg.export.receipt.v1\",\"head\":\"0123456789abcdef0123456789abcdef01234567\",\"tree_digest\":\"a0de15d1f14c0963154ba9c7a7884fe605499c69497fb50e2cd601c15048fcba\"}\n"
    );
    let parsed = Receipt::parse(json.as_bytes()).expect("parse");
    assert_eq!(parsed, receipt);
    assert_eq!(parsed.to_json(), json);
    let sha256_head = "ab".repeat(32);
    assert_eq!(
        Receipt::new(&sha256_head, V1)
            .expect("64-digit head")
            .head(),
        sha256_head
    );
}

#[test]
fn another_schema_is_unsupported_even_with_keys_v1_lacks() {
    let v2 = format!(
        "{{\"schema\":\"mdkg.export.receipt.v2\",\"head\":\"{HEAD}\",\"tree_digest\":\"{V1}\",\"files\":3}}"
    );
    assert_eq!(
        Receipt::parse(v2.as_bytes()),
        Err(ReceiptError::Unsupported("mdkg.export.receipt.v2".into()))
    );
}

#[test]
fn malformed_receipts_are_invalid() {
    let good = receipt_json(HEAD, V1);
    let upper = receipt_json(&HEAD.to_uppercase(), V1);
    let long_head = receipt_json(&format!("{HEAD}0"), V1);
    let short_digest = receipt_json(HEAD, &V1[..63]);
    let with_bom = format!("\u{feff}{good}");
    let trailing = format!("{}x", good.trim_end());
    let two = format!("{}{}", good.trim_end(), good);
    let duplicate_head = format!(
        "{{\"schema\":\"{SCHEMA}\",\"head\":\"{HEAD}\",\"head\":\"{HEAD}\",\"tree_digest\":\"{V1}\"}}"
    );
    let duplicate_schema = format!(
        "{{\"schema\":\"{SCHEMA}\",\"schema\":\"{SCHEMA}\",\"head\":\"{HEAD}\",\"tree_digest\":\"{V1}\"}}"
    );
    let unknown = format!(
        "{{\"schema\":\"{SCHEMA}\",\"head\":\"{HEAD}\",\"tree_digest\":\"{V1}\",\"files\":3}}"
    );
    let missing = format!("{{\"schema\":\"{SCHEMA}\",\"head\":\"{HEAD}\"}}");
    let schema_number = format!("{{\"schema\":1,\"head\":\"{HEAD}\",\"tree_digest\":\"{V1}\"}}");
    let oversized = format!("{}{}", " ".repeat(MAX_RECEIPT_BYTES), good);
    for (case, text) in [
        ("uppercase hex", upper.as_str()),
        ("a 41-digit head", long_head.as_str()),
        ("a 63-digit digest", short_digest.as_str()),
        ("a byte-order mark", with_bom.as_str()),
        ("a trailing byte", trailing.as_str()),
        ("two values", two.as_str()),
        ("a repeated head", duplicate_head.as_str()),
        ("a repeated schema", duplicate_schema.as_str()),
        ("an unknown key", unknown.as_str()),
        ("a missing key", missing.as_str()),
        ("a schema that isn't a string", schema_number.as_str()),
        ("over 4 KiB", oversized.as_str()),
        ("not JSON", "schema=v1"),
        ("empty", ""),
    ] {
        assert!(
            matches!(
                Receipt::parse(text.as_bytes()),
                Err(ReceiptError::Invalid(_))
            ),
            "{case}"
        );
    }
}

#[test]
fn json_whitespace_is_allowed() {
    let spaced = format!(
        " {{ \"tree_digest\" : \"{V1}\" ,\n\t\"head\": \"{HEAD}\", \"schema\": \"{SCHEMA}\" }} \r\n\n"
    );
    assert_eq!(
        Receipt::parse(spaced.as_bytes()),
        Ok(Receipt::new(HEAD, V1).expect("receipt"))
    );
}

// The limits.

fn profile(text: &str) -> Map<String, Value> {
    match serde_json::from_str(text).expect("json") {
        Value::Object(map) => map,
        _ => unreachable!("an object"),
    }
}

#[test]
fn the_profile_raises_the_limits_both_sides_use() {
    let raised = Limits::from_profile(&profile(
        r#"{"ci_env_max_entries": 400000, "ci_env_max_bytes": 8589934592, "build_jobs": 4}"#,
    ))
    .expect("limits");
    assert_eq!(
        raised,
        Limits {
            max_entries: 400_000,
            max_bytes: 8 * 1024 * 1024 * 1024,
        }
    );
    assert_eq!(
        Limits::from_profile(&profile(r#"{"ci_env_max_entries": null}"#)),
        Ok(Limits::default())
    );
    assert_eq!(Limits::default().max_entries, 200_000);
    assert_eq!(Limits::default().max_bytes, 2 * 1024 * 1024 * 1024);
    for bad in [
        r#"{"ci_env_max_entries": 0}"#,
        r#"{"ci_env_max_entries": -1}"#,
        r#"{"ci_env_max_bytes": "2G"}"#,
        r#"{"ci_env_max_bytes": 1.5}"#,
    ] {
        let error = Limits::from_profile(&profile(bad)).expect_err(bad);
        assert!(error.starts_with("profile ci_env_max_"), "{error}");
    }

    // A raised limit admits a tree the default refuses.
    let tree = Scratch::new();
    for n in 0..3 {
        tree.file(&format!("f{n}"), b"x", 0o644);
    }
    let low = Limits::from_profile(&profile(r#"{"ci_env_max_entries": 2}"#)).expect("low");
    assert!(matches!(
        open(tree.path(), &low, None, NEVER),
        Err(Refusal::Budget(Budget::Entries))
    ));
    let high = Limits::from_profile(&profile(r#"{"ci_env_max_entries": 3}"#)).expect("high");
    assert!(open(tree.path(), &high, None, NEVER).is_ok());
}

// Review 1's findings (V1 at c5a60e0a0).

/// F1: the caller's own `.git` takes no entry from the budget, so a tree
/// exactly at its limit passes with or without it.
#[test]
fn the_callers_own_git_takes_no_entry_from_the_budget() {
    // Every entry in the root's one listing, so the count reaches its limit
    // while that listing, .git included, is read.
    let tree = Scratch::new();
    for name in ["a", "b", "c"] {
        tree.file(name, name.as_bytes(), 0o644);
    }
    let exact = Limits {
        max_entries: 3,
        ..Limits::default()
    };
    let plain = digest(tree.path(), &exact).expect("exactly at the limit");
    let git = tree.path().join(".git");
    std::fs::create_dir(&git).expect("git");
    let own = FileId::of(&rustix::fs::stat(&git).expect("stat"));
    let digested = open(tree.path(), &exact, Some(own), NEVER)
        .expect("the own .git is left out before counting")
        .digest_each(&mut |_| Ok(()), NEVER)
        .expect("digest");
    assert_eq!(digested, plain);
}

#[test]
fn a_dot_export_root_explains_the_refusal() {
    for component in [".", ".."] {
        let refused = digest(Path::new(component), &Limits::default()).expect_err(component);
        assert_eq!(
            refused.to_string(),
            format!(
                "the export root path ends in '{component}'. Pass the export directory by name"
            )
        );
        assert!(
            matches!(&refused, Refusal::Special { path, .. } if path.is_empty()),
            "expected an empty root path for {component}: {refused:?}"
        );
    }
}

/// F3: a trailing slash (or a final `.`) never lets the root's last
/// component be followed as a link.
#[test]
fn a_linked_root_is_refused_however_its_path_ends() {
    let top = Scratch::new();
    top.file("real/README.md", b"hello\n", 0o644);
    top.file("real/bin/tool", b"tool\n", 0o755);
    top.file("real/src/a.rs", b"", 0o644);
    std::os::unix::fs::symlink("real", top.path().join("link")).expect("link");
    let shown = top.path().display().to_string();
    for (given, expected) in [
        ("link", Special::NotAFolder),
        ("link/", Special::NotAFolder),
        ("link//", Special::NotAFolder),
        ("link/.", Special::RootDot { parent: false }),
        ("real/.", Special::RootDot { parent: false }),
        ("real/..", Special::RootDot { parent: true }),
    ] {
        let refused =
            digest(Path::new(&format!("{shown}/{given}")), &Limits::default()).expect_err(given);
        assert!(
            matches!(
                &refused,
                Refusal::Special { path, kind } if path.is_empty() && *kind == expected
            ),
            "{given}: {refused}"
        );
    }
    for given in ["real", "real/", "real//"] {
        let digested =
            digest(Path::new(&format!("{shown}/{given}")), &Limits::default()).expect(given);
        assert_eq!(digested.hex, V1, "{given}");
    }
}

/// F2: only a JSON object, valid UTF-8 throughout, can name an
/// unsupported schema.
#[test]
fn only_a_well_formed_object_is_unsupported() {
    let array_v2 = b"[\"mdkg.export.receipt.v2\"]".to_vec();
    let array_v1 = format!("[\"{SCHEMA}\",\"{HEAD}\",\"{V1}\"]").into_bytes();
    let mut bad_utf8_v2 = b"{\"schema\":\"mdkg.export.receipt.v2\",\"note\":\"".to_vec();
    bad_utf8_v2.extend_from_slice(b"\xff\xfe\"}");
    let mut bad_utf8_v1 =
        format!("{{\"schema\":\"{SCHEMA}\",\"head\":\"{HEAD}\",\"tree_digest\":\"{V1}\",\"x\":\"")
            .into_bytes();
    bad_utf8_v1.extend_from_slice(b"\xff\"}");
    for (case, bytes) in [
        ("a one-element array naming v2", array_v2),
        ("an array of v1's values", array_v1),
        ("v2 with invalid UTF-8 in an ignored key", bad_utf8_v2),
        ("v1 with invalid UTF-8", bad_utf8_v1),
    ] {
        assert!(
            matches!(Receipt::parse(&bytes), Err(ReceiptError::Invalid(_))),
            "{case}: {:?}",
            Receipt::parse(&bytes)
        );
    }
}
