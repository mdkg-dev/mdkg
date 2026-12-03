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
//!
//! Watch leases (TWOM-U1K): one waiter at a time holds a mailbox's named
//! watch, whatever its filter.
//!
//! - A lease is keyed by mailbox and watch name only, so a second waiter
//!   on the same mailbox and watch is busy in any process, with any
//!   filter, while the first waits. It's written in an immediate
//!   transaction, with the hub's clock read under the write lock, so two
//!   arms never both take it.
//! - Each arm takes it under an arm id its caller mints (a UUIDv7), never
//!   reused, even across a restore of the store. A wait's delivery and
//!   release are fenced by that id and the lease being live: a displaced
//!   arm, or one whose lease lapsed, delivers nothing and releases
//!   nothing, and a cleanup never releases another arm's lease.
//! - The lease names its holder's process (pid and start time, read in
//!   place), and each lease has one owner at a time (TWOM-U1K2): the arm
//!   that holds it while it waits, then, once that arm ends with a page
//!   or a timeout, its holder process between arms (the row's arm becomes
//!   `kept:<arm id>`, its expiry stays the arm's deadline). Only the arm,
//!   by its own id, or the holder's explicit completion
//!   ([`Store::complete_watch_lease`]) releases it; a cancelled or
//!   refused arm releases its own lease as it ends. A kept lease is busy
//!   for every other waiter while its holder is proved alive, and the
//!   holder's next arm resumes it; once the holder is proved gone (no
//!   process, another process on its pid, or an exited one not yet
//!   reaped), the next arm takes it at once. A holder that can't be
//!   proved either way (its start unreadable then or now) keeps it only
//!   to the arm's deadline, as an arm still waiting lapses there.
//! - A delivery is recorded as an attempt of each message it carries
//!   (`watch_attempts`), named `<watch>/<arm id>`: an ack or failure report
//!   names one, and only the attempt that delivered a message counts for
//!   it.
//! - The lease row keeps the watch's filter-independent `prefix`: every
//!   delivery to the mailbox up to it is acked or parked. Each arm
//!   advances it from the deliveries themselves, stopping before the
//!   earliest unresolved one, so an ack whose position update never ran
//!   (a crash) is caught up at the next arm, and an earlier message a
//!   filter didn't match is never passed over. It also keeps the last
//!   arm's selection and whether the watch was ever armed with another
//!   (`mixed`): a mixed watch starts every arm at the prefix and keeps no
//!   position past it, so a cursor one filter earned, carried to another
//!   or retried after a lost reply, never strands an unresolved delivery.
//! - The tables are part of store schema "8" (`store.rs`), so a build that
//!   predates them refuses the store instead of ignoring the leases.

use mdkg_session::seam::classify::Starts;
use mdkg_session::seam::procs::{self, Lookup, ProcessStart, StartToken};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::store::{Store, StoreError};

