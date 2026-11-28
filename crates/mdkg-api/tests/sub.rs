//! In-process subscriptions: a subscription reads from its
//! cursor, waits on the store's doorbell when there's nothing new, resumes
//! with no gap and no repeat, and stops at once from another thread; a
//! stream operation opens one through the registry's one implementation.

#![cfg(test)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use mdkg_api::sub::Source;
use mdkg_api::{Code, Item, Kernel, OpenOptions, Options, Report, Subscription};

/// A throwaway checkout holding a graph and its store, removed when
/// dropped. Under `/tmp`, so the doorbell's sockets fit beside the store.
struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = Path::new("/tmp").join(format!(
            "mdkg-api-sub-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(dir.join(".mdkg/config.json"), "{}\n").unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git init");
        let fx = Self(std::fs::canonicalize(dir).unwrap());
        std::fs::create_dir_all(fx.store().parent().unwrap()).unwrap();
        drop(mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap());
        fx
    }

    fn store(&self) -> PathBuf {
        self.0.join(".git/mdkg/coord.sqlite")
    }

    fn call(&self) -> mdkg_api::Call {
        let kernel = kernel();
        let graph = kernel.open(&self.0, OpenOptions::default()).unwrap();
        graph
            .call(mdkg_api::Caller {
                actor: Some("lane-a".into()),
                ..mdkg_api::Caller::this_process()
            })
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One event: its sequence number is its cursor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct Tick {
    seq: u64,
    text: String,
}

/// An event log in memory, and how often it was read.
#[derive(Clone, Default)]
struct Log {
    ticks: Arc<Mutex<Vec<Tick>>>,
    reads: Arc<AtomicUsize>,
}

impl Log {
    /// Appends an event and rings the store's doorbell, as a commit does.
    fn send(&self, store: &Path, text: &str) -> Tick {
        let tick = {
            let mut ticks = self.ticks.lock().unwrap();
            let tick = Tick {
                seq: ticks.len() as u64 + 1,
                text: text.into(),
            };
            ticks.push(tick.clone());
            tick
        };
        mdkg_coord_sqlite::wake::ring(store);
        tick
    }

    fn source(&self, page: usize) -> LogSource {
        LogSource {
            log: self.clone(),
            page,
        }
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

struct LogSource {
    log: Log,
    page: usize,
}

impl Source for LogSource {
    type Event = Tick;

    fn read(&mut self, after: Option<&str>) -> Result<Vec<Tick>, Report<()>> {
        self.log.reads.fetch_add(1, Ordering::SeqCst);
        let after: u64 = after.map_or(0, |a| a.parse().unwrap());
        let ticks = self.log.ticks.lock().unwrap();
        Ok(ticks
            .iter()
            .filter(|t| t.seq > after)
            .take(self.page)
            .cloned()
            .collect())
    }

    fn cursor(&self, tick: &Tick) -> String {
        tick.seq.to_string()
    }
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

fn event(tick: &Tick) -> Option<Item<Tick>> {
    Some(Item::Event(tick.clone()))
}

#[test]
fn a_subscription_gets_each_event_once_and_a_ring_wakes_it_at_once() {
    let fx = Fixture::new("once");
    let log = Log::default();
    let first = log.send(&fx.store(), "one");
    let mut sub = Subscription::new(&fx.call(), None, None, log.source(200));
    assert_eq!(sub.cursor(), None);
    assert_eq!(sub.next(soon()).unwrap(), event(&first));
    assert_eq!(sub.cursor(), Some("1"));
    let quiet = Instant::now() + Duration::from_millis(300);
    assert_eq!(sub.next(quiet).unwrap(), Some(Item::Idle));

    // Sent from another thread while `next` blocks: the ring wakes it, long
    // before its deadline or the doorbell's safety look.
    let (sender, store) = (log.clone(), fx.store());
    let sent = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        (sender.send(&store, "two"), Instant::now())
    });
    let got = sub.next(soon()).unwrap();
    let woke = Instant::now();
    let (second, at) = sent.join().unwrap();
    assert_eq!(got, event(&second));
    assert!(woke.duration_since(at) < Duration::from_secs(1));
    assert_eq!(sub.cursor(), Some("2"));
    assert!(sub.take_notes().is_empty(), "it waits on the doorbell");
}

#[test]
fn a_subscription_resumes_from_its_cursor_with_no_gap_and_no_repeat() {
    let fx = Fixture::new("resume");
    let log = Log::default();
    let ticks: Vec<Tick> = (1..=5)
        .map(|n| log.send(&fx.store(), &format!("t{n}")))
        .collect();
    // A page of two: the rest of a page read stays buffered, never skipped.
    let mut sub = Subscription::new(&fx.call(), None, None, log.source(2));
    assert_eq!(sub.next(soon()).unwrap(), event(&ticks[0]));
    let cursor = sub.cursor().map(str::to_owned);
    drop(sub);

    let mut sub = Subscription::new(&fx.call(), None, cursor, log.source(2));
    for tick in &ticks[1..] {
        assert_eq!(sub.next(soon()).unwrap(), event(tick));
    }
    let quiet = Instant::now() + Duration::from_millis(300);
    assert_eq!(sub.next(quiet).unwrap(), Some(Item::Idle));
    assert_eq!(sub.cursor(), Some("5"));
}

#[test]
fn a_backlog_of_several_pages_comes_without_waiting() {
    let fx = Fixture::new("backlog");
    let log = Log::default();
    let ticks: Vec<Tick> = (1..=5)
        .map(|n| log.send(&fx.store(), &format!("t{n}")))
        .collect();
    // Armed after the sends, so no ring is queued: only reading the next
    // page at once, not a wake, brings the events before the deadline.
    let mut sub = Subscription::new(&fx.call(), None, None, log.source(2));
    let started = Instant::now();
    for tick in &ticks {
        assert_eq!(sub.next(soon()).unwrap(), event(tick));
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(sub.cursor(), Some("5"));
}

/// An event that can't be encoded as JSON when `fails`.
#[derive(Debug)]
struct Odd {
    seq: u64,
    fails: bool,
}

impl serde::Serialize for Odd {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.fails {
            return Err(serde::ser::Error::custom("no JSON for this one"));
        }
        s.serialize_u64(self.seq)
    }
}

/// Two events; the second can't be encoded.
struct OddSource;

impl Source for OddSource {
    type Event = Odd;

    fn read(&mut self, after: Option<&str>) -> Result<Vec<Odd>, Report<()>> {
        let after: u64 = after.map_or(0, |a| a.parse().unwrap());
        Ok((after + 1..=2)
            .map(|seq| Odd {
                seq,
                fails: seq == 2,
            })
            .collect())
    }

    fn cursor(&self, odd: &Odd) -> String {
        odd.seq.to_string()
    }
}

#[test]
fn an_event_the_feed_cant_encode_is_not_passed() {
    let fx = Fixture::new("encode");
    let mut feed = Subscription::new(&fx.call(), None, None, OddSource).into_feed();
    let Some(Item::Event(first)) = feed.next(soon()).unwrap() else {
        panic!("an event");
    };
    assert_eq!((first.id.as_str(), first.data.as_str()), ("1", "1"));
    let refused = feed.next(soon()).err().unwrap();
    assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Failure));
    // Reopened from here, it reads the event again.
    assert_eq!(feed.cursor(), Some("1"));
    assert!(feed.next(soon()).is_err(), "still not passed");
    assert_eq!(feed.cursor(), Some("1"));
}

