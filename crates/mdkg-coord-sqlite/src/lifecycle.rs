//! Supervisor lifecycle records on the coordinator's log. Each transition a
//! supervisor makes is one `supervisor.lifecycle` record, so the event
//! stream carries it as `mdkg.supervisor.<kind>` ([`crate::events`]) and
//! `agents events` reads the same rows ([`read`]): one log, no second copy.
//! The body is the supervisor's own (its `event` names the kind); this
//! module stores and finds it.
//!
//! - An append ([`append`]) is one short write on a connection of its own.
//!   It waits at most [`APPEND_WAIT`] for the write lock, so a busy store
//!   costs a supervisor that long and the transition goes unrecorded,
//!   never a stalled turn. It never upgrades or repairs a store; a store
//!   not there yet is created as any first coordination write creates it.
//!   It rings the store's watchers (`msg watch`, `agents events`), not the
//!   mail waiters, whose mail it doesn't change.
//! - A read ([`read`]) takes the rows after a cursor through the partial
//!   index on the kind, checks each row's seal, and replays nothing. Its
//!   cursor is the event stream's own (`c1.<store>.<generation>.<seq>.<hash>`):
//!   one from another store, or from before a restore, reads as a reset,
//!   from the start.

use std::path::Path;
use std::time::Duration;

use mdkg_format::time::parse_rfc3339_ms;
use mdkg_log::record::Record;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde_json::{Map, Value};

use crate::StoreError;
use crate::events::{Cursor, CursorProblem, ReadError, check_cursor, head_in, invalid, short_hash};

/// The records' kind on the log.
pub const KIND: &str = "supervisor.lifecycle";

/// The longest an append waits for another writer.
pub const APPEND_WAIT: Duration = Duration::from_secs(1);

/// The most rows one read returns.
pub const MAX_PAGE: usize = 1000;

/// The transition's kind in `body` (its `event`), when it reads as one:
/// lowercase letters and `_`.
pub fn event_kind(body: &Map<String, Value>) -> Option<&str> {
    body.get("event").and_then(Value::as_str).filter(|k| {
        !k.is_empty() && k.len() <= 64 && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    })
}

/// The stream name for a suffix validated by [`event_kind`].
pub(crate) fn stream_event_type(suffix: &str) -> String {
    use mdkg_format::event_type as kind;

    let name = match suffix {
        "started" => kind::SUPERVISOR_STARTED,
        "idle" => kind::SUPERVISOR_IDLE,
        "turn_started" => kind::SUPERVISOR_TURN_STARTED,
        "turn_ended" => kind::SUPERVISOR_TURN_ENDED,
        "refused" => kind::SUPERVISOR_REFUSED,
        "faulted" => kind::SUPERVISOR_FAULTED,
        "draining" => kind::SUPERVISOR_DRAINING,
        "exited" => kind::SUPERVISOR_EXITED,
        "stopped" => kind::SUPERVISOR_STOPPED,
        "vanished" => kind::SUPERVISOR_VANISHED,
        "retry_scheduled" => kind::SUPERVISOR_RETRY_SCHEDULED,
        "needs_person" => kind::SUPERVISOR_NEEDS_PERSON,
        "sync_waited" => kind::SUPERVISOR_SYNC_WAITED,
        "sync_failed" => kind::SUPERVISOR_SYNC_FAILED,
        other => return format!("{}{other}", kind::SUPERVISOR_PREFIX),
    };
    name.into()
}

/// Appends one transition to the store at `store`, about `subject`, and
/// returns its seq. `body` is built once the write lock is held, and not
/// at all when the store stays busy past [`APPEND_WAIT`]. The record names
/// the actor this thread's or process's records name
/// ([`crate::log::set_record_actor`]). A body whose `event` doesn't read
/// as a kind ([`event_kind`]) is refused.
pub fn append(
    store: &Path,
    subject: Vec<String>,
    body: impl FnOnce() -> Map<String, Value>,
) -> Result<u64, StoreError> {
    crate::managed::fence(store)?;
    crate::store::may_write()?;
    if !crate::store::store_file_present(store)? {
        crate::Store::open(store, crate::DEFAULT_TTL_MS)?;
    }
    let mut conn = Connection::open_with_flags(
        store,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(APPEND_WAIT)?;
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    crate::store::durable_settings(&conn)?;
    // The store's own connections checkpoint; this one only appends.
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::store::check_mail_schema(&tx)?;
    // Built under the write lock, so whatever it numbers (a revision)
    // follows the log's order with no lock of the caller's own.
    let body = body();
    if event_kind(&body).is_none() {
        return Err(invalid("a supervisor transition names no kind"));
    }
    let actor = crate::log::actor_or(None);
    let (seq, _) = crate::log::append(&tx, &actor, KIND, subject, body)?;
    tx.commit()?;
    // No hooks on this connection: ring by hand, the watchers only.
    crate::wake::ring_mailboxes(store, std::iter::empty::<&str>());
    Ok(seq)
}

/// One transition as the log holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// Its place in the log.
    pub seq: u64,
    /// When it was recorded, in ms since the epoch.
    pub at_ms: u64,
    /// Who recorded it.
    pub actor: String,
    /// The stream's cursor at it.
    pub cursor: String,
    /// What the supervisor recorded.
    pub body: Map<String, Value>,
}

