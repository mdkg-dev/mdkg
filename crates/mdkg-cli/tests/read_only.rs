//! Reads that write nothing (the 0.7.2 read audit): `--read-only`,
//! `status --no-observe` and purge-free `--no-mark` mail reads. Each test
//! proves no write by the store's event head and its bytes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

mod common;

const DAY: u64 = 24 * 60 * 60 * 1000;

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

/// A repository on main whose mail keeps bodies for a day
/// (`retention: ttl:1`), with worktrees `wt-a` and `wt-b`.
fn repo() -> (Scratch, PathBuf, PathBuf, PathBuf) {
    repo_with_graph_in("")
}

/// [`repo`] with the graph in the folder `sub` of the checkout (`""` for
/// its top): the paths returned for `wt-a` and `wt-b` are their graph
/// roots.
fn repo_with_graph_in(sub: &str) -> (Scratch, PathBuf, PathBuf, PathBuf) {
    repo_in(sub, false)
}

/// [`repo`] on a format 0.7 graph (a graph id, no 0.6 nodes): the event
/// stream needs one.
fn repo_07() -> (Scratch, PathBuf, PathBuf, PathBuf) {
    repo_in("", true)
}

fn repo_in(sub: &str, v07: bool) -> (Scratch, PathBuf, PathBuf, PathBuf) {
    let dir = Scratch(common::temp::short("mdkg-cli-read-only").canonical());
    let repo = dir.0.join("repo");
    let graph = if sub.is_empty() {
        repo.clone()
    } else {
        repo.join(sub)
    };
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    fs::create_dir_all(&graph).expect("graph");
    copy_tree(&conformance.join("base"), &graph);
    if !v07 {
        copy_tree(&conformance.join("cases/g01-valid-basic"), &graph);
    }
    fs::remove_file(graph.join("commands")).ok();
    fs::remove_file(graph.join("README.md")).ok();
    let config = graph.join(".mdkg/config.json");
    let mut value: Value =
        serde_json::from_slice(&fs::read(&config).expect("config")).expect("config JSON");
    value["coordination"]["messages"]["retention"] = "ttl:1".into();
    if v07 {
        value["schema_version"] = 3.into();
        value["format_version"] = "0.7".into();
        value["graph_id"] = "0192f3a4-0000-7000-8000-000000000c08".into();
    }
    fs::write(&config, serde_json::to_vec_pretty(&value).expect("JSON")).expect("config");
    common::test_git::init(&repo, "main");
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    let wa = dir.0.join("wt-a");
    let wb = dir.0.join("wt-b");
    for (branch, wt) in [("a", &wa), ("b", &wb)] {
        let path = wt.to_str().expect("utf-8");
        sh(
            &repo,
            &["worktree", "add", "-q", "-b", branch, path, "main"],
        );
    }
    if sub.is_empty() {
        (dir, repo, wa, wb)
    } else {
        (dir, repo, wa.join(sub), wb.join(sub))
    }
}

/// Runs mdkg as `actor` at `now` with `flags` before the command: (exit
/// code, envelope).
fn run(worktree: &Path, actor: &str, now: u64, args: &[&str]) -> (i32, Value) {
    run_from(worktree, worktree, actor, now, args)
}

/// [`run`] from the folder `cwd`, with `--root worktree`.
fn run_from(cwd: &Path, worktree: &Path, actor: &str, now: u64, args: &[&str]) -> (i32, Value) {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(cwd)
        .arg("--root")
        .arg(worktree)
        .args(["--as", actor])
        .args(args)
        .arg("--json")
        .env("MDKG_NOW_MS", now.to_string())
        .output()
        .expect("run mdkg");
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "not JSON: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    common::conforms_envelope(&envelope);
    (out.status.code().unwrap_or(-1), envelope)
}

fn ok(worktree: &Path, actor: &str, now: u64, args: &[&str]) -> Value {
    let (code, out) = run(worktree, actor, now, args);
    assert_eq!(code, 0, "{args:?}: {out}");
    out
}

fn codes(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(String::from))
        .collect()
}

/// Each listed message's id and body state (`present` or `purged`).
fn bodies(envelope: &Value) -> Vec<(String, String)> {
    envelope["data"]["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            (
                m["messageId"].as_str().unwrap_or_default().to_string(),
                m["body"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn store(repo: &Path) -> PathBuf {
    repo.join(".git/mdkg/coord.sqlite")
}

/// The store as a live one is ([`common::hold_store`]). A store no
/// connection holds is refused under `--read-only`
/// (`a_quiescent_store_reports_idle_and_nothing_is_created`).
fn live(repo: &Path) -> rusqlite::Connection {
    common::hold_store(&store(repo))
}

/// Whether the store's `-wal` and `-shm` are there.
fn side_files(repo: &Path) -> (bool, bool) {
    let path = store(repo);
    let side = |end: &str| {
        let mut p = path.as_os_str().to_owned();
        p.push(end);
        PathBuf::from(p).exists()
    };
    (side("-wal"), side("-shm"))
}

/// What a read must leave alone: the event head, the store's bytes, its
/// WAL's content, which side files are there (checked before this probe
/// reads), and how many bodies it holds.
#[derive(Debug, PartialEq, Eq)]
struct Untouched {
    head: String,
    bytes: Vec<u8>,
    wal: Vec<u8>,
    sides: (bool, bool),
    bodies: i64,
}

fn untouched(repo: &Path) -> Untouched {
    let path = store(repo);
    let sides = side_files(repo);
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let bodies = mdkg_coord_sqlite::Store::open_raw_read_only(&path)
        .expect("read-only open")
        .expect("a store")
        .query_row("SELECT COUNT(*) FROM msg_bodies", [], |r| r.get(0))
        .expect("bodies");
    Untouched {
        // A store on an older schema has no head this build reads: its
        // bytes still prove it unchanged.
        head: mdkg_coord_sqlite::events::head(&path).unwrap_or_else(|e| format!("{e:?}")),
        bytes: fs::read(&path).expect("store bytes"),
        wal: fs::read(wal).unwrap_or_default(),
        sides,
        bodies,
    }
}

fn same(before: &Untouched, after: &Untouched, what: &str) {
    assert_eq!(before.head, after.head, "{what}: event head moved");
    assert_eq!(before.bodies, after.bodies, "{what}: a body was purged");
    assert!(before.bytes == after.bytes, "{what}: store bytes changed");
    assert!(before.wal == after.wal, "{what}: WAL changed");
    assert_eq!(
        before.sides, after.sides,
        "{what}: a side file came or went"
    );
}

/// `b` gets `old` at 0 and `new` just before a day later; at `DAY + 1` `old`'s body
/// is past its TTL but still in the store.
fn two_messages(wa: &Path, wb: &Path) {
    for (id, now) in [("old", 0), ("new", DAY - 1)] {
        ok(
            wa,
            "a",
            now,
            &[
                "msg", "send", "--to", "b", "--kind", "note", "--id", id, "--text", "for b",
            ],
        );
    }
    // Shown, so a marking read later has something it would mark.
    ok(wb, "b", 1, &["msg", "inbox"]);
}

#[cfg(unix)]
struct ReadOnlyFile {
    path: PathBuf,
    permissions: fs::Permissions,
}

#[cfg(unix)]
impl ReadOnlyFile {
    fn new(path: PathBuf) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let permissions = fs::metadata(&path).expect("store metadata").permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).expect("read-only store");
        Self { path, permissions }
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyFile {
    fn drop(&mut self) {
        fs::set_permissions(&self.path, self.permissions.clone()).expect("restore store mode");
    }
}

/// Losing write access must not hide readable mail. Purging and marking
/// stay off on the read handle; an explicit write must still fail.
#[cfg(unix)]
#[test]
fn unwritable_store_inbox_lists_mail_and_warns_without_marking_or_purging() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    ok(
        &wa,
        "a",
        DAY - 1,
        &[
            "msg",
            "send",
            "--to",
            "b",
            "--kind",
            "note",
            "--id",
            "unshown",
            "--text",
            "still unread",
        ],
    );
    let _live = live(&repo);
    let before = untouched(&repo);
    let read_only = ReadOnlyFile::new(store(&repo));
    let out = ok(&wb, "b", DAY + 1, &["msg", "inbox"]);
    assert_eq!(
        bodies(&out),
        vec![
            ("old".into(), "purged".into()),
            ("new".into(), "present".into()),
            ("unshown".into(), "present".into()),
        ],
        "{out}"
    );
    let warnings = out["diagnostics"].as_array().expect("diagnostics");
    assert!(
        warnings.iter().any(|d| {
            d["severity"] == "warning"
                && d["code"] == "store.read_only"
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("shown marks") && m.contains("purges"))
        }),
        "{out}"
    );
    same(&before, &untouched(&repo), "unwritable inbox");

    let message = &out["data"]["messages"][2];
    let shown = format!(
        "{}/{}/unshown",
        message["seq"],
        message["digest"].as_str().expect("digest")
    );
    for args in [
        vec!["msg", "inbox", "--mark-shown", shown.as_str()],
        vec!["msg", "ack", "unshown"],
        vec!["msg", "send", "--to", "a", "--text", "must not send"],
    ] {
        let (code, failed) = run(&wb, "b", DAY + 1, &args);
        assert_ne!(code, 0, "{args:?}: {failed}");
        assert_eq!(failed["ok"], false, "{failed}");
        assert!(failed["data"].is_null(), "{failed}");
        same(&before, &untouched(&repo), "refused explicit write");
    }
    let text = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("--root")
        .arg(&wb)
        .args(["--as", "b", "msg", "inbox"])
        .env("MDKG_NOW_MS", (DAY + 1).to_string())
        .output()
        .expect("text inbox");
    assert!(text.status.success(), "{text:?}");
    assert!(String::from_utf8_lossy(&text.stdout).contains("still unread"));
    let warning = String::from_utf8_lossy(&text.stderr);
    assert!(warning.contains("warning store.read_only"), "{warning}");
    assert!(
        warning.contains("shown marks") && warning.contains("purges"),
        "{warning}"
    );
    same(&before, &untouched(&repo), "text unwritable inbox");

    drop(read_only);
    let (code, refused) = run(&wb, "b", DAY + 1, &["msg", "ack", "unshown"]);
    assert_eq!(code, 5, "{refused}");
    assert!(
        codes(&refused).contains(&"msg.not_shown".into()),
        "{refused}"
    );
    let writable = ok(&wb, "b", DAY + 1, &["msg", "inbox"]);
    assert!(codes(&writable).is_empty(), "{writable}");
    assert_eq!(
        untouched(&repo).bodies,
        2,
        "writable read purged the due body"
    );
    ok(&wb, "b", DAY + 1, &["msg", "ack", "unshown"]);
}

#[cfg(unix)]
#[test]
fn unwritable_store_show_keeps_the_coordinator_overlay() {
    let (_dir, repo, _wa, wb) = repo();
    ok(&wb, "b", 0, &["claim", "task-1"]);
    ok(&wb, "b", 1, &["update", "task-1", "--status", "blocked"]);
    let _live = live(&repo);
    let before = untouched(&repo);
    let _read_only = ReadOnlyFile::new(store(&repo));
    let out = ok(&wb, "b", 2, &["show", "task-1"]);
    assert_eq!(out["data"]["node"]["status"], "blocked", "{out}");
    assert!(codes(&out).is_empty(), "{out}");
    same(&before, &untouched(&repo), "unwritable show");
}

/// The graph walks, which run in the kernel's library, keep the overlay
/// too: a store this process can't write is read through a read-only
/// handle, never skipped.
#[cfg(unix)]
#[test]
fn unwritable_store_graph_walks_keep_the_coordinator_overlay() {
    let (_dir, repo, _wa, wb) = repo();
    ok(&wb, "b", 0, &["claim", "task-1"]);
    ok(&wb, "b", 1, &["update", "task-1", "--status", "blocked"]);
    let _live = live(&repo);
    let before = untouched(&repo);
    let _read_only = ReadOnlyFile::new(store(&repo));
    for walk in ["refs", "backrefs"] {
        let out = ok(&wb, "b", 2, &["graph", walk, "task-1"]);
        assert_eq!(out["data"]["node"]["status"], "blocked", "{out}");
        assert!(codes(&out).is_empty(), "{out}");
    }
    same(&before, &untouched(&repo), "unwritable graph walks");
}

/// A read-only retry still uses the store's schema guard, never an
/// unvalidated/raw connection just because the writer could not open.
#[cfg(unix)]
#[test]
fn unwritable_store_inbox_still_refuses_an_incompatible_mail_schema() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let live = live(&repo);
    live.execute("UPDATE meta SET value='999' WHERE key='msg_schema'", [])
        .expect("future mail schema");
    let before = untouched(&repo);
    let _read_only = ReadOnlyFile::new(store(&repo));
    let (code, out) = run(&wb, "b", 2, &["msg", "inbox"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["ok"], false, "{out}");
    assert!(out["data"].is_null(), "{out}");
    assert!(
        out["diagnostics"].as_array().unwrap().iter().any(|d| {
            d["severity"] == "error" && d["message"].as_str().is_some_and(|m| m.contains("999"))
        }),
        "{out}"
    );
    same(&before, &untouched(&repo), "incompatible read-only store");
}

#[test]
fn read_only_mail_reads_and_status_leave_the_store_byte_identical() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let _live = live(&repo);
    let now = DAY + 1;
    let before = untouched(&repo);
    assert_eq!(before.bodies, 2);
    let expected = vec![
        ("old".to_string(), "purged".to_string()),
        ("new".to_string(), "present".to_string()),
    ];

    let inbox = ok(&wb, "b", now, &["--read-only", "msg", "inbox", "--all"]);
    assert_eq!(bodies(&inbox), expected, "{inbox}");
    same(&before, &untouched(&repo), "--read-only msg inbox");

    let wait = ok(
        &wb,
        "b",
        now,
        &["--read-only", "msg", "wait", "--timeout", "1"],
    );
    assert_eq!(bodies(&wait), expected, "{wait}");
    same(&before, &untouched(&repo), "--read-only msg wait");

    let thread = ok(&wb, "b", now, &["--read-only", "msg", "thread", "old"]);
    assert_eq!(bodies(&thread), vec![expected[0].clone()], "{thread}");
    same(&before, &untouched(&repo), "--read-only msg thread");

    let status = ok(&wb, "b", now, &["--read-only", "status"]);
    assert_eq!(status["schema"], "mdkg.status.v1");
    same(&before, &untouched(&repo), "--read-only status");

    // The set-based answered check reads the index alone and writes nothing.
    let answered = ok(
        &wb,
        "b",
        now,
        &[
            "--read-only",
            "msg",
            "answered",
            "--ask",
            "old,a,0",
            "--ask",
            "old,b,0",
            "--kind",
            "note",
        ],
    );
    let answers = &answered["data"]["answers"];
    assert_eq!(answers[0]["answered"], true, "{answered}");
    assert_eq!(answers[1]["answered"], false, "{answered}");
    same(&before, &untouched(&repo), "--read-only msg answered");

    // A plain marking read purges the due body: the reads above had work
    // they could have done, and didn't.
    let marked = ok(&wb, "b", now, &["msg", "inbox", "--all"]);
    assert_eq!(bodies(&marked), expected, "{marked}");
    let after = untouched(&repo);
    assert_eq!(after.bodies, 1);
    assert_ne!(after.head, before.head, "the purge is a record");
}