/// The store's bytes, whether its `-wal` and `-shm` are there, and
/// whether its doorbell folder is.
fn snapshot(store: &Path) -> (Vec<u8>, bool, bool, bool) {
    let beside = |end: &str| PathBuf::from(format!("{}{end}", store.display())).exists();
    (
        std::fs::read(store).unwrap(),
        beside("-wal"),
        beside("-shm"),
        store.parent().unwrap().join("wake").exists(),
    )
}

/// A source that tries to open the store for writing at each read, as a
/// family's reader would, and records whether writes were forbidden.
struct Writer {
    store: PathBuf,
    forbidden: Arc<Mutex<Vec<bool>>>,
}

impl Source for Writer {
    type Event = Tick;

    fn read(&mut self, _after: Option<&str>) -> Result<Vec<Tick>, Report<()>> {
        let forbidden = mdkg_coord_sqlite::store_writes_forbidden();
        let opened = mdkg_coord_sqlite::Store::open(&self.store, 1000).is_ok();
        self.forbidden.lock().unwrap().push(forbidden && !opened);
        Ok(Vec::new())
    }

    fn cursor(&self, tick: &Tick) -> String {
        tick.seq.to_string()
    }
}

#[test]
fn a_read_only_subscription_writes_nothing_and_makes_nothing() {
    let fx = Fixture::new("ro");
    // The doorbell folder is there, as a writable waiter leaves it.
    drop(mdkg_coord_sqlite::wake::Waiter::arm(&fx.store()));
    assert!(snapshot(&fx.store()).3, "the doorbell folder is there");
    // A live store: a process holds it open, so its -wal is there (a
    // read-only read of a store nobody holds is refused, untouched).
    let held = rusqlite::Connection::open(fx.store()).unwrap();
    held.query_row("PRAGMA schema_version", [], |_| Ok(()))
        .unwrap();
    let mut options = Options::default();
    options.wake_safety_poll = Some(Duration::from_millis(50));
    let store = fx.store();
    let graph = Kernel::new(options)
        .open(&fx.0, OpenOptions::default().read_only(true))
        .unwrap();
    let call = graph
        .call(mdkg_api::Caller {
            actor: Some("lane-a".into()),
            ..mdkg_api::Caller::this_process()
        })
        .unwrap();
    let forbidden = Arc::new(Mutex::new(Vec::new()));
    let source = Writer {
        store: store.clone(),
        forbidden: Arc::clone(&forbidden),
    };
    let mut sub = Subscription::new(&call, None, None, source);
    // Someone removes the doorbell folder: the safety looks that follow
    // bind again, and a read-only graph's waiter doesn't remake it.
    std::fs::remove_dir_all(store.parent().unwrap().join("wake")).unwrap();
    let before = snapshot(&store);
    assert_eq!(
        sub.next(Instant::now() + Duration::from_millis(400))
            .unwrap(),
        Some(Item::Idle)
    );
    assert_eq!(snapshot(&store), before, "nothing written or made");
    let forbidden = forbidden.lock().unwrap();
    assert!(forbidden.len() >= 2, "it read: {forbidden:?}");
    assert!(
        forbidden.iter().all(|f| *f),
        "every read ran with writes forbidden: {forbidden:?}"
    );
    let notes = sub.take_notes();
    assert!(
        notes.iter().any(|n| n.code == Code::MsgWakePolling),
        "it polls from here on: {notes:?}"
    );
}

