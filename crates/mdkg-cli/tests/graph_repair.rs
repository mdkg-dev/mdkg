//! Graph freeze gates, including diagnostics with a damaged config.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

use mdkg_run::builds::{self, Kind};
use mdkg_session::builds::Build;
use serde_json::Value;

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_mdkg");
const DEADLINE: Duration = Duration::from_secs(30);

struct Fixture {
    top: common::temp::Root,
    graph: PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.top.cleanup();
    }
}

fn isolated(command: &mut Command, home: &Path) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    command
        .env_clear()
        .env("PATH", path)
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("MDKG_RUN_SECURITY", "/usr/bin/false")
        .env("MDKG_RUN_CODEX", "/usr/bin/false")
        .env("MDKG_RUN_CLAUDE", "/usr/bin/false")
        .env("MDKG_RUN_OPENCODE", "/usr/bin/false");
    common::without_launcher_env(command);
}

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn bounded(command: &mut Command) -> Output {
    // Files avoid stdout/stderr pipe capacity turning a timeout into a hang.
    let stem = std::env::temp_dir().join(format!("mdkg-repair-output-{}", uuid::Uuid::now_v7()));
    let out = stem.with_extension("out");
    let err = stem.with_extension("err");
    command
        .stdout(File::create(&out).expect("stdout"))
        .stderr(File::create(&err).expect("stderr"));
    let mut child = Running(command.spawn().expect("start command"));
    let deadline = Instant::now() + DEADLINE;
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("poll child") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "command did not return within {DEADLINE:?}: {command:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = fs::read(&out).expect("stdout bytes");
    let stderr = fs::read(&err).expect("stderr bytes");
    fs::remove_file(out).ok();
    fs::remove_file(err).ok();
    Output {
        status,
        stdout,
        stderr,
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    isolated(&mut command, root);
    command.arg("-C").arg(root).args(args);
    let out = bounded(&mut command);
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout)
        .expect("UTF-8")
        .trim()
        .to_string()
}

fn command(root: &Path, args: &[&str], json: bool) -> Command {
    let mut command = Command::new(BIN);
    isolated(&mut command, root);
    command
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .args(["--as", "fixture-reader"])
        .args(args);
    if json {
        command.arg("--json");
    }
    command
}

fn run(root: &Path, args: &[&str]) -> (Output, Value) {
    let out = bounded(&mut command(root, args, true));
    let body: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {out:?}"));
    common::conforms_envelope(&body);
    (out, body)
}

/// `status --json` in `root` as `actor`'s turn: the caller's turn mark,
/// and no `--as`, so `data.turn.here` says whether the turn is this
/// repository's (R1, the caller-turn proof).
fn status_in_turn(root: &Path, actor: &str, mark: &str) -> (Output, Value) {
    let mut command = Command::new(BIN);
    isolated(&mut command, root);
    command
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .env("MDKG_ACTOR", actor)
        .env("MDKG_RUN_TURN", mark)
        .args(["status", "--json"]);
    let out = bounded(&mut command);
    let body: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    common::conforms_envelope(&body);
    (out, body)
}

fn ok(root: &Path, args: &[&str]) -> Value {
    let (out, body) = run(root, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    body
}

fn fixture() -> Fixture {
    let f = uninstalled_fixture();
    ok(&f.top, &["install"]);
    f
}

fn uninstalled_fixture() -> Fixture {
    let top = common::temp::dir("mdkg-graph-repair");
    let top = top.canonical();
    common::test_git::init(&top, "main");
    ok(&top, &["init"]);
    common::claimable_work_template(&top, "task");
    git(&top, &["add", ".mdkg"]);
    git(&top, &["commit", "-qm", "fixture graph"]);
    let graph = top.join(".worktrees/graph");
    Fixture { top, graph }
}

#[test]
fn graph_writer_waits_before_reading_and_preserves_a_sync_edit() {
    // Seed main before install gives the graph checkout sole ownership of new nodes.
    let f = uninstalled_fixture();
    let config_path = f.top.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&config_path).expect("config")).expect("JSON");
    config["work"]["location"] = "git".into();
    fs::write(&config_path, serde_json::to_vec(&config).expect("JSON")).expect("shared work");
    git(&f.top, &["add", ".mdkg/config.json"]);
    git(&f.top, &["commit", "-qm", "shared work"]);
    let created = ok(&f.top, &["new", "task", "serialize graph writes"]);
    let id = created["data"]["node"]["id"].as_str().expect("id");
    let path = created["data"]["node"]["path"].as_str().expect("path");
    git(&f.top, &["add", ".mdkg"]);
    git(&f.top, &["commit", "-qm", "task"]);
    ok(&f.top, &["install"]);
    ok(&f.graph, &["claim", id]);
    let lock = File::options()
        .read(true)
        .write(true)
        .open(f.top.join(".git/mdkg/graph-worktree.lock"))
        .expect("graph lock");
    #[expect(
        clippy::disallowed_methods,
        reason = "simulates a graph worktree writer"
    )]
    lock.lock().expect("hold sync lock");
    let mut child = Running(
        command(&f.graph, &["done", id], true)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("writer"),
    );
    // A writer must not even read its node while a sync owns the checkout.
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        assert!(
            child.0.try_wait().expect("writer status").is_none(),
            "writer escaped graph lock"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let file = f.top.join(path);
    let mut content = fs::read_to_string(&file).expect("task");
    content.push_str("\nMain edit must survive the waiting writer.\n");
    fs::write(&file, content).expect("main edit");
    git(&f.top, &["add", path]);
    git(&f.top, &["commit", "-qm", "main edits same node"]);
    git(&f.graph, &["merge", "--ff-only", "main"]);
    drop(lock);
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(status) = child.0.try_wait().expect("writer status") {
            assert!(status.success(), "writer failed: {status}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "writer did not finish after sync"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let final_node = fs::read_to_string(f.graph.join(path)).expect("finished task");
    assert!(final_node.contains("Main edit must survive the waiting writer."));
    assert!(final_node.contains("status: done"));
}

fn index_lock(graph: &Path) -> PathBuf {
    Path::new(&git(graph, &["rev-parse", "--absolute-git-dir"])).join("index.lock")
}

fn freeze(graph: &Path) {
    fs::write(
        graph.join(".mdkg/config.json"),
        "interrupted config write; invalid JSON",
    )
    .expect("damage");
}

fn repair_diagnostic(body: &Value) -> &Value {
    body["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .find(|d| {
            d["message"]
                .as_str()
                .is_some_and(|m| m.contains("graph worktree needs repair"))
        })
        .unwrap_or_else(|| panic!("missing repair diagnostic: {body}"))
}

/// The warning a status command gives when it read no graph config (R2).
fn config_unread(body: &Value) -> &Value {
    let d = body["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .find(|d| {
            d["message"]
                .as_str()
                .is_some_and(|m| m.contains("graph config was not read"))
        })
        .unwrap_or_else(|| panic!("missing config-unread warning: {body}"));
    assert_eq!(d["code"], "graph.needs_repair", "{body}");
    assert_eq!(d["severity"], "warning", "{body}");
    d
}