/// A store no process holds (each command above closed it) has no `-wal`
/// or `-shm`. Strict reads report `store.read_idle_wal` and create nothing.
/// A wait returns idle while a command requiring a snapshot refuses. Held, the same reads run (the test above).
#[test]
fn a_quiescent_store_reports_idle_and_nothing_is_created() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    assert_eq!(side_files(&repo), (false, false), "no process holds it");
    let bytes = fs::read(store(&repo)).expect("store bytes");
    for args in [
        &["--read-only", "status"][..],
        &["--read-only", "msg", "inbox"],
        &["--read-only", "msg", "thread", "old"],
        &["--read-only", "msg", "wait", "--timeout", "0"],
    ] {
        let (code, out) = run(&wb, "b", DAY + 1, args);
        assert_eq!(
            code,
            if args.contains(&"wait") { 0 } else { 1 },
            "{args:?}: {out}"
        );
        assert_eq!(codes(&out), vec!["store.read_idle_wal"], "{args:?}: {out}");
        let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
        assert!(hint.contains("without --read-only"), "{args:?}: {out}");
        assert!(hint.contains("holds the store open"), "{args:?}: {out}");
        assert!(!hint.contains("local disk"), "{args:?}: {out}");
        assert_eq!(
            side_files(&repo),
            (false, false),
            "{args:?}: a side file was made"
        );
        assert!(
            fs::read(store(&repo)).expect("store bytes") == bytes,
            "{args:?}: bytes changed"
        );
    }
}

#[test]
fn no_mark_reads_never_purge_or_record() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let now = DAY + 1;
    // A writing open may itself touch the file (journal mode, the open's
    // transaction), so this checks the head and the bodies, not bytes.
    let head = untouched(&repo);
    for args in [
        &["msg", "inbox", "--all", "--no-mark"][..],
        &["msg", "wait", "--timeout", "1", "--no-mark"],
        &["msg", "thread", "old", "--no-mark"],
    ] {
        let out = ok(&wb, "b", now, args);
        assert!(
            bodies(&out).contains(&("old".to_string(), "purged".to_string())) || args[1] == "wait",
            "{args:?}: {out}"
        );
        let after = untouched(&repo);
        assert_eq!(after.head, head.head, "{args:?}: event head moved");
        assert_eq!(after.bodies, 2, "{args:?}: a body was purged");
    }
}

#[test]
fn status_no_observe_records_nothing() {
    let (_dir, repo, wa, _wb) = repo();
    // A claim makes the store; status then records main as it is.
    ok(&wa, "a", 0, &["claim", ".mdkg/config.json"]);
    ok(&wa, "a", 0, &["status"]);
    let _live = live(&repo);
    // main moves on, so status has an observation it would record.
    let node = fs::read_dir(repo.join(".mdkg/work"))
        .expect("work folder")
        .map(|e| e.expect("entry").path())
        .find(|p| p.extension().is_some_and(|e| e == "md"))
        .expect("a node");
    let mut text = fs::read_to_string(&node).expect("node");
    text.push_str("\nMoved on main.\n");
    fs::write(&node, text).expect("write");
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "move main"]);
    let before = untouched(&repo);
    let out = ok(&wa, "a", 1, &["status", "--no-observe"]);
    assert_eq!(out["schema"], "mdkg.status.v1");
    assert!(
        !codes(&out).contains(&"coord.store_failed".to_string()),
        "{out}"
    );
    same(&before, &untouched(&repo), "status --no-observe");
    ok(&wa, "a", 1, &["--read-only", "status"]);
    same(&before, &untouched(&repo), "--read-only status");
    ok(&wa, "a", 2, &["status"]);
    assert_ne!(
        untouched(&repo).head,
        before.head,
        "a plain status records what it observed"
    );
}

