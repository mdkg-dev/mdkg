//! `msg forward` as an operation: one handler every interface runs through
//! its call (the CLI, serve and a linked host), so a forward
//! starts no mdkg process. A request takes the CLI's arguments by their
//! long names, with the message ids as `ids`.
//!
//! A forward sends, so only an agent forwards (a human acks and reads):
//! the messages it names, delivered to its own mailboxes or a role's it
//! holds, unacked and with their bodies, go out as one new message, and
//! then their deliveries are acked, in one step. MCP scopes the source
//! deliveries to the caller's own mailbox. Forwarding from the orchestrator
//! mailbox by role runs only outside an agent's turn, as the role's reads do.

use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::mail::{MailError, Message, Outgoing, To};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::reads::refuse_read_only;
use super::sending::{destination, recipient_agents};
use super::{
    AckRecord, CommittedAgents, ForwardData, ack_grace_days, actor, check_body, check_kind,
    check_message_id, check_outcome, check_recipients, check_sent_kind, human_hold_days,
    mail_error, message_handle, message_record, mint_id, number_handle, own_mailboxes,
    read_mailboxes, refuse_graph_members, retention, role, usage,
};
use crate::Call;
use crate::actor::check_mailbox;
use crate::op::{failed, list, one_or_many};
use mdkg_format::time::rfc3339;

/// `msg forward`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("oneOf" = [
    {"required": ["channel"]},
    {"required": ["room"]},
    {"required": ["to"]},
]))]
pub struct ForwardRequest {
    /// Message ids, or the `#N` (or `N`) a listing shows, in the order to
    /// forward them: at least one.
    #[serde(deserialize_with = "some_ids")]
    #[schemars(schema_with = "some_ids_schema")]
    pub ids: Vec<String>,
    /// Post the forward to this channel's members.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// `channel`'s older name.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    /// Send the forward to these mailboxes. Given, it names at least one:
    /// a null or an empty list is refused, never read as no `to`.
    #[serde(default, deserialize_with = "named_list")]
    #[schemars(
        schema_with = "named_list_schema",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub to: Vec<String>,
    /// The new message's kind (default: the forwarded messages' kind, when
    /// they all have one). Never `decision`. Given, it names one: a null
    /// is refused.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Text parts to put before the forwarded messages, in order.
    #[serde(default, deserialize_with = "one_or_many")]
    #[schemars(schema_with = "text_schema")]
    pub text: Vec<String>,
    /// Forward and ack deliveries from a selected mailbox. Over MCP only
    /// the caller's mailbox is available, including when this field is
    /// omitted. A supplied value must be a mailbox name.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub mailbox: Option<String>,
    /// The outcome recorded with the acks (default: `forwarded as <id>`).
    /// A blank one records the default, as the CLI's `--outcome ''` does;
    /// a null is refused.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// The forms accepted by [`some_ids`].
fn some_ids_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"anyOf": [
        {"type": "string"},
        {"type": "array", "items": {"type": "string"}, "minItems": 1}
    ]})
}

/// The forms accepted by [`named_list`]. At least one character must
/// remain after comma splitting to name a recipient.
pub(super) fn named_list_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"anyOf": [
        {"type": "string", "pattern": "[^,]"},
        {"type": "array", "items": {"type": "string"}, "minItems": 1,
         "contains": {"type": "string", "pattern": "[^,]"}}
    ]})
}

/// Text parts use [`one_or_many`], which also accepts null for no parts.
fn text_schema(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"anyOf": [
        {"type": "string"},
        {"type": "array", "items": {"type": "string"}},
        {"type": "null"}
    ]})
}

/// The ids as a request gives them ([`one_or_many`]'s forms), refused
/// when there's none: a forward names what it forwards.
fn some_ids<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    use serde::de::Error as _;
    let ids = one_or_many(d)?;
    if ids.is_empty() {
        return Err(D::Error::custom(
            "`ids` names no message: give the ids to forward",
        ));
    }
    Ok(ids)
}

/// A text field given: a string, never a null read as the field left
/// out, whose default may act on the caller (all its mailboxes, the
/// default kind or outcome).
pub(super) fn given<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    use serde::de::Error as _;
    match Value::deserialize(d)? {
        Value::String(s) => Ok(Some(s)),
        _ => Err(D::Error::custom(
            "expected a string: give it, or leave the field out for its default",
        )),
    }
}

/// Mailboxes given ([`list`]'s forms): at least one, never a null or an
/// empty list read as none given, which would send the mail elsewhere.
pub(super) fn named_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    use serde::de::Error as _;
    let given = Value::deserialize(d)?;
    if given.is_null() {
        return Err(D::Error::custom(
            "`to` names nobody: give the mailboxes, or leave it out",
        ));
    }
    let names = list(given).map_err(D::Error::custom)?;
    // `""` splits into one empty name: nobody either.
    if names.iter().all(String::is_empty) {
        return Err(D::Error::custom(
            "`to` names nobody: give the mailboxes, or leave it out",
        ));
    }
    Ok(names)
}

