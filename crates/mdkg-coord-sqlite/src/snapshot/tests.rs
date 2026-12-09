use super::*;
use crate::{Store, without_store_writes};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::process::{Child, ChildStdout, Command, Stdio};

const CHILD_MODE: &str = "MDKG_TEST_SNAPSHOT_CHILD";
const CHILD_DIR: &str = "MDKG_TEST_SNAPSHOT_DIR";
const CHILD_TEST: &str = "snapshot::tests::snapshot_child";

// Exercise the single-op capture path without opting the test host in.
fn capture(source: &Path, destination: &Path) -> Result<Captured> {
    capture_with(source, destination, SOURCE_BUDGET, |_| {})
}

struct Fixture {
    dir: PathBuf,
    source: PathBuf,
    output: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("mdkg-snapshot-{}", mdkg_format::Uuid7::now()));
        let live = dir.join("live");
        fs::create_dir_all(&live).unwrap();
        let source = live.join("coord.sqlite");
        let output = dir.join("snapshot.sqlite");
        let mut store = Store::open(&source, 1000).unwrap();
        record(&mut store, "first");
        drop(store);
        Self {
            dir: dir.canonicalize().unwrap(),
            source: source.canonicalize().unwrap(),
            output,
        }
    }

    fn live(&self) -> Vec<std::ffi::OsString> {
        listing(self.source.parent().unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn listing(path: &Path) -> Vec<std::ffi::OsString> {
    let mut entries: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries.sort();
    entries
}

fn record(store: &mut Store, leaf: &str) -> u64 {
    store
        .execute(&mdkg_coord::Command::Register {
            leaf: mdkg_coord::Scope::new(leaf),
            content: format!("content-{leaf}"),
        })
        .unwrap();
    store.log_head().unwrap().0
}

struct Peer {
    child: Child,
    read: BufReader<ChildStdout>,
}

impl Peer {
    fn new(fixture: &Fixture, mode: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD_TEST, "--nocapture", "--test-threads=1"])
            .env(CHILD_MODE, mode)
            .env(CHILD_DIR, &fixture.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let read = BufReader::new(child.stdout.take().unwrap());
        let mut peer = Self { child, read };
        assert_eq!(peer.answer(), "ready");
        peer
    }

    fn ask(&mut self, request: &str) -> String {
        self.send(request);
        self.answer()
    }

    fn send(&mut self, request: &str) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    fn answer(&mut self) -> String {
        loop {
            let mut line = String::new();
            assert_ne!(
                self.read.read_line(&mut line).unwrap(),
                0,
                "child exited before reporting"
            );
            if let Some(answer) = line.split_once("snapshot-test: ").map(|(_, text)| text) {
                return answer.trim().into();
            }
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn snapshot_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let source = dir.join("live/coord.sqlite");
    let destination = dir.join("snapshot.sqlite");
    let mode = std::env::var(CHILD_MODE).unwrap();
    if matches!(mode.as_str(), "cold" | "last-close" | "stage" | "publish") {
        rustix::process::umask(rustix::fs::Mode::empty());
        capture_with(&source, &destination, SOURCE_BUDGET, |phase| {
            if mode == "last-close" && phase == Phase::OpeningActive {
                println!("snapshot-test: ready");
                assert!(io::stdin().read_line(&mut String::new()).unwrap() > 0);
            }
            if mode == "last-close" && phase == Phase::Pinned {
                println!("snapshot-test: pinned");
                std::thread::park();
            }
            if (mode == "cold" && phase == Phase::Pinned)
                || (mode == "stage" && phase == Phase::Staging)
                || (mode == "publish" && phase == Phase::Published)
            {
                println!("snapshot-test: ready");
                std::thread::park();
            }
        })
        .unwrap();
        panic!("child was not interrupted");
    }
    let mut writer = (mode == "writer").then(|| Store::open(&source, 1000).unwrap());
    let mut reader = (mode == "reader").then(|| {
        let reader = Connection::open(&source).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM meta;")
            .unwrap();
        reader
    });
    println!("snapshot-test: ready");
    for request in io::stdin().lines() {
        let answer = match request.unwrap().as_str() {
            "commit" => record(
                writer.as_mut().unwrap(),
                &mdkg_format::Uuid7::now().to_string(),
            )
            .to_string(),
            "checkpoint" => {
                writer
                    .as_ref()
                    .unwrap()
                    .conn
                    .execute_batch("PRAGMA wal_checkpoint(PASSIVE)")
                    .unwrap();
                "ok".into()
            }
            "unsupported" => {
                writer
                    .as_ref()
                    .unwrap()
                    .conn
                    .execute("UPDATE meta SET value='999999' WHERE key='schema'", [])
                    .unwrap();
                "ok".into()
            }
            "close" => {
                writer = None;
                reader = None;
                "ok".into()
            }
            "open" => {
                writer = Some(Store::open(&source, 1000).unwrap());
                "ok".into()
            }
            "attempt" => {
                let connection = open_source(&source).unwrap();
                match connection.execute_batch(
                    "BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS snapshot_test_probe (x); COMMIT",
                ) {
                    Ok(()) => "ok".into(),
                    Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                        "busy".into()
                    }
                    Err(error) => panic!("writer attempt: {error}"),
                }
            }
            "read" => {
                let connection = Connection::open(&source).unwrap();
                connection.busy_timeout(Duration::ZERO).unwrap();
                connection
                    .query_row("SELECT count(*) FROM meta", [], |row| row.get::<_, u32>(0))
                    .unwrap();
                "ok".into()
            }
            "read-wait" => {
                let connection = Connection::open(&source).unwrap();
                connection.busy_timeout(Duration::from_secs(5)).unwrap();
                println!("snapshot-test: reading");
                connection
                    .query_row("SELECT count(*) FROM meta", [], |row| row.get::<_, u32>(0))
                    .unwrap();
                "ok".into()
            }
            other => panic!("unknown request {other:?}"),
        };
        println!("snapshot-test: {answer}");
    }
    drop(reader);
}

#[test]
fn idle_wal_and_rollback_keep_the_live_directory() {
    let fixture = Fixture::new();
    let before = fixture.live();
    assert_eq!(before, ["coord.sqlite"]);
    let capture = capture(&fixture.source, &fixture.output).unwrap();
    assert_eq!(fixture.live(), before);
    assert_eq!(verify(&fixture.output).unwrap(), capture.head);
    fs::remove_file(&fixture.output).unwrap();

    let copy = store::snapshot(&fixture.source, "restore-fixture").unwrap();
    store::restore(&fixture.source, &copy).unwrap();
    let rollback = Connection::open(&fixture.source).unwrap();
    assert_eq!(journal_mode(&rollback).unwrap(), "delete");
    drop(rollback);
    let before = fixture.live();
    capture_check(&fixture, &before);
}

fn capture_check(fixture: &Fixture, before: &[std::ffi::OsString]) {
    let captured = capture(&fixture.source, &fixture.output).unwrap();
    assert_eq!(fixture.live(), before);
    assert_eq!(verify(&fixture.output).unwrap(), captured.head);
}

#[test]
fn active_wal_pins_the_head_across_commit_checkpoint_and_last_child_close() {
    let fixture = Fixture::new();
    let mut peer = Peer::new(&fixture, "writer");
    let mut host = Store::open(&fixture.source, 1000).unwrap();
    let pinned = host.log_head().unwrap();
    let before = fixture.live();
    let mut later = 0;
    let captured = capture_with(&fixture.source, &fixture.output, SOURCE_BUDGET, |phase| {
        if phase == Phase::Pinned {
            assert!(record(&mut host, "same-process-writer") > pinned.0);
            later = peer.ask("commit").parse().unwrap();
            assert_eq!(peer.ask("checkpoint"), "ok");
            assert_eq!(peer.ask("close"), "ok");
        }
    })
    .unwrap();
    assert!(later > pinned.0);
    assert_eq!((captured.head.seq, captured.head.hash.clone()), pinned);
    assert_eq!(verify(&fixture.output).unwrap(), captured.head);
    assert_eq!(fixture.live(), before);
    assert!(side_path(&fixture.source, "-wal").exists());
    drop(host);
}

#[test]
fn canonical_reader_survives_last_close_and_reopen_before_pin() {
    let fixture = Fixture::new();
    let mut peer = Peer::new(&fixture, "writer");
    let before = fixture.live();
    let mut committed = 0;
    let captured = capture_with(&fixture.source, &fixture.output, SOURCE_BUDGET, |phase| {
        if phase == Phase::OpeningActive {
            assert_eq!(peer.ask("close"), "ok");
            assert_eq!(peer.ask("open"), "ok");
            committed = peer.ask("commit").parse().unwrap();
        }
    })
    .unwrap();
    assert_eq!(captured.head.seq, committed);
    assert_eq!(verify(&fixture.output).unwrap(), captured.head);
    assert_eq!(fixture.live(), before);
}

#[test]
fn early_refusal_keeps_the_inherited_wal_and_shm() {
    let fixture = Fixture::new();
    let mut peer = Peer::new(&fixture, "writer");
    assert_eq!(peer.ask("unsupported"), "ok");
    peer.child.kill().unwrap();
    peer.child.wait().unwrap();
    let before = fixture.live();
    assert_eq!(
        before,
        ["coord.sqlite", "coord.sqlite-shm", "coord.sqlite-wal"]
    );
    let wal = side_path(&fixture.source, "-wal");
    let bytes = fs::read(&wal).unwrap();
    assert!(capture(&fixture.source, &fixture.output).is_err());
    assert_eq!(fixture.live(), before);
    assert_eq!(fs::read(wal).unwrap(), bytes);
    assert!(!fixture.output.exists());
}

#[test]
fn vanished_active_pair_uses_exclusive_capture_without_making_shm() {
    let fixture = Fixture::new();
    let mut peer = Peer::new(&fixture, "writer");
    let captured = capture_with(
        &fixture.source,
        &fixture.output,
        SOURCE_BUDGET,
        |phase| match phase {
            Phase::OpeningActive => assert_eq!(peer.ask("close"), "ok"),
            Phase::Pinned => assert!(!side_path(&fixture.source, "-shm").exists()),
            _ => {}
        },
    )
    .unwrap();
    assert_eq!(fixture.live(), ["coord.sqlite"]);
    assert_eq!(verify(&fixture.output).unwrap(), captured.head);
}

#[test]
fn last_writer_close_on_read_only_source_leaves_no_sidecars() {
    if rustix::process::geteuid().is_root() {
        return; // Root can still open the fixture writable after chmod.
    }
    let fixture = Fixture::new();
    let mut peer = Peer::new(&fixture, "writer");
    let result = capture_with(&fixture.source, &fixture.output, SOURCE_BUDGET, |phase| {
        if phase == Phase::OpeningActive {
            fs::set_permissions(&fixture.source, fs::Permissions::from_mode(0o400)).unwrap();
            assert_eq!(peer.ask("close"), "ok");
            assert_eq!(fixture.live(), ["coord.sqlite"]);
        }
    });
    assert_eq!(fixture.live(), ["coord.sqlite"]);
    assert_eq!(result.unwrap_err().kind, Refusal::Source);
    assert!(!fixture.output.exists());
}

#[test]
fn crash_after_last_writer_close_leaves_no_shm() {
    let fixture = Fixture::new();
    let mut writer = Peer::new(&fixture, "writer");
    let mut capture = Peer::new(&fixture, "last-close");
    assert_eq!(writer.ask("close"), "ok");
    assert_eq!(capture.ask("continue"), "pinned");
    capture.child.kill().unwrap();
    capture.child.wait().unwrap();
    assert_eq!(fixture.live(), ["coord.sqlite", "coord.sqlite-wal"]);
    assert_eq!(
        fs::metadata(side_path(&fixture.source, "-wal"))
            .unwrap()
            .len(),
        0
    );
    assert!(!fixture.output.exists());
}

#[test]
fn capture_refuses_linked_source_and_destination_parent() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let redirect = fixture.dir.join("redirect");
    symlink(&fixture.source, &redirect).unwrap();
    assert_eq!(
        capture(&redirect, &fixture.output).unwrap_err().kind,
        Refusal::Source
    );
    assert!(!fixture.output.exists());
    fs::remove_file(&redirect).unwrap();
    let outside = fixture.dir.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &redirect).unwrap();
    assert_eq!(
        capture(&fixture.source, &redirect.join("nested.sqlite"))
            .unwrap_err()
            .kind,
        Refusal::Destination
    );
    assert!(listing(&outside).is_empty());
}

