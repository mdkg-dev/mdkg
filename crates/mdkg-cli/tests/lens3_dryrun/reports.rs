//! Reports and wave previews leave recovery and observation to writers.

use std::fs;

use super::{
    codes, fresh_ref_repo, git, init_mail_wait_repo, manifest, run_json, scratch, shared_task,
    short_scratch,
};

#[test]
fn reports_leave_committed_wal_without_shm_for_a_writer() {
    let s = short_scratch("wal");
    let xdg = s.0.join("xdg");
    let repo = s.0.join("repo");
    let task = shared_task(&repo, &xdg);
    let dir = repo.join(".git/mdkg");
    let db = dir.join("coord.sqlite");
    // Retain a committed transaction only in the WAL, as after a crash.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        conn.execute_batch(
            "PRAGMA wal_autocheckpoint=0; INSERT INTO meta VALUES ('wal_probe', 'committed');",
        )
        .unwrap();
    }
    assert!(fs::metadata(dir.join("coord.sqlite-wal")).unwrap().len() > 32);
    fs::remove_file(dir.join("coord.sqlite-shm")).unwrap();
    let before = manifest(&repo);
    for args in [
        &["status"][..],
        &["agents", "events"],
        &["channel", "list"],
        &["msg", "digest"],
        &["entry", "gate", &task],
        &["--allow-store-upgrade", "msg", "pending"],
        &["--read-only", "channel", "list"],
        &["holds", "README.md"],
    ] {
        let (code, out) = run_json(&repo, &xdg, args, &[]);
        assert_eq!(manifest(&repo), before, "{args:?}");
        assert_eq!(code, 1, "{args:?}: {out}");
        let diagnostic = out["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "store.read_would_create")
            .unwrap_or_else(|| panic!("{args:?}: {out}"));
        let hint = diagnostic["hint"].as_str().unwrap();
        assert!(hint.contains("`renew`"), "{args:?}: {hint}");
        assert!(
            hint.contains(&format!("--root {}", repo.display())),
            "{args:?}: {hint}"
        );
        assert_eq!(
            hint.contains("without --read-only"),
            args.contains(&"--read-only"),
            "{args:?}: {hint}"
        );
    }

    let (code, out) = run_json(&repo, &xdg, &["renew"], &[]);
    assert_eq!(code, 0, "{out}");
    let conn = rusqlite::Connection::open(&db).unwrap();
    let value: String = conn
        .query_row("SELECT value FROM meta WHERE key='wal_probe'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(value, "committed");
}

#[test]
fn path_holds_preserves_missing_and_cold_stores() {
    let s = short_scratch("holds");
    let xdg = s.0.join("xdg");
    fs::create_dir_all(&xdg).unwrap();
    let repo = s.0.join("repo");
    let db = init_mail_wait_repo(&repo, &xdg);
    git(&repo, &xdg, &["config", "mdkg.leaseScope", "branch"]);
    fs::create_dir(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "").unwrap();
    git(&repo, &xdg, &["add", "."]);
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
            "graph and source",
        ],
    );

    let check = |held| {
        let before = manifest(&repo);
        let (code, out) = run_json(&repo, &xdg, &["--read-only", "holds", "src/lib.rs"], &[]);
        assert_eq!(code, 1, "{out}");
        assert!(codes(&out).contains(&"store.read_only"), "{out}");
        assert_eq!(manifest(&repo), before);
        for (args, expected) in [
            (&["holds", "src/lib.rs"][..], held),
            (&["holds", "src/lib.rs", "--branch", "main"], held),
            (&["holds", "src/lib.rs", "--branch", "other"], false),
            (&["holds", "src/lib.rs", "--detached"], false),
        ] {
            let (code, out) = run_json(&repo, &xdg, args, &[]);
            assert_eq!(manifest(&repo), before, "{args:?}");
            assert_eq!(code, 0, "{out}");
            assert_eq!(out["data"]["holds"], expected, "{args:?}: {out}");
        }
    };
    assert!(!db.exists());
    check(false);
    let (code, out) = run_json(&repo, &xdg, &["claim", "src/lib.rs"], &[]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["lease"]["branch"], "main", "{out}");
    assert!(!db.with_extension("sqlite-wal").exists());
    assert!(!db.with_extension("sqlite-shm").exists());
    check(true);
}

#[test]
fn wave_preview_reads_fresh_ref_without_preparing_cache() {
    let s = scratch("wave-preview");
    let xdg = s.0.join("xdg");
    let repo = fresh_ref_repo(&s, &xdg);
    let base = git(&repo, &xdg, &["rev-parse", "HEAD"]);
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
            "land",
            "--allow-empty",
        ],
    );
    let head = git(&repo, &xdg, &["rev-parse", "HEAD"]);
    assert!(!repo.join(".git/mdkg/graph/cache").exists());
    let before = manifest(&repo);
    let mut args = vec![
        "--as",
        "human:peer",
        "main",
        "wave",
        "audit",
        "--base",
        &base,
        "--head",
        &head,
    ];
    args.push("--dry-run");
    let (code, preview) = run_json(&repo, &xdg, &args, &[]);
    assert_eq!(code, 0, "{preview}");
    assert_eq!(manifest(&repo), before);
    assert_eq!(preview["data"]["dry_run"], true);
    assert_eq!(preview["data"]["changed"], true);
    assert_eq!(preview["data"]["base"], base);
    assert_eq!(preview["data"]["head"], head);

    args.pop();
    let (code, written) = run_json(&repo, &xdg, &args, &[]);
    assert_eq!(code, 0, "{written}");
    assert_eq!(written["data"]["changed"], true);
    assert!(written["data"]["seq"].is_number(), "{written}");
}
