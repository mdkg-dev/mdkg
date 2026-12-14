//! A session's turns and its events, a bounded page at a time, each page
//! resumed exactly after the last by a durable cursor: the kernel's
//! catch-up over one session (`session.turns`, `session.events`).
//!
//! - A page is one read transaction (one snapshot): a fixed handful of
//!   point lookups (the session, the store's head, the cursor's place) and
//!   one indexed range read of at most `limit + 1` rows. No query runs per
//!   row, and other sessions' rows are never read.
//! - Turns are read by their number, through `session_turns`' primary
//!   key. A turns cursor is `t1.<store>.<generation>.<turn>.<check>`, the
//!   event stream's shape ([`crate::events`]): `check` is 8 hex digits
//!   naming the session and 8 naming the turn it ends at (its number and
//!   launch key), so a cursor from another session (its session tag) or
//!   one altered (its turn tag) is told apart from a good one.
//! - A turn is given as the read finds it, once: a turn paged while it
//!   runs doesn't come again when it ends. Its end comes as an event
//!   (the session's next transition), and `session show` reads it whole.
//! - Events are the session's `session.transition` records, read by log
//!   position through the partial index `log_session_transitions_by_session`
//!   (the session id, then seq). An events cursor is the event stream's own
//!   (`c1.<store>.<generation>.<seq>.<hash>`), naming one of this
//!   session's transitions; one at another session's transition, or at a
//!   record that is no transition, is refused.
//! - A page that ends at a row gives that row's cursor; an empty page
//!   gives back the cursor it was asked from, or none when asked from the
//!   start. Turns and records are only ever appended in order, under the
//!   store's one writer, so the next page from a cursor gives each new row
//!   exactly once. A cursor is position data in the store, so it outlives
//!   the process that read it; a restore (a new generation) refuses it.

use mdkg_log::record::Record;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

use super::{State, TRANSITION, TURN_COLUMNS, TurnRow, i, present, turn_row};
use crate::StoreError;
use crate::events::{Cursor, CursorProblem, ReadError, check_cursor, head_in, invalid, short_hash};
use crate::store::Store;

/// The rows a page gives when the caller names no limit.
pub const DEFAULT_PAGE: usize = 100;
/// The most rows one page gives.
pub const MAX_PAGE: usize = 1000;
/// The most log rows an index-free read-only `session_events_page` scans
/// before refusing fail-closed on a pre-index store. Larger than
/// `MAX_PAGE + 1` so any contiguous page up to the cap fits.
pub const UNINDEXED_SCAN_LIMIT: u64 = 2048;

/// One page: rows after the cursor, oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct Page<T> {
    pub rows: Vec<T>,
    /// Where the next page starts: the last row's cursor, or the one this
    /// page was read from when it has no rows; none for an empty page read
    /// from the start.
    pub cursor: Option<String>,
    /// More rows follow this page now.
    pub more: bool,
}

/// One of a session's transitions, as the event stream names it.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRow {
    /// Its place in the log.
    pub seq: u64,
    /// The record's hash, the stream event's id.
    pub id: String,
    /// Where a page resumes just after it.
    pub cursor: String,
    /// `mdkg.session.<state>`, or `mdkg.record.appended` for a state this
    /// build doesn't know (as the event stream names it).
    pub kind: String,
    /// When it was recorded (RFC 3339, ms).
    pub time: String,
    pub actor: String,
    /// The transition as recorded.
    pub body: Map<String, Value>,
}

/// A turn, with where a page resumes just after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEntry {
    pub turn: TurnRow,
    pub cursor: String,
}

/// Why a page wasn't read.
#[derive(Debug)]
pub enum PageError {
    /// The limit isn't 1 to [`MAX_PAGE`].
    Limit(usize),
    /// No such session (or no session tables yet).
    NotFound(String),
    /// The cursor isn't one (`Bad`), names another store (`Foreign`), or
    /// names a place this store's history doesn't hold as it was given:
    /// from before a restore, past the head, or altered (`Reset`).
    Cursor(CursorProblem),
    /// A well-formed cursor of this store, for another session's page: a
    /// turns cursor whose session tag isn't this session's, or an events
    /// cursor at another session's transition.
    OtherSession,
    /// An event stream cursor of this store at a record that isn't a
    /// local session transition (the stream's head, or an imported record):
    /// a place, but not one an events page gave.
    NotAnEvent,
    /// The store lacks `log_session_transitions_by_session` (pre-K5 store
    /// opened read-only) and scanning `scanned` log rows reached the
    /// bounded index-free cap with `remaining` rows still unscanned.
    IndexRequired {
        scanned: u64,
        remaining: u64,
    },
    Store(StoreError),
}

