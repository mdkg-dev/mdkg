//! `mdkg session`: the session and turn records through the CLI, in a
//! throwaway repository: the boot fence, the kill, boot and gap cases,
//! `session list`, and the leases a session holds.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

mod common;

#[path = "session/abandon.rs"]
mod abandon;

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
        Self::with_work("local")
    }

    fn with_work(work: &str) -> Self {
        let dir = common::temp::dir("mdkg-session");
        let f = Self(dir.canonical());
        common::test_git::init(&f.0, "main");
        let (init, _) = f.run(&["init", "--graph-only", "--work", work, "--no-gitignore"]);
        assert_eq!(init["ok"], true, "{init}");
        f
    }

    /// Runs `mdkg <args> --json`: its envelope and exit code.
    fn run(&self, args: &[&str]) -> (Value, i32) {
        self.run_as("svc", None, args)
    }

    /// Runs `mdkg --as <actor> <args> --json`, with `MDKG_SESSION` set to
    /// `session` when given, as a launcher sets it for a session's process.
    fn run_as(&self, actor: &str, session: Option<&str>, args: &[&str]) -> (Value, i32) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd);
        if let Some(s) = session {
            cmd.env("MDKG_SESSION", s);
        }
        let out = cmd
            .current_dir(&self.0)
            .args(["--as", actor])
            .args(args)
            .arg("--json")
            .output()
            .expect("mdkg runs");
        let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        (v, out.status.code().unwrap_or(-1))
    }

    /// Runs `mdkg <args>` without `--json`: its stdout and exit code.
    fn text(&self, args: &[&str]) -> (String, i32) {
        self.text_as("svc", None, args)
    }

    fn text_as(&self, actor: &str, session: Option<&str>, args: &[&str]) -> (String, i32) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd);
        if let Some(s) = session {
            cmd.env("MDKG_SESSION", s);
        }
        let out = cmd
            .current_dir(&self.0)
            .args(["--as", actor])
            .args(args)
            .output()
            .expect("mdkg runs");
        (
            String::from_utf8(out.stdout).expect("utf-8"),
            out.status.code().unwrap_or(-1),
        )
    }

    fn git(&self, args: &[&str]) {
        let mut cmd = Command::new("git");
        isolated(&mut cmd);
        let out = cmd
            .arg("-C")
            .arg(&self.0)
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn ok(&self, args: &[&str]) -> Value {
        let (v, code) = self.run(args);
        assert_eq!(v["ok"], true, "{args:?}: {v}");
        assert_eq!(code, 0, "{v}");
        v["data"].clone()
    }

    fn boot(&self, boot_id: &str) -> Value {
        self.ok(&["session", "boot", "--boot-id", boot_id, "--pid", "100"])
    }

    fn open(&self, inc: u64, key: &str, task: Option<&str>) -> String {
        let inc = inc.to_string();
        let mut args = vec![
            "session",
            "open",
            "--incarnation",
            &inc,
            "--key",
            key,
            "--type",
            "worker",
        ];
        if let Some(t) = task {
            args.extend(["--task", t]);
        }
        let d = self.ok(&args);
        d["session"]["session"].as_str().expect("id").to_string()
    }

    fn start(&self, inc: u64, id: &str, key: &str) -> Value {
        let inc = inc.to_string();
        self.ok(&[
            "session",
            "transition",
            id,
            "--to",
            "starting",
            "--key",
            key,
            "--incarnation",
            &inc,
        ])
    }

    fn running(&self, inc: u64, id: &str, turn: u64) -> Value {
        let (inc, turn) = (inc.to_string(), turn.to_string());
        self.ok(&[
            "session",
            "transition",
            id,
            "--to",
            "running",
            "--turn",
            &turn,
            "--pid",
            "4242",
            "--pid-start",
            "1794850000",
            "--boot-id",
            "boot-a",
            "--incarnation",
            &inc,
        ])
    }
}

#[test]
fn session_lease_text_has_no_term_and_json_keeps_the_deadline() {
    let f = Fixture::new();
    for name in ["session.txt", "timed.txt"] {
        fs::write(f.0.join(name), "fixture\n").expect("path");
    }
    f.git(&["add", "-A"]);
    f.git(&["commit", "-q", "-m", "start"]);
    f.boot("boot-a");
    let id = f.open(1, "w1", Some(TASK));
    f.start(1, &id, "l1");
    f.running(1, &id, 1);

    let (claimed, exit) = f.text_as("w", Some(&id), &["claim", "session.txt"]);
    assert_eq!(exit, 0, "{claimed}");
    let (timed, exit) = f.run_as("w", None, &["claim", "timed.txt"]);
    assert_eq!(exit, 0, "{timed}");
    let timed_until = timed["data"]["lease"]["until"].as_str().expect("until");
    let session = active_lease(&f, "session.txt").expect("session lease in status JSON");
    assert_eq!(session["session"], id);
    assert_eq!(session["deadline_ms"], 9_007_199_254_740_991_u64);
    let session_until = session["until"].as_str().expect("until");

    let (status, exit) = f.text(&["status"]);
    assert_eq!(exit, 0, "{status}");
    let timed_row = status.lines().find(|line| line.contains("timed.txt"));
    assert!(
        timed_row.is_some_and(|line| line.contains(&format!("until {timed_until}"))),
        "{status}"
    );
    let (held, exit) = f.text_as("w", Some(&id), &["holds", "session.txt"]);
    assert_eq!(exit, 0, "{held}");
    let (renew, exit) = f.text_as("w", Some(&id), &["renew"]);
    assert_eq!(exit, 0, "{renew}");
    for output in [claimed, status, held, renew] {
        assert!(output.contains("session.txt"), "{output}");
        assert!(output.contains("no term (session-held)"), "{output}");
        assert!(!output.contains(session_until), "{output}");
    }
}

#[test]
fn a_competing_claim_reports_a_session_lease_has_no_term() {
    let f = Fixture::new();
    running_with_a_claim(&f);
    for path in ["src/b.rs", "src/c.rs"] {
        fs::write(f.0.join(path), "fixture\n").expect("path");
    }
    let holder = active_lease(&f, "src/a.rs").expect("session lease");
    let holder_id = holder["id"].as_str().expect("lease id");
    let sentinel = holder["until"].as_str().expect("until");
    let label = format!("held by another lease with no term (session-held) ({holder_id})");
    for args in [
        &["claim", "src/a.rs"][..],
        &["claim", "src/b.rs", "src/a.rs"],
    ] {
        let (out, exit) = f.run_as("o", None, args);
        assert_eq!(exit, 5, "{out}");
        assert_eq!(code(&out), "coord.lease_held", "{out}");
        let d = &out["diagnostics"][0];
        let message = d["message"].as_str().expect("message");
        assert!(message.contains(&label), "{out}");
        assert!(!message.contains(sentinel), "{out}");
        assert_eq!(d["holders"], serde_json::json!(["w"]), "{out}");
    }
    assert!(
        active_lease(&f, "src/b.rs").is_none(),
        "batch was refused atomically"
    );
    assert_eq!(active_lease(&f, "src/a.rs").unwrap()["id"], holder_id);

    let timed = f.ok(&["claim", "src/c.rs"]);
    let until = timed["lease"]["until"].as_str().expect("until");
    let (out, exit) = f.run_as("o", None, &["claim", "src/c.rs"]);
    assert_eq!(exit, 5, "{out}");
    assert_eq!(code(&out), "coord.lease_held", "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .expect("message")
            .contains(&format!("held by another lease until {until}")),
        "{out}"
    );
}

