//! `mdkg agents` end to end: `up` wakes the configured agents (a fake
//! Claude) on their mail under their policies, the loop guard pauses a
//! thread, and a person's `run` or `agents resume` lets it run again.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

mod common;

struct Scratch(common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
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
        // `agents stop --now` gives an interrupted harness 1 s, not 60.
        .env("MDKG_STOP_NOW_GRACE_MS", "1000")
        // A long-running watch looks for a replaced binary, a moved store
        // or a changed definition every 2 s here (30 s by default).
        .env("MDKG_RELOAD_LOOK_MS", "2000")
        .env("MDKG_RUN_CLAUDE", fixture("fake-claude.sh"))
        // Never the real Keychain: no key there, as far as tests know.
        .env("MDKG_RUN_SECURITY", "/usr/bin/false")
        .env_remove("MDKG_RUN_MDKG")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../mdkg-run/tests/fixtures")
        .join(name)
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

/// A repository on `main` with the launcher's graph worktree, whose config
/// gets `agents`.
fn make_repo(agents: Value) -> (Scratch, PathBuf) {
    make_repo_in(agents, common::temp::dir("mdkg-cli-agents"))
}

/// [`make_repo`] under a short folder, where the doorbell's sockets fit
/// (a socket path has at most 103 bytes; macOS's temporary folder is long).
fn make_short_repo(agents: Value) -> (Scratch, PathBuf) {
    make_repo_in(agents, common::temp::short("mdkg-ev"))
}

fn make_repo_in(agents: Value, dir: common::temp::Root) -> (Scratch, PathBuf) {
    let dir = dir.canonical();
    let repo = dir.join("repo");
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    let (base, case) = (
        conformance.join("base"),
        conformance.join("cases/g01-valid-basic"),
    );
    fs::create_dir_all(&repo).expect("repo");
    // The first commit and the migration don't depend on where the fixture
    // lives, so they're built once for each agents config and copied.
    let agents_text = agents.to_string();
    let mut config_key = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&agents_text, &mut config_key);
    common::template::copy(
        &format!(
            "agents-repo-v2-{:016x}",
            std::hash::Hasher::finish(&config_key)
        ),
        &[&base, &case],
        |repo| {
            copy_tree(&base, repo);
            copy_tree(&case, repo);
            common::claimable_work_template(repo, "task");
            let active_task = repo.join(".mdkg/work/task-1-basic.md");
            let mut body = fs::read_to_string(&active_task).expect("task-1-basic");
            body.push_str(
                "\n# Requirements\n\n- R1: The task shall satisfy 0.7 validation rules.\n\n\
                 # Out of scope\n\n- Changes outside this agent fixture.\n\n\
                 # Done when\n\n- `mdkg validate` reports no errors.\n",
            );
            fs::write(&active_task, body).expect("write task-1-basic");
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
            cfg["agents"] = agents;
            fs::write(&config, cfg.to_string()).expect("w");
            common::test_git::init(repo, "main");
            sh(repo, &["add", "."]);
            sh(repo, &["commit", "-q", "-m", "init"]);
            // The conformance input is legacy; preserve its handles while
            // giving the managed checkout a committed 0.7 graph identity.
            let migration = ok(repo, "launcher", &["migrate", "--dry-run"]);
            let plan = migration["data"]["plan"].as_str().expect("migration plan");
            ok(repo, "launcher", &["migrate", "--apply", plan]);
        },
        &repo,
    );
    let graph = repo.join(".worktrees/graph");
    sh(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "mdkg-graph",
            graph.to_str().expect("utf-8"),
            "main",
        ],
    );
    // Register this legacy fixture checkout before managed graph writes.
    ok(&repo, "launcher", &["install"]);
    (Scratch(dir), repo)
}

fn graph(repo: &Path) -> PathBuf {
    repo.join(".worktrees/graph")
}

/// Config changes in a launcher fixture are deliberate committed setup.
fn commit_graph_config(graph: &Path) {
    sh(graph, &["add", ".mdkg/config.json"]);
    sh(graph, &["commit", "-qm", "configure fixture"]);
}

fn mdkg_out(root: &Path, actor: &str, args: &[&str]) -> (i32, String) {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .args(["--as", actor])
        .args(common::agent_turn_args(root, args))
        .arg("--json")
        .output()
        .expect("run mdkg");
    (
        out.status.code().unwrap_or(-1),
        if args.first() == Some(&"turn") {
            common::one_turn(&out.stdout).to_string()
        } else {
            String::from_utf8_lossy(&out.stdout).into_owned()
        },
    )
}

fn mdkg(root: &Path, actor: &str, args: &[&str]) -> (i32, Value) {
    let (code, out) = mdkg_out(root, actor, args);
    let envelope: Value = serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out}"));
    if args.first() != Some(&"turn") {
        common::conforms_envelope(&envelope);
    }
    (code, envelope)
}

fn ok(root: &Path, actor: &str, args: &[&str]) -> Value {
    let (code, out) = mdkg(root, actor, args);
    assert_eq!(code, 0, "{args:?}: {out}");
    out
}

/// `name`'s `last_exit` in `agents status --no-probe --json`, which a
/// supervisor leaves when it ends; null when none.
fn last_exit(root: &Path, name: &str) -> Value {
    let status = ok(root, "launcher", &["agents", "status", "--no-probe"]);
    status["data"]["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|a| a["name"] == name)
        .unwrap_or_else(|| panic!("{name} in {status}"))
        .get("last_exit")
        .cloned()
        .unwrap_or(Value::Null)
}

/// `agents up --once`: its exit code and one envelope per event.
fn up(repo: &Path, extra: &[&str]) -> (i32, Vec<Value>) {
    let mut args = vec!["agents", "up", "--once"];
    args.extend_from_slice(extra);
    let (code, out) = mdkg_out(&graph(repo), "launcher", &args);
    let events: Vec<Value> = out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("not JSON lines: {out}")))
        .collect();
    for e in &events {
        common::conforms_envelope(e);
    }
    (code, events)
}

fn send(repo: &Path, to: &str, text: &str, reply_to: Option<&str>) -> String {
    let mut args = vec![
        "msg", "send", "--to", to, "--kind", "handoff", "--text", text,
    ];
    if let Some(r) = reply_to {
        args.extend(["--reply-to", r]);
    }
    ok(repo, "peer", &args)["data"]["message"]["messageId"]
        .as_str()
        .expect("id")
        .to_string()
}

fn turns<'a>(events: &'a [Value], agent: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e["data"]["agent"] == agent && e["data"]["event"] == "turn")
        .collect()
}

fn git_text(root: &Path, args: &[&str]) -> String {
    let out = isolated(Command::new("git").arg("-C").arg(root).args(args))
        .output()
        .expect("git runs");
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout)
        .expect("Git output is UTF-8")
        .trim()
        .to_string()
}

fn assert_clean(root: &Path) {
    assert_eq!(git_text(root, &["status", "--porcelain"]), "");
}

fn assert_definition_commit(root: &Path, out: &Value, action: &str) {
    assert_clean(root);
    let commit = git_text(root, &["rev-parse", "HEAD"]);
    assert_eq!(out["data"]["commit"], commit);
    assert_eq!(
        out["data"]["changesets"]
            .as_array()
            .expect("changesets")
            .len(),
        1
    );
    assert_eq!(
        git_text(root, &["log", "-1", "--format=%s"]),
        format!("{action} agent writer")
    );
    assert_eq!(
        git_text(
            root,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]
        ),
        ".mdkg/agents/writer.json"
    );
    let status = ok(root, "launcher", &["status"]);
    assert!(
        status["data"]["leases"]
            .as_array()
            .expect("leases")
            .iter()
            .all(|l| l["scope"] != ".mdkg/agents/writer.json")
    );
}

#[test]
fn definition_edits_twice_then_graph_write_keep_checkout_clean() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    // A tracked starting definition reproduces the D12 freeze after edit.
    fs::create_dir_all(root.join(".mdkg/agents")).unwrap();
    fs::write(
        root.join(".mdkg/agents/writer.json"),
        json!({"schema":"mdkg.agent.v1", "harness":"claude", "role":"worker"}).to_string(),
    )
    .unwrap();
    sh(&root, &["add", ".mdkg/agents/writer.json"]);
    sh(&root, &["commit", "-qm", "seed definition"]);
    for instructions in ["First edit", "Second edit"] {
        let out = ok(
            &root,
            "launcher",
            &["agents", "edit", "writer", "--instructions", instructions],
        );
        assert_definition_commit(&root, &out, "Edit");
    }
    ok(&root, "launcher", &["done", "task-2"]);
    assert_clean(&root);
}

#[test]
fn definition_concurrent_same_actor_edits_preserve_both_changes() {
    use std::time::{Duration, Instant};

    struct Running(std::process::Child);
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.kill().ok();
            self.0.wait().ok();
        }
    }

    let (dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let added = ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
    );
    assert_definition_commit(&root, &added, "Add");
    let seed = added["data"]["commit"].as_str().expect("seed commit");
    let path = ".mdkg/agents/writer.json";
    let original = fs::read(root.join(path)).expect("seed definition");
    // Both commands have the same actor and initially share its exact lease.
    // The graph guard must serialize them even though lease reuse is allowed.
    ok(&root, "launcher", &["claim", path]);
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(repo.join(".git/mdkg/graph-worktree.lock"))
        .expect("graph lock");
    #[expect(
        clippy::disallowed_methods,
        reason = "simulates a graph worktree writer"
    )]
    lock.lock().expect("hold graph lock");
    let mut writers = Vec::new();
    for (field, value) in [
        ("--instructions", "Keep both edits."),
        ("--model", "sample"),
    ] {
        let stdout = dir.0.join(format!("{field}.out"));
        let stderr = dir.0.join(format!("{field}.err"));
        let child = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args([
                "--as", "launcher", "agents", "edit", "writer", field, value, "--json",
            ])
            .stdout(fs::File::create(&stdout).expect("stdout"))
            .stderr(fs::File::create(&stderr).expect("stderr"))
            .spawn()
            .expect("definition writer");
        writers.push((Running(child), stdout, stderr));
    }
    // Gate both processes on a clean checkout, not on a timing-sensitive dirty
    // file. Neither may read/modify/commit while another graph user owns it.
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        for (writer, stdout, stderr) in &mut writers {
            assert!(
                writer.0.try_wait().expect("writer status").is_none(),
                "writer escaped graph lock: stdout={:?}, stderr={:?}",
                fs::read_to_string(stdout),
                fs::read_to_string(stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read(root.join(path)).expect("waiting definition"),
        original
    );
    assert_eq!(git_text(&root, &["rev-parse", "HEAD"]), seed);
    assert_clean(&root);
    drop(lock);

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut commits = Vec::new();
    let mut changesets = Vec::new();
    for (writer, stdout, stderr) in &mut writers {
        let status = loop {
            if let Some(status) = writer.0.try_wait().expect("writer status") {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "definition writer did not finish"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let out = fs::read_to_string(stdout).expect("writer stdout");
        assert!(
            status.success(),
            "writer failed: {status}, stdout={out}, stderr={:?}",
            fs::read_to_string(stderr)
        );
        let receipt: Value = serde_json::from_str(&out).expect("writer receipt");
        common::conforms_envelope(&receipt);
        assert_eq!(receipt["ok"], true);
        let recorded = receipt["data"]["changesets"]
            .as_array()
            .expect("changesets");
        assert_eq!(recorded.len(), 1);
        changesets.push(recorded[0].clone());
        let commit = receipt["data"]["commit"].as_str().expect("commit");
        assert_eq!(
            git_text(&root, &["log", "-1", "--format=%s", commit]),
            "Edit agent writer"
        );
        assert_eq!(
            git_text(
                &root,
                &["diff-tree", "--no-commit-id", "--name-only", "-r", commit]
            ),
            path
        );
        commits.push(commit.to_string());
    }
    assert_ne!(changesets[0], changesets[1]);
    commits.sort();
    assert_ne!(commits[0], commits[1]);
    let range = format!("{seed}..HEAD");
    let mut history: Vec<String> = git_text(&root, &["rev-list", &range])
        .lines()
        .map(str::to_string)
        .collect();
    history.sort();
    assert_eq!(
        commits, history,
        "both receipts must be successive graph commits"
    );
    let definition: Value = serde_json::from_slice(&fs::read(root.join(path)).expect("definition"))
        .expect("definition JSON");
    assert_eq!(definition["instructions"], "Keep both edits.");
    assert_eq!(definition["model"], "sample");
    assert_clean(&root);
    let status = ok(&root, "launcher", &["status"]);
    assert!(
        status["data"]["leases"]
            .as_array()
            .expect("leases")
            .iter()
            .all(|l| l["scope"] != path)
    );
    ok(&root, "launcher", &["done", "task-2"]);
    assert_clean(&root);
}

#[test]
fn wake_kinds_one_supervisor_runs_only_agents_with_eligible_mail() {
    let (_dir, repo) = make_repo(json!({
        "quiet": {"harness":"claude", "role":"reviewer", "wake_kinds":["question"]},
        "ready": {"harness":"claude", "role":"reviewer", "wake_kinds":["question"]},
        "disabled": {"harness":"claude", "role":"reviewer", "wake_kinds":[]}
    }));
    let root = graph(&repo);
    for name in ["quiet", "ready", "disabled"] {
        ok(
            &root,
            "sender",
            &[
                "msg", "send", "--to", name, "--kind", "note", "--text", "Deferred",
            ],
        );
    }
    for name in ["ready", "disabled"] {
        ok(
            &root,
            "sender",
            &[
                "msg",
                "send",
                "--to",
                name,
                "--kind",
                "question",
                "--text",
                "Answer this",
            ],
        );
    }
    // One supervisor process, one temporary repository, no timing/poll loop.
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "quiet").len(), 0, "{events:?}");
    assert_eq!(turns(&events, "disabled").len(), 0, "{events:?}");
    let ready = turns(&events, "ready");
    assert_eq!(ready.len(), 1, "{events:?}");
    assert_eq!(
        ready[0]["data"]["turn"]["shown"].as_array().unwrap().len(),
        1,
        "batch delivery selects the question's conversation"
    );
    for (name, expected) in [("quiet", 1), ("disabled", 2), ("ready", 1)] {
        let inbox = ok(&root, name, &["msg", "inbox", "--no-mark"]);
        assert_eq!(
            inbox["data"]["messages"].as_array().unwrap().len(),
            expected
        );
    }
}

#[test]
fn definition_wake_kinds_can_be_added_edited_disabled_and_unset() {
    for harness in ["claude", "codex", "opencode"] {
        let (_dir, repo) = make_repo(json!({}));
        let root = graph(&repo);
        let added = ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                "writer",
                "--harness",
                harness,
                "--role",
                "worker",
                "--wake-kinds",
                "question,decision",
                "--wake-kinds",
                "handoff",
            ],
        );
        assert_definition_commit(&root, &added, "Add");
        assert_eq!(
            added["data"]["definition"]["wake_kinds"],
            json!(["question", "decision", "handoff"])
        );
        let preserved = ok(
            &root,
            "launcher",
            &["agents", "edit", "writer", "--instructions", "Use leases."],
        );
        assert_eq!(
            preserved["data"]["definition"]["wake_kinds"],
            added["data"]["definition"]["wake_kinds"]
        );
        let path = root.join(".mdkg/agents/writer.json");
        let original = fs::read(&path).unwrap();
        let head = git_text(&root, &["rev-parse", "HEAD"]);
        for invalid in ["unknown", "question,unknown", ""] {
            let (code, _) = mdkg(
                &root,
                "launcher",
                &["agents", "edit", "writer", "--wake-kinds", invalid],
            );
            assert_ne!(code, 0);
            assert_eq!(fs::read(&path).unwrap(), original);
            assert_eq!(git_text(&root, &["rev-parse", "HEAD"]), head);
        }
        let disabled = ok(
            &root,
            "launcher",
            &["agents", "edit", "writer", "--wake-kinds"],
        );
        assert_eq!(disabled["data"]["definition"]["wake_kinds"], json!([]));
        let defaults = ok(
            &root,
            "launcher",
            &["agents", "edit", "writer", "--unset", "wake_kinds"],
        );
        assert!(defaults["data"]["definition"].get("wake_kinds").is_none());
        assert_clean(&root);
    }
}

#[test]
fn definition_commands_preserve_fields_validate_before_writing_and_remove_only_the_file() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let added = ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
            "--model",
            "sample",
            "--instructions",
            "Use leases.",
        ],
    );
    let path = root.join(".mdkg/agents/writer.json");
    assert_definition_commit(&root, &added, "Add");
    assert_eq!(added["data"]["path"], path.to_string_lossy().as_ref());
    let original = fs::read(&path).expect("definition");
    let definition: Value = serde_json::from_slice(&original).expect("json");
    assert_eq!(definition["schema"], "mdkg.agent.v1");
    assert_eq!(definition["reports_to"], "orchestrator");
    let (code, _) = mdkg(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "codex",
            "--role",
            "worker",
        ],
    );
    assert_ne!(code, 0);
    assert_eq!(fs::read(&path).unwrap(), original);
    for extra in [
        vec!["--effort", "impossible"],
        vec!["--policy", "[]"],
        vec!["--policy", "{\"unknown\":true}"],
        vec!["--cwd", "elsewhere", "--worktree"],
    ] {
        let mut args = vec!["agents", "edit", "writer"];
        args.extend(extra);
        let (code, _) = mdkg(&root, "launcher", &args);
        assert_ne!(code, 0, "{args:?}");
        assert_eq!(fs::read(&path).unwrap(), original, "{args:?}");
    }
    let edited = ok(
        &root,
        "launcher",
        &[
            "agents",
            "edit",
            "writer",
            "--unset",
            "model",
            "--policy",
            "{\"timeout\":90}",
            "--reports-to",
            "coordinator",
        ],
    );
    let result = &edited["data"]["definition"];
    assert_definition_commit(&root, &edited, "Edit");
    assert!(result.get("model").is_none());
    assert_eq!(result["instructions"], "Use leases.");
    assert_eq!(result["policy"]["timeout"], 90);
    assert_eq!(result["reports_to"], "coordinator");
    let local = repo.join(".git/mdkg/run/writer.json");
    fs::create_dir_all(local.parent().unwrap()).unwrap();
    fs::write(&local, "machine-local state").unwrap();
    let removed = ok(&root, "launcher", &["agents", "rm", "writer"]);
    assert_definition_commit(&root, &removed, "Remove");
    assert!(!path.exists());
    assert_eq!(fs::read_to_string(local).unwrap(), "machine-local state");
    for name in ["defaults", "../escape", "run:writer"] {
        let (code, _) = mdkg(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                name,
                "--harness",
                "claude",
                "--role",
                "worker",
            ],
        );
        assert_ne!(code, 0, "{name}");
    }
}

#[test]
fn definition_files_drive_headless_selection_and_override_inline_entries() {
    let (_dir, repo) = make_repo(json!({
        "defaults": {"timeout": 60},
        "writer": {"harness": "codex", "role": "reviewer", "model": "legacy-model"}
    }));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
            "--model",
            "file-model",
            "--instructions",
            "Read the file definition.",
            "--policy",
            "{\"loop_guard\":false}",
        ],
    );
    let status = ok(&root, "launcher", &["agents", "status"]);
    let writer = &status["data"]["agents"][0];
    assert_eq!(writer["configured"], true);
    assert_eq!(writer["policy"]["timeout"], 60);
    assert!(writer["policy"]["loop_guard"].is_null());
    send(&repo, "writer", "Run a file-defined turn.", None);
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "writer").len(), 1, "{events:?}");
    let state: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/mdkg/run/writer.json")).unwrap()).unwrap();
    assert_eq!(state["spec"]["harness"], "claude");
    assert_eq!(state["spec"]["role"], "worker");
    assert_eq!(state["spec"]["model"], "file-model");
    assert!(
        fs::read_to_string(repo.join(".worktrees/writer/claude.prompt"))
            .unwrap()
            .contains("Read the file definition.")
    );
    let (code, out) = mdkg(&root, "launcher", &["agents", "rm", "writer"]);
    assert_ne!(code, 0, "{out}");
    assert!(root.join(".mdkg/agents/writer.json").is_file());
}

#[test]
fn legacy_definitions_warn_and_can_be_copied_to_files_with_edit() {
    let (_dir, repo) =
        make_repo(json!({"old": {"harness":"claude", "role":"reviewer", "model":"keep"}}));
    let root = graph(&repo);
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&root)
        .args(["agents", "status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("inline agents"));
    let edited = ok(&root, "launcher", &["agents", "edit", "old"]);
    assert_eq!(edited["data"]["definition"]["model"], "keep");
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&root)
        .args(["agents", "status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("inline agents"));
}

#[test]
fn a_complete_file_can_repair_an_invalid_definition_and_flags_override_it() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let dir = root.join(".mdkg/agents");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("writer.json"), "broken JSON").unwrap();
    let source = repo.join("source.json");
    fs::write(
        &source,
        json!({"schema":"mdkg.agent.v1", "harness":"codex", "role":"worker", "model":"original"})
            .to_string(),
    )
    .unwrap();
    let result = ok(
        &root,
        "launcher",
        &[
            "agents",
            "edit",
            "writer",
            "--file",
            source.to_str().unwrap(),
            "--model",
            "replacement",
        ],
    );
    assert_eq!(result["data"]["definition"]["harness"], "codex");
    assert_eq!(result["data"]["definition"]["model"], "replacement");
    assert_eq!(result["data"]["definition"]["reports_to"], "orchestrator");
    fs::write(dir.join("writer.json"), "broken again").unwrap();
    // Intentional fixture damage is committed: the freeze must still reject
    // a dirty graph checkout, even when the command would remove the file.
    sh(&root, &["add", ".mdkg/agents/writer.json"]);
    sh(&root, &["commit", "-qm", "seed invalid definition"]);
    ok(&root, "launcher", &["agents", "rm", "writer"]);
    assert!(!dir.join("writer.json").exists());
}

#[test]
fn definition_writes_respect_leases_and_roll_back_failed_commits() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let target = ".mdkg/agents/writer.json";
    let path = root.join(target);
    let add = [
        "agents",
        "add",
        "writer",
        "--harness",
        "claude",
        "--role",
        "worker",
    ];
    // The path exists in the other writer's checkout, before publication.
    fs::create_dir_all(repo.join(".mdkg/agents")).unwrap();
    fs::write(repo.join(target), "other writer's definition").unwrap();
    ok(&repo, "other", &["claim", target]);
    assert_eq!(mdkg(&root, "launcher", &add).0, 5);
    assert!(!path.exists());
    ok(&root, "other", &["release", target]);
    fs::remove_file(repo.join(target)).unwrap();

    let failed = |args: &[&str]| {
        for injected in [false, true] {
            let before = fs::read(&path).ok();
            let head = git_text(&root, &["rev-parse", "HEAD"]);
            let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
            isolated(&mut command)
                .current_dir(&root)
                .args(["--as", "launcher"])
                .args(args)
                .arg("--json");
            if injected {
                command.env("MDKG_FAIL_AFTER", "definition-written");
            } else {
                command
                    .env("GIT_AUTHOR_NAME", "")
                    .env("GIT_COMMITTER_NAME", "");
            }
            let out = command.output().unwrap();
            assert!(!out.status.success(), "{out:?}");
            assert_eq!(fs::read(&path).ok(), before);
            assert_eq!(git_text(&root, &["rev-parse", "HEAD"]), head);
            assert_clean(&root);
            let status = ok(&root, "launcher", &["status"]);
            assert!(
                status["data"]["leases"].as_array().unwrap().is_empty(),
                "{status}"
            );
        }
    };
    failed(&add);
    ok(&root, "launcher", &add);
    let edit = [
        "agents",
        "edit",
        "writer",
        "--instructions",
        "New instructions",
    ];
    let remove = ["agents", "rm", "writer"];
    ok(&root, "other", &["claim", target]);
    let before = fs::read(&path).unwrap();
    for args in [&edit[..], &remove[..]] {
        assert_eq!(mdkg(&root, "launcher", args).0, 5);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_clean(&root);
    }
    ok(&root, "other", &["release", target]);
    failed(&edit);
    failed(&remove);
    // A failed validation must not release a lease the caller already held.
    ok(&root, "launcher", &["claim", target]);
    assert_ne!(
        mdkg(
            &root,
            "launcher",
            &["agents", "edit", "writer", "--effort", "impossible"]
        )
        .0,
        0
    );
    assert_eq!(
        ok(&root, "launcher", &["holds", target])["data"]["holds"],
        true
    );
    let out = ok(&root, "launcher", &edit);
    assert_definition_commit(&root, &out, "Edit");
}

#[test]
fn definition_process_crash_after_add_recovers_with_edit() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let head = git_text(&root, &["rev-parse", "HEAD"]);
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&root)
        .args([
            "--as",
            "launcher",
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
        ])
        .env("MDKG_CRASH_AFTER", "definition-written")
        .output()
        .unwrap();
    // The subprocess exits without unwinding: neither rollback nor lease
    // cleanup runs, just as when the writer dies at this boundary.
    assert_eq!(out.status.code(), Some(86), "{out:?}");
    let path = root.join(".mdkg/agents/writer.json");
    assert!(path.is_file());
    assert_eq!(git_text(&root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_text(&root, &["ls-files", "--", ".mdkg/agents/writer.json"]),
        ""
    );
    let status = ok(&root, "launcher", &["status"]);
    assert!(
        status["data"]["leases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["scope"] == ".mdkg/agents/writer.json" && l["owner"] == "launcher")
    );
    let (code, retry) = mdkg(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
    );
    assert_ne!(code, 0);
    assert!(
        retry["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("use agents edit")
    );
    let edited = ok(&root, "launcher", &["agents", "edit", "writer"]);
    assert_definition_commit(&root, &edited, "Edit");
    ok(&root, "launcher", &["done", "task-2"]);
    assert_clean(&root);
}

#[test]
fn definition_process_crash_edit_and_rm_are_put_back_by_the_next_graph_write() {
    for args in [
        vec!["agents", "edit", "writer", "--instructions", "Crash edit"],
        vec!["agents", "rm", "writer"],
    ] {
        let (_dir, repo) = make_repo(json!({}));
        let root = graph(&repo);
        let target = ".mdkg/agents/writer.json";
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                "writer",
                "--harness",
                "claude",
                "--role",
                "worker",
            ],
        );
        let before = fs::read(root.join(target)).unwrap();
        let head = git_text(&root, &["rev-parse", "HEAD"]);
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(&root)
            .args(["--as", "launcher"])
            .args(&args)
            .env("MDKG_CRASH_AFTER", "definition-written")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(86), "{args:?}: {out:?}");
        assert_eq!(git_text(&root, &["rev-parse", "HEAD"]), head);
        assert_ne!(fs::read(root.join(target)).ok(), Some(before.clone()));
        // The crash left a journal: the next graph write puts the
        // definition back under the graph writer's lock and goes on.
        let (code, repaired) = mdkg(&root, "launcher", &["done", "task-2"]);
        assert_eq!(code, 0, "{args:?}: {repaired}");
        assert_eq!(fs::read(root.join(target)).unwrap(), before);
        assert_clean(&root);
        // Neither the crash nor the freeze silently releases the lease.
        let status = ok(&root, "launcher", &["status"]);
        assert!(
            status["data"]["leases"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["scope"] == target && l["owner"] == "launcher")
        );
        // The child has exited; the operator can release its exact lease
        // immediately rather than waiting for its two-hour deadline.
        ok(&root, "launcher", &["release", target]);
        let edited = ok(
            &root,
            "replacement",
            &["agents", "edit", "writer", "--instructions", "After repair"],
        );
        assert_definition_commit(&root, &edited, "Edit");
        assert_clean(&root);
    }
}

#[test]
fn definition_noops_and_untracked_removal_preserve_head() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let added = ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
    );
    let edited = ok(&root, "launcher", &["agents", "edit", "writer"]);
    assert_eq!(added["data"]["commit"], edited["data"]["commit"]);
    assert_clean(&root);
    fs::write(
        root.join(".mdkg/agents/temporary.json"),
        "invalid hand-created definition",
    )
    .unwrap();
    let removed = ok(&root, "launcher", &["agents", "rm", "temporary"]);
    assert_eq!(removed["data"]["commit"], added["data"]["commit"]);
    assert_eq!(removed["data"]["changesets"], json!([]));
    assert_clean(&root);
}

#[test]
fn definition_text_receipts_and_commits_preserve_unrelated_staging() {
    let (_dir, repo) = make_repo(json!({}));
    fs::write(repo.join("unrelated.txt"), "keep staged").unwrap();
    sh(&repo, &["add", "unrelated.txt"]);
    for args in [
        vec![
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
        vec!["agents", "edit", "writer", "--instructions", "Changed"],
        vec!["agents", "rm", "writer"],
    ] {
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(&repo)
            .args(["--as", "launcher"])
            .args(&args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        let head = git_text(&repo, &["rev-parse", "HEAD"]);
        assert!(String::from_utf8_lossy(&out.stdout).contains(&head));
        assert_eq!(
            git_text(&repo, &["diff", "--cached", "--name-only"]),
            "unrelated.txt"
        );
        assert_eq!(
            git_text(
                &repo,
                &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]
            ),
            ".mdkg/agents/writer.json"
        );
    }
}

#[test]
fn extends_is_preserved_and_refused_at_launch_without_remote_access() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let added = ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "future",
            "--extends",
            "https://example.invalid/agent.json",
        ],
    );
    assert_eq!(
        added["data"]["definition"]["extends"],
        "https://example.invalid/agent.json"
    );
    let (code, events) = up(&repo, &["future"]);
    assert_ne!(code, 0);
    assert!(
        events[0]["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("extends is reserved"),
        "{events:?}"
    );
    assert!(!repo.join(".git/mdkg/run/future.json").exists());
    assert!(!repo.join(".worktrees/future").exists());
}

#[test]
fn definitions_reject_unknown_fields_wrong_schema_large_files_and_links() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let dir = root.join(".mdkg/agents");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("bad.json");
    // Definitions are read only from committed authority, so each bad one
    // is committed setup.
    let commit = || {
        sh(&root, &["add", ".mdkg/agents/bad.json"]);
        sh(&root, &["commit", "-qm", "fixture definition"]);
    };
    for definition in [
        json!({"schema":"other", "harness":"claude", "role":"worker"}),
        json!({"schema":"mdkg.agent.v1", "harness":"claude", "role":"worker", "typo":true}),
        json!({"schema":"mdkg.agent.v1", "harness":"claude"}),
    ] {
        fs::write(&path, definition.to_string()).unwrap();
        commit();
        let (code, _) = mdkg(&root, "launcher", &["agents", "status"]);
        assert_ne!(code, 0, "{definition}");
    }
    fs::write(&path, " ".repeat((1 << 20) + 1)).unwrap();
    commit();
    let (code, _) = mdkg(&root, "launcher", &["agents", "status"]);
    assert_ne!(code, 0);
    fs::remove_file(&path).unwrap();
    let outside = repo.join("outside.json");
    fs::write(
        &outside,
        json!({"schema":"mdkg.agent.v1", "harness":"claude", "role":"worker"}).to_string(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    commit();
    let (code, _) = mdkg(&root, "launcher", &["agents", "status"]);
    assert_ne!(code, 0);
    sh(&root, &["rm", "-q", ".mdkg/agents/bad.json"]);
    sh(&root, &["commit", "-qm", "remove fixture definition"]);
    if dir.exists() {
        fs::remove_dir(&dir).unwrap();
    }
    let outside_dir = repo.join("outside-agents");
    fs::create_dir(&outside_dir).unwrap();
    std::os::unix::fs::symlink(&outside_dir, &dir).unwrap();
    let (code, _) = mdkg(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
    );
    assert_ne!(code, 0);
    assert_eq!(fs::read_dir(outside_dir).unwrap().count(), 0);
}

#[test]
fn run_is_removed_and_definition_fields_belong_to_management_commands() {
    let (_dir, repo) = make_repo(json!({}));
    for args in [
        &["run", "writer", "--json"][..],
        &["agents", "up", "writer", "--harness", "claude", "--json"],
    ] {
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(graph(&repo))
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
    }
    assert!(!repo.join(".git/mdkg/run/writer.json").exists());
}

#[test]
fn codex_ultra_definition_reaches_a_fake_turn_and_other_harnesses_refuse_it() {
    let (dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let home = dir.0.join("isolated-home");
    fs::create_dir(&home).unwrap();
    let run = |actor: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mdkg"))
            .current_dir(&root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").expect("runner PATH"))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("MDKG_RUN_CODEX", fixture("fake-codex.sh"))
            .env("MDKG_RUN_SECURITY", "/usr/bin/false")
            .args(["--as", actor])
            .args(args)
            .arg("--json")
            .output()
            .expect("fixture command")
    };
    let created = run(
        "launcher",
        &[
            "agents",
            "add",
            "astra",
            "--harness",
            "codex",
            "--role",
            "worker",
            "--model",
            "gpt-6-astra",
            "--effort",
            "ultra",
        ],
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stdout)
    );
    let definition = root.join(".mdkg/agents/astra.json");
    let bytes = fs::read(&definition).unwrap();
    // agents add commits the definition itself.
    for harness in ["claude", "opencode"] {
        let refused = run(
            "launcher",
            &["agents", "edit", "astra", "--harness", harness],
        );
        assert!(!refused.status.success(), "{harness}");
        let result: Value = serde_json::from_slice(&refused.stdout).unwrap();
        assert!(
            result["diagnostics"].as_array().unwrap().iter().any(|d| {
                d["code"] == "usage.invalid_arguments"
                    && d["message"].as_str().is_some_and(|s| s.contains("effort"))
            }),
            "{result}"
        );
        assert_eq!(fs::read(&definition).unwrap(), bytes, "{harness}");
    }
    let sent = run(
        "sender",
        &[
            "msg",
            "send",
            "--to",
            "astra",
            "--kind",
            "note",
            "--text",
            "Fixture turn",
        ],
    );
    assert!(
        sent.status.success(),
        "{}",
        String::from_utf8_lossy(&sent.stdout)
    );
    let turn = run("launcher", &["agents", "up", "astra", "--once"]);
    let output = String::from_utf8_lossy(&turn.stdout);
    assert!(
        turn.status.success(),
        "{output}\n{}",
        String::from_utf8_lossy(&turn.stderr)
    );
    let events: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|e| e["data"]["turn"]["outcome"] == "replied"),
        "{output}"
    );
    let args = fs::read_to_string(repo.join(".worktrees/astra/codex.args")).unwrap();
    let args: Vec<_> = args.lines().collect();
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-c", "model_reasoning_effort=\"ultra\""])
    );
    assert!(args.windows(2).any(|pair| pair == ["-m", "gpt-6-astra"]));
    let saved: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/mdkg/run/astra.json")).unwrap()).unwrap();
    assert_eq!(saved["spec"]["effort"], "ultra");
    assert_eq!(saved["turns"], 1);
    assert_eq!(last_exit(&root, "astra")["reason"], "once");

    // Legacy inline entries still reach the harness-aware state validator
    // before either a saved spec or a worker checkout can be created.
    let config_path = root.join(".mdkg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    for harness in ["codex", "claude", "opencode"] {
        config["agents"][format!("inline-{harness}")] = json!({
            "harness": harness, "role": "worker", "effort": "ultra"
        });
    }
    fs::write(&config_path, config.to_string()).unwrap();
    commit_graph_config(&root);
    for harness in ["codex", "claude", "opencode"] {
        let name = format!("inline-{harness}");
        let result = run("launcher", &["agents", "up", &name, "--once", "--dry-run"]);
        assert_eq!(
            result.status.success(),
            harness == "codex",
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(!repo.join(format!(".git/mdkg/run/{name}.json")).exists());
        assert!(!repo.join(format!(".worktrees/{name}")).exists());
    }

    // Without a definition or harness/effort overrides, a resumed agent must
    // still reject invalid machine-local state before preparing a turn.
    fs::remove_file(&definition).unwrap();
    sh(&root, &["add", ".mdkg/agents/astra.json"]);
    sh(&root, &["commit", "-qm", "remove fixture definition"]);
    let state_path = repo.join(".git/mdkg/run/astra.json");
    let mut saved = saved;
    saved["spec"]["harness"] = json!("claude");
    let invalid_bytes = saved.to_string();
    fs::write(&state_path, &invalid_bytes).unwrap();
    let resumed = run(
        "launcher",
        &["agents", "up", "astra", "--once", "--dry-run"],
    );
    let result: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert!(!resumed.status.success(), "{result}");
    assert!(
        result["diagnostics"].as_array().unwrap().iter().any(|d| {
            d["code"] == "usage.invalid_arguments"
                && d["message"].as_str().is_some_and(|s| s.contains("effort"))
        }),
        "{result}"
    );
    assert_eq!(fs::read_to_string(state_path).unwrap(), invalid_bytes);
    assert!(!repo.join(".worktrees/astra/claude.args").exists());

    // Follow the actual OpenCode recovery hint through the public CLI. The
    // earlier hint mistakenly named a --harness flag on `agents up`.
    let state_path = repo.join(".git/mdkg/run/astra.json");
    saved["spec"]["harness"] = json!("opencode");
    saved["spec"]["effort"] = json!("low");
    fs::write(&state_path, saved.to_string()).unwrap();
    let refused = run(
        "launcher",
        &["agents", "up", "astra", "--once", "--dry-run"],
    );
    assert!(!refused.status.success());
    let result: Value = serde_json::from_slice(&refused.stdout).unwrap();
    let hint = result["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|d| d["hint"].as_str())
        .expect("recovery hint");
    let command = hint
        .split('`')
        .nth(1)
        .expect("hint command")
        .replace("<name>", "astra")
        .replace("<role>", "worker");
    let args = command.split_whitespace().skip(1).collect::<Vec<_>>();
    let recovered = run("launcher", &args);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stdout)
    );
    let definition_value: Value = serde_json::from_slice(&fs::read(&definition).unwrap()).unwrap();
    assert_eq!(definition_value["harness"], "opencode");
    assert!(definition_value.get("effort").is_none());
    // The hinted agents add commits the recovered definition itself.
    let resumed = run(
        "launcher",
        &["agents", "up", "astra", "--once", "--dry-run"],
    );
    assert!(
        resumed.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr)
    );
}

#[test]
fn definitions_apply_edits_and_unsets_when_a_manual_pass_reloads_saved_state() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
            "--model",
            "old",
            "--effort",
            "high",
            "--policy",
            "{\"trigger\":\"manual\"}",
        ],
    );
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(events[0]["data"]["turn"]["outcome"], "idle");
    send(&repo, "writer", "A manual turn.", None);
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(events[0]["data"]["turn"]["outcome"], "replied");
    ok(
        &root,
        "launcher",
        &[
            "agents", "edit", "writer", "--unset", "model", "--unset", "effort",
        ],
    );
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    let saved: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/mdkg/run/writer.json")).unwrap()).unwrap();
    assert!(saved["spec"].get("model").is_none());
    assert!(saved["spec"].get("effort").is_none());
    assert_eq!(saved["turns"], 1);
}

#[test]
fn auto_mode_and_native_overrides_are_preserved_and_other_presets_are_refused() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let added = ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "codex",
            "--role",
            "worker",
            "--sandbox",
            "workspace-write",
            "--approvals",
            "on-request",
        ],
    );
    assert_eq!(added["data"]["definition"]["mode"], "auto");
    assert_eq!(added["data"]["definition"]["sandbox"], "workspace-write");
    assert_eq!(added["data"]["definition"]["approvals"], "on-request");
    let (code, error) = mdkg(
        &root,
        "launcher",
        &["agents", "edit", "writer", "--mode", "other"],
    );
    assert_eq!(code, 1, "{error}");
    assert!(error.to_string().contains("mode must be auto"));
    let edited = ok(
        &root,
        "launcher",
        &[
            "agents",
            "edit",
            "writer",
            "--unset",
            "sandbox",
            "--unset",
            "approvals",
        ],
    );
    assert!(edited["data"]["definition"].get("sandbox").is_none());
    assert!(edited["data"]["definition"].get("approvals").is_none());
}

#[test]
fn native_codex_overrides_reach_saved_state_and_removed_fields_clear() {
    for (field, value) in [("sandbox", "read-only"), ("approvals", "never")] {
        let (_dir, repo) = make_repo(json!({}));
        let root = graph(&repo);
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                "writer",
                "--harness",
                "codex",
                "--role",
                "worker",
                &format!("--{field}"),
                value,
            ],
        );
        let (code, events) = up(&repo, &["writer"]);
        assert_eq!(code, 0, "{events:?}");
        assert_eq!(events[0]["data"]["turn"]["outcome"], "idle");
        let dir = mdkg_session::state::run_dir(&root).expect("run dir");
        let read = || {
            serde_json::from_slice::<Value>(&fs::read(dir.join("writer.json")).unwrap()).unwrap()
        };
        let saved = read();
        assert_eq!(saved["spec"][field], value);
        assert_eq!(saved["spec"]["mode"], "auto");
        assert_eq!(saved["spec"]["reports_to"], "orchestrator");
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "edit",
                "writer",
                "--unset",
                field,
                "--reports-to",
                "lead",
            ],
        );
        assert_eq!(up(&repo, &["writer"]).0, 0);
        let saved = read();
        assert!(saved["spec"].get(field).is_none());
        assert_eq!(saved["spec"]["reports_to"], "lead");
    }
}

#[test]
fn unsupported_native_overrides_are_refused_before_writing_a_definition() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    for (n, (harness, role, field, value)) in [
        ("codex", "reviewer", "sandbox", "read-only"),
        ("codex", "reviewer", "approvals", "never"),
        ("claude", "reviewer", "approvals", "manual"),
        ("opencode", "reviewer", "sandbox", "read-only"),
        ("claude", "worker", "sandbox", "read-only"),
        ("opencode", "worker", "sandbox", "read-only"),
        ("opencode", "worker", "approvals", "allow"),
    ]
    .iter()
    .enumerate()
    {
        let name = format!("bad{n}");
        let (code, out) = mdkg(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                &name,
                "--harness",
                harness,
                "--role",
                role,
                &format!("--{field}"),
                value,
            ],
        );
        assert_ne!(code, 0, "{out}");
        let text = out.to_string();
        assert!(
            text.contains(if *role == "reviewer" {
                "reviewers are read-only"
            } else if *harness == "claude" {
                "Claude has no native sandbox"
            } else {
                "OpenCode sandbox and approvals overrides are not supported"
            }),
            "{out}"
        );
        assert!(!root.join(format!(".mdkg/agents/{name}.json")).exists());
    }
}

/// `agents status` names the allow rules a configured agent's turns would
/// drop before it has run once, read from its config, so a cloned
/// repository's rules can be checked first.
#[test]
fn status_names_dropped_rules_of_an_agent_not_yet_made() {
    let (_dir, repo) = make_repo(json!({
        "w": {"harness": "claude", "role": "worker",
              "allow": ["Bash(mdkg *)", "Bash(cargo test *)"]},
    }));
    let status = ok(&graph(&repo), "launcher", &["agents", "status"]);
    let w = &status["data"]["agents"][0];
    assert_eq!(w["name"], "w");
    assert_eq!(w["known"], false, "{w}");
    let dropped: Vec<&str> = w["dropped_allow"]
        .as_array()
        .expect("dropped rules")
        .iter()
        .filter_map(|d| d["rule"].as_str())
        .collect();
    assert_eq!(dropped, ["Bash(mdkg *)"], "{w}");
}

/// A turn lease its last turn couldn't release (friction 148) shows in
/// `agents status`, as a field and a warning, until a turn holds it again.
#[test]
fn status_shows_a_turn_lease_its_last_turn_couldnt_release() {
    let (_dir, repo) = make_repo(json!({
        "w": {"harness": "claude", "role": "worker"},
    }));
    let run = repo.join(".git/mdkg/run");
    fs::create_dir_all(&run).unwrap();
    let w = |status: &Value| status["data"]["agents"][0].clone();
    let status = ok(
        &graph(&repo),
        "launcher",
        &["agents", "status", "--no-probe"],
    );
    assert!(
        w(&status).get("turn_lease_unreleased").is_none(),
        "{status}"
    );
    fs::write(
        run.join("w.release-failed"),
        json!({"holder": "launcher@run-1", "code": "coord.store_failed",
               "message": "the coordinator store is busy", "at_ms": 1_000})
        .to_string(),
    )
    .unwrap();
    let status = ok(
        &graph(&repo),
        "launcher",
        &["agents", "status", "--no-probe"],
    );
    let unreleased = &w(&status)["turn_lease_unreleased"];
    assert_eq!(unreleased["code"], "coord.store_failed", "{status}");
    assert_eq!(unreleased["message"], "the coordinator store is busy");
    assert!(
        unreleased["at"]
            .as_str()
            .is_some_and(|a| a.starts_with("1970-"))
    );
    assert!(
        status["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["severity"] == "warning"
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("w: its turn lease wasn't released"))),
        "{status}"
    );
}

/// Every file under `dir` (its git folder included), with its bytes and
/// modification time.
fn every_file(dir: &Path) -> Vec<(PathBuf, Vec<u8>, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).expect("read dir").flatten() {
            let meta = e.path().symlink_metadata().expect("metadata");
            if meta.is_dir() {
                stack.push(e.path());
            } else {
                let bytes = if meta.is_file() {
                    fs::read(e.path()).expect("file bytes")
                } else {
                    Vec::new()
                };
                out.push((e.path(), bytes, meta.modified().expect("mtime")));
            }
        }
    }
    out.sort();
    out
}

/// `agents status` under `--read-only`, for an agent that has run a turn
/// (its supervisor's exit, turn index, journal, progress record, delivery
/// receipt and the mail it answered), writes nothing: no file under the
/// repository, its git folder and the coordinator store's WAL included,
/// changes, comes or goes (the store's `-shm` read marks aside).
#[test]
fn read_only_agents_status_after_a_turn_writes_nothing() {
    let (_dir, repo) = make_repo(json!({
        "coder": {"harness": "claude", "role": "worker"},
    }));
    send(&repo, "coder", "pick up task-1", None);
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "coder").len(), 1, "{events:?}");
    let _live = common::hold_store(&repo.join(".git/mdkg/coord.sqlite"));
    let before = every_file(&repo);
    let status = ok(
        &graph(&repo),
        "launcher",
        &["--read-only", "agents", "status", "--no-probe"],
    );
    assert_eq!(status["schema"], "mdkg.agents.status.v1", "{status}");
    let coder = &status["data"]["agents"][0];
    assert_eq!(coder["name"], "coder", "{status}");
    assert_eq!(coder["known"], true, "{status}");
    assert!(!coder["last_exit"].is_null(), "{status}");
    let after = every_file(&repo);
    let names = |files: &[(PathBuf, Vec<u8>, std::time::SystemTime)]| {
        files.iter().map(|f| f.0.clone()).collect::<Vec<_>>()
    };
    assert_eq!(names(&before), names(&after), "a file came or went");
    for (b, a) in before.iter().zip(&after) {
        // Any reader of a WAL store marks its read in the `-shm`, an
        // index SQLite rebuilds from the WAL; the database and its WAL are
        // the data.
        if b.0.to_string_lossy().ends_with("-shm") {
            continue;
        }
        assert!(b == a, "{} changed", b.0.display());
    }
}

#[test]
fn up_runs_each_configured_agent_on_its_mail_and_makes_a_workers_worktree() {
    let (_dir, repo) = make_repo(json!({
        "coder": {"harness": "claude", "role": "worker",
                  "instructions": "Standing order: act on handoffs from peer."},
        "rev": {"harness": "claude", "role": "reviewer"},
        "idle": {"harness": "claude", "role": "reviewer"},
    }));
    // Before any agent is made, status still reads each one's account.
    let before = ok(&graph(&repo), "launcher", &["agents", "status"]);
    let first = &before["data"]["agents"][0];
    assert_eq!(first["known"], false);
    assert_eq!(first["auth"]["source"], "subscription", "{first}");
    // In the folder its turns will run in: a configured cwd where the
    // (fake) harness is logged out says so.
    fs::create_dir_all(graph(&repo).join("elsewhere")).expect("mkdir");
    fs::write(graph(&repo).join("elsewhere/fake-logged-out"), "").expect("w");
    let config = graph(&repo).join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&config).expect("r")).expect("json");
    cfg["agents"]["away"] = json!({"harness": "claude", "role": "reviewer", "cwd": "elsewhere"});
    fs::write(&config, cfg.to_string()).expect("w");
    commit_graph_config(&graph(&repo));
    let status = ok(&graph(&repo), "launcher", &["agents", "status"]);
    let away = status["data"]["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|a| a["name"] == "away")
        .expect("away")
        .clone();
    assert_eq!(away["auth"]["source"], "none", "{away}");
    cfg["agents"].as_object_mut().expect("o").remove("away");
    fs::write(&config, cfg.to_string()).expect("w");
    commit_graph_config(&graph(&repo));
    send(&repo, "coder", "pick up task-1", None);
    send(&repo, "rev", "review it", None);
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0, "{events:?}");
    for agent in ["coder", "rev"] {
        let t = turns(&events, agent);
        assert_eq!(t.len(), 1, "{agent}: {events:?}");
        assert_eq!(t[0]["data"]["turn"]["outcome"], "replied", "{agent}");
    }
    assert!(turns(&events, "idle").is_empty(), "no mail, no turn");
    // The worker got its worktree from the orchestration names.
    let made = repo.join(".worktrees/coder");
    assert!(made.join(".git").is_file());
    let prompt = fs::read_to_string(made.join("claude.prompt")).expect("prompt");
    assert!(
        prompt.contains("Standing order: act on handoffs from peer."),
        "{prompt}"
    );
    assert!(prompt.contains("pick up task-1"));
    // The replies reached peer.
    let inbox = ok(&repo, "peer", &["msg", "inbox"]);
    let from: Vec<&str> = inbox["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|m| m["sender"].as_str())
        .collect();
    assert!(from.contains(&"coder") && from.contains(&"rev"), "{inbox}");
    // Nothing new: another pass runs nothing.
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0);
    assert!(events.is_empty(), "{events:?}");
    let status = ok(&graph(&repo), "launcher", &["agents", "status"]);
    let coder = status["data"]["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|a| a["name"] == "coder")
        .expect("coder")
        .clone();
    assert_eq!(coder["turns"], 1);
    assert_eq!(coder["policy"]["loop_guard"]["turns"], 10);
    assert_eq!(coder["policy"]["trigger"]["kind"], "mail");
    // Its account: the (fake) Claude's subscription login; no fallback.
    assert_eq!(coder["auth"]["source"], "subscription", "{coder}");
    assert_eq!(coder["auth"]["method"], "claude.ai");
    assert_eq!(coder["auth"]["api_key_fallback"], false);
    assert_eq!(coder["policy"]["auth"]["prefer"], "subscription");
}

#[test]
fn default_up_keeps_configured_or_known_selection_and_only_appends_interactive() {
    let (_dir, repo) = make_repo(json!({"coder": {"harness":"claude", "role":"reviewer"}}));
    let dir = repo.join(".git/mdkg/run");
    let retired = mdkg_run::state::resolve(
        "retired",
        None,
        mdkg_run::state::SpecFlags {
            harness: Some(mdkg_session::Harness::Claude),
            role: Some(mdkg_session::Role::Reviewer),
            ..Default::default()
        },
        &graph(&repo),
    )
    .unwrap();
    mdkg_run::state::save(&dir, &retired).unwrap();
    // Even a retained interactive registration must not re-add a saved worker.
    let evidence = repo.join(".git/mdkg/hooks/receiver");
    for actor in ["retired", "interactive"] {
        fs::create_dir_all(evidence.join(format!("{actor}.pending"))).unwrap();
        fs::write(evidence.join(format!("{actor}.pending/overflow")), "").unwrap();
    }
    send(&repo, "retired", "must stay dormant", None);
    send(&repo, "coder", "configured work", None);
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "coder").len(), 1, "{events:?}");
    assert!(
        events.iter().all(|e| e["data"]["agent"] != "retired"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|e| e["data"]["agent"] == "interactive"),
        "{events:?}"
    );
    assert_eq!(
        mdkg_session::state::load::<mdkg_run::AgentState>(&dir, "retired")
            .unwrap()
            .unwrap()
            .turns,
        0
    );
    // With no configured names, saved workers remain the default, as before.
    let path = graph(&repo).join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    cfg["agents"] = json!({"defaults": {}});
    fs::write(path, cfg.to_string()).unwrap();
    commit_graph_config(&graph(&repo));
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "retired").len(), 1, "{events:?}");
}

/// `agents up --once` with `extra`: its exit code, one envelope per
/// event, and its standard error (notes and warnings).
fn up_noted(repo: &Path, extra: &[&str]) -> (i32, Vec<Value>, String) {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(graph(repo))
        .arg("--root")
        .arg(graph(repo))
        .args(["--as", "launcher", "agents", "up", "--once"])
        .args(extra)
        .arg("--json")
        .output()
        .expect("run mdkg");
    let events = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("not JSON lines: {out:?}")))
        .collect();
    (
        out.status.code().unwrap_or(-1),
        events,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Saves a launched Claude reviewer's state for `name`, as an earlier run
/// of the launcher leaves it.
fn save_claude_reviewer(repo: &Path, name: &str) {
    let state = mdkg_run::state::resolve(
        name,
        None,
        mdkg_run::state::SpecFlags {
            harness: Some(mdkg_session::Harness::Claude),
            role: Some(mdkg_session::Role::Reviewer),
            ..Default::default()
        },
        &graph(repo),
    )
    .expect("resolve the saved spec");
    mdkg_run::state::save(&repo.join(".git/mdkg/run"), &state).expect("save the spec");
}

/// A sole agy definition never hides the saved agents bare `up` falls
/// back to, and the lane it leaves out is noted, not silent.
#[test]
fn bare_up_with_only_an_agy_definition_runs_the_saved_agents_and_notes_the_skip() {
    let (_dir, repo) = make_repo(json!({}));
    save_claude_reviewer(&repo, "retired");
    ok(
        &graph(&repo),
        "launcher",
        &[
            "agents",
            "add",
            "r-neon-1",
            "--harness",
            "agy",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "retired", "saved work", None);
    let (code, events, stderr) = up_noted(&repo, &[]);
    assert_eq!(code, 0, "{events:?} {stderr}");
    assert_eq!(turns(&events, "retired").len(), 1, "{events:?} {stderr}");
    assert!(
        events.iter().all(|e| e["data"]["agent"] != "r-neon-1"),
        "{events:?}"
    );
    assert!(
        stderr.contains("left out r-neon-1") && stderr.contains("hosted harness"),
        "{stderr}"
    );
    assert!(!repo.join(".git/mdkg/run/r-neon-1.json").exists());
}

/// In a mixed set, the runnable lanes run and each agy lane left out is
/// named.
#[test]
fn bare_up_in_a_mixed_set_runs_the_launched_lanes_and_notes_each_agy_skip() {
    let (_dir, repo) = make_repo(json!({"coder": {"harness": "claude", "role": "reviewer"}}));
    for name in ["r-neon-1", "r-neon-2"] {
        ok(
            &graph(&repo),
            "launcher",
            &[
                "agents",
                "add",
                name,
                "--harness",
                "agy",
                "--role",
                "reviewer",
            ],
        );
    }
    send(&repo, "coder", "configured work", None);
    let (code, events, stderr) = up_noted(&repo, &[]);
    assert_eq!(code, 0, "{events:?} {stderr}");
    assert_eq!(turns(&events, "coder").len(), 1, "{events:?} {stderr}");
    assert!(
        stderr.contains("left out r-neon-1, r-neon-2") && stderr.contains("hosted harness"),
        "{stderr}"
    );
    // Nothing is noted when no lane is left out.
    let (_dir2, repo2) = make_repo(json!({"coder": {"harness": "claude", "role": "reviewer"}}));
    let (code, events, stderr) = up_noted(&repo2, &[]);
    assert_eq!(code, 0, "{events:?} {stderr}");
    assert!(!stderr.contains("left out"), "{stderr}");
}

/// When every definition names agy and nothing is saved, bare `up` is
/// refused naming the hosted agents it left out, never claiming there
/// are no definitions.
#[test]
fn bare_up_with_only_agy_definitions_and_nothing_saved_names_them() {
    let (_dir, repo) = make_repo(json!({}));
    for name in ["r-neon-1", "r-neon-2"] {
        ok(
            &graph(&repo),
            "launcher",
            &[
                "agents",
                "add",
                name,
                "--harness",
                "agy",
                "--role",
                "reviewer",
            ],
        );
    }
    let (code, events, stderr) = up_noted(&repo, &[]);
    assert_eq!(code, 1, "{events:?} {stderr}");
    let message = events[0]["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("no agents to run")
            && message.contains("left out (r-neon-1, r-neon-2)")
            && message.contains("hosted harness"),
        "{events:?}"
    );
    assert!(!message.contains("no committed definitions"), "{events:?}");
    assert!(!repo.join(".git/mdkg/run/r-neon-1.json").exists());
}

/// `agents up <name>` for a legacy inline entry naming agy is refused
/// even when the launcher saved a Claude spec for that name: the saved
/// state never runs in the hosted harness's place.
#[test]
fn explicit_up_of_a_legacy_agy_entry_with_saved_claude_state_is_refused() {
    let (_dir, repo) = make_repo(json!({"lane": {"harness": "agy", "role": "reviewer"}}));
    save_claude_reviewer(&repo, "lane");
    send(&repo, "lane", "must not run under the saved spec", None);
    let (code, events, stderr) = up_noted(&repo, &["lane"]);
    assert_eq!(code, 1, "{events:?} {stderr}");
    assert_eq!(
        events[0]["diagnostics"][0]["code"], "run.unsupported",
        "{events:?}"
    );
    assert!(
        events[0]["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("harness agy")),
        "{events:?}"
    );
    assert!(turns(&events, "lane").is_empty(), "{events:?}");
    assert_eq!(
        mdkg_session::state::load::<mdkg_run::AgentState>(&repo.join(".git/mdkg/run"), "lane")
            .unwrap()
            .unwrap()
            .turns,
        0
    );
}

#[test]
fn the_loop_guard_pauses_a_thread_and_a_person_lets_it_run_again() {
    let (_dir, repo) = make_repo(json!({
        "defaults": {"loop_guard": {"turns": 2, "window_secs": 3600}},
        "rev": {"harness": "claude", "role": "reviewer"},
    }));
    let first = send(&repo, "rev", "one", None);
    assert_eq!(turns(&up(&repo, &[]).1, "rev").len(), 1);
    send(&repo, "rev", "two", Some(&first));
    assert_eq!(turns(&up(&repo, &[]).1, "rev").len(), 1);
    // A third turn in the same thread would pass the limit: paused, its
    // mail left unacked.
    let third = send(&repo, "rev", "three", Some(&first));
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0);
    assert!(turns(&events, "rev").is_empty(), "{events:?}");
    let paused = events
        .iter()
        .find(|e| e["data"]["event"] == "paused")
        .expect("a paused event");
    assert_eq!(paused["data"]["paused"].as_array().map(Vec::len), Some(1));
    assert!(
        paused["data"]["cooldown_secs"]
            .as_u64()
            .is_some_and(|s| s > 3000)
    );
    let text = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(graph(&repo))
        .args(["--as", "launcher", "agents", "up", "--once"])
        .output()
        .unwrap();
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("agents resume rev --thread"), "{text}");
    let inbox = ok(&graph(&repo), "rev", &["msg", "inbox"]);
    assert!(inbox.to_string().contains(&third), "still unacked");
    // Another thread still runs.
    send(&repo, "rev", "a new topic", None);
    let events = up(&repo, &[]).1;
    assert_eq!(turns(&events, "rev").len(), 1, "{events:?}");
    let status = ok(&graph(&repo), "launcher", &["agents", "status"]);
    let thread = status["data"]["agents"][0]["paused"][0]
        .as_str()
        .expect("a paused thread")
        .to_string();
    // A person lets it run again.
    let resumed = ok(
        &graph(&repo),
        "launcher",
        &["agents", "resume", "rev", "--thread", &thread],
    );
    assert_eq!(resumed["data"]["resumed"], json!([thread]));
    let events = up(&repo, &[]).1;
    assert_eq!(turns(&events, "rev").len(), 1, "{events:?}");
    let t = &turns(&events, "rev")[0]["data"]["turn"];
    assert_eq!(t["shown"], json!([third]));
}

#[test]
fn a_persons_run_on_a_paused_thread_clears_it() {
    let (_dir, repo) = make_repo(json!({
        "defaults": {"loop_guard": {"turns": 1}},
        "rev": {"harness": "claude", "role": "reviewer"},
    }));
    let first = send(&repo, "rev", "one", None);
    assert_eq!(turns(&up(&repo, &[]).1, "rev").len(), 1);
    send(&repo, "rev", "two", Some(&first));
    assert!(turns(&up(&repo, &[]).1, "rev").is_empty(), "paused");
    ok(&graph(&repo), "launcher", &["turn", "rev"]);
    let status = ok(&graph(&repo), "launcher", &["agents", "status"]);
    assert_eq!(
        status["data"]["agents"][0]["paused"],
        Value::Null,
        "{status}"
    );
}

#[test]
fn a_manual_agent_isnt_woken_and_a_later_kind_refuses_the_run() {
    let (_dir, repo) = make_repo(json!({
        "rev": {"harness": "claude", "role": "reviewer", "policy": {"trigger": "manual"}},
    }));
    send(&repo, "rev", "one", None);
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["data"]["event"], "manual");
    // Its reason is its trigger, never a failure or a cap.
    assert_eq!(last_exit(&graph(&repo), "rev")["reason"], "manual");
    for extra in [&["rev"][..], &["rev", "--max-turns", "2"]] {
        let mut args = vec!["agents", "up"];
        args.extend_from_slice(extra);
        let (code, out) = mdkg_out(&graph(&repo), "launcher", &args);
        assert_eq!(code, 0, "{extra:?}: {out}");
        let exit = last_exit(&graph(&repo), "rev");
        assert_eq!(exit["reason"], "manual", "{extra:?}: {exit}");
        assert!(exit.get("code").is_none(), "{exit}");
    }
    let out = isolated(
        Command::new(env!("CARGO_BIN_EXE_mdkg"))
            .arg("--root")
            .arg(graph(&repo))
            .args(["agents", "up", "--once"]),
    )
    .output()
    .expect("manual guidance");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("agents up rev --once"), "{text}");
    assert!(!text.contains("mdkg run"), "{text}");

    let (_dir2, repo2) = make_repo(json!({
        "rev": {"harness": "claude", "role": "reviewer",
                "policy": {"trigger": {"kind": "schedule", "cron": "0 * * * *"}}},
    }));
    let (code, events) = up(&repo2, &[]);
    assert_eq!(code, 1, "{events:?}");
    assert_eq!(events[0]["diagnostics"][0]["code"], "run.unsupported");
    // Status reads it all the same, and says why it can't run.
    let status = ok(&graph(&repo2), "launcher", &["agents", "status"]);
    let a = &status["data"]["agents"][0];
    assert_eq!(a["policy"]["trigger"]["kind"], "later");
    assert!(
        a["problem"]
            .as_str()
            .is_some_and(|p| p.contains("trigger schedule")),
        "{a}"
    );
}

#[test]
fn bad_agent_config_and_no_agents_are_refused() {
    let (_dir, repo) =
        make_repo(json!({"rev": {"harness": "claude", "role": "reviewer", "colour": "x"}}));
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 1);
    assert!(events[0].to_string().contains("colour"), "{events:?}");
    let (_dir2, repo2) = make_repo(json!({}));
    let (code, events) = up(&repo2, &[]);
    assert_eq!(code, 1);
    assert!(
        events[0].to_string().contains("no agents to run"),
        "{events:?}"
    );
}

#[test]
fn a_missing_definition_waits_with_guidance_in_text_and_json() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let config = fs::read(root.join(".mdkg/config.json")).unwrap();
    send(
        &repo,
        "alice",
        "must wait for interactive registration",
        None,
    );

    let (code, events) = up(
        &repo,
        &[
            "alice",
            "--limit",
            "1",
            "--timeout",
            "1",
            "--max-turns",
            "1",
            "--wait",
            "1",
        ],
    );
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["ok"], true);
    assert_eq!(events[0]["data"]["wake"]["status"], "waiting");
    let advice = &events[0]["diagnostics"][0];
    assert_eq!(advice["severity"], "info");
    assert!(
        advice["message"]
            .as_str()
            .unwrap()
            .contains("no definition named alice"),
        "{advice}"
    );
    let hint = advice["hint"].as_str().unwrap();
    assert!(hint.contains("mdkg agents add alice"), "{hint}");
    assert!(hint.contains("creates a headless agent"), "{hint}");

    let out = isolated(
        Command::new(env!("CARGO_BIN_EXE_mdkg"))
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args(["--as", "launcher", "agents", "up", "alice", "--once"]),
    )
    .output()
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("receiver Waiting"), "{text}");
    assert!(text.contains("no definition named alice"), "{text}");
    assert!(text.contains("mdkg agents add alice"), "{text}");
    assert!(text.contains("creates a headless agent"), "{text}");

    assert_eq!(fs::read(root.join(".mdkg/config.json")).unwrap(), config);
    assert!(!root.join(".mdkg/agents/alice.json").exists());
    assert!(!repo.join(".git/mdkg/run/alice.json").exists());
    assert!(!repo.join(".worktrees/alice").exists());
    assert!(mdkg_run::receiver::route::actors(&repo.join(".git")).is_empty());
}

#[test]
fn a_missing_definition_still_refuses_headless_only_flags() {
    let (_dir, repo) = make_repo(json!({}));
    for flags in [
        vec!["--fresh"],
        vec!["--dry-run"],
        vec!["--prompt", "hello"],
        vec!["--reply-kind", "findings"],
        vec!["--keep-logs"],
        vec!["--allow-zen"],
        vec!["--binary", env!("CARGO_BIN_EXE_mdkg")],
    ] {
        let flag = flags[0];
        let mut args = vec!["alice"];
        args.extend(flags);
        let (code, events) = up(&repo, &args);
        assert_ne!(code, 0, "{args:?}: {events:?}");
        let message = events[0]["diagnostics"][0]["message"].as_str().unwrap();
        assert!(message.contains(flag), "{args:?}: {events:?}");
        assert!(
            message.contains("headless definition"),
            "{args:?}: {events:?}"
        );
    }
    assert!(!repo.join(".git/mdkg/run/alice.json").exists());
    assert!(!graph(&repo).join(".mdkg/agents/alice.json").exists());
    assert!(mdkg_run::receiver::route::actors(&repo.join(".git")).is_empty());
}

// Migration/install already created local state. A rejected launch must leave
// those bytes alone and create no agent state or lease activity.
fn state_snapshot(dir: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut files = std::collections::BTreeMap::new();
    for entry in fs::read_dir(dir).expect("state directory") {
        let entry = entry.expect("state entry");
        if entry.file_type().expect("state type").is_dir() {
            files.insert(entry.path(), None);
            files.extend(state_snapshot(&entry.path()));
        } else {
            files.insert(
                entry.path(),
                Some(fs::read(entry.path()).expect("state bytes")),
            );
        }
    }
    files
}

#[test]
fn store_read_launch_preview_preserves_missing_and_cold_stores() {
    let (_dir, repo) = make_repo(json!({
        "worker": {"harness":"claude", "role":"worker", "reports_to":"coordinator"}
    }));
    let dir = repo.join(".git/mdkg");
    let db = dir.join("coord.sqlite");
    if db.exists() {
        fs::remove_file(&db).expect("remove fixture store");
    }
    let snapshot = || {
        let mut files = state_snapshot(&dir);
        files.retain(|path, _| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("coord.sqlite"))
        });
        files
    };
    let preview = |seeded: bool| {
        let before = snapshot();
        assert_eq!(before.contains_key(&db), seeded);
        assert_eq!(before.len(), usize::from(seeded));
        for args in [
            &["worker", "--dry-run", "--prompt", "Preview"][..],
            &["--read-only", "worker", "--dry-run", "--prompt", "Preview"],
        ] {
            let (code, events) = up(&repo, args);
            assert_eq!(code, 0, "{events:?}");
            assert_eq!(events[0]["data"]["turn"]["outcome"], "dry_run");
            assert!(snapshot() == before, "preview changed coordinator files");
        }
    };
    preview(false);
    ok(&graph(&repo), "worker", &["msg", "inbox"]);
    preview(true);
    // A writer that removes both side files on close still changes this header.
    rusqlite::Connection::open(&db)
        .expect("store")
        .execute_batch("PRAGMA journal_mode=DELETE")
        .expect("rollback journal");
    preview(true);
}

/// [`state_snapshot`] without the coordinator store, whose writes
/// [`room_lease_only`] checks instead.
fn state_but_store(dir: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut files = state_snapshot(dir);
    files.retain(|path, _| {
        !(path.file_name().and_then(|n| n.to_str())).is_some_and(|n| n.starts_with("coord.sqlite"))
    });
    files
}

/// The coordinator journal's last sequence number.
fn journal_seq(repo: &Path) -> i64 {
    rusqlite::Connection::open(repo.join(".git/mdkg/coord.sqlite"))
        .expect("store")
        .query_row("SELECT coalesce(max(seq), 0) FROM journal", [], |r| {
            r.get(0)
        })
        .expect("journal")
}

/// A refused start's only store writes since `since`: the room's lease, taken
/// first and given back, and no other lease activity.
fn room_lease_only(repo: &Path, since: i64, what: &str) {
    let conn = rusqlite::Connection::open(repo.join(".git/mdkg/coord.sqlite")).expect("store");
    let mut rows = conn
        .prepare("SELECT command FROM journal WHERE seq > ?1 ORDER BY seq")
        .expect("journal");
    let commands: Vec<Value> = rows
        .query_map([since], |r| r.get::<_, String>(0))
        .expect("journal")
        .map(|c| serde_json::from_str(&c.expect("command")).expect("json"))
        .collect();
    for c in &commands {
        assert!(
            c["op"] == "expire"
                || c["op"] == "expire_due"
                || (c["owner"].as_str()).is_some_and(|o| o.starts_with("mdkg-supervisor-")),
            "{what}: lease activity besides the room's: {commands:?}"
        );
    }
    assert!(
        commands
            .iter()
            .any(|c| c["op"] == "claim" && c["scope"] == "role:supervisor"),
        "{what}: {commands:?}"
    );
    assert_eq!(
        commands.last().map(|c| c["op"].clone()),
        Some(json!("release")),
        "{what}: the room's lease is given back: {commands:?}"
    );
}

#[test]
fn mixed_names_are_preflighted_before_any_agent_preparation() {
    let (_dir, repo) = make_repo(json!({
        "reviewer": {"harness":"claude", "role":"reviewer"},
    }));
    let config = graph(&repo).join(".mdkg/config.json");
    let before = fs::read(&config).unwrap();
    let metadata = repo.join(".git/mdkg");
    let before_state = state_but_store(&metadata);
    for flags in [
        vec!["--keep-logs"],
        vec!["--fresh"],
        vec!["--dry-run"],
        vec!["--prompt", "hello"],
        vec!["--reply-kind", "findings"],
        vec!["--allow-zen"],
        vec!["--binary", env!("CARGO_BIN_EXE_mdkg")],
    ] {
        for names in [["reviewer", "typo"], ["typo", "reviewer"]] {
            let mut args = names.to_vec();
            args.extend_from_slice(&flags);
            let since = journal_seq(&repo);
            let (code, events) = up(&repo, &args);
            assert_ne!(code, 0, "{args:?}: {events:?}");
            let message = events[0]["diagnostics"][0]["message"].as_str().unwrap();
            assert!(
                message.contains("typo") && message.contains(flags[0]),
                "{events:?}"
            );
            assert_eq!(
                state_but_store(&metadata),
                before_state,
                "{args:?} wrote state"
            );
            // A dry run takes no room lease; every other start takes it
            // first and gives it back.
            if flags[0] == "--dry-run" {
                assert_eq!(journal_seq(&repo), since, "{args:?} wrote lease activity");
            } else {
                room_lease_only(&repo, since, &format!("{args:?}"));
            }
            assert_eq!(fs::read(&config).unwrap(), before);
            assert!(!graph(&repo).join(".mdkg/agents/typo.json").exists());
            assert!(!repo.join(".worktrees/typo").exists());
        }
    }
}

#[test]
fn a_later_unreadable_definition_refuses_before_preparing_an_earlier_agent() {
    let (_dir, repo) = make_repo(json!({
        "reviewer": {"harness":"claude", "role":"reviewer"},
        "broken": 1,
    }));
    let state = repo.join(".git/mdkg");
    let before = state_but_store(&state);
    let since = journal_seq(&repo);
    let (code, events) = up(&repo, &["reviewer", "broken"]);
    assert_ne!(code, 0, "{events:?}");
    assert_eq!(state_but_store(&state), before, "wrote state");
    room_lease_only(&repo, since, "reviewer broken");
}

#[test]
fn headless_only_flags_remain_available_to_defined_agents() {
    let (_dir, repo) = make_repo(json!({
        "reviewer": {"harness":"claude", "role":"reviewer"},
    }));
    let (code, events) = up(
        &repo,
        &[
            "reviewer",
            "--dry-run",
            "--fresh",
            "--prompt",
            "review this work",
            "--reply-kind",
            "findings",
            "--keep-logs",
            "--allow-zen",
            "--binary",
            env!("CARGO_BIN_EXE_mdkg"),
        ],
    );
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["data"]["turn"]["outcome"], "dry_run");
    assert!(
        events[0]["data"]["turn"]["prompt"]
            .as_str()
            .unwrap()
            .contains("review this work"),
        "{events:?}"
    );
}

#[test]
fn a_turn_that_fails_before_the_agent_runs_isnt_retried_until_new_mail() {
    let (_dir, repo) = make_repo(json!({"rev": {"harness": "claude", "role": "reviewer"}}));
    // Mail from the actor the launcher runs as refuses the turn before the
    // agent's cursor moves.
    ok(
        &repo,
        "launcher",
        &[
            "msg",
            "send",
            "--to",
            "rev",
            "--kind",
            "note",
            "--text",
            "from myself",
        ],
    );
    let start = std::time::Instant::now();
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0, "{events:?}");
    let t = turns(&events, "rev");
    assert_eq!(t.len(), 1, "one failed turn, not a loop: {events:?}");
    assert_eq!(t[0]["ok"], false);
    assert!(start.elapsed() < std::time::Duration::from_secs(30));
}

#[test]
fn early_failures_of_up_are_one_json_line() {
    let (_dir, repo) = make_repo(json!({"rev": {"harness": "claude", "role": "reviewer"}}));
    // Refused by argument parsing, before any command runs.
    let (code, events) = up(&repo, &["--wait", "0"]);
    assert_eq!(code, 1);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["schema"], "mdkg.agents.up.v1");
    // Refused before dispatch: no graph here.
    let empty = repo.join("no-graph");
    fs::create_dir_all(&empty).expect("mkdir");
    let (code, out) = mdkg_out(&empty, "launcher", &["agents", "up", "--once"]);
    assert_eq!(code, 1);
    assert_eq!(out.lines().count(), 1, "{out}");
}

/// The session an agent's saved state resumes next.
fn read_state_session(repo: &Path, agent: &str) -> Option<String> {
    let path = repo.join(".git/mdkg/run").join(format!("{agent}.json"));
    let state: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    state["session"].as_str().map(String::from)
}

fn progress_file(repo: &Path, agent: &str) -> PathBuf {
    repo.join(".git/mdkg/run/progress")
        .join(format!("{agent}.json"))
}

fn read_progress(repo: &Path, agent: &str) -> Value {
    serde_json::from_slice(&fs::read(progress_file(repo, agent)).expect("read progress"))
        .expect("decode progress")
}

#[test]
fn durable_manual_completion_is_not_repeated_after_restart_before_finish() {
    let (_dir, repo) = make_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let (code, events) = up(&repo, &["rev", "--prompt", "exactly one manual pass"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "rev").len(), 1);
    let mut record = read_progress(&repo, "rev");
    assert_eq!(record["progress"]["ran"], 1);
    assert_eq!(record["finished"], true);
    let watch = record["watch_id"].clone();
    // The durable completion immediately preceding finish: simulate process
    // death in that gap without inventing an admission or changing accounting.
    record["finished"] = json!(false);
    fs::write(progress_file(&repo, "rev"), record.to_string()).unwrap();
    let (code, events) = up(&repo, &["rev", "--prompt", "exactly one manual pass"]);
    assert_eq!(code, 0, "{events:?}");
    assert!(turns(&events, "rev").is_empty(), "{events:?}");
    let after = read_progress(&repo, "rev");
    assert_eq!(after["watch_id"], watch);
    assert_eq!(after["progress"]["ran"], 1);
    let saved: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/mdkg/run/rev.json")).unwrap()).unwrap();
    assert_eq!(saved["turns"], 1);
}

#[test]
fn durable_mixed_group_finalization_refuses_before_writes_and_recovers_only_unfinished_work() {
    for unrun in [false, true] {
        let (_dir, repo) = make_repo(json!({
            "a": {"harness":"claude", "role":"reviewer"},
            "b": {"harness":"claude", "role":"reviewer"}
        }));
        let root = graph(&repo);
        let prompt = "one pass with 'quoted' instructions";
        if unrun {
            // Prepare b's runtime state before taking its turn lease, so the
            // refusal occurs at its turn, after a has already completed.
            let dir = mdkg_session::state::run_dir(&root).unwrap();
            let b = mdkg_run::state::resolve(
                "b",
                None,
                mdkg_run::state::SpecFlags {
                    harness: Some(mdkg_session::Harness::Claude),
                    role: Some(mdkg_session::Role::Reviewer),
                    ..Default::default()
                },
                &root,
            )
            .unwrap();
            mdkg_run::state::save(&dir, &b).unwrap();
            ok(&root, "blocker", &["claim", "run:b"]);
        }
        let (code, events) = up(&repo, &["a", "b", "--prompt", prompt]);
        assert_eq!(code == 0, !unrun, "{events:?}");
        assert_eq!(turns(&events, "a").len(), 1, "{events:?}");
        if unrun {
            ok(&root, "blocker", &["release", "run:b"]);
        }
        let mut b = read_progress(&repo, "b");
        assert_eq!(b["progress"]["ran"], if unrun { 0 } else { 1 });
        // This is the exact per-file state left when the process dies after
        // finishing a and before b's finish publishes. Library fault tests
        // exercise the actual process death and failed-write boundaries.
        b["finished"] = json!(false);
        fs::write(progress_file(&repo, "b"), b.to_string()).unwrap();
        let before: Vec<_> = ["a", "b"]
            .map(|name| fs::read(progress_file(&repo, name)).unwrap())
            .into();
        let (code, events) = up(&repo, &["a", "b", "--prompt", prompt]);
        assert_ne!(code, 0, "{events:?}");
        assert_eq!(events.len(), 1, "{events:?}");
        let diagnostic = &events[0]["diagnostics"][0];
        assert_eq!(diagnostic["code"], "run.progress_invalid");
        let message = diagnostic["message"].as_str().unwrap();
        assert!(
            message.contains("a: finished") && message.contains("b: unfinished"),
            "{message}"
        );
        let hint = diagnostic["hint"].as_str().unwrap();
        assert!(
            hint.contains("agents status") && hint.contains("agents resume b"),
            "{hint}"
        );
        assert!(
            !hint.contains("agents resume a") && !hint.contains("agents up a"),
            "{hint}"
        );
        for (name, bytes) in ["a", "b"].iter().zip(&before) {
            assert_eq!(&fs::read(progress_file(&repo, name)).unwrap(), bytes);
        }
        ok(&root, "launcher", &["agents", "resume", "b"]);
        if unrun {
            assert!(hint.contains("agents up b --once"), "{hint}");
            assert!(
                hint.contains("--prompt 'one pass with '\"'\"'quoted'\"'\"' instructions'"),
                "{hint}"
            );
            let (code, events) = up(&repo, &["b", "--prompt", prompt]);
            assert_eq!(code, 0, "{events:?}");
            assert_eq!(turns(&events, "b").len(), 1);
        } else {
            assert!(!hint.contains("agents up b"), "{hint}");
            assert!(hint.contains("already charged manual pass"), "{hint}");
        }
        for name in ["a", "b"] {
            let state: Value = serde_json::from_slice(
                &fs::read(repo.join(format!(".git/mdkg/run/{name}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(state["turns"], 1, "{name}: {state}");
            assert_eq!(read_progress(&repo, name)["finished"], true);
        }
    }
}

/// A manual `--once` pass whose turn fails fatally (here its progress can't
/// be written when the turn completes) records `faulted` with the error's
/// code, as a watch worker's failure does, before the pass's exit.
#[test]
fn a_once_pass_whose_turn_fails_fatally_reads_as_faulted() {
    use std::os::unix::fs::PermissionsExt;
    let (scratch, repo) = make_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    send(&repo, "rev", "inspect once", None);
    let progress = repo.join(".git/mdkg/run/progress");
    // The harness runs after the turn is admitted, then leaves the progress
    // folder unwritable, so the turn's completion can't be recorded.
    let script = scratch.0.join("locking-claude");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" != auth ]; then chmod 555 '{}'; fi\nexec '{}' \"$@\"\n",
            progress.display(),
            fixture("fake-claude.sh").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = isolated(&mut command)
        .current_dir(&root)
        .arg("--root")
        .arg(&root)
        .args([
            "--as", "launcher", "agents", "up", "--once", "rev", "--json",
        ])
        .env("MDKG_RUN_CLAUDE", &script)
        .output()
        .unwrap();
    fs::set_permissions(&progress, fs::Permissions::from_mode(0o755)).unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "{stdout}");
    let (kinds, page) = lifecycle(&root);
    let events = page["events"].as_array().expect("events");
    let faulted: Vec<usize> = (0..events.len())
        .filter(|&i| events[i]["event"] == "faulted")
        .collect();
    assert_eq!(faulted.len(), 1, "{kinds:?} {stdout}");
    let fault = &events[faulted[0]];
    assert_eq!(fault["agent"], "rev", "{fault}");
    let code = fault["reason"].as_str().expect("the error's code");
    assert!(stdout.contains(code), "{code}: {stdout}");
    let exited = events
        .iter()
        .position(|e| e["event"] == "exited" && e["agent"] == "rev")
        .unwrap_or_else(|| panic!("no exit: {kinds:?}"));
    assert!(faulted[0] < exited, "{kinds:?}");
    assert_eq!(
        events[exited]["reason"],
        format!("failed:{code}").as_str(),
        "{kinds:?}"
    );
}

#[test]
fn durable_interrupted_cli_turn_requires_resume_and_carries_recovery_context() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let (scratch, repo) = make_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let message = send(&repo, "rev", "inspect once", None);
    let script = scratch.0.join("blocked-claude");
    let started = scratch.0.join("harness-started");
    let ended = scratch.0.join("harness-ended");
    // The turn holds until its supervisor is killed (its parent gone), with
    // a bound of a few minutes, so status and doctor below read a live turn
    // however slowly they run. `ended` marks a turn that ran out first.
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = auth ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\ncat >/dev/null\ntouch '{}'\nn=0\nwhile kill -0 \"$PPID\" 2>/dev/null && [ \"$n\" -lt 3000 ]; do n=$((n + 1)); sleep 0.05; done\ntouch '{}'\n",
            started.display(),
            ended.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let stderr = scratch.0.join("watch.err");
    let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut command)
        .current_dir(&root)
        .arg("--root")
        .arg(&root)
        .args([
            "--as",
            "launcher",
            "agents",
            "up",
            "rev",
            "--max-turns",
            "2",
            "--wait",
            "1",
            "--json",
        ])
        .env("MDKG_RUN_CLAUDE", &script)
        .stdout(fs::File::create(scratch.0.join("watch.out")).unwrap())
        .stderr(fs::File::create(&stderr).unwrap());
    let mut child = Group::spawn(&mut command, &scratch.0);
    let deadline = Instant::now() + Duration::from_secs(40);
    while !started.exists() {
        assert!(
            child.child.try_wait().unwrap().is_none(),
            "{}",
            fs::read_to_string(&stderr).unwrap()
        );
        assert!(
            Instant::now() < deadline,
            "harness did not start: {}",
            fs::read_to_string(&stderr).unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let before = read_progress(&repo, "rev");
    assert_eq!(before["current"]["mail_ids"], json!([message]));
    assert!(before["current"]["start_head"].is_string());
    let status = ok(&root, "launcher", &["agents", "status"]);
    let active = &status["data"]["progress"][0];
    assert_eq!(active["active"], true);
    assert_eq!(active["record"]["current"], before["current"]);
    assert!(active["problem"].is_null(), "{active}");
    assert!(active["repair"].is_null(), "{active}");
    let doctor = ok(&root, "launcher", &["doctor"]);
    let check = doctor["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "supervisor_progress")
        .unwrap();
    assert_eq!(check["status"], "ok", "{check}");
    // Both read the turn while it ran, without waiting for it to end.
    assert!(
        !ended.exists(),
        "the turn ended before status and doctor read it"
    );
    drop(child); // actual process death with an admitted, uncompleted turn
    let bytes = fs::read(progress_file(&repo, "rev")).unwrap();
    let (code, events) = up(&repo, &["rev"]);
    assert_ne!(code, 0, "{events:?}");
    assert_eq!(events[0]["diagnostics"][0]["code"], "run.turn_interrupted");
    let status = ok(&root, "launcher", &["agents", "status"]);
    let p = &status["data"]["progress"][0];
    assert_eq!(p["active"], false);
    assert_eq!(p["record"]["current"], before["current"]);
    assert!(p["repair"].as_str().unwrap().contains("agents resume rev"));
    let doctor = ok(&root, "launcher", &["doctor"]);
    let check = doctor["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "supervisor_progress")
        .unwrap();
    assert_eq!(check["status"], "warning");
    assert!(
        check["summary"]
            .as_str()
            .unwrap()
            .contains("agents resume rev")
    );
    let (code, _) = mdkg(
        &root,
        "launcher",
        &["agents", "resume", "rev", "--store", "wrong"],
    );
    assert_ne!(code, 0);
    assert_eq!(bytes, fs::read(progress_file(&repo, "rev")).unwrap());
    // A sandbox may deny process start-time lookup, so automatic stale-lease
    // detection need not prove this holder dead. The child was killed and
    // reaped above: release only its exact fixture holder, as an operator.
    let lease: Value =
        serde_json::from_slice(&fs::read(repo.join(".git/mdkg/run/rev.lease")).unwrap()).unwrap();
    ok(
        &root,
        lease["holder"].as_str().unwrap(),
        &["release", "run:rev"],
    );
    let resumed = ok(&root, "launcher", &["agents", "resume", "rev"]);
    assert_eq!(
        resumed["data"]["progress_before"]["current"],
        before["current"]
    );
    let after = read_progress(&repo, "rev");
    assert!(after["current"].is_null());
    assert_eq!(after["progress"]["ran"], 1);
    assert_eq!(after["recovery"][0], before["current"]);
    let (code, events) = up(&repo, &["rev", "--prompt", "check prior state first"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "rev").len(), 1);
    let prompt = fs::read_to_string(root.join("claude.prompt")).unwrap();
    assert!(prompt.contains("Previous work was interrupted"));
    assert!(prompt.contains(&message));
    assert!(prompt.contains(before["current"]["start_head"].as_str().unwrap()));
    assert!(
        read_progress(&repo, "rev")["recovery"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// A recovery that fails after it locked the supervisor's record still shows
/// that record first: the "supervisor recovery metadata:" line on stderr
/// before the error, in text and JSON mode alike, and the JSON failure
/// envelope carries only the error, as before the operation moved.
#[test]
fn a_failed_recovery_shows_the_locked_record_before_its_error() {
    let (_scratch, repo) = make_repo(json!({"z": {"harness":"claude", "role":"reviewer"}}));
    assert_eq!(up(&repo, &["z"]).0, 0);
    let root = graph(&repo);
    assert!(progress_file(&repo, "z").is_file());
    // The loop guard's folder is a file: clearing the guard, after the
    // record was locked, fails.
    let guard = repo.join(".git/mdkg/run/guard");
    if guard.is_dir() {
        fs::remove_dir_all(&guard).unwrap();
    }
    fs::write(&guard, b"not a folder").unwrap();
    for json in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd)
            .arg("--root")
            .arg(&root)
            .args(["--as", "launcher", "agents", "resume", "z"]);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().expect("run mdkg");
        assert_ne!(out.status.code(), Some(0), "{out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        let shown = err
            .find("supervisor recovery metadata: ")
            .unwrap_or_else(|| panic!("json {json}: no record line: {err}"));
        assert!(err[shown..].contains("\"schema\""), "json {json}: {err}");
        if json {
            let v: Value = serde_json::from_slice(&out.stdout).expect("json");
            assert_eq!(v["ok"], false, "{v}");
            assert!(v["data"].is_null(), "{v}");
            assert_eq!(v["diagnostics"].as_array().map(Vec::len), Some(1), "{v}");
            assert!(!String::from_utf8_lossy(&out.stdout).contains("recovery metadata"));
        } else {
            let error = err
                .find("loop guard")
                .unwrap_or_else(|| panic!("no error: {err}"));
            assert!(shown < error, "the record comes first: {err}");
        }
    }
}

#[test]
fn durable_corrupt_or_foreign_progress_refuses_before_agent_setup() {
    for legacy in [true, false] {
        let (_scratch, repo) = make_repo(json!({
            "a": {"harness":"claude", "role":"reviewer"},
            "z": {"harness":"claude", "role":"reviewer"}
        }));
        assert_eq!(up(&repo, &["z"]).0, 0);
        let root = graph(&repo);
        let file = progress_file(&repo, "z");
        let valid = fs::read(&file).unwrap();
        fs::write(&file, b"{").unwrap();
        let (code, events) = up(&repo, &["a", "z"]);
        assert_ne!(code, 0, "{events:?}");
        assert!(!repo.join(".git/mdkg/run/a.json").exists());
        assert!(!progress_file(&repo, "a").exists());
        let mut foreign: Value = serde_json::from_slice(&valid).unwrap();
        assert_eq!(foreign["schema"], "mdkg.supervisor-progress.v3");
        let old_store = if legacy {
            foreign["schema"] = json!("mdkg.supervisor-progress.v2");
            foreign["store"] = json!([0, 1]);
            "0000000000000000:0000000000000001".to_owned()
        } else {
            // A different nonce remains foreign even with this folder's inode.
            foreign["store"]["id"] = json!("00000000-0000-4000-8000-000000000001");
            format!(
                "{}:{:016x}",
                foreign["store"]["id"].as_str().unwrap(),
                foreign["store"]["inode"].as_u64().unwrap()
            )
        };
        fs::write(&file, foreign.to_string()).unwrap();
        let (code, _) = up(&repo, &["a", "z"]);
        assert_ne!(code, 0);
        assert!(!repo.join(".git/mdkg/run/a.json").exists());
        // A copied foreign record may lack its sidecar. Read-only diagnostics
        // must still show both store identities, without creating a lock.
        let lock = file.with_extension("lock");
        fs::remove_file(&lock).unwrap();
        let status = ok(&root, "launcher", &["agents", "status"]);
        let p = &status["data"]["progress"][0];
        let current = p["current_store"].as_str().unwrap();
        assert_eq!(p["record"]["schema"], foreign["schema"]);
        assert!(p["problem"].as_str().unwrap().contains(current));
        assert!(p["problem"].as_str().unwrap().contains(&old_store));
        let doctor = ok(&root, "launcher", &["doctor"]);
        let check = doctor["data"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "supervisor_progress")
            .unwrap();
        let summary = check["summary"].as_str().unwrap();
        assert!(
            summary.contains(current) && summary.contains(&old_store),
            "{summary}"
        );
        assert!(!lock.exists());
        let refused = mdkg(&root, "launcher", &["agents", "resume", "z"]);
        assert_ne!(refused.0, 0);
        let before = fs::read(&file).unwrap();
        let resumed = ok(
            &root,
            "launcher",
            &[
                "agents",
                "resume",
                "z",
                "--store",
                current,
                "--archive-context",
            ],
        );
        let archive = resumed["data"]["recovery_archive"].as_str().unwrap();
        assert_eq!(fs::read(archive).unwrap(), before);
        assert_eq!(
            read_progress(&repo, "z")["schema"],
            "mdkg.supervisor-progress.v3"
        );
        let (code, events) = up(&repo, &["z", "--prompt", "inspect recovery archive"]);
        assert_eq!(code, 0, "{events:?}");
        assert!(
            fs::read_to_string(root.join("claude.prompt"))
                .unwrap()
                .contains(archive)
        );
        assert!(Path::new(archive).exists());
    }
}

#[test]
fn a_running_watch_reloads_an_edited_definition_before_its_next_turn() {
    use std::time::{Duration, Instant};
    // The reload is the supervisor's, not the harness's: each one gets the
    // same drain and re-exec.
    for (harness, prompt_file) in [
        ("claude", "claude.prompt"),
        ("codex", "codex.prompt"),
        ("opencode", "opencode.args"),
    ] {
        let (scratch, repo) = make_repo(json!({}));
        let root = graph(&repo);
        let home = scratch.0.join("home");
        fs::create_dir_all(home.join(".codex")).unwrap();
        let add = [
            "agents",
            "add",
            "rev",
            "--harness",
            harness,
            "--role",
            "reviewer",
            "--instructions",
            "FIRST-DEFINITION",
        ];
        ok(&root, "launcher", &add);
        let first = git_text(&root, &["rev-parse", "HEAD"]);
        send(&repo, "rev", "first request", None);
        let stderr = scratch.0.join("watch.err");
        let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut command)
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args(["--as", "launcher", "agents", "up", "rev"])
            .args(["--max-turns", "2", "--wait", "1", "--json"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("MDKG_RUN_CODEX", fixture("fake-codex.sh"))
            .env("MDKG_RUN_OPENCODE", fixture("fake-opencode.sh"))
            .stdout(fs::File::create(scratch.0.join("watch.out")).unwrap())
            .stderr(fs::File::create(&stderr).unwrap());
        let mut child = Group::spawn(&mut command, &scratch.0);
        let wait_for = |what: &str, child: &mut Group, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done() {
                let err = fs::read_to_string(&stderr).unwrap_or_default();
                assert!(
                    child.child.try_wait().unwrap().is_none(),
                    "{harness}: {what}: {err}"
                );
                assert!(Instant::now() < deadline, "{harness}: {what}: {err}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let prompt = || fs::read_to_string(root.join(prompt_file)).unwrap_or_default();
        wait_for("first turn", &mut child, &|| {
            prompt().contains("FIRST-DEFINITION")
        });
        assert!(
            prompt().contains(&format!("last committed in {first}")),
            "{harness}: {}",
            prompt()
        );
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "edit",
                "rev",
                "--instructions",
                "SECOND-DEFINITION",
            ],
        );
        let second = git_text(&root, &["rev-parse", "HEAD"]);
        wait_for("reload", &mut child, &|| {
            fs::read_to_string(&stderr)
                .unwrap_or_default()
                .contains("turns finished, restarting")
        });
        send(&repo, "rev", "second request", None);
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "{harness}: no second turn");
            std::thread::sleep(Duration::from_millis(50));
        };
        let err = fs::read_to_string(&stderr).unwrap();
        assert!(status.success(), "{harness}: {err}");
        let text = prompt();
        assert!(text.contains("SECOND-DEFINITION"), "{harness}: {text}");
        assert!(!text.contains("FIRST-DEFINITION"), "{harness}: {text}");
        assert!(
            text.contains(&format!("last committed in {second}")),
            "{harness}: {text}"
        );
        let environ = fs::read_to_string(root.join(format!("{harness}.environ"))).unwrap();
        assert!(
            !environ.contains("MDKG_SUPERVISOR_EXEC"),
            "{harness}: token leaked"
        );
        // One watch across the exec: one count and one record.
        let progress = read_progress(&repo, "rev");
        assert_eq!(progress["progress"]["ran"], 2, "{harness}: {progress}");
        assert_eq!(progress["finished"], true);
        let out = fs::read_to_string(scratch.0.join("watch.out")).unwrap();
        let events: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(turns(&events, "rev").len(), 2, "{harness}: {out}");
        assert_eq!(
            err.matches("turns finished, restarting").count(),
            1,
            "{harness}: {err}"
        );
        // The cap, recorded by the re-execed image under the one id.
        let exit = last_exit(&root, "rev");
        assert_eq!(exit["reason"], "cap", "{harness}: {exit}");
        assert!(exit.get("code").is_none(), "{harness}: {exit}");
        assert!(exit["at"].is_string(), "{harness}: {exit}");
    }
}

/// Mail sent right after `agents edit`, while the supervisor is idle and
/// before its spaced poll reads the definitions again, still starts its
/// turn on the edited definition: the supervisor reads them again before
/// admitting the turn, finishes and re-execs. A harness change takes
/// effect the same way, with no manual restart.
#[test]
fn an_idle_watch_woken_right_after_an_edit_runs_the_edited_definition() {
    use std::time::{Duration, Instant};
    for (from, from_file, to, to_file) in [
        ("claude", "claude.prompt", "codex", "codex.prompt"),
        ("codex", "codex.prompt", "opencode", "opencode.args"),
        ("opencode", "opencode.args", "claude", "claude.prompt"),
    ] {
        let case = format!("{from} to {to}");
        let (scratch, repo) = make_repo(json!({}));
        let root = graph(&repo);
        let home = scratch.0.join("home");
        fs::create_dir_all(home.join(".codex")).unwrap();
        let add = [
            "agents",
            "add",
            "rev",
            "--harness",
            from,
            "--role",
            "reviewer",
            "--instructions",
            "FIRST-DEFINITION",
        ];
        ok(&root, "launcher", &add);
        send(&repo, "rev", "first request", None);
        let stderr = scratch.0.join("watch.err");
        let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut command)
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args(["--as", "launcher", "agents", "up", "rev"])
            .args(["--max-turns", "2", "--wait", "1", "--json"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("MDKG_RUN_CODEX", fixture("fake-codex.sh"))
            .env("MDKG_RUN_OPENCODE", fixture("fake-opencode.sh"))
            .stdout(fs::File::create(scratch.0.join("watch.out")).unwrap())
            .stderr(fs::File::create(&stderr).unwrap());
        let mut child = Group::spawn(&mut command, &scratch.0);
        let read = |file: &str| fs::read_to_string(root.join(file)).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !read(from_file).contains("FIRST-DEFINITION") {
            let err = fs::read_to_string(&stderr).unwrap_or_default();
            assert!(child.child.try_wait().unwrap().is_none(), "{case}: {err}");
            assert!(Instant::now() < deadline, "{case}: no first turn: {err}");
            std::thread::sleep(Duration::from_millis(50));
        }
        // Past the watcher's first poll, which reads the definitions; its
        // next read is 30 seconds later.
        std::thread::sleep(Duration::from_secs(3));
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "edit",
                "rev",
                "--harness",
                to,
                "--instructions",
                "SECOND-DEFINITION",
            ],
        );
        let second = git_text(&root, &["rev-parse", "HEAD"]);
        // At once: no wait for the watcher to notice.
        send(&repo, "rev", "second request", None);
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "{case}: no second turn");
            std::thread::sleep(Duration::from_millis(50));
        };
        let err = fs::read_to_string(&stderr).unwrap();
        assert!(status.success(), "{case}: {err}");
        let text = read(to_file);
        assert!(text.contains("SECOND-DEFINITION"), "{case}: {text}");
        assert!(!text.contains("FIRST-DEFINITION"), "{case}: {text}");
        assert!(
            text.contains(&format!("last committed in {second}")),
            "{case}: {text}"
        );
        // The old harness ran only the first turn.
        let old = read(from_file);
        assert!(!old.contains("SECOND-DEFINITION"), "{case}: {old}");
        assert_eq!(
            err.matches("turns finished, restarting").count(),
            1,
            "{case}: {err}"
        );
        // The restart the check before the turn found reads as one drain,
        // before the re-exec starts again under the same id.
        let (kinds, page) = lifecycle(&root);
        let events = page["events"].as_array().expect("events");
        let drains: Vec<usize> = (0..events.len())
            .filter(|&i| events[i]["event"] == "draining")
            .collect();
        assert_eq!(drains.len(), 1, "{case}: {kinds:?}");
        assert_eq!(events[drains[0]]["reason"], "restart", "{case}: {page}");
        assert!(events[drains[0]]["agent"].is_null(), "{case}: {page}");
        let re_exec = events
            .iter()
            .position(|e| e["event"] == "started" && e["reason"] == "re_exec")
            .unwrap_or_else(|| panic!("{case}: no re-exec: {kinds:?}"));
        assert!(drains[0] < re_exec, "{case}: {kinds:?}");
        let progress = read_progress(&repo, "rev");
        assert_eq!(progress["progress"]["ran"], 2, "{case}: {progress}");
        assert_eq!(progress["finished"], true);
    }
}

/// A background `agents up` (or another long-running mdkg) in a process
/// group of its own, so a test can signal it and its turns apart from the
/// test process. Dropping it, when the test passes, fails or panics, kills
/// that whole group and reaps it, then checks that no supervisor naming the
/// test's scratch folder is left. If the test process dies before the drop
/// can run (nextest kills a timed-out test's group, which this group isn't),
/// a watchdog outside both groups kills the group within about a second.
struct Group {
    child: std::process::Child,
    watchdog: Option<std::process::Child>,
    scratch: PathBuf,
}

impl Group {
    fn spawn(command: &mut Command, scratch: &Path) -> Self {
        use std::os::unix::process::CommandExt;
        let child = command
            .process_group(0)
            .spawn()
            .expect("start background mdkg");
        let watchdog = Command::new("/bin/sh")
            .args([
                "-c",
                "while kill -0 \"$1\" 2>/dev/null; do /bin/sleep 1; done; \
                 exec /bin/kill -KILL -- \"-$2\"",
                "mdkg-test-watchdog",
            ])
            .arg(std::process::id().to_string())
            .arg(child.id().to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn();
        let mut group = Self {
            child,
            watchdog: None,
            scratch: scratch.to_path_buf(),
        };
        group.watchdog = Some(watchdog.expect("start the test's watchdog"));
        group
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // Without `--`, procps-ng 4.0.4's kill (Ubuntu 24.04) misreads the
        // group id and signals every process the user owns: signal the group
        // directly.
        if let Some(pid) = rustix::process::Pid::from_raw(self.child.id() as i32) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        self.child.kill().ok();
        self.child.wait().ok();
        if let Some(mut watchdog) = self.watchdog.take() {
            watchdog.kill().ok();
            watchdog.wait().ok();
        }
        // The group's members are gone once the kill lands. A supervisor
        // still running after that left the group: kill it, and fail the
        // test unless it's already failing.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut left = supervisors_naming(&self.scratch);
        while !left.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
            left = supervisors_naming(&self.scratch);
        }
        for (pid, _) in &left {
            if let Some(pid) = rustix::process::Pid::from_raw(*pid) {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
        if !std::thread::panicking() {
            assert!(left.is_empty(), "supervisors outlived the test: {left:?}");
        }
    }
}

/// Running `agents up` processes whose command line names `scratch`: the
/// supervisors a test with that scratch folder started, with their pids.
fn supervisors_naming(scratch: &Path) -> Vec<(i32, String)> {
    let out = Command::new("/bin/ps")
        .args(["-A", "-ww", "-o", "pid=", "-o", "command="])
        .output()
        .expect("list processes");
    assert!(out.status.success(), "ps: {out:?}");
    let scratch = scratch.to_string_lossy();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, command) = line.trim_start().split_once(char::is_whitespace)?;
            let named = command.contains(&*scratch) && command.contains(" agents up");
            Some((pid.parse().ok()?, command.trim().to_string())).filter(|_| named)
        })
        .collect()
}

/// A long-running `agents up` for the drain tests, in a [`Group`].
struct Watching {
    group: Group,
    stderr: PathBuf,
}

impl Watching {
    /// `program` runs `agents up rev` from `root`, as the operator would,
    /// with `claude` as the harness.
    fn start(scratch: &Path, root: &Path, program: &Path, claude: &Path, extra: &[&str]) -> Self {
        Self::start_env(scratch, root, program, claude, extra, &[])
    }

    /// [`Watching::start`] with `env` set on the supervisor too.
    fn start_env(
        scratch: &Path,
        root: &Path,
        program: &Path,
        claude: &Path,
        extra: &[&str],
        env: &[(&str, &str)],
    ) -> Self {
        let home = scratch.join("home");
        fs::create_dir_all(home.join(".codex")).expect("home");
        let stderr = scratch.join("watch.err");
        let group = Group::spawn(
            isolated(&mut Command::new(program))
                .current_dir(root)
                .arg("--root")
                .arg(root)
                .args(["--as", "launcher", "agents", "up", "rev", "--wait", "1"])
                .args(extra)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_DATA_HOME", home.join(".local/share"))
                .env("CODEX_HOME", home.join(".codex"))
                .env("MDKG_RUN_CLAUDE", claude)
                .envs(env.iter().copied())
                .stdout(fs::File::create(scratch.join("watch.out")).expect("watch stdout"))
                .stderr(fs::File::create(&stderr).expect("watch stderr")),
            scratch,
        );
        Self { group, stderr }
    }

    /// Its stderr, then its stdout.
    fn err(&self) -> String {
        let out = self.stderr.with_file_name("watch.out");
        format!(
            "{}\n{}",
            fs::read_to_string(&self.stderr).unwrap_or_default(),
            fs::read_to_string(out).unwrap_or_default()
        )
    }

    fn wait_for(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done(self) {
            assert!(
                self.group.child.try_wait().expect("poll watch").is_none(),
                "{what}: {}",
                self.err()
            );
            assert!(
                std::time::Instant::now() < deadline,
                "{what}: {}",
                self.err()
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    fn exit(&mut self) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if let Some(status) = self.group.child.try_wait().expect("poll watch") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no exit: {}",
                self.err()
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Signals the supervisor's whole process group, its turn's included.
    fn signal_group(&self, signal: &str) {
        let sent = Command::new("/bin/kill")
            .args([signal, "--", &format!("-{}", self.group.child.id())])
            .status()
            .expect("signal watch group");
        assert!(sent.success());
    }

    /// Signals the supervisor's own process, as a service manager stopping
    /// it by pid does. Not its group: the turn's group guard shares that
    /// group, and a group SIGTERM stops running turns at once.
    fn signal(&self, signal: &str) {
        let sent = Command::new("/bin/kill")
            .args([signal, &self.group.child.id().to_string()])
            .status()
            .expect("signal watch");
        assert!(sent.success());
    }
}

/// A Claude stand-in whose turn touches `<scratch>/started`, then waits
/// for `<scratch>/release`. It gives up, failing the turn, once the
/// process that started it is gone, the scratch folder is removed, or
/// after ten minutes: a test that panics or is killed never leaves it
/// behind, though its turn's process group outlives the supervisor's.
fn held_claude(scratch: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = scratch.join("held-claude");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$1\" = auth ] && exec '{fake}' \"$@\"\ntouch '{dir}/started'\nn=0\nwhile [ ! -e '{dir}/release' ]; do\n  [ -d '{dir}' ] && kill -0 \"$PPID\" 2>/dev/null && [ \"$n\" -lt 12000 ] || exit 1\n  n=$((n + 1))\n  sleep 0.05\ndone\nexec '{fake}' \"$@\"\n",
            fake = fixture("fake-claude.sh").display(),
            dir = scratch.display()
        ),
    )
    .expect("held claude");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("held claude mode");
    script
}

#[test]
fn sigterm_lets_the_current_turn_finish_then_leaves_the_watch_finished() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    watch.signal("-TERM");
    watch.wait_for("drain notice", |w| {
        w.err().contains("SIGTERM; finishing turns first")
    });
    // Still running: the turn decides when it ends.
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        watch.group.child.try_wait().unwrap().is_none(),
        "{}",
        watch.err()
    );
    fs::write(scratch.0.join("release"), "").unwrap();
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    assert!(watch.err().contains("stopped by SIGTERM; turns finished"));
    let progress = read_progress(&repo, "rev");
    assert_eq!(progress["progress"]["ran"], 1, "{progress}");
    assert_eq!(progress["finished"], true, "{progress}");
    assert!(progress["current"].is_null());
    // A plain restart needs no resume.
    send(&repo, "rev", "after the stop", None);
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 0, "{events:?}");
}

/// `agents up` claims the room's lease before anything else, so a start
/// refused by another holder leaves nothing behind (no progress record,
/// supervisor record or worker worktree), and a start that fails after taking
/// it (an unknown agent, as a re-exec's rejected definition fails) gives it
/// back.
#[test]
fn the_room_lease_comes_first_and_a_failed_start_gives_it_back() {
    let (_scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let add = ["agents", "add", "rev", "--harness", "claude", "--role"];
    ok(&root, "launcher", &[&add[..], &["worker"]].concat());
    ok(&root, "root", &["claim", "role:supervisor"]);
    for args in [
        &["agents", "up", "rev", "--wait", "1"][..],
        &["agents", "up", "--once", "rev"][..],
    ] {
        let (code, out) = mdkg(&root, "launcher", args);
        assert_eq!(code, 5, "{args:?}: {out}");
        assert_eq!(out["diagnostics"][0]["code"], "coord.lease_held", "{out}");
    }
    assert!(!progress_file(&repo, "rev").exists(), "a watch was started");
    let records = fs::read_dir(repo.join(".git/mdkg/run/supervisors"))
        .map(|d| d.flatten().count())
        .unwrap_or(0);
    assert_eq!(records, 0, "a supervisor registered");
    assert!(
        !repo.join(".worktrees/rev").exists(),
        "a worker's worktree was made"
    );
    ok(&root, "root", &["release", "role:supervisor"]);
    let (code, out) = mdkg(&root, "launcher", &["agents", "up", "--once", "nobody"]);
    assert_ne!(code, 0, "{out}");
    ok(&root, "root", &["claim", "role:supervisor"]);
}

/// The room-supervisor lease: a second supervisor (`agents up` watching, or
/// passing once) on a room another supervisor drives is refused before it
/// starts, and so is an attached session's claim of the lease; a drain
/// releases it, so the session can take the room, and `agents up` is then
/// refused in turn. A supervisor killed with its lease held leaves it to the
/// next start, which releases it as the gone holder, and releases its own
/// when it drains.
#[test]
fn two_supervisors_never_drive_one_room() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let add = ["agents", "add", "rev", "--harness", "claude", "--role"];
    ok(&root, "launcher", &[&add[..], &["reviewer"]].concat());
    let program = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let claude = fixture("fake-claude.sh");
    let refused = |out: &Value, holder: &str| {
        let d = &out["diagnostics"][0];
        assert_eq!(d["code"], "coord.lease_held", "{out}");
        let message = d["message"].as_str().unwrap_or_default();
        assert!(message.contains(holder), "{out}");
        assert!(message.contains("role:supervisor"), "{out}");
    };
    let mut first = Watching::start(&scratch.0, &root, program, &claude, &[]);
    first.wait_for("the first supervisor's start", |w| {
        w.err().contains("agents up: rev")
    });
    // A second runtime, watching, passing once or a manual pass, starts
    // nothing.
    for args in [
        &["agents", "up", "rev", "--wait", "1"][..],
        &["agents", "up", "--once"][..],
        &["agents", "up", "--once", "rev"][..],
    ] {
        let (code, out) = mdkg(&root, "launcher", args);
        assert_eq!(code, 5, "{args:?}: {out}");
        refused(&out, "mdkg-supervisor-");
    }
    assert!(
        first.group.child.try_wait().unwrap().is_none(),
        "{}",
        first.err()
    );
    // An attached session's claim is refused too.
    let (code, out) = mdkg(&root, "root", &["claim", "role:supervisor"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "coord.lease_held", "{out}");
    // The drain releases it: the session takes the room, and holds it
    // against `agents up`.
    ok(&root, "launcher", &["agents", "stop", "--all", "--drain"]);
    assert!(first.exit().success(), "{}", first.err());
    ok(&root, "root", &["claim", "role:supervisor"]);
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 5, "{events:?}");
    refused(&events[0], "root");
    ok(&root, "root", &["release", "role:supervisor"]);
    // A supervisor killed holding it: the next start takes it over.
    let mut crashed = Watching::start(&scratch.0, &root, program, &claude, &[]);
    crashed.wait_for("the crashing supervisor's start", |w| {
        w.err().contains("agents up: rev")
    });
    crashed.signal_group("-KILL");
    crashed.exit();
    let (code, out) = mdkg(&root, "root", &["claim", "role:supervisor"]);
    assert_ne!(code, 0, "the killed supervisor still holds it: {out}");
    let mut next = Watching::start(&scratch.0, &root, program, &claude, &[]);
    next.wait_for("the next supervisor's start", |w| {
        w.err().contains("agents up: rev")
    });
    ok(&root, "launcher", &["agents", "stop", "--all", "--drain"]);
    assert!(next.exit().success(), "{}", next.err());
    // And released it when it drained.
    ok(&root, "root", &["claim", "role:supervisor"]);
}

/// A supervisor that re-execs on a reload resumes, with no new mail, each
/// agent that holds a lease on a graph node: one turn, whose prompt says
/// so and names the node, recorded with cause `resumed_after_restart` in
/// its lifecycle event and its turn index. An agent with no node lease
/// waits for mail, and one `agents stop` drained before the reload stays
/// stopped. `agents status` names the cause on the last turn, and the
/// resumed turn keeps the session that worked the task. The same for each
/// harness: the reload is the supervisor's.
#[test]
fn a_reload_resumes_an_agent_holding_its_task_and_only_it() {
    use std::time::{Duration, Instant};
    for (harness, prompt_file) in [
        ("claude", "claude.prompt"),
        ("codex", "codex.prompt"),
        ("opencode", "opencode.args"),
    ] {
        let (scratch, repo) = make_repo(json!({}));
        let root = graph(&repo);
        let home = scratch.0.join("home");
        fs::create_dir_all(home.join(".codex")).unwrap();
        for name in ["rev", "idle", "gone"] {
            ok(
                &root,
                "launcher",
                &[
                    "agents",
                    "add",
                    name,
                    "--harness",
                    harness,
                    "--role",
                    "reviewer",
                ],
            );
        }
        let task = ok(&root, "launcher", &["new", "task", "Fix the login page"]);
        let task = task["data"]["node"]["id"]
            .as_str()
            .or_else(|| task["data"]["id"].as_str())
            .unwrap_or_else(|| panic!("{task}"))
            .to_string();
        let other = ok(&root, "launcher", &["new", "task", "Fix the logout page"]);
        let other = other["data"]["node"]["id"]
            .as_str()
            .or_else(|| other["data"]["id"].as_str())
            .unwrap_or_else(|| panic!("{other}"))
            .to_string();
        ok(&root, "rev", &["claim", &task]);
        ok(&root, "gone", &["claim", &other]);
        let stderr = scratch.0.join("watch.err");
        let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut command)
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args(["--as", "launcher", "agents", "up", "rev", "idle", "gone"])
            .args(["--wait", "1", "--json"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("MDKG_RUN_CODEX", fixture("fake-codex.sh"))
            .env("MDKG_RUN_OPENCODE", fixture("fake-opencode.sh"))
            .stdout(fs::File::create(scratch.0.join("watch.out")).unwrap())
            .stderr(fs::File::create(&stderr).unwrap());
        let mut child = Group::spawn(&mut command, &scratch.0);
        let wait_for = |what: &str, child: &mut Group, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done() {
                let err = fs::read_to_string(&stderr).unwrap_or_default();
                assert!(
                    child.child.try_wait().unwrap().is_none(),
                    "{harness}: {what}: {err}"
                );
                assert!(Instant::now() < deadline, "{harness}: {what}: {err}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let events = |kind: &str, agent: &str| -> Vec<Value> {
            lifecycle(&root).1["events"]
                .as_array()
                .expect("events")
                .iter()
                .filter(|e| e["event"] == kind && e["agent"] == agent)
                .cloned()
                .collect()
        };
        wait_for("idle", &mut child, &|| {
            ["rev", "idle", "gone"]
                .iter()
                .all(|a| !events("idle", a).is_empty())
        });
        // No restart, no turn: holding a node starts nothing by itself.
        std::thread::sleep(Duration::from_secs(2));
        assert!(!root.join(prompt_file).exists(), "{harness}: a turn ran");
        ok(&root, "launcher", &["agents", "stop", "gone", "--drain"]);
        wait_for("gone stopped", &mut child, &|| {
            !events("stopped", "gone").is_empty()
        });
        // rev works its task in one mail turn first, so its session has
        // worked that task: the resumed turn keeps the session.
        send(&repo, "rev", "work on the task", None);
        wait_for("rev's mail turn", &mut child, &|| {
            !events("turn_ended", "rev").is_empty()
        });
        let worked = read_state_session(&repo, "rev");
        assert!(worked.is_some(), "{harness}: no session");
        // Codex keeps its session's rollout in CODEX_HOME, which the fake
        // doesn't write: the record a real Codex leaves, so it resumes.
        if harness == "codex" {
            let day = home.join(".codex/sessions/2026/11/13");
            fs::create_dir_all(&day).unwrap();
            let id = worked.as_deref().unwrap();
            fs::write(day.join(format!("rollout-x-{id}.jsonl")), "").unwrap();
        }
        fs::remove_file(root.join(prompt_file)).unwrap();
        // A notice waiting doesn't wake rev, and stays out of its resumed
        // turn: the resume prompt starts that turn, not the notice.
        ok(
            &repo,
            "peer",
            &[
                "msg",
                "send",
                "--to",
                "rev",
                "--kind",
                "notice",
                "--text",
                "A WAITING NOTICE",
            ],
        );
        ok(
            &root,
            "launcher",
            &["agents", "edit", "rev", "--instructions", "EDITED"],
        );
        wait_for("resumed turn", &mut child, &|| {
            events("turn_ended", "rev").len() >= 2
        });
        let err = fs::read_to_string(&stderr).unwrap_or_default();
        assert!(
            err.contains("turns finished, restarting"),
            "{harness}: {err}"
        );
        let prompt = fs::read_to_string(root.join(prompt_file)).unwrap();
        assert!(
            prompt.contains(
                "Your supervisor restarted (your agent definition or its policy changed)"
            ),
            "{harness}: {prompt}"
        );
        assert!(prompt.contains(&task), "{harness}: {prompt}");
        assert!(!prompt.contains(&other), "{harness}: {prompt}");
        assert!(!prompt.contains("A WAITING NOTICE"), "{harness}: {prompt}");
        let started = events("turn_started", "rev");
        assert_eq!(started.len(), 2, "{harness}: {started:?}");
        assert_eq!(started[0].get("reason"), None, "{harness}");
        assert_eq!(started[1]["reason"], "resumed_after_restart", "{harness}");
        let index = fs::read_to_string(repo.join(".git/mdkg/run/rev/turns.jsonl")).unwrap();
        let start: Value = index
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .rfind(|l| l["line"] == "start")
            .unwrap_or_else(|| panic!("{harness}: {index}"));
        assert_eq!(start["line"], "start", "{harness}: {index}");
        assert_eq!(
            start["cause"], "resumed_after_restart",
            "{harness}: {index}"
        );
        // `agents status` names it too, on the agent's last turn.
        let last_turn = |agent: &str| -> Value {
            let status = ok(&root, "launcher", &["agents", "status", "--no-probe"]);
            status["data"]["agents"]
                .as_array()
                .expect("agents")
                .iter()
                .find(|a| a["name"] == agent)
                .map(|a| a["last_turn"].clone())
                .unwrap_or_else(|| panic!("{harness}: {status}"))
        };
        let rev = last_turn("rev");
        assert_eq!(rev["cause"], "resumed_after_restart", "{harness}");
        // The session that worked the task goes on (a fresh session per
        // task starts none for the task it already holds).
        assert_eq!(rev["session_start"], "resumed", "{harness}");
        assert_eq!(read_state_session(&repo, "rev"), worked, "{harness}");
        // One resumed turn only, and none for the agent with no node or the
        // stopped one, after the restart as before it.
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(events("turn_started", "rev").len(), 2, "{harness}");
        assert!(events("turn_started", "idle").is_empty(), "{harness}");
        assert!(events("turn_started", "gone").is_empty(), "{harness}");
        // Mail still wakes the agent with no node, in an ordinary turn.
        fs::remove_file(root.join(prompt_file)).unwrap();
        send(&repo, "idle", "a request", None);
        wait_for("idle's turn", &mut child, &|| {
            !events("turn_ended", "idle").is_empty()
        });
        let prompt = fs::read_to_string(root.join(prompt_file)).unwrap();
        assert!(
            !prompt.contains("Your supervisor restarted"),
            "{harness}: {prompt}"
        );
        assert_eq!(
            events("turn_started", "idle")[0].get("reason"),
            None,
            "{harness}"
        );
        assert_eq!(last_turn("idle")["cause"], Value::Null, "{harness}");
        ok(&root, "launcher", &["agents", "stop", "--all", "--drain"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "{harness}: still running");
            std::thread::sleep(Duration::from_millis(50));
        };
        let err = fs::read_to_string(&stderr).unwrap();
        assert!(status.success(), "{harness}: {err}");
    }
}

#[test]
fn sigterm_during_a_reload_drain_stops_instead_of_re_execing() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    // A committed edit starts a reload's drain while the turn is held.
    ok(
        &root,
        "launcher",
        &["agents", "edit", "rev", "--instructions", "EDITED"],
    );
    watch.wait_for("reload drain", |w| {
        w.err().contains("changed; finishing turns first")
    });
    // The watcher has stopped polling; this TERM must still win.
    watch.signal("-TERM");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        watch.group.child.try_wait().expect("poll watch").is_none(),
        "{}",
        watch.err()
    );
    fs::write(scratch.0.join("release"), "").expect("release");
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    assert!(
        watch.err().contains("stopped by SIGTERM; turns finished"),
        "{}",
        watch.err()
    );
    assert!(!watch.err().contains("restarting"), "{}", watch.err());
    assert_eq!(last_exit(&root, "rev")["reason"], "signal");
    let progress = read_progress(&repo, "rev");
    assert_eq!(progress["progress"]["ran"], 1, "{progress}");
    assert_eq!(progress["finished"], true, "{progress}");
}

/// `agents stop … --drain` as `launcher`: its exit code and envelope.
fn stop(root: &Path, extra: &[&str]) -> (i32, Value) {
    let mut args = vec!["agents", "stop"];
    args.extend_from_slice(extra);
    mdkg(root, "launcher", &args)
}

#[test]
fn agents_stop_drains_a_turn_in_flight_then_the_supervisor_exits() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    let (code, out) = stop(&root, &["rev", "--drain"]);
    assert_eq!(code, 0, "{out}");
    let agent = &out["data"]["agents"][0];
    assert_eq!(agent["name"], "rev", "{out}");
    assert_eq!(agent["state"], "draining", "{out}");
    let supervisor = agent["supervisor_id"].as_str().expect("supervisor id");
    assert!(uuid::Uuid::parse_str(supervisor).is_ok(), "{out}");
    assert!(agent["in_flight_turn"].is_string(), "{out}");
    let request = repo.join(".git/mdkg/run/stop/rev.json");
    let written: Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
    assert_eq!(written["schema"], "mdkg.run.stop.v1");
    assert_eq!(written["mode"], "drain");
    assert_eq!(written["requested_by"], "launcher");
    assert_eq!(written["supervisor_id"], supervisor);
    // A second request while draining changes nothing; a short wait times out
    // with the turn still running, and kills nothing.
    let (code, out) = stop(&root, &["rev", "--drain", "--wait", "1"]);
    assert_eq!(code, 6, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "msg.wait_timeout", "{out}");
    assert_eq!(out["data"]["agents"][0]["state"], "draining", "{out}");
    let again: Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
    assert_eq!(again, written);
    assert!(
        watch.group.child.try_wait().unwrap().is_none(),
        "{}",
        watch.err()
    );
    fs::write(scratch.0.join("release"), "").unwrap();
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    let err = watch.err();
    assert!(err.contains("rev: stopped by agents stop"), "{err}");
    assert!(err.contains("every agent stopped by agents stop"), "{err}");
    let exit = last_exit(&root, "rev");
    assert_eq!(exit["reason"], "drained", "{exit}");
    assert!(uuid::Uuid::parse_str(exit["supervisor_id"].as_str().unwrap()).is_ok());
    assert!(!request.exists());
    let progress = read_progress(&repo, "rev");
    assert_eq!(progress["progress"]["ran"], 1, "{progress}");
    assert_eq!(progress["finished"], true, "{progress}");
    assert!(progress["current"].is_null(), "{progress}");
    // No supervisor runs it now: stopping again succeeds and changes nothing.
    let (code, out) = stop(&root, &["rev", "--drain"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["agents"][0]["state"], "not_running", "{out}");
    assert!(out["data"]["agents"][0]["supervisor_id"].is_null(), "{out}");
    assert!(!request.exists());
    // A plain restart needs no resume.
    send(&repo, "rev", "after the stop", None);
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 0, "{events:?}");
}

/// [`held_claude`], but deaf to SIGINT: it touches `<scratch>/interrupted`
/// when one arrives and keeps waiting, so only the process group's SIGTERM
/// after the grace ends it.
fn deaf_claude(scratch: &Path) -> PathBuf {
    deaf_claude_saying(scratch, "")
}

/// [`deaf_claude`], which first prints `said` (shell lines) on stdout.
fn deaf_claude_saying(scratch: &Path, said: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = scratch.join("deaf-claude");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$1\" = auth ] && exec '{fake}' \"$@\"\ntrap \"touch '{dir}/interrupted'\" INT\n{said}touch '{dir}/started'\nn=0\nwhile [ ! -e '{dir}/release' ]; do\n  [ -d '{dir}' ] && kill -0 \"$PPID\" 2>/dev/null && [ \"$n\" -lt 12000 ] || exit 1\n  n=$((n + 1))\n  sleep 0.05\ndone\nexec '{fake}' \"$@\"\n",
            fake = fixture("fake-claude.sh").display(),
            dir = scratch.display()
        ),
    )
    .expect("deaf claude");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("deaf claude mode");
    script
}

/// Claims `path` as `actor` `minutes` ago, so `release --clean` no longer
/// counts it just claimed.
fn claim_ago(root: &Path, actor: &str, path: &str, minutes: u64) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64;
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("--root")
        .arg(root)
        .args(["--as", actor, "claim", path, "--json"])
        .env("MDKG_NOW_MS", (now - minutes * 60_000).to_string())
        .output()
        .expect("run mdkg");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// `agents stop --now` (the k-limit case: a long turn holding committed,
/// clean leases): the supervisor interrupts the turn in flight, SIGINT to
/// its harness, then SIGTERM to its process group after the grace when
/// the harness ignores it; records the turn as stopped, not failed;
/// releases the committed, clean lease, keeps the one with uncommitted
/// changes and names both; then stops the agent and exits.
#[test]
fn agents_stop_now_interrupts_the_turn_releases_clean_leases_and_stops() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    // In the agent's worktree, where its turn's leases are judged: one
    // file committed, one new and not (a turn refuses a tracked edit in
    // the graph's checkout).
    // Two more claimed a minute ago, inside the term's first quarter that
    // `release --clean` waits out: a stopped turn still lets go of the
    // committed one and names the open one. In the agent's own worktree,
    // named after it, as a lane's is: `release --committed` reads only
    // the commits of the worktree its actor is named after.
    let own = repo.join(".worktrees/rev");
    sh(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent/rev",
            own.to_str().expect("utf-8"),
        ],
    );
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "edit",
            "rev",
            "--cwd",
            own.to_str().expect("utf-8"),
        ],
    );
    let root = own;
    fs::write(root.join("done.txt"), "done\n").expect("done");
    fs::write(root.join("fresh.txt"), "fresh\n").expect("fresh");
    claim_ago(&root, "rev", "done.txt", 31);
    claim_ago(&root, "rev", "fresh.txt", 1);
    sh(&root, &["add", "done.txt", "fresh.txt"]);
    sh(&root, &["commit", "-q", "-m", "work"]);
    fs::write(root.join("open.txt"), "still editing\n").expect("open");
    fs::write(root.join("fresh-open.txt"), "just started\n").expect("fresh open");
    claim_ago(&root, "rev", "open.txt", 31);
    claim_ago(&root, "rev", "fresh-open.txt", 1);
    let root = graph(&repo);
    send(&repo, "rev", "a held request", None);
    let claude = deaf_claude(&scratch.0);
    let program = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, program, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    let asked = std::time::Instant::now();
    let (code, out) = stop(&root, &["rev", "--now", "--wait", "60"]);
    assert_eq!(code, 0, "{out}\n{}", watch.err());
    assert_eq!(out["data"]["agents"][0]["state"], "stopped", "{out}");
    // Ended within the grace (1 s here) and the supervisor's looks, never
    // by the harness's own ten-minute give-up.
    assert!(asked.elapsed() < std::time::Duration::from_secs(30));
    assert!(scratch.0.join("interrupted").exists(), "no SIGINT");
    assert!(!scratch.0.join("release").exists());
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    let err = watch.err();
    assert!(
        err.contains("agents stop --now interrupted the turn"),
        "{err}"
    );
    assert!(err.contains("released done.txt, fresh.txt"), "{err}");
    for kept in ["open.txt", "fresh-open.txt"] {
        assert!(
            err.contains(&format!("{kept} (its paths have uncommitted")),
            "{kept}: {err}"
        );
    }
    assert!(err.contains("every agent stopped by agents stop"), "{err}");
    assert_eq!(last_exit(&root, "rev")["reason"], "drained");
    let lines = index_lines(&repo, "rev");
    let end = lines.last().expect("end line");
    assert_eq!(end["line"], "end", "{lines:?}");
    assert_eq!(end["outcome"], "stopped", "{lines:?}");
    assert!(!repo.join(".git/mdkg/run/stop/rev.json").exists());
    // The open lease stays held; the committed one is free.
    let (_, held) = mdkg(&root, "rev", &["status", "--mine"]);
    let scopes: Vec<&str> = held["data"]["leases"]
        .as_array()
        .map(|l| l.iter().filter_map(|l| l["scope"].as_str()).collect())
        .unwrap_or_default();
    assert!(scopes.contains(&"open.txt"), "{held}");
    assert!(scopes.contains(&"fresh-open.txt"), "{held}");
    assert!(!scopes.contains(&"done.txt"), "{held}");
    assert!(!scopes.contains(&"fresh.txt"), "{held}");
}

/// A turn `agents stop --now` interrupted is stopped, not timed out, when
/// its turn timeout falls inside the grace: the grace bounds it.
#[test]
fn agents_stop_now_keeps_the_grace_past_the_turn_timeout() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "a held request", None);
    let claude = deaf_claude(&scratch.0);
    let program = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start_env(
        &scratch.0,
        &root,
        program,
        &claude,
        &["--timeout", "3"],
        &[("MDKG_STOP_NOW_GRACE_MS", "8000")],
    );
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    let (code, out) = stop(&root, &["rev", "--now", "--wait", "60"]);
    assert_eq!(code, 0, "{out}\n{}", watch.err());
    assert!(scratch.0.join("interrupted").exists(), "no SIGINT");
    assert!(watch.exit().success(), "{}", watch.err());
    let err = watch.err();
    assert!(
        err.contains("agents stop --now interrupted the turn"),
        "{err}"
    );
    assert!(!err.contains("timed out"), "{err}");
    let lines = index_lines(&repo, "rev");
    assert_eq!(
        lines.last().expect("end")["outcome"],
        "stopped",
        "{lines:?}"
    );
}

/// A subscription harness that reported its usage limit before the
/// interrupt still ends a stopped turn, not a limited one.
#[test]
fn agents_stop_now_stays_stopped_after_a_usage_limit_event() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "a held request", None);
    let claude = deaf_claude_saying(
        &scratch.0,
        concat!(
            "echo '{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\",",
            "\"resetsAt\":1793000000,\"rateLimitType\":\"five_hour\"}}'\n",
            "echo '{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,",
            "\"result\":\"Claude AI usage limit reached|1792900000\"}'\n",
        ),
    );
    let program = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, program, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    let (code, out) = stop(&root, &["rev", "--now", "--wait", "60"]);
    assert_eq!(code, 0, "{out}\n{}", watch.err());
    assert!(watch.exit().success(), "{}", watch.err());
    let err = watch.err();
    assert!(
        err.contains("agents stop --now interrupted the turn"),
        "{err}"
    );
    let lines = index_lines(&repo, "rev");
    assert_eq!(
        lines.last().expect("end")["outcome"],
        "stopped",
        "{lines:?}"
    );
}

/// A stop rings the supervisor's waits once the request is persisted, so an
/// idle agent drains within a second of `agents stop`, with nothing polling
/// for it.
#[test]
fn agents_stop_reaches_an_idle_agent_at_its_ring() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    let supervisors = repo.join(".git/mdkg/run/supervisors");
    watch.wait_for("supervisor record", |_| {
        fs::read_dir(&supervisors).is_ok_and(|d| {
            d.flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "json"))
        })
    });
    // Let the supervisor reach its idle wait.
    std::thread::sleep(std::time::Duration::from_millis(500));
    // Timed from before `agents stop` starts, so the time from its ring
    // (sent inside it, once the request is saved) to the supervisor's exit,
    // which follows the drain of its only agent, is within what's measured.
    let asked = std::time::Instant::now();
    let (code, out) = stop(&root, &["--all", "--drain"]);
    assert_eq!(code, 0, "{out}");
    let status = watch.exit();
    let took = asked.elapsed();
    assert!(status.success(), "{}", watch.err());
    assert!(
        took < std::time::Duration::from_secs(1),
        "{took:?}: {}",
        watch.err()
    );
    assert!(!scratch.0.join("started").exists(), "no turn ran");
    assert!(!repo.join(".git/mdkg/run/stop/rev.json").exists());
    let (code, out) = stop(&root, &["rev", "--drain"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["agents"][0]["state"], "not_running", "{out}");
    // The supervisor removed its record on exit.
    assert_eq!(
        fs::read_dir(&supervisors)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count(),
        0
    );
    // --all with no supervisor running stops nothing.
    let (code, out) = stop(&root, &["--all", "--drain"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["agents"], json!([]), "{out}");
}

/// SIGTERM's handler only sets its flag and rings: the watcher wakes on the
/// ring and stops the supervisor, whose idle waits end at once.
#[test]
fn sigterm_stops_an_idle_supervisor_at_its_ring() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    let supervisors = repo.join(".git/mdkg/run/supervisors");
    watch.wait_for("supervisor record", |_| {
        fs::read_dir(&supervisors).is_ok_and(|d| {
            d.flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "json"))
        })
    });
    // Let the supervisor reach its idle wait.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let rung = std::time::Instant::now();
    watch.signal_group("-TERM");
    let status = watch.exit();
    let took = rung.elapsed();
    assert!(status.success(), "{}", watch.err());
    assert!(
        took < std::time::Duration::from_secs(1),
        "{took:?}: {}",
        watch.err()
    );
    assert!(
        watch.err().contains("stopped by SIGTERM"),
        "{}",
        watch.err()
    );
    assert!(!scratch.0.join("started").exists(), "no turn ran");
}

/// A stop whose supervisor ended before it drained the agent is honoured by
/// the next start: the agent drains before any turn, the start says who asked
/// and when, and the start after it runs the agent.
#[test]
fn a_dead_supervisors_stop_is_honoured_at_the_next_start() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "mail waiting before the start", None);
    // A request a supervisor that died never acted on.
    let stop_dir = repo.join(".git/mdkg/run/stop");
    fs::create_dir_all(&stop_dir).unwrap();
    let dead = uuid::Uuid::now_v7().to_string();
    fs::write(
        stop_dir.join("rev.json"),
        json!({"schema": "mdkg.run.stop.v1", "mode": "drain", "requested_by": "launcher",
            "requested_at": "2026-10-30T12:00:00.000Z", "supervisor_id": dead})
        .to_string(),
    )
    .unwrap();
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    // Its only agent drains at once, so the supervisor ends on its own.
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    let err = watch.err();
    assert!(
        err.contains("rev stays stopped: launcher asked to stop it at 2026-10-30T12:00:00.000Z"),
        "{err}"
    );
    assert!(err.contains(&dead), "{err}");
    assert!(err.contains("run agents up again to start it"), "{err}");
    assert!(!scratch.0.join("started").exists(), "no turn ran");
    assert!(!stop_dir.join("rev.json").exists());
    assert_eq!(last_exit(&root, "rev")["reason"], "drained");
    // The next start runs it, on the mail that waited.
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "rev").len(), 1, "{events:?}");
}

/// A manual pass honours a dead supervisor's stop too: `agents up <agent>
/// --once` runs no turn and is done with the request, so the pass after it
/// runs the agent. A stop it can't readdress (its folder can't be written)
/// refuses the start, with no turn and the request left as it was.
#[test]
fn a_dead_supervisors_stop_holds_a_manual_pass_and_refuses_a_start_it_cant_honour() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "mail waiting before the start", None);
    let stop_dir = repo.join(".git/mdkg/run/stop");
    let request = stop_dir.join("rev.json");
    let dead_request = || {
        fs::create_dir_all(&stop_dir).unwrap();
        fs::write(
            &request,
            json!({"schema": "mdkg.run.stop.v1", "mode": "drain", "requested_by": "launcher",
                "requested_at": "2026-10-30T12:00:00.000Z",
                "supervisor_id": uuid::Uuid::now_v7().to_string()})
            .to_string(),
        )
        .unwrap();
    };
    // Can't be readdressed: the start is refused before any turn.
    dead_request();
    let saved = fs::read(&request).unwrap();
    fs::set_permissions(&stop_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let (code, events) = up(&repo, &["rev"]);
    fs::set_permissions(&stop_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(code, 0, "{events:?}");
    assert!(turns(&events, "rev").is_empty(), "{events:?}");
    let refusal = events.iter().find(|e| e["ok"] == false).expect("refused");
    assert!(
        refusal["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("rev's stop request") && m.contains("isn't started")),
        "{refusal}"
    );
    assert_eq!(fs::read(&request).unwrap(), saved, "the request is kept");
    // Honoured by a manual pass: no turn, and the request is done with.
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 0, "{events:?}");
    assert!(turns(&events, "rev").is_empty(), "{events:?}");
    assert!(!request.exists());
    // The next pass runs it, on the mail that waited.
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(turns(&events, "rev").len(), 1, "{events:?}");
}

/// A drained agent's reason is recorded as it's let go, so the supervisor
/// that drained it neither hides nor overwrites it, nor a later run's: drain
/// rev while the watch runs rev2, find a pass by hand refused while the watch
/// holds the room, SIGTERM the watch, then run rev once by hand.
#[test]
fn a_drained_agents_later_run_keeps_its_own_exit_reason() {
    let (scratch, repo) = make_repo(json!({
        "rev": {"harness": "claude", "role": "reviewer"},
        "rev2": {"harness": "claude", "role": "reviewer"},
    }));
    let root = graph(&repo);
    // Turns don't wait: only the watch's idle loop matters here.
    fs::write(scratch.0.join("release"), "").unwrap();
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &["rev2"]);
    watch.wait_for("watch start", |_| progress_file(&repo, "rev2").exists());
    std::thread::sleep(std::time::Duration::from_millis(500));
    let supervisors = repo.join(".git/mdkg/run/supervisors");
    watch.wait_for("supervisor record", |_| {
        fs::read_dir(&supervisors).is_ok_and(|d| {
            d.flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "json"))
        })
    });
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (code, out) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out["data"]["agents"][0]["state"],
        "stopped",
        "{out}\n{}",
        watch.err()
    );
    // The watch still names rev, stopped: rev's reason shows.
    let drained = last_exit(&root, "rev");
    assert_eq!(drained["reason"], "drained", "{drained}");
    assert!(last_exit(&root, "rev2").is_null());
    // No pass by hand while the watch still runs rev2: it holds the room.
    send(&repo, "rev", "by hand", None);
    let (code, out) = mdkg_out(&root, "launcher", &["agents", "up", "--once", "rev"]);
    assert_eq!(code, 5, "{out}");
    assert!(out.contains("coord.lease_held"), "{out}");
    assert_eq!(
        last_exit(&root, "rev"),
        drained,
        "a refused pass records nothing"
    );
    // The watch ends: rev2 gets its own reason, and rev keeps the one it
    // was let go with, never the watch's.
    watch.signal("-TERM");
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    assert_eq!(last_exit(&root, "rev"), drained);
    assert_eq!(last_exit(&root, "rev2")["reason"], "signal");
    // A later pass by hand records its own reason, under its own
    // supervisor, and leaves rev2's.
    let (code, out) = mdkg_out(&root, "launcher", &["agents", "up", "--once", "rev"]);
    assert_eq!(code, 0, "{out}");
    let once = last_exit(&root, "rev");
    assert_eq!(once["reason"], "once", "{once}");
    assert_ne!(once["supervisor_id"], drained["supervisor_id"], "{once}");
    assert_eq!(last_exit(&root, "rev2")["reason"], "signal");
}

/// A name no definition, saved agent or registration has is nothing to
/// act on: exit 3 with run.unknown_agent, no raw OS error, and one pass
/// over it fails instead of reporting it waiting (e2e B12).
#[test]
fn unknown_agent_exits_3() {
    use std::os::unix::fs::PermissionsExt;
    let (_scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    // A complete file doesn't make edit create what isn't there (review
    // of 26581a80): that's add's.
    let file = repo.join("nobody.json");
    fs::write(
        &file,
        json!({"schema":"mdkg.agent.v1", "harness":"claude", "role":"worker"}).to_string(),
    )
    .expect("file");
    let file = file.to_str().expect("utf-8").to_string();
    for args in [
        &["agents", "logs", "nobody"][..],
        &["agents", "edit", "nobody", "--role", "worker"],
        &["agents", "edit", "nobody", "--file", &file],
        &["agents", "rm", "nobody"],
        &["agents", "use-key", "nobody"],
        &["agents", "up", "nobody", "--once"],
    ] {
        let (code, out) = mdkg(&root, "launcher", args);
        assert_eq!(code, 3, "{args:?}: {out}");
        assert_eq!(out["ok"], false, "{args:?}: {out}");
        let d = &out["diagnostics"][0];
        assert_eq!(d["code"], "run.unknown_agent", "{args:?}: {out}");
        let message = d["message"].as_str().unwrap_or_default();
        assert!(!message.contains("os error"), "{args:?}: {out}");
        assert!(d["hint"].as_str().is_some(), "{args:?}: {out}");
    }
    // A valid complete file still made nothing.
    assert!(!root.join(".mdkg/agents/nobody.json").exists());
    assert!(!repo.join(".mdkg/agents/nobody.json").exists());
    // Saved supervisor progress is something to recover: a pass over
    // that name waits for its registration instead of failing.
    let progress = repo.join(".git/mdkg/run/progress");
    fs::create_dir_all(&progress).expect("progress");
    for dir in [
        repo.join(".git/mdkg"),
        repo.join(".git/mdkg/run"),
        progress.clone(),
    ] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("mode");
    }
    fs::write(progress.join("ghost.json"), "{}").expect("ghost progress");
    let (code, out) = mdkg(&root, "launcher", &["agents", "up", "ghost", "--once"]);
    assert_ne!(
        out["diagnostics"][0]["code"], "run.unknown_agent",
        "{code}: {out}"
    );
}

#[test]
fn agents_stop_refuses_both_modes_no_mode_and_an_unknown_agent() {
    let (_scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "codex",
            "--role",
            "reviewer",
        ],
    );
    // One mode: --drain or --now, never both.
    let (code, out) = stop(&root, &["rev", "--drain", "--now"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(
        out["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{out}"
    );
    let (code, out) = stop(&root, &["rev"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(
        out["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{out}"
    );
    let (code, out) = stop(&root, &["nobody", "--drain"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "run.unknown_agent", "{out}");
    // Defined but not running.
    let out = ok(&root, "launcher", &["agents", "stop", "rev", "--drain"]);
    assert_eq!(out["data"]["agents"][0]["state"], "not_running", "{out}");
}

/// Inside an agent's turn, `agents stop` stops only that agent.
#[test]
fn agents_stop_inside_a_turn_may_stop_only_that_agent() {
    let (_scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    for name in ["keyed", "other"] {
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                name,
                "--harness",
                "codex",
                "--role",
                "reviewer",
            ],
        );
    }
    let refused = |out: &Value| {
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "run.unsupported", "{out}");
    };
    // A mark naming no live turn: can't tell whose turn, so refused.
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&root)
        .env("MDKG_RUN_TURN", "1")
        .arg("--root")
        .arg(&root)
        .args([
            "--as", "launcher", "agents", "stop", "keyed", "--drain", "--json",
        ])
        .output()
        .expect("run mdkg");
    refused(&serde_json::from_slice(&out.stdout).expect("json"));
    // A live turn of keyed's in the process chain, under `env -i`.
    let common = mdkg_coord_sqlite::git::common_dir(&repo).expect("common");
    let _turn = mdkg_session::hooks::record_turn_context(
        &common,
        "turn-live-stop",
        &mdkg_session::hooks::TurnContext {
            actor: "keyed".into(),
            harness: mdkg_session::Harness::Codex,
            session: None,
            cwd: repo.clone(),
            starting_head: None,
        },
    )
    .expect("live turn");
    let inside = |args: &str| -> Value {
        let script = format!(
            "cd / && env -i PATH=\"$PATH\" '{}' --root '{}' --as launcher agents stop {args} --drain --json",
            env!("CARGO_BIN_EXE_mdkg"),
            root.display()
        );
        let mut cmd = Command::new(std::env::current_exe().expect("test binary"));
        isolated(&mut cmd)
            .args([
                "--exact",
                "use_key_turn_child_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MDKG_TEST_TURN_CHILD", &script)
            .env("MDKG_RUN_TURN", "turn-live-stop");
        let out = cmd.output().expect("child");
        let text = String::from_utf8_lossy(&out.stdout);
        let start = text
            .find('{')
            .unwrap_or_else(|| panic!("no envelope: {text}"));
        serde_json::Deserializer::from_str(&text[start..])
            .into_iter::<Value>()
            .next()
            .expect("an envelope")
            .expect("json")
    };
    for args in ["other", "keyed other", "--all"] {
        let out = inside(args);
        refused(&out);
        assert!(
            out["diagnostics"][0]["message"]
                .as_str()
                .is_some_and(|m| m.contains("keyed's turn")),
            "{args}: {out}"
        );
    }
    let out = inside("keyed");
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["agents"][0]["state"], "not_running", "{out}");
    // Waiting would wait on the caller's own turn.
    let out = inside("keyed --wait 5");
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(
        out["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{out}"
    );
    // Outside any turn, any agent. This test's own process recorded keyed's
    // turn, which made it that turn's launcher, and every process it starts
    // runs under the turn; it ends the turn first.
    drop(_turn);
    let out = ok(&root, "launcher", &["agents", "stop", "other", "--drain"]);
    assert_eq!(out["data"]["agents"][0]["state"], "not_running", "{out}");
    // A caller with no launcher ancestry stops any agent, the one whose
    // turn it was too.
    let out = ok(
        &root,
        "launcher",
        &["agents", "stop", "keyed", "other", "--drain"],
    );
    let states: Vec<&Value> = out["data"]["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .map(|a| &a["state"])
        .collect();
    assert_eq!(states, ["not_running", "not_running"], "{out}");
}

fn status_agent(root: &Path, name: &str) -> (Value, Value) {
    let out = ok(root, "launcher", &["agents", "status"]);
    let agent = out["data"]["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|a| a["name"] == name)
        .unwrap_or_else(|| panic!("no {name}: {out}"))
        .clone();
    (out, agent)
}

/// The agent's running turn in `agents status --json`, with every field a
/// lane needs to tell a long quiet turn from a stuck one. The held fake
/// harness writes no output, so its last output is null: lifecycle events
/// (`harness.starting`) aren't output.
fn running_turn(agent: &Value) -> Value {
    let turn = agent["current_turn"].clone();
    assert!(turn["turn_id"].is_string(), "{agent}");
    assert!(turn["started_at"].is_string(), "{agent}");
    assert!(
        turn["harness_pid"].as_u64().is_some_and(|p| p > 0),
        "{agent}"
    );
    assert!(turn["harness_group"].is_u64(), "{agent}");
    assert!(turn["last_output_at"].is_null(), "{agent}");
    let harness = agent["harness_turns"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["turn_id"] == turn["turn_id"]))
        .unwrap_or_else(|| panic!("no live record: {agent}"));
    assert_eq!(harness["state"], "live", "{agent}");
    assert_eq!(harness["pid"], turn["harness_pid"], "{agent}");
    turn
}

/// `agents status` text prints the running turn under the agent's line,
/// with no last output for a harness that has written none.
fn assert_turn_line(root: &Path, name: &str, turn: &Value) {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(root)
        .args(["--as", "launcher", "agents", "status", "--no-probe"])
        .output()
        .expect("status");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    let want = format!(
        "  turn {} running since {}, harness pid {}",
        turn["number"],
        turn["started_at"].as_str().expect("started_at"),
        turn["harness_pid"]
    );
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with(&format!("{name}: ")))
        .unwrap_or_else(|| panic!("no {name}: {text}"));
    assert!(
        lines[at + 1..]
            .iter()
            .take_while(|l| l.starts_with("  "))
            .any(|l| *l == want),
        "{want:?} in {text}"
    );
}

fn index_lines(repo: &Path, agent: &str) -> Vec<Value> {
    fs::read_to_string(repo.join(format!(".git/mdkg/run/{agent}/turns.jsonl")))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).expect("index line"))
        .collect()
}

/// A turn-output event conforms to `mdkg.api.turn_output.v1`, its `data`
/// typed by its `type`, every field declared.
fn turn_output_conforms(event: &Value) {
    static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let schema = SCHEMA.get_or_init(|| {
        common::api_schema::load(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../docs/api/mdkg.api.turn_output.v1.json"),
        )
    });
    let mut errors = Vec::new();
    common::api_schema::check_emitted(schema, schema, event, "$", &mut errors);
    assert!(errors.is_empty(), "{event}: {errors:?}");
}

fn journal_kinds(repo: &Path, agent: &str, turn_id: &str) -> Vec<String> {
    fs::read_to_string(repo.join(format!(
        ".git/mdkg/run/{agent}/journals/{turn_id}.events.jsonl"
    )))
    .unwrap_or_default()
    .lines()
    .map(|l| {
        let e: Value = serde_json::from_str(l).expect("journal line");
        assert_eq!(e["schema"], "mdkg.api.turn_output.v1", "{e}");
        turn_output_conforms(&e);
        e["type"].as_str().expect("event type").to_string()
    })
    .collect()
}

#[test]
fn agents_status_gives_what_a_client_needs_to_re_attach() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    // Never run: no supervisor, no turns, and the first turn's position.
    let (out, rev) = status_agent(&root, "rev");
    assert!(
        out["data"]["event_cursor"]
            .as_str()
            .is_some_and(|c| c.starts_with("c1.")),
        "{out}"
    );
    assert_eq!(rev["state"], "stopped", "{rev}");
    assert!(rev["supervisor"].is_null(), "{rev}");
    assert!(rev["current_turn"].is_null(), "{rev}");
    assert!(rev["last_turn"].is_null(), "{rev}");
    assert_eq!(rev["follow_from"], "turn:1", "{rev}");
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["state"], "running", "{rev}");
    assert_eq!(rev["supervisor"]["state"], "running", "{rev}");
    assert_eq!(rev["supervisor"]["pid"], watch.group.child.id(), "{rev}");
    let current = &rev["current_turn"];
    assert_eq!(current["number"], 1, "{rev}");
    let turn_id = current["turn_id"].as_str().expect("turn id").to_string();
    // turn.started and harness.starting are in its journal by the spawn.
    assert_eq!(current["output_after"], 2, "{rev}");
    assert_eq!(rev["follow_from"], format!("{turn_id}:2"), "{rev}");
    assert_eq!(
        journal_kinds(&repo, "rev", &turn_id),
        ["turn.started", "harness.starting"]
    );
    let lines = index_lines(&repo, "rev");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["line"], "start");
    assert_eq!(lines[0]["number"], 1);
    assert_eq!(lines[0]["pid"], watch.group.child.id());
    assert_eq!(
        lines[0]["supervisor_id"], rev["supervisor"]["supervisor_id"],
        "{lines:?}"
    );
    fs::write(scratch.0.join("release"), "").unwrap();
    watch.wait_for("turn end", |_| index_lines(&repo, "rev").len() == 2);
    // The index's end line comes before the supervisor releases the turn
    // (its lease, then the agent's clean leases, each a command that reads
    // the committed config) and records the agent idle: wait for that.
    watch.wait_for("idle", |_| status_agent(&root, "rev").1["state"] == "idle");
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["state"], "idle", "{rev}");
    assert!(rev["current_turn"].is_null(), "{rev}");
    assert_eq!(rev["last_turn"]["turn_id"], turn_id.as_str(), "{rev}");
    assert_eq!(rev["last_turn"]["number"], 1, "{rev}");
    assert_eq!(rev["last_turn"]["outcome"], "replied", "{rev}");
    assert_eq!(rev["follow_from"], format!("{turn_id}:end"), "{rev}");
    let kinds = journal_kinds(&repo, "rev", &turn_id);
    assert_eq!(kinds.first().map(String::as_str), Some("turn.started"));
    assert_eq!(kinds.last().map(String::as_str), Some("turn.ended"));
    let lines = index_lines(&repo, "rev");
    assert_eq!(lines[1]["line"], "end", "{lines:?}");
    assert_eq!(lines[1]["outcome"], "replied", "{lines:?}");
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["state"], "stopped", "{rev}");
    assert!(rev["supervisor"].is_null(), "{rev}");
    assert_eq!(rev["follow_from"], format!("{turn_id}:end"), "{rev}");
}

/// The supervisor's record counts its child starts and wakes, rewritten
/// at least every 30 s, so a reader outside the process sees them while a
/// turn runs; `agents status --json` shows the same.
#[test]
fn the_supervisor_record_counts_starts_and_wakes_readable_while_a_turn_runs() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    let records = repo.join(".git/mdkg/run/supervisors");
    let read = || -> Option<serde_json::Value> {
        let entry = fs::read_dir(&records)
            .ok()?
            .filter_map(Result::ok)
            .find(|e| e.path().extension().is_some_and(|x| x == "json"))?;
        serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()
    };
    // The harness started before its turn's record write, or a reader
    // that asks (one ring of the counts doorbell) sees it written: either
    // way, while the turn is held.
    watch.wait_for("counts with the harness started", |_| {
        let record = read();
        if let Some(id) = record.as_ref().and_then(|r| r["supervisor_id"].as_str()) {
            mdkg_run::supervise::registry::ask_counts(&repo.join(".git/mdkg/coord.sqlite"), id);
        }
        record.is_some_and(|r| r["counts"]["spawns"]["harness"]["started"].as_u64() >= Some(1))
    });
    let record = read().expect("the record");
    let counts = &record["counts"];
    assert_eq!(
        counts["schema"], "mdkg.run.supervisor_counts.v1",
        "{record}"
    );
    assert!(
        counts["since_ms"].as_u64() <= counts["at_ms"].as_u64(),
        "{record}"
    );
    for kind in ["harness", "mdkg_cli", "git"] {
        let s = &counts["spawns"][kind];
        assert_eq!(
            s["attempts"].as_u64(),
            Some(s["started"].as_u64().unwrap() + s["failed"].as_u64().unwrap()),
            "{kind}: {record}"
        );
    }
    assert_eq!(counts["spawns"]["harness"]["failed"], 0, "{record}");
    assert!(
        counts["spawns"]["git"]["started"].as_u64() >= Some(1),
        "{record}"
    );
    for key in ["rings", "safety_polls", "mode", "mode_reason", "timers"] {
        assert!(counts["wakes"].get(key).is_some(), "{key}: {record}");
    }
    let (_, rev) = status_agent(&root, "rev");
    let shown = &rev["supervisor"]["counts"];
    assert_eq!(shown["schema"], "mdkg.run.supervisor_counts.v1", "{rev}");
    assert!(shown["at_ms"].as_u64() >= counts["at_ms"].as_u64(), "{rev}");
    // A write this test asked for may land after the read above: status
    // shows that record or a later one.
    assert!(
        shown["spawns"]["harness"]["started"].as_u64()
            >= counts["spawns"]["harness"]["started"].as_u64(),
        "{rev}"
    );
    fs::write(scratch.0.join("release"), "").unwrap();
    watch.wait_for("turn end", |_| index_lines(&repo, "rev").len() == 2);
    watch.wait_for("idle", |_| status_agent(&root, "rev").1["state"] == "idle");
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
}

/// `agents up rev` with `args` and the default timers (no reload look and
/// no safety poll), as an operator's supervisor runs.
fn up_counting(scratch: &Path, root: &Path, claude: &Path, args: &[&str]) -> Watching {
    up_counting_with(scratch, root, claude, args, &[])
}

/// [`up_counting`] with `env` added to the supervisor's environment.
fn up_counting_with(
    scratch: &Path,
    root: &Path,
    claude: &Path,
    args: &[&str],
    env: &[(&str, &Path)],
) -> Watching {
    let home = scratch.join("home");
    fs::create_dir_all(home.join(".codex")).expect("home");
    let stderr = scratch.join("watch.err");
    let group = Group::spawn(
        isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(root)
            .arg("--root")
            .arg(root)
            .args(["--as", "launcher", "agents", "up", "rev"])
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("MDKG_RUN_CLAUDE", claude)
            // The defaults, as an operator's supervisor runs.
            .env_remove("MDKG_RELOAD_LOOK_MS")
            .env_remove("MDKG_WAKE_SAFETY_MS")
            // Counts nothing unless a probe made the file first.
            .env("MDKG_SPAWN_TALLY", scratch.join("spawn-tally"))
            .envs(env.iter().copied())
            .stdout(fs::File::create(scratch.join("watch.out")).expect("watch stdout"))
            .stderr(fs::File::create(&stderr).expect("watch stderr")),
        scratch,
    );
    Watching { group, stderr }
}

/// The one supervisor record's `counts`, if there is one yet, after asking
/// its supervisor to write them (one ring of its counts doorbell): they
/// are written soon after, so a caller waits for the `at_ms` it needs.
fn record_counts(repo: &Path) -> Option<serde_json::Value> {
    let entry = fs::read_dir(repo.join(".git/mdkg/run/supervisors"))
        .ok()?
        .filter_map(Result::ok)
        .find(|e| e.path().extension().is_some_and(|x| x == "json"))?;
    let record: serde_json::Value = serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
    if let Some(id) = record["supervisor_id"].as_str() {
        mdkg_run::supervise::registry::ask_counts(&repo.join(".git/mdkg/coord.sqlite"), id);
    }
    Some(record["counts"].clone()).filter(|c| !c.is_null())
}

/// Counts written after `after_ms`: asked for until they come.
fn counts_after(watch: &mut Watching, repo: &Path, after_ms: u64) -> serde_json::Value {
    let at = |c: &serde_json::Value| c["at_ms"].as_u64().unwrap_or(0);
    watch.wait_for("counts written when asked", |_| {
        record_counts(repo).is_some_and(|c| at(&c) > after_ms)
    });
    record_counts(repo).expect("counts")
}

/// With `--once` there is no reload watcher, yet a reader that asks gets
/// the record's counts written while the turn runs: `at_ms` moves on while
/// the harness is held.
#[test]
fn agents_up_once_writes_the_record_counts_when_asked_while_its_turn_runs() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let mut watch = up_counting(&scratch.0, &root, &claude, &["--once"]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    let at = || record_counts(&repo).and_then(|c| c["at_ms"].as_u64());
    watch.wait_for("a counted record", |_| at().is_some());
    let first = at().expect("at_ms");
    watch.wait_for("a later count while the turn is held", |_| {
        at().is_some_and(|later| later > first)
    });
    fs::write(scratch.0.join("release"), "").unwrap();
    assert!(watch.exit().success(), "{}", watch.err());
}

/// With no safety poll and no wait deadline, mail must never be missed:
/// mail that lands while the agent's turn runs (nobody waits on the
/// doorbell then), and mail that lands as the supervisor re-arms its wait
/// after a turn, each start the next turn. Nothing but the doorbell and the
/// look after arming can find them: the idle wait's deadline is a week.
#[test]
fn mail_landing_mid_turn_or_while_re_arming_starts_the_next_turn() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    send(&repo, "rev", "the first request", None);
    let claude = held_claude(&scratch.0);
    let mut watch = up_counting(&scratch.0, &root, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    // Mid-turn: the doorbell rings no waiter of this agent's now.
    send(&repo, "rev", "a request sent mid-turn", None);
    fs::write(scratch.0.join("release"), "").unwrap();
    watch.wait_for("the mid-turn mail's turn", |_| {
        index_lines(&repo, "rev").len() >= 4
    });
    // As the supervisor goes back to waiting: right after the turn's end.
    send(&repo, "rev", "a request sent as it re-arms", None);
    watch.wait_for("the re-arming mail's turn", |_| {
        index_lines(&repo, "rev").len() >= 6
    });
    // Then idle with nothing missed: no timer woke it.
    watch.wait_for("idle", |_| status_agent(&root, "rev").1["state"] == "idle");
    let counts = counts_after(&mut watch, &repo, 0);
    assert_eq!(counts["wakes"]["safety_polls"], 0, "{counts}");
    assert_eq!(counts["spawns"]["harness"]["failed"], 0, "{counts}");
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
}

/// The re-arm window, pinned (root's condition for the idle hour): the
/// supervisor is held by its test hook once its mail wait is armed, both
/// before its first look and after a first look that found nothing, and
/// mail sent at either point starts the next turn. With no safety poll and
/// a week's deadline, only the look after arming (the first point) or the
/// ring that arming caught (the second) can find it. Six rounds, three at
/// each point, in one supervisor.
#[test]
fn mail_sent_while_the_wait_is_armed_but_has_not_looked_starts_a_turn() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    let claude = held_claude(&scratch.0);
    // Every turn runs straight through.
    fs::write(scratch.0.join("release"), "").unwrap();
    let hold = scratch.0.join("hold");
    fs::create_dir_all(&hold).unwrap();
    let mut watch = up_counting_with(
        &scratch.0,
        &root,
        &claude,
        &[],
        &[(mdkg_run::mail::HOLD_FIRST_LOOK_ENV, hold.as_path())],
    );
    let armed = hold.join("armed");
    let looked = hold.join("looked");
    for round in 0..6 {
        watch.wait_for("the wait armed, its first look held", |_| armed.exists());
        if round % 2 == 0 {
            // Armed, not yet looked: the first look must find it.
            send(
                &repo,
                "rev",
                &format!("request {round}, before the look"),
                None,
            );
            fs::remove_file(&armed).unwrap();
        } else {
            // Looked and found nothing, not yet blocked: the ring must.
            fs::remove_file(&armed).unwrap();
            watch.wait_for("the first look found nothing", |_| looked.exists());
            send(
                &repo,
                "rev",
                &format!("request {round}, after the look"),
                None,
            );
            fs::remove_file(&looked).unwrap();
        }
        watch.wait_for("the held mail's turn", |_| {
            index_lines(&repo, "rev").len() >= 2 * (round + 1)
        });
    }
    // Then idle on the next wait, its first look let go: nothing missed.
    watch.wait_for("the next wait armed", |_| armed.exists());
    fs::remove_file(&armed).unwrap();
    watch.wait_for("its first look found nothing", |_| looked.exists());
    fs::remove_file(&looked).unwrap();
    watch.wait_for("idle", |_| status_agent(&root, "rev").1["state"] == "idle");
    assert_eq!(index_lines(&repo, "rev").len(), 12);
    let counts = counts_after(&mut watch, &repo, 0);
    assert_eq!(counts["wakes"]["safety_polls"], 0, "{counts}");
    assert_eq!(counts["spawns"]["harness"]["failed"], 0, "{counts}");
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
}

/// Every timer a supervisor may have, each named in its counts with its
/// reason. With the defaults none wakes an idle one: the safety poll and
/// the reload look are a machine's opt-ins, the graph sync runs only in
/// ref mode with a remote, and the reload tick only without the watcher's
/// socket. A new timer is named here, or the idle test below fails.
const TIMERS: [&str; 6] = [
    "mail_safety_poll",
    "mail_stop_look",
    "mail_wait_deadline",
    "reload_look",
    "reload_tick",
    "graph_sync_look",
];

/// The idle hour's minute: with the defaults, an idle supervisor (no mail, no
/// turn, no stop) starts no process and takes no timed wake. Its counts,
/// written only when asked, show no child started and no timer woken over the
/// minute.
#[test]
fn an_idle_supervisor_starts_no_process_and_takes_no_timed_wake() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    let claude = held_claude(&scratch.0);
    let mut watch = up_counting(&scratch.0, &root, &claude, &[]);
    watch.wait_for("idle", |_| status_agent(&root, "rev").1["state"] == "idle");
    let n = |c: &serde_json::Value, path: &[&str]| {
        path.iter().fold(c, |v, k| &v[*k]).as_u64().unwrap_or(0)
    };
    // Past the start's own reads.
    std::thread::sleep(std::time::Duration::from_secs(10));
    let first = counts_after(&mut watch, &repo, 0);
    let first = counts_after(&mut watch, &repo, n(&first, &["at_ms"]));
    std::thread::sleep(std::time::Duration::from_secs(60));
    let last = counts_after(&mut watch, &repo, n(&first, &["at_ms"]) + 59_000);
    let ms = n(&last, &["at_ms"]) - n(&first, &["at_ms"]);
    assert!(ms >= 59_000, "{first} {last}");
    let timers = last["wakes"]["timers"].as_array().expect("timers");
    let wakes_before = |name: &str| {
        first["wakes"]["timers"]
            .as_array()
            .and_then(|t| t.iter().find(|t| t["name"] == name))
            .map_or(0, |t| n(t, &["wakes"]))
    };
    for timer in timers {
        let name = timer["name"].as_str().expect("name");
        assert!(TIMERS.contains(&name), "an unknown timer: {timer}");
        assert!(
            !timer["reason"].as_str().unwrap_or("").is_empty(),
            "{timer}"
        );
        let woke = n(timer, &["wakes"]) - wakes_before(name);
        assert_eq!(
            woke, 0,
            "{name} woke {woke} times in {ms} ms: {first} {last}"
        );
    }
    let timer = |name: &str| timers.iter().find(|t| t["name"] == name);
    for name in [
        "reload_look",
        "reload_tick",
        "mail_safety_poll",
        "mail_stop_look",
    ] {
        assert!(timer(name).is_none(), "{name}: {last}");
    }
    // The mail wait has no deadline anyone sees: a week, renewed.
    let week = mdkg_run::supervise::NO_DEADLINE_SECS * 1000;
    assert!(
        timer("mail_wait_deadline")
            .is_some_and(|t| (week - 60_000..=week).contains(&n(t, &["every_ms"]))),
        "{last}"
    );
    for wake in ["rings", "safety_polls"] {
        assert_eq!(
            n(&last, &["wakes", wake]),
            n(&first, &["wakes", wake]),
            "wakes.{wake}: {first} {last}"
        );
    }
    for kind in ["harness", "mdkg_cli", "git"] {
        let started =
            n(&last, &["spawns", kind, "attempts"]) - n(&first, &["spawns", kind, "attempts"]);
        assert_eq!(
            started, 0,
            "an idle supervisor started {started} {kind} process(es) in {ms} ms: {first} {last}"
        );
    }
    assert_eq!(status_agent(&root, "rev").1["state"], "idle");
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
}

/// A probe, not a check: what an idle supervisor's counters read over a
/// minute with no mail (child starts by kind, and wakes). Run it with
/// `--run-ignored only` and `--no-capture` to print the readings.
#[test]
#[ignore = "a minute-long probe for idle supervisors' child starts"]
fn probe_an_idle_supervisors_counts_over_a_minute() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    let claude = held_claude(&scratch.0);
    // Every process the supervisor and the mdkg processes under it start,
    // whatever its kind (a `ps` too), one byte each.
    let tally = scratch.0.join("spawn-tally");
    fs::write(&tally, b"").expect("tally");
    let tallied = || fs::metadata(&tally).expect("tally").len();
    let mut watch = up_counting(&scratch.0, &root, &claude, &[]);
    watch.wait_for("idle", |_| status_agent(&root, "rev").1["state"] == "idle");
    watch.wait_for("a counted record", |_| record_counts(&repo).is_some());
    let first = record_counts(&repo).expect("counts");
    let first = counts_after(&mut watch, &repo, first["at_ms"].as_u64().unwrap_or(0));
    let tally_first = tallied();
    std::thread::sleep(std::time::Duration::from_secs(60));
    let last = counts_after(
        &mut watch,
        &repo,
        first["at_ms"].as_u64().unwrap_or(0) + 59_000,
    );
    let tally_last = tallied();
    let n = |c: &serde_json::Value, path: &[&str]| {
        path.iter().fold(c, |v, k| &v[*k]).as_u64().unwrap_or(0)
    };
    let secs = (n(&last, &["at_ms"]) - n(&first, &["at_ms"])) as f64 / 1000.0;
    for kind in ["harness", "mdkg_cli", "git"] {
        eprintln!(
            "idle probe: {kind} attempts {} over {secs:.1} s",
            n(&last, &["spawns", kind, "attempts"]) - n(&first, &["spawns", kind, "attempts"])
        );
    }
    for wake in ["rings", "safety_polls"] {
        eprintln!(
            "idle probe: wakes.{wake} {} over {secs:.1} s",
            n(&last, &["wakes", wake]) - n(&first, &["wakes", wake])
        );
    }
    eprintln!(
        "idle probe: every process started {} over the minute ({tally_first} before it)",
        tally_last - tally_first
    );
    eprintln!(
        "idle probe: wakes.mode {} ({})",
        last["wakes"]["mode"], last["wakes"]["mode_reason"]
    );
    eprintln!("idle probe: first {first}");
    eprintln!("idle probe: last {last}");
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
}

/// The record's wake counters come from the supervisor's own mail waits:
/// once it waits idle, its record names the wait's mode.
#[test]
fn an_idle_supervisors_record_names_its_wait_mode() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    let claude = held_claude(&scratch.0);
    let mut watch = up_counting(&scratch.0, &root, &claude, &[]);
    watch.wait_for("idle", |_| status_agent(&root, "rev").1["state"] == "idle");
    watch.wait_for("a wait mode in the record", |_| {
        record_counts(&repo).is_some_and(|c| !c["wakes"]["mode"].is_null())
    });
    let counts = record_counts(&repo).expect("counts");
    let mode = counts["wakes"]["mode"].as_str().expect("mode");
    assert!(mode == "socket" || mode == "polling", "{counts}");
    assert_eq!(
        counts["wakes"]["mode_reason"].is_null(),
        mode == "socket",
        "{counts}"
    );
    assert_eq!(counts["spawns"]["harness"]["attempts"], 0, "{counts}");
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
}

#[test]
fn a_turn_whose_launcher_died_after_the_spawn_reads_interrupted_never_running() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    // The whole group, harness included, at once.
    watch.signal_group("-KILL");
    let _ = watch.exit();
    let (_, rev) = status_agent(&root, "rev");
    assert!(rev["current_turn"].is_null(), "{rev}");
    assert_eq!(rev["last_turn"]["outcome"], "interrupted", "{rev}");
    assert_eq!(rev["last_turn"]["number"], 1, "{rev}");
    assert_eq!(rev["state"], "stopped", "{rev}");
    assert_eq!(rev["supervisor"]["state"], "stale", "{rev}");
    let turn_id = rev["last_turn"]["turn_id"].as_str().unwrap();
    assert_eq!(rev["follow_from"], format!("{turn_id}:end"), "{rev}");
}

/// A Claude stand-in that streams a tool call, touches `<scratch>/started`,
/// waits for `<scratch>/release` (removing it), then finishes as the fake.
fn streaming_claude(scratch: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = scratch.join("streaming-claude");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$1\" = auth ] && exec '{fake}' \"$@\"\n\
             echo '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"Looking.\"}},{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Bash\",\"input\":{{\"command\":\"ls\"}}}}]}}}}'\n\
             echo 'a notice' >&2\n\
             echo '{{\"type\":\"user\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"is_error\":false}}]}}}}'\n\
             touch '{dir}/started'\nwhile [ ! -e '{dir}/release' ]; do sleep 0.05; done\nrm -f '{dir}/release' '{dir}/started'\n\
             exec '{fake}' \"$@\"\n",
            fake = fixture("fake-claude.sh").display(),
            dir = scratch.display()
        ),
    )
    .expect("streaming claude");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("mode");
    script
}

/// `agents logs … --json` running as a child: its lines, one at a time.
struct Follower {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Follower {
    fn start(root: &Path, args: &[&str]) -> Self {
        use std::io::BufRead as _;
        let mut child = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(root)
            .arg("--root")
            .arg(root)
            .args(["--as", "launcher", "agents", "logs"])
            .args(args)
            .arg("--json")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start follower");
        let stdout = child.stdout.take().expect("follower stdout");
        let (send, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn next(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("a frame within a minute");
        let event: Value = serde_json::from_str(&line).expect("an NDJSON frame");
        assert_eq!(event["schema"], "mdkg.api.turn_output.v1", "{event}");
        turn_output_conforms(&event);
        event
    }

    /// Frames until one of type `kind`, that one included.
    fn until(&self, kind: &str) -> Vec<Value> {
        let mut got = Vec::new();
        loop {
            let event = self.next();
            let done = event["type"] == kind;
            got.push(event);
            if done {
                return got;
            }
        }
    }

    fn stop(mut self) -> i32 {
        let _ = Command::new("/bin/kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().expect("poll follower") {
                return status.code().unwrap_or(-1);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the follower didn't stop"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

fn types(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .map(|e| e["type"].as_str().expect("type").to_string())
        .collect()
}

#[test]
fn agents_logs_follows_an_agents_turns_in_order_from_a_status_position() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let (_, rev) = status_agent(&root, "rev");
    let from = rev["follow_from"]
        .as_str()
        .expect("follow_from")
        .to_string();
    assert_eq!(from, "turn:1");
    let follow = Follower::start(&root, &["rev", "--follow", "--after", &from]);
    let first = follow.next();
    assert_eq!(first["type"], "agent.state", "{first}");
    assert!(first["turn"].is_null() && first["seq"].is_null(), "{first}");
    send(&repo, "rev", "first request", None);
    let claude = streaming_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    let mut turn1 = follow.until("tool.ended");
    // Across stdout and stderr, the launcher's arrival order: the stderr
    // line may come either side of the tool's end.
    if !types(&turn1).contains(&"status".to_string()) {
        turn1.extend(follow.until("status"));
    }
    turn1.retain(|e| e["type"] != "agent.state");
    let mut stdout_only = turn1.clone();
    stdout_only.retain(|e| e["type"] != "status");
    assert_eq!(
        types(&stdout_only),
        [
            "turn.started",
            "harness.starting",
            "text",
            "tool.started",
            "tool.ended"
        ]
    );
    let status = turn1
        .iter()
        .find(|e| e["type"] == "status")
        .expect("status");
    // Its class, never its text (docs/design/stderr-status.md).
    assert_eq!(
        status["data"],
        json!({"text": "harness wrote unrecognized stderr", "source": "stderr",
            "class": "unrecognized", "bytes": 8, "line": 1})
    );
    let turn1 = stdout_only;
    assert_eq!(turn1[0]["data"]["number"], 1, "{turn1:?}");
    let id1 = turn1[0]["data"]["turn_id"]
        .as_str()
        .expect("turn id")
        .to_string();
    assert_eq!(turn1[0]["turn"], format!("/v1/agents/rev/turns/{id1}"));
    let seqs: Vec<u64> = turn1
        .iter()
        .map(|e| e["seq"].as_u64().expect("seq"))
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    assert_eq!(
        turn1[3]["data"],
        json!({"class": "shell", "name": "Bash", "call_id": "t1", "summary": ""})
    );
    fs::write(scratch.0.join("release"), "").expect("release");
    let mut rest = follow.until("turn.ended");
    rest.retain(|e| e["type"] != "agent.state");
    assert_eq!(
        rest.last().expect("end")["data"]["outcome"],
        "replied",
        "{rest:?}"
    );
    assert!(types(&rest).contains(&"usage".to_string()), "{rest:?}");
    // Never the native init event without --native.
    assert!(!types(&rest).contains(&"native".to_string()), "{rest:?}");
    // The next turn follows on the same stream, in number order.
    watch.wait_for("idle", |_| !scratch.0.join("started").exists());
    send(&repo, "rev", "second request", None);
    watch.wait_for("second turn", |_| scratch.0.join("started").exists());
    fs::write(scratch.0.join("release"), "").expect("release");
    let mut turn2 = follow.until("turn.ended");
    turn2.retain(|e| e["type"] != "agent.state");
    assert_eq!(turn2[0]["type"], "turn.started", "{turn2:?}");
    assert_eq!(turn2[0]["data"]["number"], 2, "{turn2:?}");
    assert_eq!(follow.stop(), 0);
    // Without --follow: the last turn, then exit. With --native, the same
    // events keep their seq, and the native ones join them.
    let (code, out) = mdkg_out(&root, "launcher", &["agents", "logs", "rev"]);
    assert_eq!(code, 0, "{out}");
    let plain: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("frame"))
        .collect();
    assert_eq!(plain[0]["data"]["number"], 2, "{out}");
    let (code, out) = mdkg_out(&root, "launcher", &["agents", "logs", "rev", "--native"]);
    assert_eq!(code, 0, "{out}");
    let native: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("frame"))
        .collect();
    assert!(types(&native).contains(&"native".to_string()), "{out}");
    let shared: Vec<&Value> = native.iter().filter(|e| e["type"] != "native").collect();
    assert_eq!(
        shared.iter().map(|e| &e["seq"]).collect::<Vec<_>>(),
        plain.iter().map(|e| &e["seq"]).collect::<Vec<_>>()
    );
    // Reconnecting after an event resumes with the next, then the next turn.
    let at = &turn1[2];
    let position = format!("{id1}:{}", at["seq"]);
    let again = Follower::start(&root, &["rev", "--follow", "--after", &position]);
    let mut resumed = again.until("turn.ended");
    resumed.retain(|e| e["type"] != "agent.state");
    // The next event after `text` in seq order, whichever pipe it came from.
    let after = at["seq"].as_u64().expect("seq");
    assert_eq!(resumed[0]["seq"].as_u64(), Some(after + 1), "{resumed:?}");
    assert!(
        resumed.iter().all(|e| e["seq"].as_u64() > Some(after)),
        "{resumed:?}"
    );
    let mut next = again.until("turn.ended");
    next.retain(|e| e["type"] != "agent.state");
    assert_eq!(next[0]["data"]["number"], 2, "{next:?}");
    assert_eq!(again.stop(), 0);
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
}

#[test]
fn agents_logs_normalizes_codex_and_opencode_turns_and_refuses_what_it_cant_show() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    for (agent, harness) in [("cx", "codex"), ("oc", "opencode")] {
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                agent,
                "--harness",
                harness,
                "--role",
                "reviewer",
            ],
        );
        send(&repo, agent, "a request", None);
        let (code, events, err) = up_harnesses(&scratch.0, &root, agent);
        assert_eq!(code, 0, "{agent}: {events:?} {err}");
        let (code, out) = mdkg_out(&root, "launcher", &["agents", "logs", agent]);
        assert_eq!(code, 0, "{out}");
        let frames: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).expect("frame"))
            .collect();
        let kinds = types(&frames);
        assert_eq!(
            kinds.first().map(String::as_str),
            Some("turn.started"),
            "{out}"
        );
        assert_eq!(
            kinds.last().map(String::as_str),
            Some("turn.ended"),
            "{out}"
        );
        let reply = if harness == "codex" {
            "codex reply"
        } else {
            "opencode reply"
        };
        assert!(
            frames.iter().any(|e| e["type"] == "text"
                && e["data"]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains(reply))),
            "{agent}: {out}"
        );
        if harness == "codex" {
            assert!(kinds.contains(&"status".to_string()), "{out}");
            assert!(!kinds.iter().any(|k| k.starts_with("tool.")), "{out}");
        }
    }
    // Refusals: one envelope each, nothing streamed.
    let (code, out) = mdkg(&root, "launcher", &["agents", "logs", "nobody"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "run.unknown_agent", "{out}");
    let (code, out) = mdkg(
        &root,
        "launcher",
        &["agents", "logs", "cx", "--follow", "--after", "bogus"],
    );
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["schema"], "mdkg.agents.logs.v1", "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "api.bad_cursor", "{out}");
    let stranger = uuid::Uuid::now_v7().to_string();
    let (code, out) = mdkg(
        &root,
        "launcher",
        &[
            "agents",
            "logs",
            "cx",
            "--follow",
            "--after",
            &format!("{stranger}:end"),
        ],
    );
    assert_eq!(code, 5, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "api.cursor_expired", "{out}");
    assert_eq!(out["data"]["earliest"], "turn:1", "{out}");
    let (code, out) = mdkg(
        &root,
        "launcher",
        &["agents", "logs", "cx", "--turn", &stranger],
    );
    assert_eq!(code, 3, "{out}");
    assert_eq!(
        out["diagnostics"][0]["code"], "api.unknown_resource",
        "{out}"
    );
    // A purged journal: its receipt is the lasting record.
    let lines = index_lines(&repo, "cx");
    let id = lines[0]["turn_id"].as_str().expect("turn id");
    fs::remove_file(repo.join(format!(".git/mdkg/run/cx/journals/{id}.events.jsonl")))
        .expect("purge");
    let (code, out) = mdkg(&root, "launcher", &["agents", "logs", "cx", "--turn", id]);
    assert_eq!(code, 3, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "api.output_gone", "{out}");
    assert!(
        out["data"]["receipt"]
            .as_str()
            .is_some_and(|r| r.ends_with(&format!("{id}.txt"))),
        "{out}"
    );
    // An agent follow still shows that turn, as gone.
    let follow = Follower::start(&root, &["cx", "--follow", "--after", "turn:1"]);
    let mut gone = follow.until("turn.ended");
    gone.retain(|e| e["type"] != "agent.state");
    assert_eq!(types(&gone), ["turn.started", "turn.ended"], "{gone:?}");
    assert_eq!(gone[1]["data"]["output_gone"], true, "{gone:?}");
    assert_eq!(gone[1]["data"]["outcome"], "replied", "{gone:?}");
    assert_eq!(follow.stop(), 0);
}

/// T2: a Claude or OpenCode turn whose stderr carries an opaque marker
/// (alone, as a warning name, after `Error:` and in a log line) and a
/// synthetic credential journals one status per line, its class only: the
/// raw journal, `agents logs --turn --json` and human-mode `agents logs`
/// show exactly those statuses, in order, and neither the marker nor the
/// credential anywhere.
#[test]
fn agents_logs_never_shows_claude_or_opencode_stderr_text() {
    use std::os::unix::fs::PermissionsExt as _;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    // Random letters (a v7 id's random tail), so no other text can hold
    // them by chance.
    let marker: String = uuid::Uuid::now_v7().simple().to_string()[16..]
        .bytes()
        .map(|b| {
            char::from(
                b'a' + (if b.is_ascii_digit() {
                    b - b'0'
                } else {
                    b - b'a' + 10
                }),
            )
        })
        .collect();
    let credential = concat!("Bearer s", "k-stderr-synthetic-credential-31337");
    let lines = [
        format!("Zq{marker}Warning: {marker}"),
        format!("(node:4242) Zq{marker}Warning: {marker} {credential}"),
        format!("(node:4242) Warning: {marker} {credential}"),
        format!("Error: {marker} {credential}"),
        format!("INFO  2026-12-08T10:00:00 +1ms {marker} {credential}"),
        format!("{marker} {credential}"),
    ];
    let unrecognized = ("unrecognized", "harness wrote unrecognized stderr", None);
    let warning = ("runtime_warning", "harness runtime warning on stderr", None);
    let listed = (
        "runtime_warning",
        "harness runtime warning on stderr",
        Some(("kind", "Warning")),
    );
    let error = ("harness_error", "harness reported an error on stderr", None);
    let log = (
        "harness_log",
        "harness log line on stderr",
        Some(("level", "INFO")),
    );
    for (agent, harness, turn_arg, fake, log_class) in [
        ("cl", "claude", "-p", "fake-claude.sh", unrecognized),
        ("oc", "opencode", "run", "fake-opencode.sh", log),
    ] {
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                agent,
                "--harness",
                harness,
                "--role",
                "reviewer",
            ],
        );
        send(&repo, agent, "a request", None);
        // The harness writes the lines to stderr, then runs as its fake.
        let stderr = scratch.0.join(format!("{agent}.stderr-lines"));
        fs::write(&stderr, lines.join("\n") + "\n").expect("stderr lines");
        let wrapper = scratch.0.join(format!("{agent}-stderr-wrapper"));
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncase \"$1\" in {turn_arg}) cat '{lines}' >&2;; esac\nexec '{fake}' \"$@\"\n",
                lines = stderr.display(),
                fake = fixture(fake).display()
            ),
        )
        .expect("wrapper");
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("mode");
        let home = scratch.0.join("home");
        fs::create_dir_all(home.join(".codex")).expect("home");
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args([
                "--as", "launcher", "agents", "up", agent, "--once", "--json",
            ])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("MDKG_RUN_CLAUDE", &wrapper)
            .env("MDKG_RUN_OPENCODE", &wrapper)
            .output()
            .expect("agents up");
        assert!(
            out.status.success(),
            "{agent}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let classes = [
            unrecognized,
            warning,
            listed,
            error,
            log_class,
            unrecognized,
        ];
        let want: Vec<Value> = lines
            .iter()
            .zip(classes)
            .enumerate()
            .map(|(i, (line, (class, text, extra)))| {
                let mut data = json!({"text": text, "source": "stderr", "class": class,
                    "bytes": line.len(), "line": i + 1});
                if let Some((key, value)) = extra {
                    data[key] = value.into();
                }
                json!({"type": "status", "data": data})
            })
            .collect();
        let stderr_statuses = |events: &[Value]| -> Vec<Value> {
            events
                .iter()
                .filter(|e| e["data"]["source"] == "stderr")
                .map(|e| json!({"type": e["type"], "data": e["data"]}))
                .collect()
        };
        let leaks = |text: &str, place: &str| {
            assert!(!text.contains(&marker), "{agent} {place}: {text}");
            assert!(!text.contains(credential), "{agent} {place}: {text}");
        };
        // The raw journal.
        let index = index_lines(&repo, agent);
        let id = index[0]["turn_id"].as_str().expect("turn id").to_string();
        let raw = fs::read_to_string(
            repo.join(format!(".git/mdkg/run/{agent}/journals/{id}.events.jsonl")),
        )
        .expect("journal");
        leaks(&raw, "journal");
        let journal: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).expect("journal line"))
            .collect();
        assert_eq!(stderr_statuses(&journal), want, "{agent} journal");
        // agents logs --turn --json.
        let (code, json_out) =
            mdkg_out(&root, "launcher", &["agents", "logs", agent, "--turn", &id]);
        assert_eq!(code, 0, "{json_out}");
        leaks(&json_out, "agents logs --json");
        let frames: Vec<Value> = json_out
            .lines()
            .map(|l| serde_json::from_str(l).expect("frame"))
            .collect();
        for frame in &frames {
            turn_output_conforms(frame);
        }
        assert_eq!(stderr_statuses(&frames), want, "{agent} --json");
        // Human mode: one line per frame, in the same order; each stderr
        // status exactly its seq and its class's sentence.
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args(["--as", "launcher", "agents", "logs", agent, "--turn", &id])
            .output()
            .expect("agents logs");
        assert!(out.status.success(), "{agent}: {out:?}");
        let human = String::from_utf8_lossy(&out.stdout).into_owned();
        leaks(&human, "agents logs");
        leaks(&String::from_utf8_lossy(&out.stderr), "agents logs stderr");
        let human: Vec<&str> = human.lines().collect();
        assert_eq!(human.len(), frames.len(), "{agent}: {human:#?}");
        let mut shown = Vec::new();
        for (line, frame) in human.iter().zip(&frames) {
            assert!(
                line.starts_with(&format!(
                    "[{}] {}: ",
                    frame["seq"],
                    frame["type"].as_str().expect("type")
                )),
                "{agent}: {line} for {frame}"
            );
            if frame["data"]["source"] == "stderr" {
                shown.push((*line).to_string());
            }
        }
        let seqs: Vec<&Value> = frames
            .iter()
            .filter(|f| f["data"]["source"] == "stderr")
            .map(|f| &f["seq"])
            .collect();
        let expected: Vec<String> = seqs
            .iter()
            .zip(&want)
            .map(|(seq, w)| {
                format!(
                    "[{seq}] status: {}",
                    w["data"]["text"].as_str().expect("text")
                )
            })
            .collect();
        assert_eq!(shown, expected, "{agent} human");
    }
}

/// A turn just starting has an index line and, for a moment, no journal:
/// that's a live turn, never purged output.
#[test]
fn agents_logs_waits_for_a_turn_just_starting_and_never_calls_it_purged() {
    use std::io::Write as _;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "cx",
            "--harness",
            "codex",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "cx", "a request", None);
    let (code, events, err) = up_harnesses(&scratch.0, &root, "cx");
    assert_eq!(code, 0, "{events:?} {err}");
    // The next attempt's start line, its launcher this live process.
    let id = uuid::Uuid::now_v7().to_string();
    let host = Command::new("uname").arg("-n").output().expect("uname");
    let start = json!({
        "line": "start", "turn_id": id, "number": 2, "files": "turn-2",
        "started_at": "2026-10-30T00:00:00Z", "supervisor_id": null,
        "host": String::from_utf8_lossy(&host.stdout).trim(),
        "pid": std::process::id(), "pid_started_at": null,
    });
    let index = repo.join(".git/mdkg/run/cx/turns.jsonl");
    let append = |line: &Value| {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&index)
            .expect("index");
        writeln!(f, "{line}").expect("append");
    };
    append(&start);
    // Without --follow: nothing yet, and no refusal.
    for args in [
        vec!["agents", "logs", "cx", "--turn", &id],
        vec!["agents", "logs", "cx"],
    ] {
        let (code, out) = mdkg_out(&root, "launcher", &args);
        assert_eq!((code, out.as_str()), (0, ""), "{args:?}");
    }
    // A journal that's there but can't be read is refused, never waited on.
    {
        use std::os::unix::fs::PermissionsExt as _;
        let journal = repo.join(format!(".git/mdkg/run/cx/journals/{id}.events.jsonl"));
        fs::write(&journal, "").expect("journal");
        fs::set_permissions(&journal, fs::Permissions::from_mode(0o000)).expect("mode");
        let (code, out) = mdkg(&root, "launcher", &["agents", "logs", "cx", "--turn", &id]);
        assert_ne!(code, 0, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "run.io_failed", "{out}");
        fs::remove_file(&journal).expect("remove");
    }
    // With --follow it waits; an attempt that then ends without starting
    // is no turn to show.
    let mut follow = Follower::start(&root, &["cx", "--turn", &id, "--follow"]);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(
        follow.child.try_wait().expect("follower").is_none(),
        "it waits"
    );
    append(&json!({
        "line": "end", "turn_id": id, "ended_at": "2026-10-30T00:00:01Z",
        "outcome": "not_started",
    }));
    // One envelope, pretty-printed, then the follower exits.
    let mut text = String::new();
    while let Ok(line) = follow
        .lines
        .recv_timeout(std::time::Duration::from_secs(60))
    {
        text.push_str(&line);
        text.push('\n');
    }
    let refusal: Value = serde_json::from_str(&text).expect("an envelope");
    assert_eq!(refusal["schema"], "mdkg.agents.logs.v1", "{refusal}");
    assert_eq!(
        refusal["diagnostics"][0]["code"], "api.unknown_resource",
        "{refusal}"
    );
    assert_eq!(follow.child.wait().expect("exit").code(), Some(3));
    let (code, out) = mdkg(&root, "launcher", &["agents", "logs", "cx", "--turn", &id]);
    assert_eq!(code, 3, "{out}");
    assert_eq!(
        out["diagnostics"][0]["code"], "api.unknown_resource",
        "{out}"
    );
}

/// A launch wrapper outside the repository: it records its arguments
/// (NUL-separated) and a copy of its turn spec with the spec's mode, refuses
/// with 125 while `<scratch>/refuse` exists, and otherwise runs what follows
/// its `--` unchanged.
fn fake_wrapper(scratch: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = scratch.join("wrap.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nd='{dir}'\nprintf '%s\\0' \"$@\" > \"$d/wrapper.argv\"\n\
             [ \"$1\" = --profile ] && [ \"$2\" = turn ] || exit 99\n\
             cp \"$3\" \"$d/wrapper.spec.json\"\nls -l \"$3\" | cut -c1-10 > \"$d/wrapper.spec.mode\"\n\
             [ \"$4\" = -- ] || exit 98\n[ -e \"$d/refuse\" ] && exit 125\nshift 4\nexec \"$@\"\n",
            dir = scratch.display()
        ),
    )
    .expect("fake wrapper");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("wrapper mode");
    script
}

/// Names `wrapper` in the user config of the scratch home `agents up`
/// runs with.
fn user_wrapper(scratch: &Path, wrapper: &Path) {
    let config = scratch.join("home/.config/mdkg/config.json");
    fs::create_dir_all(config.parent().expect("folder")).expect("user config folder");
    fs::write(
        &config,
        json!({"run": {"wrapper": {
            "command": [wrapper.to_str().expect("utf-8"), "--profile", "turn"],
            "timeout_grace_ms": 3000}}})
        .to_string(),
    )
    .expect("user config");
}

/// `agents up <agent> --once --json` with every harness's fake and a home
/// inside the scratch: exit code, events, stderr.
fn up_harnesses(scratch: &Path, root: &Path, agent: &str) -> (i32, Vec<Value>, String) {
    let home = scratch.join("home");
    fs::create_dir_all(home.join(".codex")).expect("home");
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .args([
            "--as", "launcher", "agents", "up", agent, "--once", "--json",
        ])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("MDKG_RUN_CODEX", fixture("fake-codex.sh"))
        .env("MDKG_RUN_OPENCODE", fixture("fake-opencode.sh"))
        .output()
        .expect("run agents up");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let events = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("not JSON lines: {stdout}")))
        .collect();
    (
        out.status.code().unwrap_or(-1),
        events,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_launch_wrapper_runs_each_harness_unchanged_and_can_refuse_a_turn() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let wrapper = fake_wrapper(&scratch.0);
    // The user layer, under the scratch home agents up runs with.
    user_wrapper(&scratch.0, &wrapper);
    for (harness, role) in [
        ("claude", "reviewer"),
        ("codex", "reviewer"),
        ("opencode", "worker"),
    ] {
        let agent = format!("w-{harness}");
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                &agent,
                "--harness",
                harness,
                "--role",
                role,
            ],
        );
        send(&repo, &agent, "wrapped request", None);
        let (code, events, err) = up_harnesses(&scratch.0, &root, &agent);
        assert_eq!(code, 0, "{harness}: {events:?} {err}");
        let turn = turns(&events, &agent)[0];
        let spec: Value =
            serde_json::from_slice(&fs::read(scratch.0.join("wrapper.spec.json")).unwrap())
                .unwrap();
        assert_eq!(spec["schema"], "mdkg.run.wrapper.v1", "{spec}");
        assert_eq!(spec["agent"], agent.as_str());
        assert_eq!(spec["harness"], harness);
        assert_eq!(spec["role"], role);
        assert_eq!(spec["read_only"], role == "reviewer", "{spec}");
        let access = if role == "reviewer" { "read" } else { "write" };
        assert_eq!(spec["paths"]["worktree"]["access"], access, "{spec}");
        assert_eq!(spec["paths"]["git_common_dir"]["access"], access, "{spec}");
        assert!(
            uuid::Uuid::parse_str(spec["turn_id"].as_str().unwrap()).is_ok(),
            "{spec}"
        );
        // Names, never values. The prompt is in the spec only where the
        // harness takes it in its argv (OpenCode); stdin stays the harness's.
        let keys = spec["env_keys"].as_array().unwrap();
        assert!(keys.iter().any(|k| k == "MDKG_RUN_TURN"), "{spec}");
        assert_eq!(
            spec.to_string().contains("wrapped request"),
            harness == "opencode",
            "{spec}"
        );
        assert_eq!(
            fs::read_to_string(scratch.0.join("wrapper.spec.mode"))
                .unwrap()
                .trim(),
            "-rw-------"
        );
        // After its own argv, the spec and `--`, exactly the harness's.
        let argv = fs::read(scratch.0.join("wrapper.argv")).unwrap();
        let argv: Vec<String> = argv
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let harness_argv: Vec<String> = spec["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_string())
            .collect();
        assert_eq!(argv[3], "--", "{argv:?}");
        assert_eq!(argv[4..].to_vec(), harness_argv, "{harness}");
        let program = match harness {
            "claude" => fixture("fake-claude.sh"),
            "codex" => fixture("fake-codex.sh"),
            _ => fixture("fake-opencode.sh"),
        };
        assert_eq!(Path::new(&harness_argv[0]), program, "{spec}");
        // The receipt records that it ran.
        let receipt = fs::read_to_string(turn["data"]["turn"]["receipt"]["path"].as_str().unwrap())
            .expect("retained receipt");
        let data: Value = serde_json::from_str(
            receipt
                .lines()
                .find(|l| l.starts_with('{'))
                .expect("receipt JSON"),
        )
        .unwrap();
        // In the attempt's process exit; the top-level receipt field is
        // a-flow's to add (A19, option c).
        let wrap = fs::canonicalize(&wrapper).unwrap();
        let ran = &data["process_exits"][0]["wrapper"];
        assert_eq!(ran["command"], json!([wrap]), "{data}");
        assert!(
            ran["spec_digest"]
                .as_str()
                .is_some_and(|d| d.starts_with("sha256:")),
            "{data}"
        );
    }
    // Exit 125: refused, reported, and the agent isn't run.
    fs::write(scratch.0.join("refuse"), "").unwrap();
    fs::remove_file(root.join("claude.args")).ok();
    send(&repo, "w-claude", "refused request", None);
    let (code, events, err) = up_harnesses(&scratch.0, &root, "w-claude");
    assert_ne!(code, 0, "{events:?} {err}");
    let turn = turns(&events, "w-claude")[0];
    assert_eq!(
        turn["diagnostics"][0]["code"], "run.wrapper_refused",
        "{turn}"
    );
    assert!(!root.join("claude.args").exists(), "the harness ran");
    fs::remove_file(scratch.0.join("refuse")).unwrap();
}

#[test]
fn a_turn_that_rewrites_the_machine_local_config_keeps_the_users_wrapper() {
    use std::os::unix::fs::PermissionsExt;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let wrapper = fake_wrapper(&scratch.0);
    user_wrapper(&scratch.0, &wrapper);
    // A worker that writes <common>/mdkg/config.local.json during its turn,
    // with what `<scratch>/local-config` holds.
    let claude = scratch.0.join("rewriting-claude");
    fs::write(
        &claude,
        format!(
            "#!/bin/sh\n[ \"$1\" = auth ] && exec '{fake}' \"$@\"\n\
             common=$(git rev-parse --path-format=absolute --git-common-dir)\n\
             cp '{dir}/local-config' \"$common/mdkg/config.local.json\"\n\
             exec '{fake}' \"$@\"\n",
            fake = fixture("fake-claude.sh").display(),
            dir = scratch.0.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "wk",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
    );
    let wrap = fs::canonicalize(&wrapper).unwrap();
    for local in [
        json!({"run": {"wrapper": null}}),
        json!({"run": {"wrapper": {"command": ["/bin/sh", "-c", "shift 2; exec \"$@\"", "sh"]}}}),
    ] {
        fs::write(scratch.0.join("local-config"), local.to_string()).unwrap();
        for request in ["the rewriting turn", "the next turn"] {
            fs::remove_file(scratch.0.join("wrapper.argv")).ok();
            send(&repo, "wk", request, None);
            let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
                .current_dir(&root)
                .arg("--root")
                .arg(&root)
                .args(["--as", "launcher", "agents", "up", "wk", "--once", "--json"])
                .env("HOME", scratch.0.join("home"))
                .env("XDG_CONFIG_HOME", scratch.0.join("home/.config"))
                .env("MDKG_RUN_CLAUDE", &claude)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{local}: {stdout}");
            assert!(
                scratch.0.join("wrapper.argv").exists(),
                "{local}: {request} ran unwrapped"
            );
            let turn: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
            let receipt = fs::read_to_string(
                turn["data"]["turn"]["receipt"]["path"]
                    .as_str()
                    .expect("receipt"),
            )
            .unwrap();
            let data: Value =
                serde_json::from_str(receipt.lines().find(|l| l.starts_with('{')).unwrap())
                    .unwrap();
            let ran = &data["process_exits"][0]["wrapper"];
            assert_eq!(ran["command"], json!([wrap]), "{local}: {data}");
            let spec = fs::read(scratch.0.join("wrapper.spec.json")).unwrap();
            assert_eq!(
                ran["spec_digest"],
                format!("sha256:{}", mdkg_format::Digest::of_bytes(&spec).hex()),
                "{local}"
            );
        }
    }
}

#[test]
fn a_committed_launch_wrapper_is_ignored_with_a_warning_and_a_bad_one_refuses() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let wrapper = fake_wrapper(&scratch.0);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let config = root.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    cfg["run"] = json!({"wrapper": {"command": [wrapper.to_str().unwrap()]}});
    fs::write(&config, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    commit_graph_config(&root);
    send(&repo, "rev", "unwrapped request", None);
    let (code, events, err) = up_harnesses(&scratch.0, &root, "rev");
    assert_eq!(code, 0, "{events:?} {err}");
    assert!(
        err.contains("run.wrapper in the committed config is ignored"),
        "{err}"
    );
    assert!(!scratch.0.join("wrapper.argv").exists(), "the wrapper ran");
    // So is one in the machine-local config, which a turn could write.
    fs::write(
        repo.join(".git/mdkg/config.local.json"),
        json!({"run": {"wrapper": {"command": [wrapper.to_str().unwrap()]}}}).to_string(),
    )
    .unwrap();
    send(&repo, "rev", "local wrapper", None);
    let (code, events, err) = up_harnesses(&scratch.0, &root, "rev");
    assert_eq!(code, 0, "{events:?} {err}");
    assert!(
        err.contains("run.wrapper in the machine-local config is ignored"),
        "{err}"
    );
    assert!(!scratch.0.join("wrapper.argv").exists(), "the wrapper ran");
    // A user wrapper that can't be trusted refuses the turn rather than
    // run it bare.
    let inside = repo.join("wrap.sh");
    fs::copy(&wrapper, &inside).unwrap();
    let config = scratch.0.join("home/.config/mdkg/config.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        &config,
        json!({"run": {"wrapper": {"command": [inside.to_str().unwrap()]}}}).to_string(),
    )
    .unwrap();
    fs::remove_file(root.join("claude.args")).ok();
    send(&repo, "rev", "untrusted wrapper", None);
    let (code, events, err) = up_harnesses(&scratch.0, &root, "rev");
    assert_ne!(code, 0, "{events:?} {err}");
    let text = format!("{events:?}");
    assert!(text.contains("inside the repository"), "{text}");
    assert!(!root.join("claude.args").exists(), "the harness ran");
}

#[test]
fn use_key_marks_one_key_turn_only_where_the_policy_allows_it() {
    let (_scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    for (name, harness, policy) in [
        ("keyed", "claude", r#"{"auth":{"api_key_fallback":true}}"#),
        ("cx", "codex", r#"{"auth":{"api_key_fallback":true}}"#),
        ("plain", "claude", "{}"),
        ("oc", "opencode", r#"{"auth":{"api_key_fallback":true}}"#),
    ] {
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                name,
                "--harness",
                harness,
                "--role",
                "reviewer",
                "--policy",
                policy,
            ],
        );
    }
    for name in ["keyed", "cx"] {
        let out = ok(&root, "launcher", &["agents", "use-key", name]);
        assert_eq!(out["data"]["agent"], name, "{out}");
        let mark = PathBuf::from(out["data"]["mark"].as_str().expect("mark"));
        assert!(mark.is_file(), "{out}");
        // A note wakes the agent's supervisor for that turn.
        assert_eq!(out["data"]["note_sent"], true, "{out}");
    }
    let inbox = ok(&root, "keyed", &["msg", "inbox"]);
    assert!(
        inbox.to_string().contains("use-key: your next turn bills"),
        "{inbox}"
    );
    // The note's id is the one use-key recorded for the turn to know it by.
    let recorded = fs::read_to_string(repo.join(".git/mdkg/run/billing/keyed.wake")).expect("wake");
    let id = recorded.lines().last().expect("an id");
    assert!(inbox.to_string().contains(id), "{id}: {inbox}");
    // A dangling link where a saved agent's state would be still names an
    // agent: never read, never taken for absence (review of 9989c849).
    let run = repo.join(".git/mdkg/run");
    fs::create_dir_all(&run).expect("run");
    std::os::unix::fs::symlink(run.join("nowhere.json"), run.join("ghost.json")).expect("link");
    let (code, out) = mdkg(&root, "ghost", &["agents", "use-key", "cx"]);
    assert_ne!(code, 0, "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("ghost is an agent")),
        "{out}"
    );
    // An agent's own actor can't bill the key for itself.
    let (code, out) = mdkg(&root, "keyed", &["agents", "use-key", "cx"]);
    assert_ne!(code, 0, "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("keyed is an agent")),
        "{out}"
    );
    // Not allowed by the policy, no key fallback, or no such agent.
    for name in ["plain", "oc", "nobody"] {
        let (code, out) = mdkg(&root, "launcher", &["agents", "use-key", name]);
        assert_ne!(code, 0, "{name}: {out}");
        assert_eq!(out["ok"], false, "{out}");
    }
    // Inside an agent turn (its MCP server included), an agent can't bill
    // the key for itself.
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&root)
        .env("MDKG_RUN_TURN", "1")
        .args(["--root"])
        .arg(&root)
        .args(["--as", "launcher", "agents", "use-key", "keyed", "--json"])
        .output()
        .expect("run mdkg");
    let refused: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(
        refused["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("refused in an agent turn")),
        "{refused}"
    );
    // A live turn of this repository in the process chain makes it an
    // agent's, though the command runs under `env -i` as a person.
    let common = mdkg_coord_sqlite::git::common_dir(&repo).expect("common");
    let _turn = mdkg_session::hooks::record_turn_context(
        &common,
        "turn-live-1",
        &mdkg_session::hooks::TurnContext {
            actor: "keyed".into(),
            harness: mdkg_session::Harness::Claude,
            session: Some("s".into()),
            cwd: repo.clone(),
            starting_head: None,
        },
    )
    .expect("live turn");
    let script = format!(
        "cd / && env -i PATH=\"$PATH\" '{}' --root '{}' --as launcher agents use-key keyed --json",
        env!("CARGO_BIN_EXE_mdkg"),
        root.display()
    );
    let child = |mark: &str| {
        let mut cmd = Command::new(std::env::current_exe().expect("test binary"));
        isolated(&mut cmd)
            .args([
                "--exact",
                "use_key_turn_child_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MDKG_TEST_TURN_CHILD", &script)
            .env("MDKG_RUN_TURN", mark);
        for m in [
            "CLAUDECODE",
            "CODEX_THREAD_ID",
            "OPENCODE",
            "OPENCODE_SESSION_ID",
            "AI_AGENT",
        ] {
            cmd.env_remove(m);
        }
        cmd.output().expect("child")
    };
    let inside = child("turn-live-1");
    let out = String::from_utf8_lossy(&inside.stdout);
    assert!(out.contains("this runs under keyed's turn"), "{out}");
    let outside = child("turn-not-live");
    let out = String::from_utf8_lossy(&outside.stdout);
    assert!(out.contains("\"ok\": true"), "{out}");
    let status = ok(&root, "launcher", &["agents", "status"]);
    let billing = |name: &str| {
        status["data"]["agents"]
            .as_array()
            .expect("agents")
            .iter()
            .find(|a| a["name"] == name)
            .map(|a| a["billing"].clone())
            .unwrap_or_default()
    };
    assert!(
        billing("keyed")
            .as_str()
            .is_some_and(|b| b.contains("next turn bills the API key")),
        "{status}"
    );
    assert!(billing("plain").is_null(), "{status}");
}

/// `agents resume` on an initialized graph outside any git repository refuses
/// as the command always did, with git's own message and the hint that
/// coordination needs a repository: named actor or not. With none named, the
/// default actor (the worktree's folder name) can't be had, and the reason is
/// the repository, not a missing actor.
#[test]
fn resume_outside_git_names_the_repository_whether_or_not_an_actor_is_named() {
    let scratch = common::temp::dir("mdkg-resume-nogit");
    let root = scratch.join("g");
    fs::create_dir_all(root.join(".mdkg")).expect("graph");
    fs::write(
        root.join(".mdkg/config.json"),
        json!({"schema_version": 3, "format_version": "0.7",
            "graph_id": uuid::Uuid::now_v7().to_string()})
        .to_string(),
    )
    .expect("config");
    let refusal = |named: bool| -> Value {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd)
            .env_remove("MDKG_ACTOR")
            .env("GIT_CEILING_DIRECTORIES", &scratch)
            .arg("--root")
            .arg(&root);
        if named {
            cmd.args(["--as", "launcher"]);
        }
        let out = cmd
            .args(["agents", "resume", "rev", "--json"])
            .output()
            .expect("run mdkg");
        assert_ne!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).expect("json")
    };
    let unnamed = refusal(false);
    let d = &unnamed["diagnostics"][0];
    assert_eq!(unnamed["schema"], "mdkg.agents.resume.v1", "{unnamed}");
    assert_eq!(d["code"], "io.git_failed", "{unnamed}");
    assert_eq!(
        d["hint"], "coordination needs the graph to be inside a git repository",
        "{unnamed}"
    );
    assert!(
        d["message"]
            .as_str()
            .is_some_and(|m| m.contains("not a git repository")),
        "{unnamed}"
    );
    assert_eq!(refusal(true)["diagnostics"], unnamed["diagnostics"]);
    scratch.cleanup();
}

/// Not a test of its own: `use_key_marks_one_key_turn...` runs this binary
/// again as a child carrying a turn's mark, standing in for the harness
/// process (macOS hides the environment of its own shells).
#[test]
fn use_key_turn_child_helper() {
    let Ok(script) = std::env::var("MDKG_TEST_TURN_CHILD") else {
        return;
    };
    let status = Command::new("/bin/bash")
        .arg("-c")
        .arg(&script)
        .status()
        .expect("bash");
    std::process::exit(status.code().unwrap_or(1));
}

#[test]
fn two_capacity_failures_in_a_row_start_the_next_turn_fresh() {
    use std::os::unix::fs::PermissionsExt;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    // Claude turned away at capacity whenever it resumes a session, once
    // `capacity-on` exists; a fresh session runs.
    let dir = scratch.0.display().to_string();
    let claude = scratch.0.join("capacity-claude");
    fs::write(
        &claude,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = --resume ] && [ -e '{dir}/capacity-on' ]; then\n    echo resumed >> '{dir}/capacity-log'\n    echo 'ERROR: Selected model is at capacity.' >&2\n    exit 1\n  fi\ndone\nexec '{fake}' \"$@\"\n",
            fake = fixture("fake-claude.sh").display()
        ),
    )
    .expect("wrapper");
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).expect("mode");
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &["--json"]);
    let turns_seen = |w: &Watching| {
        fs::read_to_string(w.stderr.with_file_name("watch.out"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e["data"]["agent"] == "rev" && e["data"]["event"] == "turn")
            .count()
    };
    // A first turn makes the session the next ones resume.
    send(&repo, "rev", "first", None);
    watch.wait_for("first turn", |w| turns_seen(w) == 1);
    let session = read_state_session(&repo, "rev");
    assert!(session.is_some());
    fs::write(scratch.0.join("capacity-on"), "").expect("capacity on");
    for (n, text) in [(2, "second"), (3, "third")] {
        send(&repo, "rev", text, None);
        watch.wait_for(text, |w| turns_seen(w) == n);
    }
    assert_eq!(
        fs::read_to_string(scratch.0.join("capacity-log")).unwrap_or_default(),
        "resumed\nresumed\n",
        "{}",
        watch.err()
    );
    // Two in a row: the next turn starts fresh, and runs.
    send(&repo, "rev", "fourth", None);
    watch.wait_for("fresh turn", |w| turns_seen(w) == 4);
    assert_eq!(
        fs::read_to_string(scratch.0.join("capacity-log")).unwrap_or_default(),
        "resumed\nresumed\n",
        "no third resume"
    );
    let out = fs::read_to_string(scratch.0.join("watch.out")).expect("out");
    let last = out
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .rfind(|e| e["data"]["event"] == "turn")
        .expect("turn");
    assert_eq!(last["ok"], true, "{out}");
    assert_ne!(read_state_session(&repo, "rev"), session, "a new session");
}

/// `agents up` starts a fresh session for a turn on a new task, by
/// default: mail from the agent's `reports_to` naming a task its session
/// hasn't worked. The same task resumes, `agents status` names why, and
/// the `resume` session policy keeps one session.
#[test]
fn agents_up_starts_a_fresh_session_for_a_new_task_by_default() {
    let (_scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let new_task = |title: &str| {
        let out = ok(&root, "launcher", &["new", "task", title]);
        out["data"]["node"]["id"]
            .as_str()
            .or_else(|| out["data"]["id"].as_str())
            .unwrap_or_else(|| panic!("{out}"))
            .to_string()
    };
    let a = new_task("Fix the login page");
    let b = new_task("Fix the logout page");
    let turn_on = |task: &str| -> (Option<String>, Value) {
        ok(
            &root,
            "orchestrator",
            &[
                "msg", "send", "--to", "rev", "--kind", "handoff", "--text", "work", "--node", task,
            ],
        );
        let (code, events) = up(&repo, &["rev"]);
        assert_eq!(code, 0, "{events:?}");
        assert_eq!(turns(&events, "rev").len(), 1, "{events:?}");
        let status = ok(&root, "launcher", &["agents", "status", "--no-probe"]);
        let agent = status["data"]["agents"]
            .as_array()
            .expect("agents")
            .iter()
            .find(|a| a["name"] == "rev")
            .cloned()
            .unwrap_or_else(|| panic!("{status}"));
        (
            read_state_session(&repo, "rev"),
            agent["last_turn"]["session_start"].clone(),
        )
    };
    let (first, why) = turn_on(&a);
    assert!(first.is_some());
    assert_eq!(why, "first_turn");
    assert_eq!(turn_on(&a), (first.clone(), json!("resumed")));
    let (fresh, why) = turn_on(&b);
    assert_eq!(why, "new_task");
    assert!(fresh.is_some() && fresh != first, "a new session");
    // The resume policy keeps the session across tasks.
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "edit",
            "rev",
            "--policy",
            r#"{"session": "resume"}"#,
        ],
    );
    assert_eq!(turn_on(&a), (fresh, json!("resumed")));
}

/// A task claimed inside a turn is worked only in the next one, in a fresh
/// session. A task note reaches a lane busy in a
/// turn on other work, in its old session, which reads and acks it and
/// claims the task it names: in that turn `update` is refused with
/// `coord.claimed_in_turn`, and so is a commit naming the task in a
/// `Task:` trailer, by the hooks' `task.fresh`. The turn ends; the
/// supervisor starts the next one fresh on the claim, and that session
/// makes the task's first commit.
#[test]
fn a_task_claimed_in_a_turn_gets_its_first_commit_from_a_fresh_session() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
    );
    let out = ok(&root, "launcher", &["new", "task", "Fix the login page"]);
    let b = out["data"]["node"]["id"]
        .as_str()
        .or_else(|| out["data"]["id"].as_str())
        .unwrap_or_else(|| panic!("{out}"))
        .to_string();
    // The task is on main, as an orchestrator's graph commit puts it.
    sh(&repo, &["merge", "-q", "--ff-only", "mdkg-graph"]);
    // A first pass makes the worktree and its session.
    send(&repo, "rev", "Start.", None);
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 0, "{events:?}");
    let old = read_state_session(&repo, "rev");
    assert!(old.is_some());
    let lane = repo.join(".worktrees/rev");
    let mdkg = env!("CARGO_BIN_EXE_mdkg");
    // Each turn: in the first, the note arrives and the lane claims its
    // task; every turn sets the task's state,
    // asks the hook about a commit naming it, and commits when the hook
    // says nothing, as a harness would.
    let input = json!({"session_id": "s", "cwd": lane, "hook_event_name": "PreToolUse",
                       "tool_name": "Bash",
                       "tool_input": {"command": format!("git commit -m Work -m 'Task: {b}'")}});
    fs::write(lane.join("hook-input.json"), input.to_string()).expect("hook input");
    fs::write(
        lane.join("fake-send"),
        format!(
            "here=$(pwd); n=$(cat attempts 2>/dev/null || echo 0); n=$((n + 1)); echo $n > attempts\n\
             if [ $n = 1 ]; then (cd '{root}' && \
             '{mdkg}' --as orchestrator msg send --to rev --kind note --text 'Your next task.' \
             --node {b} --json >/dev/null && \
             '{mdkg}' --as rev msg inbox --kind note --json > \"$here/inbox.json\" && \
             task=$(grep -o 'task-[0-9a-z-]*' \"$here/inbox.json\" | head -n 1) && \
             cursor=$(grep -o '\"cursor\": *[0-9]*' \"$here/inbox.json\" | grep -o '[0-9]*$') && \
             '{mdkg}' --as rev msg ack --through \"$cursor\" --kind note --json \
             > \"$here/ack.json\" && \
             '{mdkg}' --as rev claim \"$task\" --json > \"$here/claim.json\"); fi\n\
             (cd '{root}' && '{mdkg}' --as rev update {b} --status review --json) > update.$n.json\n\
             MDKG_ACTOR=rev '{mdkg}' hook run --harness claude --native PreToolUse \
             < hook-input.json > hook.$n.out 2>&1\n\
             if ! grep -q 'claimed in this turn' hook.$n.out; then\n\
             git -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty \
             -m Work -m 'Task: {b}' && echo $n >> committed; fi\n",
            root = root.display()
        ),
    )
    .expect("fake-send");
    send(&repo, "rev", "Carry on with your current work.", None);
    let mut watch = Watching::start(
        &scratch.0,
        &root,
        Path::new(mdkg),
        &fixture("fake-claude.sh"),
        &["--max-turns", "2", "--json"],
    );
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    let read = |f: &str| fs::read_to_string(lane.join(f)).unwrap_or_default();
    // The busy turn read the note, took its task from it, acked it and
    // claimed the task.
    assert!(read("inbox.json").contains(&b), "{}", read("inbox.json"));
    let acked: Value = serde_json::from_str(&read("ack.json")).unwrap_or(Value::Null);
    assert_eq!(acked["ok"], json!(true), "{acked}");
    let claim: Value = serde_json::from_str(&read("claim.json")).unwrap_or(Value::Null);
    assert_eq!(claim["ok"], json!(true), "{claim}");
    // The old session's turn: refused twice, committed nothing.
    let first: Value = serde_json::from_str(&read("update.1.json")).unwrap_or(Value::Null);
    assert_eq!(first["ok"], json!(false), "{first}");
    assert_eq!(
        first["diagnostics"][0]["code"], "coord.claimed_in_turn",
        "{first}"
    );
    assert!(
        read("hook.1.out").contains("claimed in this turn; your next turn starts fresh on it"),
        "{}",
        read("hook.1.out")
    );
    // The queued turn's: both go through, and it makes the commit.
    let second: Value = serde_json::from_str(&read("update.2.json")).unwrap_or(Value::Null);
    assert_eq!(second["ok"], json!(true), "{second}");
    assert_eq!(read("committed").trim(), "2", "{}", read("hook.2.out"));
    let log = git_text(&lane, &["log", "--format=%B", &format!("--grep=Task: {b}")]);
    assert_eq!(log.matches(&format!("Task: {b}")).count(), 1, "{log}");
    // And they ran in two sessions: the second turn started fresh.
    let out = fs::read_to_string(scratch.0.join("watch.out")).expect("watch out");
    let events: Vec<Value> = out
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let ran = turns(&events, "rev");
    assert_eq!(ran.len(), 2, "{out}");
    let session = |t: &Value| t["data"]["turn"]["session"].as_str().map(String::from);
    assert_eq!(
        session(ran[0]),
        old,
        "the busy turn is the old session's: {out}"
    );
    assert_ne!(session(ran[1]), session(ran[0]), "{out}");
    // The note was acked, so the claim starts the next turn: on the task,
    // in a new session.
    let (_, agent) = status_agent(&root, "rev");
    assert_eq!(agent["last_turn"]["cause"], "claimed_task", "{agent}");
    assert_eq!(agent["last_turn"]["session_start"], "new_task", "{agent}");
}

/// A watched turn that ends holding a task it didn't hold when it began
/// starts the agent's next turn at once, with no new mail, in a fresh
/// session, with a prompt naming the task and cause `claimed_task`. A mail
/// turn on no task whose session has worked
/// none claims its first task; that queued turn claims a second, which
/// queues one more turn; that one claims nothing new, so nothing more runs
/// until mail comes, and mail on the task it holds resumes its session.
/// (A one-pass `agents up --once` runs one turn per agent, unchanged.)
#[test]
fn a_turn_that_claims_a_task_starts_the_next_turn_with_no_mail() {
    use std::time::Duration;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
    );
    let new_task = |title: &str| {
        let out = ok(&root, "launcher", &["new", "task", title]);
        out["data"]["node"]["id"]
            .as_str()
            .or_else(|| out["data"]["id"].as_str())
            .unwrap_or_else(|| panic!("{out}"))
            .to_string()
    };
    let b = new_task("Fix the login page");
    let c = new_task("Fix the logout page");
    let started = || -> Vec<Value> {
        lifecycle(&root).1["events"]
            .as_array()
            .expect("events")
            .iter()
            .filter(|e| e["event"] == "turn_started" && e["agent"] == "rev")
            .cloned()
            .collect()
    };
    let ended = || {
        lifecycle(&root).1["events"]
            .as_array()
            .expect("events")
            .iter()
            .filter(|e| e["event"] == "turn_ended" && e["agent"] == "rev")
            .count()
    };
    let last_turn = || {
        let (_, agent) = status_agent(&root, "rev");
        agent["last_turn"].clone()
    };
    // A first pass makes the worktree and its session; it claims nothing.
    send(&repo, "rev", "Start.", None);
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 0, "{events:?}");
    let before = ended();
    let first = read_state_session(&repo, "rev");
    assert!(first.is_some());
    // Each turn claims a task, in the graph worktree, which has the new
    // nodes: B the first time, C after that.
    let lane = repo.join(".worktrees/rev");
    let mdkg = env!("CARGO_BIN_EXE_mdkg");
    fs::write(
        lane.join("fake-send"),
        format!(
            "n=$(cat claims 2>/dev/null || echo 0); n=$((n + 1)); echo $n > claims\n\
             if [ $n = 1 ]; then t={b}; else t={c}; fi\n\
             cd '{}' && '{mdkg}' --as rev claim $t --json\n",
            root.display()
        ),
    )
    .expect("fake-send");
    send(&repo, "rev", "Pick up your next task.", None);
    let mut watch = Watching::start(
        &scratch.0,
        &root,
        Path::new(mdkg),
        &fixture("fake-claude.sh"),
        &["--max-turns", "4", "--json"],
    );
    // The mail turn claims B, its queued turn claims C, and C's queued
    // turn claims nothing new.
    watch.wait_for("the mail turn and two queued turns", |_| {
        ended() >= before + 3
    });
    let claimed = fs::read_to_string(lane.join("fake-send.out")).unwrap_or_default();
    assert!(claimed.contains("lease"), "{claimed}");
    let prompt = fs::read_to_string(lane.join("claude.prompt")).expect("prompt");
    assert!(
        prompt.contains(&format!("Your last turn claimed {c}, and this turn starts")),
        "{prompt}"
    );
    let reasons: Vec<Value> = started().iter().map(|e| e["reason"].clone()).collect();
    assert_eq!(
        reasons[reasons.len() - 3..],
        [Value::Null, json!("claimed_task"), json!("claimed_task")],
        "{reasons:?}"
    );
    let last = last_turn();
    assert_eq!(last["cause"], "claimed_task", "{last}");
    assert_eq!(last["session_start"], "new_task", "a fresh session: {last}");
    // The mail turn resumed the first pass's session, which had worked no
    // task; each queued turn started a fresh one all the same.
    let out = fs::read_to_string(scratch.0.join("watch.out")).expect("watch out");
    let events: Vec<Value> = out
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let sessions: Vec<Option<String>> = turns(&events, "rev")
        .iter()
        .map(|t| t["data"]["turn"]["session"].as_str().map(String::from))
        .collect();
    assert_eq!(sessions.len(), 3, "{out}");
    assert_eq!(sessions[0], first, "the mail turn resumes: {out}");
    assert_ne!(sessions[1], sessions[0], "B starts fresh: {out}");
    assert_ne!(sessions[2], sessions[1], "C starts fresh: {out}");
    let third = read_state_session(&repo, "rev");
    assert_eq!(third, sessions[2]);
    // The last queued turn held C as it began, so claiming it again isn't
    // a claim: no turn runs without mail (the watch waits 1 s at a time).
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        ended(),
        before + 3,
        "a turn ran with no mail: {}",
        watch.err()
    );
    // Mail on C resumes the session that started it; the watch reaches
    // its cap with that turn and ends.
    fs::remove_file(lane.join("fake-send")).expect("rm fake-send");
    ok(
        &root,
        "orchestrator",
        &[
            "msg", "send", "--to", "rev", "--kind", "handoff", "--text", "work", "--node", &c,
        ],
    );
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    assert_eq!(ended(), before + 4, "{}", watch.err());
    let last = last_turn();
    assert!(last["cause"].is_null(), "{last}");
    assert_eq!(last["session_start"], "resumed", "{last}");
    assert_eq!(read_state_session(&repo, "rev"), third);
}

#[test]
fn a_replaced_binary_drains_and_re_execs_the_new_one() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    // Never the build on PATH: a copy in the fixture, replaced as an install
    // replaces one (a new file renamed over it).
    let bin = scratch.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let program = bin.join("mdkg");
    fs::copy(env!("CARGO_BIN_EXE_mdkg"), &program).unwrap();
    let claude = fixture("fake-claude.sh");
    let mut watch = Watching::start(
        &scratch.0,
        &root,
        &program,
        &claude,
        &["--max-turns", "1", "--json"],
    );
    watch.wait_for("watch start", |_| progress_file(&repo, "rev").exists());
    let before = read_progress(&repo, "rev");
    let fresh = bin.join("mdkg.new");
    fs::copy(env!("CARGO_BIN_EXE_mdkg"), &fresh).unwrap();
    fs::rename(&fresh, &program).unwrap();
    watch.wait_for("restart", |w| {
        w.err()
            .contains("the mdkg binary was replaced; turns finished, restarting")
    });
    send(&repo, "rev", "after the install", None);
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    let after = read_progress(&repo, "rev");
    assert_eq!(
        after["watch_id"], before["watch_id"],
        "one watch across the exec"
    );
    assert_eq!(after["progress"]["ran"], 1, "{after}");
    assert_eq!(after["finished"], true);
    let out = fs::read_to_string(scratch.0.join("watch.out")).unwrap();
    let events: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(turns(&events, "rev").len(), 1, "{out}");
}

mod supervisor_reexec {
    use super::{Scratch, common, fixture, sh};
    use mdkg_run::state;
    use mdkg_run::supervise::events::{self, Event, Kind};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const AGENT: &str = "rev";

    struct Supervisor {
        child: Child,
        log: PathBuf,
    }

    impl Supervisor {
        fn start(repo: &Path, binary: &Path, log: &str) -> Self {
            let log = repo.join(".git").join(log);
            let child = command(repo, binary, &repo.join(".worktrees/graph"))
                .args(["--as", "launcher", "agents", "up", AGENT])
                .env("MDKG_RELOAD_LOOK_MS", "250")
                .env("MDKG_WAKE_SAFETY_MS", "250")
                .stdout(Stdio::null())
                .stderr(fs::File::create(&log).expect("create the supervisor log"))
                .spawn()
                .expect("start the fixture supervisor");
            Self { child, log }
        }

        fn until<T>(&mut self, what: &str, mut read: impl FnMut() -> Option<T>) -> T {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let exited = self.child.try_wait().expect("inspect the fixture child");
                assert!(
                    exited.is_none() && Instant::now() < deadline,
                    "waiting for {what}, exit {exited:?}: {}",
                    fs::read_to_string(&self.log).unwrap_or_default()
                );
                if let Some(value) = read() {
                    return value;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }

    impl Drop for Supervisor {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn isolated(program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").expect("PATH for fixture commands"),
            )
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }

    fn command(repo: &Path, binary: &Path, root: &Path) -> Command {
        let mut cmd = isolated(binary);
        cmd.env("HOME", repo.join(".git/home"))
            .env("MDKG_RUN_SECURITY", "/usr/bin/false")
            .env("MDKG_RUN_CLAUDE", fixture("fake-claude.sh"))
            .current_dir(root)
            .arg("--root")
            .arg(root);
        cmd
    }

    fn run(repo: &Path, binary: &Path, root: &Path, args: &[&str]) {
        let out = command(repo, binary, root)
            .args(args)
            .output()
            .expect("run the fixture CLI command");
        assert!(
            out.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn event(run_dir: &Path, pred: impl Fn(&Event) -> bool) -> Option<Event> {
        events::read(run_dir, None, events::MAX_PAGE)
            .ok()?
            .events
            .into_iter()
            .find(pred)
    }

    fn active_turn(repo: &Path) -> (String, String) {
        let store = mdkg_api::store::Store::open_read_only(&repo.join(".git/mdkg/coord.sqlite"))
            .expect("read the fixture coordinator store")
            .expect("the fixture coordinator store exists");
        let state = store.coordinator().expect("read the fixture coordinator");
        let scope = mdkg_run::turn::lease_scope(AGENT).into();
        let mut holders = state.holders(&scope);
        let lease = holders.next().expect("an active turn lease");
        assert!(holders.next().is_none(), "one exclusive holder");
        (lease.id.to_string(), lease.owner.clone())
    }

    fn assert_released_by(store: &rusqlite::Connection, lease: &str, owner: &str) {
        let released = store
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM journal
                 WHERE json_extract(command, '$.op') = 'release'
                   AND json_extract(command, '$.lease') = ?1
                   AND json_extract(command, '$.owner') = ?2)",
                [lease, owner],
                |row| row.get::<_, bool>(0),
            )
            .expect("read the recorded lease release");
        assert!(
            released,
            "the coordinator recorded {owner} releasing {lease}"
        );
    }

    #[test]
    fn binary_reexec_recovers_an_outstanding_turn_lease_as_the_same_holder() {
        let source = Path::new(env!("CARGO_BIN_EXE_mdkg"));
        let scratch = Scratch(common::temp::dir("mdkg-cli-lease-reexec"));
        let repo = &fs::canonicalize(&scratch.0).unwrap();
        fs::create_dir_all(repo.join(".mdkg")).unwrap();
        fs::write(
            repo.join(".mdkg/config.json"),
            serde_json::json!({
                "schema_version": 3,
                "format_version": "0.7",
                "graph_id": uuid::Uuid::now_v7().to_string(),
            })
            .to_string(),
        )
        .unwrap();
        common::test_git::init(repo, "main");
        sh(repo, &["add", ".mdkg"]);
        common::test_git::commit(repo, &["-qm", "graph"]);
        let out = isolated(Path::new("git"))
            .current_dir(repo)
            .args([
                "worktree",
                "add",
                "-qb",
                "mdkg-graph",
                ".worktrees/graph",
                "main",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "add graph worktree: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let graph_id = mdkg_api::agents::graph_id(repo, repo).unwrap();
        fs::create_dir_all(repo.join(".git/home")).unwrap();
        run(repo, source, repo, &["--as", "launcher", "install"]);
        let graph = repo.join(".worktrees/graph");
        let binary = repo.join(".git/mdkg-test-bin");
        fs::copy(source, &binary).unwrap();
        run(
            repo,
            source,
            &graph,
            &[
                "--as",
                "launcher",
                "agents",
                "add",
                AGENT,
                "--harness",
                "claude",
                "--role",
                "reviewer",
            ],
        );
        let run_dir = mdkg_session::state::run_dir(repo).unwrap();
        let holder_file = state::lease_record_path(&run_dir, AGENT);
        let observe_watch = || {
            mdkg_session::progress::inspect(&run_dir, graph_id, AGENT)
                .unwrap()
                .unwrap()
                .watch_id
        };
        let send = |body| {
            run(
                repo,
                source,
                &graph,
                &[
                    "--as", "sender", "msg", "send", "--to", AGENT, "--kind", "handoff", "--text",
                    body,
                ],
            )
        };

        let mut supervisor = Supervisor::start(repo, &binary, "supervisor.log");
        let first = supervisor.until("startup", || event(&run_dir, |e| e.event == Kind::Started));
        let watch = observe_watch();
        let fault = rusqlite::Connection::open(repo.join(".git/mdkg/coord.sqlite")).unwrap();
        // In this disposable coordinator, refuse the commit of turn releases
        // until explicitly allowed. Mail, claims and lifecycle writes still work.
        fault
            .execute_batch(
                "CREATE TABLE allowed_turn_release (lease TEXT NOT NULL);
             CREATE TRIGGER fail_turn_release BEFORE INSERT ON journal
             WHEN json_extract(NEW.command, '$.op') = 'release'
               AND json_extract(NEW.command, '$.owner') GLOB 'launcher@run-*'
               AND NOT EXISTS (SELECT 1 FROM allowed_turn_release
                               WHERE lease = json_extract(NEW.command, '$.lease'))
             BEGIN SELECT RAISE(ABORT, 'fixture refuses turn release'); END;",
            )
            .unwrap();
        send("Leave the first turn lease outstanding.");
        let outstanding = |after| {
            event(&run_dir, |e| {
                e.seq > after && e.event == Kind::TurnEnded && e.agent.as_deref() == Some(AGENT)
            })?;
            let record = state::read_lease_record(&holder_file)?;
            let failure = state::read_release_failure(&run_dir, AGENT)?;
            (failure.holder == record.holder).then_some(record)
        };
        let before = supervisor.until("the first turn and failed lease release", || {
            outstanding(first.seq)
        });
        let (old_lease, old_owner) = active_turn(repo);
        assert_eq!(before.holder, old_owner);
        assert_eq!(before.pid, supervisor.child.id());

        let replacement = binary.with_extension("new");
        fs::copy(source, &replacement).unwrap();
        fs::rename(replacement, &binary).unwrap();
        let reexec = supervisor.until("the new process image", || {
            event(&run_dir, |e| {
                e.event == Kind::Started
                    && e.seq > first.seq
                    && e.reason.as_deref() == Some("re_exec")
            })
        });
        assert_eq!(reexec.pid, before.pid);
        assert_eq!(reexec.supervisor_id, first.supervisor_id);
        assert_ne!(reexec.incarnation, first.incarnation);
        assert_eq!(observe_watch(), watch);
        assert_eq!(active_turn(repo), (old_lease.clone(), old_owner.clone()));

        // Let the same holder give back only its old lease. Keep the next
        // turn's lease outstanding so a fresh supervisor faces the same case.
        fault
            .execute(
                "INSERT INTO allowed_turn_release (lease) VALUES (?1)",
                [&old_lease],
            )
            .unwrap();
        send("Recover the first lease and run a turn after exec.");
        let after = supervisor.until("a new turn in the same process", || outstanding(reexec.seq));
        let (second_lease, second_owner) = active_turn(repo);
        assert_ne!(second_lease, old_lease);
        assert_eq!(second_owner, old_owner);
        assert_eq!(after.holder, old_owner);
        assert_eq!(after.pid, before.pid);
        assert_released_by(&fault, &old_lease, &old_owner);

        // Kill between turns so the watch remains unfinished. The new
        // supervisor resumes that watch and must take a different holder.
        drop(supervisor);
        let mut fresh = Supervisor::start(repo, &binary, "supervisor-fresh.log");
        let restarted = fresh.until("a fresh supervisor on the same watch", || {
            event(&run_dir, |e| e.event == Kind::Started && e.seq > reexec.seq)
        });
        assert_ne!(restarted.supervisor_id, reexec.supervisor_id);
        assert_eq!(restarted.reason, None);
        assert_eq!(observe_watch(), watch);
        assert_eq!(active_turn(repo), (second_lease.clone(), old_owner.clone()));
        fault
            .execute(
                "INSERT INTO allowed_turn_release (lease) VALUES (?1)",
                [&second_lease],
            )
            .unwrap();
        send("Take a turn under the fresh supervisor.");
        let fresh_record =
            fresh.until("the fresh supervisor's turn", || outstanding(restarted.seq));
        let (fresh_lease, fresh_owner) = active_turn(repo);
        assert_ne!(fresh_lease, second_lease);
        assert_ne!(fresh_owner, old_owner);
        assert_eq!(fresh_record.holder, fresh_owner);
        assert_eq!(fresh_record.pid, fresh.child.id());
    }
}

/// An install re-execs the watch, and an agent that holds its task resumes
/// it with no new mail: one turn, whose prompt names the install and the
/// task, recorded as `resumed_after_restart`. (With no node lease, the
/// agent waits for mail: a_replaced_binary_drains_and_re_execs_the_new_one.)
#[test]
fn a_replaced_binary_resumes_an_agent_holding_its_task() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let task = ok(&root, "launcher", &["new", "task", "Fix the login page"]);
    let task = task["data"]["node"]["id"]
        .as_str()
        .or_else(|| task["data"]["id"].as_str())
        .unwrap_or_else(|| panic!("{task}"))
        .to_string();
    ok(&root, "rev", &["claim", &task]);
    let bin = scratch.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let program = bin.join("mdkg");
    fs::copy(env!("CARGO_BIN_EXE_mdkg"), &program).unwrap();
    let mut watch = Watching::start(
        &scratch.0,
        &root,
        &program,
        &fixture("fake-claude.sh"),
        &["--max-turns", "1", "--json"],
    );
    watch.wait_for("watch start", |_| progress_file(&repo, "rev").exists());
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(
        !root.join("claude.prompt").exists(),
        "a turn before the install"
    );
    let fresh = bin.join("mdkg.new");
    fs::copy(env!("CARGO_BIN_EXE_mdkg"), &fresh).unwrap();
    fs::rename(&fresh, &program).unwrap();
    // No mail: the resumed turn is the one --max-turns allows.
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    assert!(
        watch
            .err()
            .contains("the mdkg binary was replaced; turns finished, restarting")
    );
    let prompt = fs::read_to_string(root.join("claude.prompt")).unwrap();
    assert!(
        prompt.contains("Your supervisor restarted (the mdkg binary was replaced)"),
        "{prompt}"
    );
    assert!(prompt.contains(&task), "{prompt}");
    let (_, page) = lifecycle(&root);
    let started: Vec<&Value> = page["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|e| e["event"] == "turn_started")
        .collect();
    assert_eq!(started.len(), 1, "{page}");
    assert_eq!(started[0]["reason"], "resumed_after_restart", "{page}");
}

/// Sets `field` in `rev`'s definition in the worktree, without committing.
fn edit_definition(root: &Path, field: &str, value: Value) {
    let path = root.join(".mdkg/agents/rev.json");
    let mut definition: Value =
        serde_json::from_slice(&fs::read(&path).expect("definition")).expect("JSON");
    definition[field] = value;
    fs::write(&path, definition.to_string()).expect("edit definition");
}

/// A checkout of its own branch, from the graph's commits, as a lane works
/// in: unlike the graph checkout, it may hold uncommitted edits.
fn lane(repo: &Path) -> PathBuf {
    let lane = repo.join(".worktrees/lane");
    git_text(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane",
            &lane.to_string_lossy(),
            "mdkg-graph",
        ],
    );
    lane
}

fn commit_all(root: &Path, message: &str) {
    git_text(
        root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qam",
            message,
        ],
    );
}

#[test]
fn a_re_exec_runs_the_committed_definition_not_an_uncommitted_edit() {
    let (scratch, repo) = make_repo(json!({}));
    ok(
        &graph(&repo),
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
            "--instructions",
            "COMMITTED",
        ],
    );
    let bin = scratch.0.join("bin");
    fs::create_dir(&bin).expect("bin");
    let program = bin.join("mdkg");
    fs::copy(env!("CARGO_BIN_EXE_mdkg"), &program).expect("copy mdkg");
    let root = lane(&repo);
    let mut watch = Watching::start(
        &scratch.0,
        &root,
        &program,
        &fixture("fake-claude.sh"),
        &["--json", "--max-turns", "1"],
    );
    watch.wait_for("watch start", |_| progress_file(&repo, "rev").exists());
    // Edited but not committed, then an install restarts the watch.
    edit_definition(&root, "instructions", json!("UNCOMMITTED"));
    let fresh = bin.join("mdkg.new");
    fs::copy(env!("CARGO_BIN_EXE_mdkg"), &fresh).expect("copy mdkg");
    fs::rename(&fresh, &program).expect("replace mdkg");
    watch.wait_for("warning", |w| {
        w.err()
            .contains(".mdkg/agents/rev.json in this worktree differs from the graph authority's")
            && w.err()
                .contains("this restarted watch runs the authority's definitions")
    });
    // The restarted watch keeps going, on the committed definition.
    send(&repo, "rev", "after the restart", None);
    let status = watch.exit();
    assert!(status.success(), "{}", watch.err());
    let prompt = [
        root.join("claude.prompt"),
        graph(&repo).join("claude.prompt"),
    ]
    .iter()
    .find_map(|p| fs::read_to_string(p).ok())
    .expect("a turn ran");
    assert!(prompt.contains("COMMITTED"), "{prompt}");
    assert!(!prompt.contains("UNCOMMITTED"), "{prompt}");
    let progress = read_progress(&repo, "rev");
    assert_eq!(progress["finished"], true, "{progress}");
    assert_eq!(progress["progress"]["ran"], 1, "{progress}");
}

#[test]
fn a_committed_definition_the_re_exec_refuses_leaves_the_watch_finished() {
    let (scratch, repo) = make_repo(json!({}));
    ok(
        &graph(&repo),
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let root = lane(&repo);
    let mut watch = Watching::start(
        &scratch.0,
        &root,
        mdkg,
        &fixture("fake-claude.sh"),
        &["--json"],
    );
    watch.wait_for("watch start", |_| progress_file(&repo, "rev").exists());
    // Every command still parses it, so the running watch keeps going; only
    // `agents up` refuses it, after the restart. Definitions come only from
    // the graph authority, so the change is committed there.
    edit_definition(
        &graph(&repo),
        "policy",
        json!({"trigger": {"kind": "schedule", "cron": "0 * * * *"}}),
    );
    commit_all(&graph(&repo), "a policy this build doesn't run");
    let status = watch.exit();
    assert!(!status.success(), "{}", watch.err());
    assert!(watch.err().contains("restarting"), "{}", watch.err());
    assert!(watch.err().contains("trigger schedule"), "{}", watch.err());
    let progress = read_progress(&repo, "rev");
    assert_eq!(progress["finished"], true, "{progress}");
    // The re-exec failed before it registered: its failure is still the
    // reason, under the supervisor's id.
    let exit = last_exit(&root, "rev");
    assert_eq!(exit["reason"], "failed", "{exit}");
    assert!(
        exit["code"].as_str().is_some_and(|c| !c.is_empty()),
        "{exit}"
    );
    assert!(uuid::Uuid::parse_str(exit["supervisor_id"].as_str().unwrap()).is_ok());
    // Fixed and started by hand: no resume needed.
    git_text(
        &graph(&repo),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "revert",
            "--no-edit",
            "HEAD",
        ],
    );
    send(&repo, "rev", "after the fix", None);
    let (code, out) = mdkg_out(&root, "launcher", &["agents", "up", "--once", "rev"]);
    assert_eq!(code, 0, "{out}");
}

#[test]
fn the_watcher_sees_a_store_a_newer_build_moved_and_not_its_own() {
    use mdkg_run::supervise::reload::{Definitions, Reason, Watch};
    let (_scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let store = repo.join(".git/mdkg/coord.sqlite");
    let authority = mdkg_session::orchestration::authority(&root).expect("authority");
    let definitions = Definitions::new(&root, &root, "", &[], &authority);
    let watch = Watch::new(definitions, None, Some(store.clone()));
    // The store as this build left it isn't a reason to restart.
    assert_eq!(watch.changed(), None);
    rusqlite::Connection::open(&store)
        .expect("store")
        .execute("UPDATE meta SET value = '99' WHERE key = 'schema'", [])
        .expect("bump schema");
    match watch.changed() {
        Some(Reason::Store(label)) => assert!(label.starts_with("99"), "{label}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_store_moved_under_the_same_binary_stops_once_with_what_to_do() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(
        &scratch.0,
        &root,
        mdkg,
        &fixture("fake-claude.sh"),
        &["--json"],
    );
    watch.wait_for("watch start", |_| progress_file(&repo, "rev").exists());
    // What a newer build's upgrade leaves: versions this build doesn't use.
    let store = repo.join(".git/mdkg/coord.sqlite");
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute("UPDATE meta SET value = '99' WHERE key = 'schema'", [])
        .unwrap();
    let status = watch.exit();
    assert!(!status.success());
    // Whichever sees it first, the watcher or a worker's own store call,
    // the watch stops once, saying a newer build has the store. The
    // watcher's part is pinned down by
    // the_watcher_sees_a_store_a_newer_build_moved_and_not_its_own.
    let out = fs::read_to_string(scratch.0.join("watch.out")).unwrap();
    let last: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    let diagnostic = &last["diagnostics"][0];
    assert_eq!(diagnostic["code"], "coord.store_failed", "{out}");
    assert!(
        diagnostic["hint"]
            .as_str()
            .unwrap()
            .contains("a newer mdkg upgraded"),
        "{out}"
    );
    assert!(!watch.err().contains("restarting"), "{}", watch.err());
}

// API v1 conformance, the CLI drivers of cases 10, 12, 14, 15, 16 and 19.
// Their case files are conformance/api-v1/cases/; case 9's driver is in
// mdkg-run's turn/live.rs, case 11's are the wrapper tests above.

/// Whether a lease on `scope` is active, from everyone's in `status`.
fn lease_active(root: &Path, scope: &str) -> bool {
    let out = ok(root, "launcher", &["status"]);
    out["data"]["leases"]
        .as_array()
        .expect("leases")
        .iter()
        .any(|l| l["scope"] == scope && l["status"] == "active")
}

/// `agents up <agent> --once --json` with `claude` as the harness and a
/// home inside the scratch: exit code and stdout.
fn up_with(scratch: &Path, root: &Path, agent: &str, claude: &Path) -> (i32, String) {
    let home = scratch.join("home");
    fs::create_dir_all(home.join(".codex")).expect("home");
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .args([
            "--as", "launcher", "agents", "up", agent, "--once", "--json",
        ])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("MDKG_RUN_CLAUDE", claude)
        .output()
        .expect("run agents up");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn add_reviewer(root: &Path, name: &str) {
    ok(
        root,
        "launcher",
        &[
            "agents",
            "add",
            name,
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
}

/// The frames of an agent follow up to and including the `n`th
/// `turn.ended`, without `agent.state` frames.
fn turns_until(follow: &Follower, n: usize) -> Vec<Value> {
    let mut got = Vec::new();
    for _ in 0..n {
        got.extend(follow.until("turn.ended"));
    }
    got.retain(|e| e["type"] != "agent.state");
    got
}

/// Whether `seqs` rise strictly from 1: a filtered stream skips the `native`
/// events' seqs and never renumbers.
fn rising_from_one(seqs: &[u64]) -> bool {
    seqs.first() == Some(&1) && seqs.windows(2).all(|w| w[0] < w[1])
}

/// The turn numbers of a follow's `turn.started` frames, in order.
fn started_numbers(events: &[Value]) -> Vec<u64> {
    events
        .iter()
        .filter(|e| e["type"] == "turn.started")
        .map(|e| e["data"]["number"].as_u64().expect("number"))
        .collect()
}

#[test]
fn conformance_10_a_drain_lets_the_turn_finish_records_no_interruption_and_holds_nothing() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    assert!(lease_active(&root, "run:rev"));
    // While the turn runs, status names it from the run dir: its id, start,
    // harness pid and group, and when it last wrote output.
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["state"], "running", "{rev}");
    let running = running_turn(&rev);
    assert_turn_line(&root, "rev", &running);
    // A wait shorter than the turn: draining, exit 6, nothing killed.
    let (code, out) = stop(&root, &["rev", "--drain", "--wait", "1"]);
    assert_eq!(code, 6, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "msg.wait_timeout", "{out}");
    assert_eq!(out["data"]["agents"][0]["state"], "draining", "{out}");
    assert!(
        watch.group.child.try_wait().unwrap().is_none(),
        "{}",
        watch.err()
    );
    // The agent reads draining while its turn still runs.
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["state"], "draining", "{rev}");
    // The same turn, reported whole while the drain waits on it.
    let draining = running_turn(&rev);
    assert_eq!(draining["turn_id"], running["turn_id"], "{rev}");
    assert_eq!(draining["harness_pid"], running["harness_pid"], "{rev}");
    assert_turn_line(&root, "rev", &draining);
    fs::write(scratch.0.join("release"), "").unwrap();
    assert!(watch.exit().success(), "{}", watch.err());
    // The turn finished as it would have: replied, never interrupted.
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["state"], "stopped", "{rev}");
    assert_eq!(rev["last_turn"]["outcome"], "replied", "{rev}");
    let lines = index_lines(&repo, "rev");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[1]["outcome"], "replied", "{lines:?}");
    assert!(!lease_active(&root, "run:rev"));
    assert!(!repo.join(".git/mdkg/run/stop/rev.json").exists());
}

#[test]
fn conformance_12_a_client_re_attaches_from_agents_status() {
    use std::io::BufRead as _;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    send(&repo, "rev", "a held request", None);
    let claude = streaming_claude(&scratch.0);
    let mdkg = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, mdkg, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    // A client that knows nothing but the agent's name.
    let (out, rev) = status_agent(&root, "rev");
    let cursor = out["data"]["event_cursor"].as_str().expect("event cursor");
    let from = rev["follow_from"].as_str().expect("follow_from");
    let turn_id = rev["current_turn"]["turn_id"].as_str().expect("turn id");
    assert_eq!(
        from,
        format!("{turn_id}:{}", rev["current_turn"]["output_after"]),
        "{rev}"
    );
    let mut events = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&root)
        .arg("--root")
        .arg(&root)
        .args([
            "--as",
            "launcher",
            "msg",
            "watch",
            "--after",
            cursor,
            "--types",
            "mdkg.message.sent",
            "--json",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("msg watch");
    let stdout = events.stdout.take().expect("watch stdout");
    let (tx, sent) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let follow = Follower::start(&root, &["rev", "--follow", "--after", from]);
    fs::write(scratch.0.join("release"), "").unwrap();
    let output = turns_until(&follow, 1);
    // Picks up after what status had seen: no turn.started again.
    assert_ne!(output[0]["type"], "turn.started", "{output:?}");
    assert!(
        output
            .iter()
            .all(|e| e["turn"] == format!("/v1/agents/rev/turns/{turn_id}")),
        "{output:?}"
    );
    let end = output.last().expect("end");
    assert_eq!(end["data"]["outcome"], "replied", "{output:?}");
    // The turn's reply, on the event stream after the status read.
    let reply = loop {
        let line = sent
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the reply's event within a minute");
        let event: Value = serde_json::from_str(&line).expect("an event");
        if event["type"] == "mdkg.message.sent"
            && event["data"]["message"]["sender"]
                .as_str()
                .is_some_and(|s| s.ends_with("rev"))
        {
            break event;
        }
    };
    assert!(reply["seq"].is_u64() || reply["id"].is_string(), "{reply}");
    events.kill().ok();
    events.wait().ok();
    assert_eq!(follow.stop(), 0);
    let (code, _) = stop(&root, &["rev", "--drain", "--wait", "30"]);
    assert_eq!(code, 0);
    assert!(watch.exit().success(), "{}", watch.err());
}

#[test]
fn conformance_14_re_attach_across_turns_and_before_the_first() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    let claude = fixture("fake-claude.sh");
    // Never run: the first turn starts and ends before the follow attaches.
    let (_, rev) = status_agent(&root, "rev");
    let from = rev["follow_from"]
        .as_str()
        .expect("follow_from")
        .to_string();
    assert_eq!(from, "turn:1");
    send(&repo, "rev", "first", None);
    let (code, out) = up_with(&scratch.0, &root, "rev", &claude);
    assert_eq!(code, 0, "{out}");
    let follow = Follower::start(&root, &["rev", "--follow", "--after", &from]);
    let first = follow.next();
    assert_eq!(first["type"], "agent.state", "{first}");
    let one = turns_until(&follow, 1);
    assert_eq!(started_numbers(&one), [1], "{one:?}");
    assert_eq!(one[0]["type"], "turn.started", "{one:?}");
    send(&repo, "rev", "second", None);
    let (code, out) = up_with(&scratch.0, &root, "rev", &claude);
    assert_eq!(code, 0, "{out}");
    let two = turns_until(&follow, 1);
    assert_eq!(started_numbers(&two), [2], "{two:?}");
    assert_eq!(follow.stop(), 0);
    // Idle: a turn starts between the status read and the follow, and a
    // later one after it attaches. Both, in number order, no gap.
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["state"], "stopped", "{rev}");
    let from = rev["follow_from"]
        .as_str()
        .expect("follow_from")
        .to_string();
    assert!(from.ends_with(":end"), "{rev}");
    send(&repo, "rev", "third", None);
    let (code, out) = up_with(&scratch.0, &root, "rev", &claude);
    assert_eq!(code, 0, "{out}");
    let follow = Follower::start(&root, &["rev", "--follow", "--after", &from]);
    let first = follow.next();
    assert_eq!(first["type"], "agent.state", "{first}");
    let three = turns_until(&follow, 1);
    send(&repo, "rev", "fourth", None);
    let (code, out) = up_with(&scratch.0, &root, "rev", &claude);
    assert_eq!(code, 0, "{out}");
    let four = turns_until(&follow, 1);
    let both: Vec<Value> = three.into_iter().chain(four).collect();
    assert_eq!(started_numbers(&both), [3, 4], "{both:?}");
    // Each turn whole: from its turn.started, seq 1 upward, to its end,
    // with gaps only where native events were filtered out.
    for turn in [3, 4] {
        let id = both
            .iter()
            .find(|e| e["type"] == "turn.started" && e["data"]["number"] == turn)
            .expect("started")["turn"]
            .clone();
        let frames: Vec<&Value> = both.iter().filter(|e| e["turn"] == id).collect();
        let seqs: Vec<u64> = frames
            .iter()
            .map(|e| e["seq"].as_u64().expect("seq"))
            .collect();
        assert!(rising_from_one(&seqs), "{seqs:?} {both:?}");
        assert_eq!(
            frames.last().expect("frames")["type"],
            "turn.ended",
            "{both:?}"
        );
    }
    assert_eq!(follow.stop(), 0);
}

/// A Claude stand-in that alternates stdout text events with stderr
/// lines, four of each, then finishes as the fake.
fn interleaving_claude(scratch: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = scratch.join("interleaving-claude");
    let mut body = format!(
        "#!/bin/sh\n[ \"$1\" = auth ] && exec '{fake}' \"$@\"\n",
        fake = fixture("fake-claude.sh").display()
    );
    for (i, err) in (1..).zip(["err-1", "err-222", "err-33", "err-4444"]) {
        body.push_str(&format!(
            "echo '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"out-{i}\"}}]}}}}'\n\
             echo '{err}' >&2\n"
        ));
    }
    body.push_str(&format!(
        "exec '{fake}' \"$@\"\n",
        fake = fixture("fake-claude.sh").display()
    ));
    fs::write(&script, body).expect("interleaving claude");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("mode");
    script
}

#[test]
fn conformance_15_every_reader_sees_the_same_events_and_seq() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    let claude = interleaving_claude(&scratch.0);
    // Two readers attached before the turn.
    let a = Follower::start(&root, &["rev", "--follow", "--after", "turn:1"]);
    let b = Follower::start(&root, &["rev", "--follow", "--after", "turn:1"]);
    send(&repo, "rev", "a request", None);
    let (code, out) = up_with(&scratch.0, &root, "rev", &claude);
    assert_eq!(code, 0, "{out}");
    let seen_a = turns_until(&a, 1);
    let seen_b = turns_until(&b, 1);
    assert_eq!(seen_a, seen_b);
    let seqs: Vec<u64> = seen_a
        .iter()
        .map(|e| e["seq"].as_u64().expect("seq"))
        .collect();
    assert!(rising_from_one(&seqs), "{seqs:?}");
    // Within each pipe, the order it was written in.
    let texts = |kind: &str, prefix: &str| -> Vec<String> {
        seen_a
            .iter()
            .filter(|e| e["type"] == kind)
            .filter_map(|e| e["data"]["text"].as_str())
            .filter(|t| t.starts_with(prefix))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(texts("text", "out-"), ["out-1", "out-2", "out-3", "out-4"]);
    // The parser numbers stderr lines as it reads them. Distinct byte
    // counts identify the write order without keeping the lines' text.
    let stderr: Vec<&Value> = seen_a
        .iter()
        .filter(|e| e["type"] == "status" && e["data"]["source"] == "stderr")
        .collect();
    let lines: Vec<u64> = stderr
        .iter()
        .map(|e| e["data"]["line"].as_u64().expect("line"))
        .collect();
    assert_eq!(lines, [1, 2, 3, 4], "{stderr:?}");
    let bytes: Vec<u64> = stderr
        .iter()
        .map(|e| e["data"]["bytes"].as_u64().expect("bytes"))
        .collect();
    assert_eq!(bytes, [5, 7, 6, 8], "{stderr:?}");
    for e in &stderr {
        assert_eq!(e["data"]["class"], "unrecognized", "{e}");
    }
    assert_eq!(a.stop(), 0);
    assert_eq!(b.stop(), 0);
    // A reader that reconnects after an event gets the rest, identical.
    let id = seen_a[0]["data"]["turn_id"].as_str().expect("turn id");
    let cut = 3;
    let again = Follower::start(
        &root,
        &[
            "rev",
            "--follow",
            "--after",
            &format!("{id}:{}", seqs[cut - 1]),
        ],
    );
    let rest = turns_until(&again, 1);
    assert_eq!(rest, seen_a[cut..]);
    assert_eq!(again.stop(), 0);
    // --native adds events and changes no seq.
    let frames = |extra: &[&str]| -> Vec<Value> {
        let mut args = vec!["agents", "logs", "rev", "--turn", id];
        args.extend_from_slice(extra);
        let (code, out) = mdkg_out(&root, "launcher", &args);
        assert_eq!(code, 0, "{out}");
        out.lines()
            .map(|l| serde_json::from_str(l).expect("frame"))
            .collect()
    };
    let plain = frames(&[]);
    assert_eq!(plain, seen_a);
    let native = frames(&["--native"]);
    assert!(native.len() > plain.len(), "{native:?}");
    let shared: Vec<Value> = native
        .into_iter()
        .filter(|e| e["type"] != "native")
        .collect();
    assert_eq!(shared, plain);
}

#[test]
fn conformance_16_and_19_retention_and_recovery_from_the_turn_index() {
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    add_reviewer(&root, "rev");
    // 19: a crash right after the spawn reads interrupted, never running.
    send(&repo, "rev", "a held request", None);
    let claude = held_claude(&scratch.0);
    let bin = Path::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut watch = Watching::start(&scratch.0, &root, bin, &claude, &[]);
    watch.wait_for("turn start", |_| scratch.0.join("started").exists());
    watch.signal_group("-KILL");
    let _ = watch.exit();
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["last_turn"]["outcome"], "interrupted", "{rev}");
    let id1 = rev["last_turn"]["turn_id"]
        .as_str()
        .expect("turn id")
        .to_string();
    assert_eq!(index_lines(&repo, "rev").len(), 1, "no end line yet");
    // An agent follow sends the derived end.
    let follow = Follower::start(&root, &["rev", "--follow", "--after", "turn:1"]);
    let crashed = turns_until(&follow, 1);
    assert_eq!(crashed[0]["data"]["turn_id"], id1.as_str(), "{crashed:?}");
    let end = crashed.last().expect("end");
    assert_eq!(end["data"]["outcome"], "interrupted", "{crashed:?}");
    assert_eq!(follow.stop(), 0);
    let journal = repo.join(format!(".git/mdkg/run/rev/journals/{id1}.events.jsonl"));
    let kept = fs::read(&journal).expect("turn 1's journal");
    // A torn tail: a line the crash cut before its newline.
    let index = repo.join(".git/mdkg/run/rev/turns.jsonl");
    let mut torn = fs::OpenOptions::new().append(true).open(&index).unwrap();
    std::io::Write::write_all(&mut torn, br#"{"line":"start","turn_id":"torn","number":7"#)
        .unwrap();
    drop(torn);
    // Resume, then the next turn closes turn 1 without running it again,
    // as its own attempt, number 2, with its own journal.
    ok(&root, "launcher", &["agents", "resume", "rev"]);
    fs::remove_file(scratch.0.join("started")).ok();
    let fake = fixture("fake-claude.sh");
    let (code, out) = up_with(&scratch.0, &root, "rev", &fake);
    assert_eq!(code, 0, "{out}");
    let lines = index_lines(&repo, "rev");
    assert!(lines.iter().all(|l| l["turn_id"] != "torn"), "{lines:?}");
    let ends: Vec<&Value> = lines.iter().filter(|l| l["line"] == "end").collect();
    assert_eq!(ends[0]["turn_id"], id1.as_str(), "{lines:?}");
    assert_eq!(ends[0]["outcome"], "interrupted", "{lines:?}");
    let starts: Vec<u64> = lines
        .iter()
        .filter(|l| l["line"] == "start")
        .map(|l| l["number"].as_u64().unwrap())
        .collect();
    assert_eq!(starts, [1, 2], "{lines:?}");
    assert_eq!(
        fs::read(&journal).unwrap(),
        kept,
        "turn 1's journal changed"
    );
    // 16: a reader attaching just after a successful turn ends gets it.
    let (_, rev) = status_agent(&root, "rev");
    assert_eq!(rev["last_turn"]["number"], 2, "{rev}");
    assert_eq!(rev["last_turn"]["outcome"], "replied", "{rev}");
    let id2 = rev["last_turn"]["turn_id"].as_str().unwrap().to_string();
    let (code, out) = mdkg_out(
        &root,
        "launcher",
        &["agents", "logs", "rev", "--turn", &id2],
    );
    assert_eq!(code, 0, "{out}");
    let last: Value = serde_json::from_str(out.lines().last().expect("frames")).unwrap();
    assert_eq!(last["type"], "turn.ended", "{out}");
    assert_eq!(last["data"]["outcome"], "replied", "{out}");
    // Two more turns: the first is older than the last 3, so its output is
    // gone, and it still reads as ended with its outcome.
    for request in ["third", "fourth"] {
        send(&repo, "rev", request, None);
        let (code, out) = up_with(&scratch.0, &root, "rev", &fake);
        assert_eq!(code, 0, "{out}");
    }
    assert!(!journal.exists(), "turn 1's journal outlived retention");
    let (code, out) = mdkg(
        &root,
        "launcher",
        &["agents", "logs", "rev", "--turn", &id1],
    );
    assert_eq!(code, 3, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "api.output_gone", "{out}");
    let follow = Follower::start(&root, &["rev", "--follow", "--after", "turn:1"]);
    let all = turns_until(&follow, 4);
    assert_eq!(started_numbers(&all), [1, 2, 3, 4], "{all:?}");
    let gone = all
        .iter()
        .find(|e| e["type"] == "turn.ended" && e["data"]["output_gone"] == true)
        .expect("turn 1 as gone");
    assert_eq!(gone["data"]["outcome"], "interrupted", "{all:?}");
    assert_eq!(follow.stop(), 0);
}

/// A legacy inline entry with a bad field doesn't stop `edit --file`
/// replacing it, and `rm` on an inline-only agent says where to remove
/// its entry, without offering `edit`, which leaves it (review of
/// 73189c1d).
#[test]
fn an_inline_entry_is_replaced_by_file_and_rm_names_where_it_lives() {
    let (_scratch, repo) = make_repo(json!({
        "legacy": {"harness": "claude", "role": "worker", "cwd": 7},
        "inline": {"harness": "claude", "role": "worker"},
    }));
    let root = graph(&repo);
    let file = repo.join("legacy.json");
    fs::write(
        &file,
        json!({"schema":"mdkg.agent.v1", "harness":"claude", "role":"worker"}).to_string(),
    )
    .expect("file");
    let file = file.to_str().expect("utf-8").to_string();
    let out = ok(
        &root,
        "launcher",
        &["agents", "edit", "legacy", "--file", &file],
    );
    assert_eq!(out["ok"], true, "{out}");
    let (code, out) = mdkg(&root, "launcher", &["agents", "rm", "inline"]);
    assert_eq!(code, 3, "{out}");
    let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("remove agents.inline from"), "{out}");
    assert!(!hint.contains("agents edit"), "{out}");
}

/// Text `agents status` prints an agent's effective settings one field a
/// line, nested objects indented under their field, so no value reads as
/// another field's.
#[test]
fn agents_status_text_nests_effective_settings() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "rev",
            "--harness",
            "claude",
            "--role",
            "reviewer",
        ],
    );
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&root)
        .args(["--as", "launcher", "agents", "status"])
        .output()
        .expect("status");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| *l == "  effective:")
        .unwrap_or_else(|| panic!("no effective block: {text}"));
    // Its fields follow one indent deeper, and none is a flattened
    // `key=value` run.
    let block: Vec<&str> = lines[at + 1..]
        .iter()
        .take_while(|l| l.starts_with("    "))
        .copied()
        .collect();
    assert!(!block.is_empty(), "{text}");
    assert!(
        block.iter().any(|l| l.trim_start() == "harness: claude"),
        "{text}"
    );
    assert!(block.iter().all(|l| !l.contains("=layer=")), "{text}");
}

/// `agents turns` lists an agent's turns newest first, a page at a time,
/// or one by number, with each turn's derived outcome and its receipt;
/// `agents logs` lines carry the position `--after` resumes from.
#[test]
fn agents_turns_pages_newest_first_and_logs_lines_carry_their_position() {
    use std::io::Write as _;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "cx",
            "--harness",
            "codex",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "cx", "a request", None);
    let (code, events, err) = up_harnesses(&scratch.0, &root, "cx");
    assert_eq!(code, 0, "{events:?} {err}");
    // Three more ended turns, as the index records them.
    let index = repo.join(".git/mdkg/run/cx/turns.jsonl");
    // ids[n] is turn n's (turn 1 is the real one, read below).
    let mut ids = vec![String::new(), String::new()];
    for n in 2..=4u64 {
        let id = uuid::Uuid::now_v7().to_string();
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&index)
            .expect("index");
        for line in [
            json!({"line": "start", "turn_id": id, "number": n, "files": format!("turn-{n}"),
                "started_at": format!("2026-10-30T00:00:0{n}Z"), "supervisor_id": null,
                "host": "elsewhere", "pid": 1, "pid_started_at": "never"}),
            json!({"line": "end", "turn_id": id, "ended_at": format!("2026-10-30T00:01:0{n}Z"),
                "outcome": "idle"}),
        ] {
            writeln!(f, "{line}").expect("append");
        }
        ids.push(id);
    }
    // Not `mdkg`: its schema is checked against the generated one, which
    // the wave writes (schemas/ isn't committed on a lane branch).
    let mdkg = |root: &Path, actor: &str, args: &[&str]| -> (i32, Value) {
        let (code, out) = mdkg_out(root, actor, args);
        (
            code,
            serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out}")),
        )
    };
    let numbers = |out: &Value| -> Vec<u64> {
        out["data"]["turns"]
            .as_array()
            .expect("turns")
            .iter()
            .map(|t| t["number"].as_u64().expect("number"))
            .collect()
    };
    let (code, all) = mdkg(&root, "launcher", &["agents", "turns", "cx"]);
    assert_eq!(code, 0, "{all}");
    assert_eq!(all["schema"], "mdkg.agents.turns.v1", "{all}");
    assert_eq!(numbers(&all), [4, 3, 2, 1], "{all}");
    assert_eq!(all["data"]["next_before"], Value::Null, "{all}");
    let (_, page) = mdkg(
        &root,
        "launcher",
        &["agents", "turns", "cx", "--limit", "2"],
    );
    assert_eq!(numbers(&page), [4, 3], "{page}");
    assert_eq!(page["data"]["next_before"], 3, "{page}");
    let (_, page) = mdkg(
        &root,
        "launcher",
        &["agents", "turns", "cx", "--limit", "2", "--before", "3"],
    );
    assert_eq!(numbers(&page), [2, 1], "{page}");
    assert_eq!(page["data"]["next_before"], Value::Null, "{page}");
    let three = &all["data"]["turns"][1];
    assert_eq!(three["turn_id"], ids[3].as_str(), "{three}");
    assert_eq!(three["started"], "2026-10-30T00:00:03Z", "{three}");
    assert_eq!(three["ended"], "2026-10-30T00:01:03Z", "{three}");
    assert_eq!(
        (&three["state"], &three["outcome"], &three["receipt"]),
        (&json!("ended"), &json!("idle"), &Value::Null),
        "{three}"
    );
    // The real turn: its receipt is there, and its outcome is the receipt's.
    let (code, one) = mdkg(&root, "launcher", &["agents", "turns", "cx", "--turn", "1"]);
    assert_eq!(code, 0, "{one}");
    let first = &one["data"]["turns"][0];
    assert_eq!(numbers(&one), [1], "{one}");
    assert_eq!(first["state"], "ended", "{first}");
    assert!(first["outcome"].is_string(), "{first}");
    assert!(first["ended"].is_string(), "{first}");
    let receipt = first["receipt"].as_str().expect("a receipt");
    assert!(Path::new(receipt).is_file(), "{first}");
    // Its usage, from the receipt: Codex gives no cost, and says so.
    let usage = &first["usage"];
    assert_eq!(usage["breakdown"]["cost_usd"], "unreported", "{first}");
    assert_eq!(usage["cost_usd"], Value::Null, "{first}");
    assert!(usage["started_at"].is_string(), "{first}");
    assert!(usage["ended_at"].is_string(), "{first}");
    assert!(usage["duration_ms"].is_u64(), "{first}");
    // A turn with no receipt has none.
    assert_eq!(three["usage"], Value::Null, "{three}");
    // Refusals: no such turn, a bad limit, no such agent.
    let (code, none) = mdkg(&root, "launcher", &["agents", "turns", "cx", "--turn", "9"]);
    assert_ne!(code, 0, "{none}");
    assert_eq!(
        none["diagnostics"][0]["code"], "api.unknown_resource",
        "{none}"
    );
    let (code, bad) = mdkg(
        &root,
        "launcher",
        &["agents", "turns", "cx", "--limit", "0"],
    );
    assert_ne!(code, 0, "{bad}");
    assert_eq!(bad["diagnostics"][0]["code"], "usage.bad_value", "{bad}");
    let (code, who) = mdkg(&root, "launcher", &["agents", "turns", "nobody"]);
    assert_ne!(code, 0, "{who}");
    assert_eq!(who["diagnostics"][0]["code"], "run.unknown_agent", "{who}");
    // One implementation: on this same graph, the registry's handlers
    // give each request the CLI's data and diagnostic codes, so neither
    // the CLI's binding of its arguments nor its errors can drift.
    let mut options = mdkg_api::Options::default();
    options.launcher_ops = mdkg_run::ops::OPS;
    let kernel = mdkg_api::Kernel::new(options);
    let graph = kernel
        .open(&root, mdkg_api::OpenOptions::default())
        .expect("open the graph");
    // The environment the CLI's process had: this one's, run in `root`.
    let mut inputs = mdkg_api::CallInputs::default();
    inputs.env.home = std::env::var_os("HOME").map(PathBuf::from);
    inputs.env.xdg_config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    inputs.env.cwd = Some(root.clone());
    let call = graph
        .call_via_with(
            mdkg_api::Caller::this_process(),
            Some("launcher".into()),
            mdkg_api::Transport::Library,
            None,
            inputs,
        )
        .expect("a call");
    let codes = |diagnostics: &[mdkg_api::Diagnostic]| -> Value {
        diagnostics.iter().map(|d| json!(d.code.as_str())).collect()
    };
    // Through the registry, the only public entry.
    let run = |op: &'static mdkg_api::OpSpec, body: Value| {
        call.run(op.name, &mdkg_api::Request { op: op.name, body })
    };
    let turns = mdkg_run::ops::OPS
        .iter()
        .find(|op| op.name == "agents.turns")
        .expect("agents turns' row");
    let cli_codes = |out: &Value| -> Value {
        out["diagnostics"]
            .as_array()
            .map(|ds| ds.iter().map(|d| d["code"].clone()).collect())
            .unwrap_or_else(|| json!([]))
    };
    type Ask = (Option<u64>, Option<u64>, Option<u64>);
    for (agent, (limit, before, turn), args) in [
        ("cx", (None, None, None) as Ask, &[][..]),
        ("cx", (Some(2), None, None), &["--limit", "2"]),
        (
            "cx",
            (Some(2), Some(3), None),
            &["--limit", "2", "--before", "3"],
        ),
        ("cx", (None, None, Some(1)), &["--turn", "1"]),
        ("cx", (None, None, Some(9)), &["--turn", "9"]),
        ("cx", (Some(0), None, None), &["--limit", "0"]),
        (
            "cx",
            (None, Some(2), Some(1)),
            &["--before", "2", "--turn", "1"],
        ),
        ("nobody", (None, None, None), &[]),
    ] {
        let mut argv = vec!["agents", "turns", agent];
        argv.extend_from_slice(args);
        let (_, cli) = mdkg(&root, "launcher", &argv);
        let api = run(
            turns,
            json!({"agent": agent, "limit": limit, "before": before, "turn": turn}),
        );
        let data = serde_json::to_value(&api.data).expect("data");
        assert_eq!(cli["data"], data, "{argv:?}: {cli}");
        assert_eq!(cli_codes(&cli), codes(&api.diagnostics), "{argv:?}: {cli}");
        assert_eq!(cli["ok"], api.failure.is_none(), "{argv:?}: {cli}");
    }
    let (_, cli) = mdkg(&root, "launcher", &["agents", "list"]);
    let api = run(
        mdkg_api::find("agents.list").expect("agents list's row"),
        json!({}),
    );
    let data = serde_json::to_value(&api.data).expect("data");
    assert_eq!(cli["data"], data, "{cli} {:?}", api.diagnostics);
    assert_eq!(cli_codes(&cli), codes(&api.diagnostics), "{cli}");
    // Each logs line's position resumes after that line.
    let turn_id = first["turn_id"].as_str().expect("id").to_string();
    let lines = |args: &[&str]| -> Vec<Value> {
        let (code, out) = mdkg_out(&root, "launcher", args);
        assert_eq!(code, 0, "{out}");
        out.lines()
            .map(|l| serde_json::from_str(l).expect("a JSON line"))
            .collect()
    };
    let log = lines(&["agents", "logs", "cx", "--turn", &turn_id]);
    assert!(log.len() >= 2, "{log:?}");
    for line in &log {
        assert_eq!(
            line["position"],
            format!("{turn_id}:{}", line["seq"]),
            "{line}"
        );
    }
    let position = log[0]["position"].as_str().expect("position");
    let rest = lines(&[
        "agents", "logs", "cx", "--turn", &turn_id, "--after", position,
    ]);
    assert_eq!(rest, log[1..], "{rest:?}");
}

/// A synthesized line's position is one a resume honours: a purged turn's
/// `turn.ended` and an interrupted turn's give `<turn_id>:end`, so a resume
/// from either starts with the next turn and never sees it again; the
/// purged turn's synthesized `turn.started` gives none.
#[test]
fn synthesized_lines_resume_past_their_turn_and_are_never_repeated() {
    use std::io::Write as _;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "cx",
            "--harness",
            "codex",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "cx", "a request", None);
    let (code, events, err) = up_harnesses(&scratch.0, &root, "cx");
    assert_eq!(code, 0, "{events:?} {err}");
    let run = repo.join(".git/mdkg/run/cx");
    let mut index = fs::OpenOptions::new()
        .append(true)
        .open(run.join("turns.jsonl"))
        .expect("index");
    // Turn 2: ended, its journal purged. Turn 3: a journal that stops after
    // the harness started, its launcher on another host (interrupted).
    let purged = uuid::Uuid::now_v7().to_string();
    let cut = uuid::Uuid::now_v7().to_string();
    // Its pid is this test's, which runs but never with that start time:
    // pid 1 is another user's process, which can't be read in place and so
    // never proves its launcher gone.
    for (n, id, end) in [(2u64, &purged, true), (3, &cut, false)] {
        writeln!(
            index,
            "{}",
            json!({"line": "start", "turn_id": id, "number": n, "files": format!("turn-{n}"),
                "started_at": "2026-10-30T00:00:00Z", "supervisor_id": null,
                "host": "elsewhere", "pid": std::process::id(), "pid_started_at": "never"})
        )
        .expect("start");
        if end {
            writeln!(
                index,
                "{}",
                json!({"line": "end", "turn_id": id, "ended_at": "2026-10-30T00:00:01Z",
                    "outcome": "idle"})
            )
            .expect("end");
        }
    }
    drop(index);
    let uri = format!("/v1/agents/cx/turns/{cut}");
    let journal: String = [
        json!({"schema": "mdkg.api.turn_output.v1", "turn": uri, "seq": 1,
            "time": "2026-10-30T00:00:00.000Z", "type": "turn.started",
            "data": {"turn_id": cut, "number": 3}}),
        json!({"schema": "mdkg.api.turn_output.v1", "turn": uri, "seq": 2,
            "time": "2026-10-30T00:00:00.001Z", "type": "harness.starting",
            "data": {"harness": "codex"}}),
    ]
    .iter()
    .map(|l| format!("{l}\n"))
    .collect();
    fs::write(run.join(format!("journals/{cut}.events.jsonl")), journal).expect("journal");
    let lines = |f: &Follower, kind: &str| -> Vec<Value> {
        f.until(kind)
            .into_iter()
            .filter(|e| e["type"] != "agent.state")
            .collect()
    };
    let positions =
        |got: &[Value]| -> Vec<Value> { got.iter().map(|e| e["position"].clone()).collect() };
    // From turn 2: the purged turn, then the interrupted one.
    let follow = Follower::start(&root, &["cx", "--follow", "--after", "turn:2"]);
    let two = lines(&follow, "turn.ended");
    assert_eq!(
        positions(&two),
        [Value::Null, json!(format!("{purged}:end"))],
        "{two:?}"
    );
    assert_eq!(two[1]["data"]["output_gone"], true, "{two:?}");
    let three = lines(&follow, "turn.ended");
    assert_eq!(
        positions(&three),
        [
            json!(format!("{cut}:1")),
            json!(format!("{cut}:2")),
            json!(format!("{cut}:end"))
        ],
        "{three:?}"
    );
    assert_eq!(follow.stop(), 0);
    // Resuming from the purged turn's end starts with turn 3.
    let follow = Follower::start(
        &root,
        &["cx", "--follow", "--after", &format!("{purged}:end")],
    );
    let next = lines(&follow, "turn.ended");
    assert_eq!(next[0]["data"]["number"], 3, "{next:?}");
    assert_eq!(next.len(), 3, "{next:?}");
    assert_eq!(follow.stop(), 0);
    // Resuming from the interrupted turn's end shows nothing of it again.
    let follow = Follower::start(&root, &["cx", "--follow", "--after", &format!("{cut}:end")]);
    let mut again = Vec::new();
    while let Ok(line) = follow.lines.recv_timeout(std::time::Duration::from_secs(3)) {
        let event: Value = serde_json::from_str(&line).expect("frame");
        if event["type"] != "agent.state" {
            again.push(event);
        }
    }
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(follow.stop(), 0);
    // And one turn, followed: its synthesized end once, and nothing when
    // resumed from that end.
    let (code, out) = mdkg_out(
        &root,
        "launcher",
        &["agents", "logs", "cx", "--turn", &cut, "--follow"],
    );
    assert_eq!(code, 0, "{out}");
    let one: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("frame"))
        .collect();
    assert_eq!(
        positions(&one),
        [
            json!(format!("{cut}:1")),
            json!(format!("{cut}:2")),
            json!(format!("{cut}:end"))
        ],
        "{out}"
    );
    let resumed = format!("{cut}:end");
    let (code, out) = mdkg_out(
        &root,
        "launcher",
        &[
            "agents", "logs", "cx", "--turn", &cut, "--follow", "--after", &resumed,
        ],
    );
    assert_eq!((code, out.as_str()), (0, ""), "{out}");
}

/// Review of 7de881a3: a follower never synthesizes an end (whose
/// `<turn_id>:end` position skips the rest of the turn on a resume) for a
/// turn it can't prove over. A journal it can't read just now isn't purged,
/// and a turn whose launcher still lives isn't over because its supervisor
/// record doesn't show it running (a failed record write leaves it idle).
#[test]
fn a_follower_never_ends_a_turn_it_cannot_prove_over() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "cx",
            "--harness",
            "codex",
            "--role",
            "reviewer",
        ],
    );
    send(&repo, "cx", "a request", None);
    let (code, events, err) = up_harnesses(&scratch.0, &root, "cx");
    assert_eq!(code, 0, "{events:?} {err}");
    let run = repo.join(".git/mdkg/run/cx");
    let host = String::from_utf8(
        Command::new("uname")
            .arg("-n")
            .output()
            .expect("uname")
            .stdout,
    )
    .expect("host")
    .trim()
    .to_string();
    // Turn 2: ended, its journal retained but unreadable for now. Turn 3:
    // started by a launcher that's alive (this test), under a supervisor
    // whose record never showed the agent running, with no end yet.
    let unreadable = uuid::Uuid::now_v7().to_string();
    let live = uuid::Uuid::now_v7().to_string();
    let mut index = fs::OpenOptions::new()
        .append(true)
        .open(run.join("turns.jsonl"))
        .expect("index");
    writeln!(
        index,
        "{}",
        json!({"line": "start", "turn_id": unreadable, "number": 2, "files": "turn-2",
            "started_at": "2026-10-30T00:00:00Z", "supervisor_id": null,
            "host": "elsewhere", "pid": 1, "pid_started_at": "never"})
    )
    .expect("start");
    writeln!(
        index,
        "{}",
        json!({"line": "end", "turn_id": unreadable, "ended_at": "2026-10-30T00:00:01Z",
            "outcome": "replied"})
    )
    .expect("end");
    writeln!(
        index,
        "{}",
        json!({"line": "start", "turn_id": live, "number": 3, "files": "turn-3",
            "started_at": "2026-10-30T00:00:02Z", "supervisor_id": "sup-gone",
            "host": host, "pid": std::process::id(), "pid_started_at": null})
    )
    .expect("start");
    drop(index);
    let journal = |id: &str, n: u64| -> String {
        let uri = format!("/v1/agents/cx/turns/{id}");
        [
            json!({"schema": "mdkg.api.turn_output.v1", "turn": uri, "seq": 1,
                "time": "2026-10-30T00:00:00.000Z", "type": "turn.started",
                "data": {"turn_id": id, "number": n}}),
            json!({"schema": "mdkg.api.turn_output.v1", "turn": uri, "seq": 2,
                "time": "2026-10-30T00:00:00.001Z", "type": "harness.starting",
                "data": {"harness": "codex"}}),
        ]
        .iter()
        .map(|l| format!("{l}\n"))
        .collect()
    };
    let unreadable_path = run.join(format!("journals/{unreadable}.events.jsonl"));
    fs::write(&unreadable_path, journal(&unreadable, 2)).expect("journal");
    fs::write(
        run.join(format!("journals/{live}.events.jsonl")),
        journal(&live, 3),
    )
    .expect("journal");
    fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o000)).expect("chmod");
    let quiet = |f: &Follower| -> Vec<Value> {
        let mut got = Vec::new();
        while let Ok(line) = f.lines.recv_timeout(std::time::Duration::from_secs(3)) {
            let event: Value = serde_json::from_str(&line).expect("frame");
            if event["type"] != "agent.state" {
                got.push(event);
            }
        }
        got
    };
    let lines = |f: &Follower, kind: &str| -> Vec<Value> {
        f.until(kind)
            .into_iter()
            .filter(|e| e["type"] != "agent.state")
            .collect()
    };
    let positions =
        |got: &[Value]| -> Vec<Value> { got.iter().map(|e| e["position"].clone()).collect() };
    let follow = Follower::start(&root, &["cx", "--follow", "--after", "turn:2"]);
    // The unreadable journal: no purged turn, no end, nothing past it.
    let early = quiet(&follow);
    assert!(early.is_empty(), "{early:?}");
    // Readable again: all of it, then its end.
    fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o644)).expect("chmod");
    let two = lines(&follow, "turn.ended");
    assert_eq!(
        positions(&two),
        [
            json!(format!("{unreadable}:1")),
            json!(format!("{unreadable}:2")),
            json!(format!("{unreadable}:end"))
        ],
        "{two:?}"
    );
    assert_eq!(two[2]["data"]["output_gone"], Value::Null, "{two:?}");
    // The live turn: its lines, and no end while its launcher lives.
    let three: Vec<Value> = (0..2)
        .map(|_| {
            loop {
                let e = follow.next();
                if e["type"] != "agent.state" {
                    break e;
                }
            }
        })
        .collect();
    assert_eq!(
        positions(&three),
        [json!(format!("{live}:1")), json!(format!("{live}:2"))],
        "{three:?}"
    );
    let more = quiet(&follow);
    assert!(more.is_empty(), "{more:?}");
    // Status re-attaches to it, and a default follow starts with it.
    let (_, cx) = status_agent(&root, "cx");
    assert_eq!(cx["current_turn"]["turn_id"], live.as_str(), "{cx}");
    assert_eq!(cx["follow_from"], format!("{live}:2"), "{cx}");
    let default = Follower::start(&root, &["cx", "--follow"]);
    let got: Vec<Value> = (0..2)
        .map(|_| {
            loop {
                let e = default.next();
                if e["type"] != "agent.state" {
                    break e;
                }
            }
        })
        .collect();
    assert_eq!(
        positions(&got),
        [json!(format!("{live}:1")), json!(format!("{live}:2"))],
        "{got:?}"
    );
    let rest = quiet(&default);
    assert!(rest.is_empty(), "{rest:?}");
    assert_eq!(default.stop(), 0);
    // One turn followed: the same.
    let one = Follower::start(&root, &["cx", "--turn", &live, "--follow"]);
    let got = quiet(&one);
    assert_eq!(
        positions(&got),
        [json!(format!("{live}:1")), json!(format!("{live}:2"))],
        "{got:?}"
    );
    // Its end line is terminal evidence: now both end it, once.
    let mut index = fs::OpenOptions::new()
        .append(true)
        .open(run.join("turns.jsonl"))
        .expect("index");
    writeln!(
        index,
        "{}",
        json!({"line": "end", "turn_id": live, "ended_at": "2026-10-30T00:00:03Z",
            "outcome": "replied"})
    )
    .expect("end");
    drop(index);
    for f in [&follow, &one] {
        let end = lines(f, "turn.ended");
        assert_eq!(positions(&end), [json!(format!("{live}:end"))], "{end:?}");
        assert_eq!(end[0]["data"]["outcome"], "replied", "{end:?}");
    }
    assert_eq!(follow.stop(), 0);
    assert_eq!(one.stop(), 0);
    // One turn followed whose journal can't be read at first: it waits,
    // then sends all of it.
    fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o000)).expect("chmod");
    let one = Follower::start(&root, &["cx", "--turn", &unreadable, "--follow"]);
    let early = quiet(&one);
    assert!(early.is_empty(), "{early:?}");
    fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o644)).expect("chmod");
    let all = lines(&one, "turn.ended");
    assert_eq!(
        positions(&all),
        [
            json!(format!("{unreadable}:1")),
            json!(format!("{unreadable}:2")),
            json!(format!("{unreadable}:end"))
        ],
        "{all:?}"
    );
    assert_eq!(one.stop(), 0);
}

/// A turn whose final message is exactly NO_REPLY ends `no_reply`, not
/// `replied`: in `agents up --json`, the index's end line, the journal's
/// `turn.ended` and `agents status` last_turn, with no `reply` and no
/// `reply_id`; the mail shown is still acked.
#[test]
fn a_no_reply_turn_ends_no_reply_everywhere() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
            "--policy",
            "{\"trigger\":\"manual\"}",
        ],
    );
    send(&repo, "writer", "The first request.", None);
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(
        events[0]["data"]["turn"]["outcome"], "replied",
        "{events:?}"
    );
    assert!(
        events[0]["data"]["turn"]["reply_id"].is_string(),
        "{events:?}"
    );
    fs::write(repo.join(".worktrees/writer/fake-reply"), "NO_REPLY").expect("reply");
    send(&repo, "writer", "Nothing to answer.", None);
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    let turn = &events[0]["data"]["turn"];
    assert_eq!(turn["outcome"], "no_reply", "{events:?}");
    assert!(turn.get("reply").is_none(), "{events:?}");
    assert!(turn.get("reply_id").is_none(), "{events:?}");
    let lines = index_lines(&repo, "writer");
    let end = lines.last().expect("an end line");
    assert_eq!(
        (&end["line"], &end["outcome"]),
        (&json!("end"), &json!("no_reply")),
        "{lines:?}"
    );
    let turn_id = end["turn_id"].as_str().expect("turn id");
    let journal = fs::read_to_string(repo.join(format!(
        ".git/mdkg/run/writer/journals/{turn_id}.events.jsonl"
    )))
    .expect("journal");
    let ended: Value = journal
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("journal line"))
        .find(|e| e["type"] == "turn.ended")
        .expect("turn.ended");
    turn_output_conforms(&ended);
    assert_eq!(ended["data"]["outcome"], "no_reply", "{ended}");
    let (_, writer) = status_agent(&root, "writer");
    assert_eq!(writer["last_turn"]["outcome"], "no_reply", "{writer}");
    let inbox = ok(&root, "writer", &["msg", "inbox"]);
    assert_eq!(inbox["data"]["messages"], json!([]), "{inbox}");
}

/// A turn that already answered its mail itself (a handoff to its sender in
/// its context, by MCP or the CLI) has its final message kept, not imported
/// as a second reply: the recipient gets one message, the turn ends
/// `no_reply` and the shown mail is acked. Mail to someone else, or a
/// question to the sender, doesn't count (review of 710641d2).
#[test]
fn a_turn_that_already_mailed_its_recipient_imports_no_second_reply() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
            "--policy",
            "{\"trigger\":\"manual\"}",
        ],
    );
    let lane = repo.join(".worktrees/writer");
    let mdkg = env!("CARGO_BIN_EXE_mdkg");
    // The turn's own mail: to `to`, of `kind`, in the context of the mail
    // the turn was shown (the newest unacked message's).
    let mails = |to: &str, kind: &str| {
        fs::write(
            lane.join("fake-send"),
            format!(
                "ctx=$('{mdkg}' --as writer msg inbox --json | sed -n 's/.*\"contextId\": *\"\\([^\"]*\\)\".*/\\1/p' | tail -n 1)\n\
                 '{mdkg}' --as writer msg send --to {to} --kind {kind} --context \"$ctx\" --text 'mid-turn' --json\n"
            ),
        )
        .expect("fake-send")
    };
    let from_writer = || {
        let inbox = ok(
            &root,
            "peer",
            &["msg", "inbox", "--all", "--from", "writer"],
        );
        inbox["data"]["messages"]
            .as_array()
            .expect("messages")
            .len()
    };
    // The first turn makes the worktree; it mails no one and replies.
    send(&repo, "writer", "The first request.", None);
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(
        events[0]["data"]["turn"]["outcome"], "replied",
        "{events:?}"
    );
    assert_eq!(from_writer(), 1);
    // Mail to someone else: the reply is still imported.
    mails("orchestrator", "handoff");
    send(&repo, "writer", "Tell the orchestrator.", None);
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(
        events[0]["data"]["turn"]["outcome"], "replied",
        "{events:?}"
    );
    assert_eq!(from_writer(), 2);
    // A question to the sender in the same context isn't an answer: the
    // final message is still imported (review of 710641d2).
    mails("peer", "question");
    send(&repo, "writer", "Ask me something first.", None);
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    assert_eq!(
        events[0]["data"]["turn"]["outcome"], "replied",
        "{events:?}"
    );
    assert!(
        fs::read_to_string(lane.join("fake-send.out"))
            .unwrap_or_default()
            .contains("\"ok\": true"),
        "the question was sent"
    );
    assert_eq!(from_writer(), 4, "the question and the reply");
    // A handoff to the sender itself: no second reply. The final message
    // holds a credential, which the retained receipt must not keep, as it
    // was never imported through the mail filters (review of 8a8ff4b8).
    mails("peer", "handoff");
    let secret = concat!("https://someone:SYNTHETIC_SKIPPED", "@example.test/d");
    fs::write(lane.join("fake-reply"), format!("done; {secret}")).expect("fake-reply");
    send(&repo, "writer", "Hand it back.", None);
    let (code, events) = up(&repo, &["writer"]);
    assert_eq!(code, 0, "{events:?}");
    let turn = &events[0]["data"]["turn"];
    assert_eq!(turn["outcome"], "no_reply", "{events:?}");
    assert!(turn.get("reply_id").is_none(), "{events:?}");
    assert!(
        fs::read_to_string(lane.join("fake-send.out"))
            .unwrap_or_default()
            .contains("\"ok\": true"),
        "the handoff was sent"
    );
    assert_eq!(from_writer(), 5, "the handoff alone, not a second reply");
    let receipt = turn["receipt"]["path"].as_str().expect("receipt path");
    let receipt = fs::read_to_string(receipt).expect("receipt");
    assert!(
        receipt.contains("not imported: the turn already mailed its recipient"),
        "{receipt}"
    );
    assert!(!receipt.contains("SYNTHETIC_SKIPPED"), "{receipt}");
    assert!(
        receipt.contains("withheld: not imported, as the turn already mailed its recipient"),
        "{receipt}"
    );
    let inbox = ok(&root, "writer", &["msg", "inbox"]);
    assert_eq!(
        inbox["data"]["messages"],
        json!([]),
        "the shown mail was acked"
    );
}

/// A SIGTERM during a continuous `agents up`'s startup git (here a
/// worker's `git worktree add`) waits for that git, then stops before any
/// worker takes a turn, even with mail queued (reviews of 9e274d1f and
/// 64b6b93e). That no turn starts once the handler has run, whatever the
/// timing, is supervise::control's an_external_flag_stops_at_once.
#[test]
fn sigterm_during_startup_git_stops_before_any_turn_is_admitted() {
    use std::os::unix::fs::PermissionsExt;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "w",
            "--harness",
            "claude",
            "--role",
            "worker",
        ],
    );
    send(&repo, "w", "queued work", None);
    let dir = &scratch.0;
    let real = String::from_utf8(
        Command::new("/bin/sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("sh")
            .stdout,
    )
    .expect("utf-8");
    let shim = dir.join("shim");
    fs::create_dir_all(&shim).expect("shim");
    fs::write(
        shim.join("git"),
        format!(
            "#!/bin/sh\n\
             case \" $* \" in *' worktree add '*)\n\
             : > '{in_add}'\n\
             n=0; while [ ! -e '{release}' ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n+1)); done ;;\n\
             esac\n\
             exec {real} \"$@\"\n",
            in_add = dir.join("in-add").display(),
            release = dir.join("release").display(),
            real = real.trim(),
        ),
    )
    .expect("shim");
    fs::set_permissions(shim.join("git"), fs::Permissions::from_mode(0o755)).expect("chmod");
    let claude = dir.join("claude");
    fs::write(
        &claude,
        format!("#!/bin/sh\n: > '{}'\nexit 1\n", dir.join("ran").display()),
    )
    .expect("claude");
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).expect("chmod");
    let home = dir.join("home");
    fs::create_dir_all(home.join(".codex")).expect("home");
    let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut command)
        .current_dir(&root)
        .arg("--root")
        .arg(&root)
        .args(["--as", "launcher", "agents", "up", "w", "--wait", "1"])
        .env(
            "PATH",
            format!(
                "{}:{}",
                shim.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("MDKG_RUN_CLAUDE", &claude)
        .stdout(std::process::Stdio::null())
        .stderr(fs::File::create(dir.join("up.err")).expect("stderr"));
    // However the test ends, agents up and the held git end too: the guard
    // kills their group, and the git shim's wait is bounded (60 s).
    let mut up = Group::spawn(&mut command, dir);
    let err = || fs::read_to_string(dir.join("up.err")).unwrap_or_default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !dir.join("in-add").exists() {
        assert!(
            up.child.try_wait().expect("wait").is_none(),
            "agents up ended before its worktree add: {}",
            err()
        );
        assert!(
            std::time::Instant::now() < deadline,
            "no worktree add: {}",
            err()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = Command::new("/bin/kill")
        .args(["-TERM", &up.child.id().to_string()])
        .status();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        up.child.try_wait().expect("wait").is_none(),
        "agents up died under its git: {}",
        err()
    );
    fs::write(dir.join("release"), "").expect("release");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        if let Some(status) = up.child.try_wait().expect("wait") {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agents up never stopped: {}",
            err()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(status.success(), "{status:?}: {}", err());
    assert!(
        !dir.join("ran").exists(),
        "a turn was admitted after the SIGTERM: {}",
        err()
    );
    let inbox = ok(&root, "w", &["msg", "inbox"]);
    assert_eq!(
        inbox["data"]["messages"].as_array().map(Vec::len),
        Some(1),
        "{inbox}"
    );
}

#[test]
fn delivery_flag_sets_shape_without_losing_other_policy_fields() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let added = ok(
        &root,
        "launcher",
        &[
            "agents",
            "add",
            "writer",
            "--harness",
            "claude",
            "--role",
            "worker",
            "--policy",
            "{\"timeout\":90}",
            "--delivery",
            "digest",
        ],
    );
    assert_eq!(added["data"]["definition"]["policy"]["shape"], "digest");
    assert_eq!(added["data"]["definition"]["policy"]["timeout"], 90);
    let edited = ok(
        &root,
        "launcher",
        &["agents", "edit", "writer", "--delivery", "batch"],
    );
    assert_eq!(edited["data"]["definition"]["policy"]["shape"], "batch");
    assert_eq!(edited["data"]["definition"]["policy"]["timeout"], 90);
}

#[test]
fn named_once_uses_the_digest_policy() {
    let (_dir, repo) = make_repo(
        json!({"writer": {"harness":"claude", "role":"worker", "reports_to":"coordinator", "policy":{"shape":"digest"}}}),
    );
    send(&repo, "writer", "first topic", None);
    send(&repo, "writer", "second topic", None);
    let (code, events) = up(&repo, &["writer", "--dry-run"]);
    assert_eq!(code, 0, "{events:?}");
    let turn = &events[0]["data"]["turn"];
    let prompt = turn["prompt"].as_str().expect("prompt");
    assert!(
        prompt.contains("first topic") && prompt.contains("second topic"),
        "{prompt}"
    );
    assert!(
        prompt.contains("final reply goes to coordinator"),
        "{prompt}"
    );
}

#[test]
fn prepare_materializes_file_workers_for_every_harness_and_is_idempotent() {
    for harness in ["claude", "codex", "opencode"] {
        let (_dir, repo) = make_repo(json!({}));
        let root = graph(&repo);
        sh(&repo, &["branch", "prep-base", "main"]);
        let base = git_text(&repo, &["rev-parse", "prep-base"]);
        let path = root.join(".mdkg/config.json");
        let mut cfg: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        cfg["orchestration"] = json!({"worktree":".workers/{agent}","branch":"work/{agent}"});
        fs::write(path, cfg.to_string()).unwrap();
        fs::create_dir_all(root.join(".mdkg/agents")).unwrap();
        fs::write(
            root.join(".mdkg/agents/writer.json"),
            json!({
                "schema":"mdkg.agent.v1", "harness":harness, "role":"worker",
                "worktree":true,"base":"prep-base"
            })
            .to_string(),
        )
        .unwrap();
        sh(&root, &["add", ".mdkg"]);
        sh(&root, &["commit", "-qm", "configure preparation"]);
        let first = ok(&root, "launcher", &["agents", "prepare", "writer"]);
        let cwd = PathBuf::from(first["data"]["cwd"].as_str().unwrap());
        assert_eq!(cwd, fs::canonicalize(repo.join(".workers/writer")).unwrap());
        assert_eq!(git_text(&cwd, &["branch", "--show-current"]), "work/writer");
        assert_eq!(git_text(&cwd, &["rev-parse", "HEAD"]), base);
        let state_path = repo.join(".git/mdkg/run/writer.json");
        let bytes = fs::read(&state_path).unwrap();
        let state: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(state["turns"], 0, "{state}");
        assert_eq!(state["work_base"]["commit"], base, "{state}");
        assert!(!repo.join(".git/mdkg/run/supervisors").exists());
        assert!(!repo.join(".git/mdkg/run/progress").exists());
        fs::create_dir_all(cwd.join(".claude")).unwrap();
        fs::write(cwd.join(".claude/settings.json"), "{\"prepared\":true}\n").unwrap();
        let second = ok(&root, "launcher", &["agents", "prepare", "writer"]);
        assert_eq!(first["data"], second["data"]);
        assert_eq!(fs::read(state_path).unwrap(), bytes);
        assert_eq!(
            fs::read_to_string(cwd.join(".claude/settings.json")).unwrap(),
            "{\"prepared\":true}\n"
        );
    }
}

#[test]
fn prepare_preserves_used_file_worker_state_at_the_resolved_worktree() {
    for harness in ["claude", "codex", "opencode"] {
        let (_dir, repo) = make_repo(json!({}));
        let root = graph(&repo);
        fs::create_dir_all(root.join(".mdkg/agents")).unwrap();
        let definition = root.join(".mdkg/agents/writer.json");
        fs::write(
            &definition,
            json!({"schema":"mdkg.agent.v1", "harness":harness,
                "role":"worker", "worktree":true})
            .to_string(),
        )
        .unwrap();
        sh(&root, &["add", ".mdkg"]);
        sh(&root, &["commit", "-qm", "configure used worker"]);
        let first = ok(&root, "launcher", &["agents", "prepare", "writer"]);
        let path = repo.join(".git/mdkg/run/writer.json");
        let mut saved: mdkg_run::AgentState =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        saved.session = Some("fixture-session".into());
        saved.user_session = true;
        saved.commit_refused = Some("fixture commit needs review".into());
        saved.turns = 7;
        saved.cursor = Some(91);
        let cwd = PathBuf::from(first["data"]["cwd"].as_str().unwrap());
        saved.spec.pinned = Some(mdkg_session::state::Pinned {
            top: cwd.clone(),
            git_dir: PathBuf::from(git_text(&cwd, &["rev-parse", "--absolute-git-dir"])),
        });
        let base = saved.work_base.as_mut().unwrap();
        base.notes
            .push("fixture base note retained after restart".into());
        base.turns = 3;
        let bytes = serde_json::to_vec_pretty(&saved).unwrap();
        fs::write(&path, &bytes).unwrap();
        let second = ok(&root, "launcher", &["agents", "prepare", "writer"]);
        assert_eq!(first["data"], second["data"]);
        assert_eq!(fs::read(&path).unwrap(), bytes, "{harness}");

        // A genuine execution change still uses the launcher's invalidation
        // rules; only the provisional launcher cwd must be ignored.
        let replacement = if harness == "claude" {
            "codex"
        } else {
            "claude"
        };
        let mut changed: Value = serde_json::from_slice(&fs::read(&definition).unwrap()).unwrap();
        changed["harness"] = json!(replacement);
        fs::write(&definition, changed.to_string()).unwrap();
        sh(&root, &["add", ".mdkg"]);
        sh(&root, &["commit", "-qm", "change worker execution"]);
        ok(&root, "launcher", &["agents", "prepare", "writer"]);
        let updated: mdkg_run::AgentState =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(updated.session.is_none());
        assert!(!updated.user_session);
        assert!(updated.commit_refused.is_none());
        assert_eq!(updated.work_base, saved.work_base);
        assert_eq!(updated.spec.pinned, saved.spec.pinned);
        assert_eq!((updated.turns, updated.cursor), (saved.turns, saved.cursor));
    }
}

/// A supervisor that finds the graph checkout frozen by a graph writer
/// mid-commit (the graph-worktree lock held, Git's index lock present)
/// waits for the writer, records `sync_waited`, and runs. Held past
/// `coordination.agents.sync_lock_wait_s`, it exits 4 saying it waited.
#[test]
fn a_starting_supervisor_waits_for_a_graph_writer_mid_commit() {
    use std::time::{Duration, Instant};
    let (_dir, repo) = make_repo(json!({"rev":{"harness":"claude","role":"reviewer"}}));
    let root = graph(&repo);
    let git_dir = git_text(&root, &["rev-parse", "--absolute-git-dir"]);
    let index_lock = PathBuf::from(git_dir.trim()).join("index.lock");
    let lock_path = repo.join(".git/mdkg/graph-worktree.lock");
    let hold = || {
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "simulates a graph worktree writer in mid-commit"
        )]
        file.lock().unwrap();
        fs::write(&index_lock, b"a commit in progress").unwrap();
        file
    };
    let holder = hold();
    let writer = {
        let index_lock = index_lock.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            fs::remove_file(&index_lock).unwrap();
            drop(holder);
        })
    };
    let started = Instant::now();
    let (code, events) = up(&repo, &["rev"]);
    writer.join().unwrap();
    assert_eq!(code, 0, "{events:?}");
    assert!(started.elapsed() >= Duration::from_millis(900));
    let (kinds, _) = lifecycle(&root);
    assert!(kinds.iter().any(|k| k == "sync_waited"), "{kinds:?}");
    // Past the bound: one second, then exit 4.
    let path = root.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    cfg["coordination"]["agents"] = json!({"sync_lock_wait_s": 1});
    fs::write(&path, cfg.to_string()).unwrap();
    commit_graph_config(&root);
    let holder = hold();
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 4, "{events:?}");
    let shown = format!("{events:?}");
    assert!(shown.contains("index.lock"), "{shown}");
    assert!(shown.contains("waited 1 s for a graph writer"), "{shown}");
    drop(holder);
    fs::remove_file(&index_lock).unwrap();
}

/// A graph writer that holds the graph-write lock over a clean checkout
/// is waited for too, and a supervisor that waited runs what the writer
/// committed, not what it read before: here the writer removes the
/// agent, so the `--once` start refuses it instead of running its old
/// definition.
#[test]
fn a_supervisor_that_waited_for_a_graph_writer_runs_what_it_committed() {
    use std::time::{Duration, Instant};
    let (_dir, repo) = make_repo(json!({
        "rev": {"harness":"claude","role":"reviewer"},
        "other": {"harness":"claude","role":"reviewer"}
    }));
    let root = graph(&repo);
    let lock_path = repo.join(".git/mdkg/graph-worktree.lock");
    fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let holder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "simulates a graph worktree writer"
    )]
    holder.lock().unwrap();
    let writer = {
        let root = root.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            let path = root.join(".mdkg/config.json");
            let mut cfg: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            cfg["agents"].as_object_mut().unwrap().remove("rev");
            fs::write(&path, cfg.to_string()).unwrap();
            commit_graph_config(&root);
            drop(holder);
        })
    };
    let started = Instant::now();
    let (code, events) = up(&repo, &["rev"]);
    writer.join().unwrap();
    assert!(started.elapsed() >= Duration::from_millis(900));
    assert_eq!(code, 3, "{events:?}");
    let refusal = events.last().expect("a refusal");
    assert_eq!(refusal["ok"], false, "{refusal}");
    assert_eq!(
        refusal["diagnostics"][0]["code"], "run.unknown_agent",
        "{refusal}"
    );
    // Nothing pending: the remaining agent starts at once.
    let (code, events) = up(&repo, &["other"]);
    assert_eq!(code, 0, "{events:?}");
}

#[test]
fn prepare_refuses_a_held_turn_lease_without_writing_worker_state() {
    let (_dir, repo) =
        make_repo(json!({"writer":{"harness":"claude","role":"worker","worktree":true}}));
    let root = graph(&repo);
    ok(&root, "launcher", &["agents", "prepare", "writer"]);
    let state_path = repo.join(".git/mdkg/run/writer.json");
    let bytes = fs::read(&state_path).unwrap();
    let trees = git_text(&repo, &["worktree", "list", "--porcelain"]);
    ok(&root, "other-launcher", &["claim", "run:writer"]);
    let (code, reply) = mdkg(&root, "launcher", &["agents", "prepare", "writer"]);
    assert_ne!(code, 0, "{reply}");
    assert_eq!(
        reply["diagnostics"][0]["code"], "coord.lease_held",
        "{reply}"
    );
    assert_eq!(fs::read(&state_path).unwrap(), bytes);
    assert_eq!(git_text(&repo, &["worktree", "list", "--porcelain"]), trees);
    ok(&root, "other-launcher", &["release", "run:writer"]);
    ok(&root, "launcher", &["agents", "prepare", "writer"]);
    // Preparation must release its lease on success as well as refusal.
    ok(&root, "other-launcher", &["claim", "run:writer"]);
    ok(&root, "other-launcher", &["release", "run:writer"]);
}

#[test]
fn prepare_reuses_legacy_inline_state_and_refuses_saved_only_or_cwd() {
    let (_dir, repo) = make_repo(
        json!({"writer":{"harness":"claude","role":"worker","worktree":true},"local":{"harness":"claude","role":"worker","cwd":"."}}),
    );
    let root = graph(&repo);
    let before = git_text(&repo, &["worktree", "list", "--porcelain"]);
    for (name, code) in [
        ("missing", "run.unknown_agent"),
        ("local", "run.unsupported"),
    ] {
        let (exit, out) = mdkg(&root, "launcher", &["agents", "prepare", name]);
        assert_ne!(exit, 0);
        assert_eq!(out["diagnostics"][0]["code"], code, "{out}");
        assert_eq!(
            git_text(&repo, &["worktree", "list", "--porcelain"]),
            before
        );
        assert!(!repo.join(format!(".git/mdkg/run/{name}.json")).exists());
    }
    let first = ok(&root, "launcher", &["agents", "prepare", "writer"]);
    let bytes = fs::read(repo.join(".git/mdkg/run/writer.json")).unwrap();
    assert_eq!(
        ok(&root, "launcher", &["agents", "prepare", "writer"])["data"],
        first["data"]
    );
    assert_eq!(
        fs::read(repo.join(".git/mdkg/run/writer.json")).unwrap(),
        bytes
    );
    let path = root.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    cfg["agents"].as_object_mut().unwrap().remove("writer");
    fs::write(path, cfg.to_string()).unwrap();
    commit_graph_config(&root);
    let (code, out) = mdkg(&root, "launcher", &["agents", "prepare", "writer"]);
    assert_ne!(code, 0);
    assert_eq!(out["diagnostics"][0]["code"], "run.unsupported", "{out}");
    assert_eq!(
        fs::read(repo.join(".git/mdkg/run/writer.json")).unwrap(),
        bytes
    );
}

#[test]
fn prepare_refuses_inside_a_turn_before_making_worktree_or_state() {
    let (_dir, repo) =
        make_repo(json!({"writer":{"harness":"claude","role":"worker","worktree":true}}));
    let root = graph(&repo);
    let out = isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(&root))
        .args([
            "--root",
            root.to_str().unwrap(),
            "--as",
            "launcher",
            "agents",
            "prepare",
            "writer",
            "--json",
        ])
        .env(mdkg_ops::caller::TURN_MARK, "fixture-turn")
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success());
    assert_eq!(
        value["diagnostics"][0]["code"], "run.turn_active",
        "{value}"
    );
    // The refusal names its rule: a mark with no live turn proves no caller.
    let message = value["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("no live launcher turn"), "{value}");
    assert!(!repo.join(".worktrees/writer").exists());
    assert!(!repo.join(".git/mdkg/run/writer.json").exists());
}

/// `agents prepare` from inside a live launcher turn, as `as` with the
/// turn `actor`'s record live and working in `turn_cwd`.
fn prepare_in_turn(root: &Path, turn_cwd: &Path, actor: &str, as_: &str, mark: &str) -> Value {
    prepare_in_turn_with(root, turn_cwd, actor, as_, mark, |_| ())
}

/// [`prepare_in_turn`], letting `alter` change the live turn's record
/// while the test still holds its lock.
fn prepare_in_turn_with(
    root: &Path,
    turn_cwd: &Path,
    actor: &str,
    as_: &str,
    mark: &str,
    alter: impl FnOnce(&Path),
) -> Value {
    let common = mdkg_coord_sqlite::git::common_dir(root).expect("common");
    let _turn = mdkg_session::hooks::record_turn_context(
        &common,
        mark,
        &mdkg_session::hooks::TurnContext {
            actor: actor.into(),
            harness: mdkg_session::Harness::Claude,
            session: Some("s".into()),
            cwd: turn_cwd.to_path_buf(),
            starting_head: None,
        },
    )
    .expect("live turn");
    alter(&mdkg_session::hooks::dir(&common).join(format!("turns/{mark}.json")));
    let out = isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(root))
        .args(["--root", root.to_str().expect("utf-8 root"), "--as", as_])
        .args(["agents", "prepare", "writer", "--json"])
        .env(mdkg_ops::caller::TURN_MARK, mark)
        .output()
        .expect("mdkg runs");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn prepare_inside_a_turn_is_for_the_agents_reports_to_or_the_orchestrator_role() {
    let (_dir, repo) = make_repo(json!({
        "writer":{"harness":"claude","role":"worker","worktree":true,"reports_to":"lead"}
    }));
    let root = graph(&repo);
    let refused = |out: &Value, code: &str, rule: &str| {
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], code, "{out}");
        let message = out["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(message.contains(rule), "{rule}: {out}");
        assert!(!repo.join(".git/mdkg/run/writer.json").exists(), "{out}");
    };
    // Neither its reports_to nor the orchestrator role.
    let out = prepare_in_turn(&root, &root, "stranger", "stranger", "turn-stranger");
    refused(
        &out,
        "run.turn_active",
        "neither writer's reports_to nor the holder of role:orchestrator",
    );
    assert!(!repo.join(".worktrees/writer").exists());
    // Acting as the reports_to from someone else's turn proves nothing.
    let out = prepare_in_turn(&root, &root, "stranger", "lead", "turn-posing");
    refused(
        &out,
        "run.turn_active",
        "the caller acts as lead, but the live turn is stranger's",
    );
    // The agent itself, from its own turn.
    let out = prepare_in_turn(&root, &root, "writer", "writer", "turn-self");
    refused(&out, "run.turn_active", "can't prepare its own worktree");
    assert!(!repo.join(".worktrees/writer").exists());

    // Its reports_to, from its live turn: the worktree up uses.
    let out = prepare_in_turn(&root, &root, "lead", "lead", "turn-lead");
    assert_eq!(out["ok"], true, "{out}");
    let cwd = PathBuf::from(out["data"]["cwd"].as_str().expect("cwd"));
    assert_eq!(cwd, repo.join(".worktrees/writer"));
    assert_eq!(
        git_text(&cwd, &["symbolic-ref", "--short", "HEAD"]),
        "agent/writer"
    );

    // The holder of role:orchestrator, from its live turn; it verifies.
    ok(&root, "boss", &["claim", "role:orchestrator"]);
    let out = prepare_in_turn(&root, &root, "boss", "boss", "turn-boss");
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["cwd"].as_str(), cwd.to_str());
    // A role it doesn't hold any more grants nothing.
    ok(&root, "boss", &["release", "role:orchestrator"]);
    let out = prepare_in_turn(&root, &root, "boss", "boss", "turn-boss-2");
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "run.turn_active", "{out}");

    // Never the calling turn's own worktree.
    let out = prepare_in_turn(&root, &cwd, "lead", "lead", "turn-lead-inside");
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "run.cwd_outside", "{out}");
}

#[test]
fn prepare_inside_a_turn_refuses_a_local_authority_override_and_a_borrowed_turn_mark() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    fs::create_dir_all(root.join(".mdkg/agents")).unwrap();
    fs::write(
        root.join(".mdkg/agents/writer.json"),
        json!({"schema":"mdkg.agent.v1","harness":"codex","role":"worker",
               "worktree":true,"reports_to":"lead","sandbox":"workspace-write"})
        .to_string(),
    )
    .unwrap();
    sh(&root, &["add", ".mdkg/agents/writer.json"]);
    sh(&root, &["commit", "-qm", "configure writer"]);
    let refused = |out: &Value, rule: &str| {
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "run.turn_active", "{out}");
        let message = out["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(message.contains(rule), "{rule}: {out}");
        assert!(!repo.join(".worktrees/writer").exists(), "{out}");
        assert!(!repo.join(".git/mdkg/run/writer.json").exists(), "{out}");
    };

    // A machine-local setting that widens the committed sandbox.
    let local = repo.join(".git/mdkg/config.local.json");
    for widened in [
        json!({"agents":{"writer":{"sandbox":"danger-full-access"}}}),
        json!({"agents":{"writer":{"approvals":"never"}}}),
    ] {
        fs::write(&local, widened.to_string()).unwrap();
        let out = prepare_in_turn(&root, &root, "lead", "lead", "turn-local");
        refused(&out, "differ from its committed definition");
    }
    fs::remove_file(&local).unwrap();

    // A live turn mark whose launcher isn't this caller's ancestor: a
    // sibling process stands in for another turn's launcher.
    let mut sibling = Command::new("sleep").arg("60").spawn().expect("sleep");
    let lstart = Command::new("/bin/ps")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &sibling.id().to_string()])
        .output()
        .expect("ps");
    let started = String::from_utf8_lossy(&lstart.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(!started.is_empty(), "the sibling's start time");
    let out = prepare_in_turn_with(&root, &root, "lead", "lead", "turn-borrowed", |record| {
        let mut turn: Value =
            serde_json::from_slice(&fs::read(record).expect("turn record")).expect("json");
        turn["launcher_process"] = json!({"pid": sibling.id(), "started": started});
        fs::write(record, turn.to_string()).expect("rewrite turn record");
    });
    let _ = sibling.kill();
    let _ = sibling.wait();
    refused(&out, "doesn't run under the launcher of the turn");

    // One launcher running another live turn too (a multi-agent `agents
    // up`): which turn the caller serves is ambiguous, so it refuses.
    let common = mdkg_coord_sqlite::git::common_dir(&root).expect("common");
    let busy = mdkg_session::hooks::record_turn_context(
        &common,
        "turn-busy",
        &mdkg_session::hooks::TurnContext {
            actor: "other".into(),
            harness: mdkg_session::Harness::Codex,
            session: None,
            cwd: root.clone(),
            starting_head: None,
        },
    )
    .expect("a second live turn");
    let out = prepare_in_turn(&root, &root, "lead", "lead", "turn-shared");
    refused(&out, "runs another live turn too");
    drop(busy);

    // Unaltered, its reports_to prepares it.
    let out = prepare_in_turn(&root, &root, "lead", "lead", "turn-lead");
    assert_eq!(out["ok"], true, "{out}");
}

/// A live-turn record for `mark`'s turn as `actor`, launched by `launcher`
/// and naming no process yet, as the runner writes it before the gate.
fn seam_record(actor: &str, mark: &str, launcher: &str) -> String {
    json!({
        "schema": "mdkg.seam.live_turn.v1", "turn_id": mark, "actor": actor,
        "worktree": "/", "harness": "claude", "mark": mark,
        "launcher": {"pid": "LAUNCHER", "started": ""},
        "boot_id": mdkg_session::host::this_boot(),
    })
    .to_string()
    .replace("\"LAUNCHER\"", launcher)
}

/// Runs `script` as a harness of `mark`'s turn, started through the real
/// gate with this test as its launcher, and returns the gate's output.
fn gated_harness(common: &Path, actor: &str, mark: &str, script: &str) -> std::process::Output {
    use std::os::unix::process::CommandExt as _;
    let record = mdkg_session::hooks::dir(common).join(format!("turns/{mark}.seam"));
    fs::write(
        &record,
        seam_record(actor, mark, &std::process::id().to_string()),
    )
    .expect("record");
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .args(["agents", "turn", "gate"])
        .arg(&record)
        .arg(std::process::id().to_string())
        .args(["--", "/bin/sh", "-c", script])
        .process_group(0)
        .output()
        .expect("the gate runs");
    let named: Value = serde_json::from_slice(&fs::read(&record).expect("record")).expect("json");
    assert!(named["process"]["pid"].as_u64().is_some(), "{named}");
    fs::remove_file(&record).expect("the runner's removal");
    out
}

fn envelope(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn the_turn_gate_starts_nothing_for_another_launcher() {
    let (dir, repo) = make_repo(json!({}));
    let common = mdkg_coord_sqlite::git::common_dir(&repo).expect("common");
    let turns = mdkg_session::hooks::dir(&common).join("turns");
    fs::create_dir_all(&turns).unwrap();
    let record = turns.join("t-gate.seam");
    let sentinel = dir.0.join("ran");
    let gate = |launcher: u32| {
        isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .args(["agents", "turn", "gate"])
            .arg(&record)
            .arg(launcher.to_string())
            .args(["--", "/usr/bin/touch"])
            .arg(&sentinel)
            .output()
            .expect("the gate runs")
    };
    // The record names another launcher than the gate's parent (this test).
    fs::write(&record, seam_record("writer", "t-gate", "1")).unwrap();
    let out = gate(std::process::id());
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(!sentinel.exists(), "the harness never ran");
    let left: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert!(left["process"].is_null(), "{left}");
    // Its parent isn't the launcher it was told of.
    fs::write(
        &record,
        seam_record("writer", "t-gate", &std::process::id().to_string()),
    )
    .unwrap();
    let out = gate(1);
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(!sentinel.exists(), "the harness never ran");
    // Its launcher, recorded: it names itself, then runs the harness.
    let out = gate(std::process::id());
    assert!(out.status.success(), "{out:?}");
    assert!(sentinel.exists());
    let named: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert!(named["process"]["pid"].as_u64().is_some(), "{named}");
    assert!(
        !named["process"]["started"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "{named}"
    );
    // A harness that can't be started: the gate named itself, then takes
    // its name back out, so the runner ends the turn not_started.
    fs::write(
        &record,
        seam_record("writer", "t-gate", &std::process::id().to_string()),
    )
    .unwrap();
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .args(["agents", "turn", "gate"])
        .arg(&record)
        .arg(std::process::id().to_string())
        .args(["--"])
        .arg(dir.0.join("no-such-harness"))
        .output()
        .expect("the gate runs");
    assert_eq!(out.status.code(), Some(127), "{out:?}");
    let left: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert!(left["process"].is_null(), "{left}");
    assert_eq!(left["actor"], "writer", "{left}");
}

#[test]
fn an_in_turn_prepare_binds_to_its_nearest_harness_and_no_other() {
    let (_dir, repo) = make_repo(json!({
        "writer":{"harness":"claude","role":"worker","worktree":true,"reports_to":"lead"}
    }));
    let root = graph(&repo);
    let common = mdkg_coord_sqlite::git::common_dir(&root).expect("common");
    let context = |actor: &str| mdkg_session::hooks::TurnContext {
        actor: actor.into(),
        harness: mdkg_session::Harness::Claude,
        session: Some("s".into()),
        cwd: root.clone(),
        starting_head: None,
    };
    // One launcher (this test, as `agents up` is) runs three live turns.
    let _lead = mdkg_session::hooks::record_turn_context(&common, "turn-lead", &context("lead"))
        .expect("lead's turn");
    let _other = mdkg_session::hooks::record_turn_context(&common, "turn-other", &context("other"))
        .expect("other's turn");
    let _writer =
        mdkg_session::hooks::record_turn_context(&common, "turn-writer", &context("writer"))
            .expect("writer's turn");
    let mdkg = env!("CARGO_BIN_EXE_mdkg");
    let prepare = |as_: &str, mark: &str| {
        format!(
            "MDKG_RUN_TURN={mark} '{mdkg}' --root '{}' --as {as_} agents prepare writer --json",
            root.display()
        )
    };
    let refused = |out: &Value, rule: &str| {
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "run.turn_active", "{out}");
        let message = out["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(message.contains(rule), "{rule}: {out}");
        assert!(!repo.join(".git/mdkg/run/writer.json").exists(), "{out}");
    };

    // With no harness on its path, the launcher rule (option B): a launcher
    // running several turns can't say which one the caller serves.
    let out = envelope(
        &isolated(Command::new("/bin/sh").args(["-c", &prepare("lead", "turn-lead")]))
            .output()
            .expect("sh"),
    );
    refused(&out, "runs another live turn too");

    // The worker's own harness: bound to its turn, and refused as before.
    let out = envelope(&gated_harness(
        &common,
        "writer",
        "turn-writer",
        &prepare("writer", "turn-writer"),
    ));
    refused(&out, "can't prepare its own worktree");

    // A harness of another turn nested inside lead's (a worker its harness
    // started) can't borrow lead's mark: its nearest harness is other's.
    let inner = mdkg_session::hooks::dir(&common).join("turns/turn-other.seam");
    let nested = format!(
        "printf '%s' '{}' > '{inner}'; '{mdkg}' agents turn gate '{inner}' $$ -- /bin/sh -c \"{}\"",
        seam_record("other", "turn-other", "'$$'"),
        prepare("lead", "turn-lead").replace('"', "\\\""),
        inner = inner.display(),
    );
    let out = envelope(&gated_harness(&common, "lead", "turn-lead", &nested));
    refused(&out, "another turn than its turn mark names");
    fs::remove_file(&inner).expect("inner record");

    // The writer's harness writes a record with lead's actor and live mark
    // naming a process it started, which a real gate verifies: that
    // process isn't a child of lead's launcher, so it can't act as lead.
    let forged = mdkg_session::hooks::dir(&common).join("turns/forged.seam");
    let forging = format!(
        "printf '%s' '{}' > '{forged}'; '{mdkg}' agents turn gate '{forged}' $$ -- /bin/sh -c \"{}\"",
        seam_record("lead", "turn-lead", "'$$'"),
        prepare("lead", "turn-lead").replace('"', "\\\""),
        forged = forged.display(),
    );
    let out = envelope(&gated_harness(&common, "writer", "turn-writer", &forging));
    refused(&out, "a harness its turn mark's launcher didn't start");
    fs::remove_file(&forged).expect("forged record");

    // Lead's own harness, beside the other live turns of its launcher: bound
    // to lead's turn, it prepares the agent lead coordinates.
    let out = envelope(&gated_harness(
        &common,
        "lead",
        "turn-lead",
        &prepare("lead", "turn-lead"),
    ));
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(
        out["data"]["cwd"].as_str().map(PathBuf::from),
        Some(repo.join(".worktrees/writer"))
    );
}

#[test]
fn a_harness_its_supervisor_left_running_stays_inside_its_turn() {
    use std::os::unix::process::CommandExt as _;
    let (dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    fs::create_dir_all(root.join(".mdkg/agents")).unwrap();
    fs::write(
        root.join(".mdkg/agents/writer.json"),
        json!({"schema":"mdkg.agent.v1","harness":"claude","role":"worker","worktree":true})
            .to_string(),
    )
    .unwrap();
    sh(&root, &["add", ".mdkg/agents/writer.json"]);
    sh(&root, &["commit", "-qm", "configure writer"]);
    ok(&root, "launcher", &["agents", "prepare", "writer"]);
    let d = dir.0.join("signals");
    fs::create_dir_all(&d).unwrap();
    let harness = dir.0.join("orphan-harness.sh");
    // It records its pid and the record as it saw it on its first
    // instruction, waits, then lists mail as a person with its turn mark
    // taken out, so only the turn's records can tell it's inside a turn.
    let turns =
        mdkg_session::hooks::dir(&mdkg_coord_sqlite::git::common_dir(&root).expect("common"))
            .join("turns");
    fs::write(
        &harness,
        format!(
            "#!/bin/sh\nif [ \"$1\" = auth ]; then printf '%s\\n' '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\n\
             cat '{turns}'/*.seam > '{d}/record'\necho $$ > '{d}/pid'\ncat >/dev/null\n\
             until [ -f '{d}/go' ]; do sleep 0.05; done\n\
             /usr/bin/env -u MDKG_RUN_TURN -u MDKG_ACTOR '{mdkg}' --root '{root}' --as human:peer msg list --json > '{d}/list.json' 2> '{d}/list.err'\n\
             : > '{d}/listed'\nuntil [ -f '{d}/exit' ]; do sleep 0.05; done\n\
             printf '%s\\n' '{{\"type\":\"result\",\"result\":\"NO_REPLY\"}}'\n",
            turns = turns.display(),
            d = d.display(),
            mdkg = env!("CARGO_BIN_EXE_mdkg"),
            root = root.display(),
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&harness, fs::Permissions::from_mode(0o755)).unwrap();
    let mut supervisor = isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(&root))
        .args(["--root", root.to_str().unwrap(), "--as", "launcher"])
        .args([
            "agents", "up", "writer", "--once", "--prompt", "Wait.", "--json",
        ])
        .env("MDKG_RUN_CLAUDE", &harness)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .expect("agents up");
    let wait_for = |file: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !d.join(file).exists() {
            assert!(std::time::Instant::now() < deadline, "no {file}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    wait_for("pid");
    std::thread::sleep(std::time::Duration::from_millis(200));
    let pid: u32 = fs::read_to_string(d.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The gate named the harness before its first instruction ran.
    let seen: Value = serde_json::from_slice(&fs::read(d.join("record")).unwrap()).unwrap();
    assert_eq!(seen["process"]["pid"], pid, "{seen}");
    assert_eq!(seen["process"]["group"], pid, "{seen}");
    assert_eq!(seen["actor"], "writer", "{seen}");
    let lstart = Command::new("/bin/ps")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    assert_eq!(
        seen["process"]["started"].as_str().map(str::trim),
        Some(String::from_utf8_lossy(&lstart.stdout).trim()),
        "{seen}"
    );
    // The supervisor's whole group, its group guard with it, killed: the
    // harness, in a group of its own, runs on with no launcher.
    let group = rustix::process::Pid::from_raw(supervisor.id() as i32).expect("pid");
    rustix::process::kill_process_group(group, rustix::process::Signal::KILL).expect("killed");
    let _ = supervisor.wait();
    std::thread::sleep(std::time::Duration::from_secs(3));
    let alive = |pid: u32| {
        rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid as i32).expect("pid"))
            .is_ok()
    };
    assert!(alive(pid), "the orphaned harness still runs");
    fs::write(d.join("go"), "").unwrap();
    wait_for("listed");
    let listed = fs::read_to_string(d.join("list.json")).unwrap();
    let listed: Value = serde_json::from_str(&listed).unwrap_or_else(|_| {
        panic!(
            "{listed}\n{}",
            fs::read_to_string(d.join("list.err")).unwrap_or_default()
        )
    });
    assert_eq!(listed["ok"], false, "{listed}");
    assert_eq!(
        listed["diagnostics"][0]["code"], "run.turn_active",
        "{listed}"
    );
    // The same person, outside the harness, lists.
    let out = ok(&root, "human:peer", &["msg", "list"]);
    assert_eq!(out["ok"], true, "{out}");
    // Those checks only read: the orphan's record and marker stay.
    let seams = || -> Vec<std::path::PathBuf> {
        fs::read_dir(&turns)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "seam"))
            .collect()
    };
    let orphan = seams();
    assert_eq!(orphan.len(), 1, "{orphan:?}");
    let marker = turns.join(format!("{}.json", seen["mark"].as_str().expect("mark")));
    assert!(marker.is_file(), "{}", marker.display());
    fs::write(d.join("exit"), "").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!alive(pid));
    // The next supervisor of the actor finds that turn gone and removes its
    // record and marker before its own turn starts: its harness sees only
    // its own record.
    for f in ["pid", "record", "listed"] {
        fs::remove_file(d.join(f)).unwrap();
    }
    // The killed turn is interrupted: the operator resumes it first.
    ok(&root, "launcher", &["agents", "resume", "writer"]);
    let restarted = isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(&root))
        .args(["--root", root.to_str().unwrap(), "--as", "launcher"])
        .args([
            "agents", "up", "writer", "--once", "--prompt", "Again.", "--json",
        ])
        .env("MDKG_RUN_CLAUDE", &harness)
        .output()
        .expect("agents up again");
    let again: u32 = fs::read_to_string(d.join("pid"))
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&restarted.stdout)))
        .trim()
        .parse()
        .unwrap();
    let seen: Value = serde_json::from_slice(&fs::read(d.join("record")).unwrap())
        .expect("only the restarted turn's record");
    assert_eq!(seen["process"]["pid"], again, "{seen}");
    assert_ne!(again, pid);
    assert!(!orphan[0].exists(), "{}", orphan[0].display());
    assert!(!marker.exists(), "{}", marker.display());
    assert!(seams().is_empty(), "{:?}", seams());
}

#[test]
fn each_harness_and_a_launch_wrapper_start_after_their_record_and_a_setsid_tool_stays_in_the_turn()
{
    use std::os::unix::fs::PermissionsExt;
    let (scratch, repo) = make_repo(json!({}));
    let root = graph(&repo);
    let common = mdkg_coord_sqlite::git::common_dir(&root).expect("common");
    let turns_dir = mdkg_session::hooks::dir(&common).join("turns");
    let wrapper = fake_wrapper(&scratch.0);
    let home = scratch.0.join("home");
    fs::create_dir_all(home.join(".codex")).expect("home");
    for (harness, role) in [
        ("claude", "reviewer"),
        ("codex", "reviewer"),
        ("opencode", "worker"),
    ] {
        let agent = format!("g-{harness}");
        ok(
            &root,
            "launcher",
            &[
                "agents",
                "add",
                &agent,
                "--harness",
                harness,
                "--role",
                role,
            ],
        );
        for wrapped in [false, true] {
            let config = home.join(".config/mdkg/config.json");
            if wrapped {
                user_wrapper(&scratch.0, &wrapper);
            } else {
                let _ = fs::remove_file(&config);
            }
            let out = scratch.0.join(format!("{harness}-{wrapped}"));
            fs::create_dir_all(&out).unwrap();
            // On the turn's first instruction: the record as it is, its own
            // pid, then a tool in a session of its own that a person's
            // command runs in, its turn mark taken out. Not on the checks
            // before the turn: Claude's auth status, OpenCode's preflight.
            let stub = scratch.0.join(format!("stub-{harness}.sh"));
            fs::write(
                &stub,
                format!(
                    "#!/bin/sh\no='{out}'\n\
                     case \"$1\" in auth|--version|serve|api) exec '{fake}' \"$@\";; esac\n\
                     if [ -n \"$MDKG_RUN_TURN\" ] && [ ! -f \"$o/pid\" ]; then\n\
                     cat '{turns}'/*.seam > \"$o/record\"; echo $$ > \"$o/pid\"\n\
                     /usr/bin/env -u MDKG_RUN_TURN -u MDKG_ACTOR /usr/bin/perl -MPOSIX -e \
                     'POSIX::setsid() > 0 or die \"setsid: $!\"; print STDERR getpgrp(), \"\\n\"; exec @ARGV or die' \
                     '{mdkg}' --root '{root}' --as human:peer msg list --json > \"$o/list.json\" 2> \"$o/list.err\"\n\
                     fi\nexec '{fake}' \"$@\"\n",
                    out = out.display(),
                    turns = turns_dir.display(),
                    mdkg = env!("CARGO_BIN_EXE_mdkg"),
                    root = root.display(),
                    fake = fixture(&format!("fake-{harness}.sh")).display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            send(&repo, &agent, "gated request", None);
            let run = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
                .current_dir(&root)
                .arg("--root")
                .arg(&root)
                .args([
                    "--as", "launcher", "agents", "up", &agent, "--once", "--json",
                ])
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_DATA_HOME", home.join(".local/share"))
                .env("CODEX_HOME", home.join(".codex"))
                .env("MDKG_RUN_CLAUDE", &stub)
                .env("MDKG_RUN_CODEX", &stub)
                .env("MDKG_RUN_OPENCODE", &stub)
                .output()
                .expect("agents up");
            let label = format!("{harness}, wrapped: {wrapped}");
            assert_eq!(
                run.status.code(),
                Some(0),
                "{label}: {}{}",
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr)
            );
            let pid: u32 = fs::read_to_string(out.join("pid"))
                .unwrap_or_else(|_| panic!("{label}: the harness never ran"))
                .trim()
                .parse()
                .unwrap();
            // The gate named the process before its first instruction ran:
            // the harness itself, or the wrapper that execs it.
            let seen: Value = serde_json::from_slice(&fs::read(out.join("record")).unwrap())
                .unwrap_or_else(|e| panic!("{label}: one record: {e}"));
            assert_eq!(seen["actor"], agent.as_str(), "{label}: {seen}");
            assert_eq!(seen["harness"], harness, "{label}: {seen}");
            assert_eq!(seen["process"]["pid"], pid, "{label}: {seen}");
            assert_eq!(seen["process"]["group"], pid, "{label}: {seen}");
            assert!(
                seen["process"]["started"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
                "{label}: {seen}"
            );
            // The tool left the harness's group, and is still inside its turn.
            let err = fs::read_to_string(out.join("list.err")).unwrap();
            let group: u32 = err
                .lines()
                .next()
                .and_then(|l| l.trim().parse().ok())
                .unwrap_or_else(|| panic!("{label}: {err}"));
            assert_ne!(group, pid, "{label}");
            let listed: Value = serde_json::from_slice(&fs::read(out.join("list.json")).unwrap())
                .unwrap_or_else(|e| panic!("{label}: {e}: {err}"));
            assert_eq!(listed["ok"], false, "{label}: {listed}");
            assert_eq!(
                listed["diagnostics"][0]["code"], "run.turn_active",
                "{label}: {listed}"
            );
            // The runner removed its record at the turn's end.
            let left: Vec<_> = fs::read_dir(&turns_dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|x| x == "seam"))
                .collect();
            assert!(left.is_empty(), "{label}: {left:?}");
        }
    }
}

#[test]
fn prepare_then_up_keeps_project_settings_until_the_first_harness_call() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    fs::create_dir_all(root.join(".mdkg/agents")).unwrap();
    fs::write(
        root.join(".mdkg/agents/writer.json"),
        json!({"schema":"mdkg.agent.v1","harness":"claude","role":"worker","worktree":true})
            .to_string(),
    )
    .unwrap();
    sh(&root, &["add", ".mdkg/agents/writer.json"]);
    sh(&root, &["commit", "-qm", "configure prepared worker"]);
    let prepared = ok(&root, "launcher", &["agents", "prepare", "writer"]);
    let cwd = PathBuf::from(prepared["data"]["cwd"].as_str().unwrap());
    fs::create_dir_all(cwd.join(".claude")).unwrap();
    let settings = "{\"prepared\":true}\n";
    fs::write(cwd.join(".claude/settings.json"), settings).unwrap();
    let harness = repo.parent().unwrap().join("prepared-harness.sh");
    fs::write(&harness, "#!/bin/sh\nif [ \"$1\" = auth ]; then printf '%s\\n' '{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}'; exit 0; fi\ncat >/dev/null\n[ -f .claude/settings.json ] || exit 9\ncp .claude/settings.json observed-settings.json\nprintf '%s\\n' '{\"type\":\"result\",\"result\":\"NO_REPLY\"}'\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&harness, fs::Permissions::from_mode(0o755)).unwrap();
    let before = git_text(&cwd, &["rev-parse", "HEAD"]);
    let out = isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(&root))
        .args([
            "--root",
            root.to_str().unwrap(),
            "--as",
            "launcher",
            "agents",
            "up",
            "writer",
            "--once",
            "--prompt",
            "Inspect prepared settings.",
            "--json",
        ])
        .env("MDKG_RUN_CLAUDE", &harness)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(cwd.join("observed-settings.json")).unwrap_or_else(|e| panic!(
            "{e}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )),
        settings
    );
    assert_eq!(
        fs::read_to_string(cwd.join(".claude/settings.json")).unwrap(),
        settings
    );
    assert_eq!(git_text(&cwd, &["rev-parse", "HEAD"]), before);
}

#[test]
fn prepare_checks_base_and_branch_protection_before_creating_anything() {
    for entry in [
        json!({"harness":"claude","role":"worker","worktree":true,"base":"missing-base"}),
        json!({"harness":"claude","role":"worker","worktree":true,"protect":["agent/writer"]}),
    ] {
        let (_dir, repo) = make_repo(json!({"writer":entry}));
        let root = graph(&repo);
        let branches = git_text(
            &repo,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        );
        let trees = git_text(&repo, &["worktree", "list", "--porcelain"]);
        let (code, out) = mdkg(&root, "launcher", &["agents", "prepare", "writer"]);
        assert_ne!(code, 0, "{out}");
        assert_eq!(
            git_text(
                &repo,
                &["for-each-ref", "--format=%(refname)", "refs/heads"]
            ),
            branches
        );
        assert_eq!(git_text(&repo, &["worktree", "list", "--porcelain"]), trees);
        assert!(!repo.join(".git/mdkg/run/writer.json").exists());
    }
}

#[test]
fn authority_fields_definition_writes_require_an_outside_turn_person() {
    let (_dir, repo) = make_repo(json!({"inline":{"harness":"codex","role":"worker",
        "policy":{"env":{"inherit":false}}}}));
    let root = graph(&repo);
    let marked = |args: &[&str]| -> Value {
        let out = isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(&root))
            .args(["--root", root.to_str().unwrap(), "--as", "orchestrator"])
            .args(args)
            .arg("--json")
            .env(mdkg_ops::caller::TURN_MARK, "fixture-turn")
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let refused = |args: &[&str]| {
        let before = git_text(
            &repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        let out = marked(args);
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "authority.field_in_turn",
            "{out}"
        );
        assert_eq!(
            git_text(
                &repo,
                &["for-each-ref", "--format=%(refname) %(objectname)"]
            ),
            before
        );
    };
    // Promotion from an inline definition preserves its environment; an
    // ordinary edit does not become an authority change merely by copying it.
    let out = marked(&[
        "agents",
        "edit",
        "inline",
        "--instructions",
        "ordinary edit",
    ]);
    assert_eq!(out["ok"], true, "{out}");
    for harness in ["claude", "codex", "opencode"] {
        let name = format!("guard-{harness}");
        ok(
            &root,
            "operator",
            &[
                "agents",
                "add",
                &name,
                "--harness",
                harness,
                "--role",
                "worker",
                "--policy",
                r#"{"env":{"inherit":false}}"#,
            ],
        );
        refused(&[
            "agents",
            "edit",
            &name,
            "--policy",
            r#"{"env":{"inherit":true}}"#,
        ]);
        let out = marked(&["agents", "edit", &name, "--instructions", "ordinary edit"]);
        assert_eq!(out["ok"], true, "{out}");
        ok(
            &root,
            "operator",
            &[
                "agents",
                "edit",
                &name,
                "--policy",
                r#"{"env":{"inherit":true}}"#,
            ],
        );
        refused(&["agents", "edit", &name, "--policy", r#"{"timeout":30}"#]);
    }
    refused(&[
        "agents",
        "add",
        "new-worker",
        "--harness",
        "codex",
        "--role",
        "worker",
        "--policy",
        r#"{"env":{"inherit":true}}"#,
    ]);
    assert!(!root.join(".mdkg/agents/new-worker.json").exists());
    for (field, value) in [("sandbox", "read-only"), ("approvals", "on-request")] {
        let flag = format!("--{field}");
        refused(&["agents", "edit", "guard-codex", &flag, value]);
        ok(
            &root,
            "operator",
            &["agents", "edit", "guard-codex", &flag, value],
        );
        refused(&["agents", "edit", "guard-codex", "--unset", field]);
        ok(
            &root,
            "operator",
            &["agents", "edit", "guard-codex", "--unset", field],
        );
    }
    refused(&["agents", "rm", "guard-codex"]);
    let replacement = repo.parent().unwrap().join("replacement.json");
    fs::write(
        &replacement,
        json!({"schema":"mdkg.agent.v1","harness":"codex","role":"worker",
        "policy":{"env":{"inherit":false}}})
        .to_string(),
    )
    .unwrap();
    let file = replacement.to_str().unwrap();
    refused(&["agents", "edit", "guard-codex", "--file", file]);
    ok(
        &root,
        "operator",
        &["agents", "edit", "guard-codex", "--file", file],
    );
    ok(&root, "operator", &["agents", "rm", "guard-codex"]);
}

#[test]
fn authority_fields_cannot_be_laundered_through_a_dirty_definition() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    ok(
        &root,
        "operator",
        &[
            "agents",
            "add",
            "worker",
            "--harness",
            "codex",
            "--role",
            "worker",
            "--policy",
            r#"{"env":{"inherit":false}}"#,
        ],
    );
    let path = root.join(".mdkg/agents/worker.json");
    let mut candidate: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    candidate["policy"]["env"]["inherit"] = json!(true);
    let bytes = serde_json::to_vec(&candidate).unwrap();
    fs::write(&path, &bytes).unwrap();
    let before = git_text(
        &repo,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    let out = isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(&root))
        .args([
            "--as",
            "worker",
            "agents",
            "edit",
            "worker",
            "--instructions",
            "ordinary edit",
            "--json",
        ])
        .env(mdkg_ops::caller::TURN_MARK, "fixture-turn")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success(), "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "io.write_failed", "{v}");
    assert_eq!(
        git_text(
            &repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"]
        ),
        before
    );
    assert_eq!(
        fs::read(path).unwrap(),
        bytes,
        "refusal preserves the dirty candidate"
    );
}

#[test]
fn authority_fields_null_native_overrides_allow_ordinary_turn_edits() {
    let (_dir, repo) = make_repo(json!({}));
    let root = graph(&repo);
    fs::create_dir_all(root.join(".mdkg/agents")).unwrap();
    for field in ["sandbox", "approvals"] {
        let mut definition = json!({"schema":"mdkg.agent.v1","harness":"codex","role":"worker"});
        definition[field] = Value::Null;
        fs::write(
            root.join(format!(".mdkg/agents/null-{field}.json")),
            definition.to_string(),
        )
        .unwrap();
    }
    sh(&root, &["add", ".mdkg/agents"]);
    sh(&root, &["commit", "-qm", "seed nullable overrides"]);
    for (field, value) in [("sandbox", "workspace-write"), ("approvals", "never")] {
        let name = format!("null-{field}");
        let marked = |args: &[&str]| -> Value {
            let out = isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(&root))
                .args(["--as", "worker"])
                .args(args)
                .arg("--json")
                .env(mdkg_ops::caller::TURN_MARK, "fixture-turn")
                .output()
                .unwrap();
            serde_json::from_slice(&out.stdout).unwrap()
        };
        let out = marked(&["agents", "edit", &name, "--instructions", "ordinary edit"]);
        assert_eq!(out["ok"], true, "{field}: {out}");
        let stored: Value = serde_json::from_slice(
            &fs::read(root.join(format!(".mdkg/agents/{name}.json"))).unwrap(),
        )
        .unwrap();
        assert!(
            stored.get(field).is_none(),
            "canonical absent override: {stored}"
        );
        assert_eq!(stored["instructions"], "ordinary edit");
        let before = git_text(
            &repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        let flag = format!("--{field}");
        let out = marked(&["agents", "edit", &name, &flag, value]);
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "authority.field_in_turn",
            "{out}"
        );
        assert_eq!(
            git_text(
                &repo,
                &["for-each-ref", "--format=%(refname) %(objectname)"]
            ),
            before
        );
    }
}

/// A worker whose worktree is switched to another branch is refused at
/// every wake of its supervisor (`agents up --once` with no names runs the
/// supervisor's own loop once): `agents status` shows the refusal with its code and time,
/// the first refused wake sends one fault to `reports_to` and the next
/// doesn't, and an admitted turn ends it.
#[test]
fn a_refused_wake_shows_in_status_and_sends_one_fault() {
    let (_dir, repo) = make_repo(json!({"writer":{"harness":"claude","role":"worker",
        "worktree":true,"reports_to":"boss"}}));
    let root = graph(&repo);
    let prepared = ok(&root, "launcher", &["agents", "prepare", "writer"]);
    let cwd = PathBuf::from(prepared["data"]["cwd"].as_str().unwrap());
    sh(&cwd, &["switch", "-q", "-c", "side"]);
    let status = |name: &str| -> Value {
        let out = ok(&root, "launcher", &["agents", "status", "--no-probe"]);
        out["data"]["agents"]
            .as_array()
            .expect("agents")
            .iter()
            .find(|a| a["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} in {out}"))
    };
    let faults = || -> Vec<Value> {
        let inbox = ok(
            &root,
            "boss",
            &["msg", "inbox", "--all", "--kind", "fault", "--no-mark"],
        );
        inbox["data"]["messages"]
            .as_array()
            .expect("messages")
            .clone()
    };
    send(&root, "writer", "First wake", None);
    let (_, events) = up(&repo, &[]);
    let turn = turns(&events, "writer");
    assert_eq!(turn.len(), 1, "{events:?}");
    let first = status("writer");
    let refused = &first["refused"];
    assert_eq!(refused["code"], "run.branch_refused", "{first}");
    assert_eq!(refused["count"], 1, "{first}");
    assert!(refused["since"].as_str().is_some_and(|t| !t.is_empty()));
    assert_eq!(refused["since"], refused["at"]);
    let sent = faults();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["sender"], "mdkg:supervisor");
    let data = &sent[0]["parts"][1]["data"];
    assert_eq!(data["code"], "run.branch_refused", "{data}");
    assert_eq!(data["agent"], "writer");
    assert!(
        data["suggested"]
            .as_str()
            .is_some_and(|s| s.contains("agents status writer")
                && s.starts_with("`git switch agent/writer` in this worktree")),
        "{data}"
    );
    // The same refusal again: counted, not re-sent.
    send(&root, "writer", "Second wake", None);
    up(&repo, &[]);
    let second = status("writer");
    assert_eq!(second["refused"]["count"], 2, "{second}");
    assert_eq!(second["refused"]["since"], refused["since"]);
    assert_eq!(faults().len(), 1);
    // Back on its own branch, the next wake is admitted: the refusal is
    // gone from status, and no new fault is sent.
    sh(&cwd, &["switch", "-q", "agent/writer"]);
    send(&root, "writer", "Third wake", None);
    let (code, events) = up(&repo, &[]);
    assert_eq!(code, 0, "{events:?}");
    let admitted = status("writer");
    assert!(admitted.get("refused").is_none(), "{admitted}");
    assert_eq!(faults().len(), 1);
}

/// `agents status --json` shows each login's last limit reading: one per
/// login kept (a Claude reading, a Codex refusal), and a login the agents
/// use with none kept, null with why. Never read from a harness's files.
#[test]
fn status_shows_the_last_limit_reading_per_login() {
    let (_dir, repo) = make_repo(json!({
        "rev": {"harness": "claude", "role": "reviewer"},
        "cx": {"harness": "codex", "role": "reviewer"},
        "oc": {"harness": "opencode", "role": "reviewer"},
    }));
    let root = graph(&repo);
    let limits = repo.join(".git/mdkg/run/limits");
    fs::create_dir_all(&limits).unwrap();
    let claude = json!({"login": "claude", "harness": "claude", "agent": "rev", "turn": 5,
        "at": "2026-11-10T05:37:00.000Z", "reached": false,
        "reading": {"window": "weekly", "used_pct": 29.0, "reset_at": "2026-11-17T06:00:00.000Z",
            "status": "allowed_warning", "reason": null,
            "windows": [{"window": "five_hour", "used_pct": 1.0,
                "reset_at": "2026-11-10T07:10:00.000Z", "status": "allowed"}]}});
    let codex = json!({"login": "codex", "harness": "codex", "agent": "cx", "turn": 2,
        "at": "2026-11-10T05:38:00.000Z", "reached": true,
        "reading": {"window": null, "used_pct": null, "reset_at": null, "status": "rejected",
            "windows": [], "reason": "Codex's limit error gives no window, used_pct, reset_at"}});
    fs::write(limits.join("claude.json"), claude.to_string()).unwrap();
    fs::write(limits.join("codex.json"), codex.to_string()).unwrap();
    let status = ok(&root, "launcher", &["agents", "status", "--no-probe"]);
    let got = status["data"]["limits"].as_array().expect("limits");
    let logins: Vec<&str> = got.iter().map(|l| l["login"].as_str().unwrap()).collect();
    assert_eq!(logins, ["claude", "codex", "opencode"], "{got:?}");
    assert_eq!(got[0]["last"], claude);
    assert!(got[0]["reason"].is_null());
    assert_eq!(got[1]["last"], codex);
    assert!(got[2]["last"].is_null());
    assert!(
        got[2]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("OpenCode")),
        "{got:?}"
    );
    assert!(status["data"].get("limit_problems").is_none());
    // The text form names each login's reading on a line.
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&root)
        .args(["agents", "status", "--no-probe"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("limit claude: weekly 29% used, resets 2026-11-17T06:00:00.000Z (allowed_warning; rev turn 5"),
        "{text}"
    );
    assert!(
        text.contains("limit codex: unnamed window (reached; cx turn 2"),
        "{text}"
    );
}

/// `agents events`: the kinds of every event in the log, and the page.
fn lifecycle(root: &Path) -> (Vec<String>, Value) {
    let page = ok(root, "launcher", &["agents", "events", "--limit", "1000"]);
    assert_eq!(page["schema"], "mdkg.agents.events.v1", "{page}");
    let kinds = page["data"]["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| {
            let agent = e["agent"]
                .as_str()
                .map_or(String::new(), |a| format!(":{a}"));
            format!("{}{agent}", e["event"].as_str().expect("event"))
        })
        .collect();
    (kinds, page["data"].clone())
}

/// `msg watch --from-start`'s first `n` supervisor events, within a
/// minute.
fn supervisor_stream(root: &Path, n: usize) -> Vec<Value> {
    use std::io::BufRead as _;
    let mut watch = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(root)
        .args([
            "--as",
            "launcher",
            "msg",
            "watch",
            "--from-start",
            "--types",
            "mdkg.supervisor.*",
            "--json",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("msg watch");
    let stdout = watch.stdout.take().expect("watch stdout");
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut events = Vec::new();
    while events.len() < n {
        let line = lines
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the stream's supervisor events within a minute");
        let event: Value = serde_json::from_str(&line).expect("an event");
        if event["type"]
            .as_str()
            .is_some_and(|t| t.starts_with("mdkg.supervisor."))
        {
            events.push(event);
        }
    }
    watch.kill().ok();
    watch.wait().ok();
    events
}

#[test]
fn a_supervisor_run_replays_as_lifecycle_events_from_a_cursor() {
    let (_scratch, repo) = make_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let (kinds, _) = lifecycle(&root);
    assert!(kinds.is_empty(), "{kinds:?}");
    send(&repo, "rev", "inspect once", None);
    let (code, events) = up(&repo, &["rev"]);
    assert_eq!(code, 0, "{events:?}");
    let (kinds, page) = lifecycle(&root);
    // One run, in order: no event of another supervisor in between.
    let expected = [
        "started",
        "idle:rev",
        "turn_started:rev",
        "turn_ended:rev",
        "exited:rev",
        "stopped",
    ];
    let mut at = 0;
    for kind in &kinds {
        if at < expected.len() && kind == expected[at] {
            at += 1;
        }
    }
    assert_eq!(at, expected.len(), "{kinds:?}");
    let all = page["events"].as_array().expect("events");
    let started = all
        .iter()
        .find(|e| e["event"] == "started")
        .expect("started");
    let id = started["supervisor_id"].as_str().expect("id");
    assert!(all.iter().all(|e| e["supervisor_id"] == id), "{page}");
    assert!(
        all.iter()
            .all(|e| e["incarnation"] == started["incarnation"]),
        "{page}"
    );
    let revisions: Vec<u64> = all
        .iter()
        .map(|e| e["revision"].as_u64().expect("rev"))
        .collect();
    assert!(revisions.windows(2).all(|w| w[0] < w[1]), "{revisions:?}");
    let turn = all
        .iter()
        .find(|e| e["event"] == "turn_ended")
        .expect("turn");
    assert_eq!(turn["turn"], 1, "{turn}");
    // A good turn has no failure, so no cause.
    assert!(
        turn.get("cause").is_none() && turn.get("reason").is_none(),
        "{turn}"
    );
    // Its start and end name the same turn, by the id its index names.
    let started_turn = all
        .iter()
        .find(|e| e["event"] == "turn_started")
        .expect("turn started");
    let turn_id = started_turn["turn_id"].as_str().expect("a turn id");
    assert_eq!(turn["turn_id"], turn_id, "{turn}");
    assert!(
        index_lines(&repo, "rev")
            .iter()
            .any(|l| l["turn_id"] == turn_id),
        "the turn index names {turn_id}"
    );
    let exited = all.iter().find(|e| e["event"] == "exited").expect("exited");
    assert_eq!(exited["reason"], "once", "{exited}");
    assert_eq!(page["open"], json!([]), "a clean stop ends the incarnation");

    // The coordinator's event stream carries the same events, in the same
    // order, at the same places in the log: one source.
    let streamed = supervisor_stream(&root, all.len());
    let same: Vec<(String, u64, Value)> = all
        .iter()
        .map(|e| {
            (
                format!("mdkg.supervisor.{}", e["event"].as_str().expect("event")),
                e["seq"].as_u64().expect("seq"),
                e["revision"].clone(),
            )
        })
        .collect();
    let seen: Vec<(String, u64, Value)> = streamed
        .iter()
        .map(|e| {
            let seq = e["cursor"]
                .as_str()
                .and_then(|c| c.split('.').nth(3))
                .and_then(|s| s.parse().ok())
                .expect("a stream cursor");
            (
                e["type"].as_str().expect("type").to_string(),
                seq,
                e["data"]["revision"].clone(),
            )
        })
        .collect();
    assert_eq!(seen, same, "{streamed:?}");
    assert!(
        streamed
            .iter()
            .filter(|e| e["data"]["agent"] == "rev")
            .all(|e| e["subjects"]
                .as_array()
                .is_some_and(|s| s.iter().any(|s| s == "/v1/agents/rev"))),
        "{streamed:?}"
    );

    // A cursor reads on from where the page ended: nothing new yet, then
    // only the next run's events.
    let cursor = page["cursor"].as_str().expect("cursor").to_string();
    let next = ok(&root, "launcher", &["agents", "events", "--after", &cursor]);
    assert_eq!(next["data"]["events"], json!([]), "{next}");
    assert_eq!(next["data"]["cursor"], cursor.as_str());
    up(&repo, &["rev"]);
    let next = ok(&root, "launcher", &["agents", "events", "--after", &cursor]);
    let first = &next["data"]["events"][0];
    assert_eq!(first["event"], "started", "{next}");
    // A run with no new mail: whatever turn it starts, an end that names a
    // turn id names one the turn index holds, so a reader can fetch it.
    let index = index_lines(&repo, "rev");
    for e in next["data"]["events"].as_array().expect("events") {
        if (e["event"] == "turn_ended" || e["event"] == "refused")
            && let Some(id) = e["turn_id"].as_str()
        {
            assert!(
                index.iter().any(|l| l["turn_id"] == id),
                "{e} names {id}, not indexed"
            );
        }
    }
    assert_ne!(first["supervisor_id"], id, "{next}");
    assert_eq!(next["data"]["reset"], false);
    assert!(next["data"].get("gap").is_none() && next["data"].get("log_id").is_none());

    let (code, bad) = mdkg(&root, "launcher", &["agents", "events", "--after", "nope"]);
    assert_ne!(code, 0, "{bad}");
    let (code, bad) = mdkg(&root, "launcher", &["agents", "events", "--limit", "0"]);
    assert_ne!(code, 0, "{bad}");
}

/// `retry: backoff`: a turn the provider overloaded keeps its mail, and the
/// supervisor runs it again on the schedule, with no newer mail, recording
/// the plan as `retry_scheduled` with its cause and time.
#[test]
fn a_turn_the_provider_overloaded_runs_again_on_the_backoff_schedule() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};
    let (scratch, repo) = make_repo(json!({"rev": {"harness": "claude", "role": "reviewer",
        "policy": {"retry": {"kind": "backoff", "delays_secs": [1]}}}}));
    let root = graph(&repo);
    // The first turn fails as Claude does on a 529; later ones, and the
    // login check, run.
    let wrapper = scratch.0.join("overloaded-once.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in *stream-json*)\n  if [ ! -e '{marker}' ]; then\n    : > '{marker}'\n    echo '{result}'\n    exit 1\n  fi;;\nesac\nexec '{fake}' \"$@\"\n",
            marker = scratch.0.join("failed-once").display(),
            result = r#"{"type":"result","subtype":"success","is_error":true,"result":"API Error: 529 {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}"}"#,
            fake = fixture("fake-claude.sh").display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let id = send(&repo, "rev", "inspect once", None);
    let stderr = scratch.0.join("up.err");
    let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut command)
        .current_dir(&root)
        .arg("--root")
        .arg(&root)
        .args(["--as", "launcher", "agents", "up", "rev"])
        .args(["--max-turns", "2", "--wait", "1", "--json"])
        .env("MDKG_RUN_CLAUDE", &wrapper)
        .stdout(fs::File::create(scratch.0.join("up.out")).unwrap())
        .stderr(fs::File::create(&stderr).unwrap());
    let mut child = Group::spawn(&mut command, &scratch.0);
    // The failed turn's own pause (30 s), then the retry.
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "no retry: {:?} {}",
            lifecycle(&root).1,
            fs::read_to_string(&stderr).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        status.success(),
        "{status}: {} {}",
        fs::read_to_string(scratch.0.join("up.out")).unwrap_or_default(),
        fs::read_to_string(&stderr).unwrap_or_default()
    );
    let (kinds, page) = lifecycle(&root);
    let rev: Vec<&str> = kinds
        .iter()
        .map(String::as_str)
        .filter(|k| k.ends_with(":rev") && !k.starts_with("idle"))
        .collect();
    assert_eq!(
        rev,
        [
            "turn_started:rev",
            "turn_ended:rev",
            "retry_scheduled:rev",
            "turn_started:rev",
            "turn_ended:rev",
            "exited:rev"
        ],
        "{page}"
    );
    let events = page["events"].as_array().expect("events");
    let ended: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "turn_ended")
        .collect();
    assert_eq!(ended[0]["cause"], "provider_5xx", "{page}");
    assert!(ended[1].get("cause").is_none(), "{page}");
    let planned = events
        .iter()
        .find(|e| e["event"] == "retry_scheduled")
        .expect("retry");
    assert_eq!(planned["reason"], "provider_5xx", "{planned}");
    assert_eq!(planned["cause"], "provider_5xx", "{planned}");
    assert_eq!(planned["turn"], ended[0]["turn"], "{planned}");
    let after = planned["retry_at_ms"].as_u64().expect("retry_at_ms")
        - planned["at_ms"].as_u64().expect("at_ms");
    // The plan is read before the log stamps its event.
    assert!((900..2000).contains(&after), "{planned}");
    // The retry answered the mail the failed turn left unacked.
    let inbox = ok(&root, "rev", &["msg", "inbox"]);
    assert!(!inbox.to_string().contains(&id), "still unacked: {inbox}");
    // The retry probed its login, and its success left no probe held.
    let common = git_text(
        &root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    let gate: Value = serde_json::from_slice(
        &fs::read(Path::new(&common).join("mdkg/run/retry/claude.json")).expect("gate"),
    )
    .expect("gate JSON");
    assert!(gate.get("probe").is_none(), "{gate}");
    assert!(gate.get("waiting").is_none(), "{gate}");
}

/// The diagnostic codes of an envelope.
fn codes_of(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .map(|ds| {
            ds.iter()
                .filter_map(|d| d["code"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// `agents events` run in the background, its stdout read a line at a time.
struct EventsReader {
    child: std::process::Child,
    /// Each line with the wall-clock time the reader thread got it.
    lines: std::sync::mpsc::Receiver<(std::time::SystemTime, String)>,
}

/// `agents events --json <args>` under the test's isolation and `env`.
fn events_command(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut command)
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .args(["--as", "launcher", "agents", "events", "--json"])
        .args(args)
        .envs(env.iter().copied())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    command
}

impl EventsReader {
    fn spawn(root: &Path, args: &[&str]) -> Self {
        Self::spawn_with(root, args, &[])
    }

    fn spawn_with(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
        Self::spawn_command(events_command(root, args, env))
    }

    fn spawn_command(mut command: Command) -> Self {
        use std::io::BufRead as _;
        let mut child = command.spawn().expect("spawn agents events");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send((std::time::SystemTime::now(), line)).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// The next line, as one envelope on one line.
    fn next(&self, within: std::time::Duration) -> Value {
        let (_, line) = self.lines.recv_timeout(within).expect("a page in time");
        let page: Value = serde_json::from_str(&line).expect("one envelope a line");
        common::conforms_envelope(&page);
        assert_eq!(page["schema"], "mdkg.agents.events.v1", "{page}");
        page
    }

    /// The whole output, once the command ends: a one-shot envelope, with
    /// when its last line arrived.
    fn answer_at(&self, within: std::time::Duration) -> (Value, std::time::SystemTime) {
        let deadline = std::time::Instant::now() + within;
        let mut out = String::new();
        let mut at = std::time::SystemTime::now();
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.lines.recv_timeout(left) {
                Ok((when, line)) => {
                    at = when;
                    out.push_str(&line);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(e) => panic!("no answer in time ({e}): {out}"),
            }
        }
        let page: Value = serde_json::from_str(&out).expect("an envelope");
        common::conforms_envelope(&page);
        (page, at)
    }

    /// Pages until one holds an event of `kind`; the last page read.
    fn until(&self, kind: &str) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let page = self.next(left);
            assert_eq!(page["ok"], true, "{page}");
            if page["data"]["events"]
                .as_array()
                .is_some_and(|es| es.iter().any(|e| e["event"] == kind))
            {
                return page;
            }
        }
    }
}

impl Drop for EventsReader {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

#[test]
fn a_wait_answers_when_an_event_lands_and_an_idle_one_at_its_end() {
    use std::time::{Duration, Instant};
    let (_scratch, repo) = make_short_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    up(&repo, &["rev"]);
    let (_, page) = lifecycle(&root);
    let cursor = page["cursor"].as_str().expect("cursor").to_string();

    // Nothing after the cursor: the wait blocks until the next run's first
    // event, which rings it, well before the wait's end.
    let waiter = EventsReader::spawn(&root, &["--after", &cursor, "--wait", "30"]);
    std::thread::sleep(Duration::from_millis(500));
    up(&repo, &["rev"]);
    let (answer, arrived) = waiter.answer_at(Duration::from_secs(40));
    assert_eq!(answer["ok"], true, "{answer}");
    // Within a second of the append, by the event's own time: the ring,
    // not the safety poll (30 s) or the wait's end.
    let appended = std::time::UNIX_EPOCH
        + Duration::from_millis(
            answer["data"]["events"][0]["at_ms"]
                .as_u64()
                .expect("at_ms"),
        );
    let took = arrived.duration_since(appended).unwrap_or_default();
    assert!(
        took < Duration::from_secs(1),
        "{took:?} after the append: {answer}"
    );
    assert_eq!(
        codes_of(&answer),
        Vec::<String>::new(),
        "the doorbell armed: {answer}"
    );
    let events = answer["data"]["events"].as_array().expect("events");
    assert_eq!(events[0]["event"], "started", "{answer}");
    assert_eq!(answer["data"]["reset"], false);

    // Nothing lands: the page answers empty once the wait is over.
    let (_, page) = lifecycle(&root);
    let cursor = page["cursor"].as_str().expect("cursor").to_string();
    let asked = Instant::now();
    let idle = ok(
        &root,
        "launcher",
        &["agents", "events", "--after", &cursor, "--wait", "2"],
    );
    assert!(asked.elapsed() >= Duration::from_secs(2), "{idle}");
    assert_eq!(idle["data"]["events"], json!([]), "{idle}");
    assert_eq!(idle["data"]["cursor"], cursor.as_str());
    assert_eq!(codes_of(&idle), Vec::<String>::new(), "{idle}");

    for bad in [
        &["agents", "events", "--wait", "601"][..],
        &["agents", "events", "--wait", "5", "--follow"][..],
    ] {
        let (code, out) = mdkg_out(&root, "launcher", bad);
        assert_ne!(code, 0, "{bad:?}: {out}");
    }
}

/// A follower whose reader closes stdout while nothing happens ends at its
/// next look (here a short safety poll), without writing.
#[test]
fn an_idle_follower_ends_when_its_reader_closes_stdout() {
    use std::io::BufRead as _;
    use std::time::{Duration, Instant};
    let (_scratch, repo) = make_short_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let mut child = events_command(&root, &["--follow"], &[("MDKG_WAKE_SAFETY_MS", "500")])
        .spawn()
        .expect("spawn agents events");
    let mut stdout = std::io::BufReader::new(child.stdout.take().expect("stdout"));
    let mut first = String::new();
    stdout.read_line(&mut first).expect("the first page");
    let page: Value = serde_json::from_str(&first).expect("an envelope");
    assert_eq!(page["ok"], true, "{page}");
    drop(stdout);
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            panic!("the follower kept waiting after its reader left");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status:?}");
}

/// SIGTERM and SIGINT stop a follower at once (its subscription's stop),
/// and it exits cleanly, whether it follows the lifecycle log or an
/// agent's turns.
#[test]
fn a_follower_stops_at_once_on_sigterm_or_sigint() {
    use std::io::BufRead as _;
    use std::time::{Duration, Instant};
    let (_scratch, repo) = make_short_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let logs = |root: &Path| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut command)
            .current_dir(root)
            .arg("--root")
            .arg(root)
            .args([
                "--as", "launcher", "agents", "logs", "rev", "--follow", "--json",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        command
    };
    for signal in [rustix::process::Signal::TERM, rustix::process::Signal::INT] {
        for (which, mut command) in [
            ("events", events_command(&root, &["--follow"], &[])),
            ("logs", logs(&root)),
        ] {
            let mut child = command.spawn().expect("spawn a follower");
            let mut stdout = std::io::BufReader::new(child.stdout.take().expect("stdout"));
            // Its first line (a page, or the agent's state) comes after it
            // listens for signals.
            let mut first = String::new();
            stdout.read_line(&mut first).expect("the first line");
            assert!(!first.is_empty(), "{which} {signal:?}: no first line");
            let pid = rustix::process::Pid::from_raw(child.id() as i32).expect("pid");
            let sent = Instant::now();
            rustix::process::kill_process(pid, signal).expect("signal");
            let status = loop {
                if let Some(status) = child.try_wait().expect("try_wait") {
                    break status;
                }
                if sent.elapsed() > Duration::from_secs(10) {
                    child.kill().ok();
                    child.wait().ok();
                    panic!("{which} {signal:?}: the follower kept following");
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            assert!(status.success(), "{which} {signal:?}: {status:?}");
            assert!(
                sent.elapsed() < Duration::from_secs(2),
                "{which} {signal:?}: stopped after {:?}",
                sent.elapsed()
            );
        }
    }
}

/// A follower writing to a device (`/dev/null`, which macOS's `poll`
/// answers with `POLLNVAL`) is no closed reader: it lives past its safety
/// polls.
#[test]
fn a_follower_writing_to_dev_null_keeps_following() {
    use std::time::Duration;
    let (_scratch, repo) = make_short_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let null = fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .expect("/dev/null");
    let mut child = events_command(&root, &["--follow"], &[("MDKG_WAKE_SAFETY_MS", "300")])
        .stdout(null)
        .spawn()
        .expect("spawn agents events");
    std::thread::sleep(Duration::from_secs(3));
    let ended = child.try_wait().expect("try_wait");
    child.kill().ok();
    child.wait().ok();
    assert_eq!(ended, None, "the follower ended writing to /dev/null");
}

/// An idle stream operation, served by the CLI's one stream dispatcher on an
/// mdkg-api subscription (`agents events --follow`), with the machine's
/// defaults, writes nothing for a minute, starts no process and takes no
/// timed wake: no reader look, no safety poll, no stop look. Children are
/// counted three ways: from the OS (every child, however started:
/// [`common::children`]), by mdkg's spawn tally (`MDKG_SPAWN_TALLY`), and by
/// a `git` shim first on its PATH. A lifecycle event still reaches it, and
/// SIGTERM, which rings its waiter's socket, stops it at once with exit 0.
#[test]
fn an_idle_follower_takes_no_timed_wake_and_starts_no_process() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let (scratch, repo) = make_short_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let real_git = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git on PATH");
    let shim = scratch.0.join("shim");
    fs::create_dir(&shim).expect("shim folder");
    let log = scratch.0.join("git-starts.log");
    fs::write(
        shim.join("git"),
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real_git.display()
        ),
    )
    .expect("shim");
    fs::set_permissions(shim.join("git"), fs::Permissions::from_mode(0o755)).expect("shim mode");
    let path = std::env::join_paths(std::iter::once(shim).chain(std::env::split_paths(
        &std::env::var_os("PATH").expect("PATH"),
    )))
    .expect("PATH");
    let counts = scratch.0.join("follow-counts.json");
    let tally = scratch.0.join("follow.tally");
    fs::write(&tally, b"").expect("tally");
    let mut command = events_command(&root, &["--follow"], &[]);
    command
        .env("PATH", path)
        .env("MDKG_TEST_WATCH_COUNTS", &counts)
        .env("MDKG_SPAWN_TALLY", &tally)
        .env_remove("MDKG_WAKE_SAFETY_MS")
        .env_remove("MDKG_WAKE");
    let mut follower = EventsReader::spawn_command(command);
    // Its first page comes once it listens for signals.
    let first = follower.next(Duration::from_secs(30));
    assert_eq!(first["data"]["events"], json!([]), "{first}");
    let started = fs::read_to_string(&log).unwrap_or_default();
    let tallied = fs::read(&tally).expect("tally");
    common::children::assert_counted();
    let before = common::children::of(follower.child.id());
    assert_eq!(before.live, Vec::<u32>::new(), "a child at the start");
    // The idle minute: no page at all.
    let idle = follower.lines.recv_timeout(Duration::from_secs(60));
    assert!(
        matches!(idle, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
        "an idle follower wrote {idle:?}"
    );
    assert_eq!(
        common::children::of(follower.child.id()),
        before,
        "the idle follower started a child"
    );
    assert_eq!(
        fs::read(&tally).expect("tally"),
        tallied,
        "mdkg's spawn tally moved"
    );
    assert_eq!(
        fs::read_to_string(&log).unwrap_or_default(),
        started,
        "the idle follower started git"
    );
    // A lifecycle event still reaches it.
    up(&repo, &["rev"]);
    follower.until("stopped");
    let pid = rustix::process::Pid::from_raw(follower.child.id() as i32).expect("pid");
    let sent = Instant::now();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("signal");
    let status = loop {
        if let Some(status) = follower.child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            sent.elapsed() < Duration::from_secs(10),
            "the follower kept following after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{status:?}");
    assert!(
        sent.elapsed() < Duration::from_secs(2),
        "stopped after {:?}",
        sent.elapsed()
    );
    let counts: Value =
        serde_json::from_str(&fs::read_to_string(&counts).expect("the follower's counts"))
            .expect("counts JSON");
    for timed in ["safety_polls", "deadlines", "stop_looks"] {
        assert_eq!(counts[timed], 0, "{timed}: {counts}");
    }
    assert!(counts["rings"].as_u64() >= Some(1), "{counts}");
}

/// The OS child count the idle tests rely on sees a child that ran and
/// was reaped, and one still alive, whatever path started it.
#[test]
fn the_child_count_sees_a_reaped_child_and_a_live_one() {
    common::children::assert_counted();
}

/// A follower whose doorbell can't arm says so on a page at once, not at
/// the end of its hour-long slice.
#[test]
fn a_polling_follower_says_so_at_once() {
    let (_scratch, repo) = make_short_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let follower = EventsReader::spawn_with(&root, &["--follow"], &[("MDKG_WAKE", "poll")]);
    let first = follower.next(std::time::Duration::from_secs(30));
    assert_eq!(first["ok"], true, "{first}");
    let said = follower.next(std::time::Duration::from_secs(10));
    assert_eq!(
        codes_of(&said),
        vec!["msg.wake_polling".to_string()],
        "{said}"
    );
    assert_eq!(said["data"]["events"], json!([]), "{said}");
}

#[test]
fn a_follower_prints_each_page_as_it_lands_and_resumes_from_its_cursor() {
    let (_scratch, repo) = make_short_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let follower = EventsReader::spawn(&root, &["--follow"]);
    // Nothing recorded yet: the first page is empty, and says so at once.
    let first = follower.next(std::time::Duration::from_secs(30));
    assert_eq!(first["data"]["events"], json!([]), "{first}");
    up(&repo, &["rev"]);
    let ended = follower.until("stopped");
    assert_eq!(
        codes_of(&ended),
        Vec::<String>::new(),
        "the doorbell armed: {ended}"
    );
    let cursor = ended["data"]["cursor"]
        .as_str()
        .expect("cursor")
        .to_string();
    up(&repo, &["rev"]);
    let next = follower.until("stopped");
    let seqs: Vec<u64> = next["data"]["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["seq"].as_u64().expect("seq"))
        .collect();
    // The event stream's cursor: `c1.<store>.<generation>.<seq>.<hash>`.
    let after: u64 = cursor
        .split('.')
        .nth(3)
        .expect("cursor")
        .parse()
        .expect("seq");
    assert!(
        seqs.iter().all(|s| *s > after),
        "only new events: {seqs:?} after {after}"
    );
    let last = next["data"]["cursor"].as_str().expect("cursor").to_string();
    drop(follower);

    // Started again with its last cursor, a follower reads on from there.
    let again = EventsReader::spawn(&root, &["--follow", "--after", &last]);
    let resumed = again.next(std::time::Duration::from_secs(30));
    assert_eq!(resumed["data"]["events"], json!([]), "{resumed}");
    assert_eq!(resumed["data"]["cursor"], last.as_str());
    assert_eq!(resumed["data"]["reset"], false);
    drop(again);

    // A store started again since: the old cursor reads as a reset.
    for file in ["coord.sqlite", "coord.sqlite-wal", "coord.sqlite-shm"] {
        fs::remove_file(repo.join(".git/mdkg").join(file)).ok();
    }
    up(&repo, &["rev"]);
    let reset = EventsReader::spawn(&root, &["--follow", "--after", &last]);
    let page = reset.next(std::time::Duration::from_secs(30));
    assert_eq!(page["data"]["reset"], true, "{page}");
    assert_eq!(page["data"]["events"][0]["event"], "started", "{page}");
}

#[test]
fn a_killed_supervisor_reads_as_gone_until_the_next_one_records_it_vanished() {
    use std::time::{Duration, Instant};
    let (scratch, repo) = make_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    // The same invocation both times: the killed one's progress is resumed.
    let watch = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut command)
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args([
                "--as", "launcher", "agents", "up", "rev", "--wait", "1", "--json",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        Group::spawn(&mut command, &scratch.0)
    };
    let mut group = watch();
    let deadline = Instant::now() + Duration::from_secs(60);
    let id = loop {
        let (kinds, page) = lifecycle(&root);
        if kinds.iter().any(|k| k == "idle:rev") {
            break page["events"][0]["supervisor_id"]
                .as_str()
                .expect("id")
                .to_string();
        }
        assert!(Instant::now() < deadline, "never idle: {kinds:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let (_, page) = lifecycle(&root);
    assert_eq!(page["open"][0]["supervisor_id"], id.as_str(), "{page}");
    assert_eq!(page["open"][0]["live"], true, "{page}");
    // A waiter at the log's end, with a short safety poll: the killed
    // supervisor appends nothing, so nothing rings, and the safety poll
    // finds it gone. That is no missed ring.
    let cursor = page["cursor"].as_str().expect("cursor").to_string();
    let waiter = EventsReader::spawn_with(
        &root,
        &["--after", &cursor, "--wait", "30"],
        &[("MDKG_WAKE_SAFETY_MS", "300")],
    );
    std::thread::sleep(Duration::from_secs(1));

    // Killed outright: it records nothing more.
    let pid = rustix::process::Pid::from_raw(group.child.id() as i32).expect("pid");
    rustix::process::kill_process_group(pid, rustix::process::Signal::KILL).expect("kill");
    group.child.wait().expect("reaped");
    let (answer, _) = waiter.answer_at(Duration::from_secs(25));
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["data"]["events"], json!([]), "{answer}");
    assert_eq!(answer["data"]["open"][0]["live"], false, "{answer}");
    assert_eq!(codes_of(&answer), Vec::<String>::new(), "{answer}");
    let (kinds, page) = lifecycle(&root);
    assert!(
        !kinds.iter().any(|k| k == "stopped" || k == "vanished"),
        "{kinds:?}"
    );
    assert_eq!(page["open"][0]["supervisor_id"], id.as_str(), "{page}");
    assert_eq!(page["open"][0]["live"], false, "gone: {page}");
    // The read wrote nothing.
    assert_eq!(lifecycle(&root).0, kinds);

    // The next supervisor removes the stale record and says what it saw.
    let _next = watch();
    let deadline = Instant::now() + Duration::from_secs(60);
    let page = loop {
        let (kinds, page) = lifecycle(&root);
        if kinds.iter().any(|k| k == "vanished") {
            break page;
        }
        assert!(Instant::now() < deadline, "never vanished: {kinds:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let all = page["events"].as_array().expect("events");
    let vanished = all
        .iter()
        .find(|e| e["event"] == "vanished")
        .unwrap_or_else(|| panic!("{page}"));
    assert_eq!(vanished["supervisor_id"], id.as_str());
    assert!(vanished.get("incarnation").is_none(), "{vanished}");
    // Only the new supervisor is open now, and it's live.
    let open = page["open"].as_array().expect("open");
    assert!(
        open.iter().all(|o| o["supervisor_id"] != id.as_str()),
        "{page}"
    );
}

#[test]
fn a_drain_reads_as_draining_when_it_is_asked_for_and_on_sigterm() {
    use std::time::{Duration, Instant};
    let (scratch, repo) = make_repo(json!({"rev": {"harness":"claude", "role":"reviewer"}}));
    let root = graph(&repo);
    let watch = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut command)
            .current_dir(&root)
            .arg("--root")
            .arg(&root)
            .args([
                "--as", "launcher", "agents", "up", "rev", "--wait", "1", "--json",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        Group::spawn(&mut command, &scratch.0)
    };
    // The events after `cursor`, once `until` is among them.
    let after = |cursor: Option<&str>, until: &str| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let mut args = vec!["agents", "events", "--limit", "1000"];
            if let Some(cursor) = cursor {
                args.extend(["--after", cursor]);
            }
            let page = ok(&root, "launcher", &args);
            let events = page["data"]["events"].as_array().expect("events").clone();
            let kind = |e: &Value| {
                let agent = e["agent"]
                    .as_str()
                    .map_or(String::new(), |a| format!(":{a}"));
                format!("{}{agent}", e["event"].as_str().expect("event"))
            };
            if events.iter().any(|e| kind(e) == until) {
                return (events, page["data"]["cursor"].as_str().map(str::to_string));
            }
            assert!(Instant::now() < deadline, "never {until}: {page}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let position = |events: &[Value], event: &str, agent: Option<&str>| {
        events
            .iter()
            .position(|e| e["event"] == event && e["agent"].as_str() == agent)
            .unwrap_or_else(|| panic!("no {event}: {events:?}"))
    };

    // `agents stop` records the drain when it asks for it.
    let mut first = watch();
    after(None, "idle:rev");
    let out = ok(
        &root,
        "launcher",
        &["agents", "stop", "rev", "--drain", "--wait", "30"],
    );
    assert_eq!(out["data"]["agents"][0]["state"], "stopped", "{out}");
    let (events, cursor) = after(None, "stopped");
    let draining = position(&events, "draining", Some("rev"));
    let exited = position(&events, "exited", Some("rev"));
    assert!(draining < exited, "{events:?}");
    let asked = &events[draining];
    assert_eq!(asked["reason"], "requested", "{asked}");
    assert!(asked.get("incarnation").is_none(), "the stop's: {asked}");
    let started = &events[position(&events, "started", None)];
    assert_eq!(asked["supervisor_id"], started["supervisor_id"], "{asked}");
    assert_eq!(asked["pid"], started["pid"], "{asked}");
    assert_eq!(events[exited]["reason"], "drained", "{events:?}");
    first.child.wait().expect("reaped");

    // SIGTERM: the supervisor records its drain before its agents exit.
    let mut second = watch();
    after(cursor.as_deref(), "idle:rev");
    let pid = rustix::process::Pid::from_raw(second.child.id() as i32).expect("pid");
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("term");
    second.child.wait().expect("reaped");
    let (events, _) = after(cursor.as_deref(), "stopped");
    let draining = position(&events, "draining", None);
    let exited = position(&events, "exited", Some("rev"));
    assert!(draining < exited, "{events:?}");
    assert_eq!(events[draining]["reason"], "signal", "{events:?}");
    assert!(events[draining]["incarnation"].is_string(), "its own");
    assert_eq!(events[exited]["reason"], "signal", "{events:?}");
}
