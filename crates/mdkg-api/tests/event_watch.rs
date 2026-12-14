//! The API event stream in process (`mdkg_api::events`): a subscription
//! that reads the graph's events as `msg watch` selects them, and a named
//! watch that resumes after the position the store keeps for it, so
//! events written while no watch ran are read when it's opened again.

#![cfg(test)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mdkg_api::events::{self, EventWatch, IdleWal, StreamEvent, WatchRefusal, WatchRequest};
use mdkg_api::{
    CallInputs, Caller, Code, ErrorKind, Item, Kernel, OpenOptions, Options, Subscription,
    Transport, Upgrade,
};
use mdkg_coord_sqlite::mail::{Outgoing, Retention, To};
use mdkg_graph::intent::{Intent, Journal};
use mdkg_graph::refwrite::{Change, GraphLock, LockKind, LockMode, Request};
use serde_json::json;

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;

const GRAPH: &str = "01a10000-0000-7000-8000-000000000001";
const REF: &str = "refs/heads/mdkg-graph";

/// A throwaway checkout holding a format 0.7 graph and its store, removed
/// when dropped. Under `/tmp`, so the doorbell's sockets fit beside the
/// store.
struct Fixture(PathBuf);

impl Fixture {
    fn empty(name: &str) -> Self {
        Self::empty_under(Path::new("/tmp"), name)
    }

