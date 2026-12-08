//! Regression tests for Lens 3 dry-run, preview, migration, doctor, and store
//! upgrade guardrails (2B + 4M):
//! - B1: preview / dry-run commands must never replay pending graph write intents
//!   or move `refs/heads/mdkg-sync`
//! - B2: `batch --dry` and report-only `format` must never upgrade an unmanaged
//!   schema-8 coordinator store
//! - M1: `migrate --dry-run` must write zero files, locks, patches, or loose Git
//!   objects unless `--plan-out` is explicitly passed
//! - M2: legacy 0.6 migration plans must warn on active tasks that will fail
//!   destination 0.7 `validate`
//! - M3: `doctor` graph health check must agree with canonical `validate` errors
//! - M4: managed / `MDKG_REFUSE_STORE_UPGRADE=1` refusals and `doctor --only store`
//!   must not create `-wal` or `-shm` sidecars on cold schema-8 stores

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use mdkg_format::Digest;
use serde_json::Value;

mod common;

struct Scratch(common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

fn scratch(label: &str) -> Scratch {
    Scratch(common::temp::dir(label).canonical())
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

/// Complete path -> digest/dir manifest of a directory tree (including `.git/`,
/// sidecars, loose Git objects, intents, receipts, locks, and backups).
fn manifest(root: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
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
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).expect("read_link");
                out.insert(rel, format!("link:{}", target.display()));
            } else if meta.is_dir() {
                out.insert(rel, "dir".to_string());
                walk(base, &path, out);
            } else {
                let bytes = fs::read(&path).expect("read");
                out.insert(rel, Digest::of_bytes(&bytes).to_string());
            }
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
        let body = &reply["result"]["structuredContent"];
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
    // recoverable journal (Opus R2-4).
    fs::write(repo.join("README.md"), "# Ahead on main\n").expect("readme");
    git(&repo, &xdg, &["add", "README.md"]);
    git(&repo, &xdg, &["commit", "-q", "-m", "advance main"]);

    let dirty_before = fs::read(&cfg_path).expect("dirty before");
    // Sol m2: `agents up auditor --once --dry-run` must surface the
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

    // Sol R2-4: `install --dry-run` from the primary checkout `&repo` with hooks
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

    // Opus m4: When a live writer actually holds an existing `graph-worktree.lock`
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

    // Opus m4 (clean checkout): even when the checkout has no dirty files yet,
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
        assert_eq!(store_schema_immutable(&db_b), ("9".into(), "5".into()));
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

    // Seed a current schema-9 store by sending one message, then verify the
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

    // 1. Sol M1: preview inbox query (`--no-mark --no-reminders --lease-requests`)
    // on a cold current schema-9 store creates ZERO `-wal`/`-shm` sidecars!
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

    // 1b. Sol M1: a stray `-journal` beside a cold WAL-mode store must fail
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

    // 2. Sol M2: named watch with `--no-mark` (`msg wait --watch w1 --no-mark --timeout 0`)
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

    // 3. Sol M9: `format --write` on an ordinary tracked file succeeds even
    // when a current schema-9 store is readable-only (unwritable).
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

        // 4. Sol New-1: `format --write` on a store with a recoverable lone WAL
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
    // `.gitattributes` to exercise Opus R2-2 isolation in `git diff --no-index`.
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

    // Opus R2-7: nested --plan-out inside the repo checkout must be refused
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

    // Opus R2-2 + Sol M5: --plan-out outside the checkout succeeds even under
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

    // Sol M7: Apply the migration, then test BOTH a missing `contents` key AND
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

    // Case 3 (Sol M7): out-of-range JSON number (`1e400`) inside `contents` must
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

    // 1. Sol M8: Ref-mode repo with `work.location: "local"` — a clone-local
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

    // 2. Sol m4: Diverged registered graph checkout inside a directory whose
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