#[test]
fn read_only_refuses_writes_before_writing() {
    let (_dir, repo, wa, wb) = repo();
    // No store yet: reads that need one refuse, status reads none, and
    // nothing is created.
    let (code, out) = run(&wb, "b", 0, &["--read-only", "msg", "inbox"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(codes(&out), vec!["store.read_only"], "{out}");
    ok(&wb, "b", 0, &["--read-only", "status"]);
    assert!(!store(&repo).exists(), "no store was created");

    two_messages(&wa, &wb);
    let _live = live(&repo);
    let before = untouched(&repo);
    for args in [
        &["--read-only", "claim", ".mdkg/config.json"][..],
        &[
            "--read-only",
            "msg",
            "send",
            "--to",
            "a",
            "--kind",
            "note",
            "--text",
            "hi",
        ],
        &["--read-only", "msg", "ack", "old"],
        &[
            "--read-only",
            "msg",
            "inbox",
            "--mark-shown",
            "1/sha256:x/old",
        ],
    ] {
        let (code, out) = run(&wb, "b", DAY + 1, args);
        assert_eq!(code, 1, "{args:?}: {out}");
        assert!(
            codes(&out).contains(&"store.read_only".to_string()),
            "{args:?}: {out}"
        );
        same(&before, &untouched(&repo), &format!("{args:?}"));
    }
}

/// One MCP `tools/call` of `tool` as `actor` at `now`, the server started
/// with `flags` before `mcp`: the envelope it replied with. The server is
/// then shut by closing its input and waited for, so whatever it does
/// after the reply (marking what it showed) is over.
fn mcp_call(
    worktree: &Path,
    actor: &str,
    now: u64,
    flags: &[&str],
    tool: &str,
    arguments: Value,
) -> Value {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let mut child = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("--root")
        .arg(worktree)
        .args(["--as", actor])
        .args(flags)
        .arg("mcp")
        .env("MDKG_NOW_MS", now.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start mcp");
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let mut stdin = child.stdin.take().expect("stdin");
    writeln!(stdin, "{request}").expect("write");
    stdin.flush().expect("flush");
    let mut line = String::new();
    BufReader::new(child.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("a reply");
    drop(stdin);
    child.wait().expect("mcp exits");
    let reply: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line}"));
    let text = reply["result"]["content"]
        .as_array()
        .and_then(|c| c.last())
        .and_then(|c| c["text"].as_str())
        .unwrap_or_else(|| panic!("no envelope: {reply}"));
    serde_json::from_str(text).expect("the envelope")
}

/// MCP's mail listings defer marking to after their reply, but stay normal
/// reads: a body past its retention is purged, on an empty page too.
/// Only `--no-mark` and `--read-only` read purely.
#[test]
fn mcp_mail_reads_still_purge_due_bodies() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let now = DAY + 1;
    // `a` has no mail: its empty page still purges `b`'s due body.
    let before = untouched(&repo);
    let empty = mcp_call(&wa, "a", now, &[], "inbox", serde_json::json!({}));
    assert_eq!(empty["ok"], true, "{empty}");
    assert!(bodies(&empty).is_empty(), "{empty}");
    let after = untouched(&repo);
    assert_eq!(after.bodies, 1, "the empty page purged the due body");
    assert_ne!(after.head, before.head, "the purge is a record");

    // And a listing that carries mail purges too.
    let (_dir, repo, wa, wb) = self::repo();
    two_messages(&wa, &wb);
    let listed = mcp_call(&wb, "b", now, &[], "inbox", serde_json::json!({}));
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(
        bodies(&listed),
        vec![
            ("old".to_string(), "purged".to_string()),
            ("new".to_string(), "present".to_string()),
        ],
        "{listed}"
    );
    assert_eq!(
        untouched(&repo).bodies,
        1,
        "the listing purged the due body"
    );
}

/// `--read-only` is an allowlist: every command but `status`,
/// `msg inbox`, `msg wait` and `msg thread` is refused with
/// `store.read_only` before it runs. Servers too, which would otherwise run
/// writing commands for their clients. Nothing in the store, the graph or
/// git changes.
#[test]
fn read_only_runs_only_the_allowlisted_reads() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let _live = live(&repo);
    let before = untouched(&repo);
    let git_state = |dir: &Path| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["status", "--porcelain", "--ignored"])
            .output()
            .expect("git status");
        let head = Command::new("git")
            .current_dir(dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("git rev-parse");
        (out.stdout, head.stdout)
    };
    let graph = git_state(&wb);
    // Commands that take --json: refused with a JSON envelope.
    for args in [
        &["--read-only", "next"][..],
        &["--read-only", "goal", "current"],
        &["--read-only", "goal", "activate", "task-1"],
        &["--read-only", "pack", "task-1"],
        &["--read-only", "index", "status"],
        &["--read-only", "renew"],
        &["--read-only", "msg", "watch"],
        &["--read-only", "msg", "ack", "old"],
        &["--read-only", "migrate", "--rollback"],
        // A linked host's read-only graph exports; the CLI doesn't, and
        // writes no bundle (the worktree check below sees none).
        &["--read-only", "export", "--work"],
    ] {
        let (code, out) = run(&wb, "b", DAY + 1, args);
        assert_eq!(code, 1, "{args:?}: {out}");
        assert_eq!(codes(&out), vec!["store.read_only"], "{args:?}: {out}");
        same(&before, &untouched(&repo), &format!("{args:?}"));
    }
    // Servers, refused before they read a request or bind a port.
    for args in [&["--read-only", "mcp"][..], &["--read-only", "serve"]] {
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(&wb)
            .args(["--as", "b"])
            .args(args)
            .output()
            .expect("run mdkg");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(1), "{args:?}: {text}");
        assert!(text.contains("store.read_only"), "{args:?}: {text}");
        same(&before, &untouched(&repo), &format!("{args:?}"));
    }
    assert!(git_state(&wb) == graph, "the worktree or HEAD changed");
    // The allowlisted reads still run.
    ok(&wb, "b", DAY + 1, &["--read-only", "status"]);
    ok(&wb, "b", DAY + 1, &["--read-only", "list"]);
    ok(&wb, "b", DAY + 1, &["--read-only", "show", "task-1"]);
    ok(&wb, "b", DAY + 1, &["--read-only", "search", "basic"]);
    ok(&wb, "b", DAY + 1, &["--read-only", "msg", "inbox"]);
    ok(&wb, "b", DAY + 1, &["--read-only", "msg", "thread", "new"]);
    ok(
        &wb,
        "b",
        DAY + 1,
        &["--read-only", "msg", "wait", "--timeout", "0"],
    );
    same(&before, &untouched(&repo), "the allowlisted reads");
}

/// Every file under `dir`, with its length and modification time.
fn files(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).expect("read dir").flatten() {
            let meta = e.path().symlink_metadata().expect("metadata");
            if meta.is_dir() {
                stack.push(e.path());
            } else {
                out.push((e.path(), meta.len(), meta.modified().expect("mtime")));
            }
        }
    }
    out.sort();
    out
}

/// Sets every folder under `dir` (and `dir`) to `dirs` and every file to
/// `files`.
fn chmod_tree(dir: &Path, dirs: u32, files: u32) {
    use std::os::unix::fs::PermissionsExt;
    for e in fs::read_dir(dir).expect("read dir").flatten() {
        let meta = e.path().symlink_metadata().expect("metadata");
        if meta.is_dir() {
            chmod_tree(&e.path(), dirs, files);
        } else if meta.is_file() {
            fs::set_permissions(e.path(), fs::Permissions::from_mode(files)).expect("chmod");
        }
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(dirs)).expect("chmod");
}

/// The graph reads `show`, `list`, `search` and `goal next` run under
/// `--read-only` on a checkout and a store made read-only: each succeeds and
/// nothing under the repository's git folder or the worktree is created or
/// changed. `search` reads the kept index as it stands, saying how far behind
/// the graph it is, and never syncs it; with no index kept, it builds one in
/// memory and keeps none. A write still refuses with `store.read_only`.
#[test]
fn read_only_graph_reads_write_nothing_on_a_read_only_checkout() {
    let (_dir, repo, wa, wb) = repo();
    fs::write(
        wb.join(".mdkg/work/goal-1-ship.md"),
        "---\nid: goal-1\ntype: goal\ntitle: Ship\nstatus: todo\npriority: 1\n\
         goal_state: active\ngoal_condition: Done\nscope_refs: [task-1, task-2]\n\
         created: 2026-10-18\nupdated: 2026-10-18\n---\nGoal.\n",
    )
    .expect("goal");
    sh(&wb, &["add", "."]);
    sh(&wb, &["commit", "-q", "-m", "goal"]);
    // A store (a lease on task-2), and wb's kept index, synced.
    ok(&wa, "a", 0, &["claim", "task-2"]);
    ok(&wb, "b", 0, &["search", "basic"]);
    let index = repo.join(".git/mdkg/index");
    assert_eq!(fs::read_dir(&index).expect("index folder").count(), 1);
    let _live = live(&repo);
    // wa keeps no index: its read-only search builds one in memory, and
    // keeps none.
    let git = files(&repo.join(".git"));
    let found = ok(&wa, "a", 1, &["--read-only", "search", "basic"]);
    assert_eq!(found["data"]["count"], 1, "{found}");
    assert!(codes(&found).is_empty(), "current, in memory: {found}");
    assert_eq!(files(&repo.join(".git")), git, "an index was kept");
    // A node changes after wb's index was synced.
    let node = wb.join(".mdkg/work/task-1-basic.md");
    let mut text = fs::read_to_string(&node).expect("node");
    text.push_str("\nZebra crossing.\n");
    fs::write(&node, text).expect("node");
    chmod_tree(&wb, 0o555, 0o444);
    chmod_tree(&repo.join(".git/mdkg"), 0o555, 0o444);
    let before = untouched(&repo);
    let (git, tree) = (files(&repo.join(".git")), files(&wb));
    let shown = ok(&wb, "b", 1, &["--read-only", "show", "task-1"]);
    assert_eq!(shown["data"]["node"]["id"], "task-1", "{shown}");
    let listed = ok(&wb, "b", 1, &["--read-only", "list"]);
    assert_eq!(listed["data"]["count"], 3, "{listed}");
    // The lease is read from the store: task-2 is a's.
    let next = ok(&wb, "b", 1, &["--read-only", "goal", "next", "goal-1"]);
    assert_eq!(next["data"]["node"]["id"], "task-1", "{next}");
    let found = ok(&wb, "b", 1, &["--read-only", "search", "basic"]);
    assert_eq!(found["data"]["count"], 1, "{found}");
    assert_eq!(codes(&found), vec!["store.read_only"], "{found}");
    let message = found["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("1 node behind the graph (0 added, 1 changed and 0 removed"),
        "{found}"
    );
    // The changed text isn't in the kept index, which wasn't synced.
    let stale = ok(&wb, "b", 1, &["--read-only", "search", "zebra"]);
    assert_eq!(stale["data"]["count"], 0, "{stale}");
    // A write still refuses, before writing.
    for args in [
        &["--read-only", "claim", "task-1"][..],
        &["--read-only", "goal", "activate", "goal-1"],
    ] {
        let (code, out) = run(&wb, "b", 1, args);
        assert_eq!(code, 1, "{args:?}: {out}");
        assert_eq!(codes(&out), vec!["store.read_only"], "{args:?}: {out}");
    }
    same(&before, &untouched(&repo), "the read-only graph reads");
    assert_eq!(files(&repo.join(".git")), git, "the git folder changed");
    assert_eq!(files(&wb), tree, "the worktree changed");
}

/// With no process holding the store (no `-wal` or `-shm`), a read-only
/// copy can't read it without writing: `show`, `list` and `search` skip
/// the coordinator, saying so in a `store.read_only` warning, and still
/// give the graph, its leases left out (absent, never empty); `goal next`
/// hands out work, so it refuses without the leases and holds. Nothing
/// on disk changes, no side file included.
#[test]
fn a_quiescent_read_only_copy_skips_the_coordinator_for_graph_reads() {
    let (_dir, repo, wa, wb) = repo();
    fs::write(
        wb.join(".mdkg/work/goal-1-ship.md"),
        "---\nid: goal-1\ntype: goal\ntitle: Ship\nstatus: todo\npriority: 1\n\
         goal_state: active\ngoal_condition: Done\nscope_refs: [task-1, task-2]\n\
         created: 2026-10-18\nupdated: 2026-10-18\n---\nGoal.\n",
    )
    .expect("goal");
    sh(&wb, &["add", "."]);
    sh(&wb, &["commit", "-q", "-m", "goal"]);
    ok(&wb, "b", 0, &["search", "basic"]);
    ok(&wa, "a", 0, &["claim", "task-2"]);
    assert_eq!(side_files(&repo), (false, false), "no process holds it");
    chmod_tree(&wb, 0o555, 0o444);
    chmod_tree(&repo.join(".git/mdkg"), 0o555, 0o444);
    let bytes = fs::read(store(&repo)).expect("store bytes");
    let (git, tree) = (files(&repo.join(".git")), files(&wb));
    let skipped = |out: &Value| {
        let d = &out["diagnostics"][0];
        assert_eq!(d["code"], "store.read_only", "{out}");
        assert_eq!(d["severity"], "warning", "{out}");
        let message = d["message"].as_str().unwrap_or_default();
        assert!(message.contains("coordinator was skipped"), "{out}");
        assert!(message.contains("-wal"), "the reason: {out}");
    };
    let shown = ok(&wb, "b", 1, &["--read-only", "show", "task-2"]);
    skipped(&shown);
    assert_eq!(shown["data"]["node"]["id"], "task-2", "{shown}");
    assert!(
        shown["data"]["node"].get("coordination").is_none(),
        "a's lease is absent, not empty: {shown}"
    );
    let listed = ok(&wb, "b", 1, &["--read-only", "list"]);
    skipped(&listed);
    assert_eq!(listed["data"]["count"], 3, "{listed}");
    let found = ok(&wb, "b", 1, &["--read-only", "search", "basic"]);
    skipped(&found);
    assert_eq!(found["data"]["count"], 1, "{found}");
    let (code, next) = run(&wb, "b", 1, &["--read-only", "goal", "next", "goal-1"]);
    assert_eq!(code, 1, "{next}");
    assert_eq!(codes(&next), vec!["store.read_idle_wal"], "{next}");
    assert!(next["data"].is_null(), "nothing offered: {next}");
    assert_eq!(side_files(&repo), (false, false), "a side file was made");
    assert!(
        fs::read(store(&repo)).expect("store bytes") == bytes,
        "the store changed"
    );
    assert_eq!(files(&repo.join(".git")), git, "the git folder changed");
    assert_eq!(files(&wb), tree, "the worktree changed");
}

/// `agents status` reads under `--read-only` on a live store: the store
/// and its WAL stay byte-identical, and nothing under the repository's
/// git folder or the worktree is created or changed, its side-writes
/// skipped.
#[test]
fn read_only_agents_status_writes_nothing_and_creates_nothing() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let _live = live(&repo);
    let before = untouched(&repo);
    let (git, tree) = (files(&repo.join(".git")), files(&wb));
    let status = ok(
        &wb,
        "b",
        DAY + 1,
        &["--read-only", "agents", "status", "--no-probe"],
    );
    assert_eq!(status["schema"], "mdkg.agents.status.v1", "{status}");
    same(&before, &untouched(&repo), "--read-only agents status");
    assert_eq!(files(&repo.join(".git")), git, "the git folder changed");
    assert_eq!(files(&wb), tree, "the worktree changed");
}