    /// [`Fixture::empty`] under `base`: the temporary folder for a test
    /// that doesn't need the doorbell's socket paths to fit.
    fn empty_under(base: &Path, name: &str) -> Self {
        let dir = base.join(format!(
            "mdkg-api-evw-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(std::fs::canonicalize(dir).unwrap())
    }

    fn new(name: &str) -> Self {
        Self::new_under(Path::new("/tmp"), name)
    }

    fn new_under(base: &Path, name: &str) -> Self {
        let fx = Self::empty_under(base, name);
        let dir = &fx.0;
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(
            dir.join(".mdkg/config.json"),
            json!({
                "schema_version": 3,
                "format_version": "0.7",
                "graph_id": GRAPH,
                "tool": "mdkg",
            })
            .to_string(),
        )
        .unwrap();
        test_git::init(dir, "main");
        std::fs::create_dir_all(fx.store().parent().unwrap()).unwrap();
        drop(mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap());
        fx
    }

    fn graph_ref(name: &str) -> Self {
        let fx = Self::new(name);
        commit(&fx.0, "code");
        git(&fx.0, &["config", "mdkg.graph.ref", REF]);
        let reference = mdkg_graph::graphref::resolve(&fx.0).unwrap().unwrap();
        let writer = reference
            .creator(&fx.0, LockMode::Local, GRAPH, "")
            .unwrap();
        writer
            .write(&Request {
                id: "seed".into(),
                base: None,
                changes: vec![Change::Put {
                    path: ".mdkg/config.json".into(),
                    bytes: std::fs::read(fx.0.join(".mdkg/config.json")).unwrap(),
                }],
                message: "graph".into(),
                trailers: vec![],
            })
            .unwrap();
        reference.complete_creation(&fx.0).unwrap();
        std::fs::remove_dir_all(fx.0.join(".mdkg")).unwrap();
        fx
    }

    /// Leaves a prepared anchor pinned, with the durable intent that
    /// lets replay publish it without a lease reservation.
    fn pending(&self) -> Intent {
        let reference = mdkg_graph::graphref::resolve(&self.0).unwrap().unwrap();
        let writer = reference.writer(&self.0, LockMode::Local).unwrap();
        let lock = writer.lock(LockKind::Exclusive).unwrap();
        let prepared = writer
            .prepare(
                &lock,
                &Request {
                    id: "replay".into(),
                    base: Some(writer.snapshot().unwrap()),
                    changes: vec![Change::Put {
                        path: ".mdkg/anchors/replay.json".into(),
                        bytes: b"{}\n".to_vec(),
                    }],
                    message: "anchor".into(),
                    trailers: vec![],
                },
            )
            .unwrap();
        let intent = Intent {
            prepared,
            message: "anchor".into(),
            actor: "rules".into(),
            leases: vec![],
            op: "anchor".into(),
        };
        Journal::open(&self.0.join(".git"))
            .unwrap()
            .record(&intent)
            .unwrap();
        intent
    }

    fn store(&self) -> PathBuf {
        self.0.join(".git/mdkg/coord.sqlite")
    }

    fn call_as(&self, actor: &str) -> mdkg_api::Call {
        let kernel = Kernel::new(Options::default());
        let graph = kernel.open(&self.0, OpenOptions::default()).unwrap();
        graph
            .call(mdkg_api::Caller {
                actor: Some(actor.into()),
                ..mdkg_api::Caller::this_process()
            })
            .unwrap()
    }

    fn call(&self) -> mdkg_api::Call {
        self.call_as("rules")
    }

    /// [`Fixture::call`] with the interface's `inputs` (a cancel, a deadline).
    fn call_with(&self, inputs: mdkg_api::CallInputs) -> mdkg_api::Call {
        let kernel = Kernel::new(Options::default());
        let graph = kernel.open(&self.0, OpenOptions::default()).unwrap();
        graph
            .call_via_with(
                mdkg_api::Caller::this_process(),
                Some("rules".into()),
                mdkg_api::Transport::Library,
                None,
                inputs,
            )
            .unwrap()
    }

    fn send(&self, id: &str, to: &str) {
        send(&self.store(), id, to);
    }
}

/// Sends a note to `to` through the store at `path`, as `msg send` does:
/// one `mdkg.message.sent` event, and a ring of the doorbell.
fn send(path: &Path, id: &str, to: &str) {
    let mut store = mdkg_coord_sqlite::Store::open(path, 1000).unwrap();
    let out = Outgoing {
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
    };
    store.send(&out).unwrap();
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `watch` opened as a host opens it: `msg.watch` through the registry
/// ([`mdkg_api::Call::stream_as`]). A named watch keeps each event's
/// position once the next is asked for.
fn subscribe(
    call: &mdkg_api::Call,
    watch: &EventWatch,
) -> mdkg_api::sub::Subscribed<StreamEvent, WatchRefusal> {
    let from_start = watch.after.as_deref() == Some("start");
    let request = WatchRequest {
        after: watch.after.clone().filter(|_| !from_start),
        from_start,
        types: watch.types.clone(),
        channel: watch.channels.clone(),
        mailbox: watch.mailbox.clone(),
        agent: watch.agent.clone(),
        queue: watch.queue,
        watch: watch.name.clone(),
        heartbeat_secs: None,
        idle_wal: if watch.idle_wal {
            IdleWal::Wait
        } else {
            IdleWal::Refuse
        },
    };
    call.stream_as::<_, StreamEvent, WatchRefusal>("msg.watch", request)
}

fn sent() -> EventWatch {
    EventWatch {
        types: vec!["mdkg.message.sent".into()],
        ..EventWatch::default()
    }
}

fn named(name: &str) -> EventWatch {
    EventWatch {
        name: Some(name.into()),
        ..sent()
    }
}

/// The message an `mdkg.message.sent` event is about.
fn message(event: &StreamEvent) -> String {
    assert_eq!(event.kind, "mdkg.message.sent", "{event:?}");
    event
        .subjects
        .iter()
        .find_map(|s| s.strip_prefix("/v1/messages/"))
        .unwrap_or_else(|| panic!("no message subject in {event:?}"))
        .to_owned()
}

/// Every event that comes before the subscription idles for `idle`.
fn drain(sub: &mut Subscription<StreamEvent>, idle: Duration) -> Vec<StreamEvent> {
    let mut got = Vec::new();
    while let Some(item) = sub.next(Instant::now() + idle).unwrap() {
        match item {
            Item::Event(event) => got.push(event),
            _ => break,
        }
    }
    got
}

fn messages(events: &[StreamEvent]) -> Vec<String> {
    events.iter().map(message).collect()
}

const IDLE: Duration = Duration::from_millis(300);

#[test]
fn a_subscription_follows_new_events_it_selects_and_waits_for_a_ring() {
    let fx = Fixture::new("follow");
    fx.send("m0", "lane-a");
    let call = fx.call();
    let mut sub = subscribe(&call, &sent()).unwrap();
    // It starts at the head: what came before isn't read.
    assert!(drain(&mut sub, IDLE).is_empty());
    // A message sent from another thread wakes the wait at once, well
    // before its deadline.
    let store = fx.store();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        send(&store, "m1", "lane-a");
    });
    let started = Instant::now();
    let item = sub.next(Instant::now() + Duration::from_secs(20)).unwrap();
    sender.join().unwrap();
    let Some(Item::Event(event)) = item else {
        panic!("{item:?}")
    };
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(message(&event), "m1");
    assert_eq!(sub.cursor(), Some(event.cursor.as_str()));
    // A mailbox selection leaves out mail to others.
    let mut to_c = subscribe(
        &call,
        &EventWatch {
            mailbox: Some("lane-c".into()),
            ..sent()
        },
    )
    .unwrap();
    fx.send("m2", "lane-a");
    fx.send("m3", "lane-c");
    assert_eq!(messages(&drain(&mut to_c, IDLE)), ["m3"]);
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m2", "m3"]);
}

#[test]
fn a_filtered_backlog_longer_than_a_page_idles_before_it_drains() {
    let fx = Fixture::new("backlog");
    let call = fx.call();
    let mut to_c = subscribe(
        &call,
        &EventWatch {
            mailbox: Some("lane-c".into()),
            ..sent()
        },
    )
    .unwrap();
    // Several pages of mail the watch leaves out, then one it selects.
    for n in 0..600 {
        fx.send(&format!("a{n}"), "lane-a");
    }
    fx.send("c0", "lane-c");
    // A deadline already past: the caller hears back after a page (its
    // heartbeat, its stop), not after the whole backlog.
    let item = to_c.next(Instant::now()).unwrap();
    assert!(matches!(item, Some(Item::Idle)), "{item:?}");
    // Given time, it reads on to the mail it selects.
    assert_eq!(messages(&drain(&mut to_c, IDLE)), ["c0"]);
}

#[test]
fn a_named_watch_resumes_after_its_kept_position_with_what_came_while_down() {
    let fx = Fixture::new("resume");
    let call = fx.call();
    let watch = named("rules");
    let mut sub = subscribe(&call, &watch).unwrap();
    fx.send("m1", "lane-a");
    let got = drain(&mut sub, IDLE);
    assert_eq!(messages(&got), ["m1"]);
    events::keep(&call, &watch, &got[0].cursor).unwrap();
    drop(sub);
    // Sent while no watch ran.
    fx.send("m2", "lane-a");
    fx.send("m3", "lane-a");
    let mut sub = subscribe(&fx.call(), &watch).unwrap();
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m2", "m3"]);
}

#[test]
fn a_named_watch_binds_a_graph_ref_and_resumes_after_cache_catch_up() {
    let fx = Fixture::graph_ref("ref");
    let call = fx.call();
    let watch = named("rules");
    let manifest = fx.0.join(".git/mdkg/graph/cache.json");
    assert!(!manifest.exists());
    let opened = || {
        let before = mdkg_git::git_runs();
        let sub = subscribe(&call, &watch).unwrap();
        assert_eq!(mdkg_git::git_runs(), before, "the watch opens in process");
        assert!(
            GraphLock::try_exclusive(&fx.0.join(".git"), LockMode::Local)
                .unwrap()
                .is_some(),
            "the open released its graph lock"
        );
        sub
    };
    let mut sub = opened();
    fx.send("m1", "lane-a");
    let Some(Item::Event(first)) = sub.next(Instant::now()).unwrap() else {
        panic!("expected m1");
    };
    assert_eq!(message(&first), "m1");
    events::keep(&call, &watch, &first.cursor).unwrap();
    drop(sub);

    // Move the graph ref without refreshing the cache. This same call
    // should bind again and resume at its last kept cursor.
    let parent = git(&fx.0, &["rev-parse", REF]);
    let tree = git(&fx.0, &["rev-parse", &format!("{REF}^{{tree}}")]);
    let tip = test_git::commit_tree(&fx.0, &[&tree, "-p", &parent, "-m", "move"]);
    git(&fx.0, &["update-ref", REF, &tip, &parent]);
    fx.send("m2", "lane-a");
    let mut sub = opened();
    let Some(Item::Event(second)) = sub.next(Instant::now()).unwrap() else {
        panic!("expected m2");
    };
    assert_eq!(message(&second), "m2");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
    assert_eq!(manifest["commit"], tip);
    drop(sub);
    // A current cache also binds for a call only.
    drop(opened());
}

#[test]
fn a_linked_watch_replays_with_its_own_git_config_and_no_process() {
    const CASE: &str = "a_linked_watch_replays_with_its_own_git_config_and_no_process";
    const FIXTURE: &str = "MDKG_EVENT_WATCH_REPLAY_FIXTURE";
    let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        let fx = Fixture::graph_ref("replay");
        let intent = fx.pending();
        // Move the tip without touching the intent's path. Rebuilding the
        // prepared commit must also avoid ambient identity and dates.
        let parent = git(&fx.0, &["rev-parse", REF]);
        let tree = git(&fx.0, &["rev-parse", &format!("{REF}^{{tree}}")]);
        let moved = test_git::commit_tree(&fx.0, &[&tree, "-p", &parent, "-m", "move"]);
        git(&fx.0, &["update-ref", REF, &moved, &parent]);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CASE])
            .env(FIXTURE, &fx.0)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "branch.mdkg-graph.remote")
            .env("GIT_CONFIG_VALUE_0", "ambient")
            .env("GIT_COMMITTER_DATE", "invalid date")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        assert_eq!(
            git(&fx.0, &["rev-parse", &format!("{REF}^2")]),
            intent.prepared.commit
        );
        assert_eq!(
            git(
                &fx.0,
                &["show", &format!("{REF}:.mdkg/anchors/replay.json")]
            ),
            "{}"
        );
        return;
    };

    let graph = Kernel::new(Options::default())
        .open(&root, OpenOptions::default())
        .unwrap();
    let call = |inputs| {
        graph
            .call_via_with(
                Caller::this_process(),
                Some("rules".into()),
                Transport::Library,
                None,
                inputs,
            )
            .unwrap()
    };
    let journal = Journal::open(&root.join(".git")).unwrap();
    let watch = named("rules");
    let config = root.join("captured.gitconfig");
    std::fs::write(&config, "[include]\npath = ~/tracking.gitconfig\n").unwrap();
    std::fs::write(
        root.join("tracking.gitconfig"),
        "[branch \"mdkg-graph\"]\nremote = captured\n",
    )
    .unwrap();
    let mut inputs = CallInputs::default();
    inputs.env.home = Some(root.clone());
    inputs.git_config_files = Some(vec![config]);
    let before = mdkg_git::git_runs();
    let Err(refused) = subscribe(&call(inputs), &watch) else {
        panic!("captured tracking config should refuse the replay");
    };
    assert_eq!(
        refused.diagnostics[0].code,
        Code::GraphWriteInvalid,
        "{refused:?}"
    );
    assert!(journal.load("replay").unwrap().is_some());
    let mut sub = subscribe(&call(CallInputs::default()), &watch).unwrap();
    assert!(
        journal.load("replay").unwrap().is_none(),
        "{:?}",
        sub.take_notes()
    );
    assert_eq!(mdkg_git::git_runs(), before, "both checks ran in process");
}

#[test]
fn binding_refuses_to_upgrade_a_store_during_replay() {
    let fx = Fixture::graph_ref("upgrade");
    let intent = fx.pending();
    let graph = Kernel::new(Options::default())
        .open(&fx.0, OpenOptions::default().upgrade(Upgrade::Refuse))
        .unwrap();
    let store = fx.store();
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute("UPDATE meta SET value = '2' WHERE key = 'msg_schema'", [])
        .unwrap();
    let upgrade = || mdkg_coord_sqlite::check_on_open(&store).unwrap().upgrade;
    assert!(upgrade().is_some());
    let error = mdkg_coord_sqlite::with_store_upgrade(Upgrade::Allow, || {
        graph.bind_call_files(&CallInputs::default(), Transport::Library, &mut Vec::new())
    })
    .unwrap_err();
    assert_eq!(error.diagnostic.code, Code::CoordStoreFailed);
    assert!(
        error
            .diagnostic
            .message
            .contains("didn't allow store upgrades")
    );
    assert!(upgrade().is_some(), "the store remains old");
    let journal = Journal::open(&fx.0.join(".git")).unwrap();
    assert_eq!(journal.pending().unwrap(), [intent]);
}

