//! `msg ack` as an operation: one handler every interface runs through
//! its call (the CLI, MCP, serve and a linked host), so an
//! ack starts no mdkg process. A request takes the CLI's arguments by
//! their long names, with the message ids as `ids`.
//!
//! Who acks what is the mail actor rules' ([`super::actor`]): an agent
//! acks its own mailboxes and a role's it holds (the orchestrator mailbox
//! by role only outside an agent's turn); a human acks only their own
//! deliveries, recording the checkout's folder as `ackedVia`; mail
//! waiting for another graph is acked only by a person outside a turn.
//!
//! Over MCP, a call is an agent's own (the MCP rules, 2026-10-21): it acks
//! only its actor's own mailbox, never a role it holds, and a refusal for
//! mail it doesn't hold says so.

use mdkg_coord_sqlite::Store;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::{Report, Transport};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::reads::{committed_config, opened, refuse_read_only};
use super::{
    AckData, ack_grace_days, actor, check_kind, check_message_id, check_outcome,
    check_read_mailbox, foreign_address, number_handle, own_human_mailbox, read_mailboxes, role,
    usage,
};
use crate::Call;
use crate::actor::has_person_prefix;
use crate::op::{failed, list, one_or_many};

/// `msg ack`'s request: the CLI's arguments, by their long names. Give
/// `ids` or `through`, not both.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AckRequest {
    /// Message ids, or the `#N` (or `N`) a listing shows.
    #[serde(default, deserialize_with = "one_or_many")]
    pub ids: Vec<String>,
    /// Ack all the actor's unacked mail numbered this or lower instead: a
    /// listing's number (`N` or `#N`) or the cursor it returned.
    #[serde(default, deserialize_with = "number_text")]
    #[schemars(with = "Option<String>")]
    pub through: Option<String>,
    /// With `through`: only these kinds. Findings and faults are acked
    /// only when named.
    #[serde(default, deserialize_with = "list")]
    pub kind: Vec<String>,
    /// Ack only this mailbox's deliveries (the actor's own, or a role it
    /// holds). Over MCP it is always the actor's own.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// A short outcome recorded with the ack (at most 500 bytes); a blank
    /// one records none.
    #[serde(default)]
    pub outcome: Option<String>,
    /// The attempt token a named watch's wait delivered the message under
    /// (its `attempt`). With one id only: refused (`msg.watch_fenced`), with
    /// nothing written, unless that attempt delivered the message.
    #[serde(default)]
    pub attempt: Option<String>,
    /// `handled` (the default) acks; `failed` reports that handling the
    /// message failed in that `attempt` instead, counted once per mailbox,
    /// message and attempt. At `coordination.messages.park_after_failures`
    /// failures (3 by default) the delivery is parked outside every later
    /// wait, and one notice goes to the mailbox.
    #[serde(default)]
    pub disposition: Option<String>,
}

/// What `through` says when it isn't a number's text or a number.
const NUMBER: &str = "expected a message number (`N` or `#N`)";

/// A message number as text: the CLI's and a query's text, or a JSON
/// body's (or an MCP tool's) whole number.
fn number_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    use serde::de::Error as _;
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        // A whole number, given as a JSON integer or a whole-valued
        // double (`1.0`), as MCP's tool arguments took it.
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.fract() == 0.0 && (0.0..=u64::MAX as f64).contains(f))
                    .map(|f| f as u64)
            })
            .map(|n| Some(n.to_string()))
            .ok_or_else(|| D::Error::custom(NUMBER)),
        Some(_) => Err(D::Error::custom(NUMBER)),
    }
}

/// `msg ack` on the call's graph, as its actor: what was acked, the
/// bodies the acks purged, and what `through` skipped.
pub(crate) fn ack(call: &Call, req: &AckRequest) -> Report<AckData> {
    match acked(call, req) {
        Ok((data, diagnostics)) => Report {
            diagnostics,
            ..Report::ok(data)
        },
        // An MCP call reaches only the actor's own mailbox, so the hint
        // offers nothing else.
        Err(e) if over_mcp(call) && e.code() == Code::MsgNotHolder => {
            failed(e.with_hint("ack only mail delivered to your own mailbox"))
        }
        Err(e) => failed(e),
    }
}

