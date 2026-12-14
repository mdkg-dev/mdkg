//! A refused store upgrade must precede even the first graph or install lock.

use super::*;

// The refusal fixture ends with a managed schema-8 store. An explicit
// upgrade can proceed, and a held policy must still allow the current schema.
fn allow_upgrade(repo: &Path, xdg: &Path, args: &[&str]) {
    let mut command = vec!["--allow-store-upgrade"];
    command.extend_from_slice(args);
    let (code, out) = run_json(repo, xdg, &command, &[("MDKG_REFUSE_STORE_UPGRADE", "0")]);
    assert_eq!(code, 0, "{command:?}: {out}");
    let (schema, _) = store_schema_immutable(&repo.join(".git/mdkg/coord.sqlite"));
    assert_eq!(schema, mdkg_coord_sqlite::SCHEMA_VERSION);
}

fn current(repo: &Path, xdg: &Path, args: &[&str]) -> Value {
    let (code, out) = run_json(repo, xdg, args, &[("MDKG_REFUSE_STORE_UPGRADE", "1")]);
    assert_eq!(code, 0, "{args:?}: {out}");
    out
}

#[test]
fn init_setup_checks_before_editing_exclude_or_locking() {
    let s = scratch("setup-upgrade");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).expect("xdg");
    let repo = s.0.join("repo");
    init_git_repo(&repo, &xdg);
    mdkg_coord_sqlite::Store::open_for_repo(&repo, 120_000).expect("seed store");
    let setup = ["init", "--setup", "local"];
    assert_cold_refusals(&repo, &xdg, &[&setup], "store.upgrade_refused");
    allow_upgrade(&repo, &xdg, &setup);
    assert!(
        fs::read_to_string(repo.join(".git/info/exclude"))
            .expect("exclude")
            .contains("/.mdkg-edit/")
    );
}

#[test]
fn install_and_undo_check_before_marking_or_binding() {
    let s = scratch("install-upgrade");
    let xdg = s.0.join("xdg");
    let checkout = s.0.join("checkout");
    shared_task(&checkout, &xdg);
    let install = ["install"];
    let undo = ["install", "--undo"];
    for repo in [checkout, uncached_ref_repo(&s, &xdg)] {
        assert!(!repo.join(".git/mdkg/run").exists());
        assert_cold_refusals(&repo, &xdg, &[&install, &undo], "store.upgrade_refused");
        // Give undo a recorded change even with no default projections.
        allow_upgrade(&repo, &xdg, &["install", "--enable", "agents-md"]);
        assert!(repo.join("AGENTS.md").is_file());
        current(&repo, &xdg, &undo);
        assert!(!repo.join("AGENTS.md").exists());
    }
}

#[test]
fn only_an_unbindable_root_can_roll_back_without_the_store() {
    let s = scratch("rollback-upgrade");
    let xdg = s.0.join("xdg");
    let repo = uncached_ref_repo(&s, &xdg);
    let rollback = ["install", "--checkout-mode"];
    assert_cold_refusals(&repo, &xdg, &[&rollback], "store.upgrade_refused");

    // Register a root folder no command can bind. Rollback is the way out.
    let tip = git(&repo, &xdg, &["rev-parse", "refs/heads/mdkg-sync"]);
    let config = git(&repo, &xdg, &["show", "mdkg-sync:.mdkg/config.json"]);
    let cfg: Value = serde_json::from_str(&config).unwrap();
    let key = format!("mdkg.graph.{}.dir", cfg["graph_id"].as_str().unwrap());
    git(&repo, &xdg, &["config", &key, "knowledge"]);
    assert!(mdkg_api::config::root_folder_unsupported(&repo));
    let db = repo.join(".git/mdkg/coord.sqlite");
    let before = fs::read(&db).unwrap();
    let (code, out) = run_json(
        &repo,
        &xdg,
        &rollback,
        &[("MDKG_REFUSE_STORE_UPGRADE", "1")],
    );
    assert_eq!(code, 0, "{out}");
    assert!(mdkg_api::config::ref_mode_root(&repo).unwrap().is_none());
    assert_eq!(
        git(&repo, &xdg, &["rev-parse", "refs/heads/mdkg-sync"]),
        tip
    );
    assert_eq!(fs::read(db).unwrap(), before);
    for path in ["run", "coord.sqlite-wal", "coord.sqlite-shm"] {
        assert!(!repo.join(".git/mdkg").join(path).exists(), "{path}");
    }
}

#[test]
fn folder_writers_check_before_locking_the_registered_checkout() {
    let s = scratch("folder-upgrade");
    let xdg = s.0.join("xdg");
    let repo = s.0.join("repo");
    let graph = registered_skills_checkout(&repo, &xdg);
    let lock = repo.join(".git/mdkg/graph-worktree.lock");
    if lock.exists() {
        fs::remove_file(&lock).unwrap();
    }
    assert_cold_refusals_at(
        &repo,
        &graph,
        &xdg,
        &[
            &["config", "set", "coordination.messages.ack_grace_days", "3"],
            &["config", "unset", "orchestration.branch"],
            &["context", "pin", "task-1", "--by", "auditor", "--permanent"],
            &["context", "unpin", "task-1"],
            &["context", "prune"],
            &["context", "render"],
            &["install"],
            &["install", "--undo"],
        ],
        "store.upgrade_refused",
    );
}

