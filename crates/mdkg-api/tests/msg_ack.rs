//! `msg.ack` in process: a linked host acks through the registry's handler,
//! the same function the CLI, MCP and serve run, with no mdkg process. An ack
//! is the same on every interface; a repeat is a no-op; an unknown id and
//! another actor's mail are refused with their codes.

use std::path::{Path, PathBuf};

use mdkg_api::mail::acking::AckRequest;
use mdkg_api::mail::reads::InboxRequest;
use mdkg_api::mail::{AckData, InboxData};
use mdkg_api::{CallInputs, Caller, Kernel, OpenOptions, Options, Report, Request, Transport};
use serde_json::{Value, json};

const GRAPH: &str = "0192f3a0-0000-7000-8000-000000000001";
const SENT_MS: u64 = 1_700_000_000_000;

/// A git repository holding a format 0.7 graph with agents, committed on main.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("mdkg-api-ack-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(root.join(".mdkg/agents")).expect("fixture");
        let root = std::fs::canonicalize(root).expect("fixture");
        let write = |path: &str, text: &str| std::fs::write(root.join(path), text).expect(path);
        write(
            ".mdkg/config.json",
            &json!({
                "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
                "work": {"location": "git"},
            })
            .to_string(),
        );
        for name in ["w1", "w2", "w3", "w4"] {
            write(
                &format!(".mdkg/agents/{name}.json"),
                &json!({
                    "schema": "mdkg.agent.v1", "harness": "codex", "role": "worker",
                    "reports_to": "orchestrator", "mode": "auto"
                })
                .to_string(),
            );
        }
        test_git::init(&root, "main");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "fixture"]);
        Self { root }
    }

    /// A call on the graph as `actor` through `transport`, from this
    /// process, as that interface makes one.
    fn call(&self, actor: &str, transport: Transport) -> mdkg_api::Call {
        let caller = Caller {
            actor: None,
            ..Caller::this_process()
        };
        Kernel::new(Options::default())
            .open(&self.root, OpenOptions::default())
            .expect("the graph")
            .call_via(caller, Some(actor.to_owned()), transport, None)
            .expect("a call")
    }

    /// A note from `from` to `to` with id `id`.
    fn send(&self, from: &str, to: &str, id: &str) {
        let sent = self.ran::<Value>(
            from,
            "msg.send",
            &json!({"to": [to], "kind": "note", "id": id, "text": format!("note {id}")}),
        );
        assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    }

    /// `actor`'s inbox, listed and so marked shown: an ack needs it.
    fn read(&self, actor: &str) -> Vec<String> {
        let read = self.ran::<InboxData>(actor, "msg.inbox", &InboxRequest::default());
        assert_eq!(read.failure, None, "{:?}", read.diagnostics);
        read.data
            .expect("data")
            .messages
            .into_iter()
            .map(|m| m.message_id)
            .collect()
    }

    /// `msg.ack` through the registry's handler, as a linked host calls
    /// it.
    fn ack(&self, actor: &str, req: &AckRequest) -> Report<AckData> {
        self.ran(actor, "msg.ack", req)
    }

    /// The operation `name` on `req` through the registry's handler, in a
    /// library call as `actor`, its data decoded (the registry is the only
    /// public entry).
    fn ran<D: serde::de::DeserializeOwned>(
        &self,
        actor: &str,
        name: &str,
        req: &impl serde::Serialize,
    ) -> Report<D> {
        let op = mdkg_api::find(name).expect("the operation's row");
        let body = serde_json::to_value(req).expect("the request's JSON");
        let r = self
            .call(actor, Transport::Library)
            .run(op.name, &Request { op: op.name, body });
        Report {
            data: r
                .data
                .map(|d| serde_json::from_value(d).expect("the operation's data")),
            diagnostics: r.diagnostics,
            failure: r.failure,
            busy: r.busy,
        }
    }

    /// `msg.ack` through the registry's JSON handler over `transport`:
    /// what serve and MCP run.
    fn ack_json(&self, actor: &str, transport: Transport, body: Value) -> Report {
        let op = mdkg_api::find("msg.ack").expect("ack's row");
        self.call(actor, transport)
            .run(op.name, &Request { op: op.name, body })
    }

    fn run_at(
        &self,
        actor: &str,
        transport: Transport,
        now_ms: u64,
        op: &'static str,
        body: Value,
    ) -> Value {
        thread_local! {
            static NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        }
        NOW.set(now_ms);
        let mut options = Options::default();
        options.clock = || NOW.get();
        let report = Kernel::new(options)
            .open(&self.root, OpenOptions::default())
            .expect("graph")
            .call_via(Caller::this_process(), Some(actor.into()), transport, None)
            .expect("call")
            .run(op, &Request { op, body });
        assert_eq!(report.failure, None, "{op}: {:?}", report.diagnostics);
        report.data.expect("data")
    }
}