#[test]
fn verify_live_paths_does_not_release_main_or_shm_locks() {
    for mode in ["DELETE", "WAL"] {
        let fixture = Fixture::new();
        let mut peer = Peer::new(&fixture, "probe");
        let connection = Connection::open(&fixture.source).unwrap();
        connection
            .pragma_update(None, "journal_mode", mode)
            .unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mistaken_path = if mode == "WAL" {
            side_path(&fixture.source, "-shm")
        } else {
            fixture.source.clone()
        };
        assert_eq!(peer.ask("attempt"), "busy");
        let verification = verify(&mistaken_path);
        assert_eq!(
            peer.ask("attempt"),
            "busy",
            "{mode}: verify released a live lock"
        );
        assert!(
            verification.is_err(),
            "{mode}: live file verified as a snapshot"
        );
        connection.execute_batch("ROLLBACK").unwrap();
        assert_eq!(peer.ask("attempt"), "ok");
    }
}

#[test]
fn verifies_stamped_image_without_releasing_a_local_sqlite_lock() {
    let fixture = Fixture::new();
    let captured = capture(&fixture.source, &fixture.output).unwrap();
    fs::rename(&fixture.output, &fixture.source).unwrap();
    let mut peer = Peer::new(&fixture, "probe");
    let connection = Connection::open(&fixture.source).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(peer.ask("attempt"), "busy");
    assert_eq!(verify(&fixture.source).unwrap(), captured.head);
    assert_eq!(peer.ask("attempt"), "busy");
    connection.execute_batch("ROLLBACK").unwrap();
    assert_eq!(peer.ask("attempt"), "ok");
}

