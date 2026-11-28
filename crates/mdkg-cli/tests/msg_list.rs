//! `msg list` end to end (edd-01a1a1f1): a person reads mail across
//! mailboxes by kind, outside agent turns, and the store doesn't change.
//! Also the lead read an agent's turn takes from its own mailbox: a
//! no-mark sender-filtered read, then `--mark-shown` of exactly what it
//! delivers (dec-01a18ee0 items 14 and 26).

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

fn isolated(cmd: &mut Command) -> &mut Command {
    common::without_launcher_env(cmd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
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

/// A committed graph in a fresh repository.
fn repo() -> (Scratch, PathBuf) {
    let dir = Scratch(fs::canonicalize(common::temp::dir("mdkg-cli-msg-list")).expect("canonical"));
    let repo = dir.0.join("repo");
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    fs::create_dir_all(&repo).expect("repo");
    copy_tree(&conformance.join("base"), &repo);
    copy_tree(&conformance.join("cases/g01-valid-basic"), &repo);
    fs::remove_file(repo.join("commands")).ok();
    fs::remove_file(repo.join("README.md")).ok();
    sh(&repo, &["init", "-q", "-b", "main"]);
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    (dir, repo)
}

/// Runs mdkg as `actor`, with `env` set: (exit code, envelope).
fn run_env(root: &Path, actor: &str, env: &[(&str, &str)], args: &[&str]) -> (i32, Value) {
    run_in(root, root, actor, env, args)
}

/// [`run_env`] from the working folder `cwd`, with `--root root`.
fn run_in(
    cwd: &Path,
    root: &Path,
    actor: &str,
    env: &[(&str, &str)],
    args: &[&str],
) -> (i32, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    // From the fixture, as a person's shell would be: the turn check also
    // looks at the working folder's repository, and the test's own folder
    // may be one where an agent's turn is running.
    isolated(&mut cmd)
        .current_dir(cwd)
        .arg("--root")
        .arg(root)
        .args(["--as", actor])
        .args(args)
        .arg("--json");
    for (key, value) in env {
        cmd.env(key, value);
    }
    let out = cmd.output().expect("run mdkg");
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "not JSON: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    // `schemas/` is generated at integration: before then this branch
    // has no file for `msg list`, and its envelopes are checked once
    // there is (the schemas test makes sure there is).
    let schema = envelope["schema"].as_str().unwrap_or_default();
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas")
        .join(format!("{schema}.json"));
    if file.exists() {
        common::conforms_envelope(&envelope);
    }
    (out.status.code().unwrap_or(-1), envelope)
}

fn run(root: &Path, actor: &str, args: &[&str]) -> (i32, Value) {
    run_env(root, actor, &[], args)
}

fn ok(root: &Path, actor: &str, args: &[&str]) -> Value {
    let (code, out) = run(root, actor, args);
    assert_eq!(code, 0, "{args:?}: {out}");
    out
}

fn code_of(envelope: &Value) -> String {
    envelope["diagnostics"][0]["code"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn ids(envelope: &Value) -> Vec<String> {
    envelope["data"]["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["messageId"].as_str().map(String::from))
        .collect()
}

fn send(root: &Path, from: &str, to: &str, kind: &str, id: &str) -> Value {
    ok(
        root,
        from,
        &[
            "msg", "send", "--to", to, "--kind", kind, "--id", id, "--text", "body",
        ],
    )["data"]["message"]
        .clone()
}

/// The store's database and WAL: a read-only open may create an empty
/// WAL where none was, and nothing else may change.
fn store_files(repo: &Path) -> Vec<(String, Vec<u8>)> {
    let dir = repo.join(".git").join("mdkg");
    let mut files: Vec<(String, Vec<u8>)> = ["coord.sqlite", "coord.sqlite-wal"]
        .iter()
        .filter_map(|name| {
            let bytes = fs::read(dir.join(name)).ok()?;
            Some((name.to_string(), bytes))
        })
        .filter(|(name, bytes)| !(name.ends_with("-wal") && bytes.is_empty()))
        .collect();
    files.sort();
    files
}

#[test]
fn a_person_lists_mail_across_mailboxes_by_kind() {
    let (_dir, repo) = repo();
    send(&repo, "lane-a", "rev-1,rev-2", "question", "q1");
    send(&repo, "rev-1", "lane-a", "findings", "f1");
    send(&repo, "lane-b", "orchestrator", "note", "n1");
    let out = ok(
        &repo,
        "human:peer",
        &["msg", "list", "--kind", "question,findings"],
    );
    assert_eq!(out["schema"], "mdkg.msg.list.v1");
    assert_eq!(ids(&out), ["q1", "f1"]);
    assert_eq!(out["data"]["more"], false);
    assert!(out["data"]["event_cursor"].is_string());
    assert_eq!(out["data"]["messages"][0]["kind"], "question");
    assert!(out["data"]["messages"][0]["parts"].is_array());
    // Scope and sender.
    let out = ok(
        &repo,
        "human:peer",
        &["msg", "list", "--to", "rev-2", "--from", "lane-a"],
    );
    assert_eq!(ids(&out), ["q1"]);
    assert_eq!(out["data"]["mailboxes"], serde_json::json!(["rev-2"]));
    // Paging.
    let one = ok(&repo, "human:peer", &["msg", "list", "--limit", "2"]);
    assert_eq!(ids(&one), ["q1", "f1"]);
    assert_eq!(one["data"]["more"], true);
    let cursor = one["data"]["cursor"].to_string();
    let two = ok(
        &repo,
        "human:peer",
        &["msg", "list", "--limit", "2", "--after", &cursor],
    );
    assert_eq!(ids(&two), ["n1"]);
    // Bounds and arguments.
    let (code, out) = run(&repo, "human:peer", &["msg", "list", "--limit", "201"]);
    assert_eq!((code, code_of(&out).as_str()), (1, "usage.bad_limit"));
    let (code, out) = run(&repo, "human:peer", &["msg", "list", "--state", "open"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (1, "usage.invalid_arguments")
    );
    let (code, out) = run(&repo, "human:peer", &["msg", "list", "--channel", "nope"]);
    assert_eq!((code, code_of(&out).as_str()), (3, "channel.unknown"));
    // A kind no build sends is refused as `msg inbox` refuses it, alone or
    // beside a known one, rather than reading as no open mail; so is a
    // sender that isn't a name.
    for kinds in ["fualt", "fault,fualt"] {
        let (code, out) = run(&repo, "human:peer", &["msg", "list", "--kind", kinds]);
        assert_eq!(
            (code, code_of(&out).as_str()),
            (1, "msg.bad_kind"),
            "{kinds}: {out}"
        );
        assert!(out["data"].is_null(), "{out}");
    }
    let (code, out) = run(&repo, "human:peer", &["msg", "list", "--from", "lane a"]);
    assert_eq!((code, code_of(&out).as_str()), (1, "msg.bad_id"), "{out}");
}

#[test]
fn only_a_person_outside_an_agent_turn_lists() {
    let (_dir, repo) = repo();
    send(&repo, "lane-a", "orchestrator", "question", "q1");
    // A well-formed actor that isn't a person reads only as the holder of
    // `role:orchestrator` (the role reads design, R10), which neither is.
    // Names no command takes are refused first, with the codes every
    // command gives them: a role or a turn is never an actor, and a
    // human name must be a valid mailbox.
    for (actor, exit_code, code) in [
        ("lane-a", 5, "msg.not_holder"),
        ("orchestrator", 5, "msg.not_holder"),
        ("HUMAN:peer", 1, "msg.bad_id"),
        ("role:reviewer", 1, "msg.reserved_actor"),
    ] {
        let (exit, out) = run(&repo, actor, &["msg", "list"]);
        assert_eq!(
            (exit, code_of(&out).as_str()),
            (exit_code, code),
            "{actor}: {out}"
        );
        assert!(out["data"].is_null(), "{actor} read nothing: {out}");
    }
    // A person inside an agent's turn (the launcher's turn mark; the same
    // for Claude, Codex and OpenCode turns, since the check doesn't depend
    // on the harness) is refused by the live-turn guard, with its own code.
    let before = store_files(&repo);
    let (code, out) = run_env(
        &repo,
        "human:peer",
        &[("MDKG_RUN_TURN", "1")],
        &["msg", "list"],
    );
    assert_eq!((code, code_of(&out).as_str()), (1, "run.turn_active"));
    assert!(out["data"].is_null());
    assert_eq!(store_files(&repo), before);
    // A person under a live launcher turn with no mark (edd test plan
    // item 9): the rule a person's `msg send` uses, the turn's actor and
    // the launcher ancestry, never the checkout the turn works in.
    let refused = |cwd: &Path, why: &str| {
        let (code, out) = run_in(cwd, &repo, "human:peer", &[], &["msg", "list"]);
        assert_eq!(
            (code, code_of(&out).as_str()),
            (1, "run.turn_active"),
            "{why}: {out}"
        );
        assert!(out["data"].is_null(), "{why}: {out}");
        assert_eq!(store_files(&repo), before, "{why}");
    };
    let lists = |cwd: &Path, why: &str| {
        let (code, out) = run_in(cwd, &repo, "human:peer", &[], &["msg", "list"]);
        assert_eq!(code, 0, "{why}: {out}");
        assert_eq!(ids(&out), ["q1"], "{why}: {out}");
    };
    let unrelated = Reaped(Command::new("sleep").arg("120").spawn().expect("sleep"));
    // 1. A turn another process launched, working in the checkout the
    // list targets and runs in: an agent at work there doesn't hold up a
    // person's read.
    let turn = live_turn(&repo, &repo, "lane-x", unrelated.id());
    lists(
        &repo,
        "a turn in the same checkout that didn't launch this process",
    );
    drop(turn);
    // 2. Ancestry: a turn launched by this test process, so the mdkg it
    // runs is the turn's descendant, in another worktree and in this one.
    let wt = repo.parent().expect("scratch").join("wt");
    sh(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            wt.to_str().expect("utf-8"),
        ],
    );
    let turn = live_turn(&repo, &wt, "lane-x", std::process::id());
    refused(&repo, "a descendant of a turn in another worktree");
    drop(turn);
    let turn = live_turn(&repo, &repo, "lane-x", std::process::id());
    refused(&repo, "a descendant of a turn in this checkout");
    drop(turn);
    let turn = live_turn(&repo, &wt, "lane-x", unrelated.id());
    lists(&repo, "a turn elsewhere that didn't launch this process");
    drop(turn);
    // 3. The person's own live turn refuses, wherever it works.
    let turn = live_turn(&repo, &wt, "human:peer", unrelated.id());
    refused(&repo, "a live turn whose actor is the person");
    drop(turn);
    // 4. The working folder's repository is read too: run from another
    // repository, a descendant of a turn there is refused, and a turn
    // there that another process launched isn't.
    let other = repo.parent().expect("scratch").join("other");
    fs::create_dir_all(&other).expect("other");
    sh(&other, &["init", "-q", "-b", "main"]);
    let turn = live_turn(&other, &other, "lane-y", std::process::id());
    refused(
        &other,
        "run from a repository where this process launched a turn",
    );
    drop(turn);
    let turn = live_turn(&other, &other, "lane-y", unrelated.id());
    lists(&other, "run from a repository with another process's turn");
    drop(turn);
}

/// A child process killed and reaped when dropped, a failed assertion's
/// unwinding included, so it never outlives its test.
struct Reaped(std::process::Child);

impl Reaped {
    fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A launcher turn record in `repo`'s common folder for `actor`, working
/// in `cwd`, held live by its lock, whose launcher is the process
/// `launcher`, as the turn check reads it (the fixture `tests/serve.rs`
/// uses).
fn live_turn(repo: &Path, cwd: &Path, actor: &str, launcher: u32) -> fs::File {
    let out = Command::new("ps")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &launcher.to_string()])
        .output()
        .expect("ps");
    let started = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let dir = mdkg_session::hooks::dir(&repo.join(".git")).join("turns");
    fs::create_dir_all(&dir).expect("turns dir");
    let path = dir.join(format!("{actor}.json"));
    let record = serde_json::json!({
        "actor": actor,
        "harness": "claude",
        "cwd": cwd,
        "launcher_process": {"pid": launcher, "started": started},
    });
    fs::write(&path, record.to_string()).expect("record");
    let file = fs::OpenOptions::new().read(true).open(&path).expect("open");
    #[expect(clippy::disallowed_methods, reason = "simulates a live turn")]
    file.lock().expect("lock");
    file
}

/// The actor comes from `$MDKG_ACTOR` when there's no `--as`, as for
/// every command.
/// An agent lists the mail it sent, bodies and all, newest first, with no
/// role and inside its own turn; another agent's sent mail stays closed to
/// it.
#[test]
fn an_agent_lists_its_own_sent_mail_and_no_one_elses() {
    let (_dir, repo) = repo();
    send(&repo, "lane-a", "orchestrator", "handoff", "a1");
    send(&repo, "lane-a", "lane-b", "question", "a2");
    send(&repo, "lane-b", "lane-a", "note", "b1");
    send(&repo, "lane-a", "orchestrator", "handoff", "a3");
    ok(&repo, "orchestrator", &["msg", "inbox"]);
    ok(&repo, "orchestrator", &["msg", "ack", "a1"]);

    // `--from <itself>` and `--mine` read the same: its own sends, newest
    // first, acked ones too (the default state is `any`), with bodies.
    for args in [
        &["msg", "list", "--from", "lane-a"][..],
        &["msg", "list", "--mine"][..],
    ] {
        let out = ok(&repo, "lane-a", args);
        assert_eq!(ids(&out), ["a3", "a2", "a1"], "{args:?}: {out}");
        assert_eq!(message(&out, "a1")["parts"][0]["text"], "body", "{out}");
    }
    let out = ok(
        &repo,
        "lane-a",
        &["msg", "list", "--mine", "--state", "unacked"],
    );
    assert_eq!(ids(&out), ["a3", "a2"], "{out}");
    let out = ok(
        &repo,
        "lane-a",
        &["msg", "list", "--mine", "--to", "lane-b"],
    );
    assert_eq!(ids(&out), ["a2"], "{out}");

    // Pages go down from the newest: the cursor is the next `--before`.
    let one = ok(&repo, "lane-a", &["msg", "list", "--mine", "--limit", "2"]);
    assert_eq!(ids(&one), ["a3", "a2"], "{one}");
    assert_eq!(one["data"]["more"], true, "{one}");
    let cursor = one["data"]["cursor"].as_u64().expect("cursor").to_string();
    let two = ok(
        &repo,
        "lane-a",
        &["msg", "list", "--mine", "--limit", "2", "--before", &cursor],
    );
    assert_eq!(ids(&two), ["a1"], "{two}");
    assert_eq!(two["data"]["more"], false, "{two}");
    // The text names the same direction: `--before`, not `--after`.
    let text = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        let out = isolated(&mut cmd)
            .current_dir(&repo)
            .arg("--root")
            .arg(&repo)
            .args(["--as", "lane-a"])
            .args(args)
            .output()
            .expect("run mdkg");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("utf-8")
    };
    let page = text(&["msg", "list", "--mine", "--limit", "2"]);
    assert!(
        page.contains(&format!("cursor {cursor} (more: pass --before)")),
        "{page}"
    );
    let last = text(&["msg", "list", "--mine", "--limit", "2", "--before", &cursor]);
    assert!(!last.contains("more:"), "{last}");

    // Inside its own turn (the launcher's turn mark), as a lane looks up
    // its own handoff.
    let (code, out) = run_env(
        &repo,
        "lane-a",
        &[("MDKG_RUN_TURN", "1"), ("MDKG_ACTOR", "lane-a")],
        &["msg", "list", "--mine"],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(ids(&out), ["a3", "a2", "a1"], "{out}");

    // Another agent's sends, or its own with another's, are the role
    // holder's read, which lane-a isn't.
    for from in ["lane-b", "lane-a,lane-b"] {
        let (code, out) = run(&repo, "lane-a", &["msg", "list", "--from", from]);
        assert_eq!(
            (code, code_of(&out).as_str()),
            (5, "msg.not_holder"),
            "{from}: {out}"
        );
        assert!(out["data"].is_null(), "{from}: {out}");
    }
    // A turn whose actor is lane-a can't read lane-b's as lane-b.
    let (code, out) = run_env(
        &repo,
        "lane-b",
        &[("MDKG_ACTOR", "lane-a")],
        &["msg", "list", "--mine"],
    );
    assert_eq!(
        (code, code_of(&out).as_str()),
        (1, "api.actor_not_allowed"),
        "{out}"
    );
    assert!(out["data"].is_null(), "{out}");
    // `--before` pages only one's own sent mail; `--mine` isn't a
    // person's.
    let (code, out) = run(&repo, "human:peer", &["msg", "list", "--mine"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (1, "usage.invalid_arguments"),
        "{out}"
    );
    let (code, out) = run(&repo, "lane-a", &["msg", "list", "--before", "9"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (1, "usage.invalid_arguments"),
        "{out}"
    );
}

#[test]
fn a_person_named_by_mdkg_actor_lists() {
    let (_dir, repo) = repo();
    send(&repo, "lane-a", "orchestrator", "question", "q1");
    let run_as_env = |actor: &str| -> (i32, Value) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd)
            .current_dir(&repo)
            .env("MDKG_ACTOR", actor)
            .arg("--root")
            .arg(&repo)
            .args(["msg", "list", "--json"]);
        let out = cmd.output().expect("run mdkg");
        let envelope: Value = serde_json::from_slice(&out.stdout).expect("JSON");
        (out.status.code().unwrap_or(-1), envelope)
    };
    let (code, out) = run_as_env("human:peer");
    assert_eq!(code, 0, "{out}");
    assert_eq!(ids(&out), ["q1"]);
    let (code, out) = run_as_env("lane-a");
    assert_eq!((code, code_of(&out).as_str()), (5, "msg.not_holder"));
}

#[test]
fn a_list_leaves_the_store_bytes_unchanged() {
    let (_dir, repo) = repo();
    send(&repo, "lane-a", "orchestrator", "question", "q1");
    send(&repo, "lane-b", "orchestrator", "question", "q2");
    let before = store_files(&repo);
    assert!(!before.is_empty(), "the store exists");
    for args in [
        &["msg", "list"][..],
        &["msg", "list", "--state", "any", "--kind", "question"][..],
        &["msg", "list", "--to", "orchestrator"][..],
    ] {
        ok(&repo, "human:peer", args);
        assert_eq!(store_files(&repo), before, "{args:?}");
    }
    // Nothing was marked shown: the recipient can't ack what it never saw.
    let out = ok(
        &repo,
        "orchestrator",
        &["msg", "ack", "--through", "1000", "--kind", "question"],
    );
    assert_eq!(out["data"]["acked"], serde_json::json!([]));
    assert_eq!(out["data"]["skipped"][0]["reason"], "not_shown");
}

/// Item 14's lead read: the oldest mail from `reports_to`, wherever it is
/// in the mailbox, without marking what it passes; then exactly the
/// delivered messages are marked, so only they can be acked.
#[test]
fn a_lead_read_marks_only_what_it_delivers() {
    let (_dir, repo) = repo();
    for i in 1..=3 {
        send(&repo, "other", "lane", "question", &format!("o{i}"));
    }
    let lead = send(&repo, "lead", "lane", "question", "l1");
    send(&repo, "other", "lane", "question", "o4");
    let found = ok(
        &repo,
        "lane",
        &[
            "msg",
            "inbox",
            "--from",
            "lead",
            "--no-mark",
            "--limit",
            "1",
        ],
    );
    assert_eq!(ids(&found), ["l1"], "found behind older mail");
    let shown = format!(
        "{}/{}/{}",
        lead["seq"],
        lead["digest"].as_str().expect("digest"),
        lead["messageId"].as_str().expect("id")
    );
    let marked = ok(&repo, "lane", &["msg", "inbox", "--mark-shown", &shown]);
    assert!(ids(&marked).is_empty(), "a mark lists nothing");
    let out = ok(
        &repo,
        "lane",
        &["msg", "ack", "--through", "1000", "--kind", "question"],
    );
    let acked: Vec<&str> = out["data"]["acked"]
        .as_array()
        .expect("acked")
        .iter()
        .filter_map(|a| a["messageId"].as_str())
        .collect();
    assert_eq!(acked, ["l1"]);
    let skipped: Vec<&str> = out["data"]["skipped"]
        .as_array()
        .expect("skipped")
        .iter()
        .filter(|s| s["reason"] == "not_shown")
        .filter_map(|s| s["messageId"].as_str())
        .collect();
    assert_eq!(skipped, ["o1", "o2", "o3", "o4"]);
}

/// A person's client that shows mail it read itself (`msg list` marks
/// nothing) records what it showed with `msg inbox --mark-shown`, then
/// acks by id. Ack never skips the shown check (#20613's ruling): before
/// the mark, or with a mark that doesn't match the message, the ack is
/// refused and nothing is acked.
#[test]
fn a_person_marks_what_their_client_showed_then_acks_by_id() {
    let (_dir, repo) = repo();
    send(&repo, "lane-a", "human:peer", "question", "p1");
    let listed = ok(&repo, "human:peer", &["msg", "list", "--to", "human:peer"]);
    assert_eq!(ids(&listed), ["p1"]);
    let m = &listed["data"]["messages"][0];
    let seq = m["seq"].as_u64().expect("seq");
    let digest = m["digest"].as_str().expect("digest");
    // Read without a mark: the ack is refused.
    let (code, out) = run(&repo, "human:peer", &["msg", "ack", "p1"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (5, "msg.not_shown"),
        "{out}"
    );
    assert!(
        out["diagnostics"][0]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("--mark-shown")),
        "{out}"
    );
    // A mark naming another digest marks nothing.
    let wrong = format!("{seq}/sha256:{}/p1", "0".repeat(64));
    let marked = ok(
        &repo,
        "human:peer",
        &["msg", "inbox", "--mark-shown", &wrong],
    );
    assert!(ids(&marked).is_empty(), "{marked}");
    let (code, out) = run(&repo, "human:peer", &["msg", "ack", "p1"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (5, "msg.not_shown"),
        "{out}"
    );
    // The mark the listing gives: the ack goes through.
    let shown = format!("{seq}/{digest}/p1");
    ok(
        &repo,
        "human:peer",
        &["msg", "inbox", "--mark-shown", &shown],
    );
    let acked = ok(&repo, "human:peer", &["msg", "ack", "p1"]);
    assert_eq!(acked["data"]["acked"][0]["messageId"], "p1", "{acked}");
}

/// A graph whose committed config defines `agents`.
fn repo_with_agents(agents: Value) -> (Scratch, PathBuf) {
    let (dir, repo) = repo();
    let path = repo.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&path).expect("config")).expect("json");
    config["agents"] = agents;
    fs::write(&path, serde_json::to_vec_pretty(&config).expect("json")).expect("write");
    sh(&repo, &["commit", "-q", "-am", "agents"]);
    (dir, repo)
}

fn health_agents(out: &Value) -> Vec<String> {
    out["data"]["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["agent"].as_str().map(String::from))
        .collect()
}

#[test]
fn mail_health_counts_each_agents_unacked_mail_for_its_reports_to_and_coordinators() {
    let (_dir, repo) = repo_with_agents(serde_json::json!({
        "lane-a": {"harness": "claude", "role": "worker", "reports_to": "lead"},
        "lane-b": {"harness": "codex", "role": "worker", "reports_to": "lead"},
        "lane-c": {"harness": "opencode", "role": "worker"}
    }));
    for (from, to, kind, id) in [
        ("orchestrator", "lane-a", "question", "health-q1"),
        ("lead", "lane-a", "note", "health-n1"),
        ("lane-c", "lane-a", "question", "health-q2"),
        ("lane-a", "lane-b", "handoff", "health-h1"),
    ] {
        ok(
            &repo,
            from,
            &[
                "msg",
                "send",
                "--to",
                to,
                "--kind",
                kind,
                "--id",
                id,
                "--text",
                "SYNTHETIC_BODY",
            ],
        );
    }
    // The holder of role:orchestrator; its claim is the last write.
    ok(&repo, "boss", &["claim", "role:orchestrator"]);
    let before = store_files(&repo);

    // Its reports_to sees its two agents, by kind, with no message in it.
    let out = ok(&repo, "lead", &["msg", "health"]);
    assert_eq!(out["schema"], "mdkg.msg.health.v1");
    assert_eq!(out["data"]["reader"], "lead");
    assert_eq!(out["data"]["access"], "reports_to");
    assert_eq!(health_agents(&out), ["lane-a", "lane-b"]);
    let a = &out["data"]["agents"][0];
    assert_eq!(a["reports_to"], "lead");
    assert_eq!(a["unacked"], 3);
    assert!(a["oldest_age_ms"].is_u64(), "{a}");
    assert!(
        a["oldest_sent_at"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z')),
        "{a}"
    );
    let kinds: Vec<(&str, u64)> = a["kinds"]
        .as_array()
        .expect("kinds")
        .iter()
        .map(|k| (k["kind"].as_str().unwrap(), k["unacked"].as_u64().unwrap()))
        .collect();
    assert_eq!(kinds, [("note", 1), ("question", 2)]);
    assert_eq!(out["data"]["agents"][1]["unacked"], 1);
    let text = out.to_string();
    for hidden in ["SYNTHETIC_BODY", "health-q1", "health-h1", "boss", "parts"] {
        assert!(!text.contains(hidden), "{hidden} shown: {text}");
    }
    // Narrowed to one of its agents.
    let out = ok(&repo, "lead", &["msg", "health", "--agent", "lane-b"]);
    assert_eq!(health_agents(&out), ["lane-b"]);
    assert_eq!(out["data"]["agents"][0]["kinds"][0]["kind"], "handoff");

    // No reports_to means orchestrator's, even without the role's lease.
    let out = ok(&repo, "orchestrator", &["msg", "health"]);
    assert_eq!(out["data"]["access"], "reports_to");
    assert_eq!(health_agents(&out), ["lane-c"]);
    assert_eq!(out["data"]["agents"][0]["unacked"], 0);
    assert_eq!(out["data"]["agents"][0]["oldest_age_ms"], Value::Null);
    assert_eq!(out["data"]["agents"][0]["kinds"], serde_json::json!([]));

    // The holder of role:orchestrator, and a person, see every agent.
    let out = ok(&repo, "boss", &["msg", "health"]);
    assert_eq!(out["data"]["access"], "coordinator");
    assert_eq!(health_agents(&out), ["lane-a", "lane-b", "lane-c"]);
    let out = ok(&repo, "human:peer", &["msg", "health"]);
    assert_eq!(out["data"]["access"], "person");
    assert_eq!(health_agents(&out), ["lane-a", "lane-b", "lane-c"]);

    // Refused: an agent nobody reports to, an agent its reader doesn't
    // see, and a person inside an agent's turn.
    for (actor, args, code) in [
        ("lane-a", &["msg", "health"][..], "api.actor_not_allowed"),
        (
            "lead",
            &["msg", "health", "--agent", "lane-c"][..],
            "api.actor_not_allowed",
        ),
        (
            "lead",
            &["msg", "health", "--agent", "nobody"][..],
            "api.actor_not_allowed",
        ),
    ] {
        let (exit, out) = run(&repo, actor, args);
        assert_eq!((exit, code_of(&out).as_str()), (1, code), "{actor}: {out}");
        assert!(out["data"].is_null(), "{out}");
    }
    let (exit, out) = run_env(
        &repo,
        "human:peer",
        &[("MDKG_RUN_TURN", "1")],
        &["msg", "health"],
    );
    assert_eq!((exit, code_of(&out).as_str()), (1, "run.turn_active"));

    // Only the committed definitions count: an uncommitted edit that makes
    // lane-c report to `stranger` grants it nothing.
    let path = repo.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&path).expect("config")).expect("json");
    config["agents"]["lane-c"]["reports_to"] = "stranger".into();
    fs::write(&path, serde_json::to_vec_pretty(&config).expect("json")).expect("write");
    let (exit, out) = run(&repo, "stranger", &["msg", "health"]);
    assert_eq!(
        (exit, code_of(&out).as_str()),
        (1, "api.actor_not_allowed"),
        "{out}"
    );

    // Nothing was acked, marked shown or purged: the store is as it was,
    // and lane-a's mail is all still there.
    assert_eq!(store_files(&repo), before);
    let inbox = ok(&repo, "lane-a", &["msg", "inbox", "--no-mark"]);
    assert_eq!(ids(&inbox), ["health-q1", "health-n1", "health-q2"]);
}

#[test]
fn mail_health_reads_the_selected_graphs_agents_not_the_top_levels() {
    // Two graphs in one repository: the top-level one, and one in `sub/`
    // with its own agents. Both report to `lead`.
    let (_dir, repo) = repo_with_agents(serde_json::json!({
        "top-lane": {"harness": "claude", "role": "worker", "reports_to": "lead"}
    }));
    let sub = repo.join("sub");
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    fs::create_dir_all(&sub).expect("sub");
    copy_tree(&conformance.join("base"), &sub);
    copy_tree(&conformance.join("cases/g01-valid-basic"), &sub);
    fs::remove_file(sub.join("commands")).ok();
    fs::remove_file(sub.join("README.md")).ok();
    let path = sub.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&path).expect("config")).expect("json");
    config["agents"] = serde_json::json!({
        "sub-lane": {"harness": "codex", "role": "worker", "reports_to": "lead"},
        "sub-other": {"harness": "opencode", "role": "worker", "reports_to": "sub-lead"}
    });
    fs::write(&path, serde_json::to_vec_pretty(&config).expect("json")).expect("write");
    sh(&repo, &["add", "sub"]);
    sh(&repo, &["commit", "-q", "-m", "nested graph"]);
    send(&sub, "lead", "sub-lane", "question", "health-sub-q1");

    // From the nested graph, its own agents, with the mail sent there.
    let out = ok(&sub, "lead", &["msg", "health"]);
    assert_eq!(health_agents(&out), ["sub-lane"], "{out}");
    assert_eq!(out["data"]["agents"][0]["unacked"], 1, "{out}");
    let out = ok(&sub, "sub-lead", &["msg", "health"]);
    assert_eq!(health_agents(&out), ["sub-other"], "{out}");
    let out = ok(&sub, "human:peer", &["msg", "health"]);
    assert_eq!(health_agents(&out), ["sub-lane", "sub-other"], "{out}");
    let (exit, out) = run(&sub, "lead", &["msg", "health", "--agent", "top-lane"]);
    assert_eq!(
        (exit, code_of(&out).as_str()),
        (1, "api.actor_not_allowed"),
        "{out}"
    );
    // From the top-level graph, only its own.
    let out = ok(&repo, "lead", &["msg", "health"]);
    assert_eq!(health_agents(&out), ["top-lane"], "{out}");
    let (exit, out) = run(&repo, "sub-lead", &["msg", "health"]);
    assert_eq!(
        (exit, code_of(&out).as_str()),
        (1, "api.actor_not_allowed"),
        "{out}"
    );
}

#[test]
fn msg_stats_adds_unanswered_questions_to_each_agents_health() {
    let (_dir, repo) = repo_with_agents(serde_json::json!({
        "lane-a": {"harness": "claude", "role": "worker", "reports_to": "lead"},
        "lane-b": {"harness": "codex", "role": "worker", "reports_to": "lead"},
        "lane-c": {"harness": "opencode", "role": "worker", "reports_to": "lead"}
    }));
    for (to, kind, id) in [
        ("lane-a", "question", "stats-q1"),
        ("lane-a", "question", "stats-q2"),
        ("lane-a", "note", "stats-n1"),
        ("lane-b", "question", "stats-q3"),
    ] {
        ok(
            &repo,
            "lead",
            &[
                "msg",
                "send",
                "--to",
                to,
                "--kind",
                kind,
                "--id",
                id,
                "--text",
                "SYNTHETIC_BODY",
            ],
        );
    }
    // lane-a answers q1; lane-b acks q3 without answering it.
    ok(&repo, "lane-a", &["msg", "inbox"]);
    ok(
        &repo,
        "lane-a",
        &[
            "msg",
            "send",
            "--to",
            "lead",
            "--kind",
            "note",
            "--id",
            "stats-r1",
            "--reply-to",
            "stats-q1",
            "--text",
            "SYNTHETIC_BODY",
        ],
    );
    ok(&repo, "lane-b", &["msg", "inbox"]);
    ok(&repo, "lane-b", &["msg", "ack", "stats-q3"]);
    let before = store_files(&repo);

    let out = ok(&repo, "lead", &["msg", "stats"]);
    assert_eq!(out["schema"], "mdkg.msg.stats.v1");
    assert_eq!(out["data"]["access"], "reports_to");
    assert_eq!(health_agents(&out), ["lane-a", "lane-b", "lane-c"]);
    let unanswered = |i: usize| -> Vec<(String, u64, bool)> {
        out["data"]["agents"][i]["unanswered"]
            .as_array()
            .expect("unanswered")
            .iter()
            .map(|k| {
                (
                    k["kind"].as_str().unwrap().to_string(),
                    k["unanswered"].as_u64().unwrap(),
                    k["oldest_age_ms"].is_u64() && k["oldest_sent_at"].is_string(),
                )
            })
            .collect()
    };
    let row = |kind: &str, n: u64, aged: bool| (kind.to_string(), n, aged);
    // lane-a: q2 still open (q1 answered), with three unacked as health says.
    assert_eq!(
        unanswered(0),
        [row("decision", 0, false), row("question", 1, true)]
    );
    assert_eq!(out["data"]["agents"][0]["unacked"], 3);
    assert!(out["data"]["agents"][0]["kinds"].is_array());
    // lane-b: acked is not answered.
    assert_eq!(
        unanswered(1),
        [row("decision", 0, false), row("question", 1, true)]
    );
    assert_eq!(out["data"]["agents"][1]["unacked"], 0);
    // lane-c: nothing.
    assert_eq!(
        unanswered(2),
        [row("decision", 0, false), row("question", 0, false)]
    );
    assert_eq!(
        out["data"]["agents"][2]["unanswered"][1]["oldest_age_ms"],
        Value::Null
    );
    let text = out.to_string();
    for hidden in ["SYNTHETIC_BODY", "stats-q", "stats-r1"] {
        assert!(!text.contains(hidden), "{hidden} shown: {text}");
    }
    // The same readers as health: an agent nobody reports to is refused.
    let (exit, refused) = run(&repo, "lane-a", &["msg", "stats"]);
    assert_eq!(
        (exit, code_of(&refused).as_str()),
        (1, "api.actor_not_allowed"),
        "{refused}"
    );
    let person = ok(&repo, "human:peer", &["msg", "stats", "--agent", "lane-b"]);
    assert_eq!(health_agents(&person), ["lane-b"]);
    // Read-only.
    assert_eq!(store_files(&repo), before);

    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&repo)
        .args(["--as", "lead", "msg", "stats", "--agent", "lane-a"])
        .output()
        .expect("run mdkg");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("lane-a: 3 unacked, oldest "), "{text}");
    assert!(
        text.contains("  unanswered: decision 0, question 1 (oldest "),
        "{text}"
    );
}

