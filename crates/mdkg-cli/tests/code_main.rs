//! `main observe` and `main contains`: code main's projection in the
//! coordinator store, through the CLI, in a throwaway repository; and
//! `main receipt`, a wave's receipt read back.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

mod common;

const TASK: &str = "task-01920000-0000-7000-8000-0000000000aa";
const OTHER: &str = "task-01920000-0000-7000-8000-0000000000bb";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

fn isolated(c: &mut Command) -> &mut Command {
    common::without_launcher_env(c)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("MDKG_MAIN_REF")
}

impl Fixture {
    fn new() -> Self {
        let dir = common::temp::dir("mdkg-code-main");
        let f = Self(fs::canonicalize(&dir).expect("fixture path"));
        f.git(&["init", "-q", "-b", "main"]);
        let init = f.mdkg(&["init", "--graph-only", "--work", "local", "--no-gitignore"]);
        assert_eq!(init["ok"], true, "{init}");
        f.git(&["add", "."]);
        f.git(&["commit", "-q", "-m", "init"]);
        f
    }

    fn git(&self, args: &[&str]) -> String {
        let out = isolated(Command::new("git").arg("-C").arg(&self.0).args(args))
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(&self, name: &str, message: &str) -> String {
        fs::write(self.0.join(name), name).expect("write");
        self.git(&["add", name]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn mdkg(&self, args: &[&str]) -> Value {
        self.mdkg_with(&[], args)
    }

    fn mdkg_with(&self, vars: &[(&str, &str)], args: &[&str]) -> Value {
        self.mdkg_as("tester", vars, args)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut command).current_dir(&self.0);
        command
    }

    fn mdkg_as(&self, actor: &str, vars: &[(&str, &str)], args: &[&str]) -> Value {
        let out = self
            .command()
            .envs(vars.iter().copied())
            .args(["--as", actor])
            .args(args)
            .arg("--json")
            .output()
            .expect("mdkg runs");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    }

    fn contains(&self, extra: &[&str], commits: &[&str], tasks: &[&str]) -> Value {
        let mut args: Vec<&str> = extra.to_vec();
        args.extend(["main", "contains"]);
        for c in commits {
            args.extend(["--commit", c]);
        }
        for t in tasks {
            args.extend(["--task", t]);
        }
        self.mdkg(&args)
    }
}

fn code(v: &Value) -> &str {
    v["diagnostics"][0]["code"].as_str().unwrap_or_default()
}

fn answers(v: &Value, key: &str) -> Vec<bool> {
    v["data"][key]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|a| a["contained"].as_bool().expect("contained"))
        .collect()
}

#[test]
fn contains_answers_after_observe_and_records_a_fast_forward_itself() {
    let f = Fixture::new();
    let first = f.git(&["rev-parse", "HEAD"]);
    // Never observed: refused, and nothing walked the history.
    let refused = f.contains(&[], &[&first], &[]);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(code(&refused), "main.unobserved", "{refused}");

    let observed = f.mdkg(&["main", "observe"]);
    assert_eq!(observed["ok"], true, "{observed}");
    assert_eq!(observed["schema"], "mdkg.main.observe.v1");
    assert_eq!(observed["data"]["ref"], "refs/heads/main");
    assert_eq!(observed["data"]["change"], "advanced");
    assert_eq!(observed["data"]["tip"], first.as_str());
    assert_eq!(observed["data"]["commits"], 1);
    assert_eq!(f.mdkg(&["main", "observe"])["data"]["change"], "unchanged");

    // A fast-forward with a Task: trailer: the read records it, and the
    // trailer's node reads as contained.
    let landed = f.commit("a", &format!("work\n\nTask: {TASK}"));
    let found = f.contains(&[], &[&first, &landed, &"0".repeat(40)], &[TASK, OTHER]);
    assert_eq!(found["ok"], true, "{found}");
    assert_eq!(found["schema"], "mdkg.main.contains.v1");
    assert_eq!(found["data"]["observed_tip"], landed.as_str());
    assert_eq!(found["data"]["tip"], landed.as_str());
    assert_eq!(found["data"]["stale"], false);
    assert_eq!(answers(&found, "commits"), [true, true, false]);
    assert_eq!(answers(&found, "tasks"), [true, false]);
    assert_eq!(found["data"]["tasks"][0]["task"], TASK);
    assert_eq!(found["data"]["tasks"][0]["commits"][0], landed.as_str());

    // A read that can't write answers from the last observation, says so,
    // and records nothing.
    let later = f.commit("b", "later");
    // A read-only read needs a process holding the store open.
    let held = common::hold_store(&f.0.join(".git/mdkg/coord.sqlite"));
    let stale = f.contains(&["--read-only"], &[&later, &landed], &[]);
    drop(held);
    assert_eq!(stale["ok"], true, "{stale}");
    assert_eq!(stale["data"]["stale"], true);
    assert_eq!(stale["data"]["tip"], later.as_str());
    assert_eq!(stale["data"]["observed_tip"], landed.as_str());
    assert_eq!(answers(&stale, "commits"), [false, true]);
    let codes: Vec<&str> = stale["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(codes.contains(&"main.stale"), "{stale}");
    // The next writable read catches up.
    let caught = f.contains(&[], &[&later], &[]);
    assert_eq!(answers(&caught, "commits"), [true]);
    assert_eq!(caught["data"]["stale"], false);
}

#[test]
fn a_rewritten_main_is_refused_until_observe_rebuilds_it() {
    let f = Fixture::new();
    let first = f.git(&["rev-parse", "HEAD"]);
    assert_eq!(f.mdkg(&["main", "observe"])["ok"], true);
    let lost = f.commit("lost", &format!("lost\n\nTask: {TASK}"));
    assert_eq!(answers(&f.contains(&[], &[&lost], &[]), "commits"), [true]);
    f.git(&["reset", "-q", "--hard", &first]);
    let kept = f.commit("kept", "kept");

    let refused = f.contains(&[], &[&kept], &[]);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(code(&refused), "main.unobserved", "{refused}");

    let rebuilt = f.mdkg(&["main", "observe"]);
    assert_eq!(rebuilt["data"]["change"], "rewritten", "{rebuilt}");
    assert_eq!(rebuilt["data"]["from"], lost.as_str());
    let found = f.contains(&[], &[&first, &lost, &kept], &[TASK]);
    assert_eq!(answers(&found, "commits"), [true, false, true]);
    assert_eq!(answers(&found, "tasks"), [false]);
}

#[test]
fn contains_refuses_short_commits_and_bad_node_ids() {
    let f = Fixture::new();
    assert_eq!(f.mdkg(&["main", "observe"])["ok"], true);
    let short = f.contains(&[], &["abc1234"], &[]);
    assert_eq!(short["ok"], false, "{short}");
    assert_eq!(code(&short), "usage.invalid_arguments", "{short}");
    let bad = f.contains(&[], &[], &["task-12"]);
    assert_eq!(bad["ok"], false, "{bad}");
    assert_eq!(code(&bad), "usage.invalid_arguments", "{bad}");
}

#[test]
fn a_configured_main_ref_names_the_code_base() {
    let f = Fixture::new();
    f.git(&["branch", "trunk"]);
    f.git(&["config", "mdkg.mainRef", "trunk"]);
    let observed = f.mdkg(&["main", "observe"]);
    assert_eq!(observed["data"]["ref"], "refs/heads/trunk", "{observed}");
    f.git(&["config", "mdkg.mainRef", "nowhere"]);
    let refused = f.mdkg(&["main", "observe"]);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(code(&refused), "main.no_ref", "{refused}");
}

#[test]
fn an_older_projection_version_is_refused_until_observe_rebuilds_it_once() {
    let f = Fixture::new();
    assert_eq!(f.mdkg(&["main", "observe"])["ok"], true);
    let landed = f.commit("a", &format!("work\n\nTask: {TASK}"));
    assert_eq!(
        answers(&f.contains(&[], &[&landed], &[]), "commits"),
        [true]
    );
    let db = f.0.join(".git/mdkg/coord.sqlite");
    // A store whose projection an older version built.
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute(
            "UPDATE projections SET version = 0 WHERE name = 'code_main'",
            [],
        )
        .expect("older version");
    // A read never rebuilds it.
    let refused = f.contains(&[], &[&landed], &[]);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(code(&refused), "main.unobserved", "{refused}");
    // The budget is the caller's machine setting.
    let observed = f.mdkg_with(
        &[("MDKG_PROJECTION_REBUILD_MS", "7000")],
        &["main", "observe"],
    );
    assert_eq!(observed["ok"], true, "{observed}");
    assert_eq!(observed["data"]["change"], "unchanged", "{observed}");
    assert_eq!(observed["data"]["rebuilt"]["from_version"], 0, "{observed}");
    assert_eq!(observed["data"]["rebuilt"]["budget_ms"], 7000, "{observed}");
    assert_eq!(observed["data"]["rebuilt"]["records"], 2, "{observed}");
    let again = f.mdkg(&["main", "observe"]);
    assert!(again["data"].get("rebuilt").is_none(), "{again}");
    let found = f.contains(&[], &[&landed], &[TASK]);
    assert_eq!(answers(&found, "commits"), [true]);
    assert_eq!(answers(&found, "tasks"), [true]);
    assert_eq!(found["data"]["stale_by"], 0);

    // A newer build's projection is neither read nor written.
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute(
            "UPDATE projections SET version = 99 WHERE name = 'code_main'",
            [],
        )
        .expect("newer version");
    let newer = f.contains(&[], &[&landed], &[]);
    assert_eq!(code(&newer), "projection.newer", "{newer}");
    assert_eq!(code(&f.mdkg(&["main", "observe"])), "projection.newer");
}

#[test]
fn a_read_only_read_counts_the_records_its_projection_is_behind() {
    let f = Fixture::new();
    assert_eq!(f.mdkg(&["main", "observe"])["ok"], true);
    let landed = f.commit("a", "work");
    assert_eq!(f.mdkg(&["main", "observe"])["data"]["change"], "advanced");
    let db = f.0.join(".git/mdkg/coord.sqlite");
    // As if a writer that doesn't maintain the projection had appended
    // the last record.
    rusqlite::Connection::open(&db)
        .expect("open")
        .execute(
            "UPDATE projections SET built_seq = built_seq - 1 WHERE name = 'code_main'",
            [],
        )
        .expect("behind");
    let held = common::hold_store(&db);
    let stale = f.contains(&["--read-only"], &[&landed], &[]);
    drop(held);
    assert_eq!(stale["ok"], true, "{stale}");
    assert_eq!(stale["data"]["stale_by"], 1, "{stale}");
    assert_eq!(stale["data"]["stale"], true, "{stale}");
    // A writable read applies it.
    let caught = f.contains(&[], &[&landed], &[]);
    assert_eq!(caught["data"]["stale_by"], 0, "{caught}");
    assert_eq!(caught["data"]["stale"], false, "{caught}");
    assert_eq!(answers(&caught, "commits"), [true]);
}

#[test]
fn graph_ref_mode_with_no_main_ref_observes_main() {
    let f = Fixture::new();
    let installed = f.mdkg(&["install", "--setup", "local"]);
    assert_eq!(installed["ok"], true, "{installed}");
    assert!(!f.git(&["config", "mdkg.graph.ref"]).is_empty());
    let observed = f.mdkg(&["main", "observe"]);
    assert_eq!(observed["ok"], true, "{observed}");
    assert_eq!(observed["data"]["ref"], "refs/heads/main", "{observed}");
}

/// The store's own bytes: the database and its write-ahead log, a
/// missing log read as an empty one (a reader may leave an empty log and
/// SQLite's WAL index, its shared cache, beside the database: neither
/// holds a change). Compared as digests, so a failure prints short.
fn store_bytes(f: &Fixture) -> [u64; 2] {
    use std::hash::{Hash, Hasher};
    ["coord.sqlite", "coord.sqlite-wal"].map(|name| {
        let bytes = fs::read(f.0.join(".git/mdkg").join(name)).unwrap_or_default();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h);
        h.finish()
    })
}

/// MAINRECEIPTREAD R1: `main receipt` answers a recorded receipt (base,
/// head, listed commits, seq, recorded at) or a typed not-recorded, by
/// its exact key, on a read-only store open that changes none of the
/// store's bytes, with or without `--read-only`.
#[test]
fn receipt_reads_back_a_recorded_wave_and_writes_nothing() {
    let f = Fixture::new();
    let receipt = |extra: &[&str], wave: &str| {
        let mut args = extra.to_vec();
        args.extend(["main", "receipt", wave]);
        f.mdkg(&args)
    };
    // No store yet: not recorded, and none is made.
    let none = receipt(&[], "w1");
    assert_eq!(none["ok"], true, "{none}");
    assert_eq!(none["schema"], "mdkg.main.receipt.v1");
    assert_eq!(
        none["data"],
        serde_json::json!({"wave": "w1", "recorded": false})
    );
    assert!(!f.0.join(".git/mdkg/coord.sqlite").exists());

    let base = f.git(&["rev-parse", "HEAD"]);
    let a = f.commit("a", "a");
    let head = f.commit("b", "b");
    // A store that has recorded no receipt: still not recorded.
    assert_eq!(f.mdkg(&["main", "observe"])["ok"], true);
    assert_eq!(receipt(&[], "w1")["data"]["recorded"], false);
    let wrote = f.mdkg_as(
        "human:peer",
        &[],
        &[
            "main", "wave", "w1", "--base", &base, "--head", &head, "--commit", &a,
        ],
    );
    assert_eq!(wrote["ok"], true, "{wrote}");

    let before = store_bytes(&f);
    let found = receipt(&[], "w1");
    assert_eq!(found["ok"], true, "{found}");
    let data = &found["data"];
    assert_eq!(data["wave"], "w1");
    assert_eq!(data["recorded"], true);
    let r = &data["receipt"];
    assert_eq!(r["base"], base.as_str(), "{found}");
    assert_eq!(r["head"], head.as_str(), "{found}");
    assert_eq!(r["commits"], serde_json::json!([a]), "{found}");
    assert_eq!(r["actor"], "human:peer", "{found}");
    assert_eq!(r["seq"], wrote["data"]["seq"], "{found}");
    let at = r["recorded_at"].as_str().expect("recorded_at");
    assert!(at.len() >= 20 && at.ends_with('Z'), "{found}");
    // The text names each listed commit, not only their count (review 1
    // F1).
    let text = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&f.0)
        .args(["--as", "tester", "main", "receipt", "w1"])
        .output()
        .expect("mdkg runs");
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("1 listed commits"), "{text}");
    assert!(text.lines().any(|l| l.trim() == a), "{text}");
    // By its exact key: another spelling of the wave isn't it.
    assert_eq!(receipt(&[], "wave-w1")["data"]["recorded"], false);
    assert_eq!(store_bytes(&f), before, "a read changed the store");

    // Under --read-only, with another process holding the store open.
    let held = common::hold_store(&f.0.join(".git/mdkg/coord.sqlite"));
    let before = store_bytes(&f);
    let read_only = receipt(&["--read-only"], "w1");
    let missing = receipt(&["--read-only"], "w9");
    assert_eq!(
        store_bytes(&f),
        before,
        "a --read-only read changed the store"
    );
    drop(held);
    assert_eq!(read_only["ok"], true, "{read_only}");
    assert_eq!(read_only["data"], found["data"], "{read_only}");
    assert_eq!(
        missing["data"],
        serde_json::json!({"wave": "w9", "recorded": false})
    );

    // A name no receipt can have is refused, not answered.
    let bad = receipt(&[], "w 1");
    assert_eq!(bad["ok"], false, "{bad}");
    assert_eq!(code(&bad), "usage.invalid_arguments", "{bad}");
}

