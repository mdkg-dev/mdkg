//! `msg relay-in` end to end: one message carried in from another graph,
//! stored once with its sender as `graph:<graph_id>/<actor>` and a record
//! of where it came from, refused inside this graph's own turns, and
//! ordinary mail once it's here.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

mod common;

/// Another graph's id.
const OTHER: &str = "01a1c000-0000-7000-8000-0000000000ab";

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

/// A committed format 0.7 graph in a fresh repository named `name` under
/// `scratch`, and its graph id.
fn graph(scratch: &Path, name: &str) -> (PathBuf, String) {
    let repo = scratch.join(name);
    fs::create_dir_all(&repo).expect("repo");
    sh(&repo, &["init", "-q", "-b", "main"]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = isolated(&mut cmd)
        .current_dir(&repo)
        .args(["init", "--json"])
        .output()
        .expect("init");
    let init: Value = serde_json::from_slice(&out.stdout).expect("init JSON");
    assert_eq!(init["ok"], true, "{init}");
    sh(&repo, &["add", "-A"]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    let id = init["data"]["graph_id"]
        .as_str()
        .expect("graph id")
        .to_owned();
    (repo, id)
}

fn repo() -> (Scratch, PathBuf, String) {
    let dir =
        Scratch(fs::canonicalize(common::temp::dir("mdkg-cli-msg-relay")).expect("canonical"));
    let (repo, id) = graph(&dir.0, "repo");
    (dir, repo, id)
}

/// Runs mdkg from `cwd` against `root` as `actor`, with `env` set: (exit
/// code, envelope).
fn run_in(
    cwd: &Path,
    root: &Path,
    actor: &str,
    env: &[(&str, &str)],
    args: &[&str],
) -> (i32, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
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
    (out.status.code().unwrap_or(-1), envelope)
}

fn run(root: &Path, actor: &str, args: &[&str]) -> (i32, Value) {
    run_in(root, root, actor, &[], args)
}

fn code_of(out: &Value) -> String {
    out["diagnostics"][0]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// A body file under the repository's parent folder.
fn body(repo: &Path, name: &str, text: &str) -> String {
    let path = repo.parent().expect("scratch").join(name);
    fs::write(&path, text).expect("body");
    path.to_string_lossy().into_owned()
}

/// `msg relay-in` arguments: from `orchestrator` in [`OTHER`] to `to`.
fn relay_args<'a>(source_id: &'a str, to: &'a str, kind: &'a str, file: &'a str) -> Vec<&'a str> {
    vec![
        "msg",
        "relay-in",
        "--source-graph",
        OTHER,
        "--source-id",
        source_id,
        "--from",
        "orchestrator",
        "--to",
        to,
        "--kind",
        kind,
        "--text-file",
        file,
    ]
}

/// R1 to R3: stored once, with the typed sender and the record of where
/// it came from, which every reader shows.
#[test]
fn a_relayed_message_is_stored_once_with_its_sender() {
    let (_dir, repo, _) = repo();
    let file = body(&repo, "q.txt", "Can you take the login fix?");
    let args = relay_args("m-1", "orchestrator", "question", &file);
    let (code, first) = run(&repo, "carrier", &args);
    assert_eq!(code, 0, "{first}");
    let m = &first["data"]["message"];
    let id = m["messageId"].as_str().expect("id").to_owned();
    assert!(id.starts_with("relay:"), "{m}");
    assert_eq!(m["sender"], format!("graph:{OTHER}/orchestrator"));
    assert_eq!(m["kind"], "question");
    assert_eq!(m["to"], json!(["orchestrator"]));
    assert!(m.get("via").is_none(), "{m}");
    let relayed = json!({
        "source_graph": OTHER,
        "source_message_id": "m-1",
        "kind": "question",
        "relayed_by": "carrier",
    });
    assert_eq!(m["relayed"], relayed, "{m}");
    assert_eq!(first["data"]["duplicate"], false);

    // Again, as a retry would: the first message, nothing new.
    let (code, again) = run(&repo, "carrier", &args);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["message"]["messageId"], id.as_str());
    assert_eq!(again["data"]["message"]["seq"], m["seq"]);
    assert_eq!(again["data"]["duplicate"], true);
    // Idempotent on the source message alone: another relayer, with
    // another body, gets the first message, and nothing changes.
    let other = body(&repo, "q2.txt", "Something else");
    let (code, out) = run(
        &repo,
        "second-carrier",
        &relay_args("m-1", "orchestrator", "question", &other),
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["duplicate"], true, "{out}");
    assert_eq!(out["data"]["message"]["messageId"], id.as_str());
    assert_eq!(out["data"]["message"]["relayed"], relayed, "{out}");

    // Every reader shows both: msg list, msg thread and msg watch.
    let (code, list) = run(&repo, "human:peer", &["msg", "list", "--state", "any"]);
    assert_eq!(code, 0, "{list}");
    let listed = &list["data"]["messages"];
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{list}");
    assert_eq!(listed[0]["sender"], m["sender"]);
    assert_eq!(listed[0]["relayed"], relayed);
    assert_eq!(listed[0]["parts"][0]["text"], "Can you take the login fix?");
    // Its sender is a sender filter like any other.
    let sender = format!("graph:{OTHER}/orchestrator");
    let (code, list) = run(
        &repo,
        "human:peer",
        &["msg", "list", "--state", "any", "--from", &sender],
    );
    assert_eq!(code, 0, "{list}");
    assert_eq!(list["data"]["messages"][0]["messageId"], id.as_str());
    let (code, inbox) = run(
        &repo,
        "orchestrator",
        &["msg", "inbox", "--no-mark", "--from", &sender],
    );
    assert_eq!(code, 0, "{inbox}");
    assert_eq!(inbox["data"]["messages"][0]["messageId"], id.as_str());
    for bad in [
        "graph:a/b/c".to_owned(),
        "orchestrator/x".to_owned(),
        format!("graph:{OTHER}/"),
    ] {
        let (code, out) = run(&repo, "orchestrator", &["msg", "inbox", "--from", &bad]);
        assert_ne!(code, 0, "{bad}: {out}");
        assert_eq!(code_of(&out), "msg.bad_id", "{bad}: {out}");
    }
    let (code, thread) = run(&repo, "orchestrator", &["msg", "thread", &id]);
    assert_eq!(code, 0, "{thread}");
    assert_eq!(thread["data"]["messages"][0]["sender"], m["sender"]);
    assert_eq!(thread["data"]["messages"][0]["relayed"], relayed);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let text = isolated(&mut cmd)
        .current_dir(&repo)
        .args(["--as", "orchestrator", "msg", "thread", &id])
        .output()
        .expect("thread");
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains(&format!("from graph:{OTHER}/orchestrator")),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "relayed from graph {OTHER} (message m-1, sent as question) by carrier"
        )),
        "{text}"
    );
    let event = watched(&repo, &id);
    assert_eq!(event["data"]["message"]["sender"], m["sender"], "{event}");
    let part = event["data"]["message"]["parts"]
        .as_array()
        .and_then(|p| {
            p.iter()
                .find(|p| p["mediaType"] == "application/vnd.mdkg.relayed+json")
        })
        .expect("the relayed part");
    assert_eq!(part["data"], relayed);
}