#[test]
fn a_lease_request_names_the_term_in_the_holders_inbox() {
    let f = Fixture::new();
    running_with_a_claim(&f);
    fs::write(f.0.join("src/a.rs"), "uncommitted\n").expect("dirty leased path");
    fs::write(f.0.join("src/b.rs"), "uncommitted\n").expect("timed path");
    let (timed, exit) = f.run_as("w", None, &["claim", "src/b.rs"]);
    assert_eq!(exit, 0, "{timed}");
    let until = timed["data"]["lease"]["until"].as_str().expect("until");
    let timed_term = format!("holds until {until}.");
    let sentinel = mdkg_format::time::rfc3339(mdkg_coord::lease::HELD_BY_SESSION);

    for (path, term) in [
        ("src/a.rs", "holds with no term (session-held)."),
        ("src/b.rs", timed_term.as_str()),
    ] {
        let request = f.ok(&["lease", "request", path, "--reason", "fixture"]);
        let sent = &request["requests"][0];
        assert_eq!(sent["released"], false, "{request}");
        let id = &sent["sent"]["message"]["messageId"];
        let (inbox, exit) = f.run_as("w", None, &["msg", "inbox", "--no-mark"]);
        assert_eq!(exit, 0, "{inbox}");
        let message = inbox["data"]["messages"]
            .as_array()
            .expect("inbox messages")
            .iter()
            .find(|m| m["messageId"] == *id)
            .expect("lease request in the holder's inbox");
        let text = message["parts"][0]["text"].as_str().expect("request text");
        assert!(text.contains(term), "{text}");
        assert!(!text.contains(&sentinel), "{text}");
    }
}

#[test]
fn new_conflicts_describe_session_leases_in_both_graph_formats() {
    for (legacy, target) in [
        (true, ".mdkg/work/task-1-blocked.md"),
        (false, ".mdkg/work/task-blocked.md"),
    ] {
        let f = Fixture::with_work("shared");
        if legacy {
            let config = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../conformance/base/.mdkg/config.json");
            fs::copy(config, f.0.join(".mdkg/config.json")).expect("legacy graph config");
        }
        let session = running_with_a_claim(&f);
        let (claimed, exit) = f.run_as("w", Some(&session), &["claim", "--new", target]);
        assert_eq!(exit, 0, "{claimed}");
        let (out, exit) = f.run(&["new", "task", "Blocked"]);
        assert_eq!(exit, 5, "{target}: {out}");
        assert_eq!(code(&out), "coord.lease_held", "{out}");
        let d = &out["diagnostics"][0];
        assert_eq!(d["path"], target, "{out}");
        assert!(
            d["message"].as_str().expect("message").starts_with(
                "the new node's file is held by another lease with no term (session-held)"
            ),
            "{out}"
        );
        assert!(
            !f.0.join(target).exists(),
            "the blocked node wasn't created"
        );
    }
}

#[test]
fn completing_a_node_held_by_a_session_reports_no_term() {
    let f = Fixture::with_work("shared");
    common::claimable_work_template(&f.0, "task");
    let node = f.ok(&["new", "task", "Held node", "--status", "todo"]);
    let id = node["node"]["id"].as_str().expect("node id");
    let session = running_with_a_claim(&f);
    let (claimed, exit) = f.run_as("w", Some(&session), &["claim", id]);
    assert_eq!(exit, 0, "{claimed}");
    let (out, exit) = f.run(&["done", id]);
    assert_eq!(exit, 5, "{out}");
    assert_eq!(code(&out), "coord.lease_held", "{out}");
    let d = &out["diagnostics"][0];
    let lease = claimed["data"]["lease"]["id"].as_str().expect("lease id");
    assert!(
        d["message"].as_str().expect("message").ends_with(&format!(
            "is held by another lease with no term (session-held) ({lease})"
        )),
        "{out}"
    );
    assert_eq!(d["holders"], serde_json::json!(["w"]), "{out}");
}

fn code(v: &Value) -> &str {
    v["diagnostics"][0]["code"].as_str().unwrap_or_default()
}

#[test]
fn a_graph_with_no_sessions_lists_none() {
    let f = Fixture::new();
    let d = f.ok(&["session", "list"]);
    assert_eq!(d["sessions"], serde_json::json!([]));
    assert_eq!(d["running"], 0);
    assert_eq!(d["unresolved"], 0);
    assert!(d.get("incarnation").is_none(), "{d}");
    let (listed, exit) = f.text(&["session", "list"]);
    assert_eq!(exit, 0, "{listed}");
    assert_eq!(listed, "no sessions\ntotal: 0 running, 0 unresolved\n");
    let (v, exit) = f.run(&["session", "show", "01a1e500-0000-7000-8000-000000000001"]);
    assert_eq!(code(&v), "session.not_found", "{v}");
    assert_eq!(exit, 3, "{v}");
}

#[test]
fn writes_need_a_boot_and_then_the_newest_incarnation() {
    let f = Fixture::new();
    let (v, exit) = f.run(&[
        "session",
        "open",
        "--incarnation",
        "1",
        "--key",
        "k",
        "--type",
        "worker",
    ]);
    assert_eq!(code(&v), "session.no_incarnation", "{v}");
    assert_eq!(exit, 5);
    assert_eq!(f.boot("boot-a")["incarnation"], 1);
    let id = f.open(1, "k", Some(TASK));
    assert_eq!(f.boot("boot-a")["incarnation"], 2);
    // The replaced service's write is refused, and changes nothing.
    let (v, exit) = f.run(&[
        "session",
        "transition",
        &id,
        "--to",
        "starting",
        "--key",
        "l1",
        "--incarnation",
        "1",
    ]);
    assert_eq!(code(&v), "session.stale_incarnation", "{v}");
    assert_eq!(exit, 5);
    let shown = f.ok(&["session", "show", &id]);
    assert_eq!(shown["session"]["state"], "planned");
    assert_eq!(shown["turns"], serde_json::json!([]));
}

