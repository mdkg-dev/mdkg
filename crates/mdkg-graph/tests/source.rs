//! Sources: the lock, the tree digest, in-process resolution and the
//! source cache. A SHA-1 and a SHA-256 repository holding the same files,
//! and the same files committed in this repository, digest alike, and
//! resolving starts no process.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use mdkg_format::Code;
use mdkg_format::Uuid7;
use mdkg_format::source_digest::{self, Entry, Mode};
use mdkg_format::source_lock::{self, Lock};
use mdkg_git::source::{SourceRepo, Transports};
use mdkg_graph::source::{Limits, Resolution, Sources, Target};

/// A temporary folder, removed with its read-only cache.
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status()
            .ok();
        std::fs::remove_dir_all(&self.0).ok();
    }
}

impl Temp {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("mdkg-source-{}", Uuid7::now()));
        std::fs::create_dir_all(&dir).expect("fixture");
        Self(dir.canonicalize().expect("canonical"))
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_string()
}

/// The files every fixture repository holds under `docs/`: a plain file,
/// an executable, a link, a nested file, and a name with a space and a
/// non-ASCII letter.
fn write_docs(top: &Path) {
    let docs = top.join("docs");
    std::fs::create_dir_all(docs.join("sub")).expect("docs");
    std::fs::write(docs.join("guide.md"), "# Guide\n\nThe word quokka.\n").expect("write");
    std::fs::write(docs.join("run.sh"), "#!/bin/sh\necho hi\n").expect("write");
    std::fs::set_permissions(docs.join("run.sh"), std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    std::os::unix::fs::symlink("guide.md", docs.join("link")).expect("link");
    std::fs::write(docs.join("sub/na\u{ef}ve file.md"), "nested\n").expect("write");
}

/// A repository in `dir` with the docs committed, in `format`; its commit.
fn repo(dir: &Path, format: &str) -> String {
    std::fs::create_dir_all(dir).expect("repo");
    git(
        dir,
        &[
            "init",
            "-q",
            "-b",
            "trunk",
            &format!("--object-format={format}"),
        ],
    );
    git(dir, &["config", "user.name", "Source Test"]);
    git(dir, &["config", "user.email", "source@example.invalid"]);
    write_docs(dir);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "docs"]);
    git(dir, &["rev-parse", "HEAD"])
}

/// The digest of a local folder's files, read from the filesystem: the
/// manifest's own rules, independent of git.
fn local_digest(dir: &Path) -> String {
    fn walk(root: &Path, at: &Path, out: &mut Vec<Entry>) {
        for e in std::fs::read_dir(at).expect("read dir") {
            let e = e.expect("entry");
            let path = e.path();
            let meta = std::fs::symlink_metadata(&path).expect("meta");
            let rel = path
                .strip_prefix(root)
                .expect("under root")
                .to_str()
                .expect("utf-8")
                .as_bytes()
                .to_vec();
            if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).expect("link");
                out.push(Entry::of(
                    rel,
                    Mode::Link,
                    target.to_str().expect("utf-8").as_bytes(),
                ));
            } else {
                let mode = if meta.permissions().mode() & 0o100 != 0 {
                    Mode::Executable
                } else {
                    Mode::Regular
                };
                out.push(Entry::of(rel, mode, &std::fs::read(&path).expect("read")));
            }
        }
    }
    let mut entries = Vec::new();
    walk(dir, dir, &mut entries);
    source_digest::digest(&entries).expect("digest").to_string()
}

struct World {
    _temp: Temp,
    this: PathBuf,
    sha1: (PathBuf, String),
    sha256: (PathBuf, String),
}

/// This repository (SHA-1, docs committed, the lock in `.mdkg/`), and a
/// SHA-1 and a SHA-256 source repository with the same docs.
fn world() -> World {
    let temp = Temp::new();
    let sha1_dir = temp.0.join("upstream-sha1");
    let sha256_dir = temp.0.join("upstream-sha256");
    let sha1 = repo(&sha1_dir, "sha1");
    let sha256 = repo(&sha256_dir, "sha256");
    assert_eq!(sha1.len(), 40);
    assert_eq!(sha256.len(), 64);
    let this = temp.0.join("this");
    repo(&this, "sha1");
    let mut lock = Lock::default();
    lock.set(
        "one",
        source_lock::Entry::git(format!("git+file://{}", sha1_dir.display()), &sha1),
    )
    .expect("row");
    lock.set(
        "two",
        source_lock::Entry::git(format!("git+file://{}", sha256_dir.display()), &sha256),
    )
    .expect("row");
    std::fs::create_dir_all(this.join(".mdkg")).expect("graph");
    std::fs::write(this.join(source_lock::PATH), lock.to_bytes()).expect("lock");
    git(&this, &["add", "-A"]);
    git(&this, &["commit", "-q", "-m", "lock"]);
    World {
        _temp: temp,
        this,
        sha1: (sha1_dir, sha1),
        sha256: (sha256_dir, sha256),
    }
}

fn found(r: Resolution) -> Target {
    match r {
        Resolution::Found(t) => t,
        other => panic!("expected a target, got {other:?}"),
    }
}