/// The `mdkg.message.sent` event for message `id`, from `msg watch`.
fn watched(repo: &Path, id: &str) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut child = isolated(&mut cmd)
        .current_dir(repo)
        .args([
            "--as",
            "orchestrator",
            "msg",
            "watch",
            "--from-start",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("watch");
    let stdout = child.stdout.take().expect("stdout");
    // A watch follows forever: one that never shows the message is
    // stopped, so the test fails instead of hanging.
    let pid = child.id().to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(30));
        let _ = Command::new("kill").arg(&pid).status();
    });
    let found = BufReader::new(stdout)
        .lines()
        .take(200)
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .find(|e| e["type"] == "mdkg.message.sent" && e["data"]["message"]["messageId"] == id);
    let _ = child.kill();
    let _ = child.wait();
    found.expect("the watch shows the message")
}

/// R3: a crash after the message is stored, before the caller hears: the
/// retry returns that message.
#[test]
fn a_retry_after_a_crash_returns_the_stored_message() {
    let (_dir, repo, _) = repo();
    let file = body(&repo, "q.txt", "Status?");
    let args = relay_args("m-9", "orchestrator", "question", &file);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let crashed = isolated(&mut cmd)
        .current_dir(&repo)
        .env("MDKG_CRASH_AFTER", "relayed")
        .args(["--as", "carrier"])
        .args(&args)
        .output()
        .expect("relay-in");
    assert_eq!(crashed.status.code(), Some(86));
    let (code, retry) = run(&repo, "carrier", &args);
    assert_eq!(code, 0, "{retry}");
    assert_eq!(retry["data"]["duplicate"], true, "{retry}");
    // A retry by another relayer, as when the first one died: the same.
    let (code, other) = run(&repo, "second-carrier", &args);
    assert_eq!(code, 0, "{other}");
    assert_eq!(other["data"]["duplicate"], true, "{other}");
    assert_eq!(
        other["data"]["message"]["messageId"],
        retry["data"]["message"]["messageId"]
    );
    assert_eq!(other["data"]["message"]["relayed"]["relayed_by"], "carrier");
    let (_, list) = run(&repo, "human:peer", &["msg", "list", "--state", "any"]);
    assert_eq!(list["data"]["messages"].as_array().map(Vec::len), Some(1));
}

