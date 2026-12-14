//! Session and turn records: the per-graph index of agent sessions, the
//! processes (turns) each ran, and the service incarnations that may
//! write them.
//!
//! - A session is one agent context; a turn is one process it ran. Only a
//!   `starting` or `running` session has a process, and its open turn.
//! - Every change is checked against one transition table ([`allowed`]),
//!   and appends one `session.transition` record in the same transaction,
//!   which the event stream carries as `mdkg.session.<to>`.
//! - A session has an [`Owner`]: `managed` (the agent service runs its
//!   processes; the default) or `external` (an attached harness session
//!   the service didn't start, such as a Claude Code or Codex session a
//!   person opened).
//! - A managed session's writer is fenced: [`Store::session_boot`] mints
//!   the store's next incarnation, and every write to a managed session
//!   must name the newest one, so a writer from an older incarnation (a
//!   service that was replaced, or lost its machine to a reboot) changes
//!   nothing. The boot settles what the old incarnation left with a
//!   process: each managed `starting` or `running` session becomes
//!   `interrupted` (`gap` for a start never confirmed, `boot` after a
//!   reboot, else `restart`), and re-opens the queue items older
//!   incarnations had claimed ([`crate::queue`]).
//! - An external session's process isn't the service's, so a boot leaves
//!   it alone, and its writes are fenced by its own id and state (the
//!   transition table, its open turn) rather than by the incarnation: it
//!   keeps working across a service restart. Its records carry the
//!   store's newest incarnation, or 0 before the first boot.
//! - The tables are created by the first session write
//!   (`CREATE TABLE IF NOT EXISTS`), with no store schema change: a store
//!   with none reads as no sessions, and a build that predates them never
//!   reads or writes them. The `owner` column came later, added by the
//!   first session write that finds it missing (a guarded `ALTER`): it is
//!   nullable, a missing or null owner reads as managed, and a build that
//!   predates it names its columns, so it reads and writes the rows as
//!   before.

use std::collections::BTreeMap;
use std::fmt;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use crate::store::{Store, StoreError};

mod abandon;
pub use abandon::Abandonment;
pub(crate) use abandon::create_schema_10;
mod boot;
pub use boot::{
    BOOT_DISPOSITION_CLEAR, BootDispositionKind, BootDispositionRow, BootDispositionSpec,
    SessionShown,
};
#[cfg(test)]
mod lane_tests;
pub mod pages;
mod reclaim;
pub use reclaim::{
    ReclaimTxOutcome, TransitionTx, TransitionWithError, TransitionWithOutcome, VetCommitOutcome,
};

/// Creates Schema "9"'s `session_boot_dispositions` table inside `finish_open`.
pub(crate) fn create_schema_9(conn: &Connection) -> Result<(), StoreError> {
    boot::create(conn)
}

/// The record kind of every session transition.
pub const TRANSITION: &str = "session.transition";
/// The record kind of a new incarnation.
pub const BOOT: &str = "session.boot";

/// How often a running turn's `last_output_ms` is written at most.
pub const TOUCH_EVERY_MS: u64 = 60_000;

/// The exit a turn gets when a boot settles it.
pub const LOST: &str = "lost";

/// The exit a turn gets when the caller names none.
pub const ENDED: &str = "ended";

