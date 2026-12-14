//! `mdkg mcp`: the stdio MCP server for coding agents. The session is the
//! kernel's ([`mdkg_api::mcp`]); this binary resolves its actor once,
//! runs each call through its one dispatcher ([`crate::dispatch`]), and
//! reads and writes the session's lines on stdin and stdout.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mdkg_api::mcp;
use mdkg_format::Code;
use mdkg_ops::caller::Named;
use mdkg_run::identity::Mapping;
use serde_json::Value;

use crate::dispatch;

/// This binary as a session's host: each call is its operation, run in
/// this process for this server's process and actor.
#[derive(Debug)]
struct Cli {
    /// The graph root every call runs against (`--root`).
    root: PathBuf,
    actor: Option<String>,
    named_by: Option<Named>,
}

impl mcp::Host for Cli {
    fn answer(
        &self,
        op: &'static mdkg_api::OpSpec,
        body: Value,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Value {
        self.answer_traced(op, body, cancel, None)
    }

    fn answer_traced(
        &self,
        op: &'static mdkg_api::OpSpec,
        body: Value,
        cancel: Option<Arc<AtomicBool>>,
        traceparent: Option<&str>,
    ) -> Value {
        let on = dispatch::On {
            root: &self.root,
            actor: self.actor.clone(),
            caller: mdkg_api::Caller::this_process(),
            options: dispatch::options(mdkg_api::Upgrade::for_this_process(), false),
            transport: mdkg_api::Transport::Mcp,
            idempotency_key: None,
            // The call's own trace, else the session's, as its tool calls'
            // subprocesses carried it.
            traceparent: traceparent
                .map(str::to_owned)
                .or_else(mdkg_api::op::process_traceparent),
            leases: mdkg_api::leases::inputs::Admission::paths_and_nodes().with_release_paths(),
            cancel,
            now_ms: None,
            caller_unidentified: false,
        };
        let origin = (self.named_by.is_some(), self.named_by == Some(Named::Flag));
        dispatch::answer_with_actor(op, body, on, origin).envelope
    }
}

/// The session's messages on stdout, one line each.
#[derive(Debug)]
struct Stdout(Mutex<std::io::Stdout>);

impl mcp::Sink for Stdout {
    fn send(&self, message: &Value) -> bool {
        match self.0.lock() {
            Ok(mut out) => writeln!(out, "{message}").is_ok() && out.flush().is_ok(),
            Err(_) => false,
        }
    }
}

/// Set by main when the ref-mode clone's root graph is registered in a folder
/// ref mode doesn't read: the server starts without a gate, and with no named
/// actor, tools that need one return this refusal rather than an identity
/// error from that folder.
pub(crate) static UNBOUND: std::sync::OnceLock<mdkg_format::Diagnostic> =
    std::sync::OnceLock::new();

/// Serves MCP on stdin and stdout until stdin closes ([`mdkg_api::mcp`]).
/// `named` is the actor `--as` or `MDKG_ACTOR` named
/// ([`mdkg_ops::caller::named`], the rule every command takes), and who
/// named it. `gate` is the graph authority main's ref-mode gate read;
/// identity uses that same snapshot.
pub fn serve(
    root: &Path,
    named: Option<(String, Named)>,
    gate: Option<mdkg_api::graph_ref::Authority>,
) -> u8 {
    let _process_build =
        crate::version::hold_process(root, mdkg_run::builds::Kind::Mcp, Vec::new());
    let named_by = named.as_ref().map(|(_, by)| *by);
    let Resolved {
        actor,
        note,
        no_actor,
    } = resolve(root, named, gate);
    // An actor that can't be a mailbox keeps the other tools; the mail
    // tools refuse with the CLI's own reason.
    let no_mailbox = actor.as_deref().and_then(|a| {
        crate::msg::check_actor_mailbox(a, true).err().map(|e| {
            (
                e.diagnostic.code,
                e.diagnostic.message.clone(),
                e.diagnostic.hint.clone(),
            )
        })
    });
    let progress_every = std::env::var("MDKG_MCP_PROGRESS_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map_or(mcp::PROGRESS_EVERY, Duration::from_millis);
    let timeout_cap = std::env::var("MDKG_MCP_CALL_TIMEOUT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis);
    let host = Arc::new(Cli {
        root: root.to_path_buf(),
        actor: actor.clone(),
        named_by,
    });
    // A person can abandon outside turns. Keep every other tool, including
    // mail, out of both discovery and dispatch for that server.
    let ops = if actor.as_deref().is_some_and(mdkg_api::actor::is_person) {
        std::slice::from_ref(
            crate::registry::find("session.transition").expect("session transition"),
        )
    } else {
        crate::registry::ops()
    };
    let config = mcp::Config {
        ops,
        actor,
        no_actor,
        actor_note: Some(note),
        no_mailbox,
        progress_every,
        timeout_cap,
    };
    let session = mcp::Session::new(
        config,
        host,
        Arc::new(Stdout(Mutex::new(std::io::stdout()))),
    );
    mcp::serve(std::io::stdin().lock(), session);
    0
}

/// What to try when no actor resolved.
const NAME_ONE: &str = "pass --as <name> or set MDKG_ACTOR";

/// The identity is resolved once, so a repair takes a restart.
const RESTART: &str = "then restart this MCP server, which resolves its actor once";

/// The server's actor, resolved once at startup.
struct Resolved {
    actor: Option<String>,
    /// What the instructions say of it ([`mcp::Config::actor_note`]).
    note: String,
    /// Why the tools that need an actor refuse, when there's none (or
    /// the repository didn't open).
    no_actor: Option<mcp::Refusal>,
}

/// The server's actor: the one `named` (`--as`, then `MDKG_ACTOR`), in any
/// checkout; else the one the graph maps the server's folder to (a defined
/// agent's saved location or committed definition, then the worktree pattern:
/// [`mdkg_run::identity::mapped_actor`]); else none, and the tools that need
/// one refuse with `mcp.no_actor`. The CLI's last default, the worktree's
/// folder name, isn't one of these: a server answers for an agent, and a
/// folder's name doesn't say which.
fn resolve(
    root: &Path,
    named: Option<(String, Named)>,
    gate: Option<mdkg_api::graph_ref::Authority>,
) -> Resolved {
    // Every refusal for no actor says how to name one, after its own reason's
    // hint.
    let none = |(code, message, hint): mcp::Refusal| Resolved {
        actor: None,
        note: format!(
            "You have no actor: read-only tools answer, and tools that act as an actor refuse ({message}). To act, {NAME_ONE}, {RESTART}."
        ),
        no_actor: Some((
            code,
            message,
            Some(hint.map_or_else(
                || format!("{NAME_ONE}, {RESTART}"),
                |h| format!("{h}; {NAME_ONE}, {RESTART}"),
            )),
        )),
    };
    let opened = crate::coord::Repo::open(root);
    if let Some((actor, by)) = named {
        let by = match by {
            Named::Flag => "--as",
            Named::Env => "MDKG_ACTOR",
        };
        // A named actor's text comes from the caller's arguments or
        // environment: the instructions quote it only when it's a
        // well-formed name (no spaces, quotes or other text), the rule a
        // mailbox name keeps.
        let note = if mdkg_api::actor::check_mailbox(&actor).is_ok() {
            format!("You act as `{actor}`, named by {by}.")
        } else {
            format!(
                "You act as the actor {by} named. Its name isn't a well-formed actor name, so it isn't shown here, and the mail tools refuse it."
            )
        };
        return Resolved {
            note,
            actor: Some(actor),
            // Tools that need the repository still say why it didn't open.
            no_actor: opened.err().map(|e| {
                (
                    e.diagnostic.code,
                    e.diagnostic.message.clone(),
                    e.diagnostic.hint.clone(),
                )
            }),
        };
    }
    if let Err(e) = opened {
        return none((
            e.diagnostic.code,
            e.diagnostic.message.clone(),
            e.diagnostic.hint.clone(),
        ));
    }
    if let Some(d) = UNBOUND.get() {
        return none((d.code, d.message.clone(), d.hint.clone()));
    }
    let mapped = std::env::current_dir()
        .map_err(|e| {
            (
                Code::McpNoActor,
                format!("can't resolve the current directory: {e}"),
                None,
            )
        })
        .and_then(|cwd| {
            mdkg_run::identity::mapped_actor(root, &cwd, gate).map_err(|e| {
                (
                    Code::parse(&e.code).unwrap_or(Code::McpCliFailed),
                    e.message,
                    e.hint,
                )
            })
        });
    match mapped {
        Ok(Some((actor, by))) => {
            let by = match by {
                Mapping::Saved => "the location the launcher saved for that agent",
                Mapping::Definition => "a committed agent definition",
                Mapping::Pattern => "the graph's worktree pattern",
            };
            Resolved {
                note: format!(
                    "You act as `{actor}`: {by} maps this server's folder to it (no --as or MDKG_ACTOR was given)."
                ),
                actor: Some(actor),
                no_actor: None,
            }
        }
        Ok(None) => none((
            Code::McpNoActor,
            "no --as or MDKG_ACTOR was given, and no agent definition or worktree pattern maps this server's folder".into(),
            None,
        )),
        Err(refusal) => none(refusal),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A sink that lets a test wait for its reply before closing the session.
    struct Lines(std::sync::mpsc::Sender<Value>);

    impl mcp::Sink for Lines {
        fn send(&self, message: &Value) -> bool {
            self.0.send(message.clone()).is_ok()
        }
    }

    /// Each `(tool, arguments)` call's envelope, served by this binary's
    /// host over `ops` on the graph at `root` as `lane-a`, a session each
    /// (a session takes a bounded number of calls at once).
    pub(crate) fn served(
        root: &Path,
        ops: &'static [mdkg_api::OpSpec],
        calls: &[(&str, Value)],
    ) -> Vec<Value> {
        calls
            .iter()
            .map(|(name, arguments)| {
                let (send, replies) = std::sync::mpsc::channel();
                let host = Arc::new(Cli {
                    root: root.to_path_buf(),
                    actor: Some("lane-a".into()),
                    named_by: Some(Named::Env),
                });
                let config = mcp::Config {
                    ops,
                    actor: Some("lane-a".into()),
                    no_actor: None,
                    actor_note: None,
                    no_mailbox: None,
                    progress_every: mcp::PROGRESS_EVERY,
                    timeout_cap: None,
                };
                let mut session = mcp::Session::new(config, host, Arc::new(Lines(send)));
                let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                  "params": {"name": name, "arguments": arguments}});
                session.handle(call.to_string().as_bytes());
                let reply = replies
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap_or_else(|err| panic!("{name}: {err}"));
                session.close();
                assert_eq!(reply["id"], 1, "{name}: {reply}");
                let text = reply["result"]["content"]
                    .as_array()
                    .and_then(|c| c.last())
                    .and_then(|c| c["text"].as_str())
                    .unwrap_or_else(|| panic!("{name}: {reply}"));
                serde_json::from_str(text).expect("the envelope")
            })
            .collect()
    }

    #[test]
    fn a_tool_runs_its_operation_in_process_as_this_server_s_actor() {
        let root = dispatch::tests::graph("mcp");
        let inbox = mdkg_api::find("msg.inbox").expect("the row");
        let ops = dispatch::tests::with_echo(inbox);
        let given = json!({"all": true, "limit": 5});
        let [envelope] = <[Value; 1]>::try_from(served(&root, ops, &[("inbox", given.clone())]))
            .expect("one reply");
        assert_eq!(envelope["schema"], "mdkg.msg.inbox.v1");
        assert_eq!(envelope["ok"], true);
        // The tool call's arguments as they came: no CLI flags between.
        assert_eq!(
            envelope["data"],
            json!({"request": given, "actor": "lane-a", "transport": "mcp", "key": null})
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn moved_leases_keep_the_tools_target_and_argument_restrictions() {
        let root = dispatch::tests::graph("mcp-lease-admission");
        let calls = [
            ("lease_claim", json!({"target": "run:lane-a"})),
            ("lease_claim", json!({"target": "role:reviewer"})),
            ("lease_claim", json!({"target": " RUN:x"})),
            ("lease_claim", json!({"target": "Role:Ops"})),
            (
                "lease_claim",
                json!({"target": "src/lib.rs", "mode": "exclusive"}),
            ),
            (
                "lease_claim",
                json!({"target": "src/lib.rs", "exclusive": false}),
            ),
            (
                "lease_request",
                json!({"target":"run:lane-a", "reason":"r"}),
            ),
            (
                "lease_request",
                json!({"target":"role:reviewer", "reason":"r"}),
            ),
            ("lease_request", json!({"target":"src/lib.rs"})),
            ("lease_release", json!({"target": "run:lane-a"})),
            ("lease_release", json!({"target": "role:reviewer"})),
            ("lease_release", json!({"target": "lease-3"})),
            ("lease_release", json!({"scope": "role:reviewer"})),
            (
                "lease_release",
                json!({"target": "src/lib.rs", "more": ["src/other.rs"]}),
            ),
        ];
        let envelopes = served(&root, crate::registry::ops(), &calls);
        for ((name, given), envelope) in calls.iter().zip(&envelopes) {
            assert_eq!(envelope["ok"], false, "{name} {given}: {envelope}");
            assert_eq!(
                envelope["diagnostics"][0]["code"], "usage.invalid_arguments",
                "{name} {given}: {envelope}"
            );
        }
        assert!(!mdkg_coord_sqlite::git::store_path(&root).unwrap().exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Generic over the table: every tool `mdkg mcp` serves runs through the
    /// kernel's session ([`mcp::Session`]) to its own row's handler, in this
    /// process as the server's actor, and answers the kernel's envelope for
    /// that row ([`mdkg_api::envelope::answer`]), the functions a host
    /// linking only mdkg-api serves with (`mdkg-api/tests/host.rs`). Each row
    /// is its registered `test.named:` stand-in, whose handler names the row
    /// it was called for (a call runs only the registry's rows). The reviewer
    /// tools, which find `entry.update` and `entry.list` by those names,
    /// reach the real rows instead, as `tests/entry.rs`' review_finding tests
    /// run them.
    #[test]
    fn every_tool_reaches_its_own_row_through_the_kernel_s_session() {
        use mdkg_ops::registry::Arg;
        let root = dispatch::tests::graph("mcp-every-tool");
        let ops: &'static [mdkg_api::OpSpec] = Box::leak(
            crate::registry::ops()
                .iter()
                .filter(|op| op.handler.is_some() && op.name != "entry.update")
                .map(|op| *dispatch::tests::stand_in("named", op))
                .collect(),
        );
        let mut reached = Vec::new();
        for op in ops.iter().filter(|op| op.handler.is_some()) {
            for tool in op.mcp {
                // Each required argument, given a value of its kind.
                let arguments: serde_json::Map<String, Value> = tool
                    .contract
                    .args
                    .iter()
                    .filter(|a| tool.contract.required.contains(&a.key()))
                    .map(|a| {
                        let value = match a {
                            Arg::Flag(..) => json!(true),
                            Arg::Integer(..) | Arg::Count(..) => json!(1),
                            _ => json!("x"),
                        };
                        (a.key().to_string(), value)
                    })
                    .collect();
                let [envelope] = <[Value; 1]>::try_from(served(
                    &root,
                    ops,
                    &[(tool.name, Value::Object(arguments))],
                ))
                .expect("one reply");
                assert_eq!(
                    envelope["schema"],
                    mdkg_api::envelope::schema_id(&op.cli.join(".")),
                    "{}: {envelope}",
                    tool.name
                );
                assert_eq!(envelope["ok"], true, "{}: {envelope}", tool.name);
                assert_eq!(envelope["data"]["op"], op.name, "{}: {envelope}", tool.name);
                reached.push(tool.name);
            }
        }
        assert!(reached.len() > 20, "{reached:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Every tool this binary serves runs its operation's handler: none
    /// answers `api.unsupported` (the last, `agents_use_key`, moved too).
    #[test]
    fn every_tool_s_operation_has_its_handler() {
        let unhandled: Vec<&str> = crate::registry::ops()
            .iter()
            .filter(|op| op.handler.is_none())
            .flat_map(|op| op.mcp.iter().map(|tool| tool.name))
            .collect();
        assert!(unhandled.is_empty(), "{unhandled:?}");
    }
}