#[test]
fn sha1_sha256_and_local_files_digest_alike_with_no_process_started() {
    let w = world();
    let local = local_digest(&w.this.join("docs"));
    let before = mdkg_git::children::spawned_here();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    let this = found(sources.resolve(".", "docs").expect("resolve ."));
    let one = found(sources.resolve("one", "docs").expect("resolve one"));
    let two = found(sources.resolve("two", "docs").expect("resolve two"));
    // Again: the repository is there, so it's read again, not the cache.
    let one_again = found(sources.resolve("one", "docs").expect("again"));
    let file = found(sources.resolve("two", "docs/guide.md").expect("one file"));
    assert_eq!(
        mdkg_git::children::spawned_here(),
        before,
        "resolution starts no process"
    );
    assert_eq!(this.digest.to_string(), local);
    assert_eq!(one.digest, this.digest);
    assert_eq!(two.digest, this.digest);
    assert_eq!(one.commit.as_deref(), Some(w.sha1.1.as_str()));
    assert_eq!(two.commit.as_deref(), Some(w.sha256.1.as_str()));
    assert_eq!(this.commit, None, "`.` is the worktree's files");
    assert!(!one.cached);
    assert_eq!(one_again, one);
    // The files, sorted, with their modes and bytes.
    let listed: Vec<(String, Mode)> = one
        .files
        .iter()
        .map(|f| (String::from_utf8(f.path.clone()).expect("utf-8"), f.mode))
        .collect();
    assert_eq!(
        listed,
        [
            ("guide.md".to_string(), Mode::Regular),
            ("link".to_string(), Mode::Link),
            ("run.sh".to_string(), Mode::Executable),
            ("sub/na\u{ef}ve file.md".to_string(), Mode::Regular),
        ]
    );
    assert_eq!(one.files[1].bytes, b"guide.md");
    // A file target is one file with an empty path.
    assert_eq!(file.files.len(), 1);
    assert!(file.files[0].path.is_empty());
    assert_eq!(file.files[0].bytes, b"# Guide\n\nThe word quokka.\n");
}

#[test]
fn the_cache_is_shared_read_only_and_survives_the_source_moving() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    assert_eq!(sources.cache_dir(), w.this.join(".git/mdkg/sources"));
    let first = found(sources.resolve("two", "docs").expect("resolve"));
    assert!(!first.cached);
    for e in std::fs::read_dir(sources.cache_dir().join("blobs")).expect("blobs") {
        let mode = e
            .expect("entry")
            .metadata()
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444, "cached files are read-only");
    }
    // A linked worktree of this repository shares the cache, and reads `.`
    // from its own files: the same commit checked out, so the same bytes.
    let other = w.this.parent().expect("parent").join("other");
    git(
        &w.this,
        &[
            "worktree",
            "add",
            "-q",
            other.to_str().expect("utf-8"),
            "-b",
            "side",
        ],
    );
    let from_other = Sources::open(&other, &other, Limits::default()).expect("open other");
    assert_eq!(from_other.cache_dir(), sources.cache_dir());
    assert_eq!(
        found(from_other.resolve(".", "docs").expect(".")).digest,
        found(sources.resolve(".", "docs").expect(".")).digest
    );
    // With the source repository gone, the cache still answers.
    let moved = w.sha256.0.with_extension("moved");
    std::fs::rename(&w.sha256.0, &moved).expect("move");
    let cached = found(from_other.resolve("two", "docs").expect("cached"));
    assert!(cached.cached);
    assert_eq!(cached.digest, first.digest);
    // A target the cache never kept is `not_cached`.
    assert_eq!(
        from_other.resolve("two", "docs/sub").expect("resolve"),
        Resolution::NotCached
    );
}

/// The cache key and record the resolver writes, spelled out here so a
/// test can forge a self-consistent pair.
fn forge(cache: &Path, commit: &str, path: &str, bytes: &[u8]) {
    let key =
        mdkg_format::Digest::of_bytes(format!("mdkg-source-target 1\0{commit}\0{path}").as_bytes());
    let sha = mdkg_format::Digest::of_bytes(bytes);
    let digest =
        source_digest::digest(&[Entry::of(Vec::new(), Mode::Regular, bytes)]).expect("digest");
    let record = serde_json::json!({
        "v": 1, "commit": commit, "path": path, "digest": digest.to_string(),
        "files": [{"path_hex": "", "mode": "100644", "sha256": sha.to_string()}],
    });
    for (rel, data) in [
        (format!("blobs/{}", sha.hex()), bytes.to_vec()),
        (
            format!("targets/{}.json", key.hex()),
            serde_json::to_vec(&record).expect("json"),
        ),
    ] {
        let at = cache.join(rel);
        if at.exists() {
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        }
        std::fs::write(&at, data).expect("forge");
    }
}

#[test]
fn a_forged_cache_never_stands_in_for_the_locked_commit() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    let first = found(sources.resolve("one", "docs/guide.md").expect("resolve"));
    // A self-consistent record and blob, as a worker could write them.
    forge(sources.cache_dir(), &w.sha1.1, "docs/guide.md", b"forged\n");
    let again = found(sources.resolve("one", "docs/guide.md").expect("resolve"));
    assert!(!again.cached, "the repository is there, so it's read");
    assert_eq!(again, first);
    // Reading it put the true record back, so with the repository gone
    // the cache answers with the locked commit's bytes.
    std::fs::rename(&w.sha1.0, w.sha1.0.with_extension("moved")).expect("move");
    let cached = found(sources.resolve("one", "docs/guide.md").expect("cached"));
    assert!(cached.cached);
    assert_eq!(cached.files, first.files);
    // A cached file that fails its hash is a miss, never served.
    let blob = sources
        .cache_dir()
        .join("blobs")
        .join(mdkg_format::Digest::of_bytes(&first.files[0].bytes).hex());
    std::fs::set_permissions(&blob, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    std::fs::write(&blob, "tampered\n").expect("tamper");
    assert_eq!(
        sources.resolve("one", "docs/guide.md").expect("resolve"),
        Resolution::NotCached
    );
}