fn snapshot(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(base: &Path, at: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(at).expect("snapshot folder") {
            let entry = entry.expect("entry");
            let kind = entry.file_type().expect("type");
            if kind.is_dir() {
                visit(base, &entry.path(), out);
            } else if kind.is_file() {
                out.insert(
                    entry
                        .path()
                        .strip_prefix(base)
                        .expect("relative")
                        .to_path_buf(),
                    fs::read(entry.path()).expect("read"),
                );
            } else {
                panic!("unexpected fixture type");
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(path, path, &mut out);
    out
}

#[test]
fn frozen_writers_refuse_before_parsing_a_damaged_config_or_creating_state() {
    let f = fixture();
    freeze(&f.graph);
    let before = snapshot(&f.graph);
    let local = snapshot(&f.top.join(".git/mdkg"));
    for args in [
        vec!["new", "task", "example"],
        vec!["update", "task-0", "--status", "review"],
        vec!["done", "task-0", "--checkpoint"],
        vec!["sync"],
        vec!["install", "--enable", "agents-md"],
        vec!["agents", "up", "worker", "--once"],
        vec![
            "agents",
            "add",
            "worker",
            "--harness",
            "codex",
            "--role",
            "worker",
        ],
        vec!["agents", "edit", "worker", "--harness", "codex"],
        vec!["agents", "rm", "worker"],
        vec!["format", "--write"],
        vec!["retype", "task-0", "bug"],
        vec!["anchor"],
        vec!["skills", "add", "mdkg-workflow"],
        vec!["init", "--dry-run"],
        vec!["goal", "done", "goal-0"],
        vec!["migrate", "--dry-run"],
    ] {
        let (out, body) = run(&f.graph, &args);
        assert!(!out.status.success(), "{args:?}: {body}");
        assert_eq!(
            repair_diagnostic(&body)["code"],
            "io.write_failed",
            "{args:?}"
        );
        assert!(
            repair_diagnostic(&body)["hint"]
                .as_str()
                .expect("guidance")
                .contains(" status")
        );
    }
    assert_eq!(snapshot(&f.graph), before);
    assert_eq!(snapshot(&f.top.join(".git/mdkg")), local);
}

#[test]
fn frozen_localize_refuses_before_config_reads_or_journal_creation() {
    for damaged_config in [false, true] {
        let f = fixture();
        let planned = ok(&f.graph, &["work", "localize", "--dry-run"]);
        let hash = planned["data"]["plan"].as_str().expect("localize plan");
        let journal = f.top.join(".git/mdkg/localize");
        assert!(!journal.exists(), "dry-run must not create a journal");
        if damaged_config {
            freeze(&f.graph);
        } else {
            fs::write(index_lock(&f.graph), "interrupted checkout").expect("index lock");
        }
        let before = snapshot(&f.graph);
        let metadata = snapshot(&f.top.join(".git/mdkg"));
        let index = index_lock(&f.graph).with_file_name("index");
        let index_before = fs::read(&index).expect("index bytes");
        let head = git(&f.graph, &["rev-parse", "HEAD"]);
        for args in [
            vec!["work", "localize", "--dry-run"],
            vec!["work", "localize", "--apply", hash],
        ] {
            let (out, body) = run(&f.graph, &args);
            assert!(!out.status.success(), "{args:?}: {body}");
            assert_eq!(body["schema"], "mdkg.work.localize.v1");
            assert_eq!(repair_diagnostic(&body)["code"], "io.write_failed");
            assert!(!journal.exists(), "{args:?} created localize metadata");
            assert_eq!(snapshot(&f.graph), before, "{args:?}");
            assert_eq!(snapshot(&f.top.join(".git/mdkg")), metadata, "{args:?}");
            assert_eq!(fs::read(&index).expect("index untouched"), index_before);
            assert_eq!(git(&f.graph, &["rev-parse", "HEAD"]), head);
        }
    }
}

#[test]
fn localize_refuses_an_unwritable_root_before_the_writers_lock_or_recovery() {
    if rustix::process::geteuid().is_root() {
        return; // root can write any folder, so nothing is refused
    }
    let f = fixture();
    let planned = ok(&f.graph, &["work", "localize", "--dry-run"]);
    let hash = planned["data"]["plan"].as_str().expect("localize plan");
    let writers = f.top.join(".git/mdkg/graph-worktree.lock");
    // Install makes the writers' lock file; one that's gone is made again
    // by whatever takes the lock, so a refusal that took it would show.
    assert!(writers.is_file(), "install made the writers' lock");
    fs::remove_file(&writers).expect("unlock");
    // A crashed writer's journal the next writer would recover, putting
    // the config back.
    let config = f.graph.join(".mdkg/config.json");
    let head = git(&f.graph, &["rev-parse", "HEAD"]);
    let old = git(&f.graph, &["hash-object", ".mdkg/config.json"]);
    let mut dirty = fs::read(&config).expect("config");
    dirty.push(b'\n');
    fs::write(&config, &dirty).expect("dirty config");
    let new = git(&f.graph, &["hash-object", ".mdkg/config.json"]);
    let journal = f.top.join(".git/mdkg/graph-write.journal");
    let entries = serde_json::json!({
        "head": head,
        "entries": [{"path": ".mdkg/config.json", "old": old, "new": new}],
    });
    fs::write(&journal, serde_json::to_vec(&entries).expect("json")).expect("journal");
    let root = f.graph.join(".mdkg");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).expect("0500");
    let before = snapshot(&f.graph);
    let metadata = snapshot(&f.top.join(".git/mdkg"));
    let (out, body) = run(&f.graph, &["work", "localize", "--apply", hash]);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("0700");
    assert!(!out.status.success(), "{body}");
    let text = body.to_string();
    assert!(text.contains(&root.display().to_string()), "{body}");
    assert!(text.contains("write permission"), "{body}");
    assert!(!writers.exists(), "no writers' lock made");
    assert_eq!(
        fs::read(&config).expect("config"),
        dirty,
        "nothing recovered"
    );
    assert_eq!(snapshot(&f.graph), before);
    assert_eq!(snapshot(&f.top.join(".git/mdkg")), metadata);
    assert_eq!(git(&f.graph, &["rev-parse", "HEAD"]), head);
}

#[test]
fn missing_config_is_reported_as_a_frozen_checkout_before_init_can_replace_it() {
    let f = fixture();
    fs::remove_file(f.graph.join(".mdkg/config.json")).expect("partial checkout deletion");
    for args in [vec!["new", "task", "example"], vec!["init"]] {
        let (out, body) = run(&f.graph, &args);
        assert!(!out.status.success());
        repair_diagnostic(&body);
        assert!(!f.graph.join(".mdkg/config.json").exists());
    }
}

#[test]
fn doctor_and_both_status_commands_show_paths_and_recovery_with_a_broken_config() {
    let f = fixture();
    freeze(&f.graph);
    let before = snapshot(&f.graph);
    for args in [vec!["doctor"], vec!["status"], vec!["agents", "status"]] {
        let (out, body) = run(&f.graph, &args);
        if args == ["doctor"] {
            assert!(!out.status.success(), "{args:?}: {body}");
        }
        let repair = repair_diagnostic(&body);
        assert!(
            repair["message"]
                .as_str()
                .expect("message")
                .contains(".mdkg/config.json")
        );
        let hint = repair["hint"].as_str().expect("commands");
        assert!(
            hint.starts_with("git -C") && hint.contains(" status"),
            "{hint}"
        );
        assert!(
            hint.contains("restore --source=HEAD")
                && !hint.contains("reset --hard")
                && !hint.contains("clean -")
        );
        if args != ["doctor"] {
            // R1 and R2: the status commands answer, without the config.
            assert!(out.status.success(), "{args:?}: {body}");
            assert_eq!(repair["severity"], "warning");
            assert!(body.get("data").is_some(), "{body}");
            config_unread(&body);
        }
        let text = bounded(&mut command(&f.graph, &args, false));
        assert!(String::from_utf8_lossy(&text.stderr).contains("graph worktree needs repair"));
        assert!(String::from_utf8_lossy(&text.stderr).contains("git -C"));
    }
    assert_eq!(snapshot(&f.graph), before);
}

/// With the graph checkout needing repair (a modified tracked node file,
/// Git's index lock, or a changed config), `status` and `agents status`
/// answer with their data and a `graph.needs_repair` warning carrying the
/// reason and the paths, and exit 0, from the primary checkout and the
/// graph checkout alike; writes stay refused. Only in the graph checkout,
/// and only where its config can't be trusted (the lock and the config),
/// the config isn't read, and a second warning says what was left out: a
/// config that isn't JSON still answers.
#[test]
fn status_commands_answer_with_the_repair_state_while_writes_stay_refused() {
    for damage in ["node", "index.lock", "config"] {
        let f = fixture();
        let node = f.graph.join(".mdkg/work/task-held.md");
        fs::create_dir_all(node.parent().expect("work")).expect("work folder");
        let made = ok(&f.top, &["new", "task", "held while frozen"]);
        let id = made["data"]["node"]["id"].as_str().expect("id").to_owned();
        let local = f
            .top
            .join(made["data"]["node"]["path"].as_str().expect("path"));
        fs::copy(&local, &node).expect("node in the graph checkout");
        fs::remove_file(&local).expect("one copy");
        git(&f.graph, &["add", ".mdkg/work/task-held.md"]);
        git(&f.graph, &["commit", "-qm", "a node"]);
        let claimed = ok(&f.graph, &["claim", &id]);
        let scope = claimed["data"]["lease"]["scope"].clone();
        // A live turn of `fixture-reader` here, held while the test runs.
        let mark = uuid::Uuid::now_v7().to_string();
        let _turn = mdkg_session::hooks::record_turn_context(
            &f.top.join(".git"),
            &mark,
            &mdkg_session::hooks::TurnContext {
                actor: "fixture-reader".into(),
                harness: mdkg_session::Harness::Codex,
                session: None,
                cwd: f.graph.clone(),
                starting_head: None,
            },
        )
        .expect("record the turn");
        match damage {
            "node" => {
                let text = fs::read_to_string(&node).expect("node");
                fs::write(&node, format!("{text}\nAn edit a lane left uncommitted.\n"))
                    .expect("edit");
            }
            "index.lock" => fs::write(index_lock(&f.graph), "interrupted").expect("lock"),
            _ => freeze(&f.graph),
        }
        let trusted = damage == "node";
        for caller in [&f.top, &f.graph] {
            for args in [vec!["status"], vec!["agents", "status"]] {
                let (out, body) = run(caller, &args);
                assert!(
                    out.status.success(),
                    "{damage} {args:?} in {caller:?}: {body}"
                );
                assert_eq!(body["ok"], true, "{body}");
                let repair = repair_diagnostic(&body);
                assert_eq!(repair["code"], "graph.needs_repair", "{body}");
                assert_eq!(repair["severity"], "warning", "{body}");
                assert!(repair["hint"].as_str().expect("hint").starts_with("git -C"));
                let related = repair["related"].to_string();
                let unread = body.to_string().contains("graph config was not read");
                let reads = trusted || caller == f.top.as_path();
                assert_eq!(unread, !reads, "{damage} {args:?} in {caller:?}: {body}");
                if reads {
                    assert!(body["data"].get("config_unread").is_none(), "{body}");
                } else {
                    config_unread(&body);
                    // R2: the data marks the fields it couldn't read.
                    let marked = &body["data"]["config_unread"];
                    assert!(
                        !marked["reason"].as_str().expect("reason").is_empty(),
                        "{body}"
                    );
                    let fields = marked["unavailable"].to_string();
                    let expected = if args == ["status"] {
                        "leases[].node"
                    } else {
                        "agents[].policy"
                    };
                    assert!(fields.contains(expected), "{body}");
                }
                match damage {
                    "node" => assert!(related.contains(".mdkg/work/task-held.md"), "{body}"),
                    "config" => assert!(related.contains(".mdkg/config.json"), "{body}"),
                    _ => assert!(
                        repair["message"]
                            .as_str()
                            .expect("m")
                            .contains("index.lock"),
                        "{body}"
                    ),
                }
                if args == ["status"] {
                    let data = &body["data"];
                    assert_eq!(data["actor"], "fixture-reader", "{body}");
                    let lease = data["leases"]
                        .as_array()
                        .expect("leases")
                        .iter()
                        .find(|l| l["scope"] == scope)
                        .unwrap_or_else(|| panic!("the held lease: {body}"));
                    assert_eq!(lease["mine"], true, "{body}");
                    assert_eq!(lease["status"], "active", "{body}");
                    // The caller-turn proof the host runs per room answers.
                    let (out, body) = status_in_turn(caller, "fixture-reader", &mark);
                    assert!(out.status.success(), "{damage} in {caller:?}: {body}");
                    assert_eq!(body["data"]["turn"]["here"], true, "{body}");
                    assert_eq!(body["data"]["actor"], "fixture-reader", "{body}");
                    repair_diagnostic(&body);
                } else {
                    assert!(body["data"]["agents"].is_array(), "{body}");
                }
                let text = bounded(&mut command(caller, &args, false));
                assert!(text.status.success(), "{text:?}");
                assert!(
                    String::from_utf8_lossy(&text.stderr).contains("graph worktree needs repair")
                );
            }
        }
        // R3: writes stay refused, in the graph checkout, until repair.
        let before = snapshot(&f.graph);
        let (out, body) = run(&f.graph, &["new", "task", "refused"]);
        assert!(!out.status.success(), "{damage}: {body}");
        assert_eq!(body["ok"], false);
        assert_eq!(
            repair_diagnostic(&body)["code"],
            "io.write_failed",
            "{body}"
        );
        assert_eq!(repair_diagnostic(&body)["severity"], "error", "{body}");
        assert_eq!(snapshot(&f.graph), before);
    }
}

#[test]
fn a_lock_or_wrong_branch_freezes_writers_with_an_otherwise_valid_config() {
    for state in ["index.lock", "branch"] {
        let f = fixture();
        if state == "index.lock" {
            fs::write(index_lock(&f.graph), "interrupted").expect("lock");
        } else {
            git(&f.graph, &["switch", "-qc", "other"]);
        }
        let before = snapshot(&f.graph);
        let (out, body) = run(&f.graph, &["new", "task", "example"]);
        assert!(!out.status.success());
        assert!(
            repair_diagnostic(&body)["message"]
                .as_str()
                .expect("state")
                .contains(if state == "index.lock" {
                    "index.lock"
                } else {
                    "HEAD is not"
                })
        );
        for args in [vec!["status"], vec!["agents", "status"], vec!["doctor"]] {
            let (_, body) = run(&f.graph, &args);
            let hint = repair_diagnostic(&body)["hint"].as_str().expect("guidance");
            if state == "index.lock" {
                assert!(hint.contains("no Git process is running"));
            } else {
                assert!(hint.contains("switch --no-overwrite-ignore mdkg-sync"));
            }
        }
        assert_eq!(snapshot(&f.graph), before);
    }
}

#[test]
fn hidden_index_changes_freeze_writers_and_read_only_diagnostics() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let f = fixture();
        git(&f.graph, &["update-index", flag, "--", ".mdkg/config.json"]);
        if flag == "--assume-unchanged" {
            freeze(&f.graph);
        } else {
            fs::remove_file(f.graph.join(".mdkg/config.json")).expect("hidden missing config");
        }
        assert!(git(&f.graph, &["diff", "--name-only"]).is_empty());
        let before = snapshot(&f.graph);
        let index = index_lock(&f.graph).with_file_name("index");
        let index_before = fs::read(&index).expect("index");
        for args in [
            vec!["new", "task", "example"],
            vec!["agents", "up", "worker", "--once"],
            vec!["install"],
            vec!["sync"],
            vec!["status"],
            vec!["agents", "status"],
            vec!["doctor"],
        ] {
            let (out, body) = run(&f.graph, &args);
            let reads = args.contains(&"status");
            assert_eq!(out.status.success(), reads, "{args:?}: {body}");
            if reads {
                config_unread(&body);
            }
            let diagnostic = repair_diagnostic(&body);
            let message = diagnostic["message"].as_str().expect("state");
            assert!(
                message.contains("index flags") && message.contains(".mdkg/config.json"),
                "{message}"
            );
            let hint = diagnostic["hint"].as_str().expect("guidance");
            assert!(
                hint.contains("--no-assume-unchanged") && hint.contains("--no-skip-worktree"),
                "{hint}"
            );
            assert!(
                !hint.contains(" restore "),
                "unhide changes before suggesting a restore: {hint}"
            );
        }
        for args in [vec!["status"], vec!["agents", "status"], vec!["doctor"]] {
            let (out, body) = run(&f.top, &args);
            // The primary checkout's own config is intact: read as usual.
            assert_eq!(out.status.success(), args != ["doctor"], "{args:?}: {body}");
            repair_diagnostic(&body);
            assert!(
                !body.to_string().contains("graph config was not read"),
                "{body}"
            );
        }
        let text = bounded(&mut command(&f.graph, &["doctor"], false));
        assert!(String::from_utf8_lossy(&text.stderr).contains("index flags"));
        assert_eq!(snapshot(&f.graph), before);
        assert_eq!(fs::read(index).expect("index untouched"), index_before);
    }
}