#[test]
fn an_idle_subscription_reads_only_when_it_starts_and_at_its_deadline() {
    let fx = Fixture::new("idle");
    let log = Log::default();
    let mut sub = Subscription::new(&fx.call(), None, None, log.source(200));
    let started = Instant::now();
    let until = started + Duration::from_secs(2);
    assert_eq!(sub.next(until).unwrap(), Some(Item::Idle));
    assert!(started.elapsed() >= Duration::from_secs(2));
    // No polling: the first look, and one last look at the deadline.
    assert_eq!(log.reads(), 2);
}

#[test]
fn a_stopper_ends_a_blocked_next_at_once_from_another_thread() {
    let fx = Fixture::new("stop");
    let log = Log::default();
    let mut sub = Subscription::new(&fx.call(), None, None, log.source(200));
    let stopper = sub.stopper();
    let stopped = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        stopper.stop();
        Instant::now()
    });
    assert_eq!(sub.next(soon()).unwrap(), None);
    let returned = Instant::now();
    let at = stopped.join().unwrap();
    assert!(
        returned.duration_since(at) < Duration::from_millis(100),
        "{:?}",
        returned.duration_since(at)
    );
    // Stopped for good, even with an event waiting.
    log.send(&fx.store(), "late");
    assert_eq!(sub.next(soon()).unwrap(), None);
}