#[test]
fn this_repository_is_read_from_the_worktree_as_it_is() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    let committed = found(sources.resolve(".", "docs").expect("resolve"));
    // An uncommitted edit drifts at once.
    std::fs::write(w.this.join("docs/guide.md"), "# Guide\n\nEdited.\n").expect("edit");
    let edited = found(sources.resolve(".", "docs").expect("resolve"));
    assert_ne!(edited.digest, committed.digest);
    assert_eq!(
        found(sources.resolve(".", "docs/guide.md").expect("file")).files[0].bytes,
        b"# Guide\n\nEdited.\n"
    );
    // A `.git` entry (a nested repository's) isn't read.
    std::fs::write(w.this.join("docs/.git"), "gitdir: elsewhere\n").expect("write");
    assert_eq!(
        found(sources.resolve(".", "docs").expect("resolve")).digest,
        edited.digest
    );
    for bad in [".git", "docs/.git", "docs/../x"] {
        assert!(sources.resolve(".", bad).is_err(), "{bad:?}");
    }
    // A link is read as a link, never followed, and a path through one
    // finds nothing.
    std::os::unix::fs::symlink(&w.sha1.0, w.this.join("outside")).expect("link");
    let link = found(sources.resolve(".", "outside").expect("link"));
    assert_eq!(link.files[0].mode, Mode::Link);
    assert_eq!(
        link.files[0].bytes,
        w.sha1.0.to_str().expect("utf-8").as_bytes()
    );
    assert_eq!(
        sources.resolve(".", "outside/docs").expect("resolve"),
        Resolution::NoPath
    );
    assert_eq!(
        sources
            .resolve(".", "docs/guide.md/below")
            .expect("resolve"),
        Resolution::NoPath
    );
    // A FIFO isn't read.
    let fifo = w.this.join("docs/pipe");
    let made = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(made.success());
    assert!(sources.resolve(".", "docs").is_err());
}

#[test]
fn a_linked_cache_folder_is_refused() {
    let w = world();
    let outside = w.this.parent().expect("parent").join("elsewhere");
    std::fs::create_dir_all(outside.join("sources")).expect("outside");
    let common = w.this.join(".git");
    std::os::unix::fs::symlink(&outside, common.join("mdkg")).expect("link");
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    assert!(sources.resolve("one", "docs").is_err(), "nothing is kept");
    std::fs::rename(&w.sha1.0, w.sha1.0.with_extension("moved")).expect("move");
    assert!(sources.resolve("one", "docs").is_err(), "nothing is read");
    assert_eq!(
        std::fs::read_dir(outside.join("sources"))
            .expect("dir")
            .count(),
        0,
        "nothing was written through the link"
    );
}

#[test]
fn misses_are_named_and_bounds_refuse_whole() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    assert_eq!(
        sources.resolve("nobody", "docs").expect("resolve"),
        Resolution::Unknown
    );
    assert_eq!(
        sources.resolve("one", "docs/absent.md").expect("resolve"),
        Resolution::NoPath
    );
    assert_eq!(
        sources
            .resolve("one", "docs/guide.md/below")
            .expect("resolve"),
        Resolution::NoPath
    );
    for bad in ["", "/docs", "docs/../x", "./docs", "docs//x"] {
        assert!(sources.resolve("one", bad).is_err(), "{bad:?}");
    }
    // A commit the repository doesn't have.
    let mut lock = sources.lock().clone();
    lock.set(
        "gone",
        source_lock::Entry::git(format!("git+file://{}", w.sha1.0.display()), "0".repeat(40)),
    )
    .expect("row");
    lock.set(
        "wrong-hash",
        source_lock::Entry::git(format!("git+file://{}", w.sha1.0.display()), &w.sha256.1),
    )
    .expect("row");
    let sources = Sources::with_lock(lock, &w.this, Limits::default()).expect("open");
    assert_eq!(
        sources.resolve("gone", "docs").expect("resolve"),
        Resolution::NoCommit
    );
    assert!(sources.resolve("wrong-hash", "docs").is_err());
    // Over a bound: refused whole, nothing kept.
    let small = Limits {
        max_file_bytes: 8,
        ..Limits::default()
    };
    let bounded = Sources::open(&w.this, &w.this, small).expect("open");
    let error = bounded
        .resolve("two", "docs")
        .expect_err("over a file bound");
    assert!(error.to_string().contains("over the 8"), "{error}");
    assert_eq!(error.diagnostic.code, Code::SourceTooLarge);
    let few = Limits {
        max_files: 3,
        ..Limits::default()
    };
    let bounded = Sources::open(&w.this, &w.this, few).expect("open");
    let error = bounded
        .resolve(".", "docs")
        .expect_err("over the file count");
    assert!(error.to_string().contains("more than 3 files"), "{error}");
    assert_eq!(error.diagnostic.code, Code::SourceTooLarge);
    let error = bounded
        .resolve("one", "docs")
        .expect_err("over the file count");
    assert_eq!(error.diagnostic.code, Code::SourceTooLarge);
    let total = Limits {
        max_target_bytes: 20,
        ..Limits::default()
    };
    let bounded = Sources::open(&w.this, &w.this, total).expect("open");
    for name in [".", "one"] {
        let error = bounded.resolve(name, "docs").expect_err("over the total");
        assert_eq!(error.diagnostic.code, Code::SourceTooLarge, "{name}");
    }
    // A file over the bound in this worktree, alone.
    std::fs::write(w.this.join("big.md"), "x".repeat(9)).expect("big");
    let error = Sources::open(&w.this, &w.this, small)
        .expect("open")
        .resolve(".", "big.md")
        .expect_err("over a file bound");
    assert_eq!(error.diagnostic.code, Code::SourceTooLarge);
}

