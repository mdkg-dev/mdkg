//! `mdkg queue`: the graph's work queue through the CLI, in a throwaway
//! repository: idempotent enqueue, the incarnation fence, claim, complete
//! and cancel, a boot re-opening a dead incarnation's claims, the
//! per-agent summary, and an external session's leased claims.

use std::process::Command;

use serde_json::Value;

mod common;

const TASK: &str = "task-01920000-0000-7000-8000-0000000000aa";

struct Fixture(common::temp::Root);

impl Drop for Fixture {
    fn drop(&mut self) {
        self.0.cleanup();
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
}

impl Fixture {
    fn new() -> Self {
        let dir = common::temp::dir("mdkg-queue");
        let f = Self(dir.canonical());
        common::test_git::init(&f.0, "main");
        let (init, _) = f.run(&["init", "--graph-only", "--work", "local", "--no-gitignore"]);
        assert_eq!(init["ok"], true, "{init}");
        f
    }

    /// Runs `mdkg <args> --json` as `svc`: its envelope and exit code.
    fn run(&self, args: &[&str]) -> (Value, i32) {
        self.run_as("svc", args)
    }

    /// Runs `mdkg <args> --json` as `actor`: its envelope and exit code.
    fn run_as(&self, actor: &str, args: &[&str]) -> (Value, i32) {
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(&self.0)
            .args(["--as", actor])
            .args(args)
            .arg("--json")
            .output()
            .expect("mdkg runs");
        let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        (v, out.status.code().unwrap_or(-1))
    }

    fn ok(&self, args: &[&str]) -> Value {
        let (v, code) = self.run(args);
        assert_eq!(v["ok"], true, "{args:?}: {v}");
        assert_eq!(code, 0, "{v}");
        v["data"].clone()
    }

    fn boot(&self) -> Value {
        self.ok(&["session", "boot", "--boot-id", "boot-a", "--pid", "100"])
    }

    fn enqueue(&self, inc: u64, key: &str, agent: &str, priority: u8) -> Value {
        let (inc, priority) = (inc.to_string(), priority.to_string());
        self.ok(&[
            "queue",
            "enqueue",
            "--incarnation",
            &inc,
            "--key",
            key,
            "--kind",
            "review_requested",
            "--class",
            "review",
            "--priority",
            &priority,
            "--subject",
            TASK,
            "--handler",
            "rule",
            "--agent",
            agent,
        ])
    }