impl Fixture {
    /// `msg.ack` through the JSON handler on a graph opened for it, as
    /// every interface opens one (`Kernel::open_for`), with `options` and
    /// the call's `inputs`.
    fn ack_opened(
        &self,
        actor: &str,
        options: OpenOptions,
        inputs: CallInputs,
        body: Value,
    ) -> Result<Report, mdkg_api::GraphError> {
        let op = mdkg_api::find("msg.ack").expect("ack's row");
        let caller = Caller {
            actor: None,
            ..Caller::this_process()
        };
        let call = Kernel::new(Options::default())
            .open_for(&self.root, options, op, &CallInputs::default())?
            .call_via_with(caller, Some(actor.to_owned()), Transport::Mcp, None, inputs)?;
        Ok(call.run(op.name, &Request { op: op.name, body }))
    }

    fn read_only_call(&self, op: &str, inputs: CallInputs) -> mdkg_api::Call {
        let spec = mdkg_api::find(op).expect("registered operation");
        Kernel::new(Options::default())
            .open_for(
                &self.root,
                OpenOptions::default().read_only(true),
                spec,
                &inputs,
            )
            .expect("read-only graph")
            .call_via_with(
                Caller::this_process(),
                Some("w1".into()),
                Transport::Library,
                None,
                inputs,
            )
            .expect("read-only call")
    }

    fn store(&self) -> PathBuf {
        self.root.join(".git/mdkg/coord.sqlite")
    }

    /// `msg.wait` on `body` through the JSON handler as `actor`, in a
    /// library call from this process with the call's `inputs`.
    fn wait(&self, actor: &str, inputs: CallInputs, body: Value) -> Report {
        let op = mdkg_api::find("msg.wait").expect("wait's row");
        let caller = Caller {
            actor: None,
            ..Caller::this_process()
        };
        Kernel::new(Options::default())
            .open_for(
                &self.root,
                OpenOptions::default(),
                op,
                &CallInputs::default(),
            )
            .expect("the graph")
            .call_via_with(
                caller,
                Some(actor.to_owned()),
                Transport::Library,
                None,
                inputs,
            )
            .expect("a call")
            .run(op.name, &Request { op: op.name, body })
    }

    /// Whether this process keeps `mailbox`'s watch `name` between arms: its
    /// lease's arm is marked kept.
    fn kept(&self, mailbox: &str, name: &str) -> bool {
        rusqlite::Connection::open(self.store())
            .expect("store")
            .query_row(
                "SELECT arm FROM watch_leases WHERE mailbox = ?1 AND name = ?2",
                [mailbox, name],
                |r| r.get::<_, String>(0),
            )
            .expect("a lease")
            .starts_with("kept:")
    }

    /// Sets the store's `meta` row `key` to `value`.
    fn store_meta(&self, key: &str, value: &str) {
        rusqlite::Connection::open(self.store())
            .expect("store")
            .execute("UPDATE meta SET value = ?1 WHERE key = ?2", [value, key])
            .expect("meta");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The error a refused report carries, and its hint.
fn refusal<T>(report: &Report<T>) -> (&str, Option<&str>) {
    assert!(
        report.failure.is_some(),
        "refused: {:?}",
        report.diagnostics
    );
    report
        .diagnostics
        .iter()
        .find(|d| d.severity == mdkg_format::Severity::Error)
        .map(|d| (d.code.as_str(), d.hint.as_deref()))
        .expect("an error")
}

fn ids(ids: &[&str]) -> AckRequest {
    AckRequest {
        ids: ids.iter().map(|s| (*s).to_owned()).collect(),
        ..AckRequest::default()
    }
}

#[test]
fn mail_and_events_read_only_waits_return_idle_without_advancing() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-idle");
    let path = f.store();
    let before = std::fs::read(&path).unwrap();
    for (op, body) in [
        ("msg.wait", json!({"mailbox":"w1","after":19,"timeout":0})),
        (
            "events.wait",
            json!({"mailbox":"w1","after":"start","timeout":0}),
        ),
    ] {
        let spec = mdkg_api::find(op).unwrap();
        let call = f.read_only_call(op, CallInputs::default());
        let result = call.run(
            op,
            &Request {
                op: spec.name,
                body,
            },
        );
        assert_eq!(result.failure, None, "{:?}", result.diagnostics);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.code == mdkg_format::Code::StoreReadIdleWal
                    && d.severity == mdkg_format::Severity::Info)
        );
        let data = result.data.unwrap();
        if op == "events.wait" {
            assert!(data["event"].is_null());
            assert_eq!(data["cursor"], "start");
        } else {
            assert_eq!(data["messages"], json!([]));
            assert_eq!(data["cursor"], 19);
        }
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);
    for side in ["coord.sqlite-wal", "coord.sqlite-shm"] {
        assert!(!path.with_file_name(side).exists());
    }
    assert_eq!(f.read("w1"), ["m-idle"]);
}