impl From<StoreError> for PageError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<rusqlite::Error> for PageError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(e.into())
    }
}

impl From<ReadError> for PageError {
    fn from(e: ReadError) -> Self {
        match e {
            ReadError::Cursor { problem, .. } => Self::Cursor(problem),
            ReadError::Store(e) => Self::Store(e),
        }
    }
}

/// A turns page's cursor (`t1.<store>.<generation>.<turn>.<check>`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct TurnCursor {
    store: String,
    generation: u64,
    turn: u64,
    check: String,
}

fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A number in its one spelling: digits, no leading zero but `0` itself.
fn number(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse::<u64>().ok())
        .flatten()
        .filter(|n| n.to_string() == s)
}

impl TurnCursor {
    fn encode(&self) -> String {
        format!(
            "t1.{}.{}.{}.{}",
            self.store, self.generation, self.turn, self.check
        )
    }

    fn parse(text: &str) -> Option<Self> {
        let parts: Vec<_> = text.split('.').collect();
        let ["t1", store, generation, turn, check] = parts.as_slice() else {
            return None;
        };
        if !hex(store, 32) || !hex(check, 16) {
            return None;
        }
        let turn = number(turn)?;
        if turn == 0 || turn > i64::MAX as u64 {
            return None;
        }
        Some(Self {
            store: (*store).into(),
            generation: number(generation)?,
            turn,
            check: (*check).into(),
        })
    }
}

/// The first 8 hex digits of `text`'s SHA-256.
fn tag(text: &str) -> String {
    let digest = mdkg_format::Digest::of_bytes(text.as_bytes()).to_string();
    let hex = digest
        .strip_prefix(mdkg_format::hash::SHA256_PREFIX)
        .unwrap_or(&digest);
    hex[..8].into()
}

/// A turn cursor's check: the session's tag, then the turn's.
fn turn_check(session: &str, turn: u64, launch_key: &str) -> String {
    format!(
        "{}{}",
        tag(session),
        tag(&format!("{session}\n{turn}\n{launch_key}"))
    )
}

fn check_limit(limit: usize) -> Result<(), PageError> {
    if (1..=MAX_PAGE).contains(&limit) {
        Ok(())
    } else {
        Err(PageError::Limit(limit))
    }
}

/// Whether `id` is a session, read in the caller's snapshot.
fn known(conn: &Connection, id: &str) -> Result<bool, PageError> {
    if !present(conn)? {
        return Ok(false);
    }
    Ok(conn
        .query_row("SELECT 1 FROM sessions WHERE session_id = ?1", [id], |_| {
            Ok(())
        })
        .optional()?
        .is_some())
}

/// A turns page: the turns past `?2`, at most `?3`, by the primary key.
fn turns_page() -> String {
    format!(
        "SELECT {TURN_COLUMNS} FROM session_turns \
         WHERE session_id = ?1 AND turn > ?2 ORDER BY turn LIMIT ?3"
    )
}

/// An events page: session `?1`'s transitions past seq `?2`, at most
/// `?3`. Matches the partial index `log_session_transitions_by_session`'s
/// JSON-validity-guarded predicate on `$.kind` so unrelated records (such
/// as `queue.transition` mentioning `"session.transition"`) are never in
/// the index and damaged non-JSON rows never fail index creation or reads.
const EVENTS_PAGE: &str = "SELECT seq, hash, record FROM log \
     WHERE CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END \
         IN ('session.transition', 'log.import') \
     AND CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END = 'session.transition' \
     AND CASE WHEN json_valid(record) THEN json_extract(record, '$.body.session') END = ?1 \
     AND seq > ?2 \
     ORDER BY seq LIMIT ?3";

/// Every `log.import` marker, read through `log_session_transitions_by_session`.
const IMPORT_MARKERS: &str = "SELECT seq, hash, record FROM log \
     WHERE CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END \
         IN ('session.transition', 'log.import') \
     AND CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END = 'log.import'";

const IMPORT_MARKERS_UNINDEXED: &str = "SELECT seq, hash, record FROM log \
     WHERE CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END = 'log.import' \
     ORDER BY seq";

const SESSION_TRANSITIONS_INDEXED: &str = "SELECT seq, hash, record FROM log \
     WHERE CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END \
         IN ('session.transition', 'log.import') \
     AND CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END = 'session.transition' \
     AND CASE WHEN json_valid(record) THEN json_extract(record, '$.body.session') END = ?1 \
     ORDER BY seq";

