//! `msg.forward`, `msg.import` and `msg.relay_in` in process (KERNELFIRST
//! P2MSG): a linked host carries mail on, in or across
//! graphs through the registry's handlers, the same functions the CLI and
//! serve run, with no mdkg process.

use std::path::{Path, PathBuf};

use mdkg_api::{Caller, Kernel, OpenOptions, Options, Report, Request, Transport};
use serde_json::{Value, json};

const GRAPH: &str = "0192f3a0-0000-7000-8000-0000000000c1";
const OTHER: &str = "0192f3a0-0000-7000-8000-0000000000c2";

/// A git repository holding a format 0.7 graph with three agents,
/// committed on main.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("mdkg-api-carry-{}", mdkg_format::Uuid7::now()));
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
        test_git::init(&root, "main");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "fixture"]);
        Self { root }
    }

    /// `op` through the registry's JSON handler, as `actor` over
    /// `transport`, from this process with `cwd` as the caller's folder:
    /// what every interface runs.
    fn run_in(
        &self,
        op: &str,
        actor: &str,
        transport: Transport,
        cwd: Option<&Path>,
        body: Value,
    ) -> Report {
        let op = mdkg_api::find(op).expect("the op's row");
        let caller = Caller {
            actor: None,
            cwd: cwd.map(Path::to_path_buf),
            ..Caller::this_process()
        };
        Kernel::new(Options::default())
            .open(&self.root, OpenOptions::default())
            .expect("the graph")
            .call_via(caller, Some(actor.to_owned()), transport, None)
            .expect("a call")
            .run(op.name, &Request { op: op.name, body })
    }

    fn run(&self, op: &str, actor: &str, body: Value) -> Report {
        self.run_in(op, actor, Transport::Library, Some(&self.root), body)
    }

    /// A note from `from` to `to` with id `id`.
    fn send(&self, from: &str, to: &str, id: &str) {
        let sent = self.run(
            "msg.send",
            from,
            json!({"to": to, "kind": "note", "id": id, "text": format!("note {id}")}),
        );
        assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    }

    /// `actor`'s inbox, listed and so marked shown (a forward needs it):
    /// each message as JSON.
    fn inbox(&self, actor: &str) -> Vec<Value> {
        let read = self.run("msg.inbox", actor, json!({}));
        assert_eq!(read.failure, None, "{:?}", read.diagnostics);
        read.data.expect("data")["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// A file holding `text`, by its absolute path.
    fn file(&self, name: &str, text: &str) -> String {
        let path = self.root.join(name);
        std::fs::write(&path, text).expect("file");
        path.to_string_lossy().into_owned()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git(root: &Path, args: &[&str]) {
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
}

/// The error code a refused report carries.
fn code(report: &Report) -> &str {
    assert!(report.failure.is_some(), "refused: {:?}", report.data);
    report
        .diagnostics
        .iter()
        .find(|d| d.severity == mdkg_format::Severity::Error)
        .map(|d| d.code.as_str())
        .expect("an error")
}

/// The three have their handlers in the registry, which every interface
/// runs.
#[test]
fn forward_import_and_relay_in_have_their_handlers_in_the_registry() {
    for name in ["msg.forward", "msg.import", "msg.relay_in"] {
        let op = mdkg_api::find(name).expect("row");
        assert!(op.handler.is_some(), "{name}");
    }
}

/// A forward through the handler, over serve's transport as over a linked
/// host's: the messages re-sent verbatim with their senders as one new
/// message, then acked with the default outcome. A request whose
/// `mailbox` is a null is refused at decoding and acks nothing.
#[test]
fn a_forward_re_sends_and_acks_through_the_registry() {
    let f = Fixture::new();
    f.send("w1", "w2", "n-1");
    assert_eq!(f.inbox("w2").len(), 1);
    // Given, but null or empty: refused, never read as the field left out
    // (every mailbox of w2's, the channel alone, the default kind or
    // outcome). Review 1 F1.
    f.run(
        "channel.create",
        "w2",
        json!({"name": "dev", "member": "w3"}),
    );
    for body in [
        json!({"ids": ["n-1"], "to": "w3", "mailbox": null}),
        json!({"ids": ["n-1"], "channel": "dev", "to": null}),
        json!({"ids": ["n-1"], "channel": "dev", "to": []}),
        json!({"ids": ["n-1"], "channel": "dev", "to": ""}),
        json!({"ids": ["n-1"], "to": "w3", "kind": null}),
        json!({"ids": ["n-1"], "to": "w3", "outcome": null}),
        json!({"ids": ["n-1"], "channel": null, "to": "w3"}),
    ] {
        let refused = f.run_in("msg.forward", "w2", Transport::Http, None, body.clone());
        assert_eq!(
            code(&refused),
            "usage.invalid_arguments",
            "{body}: {refused:?}"
        );
    }
    assert_eq!(f.inbox("w2").len(), 1, "nothing was acked");
    assert!(f.inbox("w3").is_empty(), "nothing was forwarded");

    let forwarded = f.run_in(
        "msg.forward",
        "w2",
        Transport::Http,
        None,
        json!({"ids": "n-1", "to": "w3", "text": "for you"}),
    );
    assert_eq!(forwarded.failure, None, "{:?}", forwarded.diagnostics);
    let data = forwarded.data.expect("data");
    let id = data["message"]["messageId"]
        .as_str()
        .expect("id")
        .to_owned();
    assert_eq!(
        data["acked"],
        json!([{"messageId": "n-1", "mailbox": "w2"}])
    );
    assert!(f.inbox("w2").is_empty(), "acked");
    let got = f.inbox("w3");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["messageId"], id.as_str());
    assert_eq!(got[0]["sender"], "w2");
    let text = got[0]["parts"].to_string();
    assert!(
        text.contains("for you") && text.contains("forwarded: #") && text.contains("note n-1"),
        "{text}"
    );
    // Acked now, so it can't be forwarded again.
    let again = f.run("msg.forward", "w2", json!({"ids": "n-1", "to": "w3"}));
    assert_eq!(code(&again), "msg.not_holder", "{again:?}");
    // A human doesn't forward: a forward sends.
    let human = f.run(
        "msg.forward",
        "human:ana",
        json!({"ids": "n-1", "to": "w3"}),
    );
    assert!(human.failure.is_some(), "{human:?}");
}

/// An import through the handler: the output's file, named relative to
/// the caller's folder, stored as the sender's message written by the
/// actor, once: the same output again is a duplicate.
#[test]
fn an_import_records_a_file_once_through_the_registry() {
    let f = Fixture::new();
    f.file("review.json", r#"{"verdict": "ok"}"#);
    let body = json!({
        "to": "w1", "kind": "findings", "from": "codex:run-7", "file": "review.json",
    });
    let first = f.run("msg.import", "launcher", body.clone());
    assert_eq!(first.failure, None, "{:?}", first.diagnostics);
    let data = first.data.expect("data");
    let id = data["message"]["messageId"].as_str().expect("id");
    assert!(id.starts_with("import:"), "{id}");
    assert_eq!(data["duplicate"], false);
    let again = f.run("msg.import", "launcher", body.clone());
    assert_eq!(again.data.expect("data")["duplicate"], true);
    let got = f.inbox("w1");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["sender"], "codex:run-7");
    assert_eq!(got[0]["via"], "launcher");
    assert_eq!(got[0]["parts"][0]["data"], json!({"verdict": "ok"}));
    // A relative file from a caller whose folder isn't known names
    // nothing; a human sender and a decision are refused.
    let unknown = f.run_in("msg.import", "launcher", Transport::Library, None, body);
    assert_eq!(code(&unknown), "usage.invalid_arguments", "{unknown:?}");
    let file = f.file("note.txt", "hi");
    for (from, kind) in [("human:ana", "note"), ("codex:run-8", "decision")] {
        let refused = f.run(
            "msg.import",
            "launcher",
            json!({"to": "w1", "kind": kind, "from": from, "file": file}),
        );
        assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage), "{from}");
    }
}