#[test]
fn read_only_event_wait_honors_its_deadline_on_an_idle_wal() {
    let f = Fixture::new();
    f.send("w2", "w3", "m-old");
    let call = f.read_only_call("events.wait", CallInputs::default());
    let start = std::time::Instant::now();
    let result = call.run(
        "events.wait",
        &Request {
            op: "events.wait",
            body: json!({"after":"start", "timeout":1}),
        },
    );
    assert!(start.elapsed() >= std::time::Duration::from_secs(1));
    assert_eq!(result.failure, None, "{:?}", result.diagnostics);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.code == mdkg_format::Code::StoreReadIdleWal
                && d.severity == mdkg_format::Severity::Info)
    );
    let data = result.data.unwrap();
    assert_eq!(data["cursor"], "start");
    assert!(data["event"].is_null());
    let store = f.store();
    for side in ["coord.sqlite-wal", "coord.sqlite-shm"] {
        assert!(!store.with_file_name(side).exists());
    }
    assert!(!mdkg_coord_sqlite::wake::folder(&store).exists());
}

#[test]
fn read_only_waits_deliver_when_a_writer_opens_an_idle_store() {
    use std::time::{Duration, Instant};
    for op in ["msg.wait", "events.wait"] {
        let f = Fixture::new();
        f.send("w2", "w3", "m-old");
        std::thread::scope(|scope| {
            let (ready, opened) = std::sync::mpsc::channel();
            let fixture = &f;
            let reader = scope.spawn(move || {
                let call = fixture.read_only_call(op, CallInputs::default());
                let body = if op == "events.wait" {
                    json!({"after":"start","types":["mdkg.message.sent"],"mailbox":"w1","timeout":10})
                } else {
                    json!({"after":0,"mailbox":"w1","timeout":10})
                };
                ready.send(()).unwrap();
                call.run(op, &Request { op, body })
            });
            opened.recv().unwrap();
            std::thread::sleep(Duration::from_millis(200));
            let start = Instant::now();
            // Keep the writer live so the read-only probe can see the commit.
            let writer = rusqlite::Connection::open(f.store()).unwrap();
            writer
                .execute_batch("SELECT * FROM sqlite_schema LIMIT 1")
                .unwrap();
            f.send("w2", "w1", "m-new");
            let result = reader.join().unwrap();
            assert!(start.elapsed() < Duration::from_secs(8));
            assert_eq!(result.failure, None, "{:?}", result.diagnostics);
            let data = result.data.unwrap();
            let message = if op == "events.wait" {
                &data["event"]["data"]["message"]
            } else {
                &data["messages"][0]
            };
            assert_eq!(message["messageId"], "m-new", "{data}");
            drop(writer);
        });
    }
}

#[test]
fn an_idle_read_only_wait_can_be_cancelled() {
    use std::sync::{Arc, atomic::AtomicBool};
    use std::time::Duration;

    let f = Fixture::new();
    f.send("w2", "w3", "m-old");
    for op in ["msg.wait", "events.wait"] {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut inputs = CallInputs::default();
        inputs.cancel = Some(Arc::clone(&cancel));
        let call = f.read_only_call(op, inputs);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                mdkg_api::sub::cancel(&cancel);
            });
            call.run(
                op,
                &Request {
                    op,
                    body: json!({"timeout": 3}),
                },
            )
        });
        assert_eq!(refusal(&result).0, "api.draining");
    }
}

#[test]
fn an_event_wait_keeps_its_deadline_when_the_writer_closes() {
    use std::time::{Duration, Instant};
    let f = Fixture::new();
    f.send("w2", "w3", "m-old");
    let writer = rusqlite::Connection::open(f.store()).unwrap();
    writer
        .execute_batch("SELECT * FROM sqlite_schema LIMIT 1")
        .unwrap();
    let call = f.read_only_call("events.wait", CallInputs::default());
    let start = Instant::now();
    let result = std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(writer);
        });
        call.run(
            "events.wait",
            &Request {
                op: "events.wait",
                body: json!({"mailbox": "w1", "after":"start", "timeout":1}),
            },
        )
    });
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(result.failure, None, "{:?}", result.diagnostics);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.code == mdkg_format::Code::StoreReadIdleWal
                && d.severity == mdkg_format::Severity::Info)
    );
    let data = result.data.unwrap();
    assert_eq!(data["cursor"], "start");
    assert!(data["event"].is_null());
}