#[test]
fn a_refreshed_binding_holds_the_cache_until_the_guard_drops() {
    let fx = Fixture::graph_ref("lock");
    let graph = Kernel::new(Options::default())
        .open(&fx.0, OpenOptions::default())
        .unwrap();
    let cache_lock = graph
        .bind_call_files(&CallInputs::default(), Transport::Library, &mut Vec::new())
        .unwrap()
        .unwrap();
    let exclusive = || GraphLock::try_exclusive(&fx.0.join(".git"), LockMode::Local).unwrap();
    assert!(
        exclusive().is_none(),
        "the refreshed cache is locked for reading"
    );
    drop(cache_lock);
    assert!(
        exclusive().is_some(),
        "dropping the binding releases its lock"
    );
}

#[test]
fn a_watch_that_stops_before_keeping_gets_the_event_again() {
    let fx = Fixture::new("again");
    let call = fx.call();
    let watch = named("rules");
    let mut sub = subscribe(&call, &watch).unwrap();
    fx.send("m1", "lane-a");
    // Given, and stopped before asking for the next: never kept.
    let item = sub.next(Instant::now() + Duration::from_secs(20)).unwrap();
    let Some(Item::Event(event)) = item else {
        panic!("{item:?}")
    };
    assert_eq!(message(&event), "m1");
    drop(sub);
    let mut sub = subscribe(&call, &watch).unwrap();
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m1"]);
}

#[test]
fn a_new_named_watch_keeps_the_head_it_starts_from() {
    let fx = Fixture::new("arm");
    fx.send("m0", "lane-a");
    let call = fx.call();
    let watch = named("rules");
    // Armed, then stopped before reading anything.
    drop(subscribe(&call, &watch).unwrap());
    fx.send("m1", "lane-a");
    let mut sub = subscribe(&call, &watch).unwrap();
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m1"]);
}

#[test]
fn names_actors_and_selections_keep_their_own_positions() {
    let fx = Fixture::new("apart");
    let call = fx.call();
    let watch = named("rules");
    let other_name = named("audit");
    let other_selection = EventWatch {
        mailbox: Some("lane-a".into()),
        ..named("rules")
    };
    for w in [&watch, &other_name, &other_selection] {
        drop(subscribe(&call, w).unwrap());
    }
    drop(subscribe(&fx.call_as("other"), &watch).unwrap());
    fx.send("m1", "lane-a");
    let mut sub = subscribe(&call, &watch).unwrap();
    let got = drain(&mut sub, IDLE);
    events::keep(&call, &watch, &got[0].cursor).unwrap();
    for (call, w) in [
        (fx.call(), &other_name),
        (fx.call(), &other_selection),
        (fx.call_as("other"), &watch),
    ] {
        let mut sub = subscribe(&call, w).unwrap();
        assert_eq!(messages(&drain(&mut sub, IDLE)), ["m1"], "{w:?}");
    }
    let mut sub = subscribe(&call, &watch).unwrap();
    assert!(drain(&mut sub, IDLE).is_empty());
}

#[test]
fn mail_sent_while_a_watch_rearms_is_read_once_with_no_gap() {
    let fx = Fixture::new("rearm");
    let call = fx.call();
    let watch = named("rules");
    drop(subscribe(&call, &watch).unwrap());
    const N: usize = 40;
    let store = fx.store();
    let sender = std::thread::spawn(move || {
        for i in 0..N {
            send(&store, &format!("m{i:02}"), "lane-a");
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let mut got = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while got.len() < N && Instant::now() < deadline {
        // Each arm reads at most a few events, keeping each as it's
        // handled, then stops: the next arm resumes after the last kept.
        let mut sub = subscribe(&call, &watch).unwrap();
        for _ in 0..3 {
            match sub
                .next(Instant::now() + Duration::from_millis(200))
                .unwrap()
            {
                Some(Item::Event(event)) => {
                    events::keep(&call, &watch, &event.cursor).unwrap();
                    got.push(message(&event));
                }
                _ => break,
            }
        }
    }
    sender.join().unwrap();
    let want: Vec<String> = (0..N).map(|i| format!("m{i:02}")).collect();
    assert_eq!(got, want);
}

/// A re-arm that meets a sender opening the store, between making its
/// -wal and its -shm, waits for the sender instead of refusing the read
/// as one that would create the missing side (`store.read_would_create`).
#[test]
fn a_watch_rearmed_while_a_sender_makes_its_side_files_waits_for_them() {
    let fx = Fixture::new("rearm-sides");
    let call = fx.call();
    let watch = named("rules");
    drop(subscribe(&call, &watch).unwrap());
    fx.send("m1", "lane-a");
    let store = fx.store();
    let side = |end: &str| PathBuf::from(format!("{}{end}", store.display()));
    assert!(
        !side("-wal").exists() && !side("-shm").exists(),
        "the store is idle between sends"
    );
    std::fs::File::create(side("-wal")).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let sender = std::thread::spawn({
        let store = store.clone();
        move || {
            std::thread::sleep(Duration::from_millis(150));
            let conn = rusqlite::Connection::open(&store).unwrap();
            let _: i64 = conn
                .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
                .unwrap();
            done_rx.recv().ok();
        }
    });
    let mut sub = subscribe(&call, &watch).expect("the re-arm waits for the sender");
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m1"]);
    drop(sub);
    done_tx.send(()).unwrap();
    sender.join().unwrap();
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

/// A named watch re-armed while a writer holds the store's lock
/// past a read's own wait (5 s), so its preflight is busy, waits for the
/// writer instead of refusing, and resumes after its kept position: what
/// came while it was down, once.
#[test]
fn a_named_watch_rearmed_under_a_held_lock_resumes_after_its_kept_position() {
    let fx = Fixture::new("rearm-busy");
    let call = fx.call();
    let watch = named("rules");
    drop(subscribe(&call, &watch).unwrap());
    fx.send("m1", "lane-a");
    let mut sub = subscribe(&call, &watch).unwrap();
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m1"]);
    drop(sub);
    fx.send("m2", "lane-a");
    fx.send("m3", "lane-a");
    let (holder, release) = hold_lock(&fx.store());
    let held = Duration::from_secs(6);
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(held);
        drop(release);
    });
    let started = Instant::now();
    let mut sub = subscribe(&call, &watch).expect("the re-arm waits for the writer");
    assert!(started.elapsed() >= held - Duration::from_millis(100));
    releaser.join().unwrap();
    holder.join().unwrap();
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m2", "m3"]);
}

/// A named re-arm cancelled, or past its deadline, before it arms
/// answers `api.draining` and keeps nothing, its `after` included; so does
/// one whose preflight meets a held lock until its deadline.
#[test]
fn a_named_rearm_stopped_before_arming_keeps_nothing_and_answers_draining() {
    let fx = Fixture::new("rearm-stopped");
    let call = fx.call();
    let watch = named("rules");
    drop(subscribe(&call, &watch).unwrap());
    fx.send("m1", "lane-a");
    fx.send("m2", "lane-a");
    let from_start = EventWatch {
        after: Some("start".into()),
        ..sent()
    };
    let m1 = drain(&mut subscribe(&call, &from_start).unwrap(), IDLE)[0]
        .cursor
        .clone();
    let moved = EventWatch {
        after: Some(m1),
        ..named("rules")
    };
    let draining = |call: &mdkg_api::Call| {
        let refused = subscribe(call, &moved).unwrap_err();
        assert_eq!(
            refused.diagnostics[0].code,
            Code::ApiDraining,
            "{:?}",
            refused.diagnostics
        );
    };
    let mut cancelled = mdkg_api::CallInputs::default();
    cancelled.cancel = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        true,
    )));
    draining(&fx.call_with(cancelled));
    let mut expired = mdkg_api::CallInputs::default();
    expired.deadline = Some(Instant::now());
    draining(&fx.call_with(expired));
    let mut sub = subscribe(&call, &watch).unwrap();
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m1", "m2"]);
    drop(sub);
    // Busy to its deadline: the kept position is read from the store, as
    // the test's lock holder can leave a side file a read would refuse.
    let kept = || -> i64 {
        let conn = rusqlite::Connection::open(fx.store()).unwrap();
        conn.query_row("SELECT position FROM watch_cursors", [], |r| r.get(0))
            .unwrap()
    };
    let before = kept();
    let mut timed = mdkg_api::CallInputs::default();
    timed.deadline = Some(Instant::now() + Duration::from_secs(1));
    let timed = fx.call_with(timed);
    let (holder, release) = hold_lock(&fx.store());
    let started = Instant::now();
    draining(&timed);
    let took = started.elapsed();
    drop(release);
    holder.join().unwrap();
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(kept(), before);
}

