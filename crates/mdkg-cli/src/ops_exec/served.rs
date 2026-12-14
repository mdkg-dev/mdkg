//! serve's side of the operations: the arguments each served operation takes,
//! derived from its command's clap definition, and what serve admits of a
//! request ([`admit`]) before the registry's one dispatcher runs it in this
//! process (`crate::dispatch`). No operation runs as a CLI subprocess: the
//! last one without a handler, `affected.select`, was withdrawn in 0.7.5.

use std::collections::HashMap;
use std::sync::OnceLock;

use mdkg_api::ErrorKind;
use mdkg_format::{Code, Diagnostic};
use mdkg_ops::registry::{Arg, Class, OpSpec};
use mdkg_ops::wire::Report;
use serde_json::{Map, Value};

use mdkg_api::registry::args::check_keys;

/// The clap tree, built once: the derived argument tables borrow from it.
/// The CLI keeps the tree that parsed its command line ([`keep_cli`]);
/// otherwise it's built when first asked for.
pub(crate) fn cli() -> &'static clap::Command {
    use clap::CommandFactory;
    CLI.get_or_init(crate::Cli::command)
}

static CLI: OnceLock<clap::Command> = OnceLock::new();

/// Keeps `command`, the tree that parsed this process's command line, as
/// [`cli`], so the dispatcher doesn't build a second one. Parsing has
/// built it: each command it holds also carries the global options and
/// clap's own help and version flags, which the argument tables leave
/// out. A tree already kept stays.
pub(crate) fn keep_cli(command: clap::Command) {
    let _ = CLI.set(command);
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Whether `arg` is a text file's flag, `--<key>-file`: the CLI reads the
/// file (`-`: its stdin) and the request carries its text as `<key>`, as
/// MCP and HTTP give the text itself.
pub(crate) fn is_text_file(arg: Arg) -> bool {
    match arg {
        Arg::Text(key, flag) => flag
            .strip_prefix("--")
            .and_then(|f| f.strip_suffix("-file"))
            .is_some_and(|stem| stem == key),
        _ => false,
    }
}

/// The arguments the CLI command `words` takes over HTTP, derived from its
/// clap definition so the two can't drift: each positional by its name,
/// each documented flag by its long name with `_` for `-`. Left out:
/// `--json` (always given), the global options (the server sets them),
/// hidden flags (internal to mdkg), and flags that read a file by path,
/// except a data file, which takes the JSON value itself on stdin as MCP's
/// `data` does, and a body file, whose request carries the text itself as
/// `body` ([`is_text_file`]).
fn derive_args(words: &[&str]) -> Option<Vec<Arg>> {
    let mut args: Vec<_> = request_args(words)?
        .into_iter()
        .map(|(_, arg)| arg)
        .collect();
    // A forwarding HTTP reader can confirm delivery at its own output boundary.
    if matches!(words, ["msg" | "events", "wait"]) {
        args.push(Arg::Flag("defer_mark", "--defer-mark"));
    }
    Some(args)
}

/// The public arguments, each with its clap id. CLI and HTTP derive their
/// common arguments from this table; the CLI also binds hidden arguments.
/// Each command's two views are cached, so a long-lived host allocates no
/// more names when it asks again.
pub(crate) fn request_args(words: &[&str]) -> Option<Vec<(&'static str, Arg)>> {
    request_args_in(words, false)
}

/// The CLI binds every argument declared in clap, including internal ones.
/// HTTP keeps the public subset from `request_args`.
pub(crate) fn cli_request_args(words: &[&str]) -> Option<Vec<(&'static str, Arg)>> {
    request_args_in(words, true)
}

fn request_args_in(words: &[&str], hidden: bool) -> Option<Vec<(&'static str, Arg)>> {
    type Tables = HashMap<(String, bool), Option<Vec<(&'static str, Arg)>>>;
    static TABLES: OnceLock<std::sync::Mutex<Tables>> = OnceLock::new();
    let mut tables = TABLES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tables
        .entry((words.join(" "), hidden))
        .or_insert_with(|| derive_request_args(cli(), words, hidden))
        .clone()
}

/// [`request_args`], derived from the tree `cli`, built or not: with
/// `hidden`, the arguments clap hides too.
fn derive_request_args(
    cli: &'static clap::Command,
    words: &[&str],
    hidden: bool,
) -> Option<Vec<(&'static str, Arg)>> {
    let mut cmd = cli;
    for word in words {
        cmd = cmd.find_subcommand(word)?;
    }
    let mut positionals: Vec<&'static clap::Arg> = cmd.get_positionals().collect();
    positionals.sort_by_key(|a| a.get_index());
    let mut args: Vec<(&'static str, Arg)> = positionals
        .into_iter()
        .filter(|a| hidden || !a.is_hide_set())
        .map(|a| {
            let id = a.get_id().as_str();
            let arg = if matches!(a.get_action(), clap::ArgAction::Append) {
                Arg::Positionals(id)
            } else {
                Arg::Positional(id)
            };
            (id, arg)
        })
        .collect();
    for a in cmd.get_arguments() {
        let Some(long) = a.get_long() else { continue };
        if a.is_positional() || a.is_global_set() || (!hidden && a.is_hide_set()) || long == "json"
        {
            continue;
        }
        let id = a.get_id().as_str();
        let flag = leak(format!("--{long}"));
        if let Some(stem) = long.strip_suffix("-file") {
            match stem {
                "data" | "op" | "dispositions" => {
                    args.push((id, Arg::Data(leak(stem.to_string()), flag)))
                }
                // A text file: the request carries its text as `body`
                // ([`is_text_file`]).
                "body" => args.push((id, Arg::Text(leak(stem.to_string()), flag))),
                _ => {}
            }
            continue;
        }
        let key = leak(long.replace('-', "_"));
        let arg = match a.get_action() {
            clap::ArgAction::SetTrue => Arg::Flag(key, flag),
            clap::ArgAction::Append if a.get_value_delimiter().is_some() => Arg::List(key, flag),
            clap::ArgAction::Append => Arg::Repeated(key, flag),
            clap::ArgAction::Set => Arg::Text(key, flag),
            _ => continue,
        };
        args.push((id, arg));
    }
    Some(args)
}

/// Each served operation's arguments, derived once.
fn served_args(op: &OpSpec) -> Option<&'static [Arg]> {
    // By the command, which alone the arguments derive from.
    static TABLE: OnceLock<HashMap<&'static [&'static str], Vec<Arg>>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            crate::registry::ops()
                .iter()
                .filter(|op| op.http.is_some())
                .filter_map(|op| Some((op.cli, derive_args(op.cli)?)))
                .collect()
        })
        .get(op.cli)
        .filter(|_| op.http.is_some())
        .map(Vec::as_slice)
}