#[test]
fn cold_lock_survives_strict_thread_and_deadline_releases_child_writer() {
    let fixture = Fixture::new();
    let grow = Connection::open(&fixture.source).unwrap();
    grow.execute_batch("CREATE TABLE extra (x); INSERT INTO extra VALUES (zeroblob(2000000));")
        .unwrap();
    drop(grow);
    let mut peer = Peer::new(&fixture, "probe");
    let budget = Duration::from_secs(1);
    let mut steps = 0;
    let error = capture_with(&fixture.source, &fixture.output, budget, |phase| {
        if phase == Phase::Pinned {
            let path = fixture.source.clone();
            std::thread::spawn(move || {
                let (result, _) = without_store_writes(|| Store::open_read_only(&path));
                assert!(
                    matches!(
                        result,
                        Err(StoreError::Sqlite(ref error))
                            if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    ),
                    "{result:?}"
                );
            })
            .join()
            .unwrap();
            assert_eq!(peer.ask("attempt"), "busy");
        }
        if let Phase::CopiedPages(step) = phase {
            assert_eq!(
                step,
                StepResult::More,
                "the budget must cross between page steps"
            );
            steps += 1;
            std::thread::sleep(budget);
        }
    })
    .unwrap_err();
    assert_eq!(error.kind, Refusal::Deadline);
    assert_eq!(steps, 1);
    assert!(!fixture.output.exists());
    assert_eq!(fixture.live(), ["coord.sqlite"]);
    assert_eq!(peer.ask("attempt"), "ok");
}