/// One read of the transitions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Page {
    /// Transitions after the cursor, oldest first.
    pub rows: Vec<Row>,
    /// Where to read on from; none while there's no store.
    pub cursor: Option<String>,
    /// The cursor named another store, or one from before a restore: the
    /// rows are read from the start.
    pub reset: bool,
    /// More rows follow this page.
    pub more: bool,
}

/// The transitions after `after` (from the start when none), at most
/// `limit` of them (1 to [`MAX_PAGE`]). Read-only: a store that isn't there
/// reads as none recorded. A cursor that isn't one is refused
/// ([`CursorProblem::Bad`]).
pub fn read(store: &Path, after: Option<&str>, limit: usize) -> Result<Page, ReadError> {
    let limit = limit.clamp(1, MAX_PAGE);
    let parsed = after
        .map(|text| {
            Cursor::parse(text).ok_or_else(|| ReadError::Cursor {
                problem: CursorProblem::Bad,
                head: String::new(),
            })
        })
        .transpose()?;
    let page = crate::Store::with_read_only_snapshot(store, |s| {
        Ok(read_page(&s.conn, parsed.as_ref(), limit))
    })?;
    page.unwrap_or_else(|| {
        Ok(Page {
            reset: parsed.is_some(),
            ..Page::default()
        })
    })
}

