use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use mdkg_coord::{Command as CoordCmd, Scope};
use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::session::{OpenSpec, Owner, State as SessionState, TransitionSpec};
use mdkg_graph::graphref::migrate;
use mdkg_ops::Caller;

use super::{CrashAfter, MigrateRefRequest, migrate_ref_impl, migrate_ref_in};
use crate::setup::{GRAPH, LEGACY_GRAPH, adoption};

fn run_doctor(repo: &Path) -> crate::doctor::DoctorData {
    let kernel = crate::kernel::Kernel::new(crate::kernel::Options::default());
    let folder = kernel
        .at(repo, crate::kernel::OpenOptions::default())
        .expect("open folder");
    let call = folder.call(Caller::this_process()).expect("call");
    crate::doctor::full::all(&call, &crate::doctor::StoreRequest::default())
        .data
        .expect("doctor data")
}

struct TempRepo {
    dir: PathBuf,
    repo: PathBuf,
    common: PathBuf,
    graph_id: String,
    graph_oid: String,
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {} failed in {}:\nstdout: {}\nstderr: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn git_try(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn temp_dir(label: &str) -> PathBuf {
    let base = fs::canonicalize(std::env::temp_dir()).expect("temp_dir");
    let dir = base.join(format!("mdkg-migrate-ref-{label}-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn init_base_repo(label: &str) -> (PathBuf, PathBuf, PathBuf, String) {
    let dir = temp_dir(label);
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test User"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("README.md"), "hello\n").expect("write readme");
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-m", "init"]);
    let common = fs::canonicalize(repo.join(".git")).expect("common");
    let graph_id = uuid::Uuid::now_v7().to_string();
    (dir, repo, common, graph_id)
}

fn commit_graph_branch(repo: &Path, branch: &str, graph_id: &str) -> String {
    let current = git(repo, &["symbolic-ref", "--short", "HEAD"]);
    git(repo, &["checkout", "--orphan", branch]);
    git(repo, &["rm", "-rf", "--ignore-unmatch", "."]);
    let mdkg_dir = repo.join(".mdkg");
    fs::create_dir_all(&mdkg_dir).expect("mkdir .mdkg");
    let cfg = serde_json::json!({
        "schema_version": mdkg_graph::config::V07_SCHEMA_VERSION,
        "format_version": mdkg_graph::config::FORMAT_VERSION_07,
        "graph_id": graph_id,
    });
    fs::write(
        mdkg_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg).expect("json"),
    )
    .expect("write config.json");
    git(repo, &["add", ".mdkg/config.json"]);
    git(repo, &["commit", "-m", "graph init"]);
    let oid = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", &current]);
    oid
}

fn setup_ref_mode(label: &str) -> TempRepo {
    let (dir, repo, common, graph_id) = init_base_repo(label);
    let graph_oid = commit_graph_branch(&repo, "mdkg-graph", &graph_id);
    git(
        &repo,
        &["config", "--local", "mdkg.mainRef", "refs/heads/main"],
    );
    git(
        &repo,
        &["config", "--local", "mdkg.graph.ref", LEGACY_GRAPH],
    );
    git(
        &repo,
        &[
            "config",
            "--local",
            &format!("mdkg.graph.{graph_id}.ref"),
            LEGACY_GRAPH,
        ],
    );
    TempRepo {
        dir,
        repo,
        common,
        graph_id,
        graph_oid,
    }
}

fn setup_checkout_mode(label: &str, worktree_rel: &str) -> (TempRepo, PathBuf, String) {
    let (dir, repo, common, graph_id) = init_base_repo(label);
    let graph_oid = commit_graph_branch(&repo, "mdkg-graph", &graph_id);
    let wt_path = dir.join(worktree_rel);
    git(
        &repo,
        &[
            "worktree",
            "add",
            wt_path.to_str().expect("utf8"),
            "mdkg-graph",
        ],
    );
    let wt_path = fs::canonicalize(&wt_path).expect("canonical wt");
    let wt_checkout = mdkg_git::check_worktree(&wt_path).expect("check wt");
    let admin = wt_checkout
        .git_dir
        .file_name()
        .expect("admin")
        .to_string_lossy()
        .into_owned();
    git(
        &repo,
        &["config", "--local", "mdkg.mainRef", "refs/heads/main"],
    );
    git(
        &repo,
        &[
            "config",
            "--local",
            &format!("mdkg.graph.{graph_id}.worktree"),
            &admin,
        ],
    );
    (
        TempRepo {
            dir,
            repo,
            common,
            graph_id,
            graph_oid,
        },
        wt_path,
        admin,
    )
}

fn snapshot_tree(root: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            out.insert(path.strip_prefix(root).expect("rel").to_path_buf());
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            }
        }
    }
    out
}

#[test]
fn ref_mode_dry_run_creates_zero_files_and_mutates_nothing() {
    let env = setup_ref_mode("dryrun");
    let before_files = snapshot_tree(&env.common);
    let before_cfg = fs::read(env.common.join("config")).expect("read config");

    let req = MigrateRefRequest {
        to: None,
        dry_run: true,
    };
    let data = migrate_ref_in(&env.repo, &req, 1_000).expect("dry run");
    assert!(data.dry_run);
    assert!(!data.migrated);
    assert!(!data.already_migrated);
    assert_eq!(data.mode, "ref");
    assert_eq!(data.from, LEGACY_GRAPH);
    assert_eq!(data.to, GRAPH);
    assert_eq!(data.oid, env.graph_oid);
    assert_eq!(data.config_changes.len(), 2);

    // Strictly zero files/dirs created and zero git/config mutations (N2).
    assert_eq!(snapshot_tree(&env.common), before_files);
    assert_eq!(
        fs::read(env.common.join("config")).expect("cfg"),
        before_cfg
    );
    assert_eq!(
        git_try(&env.repo, &["rev-parse", "--verify", LEGACY_GRAPH]).as_deref(),
        Some(env.graph_oid.as_str())
    );
    assert!(git_try(&env.repo, &["rev-parse", "--verify", GRAPH]).is_none());
}