const SESSION_TRANSITIONS_UNINDEXED: &str = "SELECT seq, hash, record FROM log \
     WHERE CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END = 'session.transition' \
     AND CASE WHEN json_valid(record) THEN json_extract(record, '$.body.session') END = ?1 \
     ORDER BY seq";

/// Bounded index-free read-only scan over `(from, window_end]` on a pre-K5
/// store that lacks `log_session_transitions_by_session`. Seeks the `log`
/// primary key (`rowid > ?2 AND rowid <= ?3`) and never scans past `?3`.
const EVENTS_PAGE_UNINDEXED: &str = "SELECT seq, hash, record FROM log \
     WHERE seq > ?2 AND seq <= ?3 \
     AND CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END \
         IN ('session.transition', 'log.import') \
     AND (CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END = 'log.import' \
          OR CASE WHEN json_valid(record) THEN json_extract(record, '$.body.session') END = ?1) \
     ORDER BY seq";

const IMPORT_KIND: &str = "log.import";

/// Whether `log_session_transitions_by_session` exists with the JSON-valid
/// `$.kind` predicate for both `session.transition` and `log.import`.
fn has_events_index(conn: &Connection) -> Result<bool, StoreError> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'index' AND name = 'log_session_transitions_by_session'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(sql.is_some_and(|s| {
        s.contains("$.kind") && s.contains("log.import") && s.contains("json_valid")
    }))
}

fn parse_verified(seq: u64, hash: &str, text: &str) -> Result<Record, StoreError> {
    let (record, sealed) = Record::parse(text).map_err(|e| StoreError::Log(e.to_string()))?;
    if record.seq != seq || hash != sealed {
        return Err(invalid("record differs from its index"));
    }
    Ok(record)
}

fn import_span_of(record: &Record, head_seq: u64) -> Result<Option<(u64, u64)>, StoreError> {
    let count = record
        .body
        .get("count")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("import count missing"))?;
    let end = record
        .seq
        .checked_add(count)
        .ok_or_else(|| invalid("import span overflow"))?;
    if end > head_seq {
        return Err(invalid("incomplete imported span"));
    }
    Ok((count > 0).then_some((record.seq + 1, end)))
}

fn insert_span(spans: &mut Vec<(u64, u64)>, span: (u64, u64)) {
    spans.push(span);
    spans.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
    for (s, e) in spans.drain(..) {
        if let Some(last) = merged.last_mut()
            && s <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    *spans = merged;
}

/// Every seq span `(start, end)` (inclusive) covered by a local `log.import`
/// marker, using `query`.
fn imported_spans_by_query(
    conn: &Connection,
    head_seq: u64,
    query: &str,
) -> Result<Vec<(u64, u64)>, StoreError> {
    let mut stmt = conn.prepare(query)?;
    let mut markers = Vec::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let seq_i: i64 = row.get(0)?;
        let seq = u64::try_from(seq_i).map_err(|_| invalid("negative log seq"))?;
        let hash: String = row.get(1)?;
        let text: String = row.get(2)?;
        let record = parse_verified(seq, &hash, &text)?;
        if record.kind == IMPORT_KIND {
            markers.push(record);
        }
    }
    markers.sort_unstable_by_key(|r| r.seq);
    let mut spans = Vec::new();
    let mut imported_through = 0u64;
    for record in markers {
        if record.seq <= imported_through {
            continue;
        }
        if let Some((start, end)) = import_span_of(&record, head_seq)? {
            imported_through = end;
            spans.push((start, end));
        }
    }
    Ok(spans)
}

/// Every seq span `(start, end)` (inclusive) covered by a local `log.import`
/// marker, using `log_session_transitions_by_session`.
fn imported_spans_indexed(conn: &Connection, head_seq: u64) -> Result<Vec<(u64, u64)>, StoreError> {
    imported_spans_by_query(conn, head_seq, IMPORT_MARKERS)
}

