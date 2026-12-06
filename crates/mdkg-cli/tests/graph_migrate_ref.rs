//! End-to-end CLI tests for `mdkg graph migrate-ref`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const GRAPH: &str = "refs/heads/mdkg-sync";
const LEGACY_GRAPH: &str = "refs/heads/mdkg-graph";

struct Scratch(common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

impl Scratch {
    fn new(label: &str) -> Self {
        let dir = common::temp::dir(label).canonical();
        fs::create_dir_all(dir.join("home")).expect("home");
        fs::create_dir_all(dir.join("repo")).expect("repo");
        Self(dir)
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env("HOME", self.0.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {} failed:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn mdkg(&self, dir: &Path, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        common::without_launcher_env(&mut cmd)
            .current_dir(dir)
            .env("HOME", self.0.join("home"))
            .env("XDG_CONFIG_HOME", self.0.join("home/.config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args);
        cmd.output().expect("run mdkg")
    }

    fn init_legacy_ref_repo(&self) -> (String, String) {
        let repo = self.repo();
        self.git(&repo, &["init", "-b", "main"]);
        self.git(&repo, &["config", "user.name", "Test"]);
        self.git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("README.md"), "hi\n").expect("readme");
        self.git(&repo, &["add", "README.md"]);
        self.git(&repo, &["commit", "-m", "init"]);

        let graph_id = "01941234-5678-7abc-8def-0123456789ab".to_owned();
        self.git(&repo, &["checkout", "--orphan", "mdkg-graph"]);
        self.git(&repo, &["rm", "-rf", "--ignore-unmatch", "."]);
        fs::create_dir_all(repo.join(".mdkg")).expect("mkdir .mdkg");
        fs::write(
            repo.join(".mdkg/config.json"),
            format!(
                "{{\"schema_version\":3,\"format_version\":\"0.7\",\"graph_id\":\"{graph_id}\"}}\n"
            ),
        )
        .expect("config");
        self.git(&repo, &["add", ".mdkg/config.json"]);
        self.git(&repo, &["commit", "-m", "graph init"]);
        let oid = self.git(&repo, &["rev-parse", "HEAD"]);
        self.git(&repo, &["checkout", "main"]);

        self.git(
            &repo,
            &["config", "--local", "mdkg.mainRef", "refs/heads/main"],
        );
        self.git(
            &repo,
            &["config", "--local", "mdkg.graph.ref", LEGACY_GRAPH],
        );
        self.git(
            &repo,
            &[
                "config",
                "--local",
                &format!("mdkg.graph.{graph_id}.ref"),
                LEGACY_GRAPH,
            ],
        );
        (graph_id, oid)
    }
}

#[test]
fn cli_graph_migrate_ref_dry_run_and_apply_json() {
    let s = Scratch::new("cli-migrate-ref");
    let (_, oid) = s.init_legacy_ref_repo();
    let repo = s.repo();

    // --dry-run --json
    let out = s.mdkg(&repo, &["graph", "migrate-ref", "--dry-run", "--json"]);
    assert!(
        out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(body["schema"], "mdkg.graph.migrate-ref.v1");
    assert_eq!(body["data"]["dry_run"], true);
    assert_eq!(body["data"]["migrated"], false);
    assert_eq!(body["data"]["from"], LEGACY_GRAPH);
    assert_eq!(body["data"]["to"], GRAPH);
    assert_eq!(body["data"]["oid"], oid);

    // Real migration
    let out = s.mdkg(&repo, &["graph", "migrate-ref", "--json"]);
    assert!(
        out.status.success(),
        "migrate-ref failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(body["data"]["migrated"], true);
    assert_eq!(body["data"]["already_migrated"], false);
    assert_eq!(body["data"]["to"], GRAPH);
    assert_eq!(
        s.git(&repo, &["config", "--local", "--get", "mdkg.graph.ref"]),
        GRAPH
    );
    assert_eq!(s.git(&repo, &["rev-parse", GRAPH]), oid);

    // Already migrated no-op
    let out = s.mdkg(&repo, &["graph", "migrate-ref", "--json"]);
    assert!(out.status.success());
    let body: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(body["data"]["migrated"], false);
    assert_eq!(body["data"]["already_migrated"], true);

    // Doctor is happy after migration
    let doc = s.mdkg(&repo, &["doctor", "--json"]);
    assert!(
        doc.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doc.stdout)
    );
}

#[test]
fn cli_graph_migrate_ref_recovers_interrupted_journal_end_to_end() {
    // F1 + F12: CLI startup must NOT block `mdkg graph migrate-ref` when
    // `migrating-ref.json` exists, while normal commands emit `graph.migrating_ref`.
    let s = Scratch::new("cli-migrate-ref-recover");
    let (graph_id, oid) = s.init_legacy_ref_repo();
    let repo = s.repo();
    let common = fs::canonicalize(repo.join(".git")).expect("common");

    // Simulate crash after Step 1 (journal written + target ref created at exact oid).
    s.git(&repo, &["update-ref", GRAPH, &oid]);
    let graph_dir = common.join("mdkg/graph");
    fs::create_dir_all(&graph_dir).expect("mkdir graph dir");
    let journal = serde_json::json!({
        "version": 1,
        "mode": "ref",
        "from": LEGACY_GRAPH,
        "to": GRAPH,
        "oid": oid,
        "config": [
            {
                "key": format!("mdkg.graph.{graph_id}.ref"),
                "old": LEGACY_GRAPH,
                "new": GRAPH
            },
            {
                "key": "mdkg.graph.ref",
                "old": LEGACY_GRAPH,
                "new": GRAPH
            }
        ],
        "worktree_admin": null,
        "symbolic_head": null,
        "pin_remote_ref": null
    });
    fs::write(
        graph_dir.join("migrating-ref.json"),
        serde_json::to_vec_pretty(&journal).expect("json"),
    )
    .expect("write journal");

    // Normal CLI command fails closed with registered code `graph.migrating_ref`.
    let status = s.mdkg(&repo, &["status", "--json"]);
    assert!(!status.status.success());
    let status_body: Value = serde_json::from_slice(&status.stdout).expect("status json");
    assert_eq!(status_body["diagnostics"][0]["code"], "graph.migrating_ref");

    // `mdkg graph migrate-ref --json` succeeds through the real CLI and finishes replay!
    let resumed = s.mdkg(&repo, &["graph", "migrate-ref", "--json"]);
    assert!(
        resumed.status.success(),
        "CLI replay failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr)
    );
    let body: Value = serde_json::from_slice(&resumed.stdout).expect("json");
    assert_eq!(body["data"]["migrated"], true);
    assert_eq!(body["data"]["replayed"], true);
    assert_eq!(body["data"]["to"], GRAPH);
    assert!(!graph_dir.join("migrating-ref.json").exists());
    assert_eq!(
        s.git(&repo, &["config", "--local", "--get", "mdkg.graph.ref"]),
        GRAPH
    );
}

#[test]
fn cli_graph_migrate_ref_dry_run_creates_zero_cache_intent_or_wal_side_effects() {
    // F2: CLI --dry-run must bypass graph ref binding (zero cache/lock creation,
    // zero intent replay) and never create SQLite -wal/-shm side files.
    let s = Scratch::new("cli-migrate-ref-dryrun-pure");
    let (_, oid) = s.init_legacy_ref_repo();
    let repo = s.repo();
    let common = fs::canonicalize(repo.join(".git")).expect("common");

    // 1. Empty cache: `<common>/mdkg` does not exist; --dry-run must create nothing.
    assert!(!common.join("mdkg").exists());
    let dry = s.mdkg(&repo, &["graph", "migrate-ref", "--dry-run", "--json"]);
    assert!(
        dry.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry.stdout)
    );
    assert!(
        !common.join("mdkg").exists(),
        "--dry-run must not create <common>/mdkg cache or lock files"
    );

    // 2. Pending intent: --dry-run must NOT replay it and must refuse cleanly.
    let intents_dir = common.join("mdkg/graph/intents");
    fs::create_dir_all(&intents_dir).expect("mkdir intents");
    fs::write(
        intents_dir.join("01941234-5678-7000-8000-000000000001.json"),
        b"{}",
    )
    .expect("write intent");
    let refused = s.mdkg(&repo, &["graph", "migrate-ref", "--dry-run", "--json"]);
    assert!(!refused.status.success());
    assert!(
        intents_dir
            .join("01941234-5678-7000-8000-000000000001.json")
            .exists()
    );
    assert_eq!(s.git(&repo, &["rev-parse", LEGACY_GRAPH]), oid);
    fs::remove_dir_all(common.join("mdkg")).expect("clean mdkg");

    // 3. Idle WAL store (no -wal/-shm): --dry-run must create ZERO -wal/-shm files,
    // succeed returning the plan (F13), and warn with `store.read_idle_wal`.
    let store_path = mdkg_coord_sqlite::git::store_in(&common);
    fs::create_dir_all(store_path.parent().expect("parent")).expect("mkdir");
    let store = mdkg_coord_sqlite::Store::open(&store_path, 60_000).expect("open store");
    drop(store);
    assert!(store_path.exists());
    let mut wal = store_path.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    let mut shm = store_path.as_os_str().to_owned();
    shm.push("-shm");
    let shm = PathBuf::from(shm);
    assert!(!wal.exists() && !shm.exists());

    let wal_dry = s.mdkg(&repo, &["graph", "migrate-ref", "--dry-run", "--json"]);
    assert!(
        wal_dry.status.success(),
        "dry-run on idle WAL store should succeed with warning: {}",
        String::from_utf8_lossy(&wal_dry.stdout)
    );
    let wal_body: Value = serde_json::from_slice(&wal_dry.stdout).expect("json");
    assert_eq!(wal_body["ok"], true);
    assert_eq!(wal_body["data"]["dry_run"], true);
    assert_eq!(wal_body["data"]["from"], LEGACY_GRAPH);
    assert_eq!(wal_body["data"]["to"], GRAPH);
    assert_eq!(wal_body["diagnostics"][0]["code"], "store.read_idle_wal");
    assert_eq!(wal_body["diagnostics"][0]["severity"], "warning");
    assert!(
        !wal.exists() && !shm.exists(),
        "--dry-run created WAL side files"
    );
}
