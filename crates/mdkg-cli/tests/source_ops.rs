//! `source add`, `source status` and `source diff` through the CLI, in
//! throwaway repositories: a pinned local repository, a `.` node that
//! drifts when its file is edited and is clean again once its digest is
//! the target's, and a diff of the edit against the committed text.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

mod common;

const EDD: &str = "edd-0192f3a4-0000-7000-8000-000000000001";
const PRD: &str = "prd-0192f3a4-0000-7000-8000-000000000002";
const ZERO: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// The fixture's folder, removed with its read-only source cache.
struct Fixture(common::temp::Root);

impl Drop for Fixture {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

fn isolated(c: &mut Command) -> &mut Command {
    common::without_launcher_env(c)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = isolated(Command::new("git").arg("-C").arg(dir).args(args))
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

impl Fixture {
    /// `this`, a graph with docs/guide.md committed, and `other`, a
    /// repository with one commit of readme.md.
    fn new() -> Self {
        let dir = common::temp::dir("mdkg-source-ops");
        let f = Self(dir.canonical());
        let this = f.this();
        fs::create_dir_all(this.join("docs")).expect("docs");
        common::test_git::init(&this, "main");
        let init = f.mdkg(&["init", "--graph-only", "--work", "local", "--no-gitignore"]);
        assert_eq!(init["ok"], true, "{init}");
        fs::write(this.join("docs/guide.md"), "# Guide\nold line\nkept\n").expect("guide");
        git(&this, &["add", "."]);
        git(&this, &["commit", "-q", "-m", "init"]);
        let other = f.other();
        fs::create_dir_all(&other).expect("other");
        common::test_git::init(&other, "main");
        fs::write(other.join("readme.md"), "# Readme\n").expect("readme");
        git(&other, &["add", "."]);
        git(&other, &["commit", "-q", "-m", "readme"]);
        f
    }

    fn this(&self) -> PathBuf {
        self.0.join("this")
    }

    fn other(&self) -> PathBuf {
        self.0.join("other")
    }

    fn mdkg(&self, args: &[&str]) -> Value {
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(self.this())
            .args(["--as", "tester"])
            .args(args)
            .arg("--json")
            .output()
            .expect("mdkg runs");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    }

    /// Writes a knowledge node of `kind` wrapping `name:path`, recording
    /// `digest`.
    fn wrapper(&self, kind: &str, id: &str, (name, path): (&str, &str), digest: &str) {
        let folder = if kind == "prd" { "work" } else { "design" };
        let text = format!(
            "---\nid: {id}\ntype: {kind}\ntitle: wrapper\ncreated: 2026-11-16T00:00:00.000Z\nupdated: 2026-11-16T00:00:00.000Z\nx-mdkg.source.name: {name}\nx-mdkg.source.path: {path}\nx-mdkg.source.digest: {digest}\n---\n# Overview\n\nWraps {path}.\n"
        );
        let file = self.this().join(format!(".mdkg/{folder}/{id}.md"));
        fs::create_dir_all(file.parent().expect("parent")).expect("folder");
        fs::write(file, text).expect("node");
    }
}

fn code(v: &Value) -> &str {
    v["diagnostics"][0]["code"].as_str().unwrap_or_default()
}

fn node<'a>(status: &'a Value, qid: &str) -> &'a Value {
    status["data"]["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|n| n["qid"] == qid))
        .unwrap_or_else(|| panic!("{qid} in {status}"))
}

#[test]
fn a_node_drifts_when_its_file_is_edited_and_diff_shows_the_edit() {
    let f = Fixture::new();
    let qid = format!("root:{EDD}");
    // A node whose digest isn't the target's drifts; status names the
    // target's digest now.
    f.wrapper("edd", EDD, (".", "docs/guide.md"), ZERO);
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(status["ok"], true, "{status}");
    assert_eq!(status["schema"], "mdkg.source.status.v1");
    let drifted = node(&status, &qid);
    assert_eq!(drifted["state"], "drift", "{status}");
    let current = drifted["current"].as_str().expect("current").to_string();
    assert!(
        current.starts_with("sha256:") && current != ZERO,
        "{current}"
    );

    // Recording the target's digest makes it clean, in status and validate.
    f.wrapper("edd", EDD, (".", "docs/guide.md"), &current);
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(node(&status, &qid)["state"], "ok", "{status}");
    assert_eq!(status["data"]["states"]["ok"], 1, "{status}");
    git(&f.this(), &["add", "."]);
    git(&f.this(), &["commit", "-q", "-m", "wrapper"]);
    let wrapped = git(&f.this(), &["rev-parse", "HEAD"]);
    let clean = f.mdkg(&["source", "diff", EDD]);
    assert_eq!(clean["ok"], true, "{clean}");
    assert_eq!(clean["data"]["state"], "ok", "{clean}");
    assert_eq!(clean["data"]["files"], serde_json::json!([]), "{clean}");

    // Editing the file drifts the node before anything is committed.
    fs::write(f.this().join("docs/guide.md"), "# Guide\nnew line\nkept\n").expect("edit");
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(node(&status, &qid)["state"], "drift", "{status}");
    let validate = f.mdkg(&["validate"]);
    assert!(
        validate["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| d["code"] == "source.drift"),
        "{validate}"
    );

    // The diff finds the recorded bytes in history (the newest commit
    // holding that version of the file) and shows the edit, as untrusted
    // data.
    let diff = f.mdkg(&["source", "diff", EDD]);
    assert_eq!(diff["ok"], true, "{diff}");
    assert_eq!(diff["schema"], "mdkg.source.diff.v1");
    assert_eq!(diff["data"]["state"], "drift", "{diff}");
    assert_eq!(diff["data"]["recorded_from"], wrapped.as_str(), "{diff}");
    assert_eq!(diff["data"]["digest"], current.as_str(), "{diff}");
    let files = diff["data"]["files"].as_array().expect("files");
    assert_eq!(files.len(), 1, "{diff}");
    assert_eq!(files[0]["path"], "", "{diff}");
    assert_eq!(files[0]["change"], "modified", "{diff}");
    assert_eq!(
        files[0]["untrusted_diff"], "@@ -1,3 +1,3 @@\n # Guide\n-old line\n+new line\n kept\n",
        "{diff}"
    );

    // Committed, the edit is HEAD's, and the recorded bytes are still
    // found further back: the same diff.
    git(&f.this(), &["commit", "-q", "-am", "edit"]);
    let committed = f.mdkg(&["source", "diff", EDD]);
    assert_eq!(committed["data"]["state"], "drift", "{committed}");
    assert_eq!(
        committed["data"]["recorded_from"],
        wrapped.as_str(),
        "{committed}"
    );
    assert_eq!(
        committed["data"]["files"], diff["data"]["files"],
        "{committed}"
    );

    // Bytes no commit holds: diff says so and lists no files.
    f.wrapper("edd", EDD, (".", "docs/guide.md"), ZERO);
    let lost = f.mdkg(&["source", "diff", EDD]);
    assert_eq!(lost["data"]["state"], "drift", "{lost}");
    assert!(lost["data"]["recorded_from"].is_null(), "{lost}");
    assert_eq!(lost["data"]["files"], serde_json::json!([]), "{lost}");
    assert!(
        lost["data"]["recorded_missing"]
            .as_str()
            .is_some_and(|why| why.contains(ZERO)),
        "{lost}"
    );

    // A node with no source keys isn't one diff reads.
    let none = f.mdkg(&["source", "diff", "nothing-here"]);
    assert_eq!(none["ok"], false, "{none}");
}

#[test]
fn add_pins_a_local_repository_once_and_refuses_another_revision() {
    let f = Fixture::new();
    let other = f.other();
    let head = git(&other, &["rev-parse", "HEAD"]);
    let url = format!(
        "git+file://{}",
        fs::canonicalize(&other).expect("other").display()
    );

    let added = f.mdkg(&["source", "add", "guides", &url]);
    assert_eq!(added["ok"], true, "{added}");
    assert_eq!(added["schema"], "mdkg.source.add.v1");
    assert_eq!(added["data"]["changed"], true, "{added}");
    assert_eq!(added["data"]["commit"], head.as_str(), "{added}");
    assert_eq!(added["data"]["url"], url.as_str(), "{added}");
    assert_eq!(added["data"]["object_format"], "sha1", "{added}");
    assert_eq!(added["data"]["machine_local"], true, "{added}");
    let lock = fs::read_to_string(f.this().join(".mdkg/sources.json")).expect("lock");
    assert_eq!(
        lock,
        format!(
            "{{\n  \"sources\": {{\n    \"guides\": {{\n      \"commit\": \"{head}\",\n      \"kind\": \"git\",\n      \"url\": \"{url}\"\n    }}\n  }},\n  \"v\": 1\n}}\n"
        )
    );

    // The same row again changes nothing; an absolute path is the same
    // source.
    let path = fs::canonicalize(&other).expect("other");
    let again = f.mdkg(&["source", "add", "guides", path.to_str().expect("utf-8")]);
    assert_eq!(again["ok"], true, "{again}");
    assert_eq!(again["data"]["changed"], false, "{again}");

    // Another revision under the same name is refused, and the lock kept.
    fs::write(other.join("readme.md"), "# Readme\nmore\n").expect("readme");
    git(&other, &["commit", "-q", "-am", "more"]);
    let moved = f.mdkg(&["source", "add", "guides", &url]);
    assert_eq!(code(&moved), "source.exists", "{moved}");
    assert_eq!(
        fs::read_to_string(f.this().join(".mdkg/sources.json")).expect("lock"),
        lock
    );
    // ...and a second name pins it, at a commit named.
    let newer = git(&other, &["rev-parse", "HEAD"]);
    let pinned = f.mdkg(&["source", "add", "guides-2", &url, "--commit", &newer]);
    assert_eq!(pinned["data"]["commit"], newer.as_str(), "{pinned}");

    // Refused: `.`, a bad name, a relative path, a commit the repository
    // lacks, a short commit, and a folder that isn't a repository.
    for (args, why) in [
        (vec![".", url.as_str()], "this repository"),
        (vec!["Bad Name", url.as_str()], "name"),
        (vec!["rel", "other"], "relative"),
        (
            vec!["missing", url.as_str(), "--commit", &"a".repeat(40)],
            "commit",
        ),
        (
            vec!["short", url.as_str(), "--commit", &head[..12]],
            "short commit",
        ),
    ] {
        let mut argv = vec!["source", "add"];
        argv.extend(args.iter().copied());
        let refused = f.mdkg(&argv);
        assert_eq!(refused["ok"], false, "{why}: {refused}");
        assert_eq!(
            code(&refused),
            "usage.invalid_arguments",
            "{why}: {refused}"
        );
    }
    let docs = format!("{}", f.this().join("docs").display());
    let not_repo = f.mdkg(&["source", "add", "docs", &docs]);
    assert_eq!(not_repo["ok"], false, "{not_repo}");

    // Status lists both rows, and a node on the source reads clean at its
    // pinned commit; a name filter keeps only its own.
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(status["ok"], true, "{status}");
    let rows = status["data"]["sources"].as_array().expect("sources");
    assert_eq!(rows.len(), 2, "{status}");
    assert_eq!(rows[0]["name"], "guides");
    assert_eq!(rows[0]["present"], true);
    let diff_digest = |s: &Value, qid: &str| node(s, qid)["current"].as_str().map(str::to_owned);
    f.wrapper("prd", PRD, ("guides", "readme.md"), ZERO);
    let status = f.mdkg(&["source", "status", "guides"]);
    let qid = format!("root:{PRD}");
    let current = diff_digest(&status, &qid).expect("read at the pinned commit");
    f.wrapper("prd", PRD, ("guides", "readme.md"), &current);
    let status = f.mdkg(&["source", "status", "guides"]);
    assert_eq!(node(&status, &qid)["state"], "ok", "{status}");
    assert_eq!(status["data"]["sources"].as_array().map(Vec::len), Some(1));
    let other_only = f.mdkg(&["source", "status", "guides-2"]);
    assert_eq!(
        other_only["data"]["nodes"],
        serde_json::json!([]),
        "{other_only}"
    );
    let unknown = f.mdkg(&["source", "status", "nope"]);
    assert_eq!(code(&unknown), "source.unknown", "{unknown}");
}

#[test]
fn add_never_writes_through_a_link_and_refuses_an_oversized_lock() {
    let f = Fixture::new();
    let url = format!(
        "git+file://{}",
        fs::canonicalize(f.other()).expect("other").display()
    );
    let lock = f.this().join(".mdkg/sources.json");

    // A link at the lock is refused before anything is written, and
    // what it points at is left alone.
    let outside = f.0.join("outside.txt");
    fs::write(&outside, "keep me\n").expect("outside");
    std::os::unix::fs::symlink(&outside, &lock).expect("link");
    let linked = f.mdkg(&["source", "add", "guides", &url]);
    assert_eq!(linked["ok"], false, "{linked}");
    assert_eq!(code(&linked), "io.read_failed", "{linked}");
    assert_eq!(fs::read_to_string(&outside).expect("outside"), "keep me\n");
    fs::remove_file(&lock).expect("unlink");
    let added = f.mdkg(&["source", "add", "guides", &url]);
    assert_eq!(added["ok"], true, "{added}");
    assert!(fs::symlink_metadata(&lock).expect("lock").is_file());

    // A lock a row would push over the reader's 4 MiB is refused, and the
    // lock and its folder are left as they were.
    let pad = "x".repeat((4 << 20) - 200);
    let near = format!("{{\"pad\":\"{pad}\",\"sources\":{{}},\"v\":1}}\n");
    fs::write(&lock, &near).expect("near the limit");
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(status["ok"], true, "readable: {status}");
    let over = f.mdkg(&["source", "add", "guides", &url]);
    assert_eq!(over["ok"], false, "{over}");
    assert_eq!(code(&over), "config.invalid", "{over}");
    assert_eq!(fs::read_to_string(&lock).expect("lock"), near);
    let left: Vec<String> = fs::read_dir(f.this().join(".mdkg"))
        .expect("graph")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.contains("partial"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

/// The text output of `mdkg <args>` (no `--json`) in `this`.
fn text(f: &Fixture, args: &[&str]) -> Vec<u8> {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(f.this())
        .args(["--as", "tester"])
        .args(args)
        .output()
        .expect("mdkg runs");
    assert!(out.status.success(), "{args:?}: {out:?}");
    out.stdout
}

/// Fetch once, cut the remote, and the pack of a node pointing at it,
/// `validate` and each node's source state are byte for byte what they
/// were: the cache repository answers, with no network.
#[test]
fn fetch_once_then_cut_the_remote_and_outputs_are_byte_identical() {
    let f = Fixture::new();
    let other = f.other();
    fs::create_dir_all(other.join("docs")).expect("docs");
    fs::write(other.join("docs/a.md"), "# A\n\nalpha\n").expect("a");
    git(&other, &["add", "."]);
    git(&other, &["commit", "-q", "-m", "docs"]);
    let url = format!("git+file://{}", other.display());
    assert_eq!(f.mdkg(&["source", "add", "guides", &url])["ok"], true);
    f.wrapper("prd", PRD, ("guides", "docs/a.md"), ZERO);
    let qid = format!("root:{PRD}");
    let current = node(&f.mdkg(&["source", "status"]), &qid)["current"]
        .as_str()
        .expect("read")
        .to_string();
    f.wrapper("prd", PRD, ("guides", "docs/a.md"), &current);

    let fetched = f.mdkg(&["source", "fetch"]);
    assert_eq!(fetched["ok"], true, "{fetched}");
    assert_eq!(fetched["schema"], "mdkg.source.fetch.v1");
    assert_eq!(fetched["data"]["sources"][0]["fetched"], true, "{fetched}");
    let again = f.mdkg(&["source", "fetch", "guides"]);
    assert_eq!(again["data"]["sources"][0]["fetched"], false, "{again}");

    let pack = |f: &Fixture| text(f, &["pack", PRD]);
    let nodes = |f: &Fixture| f.mdkg(&["source", "status"])["data"]["nodes"].to_string();
    let validate = |f: &Fixture| f.mdkg(&["validate"])["diagnostics"].to_string();
    let before = (pack(&f), nodes(&f), validate(&f));
    assert!(
        String::from_utf8_lossy(&before.0).contains("alpha"),
        "the pack carries the pointed-to text"
    );
    fs::rename(&other, f.0.join("cut")).expect("cut the remote");
    let after = (pack(&f), nodes(&f), validate(&f));
    assert_eq!(after, before);
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(status["data"]["sources"][0]["present"], false, "{status}");
    assert_eq!(status["data"]["sources"][0]["fetched"], true, "{status}");
    assert_eq!(node(&status, &qid)["state"], "ok", "{status}");
}

/// `outdated` sees the remote move; `update` pins the new commit and
/// reports exactly the node whose target bytes changed, which then
/// drifts while the other stays clean.
#[test]
fn an_update_drifts_exactly_the_changed_nodes() {
    let f = Fixture::new();
    let other = f.other();
    fs::write(other.join("other.md"), "# Other\n").expect("other");
    git(&other, &["add", "."]);
    git(&other, &["commit", "-q", "-m", "other"]);
    let old = git(&other, &["rev-parse", "HEAD"]);
    let url = format!("git+file://{}", other.display());
    assert_eq!(f.mdkg(&["source", "add", "guides", &url])["ok"], true);
    let prd = format!("root:{PRD}");
    let edd = format!("root:{EDD}");
    f.wrapper("prd", PRD, ("guides", "readme.md"), ZERO);
    f.wrapper("edd", EDD, ("guides", "other.md"), ZERO);
    let status = f.mdkg(&["source", "status"]);
    for (id, kind, path, qid) in [
        (PRD, "prd", "readme.md", &prd),
        (EDD, "edd", "other.md", &edd),
    ] {
        let d = node(&status, qid)["current"]
            .as_str()
            .expect("read")
            .to_string();
        f.wrapper(kind, id, ("guides", path), &d);
    }
    let current = f.mdkg(&["source", "outdated"]);
    assert_eq!(current["ok"], true, "{current}");
    assert_eq!(current["data"]["outdated"], 0, "{current}");
    assert_eq!(current["data"]["sources"][0]["ref"], "HEAD", "{current}");

    fs::write(other.join("other.md"), "# Other\nchanged\n").expect("edit");
    git(&other, &["commit", "-q", "-am", "change other"]);
    let new = git(&other, &["rev-parse", "HEAD"]);
    let behind = f.mdkg(&["source", "outdated", "guides"]);
    assert_eq!(behind["data"]["outdated"], 1, "{behind}");
    assert_eq!(behind["data"]["sources"][0]["remote"], new.as_str());
    assert_eq!(behind["data"]["sources"][0]["commit"], old.as_str());

    let updated = f.mdkg(&["source", "update", "guides"]);
    assert_eq!(updated["ok"], true, "{updated}");
    assert_eq!(updated["schema"], "mdkg.source.update.v1");
    assert_eq!(updated["data"]["from"], old.as_str(), "{updated}");
    assert_eq!(updated["data"]["commit"], new.as_str(), "{updated}");
    assert_eq!(updated["data"]["changed"], true, "{updated}");
    assert_eq!(updated["data"]["drifted"], 1, "{updated}");
    let changed: Vec<&str> = updated["data"]["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .filter(|n| n["changed"] == true)
        .filter_map(|n| n["qid"].as_str())
        .collect();
    assert_eq!(changed, [edd.as_str()], "{updated}");
    let lock = fs::read_to_string(f.this().join(".mdkg/sources.json")).expect("lock");
    assert!(lock.contains(&new) && !lock.contains(&old), "{lock}");
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(node(&status, &edd)["state"], "drift", "{status}");
    assert_eq!(node(&status, &prd)["state"], "ok", "{status}");

    // Again: nothing moves, nothing is written.
    let again = f.mdkg(&["source", "update", "guides"]);
    assert_eq!(again["data"]["changed"], false, "{again}");
    // Back to the old commit by id, and the edit's node is clean again.
    let back = f.mdkg(&["source", "update", "guides", "--to", &old]);
    assert_eq!(back["data"]["commit"], old.as_str(), "{back}");
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(node(&status, &edd)["state"], "ok", "{status}");
    // A locked commit the remote no longer has (a force-push) still
    // updates: the nodes' old bytes are unknown, never counted as drift.
    let lock_path = f.this().join(".mdkg/sources.json");
    let gone = "d".repeat(40);
    let text = fs::read_to_string(&lock_path)
        .expect("lock")
        .replace(&old, &gone);
    fs::write(&lock_path, text).expect("lock");
    let forced = f.mdkg(&["source", "update", "guides"]);
    assert_eq!(forced["ok"], true, "{forced}");
    assert_eq!(forced["data"]["from"], gone.as_str(), "{forced}");
    assert_eq!(forced["data"]["commit"], new.as_str(), "{forced}");
    assert_eq!(forced["data"]["drifted"], 0, "{forced}");
    for n in forced["data"]["nodes"].as_array().expect("nodes") {
        assert_eq!(n["before"], Value::Null, "{forced}");
        assert_eq!(n["changed"], false, "{forced}");
    }
    // Refused: an unknown source, and a ref the remote lacks (the lock
    // kept as it is).
    let lock = fs::read_to_string(f.this().join(".mdkg/sources.json")).expect("lock");
    assert_eq!(
        code(&f.mdkg(&["source", "update", "nope"])),
        "source.unknown"
    );
    let missing = f.mdkg(&["source", "update", "guides", "--to", "no-such-branch"]);
    assert_eq!(missing["ok"], false, "{missing}");
    assert_eq!(
        fs::read_to_string(f.this().join(".mdkg/sources.json")).expect("lock"),
        lock
    );
}

/// A remote URL is normalised and pinned by --commit with no network:
/// plain HTTPS files are refused, and `fetch` is what checks the commit.
#[test]
fn add_of_a_remote_normalises_and_refuses_plain_https() {
    let f = Fixture::new();
    let plain = f.mdkg(&["source", "add", "x", "https://example.com/file.md"]);
    assert_eq!(code(&plain), "usage.invalid_arguments", "{plain}");
    let blob = f.mdkg(&[
        "source",
        "add",
        "x",
        "https://github.com/example/guides/blob/main/a.md",
    ]);
    assert_eq!(code(&blob), "usage.invalid_arguments", "{blob}");
    let local_ref = f.mdkg(&[
        "source",
        "add",
        "x",
        f.other().to_str().expect("utf-8"),
        "--ref",
        "main",
    ]);
    assert_eq!(code(&local_ref), "usage.invalid_arguments", "{local_ref}");
    // A remote needs --commit; add never reaches the network. Nothing
    // listens on port 1 of this machine, so only `fetch` tries it, and
    // fails naming the commit, leaving the lock as it is.
    let url = "git+https://127.0.0.1:1/g.git";
    let no_commit = f.mdkg(&["source", "add", "x", url]);
    assert_eq!(code(&no_commit), "usage.invalid_arguments", "{no_commit}");
    assert!(!f.this().join(".mdkg/sources.json").exists());
    let commit = "c".repeat(40);
    let added = f.mdkg(&[
        "source", "add", "x", url, "--ref", "main", "--commit", &commit,
    ]);
    assert_eq!(added["ok"], true, "{added}");
    assert_eq!(added["data"]["ref"], "main", "{added}");
    assert_eq!(added["data"]["machine_local"], false, "{added}");
    let lock = fs::read_to_string(f.this().join(".mdkg/sources.json")).expect("lock");
    assert!(
        lock.contains("\"ref\": \"main\"") && lock.contains(&commit),
        "{lock}"
    );
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(status["data"]["sources"][0]["fetched"], false, "{status}");
    let fetched = f.mdkg(&["source", "fetch", "x"]);
    assert_eq!(code(&fetched), "io.git_failed", "{fetched}");
    assert!(
        fetched["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains(&commit)),
        "{fetched}"
    );
    assert_eq!(
        fs::read_to_string(f.this().join(".mdkg/sources.json")).expect("lock"),
        lock
    );
}

/// A stand-in for `ssh` in `dir`: it runs the remote command
/// (`git-upload-pack '<path>'`) on this machine with the git `git` names.
/// With a file `hold` beside it, once the pack is served it writes its
/// process group to `held` and holds the connection open, so the fetch
/// that called it waits, cut before it finishes.
fn fake_ssh(dir: &Path) -> PathBuf {
    let git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("sh")
            .stdout,
    )
    .expect("utf-8");
    let here = dir.display();
    let script = format!(
        "#!/bin/sh\nfor last; do :; done\neval \"'{git}' upload-pack ${{last#git-upload-pack }}\" || exit 1\nif [ -f '{here}/hold' ]; then\n  /bin/ps -o pgid= -p $$ > '{here}/held.tmp' && /bin/mv '{here}/held.tmp' '{here}/held'\n  /bin/sleep 60\nfi\n",
        git = git.trim()
    );
    fs::create_dir_all(dir).expect("bin");
    let ssh = dir.join("ssh");
    fs::write(&ssh, script).expect("ssh");
    Command::new("chmod")
        .arg("755")
        .arg(&ssh)
        .status()
        .expect("chmod");
    ssh
}

/// The entries beside the cache repositories whose names start with `.`:
/// staging and half-made repositories.
fn staged(f: &Fixture) -> Vec<String> {
    let repos = f.this().join(".git/mdkg/sources/repos");
    let mut names: Vec<String> = fs::read_dir(&repos)
        .map(|d| {
            d.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|n| n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Kill an update midway, after the remote served its pack and before the
/// fetch finished: the lock, the source's state and the pack are what
/// they were (the old snapshot reads), and the cache repository never got
/// the new commit. The next update clears what the killed one staged and
/// moves the row.
#[test]
fn a_killed_update_keeps_the_old_snapshot() {
    let f = Fixture::new();
    let other = f.other();
    let old = git(&other, &["rev-parse", "HEAD"]);
    let bin = f.0.join("bin");
    let ssh = fake_ssh(&bin);
    let url = format!("git+ssh://example.invalid{}", other.display());
    let added = f.mdkg(&["source", "add", "guides", &url, "--commit", &old]);
    assert_eq!(added["ok"], true, "{added}");
    let run = |args: &[&str]| -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut c)
            .current_dir(f.this())
            .env("GIT_SSH_COMMAND", &ssh)
            .env("GIT_SSH_VARIANT", "ssh")
            .env_remove("GIT_SSH")
            .args(["--as", "tester"])
            .args(args);
        c
    };
    let json = |args: &[&str]| -> Value {
        let out = run(args).arg("--json").output().expect("mdkg runs");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    };
    let fetched = json(&["source", "fetch"]);
    assert_eq!(fetched["data"]["sources"][0]["fetched"], true, "{fetched}");
    f.wrapper("prd", PRD, ("guides", "readme.md"), ZERO);
    let qid = format!("root:{PRD}");
    let digest = node(&json(&["source", "status"]), &qid)["current"]
        .as_str()
        .expect("read from the cache")
        .to_string();
    f.wrapper("prd", PRD, ("guides", "readme.md"), &digest);
    let pack = || {
        let out = run(&["pack", PRD]).output().expect("pack");
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    let before = (
        pack(),
        json(&["source", "status"])["data"].to_string(),
        fs::read(f.this().join(".mdkg/sources.json")).expect("lock"),
    );
    assert_eq!(staged(&f), Vec::<String>::new());

    fs::write(other.join("readme.md"), "# Readme\nnewer\n").expect("edit");
    git(&other, &["commit", "-q", "-am", "newer"]);
    let newer = git(&other, &["rev-parse", "HEAD"]);
    fs::write(bin.join("hold"), "").expect("hold");
    let mut update = run(&["source", "update", "guides", "--json"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("update starts");
    let held = bin.join("held");
    let start = std::time::Instant::now();
    while !held.exists() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(60),
            "the fetch never reached the remote"
        );
        if let Some(status) = update.try_wait().expect("wait") {
            panic!("the update ended first: {status}");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    update.kill().expect("kill the update");
    update.wait().expect("reaped");
    // Then the git it started, and the stand-in, with their group.
    let group = fs::read_to_string(&held).expect("held");
    let killed = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", group.trim())])
        .status()
        .expect("kill");
    assert!(killed.success(), "the fetch's process group: {group:?}");
    fs::remove_file(bin.join("hold")).expect("let go");

    assert_eq!(staged(&f).len(), 1, "the killed fetch's staging is left");
    let after = (
        pack(),
        json(&["source", "status"])["data"].to_string(),
        fs::read(f.this().join(".mdkg/sources.json")).expect("lock"),
    );
    assert_eq!(after, before, "the old snapshot reads as it did");
    let cache_repo = fs::read_dir(f.this().join(".git/mdkg/sources/repos"))
        .expect("repos")
        .filter_map(|e| e.ok())
        .find(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .expect("the cache repository")
        .path();
    let has_newer = isolated(Command::new("git").arg("--git-dir").arg(&cache_repo).args([
        "cat-file",
        "-e",
        &format!("{newer}^{{commit}}"),
    ]))
    .output()
    .expect("git");
    assert!(!has_newer.status.success(), "the cut fetch kept nothing");

    let updated = json(&["source", "update", "guides"]);
    assert_eq!(updated["ok"], true, "{updated}");
    assert_eq!(updated["data"]["commit"], newer.as_str(), "{updated}");
    assert_eq!(updated["data"]["drifted"], 1, "{updated}");
    assert_eq!(
        staged(&f),
        Vec::<String>::new(),
        "the next fetch cleared it"
    );
    let status = json(&["source", "status"]);
    assert_eq!(status["data"]["sources"][0]["fetched"], true, "{status}");
    assert_eq!(node(&status, &qid)["state"], "drift", "{status}");
}

/// Writes `sources` into the fixture's `.mdkg/config.json`.
fn set_sources(f: &Fixture, sources: Value) {
    let path = f.this().join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&path).expect("config")).expect("json");
    config["sources"] = sources;
    fs::write(&path, serde_json::to_vec_pretty(&config).expect("json")).expect("config");
}

/// A file over `sources.limits.max_file_bytes` is refused by name: an
/// update to a commit holding one leaves the row where it is, and a node
/// whose target is over the bound is `too_large`. A transport
/// `sources.protocols` leaves out is refused before anything runs.
#[test]
fn an_oversized_file_and_a_left_out_transport_are_refused_by_name() {
    let f = Fixture::new();
    let other = f.other();
    let url = format!("git+file://{}", other.display());
    assert_eq!(f.mdkg(&["source", "add", "guides", &url])["ok"], true);
    f.wrapper("prd", PRD, ("guides", "readme.md"), ZERO);
    let qid = format!("root:{PRD}");
    let digest = node(&f.mdkg(&["source", "status"]), &qid)["current"]
        .as_str()
        .expect("read")
        .to_string();
    f.wrapper("prd", PRD, ("guides", "readme.md"), &digest);
    set_sources(&f, serde_json::json!({"limits": {"max_file_bytes": 32}}));
    fs::write(
        other.join("readme.md"),
        format!("# Readme\n{}\n", "x".repeat(64)),
    )
    .expect("big");
    git(&other, &["commit", "-q", "-am", "big"]);
    let lock = fs::read(f.this().join(".mdkg/sources.json")).expect("lock");
    let refused = f.mdkg(&["source", "update", "guides"]);
    assert_eq!(code(&refused), "source.too_large", "{refused}");
    assert_eq!(
        fs::read(f.this().join(".mdkg/sources.json")).expect("lock"),
        lock,
        "the row stays"
    );
    assert_eq!(
        node(&f.mdkg(&["source", "status"]), &qid)["state"],
        "ok",
        "the old commit still reads"
    );
    set_sources(&f, serde_json::json!({"limits": {"max_file_bytes": 4}}));
    let status = f.mdkg(&["source", "status"]);
    assert_eq!(node(&status, &qid)["state"], "too_large", "{status}");
    let validate = f.mdkg(&["validate"]);
    assert!(
        validate["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| d["code"] == "source.too_large"),
        "{validate}"
    );
    set_sources(&f, serde_json::json!({"protocols": ["https", "ssh"]}));
    let fetch = f.mdkg(&["source", "fetch"]);
    assert_eq!(code(&fetch), "source.protocol_refused", "{fetch}");
    let outdated = f.mdkg(&["source", "outdated"]);
    assert_eq!(code(&outdated), "source.protocol_refused", "{outdated}");
}

/// Every file under `dir`, relative, sorted; empty when it isn't there.
fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(dir) {
                out.push(rel.display().to_string());
            }
        }
    }
    out.sort();
    out
}

/// `--read-only` `show` and `search` of a pointer to a local
/// repository the source cache doesn't hold yet read its target at the
/// locked commit and keep nothing in the cache (`pack` refuses
/// `--read-only` outright); the same `show` without `--read-only` keeps
/// it, as a pack always has.
#[test]
fn read_only_pointer_reads_keep_nothing_in_the_source_cache() {
    let f = Fixture::new();
    let other = f.other();
    let head = git(&other, &["rev-parse", "HEAD"]);
    let url = format!(
        "git+file://{}",
        fs::canonicalize(&other).expect("other").display()
    );
    let added = f.mdkg(&["source", "add", "guides", &url]);
    assert_eq!(added["ok"], true, "{added}");
    f.wrapper("edd", EDD, ("guides", "readme.md"), ZERO);
    git(&f.this(), &["add", "-A"]);
    git(&f.this(), &["commit", "-q", "-m", "wrapper"]);
    // A store, held open as a live one is, for --read-only to read.
    let claimed = f.mdkg(&["claim", EDD]);
    assert_eq!(claimed["ok"], true, "{claimed}");
    let _held = common::hold_store(&f.this().join(".git/mdkg/coord.sqlite"));
    let cache = f.this().join(".git/mdkg/sources");
    let before = files_under(&cache);
    assert!(
        !before.iter().any(|p| p.starts_with("targets/")),
        "nothing kept yet: {before:?}"
    );

    let shown = f.mdkg(&["--read-only", "show", EDD]);
    assert_eq!(shown["ok"], true, "{shown}");
    let read = &shown["data"]["pointer_read"];
    assert_eq!(read["state"], "drift", "read at the pinned commit: {read}");
    assert_eq!(read["commit"], head.as_str(), "{read}");
    assert_eq!(read["worktree_dirty"], false, "{read}");
    // `pack` isn't a --read-only command: refused, nothing run.
    let packed = f.mdkg(&["--read-only", "pack", EDD]);
    assert_eq!(code(&packed), "store.read_only", "{packed}");
    let found = f.mdkg(&["--read-only", "search", "wrapper"]);
    assert_eq!(found["ok"], true, "{found}");
    assert_eq!(found["data"]["nodes"][0]["origin"], "source_untrusted");
    assert_eq!(files_under(&cache), before, "--read-only kept a target");

    // Without --read-only the same read keeps the target: the check above
    // would see a write.
    assert_eq!(f.mdkg(&["show", EDD])["ok"], true);
    assert!(
        files_under(&cache)
            .iter()
            .any(|p| p.starts_with("targets/")),
        "{:?}",
        files_under(&cache)
    );
}

/// The text (non-`--json`) `show` gives a pointer node's read
/// as a field before the body, and `search` gives a pointer hit's
/// `origin: source_untrusted` marker before its snippet; a control or
/// bidirectional character in the stored path is shown escaped.
#[test]
fn text_show_and_search_label_a_pointer_read_with_its_path_escaped() {
    let f = Fixture::new();
    // The path's own bytes are the source keys' as stored: a bidi override
    // and an escape, which name nothing in this repository.
    f.wrapper("edd", EDD, (".", "docs/gu\u{202e}ide\u{1b}[2J.md"), ZERO);
    let shown = String::from_utf8(text(&f, &["show", EDD])).expect("utf-8");
    assert!(
        !shown.contains('\u{202e}') && !shown.contains('\u{1b}'),
        "{shown}"
    );
    let line = shown
        .lines()
        .find(|l| l.starts_with("pointer_read: "))
        .unwrap_or_else(|| panic!("no pointer_read line: {shown}"));
    assert!(
        line.starts_with(
            "pointer_read: origin: source_untrusted, state: missing_path, worktree_dirty: false"
        ),
        "{line}"
    );
    assert!(
        line.contains("path: docs/gu\\u{202e}ide\\u{1b}[2J.md"),
        "{line}"
    );
    let body = shown.find("Wraps docs").expect("the body");
    assert!(
        shown.find("pointer_read: ").expect("line") < body,
        "{shown}"
    );

    // "Wraps" is in the body: the hit has a snippet, below its marker.
    let found = String::from_utf8(text(&f, &["search", "wraps"])).expect("utf-8");
    let lines: Vec<&str> = found.lines().collect();
    let marker = lines
        .iter()
        .position(|l| l.trim_start().starts_with("origin: source_untrusted"))
        .unwrap_or_else(|| panic!("no marker: {found}"));
    let snippet = lines
        .iter()
        .position(|l| l.contains("**Wraps**"))
        .unwrap_or_else(|| panic!("no snippet: {found}"));
    assert!(marker < snippet, "the marker comes first: {found}");
    assert!(
        lines[marker].contains("path: docs/gu\\u{202e}ide\\u{1b}[2J.md"),
        "{found}"
    );
    assert!(
        !found.contains('\u{202e}') && !found.contains('\u{1b}'),
        "{found}"
    );
}
