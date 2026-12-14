//! Regression tests for previews, migrations, diagnostics and store upgrades.
//! - Preview and dry-run commands must never replay pending graph write intents
//!   or move `refs/heads/mdkg-sync`
//! - `batch --dry`, report-only `format` and every report command
//!   must never upgrade a schema-8 coordinator store
//! - `migrate --dry-run` must write zero files, locks, patches, or loose Git
//!   objects unless `--plan-out` is explicitly passed
//! - Legacy 0.6 migration plans must warn on active tasks that will fail
//!   destination 0.7 `validate`
//! - The `doctor` graph health check must agree with canonical `validate` errors
//! - Managed / `MDKG_REFUSE_STORE_UPGRADE=1` refusals and `doctor --only store`
//!   must not create `-wal` or `-shm` sidecars on cold schema-8 stores
//! - Skill reads and previews must leave no skill copy or repository changes
//! - Previews and reports read a cold WAL coordinator, and every other
//!   store they open, without creating `-wal` or `-shm`
//! - `msg wait --no-mark` must leave no wake directory or repository changes

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use mdkg_format::Digest;
use serde_json::Value;

mod common;
#[path = "lens3_dryrun/preflight.rs"]
mod preflight;
#[path = "lens3_dryrun/reports.rs"]
mod reports;

struct Scratch(common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

fn scratch(label: &str) -> Scratch {
    Scratch(common::temp::dir(label).canonical())
}

/// [`scratch`] under a short root, so a doorbell fits beside the store
/// (`.git/mdkg/wake/`) whatever `TMPDIR` is, never in a short folder
/// outside the repository that its fingerprint wouldn't see.
fn short_scratch(label: &str) -> Scratch {
    Scratch(common::temp::short(label).canonical())
}

fn isolated<'a>(cmd: &'a mut Command, xdg: &Path) -> &'a mut Command {
    common::without_launcher_env(cmd)
        .env("XDG_CONFIG_HOME", xdg)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Auditor")
        .env("GIT_AUTHOR_EMAIL", "audit@example.invalid")
        .env("GIT_COMMITTER_NAME", "Auditor")
        .env("GIT_COMMITTER_EMAIL", "audit@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-10-24T12:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-10-24T12:00:00Z")
}

fn git(repo: &Path, xdg: &Path, args: &[&str]) -> String {
    let out = isolated(
        Command::new("git")
            .arg("--no-optional-locks")
            .arg("-C")
            .arg(repo)
            .args(args),
        xdg,
    )
    .output()
    .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_raw(repo: &Path, xdg: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut cmd, xdg)
        .arg("--root")
        .arg(repo)
        .args(args)
        .env("MDKG_NOW_MS", "1700000000000");
    cmd.envs(env.iter().copied());
    let out = cmd.output().expect("run mdkg");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_json(repo: &Path, xdg: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, Value) {
    let mut full = args.to_vec();
    if !full.contains(&"--json") {
        full.push("--json");
    }
    let (code, stdout, stderr) = run_raw(repo, xdg, &full, env);
    let value: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("bad JSON for {args:?} (exit {code}): {e}\nstdout={stdout}\nstderr={stderr}")
    });
    common::conforms_envelope(&value);
    (code, value)
}

/// Complete path -> mode and digest/kind manifest of a directory tree (including `.git/`,
/// sidecars, loose Git objects, intents, receipts, locks, and backups).
fn manifest(root: &Path) -> BTreeMap<String, (u32, String)> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, (u32, String)>) {
        use std::os::unix::fs::MetadataExt as _;

        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .expect("strip")
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).expect("meta");
            let contents = if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).expect("read_link");
                format!("link:{}", target.display())
            } else if meta.is_dir() {
                walk(base, &path, out);
                "dir".to_string()
            } else {
                let bytes = fs::read(&path).expect("read");
                Digest::of_bytes(&bytes).to_string()
            };
            out.insert(rel, (meta.mode(), contents));
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn dir_files(dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let bytes = fs::read(&path).expect("read");
            out.insert(name, Digest::of_bytes(&bytes).to_string());
        }
    }
    out
}

fn store_schema_immutable(db: &Path) -> (String, String) {
    let uri = format!("file:{}?mode=ro&immutable=1", db.display());
    let conn = rusqlite::Connection::open_with_flags(
        uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .expect("open immutable");
    let schema: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })
        .expect("schema");
    let mail: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'msg_schema'", [], |r| {
            r.get(0)
        })
        .expect("msg_schema");
    (schema, mail)
}

fn backups_in(mdkg_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(mdkg_dir)
        .expect("read .git/mdkg")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".pre-") || n.ends_with(".synced"))
        .collect();
    names.sort();
    names
}

fn init_git_repo(dir: &Path, xdg: &Path) {
    fs::create_dir_all(dir).expect("mkdir");
    fs::write(dir.join("README.md"), "hello\n").expect("readme");
    git(dir, xdg, &["init", "-q", "-b", "main"]);
    git(dir, xdg, &["config", "user.name", "Auditor"]);
    git(dir, xdg, &["config", "user.email", "audit@example.invalid"]);
    git(dir, xdg, &["add", "."]);
    git(dir, xdg, &["commit", "-q", "-m", "init"]);
}

fn init_mail_wait_repo(repo: &Path, xdg: &Path) -> PathBuf {
    init_git_repo(repo, xdg);
    let (code, out) = run_json(repo, xdg, &["init", "--work", "shared"], &[]);
    assert_eq!(code, 0, "{out}");
    let dir = repo.join(".git/mdkg");
    fs::create_dir_all(&dir).expect("coordinator directory");
    assert!(
        !dir.join("wake").exists(),
        "fixture starts without a wake directory"
    );
    let db = dir.join("coord.sqlite");
    assert!(
        matches!(
            mdkg_coord_sqlite::wake::place(&db),
            mdkg_coord_sqlite::wake::Place::Polling(why) if why.contains("isn't there yet")
        ),
        "a doorbell would go beside the store"
    );
    db
}

fn assert_no_mark_wait_keeps_fingerprint(seed_store: bool) {
    let repo = short_scratch("m");
    let xdg = scratch("mail-xdg");
    let db = init_mail_wait_repo(&repo.0, &xdg.0);
    if seed_store {
        let (code, out) = run_json(&repo.0, &xdg.0, &["--as", "bob", "msg", "inbox"], &[]);
        assert_eq!(code, 0, "{out}");
    }
    assert_eq!(db.exists(), seed_store);
    // A live WAL store isolates wake setup from cold-store SQLite sidecar creation.
    let _live = seed_store.then(|| common::hold_store(&db));
    let refs = || {
        git(
            &repo.0,
            &xdg.0,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    };
    let schema = || db.exists().then(|| store_schema_immutable(&db));
    let sidecars = || {
        [
            "coord.sqlite-wal",
            "coord.sqlite-shm",
            "coord.sqlite-journal",
        ]
        .map(|name| db.with_file_name(name).exists())
    };
    let before_refs = refs();
    let before_schema = schema();
    let before_sidecars = sidecars();
    let before = manifest(&repo.0);
    assert!(!db.with_file_name("wake").exists());

    let (code, out) = run_json(
        &repo.0,
        &xdg.0,
        &["--as", "bob", "msg", "wait", "--no-mark", "--timeout", "0"],
        &[("MDKG_WAKE", "socket")],
    );

    assert_eq!(code, 6, "{out}");
    assert!(codes(&out).contains(&"msg.wake_polling"), "{out}");
    assert_eq!(refs(), before_refs, "wait changed refs");
    assert_eq!(
        schema(),
        before_schema,
        "wait changed store presence or schema"
    );
    assert_eq!(sidecars(), before_sidecars, "wait changed SQLite sidecars");
    let after = manifest(&repo.0);
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys().filter(|path| !before.contains_key(*path)))
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(
        changed.is_empty(),
        "wait changed repository paths: {changed:?}"
    );
}

#[test]
fn b7_no_mark_wait_keeps_the_fingerprint_without_a_store() {
    assert_no_mark_wait_keeps_fingerprint(false);
}

#[test]
fn b7_no_mark_wait_keeps_the_fingerprint_with_a_store() {
    assert_no_mark_wait_keeps_fingerprint(true);
}

#[test]
fn b7_marking_wait_can_create_a_wake_directory() {
    let repo = short_scratch("m");
    let xdg = scratch("mail-xdg");
    let db = init_mail_wait_repo(&repo.0, &xdg.0);
    let (code, out) = run_json(
        &repo.0,
        &xdg.0,
        &["--as", "bob", "msg", "wait", "--timeout", "0"],
        &[("MDKG_WAKE", "socket")],
    );
    assert_eq!(code, 6, "{out}");
    let wake = repo.0.join(".git/mdkg/wake");
    assert!(wake.is_dir(), "{out}");
    assert_eq!(
        mdkg_coord_sqlite::wake::place(&db),
        mdkg_coord_sqlite::wake::Place::Beside(wake),
        "{out}"
    );
}

