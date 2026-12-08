//! K8 API acceptance and regression tests in a process that forbids every
//! store write (`forbid_store_writes`, as the CLI's `--read-only` does).
//!
//! Each test runs its read-only body in an isolated child invocation so both
//! `cargo test` (multi-threaded) and `cargo nextest` execute cleanly without
//! leaking the process-wide `forbid_store_writes()` switch across tests.
//! `docs/design/k8-idle-wal-watch.md`.

#![cfg(test)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use mdkg_api::events::{IdleWal, StreamEvent, WatchRefusal, WatchRequest};
use mdkg_api::{CallInputs, Caller, Code, Item, Kernel, OpenOptions, Options, Transport};
use mdkg_coord_sqlite::events::{Checkpoints, Reader};
use mdkg_coord_sqlite::wake;
use serde_json::json;

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;

const GRAPH: &str = "01a10000-0000-7000-8000-0000000000c8";
const ISOLATED: &str = "MDKG_TEST_K8_API_ISOLATED";
const CHILD_WRITER: &str = "MDKG_TEST_K8_API_CHILD_WRITER";

fn side(store: &Path, end: &str) -> PathBuf {
    let mut p = store.as_os_str().to_owned();
    p.push(end);
    PathBuf::from(p)
}

fn sides(store: &Path) -> (bool, bool) {
    (side(store, "-wal").exists(), side(store, "-shm").exists())
}

fn run_isolated(test_name: &str, body: impl FnOnce()) {
    if std::env::var_os(CHILD_WRITER).is_some() {
        run_child_writer();
        return;
    }
    if std::env::var_os(ISOLATED).is_none() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--test-threads=1"])
            .env(ISOLATED, "1")
            .env_remove(wake::MODE_ENV)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "isolated test `{test_name}` failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        return;
    }
    body();
}

/// A format 0.7 graph whose store is an idle WAL, with its doorbell folder
/// already present so `--read-only` watchers can bind a real doorbell socket.
struct Fixture {
    root: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("mdkg-api-k8-{tag}-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        std::fs::write(
            dir.join(".mdkg/config.json"),
            json!({
                "schema_version": 3,
                "format_version": "0.7",
                "graph_id": GRAPH,
                "tool": "mdkg"
            })
            .to_string(),
        )
        .unwrap();
        test_git::init(&dir, "main");
        let store = dir.join(".git/mdkg/coord.sqlite");
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        drop(mdkg_coord_sqlite::Store::open(&store, 1000).unwrap());
        // Pre-create the doorbell folder so `--read-only` watchers can bind
        // sockets without creating directories.
        let _arm = wake::Waiter::arm_for(&store, None);
        drop(_arm);
        Self { root: dir, store }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).ok();
    }
}

fn send_msg(writer: &mut mdkg_coord_sqlite::Store, id: &str, to: &str) {
    writer
        .send(&mdkg_coord_sqlite::mail::Outgoing {
            message_id: id.into(),
            context_id: None,
            kind: "note".into(),
            sender: "lane-b".into(),
            via: None,
            sender_mailboxes: vec!["lane-b".into()],
            to: mdkg_coord_sqlite::mail::To::Mailboxes(vec![to.into()]),
            reference_ids: vec![],
            parts: json!([{"kind": "text", "text": "hello"}]),
            retention: mdkg_coord_sqlite::mail::Retention::PurgeOnAck,
            human_hold_days: 2,
            now_ms: 1,
        })
        .unwrap();
}

/// Reads every `mdkg.message.sent` `(messageId, cursor)` from the start using
/// the plain/strict reader, then settles the store back to idle.
fn plain_sent_cursors(store: &Path, mailbox: Option<&str>) -> Vec<(String, String)> {
    let mut reader = Reader::open_with(store, GRAPH, Some("start"), Checkpoints::none()).unwrap();
    let mut out = Vec::new();
    loop {
        let page = reader.poll(1000).unwrap();
        for ev in page.events {
            if ev.kind == "mdkg.message.sent"
                && mailbox.is_none_or(|m| {
                    ev.subjects
                        .contains(&mdkg_coord_sqlite::events::path("mailboxes", m))
                })
            {
                let id = ev.data["message"]["messageId"].as_str().unwrap().to_owned();
                out.push((id, ev.cursor));
            }
        }
        if !page.more {
            break;
        }
    }
    drop(reader);
    drop(mdkg_coord_sqlite::Store::open(store, 1000).unwrap());
    out
}