/// The session type a lane is for: a task holds one live session of each
/// other type, and one live reviewer session per lane.
pub const REVIEWER: &str = "reviewer";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_incarnations (
    incarnation INTEGER PRIMARY KEY,
    boot_id TEXT NOT NULL,
    pid INTEGER,
    actor TEXT NOT NULL,
    started_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    open_key TEXT NOT NULL UNIQUE,
    type TEXT NOT NULL,
    flow TEXT,
    task TEXT,
    reports_to TEXT,
    harness TEXT,
    model TEXT,
    effort TEXT,
    harness_session TEXT,
    harness_session_reason TEXT,
    cwd TEXT,
    branch TEXT,
    head TEXT,
    state TEXT NOT NULL,
    reason TEXT,
    wait_on TEXT,
    turn INTEGER NOT NULL,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    closed_ms INTEGER,
    open_context TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_state ON sessions (state);
CREATE INDEX IF NOT EXISTS sessions_task ON sessions (task, type);
CREATE TABLE IF NOT EXISTS session_turns (
    session_id TEXT NOT NULL,
    turn INTEGER NOT NULL,
    launch_key TEXT NOT NULL,
    incarnation INTEGER NOT NULL,
    pid INTEGER,
    pid_start TEXT,
    boot_id TEXT,
    started_ms INTEGER NOT NULL,
    running_ms INTEGER,
    last_output_ms INTEGER,
    ended_ms INTEGER,
    exit TEXT,
    PRIMARY KEY (session_id, turn),
    UNIQUE (session_id, launch_key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS session_released (
    session_id TEXT NOT NULL,
    scope TEXT NOT NULL,
    owner TEXT NOT NULL,
    mode TEXT NOT NULL,
    node TEXT,
    branch TEXT,
    lease TEXT NOT NULL,
    released_ms INTEGER NOT NULL,
    PRIMARY KEY (session_id, lease)
) WITHOUT ROWID;
";

/// What `open` records about a new session. Every field but `key` and
/// `kind` is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenSpec {
    /// The caller's idempotency key.
    pub key: String,
    /// The session's type, a token the caller's flows name.
    pub kind: String,
    /// Who runs its processes; managed unless the caller says external.
    pub owner: Owner,
    pub flow: Option<String>,
    /// The node the session is assigned, as its id.
    pub task: Option<String>,
    /// A reviewer session's lane (the reviewer agent it runs), an agent
    /// name ([`mdkg_session::state::check_name`]): only for a session of
    /// type [`REVIEWER`]. Lanes let one task hold a live reviewer session
    /// per lane ([`Store::session_open`]).
    pub lane: Option<String>,
    pub reports_to: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub harness_session: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
}

/// One move of a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransitionSpec {
    pub session_id: String,
    pub to: Option<State>,
    /// If set, refuse the move unless the session is currently in this state.
    pub expected_from: Option<State>,
    /// If set, refuse the move unless the session's current turn matches.
    pub expected_turn: Option<u64>,
    pub reason: Option<String>,
    /// Required together, exclusively for done/abandoned.
    pub cause: Option<String>,
    pub attestation: Option<String>,
    /// What a `waiting` session waits on.
    pub wait_on: Option<String>,
    /// The launch key: required for `starting`.
    pub key: Option<String>,
    /// The open turn: required for `running`.
    pub turn: Option<u64>,
    pub pid: Option<u32>,
    pub pid_start: Option<String>,
    pub boot_id: Option<String>,
    /// How the open turn ended, when this move ends it.
    pub exit: Option<String>,
    pub harness_session: Option<String>,
    /// Why `harness_session` was replaced or cleared: required to replace
    /// one, and to clear it.
    pub harness_session_reason: Option<String>,
    /// Clears `harness_session` to none, recording
    /// `harness_session_reason`: a harness session the caller gave up (a
    /// resume that conflicted), where leaving `harness_session` out keeps
    /// the old one.
    pub clear_harness_session: bool,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
    /// For a move to `waiting`: leases of the session's to release and
    /// remember, so a later resume claims them again
    /// ([`Store::session_released`]).
    pub park: Vec<String>,
    /// Clear any pending durable boot disposition for this session inside the
    /// same transaction (terminal moves to `done`/`closed` always clear it).
    pub clear_boot_disposition: bool,
}

/// A lease a waiting session gave up, to claim again when it resumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parked {
    pub scope: String,
    pub owner: String,
    pub mode: mdkg_coord::Mode,
    pub node: Option<String>,
    pub branch: Option<String>,
    /// The lease that was released.
    pub lease: String,
    pub released_ms: u64,
}