/// Kills and reaps a background wait if the test unwinds first, before
/// the scratch repository is removed.
struct Reap(Option<std::process::Child>);

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// An unnamed no-mark wait with no wake directory polls the store, gets
/// mail sent while it waits, and still makes no doorbell folder.
#[test]
fn b7_no_mark_wait_polls_to_a_delivery_without_a_wake_directory() {
    let repo = short_scratch("m");
    let xdg = scratch("mail-xdg");
    let db = init_mail_wait_repo(&repo.0, &xdg.0);
    let (code, out) = run_json(&repo.0, &xdg.0, &["--as", "bob", "msg", "inbox"], &[]);
    assert_eq!(code, 0, "{out}");
    let mut wait = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut wait, &xdg.0)
        .arg("--root")
        .arg(&repo.0)
        .args(["--as", "bob", "msg", "wait", "--no-mark", "--timeout", "20"])
        .arg("--json")
        .env("MDKG_NOW_MS", "1700000000000")
        .env("MDKG_WAKE", "socket")
        .env("MDKG_WAIT_POLL_MS", "20")
        .env("MDKG_WAIT_POLL_MAX_MS", "100")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut waiter = Reap(Some(wait.spawn().expect("spawn wait")));
    // Let the wait pass its first look and start polling.
    std::thread::sleep(std::time::Duration::from_millis(250));
    let (code, out) = run_json(
        &repo.0,
        &xdg.0,
        &[
            "--as", "alice", "msg", "send", "--to", "bob", "--kind", "note", "--id", "polled",
            "--text", "x",
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    let sent = std::time::Instant::now();
    let child = waiter.0.take().expect("waiter still owned");
    let done = child.wait_with_output().expect("wait ends");
    let elapsed = sent.elapsed();
    let out: Value = serde_json::from_slice(&done.stdout).expect("JSON envelope");
    assert_eq!(done.status.code(), Some(0), "{out}");
    assert_eq!(codes(&out), vec!["msg.wake_polling"], "{out}");
    assert!(out.to_string().contains("polled"), "{out}");
    // Found by a poll, long before the deadline's final look (a deadline
    // far enough off that a loaded machine can't blur the two).
    assert!(elapsed < std::time::Duration::from_secs(10), "{elapsed:?}");
    assert!(!repo.0.join(".git/mdkg/wake").exists());
    assert!(!repo.0.join(".git/mdkg/wake.folder").exists());
    assert!(mdkg_coord_sqlite::wake::place(&db).folder().is_none());
}

const B5_SKILL: &str = "fingerprint-skill";
const B5_DESCRIPTION: &str = "Committed skill for the fingerprint audit";

fn registered_skills_checkout(repo: &Path, xdg: &Path) -> PathBuf {
    fs::create_dir_all(xdg).expect("xdg");
    init_git_repo(repo, xdg);
    let (code, out) = run_json(repo, xdg, &["init", "--work", "shared"], &[]);
    assert_eq!(code, 0, "{out}");
    let cfg = repo.join(".mdkg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&cfg).expect("config")).expect("JSON");
    config["projections"] = serde_json::json!(["skills:.agents/skills", "skills:.claude/skills"]);
    fs::write(
        cfg,
        serde_json::to_vec_pretty(&config).expect("config JSON"),
    )
    .expect("set projections");
    let skill = repo.join(".mdkg/skills").join(B5_SKILL);
    fs::create_dir_all(&skill).expect("skill folder");
    fs::write(
        skill.join("SKILL.md"),
        format!("---\nname: {B5_SKILL}\ndescription: {B5_DESCRIPTION}\n---\n\n# Purpose\n\nCheck committed skill reads.\n"),
    )
    .expect("committed skill");
    git(repo, xdg, &["add", "."]);
    git(repo, xdg, &["commit", "-q", "-m", "graph"]);
    let (code, out) = run_json(repo, xdg, &["install"], &[]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_json(
        repo,
        xdg,
        &[
            "--as", "alice", "msg", "send", "--to", "bob", "--kind", "note", "--text", "seed",
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    let graph = repo.join(".worktrees/graph");
    assert_eq!(
        git(&graph, xdg, &["symbolic-ref", "--short", "HEAD"]),
        "mdkg-sync"
    );
    assert!(graph.join(".mdkg/skills").join(B5_SKILL).is_dir());
    // Leave a real mirror change for the preview and apply to report.
    for mirror in [".agents/skills", ".claude/skills"] {
        let file = graph.join(mirror).join(B5_SKILL).join("SKILL.md");
        if file.is_file() {
            fs::remove_file(file).expect("remove fixture mirror's SKILL.md");
        }
    }
    assert!(
        !repo.join(".git/mdkg/skills").exists(),
        "fixture starts cold"
    );
    graph
}

fn b5_fingerprint(args: &[&str], expected_code: i32) -> Value {
    let s = scratch("b5-skills");
    let repo = s.0.join("repo");
    let xdg = s.0.join("xdg");
    let tmp = s.0.join("tmp");
    fs::create_dir(&tmp).expect("temporary directory");
    let graph = registered_skills_checkout(&repo, &xdg);
    let refs = || {
        git(
            &repo,
            &xdg,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    };
    let db = repo.join(".git/mdkg/coord.sqlite");
    let sidecars =
        || ["coord.sqlite-wal", "coord.sqlite-shm"].map(|name| db.with_file_name(name).exists());
    let before = manifest(&repo);
    let before_refs = refs();
    let schema = store_schema_immutable(&db);
    assert_eq!(
        sidecars(),
        [false, false],
        "fixture starts with a cold store"
    );

    let (code, out) = run_json(
        &graph,
        &xdg,
        args,
        &[("TMPDIR", tmp.to_str().expect("utf-8"))],
    );
    assert_eq!(code, expected_code, "{out}");
    assert_eq!(refs(), before_refs, "{args:?} changed refs");
    assert_eq!(
        store_schema_immutable(&db),
        schema,
        "{args:?} changed schema"
    );
    assert_eq!(sidecars(), [false, false], "{args:?} left SQLite sidecars");
    let after = manifest(&repo);
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys().filter(|path| !before.contains_key(*path)))
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(
        changed.is_empty(),
        "{args:?} changed repository paths: {changed:?}"
    );
    assert!(
        !repo.join(".git/mdkg/skills").exists(),
        "{args:?} left a skill cache"
    );
    // Apple's developer tools may cache command lookup when doctor runs git.
    let leftovers: Vec<_> = fs::read_dir(&tmp)
        .expect("temporary directory")
        .map(|entry| entry.expect("temporary entry").file_name())
        .filter(|name| name != "xcrun_db")
        .collect();
    assert!(
        leftovers.is_empty(),
        "{args:?} left temporary files: {leftovers:?}"
    );
    out
}

#[test]
fn b5_skills_sync_dry_run_leaves_no_skill_cache() {
    let out = b5_fingerprint(&["skills", "sync", "--dry-run"], 0);
    assert!(
        out["data"]["changes"].to_string().contains(B5_SKILL),
        "{out}"
    );
}

#[test]
fn b5_skills_list_leaves_no_skill_cache() {
    let out = b5_fingerprint(&["skills", "list"], 0);
    assert!(
        out["data"]["skills"].to_string().contains(B5_DESCRIPTION),
        "{out}"
    );
}

#[test]
fn b5_skills_show_leaves_no_skill_cache() {
    let out = b5_fingerprint(&["skills", "show", B5_SKILL], 0);
    assert_eq!(out["data"]["source"]["kind"], "committed", "{out}");
    assert_eq!(out["data"]["skill"]["description"], B5_DESCRIPTION, "{out}");
}

#[cfg(unix)]
#[test]
fn b5_committed_skill_symlink_is_reported_without_reading_its_target() {
    let s = scratch("b5-linked-skill");
    let repo = s.0.join("repo");
    let xdg = s.0.join("xdg");
    let graph = registered_skills_checkout(&repo, &xdg);
    let file = format!(".mdkg/skills/{B5_SKILL}/SKILL.md");
    let external = s.0.join("outside.md");
    let marker = "External skill content must stay private";
    fs::write(
        &external,
        format!("---\nname: {B5_SKILL}\ndescription: {marker}\n---\n\n{marker}\n"),
    )
    .expect("external test file");
    fs::remove_file(repo.join(&file)).expect("remove regular skill");
    std::os::unix::fs::symlink(&external, repo.join(&file)).expect("link skill");
    git(&repo, &xdg, &["add", "--", &file]);
    git(&repo, &xdg, &["commit", "-q", "-m", "link skill"]);
    assert!(git(&repo, &xdg, &["ls-tree", "HEAD", "--", &file]).starts_with("120000 blob"));

    let (list_code, list) = run_json(&graph, &xdg, &["skills", "list"], &[]);
    let (show_code, show) = run_json(&graph, &xdg, &["skills", "show", B5_SKILL], &[]);
    let leaked = |out: &Value| out.to_string().contains(marker);
    assert!(!leaked(&list) && !leaked(&show), "list={list}; show={show}");
    assert_eq!(list_code, 0, "{list}");
    assert_eq!(show_code, 2, "{show}");
    for out in [list, show] {
        assert!(
            out["diagnostics"]
                .as_array()
                .expect("diagnostics")
                .iter()
                .any(|diag| {
                    diag["path"] == file
                        && diag["message"]
                            .as_str()
                            .is_some_and(|m| m.contains("symlink"))
                }),
            "{out}"
        );
    }
}

#[cfg(unix)]
#[test]
fn b5_committed_skill_folder_symlink_is_diagnosed() {
    let s = scratch("b5-linked-folder");
    let repo = s.0.join("repo");
    let xdg = s.0.join("xdg");
    let graph = registered_skills_checkout(&repo, &xdg);
    let slug = "linked-skill";
    let folder = ".mdkg/skills/linked-skill";
    std::os::unix::fs::symlink(B5_SKILL, repo.join(folder)).expect("link skill folder");
    git(&repo, &xdg, &["add", "--", folder]);
    git(&repo, &xdg, &["commit", "-q", "-m", "link skill folder"]);
    assert!(git(&repo, &xdg, &["ls-tree", "HEAD", "--", folder]).starts_with("120000 blob"));

    for (args, expected, severity) in [
        (&["skills", "list"][..], 0, "warning"),
        (&["skills", "show", slug][..], 2, "error"),
        (&["skills", "validate"][..], 0, "warning"),
    ] {
        let (code, out) = run_json(&graph, &xdg, args, &[]);
        assert_eq!(code, expected, "{args:?}: {out}");
        assert!(
            out["diagnostics"]
                .as_array()
                .expect("diagnostics")
                .iter()
                .any(|diag| {
                    diag["path"] == folder
                        && diag["severity"] == severity
                        && diag["message"]
                            .as_str()
                            .is_some_and(|m| m.contains("committed") && m.contains("symlink"))
                }),
            "{args:?}: {out}"
        );
    }
}

#[test]
fn b5_oversized_mirror_asset_reports_size_drift() {
    let s = scratch("b5-mirror-size");
    let repo = s.0.join("repo");
    let xdg = s.0.join("xdg");
    registered_skills_checkout(&repo, &xdg);
    let asset = "reference.md";
    fs::write(
        repo.join(".mdkg/skills").join(B5_SKILL).join(asset),
        "reference\n",
    )
    .expect("source asset");
    let (code, out) = run_json(&repo, &xdg, &["skills", "sync"], &[]);
    assert_eq!(code, 0, "{out}");

    let mirror = format!(".agents/skills/{B5_SKILL}/{asset}");
    fs::OpenOptions::new()
        .write(true)
        .open(repo.join(&mirror))
        .expect("mirrored asset")
        .set_len(8 * 1024 * 1024 + 1)
        .expect("make mismatched asset exceed the default file limit");
    let (code, out) = run_json(&repo, &xdg, &["skills", "validate", B5_SKILL], &[]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|diag| {
                diag["path"] == mirror
                    && diag["code"] == "skill.mirror_drift"
                    && diag["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("index.limits.max_file_bytes"))
            }),
        "{out}"
    );
}

#[test]
fn b5_skills_validate_leaves_no_skill_cache() {
    let out = b5_fingerprint(&["skills", "validate"], 0);
    assert!(
        out["diagnostics"].to_string().contains("skill.mirror_"),
        "{out}"
    );
}

#[test]
fn b5_doctor_strict_leaves_no_skill_cache() {
    let out = b5_fingerprint(&["doctor", "--strict"], 2);
    let checks = out["data"]["checks"].as_array().expect("doctor checks");
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "mirrors" && c["status"] == "warning"),
        "{out}"
    );
}

#[test]
fn b5_skills_sync_apply_writes_both_mirrors() {
    let s = scratch("b5-apply");
    let repo = s.0.join("repo");
    let xdg = s.0.join("xdg");
    let graph = registered_skills_checkout(&repo, &xdg);
    let (code, out) = run_json(&graph, &xdg, &["skills", "sync"], &[]);
    assert_eq!(code, 0, "{out}");
    for mirror in [".agents/skills", ".claude/skills"] {
        let file = graph.join(mirror).join(B5_SKILL).join("SKILL.md");
        let text =
            fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}, {out}", file.display()));
        assert!(text.contains(B5_DESCRIPTION), "{}: {text}", file.display());
    }
}

fn build_cold_schema8_repo(dir: &Path, xdg: &Path) -> PathBuf {
    init_git_repo(dir, xdg);
    let (code, out) = run_json(dir, xdg, &["init", "--graph-only", "--work", "local"], &[]);
    assert_eq!(code, 0, "{out}");
    let body = dir.parent().expect("parent").join("task-body.md");
    fs::write(
        &body,
        "# Requirements\n\n- R1: The store shall preserve records.\n\n# Out of scope\n\nNone.\n\n# Done when\n\nVerified.\n",
    )
    .expect("body");
    let (code, out) = run_json(
        dir,
        xdg,
        &[
            "--as",
            "alice",
            "new",
            "task",
            "Carry state through upgrade",
            "--status",
            "todo",
            "--body-file",
            body.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    let task_id = out["data"]["node"]["id"]
        .as_str()
        .expect("task id")
        .to_string();
    let (code, out) = run_json(dir, xdg, &["--as", "alice", "claim", &task_id], &[]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_json(
        dir,
        xdg,
        &[
            "--as",
            "alice",
            "msg",
            "send",
            "--kind",
            "note",
            "--to",
            "bob",
            "--text",
            "Preserve this unread delivery",
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");

    downgrade_to_cold_schema8(dir)
}

/// Takes the checkout's store back to schema 8, cold (no `-wal`, no
/// `-shm`): its path.
fn downgrade_to_cold_schema8(dir: &Path) -> PathBuf {
    let db = dir.join(".git/mdkg/coord.sqlite");
    {
        let raw = rusqlite::Connection::open(&db).expect("open sqlite");
        raw.execute_batch(
            "DROP TABLE IF EXISTS session_boot_dispositions;
             DROP INDEX IF EXISTS queue_items_due;
             DROP INDEX IF EXISTS queue_items_due_all;
             UPDATE meta SET value = '8' WHERE key = 'schema';
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .expect("downgrade to schema 8");
    }
    let wal = dir.join(".git/mdkg/coord.sqlite-wal");
    let shm = dir.join(".git/mdkg/coord.sqlite-shm");
    assert!(!wal.exists(), "cold store precondition: no -wal");
    assert!(!shm.exists(), "cold store precondition: no -shm");
    assert_eq!(store_schema_immutable(&db), ("8".into(), "5".into()));
    db
}

fn copy_tree(src: &Path, dest: &Path) {
    for entry in fs::read_dir(src).expect("read_dir") {
        let entry = entry.expect("entry");
        let target = dest.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            fs::create_dir_all(&target).expect("mkdir");
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

fn build_legacy_06_repo(dir: &Path, xdg: &Path, compliant_task: bool) {
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/base");
    fs::create_dir_all(dir.join(".mdkg/work")).expect("mkdir");
    copy_tree(&conformance, dir);
    let task1 = if compliant_task {
        "---\nid: task-1\ntype: task\ntitle: Basic task\nstatus: todo\npriority: 1\ntags: []\ncreated: 2026-10-18\nupdated: 2026-10-19\n---\n# Overview\n\nBody.\n\n# Requirements\n\n- R1: The task shall validate cleanly.\n\n# Out of scope\n\nNone.\n\n# Done when\n\nTests pass.\n"
    } else {
        "---\nid: task-1\ntype: task\ntitle: Basic task\nstatus: todo\npriority: 1\ntags: []\ncreated: 2026-10-18\nupdated: 2026-10-19\n---\n# Overview\n\nLegacy 0.6 task with no EARS sections.\n"
    };
    let task2 = "---\nid: task-2\ntype: task\ntitle: Other task\nstatus: done\npriority: 2\ntags: []\ncreated: 2026-10-18\nupdated: 2026-10-19\n---\n# Overview\n\nDone task.\n";
    fs::write(dir.join(".mdkg/work/task-1-basic.md"), task1).expect("task1");
    fs::write(dir.join(".mdkg/work/task-2-other.md"), task2).expect("task2");
    fs::write(dir.join("AGENTS.md"), "Run `mdkg task start task-1`.\n").expect("agents");
    git(dir, xdg, &["init", "-q", "-b", "main"]);
    git(dir, xdg, &["add", "."]);
    git(dir, xdg, &["commit", "-q", "-m", "init 0.6"]);
}

#[test]
fn b1_previews_never_replay_pending_graph_writes() {
    let s = scratch("lens3-b1");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let remote = s.0.join("origin.git");
    git(
        &s.0,
        &xdg,
        &["init", "-q", "--bare", remote.to_str().expect("utf-8")],
    );
    let repo = s.0.join("main");
    init_git_repo(&repo, &xdg);
    let (code, out) = run_json(&repo, &xdg, &["init", "--work", "shared"], &[]);
    assert_eq!(code, 0, "{out}");
    git(&repo, &xdg, &["add", "."]);
    git(&repo, &xdg, &["commit", "-q", "-m", "graph"]);
    let worker = s.0.join("worker");
    git(
        &repo,
        &xdg,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "audit-worker",
            worker.to_str().expect("utf-8"),
            "HEAD",
        ],
    );
    git(
        &repo,
        &xdg,
        &["remote", "add", "origin", remote.to_str().expect("utf-8")],
    );
    let (code, out) = run_json(&repo, &xdg, &["install", "--setup", "personal"], &[]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "agents",
            "add",
            "auditor",
            "--harness",
            "codex",
            "--role",
            "worker",
            "--cwd",
            worker.to_str().expect("utf-8"),
            "--reports-to",
            "orchestrator",
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");

    // Seed a genuine pending graph write by blocking refs/heads/mdkg-sync.lock.
    let lock = repo.join(".git/refs/heads/mdkg-sync.lock");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .expect("create ref lock");
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as",
            "auditor",
            "config",
            "set",
            "coordination.messages.ack_grace_days",
            "1",
        ],
        &[],
    );
    fs::remove_file(&lock).expect("remove ref lock");
    assert_ne!(code, 0, "blocked config set must fail: {out}");

    let intents_dir = repo.join(".git/mdkg/graph/intents");
    let receipts_dir = repo.join(".git/mdkg/graph/receipts");
    let intents_before = dir_files(&intents_dir);
    let receipts_before = dir_files(&receipts_dir);
    let refs_before = git(
        &repo,
        &xdg,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    assert_eq!(
        intents_before.len(),
        1,
        "must have 1 pending intent; config set output={out}\nrefs={refs_before}"
    );
    assert!(
        refs_before.contains("refs/mdkg/pending/"),
        "must have pending ref: {refs_before}"
    );

    let graph_cache_dir = repo.join(".git/mdkg/graph/cache");
    let graph_lock = repo.join(".git/mdkg/graph/lock");
    let cache_before = manifest(&graph_cache_dir);
    let lock_before = graph_lock.exists();

    let batch_file = s.0.join("batch.json");
    fs::write(
        &batch_file,
        r#"{"nodes":[{"key":"D1","type":"dec","title":"Preview only"}]}"#,
    )
    .expect("batch file");

    // (args, expected exit code, expected diagnostic code if failure)
    let cases: Vec<(Vec<&str>, i32, Option<&str>)> = vec![
        (
            vec!["work", "localize", "--dry-run"],
            4,
            Some("graph.unsupported"),
        ),
        (vec!["graph", "remote", "approve", "--dry-run"], 0, None),
        (vec!["graph", "conflicts"], 0, None),
        (vec!["install", "--dry-run"], 0, None),
        (vec!["install", "--setup", "local", "--dry-run"], 0, None),
        (vec!["install", "--checkout-mode", "--dry-run"], 0, None),
        (vec!["install", "--view", "--dry-run"], 0, None),
        (
            vec!["skills", "sync", "--dry-run"],
            1,
            Some("skill.ref_mode"),
        ),
        (
            vec!["agents", "up", "auditor", "--once", "--dry-run"],
            0,
            None,
        ),
        (
            vec![
                "batch",
                "--dry",
                "--data-file",
                batch_file.to_str().expect("utf-8"),
            ],
            0,
            None,
        ),
        (vec!["format"], 0, None),
        (vec!["validate"], 0, None),
        (
            vec!["--as", "auditor", "msg", "inbox", "--no-mark"],
            0,
            None,
        ),
        (vec!["doctor"], 0, None),
        (vec!["doctor", "--only", "store"], 0, None),
    ];

    for (args, want_code, want_diag) in cases {
        let (code, out) = run_json(&repo, &xdg, &args, &[]);
        assert_eq!(
            code, want_code,
            "preview {args:?} unexpected exit code (got {code}, want {want_code}): {out}"
        );
        if let Some(diag) = want_diag {
            let codes: Vec<&str> = out["diagnostics"]
                .as_array()
                .map(|a| a.iter().filter_map(|d| d["code"].as_str()).collect())
                .unwrap_or_default();
            assert!(
                codes.contains(&diag),
                "preview {args:?} expected diagnostic {diag}, got {codes:?}: {out}"
            );
        }
        let refs_after = git(
            &repo,
            &xdg,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        assert_eq!(
            refs_after, refs_before,
            "preview {args:?} mutated git refs!\nbefore:\n{refs_before}\nafter:\n{refs_after}"
        );
        assert_eq!(
            dir_files(&intents_dir),
            intents_before,
            "preview {args:?} consumed or changed pending intents"
        );
        assert_eq!(
            dir_files(&receipts_dir),
            receipts_before,
            "preview {args:?} wrote a graph receipt"
        );
        assert_eq!(
            manifest(&graph_cache_dir),
            cache_before,
            "preview {args:?} modified graph cache"
        );
        assert_eq!(
            graph_lock.exists(),
            lock_before,
            "preview {args:?} created or removed graph lock"
        );
    }
}

#[test]
fn b2_batch_dry_and_report_format_never_upgrade_schema8_store() {
    let s = scratch("lens3-b2");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    let db = build_cold_schema8_repo(&repo, &xdg);
    let mdkg_dir = repo.join(".git/mdkg");
    let wal = mdkg_dir.join("coord.sqlite-wal");
    let shm = mdkg_dir.join("coord.sqlite-shm");
    let before_bytes = fs::read(&db).expect("before db");

    let valid_batch = s.0.join("valid-batch.json");
    fs::write(
        &valid_batch,
        r#"{"nodes":[{"key":"D1","type":"dec","title":"Preview decision"}]}"#,
    )
    .expect("valid batch");
    let invalid_batch = s.0.join("invalid-batch.json");
    fs::write(
        &invalid_batch,
        r#"{"nodes":[{"key":"A","type":"task","title":"Local task rejected by batch"}]}"#,
    )
    .expect("invalid batch");

    // 1. Valid `batch --dry` succeeds without touching or upgrading the schema-8 store.
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "batch",
            "--dry",
            "--data-file",
            valid_batch.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(fs::read(&db).expect("db"), before_bytes);
    assert_eq!(store_schema_immutable(&db), ("8".into(), "5".into()));
    assert!(backups_in(&mdkg_dir).is_empty());
    assert!(!wal.exists() && !shm.exists());

    // 2. Rejected `batch --dry` exits 1 without touching or upgrading the schema-8 store.
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "batch",
            "--dry",
            "--data-file",
            invalid_batch.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(code, 1, "{out}");
    assert_eq!(fs::read(&db).expect("db"), before_bytes);
    assert_eq!(store_schema_immutable(&db), ("8".into(), "5".into()));
    assert!(backups_in(&mdkg_dir).is_empty());
    assert!(!wal.exists() && !shm.exists());

    // 3. Report-only `format` succeeds without touching or upgrading the schema-8 store.
    let (code, out) = run_json(&repo, &xdg, &["format"], &[]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(fs::read(&db).expect("db"), before_bytes);
    assert_eq!(store_schema_immutable(&db), ("8".into(), "5".into()));
    assert!(backups_in(&mdkg_dir).is_empty());
    assert!(!wal.exists() && !shm.exists());
}

/// On a cold schema-8 store, each report returns `coord.store_upgrade_needed`,
/// even for an unauthorized `msg health` or with `--allow-store-upgrade`.
/// The checkout, refs, store and side files hash the same after each report,
/// and the store stays at schema 8. A writer still copies it before upgrading.
#[test]
fn b2_report_commands_never_upgrade_a_cold_store() {
    let s = scratch("lens3-b2-reports");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    let db = build_cold_schema8_repo(&repo, &xdg);
    let mdkg_dir = repo.join(".git/mdkg");
    let before = manifest(&repo);
    for args in [
        &["msg", "health"][..],
        &["--allow-store-upgrade", "msg", "health"],
        &["verify"],
        &["channel", "list"],
        &["msg", "digest"],
        &["msg", "pending"],
        &["msg", "stats"],
        &["msg", "decisions"],
        &["req", "list", "--all"],
        &["source", "status"],
        &["index", "status"],
        &["agents", "events"],
        &["agents", "status", "--no-probe"],
        &["agents", "logs", "worker"],
    ] {
        let full: Vec<&str> = ["--as", "alice"].iter().chain(args).copied().collect();
        let (code, out) = run_json(&repo, &xdg, &full, &[]);
        assert_ne!(code, 0, "{args:?} ran on an older store: {out}");
        let codes: Vec<&str> = out["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["code"].as_str())
            .collect();
        assert!(
            codes.contains(&"coord.store_upgrade_needed"),
            "{args:?}: {out}"
        );
        assert_eq!(manifest(&repo), before, "{args:?} changed the checkout");
        assert_eq!(store_schema_immutable(&db), ("8".into(), "5".into()));
    }
    assert!(backups_in(&mdkg_dir).is_empty());

    let (code, out) = run_json(&repo, &xdg, &["--as", "alice", "renew"], &[]);
    assert_eq!(code, 0, "{out}");
    assert_ne!(store_schema_immutable(&db).0, "8", "the writer upgraded");
    assert!(
        !backups_in(&mdkg_dir).is_empty(),
        "copied before the upgrade"
    );
}

/// Another graph's mailbox, valid as an address, which only a person
/// outside an agent's turn may read.
const FOREIGN_MAILBOX: &str = "graph:01918900-0000-7000-8000-0000000000f0/bob";

/// The codes of `out`'s diagnostics.
fn codes(out: &Value) -> Vec<&str> {
    out["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str())
        .collect()
}

/// B2 F1: a report on a graph-ref checkout whose last write is pending
/// never upgrades a cold schema-8 store at startup. Its binding's catch-up
/// would replay the intent, opening the store for writing first; the report
/// is refused with `coord.store_upgrade_needed` instead, and the checkout
/// (refs, the pending ref and intent, the store and its side files) stays
/// as it was. A writer still upgrades, copying first, and replays.
#[test]
fn b2_report_startup_never_upgrades_a_cold_store_for_a_pending_write() {
    let s = scratch("lens3-b2-pending");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = ref_repo_with_pending_write(&s, &xdg);
    let db = downgrade_to_cold_schema8(&repo);
    let mdkg_dir = repo.join(".git/mdkg");
    let before = manifest(&repo);
    let refs_before = pending_and_sync(&repo, &xdg);
    // `room list` is the older name of `channel list`: the same report,
    // so the same report binding (R2 F5).
    for group in ["channel", "room"] {
        let (code, out) = run_json(&repo, &xdg, &["--as", "alice", group, "list"], &[]);
        assert_ne!(code, 0, "{group} list ran on an older store: {out}");
        assert!(
            codes(&out).contains(&"coord.store_upgrade_needed"),
            "{group}: {out}"
        );
        assert_eq!(manifest(&repo), before, "{group} list changed the checkout");
        assert_eq!(
            pending_and_sync(&repo, &xdg),
            refs_before,
            "{group} replayed: {out}"
        );
        assert_eq!(
            store_schema_immutable(&db),
            ("8".into(), "5".into()),
            "{group}"
        );
        assert!(backups_in(&mdkg_dir).is_empty(), "{group}");
    }

    let (code, out) = run_json(&repo, &xdg, &["--as", "auditor", "renew"], &[]);
    assert_eq!(code, 0, "{out}");
    assert_ne!(store_schema_immutable(&db).0, "8", "the writer upgraded");
    assert!(
        !backups_in(&mdkg_dir).is_empty(),
        "copied before the upgrade"
    );
    assert_eq!(pending_and_sync(&repo, &xdg).0, None, "the writer replayed");
}

/// B2 F2: a `msg digest` its reader may not make leaves a checkout with no
/// store as it was: the refusal (`api.actor_not_allowed`, an agent reading
/// another graph's mailbox) comes before the store open that creates it.
#[test]
fn b2_refused_digest_creates_no_store() {
    let s = scratch("lens3-b2-digest");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    init_git_repo(&repo, &xdg);
    let (code, out) = run_json(
        &repo,
        &xdg,
        &["init", "--graph-only", "--work", "local"],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    let db = repo.join(".git/mdkg/coord.sqlite");
    for file in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{file}", db.display()));
    }
    let before = manifest(&repo);
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as",
            "alice",
            "msg",
            "digest",
            "--mailbox",
            FOREIGN_MAILBOX,
        ],
        &[],
    );
    assert_ne!(code, 0, "{out}");
    assert!(codes(&out).contains(&"api.actor_not_allowed"), "{out}");
    assert!(!db.exists(), "the refused digest created the store: {out}");
    assert_eq!(
        manifest(&repo),
        before,
        "the refused digest changed the checkout"
    );
}

/// B2 F3 (N1): a named `msg wait` writes the store (its watch lease), so
/// it keeps the host's policy and upgrades a cold schema-8 store, copying
/// it first, as every writer does.
#[test]
fn b2_named_wait_still_upgrades_a_cold_store() {
    let s = scratch("lens3-b2-watch");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    let db = build_cold_schema8_repo(&repo, &xdg);
    let (_, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as",
            "bob",
            "msg",
            "wait",
            "--watch",
            "w1",
            "--timeout",
            "0",
        ],
        &[],
    );
    assert!(
        !codes(&out).contains(&"coord.store_upgrade_needed"),
        "the named wait was refused: {out}"
    );
    assert_ne!(store_schema_immutable(&db).0, "8", "upgraded: {out}");
    assert!(
        !backups_in(&repo.join(".git/mdkg")).is_empty(),
        "copied before the upgrade"
    );
}

/// The `--as alice msg wait --no-mark` reading another graph's mailbox,
/// which alice may not read, with `--read-only` before it when asked.
fn foreign_no_mark_wait(read_only: bool) -> Vec<&'static str> {
    let mut args = vec!["--as", "alice"];
    if read_only {
        args.push("--read-only");
    }
    args.extend([
        "msg",
        "wait",
        "--no-mark",
        "--mailbox",
        FOREIGN_MAILBOX,
        "--timeout",
        "0",
    ]);
    args
}

/// B2 F4: an unnamed `msg wait --no-mark` writes nothing, and refuses a
/// schema-8 store query-only before it authorizes its reader: an agent
/// reading another graph's mailbox gets the store's refusal (a query-only
/// read's, as `msg inbox --no-mark` gives it), not `api.actor_not_allowed`,
/// and the checkout stays as it was. Without `--read-only` the store is
/// cold; with it, the store has a live handle, since `--read-only` reads
/// no cold WAL store at all.
#[test]
fn b2_no_mark_wait_refuses_an_older_store_before_authorizing() {
    for read_only in [false, true] {
        let s = scratch("lens3-b2-nomark");
        let xdg = s.0.join("xdg");
        fs::create_dir_all(&xdg).expect("xdg");
        let repo = s.0.join("repo");
        let db = build_cold_schema8_repo(&repo, &xdg);
        // Its -wal and -shm exist while it is open.
        let live = read_only.then(|| {
            let raw = rusqlite::Connection::open(&db).expect("open sqlite");
            let _: i64 = raw
                .query_row("SELECT count(*) FROM meta", [], |r| r.get(0))
                .expect("read meta");
            raw
        });
        let before = manifest(&repo);
        let (code, out) = run_json(&repo, &xdg, &foreign_no_mark_wait(read_only), &[]);
        assert_ne!(code, 0, "read-only {read_only}: {out}");
        assert!(
            !codes(&out).contains(&"api.actor_not_allowed"),
            "read-only {read_only}: {out}"
        );
        let refused = out["diagnostics"].as_array().is_some_and(|a| {
            a.iter().any(|d| {
                d["severity"] == "error"
                    && d["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("needs an upgrade"))
            })
        });
        assert!(
            refused,
            "read-only {read_only}: not the store's refusal: {out}"
        );
        assert_eq!(
            manifest(&repo),
            before,
            "read-only {read_only}: the wait changed the checkout"
        );
        drop(live);
        assert_eq!(store_schema_immutable(&db), ("8".into(), "5".into()));
        assert!(backups_in(&repo.join(".git/mdkg")).is_empty());
    }
}

/// B2 F4 (round 2): the store look a `msg wait --no-mark` makes before it
/// authorizes its reader creates nothing. On a cold current-schema WAL
/// store (no `-wal`, no `-shm`), a reader refused another graph's mailbox
/// (`api.actor_not_allowed`) leaves the store's files byte-identical, with
/// or without `--read-only`.
#[test]
fn b2_refused_no_mark_wait_leaves_a_cold_store_unchanged() {
    for read_only in [false, true] {
        let s = scratch("lens3-b2-nomark-cold");
        let xdg = s.0.join("xdg");
        fs::create_dir_all(&xdg).expect("xdg");
        let repo = s.0.join("repo");
        init_git_repo(&repo, &xdg);
        let (code, out) = run_json(
            &repo,
            &xdg,
            &["init", "--graph-only", "--work", "local"],
            &[],
        );
        assert_eq!(code, 0, "{out}");
        let (code, out) = run_json(
            &repo,
            &xdg,
            &[
                "--as", "alice", "msg", "send", "--kind", "note", "--to", "bob", "--text", "hello",
            ],
            &[],
        );
        assert_eq!(code, 0, "{out}");
        let db = repo.join(".git/mdkg/coord.sqlite");
        {
            let raw = rusqlite::Connection::open(&db).expect("open sqlite");
            let mode: String = raw
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .expect("journal mode");
            assert_eq!(mode, "wal", "a WAL store");
            raw.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .expect("checkpoint");
        }
        let side = |ext: &str| repo.join(format!(".git/mdkg/coord.sqlite{ext}"));
        assert!(!side("-wal").exists(), "cold store precondition: no -wal");
        assert!(!side("-shm").exists(), "cold store precondition: no -shm");
        let before = dir_files(&repo.join(".git/mdkg"));
        let (code, out) = run_json(&repo, &xdg, &foreign_no_mark_wait(read_only), &[]);
        assert_ne!(code, 0, "read-only {read_only}: {out}");
        assert!(
            codes(&out).contains(&"api.actor_not_allowed"),
            "read-only {read_only}: {out}"
        );
        assert!(
            !side("-wal").exists() && !side("-shm").exists(),
            "read-only {read_only}: the refused wait gave the cold store side files: {out}"
        );
        assert_eq!(
            dir_files(&repo.join(".git/mdkg")),
            before,
            "read-only {read_only}: the refused wait changed the store's files"
        );
    }
}

#[test]
fn install_preview_preserves_tree_and_refs() {
    assert_install_preview_unchanged(&["install", "--dry-run"], 0);
}

#[test]
fn skills_sync_preview_preserves_tree_and_refs() {
    assert_install_preview_unchanged(&["skills", "sync", "--dry-run"], 0);
}

#[test]
fn refused_install_undo_preview_preserves_tree_and_refs() {
    let out = assert_install_preview_unchanged(&["install", "--undo", "--dry-run"], 1);
    assert_eq!(out["diagnostics"][0]["code"], "install.unmergeable");
}

fn assert_install_preview_unchanged(args: &[&str], expected_code: i32) -> Value {
    let s = scratch("install-preview");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    init_git_repo(&repo, &xdg);
    let (code, out) = run_json(
        &repo,
        &xdg,
        &["init", "--graph-only", "--work", "local"],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    git(&repo, &xdg, &["add", ".mdkg"]);
    git(&repo, &xdg, &["commit", "-qm", "graph"]);
    assert!(!repo.join(".git/mdkg/install").exists());

    let fingerprint = || {
        let tree = serde_json::to_vec(&manifest(&repo)).expect("serialize tree manifest");
        let refs = git(
            &repo,
            &xdg,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        (Digest::of_bytes(&tree), refs)
    };
    let before = fingerprint();
    let (code, out) = run_json(&repo, &xdg, args, &[]);
    assert_eq!(code, expected_code, "{args:?}: {out}");
    assert_eq!(fingerprint(), before, "{args:?} changed the repository");
    out
}

#[test]
fn m1_migrate_dry_run_writes_no_files_or_git_objects() {
    let s = scratch("lens3-m1");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    build_legacy_06_repo(&repo, &xdg, true);

    let before_manifest = manifest(&repo);
    let before_refs = git(
        &repo,
        &xdg,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );

    let (code, out1) = run_json(&repo, &xdg, &["migrate", "--dry-run"], &[]);
    assert_eq!(code, 0, "{out1}");
    assert!(out1["data"]["plan_file"].is_null(), "{out1}");
    assert!(out1["data"]["patch_file"].is_null(), "{out1}");
    assert_eq!(out1["data"]["counts"]["patch_files"], 1, "{out1}");
    let hash1 = out1["data"]["plan"].as_str().expect("hash1").to_string();

    assert_eq!(
        manifest(&repo),
        before_manifest,
        "migrate --dry-run --json must leave every file and git object byte-identical"
    );
    assert_eq!(
        git(
            &repo,
            &xdg,
            &["for-each-ref", "--format=%(refname) %(objectname)"]
        ),
        before_refs
    );

    // Repeat text + JSON dry-run: identical hash, zero writes.
    let (code, stdout, _) = run_raw(&repo, &xdg, &["migrate", "--dry-run"], &[]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains(&hash1), "{stdout}");
    let (code, out2) = run_json(&repo, &xdg, &["migrate", "--dry-run"], &[]);
    assert_eq!(code, 0, "{out2}");
    assert_eq!(out2["data"]["plan"].as_str(), Some(hash1.as_str()));
    assert_eq!(manifest(&repo), before_manifest);

    // Opt-in --plan-out writes plan.json and rewrite-refs.patch outside the repo without mutating the repo or its .git/objects.
    let plan_out = s.0.join("exported-plan");
    let (code, out3) = run_json(
        &repo,
        &xdg,
        &[
            "migrate",
            "--dry-run",
            "--plan-out",
            plan_out.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(code, 0, "{out3}");
    assert_eq!(out3["data"]["plan"].as_str(), Some(hash1.as_str()));
    assert!(plan_out.join("plan.json").is_file());
    assert!(plan_out.join("rewrite-refs.patch").is_file());
    assert_eq!(
        manifest(&repo),
        before_manifest,
        "migrate --dry-run --plan-out must not mutate repo files or .git/objects"
    );

    // Applying the reviewed hash from the zero-write dry run succeeds cleanly.
    let (code, applied) = run_json(&repo, &xdg, &["migrate", "--apply", &hash1], &[]);
    assert_eq!(code, 0, "{applied}");
    assert_eq!(applied["data"]["stage"], "done");
}

#[test]
fn m2_m3_legacy_06_migration_warns_and_doctor_matches_validate() {
    let s = scratch("lens3-m2-m3");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");

    // Non-compliant stock 0.6 fixture (passes 0.6 validate, fails 0.7 validate).
    let repo = s.0.join("stock06");
    build_legacy_06_repo(&repo, &xdg, false);

    let (code, before_val) = run_json(&repo, &xdg, &["validate"], &[]);
    assert_eq!(code, 0, "0.6 fixture starts valid: {before_val}");

    let (code, plan_json) = run_json(&repo, &xdg, &["migrate", "--dry-run"], &[]);
    assert_eq!(code, 0, "{plan_json}");
    let hash = plan_json["data"]["plan"]
        .as_str()
        .expect("plan hash")
        .to_string();
    let warnings = plan_json["data"]["warnings"]
        .as_array()
        .expect("warnings array");
    let task_warn = warnings
        .iter()
        .find(|w| w["code"] == "migrate.task_validation")
        .unwrap_or_else(|| panic!("expected migrate.task_validation warning in {plan_json}"));
    assert_eq!(
        task_warn["path"].as_str(),
        Some(".mdkg/work/task-1-basic.md")
    );
    let msg = task_warn["message"].as_str().expect("warning message");
    assert!(msg.contains("3 error(s)"), "{msg}");
    assert!(msg.contains("Out of scope"), "{msg}");
    assert!(msg.contains("Done when"), "{msg}");

    // Text preview also displays the warning before `apply with:`.
    let (code, text, _) = run_raw(&repo, &xdg, &["migrate", "--dry-run"], &[]);
    assert_eq!(code, 0, "{text}");
    let warn_pos = text
        .find("migrate.task_validation")
        .expect("warning in text");
    let apply_pos = text.find("apply with:").expect("apply with in text");
    assert!(warn_pos < apply_pos, "{text}");

    // Apply succeeds, then validate AND doctor both report the 3 errors.
    let (code, applied) = run_json(&repo, &xdg, &["migrate", "--apply", &hash], &[]);
    assert_eq!(code, 0, "{applied}");

    let (val_code, val_after) = run_json(&repo, &xdg, &["validate"], &[]);
    assert_eq!(val_code, 2, "{val_after}");
    assert_eq!(val_after["data"]["errors"], 3, "{val_after}");

    let (doc_code, doc_after) = run_json(&repo, &xdg, &["doctor"], &[]);
    assert_ne!(
        doc_code, 0,
        "doctor must fail when validate has 3 errors: {doc_after}"
    );
    let graph_check = doc_after["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "graph")
        .expect("graph check");
    assert_eq!(graph_check["status"], "error", "{graph_check}");
    assert!(
        graph_check["summary"]
            .as_str()
            .is_some_and(|s| s.contains("3 errors")),
        "{graph_check}"
    );

    // Control: destination-compliant 0.6 fixture has ZERO migrate.task_validation warnings
    // and passes both validate and doctor cleanly after apply.
    let control = s.0.join("compliant06");
    build_legacy_06_repo(&control, &xdg, true);
    let (code, ctrl_plan) = run_json(&control, &xdg, &["migrate", "--dry-run"], &[]);
    assert_eq!(code, 0, "{ctrl_plan}");
    assert!(
        ctrl_plan["data"]["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .all(|w| w["code"] != "migrate.task_validation"),
        "{ctrl_plan}"
    );
    let ctrl_hash = ctrl_plan["data"]["plan"].as_str().expect("hash");
    let (code, _) = run_json(&control, &xdg, &["migrate", "--apply", ctrl_hash], &[]);
    assert_eq!(code, 0);
    let (code, _) = run_json(&control, &xdg, &["validate"], &[]);
    assert_eq!(code, 0);
    let (code, ctrl_doc) = run_json(&control, &xdg, &["doctor"], &[]);
    assert_eq!(code, 0, "{ctrl_doc}");
    let ctrl_graph = ctrl_doc["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "graph")
        .expect("graph check");
    assert_eq!(ctrl_graph["status"], "ok", "{ctrl_graph}");
}

#[test]
fn m4_cold_schema8_upgrade_refusals_and_doctor_create_no_sidecars() {
    let s = scratch("lens3-m4");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");

    let run_case = |name: &str,
                    managed: bool,
                    args: &[&str],
                    env: &[(&str, &str)],
                    want_code: i32,
                    want_diag: Option<&str>| {
        let repo = s.0.join(name);
        let db = build_cold_schema8_repo(&repo, &xdg);
        let mdkg_dir = repo.join(".git/mdkg");
        if managed {
            fs::write(
                mdkg_dir.join("config.local.json"),
                r#"{"coordination":{"store":{"managed":true}}}"#,
            )
            .expect("managed");
        }
        let wal = mdkg_dir.join("coord.sqlite-wal");
        let shm = mdkg_dir.join("coord.sqlite-shm");
        let before_bytes = fs::read(&db).expect("before db");

        let (code, out) = run_json(&repo, &xdg, args, env);
        assert_eq!(code, want_code, "{name}: {out}");
        if let Some(diag) = want_diag {
            assert!(
                out["diagnostics"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|d| d["code"] == diag),
                "{name}: expected {diag} in {out}"
            );
        }
        assert_eq!(
            fs::read(&db).expect("after db"),
            before_bytes,
            "{name}: primary DB bytes changed"
        );
        assert_eq!(
            store_schema_immutable(&db),
            ("8".into(), "5".into()),
            "{name}: schema changed"
        );
        assert!(backups_in(&mdkg_dir).is_empty(), "{name}: backup created");
        assert!(!wal.exists(), "{name}: created coord.sqlite-wal");
        assert!(!shm.exists(), "{name}: created coord.sqlite-shm");
    };

    let open_args = [
        "--as",
        "alice",
        "session",
        "open",
        "--key",
        "audit-session",
        "--type",
        "worker",
        "--owner",
        "external",
        "--cwd",
        ".",
    ];
    let allow_args = [
        "--as",
        "alice",
        "--allow-store-upgrade",
        "session",
        "open",
        "--key",
        "audit-session",
        "--type",
        "worker",
        "--owner",
        "external",
        "--cwd",
        ".",
    ];

    run_case(
        "cold-env",
        false,
        &open_args,
        &[("MDKG_REFUSE_STORE_UPGRADE", "1")],
        4,
        Some("store.upgrade_refused"),
    );
    run_case(
        "cold-env-over-allow",
        false,
        &allow_args,
        &[("MDKG_REFUSE_STORE_UPGRADE", "1")],
        4,
        Some("store.upgrade_refused"),
    );
    run_case(
        "cold-managed",
        true,
        &open_args,
        &[],
        4,
        Some("store.upgrade_refused"),
    );
    run_case(
        "cold-managed-env-over-allow",
        true,
        &allow_args,
        &[("MDKG_REFUSE_STORE_UPGRADE", "1")],
        4,
        Some("store.upgrade_refused"),
    );
    run_case(
        "cold-doctor-store",
        false,
        &["doctor", "--only", "store"],
        &[],
        0,
        Some("doctor.check_warned"),
    );
    run_case("cold-doctor-full", false, &["doctor"], &[], 0, None);
}

#[test]
fn fix1_mcp_previews_never_replay_pending_graph_writes() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let s = scratch("fix1-mcp-b1");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let remote = s.0.join("origin.git");
    git(
        &s.0,
        &xdg,
        &["init", "-q", "--bare", remote.to_str().expect("utf-8")],
    );
    let repo = s.0.join("main");
    init_git_repo(&repo, &xdg);
    let (code, out) = run_json(&repo, &xdg, &["init", "--work", "shared"], &[]);
    assert_eq!(code, 0, "{out}");
    git(&repo, &xdg, &["add", "."]);
    git(&repo, &xdg, &["commit", "-q", "-m", "graph"]);
    git(
        &repo,
        &xdg,
        &["remote", "add", "origin", remote.to_str().expect("utf-8")],
    );
    let (code, out) = run_json(&repo, &xdg, &["install", "--setup", "personal"], &[]);
    assert_eq!(code, 0, "{out}");

    // Seed a pending graph write intent.
    let lock = repo.join(".git/refs/heads/mdkg-sync.lock");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .expect("lock");
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as",
            "auditor",
            "config",
            "set",
            "coordination.messages.ack_grace_days",
            "1",
        ],
        &[],
    );
    fs::remove_file(&lock).expect("unlock");
    assert_ne!(code, 0, "{out}");

    let intents_dir = repo.join(".git/mdkg/graph/intents");
    let receipts_dir = repo.join(".git/mdkg/graph/receipts");
    let intents_before = dir_files(&intents_dir);
    let receipts_before = dir_files(&receipts_dir);
    let refs_before = git(
        &repo,
        &xdg,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    assert_eq!(intents_before.len(), 1);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut cmd, &xdg)
        .arg("--root")
        .arg(&repo)
        .arg("--as")
        .arg("auditor")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let rpc = |stdin: &mut std::process::ChildStdin,
               stdout: &mut BufReader<std::process::ChildStdout>,
               id: u64,
               method: &str,
               params: Value|
     -> Value {
        let line = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(stdin, "{line}").expect("write rpc");
        stdin.flush().expect("flush rpc");
        let mut buf = String::new();
        stdout.read_line(&mut buf).expect("read rpc");
        serde_json::from_str(&buf).unwrap_or_else(|e| panic!("bad rpc json: {e}\n{buf}"))
    };

    let init = rpc(
        &mut stdin,
        &mut stdout,
        1,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "audit", "version": "1"}
        }),
    );
    assert!(init.get("result").is_some(), "{init}");
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .expect("write initialized");
    stdin.flush().expect("flush");

    // Boolean MCP preview calls must succeed and never replay pending intents;
    // text-flag calls (`"dry": "true"` / `"dry": "1"`) are also classified as
    // non-writing before binding (so even if MCP's strict schema rejects them,
    // no pending intents are replayed).
    let calls = [
        (2, "graph_validate", serde_json::json!({}), true),
        (
            3,
            "node_batch",
            serde_json::json!({
                "dry": true,
                "data": {"nodes": [{"key": "D1", "type": "dec", "title": "MCP dry preview"}]}
            }),
            true,
        ),
        (
            4,
            "node_batch",
            serde_json::json!({
                "dry": "true",
                "data": {"nodes": [{"key": "D2", "type": "dec", "title": "MCP dry string true"}]}
            }),
            false,
        ),
        (
            5,
            "node_batch",
            serde_json::json!({
                "dry": "1",
                "data": {"nodes": [{"key": "D3", "type": "dec", "title": "MCP dry string 1"}]}
            }),
            false,
        ),
        (
            6,
            "node_batch",
            serde_json::json!({
                "dry": "",
                "data": {"nodes": [{"key": "D4", "type": "dec", "title": "MCP dry empty"}]}
            }),
            false,
        ),
        (7, "node_format", serde_json::json!({"write": false}), true),
        (
            8,
            "node_format",
            serde_json::json!({"write": "false"}),
            false,
        ),
    ];
    for (id, name, arguments, expect_ok) in calls {
        let reply = rpc(
            &mut stdin,
            &mut stdout,
            id,
            "tools/call",
            serde_json::json!({"name": name, "arguments": arguments}),
        );
        // The envelope is the last text part: a result that carries
        // others' text (nodes, here) is labelled and text only.
        let body: serde_json::Value = reply["result"]["content"]
            .as_array()
            .and_then(|content| content.last())
            .and_then(|part| part["text"].as_str())
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default();
        if expect_ok {
            assert_eq!(body["ok"], true, "MCP {name} must succeed: {reply}");
        }
        assert_eq!(
            git(
                &repo,
                &xdg,
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            ),
            refs_before,
            "MCP {name} mutated git refs"
        );
        assert_eq!(
            dir_files(&intents_dir),
            intents_before,
            "MCP {name} replayed pending intents"
        );
        assert_eq!(
            dir_files(&receipts_dir),
            receipts_before,
            "MCP {name} wrote a receipt"
        );
    }
    drop(stdin);
    let _ = child.wait();
    // Production HTTP `dispatch::answer` coverage (including `dry: ""`, `dry: "   "`,
    // `dry: "1"`, `dry: "true"`, `write: false`, `no_mark: "true"`) lives in
    // `crates/mdkg-cli/src/dispatch.rs::tests::http_dispatch_batch_dry_empty_and_text_flags_never_replay_pending_intents`.
}

#[test]
fn fix1_registered_checkout_previews_never_create_lock_or_recover_journal() {
    let s = scratch("fix1-checkout-gate");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    init_git_repo(&repo, &xdg);
    let (code, out) = run_json(&repo, &xdg, &["init", "--work", "shared"], &[]);
    assert_eq!(code, 0, "{out}");
    // Register a headless agent via `agents add` so `agents up auditor --once --dry-run`
    // exercises the full launcher preview path (including checkout inspection and mail).
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "agents",
            "add",
            "auditor",
            "--harness",
            "codex",
            "--role",
            "worker",
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    git(&repo, &xdg, &["add", "."]);
    git(&repo, &xdg, &["commit", "-q", "-m", "graph"]);
    let (code, out) = run_json(&repo, &xdg, &["install"], &[]);
    assert_eq!(code, 0, "{out}");

    let graph_wt = repo.join(".worktrees/graph");
    assert!(graph_wt.is_dir());
    let lock_path = repo.join(".git/mdkg/graph-worktree.lock");
    let _ = fs::remove_file(&lock_path);
    assert!(!lock_path.exists());

    // Part A: Healthy registered checkout — previews (including `agents up --once --dry-run`
    // and `doctor`) must succeed and must NEVER create `graph-worktree.lock`.
    for (dir, args) in [
        (
            &graph_wt,
            vec!["agents", "up", "auditor", "--once", "--dry-run"],
        ),
        (&graph_wt, vec!["install", "--dry-run"]),
        (&graph_wt, vec!["work", "localize", "--dry-run"]),
        (&graph_wt, vec!["skills", "sync", "--dry-run"]),
        (&repo, vec!["doctor"]),
    ] {
        let (code, out) = run_json(dir, &xdg, &args, &[]);
        assert_eq!(code, 0, "healthy preview {args:?} failed: {out}");
        assert!(
            !lock_path.exists(),
            "healthy preview {args:?} created graph-worktree.lock"
        );
    }

    // Part B: Real recoverable crashed-writer journal at `<common>/mdkg/graph-write.journal`
    // (exact path & schema read by `worktree::journal`): previews must report
    // pending recovery (not frozen-checkout failure), leave the journal and
    // tracked file untouched, and NEVER create `graph-worktree.lock`.
    let cfg_path = graph_wt.join(".mdkg/config.json");
    let orig_cfg = fs::read_to_string(&cfg_path).expect("cfg");
    let new_cfg = format!("{orig_cfg}\n");
    let head = git(&graph_wt, &xdg, &["rev-parse", "HEAD"]);
    let old_oid = git(
        &graph_wt,
        &xdg,
        &["hash-object", cfg_path.to_str().expect("utf-8")],
    );
    fs::write(&cfg_path, &new_cfg).expect("dirty cfg");
    let new_oid = git(
        &graph_wt,
        &xdg,
        &["hash-object", cfg_path.to_str().expect("utf-8")],
    );
    let journal_file = repo.join(".git/mdkg/graph-write.journal");
    let journal_bytes = serde_json::to_vec(&serde_json::json!({
        "head": head,
        "entries": [{
            "path": ".mdkg/config.json",
            "old": old_oid,
            "new": new_oid,
        }]
    }))
    .expect("journal json");
    fs::write(&journal_file, &journal_bytes).expect("journal");

    // Advance main by one commit so `install --dry-run` also exercises
    // `would_refresh_ignores` when the graph checkout is behind main with a
    // recoverable journal.
    fs::write(repo.join("README.md"), "# Ahead on main\n").expect("readme");
    git(&repo, &xdg, &["add", "README.md"]);
    git(&repo, &xdg, &["commit", "-q", "-m", "advance main"]);

    let dirty_before = fs::read(&cfg_path).expect("dirty before");
    // `agents up auditor --once --dry-run` must surface the
    // pending-recovery warning on stderr while leaving lock, journal, and file untouched.
    let (up_code, _up_out, up_err) = run_raw(
        &graph_wt,
        &xdg,
        &["agents", "up", "auditor", "--once", "--dry-run"],
        &[],
    );
    assert_eq!(up_code, 0, "agents up dry-run stderr: {up_err}");
    assert!(
        up_err.contains("pending graph checkout recovery"),
        "agents up --once --dry-run must warn on stderr about pending recovery:\n{up_err}"
    );
    assert!(!lock_path.exists());
    assert_eq!(fs::read(&journal_file).expect("journal"), journal_bytes);
    assert_eq!(fs::read(&cfg_path).expect("cfg"), dirty_before);

    // `install --dry-run` from the primary checkout `&repo` with hooks
    // enabled and main ahead must report pending recovery instead of generic "dirty".
    let (inst_code, inst_out) = run_json(&repo, &xdg, &["install", "--dry-run"], &[]);
    assert_eq!(inst_code, 0, "primary install --dry-run: {inst_out}");
    let inst_text = inst_out.to_string();
    assert!(
        inst_text.contains("pending graph checkout recovery"),
        "primary install --dry-run must surface pending recovery reason, not generic dirty: {inst_out}"
    );
    assert!(!lock_path.exists());
    assert_eq!(fs::read(&journal_file).expect("journal"), journal_bytes);
    assert_eq!(fs::read(&cfg_path).expect("cfg"), dirty_before);

    let ok_cases: Vec<(&Path, Vec<&str>, bool)> = vec![
        (&graph_wt, vec!["skills", "sync", "--dry-run"], true),
        (&graph_wt, vec!["install", "--dry-run"], true),
    ];
    for (dir, args, expect_json_warning) in ok_cases {
        let (code, out) = run_json(dir, &xdg, &args, &[]);
        assert_eq!(
            code, 0,
            "recoverable-journal preview {args:?} should report warning, not freeze: {out}"
        );
        if expect_json_warning {
            assert!(
                out["diagnostics"]
                    .as_array()
                    .is_some_and(|ds| ds.iter().any(|d| {
                        d["code"] == "graph.checkout_dirty"
                            && d["severity"] == "warning"
                            && d["message"]
                                .as_str()
                                .unwrap_or("")
                                .contains("pending graph checkout recovery")
                    })),
                "preview {args:?} must emit pending-recovery warning: {out}"
            );
        }
        assert!(
            !lock_path.exists(),
            "preview {args:?} created graph-worktree.lock"
        );
        assert_eq!(
            fs::read(&journal_file).expect("journal still present"),
            journal_bytes,
            "preview {args:?} modified or removed graph-write.journal"
        );
        assert_eq!(
            fs::read(&cfg_path).expect("tracked file unchanged"),
            dirty_before,
            "preview {args:?} restored tracked files"
        );
    }
    // `work localize --dry-run` reports an explicit recovery-pending conflict
    // (`graph.checkout_dirty`, exit 5) rather than rejecting the journaled edit
    // as ordinary operator dirt (`usage.bad_value`), and leaves journal & lock untouched.
    let (code, out) = run_json(&graph_wt, &xdg, &["work", "localize", "--dry-run"], &[]);
    assert_eq!(
        code, 5,
        "work localize --dry-run must return recovery-pending conflict: {out}"
    );
    assert!(
        out["diagnostics"].as_array().is_some_and(|ds| ds
            .iter()
            .any(|d| { d["code"] == "graph.checkout_dirty" && d["severity"] == "error" })),
        "work localize --dry-run must report explicit graph.checkout_dirty conflict: {out}"
    );
    assert!(
        !lock_path.exists(),
        "work localize --dry-run created graph-worktree.lock"
    );
    assert_eq!(
        fs::read(&journal_file).expect("journal still present"),
        journal_bytes,
    );
    assert_eq!(
        fs::read(&cfg_path).expect("tracked file unchanged"),
        dirty_before,
    );
    // `init --dry-run`, `migrate --dry-run`, `migrate --status` on a 0.7 graph
    // return expected non-zero domain errors (with recovery warning) and must
    // still never create `graph-worktree.lock` or touch the journal.
    for (args, expected_code, expected_diag) in [
        (vec!["init", "--dry-run"], 0, None),
        (
            vec!["migrate", "--dry-run"],
            5,
            Some("migrate.already_migrated"),
        ),
        (vec!["migrate", "--status"], 3, Some("migrate.not_migrated")),
    ] {
        let (code, out) = run_json(&graph_wt, &xdg, &args, &[]);
        assert_eq!(
            code, expected_code,
            "preview {args:?} unexpected exit code: {out}"
        );
        if let Some(diag) = expected_diag {
            assert!(
                out["diagnostics"]
                    .as_array()
                    .is_some_and(|ds| ds.iter().any(|d| d["code"] == diag)),
                "preview {args:?} missing expected diagnostic {diag}: {out}"
            );
        }
        assert!(
            out["diagnostics"].as_array().is_some_and(|ds| ds
                .iter()
                .any(|d| d["code"] == "graph.checkout_dirty" && d["severity"] == "warning")),
            "preview {args:?} must surface pending-recovery warning: {out}"
        );
        assert!(
            !lock_path.exists(),
            "preview {args:?} created graph-worktree.lock"
        );
        assert_eq!(
            fs::read(&journal_file).expect("journal still present"),
            journal_bytes,
            "preview {args:?} modified or removed graph-write.journal"
        );
        assert_eq!(
            fs::read(&cfg_path).expect("tracked file unchanged"),
            dirty_before,
            "preview {args:?} restored tracked files"
        );
    }

    // When a live writer actually holds an existing `graph-worktree.lock`
    // exclusive, `inspect_graph_writable` must report a live writer rather than
    // classifying the in-progress journal as a crashed writer.
    let held_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock");
    #[expect(
        clippy::disallowed_methods,
        reason = "simulates a live graph worktree writer"
    )]
    held_lock.try_lock().expect("acquire exclusive lock");
    let (code, out) = run_json(&graph_wt, &xdg, &["skills", "sync", "--dry-run"], &[]);
    assert_eq!(code, 0, "live-lock preview must still succeed: {out}");
    assert!(
        out["diagnostics"]
            .as_array()
            .is_some_and(|ds| ds.iter().any(|d| {
                d["code"] == "graph.checkout_dirty"
                    && d["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains("currently holds the graph checkout lock")
                    && d["message"].as_str().unwrap_or("").contains("retry")
            })),
        "live-lock preview must distinguish live writer from crashed journal with retry guidance: {out}"
    );

    // Even when the checkout has no dirty files yet,
    // holding `graph-worktree.lock` exclusive must still surface the live-writer warning.
    fs::write(&cfg_path, &orig_cfg).expect("restore cfg");
    fs::remove_file(&journal_file).expect("remove journal");
    let (clean_code, clean_out) = run_json(&graph_wt, &xdg, &["skills", "sync", "--dry-run"], &[]);
    drop(held_lock);
    assert_eq!(
        clean_code, 0,
        "clean live-lock preview must succeed: {clean_out}"
    );
    assert!(
        clean_out["diagnostics"]
            .as_array()
            .is_some_and(|ds| ds.iter().any(|d| {
                d["code"] == "graph.checkout_dirty"
                    && d["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains("currently holds the graph checkout lock")
                    && d["message"].as_str().unwrap_or("").contains("retry")
            })),
        "clean checkout under held writer lock must report live writer: {clean_out}"
    );
}

#[test]
fn fix1_format_write_upgrades_schema8_and_msg_no_mark_does_not() {
    let s = scratch("fix1-format-msg-s8");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");

    // Part A: msg thread --no-mark & msg wait --no-mark never upgrade unmanaged schema-8 store.
    let repo_a = s.0.join("repo-a");
    let db_a = build_cold_schema8_repo(&repo_a, &xdg);
    let mdkg_a = repo_a.join(".git/mdkg");
    let wal_a = mdkg_a.join("coord.sqlite-wal");
    let shm_a = mdkg_a.join("coord.sqlite-shm");
    let before_a = fs::read(&db_a).expect("db_a");

    let (code, out) = run_json(
        &repo_a,
        &xdg,
        &["--as", "bob", "msg", "wait", "--no-mark", "--timeout", "0"],
        &[],
    );
    assert_ne!(
        code, 0,
        "schema-8 read_only must refuse without upgrading: {out}"
    );
    assert_eq!(fs::read(&db_a).expect("db_a"), before_a);
    assert_eq!(store_schema_immutable(&db_a), ("8".into(), "5".into()));
    assert!(!wal_a.exists() && !shm_a.exists());
    assert!(backups_in(&mdkg_a).is_empty());

    let (code, out) = run_json(
        &repo_a,
        &xdg,
        &["--as", "bob", "msg", "thread", "--no-mark", "#1"],
        &[],
    );
    assert_ne!(
        code, 0,
        "schema-8 read_only must refuse without upgrading: {out}"
    );
    assert_eq!(fs::read(&db_a).expect("db_a"), before_a);
    assert_eq!(store_schema_immutable(&db_a), ("8".into(), "5".into()));
    assert!(!wal_a.exists() && !shm_a.exists());
    assert!(backups_in(&mdkg_a).is_empty());

    // Part B: format --write upgrades schema 8 -> 9 when permitted (unmanaged & managed+--allow-store-upgrade).
    for (label, managed, extra_args) in [
        ("unmanaged", false, vec!["format", "--write"]),
        (
            "managed-allow",
            true,
            vec!["--allow-store-upgrade", "format", "--write"],
        ),
    ] {
        let repo_b = s.0.join(format!("repo-{label}"));
        let db_b = build_cold_schema8_repo(&repo_b, &xdg);
        if managed {
            fs::write(
                repo_b.join(".git/mdkg/config.local.json"),
                r#"{"coordination":{"store":{"managed":true}}}"#,
            )
            .expect("managed");
        }
        // Create a non-canonical decision file (keys out of order) so format --write has work to do.
        let dec_path = repo_b.join(".mdkg/core/dec-0192f3a4-0000-7000-8000-000000000099-sample.md");
        fs::create_dir_all(dec_path.parent().expect("parent")).expect("mkdir");
        fs::write(
            &dec_path,
            "---\ntitle: Sample\nid: dec-0192f3a4-0000-7000-8000-000000000099\ntype: dec\nstatus: accepted\ncreated: 2026-10-18\nupdated: 2026-10-19\n---\n# Overview\n\nBody.\n",
        )
        .expect("dec");
        let (code, out) = run_json(&repo_b, &xdg, &["format"], &[]);
        assert_eq!(code, 0, "report-only format {label}: {out}");
        assert_eq!(store_schema_immutable(&db_b), ("8".into(), "5".into()));

        let (code, out) = run_json(&repo_b, &xdg, &extra_args, &[]);
        assert_eq!(
            code, 0,
            "format --write {label} must upgrade and succeed: {out}"
        );
        assert_eq!(store_schema_immutable(&db_b), ("10".into(), "5".into()));
    }
}

#[test]
fn fix1_migrate_patch_fidelity_plan_out_safety_and_resume_digest() {
    let s = scratch("fix1-migrate-patch");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("legacy");
    build_legacy_06_repo(&repo, &xdg, true);

    // Put CRLF + hunk lines starting with `--- ` and `+++ ` in AGENTS.md AND
    // a script filename containing a space (`scripts/my check.sh`), which
    // migrate's `--rewrite-refs` scanner rewrites, then verify with
    // `git apply --check`.
    fs::write(
        repo.join("AGENTS.md"),
        b"--- front\r\n+++ header-like\r\nRun `mdkg task start task-1`.\r\n--- tail\r\n",
    )
    .expect("crlf agents");
    let script_path = repo.join("scripts/my check.sh");
    fs::create_dir_all(script_path.parent().expect("parent")).expect("mkdir");
    fs::write(
        &script_path,
        b"#!/bin/sh\r\n# --- comment\r\nmdkg task start task-1\r\n",
    )
    .expect("crlf script");
    git(&repo, &xdg, &["add", "."]);
    git(&repo, &xdg, &["commit", "-q", "-m", "add crlf ref"]);

    // 1. --plan-out rejects a symlinked export leaf.
    let real_target = s.0.join("real-target");
    fs::create_dir_all(&real_target).expect("real target");
    let link_out = s.0.join("link-out");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_target, &link_out).expect("symlink");
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "migrate",
            "--dry-run",
            "--plan-out",
            link_out.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_ne!(code, 0, "symlinked --plan-out must be rejected: {out}");

    // 2. Fresh --plan-out succeeds, exports valid CRLF-preserving patch, and
    //    reusing the same non-empty directory is rejected.
    let export_dir = s.0.join("export");
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "migrate",
            "--dry-run",
            "--plan-out",
            export_dir.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    let patch_path = export_dir.join("rewrite-refs.patch");
    assert!(patch_path.is_file(), "patch must be written");
    let patch_bytes = fs::read(&patch_path).expect("patch bytes");
    assert!(
        patch_bytes.windows(2).any(|w| w == b"\r\n"),
        "CRLF bytes must be preserved in patch hunks"
    );
    let patch_str = String::from_utf8_lossy(&patch_bytes);
    assert!(
        patch_str.contains("--- front\r\n") && patch_str.contains("+++ header-like\r\n"),
        "hunk lines starting with ---/+++ must not be rewritten as file headers:\n{patch_str}"
    );
    // `git apply --check` proves the exported patch applies cleanly to the repo!
    git(
        &repo,
        &xdg,
        &["apply", "--check", patch_path.to_str().expect("utf-8")],
    );

    // Reusing the non-empty export dir must fail.
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "migrate",
            "--dry-run",
            "--plan-out",
            export_dir.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_ne!(code, 0, "reusing non-empty --plan-out must fail: {out}");
}

#[test]
fn fix1_ref_doctor_source_cache_merge_tree_and_malformed_intent() {
    let s = scratch("fix1-doctor-sources");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");

    // 1. Ref-mode doctor catches active task errors + malformed intent JSON.
    let bare = s.0.join("origin.git");
    git(
        &s.0,
        &xdg,
        &["init", "-q", "--bare", bare.to_str().expect("utf-8")],
    );
    let ref_repo = s.0.join("ref-repo");
    init_git_repo(&ref_repo, &xdg);
    let (code, out) = run_json(
        &ref_repo,
        &xdg,
        &["init", "--work", "shared", "--graph-only"],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    // Commit an active task missing required EARS sections directly before ref install.
    let bad_task = ref_repo.join(".mdkg/work/task-0192f3a4-0000-7000-8000-000000000001-bad.md");
    fs::create_dir_all(bad_task.parent().expect("parent")).expect("mkdir");
    fs::write(
        &bad_task,
        "---\nid: task-0192f3a4-0000-7000-8000-000000000001\ntype: task\ntitle: Missing EARS\nstatus: todo\npriority: 1\ntags: []\ncreated: 2026-10-18\nupdated: 2026-10-19\n---\n# Overview\n\nNo requirements section.\n",
    )
    .expect("bad task");
    git(&ref_repo, &xdg, &["add", "."]);
    git(
        &ref_repo,
        &xdg,
        &["commit", "-q", "-m", "graph with bad task"],
    );
    git(
        &ref_repo,
        &xdg,
        &["remote", "add", "origin", bare.to_str().expect("utf-8")],
    );
    let (code, out) = run_json(&ref_repo, &xdg, &["install", "--setup", "personal"], &[]);
    assert_eq!(code, 0, "{out}");

    // Put a malformed intent JSON in intents/ so doctor surfaces a parse error.
    let intents_dir = ref_repo.join(".git/mdkg/graph/intents");
    fs::create_dir_all(&intents_dir).expect("intents");
    fs::write(intents_dir.join("corrupt.json"), "{not-valid-json").expect("corrupt");

    let (doc_code, doc_out) = run_json(&ref_repo, &xdg, &["doctor"], &[]);
    assert_ne!(
        doc_code, 0,
        "ref-mode doctor must fail when active task has validate errors: {doc_out}"
    );
    let checks = doc_out["data"]["checks"].as_array().expect("checks");
    let graph_chk = checks
        .iter()
        .find(|c| c["name"] == "graph")
        .expect("graph check");
    assert_eq!(graph_chk["status"], "error", "{graph_chk}");
    let intents_chk = checks
        .iter()
        .find(|c| c["name"] == "graph.intents")
        .expect("intents check");
    assert!(
        intents_chk["summary"]
            .as_str()
            .unwrap_or("")
            .contains("can't read"),
        "malformed intent must report read error, not ordinary pending count: {intents_chk}"
    );

    // 2. Diverged registered graph checkout doctor leaves .git/objects untouched.
    let div_repo = s.0.join("div-repo");
    init_git_repo(&div_repo, &xdg);
    let (code, out) = run_json(
        &div_repo,
        &xdg,
        &["init", "--work", "shared", "--graph-only"],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    git(&div_repo, &xdg, &["add", "."]);
    git(&div_repo, &xdg, &["commit", "-q", "-m", "graph"]);
    let (code, out) = run_json(&div_repo, &xdg, &["install"], &[]);
    assert_eq!(code, 0, "{out}");
    let graph_wt = div_repo.join(".worktrees/graph");
    fs::write(graph_wt.join("graph-only.txt"), "diverged graph\n").expect("graph-only");
    git(&graph_wt, &xdg, &["add", "graph-only.txt"]);
    git(&graph_wt, &xdg, &["commit", "-q", "-m", "graph commit"]);
    fs::write(div_repo.join("main-only.txt"), "diverged main\n").expect("main-only");
    git(&div_repo, &xdg, &["add", "main-only.txt"]);
    git(&div_repo, &xdg, &["commit", "-q", "-m", "main commit"]);

    let objects_before = manifest(&div_repo.join(".git/objects"));
    let (doc_code, doc_out) = run_json(&div_repo, &xdg, &["doctor"], &[]);
    assert_eq!(doc_code, 0, "{doc_out}");
    assert_eq!(
        manifest(&div_repo.join(".git/objects")),
        objects_before,
        "diverged checkout doctor must not write loose objects into .git/objects"
    );

    // 3. Pinned git+file:// source validate/doctor must NOT populate .git/mdkg/sources.
    let src_repo = s.0.join("ext-src");
    init_git_repo(&src_repo, &xdg);
    fs::write(src_repo.join("spec.md"), "# Spec\n\nPinned content.\n").expect("spec");
    git(&src_repo, &xdg, &["add", "spec.md"]);
    git(&src_repo, &xdg, &["commit", "-q", "-m", "spec"]);
    let src_commit = git(&src_repo, &xdg, &["rev-parse", "HEAD"]);
    let src_digest = "sha256:0225f1ff1692bbcfeb527883679e7512dd109454c431fd481cee43e168af88b2";

    let consumer = s.0.join("consumer");
    init_git_repo(&consumer, &xdg);
    let (code, out) = run_json(
        &consumer,
        &xdg,
        &["init", "--work", "shared", "--graph-only"],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    let lock_json = serde_json::json!({
        "v": 1,
        "sources": {
            "ext": {
                "kind": "git",
                "url": format!("git+file://{}", src_repo.display()),
                "commit": src_commit
            }
        }
    });
    fs::write(
        consumer.join(".mdkg/sources.json"),
        serde_json::to_string_pretty(&lock_json).expect("lock json"),
    )
    .expect("write lock");
    fs::create_dir_all(consumer.join(".mdkg/design")).expect("design");
    fs::write(
        consumer.join(".mdkg/design/edd-0192f3a4-0000-7000-8000-000000000002-ext.md"),
        format!(
            "---\nid: edd-0192f3a4-0000-7000-8000-000000000002\ntype: edd\ntitle: External Spec\ntags: []\ncreated: 2026-10-18\nupdated: 2026-10-19\nx-mdkg.source.name: ext\nx-mdkg.source.path: spec.md\nx-mdkg.source.digest: {src_digest}\n---\n# Overview\n\nWrapper.\n"
        ),
    )
    .expect("wrapper");
    git(&consumer, &xdg, &["add", "."]);
    git(&consumer, &xdg, &["commit", "-q", "-m", "consumer"]);

    let sources_cache = consumer.join(".git/mdkg/sources");
    assert!(!sources_cache.exists());
    let (code, out) = run_json(&consumer, &xdg, &["validate"], &[]);
    assert_eq!(code, 0, "{out}");
    assert!(
        !sources_cache.exists(),
        "validate must not populate .git/mdkg/sources cache"
    );
    let (code, out) = run_json(&consumer, &xdg, &["doctor"], &[]);
    assert_eq!(code, 0, "{out}");
    assert!(
        !sources_cache.exists(),
        "doctor must not populate .git/mdkg/sources cache"
    );
}

#[test]
fn fix2_named_watch_no_mark_preview_inbox_cold_and_format_write_ro_store() {
    let s = scratch("fix2-watch-format-ro");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    init_git_repo(&repo, &xdg);
    let (code, out) = run_json(&repo, &xdg, &["init", "--work", "shared"], &[]);
    assert_eq!(code, 0, "{out}");
    git(&repo, &xdg, &["add", "."]);
    git(&repo, &xdg, &["commit", "-q", "-m", "graph"]);

    // Seed a current store by sending one message, then verify the
    // store is cold (no -wal/-shm).
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as", "alice", "msg", "send", "--to", "bob", "--kind", "note", "--text", "hi",
        ],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    let mdkg_dir = repo.join(".git/mdkg");
    let db = mdkg_dir.join("coord.sqlite");
    let wal = mdkg_dir.join("coord.sqlite-wal");
    let shm = mdkg_dir.join("coord.sqlite-shm");
    assert!(db.is_file());
    assert!(!wal.exists() && !shm.exists(), "store should be cold");

    // 1. preview inbox query (`--no-mark --no-reminders --lease-requests`)
    // on a cold current store creates ZERO `-wal`/`-shm` sidecars!
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as",
            "bob",
            "msg",
            "inbox",
            "--no-mark",
            "--no-reminders",
            "--lease-requests",
        ],
        &[],
    );
    assert_eq!(code, 0, "preview inbox must succeed: {out}");
    assert!(
        !wal.exists() && !shm.exists(),
        "preview inbox must not create -wal/-shm on a cold current store"
    );

    // 1b. a stray `-journal` beside a cold WAL-mode store must fail
    // with a typed recovery refusal and create ZERO `-wal`/`-shm` sidecars!
    let stray_journal = mdkg_dir.join("coord.sqlite-journal");
    fs::write(&stray_journal, b"stray").expect("stray journal");
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as",
            "bob",
            "msg",
            "inbox",
            "--no-mark",
            "--no-reminders",
            "--lease-requests",
        ],
        &[],
    );
    fs::remove_file(&stray_journal).expect("remove stray journal");
    assert_ne!(
        code, 0,
        "stray -journal beside cold WAL store must be refused: {out}"
    );
    assert!(
        !wal.exists() && !shm.exists(),
        "stray -journal refusal must not create -wal/-shm sidecars"
    );

    // 2. named watch with `--no-mark` (`msg wait --watch w1 --no-mark --timeout 0`)
    // opens a policy-checked writer to acquire its watch lease (returns wait_timeout,
    // NOT a SQLITE_READONLY write failure) and does not mark the message shown.
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as",
            "alice",
            "msg",
            "wait",
            "--watch",
            "w1",
            "--no-mark",
            "--timeout",
            "0",
        ],
        &[],
    );
    assert_ne!(code, 0);
    let diag_code = out["diagnostics"][0]["code"].as_str().unwrap_or("");
    assert_eq!(
        diag_code, "msg.wait_timeout",
        "named watch --no-mark must acquire watch lease and time out cleanly: {out}"
    );
    let (code, out) = run_json(
        &repo,
        &xdg,
        &["--as", "alice", "msg", "wait", "--watch", "w1", "--done"],
        &[],
    );
    assert_eq!(code, 0, "completing named watch: {out}");

    // 3. `format --write` on an ordinary tracked file succeeds even
    // when a current store is read-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let dec_path = repo.join(".mdkg/core/dec-0192f3a4-0000-7000-8000-000000000088-ro.md");
        fs::create_dir_all(dec_path.parent().expect("parent")).expect("mkdir");
        fs::write(
            &dec_path,
            "---\ntitle: Ro Store\nid: dec-0192f3a4-0000-7000-8000-000000000088\ntype: dec\nstatus: accepted\ncreated: 2026-10-18\nupdated: 2026-10-19\n---\n# Overview\n\nBody.\n",
        )
        .expect("dec");
        let db_orig = fs::metadata(&db).expect("db meta").permissions();
        let dir_orig = fs::metadata(&mdkg_dir).expect("dir meta").permissions();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o444)).expect("ro db");
        fs::set_permissions(&mdkg_dir, fs::Permissions::from_mode(0o555)).expect("ro dir");

        let (code, out) = run_json(&repo, &xdg, &["format", "--write"], &[]);

        // Always restore permissions before asserting so scratch cleanup succeeds.
        fs::set_permissions(&mdkg_dir, dir_orig).expect("restore dir");
        fs::set_permissions(&db, db_orig).expect("restore db");

        assert_eq!(
            code, 0,
            "format --write on ordinary tracked file must work with readable-only current store: {out}"
        );
        let formatted = fs::read_to_string(&dec_path).expect("formatted");
        assert!(
            formatted.starts_with("---\nid: dec-0192f3a4-0000-7000-8000-000000000088\n"),
            "file should be canonically formatted:\n{formatted}"
        );

        // 4. `format --write` on a store with a recoverable lone WAL
        // (`-wal` without `-shm`) routes through the policy-checked writer to
        // recover cleanly instead of failing in the read-only lease view.
        fs::write(
            &dec_path,
            "---\ntitle: Lone Wal\nid: dec-0192f3a4-0000-7000-8000-000000000088\ntype: dec\nstatus: accepted\ncreated: 2026-10-18\nupdated: 2026-10-19\n---\n# Overview\n\nBody.\n",
        )
        .expect("dec lone wal");
        fs::write(&wal, b"").expect("lone 0B wal");
        assert!(wal.exists() && !shm.exists());
        let (code, out) = run_json(&repo, &xdg, &["format", "--write"], &[]);
        assert_eq!(
            code, 0,
            "format --write must recover a lone WAL cleanly: {out}"
        );
        let formatted = fs::read_to_string(&dec_path).expect("formatted lone wal");
        assert!(
            formatted.starts_with("---\nid: dec-0192f3a4-0000-7000-8000-000000000088\n"),
            "file should be canonically formatted after lone-WAL recovery:\n{formatted}"
        );
    }
}

#[test]
fn fix2_migrate_rollback_damaged_bodies_and_autocrlf_plan_out() {
    let s = scratch("fix2-migrate-rollback-crlf");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("legacy");
    build_legacy_06_repo(&repo, &xdg, true);

    // Enable core.autocrlf=true, core.safecrlf=warn, and `* text=auto` in
    // `.gitattributes` to exercise line-ending isolation in `git diff --no-index`.
    fs::write(repo.join(".gitattributes"), "* text=auto\n").expect("gitattributes");
    fs::write(
        repo.join("AGENTS.md"),
        b"--- front\r\n+++ header-like\r\nRun `mdkg task start task-1`.\r\n",
    )
    .expect("crlf agents");
    git(&repo, &xdg, &["config", "core.autocrlf", "true"]);
    git(&repo, &xdg, &["config", "core.safecrlf", "warn"]);
    git(&repo, &xdg, &["add", "."]);
    git(
        &repo,
        &xdg,
        &["commit", "-q", "-m", "add crlf and gitattributes"],
    );

    // A nested --plan-out inside the repo checkout must be refused
    // BEFORE creating any parent directories inside the checkout.
    let inside_out = repo.join("nested/inside-plan-out");
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "migrate",
            "--dry-run",
            "--plan-out",
            inside_out.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_ne!(code, 0, "--plan-out inside checkout must be refused: {out}");
    assert!(
        !repo.join("nested").exists(),
        "rejected nested --plan-out must not create parent dirs inside checkout"
    );

    // --plan-out outside the checkout succeeds even under
    // core.autocrlf=true + core.safecrlf=warn + `* text=auto`, preserving CRLF.
    let outside_out = s.0.join("outside-plan-out");
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "migrate",
            "--dry-run",
            "--plan-out",
            outside_out.to_str().expect("utf-8"),
        ],
        &[],
    );
    assert_eq!(code, 0, "autocrlf --plan-out must succeed: {out}");
    let plan_hash = out["data"]["plan"].as_str().expect("hash").to_string();
    let patch_bytes = fs::read(outside_out.join("rewrite-refs.patch")).expect("patch");
    assert!(
        patch_bytes.windows(2).any(|w| w == b"\r\n"),
        "CRLF must be preserved even under core.autocrlf=true and * text=auto"
    );
    git(
        &repo,
        &xdg,
        &[
            "-c",
            "core.autocrlf=false",
            "apply",
            "--check",
            outside_out
                .join("rewrite-refs.patch")
                .to_str()
                .expect("utf-8"),
        ],
    );

    // Apply the migration, then test BOTH a missing `contents` key AND
    // a non-string entry in `contents` (leaving the hashed `plan` summary
    // intact): `status` must warn without failing, and `rollback` must succeed!
    let (code, out) = run_json(&repo, &xdg, &["migrate", "--apply", &plan_hash], &[]);
    assert_eq!(code, 0, "migrate --apply: {out}");
    let plan_file = PathBuf::from(out["data"]["plan_file"].as_str().expect("plan_file"));
    let orig_stored: Value =
        serde_json::from_slice(&fs::read(&plan_file).expect("read stored plan")).expect("json");

    // Case 1: non-string entry in `contents`.
    let mut non_string = orig_stored.clone();
    non_string["contents"] = serde_json::json!({".mdkg/config.json": 12345});
    fs::write(
        &plan_file,
        serde_json::to_vec(&non_string).expect("encode non-string plan"),
    )
    .expect("write non-string plan");
    let (code, out) = run_json(&repo, &xdg, &["migrate", "--status"], &[]);
    assert_eq!(
        code, 0,
        "migrate --status must tolerate non-string contents entry: {out}"
    );
    assert!(
        out["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| {
                d["severity"] == "warning"
                    && d["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains("stored plan body damage")
            }),
        "status must warn about non-string body: {out}"
    );

    // Case 2: missing `contents` field entirely.
    let mut missing_contents = orig_stored.clone();
    missing_contents
        .as_object_mut()
        .expect("obj")
        .remove("contents");
    fs::write(
        &plan_file,
        serde_json::to_vec(&missing_contents).expect("encode missing-contents plan"),
    )
    .expect("write missing-contents plan");
    let (code, out) = run_json(&repo, &xdg, &["migrate", "--status"], &[]);
    assert_eq!(
        code, 0,
        "migrate --status must tolerate missing contents key: {out}"
    );
    assert!(
        out["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| {
                d["severity"] == "warning"
                    && d["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains("missing stored contents table")
            }),
        "status must warn about missing contents table: {out}"
    );

    // Case 3: out-of-range JSON number (`1e400`) inside `contents` must
    // NOT prevent `--status` or `--rollback` from loading the hashed `plan` summary.
    let plan_only_json = serde_json::to_string(&orig_stored["plan"]).expect("plan json");
    let overflow_json = format!(
        "{{\"hash\":{},\"plan\":{plan_only_json},\"contents\":{{\".mdkg/config.json\":1e400}}}}",
        serde_json::to_string(&plan_hash).expect("hash json")
    );
    fs::write(&plan_file, overflow_json.as_bytes()).expect("write overflow contents plan");
    let (code, out) = run_json(&repo, &xdg, &["migrate", "--status"], &[]);
    assert_eq!(
        code, 0,
        "migrate --status must tolerate 1e400 overflow in contents: {out}"
    );
    assert!(
        out["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| {
                d["severity"] == "warning"
                    && d["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains("stored plan body damage")
            }),
        "status must warn about unreadable contents table: {out}"
    );

    let (code, out) = run_json(&repo, &xdg, &["migrate", "--rollback"], &[]);
    assert_eq!(
        code, 0,
        "migrate --rollback must succeed even when contents contains 1e400: {out}"
    );
}

#[test]
fn fix2_ref_doctor_local_task_and_colon_diverged_checkout() {
    let s = scratch("fix2-ref-local-colon");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");

    // 1. Ref-mode repo with `work.location: "local"` — a clone-local
    // active task missing required EARS sections must fail `doctor` just like `validate`.
    let bare = s.0.join("origin.git");
    git(
        &s.0,
        &xdg,
        &["init", "-q", "--bare", bare.to_str().expect("utf-8")],
    );
    let ref_repo = s.0.join("ref-local");
    init_git_repo(&ref_repo, &xdg);
    let (code, out) = run_json(&ref_repo, &xdg, &["init", "--graph-only"], &[]);
    assert_eq!(code, 0, "{out}");
    git(&ref_repo, &xdg, &["add", "."]);
    git(&ref_repo, &xdg, &["commit", "-q", "-m", "graph"]);
    git(
        &ref_repo,
        &xdg,
        &["remote", "add", "origin", bare.to_str().expect("utf-8")],
    );
    let (code, out) = run_json(&ref_repo, &xdg, &["install", "--setup", "personal"], &[]);
    assert_eq!(code, 0, "{out}");

    let local_work = ref_repo.join(".git/mdkg/work/root");
    fs::create_dir_all(&local_work).expect("local work");
    fs::write(
        local_work.join("task-0192f3a4-0000-7000-8000-000000000077-localbad.md"),
        "---\nid: task-0192f3a4-0000-7000-8000-000000000077\ntype: task\ntitle: Local Missing EARS\nstatus: todo\npriority: 1\ntags: []\ncreated: 2026-10-18\nupdated: 2026-10-19\n---\n# Overview\n\nMissing EARS sections.\n",
    )
    .expect("write local bad task");

    let (val_code, val_out) = run_json(&ref_repo, &xdg, &["validate"], &[]);
    assert_ne!(
        val_code, 0,
        "validate must reject local bad task: {val_out}"
    );
    let (doc_code, doc_out) = run_json(&ref_repo, &xdg, &["doctor"], &[]);
    assert_ne!(
        doc_code, 0,
        "ref-mode doctor must also reject clone-local active task errors: {doc_out}"
    );
    let graph_chk = doc_out["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "graph")
        .expect("graph check");
    assert_eq!(graph_chk["status"], "error", "{graph_chk}");

    // 2. Diverged registered graph checkout inside a directory whose
    // path contains `:` must still report divergence (`graph_worktree` warning)
    // without writing loose objects into `.git/objects`.
    let colon_repo = s.0.join("repo:colon");
    init_git_repo(&colon_repo, &xdg);
    let (code, out) = run_json(
        &colon_repo,
        &xdg,
        &["init", "--work", "shared", "--graph-only"],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    git(&colon_repo, &xdg, &["add", "."]);
    git(&colon_repo, &xdg, &["commit", "-q", "-m", "graph"]);
    let (code, out) = run_json(&colon_repo, &xdg, &["install"], &[]);
    assert_eq!(code, 0, "{out}");
    let graph_wt = colon_repo.join(".worktrees/graph");
    fs::write(graph_wt.join(".mdkg/note.txt"), "same\n").expect("note");
    git(&graph_wt, &xdg, &["add", ".mdkg/note.txt"]);
    git(&graph_wt, &xdg, &["commit", "-q", "-m", "graph commit"]);
    fs::write(colon_repo.join(".mdkg/note.txt"), "same\n").expect("note main");
    git(&colon_repo, &xdg, &["add", ".mdkg/note.txt"]);
    git(
        &colon_repo,
        &xdg,
        &["commit", "-q", "-m", "squash-equivalent on main"],
    );

    let obj_before = dir_files(&colon_repo.join(".git/objects"));
    let (code, out) = run_json(&colon_repo, &xdg, &["doctor"], &[]);
    assert_eq!(code, 0, "{out}");
    let wt_chk = out["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "graph_worktree")
        .expect("graph_worktree check");
    assert_eq!(
        wt_chk["status"], "warning",
        "colon path must not suppress diverged graph_worktree warning: {wt_chk}"
    );
    assert_eq!(
        dir_files(&colon_repo.join(".git/objects")),
        obj_before,
        "doctor on colon-path diverged checkout must not add loose git objects"
    );
}

/// A ref-mode graph whose last write was left pending: its intent and
/// `refs/mdkg/pending/<id>` beside `refs/heads/mdkg-sync`, as a writer that
/// lost its ref lock leaves them. Returns the repository.
fn ref_repo_with_pending_write(s: &Scratch, xdg: &Path) -> PathBuf {
    let repo = s.0.join("main");
    init_git_repo(&repo, xdg);
    let (code, out) = run_json(&repo, xdg, &["init", "--work", "shared"], &[]);
    assert_eq!(code, 0, "{out}");
    git(&repo, xdg, &["add", "."]);
    git(&repo, xdg, &["commit", "-q", "-m", "graph"]);
    let remote = s.0.join("origin.git");
    git(
        &s.0,
        xdg,
        &["init", "-q", "--bare", remote.to_str().expect("utf-8")],
    );
    git(
        &repo,
        xdg,
        &["remote", "add", "origin", remote.to_str().expect("utf-8")],
    );
    let (code, out) = run_json(&repo, xdg, &["install", "--setup", "personal"], &[]);
    assert_eq!(code, 0, "{out}");
    let lock = repo.join(".git/refs/heads/mdkg-sync.lock");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .expect("create ref lock");
    let (code, out) = run_json(
        &repo,
        xdg,
        &[
            "--as",
            "auditor",
            "config",
            "set",
            "coordination.messages.ack_grace_days",
            "1",
        ],
        &[],
    );
    fs::remove_file(&lock).expect("remove ref lock");
    assert_ne!(code, 0, "blocked config set must fail: {out}");
    let refs = git(
        &repo,
        xdg,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    assert!(
        refs.contains("refs/mdkg/pending/"),
        "no pending ref: {refs}"
    );
    assert_eq!(
        dir_files(&repo.join(".git/mdkg/graph/intents")).len(),
        1,
        "must have 1 pending intent: {out}"
    );
    repo
}

/// The tip `refs/mdkg/pending/<id>` names, and `refs/heads/mdkg-sync`'s.
fn pending_and_sync(repo: &Path, xdg: &Path) -> (Option<String>, String) {
    let refs = git(
        repo,
        xdg,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    let tip = |prefix: &str| {
        refs.lines()
            .find(|l| l.starts_with(prefix))
            .and_then(|l| l.split(' ').nth(1))
            .map(str::to_owned)
    };
    (
        tip("refs/mdkg/pending/"),
        tip("refs/heads/mdkg-sync ").expect("mdkg-sync"),
    )
}

/// `lease stats` binds the committed graph tip and leaves a pending graph
/// write for a writer. All refs, intents, receipts, the graph cache and
/// every other byte of the repository stay unchanged. Reading a cold
/// store creates neither `-wal` nor `-shm`.
#[test]
fn b1_lease_stats_never_replays_pending_graph_write() {
    let s = scratch("lens3-b1-stats");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = ref_repo_with_pending_write(&s, &xdg);
    let refs = |repo: &Path| {
        git(
            repo,
            &xdg,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    };
    let sides =
        || ["-wal", "-shm"].map(|end| repo.join(format!(".git/mdkg/coord.sqlite{end}")).exists());
    assert_eq!(sides(), [false, false], "fixture starts with a cold store");
    let refs_before = refs(&repo);
    let tree_before = manifest(&repo);
    let (code, out) = run_json(&repo, &xdg, &["lease", "stats", "--since", "1d"], &[]);
    assert_eq!(code, 0, "{out}");
    let warned = out["diagnostics"].as_array().is_some_and(|a| {
        a.iter()
            .any(|d| d["code"] == "graph.intents" && d["severity"] == "warning")
    });
    assert!(
        warned,
        "lease stats must warn that a write awaits replay: {out}"
    );
    assert_eq!(
        refs(&repo),
        refs_before,
        "lease stats moved mdkg-sync or consumed the pending ref"
    );
    let tree_after = manifest(&repo);
    let changed: Vec<_> = tree_before
        .keys()
        .chain(tree_after.keys())
        .filter(|k| tree_before.get(*k) != tree_after.get(*k))
        .collect();
    assert!(changed.is_empty(), "lease stats changed {changed:?}");
    assert_eq!(sides(), [false, false], "lease stats left side files");
}

/// B1's R2 and N1: after a report left it, the next writer still replays
/// the pending graph write: `mdkg-sync` moves to the pending commit, the
/// pending ref and intent go, and a receipt is written.
#[test]
fn b1_writer_still_replays_pending_graph_write_after_report() {
    let s = scratch("lens3-b1-writer");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = ref_repo_with_pending_write(&s, &xdg);
    let (pending, sync_before) = pending_and_sync(&repo, &xdg);
    let pending = pending.expect("pending ref");
    assert_ne!(pending, sync_before);
    let receipts = repo.join(".git/mdkg/graph/receipts");
    let receipts_before = dir_files(&receipts);
    let (code, out) = run_json(&repo, &xdg, &["lease", "stats", "--since", "1d"], &[]);
    assert_eq!(code, 0, "{out}");
    // The write is still pending, so the writer below is what replays it.
    assert_eq!(
        pending_and_sync(&repo, &xdg),
        (Some(pending.clone()), sync_before),
        "the report replayed the pending write: {out}"
    );
    let (code, out) = run_json(&repo, &xdg, &["--as", "auditor", "renew"], &[]);
    assert_eq!(code, 0, "{out}");
    let (left, sync_after) = pending_and_sync(&repo, &xdg);
    assert_eq!(left, None, "the writer left the pending ref");
    assert_eq!(
        sync_after, pending,
        "the writer must bring mdkg-sync to the pending write"
    );
    assert!(
        dir_files(&repo.join(".git/mdkg/graph/intents")).is_empty(),
        "the writer left the intent"
    );
    assert_eq!(
        dir_files(&receipts).len(),
        receipts_before.len() + 1,
        "the writer must write the replay's receipt"
    );
}

/// B3's two repositories, each with a cold WAL coordinator holding
/// `auditor`'s `role:orchestrator` lease and a question from `alice`, a
/// committed goal, and a summary in `sum`; `notes` is empty.
struct B3 {
    alpha: PathBuf,
    beta: PathBuf,
    notes: PathBuf,
    sum: PathBuf,
}

impl B3 {
    fn repos(&self) -> [&Path; 2] {
        [&self.alpha, &self.beta]
    }
}

fn b3_repos(s: &Scratch, xdg: &Path) -> B3 {
    fs::create_dir_all(xdg).expect("xdg");
    let fixture = B3 {
        alpha: s.0.join("alpha"),
        beta: s.0.join("beta"),
        notes: s.0.join("notes"),
        sum: s.0.join("sum"),
    };
    fs::create_dir_all(&fixture.notes).expect("notes");
    fs::create_dir_all(&fixture.sum).expect("summaries");
    for repo in fixture.repos() {
        init_git_repo(repo, xdg);
        let name = repo.file_name().and_then(|n| n.to_str()).expect("name");
        for (actor, args) in [
            ("auditor", &["init", "--work", "shared"][..]),
            ("auditor", &["new", "goal", "Ship it"]),
        ] {
            let mut full = vec!["--as", actor];
            full.extend_from_slice(args);
            let (code, out) = run_json(repo, xdg, &full, &[]);
            assert_eq!(code, 0, "{out}");
        }
        git(repo, xdg, &["add", "."]);
        git(repo, xdg, &["commit", "-q", "-m", "graph"]);
        for (actor, args) in [
            ("auditor", &["claim", "role:orchestrator"][..]),
            (
                "alice",
                &[
                    "msg", "send", "--to", "auditor", "--kind", "question", "--text", "ready?",
                ],
            ),
        ] {
            let mut full = vec!["--as", actor];
            full.extend_from_slice(args);
            let (code, out) = run_json(repo, xdg, &full, &[]);
            assert_eq!(code, 0, "{out}");
        }
        fs::write(
            fixture.sum.join(format!("{name}.md")),
            format!("# Brief for {name}\n\nWhere it stands.\n"),
        )
        .expect("summary");
    }
    fixture
}

/// One repository's fingerprint: every path's mode and digest (`.git`
/// included), its refs, the store's schema, and which side files exist.
type Fingerprint = (
    BTreeMap<String, (u32, String)>,
    String,
    (String, String),
    [bool; 2],
);

fn fingerprint_of(repo: &Path, xdg: &Path) -> Fingerprint {
    let db = repo.join(".git/mdkg/coord.sqlite");
    (
        manifest(repo),
        git(
            repo,
            xdg,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        ),
        store_schema_immutable(&db),
        ["coord.sqlite-wal", "coord.sqlite-shm"].map(|name| db.with_file_name(name).exists()),
    )
}

#[test]
fn store_read_reports_preserve_cold_wal() {
    let s = short_scratch("reports");
    let xdg = s.0.join("xdg");
    let repo = b3_repos(&s, &xdg).alpha;
    let base = git(&repo, &xdg, &["rev-parse", "HEAD^"]);
    let head = git(&repo, &xdg, &["rev-parse", "HEAD"]);
    let (_, listed) = run_json(&repo, &xdg, &["list"], &[]);
    let goal = listed["data"]["nodes"][0]["id"].as_str().expect("goal");
    b3_ok(
        &repo,
        &xdg,
        "auditor",
        &["events", "wait", "--timeout", "0"],
    );
    let before = fingerprint_of(&repo, &xdg);
    assert_eq!(before.3, [false, false]);
    for args in [
        &["config", "show"][..],
        &["config", "metadata"],
        &["req", "list", "--all"],
        &["pack", goal],
        &["events", "wait", "--timeout", "0"],
        &["events", "wait", "--after", "start", "--timeout", "0"],
        &["msg", "wait", "--no-mark", "--timeout", "0"],
        &["msg", "wait", "--no-mark", "--timeout", "1"],
        &["agents", "events"],
        &["agents", "status", "--no-probe"],
        &["holds", "--actor", "auditor", "role:orchestrator"],
        &["status", "--no-observe"],
        &["queue", "due"],
        &["session", "list"],
        &["main", "receipt", "wave"],
        &["entry", "list", "--all"],
        &["goal", "current"],
        &["msg", "pending"],
        &["msg", "health"],
        &["msg", "stats"],
        &["msg", "decisions"],
        &["verify"],
        &["channel", "list"],
        &["msg", "digest"],
        &[
            "--read-only",
            "holds",
            "--actor",
            "auditor",
            "role:orchestrator",
        ],
        &["--read-only", "queue", "due"],
        &["--read-only", "main", "receipt", "wave"],
        &["--read-only", "verify"],
        &["--read-only", "agents", "events"],
        &["--read-only", "events", "wait", "--timeout", "0"],
        &["--read-only", "msg", "pending"],
        &["--read-only", "msg", "digest"],
        &[
            "--read-only",
            "msg",
            "answered",
            "--ask",
            "request,worker,0",
        ],
        &["--read-only", "channel", "list"],
    ] {
        b3_ok(&repo, &xdg, "auditor", args);
        assert_eq!(fingerprint_of(&repo, &xdg), before, "{args:?}");
    }
    b3_ok(
        &repo,
        &xdg,
        "human:reviewer",
        &[
            "main",
            "wave",
            "wave",
            "--base",
            &base,
            "--head",
            &head,
            "--dry-run",
        ],
    );
    assert_eq!(fingerprint_of(&repo, &xdg), before);
    let (code, out) = run_json(
        &repo,
        &xdg,
        &[
            "--as",
            "worker",
            "msg",
            "wait",
            "--no-mark",
            "--timeout",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 6, "{out}");
    assert!(codes(&out).contains(&"msg.wait_timeout"), "{out}");
    assert_eq!(fingerprint_of(&repo, &xdg), before);

    b3_ok(&repo, &xdg, "auditor", &["main", "observe"]);
    let observed = fingerprint_of(&repo, &xdg);
    for args in [
        &["main", "contains", "--commit", &head][..],
        &["--read-only", "main", "contains", "--commit", &head],
    ] {
        b3_ok(&repo, &xdg, "auditor", args);
        assert_eq!(fingerprint_of(&repo, &xdg), observed);
    }
}

#[test]
fn store_read_events_wait_arms_only_a_writable_doorbell() {
    let repo = short_scratch("events");
    let xdg = scratch("events-xdg");
    let db = init_mail_wait_repo(&repo.0, &xdg.0);
    git(&repo.0, &xdg.0, &["add", ".mdkg"]);
    git(&repo.0, &xdg.0, &["commit", "-qm", "graph"]);
    drop(mdkg_coord_sqlite::Store::open(&db, 1_000).expect("store"));
    let wake = db.with_file_name("wake");
    let before = fingerprint_of(&repo.0, &xdg.0);
    for strict in [true, false] {
        let mut args = vec!["--as", "worker", "events", "wait", "--timeout", "0"];
        if strict {
            args.push("--read-only");
        }
        let (code, out) = run_json(&repo.0, &xdg.0, &args, &[("MDKG_WAKE", "socket")]);
        assert_eq!(code, 0, "{out}");
        assert_eq!(wake.is_dir(), !strict, "{out}");
        assert_eq!(codes(&out).contains(&"msg.wake_polling"), strict, "{out}");
        if !strict {
            fs::remove_dir(&wake).expect("empty doorbell");
        }
        assert_eq!(fingerprint_of(&repo.0, &xdg.0), before);
    }
}

#[test]
fn store_read_wait_retries_idle_wal() {
    use mdkg_api::{CallInputs, Caller, Code, Kernel, OpenOptions, Options, Request};

    let s = scratch("idle-wait");
    let xdg = s.0.join("xdg");
    let repo = b3_repos(&s, &xdg).alpha;
    let db = repo.join(".git/mdkg/coord.sqlite");
    let op = mdkg_api::find("msg.wait").expect("wait");
    let kernel = Kernel::new(Options::default());
    let graph = kernel
        .open_for(&repo, OpenOptions::default(), op, &CallInputs::default())
        .expect("graph");
    let call = graph
        .call(Caller {
            pid: std::process::id(),
            mark: None,
            actor: Some("worker".into()),
            cwd: Some(repo.clone()),
        })
        .expect("call");
    let before = fingerprint_of(&repo, &xdg);
    assert_eq!(before.3, [false, false]);
    // A second probe on this thread cannot take the held snapshot lock.
    let report = mdkg_coord_sqlite::Store::with_read_only(&db, |_| {
        Ok(call.run(
            op.name,
            &Request {
                op: op.name,
                body: serde_json::json!({"no_mark": true, "timeout": 1}),
            },
        ))
    })
    .expect("snapshot")
    .expect("store");
    let codes: Vec<_> = report.diagnostics.iter().map(|d| d.code).collect();
    assert!(codes.contains(&Code::StoreReadIdleWal), "{report:?}");
    assert!(codes.contains(&Code::MsgWaitTimeout), "{report:?}");
    assert_eq!(fingerprint_of(&repo, &xdg), before);
}

#[test]
fn store_read_pending_status_preserves_cold_wal() {
    let s = scratch("pending-status");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = ref_repo_with_pending_write(&s, &xdg);
    let db = repo.join(".git/mdkg/coord.sqlite");
    if !db.exists() {
        drop(mdkg_coord_sqlite::Store::open(&db, 1_000).expect("seed store"));
    }
    let before = fingerprint_of(&repo, &xdg);
    assert_eq!(before.3, [false, false]);
    let (_, out) = run_json(&repo, &xdg, &["status", "--no-observe"], &[]);
    assert!(codes(&out).contains(&"graph.intents"), "{out}");
    assert_eq!(fingerprint_of(&repo, &xdg), before);
}

#[test]
fn store_read_reports_preserve_missing_and_rollback_stores() {
    let s = scratch("rollback-reports");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    let db = init_mail_wait_repo(&repo, &xdg);
    git(&repo, &xdg, &["add", "."]);
    git(&repo, &xdg, &["commit", "-qm", "graph"]);
    assert!(!db.exists());
    let head = git(&repo, &xdg, &["rev-parse", "HEAD"]);
    let unobserved = || {
        let (code, out) = run_json(&repo, &xdg, &["main", "contains", "--commit", &head], &[]);
        assert_ne!(code, 0, "{out}");
        assert!(codes(&out).contains(&"main.unobserved"), "{out}");
    };
    let missing = manifest(&repo);
    unobserved();
    assert_eq!(manifest(&repo), missing);
    let (code, out) = run_json(&repo, &xdg, &["pack", "--for-message", "missing"], &[]);
    assert_ne!(code, 0, "{out}");
    assert!(codes(&out).contains(&"coord.store_failed"), "{out}");
    assert_eq!(manifest(&repo), missing);
    let (code, out) = run_json(&repo, &xdg, &["--read-only", "msg", "digest"], &[]);
    assert_eq!(code, 1, "{out}");
    assert!(codes(&out).contains(&"store.read_only"), "{out}");
    assert_eq!(manifest(&repo), missing);
    let reports = [&["verify"][..], &["channel", "list"], &["msg", "digest"]];
    for args in reports {
        if args == ["verify"] {
            let (code, out) = run_json(&repo, &xdg, &["--as", "worker", "verify"], &[]);
            assert_ne!(code, 0, "{out}");
            assert!(codes(&out).contains(&"coord.store_failed"), "{out}");
        } else {
            b3_ok(&repo, &xdg, "worker", args);
        }
        assert_eq!(manifest(&repo), missing, "{args:?}");
    }
    b3_ok(&repo, &xdg, "worker", &["msg", "inbox"]);
    rusqlite::Connection::open(&db)
        .expect("store")
        .execute_batch("PRAGMA journal_mode=DELETE")
        .expect("rollback journal");
    assert_eq!(&fs::read(&db).expect("header")[18..20], &[1, 1]);
    let before = fingerprint_of(&repo, &xdg);
    assert_eq!(before.3, [false, false]);
    unobserved();
    assert_eq!(fingerprint_of(&repo, &xdg), before);
    for args in reports {
        b3_ok(&repo, &xdg, "worker", args);
        assert_eq!(fingerprint_of(&repo, &xdg), before, "{args:?}");
    }
}

#[test]
fn store_read_verify_distinguishes_unusable_stores() {
    let s = scratch("verify-files");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    let db = init_mail_wait_repo(&repo, &xdg);
    let refused = |why: &str| {
        let before = manifest(&repo);
        let (code, out) = run_json(&repo, &xdg, &["--as", "worker", "verify"], &[]);
        assert_ne!(code, 0, "{out}");
        assert!(out["diagnostics"].to_string().contains(why), "{out}");
        assert_eq!(manifest(&repo), before);
    };
    fs::write(&db, []).expect("empty store");
    refused("holds no schema");
    fs::remove_file(&db).expect("remove empty store");
    std::os::unix::fs::symlink("unavailable.sqlite", &db).expect("dangling store");
    refused("can't be reached");
}

#[test]
fn store_read_snapshot_uses_folder_actor() {
    let s = scratch("snapshot-actor");
    let xdg = s.0.join("xdg");
    let repo = b3_repos(&s, &xdg).alpha;
    let snapshot = s.0.join("standalone.sqlite");
    for command in ["snapshot", "verify"] {
        let args = ["store", command, snapshot.to_str().expect("path")];
        let (code, out) = run_json(&repo, &xdg, &args, &[]);
        assert_eq!(code, 0, "{out}");
    }
    let (code, copies) = run_json(&repo, &xdg, &["store", "snapshots"], &[]);
    assert_eq!(code, 0, "{copies}");
    assert_eq!(copies["data"]["snapshots"], serde_json::json!([]));

    let reserved = s.0.join("role:worker");
    fs::rename(&repo, &reserved).expect("reserved folder name");
    let destination = s.0.join("refused.sqlite");
    let path = destination.to_str().expect("path");
    let (code, out) = run_json(
        &reserved,
        &xdg,
        &["--as", "", "store", "snapshot", path],
        &[],
    );
    assert_eq!(code, 1, "{out}");
    assert!(codes(&out).contains(&"msg.reserved_actor"), "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .to_string()
            .contains("folder name"),
        "{out}"
    );
    assert!(!destination.exists());
}

#[test]
fn graph_binding_reports_leave_replay_to_renew() {
    let s = scratch("pending-reports");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = ref_repo_with_pending_write(&s, &xdg);
    let (pending, tip) = pending_and_sync(&repo, &xdg);
    let pending = pending.expect("pending write");
    assert_ne!(pending, tip);
    let before = fingerprint_of(&repo, &xdg);
    for args in [
        &["verify"][..],
        &["queue", "list"],
        &["channel", "list"],
        &["room", "list"],
        &["msg", "digest"],
    ] {
        let (code, out) = run_json(&repo, &xdg, args, &[]);
        assert_eq!(fingerprint_of(&repo, &xdg), before, "{args:?}");
        assert_eq!(code, 0, "{args:?}: {out}");
        assert!(codes(&out).contains(&"graph.intents"), "{args:?}: {out}");
    }
    let (code, out) = run_json(&repo, &xdg, &["renew"], &[]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(pending_and_sync(&repo, &xdg), (None, pending));
    assert!(dir_files(&repo.join(".git/mdkg/graph/intents")).is_empty());
}

fn shared_task(repo: &Path, xdg: &Path) -> String {
    fs::create_dir_all(xdg).expect("xdg");
    init_git_repo(repo, xdg);
    let (code, out) = run_json(repo, xdg, &["init", "--work", "shared"], &[]);
    assert_eq!(code, 0, "{out}");
    common::claimable_work_template(repo, "task");
    let (code, task) = run_json(repo, xdg, &["new", "task", "Check the ledger"], &[]);
    assert_eq!(code, 0, "{task}");
    git(repo, xdg, &["add", ".mdkg"]);
    git(repo, xdg, &["commit", "-qm", "graph"]);
    git(repo, xdg, &["checkout", "-qb", "convert"]);
    mdkg_coord_sqlite::Store::open_for_repo(repo, 120_000).expect("seed store");
    task["data"]["node"]["id"]
        .as_str()
        .expect("task")
        .to_owned()
}

#[test]
fn graph_binding_entry_checks_leave_no_locks() {
    let s = scratch("entry-checks");
    let xdg = s.0.join("xdg");
    let repo = s.0.join("repo");
    let task = shared_task(&repo, &xdg);
    let dir = repo.join(".git/mdkg");
    for lock in ["graph-worktree.lock", "graph/lock"] {
        if dir.join(lock).exists() {
            fs::remove_file(dir.join(lock)).expect("clear fixture lock");
        }
    }
    let before = fingerprint_of(&repo, &xdg);
    for check in ["gate", "landing"] {
        let (code, out) = run_json(&repo, &xdg, &["entry", check, &task], &[]);
        assert_eq!(fingerprint_of(&repo, &xdg), before, "{check}");
        assert_eq!(code, 0, "{out}");
        assert_eq!(out["data"]["node"], task);
        assert_eq!(out["data"]["ok"], true);
    }
}

fn assert_upgrade_refusals(repo: &Path, xdg: &Path, commands: &[&[&str]]) {
    let db = repo.join(".git/mdkg/coord.sqlite");
    rusqlite::Connection::open(&db)
        .expect("open store")
        .execute("UPDATE meta SET value = '11' WHERE key = 'schema'", [])
        .expect("newer schema");
    let before = fingerprint_of(repo, xdg);
    for (allow, hold) in [(false, "0"), (true, "0"), (false, "1")] {
        for command in commands {
            let mut args = command.to_vec();
            if allow {
                args.insert(0, "--allow-store-upgrade");
            }
            let (code, out) = run_json(repo, xdg, &args, &[("MDKG_REFUSE_STORE_UPGRADE", hold)]);
            assert_eq!(code, 4, "{args:?}: {out}");
            assert!(codes(&out).contains(&"coord.store_too_new"), "{out}");
            assert_eq!(fingerprint_of(repo, xdg), before, "{args:?}");
        }
    }
    assert_cold_refusals(repo, xdg, commands, "store.upgrade_refused");
}

fn assert_cold_refusals(repo: &Path, xdg: &Path, commands: &[&[&str]], expected: &str) {
    assert_cold_refusals_at(repo, repo, xdg, commands, expected);
}

// Run in the selected worktree but fingerprint the entire repository,
// including the common store and locks shared by all worktrees.
fn assert_cold_refusals_at(
    repo: &Path,
    root: &Path,
    xdg: &Path,
    commands: &[&[&str]],
    expected: &str,
) {
    downgrade_to_cold_schema8(repo);
    for managed in [false, true] {
        if managed {
            fs::write(
                repo.join(".git/mdkg/config.local.json"),
                r#"{"coordination":{"store":{"managed":true}}}"#,
            )
            .expect("managed store");
        }
        let before = fingerprint_of(repo, xdg);
        let policy = [("MDKG_REFUSE_STORE_UPGRADE", if managed { "0" } else { "1" })];
        for args in commands {
            let (code, out) = run_json(root, xdg, args, &policy);
            assert_eq!(code, 4, "{args:?}: {out}");
            assert!(codes(&out).contains(&expected), "{args:?}: {out}");
            assert_eq!(
                fingerprint_of(repo, xdg),
                before,
                "{args:?} managed={managed}"
            );
        }
    }
}

fn fresh_ref_repo(s: &Scratch, xdg: &Path) -> PathBuf {
    fs::create_dir_all(xdg).expect("xdg");
    let repo = s.0.join("repo");
    init_git_repo(&repo, xdg);
    git(
        &repo,
        xdg,
        &["config", "mdkg.graph.ref", "refs/heads/mdkg-sync"],
    );
    let (code, out) = run_json(&repo, xdg, &["init"], &[]);
    assert_eq!(code, 0, "{out}");
    mdkg_coord_sqlite::Store::open_for_repo(&repo, 120_000).expect("seed store");
    repo
}

#[test]
fn graph_binding_interrupted_reports_remove_temporary_graphs() {
    use std::time::{Duration, Instant};

    use rustix::fs::{Mode, OFlags};
    use rustix::process::{Pid, Signal, kill_process};

    let s = scratch("report-cleanup");
    let xdg = s.0.join("xdg");
    let repo = fresh_ref_repo(&s, &xdg);
    let temp = s.0.join("tmp");
    fs::create_dir(&temp).expect("temp");
    let anchor = s.0.join("anchor");
    let made = Command::new("mkfifo").arg(&anchor).status().expect("fifo");
    assert!(made.success());
    let has_graph = || {
        fs::read_dir(&temp).expect("list").flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(mdkg_graph::cache::MATERIALIZED_PREFIX)
        })
    };
    for signal in [Signal::INT, Signal::TERM, Signal::KILL] {
        let mut child = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")), &xdg)
            .arg("--root")
            .arg(&repo)
            .args(["verify", "--json", "--anchor"])
            .arg(&anchor)
            .env("TMPDIR", &temp)
            .spawn()
            .expect("start verify");
        // Hold verify at the anchor read, after it bound the temporary graph.
        let deadline = Instant::now() + Duration::from_secs(10);
        let writer = loop {
            match rustix::fs::open(&anchor, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()) {
                Ok(fd) => break fd,
                Err(rustix::io::Errno::NXIO)
                    if Instant::now() < deadline && child.try_wait().expect("poll").is_none() =>
                {
                    std::thread::yield_now();
                }
                Err(e) => {
                    child.kill().ok();
                    child.wait().ok();
                    panic!("verify did not reach the anchor: {e}");
                }
            }
        };
        assert!(has_graph(), "verify should have bound a temporary graph");
        let before = manifest(&temp);
        mdkg_api::leases::bind::sweep_materialized(&temp);
        assert_eq!(manifest(&temp), before, "paused verify owns its copy");
        let pid = Pid::from_raw(child.id() as i32).expect("pid");
        kill_process(pid, signal).expect("signal verify");
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().expect("exit") {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().ok();
                child.wait().ok();
                panic!("verify did not exit on {signal:?}");
            }
            std::thread::yield_now();
        };
        assert!(!status.success());
        drop(writer);
        if signal == Signal::KILL {
            assert!(has_graph());
            let env = [("TMPDIR", temp.to_str().expect("path"))];
            assert_eq!(run_json(&repo, &xdg, &["version"], &env).0, 0);
            assert_eq!(manifest(&temp), before);
            assert_eq!(run_json(&repo, &xdg, &["format", "--write"], &env).0, 0);
        }
        assert!(!has_graph(), "{signal:?} left a temporary graph");
    }
}

#[path = "lens3_dryrun/sweep.rs"]
mod sweep;

fn uncached_ref_repo(s: &Scratch, xdg: &Path) -> PathBuf {
    let repo = fresh_ref_repo(s, xdg);
    let graph = repo.join(".git/mdkg/graph");
    if graph.join("lock").exists() {
        fs::remove_file(graph.join("lock")).expect("clear fixture lock");
    }
    for path in ["lock", "cache", "cache.json", "intents"] {
        assert!(!graph.join(path).exists(), "{path}");
    }
    repo
}

#[test]
fn graph_binding_refused_renew_leaves_no_cache() {
    let s = scratch("renew-upgrade");
    let xdg = s.0.join("xdg");
    let repo = uncached_ref_repo(&s, &xdg);
    let graph = repo.join(".git/mdkg/graph");
    assert_upgrade_refusals(
        &repo,
        &xdg,
        &[
            &["renew"],
            &["claim", "README.md"],
            &["new", "task", "Check"],
        ],
    );
    let (code, out) = run_json(&repo, &xdg, &["--allow-store-upgrade", "renew"], &[]);
    assert_eq!(code, 0, "{out}");
    assert!(graph.join("cache.json").is_file());
}

#[test]
fn graph_binding_handler_respects_host_upgrade_policy() {
    use mdkg_api::{CallInputs, Code, Kernel, OpenOptions, Options, Transport};

    let s = scratch("host-upgrade");
    let xdg = s.0.join("xdg");
    let repo = fresh_ref_repo(&s, &xdg);
    downgrade_to_cold_schema8(&repo);
    let before = fingerprint_of(&repo, &xdg);
    let kernel = Kernel::new(Options::default());
    let inputs = CallInputs::default();
    let options = OpenOptions::default().allow_store_upgrade(false);
    let op = mdkg_api::find("node.batch").expect("batch operation");
    let graph = kernel.open_for(&repo, options, op, &inputs).expect("graph");
    let error = graph
        .bind_call_files(&inputs, Transport::Library, &mut Vec::new())
        .expect_err("host refused an upgrade");
    assert_eq!(error.code(), Code::CoordStoreUpgradeNeeded);
    assert_eq!(fingerprint_of(&repo, &xdg), before);
}

#[test]
fn graph_binding_refused_new_leaves_no_checkout_lock() {
    let s = scratch("checkout-upgrade");
    let xdg = s.0.join("xdg");
    let repo = s.0.join("repo");
    let graph = registered_skills_checkout(&repo, &xdg);
    downgrade_to_cold_schema8(&repo);
    let lock = repo.join(".git/mdkg/graph-worktree.lock");
    if lock.exists() {
        fs::remove_file(lock).expect("clear fixture lock");
    }
    let before = fingerprint_of(&repo, &xdg);
    let (code, out) = run_json(
        &graph,
        &xdg,
        &["new", "task", "Check"],
        &[("MDKG_REFUSE_STORE_UPGRADE", "1")],
    );
    assert_eq!(code, 4, "{out}");
    assert!(codes(&out).contains(&"store.upgrade_refused"), "{out}");
    assert_eq!(fingerprint_of(&repo, &xdg), before);
}

#[cfg(unix)]
#[test]
fn graph_binding_renew_reaches_authority_with_unavailable_store() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let s = scratch("renew-unavailable");
    let xdg = s.0.join("xdg");
    let repo = fresh_ref_repo(&s, &xdg);
    let common = repo.join(".git");
    let db = common.join("mdkg/coord.sqlite");
    fs::remove_file(&db).expect("remove fixture store");
    symlink("missing.sqlite", &db).expect("unavailable store");

    // A missing authority executable gives a distinct warning only if
    // renewal tries its authority leg despite the local store failure.
    let folder = xdg.join("mdkg/lease-authority");
    fs::create_dir_all(&folder).expect("authority folder");
    for dir in [xdg.join("mdkg"), folder.clone()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("directory mode");
    }
    let key = Digest::of_bytes(common.as_os_str().as_encoded_bytes());
    let file = folder.join(format!("{}.json", key.hex()));
    let record = serde_json::json!({
        "common_dir": common, "command": [s.0.join("missing-program")], "timeout_ms": 1000
    });
    fs::write(&file, record.to_string()).expect("authority record");
    fs::set_permissions(file, fs::Permissions::from_mode(0o600)).expect("record mode");
    for switch in ["0", "1"] {
        let policy = [("MDKG_REFUSE_STORE_UPGRADE", switch)];
        let (code, out) = run_json(&repo, &xdg, &["renew"], &policy);
        assert_eq!(code, 4, "{out}");
        assert!(codes(&out).contains(&"coord.store_failed"), "{out}");
        let diagnostics = out["diagnostics"].as_array().expect("diagnostics");
        assert!(
            diagnostics
                .iter()
                .any(|d| { d["code"] == "coord.authority_failed" && d["severity"] == "warning" }),
            "{out}"
        );
    }
}

#[test]
fn graph_binding_refused_localize_leaves_no_journal() {
    let s = scratch("localize-upgrade");
    let xdg = s.0.join("xdg");
    let repo = s.0.join("repo");
    let task = shared_task(&repo, &xdg);
    let (code, out) = run_json(&repo, &xdg, &["work", "localize", "--dry-run"], &[]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["nodes"][0]["id"], task);
    let plan = out["data"]["plan"].as_str().expect("plan");
    let work = Path::new(out["data"]["local_work"].as_str().expect("local work"));
    assert!(!work.join(".mdkg-new.lock").exists());
    assert!(!repo.join(".git/mdkg/localize").exists());
    let apply = ["work", "localize", "--apply", plan];
    assert_upgrade_refusals(&repo, &xdg, &[&apply]);
    let (code, out) = run_json(
        &repo,
        &xdg,
        &["--allow-store-upgrade", "work", "localize", "--apply", plan],
        &[],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["applied"], true, "{out}");
}

/// A preview or report run from `alpha` reads both cold WAL coordinators
/// without creating `-wal` or `-shm`. Both repositories retain their trees,
/// refs, schemas, side files, notes and summaries unchanged. The caller
/// checks the command's output to verify that it read the stores.
fn b3_fingerprint(args: impl FnOnce(&B3) -> Vec<String>) -> Value {
    b3_fingerprint_seeded(|_, _| {}, args)
}

/// [`b3_fingerprint`], with `seed` run on the fixture first (each write
/// closes its store, so the stores start cold again).
fn b3_fingerprint_seeded(
    seed: impl FnOnce(&B3, &Path),
    args: impl FnOnce(&B3) -> Vec<String>,
) -> Value {
    b3_fingerprint_checked(seed, args, true)
}

/// [`b3_fingerprint_seeded`]; `conforms` checks the output against its
/// schema.
fn b3_fingerprint_checked(
    seed: impl FnOnce(&B3, &Path),
    args: impl FnOnce(&B3) -> Vec<String>,
    conforms: bool,
) -> Value {
    let s = scratch("lens3-b3");
    let xdg = s.0.join("xdg");
    let fixture = b3_repos(&s, &xdg);
    seed(&fixture, &xdg);
    let before = fixture.repos().map(|repo| fingerprint_of(repo, &xdg));
    for (repo, (_, _, _, sides)) in fixture.repos().iter().zip(&before) {
        assert_eq!(
            sides,
            &[false, false],
            "{}: fixture starts cold",
            repo.display()
        );
    }
    let others = (manifest(&fixture.notes), manifest(&fixture.sum));
    let args = args(&fixture);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut full = vec!["--as", "auditor"];
    full.extend_from_slice(&args);
    let (code, out) = if conforms {
        run_json(&fixture.alpha, &xdg, &full, &[])
    } else {
        full.push("--json");
        let (code, stdout, stderr) = run_raw(&fixture.alpha, &xdg, &full, &[]);
        let out = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stderr}"));
        (code, out)
    };
    assert_eq!(code, 0, "{out}");
    for (repo, before) in fixture.repos().iter().zip(&before) {
        let after = fingerprint_of(repo, &xdg);
        assert_eq!(
            after.3,
            [false, false],
            "{args:?} left side files in {}",
            repo.display()
        );
        assert_eq!(
            after.1,
            before.1,
            "{args:?} changed refs in {}",
            repo.display()
        );
        assert_eq!(
            after.2,
            before.2,
            "{args:?} changed the schema in {}",
            repo.display()
        );
        let changed: Vec<_> = before
            .0
            .keys()
            .chain(after.0.keys())
            .filter(|path| before.0.get(*path) != after.0.get(*path))
            .collect();
        assert!(
            changed.is_empty(),
            "{args:?} changed {changed:?} in {}",
            repo.display()
        );
    }
    assert_eq!(
        (manifest(&fixture.notes), manifest(&fixture.sum)),
        others,
        "{args:?} changed the notes or summaries"
    );
    out
}

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_owned()).collect()
}

#[test]
fn b3_status_no_observe_reads_a_cold_store_without_side_files() {
    let out = b3_fingerprint(|_| words(&["status", "--no-observe"]));
    let leases = out["data"]["leases"].as_array().expect("leases");
    assert!(
        leases.iter().any(|l| l["scope"] == "role:orchestrator"),
        "status must read the store's leases: {out}"
    );
}

/// `status --no-observe` (the guarded probe's read), and
/// `status` with or without `--no-observe` under `--read-only` (a strict
/// read), refuse a rollback-mode store with a `-wal` and `-shm` pair beside it
/// (what a copy or a partial restore leaves) with the stray pair's own
/// hint, never reading the pair's old frames over the store: the store,
/// the pair and the folder are left byte for byte.
#[test]
fn b3_status_no_observe_refuses_a_stray_wal_pair_beside_a_rollback_store() {
    let s = scratch("lens3-b3-stray");
    let xdg = s.0.join("xdg");
    let fixture = b3_repos(&s, &xdg);
    let db = fixture.alpha.join(".git/mdkg/coord.sqlite");
    let folder = db.parent().expect("store folder").to_path_buf();
    let side = |end: &str| db.with_file_name(format!("coord.sqlite{end}"));
    let stale = |end: &str| s.0.join(format!("stale{end}"));
    {
        // A pair with frames in it, as an open writer leaves it.
        let writer = rusqlite::Connection::open(&db).expect("writer");
        writer
            .execute_batch("CREATE TABLE stale_pages (x TEXT);")
            .expect("write a frame");
        for end in ["-wal", "-shm"] {
            fs::copy(side(end), stale(end)).expect("keep the pair");
        }
    }
    let conn = rusqlite::Connection::open(&db).expect("open");
    conn.execute_batch("PRAGMA journal_mode = DELETE; DROP TABLE stale_pages;")
        .expect("rollback mode");
    drop(conn);
    for end in ["-wal", "-shm"] {
        fs::rename(stale(end), side(end)).expect("leave the pair");
    }
    let before = manifest(&folder);
    for args in [
        &["--as", "auditor", "status", "--no-observe"][..],
        &["--as", "auditor", "--read-only", "status"],
        &["--as", "auditor", "--read-only", "status", "--no-observe"],
    ] {
        let (code, out) = run_json(&fixture.alpha, &xdg, args, &[]);
        assert_ne!(code, 0, "{args:?} must refuse: {out}");
        let diagnostics = out["diagnostics"].as_array().expect("diagnostics");
        assert!(
            diagnostics.iter().any(|d| d["code"] == "coord.store_failed"
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("rollback mode with a -wal or -shm"))
                && d["hint"]
                    .as_str()
                    .is_some_and(|h| h.starts_with("this is not crash recovery"))),
            "{args:?}: {out}"
        );
        assert_eq!(
            manifest(&folder),
            before,
            "{args:?} changed the store folder"
        );
    }
}

#[test]
fn b3_orient_live_reads_a_cold_store_without_side_files() {
    let out = b3_fingerprint(|_| words(&["orient", "--live"]));
    let markdown = out["data"]["markdown"].as_str().expect("markdown");
    assert!(
        markdown.contains("`role:orchestrator` · holder auditor") && markdown.contains("ready?"),
        "orient must read leases and mail: {markdown}"
    );
    assert!(!markdown.contains("unavailable"), "{markdown}");
}

#[test]
fn b3_handover_dry_run_reads_every_destination_without_side_files() {
    let out = b3_fingerprint(|f| {
        let path = |p: &Path| p.to_str().expect("utf-8").to_owned();
        vec![
            "handover".into(),
            "--dry-run".into(),
            "--to".into(),
            "next".into(),
            "--notes".into(),
            path(&f.notes),
            "--repo".into(),
            path(&f.alpha),
            "--repo".into(),
            path(&f.beta),
            path(&f.sum),
        ]
    });
    assert_eq!(out["data"]["dry_run"], true, "{out}");
    let rows = out["data"]["repositories"].as_array().expect("rows");
    assert_eq!(rows.len(), 2, "{out}");
    assert!(
        rows.iter().all(|row| row["role_lease"].is_string()),
        "each destination's role lease must be read: {out}"
    );
}

#[test]
fn b3_lease_stats_reads_a_cold_store_without_side_files() {
    let out = b3_fingerprint(|_| words(&["lease", "stats", "--since", "1d"]));
    assert_eq!(out["ok"], true, "{out}");
    // A cold store read as absent would give no claim at all.
    let claims = out["data"]["claims"].as_u64().expect("claims");
    assert!(claims >= 1, "the store's role claim must be counted: {out}");
    let scopes = out["data"]["scopes"].as_array().expect("scopes");
    assert!(
        scopes.iter().any(|s| s["scope"] == "role:orchestrator"),
        "{out}"
    );
}

/// Runs `mdkg --as <actor> <args> --json` in `repo` to seed a fixture,
/// which must succeed. Its output isn't checked against its schema: the
/// command under test is.
fn b3_ok(repo: &Path, xdg: &Path, actor: &str, args: &[&str]) {
    let mut full = vec!["--as", actor];
    full.extend_from_slice(args);
    full.push("--json");
    let (code, stdout, stderr) = run_raw(repo, xdg, &full, &[]);
    assert_eq!(code, 0, "{args:?}: {stdout}\n{stderr}");
}

const B3_TASK: &str = "task-01920000-0000-7000-8000-0000000000b3";

#[test]
fn b3_queue_list_reads_a_cold_store_without_side_files() {
    // Not checked against its schema: the test's checker
    // (conformance/api-v1/schema.rs) has no `maximum`, which a queued
    // item's `priority` uses, so any listing with an item fails it.
    let out = b3_fingerprint_checked(
        |f, xdg| {
            b3_ok(
                &f.alpha,
                xdg,
                "svc",
                &["session", "boot", "--boot-id", "boot-b3", "--pid", "100"],
            );
            b3_ok(
                &f.alpha,
                xdg,
                "svc",
                &[
                    "queue",
                    "enqueue",
                    "--incarnation",
                    "1",
                    "--key",
                    "b3",
                    "--kind",
                    "review_requested",
                    "--class",
                    "review",
                    "--subject",
                    B3_TASK,
                    "--handler",
                    "rule",
                    "--agent",
                    "l-one",
                ],
            );
        },
        |_| words(&["queue", "list"]),
        false,
    );
    let items = out["data"]["items"].as_array().expect("items");
    assert_eq!(
        items.len(),
        1,
        "the store's queued item must be read: {out}"
    );
    assert_eq!(items[0]["subject"], B3_TASK, "{out}");
}

#[test]
fn b3_msg_list_reads_a_cold_store_without_side_files() {
    // The holder of role:orchestrator lists the mail sent to it.
    let out = b3_fingerprint(|_| words(&["msg", "list"]));
    let messages = out["data"]["messages"].as_array().expect("messages");
    assert!(
        messages.iter().any(|m| m["sender"] == "alice"),
        "alice's question must be read from the store: {out}"
    );
}

#[test]
fn b3_msg_list_mine_reads_a_cold_store_without_side_files() {
    let out = b3_fingerprint_seeded(
        |f, xdg| {
            b3_ok(
                &f.alpha,
                xdg,
                "auditor",
                &[
                    "msg", "send", "--to", "alice", "--kind", "question", "--text", "checked?",
                ],
            );
        },
        |_| words(&["msg", "list", "--mine"]),
    );
    let messages = out["data"]["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1, "auditor's own mail must be read: {out}");
}

/// A roleless preview's authority check reads only the graph,
/// and its destinations' checks read each cold store without side files.
#[test]
fn b3_handover_dry_run_roleless_reads_without_side_files() {
    let out = b3_fingerprint_seeded(
        |f, xdg| {
            for repo in f.repos() {
                fs::create_dir_all(repo.join(".mdkg/agents")).expect("agents");
                fs::write(
                    repo.join(".mdkg/agents/b3-worker.json"),
                    serde_json::json!({
                        "schema": "mdkg.agent.v1",
                        "harness": "codex",
                        "role": "worker",
                        "reports_to": "auditor",
                        "mode": "auto",
                    })
                    .to_string(),
                )
                .expect("agent");
                git(repo, xdg, &["add", ".mdkg"]);
                git(repo, xdg, &["commit", "-q", "-m", "authority"]);
                // Agent classes come from a registered graph checkout.
                b3_ok(repo, xdg, "auditor", &["install"]);
                b3_ok(repo, xdg, "auditor", &["release", "role:orchestrator"]);
            }
        },
        |f| {
            let path = |p: &Path| p.to_str().expect("utf-8").to_owned();
            vec![
                "handover".into(),
                "--dry-run".into(),
                "--roleless".into(),
                "--to".into(),
                "next".into(),
                "--notes".into(),
                path(&f.notes),
                "--repo".into(),
                path(&f.alpha),
                "--repo".into(),
                path(&f.beta),
                path(&f.sum),
            ]
        },
    );
    assert_eq!(out["data"]["dry_run"], true, "{out}");
    let rows = out["data"]["repositories"].as_array().expect("rows");
    assert_eq!(rows.len(), 2, "{out}");
}