#[test]
fn mail_health_text_names_counts_only() {
    let (_dir, repo) = repo_with_agents(serde_json::json!({
        "lane-a": {"harness": "claude", "role": "worker", "reports_to": "lead"}
    }));
    send(&repo, "lead", "lane-a", "question", "health-q1");
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&repo)
        .args(["--as", "lead", "msg", "health"])
        .output()
        .expect("run mdkg");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("lane-a: 1 unacked, oldest "), "{text}");
    assert!(text.contains("(question 1)"), "{text}");
    assert!(
        !text.contains("body") && !text.contains("health-q1"),
        "{text}"
    );
}

/// Mail held here for another graph's actor.
const ELSEWHERE: &str = "graph:01a1c000-0000-7000-8000-0000000000ab/lane";

fn message<'a>(envelope: &'a Value, id: &str) -> &'a Value {
    envelope["data"]["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["messageId"] == id)
        .unwrap_or_else(|| panic!("{id} listed: {envelope}"))
}

/// The role reads design (2026-11-12) R4-R7 and R10: the holder of
/// `role:orchestrator`, outside an agent's turn, lists every mailbox of
/// this graph read-only, as metadata, and one body at a time by id; mail
/// held for another graph stays out. Without the role, inside a turn or
/// after releasing it, refused.
#[test]
fn the_orchestrator_role_holder_lists_this_graphs_mail_as_metadata() {
    let (_dir, repo) = repo();
    send(&repo, "lane-a", "lane-b", "question", "q1");
    send(&repo, "lane-b", ELSEWHERE, "note", "away");
    ok(&repo, "lane-b", &["msg", "inbox"]);
    ok(
        &repo,
        "lane-b",
        &["msg", "ack", "q1", "--outcome", "shipped in the morning"],
    );
    send(&repo, "lane-a", "lane-c", "note", "n1");
    // Without the role.
    let (code, out) = run(&repo, "boss", &["msg", "list"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (5, "msg.not_holder"),
        "{out}"
    );
    assert!(out["data"].is_null());

    ok(&repo, "boss", &["claim", "role:orchestrator"]);
    let before = store_files(&repo);
    let out = ok(&repo, "boss", &["msg", "list", "--state", "any"]);
    assert_eq!(ids(&out), ["q1", "n1"], "another graph's mail stays out");
    let q1 = message(&out, "q1");
    assert_eq!(q1["sender"], "lane-a");
    assert_eq!(q1["kind"], "question");
    assert_eq!(q1["body"], "withheld");
    for absent in ["parts", "digest", "size", "text"] {
        assert!(q1.get(absent).is_none(), "{absent}: {q1}");
    }
    assert_eq!(q1["deliveries"][0]["state"], "acked");
    assert_eq!(q1["deliveries"][0]["ackedBy"], "lane-b");
    assert_eq!(q1["deliveries"][0]["outcome"], "present");
    // One message whole, by id.
    let whole = ok(
        &repo,
        "boss",
        &["msg", "list", "--state", "any", "--body", "q1"],
    );
    assert_eq!(ids(&whole), ["q1"]);
    let q1 = message(&whole, "q1");
    assert_eq!(q1["parts"][0]["text"], "body");
    assert_eq!(q1["body"], "present");
    assert_eq!(q1["deliveries"][0]["outcome"], "shipped in the morning");
    // Another graph's mail, by id or by scope.
    let away = ok(
        &repo,
        "boss",
        &["msg", "list", "--state", "any", "--body", "away"],
    );
    assert!(ids(&away).is_empty(), "{away}");
    let (code, out) = run(&repo, "boss", &["msg", "list", "--to", ELSEWHERE]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (5, "msg.not_holder"),
        "{out}"
    );
    // Read-only (R5): the store's bytes are unchanged, so nothing was
    // marked, acked or rung; lane-c still can't ack what it never saw.
    assert_eq!(store_files(&repo), before);
    let out = ok(&repo, "lane-c", &["msg", "ack", "--through", "1000"]);
    assert_eq!(out["data"]["acked"], serde_json::json!([]));
    assert_eq!(out["data"]["skipped"][0]["reason"], "not_shown");
    // A person's list is as before: every body, every graph's mail, and
    // --body isn't theirs.
    let person = ok(&repo, "human:peer", &["msg", "list", "--state", "any"]);
    assert_eq!(ids(&person), ["q1", "away", "n1"]);
    assert_eq!(message(&person, "q1")["parts"][0]["text"], "body");
    let (code, out) = run(&repo, "human:peer", &["msg", "list", "--body", "q1"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (1, "usage.invalid_arguments"),
        "{out}"
    );
    // Inside an agent's turn (its mark, as Claude, Codex and OpenCode
    // turns all carry it), refused before the store is read.
    let (code, out) = run_env(&repo, "boss", &[("MDKG_RUN_TURN", "1")], &["msg", "list"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (1, "run.turn_active"),
        "{out}"
    );
    // Once released, refused again.
    ok(&repo, "boss", &["release", "role:orchestrator"]);
    let (code, out) = run(&repo, "boss", &["msg", "list"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (5, "msg.not_holder"),
        "{out}"
    );
}

/// R6: the role is a lease in one graph's coordinator, so it reads only
/// that graph's mail: holding it in one repository opens no other.
#[test]
fn the_role_reads_only_the_graph_whose_role_it_holds() {
    let (_other_dir, other) = repo();
    let (_dir, repo) = repo();
    send(&other, "lane-a", "lane-b", "note", "o1");
    ok(&repo, "boss", &["claim", "role:orchestrator"]);
    ok(&repo, "boss", &["msg", "list"]);
    let (code, out) = run(&other, "boss", &["msg", "list"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (5, "msg.not_holder"),
        "{out}"
    );
}

/// The role reads design (2026-11-12) R1-R3: the holder of
/// `role:orchestrator` reads, waits on and acks mailbox `orchestrator` by
/// naming it, as itself; its own inbox and its sends are unchanged; no
/// other role opens a mailbox named like it.
#[test]
fn the_role_holder_reads_and_acks_the_orchestrator_mailbox_by_name() {
    let (_dir, repo) = repo();
    let q1 = send(&repo, "lane-a", "orchestrator", "question", "q1");
    // R2: without the role, no read and no ack.
    for args in [
        &["msg", "inbox", "--mailbox", "orchestrator"][..],
        &["msg", "ack", "q1", "--mailbox", "orchestrator"][..],
        &[
            "msg",
            "forward",
            "q1",
            "--to",
            "lane-a",
            "--mailbox",
            "orchestrator",
        ][..],
    ] {
        let (code, out) = run(&repo, "omni", args);
        assert_eq!(
            (code, code_of(&out).as_str()),
            (5, "msg.not_holder"),
            "{args:?}: {out}"
        );
    }
    ok(&repo, "omni", &["claim", "role:orchestrator"]);
    // Inside an agent's turn, refused.
    for args in [
        &["msg", "inbox", "--mailbox", "orchestrator"][..],
        &["msg", "ack", "q1", "--mailbox", "orchestrator"][..],
        &[
            "msg",
            "forward",
            "q1",
            "--to",
            "lane-a",
            "--mailbox",
            "orchestrator",
        ][..],
    ] {
        let (code, out) = run_env(&repo, "omni", &[("MDKG_RUN_TURN", "1")], args);
        assert_eq!(
            (code, code_of(&out).as_str()),
            (1, "run.turn_active"),
            "{args:?}: {out}"
        );
    }
    // Its own inbox doesn't take in the mailbox.
    assert!(ids(&ok(&repo, "omni", &["msg", "inbox"])).is_empty());
    // R1: read by name, then acked as itself.
    let read = ok(
        &repo,
        "omni",
        &["msg", "inbox", "--mailbox", "orchestrator"],
    );
    assert_eq!(ids(&read), ["q1"]);
    let acked = ok(
        &repo,
        "omni",
        &["msg", "ack", "q1", "--mailbox", "orchestrator"],
    );
    assert_eq!(
        acked["data"]["acked"][0]["mailbox"], "orchestrator",
        "{acked}"
    );
    let listed = ok(&repo, "human:peer", &["msg", "list", "--state", "any"]);
    let delivery = &message(&listed, "q1")["deliveries"][0];
    assert_eq!(delivery["mailbox"], "orchestrator");
    assert_eq!(delivery["ackedBy"], "omni");
    // A wait on it returns new mail.
    send(&repo, "lane-a", "orchestrator", "question", "q2");
    let after = q1["seq"].as_u64().expect("seq").to_string();
    let waited = ok(
        &repo,
        "omni",
        &[
            "msg",
            "wait",
            "--mailbox",
            "orchestrator",
            "--after",
            &after,
            "--timeout",
            "10",
        ],
    );
    assert_eq!(ids(&waited), ["q2"]);
    // A forward from it by role acks the source as the holder (review 1).
    let forwarded = ok(
        &repo,
        "omni",
        &[
            "msg",
            "forward",
            "q2",
            "--to",
            "lane-a",
            "--mailbox",
            "orchestrator",
        ],
    );
    assert_eq!(
        forwarded["data"]["acked"][0]["mailbox"], "orchestrator",
        "{forwarded}"
    );
    // R3: a send is from the holder's own actor.
    let sent = send(&repo, "omni", "lane-a", "note", "n1");
    assert_eq!(sent["sender"], "omni");
    // Only mailbox `orchestrator` opens by role.
    ok(&repo, "omni", &["claim", "role:lane-a"]);
    let (code, out) = run(&repo, "omni", &["msg", "inbox", "--mailbox", "lane-a"]);
    assert_eq!(
        (code, code_of(&out).as_str()),
        (5, "msg.not_holder"),
        "{out}"
    );
    // Once released, refused again.
    ok(&repo, "omni", &["release", "role:orchestrator"]);
    let (code, out) = run(
        &repo,
        "omni",
        &["msg", "inbox", "--mailbox", "orchestrator"],
    );
    assert_eq!(
        (code, code_of(&out).as_str()),
        (5, "msg.not_holder"),
        "{out}"
    );
}