/// Pipe-synchronized child writer process for cross-process K8 API tests
/// (can write after the parent calls `forbid_store_writes()`).
struct ChildWriter {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl ChildWriter {
    fn spawn(test_name: &str, store: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--test-threads=1", "--nocapture"])
            .env(CHILD_WRITER, store)
            .env_remove(wake::MODE_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn cmd(&mut self, line: &str) -> String {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut reply = String::new();
            let n = self.stdout.read_line(&mut reply).unwrap();
            assert!(n > 0, "child writer exited before replying to `{line}`");
            if let Some((_, rest)) = reply.trim().split_once("@k8:") {
                return rest.to_owned();
            }
        }
    }

    fn finish(mut self) {
        drop(self.stdin);
        assert!(self.child.wait().unwrap().success());
    }
}

fn run_child_writer() {
    let store_path = PathBuf::from(std::env::var_os(CHILD_WRITER).unwrap());
    let mut store: Option<mdkg_coord_sqlite::Store> = None;
    let mut raw: Option<rusqlite::Connection> = None;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.unwrap();
        let parts: Vec<&str> = line.split_whitespace().collect();
        let reply = match parts.as_slice() {
            ["open"] => {
                store = Some(mdkg_coord_sqlite::Store::open(&store_path, 1000).unwrap());
                "ok".to_owned()
            }
            ["send", id, to] => {
                send_msg(store.as_mut().expect("opened"), id, to);
                "ok".to_owned()
            }
            ["send_silent", id, to] => {
                // Temporarily relax the doorbell folder mode so `wake::send_rings`
                // skips ringing (simulating a dropped/unrung commit) without
                // disturbing any already-bound watcher socket fd.
                use std::os::unix::fs::PermissionsExt as _;
                let wake_dir = wake::place(&store_path)
                    .folder()
                    .expect("doorbell folder")
                    .to_path_buf();
                let orig = std::fs::metadata(&wake_dir).unwrap().permissions();
                std::fs::set_permissions(&wake_dir, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                let rung_before = wake::stats().rung;
                send_msg(store.as_mut().expect("opened"), id, to);
                let rung_after = wake::stats().rung;
                std::fs::set_permissions(&wake_dir, orig).unwrap();
                assert_eq!(
                    rung_after, rung_before,
                    "silent send must ring zero doorbell sockets"
                );
                "ok".to_owned()
            }
            ["send_once", id, to] => {
                let mut s = mdkg_coord_sqlite::Store::open(&store_path, 1000).unwrap();
                send_msg(&mut s, id, to);
                drop(s);
                "ok".to_owned()
            }
            ["close"] => {
                store = None;
                "ok".to_owned()
            }
            ["lock_exclusive"] => {
                let conn = rusqlite::Connection::open(&store_path).unwrap();
                conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
                    .unwrap();
                raw = Some(conn);
                "ok".to_owned()
            }
            ["unlock_exclusive"] => {
                if let Some(conn) = raw.take() {
                    conn.execute_batch("COMMIT").unwrap();
                    drop(conn);
                }
                "ok".to_owned()
            }
            ["plain_cursors"] => {
                let cursors = plain_sent_cursors(&store_path, None);
                serde_json::to_string(&cursors).unwrap()
            }
            ["stats_commits"] => wake::stats().commits.to_string(),
            other => panic!("unknown child writer command: {other:?}"),
        };
        writeln!(stdout, "@k8:{reply}").unwrap();
        stdout.flush().unwrap();
    }
    drop(raw);
    drop(store);
    std::process::exit(0);
}

fn request() -> WatchRequest {
    WatchRequest {
        idle_wal: IdleWal::Wait,
        types: vec!["mdkg.message.sent".into()],
        ..WatchRequest::default()
    }
}

fn open_with_options(
    root: &Path,
    kernel_options: Options,
    inputs: CallInputs,
    request: WatchRequest,
) -> mdkg_api::sub::Subscribed<StreamEvent, WatchRefusal> {
    let spec = mdkg_api::find("msg.watch").unwrap();
    // F2: standard `OpenOptions::default().read_only(true)` — no special
    // extra boolean needed.
    let options = OpenOptions::default().read_only(true);
    Kernel::new(kernel_options)
        .open_for(root, options, spec, &inputs)
        .unwrap()
        .call_via_with(
            Caller::this_process(),
            Some("rules".into()),
            Transport::Library,
            None,
            inputs,
        )
        .unwrap()
        .stream_as::<_, StreamEvent, WatchRefusal>("msg.watch", request)
}

fn options_with_safety(poll: Option<Duration>) -> Options {
    let mut opts = Options::default();
    opts.wake_safety_poll = poll;
    opts
}

fn open(
    root: &Path,
    inputs: CallInputs,
    request: WatchRequest,
) -> mdkg_api::sub::Subscribed<StreamEvent, WatchRefusal> {
    open_with_options(root, Options::default(), inputs, request)
}

/// N4 & F5: the open waits while the store is busy (another connection holds
/// EXCLUSIVE), creating nothing; cancellation via `mdkg_api::sub::cancel`
/// ends it immediately with `api.draining` (deterministic, no sleep/elapsed
/// assertions), an expired `CallInputs::deadline` ends it with `api.draining`,
/// and a pre-set cancel flag is honoured without returning an admitted stream.
#[test]
fn k8_open_cancelled_while_busy() {
    run_isolated("k8_open_cancelled_while_busy", || {
        let fx = Fixture::new("busy-cancel");
        {
            let mut w = mdkg_coord_sqlite::Store::open(&fx.store, 1000).unwrap();
            send_msg(&mut w, "seed", "lane-a");
        }
        assert_eq!(sides(&fx.store), (false, false));

        let mut child = ChildWriter::spawn("k8_open_cancelled_while_busy", &fx.store);
        assert_eq!(child.cmd("lock_exclusive"), "ok");
        mdkg_coord_sqlite::forbid_store_writes();

        // 1. Deadline already expired while busy -> returns `api.draining`.
        let mut deadline_inputs = CallInputs::default();
        deadline_inputs.deadline = Some(Instant::now());
        let refused = open(&fx.root, deadline_inputs, request()).unwrap_err();
        assert_eq!(
            refused.diagnostics[0].code,
            Code::ApiDraining,
            "expired open deadline must return api.draining: {refused:?}"
        );

        // 2. Active cancel while blocked in the open loop: wait until the
        // open thread has armed its waiter (`wake::health().polls.is_some()`),
        // then cancel deterministically with zero sleep/wall-clock assertions.
        let cancel = Arc::new(AtomicBool::new(false));
        let mut inputs = CallInputs::default();
        inputs.cancel = Some(Arc::clone(&cancel));
        let root_clone = fx.root.clone();
        let opener = std::thread::spawn(move || open(&root_clone, inputs, request()));
        let guard = Instant::now() + Duration::from_secs(10);
        while wake::health().polls.is_none() {
            assert!(Instant::now() < guard, "open never armed waiter");
            std::thread::yield_now();
        }
        mdkg_api::sub::cancel(&cancel);
        let refused = opener.join().unwrap().unwrap_err();
        assert_eq!(
            refused.diagnostics[0].code,
            Code::ApiDraining,
            "{refused:?}"
        );

        // 3. Release exclusive lock; pre-set cancel on a readable idle store
        // must still return `api.draining`, not an admitted stream.
        assert_eq!(child.cmd("unlock_exclusive"), "ok");
        child.finish();
        assert_eq!(sides(&fx.store), (false, false), "an idle WAL again");

        let pre_cancel = Arc::new(AtomicBool::new(true));
        let mut pre_inputs = CallInputs::default();
        pre_inputs.cancel = Some(pre_cancel);
        let refused = open(&fx.root, pre_inputs, request()).unwrap_err();
        assert_eq!(
            refused.diagnostics[0].code,
            Code::ApiDraining,
            "{refused:?}"
        );

        // 3b. An already-expired deadline against a readable idle
        // store must ALSO return `api.draining` (never an admitted stream).
        let mut expired_readable = CallInputs::default();
        expired_readable.deadline = Some(Instant::now());
        let refused = open(&fx.root, expired_readable, request()).unwrap_err();
        assert_eq!(
            refused.diagnostics[0].code,
            Code::ApiDraining,
            "expired deadline on readable idle store must return api.draining: {refused:?}"
        );

        // 4. Uncancelled open succeeds on idle WAL, attaches the idle Info
        // note before readiness, starts at head, and creates nothing.
        let mut sub = open(&fx.root, CallInputs::default(), request()).unwrap();
        let notes = sub.take_notes();
        assert_eq!(
            notes
                .iter()
                .filter(|n| {
                    n.code == Code::StoreReadIdleWal && n.severity == mdkg_format::Severity::Info
                })
                .count(),
            1,
            "{notes:?}"
        );
        let item = sub.next(Instant::now()).unwrap();
        assert!(matches!(item, Some(Item::Idle)), "{item:?}");
        assert_eq!(
            sides(&fx.store),
            (false, false),
            "the watch created nothing"
        );
    });
}

/// R5 & F7: 2×PAGE+1 backlog (600 messages) where the first 300 messages are
/// dropped completely by the mailbox filter (filtering out an entire 256-event
/// page!), followed by 300 matching messages. Everything arrives with no
/// writer and no side files created, and every cursor equals the plain/strict
/// reader's exact cursor.
#[test]
fn k8_backlog_past_one_page() {
    run_isolated("k8_backlog_past_one_page", || {
        const DROPPED: usize = 300;
        const MATCHED: usize = 300;
        let fx = Fixture::new("backlog");
        {
            let mut writer = mdkg_coord_sqlite::Store::open(&fx.store, 1000).unwrap();
            for n in 0..DROPPED {
                send_msg(&mut writer, &format!("skip-{n}"), "other-mailbox");
            }
            for n in 0..MATCHED {
                send_msg(&mut writer, &format!("keep-{n}"), "lane-a");
            }
        }
        assert_eq!(sides(&fx.store), (false, false));
        let expected = plain_sent_cursors(&fx.store, Some("lane-a"));
        assert_eq!(expected.len(), MATCHED);

        mdkg_coord_sqlite::forbid_store_writes();

        let mut from_start = open(
            &fx.root,
            CallInputs::default(),
            WatchRequest {
                from_start: true,
                mailbox: Some("lane-a".into()),
                ..request()
            },
        )
        .unwrap();
        let mut seen = Vec::new();
        loop {
            match from_start
                .next(Instant::now() + Duration::from_secs(5))
                .unwrap()
            {
                Some(Item::Event(e)) if e.kind == "mdkg.message.sent" => {
                    let id = e.data["message"]["messageId"].as_str().unwrap().to_owned();
                    seen.push((id, e.cursor));
                    if seen.len() == MATCHED {
                        break;
                    }
                }
                Some(Item::Event(_)) => {}
                other => panic!("backlog stalled after {} events: {other:?}", seen.len()),
            }
        }
        assert_eq!(
            seen, expected,
            "filtered backlog ids and exact cursors must equal the strict path"
        );
        // No extra duplicates after the final matching event.
        assert!(matches!(
            from_start.next(Instant::now()).unwrap(),
            Some(Item::Idle)
        ));
        assert_eq!(
            sides(&fx.store),
            (false, false),
            "filtered backlog read created nothing"
        );
    });
}

/// R4 & F7: seeded with 3 events. Commits before arming are never delivered;
/// a commit during capture (while open waits to admit its start) arrives at
/// most once; a commit right after open returns is delivered exactly once;
/// exact cursors match the plain reader; and no later duplicates arrive.
#[test]
fn k8_from_now_both_sides() {
    run_isolated("k8_from_now_both_sides", || {
        let fx = Fixture::new("from-now");
        {
            let mut w = mdkg_coord_sqlite::Store::open(&fx.store, 1000).unwrap();
            for n in 0..3 {
                send_msg(&mut w, &format!("before-{n}"), "lane-a");
            }
        }
        assert_eq!(sides(&fx.store), (false, false));

        let mut child = ChildWriter::spawn("k8_from_now_both_sides", &fx.store);
        // Hold EXCLUSIVE while `open` starts so `open` arms its waiter and
        // blocks before admitting its head.
        assert_eq!(child.cmd("lock_exclusive"), "ok");
        mdkg_coord_sqlite::forbid_store_writes();

        let root_clone = fx.root.clone();
        let opener =
            std::thread::spawn(move || open(&root_clone, CallInputs::default(), request()));
        let guard = Instant::now() + Duration::from_secs(10);
        while wake::health().polls.is_none() {
            assert!(Instant::now() < guard, "open never armed waiter");
            std::thread::yield_now();
        }

        // Release EXCLUSIVE and commit `during` while `open` is capturing its
        // starting head: `during` may arrive 0 or 1 times (at most once).
        assert_eq!(child.cmd("unlock_exclusive"), "ok");
        assert_eq!(child.cmd("send_once during lane-a"), "ok");

        let mut sub = opener.join().unwrap().unwrap();
        // Open has returned (readiness!). Commit `after` right after readiness:
        // it MUST be delivered exactly once.
        assert_eq!(child.cmd("send_once after lane-a"), "ok");

        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match sub.next(deadline).unwrap() {
                Some(Item::Event(e)) if e.kind == "mdkg.message.sent" => {
                    let id = e.data["message"]["messageId"].as_str().unwrap().to_owned();
                    let done = id == "after";
                    seen.push((id, e.cursor));
                    if done {
                        break;
                    }
                }
                Some(Item::Event(_)) => {}
                other => panic!("did not receive `after`: {other:?}, seen={seen:?}"),
            }
        }

        // Confirm no duplicate follows `after`.
        assert!(
            matches!(sub.next(Instant::now()).unwrap(), Some(Item::Idle)),
            "no later duplicates"
        );
        drop(sub);

        let ids: Vec<&str> = seen.iter().map(|(id, _)| id.as_str()).collect();
        for b in ["before-0", "before-1", "before-2"] {
            assert!(
                !ids.contains(&b),
                "pre-arm commit `{b}` delivered: {seen:?}"
            );
        }
        let during_count = ids.iter().filter(|&&id| id == "during").count();
        assert!(
            during_count <= 1,
            "`during` must arrive at most once: {seen:?}"
        );
        let after_count = ids.iter().filter(|&&id| id == "after").count();
        assert_eq!(after_count, 1, "`after` must arrive exactly once: {seen:?}");

        // Verify exact cursors against the plain reader.
        let plain: Vec<(String, String)> =
            serde_json::from_str(&child.cmd("plain_cursors")).unwrap();
        child.finish();
        for (id, cursor) in &seen {
            let expected = plain
                .iter()
                .find(|(pid, _)| pid == id)
                .map(|(_, c)| c.as_str());
            assert_eq!(
                Some(cursor.as_str()),
                expected,
                "cursor mismatch for `{id}`"
            );
        }
    });
}

/// N2 & F7 (`k8_closer_rings`): E is committed by a writer, then another
/// exclusive lock (or the closer) makes the watch's look busy; when the
/// writer closes leaving the store idle, its watchers-only close ring wakes
/// the busy watch (with NO safety poll enabled!) and delivers E.
#[test]
fn k8_closer_rings() {
    run_isolated("k8_closer_rings", || {
        let fx = Fixture::new("closer-rings");
        {
            let mut w = mdkg_coord_sqlite::Store::open(&fx.store, 1000).unwrap();
            send_msg(&mut w, "seed", "lane-a");
        }
        let mut child = ChildWriter::spawn("k8_closer_rings", &fx.store);
        mdkg_coord_sqlite::forbid_store_writes();

        // Open watch with NO safety poll so only rings can wake it.
        let mut sub = open_with_options(
            &fx.root,
            options_with_safety(None),
            CallInputs::default(),
            request(),
        )
        .unwrap();
        // Verify doorbell is active (not polling in a restricted sandbox).
        let _ = sub.next(Instant::now()).unwrap();
        if wake::health().polls != Some(false) {
            eprintln!("no doorbell here (sandbox): skipped");
            child.finish();
            return;
        }

        // 1. A non-ringing writer commits `closer-msg` and closes so the store
        //    is idle with `closer-msg` unrung.
        let mut silent = ChildWriter::spawn("k8_closer_rings", &fx.store);
        assert_eq!(silent.cmd("open"), "ok");
        assert_eq!(silent.cmd("send_silent closer-msg lane-a"), "ok");
        assert_eq!(silent.cmd("close"), "ok");
        silent.finish();

        // 2. Take an EXCLUSIVE lock so `sub`'s next look is genuinely BUSY
        //    (does not deliver `closer-msg`, goes back to waiting).
        assert_eq!(child.cmd("lock_exclusive"), "ok");
        assert!(
            matches!(sub.next(Instant::now()).unwrap(), Some(Item::Idle)),
            "busy look must not deliver yet"
        );

        // 3. Block `sub.next()` with NO safety poll, release EXCLUSIVE, then
        //    open and close a writable `Store` (no new commit -> zero commit
        //    rings) so its `CloseRing` wakes the busy watch and delivers
        //    `closer-msg`.
        let safety_before = wake::health().safety_polls;
        let rung_before = wake::health().rings;
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let ev = loop {
                match sub.next(deadline).unwrap() {
                    Some(Item::Event(e)) if e.kind == "mdkg.message.sent" => break e,
                    Some(Item::Event(_)) => continue,
                    other => panic!("closer ring did not deliver event: {other:?}"),
                }
            };
            tx.send(ev).unwrap();
        });

        assert_eq!(child.cmd("unlock_exclusive"), "ok");
        let child_commits_before: u64 = child.cmd("stats_commits").parse().unwrap();
        assert_eq!(child.cmd("open"), "ok");
        assert_eq!(child.cmd("close"), "ok");
        let child_commits_after: u64 = child.cmd("stats_commits").parse().unwrap();
        assert_eq!(
            child_commits_after, child_commits_before,
            "open+close sent zero commit rings; only CloseRing could wake the watch"
        );
        let ev = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        watcher.join().unwrap();
        assert_eq!(ev.data["message"]["messageId"], "closer-msg");
        assert_eq!(
            wake::health().safety_polls,
            safety_before,
            "delivered by close ring, not safety poll"
        );
        assert!(
            wake::health().rings > rung_before,
            "at least one ring woke the watch"
        );
        child.finish();
    });
}