#[test]
#[ignore = "copies a coordinator-sized synthetic image"]
fn exclusive_snapshot_hold_at_store_scale() {
    let fixture = Fixture::new();
    let mut grow = Connection::open(&fixture.source).unwrap();
    let tx = grow.transaction().unwrap();
    tx.execute_batch("CREATE TABLE ballast (page BLOB)")
        .unwrap();
    for _ in 0..540 {
        tx.execute("INSERT INTO ballast VALUES (zeroblob(1048576))", [])
            .unwrap();
    }
    tx.commit().unwrap();
    drop(grow);
    let mut peer = Peer::new(&fixture, "probe");
    let mut pinned = None;
    let mut held = Duration::MAX;
    capture_with(&fixture.source, &fixture.output, SOURCE_BUDGET, |phase| {
        if phase == Phase::Pinned {
            pinned = Some(Instant::now());
            peer.send("read-wait");
            assert_eq!(peer.answer(), "reading");
        }
        if phase == Phase::SourceClosed {
            held = pinned.unwrap().elapsed();
            assert_eq!(peer.answer(), "ok");
        }
    })
    .unwrap();
    assert!(
        held < Duration::from_secs(5),
        "exclusive source held {held:?}"
    );
    println!("540 MiB of payload, pinned source until close {held:?}");
}