/// A store that needs an upgrade is refused under `--read-only` with
/// `store.read_only` (exit 1), as the flag documents, and left as it was.
#[test]
fn read_only_refuses_a_store_that_needs_an_upgrade() {
    let (_dir, repo, wa, wb) = repo();
    let (_other, _, elsewhere, _) = self::repo();
    two_messages(&wa, &wb);
    rusqlite::Connection::open(store(&repo))
        .expect("store")
        .execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
        .expect("an older schema");
    let _live = live(&repo);
    let before = untouched(&repo);
    for args in [
        &["--read-only", "status"][..],
        &["--read-only", "msg", "inbox"],
        &["--read-only", "msg", "thread", "old"],
    ] {
        // Run from another repository's folder: the hint names the
        // repository --root reads, not the folder it was run from.
        let (code, out) = run_from(&elsewhere, &wb, "b", DAY + 1, args);
        assert_eq!(code, 1, "{args:?}: {out}");
        assert_eq!(codes(&out), vec!["store.read_only"], "{args:?}: {out}");
        let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
        assert!(hint.contains("renew"), "{args:?}: {out}");
        assert!(hint.contains(&*wb.to_string_lossy()), "{args:?}: {out}");
        assert!(
            !hint.contains(&*elsewhere.to_string_lossy()),
            "{args:?}: {out}"
        );
        same(&before, &untouched(&repo), &format!("{args:?}"));
    }
    // A report skips the store it can't read without upgrading it, saying
    // why, and still shows the node.
    let shown = ok(&wb, "b", DAY + 1, &["--read-only", "show", "task-1"]);
    assert_eq!(codes(&shown), vec!["store.read_only"], "{shown}");
    assert_eq!(shown["diagnostics"][0]["severity"], "warning", "{shown}");
    assert!(
        shown["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("coordinator was skipped") && m.contains("upgrade")),
        "{shown}"
    );
    assert_eq!(shown["data"]["node"]["id"], "task-1", "{shown}");
    same(&before, &untouched(&repo), "--read-only show");
}

/// `msg wait` and `msg thread` with the MCP server's `--defer-mark` purge a
/// due body as a normal read does, but mark nothing: mail they listed can't
/// be acked until it is listed normally. MCP's `inbox_wait` purges the same
/// way.
#[test]
fn deferred_wait_and_thread_reads_purge_but_mark_nothing() {
    let (_dir, repo, wa, wb) = repo();
    for (id, now) in [("old", 0), ("new", DAY - 1)] {
        ok(
            &wa,
            "a",
            now,
            &[
                "msg", "send", "--to", "b", "--kind", "note", "--id", id, "--text", "for b",
            ],
        );
    }
    let now = DAY + 1;
    let not_acked = |what: &str| {
        let (_, refused) = run(&wb, "b", now, &["msg", "ack", "new"]);
        assert!(
            codes(&refused).contains(&"msg.not_shown".to_string()),
            "{what} marked `new` shown: {refused}"
        );
    };
    let thread = ok(&wb, "b", now, &["msg", "thread", "new", "--defer-mark"]);
    assert_eq!(
        bodies(&thread),
        vec![("new".to_string(), "present".to_string())],
        "{thread}"
    );
    assert_eq!(
        untouched(&repo).bodies,
        1,
        "the thread read purged the due body"
    );
    not_acked("msg thread --defer-mark");
    let waited = ok(
        &wb,
        "b",
        now,
        &["msg", "wait", "--timeout", "1", "--defer-mark"],
    );
    assert!(
        bodies(&waited).contains(&("new".to_string(), "present".to_string())),
        "{waited}"
    );
    not_acked("msg wait --defer-mark");
    // A normal listing marks it, and the ack goes through.
    ok(&wb, "b", now, &["msg", "inbox"]);
    let acked = ok(&wb, "b", now, &["msg", "ack", "new"]);
    assert_eq!(
        acked["data"]["acked"].as_array().map(Vec::len),
        Some(1),
        "{acked}"
    );

    // MCP's inbox_wait purges a due body too.
    let (_dir, repo, wa, wb) = self::repo();
    two_messages(&wa, &wb);
    let listed = mcp_call(
        &wb,
        "b",
        now,
        &[],
        "inbox_wait",
        serde_json::json!({ "timeout": 1 }),
    );
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(untouched(&repo).bodies, 1, "inbox_wait purged the due body");
}

#[test]
fn store_read_reports_recover_hot_journals_only_when_writable() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let path = store(&repo);
    for args in [&["status"][..], &["msg", "pending"]] {
        let (journal, database, rollback) = common::crash_store(&path);
        let mut strict = vec!["--read-only"];
        strict.extend_from_slice(args);
        let (code, out) = run(&wb, "worker", DAY + 1, &strict);
        assert_eq!(code, 1, "{out}");
        assert!(codes(&out).iter().any(|c| c == "store.read_only"), "{out}");
        if args == ["status"] {
            let (code, out) = run(&wb, "worker", DAY + 1, &["status", "--no-observe"]);
            assert_ne!(code, 0, "{out}");
        }
        assert!(fs::read(&path).expect("database") == database);
        assert!(fs::read(&journal).expect("journal") == rollback);
        ok(&wb, "worker", DAY + 1, args);
        assert!(!journal.exists(), "{args:?}");
    }
}

/// A store left with a hot rollback journal by a crash needs recovery,
/// which is a write: `--read-only` refuses with `store.read_only`, says to
/// run without it, and leaves the database and journal bytes alone.
#[test]
fn read_only_refuses_a_store_that_needs_crash_recovery() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let path = store(&repo);
    let (journal, database_bytes, journal_bytes) = common::crash_store(&path);
    for args in [
        &["--read-only", "msg", "inbox"][..],
        &["--read-only", "msg", "thread", "old"],
    ] {
        let (code, out) = run(&wb, "b", DAY + 1, args);
        assert_eq!(code, 1, "{args:?}: {out}");
        assert_eq!(codes(&out), vec!["store.read_only"], "{args:?}: {out}");
        let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
        assert!(hint.contains("without --read-only"), "{args:?}: {out}");
        assert!(hint.contains("msg inbox"), "{args:?}: {out}");
        assert!(hint.contains(&*wb.to_string_lossy()), "{args:?}: {out}");
        assert!(
            fs::read(&path).expect("database") == database_bytes,
            "{args:?}"
        );
        assert!(
            fs::read(&journal).expect("journal") == journal_bytes,
            "{args:?}"
        );
    }
}

/// Leaves the store at `path` as a writer that spilled pages and then
/// "crashed" left it: the database and its hot journal as they were
/// mid-transaction. Returns the journal's path and both files' bytes.
/// Stats is a pure store read even when an installed build may upgrade
/// or recover it. The explicit read-only flag still refuses before running.
#[test]
fn lease_stats_refuses_an_older_store_without_upgrading_it() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    rusqlite::Connection::open(store(&repo))
        .expect("store")
        .execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
        .expect("an older schema");
    let _live = live(&repo);
    let before = untouched(&repo);
    let backups = || {
        let mut names: Vec<_> = fs::read_dir(store(&repo).parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let files = backups();
    for read_only in [true, false] {
        let mut args = vec!["--allow-store-upgrade"];
        if read_only {
            args.push("--read-only");
        }
        args.extend(["lease", "stats"]);
        let (code, out) = run(&wb, "b", DAY + 1, &args);
        assert_eq!(code, if read_only { 1 } else { 4 }, "{args:?}: {out}");
        assert_eq!(
            codes(&out),
            [if read_only {
                "store.read_only"
            } else {
                "coord.store_failed"
            }],
            "{args:?}: {out}"
        );
        if !read_only {
            let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
            assert!(hint.contains("renew"), "{out}");
            assert!(hint.contains(&*wb.to_string_lossy()), "{out}");
        }
        same(&before, &untouched(&repo), &format!("{args:?}"));
        assert_eq!(backups(), files, "no upgrade copies created");
    }
}

#[test]
fn lease_stats_refuses_a_hot_journal_without_recovering_it() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let path = store(&repo);
    let (journal, database_bytes, journal_bytes) = common::crash_store(&path);
    let files = files(path.parent().unwrap());
    for read_only in [true, false] {
        let mut args = vec!["--allow-store-upgrade"];
        if read_only {
            args.push("--read-only");
        }
        args.extend(["lease", "stats"]);
        let (code, out) = run(&wb, "b", DAY + 1, &args);
        assert_eq!(code, if read_only { 1 } else { 4 }, "{args:?}: {out}");
        assert_eq!(
            codes(&out),
            [if read_only {
                "store.read_only"
            } else {
                "coord.store_failed"
            }],
            "{args:?}: {out}"
        );
        if !read_only {
            let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
            assert!(hint.contains("msg inbox"), "{out}");
            assert!(hint.contains(&*wb.to_string_lossy()), "{out}");
        }
        assert!(fs::read(&path).unwrap() == database_bytes, "{args:?}");
        assert!(fs::read(&journal).unwrap() == journal_bytes, "{args:?}");
        assert_eq!(
            self::files(path.parent().unwrap()),
            files,
            "no recovery files"
        );
    }
}

