//! `msg.ack` in process (MSGACKINPROC): a linked host such as Omni acks
//! through the registry's handler, the same function the CLI, MCP and
//! serve run, with no mdkg process. An ack is the same on every
//! interface; a repeat is a no-op; an unknown id and another actor's
//! mail are refused with their codes.

use std::path::{Path, PathBuf};

use mdkg_api::mail::acking::AckRequest;
use mdkg_api::mail::reads::InboxRequest;
use mdkg_api::mail::{AckData, InboxData};
use mdkg_api::{CallInputs, Caller, Kernel, OpenOptions, Options, Report, Request, Transport};
use serde_json::{Value, json};

const GRAPH: &str = "0192f3a0-0000-7000-8000-000000000001";

/// A git repository holding a format 0.7 graph with three agents,
/// committed on main.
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
        for name in ["w1", "w2", "w3"] {
            write(
                &format!(".mdkg/agents/{name}.json"),
                &json!({
                    "schema": "mdkg.agent.v1", "harness": "codex", "role": "worker",
                    "reports_to": "orchestrator", "mode": "auto"
                })
                .to_string(),
            );
        }
        git(&root, &["init", "-q", "-b", "main"]);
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
    /// library call as `actor`, its data decoded (TYPEDPRIVATE: the
    /// registry is the only public entry).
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

    fn store(&self) -> PathBuf {
        self.root.join(".git/mdkg/coord.sqlite")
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

/// R1: the registry binds msg.ack to its handler, which the CLI, MCP,
/// serve and a linked host all run.
#[test]
fn msg_ack_has_its_handler_in_the_registry() {
    let op = mdkg_api::find("msg.ack").expect("ack's row");
    assert!(op.handler.is_some(), "msg.ack runs in process");
    assert!(op.mcp.iter().any(|t| t.name == "ack"));
    assert!(op.idempotent, "an ack is safe to retry");
}

/// R1: the same ack in process (typed, as Omni calls it), through the
/// JSON handler (serve) and over MCP gives the same data.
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

/// Acking again is a no-op: the same answer, nothing new acked or purged.
#[test]
fn a_repeat_ack_is_a_no_op() {
    let f = Fixture::new();
    f.send("w2", "w1", "m-1");
    f.read("w1");
    let req = AckRequest {
        outcome: Some("done".into()),
        ..ids(&["m-1"])
    };
    let first = f.ack("w1", &req).data.expect("first");
    let again = f.ack("w1", &req);
    assert_eq!(again.failure, None, "{:?}", again.diagnostics);
    let again = again.data.expect("again");
    assert_eq!(first.acked.len(), 1);
    assert_eq!(again.acked.len(), 1);
    assert_eq!(again.acked[0].message_id, "m-1");
    assert!(again.purged.is_empty());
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
