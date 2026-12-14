//! The CLI's operations over HTTP: a request is matched to its operation by
//! the registry's route (`mdkg_ops::OPS`, through mdkg-serve's router), its
//! arguments are the path values with the JSON body (a write) or the query (a
//! read), and the operation runs in this process through the registry's
//! dispatcher (`crate::dispatch`). The response is the envelope the CLI
//! prints, with the HTTP status for its exit code, so the socket answers
//! exactly what the CLI and MCP do.
//!
//! - **Refused before admission:** a route no operation has, a
//!   host-class operation (the router), a stream other than
//!   `/v1/events` (none is served in 0.7.5).
//! - **Refused by admission:** any class but `any` (operator, host and
//!   decision operations), a decision post, a ledger `decide` or
//!   `residual`, a turn's or a role's lease; and every call once serve's
//!   program was replaced ([`super::binary::Binary::check`]).
//! - **A person's ledger writes and mail on loopback**. The
//!   kernel refuses a `human:*` actor's ops inside a turn, and loopback
//!   can't see the caller's process, so serve passes that transport fact
//!   with the call (`caller_unidentified`) and the kernel refuses a
//!   person's ledger writes and `msg send` there
//!   (`mdkg_api::Call::run`). Over the socket the peer check has refused a
//!   turn's caller.
//! - **Read calls** receive cancellation when the client goes away or the
//!   drain starts (after any turn grace). Long polls and `agents status`
//!   observe that flag and answer `api.draining` when cancelled.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mdkg_api::ErrorKind;
use mdkg_format::{Code, Diagnostic};
use mdkg_ops::registry::{Kind, Method, OpSpec};
use mdkg_serve::http::HeadExt;
use mdkg_serve::router::{Routed, Router};
use mdkg_wire::codec::Response;
use serde_json::{Map, Value};

use super::binary::Binary;
use super::local::{Delivered, Peer, Request, envelope, refusal};
use crate::ops_exec::served::{admit, refused_call};

/// The operations' routes, the graph they're served on, and serve's
/// program, checked before every call.
pub struct Ops {
    router: Router,
    root: PathBuf,
    graph_id: String,
    binary: Arc<Binary>,
}

impl std::fmt::Debug for Ops {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ops").finish_non_exhaustive()
    }
}

fn usage(message: &str) -> Response {
    refusal(
        ErrorKind::Usage,
        Diagnostic::error(Code::UsageInvalidArguments, message),
    )
}

fn unsupported(message: &str) -> Response {
    refusal(
        ErrorKind::Usage,
        Diagnostic::error(Code::ApiUnsupported, message),
    )
}

/// What a request asks of its call beside its arguments, from its headers.
#[derive(Debug, Default)]
struct Asked {
    /// `Idempotency-Key`.
    idempotency_key: Option<String>,
    /// A valid W3C `traceparent`: the call's records carry it.
    traceparent: Option<String>,
}

impl Ops {
    /// For the graph `graph_id`, served from `root`, routed over `ops`
    /// (the merged table, [`crate::registry::ops`]); every call checks `binary` first.
    pub fn new(ops: &'static [OpSpec], root: &Path, graph_id: &str, binary: Arc<Binary>) -> Self {
        Self {
            router: Router::new(ops),
            root: root.to_path_buf(),
            graph_id: graph_id.to_owned(),
            binary,
        }
    }