/// A relay-in through the handler: stored once per source message, with
/// its sender as the other graph's name and its origin as data; a retry
/// returns the first message.
#[test]
fn a_relay_in_stores_once_through_the_registry() {
    let f = Fixture::new();
    let file = f.file("body.txt", "a question from there");
    let body = json!({
        "source_graph": OTHER, "source_id": "q-1", "from": "orchestrator",
        "to": "w1", "kind": "question", "text_file": file, "refs": ["task-1"],
    });
    let first = f.run("msg.relay_in", "carrier", body.clone());
    assert_eq!(first.failure, None, "{:?}", first.diagnostics);
    let data = first.data.expect("data");
    assert_eq!(
        data["message"]["sender"],
        format!("graph:{OTHER}/orchestrator")
    );
    assert_eq!(data["duplicate"], false);
    assert_eq!(
        data["message"]["relayed"],
        json!({"source_graph": OTHER, "source_message_id": "q-1", "kind": "question",
            "relayed_by": "carrier", "refs": ["task-1"]})
    );
    let again = f.run("msg.relay_in", "someone-else", body);
    let again = again.data.expect("data");
    assert_eq!(again["duplicate"], true);
    assert_eq!(again["message"]["messageId"], data["message"]["messageId"]);
    // This graph's own id, and a decision, are refused.
    for (source, kind) in [(GRAPH, "question"), (OTHER, "decision")] {
        let refused = f.run(
            "msg.relay_in",
            "carrier",
            json!({"source_graph": source, "source_id": "q-2", "from": "orchestrator",
                "to": "w1", "kind": kind, "text_file": file}),
        );
        let expected = if kind == "decision" {
            "msg.bad_kind"
        } else {
            "msg.bad_id"
        };
        assert_eq!(code(&refused), expected, "{refused:?}");
    }
}

