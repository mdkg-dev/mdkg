//! `msg wait`: the long poll on mail. A deadline on the store's doorbell
//! ([`crate::mail::wait`]): the call blocks until mail it selects arrives
//! or the request's `timeout` passes, and looks only when a delivery to
//! its mailbox rings, so a quiet wait takes no timed look. The interface's
//! cancel ([`crate::CallInputs::cancel`]) stops it, answering
//! `api.draining`.
//!
//! The longest a served or MCP wait may ask for, and MCP's wait when it
//! asks none, are the registry's (`mdkg_ops::registry::LONG_POLLS`): each
//! interface cuts the request to them before the call, and the CLI waits
//! what it's asked.

use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::{GraphRef as _, Report};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    DEFAULT_TOOL_PAGE, committed_config, either, either_list, failed, inbox_query, over_mcp,
    reading_store, shown, tool_page,
};
use crate::Call;
use crate::mail::actor;
use crate::mail::{DEFAULT_ACK_GRACE_DAYS, InboxData, ack_grace_days, check_limit};
use crate::op::{count, flag, list, signed};

/// How long a wait that names no `timeout` waits, in seconds: the
/// registry's long-poll default.
fn default_secs() -> u64 {
    crate::find("msg.wait")
        .and_then(|op| op.long_poll())
        .map_or(600, |poll| poll.default_secs)
}

/// `msg wait`'s request: `msg inbox`'s filters, with how long to wait
/// and the watch whose position the store keeps.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitRequest {
    /// Wait for this mailbox's mail instead (yours, a role you hold, or
    /// `human:*`).
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Only mail posted to this channel.
    #[serde(default)]
    pub channel: Option<String>,
    /// `channel`'s older name.
    #[serde(default)]
    pub room: Option<String>,
    /// Only these kinds; receipts are left out unless this names `receipt`.
    #[serde(default, deserialize_with = "list")]
    pub kind: Vec<String>,
    /// Channel mail only of these kinds, while direct mail of every kind
    /// still counts.
    #[serde(default, deserialize_with = "list")]
    pub channel_kind: Vec<String>,
    /// `channel_kind`'s older name.
    #[serde(default, deserialize_with = "list")]
    pub room_kind: Vec<String>,
    /// Only mail from these senders.
    #[serde(default, deserialize_with = "list")]
    pub from: Vec<String>,
    /// Cursor floor for unnamed marking waits (unacked mail at or below it
    /// still returns); edge-triggered cursor (`seq > after`) for `no_mark`,
    /// strict-read, and reading another person's mailbox; kept position for a
    /// named `watch` before resolving its prefix.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub after: Option<u64>,
    /// At most this many messages (1 or more).
    #[serde(default, deserialize_with = "signed")]
    #[schemars(with = "Option<i64>")]
    pub limit: Option<i64>,
    /// Give up after this many seconds (`msg.wait_timeout`); 600 when
    /// not given.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub timeout: Option<u64>,
    /// Keep this watch's position in the store under this name, so a
    /// wait armed again resumes where it was. With `after`, keeps that
    /// position first. A named watch reads one mailbox. One waiter holds a
    /// mailbox's watch at a time, whatever its filter: another is
    /// `msg.watch_busy` while the first waits, and between its arms while
    /// its process runs, until it completes the watch (`done`). An arm
    /// with another filter than the watch's last starts after its acked
    /// or parked prefix.
    #[serde(default)]
    pub watch: Option<String>,
    /// With `watch`: complete the watch instead of waiting. Its lease,
    /// which this process keeps between arms, is released, so the next
    /// waiter in any process takes it at once; an empty page answers.
    /// Another process's live lease is `msg.watch_busy`. Omitted when
    /// false, so a hub that predates it still takes the request.
    #[serde(
        default,
        deserialize_with = "flag",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub done: bool,
    /// Only mail in this conversation (a `contextId`).
    #[serde(default)]
    pub thread: Option<String>,
    /// Only replies to this message id (mail that references it).
    #[serde(default)]
    pub reply_to: Option<String>,
    /// Only typed signals of this name: a `note` with a `data` part whose
    /// object carries this `name`, a whole-number `version` and a `payload`.
    #[serde(default)]
    pub signal: Option<String>,
    /// List without counting as shown.
    #[serde(default, deserialize_with = "flag")]
    pub no_mark: bool,
    /// List without marking, as a normal read: the caller marks what it
    /// delivered once it's out (`msg inbox`'s `mark_shown`).
    #[serde(default, deserialize_with = "flag")]
    pub defer_mark: bool,
}