/// The lease, attempt and park tables' definitions: created by every
/// writing open (`finish_open`), store schema "8".
const LEASE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS watch_leases (
    mailbox TEXT NOT NULL,
    name TEXT NOT NULL,
    arm TEXT NOT NULL,
    holder_pid INTEGER NOT NULL,
    holder_start TEXT,
    expires_ms INTEGER NOT NULL,
    prefix INTEGER NOT NULL,
    selection TEXT NOT NULL,
    mixed INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (mailbox, name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS watch_attempts (
    mailbox TEXT NOT NULL,
    seq INTEGER NOT NULL,
    attempt TEXT NOT NULL,
    delivered_ms INTEGER NOT NULL,
    PRIMARY KEY (mailbox, seq, attempt)
) WITHOUT ROWID;
";

/// How long past its wait's deadline an arm's lease lasts, so an arm that
/// found its page before the deadline can still deliver it; past it, the
/// arm is lapsed and can't finalize. A protocol margin, not a tuning knob:
/// the wait itself never runs longer.
pub const WATCH_ARM_MAX_SECS: u64 = 120;

pub const FINALIZE_GRACE_MS: u64 = 5_000;

/// How a lease's arm column marks it kept by its holder between arms:
/// `kept:<arm id>`. No arm id has a colon, so a kept lease's ended arm is
/// fenced, and a schema-8 build that predates keeping reads it as a lease
/// that lapses at the arm's deadline unless its holder is gone first.
const KEPT: &str = "kept:";

/// Creates the lease and attempt tables and the mail park tables, in a
/// writing open's transaction (`finish_open`): store schema "8".
pub(crate) fn create(tx: &rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(LEASE_SCHEMA)?;
    tx.execute_batch(crate::mail::PARK_SCHEMA)?;
    Ok(())
}

/// The process holding a lease: its pid and, when it can be read in
/// place, its start, so a reused pid isn't taken for it.
#[derive(Debug, Clone)]
pub struct LeaseHolder {
    pub pid: u32,
    pub start: Option<ProcessStart>,
}

impl LeaseHolder {
    /// This process.
    pub fn this_process() -> Self {
        Self {
            pid: std::process::id(),
            start: ProcessStart::current().cloned(),
        }
    }
}

/// What can be proved of the process a lease names, read in place,
/// starting no process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// It runs: its pid has a process that started when it did.
    Alive,
    /// No process has its pid, the one that does started at another time
    /// (a reused pid), or it exited and isn't reaped yet (a zombie).
    Gone,
    /// Neither: its start wasn't recorded, or can't be read now (a
    /// sandbox, another user's process, no boot to compare).
    Unknown,
}

fn holder_state(pid: i64, start: Option<&str>) -> Holder {
    let (Ok(pid), Some(start)) = (u32::try_from(pid), start) else {
        return Holder::Unknown;
    };
    // As `holder_start` keeps it: `{"text": …, "token": StartToken}`.
    let Ok(recorded) = serde_json::from_str::<serde_json::Value>(start) else {
        return Holder::Unknown;
    };
    let (Some(text), Ok(token)) = (
        recorded["text"].as_str(),
        serde_json::from_value::<StartToken>(recorded["token"].clone()),
    ) else {
        return Holder::Unknown;
    };
    // A holder that exited is gone whether or not its parent has reaped
    // it yet: a zombie runs nothing, so it holds nothing.
    if let Lookup::Found(identity) = procs::identity(pid)
        && identity.zombie
    {
        return Holder::Gone;
    }
    match ProcessStart::read(pid) {
        Ok(None) => Holder::Gone,
        Ok(Some(now)) => match now.compare(Some(text), Some(&token)) {
            Some(Starts::Other) => Holder::Gone,
            Some(Starts::Same) => Holder::Alive,
            _ => Holder::Unknown,
        },
        Err(_) => Holder::Unknown,
    }
}

/// A watch's lease row, as the lease writes read it.
struct LeaseRow {
    arm: String,
    pid: i64,
    start: Option<String>,
    expires: u64,
    prefix: u64,
    selection: String,
    mixed: bool,
}

impl LeaseRow {
    fn read(conn: &Connection, mailbox: &str, name: &str) -> Result<Option<Self>, StoreError> {
        let n = |v: i64| u64::try_from(v).unwrap_or(0);
        Ok(conn
            .query_row(
                "SELECT arm, holder_pid, holder_start, expires_ms, prefix, selection, mixed
                 FROM watch_leases WHERE mailbox = ?1 AND name = ?2",
                params![mailbox, name],
                |r| {
                    Ok(Self {
                        arm: r.get(0)?,
                        pid: r.get(1)?,
                        start: r.get(2)?,
                        expires: n(r.get(3)?),
                        prefix: n(r.get(4)?),
                        selection: r.get(5)?,
                        mixed: r.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    /// The peer generation recorded alongside the process start, if any.
    fn owner(&self) -> Option<String> {
        let record: serde_json::Value = serde_json::from_str(self.start.as_deref()?).ok()?;
        record["owner"].as_str().map(str::to_owned)
    }

    fn kept(&self) -> bool {
        self.arm.starts_with(KEPT)
    }

    /// Whether it still holds the watch at `now_ms`: an arm's lease until
    /// its deadline unless its holder is gone; a kept one while its holder
    /// is proved alive, or to the arm's deadline while that can't be
    /// proved either way.
    fn live(&self, now_ms: u64) -> bool {
        match holder_state(self.pid, self.start.as_deref()) {
            Holder::Gone => false,
            Holder::Alive if self.kept() && self.owner().is_none() => true,
            Holder::Alive | Holder::Unknown => self.expires > now_ms,
        }
    }

    /// Whether `holder`, whose start column is `start`, is the process
    /// that keeps it between arms: the same pid and recorded start.
    fn kept_by(&self, holder: &LeaseHolder, start: Option<&str>) -> bool {
        if !self.kept() || self.pid != i64::from(holder.pid) {
            return false;
        }
        let identity = |record: Option<&str>| {
            record
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .and_then(|v| v.get("text").map(|text| (text.clone(), v["token"].clone())))
        };
        identity(self.start.as_deref()) == identity(start)
    }

    fn busy(&self) -> (u64, bool) {
        (self.expires, self.kept())
    }
}

/// How `holder_start` keeps a holder's start: `{"text": …, "token":
/// StartToken}`, or `None` when it couldn't be read.
fn start_column(holder: &LeaseHolder) -> Result<Option<String>, StoreError> {
    Ok(match &holder.start {
        Some(s) => Some(
            serde_json::json!({"text": s.text, "token": serde_json::to_value(&s.token)?})
                .to_string(),
        ),
        None => None,
    })
}

/// The attempt token of the arm `arm` of the watch `name`:
/// `<watch>/<arm id>`, which an ack or a failure report names.
pub fn attempt_token(name: &str, arm: &str) -> String {
    format!("{name}/{arm}")
}

/// The watch name and arm id an attempt token names, the arm id in its
/// one canonical spelling (32 lowercase hex digits), or `None` when it
/// isn't one: `w/ABC…` and `w/abc…` name the same attempt.
pub fn parse_attempt(token: &str) -> Option<(&str, String)> {
    let (name, arm) = token.rsplit_once('/')?;
    let hex = arm.len() == 32 && arm.bytes().all(|b| b.is_ascii_hexdigit());
    if name.is_empty() || name.contains('/') || !hex {
        return None;
    }
    Some((name, arm.to_ascii_lowercase()))
}

/// What [`Store::arm_watch_lease`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseArmed {
    /// The caller holds the watch for its arm; every delivery to the
    /// mailbox up to `prefix` is acked or parked; `mixed` once the watch
    /// has been armed with more than one selection.
    Held { prefix: u64, mixed: bool },
    /// Another waiter's live process holds it until `expires_ms`, or keeps
    /// it between its arms (`kept`, until it completes the watch or its
    /// process is gone): nothing written.
    Busy { expires_ms: u64, kept: bool },
}

/// What [`Store::complete_watch_lease`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseCompleted {
    /// The holder's or matching peer owner's lease is released.
    Released,
    /// No live lease: never taken, released, lapsed, or its holder gone.
    Free,
    /// A live lease exists that the caller cannot complete.
    Busy { expires_ms: u64, kept: bool },
}

/// Whether the attempt `attempt` (canonical) delivered message `seq` to
/// `mailbox`, read in the caller's transaction.
pub(crate) fn delivered_in(
    conn: &Connection,
    mailbox: &str,
    seq: u64,
    attempt: &str,
) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM watch_attempts WHERE mailbox = ?1 AND seq = ?2 AND attempt = ?3",
            params![mailbox, sql(seq)?, attempt],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The prefix of `mailbox`'s deliveries that are all acked or parked,
/// from `from` on: just before the earliest unresolved delivery after it,
/// or the mailbox's newest delivery when none is unresolved; never back.
fn resolved_prefix(conn: &Connection, mailbox: &str, from: u64) -> Result<u64, StoreError> {
    let unresolved = "SELECT MIN(d.seq) FROM msg_deliveries d
         WHERE d.mailbox = ?1 AND d.seq > ?2 AND d.state != 'acked'
           AND NOT EXISTS (SELECT 1 FROM msg_parked p
                           WHERE p.mailbox = d.mailbox AND p.seq = d.seq)";
    let first: Option<i64> =
        conn.query_row(unresolved, params![mailbox, sql(from)?], |r| r.get(0))?;
    let to = match first {
        Some(first) => u64::try_from(first).unwrap_or(0).saturating_sub(1),
        None => {
            let newest: Option<i64> = conn.query_row(
                "SELECT MAX(seq) FROM msg_deliveries WHERE mailbox = ?1",
                params![mailbox],
                |r| r.get(0),
            )?;
            newest.map_or(0, |n| u64::try_from(n).unwrap_or(0))
        }
    };
    Ok(to.max(from))
}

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

#[derive(Debug, PartialEq, Eq)]
pub enum WatchArmed {
    Held { after: u64, displaced: bool },
    Busy { expires_ms: u64, kept: bool },
    Ahead { newest: u64 },
}

#[allow(clippy::too_many_arguments)]
fn take_lease(
    tx: &Connection,
    mailbox: &str,
    name: &str,
    arm: &str,
    holder: &LeaseHolder,
    selection: &str,
    for_ms: u64,
    now_ms: u64,
    peer_owner: Option<&str>,
) -> Result<(LeaseArmed, bool), StoreError> {
    let start = match peer_owner {
        Some(owner) => {
            let mut record = match start_column(holder)? {
                Some(s) => serde_json::from_str(&s)?,
                None => serde_json::json!({}),
            };
            record["owner"] = owner.into();
            Some(record.to_string())
        }
        None => start_column(holder)?,
    };
    let mut displaced = false;
    let (prefix, mixed) = match LeaseRow::read(tx, mailbox, name)? {
        None => (0, false),
        Some(row) => {
            if row.live(now_ms) {
                let owner = row.owner();
                if owner.as_deref() != peer_owner
                    || (peer_owner.is_none() && !row.kept_by(holder, start.as_deref()))
                {
                    let (expires_ms, kept) = row.busy();
                    return Ok((LeaseArmed::Busy { expires_ms, kept }, false));
                }
                displaced = !row.kept() && row.arm != arm;
            }
            (row.prefix, row.mixed || row.selection != selection)
        }
    };
    let prefix = resolved_prefix(tx, mailbox, prefix)?;
    tx.execute(
        "INSERT INTO watch_leases (mailbox, name, arm, holder_pid, holder_start,
                                       expires_ms, prefix, selection, mixed, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?10, ?9)
             ON CONFLICT (mailbox, name) DO UPDATE SET
                 arm = excluded.arm, holder_pid = excluded.holder_pid,
                 holder_start = excluded.holder_start, expires_ms = excluded.expires_ms,
                 prefix = excluded.prefix, selection = excluded.selection,
                 mixed = excluded.mixed, updated_ms = excluded.updated_ms",
        params![
            mailbox,
            name,
            arm,
            i64::from(holder.pid),
            start,
            sql(now_ms
                .saturating_add(for_ms)
                .saturating_add(FINALIZE_GRACE_MS))?,
            sql(prefix)?,
            selection,
            sql(now_ms)?,
            mixed
        ],
    )?;
    Ok((LeaseArmed::Held { prefix, mixed }, displaced))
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

    /// Arms the lease on the watch `name` of `mailbox` as the arm `arm` (an
    /// id never used before) of `holder`, for a wait of `for_ms` (plus
    /// [`FINALIZE_GRACE_MS`]) on the hub's `clock`, for the mail
    /// `selection` selects, and advances its prefix, in one immediate
    /// transaction. The clock is read once the write lock is held, so an
    /// arm that waited for the lock never judges a lease by a time older
    /// than the write it waited for. A live lease whose holder process
    /// still runs is [`LeaseArmed::Busy`], with nothing written, unless
    /// `holder` is that process and keeps it between its arms: then this
    /// arm resumes it, as its new owner. A released or lapsed one, or one
    /// whose holder is gone, is taken.
    /// [`LeaseArmed::Held`] says whether the arm selects other mail than
    /// any earlier arm did. The commit delivers no mail, so it rings no
    /// waiters.
    #[allow(clippy::too_many_arguments)]
    pub fn arm_watch_lease(
        &mut self,
        mailbox: &str,
        name: &str,
        arm: &str,
        holder: &LeaseHolder,
        selection: &str,
        for_ms: u64,
        clock: impl FnOnce() -> u64,
    ) -> Result<LeaseArmed, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let now_ms = clock();
        let (armed, _) = take_lease(
            &tx, mailbox, name, arm, holder, selection, for_ms, now_ms, None,
        )?;
        tx.commit()?;
        Ok(armed)
    }

    /// Validate the requested cursor and transfer its lease under one writer lock.
    #[allow(clippy::too_many_arguments)]
    pub fn arm_watch_and_cursor(
        &mut self,
        actor: &str,
        mailbox: &str,
        name: &str,
        arm: &str,
        holder: &LeaseHolder,
        selection: &str,
        after: Option<u64>,
        for_ms: u64,
        peer_owner: Option<&str>,
        clock: impl FnOnce() -> u64,
    ) -> Result<WatchArmed, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let now = clock();
        if let Some(after) = after {
            let newest: i64 =
                tx.query_row("SELECT COALESCE(MAX(seq), 0) FROM msg_messages", [], |r| {
                    r.get(0)
                })?;
            let newest = u64::try_from(newest).unwrap_or(0);
            if after > newest {
                return Ok(WatchArmed::Ahead { newest });
            }
        }
        let (lease, displaced) = take_lease(
            &tx, mailbox, name, arm, holder, selection, for_ms, now, peer_owner,
        )?;
        match lease {
            LeaseArmed::Busy { expires_ms, kept } => Ok(WatchArmed::Busy { expires_ms, kept }),
            LeaseArmed::Held { prefix, mixed } => {
                let next = if mixed { Some(prefix) } else { after };
                let position = match next {
                    Some(pos) => {
                        put(&tx, actor, selection, name, pos, now)?;
                        pos
                    }
                    None => kept(&tx, actor, selection, name)?.unwrap_or(0),
                };
                tx.commit()?;
                Ok(WatchArmed::Held {
                    after: position.max(prefix),
                    displaced,
                })
            }
        }
    }

    /// Ends the arm `arm` of the watch `name` of `mailbox`, at the hub's
    /// `clock` read under the write lock, and records it as an attempt of
    /// each message numbered in `delivered` (the page the wait returns),
    /// in one transaction. With `keep` (the arm ended with a page or a
    /// timeout, not a cancel or a refusal), its holder keeps the lease
    /// between its arms (`kept:<arm id>`, to the arm's deadline unless the
    /// holder is proved alive); otherwise the lease is released. Whether the arm still
    /// held a live lease: a displaced arm (another arm holds it), one
    /// whose lease lapsed, or one already ended writes nothing and gets
    /// `false`, so its delivery and its release have no effect.
    pub fn end_watch_lease(
        &mut self,
        mailbox: &str,
        name: &str,
        arm: &str,
        delivered: &[u64],
        keep: bool,
        clock: impl FnOnce() -> u64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let now_ms = clock();
        let held = tx.execute(
            "UPDATE watch_leases
             SET arm = CASE WHEN ?5 THEN ?6 || arm ELSE arm END,
                 expires_ms = CASE WHEN ?5 AND CASE WHEN json_valid(holder_start) THEN json_extract(holder_start, '$.owner') END IS NOT NULL THEN ?7 WHEN ?5 THEN expires_ms ELSE ?4 END,
                 updated_ms = ?4
             WHERE mailbox = ?1 AND name = ?2 AND arm = ?3 AND expires_ms > ?4",
            params![mailbox, name, arm, sql(now_ms)?, keep, KEPT, sql(now_ms.saturating_add(WATCH_ARM_MAX_SECS * 1000))?],
        )? > 0;
        if held {
            let attempt = attempt_token(name, arm);
            let mut record = tx.prepare_cached(
                "INSERT OR IGNORE INTO watch_attempts (mailbox, seq, attempt, delivered_ms)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for seq in delivered {
                record.execute(params![mailbox, sql(*seq)?, attempt, sql(now_ms)?])?;
            }
        }
        tx.commit()?;
        Ok(held)
    }

    /// Completes the watch `name` of `mailbox` for `holder`, at the hub's
    /// `clock` read under the write lock: releases its lease when `holder`
    /// keeps it between arms. A live lease another process holds, or that
    /// an arm still waits under (its own end releases it), is
    /// [`LeaseCompleted::Busy`], with nothing written; no live lease is
    /// [`LeaseCompleted::Free`].
    pub fn complete_watch_lease(
        &mut self,
        mailbox: &str,
        name: &str,
        holder: &LeaseHolder,
        clock: impl FnOnce() -> u64,
    ) -> Result<LeaseCompleted, StoreError> {
        self.complete_watch_lease_for_owner(mailbox, name, holder, None, clock)
            .map(|(found, _)| found)
    }

    /// A peer owner can also complete its live lease from another process
    /// or while an arm is still waiting. The second result reports whether
    /// a waiting arm was displaced and should be rung after the commit.
    pub fn complete_watch_lease_for_owner(
        &mut self,
        mailbox: &str,
        name: &str,
        holder: &LeaseHolder,
        peer_owner: Option<&str>,
        clock: impl FnOnce() -> u64,
    ) -> Result<(LeaseCompleted, bool), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let now_ms = clock();
        let start = start_column(holder)?;
        let found = match LeaseRow::read(&tx, mailbox, name)? {
            Some(row) if row.live(now_ms) => {
                let can_complete = match peer_owner {
                    Some(owner) => row.owner().as_deref() == Some(owner),
                    None => row.kept_by(holder, start.as_deref()),
                };
                if can_complete {
                    // No longer kept, and lapsed: nobody's.
                    tx.execute(
                        "UPDATE watch_leases
                         SET arm = 'done:' || arm, expires_ms = ?3, updated_ms = ?3
                         WHERE mailbox = ?1 AND name = ?2",
                        params![mailbox, name, sql(now_ms)?],
                    )?;
                    (LeaseCompleted::Released, !row.kept())
                } else {
                    let (expires_ms, kept) = row.busy();
                    (LeaseCompleted::Busy { expires_ms, kept }, false)
                }
            }
            _ => (LeaseCompleted::Free, false),
        };
        tx.commit()?;
        Ok(found)
    }

    /// The lease on the watch `name` of `mailbox`, if one was ever taken:
    /// its arm, holder pid, expiry and prefix.
    pub fn watch_lease(
        &self,
        mailbox: &str,
        name: &str,
    ) -> Result<Option<(String, u32, u64, u64)>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let lease = tx
            .query_row(
                "SELECT arm, holder_pid, expires_ms, prefix FROM watch_leases
                 WHERE mailbox = ?1 AND name = ?2",
                params![mailbox, name],
                |r| {
                    let n = |v: i64| u64::try_from(v).unwrap_or(0);
                    Ok((
                        r.get::<_, String>(0)?,
                        u32::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                        n(r.get(2)?),
                        n(r.get(3)?),
                    ))
                },
            )
            .optional()?;
        tx.finish()?;
        Ok(lease)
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

    fn held(armed: LeaseArmed) -> (u64, bool) {
        match armed {
            LeaseArmed::Held { prefix, mixed } => (prefix, mixed),
            busy => panic!("{busy:?}"),
        }
    }

    /// The arm id numbered `n`, as a caller mints one: 32 hex digits.
    fn arm(n: u64) -> String {
        format!("{n:032x}")
    }

    fn me() -> LeaseHolder {
        LeaseHolder::this_process()
    }

    /// A holder whose process is gone: no process has its pid (past any
    /// pid a kernel hands out), with a start recorded for it.
    fn gone() -> LeaseHolder {
        LeaseHolder {
            pid: i32::MAX as u32,
            start: ProcessStart::current().cloned(),
        }
    }

    #[test]
    fn peer_generation_controls_atomic_cursor_transfer_and_kept_expiry() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let old = LeaseHolder {
            pid: 100,
            start: None,
        };
        let new = LeaseHolder {
            pid: 101,
            start: None,
        };
        let seq = send(&mut store, "message", "box");
        let take = |s: &mut Store, h: &LeaseHolder, id, owner, after, now| {
            s.arm_watch_and_cursor(
                "box",
                "box",
                "w",
                id,
                h,
                "selection",
                after,
                1000,
                owner,
                || now,
            )
            .unwrap()
        };
        let owner = Some("0192f3a0-0000-7000-8000-00000000a001");
        assert!(matches!(
            take(&mut store, &old, "first", owner, Some(0), 0),
            WatchArmed::Held {
                displaced: false,
                ..
            }
        ));
        for other in [None, Some("other")] {
            assert!(matches!(
                take(&mut store, &new, "second", other, Some(seq), 1),
                WatchArmed::Busy { .. }
            ));
        }
        assert_eq!(
            take(&mut store, &new, "second", owner, Some(seq + 1), 2),
            WatchArmed::Ahead { newest: seq }
        );
        assert_eq!(
            store.watch_position("box", "selection", "w").unwrap(),
            Some(0)
        );
        assert_eq!(store.watch_lease("box", "w").unwrap().unwrap().0, "first");
        assert_eq!(
            take(&mut store, &new, "second", owner, Some(seq), 3),
            WatchArmed::Held {
                after: seq,
                displaced: true
            }
        );
        // A lost first reply cannot allow either delivery or timeout to finalize the old arm.
        for page in [&[seq][..], &[]] {
            assert!(
                !store
                    .end_watch_lease("box", "w", "first", page, true, || 4)
                    .unwrap()
            );
        }
        assert!(
            store
                .end_watch_lease("box", "w", "second", &[], true, || 5)
                .unwrap()
        );
        assert!(matches!(
            take(&mut store, &old, "third", None, None, 6),
            WatchArmed::Busy { kept: true, .. }
        ));
        assert_eq!(
            take(&mut store, &old, "third", owner, None, 6),
            WatchArmed::Held {
                after: seq,
                displaced: false
            }
        );
        assert!(
            store
                .end_watch_lease("box", "w", "third", &[], true, || 7)
                .unwrap()
        );
        assert!(matches!(
            take(
                &mut store,
                &new,
                "restart",
                None,
                None,
                7 + WATCH_ARM_MAX_SECS * 1000
            ),
            WatchArmed::Held { .. }
        ));
    }

    #[test]
    fn a_peer_arm_displaces_another_active_arm_in_the_same_process() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let holder = me();
        let owner = "0192f3a0-0000-7000-8000-00000000a001";
        for (arm, displaced) in [("first", false), ("first", false), ("second", true)] {
            assert_eq!(
                store
                    .arm_watch_and_cursor(
                        "box",
                        "box",
                        "loop",
                        arm,
                        &holder,
                        "selection",
                        None,
                        1000,
                        Some(owner),
                        || 1,
                    )
                    .unwrap(),
                WatchArmed::Held {
                    after: 0,
                    displaced
                }
            );
        }
    }

    /// R1, N1, N2, F2, A2: one waiter per mailbox and watch name while it
    /// waits, whatever else differs; each arm has its own id; the lease is
    /// released when the wait ends; a lapsed arm's delivery and release
    /// write nothing, and neither do a displaced one's, so a cleanup never
    /// releases another arm's lease.
    #[test]
    fn a_watch_lease_has_one_waiter_and_fences_a_lapsed_or_displaced_arm() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let take = |store: &mut Store, id: u64, selection: &str, for_ms: u64, now: u64| {
            store.arm_watch_lease("b", "w", &arm(id), &me(), selection, for_ms, || now)
        };
        let (_, mixed) = held(take(&mut store, 1, "s", 990, 10).unwrap());
        assert!(!mixed);
        // Busy for any other arm while it waits, on any handle, with any
        // selection; another watch name or mailbox is its own lease.
        for selection in ["s", "t"] {
            assert_eq!(
                scratch
                    .store()
                    .arm_watch_lease("b", "w", &arm(9), &me(), selection, 1000, || 20)
                    .unwrap(),
                LeaseArmed::Busy {
                    expires_ms: 1_000 + FINALIZE_GRACE_MS,
                    kept: false,
                }
            );
        }
        for (mailbox, name) in [("b", "v"), ("c", "w")] {
            held(
                store
                    .arm_watch_lease(mailbox, name, &arm(8), &me(), "s", 1000, || 20)
                    .unwrap(),
            );
        }
        // Ended with a page: released at once, its attempt recorded.
        assert!(
            store
                .end_watch_lease("b", "w", &arm(1), &[7], false, || 30)
                .unwrap()
        );
        assert!(delivered_in(&store.conn, "b", 7, &attempt_token("w", &arm(1))).unwrap());
        // A clean stop frees the watch for the next arm at once, and an arm
        // with another selection says so.
        let (_, mixed) = held(take(&mut store, 2, "t", 100, 30).unwrap());
        assert!(mixed);
        // A stale end of the first arm changes nothing: no release of the
        // second's lease, no attempt recorded.
        assert!(
            !store
                .end_watch_lease("b", "w", &arm(1), &[8], false, || 31)
                .unwrap()
        );
        assert!(!delivered_in(&store.conn, "b", 8, &attempt_token("w", &arm(1))).unwrap());
        assert!(matches!(
            take(&mut store, 3, "t", 100, 32).unwrap(),
            LeaseArmed::Busy { .. }
        ));
        // The second arm lapses on the hub's clock, its grace past its
        // deadline spent: it can't finalize, and records nothing.
        const G: u64 = FINALIZE_GRACE_MS;
        assert!(
            !store
                .end_watch_lease("b", "w", &arm(2), &[9], false, || 130 + G)
                .unwrap()
        );
        assert!(!delivered_in(&store.conn, "b", 9, &attempt_token("w", &arm(2))).unwrap());
        // A lapsed lease goes to the next arm; the lapsed arm stays fenced.
        held(take(&mut store, 3, "t", 100, 131 + G).unwrap());
        assert!(
            !store
                .end_watch_lease("b", "w", &arm(2), &[], false, || 132 + G)
                .unwrap()
        );
        let (id, pid, expires, _) = store.watch_lease("b", "w").unwrap().unwrap();
        assert_eq!(
            (id, pid, expires),
            (arm(3), std::process::id(), 231 + 2 * G)
        );
        assert!(
            store
                .end_watch_lease("b", "w", &arm(3), &[], false, || 133 + G)
                .unwrap()
        );
    }

    /// Another process that still runs: this test's parent.
    fn other() -> LeaseHolder {
        let pid = std::os::unix::process::parent_id();
        let start = ProcessStart::read(pid).unwrap();
        assert!(start.is_some(), "the parent's start reads in place");
        LeaseHolder { pid, start }
    }

    #[test]
    fn a_peer_owner_completes_live_leases_across_processes() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let prior = other();
        let current = me();
        let owner = "0192f3a0-0000-7000-8000-00000000a001";
        let stranger = "0192f3a0-0000-7000-8000-00000000a002";
        assert_ne!(prior.pid, current.pid);
        for (name, kept) in [("kept", true), ("active", false)] {
            assert!(matches!(
                store
                    .arm_watch_and_cursor(
                        "box",
                        "box",
                        name,
                        "arm",
                        &prior,
                        "selection",
                        None,
                        1000,
                        Some(owner),
                        || 1,
                    )
                    .unwrap(),
                WatchArmed::Held { .. }
            ));
            if kept {
                assert!(
                    store
                        .end_watch_lease("box", name, "arm", &[], true, || 2)
                        .unwrap()
                );
            }
            let complete = |store: &mut Store, owner| {
                store
                    .complete_watch_lease_for_owner("box", name, &current, Some(owner), || 3)
                    .unwrap()
            };
            assert!(matches!(
                complete(&mut store, stranger),
                (LeaseCompleted::Busy { kept: actual, .. }, false) if actual == kept
            ));
            assert_eq!(
                complete(&mut store, owner),
                (LeaseCompleted::Released, !kept)
            );
            assert_eq!(complete(&mut store, owner), (LeaseCompleted::Free, false));
        }
    }

    /// TWOM-U1K2 R1-R4, N2: an arm that ends with a page or a timeout
    /// leaves the lease with its live holder: another process trying
    /// between two of its arms is busy, however late, and the holder's
    /// next arm resumes it as the lease's one owner. While an arm waits,
    /// only its own end releases it, so the holder's completion is busy
    /// then; between arms the completion releases it, and the holder's
    /// next arm starts a fresh lease.
    #[test]
    fn a_live_holder_keeps_its_lease_between_arms_until_it_completes() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let arm_as = |store: &mut Store, id: u64, holder: &LeaseHolder, now: u64| {
            store.arm_watch_lease("b", "w", &arm(id), holder, "s", 1_000, || now)
        };
        const G: u64 = FINALIZE_GRACE_MS;
        held(arm_as(&mut store, 1, &me(), 10).unwrap());
        // Ended with a page: kept, its attempt recorded.
        assert!(
            store
                .end_watch_lease("b", "w", &arm(1), &[7], true, || 20)
                .unwrap()
        );
        assert!(delivered_in(&store.conn, "b", 7, &attempt_token("w", &arm(1))).unwrap());
        let (id, _, expires, _) = store.watch_lease("b", "w").unwrap().unwrap();
        assert_eq!((id, expires), (format!("{KEPT}{}", arm(1)), 1_010 + G));
        // Another process between the two arms is busy, long past the
        // arm's deadline; so is its completion, which writes nothing.
        for now in [21, 10_000_000] {
            assert_eq!(
                arm_as(&mut store, 9, &other(), now).unwrap(),
                LeaseArmed::Busy {
                    expires_ms: 1_010 + G,
                    kept: true
                }
            );
        }
        assert!(matches!(
            store
                .complete_watch_lease("b", "w", &other(), || 22)
                .unwrap(),
            LeaseCompleted::Busy { kept: true, .. }
        ));
        // The ended arm's late end changes nothing.
        assert!(
            !store
                .end_watch_lease("b", "w", &arm(1), &[8], false, || 23)
                .unwrap()
        );
        // The holder's next arm resumes it, under its own id.
        held(arm_as(&mut store, 2, &me(), 10_000_001).unwrap());
        let (id, _, expires, _) = store.watch_lease("b", "w").unwrap().unwrap();
        assert_eq!((id, expires), (arm(2), 10_001_001 + G));
        // While it waits, another arm of its own is busy (F2), and so is
        // another process; the holder's completion releases nothing: the
        // arm owns it.
        for holder in [me(), other()] {
            assert!(matches!(
                arm_as(&mut store, 9, &holder, 10_000_002).unwrap(),
                LeaseArmed::Busy { kept: false, .. }
            ));
        }
        assert!(matches!(
            store
                .complete_watch_lease("b", "w", &me(), || 10_000_002)
                .unwrap(),
            LeaseCompleted::Busy { kept: false, .. }
        ));
        // A timeout keeps it again.
        assert!(
            store
                .end_watch_lease("b", "w", &arm(2), &[], true, || 10_000_003)
                .unwrap()
        );
        assert!(matches!(
            arm_as(&mut store, 9, &other(), 10_000_004).unwrap(),
            LeaseArmed::Busy { kept: true, .. }
        ));
        // Completed: released, so another process takes it at once.
        assert_eq!(
            store
                .complete_watch_lease("b", "w", &me(), || 10_000_005)
                .unwrap(),
            LeaseCompleted::Released
        );
        assert_eq!(
            store
                .complete_watch_lease("b", "w", &me(), || 10_000_006)
                .unwrap(),
            LeaseCompleted::Free
        );
        held(arm_as(&mut store, 3, &other(), 10_000_007).unwrap());
        assert!(
            store
                .end_watch_lease("b", "w", &arm(3), &[], false, || 10_000_008)
                .unwrap()
        );
        // N2: after a completion the holder's next arm starts a fresh lease.
        held(arm_as(&mut store, 4, &me(), 10_000_009).unwrap());
        let (id, pid, ..) = store.watch_lease("b", "w").unwrap().unwrap();
        assert_eq!((id, pid), (arm(4), std::process::id()));
    }

    /// TWOM-U1K2 R2, R4 (review 2 F7, A6): a kept lease goes at once to the
    /// next arm once its holder is gone; a cancelled arm releases it as it
    /// ends; and a holder that can't be proved alive or gone keeps it
    /// between its arms only to the arm's deadline, resuming it until
    /// then.
    #[test]
    fn a_kept_lease_ends_with_its_holder_a_cancel_or_an_unproved_deadline() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let arm_as = |store: &mut Store, mailbox: &str, id: u64, holder: &LeaseHolder, now| {
            store.arm_watch_lease(mailbox, "w", &arm(id), holder, "s", 1_000, || now)
        };
        const G: u64 = FINALIZE_GRACE_MS;
        // A dead holder's kept lease is taken at once.
        held(arm_as(&mut store, "b", 1, &gone(), 10).unwrap());
        assert!(
            store
                .end_watch_lease("b", "w", &arm(1), &[], true, || 11)
                .unwrap()
        );
        held(arm_as(&mut store, "b", 2, &me(), 12).unwrap());
        // A cancel releases.
        assert!(
            store
                .end_watch_lease("b", "w", &arm(2), &[], false, || 13)
                .unwrap()
        );
        held(arm_as(&mut store, "b", 3, &other(), 14).unwrap());
        // No start known: kept, but only to the arm's deadline.
        let unknown = LeaseHolder {
            pid: std::process::id(),
            start: None,
        };
        held(arm_as(&mut store, "c", 4, &unknown, 15).unwrap());
        assert!(
            store
                .end_watch_lease("c", "w", &arm(4), &[7], true, || 16)
                .unwrap()
        );
        assert!(matches!(
            arm_as(&mut store, "c", 9, &other(), 17).unwrap(),
            LeaseArmed::Busy { kept: true, .. }
        ));
        held(arm_as(&mut store, "c", 5, &unknown, 18).unwrap());
        assert!(
            store
                .end_watch_lease("c", "w", &arm(5), &[], true, || 19)
                .unwrap()
        );
        assert!(matches!(
            arm_as(&mut store, "c", 9, &other(), 1_018 + G - 1).unwrap(),
            LeaseArmed::Busy { kept: true, .. }
        ));
        held(arm_as(&mut store, "c", 6, &other(), 1_018 + G).unwrap());
    }

    /// F6, A5: a live lease whose holder process is gone (a killed CLI, a
    /// crashed server) is taken by the next arm at once; one whose holder
    /// lives stays busy until it ends or lapses.
    #[test]
    fn an_arm_takes_at_once_a_lease_whose_holder_process_is_gone() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        held(
            store
                .arm_watch_lease("b", "w", &arm(1), &gone(), "s", 600_000, || 10)
                .unwrap(),
        );
        held(
            store
                .arm_watch_lease("b", "w", &arm(2), &me(), "s", 600_000, || 20)
                .unwrap(),
        );
        // The first arm is displaced: its late end does nothing.
        assert!(
            !store
                .end_watch_lease("b", "w", &arm(1), &[], false, || 21)
                .unwrap()
        );
        assert!(matches!(
            store
                .arm_watch_lease("b", "w", &arm(3), &me(), "s", 600_000, || 30)
                .unwrap(),
            LeaseArmed::Busy { .. }
        ));
        // A holder recorded without a start counts as alive.
        let unknown = LeaseHolder {
            pid: i32::MAX as u32,
            start: None,
        };
        held(
            store
                .arm_watch_lease("c", "w", &arm(4), &unknown, "s", 600_000, || 30)
                .unwrap(),
        );
        assert!(matches!(
            store
                .arm_watch_lease("c", "w", &arm(5), &me(), "s", 600_000, || 40)
                .unwrap(),
            LeaseArmed::Busy { .. }
        ));
    }

    #[test]
    fn an_attempt_token_has_one_canonical_spelling() {
        let id = "0123456789abcdef0123456789ABCDEF";
        assert_eq!(attempt_token("mail.loop", "ab"), "mail.loop/ab");
        assert_eq!(
            parse_attempt(&format!("mail.loop/{id}")),
            Some(("mail.loop", id.to_ascii_lowercase()))
        );
        for bad in [
            "",
            "w",
            "/0123456789abcdef0123456789abcdef",
            "w/",
            "w/1",
            "w/0123456789abcdef0123456789abcdeg",
            "a/b/0123456789abcdef0123456789abcdef",
        ] {
            assert_eq!(parse_attempt(bad), None, "{bad}");
        }
    }

    /// R3, N3: the prefix moves only through acked or parked deliveries,
    /// from the deliveries themselves at each arm, and stops before the
    /// earliest unresolved one; an ack whose position update never ran
    /// is caught up at the next arm.
    #[test]
    fn a_watch_prefix_stops_before_the_earliest_unresolved_delivery() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let one = send(&mut store, "m1", "a");
        let two = send(&mut store, "m2", "a");
        let three = send(&mut store, "m3", "a");
        send(&mut store, "other", "c");
        let mut next = 0;
        let mut arm_at = |store: &mut Store, now| {
            next += 1;
            let (prefix, _) = held(
                store
                    .arm_watch_lease("a", "w", &arm(next), &me(), "s", 0, || now)
                    .unwrap(),
            );
            assert!(
                store
                    .end_watch_lease("a", "w", &arm(next), &[], false, || now)
                    .unwrap()
            );
            prefix
        };
        assert_eq!(arm_at(&mut store, 1), 0);
        let shown = |store: &mut Store, ids: &[(&str, u64)]| {
            let listed: Vec<_> = ids
                .iter()
                .map(|(id, seq)| {
                    let m = store.message(id, 1).unwrap();
                    assert_eq!(m.seq, *seq);
                    crate::mail::Shown::of(&m)
                })
                .collect();
            store.mark_shown(&listed, &["a".into()], 1).unwrap();
        };
        shown(&mut store, &[("m1", one), ("m2", two), ("m3", three)]);
        // m2 acked first: m1 is still unresolved, so nothing moves.
        store
            .ack(&["m2".into()], &["a".into()], "a", None, None, 2)
            .unwrap();
        assert_eq!(arm_at(&mut store, 3), 0);
        // m1 acked (the "crash" between ack and position: no arm ran): the
        // next arm catches up through m2 and stops before m3.
        store
            .ack(&["m1".into()], &["a".into()], "a", None, None, 4)
            .unwrap();
        assert_eq!(arm_at(&mut store, 5), two);
        // Everything resolved: up to the mailbox's newest delivery, and
        // another mailbox's mail doesn't count.
        store
            .ack(&["m3".into()], &["a".into()], "a", None, None, 6)
            .unwrap();
        assert_eq!(arm_at(&mut store, 7), three);
        assert_eq!(store.watch_lease("a", "w").unwrap().unwrap().3, three);
    }

    /// A3, F4: once a watch is armed with a second selection it stays
    /// mixed, whatever selection later arms use, so a cursor carried over
    /// from another filter is never trusted again.
    #[test]
    fn a_watch_armed_with_two_selections_stays_mixed() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let mut ids = 0;
        let mut arm_with = |store: &mut Store, selection: &str| {
            ids += 1;
            let (_, mixed) = held(
                store
                    .arm_watch_lease("a", "w", &arm(ids), &me(), selection, 0, || 1)
                    .unwrap(),
            );
            assert!(
                store
                    .end_watch_lease("a", "w", &arm(ids), &[], false, || 1)
                    .unwrap()
            );
            mixed
        };
        assert!(!arm_with(&mut store, "s"));
        assert!(!arm_with(&mut store, "s"));
        assert!(arm_with(&mut store, "t"));
        assert!(arm_with(&mut store, "s"));
        assert!(arm_with(&mut store, "s"));
    }

    fn waiting(store: &mut Store, q: crate::mail::InboxQuery) -> Vec<String> {
        store
            .inbox(&crate::mail::InboxQuery {
                mailboxes: vec!["a".into()],
                unparked: true,
                ..q
            })
            .unwrap()
            .messages
            .into_iter()
            .map(|m| m.message_id)
            .collect()
    }

    /// Arms the watch `w` of `a` at `now` and ends it delivering `seqs`:
    /// the attempt's canonical token.
    fn deliver(store: &mut Store, seqs: &[u64], now: u64) -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1000);
        let id = arm(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        held(
            store
                .arm_watch_lease("a", "w", &id, &me(), "s", 100, || now)
                .unwrap(),
        );
        assert!(
            store
                .end_watch_lease("a", "w", &id, seqs, false, || now)
                .unwrap()
        );
        attempt_token("w", &id)
    }

    /// R4, N2: a failure counts only under the attempt that delivered the
    /// message, once per mailbox, message and attempt; the one that
    /// reaches N parks the delivery outside waits and sends one notice; a
    /// parked delivery counts as resolved for the prefix; an attempt that
    /// delivered another message, or none, is refused with nothing written.
    #[test]
    fn failures_count_once_per_delivering_attempt_and_park_with_one_notice() {
        use crate::mail::{Fence, MailError};
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let poison = send(&mut store, "poison", "a");
        let later = send(&mut store, "later", "a");
        let mine = ["a".to_owned()];
        let first = deliver(&mut store, &[poison], 1);
        // Unshown mail can't be failed, as it can't be acked.
        assert!(matches!(
            store.fail_delivery("poison", &mine, "a", None, &Fence { attempt: &first }, 3, 2),
            Err(MailError::NotShown(_))
        ));
        for id in ["poison", "later"] {
            let m = store.message(id, 1).unwrap();
            store
                .mark_shown(&[crate::mail::Shown::of(&m)], &mine, 1)
                .unwrap();
        }
        let fail = |store: &mut Store, id: &str, attempt: &str, now| {
            store.fail_delivery(id, &mine, "a", Some("boom"), &Fence { attempt }, 3, now)
        };
        // Another message's attempt, or one that delivered nothing, is
        // refused, and counts nothing.
        let other = deliver(&mut store, &[later], 2);
        let never = attempt_token("w", &arm(99));
        for attempt in [other.as_str(), never.as_str()] {
            assert!(matches!(
                fail(&mut store, "poison", attempt, 3),
                Err(MailError::Fenced)
            ));
            assert!(matches!(
                store.ack_fenced("poison", &mine, "a", None, None, &Fence { attempt }, 3),
                Err(MailError::Fenced)
            ));
        }
        assert_eq!(fail_count(&store, poison), 0);
        let one = fail(&mut store, "poison", &first, 4).unwrap().remove(0);
        assert_eq!((one.failures, one.parked), (1, false));
        // The same attempt again isn't a second failure.
        assert_eq!(
            fail(&mut store, "poison", &first, 5).unwrap()[0].failures,
            1
        );
        let second = deliver(&mut store, &[poison], 6);
        assert_eq!(
            fail(&mut store, "poison", &second, 7).unwrap()[0].failures,
            2
        );
        assert_eq!(
            waiting(&mut store, Default::default()),
            vec!["poison", "later"]
        );
        // A7: a conversation already named like the notice's first id: the
        // notice takes the next one instead of failing the park.
        let taken = format!("mdkg.park.{poison}.0");
        store
            .send(&Outgoing {
                message_id: "other-conversation".into(),
                context_id: Some(taken.clone()),
                kind: "note".into(),
                sender: "b".into(),
                via: None,
                sender_mailboxes: vec!["b".into()],
                to: To::Mailboxes(vec!["c".into()]),
                reference_ids: vec![],
                parts: json!([{"kind": "text", "text": "x"}]),
                retention: Retention::PurgeOnAck,
                human_hold_days: 2,
                now_ms: 1,
            })
            .unwrap();
        let third = deliver(&mut store, &[poison], 8);
        let parked = fail(&mut store, "poison", &third, 9).unwrap().remove(0);
        assert_eq!((parked.failures, parked.parked), (3, true));
        let notice = parked.notice.clone().unwrap();
        assert_eq!(notice, format!("mdkg.park.{poison}.1"));
        // Later reports neither park again nor send another notice.
        let fourth = deliver(&mut store, &[poison], 10);
        let again = fail(&mut store, "poison", &fourth, 11).unwrap().remove(0);
        assert_eq!((again.failures, again.notice), (4, Some(notice.clone())));
        // Out of every wait; the notice is the mailbox's, once.
        let notices: Vec<_> = store
            .inbox(&crate::mail::InboxQuery {
                mailboxes: mine.to_vec(),
                kinds: vec!["notice".into()],
                ..Default::default()
            })
            .unwrap()
            .messages;
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].message_id, notice);
        assert_eq!(notices[0].sender, crate::mail::PARK_SENDER);
        let data = &notices[0].parts.as_ref().unwrap()[0]["data"];
        assert_eq!(
            (data["mailbox"].as_str(), data["message_id"].as_str()),
            (Some("a"), Some("poison"))
        );
        assert_eq!(
            waiting(
                &mut store,
                crate::mail::InboxQuery {
                    kinds: vec!["note".into()],
                    ..Default::default()
                }
            ),
            vec!["later"]
        );
        // A plain inbox still lists it, so it can be acked by hand.
        assert!(
            store
                .inbox(&crate::mail::InboxQuery {
                    mailboxes: mine.to_vec(),
                    ..Default::default()
                })
                .unwrap()
                .messages
                .iter()
                .any(|m| m.seq == poison)
        );
        // Parked counts as resolved: the prefix passes it, up to `later`.
        let (prefix, _) = held(
            store
                .arm_watch_lease("a", "w", &arm(98), &me(), "s", 0, || 12)
                .unwrap(),
        );
        assert_eq!(prefix, poison);
        assert!(prefix < later);
        // The attempt that delivered it acks it.
        let acked = store
            .ack_fenced(
                "poison",
                &mine,
                "a",
                None,
                None,
                &Fence { attempt: &first },
                13,
            )
            .unwrap();
        assert_eq!(acked.acked, vec![("poison".to_owned(), "a".to_owned())]);
    }

    /// A8: a role's delivery parked after failures sends its one notice to
    /// the reporting actor's own mailbox, not back to the role.
    #[test]
    fn a_parked_role_delivery_notifies_the_actor_holding_the_role() {
        use crate::mail::Fence;
        let scratch = Scratch::new();
        let mut store = scratch.store();
        let role = "role:r".to_owned();
        let seq = send(&mut store, "for-role", &role);
        let m = store.message("for-role", 1).unwrap();
        store
            .mark_shown(
                &[crate::mail::Shown::of(&m)],
                std::slice::from_ref(&role),
                1,
            )
            .unwrap();
        held(
            store
                .arm_watch_lease(&role, "w", &arm(1), &me(), "s", 100, || 2)
                .unwrap(),
        );
        assert!(
            store
                .end_watch_lease(&role, "w", &arm(1), &[seq], false, || 2)
                .unwrap()
        );
        let attempt = attempt_token("w", &arm(1));
        let failed = store
            .fail_delivery(
                "for-role",
                std::slice::from_ref(&role),
                "a",
                None,
                &Fence { attempt: &attempt },
                1,
                3,
            )
            .unwrap()
            .remove(0);
        let notice = failed.notice.expect("parked with a notice");
        let to_actor = store
            .inbox(&crate::mail::InboxQuery {
                mailboxes: vec!["a".into()],
                kinds: vec!["notice".into()],
                ..Default::default()
            })
            .unwrap()
            .messages;
        assert_eq!(to_actor.len(), 1);
        assert_eq!(to_actor[0].message_id, notice);
        assert_eq!(
            to_actor[0].parts.as_ref().unwrap()[0]["data"]["mailbox"],
            "role:r"
        );
        let to_role = store
            .inbox(&crate::mail::InboxQuery {
                mailboxes: vec![role],
                kinds: vec!["notice".into()],
                ..Default::default()
            })
            .unwrap()
            .messages;
        assert!(to_role.is_empty());
    }

    fn fail_count(store: &Store, seq: u64) -> i64 {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM msg_failures WHERE seq = ?1",
                [sql(seq).unwrap()],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn thread_reply_and_signal_predicates_filter_before_the_page() {
        let scratch = Scratch::new();
        let mut store = scratch.store();
        for n in 0..60 {
            send(&mut store, &format!("miss{n}"), "a");
        }
        let question = send(&mut store, "q1", "a");
        let mut out = |id: &str, context: Option<&str>, refs: Vec<String>, parts| {
            store
                .send(&Outgoing {
                    message_id: id.into(),
                    context_id: context.map(str::to_owned),
                    kind: "note".into(),
                    sender: "b".into(),
                    via: None,
                    sender_mailboxes: vec!["b".into()],
                    to: To::Mailboxes(vec!["a".into()]),
                    reference_ids: refs,
                    parts,
                    retention: Retention::PurgeOnAck,
                    human_hold_days: 2,
                    now_ms: 1,
                })
                .unwrap()
                .0
                .seq
        };
        let threaded = out(
            "t1",
            Some("thread-x"),
            vec![],
            json!([{"kind": "text", "text": "t"}]),
        );
        let reply = out(
            "r1",
            None,
            vec!["q1".into()],
            json!([{"kind": "text", "text": "r"}]),
        );
        // Data without the signal envelope (no version, a text version, no
        // payload) never takes the page ahead of a signal.
        for (n, data) in [
            json!({"name": "build.done"}),
            json!({"name": "build.done", "version": "1", "payload": {}}),
            json!({"name": "build.done", "version": 1}),
        ]
        .into_iter()
        .enumerate()
        {
            out(
                &format!("s0-{n}"),
                None,
                vec![],
                json!([{"kind": "data", "data": data}]),
            );
        }
        let signal = out(
            "s1",
            None,
            vec![],
            json!([{"kind": "data", "data": {"version": 1, "name": "build.done", "payload": {}}}]),
        );
        assert!(question < threaded);
        let one = |thread: Option<&str>, reply_to: Option<&str>, signal: Option<&str>| {
            crate::mail::InboxQuery {
                limit: Some(1),
                thread: thread.map(str::to_owned),
                reply_to: reply_to.map(str::to_owned),
                signal: signal.map(str::to_owned),
                ..Default::default()
            }
        };
        let seqs = |store: &mut Store, q| {
            store
                .inbox(&crate::mail::InboxQuery {
                    mailboxes: vec!["a".into()],
                    ..q
                })
                .unwrap()
                .messages
                .into_iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            seqs(&mut store, one(Some("thread-x"), None, None)),
            vec![threaded]
        );
        assert_eq!(seqs(&mut store, one(None, Some("q1"), None)), vec![reply]);
        assert_eq!(
            seqs(&mut store, one(None, None, Some("build.done"))),
            vec![signal]
        );
        assert!(seqs(&mut store, one(Some("thread-x"), Some("q1"), None)).is_empty());
        // Without a predicate the page is the oldest miss.
        assert_eq!(seqs(&mut store, one(None, None, None)), vec![1]);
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
