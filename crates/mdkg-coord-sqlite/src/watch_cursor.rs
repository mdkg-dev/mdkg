//! Named watch cursors: how far a mail watch has got, kept in the store so
//! a watch that stops and is armed again resumes where it was, and mail
//! that arrived while it was down is still delivered.
//!
//! - A cursor is named by the actor watching, what the watch selects (its
//!   mailboxes and filters, as one key its caller makes) and a name the
//!   watcher picks, and holds a message number: the watch has handled
//!   every message it selects up to it. A key selects the same mail for
//!   its whole life (one mailbox and fixed filters), so a number the
//!   watcher hands back always counts that key's mail. Two watches
//!   selecting different mail never share a position, so neither can
//!   move past mail only the other has handled.
//! - The watcher moves it by saying how far it got. A cursor moved only
//!   when a page is returned would lose that page to a watcher that stops
//!   before handling it; one moved on the next arm can only show a page
//!   again.
//! - Message numbers only grow, in commit order, so a read after a
//!   position sees every message that commits after it: none is skipped
//!   between the read and the next one.
//! - The table is made by the first cursor written (`CREATE TABLE IF NOT
//!   EXISTS`), with no schema change: a store with no table has no cursor.
//! - An event watch (the API event stream) keeps its position in the same
//!   table, by the same write: the log record it got to. Its key's
//!   selection starts with [`EVENT_KEY`], which no mail selection does,
//!   so the two kinds never share a position. (The kind can't be a key
//!   column of its own: the table's primary key can't change in stores
//!   that already have it without rebuilding it.) The cursor table is in
//!   the store it counts, so a restore or a replacement brings its
//!   positions with it, and a kept record number always counts that
//!   store's log: the full event cursor is made again from the log at
//!   each arm. A cursor is checked against the log when it's kept, and a
//!   new event watch keeps the head it starts from, so an event that
//!   lands before its first kept position is still read after a restart.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::store::{Store, StoreError};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS watch_cursors (
    actor TEXT NOT NULL,
    selection TEXT NOT NULL,
    name TEXT NOT NULL,
    position INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (actor, selection, name)
) WITHOUT ROWID;
";

/// The start of every event watch's selection key: a mail watch's key is
/// a JSON array, so it never starts with it.
pub const EVENT_KEY: &str = "events ";

/// What [`Store::arm_event_watch`] and [`Store::keep_event_watch`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventArmed {
    /// The watch resumes just after this event cursor (an arm), or the
    /// cursor is kept (a keep).
    After(String),
    /// The cursor isn't one this store's log can resume after (`problem`),
    /// so nothing was written; `head` is the log's head now.
    Refused {
        problem: crate::events::CursorProblem,
        head: String,
    },
}

/// What [`Store::arm_watch`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Armed {
    /// The watch resumes after this message number.
    After(u64),
    /// The position given is past the newest message, `newest`, so it
    /// would skip mail not sent yet: nothing was written.
    Ahead { newest: u64 },
}