/// `msg wait --done`: completes the named watch `watch` on `mailbox` (the
/// actor's own unless named), releasing its lease for this process or peer owner;
/// answers an empty page at `after`.
fn complete(
    call: &Call,
    mut store: mdkg_coord_sqlite::Store,
    actor: &str,
    mailbox: Option<&str>,
    watch: Option<&str>,
    after: Option<u64>,
) -> Result<InboxData, GraphError> {
    let Some(name) = watch else {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "`done` completes a named watch, so it needs `watch`",
        )
        .with_hint("pass the watch's name with `watch` (--watch)"));
    };
    if mdkg_coord_sqlite::store_writes_forbidden() {
        return Err(GraphError::usage(
            Code::StoreReadOnly,
            "completing a named watch releases its lease, and --read-only writes nothing",
        ));
    }
    let mailbox = mailbox.unwrap_or(actor);
    crate::mail::watching::complete_watch(
        &mut store,
        actor,
        mailbox,
        name,
        call.inputs.watch_owner.as_deref(),
        call.graph()?.store()?,
        &|| call.now_ms(),
    )?;
    Ok(InboxData {
        mailboxes: vec![mailbox.to_owned()],
        cursor: after.unwrap_or(0),
        ..InboxData::default()
    })
}

/// `msg wait` on the call's graph, as its actor: the first page of mail
/// the request selects, marked shown unless it marks nothing or defers its
/// mark; `msg.wait_timeout` when none comes in time.
pub(crate) fn wait(call: &Call, req: &WaitRequest) -> Report<InboxData> {
    // How the wait waited (a doorbell that polls) is said either way, after
    // the refusal when it ends in one.
    let mut notes = Vec::new();
    let waited = waited(call, req, &mut notes);
    let mut report = match waited {
        Ok(mut data) => {
            let overdue = crate::mail::overdue::annotate_lazy(&mut data, call.now_ms(), || {
                crate::mail::overdue::resolve_threshold(call)
            });
            if let Some(overdue) = overdue {
                notes.push(overdue);
            }
            Report::ok(data)
        }
        Err(e) if over_mcp(call) && e.code() == Code::MsgWaitTimeout => {
            failed(e.with_hint("wait again with the same `after`"))
        }
        Err(e)
            if e.code() == Code::StoreReadIdleWal
                && req.timeout == Some(0)
                && req.watch.is_none()
                && !req.done =>
        {
            // No snapshot, hence no new cursor. A read-only observer retries
            // from its last handled position once a writer is present.
            let mut report = Report::ok(InboxData {
                cursor: req.after.unwrap_or(0),
                ..InboxData::default()
            });
            let mut idle = *e.diagnostic;
            idle.severity = mdkg_format::Severity::Info;
            report.diagnostics.push(idle);
            report
        }
        Err(e) => failed(e),
    };
    report.diagnostics.extend(notes);
    report
}