/// R1's `--refs`: kept as given in the `relayed` part, never resolved
/// here, and shown with it; a value that isn't a reference is refused.
#[test]
fn refs_are_carried_as_given() {
    let (_dir, repo, _) = repo();
    let file = body(&repo, "q.txt", "See the plan.");
    let mut args = relay_args("m-5", "orchestrator", "note", &file);
    args.extend(["--refs", "task-7", "--refs", "plan:login/v2"]);
    let (code, out) = run(&repo, "carrier", &args);
    assert_eq!(code, 0, "{out}");
    let m = &out["data"]["message"];
    assert_eq!(
        m["relayed"]["refs"],
        json!(["task-7", "plan:login/v2"]),
        "{m}"
    );
    let id = m["messageId"].as_str().expect("id");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let text = isolated(&mut cmd)
        .current_dir(&repo)
        .args(["--as", "orchestrator", "msg", "thread", id])
        .output()
        .expect("thread");
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("; refs task-7, plan:login/v2"), "{text}");

    let mut bad = relay_args("m-6", "orchestrator", "note", &file);
    bad.extend(["--refs", "two words"]);
    let (code, out) = run(&repo, "carrier", &bad);
    assert_ne!(code, 0, "{out}");
    assert_eq!(code_of(&out), "usage.invalid_arguments", "{out}");
}

/// R4: each refusal has its code; the kernel's own kinds arrive as notes.
#[test]
fn relays_that_cant_be_true_are_refused() {
    let (_dir, repo, own) = repo();
    let file = body(&repo, "b.txt", "hello");
    let refused = |args: &[&str], code: &str| {
        let (exit, out) = run(&repo, "carrier", args);
        assert_ne!(exit, 0, "{args:?}: {out}");
        assert_eq!(code_of(&out), code, "{args:?}: {out}");
    };
    let with = |flag: &str, value: &str| {
        let mut args: Vec<String> = relay_args("m-1", "orchestrator", "question", &file)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let at = args.iter().position(|a| a == flag).expect("flag") + 1;
        args[at] = value.to_owned();
        args
    };
    for (flag, value, code) in [
        ("--source-graph", own.as_str(), "msg.bad_id"),
        ("--source-graph", "not-a-graph", "msg.bad_id"),
        ("--source-graph", &OTHER.to_uppercase(), "msg.bad_id"),
        ("--source-id", "a b", "msg.bad_id"),
        ("--kind", "decision", "msg.bad_kind"),
        ("--kind", "gossip", "msg.bad_kind"),
        ("--from", "human:peer", "msg.human_actor"),
        ("--from", "graph:x/y", "msg.bad_id"),
        ("--to", "graph:x", "msg.bad_id"),
        ("--to", "role:graph:x", "msg.bad_id"),
    ] {
        let args = with(flag, value);
        refused(&args.iter().map(String::as_str).collect::<Vec<_>>(), code);
    }
    let (_, list) = run(&repo, "human:peer", &["msg", "list", "--state", "any"]);
    assert_eq!(list["data"]["messages"], json!([]), "nothing stored");

    // A receipt or fault arrives as a note that records the kind.
    for (n, kind) in ["receipt", "fault"].into_iter().enumerate() {
        let source = format!("k-{n}");
        let (code, out) = run(
            &repo,
            "carrier",
            &relay_args(&source, "orchestrator", kind, &file),
        );
        assert_eq!(code, 0, "{out}");
        assert_eq!(out["data"]["message"]["kind"], "note");
        assert_eq!(out["data"]["message"]["relayed"]["kind"], kind);
    }
    // No local send can take a relayed message's id or conversation.
    for flag in ["--id", "--context"] {
        let (code, out) = run(
            &repo,
            "lane-a",
            &[
                "msg",
                "send",
                "--to",
                "lane-b",
                "--kind",
                "note",
                "--text",
                "hi",
                flag,
                "relay:0123",
            ],
        );
        assert_ne!(code, 0, "{flag}: {out}");
        assert_eq!(code_of(&out), "msg.bad_id", "{flag}: {out}");
    }
}