#[test]
fn graph_writers_cannot_bypass_freeze_through_a_linked_parent_or_graph_folder() {
    for parent in [true, false] {
        let f = fixture();
        let (entry, moved, actual) = if parent {
            (
                f.top.join(".worktrees"),
                f.top.join("saved-worktrees"),
                f.top.join("saved-worktrees/graph"),
            )
        } else {
            (
                f.graph.clone(),
                f.top.join("saved-graph"),
                f.top.join("saved-graph"),
            )
        };
        fs::rename(&entry, &moved).expect("move graph");
        std::os::unix::fs::symlink(&moved, &entry).expect("link");
        let before = snapshot(&actual);
        let local = snapshot(&f.top.join(".git/mdkg"));
        for caller in [&f.graph, &actual] {
            for args in [
                vec!["new", "task", "example"],
                vec!["update", "task-0", "--status", "done"],
                vec!["done", "task-0"],
                vec!["install", "--enable", "agents-md"],
                vec!["sync"],
                vec!["agents", "up", "worker", "--once"],
            ] {
                let (out, body) = run(caller, &args);
                assert!(!out.status.success(), "{args:?} through {caller:?}: {body}");
                assert!(
                    body["diagnostics"]
                        .to_string()
                        .contains("must be a plain folder"),
                    "{body}"
                );
            }
        }
        assert_eq!(snapshot(&actual), before);
        assert_eq!(snapshot(&f.top.join(".git/mdkg")), local);
    }
}

#[test]
fn an_unresolvable_graph_link_leaves_primary_and_sibling_writers_usable() {
    let f = fixture();
    let worker = f.top.join("worker");
    git(
        &f.top,
        &[
            "worktree",
            "add",
            "-qb",
            "worker",
            worker.to_str().expect("path"),
        ],
    );
    let moved = f.top.join("saved-graph");
    fs::rename(&f.graph, &moved).expect("move graph");
    std::os::unix::fs::symlink(&f.graph, &f.graph).expect("unresolvable graph link");
    let before = snapshot(&moved);
    for caller in [&f.top, &worker] {
        ok(caller, &["new", "task", "independent checkout"]);
    }
    let (out, _) = run(&moved, &["new", "task", "must refuse"]);
    assert!(!out.status.success());
    assert_eq!(snapshot(&moved), before);
}

