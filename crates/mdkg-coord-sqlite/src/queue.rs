//! The graph's work queue: event-born items the agent service's rules
//! act on, and an indexed per-agent summary of the work that waits.
//!
//! - An item is `open` (claimable), `claimed` (in flight), `done` or
//!   `cancelled`. `open → claimed → done`, and `open | claimed →
//!   cancelled`; `done` and `cancelled` are final.
//! - A claim has a holder: the session it was made for, or, for a claim
//!   made for no session, its `by`. Only the holder completes it; the
//!   holder, a person, or the service that booted the newest incarnation
//!   (the queue's coordinator) cancels it.
//! - A claim never outlives its writer. A managed claim (made for no
//!   session, or for a managed one) is stranded once it was made under
//!   any incarnation but the store's newest. A claim made for an external
//!   session ([`crate::session::Owner::External`]) carries a lease
//!   instead: it is stranded once the lease expires, and re-opened when
//!   its session moves to done, closed or interrupted; a boot never
//!   strands it, and `session touch` renews it. A queue-aware boot
//!   re-opens the stranded claims (`claimed → open`, reason `requeue`),
//!   and so does every queue write after its fence, for a boot that
//!   didn't (a build from before the queue on the same store schema) and
//!   for a lease that expired. Until a write does, every read shows a
//!   stranded claim as that re-opened item: list, show and the summary
//!   count it claimable, not in flight.
//! - Enqueue is idempotent on the caller's key: the same key with the same
//!   fields returns the item it made, in whatever state it is now, and
//!   writes nothing; with other fields it is refused.
//! - Every write is fenced ([`Writer`]): by the session incarnation
//!   ([`crate::session`]), which it names as the store's newest or changes
//!   nothing, or, for a write made for an external session, by that
//!   session's own id and state. A managed claim records the incarnation
//!   it was made under.
//! - Every change appends one `queue.transition` record in the same
//!   transaction, which the event stream carries as `mdkg.queue.<state>`.
//! - `queue_agents` keeps, per agent, the counts and times of its
//!   claimable and in-flight items. Each write recomputes the rows of the
//!   agents it touched, from an index on (agent, state), so a reader gets
//!   every agent's pending work without scanning the queue.
//! - The tables are created by the first queue write
//!   (`CREATE TABLE IF NOT EXISTS`), with no store schema change: a store
//!   with none reads as an empty queue, and a build that predates them
//!   never reads or writes them. The claim's session and lease columns
//!   came later, added by the first queue write (or boot) that finds them
//!   missing (a guarded `ALTER`): they are nullable, a store without them
//!   reads every claim as managed, and a build that predates them names
//!   its columns, so it reads and writes the rows as before.

use std::collections::BTreeMap;
use std::fmt;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use crate::session::SessionError;
use crate::store::{Store, StoreError};

mod due;
mod session_end;
pub use due::{DueFilter, DueState, EarliestDue, MAX_DUE_HANDLERS};
pub use session_end::RESUME_HANDLER;
pub(crate) use session_end::abandon;

/// Creates Schema "9"'s earliest-due partial indexes when `queue_items` exists.
pub(crate) fn create_schema_9(conn: &Connection) -> Result<(), StoreError> {
    due::create_indexes_if_present(conn)
}

/// The record kind of every queue transition.
pub const TRANSITION: &str = "queue.transition";

/// The most items one claim takes.
pub const MAX_CLAIM: u64 = 100;

/// The most items one list returns.
pub const MAX_LIST: u64 = 1000;

/// The lowest priority; 0 is the highest.
pub const LOWEST_PRIORITY: u8 = 9;

/// The reason a boot gives the items it re-opens.
pub const REQUEUE: &str = "requeue";

/// The shortest lease an external session's claim may ask for.
pub const MIN_LEASE_MS: u64 = 1_000;

/// The longest lease an external session's claim may ask for.
pub const MAX_LEASE_MS: u64 = 86_400_000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS queue_items (
    pos INTEGER PRIMARY KEY,
    item_id TEXT NOT NULL UNIQUE,
    key TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    class TEXT NOT NULL,
    priority INTEGER NOT NULL,
    subject TEXT NOT NULL,
    handler TEXT NOT NULL,
    agent TEXT NOT NULL,
    deadline_ms INTEGER,
    state TEXT NOT NULL,
    reason TEXT,
    claimed_by TEXT,
    claim_incarnation INTEGER,
    enqueued_ms INTEGER NOT NULL,
    claimed_ms INTEGER,
    ended_ms INTEGER,
    updated_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS queue_items_order ON queue_items (state, priority, pos);
CREATE INDEX IF NOT EXISTS queue_items_agent ON queue_items (agent, state, enqueued_ms);
CREATE INDEX IF NOT EXISTS queue_items_claims ON queue_items (state, claim_incarnation);
CREATE TABLE IF NOT EXISTS queue_agents (
    agent TEXT PRIMARY KEY,
    claimable INTEGER NOT NULL,
    in_flight INTEGER NOT NULL,
    oldest_claimable_ms INTEGER,
    oldest_in_flight_ms INTEGER,
    next_deadline_ms INTEGER,
    revision INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
) WITHOUT ROWID;
";

/// The claim columns added after the table shipped, by a guarded `ALTER`
/// ([`upgrade`]): nullable, so a build that predates them reads and writes
/// the rows as before. A managed claim leaves them empty but the session.
const LEASE_COLUMNS: [&str; 3] = ["claim_session", "lease_ms", "lease_until_ms"];

/// The indexes on the [`LEASE_COLUMNS`]: expired leases by time, and a
/// session's claims by session.
const LEASE_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS queue_items_leases ON queue_items (state, lease_until_ms);
CREATE INDEX IF NOT EXISTS queue_items_sessions ON queue_items (claim_session, state);
";

/// An item's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemState {
    /// Claimable.
    Open,
    /// In flight: a claim under some incarnation holds it.
    Claimed,
    Done,
    Cancelled,
}

impl ItemState {
    pub const ALL: [ItemState; 4] = [
        ItemState::Open,
        ItemState::Claimed,
        ItemState::Done,
        ItemState::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ItemState::Open => "open",
            ItemState::Claimed => "claimed",
            ItemState::Done => "done",
            ItemState::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Option<ItemState> {
        ItemState::ALL.into_iter().find(|s| s.as_str() == text)
    }

    pub(crate) fn event_type(self) -> &'static str {
        use mdkg_format::event_type as kind;
        match self {
            ItemState::Open => kind::QUEUE_OPEN,
            ItemState::Claimed => kind::QUEUE_CLAIMED,
            ItemState::Done => kind::QUEUE_DONE,
            ItemState::Cancelled => kind::QUEUE_CANCELLED,
        }
    }

    /// Whether the item still waits: `open` or `claimed`.
    pub fn pending(self) -> bool {
        matches!(self, ItemState::Open | ItemState::Claimed)
    }
}

impl fmt::Display for ItemState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a queue write changed nothing.
#[derive(Debug)]
pub enum QueueError {
    /// The writer's fence refused the write ([`Writer`]): the incarnation
    /// ([`SessionError::NoIncarnation`] or
    /// [`SessionError::StaleIncarnation`]), or the session it names
    /// ([`SessionError::NotFound`]).
    Fence(SessionError),
    /// The caller isn't the claim's holder, and may not end it.
    NotHolder {
        item_id: String,
        /// The holder: its session, else its `by`.
        holder: String,
        to: ItemState,
    },
    /// An external session that is done, closed or interrupted claims.
    SessionEnded {
        session_id: String,
        state: crate::session::State,
    },
    /// No item has this id.
    NotFound(String),
    /// The item's state doesn't allow this move.
    BadTransition {
        item_id: String,
        from: ItemState,
        to: ItemState,
    },
    /// A field is missing, or isn't well formed.
    Field {
        field: &'static str,
        why: String,
    },
    /// The caller's admission check refused the selected items.
    ClaimRefused(Box<mdkg_format::Diagnostic>),
    /// The key was used before, for an item with other fields.
    KeyReused {
        item_id: String,
    },
    Store(StoreError),
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fence(e) => write!(f, "{e}"),
            Self::NotHolder {
                item_id,
                holder,
                to,
            } => write!(
                f,
                "queue item {item_id} is claimed by {holder}: only its holder may move it to {to}"
            ),
            Self::SessionEnded { session_id, state } => write!(
                f,
                "session {session_id} is {state}: it can hold no queue claim"
            ),
            Self::NotFound(id) => write!(f, "no queue item {id}"),
            Self::BadTransition { item_id, from, to } => {
                write!(f, "queue item {item_id} is {from}: it can't move to {to}")
            }
            Self::Field { field, why } => write!(f, "`{field}` {why}"),
            Self::ClaimRefused(diagnostic) => f.write_str(&diagnostic.message),
            Self::KeyReused { item_id } => write!(
                f,
                "the enqueue key was used for queue item {item_id}, with other fields"
            ),
            Self::Store(e) => write!(f, "{e}"),
        }
    }
}

impl From<StoreError> for QueueError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<rusqlite::Error> for QueueError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(e.into())
    }
}

impl From<SessionError> for QueueError {
    fn from(e: SessionError) -> Self {
        match e {
            SessionError::Store(e) => Self::Store(e),
            SessionError::Field { field, why } => Self::Field { field, why },
            fence => Self::Fence(fence),
        }
    }
}

/// What an enqueue asks for. Every field but `agent` and `deadline_ms` is
/// required.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnqueueSpec {
    /// The caller's idempotency key.
    pub key: String,
    /// What happened, a token the caller's rules name (`review_requested`).
    pub kind: String,
    /// The class the caller orders and coalesces by, a token.
    pub class: String,
    /// 0 (highest) to [`LOWEST_PRIORITY`].
    pub priority: u8,
    /// What the item is about: a node id, a session id, a message id.
    pub subject: String,
    /// What acts on it, a token the caller names (`rule`, `escalate`).
    pub handler: String,
    /// The agent whose pending work it is; `None` for none.
    pub agent: Option<String>,
    /// When it is due, if it has a deadline.
    pub deadline_ms: Option<u64>,
}

/// Which open items a claim takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimSpec {
    /// Who claims, recorded with the claim: its holder when the claim is
    /// made for no session.
    pub by: String,
    /// For an external session's claim, its lease length,
    /// [`MIN_LEASE_MS`] to [`MAX_LEASE_MS`]; the store's lease time when
    /// `None`. A managed claim has no lease, and ignores it.
    pub lease_ms: Option<u64>,
    /// One item by id; otherwise the highest open items the filter
    /// selects.
    pub item_id: Option<String>,
    pub agent: Option<String>,
    pub class: Option<String>,
    pub handler: Option<String>,
    pub kind: Option<String>,
    /// How many at most, 1 to [`MAX_CLAIM`].
    pub limit: u64,
}

/// An item as its row holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemRow {
    pub item_id: String,
    pub key: String,
    pub kind: String,
    pub class: String,
    pub priority: u8,
    pub subject: String,
    pub handler: String,
    pub agent: Option<String>,
    pub deadline_ms: Option<u64>,
    pub state: ItemState,
    pub reason: Option<String>,
    pub claimed_by: Option<String>,
    /// The incarnation a managed claim was made under; `None` for an
    /// external session's claim, which a lease keeps instead.
    pub claim_incarnation: Option<u64>,
    pub enqueued_ms: u64,
    pub claimed_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub updated_ms: u64,
    /// The session the claim was made for, if any: its holder.
    pub claim_session: Option<String>,
    /// An external session's claim: its lease length, and when the lease
    /// ends unless `session touch` renews it.
    pub lease_ms: Option<u64>,
    pub lease_until_ms: Option<u64>,
}

/// What an enqueue, complete or cancel did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub item: ItemRow,
    /// The state before; `None` for an enqueue.
    pub from: Option<ItemState>,
    /// Nothing was written: the key, or the move, was made before.
    pub replayed: bool,
    /// The record's seq; `None` when nothing was written.
    pub seq: Option<u64>,
}

/// What a claim took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claimed {
    /// The items, highest first, each now `claimed`.
    pub items: Vec<ItemRow>,
    /// One named item was already claimed by the same holder (under this
    /// incarnation, for a managed claim): nothing was written.
    pub replayed: bool,
}

/// One item a boot re-opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requeued {
    pub item_id: String,
    /// The incarnation whose claim it was; `None` for an external
    /// session's.
    pub incarnation: Option<u64>,
    /// The session the claim was made for, if any.
    pub session: Option<String>,
    pub seq: u64,
}

/// Which items a list returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub states: Vec<ItemState>,
    /// Only `open` or `claimed` items.
    pub pending: bool,
    pub agent: Option<String>,
    pub class: Option<String>,
    pub handler: Option<String>,
    pub kind: Option<String>,
    pub subject: Option<String>,
    /// How many at most, 1 to [`MAX_LIST`].
    pub limit: u64,
}

/// What a list read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Highest first, then in the order they were enqueued.
    pub items: Vec<ItemRow>,
    /// More items matched than the limit.
    pub truncated: bool,
}

/// One agent's pending work, as `queue_agents` keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWork {
    /// `None` for the items enqueued with no agent.
    pub agent: Option<String>,
    /// Its `open` items.
    pub claimable: u64,
    /// Its `claimed` items.
    pub in_flight: u64,
    pub oldest_claimable_ms: Option<u64>,
    pub oldest_in_flight_ms: Option<u64>,
    /// The earliest deadline among its pending items.
    pub next_deadline_ms: Option<u64>,
    /// The seq of the last record that changed it.
    pub revision: u64,
    pub updated_ms: u64,
}

/// What a summary read, in one snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    /// Every agent the queue has held work for, in name order (no agent
    /// first). An agent whose work is all done stays, with zero counts:
    /// a known empty set.
    pub agents: Vec<AgentWork>,
    /// The highest revision among them: it moves whenever any agent's
    /// pending work changes.
    pub revision: u64,
}

/// The item columns [`item_row`] reads, ending with `$leases`: the
/// [`LEASE_COLUMNS`], or `NULL`s on a store no queue write has added them
/// to yet ([`item_columns`]).
macro_rules! item_columns {
    ($leases:literal) => {
        concat!(
            "item_id, key, kind, class, priority, subject, handler, agent, deadline_ms, state, \
             reason, claimed_by, claim_incarnation, enqueued_ms, claimed_ms, ended_ms, \
             updated_ms, ",
            $leases
        )
    };
}

/// The item columns of a write, which [`upgrade`] gave the lease columns.
const ITEM_COLUMNS: &str = item_columns!("claim_session, lease_ms, lease_until_ms");