/// The ref's definitions, including reports_to, determine standing even
/// when the checkout carries a different definition.
#[test]
fn entry_standing_reads_committed_roles_and_write_classes() {
    let f = Fixture::new();
    let file = f.0.join(".mdkg/agents/worker.json");
    fs::create_dir_all(file.parent().expect("parent")).expect("agents");
    fs::write(
        &file,
        r#"{"schema":"mdkg.agent.v1","harness":"codex","mode":"auto","role":"worker","reports_to":"lead"}"#,
    )
    .expect("definition");
    f.git(&["add", ".mdkg/agents/worker.json"]);
    f.git(&["commit", "-qm", "graph definition"]);
    f.git(&["branch", "graph-tip"]);
    f.git(&["config", "mdkg.graph.ref", "refs/heads/graph-tip"]);
    let config: Value =
        serde_json::from_slice(&fs::read(f.0.join(".mdkg/config.json")).expect("config"))
            .expect("parse config");
    let graph_id = config["graph_id"].as_str().expect("graph id");
    f.git(&[
        "config",
        &format!("mdkg.graph.{graph_id}.ref"),
        "refs/heads/graph-tip",
    ]);
    fs::remove_file(file).expect("checkout diverges");

    let worker = f.mdkg(&["entry", "standing", "worker"]);
    assert_eq!(worker["ok"], true, "{worker}");
    assert_eq!(worker["schema"], "mdkg.entry.standing.v1");
    assert_eq!(worker["data"]["roles"], serde_json::json!(["worker"]));
    let writes = worker["data"]["write_classes"].as_array().expect("classes");
    assert!(writes.contains(&Value::from("fix")), "{worker}");
    assert!(!writes.contains(&Value::from("verify")), "{worker}");
    assert!(!writes.contains(&Value::from("main.wave")), "{worker}");

    let lead = f.mdkg(&["entry", "standing", "lead"]);
    assert_eq!(lead["ok"], true, "{lead}");
    let data = &lead["data"];
    assert_eq!(data["roles"], serde_json::json!(["other", "coordinator"]));
    assert_eq!(
        data["write_classes"],
        serde_json::json!(["ask", "main.wave"])
    );
    assert!(
        data["coordinator_write_classes"]
            .as_array()
            .expect("classes")
            .contains(&Value::from("residual"))
    );

    let missing = f.mdkg(&["entry", "standing", "unknown"]);
    assert_eq!(missing["data"]["roles"], serde_json::json!(["other"]));
    assert_eq!(missing["data"]["write_classes"], serde_json::json!(["ask"]));
    assert!(!f.0.join(".git/mdkg/coord.sqlite").exists());
    assert!(!f.0.join(".git/mdkg/graph/lock").exists());
}