#[test]
fn kill_boot_and_gap_settle_at_the_next_boot() {
    let f = Fixture::new();
    f.boot("boot-a");
    let killed = f.open(1, "a", Some(TASK));
    let gap = f.open(1, "b", None);
    let idle = f.open(1, "c", None);
    f.start(1, &killed, "la");
    let ran = f.running(1, &killed, 1);
    assert_eq!(ran["turn"]["pid"], 4242);
    f.start(1, &gap, "lb");
    // While they run, `session list --live` shows each process.
    let live = f.ok(&["session", "list", "--live", "--state", "running,starting"]);
    let pids: Vec<&Value> = live["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["process"]["pid"])
        .collect();
    assert_eq!(pids.len(), 2, "{live}");
    assert_eq!(live["incarnation"], 1);
    assert_eq!(live["running"], 2);
    assert_eq!(live["unresolved"], 0);
    // The service is killed and comes back on the same machine boot.
    let booted = f.boot("boot-a");
    assert_eq!(booted["rebooted"], false);
    let settled: Vec<(&str, &str)> = booted["settled"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["from"].as_str().unwrap(), s["reason"].as_str().unwrap()))
        .collect();
    assert_eq!(settled, [("running", "restart"), ("starting", "gap")]);
    let shown = f.ok(&["session", "show", &killed]);
    assert_eq!(shown["session"]["state"], "interrupted");
    assert_eq!(shown["session"]["reason"], "restart");
    assert_eq!(shown["turns"][0]["exit"], "lost");
    assert!(shown["session"].get("process").is_none(), "{shown}");
    assert_eq!(
        f.ok(&["session", "show", &idle])["session"]["state"],
        "planned"
    );
    // It resumes under the new incarnation; then the machine reboots.
    f.start(2, &killed, "la2");
    f.running(2, &killed, 2);
    let rebooted = f.boot("boot-b");
    assert_eq!(rebooted["rebooted"], true);
    assert_eq!(rebooted["settled"][0]["reason"], "boot");
    assert_eq!(rebooted["settled"][0]["turn"], 2);
}

/// `--lane`: a task holds one live reviewer session per lane, shown in
/// the session; a duplicate lane is `session.task_busy` (exit 5), and a
/// lane on a worker is refused.
#[test]
fn reviewer_lanes_share_a_task_through_the_cli() {
    let f = Fixture::new();
    f.boot("boot-a");
    let open = |key: &str, kind: &str, lane: &str| {
        f.run(&[
            "session",
            "open",
            "--incarnation",
            "1",
            "--key",
            key,
            "--type",
            kind,
            "--task",
            TASK,
            "--lane",
            lane,
        ])
    };
    let (r1, _) = open("r1", "reviewer", "r-astra-1");
    assert_eq!(r1["data"]["session"]["lane"], "r-astra-1", "{r1}");
    let (r2, exit) = open("r2", "reviewer", "r-neon-1");
    assert_eq!(
        (r2["data"]["session"]["lane"].clone(), exit),
        ("r-neon-1".into(), 0)
    );
    let (dup, exit) = open("r3", "reviewer", "r-astra-1");
    assert_eq!((code(&dup), exit), ("session.task_busy", 5), "{dup}");
    let (worker, _) = open("w1", "worker", "r-astra-1");
    assert_eq!(code(&worker), "usage.invalid_arguments", "{worker}");
}

/// F6: a committed reviewer agent opening its own reviewer session runs
/// in the lane of its name. Another spelling of itself is refused
/// (`api.actor_not_allowed`) rather than opening a second live session on
/// the task; leaving the lane out takes its name, so a second open is
/// `session.task_busy`. The service still names a lane for an agent.
#[test]
fn a_reviewer_agents_own_session_is_bound_to_its_lane() {
    let f = Fixture::new();
    f.git(&["add", "-A"]);
    f.git(&["commit", "-qm", "init"]);
    let (added, _) = f.run_as(
        "launcher",
        None,
        &[
            "agents",
            "add",
            "r-neon-1",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    // `agents add` commits the definition.
    assert_eq!(added["ok"], true, "{added}");
    f.boot("boot-a");
    let open = |actor: &str, key: &str, lane: Option<&str>| {
        let mut args = vec![
            "session",
            "open",
            "--incarnation",
            "1",
            "--key",
            key,
            "--type",
            "reviewer",
            "--task",
            TASK,
        ];
        args.extend(lane.map(|l| ["--lane", l]).into_iter().flatten());
        f.run_as(actor, None, &args)
    };
    for other in ["neon", "r_neon_1", "r-astra-1"] {
        let (refused, _) = open("r-neon-1", &format!("k-{other}"), Some(other));
        assert_eq!(code(&refused), "api.actor_not_allowed", "{refused}");
    }
    let (own, exit) = open("r-neon-1", "k1", None);
    assert_eq!(
        (own["data"]["session"]["lane"].clone(), exit),
        ("r-neon-1".into(), 0),
        "{own}"
    );
    let (again, exit) = open("r-neon-1", "k2", Some("r-neon-1"));
    assert_eq!((code(&again), exit), ("session.task_busy", 5), "{again}");
    // The service opening a session for another lane still names it.
    let (managed, exit) = open("svc", "k3", Some("r-astra-1"));
    assert_eq!(
        (managed["data"]["session"]["lane"].clone(), exit),
        ("r-astra-1".into(), 0),
        "{managed}"
    );
}

#[test]
fn the_transition_table_and_keys_hold_through_the_cli() {
    let f = Fixture::new();
    f.boot("boot-a");
    let id = f.open(1, "a", Some(TASK));
    // Running before starting is refused.
    let (v, exit) = f.run(&[
        "session",
        "transition",
        &id,
        "--to",
        "running",
        "--turn",
        "1",
        "--pid",
        "1",
        "--pid-start",
        "1",
        "--boot-id",
        "b",
        "--incarnation",
        "1",
    ]);
    assert_eq!(code(&v), "session.bad_transition", "{v}");
    assert_eq!(exit, 5);
    // A second live worker on the task is refused.
    let (v, _) = f.run(&[
        "session",
        "open",
        "--incarnation",
        "1",
        "--key",
        "other",
        "--type",
        "worker",
        "--task",
        TASK,
    ]);
    assert_eq!(code(&v), "session.task_busy", "{v}");
    // The same open key opens the same session.
    let again = f.ok(&[
        "session",
        "open",
        "--incarnation",
        "1",
        "--key",
        "a",
        "--type",
        "worker",
        "--task",
        TASK,
    ]);
    assert_eq!(again["replayed"], true);
    assert_eq!(again["session"]["session"], id.as_str());
    // A replayed launch key starts nothing new.
    let first = f.start(1, &id, "launch");
    assert_eq!(first["replayed"], false);
    let replay = f.start(1, &id, "launch");
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["turn"]["turn"], 1);
    f.running(1, &id, 1);
    let (v, _) = f.run(&[
        "session",
        "transition",
        &id,
        "--to",
        "waiting",
        "--reason",
        "nap",
        "--incarnation",
        "1",
    ]);
    assert_eq!(code(&v), "session.bad_reason", "{v}");
    let waiting = f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "waiting",
        "--reason",
        "review",
        "--wait-on",
        "head 0123abcd",
        "--exit",
        "handoff",
        "--incarnation",
        "1",
    ]);
    assert_eq!(waiting["from"], "running");
    assert_eq!(waiting["turn"]["exit"], "handoff");
    let touched = f.run(&["session", "touch", &id, "--turn", "1", "--incarnation", "1"]);
    assert_eq!(code(&touched.0), "session.bad_transition", "{}", touched.0);
    let done = f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "done",
        "--reason",
        "merge_ready",
        "--incarnation",
        "1",
    ]);
    assert_eq!(done["session"]["state"], "done");
    let listed = f.ok(&["session", "list", "--task", TASK, "--type", "worker"]);
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        f.ok(&["session", "list", "--live"])["sessions"],
        serde_json::json!([])
    );
    let (v, _) = f.run(&["session", "list", "--state", "sleeping"]);
    assert_eq!(code(&v), "usage.invalid_arguments", "{v}");
}