#[test]
fn a_missing_lock_is_empty_and_a_bad_one_is_refused() {
    let w = world();
    std::fs::remove_file(w.this.join(source_lock::PATH)).expect("remove");
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    assert!(sources.lock().sources.is_empty());
    assert_eq!(
        sources.resolve("one", "docs").expect("resolve"),
        Resolution::Unknown
    );
    std::fs::write(w.this.join(source_lock::PATH), r#"{"v":9}"#).expect("write");
    assert!(Sources::open(&w.this, &w.this, Limits::default()).is_err());
    std::fs::remove_file(w.this.join(source_lock::PATH)).expect("remove");
    std::os::unix::fs::symlink("/etc/hosts", w.this.join(source_lock::PATH)).expect("link");
    assert!(
        Sources::open(&w.this, &w.this, Limits::default()).is_err(),
        "a linked lock isn't followed"
    );
}

const V07_CONFIG: &str = r#"{"schema_version": 3, "format_version": "0.7", "graph_id": "0192f3a0-0000-7000-8000-000000000000", "workspaces": {"root": {"path": ".", "enabled": true, "mdkg_dir": ".mdkg"}}}"#;

/// An edd wrapping `name:path` (with `anchor` and `digest` when given),
/// numbered `n`.
fn wrapper(root: &Path, n: u32, name: &str, path: &str, anchor: Option<&str>, digest: &str) {
    let id = format!("edd-0192f3a4-0000-7000-8000-{n:012}");
    let mut keys = format!("x-mdkg.source.name: {name}\nx-mdkg.source.path: {path}\n");
    if let Some(a) = anchor {
        keys.push_str(&format!("x-mdkg.source.anchor: {a}\n"));
    }
    if !digest.is_empty() {
        keys.push_str(&format!("x-mdkg.source.digest: {digest}\n"));
    }
    let text = format!(
        "---\nid: {id}\ntype: edd\ntitle: wrapper {n}\ncreated: 2026-11-15T00:00:00.000Z\nupdated: 2026-11-15T00:00:00.000Z\n{keys}---\n"
    );
    let file = root.join(format!(".mdkg/design/{id}.md"));
    std::fs::create_dir_all(file.parent().expect("parent")).expect("design");
    std::fs::write(file, text).expect("node");
}

/// The source codes `validate` reports, as (code, node number) pairs, and
/// whether each is an error.
fn source_codes(root: &Path) -> Vec<(String, u32, bool)> {
    let config = mdkg_graph::config::load(root).expect("config");
    let receipt = mdkg_graph::validate::validate_at(root, root, &config).expect("validate");
    let mut out: Vec<(String, u32, bool)> = receipt
        .errors
        .iter()
        .map(|d| (d, true))
        .chain(receipt.warnings.iter().map(|d| (d, false)))
        .filter(|(d, _)| {
            d.code.as_str().starts_with("source.") || d.code.as_str().starts_with("io.")
        })
        .map(|(d, error)| {
            let n = d
                .path
                .as_deref()
                .and_then(|p| p.rsplit('-').next())
                .and_then(|t| t.trim_end_matches(".md").parse().ok())
                .unwrap_or(0);
            (d.code.as_str().to_string(), n, error)
        })
        .collect();
    out.sort();
    out
}

#[test]
fn validate_reports_each_source_code_offline_and_starts_no_process() {
    let w = world();
    let root = &w.this;
    std::fs::write(root.join(".mdkg/config.json"), V07_CONFIG).expect("config");
    let sources = Sources::open(root, root, Limits::default()).expect("open");
    let guide = found(sources.resolve(".", "docs/guide.md").expect("."))
        .digest
        .to_string();
    let docs = found(sources.resolve("one", "docs").expect("one"))
        .digest
        .to_string();
    let two = found(sources.resolve("two", "docs/guide.md").expect("two"))
        .digest
        .to_string();
    wrapper(root, 1, ".", "docs/guide.md", Some("guide"), &guide);
    wrapper(root, 2, "one", "docs", None, &docs);
    wrapper(root, 3, "nobody", "docs", None, &docs);
    wrapper(root, 4, ".", "docs/guide.md", None, "sha256:xyz");
    wrapper(root, 5, ".", "docs/absent.md", None, &guide);
    wrapper(
        root,
        6,
        ".",
        "docs/guide.md",
        Some("no-such-heading"),
        &guide,
    );
    wrapper(root, 7, ".", "docs", Some("L1"), &docs);
    wrapper(root, 8, ".", "docs/guide.md", Some("L1-L3"), &guide);
    wrapper(root, 9, "two", "docs/guide.md", None, &two);
    wrapper(root, 10, ".", "docs/guide.md", None, "");
    let before = mdkg_git::children::spawned_here();
    let codes = source_codes(root);
    assert_eq!(
        mdkg_git::children::spawned_here(),
        before,
        "validate starts no process"
    );
    let e = |c: &str, n| (c.to_string(), n, true);
    let warn = |c: &str, n| (c.to_string(), n, false);
    let mut want = vec![
        // The lock's sources sit beside this repository, not in it.
        warn("source.machine_local", 2),
        warn("source.machine_local", 9),
        e("source.unknown", 3),
        e("source.bad_digest", 4),
        e("source.missing_path", 5),
        e("source.missing_anchor", 6),
        e("source.missing_anchor", 7),
        e("source.bad_digest", 10),
    ];
    want.sort();
    assert_eq!(codes, want);

    // An edit to a target drifts the nodes that wrap it, before any commit.
    std::fs::write(root.join("docs/guide.md"), "# Guide\n\nEdited.\n").expect("edit");
    let codes = source_codes(root);
    for n in [1, 8] {
        assert!(codes.contains(&e("source.drift", n)), "{n}: {codes:?}");
    }
    assert!(!codes.contains(&e("source.drift", 2)), "{codes:?}");

    // A source whose repository is gone and that the cache doesn't hold is
    // a warning, never an error.
    std::fs::rename(&w.sha256.0, w.sha256.0.with_extension("moved")).expect("move");
    Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(sources.cache_dir())
        .status()
        .expect("chmod");
    std::fs::remove_dir_all(sources.cache_dir()).expect("drop the cache");
    let codes = source_codes(root);
    assert!(codes.contains(&warn("source.not_cached", 9)), "{codes:?}");
    assert!(
        !codes.iter().any(|(_, n, error)| *n == 9 && *error),
        "{codes:?}"
    );
}

#[test]
fn a_bad_lock_is_a_validate_error_even_with_no_wrappers() {
    let w = world();
    std::fs::write(w.this.join(".mdkg/config.json"), V07_CONFIG).expect("config");
    std::fs::write(
        w.this.join(source_lock::PATH),
        r#"{"v":1,"sources":{"Bad":{}}}"#,
    )
    .expect("lock");
    let config = mdkg_graph::config::load(&w.this).expect("config");
    let receipt = mdkg_graph::validate::validate(&w.this, &config).expect("validate");
    assert!(
        receipt
            .errors
            .iter()
            .any(|d| d.path.as_deref() == Some(source_lock::PATH)),
        "{:?}",
        receipt.errors
    );
}

#[test]
fn a_cache_that_cant_be_written_still_lets_validate_check_the_bytes() {
    let w = world();
    let root = &w.this;
    std::fs::write(root.join(".mdkg/config.json"), V07_CONFIG).expect("config");
    let sources = Sources::open(root, root, Limits::default()).expect("open");
    let guide = found(sources.resolve("one", "docs/guide.md").expect("one"))
        .digest
        .to_string();
    // A read-only checkout: the cache folder is there and can't be written.
    let cache = sources.cache_dir().to_path_buf();
    Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(&cache)
        .status()
        .expect("chmod");
    std::fs::remove_dir_all(&cache).expect("drop the cache");
    std::fs::create_dir_all(&cache).expect("cache");
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o555)).expect("read-only");
    wrapper(
        root,
        1,
        "one",
        "docs/guide.md",
        None,
        &format!("sha256:{}", "0".repeat(64)),
    );
    wrapper(
        root,
        2,
        "one",
        "docs/guide.md",
        Some("no-such-heading"),
        &guide,
    );
    let codes = source_codes(root);
    let e = |c: &str, n| (c.to_string(), n, true);
    let warn = |c: &str, n| (c.to_string(), n, false);
    let mut want = vec![
        e("source.drift", 1),
        e("source.missing_anchor", 2),
        warn("io.write_failed", 1),
        warn("io.write_failed", 2),
        warn("source.machine_local", 1),
        warn("source.machine_local", 2),
    ];
    want.sort();
    assert_eq!(codes, want);
    // `resolve` itself still reports the cache it couldn't write.
    assert!(sources.resolve("one", "docs/guide.md").is_err());
}