#[test]
fn entry_standing_keeps_the_subject_and_caller_apart_in_both_flag_orders() {
    let f = Fixture::new();
    for (flag_first, caller) in [
        (true, "lead"),
        (false, "lead"),
        (true, "role:lead"),
        (false, "role:lead"),
    ] {
        let args = if flag_first {
            ["--as", caller, "entry", "standing", "human:subject"]
        } else {
            ["entry", "standing", "human:subject", "--as", caller]
        };
        let out = f
            .command()
            .args(args)
            .arg("--json")
            .output()
            .expect("mdkg runs");
        let report: Value = serde_json::from_slice(&out.stdout).expect("envelope");
        if caller == "lead" {
            assert_eq!(report["ok"], true, "{args:?}: {report}");
            assert_eq!(report["data"]["actor"], "human:subject", "{report}");
        } else {
            assert_eq!(code(&report), "msg.reserved_actor", "{args:?}: {report}");
        }
    }
}

fn registry_wave(f: &Fixture, request: Value) -> mdkg_api::Report {
    use mdkg_api::{CallInputs, Caller, Kernel, OpenOptions, Options, Request, Transport};
    let op = mdkg_api::find("main.wave").expect("wave registry row");
    let inputs = CallInputs::default();
    let kernel = Kernel::new(Options::default());
    let graph = kernel
        .open_for(&f.0, OpenOptions::default(), op, &inputs)
        .expect("graph");
    let mut notices = Vec::new();
    let _binding = if op.graph_files {
        graph
            .bind_call_files(&inputs, Transport::Library, &mut notices)
            .expect("registry binding")
    } else {
        None
    };
    let call = graph
        .call_as(Caller::this_process(), Some("human:peer".into()))
        .expect("call");
    call.run(
        op.name,
        &Request {
            op: op.name,
            body: request,
        },
    )
}