/// Whether the call came through MCP, whose calls are an agent's own.
fn over_mcp(call: &Call) -> bool {
    call.transport() == Transport::Mcp
}

fn acked(call: &Call, req: &AckRequest) -> Result<(AckData, Vec<Diagnostic>), GraphError> {
    // The CLI's argument rules, for the interfaces that don't parse its
    // flags: ids or through, and kind only with through.
    match (req.ids.is_empty(), req.through.is_some()) {
        (true, false) => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "give `ids` or `through`: an ack names what it acks",
            ));
        }
        (false, true) => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "`ids` and `through` can't be given together",
            ));
        }
        _ => {}
    }
    if !req.kind.is_empty() && req.through.is_none() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "`kind` goes only with `through`",
        ));
    }
    let failed = match req.disposition.as_deref() {
        None | Some("handled") => false,
        Some("failed") => true,
        Some(_) => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "`disposition` is `handled` or `failed`",
            ));
        }
    };
    let attempt = match req.attempt.as_deref() {
        None if failed => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "a failure names the attempt it failed: give `attempt`",
            )
            .with_hint("pass the `attempt` the named watch's wait returned"));
        }
        None => None,
        Some(token) => {
            if req.ids.len() != 1 {
                return Err(usage(
                    Code::UsageInvalidArguments,
                    "`attempt` goes with exactly one id",
                ));
            }
            // One canonical spelling per attempt (its arm id in lowercase), counted once.
            let canonical = mdkg_coord_sqlite::watch_cursor::parse_attempt(token)
                .filter(|(name, _)| super::check_watch_name(name).is_ok())
                .map(|(name, arm)| mdkg_coord_sqlite::watch_cursor::attempt_token(name, &arm))
                .ok_or_else(|| {
                    usage(Code::UsageInvalidArguments, "that isn't an attempt token")
                        .with_hint("pass the `attempt` a named watch's wait returned, unchanged")
                })?;
            Some(canonical)
        }
    };
    // An empty outcome says nothing: recorded as none.
    let outcome = req.outcome.as_deref().filter(|o| !o.trim().is_empty());
    if let Some(outcome) = outcome {
        check_outcome(outcome)?;
    }
    // Validate before opening the store, and never echo the input. A
    // number (`#N` or `N`, as listings show) is read once the store is
    // open.
    for id in &req.ids {
        if number_handle(id).is_none() {
            check_message_id(id)?;
        }
    }
    let through = match req.through.as_deref() {
        Some(t) => Some(number_handle(t).map(|(n, _)| n).ok_or_else(|| {
            usage(
                Code::UsageInvalidArguments,
                "--through takes a message number (`N` or `#N`)",
            )
            .with_hint("use a listing's #N or the cursor it returned")
        })?),
        None => None,
    };
    for k in &req.kind {
        check_kind(k)?;
    }
    // The store only now, its request checked: the registry leaves its
    // opening to this handler (`StoreOpening::Handler`), so a refused
    // request touches no store.
    let (mut store, notices) = store(call)?;
    let now = call.now_ms();
    let mailbox = actor::mcp_mailbox(call).or(req.mailbox.as_deref());
    if let Some(m) = mailbox {
        check_read_mailbox(m)?;
    }
    actor::foreign_reader(call, mailbox)?;
    // A human acks their own deliveries, and only those; nobody else acks
    // a human's mailbox (orchestrator, 2026-10-21, D2). A person also acks
    // mail waiting for another graph once it's carried out.
    let human = actor::human_actor(call)?;
    let via = human.as_ref().map(|(_, via)| via.clone());
    let (who, mailboxes) = if let Some((human, _)) = human {
        own_human_mailbox(&human, mailbox, "acks")?;
        let mailboxes = vec![
            mailbox
                .filter(|m| foreign_address(m).is_some())
                .map_or_else(|| human.clone(), str::to_owned),
        ];
        (human, mailboxes)
    } else {
        let agent = match actor::legacy_graph_actor(call)? {
            Some(legacy) => legacy,
            None => actor::agent(call)?,
        };
        if role::reads_role_mailbox(&agent, mailbox) {
            actor::role_grant(call, &agent, "acking the orchestrator mailbox by role")?;
        }
        if mailbox.is_some_and(has_person_prefix) {
            return Err(GraphError::conflict(
                Code::MsgNotHolder,
                "only the human acks a human:* mailbox",
            )
            .with_hint("a human's mail stays until they ack it with `--as human:<name>`"));
        }
        let mailboxes = read_mailboxes(&store, &agent, mailbox, now)?;
        (agent, mailboxes)
    };
    // A cancelled call (MCP's client, serve's gone client) writes
    // nothing: the store checks the cancel under its write lock, before
    // the ack commits.
    store.set_cancel(call.inputs.cancel.clone());
    if let Some(attempt) = attempt {
        let fence = mdkg_coord_sqlite::mail::Fence { attempt: &attempt };
        let id = super::message_handle(&store, &req.ids[0], false)?;
        let data = if failed {
            let park_after = super::park_after_failures(&committed_config(call)?)?;
            let failed = store
                .fail_delivery(&id, &mailboxes, &who, outcome, &fence, park_after, now)
                .map_err(super::mail_error)?;
            // A delivery its sender superseded counted nothing: skipped,
            // never a failure (TWOM-U2-F1 F3).
            let (skipped, failed): (Vec<_>, Vec<_>) =
                failed.into_iter().partition(|f| f.skipped.is_some());
            let skipped = skipped.into_iter().filter_map(|f| f.skipped).collect();
            AckData {
                failed: failed.into_iter().map(failed_record).collect(),
                ..super::ack_data(Default::default(), skipped)
            }
        } else {
            let acked = store
                .ack_fenced(&id, &mailboxes, &who, via.as_deref(), outcome, &fence, now)
                .map_err(super::mail_error)?;
            super::ack_data(acked, Vec::new())
        };
        return Ok((data, notices));
    }
    let data = super::ack(
        &mut store,
        &who,
        via.as_deref(),
        &mailboxes,
        &req.ids,
        through,
        &req.kind,
        outcome,
        now,
    )?;
    Ok((data, notices))
}