/// A graph in a folder inside its checkout: a refusal names that folder
/// as the --root to write with, not the checkout's top, which has no
/// graph. Both the upgrade and the recovery hints.
#[test]
fn refusal_hints_name_a_nested_graph_root() {
    let (_dir, repo, wa, wb) = repo_with_graph_in("graph");
    let (_other, _, elsewhere, _) = self::repo();
    two_messages(&wa, &wb);
    let named = format!("--root {}", wb.display());
    let top = format!("--root {} ", wb.parent().expect("top").display());
    let check = |args: &[&str], writer: &str| {
        let (code, out) = run_from(&elsewhere, &wb, "b", DAY + 1, args);
        assert_eq!(code, 1, "{args:?}: {out}");
        assert_eq!(codes(&out), vec!["store.read_only"], "{args:?}: {out}");
        let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
        assert!(hint.contains(writer), "{args:?}: {out}");
        assert!(hint.contains(&named), "{args:?}: {out}");
        assert!(!hint.contains(&top), "{args:?}: {out}");
        // Only the hint says what to run.
        let message = out["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(!message.contains(writer), "{args:?}: {out}");
        assert!(!message.contains("--root"), "{args:?}: {out}");
    };
    let path = store(&repo);
    let (journal, database_bytes, journal_bytes) = common::crash_store(&path);
    for args in [
        &["--read-only", "msg", "inbox"][..],
        &["--read-only", "msg", "thread", "old"],
    ] {
        check(args, "without --read-only");
        assert!(fs::read(&path).expect("database") == database_bytes);
        assert!(fs::read(&journal).expect("journal") == journal_bytes);
    }
    // A writer recovers it, as the hint says; then it needs an upgrade.
    ok(&wb, "b", DAY + 1, &["msg", "inbox"]);
    rusqlite::Connection::open(&path)
        .expect("store")
        .execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
        .expect("an older schema");
    let _live = live(&repo);
    let before = untouched(&repo);
    for args in [
        &["--read-only", "status"][..],
        &["--read-only", "msg", "inbox"],
    ] {
        check(args, "renew");
        same(&before, &untouched(&repo), &format!("{args:?}"));
    }
    // Without --read-only the read is refused the same way, as a store
    // failure, and its hint names the nested root too.
    let (code, out) = run_from(&elsewhere, &wb, "b", DAY + 1, &["status"]);
    assert_eq!(code, 4, "{out}");
    assert_eq!(codes(&out), vec!["coord.store_failed"], "{out}");
    let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("renew"), "{out}");
    assert!(hint.contains(&named), "{out}");
    assert!(!hint.contains("--read-only"), "{out}");
    same(&before, &untouched(&repo), "status");
}

/// `holds --actor`: whether another actor holds a named scope, from the
/// store as it is. It observes nothing, expires nothing and takes no
/// lease, so the store's bytes, WAL and event head stay as they were.
#[test]
fn holds_for_another_actor_reads_the_store_without_writing() {
    let (_dir, repo, wa, wb) = repo();
    let (code, absent) = run(&wb, "b", 0, &["holds", "--actor", "a", "run:turn-1"]);
    assert_eq!(code, 0, "{absent}");
    assert_eq!(absent["data"]["holds"], false, "no store: {absent}");
    assert!(!store(&repo).exists(), "the query made a store");

    ok(&wa, "a", 0, &["claim", "run:turn-1"]);
    let _live = live(&repo);
    let before = untouched(&repo);
    let held = ok(&wb, "b", 1_000, &["holds", "--actor", "a", "run:turn-1"]);
    assert_eq!(held["data"]["holds"], true, "{held}");
    let lease = &held["data"]["lease"];
    assert_eq!(lease["owner"], "a", "{held}");
    assert_eq!(lease["scope"], "run:turn-1", "{held}");
    assert!(
        lease["deadline_ms"].as_u64().is_some_and(|d| d > 1_000),
        "{held}"
    );
    same(&before, &untouched(&repo), "holds --actor");

    let read_only = ok(
        &wb,
        "b",
        1_000,
        &["--read-only", "holds", "--actor", "a", "run:turn-1"],
    );
    assert_eq!(read_only["data"]["holds"], true, "{read_only}");
    same(&before, &untouched(&repo), "--read-only holds --actor");

    // Another actor, and a scope the lease doesn't name, hold nothing.
    let other = ok(&wa, "a", 1_000, &["holds", "--actor", "b", "run:turn-1"]);
    assert_eq!(other["data"]["holds"], false, "{other}");
    let narrower = ok(&wb, "b", 1_000, &["holds", "--actor", "a", "run:turn-2"]);
    assert_eq!(narrower["data"]["holds"], false, "{narrower}");

    // Past its deadline the lease holds nothing, and nothing records that
    // it ended.
    let late = ok(&wb, "b", DAY, &["holds", "--actor", "a", "run:turn-1"]);
    assert_eq!(late["data"]["holds"], false, "{late}");
    same(
        &before,
        &untouched(&repo),
        "holds --actor past the deadline",
    );

    // The global `--as` never reads as `--actor`: a plain `holds` of a path
    // still asks as the caller.
    let plain = ok(&wb, "b", 1_000, &["holds", ".mdkg/config.json"]);
    assert_eq!(plain["data"]["holds"], false, "{plain}");

    // A path is refused: it asks about a named scope.
    let (code, path) = run(
        &wb,
        "b",
        1_000,
        &["holds", "--actor", "a", ".mdkg/config.json"],
    );
    assert_ne!(code, 0, "{path}");
    assert!(
        codes(&path).iter().any(|c| c.starts_with("usage.")),
        "{path}"
    );
    same(&before, &untouched(&repo), "holds --actor of a path");
}

/// Plain read commands in a store-less repository never create
/// `.git/mdkg/coord.sqlite`, keeping older builds unblocked until an explicit
/// write creates the store. Plain `msg inbox` (without `--no-mark`) is a
/// writing command (it marks delivered mail shown and purges due bodies) and
/// still creates the store.
#[test]
fn plain_reads_leave_a_storeless_repository_without_a_store() {
    let dir = Scratch(common::temp::dir("mdkg-cli-read-only-storeless").canonical());
    let repo = dir.0.join("v07-storeless");
    fs::create_dir_all(&repo).expect("repo");
    common::test_git::init(&repo, "main");
    sh(&repo, &["commit", "-q", "--allow-empty", "-m", "initial"]);
    let init = ok(&repo, "b", 1_000, &["init", "--work", "shared"]);
    assert_eq!(init["ok"], true, "{init}");
    let v07_id = "task-0192f3a4-0000-7000-8000-00000000c113";
    fs::create_dir_all(repo.join(".mdkg/work")).expect("work dir");
    fs::write(
        repo.join(".mdkg/work/task-v07-body-req.md"),
        format!(
            "---\nid: {v07_id}\ntype: task\ntitle: Body req task\nstatus: backlog\npriority: 2\n\
             created: 2026-10-18\nupdated: 2026-10-18\n---\n\
             # Overview\n\nCheck body requirements without a store.\n\n\
             # Requirements\n\n- R1: The read path shall list body requirements without a store.\n"
        ),
    )
    .expect("v07 task");
    sh(&repo, &["add", ".mdkg"]);
    sh(&repo, &["commit", "-q", "-m", "Start graph"]);
    let db = store(&repo);
    assert!(!db.exists(), "fixture starts store-less");

    for args in [
        &["list"][..],
        &["show", v07_id],
        &["search", "body"],
        &["entry", "list"],
        &["entry", "list", v07_id],
        &["holds", "role:review", "--actor", "checker"],
        &["goal", "current"],
        &["validate"],
        &["next"],
        &["queue", "list"],
        &["queue", "summary"],
        &["session", "list"],
        &["msg", "inbox", "--no-mark"],
    ] {
        let out = ok(&repo, "b", 1_000, args);
        assert_eq!(out["ok"], true, "{args:?}: {out}");
        if args == ["entry", "list", v07_id] {
            let entries = out["data"]["entries"].as_array().expect("entries");
            assert!(
                entries
                    .iter()
                    .any(|e| e["id"] == "R1" && e["state"] == "unverified"),
                "expected unverified body requirement R1 without a store: {out}"
            );
        }
        assert!(
            !db.exists(),
            "{args:?} unexpectedly created {}",
            db.display()
        );
    }

    // Pagination cursor `--after` is preserved on the store-less `--no-mark` path.
    let paged = ok(
        &repo,
        "b",
        1_000,
        &["msg", "inbox", "--no-mark", "--after", "42"],
    );
    assert_eq!(paged["data"]["cursor"], 42, "{paged}");
    assert!(!db.exists(), "--no-mark --after created a store");

    // Requesting an unheld role mailbox with `--no-mark` still refuses and
    // creates no store.
    let (code, refused) = run(
        &repo,
        "b",
        1_000,
        &["msg", "inbox", "--no-mark", "--mailbox", "role:review"],
    );
    assert_ne!(code, 0, "{refused}");
    assert_eq!(codes(&refused), vec!["msg.not_holder"], "{refused}");
    assert!(!db.exists(), "refused --no-mark inbox created a store");

    // Plain `msg inbox` (without `--no-mark`) is a writing command and creates
    // the store as documented.
    let out = ok(&repo, "b", 1_000, &["msg", "inbox"]);
    assert_eq!(out["ok"], true, "{out}");
    assert!(db.exists(), "plain msg inbox creates the store");
}