#[test]
fn main_wave_dry_run_previews_updates_and_refusals_without_writing() {
    let f = Fixture::new();
    let base = f.git(&["rev-parse", "HEAD"]);
    let a = f.commit("a", "a");
    let head = f.commit("b", "b");
    let run = |actor: &str, vars: &[(&str, &str)], base: &str, extra: &[&str]| {
        let mut args = vec![
            "main",
            "wave",
            "w1",
            "--base",
            base,
            "--head",
            head.as_str(),
        ];
        args.extend_from_slice(extra);
        f.mdkg_as(actor, vars, &args)
    };

    let proposed = run(
        "human:peer",
        &[],
        &base,
        &["--dry-run", "--commit", &a[..12]],
    );
    assert_eq!(proposed["ok"], true, "{proposed}");
    assert_eq!(
        proposed["data"],
        serde_json::json!({
            "wave": "w1", "base": base, "head": head, "actor": "human:peer",
            "commits": [&a], "changed": true, "dry_run": true
        })
    );
    assert!(!f.0.join(".git/mdkg/coord.sqlite").exists());
    assert!(!f.0.join(".git/mdkg/graph-worktree.lock").exists());

    let turn = run(
        "human:peer",
        &[("MDKG_RUN_TURN", "t-1")],
        &base,
        &["--dry-run"],
    );
    assert_eq!(code(&turn), "entry.not_allowed", "{turn}");
    let bad = run("human:peer", &[], &head, &["--dry-run"]);
    assert_eq!(code(&bad), "entry.bad_op", "{bad}");
    assert!(!f.0.join(".git/mdkg/coord.sqlite").exists());

    let actual = run("human:peer", &[], &base, &["--commit", &a]);
    assert_eq!(actual["ok"], true, "{actual}");
    let assert_idle = || {
        for side in ["coord.sqlite-wal", "coord.sqlite-shm"] {
            assert!(!f.0.join(".git/mdkg").join(side).exists(), "{side} exists");
        }
    };
    assert_idle();
    let idle_bytes = store_bytes(&f);
    let idle = run("human:peer", &[], &base, &["--dry-run"]);
    assert_eq!(code(&idle), "store.read_would_create", "{idle}");
    assert_idle();

    // The operation itself also enforces a strict read on a writable graph.
    let linked = registry_wave(
        &f,
        serde_json::json!({
            "wave": "w1", "base": base, "head": head, "dry_run": true,
        }),
    );
    assert_eq!(
        linked.diagnostics[0].code,
        mdkg_api::Code::StoreReadWouldCreate,
        "{linked:?}"
    );
    assert_idle();
    assert_eq!(store_bytes(&f), idle_bytes);

    let _held = common::hold_store(&f.0.join(".git/mdkg/coord.sqlite"));
    let before = store_bytes(&f);
    let noop = run("human:other", &[], &base, &["--dry-run"]);
    assert_eq!(noop["data"]["changed"], false, "{noop}");
    assert_eq!(noop["data"]["seq"], actual["data"]["seq"], "{noop}");
    assert_eq!(noop["data"]["actor"], "human:peer", "{noop}");

    let addition = run("human:other", &[], &base, &["--dry-run", "--commit", &head]);
    let mut expected = [&a, &head];
    expected.sort();
    assert_eq!(
        addition["data"]["commits"],
        serde_json::json!(expected),
        "{addition}"
    );
    assert_eq!(addition["data"]["actor"], "human:other", "{addition}");
    assert_eq!(addition["data"]["changed"], true, "{addition}");
    assert!(addition["data"].get("seq").is_none(), "{addition}");

    let conflict = run("human:peer", &[], &a, &["--dry-run"]);
    assert_eq!(code(&conflict), "entry.bad_op", "{conflict}");
    assert_eq!(store_bytes(&f), before);
}