/// GIDLE R1: a stop rings the waiter's own socket, so an idle
/// subscription's wait isn't sliced to ask its stop flag: no stop look
/// while it waits. A signal handler's two actions, the flag `signal_stop`
/// names set and then a byte to its socket, end it at once.
#[test]
fn an_idle_subscription_takes_no_stop_look_and_a_signal_stop_ends_it_at_once() {
    let fx = Fixture::new("nolook");
    let log = Log::default();
    let mut sub = Subscription::new(&fx.call(), None, None, log.source(200));
    let stop = sub.signal_stop();
    let socket = stop.socket.clone().expect("an armed waiter's socket");
    let looks = mdkg_coord_sqlite::wake::health().stop_looks;
    let signalled = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        stop.flag.store(true, Ordering::SeqCst);
        let sender = std::os::unix::net::UnixDatagram::unbound().unwrap();
        sender.send_to(&[1], &socket).unwrap();
        Instant::now()
    });
    assert_eq!(sub.next(soon()).unwrap(), None);
    let returned = Instant::now();
    let at = signalled.join().unwrap();
    assert!(
        returned.duration_since(at) < Duration::from_millis(100),
        "{:?}",
        returned.duration_since(at)
    );
    assert_eq!(
        mdkg_coord_sqlite::wake::health().stop_looks,
        looks,
        "the idle wait asked its stop flag on a timer"
    );
}

/// The log [`ticks`] reads: an operation's handler is a plain function.
static TICKS: LazyLock<Log> = LazyLock::new(Log::default);

#[derive(serde::Deserialize)]
struct TicksReq {
    after: Option<String>,
}

/// A typed stream operation, for the tests.
fn ticks(call: &mdkg_api::Call, req: &TicksReq) -> mdkg_api::sub::Subscribed<Tick> {
    Ok(Subscription::new(
        call,
        None,
        req.after.clone(),
        TICKS.source(200),
    ))
}

/// The tests' own stream operations, each the registry's `msg.watch` row
/// with a stream of the tests', registered as a host registers its
/// launcher's ([`Options::launcher_ops`]): `Call::stream` opens only a
/// registry row, by its name (TYPEDPRIVATE F1).
static TEST_OPS: std::sync::LazyLock<&'static [mdkg_api::OpSpec]> =
    std::sync::LazyLock::new(|| {
        let watch = *mdkg_api::find("msg.watch").unwrap();
        let ops = vec![
            mdkg_api::OpSpec {
                name: "test.ticks",
                stream: Some(mdkg_api::stream!(ticks)),
                ..watch
            },
            mdkg_api::OpSpec {
                name: "test.unmoved_stream",
                stream: None,
                ..watch
            },
            mdkg_api::OpSpec {
                name: "test.refuses",
                stream: Some(mdkg_api::stream!(refuses)),
                ..watch
            },
        ];
        Box::leak(ops.into_boxed_slice())
    });

/// The tests' operation named `name` ([`TEST_OPS`]).
fn test_op(name: &str) -> &'static mdkg_api::OpSpec {
    TEST_OPS
        .iter()
        .find(|op| op.name == name)
        .expect("a test operation")
}

/// A kernel that registers the tests' operations.
fn kernel() -> Kernel {
    let mut options = Options::default();
    options.launcher_ops = &TEST_OPS;
    Kernel::new(options)
}

/// [`ticks`] as a registry row's stream.
fn ticks_op() -> &'static mdkg_api::OpSpec {
    test_op("test.ticks")
}

fn request(body: serde_json::Value) -> mdkg_api::Request {
    mdkg_api::Request {
        op: "msg.watch",
        body,
    }
}