/// R5 & F7: a held writer appends E to the WAL with rings suppressed (so the
/// main file's stat does not change AND no doorbell ring arrives). The
/// opt-in safety look (`wake_safety_poll`) delivers E.
#[test]
fn k8_held_writer_wal_append_safety_look() {
    run_isolated("k8_held_writer_wal_append_safety_look", || {
        let fx = Fixture::new("held-safety");
        {
            let mut w = mdkg_coord_sqlite::Store::open(&fx.store, 1000).unwrap();
            send_msg(&mut w, "seed", "lane-a");
        }
        // Child writer holds the store open; its `send_silent` appends to the
        // held WAL without ringing any doorbell socket.
        let mut silent = ChildWriter::spawn("k8_held_writer_wal_append_safety_look", &fx.store);
        assert_eq!(silent.cmd("open"), "ok");
        assert_eq!(sides(&fx.store), (true, true));
        let main_before = std::fs::symlink_metadata(&fx.store).unwrap();
        mdkg_coord_sqlite::forbid_store_writes();

        let mut sub = open_with_options(
            &fx.root,
            options_with_safety(Some(Duration::from_millis(50))),
            CallInputs::default(),
            request(),
        )
        .unwrap();
        // Prime initial read so the next `next()` blocks waiting for a wake.
        assert!(matches!(
            sub.next(Instant::now()).unwrap(),
            Some(Item::Idle)
        ));
        // Prove the doorbell was actually armed (not fallback
        // polling) before starting the blocking wait.
        if wake::health().polls != Some(false) {
            eprintln!("no doorbell here (sandbox): skipped");
            assert_eq!(silent.cmd("close"), "ok");
            silent.finish();
            return;
        }

        // Start `sub.next(deadline)` on a background thread FIRST so the watch
        // is genuinely blocked inside its doorbell + safety-look wait BEFORE
        // the held writer appends `held-safety-msg`.
        let initial_safety = wake::health().safety_polls;
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let ev = loop {
                match sub.next(deadline).unwrap() {
                    Some(Item::Event(e)) if e.kind == "mdkg.message.sent" => break e,
                    Some(Item::Event(_)) => continue,
                    other => panic!("safety look did not deliver held WAL append: {other:?}"),
                }
            };
            tx.send(ev).unwrap();
        });
        // Wait until at least one safety-poll wake has ticked while nothing is
        // queued, proving the watcher is actively blocked in its doorbell wait
        // with the 50 ms safety look armed.
        let arm_guard = Instant::now() + Duration::from_secs(10);
        while wake::health().safety_polls <= initial_safety {
            assert!(
                Instant::now() < arm_guard,
                "safety look never ticked while blocked: {:?}",
                wake::health()
            );
            std::thread::yield_now();
        }
        let safety_before = wake::health().safety_polls;
        let rings_before = wake::health().rings;

        // Append E to the held WAL with NO doorbell ring sent.
        assert_eq!(silent.cmd("send_silent held-safety-msg lane-a"), "ok");
        let main_after = std::fs::symlink_metadata(&fx.store).unwrap();
        assert_eq!(
            main_before.len(),
            main_after.len(),
            "held WAL append left main file length unchanged"
        );

        let ev = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        watcher.join().unwrap();
        assert_eq!(ev.data["message"]["messageId"], "held-safety-msg");
        assert_eq!(
            wake::health().polls,
            Some(false),
            "doorbell must remain armed (not fallback polling): {:?}",
            wake::health()
        );
        // `send_silent` only runs after `safety_polls > initial_safety`, so the
        // pre-wait look could not see `held-safety-msg`; either the in-flight
        // `safety_before` look or a subsequent safety look delivered it.
        assert!(
            wake::health().safety_polls >= safety_before
                && wake::health().safety_polls > initial_safety,
            "configured safety look must have fired to deliver the unrung append: {:?}",
            wake::health()
        );
        assert_eq!(
            wake::health().rings,
            rings_before,
            "no doorbell ring arrived from the silent held writer: {:?}",
            wake::health()
        );
        assert_eq!(sides(&fx.store), (true, true));
        assert_eq!(silent.cmd("close"), "ok");
        silent.finish();
    });
}