/// Preview over the CLI and write through the registry use the same bound
/// ref-mode graph and the same receipt planner.
#[test]
fn main_wave_dry_run_and_registry_write_agree_in_ref_mode() {
    let f = Fixture::new();
    let installed = f.mdkg(&["install", "--setup", "local"]);
    assert_eq!(installed["ok"], true, "{installed}");
    assert!(!f.git(&["config", "mdkg.graph.ref"]).is_empty());
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("landed", "landed");
    let db = f.0.join(".git/mdkg/coord.sqlite");
    // Keep any store the installer made readable under the strict policy.
    let _held = db.exists().then(|| common::hold_store(&db));
    let preview = f.mdkg_as(
        "human:peer",
        &[],
        &[
            "main",
            "wave",
            "ref-wave",
            "--base",
            &base,
            "--head",
            &head,
            "--commit",
            &head,
            "--dry-run",
        ],
    );
    assert_eq!(preview["ok"], true, "{preview}");

    let recorded = registry_wave(
        &f,
        serde_json::json!({
            "wave": "ref-wave", "base": base, "head": head, "commit": [head],
        }),
    );
    let data = recorded
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("{recorded:?}"));
    for field in ["wave", "base", "head", "commits", "actor", "changed"] {
        assert_eq!(data[field], preview["data"][field], "{field}");
    }
    assert!(data["seq"].is_u64(), "{data}");
}