/// A one-second wait under a writer holding the store's lock
/// answers no event by about its deadline, from the request's cursor,
/// with no idle-WAL note: the store's waits end at the caller's deadline.
#[test]
fn a_timed_wait_under_a_held_lock_answers_by_its_deadline() {
    let fx = Fixture::new("wait-held");
    let call = fx.call();
    fx.send("m1", "lane-a");
    let from = wait(&call, &for_agent("l-one", None, 0))
        .data
        .unwrap()
        .cursor;
    assert!(from.is_some());
    let (holder, release) = hold_lock(&fx.store());
    let started = Instant::now();
    let report = wait(&call, &for_agent("l-one", from.clone(), 1));
    let took = started.elapsed();
    drop(release);
    holder.join().unwrap();
    assert!(report.failure.is_none(), "{:?}", report.diagnostics);
    assert!(took >= Duration::from_secs(1), "{took:?}");
    // Well under the 15 s it took before its reads ended at the deadline,
    // with room for a loaded machine.
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|d| d.code == Code::StoreReadIdleWal),
        "{:?}",
        report.diagnostics
    );
    let data = report.data.unwrap();
    assert!(data.event.is_none(), "{:?}", data.event);
    assert_eq!(data.cursor, from);
}

/// A rollback journal takes the normal SQLite read-only open path even
/// with store writes allowed. Hold a writer there with an unread event
/// already in the log, and check both modes of `events wait`.
fn wait_under_a_held_rollback_lock(timeout: u64) {
    use mdkg_api::GraphRef as _;

    let fx = Fixture::new_under(&std::env::temp_dir(), "wait-lock");
    let call = fx.call();
    fx.send("m1", "lane-a");
    let cursor = wait(&call, &for_agent("lane-a", None, 0))
        .data
        .unwrap()
        .cursor;
    assert!(cursor.is_some());
    fx.send("m2", "lane-a");
    let conn = rusqlite::Connection::open(fx.store()).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    drop(conn);

    let op = mdkg_api::find("events.wait").unwrap();
    let kernel = Kernel::new(Options::default());
    let open_call = |read_only| {
        let graph = kernel
            .open_for(
                &fx.0,
                OpenOptions::default().read_only(read_only),
                op,
                &CallInputs::default(),
            )
            .unwrap();
        let call = graph
            .call_via_with(
                Caller::this_process(),
                Some("rules".into()),
                Transport::Cli,
                None,
                CallInputs::default(),
            )
            .unwrap();
        assert_eq!(call.read_only(), read_only);
        call
    };
    let request = for_agent("lane-a", cursor.clone(), timeout);
    let (holder, release) = hold_lock(&fx.store());
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(8));
        drop(release);
    });
    for read_only in [false, true] {
        let started = Instant::now();
        let report = wait(&open_call(read_only), &request);
        let elapsed = started.elapsed();
        eprintln!("timeout={timeout}, read_only={read_only}: {elapsed:?}");
        assert!(report.failure.is_none(), "{:?}", report.diagnostics);
        assert!(elapsed >= Duration::from_secs(timeout), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(timeout + 1), "{elapsed:?}");
        let data = report.data.unwrap();
        assert!(data.event.is_none(), "{:?}", data.event);
        assert_eq!(data.cursor, cursor);
    }
    releaser.join().unwrap();
    holder.join().unwrap();
    for read_only in [false, true] {
        let report = wait(
            &open_call(read_only),
            &for_agent("lane-a", cursor.clone(), 0),
        );
        let event = report.data.unwrap().event.unwrap();
        assert!(event.subjects.contains(&"/v1/messages/m2".to_owned()));
    }
}

#[test]
fn a_one_second_wait_bounds_sqlite_busy_on_read_only_opens() {
    wait_under_a_held_rollback_lock(1);
}

#[test]
fn a_zero_second_wait_preserves_the_cursor_under_a_held_lock() {
    wait_under_a_held_rollback_lock(0);
}

#[test]
fn a_cursor_the_log_cant_resume_after_is_refused_with_the_head() {
    let fx = Fixture::new("refuse");
    let call = fx.call();
    let watch = named("rules");
    let (error, head) = events::keep(&call, &watch, "not-a-cursor").unwrap_err();
    assert_eq!(error.diagnostic.code, Code::ApiBadCursor);
    let head = head.expect("the head");
    // A kept position past the log's head (as no store of its own can
    // keep, so written by hand): the next arm refuses it with the head,
    // and doesn't skip past it.
    drop(subscribe(&call, &watch).unwrap());
    let conn = rusqlite::Connection::open(fx.store()).unwrap();
    let rewritten = conn
        .execute("UPDATE watch_cursors SET position = 1000000", [])
        .unwrap();
    assert_eq!(rewritten, 1);
    drop(conn);
    let refused = subscribe(&call, &watch).unwrap_err();
    assert_eq!(refused.failure, Some(ErrorKind::Conflict));
    assert_eq!(refused.diagnostics[0].code, Code::ApiCursorReset);
    assert_eq!(
        refused.data.and_then(|d| d.head).as_deref(),
        Some(head.as_str())
    );
    let foreign = {
        let parts: Vec<&str> = head.split('.').collect();
        format!("c1.{}.{}", "f".repeat(32), parts[2..].join("."))
    };
    let (error, _) = events::keep(&call, &watch, &foreign).unwrap_err();
    assert_eq!(error.diagnostic.code, Code::ApiCursorForeign);
    // An unnamed watch from a cursor it never got is refused the same way.
    let unnamed = EventWatch {
        after: Some(foreign),
        ..sent()
    };
    assert!(subscribe(&call, &unnamed).is_err());
}

#[test]
fn only_a_named_watch_with_an_actor_keeps_a_position() {
    let fx = Fixture::new("unnamed");
    let call = fx.call();
    let sub = subscribe(&call, &sent()).unwrap();
    let cursor = sub.cursor().unwrap().to_owned();
    let (error, _) = events::keep(&call, &sent(), &cursor).unwrap_err();
    assert_eq!(error.diagnostic.code, Code::UsageInvalidArguments);
}

/// Real scale (run by hand, `--run-ignored only`): with
/// `MDKG_EVENT_WATCH_SCALE_STORE` naming a copy of a large coordinator
/// store (never a live one), a named watch on a copy of that copy opens
/// twice through a host whose build names a clean commit. The first open
/// replays the log and saves replay states; the second starts from the
/// nearest save, so it replays at most a thousand records.
#[test]
#[ignore]
fn a_named_watch_opens_fast_at_real_scale_once_replay_states_are_saved() {
    let Some(copy) = std::env::var_os("MDKG_EVENT_WATCH_SCALE_STORE") else {
        eprintln!("MDKG_EVENT_WATCH_SCALE_STORE is unset: nothing to measure");
        return;
    };
    let fx = Fixture::new("scale");
    std::fs::copy(copy, fx.store()).unwrap();
    let mut options = Options::default();
    options.build = mdkg_session::builds::Build {
        version: "scale".into(),
        commit: "0".repeat(40),
        dirty: Some(false),
        built: "scale".into(),
    };
    let kernel = Kernel::new(options);
    let graph = kernel.open(&fx.0, OpenOptions::default()).unwrap();
    let call = graph
        .call(mdkg_api::Caller {
            actor: Some("rules".into()),
            ..mdkg_api::Caller::this_process()
        })
        .unwrap();
    let watch = named("rules");
    let mut opens = Vec::new();
    for _ in 0..2 {
        let started = Instant::now();
        let mut sub = subscribe(&call, &watch).unwrap();
        opens.push(started.elapsed());
        let looked = Instant::now();
        assert!(drain(&mut sub, Duration::from_millis(1)).is_empty());
        eprintln!(
            "subscribe {:?}, first look {:?}",
            opens.last().unwrap(),
            looked.elapsed()
        );
    }
    assert!(opens[1] < Duration::from_secs(5), "{opens:?}");
}