#[test]
fn mail_clamped_arm_and_attempt_ack_after_redelivery() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-arm");
    let req = json!({"watch":"loop","timeout":600,"defer_mark":true});
    let first = f
        .wait("w1", CallInputs::default(), req.clone())
        .data
        .unwrap();
    assert_eq!(first["armed_for_secs"], 120);
    let ack = |attempt: &Value| {
        f.ack_json(
            "w1",
            Transport::Library,
            json!({"ids":["m-arm"],"attempt":attempt}),
        )
    };
    assert_eq!(refusal(&ack(&first["attempt"])).0, "msg.not_shown");
    // A transport lost its first reply. The next arm delivers the same
    // body under its own token, which the recipient can acknowledge.
    let next = f
        .wait(
            "w1",
            CallInputs::default(),
            json!({"watch":"loop","timeout":600}),
        )
        .data
        .unwrap();
    assert_eq!(next["messages"][0]["messageId"], "m-arm");
    assert_ne!(first["attempt"], next["attempt"]);
    assert_eq!(ack(&next["attempt"]).failure, None);
    let idle = f.wait(
        "w1",
        CallInputs::default(),
        json!({"watch":"loop","timeout":0}),
    );
    assert_eq!(refusal(&idle).0, "msg.wait_timeout");
    assert_eq!(idle.diagnostics[0].facts.armed_for_secs, Some(0));
}

#[test]
fn mail_events_wait_confirms_only_the_recipients_full_delivery() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-event");
    let wait = |actor: &str, transport, defer_mark| {
        let body = json!({"mailbox":"w1", "after":"start","types":"mdkg.message.sent","timeout":0, "defer_mark":defer_mark});
        let op = mdkg_api::find("events.wait").unwrap();
        f.call(actor, transport)
            .run(op.name, &Request { op: op.name, body })
            .data
            .unwrap()
    };
    assert!(wait("w3", Transport::Library, false)["delivery"].is_null());
    for (transport, defer_mark) in [(Transport::Mcp, false), (Transport::Library, true)] {
        let deferred = wait("w1", transport, defer_mark);
        assert_eq!(deferred["delivery"]["mailbox"], "w1");
        assert_eq!(refusal(&f.ack("w1", &ids(&["m-event"]))).0, "msg.not_shown");
    }
    let given = wait("w1", Transport::Library, false);
    assert_eq!(given["event"]["data"]["message"]["messageId"], "m-event");
    assert_eq!(f.ack("w1", &ids(&["m-event"])).failure, None);
}

/// The registry binds msg.ack to its handler, which the CLI, MCP, serve and a
/// linked host all run.
#[test]
fn msg_ack_has_its_handler_in_the_registry() {
    let op = mdkg_api::find("msg.ack").expect("ack's row");
    assert!(op.handler.is_some(), "msg.ack runs in process");
    assert!(op.mcp.iter().any(|t| t.name == "ack"));
    assert!(op.idempotent, "an ack is safe to retry");
}

/// The same ack in process (typed, from a linked host), through the JSON
/// handler (serve) and over MCP gives the same data.
#[test]
fn an_ack_is_the_same_on_every_interface() {
    let f = Fixture::new();
    for id in ["m-lib", "m-json", "m-mcp"] {
        f.send("w2", "w1", id);
    }
    assert_eq!(f.read("w1").len(), 3);
    let typed = f.ack("w1", &ids(&["m-lib"]));
    assert_eq!(typed.failure, None, "{:?}", typed.diagnostics);
    let typed = serde_json::to_value(typed.data.expect("data")).expect("json");
    let served = f.ack_json(
        "w1",
        Transport::Http,
        json!({"ids": ["m-json"], "mailbox": "w1"}),
    );
    assert_eq!(served.failure, None, "{:?}", served.diagnostics);
    let mcp = f.ack_json("w1", Transport::Mcp, json!({"ids": ["m-mcp"]}));
    assert_eq!(mcp.failure, None, "{:?}", mcp.diagnostics);
    for (id, data) in [
        ("m-lib", typed),
        ("m-json", served.data.expect("data")),
        ("m-mcp", mcp.data.expect("data")),
    ] {
        assert_eq!(
            data,
            json!({"acked": [{"messageId": id, "mailbox": "w1"}], "purged": [], "skipped": []}),
            "{id}"
        );
    }
    assert!(f.read("w1").is_empty(), "every ack landed");
}