    fn claim(&self, inc: u64, limit: u64) -> Vec<String> {
        let (inc, limit) = (inc.to_string(), limit.to_string());
        let d = self.ok(&[
            "queue",
            "claim",
            "--incarnation",
            &inc,
            "--by",
            "svc",
            "--limit",
            &limit,
        ]);
        d["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|i| i["item"].as_str().expect("id").to_string())
            .collect()
    }

    fn work(&self, agent: &str) -> Value {
        let d = self.ok(&["queue", "summary", "--agent", agent]);
        d["agents"][0].clone()
    }
}

fn code(v: &Value) -> &str {
    v["diagnostics"][0]["code"].as_str().unwrap_or_default()
}

#[test]
fn a_graph_with_no_queue_reads_empty() {
    let f = Fixture::new();
    let d = f.ok(&["queue", "list"]);
    assert_eq!(d["items"], serde_json::json!([]));
    assert_eq!(d["truncated"], false);
    let d = f.ok(&["queue", "summary"]);
    assert_eq!(d["agents"], serde_json::json!([]));
    assert_eq!(d["revision"], 0);
    let (v, exit) = f.run(&["queue", "show", "01a1e700-0000-7000-8000-000000000001"]);
    assert_eq!(code(&v), "queue.not_found", "{v}");
    assert_eq!(exit, 3, "{v}");
}

#[test]
fn enqueue_needs_a_boot_and_is_idempotent_on_its_key() {
    let f = Fixture::new();
    let args = [
        "queue",
        "enqueue",
        "--incarnation",
        "1",
        "--key",
        "k",
        "--kind",
        "review_requested",
        "--class",
        "review",
        "--subject",
        TASK,
        "--handler",
        "rule",
    ];
    let (v, exit) = f.run(&args);
    assert_eq!(code(&v), "session.no_incarnation", "{v}");
    assert_eq!(exit, 5);
    f.boot();
    let first = f.ok(&args);
    assert_eq!(first["replayed"], false);
    assert_eq!(first["item"]["state"], "open");
    assert_eq!(first["item"]["priority"], 2);
    let again = f.ok(&args);
    assert_eq!(again["replayed"], true);
    assert!(again.get("seq").is_none(), "{again}");
    assert_eq!(again["item"]["item"], first["item"]["item"]);
    let mut other = args.to_vec();
    other.extend(["--agent", "l-one"]);
    let (v, exit) = f.run(&other);
    assert_eq!(code(&v), "queue.key_reused", "{v}");
    assert_eq!(exit, 5);
    let (v, exit) = f.run(&[&args[..], &["--priority", "10"]].concat());
    assert_eq!(code(&v), "usage.invalid_arguments", "{v}");
    assert_eq!(exit, 1, "a usage error");
}

#[test]
fn claim_complete_cancel_and_the_summary() {
    let f = Fixture::new();
    f.boot();
    let low = f.enqueue(1, "a", "l-one", 5)["item"]["item"]
        .as_str()
        .unwrap()
        .to_string();
    let high = f.enqueue(1, "b", "l-one", 0)["item"]["item"]
        .as_str()
        .unwrap()
        .to_string();
    f.enqueue(1, "c", "l-two", 2);
    let w = f.work("l-one");
    assert_eq!(
        (w["claimable"].as_u64(), w["in_flight"].as_u64()),
        (Some(2), Some(0))
    );

    // An open item can't complete.
    let (v, exit) = f.run(&["queue", "complete", &high, "--incarnation", "1"]);
    assert_eq!(code(&v), "queue.bad_transition", "{v}");
    assert_eq!(exit, 5);

    // The highest goes first.
    assert_eq!(f.claim(1, 1), [high.as_str()]);
    let w = f.work("l-one");
    assert_eq!(
        (w["claimable"].as_u64(), w["in_flight"].as_u64()),
        (Some(1), Some(1))
    );
    let done = f.ok(&[
        "queue",
        "complete",
        &high,
        "--incarnation",
        "1",
        "--reason",
        "routed",
    ]);
    assert_eq!(done["from"], "claimed");
    assert_eq!(done["item"]["state"], "done");
    let gone = f.ok(&["queue", "cancel", &low, "--incarnation", "1"]);
    assert_eq!(gone["item"]["state"], "cancelled");
    let w = f.work("l-one");
    assert_eq!(
        (w["claimable"].as_u64(), w["in_flight"].as_u64()),
        (Some(0), Some(0))
    );

    let pending = f.ok(&["queue", "list", "--pending"]);
    let agents: Vec<&Value> = pending["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["agent"])
        .collect();
    assert_eq!(agents, [&Value::from("l-two")]);
    let all = f.ok(&["queue", "summary"]);
    assert_eq!(all["agents"].as_array().unwrap().len(), 2);
    assert!(all["revision"].as_u64().unwrap() > 0);
}

#[test]
fn a_boot_reopens_a_replaced_services_claims_and_fences_it_out() {
    let f = Fixture::new();
    f.boot();
    let id = f.enqueue(1, "a", "l-one", 2)["item"]["item"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(f.claim(1, 5), [id.as_str()]);
    let booted = f.boot();
    assert_eq!(booted["incarnation"], 2);
    assert_eq!(booted["requeued"][0]["item"], id.as_str());
    assert_eq!(booted["requeued"][0]["incarnation"], 1);
    let shown = f.ok(&["queue", "show", &id]);
    assert_eq!(shown["item"]["state"], "open");
    assert_eq!(shown["item"]["reason"], "requeue");
    // The replaced service can't complete what it had claimed.
    let (v, exit) = f.run(&["queue", "complete", &id, "--incarnation", "1"]);
    assert_eq!(code(&v), "session.stale_incarnation", "{v}");
    assert_eq!(exit, 5);
    assert_eq!(f.claim(2, 5), [id.as_str()]);
    let shown = f.ok(&["queue", "show", &id]);
    assert_eq!(shown["item"]["claim_incarnation"], 2);
    let w = f.work("l-one");
    assert_eq!(
        (w["claimable"].as_u64(), w["in_flight"].as_u64()),
        (Some(0), Some(1))
    );
}

/// K2: an external session claims with a lease; a boot leaves the claim
/// alone; `session touch` renews it; only its holder completes it
/// (`queue.not_holder` for the service), and a person may cancel one.
#[test]
fn an_external_sessions_claim_survives_a_boot_and_only_its_holder_completes_it() {
    let f = Fixture::new();
    f.boot();
    let a = f.enqueue(1, "a", "l-one", 0)["item"]["item"]
        .as_str()
        .unwrap()
        .to_string();
    let b = f.enqueue(1, "b", "l-one", 2)["item"]["item"]
        .as_str()
        .unwrap()
        .to_string();
    let opened = f.ok(&[
        "session", "open", "--owner", "external", "--key", "e", "--type", "worker",
    ]);
    let ext = opened["session"]["session"].as_str().unwrap().to_string();
    f.ok(&[
        "session",
        "transition",
        &ext,
        "--to",
        "starting",
        "--key",
        "le",
    ]);
    f.ok(&[
        "session",
        "transition",
        &ext,
        "--to",
        "running",
        "--turn",
        "1",
        "--pid",
        "4242",
        "--pid-start",
        "1794850000",
        "--boot-id",
        "boot-a",
    ]);
    let (v, exit) = f.run(&[
        "queue",
        "claim",
        "--session",
        &ext,
        "--by",
        "lane",
        "--lease-ms",
        "999",
    ]);
    assert_eq!(code(&v), "usage.invalid_arguments", "{v}");
    assert_eq!(exit, 1);
    let got = f.ok(&[
        "queue",
        "claim",
        "--session",
        &ext,
        "--by",
        "lane",
        "--lease-ms",
        "600000",
    ]);
    let item = &got["items"][0];
    assert_eq!(item["item"], a.as_str(), "{got}");
    assert_eq!(item["claim_session"], ext.as_str());
    assert_eq!(item["lease_ms"], 600_000);
    assert!(item.get("claim_incarnation").is_none(), "{item}");
    let until = item["lease_until_ms"].as_u64().unwrap();

    let booted = f.boot();
    assert_eq!(booted["requeued"], serde_json::json!([]), "{booted}");
    let shown = f.ok(&["queue", "show", &a]);
    assert_eq!(shown["item"]["state"], "claimed", "{shown}");

    let touched = f.ok(&["session", "touch", &ext, "--turn", "1"]);
    assert_eq!(touched["renewed"], 1, "{touched}");
    let shown = f.ok(&["queue", "show", &a]);
    assert!(shown["item"]["lease_until_ms"].as_u64().unwrap() >= until);

    // The service is not the holder: it can't complete the claim.
    let (v, exit) = f.run(&["queue", "complete", &a, "--incarnation", "2"]);
    assert_eq!(code(&v), "queue.not_holder", "{v}");
    assert_eq!(exit, 5);
    let done = f.ok(&["queue", "complete", &a, "--session", &ext]);
    assert_eq!(done["item"]["state"], "done", "{done}");

    // A person cancels another's claim.
    f.ok(&["queue", "claim", "--session", &ext, "--by", "lane"]);
    let (v, _) = f.run_as("human:peer", &["queue", "cancel", &b, "--incarnation", "2"]);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["data"]["item"]["state"], "cancelled");
}

/// Schema "9" earliest-due query: `queue due` returns the earliest-due pending
/// item (with optional `--handler` and `--due` filtering), returns empty
/// cleanly when no matching due items exist, and excludes completed, cancelled,
/// live claimed, and mismatched-handler items.
#[test]
fn queue_due_cli_filters_handlers_and_deadline_windows() {
    let f = Fixture::new();
    let store_path = f.0.join(".git/mdkg/coord.sqlite");
    assert!(!store_path.exists());
    let empty = f.ok(&["queue", "due"]);
    assert!(empty.get("deadline_ms").is_none(), "{empty}");
    assert!(empty.get("item").is_none(), "{empty}");
    assert_eq!(empty["due_now"], false, "{empty}");
    assert!(
        !store_path.exists(),
        "queue due must not create a missing store (F4)"
    );

    f.boot();
    let enqueue_due = |key: &str, handler: &str, deadline: &str| {
        f.ok(&[
            "queue",
            "enqueue",
            "--incarnation",
            "1",
            "--key",
            key,
            "--kind",
            "interrupted",
            "--class",
            "resume",
            "--subject",
            TASK,
            "--handler",
            handler,
            "--deadline-ms",
            deadline,
        ])["item"]["item"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let past = enqueue_due("past", "turn-resume", "1000");
    let claimed = enqueue_due("claimed", "turn-resume", "500");
    let _other = enqueue_due("other", "other-handler", "200");
    let far_future = enqueue_due("future", "turn-resume", "9999999999999");

    // Claim `claimed` so it is in-flight and excluded by N2.
    f.ok(&[
        "queue",
        "claim",
        "--incarnation",
        "1",
        "--by",
        "svc",
        "--item",
        &claimed,
    ]);

    // `queue due --handler turn-resume`: skips `claimed` (500) and `other` (200),
    // returns `past` (1000) with `due_now = true`.
    let any = f.ok(&["queue", "due", "--handler", "turn-resume"]);
    assert_eq!(any["deadline_ms"], 1000, "{any}");
    assert_eq!(any["due_now"], true, "{any}");
    assert_eq!(any["item"]["item"], past, "{any}");

    // `--due future` skips `past` (1000) and returns `far_future`.
    let fut = f.ok(&[
        "queue",
        "due",
        "--handler",
        "turn-resume",
        "--due",
        "future",
    ]);
    assert_eq!(fut["deadline_ms"], 9_999_999_999_999_u64, "{fut}");
    assert_eq!(fut["due_now"], false, "{fut}");
    assert_eq!(fut["item"]["item"], far_future, "{fut}");

    // Cancel `far_future` -> `--due future` now returns empty cleanly.
    f.ok(&[
        "queue",
        "cancel",
        &far_future,
        "--incarnation",
        "1",
        "--reason",
        "superseded",
    ]);
    let none = f.ok(&[
        "queue",
        "due",
        "--handler",
        "turn-resume",
        "--due",
        "future",
    ]);
    assert!(none.get("deadline_ms").is_none(), "{none}");
    assert!(none.get("item").is_none(), "{none}");
    assert_eq!(none["due_now"], false, "{none}");

    // Blank handler entry is rejected instead of silently broadening (F9).
    let (bad, exit) = f.run(&["queue", "due", "--handler", " "]);
    assert_eq!(exit, 1, "{bad}");
    assert_eq!(code(&bad), "usage.invalid_arguments", "{bad}");
}