/// Plain read commands against a 0.7.6 schema-8 coordinator store never
/// silently upgrade it to schema 10: each refuses via the non-upgrading read
/// path (`ReadUpgradeRequired` -> `coord.store_failed`, exit 4), leaves
/// `coord.sqlite` byte-identical, and creates zero `pre-*` backup copies.
#[test]
fn plain_reads_refuse_schema_8_store_without_upgrading() {
    let (_dir, repo, wa, wb) = repo();
    two_messages(&wa, &wb);
    let db = store(&repo);
    rusqlite::Connection::open(&db)
        .expect("store")
        .execute("UPDATE meta SET value = '8' WHERE key = 'schema'", [])
        .expect("schema 8");
    let before_bytes = fs::read(&db).expect("before bytes");
    let pre_copies = || {
        fs::read_dir(db.parent().expect("dir"))
            .expect("dir")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".pre-"))
            .collect::<Vec<_>>()
    };
    assert!(pre_copies().is_empty(), "no pre-upgrade copies yet");

    // `validate` never reads the coordinator store, so it succeeds on a
    // schema-8 store without modifying it or creating backups.
    for args in [&["validate"][..], &["--allow-store-upgrade", "validate"]] {
        let out = ok(&wb, "b", DAY + 1, args);
        assert_eq!(out["ok"], true, "{args:?}: {out}");
        assert_eq!(
            fs::read(&db).expect("after validate bytes"),
            before_bytes,
            "{args:?} modified schema-8 coord.sqlite bytes"
        );
        assert!(
            pre_copies().is_empty(),
            "{args:?} created pre-upgrade copy: {:?}",
            pre_copies()
        );
    }

    for args in [
        &["list"][..],
        &["show", "task-1"],
        &["search", "basic"],
        &["entry", "list"],
        &["holds", "role:review", "--actor", "checker"],
        &["goal", "current"],
        &["next"],
        &["queue", "list"],
        &["queue", "summary"],
        &["session", "list"],
        &["msg", "inbox", "--no-mark"],
    ] {
        let mut with_allow = vec!["--allow-store-upgrade"];
        with_allow.extend_from_slice(args);
        let (code, out) = run(&wb, "b", DAY + 1, &with_allow);
        assert_eq!(code, 4, "{args:?}: {out}");
        assert_eq!(codes(&out), vec!["coord.store_failed"], "{args:?}: {out}");
        let msg = out["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            msg.contains("8+msg5") && msg.contains("left it unchanged"),
            "{args:?}: {out}"
        );
        let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
        assert!(hint.contains("renew"), "{args:?}: {out}");
        assert_eq!(
            fs::read(&db).expect("after bytes"),
            before_bytes,
            "{args:?} modified schema-8 coord.sqlite bytes"
        );
        assert!(
            pre_copies().is_empty(),
            "{args:?} created pre-upgrade copy: {:?}",
            pre_copies()
        );
    }

    // Plain `msg inbox` (without `--no-mark`) is a writing command: under
    // `MDKG_REFUSE_STORE_UPGRADE=1` it refuses with `store.upgrade_refused`
    // and leaves `coord.sqlite` byte-identical.
    let held_out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .env(mdkg_coord_sqlite::REFUSE_UPGRADE_ENV, "1")
        .env("MDKG_NOW_MS", (DAY + 1).to_string())
        .arg("--root")
        .arg(&wb)
        .args(["--as", "b", "msg", "inbox", "--json"])
        .output()
        .expect("held msg inbox");
    assert_ne!(held_out.status.code(), Some(0));
    let held_json: Value = serde_json::from_slice(&held_out.stdout).expect("json");
    assert_eq!(
        codes(&held_json),
        vec!["store.upgrade_refused"],
        "{held_json}"
    );
    assert_eq!(
        fs::read(&db).expect("held bytes"),
        before_bytes,
        "held plain msg inbox modified schema-8 coord.sqlite bytes"
    );
    assert!(
        pre_copies().is_empty(),
        "held plain msg inbox created backup"
    );

    // Without the hold, marking `msg inbox` upgrades the schema-8 store and
    // reports `coord.store_upgraded` with the backup path.
    let upgraded = ok(&wb, "b", DAY + 1, &["msg", "inbox"]);
    assert!(
        upgraded["diagnostics"].as_array().unwrap().iter().any(|d| {
            d["code"] == "coord.store_upgraded"
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("pre-8+msg5-to-10+msg5.sqlite"))
        }),
        "missing upgrade notice on unheld marking msg inbox: {upgraded}"
    );
    assert!(
        db.with_file_name("coord.sqlite.pre-8+msg5-to-10+msg5.sqlite")
            .exists(),
        "expected pre-upgrade backup copy"
    );

    // Even if a later check fails (unheld role mailbox), the upgrade notice
    // and backup path are still emitted.
    let (_dir2, repo2, wa2, wb2) = self::repo();
    two_messages(&wa2, &wb2);
    let db2 = store(&repo2);
    rusqlite::Connection::open(&db2)
        .expect("store2")
        .execute("UPDATE meta SET value = '8' WHERE key = 'schema'", [])
        .expect("schema 8");
    let (code, failed) = run(
        &wb2,
        "b",
        DAY + 1,
        &["msg", "inbox", "--mailbox", "role:review"],
    );
    assert_ne!(code, 0, "{failed}");
    let diag_codes = codes(&failed);
    assert!(
        diag_codes.contains(&"msg.not_holder".to_string()),
        "{failed}"
    );
    assert!(
        failed["diagnostics"].as_array().unwrap().iter().any(|d| {
            d["code"] == "coord.store_upgraded"
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("pre-8+msg5-to-10+msg5.sqlite"))
        }),
        "missing upgrade notice when a later check failed: {failed}"
    );
}

/// Damaged stores (malformed SQLite, invalid `meta.ttl`, and incomplete schema
/// missing `entries`) defer from snapshot preflight to handlers: graph-backed
/// reads still return graph data with a `coord.store_failed` warning, while
/// store-only reads fail cleanly with `coord.store_failed`.
#[test]
fn damaged_stores_report_warning_for_graph_reads_and_fail_for_store_reads() {
    for case in ["malformed_sqlite", "bad_meta_ttl", "missing_entries_table"] {
        let (_dir, repo, wa, wb) = repo();
        two_messages(&wa, &wb);
        let db = store(&repo);
        match case {
            "malformed_sqlite" => {
                for end in ["-wal", "-shm"] {
                    let mut p = db.as_os_str().to_owned();
                    p.push(end);
                    let _ = fs::remove_file(p);
                }
                fs::write(&db, b"not a database").expect("corrupt");
            }
            "bad_meta_ttl" => {
                rusqlite::Connection::open(&db)
                    .expect("store")
                    .execute("UPDATE meta SET value = 'nope' WHERE key = 'ttl'", [])
                    .expect("bad ttl");
            }
            "missing_entries_table" => {
                rusqlite::Connection::open(&db)
                    .expect("store")
                    .execute("DROP TABLE entries", [])
                    .expect("drop entries");
            }
            _ => unreachable!(),
        }

        for args in [
            &["show", "task-1"][..],
            &["list"],
            &["search", "basic"],
            &["goal", "current"],
        ] {
            let out = ok(&wb, "b", DAY + 1, args);
            assert_eq!(out["ok"], true, "{case} {args:?}: {out}");
            let d = &out["diagnostics"][0];
            assert_eq!(d["code"], "coord.store_failed", "{case} {args:?}: {out}");
            assert_eq!(d["severity"], "warning", "{case} {args:?}: {out}");
            assert!(
                d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("coordinator was skipped")),
                "{case} {args:?}: {out}"
            );
        }

        for args in [
            &["queue", "list"][..],
            &["session", "list"],
            &["entry", "list"],
            &["status"],
        ] {
            let (code, out) = run(&wb, "b", DAY + 1, args);
            assert_eq!(code, 4, "{case} {args:?}: {out}");
            assert_eq!(
                codes(&out),
                vec!["coord.store_failed"],
                "{case} {args:?}: {out}"
            );
        }
    }
}

/// An empty (0-byte) or 0-table `coord.sqlite` (both rollback mode and WAL
/// mode with a nonempty `-wal`) is refused consistently by store-backed plain
/// reads (`msg inbox --no-mark`, `queue list`, `queue summary`, `session list`,
/// `entry list`) with `coord.store_failed` (exit 4) instead of returning empty
/// `ok: true`, and graph-backed reads warn that the coordinator was skipped.
#[test]
fn empty_or_zero_table_store_is_refused_by_store_reads() {
    for case in ["zero_bytes", "zero_tables", "zero_tables_wal"] {
        let (_dir, repo, wa, wb) = repo();
        two_messages(&wa, &wb);
        let db = store(&repo);
        for end in ["-wal", "-shm"] {
            let mut p = db.as_os_str().to_owned();
            p.push(end);
            let _ = fs::remove_file(p);
        }
        let _live_wal = match case {
            "zero_bytes" => {
                fs::write(&db, b"").expect("empty file");
                None
            }
            "zero_tables" => {
                fs::remove_file(&db).expect("remove db");
                let conn = rusqlite::Connection::open(&db).expect("new empty sqlite");
                conn.execute_batch("CREATE TABLE tmp(x); DROP TABLE tmp;")
                    .expect("empty schema sqlite");
                drop(conn);
                None
            }
            "zero_tables_wal" => {
                fs::remove_file(&db).expect("remove db");
                let conn = rusqlite::Connection::open(&db).expect("wal empty sqlite");
                conn.pragma_update(None, "journal_mode", "WAL")
                    .expect("wal mode");
                conn.execute_batch("CREATE TABLE tmp(x); DROP TABLE tmp;")
                    .expect("empty wal schema sqlite");
                let mut wal = db.as_os_str().to_owned();
                wal.push("-wal");
                assert!(
                    fs::metadata(wal).expect("wal metadata").len() > 0,
                    "expected nonempty -wal for zero_tables_wal"
                );
                Some(conn)
            }
            _ => unreachable!(),
        };
        let before_bytes = fs::read(&db).expect("before bytes");

        for args in [
            &["msg", "inbox", "--no-mark"][..],
            &["queue", "list"],
            &["queue", "summary"],
            &["session", "list"],
            &["entry", "list"],
        ] {
            let (code, out) = run(&wb, "b", DAY + 1, args);
            assert_eq!(code, 4, "{case} {args:?}: {out}");
            assert_eq!(
                codes(&out),
                vec!["coord.store_failed"],
                "{case} {args:?}: {out}"
            );
            assert!(
                out["diagnostics"][0]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("holds no schema")),
                "{case} {args:?}: {out}"
            );
            assert_eq!(
                fs::read(&db).expect("after bytes"),
                before_bytes,
                "{case} {args:?} modified uninitialized coord.sqlite"
            );
        }

        for args in [&["show", "task-1"][..], &["list"]] {
            let out = ok(&wb, "b", DAY + 1, args);
            assert_eq!(out["ok"], true, "{case} {args:?}: {out}");
            let d = &out["diagnostics"][0];
            assert_eq!(d["code"], "coord.store_failed", "{case} {args:?}: {out}");
            assert_eq!(d["severity"], "warning", "{case} {args:?}: {out}");
            assert!(
                d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("coordinator was skipped")),
                "{case} {args:?}: {out}"
            );
        }
    }
}