/// A session as its row holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    /// Projected from the immutable receipt, including after closure.
    pub abandonment_cause: Option<String>,
    pub session_id: String,
    pub open_key: String,
    pub kind: String,
    /// Fixed at open; a row from before the column reads as managed.
    pub owner: Owner,
    pub flow: Option<String>,
    pub task: Option<String>,
    /// A reviewer session's lane, fixed at open; none for a row from
    /// before the column.
    pub lane: Option<String>,
    pub reports_to: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub harness_session: Option<String>,
    pub harness_session_reason: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub state: State,
    pub reason: Option<String>,
    pub wait_on: Option<String>,
    /// Its newest turn's number; 0 before its first.
    pub turn: u64,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub closed_ms: Option<u64>,
}

/// A turn (one process) as its row holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRow {
    pub session_id: String,
    pub turn: u64,
    pub launch_key: String,
    pub incarnation: u64,
    pub pid: Option<u32>,
    pub pid_start: Option<String>,
    pub boot_id: Option<String>,
    pub started_ms: u64,
    pub running_ms: Option<u64>,
    pub last_output_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub exit: Option<String>,
}

/// An incarnation as its row holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incarnation {
    pub incarnation: u64,
    pub boot_id: String,
    pub pid: Option<u32>,
    pub actor: String,
    pub started_ms: u64,
}

/// One session a boot moved to `interrupted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    pub session_id: String,
    pub from: State,
    pub reason: String,
    pub turn: u64,
    pub seq: u64,
}

/// What a boot did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Booted {
    pub incarnation: Incarnation,
    /// The incarnation it replaced, if any.
    pub previous: Option<Incarnation>,
    pub settled: Vec<Settled>,
    /// The queue items older incarnations had claimed, now open again.
    pub requeued: Vec<crate::queue::Requeued>,
    /// The caller-validated boot dispositions persisted in this boot transaction.
    pub dispositions: Vec<BootDispositionRow>,
    /// The `session.boot` record's seq.
    pub seq: u64,
}

/// What an open or a transition did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub receipt: Option<Abandonment>,
    pub session: SessionRow,
    /// The turn the move started, confirmed or ended, if any.
    pub turn: Option<TurnRow>,
    /// The state before; `None` for an open.
    pub from: Option<State>,
    /// The key was used before: nothing was written.
    pub replayed: bool,
    /// The record's seq; `None` when nothing was written.
    pub seq: Option<u64>,
    /// The leases the move released, in id order: every one the session
    /// held for a move to `done`, the parked ones for `waiting`.
    pub released: Vec<String>,
}

/// What a touch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Touched {
    /// The turn's `last_output_ms` was written: at most once every
    /// [`TOUCH_EVERY_MS`].
    pub written: bool,
    /// The queue claims whose leases it renewed.
    pub renewed: u64,
}

/// Which sessions a list returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub states: Vec<State>,
    /// Only those not `done` or `closed`.
    pub live: bool,
    pub task: Option<String>,
    pub kind: Option<String>,
    /// Only sessions with a pending durable boot disposition.
    pub has_boot_disposition: bool,
}

/// The session columns [`session_row`] reads, ending with `$owner` and
/// `$lane`: each its column, or `NULL` on a store no session write has
/// added it to yet ([`session_columns`]).
macro_rules! session_columns {
    ($owner:literal, $lane:literal) => {
        concat!(
            "session_id, open_key, type, flow, task, reports_to, harness, model, effort, \
             harness_session, harness_session_reason, cwd, branch, head, state, reason, \
             wait_on, turn, created_ms, updated_ms, closed_ms, ",
            $owner,
            ", ",
            $lane
        )
    };
}

mod checks;
mod finish;
mod ops;
mod rows;
mod states;
#[cfg(test)]
mod tests;
use checks::*;
use finish::*;
pub use finish::{Holdable, may_hold};
pub use ops::SessionIndex;
use rows::*;
pub(crate) use rows::{booted, fence, newest, writer_of};
pub use states::{Owner, SessionError, State, allowed, token};
