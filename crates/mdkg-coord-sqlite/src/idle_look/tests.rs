//! The idle-WAL look at its barriers (`docs/design/k8-idle-wal-watch.md`).

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command as ProcessCommand, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mdkg_coord::{Command, Mode, Scope};

use super::trace::{self, Op, Point};
use super::*;
use crate::events::{Checkpoints, Page, ReadError, Reader};
use crate::{Upgrade, forbid_store_writes, take_side_files_created, without_store_writes};

const GRAPH: &str = "0192f3a4-0000-7000-8000-000000000c01";
const CHILD_STEP: &str = "MDKG_TEST_K8_CHILD_STEP";
const ISOLATED_STATS: &str = "MDKG_TEST_K8_CLOSE_RING_ISOLATED";

struct Fixture(PathBuf);

impl Fixture {
    /// A store with `events` claims written, every connection closed: an
    /// idle WAL (no -wal, no -shm).
    fn idle(events: usize) -> Self {
        let dir = std::env::temp_dir().join(format!("mdkg-k8-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        let f = Self(dir);
        f.write(events);
        assert_eq!(f.sides(), [false, false], "the fixture is idle");
        f
    }
    fn path(&self) -> PathBuf {
        resolve(&self.0.join("coord.sqlite")).unwrap_or_else(|_| self.0.join("coord.sqlite"))
    }
    fn write(&self, events: usize) {
        write_at(&self.0, events);
    }
    fn sides(&self) -> [bool; 2] {
        ["-wal", "-shm"].map(|end| side_path(&self.path(), end).exists())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn write_at(dir: &Path, events: usize) {
    let mut store = Store::open_with(&dir.join("coord.sqlite"), 1000, Upgrade::Allow).unwrap();
    for _ in 0..events {
        claim(&mut store);
    }
}

fn claim(store: &mut Store) {
    store
        .execute(&Command::Claim {
            owner: "a".into(),
            scope: Scope::new(format!("file-{}", mdkg_format::Uuid7::now())),
            mode: Mode::Exclusive,
            now: 0,
            request: None,
            node: None,
            branch: None,
        })
        .unwrap();
}

/// Deterministically advances `path`'s mtime (and kernel ctime) without
/// sleeping or opening a file descriptor in this process.
fn bump_mtime(path: &Path) {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(path).unwrap();
    let times = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec(),
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: meta.mtime() + 2,
            tv_nsec: meta.mtime_nsec(),
        },
    };
    rustix::fs::utimensat(
        rustix::fs::CWD,
        path,
        &times,
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    )
    .unwrap();
}

/// A cross-process child writer synchronized strictly on pipe barriers
/// (zero wall-clock sleeps): responds to `open`, `commit`, `truncate`
/// (`PRAGMA wal_checkpoint(TRUNCATE)`), and `close`.
struct ChildWriter {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl ChildWriter {
    fn spawn(test_name: &str, dir: &Path) -> Self {
        let mut child = ProcessCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--test-threads=1", "--nocapture"])
            .env(CHILD_STEP, dir)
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

    fn step(&mut self, cmd: &str) {
        let reply = self.step_reply(cmd);
        assert!(
            reply.is_empty(),
            "unexpected payload for `{cmd}`: {reply:?}"
        );
    }

    fn step_reply(&mut self, cmd: &str) -> String {
        writeln!(self.stdin, "{cmd}").unwrap();
        self.stdin.flush().unwrap();
        let exact = format!("ok:{cmd}");
        let prefix = format!("ok:{cmd}:");
        loop {
            let mut ack = String::new();
            let n = self.stdout.read_line(&mut ack).unwrap();
            assert!(n > 0, "child exited before acking `{cmd}`");
            if let Some((_, rest)) = ack.trim().split_once("@k8:") {
                if rest == exact {
                    return String::new();
                }
                if let Some(payload) = rest.strip_prefix(&prefix) {
                    return payload.to_owned();
                }
                panic!("unexpected child ack for `{cmd}`: {rest:?}");
            }
        }
    }

    /// Sends `cmd` without waiting for its ack ([`ChildWriter::expect`]).
    fn send(&mut self, cmd: &str) {
        writeln!(self.stdin, "{cmd}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Waits for the child's next line, which must be `@k8:{line}`.
    fn expect(&mut self, line: &str) {
        loop {
            let mut ack = String::new();
            let n = self.stdout.read_line(&mut ack).unwrap();
            assert!(n > 0, "child exited before `{line}`");
            if let Some((_, rest)) = ack.trim().split_once("@k8:") {
                assert_eq!(rest, line, "the child's next line");
                return;
            }
        }
    }

    fn finish(mut self) {
        drop(self.stdin);
        assert!(self.child.wait().unwrap().success());
    }
}

/// Child-process driver for [`ChildWriter`]. Returns `true` if this process
/// ran as the child driver (and exited).
fn run_child_if_requested() -> bool {
    let Some(dir) = std::env::var_os(CHILD_STEP) else {
        return false;
    };
    let dir = PathBuf::from(dir);
    let path = dir.join("coord.sqlite");
    let mut store: Option<Store> = None;
    let mut rollback: Option<Connection> = None;
    /// Says once that the commit met the probe's SHARED lock: it holds
    /// PENDING now, and RESERVED, and waits.
    fn pending(tries: i32) -> bool {
        if tries == 0 {
            let mut out = std::io::stdout();
            writeln!(out, "@k8:pending").unwrap();
            out.flush().unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
        tries < 4000
    }
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let cmd = line.unwrap();
        let payload = match cmd.trim() {
            "open" => {
                store = Some(Store::open_with(&path, 1000, Upgrade::Allow).unwrap());
                None
            }
            "commit" => {
                claim(store.as_mut().expect("opened"));
                None
            }
            "truncate" => {
                let wal = side_path(&path, "-wal");
                let wal_before = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
                let ckpt = Connection::open(&path).unwrap();
                ckpt.busy_timeout(Duration::from_secs(5)).unwrap();
                let (busy, log, checkpointed): (i64, i64, i64) = ckpt
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .unwrap();
                let wal_after = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(u64::MAX);
                Some(format!(
                    "{busy},{log},{checkpointed},{wal_before},{wal_after}"
                ))
            }
            "close" => {
                store = None;
                None
            }
            // A rollback-mode writer holding RESERVED, its journal written.
            "begin-rollback" => {
                let conn = Connection::open(&path).unwrap();
                conn.busy_handler(Some(pending)).unwrap();
                conn.execute_batch(
                    "BEGIN IMMEDIATE; INSERT INTO meta (key, value) VALUES ('b3-pending', '1');",
                )
                .unwrap();
                rollback = Some(conn);
                None
            }
            "commit-rollback" => {
                rollback
                    .take()
                    .expect("begun")
                    .execute_batch("COMMIT;")
                    .unwrap();
                None
            }
            // Whether this process can take EXCLUSIVE on `dir/<name>` at once.
            exclusive if exclusive.starts_with("exclusive:") => {
                let name = exclusive.trim_start_matches("exclusive:");
                let conn = Connection::open(dir.join(name)).unwrap();
                conn.busy_timeout(Duration::ZERO).unwrap();
                let held = match conn.execute_batch("BEGIN EXCLUSIVE;") {
                    Ok(()) => {
                        conn.execute_batch("ROLLBACK;").unwrap();
                        "free"
                    }
                    Err(rusqlite::Error::SqliteFailure(e, _))
                        if e.code == rusqlite::ErrorCode::DatabaseBusy =>
                    {
                        "busy"
                    }
                    Err(e) => panic!("{e}"),
                };
                Some(held.to_owned())
            }
            other => panic!("unknown child step: {other}"),
        };
        match payload {
            Some(p) => writeln!(stdout, "@k8:ok:{}:{p}", cmd.trim()).unwrap(),
            None => writeln!(stdout, "@k8:ok:{}", cmd.trim()).unwrap(),
        }
        stdout.flush().unwrap();
    }
    drop(store);
    std::process::exit(0);
}

fn open(path: &Path, after: Option<&str>) -> Looked<Reader> {
    look(path, |conn| {
        Reader::open_on(conn, path, GRAPH, after, Checkpoints::none())
    })
    .unwrap()
}

fn poll(path: &Path, reader: &mut Reader, limit: usize) -> Looked<Page> {
    let mut staged = reader.clone();
    let looked = look(path, |conn| staged.poll_on(conn, limit)).unwrap();
    if matches!(looked, Looked::Admitted(..)) {
        *reader = staged;
    }
    looked
}

/// What a look found, without what it read.
fn shape<T>(looked: Looked<T>) -> Looked<()> {
    match looked {
        Looked::Admitted(_, branch) => Looked::Admitted((), branch),
        Looked::Discarded { sides } => Looked::Discarded { sides },
        Looked::Busy => Looked::Busy,
        Looked::HalfPair(side) => Looked::HalfPair(side),
    }
}

fn admitted<T: std::fmt::Debug>(looked: Looked<T>) -> T {
    match looked {
        Looked::Admitted(found, _) => found,
        other => panic!("not admitted: {other:?}"),
    }
}

/// Every event's cursor from the start through the plain reader, before
/// the thread forbids store writes: what the looks must give. That read
/// may make the side files, so a writable open's close settles the store
/// idle again.
fn plain(path: &Path) -> Vec<String> {
    let mut reader = Reader::open_with(path, GRAPH, Some("start"), Checkpoints::none()).unwrap();
    let mut cursors = Vec::new();
    loop {
        let page = reader.poll(1000).unwrap();
        cursors.extend(page.events.iter().map(|e| e.cursor.clone()));
        if !page.more {
            break;
        }
    }
    drop(reader);
    drop(Store::open_with(path, 1000, Upgrade::Allow).unwrap());
    cursors
}

/// Every event after `from` through admitted looks, `limit` a page.
fn all_after(path: &Path, from: Option<&str>, limit: usize) -> Vec<String> {
    let mut reader = admitted(open(path, from));
    let mut seqs = Vec::new();
    loop {
        let page = admitted(poll(path, &mut reader, limit));
        seqs.extend(page.events.iter().map(|e| e.cursor.clone()));
        if !page.more {
            return seqs;
        }
    }
}

/// Positive controls prove the tracing VFS detects both read marks
/// (`Op::ShmExclusive`, on a scoped strict read of a
/// live store) AND file creation (`Op::Created`, on a scoped strict read in
/// the last-writer window) before the process forbids store writes. Under
/// process-wide `forbid_store_writes`, the trace records nothing across idle
/// looks, a backlog of > 2 pages, and a strict look against a live child
/// writer synchronized on pipe barriers (zero sleeps).
#[test]
fn k8_idle_watch_writes_nothing() {
    if run_child_if_requested() {
        return;
    }
    let test_name = "idle_look::tests::k8_idle_watch_writes_nothing";

    // Positive control 1: a scoped strict read (`without_store_writes`) on a
    // live WAL store held by another process takes a `-shm` read mark
    // (`Op::ShmExclusive`).
    let ctrl_live = Fixture::idle(1);
    let mut ctrl_child = ChildWriter::spawn(test_name, &ctrl_live.0);
    ctrl_child.step("open");
    ctrl_child.step("commit");
    assert_eq!(ctrl_live.sides(), [true, true]);
    let (res, ops) = trace::recorded(|| {
        without_store_writes(|| Store::open_read_only(&ctrl_live.path()).unwrap().unwrap())
    });
    drop(res);
    assert!(
        ops.iter().any(|op| matches!(op, Op::ShmExclusive)),
        "scoped strict read control must record a read mark: {ops:?}"
    );
    ctrl_child.step("close");
    ctrl_child.finish();

    // Positive control 2: a scoped strict read in the last-writer window
    // (child closes at `BETWEEN_CHECK_AND_OPEN`) records `-wal` creation or a
    // read mark.
    let ctrl_race = Fixture::idle(1);
    let mut race_child = ChildWriter::spawn(test_name, &ctrl_race.0);
    race_child.step("open");
    race_child.step("commit");
    crate::store::on_between_check_and_open(move || {
        race_child.step("close");
        race_child.finish();
    });
    let (_res, race_ops) =
        trace::recorded(|| without_store_writes(|| Store::open_read_only(&ctrl_race.path())));
    let _ = take_side_files_created();
    assert!(
        race_ops
            .iter()
            .any(|op| matches!(op, Op::Created(_) | Op::ShmExclusive)),
        "last-writer control must record side creation or read mark: {race_ops:?}"
    );

    // Negative cases: process-wide forbid (`--read-only`).
    let f = Fixture::idle(5);
    let path = f.path();
    let bytes = std::fs::read(&path).unwrap();
    let expected = plain(&path);
    assert!(expected.len() > 4, "more than two pages of two");
    forbid_store_writes();

    let (seqs, ops) = trace::recorded(|| all_after(&path, Some("start"), 2));
    assert_eq!(
        seqs, expected,
        "the backlog, page by page, as the plain reader gives it"
    );
    assert_eq!(ops, [], "the idle looks wrote nothing");
    assert_eq!(f.sides(), [false, false]);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    // A writer in another process holds the store open (pipe-synchronized):
    // the look is strict, and with `readonly_shm=1` not even a read mark is
    // written.
    let mut child = ChildWriter::spawn(test_name, &f.0);
    child.step("open");
    child.step("commit");
    assert_eq!(f.sides(), [true, true]);
    let (seqs, ops) = trace::recorded(|| all_after(&path, Some("start"), 2));
    assert_eq!(seqs.len(), expected.len() + 1, "the holder's claim too");
    assert_eq!(seqs[..expected.len()], expected[..]);
    assert_eq!(ops, [], "the strict look wrote nothing");
    child.step("close");
    child.finish();
    assert!(take_side_files_created().is_empty());
}

/// A thread holding a writable store, with one more claim written, until
/// told to close it.
fn holder(path: &Path) -> (std::thread::JoinHandle<()>, mpsc::Sender<()>) {
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready) = mpsc::channel();
    let path = path.to_path_buf();
    let thread = std::thread::spawn(move || {
        let mut store = Store::open_with(&path, 1000, Upgrade::Allow).unwrap();
        claim(&mut store);
        ready_tx.send(()).unwrap();
        rx.recv().unwrap();
        drop(store);
    });
    ready.recv().unwrap();
    (thread, tx)
}

/// With a live writer (both side files there), the strict branch runs
/// its probe under the gate the look already holds, instead of refusing
/// itself with BUSY.
#[test]
fn k8_strict_branch_under_held_gate() {
    let f = Fixture::idle(1);
    let (held, release) = holder(&f.0.join("coord.sqlite"));
    let expected = plain(&f.path());
    forbid_store_writes();
    let reader = admitted(open(&f.path(), Some("start")));
    assert!(reader.cursor().is_none());
    assert_eq!(all_after(&f.path(), Some("start"), 10), expected);
    release.send(()).unwrap();
    held.join().unwrap();
}

/// The last-writer race: a cross-process last writer closes RIGHT
/// BETWEEN the strict side check and SQLite's open (`BETWEEN_CHECK_AND_OPEN`).
/// Because the look holds SQLite's SHARED lock across that window, the close
/// cannot take EXCLUSIVE, the side files stay, the strict open reads them,
/// and the watcher makes no file.
#[test]
fn k8_strict_branch_holds_last_writer() {
    if run_child_if_requested() {
        return;
    }
    let test_name = "idle_look::tests::k8_strict_branch_holds_last_writer";
    let f = Fixture::idle(1);
    let mut child = ChildWriter::spawn(test_name, &f.0);
    child.step("open");
    child.step("commit");
    assert_eq!(f.sides(), [true, true]);
    forbid_store_writes();

    crate::store::on_between_check_and_open(move || {
        child.step("close");
        child.finish();
    });
    let (looked, ops) = trace::recorded(|| open(&f.path(), Some("start")));
    assert!(
        matches!(looked, Looked::Admitted(_, Branch::Strict)),
        "{looked:?}"
    );
    assert_eq!(ops, [], "nothing written or created by the watcher");
    assert_eq!(f.sides(), [true, true], "the close kept its WAL");
    assert!(take_side_files_created().is_empty());
}

/// While the idle read transaction is open, a child writer opens, commits,
/// runs `PRAGMA wal_checkpoint(TRUNCATE)`, and closes on pipe barriers. Its close
/// can't take EXCLUSIVE to unlink the -wal, so the look is discarded and the
/// next look (strict) delivers every event once with exact cursors. A
/// deterministic in-place stat change (zero sleep) discards too.
#[test]
fn k8_torn_read_excluded() {
    if run_child_if_requested() {
        return;
    }
    let test_name = "idle_look::tests::k8_torn_read_excluded";
    let f = Fixture::idle(2);
    let path = f.path();
    let before = plain(&path);
    let g = Fixture::idle(1);
    let gpath = g.path();
    let g_expected = plain(&gpath);
    forbid_store_writes();

    let mut reader = admitted(open(&path, Some("start")));
    let dir = f.0.clone();
    let mut staged = reader.clone();
    // Run the full child writer lifecycle (open -> commit -> TRUNCATE
    // checkpoint -> close) INSIDE the read callback while a read transaction
    // is actively open on the immutable connection.
    let first = look(&path, |conn| {
        let tx = conn.unchecked_transaction().map_err(StoreError::from)?;
        let _head_before: i64 = tx
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
            .map_err(StoreError::from)?;
        let mut child = ChildWriter::spawn(test_name, &dir);
        child.step("open");
        child.step("commit");
        let ckpt = child.step_reply("truncate");
        let parts: Vec<i64> = ckpt.split(',').map(|s| s.parse::<i64>().unwrap()).collect();
        assert_eq!(parts.len(), 5, "unexpected checkpoint reply: {ckpt:?}");
        let (busy, log, checkpointed, wal_before, wal_after) =
            (parts[0], parts[1], parts[2], parts[3], parts[4]);
        // Per SQLite's `sqlite3_wal_checkpoint_v2` contract, a successful
        // `TRUNCATE` checkpoint copies every WAL frame into the main db,
        // truncates `-wal` to 0 bytes, and returns `(0, 0, 0)`.
        assert!(
            wal_before > 0,
            "commit must have written frames to -wal before truncate: {ckpt}"
        );
        assert_eq!(
            (busy, log, checkpointed),
            (0, 0, 0),
            "TRUNCATE checkpoint must succeed and reset log counts to (0, 0, 0): {ckpt}"
        );
        assert_eq!(
            wal_after, 0,
            "TRUNCATE checkpoint must truncate -wal to zero bytes while our idle read is open: {ckpt}"
        );
        child.step("close");
        child.finish();
        tx.finish().map_err(StoreError::from)?;
        staged.poll_on(conn, 10)
    })
    .unwrap();
    assert_eq!(shape(first), Looked::Discarded { sides: true });
    assert_eq!(f.sides(), [true, true], "the child's close kept its WAL");

    let page = admitted(poll(&path, &mut reader, 100));
    let cursors: Vec<_> = page.events.iter().map(|e| e.cursor.clone()).collect();
    assert_eq!(
        cursors.len(),
        before.len() + 1,
        "the old events and the child's, once"
    );
    assert_eq!(cursors[..before.len()], before[..]);

    // Outside SQLite: deterministic stat change (utimensat, zero sleep).
    let mut reader = admitted(open(&gpath, Some("start")));
    let at = gpath.clone();
    trace::on(Point::Read, move || bump_mtime(&at));
    assert_eq!(
        shape(poll(&gpath, &mut reader, 10)),
        Looked::Discarded { sides: false }
    );
    let page = admitted(poll(&gpath, &mut reader, 100));
    let got: Vec<_> = page.events.iter().map(|e| e.cursor.clone()).collect();
    assert_eq!(got, g_expected);
}

/// A store renamed over the path while the look holds its lock is seen
/// through SQLite's own handle, and the look is discarded.
#[test]
fn k8_moved_store_discards() {
    let f = Fixture::idle(1);
    let path = f.path();
    let copy = f.0.join("copy.sqlite");
    std::fs::copy(&path, &copy).unwrap();
    forbid_store_writes();
    let (from, to) = (copy.clone(), path.clone());
    trace::on(Point::Locked, move || std::fs::rename(&from, &to).unwrap());
    assert_eq!(
        shape(open(&path, Some("start"))),
        Looked::Discarded { sides: false }
    );
    admitted(open(&path, Some("start")));
}

/// If the store is replaced between `with_source_gate_held`
/// and `open_immutable`, the gate is on the old inode while `header` opened
/// the new one; the look binds gate to handle and discards instead of reading
/// without the new inode's gate.
#[test]
fn k8_gate_mismatch_discards_look() {
    let f = Fixture::idle(1);
    let path = f.path();
    let copy = f.0.join("replacement.sqlite");
    std::fs::copy(&path, &copy).unwrap();
    forbid_store_writes();
    let (from, to) = (copy.clone(), path.clone());
    trace::on(Point::BeforeOpen, move || {
        std::fs::rename(&from, &to).unwrap();
    });
    assert_eq!(
        shape(open(&path, Some("start"))),
        Looked::Discarded { sides: false }
    );
    // The next look acquires the gate on the replacement inode and succeeds.
    assert!(matches!(
        open(&path, Some("start")),
        Looked::Admitted(_, Branch::Idle)
    ));
}

/// On the strict branch, replacing the store either right
/// before SQLite's open (`BETWEEN_CHECK_AND_OPEN`) or during the strict read
/// discards the look, never reads the unlocked replacement, and never creates
/// a `-wal` or `-shm` on an idle replacement.
#[test]
fn k8_strict_branch_discards_replacement_without_creating_sides() {
    if run_child_if_requested() {
        return;
    }
    let test_name =
        "idle_look::tests::k8_strict_branch_discards_replacement_without_creating_sides";

    // Case A: store replaced with an IDLE replacement right between strict
    // side check and SQLite open. SQLite must NOT run its first read or
    // create any side file on the replacement.
    let f = Fixture::idle(1);
    let replacement = Fixture::idle(2);
    let rep_copy = f.0.join("rep-idle.sqlite");
    std::fs::copy(replacement.path(), &rep_copy).unwrap();
    let g = Fixture::idle(1);
    let rep2 = g.0.join("rep2.sqlite");
    std::fs::copy(g.path(), &rep2).unwrap();
    let h = Fixture::idle(1);
    let rep3 = h.0.join("rep3.sqlite");
    std::fs::copy(replacement.path(), &rep3).unwrap();
    let mut child = ChildWriter::spawn(test_name, &f.0);
    child.step("open");
    child.step("commit");
    assert_eq!(f.sides(), [true, true]);
    forbid_store_writes();

    let path = f.path();
    let (from, to) = (rep_copy.clone(), path.clone());
    crate::store::on_between_check_and_open(move || {
        std::fs::rename(&from, &to).unwrap();
        let _ = std::fs::remove_file(side_path(&to, "-wal"));
        let _ = std::fs::remove_file(side_path(&to, "-shm"));
    });
    let (looked, ops) = trace::recorded(|| open(&path, Some("start")));
    assert_eq!(shape(looked), Looked::Discarded { sides: false });
    assert_eq!(
        ops,
        [],
        "no side file or write may happen on the unlocked replacement"
    );
    assert_eq!(f.sides(), [false, false], "replacement stayed idle");
    assert!(take_side_files_created().is_empty());
    child.step("close");
    child.finish();

    // Case B: store replaced during the strict read itself (checked at
    // post-read `StrictRead`). The look must discard rather than admit.
    let mut child2 = ChildWriter::spawn(test_name, &g.0);
    child2.step("open");
    child2.step("commit");
    assert_eq!(g.sides(), [true, true]);
    let gpath = g.path();
    let (from2, to2) = (rep2.clone(), gpath.clone());
    trace::on(Point::StrictRead, move || {
        std::fs::rename(&from2, &to2).unwrap();
    });
    let looked = open(&gpath, Some("start"));
    assert_eq!(shape(looked), Looked::Discarded { sides: true });
    child2.step("close");
    child2.finish();

    // Case C: store replaced with an IDLE replacement AFTER
    // SQLite's open + initial movement check + durable_settings, right before
    // the pre-read movement check and first SQL read (`Point::BeforeFirstRead`).
    // The pre-read movement check discards the connection before SQLite runs
    // `PRAGMA schema_version` or opens `-wal` by pathname, creating no side file.
    let mut child3 = ChildWriter::spawn(test_name, &h.0);
    child3.step("open");
    child3.step("commit");
    assert_eq!(h.sides(), [true, true]);
    let hpath = h.path();
    let (from3, to3) = (rep3.clone(), hpath.clone());
    trace::on(Point::BeforeFirstRead, move || {
        std::fs::rename(&from3, &to3).unwrap();
        let _ = std::fs::remove_file(side_path(&to3, "-wal"));
        let _ = std::fs::remove_file(side_path(&to3, "-shm"));
    });
    let (looked, ops) = trace::recorded(|| open(&hpath, Some("start")));
    assert_eq!(shape(looked), Looked::Discarded { sides: false });
    assert_eq!(
        ops,
        [],
        "pre-read replacement must not let SQLite open/create -wal on the replacement"
    );
    assert_eq!(h.sides(), [false, false], "replacement stayed idle");
    assert!(take_side_files_created().is_empty());
    child3.step("close");
    child3.finish();
}

/// `idle_look::look` refuses to run unless
/// process-wide `forbid_store_writes()` is active (isolated child so parallel
/// tests that enable process-wide forbid cannot mask the check).
#[test]
fn k8_look_refuses_without_process_forbid() {
    const ISOLATED: &str = "MDKG_TEST_K8_NO_FORBID";
    if std::env::var_os(ISOLATED).is_none() {
        let out = ProcessCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "idle_look::tests::k8_look_refuses_without_process_forbid",
                "--test-threads=1",
            ])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "isolated no-forbid test failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        return;
    }

    let f = Fixture::idle(1);
    let path = f.path();
    assert!(!crate::store::process_forbids_store_writes());
    let failed = look(&path, |conn| {
        Reader::open_on(conn, &path, GRAPH, None, Checkpoints::none())
    })
    .unwrap_err();
    assert!(!failed.idle);
    assert!(
        matches!(failed.error, ReadError::Store(StoreError::Log(_))),
        "look without process-wide forbid must fail closed: {:?}",
        failed.error
    );
    assert_eq!(f.sides(), [false, false]);
}

/// An idle look whose store is unlinked during the read must
/// discard (`Looked::Discarded`) rather than surfacing `state()`'s `ENOENT`
/// as an I/O error; the subsequent look sees `ReadAbsent`.
#[test]
fn k8_idle_move_to_enoent_discards() {
    let f = Fixture::idle(1);
    let path = f.path();
    forbid_store_writes();
    let gone = path.clone();
    trace::on(Point::Read, move || {
        std::fs::remove_file(&gone).unwrap();
    });
    assert_eq!(
        shape(open(&path, Some("start"))),
        Looked::Discarded { sides: false }
    );
    let failed = look(&path, |conn| {
        Reader::open_on(conn, &path, GRAPH, Some("start"), Checkpoints::none())
    })
    .unwrap_err();
    assert!(
        matches!(failed.error, ReadError::Store(StoreError::ReadAbsent)),
        "{:?}",
        failed.error
    );
}

/// The immutable idle branch shares `Store::open_read_only`'s
/// upgrade check (`upgrade_of` / mail schema) and routing fence (`managed::fence`).
#[test]
fn k8_idle_look_checks_upgrade_and_routing_fence() {
    // 1. Current coordinator schema (9) with older mail schema (4) on an idle
    // store: immutable branch must return `ReadUpgradeRequired`, matching the
    // strict branch.
    let older_mail = Fixture::idle(1);
    {
        let conn = Connection::open(older_mail.path()).unwrap();
        conn.execute("UPDATE meta SET value = '4' WHERE key = 'msg_schema'", [])
            .unwrap();
    }
    assert_eq!(older_mail.sides(), [false, false]);

    // 2. Store routed away via `config.local.json`: must return `Routed`
    // before opening the SQLite file.
    let routed = Fixture::idle(1);
    std::fs::write(
        routed.0.join(crate::managed::LOCAL_CONFIG),
        r#"{"reach": {"g": {"host": "hub", "root": "/g", "transport": ["x"]}}}"#,
    )
    .unwrap();
    assert_eq!(routed.sides(), [false, false]);

    forbid_store_writes();

    let failed = look(&older_mail.path(), |conn| {
        Reader::open_on(conn, &older_mail.path(), GRAPH, None, Checkpoints::none())
    })
    .unwrap_err();
    assert!(
        matches!(
            failed.error,
            ReadError::Store(StoreError::ReadUpgradeRequired { .. })
        ),
        "idle branch must refuse older mail schema: {:?}",
        failed.error
    );
    assert_eq!(older_mail.sides(), [false, false]);

    let (routed_res, ops) = trace::recorded(|| {
        look(&routed.path(), |conn| {
            Reader::open_on(conn, &routed.path(), GRAPH, None, Checkpoints::none())
        })
    });
    let failed = routed_res.unwrap_err();
    assert!(!failed.idle);
    assert!(
        matches!(failed.error, ReadError::Store(StoreError::Routed)),
        "idle look must enforce managed routing fence: {:?}",
        failed.error
    );
    assert_eq!(ops, [], "routed store must never be opened");
    assert_eq!(routed.sides(), [false, false]);
}

/// `check_supported` must not turn `ENOENT` on a local absent
/// store or dangling symlink into `SupportError::Unsupported`; `resolve` must
/// preserve `ReadAbsent` and unreachable-link repair guidance.
#[test]
fn k8_absent_and_dangling_local_store_preserve_path_errors() {
    let dir = std::env::temp_dir().join(format!("mdkg-k8-f3-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let missing = dir.join("coord.sqlite");
    let leaf_link = dir.join("leaf.sqlite");
    std::os::unix::fs::symlink(dir.join("nowhere"), &leaf_link).unwrap();
    let parent_link_dir = dir.join("dangling-dir");
    std::os::unix::fs::symlink(dir.join("nowhere-dir"), &parent_link_dir).unwrap();
    let parent_link_store = parent_link_dir.join("coord.sqlite");

    forbid_store_writes();

    assert!(check_supported(&missing).is_ok());
    assert!(matches!(resolve(&missing), Err(StoreError::ReadAbsent)));

    for link in [&leaf_link, &parent_link_store] {
        assert!(
            check_supported(link).is_ok(),
            "dangling link on local fs must not report unsupported fs: {}",
            link.display()
        );
        let err = resolve(link).unwrap_err();
        assert!(
            matches!(err, StoreError::Io(_)) && err.to_string().contains("restore its target"),
            "dangling link must preserve repair guidance: {err:?}"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// A half pair, either way, is waited out, and nothing is created.
#[test]
fn k8_half_pair_both_directions() {
    let fixtures = [Fixture::idle(1), Fixture::idle(1)];
    forbid_store_writes();
    for (f, (made, missing)) in fixtures.iter().zip([("-wal", "-shm"), ("-shm", "-wal")]) {
        std::fs::write(side_path(&f.path(), made), b"").unwrap();
        let (looked, ops) = trace::recorded(|| open(&f.path(), None));
        assert_eq!(shape(looked), Looked::HalfPair(missing), "{made}");
        assert!(
            !side_path(&f.path(), missing).exists(),
            "{missing} was made"
        );
        assert_eq!(ops, [], "{made}: trace must be empty");
    }
    assert!(take_side_files_created().is_empty());
}

/// A -journal beside an idle WAL store goes to the strict branch and its
/// recovery refusal: the immutable read would ignore it. Trace is empty.
#[test]
fn k8_journal_goes_strict() {
    let f = Fixture::idle(1);
    std::fs::write(side_path(&f.path(), "-journal"), b"x").unwrap();
    forbid_store_writes();
    let (res, ops) = trace::recorded(|| {
        look(&f.path(), |conn| {
            Reader::open_on(conn, &f.path(), GRAPH, None, Checkpoints::none())
        })
    });
    let failed = res.unwrap_err();
    assert!(!failed.idle);
    assert!(
        matches!(
            failed.error,
            ReadError::Store(StoreError::ReadRecoveryRequired(_))
        ),
        "{:?}",
        failed.error
    );
    assert_eq!(ops, [], "journal refusal must write nothing");
    assert_eq!(f.sides(), [false, false]);
}

/// A capture's hold of the gate, or a writer's EXCLUSIVE lock, makes a
/// busy look that reads nothing and waits.
#[test]
fn k8_busy_look_waits() {
    let f = Fixture::idle(1);
    let path = f.path();
    let exclusive = rusqlite::Connection::open(&path).unwrap();
    exclusive
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
        .unwrap();
    forbid_store_writes();
    assert_eq!(shape(open(&path, None)), Looked::Busy);
    exclusive.execute_batch("COMMIT").unwrap();
    drop(exclusive);
    let (tx, rx) = mpsc::channel();
    let (go_tx, go) = mpsc::channel::<()>();
    let gated = path.clone();
    let holder = std::thread::spawn(move || {
        crate::snapshot::with_source_gate_held(&gated, |_| {
            tx.send(()).unwrap();
            go.recv().unwrap();
        })
        .unwrap();
    });
    rx.recv().unwrap();
    assert_eq!(shape(open(&path, None)), Looked::Busy);
    go_tx.send(()).unwrap();
    holder.join().unwrap();
}

/// Identity is the cursor, checked in every look: a store renamed over the
/// path with the same chain reads on; an in-place restore/rollback or forked
/// copy (same seq, different hash) is a reset; another store recreated at the
/// same path (including on a reused inode) is foreign. No side file is made.
#[test]
fn k8_replacement_and_reuse() {
    use crate::events::CursorProblem;
    let f = Fixture::idle(1);
    let path = f.path();
    let older = f.0.join("older.sqlite");
    std::fs::copy(&path, &older).unwrap();
    // Make a forked copy with the same seq count as `f` after +2 claims, but
    // a different event hash at that seq.
    let forked = f.0.join("forked.sqlite");
    std::fs::copy(&path, &forked).unwrap();
    {
        let mut s = Store::open_with(&forked, 1000, Upgrade::Allow).unwrap();
        claim(&mut s);
        claim(&mut s);
    }
    f.write(2);
    let same = f.0.join("same.sqlite");
    std::fs::copy(&path, &same).unwrap();
    let other = Fixture::idle(1);
    let at_head = plain(&path).last().cloned();
    forbid_store_writes();
    let cursor = |failed: Failed<ReadError>| match failed.error {
        ReadError::Cursor { problem, .. } if failed.idle => problem,
        other => panic!("not a stable cursor failure: {other:?}"),
    };

    let mut reader = admitted(open(&path, at_head.as_deref()));
    std::fs::rename(&same, &path).unwrap();
    let page = admitted(poll(&path, &mut reader, 10));
    assert!(page.events.is_empty(), "the same chain, nothing new");

    // In-place rollback behind the cursor -> Reset.
    std::fs::rename(&older, &path).unwrap();
    let mut staged = reader.clone();
    let failed = look(&path, |conn| staged.poll_on(conn, 10)).unwrap_err();
    assert!(matches!(cursor(failed), CursorProblem::Reset));

    // Forked copy at the same seq with a different hash -> Reset.
    std::fs::rename(&forked, &path).unwrap();
    let mut staged = reader.clone();
    let failed = look(&path, |conn| staged.poll_on(conn, 10)).unwrap_err();
    assert!(matches!(cursor(failed), CursorProblem::Reset));

    // Recreation on the same path (unlink then copy, where filesystems reuse
    // freed inodes; even overwriting the SAME inode in place with another
    // store's bytes forces exact inode reuse!) -> Foreign.
    let other_bytes = std::fs::read(other.path()).unwrap();
    std::fs::write(&path, &other_bytes).unwrap();
    let mut staged = reader.clone();
    let failed = look(&path, |conn| staged.poll_on(conn, 10)).unwrap_err();
    assert!(matches!(cursor(failed), CursorProblem::Foreign));
    assert_eq!(f.sides(), [false, false]);
    assert!(take_side_files_created().is_empty());
}

/// With no doorbell, a writable store's close that left the store
/// idle isn't counted as a commit on its thread (the ring's count never
/// ran for it), and makes no side file.
#[test]
fn k8_close_ring_not_a_commit() {
    let f = Fixture::idle(1);
    let store = Store::open_with(&f.0.join("coord.sqlite"), 1000, Upgrade::Allow).unwrap();
    let before = crate::wake::last_rung_here();
    drop(store);
    assert_eq!(f.sides(), [false, false], "the close left the store idle");
    assert_eq!(
        crate::wake::last_rung_here(),
        before,
        "not counted as a commit"
    );
}

/// An error from a stable idle read is the read's, marked idle; the same
/// error from a read the store changed under (deterministic `utimensat`, zero
/// sleep) is a discard.
#[test]
fn k8_error_only_when_stable() {
    let f = Fixture::idle(1);
    let path = f.path();
    forbid_store_writes();
    let failed = look(&path, |_| Err::<(), _>(StoreError::Log("stable".into()))).unwrap_err();
    assert!(failed.idle);
    let at = path.clone();
    trace::on(Point::Read, move || bump_mtime(&at));
    let looked = look(&path, |_| Err::<(), _>(StoreError::Log("torn".into()))).unwrap();
    assert_eq!(shape(looked), Looked::Discarded { sides: false });
}

/// Isolated in its own process so process-global `wake::stats()` is
/// unaffected by parallel unit tests. A writable store's close that left it
/// idle rings its watchers, not its mail waiters, and isn't counted as a
/// commit.
#[test]
fn k8_close_ring_spares_mail_waiters() {
    if std::env::var_os(ISOLATED_STATS).is_none() {
        let out = ProcessCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "idle_look::tests::k8_close_ring_spares_mail_waiters",
                "--test-threads=1",
            ])
            .env(ISOLATED_STATS, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "isolated close-ring test failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        return;
    }

    use crate::wake::{Waiter, Woke, stats};
    let f = Fixture::idle(1);
    let store_path = f.0.join("coord.sqlite");
    let mut watcher = Waiter::arm_for(&store_path, None);
    let mut mail = Waiter::arm_for(&store_path, Some("b"));
    if watcher.polls() || mail.polls() {
        eprintln!("no doorbell here (sandbox): skipped");
        return;
    }
    let store = Store::open_with(&store_path, 1000, Upgrade::Allow).unwrap();
    // Drain any rings already queued before close (deadline already passed
    // drains immediately without blocking on wall clock).
    let now = Instant::now();
    while watcher.wait(now, None) == Woke::Rung {}
    while mail.wait(now, None) == Woke::Rung {}
    let before = stats();
    drop(store);
    assert_eq!(f.sides(), [false, false], "the close left the store idle");
    // The close ring was sent synchronously during `drop(store)`, so it is
    // already queued on the watcher's socket and absent from the mail waiter's.
    let now = Instant::now();
    assert_eq!(
        watcher.wait(now, None),
        Woke::Rung,
        "the watcher is rung by close"
    );
    assert_ne!(
        mail.wait(now, None),
        Woke::Rung,
        "the mail waiter is spared by close"
    );
    let after = stats();
    assert_eq!(after.commits, before.commits, "not counted as a commit");
    assert_eq!(after.broadcasts, before.broadcasts);
    assert_eq!(after.rung, before.rung);
}

#[test]
fn probe_idle_wal_or_live_retries_when_concurrent_writer_wakes_cold_wal() {
    for torn_err in [false, true] {
        let f = Fixture::idle(1);
        let path = f.path();
        assert_eq!(f.sides(), [false, false], "starts as a cold idle WAL");

        let mut woke_conn: Option<rusqlite::Connection> = None;
        let mut immutable_calls = 0usize;
        let mut live_calls = 0usize;

        let outcome = probe_idle_wal_or_live(
            &path,
            |_, _| {
                immutable_calls += 1;
                // Simulate a concurrent writer waking the same WAL store while
                // the immutable probe is running (creating -wal and -shm on
                // the same DB inode without replacing/moving the file).
                let conn = rusqlite::Connection::open(&path).expect("open live writer");
                let _: i64 = conn
                    .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
                    .expect("wake WAL sidecars");
                assert_eq!(f.sides(), [true, true], "live writer created -wal/-shm");
                woke_conn = Some(conn);
                if torn_err {
                    Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                        Some("simulated torn immutable read".into()),
                    )))
                } else {
                    Ok("immutable")
                }
            },
            |_, _, _| {
                live_calls += 1;
                Ok("live")
            },
        )
        .expect("cold-WAL wakeup must retry onto live branch instead of returning replaced");

        drop(woke_conn);
        assert!(
            matches!(outcome, ProbeOutcome::Handled("live")),
            "torn_err={torn_err}: expected live retry outcome"
        );
        assert_eq!(immutable_calls, 1, "torn_err={torn_err}");
        assert_eq!(live_calls, 1, "torn_err={torn_err}");
    }
}

#[test]
fn probe_waits_for_a_writer_between_its_side_files_and_refuses_a_half_pair_left_behind() {
    // A writer opening the idle store has made its -wal, not yet its -shm.
    let f = Fixture::idle(1);
    let path = f.path();
    std::fs::File::create(side_path(&path, "-wal")).unwrap();
    assert_eq!(f.sides(), [true, false]);
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        let conn = rusqlite::Connection::open(&writer_path).unwrap();
        let _: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        done_rx.recv().ok();
    });
    // Live: read once the writer had both side files.
    let outcome = probe_idle_wal_or_live(&path, |_, _| Ok("immutable"), |_, _, _| Ok("live"))
        .expect("a writer's half pair is waited for, not refused");
    assert!(matches!(outcome, ProbeOutcome::Handled("live")));
    done_tx.send(()).unwrap();
    writer.join().unwrap();

    // One a stopped writer left: still refused, and nothing created.
    let f = Fixture::idle(1);
    let path = f.path();
    std::fs::File::create(side_path(&path, "-wal")).unwrap();
    let started = Instant::now();
    let refused = probe_idle_wal_or_live(&path, |_, _| Ok(()), |_, _, _| Ok(()));
    assert!(
        matches!(refused, Err(StoreError::ReadWouldCreate("-shm"))),
        "{:?}",
        refused.err()
    );
    assert!(started.elapsed() >= HALF_PAIR_WAIT);
    assert_eq!(f.sides(), [true, false]);
}

/// Holds SQLite's EXCLUSIVE lock on the store at `path` from another
/// connection until the returned sender is used or dropped; `then` runs
/// on the holder's thread once it closed its connection.
fn hold_lock(
    path: &Path,
    then: impl FnOnce() + Send + 'static,
) -> (std::thread::JoinHandle<()>, mpsc::Sender<()>) {
    let (locked_tx, locked) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let path = path.to_path_buf();
    let holder = std::thread::spawn(move || {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        locked_tx.send(()).unwrap();
        released.recv().ok();
        conn.execute_batch("COMMIT").unwrap();
        drop(conn);
        then();
    });
    locked.recv().unwrap();
    (holder, release)
}

/// Under the caller's read deadline a probe stops waiting for a
/// held lock, or for the in-process gate another thread holds, by that
/// deadline, and answers busy; one already past looks once.
#[test]
fn a_probe_waits_for_a_held_lock_or_gate_only_to_the_callers_deadline() {
    let f = Fixture::idle(1);
    let path = f.path();
    let probe = |within: Duration| {
        let started = Instant::now();
        let probed = crate::with_read_deadline(Some(started + within), || {
            probe_idle_wal_or_live(&path, |_, _| Ok(()), |_, _, _| Ok(()))
        });
        let took = started.elapsed();
        match probed {
            Err(e) => assert!(e.is_contended(), "{e}"),
            Ok(_) => panic!("read through a held lock"),
        }
        assert!(took >= within, "{took:?}");
        assert!(took < within + Duration::from_millis(500), "{took:?}");
    };
    let (holder, release) = hold_lock(&path, || {});
    probe(Duration::from_millis(300));
    probe(Duration::ZERO);
    drop(release);
    holder.join().unwrap();

    let (held_tx, held) = mpsc::channel();
    let (go_tx, go) = mpsc::channel::<()>();
    let gated = path.clone();
    let holder = std::thread::spawn(move || {
        crate::snapshot::with_source_gate_held(&gated, |_| {
            held_tx.send(()).unwrap();
            go.recv().ok();
        })
        .unwrap();
    });
    held.recv().unwrap();
    probe(Duration::from_millis(300));
    drop(go_tx);
    holder.join().unwrap();
    assert_eq!(f.sides(), [false, false]);
}

/// A half pair first seen after the probe spent its own half-pair
/// wait on contention gets that wait from when it appeared: a writer
/// making its side files then is read, not refused. The writer's steps run
/// while the probe waits between looks, so it sees the held lock, then the
/// half pair, then the pair, and nothing idle between.
#[test]
fn a_half_pair_first_seen_after_contention_is_waited_for_from_then() {
    use std::cell::Cell;
    use std::rc::Rc;
    let f = Fixture::idle(1);
    let path = f.path();
    let wal = side_path(&path, "-wal");
    let (walled_tx, walled) = mpsc::channel::<()>();
    // A writer opening the store: its -wal as the lock goes, ...
    let (holder, release) = hold_lock(&path, move || {
        std::fs::File::create(&wal).unwrap();
        walled_tx.send(()).unwrap();
    });
    let (open_tx, open_rx) = mpsc::channel::<()>();
    let (opened_tx, opened) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let writer_path = path.clone();
    // ... and its -shm once the probe saw the half pair.
    let writer = std::thread::spawn(move || {
        if open_rx.recv().is_err() {
            return;
        }
        let conn = rusqlite::Connection::open(&writer_path).unwrap();
        let _: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        opened_tx.send(()).unwrap();
        done_rx.recv().ok();
    });
    let started = Instant::now();
    trace::on(trace::Point::Contended, move || {
        let held = started + HALF_PAIR_WAIT + Duration::from_millis(300);
        std::thread::sleep(held.saturating_duration_since(Instant::now()));
        drop(release);
        walled.recv().unwrap();
    });
    let saw_half = Rc::new(Cell::new(false));
    let saw = Rc::clone(&saw_half);
    trace::on(trace::Point::HalfPair, move || {
        saw.set(true);
        open_tx.send(()).unwrap();
        opened.recv().unwrap();
    });
    let outcome = probe_idle_wal_or_live(&path, |_, _| Ok("immutable"), |_, _, _| Ok("live"));
    assert!(saw_half.get(), "the probe saw the half pair");
    assert!(
        matches!(outcome, Ok(ProbeOutcome::Handled("live"))),
        "{:?}",
        outcome.err()
    );
    done_tx.send(()).unwrap();
    writer.join().unwrap();
    holder.join().unwrap();
}

/// A listing whose first attempt failed and was discarded (a
/// writer woke the store during it) gives the retry's outcome. Here the
/// writer's checkpoint changed the mail tables' version under the first
/// attempt, which fails, and the store is gone by the retry: an empty
/// listing, never the discarded attempt's error.
#[test]
fn a_discarded_listing_attempts_error_goes_with_it() {
    use std::cell::RefCell;
    use std::rc::Rc;
    let f = Fixture::idle(1);
    let path = f.path();
    let q = crate::mail_list::ListQuery::default();
    assert!(crate::mail_list::read_list(&path, &q).is_ok(), "it lists");
    let writer = Rc::new(RefCell::new(None::<rusqlite::Connection>));
    let (held, woken) = (Rc::clone(&writer), path.clone());
    trace::on(Point::Inspected, move || {
        let conn = rusqlite::Connection::open(&woken).unwrap();
        conn.execute("UPDATE meta SET value = '0' WHERE key = 'msg_schema'", [])
            .unwrap();
        let (busy, log, done): (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!((busy, log), (0, done), "the main file changed");
        *held.borrow_mut() = Some(conn);
    });
    let (held, gone) = (Rc::clone(&writer), path.clone());
    trace::on(Point::Contended, move || {
        drop(held.borrow_mut().take());
        for end in ["", "-wal", "-shm"] {
            std::fs::remove_file(side_path(&gone, end)).ok();
        }
    });
    let listing = crate::mail_list::read_list(&path, &q)
        .expect("the retry's outcome: no store, so an empty listing");
    assert!(listing.messages.is_empty());
    assert!(writer.borrow().is_none(), "the first attempt was discarded");
}

/// A writer that grows the main file and closes, after a
/// probe opened the connection its lock goes through and before it locks,
/// leaves that connection sized for the old file. The read runs on one
/// opened under the lock, so it sees the whole file and the new rows,
/// never `SQLITE_CORRUPT`.
#[test]
fn a_probe_reads_a_store_grown_between_its_open_and_its_lock() {
    let f = Fixture::idle(1);
    let path = f.path();
    let len = |p: &Path| std::fs::metadata(p).unwrap().len();
    let small = len(&path);
    let grown = path.clone();
    trace::on(Point::Opened, move || {
        let conn = rusqlite::Connection::open(&grown).unwrap();
        for i in 0..64 {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                rusqlite::params![format!("flakes-{i}"), "x".repeat(4000)],
            )
            .unwrap();
        }
        drop(conn);
    });
    let rows = Store::with_read_only(&path, |store| {
        Ok(store.conn.query_row(
            "SELECT count(*) FROM meta WHERE key LIKE 'flakes-%'",
            [],
            |r| r.get::<_, i64>(0),
        )?)
    })
    .expect("the grown store reads");
    assert_eq!(rows, Some(64), "with the writer's rows");
    assert!(len(&path) > small, "the writer grew the main file");
    assert_eq!(f.sides(), [false, false], "and closed");
}

/// For a watch, the same writer runs between the
/// look's open and its lock (in another process, since this one forbids
/// store writes), and the first look is admitted.
#[test]
fn a_look_reads_a_store_grown_between_its_open_and_its_lock() {
    if run_child_if_requested() {
        return;
    }
    let test_name = "idle_look::tests::a_look_reads_a_store_grown_between_its_open_and_its_lock";
    let f = Fixture::idle(1);
    let path = f.path();
    let before = plain(&path);
    let small = std::fs::metadata(&path).unwrap().len();
    forbid_store_writes();
    let dir = f.0.clone();
    trace::on(Point::Opened, move || {
        let mut child = ChildWriter::spawn(test_name, &dir);
        child.step("open");
        for _ in 0..200 {
            child.step("commit");
        }
        child.step("close");
        child.finish();
    });
    let mut reader = admitted(open(&path, Some("start")));
    assert!(
        std::fs::metadata(&path).unwrap().len() > small,
        "the writer grew the main file"
    );
    assert_eq!(f.sides(), [false, false], "and closed");
    let page = admitted(poll(&path, &mut reader, 1000));
    assert_eq!(page.events.len(), before.len() + 200, "every event");
}

/// An empty scratch folder; `path()` names its `coord.sqlite`.
fn empty_dir() -> Fixture {
    let dir = std::env::temp_dir().join(format!("mdkg-b3-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir(&dir).unwrap();
    Fixture(dir)
}

/// A store switched to rollback mode (`journal_mode = DELETE`, header
/// `[1, 1]`), every connection closed.
fn rollback_store() -> (Fixture, PathBuf) {
    let f = Fixture::idle(1);
    let path = f.path();
    let conn = Connection::open(&path).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    drop(conn);
    (f, path)
}

/// A crashed rollback-mode writer's store: the main file half written
/// (its cache spilled) and the hot journal beside it, as
/// `read_only_hot_rollback_preserves_data_and_explains_writer_recovery`
/// makes them.
fn crashed_rollback_store() -> (Fixture, PathBuf) {
    let f = empty_dir();
    let source = f.0.join("source.sqlite");
    drop(Store::open(&source, 1000).unwrap());
    let writer = Connection::open(&source).unwrap();
    writer
        .pragma_update(None, "journal_mode", "DELETE")
        .unwrap();
    writer
        .execute_batch("PRAGMA cache_size=1; BEGIN IMMEDIATE;")
        .unwrap();
    for i in 0..200 {
        writer
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                rusqlite::params![format!("crash-{i}"), "x".repeat(4000)],
            )
            .unwrap();
    }
    let path = f.0.join("coord.sqlite");
    std::fs::copy(&source, &path).unwrap();
    std::fs::copy(
        f.0.join("source.sqlite-journal"),
        f.0.join("coord.sqlite-journal"),
    )
    .unwrap();
    writer.execute_batch("ROLLBACK;").unwrap();
    drop(writer);
    let path = f.path();
    let journal = std::fs::read(side_path(&path, "-journal")).unwrap();
    assert_ne!(journal.first(), Some(&0), "the journal is hot");
    (f, path)
}

/// A hot journal swapped for an empty file between
/// the probe's lstat of it and its open, and put back right after the
/// open, is never read past: the descriptor is bound to the inode looked
/// at, so the look is made again and finds the hot journal.
#[test]
fn a_hot_journal_swapped_for_an_empty_file_during_the_check_is_not_read_past() {
    let (f, path) = crashed_rollback_store();
    let journal = side_path(&path, "-journal");
    let aside = f.0.join("hot-journal");
    let main = std::fs::read(&path).unwrap();
    let hot = std::fs::read(&journal).unwrap();
    let (from, to) = (journal.clone(), aside.clone());
    trace::on(Point::JournalLooked, move || {
        std::fs::rename(&from, &to).unwrap();
        std::fs::write(&from, b"").unwrap();
    });
    let (from, to) = (aside.clone(), journal.clone());
    trace::on(Point::JournalOpened, move || {
        std::fs::rename(&from, &to).unwrap();
    });
    let read = Store::with_read_only(&path, |store| store.store_id());
    assert!(
        matches!(read, Err(StoreError::ReadRecoveryRequired(_))),
        "{read:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), main, "the main file");
    assert_eq!(std::fs::read(&journal).unwrap(), hot, "the journal");
}

/// A FIFO where the `-journal` goes is refused
/// before it is opened, so it can't hold the probe (which holds SHARED).
#[test]
fn a_fifo_journal_is_refused_without_blocking_the_probe() {
    use std::os::unix::fs::FileTypeExt as _;
    let (_f, path) = rollback_store();
    let journal = side_path(&path, "-journal");
    let made = ProcessCommand::new("mkfifo")
        .arg(&journal)
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo");
    let (tx, rx) = mpsc::channel();
    let probed = path.clone();
    std::thread::spawn(move || {
        let _ = tx.send(Store::with_read_only(&probed, |store| store.store_id()));
    });
    let read = match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(read) => read,
        Err(_) => {
            // Let the blocked open go before failing.
            use std::os::unix::fs::OpenOptionsExt as _;
            let _writer = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
                .open(&journal);
            panic!("the probe blocked on the FIFO journal");
        }
    };
    match read {
        Err(StoreError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}"),
        other => panic!("not refused: {other:?}"),
    }
    assert!(
        std::fs::symlink_metadata(&journal)
            .unwrap()
            .file_type()
            .is_fifo(),
        "left as it was"
    );
}

/// A `-journal` hard-linked to another database
/// this process holds locked is refused unopened, so no descriptor of
/// that database is closed here and its POSIX locks stay: another
/// process still can't take EXCLUSIVE on it.
#[test]
fn a_journal_linked_to_another_database_is_refused_with_its_locks_kept() {
    if run_child_if_requested() {
        return;
    }
    let test_name =
        "idle_look::tests::a_journal_linked_to_another_database_is_refused_with_its_locks_kept";
    let (f, path) = rollback_store();
    let other = Connection::open(f.0.join("other.sqlite")).unwrap();
    other
        .execute_batch("CREATE TABLE t (x); BEGIN IMMEDIATE; INSERT INTO t VALUES (1);")
        .unwrap();
    std::fs::hard_link(f.0.join("other.sqlite"), side_path(&path, "-journal")).unwrap();
    let mut child = ChildWriter::spawn(test_name, &f.0);
    assert_eq!(child.step_reply("exclusive:other.sqlite"), "busy", "held");
    let read = Store::with_read_only(&path, |store| store.store_id());
    assert_eq!(
        child.step_reply("exclusive:other.sqlite"),
        "busy",
        "the other database's locks were dropped"
    );
    match read {
        Err(StoreError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}"),
        other => panic!("not refused: {other:?}"),
    }
    child.finish();
    other.execute_batch("ROLLBACK;").unwrap();
}

/// A `-wal` and `-shm` pair left beside a
/// rollback-mode store is refused before any reader opens, so no second
/// lock is asked for under the probe's own, and the pair is left as it
/// was. The refusal is distinct from a crash recovery error.
#[test]
fn a_rollback_store_with_a_leftover_wal_pair_is_refused_unopened() {
    let (f, path) = rollback_store();
    for end in ["-wal", "-shm"] {
        std::fs::write(side_path(&path, end), b"").unwrap();
    }
    let (read, locks) = trace::locks(|| Store::with_read_only(&path, |store| store.store_id()));
    assert_eq!(
        locks,
        [rusqlite::ffi::SQLITE_LOCK_SHARED],
        "the probe's lock only"
    );
    assert!(matches!(read, Err(StoreError::StrayWalPair)), "{read:?}");
    assert_eq!(f.sides(), [true, true]);
    for end in ["-wal", "-shm"] {
        assert_eq!(std::fs::metadata(side_path(&path, end)).unwrap().len(), 0);
    }
}

/// A store unlinked, or replaced by a link
/// to itself, after the probe's checks and before its read connection
/// opens is a move (`replaced`), not the open's `SQLITE_CANTOPEN`.
#[test]
fn a_probe_discards_a_store_moved_just_before_its_read_opens() {
    let f = Fixture::idle(1);
    let path = f.path();
    let real = f.0.join("real.sqlite");
    let replaced = crate::activity::replaced().to_string();

    let (from, to) = (path.clone(), real.clone());
    trace::on(Point::Inspected, move || {
        std::fs::rename(&from, &to).unwrap()
    });
    let read = Store::with_read_only(&path, |store| store.store_id());
    assert_eq!(
        read.map_err(|e| e.to_string()).unwrap_err(),
        replaced,
        "unlinked"
    );

    std::fs::rename(&real, &path).unwrap();
    let (from, to) = (path.clone(), real.clone());
    trace::on(Point::Inspected, move || {
        std::fs::rename(&from, &to).unwrap();
        std::os::unix::fs::symlink(&to, &from).unwrap();
    });
    let read = Store::with_read_only(&path, |store| store.store_id());
    assert_eq!(
        read.map_err(|e| e.to_string()).unwrap_err(),
        replaced,
        "a link"
    );
}

/// The same for a watch's look: the look is discarded.
#[test]
fn a_look_discards_a_store_moved_just_before_its_read_opens() {
    let f = Fixture::idle(1);
    let path = f.path();
    let real = f.0.join("real.sqlite");
    forbid_store_writes();

    let (from, to) = (path.clone(), real.clone());
    trace::on(Point::Inspected, move || {
        std::fs::rename(&from, &to).unwrap()
    });
    assert_eq!(
        shape(open(&path, Some("start"))),
        Looked::Discarded { sides: false },
        "unlinked"
    );

    std::fs::rename(&real, &path).unwrap();
    let (from, to) = (path.clone(), real.clone());
    trace::on(Point::Inspected, move || {
        std::fs::rename(&from, &to).unwrap();
        std::os::unix::fs::symlink(&to, &from).unwrap();
    });
    assert_eq!(
        shape(open(&path, Some("start"))),
        Looked::Discarded { sides: false },
        "a link"
    );
}

/// A writer in another process holding
/// RESERVED goes to PENDING (its commit) after the probe took SHARED.
/// The probe sees RESERVED through `F_GETLK` (no in-process lock table
/// to answer it), reads the last committed state without waiting for the
/// writer's lock, and asks for no lock of its own beyond SHARED. The
/// commit lands once the probe lets go.
#[test]
fn a_probe_reads_past_a_writer_in_another_process_going_pending_after_its_lock() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    if run_child_if_requested() {
        return;
    }
    let test_name = "idle_look::tests::\
        a_probe_reads_past_a_writer_in_another_process_going_pending_after_its_lock";
    let (f, path) = rollback_store();
    let count = |store: &mut Store| -> Result<i64, StoreError> {
        Ok(store.conn.query_row(
            "SELECT count(*) FROM meta WHERE key = 'b3-pending'",
            [],
            |r| r.get(0),
        )?)
    };
    let child = Rc::new(RefCell::new(ChildWriter::spawn(test_name, &f.0)));
    child.borrow_mut().step("begin-rollback");
    assert!(
        side_path(&path, "-journal").exists(),
        "the writer's journal"
    );
    let committing = Rc::clone(&child);
    trace::on(Point::Locked, move || {
        let mut child = committing.borrow_mut();
        child.send("commit-rollback");
        child.expect("pending");
    });
    let contended = Rc::new(Cell::new(false));
    let seen = Rc::clone(&contended);
    trace::on(Point::Contended, move || seen.set(true));
    let (read, locks) = trace::locks(|| Store::with_read_only(&path, count));
    assert_eq!(read.unwrap(), Some(0), "the last committed state");
    assert_eq!(
        locks,
        [rusqlite::ffi::SQLITE_LOCK_SHARED],
        "the probe's lock only"
    );
    assert!(!contended.get(), "read at the first look");
    let mut child = Rc::try_unwrap(child).ok().unwrap().into_inner();
    child.expect("ok:commit-rollback");
    child.finish();
    assert_eq!(
        Store::with_read_only(&path, count).unwrap(),
        Some(1),
        "the commit landed"
    );
}

/// A journal removed while the probe looks at
/// it makes the probe look again, and the store reads.
#[test]
fn a_journal_removed_during_the_check_is_looked_at_again() {
    use std::cell::Cell;
    use std::rc::Rc;
    let (_f, path) = rollback_store();
    let journal = side_path(&path, "-journal");
    std::fs::write(&journal, b"").unwrap();
    let id = Store::with_read_only(&path, |store| store.store_id()).unwrap();
    assert!(id.is_some());
    let gone = journal.clone();
    trace::on(Point::JournalLooked, move || {
        std::fs::remove_file(&gone).unwrap();
    });
    let contended = Rc::new(Cell::new(false));
    let seen = Rc::clone(&contended);
    trace::on(Point::Contended, move || seen.set(true));
    let read = Store::with_read_only(&path, |store| store.store_id()).unwrap();
    assert_eq!(read, id);
    assert!(contended.get(), "looked again");
    assert!(!journal.exists());
}
