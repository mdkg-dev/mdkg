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
    /// Only mail after this cursor.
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
    /// position first. A named watch reads one mailbox.
    #[serde(default)]
    pub watch: Option<String>,
    /// List without counting as shown.
    #[serde(default, deserialize_with = "flag")]
    pub no_mark: bool,
    /// List without marking, as a normal read: the caller marks what it
    /// delivered once it's out (`msg inbox`'s `mark_shown`).
    #[serde(default, deserialize_with = "flag")]
    pub defer_mark: bool,
}

/// `msg wait` on the call's graph, as its actor: the first page of mail
/// the request selects, marked shown unless it marks nothing or defers its
/// mark; `msg.wait_timeout` when none comes in time.
pub(crate) fn wait(call: &Call, req: &WaitRequest) -> Report<InboxData> {
    // How the wait waited (a doorbell that polls) is said either way, after
    // the refusal when it ends in one.
    let mut notes = Vec::new();
    let mut report = match waited(call, req, &mut notes) {
        Ok(data) => Report::ok(data),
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
    let (store, warning) = reading_store(call, req.no_mark)?;
    let mailbox = req.mailbox.as_deref();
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
    let query = inbox_query(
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
    let clock = || call.now_ms();
    let waited = crate::mail::wait(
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
        req.watch.as_deref(),
        req.timeout.unwrap_or_else(default_secs),
        call.wake_safety_poll(),
        call.inputs.cancel.as_deref(),
        notes,
        &clock,
    );
    let (data, mut store) = match waited {
        Ok(found) => found,
        // Over MCP a held role's mail isn't reached, so the CLI's hint
        // about one isn't given.
        Err(e) if mcp && e.diagnostic.code == Code::MsgWaitTimeout => {
            return Err(e.with_hint("wait again with the same `after`"));
        }
        Err(e) => return Err(e),
    };
    if marks && warning.is_none() && !pure && !req.defer_mark && !data.messages.is_empty() {
        // Best effort: a mark that fails leaves the mail unshown, so its
        // ack is refused until it's listed again, never the other way.
        let seqs: Vec<_> = data.messages.iter().map(shown).collect();
        store.mark_shown(&seqs, &data.mailboxes, call.now_ms()).ok();
    }
    notes.extend(warning);
    Ok(data)
}
