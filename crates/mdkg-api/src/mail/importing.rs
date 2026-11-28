//! `msg import` as an operation: one handler every interface runs through
//! its call (the CLI and a linked host), so recording a
//! read-only sender's output starts no mdkg process. A request takes the
//! CLI's arguments by their long names; `file` is the output's path, as
//! the CLI's positional names it (`-`: this process's stdin), read after
//! the import's other checks.
//!
//! The writer is the call's actor, an agent (the launcher, for a turn's
//! reviewer); the sender it records, `from`, is checked as a name and is
//! never a person. The message's id is the request's digest, so importing
//! the same output again is a no-op.

use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::ledger::{ExpiryPolicy, NodeLink, SendFlow};
use mdkg_coord_sqlite::mail::{self, Outgoing, To};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::forwarding::{given, named_list};
use super::reads::refuse_read_only;
use super::sending::{caller_file, destination, recipient_agents};
use super::{
    CommittedAgents, SendData, ack_grace_days, actor, check_body, check_message_id,
    check_recipients, check_sent_kind, human_hold_days, imported_parts, mail_error, message_record,
    not_an_import, own_mailboxes, read_input, refuse_graph_members, retention, usage,
};
use crate::Call;
use crate::actor::{check_actor, check_mailbox, has_person_prefix};
use crate::op::{failed, flag, one_or_many};

/// `msg import`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportRequest {
    /// Post to this channel's members.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "Option<String>")]
    pub channel: Option<String>,
    /// `channel`'s older name.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "Option<String>")]
    pub room: Option<String>,
    /// Send to these mailboxes. Given, it names at least one: a null or
    /// an empty list is refused.
    #[serde(default, deserialize_with = "named_list")]
    pub to: Vec<String>,
    /// The message kind.
    pub kind: String,
    /// The sender the output belongs to (for example `codex:<run>`).
    pub from: String,
    /// The ids of the messages this answers.
    #[serde(default, deserialize_with = "one_or_many")]
    pub reply_to: Vec<String>,
    /// Nodes the imported reply concerns: ids, qids or unique prefixes.
    #[serde(default, deserialize_with = "one_or_many")]
    pub node: Vec<String>,
    /// Stored node identities from a digest (not checkout-local handles):
    /// the CLI's hidden `--node-id`, the launcher's.
    #[serde(default, deserialize_with = "one_or_many")]
    pub node_id: Vec<String>,
    /// Start a conversation even when the reply has cross-references. Not
    /// with `context`.
    #[serde(default, deserialize_with = "flag")]
    pub standalone: bool,
    /// The conversation (default as for `msg send`). Given, it names
    /// one: a null is refused.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "Option<String>")]
    pub context: Option<String>,
    /// The output's file: JSON becomes a data part, anything else a text
    /// part. A relative path is in the caller's folder; `-` is stdin.
    pub file: String,
}

/// `msg import` on the call's graph, written by its actor: the message,
/// with the recipient checks' warnings and the node notes.
pub(crate) fn import(call: &Call, req: &ImportRequest) -> Report<SendData> {
    match imported(call, req) {
        Ok((data, diagnostics)) => Report {
            diagnostics,
            ..Report::ok(data)
        },
        Err(e) => failed(e),
    }
}