/// R1: refused inside a turn this graph's launcher started; allowed
/// outside any turn, and inside another graph's turn (the sending
/// orchestrator's), whatever the turn mark or the names say.
#[test]
fn a_turn_of_this_graph_cant_relay_and_another_graphs_can() {
    let (dir, repo, _) = repo();
    let (other, _) = graph(&dir.0, "other");
    let file = body(&repo, "b.txt", "hello");
    let unrelated = Reaped(Command::new("sleep").arg("120").spawn().expect("sleep"));
    let mut n = 0;
    let mut relay = |cwd: &Path, env: &[(&str, &str)]| {
        n += 1;
        let source = format!("t-{n}");
        run_in(
            cwd,
            &repo,
            "orchestrator",
            env,
            &relay_args(&source, "orchestrator", "question", &file),
        )
    };

    // This graph's turn launched this process: refused, from its checkout
    // or another graph's folder.
    let turn = live_turn(&repo, &repo, "lane-x", std::process::id());
    for cwd in [&repo, &other] {
        let (code, out) = relay(cwd, &[]);
        assert_eq!(
            (code, code_of(&out).as_str()),
            (1, "run.turn_active"),
            "{out}"
        );
    }
    drop(turn);
    // A turn here another process launched, even one whose actor shares
    // the relayer's name: allowed.
    let turn = live_turn(&repo, &repo, "orchestrator", unrelated.id());
    let (code, out) = relay(&repo, &[]);
    assert_eq!(code, 0, "{out}");
    drop(turn);
    // Inside another graph's turn, marked as a turn is: allowed.
    let turn = live_turn(&other, &other, "orchestrator", std::process::id());
    let (code, out) = relay(
        &other,
        &[("MDKG_RUN_TURN", "turn-1"), ("MDKG_ACTOR", "orchestrator")],
    );
    assert_eq!(code, 0, "{out}");
    drop(turn);
    // Outside any turn: allowed.
    let (code, out) = relay(&repo, &[]);
    assert_eq!(code, 0, "{out}");
}

/// A child process killed and reaped when dropped.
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