#[test]
fn shared_mail_reads_preserve_subsecond_ack_times_per_recipient() {
    let f = Fixture::new();
    let library = Transport::Library;
    f.run_at(
        "w4",
        library,
        SENT_MS,
        "channel.create",
        json!({"name": "ack-test", "member": ["w1", "w2", "w3"]}),
    );
    f.run_at(
        "w4",
        library,
        SENT_MS,
        "msg.send",
        json!({"channel": "ack-test", "kind": "note", "id": "m-exact", "text": "note"}),
    );
    for (actor, offset) in [("w1", 123), ("w2", 456)] {
        f.run_at(actor, library, SENT_MS + 1, "msg.inbox", json!({}));
        f.run_at(
            actor,
            library,
            SENT_MS + offset,
            "msg.ack",
            json!({"ids": ["m-exact"]}),
        );
    }
    let check = |data: Value| {
        let deliveries = data["messages"][0]["deliveries"]
            .as_array()
            .expect("deliveries");
        let expected = [("w1", Some(123)), ("w2", Some(456)), ("w3", None)];
        assert_eq!(deliveries.len(), expected.len(), "{data}");
        for (delivery, (mailbox, offset)) in deliveries.iter().zip(expected) {
            assert_eq!(delivery["mailbox"], mailbox);
            assert_eq!(
                delivery.get("ackedMs").cloned(),
                offset.map(|ms| json!(SENT_MS + ms)),
                "{delivery}"
            );
        }
    };
    for transport in [library, Transport::Http, Transport::Mcp] {
        check(f.run_at(
            "w1",
            transport,
            SENT_MS + 900,
            "msg.thread",
            json!({"channel": "ack-test"}),
        ));
        check(f.run_at(
            "w1",
            transport,
            SENT_MS + 900,
            "msg.inbox",
            json!({"all": true}),
        ));
    }
    check(f.run_at(
        "w4",
        library,
        SENT_MS + 900,
        "msg.list",
        json!({"mine": true}),
    ));
}

#[test]
fn legacy_null_ack_time_omits_acked_ms() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-legacy");
    f.read("w1");
    assert_eq!(f.ack("w1", &ids(&["m-legacy"])).failure, None);
    let updated = rusqlite::Connection::open(f.store())
        .expect("store")
        .execute(
            "UPDATE msg_deliveries SET acked_ms = NULL WHERE mailbox = 'w1'",
            [],
        )
        .expect("legacy ack");
    assert_eq!(updated, 1);
    let data = f
        .ran::<Value>(
            "w1",
            "msg.thread",
            &json!({"target": "m-legacy", "no_mark": true}),
        )
        .data
        .expect("thread");
    let legacy = &data["messages"][0]["deliveries"][0];
    assert_eq!(legacy["mailbox"], "w1");
    assert_eq!(legacy["state"], "acked");
    assert!(legacy.get("ackedMs").is_none(), "{legacy}");
}

/// Acking again is a no-op: the same answer, nothing new acked or purged.
#[test]
fn a_repeat_ack_keeps_the_first_acked_ms() {
    let f = Fixture::new();
    let run =
        |actor, offset, op, body| f.run_at(actor, Transport::Library, SENT_MS + offset, op, body);
    run(
        "w2",
        0,
        "msg.send",
        json!({"to": ["w1"], "kind": "note", "id": "m-1", "text": "note"}),
    );
    run("w1", 1, "msg.inbox", json!({}));
    let ack = |offset| {
        run(
            "w1",
            offset,
            "msg.ack",
            json!({"outcome": "done", "ids": ["m-1"]}),
        )
    };
    let first = ack(123);
    let again = ack(789);
    assert_eq!(
        first["acked"],
        json!([{"messageId": "m-1", "mailbox": "w1"}])
    );
    assert_eq!(again["acked"], first["acked"]);
    assert_eq!(again["purged"], json!([]));
    let data = run(
        "w1",
        900,
        "msg.thread",
        json!({"target": "m-1", "no_mark": true}),
    );
    assert_eq!(
        data["messages"][0]["deliveries"][0]["ackedMs"],
        SENT_MS + 123
    );
}

/// An unknown id, a malformed one and mail never shown keep their codes.
#[test]
fn an_unknown_or_unshown_message_is_refused() {
    let f = Fixture::new();
    let unknown = f.ack("w1", &ids(&["m-nowhere"]));
    assert_eq!(refusal(&unknown).0, "msg.unknown_message");
    let bad = f.ack("w1", &ids(&["not an id"]));
    assert_eq!(refusal(&bad).0, "msg.bad_id");
    f.send("w2", "w1", "m-unread");
    let unshown = f.ack("w1", &ids(&["m-unread"]));
    assert_eq!(refusal(&unshown).0, "msg.not_shown");
}