/// SESSIONTIPCLEAR through the CLI: an end with `--clear-harness-session`
/// and its reason leaves no harness session; one that omits it keeps the
/// old; a clear with no reason, or naming a harness session, is refused.
#[test]
fn an_end_clears_the_harness_session_with_clear_harness_session() {
    let f = Fixture::new();
    f.boot("boot-a");
    let id = f.open(1, "a", None);
    f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "starting",
        "--key",
        "l1",
        "--harness-session",
        "h1",
        "--incarnation",
        "1",
    ]);
    f.running(1, &id, 1);
    let end = |extra: &[&str]| {
        let mut args = vec![
            "session",
            "transition",
            id.as_str(),
            "--to",
            "interrupted",
            "--reason",
            "resume_conflict",
            "--incarnation",
            "1",
        ];
        args.extend(extra);
        f.run(&args)
    };
    for extra in [
        &["--clear-harness-session"][..],
        &[
            "--clear-harness-session",
            "--harness-session",
            "h2",
            "--harness-session-reason",
            "resume_conflict",
        ][..],
    ] {
        let (v, exit) = end(extra);
        assert_eq!(code(&v), "usage.invalid_arguments", "{extra:?}: {v}");
        assert_eq!(exit, 1, "{v}");
    }
    let show = |f: &Fixture| f.ok(&["session", "show", &id])["session"].clone();
    assert_eq!(show(&f)["harness_session"], "h1");
    let (v, _) = end(&[
        "--clear-harness-session",
        "--harness-session-reason",
        "resume_conflict",
    ]);
    assert_eq!(v["ok"], true, "{v}");
    assert!(v["data"]["session"].get("harness_session").is_none(), "{v}");
    let shown = show(&f);
    assert!(shown.get("harness_session").is_none(), "{shown}");
    assert_eq!(shown["harness_session_reason"], "resume_conflict");
    // An end that omits it keeps the harness session it has.
    f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "starting",
        "--key",
        "l2",
        "--harness-session",
        "h3",
        "--incarnation",
        "1",
    ]);
    f.running(1, &id, 2);
    let (v, _) = end(&[]);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(show(&f)["harness_session"], "h3");
}

/// The lease with this scope among `status`'s, if active.
fn active_lease(f: &Fixture, scope: &str) -> Option<Value> {
    let d = f.ok(&["status"]);
    let mut found = None;
    let mut walk = vec![d];
    while let Some(v) = walk.pop() {
        match v {
            Value::Object(m) => {
                if m.get("scope").and_then(Value::as_str) == Some(scope)
                    && m.get("status").and_then(Value::as_str) == Some("active")
                    && m.contains_key("owner")
                {
                    found = Some(Value::Object(m));
                    break;
                }
                walk.extend(m.into_iter().map(|(_, v)| v));
            }
            Value::Array(a) => walk.extend(a),
            _ => {}
        }
    }
    found
}

/// A session's leases have no TTL; a wait for review gives up the
/// committed, clean ones and keeps a dirty one;
/// a resume claims them back, waiting while someone else holds one; the
/// session's end releases the rest; and an ended session holds nothing new.
#[test]
fn a_session_holds_leases_until_it_ends_and_gives_up_committed_ones_while_waiting() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("src")).expect("src");
    fs::write(f.0.join("src/a.rs"), "a\n").expect("a");
    fs::write(f.0.join("src/b.rs"), "b\n").expect("b");
    f.git(&["add", "-A"]);
    f.git(&["commit", "-q", "-m", "start"]);
    f.boot("boot-a");
    let cwd = f.0.to_string_lossy().to_string();
    let id = f.open(1, "w1", Some(TASK));
    f.start(1, &id, "l1");
    f.running(1, &id, 1);

    // A process the launcher started for the session claims for it.
    for path in ["src/a.rs", "src/b.rs"] {
        let (v, exit) = f.run_as("w", Some(&id), &["claim", path]);
        assert_eq!((v["ok"].as_bool(), exit), (Some(true), 0), "{v}");
        assert_eq!(v["data"]["lease"]["session"], id.as_str(), "{v}");
        assert_eq!(v["data"]["lease"]["deadline_ms"], 9_007_199_254_740_991_u64);
    }
    // Renewing changes nothing, and a claim with no session is a TTL lease.
    let (v, _) = f.run_as("w", None, &["renew"]);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(
        active_lease(&f, "src/a.rs").expect("a")["deadline_ms"],
        9_007_199_254_740_991_u64
    );

    // a.rs committed straight after the claim, most often in the claim's
    // own second, which counts too; b.rs left dirty.
    fs::write(f.0.join("src/a.rs"), "a2\n").expect("a2");
    f.git(&["add", "src/a.rs"]);
    f.git(&["commit", "-q", "-m", "a"]);
    fs::write(f.0.join("src/b.rs"), "b2\n").expect("b2");

    let waiting = f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "waiting",
        "--reason",
        "review",
        "--cwd",
        &cwd,
        "--incarnation",
        "1",
    ]);
    assert_eq!(
        waiting["released"].as_array().map(Vec::len),
        Some(1),
        "{waiting}"
    );
    assert!(active_lease(&f, "src/a.rs").is_none(), "a.rs given up");
    assert!(active_lease(&f, "src/b.rs").is_some(), "dirty b.rs kept");

    // Someone takes a.rs meanwhile: the resume waits for it, and asks.
    let (v, exit) = f.run_as("o", None, &["claim", "src/a.rs"]);
    assert_eq!((v["ok"].as_bool(), exit), (Some(true), 0), "{v}");
    let (v, exit) = f.run(&[
        "session",
        "transition",
        &id,
        "--to",
        "starting",
        "--key",
        "l2",
        "--incarnation",
        "1",
    ]);
    assert_eq!(code(&v), "session.lease_wait", "{v}");
    assert_eq!(exit, 5, "{v}");
    let shown = f.ok(&["session", "show", &id]);
    assert_eq!(
        shown["session"]["state"], "waiting",
        "nothing moved: {shown}"
    );

    // A replay of the first start moves nothing, so it claims nothing
    // and asks no one: it answers as before even while a.rs is taken.
    let replay = f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "starting",
        "--key",
        "l1",
        "--incarnation",
        "1",
    ]);
    assert_eq!(replay["replayed"], true, "{replay}");
    assert_eq!(
        active_lease(&f, "src/a.rs").expect("a")["owner"],
        "o",
        "{replay}"
    );

    // Once it's free, the resume claims it back for the session.
    let (v, _) = f.run_as("o", None, &["release", "src/a.rs"]);
    assert_eq!(v["ok"], true, "{v}");
    let resumed = f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "starting",
        "--key",
        "l2",
        "--incarnation",
        "1",
    ]);
    assert_eq!(
        resumed["reclaimed"],
        serde_json::json!(["src/a.rs"]),
        "{resumed}"
    );
    let a = active_lease(&f, "src/a.rs").expect("a again");
    assert_eq!(
        (a["owner"].as_str(), a["session"].as_str()),
        (Some("w"), Some(id.as_str()))
    );
    f.running(1, &id, 2);

    // The end releases everything the session holds, in one move.
    let done = f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "done",
        "--reason",
        "merge_ready",
        "--incarnation",
        "1",
    ]);
    assert_eq!(done["released"].as_array().map(Vec::len), Some(2), "{done}");
    assert!(active_lease(&f, "src/a.rs").is_none());
    assert!(active_lease(&f, "src/b.rs").is_none());
    // An ended session holds nothing new.
    let (v, exit) = f.run_as("w", Some(&id), &["claim", "src/a.rs"]);
    assert_eq!(code(&v), "session.ended", "{v}");
    assert_eq!(exit, 5, "{v}");
    let (v, _) = f.run_as(
        "w",
        Some("01a1e500-0000-7000-8000-000000000009"),
        &["claim", "src/a.rs"],
    );
    assert_eq!(code(&v), "session.not_found", "{v}");
}