fn waited(
    call: &Call,
    req: &WaitRequest,
    notes: &mut Vec<Diagnostic>,
) -> Result<InboxData, GraphError> {
    let mut req = req.clone();
    let mcp = over_mcp(call);
    // Completing a watch reads no mail, so no page or filter of the request
    // is checked first: a holder's `done` is never refused for an argument it
    // doesn't use.
    if req.done {
        let mailbox = if mcp {
            Some(actor::name(call).to_owned())
        } else {
            req.mailbox.clone()
        };
        let actor = actor::reader(call, mailbox.as_deref())?;
        let store = super::store(call)?;
        return complete(
            call,
            store,
            &actor,
            mailbox.as_deref(),
            req.watch.as_deref(),
            req.after,
        );
    }
    if mcp {
        // The actor's own mailbox, never a role it holds; a page the tool
        // sized; marked by the server once its reply is out.
        req.mailbox = Some(actor::name(call).to_owned());
        tool_page(req.limit, "limit")?;
        req.limit = req.limit.or(Some(DEFAULT_TOOL_PAGE as i64));
        if !req.no_mark {
            req.defer_mark = true;
        }
    }
    if req.no_mark && req.defer_mark {
        return Err(super::together("no_mark", "defer_mark"));
    }
    let room = either(req.channel.clone(), req.room.clone(), ("channel", "room"))?;
    let room_kinds = either_list(
        req.channel_kind.clone(),
        req.room_kind.clone(),
        ("channel_kind", "room_kind"),
    )?;
    let limit = check_limit(req.limit)?;
    let pure = super::marks_nothing(req.no_mark);
    let mailbox = req.mailbox.as_deref();
    // An unnamed `--no-mark` wait writes nothing, so an older store is
    // refused query-only before the reader is authorized, as a report's
    // graph open refuses it, with or without --read-only. The look creates
    // nothing, not even a cold store's side files, so a refused reader
    // leaves the store as it was. A cold store is opened after the reader
    // is authorized.
    if req.no_mark && req.watch.is_none() {
        match call.with_read_only_store(|_| Ok(())) {
            Ok(_) => {}
            Err(e) if e.code() == Code::StoreReadIdleWal => {}
            Err(e) => return Err(e),
        }
    }
    let actor = actor::reader(call, mailbox)?;
    let marks = !crate::mail::reads_for_another(&actor, mailbox);
    let path = call
        .store_path()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| {
            GraphError::new(
                ErrorKind::Failure,
                Diagnostic::error(
                    Code::IoGitFailed,
                    "the graph has no coordinator store: no git repository holds it",
                ),
            )
        })?;
    let grace = committed_config(call)
        .and_then(|config| ack_grace_days(&config))
        .unwrap_or(DEFAULT_ACK_GRACE_DAYS);
    // The query is built and checked once; each look reads the clock
    // afresh.
    let mut query = inbox_query(
        room,
        mailbox,
        &req.kind,
        room_kinds,
        &req.from,
        req.after,
        limit,
        false,
        call.now_ms(),
    )?;
    for id in [&req.thread, &req.reply_to].into_iter().flatten() {
        crate::mail::check_message_id(id)?;
    }
    if let Some(signal) = &req.signal {
        crate::mail::check_signal_name(signal)?;
    }
    // Filtered in the read itself, before its page is cut, in every look
    // and fetch; a parked delivery is never waited for again.
    query.thread = req.thread.clone();
    query.reply_to = req.reply_to.clone();
    query.signal = req.signal.clone();
    query.unparked = true;
    // Normal unnamed marking waits are level-triggered and urgent-first
    // (handoff/question before other kinds); named watches, --no-mark,
    // strict reads and reads for another stay strictly edge-triggered.
    let level = req.watch.is_none() && !pure && marks;
    query.level_unacked = level;
    query.prioritize_urgent = level;
    let timeout = req.timeout.unwrap_or_else(default_secs);
    let watch = crate::mail::Watch {
        name: req.watch.as_deref(),
        owner: call.inputs.watch_owner.as_deref(),
    };
    // A named watch still acquires a lease, even with `--no-mark`.
    if req.no_mark && watch.name.is_none() && !mdkg_coord_sqlite::store_writes_forbidden() {
        let wait = watch.wait(
            &path,
            mailbox.unwrap_or(&actor),
            true,
            timeout,
            call.wake_safety_poll(),
            call.inputs.cancel.as_deref(),
        );
        return unmarked(call, &wait, &actor, &req, &query, notes);
    }
    let (store, warning) = match reading_store(call, req.no_mark) {
        Ok((store, warning)) => (Some(store), warning),
        Err(e) if e.code() == Code::StoreReadIdleWal && timeout > 0 && req.watch.is_none() => {
            crate::mail::watching::note_idle(e, notes);
            (None, None)
        }
        Err(e) => return Err(e),
    };
    let clock = || call.now_ms();
    let (data, mut store) = crate::mail::wait(
        store,
        &path,
        call.top(),
        call.graph()?.lease_ttl_ms,
        pure,
        grace,
        &actor,
        mailbox,
        &req.from,
        &query,
        watch,
        timeout,
        call.wake_safety_poll(),
        call.inputs.cancel.as_deref(),
        notes,
        &clock,
    )?;
    if marks && warning.is_none() && !pure && !req.defer_mark && !data.messages.is_empty() {
        // A returned body can now be acknowledged under its attempt.
        let seqs: Vec<_> = data
            .messages
            .iter()
            .filter(|m| m.parts.is_some())
            .map(shown)
            .collect();
        store
            .mark_shown(&seqs, &data.mailboxes, call.now_ms())
            .map_err(crate::mail::mail_error)?;
    }
    notes.extend(warning);
    Ok(data)
}

/// Arm before reading. Release the snapshot before sleeping, and keep the
/// history the cursor refers to across wakes and in-place restores.
fn unmarked(
    call: &Call,
    wait: &crate::mail::watching::MailWait<'_>,
    actor: &str,
    req: &WaitRequest,
    query: &crate::mail::InboxQuery,
    notes: &mut Vec<Diagnostic>,
) -> Result<InboxData, GraphError> {
    use crate::mail::watching::{Seeded, cursor_reset, drained, fetch_verified, timed_out};
    use crate::store::store_error;
    use mdkg_coord_sqlite::wake::Waited;

    let notes = std::cell::RefCell::new(notes);
    let mut drained_once = false;
    let mut history = None;
    loop {
        let result = wait.until(&notes, &mut drained_once, || {
            let read = match call.with_read_only_store(|store| {
                let generation = store.restore_generation().map_err(store_error)?;
                let current = (store.store_id().map_err(store_error)?, generation);
                if history.as_ref().is_some_and(|old| old != &current) {
                    return Ok((current, Seeded::Stale));
                }
                let page = fetch_verified(
                    store,
                    generation,
                    actor,
                    req.mailbox.as_deref(),
                    &req.from,
                    query,
                    &|| call.now_ms(),
                )?;
                Ok((current, page))
            }) {
                Err(e) if e.code() == Code::StoreReadIdleWal && wait.timeout > 0 => {
                    crate::mail::watching::note_idle(e, &mut notes.borrow_mut());
                    return Ok(None);
                }
                read => read?,
            };
            let Some((current, page)) = read else {
                return Ok(history.is_some().then_some(Seeded::Stale));
            };
            history = Some(current);
            Ok((!matches!(page, Seeded::Empty)).then_some(page))
        })?;
        match result {
            Waited::Found(Seeded::Found(data)) => return Ok(data),
            Waited::Stopped => return Err(drained()),
            Waited::Stale | Waited::Found(Seeded::Stale) if query.after.is_some() => {
                return Err(cursor_reset());
            }
            Waited::Stale | Waited::Found(Seeded::Stale)
                if std::time::Instant::now() < wait.deadline =>
            {
                history = None;
            }
            _ => return Err(timed_out(wait.timeout, false)),
        }
    }
}
