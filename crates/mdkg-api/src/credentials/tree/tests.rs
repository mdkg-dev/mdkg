//! The tree read on fixture folders (no git): every corpus case routed to
//! `listed` or `tree`, through the seams for the swaps and short reads;
//! the descriptors a read holds at depth; and no process started.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Input, Limits, Root, Scanned, scan, seams};
use crate::credentials::exceptions;

const CORPUS: &str = include_str!("../../../tests/fixtures/credentials/gate-corpus.json");

/// A folder no other fixture shares.
fn fixture_base(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir().join(format!(
        "credtree-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base.canonicalize().unwrap()
}

/// A corpus text's bytes: its fragments, joined. A fragment is text,
/// `{"fill": c, "n": k}` or `{"hex": "ff fe"}`.
fn joined(parts: &serde_json::Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    for part in parts.as_array().expect("fragments") {
        if let Some(text) = part.as_str() {
            bytes.extend_from_slice(text.as_bytes());
        } else if let Some(hex) = part["hex"].as_str() {
            bytes.extend(
                hex.split_whitespace()
                    .map(|b| u8::from_str_radix(b, 16).expect("a hex byte")),
            );
        } else {
            let fill = part["fill"].as_str().expect("a fill");
            let n = usize::try_from(part["n"].as_u64().expect("a fill count")).unwrap();
            bytes.extend(fill.repeat(n).into_bytes());
        }
    }
    bytes
}

/// A case's `exceptions` as the list's TOML, each row permanent.
fn corpus_list(rows: &serde_json::Value) -> String {
    let mut text = String::new();
    for row in rows.as_array().into_iter().flatten() {
        text += &format!("[[exception]]\npath = {}\n", row["path"]);
        if let Some(parts) = row.get("value") {
            text += &format!("value = {parts}\n");
        }
        text += "permanent = \"a corpus case\"\n\n";
    }
    text
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn write_all(top: &Path, files: &serde_json::Value) {
    for (path, text) in files.as_object().into_iter().flatten() {
        write(&top.join(path), &joined(text));
    }
}

fn mkfifo(path: &Path) {
    // rustix has no mkfifo on macOS, and the workspace forbids unsafe code.
    let made = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo {}", path.display());
}

/// Puts a link, a FIFO or a folder at `path`, removing what was there.
fn put(path: &Path, what: &serde_json::Value) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    match (what.as_str(), what.get("link")) {
        (_, Some(target)) => {
            let target = String::from_utf8(joined(target)).expect("a UTF-8 link");
            std::os::unix::fs::symlink(target, path).unwrap();
        }
        (Some("folder"), _) => std::fs::create_dir(path).unwrap(),
        (Some("fifo"), _) => mkfifo(path),
        _ => panic!("unknown replacement {what}"),
    }
}

fn id_of(path: &Path) -> (u64, u64) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    (meta.dev(), meta.ino())
}

/// Clears every seam when a case ends, however it ends.
struct Seams;

impl Drop for Seams {
    fn drop(&mut self) {
        seams::AFTER_ROOT.with(|h| h.borrow_mut().take());
        seams::BEFORE_LEAF.with(|h| h.borrow_mut().take());
        seams::LEAF_OPENED.with(|h| h.borrow_mut().take());
        seams::SHORT_READS.with(|s| s.set(None));
    }
}

/// One corpus case read in `mode` (`listed` or `tree`): its answer.
fn run_case(case: &serde_json::Value, mode: &str) -> Result<Scanned, super::Refused> {
    let base = fixture_base("corpus");
    let root = base.join("p/root");
    std::fs::create_dir_all(&root).unwrap();
    if case.get("exceptions").is_some() {
        write(
            &root.join(exceptions::FILE),
            corpus_list(&case["exceptions"]).as_bytes(),
        );
    }
    if let Some(list) = case.get("list") {
        write(&root.join(exceptions::FILE), &joined(list));
    }
    write_all(&root, &case["files"]);
    write_all(&base.join("p/outside"), &case["outside"]);
    for (path, what) in case["replace"].as_object().into_iter().flatten() {
        put(&root.join(path), what);
    }
    let mut limits = Limits::DEFAULT;
    let set = &case["limits"];
    if let Some(n) = set["file"].as_u64() {
        limits.file_bytes = n;
    }
    if let Some(n) = set["total"].as_u64() {
        limits.total_bytes = n;
    }
    if let Some(n) = set["depth"].as_u64() {
        limits.depth = usize::try_from(n).unwrap();
    }
    let _seams = Seams;
    if let Some(most) = case["short_reads"].as_u64() {
        seams::SHORT_READS.with(|s| s.set(Some(most)));
    }
    let mut id = id_of(&root);
    let swap = &case["swap"];
    match swap["root"].as_str() {
        Some("parent") => {
            let (base, files) = (base.clone(), swap["files"].clone());
            seams::AFTER_ROOT.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |_| {
                    std::fs::rename(base.join("p"), base.join("p-old")).unwrap();
                    std::fs::create_dir_all(base.join("p/root")).unwrap();
                    write_all(&base.join("p/root"), &files);
                }));
            });
        }
        Some("id") => id = id_of(&base),
        Some(other) => panic!("unknown root swap {other}"),
        None => {}
    }
    if let Some(leaf) = swap["leaf"].as_str() {
        let (leaf, target) = (leaf.to_owned(), root.join(leaf));
        let staged = base.join("staged");
        match swap["to"].as_str() {
            Some("file") => write(&staged, b"swapped\n"),
            Some("fifo") => mkfifo(&staged),
            other => panic!("unknown leaf swap {other:?}"),
        }
        seams::BEFORE_LEAF.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |rel| {
                if rel == leaf && staged.exists() {
                    std::fs::rename(&staged, &target).unwrap();
                }
            }));
        });
    }
    let listed: Vec<String> = case["listed"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| p.as_str().expect("a listed path").to_owned())
        .collect();
    let input = match mode {
        "listed" => {
            assert!(
                case.get("listed").is_some(),
                "a listed case lists its paths"
            );
            Input::Listed(&listed)
        }
        _ => Input::Tree,
    };
    let answer = scan(Root { folder: &root, id }, input, &limits);
    let _ = std::fs::remove_dir_all(&base);
    answer
}