/// A live launcher turn record in `repo`'s common folder for `actor`,
/// working in `cwd`, launched by process `launcher` (as tests/msg_list.rs
/// writes one).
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
    let record = json!({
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

/// R5: ordinary mail once here: it wakes its recipient by the usual rule,
/// joins the local conversation it answers, and a reply to it is local
/// mail. A forward of it is local mail too, not relayed.
#[test]
fn a_relayed_message_is_ordinary_mail_here() {
    let (_dir, repo, _) = repo();
    // lane-a asked the other graph, through the carrier's mailbox.
    let (code, asked) = run(
        &repo,
        "lane-a",
        &[
            "msg",
            "send",
            "--to",
            "carrier",
            "--kind",
            "question",
            "--text",
            "Which branch has the fix?",
        ],
    );
    assert_eq!(code, 0, "{asked}");
    let question = asked["data"]["message"]["messageId"]
        .as_str()
        .expect("id")
        .to_owned();
    let file = body(&repo, "a.txt", "Which one do you need?");
    let mut args = relay_args("m-2", "lane-a", "question", &file);
    args.extend(["--reply-to", &question]);
    let (code, out) = run(&repo, "carrier", &args);
    assert_eq!(code, 0, "{out}");
    let relayed = out["data"]["message"]["messageId"]
        .as_str()
        .expect("id")
        .to_owned();
    assert_eq!(
        out["data"]["message"]["contextId"], asked["data"]["message"]["contextId"],
        "it joins the conversation it answers"
    );
    let (_, thread) = run(&repo, "lane-a", &["msg", "thread", &question]);
    let ids: Vec<_> = thread["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| m["messageId"].clone())
        .collect();
    assert_eq!(ids, [json!(question), json!(relayed)], "{thread}");

    // It wakes lane-a: unread mail its stop hook holds it for (naming
    // the sender as the hook names any it doesn't print).
    let stop = hook(&repo, "lane-a", &["stop", "--harness", "claude"]);
    let seq = out["data"]["message"]["seq"].as_u64().expect("seq");
    assert!(stop.contains(r#""decision":"block""#), "{stop}");
    assert!(stop.contains(&format!("#{seq} question from")), "{stop}");
    // Its reply is local mail, in the same conversation.
    let (code, reply) = run(
        &repo,
        "lane-a",
        &[
            "msg",
            "send",
            "--to",
            "carrier",
            "--kind",
            "resolution",
            "--reply-to",
            &relayed,
            "--text",
            "main",
        ],
    );
    assert_eq!(code, 0, "{reply}");
    assert_eq!(
        reply["data"]["message"]["contextId"],
        out["data"]["message"]["contextId"]
    );
    assert!(reply["data"]["message"].get("relayed").is_none());
    // A forward carries the part but isn't relayed: its sender is local.
    let (code, fwd) = run(
        &repo,
        "lane-a",
        &[
            "msg", "forward", &relayed, "--to", "lane-b", "--kind", "note",
        ],
    );
    assert_eq!(code, 0, "{fwd}");
    assert!(fwd["data"]["message"].get("relayed").is_none(), "{fwd}");

    // A reply into a conversation the recipient took no part in is
    // refused.
    let (code, other) = run(
        &repo,
        "lane-b",
        &[
            "msg", "send", "--to", "lane-c", "--kind", "note", "--text", "x",
        ],
    );
    assert_eq!(code, 0, "{other}");
    let unrelated = other["data"]["message"]["messageId"].as_str().expect("id");
    let mut args = relay_args("m-3", "lane-a", "note", &file);
    args.extend(["--reply-to", unrelated]);
    let (code, out) = run(&repo, "carrier", &args);
    assert_ne!(code, 0, "{out}");
    assert_eq!(code_of(&out), "msg.unknown_context", "{out}");
}

/// A Claude stop hook in `repo` for `actor`: its stdout.
fn hook(repo: &Path, actor: &str, args: &[&str]) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut child = isolated(&mut cmd)
        .current_dir(repo)
        .env("MDKG_ACTOR", actor)
        .arg("hook")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("hook");
    let input = json!({"session_id": "s1", "cwd": repo, "hook_event_name": "Stop"});
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.to_string().as_bytes())
        .expect("write");
    let out = child.wait_with_output().expect("wait");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// R7: the version names the command, so a host can tell whether its
/// build has it.
#[test]
fn the_version_names_relay_in() {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = isolated(&mut cmd)
        .args(["version", "--json"])
        .output()
        .expect("version");
    let v: Value = serde_json::from_slice(&out.stdout).expect("JSON");
    let caps = v["data"]["capabilities"].as_array().expect("capabilities");
    assert!(caps.contains(&json!("msg.relay_in")), "{v}");
}

/// A reply to relayed mail goes back to its sender's address in the other
/// graph: the supervisor's final-reply import and `msg send` both take
/// `graph:<graph_id>/<actor>`, which no one here receives; only a person,
/// outside an agent's turn, reads it to carry it out and acks it.
#[test]
fn a_reply_to_relayed_mail_waits_at_the_other_graphs_address() {
    let (_dir, repo, own) = repo();
    let file = body(&repo, "q.txt", "Can you take the login fix?");
    let (code, relayed) = run(
        &repo,
        "carrier",
        &relay_args("m-20", "orchestrator", "question", &file),
    );
    assert_eq!(code, 0, "{relayed}");
    let asked = relayed["data"]["message"]["messageId"]
        .as_str()
        .expect("id")
        .to_owned();
    let address = format!("graph:{OTHER}/orchestrator");

    // The supervisor's final reply, as it imports one: to the sender.
    let answer = body(&repo, "a.txt", "Yes, on it.");
    let (code, reply) = run(
        &repo,
        "launcher",
        &[
            "msg",
            "import",
            "--kind=resolution",
            "--from=orchestrator",
            &format!("--reply-to={asked}"),
            &format!("--to={address}"),
            &answer,
        ],
    );
    assert_eq!(code, 0, "{reply}");
    let m = &reply["data"]["message"];
    let replied = m["messageId"].as_str().expect("id").to_owned();
    assert_eq!(m["to"], json!([address.as_str()]), "{m}");
    assert_eq!(m["sender"], "orchestrator");
    // A plain send takes the address too.
    let (code, sent) = run(
        &repo,
        "orchestrator",
        &[
            "msg", "send", "--to", &address, "--kind", "note", "--text", "Done.",
        ],
    );
    assert_eq!(code, 0, "{sent}");
    let noted = sent["data"]["message"]["messageId"]
        .as_str()
        .expect("id")
        .to_owned();
    // Another graph's address counts as a known recipient, even one no
    // mail here has come from: no `msg.recipient_unknown` warning.
    let (code, fresh) = run(
        &repo,
        "orchestrator",
        &[
            "msg",
            "send",
            "--to",
            &format!("graph:{OTHER}/reviewer"),
            "--kind",
            "note",
            "--text",
            "Hello.",
        ],
    );
    assert_eq!(code, 0, "{fresh}");
    assert!(
        !fresh.to_string().contains("msg.recipient_unknown"),
        "{fresh}"
    );

    // Nothing that isn't exactly another graph's address is taken.
    for bad in [
        format!("graph:{own}/orchestrator"),
        format!("graph:{OTHER}"),
        format!("GRAPH:{OTHER}/orchestrator"),
        format!("graph:{}/orchestrator", OTHER.to_ascii_uppercase()),
        format!("graph:{OTHER}/graph:x"),
        "graph:not-a-graph/orchestrator".to_owned(),
    ] {
        let (code, out) = run(
            &repo,
            "orchestrator",
            &["msg", "send", "--to", &bad, "--kind", "note", "--text", "x"],
        );
        assert_ne!(code, 0, "{bad}: {out}");
        assert_eq!(code_of(&out), "msg.bad_id", "{bad}: {out}");
    }

    // No one here receives it.
    let (code, inbox) = run(&repo, "orchestrator", &["msg", "inbox", "--no-mark"]);
    assert_eq!(code, 0, "{inbox}");
    let ids: Vec<&str> = inbox["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|m| m["messageId"].as_str())
        .collect();
    assert!(!ids.contains(&replied.as_str()), "{inbox}");

    // An agent can't read or ack it; a person reads it, and acks it once
    // it's carried out.
    let (code, out) = run(
        &repo,
        "orchestrator",
        &["msg", "inbox", "--mailbox", &address],
    );
    assert_ne!(code, 0, "{out}");
    assert_eq!(code_of(&out), "api.actor_not_allowed", "{out}");
    let (code, out) = run(
        &repo,
        "orchestrator",
        &["msg", "ack", &replied, "--mailbox", &address],
    );
    assert_ne!(code, 0, "{out}");
    assert_eq!(code_of(&out), "api.actor_not_allowed", "{out}");
    let (code, waiting) = run(
        &repo,
        "human:peer",
        &["msg", "inbox", "--mailbox", &address],
    );
    assert_eq!(code, 0, "{waiting}");
    let ids: Vec<&str> = waiting["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|m| m["messageId"].as_str())
        .collect();
    assert_eq!(ids, [replied.as_str(), noted.as_str()], "{waiting}");
    let (code, listed) = run(
        &repo,
        "human:peer",
        &["msg", "list", "--state", "any", "--to", &address],
    );
    assert_eq!(code, 0, "{listed}");
    assert_eq!(listed["data"]["messages"].as_array().map(Vec::len), Some(2));
    let (code, acked) = run(
        &repo,
        "human:peer",
        &["msg", "ack", &replied, &noted, "--mailbox", &address],
    );
    assert_eq!(code, 0, "{acked}");
    let (code, after) = run(
        &repo,
        "human:peer",
        &["msg", "inbox", "--mailbox", &address],
    );
    assert_eq!(code, 0, "{after}");
    assert_eq!(after["data"]["messages"], json!([]), "{after}");
}