/// The `from` state recorded by the authoritative local (non-imported)
/// `session.transition` that started `turn` of `session_id`, if present.
/// Records inside any `log.import` span are excluded so imported history
/// can never spoof or shadow the local predecessor state.
pub(super) fn local_start_from(
    conn: &Connection,
    session_id: &str,
    turn: u64,
) -> Result<Option<State>, StoreError> {
    let head_i: i64 = conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM log", [], |r| r.get(0))?;
    let head_seq = u64::try_from(head_i).map_err(|_| invalid("negative log seq"))?;
    if head_seq == 0 {
        return Ok(None);
    }
    let indexed = has_events_index(conn)?;
    let spans = imported_spans_by_query(
        conn,
        head_seq,
        if indexed {
            IMPORT_MARKERS
        } else {
            IMPORT_MARKERS_UNINDEXED
        },
    )?;
    let mut stmt = conn.prepare(if indexed {
        SESSION_TRANSITIONS_INDEXED
    } else {
        SESSION_TRANSITIONS_UNINDEXED
    })?;
    let mut rows = stmt.query([session_id])?;
    while let Some(row) = rows.next()? {
        let seq_i: i64 = row.get(0)?;
        let seq = u64::try_from(seq_i).map_err(|_| invalid("negative log seq"))?;
        if span_containing(&spans, seq).is_some() {
            continue;
        }
        let hash: String = row.get(1)?;
        let text: String = row.get(2)?;
        let record = parse_verified(seq, &hash, &text)?;
        if record.kind != TRANSITION {
            continue;
        }
        if record.body.get("session").and_then(Value::as_str) != Some(session_id) {
            continue;
        }
        if record.body.get("to").and_then(Value::as_str) != Some(State::Starting.as_str()) {
            continue;
        }
        if record.body.get("turn").and_then(Value::as_u64) != Some(turn) {
            continue;
        }
        return Ok(record
            .body
            .get("from")
            .and_then(Value::as_str)
            .and_then(State::parse));
    }
    Ok(None)
}

/// Resolves any `Store::import_records` span that could overlap
/// `min_interest_seq..=head_seq` on an unindexed read-only store, using
/// `meta`'s `import:*` PK range and `log`'s `hash` index within `budget`.
fn imported_spans_unindexed(
    conn: &Connection,
    min_interest_seq: u64,
    head_seq: u64,
    budget: &mut u64,
) -> Result<Vec<(u64, u64)>, PageError> {
    let hashes: Vec<String> = {
        let mut stmt =
            conn.prepare("SELECT value FROM meta WHERE key >= 'import:' AND key < 'import;'")?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut ends = Vec::new();
    for hash in hashes {
        let end: Option<i64> = conn
            .query_row("SELECT seq FROM log WHERE hash = ?1", [&hash], |r| r.get(0))
            .optional()?;
        if let Some(seq_i) = end {
            let seq = u64::try_from(seq_i).map_err(|_| invalid("negative log seq"))?;
            if seq >= min_interest_seq {
                ends.push(seq);
            }
        }
    }
    ends.sort_unstable();
    ends.dedup();
    let mut spans = Vec::new();
    for end_seq in ends {
        if *budget == 0 {
            return Err(PageError::IndexRequired {
                scanned: UNINDEXED_SCAN_LIMIT,
                remaining: head_seq.saturating_sub(min_interest_seq.saturating_sub(1)),
            });
        }
        let floor = end_seq.saturating_sub(*budget).max(1);
        let mut stmt = conn.prepare(
            "SELECT seq, hash, record FROM log \
             WHERE seq <= ?1 AND seq >= ?2 ORDER BY seq DESC",
        )?;
        let mut found = stmt.query(params![i(end_seq), i(floor)])?;
        let mut scanned = 0u64;
        let mut matched = false;
        while let Some(row) = found.next()? {
            scanned += 1;
            let text: String = row.get(2)?;
            if !text.contains("\"log.import\"") {
                continue;
            }
            let seq_i: i64 = row.get(0)?;
            let seq = u64::try_from(seq_i).map_err(|_| invalid("negative log seq"))?;
            let hash: String = row.get(1)?;
            let record = parse_verified(seq, &hash, &text)?;
            if record.kind != IMPORT_KIND {
                continue;
            }
            let count = record
                .body
                .get("count")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("import count missing"))?;
            let span_end = record
                .seq
                .checked_add(count)
                .ok_or_else(|| invalid("import span overflow"))?;
            if span_end > head_seq {
                return Err(invalid("incomplete imported span").into());
            }
            if span_end == end_seq {
                if count > 0 {
                    insert_span(&mut spans, (record.seq + 1, span_end));
                }
                matched = true;
                break;
            }
        }
        *budget = budget.saturating_sub(scanned);
        if !matched {
            if floor > 1 {
                return Err(PageError::IndexRequired {
                    scanned: UNINDEXED_SCAN_LIMIT.saturating_sub(*budget),
                    remaining: head_seq.saturating_sub(min_interest_seq.saturating_sub(1)),
                });
            }
            return Err(invalid("import marker missing").into());
        }
    }
    Ok(spans)
}