#[test]
fn graph_links_to_independent_checkouts_do_not_make_their_writers_graph_writers() {
    for target_primary in [true, false] {
        let f = fixture();
        let worker = f.top.join("worker");
        git(
            &f.top,
            &[
                "worktree",
                "add",
                "-qb",
                "worker",
                worker.to_str().expect("path"),
            ],
        );
        let moved = f.top.join("saved-graph");
        fs::rename(&f.graph, &moved).expect("move graph");
        let target = if target_primary { &f.top } else { &worker };
        std::os::unix::fs::symlink(target, &f.graph).expect("graph alias to independent checkout");
        let before = snapshot(&moved);
        for caller in [&f.top, &worker] {
            ok(caller, &["new", "task", "independent checkout"]);
        }
        let (out, _) = run(&moved, &["new", "task", "must refuse"]);
        assert!(!out.status.success());
        assert_eq!(snapshot(&moved), before);
    }
}

#[test]
fn a_graph_git_pointer_to_common_refuses_before_any_writer_or_startup_changes() {
    for link in [false, true] {
        let f = fixture();
        let entry = f.graph.join(".git");
        if link {
            fs::remove_file(&entry).expect("remove pointer");
            std::os::unix::fs::symlink(f.top.join(".git"), &entry).expect("link to common");
        } else {
            fs::write(
                &entry,
                format!("gitdir: {}\n", f.top.join(".git").display()),
            )
            .expect("pointer to common");
        }
        let config = fs::read(f.graph.join(".mdkg/config.json")).expect("config");
        let index = fs::read(f.top.join(".git/index")).expect("primary index");
        let local = snapshot(&f.top.join(".git/mdkg"));
        for args in [
            vec!["new", "task", "example"],
            vec!["install", "--enable", "agents-md"],
            vec!["agents", "up", "worker", "--once"],
            vec!["sync"],
        ] {
            let (out, _) = run(&f.graph, &args);
            assert!(!out.status.success(), "{args:?}: {out:?}");
        }
        assert_eq!(
            fs::read(f.graph.join(".mdkg/config.json")).expect("config"),
            config
        );
        assert_eq!(
            fs::read(f.top.join(".git/index")).expect("primary index"),
            index
        );
        assert_eq!(snapshot(&f.top.join(".git/mdkg")), local);
        assert!(!f.graph.join("AGENTS.md").exists());
    }
}

#[test]
fn a_graph_registration_through_an_alias_still_freezes_writers() {
    for moved in [false, true] {
        let f = fixture();
        let admin = PathBuf::from(git(&f.graph, &["rev-parse", "--absolute-git-dir"]));
        let alias = f.top.join("graph-alias");
        std::os::unix::fs::symlink(&f.graph, &alias).expect("registration alias");
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", alias.join(".git").display()),
        )
        .expect("alias backlink");
        fs::write(admin.join("index.lock"), "interrupted").expect("lock");
        let actual = if moved {
            let actual = f.top.join("saved-graph");
            fs::rename(&f.graph, &actual).expect("move graph");
            std::os::unix::fs::symlink(&actual, &f.graph).expect("graph slot link");
            actual
        } else {
            f.graph.clone()
        };
        let before = snapshot(&actual);
        for args in [
            vec!["new", "task", "example"],
            vec!["install", "--enable", "agents-md"],
            vec!["sync"],
            vec!["agents", "up", "worker", "--once"],
        ] {
            let (out, _) = run(&actual, &args);
            assert!(!out.status.success(), "{args:?}: {out:?}");
        }
        assert_eq!(snapshot(&actual), before);
    }
}

#[test]
fn case_only_git_worktree_moves_keep_the_freeze_and_repair_gates() {
    let f = fixture();
    let upper = f.top.join(".worktrees/Graph");
    if !upper.exists() {
        eprintln!("not run: filesystem is case-sensitive");
        return;
    }
    let temporary = f.top.join(".worktrees/moving-graph");
    git(
        &f.top,
        &[
            "worktree",
            "move",
            f.graph.to_str().expect("path"),
            temporary.to_str().expect("path"),
        ],
    );
    git(
        &f.top,
        &[
            "worktree",
            "move",
            temporary.to_str().expect("path"),
            upper.to_str().expect("path"),
        ],
    );
    ok(&upper, &["install", "--enable", "agents-md", "--dry-run"]);
    let lock = index_lock(&upper);
    fs::write(&lock, "interrupted").expect("lock");
    let before = snapshot(&upper);
    let (out, body) = run(&upper, &["new", "task", "example"]);
    assert!(!out.status.success(), "{body}");
    repair_diagnostic(&body);
    for args in [vec!["status"], vec!["agents", "status"], vec!["doctor"]] {
        let (_, body) = run(&upper, &args);
        assert!(
            repair_diagnostic(&body)["message"]
                .as_str()
                .expect("state")
                .contains("index.lock")
        );
    }
    assert_eq!(snapshot(&upper), before);
    fs::remove_file(lock).expect("repair");
    ok(&upper, &["new", "task", "repaired case variant"]);
}

#[test]
fn a_separate_git_directory_allows_init_and_primary_and_linked_writers() {
    for common_name in ["repository-data", ".git"] {
        let top = common::temp::dir("mdkg-separate-git-repair");
        let project = top.join("checkout");
        fs::create_dir_all(&project).expect("project");
        let f = Fixture {
            top: top.canonical(),
            graph: fs::canonicalize(&project).expect("project"),
        };
        let common = f.top.join(common_name);
        git(
            &f.graph,
            &[
                "init",
                "-qb",
                "main",
                "--separate-git-dir",
                common.to_str().expect("path"),
            ],
        );
        ok(&f.graph, &["init"]);
        ok(&f.graph, &["new", "task", "primary checkout"]);
        git(&f.graph, &["add", ".mdkg"]);
        git(&f.graph, &["commit", "-qm", "initial graph"]);
        let worker = f.top.join("worker");
        git(
            &f.graph,
            &[
                "worktree",
                "add",
                "-qb",
                "worker",
                worker.to_str().expect("path"),
            ],
        );
        ok(&worker, &["new", "task", "linked checkout"]);
        ok(&f.graph, &["new", "task", "primary with linked checkout"]);
    }
}

#[test]
fn init_beneath_a_frozen_or_damaged_checkout_refuses_without_creating_the_directory() {
    for damaged_git in [false, true] {
        let f = fixture();
        if damaged_git {
            fs::write(f.graph.join(".git"), "broken Git entry").expect("damaged topology");
        } else {
            freeze(&f.graph);
        }
        let missing = f.graph.join("missing/nested");
        let before = snapshot(&f.graph);
        // Use the existing checkout as cwd but the missing directory as root.
        let mut command = Command::new(BIN);
        isolated(&mut command, &f.top);
        command
            .current_dir(&f.graph)
            .arg("--root")
            .arg(&missing)
            .args(["init", "--json"]);
        let out = bounded(&mut command);
        assert!(!out.status.success(), "{out:?}");
        if !damaged_git {
            let body: Value = serde_json::from_slice(&out.stdout).expect("JSON");
            repair_diagnostic(&body);
        }
        assert!(!f.graph.join("missing").exists());
        assert_eq!(snapshot(&f.graph), before);
    }
}

#[test]
fn frozen_diagnostics_return_with_build_warnings_while_receiver_and_graph_locks_are_held() {
    let f = fixture();
    let dir = mdkg_session::state::run_dir(&f.graph).expect("run dir");
    let version = ok(&f.graph, &["version"]);
    let build = Build {
        version: version["data"]["version"].as_str().expect("version").into(),
        commit: "sample-older-build".into(),
        dirty: Some(false),
        built: version["data"]["built"].as_str().expect("built").into(),
    };
    let _build =
        builds::publish(&dir, Kind::Mcp, Path::new(BIN), build, vec![]).expect("build receipt");
    let common = f.top.join(".git");
    let hooks = mdkg_session::hooks::dir(&common);
    fs::create_dir_all(hooks.join("receiver")).expect("receiver folder");
    let mut locks = Vec::new();
    for path in [
        hooks.join("threads.lock"),
        hooks.join("receiver/observer.lock"),
        common.join("mdkg/graph-worktree.lock"),
    ] {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .expect("lock file");
        #[expect(
            clippy::disallowed_methods,
            reason = "holds the graph locks under repair"
        )]
        lock.lock().expect("exclusive lock");
        locks.push(lock);
    }
    freeze(&f.graph);
    let before = snapshot(&f.graph);
    for args in [vec!["status"], vec!["agents", "status"], vec!["doctor"]] {
        let (out, body) = run(&f.graph, &args);
        assert_eq!(out.status.success(), args != ["doctor"], "{args:?}: {body}");
        repair_diagnostic(&body);
        // `status` shows no build warnings, frozen or not; `agents status`
        // keeps them in its data.
        if args == ["status"] {
            continue;
        }
        if args == ["agents", "status"] {
            assert!(
                body["data"]["build_warnings"]
                    .to_string()
                    .contains("mixed mdkg builds"),
                "{body}"
            );
            continue;
        }
        assert!(
            body["diagnostics"]
                .as_array()
                .expect("diagnostics")
                .iter()
                .any(|d| d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("mixed mdkg builds"))),
            "{body}"
        );
    }
    assert_eq!(snapshot(&f.graph), before);
    drop(locks);
}