/// Runs git in the fixture's checkout with no user or system config.
fn git(at: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(at)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn commit(at: &Path, msg: &str) -> String {
    test_git::commit(at, &["-q", "--allow-empty", "-m", msg]);
    git(at, &["rev-parse", "HEAD"])
}

fn heads() -> EventWatch {
    EventWatch {
        types: vec!["mdkg.graph.head_changed".into()],
        ..EventWatch::default()
    }
}

/// The head an `mdkg.graph.head_changed` event names.
fn head(event: &StreamEvent) -> Option<String> {
    assert_eq!(event.kind, "mdkg.graph.head_changed", "{event:?}");
    assert!(!event.durable, "{event:?}");
    assert_eq!(event.subjects, [format!("/v1/graphs/{GRAPH}")], "{event:?}");
    assert_eq!(event.data["graph"], GRAPH, "{event:?}");
    event.data["head"].as_str().map(str::to_owned)
}

/// A watch that selects the head's moves gets one
/// event naming the head it starts from (null while it names no commit)
/// and one at each move, found by the ref's folder watch with no store
/// write and no timer; one that leaves them out gets none.
#[test]
fn a_subscription_announces_the_graph_head_at_its_start_and_on_each_move() {
    let fx = Fixture::new("head");
    let call = fx.call();
    let mut sub = subscribe(&call, &heads()).unwrap();
    let mut messages_only = subscribe(&call, &sent()).unwrap();
    let mut both = subscribe(&call, &EventWatch::default()).unwrap();
    let start = drain(&mut sub, IDLE);
    assert_eq!(start.len(), 1, "{start:?}");
    assert_eq!(head(&start[0]), None);
    assert_eq!(sub.cursor(), Some(start[0].cursor.as_str()));
    // A commit from another thread wakes the wait well before its
    // deadline: nothing writes to the store, so the folder watch rang.
    let top = fx.0.clone();
    let committer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        commit(&top, "one")
    });
    let started = Instant::now();
    let item = sub.next(Instant::now() + Duration::from_secs(20)).unwrap();
    let one = committer.join().unwrap();
    let Some(Item::Event(event)) = item else {
        panic!("{item:?}")
    };
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(head(&event), Some(one.clone()));
    let two = commit(&fx.0, "two");
    let moved = drain(&mut sub, IDLE);
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(head(&moved[0]), Some(two.clone()));
    // An idle head gives nothing more.
    assert!(drain(&mut sub, IDLE).is_empty());
    let notes = sub.take_notes();
    assert!(
        !notes.iter().any(|n| n.code == Code::MsgHeadWatchOff),
        "{notes:?}"
    );
    // Messages only: no head event, ever.
    fx.send("m1", "lane-a");
    assert_eq!(messages(&drain(&mut messages_only, IDLE)), ["m1"]);
    // Every type: the start, the message and the head's latest.
    let got = drain(&mut both, IDLE);
    let kinds: Vec<&str> = got.iter().map(|e| e.kind.as_str()).collect();
    assert!(kinds.contains(&"mdkg.message.sent"), "{kinds:?}");
    assert_eq!(
        got.iter()
            .rfind(|e| e.kind == "mdkg.graph.head_changed")
            .map(head),
        Some(Some(two))
    );
}

/// A watch whose reader passes over a saved replay state (here one in
/// another replay format) says so once, as a note, and reads the same
/// events (the merge of the cold pair's `msg watch` note into the moved
/// watch).
#[test]
fn a_watch_that_passes_over_a_saved_replay_state_notes_it_once() {
    let fx = Fixture::new("passed");
    for id in ["m0", "m1", "m2"] {
        fx.send(id, "lane-a");
    }
    let call = fx.call();
    let all = EventWatch {
        after: Some("start".into()),
        ..sent()
    };
    let mut sub = subscribe(&call, &all).unwrap();
    let events = drain(&mut sub, IDLE);
    assert_eq!(messages(&events), ["m0", "m1", "m2"]);
    assert!(
        !sub.take_notes()
            .iter()
            .any(|n| n.code == Code::MsgReplayPassedOver),
        "no saves, nothing to explain"
    );
    drop(sub);
    let conn = rusqlite::Connection::open(fx.store()).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS event_checkpoints (version TEXT NOT NULL, \
         seq INTEGER NOT NULL, hash TEXT NOT NULL, replay TEXT NOT NULL, \
         PRIMARY KEY (version, seq)) WITHOUT ROWID; \
         DELETE FROM event_checkpoints; \
         INSERT INTO event_checkpoints VALUES ('format-1', 1, 'sha256:0', '{}');",
    )
    .unwrap();
    drop(conn);
    let from_m0 = EventWatch {
        after: Some(events[0].cursor.clone()),
        ..sent()
    };
    let mut sub = subscribe(&call, &from_m0).unwrap();
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["m1", "m2"]);
    let passed: Vec<_> = sub
        .take_notes()
        .into_iter()
        .filter(|n| n.code == Code::MsgReplayPassedOver)
        .collect();
    assert_eq!(passed.len(), 1, "{passed:?}");
    assert!(passed[0].message.contains("replay format 1"), "{passed:?}");
    assert!(
        !sub.take_notes()
            .iter()
            .any(|n| n.code == Code::MsgReplayPassedOver),
        "taken once"
    );
}

/// Enqueues an item for `agent` through the store at `path`, as the agent
/// service does under incarnation 1: one `mdkg.queue.open` event.
fn enqueue(path: &Path, key: &str, agent: &str) {
    use mdkg_coord_sqlite::queue::EnqueueSpec;
    let mut store = mdkg_coord_sqlite::Store::open(path, 1000).unwrap();
    let spec = EnqueueSpec {
        key: key.into(),
        kind: "review_requested".into(),
        class: "review".into(),
        priority: 1,
        subject: "task-1".into(),
        handler: "rule".into(),
        agent: Some(agent.into()),
        deadline_ms: None,
    };
    let id = format!("01a1e700-0000-7000-8000-{:012}", key.len());
    store.queue_enqueue("svc", 1, &spec, 2, || id).unwrap();
}

fn for_agent(agent: &str, after: Option<String>, timeout: u64) -> serde_json::Value {
    json!({"agent": agent, "after": after, "timeout": timeout})
}

/// `events.wait` on `body` through the registry's handler, as every
/// interface runs it, its data decoded.
fn wait(call: &mdkg_api::Call, body: &serde_json::Value) -> mdkg_api::Report<events::WaitData> {
    let op = mdkg_api::find("events.wait").expect("wait's row");
    let r = call.run(
        op.name,
        &mdkg_api::Request {
            op: op.name,
            body: body.clone(),
        },
    );
    mdkg_api::Report {
        data: r
            .data
            .map(|d| serde_json::from_value(d).expect("wait's data")),
        diagnostics: r.diagnostics,
        failure: r.failure,
        busy: r.busy,
    }
}

