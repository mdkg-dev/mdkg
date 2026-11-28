//! A supervisor killed mid-turn leaves its harness running: the next
//! supervisor of that agent starts no turn while it may run, reports it
//! once as `run.harness_orphaned`, and goes on once it ends, or stops its
//! group at the turn's deadline (DECISIONS D2 (a) and D3, 2026-11-11).

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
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
        .env("MDKG_WAIT_POLL_MS", "20")
        // Never the real Keychain: no key there, as far as tests know.
        .env("MDKG_RUN_SECURITY", "/usr/bin/false")
        .env_remove("MDKG_RUN_MDKG")
}

fn sh(dir: &Path, args: &[&str]) {
    let out = isolated(Command::new("git").arg("-C").arg(dir).args(args))
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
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

fn ok(root: &Path, actor: &str, args: &[&str]) -> Value {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .args(["--as", actor])
        .args(common::agent_turn_args(root, args))
        .arg("--json")
        .output()
        .expect("run mdkg");
    let text = String::from_utf8_lossy(&out.stdout);
    let envelope: Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("not JSON: {text}"));
    assert_eq!(out.status.code(), Some(0), "{args:?}: {envelope}");
    envelope
}

/// A repository on `main` with the launcher's graph worktree, and a worker
/// `writer` defined in its own file; returns the graph worktree.
fn make_repo() -> (Scratch, PathBuf) {
    let dir = fs::canonicalize(common::temp::dir("mdkg-cli-orphans")).expect("canonical");
    let repo = dir.join("repo");
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    let (base, case) = (
        conformance.join("base"),
        conformance.join("cases/g01-valid-basic"),
    );
    fs::create_dir_all(&repo).expect("repo");
    common::template::copy(
        "orphans-repo",
        &[&base, &case],
        |repo| {
            copy_tree(&base, repo);
            copy_tree(&case, repo);
            fs::remove_file(repo.join("commands")).ok();
            fs::remove_file(repo.join("README.md")).ok();
            fs::write(
                repo.join(".gitignore"),
                "*.args\n*.prompt\n*.environ\nfake-reply\n/.worktrees/\n",
            )
            .expect("ignore");
            let config = repo.join(".mdkg/config.json");
            let mut cfg: Value =
                serde_json::from_slice(&fs::read(&config).expect("config")).expect("json");
            cfg["agents"] = json!({});
            fs::write(&config, cfg.to_string()).expect("w");
            sh(repo, &["init", "-q", "-b", "main"]);
            sh(repo, &["add", "."]);
            sh(repo, &["commit", "-q", "-m", "init"]);
            let migration = ok(repo, "launcher", &["migrate", "--dry-run"]);
            let plan = migration["data"]["plan"].as_str().expect("migration plan");
            ok(repo, "launcher", &["migrate", "--apply", plan]);
        },
        &repo,
    );
    let root = repo.join(".worktrees/graph");
    sh(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "mdkg-graph",
            root.to_str().expect("utf-8"),
            "main",
        ],
    );
    ok(&repo, "launcher", &["install"]);
    fs::create_dir_all(root.join(".mdkg/agents")).expect("test fixture");
    fs::write(
        root.join(".mdkg/agents/writer.json"),
        json!({"schema":"mdkg.agent.v1","harness":"claude","role":"worker","worktree":true})
            .to_string(),
    )
    .expect("test fixture");
    sh(&root, &["add", ".mdkg/agents/writer.json"]);
    sh(&root, &["commit", "-qm", "configure writer"]);
    ok(&root, "launcher", &["agents", "prepare", "writer"]);
    (Scratch(dir), root)
}