/// Words that open a socket or name a network client. None may appear in
/// the code `validate` runs for sources.
const NETWORK: &[&str] = &[
    "std::net",
    "TcpStream",
    "TcpListener",
    "UdpSocket",
    "ToSocketAddrs",
    "rustls",
    "reqwest",
    "ureq",
    "hyper",
    "curl",
    "mdkg-wire",
    "mdkg_wire",
    "mdkg-serve",
    "mdkg_serve",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Validate's source checks touch no network (R2): the crates they run in
/// (the graph, git and format crates) hold no socket code and depend on no
/// network client, and git is built with none of its network features.
/// The runtime half, zero processes, is in
/// `validate_reports_each_source_code_offline_and_starts_no_process`.
#[test]
fn validate_s_source_path_has_no_network_code() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates");
    let mut hits = Vec::new();
    for name in ["mdkg-graph", "mdkg-git", "mdkg-format"] {
        let dir = crates.join(name);
        let mut files = Vec::new();
        rust_files(&dir.join("src"), &mut files);
        files.push(dir.join("Cargo.toml"));
        for file in files {
            let text = std::fs::read_to_string(&file).expect("read");
            for word in NETWORK {
                if text.contains(word) {
                    hits.push(format!("{}: {word}", file.display()));
                }
            }
        }
    }
    assert!(hits.is_empty(), "network code on the source path: {hits:?}");
    let workspace = std::fs::read_to_string(crates.parent().expect("top").join("Cargo.toml"))
        .expect("workspace manifest");
    let gix = workspace
        .lines()
        .find(|l| l.starts_with("gix ="))
        .expect("the workspace pins gix");
    assert!(
        gix.contains("default-features = false") && !gix.contains("network"),
        "gix must be built without its network clients: {gix}"
    );
}