/// The item columns a read selects: a store whose queue no write of this
/// build has touched reads every claim as managed.
fn item_columns(leases: bool) -> &'static str {
    if leases {
        ITEM_COLUMNS
    } else {
        item_columns!("NULL, NULL, NULL")
    }
}

const AGENT_COLUMNS: &str = "agent, claimable, in_flight, oldest_claimable_ms, \
     oldest_in_flight_ms, next_deadline_ms, revision, updated_ms";

fn u(n: i64) -> u64 {
    u64::try_from(n).unwrap_or_default()
}

fn ou(n: Option<i64>) -> Option<u64> {
    n.map(u)
}

fn i(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// The agent as the rows hold it: `''` for none.
fn agent_key(agent: &Option<String>) -> &str {
    agent.as_deref().unwrap_or("")
}

fn agent_of(stored: String) -> Option<String> {
    (!stored.is_empty()).then_some(stored)
}

fn item_row(r: &Row<'_>) -> rusqlite::Result<ItemRow> {
    let state: String = r.get(9)?;
    Ok(ItemRow {
        item_id: r.get(0)?,
        key: r.get(1)?,
        kind: r.get(2)?,
        class: r.get(3)?,
        priority: u8::try_from(r.get::<_, i64>(4)?).unwrap_or(LOWEST_PRIORITY),
        subject: r.get(5)?,
        handler: r.get(6)?,
        agent: agent_of(r.get(7)?),
        deadline_ms: ou(r.get(8)?),
        state: ItemState::parse(&state).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Text,
                format!("unknown queue item state {state:?}").into(),
            )
        })?,
        reason: r.get(10)?,
        claimed_by: r.get(11)?,
        claim_incarnation: ou(r.get(12)?),
        enqueued_ms: u(r.get(13)?),
        claimed_ms: ou(r.get(14)?),
        ended_ms: ou(r.get(15)?),
        updated_ms: u(r.get(16)?),
        claim_session: r.get(17)?,
        lease_ms: ou(r.get(18)?),
        lease_until_ms: ou(r.get(19)?),
    })
}

fn agent_row(r: &Row<'_>) -> rusqlite::Result<AgentWork> {
    Ok(AgentWork {
        agent: agent_of(r.get(0)?),
        claimable: u(r.get(1)?),
        in_flight: u(r.get(2)?),
        oldest_claimable_ms: ou(r.get(3)?),
        oldest_in_flight_ms: ou(r.get(4)?),
        next_deadline_ms: ou(r.get(5)?),
        revision: u(r.get(6)?),
        updated_ms: u(r.get(7)?),
    })
}

/// Whether the queue tables exist yet.
fn present(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'queue_items'")?
        .exists([])?)
}

/// Whether the queue's items have the [`LEASE_COLUMNS`] yet.
fn has_leases(conn: &Connection) -> Result<bool, StoreError> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('queue_items')
         WHERE name IN ('claim_session', 'lease_ms', 'lease_until_ms')",
        [],
        |r| r.get(0),
    )?;
    Ok(n == 3)
}

/// Adds the [`LEASE_COLUMNS`] and their indexes to a queue that predates
/// them, inside the caller's write transaction. Nullable, so a build that
/// predates them reads and writes the rows as before.
fn upgrade(conn: &Connection) -> Result<(), StoreError> {
    if !has_leases(conn)? {
        for column in LEASE_COLUMNS {
            let present = conn
                .prepare("SELECT 1 FROM pragma_table_info('queue_items') WHERE name = ?1")?
                .exists([column])?;
            if !present {
                let kind = if column == "claim_session" {
                    "TEXT"
                } else {
                    "INTEGER"
                };
                conn.execute_batch(&format!(
                    "ALTER TABLE queue_items ADD COLUMN {column} {kind}"
                ))?;
            }
        }
    }
    conn.execute_batch(LEASE_INDEXES)?;
    conn.execute_batch(due::DUE_INDEXES)?;
    Ok(())
}

/// What tells a live claim from a stranded one at one moment.
#[derive(Debug, Clone, Copy)]
struct Live {
    /// The store's newest incarnation, or `i64::MAX` when none was minted
    /// (so every managed claim is stranded).
    incarnation: i64,
    /// Now: a lease that ends at or before it has expired.
    now_ms: i64,
    /// Whether the items have the lease columns: without them, no claim
    /// has a lease.
    leases: bool,
}

/// The SQL test for a stranded claim, with [`Live`]'s incarnation bound at
/// `?{n}` and its time at `?{n + 1}`: a managed claim made under an older
/// incarnation, or an external session's claim whose lease has expired.
/// Every managed claim records the incarnation it was made under, and
/// none is newer than the newest, so each arm is one range on its index,
/// (`state`, `claim_incarnation`) or (`state`, `lease_until_ms`), that
/// reaches only stranded rows: with none, a single seek each. Each arm is
/// false, never null, for a row it doesn't match, so `NOT` it is sound.
fn stranded(live: &Live, n: usize) -> String {
    let lease = if live.leases {
        "lease_until_ms"
    } else {
        "NULL"
    };
    format!(
        "((state = 'claimed' AND claim_incarnation IS NOT NULL AND claim_incarnation < ?{n}) \
         OR (state = 'claimed' AND {lease} IS NOT NULL AND {lease} <= ?{m} \
         AND claim_incarnation IS NULL))",
        m = n + 1
    )
}

/// The moment [`stranded`] judges a read at: the store's newest
/// incarnation, or `i64::MAX` when none was minted (so every managed claim
/// is stranded), and `now_ms`.
fn live(conn: &Connection, now_ms: u64) -> Result<Live, StoreError> {
    let incarnation = if crate::session::booted(conn)? {
        crate::session::newest(conn)?.map_or(i64::MAX, |n| i(n.incarnation))
    } else {
        i64::MAX
    };
    Ok(Live {
        incarnation,
        now_ms: i(now_ms),
        leases: has_leases(conn)?,
    })
}

impl ItemRow {
    /// Whether the item is a claim [`stranded`] would find at `live`.
    fn stranded(&self, live: &Live) -> bool {
        self.state == ItemState::Claimed
            && match self.claim_incarnation {
                Some(c) => i(c) < live.incarnation,
                None => self.lease_until_ms.is_some_and(|t| i(t) <= live.now_ms),
            }
    }

    /// The claim's holder, as a refusal names it: its session, else its
    /// `by`.
    fn holder(&self) -> String {
        match (&self.claim_session, &self.claimed_by) {
            (Some(s), _) => format!("session {s}"),
            (None, Some(by)) => by.clone(),
            (None, None) => "no one".into(),
        }
    }
}

/// `item` as a read shows it: a stranded claim as the item its requeue
/// will re-open.
fn view(mut item: ItemRow, live: &Live) -> ItemRow {
    if item.stranded(live) {
        reopen(&mut item);
    }
    item
}

/// Turns a claimed item back into an open one, as a requeue writes it
/// (its `updated_ms` aside).
fn reopen(item: &mut ItemRow) {
    item.state = ItemState::Open;
    item.reason = Some(REQUEUE.into());
    item.claimed_by = None;
    item.claim_incarnation = None;
    item.claimed_ms = None;
    item.claim_session = None;
    item.lease_ms = None;
    item.lease_until_ms = None;
}

/// `agent`'s pending work from its items, by the agent index, with each
/// stranded claim counted claimable: (claimable, in flight), each as
/// (count, oldest enqueue, earliest deadline).
type Tally = (
    (i64, Option<i64>, Option<i64>),
    (i64, Option<i64>, Option<i64>),
);

fn tally(conn: &Connection, agent: &str, live: &Live) -> Result<Tally, StoreError> {
    let mut count = conn.prepare_cached(&format!(
        "SELECT CASE WHEN {} THEN 'open' ELSE state END AS s, COUNT(*), MIN(enqueued_ms),
         MIN(deadline_ms) FROM queue_items
         WHERE agent = ?1 AND state IN ('open', 'claimed') GROUP BY s",
        stranded(live, 2)
    ))?;
    let mut claimable = (0, None, None);
    let mut in_flight = (0, None, None);
    let rows = count.query_map(params![agent, live.incarnation, live.now_ms], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Option<i64>>(3)?,
        ))
    })?;
    for row in rows {
        let (state, n, oldest, deadline) = row?;
        let slot = if state == "open" {
            &mut claimable
        } else {
            &mut in_flight
        };
        *slot = (n, oldest, deadline);
    }
    Ok((claimable, in_flight))
}

fn next_deadline(t: &Tally) -> Option<i64> {
    match (t.0.2, t.1.2) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn load(conn: &Connection, id: &str, leases: bool) -> Result<Option<ItemRow>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {} FROM queue_items WHERE item_id = ?1",
                item_columns(leases)
            ),
            [id],
            item_row,
        )
        .optional()?)
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// Appends one `queue.transition` record about `item`.
fn record(
    conn: &Connection,
    actor: &str,
    item: &ItemRow,
    from: Option<ItemState>,
    incarnation: u64,
) -> Result<u64, StoreError> {
    let mut body = obj(json!({
        "item": item.item_id,
        "kind": item.kind,
        "class": item.class,
        "priority": item.priority,
        "subject": item.subject,
        "handler": item.handler,
        "from": from.map(ItemState::as_str),
        "to": item.state.as_str(),
        "incarnation": incarnation,
    }));
    if let Some(agent) = &item.agent {
        body.insert("agent".into(), agent.clone().into());
    }
    if let Some(reason) = &item.reason {
        body.insert("reason".into(), reason.clone().into());
    }
    if let Some(by) = &item.claimed_by {
        body.insert("by".into(), by.clone().into());
    }
    if let Some(session) = &item.claim_session {
        body.insert("session".into(), session.clone().into());
    }
    if let Some(until) = item.lease_until_ms {
        body.insert("lease_until_ms".into(), until.into());
    }
    if let Some(deadline) = item.deadline_ms {
        body.insert("deadline_ms".into(), deadline.into());
    }
    let subject = vec![format!("queue:{}", item.item_id)];
    let (seq, _) = crate::log::append(conn, actor, TRANSITION, subject, body)?;
    Ok(seq)
}

fn field(field: &'static str, why: &str) -> QueueError {
    QueueError::Field {
        field,
        why: why.into(),
    }
}

fn check_token(name: &'static str, value: &str) -> Result<(), QueueError> {
    if crate::session::token(value) {
        Ok(())
    } else {
        Err(field(
            name,
            "is a short lowercase token (letters, digits, `_`, `-`)",
        ))
    }
}

fn check_text(name: &'static str, value: &str) -> Result<(), QueueError> {
    if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
        Err(field(
            name,
            "is 1 to 4096 characters with no control characters",
        ))
    } else {
        Ok(())
    }
}

fn check_optional(name: &'static str, value: &Option<String>) -> Result<(), QueueError> {
    value.as_deref().map_or(Ok(()), |v| check_text(name, v))
}

impl EnqueueSpec {
    fn check(&self) -> Result<(), QueueError> {
        check_text("key", &self.key)?;
        check_token("kind", &self.kind)?;
        check_token("class", &self.class)?;
        check_token("handler", &self.handler)?;
        check_text("subject", &self.subject)?;
        check_optional("agent", &self.agent)?;
        if self.priority > LOWEST_PRIORITY {
            return Err(field("priority", "is 0 (highest) to 9"));
        }
        Ok(())
    }

    /// Whether `row` is the item this spec enqueued: every field matches.
    fn same(&self, row: &ItemRow) -> bool {
        row.key == self.key
            && row.kind == self.kind
            && row.class == self.class
            && row.priority == self.priority
            && row.subject == self.subject
            && row.handler == self.handler
            && row.agent == self.agent
            && row.deadline_ms == self.deadline_ms
    }
}

impl ClaimSpec {
    fn check(&self) -> Result<(), QueueError> {
        check_text("by", &self.by)?;
        check_optional("item", &self.item_id)?;
        check_optional("agent", &self.agent)?;
        for (name, value) in [
            ("class", &self.class),
            ("handler", &self.handler),
            ("kind", &self.kind),
        ] {
            if let Some(v) = value {
                check_token(name, v)?;
            }
        }
        if self.limit == 0 || self.limit > MAX_CLAIM {
            return Err(field("limit", "is 1 to 100"));
        }
        if self
            .lease_ms
            .is_some_and(|n| !(MIN_LEASE_MS..=MAX_LEASE_MS).contains(&n))
        {
            return Err(field(
                "lease_ms",
                "is 1000 to 86400000 milliseconds (one second to a day)",
            ));
        }
        if self.item_id.is_some()
            && (self.agent.is_some()
                || self.class.is_some()
                || self.handler.is_some()
                || self.kind.is_some())
        {
            return Err(field(
                "item",
                "names one item: it takes no agent, class, handler or kind filter",
            ));
        }
        Ok(())
    }
}

/// One complete or cancel.
struct End<'a> {
    item_id: &'a str,
    /// Who ends it: a claim made for no session is its `by`'s to end.
    by: &'a str,
    to: ItemState,
    reason: Option<&'a str>,
}

/// Who a queue write is made by, and so how it is fenced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Writer<'a> {
    /// The incarnation `session boot` minted: required unless `session`
    /// names an external session, whose writes ignore it.
    pub incarnation: Option<u64>,
    /// The session the write is made for: a claim's holder.
    pub session: Option<&'a str>,
}

impl From<u64> for Writer<'_> {
    /// The agent service's write, for no session, under `incarnation`.
    fn from(incarnation: u64) -> Self {
        Self {
            incarnation: Some(incarnation),
            session: None,
        }
    }
}

/// A [`Writer`] past its fence.
struct Fenced {
    /// The incarnation its records carry.
    incarnation: u64,
    /// What tells a live claim from a stranded one for this write.
    live: Live,
    /// The session it writes for, as its row holds it.
    session: Option<crate::session::SessionRow>,
}

impl Fenced {
    /// The external session it writes for, if it does.
    fn external(&self) -> Option<&crate::session::SessionRow> {
        self.session
            .as_ref()
            .filter(|s| s.owner == crate::session::Owner::External)
    }
}