/// Each lease is judged in its own worktree:
/// a session holding a path on two branches, committed in one worktree
/// and left dirty in the other, gives up only the committed one at its
/// wait for review, whichever worktree it waits from.
#[test]
fn a_branch_lease_is_parked_only_when_its_own_worktree_is_committed_and_clean() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("src")).expect("src");
    fs::write(f.0.join("src/a.rs"), "a\n").expect("a");
    f.git(&["add", "-A"]);
    f.git(&["commit", "-q", "-m", "start"]);
    f.git(&["config", "mdkg.leaseScope", "branch"]);
    let other = Fixture(common::temp::dir("mdkg-session-b"));
    let other_path = other.0.to_string_lossy().to_string();
    f.git(&["worktree", "add", "-q", "-b", "b", &other_path, "main"]);
    f.boot("boot-a");
    let id = f.open(1, "w1", Some(TASK));
    f.start(1, &id, "l1");
    f.running(1, &id, 1);

    // The session claims src/a.rs on main here, and on b in the other
    // worktree.
    let (v, exit) = f.run_as("w", Some(&id), &["claim", "src/a.rs"]);
    assert_eq!((v["ok"].as_bool(), exit), (Some(true), 0), "{v}");
    assert_eq!(v["data"]["lease"]["branch"], "main", "{v}");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut cmd);
    let out = cmd
        .current_dir(&other.0)
        .env("MDKG_SESSION", &id)
        .args(["--as", "w", "claim", "src/a.rs", "--json"])
        .output()
        .expect("mdkg runs");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["data"]["lease"]["branch"], "b", "{v}");

    // Committed on main, dirty on b.
    fs::write(f.0.join("src/a.rs"), "a2\n").expect("a2");
    f.git(&["commit", "-q", "-am", "a on main"]);
    fs::write(other.0.join("src/a.rs"), "a on b, not committed\n").expect("dirty");

    let cwd = f.0.to_string_lossy().to_string();
    let waiting = f.ok(&[
        "session",
        "transition",
        &id,
        "--to",
        "waiting",
        "--reason",
        "review",
        "--cwd",
        &cwd,
        "--incarnation",
        "1",
    ]);
    assert_eq!(
        waiting["released"].as_array().map(Vec::len),
        Some(1),
        "only main's lease is parked: {waiting}"
    );
    let held = active_lease(&f, "src/a.rs").expect("b's lease is still held");
    assert_eq!(held["branch"], "b", "{held}");
}

/// A session running in `f`'s repository that has claimed `src/a.rs`
/// (committed, then claimed): its id.
fn running_with_a_claim(f: &Fixture) -> String {
    fs::create_dir_all(f.0.join("src")).expect("src");
    fs::write(f.0.join("src/a.rs"), "a\n").expect("a");
    f.git(&["add", "-A"]);
    f.git(&["commit", "-q", "-m", "start"]);
    f.boot("boot-a");
    let id = f.open(1, "w1", Some(TASK));
    f.start(1, &id, "l1");
    f.running(1, &id, 1);
    let (v, exit) = f.run_as("w", Some(&id), &["claim", "src/a.rs"]);
    assert_eq!((v["ok"].as_bool(), exit), (Some(true), 0), "{v}");
    id
}

/// `session transition <id> --to waiting --reason review --cwd <cwd>`:
/// how many leases it gave up (none listed when it gave up none).
fn wait_for_review_from(f: &Fixture, id: &str, cwd: &std::path::Path) -> usize {
    let cwd = cwd.to_string_lossy().to_string();
    let waiting = f.ok(&[
        "session",
        "transition",
        id,
        "--to",
        "waiting",
        "--reason",
        "review",
        "--cwd",
        &cwd,
        "--incarnation",
        "1",
    ]);
    waiting["released"].as_array().map_or(0, Vec::len)
}

/// A `--cwd` in another repository never frees a lease,
/// though that repository committed and left clean a path of the same
/// name after the claim; the lease's own path is still dirty.
#[test]
fn a_wait_from_another_repository_parks_nothing() {
    let f = Fixture::new();
    let id = running_with_a_claim(&f);
    fs::write(f.0.join("src/a.rs"), "a, not committed\n").expect("dirty");
    let other = Fixture(common::temp::dir("mdkg-session-x"));
    fs::create_dir_all(other.0.join("src")).expect("x");
    common::test_git::init(&other.0, "main");
    fs::write(other.0.join("src/a.rs"), "x\n").expect("x a.rs");
    other.git(&["add", "-A"]);
    other.git(&["commit", "-q", "-m", "x's own a.rs"]);
    assert_eq!(wait_for_review_from(&f, &id, &other.0), 0);
    assert!(active_lease(&f, "src/a.rs").is_some(), "still held");
}