fn span_containing(spans: &[(u64, u64)], seq: u64) -> Option<(u64, u64)> {
    let idx = spans.partition_point(|&(start, _)| start <= seq);
    if idx > 0 {
        let span = spans[idx - 1];
        if seq <= span.1 {
            return Some(span);
        }
    }
    None
}

fn advance_past_imported(spans: &[(u64, u64)], mut after_seq: u64) -> u64 {
    while let Some(next) = after_seq.checked_add(1) {
        if let Some((_, end)) = span_containing(spans, next) {
            after_seq = end;
        } else {
            break;
        }
    }
    after_seq
}

fn event_row(record: Record, hash: String, head: &Cursor) -> Result<EventRow, StoreError> {
    let kind = record
        .body
        .get("to")
        .and_then(Value::as_str)
        .and_then(State::parse)
        .map_or(mdkg_format::event_type::RECORD_APPENDED, State::event_type);
    Ok(EventRow {
        seq: record.seq,
        cursor: Cursor {
            seq: record.seq,
            hash: short_hash(&hash)?,
            ..head.clone()
        }
        .encode(),
        id: hash,
        kind: kind.into(),
        time: record.ts,
        actor: record.actor,
        body: record.body,
    })
}

fn bound(limit: usize) -> i64 {
    i64::try_from(limit + 1).unwrap_or(i64::MAX)
}

/// The rows past the page, dropped, and whether there were any.
fn cut<T>(rows: &mut Vec<T>, limit: usize) -> bool {
    let more = rows.len() > limit;
    rows.truncate(limit);
    more
}