#[test]
fn ref_mode_full_migration_and_already_migrated_noop() {
    let env = setup_ref_mode("ref-full");
    let data = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect("migrate");
    assert!(data.migrated);
    assert!(!data.already_migrated);
    assert!(!data.replayed);
    assert_eq!(data.from, LEGACY_GRAPH);
    assert_eq!(data.to, GRAPH);
    assert_eq!(data.oid, env.graph_oid);

    assert!(git_try(&env.repo, &["rev-parse", "--verify", LEGACY_GRAPH]).is_none());
    assert_eq!(
        git_try(&env.repo, &["rev-parse", "--verify", GRAPH]).as_deref(),
        Some(env.graph_oid.as_str())
    );
    assert_eq!(
        git(&env.repo, &["config", "--local", "--get", "mdkg.graph.ref"]),
        GRAPH
    );
    assert_eq!(
        git(
            &env.repo,
            &[
                "config",
                "--local",
                "--get",
                &format!("mdkg.graph.{}.ref", env.graph_id),
            ]
        ),
        GRAPH
    );
    assert!(
        migrate::read_journal(&env.common)
            .expect("journal")
            .is_none()
    );

    // GraphRef::resolve succeeds on the new ref.
    let resolved = mdkg_graph::graphref::resolve(&env.repo)
        .expect("resolve")
        .expect("ref mode");
    assert_eq!(resolved.name, GRAPH);

    // Re-running is a clean already-migrated no-op.
    let again = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000).expect("noop");
    assert!(!again.migrated);
    assert!(again.already_migrated);
    assert_eq!(again.to, GRAPH);
}

#[test]
fn checkout_mode_custom_worktree_path_migration() {
    // Deliberately register the graph checkout at a non-default path (NOT `.worktrees/graph`).
    let (env, wt_path, admin) = setup_checkout_mode("checkout-custom", "custom-graph-wt");
    assert!(!env.repo.join(".worktrees/graph").exists());

    let data = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect("migrate");
    assert!(data.migrated);
    assert_eq!(data.mode, "checkout");
    assert_eq!(data.from, LEGACY_GRAPH);
    assert_eq!(data.to, GRAPH);
    assert_eq!(data.worktree_admin.as_deref(), Some(admin.as_str()));

    assert!(git_try(&env.repo, &["rev-parse", "--verify", LEGACY_GRAPH]).is_none());
    assert_eq!(
        git_try(&env.repo, &["rev-parse", "--verify", GRAPH]).as_deref(),
        Some(env.graph_oid.as_str())
    );
    assert_eq!(git(&wt_path, &["symbolic-ref", "HEAD"]), GRAPH);
    assert!(
        migrate::read_journal(&env.common)
            .expect("journal")
            .is_none()
    );
}

#[test]
fn ref_mode_crash_injection_and_idempotent_replay_at_every_step() {
    for crash in [
        CrashAfter::JournalWritten,
        CrashAfter::TargetCreated,
        CrashAfter::ConfigUpdated,
        CrashAfter::SourceDeleted,
    ] {
        let env = setup_ref_mode(&format!("crash-{crash:?}"));
        let req = MigrateRefRequest::default();
        let err = migrate_ref_impl(&env.repo, &req, 1_000, Some(crash))
            .expect_err("injected crash must fail");
        assert!(err.diagnostic.message.contains("injected crash"));

        // Journal must exist; GraphRef::resolve must fail closed; doctor must diagnose it.
        assert!(migrate::read_journal(&env.common).expect("read").is_some());
        let resolve_err = mdkg_graph::graphref::resolve(&env.repo).expect_err("blocked");
        assert_eq!(resolve_err.code, "graph.migrating_ref");

        let report = run_doctor(&env.repo);
        let check = report
            .checks
            .iter()
            .find(|c| c.name == "graph.migrating_ref")
            .expect("doctor must report graph.migrating_ref");
        assert_eq!(check.status, crate::doctor::Status::Error);
        assert!(
            check
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("graph migrate-ref"))
        );

        // Replay finishes cleanly and removes the journal.
        let resumed = migrate_ref_in(&env.repo, &req, 2_000).expect("replay");
        assert!(resumed.migrated);
        assert!(resumed.replayed);
        assert!(migrate::read_journal(&env.common).expect("read").is_none());
        assert!(git_try(&env.repo, &["rev-parse", "--verify", LEGACY_GRAPH]).is_none());
        assert_eq!(
            git_try(&env.repo, &["rev-parse", "--verify", GRAPH]).as_deref(),
            Some(env.graph_oid.as_str())
        );
        assert_eq!(
            mdkg_graph::graphref::resolve(&env.repo)
                .expect("resolve")
                .expect("ref")
                .name,
            GRAPH
        );
    }
}

#[test]
fn checkout_mode_crash_injection_and_replay() {
    for crash in [
        CrashAfter::TargetCreated,
        CrashAfter::HeadUpdated,
        CrashAfter::SourceDeleted,
    ] {
        let (env, wt_path, _) =
            setup_checkout_mode(&format!("wt-crash-{crash:?}"), "alt-graph-dir");
        let req = MigrateRefRequest::default();
        migrate_ref_impl(&env.repo, &req, 1_000, Some(crash)).expect_err("crash");

        let report = run_doctor(&env.repo);
        assert!(
            report.checks.iter().any(
                |c| c.name == "graph.migrating_ref" && c.status == crate::doctor::Status::Error
            )
        );

        let resumed = migrate_ref_in(&env.repo, &req, 2_000).expect("replay");
        assert!(resumed.migrated);
        assert!(resumed.replayed);
        assert_eq!(git(&wt_path, &["symbolic-ref", "HEAD"]), GRAPH);
        assert!(git_try(&env.repo, &["rev-parse", "--verify", LEGACY_GRAPH]).is_none());
        assert!(migrate::read_journal(&env.common).expect("read").is_none());
    }
}