#[test]
fn events_wait_queue_filter_delivers_the_next_queue_commit_for_the_agent() {
    let fx = Fixture::new("queue-filter");
    let mut store = mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap();
    store.session_boot("svc", "boot-a", Some(7), 1).unwrap();
    fx.send("to-worker", "worker");
    enqueue(&fx.store(), "other", "peer");
    enqueue(&fx.store(), "assigned", "worker");
    let report = wait(
        &fx.call(),
        &json!({
            "queue":true, "agent":"worker", "after":"start", "timeout":1
        }),
    );
    assert!(report.failure.is_none(), "{:?}", report.diagnostics);
    let data = report.data.unwrap();
    let event = data.event.unwrap();
    assert_eq!(event.kind, mdkg_api::host::event_type::QUEUE_OPEN);
    assert!(event.subjects.contains(&"/v1/agents/worker".to_owned()));
    assert_eq!(data.cursor.as_deref(), Some(event.cursor.as_str()));
}

/// `events.wait` blocks until the first event for the agent after
/// its cursor, here a queue item enqueued for it while it waits, past
/// another agent's item and mail, and answers it with the cursor to wait
/// from next; mail to the agent's mailbox wakes it too.
#[test]
fn a_queue_item_for_an_agent_wakes_its_wait() {
    let fx = Fixture::new("wait-queue");
    {
        let mut store = mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap();
        store.session_boot("svc", "boot-a", Some(7), 1).unwrap();
    }
    let call = fx.call();
    // The cursor to wait from: a wait of no time answers none, and where
    // it started.
    let now = wait(&call, &for_agent("l-one", None, 0));
    assert!(now.failure.is_none(), "{:?}", now.diagnostics);
    let now = now.data.unwrap();
    assert!(now.event.is_none());
    let cursor = now.cursor.expect("a cursor to wait from");
    let path = fx.store();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        enqueue(&path, "other", "l-two");
        send(&path, "to-l-two", "l-two");
        enqueue(&path, "mine-1", "l-one");
    });
    let started = Instant::now();
    let report = wait(&call, &for_agent("l-one", Some(cursor), 30));
    writer.join().unwrap();
    assert!(report.failure.is_none(), "{:?}", report.diagnostics);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "woken, not timed out"
    );
    let data = report.data.unwrap();
    let event = data.event.expect("the queue item's event");
    assert_eq!(event.kind, "mdkg.queue.open");
    assert!(
        event.subjects.contains(&"/v1/agents/l-one".to_owned()),
        "{event:?}"
    );
    assert_eq!(data.cursor.as_deref(), Some(event.cursor.as_str()));
    // From that cursor, the agent's mail is next.
    fx.send("to-l-one", "l-one");
    let next = wait(&call, &for_agent("l-one", data.cursor, 5))
        .data
        .unwrap();
    assert_eq!(message(&next.event.expect("the agent's mail")), "to-l-one");
}

/// K3 R3: a wait that nothing it selects reaches by its timeout answers
/// no event, ok, with the cursor past what it read and left out: the
/// next wait from there reads none of it again.
#[test]
fn a_wait_that_times_out_answers_no_event() {
    let fx = Fixture::new("wait-timeout");
    let call = fx.call();
    let from = wait(&call, &for_agent("l-one", None, 0))
        .data
        .unwrap()
        .cursor;
    fx.send("to-l-two", "l-two");
    let started = Instant::now();
    let report = wait(&call, &for_agent("l-one", from.clone(), 1));
    assert!(report.failure.is_none(), "{:?}", report.diagnostics);
    assert!(started.elapsed() >= Duration::from_secs(1));
    let data = report.data.unwrap();
    assert!(data.event.is_none(), "{:?}", data.event);
    assert_ne!(data.cursor, from, "past the other agent's mail");
    let again = wait(&call, &for_agent("l-two", data.cursor, 0));
    assert!(again.data.unwrap().event.is_none(), "nothing read again");
    // A bad agent name, and an empty cursor, are refused.
    let bad = wait(&call, &for_agent("Bad Name", None, 0));
    assert_eq!(bad.failure, Some(ErrorKind::Usage));
    let empty = wait(&call, &for_agent("l-one", Some(String::new()), 0));
    assert_eq!(empty.failure, Some(ErrorKind::Usage));
}

/// The interface's cancel (serve's client gone, MCP's
/// cancel) is an event: an idle cancellable wait takes no timed look at
/// the flag while it waits, and the cancel's ring stops it at once,
/// answering `api.draining`.
#[test]
fn a_cancelled_wait_answers_draining_with_no_timed_looks() {
    use mdkg_coord_sqlite::wake;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let fx = Fixture::new("wait-cancel");
    let kernel = Kernel::new(Options::default());
    let graph = kernel.open(&fx.0, OpenOptions::default()).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut inputs = mdkg_api::CallInputs::default();
    inputs.cancel = Some(Arc::clone(&cancel));
    let call = graph
        .call_via_with(
            mdkg_api::Caller::this_process(),
            Some("rules".into()),
            mdkg_api::Transport::Library,
            None,
            inputs,
        )
        .unwrap();
    let flag = Arc::clone(&cancel);
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        let looks = wake::health().stop_looks;
        let at = Instant::now();
        mdkg_api::sub::cancel(&flag);
        (looks, at)
    });
    let looks_before = wake::health().stop_looks;
    let report = wait(&call, &for_agent("l-one", None, 60));
    let stopped = Instant::now();
    let (looks_idle, cancelled_at) = canceller.join().unwrap();
    assert_eq!(
        looks_idle - looks_before,
        0,
        "an idle cancellable wait looked at its flag on a timer"
    );
    assert!(
        stopped.duration_since(cancelled_at) < Duration::from_millis(150),
        "the cancel's ring stopped it: {:?}",
        stopped.duration_since(cancelled_at)
    );
    assert_eq!(
        report.diagnostics.first().map(|d| d.code),
        Some(Code::ApiDraining),
        "{:?}",
        report.diagnostics
    );
}

#[test]
fn a_cancellable_inbox_wait_is_quiet_and_cancel_rings_it() {
    check_inbox_cancellation(
        "a_cancellable_inbox_wait_is_quiet_and_cancel_rings_it",
        InboxBell::Armed,
        InboxCancel::Ring,
    );
}

#[test]
fn cancelling_an_armed_inbox_wakes_it_after_the_doorbell_directory_is_removed() {
    check_inbox_cancellation(
        "cancelling_an_armed_inbox_wakes_it_after_the_doorbell_directory_is_removed",
        InboxBell::Removed,
        InboxCancel::Ring,
    );
}

#[test]
fn cancelling_a_polling_inbox_wakes_it_without_stop_looks() {
    check_inbox_cancellation(
        "cancelling_a_polling_inbox_wakes_it_without_stop_looks",
        InboxBell::Polling,
        InboxCancel::Ring,
    );
}