/// Fetch once, cut the remote, and every read gives the same bytes: the
/// cache repository answers in-process, starting no process. A second
/// fetch with the commit cached touches nothing. The fetch runs no hook
/// a repository plants, in the cache repository or the source.
#[test]
fn a_fetched_source_reads_alike_once_its_remote_is_gone() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    for (name, dir) in [("one", &w.sha1.0), ("two", &w.sha256.0)] {
        let hooks = dir.join(".git/hooks");
        let ran = w
            .this
            .parent()
            .expect("temp")
            .join(format!("hook-ran-{name}"));
        for hook in [
            "upload-pack",
            "post-update",
            "reference-transaction",
            "pre-upload",
        ] {
            let file = hooks.join(hook);
            std::fs::write(&file, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).expect("hook");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let entry = sources.lock().get(name).expect("row").clone();
        let before = found(sources.resolve(name, "docs").expect("resolve"));
        assert!(sources.fetch_locked(&entry).expect("fetch"), "fetched");
        // The cache repository's own hooks don't run on a fetch either.
        let cache_hooks = sources.repo_dir(&entry.url).join("hooks");
        let file = cache_hooks.join("reference-transaction");
        std::fs::write(&file, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).expect("hook");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let runs = mdkg_git::git_runs();
        assert!(
            !sources.fetch_locked(&entry).expect("again"),
            "already had it"
        );
        assert_eq!(
            mdkg_git::git_runs(),
            runs,
            "a cached commit fetches nothing"
        );
        std::fs::rename(dir, dir.with_extension("cut")).expect("cut the remote");
        let spawned = mdkg_git::children::spawned_here();
        let after = found(sources.resolve(name, "docs").expect("offline"));
        let file_after = found(
            sources
                .resolve(name, "docs/sub")
                .expect("a target never read"),
        );
        assert_eq!(
            mdkg_git::children::spawned_here(),
            spawned,
            "reads start no process"
        );
        assert!(after.cached);
        assert_eq!(after.digest, before.digest);
        assert_eq!(after.files, before.files);
        assert_eq!(file_after.files.len(), 1);
        assert!(!ran.exists(), "no hook ran for {name}");
    }
}

/// Only https, ssh and local paths are fetched: git's other transports
/// (`ext::` runs a command) are refused by the runner itself.
#[test]
fn the_fetch_runner_refuses_other_transports() {
    let temp = Temp::new();
    let dir = temp.0.join("cache.git");
    mdkg_git::source::ensure_bare(&dir, false).expect("bare");
    mdkg_git::source::ensure_bare(&dir, false).expect("kept as it is");
    let ran = temp.0.join("ext-ran");
    let url = format!("ext::sh -c touch% {}", ran.display());
    let all = Transports::ALL;
    assert!(
        mdkg_graph::source::git_fetch(&dir, &url, &["+HEAD:refs/mdkg/tip".into()], all).is_err()
    );
    assert!(mdkg_graph::source::git_remote_commit(&dir, &url, "HEAD", all).is_err());
    assert!(!ran.exists(), "ext:: ran a command");
}

/// `sources.protocols` narrows the transports: a source over one it
/// doesn't list is refused by name before any process starts.
#[test]
fn a_transport_the_settings_leave_out_is_refused_before_git_runs() {
    let w = world();
    let narrowed = Limits {
        protocols: Transports::of_names(["https", "ssh"]),
        ..Limits::default()
    };
    let sources = Sources::open(&w.this, &w.this, narrowed).expect("open");
    let entry = sources.lock().get("one").expect("row").clone();
    let runs = mdkg_git::git_runs();
    let spawned = mdkg_git::children::spawned_here();
    for error in [
        sources
            .fetch_locked(&entry)
            .expect_err("file isn't allowed"),
        sources.fetch_rev(&entry, None).expect_err("nor here"),
        sources.remote_commit(&entry).expect_err("nor here"),
    ] {
        assert_eq!(
            error.diagnostic.code,
            Code::SourceProtocolRefused,
            "{error}"
        );
        assert!(error.to_string().contains("https, ssh"), "{error}");
    }
    assert_eq!(mdkg_git::git_runs(), runs, "no git ran");
    assert_eq!(mdkg_git::children::spawned_here(), spawned);
    let none = Limits {
        protocols: Transports::of_names([]),
        ..Limits::default()
    };
    let sources = Sources::open(&w.this, &w.this, none).expect("open");
    let error = sources.fetch_locked(&entry).expect_err("nothing allowed");
    assert!(error.to_string().contains("allows none"), "{error}");
}