    /// The answer to a request no fixed route took.
    pub fn answer(&self, req: &Request<'_>) -> Response {
        let (op, params) = match self.router.route(req.head) {
            Ok(Routed::Op { op, params }) => (op, params),
            Ok(_) => return unsupported("serve-local serves the CLI's operations and GET /"),
            Err(r) => {
                // The router's reason is a fixed word, never the request's.
                let d = Diagnostic::error(
                    r.code,
                    format!("serve doesn't serve this request ({})", r.reason),
                );
                // An unknown route or method is `api.unsupported` (501) by
                // A12 and the serve design, for clients that re-read the
                // capabilities on it; the hint says what's served.
                let d = if r.code == Code::ApiUnsupported {
                    d.with_hint(
                        "serve answers GET /, GET /v1/events and the CLI's operations at \
                         their API v1 paths, by GET or POST; see docs/serve.md",
                    )
                } else {
                    d
                };
                return refusal(r.kind, d);
            }
        };
        if op.kind == Kind::Stream {
            return unsupported("this stream isn't served in 0.7.5; GET /v1/events is");
        }
        let given = match self.arguments(op, req) {
            Ok(given) => given,
            Err(r) => return r,
        };
        let route = op.http.expect("a routed operation has a route");
        let mut args = match route.bind(params, Some(Value::Object(given))) {
            Ok(args) => args,
            Err(message) => return usage(&message),
        };
        let header = |name: &str| {
            req.head
                .headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        let actor = header("mdkg-actor").unwrap_or_default();
        let unjudged = req.peer == Peer::Loopback
            && mdkg_api::unidentified_person_refusal(op, &actor, Some(&args)).is_some();
        // Every served operation has its handler (mdkg-api's not-moved
        // list is empty): a row without one is refused, never run as a CLI
        // subprocess or any other way.
        if op.handler.is_none() {
            return unsupported("this operation has no handler to serve it");
        }
        // Only a long poll may discard bytes sent ahead of its answer.
        if op.long_poll().is_some() {
            req.cancel
                .long_poll
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let cancel = (op.kind == Kind::Read).then(|| Arc::clone(&req.cancel.poll));
        // A raw HTTP client receives the full page only after the socket write.
        // A forwarding client may already own the deferred mark.
        let wait = (op.name == "msg.wait")
            .then(|| {
                serde_json::from_value::<mdkg_api::mail::reads::WaitRequest>(args.clone()).ok()
            })
            .flatten()
            .filter(|request| !request.no_mark && !request.defer_mark);
        let events = op.name == "events.wait"
            && serde_json::from_value::<mdkg_api::events::WaitRequest>(args.clone())
                .is_ok_and(|request| !request.defer_mark);
        if wait.is_some() {
            args["defer_mark"] = Value::Bool(true);
        }
        // The request's own W3C trace; one that isn't valid names none, as
        // W3C Trace Context says. Its records carry it, the deferred
        // `msg.shown` mark of what it delivered included.
        let traceparent = header("traceparent").filter(|t| mdkg_api::host::valid_traceparent(t));
        let report = {
            let mailbox = (op.name == "msg.ack")
                .then(|| req.marking.mailbox(&actor, args["mailbox"].as_str()));
            let _marking = mailbox.as_ref().map(|mailbox| mailbox.lock());
            self.moved(
                op,
                &args,
                actor.clone(),
                Asked {
                    idempotency_key: header("idempotency-key"),
                    traceparent: traceparent.clone(),
                },
                cancel,
                req.peer,
            )
        };
        if report.failure.is_none()
            && let Some(envelope) = &report.data
        {
            let data = &envelope["data"];
            let mark = if let Some(request) = wait {
                let listed = data["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(mdkg_api::mail::reads::delivered_body)
                    .collect::<Vec<_>>();
                (!listed.is_empty()).then_some((request.mailbox, listed))
            } else if events {
                serde_json::from_value::<mdkg_api::events::wait::MailDelivery>(
                    data["delivery"].clone(),
                )
                .ok()
                .map(|delivery| (Some(delivery.mailbox), vec![delivery.listed]))
            } else {
                None
            };
            if let Some((mailbox, mark_shown)) = mark {
                *req.cancel.mail.lock().unwrap_or_else(|e| e.into_inner()) = Some(Delivered {
                    actor,
                    mark: mdkg_api::mail::reads::InboxRequest {
                        mailbox,
                        mark_shown,
                        ..Default::default()
                    },
                    traceparent,
                });
            }
        }
        let mut status = mdkg_ops::codes::http_status(Some(op), &report);
        // A claim of a lease you already hold renews it: it creates nothing,
        // so it's 200, not a create's 201.
        if status == 201
            && report
                .data
                .as_ref()
                .is_some_and(|d| d["data"]["renewed"] == Value::Bool(true))
        {
            status = 200;
        }
        // A person's ledger write or mail from loopback, whose caller can't
        // be judged, is refused by the kernel (its one rule,
        // `unidentified_person_refusal`) and answered 403, as serve's turn
        // check at ingress is. Every other refusal keeps its kind's status,
        // an agent's actor refusals 400 among them.
        if unjudged
            && report.failure.is_some()
            && report
                .diagnostics
                .iter()
                .find(|d| d.severity == mdkg_format::Severity::Error)
                .is_some_and(|d| d.code == Code::ApiActorNotAllowed)
        {
            status = 403;
        }
        match report.data {
            Some(data) => Response {
                status,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: serde_json::to_vec(&data).unwrap_or_default(),
            },
            None => envelope(
                &mdkg_api::envelope::schema_id(&op.cli.join(".")),
                status,
                None,
                &report.diagnostics,
            ),
        }
    }

    /// Writes a delivered listing's deferred `msg.shown` mark, as its
    /// actor and with its request's own trace.
    pub(super) fn mark_delivered(&self, delivered: Delivered, peer: Peer) {
        let Delivered {
            actor,
            mark,
            traceparent,
        } = delivered;
        if let Some(op) = mdkg_api::find("msg.inbox") {
            let args = serde_json::json!({"mailbox": mark.mailbox, "mark_shown": mark.mark_shown});
            let asked = Asked {
                idempotency_key: None,
                traceparent,
            };
            self.moved(op, &args, actor, asked, None, peer);
        }
    }

    /// The registry's dispatcher for serve: an operation runs in this
    /// process, on the request's own arguments (its
    /// path values with its body or query) once serve admits them, as the
    /// graph's call for the request's actor. Framing only: the
    /// operation's handler checks the arguments. The caller is this
    /// process with no turn mark and no actor of its own. On loopback, which has no
    /// peer pid, the call carries that transport fact
    /// ([`mdkg_api::CallInputs::caller_unidentified`]): the kernel refuses
    /// a person's ledger writes and mail there, as no turn check can judge
    /// the caller.
    fn moved(
        &self,
        op: &'static OpSpec,
        args: &Value,
        actor: String,
        asked: Asked,
        cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
        peer: Peer,
    ) -> mdkg_ops::wire::Report {
        let Asked {
            idempotency_key,
            traceparent,
        } = asked;
        let given = match admit(op, Some(&self.graph_id), &actor, args) {
            Ok(given) => given,
            Err(refused) => return refused,
        };
        // Once serve's program was replaced, nothing more runs: it drains.
        if let Err(refused) = self.binary.check() {
            return refused_call(op, &refused);
        }
        let on = crate::dispatch::On {
            root: &self.root,
            actor: Some(actor),
            caller: mdkg_api::Caller {
                mark: None,
                actor: None,
                ..mdkg_api::Caller::this_process()
            },
            options: crate::dispatch::options(mdkg_api::Upgrade::for_this_process(), false),
            transport: mdkg_api::Transport::Http,
            idempotency_key,
            // The request's own trace, never serve's: that's no caller's.
            traceparent,
            leases: mdkg_api::leases::inputs::Admission::paths_and_nodes(),
            cancel,
            now_ms: None,
            caller_unidentified: peer == Peer::Loopback,
        };
        // Admission required a nonblank Mdkg-Actor. It names the caller
        // directly, with no CLI override.
        let answer =
            crate::dispatch::answer_with_actor(op, Value::Object(given), on, (true, false));
        mdkg_ops::wire::Report {
            data: Some(answer.envelope),
            diagnostics: answer.diagnostics,
            failure: answer.failure,
            busy: false,
        }
    }

    /// A read's arguments from its query, a write's from its JSON body;
    /// a read with a body, or a write with a query, is refused.
    fn arguments(&self, op: &OpSpec, req: &Request<'_>) -> Result<Map<String, Value>, Response> {
        let route = op.http.expect("a routed operation has a route");
        match route.method {
            Method::Get => {
                if !req.body.is_empty() {
                    return Err(usage("a read takes its arguments in the query, not a body"));
                }
                let pairs = req
                    .head
                    .query_pairs()
                    .map_err(|_| usage("the query isn't well formed"))?;
                let mut given = Map::new();
                for (name, value) in pairs {
                    match given.get_mut(&name) {
                        None => {
                            given.insert(name, Value::String(value));
                        }
                        Some(Value::Array(all)) => all.push(Value::String(value)),
                        Some(first) => {
                            let first = first.take();
                            given.insert(name, Value::Array(vec![first, Value::String(value)]));
                        }
                    }
                }
                Ok(given)
            }
            Method::Post => {
                if req.head.query.as_deref().is_some_and(|q| !q.is_empty()) {
                    return Err(usage(
                        "a write takes its arguments in the body, not the query",
                    ));
                }
                if req.body.is_empty() {
                    return Ok(Map::new());
                }
                match serde_json::from_slice(req.body) {
                    Ok(Value::Object(m)) => Ok(m),
                    _ => Err(usage("the request body isn't a JSON object")),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod abandon;

    use serde_json::json;

    use super::*;

    const GRAPH: &str = "0192f3a4-0000-7000-8000-000000000c04";

    /// A request over the local socket, from a process the kernel named.
    const SOCKET: Peer = Peer::Unix { pid: Some(1) };

    /// A request over `peer` to `path`, as `actor`, with `body`: the
    /// envelope serve answers.
    fn served(ops: &Ops, peer: Peer, path: &str, actor: &str, body: &Value) -> (u16, Value) {
        let head = mdkg_wire::codec::RequestHead {
            method: "POST".into(),
            path: path.into(),
            query: None,
            headers: vec![("mdkg-actor".into(), actor.into())],
        };
        let response = ops.answer(&Request {
            peer,
            head: &head,
            body: &serde_json::to_vec(body).expect("body"),
            cancel: &super::super::local::Cancel::default(),
            marking: &Default::default(),
        });
        let envelope = serde_json::from_slice(&response.body).expect("json");
        (response.status, envelope)
    }

    /// A failed transport can discard either wait's receipt and redeliver the body.
    /// Only the receipt from a successful write authorizes the ack.
    #[test]
    fn both_wait_routes_return_receipts_that_can_be_discarded_and_retried() {
        use super::super::local::Cancel;
        let root = crate::dispatch::tests::graph("http-wait-receipt");
        std::fs::write(
            root.join(".mdkg/config.json"),
            json!({
                "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
            })
            .to_string(),
        )
        .unwrap();
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent")));
        let ops = Ops::new(crate::registry::ops(), &root, GRAPH, binary);
        let post = |path, actor, body| served(&ops, SOCKET, path, actor, &body).1;
        let sent = post(
            "/v1/messages",
            "sender",
            json!({"to":"reader","kind":"note","id":"m1","text":"body"}),
        );
        assert_eq!(sent["ok"], true, "{sent}");
        let ack = || post("/v1/mailboxes/reader:ack", "reader", json!({"ids":["m1"]}));
        let marking = Default::default();
        let wait = |path: &str, query: &str| {
            let head = mdkg_wire::codec::RequestHead {
                method: "GET".into(),
                path: path.into(),
                query: Some(query.into()),
                headers: vec![("mdkg-actor".into(), "reader".into())],
            };
            let cancel = Cancel::default();
            let response = ops.answer(&Request {
                peer: SOCKET,
                head: &head,
                body: b"",
                cancel: &cancel,
                marking: &marking,
            });
            assert_eq!(
                response.status,
                200,
                "{}",
                String::from_utf8_lossy(&response.body)
            );
            cancel.mail.into_inner().unwrap()
        };
        // Drop the first receipt, as on a failed socket write. A forwarding
        // events reader can then read the body without taking a receipt here.
        assert!(wait("/v1/mailboxes/reader:wait", "watch=test&timeout=0").is_some());
        let events = "/v1/events:wait";
        let query = "mailbox=reader&after=start&types=mdkg.message.sent&timeout=0";
        assert!(wait(events, &format!("{query}&defer_mark=true")).is_none());
        assert_eq!(ack()["diagnostics"][0]["code"], "msg.not_shown");
        let delivered = wait(events, query).unwrap();
        assert_eq!(ack()["diagnostics"][0]["code"], "msg.not_shown");
        ops.mark_delivered(delivered, SOCKET);
        let acked = ack();
        assert_eq!(acked["data"]["acked"][0]["messageId"], "m1", "{acked}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// On loopback, which can't see the caller's process, a person's (any
    /// spelling of `human:`) ledger writes and mail are refused,
    /// `api.actor_not_allowed`, by the kernel that runs them: serve passes
    /// only the transport fact. Over the socket, and for an agent, nothing is
    /// refused for it, and a person's read or plain `done` on loopback isn't
    /// either.
    #[test]
    fn a_person_s_ledger_writes_and_mail_on_loopback_are_refused_by_the_kernel() {
        let root = crate::dispatch::tests::graph("serve-loopback-person");
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
        let ops = Ops::new(crate::registry::ops(), &root, GRAPH, binary);
        let nodes = format!("/v1/graphs/{GRAPH}/nodes/task-1");
        let cases = [
            (
                format!("{nodes}/entries:update"),
                json!({"op": {"op": "add", "kind": "finding", "title": "t"}}),
                "a person's ledger operations aren't served on loopback",
            ),
            (
                format!("{nodes}/entries:update"),
                json!({"op": {"op": "review.finding", "title": "t", "severity": "major"}}),
                "a person's ledger operations aren't served on loopback",
            ),
            (
                format!("{nodes}/entries:finding"),
                json!({"title": "t", "severity": "major"}),
                "a person's ledger operations aren't served on loopback",
            ),
            (
                format!("{nodes}/entries:add"),
                json!({"kind": "finding", "title": "t"}),
                "a person's ledger operations aren't served on loopback",
            ),
            (
                format!("{nodes}:done"),
                json!({"residual": "later"}),
                "a person's ledger operations aren't served on loopback",
            ),
            (
                "/v1/messages".into(),
                json!({"to": "rev", "text": "hi"}),
                "a person's mail isn't sent on loopback",
            ),
        ];
        let by_it = |envelope: &Value| {
            envelope["diagnostics"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|d| d["code"] == "api.actor_not_allowed")
        };
        for actor in ["human:alice", "Human:Alice"] {
            for (path, body, message) in &cases {
                let (status, envelope) = served(&ops, Peer::Loopback, path, actor, body);
                assert_eq!(envelope["ok"], false, "{actor} {path}: {envelope}");
                let d = &envelope["diagnostics"][0];
                assert_eq!(d["code"], "api.actor_not_allowed", "{path}: {envelope}");
                assert_eq!(d["message"], *message, "{path}: {envelope}");
                assert_eq!(status, 403, "{path}: {envelope}");
                // Over the socket, the peer check judged the caller.
                let (_, envelope) = served(&ops, SOCKET, path, actor, body);
                assert!(!by_it(&envelope), "{actor} {path}: {envelope}");
            }
        }
        // An agent's on loopback.
        for (path, body, _) in &cases {
            let (_, envelope) = served(&ops, Peer::Loopback, path, "lane-a", body);
            assert!(!by_it(&envelope), "{path}: {envelope}");
        }
        // A person's plain `done` on loopback.
        let (_, envelope) = served(
            &ops,
            Peer::Loopback,
            &format!("{nodes}:done"),
            "human:alice",
            &json!({}),
        );
        assert!(!by_it(&envelope), "{envelope}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `review_finding`'s round check is the ledger's, on its one op
    /// `review.finding`, so serve's `entries:finding` (the tool's row) and an
    /// `entries:update` op apply it as the CLI and MCP do: before any round,
    /// for a reviewer an open round doesn't name, and for the named reviewer
    /// once its round has closed, it's refused with `entry.not_allowed` (the
    /// op command fails the call) and adds nothing; the named reviewer's
    /// finding during its round is recorded.
    #[test]
    fn a_review_finding_over_http_needs_an_open_round_naming_the_actor() {
        // Committed reviewers `rev` and `rev2` and a worker `wrk`, all
        // reporting to `orchestrator`, classed from the registered graph
        // checkout, as `tests/entry.rs` builds them.
        let root = crate::dispatch::tests::graph("serve-review-finding");
        let git = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        std::fs::write(
            root.join(".mdkg/config.json"),
            json!({"schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
                "work": {"location": "git"}})
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".mdkg/agents")).unwrap();
        for (name, role) in [("rev", "reviewer"), ("rev2", "reviewer"), ("wrk", "worker")] {
            std::fs::write(
                root.join(format!(".mdkg/agents/{name}.json")),
                json!({"schema": "mdkg.agent.v1", "harness": "codex", "role": role,
                    "reports_to": "orchestrator", "mode": "auto"})
                .to_string(),
            )
            .unwrap();
        }
        std::fs::write(root.join(".gitignore"), ".worktrees/\n").unwrap();
        std::fs::create_dir_all(root.join(".mdkg/work")).unwrap();
        std::fs::write(
            root.join(".mdkg/work/task-one.md"),
            "---\nid: task-0192f3a4-0000-7000-8000-00000000c104\ntype: task\ntitle: One\nstatus: todo\n\
             created: 2026-11-23\nupdated: 2026-11-23\n---\nBody.\n",
        )
        .unwrap();
        git(&["add", "."]);
        crate::test_git::commit(&root, &["-qm", "fixture"]);
        git(&[
            "worktree",
            "add",
            "-q",
            ".worktrees/graph",
            "-b",
            "mdkg-graph",
        ]);
        git(&["config", &format!("mdkg.graph.{GRAPH}.worktree"), "graph"]);
        let base = git(&["rev-parse", "HEAD"]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "// reviewed\n").unwrap();
        git(&["add", "src/lib.rs"]);
        let node = "task-0192f3a4-0000-7000-8000-00000000c104";
        // The task's commit: a round's range holds one.
        crate::test_git::commit(&root, &["-qm", &format!("fix\n\nTask: {node}")]);
        let range = format!("{base}..{}", git(&["rev-parse", "HEAD"]));
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
        let ops = Ops::new(crate::registry::ops(), &root, GRAPH, binary);
        let nodes = format!("/v1/graphs/{GRAPH}/nodes/{node}");
        let findings = || {
            let head = mdkg_wire::codec::RequestHead {
                method: "GET".into(),
                path: format!("{nodes}/entries"),
                query: Some("kind=finding".into()),
                headers: vec![("mdkg-actor".into(), "rev".into())],
            };
            let listed = ops.answer(&Request {
                peer: SOCKET,
                head: &head,
                body: b"",
                cancel: &super::super::local::Cancel::default(),
                marking: &Default::default(),
            });
            let listed: Value = serde_json::from_slice(&listed.body).expect("json");
            assert_eq!(listed["ok"], true, "{listed}");
            listed["data"]["entries"].as_array().map_or(0, Vec::len)
        };
        let ok = |actor: &str, path: &str, body: Value| {
            let (status, envelope) = served(&ops, SOCKET, path, actor, &body);
            assert_eq!(envelope["ok"], true, "{actor} {path}: {status} {envelope}");
        };
        let refused = |actor: &str, title: &str| {
            let round_refusal = |envelope: &Value| {
                let d = &envelope["diagnostics"][0];
                assert_eq!(d["code"], "entry.not_allowed", "{actor}: {envelope}");
                assert!(
                    d["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("no open review round on this node names you")),
                    "{actor}: {envelope}"
                );
            };
            // `entries:finding`, the row MCP's `review_finding` runs: the
            // refusal fails the call.
            let (status, envelope) = served(
                &ops,
                SOCKET,
                &format!("{nodes}/entries:finding"),
                actor,
                &json!({"title": title, "severity": "major"}),
            );
            assert_eq!(envelope["ok"], false, "{actor}: {envelope}");
            assert_eq!(status, 409, "{actor}: {envelope}");
            round_refusal(&envelope);
            // The same op in an `entries:update`: its line is refused.
            let (_, envelope) = served(
                &ops,
                SOCKET,
                &format!("{nodes}/entries:update"),
                actor,
                &json!({"op": {"op": "review.finding", "title": title, "severity": "major"}}),
            );
            assert_eq!(
                envelope["data"]["results"][0]["code"], "entry.not_allowed",
                "{actor}: {envelope}"
            );
            round_refusal(&envelope);
        };
        // No round yet.
        refused("rev", "early");
        // A round naming rev: refused for rev2, an unnamed reviewer.
        ok("wrk", "/v1/leases", json!({"target": node}));
        ok(
            "orchestrator",
            "/v1/messages",
            json!({"to": ["rev"], "kind": "review_request", "node": node, "range": range,
                "text": "Review the fix"}),
        );
        refused("rev2", "not asked");
        assert_eq!(findings(), 0, "nothing added");
        // rev's own finding is recorded, backing its `findings` verdict.
        ok(
            "rev",
            &format!("{nodes}/entries:finding"),
            json!({"title": "Retry never stops", "severity": "major"}),
        );
        assert_eq!(findings(), 1);
        ok(
            "rev",
            &format!("{nodes}/entries:complete"),
            json!({"entry": "V1", "range": range, "verdict": "findings"}),
        );
        // Once its round has closed, refused for the reviewer it named.
        refused("rev", "late");
        assert_eq!(findings(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Each `api.actor_not_allowed` keeps the status serve answered before:
    /// 403 for a person's ledger write or mail on loopback, which the kernel
    /// now refuses
    /// (`a_person_s_ledger_writes_and_mail_on_loopback_are_refused_by_the_kernel`),
    /// and its kind's for the kernel's other actor refusals, such as an
    /// agent's read of mail waiting for another graph: 400, over the socket
    /// and on loopback alike.
    #[test]
    fn an_agent_s_actor_refusal_keeps_its_status_on_each_path() {
        let root = crate::dispatch::tests::graph("serve-actor-status");
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
        let ops = Ops::new(crate::registry::ops(), &root, GRAPH, binary);
        let foreign = "/v1/mailboxes/graph%3A0192f3a0-0000-7000-8000-000000000001%2Frev:read";
        for peer in [SOCKET, Peer::Loopback] {
            let (status, envelope) = served(&ops, peer, foreign, "lane-a", &json!({}));
            assert_eq!(envelope["ok"], false, "{peer:?}: {envelope}");
            assert_eq!(
                envelope["diagnostics"][0]["code"], "api.actor_not_allowed",
                "{peer:?}: {envelope}"
            );
            assert_eq!(status, 400, "{peer:?}: {envelope}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The loopback rule above is the kernel's, so it holds only where the
    /// kernel runs the call: every served operation it covers has its
    /// handler (serve refuses a row without one).
    #[test]
    fn every_served_ledger_write_and_mail_send_runs_in_the_kernel() {
        let covered: Vec<&OpSpec> = crate::registry::ops()
            .iter()
            .filter(|op| op.http.is_some())
            .filter(|op| {
                (op.name.starts_with("entry.") && op.kind == Kind::Write)
                    || matches!(op.name, "node.done" | "msg.send")
            })
            .collect();
        assert!(covered.len() > 3, "{covered:?}");
        for op in covered {
            assert!(op.handler.is_some(), "{} has no handler", op.name);
        }
    }

    fn moved(name: &str) -> &'static OpSpec {
        &crate::dispatch::tests::with_echo(mdkg_api::find(name).expect("op"))[0]
    }

    fn code(report: &mdkg_ops::wire::Report) -> &str {
        report.data.as_ref().expect("envelope")["diagnostics"][0]["code"]
            .as_str()
            .expect("code")
    }

    /// A routed row without a handler is refused, `api.unsupported`, and
    /// nothing runs: serve has no other way to run it.
    #[test]
    fn a_row_without_a_handler_is_refused() {
        let root = crate::dispatch::tests::graph("serve-unhandled");
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
        let inbox = mdkg_api::find("msg.inbox").expect("op");
        let table: &'static [OpSpec] = Box::leak(Box::new([OpSpec {
            handler: None,
            ..*inbox
        }]));
        let ops = Ops::new(table, &root, GRAPH, binary);
        let (status, envelope) = served(
            &ops,
            SOCKET,
            "/v1/mailboxes/alice:read",
            "alice",
            &json!({}),
        );
        assert_eq!(status, 501, "{envelope}");
        assert_eq!(
            envelope["diagnostics"][0]["code"], "api.unsupported",
            "{envelope}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_request_reaches_a_moved_operation_through_answer_and_the_registry() {
        let root = crate::dispatch::tests::graph("serve-answer");
        // No program at this path: only a call that spawns nothing answers.
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
        let table = crate::dispatch::tests::with_echo(mdkg_api::find("msg.inbox").expect("op"));
        let ops = Ops::new(table, &root, GRAPH, binary);
        let head = mdkg_wire::codec::RequestHead {
            method: "POST".into(),
            path: "/v1/mailboxes/alice:read".into(),
            query: None,
            headers: vec![
                ("mdkg-actor".into(), "alice".into()),
                ("idempotency-key".into(), "k-2".into()),
            ],
        };
        let response = ops.answer(&Request {
            peer: Peer::Unix { pid: Some(1) },
            head: &head,
            body: br#"{"all": true}"#,
            cancel: &super::super::local::Cancel::default(),
            marking: &Default::default(),
        });
        let envelope: Value = serde_json::from_slice(&response.body).expect("json");
        assert_eq!(response.status, 200, "{envelope}");
        assert_eq!(envelope["schema"], "mdkg.msg.inbox.v1");
        // The route's path value and the body, bound by the registry.
        assert_eq!(
            envelope["data"],
            json!({
                "request": {"mailbox": "alice", "all": true},
                "actor": "alice",
                "transport": "http",
                "key": "k-2",
            })
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `msg answered` is a long read: a POST to `:read` whose body holds
    /// the asks, so a thousand of them, far past a GET's request line,
    /// reach the operation and are answered in order.
    #[test]
    fn a_thousand_answered_asks_are_served_from_a_post_body() {
        let root = crate::dispatch::tests::graph("serve-answered");
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
        let ops = Ops::new(crate::registry::ops(), &root, GRAPH, binary);
        let route = mdkg_api::find("msg.answered")
            .and_then(|op| op.http)
            .expect("served");
        assert_eq!(
            (route.method, route.path),
            (Method::Post, "/v1/answers:read")
        );
        let asks: Vec<String> = (0..1_000)
            .map(|i| format!("request-{i},reviewer-{},0", i % 18))
            .collect();
        let body = serde_json::to_vec(&json!({"ask": asks})).expect("body");
        assert!(body.len() > 8 * 1024, "{} bytes", body.len());
        let head = mdkg_wire::codec::RequestHead {
            method: "POST".into(),
            path: route.path.into(),
            query: None,
            headers: vec![("mdkg-actor".into(), "alice".into())],
        };
        let response = ops.answer(&Request {
            peer: Peer::Unix { pid: Some(1) },
            head: &head,
            body: &body,
            cancel: &super::super::local::Cancel::default(),
            marking: &Default::default(),
        });
        let envelope: Value = serde_json::from_slice(&response.body).expect("json");
        assert_eq!(response.status, 200, "{envelope}");
        assert_eq!(envelope["schema"], "mdkg.msg.answered.v1");
        let answers = envelope["data"]["answers"].as_array().expect("answers");
        assert_eq!(answers.len(), 1_000);
        assert_eq!(answers[999]["request"], "request-999");
        assert!(
            answers
                .iter()
                .all(|a| a["known"] == false && a["answered"] == false)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_moved_operation_is_served_in_process_on_the_request_s_own_arguments() {
        let root = crate::dispatch::tests::graph("serve");
        // No program at this path: only a call that spawns nothing answers.
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
        let ops = Ops::new(crate::registry::ops(), &root, GRAPH, binary);
        let inbox = moved("msg.inbox");
        let args = json!({"mailbox": "alice", "all": true});
        let report = ops.moved(
            inbox,
            &args,
            "alice".into(),
            Asked {
                idempotency_key: Some("k-1".into()),
                traceparent: None,
            },
            None,
            SOCKET,
        );
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        let envelope = report.data.expect("envelope");
        assert_eq!(envelope["schema"], "mdkg.msg.inbox.v1");
        assert_eq!(envelope["ok"], true);
        // The request's own arguments, as serve bound them: no CLI flags.
        assert_eq!(
            envelope["data"],
            json!({"request": args, "actor": "alice", "transport": "http", "key": "k-1"})
        );
        // Serve's admission holds as for a CLI call: an actor, ...
        let refused = ops.moved(inbox, &args, " ".into(), Asked::default(), None, SOCKET);
        assert_eq!(code(&refused), "usage.invalid_arguments");
        // ... and this server's graph, whose id the request then drops.
        let list = moved("node.list");
        let named = |graph_id: &str| json!({"graph_id": graph_id, "status": "todo"});
        let refused = ops.moved(
            list,
            &named("another"),
            "alice".into(),
            Asked::default(),
            None,
            SOCKET,
        );
        assert_eq!(code(&refused), "api.graph_unknown");
        let report = ops.moved(
            list,
            &named(GRAPH),
            "alice".into(),
            Asked::default(),
            None,
            SOCKET,
        );
        assert_eq!(
            report.data.expect("envelope")["data"]["request"],
            json!({"status": "todo"})
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn moved_leases_keep_http_target_and_public_argument_restrictions() {
        let root = crate::dispatch::tests::graph("http-lease-admission");
        let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
        let ops = Ops::new(crate::registry::ops(), &root, GRAPH, binary);
        assert!(mdkg_api::find("lease.claim").unwrap().handler.is_some());
        let head = mdkg_wire::codec::RequestHead {
            method: "POST".into(),
            path: "/v1/leases".into(),
            query: None,
            headers: vec![
                ("mdkg-actor".into(), "alice".into()),
                ("idempotency-key".into(), "k-lease".into()),
            ],
        };
        for (path, given) in [
            ("/v1/leases", json!({"target": "run:lane-a"})),
            ("/v1/leases", json!({"target": "role:reviewer"})),
            ("/v1/leases", json!({"target": " RUN:x"})),
            (
                "/v1/leases",
                json!({"target": "src/lib.rs", "mode": "exclusive"}),
            ),
            (
                "/v1/leases",
                json!({"target": "src/lib.rs", "more": ["src/other.rs"]}),
            ),
            (
                "/v1/leases",
                json!({"target": "src/lib.rs", "node": "root:task-1"}),
            ),
            ("/v1/leases:release", json!({"target": "run:lane-a"})),
            ("/v1/leases:release", json!({"target": "ROLE:rev"})),
            ("/v1/leases:release", json!({"target": "lease-7"})),
            ("/v1/leases:release", json!({"scope": "role:reviewer"})),
            ("/v1/leases:renew", json!({"local_turn": "run:lane-a"})),
        ] {
            let head = mdkg_wire::codec::RequestHead {
                path: path.into(),
                ..head.clone()
            };
            let response = ops.answer(&Request {
                peer: Peer::Unix { pid: Some(1) },
                head: &head,
                body: &serde_json::to_vec(&given).unwrap(),
                cancel: &super::super::local::Cancel::default(),
                marking: &Default::default(),
            });
            let envelope: Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(envelope["ok"], false, "{given}: {envelope}");
            assert_eq!(
                envelope["diagnostics"][0]["code"], "usage.invalid_arguments",
                "{envelope}"
            );
        }
        assert!(!mdkg_coord_sqlite::git::store_path(&root).unwrap().exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