#[test]
fn refused_exclusive_acquisition_drops_pending_and_hot_journal_is_preserved() {
    let fixture = Fixture::new();
    let connection = Connection::open(&fixture.source).unwrap();
    connection
        .pragma_update(None, "journal_mode", "DELETE")
        .unwrap();
    drop(connection);
    let mut holder = Peer::new(&fixture, "reader");
    let mut late = Peer::new(&fixture, "probe");
    assert_eq!(
        capture(&fixture.source, &fixture.output).unwrap_err().kind,
        Refusal::Busy
    );
    assert_eq!(late.ask("read"), "ok");
    assert_eq!(holder.ask("close"), "ok");
    let live_journal = side_path(&fixture.source, "-journal");
    // Leave a real rollback journal from an interrupted in-place write.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "snapshot::tests::hot_journal_child",
            "--nocapture",
        ])
        .env(CHILD_DIR, &fixture.dir)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut read = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("snapshot-test: ready") {
        line.clear();
        assert_ne!(read.read_line(&mut line).unwrap(), 0);
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let bytes = fs::read(&live_journal).unwrap();
    assert_eq!(
        capture(&fixture.source, &fixture.output).unwrap_err().kind,
        Refusal::Recovery
    );
    assert_eq!(fs::read(live_journal).unwrap(), bytes);
    assert!(!fixture.output.exists());
}

#[test]
fn hot_journal_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let replacement = Connection::open("").unwrap();
    replacement
        .execute_batch(
            "CREATE TABLE replacement (x); INSERT INTO replacement VALUES (zeroblob(2000000));",
        )
        .unwrap();
    let mut destination = Connection::open(dir.join("live/coord.sqlite")).unwrap();
    destination.pragma_update(None, "cache_size", 1).unwrap();
    // The restore's in-place backup, stopped after a cache spill and
    // before the destination transaction can commit.
    let copy = Backup::new(&replacement, &mut destination).unwrap();
    assert_eq!(copy.step(COPY_PAGES).unwrap(), StepResult::More);
    println!("snapshot-test: ready");
    std::thread::park();
}

#[test]
fn interrupted_cold_capture_leaves_only_the_empty_wal_residual() {
    let fixture = Fixture::new();
    let mut peer = Peer::new(&fixture, "cold");
    peer.child.kill().unwrap();
    peer.child.wait().unwrap();
    let wal = side_path(&fixture.source, "-wal");
    assert_eq!(fs::metadata(&wal).unwrap().len(), 0);
    assert!(!side_path(&fixture.source, "-shm").exists());
    assert!(!fixture.output.exists());
    assert_eq!(
        capture(&fixture.source, &fixture.output).unwrap_err().kind,
        Refusal::Recovery
    );
    assert_eq!(fs::metadata(wal).unwrap().len(), 0);
}