/// Every corpus case routed to `mode`, with its recorded answer: the
/// problems (stale exceptions as `stale exception N`), the bytes read
/// when the case records them, or a refusal holding its recorded text.
fn corpus_holds(mode: &str) -> usize {
    let corpus: serde_json::Value = serde_json::from_str(CORPUS).expect("corpus JSON");
    assert_eq!(corpus["version"], 1);
    let stale = format!(
        "{}: a stale exception, which excuses nothing: ",
        exceptions::FILE
    );
    let mut ran = 0;
    let mut wrong = Vec::new();
    for case in corpus["cases"].as_array().expect("cases") {
        let routed = case.get("runs").and_then(serde_json::Value::as_array);
        if !routed.is_some_and(|runs| runs.iter().any(|r| r == mode)) {
            continue;
        }
        ran += 1;
        let name = case["name"].as_str().expect("a name");
        let expect = &case["expect"];
        match (run_case(case, mode), expect["refused"].as_str()) {
            (Err(err), Some(want)) => {
                if !err.0.contains(want) {
                    wrong.push(format!("{name}: refused: {err}"));
                }
            }
            (Ok(scanned), None) => {
                let mut problems: Vec<String> = scanned
                    .problems
                    .into_iter()
                    .map(|p| match p.strip_prefix(&stale) {
                        Some(row) => format!("stale {row}"),
                        None => p,
                    })
                    .collect();
                problems.sort();
                let want: Vec<&str> = expect["problems"]
                    .as_array()
                    .expect("problems")
                    .iter()
                    .map(|p| p.as_str().expect("a problem"))
                    .collect();
                if problems != want {
                    wrong.push(format!("{name}: {problems:?}"));
                }
                let bytes = expect["bytes"].as_u64();
                if bytes.is_some_and(|bytes| scanned.bytes != bytes) {
                    wrong.push(format!("{name}: {} bytes read", scanned.bytes));
                }
            }
            (got, _) => wrong.push(format!("{name}: {got:?}")),
        }
    }
    assert!(
        wrong.is_empty(),
        "{mode} cases that don't hold:\n{}",
        wrong.join("\n")
    );
    ran
}

/// R1-R3 in listed mode: the corpus's listed cases (the probe boundary,
/// the caps and the total, depth, the swaps through the seams, the list's
/// own refusals).
#[test]
fn the_recorded_corpus_holds_on_listed_reads() {
    let ran = corpus_holds("listed");
    assert!(ran >= 28, "{ran} listed cases ran");
}