fn read_page(conn: &Connection, parsed: Option<&Cursor>, limit: usize) -> Result<Page, ReadError> {
    let tx = conn.unchecked_transaction()?;
    let head = head_in(&tx)?;
    let (from, reset) = match parsed {
        None => (0, false),
        Some(cursor) => match check_cursor(&tx, cursor, &head) {
            Ok(()) => (cursor.seq, false),
            Err(ReadError::Cursor {
                problem: CursorProblem::Reset | CursorProblem::Foreign,
                ..
            }) => (0, true),
            Err(e) => return Err(e),
        },
    };
    let mut rows = Vec::new();
    let mut more = false;
    {
        // The partial index's own condition, so the read takes the index.
        let mut stmt = tx.prepare(
            "SELECT seq, hash, record FROM log \
             WHERE seq > ?1 AND instr(record, '\"supervisor.lifecycle\"') > 0 ORDER BY seq",
        )?;
        let mut found = stmt.query([i64::try_from(from).unwrap_or(i64::MAX)])?;
        while let Some(row) = found.next()? {
            let seq: i64 = row.get(0)?;
            let hash: String = row.get(1)?;
            let text: String = row.get(2)?;
            let (record, sealed) =
                Record::parse(&text).map_err(|e| StoreError::Log(e.to_string()))?;
            if record.seq != seq as u64 || hash != sealed {
                return Err(invalid("record differs from its index").into());
            }
            // The condition also matches a record that only quotes the kind.
            if record.kind != KIND {
                continue;
            }
            if rows.len() == limit {
                more = true;
                break;
            }
            rows.push(Row {
                seq: record.seq,
                at_ms: parse_rfc3339_ms(&record.ts).unwrap_or_default(),
                actor: record.actor,
                cursor: Cursor {
                    seq: record.seq,
                    hash: short_hash(&hash)?,
                    ..head.clone()
                }
                .encode(),
                body: record.body,
            });
        }
    }
    tx.finish()?;
    // With nothing more, read on from the head: what follows the last row
    // up to it holds no transition.
    let cursor = match rows.last() {
        Some(last) if more => last.cursor.clone(),
        _ => head.encode(),
    };
    Ok(Page {
        rows,
        cursor: Some(cursor),
        reset,
        more,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A folder of its own, removed after.
    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mdkg-lifecycle-{}-{}-{n}",
                std::process::id(),
                uuid_ish()
            ));
            std::fs::create_dir(&dir).expect("temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn uuid_ish() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    }

    fn store() -> (Scratch, std::path::PathBuf) {
        let dir = Scratch::new();
        let path = dir.path().join("coord.sqlite");
        crate::Store::open(&path, 60_000).expect("store");
        (dir, path)
    }

    fn body(event: &str, agent: Option<&str>) -> Map<String, Value> {
        let mut body = json!({"event": event, "supervisor_id": "s1"});
        if let Some(agent) = agent {
            body["agent"] = agent.into();
        }
        body.as_object().cloned().expect("object")
    }

    fn kinds(page: &Page) -> Vec<String> {
        page.rows
            .iter()
            .map(|r| r.body["event"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[test]
    fn transitions_read_back_in_order_from_a_cursor_and_skip_other_records() {
        let (_dir, path) = store();
        append(&path, vec![], move || body("started", None)).expect("append");
        // Another record between, quoting the kind in its body.
        {
            let conn = Connection::open(&path).expect("conn");
            let tx = conn.unchecked_transaction().expect("tx");
            let mut other = Map::new();
            other.insert("note".into(), KIND.into());
            other.insert("event".into(), "started".into());
            crate::log::append(&tx, "launcher", "other.kind", vec![], other).expect("other");
            tx.commit().expect("commit");
        }
        append(&path, vec![], move || body("idle", Some("w1"))).expect("append");
        append(&path, vec![], move || body("turn_started", Some("w1"))).expect("append");

        let all = read(&path, None, 100).expect("read");
        assert_eq!(kinds(&all), ["started", "idle", "turn_started"]);
        assert!(!all.more && !all.reset);
        assert!(all.rows.windows(2).all(|w| w[0].seq < w[1].seq));
        assert!(all.rows.iter().all(|r| r.at_ms > 0 && !r.actor.is_empty()));

        let first = read(&path, None, 1).expect("read");
        assert_eq!(kinds(&first), ["started"]);
        assert!(first.more);
        assert_eq!(first.cursor.as_deref(), Some(first.rows[0].cursor.as_str()));
        let rest = read(&path, first.cursor.as_deref(), 100).expect("read");
        assert_eq!(kinds(&rest), ["idle", "turn_started"]);

        // Past the last one, nothing, and the cursor holds.
        let none = read(&path, all.cursor.as_deref(), 100).expect("read");
        assert!(none.rows.is_empty() && !none.reset && !none.more);
        assert_eq!(none.cursor, all.cursor);
    }

    #[test]
    fn a_cursor_from_another_store_reads_as_a_reset_and_a_bad_one_is_refused() {
        let (_dir, path) = store();
        let (_other_dir, other) = store();
        append(&path, vec![], move || body("started", None)).expect("append");
        append(&other, vec![], move || body("stopped", None)).expect("append");
        let foreign = read(&other, None, 10)
            .expect("read")
            .cursor
            .expect("cursor");
        let page = read(&path, Some(&foreign), 10).expect("read");
        assert!(page.reset);
        assert_eq!(kinds(&page), ["started"]);
        let bad = read(&path, Some("nope"), 10).unwrap_err();
        assert!(matches!(
            bad,
            ReadError::Cursor {
                problem: CursorProblem::Bad,
                ..
            }
        ));
    }

    #[test]
    fn no_store_reads_as_nothing_recorded() {
        let dir = Scratch::new();
        let page = read(&dir.path().join("coord.sqlite"), None, 10).expect("read");
        assert_eq!(page, Page::default());
    }

    #[test]
    fn an_append_to_a_busy_store_gives_up_after_its_wait() {
        let (_dir, path) = store();
        let mut holder = Connection::open(&path).expect("conn");
        let tx = holder
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("hold the write lock");
        let started = std::time::Instant::now();
        let err = append(&path, vec![], move || body("idle", Some("w1"))).unwrap_err();
        let waited = started.elapsed();
        assert!(matches!(err, StoreError::Sqlite(_)), "{err:?}");
        assert!(waited >= APPEND_WAIT, "{waited:?}");
        assert!(waited < APPEND_WAIT * 5, "{waited:?}");
        drop(tx);
        append(&path, vec![], move || body("idle", Some("w1"))).expect("then it lands");
    }

    #[test]
    fn a_body_with_no_kind_is_refused() {
        let (_dir, path) = store();
        let mut body = body("started", None);
        body.insert("event".into(), "Not A Kind".into());
        assert!(append(&path, vec![], move || body).is_err());
        assert!(read(&path, None, 10).expect("read").rows.is_empty());
    }

    #[test]
    fn reads_take_the_partial_index() {
        let (_dir, path) = store();
        let conn = Connection::open(&path).expect("conn");
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT seq, hash, record FROM log \
                 WHERE seq > ?1 AND instr(record, '\"supervisor.lifecycle\"') > 0 ORDER BY seq",
            )
            .expect("plan")
            .query_map([0], |r| r.get::<_, String>(3))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("plan rows");
        assert!(
            plan.iter()
                .any(|p| p.contains("USING INDEX log_supervisor_lifecycle_by_seq")),
            "{plan:?}"
        );
    }

    #[test]
    fn the_event_stream_carries_known_and_new_supervisor_events() {
        let (_dir, path) = store();
        let mut started = body("turn_ended", Some("w1"));
        started.insert("turn".into(), 3.into());
        append(&path, vec![], move || started).expect("append");
        let mut reader = crate::events::Reader::open(&path, "g", Some("start")).expect("reader");
        let page = reader.poll(1000).expect("poll");
        let event = page
            .events
            .iter()
            .find(|e| e.kind.starts_with("mdkg.supervisor."))
            .expect("a supervisor event");
        assert_eq!(event.kind, "mdkg.supervisor.turn_ended");
        assert_eq!(event.subjects, ["/v1/supervisors/s1", "/v1/agents/w1"]);
        assert_eq!(event.data["turn"], 3);
        assert_eq!(event.data["agent"], "w1");
        // The same row, at the same cursor, on both reads.
        let row = &read(&path, None, 10).expect("read").rows[0];
        assert_eq!(row.cursor, event.cursor);

        append(&path, vec![], || body("future_transition", Some("w1"))).expect("append");
        let page = reader.poll(1000).expect("poll");
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].kind, "mdkg.supervisor.future_transition");
        assert_eq!(page.events[0].data["event"], "future_transition");
    }
}