/// `msg forward` on the call's graph, as its actor: the new message, the
/// forwarded deliveries now acked and the bodies the acks purged, with
/// the recipient checks' warnings.
pub(crate) fn forward(call: &Call, req: &ForwardRequest) -> Report<ForwardData> {
    match forwarded(call, req) {
        Ok((data, diagnostics)) => Report {
            diagnostics,
            ..Report::ok(data)
        },
        Err(e) => failed(e),
    }
}

fn forwarded(
    call: &Call,
    req: &ForwardRequest,
) -> Result<(ForwardData, Vec<Diagnostic>), GraphError> {
    // A read-only call writes nothing, whoever calls the handler: refused
    // before any store is opened.
    refuse_read_only(call)?;
    // A blank outcome says nothing: the default is recorded.
    let outcome = req.outcome.as_deref().filter(|o| !o.trim().is_empty());
    if let Some(outcome) = outcome {
        check_outcome(outcome)?;
    }
    for id in &req.ids {
        if number_handle(id).is_none() {
            check_message_id(id)?;
        }
    }
    if let Some(k) = &req.kind {
        check_kind(k)?;
    }
    let mailbox = actor::selected_mailbox(call, req.mailbox.as_deref())?;
    if let Some(m) = mailbox {
        check_mailbox(m)?;
    }
    // The CLI's argument rules, for the interfaces that don't parse its
    // flags: one destination.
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
                "give `channel` or `to`: a forward needs somewhere to go",
            ));
        }
        _ => {}
    }
    let lease = crate::leases::inputs::Inputs::of(call)?;
    let repo = lease.repo(call.root())?;
    let to = destination(&repo, channel, &req.to)?;
    // Read with the config in one lookup, before anything else reads it.
    let agents = recipient_agents(&repo, &to)?;
    let mut diagnostics = Vec::new();
    let mut store = lease.store(&repo, &mut diagnostics)?;
    let config = repo.committed_config()?;
    // An ack can purge a body: acked bodies stay for the committed grace.
    store.set_ack_grace_days(ack_grace_days(&config)?);
    // A forward sends, so a human can't (they ack and read only).
    let actor = actor::agent(call)?;
    // A forward from mailbox `orchestrator` by role reads and acks it, so
    // it is the role read's: outside an agent's turn, and the store checks
    // the lease again under its write lock.
    if role::reads_role_mailbox(&actor, mailbox) {
        actor::role_grant(
            call,
            &actor,
            "forwarding from the orchestrator mailbox by role",
        )?;
    }
    let (data, warnings) = sent_on(
        &mut store,
        &actor,
        mailbox,
        to,
        agents.as_ref(),
        &config,
        &req.ids,
        &req.text,
        req.kind.as_deref(),
        outcome,
        &|| call.now_ms(),
    )?;
    diagnostics.extend(warnings);
    Ok((data, diagnostics))
}

/// The text part that heads a forwarded message's own parts. Every value
/// in it is the store's, and a sender or id is a checked name.
fn forwarded_header(m: &Message) -> Value {
    let via = m
        .via
        .as_ref()
        .map_or_else(String::new, |v| format!(" via {v}"));
    let room = m
        .room
        .as_ref()
        .map_or_else(String::new, |r| format!(" in channel {r}"));
    json!({
        "kind": "text",
        "text": format!(
            "--- forwarded: #{} {} from {}{via}{room}, sent {} (message {}) ---",
            m.seq,
            m.kind,
            m.sender,
            rfc3339(m.sent_ms),
            m.message_id
        ),
    })
}