#[test]
fn staging_kill_and_publication_kill_preserve_boundary_and_permissions() {
    for mode in ["stage", "publish"] {
        let fixture = Fixture::new();
        let before = fs::read(&fixture.source).unwrap();
        let source = Store::open(&fixture.source, 1000).unwrap();
        let head = source.log_head().unwrap();
        drop(source);
        let mut peer = Peer::new(&fixture, mode);
        peer.child.kill().unwrap();
        peer.child.wait().unwrap();
        assert_eq!(fixture.output.exists(), mode == "publish");
        if mode == "publish" {
            let verified = verify(&fixture.output).unwrap();
            assert_eq!((verified.seq, verified.hash), head);
            assert_eq!(fs::metadata(&fixture.output).unwrap().mode() & 0o777, 0o600);
        } else {
            let orphan = fs::read_dir(&fixture.dir)
                .unwrap()
                .flatten()
                .find(|entry| entry.file_name().to_string_lossy().starts_with(PREFIX))
                .unwrap()
                .path();
            assert_eq!(fs::metadata(&orphan).unwrap().mode() & 0o777, 0o700);
            assert_eq!(
                fs::metadata(orphan.join("image.sqlite")).unwrap().mode() & 0o777,
                0o600
            );
            File::open(&orphan)
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
            capture(&fixture.source, &fixture.output).unwrap();
            assert!(!orphan.exists());
        }
        assert_eq!(fs::read(&fixture.source).unwrap(), before);
    }
}

#[test]
fn destination_conflicts_and_late_sync_failure_are_typed() {
    let fixture = Fixture::new();
    for suffix in RECOVERY_SIDES {
        let adjacent = side_path(&fixture.output, suffix);
        std::os::unix::fs::symlink("absent-target", &adjacent).unwrap();
        assert_eq!(
            capture(&fixture.source, &fixture.output).unwrap_err().kind,
            Refusal::Destination
        );
        assert_eq!(
            fs::read_link(&adjacent).unwrap(),
            Path::new("absent-target")
        );
        assert!(!fixture.output.exists());
        fs::remove_file(adjacent).unwrap();
    }
    let error = inject("snapshot_publish_sync", || {
        capture(&fixture.source, &fixture.output)
    })
    .unwrap_err();
    assert_eq!(error.kind, Refusal::Durability);
    assert!(verify(&fixture.output).is_ok());
}

#[test]
fn filesystem_refusal_does_not_open_the_live_database() {
    let fixture = Fixture::new();
    let before = fixture.live();
    let error = inject("snapshot_filesystem", || {
        capture(&fixture.source, &fixture.output)
    })
    .unwrap_err();
    assert_eq!(error.kind, Refusal::Filesystem);
    assert_eq!(fixture.live(), before);
    assert!(!fixture.output.exists());
}

fn inject<T>(step: &'static str, action: impl FnOnce() -> T) -> T {
    store::FAIL_AT.with(|rule| rule.set(Some(step)));
    let result = action();
    store::FAIL_AT.with(|rule| rule.set(None));
    result
}

