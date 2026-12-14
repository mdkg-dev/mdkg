//! Upgrade safety end to end: an upgrade copies the store first and says
//! where, `store snapshots` lists the copies, and `store restore` puts one
//! back, refusing while anything has the store open and refusing copies it
//! can't trust.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

mod common;

struct Scratch(common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

fn scratch() -> Scratch {
    let dir = common::temp::dir("mdkg-cli-backup");
    Scratch(dir.canonical())
}

fn copy_tree(src: &Path, dest: &Path) {
    for entry in fs::read_dir(src).expect("read dir") {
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

fn isolated(cmd: &mut Command) -> &mut Command {
    common::without_launcher_env(cmd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
}

/// A repository with the basic graph committed on main.
fn repo(dir: &Scratch, name: &str) -> PathBuf {
    let repo = dir.0.join(name);
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    fs::create_dir_all(&repo).expect("repo");
    copy_tree(&conformance.join("base"), &repo);
    copy_tree(&conformance.join("cases/g01-valid-basic"), &repo);
    fs::remove_file(repo.join("commands")).ok();
    common::test_git::init(&repo, "main");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "init"]] {
        let out = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}");
    }
    repo
}

/// Runs the test build, told to upgrade any store, a managed one included.
fn run(repo: &Path, args: &[&str]) -> (i32, Value) {
    let mut all = vec!["--allow-store-upgrade"];
    all.extend_from_slice(args);
    run_as(Path::new(env!("CARGO_BIN_EXE_mdkg")), repo, &all)
}

fn run_as(exe: &Path, repo: &Path, args: &[&str]) -> (i32, Value) {
    run_switched(exe, repo, args, false)
}

/// [`run_as`], under the host's refuse-upgrade switch when `held`.
fn run_switched(exe: &Path, repo: &Path, args: &[&str], held: bool) -> (i32, Value) {
    let mut command = Command::new(exe);
    isolated(&mut command);
    if held {
        command.env(mdkg_coord_sqlite::REFUSE_UPGRADE_ENV, "1");
    }
    let out = command
        .arg("--root")
        .arg(repo)
        .args(["--as", "a"])
        .args(args)
        .arg("--json")
        .env("MDKG_NOW_MS", "1000")
        .output()
        .expect("run mdkg");
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "{args:?}: not JSON: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    common::conforms_envelope(&envelope);
    (out.status.code().unwrap_or(-1), envelope)
}

fn codes(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(String::from))
        .collect()
}

fn set_schema(db: &Path, version: &str) {
    rusqlite::Connection::open(db)
        .expect("store")
        .execute("UPDATE meta SET value = ?1 WHERE key = 'schema'", [version])
        .expect("schema");
}