/// A `--cwd` in a subfolder of the worktree is judged at the
/// worktree's top, so an edit git status can't see (a skip-worktree
/// file's) still keeps the lease, however the index lists paths there.
#[test]
fn a_wait_from_a_subfolder_is_judged_at_the_worktree_top() {
    let f = Fixture::new();
    let id = running_with_a_claim(&f);
    fs::write(f.0.join("src/a.rs"), "a2\n").expect("a2");
    f.git(&["commit", "-q", "-am", "a"]);
    f.git(&["update-index", "--skip-worktree", "src/a.rs"]);
    fs::write(f.0.join("src/a.rs"), "a3, hidden from status\n").expect("hidden");
    assert_eq!(wait_for_review_from(&f, &id, &f.0.join("src")), 0);
    assert!(active_lease(&f, "src/a.rs").is_some(), "still held");
}

/// A branch checked out in two worktrees (`worktree add -f`)
/// is judged in both: a lease held on it is given up only when it's clean
/// in each.
#[test]
fn a_branch_checked_out_twice_is_judged_in_both_worktrees() {
    let f = Fixture::new();
    f.git(&["config", "mdkg.leaseScope", "branch"]);
    let id = running_with_a_claim(&f);
    let dup = Fixture(common::temp::dir("mdkg-session-dup"));
    let dup_path = dup.0.to_string_lossy().to_string();
    f.git(&["worktree", "add", "-q", "-f", &dup_path, "main"]);
    assert_eq!(
        active_lease(&f, "src/a.rs").expect("held")["branch"],
        "main"
    );
    fs::write(f.0.join("src/a.rs"), "a2\n").expect("a2");
    f.git(&["commit", "-q", "-am", "a"]);
    fs::write(dup.0.join("src/a.rs"), "a in dup, not committed\n").expect("dirty");
    assert_eq!(wait_for_review_from(&f, &id, &f.0), 0);
    assert!(active_lease(&f, "src/a.rs").is_some(), "still held");
}