/// A request's values as `map_args` takes them: a query gives every value
/// as a string, and a JSON body may give a number or a boolean for a text
/// flag, so text takes either and a flag takes `"true"` or `"false"`.
fn normalise(args: &[Arg], given: &mut Map<String, Value>) {
    for arg in args {
        let Some(value) = given.get_mut(arg.key()) else {
            continue;
        };
        match (arg, &*value) {
            (Arg::Text(..), Value::Number(n)) => *value = Value::String(n.to_string()),
            (Arg::Text(..), Value::Bool(b)) => *value = Value::String(b.to_string()),
            (Arg::Flag(..), Value::String(s)) if s == "true" || s == "false" => {
                *value = Value::Bool(s == "true");
            }
            _ => {}
        }
    }
}

/// What the HTTP surface refuses that the CLI takes: a decision as a ledger
/// op, and any person's ruling a coordinator records (`for`), which are made
/// with the CLI or MCP (a decision post the send's handler refuses over HTTP
/// itself); a turn's or a role's lease, which belong to the launcher and
/// interactive sessions; and a lease id in place of the scope a release
/// names, since it could name either.
fn refused(op: &OpSpec, given: &Map<String, Value>) -> Option<String> {
    // A ruling on any served op (`entry req`'s `--for`, say), not only in
    // an op object: serve judges its own process's turn, never its HTTP
    // caller's, so the caller check a ruling needs can't run here.
    if given.contains_key("for") || given.contains_key("ruling") {
        return Some(RULING_OVER_HTTP.into());
    }
    match op.name {
        "entry.update" => {
            let ops = match given.get("op") {
                Some(Value::Array(ops)) => ops.iter().collect(),
                Some(op) => vec![op],
                None => Vec::new(),
            };
            ops.iter()
                .any(|o| {
                    o.get("op")
                        .and_then(Value::as_str)
                        .is_some_and(|o| matches!(o.trim(), "decide" | "residual"))
                        || o.get("for").is_some()
                        || o.get("ruling").is_some()
                })
                .then(|| RULING_OVER_HTTP.into())
        }
        _ => None,
    }
}