#[test]
fn replay_fails_closed_on_oid_divergence() {
    // Case 1: target ref moved to a different commit while both refs coexist (N1).
    let env = setup_ref_mode("diverge-to");
    let main_oid = git(&env.repo, &["rev-parse", "refs/heads/main"]);
    migrate_ref_impl(
        &env.repo,
        &MigrateRefRequest::default(),
        1_000,
        Some(CrashAfter::TargetCreated),
    )
    .expect_err("crash");
    git(&env.repo, &["update-ref", GRAPH, &main_oid]);
    let cfg_before = fs::read(env.common.join("config")).expect("cfg");
    let journal_before = fs::read(migrate::journal_path(&env.common)).expect("journal");

    let err = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000)
        .expect_err("must fail closed on target OID divergence");
    assert!(err.diagnostic.message.contains("moved to"));
    // Zero mutations on failure (N1).
    assert_eq!(
        fs::read(env.common.join("config")).expect("cfg"),
        cfg_before
    );
    assert_eq!(
        fs::read(migrate::journal_path(&env.common)).expect("journal"),
        journal_before
    );
    assert_eq!(
        git_try(&env.repo, &["rev-parse", "--verify", LEGACY_GRAPH]).as_deref(),
        Some(env.graph_oid.as_str())
    );
    assert_eq!(
        git_try(&env.repo, &["rev-parse", "--verify", GRAPH]).as_deref(),
        Some(main_oid.as_str())
    );

    // Case 2: source ref moved to a different commit while journal exists (N1).
    let env2 = setup_ref_mode("diverge-from");
    let main_oid2 = git(&env2.repo, &["rev-parse", "refs/heads/main"]);
    migrate_ref_impl(
        &env2.repo,
        &MigrateRefRequest::default(),
        1_000,
        Some(CrashAfter::JournalWritten),
    )
    .expect_err("crash");
    git(&env2.repo, &["update-ref", LEGACY_GRAPH, &main_oid2]);
    let err2 = migrate_ref_in(&env2.repo, &MigrateRefRequest::default(), 2_000)
        .expect_err("must fail closed on source OID divergence");
    assert!(err2.diagnostic.message.contains("moved to"));
    assert!(git_try(&env2.repo, &["rev-parse", "--verify", GRAPH]).is_none());
    assert!(migrate::journal_path(&env2.common).exists());
}

#[test]
fn preconditions_refuse_before_writing_journal() {
    // 1. Target ref already exists (direct ref).
    let env = setup_ref_mode("pre-exists");
    git(&env.repo, &["update-ref", GRAPH, &env.graph_oid]);
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect_err("exists");
    assert!(!migrate::journal_path(&env.common).exists());

    // 1b. Target ref is a symbolic ref.
    let env = setup_ref_mode("pre-symref");
    git(&env.repo, &["symbolic-ref", GRAPH, LEGACY_GRAPH]);
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect_err("symref");
    assert!(!migrate::journal_path(&env.common).exists());

    // 2. Target ref equals mdkg.mainRef / main.
    let env = setup_ref_mode("pre-main");
    let req = MigrateRefRequest {
        to: Some("refs/heads/main".into()),
        dry_run: false,
    };
    migrate_ref_in(&env.repo, &req, 1_000).expect_err("main");
    assert!(!migrate::journal_path(&env.common).exists());

    // 3. Pending refs/mdkg/pending/* exists.
    let env = setup_ref_mode("pre-pending-ref");
    git(
        &env.repo,
        &["update-ref", "refs/mdkg/pending/test-1", &env.graph_oid],
    );
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect_err("pending ref");
    assert!(!migrate::journal_path(&env.common).exists());

    // 4. creating.json exists.
    let env = setup_ref_mode("pre-creating");
    let gdir = env.common.join("mdkg/graph");
    fs::create_dir_all(&gdir).expect("mkdir");
    fs::write(gdir.join("creating.json"), b"{}").expect("write");
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect_err("creating.json");
    assert!(!migrate::journal_path(&env.common).exists());

    // 5. graph-write.journal exists.
    let env = setup_ref_mode("pre-write-journal");
    fs::create_dir_all(env.common.join("mdkg")).expect("mkdir");
    fs::write(env.common.join("mdkg/graph-write.journal"), b"{}").expect("write");
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect_err("write journal");
    assert!(!migrate::journal_path(&env.common).exists());

    // 6. mdkg.graph.migrating is set.
    let env = setup_ref_mode("pre-migrating");
    git(
        &env.repo,
        &["config", "--local", "mdkg.graph.migrating", "1"],
    );
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect_err("migrating");
    assert!(!migrate::journal_path(&env.common).exists());

    // 7. Active graph lease in coordinator store blocks migration.
    let env = setup_ref_mode("pre-lease");
    let store_path = mdkg_coord_sqlite::git::store_in(&env.common);
    let mut store = Store::open(&store_path, 60_000).expect("open store");
    store
        .execute(&CoordCmd::Claim {
            owner: "worker-1".into(),
            scope: Scope::new("node:task-1"),
            mode: mdkg_coord::Mode::Exclusive,
            now: 1_000,
            request: None,
            node: Some("task-1".into()),
            branch: None,
        })
        .expect("claim");
    drop(store);
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000).expect_err("active lease");
    assert!(!migrate::journal_path(&env.common).exists());

    // 8. Open starting/running session blocks migration.
    let env = setup_ref_mode("pre-session");
    let store_path = mdkg_coord_sqlite::git::store_in(&env.common);
    let mut store = Store::open(&store_path, 60_000).expect("open store");
    let booted = store
        .session_boot("orchestrator", "boot-1", Some(1234), 1_000)
        .expect("boot");
    let inc = booted.incarnation.incarnation;
    let opened = store
        .session_open(
            "orchestrator",
            Some(inc),
            &OpenSpec {
                key: "k1".into(),
                kind: "worker".into(),
                owner: Owner::Managed,
                flow: None,
                task: None,
                reports_to: None,
                harness: None,
                model: None,
                effort: None,
                harness_session: None,
                cwd: None,
                branch: None,
                head: None,
            },
            1_000,
            || uuid::Uuid::now_v7().to_string(),
        )
        .expect("open session");
    store
        .session_transition(
            "orchestrator",
            Some(inc),
            &TransitionSpec {
                session_id: opened.session.session_id,
                to: Some(SessionState::Starting),
                reason: None,
                wait_on: None,
                key: Some("launch-1".into()),
                turn: None,
                pid: None,
                pid_start: None,
                boot_id: None,
                exit: None,
                harness_session: None,
                harness_session_reason: None,
                clear_harness_session: false,
                clear_boot_disposition: false,
                cwd: None,
                branch: None,
                head: None,
                park: Vec::new(),
            },
            1_001,
        )
        .expect("transition starting");
    drop(store);
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000).expect_err("open turn");
    assert!(!migrate::journal_path(&env.common).exists());
}

