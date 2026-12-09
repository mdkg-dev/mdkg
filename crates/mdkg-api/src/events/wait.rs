//! `events wait` (`events.wait`): the long poll on the graph's event log,
//! across every domain it records (queue items, mail, review rounds,
//! sessions, leases). The call blocks until the first event its selection
//! takes after a cursor, or its `timeout`, then answers that event with
//! the cursor to wait from next; a timeout answers no event, which isn't
//! an error. It waits on the store's doorbell, as `msg watch` does
//! (the `msg.watch` stream), so a quiet wait takes no timed look, and the
//! interface's cancel ([`crate::sub::cancel`]), which rings that doorbell,
//! stops it with `api.draining`. A backlog of events it leaves out is
//! read page after page up to the deadline; one longer than that answers
//! no event with the cursor past what was read, so the next wait reads on.
//!
//! "The next queue item, verdict or answer for me" is
//! `agent: <me>` from the cursor the last answer gave. Waiting again
//! from that cursor never skips an event; without one the wait starts at
//! the log's head, so only events written after it opened count. The
//! graph head's moves, `msg watch`'s hints, aren't the log's events, so a
//! wait never answers one.
//!
//! The longest a served or MCP wait may ask for, and MCP's wait when it
//! asks none, are the registry's (`mdkg_ops::registry::LONG_POLLS`).

use std::time::{Duration, Instant};

use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::{GraphRef as _, Report, Transport};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{EventWatch, StreamEvent};
use crate::Call;
use crate::sub::Item;

/// How long a wait that names no `timeout` waits, in seconds: the
/// registry's long-poll default.
fn default_secs() -> u64 {
    crate::find("events.wait")
        .and_then(|op| op.long_poll())
        .map_or(600, |poll| poll.default_secs)
}

/// `events wait`'s request: `msg watch`'s selection, the cursor to wait
/// after, and how long.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitRequest {
    /// Wait for the first event just after this opaque event cursor (an
    /// answer's `cursor`; `start` for the whole history). Without it,
    /// only events written after the wait opens count.
    #[serde(default)]
    pub after: Option<String>,
    /// Event types, comma-separated; a trailing `*` matches a prefix.
    #[serde(default, deserialize_with = "crate::op::list")]
    pub types: Vec<String>,
    /// Events of these channels, including messages posted to them.
    #[serde(default, deserialize_with = "crate::op::list")]
    pub channel: Vec<String>,
    /// Events for messages delivered to this mailbox.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Events for this agent: queue items for it or claimed by it, review
    /// rounds it reviews or requested, and mail delivered to its mailbox.
    #[serde(default)]
    pub agent: Option<String>,
    /// Select only changes to this graph's work queue.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub queue: bool,
    /// Let the caller confirm a delivered mail body once its reply reaches the reader.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub defer_mark: bool,
    /// Give up after this many seconds and answer no event; 600 when not
    /// given, and at most 600.
    #[serde(default, deserialize_with = "crate::op::count")]
    #[schemars(with = "Option<u64>")]
    pub timeout: Option<u64>,
}

/// The inbox mark a transport applies after its reply reaches the reader.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MailDelivery {
    pub mailbox: String,
    /// The sequence, digest and id checked together by `msg.inbox`.
    pub listed: String,
}

fn mail_delivery(call: &Call, watch: &EventWatch, event: &StreamEvent) -> Option<MailDelivery> {
    let mailbox = watch.mailbox.as_deref().or(watch.agent.as_deref())?;
    if call.read_only()
        || mdkg_coord_sqlite::store_writes_forbidden()
        || call.actor() != Some(mailbox)
        || event.kind != mdkg_format::event_type::MESSAGE_SENT
        || !event
            .subjects
            .contains(&mdkg_coord_sqlite::events::path("mailboxes", mailbox))
        || crate::mail::actor::reader(call, Some(mailbox))
            .ok()?
            .as_str()
            != mailbox
    {
        return None;
    }

    Some(MailDelivery {
        mailbox: mailbox.to_owned(),
        listed: crate::mail::reads::delivered_body(&event.data["message"])?,
    })
}

/// What a wait answers: the first event it selected, or none at its
/// timeout, and where to wait from next.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WaitData {
    /// For transports that confirm delivery after writing the body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<MailDelivery>,
    /// The first event after the cursor that the selection takes; `null`
    /// when none came before the timeout.
    pub event: Option<StreamEvent>,
    /// Wait again just after this cursor: the event's, or with no event
    /// how far the wait read, past the events it left out (`start` for
    /// the log's beginning).
    pub cursor: Option<String>,
    /// On a refused cursor only: the log's head now, to re-read the
    /// resources and wait from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