/// Why HTTP refuses a ledger decision, a residual or a person's ruling.
const RULING_OVER_HTTP: &str = "a ledger decision, residual or person's ruling (`for`) isn't \
                                made over HTTP: record it with the CLI or MCP";

/// The CLI envelope for a call refused before, or without, the CLI's own:
/// the command's schema, as MCP's are.
fn refusal(op: &OpSpec, code: Code, kind: ErrorKind, message: &str) -> Report {
    refusal_with(op, Diagnostic::error(code, message), kind)
}

/// [`refusal`] for a diagnostic of its own, a hint and all.
fn refusal_with(op: &OpSpec, diagnostic: Diagnostic, kind: ErrorKind) -> Report {
    let envelope = mdkg_api::envelope::answer(op, Report::refused(kind, diagnostic.clone()));
    Report {
        data: Some(envelope),
        ..Report::refused(kind, diagnostic)
    }
}

/// Who acts comes from the request alone, never the server's own actor:
/// `Mdkg-Actor` is trusted exactly as `--as`, and a request naming none,
/// or a blank one, is refused. Every served route checks it: the
/// operations ([`admit`]) and the events stream.
pub(crate) fn require_actor(op: &OpSpec, actor: &str) -> Result<(), Report> {
    if actor.trim().is_empty() {
        return Err(refusal_with(
            op,
            Diagnostic::error(
                Code::UsageInvalidArguments,
                "the request names no actor: send the `Mdkg-Actor` header",
            )
            .with_hint("`Mdkg-Actor: <actor>` names who acts, as `--as` does for the CLI"),
            ErrorKind::Usage,
        ));
    }
    Ok(())
}

/// `op` isn't served over HTTP.
fn unsupported(op: &OpSpec) -> Report {
    refusal(
        op,
        Code::ApiUnsupported,
        ErrorKind::Usage,
        "this operation isn't served over HTTP",
    )
}