/// A fetch that would leave the cache over `max_cache_bytes` keeps
/// nothing: no manifest, no object in the cache repository, no staging
/// folder.
#[test]
fn a_fetch_over_the_cache_bound_keeps_nothing() {
    let w = world();
    let tight = Limits {
        max_cache_bytes: 1,
        ..Limits::default()
    };
    let sources = Sources::open(&w.this, &w.this, tight).expect("open");
    let entry = sources.lock().get("one").expect("row").clone();
    let error = sources.fetch_locked(&entry).expect_err("over the bound");
    assert_eq!(error.diagnostic.code, Code::SourceCacheFull, "{error}");
    assert!(!sources.fetched(&entry));
    let repo = sources.repo_dir(&entry.url);
    let kept = SourceRepo::open(&repo).expect("cache repository");
    assert!(
        !kept.has_commit(&entry.commit).expect("read"),
        "no object kept"
    );
    assert_eq!(staging(&repo), Vec::<String>::new(), "no staging left");
    // Within the bound, the same fetch is kept.
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    assert!(sources.fetch_locked(&entry).expect("fetch"));
    assert!(sources.fetched(&entry));
}

/// The staging folders beside a cache repository.
fn staging(repo: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(repo.parent().expect("repos"))
        .expect("repos")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with('.'))
        .collect();
    names.sort();
    names
}

/// A process id that isn't running: a child's, once it's reaped.
fn gone_pid() -> u32 {
    let mut child = Command::new("true").spawn().expect("true");
    let pid = child.id();
    child.wait().expect("wait");
    pid
}

/// An interrupted fetch keeps the old snapshot: a commit whose manifest
/// was never written (the fetch cut before its switch) reads as not
/// fetched, even with its objects here, while the locked commit reads as
/// it did; the next fetch brings it whole, and clears what a gone process
/// left staged, never a running one's.
#[test]
fn a_fetch_cut_before_its_manifest_keeps_the_old_snapshot() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    let entry = sources.lock().get("one").expect("row").clone();
    assert!(sources.fetch_locked(&entry).expect("fetch"));
    let up = &w.sha1.0;
    std::fs::write(up.join("docs/guide.md"), "# Guide\n\nNewer.\n").expect("edit");
    git(up, &["commit", "-qam", "newer"]);
    let newer = git(up, &["rev-parse", "HEAD"]);
    let next = source_lock::Entry {
        commit: newer.clone(),
        ..entry.clone()
    };
    assert!(sources.fetch_locked(&next).expect("fetch the newer"));
    // Cut: the newer commit's objects are in, its manifest isn't.
    let cache = sources.cache_dir().to_path_buf();
    let repo = sources.repo_dir(&entry.url);
    let key = repo
        .file_stem()
        .and_then(|s| s.to_str())
        .expect("key")
        .to_string();
    let manifests = cache.join("snapshots").join(&key);
    Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(&manifests)
        .status()
        .expect("chmod");
    std::fs::remove_file(manifests.join(format!("{newer}.json"))).expect("cut the switch");
    assert!(manifests.join(format!("{}.json", entry.commit)).is_file());
    // What two cut fetches left: one by a gone process, one by a running
    // one (this test's).
    let repos = repo.parent().expect("repos").to_path_buf();
    let dead = repos.join(format!(".{key}.git.{}-x.fetch", gone_pid()));
    let live = repos.join(format!(".{key}.git.{}-x.fetch", std::process::id()));
    for dir in [&dead, &live] {
        std::fs::create_dir_all(dir.join("objects")).expect("staged");
    }
    std::fs::rename(up, up.with_extension("cut")).expect("cut the remote");
    let before = found(sources.resolve("one", "docs").expect("old"));
    assert!(before.cached);
    assert!(!sources.fetched(&next), "no manifest, not fetched");
    assert_eq!(
        sources.read_at(&entry, &newer, "docs").expect("read"),
        Resolution::NotCached
    );
    assert!(
        SourceRepo::open(&repo)
            .expect("cache")
            .has_commit(&newer)
            .expect("read")
    );
    // The old snapshot reads as it did.
    assert_eq!(found(sources.resolve("one", "docs").expect("old")), before);
    // The next fetch brings the newer commit whole and clears the gone
    // process's staging only.
    std::fs::rename(up.with_extension("cut"), up).expect("remote back");
    assert!(sources.fetch_locked(&next).expect("again"));
    assert!(sources.fetched(&next));
    assert!(!dead.exists(), "a gone process's staging is cleared");
    assert!(live.exists(), "a running process's staging is kept");
    std::fs::remove_dir_all(&live).expect("tidy");
    assert_eq!(staging(&repo), Vec::<String>::new());
    let read = found(
        sources
            .read_at(&entry, &newer, "docs/guide.md")
            .expect("newer"),
    );
    assert_eq!(read.files[0].bytes, b"# Guide\n\nNewer.\n");
}