fn scopes(status: &Value) -> Vec<String> {
    status["data"]["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["scope"].as_str().map(String::from))
        .collect()
}

#[test]
fn an_upgrade_copies_the_store_and_a_restore_puts_it_back() {
    let dir = scratch();
    let repo = repo(&dir, "repo");
    let db = repo.join(".git/mdkg/coord.sqlite");
    let (code, out) = run(&repo, &["claim", "task-1"]);
    assert_eq!(code, 0, "{out}");
    set_schema(&db, "1");

    // The command that upgrades the store says so, and where the copy is.
    let (code, out) = run(&repo, &["renew"]);
    assert_eq!(code, 0, "{out}");
    let notice = out["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["code"] == "coord.store_upgraded")
        .unwrap_or_else(|| panic!("no upgrade notice: {out}"));
    let copy = db.with_file_name("coord.sqlite.pre-1+msg5-to-10+msg5.sqlite");
    assert!(
        notice["message"]
            .as_str()
            .is_some_and(|m| m.contains("coord.sqlite.pre-1+msg5-to-10+msg5.sqlite")),
        "{out}"
    );
    assert!(copy.exists());
    let (_, out) = run(&repo, &["status"]);
    assert!(
        !codes(&out).contains(&"coord.store_upgraded".to_string()),
        "once: {out}"
    );

    let (code, out) = run(&repo, &["store", "snapshots"]);
    assert_eq!(code, 0, "{out}");
    let listed = &out["data"]["snapshots"][0];
    assert_eq!(listed["schema"], "1", "{out}");
    assert_eq!(listed["restorable"], true, "{out}");

    // Work after the upgrade, then the copy back.
    let (code, out) = run(&repo, &["claim", "task-2"]);
    assert_eq!(code, 0, "{out}");

    // Not while anything has the store open.
    {
        let held = rusqlite::Connection::open(&db).expect("open");
        let _: String = held
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                r.get(0)
            })
            .expect("read");
        let (code, out) = run(
            &repo,
            &[
                "store",
                "restore",
                "coord.sqlite.pre-1+msg5-to-10+msg5.sqlite",
            ],
        );
        assert_eq!(
            (code, codes(&out)),
            (5, vec!["coord.store_failed".to_string()]),
            "{out}"
        );
        assert!(
            out["diagnostics"][0]["message"]
                .as_str()
                .is_some_and(|m| m.contains("another process")),
            "{out}"
        );
    }

    let (code, out) = run(
        &repo,
        &[
            "store",
            "restore",
            "coord.sqlite.pre-1+msg5-to-10+msg5.sqlite",
        ],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["replaced"], "10+msg5", "{out}");
    assert_eq!(out["data"]["restored"], "1+msg5", "{out}");
    assert!(
        codes(&out).contains(&"coord.store_restored".to_string()),
        "the restored store is older: {out}"
    );
    let previous = PathBuf::from(out["data"]["previous"].as_str().expect("previous"));
    assert!(previous.exists(), "{out}");
    // The restored store is the copy: task-1 held, task-2 not; it
    // upgrades again on a writer, copying first.
    let (code, out) = run(&repo, &["renew"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        codes(&out).contains(&"coord.store_upgraded".to_string()),
        "{out}"
    );
    let (code, out) = run(&repo, &["status", "--all"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(scopes(&out), vec![".mdkg/work/task-1-basic.md"], "{out}");

    // Copies it can't trust: a newer build's, another repository's, and a
    // store that isn't a copy.
    let newer = db.with_file_name("coord.sqlite.pre-11-to-12.sqlite");
    fs::copy(&copy, &newer).expect("copy");
    set_schema(&newer, "11");
    let (code, out) = run(&repo, &["store", "restore", newer.to_str().expect("utf-8")]);
    assert_eq!(code, 5, "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("newer build")),
        "{out}"
    );
    let other = self::repo(&dir, "other");
    let (code, out) = run(&other, &["renew"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run(&other, &["store", "restore", copy.to_str().expect("utf-8")]);
    assert_eq!(code, 5, "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("not of this repository's store")),
        "{out}"
    );
    let other_db = other.join(".git/mdkg/coord.sqlite");
    let (code, out) = run(
        &repo,
        &["store", "restore", other_db.to_str().expect("utf-8")],
    );
    assert_eq!(code, 5, "{out}");
}

/// Marks the store of `repo` managed, in the machine-local config beside it.
fn mark_managed(repo: &Path) {
    fs::write(
        repo.join(".git/mdkg/config.local.json"),
        r#"{"coordination": {"store": {"managed": true}}}"#,
    )
    .expect("marker");
}

/// The store says who upgrades it, never where the binary is. The build in
/// the Cargo build folder and the same binary copied out of it (as
/// `cargo install` and the package managers do) behave the same: both refuse
/// a store marked managed, changing nothing, until `--allow-store-upgrade`;
/// both upgrade an unmarked one unasked. No code path reads the install
/// location for policy.
#[test]
fn the_store_marker_decides_upgrades_wherever_the_binary_is() {
    let dir = scratch();
    let built = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let bin = dir.0.join("bin");
    fs::create_dir_all(&bin).expect("bin");
    let installed = bin.join("mdkg");
    fs::copy(built, &installed).expect("install");
    for (name, exe) in [("built", built), ("installed", &*installed)] {
        let repo = repo(&dir, name);
        let db = repo.join(".git/mdkg/coord.sqlite");
        // A new store is no upgrade, managed or not.
        let (code, out) = run_as(exe, &repo, &["claim", "task-1"]);
        assert_eq!(code, 0, "{name}: {out}");
        mark_managed(&repo);
        set_schema(&db, "1");
        // Writing commands refuse it with `store.upgrade_refused`, and plain
        // reads (`show`) refuse without upgrading; neither changes the store.
        let before = store_state(&db);
        for args in [
            &["renew"][..],
            &["claim", "task-2"],
            &["update", "task-1", "--status", "blocked"],
        ] {
            let (code, out) = run_as(exe, &repo, args);
            assert_ne!(code, 0, "{name} {args:?}: {out}");
            assert_eq!(codes(&out), vec!["store.upgrade_refused"], "{name}: {out}");
            let d = &out["diagnostics"][0];
            assert!(
                d["message"].as_str().is_some_and(|m| {
                    m.contains("coordination.store.managed") && m.contains("1+msg5")
                }),
                "{out}"
            );
            assert!(
                d["hint"].as_str().is_some_and(|h| {
                    h.contains("restart the service that manages this store")
                        && h.contains("--allow-store-upgrade")
                }),
                "{out}"
            );
            assert!(before == store_state(&db), "{name} {args:?} changed it");
        }
        let (code, out) = run_as(exe, &repo, &["show", "task-1"]);
        assert_eq!(code, 4, "{name} show: {out}");
        assert_eq!(codes(&out), vec!["coord.store_failed"], "{name}: {out}");
        assert!(before == store_state(&db), "{name} show changed it");
        // Told to, it upgrades the managed store, copying first.
        let (code, out) = run_as(exe, &repo, &["--allow-store-upgrade", "renew"]);
        assert_eq!(code, 0, "{name}: {out}");
        assert!(
            codes(&out).contains(&"coord.store_upgraded".to_string()),
            "{out}"
        );
        // Unmarked, either upgrades unasked; `status` never upgrades.
        fs::remove_file(repo.join(".git/mdkg/config.local.json")).expect("unmark");
        set_schema(&db, "1");
        let (code, out) = run_as(exe, &repo, &["status"]);
        assert_eq!(code, 4, "status never upgrades: {out}");
        assert!(
            out["diagnostics"][0]["hint"]
                .as_str()
                .is_some_and(|m| m.contains("renew")),
            "{out}"
        );
        let (code, out) = run_as(exe, &repo, &["renew"]);
        assert_eq!(code, 0, "{name}: {out}");
        assert!(
            codes(&out).contains(&"coord.store_upgraded".to_string()),
            "{out}"
        );
        // A marker that isn't a boolean refuses the open, naming it.
        fs::write(
            repo.join(".git/mdkg/config.local.json"),
            r#"{"coordination": {"store": {"managed": "yes"}}}"#,
        )
        .expect("marker");
        let (code, out) = run_as(exe, &repo, &["renew"]);
        assert_ne!(code, 0, "{out}");
        assert_eq!(codes(&out), vec!["config.invalid"], "{name}: {out}");
    }
}

/// The store's file and WAL bytes, and the names beside it but its
/// SQLite side files, which an open's version check may leave empty (a
/// refusing open may still keep SQLite's own WAL index, as `Upgrade::Refuse`
/// says): any content in the WAL shows in its bytes.
fn store_state(db: &Path) -> (Vec<u8>, Vec<u8>, Vec<String>) {
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    let mut names: Vec<String> = fs::read_dir(db.parent().expect("dir"))
        .expect("dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.ends_with("-shm") && !n.ends_with("-wal"))
        .collect();
    names.sort();
    (
        fs::read(db).expect("store bytes"),
        fs::read(wal).unwrap_or_default(),
        names,
    )
}

/// Under the host's switch (`MDKG_REFUSE_STORE_UPGRADE`, which the host sets
/// on every mdkg process it starts), a build that would upgrade an older
/// store on its own, or told to with `--allow-store-upgrade`, refuses it on
/// every writable open with `store.upgrade_refused`, naming the host's
/// activation, and the store's bytes are as they were, with no copy taken.
/// Without the switch, the same builds upgrade it as before.
#[test]
fn the_refuse_upgrade_switch_holds_every_upgrade_and_leaves_the_store_untouched() {
    let dir = scratch();
    let repo = repo(&dir, "repo");
    let db = repo.join(".git/mdkg/coord.sqlite");
    let built = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    // A new store is no upgrade, under the switch too.
    let (code, out) = run_switched(built, &repo, &["claim", "task-1"], true);
    assert_eq!(code, 0, "{out}");
    set_schema(&db, "1");
    let bin = dir.0.join("bin");
    fs::create_dir_all(&bin).expect("bin");
    let installed = bin.join("mdkg");
    fs::copy(built, &installed).expect("install");

    let before = store_state(&db);
    for (exe, flag) in [
        (&*installed, None),
        (built, None),
        (built, Some("--allow-store-upgrade")),
    ] {
        for args in [
            &["renew"][..],
            &["claim", "task-2"],
            &["update", "task-1", "--status", "blocked"],
        ] {
            let all: Vec<&str> = flag.into_iter().chain(args.iter().copied()).collect();
            let (code, out) = run_switched(exe, &repo, &all, true);
            assert_ne!(code, 0, "{all:?}: {out}");
            assert_eq!(codes(&out), vec!["store.upgrade_refused"], "{all:?}: {out}");
            let d = &out["diagnostics"][0];
            assert!(
                d["message"].as_str().is_some_and(|m| {
                    m.contains("MDKG_REFUSE_STORE_UPGRADE") && m.contains("1+msg5")
                }),
                "{out}"
            );
            assert!(
                d["hint"].as_str().is_some_and(|h| {
                    h.contains("restart the service that manages this store")
                        && h.contains("activation")
                        && !h.contains("--allow-store-upgrade")
                }),
                "{out}"
            );
            let after = store_state(&db);
            assert!(before.0 == after.0, "{all:?} changed the store's bytes");
            assert!(before.1 == after.1, "{all:?} changed the WAL");
            assert_eq!(before.2, after.2, "{all:?}");
        }
        let show_args: Vec<&str> = flag.into_iter().chain(["show", "task-1"]).collect();
        let (code, out) = run_switched(exe, &repo, &show_args, true);
        assert_eq!(code, 4, "{show_args:?}: {out}");
        assert_eq!(
            codes(&out),
            vec!["coord.store_failed"],
            "{show_args:?}: {out}"
        );
        let after = store_state(&db);
        assert!(
            before.0 == after.0,
            "{show_args:?} changed the store's bytes"
        );
        assert!(before.1 == after.1, "{show_args:?} changed the WAL");
        assert_eq!(before.2, after.2, "{show_args:?}");
    }

    // Without the switch, an unmarked store is upgraded unasked by either
    // binary (no policy reads where it's installed), copying first.
    let (code, out) = run_as(built, &repo, &["renew"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        codes(&out).contains(&"coord.store_upgraded".to_string()),
        "{out}"
    );
}