#[test]
fn printed_repair_commands_thaw_writers_and_preserve_untracked_and_ignored_files() {
    let f = fixture();
    freeze(&f.graph);
    fs::write(f.graph.join("local-notes"), "wanted untracked content").expect("notes");
    fs::OpenOptions::new()
        .append(true)
        .open(f.top.join(".git/info/exclude"))
        .expect("exclude")
        .write_all(b"\nlocal-cache\n")
        .expect("ignore cache");
    fs::write(f.graph.join("local-cache"), "wanted ignored content").expect("cache");
    let (_, body) = run(&f.graph, &["doctor"]);
    let hint = repair_diagnostic(&body)["hint"].as_str().expect("hint");
    for line in hint.lines().filter(|l| l.contains("restore --source=HEAD")) {
        let cmd = line.split_once(": git ").expect("exact command").1;
        let mut command = Command::new("/bin/sh");
        isolated(&mut command, &f.top);
        command.args(["-c", &format!("git {cmd}")]);
        assert!(bounded(&mut command).status.success());
    }
    ok(&f.graph, &["new", "task", "after repair"]);
    assert_eq!(
        fs::read_to_string(f.graph.join("local-notes")).expect("notes"),
        "wanted untracked content"
    );
    assert_eq!(
        fs::read_to_string(f.graph.join("local-cache")).expect("cache"),
        "wanted ignored content"
    );
    let (_, doctor) = run(&f.graph, &["doctor"]);
    assert!(
        doctor["data"]["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .any(|c| c["name"] == "graph_worktree" && c["status"] == "ok")
    );
}

#[test]
fn an_unaffected_checkout_can_create_nodes_while_the_shared_graph_is_frozen() {
    let f = fixture();
    freeze(&f.graph);
    let before = snapshot(&f.graph);
    ok(&f.top, &["new", "task", "outside the frozen checkout"]);
    assert_eq!(snapshot(&f.graph), before);
}

#[test]
fn pinned_primary_and_sibling_diagnostics_still_show_the_shared_graph_repair() {
    let f = fixture();
    let sibling = f.top.join("sibling");
    git(
        &f.top,
        &[
            "worktree",
            "add",
            "-qb",
            "sibling",
            sibling.to_str().expect("path"),
            "main",
        ],
    );
    freeze(&f.graph);
    for caller in [&f.top, &sibling] {
        for args in [vec!["status"], vec!["agents", "status"], vec!["doctor"]] {
            let mut cmd = command(caller, &args, true);
            cmd.env("MDKG_TRUSTED_COMMON_DIR", f.top.join(".git"))
                .env("MDKG_TRUSTED_WORKTREE", caller);
            let out = bounded(&mut cmd);
            let body: Value = serde_json::from_slice(&out.stdout).expect("diagnostic envelope");
            // Their own configs are intact: the status commands answer.
            assert_eq!(out.status.success(), args != ["doctor"], "{args:?}: {body}");
            assert!(
                !body.to_string().contains("graph config was not read"),
                "{body}"
            );
            let repair = repair_diagnostic(&body);
            assert!(
                repair["message"]
                    .as_str()
                    .expect("state")
                    .contains(".mdkg/config.json")
            );
            assert!(
                repair["hint"]
                    .as_str()
                    .expect("guidance")
                    .contains(" status")
            );
        }
    }
}

fn identity_key(root: &Path) -> String {
    let config: Value =
        serde_json::from_slice(&fs::read(root.join(".mdkg/config.json")).expect("config"))
            .expect("JSON");
    format!(
        "mdkg.graph.{}.worktree",
        config["graph_id"].as_str().expect("graph ID")
    )
}

#[test]
fn missing_duplicate_and_wrong_identity_records_refuse_without_repairing_them() {
    for state in ["missing", "duplicate", "wrong", "unsafe-admin"] {
        let f = fixture();
        let key = identity_key(&f.top);
        let worker = f.top.join("worker");
        git(
            &f.top,
            &[
                "worktree",
                "add",
                "-qb",
                "worker",
                worker.to_str().expect("path"),
            ],
        );
        match state {
            "missing" => {
                git(&f.top, &["config", "--local", "--unset-all", &key]);
            }
            "duplicate" => {
                git(&f.top, &["config", "--local", "--add", &key, "graph"]);
            }
            "wrong" => {
                git(&f.top, &["config", "--local", &key, "worker"]);
            }
            _ => {
                git(&f.top, &["config", "--local", &key, "../graph"]);
            }
        }
        let before = snapshot(&f.graph);
        let local = fs::read(f.top.join(".git/config")).expect("local config");
        for args in [
            vec!["new", "task", "must refuse"],
            vec!["install", "--enable", "agents-md"],
            vec!["sync"],
            vec!["agents", "up", "worker", "--once"],
        ] {
            let (out, body) = run(&f.graph, &args);
            assert!(!out.status.success(), "{state} {args:?}: {body}");
            assert!(body.to_string().contains("identity needs repair"), "{body}");
            assert!(body.to_string().contains("install"), "{body}");
        }
        let (_, doctor) = run(&f.top, &["doctor"]);
        assert!(
            doctor["data"]["checks"]
                .as_array()
                .expect("checks")
                .iter()
                .any(|check| check["name"] == "graph_worktree" && check["status"] == "error"),
            "{doctor}"
        );
        assert_eq!(snapshot(&f.graph), before);
        assert_eq!(
            fs::read(f.top.join(".git/config")).expect("local config"),
            local
        );
        // The ordinary primary remains a usable writer despite bad registration.
        ok(&f.top, &["new", "task", "primary remains independent"]);
    }
}

#[test]
fn moved_graph_identity_survives_branch_changes_and_keeps_observation_only_freeze() {
    let f = fixture();
    let moved = f.top.join("renamed-graph");
    git(
        &f.top,
        &[
            "worktree",
            "move",
            f.graph.to_str().expect("path"),
            moved.to_str().expect("path"),
        ],
    );
    git(&moved, &["switch", "-qc", "wrong-branch"]);
    let before = snapshot(&moved);
    let local = fs::read(f.top.join(".git/config")).expect("local config");
    for args in [
        vec!["new", "task", "must refuse"],
        vec!["sync"],
        vec!["agents", "up", "worker", "--once"],
    ] {
        let (out, body) = run(&moved, &args);
        assert!(!out.status.success(), "{args:?}: {body}");
        let diagnostic = repair_diagnostic(&body);
        assert!(
            diagnostic["message"]
                .as_str()
                .expect("reason")
                .contains("HEAD is not")
        );
        assert!(diagnostic.to_string().contains("renamed-graph"));
    }
    let (_, doctor) = run(&f.top, &["doctor"]);
    assert!(doctor.to_string().contains("renamed-graph"), "{doctor}");
    assert_eq!(snapshot(&moved), before);
    assert_eq!(
        fs::read(f.top.join(".git/config")).expect("local config"),
        local
    );
    git(&moved, &["switch", "mdkg-sync"]);
    ok(&f.top, &["install"]);
    ok(&moved, &["new", "task", "repaired graph"]);
}

#[test]
fn identity_review_moved_checkout_missing_record_is_visible_to_all_diagnostics() {
    let f = fixture();
    let key = identity_key(&f.top);
    let moved = f.top.join("relocated");
    git(
        &f.top,
        &[
            "worktree",
            "move",
            f.graph.to_str().expect("path"),
            moved.to_str().expect("path"),
        ],
    );
    git(&f.top, &["config", "--local", "--unset-all", &key]);
    let config = fs::read(f.top.join(".git/config")).expect("local config");
    for caller in [&f.top, &moved] {
        for args in [vec!["status"], vec!["agents", "status"]] {
            let (out, body) = run(caller, &args);
            assert!(!out.status.success(), "{caller:?} {args:?}: {body}");
            assert!(body.to_string().contains("missing"), "{body}");
        }
        let (_, doctor) = run(caller, &["doctor"]);
        assert!(
            doctor["data"]["checks"]
                .as_array()
                .expect("checks")
                .iter()
                .any(|check| check["name"] == "graph_worktree" && check["status"] == "error"),
            "{doctor}"
        );
    }
    assert_eq!(fs::read(f.top.join(".git/config")).expect("config"), config);
}

/// A tracked path holding a newline can't print a line of the repair
/// guidance: its commands quote it as `$'...'`, in a refused writer
/// (`new`) and in doctor from the main checkout.
#[test]
fn a_path_s_newline_never_prints_a_guidance_line() {
    let f = fixture();
    let name = ".mdkg/a\nrun this forged step.md";
    fs::write(f.graph.join(name), "x").expect("file");
    git(&f.graph, &["add", "--", name]);
    for (dir, args) in [
        (&f.graph, vec!["new", "task", "example"]),
        (&f.top, vec!["doctor"]),
    ] {
        let text = bounded(&mut command(dir, &args, false));
        assert!(!text.status.success(), "{args:?}");
        let err = String::from_utf8_lossy(&text.stderr);
        assert!(
            err.contains("graph worktree needs repair"),
            "{args:?}: {err}"
        );
        assert!(
            !err.lines()
                .any(|l| l.trim_start().starts_with("run this forged")),
            "{args:?}: {err}"
        );
        let (_, body) = run(dir, &args);
        let hint = repair_diagnostic(&body)["hint"].as_str().expect("hint");
        assert!(
            hint.contains("$'.mdkg/a\\nrun this forged step.md'")
                || hint.contains("a\\nrun this forged step.md'"),
            "{args:?}: {hint}"
        );
        assert!(
            !hint.lines().any(|l| l.starts_with("run this forged")),
            "{args:?}: {hint}"
        );
    }
}

/// `mdkg` run from `cwd` against `root`, as a lane runs a command with
/// `--root` on the shared graph checkout, with `vars` set.
fn run_from(cwd: &Path, root: &Path, args: &[&str], vars: &[(&str, &str)]) -> (Output, Value) {
    let mut command = command(root, args, true);
    command.current_dir(cwd);
    for (k, v) in vars {
        command.env(k, v);
    }
    let out = bounded(&mut command);
    let body: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {out:?}"));
    common::conforms_envelope(&body);
    (out, body)
}

/// The fixture with work nodes in git, a lane worktree branched from main,
/// and a task filed after that branch point, committed on the graph branch
/// as a hand graph commit would. Returns the lane, the task id and path.
fn lane_and_newer_task(f: &Fixture) -> (PathBuf, String, String) {
    let config_path = f.top.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&config_path).expect("config")).expect("JSON");
    config["work"]["location"] = "git".into();
    fs::write(&config_path, serde_json::to_vec(&config).expect("JSON")).expect("shared work");
    git(&f.top, &["add", ".mdkg/config.json"]);
    git(&f.top, &["commit", "-qm", "shared work"]);
    ok(&f.top, &["install"]);
    let lane = f.top.join(".worktrees/lane");
    git(
        &f.top,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane",
            lane.to_str().expect("UTF-8"),
            "main",
        ],
    );
    let created = ok(&f.graph, &["new", "task", "filed after the branch point"]);
    let id = created["data"]["node"]["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let path = created["data"]["node"]["path"]
        .as_str()
        .expect("path")
        .to_owned();
    git(&f.graph, &["add", &path]);
    git(&f.graph, &["commit", "-qm", "file the task"]);
    (lane, id, path)
}