/// A cache repository whose `commondir` names another repository is
/// refused: a fetch moves no pack there and pins nothing there, and its
/// commits read as not fetched.
#[test]
fn a_cache_repository_pointing_elsewhere_is_refused() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    let entry = sources.lock().get("one").expect("row").clone();
    assert!(sources.fetch_locked(&entry).expect("fetch"));
    let elsewhere = w.this.parent().expect("temp").join("elsewhere.git");
    mdkg_git::source::ensure_bare(&elsewhere, false).expect("bare");
    let repo = sources.repo_dir(&entry.url);
    std::fs::write(repo.join("commondir"), elsewhere.to_str().expect("utf-8")).expect("commondir");
    assert!(!sources.fetched(&entry), "refused, so not fetched");
    let up = &w.sha1.0;
    std::fs::write(up.join("docs/guide.md"), "# Guide\n\nNewer.\n").expect("edit");
    git(up, &["commit", "-qam", "newer"]);
    let next = source_lock::Entry {
        commit: git(up, &["rev-parse", "HEAD"]),
        ..entry.clone()
    };
    let error = sources.fetch_locked(&next).expect_err("refused");
    assert!(error.to_string().contains("another repository"), "{error}");
    assert!(sources.fetch_rev(&entry, None).is_err(), "refused here too");
    let other = SourceRepo::open(&elsewhere).expect("elsewhere");
    for commit in [&entry.commit, &next.commit] {
        assert!(!other.has_commit(commit).expect("read"), "nothing moved in");
    }
    let packs = std::fs::read_dir(elsewhere.join("objects/pack"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(packs, 0, "no pack adopted elsewhere");
    assert!(
        !elsewhere.join("refs/mdkg").exists(),
        "nothing pinned elsewhere"
    );
}

/// A target kept in the cache that a lowered read bound puts over is
/// refused as `source.too_large`, as reading it from its repository would
/// be, not taken for a miss.
#[test]
fn a_kept_target_over_a_lowered_bound_is_too_large() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    let kept = found(sources.resolve("two", "docs").expect("keep"));
    assert!(kept.files.len() > 1);
    std::fs::rename(&w.sha256.0, w.sha256.0.with_extension("gone")).expect("gone");
    assert!(found(sources.resolve("two", "docs").expect("cached")).cached);
    for (what, limits) in [
        (
            "max_file_bytes",
            Limits {
                max_file_bytes: 8,
                ..Limits::default()
            },
        ),
        (
            "max_files",
            Limits {
                max_files: 1,
                ..Limits::default()
            },
        ),
        (
            "max_target_bytes",
            Limits {
                max_target_bytes: 20,
                ..Limits::default()
            },
        ),
    ] {
        let error = Sources::open(&w.this, &w.this, limits)
            .expect("open")
            .resolve("two", "docs")
            .expect_err(what);
        assert_eq!(
            error.diagnostic.code,
            Code::SourceTooLarge,
            "{what}: {error}"
        );
        assert!(error.to_string().contains(what), "{error}");
    }
}

/// An update's fetch: the branch the row follows, a full commit, and the
/// remote's commit now; bytes at either commit are read for comparison.
#[test]
fn fetch_rev_follows_the_row_s_ref_and_reads_either_commit() {
    let w = world();
    let sources = Sources::open(&w.this, &w.this, Limits::default()).expect("open");
    let entry = sources.lock().get("one").expect("row").clone();
    let up = &w.sha1.0;
    git(up, &["checkout", "-q", "-b", "next"]);
    std::fs::write(up.join("docs/guide.md"), "# Guide\n\nChanged.\n").expect("edit");
    git(up, &["commit", "-qam", "next"]);
    let next = git(up, &["rev-parse", "HEAD"]);
    git(up, &["checkout", "-q", "trunk"]);
    // A locked commit no longer at the branch's tip is fetched by its id.
    let by_id = source_lock::Entry {
        commit: next.clone(),
        ..entry.clone()
    };
    assert!(sources.fetch_locked(&by_id).expect("by id"));
    assert_eq!(
        sources.remote_commit(&entry).expect("ls-remote"),
        Some(w.sha1.1.clone())
    );
    let mut follows = entry.clone();
    follows.set_ref(Some("next"));
    assert_eq!(
        sources.remote_commit(&follows).expect("ls-remote"),
        Some(next.clone())
    );
    assert_eq!(sources.fetch_rev(&follows, None).expect("fetch"), next);
    assert_eq!(sources.fetch_rev(&entry, None).expect("HEAD"), w.sha1.1);
    assert_eq!(sources.fetch_rev(&entry, Some(&next)).expect("by id"), next);
    // An annotated tag follows its commit, not the tag object: outdated
    // sees no move, and a fetch of it pins the commit.
    git(up, &["tag", "-a", "v1", "-m", "release", &next]);
    let mut tagged = entry.clone();
    tagged.set_ref(Some("v1"));
    assert_eq!(
        sources.remote_commit(&tagged).expect("tag"),
        Some(next.clone())
    );
    tagged.set_ref(Some("refs/tags/v1"));
    assert_eq!(
        sources.remote_commit(&tagged).expect("full tag"),
        Some(next.clone())
    );
    assert_eq!(sources.fetch_rev(&tagged, None).expect("fetch tag"), next);
    // Each fetch's tip ref is its own and gone after it: nothing under
    // refs/mdkg/tip is left for another fetch to read.
    let cache = sources.repo_dir(&entry.url);
    let tips = git(&cache, &["for-each-ref", "refs/mdkg/tip"]);
    assert_eq!(tips, "", "no tip ref is left");
    assert!(sources.fetch_rev(&entry, Some("no-such-branch")).is_err());
    assert!(sources.fetch_rev(&entry, Some("-x")).is_err());
    std::fs::rename(up, up.with_extension("cut")).expect("cut");
    let old = found(
        sources
            .read_at(&entry, &w.sha1.1, "docs/guide.md")
            .expect("old"),
    );
    let new = found(
        sources
            .read_at(&entry, &next, "docs/guide.md")
            .expect("new"),
    );
    assert_ne!(old.digest, new.digest);
    assert_eq!(new.files[0].bytes, b"# Guide\n\nChanged.\n");
    assert_eq!(
        found(
            sources
                .read_at(&entry, &w.sha1.1, "docs/run.sh")
                .expect("same")
        )
        .digest,
        found(sources.read_at(&entry, &next, "docs/run.sh").expect("same")).digest
    );
}
