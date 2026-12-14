//! `session.turns` and `session.events`: one session's turns, or its
//! transitions as the event stream names them, a bounded page at a time
//! ([`mdkg_coord_sqlite::session::pages`]). Each page gives the cursor to
//! read on from, which resumes exactly after it, in this process or any
//! later one.
//!
//! - `limit` is 1 to 1000, 100 when absent; anything else is refused
//!   (`usage.invalid_arguments`), as `queue.list` refuses.
//! - A cursor this read didn't give is refused, with the event stream's
//!   codes: one that isn't a cursor (or is the other read's) with
//!   `api.bad_cursor`; another coordinator's, another session's (a turns
//!   cursor whose session tag was changed reads as one), or an event
//!   stream cursor at no event of this session, with `api.cursor_foreign`;
//!   one from before a restore, or otherwise altered (an events cursor's
//!   seq or hash, a turns cursor's turn or turn tag), with
//!   `api.cursor_reset`. A missing session is `session.not_found`.
//! - A turn comes as the read finds it, once: one paged while it runs
//!   doesn't come again when it ends; its end comes on the events page,
//!   and `session.show` reads it whole.

use mdkg_coord_sqlite::events::CursorProblem;
use mdkg_coord_sqlite::session::SessionError;
use mdkg_coord_sqlite::session::pages::{DEFAULT_PAGE, EventRow, MAX_PAGE, PageError, TurnEntry};
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::TurnData;
use crate::Call;
use crate::records::integer;

/// `session turns` and `session events`' request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageRequest {
    pub session: String,
    /// Read on just after this cursor: the last page's `cursor`. Absent:
    /// from the session's first.
    pub after: Option<String>,
    /// How many at most, 1 to 1000; 100 when absent.
    #[serde(default, deserialize_with = "integer")]
    pub limit: Option<i64>,
}

/// A turn on a page, with where the next page starts after it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PagedTurn {
    #[serde(flatten)]
    pub turn: TurnData,
    pub cursor: String,
}

/// One transition of the session, as the event stream names it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionEventData {
    /// The record's hash: the stream event's id.
    pub id: String,
    /// Where the next page starts after it (an event stream cursor).
    pub cursor: String,
    /// `mdkg.session.<state>` (`mdkg.record.appended` for a state this
    /// build doesn't know, as the event stream names it).
    #[serde(rename = "type")]
    pub kind: String,
    pub time: String,
    pub actor: String,
    /// The transition as recorded.
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TurnsData {
    pub session: String,
    /// Oldest first.
    pub turns: Vec<PagedTurn>,
    /// Where the next page starts: absent for an empty page read from the
    /// start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// More turns follow this page now.
    pub more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EventsData {
    pub session: String,
    /// Oldest first.
    pub events: Vec<SessionEventData>,
    /// Where the next page starts: absent for an empty page read from the
    /// start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// More events follow this page now.
    pub more: bool,
}

impl From<TurnEntry> for PagedTurn {
    fn from(e: TurnEntry) -> Self {
        Self {
            turn: e.turn.into(),
            cursor: e.cursor,
        }
    }
}

impl From<EventRow> for SessionEventData {
    fn from(e: EventRow) -> Self {
        Self {
            id: e.id,
            cursor: e.cursor,
            kind: e.kind,
            time: e.time,
            actor: e.actor,
            data: Value::Object(e.body),
        }
    }
}

fn limit(given: Option<i64>) -> Result<usize, GraphError> {
    let Some(n) = given else {
        return Ok(DEFAULT_PAGE);
    };
    usize::try_from(n)
        .ok()
        .filter(|n| (1..=MAX_PAGE).contains(n))
        .ok_or_else(|| {
            GraphError::usage(
                Code::UsageInvalidArguments,
                format!("`limit` is 1 to {MAX_PAGE}"),
            )
        })
}

fn page_error(e: PageError) -> GraphError {
    let restart = "read from the session's first page again: leave `after` out";
    match e {
        PageError::Limit(_) => GraphError::usage(
            Code::UsageInvalidArguments,
            format!("`limit` is 1 to {MAX_PAGE}"),
        ),
        PageError::NotFound(id) => super::session_error(SessionError::NotFound(id)),
        PageError::Cursor(CursorProblem::Bad) => {
            GraphError::usage(Code::ApiBadCursor, "the page cursor isn't well formed")
                .with_hint("pass the `cursor` a page of this same read gave")
        }
        PageError::Cursor(CursorProblem::Foreign) => GraphError::conflict(
            Code::ApiCursorForeign,
            "the page cursor names another coordinator",
        )
        .with_hint(restart),
        PageError::Cursor(CursorProblem::Reset | CursorProblem::Expired) => GraphError::conflict(
            Code::ApiCursorReset,
            "the page cursor names a place this store's history doesn't hold: \
             it was restored or replaced, or the cursor was altered",
        )
        .with_hint(restart),
        PageError::OtherSession => GraphError::conflict(
            Code::ApiCursorForeign,
            "the page cursor is another session's",
        )
        .with_hint("pass the `cursor` a page of this session gave"),
        PageError::NotAnEvent => GraphError::conflict(
            Code::ApiCursorForeign,
            "the page cursor is the event stream's, but at no event of this session",
        )
        .with_hint("pass the `cursor` a page of this session gave"),
        PageError::IndexRequired { scanned, remaining } => {
            let message = format!(
                "the store lacks the session-events index and scanning {scanned} log rows left \
                 {remaining} unscanned"
            );
            let error = if mdkg_coord_sqlite::store_writes_forbidden() {
                GraphError::usage(Code::StoreReadOnly, message)
            } else {
                GraphError::failure(Code::CoordStoreFailed, message)
            };
            error.with_hint(
                "open the store once for writing (without --read-only) so the \
                 `log_session_transitions_by_session` index is built, then retry",
            )
        }
        PageError::Store(e) => crate::store::store_error(e),
    }
}

/// The store, or the session's not-found when there's none.
fn read_store<T>(
    call: &Call,
    id: &str,
    mut read: impl FnMut(&mdkg_coord_sqlite::Store) -> Result<T, PageError>,
) -> Result<T, GraphError> {
    call.with_read_only_store(|store| read(store).map_err(page_error))?
        .ok_or_else(|| super::session_error(SessionError::NotFound(id.to_string())))
}

/// `session.turns`: one page of a session's turns.
pub(crate) fn turns(call: &Call, req: &PageRequest) -> Report<TurnsData> {
    let ran = (|| {
        let limit = limit(req.limit)?;
        let id = req.session.trim();
        let page = read_store(call, id, |store| {
            store.session_turns_page(id, req.after.as_deref(), limit)
        })?;
        Ok(TurnsData {
            session: id.into(),
            turns: page.rows.into_iter().map(Into::into).collect(),
            cursor: page.cursor,
            more: page.more,
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `session.events`: one page of a session's transitions.
pub(crate) fn events(call: &Call, req: &PageRequest) -> Report<EventsData> {
    let ran = (|| {
        let limit = limit(req.limit)?;
        let id = req.session.trim();
        let page = read_store(call, id, |store| {
            store.session_events_page(id, req.after.as_deref(), limit)
        })?;
        Ok(EventsData {
            session: id.into(),
            events: page.rows.into_iter().map(Into::into).collect(),
            cursor: page.cursor,
            more: page.more,
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}