/// Another actor's message is refused, with nothing acked; over MCP the
/// hint points at the actor's own mailbox.
#[test]
fn another_actor_s_message_is_refused() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-1");
    f.read("w1");
    let refused = f.ack("w3", &ids(&["m-1"]));
    assert_eq!(refusal(&refused).0, "msg.not_holder");
    let over_mcp = f.ack_json("w3", Transport::Mcp, json!({"ids": ["m-1"]}));
    assert_eq!(
        refusal(&over_mcp),
        (
            "msg.not_holder",
            Some("ack only mail delivered to your own mailbox")
        )
    );
    // Over MCP a call acks only the actor's own mailbox, whatever it names.
    let named = f.ack_json(
        "w3",
        Transport::Mcp,
        json!({"ids": ["m-1"], "mailbox": "w1"}),
    );
    assert_eq!(refusal(&named).0, "msg.not_holder");
    // Naming another's mailbox elsewhere is refused too.
    let elsewhere = f.ack_json(
        "w3",
        Transport::Http,
        json!({"ids": ["m-1"], "mailbox": "w1"}),
    );
    assert_eq!(refusal(&elsewhere).0, "msg.not_holder");
    // Nobody else's ack took: w1 still has it, and acks it.
    assert_eq!(f.read("w1"), ["m-1"]);
    let own = f.ack("w1", &ids(&["m-1"]));
    assert_eq!(own.failure, None, "{:?}", own.diagnostics);
}

/// `through` acks what was listed up to that number, given as a number
/// (MCP's) or as `#N` text (the CLI's), skipping findings unless named.
#[test]
fn through_acks_up_to_a_number_on_every_interface() {
    let f = Fixture::new();
    for id in ["m-1", "m-2"] {
        f.send("w2", "w1", id);
    }
    f.read("w1");
    let op = mdkg_api::find("msg.inbox").expect("inbox's row");
    let all = f
        .call("w1", Transport::Library)
        .run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"all": true, "no_mark": true}),
            },
        )
        .data
        .expect("data");
    let first = all["messages"][0]["seq"].as_u64().expect("seq");
    let mcp = f.ack_json(
        "w1",
        Transport::Mcp,
        json!({"through": first, "kind": "note"}),
    );
    assert_eq!(mcp.failure, None, "{:?}", mcp.diagnostics);
    assert_eq!(mcp.data.expect("data")["acked"][0]["messageId"], "m-1");
    let rest = f.ack(
        "w1",
        &AckRequest {
            through: Some(format!("#{}", first + 10)),
            ..AckRequest::default()
        },
    );
    assert_eq!(rest.failure, None, "{:?}", rest.diagnostics);
    let rest = rest.data.expect("data");
    assert_eq!(rest.acked.len(), 1);
    assert_eq!(rest.acked[0].message_id, "m-2");
}

/// The CLI's argument rules hold for the interfaces that don't parse its
/// flags: ids or through, never both or neither, and kind only with
/// through.
#[test]
fn an_ack_names_ids_or_through() {
    let f = Fixture::new();
    for body in [
        json!({}),
        json!({"ids": ["m-1"], "through": 3}),
        json!({"ids": ["m-1"], "kind": "note"}),
        json!({"through": "soon"}),
    ] {
        let refused = f.ack_json("w1", Transport::Mcp, body.clone());
        assert_eq!(refusal(&refused).0, "usage.invalid_arguments", "{body}");
    }
}