/// What serve checks of every request before the registry's dispatcher
/// runs it in this process: a
/// route and the `any` class, a body that's a JSON object, the graph it
/// names this server's (`graph_id` is then dropped: the graph is the
/// call's), an actor, and nothing HTTP refuses ([`refused`]: a decision,
/// a turn's or a role's lease). The arguments, or the refusal.
pub(crate) fn admit(
    op: &OpSpec,
    graph_id: Option<&str>,
    actor: &str,
    body: &Value,
) -> Result<Map<String, Value>, Report> {
    let Some(route) = op.http else {
        return Err(unsupported(op));
    };
    if op.class != Class::Any {
        return Err(unsupported(op));
    }
    let mut given = match body {
        Value::Null => Map::new(),
        Value::Object(m) => m.clone(),
        _ => {
            return Err(refusal(
                op,
                Code::UsageInvalidArguments,
                ErrorKind::Usage,
                "the request body isn't a JSON object",
            ));
        }
    };
    if route.names().any(|n| n == "graph_id") {
        let named = given.remove("graph_id");
        if named.as_ref().and_then(Value::as_str) != graph_id {
            return Err(refusal(
                op,
                Code::ApiGraphUnknown,
                ErrorKind::NotFound,
                "this server doesn't serve that graph",
            ));
        }
    }
    require_actor(op, actor)?;
    // A read that waits (the registry's `Wait`) outlasts a served call: its
    // route is a plain read until a long poll of its own (a `:wait` route)
    // serves it.
    if let Some(wait) = op.waits()
        && given.contains_key(wait.arg)
    {
        return Err(refusal(
            op,
            Code::UsageInvalidArguments,
            ErrorKind::Usage,
            &format!(
                "`{}` isn't served over HTTP: read the page and ask again from its cursor, or wait with the CLI or MCP",
                wait.arg
            ),
        ));
    }
    // A long poll's wait over its longest is refused, never quietly cut
    // short (S3; MCP's `inbox_wait` cuts it instead). One that isn't a
    // number goes to the handler, which refuses it.
    if let Some(poll) = op.long_poll()
        && let Some(asked) = given.get(poll.arg).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        && asked > poll.max_secs
    {
        return Err(refusal(
            op,
            Code::UsageInvalidArguments,
            ErrorKind::Usage,
            &format!("`{}` is at most {} seconds", poll.arg, poll.max_secs),
        ));
    }
    let args = served_args(op).ok_or_else(|| unsupported(op))?;
    normalise(args, &mut given);
    check_keys(op.name, args, &[], &given)
        .map_err(|message| refusal(op, Code::UsageInvalidArguments, ErrorKind::Usage, &message))?;
    // What HTTP never takes, whichever way the call runs.
    if let Some(why) = refused(op, &given) {
        return Err(refusal(
            op,
            Code::UsageInvalidArguments,
            ErrorKind::Usage,
            &why,
        ));
    }
    Ok(given)
}

/// Why serve's check before a call refused it: the envelope's code and
/// message, and the report's kind. serve checks that its binary is the one it
/// started (`Binary::check`), so a reinstalled build drains the server rather
/// than serving requests.
#[derive(Debug, Clone)]
pub(crate) struct Refused {
    pub(crate) code: Code,
    pub(crate) kind: ErrorKind,
    pub(crate) message: String,
}

/// The answer to a call serve's check refused: the command's envelope,
/// as every refusal here is.
pub(crate) fn refused_call(op: &OpSpec, refused: &Refused) -> Report {
    refusal(op, refused.code, refused.kind, &refused.message)
}

#[cfg(test)]
mod tests {
    use crate::registry::{find, ops};
    use serde_json::json;

    use super::*;

    /// A refusal before dispatch: the command's envelope, byte for byte,
    /// as the served body, with the refusal's kind (its HTTP status) and
    /// diagnostic kept on the report.
    #[test]
    fn a_pre_dispatch_refusal_is_its_command_s_envelope() {
        let op = find("entry.update").expect("the row");
        let d =
            Diagnostic::error(Code::UsageInvalidArguments, "not over HTTP").with_hint("use MCP");
        let refused = refusal_with(op, d.clone(), ErrorKind::Usage);
        assert_eq!(
            serde_json::to_string(refused.data.as_ref().expect("the body")).unwrap(),
            r#"{"schema":"mdkg.entry.update.v1","ok":false,"diagnostics":[{"code":"usage.invalid_arguments","severity":"error","message":"not over HTTP","hint":"use MCP"}]}"#
        );
        assert_eq!(refused.failure, Some(ErrorKind::Usage));
        assert_eq!(refused.diagnostics, [d]);
        assert!(!refused.busy);
    }

    #[test]
    fn every_served_operation_takes_its_path_values() {
        for op in ops() {
            let Some(route) = op.http else { continue };
            let args = served_args(op).unwrap_or_else(|| panic!("{} has no arguments", op.name));
            let keys: Vec<&str> = args.iter().map(|a| a.key()).collect();
            let mut unique = keys.clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(unique.len(), keys.len(), "{}: {keys:?}", op.name);
            for name in route.names().filter(|n| *n != "graph_id") {
                assert!(keys.contains(&name), "{}: `{name}` in {keys:?}", op.name);
            }
            // The server sets these; a request never does.
            for global in ["root", "as", "allow_store_upgrade", "json"] {
                assert!(!keys.contains(&global), "{}: {global}", op.name);
            }
        }
    }