#[test]
fn remote_configured_auto_pins_remote_ref_without_remote_mutation() {
    let env = setup_ref_mode("remote-q7a");
    let bare = env.dir.join("remote.git");
    fs::create_dir_all(&bare).expect("mkdir bare");
    git(&bare, &["init", "--bare"]);
    git(
        &env.repo,
        &[
            "remote",
            "add",
            "graph-origin",
            bare.to_str().expect("utf8"),
        ],
    );
    git(&env.repo, &["push", "graph-origin", LEGACY_GRAPH]);
    git(
        &env.repo,
        &["config", "--local", "mdkg.graph.remote", "graph-origin"],
    );

    let remote_refs_before = git(&bare, &["for-each-ref"]);

    // --dry-run explicitly shows the planned pin and manual steps without mutating.
    let dry = migrate_ref_in(
        &env.repo,
        &MigrateRefRequest {
            to: None,
            dry_run: true,
        },
        1_000,
    )
    .expect("dry run");
    assert_eq!(dry.pinned_remote_ref.as_deref(), Some(LEGACY_GRAPH));
    assert!(!dry.remote_steps.is_empty());
    assert!(
        dry.config_changes
            .first()
            .is_some_and(|c| c.key == "mdkg.graph.remoteRef" && c.new == LEGACY_GRAPH)
    );
    assert!(
        git_try(
            &env.repo,
            &["config", "--local", "--get", "mdkg.graph.remoteRef"]
        )
        .is_none()
    );

    // Actual migration pins mdkg.graph.remoteRef = refs/heads/mdkg-graph and touches ZERO remotes (N4).
    let applied = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000).expect("migrate");
    assert!(applied.migrated);
    assert_eq!(applied.pinned_remote_ref.as_deref(), Some(LEGACY_GRAPH));
    assert!(!applied.remote_steps.is_empty());
    assert_eq!(
        git(
            &env.repo,
            &["config", "--local", "--get", "mdkg.graph.remoteRef"]
        ),
        LEGACY_GRAPH
    );
    assert_eq!(
        git(&env.repo, &["config", "--local", "--get", "mdkg.graph.ref"]),
        GRAPH
    );
    assert_eq!(git(&bare, &["for-each-ref"]), remote_refs_before);
}

#[test]
fn adoption_succeeds_with_local_sync_and_leftover_remote_legacy_ref() {
    let env = setup_ref_mode("adoption");
    let bare = env.dir.join("origin.git");
    fs::create_dir_all(&bare).expect("mkdir bare");
    git(&bare, &["init", "--bare"]);
    git(
        &env.repo,
        &["remote", "add", "origin", bare.to_str().expect("utf8")],
    );
    git(&env.repo, &["push", "origin", LEGACY_GRAPH]);
    git(&env.repo, &["fetch", "origin"]);

    // Migrate locally to refs/heads/mdkg-sync while refs/remotes/origin/mdkg-graph remains.
    migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000).expect("migrate");
    assert!(
        git_try(
            &env.repo,
            &["rev-parse", "--verify", "refs/remotes/origin/mdkg-graph"]
        )
        .is_some()
    );
    assert_eq!(
        adoption(&env.repo, Some("origin")).expect("adopt"),
        (GRAPH, None)
    );

    // If both local refs exist, adoption still refuses unambiguously.
    git(&env.repo, &["update-ref", LEGACY_GRAPH, &env.graph_oid]);
    assert!(adoption(&env.repo, Some("origin")).is_err());
}