#[test]
fn a_stream_operation_opens_through_its_one_implementation() {
    let fx = Fixture::new("op");
    let call = fx.call();
    TICKS.send(&fx.store(), "one");
    let two = TICKS.send(&fx.store(), "two");

    // The typed function, reached from the canonical JSON request, in its
    // JSON form: each event's cursor and the JSON its command prints.
    let mut feed = call
        .stream(ticks_op().name, &request(serde_json::json!({"after": "1"})))
        .unwrap();
    assert_eq!(feed.cursor(), Some("1"));
    let Some(Item::Event(got)) = feed.next(soon()).unwrap() else {
        panic!("an event");
    };
    assert_eq!(got.id, "2");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&got.data).unwrap(),
        serde_json::to_value(&two).unwrap()
    );
    assert_eq!(feed.cursor(), Some("2"));
    feed.stopper().stop();
    assert_eq!(feed.next(soon()).unwrap(), None);

    // A request that doesn't fit the operation's type.
    let refused = call
        .stream(ticks_op().name, &request(serde_json::json!({"after": 1})))
        .err()
        .unwrap();
    assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage));
    assert_eq!(refused.diagnostics[0].code, Code::UsageInvalidArguments);

    // A stream whose family hasn't moved into the library (the same row
    // with no stream handler), and a stream run as if it answered once.
    let unmoved = test_op("test.unmoved_stream");
    let refused = call
        .stream(unmoved.name, &request(serde_json::json!({})))
        .err()
        .unwrap();
    assert_eq!(refused.diagnostics[0].code, Code::ApiUnsupported);
    let report = call.run(ticks_op().name, &request(serde_json::json!({})));
    assert_eq!(report.diagnostics[0].code, Code::ApiUnsupported);
}

#[test]
fn a_stream_that_needs_an_actor_is_refused_on_both_paths_in_a_call_that_names_none() {
    let fx = Fixture::new("admit");
    let kernel = kernel();
    let graph = kernel.open(&fx.0, OpenOptions::default()).unwrap();
    let nobody = graph
        .call(mdkg_api::Caller {
            actor: None,
            ..mdkg_api::Caller::this_process()
        })
        .unwrap();
    assert_eq!(nobody.actor(), None);
    assert!(ticks_op().needs_actor);
    let untyped = nobody
        .stream(ticks_op().name, &request(serde_json::json!({})))
        .err()
        .unwrap();
    let typed = nobody
        .stream_as::<_, Tick, ()>(ticks_op().name, TicksReq { after: None })
        .err()
        .unwrap();
    for (failure, diagnostics) in [
        (untyped.failure, &untyped.diagnostics),
        (typed.failure, &typed.diagnostics),
    ] {
        assert_eq!(failure, Some(mdkg_api::ErrorKind::Usage));
        assert_eq!(diagnostics[0].code, Code::UsageInvalidArguments);
        assert!(diagnostics[0].message.contains("names no actor"));
    }
    // The same refusal from the same check.
    assert_eq!(untyped.diagnostics[0].message, typed.diagnostics[0].message);

    // A call that names its actor opens the typed stream.
    let mut feed = fx
        .call()
        .stream_as::<_, Tick, ()>(ticks_op().name, TicksReq { after: None })
        .unwrap();
    feed.stopper().stop();
    assert_eq!(feed.next(soon()).unwrap(), None);

    // TYPEDPRIVATE (a): a request or event of another type than the
    // registry handler's is refused, and nothing is left open.
    for (opened, what) in [
        (
            fx.call()
                .stream_as::<_, Tick, ()>(ticks_op().name, ())
                .err()
                .unwrap(),
            "request",
        ),
        (
            fx.call()
                .stream_as::<_, String, ()>(ticks_op().name, TicksReq { after: None })
                .err()
                .unwrap(),
            "event",
        ),
    ] {
        assert_eq!(opened.diagnostics[0].code, Code::ApiUnsupported, "{what}");
        assert!(
            opened.diagnostics[0]
                .message
                .contains(&format!("a {what} type")),
            "{:?}",
            opened.diagnostics
        );
    }
}