fn imported(call: &Call, req: &ImportRequest) -> Result<(SendData, Vec<Diagnostic>), GraphError> {
    // A read-only call writes nothing, whoever calls the handler: refused
    // before any store is opened.
    refuse_read_only(call)?;
    // The CLI's argument rules, for the interfaces that don't parse its
    // flags: one destination, and `standalone` only without `context`.
    let channel = match (&req.channel, &req.room) {
        (Some(_), Some(_)) => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "`channel` and `room` can't be given together",
            ));
        }
        (channel, room) => channel.as_deref().or(room.as_deref()),
    };
    match (channel.is_some(), req.to.is_empty()) {
        (true, false) => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "`channel` and `to` can't be given together",
            ));
        }
        (false, true) => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "give `channel` or `to`: an import needs somewhere to go",
            ));
        }
        _ => {}
    }
    if req.standalone && req.context.is_some() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "`standalone` and `context` can't be given together",
        ));
    }
    let lease = crate::leases::inputs::Inputs::of(call)?;
    let repo = lease.repo(call.root())?;
    let to = destination(&repo, channel, &req.to)?;
    // The recipients in this graph are checked; the relayed sender isn't.
    // Read with the config in one lookup, before anything else reads it.
    let agents = recipient_agents(&repo, &to)?;
    let mut diagnostics = Vec::new();
    let mut store = lease.store(&repo, &mut diagnostics)?;
    let config = repo.committed_config()?;
    store.set_ack_grace_days(ack_grace_days(&config)?);
    let writer = actor::agent(call)?;
    let (nodes, notes) = crate::entries::judge::send_nodes(&repo, &req.node)?;
    diagnostics.extend(notes);
    let file = caller_file(call, &req.file)?;
    let request = Import {
        kind: &req.kind,
        from: &req.from,
        context: req.context.as_deref(),
        reply_to: &req.reply_to,
        body: &file,
        node: &req.node,
        node_ids: &req.node_id,
        standalone: req.standalone,
    };
    let (data, warnings) = stored(
        &mut store,
        &request,
        to,
        agents.as_ref(),
        &writer,
        &config,
        nodes,
        &|| call.now_ms(),
    )?;
    diagnostics.extend(warnings);
    Ok((data, diagnostics))
}

/// What `msg import` imports: another harness's output, sent as `from`
/// through the writer. `node` is the node handles as typed, part of the
/// message id's digest; `node_ids` are stored identities.
#[derive(Debug)]
struct Import<'a> {
    pub kind: &'a str,
    pub from: &'a str,
    pub context: Option<&'a str>,
    pub reply_to: &'a [String],
    /// The output's file, as the caller named it (`-`: stdin).
    pub body: &'a std::path::Path,
    pub node: &'a [String],
    pub node_ids: &'a [String],
    pub standalone: bool,
}