impl Store {
    /// `session`'s turns after `after` (from its first when none), at
    /// most `limit` (1 to [`MAX_PAGE`]), oldest first, read in one
    /// snapshot.
    pub fn session_turns_page(
        &self,
        session: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<TurnEntry>, PageError> {
        check_limit(limit)?;
        let parsed = after
            .map(|text| TurnCursor::parse(text).ok_or(PageError::Cursor(CursorProblem::Bad)))
            .transpose()?;
        let tx = self.conn.unchecked_transaction()?;
        if !known(&tx, session)? {
            return Err(PageError::NotFound(session.into()));
        }
        let head = head_in(&tx)?;
        let from = match &parsed {
            None => 0,
            Some(c) => {
                if c.store != head.store {
                    return Err(PageError::Cursor(CursorProblem::Foreign));
                }
                if c.generation != head.generation {
                    return Err(PageError::Cursor(CursorProblem::Reset));
                }
                if c.check[..8] != tag(session) {
                    return Err(PageError::OtherSession);
                }
                let key: Option<String> = tx
                    .query_row(
                        "SELECT launch_key FROM session_turns \
                         WHERE session_id = ?1 AND turn = ?2",
                        params![session, i(c.turn)],
                        |r| r.get(0),
                    )
                    .optional()?;
                match key {
                    Some(key) if turn_check(session, c.turn, &key) == c.check => c.turn,
                    _ => return Err(PageError::Cursor(CursorProblem::Reset)),
                }
            }
        };
        let mut rows = {
            let mut stmt = tx.prepare(&turns_page())?;
            stmt.query_map(params![session, i(from), bound(limit)], turn_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.finish()?;
        let more = cut(&mut rows, limit);
        let rows: Vec<TurnEntry> = rows
            .into_iter()
            .map(|turn| {
                let cursor = TurnCursor {
                    store: head.store.clone(),
                    generation: head.generation,
                    turn: turn.turn,
                    check: turn_check(session, turn.turn, &turn.launch_key),
                }
                .encode();
                TurnEntry { turn, cursor }
            })
            .collect();
        // An empty page gives back where it was read from, spelled as
        // this store spells it.
        let cursor = match rows.last() {
            Some(last) => Some(last.cursor.clone()),
            None => parsed.as_ref().map(TurnCursor::encode),
        };
        Ok(Page { rows, cursor, more })
    }

    /// `session`'s transitions after `after` (from its first when none),
    /// at most `limit` (1 to [`MAX_PAGE`]), oldest first, read in one
    /// snapshot through the log's session index (or a bounded read-only
    /// window when a pre-index store is opened read-only).
    pub fn session_events_page(
        &self,
        session: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Page<EventRow>, PageError> {
        check_limit(limit)?;
        let parsed = after
            .map(|text| {
                Cursor::parse(text)
                    .filter(|c| c.encode() == text)
                    .ok_or(PageError::Cursor(CursorProblem::Bad))
            })
            .transpose()?;
        let tx = self.conn.unchecked_transaction()?;
        if !known(&tx, session)? {
            return Err(PageError::NotFound(session.into()));
        }
        let head = head_in(&tx)?;
        let indexed = has_events_index(&tx)?;
        let mut budget = UNINDEXED_SCAN_LIMIT;
        let min_interest_seq = parsed.as_ref().map_or(1, |c| c.seq);
        let mut spans = if indexed {
            imported_spans_indexed(&tx, head.seq)?
        } else {
            imported_spans_unindexed(&tx, min_interest_seq, head.seq, &mut budget)?
        };
        let from = match &parsed {
            None => 0,
            Some(c) => {
                check_cursor(&tx, c, &head)?;
                let (hash, text): (String, String) = tx.query_row(
                    "SELECT hash, record FROM log WHERE seq = ?1",
                    [i(c.seq)],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let record = parse_verified(c.seq, &hash, &text)?;
                if span_containing(&spans, c.seq).is_some() {
                    return Err(PageError::NotAnEvent);
                }
                if record.kind != TRANSITION {
                    return Err(PageError::NotAnEvent);
                }
                if record.body.get("session").and_then(Value::as_str) != Some(session) {
                    return Err(PageError::OtherSession);
                }
                c.seq
            }
        };
        let mut rows = Vec::new();
        let want = limit + 1;
        if indexed {
            let mut after_seq = advance_past_imported(&spans, from);
            let mut stmt = tx.prepare(EVENTS_PAGE)?;
            while rows.len() < want {
                let need = i64::try_from(want - rows.len()).unwrap_or(i64::MAX);
                let mut found = stmt.query(params![session, i(after_seq), need])?;
                let mut jumped = false;
                let mut got_any = false;
                while let Some(row) = found.next()? {
                    got_any = true;
                    let seq_i: i64 = row.get(0)?;
                    let seq = u64::try_from(seq_i).map_err(|_| invalid("negative log seq"))?;
                    if let Some((_, end)) = span_containing(&spans, seq) {
                        after_seq = advance_past_imported(&spans, end);
                        jumped = true;
                        break;
                    }
                    let hash: String = row.get(1)?;
                    let text: String = row.get(2)?;
                    let record = parse_verified(seq, &hash, &text)?;
                    if record.kind != TRANSITION {
                        return Err(invalid("record differs from its index").into());
                    }
                    rows.push(event_row(record, hash, &head)?);
                    after_seq = seq;
                }
                if !jumped || !got_any {
                    break;
                }
            }
        } else if from < head.seq {
            let window_end = from.saturating_add(budget).min(head.seq);
            if window_end > from {
                let mut stmt = tx.prepare(EVENTS_PAGE_UNINDEXED)?;
                let mut found = stmt.query(params![session, i(from), i(window_end)])?;
                while let Some(row) = found.next()? {
                    let seq_i: i64 = row.get(0)?;
                    let seq = u64::try_from(seq_i).map_err(|_| invalid("negative log seq"))?;
                    if span_containing(&spans, seq).is_some() {
                        continue;
                    }
                    let hash: String = row.get(1)?;
                    let text: String = row.get(2)?;
                    let record = parse_verified(seq, &hash, &text)?;
                    if record.kind == IMPORT_KIND {
                        if let Some(span) = import_span_of(&record, head.seq)? {
                            insert_span(&mut spans, span);
                        }
                        continue;
                    }
                    if record.kind != TRANSITION {
                        return Err(invalid("record differs from its index").into());
                    }
                    rows.push(event_row(record, hash, &head)?);
                    if rows.len() >= want {
                        break;
                    }
                }
            }
            if rows.len() < want && window_end < head.seq {
                let scanned = UNINDEXED_SCAN_LIMIT
                    .saturating_sub(budget)
                    .saturating_add(window_end.saturating_sub(from));
                return Err(PageError::IndexRequired {
                    scanned,
                    remaining: head.seq - window_end,
                });
            }
        }
        tx.finish()?;
        let more = cut(&mut rows, limit);
        let cursor = match rows.last() {
            Some(last) => Some(last.cursor.clone()),
            None => parsed.as_ref().map(Cursor::encode),
        };
        Ok(Page { rows, cursor, more })
    }
}

#[cfg(test)]
mod tests;
