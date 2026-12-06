//! Rollbacks a branch holding the migration commit or a changed store
//! stops.

use std::fs;

use crate::fixture::repo;
use crate::helpers::{apply, codes, commit, git, mdkg_env, message, run, scratch, snapshot};

#[test]
fn a_trial_rollback_refuses_once_main_has_the_migration_commit() {
    let dir = scratch();
    let main = repo(&dir, "main");
    let trial = dir.0.join("trial");
    let trial_arg = trial.to_str().expect("utf-8");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "migrate-0.7",
            trial_arg,
            "main",
        ],
    );
    let base = git(&trial, &["rev-parse", "HEAD"]);
    let before = snapshot(&trial);

    // Main moving on its own doesn't stop a trial rollback: it keeps main's
    // commit, and puts the trial back as it was.
    apply(&trial, &[]);
    fs::write(main.join("NOTES.md"), "later\n").expect("notes");
    git(&main, &["add", "NOTES.md"]);
    commit(&main, "unrelated");
    let main_tip = git(&main, &["rev-parse", "HEAD"]);
    let (code, out) = run(&trial, &["migrate", "--rollback"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(git(&trial, &["rev-parse", "HEAD"]), base);
    assert_eq!(snapshot(&trial), before);
    assert_eq!(git(&main, &["rev-parse", "main"]), main_tip);

    // Once main has the migration commit, rollback refuses, --force too,
    // and changes nothing.
    git(&main, &["reset", "-q", "--hard", &base]);
    apply(&trial, &[]);
    let commit = git(&trial, &["rev-parse", "HEAD"]);
    git(&main, &["merge", "-q", "--ff-only", "migrate-0.7"]);
    // Every other branch with it is named: a local one called feat/HEAD
    // too, and a remote-tracking one, but not the remote's HEAD naming it.
    git(&main, &["branch", "feat/HEAD", &commit]);
    git(
        &main,
        &["update-ref", "refs/remotes/origin/migrate-0.7", &commit],
    );
    git(
        &main,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/migrate-0.7",
        ],
    );
    let migrated = snapshot(&trial);
    for args in [
        &["migrate", "--rollback"][..],
        &["migrate", "--rollback", "--force"][..],
    ] {
        let (code, out) = run(&trial, args);
        assert_eq!(code, 5, "{args:?}: {out}");
        assert!(
            codes(&out).contains(&"migrate.moved_on".to_string()),
            "{out}"
        );
        assert!(
            message(&out).starts_with(
                "refs/heads/feat/HEAD, refs/heads/main, refs/remotes/origin/migrate-0.7 \
                 already have the migration commit"
            ),
            "{out}"
        );
        assert_eq!(git(&trial, &["rev-parse", "HEAD"]), commit);
        assert_eq!(git(&main, &["rev-parse", "main"]), commit);
        assert_eq!(snapshot(&trial), migrated);
    }
    let (code, out) = run(&trial, &["migrate", "--status"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["stage"], "done", "{out}");

    // So does a commit on top of the migration, as before.
    git(&main, &["reset", "-q", "--hard", &base]);
    git(&main, &["branch", "-D", "-q", "feat/HEAD"]);
    git(
        &main,
        &["update-ref", "-d", "refs/remotes/origin/migrate-0.7"],
    );
    fs::write(trial.join("NOTES.md"), "later\n").expect("notes");
    git(&trial, &["add", "NOTES.md"]);
    crate::helpers::commit(&trial, "on top");
    let (code, out) = run(&trial, &["migrate", "--rollback"]);
    assert_eq!(code, 5, "{out}");
    assert!(
        codes(&out).contains(&"migrate.moved_on".to_string()),
        "{out}"
    );
}

#[test]
fn a_store_history_rollback_refuses_once_the_store_changed() {
    let dir = scratch();
    let repo = repo(&dir, "store");
    let before = snapshot(&repo);
    apply(&repo, &["--work-history", "store"]);
    let (code, out) = run(
        &repo,
        &[
            "msg",
            "send",
            "--to",
            "a-reviewer",
            "--kind",
            "note",
            "--text",
            "after",
        ],
    );
    assert_eq!(code, 0, "{out}");
    let (code, out) = run(&repo, &["migrate", "--rollback"]);
    assert_eq!(code, 5, "{out}");
    assert!(
        codes(&out).contains(&"migrate.store_changed".to_string()),
        "{out}"
    );
    // --force restores the store as it was, losing the message.
    let (code, out) = run(&repo, &["migrate", "--rollback", "--force"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(snapshot(&repo), before);
}

/// A rollback stopped once it started (its journal says rolling-back) runs
/// the same check again: once another branch has the migration commit it
/// refuses, --force too, before the store is read, and changes nothing.
#[test]
fn an_interrupted_rollback_refuses_once_another_branch_has_the_commit() {
    let dir = scratch();
    let main = repo(&dir, "main");
    let trial = dir.0.join("trial");
    let trial_arg = trial.to_str().expect("utf-8");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "migrate-0.7",
            trial_arg,
            "main",
        ],
    );
    let base = git(&trial, &["rev-parse", "HEAD"]);
    let before = snapshot(&trial);
    apply(&trial, &["--work-history", "store"]);
    let commit = git(&trial, &["rev-parse", "HEAD"]);
    let out = mdkg_env(
        &trial,
        &["migrate", "--rollback", "--json"],
        &[("MDKG_MIGRATE_CRASH_AFTER", "rolling-back")],
    );
    assert_eq!(out.status.code(), Some(86), "{out:?}");
    git(&main, &["merge", "-q", "--ff-only", "migrate-0.7"]);
    let store = main.join(".git/mdkg/coord.sqlite");
    let stored = fs::read(&store).expect("the store");
    let migrated = snapshot(&trial);
    for args in [
        &["migrate", "--rollback"][..],
        &["migrate", "--rollback", "--force"][..],
    ] {
        let (code, out) = run(&trial, args);
        assert_eq!(code, 5, "{args:?}: {out}");
        assert!(
            codes(&out).contains(&"migrate.moved_on".to_string()),
            "{out}"
        );
        assert!(message(&out).contains("refs/heads/main"), "{out}");
        assert_eq!(git(&trial, &["rev-parse", "HEAD"]), commit);
        assert_eq!(snapshot(&trial), migrated);
        assert_eq!(fs::read(&store).expect("the store"), stored, "{args:?}");
    }
    let (code, out) = run(&trial, &["migrate", "--status"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["stage"], "rolling-back", "{out}");
    // Once main lets go of it, the rollback finishes.
    git(&main, &["reset", "-q", "--hard", &base]);
    let (code, out) = run(&trial, &["migrate", "--rollback"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(git(&trial, &["rev-parse", "HEAD"]), base);
    assert_eq!(snapshot(&trial), before);
}