/// The store for an ack, which may purge a body: writable, opened under
/// the graph's version checks and upgrade policy, with an upgrade's
/// notices; keeping acked bodies for the committed grace, and refused
/// when the committed grace isn't valid (a read falls back to the default
/// instead).
fn store(call: &Call) -> Result<(Store, Vec<Diagnostic>), GraphError> {
    refuse_read_only(call)?;
    let mut store = opened(call, call.graph()?.open_store()?)?;
    let notices = crate::store::upgrade_notices(&store);
    store.set_ack_grace_days(ack_grace_days(&committed_config(call)?)?);
    Ok((store, notices))
}

/// A failed handling attempt, as `msg ack --disposition failed` counted it.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailedRecord {
    pub message_id: String,
    pub mailbox: String,
    /// Distinct failed attempts counted for this delivery so far.
    pub failures: u64,
    /// Whether the delivery is parked: left out of every later wait.
    pub parked: bool,
    /// The one notice its parking sent to the mailbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// A failure report's record of one delivery.
fn failed_record(f: mdkg_coord_sqlite::mail::Failed) -> FailedRecord {
    FailedRecord {
        message_id: f.message_id,
        mailbox: f.mailbox,
        failures: f.failures,
        parked: f.parked,
        notice: f.notice,
    }
}