fn has_table(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'watch_cursors'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn sql(n: u64) -> Result<i64, StoreError> {
    i64::try_from(n).map_err(|_| StoreError::Log(format!("position {n} is out of range")))
}

fn kept(
    conn: &Connection,
    actor: &str,
    selection: &str,
    name: &str,
) -> Result<Option<u64>, StoreError> {
    if !has_table(conn)? {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT position FROM watch_cursors WHERE actor = ?1 AND selection = ?2 AND name = ?3",
            params![actor, selection, name],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .map(|p| u64::try_from(p).unwrap_or(0)))
}

/// Keeps `position` for the watch `name` of `actor` for `selection`, in
/// the caller's write transaction: the one write both kinds of watch make.
fn put(
    tx: &Connection,
    actor: &str,
    selection: &str,
    name: &str,
    position: u64,
    now_ms: u64,
) -> Result<(), StoreError> {
    tx.execute_batch(SCHEMA)?;
    tx.execute(
        "INSERT INTO watch_cursors (actor, selection, name, position, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (actor, selection, name) DO UPDATE SET
             position = excluded.position, updated_ms = excluded.updated_ms",
        params![actor, selection, name, sql(position)?, sql(now_ms)?],
    )?;
    Ok(())
}

fn event_key(selection: &str) -> String {
    format!("{EVENT_KEY}{selection}")
}

/// The event cursor of the log record `seq`, made from the log as it is
/// now (`head`); refused when the log has no such record.
fn event_cursor(
    conn: &Connection,
    seq: u64,
    head: &crate::events::Cursor,
) -> Result<EventArmed, StoreError> {
    let refused = || EventArmed::Refused {
        problem: crate::events::CursorProblem::Reset,
        head: head.encode(),
    };
    if seq == 0 || seq > head.seq {
        return Ok(refused());
    }
    let hash: Option<String> = conn
        .query_row("SELECT hash FROM log WHERE seq = ?1", [sql(seq)?], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(hash) = hash else {
        return Ok(refused());
    };
    Ok(EventArmed::After(
        crate::events::Cursor {
            seq,
            hash: crate::events::short_hash(&hash)?,
            ..head.clone()
        }
        .encode(),
    ))
}

impl Store {
    /// The position the cursor `name` of `actor`'s watch of `selection`
    /// holds, or `None` when none was written.
    pub fn watch_position(
        &self,
        actor: &str,
        selection: &str,
        name: &str,
    ) -> Result<Option<u64>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let position = kept(&tx, actor, selection, name)?;
        tx.finish()?;
        Ok(position)
    }

    /// Arms the watch `name` of `actor` for `selection` and says where it
    /// resumes: after `after`, how far the watcher got, which is kept
    /// first (no newer than the newest message, checked in the same write
    /// transaction); else after the kept position, or from the start.
    /// Moving it back is allowed. A key selects the same mail for as long
    /// as it lives (its caller makes it so), so a position kept under it
    /// only counts mail it selects. Nothing is written without `after`.
    /// The commit delivers no mail, so it rings no mailbox's waiters.
    pub fn arm_watch(
        &mut self,
        actor: &str,
        selection: &str,
        name: &str,
        after: Option<u64>,
        now_ms: u64,
    ) -> Result<Armed, StoreError> {
        let Some(after) = after else {
            return Ok(Armed::After(
                self.watch_position(actor, selection, name)?.unwrap_or(0),
            ));
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let newest: i64 =
            tx.query_row("SELECT COALESCE(MAX(seq), 0) FROM msg_messages", [], |r| {
                r.get(0)
            })?;
        let newest = u64::try_from(newest).unwrap_or(0);
        if after > newest {
            tx.finish()?;
            return Ok(Armed::Ahead { newest });
        }
        put(&tx, actor, selection, name, after, now_ms)?;
        tx.commit()?;
        Ok(Armed::After(after))
    }

    /// Where the event watch `name` of `actor` for `selection` resumes,
    /// without writing: after the cursor it keeps, or `None` when none was
    /// written.
    pub fn event_watch_position(
        &self,
        actor: &str,
        selection: &str,
        name: &str,
    ) -> Result<Option<EventArmed>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let armed = match kept(&tx, actor, &event_key(selection), name)? {
            Some(seq) => Some(event_cursor(&tx, seq, &crate::events::head_in(&tx)?)?),
            None => None,
        };
        tx.finish()?;
        Ok(armed)
    }

    /// Arms the event watch `name` of `actor` for `selection` and says
    /// where it resumes: after the log record it keeps, or, for a watch
    /// with none, after the log's head now, which is kept in the same
    /// write transaction.
    pub fn arm_event_watch(
        &mut self,
        actor: &str,
        selection: &str,
        name: &str,
        now_ms: u64,
    ) -> Result<EventArmed, StoreError> {
        let key = event_key(selection);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let head = crate::events::head_in(&tx)?;
        if let Some(seq) = kept(&tx, actor, &key, name)? {
            let armed = event_cursor(&tx, seq, &head)?;
            tx.finish()?;
            return Ok(armed);
        }
        put(&tx, actor, &key, name, head.seq, now_ms)?;
        tx.commit()?;
        Ok(EventArmed::After(head.encode()))
    }

    /// Keeps `cursor` as how far the event watch `name` of `actor` for
    /// `selection` got, once it's checked against the log in the same write
    /// transaction: a cursor of another store, of a history restored or
    /// replaced since, or past the head is refused and nothing is written.
    /// Moving it back is allowed. The write adds no log record, so it
    /// makes no event for a watch to read.
    pub fn keep_event_watch(
        &mut self,
        actor: &str,
        selection: &str,
        name: &str,
        cursor: &str,
        now_ms: u64,
    ) -> Result<EventArmed, StoreError> {
        use crate::events::{CursorProblem, ReadError};
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let head = crate::events::head_in(&tx)?;
        let checked = match crate::events::Cursor::parse(cursor) {
            None => Err(ReadError::Cursor {
                problem: CursorProblem::Bad,
                head: head.encode(),
            }),
            Some(parsed) => crate::events::check_cursor(&tx, &parsed, &head).map(|()| parsed.seq),
        };
        let seq = match checked {
            Ok(seq) => seq,
            Err(ReadError::Cursor { problem, head }) => {
                tx.finish()?;
                return Ok(EventArmed::Refused { problem, head });
            }
            Err(ReadError::Store(e)) => return Err(e),
        };
        put(&tx, actor, &event_key(selection), name, seq, now_ms)?;
        tx.commit()?;
        Ok(EventArmed::After(cursor.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::mail::{Outgoing, Retention, To};
    use crate::store::Upgrade;
    use serde_json::json;

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("mdkg-watch-cursor-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn store(&self) -> Store {
            Store::open_with(&self.0.join("coord.sqlite"), 1_000, Upgrade::Allow).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn send(store: &mut Store, id: &str, to: &str) -> u64 {
        let out = Outgoing {
            message_id: id.into(),
            context_id: None,
            kind: "note".into(),
            sender: "b".into(),
            via: None,
            sender_mailboxes: vec!["b".into()],
            to: To::Mailboxes(vec![to.into()]),
            reference_ids: vec![],
            parts: json!([{"kind": "text", "text": "hello"}]),
            retention: Retention::PurgeOnAck,
            human_hold_days: 2,
            now_ms: 1,
        };
        store.send(&out).unwrap().0.seq
    }

    #[test]
    fn an_arm_keeps_how_far_the_watch_got_and_names_keep_apart() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let one = send(&mut store, "m1", "a");
        let two = send(&mut store, "m2", "a");
        // A new watch starts from the start, and an arm without `after`
        // writes nothing.
        assert_eq!(
            store.arm_watch("a", "s", "w", None, 5).unwrap(),
            Armed::After(0)
        );
        assert_eq!(store.watch_position("a", "s", "w").unwrap(), None);
        assert_eq!(
            store.arm_watch("a", "s", "w", Some(two), 6).unwrap(),
            Armed::After(two)
        );
        assert_eq!(
            store.arm_watch("a", "s", "v", Some(one), 6).unwrap(),
            Armed::After(one)
        );
        assert_eq!(store.watch_position("a", "s", "w").unwrap(), Some(two));
        assert_eq!(store.watch_position("a", "s", "v").unwrap(), Some(one));
        assert_eq!(store.watch_position("a", "t", "w").unwrap(), None);
        assert_eq!(store.watch_position("c", "s", "w").unwrap(), None);
        // Without `after` the kept position stands; back is allowed too.
        assert_eq!(
            store.arm_watch("a", "s", "w", None, 7).unwrap(),
            Armed::After(two)
        );
        store.arm_watch("a", "s", "w", Some(one), 8).unwrap();
        assert_eq!(store.watch_position("a", "s", "w").unwrap(), Some(one));
    }

    #[test]
    fn a_position_past_the_newest_message_is_refused_and_writes_nothing() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        assert_eq!(
            store.arm_watch("a", "s", "w", Some(1), 5).unwrap(),
            Armed::Ahead { newest: 0 }
        );
        assert!(!has_table(&store.conn).unwrap());
        let one = send(&mut store, "m1", "a");
        assert_eq!(
            store.arm_watch("a", "s", "w", Some(one + 1), 5).unwrap(),
            Armed::Ahead { newest: one }
        );
        assert_eq!(store.watch_position("a", "s", "w").unwrap(), None);
    }

    fn head(store: &Store) -> crate::events::Cursor {
        crate::events::head_in(&store.conn).unwrap()
    }

    fn after(armed: EventArmed) -> String {
        match armed {
            EventArmed::After(cursor) => cursor,
            refused => panic!("{refused:?}"),
        }
    }

    #[test]
    fn a_new_event_watch_keeps_the_head_it_starts_from() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let start = head(&store).encode();
        assert_eq!(store.event_watch_position("a", "s", "w").unwrap(), None);
        assert_eq!(
            after(store.arm_event_watch("a", "s", "w", 5).unwrap()),
            start
        );
        assert_eq!(
            store.event_watch_position("a", "s", "w").unwrap(),
            Some(EventArmed::After(start.clone()))
        );
        // Arming again resumes from the kept cursor, not the head now.
        send(&mut store, "m1", "a");
        assert_ne!(head(&store).encode(), start);
        assert_eq!(
            after(store.arm_event_watch("a", "s", "w", 6).unwrap()),
            start
        );
        // Names, actors and selections keep apart, and so do the two kinds
        // of watch with the same selection text.
        assert_eq!(store.event_watch_position("a", "t", "w").unwrap(), None);
        assert_eq!(store.event_watch_position("c", "s", "w").unwrap(), None);
        assert_eq!(store.event_watch_position("a", "s", "v").unwrap(), None);
        assert_eq!(store.watch_position("a", "s", "w").unwrap(), None);
        store.arm_watch("a", "s", "w", Some(1), 7).unwrap();
        assert_eq!(
            after(store.arm_event_watch("a", "s", "w", 8).unwrap()),
            start
        );
    }

    #[test]
    fn an_event_cursor_is_kept_only_when_the_log_can_resume_after_it() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let start = head(&store);
        send(&mut store, "m1", "a");
        let now = head(&store);
        assert_eq!(
            after(
                store
                    .keep_event_watch("a", "s", "w", &now.encode(), 5)
                    .unwrap()
            ),
            now.encode()
        );
        // Back is allowed.
        store
            .keep_event_watch("a", "s", "w", &start.encode(), 6)
            .unwrap();
        assert_eq!(
            store.event_watch_position("a", "s", "w").unwrap(),
            Some(EventArmed::After(start.encode()))
        );
        let refused = |store: &mut Store, cursor: &str| match store
            .keep_event_watch("a", "s", "w", cursor, 7)
            .unwrap()
        {
            EventArmed::Refused { problem, head } => {
                assert_eq!(head, now.encode());
                problem
            }
            kept => panic!("{cursor} was kept: {kept:?}"),
        };
        use crate::events::CursorProblem;
        assert_eq!(refused(&mut store, "not a cursor"), CursorProblem::Bad);
        let ahead = crate::events::Cursor {
            seq: now.seq + 1,
            ..now.clone()
        };
        assert_eq!(refused(&mut store, &ahead.encode()), CursorProblem::Reset);
        let other_hash = crate::events::Cursor {
            hash: "0".repeat(16),
            ..now.clone()
        };
        assert_eq!(
            refused(&mut store, &other_hash.encode()),
            CursorProblem::Reset
        );
        let foreign = crate::events::Cursor {
            store: "f".repeat(32),
            ..now.clone()
        };
        assert_eq!(
            refused(&mut store, &foreign.encode()),
            CursorProblem::Foreign
        );
        // None of them moved the kept one.
        assert_eq!(
            store.event_watch_position("a", "s", "w").unwrap(),
            Some(EventArmed::After(start.encode()))
        );
    }

    #[test]
    fn a_kept_record_the_log_no_longer_has_is_refused_with_the_head() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        store.arm_event_watch("a", "s", "w", 5).unwrap();
        store
            .conn
            .execute("UPDATE watch_cursors SET position = 1000000", [])
            .unwrap();
        let refused = EventArmed::Refused {
            problem: crate::events::CursorProblem::Reset,
            head: head(&store).encode(),
        };
        assert_eq!(store.arm_event_watch("a", "s", "w", 6).unwrap(), refused);
        assert_eq!(
            store.event_watch_position("a", "s", "w").unwrap(),
            Some(refused)
        );
    }

    #[test]
    fn a_cursor_outlives_its_store_handle() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let one = send(&mut store, "m1", "a");
        store.arm_watch("a", "s", "w", Some(one), 5).unwrap();
        drop(store);
        assert_eq!(
            scratch.store().watch_position("a", "s", "w").unwrap(),
            Some(one)
        );
    }
}