#[test]
fn setting_the_inbox_cancel_flag_without_ringing_needs_a_timer_wake() {
    check_inbox_cancellation(
        "setting_the_inbox_cancel_flag_without_ringing_needs_a_timer_wake",
        InboxBell::Polling,
        InboxCancel::FlagOnly,
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InboxBell {
    Armed,
    Removed,
    Polling,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InboxCancel {
    Ring,
    FlagOnly,
}

fn check_inbox_cancellation(case: &str, bell: InboxBell, cancel: InboxCancel) {
    use mdkg_coord_sqlite::wake;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Run alone so the process-wide wake counters measure this wait.
    const ISOLATED: &str = "MDKG_TEST_IDLE_INBOX_WAIT";
    const TIMEOUT_SECS: u64 = 5;
    let polls = bell == InboxBell::Polling;
    if std::env::var_os(ISOLATED).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", case, "--test-threads", "4"])
            .env(ISOLATED, "1");
        if polls {
            // Schedule the fallback poll after the deadline. If both are
            // overdue when the waiter runs again, the safety poll wins.
            child.env(wake::MODE_ENV, "poll").env(
                wake::POLL_ENV,
                Duration::from_secs(TIMEOUT_SECS + 1)
                    .as_millis()
                    .to_string(),
            );
        } else {
            child.env_remove(wake::MODE_ENV);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let fx = Fixture::new("idle-inbox");
    let graph = Kernel::new(Options::default())
        .open(&fx.0, OpenOptions::default())
        .unwrap();
    let flag = Arc::new(AtomicBool::new(false));
    let mut inputs = CallInputs::default();
    inputs.cancel = Some(Arc::clone(&flag));
    let call = graph
        .call_via_with(
            Caller::this_process(),
            Some("rules".into()),
            Transport::Mcp,
            None,
            inputs,
        )
        .unwrap();
    let store = fx.store();
    // B7's R1: a no-mark wait reuses an existing doorbell folder and never
    // makes one, so make it here as a writable waiter leaves it. Arming
    // without waiting leaves `wake::health` alone.
    drop(wake::Waiter::arm_for(&store, None));
    let before = wake::health();
    let canceller = std::thread::spawn(move || {
        let start = Instant::now();
        let armed = loop {
            let health = wake::health();
            if health.polls.is_some() || start.elapsed() >= Duration::from_secs(3) {
                break health;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if armed.polls == Some(polls) {
            std::thread::sleep(Duration::from_secs(1));
            if bell == InboxBell::Removed {
                let place = wake::place(&store);
                let dir = place.folder().expect("the armed inbox's socket folder");
                assert_eq!(wake::bound(dir), 1);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
        match cancel {
            InboxCancel::Ring => mdkg_api::sub::cancel(&flag),
            InboxCancel::FlagOnly => flag.store(true, Ordering::SeqCst),
        }
        armed
    });
    let report = call.run(
        "msg.wait",
        &mdkg_api::Request {
            op: "msg.wait",
            body: json!({"timeout": TIMEOUT_SECS, "no_mark": true}),
        },
    );
    let armed = canceller.join().unwrap();
    assert_eq!(
        armed.polls,
        Some(polls),
        "inbox doorbell: {:?}",
        armed.reason
    );
    let after = wake::health();
    assert_eq!(after.stop_looks, before.stop_looks, "timed stop checks");
    assert_eq!(after.rings, before.rings, "store doorbell rings");
    // The armed snapshot proves the waiter entered its blocking path. With
    // zero store rings, stop checks, or timer wakes, ApiDraining can only
    // come from the private cancel pipe returning Woke::Stopped.
    let timer_wakes =
        (after.safety_polls - before.safety_polls) + (after.deadlines - before.deadlines);
    assert_eq!(
        timer_wakes,
        u64::from(cancel == InboxCancel::FlagOnly),
        "inbox timer wakes: {after:?}"
    );
    // The flag-only control needs a timer wake. If the waiter checks the
    // flag before the canceller runs, it can reach its deadline uncancelled.
    let code = report.diagnostics.first().map(|d| d.code);
    assert!(
        code == Some(Code::ApiDraining)
            || cancel == InboxCancel::FlagOnly && code == Some(Code::MsgWaitTimeout),
        "{:?}",
        report.diagnostics,
    );
}

/// A backlog the selection leaves out, longer than a page
/// (256 records), doesn't hold a wait back. A wait of no time answers no
/// event with the cursor past what it read, so the next one reads on and
/// finds the match after 300 others, within two calls.
#[test]
fn a_filtered_backlog_longer_than_a_page_is_read_on_by_the_next_wait() {
    let fx = Fixture::new("wait-backlog");
    {
        let mut store = mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap();
        store.session_boot("svc", "boot-a", Some(7), 1).unwrap();
    }
    let call = fx.call();
    let from = wait(&call, &for_agent("l-one", None, 0))
        .data
        .unwrap()
        .cursor;
    for n in 0..300 {
        fx.send(&format!("other-{n}"), "l-two");
    }
    enqueue(&fx.store(), "mine-1", "l-one");
    let mut cursor = from;
    let mut calls = 0;
    let found = loop {
        calls += 1;
        assert!(calls <= 2, "not found within two waits");
        let data = wait(&call, &for_agent("l-one", cursor.clone(), 0))
            .data
            .expect("an answer");
        if let Some(event) = data.event {
            break event;
        }
        assert_ne!(data.cursor, cursor, "the next wait reads on, not again");
        cursor = data.cursor;
    };
    assert_eq!(found.kind, "mdkg.queue.open");
    assert!(found.subjects.contains(&"/v1/agents/l-one".to_owned()));
}

/// Build a separate client package so the compiler gives it only
/// `mdkg-api` in its extern prelude.
#[test]
fn an_api_only_host_can_name_event_types() {
    let host = Fixture::empty("host");
    let api = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = format!(
        "[package]\nname = \"event-host\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
         [workspace]\n[dependencies]\nmdkg-api = {{ path = {} }}\n",
        json!(api)
    );
    std::fs::write(host.0.join("Cargo.toml"), manifest).unwrap();
    std::fs::copy(api.join("../../Cargo.lock"), host.0.join("Cargo.lock")).unwrap();
    std::fs::create_dir(host.0.join("src")).unwrap();
    std::fs::write(
        host.0.join("src/main.rs"),
        r#"
use mdkg_api::host::event_type::*;

const TYPES: &[&str] = &[
    LEASE_PREFIX,
    LEASE_CLAIMED,
    LEASE_REFUSED,
    LEASE_RENEWED,
    LEASE_RELEASED,
    LEASE_HELD_BY_SESSION,
    LEASE_EXPIRED,
    LEASE_RECONCILED,
    CHANGESET_COMMITTED,
    CHANGESET_ABANDONED,
    MAIN_OBSERVED,
    NODE_STATUS_CHANGED,
    ENTRY_OPENED,
    ENTRY_CHANGED,
    LEDGER_SETTLED,
    RECORD_APPENDED,
    MESSAGE_PREFIX,
    MESSAGE_SENT,
    MESSAGE_ACKED,
    MESSAGE_PURGED,
    CHANNEL_CREATED,
    CHANNEL_JOINED,
    CHANNEL_LEFT,
    SESSION_BOOT,
    SESSION_PLANNED,
    SESSION_STARTING,
    SESSION_RUNNING,
    SESSION_WAITING,
    SESSION_DONE,
    SESSION_CLOSED,
    SESSION_INTERRUPTED,
    SESSION_HELD,
    SESSION_PARKED,
    QUEUE_OPEN,
    QUEUE_CLAIMED,
    QUEUE_DONE,
    QUEUE_CANCELLED,
    SUPERVISOR_PREFIX,
    SUPERVISOR_STARTED,
    SUPERVISOR_IDLE,
    SUPERVISOR_TURN_STARTED,
    SUPERVISOR_TURN_ENDED,
    SUPERVISOR_REFUSED,
    SUPERVISOR_FAULTED,
    SUPERVISOR_DRAINING,
    SUPERVISOR_EXITED,
    SUPERVISOR_STOPPED,
    SUPERVISOR_VANISHED,
    SUPERVISOR_RETRY_SCHEDULED,
    SUPERVISOR_NEEDS_PERSON,
    SUPERVISOR_SYNC_WAITED,
    SUPERVISOR_SYNC_FAILED,
    STREAM_HEARTBEAT,
    STREAM_ERROR,
    TURN_STARTED,
    TURN_ENDED,
    AGENT_DEFINED,
    MACHINE_ENROLL_REQUESTED,
    MACHINE_ENROLLED,
    HEAD_CHANGED,
];

fn watch(kind: &str) -> bool {
    match kind {
        HEAD_CHANGED | QUEUE_OPEN | SESSION_BOOT => true,
        other => TYPES.contains(&other),
    }
}

fn main() {
    let _ = watch("");
}
"#,
    )
    .unwrap();

    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| api.join("../../target"));
    let output = std::process::Command::new(env!("CARGO"))
        .args(["check", "--offline", "--quiet"])
        .arg("--target-dir")
        .arg(target)
        .current_dir(&host.0)
        .output()
        .expect("compile the API-only host");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Whether the store's `-wal` and `-shm` are there.
fn sides(store: &Path) -> (bool, bool) {
    let side = |end: &str| {
        let mut p = store.as_os_str().to_owned();
        p.push(end);
        PathBuf::from(p).exists()
    };
    (side("-wal"), side("-shm"))
}

fn idle_wait() -> EventWatch {
    EventWatch {
        idle_wal: true,
        ..sent()
    }
}

/// A normal scoped
/// `Kernel::open_for(..., OpenOptions::default().read_only(true), msg.watch)`
/// (with no special OpenOptions boolean) refuses `idle_wal=wait` with
/// `api.idle_wal_unsupported` BEFORE reading the store or taking a read mark
/// on BOTH an idle scoped graph and an active scoped graph. Without the mode
/// (`idle_wal=refuse`), an idle scoped graph still fails with
/// `store.read_idle_wal`.
#[test]
fn k8_a_scoped_read_only_graph_refuses_idle_wal_wait() {
    let opens = mdkg_coord_sqlite::read_only_opens_on_this_thread;
    let spec = mdkg_api::find("msg.watch").unwrap();
    let open_call = |root: &Path| {
        let graph = Kernel::new(Options::default())
            .open_for(
                root,
                OpenOptions::default().read_only(true),
                spec,
                &CallInputs::default(),
            )
            .unwrap();
        graph
            .call(mdkg_api::Caller {
                actor: Some("rules".into()),
                ..mdkg_api::Caller::this_process()
            })
            .unwrap()
    };

    // 1. Idle scoped graph: normal open_for + idle_wal=wait refuses with
    // api.idle_wal_unsupported and performs ZERO store opens.
    let fx_idle = Fixture::new_under(&std::env::temp_dir(), "k8-scoped-idle");
    assert_eq!(sides(&fx_idle.store()), (false, false), "an idle WAL");
    let before_opens = opens();
    let call = open_call(&fx_idle.0);
    let refused = subscribe(&call, &idle_wait()).unwrap_err();
    assert_eq!(
        refused.diagnostics[0].code,
        Code::ApiIdleWalUnsupported,
        "{refused:?}"
    );
    assert_eq!(
        opens() - before_opens,
        0,
        "scoped refusal must precede any store open on an idle graph"
    );
    assert_eq!(sides(&fx_idle.store()), (false, false), "nothing created");

    // Default (`idle_wal=refuse`) on an idle scoped graph still returns
    // `store.read_idle_wal` unchanged.
    let refused_default = subscribe(&call, &sent()).unwrap_err();
    assert_eq!(
        refused_default.diagnostics[0].code,
        Code::StoreReadIdleWal,
        "{refused_default:?}"
    );
    assert_eq!(sides(&fx_idle.store()), (false, false));

    // 2. Active scoped graph (held by a writer, sides present): normal
    // open_for + idle_wal=wait STILL refuses with api.idle_wal_unsupported
    // and performs ZERO store opens (no read mark taken!).
    let fx_active = Fixture::new_under(&std::env::temp_dir(), "k8-scoped-active");
    let _holder = mdkg_coord_sqlite::Store::open(&fx_active.store(), 1000).unwrap();
    assert_eq!(sides(&fx_active.store()), (true, true), "an active WAL");
    let before_opens = opens();
    let call_active = open_call(&fx_active.0);
    let refused_active = subscribe(&call_active, &idle_wait()).unwrap_err();
    assert_eq!(
        refused_active.diagnostics[0].code,
        Code::ApiIdleWalUnsupported,
        "{refused_active:?}"
    );
    assert_eq!(
        opens() - before_opens,
        0,
        "scoped refusal must precede any store open/read-mark on an active graph"
    );
}

/// With store writes allowed the mode changes nothing: the watch follows
/// as any watch does.
#[test]
fn k8_a_writable_graph_ignores_idle_wal_wait() {
    let fx = Fixture::new_under(&std::env::temp_dir(), "k8-writable");
    let call = fx.call();
    let mut sub = subscribe(&call, &idle_wait()).unwrap();
    assert!(drain(&mut sub, IDLE).is_empty());
    fx.send("k1", "lane-a");
    assert_eq!(messages(&drain(&mut sub, IDLE)), ["k1"]);
}

/// A named watch with the mode is refused before it arms, so the store
/// keeps no position for it.
#[test]
fn k8_a_named_watch_with_idle_wal_wait_is_refused_before_arming() {
    let fx = Fixture::new_under(&std::env::temp_dir(), "k8-named");
    let call = fx.call();
    let watch = EventWatch {
        name: Some("k8".into()),
        ..idle_wait()
    };
    let refused = subscribe(&call, &watch).unwrap_err();
    assert_eq!(refused.diagnostics[0].code, Code::UsageInvalidArguments);
    assert!(
        refused.diagnostics[0].message.contains("strict read"),
        "{refused:?}"
    );
    // No position was kept: the same name without the mode starts fresh at
    // the head, and a message sent before it isn't read.
    fx.send("before", "lane-a");
    let mut plain = subscribe(&call, &named("k8")).unwrap();
    assert!(drain(&mut plain, IDLE).is_empty());
}

/// Named-watch preflight regression: switching `msg.watch` to
/// `StoreOpening::Handler` must NOT let an ordinary named watch (`idle_wal`
/// omitted) reach writable `GraphState::open_store()` on an older-schema or
/// hot-journal store before failing the read-only preflight.
#[test]
fn k8_named_watch_preflight_refuses_older_schema_and_hot_journal_before_arming() {
    let spec = mdkg_api::find("msg.watch").unwrap();
    let open_call = |root: &Path| {
        let graph = Kernel::new(Options::default())
            .open_for(
                root,
                OpenOptions::default().allow_store_upgrade(true),
                spec,
                &CallInputs::default(),
            )
            .unwrap();
        graph
            .call(mdkg_api::Caller {
                actor: Some("rules".into()),
                ..mdkg_api::Caller::this_process()
            })
            .unwrap()
    };

    // 1. Older mail schema: even with `allow_store_upgrade(true)`, the
    // read-only preflight must refuse BEFORE `arm()` can reach writable
    // `open_store()` and upgrade the store.
    let fx_old = Fixture::new_under(&std::env::temp_dir(), "k8-named-old-schema");
    {
        let conn = rusqlite::Connection::open(fx_old.store()).unwrap();
        conn.execute("UPDATE meta SET value = '4' WHERE key = 'msg_schema'", [])
            .unwrap();
    }
    let call_old = open_call(&fx_old.0);
    let refused_old = subscribe(&call_old, &named("w1")).unwrap_err();
    assert_eq!(
        refused_old.diagnostics[0].code,
        Code::CoordStoreFailed,
        "{refused_old:?}"
    );
    assert!(
        refused_old.diagnostics[0]
            .message
            .contains("needs an upgrade"),
        "{refused_old:?}"
    );
    {
        let conn = rusqlite::Connection::open_with_flags(
            fx_old.store(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let ver: String = conn
            .query_row("SELECT value FROM meta WHERE key = 'msg_schema'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            ver, "4",
            "older schema store must remain untouched (not upgraded by arm())"
        );
    }

    // 2. Hot rollback journal: read-only preflight must refuse BEFORE `arm()`
    // can reach writable `open_store()` and recover the journal.
    let fx_hot = Fixture::new_under(&std::env::temp_dir(), "k8-named-hot-journal");
    let path = fx_hot.store();
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=DELETE; PRAGMA cache_size=1; BEGIN IMMEDIATE;")
        .unwrap();
    for seq in 100..300 {
        writer
            .execute(
                "INSERT INTO events(seq,event) VALUES (?1,?2)",
                rusqlite::params![seq, "x".repeat(4000)],
            )
            .unwrap();
    }
    let journal = path.with_file_name("coord.sqlite-journal");
    let db_before = std::fs::read(&path).unwrap();
    let journal_before = std::fs::read(&journal).unwrap();
    writer.execute_batch("ROLLBACK;").unwrap();
    drop(writer);
    std::fs::write(&path, &db_before).unwrap();
    std::fs::write(&journal, &journal_before).unwrap();

    let call_hot = open_call(&fx_hot.0);
    let refused_hot = subscribe(&call_hot, &named("w1")).unwrap_err();
    assert_eq!(
        refused_hot.diagnostics[0].code,
        Code::CoordStoreFailed,
        "{refused_hot:?}"
    );
    assert!(
        refused_hot.diagnostics[0]
            .message
            .contains("journal recovery"),
        "{refused_hot:?}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        db_before,
        "hot-journal store must remain untouched (not recovered by arm())"
    );
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        journal_before,
        "hot journal file must remain untouched"
    );
}