#[test]
fn shorthand_graph_ref_and_identity_records_migrate_and_replay_cleanly() {
    // F3: shorthand mdkg.graph.ref and mdkg.graph.<id>.ref values.
    let env = setup_ref_mode("shorthand-f3");
    git(
        &env.repo,
        &["config", "--local", "mdkg.graph.ref", "mdkg-graph"],
    );
    git(
        &env.repo,
        &[
            "config",
            "--local",
            &format!("mdkg.graph.{}.ref", env.graph_id),
            "mdkg-graph",
        ],
    );
    migrate_ref_impl(
        &env.repo,
        &MigrateRefRequest::default(),
        1_000,
        Some(CrashAfter::TargetCreated),
    )
    .expect_err("crash after target creation");

    let resumed = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000)
        .expect("replay shorthand config");
    assert!(resumed.migrated);
    assert!(resumed.replayed);
    assert_eq!(
        git(&env.repo, &["config", "--local", "--get", "mdkg.graph.ref"]),
        GRAPH
    );
    assert_eq!(
        git(
            &env.repo,
            &[
                "config",
                "--local",
                "--get",
                &format!("mdkg.graph.{}.ref", env.graph_id),
            ]
        ),
        GRAPH
    );
    let resolved = mdkg_graph::graphref::resolve(&env.repo)
        .expect("resolve")
        .expect("ref mode");
    resolved
        .check_identity(&env.graph_id)
        .expect("identity preserved");
}

#[test]
fn overlapping_lock_order_matches_checkout_writers() {
    // F5: checkout writer takes lock_graph_writer THEN GraphLock::shared;
    // migrate_ref takes the same order (lock_graph_writer THEN GraphLock::exclusive)
    // so overlapping execution serializes cleanly without AB-BA deadlock.
    let (env, wt_path, _) = setup_checkout_mode("lock-order-f5", "wt-lock-order");
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let wt_bg = wt_path.clone();
    let common_bg = env.common.clone();
    let holder = std::thread::spawn(move || {
        let _w = mdkg_session::install::worktree::lock_graph_writer(&wt_bg)
            .expect("writer lock")
            .expect("some guard");
        let _g = mdkg_graph::refwrite::GraphLock::shared(
            &common_bg,
            mdkg_graph::refwrite::LockMode::Local,
        )
        .expect("shared graph lock");
        locked_tx.send(()).expect("signal locked");
        release_rx.recv().expect("wait release");
    });
    locked_rx.recv().expect("holder locked");
    let repo_bg = env.repo.clone();
    let migrator =
        std::thread::spawn(move || migrate_ref_in(&repo_bg, &MigrateRefRequest::default(), 1_000));
    std::thread::sleep(std::time::Duration::from_millis(50));
    release_tx.send(()).expect("release holder");
    holder.join().expect("holder join");
    let data = migrator.join().expect("migrator join").expect("migrated");
    assert!(data.migrated);
    assert_eq!(git(&wt_path, &["symbolic-ref", "HEAD"]), GRAPH);
}

#[test]
fn replay_reapplies_live_preconditions() {
    // F6: if mdkg.mainRef is repointed at target or another worktree checks out
    // source after interruption, replay fails closed.
    let env = setup_ref_mode("replay-pre-main");
    migrate_ref_impl(
        &env.repo,
        &MigrateRefRequest::default(),
        1_000,
        Some(CrashAfter::TargetCreated),
    )
    .expect_err("crash");
    git(&env.repo, &["config", "--local", "mdkg.mainRef", GRAPH]);
    let err = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000)
        .expect_err("replay must refuse target == mainRef");
    assert_eq!(err.diagnostic.code, mdkg_format::Code::GraphRefInvalid);
    assert!(migrate::read_journal(&env.common).expect("j").is_some());

    // Another worktree checking out `from` blocks replay.
    let env2 = setup_ref_mode("replay-pre-wt");
    migrate_ref_impl(
        &env2.repo,
        &MigrateRefRequest::default(),
        1_000,
        Some(CrashAfter::TargetCreated),
    )
    .expect_err("crash");
    let other_wt = env2.dir.join("other-wt");
    git(
        &env2.repo,
        &[
            "worktree",
            "add",
            other_wt.to_str().expect("utf8"),
            "mdkg-graph",
        ],
    );
    let err2 = migrate_ref_in(&env2.repo, &MigrateRefRequest::default(), 2_000)
        .expect_err("replay must refuse source checked out in another worktree");
    assert_eq!(err2.diagnostic.code, mdkg_format::Code::GraphRefInvalid);
    assert!(git_try(&env2.repo, &["rev-parse", "--verify", LEGACY_GRAPH]).is_some());
}

#[test]
fn quiescence_catches_subgraph_path_lease_and_open_served_turn() {
    // F8 (a): active path lease under a registered subgraph root blocks migration.
    let env = setup_ref_mode("quiesce-subgraph-f8");
    let sub_id = uuid::Uuid::now_v7().to_string();
    git(
        &env.repo,
        &[
            "config",
            "--local",
            &format!("mdkg.graph.{sub_id}.root"),
            "component",
        ],
    );
    let store_path = mdkg_coord_sqlite::git::store_in(&env.common);
    let mut store = Store::open(&store_path, 60_000).expect("open store");
    store
        .execute(&CoordCmd::Claim {
            owner: "worker-sub".into(),
            scope: Scope::new("component/.mdkg/config.json"),
            mode: mdkg_coord::Mode::Exclusive,
            now: 1_000,
            request: None,
            node: None,
            branch: None,
        })
        .expect("claim subgraph path");
    drop(store);
    let err = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000)
        .expect_err("subgraph path lease must block migration");
    assert_eq!(err.diagnostic.code, mdkg_format::Code::CoordLeaseHeld);
    assert!(!migrate::journal_path(&env.common).exists());

    // F8 (b): open served turn (turns table with end_seq IS NULL) blocks migration.
    let env2 = setup_ref_mode("quiesce-served-turn-f8");
    let store_path2 = mdkg_coord_sqlite::git::store_in(&env2.common);
    let store2 = Store::open(&store_path2, 60_000).expect("open store");
    drop(store2);
    let conn = rusqlite::Connection::open(&store_path2).expect("sqlite");
    conn.execute_batch(mdkg_coord_sqlite::serve::SERVE_SCHEMA)
        .expect("serve schema");
    conn.execute(
        "INSERT INTO turns (turn_id, agent, number, machine_id, supervisor_id, shape, nonce_digest, start_seq) \
         VALUES ('t-open-1', 'lane-a', 1, 'm1', 'sup-1', 'work', 'digest', 1)",
        [],
    )
    .expect("insert open served turn");
    drop(conn);
    let err2 = migrate_ref_in(&env2.repo, &MigrateRefRequest::default(), 2_000)
        .expect_err("open served turn must block migration");
    assert_eq!(err2.diagnostic.code, mdkg_format::Code::CoordLeaseHeld);
    assert!(err2.diagnostic.message.contains("served turn"));
    assert!(!migrate::journal_path(&env2.common).exists());
}

