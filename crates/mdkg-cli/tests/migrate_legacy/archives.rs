//! Legacy archives: migrated as nodes, their folders kept byte for byte.

use std::fs;
use std::path::Path;

use crate::fixture::repo;
use crate::helpers::{
    apply, codes, commit, dry_run, field, git, id_of, mdkg_env, message, run, scratch, shown,
    snapshot,
};

#[test]
fn a_legacy_archive_resolves_after_migration_and_its_sidecar_and_zip_stay_as_they_were() {
    let dir = scratch();
    let repo = repo(&dir, "archive");
    let before = snapshot(&repo);
    let sidecar = ".mdkg/archive/archive.fixture/notes.txt.md";
    let zip = ".mdkg/archive/archive.fixture/notes.txt.zip";

    let out = apply(&repo, &[]);
    // The plan writes the archive's node and leaves the sidecar alone.
    let written: Vec<&str> = out["data"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert!(
        written.contains(&".mdkg/work/archive/archive.fixture/notes.txt.md"),
        "{written:?}"
    );
    assert!(
        !written.iter().any(|p| p.starts_with(".mdkg/archive/")),
        "{written:?}"
    );
    // The sidecar and the ZIP are byte for byte as they were.
    let after = snapshot(&repo);
    assert_eq!(after[sidecar], before[sidecar]);
    assert_eq!(after[zip], before[zip]);
    // The archive's node is in the graph, by its new id and its 0.6 id.
    let node = fs::read_to_string(repo.join(".mdkg/work/archive/archive.fixture/notes.txt.md"))
        .expect("the archive's node");
    let id = id_of(&node);
    assert!(id.starts_with("archive-"), "{node}");
    assert_eq!(field(&node, "legacy_id"), "archive.fixture");
    assert_eq!(
        field(&node, "artifacts"),
        "[.mdkg/archive/archive.fixture/]"
    );
    assert_eq!(field(&node, "compressed_path"), "notes.txt.zip");
    assert!(
        node.contains("\n# Provenance\n\nCopied by hand.\n"),
        "{node}"
    );
    assert_eq!(shown(&repo, "archive.fixture"), Ok(id.clone()));
    assert_eq!(shown(&repo, &id), Ok(id.clone()));
    let (code, out) = run(&repo, &["validate"]);
    assert_eq!(code, 0, "{out}");

    // Rollback puts back exactly the tree that was there.
    let (code, out) = run(&repo, &["migrate", "--rollback"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(snapshot(&repo), before);
}

/// Commits the worktree's changes.
fn commit_all(repo: &Path, what: &str) {
    git(repo, &["add", "-A"]);
    commit(repo, what);
}

/// A sidecar that's a link is refused before it's read, though what it
/// names is a sidecar that would migrate.
#[test]
fn a_sidecar_behind_a_link_is_refused_unread() {
    let dir = scratch();
    let repo = repo(&dir, "link");
    let sidecar = repo.join(".mdkg/archive/archive.fixture/notes.txt.md");
    let outside = dir.0.join("outside.md");
    fs::rename(&sidecar, &outside).expect("move");
    std::os::unix::fs::symlink(&outside, &sidecar).expect("link");
    commit_all(&repo, "link");
    let (code, out) = run(&repo, &["migrate", "--dry-run"]);
    assert_eq!(code, 4, "{out}");
    assert!(
        codes(&out).contains(&"migrate.unsupported".to_string()),
        "{out}"
    );
    assert!(message(&out).contains("is a symbolic link"), "{out}");
}

/// A link added to the graph folder after the plan (a resumed apply) is
/// refused before anything is staged through it.
#[test]
fn a_resumed_apply_refuses_a_link_added_since_the_plan() {
    let dir = scratch();
    let repo = repo(&dir, "resumed");
    let hash = dry_run(&repo, &[]);
    let out = mdkg_env(
        &repo,
        &["migrate", "--apply", &hash, "--json"],
        &[("MDKG_MIGRATE_CRASH_AFTER", "built")],
    );
    assert_eq!(out.status.code(), Some(86), "{out:?}");
    let outside = dir.0.join("outside");
    fs::create_dir_all(&outside).expect("outside");
    let link = repo.join(".mdkg/work/archive");
    std::os::unix::fs::symlink(&outside, &link).expect("link");
    let (code, out) = run(&repo, &["migrate", "--apply", &hash]);
    assert_ne!(code, 0, "{out}");
    assert!(
        codes(&out).contains(&"migrate.unsupported".to_string()),
        "{out}"
    );
    assert!(
        message(&out).contains("symbolic links: work/archive"),
        "{out}"
    );
    assert_eq!(fs::read_dir(&outside).expect("outside").count(), 0);
    // Without it, the same apply finishes.
    fs::remove_file(&link).expect("unlink");
    let (code, out) = run(&repo, &["migrate", "--apply", &hash]);
    assert_eq!(code, 0, "{out}");
    assert!(
        repo.join(".mdkg/work/archive/archive.fixture/notes.txt.md")
            .is_file()
    );
}

/// `--rewrite-refs` leaves every file in an archive folder as it is, an
/// instruction file's name and all; one directly beside a sidecar is a
/// second sidecar, which stops the plan.
#[test]
fn rewrite_refs_leaves_archive_folders_as_they_are() {
    let dir = scratch();
    let repo = repo(&dir, "rewrite");
    let mention = "Start with task-1.\n";
    let archived = [
        ".mdkg/archive/AGENTS.md",
        ".mdkg/archive/archive.fixture/notes/AGENTS.md",
        ".mdkg/archive/archive.fixture/notes/CLAUDE.md",
    ];
    for path in ["AGENTS.md"].iter().chain(&archived) {
        let path = repo.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        fs::write(path, mention).expect("instructions");
    }
    commit_all(&repo, "instructions");
    let (code, out) = run(&repo, &["migrate", "--dry-run"]);
    assert_eq!(code, 0, "{out}");
    let patched: Vec<&str> = out["data"]["patch"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(patched, ["AGENTS.md"], "{out}");
    let hash = out["data"]["plan"].as_str().expect("plan").to_string();
    let (code, out) = run(&repo, &["migrate", "--apply", &hash, "--rewrite-refs"]);
    assert_eq!(code, 0, "{out}");
    assert_ne!(
        fs::read_to_string(repo.join("AGENTS.md")).expect("agents"),
        mention
    );
    for path in archived {
        assert_eq!(
            fs::read_to_string(repo.join(path)).expect(path),
            mention,
            "{path}"
        );
    }

    let repo = crate::fixture::repo(&dir, "beside");
    fs::write(
        repo.join(".mdkg/archive/archive.fixture/AGENTS.md"),
        mention,
    )
    .expect("beside");
    commit_all(&repo, "beside");
    let (code, out) = run(&repo, &["migrate", "--dry-run"]);
    assert_eq!(code, 4, "{out}");
    assert!(message(&out).contains("holds 2 markdown files"), "{out}");
}

/// An archive's ignored payload (`source/`, which git doesn't hold) edited,
/// added or removed since the migration stops the rollback, --force too,
/// and stays; put back, the rollback goes through.
#[test]
fn a_rollback_keeps_ignored_archive_payloads_changed_since() {
    let dir = scratch();
    let repo = repo(&dir, "payload");
    let source = repo.join(".mdkg/archive/archive.fixture/source");
    fs::create_dir_all(&source).expect("source");
    fs::write(source.join("notes.txt"), "notes\n").expect("payload");
    assert_eq!(git(&repo, &["status", "--porcelain"]), "", "ignored");
    let before = snapshot(&repo);
    apply(&repo, &[]);
    let node = repo.join(".mdkg/work/archive/archive.fixture/notes.txt.md");
    let refused = |what: &str| {
        for args in [
            &["migrate", "--rollback"][..],
            &["migrate", "--rollback", "--force"][..],
        ] {
            let (code, out) = run(&repo, args);
            assert_ne!(code, 0, "{what}: {out}");
            assert!(
                codes(&out).contains(&"migrate.dirty".to_string()),
                "{what}: {out}"
            );
            assert!(
                message(&out).contains(".mdkg/archive/ changed"),
                "{what}: {out}"
            );
            assert!(node.is_file(), "{what}: the migrated graph stays");
        }
    };
    fs::write(source.join("notes.txt"), "edited\n").expect("edit");
    refused("an edit");
    assert_eq!(
        fs::read_to_string(source.join("notes.txt")).expect("kept"),
        "edited\n"
    );
    fs::write(source.join("notes.txt"), "notes\n").expect("put back");
    fs::write(source.join("extra.txt"), "extra\n").expect("add");
    refused("an addition");
    assert_eq!(
        fs::read_to_string(source.join("extra.txt")).expect("kept"),
        "extra\n"
    );
    fs::remove_file(source.join("extra.txt")).expect("remove extra");
    fs::remove_file(source.join("notes.txt")).expect("remove");
    refused("a removal");
    fs::write(source.join("notes.txt"), "notes\n").expect("put back");
    let (code, out) = run(&repo, &["migrate", "--rollback"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(snapshot(&repo), before);
}