#[test]
fn verifies_integrity_head_state_and_exact_page_length_without_writes() {
    let fixture = Fixture::new();
    let captured = capture(&fixture.source, &fixture.output).unwrap();
    let image = &fixture.output;
    let before = fs::read(image).unwrap();
    assert_eq!(verify(image).unwrap(), captured.head);
    assert_eq!(fs::read(image).unwrap(), before);

    for (sql, kind) in [
        ("UPDATE log SET hash='changed' WHERE seq=1", Refusal::Chain),
        (
            "UPDATE meta SET value='1 other' WHERE key='log_head'",
            Refusal::Chain,
        ),
        ("UPDATE state SET seq=seq+1", Refusal::State),
        ("DROP TABLE msg_bodies", Refusal::UnsupportedImage),
        (
            "UPDATE meta SET value='999999' WHERE key='schema'",
            Refusal::UnsupportedImage,
        ),
    ] {
        fs::write(image, &before).unwrap();
        Connection::open(image).unwrap().execute_batch(sql).unwrap();
        unchanged_refusal(image, kind);
    }

    fs::write(image, &before).unwrap();
    let connection = Connection::open(image).unwrap();
    connection.execute_batch("CREATE TABLE ballast (x); INSERT INTO ballast VALUES (zeroblob(100000)); DROP TABLE ballast;").unwrap();
    let free: u32 = connection
        .pragma_query_value(None, "freelist_count", |r| r.get(0))
        .unwrap();
    let pages: u32 = connection
        .pragma_query_value(None, "page_count", |r| r.get(0))
        .unwrap();
    let page_size: u32 = connection
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap();
    assert!(free > 1);
    drop(connection);
    let full = fs::read(image).unwrap();
    let trunk = u32::from_be_bytes(full[32..36].try_into().unwrap());
    let start = usize::try_from(u64::from(trunk - 1) * u64::from(page_size)).unwrap();
    let leaf_count = u32::from_be_bytes(full[start + 4..start + 8].try_into().unwrap());
    assert!(
        full[start + 8..start + 8 + usize::try_from(leaf_count).unwrap() * 4]
            .chunks_exact(4)
            .any(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()) == pages)
    );
    // SQLite's pager detects the absent whole page. A partial freelist
    // leaf reaches the verifier's exact-length check.
    for (cut, expected) in [
        (page_size as usize, Refusal::Integrity),
        (1, Refusal::Length),
    ] {
        fs::write(image, &full[..full.len() - cut]).unwrap();
        unchanged_refusal(image, expected);
    }
}

#[test]
fn verifies_sparse_snapshot_larger_than_sqlites_allocation_limit() {
    let fixture = Fixture::new();
    let captured = capture(&fixture.source, &fixture.output).unwrap();
    let image = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fixture.output)
        .unwrap();
    let mut header = [0; 100];
    image.read_exact_at(&mut header, 0).unwrap();
    let page_size = u32::from(u16::from_be_bytes(header[16..18].try_into().unwrap()));
    assert_eq!(page_size, 4096);
    assert_eq!(header[20], 0);
    assert_eq!(header[24..28], header[92..96]);
    let number = |offset| u32::from_be_bytes(header[offset..offset + 4].try_into().unwrap());
    let old_pages = number(28);
    let old_trunk = number(32);
    let old_free = number(36);
    let pages = (1 << 31) / page_size + 1;
    let pending_byte_page = (1 << 30) / page_size + 1;
    image
        .set_len(u64::from(pages) * u64::from(page_size))
        .unwrap();

    // Empty freelist leaves have no content. Write only the trunk pages
    // so the fixture has a valid freelist without writing 2 GiB of data.
    let mut free = (old_pages + 1..=pages).filter(|&page| page != pending_byte_page);
    let mut trunk = [0; 4096];
    let mut next = old_trunk;
    while let Some(page) = free.next_back() {
        let mut leaves = 0u32;
        for (slot, leaf) in trunk[8..]
            .chunks_exact_mut(4)
            .take(1000)
            .zip(free.by_ref().rev())
        {
            slot.copy_from_slice(&leaf.to_be_bytes());
            leaves += 1;
        }
        trunk[..4].copy_from_slice(&next.to_be_bytes());
        trunk[4..8].copy_from_slice(&leaves.to_be_bytes());
        image
            .write_all_at(&trunk, u64::from(page - 1) * u64::from(page_size))
            .unwrap();
        next = page;
    }
    image.write_all_at(&pages.to_be_bytes(), 28).unwrap();
    image.write_all_at(&next.to_be_bytes(), 32).unwrap();
    image
        .write_all_at(&(old_free + pages - old_pages - 1).to_be_bytes(), 36)
        .unwrap();
    drop(image);

    let before = listing(&fixture.dir);
    assert_eq!(verify(&fixture.output).unwrap(), captured.head);
    assert_eq!(listing(&fixture.dir), before);
}