#[test]
fn context_without_a_graph_change_keeps_the_store_cold() {
    let s = scratch("local-context-upgrade");
    let xdg = s.0.join("xdg");
    let repo = s.0.join("repo");
    let task = shared_task(&repo, &xdg);
    let pin = [
        "--as",
        "auditor",
        "context",
        "pin",
        &task,
        "--by",
        "auditor",
        "--permanent",
    ];
    let config = repo.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    cfg["context"]["session"]["pins"] = serde_json::json!([{
        "id": task, "by": "auditor", "since": "2023-11-14", "permanent": true
    }]);
    fs::write(config, cfg.to_string()).unwrap();
    git(
        &repo,
        &xdg,
        &[
            "-c",
            "user.name=Auditor",
            "-c",
            "user.email=audit@example.invalid",
            "commit",
            "-qm",
            "pin",
            "--",
            ".mdkg/config.json",
        ],
    );
    let agents = repo.join("AGENTS.md");
    fs::write(
        &agents,
        "<!-- mdkg:context:start -->\nstale\n<!-- mdkg:context:end -->\n",
    )
    .unwrap();
    let db = downgrade_to_cold_schema8(&repo);
    let before = fs::read(&db).unwrap();
    let render = ["context", "render"];
    current(&repo, &xdg, &render);
    assert!(fs::read_to_string(agents).unwrap().contains(&task));
    assert_eq!(fs::read(db).unwrap(), before);
    let rendered = fingerprint_of(&repo, &xdg);
    assert_eq!(rendered.3, [false, false]);
    for args in [
        &render[..],
        &pin,
        &["context", "unpin", "task-1"],
        &["context", "prune"],
    ] {
        current(&repo, &xdg, args);
        assert_eq!(fingerprint_of(&repo, &xdg), rendered, "{args:?}");
    }
    // Removing the actual pin would publish a graph change.
    assert_cold_refusals(
        &repo,
        &xdg,
        &[&["--as", "auditor", "context", "unpin", &task]],
        "store.upgrade_refused",
    );
}

#[test]
fn plain_init_on_an_existing_ref_does_not_need_a_store_upgrade() {
    let s = scratch("existing-ref-init-upgrade");
    let xdg = s.0.join("xdg");
    let repo = uncached_ref_repo(&s, &xdg);
    downgrade_to_cold_schema8(&repo);
    let before = fingerprint_of(&repo, &xdg);
    current(&repo, &xdg, &["init"]);
    assert_eq!(fingerprint_of(&repo, &xdg), before);
}

#[test]
fn plain_checkout_init_does_not_need_a_store_upgrade() {
    let s = scratch("plain-init-upgrade");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).unwrap();
    let repo = s.0.join("repo");
    init_git_repo(&repo, &xdg);
    mdkg_coord_sqlite::Store::open_for_repo(&repo, 120_000).unwrap();
    let db = downgrade_to_cold_schema8(&repo);
    let before = fs::read(&db).unwrap();
    let (code, out) = run_json(
        &repo,
        &xdg,
        &["init"],
        &[("MDKG_REFUSE_STORE_UPGRADE", "1")],
    );
    assert_eq!(code, 0, "{out}");
    assert!(repo.join(".mdkg/config.json").is_file());
    assert_eq!(fs::read(db).unwrap(), before);
}

#[test]
fn config_set_and_unset_check_before_creating_intents() {
    let s = scratch("config-upgrade");
    let xdg = s.0.join("xdg");
    let repo = uncached_ref_repo(&s, &xdg);
    let set = ["config", "set", "coordination.messages.ack_grace_days", "3"];
    let unset = ["config", "unset", "orchestration.branch"];
    assert_cold_refusals(&repo, &xdg, &[&set, &unset], "store.upgrade_refused");
    allow_upgrade(&repo, &xdg, &set);
    let out = current(&repo, &xdg, &unset);
    assert_eq!(out["data"]["changed"], true);
}

#[test]
fn status_checks_before_refreshing_an_uncached_graph() {
    let s = scratch("status-upgrade");
    let xdg = s.0.join("xdg");
    let repo = uncached_ref_repo(&s, &xdg);
    assert_cold_refusals(
        &repo,
        &xdg,
        &[&["status"], &["status", "--no-observe"]],
        "coord.store_failed",
    );
}

#[test]
fn only_observing_status_warms_the_cache() {
    let s = scratch("project-status");
    let xdg = s.0.join("xdg");
    let repo = uncached_ref_repo(&s, &xdg);
    let tip = git(&repo, &xdg, &["rev-parse", "refs/heads/mdkg-sync"]);
    let before = fingerprint_of(&repo, &xdg);
    assert_eq!(before.3, [false, false]);
    let projected = current(&repo, &xdg, &["status", "--no-observe"]);
    assert_eq!(projected["data"]["graph"]["tip"], tip);
    assert_eq!(fingerprint_of(&repo, &xdg), before);
    let observed = current(&repo, &xdg, &["status"]);
    assert_eq!(observed["data"]["graph"]["tip"], tip);
    assert!(repo.join(".git/mdkg/graph/cache.json").is_file());
}