/// Imports `request` as one message to `to` (`msg import`), written by
/// `writer` with `nodes` (its handles resolved by the caller). The id is
/// the request's digest, so importing the same output again is a no-op.
/// Returns the message with the recipient checks' warnings.
#[allow(clippy::too_many_arguments)]
fn stored(
    store: &mut Store,
    a: &Import<'_>,
    to: To,
    agents: Option<&CommittedAgents>,
    writer: &str,
    config: &Value,
    mut nodes: Vec<NodeLink>,
    clock: &dyn Fn() -> u64,
) -> Result<(SendData, Vec<Diagnostic>), GraphError> {
    // Import makes a message, so only kinds it can make (review of
    // 562a74e3), not every kind a filter names.
    check_sent_kind(a.kind, a.from, false)?;
    check_mailbox(a.from)?;
    if has_person_prefix(a.from) {
        return Err(
            usage(Code::MsgHumanActor, "`--from` can't name a human:* sender")
                .with_hint("a human's answer goes in a `decision` you send as yourself"),
        );
    }
    check_actor(a.from)?;
    check_sent_kind(a.kind, a.from, false)?;
    if a.kind == "decision" {
        return Err(usage(
            Code::UsageInvalidArguments,
            "decision mail cannot be imported; use the outside-turn delegate send path",
        ));
    }
    if let Some(c) = a.context {
        check_message_id(c)?;
        not_an_import(c)?;
    }
    for r in a.reply_to {
        check_message_id(r)?;
    }
    let text = read_input(a.body, "import")?;
    let parts = imported_parts(&text);
    check_body(&parts)?;
    refuse_graph_members(store, &to)?;
    let warnings = check_recipients(&to, writer, agents, store, config, clock())?;
    let mut out = Outgoing {
        message_id: String::new(),
        context_id: a.context.map(str::to_string),
        kind: a.kind.to_string(),
        sender: a.from.to_string(),
        // The writer's mailboxes and the roles the sender holds: neither
        // gets a copy (D1), and either makes the import a room member.
        sender_mailboxes: {
            let mut own = own_mailboxes(store, writer, clock())?;
            own.extend(
                own_mailboxes(store, a.from, clock())?
                    .into_iter()
                    .filter(|m| m.starts_with("role:")),
            );
            own
        },
        via: Some(writer.to_string()),
        to,
        reference_ids: a.reply_to.to_vec(),
        parts,
        retention: retention(config)?,
        human_hold_days: human_hold_days(config)?,
        now_ms: clock(),
    };
    // The id is the request's digest, so re-importing the same output for
    // the same request is a no-op, whoever writes it.
    for id in a.node_ids {
        let node = NodeLink::of(id).map_err(|_| {
            usage(
                Code::NodeNotFound,
                "a stored node identity must contain a UUID",
            )
        })?;
        if !nodes.iter().any(|existing| existing.uuid == node.uuid) {
            nodes.push(node);
        }
    }
    let request = mail::request_id(&out).map_err(mail_error)?;
    let digest = if nodes.is_empty() && !a.standalone {
        request
    } else if a.node_ids.is_empty() && !a.standalone {
        mdkg_format::hash::Digest::of_record(&json!({"request": request, "nodes": a.node}))
            .map_err(|e| usage(Code::UsageInvalidArguments, e.to_string()))?
            .to_string()
    } else {
        mdkg_format::hash::Digest::of_record(&json!({"request": request, "nodes": nodes.iter().map(|n| &n.id).collect::<Vec<_>>(), "standalone": a.standalone}))
            .map_err(|e| usage(Code::UsageInvalidArguments, e.to_string()))?
            .to_string()
    };
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    out.message_id = format!("import:{}", &hex[..32]);
    if a.standalone {
        out.context_id = Some(out.message_id.clone());
    }
    let (message, duplicate) = if nodes.is_empty() {
        store.send(&out).map_err(mail_error)?
    } else {
        let flow = SendFlow {
            nodes,
            ..SendFlow::default()
        };
        let (message, duplicate, _) = store
            .send_flow(&out, &flow, &ExpiryPolicy::default(), &mut |_, _| Ok(()))
            .map_err(mail_error)?;
        (message, duplicate)
    };
    Ok((
        SendData {
            message: message_record(&message),
            duplicate,
            round: None,
            superseded: Vec::new(),
        },
        warnings,
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A request takes the CLI's arguments, the launcher's hidden ones
    /// included, and refuses what it doesn't take.
    #[test]
    fn a_request_takes_the_cli_s_arguments() {
        let r: ImportRequest = serde_json::from_value(json!({
            "to": "a,b", "kind": "findings", "from": "codex:run-7", "reply_to": "m-1",
            "node_id": ["n-1"], "standalone": true, "file": "review.json",
        }))
        .unwrap();
        assert_eq!(r.to, ["a", "b"]);
        assert_eq!(r.reply_to, ["m-1"]);
        assert_eq!(r.node_id, ["n-1"]);
        assert!(r.standalone);
        assert_eq!(r.file, "review.json");
        for body in [
            json!({"to": "a", "kind": "note", "from": "x"}),
            json!({"to": "a", "kind": "note", "file": "f"}),
            json!({"to": "a", "from": "x", "file": "f"}),
            json!({"to": "a", "kind": "note", "from": "x", "file": "f", "node_ids": ["n"]}),
            json!({"to": null, "channel": "dev", "kind": "note", "from": "x", "file": "f"}),
            json!({"to": [], "channel": "dev", "kind": "note", "from": "x", "file": "f"}),
            json!({"to": "a", "kind": "note", "from": "x", "file": "f", "context": null}),
        ] {
            assert!(
                serde_json::from_value::<ImportRequest>(body.clone()).is_err(),
                "{body}"
            );
        }
    }
}