/// The graph checkout's tracked files and index match HEAD.
fn tracked_clean(graph: &Path) {
    assert_eq!(
        git(graph, &["status", "--porcelain", "--untracked-files=no"]),
        "",
        "the graph checkout was left changed"
    );
}

/// A host's lane report, replayed: a lane can't see a task filed after its
/// branch point, so it edits and saves the task with `--root` on the
/// shared graph checkout. The save is committed there under the graph
/// writer's lock, so the checkout stays clean and the lane's next graph
/// command (`update --status review`) runs instead of finding it frozen.
#[test]
fn a_lane_s_save_in_the_graph_checkout_is_committed_and_leaves_it_writable() {
    let f = fixture();
    let (lane, id, path) = lane_and_newer_task(&f);
    let (out, _) = run(&lane, &["show", &id]);
    assert!(
        !out.status.success(),
        "the lane's checkout predates the task"
    );
    let (out, edit) = run_from(&lane, &f.graph, &["node", "edit", &id], &[]);
    assert!(out.status.success(), "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nProgress from the lane.\n")).expect("edit");
    let before = git(&f.graph, &["rev-parse", "HEAD"]);
    let (out, saved) = run_from(&lane, &f.graph, &["node", "save", &id], &[]);
    assert!(out.status.success(), "{saved}");
    let head = git(&f.graph, &["rev-parse", "HEAD"]);
    assert_ne!(head, before, "the save is committed");
    assert_eq!(git(&f.graph, &["rev-parse", "HEAD^"]), before);
    assert_eq!(saved["data"]["commit"], head.as_str(), "{saved}");
    assert_eq!(saved["data"]["written"], true, "{saved}");
    assert_eq!(
        git(&f.graph, &["symbolic-ref", "HEAD"]),
        "refs/heads/mdkg-sync"
    );
    // One commit of the node's file alone, holding the progress.
    assert_eq!(
        git(
            &f.graph,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]
        ),
        path
    );
    assert!(git(&f.graph, &["show", &format!("HEAD:{path}")]).contains("Progress from the lane."));
    assert_eq!(git(&f.graph, &["status", "--porcelain"]), "");
    assert!(!copy.exists(), "the saved copy is removed");
    // The lane's own checkout is untouched.
    assert_eq!(git(&lane, &["status", "--porcelain"]), "");
    // Every graph command still runs: these next steps were once refused
    // with "graph worktree needs repair".
    let (out, review) = run_from(&lane, &f.graph, &["update", &id, "--status", "review"], &[]);
    assert!(out.status.success(), "{review}");
    let (out, status) = run(&f.graph, &["status"]);
    assert!(out.status.success(), "{status}");
    ok(&f.graph, &["new", "task", "the next graph write"]);
    tracked_clean(&f.graph);
}

/// A save in the graph checkout that fails after its rename puts the
/// node's file back: when the folder sync fails (`node_renamed`), and when
/// the commit fails before it's made (`node_written`). The checkout is
/// never left changed, the copy is kept, and the save runs again once the
/// fault is gone.
#[test]
fn a_graph_checkout_save_that_fails_after_its_rename_puts_the_node_back() {
    for step in ["node_renamed", "node_written"] {
        let f = fixture();
        let (lane, id, path) = lane_and_newer_task(&f);
        let (out, edit) = run_from(&lane, &f.graph, &["node", "edit", &id], &[]);
        assert!(out.status.success(), "{edit}");
        let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
        let body = fs::read_to_string(&copy).expect("copy");
        fs::write(&copy, format!("{body}\nKept progress.\n")).expect("edit");
        let before = git(&f.graph, &["rev-parse", "HEAD"]);
        let node = fs::read(f.graph.join(&path)).expect("node");
        let (out, failed) = run_from(
            &lane,
            &f.graph,
            &["node", "save", &id],
            &[("MDKG_FAIL_AFTER", step)],
        );
        assert!(!out.status.success(), "{step}: {failed}");
        assert!(
            failed.to_string().contains("(injected)"),
            "{step}: {failed}"
        );
        assert_eq!(git(&f.graph, &["rev-parse", "HEAD"]), before, "{step}");
        assert_eq!(fs::read(f.graph.join(&path)).expect("node"), node, "{step}");
        tracked_clean(&f.graph);
        assert!(
            fs::read_to_string(&copy)
                .expect("kept")
                .contains("Kept progress.")
        );
        let (out, saved) = run_from(&lane, &f.graph, &["node", "save", &id], &[]);
        assert!(out.status.success(), "{step}: {saved}");
        assert!(
            git(&f.graph, &["show", &format!("HEAD:{path}")]).contains("Kept progress."),
            "{step}"
        );
        tracked_clean(&f.graph);
    }
}

/// `format --write` aimed at the graph checkout commits its fix on the
/// graph branch instead of leaving the node changed there, which would
/// freeze every graph writer (as a repair left it once, through another
/// writer).
#[test]
fn format_write_in_the_graph_checkout_commits_and_leaves_it_writable() {
    let f = fixture();
    let (lane, _id, path) = lane_and_newer_task(&f);
    misorder(&f, &path);
    let before = git(&f.graph, &["rev-parse", "HEAD"]);
    let (out, formatted) = run_from(&lane, &f.graph, &["format", "--write"], &[]);
    assert!(out.status.success(), "{formatted}");
    assert!(
        formatted["data"]["files"]
            .as_array()
            .expect("files")
            .iter()
            .any(|p| p == path.as_str()),
        "{formatted}"
    );
    assert_ne!(git(&f.graph, &["rev-parse", "HEAD"]), before, "committed");
    assert_eq!(
        git(
            &f.graph,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]
        ),
        path
    );
    assert_eq!(
        git(&f.graph, &["show", &format!("HEAD:{path}")]),
        git(&f.graph, &["show", &format!("{before}^:{path}")]),
        "the committed fix is the canonical form"
    );
    tracked_clean(&f.graph);
    let (out, status) = run(&f.graph, &["status"]);
    assert!(out.status.success(), "{status}");
    ok(&f.graph, &["new", "task", "the next graph write"]);
}