#[test]
fn df_ref_namespace_conflicts_fail_before_journaling() {
    // F9: packed descendant ref `refs/heads/mdkg-sync/topic` blocks `refs/heads/mdkg-sync`.
    let env = setup_ref_mode("df-packed-descendant-f9");
    git(
        &env.repo,
        &["update-ref", "refs/heads/mdkg-sync/topic", &env.graph_oid],
    );
    git(&env.repo, &["pack-refs", "--all"]);
    let dry_err = migrate_ref_in(
        &env.repo,
        &MigrateRefRequest {
            to: None,
            dry_run: true,
        },
        1_000,
    )
    .expect_err("dry-run must reject packed D/F conflict");
    assert_eq!(dry_err.diagnostic.code, mdkg_format::Code::GraphRefExists);

    let err = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000)
        .expect_err("apply must reject packed D/F conflict");
    assert_eq!(err.diagnostic.code, mdkg_format::Code::GraphRefExists);
    assert!(!migrate::journal_path(&env.common).exists());

    // Ancestor conflict: `refs/heads/mdkg-graph` blocks `--to refs/heads/mdkg-graph/sub`.
    let env2 = setup_ref_mode("df-ancestor-f9");
    let req = MigrateRefRequest {
        to: Some("refs/heads/mdkg-graph/sub".into()),
        dry_run: false,
    };
    let err2 = migrate_ref_in(&env2.repo, &req, 1_000)
        .expect_err("ancestor conflict must fail before journaling");
    assert_eq!(err2.diagnostic.code, mdkg_format::Code::GraphRefExists);
    assert!(!migrate::journal_path(&env2.common).exists());
}

#[test]
fn remote_steps_order_approve_before_sync_and_validate_target_against_remote_head() {
    // Approve-before-sync ordering + reject custom --to matching refs/remotes/<r>/HEAD.
    let env = setup_ref_mode("remote-f10");
    let bare = env.dir.join("remote.git");
    fs::create_dir_all(&bare).expect("mkdir bare");
    git(&bare, &["init", "--bare"]);
    git(
        &env.repo,
        &[
            "remote",
            "add",
            "graph-origin",
            bare.to_str().expect("utf8"),
        ],
    );
    git(&env.repo, &["push", "graph-origin", LEGACY_GRAPH]);
    git(
        &env.repo,
        &["config", "--local", "mdkg.graph.remote", "graph-origin"],
    );
    git(
        &env.repo,
        &[
            "symbolic-ref",
            "refs/remotes/graph-origin/HEAD",
            "refs/remotes/graph-origin/trunk",
        ],
    );

    // Custom --to matching remote default branch `trunk` must be refused.
    let bad = migrate_ref_in(
        &env.repo,
        &MigrateRefRequest {
            to: Some("refs/heads/trunk".into()),
            dry_run: false,
        },
        1_000,
    )
    .expect_err("target matching remote HEAD must be refused");
    assert_eq!(bad.diagnostic.code, mdkg_format::Code::GraphRemoteIsCode);
    assert!(!migrate::journal_path(&env.common).exists());

    // Valid target emits remoteRef -> remote approve -> graph sync (never raw push first).
    let ok = migrate_ref_in(
        &env.repo,
        &MigrateRefRequest {
            to: None,
            dry_run: true,
        },
        1_000,
    )
    .expect("dry run");
    assert!(ok.remote_steps.len() >= 3);
    assert!(ok.remote_steps[0].starts_with("git config mdkg.graph.remoteRef "));
    assert!(ok.remote_steps[1].contains("graph remote approve"));
    assert!(ok.remote_steps[2].contains("graph sync"));
}

#[test]
fn reftable_checkout_head_migration_refused_before_journaling() {
    // F11: reftable marker in worktree admin dir fails closed before writing journal.
    let (env, _wt_path, admin) = setup_checkout_mode("reftable-f11", "wt-reftable");
    fs::create_dir_all(env.common.join("worktrees").join(&admin).join("reftable"))
        .expect("reftable dir");
    let err = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 1_000)
        .expect_err("reftable worktree HEAD must be refused");
    assert_eq!(err.diagnostic.code, mdkg_format::Code::GraphUnsupported);
    assert!(!migrate::journal_path(&env.common).exists());
}

#[test]
fn migrating_ref_diagnostic_uses_registered_code() {
    // F12: Code::GraphMigratingRef is emitted instead of falling back to io.git_failed / config.unreadable.
    let env = setup_ref_mode("code-f12");
    migrate_ref_impl(
        &env.repo,
        &MigrateRefRequest::default(),
        1_000,
        Some(CrashAfter::JournalWritten),
    )
    .expect_err("crash");
    let cfg_err = crate::config::configured_ref(&env.repo)
        .expect_err("configured_ref must fail while migrating");
    assert_eq!(
        cfg_err.diagnostic.code,
        mdkg_format::Code::GraphMigratingRef
    );
    let err = crate::leases::graph::graph_error("graph.migrating_ref", "test");
    assert_eq!(err.diagnostic.code, mdkg_format::Code::GraphMigratingRef);
}