/// §6 & F7: a half-pair (`-wal` without `-shm`) causes the open to wait,
/// creating no `-shm`, and attaches `store.read_would_create` at Info ONCE
/// per watch once a writer makes the store readable.
#[test]
fn k8_half_pair_notes_once_per_watch() {
    run_isolated("k8_half_pair_notes_once_per_watch", || {
        let fx = Fixture::new("half-pair-note");
        {
            let mut w = mdkg_coord_sqlite::Store::open(&fx.store, 1000).unwrap();
            send_msg(&mut w, "seed", "lane-a");
        }
        assert_eq!(sides(&fx.store), (false, false));
        // Create an empty `-wal` with no `-shm` (a killed writer's half pair).
        std::fs::write(side(&fx.store, "-wal"), b"").unwrap();
        assert_eq!(sides(&fx.store), (true, false));

        let mut child = ChildWriter::spawn("k8_half_pair_notes_once_per_watch", &fx.store);
        mdkg_coord_sqlite::forbid_store_writes();

        let root_clone = fx.root.clone();
        let opener = std::thread::spawn(move || {
            open_with_options(
                &root_clone,
                options_with_safety(Some(Duration::from_millis(50))),
                CallInputs::default(),
                request(),
            )
        });
        let guard = Instant::now() + Duration::from_secs(10);
        while wake::health().polls.is_none() {
            assert!(Instant::now() < guard, "open never armed waiter");
            std::thread::yield_now();
        }
        // Still no `-shm` created while waiting on the half pair.
        assert_eq!(sides(&fx.store), (true, false));

        // A writer opens and closes cleanly, resolving the half pair and ringing.
        assert_eq!(child.cmd("open"), "ok");
        assert_eq!(child.cmd("close"), "ok");
        child.finish();

        let mut sub = opener.join().unwrap().unwrap();
        let notes = sub.take_notes();
        let half_notes = notes
            .iter()
            .filter(|n| {
                n.code == Code::StoreReadWouldCreate && n.severity == mdkg_format::Severity::Info
            })
            .count();
        assert_eq!(
            half_notes, 1,
            "half-pair Info note must appear once per watch: {notes:?}"
        );
    });
}