/// R1-R4 in tree mode: the same, plus the whole-tree cases (a file a
/// `.gitignore` names and one under `.git/` read, a FIFO refused, a
/// folder replaced by a link read as a leaf link).
#[test]
fn the_recorded_corpus_holds_on_tree_reads() {
    let ran = corpus_holds("tree");
    assert!(ran >= 35, "{ran} tree cases ran");
}

/// How many of this process's open descriptors name one of `fixture`'s
/// files or folders (their inodes), through `/dev/fd`. Other tests'
/// threads never open this test's fixture, so the count is this read's
/// own however the tests are run. By inode alone: a stat through Darwin's
/// `/dev/fd` gives the file's inode but the fd filesystem's device.
fn descriptors_on(fixture: &[u64]) -> usize {
    std::fs::read_dir("/dev/fd")
        .unwrap()
        .filter_map(|entry| std::fs::metadata(entry.ok()?.path()).ok())
        .filter(|meta| fixture.contains(&meta.ino()))
        .count()
}

/// xcheck.md §4.1: with a leaf exactly at the depth, a read holds the
/// root, `depth` folders and the leaf, depth + 2 in all, in both modes,
/// and none once it ends. Only descriptors on the fixture's own files and
/// folders are counted, so it needs no process of its own.
#[test]
fn a_read_holds_at_most_depth_plus_two_descriptors() {
    let base = fixture_base("descriptors");
    let root = base.join("root");
    write(&root.join("a/b/f.txt"), b"plain\n");
    let fixture: Vec<u64> = ["", "a", "a/b", "a/b/f.txt"]
        .iter()
        .map(|rel| id_of(&root.join(rel)).1)
        .collect();
    let limits = Limits {
        depth: 2,
        ..Limits::DEFAULT
    };
    let listed = ["a/b/f.txt".to_owned()];
    for input in [Input::Listed(&listed), Input::Tree] {
        let _seams = Seams;
        let peak = std::rc::Rc::new(std::cell::Cell::new(None));
        let (seen, ids) = (peak.clone(), fixture.clone());
        seams::LEAF_OPENED.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |_| seen.set(Some(descriptors_on(&ids)))));
        });
        assert_eq!(descriptors_on(&fixture), 0, "{input:?}: none before");
        let scanned = scan(
            Root {
                folder: &root,
                id: id_of(&root),
            },
            input,
            &limits,
        )
        .unwrap();
        assert_eq!(scanned.files, 1, "{input:?}");
        assert_eq!(peak.get(), Some(limits.depth + 2), "{input:?}");
        assert_eq!(descriptors_on(&fixture), 0, "{input:?}: all closed");
    }
    std::fs::remove_dir_all(&base).unwrap();
}

/// R6: neither input starts a process: both read with mdkg-git's child
/// launcher refused, and no git command starts.
#[test]
fn neither_input_starts_a_process() {
    let base = fixture_base("spawnless");
    let root = base.join("root");
    write(&root.join("src/a.rs"), b"fn main() {}\n");
    write(&root.join(exceptions::FILE), b"");
    std::os::unix::fs::symlink("a.rs", root.join("src/link")).unwrap();
    let listed = ["src/a.rs".to_owned(), "src/link".to_owned()];
    let runs = mdkg_git::git_runs();
    for input in [Input::Listed(&listed), Input::Tree] {
        let read = mdkg_git::children::without_spawn(|| {
            scan(
                Root {
                    folder: &root,
                    id: id_of(&root),
                },
                input,
                &Limits::DEFAULT,
            )
        });
        let scanned = read.expect("no process asked for").expect("a clean tree");
        assert!(scanned.problems.is_empty(), "{input:?}");
    }
    assert_eq!(mdkg_git::git_runs(), runs);
    std::fs::remove_dir_all(&base).unwrap();
}

/// F3: with a total of `u64::MAX` already all charged, one byte more
/// refuses rather than saturating into a pass; up to the total passes.
#[test]
fn the_byte_counter_refuses_past_u64_max() {
    let limits = Limits {
        total_bytes: u64::MAX,
        ..Limits::DEFAULT
    };
    let mut reader = super::Reader {
        limits: &limits,
        charged: u64::MAX - 1,
        read: std::collections::HashSet::new(),
        problems: Vec::new(),
    };
    assert!(reader.charge(1, "f").is_ok());
    assert_eq!(reader.charged, u64::MAX);
    let refused = reader.charge(1, "f").expect_err("past u64::MAX");
    assert!(
        refused
            .0
            .contains("the total budget of 18446744073709551615 bytes ran out"),
        "{refused}"
    );
    assert_eq!(reader.charged, u64::MAX);
}