    /// The CLI keeps the tree that parsed its command line ([`keep_cli`]),
    /// which parsing built: every operation's request arguments are the
    /// same from it as from a tree that wasn't.
    #[test]
    fn a_built_tree_gives_the_same_request_arguments() {
        use clap::CommandFactory;
        let fresh: &'static clap::Command = Box::leak(Box::new(crate::Cli::command()));
        let mut built = crate::Cli::command();
        built.build();
        let built: &'static clap::Command = Box::leak(Box::new(built));
        let mut compared = 0;
        for op in ops() {
            let fresh = derive_request_args(fresh, op.cli, false);
            assert_eq!(
                format!("{fresh:?}"),
                format!("{:?}", derive_request_args(built, op.cli, false)),
                "{}",
                op.name
            );
            compared += usize::from(fresh.is_some());
        }
        assert!(compared > 50, "only {compared} operations have a command");
    }

    const GRAPH: &str = "0192f3a4-0000-7000-8000-000000000c04";

    #[test]
    fn a_command_s_request_table_is_derived_once() {
        let first = request_args(&["msg", "inbox"]).expect("table");
        let again = request_args(&["msg", "inbox"]).expect("table");
        // The same leaked names, not new ones: nothing more is allocated.
        assert_eq!(first.len(), again.len());
        for ((a, x), (b, y)) in first.iter().zip(&again) {
            assert!(std::ptr::eq(*a, *b));
            assert!(std::ptr::eq(x.key(), y.key()));
        }
        assert!(request_args(&["no-such-command"]).is_none());
    }

    fn code(report: &Report) -> &str {
        report.data.as_ref().expect("envelope")["diagnostics"][0]["code"]
            .as_str()
            .expect("code")
    }

    #[test]
    fn a_read_that_waits_is_served_only_as_a_plain_read() {
        let events = find("agents.events").expect("agents.events");
        let page = admit(events, None, "lane-a", &json!({"after": "x.1", "limit": 5}))
            .expect("a plain read");
        assert_eq!(page.get("after"), Some(&json!("x.1")));
        for body in [json!({"wait": 30}), json!({"wait": "0"})] {
            let refused = admit(events, None, "lane-a", &body).expect_err("refused");
            assert_eq!(code(&refused), "usage.invalid_arguments", "{body}");
            assert!(
                refused.diagnostics[0].message.contains("isn't served"),
                "{:?}",
                refused.diagnostics
            );
        }
    }

    /// A long poll's wait over its longest is refused, never quietly cut
    /// short; one up to it, or one that isn't a number (for the handler to
    /// refuse), is admitted.
    #[test]
    fn a_long_poll_is_admitted_up_to_its_limit() {
        let op = find("msg.wait").expect("msg.wait");
        let admitted = |timeout: Value| {
            admit(
                op,
                Some(GRAPH),
                "alice",
                &json!({"mailbox": "alice", "timeout": timeout}),
            )
        };
        for within in [json!(30), json!("45"), json!(600), json!("soon")] {
            assert!(admitted(within.clone()).is_ok(), "{within}");
        }
        for over in [json!(601), json!("601"), json!(86_400)] {
            let refused = admitted(over).expect_err("over 600");
            assert_eq!(code(&refused), "usage.invalid_arguments");
            assert!(
                refused.diagnostics[0].message.contains("at most 600"),
                "{:?}",
                refused.diagnostics
            );
        }
    }

