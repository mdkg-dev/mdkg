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
use serde_json::Value;

use crate::dispatch;

/// This binary as a session's host: each call is its operation, run in
/// this process for this server's process and actor.
#[derive(Debug)]
struct Cli {
    /// The graph root every call runs against (`--root`).
    root: PathBuf,
    actor: Option<String>,
}

impl mcp::Host for Cli {
    fn answer(
        &self,
        op: &'static mdkg_api::OpSpec,
        body: Value,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Value {
        let on = dispatch::On {
            root: &self.root,
            actor: self.actor.clone(),
            caller: mdkg_api::Caller::this_process(),
            options: dispatch::options(mdkg_api::Upgrade::for_this_process(), false),
            transport: mdkg_api::Transport::Mcp,
            idempotency_key: None,
            // The session's trace, as its tool calls' subprocesses carried it.
            traceparent: mdkg_api::op::process_traceparent(),
            leases: mdkg_api::leases::inputs::Admission::paths_and_nodes().with_release_paths(),
            cancel,
            now_ms: None,
            caller_unidentified: false,
        };
        dispatch::answer(op, body, on).envelope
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

/// Set by main when the ref-mode clone's root graph is registered in a
/// folder ref mode doesn't read (#16095): the server starts without a gate,
/// and with no named actor, tools that need one return this refusal rather
/// than an identity error from that folder (Terra #16296).
pub(crate) static UNBOUND: std::sync::OnceLock<mdkg_format::Diagnostic> =
    std::sync::OnceLock::new();

/// Serves MCP on stdin and stdout until stdin closes ([`mdkg_api::mcp`]).
/// `gate` is the graph authority main's ref-mode gate read; identity uses
/// that same snapshot.
pub fn serve(
    root: &Path,
    actor: Option<String>,
    gate: Option<mdkg_api::graph_ref::Authority>,
) -> u8 {
    let _process_build =
        crate::version::hold_process(root, mdkg_run::builds::Kind::Mcp, Vec::new());
    // Explicit actors keep their CLI semantics. Otherwise capture a graph
    // authority and worktree identity once for this server's entire session.
    let named = actor
        .clone()
        .or_else(|| std::env::var(mdkg_ops::caller::ACTOR_ENV).ok())
        .filter(|a| !a.trim().is_empty());
    let hint = || Some("pass --as <name> or set MDKG_ACTOR".to_string());
    let (actor, no_actor) = match crate::coord::Repo::open(root) {
        Ok(_) if named.is_some() => (named, None),
        // The identity is captured once, so the server must restart after
        // the repair to pick it up.
        Ok(_) if UNBOUND.get().is_some() => {
            let d = UNBOUND.get().expect("set");
            let restart = "then restart this MCP server, which resolves its actor once";
            (
                None,
                Some((
                    d.code,
                    d.message.clone(),
                    Some(
                        d.hint
                            .as_ref()
                            .map_or_else(|| restart.to_owned(), |h| format!("{h}; {restart}")),
                    ),
                )),
            )
        }
        Ok(_) => {
            let identity = std::env::current_dir()
                .map_err(|e| {
                    (
                        Code::McpCliFailed,
                        format!("can't resolve the current directory: {e}"),
                        hint(),
                    )
                })
                .and_then(|cwd| {
                    match gate {
                        Some(authority) => mdkg_run::identity::capture_with(root, &cwd, authority),
                        None => mdkg_run::identity::capture_for_cwd(root, &cwd),
                    }
                    .map_err(|e| {
                        let actor_hint = "pass --as <name> or set MDKG_ACTOR";
                        let hint = e.hint.map_or_else(
                            || actor_hint.to_string(),
                            |hint| format!("{hint}; {actor_hint}"),
                        );
                        (
                            Code::parse(&e.code).unwrap_or(Code::McpCliFailed),
                            e.message,
                            Some(hint),
                        )
                    })
                });
            match identity {
                Ok(snapshot) if snapshot.actor.is_some() => (snapshot.actor, None),
                Ok(_) => (
                    None,
                    Some((
                        Code::McpCliFailed,
                        "couldn't resolve an actor for this worktree".into(),
                        hint(),
                    )),
                ),
                Err(error) => (None, Some(error)),
            }
        }
        Err(e) => (
            named,
            Some((
                e.diagnostic.code,
                e.diagnostic.message.clone(),
                e.diagnostic.hint.clone(),
            )),
        ),
    };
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
    });
    let config = mcp::Config {
        ops: crate::registry::ops(),
        actor,
        no_actor,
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
                });
                let config = mcp::Config {
                    ops,
                    actor: Some("lane-a".into()),
                    no_actor: None,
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

    /// T3 HOSTENTRY R2, generic over the table: every tool `mdkg mcp`
    /// serves runs through the kernel's session ([`mcp::Session`]) to its
    /// own row's handler, in this process as the server's actor, and
    /// answers the kernel's envelope for that row
    /// ([`mdkg_api::envelope::answer`]), the functions a host linking only
    /// mdkg-api serves with (`mdkg-api/tests/host.rs`). Each row is its
    /// registered `test.named:` stand-in, whose handler names the row it
    /// was called for (a call runs only the registry's rows, TYPEDPRIVATE
    /// review 1 F1). The reviewer tools, which find `entry.update` and
    /// `entry.list` by those names, reach the real rows instead, as
    /// `tests/entry.rs`' review_finding tests run them.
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
    /// answers `api.unsupported` (the last, `agents_use_key`, moved with
    /// P2CLI-AGENTS-2).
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