#[test]
fn protect_list_github_protected_and_custom_main_ref_refuse_before_journaling() {
    // F17 (a): agent protect-list branch refused before writing journal.
    let (dir, repo, common, graph_id) = init_base_repo("pre-protect-list");
    git(&repo, &["checkout", "--orphan", "mdkg-graph"]);
    git(&repo, &["rm", "-rf", "--ignore-unmatch", "."]);
    fs::create_dir_all(repo.join(".mdkg/agents")).expect("mkdir agents");
    let cfg = serde_json::json!({
        "schema_version": mdkg_graph::config::V07_SCHEMA_VERSION,
        "format_version": mdkg_graph::config::FORMAT_VERSION_07,
        "graph_id": graph_id,
    });
    fs::write(
        repo.join(".mdkg/config.json"),
        serde_json::to_vec_pretty(&cfg).expect("json"),
    )
    .expect("cfg");
    let agent = serde_json::json!({
        "name": "worker",
        "role": "worker",
        "protect": ["release-prod"]
    });
    fs::write(
        repo.join(".mdkg/agents/worker.json"),
        serde_json::to_vec_pretty(&agent).expect("json"),
    )
    .expect("agent");
    git(
        &repo,
        &["add", ".mdkg/config.json", ".mdkg/agents/worker.json"],
    );
    git(&repo, &["commit", "-m", "graph with protect"]);
    let graph_oid = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "main"]);
    git(
        &repo,
        &["config", "--local", "mdkg.mainRef", "refs/heads/main"],
    );
    git(
        &repo,
        &["config", "--local", "mdkg.graph.ref", LEGACY_GRAPH],
    );
    git(
        &repo,
        &[
            "config",
            "--local",
            &format!("mdkg.graph.{graph_id}.ref"),
            LEGACY_GRAPH,
        ],
    );
    let _guard = TempRepo {
        dir,
        repo: repo.clone(),
        common: common.clone(),
        graph_id,
        graph_oid: graph_oid.clone(),
    };
    let err = migrate_ref_in(
        &repo,
        &MigrateRefRequest {
            to: Some("refs/heads/release-prod".into()),
            dry_run: false,
        },
        1_000,
    )
    .expect_err("agent protect-list branch must be refused");
    assert_eq!(err.diagnostic.code, mdkg_format::Code::GraphRefInvalid);
    assert!(!migrate::journal_path(&common).exists());
    assert!(git_try(&repo, &["rev-parse", "--verify", "refs/heads/release-prod"]).is_none());

    // F17 (b): github_protected cached branch refused before writing journal.
    let hooks_dir = mdkg_session::hooks::dir(&common);
    fs::create_dir_all(&hooks_dir).expect("mkdir hooks");
    fs::write(
        hooks_dir.join("github-protection.json"),
        r#"{"branches":["staging"]}"#,
    )
    .expect("write github protection");
    let err_gh = migrate_ref_in(
        &repo,
        &MigrateRefRequest {
            to: Some("refs/heads/staging".into()),
            dry_run: false,
        },
        1_000,
    )
    .expect_err("github_protected branch must be refused");
    assert_eq!(err_gh.diagnostic.code, mdkg_format::Code::GraphRefInvalid);
    assert!(!migrate::journal_path(&common).exists());

    // F17 (c): non-main/master mdkg.mainRef branch refused before writing journal.
    let env2 = setup_ref_mode("pre-custom-mainref");
    git(&env2.repo, &["branch", "develop"]);
    git(
        &env2.repo,
        &["config", "--local", "mdkg.mainRef", "refs/heads/develop"],
    );
    let err_main = migrate_ref_in(
        &env2.repo,
        &MigrateRefRequest {
            to: Some("refs/heads/develop".into()),
            dry_run: false,
        },
        1_000,
    )
    .expect_err("custom mdkg.mainRef must be refused");
    assert_eq!(err_main.diagnostic.code, mdkg_format::Code::GraphRefInvalid);
    assert!(!migrate::journal_path(&env2.common).exists());
}

#[test]
fn checkout_mode_dry_run_purity_and_idle_wal_store_warns_without_side_files() {
    // F17 + F13: checkout-mode --dry-run creates zero files/dirs and mutates nothing.
    let (env, wt_path, _) = setup_checkout_mode("checkout-dryrun-f17", "wt-dryrun");
    let before_files = snapshot_tree(&env.common);
    let (data, warnings) = super::migrate_ref_with_warnings(
        &env.repo,
        &MigrateRefRequest {
            to: None,
            dry_run: true,
        },
        1_000,
    )
    .expect("checkout dry-run");
    assert!(data.dry_run && !data.migrated);
    assert_eq!(data.mode, "checkout");
    assert_eq!(data.from, LEGACY_GRAPH);
    assert_eq!(data.to, GRAPH);
    assert!(warnings.is_empty());
    assert_eq!(snapshot_tree(&env.common), before_files);
    assert_eq!(git(&wt_path, &["symbolic-ref", "HEAD"]), LEGACY_GRAPH);

    // F13 + F17: quiescent idle WAL coordinator store present -> --dry-run succeeds,
    // emits StoreReadIdleWal warning, shows plan/Q7A pin, and creates zero -wal/-shm files.
    let env2 = setup_ref_mode("idle-wal-dryrun-f13");
    let bare = env2.dir.join("remote.git");
    fs::create_dir_all(&bare).expect("bare");
    git(&bare, &["init", "--bare"]);
    git(
        &env2.repo,
        &["remote", "add", "origin", bare.to_str().expect("utf8")],
    );
    git(
        &env2.repo,
        &["config", "--local", "mdkg.graph.remote", "origin"],
    );
    let store_path = mdkg_coord_sqlite::git::store_in(&env2.common);
    let store = Store::open(&store_path, 60_000).expect("open store");
    drop(store);
    let before_with_store = snapshot_tree(&env2.common);
    let (plan, diags) = super::migrate_ref_with_warnings(
        &env2.repo,
        &MigrateRefRequest {
            to: None,
            dry_run: true,
        },
        2_000,
    )
    .expect("dry-run should succeed on idle WAL store");
    assert!(plan.dry_run);
    assert_eq!(plan.pinned_remote_ref.as_deref(), Some(LEGACY_GRAPH));
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].code, mdkg_format::Code::StoreReadIdleWal);
    assert_eq!(diags[0].severity, mdkg_format::Severity::Warning);
    assert_eq!(
        snapshot_tree(&env2.common),
        before_with_store,
        "dry-run must not create -wal/-shm or any files"
    );
}