/// `agents up` with `harness` as Claude, in a process group of its own,
/// its output in `logs`. The first is a manual pass (`writer --once
/// --prompt`); the restart is the supervisor loop (`--once` with no names),
/// which a mail to writer wakes.
fn up(root: &Path, harness: &Path, extra: &[&str], logs: &Path, name: &str) -> std::process::Child {
    let args: &[&str] = if name == "first" {
        &[
            "agents", "up", "writer", "--once", "--prompt", "Wait.", "--json",
        ]
    } else {
        &["agents", "up", "--once", "--json"]
    };
    let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    // The first supervisor's run lease lasts 2 s, so the restart, past it,
    // makes a fresh claim with no takeover: the records decide, not the
    // lease.
    if name == "first" {
        command.env("MDKG_LEASE_TTL_MS", "2000");
    }
    isolated(command.current_dir(root))
        .args([
            "--root",
            root.to_str().expect("test fixture"),
            "--as",
            "launcher",
        ])
        .args(args)
        .args(extra)
        .env("MDKG_RUN_CLAUDE", harness)
        .stdout(fs::File::create(logs.join(format!("{name}.out"))).expect("test fixture"))
        .stderr(fs::File::create(logs.join(format!("{name}.err"))).expect("test fixture"))
        .process_group(0)
        .spawn()
        .expect("agents up")
}

/// The supervisors' output so far, for a failure's message.
fn logs(d: &Path) -> String {
    ["first.out", "first.err", "restarted.out", "restarted.err"]
        .iter()
        .map(|f| {
            format!(
                "--- {f}\n{}",
                fs::read_to_string(d.join(f)).unwrap_or_default()
            )
        })
        .collect()
}

fn wait_for(path: &Path, within: Duration) {
    let deadline = Instant::now() + within;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "no {}\n{}",
            path.display(),
            path.parent().map(logs).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn alive(pid: u32) -> bool {
    rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid as i32).expect("pid"))
        .is_ok()
}

/// Kills a test's orphaned harness group however the test ends, so a
/// failed test leaves no process behind.
struct Orphan(u32);