/// Puts the node at `path` in the graph checkout out of canonical form
/// (the title line moved above the id) and commits that on the graph
/// branch. Returns the misordered text.
fn misorder(f: &Fixture, path: &str) -> String {
    let node = f.graph.join(path);
    let text = fs::read_to_string(&node).expect("node");
    let title = text
        .lines()
        .find(|l| l.starts_with("title:"))
        .expect("title")
        .to_owned();
    let moved = text.replacen(&format!("{title}\n"), "", 1).replacen(
        "---\n",
        &format!("---\n{title}\n"),
        1,
    );
    assert_ne!(moved, text);
    fs::write(&node, &moved).expect("reorder");
    git(&f.graph, &["commit", "-qam", "out of canonical form"]);
    moved
}

/// With a lease authority, `format --write` in the graph checkout writes only
/// what the authority says the actor holds, as everywhere else. The checked
/// writer takes a local lease, which an authority's holder never shows, so
/// the authority is asked first.
#[test]
fn format_write_in_the_graph_checkout_asks_the_lease_authority_first() {
    let f = fixture();
    let (lane, _id, path) = lane_and_newer_task(&f);
    let moved = misorder(&f, &path);
    // A fake authority that logs what it's asked and says the actor
    // holds nothing, outside the repository as an authority must be.
    struct Outside(common::temp::Root);
    impl Drop for Outside {
        fn drop(&mut self) {
            self.0.cleanup();
        }
    }
    let outside = Outside(common::temp::dir("mdkg-graph-repair-authority").canonical());
    let xdg = outside.0.join("xdg");
    let folder = xdg.join("mdkg/lease-authority");
    fs::create_dir_all(&folder).expect("folder");
    for d in [xdg.join("mdkg"), folder.clone()] {
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let log = outside.0.join("authority.log");
    let script = xdg.join("authority.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$@\" >> {}\necho '{{\"schema\":\"mdkg.holds.v1\",\"ok\":true,\"data\":{{\"holds\":false}},\"diagnostics\":[]}}'\n",
            log.display()
        ),
    )
    .expect("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
    let common = fs::canonicalize(git(
        &f.graph,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ))
    .expect("common dir");
    let common = common.to_str().expect("UTF-8");
    let key = mdkg_format::Digest::of_bytes(common.as_bytes());
    let file = folder.join(format!("{}.json", key.hex()));
    fs::write(
        &file,
        serde_json::json!({"common_dir": common, "command": [script], "timeout_ms": 25_000})
            .to_string(),
    )
    .expect("authority");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("chmod");
    let before = git(&f.graph, &["rev-parse", "HEAD"]);
    let (out, formatted) = run_from(
        &lane,
        &f.graph,
        &["format", "--write"],
        &[("XDG_CONFIG_HOME", xdg.to_str().expect("UTF-8"))],
    );
    assert!(out.status.success(), "{formatted}");
    assert_eq!(
        formatted["diagnostics"][0]["code"], "coord.authority_remote",
        "{formatted}"
    );
    assert!(
        formatted["data"]["skipped"]
            .as_array()
            .expect("skipped")
            .iter()
            .any(|p| p == path.as_str()),
        "{formatted}"
    );
    assert!(
        fs::read_to_string(&log)
            .unwrap_or_else(|_| panic!("the authority wasn't asked: {formatted}"))
            .contains(&format!("holds {path} --as fixture-reader")),
        "{formatted}"
    );
    assert_eq!(
        git(&f.graph, &["rev-parse", "HEAD"]),
        before,
        "nothing committed"
    );
    assert_eq!(
        fs::read_to_string(f.graph.join(&path)).expect("node"),
        moved
    );
    tracked_clean(&f.graph);
}

/// The crash journal a graph checkout write leaves when it stops between
/// its rename and its commit.
fn journal(f: &Fixture) -> PathBuf {
    f.top.join(".git/mdkg/graph-write.journal")
}

/// Runs `args` from `cwd` against the graph checkout, stopping as a crash
/// would after `step` (`MDKG_CRASH_AFTER`), and checks the stop left the
/// checkout frozen on `path` alone, with a journal.
fn crash(f: &Fixture, cwd: &Path, args: &[&str], step: &str, path: &str) {
    let mut command = command(&f.graph, args, true);
    command.current_dir(cwd).env("MDKG_CRASH_AFTER", step);
    let out = bounded(&mut command);
    assert_eq!(out.status.code(), Some(86), "{args:?} {step}: {out:?}");
    assert!(journal(f).exists(), "{args:?}: no journal");
    assert_eq!(
        git(&f.graph, &["status", "--porcelain", "--untracked-files=no"]),
        format!("M {path}").trim_start(),
        "{args:?}: the crash left {path} changed"
    );
    // The next graph write, any writer: its freeze gate repairs.
    let (out, next) = run(&f.graph, &["new", "task", "the next graph write"]);
    assert!(out.status.success(), "the next write repairs: {next}");
}

/// After a repair: the checkout matches HEAD, `path` holds `bytes`, and the
/// journal is gone.
fn repaired(f: &Fixture, path: &str, bytes: &[u8]) {
    tracked_clean(&f.graph);
    assert_eq!(fs::read(f.graph.join(path)).expect("file"), bytes, "{path}");
    assert!(!journal(f).exists(), "the journal is cleared");
}

/// R1 for `node save`: a crash between the rename and the commit leaves a
/// journal, and the next graph write (any writer, here `new`) puts the
/// node back under the graph writer's lock and goes on; the save then runs
/// again.
#[test]
fn a_crashed_graph_checkout_save_is_put_back_by_the_next_graph_write() {
    let f = fixture();
    let (lane, id, path) = lane_and_newer_task(&f);
    let (out, edit) = run_from(&lane, &f.graph, &["node", "edit", &id], &[]);
    assert!(out.status.success(), "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nProgress from the lane.\n")).expect("edit");
    let node = fs::read(f.graph.join(&path)).expect("node");
    let before = git(&f.graph, &["rev-parse", "HEAD"]);
    crash(&f, &lane, &["node", "save", &id], "node_written", &path);
    // Put back, not committed: the node in HEAD is still the one before.
    assert_eq!(
        git(&f.graph, &["show", &format!("HEAD:{path}")]).into_bytes(),
        git(&f.graph, &["show", &format!("{before}:{path}")]).into_bytes()
    );
    repaired(&f, &path, &node);
    let (out, saved) = run_from(&lane, &f.graph, &["node", "save", &id], &[]);
    assert!(out.status.success(), "{saved}");
    assert!(git(&f.graph, &["show", &format!("HEAD:{path}")]).contains("Progress from the lane."));
    tracked_clean(&f.graph);
}

/// R1 for the `record_edits` writers (`done`, and `format --write`, which
/// `update`'s and `retype`'s edits share): a crash after the files are
/// written and before the commit is put back by the next graph write.
#[test]
fn crashed_record_edits_writers_are_put_back_by_the_next_graph_write() {
    let f = fixture();
    let (_lane, id, path) = lane_and_newer_task(&f);
    let node = fs::read(f.graph.join(&path)).expect("node");
    crash(&f, &f.graph, &["done", &id], "written", &path);
    repaired(&f, &path, &node);
    ok(&f.graph, &["done", &id]);
    tracked_clean(&f.graph);

    let moved = misorder(&f, &path);
    crash(&f, &f.graph, &["format", "--write"], "written", &path);
    repaired(&f, &path, moved.as_bytes());
    let (out, formatted) = run(&f.graph, &["format", "--write"]);
    assert!(out.status.success(), "{formatted}");
    tracked_clean(&f.graph);
}

/// R1 for `record_checkout_file` (`skills add --replace` in the graph
/// checkout): a crash between the write and the commit is put back.
#[test]
fn a_crashed_graph_checkout_file_write_is_put_back_by_the_next_graph_write() {
    let f = fixture();
    ok(&f.graph, &["skills", "add", "mdkg-workflow"]);
    let skill = git(&f.graph, &["ls-files", "--", "*mdkg-workflow/SKILL.md"]);
    assert!(!skill.is_empty(), "the skill is committed");
    tracked_clean(&f.graph);
    let file = f.graph.join(&skill);
    let changed = format!(
        "{}\nA local change.\n",
        fs::read_to_string(&file).expect("skill")
    );
    fs::write(&file, &changed).expect("change");
    git(&f.graph, &["commit", "-qam", "a local skill change"]);
    crash(
        &f,
        &f.graph,
        &["skills", "add", "mdkg-workflow", "--replace"],
        "file_written",
        &skill,
    );
    repaired(&f, &skill, changed.as_bytes());
    ok(&f.graph, &["skills", "add", "mdkg-workflow", "--replace"]);
    tracked_clean(&f.graph);
}

