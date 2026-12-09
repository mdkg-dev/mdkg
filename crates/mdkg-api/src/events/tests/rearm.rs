//! A named re-arm meeting a writer between its arm and its reader's open,
//! through the unit-test hook [`after_arm`]: the window lies inside one
//! call, so only this crate's own tests can open it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use mdkg_coord_sqlite::mail::{Outgoing, Retention, To};
use serde_json::json;

use super::super::{IdleWal, StreamEvent, WatchRefusal, WatchRequest, after_arm};
use crate::sub::Subscribed;
use crate::{Call, CallInputs, Caller, Code, Item, Kernel, OpenOptions, Options, Transport};

const IDLE: Duration = Duration::from_millis(300);

/// A throwaway checkout holding a format 0.7 graph and its store, removed
/// when dropped. Under `/tmp`, so the doorbell's sockets fit beside it.
struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = Path::new("/tmp").join(format!(
            "mdkg-api-rearm-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        let fx = Self(std::fs::canonicalize(dir).unwrap());
        std::fs::write(
            fx.0.join(".mdkg/config.json"),
            json!({
                "schema_version": 3,
                "format_version": "0.7",
                "graph_id": "01a10000-0000-7000-8000-000000000001",
                "tool": "mdkg",
            })
            .to_string(),
        )
        .unwrap();
        crate::test_git::init(&fx.0, "main");
        std::fs::create_dir_all(fx.store().parent().unwrap()).unwrap();
        drop(mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap());
        fx
    }

    fn store(&self) -> PathBuf {
        self.0.join(".git/mdkg/coord.sqlite")
    }

    fn call_with(&self, inputs: CallInputs) -> Call {
        let kernel = Kernel::new(Options::default());
        let graph = kernel.open(&self.0, OpenOptions::default()).unwrap();
        graph
            .call_via_with(
                Caller::this_process(),
                Some("rules".into()),
                Transport::Library,
                None,
                inputs,
            )
            .unwrap()
    }

    fn call(&self) -> Call {
        self.call_with(CallInputs::default())
    }

    /// Sends a note to `to`, as `msg send` does.
    fn send(&self, id: &str, to: &str) {
        let mut store = mdkg_coord_sqlite::Store::open(&self.store(), 1000).unwrap();
        store
            .send(&Outgoing {
                message_id: id.into(),
                context_id: None,
                kind: "note".into(),
                sender: "lane-b".into(),
                via: None,
                sender_mailboxes: vec!["lane-b".into()],
                to: To::Mailboxes(vec![to.into()]),
                reference_ids: vec![],
                parts: json!([{"kind": "text", "text": "hello"}]),
                retention: Retention::PurgeOnAck,
                human_hold_days: 2,
                now_ms: 1,
            })
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A named watch on sent mail, opened as `msg.watch` through the registry.
fn subscribe(call: &Call) -> Subscribed<StreamEvent, WatchRefusal> {
    let request = WatchRequest {
        after: None,
        from_start: false,
        types: vec!["mdkg.message.sent".into()],
        channel: vec![],
        mailbox: None,
        agent: None,
        queue: false,
        watch: Some("rules".into()),
        heartbeat_secs: None,
        idle_wal: IdleWal::Refuse,
    };
    call.stream_as::<_, StreamEvent, WatchRefusal>("msg.watch", request)
}

/// The messages of every event that comes before the subscription idles.
fn drained(sub: &mut crate::Subscription<StreamEvent>) -> Vec<String> {
    let mut got = Vec::new();
    while let Some(Item::Event(event)) = sub.next(Instant::now() + IDLE).unwrap() {
        assert_eq!(event.kind, "mdkg.message.sent", "{event:?}");
        got.push(
            event
                .subjects
                .iter()
                .find_map(|s| s.strip_prefix("/v1/messages/"))
                .unwrap_or_else(|| panic!("no message subject in {event:?}"))
                .to_owned(),
        );
    }
    got
}

/// Holds SQLite's EXCLUSIVE lock on the store at `path` from another
/// connection until the returned sender is used or dropped.
fn hold_lock(path: &Path) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
    let (locked_tx, locked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let path = path.to_path_buf();
    let holder = std::thread::spawn(move || {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        locked_tx.send(()).unwrap();
        released.recv().ok();
        conn.execute_batch("COMMIT").unwrap();
    });
    locked.recv().unwrap();
    (holder, release)
}

/// A watch named `rules` that read m1, kept its position, and stopped.
fn kept(fx: &Fixture, call: &Call) {
    drop(subscribe(call).unwrap());
    fx.send("m1", "lane-a");
    let mut sub = subscribe(call).unwrap();
    assert_eq!(drained(&mut sub), ["m1"]);
}

type Locked = std::rc::Rc<std::cell::RefCell<Option<(Instant, std::thread::JoinHandle<()>)>>>;

/// After this thread's next named arm, takes the store's lock and runs
/// `then` on another thread with its release: what the hook did and
/// when.
fn lock_after_arm(
    fx: &Fixture,
    then: impl FnOnce(std::sync::mpsc::Sender<()>) + Send + 'static,
) -> Locked {
    let store = fx.store();
    let locked = Locked::default();
    let hook = std::rc::Rc::clone(&locked);
    after_arm(move || {
        let (holder, release) = hold_lock(&store);
        let releaser = std::thread::spawn(move || {
            then(release);
            holder.join().unwrap();
        });
        *hook.borrow_mut() = Some((Instant::now(), releaser));
    });
    locked
}

/// R6 F8: a writer that takes the store's lock after a named watch's
/// preflight and arm, before its reader opens, and holds it past a read's
/// own wait (5 s): the re-arm waits for it and resumes after its kept
/// position, with no gap and nothing twice.
#[test]
fn a_named_watch_whose_reader_meets_a_held_lock_after_arming_resumes_after_its_kept_position() {
    let fx = Fixture::new("open-busy");
    let call = fx.call();
    kept(&fx, &call);
    fx.send("m2", "lane-a");
    fx.send("m3", "lane-a");
    let held = Duration::from_secs(6);
    let locked = lock_after_arm(&fx, move |release| {
        std::thread::sleep(held);
        drop(release);
    });
    let mut sub = subscribe(&call).expect("the re-arm waits for the writer");
    let (at, releaser) = locked
        .borrow_mut()
        .take()
        .expect("the lock was taken after arming");
    assert!(at.elapsed() >= held - Duration::from_millis(100));
    releaser.join().unwrap();
    assert_eq!(drained(&mut sub), ["m2", "m3"]);
}

/// R6 F14: a writer that takes the store's lock after a named watch arms
/// and lets go only once the call is cancelled, inside its reader's first
/// wait: the re-arm answers `api.draining`, not ready, and the next one
/// resumes after its kept position.
#[test]
fn a_named_rearm_cancelled_while_its_reader_waits_on_a_writer_answers_draining() {
    let fx = Fixture::new("open-cancel");
    let call = fx.call();
    kept(&fx, &call);
    fx.send("m2", "lane-a");
    let cancel = Arc::new(AtomicBool::new(false));
    let cancelled = fx.call_with(CallInputs {
        cancel: Some(Arc::clone(&cancel)),
        ..CallInputs::default()
    });
    // Both well inside the first read's own wait (5 s).
    let (cancel_at, release_at) = (Duration::from_millis(300), Duration::from_millis(800));
    let locked = lock_after_arm(&fx, move |release| {
        std::thread::sleep(cancel_at);
        crate::sub::cancel(&cancel);
        std::thread::sleep(release_at - cancel_at);
        drop(release);
    });
    let refused = subscribe(&cancelled).unwrap_err();
    let (at, releaser) = locked
        .borrow_mut()
        .take()
        .expect("the lock was taken after arming");
    assert!(at.elapsed() >= release_at - Duration::from_millis(100));
    releaser.join().unwrap();
    assert_eq!(
        refused.diagnostics[0].code,
        Code::ApiDraining,
        "{:?}",
        refused.diagnostics
    );
    let mut sub = subscribe(&call).unwrap();
    assert_eq!(drained(&mut sub), ["m2"]);
}