/// `--read-only` accepts `session turns` and `session events`,
/// leaves the store byte-identical, and fails closed with `store.read_only`
/// on a pre-index store whose unindexed log tail exceeds the bounded scan.
#[test]
fn read_only_session_turns_and_events_leave_the_store_byte_identical() {
    let (_dir, repo, wa, wb) = repo();
    ok(
        &wa,
        "svc",
        1,
        &["session", "boot", "--boot-id", "boot-a", "--pid", "100"],
    );
    let opened = ok(
        &wa,
        "svc",
        2,
        &[
            "session",
            "open",
            "--incarnation",
            "1",
            "--key",
            "ro-k5",
            "--type",
            "worker",
        ],
    );
    let id = opened["data"]["session"]["session"]
        .as_str()
        .expect("session id")
        .to_string();
    ok(
        &wa,
        "svc",
        3,
        &[
            "session",
            "transition",
            &id,
            "--to",
            "starting",
            "--key",
            "ro-launch-1",
            "--incarnation",
            "1",
        ],
    );
    ok(
        &wa,
        "svc",
        4,
        &[
            "session",
            "transition",
            &id,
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
            "--incarnation",
            "1",
        ],
    );
    ok(
        &wa,
        "svc",
        5,
        &[
            "session",
            "transition",
            &id,
            "--to",
            "waiting",
            "--reason",
            "answer",
            "--incarnation",
            "1",
        ],
    );

    let _live = live(&repo);
    let before = untouched(&repo);

    let turns = ok(&wb, "b", 10, &["--read-only", "session", "turns", &id]);
    assert_eq!(turns["data"]["turns"].as_array().unwrap().len(), 1);
    assert_eq!(turns["data"]["more"], false);
    same(&before, &untouched(&repo), "--read-only session turns");

    let events = ok(
        &wb,
        "b",
        10,
        &["--read-only", "session", "events", &id, "--limit", "2"],
    );
    assert_eq!(events["data"]["events"].as_array().unwrap().len(), 2);
    assert_eq!(events["data"]["more"], true);
    let cursor = events["data"]["cursor"].as_str().unwrap().to_string();
    let rest = ok(
        &wb,
        "b",
        10,
        &["--read-only", "session", "events", &id, "--after", &cursor],
    );
    assert_eq!(rest["data"]["events"].as_array().unwrap().len(), 2);
    assert_eq!(rest["data"]["more"], false);
    let last = rest["data"]["cursor"].as_str().unwrap().to_string();
    let empty = ok(
        &wb,
        "b",
        10,
        &[
            "--read-only",
            "session",
            "events",
            &id,
            "--after",
            &last,
            "--limit",
            "1",
        ],
    );
    assert!(empty["data"]["events"].as_array().unwrap().is_empty());
    assert_eq!(empty["data"]["cursor"], last.as_str());
    same(&before, &untouched(&repo), "--read-only session events");

    // Simulate a pre-K5 store (no `log_session_transitions_by_session`)
    // with an unrelated log tail exceeding `UNINDEXED_SCAN_LIMIT`.
    drop(_live);
    {
        let conn = rusqlite::Connection::open(store(&repo)).expect("open store");
        conn.execute_batch("DROP INDEX log_session_transitions_by_session;")
            .expect("drop index");
        let tx = conn.unchecked_transaction().expect("tx");
        let (mut seq, mut hash): (i64, String) = tx
            .query_row(
                "SELECT seq, hash FROM log ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("head");
        for _ in 0..2_500 {
            let next_seq = (seq as u64) + 1;
            let body = serde_json::json!({
                "session": "other-session",
                "to": "waiting",
            });
            let record = mdkg_log::record::Record::next(
                Some((seq as u64, hash.as_str())),
                1_700_000_000_000,
                "bulk",
                "session.transition",
                Vec::new(),
                body.as_object().unwrap().clone(),
            );
            let (text, sealed) = record.seal().expect("seal");
            assert_eq!(record.seq, next_seq);
            seq = next_seq as i64;
            hash = sealed;
            tx.execute(
                "INSERT INTO log (seq, hash, record) VALUES (?1, ?2, ?3)",
                rusqlite::params![seq, hash, text],
            )
            .expect("insert");
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('log_head', ?1)",
            [format!("{seq} {hash}")],
        )
        .expect("head meta");
        tx.commit().expect("commit");
    }
    let _live = live(&repo);
    let unindexed_before = untouched(&repo);
    let (code, refused) = run(
        &wb,
        "b",
        10,
        &[
            "--read-only",
            "session",
            "events",
            &id,
            "--after",
            &last,
            "--limit",
            "1",
        ],
    );
    assert_eq!(code, 1, "{refused}");
    assert_eq!(codes(&refused), vec!["store.read_only"], "{refused}");
    same(
        &unindexed_before,
        &untouched(&repo),
        "--read-only unindexed bounded refusal",
    );
    // `session turns` still succeeds on the pre-K5 store (uses PK).
    let turns_pre = ok(&wb, "b", 10, &["--read-only", "session", "turns", &id]);
    assert_eq!(turns_pre["data"]["turns"].as_array().unwrap().len(), 1);
    same(
        &unindexed_before,
        &untouched(&repo),
        "--read-only session turns pre-index",
    );
}

/// `--read-only msg watch --idle-wal wait`: a stream on a store no
/// process holds, its stdout read line by line. Polls on a short backoff
/// where the doorbell can't bind (a sandbox).
struct IdleWatch {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<Value>,
}

impl IdleWatch {
    fn start(worktree: &Path, actor: &str, extra: &[&str]) -> Self {
        use std::io::BufRead as _;
        let mut child = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(worktree)
            .arg("--root")
            .arg(worktree)
            .args([
                "--as",
                actor,
                "--read-only",
                "msg",
                "watch",
                "--idle-wal",
                "wait",
            ])
            .args(extra)
            .arg("--json")
            .env("MDKG_WAIT_POLL_MAX_MS", "100")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("watch starts");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let value = serde_json::from_str::<Value>(&line).unwrap_or(Value::String(line));
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// The next frame, or `None` once `budget` passes with none.
    fn next(&self, budget: std::time::Duration) -> Option<Value> {
        self.lines.recv_timeout(budget).ok()
    }

    /// Frames until one of `kind` with `messageId` `id`, failing after 20 s.
    fn until_message(&self, kind: &str, id: &str) -> Vec<Value> {
        let mut seen = Vec::new();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < until {
            if let Some(frame) = self.next(std::time::Duration::from_millis(200)) {
                let done = frame["type"] == kind && frame["data"]["message"]["messageId"] == id;
                seen.push(frame);
                if done {
                    return seen;
                }
            }
        }
        panic!("no {kind} for {id}: {seen:?}");
    }
}

impl Drop for IdleWatch {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// On a store no process holds, the watch
/// starts (its head frame says it's ready) without making a side file,
/// gives none of the mail sent before it started, and gives the message a
/// writer sends after, once. The store is left as idle as it found it.
#[test]
fn k8_read_only_watch_waits_on_an_idle_wal_and_creates_nothing() {
    let (_dir, repo, wa, wb) = repo_07();
    two_messages(&wa, &wb);
    assert_eq!(side_files(&repo), (false, false), "no process holds it");
    let watch = IdleWatch::start(&wb, "b", &[]);
    let first = watch
        .next(std::time::Duration::from_secs(20))
        .expect("the watch starts");
    assert_eq!(first["type"], "mdkg.graph.head_changed", "{first}");
    assert_eq!(
        side_files(&repo),
        (false, false),
        "the watch made a side file"
    );
    // Nothing from before the start.
    assert!(
        watch.next(std::time::Duration::from_millis(300)).is_none(),
        "the watch gave a frame from before it started"
    );
    ok(
        &wa,
        "a",
        DAY,
        &[
            "msg", "send", "--to", "b", "--kind", "note", "--id", "after", "--text", "later",
        ],
    );
    let seen = watch.until_message("mdkg.message.sent", "after");
    let sent: Vec<_> = seen
        .iter()
        .filter(|f| f["type"] == "mdkg.message.sent")
        .map(|f| f["data"]["message"]["messageId"].clone())
        .collect();
    assert_eq!(
        sent,
        ["after"],
        "only mail sent after the start, once: {seen:?}"
    );
    // The writer's close may overlap one of the watch's looks and keep its
    // WAL (the note's Limits), so the store's state after it isn't
    // asserted here; before any writer, the watch made nothing (above).
    drop(watch);
}

/// Under `--read-only`, `msg watch` requires `--idle-wal wait`. A named
/// watch still needs a strict read before arming and is refused. Neither
/// refusal creates files.
#[test]
fn k8_read_only_watch_refusals_create_nothing() {
    let (_dir, repo, wa, wb) = repo_07();
    two_messages(&wa, &wb);
    let (code, out) = run(&wb, "b", 1, &["--read-only", "msg", "watch"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(codes(&out), vec!["store.read_only"], "{out}");
    let (code, out) = run(
        &wb,
        "b",
        1,
        &[
            "--read-only",
            "msg",
            "watch",
            "--idle-wal",
            "wait",
            "--watch",
            "w1",
        ],
    );
    assert_ne!(code, 0, "{out}");
    assert_eq!(codes(&out), vec!["usage.invalid_arguments"], "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("strict read")),
        "{out}"
    );
    assert_eq!(side_files(&repo), (false, false), "a side file was made");
}

/// A store a writer holds (both side files there): the watch's looks take
/// the strict branch, so a message appended to the held WAL, which moves no
/// stat of the main file, is read. Once the holder closes the store is idle
/// again, and the next message is read through the idle branch. The watch
/// makes no side file of its own at any point.
#[test]
fn k8_held_writer_wal_append() {
    let (_dir, repo, wa, wb) = repo_07();
    two_messages(&wa, &wb);
    let held = live(&repo);
    assert_eq!(side_files(&repo), (true, true));
    let watch = IdleWatch::start(&wb, "b", &[]);
    let first = watch
        .next(std::time::Duration::from_secs(20))
        .expect("the watch starts");
    assert_eq!(first["type"], "mdkg.graph.head_changed", "{first}");
    ok(
        &wa,
        "a",
        DAY,
        &[
            "msg", "send", "--to", "b", "--kind", "note", "--id", "held", "--text", "x",
        ],
    );
    watch.until_message("mdkg.message.sent", "held");
    drop(held);
    // A close that overlaps one of the watch's looks can't take EXCLUSIVE
    // and keeps its WAL (the note's Limits): close a connection again until
    // one doesn't overlap, and the store is idle.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while side_files(&repo) != (false, false) {
        assert!(
            std::time::Instant::now() < until,
            "the store never went idle"
        );
        drop(live(&repo));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    ok(
        &wa,
        "a",
        DAY,
        &[
            "msg", "send", "--to", "b", "--kind", "note", "--id", "idle", "--text", "y",
        ],
    );
    // The writer's own close may overlap a look too, so the store's state
    // after it isn't asserted. The idle-WAL unit tests verify the watch creates nothing.
    watch.until_message("mdkg.message.sent", "idle");
}

/// Interrupting a CLI `--read-only msg watch --idle-wal wait`
/// while it is blocked waiting to open (here on a half-pair store with `-wal`
/// only) handles SIGINT cleanly and emits an `api.draining` JSON refusal
/// envelope instead of terminating via the OS default signal action, creating
/// no `-shm`.
#[cfg(unix)]
#[test]
fn k8_cli_signal_during_busy_open_returns_draining() {
    let (_dir, repo, wa, wb) = repo_07();
    two_messages(&wa, &wb);
    assert_eq!(side_files(&repo), (false, false));
    // With only `-wal` present, the open loop waits until a writer resolves it.
    let wal = store(&repo).with_file_name("coord.sqlite-wal");
    fs::write(&wal, b"").expect("create half-pair -wal");
    assert_eq!(side_files(&repo), (true, false));

    // Pre-create a private `wake/` folder so the `--read-only` watch binds its
    // doorbell socket inside `idle::start`, giving us a deterministic barrier
    // proving pre-open signal handlers are installed before we send SIGINT.
    let wake_dir = repo.join(".git/mdkg/wake");
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let _ = fs::DirBuilder::new().mode(0o700).create(&wake_dir);
    }

    let child = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&wb)
        .arg("--root")
        .arg(&wb)
        .args([
            "--as",
            "b",
            "--read-only",
            "msg",
            "watch",
            "--idle-wal",
            "wait",
            "--json",
        ])
        .env_remove("MDKG_WAKE")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("watch starts");
    let pid = rustix::process::Pid::from_raw(child.id() as i32).expect("child pid");
    let ready_by = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while fs::read_dir(&wake_dir).map(|d| d.count()).unwrap_or(0) == 0 {
        assert!(
            std::time::Instant::now() < ready_by,
            "watch never armed doorbell in wake/"
        );
        std::thread::yield_now();
    }
    rustix::process::kill_process(pid, rustix::process::Signal::INT).expect("send SIGINT");
    let out = child.wait_with_output().expect("watch exits");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.code().is_some(),
        "expected clean exit with api.draining envelope, not signal death: status={:?} stdout={stdout} stderr={stderr}",
        out.status
    );
    let report: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("expected JSON refusal envelope ({e}): stdout={stdout} stderr={stderr}")
    });
    assert_eq!(
        report["ok"],
        Value::Bool(false),
        "expected refusal: {report}"
    );
    let diags = report["diagnostics"].as_array().expect("diagnostics array");
    let mut draining_errors = 0usize;
    let mut would_create_infos = 0usize;
    for diag in diags {
        match (diag["severity"].as_str(), diag["code"].as_str()) {
            (Some("error"), Some("api.draining")) => draining_errors += 1,
            (Some("info"), Some("store.read_would_create")) => would_create_infos += 1,
            other => panic!("unexpected or malformed diagnostic {other:?} in refusal: {report}"),
        }
    }
    assert_eq!(
        draining_errors, 1,
        "expected exactly one api.draining error refusal: {report}"
    );
    assert!(
        would_create_infos <= 1,
        "expected at most one store.read_would_create info notice: {report}"
    );
    assert_eq!(
        side_files(&repo),
        (true, false),
        "interrupted open must create no -shm"
    );
}