#[test]
fn replay_to_mismatch_and_oid_divergence_recovery_hint() {
    // F17: replay with mismatched --to refuses cleanly without mutating refs/journal.
    let env = setup_ref_mode("replay-to-mismatch-f17");
    migrate_ref_impl(
        &env.repo,
        &MigrateRefRequest::default(),
        1_000,
        Some(CrashAfter::TargetCreated),
    )
    .expect_err("crash");
    let journal_before = fs::read(migrate::journal_path(&env.common)).expect("journal");
    let err = migrate_ref_in(
        &env.repo,
        &MigrateRefRequest {
            to: Some("refs/heads/other-graph".into()),
            dry_run: false,
        },
        2_000,
    )
    .expect_err("mismatched --to must fail replay");
    assert_eq!(err.diagnostic.code, mdkg_format::Code::GraphMigratingRef);
    assert_eq!(
        fs::read(migrate::journal_path(&env.common)).expect("journal"),
        journal_before
    );
    assert!(
        git_try(
            &env.repo,
            &["rev-parse", "--verify", "refs/heads/other-graph"]
        )
        .is_none()
    );

    // F14: OID-divergence error and doctor hint include manual reconciliation steps.
    let main_oid = git(&env.repo, &["rev-parse", "refs/heads/main"]);
    git(&env.repo, &["update-ref", GRAPH, &main_oid]);
    let div = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000)
        .expect_err("OID divergence must fail closed");
    let hint = div.diagnostic.hint.as_deref().unwrap_or_default();
    assert!(
        hint.contains("git rev-parse"),
        "hint missing git rev-parse: {hint}"
    );
    assert!(
        hint.contains("migrating-ref.json"),
        "hint missing journal path: {hint}"
    );
    let doc = run_doctor(&env.repo);
    let check = doc
        .checks
        .iter()
        .find(|c| c.name == "graph.migrating_ref")
        .expect("doctor check");
    assert!(
        check
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("git rev-parse") && h.contains("migrating-ref.json"))
    );

    // F18: divergence_recovery_hint shell-quotes refs with metacharacters via hint_word.
    let quoted_hint = super::replay::divergence_recovery_hint(&migrate::MigrationJournal {
        version: migrate::JOURNAL_VERSION,
        mode: "ref".into(),
        from: "refs/heads/g;id".into(),
        to: "refs/heads/to$(id)".into(),
        oid: env.graph_oid.clone(),
        config: Vec::new(),
        worktree_admin: None,
        symbolic_head: None,
        pin_remote_ref: None,
    });
    assert!(
        quoted_hint.contains("`git rev-parse 'refs/heads/g;id' 'refs/heads/to$(id)'`"),
        "rev-parse args must be hint_word quoted: {quoted_hint}"
    );
    assert!(
        quoted_hint.contains("`git log --oneline -n 5 'refs/heads/g;id' 'refs/heads/to$(id)'`"),
        "git log args must be hint_word quoted: {quoted_hint}"
    );
}

#[test]
fn custom_explicit_remote_ref_emits_no_cutover_or_delete_steps() {
    // F16: when mdkg.graph.remoteRef is explicitly set to a custom ref != from,
    // leave it intact and emit zero cutover/delete remote_steps.
    let env = setup_ref_mode("custom-remote-ref-f16");
    let bare = env.dir.join("remote.git");
    fs::create_dir_all(&bare).expect("bare");
    git(&bare, &["init", "--bare"]);
    git(
        &env.repo,
        &[
            "remote",
            "add",
            "graph-origin",
            bare.to_str().expect("utf8"),
        ],
    );
    git(
        &env.repo,
        &["config", "--local", "mdkg.graph.remote", "graph-origin"],
    );
    git(
        &env.repo,
        &[
            "config",
            "--local",
            "mdkg.graph.remoteRef",
            "refs/heads/team-graph",
        ],
    );

    let dry = migrate_ref_in(
        &env.repo,
        &MigrateRefRequest {
            to: None,
            dry_run: true,
        },
        1_000,
    )
    .expect("dry-run");
    assert_eq!(dry.pinned_remote_ref, None);
    assert!(dry.remote_steps.is_empty());

    let applied = migrate_ref_in(&env.repo, &MigrateRefRequest::default(), 2_000).expect("apply");
    assert!(applied.migrated);
    assert_eq!(applied.pinned_remote_ref, None);
    assert!(applied.remote_steps.is_empty());
    assert_eq!(
        git(
            &env.repo,
            &["config", "--local", "--get", "mdkg.graph.remoteRef"]
        ),
        "refs/heads/team-graph"
    );
}