/// Fences `w`'s write. A write for no session names the store's newest
/// incarnation, as every queue write did before sessions held claims. A
/// write for a session is fenced as a write to that session is
/// ([`crate::session::writer_of`]): a managed one by the incarnation, an
/// external one by its own id, its records carrying the newest
/// incarnation (0 before the first boot).
fn fence(conn: &Connection, w: &Writer<'_>, now_ms: u64) -> Result<Fenced, QueueError> {
    let fenced = |incarnation: u64, session| {
        Ok(Fenced {
            incarnation,
            live: Live {
                incarnation: i(incarnation),
                now_ms: i(now_ms),
                leases: true,
            },
            session,
        })
    };
    let Some(id) = w.session else {
        let given = w.incarnation.ok_or_else(|| {
            field(
                "incarnation",
                "is required: the number `session boot` returned",
            )
        })?;
        if !crate::session::booted(conn)? {
            return Err(QueueError::Fence(SessionError::NoIncarnation));
        }
        crate::session::fence(conn, given)?;
        return fenced(given, None);
    };
    let (session, incarnation) = crate::session::writer_of(conn, id, w.incarnation)?;
    if session.owner == crate::session::Owner::External {
        return Ok(Fenced {
            incarnation,
            live: live(conn, now_ms)?,
            session: Some(session),
        });
    }
    fenced(incarnation, Some(session))
}

/// Whether `w`, fenced as `f` and naming `by`, holds `item`'s claim: the
/// claim's session, or, for a claim made for no session, a write for no
/// session by its `by`.
fn holds(item: &ItemRow, f: &Fenced, by: &str) -> bool {
    let session = f.session.as_ref().map(|s| s.session_id.as_str());
    match &item.claim_session {
        Some(holder) => session == Some(holder.as_str()),
        None => session.is_none() && item.claimed_by.as_deref() == Some(by),
    }
}

/// Whether `actor` may cancel a claim it doesn't hold: a person, or the
/// queue's coordinator, the service that booted the newest incarnation.
pub(crate) fn coordinates(conn: &Connection, actor: &str) -> Result<bool, StoreError> {
    if mdkg_format::actor::is_person(actor) {
        return Ok(true);
    }
    Ok(crate::session::newest(conn)?.is_some_and(|n| n.actor == actor))
}

/// Recomputes `queue_agents`' row for each agent in `agents` from the
/// items, at the revision it maps to: the seq of the record that last
/// changed that agent's work.
fn refresh(
    conn: &Connection,
    agents: &BTreeMap<String, u64>,
    live: &Live,
    now_ms: u64,
) -> Result<(), StoreError> {
    for (agent, &seq) in agents {
        let t = tally(conn, agent, live)?;
        let (claimable, in_flight) = t;
        let next_deadline = next_deadline(&t);
        conn.execute(
            "INSERT INTO queue_agents (agent, claimable, in_flight, oldest_claimable_ms,
             oldest_in_flight_ms, next_deadline_ms, revision, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (agent) DO UPDATE SET claimable = ?2, in_flight = ?3,
             oldest_claimable_ms = ?4, oldest_in_flight_ms = ?5, next_deadline_ms = ?6,
             revision = ?7, updated_ms = ?8",
            params![
                agent,
                claimable.0,
                in_flight.0,
                claimable.1,
                in_flight.1,
                next_deadline,
                i(seq),
                i(now_ms)
            ],
        )?;
    }
    Ok(())
}

/// Writes `item`'s state and claim fields to its row, inside a write that
/// [`upgrade`]d the queue.
fn save(conn: &Connection, item: &ItemRow) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE queue_items SET state = ?2, reason = ?3, claimed_by = ?4,
         claim_incarnation = ?5, claimed_ms = ?6, ended_ms = ?7, updated_ms = ?8,
         claim_session = ?9, lease_ms = ?10, lease_until_ms = ?11
         WHERE item_id = ?1",
        params![
            item.item_id,
            item.state.as_str(),
            item.reason,
            item.claimed_by,
            item.claim_incarnation.map(i),
            item.claimed_ms.map(i),
            item.ended_ms.map(i),
            i(item.updated_ms),
            item.claim_session,
            item.lease_ms.map(i),
            item.lease_until_ms.map(i),
        ],
    )?;
    Ok(())
}

/// Re-opens `claimed`, each recorded under `incarnation`, and recomputes
/// their agents' rows at `live`.
fn reopen_all(
    conn: &Connection,
    actor: &str,
    claimed: Vec<ItemRow>,
    incarnation: u64,
    live: &Live,
    now_ms: u64,
) -> Result<Vec<Requeued>, StoreError> {
    let mut agents = BTreeMap::new();
    let mut out = Vec::with_capacity(claimed.len());
    for mut item in claimed {
        let (was, session) = (item.claim_incarnation, item.claim_session.clone());
        reopen(&mut item);
        item.updated_ms = now_ms;
        save(conn, &item)?;
        let seq = record(conn, actor, &item, Some(ItemState::Claimed), incarnation)?;
        agents.insert(agent_key(&item.agent).to_string(), seq);
        out.push(Requeued {
            item_id: item.item_id,
            incarnation: was,
            session,
            seq,
        });
    }
    refresh(conn, &agents, live, now_ms)?;
    Ok(out)
}

/// Re-opens every claim stranded at `live` (made under an incarnation
/// older than its, or holding a lease that has expired by its time),
/// inside the caller's transaction, recording each under `incarnation`:
/// the boot that minted an incarnation calls it, and so does each queue
/// write once its fence has passed, so a claim never outlives its writer
/// even when a pre-queue build booted, or a lease ran out with no boot.
/// A store with no queue has nothing to re-open.
pub(crate) fn requeue(
    conn: &Connection,
    actor: &str,
    incarnation: u64,
    now_ms: u64,
) -> Result<Vec<Requeued>, StoreError> {
    if !present(conn)? {
        return Ok(Vec::new());
    }
    upgrade(conn)?;
    let at = Live {
        incarnation: i(incarnation),
        now_ms: i(now_ms),
        leases: true,
    };
    requeue_at(conn, actor, incarnation, &at, now_ms)
}

fn requeue_at(
    conn: &Connection,
    actor: &str,
    incarnation: u64,
    live: &Live,
    now_ms: u64,
) -> Result<Vec<Requeued>, StoreError> {
    let claimed: Vec<ItemRow> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {ITEM_COLUMNS} FROM queue_items WHERE {} ORDER BY pos",
            stranded(live, 1)
        ))?;
        stmt.query_map(params![live.incarnation, live.now_ms], item_row)?
            .collect::<rusqlite::Result<_>>()?
    };
    reopen_all(conn, actor, claimed, incarnation, live, now_ms)
}

/// Re-opens every claim external session `session` holds, inside the
/// caller's transaction: its move to done, closed or interrupted calls it,
/// recording each under `incarnation`. A store whose queue has no leases
/// holds none.
pub(crate) fn release_session(
    conn: &Connection,
    actor: &str,
    session: &str,
    incarnation: u64,
    now_ms: u64,
) -> Result<Vec<Requeued>, StoreError> {
    if !present(conn)? || !has_leases(conn)? {
        return Ok(Vec::new());
    }
    let claimed: Vec<ItemRow> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {ITEM_COLUMNS} FROM queue_items
             WHERE claim_session = ?1 AND state = 'claimed' AND lease_until_ms IS NOT NULL
             ORDER BY pos"
        ))?;
        stmt.query_map([session], item_row)?
            .collect::<rusqlite::Result<_>>()?
    };
    if claimed.is_empty() {
        return Ok(Vec::new());
    }
    let at = live(conn, now_ms)?;
    reopen_all(conn, actor, claimed, incarnation, &at, now_ms)
}

/// Renews the lease of every claim external session `session` holds whose
/// lease hasn't expired, to `now_ms` plus its length, inside the caller's
/// transaction: `session touch` calls it. An expired lease stays expired:
/// its claim is stranded already, and reads show it open. Returns how
/// many it renewed. Like the touch, a liveness hint: no record.
pub(crate) fn renew(conn: &Connection, session: &str, now_ms: u64) -> Result<u64, StoreError> {
    if !present(conn)? || !has_leases(conn)? {
        return Ok(0);
    }
    let n = conn.execute(
        "UPDATE queue_items SET lease_until_ms = ?2 + lease_ms
         WHERE claim_session = ?1 AND state = 'claimed' AND lease_ms IS NOT NULL
         AND claim_incarnation IS NULL AND lease_until_ms > ?2",
        params![session, i(now_ms)],
    )?;
    Ok(n as u64)
}