/// Forwards mail delivered to `actor`: the messages `handles` names,
/// unacked and with their bodies, as one new message to `to` after the
/// `text` parts, then acks them with `outcome`. Returns the new message
/// and the acks, with the recipient checks' warnings.
#[allow(clippy::too_many_arguments)]
fn sent_on(
    store: &mut Store,
    actor: &str,
    mailbox: Option<&str>,
    to: To,
    agents: Option<&CommittedAgents>,
    config: &Value,
    handles: &[String],
    text: &[String],
    kind: Option<&str>,
    outcome: Option<&str>,
    clock: &dyn Fn() -> u64,
) -> Result<(ForwardData, Vec<Diagnostic>), GraphError> {
    let now = clock();
    let mailboxes = read_mailboxes(store, actor, mailbox, now)?;
    let not_forwardable = || {
        GraphError::conflict(
            Code::MsgNotHolder,
            "only mail delivered to you, unacked, with its body, can be forwarded",
        )
        .with_hint("read your inbox for what you can forward; nothing was sent or acked")
    };
    let mut ids: Vec<String> = Vec::new();
    for typed in handles {
        let id = message_handle(store, typed, false)?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let mut parts: Vec<Value> = text
        .iter()
        .map(|t| json!({"kind": "text", "text": t}))
        .collect();
    let mut sources = Vec::new();
    let mut kinds: Vec<String> = Vec::new();
    for id in &ids {
        let m = store.message(id, now).map_err(mail_error)?;
        // Read only what's yours: another's mail is refused unread.
        let yours = m
            .deliveries
            .iter()
            .any(|d| mailboxes.contains(&d.mailbox) && d.state != "acked");
        let Some(body) = m.parts.as_ref().filter(|_| yours) else {
            return Err(not_forwardable());
        };
        parts.push(forwarded_header(&m));
        parts.extend(body.as_array().into_iter().flatten().cloned());
        if !kinds.contains(&m.kind) {
            kinds.push(m.kind.clone());
        }
        sources.push((m.message_id.clone(), m.digest.clone()));
    }
    let kind = match (kind, kinds.as_slice()) {
        (Some(k), _) => k.to_owned(),
        (None, [one]) => one.clone(),
        (None, _) => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "the forwarded messages have different kinds",
            )
            .with_hint("name the new message's kind with --kind"));
        }
    };
    if kind == "decision" {
        return Err(usage(
            Code::UsageInvalidArguments,
            "a forward is never a decision: decisions come only from the human's channel",
        ));
    }
    // A forwarded receipt or fault would be a forged one: name another kind.
    check_sent_kind(&kind, actor, false)?;
    let parts = Value::Array(parts);
    check_body(&parts)?;
    let message_id = mint_id(now);
    let default_outcome = format!("forwarded as {message_id}");
    refuse_graph_members(store, &to)?;
    let warnings = check_recipients(&to, actor, agents, store, config, now)?;
    let out = Outgoing {
        message_id,
        context_id: None,
        kind,
        sender_mailboxes: own_mailboxes(store, actor, now)?,
        sender: actor.to_owned(),
        via: None,
        to,
        reference_ids: Vec::new(),
        parts,
        retention: retention(config)?,
        human_hold_days: human_hold_days(config)?,
        now_ms: now,
    };
    let (message, acked) = store
        .forward(
            &out,
            &sources,
            &mailboxes,
            actor,
            Some(outcome.unwrap_or(&default_outcome)),
            now,
        )
        .map_err(|e| match e {
            MailError::NotHolder(_) => not_forwardable(),
            other => mail_error(other),
        })?;
    Ok((
        ForwardData {
            message: message_record(&message),
            acked: acked
                .acked
                .into_iter()
                .map(|(message_id, mailbox)| AckRecord {
                    message_id,
                    mailbox,
                })
                .collect(),
            purged: acked.purged,
        },
        warnings,
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A request takes the CLI's arguments and serve's forms, and refuses
    /// a forward of nothing and a `mailbox` that names none.
    #[test]
    fn a_request_takes_every_interface_s_forms() {
        for body in [
            json!({"ids": ["m-1", "#2"], "to": ["a", "b"], "text": ["x, y"]}),
            json!({"ids": ["m-1", "#2"], "to": "a,b", "text": "x, y"}),
        ] {
            let r: ForwardRequest = serde_json::from_value(body).unwrap();
            assert_eq!(r.ids, ["m-1", "#2"]);
            assert_eq!(r.to, ["a", "b"]);
            assert_eq!(r.text, ["x, y"]);
            assert_eq!(r.mailbox, None);
        }
        let one: ForwardRequest = serde_json::from_value(
            json!({"ids": "m-1", "channel": "dev", "mailbox": "orchestrator"}),
        )
        .unwrap();
        assert_eq!(
            (one.ids, one.channel.as_deref(), one.mailbox.as_deref()),
            (vec!["m-1".to_string()], Some("dev"), Some("orchestrator"))
        );
        // Nothing to forward, or a field given as a null or naming nobody,
        // is refused at decoding, before any store is opened (review 1 F1).
        for body in [
            json!({"to": "a"}),
            json!({"ids": [], "to": "a"}),
            json!({"ids": null, "to": "a"}),
            json!({"ids": "m-1", "to": "a", "mailbox": null}),
            json!({"ids": "m-1", "to": "a", "mailbox": 3}),
            json!({"ids": "m-1", "channel": "dev", "to": null}),
            json!({"ids": "m-1", "channel": "dev", "to": []}),
            json!({"ids": "m-1", "channel": "dev", "to": ""}),
            json!({"ids": "m-1", "to": "a", "kind": null}),
            json!({"ids": "m-1", "to": "a", "outcome": null}),
            json!({"ids": "m-1", "to": "a", "channel": null}),
            json!({"ids": "m-1", "to": "a", "room": null}),
            json!({"ids": "m-1", "to": "a", "colour": 1}),
        ] {
            assert!(
                serde_json::from_value::<ForwardRequest>(body.clone()).is_err(),
                "{body}"
            );
        }
    }
}