/// A timeout leaves the watch's lease with this process between arms. A
/// request refused before it arms (an invalid signal, or a cursor past the
/// newest message checked atomically before taking the lease) never touched
/// it, so it releases nothing; a cancelled arm releases its own lease as it
/// ends; a page keeps it, and `done` releases it, however the rest of the
/// request reads.
#[test]
fn only_the_arm_or_done_releases_a_kept_watch() {
    let f = Fixture::new();
    let arm = json!({"watch": "loop", "timeout": 0});
    let timed_out = f.wait("w1", CallInputs::default(), arm.clone());
    assert_eq!(refusal(&timed_out).0, "msg.wait_timeout");
    assert!(f.kept("w1", "loop"));
    let refused = f.wait(
        "w1",
        CallInputs::default(),
        json!({"watch": "loop", "timeout": 0, "signal": "Not A Signal"}),
    );
    assert_eq!(refusal(&refused).0, "usage.invalid_arguments");
    assert!(
        f.kept("w1", "loop"),
        "a request that never armed holds nothing"
    );
    // A cursor past the newest message is validated atomically before
    // taking the lease, so the kept lease stays intact.
    let refused = f.wait(
        "w1",
        CallInputs::default(),
        json!({"watch": "loop", "timeout": 0, "after": 999}),
    );
    assert_eq!(refusal(&refused).0, "usage.invalid_arguments");
    assert!(
        f.kept("w1", "loop"),
        "an out-of-range cursor is refused before arming"
    );
    // A cancelled re-arm with mail waiting releases the lease.
    f.send("w2", "w1", "m-1");
    let mut inputs = CallInputs::default();
    inputs.cancel = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        true,
    )));
    f.wait("w1", inputs, arm.clone());
    assert!(!f.kept("w1", "loop"), "a cancelled arm releases it");
    // An uncancelled page keeps it; `done` releases it, even with a page
    // size an ordinary wait refuses.
    let page = f.wait("w1", CallInputs::default(), arm);
    assert_eq!(page.failure, None, "{:?}", page.diagnostics);
    assert!(f.kept("w1", "loop"));
    let done = f.wait(
        "w1",
        CallInputs::default(),
        json!({"watch": "loop", "done": true, "limit": 0}),
    );
    assert_eq!(done.failure, None, "{:?}", done.diagnostics);
    assert!(!f.kept("w1", "loop"));
    // A role's watch is completed only by the role's holder.
    let foreign = f.wait(
        "w1",
        CallInputs::default(),
        json!({"watch": "loop", "done": true, "mailbox": "role:reviewer"}),
    );
    assert!(foreign.failure.is_some(), "{:?}", foreign.diagnostics);
}

/// A wait that doesn't complete its watch sends no `done`, so a hub that
/// predates it still takes the request.
#[test]
fn a_wait_request_omits_done_unless_it_completes() {
    let plain = mdkg_api::mail::reads::WaitRequest {
        watch: Some("loop".into()),
        ..Default::default()
    };
    let body = serde_json::to_value(&plain).expect("JSON");
    assert_eq!(body.get("done"), None, "{body}");
    let done = mdkg_api::mail::reads::WaitRequest {
        done: true,
        ..plain
    };
    assert_eq!(serde_json::to_value(&done).expect("JSON")["done"], true);
}

/// Review 1 F1: a cancelled call writes nothing, however long it waited:
/// the store checks the cancel under its write lock, before the commit.
#[test]
fn a_cancelled_ack_writes_nothing() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-1");
    f.read("w1");
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut inputs = CallInputs::default();
    inputs.cancel = Some(cancel);
    let refused = f
        .ack_opened(
            "w1",
            OpenOptions::default(),
            inputs,
            json!({"ids": ["m-1"]}),
        )
        .expect("a call");
    assert_eq!(refusal(&refused).0, "api.draining");
    let mut through = CallInputs::default();
    through.cancel = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        true,
    )));
    let refused = f
        .ack_opened(
            "w1",
            OpenOptions::default(),
            through,
            json!({"through": 1000}),
        )
        .expect("a call");
    assert_eq!(refusal(&refused).0, "api.draining");
    // Still unacked; an uncancelled ack takes it.
    assert_eq!(f.read("w1"), ["m-1"]);
    let own = f.ack("w1", &ids(&["m-1"]));
    assert_eq!(own.failure, None, "{:?}", own.diagnostics);
}

/// Review 1 F2: a malformed ack is refused before any store is opened: a
/// newer store is never reached, and an older one isn't upgraded, even
/// where upgrades are allowed. A well-formed one meets the store's own
/// version checks in the handler.
#[test]
fn a_malformed_ack_touches_no_store() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-1");
    f.store_meta("schema", "99");
    let before = std::fs::read(f.store()).expect("store");
    let bad = f
        .ack_opened(
            "w1",
            OpenOptions::default(),
            CallInputs::default(),
            json!({"ids": ["not an id"]}),
        )
        .expect("the graph opens without its store");
    assert_eq!(refusal(&bad).0, "msg.bad_id");
    let good = f
        .ack_opened(
            "w1",
            OpenOptions::default(),
            CallInputs::default(),
            json!({"ids": ["m-1"]}),
        )
        .expect("the graph opens without its store");
    assert_eq!(refusal(&good).0, "coord.store_too_new");
    assert_eq!(std::fs::read(f.store()).expect("store"), before);

    let older = Fixture::new();
    older.send("w2", "w1", "m-1");
    older.store_meta("msg_schema", "2");
    let before = std::fs::read(older.store()).expect("store");
    let bad = older
        .ack_opened(
            "w1",
            OpenOptions::default().allow_store_upgrade(true),
            CallInputs::default(),
            json!({"ids": ["not an id"]}),
        )
        .expect("a call");
    assert_eq!(refusal(&bad).0, "msg.bad_id");
    assert_eq!(
        std::fs::read(older.store()).expect("store"),
        before,
        "nothing upgraded"
    );
}