/// K1: an attached (external) session is opened with `--owner external`,
/// shown with its owner, left alone by `session boot`, and moved after
/// the boot with no incarnation; a managed session still needs one.
#[test]
fn an_external_session_survives_a_boot_and_needs_no_incarnation() {
    let f = Fixture::new();
    f.boot("boot-a");
    let managed = f.open(1, "m", None);
    let opened = f.ok(&[
        "session",
        "open",
        "--owner",
        "external",
        "--key",
        "e",
        "--type",
        "worker",
        "--harness",
        "claude",
    ]);
    assert_eq!(opened["session"]["owner"], "external", "{opened}");
    let ext = opened["session"]["session"].as_str().unwrap().to_string();
    let shown = f.ok(&["session", "show", &managed]);
    assert_eq!(shown["session"]["owner"], "managed", "absent means managed");
    f.start(1, &ext, "le");
    f.running(1, &ext, 1);
    f.start(1, &managed, "lm");

    let booted = f.boot("boot-a");
    let settled: Vec<&str> = booted["settled"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session"].as_str().unwrap())
        .collect();
    assert_eq!(settled, [managed.as_str()], "{booted}");
    let listed = f.ok(&["session", "list", "--state", "running"]);
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{listed}");
    assert_eq!(sessions[0]["session"], ext.as_str());
    assert_eq!(sessions[0]["owner"], "external");
    assert_eq!(
        sessions[0]["process"]["pid"], 4242,
        "its process is still open"
    );

    // After the boot, the external writer moves its session with no
    // incarnation; a managed writer with none is refused as before.
    let touched = f.ok(&["session", "touch", &ext, "--turn", "1"]);
    assert_eq!(touched["written"], true);
    let waited = f.ok(&[
        "session",
        "transition",
        &ext,
        "--to",
        "waiting",
        "--reason",
        "answer",
    ]);
    assert_eq!(waited["session"]["state"], "waiting");
    let (v, _) = f.run(&[
        "session",
        "transition",
        &managed,
        "--to",
        "held",
        "--reason",
        "stop",
    ]);
    assert_eq!(code(&v), "usage.invalid_arguments", "{v}");
    let (v, exit) = f.run(&[
        "session",
        "transition",
        &managed,
        "--to",
        "held",
        "--reason",
        "stop",
        "--incarnation",
        "1",
    ]);
    assert_eq!(code(&v), "session.stale_incarnation", "{v}");
    assert_eq!(exit, 5);
    let (v, _) = f.run(&[
        "session", "open", "--owner", "nobody", "--key", "x", "--type", "worker",
    ]);
    assert_eq!(code(&v), "usage.invalid_arguments", "{v}");
}

/// The text `session show` and `session list` print
/// name each session's owner, managed as well as external.
#[test]
fn text_show_and_list_name_the_owner() {
    let f = Fixture::new();
    f.boot("boot-a");
    let managed = f.open(1, "m", None);
    let opened = f.ok(&[
        "session", "open", "--owner", "external", "--key", "e", "--type", "worker",
    ]);
    let ext = opened["session"]["session"].as_str().unwrap().to_string();
    let (shown, exit) = f.text(&["session", "show", &managed]);
    assert_eq!(exit, 0, "{shown}");
    assert!(
        shown.starts_with(&format!("{managed} worker planned [managed]")),
        "{shown}"
    );
    let (shown, _) = f.text(&["session", "show", &ext]);
    assert!(
        shown.starts_with(&format!("{ext} worker planned [external]")),
        "{shown}"
    );
    let (listed, exit) = f.text(&["session", "list"]);
    assert_eq!(exit, 0, "{listed}");
    let mut lines: Vec<&str> = listed.lines().collect();
    assert_eq!(lines.pop(), Some("total: 0 running, 2 unresolved"));
    lines.sort_unstable();
    let mut want = vec![
        format!("{managed} worker planned [managed]"),
        format!("{ext} worker planned [external]"),
    ];
    want.sort_unstable();
    assert_eq!(lines, want, "{listed}");
}

/// Schema "9" boot dispositions: `session boot --dispositions-file` atomically
/// records durable boot dispositions, legacy `session boot` preserves exact
/// response compatibility (omitting empty `dispositions`), `session list
/// --boot-dispositions` and `session show` expose them across crashes/reboots,
/// `session clear-boot-disposition` clears them idempotently under the current
/// incarnation, and invalid dispositions abort the whole boot transaction.
#[test]
fn session_boot_dispositions_cli_roundtrip_crash_recovery_and_atomicity() {
    let f = Fixture::new();
    let boot1 = f.boot("boot-a");
    assert!(
        boot1.get("dispositions").is_none(),
        "legacy boot omits empty dispositions: {boot1}"
    );
    let s1 = f.open(1, "s1", None);
    let s2 = f.open(1, "s2", None);
    for (s, key, pid) in [(&s1, "l1", "111"), (&s2, "l2", "222")] {
        f.ok(&[
            "session",
            "transition",
            s,
            "--to",
            "starting",
            "--key",
            key,
            "--incarnation",
            "1",
        ]);
        f.ok(&[
            "session",
            "transition",
            s,
            "--to",
            "running",
            "--turn",
            "1",
            "--pid",
            pid,
            "--pid-start",
            "st",
            "--boot-id",
            "boot-a",
            "--incarnation",
            "1",
        ]);
    }

    // Invalid disposition file (unknown session) aborts the entire boot atomically.
    let bad_file = f.0.join("bad-dispositions.json");
    fs::write(
        &bad_file,
        serde_json::json!([
            {"session": s1, "turn": 1, "disposition": "resume", "deadline_ms": 50_000},
            {"session": "no-such-session", "turn": 1, "disposition": "hold", "reason": "unproven_process"}
        ])
        .to_string(),
    )
    .unwrap();
    let (err, exit) = f.run(&[
        "session",
        "boot",
        "--boot-id",
        "boot-a",
        "--pid",
        "101",
        "--dispositions-file",
        bad_file.to_str().unwrap(),
    ]);
    assert_eq!(exit, 3, "{err}");
    assert_eq!(code(&err), "session.not_found", "{err}");

    // Observed turn mismatch aborts the entire boot atomically.
    let bad_turn_file = f.0.join("bad-turn-dispositions.json");
    fs::write(
        &bad_turn_file,
        serde_json::json!([
            {"session": s1, "turn": 2, "disposition": "resume", "deadline_ms": 50_000}
        ])
        .to_string(),
    )
    .unwrap();
    let (turn_err, turn_exit) = f.run(&[
        "session",
        "boot",
        "--boot-id",
        "boot-a",
        "--pid",
        "101",
        "--dispositions-file",
        bad_turn_file.to_str().unwrap(),
    ]);
    assert_eq!(turn_exit, 5, "{turn_err}");
    assert_eq!(code(&turn_err), "session.turn_mismatch", "{turn_err}");

    // Verify s1 is STILL running and incarnation is STILL 1.
    let listed = f.ok(&["session", "list"]);
    assert_eq!(listed["incarnation"], 1, "{listed}");
    let shown_s1 = f.ok(&["session", "show", &s1]);
    assert_eq!(shown_s1["session"]["state"], "running", "{shown_s1}");

    // Valid dispositions land atomically inside `session.boot`.
    let good_file = f.0.join("good-dispositions.json");
    fs::write(
        &good_file,
        serde_json::json!([
            {"session": s1, "turn": 1, "disposition": "hold", "reason": "unproven_process"},
            {"session": s2, "turn": 1, "disposition": "resume", "deadline_ms": 90_000}
        ])
        .to_string(),
    )
    .unwrap();
    let boot2 = f.ok(&[
        "session",
        "boot",
        "--boot-id",
        "boot-a",
        "--pid",
        "102",
        "--dispositions-file",
        good_file.to_str().unwrap(),
    ]);
    assert_eq!(boot2["incarnation"], 2, "{boot2}");
    assert_eq!(
        boot2["dispositions"].as_array().unwrap().len(),
        2,
        "{boot2}"
    );

    // Simulate crash & reboot (incarnation 3 with no dispositions): durable
    // dispositions from incarnation 2 survive intact and are readable via
    // `session list --boot-dispositions` and `session show`.
    let boot3 = f.boot("boot-a");
    assert_eq!(boot3["incarnation"], 3, "{boot3}");
    assert!(boot3.get("dispositions").is_none(), "{boot3}");

    let pending = f.ok(&["session", "list", "--boot-dispositions"]);
    let rows = pending["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{pending}");
    let show_s2 = f.ok(&["session", "show", &s2]);
    assert_eq!(
        show_s2["session"]["boot_disposition"]["disposition"], "resume",
        "{show_s2}"
    );
    assert_eq!(
        show_s2["session"]["boot_disposition"]["deadline_ms"], 90_000,
        "{show_s2}"
    );

    // Clear `s2` via `session clear-boot-disposition` (idempotent on second call).
    let cleared = f.ok(&[
        "session",
        "clear-boot-disposition",
        &s2,
        "--incarnation",
        "3",
    ]);
    assert_eq!(cleared["cleared"], true, "{cleared}");
    let cleared_again = f.ok(&[
        "session",
        "clear-boot-disposition",
        &s2,
        "--incarnation",
        "3",
    ]);
    assert_eq!(cleared_again["cleared"], false, "{cleared_again}");

    // Clear `s1` atomically via `session transition --clear-boot-disposition`.
    f.ok(&[
        "session",
        "transition",
        &s1,
        "--to",
        "held",
        "--reason",
        "unproven_process",
        "--incarnation",
        "3",
        "--clear-boot-disposition",
    ]);
    let remaining = f.ok(&["session", "list", "--boot-dispositions"]);
    assert_eq!(remaining["sessions"], serde_json::json!([]), "{remaining}");
}

#[test]
fn transition_expected_from_and_turn_cli_checks_and_zero_writes() {
    let f = Fixture::new();
    let boot1 = f.boot("boot-a");
    assert_eq!(boot1["incarnation"], 1);
    let s1 = f.open(1, "k-cas", None);
    let s2 = f.open(1, "k-omit", None);

    // Start and run turn 1 using --expected-from / --expected-turn.
    f.ok(&[
        "session",
        "transition",
        &s1,
        "--to",
        "starting",
        "--expected-from",
        "planned",
        "--expected-turn",
        "0",
        "--key",
        "l-1",
        "--incarnation",
        "1",
    ]);
    f.ok(&[
        "session",
        "transition",
        &s1,
        "--to",
        "running",
        "--expected-from",
        "starting",
        "--expected-turn",
        "1",
        "--turn",
        "1",
        "--pid",
        "101",
        "--pid-start",
        "st-1",
        "--boot-id",
        "boot-a",
        "--incarnation",
        "1",
    ]);

    let events_before = f.ok(&["session", "events", &s1])["events"]
        .as_array()
        .unwrap()
        .len();

    // State mismatch refuses with session.state_mismatch and writes nothing.
    let (state_err, state_code) = f.run(&[
        "session",
        "transition",
        &s1,
        "--to",
        "done",
        "--expected-from",
        "interrupted",
        "--expected-turn",
        "1",
        "--reason",
        "report",
        "--incarnation",
        "1",
    ]);
    assert_ne!(state_code, 0);
    assert_eq!(code(&state_err), "session.state_mismatch", "{state_err}");

    // Turn mismatch refuses with session.turn_mismatch and writes nothing.
    let (turn_err, turn_code) = f.run(&[
        "session",
        "transition",
        &s1,
        "--to",
        "done",
        "--expected-from",
        "running",
        "--expected-turn",
        "2",
        "--reason",
        "report",
        "--incarnation",
        "1",
    ]);
    assert_ne!(turn_code, 0);
    assert_eq!(code(&turn_err), "session.turn_mismatch", "{turn_err}");
    assert_eq!(
        turn_err["diagnostics"][0]["message"], "turn 2 isn't the session's current turn (1)",
        "{turn_err}"
    );

    let events_after = f.ok(&["session", "events", &s1])["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after, events_before);
    assert_eq!(
        f.ok(&["session", "show", &s1])["session"]["state"],
        "running"
    );

    // Matching both expected fields succeeds.
    let done = f.ok(&[
        "session",
        "transition",
        &s1,
        "--to",
        "done",
        "--expected-from",
        "running",
        "--expected-turn",
        "1",
        "--reason",
        "merge_ready",
        "--incarnation",
        "1",
    ]);
    assert_eq!(done["session"]["state"], "done", "{done}");

    // Omitting expected fields behaves identically to before, including legacy
    // `starting -> running` turn-mismatch wording ("open turn").
    f.start(1, &s2, "l-omit");
    let (legacy_turn_err, legacy_turn_code) = f.run(&[
        "session",
        "transition",
        &s2,
        "--to",
        "running",
        "--turn",
        "9",
        "--pid",
        "200",
        "--pid-start",
        "st",
        "--boot-id",
        "boot-a",
        "--incarnation",
        "1",
    ]);
    assert_ne!(legacy_turn_code, 0);
    assert_eq!(
        code(&legacy_turn_err),
        "session.turn_mismatch",
        "{legacy_turn_err}"
    );
    assert_eq!(
        legacy_turn_err["diagnostics"][0]["message"], "turn 9 isn't the session's open turn (1)",
        "{legacy_turn_err}"
    );
    f.running(1, &s2, 1);
    let omit = f.ok(&[
        "session",
        "transition",
        &s2,
        "--to",
        "done",
        "--reason",
        "report",
        "--incarnation",
        "1",
    ]);
    assert_eq!(omit["session"]["state"], "done", "{omit}");
}

impl Fixture {
    /// Ends `id`'s open turn: it waits for an answer.
    fn wait(&self, inc: u64, id: &str) -> Value {
        let inc = inc.to_string();
        self.ok(&[
            "session",
            "transition",
            id,
            "--to",
            "waiting",
            "--reason",
            "answer",
            "--incarnation",
            &inc,
        ])
    }

    /// Runs one whole turn of `id`, numbered `turn`.
    fn turn(&self, inc: u64, id: &str, turn: u64) {
        self.start(inc, id, &format!("launch-{turn}"));
        self.running(inc, id, turn);
        self.wait(inc, id);
    }

    /// Every page of `session <what>` from `after`, two at a time: each
    /// row's `key`, and the last cursor.
    fn pages(
        &self,
        what: &str,
        id: &str,
        after: Option<String>,
        key: &str,
    ) -> (Vec<Value>, String) {
        let (mut rows, mut at) = (Vec::new(), after);
        loop {
            let mut args = vec!["session", what, id, "--limit", "2"];
            if let Some(c) = &at {
                args.extend(["--after", c.as_str()]);
            }
            let d = self.ok(&args);
            assert_eq!(d["session"], id, "{d}");
            let page = d[what].as_array().expect("rows").clone();
            assert!(page.len() <= 2, "{d}");
            rows.extend(page.iter().map(|r| r[key].clone()));
            at = d["cursor"].as_str().map(Into::into);
            if d["more"] == false {
                return (rows, at.expect("a cursor"));
            }
        }
    }
}

/// `session turns` and `session events` page through one session from a
/// cursor, across processes (each command is one), exactly once each,
/// and refuse a bad limit or cursor with a typed code.
#[test]
fn session_turns_and_events_page_from_a_cursor_across_processes() {
    let f = Fixture::new();
    let inc = f.boot("boot-a")["incarnation"].as_u64().unwrap();
    let a = f.open(inc, "a", None);
    let b = f.open(inc, "b", None);

    // An empty session: no turns, no cursor.
    let empty = f.ok(&["session", "turns", &a]);
    assert_eq!(empty["turns"], serde_json::json!([]), "{empty}");
    assert!(empty.get("cursor").is_none(), "{empty}");
    assert_eq!(empty["more"], false, "{empty}");

    for n in 1..=3 {
        f.turn(inc, &a, n);
        f.turn(inc, &b, n);
    }
    let (turns, turn_at) = f.pages("turns", &a, None, "turn");
    assert_eq!(turns, [1, 2, 3].map(Value::from));
    let (events, event_at) = f.pages("events", &a, None, "type");
    assert_eq!(events.len(), 10, "{events:?}");
    assert_eq!(events[0], "mdkg.session.planned");
    assert_eq!(events[1], "mdkg.session.starting");

    // Appended since: on the next page, once.
    f.turn(inc, &a, 4);
    let (more, _) = f.pages("turns", &a, Some(turn_at.clone()), "turn");
    assert_eq!(more, [Value::from(4)]);
    let (more, last) = f.pages("events", &a, Some(event_at), "type");
    assert_eq!(
        more,
        [
            "mdkg.session.starting",
            "mdkg.session.running",
            "mdkg.session.waiting"
        ]
    );
    let none = f.ok(&["session", "events", &a, "--after", &last]);
    assert_eq!(none["events"], serde_json::json!([]), "{none}");
    assert_eq!(none["cursor"], last.as_str(), "{none}");

    // Refusals, each with its code.
    for limit in ["0", "1001"] {
        let (v, exit) = f.run(&["session", "turns", &a, "--limit", limit]);
        assert_eq!(code(&v), "usage.invalid_arguments", "{v}");
        assert_ne!(exit, 0);
    }
    let other = f.ok(&["session", "turns", &b, "--limit", "1"])["cursor"]
        .as_str()
        .unwrap()
        .to_string();
    let (v, _) = f.run(&["session", "turns", &a, "--after", &other]);
    assert_eq!(code(&v), "api.cursor_foreign", "{v}");
    let (v, _) = f.run(&["session", "events", &a, "--after", "not-a-cursor"]);
    assert_eq!(code(&v), "api.bad_cursor", "{v}");
    let (head, tail) = turn_at.split_at(turn_at.len() - 1);
    let tampered = format!("{head}{}", if tail == "0" { "1" } else { "0" });
    let (v, _) = f.run(&["session", "turns", &a, "--after", &tampered]);
    assert_eq!(code(&v), "api.cursor_reset", "{v}");
    let (v, _) = f.run(&["session", "events", "01a1e500-0000-7000-8000-00000000dead"]);
    assert_eq!(code(&v), "session.not_found", "{v}");
}
