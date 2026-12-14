//! The one operation table this binary dispatches over: the kernel's
//! operations (`mdkg_api::OPS`) then the launcher's (`mdkg_run::ops::OPS`),
//! merged once. The CLI, MCP and serve all read [`ops`], so an operation is
//! a command, a tool and a route by the same row whichever crate holds it,
//! and the registry's rules ([`mdkg_ops::registry::check`]), the long
//! polls' and waits' names and the route overlap check hold over the union.

use std::sync::LazyLock;

use mdkg_api::OpSpec;

/// The merged table, built on first use; every reader gets this instance.
static OPS: LazyLock<Vec<OpSpec>> = LazyLock::new(|| {
    mdkg_api::OPS
        .iter()
        .chain(mdkg_run::ops::OPS)
        .copied()
        .collect()
});

/// Every operation this binary serves, kernel rows first, in table order.
pub(crate) fn ops() -> &'static [OpSpec] {
    &OPS
}

/// The operation named `name`, in [`ops`]: an interface that runs one
/// operation by name looks it up here, so it runs whichever crate holds
/// the row, and nothing when no row has the name.
pub(crate) fn find(name: &str) -> Option<&'static OpSpec> {
    ops().iter().find(|op| op.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_ops::registry::{LONG_POLLS, WAITS, check};
    use mdkg_ops::{Class, Method};
    use mdkg_serve::router::{Routed, Router};

    #[test]
    fn the_merged_table_keeps_the_registry_s_rules() {
        assert_eq!(check(ops()), Vec::<String>::new());
        for name in LONG_POLLS
            .iter()
            .map(|(n, _)| n)
            .chain(WAITS.iter().map(|(n, _)| n))
        {
            assert!(
                ops().iter().any(|op| op.name == *name),
                "{name} isn't an operation"
            );
        }
        assert_eq!(
            mdkg_serve::router::overlaps(ops()),
            Vec::<(&str, &str)>::new()
        );
    }

    /// Check `destructiveHint` and result framing for every MCP tool,
    /// including the launcher's. Review changes to the lists of writes that
    /// only add records or advance the caller's own bookkeeping, tools that
    /// return no one else's text, and mail tools that identify their writers.
    #[test]
    fn every_tool_s_hint_and_framing_is_reviewed() {
        const ADDITIVE: &[&str] = &[
            "channel_create",
            "channel_join",
            "entry_add",
            "entry_ask",
            "entry_attest",
            "lease_claim",
            "lease_renew",
            "node_new",
            "queue_enqueue",
            "review_finding",
            "room_post",
            "session_open",
            "session_touch",
            "store_snapshot",
        ];
        // Results that are mdkg's own words or the caller's own input.
        const UNFRAMED: &[&str] = &[
            "agents_use_key",
            "graph_init",
            "mail_answered",
            "main_contains",
            "scratch_path",
            "store_snapshot",
            "store_verify",
        ];
        // Mail names its writers; a mail tool with no fallback notice is
        // unlabelled only when no one else wrote what it returns.
        const MAIL: &[&str] = &[
            "channel_post",
            "channel_read",
            "inbox",
            "inbox_wait",
            "mail_sent",
            "msg_digest",
            "msg_forward",
            "msg_pending",
            "room_post",
            "room_read",
        ];
        let tools: Vec<_> = ops().iter().flat_map(|op| op.mcp).collect();
        let names = |keep: &dyn Fn(&mdkg_ops::registry::Contract) -> bool| {
            let mut names: Vec<&str> = tools
                .iter()
                .filter(|t| keep(&t.contract))
                .map(|t| t.name)
                .collect();
            names.sort_unstable();
            names
        };
        assert_eq!(names(&|c| !c.read_only && !c.destructive), ADDITIVE);
        assert_eq!(names(&|c| c.notice.is_none() && !c.mail), UNFRAMED);
        assert_eq!(names(&|c| c.mail), MAIL);
        let mut unique: Vec<&str> = tools.iter().map(|t| t.name).collect();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), tools.len(), "a tool name is listed twice");
    }

    /// Check the merged tool table. Every tool, the launcher's
    /// (`agents_events`, `agents_use_key`) among them, is listed with its
    /// contract's hints, input schema and required set, and frames its
    /// results as its contract says ([`mdkg_api::mcp::wire_parity`]).
    #[test]
    fn every_merged_tool_is_listed_and_framed_as_its_contract_says() {
        let launcher: Vec<&str> = mdkg_run::ops::OPS
            .iter()
            .flat_map(|op| op.mcp)
            .map(|t| t.name)
            .collect();
        for name in ["agents_events", "agents_use_key"] {
            assert!(launcher.contains(&name), "{name}");
        }
        assert_eq!(mdkg_api::mcp::wire_parity(ops()), Vec::<String>::new());
    }

    #[test]
    fn the_table_is_built_once_kernel_rows_first() {
        assert!(std::ptr::eq(ops(), ops()));
        let (kernel, run) = ops().split_at(mdkg_api::OPS.len());
        assert_eq!(kernel, mdkg_api::OPS);
        assert_eq!(run, mdkg_run::ops::OPS);
        for op in ops() {
            assert_eq!(find(op.name), Some(op));
        }
    }

    /// Serve's half of R2, over the merged table: every served row's
    /// route, each capture filled, reaches that row and no other.
    #[test]
    fn every_served_route_reaches_its_own_operation() {
        let router = Router::new(ops());
        for op in ops() {
            let Some(route) = op.http else { continue };
            let path = route
                .path
                .split('{')
                .enumerate()
                .map(|(i, part)| match (i, part.split_once('}')) {
                    (0, _) | (_, None) => part.to_owned(),
                    (_, Some((_, rest))) => format!("x{i}{rest}"),
                })
                .collect::<String>();
            let method = match route.method {
                Method::Get => "GET",
                Method::Post => "POST",
            };
            let head = mdkg_wire::codec::RequestHead {
                method: method.into(),
                path: path.clone(),
                query: None,
                headers: vec![],
            };
            match router.route(&head) {
                Ok(Routed::Op { op: found, .. }) => assert_eq!(found.name, op.name),
                other => panic!("{}: {method} {path} routes to {other:?}", op.name),
            }
        }
    }

    /// The operations whose family hasn't moved into the library yet:
    /// each still runs as its CLI command, with no handler. They're read
    /// from the one list `mdkg guard`'s `not-moved` check reads
    /// ([`mdkg_api::guard::NOT_MOVED`]), through its parser: one name a
    /// line, `#` comments and blank lines left out. The guard holds each
    /// row's owner and expiry, refuses a name listed twice and, with
    /// `--base`, a list that grows; this test holds the names to the
    /// table. The list is empty once the last family moves.
    fn not_moved() -> Vec<String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(mdkg_api::guard::NOT_MOVED);
        let text =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        mdkg_api::guard::ratchet::listed(&text)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// What's wrong with `ops` against the list of operations not moved
    /// yet: an operation with no handler that isn't listed, a listed one
    /// that has its handler (or isn't an operation). A stream's handler is
    /// the one that opens its subscription.
    /// The list only shrinks: a family that moves takes its names out in
    /// the same commit.
    fn unmoved(ops: &[OpSpec], listed: &[&str]) -> Vec<String> {
        let mut wrong = Vec::new();
        for op in ops {
            let moved = op.handler.is_some() || op.stream.is_some();
            match (moved, listed.contains(&op.name)) {
                (false, false) => wrong.push(format!(
                    "{} has no handler and isn't in not_moved.txt: give it its handler",
                    op.name
                )),
                (true, true) => wrong.push(format!(
                    "{} has its handler: take it out of not_moved.txt",
                    op.name
                )),
                _ => {}
            }
        }
        for name in listed {
            if !ops.iter().any(|op| op.name == *name) {
                wrong.push(format!(
                    "not_moved.txt lists {name}, which isn't an operation"
                ));
            }
        }
        wrong
    }

    /// Each interface name that resolves to more than one operation: a
    /// CLI command (its words), an MCP tool and an HTTP route each name
    /// exactly one, so each can only reach that one's handler. A row that
    /// requires a flag value (`agents events --follow`) shares its
    /// command's words, which the flag tells apart.
    fn shared_names(ops: &[OpSpec]) -> Vec<String> {
        let mut wrong = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            for other in &ops[..i] {
                if op.cli == other.cli && op.when == other.when {
                    wrong.push(format!(
                        "`{}` is the CLI command of {} and {}",
                        op.cli.join(" "),
                        other.name,
                        op.name
                    ));
                }
                for tool in op
                    .mcp
                    .iter()
                    .filter(|t| other.mcp.iter().any(|o| o.name == t.name))
                {
                    wrong.push(format!(
                        "MCP tool {} is both {} and {}",
                        tool.name, other.name, op.name
                    ));
                }
                if op.http.is_some() && op.http == other.http {
                    wrong.push(format!(
                        "{} and {} have one HTTP route",
                        other.name, op.name
                    ));
                }
            }
        }
        wrong
    }

    /// R2's completeness: every operation has its handler or is on the
    /// shrinking list of those not moved yet, and every CLI command, MCP
    /// tool and HTTP route names one operation. The dispatchers' own
    /// tests check that each resolves its names to that operation
    /// (`dispatch::tests` for the CLI, the router's for `serve`).
    #[test]
    fn every_operation_has_its_handler_or_is_not_moved_yet() {
        let listed = not_moved();
        let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
        let mut wrong = unmoved(ops(), &listed);
        wrong.extend(shared_names(ops()));
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Planted violations fail the completeness check.
    #[test]
    fn the_completeness_check_fails_on_planted_violations() {
        use mdkg_ops::registry::Handler;
        fn handler(
            _: &mdkg_ops::Ctx,
            _: &dyn mdkg_ops::GraphRef,
            _: &mdkg_ops::wire::Request,
        ) -> mdkg_ops::wire::Report {
            unreachable!("never called")
        }
        // Two rows as they were before their family moved: no handler.
        let unmoved_row = |name| OpSpec {
            handler: None,
            ..*find(name).expect(name)
        };
        let show = unmoved_row("node.show");
        let list = unmoved_row("node.list");
        let moved = OpSpec {
            handler: Some(Handler(handler)),
            ..show
        };
        // Unlisted with no handler; listed with one; not an
        // operation.
        assert_eq!(unmoved(&[show], &[]).len(), 1);
        assert_eq!(unmoved(&[moved], &["node.show"]).len(), 1);
        assert_eq!(unmoved(&[show], &["node.show", "no.such"]).len(), 1);
        assert!(unmoved(&[moved, list], &["node.list"]).is_empty());
        // Two operations on one CLI command, MCP tool or route.
        let twin = OpSpec {
            name: "node.twin",
            ..list
        };
        assert_eq!(shared_names(&[list, twin]).len(), 3, "words, tool, route");
        assert!(shared_names(&[show, list]).is_empty());
        // A row a flag value picks shares its command's words; two rows
        // the same flag value picks don't.
        let flagged = OpSpec {
            name: "node.flagged",
            mcp: &[],
            http: None,
            ..list
        }
        .when("all", "true");
        assert!(shared_names(&[list, flagged]).is_empty());
        let again = OpSpec {
            name: "node.again",
            ..flagged
        };
        assert_eq!(shared_names(&[flagged, again]).len(), 1, "words");
    }

    #[test]
    fn every_output_schema_has_its_file() {
        let schemas = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas");
        let mut missing = Vec::new();
        for op in ops() {
            let id = op.output_schema;
            assert!(
                id.starts_with("mdkg.") && id.ends_with(".v1"),
                "{}: {id}",
                op.name
            );
            if !schemas.join(format!("{id}.json")).is_file() {
                missing.push(id);
            }
        }
        assert_eq!(missing, Vec::<&str>::new(), "schemas/ lacks these");
    }

    #[test]
    fn served_operations_keep_the_0_7_1_rules() {
        for op in ops() {
            // An entry's CLI words name its schema, as the CLI's do.
            assert_eq!(
                op.output_schema,
                format!("mdkg.{}.v1", op.cli.join(".")),
                "{}",
                op.name
            );
            if op.http.is_some() {
                // Operator, decision, person-only, launcher and host
                // operations aren't served over HTTP.
                assert_eq!(op.class, Class::Any, "{} is served", op.name);
            }
        }
        // Every served operation's placeholders name its arguments; the
        // graph is the served one.
        let show = find("node.show").and_then(|op| op.http).expect("routed");
        assert_eq!(show.names().collect::<Vec<_>>(), ["graph_id", "id"]);
        let validate = find("graph.validate")
            .and_then(|op| op.http)
            .expect("routed");
        assert_eq!(validate.names().collect::<Vec<_>>(), ["graph_id"]);
        assert_eq!(
            find("lease.claim")
                .and_then(|op| op.http)
                .map(|r| r.names().count()),
            Some(0)
        );
    }
}
