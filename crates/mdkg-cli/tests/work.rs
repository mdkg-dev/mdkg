//! The work-state commands end to end (task-39): `anchor` commits the
//! store's chain head, `export --work` writes a bundle, and `verify`
//! checks a bundle with no repository, or the store, against an anchor.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

mod common;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

fn scratch() -> Scratch {
    let dir = common::temp::dir("mdkg-cli-work");
    Scratch(fs::canonicalize(dir).expect("canonical"))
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

fn repo(dir: &Scratch) -> PathBuf {
    let repo = dir.0.join("repo");
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    fs::create_dir_all(&repo).expect("repo");
    copy_tree(&conformance.join("base"), &repo);
    copy_tree(&conformance.join("cases/g01-valid-basic"), &repo);
    fs::remove_file(repo.join("commands")).ok();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        let out = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}");
    }
    repo
}

/// Runs `mdkg` in `cwd` with `args` and `--json`.
fn run_in(cwd: &Path, args: &[&str]) -> (i32, Value) {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(cwd)
        .args(["--as", "a"])
        .args(args)
        .arg("--json")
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

#[test]
fn anchor_export_and_verify() {
    let dir = scratch();
    let repo = repo(&dir);
    let (code, out) = run_in(&repo, &["claim", "task-1"]);
    assert_eq!(code, 0, "{out}");

    // No anchor yet: the chain verifies, with a warning.
    let (code, out) = run_in(&repo, &["verify"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(codes(&out), ["log.anchor_missing"], "{out}");
    let store = out["data"]["store"].as_str().expect("store").to_string();

    let (code, out) = run_in(&repo, &["anchor"]);
    assert_eq!(code, 0, "{out}");
    let anchor_file = repo.join(format!(".mdkg/anchors/{store}.json"));
    assert!(anchor_file.is_file());
    assert_eq!(
        out["data"]["path"],
        format!(".mdkg/anchors/{store}.json"),
        "{out}"
    );
    let anchored = out["data"]["seq"].as_u64().expect("seq");
    let text = fs::read_to_string(&anchor_file).expect("anchor");
    assert!(text.starts_with("{\"format\":\"mdkg-anchor\""), "{text}");
    // The graph reads past its anchors.
    let (code, v) = run_in(&repo, &["validate"]);
    assert_eq!(code, 0, "{v}");
    assert!(
        !v.to_string().contains("anchors"),
        "validate ignores .mdkg/anchors: {v}"
    );

    // More work after the anchor: still verifies against it.
    let (code, out) = run_in(&repo, &["release", "task-1"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_in(&repo, &["verify"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["anchored"], anchored, "{out}");
    assert!(out["data"]["count"].as_u64() > Some(anchored), "{out}");

    // The bundle verifies with no repository, against the anchor.
    let bundle = dir.0.join("work.jsonl");
    let b = bundle.to_str().expect("utf-8");
    let (code, out) = run_in(&repo, &["export", "--work", "--out", b]);
    assert_eq!(code, 0, "{out}");
    let (code, again) = run_in(&repo, &["export", "--work", "--out", b]);
    assert_ne!(code, 0, "{again}");
    assert_eq!(codes(&again), ["io.write_failed"], "{again}");
    let outside = dir.0.join("elsewhere");
    fs::create_dir_all(&outside).expect("dir");
    let a = anchor_file.to_str().expect("utf-8");
    let (code, v) = run_in(&outside, &["verify", b, "--anchor", a]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["source"], "bundle");
    assert_eq!(v["data"]["head"], out["data"]["head"], "{v}");
    assert_eq!(v["data"]["anchored"], anchored, "{v}");

    // A changed record fails, exit 2.
    let tampered = dir.0.join("tampered.jsonl");
    let changed = fs::read_to_string(&bundle).expect("bundle").replacen(
        "\"actor\":\"a\"",
        "\"actor\":\"z\"",
        1,
    );
    fs::write(&tampered, changed).expect("write");
    let (code, v) = run_in(&outside, &["verify", tampered.to_str().expect("utf-8")]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(codes(&v), ["log.broken"], "{v}");

    // `export` needs `--work`.
    let (code, v) = run_in(&repo, &["export"]);
    assert_eq!(code, 1, "{v}");
}

/// Relative paths are the caller's: a bundle, an anchor and a store copy
/// named from a folder outside the graph, with `--root`, resolve there,
/// never in the graph's folder.
#[test]
fn relative_paths_resolve_in_the_callers_folder() {
    let dir = scratch();
    let repo = repo(&dir);
    let root = repo.to_str().expect("utf-8");
    let (code, out) = run_in(&repo, &["claim", "task-1"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_in(&repo, &["anchor"]);
    assert_eq!(code, 0, "{out}");
    let store = out["data"]["store"].as_str().expect("store").to_string();
    let anchored = out["data"]["seq"].as_u64().expect("seq");
    let outside = dir.0.join("elsewhere");
    fs::create_dir_all(&outside).expect("dir");
    fs::copy(
        repo.join(format!(".mdkg/anchors/{store}.json")),
        outside.join("anchor.json"),
    )
    .expect("copy anchor");

    // The bundle lands in the caller's folder, and verifies from there.
    let (code, out) = run_in(
        &outside,
        &["--root", root, "export", "--work", "--out", "work.jsonl"],
    );
    assert_eq!(code, 0, "{out}");
    assert!(outside.join("work.jsonl").is_file());
    assert!(!repo.join("work.jsonl").exists());
    let (code, v) = run_in(
        &outside,
        &[
            "--root",
            root,
            "verify",
            "work.jsonl",
            "--anchor",
            "anchor.json",
        ],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["source"], "bundle", "{v}");
    assert_eq!(v["data"]["anchored"], anchored, "{v}");
    // The store, against an anchor named relative to the caller.
    let (code, v) = run_in(
        &outside,
        &["--root", root, "verify", "--anchor", "anchor.json"],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["source"], "store", "{v}");
    assert_eq!(v["data"]["anchored"], anchored, "{v}");
    // Not found in the graph's folder, where no such file is.
    let (code, v) = run_in(&repo, &["verify", "work.jsonl"]);
    assert_eq!(code, 3, "{v}");
    assert_eq!(codes(&v), ["io.read_failed"], "{v}");

    // A copy named relative to the caller restores; a bare name that
    // isn't there is a copy beside the store.
    let db = repo.join(".git/mdkg/coord.sqlite");
    let copy = mdkg_coord_sqlite::snapshot(&db, "test").expect("snapshot");
    fs::copy(&copy, outside.join("copy.sqlite")).expect("copy");
    let (code, out) = run_in(
        &outside,
        &["--root", root, "store", "restore", "copy.sqlite"],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out["data"]["restored_from"],
        outside.join("copy.sqlite").display().to_string(),
        "{out}"
    );
    let name = copy.file_name().and_then(|n| n.to_str()).expect("name");
    let (code, out) = run_in(&outside, &["--root", root, "store", "restore", name]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out["data"]["restored_from"],
        copy.display().to_string(),
        "{out}"
    );
    let (code, out) = run_in(&outside, &["--root", root, "store", "snapshots"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["store"], db.display().to_string(), "{out}");
}

/// A crashed writer left the store in rollback mode with a hot journal:
/// `export --work`, a kernel operation, recovers it through the graph's
/// writable open (which reads the versions from a recovered copy first)
/// and exports the last committed state, leaving no copy behind.
#[test]
fn export_recovers_a_hot_journal() {
    let dir = scratch();
    let repo = repo(&dir);
    let (code, out) = run_in(&repo, &["claim", "task-1"]);
    assert_eq!(code, 0, "{out}");
    let store = repo.join(".git/mdkg/coord.sqlite");
    let journal = store.with_file_name("coord.sqlite-journal");
    {
        let writer = rusqlite::Connection::open(&store).expect("writer");
        writer
            .execute_batch(
                "PRAGMA journal_mode=DELETE; PRAGMA cache_size=1; BEGIN IMMEDIATE;
                 CREATE TABLE spill(x TEXT);",
            )
            .expect("rollback mode");
        for _ in 0..200 {
            writer
                .execute("INSERT INTO spill(x) VALUES (?1)", ["x".repeat(4000)])
                .expect("spill pages");
        }
        let database = fs::read(&store).expect("hot database");
        let hot = fs::read(&journal).expect("hot journal");
        writer.execute_batch("ROLLBACK;").expect("rollback");
        drop(writer);
        fs::write(&store, database).expect("crash the database");
        fs::write(&journal, hot).expect("crash the journal");
    }

    let (code, out) = run_in(&repo, &["export", "--work", "--out", "bundle.jsonl"]);
    assert_eq!(code, 0, "{out}");
    assert!(out["data"]["count"].as_u64().expect("count") > 0, "{out}");
    assert!(repo.join("bundle.jsonl").is_file(), "{out}");
    assert!(!journal.exists(), "the journal is rolled back: {out}");
    let copies = fs::read_dir(store.parent().expect("store folder"))
        .expect("store folder")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".recover-"))
        .count();
    assert_eq!(copies, 0, "no recovery copy left");
}

/// `export` runs in the kernel's library, and still writes a relative
/// `--out`, and its default file, in the caller's folder (here outside
/// the graph, named by `--root`), reporting the path as it was given.
#[test]
fn export_writes_relative_paths_in_the_callers_folder() {
    let dir = scratch();
    let repo = repo(&dir);
    let (code, out) = run_in(&repo, &["claim", "task-1"]);
    assert_eq!(code, 0, "{out}");
    // The caller's folder is outside the graph, which --root names.
    let sub = dir.0.join("elsewhere");
    fs::create_dir_all(&sub).expect("folder");
    let root = repo.to_str().expect("utf-8");

    let (code, out) = run_in(
        &sub,
        &["--root", root, "export", "--work", "--out", "bundle.jsonl"],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["path"], "bundle.jsonl", "{out}");
    assert!(sub.join("bundle.jsonl").is_file(), "{out}");
    assert!(!repo.join("bundle.jsonl").exists(), "{out}");

    let (code, out) = run_in(&sub, &["--root", root, "export", "--work"]);
    assert_eq!(code, 0, "{out}");
    let named = out["data"]["path"].as_str().expect("path").to_string();
    let store = out["data"]["store"].as_str().expect("store");
    let count = out["data"]["count"].as_u64().expect("count");
    assert_eq!(named, format!("mdkg-work-{store}-{count}.jsonl"), "{out}");
    assert!(sub.join(&named).is_file(), "{out}");

    // Once there, the file is refused unless --force replaces it.
    let (code, again) = run_in(
        &sub,
        &["--root", root, "export", "--work", "--out", "bundle.jsonl"],
    );
    assert_eq!(code, 4, "{again}");
    assert_eq!(codes(&again), ["io.write_failed"], "{again}");
    let (code, out) = run_in(
        &sub,
        &[
            "--root",
            root,
            "export",
            "--work",
            "--out",
            "bundle.jsonl",
            "--force",
        ],
    );
    assert_eq!(code, 0, "{out}");
}

/// The records of the bundle `repo`'s store exports, oldest first.
fn records(repo: &Path, dir: &Scratch, name: &str) -> Vec<Value> {
    let bundle = dir.0.join(name);
    let (code, out) = run_in(
        repo,
        &["export", "--work", "--out", bundle.to_str().expect("utf-8")],
    );
    assert_eq!(code, 0, "{out}");
    fs::read_to_string(&bundle)
        .expect("bundle")
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v.get("kind").is_some())
        .collect()
}

/// A caller's W3C traceparent, from `--traceparent` or `$TRACEPARENT`,
/// goes into the body of every record its command writes: the lease
/// records here, under the standard key. The flag wins over the variable,
/// and an invalid value is refused before anything is written.
#[test]
fn records_carry_the_callers_traceparent() {
    let dir = scratch();
    let repo = repo(&dir);
    let from_env = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let from_flag = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let run_env = |args: &[&str], traceparent: &str| -> (i32, Value) {
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(&repo)
            .env("TRACEPARENT", traceparent)
            .args(["--as", "a"])
            .args(args)
            .arg("--json")
            .output()
            .expect("run mdkg");
        let envelope: Value = serde_json::from_slice(&out.stdout).expect("json");
        (out.status.code().unwrap_or(-1), envelope)
    };
    let (code, out) = run_env(&["claim", "task-1"], from_env);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_env(&["renew"], from_env);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_env(&["release", "task-1", "--traceparent", from_flag], from_env);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_env(&["update", "task-1", "--status", "blocked"], from_env);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_env(
        &[
            "msg",
            "send",
            "--to",
            "b",
            "--kind",
            "note",
            "--text",
            "hello",
            "--traceparent",
            from_flag,
        ],
        from_env,
    );
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_in(&repo, &["claim", "task-2"]);
    assert_eq!(code, 0, "{out}");
    let before = records(&repo, &dir, "before.jsonl").len();

    // An invalid flag is a usage error, and writes nothing; an invalid
    // variable is ignored, as W3C Trace Context says of a bad header.
    let (code, out) = run_in(&repo, &["claim", "README.md", "--traceparent", "00-xyz"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(codes(&out), ["usage.invalid_arguments"], "{out}");
    let (code, out) = run_env(&["claim", "README.md"], "not-a-traceparent");
    assert_eq!(code, 0, "{out}");

    let all = records(&repo, &dir, "after.jsonl");
    assert_eq!(all.len(), before + 1, "only README.md's claim was added");
    let trace_of = |kind: &str, subject: &str| -> Vec<Option<String>> {
        all.iter()
            .filter(|r| r["kind"] == kind)
            .filter(|r| r["subject"].to_string().contains(subject))
            .map(|r| r["body"]["traceparent"].as_str().map(String::from))
            .collect()
    };
    assert_eq!(trace_of("lease.claim", "task-1"), [Some(from_env.into())]);
    assert_eq!(trace_of("lease.renew", "task-1"), [Some(from_env.into())]);
    assert_eq!(
        trace_of("lease.release", "task-1"),
        [Some(from_flag.into())]
    );
    assert_eq!(trace_of("work.status", "task-1"), [Some(from_env.into())]);
    assert_eq!(trace_of("msg.send", "msg:"), [Some(from_flag.into())]);
    assert_eq!(trace_of("lease.claim", "task-2"), [None]);
    assert_eq!(trace_of("lease.claim", "README.md"), [None]);
}

/// A store restored from an older copy no longer holds the anchored
/// record: verify and anchor say so, and `anchor --force` re-anchors.
#[test]
fn a_restored_store_contradicts_its_anchor() {
    let dir = scratch();
    let repo = repo(&dir);
    let (code, out) = run_in(&repo, &["claim", "task-1"]);
    assert_eq!(code, 0, "{out}");
    let db = repo.join(".git/mdkg/coord.sqlite");
    let copy = mdkg_coord_sqlite::snapshot(&db, "test").expect("snapshot");
    let (code, out) = run_in(&repo, &["release", "task-1"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_in(&repo, &["anchor"]);
    assert_eq!(code, 0, "{out}");

    let (code, out) = run_in(&repo, &["store", "restore", copy.to_str().expect("utf-8")]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_in(&repo, &["verify"]);
    assert_eq!(code, 2, "{out}");
    assert_eq!(codes(&out), ["log.anchor_mismatch"], "{out}");
    let (code, out) = run_in(&repo, &["anchor"]);
    assert_eq!(code, 2, "{out}");
    assert_eq!(codes(&out), ["log.anchor_mismatch"], "{out}");
    let (code, out) = run_in(&repo, &["anchor", "--force"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(codes(&out), ["log.anchor_mismatch"], "a warning: {out}");
    assert!(out["data"]["previous"].is_object(), "{out}");
    let (code, out) = run_in(&repo, &["verify"]);
    assert_eq!((code, codes(&out)), (0, vec![]), "{out}");
}

/// `goal done` anchors the chain and says so (edd-6 W2).
#[test]
fn a_goal_done_anchors_the_chain() {
    let dir = scratch();
    let repo = repo(&dir);
    let (code, out) = run_in(&repo, &["new", "goal", "Ship", "it"]);
    assert_eq!(code, 0, "{out}");
    let goal = out["data"]["node"]["id"].as_str().expect("id").to_string();
    // Recorded on the branch, as `done` records nodes.
    let (code, out) = run_in(&repo, &["claim", &goal]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run_in(&repo, &["goal", "done", &goal]);
    assert_eq!(code, 0, "{out}");
    let notice = out["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["code"] == "log.anchored")
        .unwrap_or_else(|| panic!("no anchor notice: {out}"));
    assert_eq!(notice["severity"], "info", "{out}");
    let (code, out) = run_in(&repo, &["verify"]);
    assert_eq!((code, codes(&out)), (0, vec![]), "anchored: {out}");
}

#[test]
fn anchor_text_counts_actors_and_json_keeps_the_complete_list() {
    let dir = scratch();
    let repo = repo(&dir);
    // Seed a genuine journal without hundreds of CLI subprocesses.
    let mut actors: Vec<String> = (0..160)
        .map(|i| {
            mdkg_run::mail::CliMail::new(
                env!("CARGO_BIN_EXE_mdkg").into(),
                repo.clone(),
                if i % 2 == 0 {
                    "launcher"
                } else {
                    "orchestrator"
                }
                .into(),
            )
            .holder
        })
        .collect();
    actors.extend(
        [
            "claude-worker",
            "codex-worker",
            "opencode-worker",
            "launcher@other",
            "orchestrator@run-not-a-uuid",
            "mdkg",
        ]
        .map(String::from),
    );
    actors.sort();
    let seed = || {
        let mut store =
            mdkg_coord_sqlite::Store::open(&repo.join(".git/mdkg/coord.sqlite"), 7_200_000)
                .expect("fixture store");
        for (i, actor) in actors.iter().enumerate() {
            let outcome = store
                .execute(&mdkg_coord::Command::Claim {
                    owner: actor.clone(),
                    scope: mdkg_coord::Scope::new(format!("fixture/actor-{i}")),
                    mode: mdkg_coord::lease::Mode::Exclusive,
                    now: 1,
                    request: None,
                    node: None,
                    branch: None,
                })
                .unwrap();
            let mdkg_coord::Outcome::Lease { lease } = outcome else {
                panic!("{outcome:?}")
            };
            assert_eq!(
                store
                    .execute(&mdkg_coord::Command::Release {
                        owner: actor.clone(),
                        lease,
                        now: 1,
                    })
                    .unwrap(),
                mdkg_coord::Outcome::Done
            );
        }
    };
    seed();
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&repo)
        .args(["--as", "named-worker", "anchor"])
        .output()
        .expect("anchor text");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let text = String::from_utf8(out.stdout).expect("text");
    assert!(
        text.lines().next().unwrap().starts_with("anchored store "),
        "{text}"
    );
    assert!(
        text.lines().next().unwrap().ends_with("; commit it"),
        "{text}"
    );
    let store = mdkg_coord_sqlite::Store::open(&repo.join(".git/mdkg/coord.sqlite"), 7_200_000)
        .expect("fixture store");
    let (checkpoint, _) = store.log_head().expect("checkpoint head");
    assert_eq!(
        text.lines().nth(1).expect("checkpoint line"),
        format!(
            "checkpoint {checkpoint}: records 1 to {}; actors: launcher 160, named 5, system 1 (full list: --json)",
            checkpoint - 1
        )
    );
    drop(store);
    assert!(!text.contains("launcher@run-"), "{text}");
    assert!(text.len() < 700, "{text}");

    // A new range with more actors than fit in the stored prose summary.
    seed();
    let (code, out) = run_in(&repo, &["anchor"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out["data"]["checkpoint"]["actors"],
        serde_json::json!(actors)
    );
    let (code, out) = run_in(&repo, &["anchor"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out["data"].get("checkpoint").is_none(),
        "no fresh records: {out}"
    );
}