/// A crash after the commit's `git add` leaves the change staged too: the
/// repair puts the index back as well as the file.
#[test]
fn a_crashed_write_whose_change_is_staged_is_put_back_in_the_index_too() {
    let f = fixture();
    let (_lane, id, path) = lane_and_newer_task(&f);
    let node = fs::read(f.graph.join(&path)).expect("node");
    let mut command = command(&f.graph, &["done", &id], true);
    command.env("MDKG_CRASH_AFTER", "written");
    assert_eq!(bounded(&mut command).status.code(), Some(86));
    git(&f.graph, &["add", "--", &path]);
    assert_eq!(
        git(&f.graph, &["status", "--porcelain", "--untracked-files=no"]),
        format!("M  {path}")
    );
    ok(&f.graph, &["new", "task", "the next graph write"]);
    repaired(&f, &path, &node);
}

/// R2: a journal never touches a checkout with other changes. Another
/// tracked file changed, or the journaled file holding bytes neither from
/// before the write nor the writer's, keeps the freeze and its repair
/// guidance, journal and all; once the other change is gone, the next
/// write repairs.
#[test]
fn a_crash_journal_never_repairs_a_checkout_with_other_changes() {
    let f = fixture();
    let (_lane, id, path) = lane_and_newer_task(&f);
    let node = fs::read(f.graph.join(&path)).expect("node");
    let other = git(&f.graph, &["ls-files", "--", "*.md"])
        .lines()
        .find(|p| *p != path)
        .expect("another tracked file")
        .to_owned();
    let other_bytes = fs::read(f.graph.join(&other)).expect("other");
    let mut command = command(&f.graph, &["done", &id], true);
    command.env("MDKG_CRASH_AFTER", "written");
    assert_eq!(bounded(&mut command).status.code(), Some(86));
    let crashed = fs::read(f.graph.join(&path)).expect("crashed");

    // Another file changed too.
    fs::write(f.graph.join(&other), b"someone else's change\n").expect("other");
    let (out, refused) = run(&f.graph, &["new", "task", "refused"]);
    assert!(!out.status.success(), "{refused}");
    assert!(
        refused.to_string().contains("graph worktree needs repair"),
        "{refused}"
    );
    assert!(journal(&f).exists());
    assert_eq!(fs::read(f.graph.join(&path)).expect("node"), crashed);
    assert_eq!(
        fs::read(f.graph.join(&other)).expect("other"),
        b"someone else's change\n"
    );
    fs::write(f.graph.join(&other), &other_bytes).expect("undo other");

    // The journaled file holds neither its old bytes nor the writer's.
    fs::write(f.graph.join(&path), b"edited by hand\n").expect("hand edit");
    let (out, refused) = run(&f.graph, &["new", "task", "refused"]);
    assert!(!out.status.success(), "{refused}");
    assert!(journal(&f).exists());
    assert_eq!(
        fs::read(f.graph.join(&path)).expect("node"),
        b"edited by hand\n"
    );

    // Someone else's content staged for the journaled path, with the
    // crashed writer's bytes back in the folder: the index has another
    // change, so nothing is put back and the staged content stays.
    fs::write(f.graph.join(&path), b"staged by someone else\n").expect("stage");
    git(&f.graph, &["add", "--", &path]);
    fs::write(f.graph.join(&path), &crashed).expect("crashed bytes");
    let (out, refused) = run(&f.graph, &["new", "task", "refused"]);
    assert!(!out.status.success(), "{refused}");
    assert!(journal(&f).exists());
    assert_eq!(
        git(&f.graph, &["show", &format!(":{path}")]),
        "staged by someone else"
    );
    git(&f.graph, &["restore", "--staged", "--", &path]);

    // The crashed writer's bytes alone again: the next write repairs.
    ok(&f.graph, &["new", "task", "the next graph write"]);
    repaired(&f, &path, &node);
}

/// A crashed `done --checkpoint` leaves the task changed and the
/// checkpoint it created. The repair removes the checkpoint first, as the
/// writer's undo would; when it can't, the repair fails with the index
/// untouched and the journal kept, and the next write after the cause is
/// gone repairs it all.
#[test]
fn a_crashed_checkpoint_that_cant_be_removed_keeps_the_journal() {
    let f = fixture();
    let (_lane, id, path) = lane_and_newer_task(&f);
    let node = fs::read(f.graph.join(&path)).expect("node");
    let mut command = command(&f.graph, &["done", &id, "--checkpoint"], true);
    command.env("MDKG_CRASH_AFTER", "written");
    let out = bounded(&mut command);
    assert_eq!(out.status.code(), Some(86), "{out:?}");
    let untracked = git(&f.graph, &["ls-files", "--others", "--exclude-standard"]);
    let checkpoint = untracked
        .lines()
        .find(|p| p.ends_with(".md") && *p != path)
        .unwrap_or_else(|| panic!("the checkpoint: {untracked}"))
        .to_owned();
    // Staged too, as a crash after the commit's `git add` leaves it.
    git(&f.graph, &["add", "--", &path, &checkpoint]);
    let folder = f.graph.join(&checkpoint);
    let folder = folder.parent().expect("folder").to_path_buf();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).expect("read-only");
    let (out, failed) = run(&f.graph, &["new", "task", "refused"]);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).expect("writable");
    assert!(!out.status.success(), "{failed}");
    assert!(
        failed.to_string().contains("crashed graph writer created"),
        "{failed}"
    );
    assert!(journal(&f).exists(), "the journal is kept");
    assert!(f.graph.join(&checkpoint).exists());
    let mut index: Vec<String> = git(&f.graph, &["status", "--porcelain", "--untracked-files=no"])
        .lines()
        .map(str::to_owned)
        .collect();
    index.sort();
    let mut expected = vec![format!("A  {checkpoint}"), format!("M  {path}")];
    expected.sort();
    assert_eq!(index, expected, "the index is untouched");
    ok(&f.graph, &["new", "task", "the next graph write"]);
    repaired(&f, &path, &node);
    assert!(
        !f.graph.join(&checkpoint).exists(),
        "the checkpoint is gone"
    );
}

/// R1 for `config set` in the graph checkout: a crash between the config's
/// write and its commit leaves the config changed, which also leaves the
/// checkout's config untrusted. The next graph write puts it back.
#[test]
fn a_crashed_config_set_is_put_back_by_the_next_graph_write() {
    let f = fixture();
    let config = ".mdkg/config.json";
    let before = fs::read(f.graph.join(config)).expect("config");
    let set = ["config", "set", "coordination.messages.ack_grace_days", "5"];
    crash(&f, &f.graph, &set, "config-written", config);
    repaired(&f, config, &before);
    ok(&f.graph, &set);
    tracked_clean(&f.graph);
    assert_ne!(fs::read(f.graph.join(config)).expect("config"), before);
}

/// A batch that crashes after writing, with its new and edited files then
/// staged as the commit's `git add` leaves them: each new file was
/// journaled with its bytes before it was linked, so the next graph write
/// removes it, puts the edited node back, and goes on.
#[test]
fn a_crashed_batch_s_new_and_edited_files_are_put_back_even_when_staged() {
    let f = fixture();
    let (_lane, id, path) = lane_and_newer_task(&f);
    let node = fs::read(f.graph.join(&path)).expect("node");
    let request = f.top.join(".git/batch-request.json");
    let body = serde_json::json!({
        "nodes": [{"key": "MADE", "type": "task", "title": "Batch made"}],
        "edits": [{"node": id, "append": "Batch edited."}]
    });
    fs::write(&request, body.to_string()).expect("request");
    let request = request.to_string_lossy().into_owned();
    let mut command = command(&f.graph, &["batch", "--data-file", &request], true);
    command.env("MDKG_CRASH_AFTER", "written");
    let out = bounded(&mut command);
    assert_eq!(out.status.code(), Some(86), "{out:?}");
    assert!(journal(&f).exists(), "no journal");
    let made = f.graph.join(".mdkg/work/task-batch-made.md");
    assert!(made.exists(), "the crash left the new file");
    git(&f.graph, &["add", "-A", "--", ".mdkg"]);
    ok(&f.graph, &["new", "task", "the next graph write"]);
    repaired(&f, &path, &node);
    assert!(!made.exists(), "the repair removed the batch's new file");
    let status = git(&f.graph, &["status", "--porcelain"]);
    assert!(!status.contains("task-batch-made"), "{status}");
    // The same batch then runs whole.
    let mut again = super_command(&f, &request);
    let out = bounded(&mut again);
    assert!(out.status.success(), "{out:?}");
    assert!(made.exists());
    tracked_clean(&f.graph);
}

fn super_command(f: &Fixture, request: &str) -> Command {
    command(&f.graph, &["batch", "--data-file", request], true)
}