    #[test]
    fn what_http_refuses_is_a_cli_envelope() {
        let cases = [
            (
                "node.show",
                json!({"graph_id": "other", "id": "t"}),
                "api.graph_unknown",
            ),
            ("node.show", json!({"id": "t"}), "api.graph_unknown"),
            (
                "node.show",
                json!({"graph_id": GRAPH, "root": "/"}),
                "usage.invalid_arguments",
            ),
            (
                "lease.renew",
                json!({"local_turn": "x"}),
                "usage.invalid_arguments",
            ),
            (
                "entry.update",
                json!({"graph_id": GRAPH, "node": "t", "op": {"op": "decide"}}),
                "usage.invalid_arguments",
            ),
            ("msg.send", json!([1]), "usage.invalid_arguments"),
            ("goal.activate", json!({"goal": "g"}), "api.unsupported"),
            ("entry.decide", json!({"node": "t"}), "api.unsupported"),
            ("node.edit", json!({}), "api.unsupported"),
        ];
        let admitted =
            |name: &str, body: &Value| admit(find(name).expect("op"), Some(GRAPH), "alice", body);
        for (name, body, want) in cases {
            let refused = admitted(name, &body).expect_err(name);
            assert_eq!(code(&refused), want, "{name} {body}");
            let envelope = refused.data.as_ref().expect("envelope");
            let op = find(name).expect("op");
            assert_eq!(
                envelope["schema"],
                mdkg_api::envelope::schema_id(&op.cli.join(".")),
                "{name}"
            );
            assert_eq!(envelope["ok"], false);
            assert!(refused.failure.is_some());
        }
        // A lease whose id spells like one is still claimed by path.
        assert!(admitted("lease.claim", &json!({"target": "lease-notes.md"})).is_ok());
    }

    /// What HTTP never takes is refused in `admit`, which serve runs
    /// before every operation's handler: a ledger decision or residual,
    /// as one op or among several.
    #[test]
    fn admit_refuses_what_http_never_takes_on_every_path() {
        let op = find("entry.update").expect("op");
        assert!(op.handler.is_some(), "entry.update runs in process");
        for ops in [
            json!({"op": "decide"}),
            json!([{"op": "add"}, {"op": " residual "}]),
            // A person's ruling the coordinator records, on any op: the HTTP
            // restriction covers it too.
            json!({"op": "req", "req": "R1", "state": "waived", "for": "human:alice",
                "ruling": "later"}),
        ] {
            let body = json!({"graph_id": GRAPH, "node": "t", "op": ops});
            let refused = admit(op, Some(GRAPH), "orchestrator", &body).expect_err("refused");
            assert_eq!(code(&refused), "usage.invalid_arguments", "{body}");
            let said = &refused.diagnostics[0].message;
            assert!(said.contains("the CLI or MCP"), "{said}");
        }
        let add = json!({"graph_id": GRAPH, "node": "t", "op": {"op": "add"}});
        assert!(admit(op, Some(GRAPH), "alice", &add).is_ok());
        // A ruling's `for` or `ruling` given at the top of
        // any served op is refused too, `entry req` among them (served,
        // and taking `--for` like the CLI), so a turn's agent can't send
        // one through serve, which judges its own process's turn.
        let served: Vec<&OpSpec> = ops()
            .iter()
            .filter(|o| o.http.is_some() && o.class == Class::Any)
            .filter(|o| o.name.starts_with("entry."))
            .collect();
        let names: Vec<&str> = served.iter().map(|o| o.name).collect();
        assert!(names.contains(&"entry.req"), "{names:?}");
        assert!(names.len() >= 2, "{names:?}");
        for op in served {
            for (key, value) in [("for", "human:alice"), ("ruling", "later")] {
                let mut body = json!({"graph_id": GRAPH, "node": "t"});
                body[key] = json!(value);
                let refused = admit(op, Some(GRAPH), "orchestrator", &body)
                    .expect_err(&format!("{} with {key}", op.name));
                assert_eq!(
                    code(&refused),
                    "usage.invalid_arguments",
                    "{} {key}",
                    op.name
                );
            }
        }
        let req = find("entry.req").expect("entry.req");
        let both = json!({"graph_id": GRAPH, "node": "t", "entry": "R1", "state": "waived",
            "for": "human:alice", "ruling": "later"});
        let refused = admit(req, Some(GRAPH), "orchestrator", &both).expect_err("refused");
        assert!(
            refused.diagnostics[0].message.contains("the CLI or MCP"),
            "{:?}",
            refused.diagnostics
        );
        let plain = json!({"graph_id": GRAPH, "node": "t", "entry": "R1", "state": "met"});
        assert!(admit(req, Some(GRAPH), "alice", &plain).is_ok());
    }
}