/// The selection a request names, checked.
fn selection(req: &WaitRequest) -> Result<EventWatch, GraphError> {
    if req.after.as_deref() == Some("") {
        return Err(GraphError::usage(Code::ApiBadCursor, "after is empty"));
    }
    let watch = EventWatch {
        types: req.types.clone(),
        channels: req.channel.clone(),
        mailbox: req.mailbox.clone(),
        agent: req.agent.clone(),
        queue: req.queue,
        after: req.after.clone(),
        name: None,
        idle_wal: false,
    };
    watch.validate()?;
    Ok(watch)
}

/// `events wait` on the call's graph: the first event after `after` that
/// the request selects, or none once `timeout` passes; `api.draining`
/// when the interface cancels the wait first.
pub(crate) fn wait(call: &Call, req: &WaitRequest) -> Report<WaitData> {
    let watch = match selection(req) {
        Ok(watch) => watch,
        Err(e) => return crate::op::failed(e),
    };
    let secs = req.timeout.unwrap_or_else(default_secs);
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut sub = match super::open(call, &watch, Some((secs, deadline))) {
        Ok(sub) => sub,
        Err(mut refused) => {
            if secs == 0
                && let Some(idle) = refused
                    .diagnostics
                    .iter_mut()
                    .find(|d| d.code == Code::StoreReadIdleWal)
            {
                idle.severity = mdkg_format::Severity::Info;
                let mut report = Report::ok(WaitData {
                    cursor: req.after.clone(),
                    ..Default::default()
                });
                report.diagnostics = refused.diagnostics;
                return report;
            }
            let head = refused.data.as_ref().and_then(|r| r.head.clone());
            return refusal(refused, head);
        }
    };
    // The graph's files were read to open the log; the wait reads only the
    // store from here, so it holds no graph lock while it waits.
    super::release_files(call);
    let next = sub.next(deadline);
    let notes = sub.take_notes();
    let mut report = match next {
        Ok(Some(Item::Event(event))) => {
            let delivery = mail_delivery(call, &watch, &event);
            if !req.defer_mark
                && call.transport() == Transport::Library
                && let Some(mark) = &delivery
            {
                let marked = crate::mail::reads::inbox(
                    call,
                    &crate::mail::reads::InboxRequest {
                        mailbox: Some(mark.mailbox.clone()),
                        mark_shown: vec![mark.listed.clone()],
                        ..Default::default()
                    },
                );
                if marked.failure.is_some() {
                    return refusal(marked, None);
                }
            }
            Report::ok(WaitData {
                delivery,
                cursor: Some(event.cursor.clone()),
                event: Some(event),
                head: None,
            })
        }
        // Nothing new by the deadline (`Item::Idle`): wait on from where
        // the reads got to, past the events the selection left out, so a
        // backlog longer than a deadline's reading is read on, never again.
        Ok(Some(_)) => Report::ok(WaitData {
            delivery: None,
            event: None,
            cursor: if notes.iter().any(|d| d.code == Code::StoreReadIdleWal) {
                req.after.clone()
            } else {
                // The request's cursor when no read got through (a held lock).
                sub.read_to()
            },
            head: None,
        }),
        // Only a cancel stops a wait: the log never ends.
        Ok(None) => crate::op::failed(drained()),
        Err(failed) => {
            let head = sub
                .take_failure()
                .and_then(|v| v.get("head").and_then(|h| h.as_str()).map(str::to_owned));
            refusal(failed, head)
        }
    };
    report.diagnostics.extend(notes);
    report
}

/// A refusal as the wait's: with the log's head when the cursor was the
/// trouble.
fn refusal<R>(refused: Report<R>, head: Option<String>) -> Report<WaitData> {
    Report {
        data: head.map(|head| WaitData {
            head: Some(head),
            ..WaitData::default()
        }),
        diagnostics: refused.diagnostics,
        failure: refused.failure,
        busy: refused.busy,
    }
}

/// The refusal of a wait its interface cancelled.
fn drained() -> GraphError {
    GraphError::new(
        ErrorKind::Conflict,
        Diagnostic::error(
            Code::ApiDraining,
            "the wait was stopped: its caller went away, or the server is stopping",
        ),
    )
    .with_hint("wait again with the same `after`")
}