/// Review 1 F3: a whole-valued JSON double is the whole number it names,
/// as MCP's tool arguments took it; a fraction is refused.
#[test]
fn through_takes_a_whole_valued_double() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-1");
    f.read("w1");
    let fraction = f.ack_json("w1", Transport::Mcp, json!({"through": 1.5}));
    assert_eq!(refusal(&fraction).0, "usage.invalid_arguments");
    let whole = f.ack_json("w1", Transport::Mcp, json!({"through": 1000.0}));
    assert_eq!(whole.failure, None, "{:?}", whole.diagnostics);
    assert_eq!(whole.data.expect("data")["acked"][0]["messageId"], "m-1");
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;

/// A remote `msg.ack` with its attempt token that overlaps its sender's
/// supersession answers `skipped`, reason `superseded`, never a bare `acked`,
/// on every retry and interface; mail the recipient acked before its sender
/// superseded it still answers `acked`.
#[test]
fn an_ack_overlapping_its_senders_supersession_is_skipped_not_acked() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-keep");
    f.read("w1");
    assert_eq!(f.ack("w1", &ids(&["m-keep"])).failure, None);
    f.send("w2", "w1", "m-old");
    let given = f
        .wait(
            "w1",
            CallInputs::default(),
            json!({"watch":"loop","timeout":600}),
        )
        .data
        .expect("delivered");
    assert_eq!(given["messages"][0]["messageId"], "m-old");
    // The sender replaces both while w1's ack of m-old is in flight.
    let sent = f.ran::<Value>(
        "w2",
        "msg.send",
        &json!({"to": ["w1"], "kind": "note", "id": "m-new", "text": "new",
                "supersedes": ["m-old", "m-keep"]}),
    );
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    let skipped = json!({"acked": [], "purged": [], "skipped": [{
        "messageId": "m-old", "seq": given["messages"][0]["seq"], "mailbox": "w1",
        "kind": "note", "reason": "superseded"}]});
    for transport in [Transport::Mcp, Transport::Http, Transport::Library] {
        let fenced = f.ack_json(
            "w1",
            transport,
            json!({"ids": ["m-old"], "attempt": given["attempt"]}),
        );
        assert_eq!(fenced.failure, None, "{:?}", fenced.diagnostics);
        assert_eq!(fenced.data.expect("data"), skipped);
        let by_id = f.ack_json("w1", transport, json!({"ids": ["m-old"]}));
        assert_eq!(by_id.data.expect("data"), skipped);
    }
    let again = f.ack("w1", &ids(&["m-keep"])).data.expect("again");
    assert_eq!(again.acked.len(), 1);
    assert_eq!(again.acked[0].message_id, "m-keep");
    assert!(again.skipped.is_empty());
}

/// A delivery replaced by its sender's `--slot` after a watch handed it out
/// answers its attempt-token ack `skipped`, reason `superseded`, never a bare
/// `acked`, on every retry; and a failure report on it counts nothing and
/// says so the same way, never a `failed` entry.
#[test]
fn a_slot_replaced_delivery_skips_its_attempt_ack_and_failure_report() {
    let f = Fixture::new();
    let slot = |id: &str| {
        let sent = f.ran::<Value>(
            "w2",
            "msg.send",
            &json!({"to": ["w1"], "kind": "note", "id": id, "text": id, "slot": "brief"}),
        );
        assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    };
    slot("m-brief-1");
    let given = f
        .wait(
            "w1",
            CallInputs::default(),
            json!({"watch":"loop","timeout":600}),
        )
        .data
        .expect("delivered");
    assert_eq!(given["messages"][0]["messageId"], "m-brief-1");
    slot("m-brief-2");
    let skipped = json!([{"messageId": "m-brief-1", "seq": given["messages"][0]["seq"],
        "mailbox": "w1", "kind": "note", "reason": "superseded"}]);
    let fenced = |extra: Value| {
        let mut body = json!({"ids": ["m-brief-1"], "attempt": given["attempt"]});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = f.ack_json("w1", Transport::Mcp, body);
        assert_eq!(r.failure, None, "{:?}", r.diagnostics);
        r.data.expect("data")
    };
    for _ in 0..2 {
        let acked = fenced(json!({}));
        assert_eq!(acked["acked"], json!([]), "{acked}");
        assert_eq!(acked["skipped"], skipped, "{acked}");
        let failed = fenced(json!({"disposition": "failed"}));
        assert_eq!(failed["skipped"], skipped, "{failed}");
        assert!(failed.get("failed").is_none(), "{failed}");
        assert_eq!(failed["acked"], json!([]), "{failed}");
    }
}