/// A doorbell of the family's own: a folder its writers ring, apart from
/// the store's.
fn own_bell(fx: &Fixture) -> PathBuf {
    let bell = fx.0.join(".git/mdkg/run/family-log");
    std::fs::create_dir_all(&bell).unwrap();
    bell
}

#[test]
fn a_subscription_on_its_own_doorbell_wakes_on_its_ring_and_not_on_the_stores() {
    let fx = Fixture::new("bell");
    let bell = own_bell(&fx);
    let log = Log::default();
    let mut sub = Subscription::on(&fx.call(), &bell, None, log.source(200));
    let quiet = Instant::now() + Duration::from_millis(300);
    assert_eq!(sub.next(quiet).unwrap(), Some(Item::Idle));
    let before = log.reads();

    // A store commit rings the store's doorbell only: no look.
    mdkg_coord_sqlite::wake::ring(&fx.store());
    let quiet = Instant::now() + Duration::from_millis(400);
    assert_eq!(sub.next(quiet).unwrap(), Some(Item::Idle));
    assert_eq!(
        log.reads(),
        before + 1,
        "only the last look at the deadline"
    );

    // Its own doorbell, rung from another thread, wakes it at once.
    let (sender, rung) = (log.clone(), bell.clone());
    let sent = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        (sender.send(&rung, "one"), Instant::now())
    });
    let got = sub.next(soon()).unwrap();
    let woke = Instant::now();
    let (first, at) = sent.join().unwrap();
    assert_eq!(got, event(&first));
    assert!(woke.duration_since(at) < Duration::from_secs(1));
    assert!(sub.take_notes().is_empty(), "it waits on the doorbell");
}

/// A [`LogSource`] whose stream ends with the event `last`.
struct Ending {
    inner: LogSource,
    last: u64,
    read_last: bool,
}

impl Source for Ending {
    type Event = Tick;

    fn read(&mut self, after: Option<&str>) -> Result<Vec<Tick>, Report<()>> {
        let page: Vec<Tick> = self
            .inner
            .read(after)?
            .into_iter()
            .filter(|t| t.seq <= self.last)
            .collect();
        self.read_last |= page.iter().any(|t| t.seq == self.last);
        Ok(page)
    }

    fn cursor(&self, tick: &Tick) -> String {
        self.inner.cursor(tick)
    }

    fn finished(&self) -> bool {
        self.read_last
    }
}

#[test]
fn a_finished_source_ends_its_subscription_after_its_last_event() {
    let fx = Fixture::new("finished");
    let log = Log::default();
    let ticks: Vec<Tick> = (1..=3)
        .map(|n| log.send(&fx.store(), &format!("t{n}")))
        .collect();
    let source = Ending {
        inner: log.source(2),
        last: 3,
        read_last: false,
    };
    let mut sub = Subscription::new(&fx.call(), None, None, source);
    for tick in &ticks {
        assert_eq!(sub.next(soon()).unwrap(), event(tick));
    }
    // Ended, without waiting for its deadline: nothing more will come.
    let started = Instant::now();
    assert_eq!(sub.next(soon()).unwrap(), None);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(sub.cursor(), Some("3"));
}

/// A [`LogSource`] whose writer doesn't ring: it looks again within
/// `within`.
struct Unrung {
    inner: LogSource,
    within: Duration,
}

impl Source for Unrung {
    type Event = Tick;

    fn read(&mut self, after: Option<&str>) -> Result<Vec<Tick>, Report<()>> {
        self.inner.read(after)
    }

    fn cursor(&self, tick: &Tick) -> String {
        self.inner.cursor(tick)
    }

    fn look_within(&self) -> Option<Duration> {
        Some(self.within)
    }
}

impl Log {
    /// Appends an event without ringing anything.
    fn append(&self, text: &str) -> Tick {
        let mut ticks = self.ticks.lock().unwrap();
        let tick = Tick {
            seq: ticks.len() as u64 + 1,
            text: text.into(),
        };
        ticks.push(tick.clone());
        tick
    }
}