impl Drop for Orphan {
    fn drop(&mut self) {
        if let Some(group) = rustix::process::Pid::from_raw(self.0 as i32) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

fn read_pid(path: &Path) -> u32 {
    fs::read_to_string(path)
        .expect("test fixture")
        .trim()
        .parse()
        .expect("test fixture")
}

/// Kills the supervisor's whole group, its group guard with it: the
/// harness, in a group of its own, runs on with no launcher.
fn crash(mut supervisor: std::process::Child) {
    let group = rustix::process::Pid::from_raw(supervisor.id() as i32).expect("pid");
    rustix::process::kill_process_group(group, rustix::process::Signal::KILL).expect("killed");
    let _ = supervisor.wait();
}

/// `writer`'s entry in `agents status --no-probe --json`, and the envelope.
fn status(root: &Path) -> (Value, Value) {
    let out = ok(root, "launcher", &["agents", "status", "--no-probe"]);
    let writer = out["data"]["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|a| a["name"] == "writer")
        .cloned()
        .expect("writer");
    (writer, out)
}

/// The `run.harness_orphaned` faults for writer, from `msg list`.
fn orphan_faults(root: &Path) -> Vec<Value> {
    let out = ok(
        root,
        "human:peer",
        &["msg", "list", "--kind", "fault", "--state", "any"],
    );
    out["data"]["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            let text = m.to_string();
            text.contains("run.harness_orphaned") && text.contains("writer")
        })
        .collect()
}

/// A harness that records its pid, then: on a turn whose `second` file
/// exists, replies at once; otherwise waits for `exit` (or, with `stubborn`,
/// ignores TERM and never ends by itself).
fn harness(d: &Path, stubborn: bool) -> PathBuf {
    let path = d.join("harness.sh");
    let wait = if stubborn {
        "trap '' TERM; while :; do sleep 0.05; done".to_string()
    } else {
        format!(
            "until [ -f '{d}/exit' ]; do sleep 0.05; done",
            d = d.display()
        )
    };
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = auth ]; then printf '%s\\n' '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\n\
             cat >/dev/null\n\
             if [ -f '{d}/second' ]; then echo $$ > '{d}/second.pid'; else echo $$ > '{d}/pid'; {wait}; fi\n\
             printf '%s\\n' '{{\"type\":\"result\",\"result\":\"NO_REPLY\"}}'\n",
            d = d.display(),
        ),
    )
    .expect("test fixture");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("test fixture");
    path
}

/// The orphan runs on: the restarted supervisor starts no turn, sends one
/// fault, `agents status` shows it orphaned with its pid and code, and once
/// the harness exits the next turn starts within a few seconds.
#[test]
fn a_restarted_supervisor_waits_for_its_agents_orphaned_harness() {
    let (scratch, root) = make_repo();
    let d = scratch.0.join("signals");
    fs::create_dir_all(&d).expect("test fixture");
    let harness = harness(&d, false);
    let first = up(&root, &harness, &[], &d, "first");
    wait_for(&d.join("pid"), Duration::from_secs(120));
    std::thread::sleep(Duration::from_millis(200));
    let pid = read_pid(&d.join("pid"));
    let _orphan = Orphan(pid);
    crash(first);
    std::thread::sleep(Duration::from_secs(3));
    assert!(alive(pid), "the orphaned harness still runs");
    ok(&root, "launcher", &["agents", "resume", "writer"]);
    fs::write(d.join("second"), "").expect("test fixture");
    ok(
        &root,
        "lead",
        &[
            "msg",
            "send",
            "--to",
            "writer",
            "--kind",
            "question",
            "--text",
            "Still there?",
        ],
    );
    let mut restarted = up(&root, &harness, &[], &d, "restarted");
    // It holds the turn: no harness starts while the orphan runs.
    let faults = {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let faults = orphan_faults(&root);
            if !faults.is_empty() {
                break faults;
            }
            assert!(
                Instant::now() < deadline,
                "no run.harness_orphaned fault ({:?})\n{}",
                restarted.try_wait(),
                logs(&d)
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        !d.join("second.pid").exists(),
        "a turn started beside the orphan"
    );
    assert_eq!(orphan_faults(&root).len(), 1, "{faults:?}");
    assert!(
        faults[0].to_string().contains(&format!("pid {pid}")),
        "{}",
        faults[0]
    );
    let (writer, envelope) = status(&root);
    let turns = writer["harness_turns"].as_array().expect("harness_turns");
    assert_eq!(turns.len(), 1, "{writer}");
    assert_eq!(turns[0]["state"], "orphaned", "{writer}");
    assert_eq!(turns[0]["pid"], pid, "{writer}");
    assert_eq!(turns[0]["code"], "run.harness_orphaned", "{writer}");
    assert!(
        envelope["diagnostics"]
            .as_array()
            .expect("test fixture")
            .iter()
            .any(|d| d["code"] == "run.harness_orphaned"),
        "{envelope}"
    );
    // The orphan ends: the held turn starts within the 2 s check.
    fs::write(d.join("exit"), "").expect("test fixture");
    let ended = Instant::now();
    wait_for(&d.join("second.pid"), Duration::from_secs(30));
    // The 2 s check, then the turn's start; loose for a loaded machine.
    assert!(
        ended.elapsed() < Duration::from_secs(15),
        "{:?}",
        ended.elapsed()
    );
    assert!(restarted.wait().expect("test fixture").success());
    let (writer, _) = status(&root);
    assert!(writer.get("harness_turns").is_none(), "{writer}");
    let err = fs::read_to_string(d.join("restarted.err")).expect("test fixture");
    assert!(err.contains("an earlier turn may still run"), "{err}");
}

/// An orphan that outlives its turn's deadline, ignoring TERM: the
/// restarted supervisor stops its verified group at the deadline (TERM,
/// the grace, then KILL) and starts the next turn.
#[test]
fn a_restarted_supervisor_stops_an_orphan_at_its_deadline() {
    let (scratch, root) = make_repo();
    let d = scratch.0.join("signals");
    fs::create_dir_all(&d).expect("test fixture");
    let harness = harness(&d, true);
    let started = Instant::now();
    let first = up(&root, &harness, &["--timeout", "12"], &d, "first");
    wait_for(&d.join("pid"), Duration::from_secs(120));
    std::thread::sleep(Duration::from_millis(200));
    let pid = read_pid(&d.join("pid"));
    let _orphan = Orphan(pid);
    crash(first);
    std::thread::sleep(Duration::from_secs(3));
    assert!(alive(pid), "the orphaned harness still runs");
    ok(&root, "launcher", &["agents", "resume", "writer"]);
    fs::write(d.join("second"), "").expect("test fixture");
    ok(
        &root,
        "lead",
        &[
            "msg",
            "send",
            "--to",
            "writer",
            "--kind",
            "question",
            "--text",
            "Still there?",
        ],
    );
    let mut restarted = up(&root, &harness, &[], &d, "restarted");
    wait_for(&d.join("second.pid"), Duration::from_secs(120));
    // Not before the deadline: the record's term is the first turn's start
    // plus 12 s, a little after `started`.
    assert!(
        started.elapsed() >= Duration::from_secs(12),
        "{:?}",
        started.elapsed()
    );
    assert!(!alive(pid), "the orphan's group was stopped");
    assert!(restarted.wait().expect("test fixture").success());
    assert_eq!(orphan_faults(&root).len(), 1);
}

/// Stopped while it waits for the orphan, the restarted supervisor refuses
/// the held turn, and its `--json` turn event carries the turn as data:
/// `facts.turns`, in the item shape `agents status` gives `harness_turns`.
#[test]
fn a_stopped_supervisors_refusal_carries_the_held_turn_as_facts() {
    let (scratch, root) = make_repo();
    let d = scratch.0.join("signals");
    fs::create_dir_all(&d).expect("test fixture");
    let harness = harness(&d, false);
    let first = up(&root, &harness, &[], &d, "first");
    wait_for(&d.join("pid"), Duration::from_secs(120));
    std::thread::sleep(Duration::from_millis(200));
    let pid = read_pid(&d.join("pid"));
    let _orphan = Orphan(pid);
    crash(first);
    std::thread::sleep(Duration::from_secs(3));
    assert!(alive(pid), "the orphaned harness still runs");
    ok(&root, "launcher", &["agents", "resume", "writer"]);
    ok(
        &root,
        "lead",
        &[
            "msg",
            "send",
            "--to",
            "writer",
            "--kind",
            "question",
            "--text",
            "Still there?",
        ],
    );
    let mut restarted = up(&root, &harness, &[], &d, "restarted");
    let deadline = Instant::now() + Duration::from_secs(60);
    while orphan_faults(&root).is_empty() {
        assert!(
            Instant::now() < deadline,
            "no run.harness_orphaned fault ({:?})\n{}",
            restarted.try_wait(),
            logs(&d)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let (writer, _) = status(&root);
    let listed = writer["harness_turns"][0].clone();
    assert_eq!(listed["pid"], pid, "{writer}");
    ok(&root, "launcher", &["agents", "stop", "writer", "--drain"]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while restarted.try_wait().expect("test fixture").is_none() {
        assert!(Instant::now() < deadline, "still waiting\n{}", logs(&d));
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(!d.join("second.pid").exists(), "a turn started");
    let out = fs::read_to_string(d.join("restarted.out")).expect("test fixture");
    let refusal = out
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .flat_map(|e| e["diagnostics"].as_array().cloned().unwrap_or_default())
        .find(|diag| diag["code"] == "run.harness_orphaned")
        .unwrap_or_else(|| panic!("no refusal\n{}", logs(&d)));
    let turns = refusal["facts"]["turns"].as_array().expect("facts.turns");
    assert_eq!(turns.len(), 1, "{refusal}");
    assert_eq!(turns[0], listed, "{refusal}");
    assert_eq!(turns[0]["pid"], pid, "{refusal}");
    assert_eq!(turns[0]["state"], "orphaned", "{refusal}");
}