/// The commit `HEAD` names in `worktree`.
fn head(worktree: &Path) -> String {
    let out = isolated(
        Command::new("git")
            .arg("-C")
            .arg(worktree)
            .args(["rev-parse", "HEAD"]),
    )
    .output()
    .expect("git runs");
    assert!(out.status.success(), "rev-parse");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A read-only search's `data.index` says which derived index it read: one
/// built in memory, or the saved one as it stands, `stale` when it's
/// behind the graph, with the graph tip it was last synced at (the warning
/// names it too). A writable search syncs the saved index and its data
/// stays as before, with no `index`.
#[test]
fn a_read_only_search_says_which_index_it_read() {
    let (_dir, repo, wa, wb) = repo();
    // A store, held live, so read-only reads read it.
    ok(&wa, "a", 0, &["claim", "task-2"]);
    let _live = live(&repo);
    let synced_at = head(&wb);
    // A writable search: today's data, no `index`.
    let found = ok(&wb, "b", 0, &["search", "basic"]);
    let mut keys: Vec<&String> = found["data"].as_object().expect("data").keys().collect();
    keys.sort();
    assert_eq!(keys, ["count", "limit", "nodes", "truncated"], "{found}");
    assert!(codes(&found).is_empty(), "{found}");
    // wa keeps no index: built in memory, and it says so.
    let memory = ok(&wa, "a", 1, &["--read-only", "search", "basic"]);
    assert_eq!(memory["data"]["count"], 1, "{memory}");
    assert_eq!(
        memory["data"]["index"],
        serde_json::json!({"read": "memory", "stale": false}),
        "{memory}"
    );
    // wb's saved index, current: the tip it was synced at.
    let current = ok(&wb, "b", 1, &["--read-only", "search", "basic"]);
    assert_eq!(
        current["data"]["index"],
        serde_json::json!({"read": "saved", "stale": false, "built_at": synced_at}),
        "{current}"
    );
    // A node changes in a new commit: the saved index is behind the graph,
    // and still names the tip it was built at, not the new one.
    let node = wb.join(".mdkg/work/task-1-basic.md");
    let mut text = fs::read_to_string(&node).expect("node");
    text.push_str("\nZebra crossing.\n");
    fs::write(&node, text).expect("node");
    sh(&wb, &["commit", "-q", "-am", "zebra"]);
    let moved = head(&wb);
    assert_ne!(moved, synced_at);
    let stale = ok(&wb, "b", 2, &["--read-only", "search", "basic"]);
    assert_eq!(
        stale["data"]["index"],
        serde_json::json!({"read": "saved", "stale": true, "built_at": synced_at}),
        "{stale}"
    );
    assert_eq!(codes(&stale), vec!["store.read_only"], "{stale}");
    let message = stale["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains(&format!("since its last sync at {synced_at})")),
        "{stale}"
    );
    // A writable search syncs it at the new tip, still with no `index`.
    let synced = ok(&wb, "b", 3, &["search", "basic"]);
    assert!(synced["data"].get("index").is_none(), "{synced}");
    let current = ok(&wb, "b", 4, &["--read-only", "search", "zebra"]);
    assert_eq!(current["data"]["count"], 1, "{current}");
    assert_eq!(
        current["data"]["index"],
        serde_json::json!({"read": "saved", "stale": false, "built_at": moved}),
        "{current}"
    );
}

/// A saved index last synced by an earlier build (no recorded tip, as one
/// from before tips were recorded) reads as it stands while it's current,
/// with no `built_at`; once it's behind the graph a read-only search can't
/// say which tip its answer is of, so it builds a current index in memory
/// instead, with no `store.read_only` warning. The next writable search
/// upgrades it: it records its tip, and a stale read names it again.
#[test]
fn a_read_only_search_of_a_stale_index_with_no_tip_reads_memory() {
    let (_dir, repo, wa, wb) = repo();
    ok(&wa, "a", 0, &["claim", "task-2"]);
    let _live = live(&repo);
    ok(&wb, "b", 0, &["search", "basic"]);
    // The index as an earlier build left it: the same schema, no tip.
    let index = mdkg_api::derived::index_path(&wb).expect("an index path");
    {
        let conn = rusqlite::Connection::open(&index).expect("open the index");
        let gone = conn
            .execute(
                "DELETE FROM meta WHERE key IN ('synced_tip', 'synced_rows')",
                [],
            )
            .expect("strip the tip");
        assert_eq!(gone, 2, "a tipped sync recorded both keys");
    }
    let current = ok(&wb, "b", 1, &["--read-only", "search", "basic"]);
    assert_eq!(
        current["data"]["index"],
        serde_json::json!({"read": "saved", "stale": false}),
        "{current}"
    );
    // The graph moves on: a stale index with no tip isn't read.
    let node = wb.join(".mdkg/work/task-1-basic.md");
    let mut text = fs::read_to_string(&node).expect("node");
    text.push_str("\nZebra crossing.\n");
    fs::write(&node, text).expect("node");
    sh(&wb, &["commit", "-q", "-am", "zebra"]);
    let moved = head(&wb);
    let memory = ok(&wb, "b", 2, &["--read-only", "search", "zebra"]);
    assert_eq!(
        memory["data"]["index"],
        serde_json::json!({"read": "memory", "stale": false}),
        "{memory}"
    );
    assert_eq!(memory["data"]["count"], 1, "current: {memory}");
    assert!(codes(&memory).is_empty(), "{memory}");
    // A writable search upgrades the saved index: its tip is recorded.
    ok(&wb, "b", 3, &["search", "basic"]);
    let upgraded = ok(&wb, "b", 4, &["--read-only", "search", "zebra"]);
    assert_eq!(
        upgraded["data"]["index"],
        serde_json::json!({"read": "saved", "stale": false, "built_at": moved}),
        "{upgraded}"
    );
}

/// F1: CLI `--read-only entry gate-many` and `--read-only entry landing-order`
/// succeed on a closed/cold WAL store (both `-wal` and `-shm` absent) via the
/// sidecar-free snapshot path, leaving the store byte-identical and creating
/// zero `-wal`/`-shm` sidecars.
#[test]
fn read_only_entry_batch_commands_succeed_on_cold_wal_store_without_sidecars() {
    let (_dir, repo, wa, wb) = repo_in("", true);
    // Create a format-0.7 task with UUID so ledger gate/landing checks apply.
    let task_id = "task-0192f3a4-0000-7000-8000-000000000701";
    fs::create_dir_all(wa.join(".mdkg/work")).expect("mkdir work");
    fs::write(
        wa.join(".mdkg/work/task-batch.md"),
        format!(
            "---\nid: {task_id}\ntype: task\ntitle: Batch task\nstatus: todo\n\
             created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n"
        ),
    )
    .expect("write task");
    sh(&wa, &["add", ".mdkg/work/task-batch.md"]);
    sh(&wa, &["commit", "-q", "-m", "add uuid task"]);
    let wa_head = head(&wa);
    sh(&wb, &["checkout", "-q", "-B", "b", &wa_head]);

    // Seed the coordinator store and close it so it is a cold WAL store.
    two_messages(&wa, &wb);
    assert_eq!(side_files(&repo), (false, false), "cold WAL store");
    let before_bytes = fs::read(store(&repo)).expect("cold store bytes");

    let gate_many = ok(&wb, "b", 2, &["--read-only", "entry", "gate-many", task_id]);
    assert_eq!(gate_many["data"]["gates"].as_array().unwrap().len(), 1);
    assert_eq!(gate_many["data"]["gates"][0]["node"], task_id);
    assert_eq!(gate_many["data"]["gates"][0]["ok"], true);
    assert_eq!(
        side_files(&repo),
        (false, false),
        "entry gate-many must not create -wal/-shm"
    );
    assert_eq!(
        fs::read(store(&repo)).expect("bytes"),
        before_bytes,
        "entry gate-many must not mutate store"
    );

    let landing_order = ok(
        &wb,
        "b",
        3,
        &["--read-only", "entry", "landing-order", task_id],
    );
    assert_eq!(
        landing_order["data"]["landings"].as_array().unwrap().len(),
        1
    );
    assert_eq!(landing_order["data"]["landings"][0]["node"], task_id);
    assert_eq!(landing_order["data"]["landings"][0]["ok"], true);
    assert_eq!(
        side_files(&repo),
        (false, false),
        "entry landing-order must not create -wal/-shm"
    );
    assert_eq!(
        fs::read(store(&repo)).expect("bytes"),
        before_bytes,
        "entry landing-order must not mutate store"
    );
}