impl Store {
    fn queue_tx(&mut self) -> Result<rusqlite::Transaction<'_>, QueueError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::store::check_schema(&tx)?;
        // Nothing here shows anyone mail: the commit rings the event
        // watchers only.
        crate::wake::attribute(&tx);
        tx.execute_batch(SCHEMA)?;
        upgrade(&tx)?;
        Ok(tx)
    }

    /// Runs one queue write by `writer`: the fence, then the requeue of
    /// any stranded claims, then `body` in a savepoint. `body` returns its
    /// result and whether it wrote. The requeue commits whatever `body`
    /// does, a replay or a refusal included: a refused `body`'s own writes
    /// roll back to the savepoint, and only the requeue's stay.
    fn queue_write<T>(
        &mut self,
        actor: &str,
        writer: &Writer<'_>,
        now_ms: u64,
        claiming: bool,
        body: impl FnOnce(&Connection, &Fenced) -> Result<(T, bool), QueueError>,
    ) -> Result<T, QueueError> {
        let mut tx = self.queue_tx()?;
        let fenced = fence(&tx, writer, now_ms)?;
        if claiming
            && let Some(s) = &fenced.session
            && s.abandonment_cause.is_some()
        {
            return Err(QueueError::SessionEnded {
                session_id: s.session_id.clone(),
                state: s.state,
            });
        }
        let requeued =
            !requeue_at(&tx, actor, fenced.incarnation, &fenced.live, now_ms)?.is_empty();
        let out = {
            let sp = tx.savepoint()?;
            let out = body(&sp, &fenced);
            if out.is_ok() {
                sp.commit()?;
            }
            out
        };
        let wrote = matches!(out, Ok((_, true)));
        if requeued || wrote {
            tx.commit()?;
        }
        out.map(|(value, _)| value)
    }

    /// Enqueues an item in `open`, minting its id with `mint`, under
    /// `incarnation`: the agent service's write. The same key with the
    /// same fields returns the item it made, writing nothing.
    pub fn queue_enqueue(
        &mut self,
        actor: &str,
        incarnation: u64,
        spec: &EnqueueSpec,
        now_ms: u64,
        mint: impl FnOnce() -> String,
    ) -> Result<Moved, QueueError> {
        spec.check()?;
        self.queue_write(actor, &incarnation.into(), now_ms, false, |tx, f| {
            let earlier = tx
                .query_row(
                    &format!("SELECT {ITEM_COLUMNS} FROM queue_items WHERE key = ?1"),
                    [&spec.key],
                    item_row,
                )
                .optional()?;
            if let Some(item) = earlier {
                if !spec.same(&item) {
                    return Err(QueueError::KeyReused {
                        item_id: item.item_id,
                    });
                }
                return Ok((
                    Moved {
                        item,
                        from: None,
                        replayed: true,
                        seq: None,
                    },
                    false,
                ));
            }
            let item = ItemRow {
                item_id: mint(),
                key: spec.key.clone(),
                kind: spec.kind.clone(),
                class: spec.class.clone(),
                priority: spec.priority,
                subject: spec.subject.clone(),
                handler: spec.handler.clone(),
                agent: spec.agent.clone(),
                deadline_ms: spec.deadline_ms,
                state: ItemState::Open,
                reason: None,
                claimed_by: None,
                claim_incarnation: None,
                enqueued_ms: now_ms,
                claimed_ms: None,
                ended_ms: None,
                updated_ms: now_ms,
                claim_session: None,
                lease_ms: None,
                lease_until_ms: None,
            };
            tx.execute(
                "INSERT INTO queue_items (item_id, key, kind, class, priority, subject, handler,
             agent, deadline_ms, state, enqueued_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
                params![
                    item.item_id,
                    item.key,
                    item.kind,
                    item.class,
                    i64::from(item.priority),
                    item.subject,
                    item.handler,
                    agent_key(&item.agent),
                    item.deadline_ms.map(i),
                    item.state.as_str(),
                    i(now_ms),
                ],
            )?;
            let seq = record(tx, actor, &item, None, f.incarnation)?;
            refresh(
                tx,
                &BTreeMap::from([(agent_key(&item.agent).to_string(), seq)]),
                &f.live,
                now_ms,
            )?;
            Ok((
                Moved {
                    item,
                    from: None,
                    replayed: false,
                    seq: Some(seq),
                },
                true,
            ))
        })
    }

    /// Claims open items for `spec.by` by `writer`: the one `spec.item_id`
    /// names, or the highest the filter selects, up to the limit. A filter
    /// that matches nothing claims nothing; that's no error. A claim for
    /// an external session holds a lease of `spec.lease_ms` (the store's
    /// lease time when `None`) instead of the incarnation; the session
    /// must not be done, closed or interrupted.
    pub fn queue_claim<'a>(
        &mut self,
        actor: &str,
        writer: impl Into<Writer<'a>>,
        spec: &ClaimSpec,
        now_ms: u64,
    ) -> Result<Claimed, QueueError> {
        self.queue_claim_checked(actor, writer, spec, now_ms, |_| Ok(()))
    }

    /// Apply an admission check to the selected items in the transaction,
    /// before writing any claims. A refusal leaves the entire selection open.
    pub fn queue_claim_checked<'a>(
        &mut self,
        actor: &str,
        writer: impl Into<Writer<'a>>,
        spec: &ClaimSpec,
        now_ms: u64,
        check: impl FnOnce(&[ItemRow]) -> Result<(), Box<mdkg_format::Diagnostic>>,
    ) -> Result<Claimed, QueueError> {
        spec.check()?;
        let lease_ms = spec.lease_ms.unwrap_or(self.ttl);
        self.queue_write(actor, &writer.into(), now_ms, true, |tx, f| {
            if let Some(s) = f.external()
                && !s.state.holds_claims()
            {
                return Err(QueueError::SessionEnded {
                    session_id: s.session_id.clone(),
                    state: s.state,
                });
            }
            let external = f.external().is_some();
            let session = f.session.as_ref().map(|s| s.session_id.clone());
            let picked: Vec<ItemRow> = if let Some(id) = &spec.item_id {
                let item = load(tx, id, true)?.ok_or_else(|| QueueError::NotFound(id.clone()))?;
                match item.state {
                    ItemState::Open => vec![item],
                    ItemState::Claimed
                        if item.claim_session == session
                            && item.claimed_by.as_deref() == Some(spec.by.as_str())
                            && (external || item.claim_incarnation == Some(f.incarnation)) =>
                    {
                        check(std::slice::from_ref(&item)).map_err(QueueError::ClaimRefused)?;
                        return Ok((
                            Claimed {
                                items: vec![item],
                                replayed: true,
                            },
                            false,
                        ));
                    }
                    from => {
                        return Err(QueueError::BadTransition {
                            item_id: item.item_id,
                            from,
                            to: ItemState::Claimed,
                        });
                    }
                }
            } else {
                let mut sql =
                    format!("SELECT {ITEM_COLUMNS} FROM queue_items WHERE state = 'open'");
                let mut args: Vec<String> = Vec::new();
                for (column, value) in [
                    ("agent", &spec.agent),
                    ("class", &spec.class),
                    ("handler", &spec.handler),
                    ("kind", &spec.kind),
                ] {
                    if let Some(v) = value {
                        args.push(v.clone());
                        sql.push_str(&format!(" AND {column} = ?{}", args.len()));
                    }
                }
                sql.push_str(&format!(" ORDER BY priority, pos LIMIT {}", spec.limit));
                let mut stmt = tx.prepare(&sql)?;
                stmt.query_map(rusqlite::params_from_iter(args.iter()), item_row)?
                    .collect::<rusqlite::Result<_>>()?
            };
            check(&picked).map_err(QueueError::ClaimRefused)?;
            let mut agents = BTreeMap::new();
            let mut items = Vec::with_capacity(picked.len());
            for mut item in picked {
                item.state = ItemState::Claimed;
                item.reason = None;
                item.claimed_by = Some(spec.by.clone());
                item.claim_session.clone_from(&session);
                if external {
                    item.claim_incarnation = None;
                    item.lease_ms = Some(lease_ms);
                    item.lease_until_ms = Some(now_ms.saturating_add(lease_ms));
                } else {
                    item.claim_incarnation = Some(f.incarnation);
                    item.lease_ms = None;
                    item.lease_until_ms = None;
                }
                item.claimed_ms = Some(now_ms);
                item.updated_ms = now_ms;
                save(tx, &item)?;
                let seq = record(tx, actor, &item, Some(ItemState::Open), f.incarnation)?;
                agents.insert(agent_key(&item.agent).to_string(), seq);
                items.push(item);
            }
            let wrote = !agents.is_empty();
            if wrote {
                refresh(tx, &agents, &f.live, now_ms)?;
            }
            Ok((
                Claimed {
                    items,
                    replayed: false,
                },
                wrote,
            ))
        })
    }

    /// Completes a claimed item by `writer`, which must hold the claim:
    /// the claim's session, or, for a claim made for no session, a writer
    /// for none whose `by` (the actor when `None`) is the claim's.
    /// Completing a done item again writes nothing, for its holder.
    pub fn queue_complete<'a>(
        &mut self,
        actor: &str,
        writer: impl Into<Writer<'a>>,
        item_id: &str,
        by: Option<&str>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<Moved, QueueError> {
        let end = End {
            item_id,
            by: by.unwrap_or(actor),
            to: ItemState::Done,
            reason,
        };
        self.queue_end(actor, &writer.into(), &end, now_ms)
    }

    /// Cancels an open or claimed item by `writer`. A claimed item is
    /// cancelled by its holder (as [`Store::queue_complete`] judges it),
    /// a person, or the queue's coordinator: the actor that booted the
    /// newest incarnation. Cancelling a cancelled item again writes
    /// nothing.
    pub fn queue_cancel<'a>(
        &mut self,
        actor: &str,
        writer: impl Into<Writer<'a>>,
        item_id: &str,
        by: Option<&str>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<Moved, QueueError> {
        let end = End {
            item_id,
            by: by.unwrap_or(actor),
            to: ItemState::Cancelled,
            reason,
        };
        self.queue_end(actor, &writer.into(), &end, now_ms)
    }

    fn queue_end(
        &mut self,
        actor: &str,
        writer: &Writer<'_>,
        end: &End<'_>,
        now_ms: u64,
    ) -> Result<Moved, QueueError> {
        let to = end.to;
        if let Some(r) = end.reason {
            check_token("reason", r)?;
        }
        self.queue_write(actor, writer, now_ms, false, |tx, f| {
            let mut item = load(tx, end.item_id, true)?
                .ok_or_else(|| QueueError::NotFound(end.item_id.to_string()))?;
            let from = item.state;
            // Only the holder ends its claim, or replays its completion; a
            // person or the coordinator may cancel it.
            let claim = matches!(from, ItemState::Claimed)
                || (from == ItemState::Done && to == ItemState::Done);
            if claim
                && !holds(&item, f, end.by)
                && !(to == ItemState::Cancelled && coordinates(tx, actor)?)
            {
                return Err(QueueError::NotHolder {
                    holder: item.holder(),
                    item_id: item.item_id,
                    to,
                });
            }
            if from == to {
                return Ok((
                    Moved {
                        item,
                        from: Some(from),
                        replayed: true,
                        seq: None,
                    },
                    false,
                ));
            }
            let allowed = match to {
                ItemState::Done => from == ItemState::Claimed,
                ItemState::Cancelled => from.pending(),
                ItemState::Open | ItemState::Claimed => false,
            };
            if !allowed {
                return Err(QueueError::BadTransition {
                    item_id: item.item_id,
                    from,
                    to,
                });
            }
            item.state = to;
            item.reason = end.reason.map(str::to_string);
            item.ended_ms = Some(now_ms);
            item.updated_ms = now_ms;
            save(tx, &item)?;
            let seq = record(tx, actor, &item, Some(from), f.incarnation)?;
            refresh(
                tx,
                &BTreeMap::from([(agent_key(&item.agent).to_string(), seq)]),
                &f.live,
                now_ms,
            )?;
            Ok((
                Moved {
                    item,
                    from: Some(from),
                    replayed: false,
                    seq: Some(seq),
                },
                true,
            ))
        })
    }

    /// The items `filter` selects, highest first, then in enqueue order,
    /// each as it reads at `now_ms`.
    pub fn queue_list(&self, filter: &Filter, now_ms: u64) -> Result<Listing, QueueError> {
        if filter.limit == 0 || filter.limit > MAX_LIST {
            return Err(field("limit", "is 1 to 1000"));
        }
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(Listing::default());
        }
        let live = live(&tx, now_ms)?;
        let mut sql = format!(
            "SELECT {} FROM queue_items WHERE 1 = 1",
            item_columns(live.leases)
        );
        let mut args: Vec<String> = Vec::new();
        let mut states: Vec<ItemState> = filter.states.clone();
        if filter.pending {
            if states.is_empty() {
                states = vec![ItemState::Open, ItemState::Claimed];
            } else {
                states.retain(|s| s.pending());
                if states.is_empty() {
                    return Ok(Listing::default());
                }
            }
        }
        // A stranded claim reads as open: `open` selects it, `claimed`
        // doesn't.
        if !states.is_empty() {
            let open = states.contains(&ItemState::Open);
            let claimed = states.contains(&ItemState::Claimed);
            if open && !claimed {
                states.push(ItemState::Claimed);
            }
            let marks: Vec<String> = states
                .iter()
                .map(|s| {
                    args.push(s.as_str().into());
                    format!("?{}", args.len())
                })
                .collect();
            sql.push_str(&format!(" AND state IN ({})", marks.join(", ")));
            if open != claimed {
                args.push(live.incarnation.to_string());
                args.push(live.now_ms.to_string());
                let stranded = stranded(&live, args.len() - 1);
                sql.push_str(&if open {
                    format!(" AND (state <> 'claimed' OR {stranded})")
                } else {
                    format!(" AND NOT {stranded}")
                });
            }
        }
        let agent = filter.agent.clone();
        for (column, value) in [
            ("agent", &agent),
            ("class", &filter.class),
            ("handler", &filter.handler),
            ("kind", &filter.kind),
            ("subject", &filter.subject),
        ] {
            if let Some(v) = value {
                args.push(v.clone());
                sql.push_str(&format!(" AND {column} = ?{}", args.len()));
            }
        }
        sql.push_str(&format!(
            " ORDER BY priority, pos LIMIT {}",
            filter.limit + 1
        ));
        let mut stmt = tx.prepare(&sql)?;
        let mut items = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                item_row(r).map(|item| view(item, &live))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let truncated = items.len() as u64 > filter.limit;
        items.truncate(usize::try_from(filter.limit).unwrap_or(usize::MAX));
        Ok(Listing { items, truncated })
    }

    /// One item as it reads at `now_ms`, if the queue has it.
    pub fn queue_show(&self, item_id: &str, now_ms: u64) -> Result<Option<ItemRow>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(None);
        }
        let live = live(&tx, now_ms)?;
        Ok(load(&tx, item_id, live.leases)?.map(|item| view(item, &live)))
    }

    /// Each agent's pending work at `now_ms`, or only `agent`'s, from
    /// `queue_agents` in one snapshot. Only an agent with a stranded claim
    /// is recounted from its items (found by the claims and leases
    /// indexes, then counted by the agent index), with the claim
    /// claimable; its revision stays until the write that requeues it.
    pub fn queue_summary(&self, agent: Option<&str>, now_ms: u64) -> Result<Summary, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(Summary::default());
        }
        let mut agents: Vec<AgentWork> = match agent {
            Some(a) => tx
                .query_row(
                    &format!("SELECT {AGENT_COLUMNS} FROM queue_agents WHERE agent = ?1"),
                    [a],
                    agent_row,
                )
                .optional()?
                .into_iter()
                .collect(),
            None => {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {AGENT_COLUMNS} FROM queue_agents ORDER BY agent"
                ))?;
                stmt.query_map([], agent_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        let live = live(&tx, now_ms)?;
        let mut stmt = tx.prepare(&format!(
            "SELECT DISTINCT agent FROM queue_items WHERE {} AND (?3 IS NULL OR agent = ?3)",
            stranded(&live, 1)
        ))?;
        let strands = stmt
            .query_map(params![live.incarnation, live.now_ms, agent], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for name in strands {
            let Some(work) = agents
                .iter_mut()
                .find(|w| agent_key(&w.agent) == name.as_str())
            else {
                continue;
            };
            let t = tally(&tx, &name, &live)?;
            work.claimable = u(t.0.0);
            work.in_flight = u(t.1.0);
            work.oldest_claimable_ms = ou(t.0.1);
            work.oldest_in_flight_ms = ou(t.1.1);
            work.next_deadline_ms = ou(next_deadline(&t));
        }
        let revision: Option<i64> =
            tx.query_row("SELECT MAX(revision) FROM queue_agents", [], |r| r.get(0))?;
        Ok(Summary {
            agents,
            revision: ou(revision).unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn path() -> (Scratch, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mdkg-queue-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("coord.sqlite");
        (Scratch(dir), file)
    }

    fn store() -> (Scratch, Store) {
        let (scratch, file) = path();
        let store = Store::open(&file, 60_000).unwrap();
        (scratch, store)
    }

    fn booted() -> (Scratch, Store) {
        let (s, mut store) = store();
        store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
        (s, store)
    }

    fn spec(key: &str, agent: Option<&str>, priority: u8) -> EnqueueSpec {
        EnqueueSpec {
            key: key.into(),
            kind: "review_requested".into(),
            class: "review".into(),
            priority,
            subject: "task-01920000-0000-7000-8000-0000000000aa".into(),
            handler: "rule".into(),
            agent: agent.map(Into::into),
            deadline_ms: None,
        }
    }

    fn enqueue(store: &mut Store, inc: u64, s: &EnqueueSpec, now: u64) -> Moved {
        let id = format!("01a1e700-0000-7000-8000-{:0>12}", s.key);
        store.queue_enqueue("svc", inc, s, now, move || id).unwrap()
    }

    fn claim_spec(by: &str, limit: u64) -> ClaimSpec {
        ClaimSpec {
            by: by.into(),
            limit,
            ..ClaimSpec::default()
        }
    }

    fn work(store: &Store, agent: &str) -> AgentWork {
        store
            .queue_summary(Some(agent), 0)
            .unwrap()
            .agents
            .pop()
            .unwrap_or_else(|| panic!("no summary row for {agent}"))
    }

    fn kinds(store: &Store) -> Vec<String> {
        let mut stmt = store
            .conn
            .prepare("SELECT json_extract(record, '$.kind') FROM log ORDER BY seq")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn a_store_with_no_queue_reads_empty_and_writes_need_a_boot() {
        let (_s, mut store) = store();
        assert_eq!(store.queue_summary(None, 0).unwrap(), Summary::default());
        let all = Filter {
            limit: 10,
            ..Filter::default()
        };
        assert_eq!(store.queue_list(&all, 0).unwrap(), Listing::default());
        assert_eq!(store.queue_show("x", 0).unwrap(), None);
        let e = store
            .queue_enqueue("svc", 1, &spec("a", None, 2), 5, || "id".into())
            .unwrap_err();
        assert!(
            matches!(e, QueueError::Fence(SessionError::NoIncarnation)),
            "{e}"
        );
    }

    #[test]
    fn enqueue_is_idempotent_on_its_key() {
        let (_s, mut store) = booted();
        let first = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 5);
        assert!(!first.replayed);
        assert_eq!(first.item.state, ItemState::Open);
        let records = kinds(&store).len();
        let again = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 9);
        assert!(again.replayed);
        assert_eq!(again.seq, None);
        assert_eq!(again.item, first.item);
        assert_eq!(kinds(&store).len(), records, "a replay writes nothing");
        // Done or not, the same key still names the same item.
        store
            .queue_claim("svc", 1, &claim_spec("svc", 1), 10)
            .unwrap();
        store
            .queue_complete("svc", 1, &first.item.item_id, None, None, 11)
            .unwrap();
        let after = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 12);
        assert!(after.replayed);
        assert_eq!(after.item.state, ItemState::Done);
        let e = store
            .queue_enqueue("svc", 1, &spec("a", Some("l-two"), 2), 13, || {
                "other".into()
            })
            .unwrap_err();
        assert!(matches!(e, QueueError::KeyReused { .. }), "{e}");
    }

    #[test]
    fn enqueue_refuses_ill_formed_fields() {
        let (_s, mut store) = booted();
        let mut bad = spec("a", None, 2);
        bad.priority = 10;
        let mut caps = spec("b", None, 2);
        caps.kind = "Review".into();
        let mut empty = spec("c", Some(""), 2);
        empty.subject = "x".into();
        for s in [bad, caps, empty] {
            let e = store
                .queue_enqueue("svc", 1, &s, 5, || "id".into())
                .unwrap_err();
            assert!(matches!(e, QueueError::Field { .. }), "{e}");
        }
    }

    #[test]
    fn claim_takes_the_highest_first_then_enqueue_order() {
        let (_s, mut store) = booted();
        enqueue(&mut store, 1, &spec("a", None, 3), 1);
        enqueue(&mut store, 1, &spec("b", None, 1), 2);
        enqueue(&mut store, 1, &spec("c", None, 3), 3);
        enqueue(&mut store, 1, &spec("d", None, 1), 4);
        let got = store
            .queue_claim("svc", 1, &claim_spec("svc", 3), 10)
            .unwrap();
        let keys: Vec<&str> = got.items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["b", "d", "a"]);
        assert!(got.items.iter().all(|i| i.state == ItemState::Claimed
            && i.claim_incarnation == Some(1)
            && i.claimed_by.as_deref() == Some("svc")));
        let rest = store
            .queue_claim("svc", 1, &claim_spec("svc", 3), 11)
            .unwrap();
        assert_eq!(rest.items.len(), 1);
        assert_eq!(rest.items[0].key, "c");
        let none = store
            .queue_claim("svc", 1, &claim_spec("svc", 3), 12)
            .unwrap();
        assert!(none.items.is_empty());
    }

    #[test]
    fn claim_filters_and_claims_one_named_item() {
        let (_s, mut store) = booted();
        enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 1);
        let b = enqueue(&mut store, 1, &spec("b", Some("l-two"), 2), 2);
        let mut esc = spec("c", Some("l-two"), 0);
        esc.handler = "escalate".into();
        enqueue(&mut store, 1, &esc, 3);
        let mut by_agent = claim_spec("svc", 10);
        by_agent.agent = Some("l-two".into());
        by_agent.handler = Some("rule".into());
        let got = store.queue_claim("svc", 1, &by_agent, 10).unwrap();
        assert_eq!(got.items.len(), 1);
        assert_eq!(got.items[0].item_id, b.item.item_id);

        let named = |id: &str, by: &str| ClaimSpec {
            item_id: Some(id.into()),
            ..claim_spec(by, 1)
        };
        // The same holder claiming it again is a replay; anyone else is refused.
        let again = store
            .queue_claim("svc", 1, &named(&b.item.item_id, "svc"), 11)
            .unwrap();
        assert!(again.replayed);
        let e = store
            .queue_claim("svc", 1, &named(&b.item.item_id, "other"), 11)
            .unwrap_err();
        assert!(matches!(e, QueueError::BadTransition { .. }), "{e}");
        let e = store
            .queue_claim("svc", 1, &named("missing", "svc"), 11)
            .unwrap_err();
        assert!(matches!(e, QueueError::NotFound(_)), "{e}");
        let mut mixed = named(&b.item.item_id, "svc");
        mixed.agent = Some("l-two".into());
        let e = store.queue_claim("svc", 1, &mixed, 11).unwrap_err();
        assert!(matches!(e, QueueError::Field { .. }), "{e}");
    }

    #[test]
    fn complete_and_cancel_follow_the_item_states() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", None, 2), 1).item.item_id;
        let b = enqueue(&mut store, 1, &spec("b", None, 2), 2).item.item_id;
        // An open item can't complete: it is claimed first.
        let e = store
            .queue_complete("svc", 1, &a, None, None, 3)
            .unwrap_err();
        assert!(matches!(
            e,
            QueueError::BadTransition {
                from: ItemState::Open,
                to: ItemState::Done,
                ..
            }
        ));
        store
            .queue_claim("svc", 1, &claim_spec("svc", 1), 4)
            .unwrap();
        let done = store
            .queue_complete("svc", 1, &a, None, Some("routed"), 5)
            .unwrap();
        assert_eq!(done.from, Some(ItemState::Claimed));
        assert_eq!(done.item.state, ItemState::Done);
        assert_eq!(done.item.ended_ms, Some(5));
        assert_eq!(done.item.reason.as_deref(), Some("routed"));
        let again = store.queue_complete("svc", 1, &a, None, None, 6).unwrap();
        assert!(again.replayed);
        let e = store.queue_cancel("svc", 1, &a, None, None, 6).unwrap_err();
        assert!(matches!(e, QueueError::BadTransition { .. }), "{e}");
        // An open item cancels; then it can't be claimed or completed.
        let gone = store
            .queue_cancel("svc", 1, &b, None, Some("superseded"), 7)
            .unwrap();
        assert_eq!(gone.item.state, ItemState::Cancelled);
        assert!(
            store
                .queue_cancel("svc", 1, &b, None, None, 8)
                .unwrap()
                .replayed
        );
        let none = store
            .queue_claim("svc", 1, &claim_spec("svc", 5), 9)
            .unwrap();
        assert!(none.items.is_empty());
        let e = store
            .queue_complete("svc", 1, &b, None, None, 9)
            .unwrap_err();
        assert!(matches!(e, QueueError::BadTransition { .. }), "{e}");
        let e = store
            .queue_cancel("svc", 1, &b, None, Some("Bad Reason"), 9)
            .unwrap_err();
        assert!(matches!(e, QueueError::Field { .. }), "{e}");
    }

    #[test]
    fn every_write_is_fenced_by_the_newest_incarnation() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", None, 2), 1).item.item_id;
        store.session_boot("svc", "boot-a", Some(2), 2).unwrap();
        let stale = |e: QueueError| {
            assert!(
                matches!(
                    e,
                    QueueError::Fence(SessionError::StaleIncarnation {
                        given: 1,
                        current: 2
                    })
                ),
                "{e}"
            );
        };
        stale(
            store
                .queue_enqueue("svc", 1, &spec("b", None, 2), 3, || "id".into())
                .unwrap_err(),
        );
        stale(
            store
                .queue_claim("svc", 1, &claim_spec("svc", 1), 3)
                .unwrap_err(),
        );
        stale(
            store
                .queue_complete("svc", 1, &a, None, None, 3)
                .unwrap_err(),
        );
        stale(store.queue_cancel("svc", 1, &a, None, None, 3).unwrap_err());
        assert_eq!(
            store.queue_show(&a, 0).unwrap().unwrap().state,
            ItemState::Open
        );
    }

    #[test]
    fn a_boot_reopens_what_older_incarnations_claimed() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 1).item;
        let b = enqueue(&mut store, 1, &spec("b", Some("l-one"), 2), 2).item;
        store
            .queue_claim("svc", 1, &claim_spec("svc", 2), 3)
            .unwrap();
        store
            .queue_complete("svc", 1, &b.item_id, None, None, 4)
            .unwrap();
        assert_eq!(work(&store, "l-one").in_flight, 1);
        let booted = store.session_boot("svc", "boot-a", Some(2), 5).unwrap();
        assert_eq!(booted.requeued.len(), 1);
        assert_eq!(booted.requeued[0].item_id, a.item_id);
        assert_eq!(booted.requeued[0].incarnation, Some(1));
        let item = store.queue_show(&a.item_id, 0).unwrap().unwrap();
        assert_eq!(item.state, ItemState::Open);
        assert_eq!(item.reason.as_deref(), Some(REQUEUE));
        assert_eq!(item.claimed_by, None);
        assert_eq!(item.claim_incarnation, None);
        let w = work(&store, "l-one");
        assert_eq!((w.claimable, w.in_flight), (1, 0));
        assert_eq!(w.revision, booted.requeued[0].seq);
        // The new incarnation claims it again; a done item stays done.
        let got = store
            .queue_claim("svc", 2, &claim_spec("svc", 5), 6)
            .unwrap();
        assert_eq!(got.items.len(), 1);
        assert_eq!(got.items[0].claim_incarnation, Some(2));
        let quiet = store.session_boot("svc", "boot-b", Some(3), 7).unwrap();
        assert_eq!(
            quiet.requeued.len(),
            1,
            "incarnation 2's claim re-opens too"
        );
        let none = store.session_boot("svc", "boot-b", Some(4), 8).unwrap();
        assert!(none.requeued.is_empty());
    }

    fn ids(store: &Store, states: Vec<ItemState>) -> Vec<String> {
        store
            .queue_list(
                &Filter {
                    states,
                    limit: 10,
                    ..Filter::default()
                },
                0,
            )
            .unwrap()
            .items
            .into_iter()
            .map(|it| it.item_id)
            .collect()
    }

    /// A boot by a build from before the queue: it mints the incarnation
    /// on the same store schema and requeues nothing.
    fn pre_queue_boot(store: &Store, incarnation: u64) {
        store
            .conn
            .execute(
                "INSERT INTO session_incarnations (incarnation, boot_id, pid, actor, started_ms)
                 VALUES (?1, 'boot-old', 7, 'svc', 0)",
                [i(incarnation)],
            )
            .unwrap();
    }

    #[test]
    fn a_claim_stranded_by_a_pre_queue_boot_reads_open_and_the_next_write_requeues_it() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 1).item;
        let b = enqueue(&mut store, 1, &spec("b", Some("l-one"), 3), 2).item;
        store
            .queue_claim("svc", 1, &claim_spec("svc", 2), 3)
            .unwrap();
        let before = work(&store, "l-one");
        assert_eq!((before.claimable, before.in_flight), (0, 2));
        pre_queue_boot(&store, 2);
        // Reads: both claims are stranded, so both read as open.
        let w = work(&store, "l-one");
        assert_eq!((w.claimable, w.in_flight), (2, 0));
        assert_eq!(w.oldest_claimable_ms, Some(1));
        assert_eq!(w.oldest_in_flight_ms, None);
        assert_eq!(w.revision, before.revision, "nothing was written");
        assert_eq!(store.queue_summary(None, 0).unwrap().agents[0].claimable, 2);
        let shown = store.queue_show(&a.item_id, 0).unwrap().unwrap();
        assert_eq!(shown.state, ItemState::Open);
        assert_eq!(shown.reason.as_deref(), Some(REQUEUE));
        assert_eq!(shown.claim_incarnation, None);
        assert_eq!(
            ids(&store, vec![ItemState::Open]),
            vec![a.item_id.clone(), b.item_id.clone()]
        );
        assert!(ids(&store, vec![ItemState::Claimed]).is_empty());
        assert_eq!(ids(&store, vec![]).len(), 2);
        // The old incarnation is fenced; the new one's claim requeues the
        // stranded items, then takes the highest.
        assert!(matches!(
            store.queue_claim("svc", 1, &claim_spec("svc", 1), 4),
            Err(QueueError::Fence(_))
        ));
        let got = store
            .queue_claim("svc", 2, &claim_spec("svc", 1), 5)
            .unwrap();
        assert_eq!(got.items.len(), 1);
        assert_eq!(got.items[0].item_id, a.item_id);
        assert_eq!(got.items[0].claim_incarnation, Some(2));
        let w = work(&store, "l-one");
        assert_eq!((w.claimable, w.in_flight), (1, 1));
        assert!(w.revision > before.revision);
        // The requeue was written, with its record: b is open in the row.
        let row: String = store
            .conn
            .query_row(
                "SELECT state FROM queue_items WHERE item_id = ?1",
                [&b.item_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(row, "open");
        assert_eq!(
            ids(&store, vec![ItemState::Claimed]),
            vec![a.item_id.clone()]
        );
        assert_eq!(ids(&store, vec![ItemState::Open]), vec![b.item_id.clone()]);
    }

    #[test]
    fn a_write_that_claims_nothing_still_requeues_stranded_claims() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 1).item;
        store
            .queue_claim("svc", 1, &claim_spec("svc", 1), 2)
            .unwrap();
        pre_queue_boot(&store, 2);
        let none = store
            .queue_claim(
                "svc",
                2,
                &ClaimSpec {
                    class: Some("other".into()),
                    ..claim_spec("svc", 1)
                },
                3,
            )
            .unwrap();
        assert!(none.items.is_empty());
        let row: (String, Option<String>) = store
            .conn
            .query_row(
                "SELECT state, reason FROM queue_items WHERE item_id = ?1",
                [&a.item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("open".into(), Some(REQUEUE.into())));
        let w = work(&store, "l-one");
        assert_eq!((w.claimable, w.in_flight), (1, 0));
        assert_eq!(w.revision, last_seq(&store, &a.item_id));
    }

    /// `item_id`'s state and reason as its row holds them.
    fn row(store: &Store, item_id: &str) -> (String, Option<String>) {
        store
            .conn
            .query_row(
                "SELECT state, reason FROM queue_items WHERE item_id = ?1",
                [item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    #[test]
    fn a_replayed_or_refused_write_still_commits_its_requeue() {
        type Op = fn(&mut Store, &ItemRow, &ItemRow);
        let ops: [(&str, Op); 5] = [
            ("replayed enqueue", |s, _, _| {
                assert!(enqueue(s, 2, &spec("d", Some("l-one"), 2), 9).replayed);
            }),
            ("refused enqueue", |s, _, _| {
                assert!(matches!(
                    s.queue_enqueue("svc", 2, &spec("d", Some("l-two"), 2), 9, || "x".into()),
                    Err(QueueError::KeyReused { .. })
                ));
            }),
            ("replayed complete", |s, _, done| {
                let m = s
                    .queue_complete("svc", 2, &done.item_id, None, None, 9)
                    .unwrap();
                assert!(m.replayed);
            }),
            ("replayed cancel", |s, _, _| {
                let m = s.queue_cancel(
                    "svc",
                    2,
                    "01a1e700-0000-7000-8000-00000000000c",
                    None,
                    None,
                    9,
                );
                assert!(m.unwrap().replayed);
            }),
            ("refused complete", |s, stranded, _| {
                // The requeue re-opened it first: an open item doesn't
                // complete.
                assert!(matches!(
                    s.queue_complete("svc", 2, &stranded.item_id, None, None, 9),
                    Err(QueueError::BadTransition {
                        from: ItemState::Open,
                        ..
                    })
                ));
            }),
        ];
        for (name, op) in ops {
            let (_s, mut store) = booted();
            let a = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 1).item;
            let b = enqueue(&mut store, 1, &spec("b", Some("l-one"), 3), 2).item;
            let c = enqueue(&mut store, 1, &spec("c", Some("l-one"), 4), 3).item;
            enqueue(&mut store, 1, &spec("d", Some("l-one"), 2), 4);
            store
                .queue_claim(
                    "svc",
                    1,
                    &ClaimSpec {
                        item_id: Some(a.item_id.clone()),
                        ..claim_spec("svc", 1)
                    },
                    5,
                )
                .unwrap();
            store
                .queue_claim(
                    "svc",
                    1,
                    &ClaimSpec {
                        item_id: Some(b.item_id.clone()),
                        ..claim_spec("svc", 1)
                    },
                    6,
                )
                .unwrap();
            store
                .queue_complete("svc", 1, &b.item_id, None, None, 7)
                .unwrap();
            store
                .queue_cancel("svc", 1, &c.item_id, None, None, 8)
                .unwrap();
            pre_queue_boot(&store, 2);
            assert_eq!(row(&store, &a.item_id).0, "claimed", "{name}: stranded");
            op(&mut store, &a, &b);
            assert_eq!(
                row(&store, &a.item_id),
                ("open".into(), Some(REQUEUE.into())),
                "{name}: the requeue was committed"
            );
            let w = work(&store, "l-one");
            assert_eq!((w.claimable, w.in_flight), (2, 0), "{name}");
            assert_eq!(w.revision, last_seq(&store, &a.item_id), "{name}");
        }
    }

    /// The query plan's detail lines for `sql` with `args`.
    fn plan(store: &Store, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Vec<String> {
        let mut stmt = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        stmt.query_map(args, |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn the_stranded_claim_lookups_seek_the_claims_index() {
        let (_s, mut store) = booted();
        for n in 0..50 {
            enqueue(&mut store, 1, &spec(&format!("k{n}"), Some("l-one"), 2), n);
        }
        store
            .queue_claim("svc", 1, &claim_spec("svc", 40), 60)
            .unwrap();
        let ext = external(&mut store, "x");
        store
            .queue_claim("svc", session(&ext), &claim_spec("x", 10), 61)
            .unwrap();
        store.conn.execute_batch("ANALYZE").unwrap();
        let at = Live {
            incarnation: 1,
            now_ms: 62,
            leases: true,
        };
        let claims =
            "SEARCH queue_items USING INDEX queue_items_claims (state=? AND claim_incarnation";
        let leases =
            "SEARCH queue_items USING INDEX queue_items_leases (state=? AND lease_until_ms";
        // The write path's requeue.
        let write = plan(
            &store,
            &format!(
                "SELECT {ITEM_COLUMNS} FROM queue_items WHERE {} ORDER BY pos",
                stranded(&at, 1)
            ),
            &[&1i64, &62i64],
        );
        // The summary's, for every agent and for one.
        let summary = plan(
            &store,
            &format!(
                "SELECT DISTINCT agent FROM queue_items WHERE {} AND (?3 IS NULL OR agent = ?3)",
                stranded(&at, 1)
            ),
            &[&1i64, &62i64, &Some("l-one")],
        );
        for lines in [&write, &summary] {
            assert!(lines.iter().any(|l| l.starts_with(claims)), "{lines:?}");
            assert!(lines.iter().any(|l| l.starts_with(leases)), "{lines:?}");
            assert!(
                !lines.iter().any(|l| l.starts_with("SCAN queue_items")),
                "no scan of the items: {lines:?}"
            );
        }
        // And the live claims aren't stranded: the summary reads the row.
        let w = work(&store, "l-one");
        assert_eq!((w.claimable, w.in_flight), (0, 50));
    }

    /// The seq of the newest transition record about `item_id`.
    fn last_seq(store: &Store, item_id: &str) -> u64 {
        store
            .conn
            .query_row(
                "SELECT MAX(seq) FROM log WHERE instr(record, ?1) > 0",
                [item_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap() as u64
    }

    #[test]
    fn each_agents_revision_is_its_own_last_change_in_a_batch() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", Some("l-one"), 1), 1).item;
        let b = enqueue(&mut store, 1, &spec("b", Some("l-two"), 2), 2).item;
        // One claim moves both, l-one's item first.
        let got = store
            .queue_claim("svc", 1, &claim_spec("svc", 2), 3)
            .unwrap();
        assert_eq!(got.items.len(), 2);
        let (sa, sb) = (last_seq(&store, &a.item_id), last_seq(&store, &b.item_id));
        assert!(sa < sb);
        assert_eq!(work(&store, "l-one").revision, sa);
        assert_eq!(work(&store, "l-two").revision, sb);
        // One boot re-opens both: each row again takes its own record.
        let booted = store.session_boot("svc", "boot-a", Some(2), 4).unwrap();
        assert_eq!(booted.requeued.len(), 2);
        let (sa, sb) = (last_seq(&store, &a.item_id), last_seq(&store, &b.item_id));
        assert!(sa < sb);
        assert_eq!(work(&store, "l-one").revision, sa);
        assert_eq!(work(&store, "l-two").revision, sb);
        assert_eq!(store.queue_summary(None, 0).unwrap().revision, sb);
    }

    #[test]
    fn a_boot_with_no_queue_requeues_nothing() {
        let (_s, mut store) = booted();
        let b = store.session_boot("svc", "boot-a", Some(2), 2).unwrap();
        assert!(b.requeued.is_empty());
        assert_eq!(store.queue_summary(None, 0).unwrap(), Summary::default());
    }

    #[test]
    fn the_summary_keeps_each_agents_pending_work() {
        let (_s, mut store) = booted();
        let mut late = spec("a", Some("l-one"), 2);
        late.deadline_ms = Some(500);
        enqueue(&mut store, 1, &late, 10);
        let mut soon = spec("b", Some("l-one"), 1);
        soon.deadline_ms = Some(300);
        enqueue(&mut store, 1, &soon, 20);
        enqueue(&mut store, 1, &spec("c", Some("l-two"), 2), 30);
        let first = enqueue(&mut store, 1, &spec("d", None, 2), 40);
        let w = work(&store, "l-one");
        assert_eq!((w.claimable, w.in_flight), (2, 0));
        assert_eq!(w.oldest_claimable_ms, Some(10));
        assert_eq!(w.next_deadline_ms, Some(300));
        // Claim l-one's highest (b): one claimable, one in flight.
        let mut mine = claim_spec("svc", 1);
        mine.agent = Some("l-one".into());
        let got = store.queue_claim("svc", 1, &mine, 50).unwrap();
        assert_eq!(got.items[0].key, "b");
        let w = work(&store, "l-one");
        assert_eq!((w.claimable, w.in_flight), (1, 1));
        assert_eq!(w.oldest_claimable_ms, Some(10));
        assert_eq!(w.oldest_in_flight_ms, Some(20));
        assert_eq!(w.next_deadline_ms, Some(300));
        store
            .queue_complete("svc", 1, &got.items[0].item_id, None, None, 60)
            .unwrap();
        let w = work(&store, "l-one");
        assert_eq!((w.claimable, w.in_flight), (1, 0));
        assert_eq!(w.oldest_in_flight_ms, None);
        assert_eq!(w.next_deadline_ms, Some(500));
        // Every agent, the unaddressed first; an emptied one stays, at zero.
        store
            .queue_cancel("svc", 1, &first.item.item_id, None, None, 70)
            .unwrap();
        let all = store.queue_summary(None, 0).unwrap();
        let names: Vec<Option<&str>> = all.agents.iter().map(|a| a.agent.as_deref()).collect();
        assert_eq!(names, [None, Some("l-one"), Some("l-two")]);
        assert_eq!((all.agents[0].claimable, all.agents[0].in_flight), (0, 0));
        assert_eq!(
            all.revision,
            all.agents.iter().map(|a| a.revision).max().unwrap()
        );
        assert!(
            store
                .queue_summary(Some("nobody"), 0)
                .unwrap()
                .agents
                .is_empty()
        );
    }

    /// The summary answers from its own rows: it agrees with a count over
    /// the items after a mixed run of writes.
    #[test]
    fn the_summary_matches_a_count_of_the_items() {
        let (_s, mut store) = booted();
        let agents = ["a1", "a2", "a3"];
        let mut ids = Vec::new();
        for n in 0..60u64 {
            let agent = agents[usize::try_from(n % 3).unwrap()];
            let prio = u8::try_from(n % 4).unwrap();
            let key = format!("k{n}");
            ids.push(
                enqueue(&mut store, 1, &spec(&key, Some(agent), prio), n)
                    .item
                    .item_id,
            );
        }
        let got = store
            .queue_claim("svc", 1, &claim_spec("svc", 25), 100)
            .unwrap();
        for item in got.items.iter().step_by(2) {
            store
                .queue_complete("svc", 1, &item.item_id, None, None, 101)
                .unwrap();
        }
        for id in ids.iter().step_by(7) {
            let _ = store.queue_cancel("svc", 1, id, None, None, 102);
        }
        for agent in agents {
            let pending = Filter {
                pending: true,
                agent: Some(agent.into()),
                limit: MAX_LIST,
                ..Filter::default()
            };
            let items = store.queue_list(&pending, 0).unwrap().items;
            let open = items.iter().filter(|i| i.state == ItemState::Open).count();
            let claimed = items.len() - open;
            let w = work(&store, agent);
            assert_eq!(
                (w.claimable, w.in_flight),
                (open as u64, claimed as u64),
                "{agent}"
            );
            assert_eq!(
                w.oldest_claimable_ms,
                items
                    .iter()
                    .filter(|i| i.state == ItemState::Open)
                    .map(|i| i.enqueued_ms)
                    .min()
            );
        }
    }

    #[test]
    fn list_filters_orders_and_truncates() {
        let (_s, mut store) = booted();
        for (key, prio) in [("a", 3), ("b", 0), ("c", 3)] {
            enqueue(&mut store, 1, &spec(key, Some("l-one"), prio), 1);
        }
        store
            .queue_claim("svc", 1, &claim_spec("svc", 1), 2)
            .unwrap();
        let list = |f: Filter| {
            store
                .queue_list(&f, 0)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.key)
                .collect::<Vec<_>>()
        };
        let all = Filter {
            limit: 10,
            ..Filter::default()
        };
        assert_eq!(list(all.clone()), ["b", "a", "c"]);
        let open = Filter {
            states: vec![ItemState::Open],
            ..all.clone()
        };
        assert_eq!(list(open), ["a", "c"]);
        let pending_done = Filter {
            states: vec![ItemState::Done],
            pending: true,
            ..all.clone()
        };
        assert!(list(pending_done).is_empty());
        let two = Filter {
            limit: 2,
            ..all.clone()
        };
        let got = store.queue_list(&two, 0).unwrap();
        assert_eq!(got.items.len(), 2);
        assert!(got.truncated);
        let e = store
            .queue_list(&Filter { limit: 0, ..all }, 0)
            .unwrap_err();
        assert!(matches!(e, QueueError::Field { .. }), "{e}");
    }

    use crate::session::{OpenSpec, Owner, SessionRow, State, TransitionSpec};

    /// An external session opened with `key`, started and running its
    /// first turn, with no incarnation named.
    fn external(store: &mut Store, key: &str) -> SessionRow {
        let spec = OpenSpec {
            key: key.into(),
            kind: "worker".into(),
            owner: Owner::External,
            ..OpenSpec::default()
        };
        let id = format!("01a1e500-0000-7000-8000-{key:0>12}");
        let row = store
            .session_open("x", None, &spec, 1, move || id)
            .unwrap()
            .session;
        move_to(store, &row.session_id, State::Starting, |t| {
            t.key = Some(format!("launch-{key}"));
        });
        move_to(store, &row.session_id, State::Running, |t| {
            t.turn = Some(1);
            t.pid = Some(4242);
            t.pid_start = Some("1794850000".into());
            t.boot_id = Some("boot-a".into());
        });
        row
    }

    /// Moves external session `id` to `state`, as `fill` completes the move.
    fn move_to(store: &mut Store, id: &str, state: State, fill: impl FnOnce(&mut TransitionSpec)) {
        let mut spec = TransitionSpec {
            session_id: id.into(),
            to: Some(state),
            ..TransitionSpec::default()
        };
        fill(&mut spec);
        store.session_transition("x", None, &spec, 2).unwrap();
    }

    /// A write for session `row`, naming no incarnation.
    fn session(row: &SessionRow) -> Writer<'_> {
        Writer {
            incarnation: None,
            session: Some(&row.session_id),
        }
    }

    fn leased(by: &str, lease_ms: u64) -> ClaimSpec {
        ClaimSpec {
            lease_ms: Some(lease_ms),
            ..claim_spec(by, 1)
        }
    }

    fn work_at(store: &Store, agent: &str, now: u64) -> AgentWork {
        store
            .queue_summary(Some(agent), now)
            .unwrap()
            .agents
            .pop()
            .unwrap()
    }

    /// The body of the newest record about `item_id`.
    fn last_body(store: &Store, item_id: &str) -> Value {
        let text: String = store
            .conn
            .query_row(
                "SELECT record FROM log WHERE instr(record, ?1) > 0 ORDER BY seq DESC LIMIT 1",
                [item_id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str::<Value>(&text).unwrap()["body"].clone()
    }

    /// A claim for an external session records the session and a
    /// lease, not the incarnation; the lease is the store's lease time
    /// unless the claim names one in bounds. A managed session's claim
    /// records the session and keeps the incarnation, with no lease.
    #[test]
    fn a_claim_records_its_session_and_an_external_one_a_lease() {
        let (_s, mut store) = booted();
        for key in ["a", "b", "c"] {
            enqueue(&mut store, 1, &spec(key, Some("l-one"), 2), 1);
        }
        let ext = external(&mut store, "e");
        let got = store
            .queue_claim("x", session(&ext), &leased("e", 5_000), 100)
            .unwrap();
        let item = &got.items[0];
        assert_eq!(item.claim_session.as_deref(), Some(ext.session_id.as_str()));
        assert_eq!(item.claimed_by.as_deref(), Some("e"));
        assert_eq!(item.claim_incarnation, None);
        assert_eq!(
            (item.lease_ms, item.lease_until_ms),
            (Some(5_000), Some(5_100))
        );
        assert_eq!(
            store.queue_show(&item.item_id, 200).unwrap().unwrap(),
            *item
        );
        let body = last_body(&store, &item.item_id);
        assert_eq!(body["session"], ext.session_id.as_str());
        assert_eq!(body["lease_until_ms"], 5_100);
        // The store's lease time by default.
        let got = store
            .queue_claim("x", session(&ext), &claim_spec("e", 1), 100)
            .unwrap();
        assert_eq!(got.items[0].lease_until_ms, Some(100 + 60_000));
        // Out of bounds, refused.
        for n in [MIN_LEASE_MS - 1, MAX_LEASE_MS + 1] {
            let e = store
                .queue_claim("x", session(&ext), &leased("e", n), 100)
                .unwrap_err();
            assert!(
                matches!(
                    e,
                    QueueError::Field {
                        field: "lease_ms",
                        ..
                    }
                ),
                "{e}"
            );
        }
        // A managed session's claim: its session, the incarnation, no lease.
        let spec_m = OpenSpec {
            key: "m".into(),
            kind: "worker".into(),
            ..OpenSpec::default()
        };
        let m = store
            .session_open("svc", 1, &spec_m, 1, || {
                "01a1e500-0000-7000-8000-00000000000m".into()
            })
            .unwrap()
            .session;
        let managed = Writer {
            incarnation: Some(1),
            session: Some(&m.session_id),
        };
        let got = store
            .queue_claim("svc", managed, &leased("svc", 5_000), 100)
            .unwrap();
        let item = &got.items[0];
        assert_eq!(item.claim_session.as_deref(), Some(m.session_id.as_str()));
        assert_eq!(item.claim_incarnation, Some(1));
        assert_eq!((item.lease_ms, item.lease_until_ms), (None, None));
        // A managed session's write still names the newest incarnation; an
        // unknown session is refused.
        let unfenced = Writer {
            incarnation: None,
            session: Some(&m.session_id),
        };
        assert!(matches!(
            store.queue_claim("svc", unfenced, &claim_spec("svc", 1), 100),
            Err(QueueError::Field {
                field: "incarnation",
                ..
            })
        ));
        let ghost = Writer {
            incarnation: None,
            session: Some("no-such-session"),
        };
        assert!(matches!(
            store.queue_claim("x", ghost, &claim_spec("x", 1), 100),
            Err(QueueError::Fence(SessionError::NotFound(_)))
        ));
    }

    /// K2 R2: a boot never strands an external session's claim, while a
    /// managed claim keeps the incarnation rule; the lease's expiry does
    /// strand it: reads show it open at once, and the next write re-opens
    /// it.
    #[test]
    fn a_boot_leaves_an_external_claim_and_its_lease_expiry_strands_it() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", Some("l-one"), 1), 1).item;
        let b = enqueue(&mut store, 1, &spec("b", Some("l-one"), 2), 2).item;
        let ext = external(&mut store, "e");
        store
            .queue_claim("x", session(&ext), &leased("e", 10_000), 100)
            .unwrap();
        store
            .queue_claim("svc", 1, &claim_spec("svc", 1), 101)
            .unwrap();
        let boot = store.session_boot("svc", "boot-a", Some(2), 200).unwrap();
        let requeued: Vec<_> = boot.requeued.iter().map(|r| &r.item_id).collect();
        assert_eq!(requeued, [&b.item_id], "only the managed claim");
        let shown = store.queue_show(&a.item_id, 300).unwrap().unwrap();
        assert_eq!(shown.state, ItemState::Claimed);
        assert_eq!(work_at(&store, "l-one", 300).in_flight, 1);
        // The holder still completes after the boot, naming no incarnation:
        // try it on a second claim, so `a` keeps its lease.
        let c = enqueue(&mut store, 2, &spec("c", Some("l-one"), 0), 300).item;
        store
            .queue_claim("x", session(&ext), &leased("e", 10_000), 301)
            .unwrap();
        let done = store
            .queue_complete("x", session(&ext), &c.item_id, None, None, 302)
            .unwrap();
        assert_eq!(done.item.state, ItemState::Done);

        // At the lease's end: open to reads, claimable in the summary, with
        // no write yet.
        let before = work_at(&store, "l-one", 10_099);
        assert_eq!((before.claimable, before.in_flight), (1, 1));
        let shown = store.queue_show(&a.item_id, 10_100).unwrap().unwrap();
        assert_eq!(shown.state, ItemState::Open);
        assert_eq!(shown.reason.as_deref(), Some(REQUEUE));
        assert_eq!(shown.claim_session, None);
        let after = work_at(&store, "l-one", 10_100);
        assert_eq!((after.claimable, after.in_flight), (2, 0));
        assert_eq!(after.revision, before.revision, "nothing was written");
        // The next write re-opens it, and the holder can't complete it.
        let e = store
            .queue_complete("x", session(&ext), &a.item_id, None, None, 10_100)
            .unwrap_err();
        assert!(
            matches!(
                e,
                QueueError::BadTransition {
                    from: ItemState::Open,
                    ..
                }
            ),
            "{e}"
        );
        assert_eq!(
            row(&store, &a.item_id),
            ("open".into(), Some(REQUEUE.into()))
        );
        let body = last_body(&store, &a.item_id);
        assert_eq!(body["to"], "open");
        assert_eq!(body["reason"], REQUEUE);
        // A boot after the expiry re-opens it too, naming its session.
        let (_s2, mut other) = booted();
        let x = enqueue(&mut other, 1, &spec("x", None, 2), 1).item;
        let ext2 = external(&mut other, "f");
        other
            .queue_claim("x", session(&ext2), &leased("f", 1_000), 10)
            .unwrap();
        let late = other.session_boot("svc", "boot-a", Some(2), 1_010).unwrap();
        assert_eq!(late.requeued.len(), 1);
        assert_eq!(late.requeued[0].item_id, x.item_id);
        assert_eq!(late.requeued[0].incarnation, None);
        assert_eq!(
            late.requeued[0].session.as_deref(),
            Some(ext2.session_id.as_str())
        );
    }

    /// K2 R2: an external session's move to done, or to interrupted,
    /// re-opens its claims at once; a session that is done, closed or
    /// interrupted can't claim.
    #[test]
    fn an_external_sessions_end_reopens_its_claims() {
        for end in [State::Done, State::Interrupted] {
            let (_s, mut store) = booted();
            let a = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 1).item;
            enqueue(&mut store, 1, &spec("b", Some("l-one"), 2), 1);
            let ext = external(&mut store, "e");
            let other = external(&mut store, "o");
            store
                .queue_claim("x", session(&ext), &leased("e", 60_000), 10)
                .unwrap();
            store
                .queue_claim("x", session(&other), &leased("o", 60_000), 10)
                .unwrap();
            move_to(&mut store, &ext.session_id, end, |t| {
                t.reason = Some(if end == State::Done { "report" } else { "gone" }.into());
            });
            assert_eq!(
                row(&store, &a.item_id),
                ("open".into(), Some(REQUEUE.into())),
                "{end}"
            );
            let w = work(&store, "l-one");
            assert_eq!(
                (w.claimable, w.in_flight),
                (1, 1),
                "{end}: the other's stays"
            );
            let e = store
                .queue_claim("x", session(&ext), &claim_spec("e", 1), 20)
                .unwrap_err();
            assert!(
                matches!(e, QueueError::SessionEnded { state, .. } if state == end),
                "{e}"
            );
        }
    }

    /// K2 R3: `session touch` renews the leases its session holds that
    /// haven't expired, and no one else's; an expired one stays expired.
    #[test]
    fn a_touch_renews_the_sessions_unexpired_leases() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", None, 1), 1).item;
        let b = enqueue(&mut store, 1, &spec("b", None, 2), 1).item;
        let ext = external(&mut store, "e");
        let other = external(&mut store, "o");
        store
            .queue_claim("x", session(&ext), &leased("e", 10_000), 100)
            .unwrap();
        store
            .queue_claim("x", session(&other), &leased("o", 10_000), 100)
            .unwrap();
        let records = kinds(&store).len();
        let t = store
            .session_touch(None, &ext.session_id, 1, 5_000)
            .unwrap();
        assert_eq!(t.renewed, 1);
        let until = |s: &Store, id: &str| s.queue_show(id, 5_000).unwrap().unwrap().lease_until_ms;
        assert_eq!(until(&store, &a.item_id), Some(15_000));
        assert_eq!(
            until(&store, &b.item_id),
            Some(10_100),
            "not the other session's"
        );
        assert_eq!(kinds(&store).len(), records, "no record");
        // Past the other's lease, its touch renews nothing: its claim reads
        // open, and stays so.
        let t = store
            .session_touch(None, &other.session_id, 1, 10_100)
            .unwrap();
        assert_eq!(t.renewed, 0);
        assert_eq!(
            store.queue_show(&b.item_id, 10_100).unwrap().unwrap().state,
            ItemState::Open
        );
        // Still live at 14_999 thanks to the renewal.
        assert_eq!(
            store.queue_show(&a.item_id, 14_999).unwrap().unwrap().state,
            ItemState::Claimed
        );
    }

    /// An external session holds its claims in every
    /// state but done, closed and interrupted, so its touch renews them in
    /// each: a session that moved from running to waiting, or one that
    /// claimed while planned, keeps its claim past the lease's first end.
    /// A managed session that isn't running still can't touch.
    #[test]
    fn an_external_session_that_isnt_running_renews_its_claims() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", None, 1), 1).item;
        let b = enqueue(&mut store, 1, &spec("b", None, 2), 1).item;
        let ext = external(&mut store, "e");
        store
            .queue_claim("x", session(&ext), &leased("e", 10_000), 100)
            .unwrap();
        move_to(&mut store, &ext.session_id, State::Waiting, |t| {
            t.reason = Some("answer".into());
        });
        let t = store
            .session_touch(None, &ext.session_id, None, 9_000)
            .unwrap();
        assert_eq!((t.written, t.renewed), (false, 1));
        let shown = store.queue_show(&a.item_id, 10_100).unwrap().unwrap();
        assert_eq!(shown.state, ItemState::Claimed, "past the old expiry");
        assert_eq!(shown.lease_until_ms, Some(19_000));
        // Its newest turn, if named, must match.
        assert!(matches!(
            store.session_touch(None, &ext.session_id, 2, 9_500),
            Err(SessionError::TurnMismatch { .. })
        ));
        // A planned external session claims and renews too.
        let spec_p = OpenSpec {
            key: "p".into(),
            kind: "worker".into(),
            owner: Owner::External,
            ..OpenSpec::default()
        };
        let planned = store
            .session_open("x", None, &spec_p, 1, || {
                "01a1e500-0000-7000-8000-00000000000p".into()
            })
            .unwrap()
            .session;
        store
            .queue_claim("x", session(&planned), &leased("p", 10_000), 100)
            .unwrap();
        let t = store
            .session_touch(None, &planned.session_id, None, 9_000)
            .unwrap();
        assert_eq!(t.renewed, 1);
        assert_eq!(
            store.queue_show(&b.item_id, 10_100).unwrap().unwrap().state,
            ItemState::Claimed
        );
        // Held, it still holds its claim and renews it.
        move_to(&mut store, &ext.session_id, State::Held, |t| {
            t.reason = Some("stop".into());
        });
        assert_eq!(
            store
                .session_touch(None, &ext.session_id, None, 9_600)
                .unwrap()
                .renewed,
            1,
            "held is live too"
        );
        // A managed session that isn't running can't touch, as before.
        let spec_m = OpenSpec {
            key: "m".into(),
            kind: "worker".into(),
            ..OpenSpec::default()
        };
        let m = store
            .session_open("svc", 1, &spec_m, 1, || {
                "01a1e500-0000-7000-8000-00000000000m".into()
            })
            .unwrap()
            .session;
        assert!(matches!(
            store.session_touch(1, &m.session_id, None, 9_700),
            Err(SessionError::BadTransition { .. })
        ));
    }

    /// K2 R4: only a claim's holder completes it; a non-holder's cancel is
    /// refused too, unless a person or the coordinator (the actor that
    /// booted the newest incarnation) makes it.
    #[test]
    fn only_the_holder_completes_and_a_person_or_the_coordinator_cancels() {
        let (_s, mut store) = booted();
        let ids: Vec<String> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|k| enqueue(&mut store, 1, &spec(k, None, 2), 1).item.item_id)
            .collect();
        let ext = external(&mut store, "e");
        let other = external(&mut store, "o");
        let named = |id: &str, by: &str| ClaimSpec {
            item_id: Some(id.into()),
            ..claim_spec(by, 1)
        };
        // a: the service's claim for no session, by `svc`.
        store
            .queue_claim("svc", 1, &named(&ids[0], "svc"), 2)
            .unwrap();
        // b, c, d, e: the external session's.
        for id in &ids[1..] {
            store
                .queue_claim("x", session(&ext), &named(id, "e"), 2)
                .unwrap();
        }
        let not_holder = |e: QueueError| assert!(matches!(e, QueueError::NotHolder { .. }), "{e}");
        // A claim for no session: its `by` (the actor by default) holds it.
        not_holder(
            store
                .queue_complete("lane", 1, &ids[0], None, None, 3)
                .unwrap_err(),
        );
        not_holder(
            store
                .queue_complete("svc", session(&ext), &ids[0], Some("svc"), None, 3)
                .unwrap_err(),
        );
        store
            .queue_complete("lane", 1, &ids[0], Some("svc"), None, 3)
            .unwrap();
        // Its completion replays for its holder only.
        assert!(
            store
                .queue_complete("svc", 1, &ids[0], None, None, 4)
                .unwrap()
                .replayed
        );
        not_holder(
            store
                .queue_complete("lane", 1, &ids[0], None, None, 4)
                .unwrap_err(),
        );
        // A session's claim: the service, the coordinator included, and
        // another session can't complete it; another session can't cancel it.
        not_holder(
            store
                .queue_complete("svc", 1, &ids[1], Some("e"), None, 5)
                .unwrap_err(),
        );
        not_holder(
            store
                .queue_complete("x", session(&other), &ids[1], Some("e"), None, 5)
                .unwrap_err(),
        );
        not_holder(
            store
                .queue_cancel("x", session(&other), &ids[1], None, None, 5)
                .unwrap_err(),
        );
        not_holder(
            store
                .queue_cancel("lane", 1, &ids[1], None, None, 5)
                .unwrap_err(),
        );
        assert_eq!(row(&store, &ids[1]).0, "claimed", "nothing moved");
        // Its holder completes and cancels it.
        store
            .queue_complete("x", session(&ext), &ids[1], None, None, 6)
            .unwrap();
        store
            .queue_cancel("x", session(&ext), &ids[2], None, None, 6)
            .unwrap();
        // A person cancels it, and so does the coordinator; neither completes it.
        not_holder(
            store
                .queue_complete("human:peer", 1, &ids[3], None, None, 7)
                .unwrap_err(),
        );
        let gone = store
            .queue_cancel("human:peer", 1, &ids[3], None, Some("stale"), 7)
            .unwrap();
        assert_eq!(gone.item.state, ItemState::Cancelled);
        store
            .queue_cancel("svc", 1, &ids[4], None, None, 7)
            .unwrap();
        assert_eq!(row(&store, &ids[4]).0, "cancelled");
    }

    /// The lease columns came after the queue: a store whose queue has
    /// none reads every claim as managed, and its next write adds them.
    #[test]
    fn a_queue_from_before_the_lease_columns_reads_and_upgrades() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", Some("l-one"), 2), 1).item;
        store
            .queue_claim("svc", 1, &claim_spec("svc", 1), 2)
            .unwrap();
        store
            .conn
            .execute_batch(
                "DROP INDEX queue_items_leases; DROP INDEX queue_items_sessions;
                 ALTER TABLE queue_items DROP COLUMN claim_session;
                 ALTER TABLE queue_items DROP COLUMN lease_ms;
                 ALTER TABLE queue_items DROP COLUMN lease_until_ms;",
            )
            .unwrap();
        assert!(!has_leases(&store.conn).unwrap());
        let shown = store.queue_show(&a.item_id, 3).unwrap().unwrap();
        assert_eq!(
            (shown.state, shown.claim_incarnation),
            (ItemState::Claimed, Some(1))
        );
        assert_eq!(shown.claim_session, None);
        assert_eq!(ids(&store, vec![ItemState::Claimed]), [a.item_id.as_str()]);
        assert_eq!(work_at(&store, "l-one", 3).in_flight, 1);
        assert!(!has_leases(&store.conn).unwrap(), "reads never alter");
        // A boot re-opens the claim and adds the columns.
        let boot = store.session_boot("svc", "boot-a", Some(2), 4).unwrap();
        assert_eq!(boot.requeued.len(), 1);
        assert!(has_leases(&store.conn).unwrap());
        let ext = external(&mut store, "e");
        let got = store
            .queue_claim("x", session(&ext), &leased("e", 5_000), 5)
            .unwrap();
        assert_eq!(got.items[0].lease_until_ms, Some(5_005));
    }

    #[test]
    fn every_change_appends_one_transition_record() {
        let (_s, mut store) = booted();
        let a = enqueue(&mut store, 1, &spec("a", None, 2), 1).item.item_id;
        store
            .queue_claim("svc", 1, &claim_spec("svc", 1), 2)
            .unwrap();
        store.queue_complete("svc", 1, &a, None, None, 3).unwrap();
        let queue: Vec<String> = kinds(&store)
            .into_iter()
            .filter(|k| k == TRANSITION)
            .collect();
        assert_eq!(queue.len(), 3);
    }

    /// Schema "9" earliest-due query: covers empty queues,
    /// immediate-due items, future-due items, handler filtering, tie-breaking,
    /// and uses the partial due indexes without a full-table scan.
    #[test]
    fn earliest_due_covers_empty_immediate_future_handler_filters_and_uses_index() {
        // 1. Fresh store with no queue tables returns None cleanly.
        let (_empty_s, empty_store) = store();
        assert_eq!(
            empty_store
                .queue_earliest_due(&DueFilter::default(), 1_000)
                .unwrap(),
            None
        );

        let (_s, mut store) = booted();
        // 2. Open item without a deadline is not a scheduled wakeup.
        enqueue(&mut store, 1, &spec("no-due", None, 0), 10);
        assert_eq!(
            store
                .queue_earliest_due(&DueFilter::default(), 1_000)
                .unwrap(),
            None
        );

        let with_due = |key: &str, handler: &str, priority: u8, deadline: u64| EnqueueSpec {
            key: key.into(),
            kind: "interrupted".into(),
            class: "resume".into(),
            priority,
            subject: format!("ses-{key}"),
            handler: handler.into(),
            agent: None,
            deadline_ms: Some(deadline),
        };

        let imm = enqueue(&mut store, 1, &with_due("imm", "turn-resume", 2, 500), 11).item;
        let bound = enqueue(&mut store, 1, &with_due("bound", "rule", 2, 1_000), 12).item;
        let fut_low = enqueue(
            &mut store,
            1,
            &with_due("fut-low", "turn-resume", 3, 2_000),
            13,
        )
        .item;
        let fut_hi = enqueue(
            &mut store,
            1,
            &with_due("fut-hi", "turn-resume", 1, 2_000),
            14,
        )
        .item;
        let esc = enqueue(&mut store, 1, &with_due("esc", "escalate", 2, 2_500), 15).item;

        // `Any`: returns immediate-due item first with `due_now == true`.
        let any = store
            .queue_earliest_due(&DueFilter::default(), 1_000)
            .unwrap()
            .unwrap();
        assert_eq!(any.deadline_ms, 500);
        assert!(any.due_now);
        assert_eq!(any.item.item_id, imm.item_id);

        // `Ready`: includes <= now_ms; for `rule` returns boundary item at 1_000.
        let ready_rule = store
            .queue_earliest_due(
                &DueFilter {
                    handlers: vec!["rule".into()],
                    due: DueState::Ready,
                    ..DueFilter::default()
                },
                1_000,
            )
            .unwrap()
            .unwrap();
        assert_eq!(ready_rule.deadline_ms, 1_000);
        assert!(ready_rule.due_now);
        assert_eq!(ready_rule.item.item_id, bound.item_id);

        // `Ready` for `escalate` (only future item at 2_500) returns None.
        assert_eq!(
            store
                .queue_earliest_due(
                    &DueFilter {
                        handlers: vec!["escalate".into()],
                        due: DueState::Ready,
                        ..DueFilter::default()
                    },
                    1_000
                )
                .unwrap(),
            None
        );

        // `Future`: skips <= 1_000 and breaks ties at 2_000 by priority (1 before 3).
        let future = store
            .queue_earliest_due(
                &DueFilter {
                    handlers: vec!["turn-resume".into()],
                    due: DueState::Future,
                    ..DueFilter::default()
                },
                1_000,
            )
            .unwrap()
            .unwrap();
        assert_eq!(future.deadline_ms, 2_000);
        assert!(!future.due_now);
        assert_eq!(future.item.item_id, fut_hi.item_id);
        assert_ne!(future.item.item_id, fut_low.item_id);

        // Multi-handler filter picks minimum across requested handlers.
        let multi = store
            .queue_earliest_due(
                &DueFilter {
                    handlers: vec!["escalate".into(), "rule".into()],
                    due: DueState::Future,
                    ..DueFilter::default()
                },
                1_000,
            )
            .unwrap()
            .unwrap();
        assert_eq!(multi.deadline_ms, 2_500);
        assert_eq!(multi.item.item_id, esc.item_id);

        // Future query past all deadlines returns None cleanly.
        assert_eq!(
            store
                .queue_earliest_due(
                    &DueFilter {
                        due: DueState::Future,
                        ..DueFilter::default()
                    },
                    3_000
                )
                .unwrap(),
            None
        );

        // Invalid handler token is rejected fail-closed.
        assert!(matches!(
            store.queue_earliest_due(
                &DueFilter {
                    handlers: vec!["BAD HANDLER".into()],
                    ..DueFilter::default()
                },
                1_000
            ),
            Err(QueueError::Field {
                field: "handler",
                ..
            })
        ));

        // Distinct handler cap: 64 distinct handlers succeeds (even with
        // duplicates), while 65 distinct handlers fails with `QueueError::Field`.
        let sixty_four: Vec<String> = (0..MAX_DUE_HANDLERS)
            .map(|n| format!("h-{n}"))
            .chain(std::iter::once("h-0".into()))
            .collect();
        assert_eq!(
            store
                .queue_earliest_due(
                    &DueFilter {
                        handlers: sixty_four,
                        ..DueFilter::default()
                    },
                    1_000,
                )
                .unwrap(),
            None
        );
        let sixty_five: Vec<String> = (0..=MAX_DUE_HANDLERS).map(|n| format!("h-{n}")).collect();
        assert!(matches!(
            store.queue_earliest_due(
                &DueFilter {
                    handlers: sixty_five,
                    ..DueFilter::default()
                },
                1_000,
            ),
            Err(QueueError::Field {
                field: "handler",
                ..
            })
        ));

        // Verify EXPLAIN QUERY PLAN on the EXACT production SQL generated by
        // `due::build_due_query` for 0, 1, and 3 handlers: every open arm uses
        // the partial due index, both stranded arms use `queue_items_claims`
        // and `queue_items_leases`, with ZERO `SCAN queue_items` and ZERO
        // `TEMP B-TREE` (F3 + F10).
        let live_now = live(&store.conn, 1_000).unwrap();
        for (handlers, lo, hi, want_index) in [
            (vec![], Some(1_000_i64), None, "queue_items_due_all"),
            (
                vec!["turn-resume"],
                Some(1_000),
                Some(3_000),
                "queue_items_due",
            ),
            (
                vec!["escalate", "rule", "turn-resume"],
                Some(1_000),
                None,
                "queue_items_due",
            ),
        ] {
            let set: std::collections::BTreeSet<&str> = handlers.into_iter().collect();
            let (prod_sql, args) = due::build_due_query(&set, lo, hi, &live_now);
            let explain_sql = format!("EXPLAIN QUERY PLAN {prod_sql}");
            let plan: Vec<String> = store
                .conn
                .prepare(&explain_sql)
                .unwrap()
                .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let joined = plan.join(" | ");
            let want_seeks = set.len().max(1);
            let search_needle = format!("SEARCH queue_items USING INDEX {want_index}");
            let got_seeks = plan
                .iter()
                .filter(|line| line.contains(&search_needle))
                .count();
            assert_eq!(
                got_seeks, want_seeks,
                "expected {want_seeks} indexed seeks ({search_needle}) in production plan: {joined}"
            );
            assert_eq!(
                plan.iter()
                    .filter(
                        |line| line.contains("SEARCH queue_items USING INDEX queue_items_claims")
                    )
                    .count(),
                1,
                "expected 1 indexed seek on queue_items_claims in production plan: {joined}"
            );
            assert_eq!(
                plan.iter()
                    .filter(
                        |line| line.contains("SEARCH queue_items USING INDEX queue_items_leases")
                    )
                    .count(),
                1,
                "expected 1 indexed seek on queue_items_leases in production plan: {joined}"
            );
            assert!(
                !joined.contains("SCAN queue_items"),
                "unexpected table scan in production plan: {joined}"
            );
            assert!(
                !joined.contains("TEMP B-TREE"),
                "unexpected temp sort in production plan: {joined}"
            );
        }
    }

    /// Schema "9" earliest-due query (negative): cancelled, completed, live claimed-and-in-flight,
    /// and mismatched-handler items are NEVER returned as the next due wakeup;
    /// an expired external claim (stranded) reads as claimable `open`.
    #[test]
    fn earliest_due_excludes_done_cancelled_live_claimed_and_mismatched_handlers() {
        let (_s, mut store) = booted();
        let make = |key: &str, handler: &str, deadline: u64| EnqueueSpec {
            key: key.into(),
            kind: "interrupted".into(),
            class: "resume".into(),
            priority: 2,
            subject: format!("ses-{key}"),
            handler: handler.into(),
            agent: None,
            deadline_ms: Some(deadline),
        };

        let done_item = enqueue(&mut store, 1, &make("done", "turn-resume", 100), 1).item;
        let cancel_item = enqueue(&mut store, 1, &make("cancel", "turn-resume", 150), 2).item;
        let claimed_managed = enqueue(&mut store, 1, &make("claimed", "turn-resume", 200), 3).item;
        let claimed_ext = enqueue(&mut store, 1, &make("ext", "turn-resume", 250), 4).item;
        let _wrong_handler = enqueue(&mut store, 1, &make("other", "other-handler", 300), 5).item;
        let open_target = enqueue(&mut store, 1, &make("open", "turn-resume", 900), 6).item;

        // Complete `done_item`.
        store
            .queue_claim(
                "svc",
                1,
                &ClaimSpec {
                    by: "svc".into(),
                    item_id: Some(done_item.item_id.clone()),
                    limit: 1,
                    ..ClaimSpec::default()
                },
                10,
            )
            .unwrap();
        store
            .queue_complete("svc", 1, &done_item.item_id, None, None, 11)
            .unwrap();

        // Cancel `cancel_item`.
        store
            .queue_cancel("svc", 1, &cancel_item.item_id, None, Some("stale"), 12)
            .unwrap();

        // Keep `claimed_managed` live and in-flight under incarnation 1.
        store
            .queue_claim(
                "svc",
                1,
                &ClaimSpec {
                    by: "svc".into(),
                    item_id: Some(claimed_managed.item_id.clone()),
                    limit: 1,
                    ..ClaimSpec::default()
                },
                13,
            )
            .unwrap();

        // Keep `claimed_ext` live under an external session lease until t = 5_014.
        let ext = external(&mut store, "ext-holder");
        store
            .queue_claim(
                "x",
                session(&ext),
                &ClaimSpec {
                    by: "x".into(),
                    item_id: Some(claimed_ext.item_id.clone()),
                    lease_ms: Some(5_000),
                    limit: 1,
                    ..ClaimSpec::default()
                },
                14,
            )
            .unwrap();

        // At t = 50, every earlier `turn-resume` item is done/cancelled/live-claimed,
        // so ONLY `open_target` (deadline 900) is returned!
        let filter = DueFilter {
            handlers: vec!["turn-resume".into()],
            due: DueState::Any,
            ..DueFilter::default()
        };
        let found = store.queue_earliest_due(&filter, 50).unwrap().unwrap();
        assert_eq!(found.deadline_ms, 900);
        assert!(!found.due_now);
        assert_eq!(found.item.item_id, open_target.item_id);

        // Once the external lease expires at t = 6_000, `claimed_ext` (deadline 250)
        // is immediately returned as claimable `open` (`requeue`) with NO prior
        // write or reap, matching `queue_list`/`queue_show`/`queue_summary` (F10).
        let expired = store.queue_earliest_due(&filter, 6_000).unwrap().unwrap();
        assert_eq!(expired.deadline_ms, 250);
        assert!(expired.due_now);
        assert_eq!(expired.item.item_id, claimed_ext.item_id);
        assert_eq!(expired.item.state, ItemState::Open);
        assert_eq!(expired.item.reason.as_deref(), Some(REQUEUE));

        // Similarly, a managed claim left under an older incarnation (e.g. a
        // pre-queue boot minted incarnation 2 without requeuing) is returned as
        // claimable `open` (`requeue`) without any prior write/reap (F10),
        // beating `claimed_ext` (250) because `claimed_managed` has deadline 200.
        store
            .conn
            .execute(
                "INSERT INTO session_incarnations (incarnation, boot_id, pid, actor, started_ms)
                 VALUES (2, 'boot-b', 2, 'svc', 6001)",
                [],
            )
            .unwrap();
        let stranded_managed = store.queue_earliest_due(&filter, 6_002).unwrap().unwrap();
        assert_eq!(stranded_managed.deadline_ms, 200);
        assert!(stranded_managed.due_now);
        assert_eq!(stranded_managed.item.item_id, claimed_managed.item_id);
        assert_eq!(stranded_managed.item.state, ItemState::Open);
        assert_eq!(stranded_managed.item.reason.as_deref(), Some(REQUEUE));
    }
}