/// Review 1 F2: a read-only call reaches no store through the registry's
/// handlers, the only way a linked host runs them (TYPEDPRIVATE): each is
/// refused before it writes, and nothing is forwarded, imported or
/// relayed.
#[test]
fn a_read_only_call_writes_nothing_through_the_handlers() {
    let f = Fixture::new();
    f.send("w1", "w2", "n-1");
    assert_eq!(f.inbox("w2").len(), 1);
    let file = f.file("body.txt", "hi");
    // Held open, as a running mdkg holds it, so a read-only open reads it.
    let _held =
        mdkg_coord_sqlite::Store::open_for_repo(&f.root, 2 * 60 * 60 * 1000).expect("store");
    let call = |actor: &str| {
        Kernel::new(Options::default())
            .open(&f.root, OpenOptions::default().read_only(true))
            .expect("the graph")
            .call_via(
                Caller {
                    actor: None,
                    cwd: Some(f.root.clone()),
                    ..Caller::this_process()
                },
                Some(actor.to_owned()),
                Transport::Library,
                None,
            )
            .expect("a call")
    };
    let refused = |failure: Option<mdkg_api::ErrorKind>, what: &str| {
        assert!(failure.is_some(), "{what} wasn't refused");
    };
    let run = |actor: &str, name: &str, body: Value| {
        let op = mdkg_api::find(name).expect("the operation's row");
        call(actor)
            .run(op.name, &Request { op: op.name, body })
            .failure
    };
    let forward = run("w2", "msg.forward", json!({"ids": ["n-1"], "to": ["w3"]}));
    refused(forward, "forward");
    let import = run(
        "launcher",
        "msg.import",
        json!({"to": ["w3"], "kind": "note", "from": "codex:run-1", "file": file.clone()}),
    );
    refused(import, "import");
    let relayed = run(
        "carrier",
        "msg.relay_in",
        json!({"source_graph": OTHER, "source_id": "q-1", "from": "orchestrator",
            "to": "w3", "kind": "note", "text_file": file}),
    );
    refused(relayed, "relay-in");
    assert_eq!(f.inbox("w2").len(), 1, "nothing was acked");
    assert!(f.inbox("w3").is_empty(), "nothing reached w3");
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