#[test]
fn rejects_stamped_wal_header_without_sidecars() {
    let fixture = Fixture::new();
    capture(&fixture.source, &fixture.output).unwrap();
    let image = &fixture.output;
    let connection = Connection::open(image).unwrap();
    assert_eq!(
        connection
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    drop(connection);
    assert!(!side_path(image, "-wal").exists());
    assert!(!side_path(image, "-shm").exists());
    assert_eq!(&fs::read(image).unwrap()[18..20], &[2, 2]);
    unchanged_refusal(image, Refusal::UnsupportedImage);
}

#[test]
fn rejects_stamped_image_with_mismatched_header_versions() {
    let fixture = Fixture::new();
    capture(&fixture.source, &fixture.output).unwrap();
    let image = &fixture.output;
    let file = OpenOptions::new().write(true).open(image).unwrap();
    file.write_all_at(&[2, 1], 18).unwrap();
    drop(file);
    unchanged_refusal(image, Refusal::UnsupportedImage);
}

#[test]
fn short_header_is_refused_by_verifier_and_sqlite_file_read() {
    let fixture = Fixture::new();
    let image = &fixture.output;
    let mut bytes = [0; 19];
    bytes[..16].copy_from_slice(b"SQLite format 3\0");
    fs::write(image, bytes).unwrap();
    unchanged_refusal(image, Refusal::Length);

    let connection = crate::sqlite_header::HeaderConnection::open_immutable(image).unwrap();
    let error = connection.read_format_versions().unwrap_err();
    assert!(matches!(
        error,
        rusqlite::Error::SqliteFailure(error, _)
            if error.extended_code == rusqlite::ffi::SQLITE_IOERR_SHORT_READ
    ));
}

fn unchanged_refusal(image: &Path, expected: Refusal) {
    let bytes = fs::read(image).unwrap();
    let directory = image.parent().unwrap();
    let files = listing(directory);
    let error = verify(image).unwrap_err();
    assert_eq!(error.kind, expected, "{error}");
    assert_eq!(fs::read(image).unwrap(), bytes);
    assert_eq!(listing(directory), files);
}

#[test]
fn nested_source_gate_blocking_does_not_deadlock_on_a_b_a() {
    let a = Fixture::new();
    let b = Fixture::new();
    let res = with_source_gate_blocking(&a.source, None, |_| {
        with_source_gate_blocking(&b.source, None, |_| {
            let nested =
                with_source_gate_blocking(&a.source, None, |_| Ok::<(), std::io::Error>(()));
            let err =
                nested.expect_err("A -> B -> A must return WouldBlock instead of deadlocking");
            assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
            Ok::<(), std::io::Error>(())
        })
    });
    assert!(res.is_ok(), "{res:?}");
}

/// R6 F10: the gate's deadline is told apart from a filesystem's own
/// `TimedOut`, which a probe surfaces instead of reading it as contention.
#[test]
fn a_gate_deadline_is_told_apart_from_a_filesystem_timeout() {
    let f = Fixture::new();
    let (held_tx, held) = std::sync::mpsc::channel();
    let (go_tx, go) = std::sync::mpsc::channel::<()>();
    let source = f.source.clone();
    let holder = std::thread::spawn(move || {
        with_source_gate_held(&source, |_| {
            held_tx.send(()).unwrap();
            go.recv().ok();
        })
        .unwrap();
    });
    held.recv().unwrap();
    let timed_out = with_source_gate_blocking(&f.source, Some(Instant::now()), |_| ())
        .expect_err("another thread holds the gate");
    drop(go_tx);
    holder.join().unwrap();
    assert_eq!(timed_out.kind(), io::ErrorKind::TimedOut);
    assert!(gate_timed_out(&timed_out));
    assert!(!gate_timed_out(&io::Error::new(
        io::ErrorKind::TimedOut,
        "the filesystem timed out"
    )));
}