#[test]
fn a_source_that_changes_unrung_is_looked_at_within_its_bound() {
    let fx = Fixture::new("within");
    let log = Log::default();
    let source = Unrung {
        inner: log.source(200),
        within: Duration::from_millis(100),
    };
    let mut sub = Subscription::new(&fx.call(), None, None, source);
    let quiet = Instant::now() + Duration::from_millis(250);
    assert_eq!(sub.next(quiet).unwrap(), Some(Item::Idle));

    // Appended with no ring: seen within the bound, long before the
    // doorbell's safety look, and taken for no writer that didn't ring.
    let appended = log.append("quiet");
    let started = Instant::now();
    assert_eq!(sub.next(soon()).unwrap(), event(&appended));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(sub.take_notes().is_empty(), "no missed ring noted");
}

/// A [`LogSource`] behind `skipped` pages of events its filter leaves
/// out: each read of one gives nothing and says it reads on. `reads`
/// counts the reads.
struct Filtering {
    inner: LogSource,
    skipped: usize,
    reading_on: bool,
    reads: Arc<AtomicUsize>,
}

impl Source for Filtering {
    type Event = Tick;

    fn read(&mut self, after: Option<&str>) -> Result<Vec<Tick>, Report<()>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.reading_on = self.skipped > 0;
        if self.reading_on {
            self.skipped -= 1;
            return Ok(Vec::new());
        }
        self.inner.read(after)
    }

    fn cursor(&self, tick: &Tick) -> String {
        self.inner.cursor(tick)
    }

    fn reading_on(&self) -> bool {
        self.reading_on
    }
}

#[test]
fn a_long_filtered_backlog_idles_and_stops_between_its_pages() {
    let fx = Fixture::new("filtered");
    let log = Log::default();
    let tick = log.send(&fx.store(), "after the backlog");
    let reads = Arc::new(AtomicUsize::new(0));
    let source = Filtering {
        inner: log.source(200),
        skipped: 1000,
        reading_on: false,
        reads: reads.clone(),
    };
    let mut sub = Subscription::new(&fx.call(), None, None, source);
    // A deadline already past: idle after one page, not after the backlog.
    assert_eq!(sub.next(Instant::now()).unwrap(), Some(Item::Idle));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    // With time to read: on through the backlog, without waiting for a
    // ring, to the event after it.
    let started = Instant::now();
    assert_eq!(sub.next(soon()).unwrap(), event(&tick));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(reads.load(Ordering::SeqCst), 1001);

    // Stopped mid-backlog: it ends at its next page.
    let reads = Arc::new(AtomicUsize::new(0));
    let source = Filtering {
        inner: log.source(200),
        skipped: usize::MAX,
        reading_on: false,
        reads: reads.clone(),
    };
    let mut sub = Subscription::new(&fx.call(), None, None, source);
    let stopper = sub.stopper();
    let stopping = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        stopper.stop();
    });
    assert_eq!(sub.next(soon()).unwrap(), None);
    stopping.join().unwrap();
    assert!(reads.load(Ordering::SeqCst) > 1);
}

/// What [`refuses`]' refusal carries.
#[derive(serde::Serialize)]
struct Earliest {
    earliest: String,
}

/// A typed stream operation that refuses with data.
fn refuses(_: &mdkg_api::Call, _: &TicksReq) -> mdkg_api::sub::Subscribed<Tick, Earliest> {
    Err(Report {
        data: Some(Earliest {
            earliest: "turn:3".into(),
        }),
        ..Report::refused(
            mdkg_api::ErrorKind::Conflict,
            mdkg_api::Diagnostic::error(Code::ApiCursorExpired, "gone"),
        )
    })
}

#[test]
fn a_stream_refusal_carries_its_data_as_json() {
    let fx = Fixture::new("refusal");
    let op = test_op("test.refuses");
    let refused = fx
        .call()
        .stream(op.name, &request(serde_json::json!({})))
        .err()
        .unwrap();
    assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Conflict));
    assert_eq!(refused.diagnostics[0].code, Code::ApiCursorExpired);
    assert_eq!(
        refused.data,
        Some(serde_json::json!({"earliest": "turn:3"}))
    );
}
