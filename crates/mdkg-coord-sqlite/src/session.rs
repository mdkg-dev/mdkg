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

mod boot;
pub use boot::{
    BOOT_DISPOSITION_CLEAR, BootDispositionKind, BootDispositionRow, BootDispositionSpec,
    SessionShown,
};
pub mod pages;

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

/// A session's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    Planned,
    Starting,
    Running,
    Waiting,
    Done,
    Closed,
    Interrupted,
    Held,
    Parked,
}

impl State {
    pub const ALL: [State; 9] = [
        State::Planned,
        State::Starting,
        State::Running,
        State::Waiting,
        State::Done,
        State::Closed,
        State::Interrupted,
        State::Held,
        State::Parked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            State::Planned => "planned",
            State::Starting => "starting",
            State::Running => "running",
            State::Waiting => "waiting",
            State::Done => "done",
            State::Closed => "closed",
            State::Interrupted => "interrupted",
            State::Held => "held",
            State::Parked => "parked",
        }
    }

    pub fn parse(text: &str) -> Option<State> {
        State::ALL.into_iter().find(|s| s.as_str() == text)
    }

    pub(crate) fn event_type(self) -> &'static str {
        use mdkg_format::event_type as kind;
        match self {
            State::Planned => kind::SESSION_PLANNED,
            State::Starting => kind::SESSION_STARTING,
            State::Running => kind::SESSION_RUNNING,
            State::Waiting => kind::SESSION_WAITING,
            State::Done => kind::SESSION_DONE,
            State::Closed => kind::SESSION_CLOSED,
            State::Interrupted => kind::SESSION_INTERRUPTED,
            State::Held => kind::SESSION_HELD,
            State::Parked => kind::SESSION_PARKED,
        }
    }

    /// Whether the session has a process (an open turn).
    pub fn has_process(self) -> bool {
        matches!(self, State::Starting | State::Running)
    }

    /// Whether the session still counts as live: not `done` or `closed`.
    pub fn live(self) -> bool {
        !matches!(self, State::Done | State::Closed)
    }

    /// Whether an external session in this state may hold queue claims
    /// ([`crate::queue`]): not `done`, `closed` or `interrupted`. Its
    /// touch renews their leases in any of these states.
    pub fn holds_claims(self) -> bool {
        !matches!(self, State::Done | State::Closed | State::Interrupted)
    }

    /// The reasons a move to this state takes: `Some(list)` for a fixed
    /// set, `Some(&[])` for none, `None` for any short token.
    pub fn reasons(self) -> Option<&'static [&'static str]> {
        match self {
            State::Waiting => Some(&["review", "answer", "wave", "lease", "escalation"]),
            State::Done => Some(&["merge_ready", "verdict", "report", "abandoned"]),
            State::Parked => Some(&["stop", "usage"]),
            State::Interrupted | State::Held => None,
            State::Planned | State::Starting | State::Running | State::Closed => Some(&[]),
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who runs a session's processes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owner {
    /// The agent service: its writes are fenced by the incarnation, and a
    /// boot interrupts what it left running.
    #[default]
    Managed,
    /// An attached session the service didn't start: fenced by its own id
    /// and state, and left alone by a boot.
    External,
}

impl Owner {
    pub const ALL: [Owner; 2] = [Owner::Managed, Owner::External];

    pub fn as_str(self) -> &'static str {
        match self {
            Owner::Managed => "managed",
            Owner::External => "external",
        }
    }

    pub fn parse(text: &str) -> Option<Owner> {
        Owner::ALL.into_iter().find(|o| o.as_str() == text)
    }
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The transition table: whether a session in `from` may move to `to`.
pub fn allowed(from: State, to: State) -> bool {
    use State::*;
    match from {
        Planned => matches!(to, Starting | Held | Parked | Done),
        Starting => matches!(to, Running | Interrupted),
        Running => matches!(to, Waiting | Done | Interrupted | Held | Parked),
        Waiting => matches!(to, Starting | Waiting | Done | Held | Parked),
        Interrupted => matches!(to, Starting | Held | Parked | Done),
        Held => matches!(to, Starting | Parked | Done),
        Parked => matches!(to, Starting | Parked | Held | Done),
        Done => matches!(to, Closed),
        Closed => false,
    }
}

/// A short token: 1 to 64 lowercase ASCII letters, digits, `_` or `-`.
pub fn token(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Why a session write changed nothing.
#[derive(Debug)]
pub enum SessionError {
    /// No incarnation was ever booted in this store.
    NoIncarnation,
    /// The write named an incarnation that isn't the newest.
    StaleIncarnation {
        given: u64,
        current: u64,
    },
    /// No session has this id.
    NotFound(String),
    /// The transition table refuses this move.
    BadTransition {
        from: State,
        to: State,
    },
    /// The reason doesn't fit the state moved to.
    BadReason {
        to: State,
        reason: Option<String>,
    },
    /// A field the move needs is missing, or isn't well formed.
    Field {
        field: &'static str,
        why: String,
    },
    /// An open key was used before, for a session with other fields.
    KeyReused {
        session_id: String,
    },
    /// A live session already has this task and type.
    TaskBusy {
        session_id: String,
    },
    /// `running` named a turn that isn't the session's open one.
    TurnMismatch {
        given: u64,
        current: u64,
    },
    Store(StoreError),
    /// The lease engine refused a release the move needed.
    Lease(mdkg_coord::Error),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoIncarnation => f.write_str("no service incarnation was booted in this store"),
            Self::StaleIncarnation { given, current } => write!(
                f,
                "incarnation {given} is not the store's newest ({current}): its writer was replaced"
            ),
            Self::NotFound(id) => write!(f, "no session {id}"),
            Self::BadTransition { from, to } => {
                write!(f, "a {from} session can't move to {to}")
            }
            Self::BadReason { to, reason: None } => write!(f, "a move to {to} needs a reason"),
            Self::BadReason {
                to,
                reason: Some(_),
            } => match to.reasons() {
                Some([]) => write!(f, "a move to {to} takes no reason"),
                Some(list) => write!(f, "a move to {to} takes one of: {}", list.join(", ")),
                None => write!(f, "a {to} reason is a short lowercase token"),
            },
            Self::Field { field, why } => write!(f, "`{field}` {why}"),
            Self::KeyReused { session_id } => write!(
                f,
                "the open key was used for session {session_id}, with other fields"
            ),
            Self::TaskBusy { session_id } => write!(
                f,
                "session {session_id} is live with the same task and type"
            ),
            Self::TurnMismatch { given, current } => {
                write!(f, "turn {given} isn't the session's open turn ({current})")
            }
            Self::Store(e) => write!(f, "{e}"),
            Self::Lease(e) => write!(f, "{e}"),
        }
    }
}

impl From<StoreError> for SessionError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<rusqlite::Error> for SessionError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(e.into())
    }
}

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
    pub reason: Option<String>,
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
    pub session_id: String,
    pub open_key: String,
    pub kind: String,
    /// Fixed at open; a row from before the column reads as managed.
    pub owner: Owner,
    pub flow: Option<String>,
    pub task: Option<String>,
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

/// The session columns [`session_row`] reads, ending with `$owner`: the
/// `owner` column, or `NULL` on a store no session write has added it to
/// yet ([`session_columns`]).
macro_rules! session_columns {
    ($owner:literal) => {
        concat!(
            "session_id, open_key, type, flow, task, reports_to, harness, model, effort, \
             harness_session, harness_session_reason, cwd, branch, head, state, reason, \
             wait_on, turn, created_ms, updated_ms, closed_ms, ",
            $owner
        )
    };
}

/// Whether the sessions table has its `owner` column yet.
fn has_owner(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'owner'")?
        .exists([])?)
}

/// The columns a session read selects on `conn`: a store a build before
/// the `owner` column wrote, and no session write of this build has
/// touched since, reads every row as managed.
fn session_columns(conn: &Connection) -> Result<&'static str, StoreError> {
    Ok(if has_owner(conn)? {
        session_columns!("owner")
    } else {
        session_columns!("NULL")
    })
}

const TURN_COLUMNS: &str = "session_id, turn, launch_key, incarnation, pid, pid_start, boot_id, \
     started_ms, running_ms, last_output_ms, ended_ms, exit";

fn u(n: i64) -> u64 {
    u64::try_from(n).unwrap_or_default()
}

fn ou(n: Option<i64>) -> Option<u64> {
    n.map(u)
}

fn i(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn session_row(r: &Row<'_>) -> rusqlite::Result<SessionRow> {
    let state: String = r.get(14)?;
    Ok(SessionRow {
        session_id: r.get(0)?,
        open_key: r.get(1)?,
        kind: r.get(2)?,
        flow: r.get(3)?,
        task: r.get(4)?,
        reports_to: r.get(5)?,
        harness: r.get(6)?,
        model: r.get(7)?,
        effort: r.get(8)?,
        harness_session: r.get(9)?,
        harness_session_reason: r.get(10)?,
        cwd: r.get(11)?,
        branch: r.get(12)?,
        head: r.get(13)?,
        state: State::parse(&state).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                14,
                rusqlite::types::Type::Text,
                format!("unknown session state {state:?}").into(),
            )
        })?,
        reason: r.get(15)?,
        wait_on: r.get(16)?,
        turn: u(r.get(17)?),
        created_ms: u(r.get(18)?),
        updated_ms: u(r.get(19)?),
        closed_ms: ou(r.get(20)?),
        owner: match r.get::<_, Option<String>>(21)? {
            None => Owner::Managed,
            Some(text) => Owner::parse(&text).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    21,
                    rusqlite::types::Type::Text,
                    format!("unknown session owner {text:?}").into(),
                )
            })?,
        },
    })
}

fn turn_row(r: &Row<'_>) -> rusqlite::Result<TurnRow> {
    Ok(TurnRow {
        session_id: r.get(0)?,
        turn: u(r.get(1)?),
        launch_key: r.get(2)?,
        incarnation: u(r.get(3)?),
        pid: r
            .get::<_, Option<i64>>(4)?
            .and_then(|p| u32::try_from(p).ok()),
        pid_start: r.get(5)?,
        boot_id: r.get(6)?,
        started_ms: u(r.get(7)?),
        running_ms: ou(r.get(8)?),
        last_output_ms: ou(r.get(9)?),
        ended_ms: ou(r.get(10)?),
        exit: r.get(11)?,
    })
}

fn incarnation_row(r: &Row<'_>) -> rusqlite::Result<Incarnation> {
    Ok(Incarnation {
        incarnation: u(r.get(0)?),
        boot_id: r.get(1)?,
        pid: r
            .get::<_, Option<i64>>(2)?
            .and_then(|p| u32::try_from(p).ok()),
        actor: r.get(3)?,
        started_ms: u(r.get(4)?),
    })
}

/// Whether the session tables exist yet.
fn present(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions'")?
        .exists([])?)
}

/// The store's newest incarnation, if any session write minted one. The
/// queue reads it to tell a live claim from a stranded one
/// ([`crate::queue`]).
pub(crate) fn newest(conn: &Connection) -> Result<Option<Incarnation>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT incarnation, boot_id, pid, actor, started_ms FROM session_incarnations
             ORDER BY incarnation DESC LIMIT 1",
            [],
            incarnation_row,
        )
        .optional()?)
}

/// Whether any incarnation table exists yet: a store no session write
/// touched has none, and so no incarnation.
pub(crate) fn booted(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_incarnations'",
        )?
        .exists([])?)
}

/// What [`vet`] found a transition to be.
enum Vetted {
    /// A start whose key opened a turn already: the earlier move, again.
    Replay(Box<Moved>),
    /// A move the table allows, of this session.
    Moves(Box<SessionRow>),
}

/// The checks a transition passes before it writes anything: the session
/// and its writer's fence ([`writer`]), a replayed start, the table, the
/// reason and the exit. Returns the incarnation the move records too.
fn vet(
    conn: &Connection,
    incarnation: Option<u64>,
    spec: &TransitionSpec,
    to: State,
) -> Result<(Vetted, u64), SessionError> {
    let session = found(conn, incarnation, &spec.session_id)?;
    let incarnation = writer(conn, session.owner, incarnation)?;
    let from = session.state;
    if to == State::Starting {
        let key = need("key", &spec.key)?;
        if let Some(turn) = turn_by_key(conn, &session.session_id, key)? {
            return Ok((
                Vetted::Replay(Box::new(Moved {
                    session,
                    turn: Some(turn),
                    from: Some(from),
                    replayed: true,
                    seq: None,
                    released: Vec::new(),
                })),
                incarnation,
            ));
        }
    }
    if !allowed(from, to) {
        return Err(SessionError::BadTransition { from, to });
    }
    check_reason(to, &spec.reason)?;
    let ends_turn = from.has_process() && !to.has_process();
    if spec.exit.is_some() && !ends_turn {
        return Err(SessionError::Field {
            field: "exit",
            why: "is only for a move that ends a turn".into(),
        });
    }
    Ok((Vetted::Moves(Box::new(session)), incarnation))
}

/// The session a write names. A writer that names an incarnation is
/// fenced before it learns whether the session exists, as before owners:
/// a stale managed writer hears it is stale, not that a session is gone.
fn found(
    conn: &Connection,
    incarnation: Option<u64>,
    id: &str,
) -> Result<SessionRow, SessionError> {
    match load(conn, id)? {
        Some(session) => Ok(session),
        None => {
            if let Some(given) = incarnation {
                fence(conn, given)?;
            }
            Err(SessionError::NotFound(id.into()))
        }
    }
}

/// The fence for a write to a session `owner` owns, and the incarnation
/// the write records. A managed session's writer must name the store's
/// newest incarnation. An external session's process isn't the service's,
/// so a restart of the service doesn't make its writer stale: its writes
/// are fenced by its id and state alone, any incarnation it names is
/// ignored, and it records the newest (0 before the first boot).
fn writer(conn: &Connection, owner: Owner, given: Option<u64>) -> Result<u64, SessionError> {
    match owner {
        Owner::Managed => {
            let given = given.ok_or_else(|| SessionError::Field {
                field: "incarnation",
                why: "is required for a managed session: the number `session boot` returned".into(),
            })?;
            fence(conn, given)?;
            Ok(given)
        }
        Owner::External => Ok(newest(conn)?.map_or(0, |n| n.incarnation)),
    }
}

/// The session a queue write is made for ([`crate::queue::Writer`]), past
/// the fence a write to it passes ([`writer`]), and the incarnation the
/// write records. A store with no session tables has no session: a writer
/// that names an incarnation hears there was no boot.
pub(crate) fn writer_of(
    conn: &Connection,
    id: &str,
    incarnation: Option<u64>,
) -> Result<(SessionRow, u64), SessionError> {
    if !present(conn)? {
        return Err(match incarnation {
            Some(_) => SessionError::NoIncarnation,
            None => SessionError::NotFound(id.into()),
        });
    }
    let session = found(conn, incarnation, id)?;
    let recorded = writer(conn, session.owner, incarnation)?;
    Ok((session, recorded))
}

/// Refuses unless `given` is the newest incarnation. The queue's writes
/// use the same fence ([`crate::queue`]).
pub(crate) fn fence(conn: &Connection, given: u64) -> Result<(), SessionError> {
    match newest(conn)? {
        None => Err(SessionError::NoIncarnation),
        Some(n) if n.incarnation == given => Ok(()),
        Some(n) => Err(SessionError::StaleIncarnation {
            given,
            current: n.incarnation,
        }),
    }
}

fn load(conn: &Connection, id: &str) -> Result<Option<SessionRow>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {} FROM sessions WHERE session_id = ?1",
                session_columns(conn)?
            ),
            [id],
            session_row,
        )
        .optional()?)
}

fn load_turn(conn: &Connection, id: &str, turn: u64) -> Result<Option<TurnRow>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {TURN_COLUMNS} FROM session_turns WHERE session_id = ?1 AND turn = ?2"
            ),
            params![id, i(turn)],
            turn_row,
        )
        .optional()?)
}

fn turn_by_key(conn: &Connection, id: &str, key: &str) -> Result<Option<TurnRow>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {TURN_COLUMNS} FROM session_turns WHERE session_id = ?1 AND launch_key = ?2"
            ),
            params![id, key],
            turn_row,
        )
        .optional()?)
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// Appends one `session.transition` record about `session`.
fn record(
    conn: &Connection,
    actor: &str,
    session: &SessionRow,
    from: Option<State>,
    incarnation: u64,
    turn: Option<&TurnRow>,
) -> Result<u64, StoreError> {
    let mut body = obj(json!({
        "session": session.session_id,
        "type": session.kind,
        "owner": session.owner.as_str(),
        "from": from.map(State::as_str),
        "to": session.state.as_str(),
        "incarnation": incarnation,
        "turn": session.turn,
    }));
    let mut put = |key: &str, value: &Option<String>| {
        if let Some(v) = value {
            body.insert(key.into(), v.clone().into());
        }
    };
    put("reason", &session.reason);
    put("wait_on", &session.wait_on);
    put("task", &session.task);
    put("head", &session.head);
    if let Some(t) = turn {
        if let Some(pid) = t.pid {
            body.insert("pid".into(), pid.into());
        }
        if let Some(exit) = &t.exit {
            body.insert("exit".into(), exit.clone().into());
        }
    }
    let subject = vec![format!("session:{}", session.session_id)];
    let (seq, _) = crate::log::append(conn, actor, TRANSITION, subject, body)?;
    Ok(seq)
}

fn check_reason(to: State, reason: &Option<String>) -> Result<(), SessionError> {
    let ok = match (to.reasons(), reason.as_deref()) {
        (Some([]), None) => true,
        (Some([]), Some(_)) => false,
        (Some(list), Some(r)) => list.contains(&r),
        (Some(_), None) => false,
        (None, Some(r)) => token(r),
        (None, None) => false,
    };
    if ok {
        Ok(())
    } else {
        Err(SessionError::BadReason {
            to,
            reason: reason.clone(),
        })
    }
}

fn need<'a, T>(field: &'static str, value: &'a Option<T>) -> Result<&'a T, SessionError> {
    value.as_ref().ok_or(SessionError::Field {
        field,
        why: "is required for this move".into(),
    })
}

fn check_token(field: &'static str, value: &str) -> Result<(), SessionError> {
    if token(value) {
        Ok(())
    } else {
        Err(SessionError::Field {
            field,
            why: "is a short lowercase token (letters, digits, `_`, `-`)".into(),
        })
    }
}

fn check_text(field: &'static str, value: &Option<String>) -> Result<(), SessionError> {
    match value {
        Some(v) if v.is_empty() || v.len() > 4096 || v.chars().any(char::is_control) => {
            Err(SessionError::Field {
                field,
                why: "is 1 to 4096 characters with no control characters".into(),
            })
        }
        _ => Ok(()),
    }
}

impl OpenSpec {
    fn check(&self) -> Result<(), SessionError> {
        check_text("key", &Some(self.key.clone()))?;
        check_token("type", &self.kind)?;
        for (field, value) in [
            ("flow", &self.flow),
            ("task", &self.task),
            ("reports_to", &self.reports_to),
            ("harness", &self.harness),
            ("model", &self.model),
            ("effort", &self.effort),
            ("harness_session", &self.harness_session),
            ("cwd", &self.cwd),
            ("branch", &self.branch),
            ("head", &self.head),
        ] {
            check_text(field, value)?;
        }
        Ok(())
    }

    /// The launch context this spec opens with, as stored: a later
    /// transition may move the row's own copies, so a replay compares
    /// against this.
    fn context(&self) -> String {
        json!([self.harness_session, self.cwd, self.branch, self.head]).to_string()
    }

    /// Whether `row`, opened with launch context `context`, is the
    /// session this spec opened: every field it names must match.
    fn same(&self, row: &SessionRow, context: &str) -> bool {
        row.open_key == self.key
            && row.kind == self.kind
            && row.owner == self.owner
            && row.flow == self.flow
            && row.task == self.task
            && row.reports_to == self.reports_to
            && row.harness == self.harness
            && row.model == self.model
            && row.effort == self.effort
            && context == self.context()
    }
}

impl TransitionSpec {
    fn check(&self) -> Result<State, SessionError> {
        let to = *need("to", &self.to)?;
        for (field, value) in [
            ("wait_on", &self.wait_on),
            ("key", &self.key),
            ("pid_start", &self.pid_start),
            ("boot_id", &self.boot_id),
            ("harness_session", &self.harness_session),
            ("cwd", &self.cwd),
            ("branch", &self.branch),
            ("head", &self.head),
        ] {
            check_text(field, value)?;
        }
        if let Some(exit) = &self.exit {
            check_token("exit", exit)?;
        }
        if let Some(r) = &self.harness_session_reason {
            check_token("harness_session_reason", r)?;
        }
        if self.clear_harness_session {
            if self.harness_session.is_some() {
                return Err(SessionError::Field {
                    field: "clear_harness_session",
                    why: "is not given with harness_session".into(),
                });
            }
            need("harness_session_reason", &self.harness_session_reason)?;
        }
        if self.wait_on.is_some() && to != State::Waiting {
            return Err(SessionError::Field {
                field: "wait_on",
                why: "is only for a move to waiting".into(),
            });
        }
        if !self.park.is_empty() && to != State::Waiting {
            return Err(SessionError::Field {
                field: "park",
                why: "is only for a move to waiting".into(),
            });
        }
        Ok(to)
    }
}

impl Store {
    fn session_tx(&mut self) -> Result<rusqlite::Transaction<'_>, SessionError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::store::check_schema(&tx)?;
        // Nothing here shows anyone mail: the commit rings the event
        // watchers only.
        crate::wake::attribute(&tx);
        tx.execute_batch(SCHEMA)?;
        boot::create(&tx)?;
        // Added after the tables shipped: nullable, so a build that
        // predates it reads and writes the rows as before.
        if !has_owner(&tx)? {
            tx.execute_batch("ALTER TABLE sessions ADD COLUMN owner TEXT")?;
        }
        Ok(tx)
    }

    /// Mints the store's next incarnation for a service on `boot_id`
    /// (the machine's boot), and settles what older incarnations left
    /// with a process: each managed `starting` or `running` session
    /// becomes `interrupted`, its open turn ending `lost`. An external
    /// session's process isn't the service's, so it is left as it is. All
    /// in one transaction.
    pub fn session_boot(
        &mut self,
        actor: &str,
        boot_id: &str,
        pid: Option<u32>,
        now_ms: u64,
    ) -> Result<Booted, SessionError> {
        self.session_boot_with_dispositions(actor, boot_id, pid, &[], now_ms)
    }

    /// Opens a session in `planned`, minting its id with `mint`: a managed
    /// one under `incarnation`, which must be the newest; an external one
    /// with no fence ([`writer`]). The same key with the same fields
    /// returns the session it opened, writing nothing.
    pub fn session_open(
        &mut self,
        actor: &str,
        incarnation: impl Into<Option<u64>>,
        spec: &OpenSpec,
        now_ms: u64,
        mint: impl FnOnce() -> String,
    ) -> Result<Moved, SessionError> {
        spec.check()?;
        let tx = self.session_tx()?;
        let incarnation = writer(&tx, spec.owner, incarnation.into())?;
        let earlier = tx
            .query_row(
                &format!(
                    "SELECT {}, open_context FROM sessions WHERE open_key = ?1",
                    session_columns!("owner")
                ),
                [&spec.key],
                |r| Ok((session_row(r)?, r.get::<_, String>(22)?)),
            )
            .optional()?;
        if let Some((row, context)) = earlier {
            if !spec.same(&row, &context) {
                return Err(SessionError::KeyReused {
                    session_id: row.session_id,
                });
            }
            return Ok(Moved {
                session: row,
                turn: None,
                from: None,
                replayed: true,
                seq: None,
                released: Vec::new(),
            });
        }
        if let Some(task) = &spec.task {
            let busy: Option<String> = tx
                .query_row(
                    "SELECT session_id FROM sessions WHERE task = ?1 AND type = ?2
                     AND state NOT IN ('done', 'closed') LIMIT 1",
                    params![task, spec.kind],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(session_id) = busy {
                return Err(SessionError::TaskBusy { session_id });
            }
        }
        let session = SessionRow {
            session_id: mint(),
            open_key: spec.key.clone(),
            kind: spec.kind.clone(),
            owner: spec.owner,
            flow: spec.flow.clone(),
            task: spec.task.clone(),
            reports_to: spec.reports_to.clone(),
            harness: spec.harness.clone(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            harness_session: spec.harness_session.clone(),
            harness_session_reason: None,
            cwd: spec.cwd.clone(),
            branch: spec.branch.clone(),
            head: spec.head.clone(),
            state: State::Planned,
            reason: None,
            wait_on: None,
            turn: 0,
            created_ms: now_ms,
            updated_ms: now_ms,
            closed_ms: None,
        };
        tx.execute(
            "INSERT INTO sessions (session_id, open_key, type, state, turn, created_ms, updated_ms,
             open_context, owner)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?5, ?6, ?7)",
            params![
                session.session_id,
                session.open_key,
                session.kind,
                session.state.as_str(),
                i(now_ms),
                spec.context(),
                session.owner.as_str()
            ],
        )?;
        save(&tx, &session)?;
        let seq = record(&tx, actor, &session, None, incarnation, None)?;
        tx.commit()?;
        Ok(Moved {
            session,
            turn: None,
            from: None,
            replayed: false,
            seq: Some(seq),
            released: Vec::new(),
        })
    }

    /// Whether `spec` would move its session, without moving it: `false`
    /// when it replays an earlier start (its key opened a turn already),
    /// `true` when it moves, else the error the move itself would give.
    /// The checks that decide it are the move's own, read in one snapshot,
    /// so work done for a move before its transaction (claiming a session's
    /// leases again) is done only for a move that will be made.
    pub fn session_vet(
        &self,
        incarnation: impl Into<Option<u64>>,
        spec: &TransitionSpec,
    ) -> Result<bool, SessionError> {
        let to = spec.check()?;
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Err(SessionError::NoIncarnation);
        }
        Ok(matches!(
            vet(&tx, incarnation.into(), spec, to)?,
            (Vetted::Moves(_), _)
        ))
    }

    /// Moves a session, if the transition table allows it: a managed one
    /// under `incarnation`, which must be the newest; an external one
    /// fenced by its own id and state ([`writer`]). A move to `starting`
    /// with a launch key the session already used returns that turn,
    /// writing nothing.
    pub fn session_transition(
        &mut self,
        actor: &str,
        incarnation: impl Into<Option<u64>>,
        spec: &TransitionSpec,
        now_ms: u64,
    ) -> Result<Moved, SessionError> {
        let to = spec.check()?;
        let ttl = self.ttl;
        let tx = self.session_tx()?;
        let (mut session, incarnation) = match vet(&tx, incarnation.into(), spec, to)? {
            (Vetted::Replay(moved), _) => return Ok(*moved),
            (Vetted::Moves(session), incarnation) => (*session, incarnation),
        };
        let from = session.state;
        let mut turn = None;
        match to {
            State::Starting => {
                let key = need("key", &spec.key)?;
                session.turn += 1;
                tx.execute(
                    "INSERT INTO session_turns (session_id, turn, launch_key, incarnation, started_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        session.session_id,
                        i(session.turn),
                        key,
                        i(incarnation),
                        i(now_ms)
                    ],
                )?;
            }
            State::Running => {
                let given = *need("turn", &spec.turn)?;
                if given != session.turn {
                    return Err(SessionError::TurnMismatch {
                        given,
                        current: session.turn,
                    });
                }
                let pid = *need("pid", &spec.pid)?;
                let pid_start = need("pid_start", &spec.pid_start)?;
                let boot_id = need("boot_id", &spec.boot_id)?;
                tx.execute(
                    "UPDATE session_turns SET pid = ?3, pid_start = ?4, boot_id = ?5,
                     running_ms = ?6 WHERE session_id = ?1 AND turn = ?2",
                    params![
                        session.session_id,
                        i(session.turn),
                        i64::from(pid),
                        pid_start,
                        boot_id,
                        i(now_ms)
                    ],
                )?;
            }
            _ if from.has_process() => {
                let exit = spec.exit.as_deref().unwrap_or(ENDED);
                turn = end_turn(&tx, &session, exit, now_ms)?;
            }
            _ => {}
        }
        if spec.clear_harness_session {
            session.harness_session = None;
            session
                .harness_session_reason
                .clone_from(&spec.harness_session_reason);
        } else if let Some(new) = &spec.harness_session
            && session
                .harness_session
                .as_ref()
                .is_some_and(|old| old != new)
        {
            need("harness_session_reason", &spec.harness_session_reason)?;
            session.harness_session_reason = spec.harness_session_reason.clone();
        }
        let keep = |old: &mut Option<String>, new: &Option<String>| {
            if new.is_some() {
                old.clone_from(new);
            }
        };
        keep(&mut session.harness_session, &spec.harness_session);
        keep(&mut session.cwd, &spec.cwd);
        keep(&mut session.branch, &spec.branch);
        keep(&mut session.head, &spec.head);
        session.state = to;
        session.reason = spec.reason.clone();
        session.wait_on = spec.wait_on.clone();
        session.updated_ms = now_ms;
        if to == State::Closed {
            session.closed_ms = Some(now_ms);
        }
        save(&tx, &session)?;
        if turn.is_none() && to.has_process() {
            turn = load_turn(&tx, &session.session_id, session.turn)?;
        }
        let seq = record(&tx, actor, &session, Some(from), incarnation, turn.as_ref())?;
        // An external session's claims last while it does: its end re-opens
        // them, rather than waiting for their leases to run out.
        if session.owner == Owner::External
            && matches!(to, State::Done | State::Closed | State::Interrupted)
        {
            crate::queue::release_session(&tx, actor, &session.session_id, incarnation, now_ms)?;
        }
        if from == State::Interrupted
            || to == State::Done
            || to == State::Closed
            || spec.clear_boot_disposition
        {
            boot::clear_in_tx(&tx, &session.session_id)?;
        }
        let released = if to == State::Done {
            // A session's end releases everything it holds, and it has
            // nothing left to claim again.
            tx.execute(
                "DELETE FROM session_released WHERE session_id = ?1",
                params![session.session_id],
            )?;
            release_leases(&tx, ttl, &session.session_id, None, now_ms)?
        } else {
            release_leases(&tx, ttl, &session.session_id, Some(&spec.park), now_ms)?
        };
        tx.commit()?;
        Ok(Moved {
            session,
            turn,
            from: Some(from),
            replayed: false,
            seq: Some(seq),
            released,
        })
    }

    /// Notes that a running session's open turn `turn` gave output at
    /// `now_ms`, at most once every [`TOUCH_EVERY_MS`], and renews the
    /// lease of every queue claim the session holds that hasn't expired
    /// ([`crate::queue`]), every time: a liveness hint, with no record and
    /// no event. A managed session's writer names the newest incarnation;
    /// an external one's is fenced by the session's id, state and open
    /// turn ([`writer`]).
    ///
    /// An external session holds claims in every state but done, closed
    /// and interrupted ([`State::holds_claims`]), so its touch renews them
    /// in any of those states: one that isn't running has no open turn to
    /// note, and `turn`, if named, must be its newest.
    pub fn session_touch(
        &mut self,
        incarnation: impl Into<Option<u64>>,
        session_id: &str,
        turn: impl Into<Option<u64>>,
        now_ms: u64,
    ) -> Result<Touched, SessionError> {
        let (incarnation, turn) = (incarnation.into(), turn.into());
        let tx = self.session_tx()?;
        let session = found(&tx, incarnation, session_id)?;
        writer(&tx, session.owner, incarnation)?;
        let renews_only = session.owner == Owner::External
            && session.state != State::Running
            && session.state.holds_claims();
        if session.state != State::Running && !renews_only {
            return Err(SessionError::BadTransition {
                from: session.state,
                to: State::Running,
            });
        }
        if let Some(given) = turn
            && given != session.turn
        {
            return Err(SessionError::TurnMismatch {
                given,
                current: session.turn,
            });
        }
        let changed = if renews_only {
            0
        } else {
            let turn = *need("turn", &turn)?;
            tx.execute(
                "UPDATE session_turns SET last_output_ms = ?3
                 WHERE session_id = ?1 AND turn = ?2
                 AND (last_output_ms IS NULL OR last_output_ms <= ?3 - ?4)",
                params![session_id, i(turn), i(now_ms), i(TOUCH_EVERY_MS)],
            )?
        };
        let renewed = crate::queue::renew(&tx, session_id, now_ms)?;
        tx.commit()?;
        Ok(Touched {
            written: changed > 0,
            renewed,
        })
    }

    /// The newest incarnation, if any was booted.
    pub fn session_incarnation(&self) -> Result<Option<Incarnation>, StoreError> {
        if !present(&self.conn)? {
            return Ok(None);
        }
        newest(&self.conn)
    }

    /// The leases `session` gave up while waiting, to claim again when it
    /// resumes, in scope order. A store with no session tables has none.
    pub fn session_released(&self, session: &str) -> Result<Vec<Parked>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let present: bool = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_released'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !present {
            return Ok(Vec::new());
        }
        let mut stmt = tx.prepare(
            "SELECT scope, owner, mode, node, branch, lease, released_ms FROM session_released
             WHERE session_id = ?1 ORDER BY scope, lease",
        )?;
        let rows = stmt
            .query_map([session], |r| {
                let mode: String = r.get(2)?;
                Ok(Parked {
                    scope: r.get(0)?,
                    owner: r.get(1)?,
                    mode: if mode == "shared" {
                        mdkg_coord::Mode::Shared
                    } else {
                        mdkg_coord::Mode::Exclusive
                    },
                    node: r.get(3)?,
                    branch: r.get(4)?,
                    lease: r.get(5)?,
                    released_ms: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Forgets a parked lease of `session` once its scope is claimed
    /// again. Keyed by the lease given up, not its scope: a session may
    /// have held one path on two branches.
    pub fn session_reclaimed(&mut self, session: &str, lease: &str) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA)?;
        tx.execute(
            "DELETE FROM session_released WHERE session_id = ?1 AND lease = ?2",
            params![session, lease],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The newest incarnation and the sessions `filter` selects, oldest
    /// first, each `starting` or `running` one with its open turn: all
    /// read in one snapshot, so a session and its process always agree.
    pub fn session_index(&self, filter: &Filter) -> Result<SessionIndex, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(SessionIndex::default());
        }
        let rows = list_sessions(&tx, filter)?;
        let mut open = tx.prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM session_turns WHERE session_id = ?1 AND turn = ?2
             AND ended_ms IS NULL"
        ))?;
        let mut sessions = Vec::with_capacity(rows.len());
        for row in rows {
            let process = if row.state.has_process() {
                open.query_row(params![row.session_id, i(row.turn)], turn_row)
                    .optional()?
            } else {
                None
            };
            sessions.push((row, process));
        }
        drop(open);
        let incarnation = newest(&tx)?;
        let boot_dispositions = boot::load_map(&tx)?;
        Ok(SessionIndex {
            incarnation,
            sessions,
            boot_dispositions,
        })
    }

    /// The sessions `filter` selects, oldest first.
    pub fn session_list(&self, filter: &Filter) -> Result<Vec<SessionRow>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(Vec::new());
        }
        list_sessions(&tx, filter)
    }
}

/// What [`Store::session_index`] read, in one snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionIndex {
    pub incarnation: Option<Incarnation>,
    /// Each session with its open turn, if it has a process.
    pub sessions: Vec<(SessionRow, Option<TurnRow>)>,
    /// Pending durable boot dispositions keyed by session id, from the same snapshot.
    pub boot_dispositions: BTreeMap<String, BootDispositionRow>,
}

fn list_sessions(conn: &Connection, filter: &Filter) -> Result<Vec<SessionRow>, StoreError> {
    let mut sql = format!(
        "SELECT {} FROM sessions WHERE 1 = 1",
        session_columns(conn)?
    );
    let mut args: Vec<String> = Vec::new();
    if !filter.states.is_empty() {
        let marks: Vec<String> = filter
            .states
            .iter()
            .map(|s| {
                args.push(s.as_str().into());
                format!("?{}", args.len())
            })
            .collect();
        sql.push_str(&format!(" AND state IN ({})", marks.join(", ")));
    }
    if filter.live {
        sql.push_str(" AND state NOT IN ('done', 'closed')");
    }
    if let Some(task) = &filter.task {
        args.push(task.clone());
        sql.push_str(&format!(" AND task = ?{}", args.len()));
    }
    if let Some(kind) = &filter.kind {
        args.push(kind.clone());
        sql.push_str(&format!(" AND type = ?{}", args.len()));
    }
    if filter.has_boot_disposition {
        if !boot::present(conn)? {
            return Ok(Vec::new());
        }
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM session_boot_dispositions d \
             WHERE d.session_id = sessions.session_id)",
        );
    }
    sql.push_str(" ORDER BY created_ms, session_id");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), session_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

impl Store {
    /// One session with its turns, oldest first, read in one snapshot.
    pub fn session_show(
        &self,
        session_id: &str,
    ) -> Result<Option<(SessionRow, Vec<TurnRow>)>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(None);
        }
        let Some(session) = load(&tx, session_id)? else {
            return Ok(None);
        };
        let mut stmt = tx.prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM session_turns WHERE session_id = ?1 ORDER BY turn"
        ))?;
        let turns = stmt
            .query_map([session_id], turn_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some((session, turns)))
    }

    /// Open served turns (`turns` table with `end_seq IS NULL`), as
    /// `(turn_id, agent)`. Returns empty when serve tables are absent.
    pub fn open_served_turns(&self) -> Result<Vec<(String, String)>, StoreError> {
        let has_turns: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'turns')",
            [],
            |r| r.get(0),
        )?;
        if !has_turns {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT turn_id, agent FROM turns WHERE end_seq IS NULL ORDER BY agent, number",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

/// Ends `session`'s open turn with `exit`, returning it as it ends.
fn end_turn(
    conn: &Connection,
    session: &SessionRow,
    exit: &str,
    now_ms: u64,
) -> Result<Option<TurnRow>, StoreError> {
    conn.execute(
        "UPDATE session_turns SET ended_ms = ?3, exit = ?4
         WHERE session_id = ?1 AND turn = ?2 AND ended_ms IS NULL",
        params![session.session_id, i(session.turn), i(now_ms), exit],
    )?;
    load_turn(conn, &session.session_id, session.turn)
}

/// Writes every field of `session` to its row.
fn save(conn: &Connection, s: &SessionRow) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE sessions SET flow = ?2, task = ?3, reports_to = ?4, harness = ?5, model = ?6,
         effort = ?7, harness_session = ?8, harness_session_reason = ?9, cwd = ?10,
         branch = ?11, head = ?12, state = ?13, reason = ?14, wait_on = ?15, turn = ?16,
         updated_ms = ?17, closed_ms = ?18
         WHERE session_id = ?1",
        params![
            s.session_id,
            s.flow,
            s.task,
            s.reports_to,
            s.harness,
            s.model,
            s.effort,
            s.harness_session,
            s.harness_session_reason,
            s.cwd,
            s.branch,
            s.head,
            s.state.as_str(),
            s.reason,
            s.wait_on,
            i(s.turn),
            i(s.updated_ms),
            s.closed_ms.map(i),
        ],
    )?;
    Ok(())
}

/// Whether `session` may hold a new lease, read in the caller's
/// transaction: it exists and isn't `done` or `closed`.
pub fn may_hold(conn: &Connection, session: &str) -> Result<Holdable, StoreError> {
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !exists {
        return Ok(Holdable::NotFound);
    }
    Ok(match load(conn, session)? {
        None => Holdable::NotFound,
        Some(row) if matches!(row.state, State::Done | State::Closed) => Holdable::Ended(row.state),
        Some(_) => Holdable::Live,
    })
}

/// What [`may_hold`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holdable {
    Live,
    NotFound,
    Ended(State),
}

/// Releases the session's leases in `tx`, recording each: every active
/// one it holds when `park` is `None`; else those named in `park`, each
/// remembered in `session_released` for a later resume. A parked id that
/// isn't an active lease of this session is refused, and nothing changes.
fn release_leases(
    tx: &rusqlite::Transaction<'_>,
    ttl: mdkg_coord::Ms,
    session: &str,
    park: Option<&[String]>,
    now_ms: u64,
) -> Result<Vec<String>, SessionError> {
    use mdkg_coord::{Command, LeaseId};
    if park.is_some_and(<[String]>::is_empty) {
        return Ok(Vec::new());
    }
    let (mut seq, mut coordinator) = crate::store::load(tx, ttl)?;
    let leases: Vec<mdkg_coord::Lease> = match park {
        None => coordinator.session_leases(session).cloned().collect(),
        Some(ids) => {
            let mut picked = Vec::with_capacity(ids.len());
            for id in ids {
                let lease = coordinator
                    .lease(&LeaseId(id.clone()))
                    .filter(|l| {
                        l.status == mdkg_coord::Status::Active
                            && l.session.as_deref() == Some(session)
                    })
                    .ok_or_else(|| SessionError::Field {
                        field: "park",
                        why: format!("{id} is no active lease of this session"),
                    })?;
                picked.push(lease.clone());
            }
            picked.sort_by(|a, b| a.id.cmp(&b.id));
            picked.dedup_by(|a, b| a.id == b.id);
            picked
        }
    };
    let mut released = Vec::with_capacity(leases.len());
    for lease in leases {
        let command = Command::Release {
            owner: lease.owner.clone(),
            lease: lease.id.clone(),
            now: now_ms,
        };
        let outcome = coordinator.apply(&command);
        if let Some(error) = outcome.error() {
            return Err(SessionError::Lease(error.clone()));
        }
        seq += 1;
        Store::save(tx, seq, &command, &outcome, &mut coordinator)?;
        if park.is_some() {
            let mode = serde_json::to_value(lease.mode).map_err(StoreError::from)?;
            tx.execute(
                "INSERT INTO session_released
                     (session_id, scope, owner, mode, node, branch, lease, released_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (session_id, lease) DO UPDATE SET scope = excluded.scope,
                     owner = excluded.owner, mode = excluded.mode, node = excluded.node,
                     branch = excluded.branch, released_ms = excluded.released_ms",
                params![
                    session,
                    lease.scope.as_str(),
                    lease.owner,
                    mode.as_str().unwrap_or("exclusive"),
                    lease.node,
                    lease.branch,
                    lease.id.0,
                    i(now_ms)
                ],
            )?;
        }
        released.push(lease.id.0);
    }
    Ok(released)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn store() -> (Scratch, Store) {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mdkg-session-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("coord.sqlite"), 60_000).unwrap();
        (Scratch(dir), store)
    }

    fn minter() -> impl FnMut() -> String {
        let mut n = 0;
        move || {
            n += 1;
            format!("01a1e500-0000-7000-8000-{n:012}")
        }
    }

    fn open(store: &mut Store, inc: u64, key: &str, task: Option<&str>) -> SessionRow {
        let spec = OpenSpec {
            key: key.into(),
            kind: "worker".into(),
            task: task.map(Into::into),
            ..OpenSpec::default()
        };
        let id = format!("01a1e500-0000-7000-8000-{key:0>12}");
        store
            .session_open("svc", inc, &spec, 10, move || id)
            .unwrap()
            .session
    }

    fn to(store: &mut Store, inc: u64, id: &str, to: State) -> TransitionSpec {
        let _ = (store, inc);
        TransitionSpec {
            session_id: id.into(),
            to: Some(to),
            ..TransitionSpec::default()
        }
    }

    fn start(store: &mut Store, inc: u64, id: &str, key: &str) -> Moved {
        let mut spec = to(store, inc, id, State::Starting);
        spec.key = Some(key.into());
        store.session_transition("svc", inc, &spec, 20).unwrap()
    }

    fn run(store: &mut Store, inc: u64, id: &str, turn: u64) -> Moved {
        let mut spec = to(store, inc, id, State::Running);
        spec.turn = Some(turn);
        spec.pid = Some(4242);
        spec.pid_start = Some("1794850000".into());
        spec.boot_id = Some("boot-a".into());
        store.session_transition("svc", inc, &spec, 30).unwrap()
    }

    fn kinds(store: &Store) -> Vec<(String, Value)> {
        let mut stmt = store
            .conn
            .prepare("SELECT record FROM log ORDER BY seq")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|t| {
                let v: Value = serde_json::from_str(&t.unwrap()).unwrap();
                (v["kind"].as_str().unwrap().to_string(), v["body"].clone())
            })
            .filter(|(k, _)| k.starts_with("session."))
            .collect()
    }

    #[test]
    fn the_transition_table_is_the_contract() {
        use State::*;
        let table: &[(State, &[State])] = &[
            (Planned, &[Starting, Held, Parked, Done]),
            (Starting, &[Running, Interrupted]),
            (Running, &[Waiting, Done, Interrupted, Held, Parked]),
            (Waiting, &[Starting, Waiting, Done, Held, Parked]),
            (Interrupted, &[Starting, Held, Parked, Done]),
            (Held, &[Starting, Parked, Done]),
            (Parked, &[Starting, Parked, Held, Done]),
            (Done, &[Closed]),
            (Closed, &[]),
        ];
        for (from, tos) in table {
            for to in State::ALL {
                assert_eq!(allowed(*from, to), tos.contains(&to), "{from} -> {to}");
            }
        }
        // Only a process state has a process, and every state round-trips.
        for s in State::ALL {
            assert_eq!(State::parse(s.as_str()), Some(s));
            assert_eq!(s.has_process(), matches!(s, Starting | Running));
        }
    }

    /// A move's lease work runs only for a move that will be made: vet
    /// says no for a replayed start and gives the move's own refusal for
    /// a stale incarnation or a move the table forbids.
    #[test]
    fn vet_answers_as_the_move_would() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let a = open(&mut store, 1, "a", None);
        let mut starting = to(&mut store, 1, &a.session_id, State::Starting);
        starting.key = Some("launch-1".into());
        assert!(store.session_vet(1, &starting).unwrap());
        start(&mut store, 1, &a.session_id, "launch-1");
        assert!(
            !store.session_vet(1, &starting).unwrap(),
            "a replay moves nothing"
        );
        let mut again = starting.clone();
        again.key = Some("launch-2".into());
        assert!(matches!(
            store.session_vet(1, &again),
            Err(SessionError::BadTransition { .. })
        ));
        store.session_boot("svc", "boot-a", None, 40).unwrap();
        assert!(matches!(
            store.session_vet(1, &again),
            Err(SessionError::StaleIncarnation {
                given: 1,
                current: 2
            })
        ));
        assert!(store.session_vet(2, &again).unwrap());
    }

    /// One path held on two branches parks as two rows, and claiming one
    /// back forgets only that one.
    #[test]
    fn a_path_held_on_two_branches_parks_both() {
        use mdkg_coord::{Command, Outcome, Scope};
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let a = open(&mut store, 1, "a", None);
        start(&mut store, 1, &a.session_id, "launch-1");
        run(&mut store, 1, &a.session_id, 1);
        let mut ids = Vec::new();
        for branch in ["one", "two"] {
            let claimed = store
                .execute(&Command::Claim {
                    owner: "x".into(),
                    scope: Scope::new("src/lib.rs"),
                    mode: mdkg_coord::Mode::Exclusive,
                    now: 30,
                    request: None,
                    node: None,
                    branch: Some(branch.into()),
                })
                .unwrap();
            let Outcome::Lease { lease } = claimed else {
                panic!("claimed on {branch}: {claimed:?}");
            };
            let held = store
                .execute(&Command::Hold {
                    owner: "x".into(),
                    lease: lease.clone(),
                    session: a.session_id.clone(),
                })
                .unwrap();
            assert_eq!(held, Outcome::Done);
            ids.push(lease.0);
        }
        let mut wait = to(&mut store, 1, &a.session_id, State::Waiting);
        wait.reason = Some("review".into());
        wait.park = ids.clone();
        let moved = store.session_transition("svc", 1, &wait, 40).unwrap();
        assert_eq!(moved.released.len(), 2);
        let parked = store.session_released(&a.session_id).unwrap();
        let branches: Vec<_> = parked.iter().map(|p| p.branch.clone()).collect();
        assert_eq!(branches, [Some("one".to_string()), Some("two".to_string())]);
        store.session_reclaimed(&a.session_id, &ids[0]).unwrap();
        let left = store.session_released(&a.session_id).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].lease, ids[1]);
    }

    #[test]
    fn writes_need_the_newest_incarnation() {
        let (_d, mut store) = store();
        let spec = OpenSpec {
            key: "k".into(),
            kind: "worker".into(),
            ..OpenSpec::default()
        };
        assert!(matches!(
            store.session_open("svc", 1, &spec, 1, minter()),
            Err(SessionError::NoIncarnation)
        ));
        let first = store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
        assert_eq!(first.incarnation.incarnation, 1);
        let id = store.session_open("svc", 1, &spec, 2, minter()).unwrap();
        let second = store.session_boot("svc", "boot-a", Some(2), 3).unwrap();
        assert_eq!(second.incarnation.incarnation, 2);
        assert_eq!(second.previous.unwrap().incarnation, 1);
        // The replaced writer changes nothing, on any write.
        let stale = |e| {
            matches!(
                e,
                SessionError::StaleIncarnation {
                    given: 1,
                    current: 2
                }
            )
        };
        let mut held = to(&mut store, 1, &id.session.session_id, State::Held);
        held.reason = Some("tries".into());
        assert!(stale(
            store.session_transition("svc", 1, &held, 4).unwrap_err()
        ));
        assert!(stale(
            store
                .session_open(
                    "svc",
                    1,
                    &OpenSpec {
                        key: "k2".into(),
                        ..spec.clone()
                    },
                    4,
                    minter()
                )
                .unwrap_err()
        ));
        assert!(stale(
            store
                .session_touch(1, &id.session.session_id, 0, 4)
                .unwrap_err()
        ));
        // A future number is no better than a past one.
        assert!(matches!(
            store.session_transition("svc", 3, &held, 4),
            Err(SessionError::StaleIncarnation {
                given: 3,
                current: 2
            })
        ));
        let row = store.session_show(&id.session.session_id).unwrap().unwrap();
        assert_eq!(row.0.state, State::Planned);
        store.session_transition("svc", 2, &held, 5).unwrap();
    }

    #[test]
    fn a_killed_service_s_running_sessions_are_interrupted_at_the_next_boot() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let a = open(&mut store, 1, "a", Some("task-a"));
        start(&mut store, 1, &a.session_id, "launch-1");
        run(&mut store, 1, &a.session_id, 1);
        // Same machine boot: the service was killed and restarted.
        let booted = store.session_boot("svc", "boot-a", None, 50).unwrap();
        assert_eq!(booted.settled.len(), 1);
        assert_eq!(booted.settled[0].reason, "restart");
        assert_eq!(booted.settled[0].from, State::Running);
        let (session, turns) = store.session_show(&a.session_id).unwrap().unwrap();
        assert_eq!(session.state, State::Interrupted);
        assert_eq!(session.reason.as_deref(), Some("restart"));
        assert_eq!(turns[0].exit.as_deref(), Some(LOST));
        assert_eq!(turns[0].ended_ms, Some(50));
        // Then it resumes, under the new incarnation, as turn 2.
        let resumed = start(&mut store, 2, &a.session_id, "launch-2");
        assert_eq!(resumed.session.turn, 2);
        assert_eq!(resumed.turn.unwrap().incarnation, 2);
        let records = kinds(&store);
        let last_boot = records.iter().rposition(|(k, _)| k == BOOT).unwrap();
        assert_eq!(records[last_boot + 1].1["to"], "interrupted");
        assert_eq!(records[last_boot + 1].1["from"], "running");
        assert_eq!(records[last_boot + 1].1["exit"], LOST);
    }

    #[test]
    fn a_reboot_interrupts_with_boot_and_an_unconfirmed_start_with_gap() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let a = open(&mut store, 1, "a", None);
        let b = open(&mut store, 1, "b", None);
        let c = open(&mut store, 1, "c", None);
        start(&mut store, 1, &a.session_id, "la");
        run(&mut store, 1, &a.session_id, 1);
        // b's start was recorded, and the service died before it ran.
        start(&mut store, 1, &b.session_id, "lb");
        let booted = store.session_boot("svc", "boot-b", None, 60).unwrap();
        let reasons: Vec<(String, &str)> = booted
            .settled
            .iter()
            .map(|s| (s.session_id.clone(), s.reason.as_str()))
            .collect();
        assert_eq!(
            reasons,
            vec![
                (a.session_id.clone(), "boot"),
                (b.session_id.clone(), "gap")
            ]
        );
        // A session with no process is left as it was.
        let (c_now, _) = store.session_show(&c.session_id).unwrap().unwrap();
        assert_eq!(c_now.state, State::Planned);
        // The gap's turn never ran; it ended lost too.
        let (_, turns) = store.session_show(&b.session_id).unwrap().unwrap();
        assert_eq!(turns[0].running_ms, None);
        assert_eq!(turns[0].exit.as_deref(), Some(LOST));
        // A confirmation from the old incarnation, arriving late, is refused.
        let mut late = to(&mut store, 1, &b.session_id, State::Running);
        late.turn = Some(1);
        late.pid = Some(1);
        late.pid_start = Some("1".into());
        late.boot_id = Some("boot-a".into());
        assert!(matches!(
            store.session_transition("svc", 1, &late, 61),
            Err(SessionError::StaleIncarnation { .. })
        ));
        // And from the new one it's a bad transition: interrupted can't run.
        assert!(matches!(
            store.session_transition("svc", 2, &late, 61),
            Err(SessionError::BadTransition {
                from: State::Interrupted,
                to: State::Running
            })
        ));
    }

    #[test]
    fn an_open_key_replays_only_with_its_launch_context() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let spec = OpenSpec {
            key: "open-1".into(),
            kind: "worker".into(),
            harness_session: Some("hs-1".into()),
            cwd: Some("/work/a".into()),
            branch: Some("agent/a".into()),
            head: Some("aaaaaaaa".into()),
            ..OpenSpec::default()
        };
        let first = store.session_open("svc", 1, &spec, 2, minter()).unwrap();
        for other in [
            OpenSpec {
                harness_session: Some("hs-2".into()),
                ..spec.clone()
            },
            OpenSpec {
                cwd: Some("/work/b".into()),
                ..spec.clone()
            },
            OpenSpec {
                branch: None,
                ..spec.clone()
            },
            OpenSpec {
                head: Some("bbbbbbbb".into()),
                ..spec.clone()
            },
        ] {
            assert!(
                matches!(
                    store.session_open("svc", 1, &other, 3, minter()),
                    Err(SessionError::KeyReused { .. })
                ),
                "{other:?}"
            );
        }
        // A transition that moves the session's context doesn't break
        // the replay of the open that made it.
        let id = first.session.session_id;
        let mut moved = to(&mut store, 1, &id, State::Starting);
        moved.key = Some("launch-1".into());
        moved.cwd = Some("/work/c".into());
        moved.head = Some("cccccccc".into());
        store.session_transition("svc", 1, &moved, 4).unwrap();
        let again = store
            .session_open("svc", 1, &spec, 5, || unreachable!("no new id"))
            .unwrap();
        assert!(again.replayed);
        assert_eq!(again.session.session_id, id);
    }

    #[test]
    fn the_index_pairs_each_session_with_its_process_in_one_snapshot() {
        let (d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let id = open(&mut store, 1, "open-1", None).session_id;
        open(&mut store, 1, "open-2", None);
        let index = store.session_index(&Filter::default()).unwrap();
        assert_eq!(index.incarnation.unwrap().incarnation, 1);
        assert!(index.sessions.iter().all(|(_, p)| p.is_none()));
        // A writer cycles one session through its process states while a
        // reader on its own connection indexes: every session with a
        // process must come with that turn, never none or another one.
        // The race window is too narrow for this to catch reads outside
        // one transaction reliably (a run without the transaction passed);
        // the snapshot itself is SQLite's read-transaction isolation.
        let path = d.0.join("coord.sqlite");
        let writer = {
            let id = id.clone();
            std::thread::spawn(move || {
                for n in 1..=150u64 {
                    let mut spec = to(&mut store, 1, &id, State::Starting);
                    spec.key = Some(format!("launch-{n}"));
                    store.session_transition("svc", 1, &spec, 20).unwrap();
                    run(&mut store, 1, &id, n);
                    let mut wait = to(&mut store, 1, &id, State::Waiting);
                    wait.reason = Some("review".into());
                    store.session_transition("svc", 1, &wait, 40).unwrap();
                }
            })
        };
        let reader = Store::open(&path, 60_000).unwrap();
        while !writer.is_finished() {
            let index = reader.session_index(&Filter::default()).unwrap();
            for (row, process) in &index.sessions {
                if row.state.has_process() {
                    let p = process.as_ref().expect("a process for a live turn");
                    assert_eq!(p.turn, row.turn);
                } else {
                    assert!(process.is_none());
                }
            }
            if let Some((row, turns)) = reader.session_show(&id).unwrap() {
                assert_eq!(turns.len() as u64, row.turn, "show reads one snapshot");
            }
        }
        writer.join().unwrap();
    }

    #[test]
    fn launch_keys_and_open_keys_are_idempotent() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let spec = OpenSpec {
            key: "open-1".into(),
            kind: "worker".into(),
            task: Some("task-x".into()),
            ..OpenSpec::default()
        };
        let first = store.session_open("svc", 1, &spec, 2, minter()).unwrap();
        let again = store
            .session_open("svc", 1, &spec, 3, || unreachable!("no new id"))
            .unwrap();
        assert!(again.replayed);
        assert_eq!(again.session.session_id, first.session.session_id);
        let other = OpenSpec {
            model: Some("m".into()),
            ..spec.clone()
        };
        assert!(matches!(
            store.session_open("svc", 1, &other, 3, minter()),
            Err(SessionError::KeyReused { .. })
        ));
        // A second live worker for the task is refused, under a new key.
        let busy = OpenSpec {
            key: "open-2".into(),
            ..spec.clone()
        };
        assert!(matches!(
            store.session_open("svc", 1, &busy, 3, minter()),
            Err(SessionError::TaskBusy { .. })
        ));
        // Another type on the same task is fine.
        let reviewer = OpenSpec {
            key: "open-r".into(),
            kind: "reviewer".into(),
            ..busy.clone()
        };
        store
            .session_open("svc", 1, &reviewer, 3, || "reviewer-1".into())
            .unwrap();
        let id = first.session.session_id;
        let s1 = start(&mut store, 1, &id, "launch-1");
        assert!(!s1.replayed);
        let records = kinds(&store).len();
        let s2 = start(&mut store, 1, &id, "launch-1");
        assert!(s2.replayed);
        assert_eq!(s2.turn.unwrap().turn, 1);
        assert_eq!(kinds(&store).len(), records, "a replay records nothing");
        // Once done, the task takes a new worker.
        run(&mut store, 1, &id, 1);
        let mut done = to(&mut store, 1, &id, State::Done);
        done.reason = Some("merge_ready".into());
        store.session_transition("svc", 1, &done, 40).unwrap();
        store
            .session_open("svc", 1, &busy, 41, || "worker-2".into())
            .unwrap();
    }

    #[test]
    fn reasons_turns_and_fields_are_checked() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let a = open(&mut store, 1, "a", None);
        let id = a.session_id.clone();
        let mut spec = to(&mut store, 1, &id, State::Starting);
        assert!(matches!(
            store.session_transition("svc", 1, &spec, 2),
            Err(SessionError::Field { field: "key", .. })
        ));
        spec.key = Some("l1".into());
        spec.reason = Some("why".into());
        assert!(matches!(
            store.session_transition("svc", 1, &spec, 2),
            Err(SessionError::BadReason { .. })
        ));
        start(&mut store, 1, &id, "l1");
        let mut wrong = to(&mut store, 1, &id, State::Running);
        wrong.turn = Some(7);
        assert!(matches!(
            store.session_transition("svc", 1, &wrong, 3),
            Err(SessionError::TurnMismatch {
                given: 7,
                current: 1
            })
        ));
        run(&mut store, 1, &id, 1);
        let mut wait = to(&mut store, 1, &id, State::Waiting);
        wait.reason = Some("nap".into());
        assert!(matches!(
            store.session_transition("svc", 1, &wait, 4),
            Err(SessionError::BadReason { .. })
        ));
        wait.reason = Some("review".into());
        wait.wait_on = Some("head 0123abcd".into());
        wait.exit = Some("handoff".into());
        let moved = store.session_transition("svc", 1, &wait, 5).unwrap();
        assert_eq!(moved.session.wait_on.as_deref(), Some("head 0123abcd"));
        let turn = moved.turn.unwrap();
        assert_eq!(turn.exit.as_deref(), Some("handoff"));
        assert_eq!(turn.ended_ms, Some(5));
        // `exit` on a move that ends no turn is refused.
        let mut park = to(&mut store, 1, &id, State::Parked);
        park.reason = Some("stop".into());
        park.exit = Some("x".into());
        assert!(matches!(
            store.session_transition("svc", 1, &park, 6),
            Err(SessionError::Field { field: "exit", .. })
        ));
        // Replacing the harness session needs a reason.
        let mut resume = to(&mut store, 1, &id, State::Starting);
        resume.key = Some("l2".into());
        resume.harness_session = Some("h1".into());
        store.session_transition("svc", 1, &resume, 7).unwrap();
        let mut stop = to(&mut store, 1, &id, State::Interrupted);
        stop.reason = Some("spawn_failed".into());
        store.session_transition("svc", 1, &stop, 8).unwrap();
        let mut rotate = to(&mut store, 1, &id, State::Starting);
        rotate.key = Some("l3".into());
        rotate.harness_session = Some("h2".into());
        assert!(matches!(
            store.session_transition("svc", 1, &rotate, 9),
            Err(SessionError::Field {
                field: "harness_session_reason",
                ..
            })
        ));
        rotate.harness_session_reason = Some("context_full".into());
        let moved = store.session_transition("svc", 1, &rotate, 9).unwrap();
        assert_eq!(moved.session.harness_session.as_deref(), Some("h2"));
        assert_eq!(moved.session.turn, 3);
    }

    /// SESSIONTIPCLEAR: an end that leaves the harness session out keeps
    /// the session's tip; an end that clears it leaves none, with its
    /// reason, so the next turn names a new one with no replace reason.
    #[test]
    fn an_end_clears_the_harness_session_only_when_it_says_so() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let id = open(&mut store, 1, "a", None).session_id;
        let run = |store: &mut Store, key: &str, turn: u64, now: u64| {
            let mut s = to(store, 1, &id, State::Starting);
            s.key = Some(key.into());
            if turn == 1 {
                s.harness_session = Some("h1".into());
            }
            store.session_transition("svc", 1, &s, now).unwrap();
            let mut r = to(store, 1, &id, State::Running);
            r.turn = Some(turn);
            r.pid = Some(4242);
            r.pid_start = Some("1".into());
            r.boot_id = Some("boot-a".into());
            store.session_transition("svc", 1, &r, now + 1).unwrap();
        };
        run(&mut store, "l1", 1, 2);
        // An end that omits the harness session keeps it.
        let mut wait = to(&mut store, 1, &id, State::Waiting);
        wait.reason = Some("answer".into());
        let kept = store.session_transition("svc", 1, &wait, 4).unwrap();
        assert_eq!(kept.session.harness_session.as_deref(), Some("h1"));
        assert_eq!(kept.session.harness_session_reason, None);
        run(&mut store, "l2", 2, 5);
        // A clear names no harness session, and needs a reason.
        let mut end = to(&mut store, 1, &id, State::Interrupted);
        end.reason = Some("resume_conflict".into());
        end.exit = Some("resume_conflict".into());
        end.clear_harness_session = true;
        end.harness_session = Some("h2".into());
        end.harness_session_reason = Some("resume_conflict".into());
        assert!(matches!(
            store.session_transition("svc", 1, &end, 7),
            Err(SessionError::Field {
                field: "clear_harness_session",
                ..
            })
        ));
        end.harness_session = None;
        end.harness_session_reason = None;
        assert!(matches!(
            store.session_transition("svc", 1, &end, 7),
            Err(SessionError::Field {
                field: "harness_session_reason",
                ..
            })
        ));
        let (row, _) = store.session_show(&id).unwrap().unwrap();
        assert_eq!(row.harness_session.as_deref(), Some("h1"), "refused");
        // The clear leaves none, with its reason, on the row and its read.
        end.harness_session_reason = Some("resume_conflict".into());
        let cleared = store.session_transition("svc", 1, &end, 7).unwrap();
        assert_eq!(cleared.session.harness_session, None);
        assert_eq!(
            cleared.session.harness_session_reason.as_deref(),
            Some("resume_conflict")
        );
        let (row, _) = store.session_show(&id).unwrap().unwrap();
        assert_eq!(row.harness_session, None);
        assert_eq!(
            row.harness_session_reason.as_deref(),
            Some("resume_conflict")
        );
        // The next turn names a new harness session: nothing to replace.
        let mut fresh = to(&mut store, 1, &id, State::Starting);
        fresh.key = Some("l3".into());
        fresh.harness_session = Some("h3".into());
        let moved = store.session_transition("svc", 1, &fresh, 8).unwrap();
        assert_eq!(moved.session.harness_session.as_deref(), Some("h3"));
    }

    #[test]
    fn touch_writes_at_most_once_a_minute_and_records_nothing() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let a = open(&mut store, 1, "a", None);
        start(&mut store, 1, &a.session_id, "l1");
        assert!(matches!(
            store.session_touch(1, &a.session_id, 1, 100),
            Err(SessionError::BadTransition { .. })
        ));
        run(&mut store, 1, &a.session_id, 1);
        let records = kinds(&store).len();
        assert!(
            store
                .session_touch(1, &a.session_id, 1, 100)
                .unwrap()
                .written
        );
        assert!(
            !store
                .session_touch(1, &a.session_id, 1, 100 + 59_999)
                .unwrap()
                .written
        );
        assert!(
            store
                .session_touch(1, &a.session_id, 1, 100 + 60_000)
                .unwrap()
                .written
        );
        assert_eq!(kinds(&store).len(), records);
        let (_, turns) = store.session_show(&a.session_id).unwrap().unwrap();
        assert_eq!(turns[0].last_output_ms, Some(60_100));
    }

    #[test]
    fn a_store_with_no_sessions_reads_as_none_and_lists_filter() {
        let (_d, mut store) = store();
        assert_eq!(store.session_list(&Filter::default()).unwrap(), vec![]);
        assert_eq!(store.session_incarnation().unwrap(), None);
        assert_eq!(store.session_show("nope").unwrap(), None);
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let a = open(&mut store, 1, "a", Some("task-a"));
        let b = open(&mut store, 1, "b", Some("task-b"));
        let mut done = to(&mut store, 1, &b.session_id, State::Done);
        done.reason = Some("abandoned".into());
        store.session_transition("svc", 1, &done, 5).unwrap();
        let live = store
            .session_list(&Filter {
                live: true,
                ..Filter::default()
            })
            .unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, a.session_id);
        let by_task = store
            .session_list(&Filter {
                task: Some("task-b".into()),
                states: vec![State::Done],
                ..Filter::default()
            })
            .unwrap();
        assert_eq!(by_task.len(), 1);
        let mut close = to(&mut store, 1, &b.session_id, State::Closed);
        close.reason = None;
        let closed = store.session_transition("svc", 1, &close, 6).unwrap();
        assert_eq!(closed.session.closed_ms, Some(6));
        assert!(matches!(
            store.session_transition("svc", 1, &close, 7),
            Err(SessionError::BadTransition { .. })
        ));
    }

    fn open_external(store: &mut Store, key: &str) -> SessionRow {
        let spec = OpenSpec {
            key: key.into(),
            kind: "worker".into(),
            owner: Owner::External,
            harness: Some("claude".into()),
            ..OpenSpec::default()
        };
        let id = format!("01a1e500-0000-7000-8000-{key:0>12}");
        store
            .session_open("svc", None, &spec, 10, move || id)
            .unwrap()
            .session
    }

    fn held_by(store: &Store, session: &str) -> Vec<String> {
        let (_, coordinator) = crate::store::load(&store.conn, store.ttl).unwrap();
        coordinator
            .session_leases(session)
            .map(|l| l.id.0.clone())
            .collect()
    }

    /// K1 R1: the owner is fixed at open, shown on the row, carried in
    /// every transition's record, and part of what a replayed open must
    /// match; absent, it is managed.
    #[test]
    fn a_session_s_owner_is_recorded_and_carried() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let managed = open(&mut store, 1, "m", None);
        assert_eq!(managed.owner, Owner::Managed);
        let ext = open_external(&mut store, "e");
        assert_eq!(ext.owner, Owner::External);
        let (row, _) = store.session_show(&ext.session_id).unwrap().unwrap();
        assert_eq!(row.owner, Owner::External);
        let listed = store.session_list(&Filter::default()).unwrap();
        let owners: Vec<_> = listed.iter().map(|r| r.owner).collect();
        assert_eq!(owners, [Owner::External, Owner::Managed], "in id order");
        let stored: Vec<Option<String>> = store
            .conn
            .prepare("SELECT owner FROM sessions ORDER BY session_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            stored,
            [Some("external".to_string()), Some("managed".to_string())],
            "both owners are written, not left null"
        );
        start(&mut store, 1, &ext.session_id, "launch-1");
        let bodies: Vec<Value> = kinds(&store)
            .into_iter()
            .filter(|(k, _)| k == TRANSITION)
            .map(|(_, b)| b)
            .collect();
        let owners: Vec<_> = bodies.iter().map(|b| b["owner"].clone()).collect();
        assert_eq!(
            owners,
            [json!("managed"), json!("external"), json!("external")]
        );
        // The same key as another owner is another session's key.
        let other = OpenSpec {
            key: "e".into(),
            kind: "worker".into(),
            harness: Some("claude".into()),
            ..OpenSpec::default()
        };
        assert!(matches!(
            store.session_open("svc", 1, &other, 11, minter()),
            Err(SessionError::KeyReused { .. })
        ));
    }

    /// K1 R2: a boot interrupts the managed sessions the old incarnation
    /// left running and leaves an external one as it was: its state, its
    /// open turn and the leases it holds.
    #[test]
    fn an_external_running_session_survives_a_boot() {
        use mdkg_coord::{Command, Outcome, Scope};
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let managed = open(&mut store, 1, "m", None);
        start(&mut store, 1, &managed.session_id, "launch-m");
        run(&mut store, 1, &managed.session_id, 1);
        let ext = open_external(&mut store, "e");
        start(&mut store, 1, &ext.session_id, "launch-e");
        run(&mut store, 1, &ext.session_id, 1);
        let claimed = store
            .execute(&Command::Claim {
                owner: "x".into(),
                scope: Scope::new("src/lib.rs"),
                mode: mdkg_coord::Mode::Exclusive,
                now: 31,
                request: None,
                node: None,
                branch: None,
            })
            .unwrap();
        let Outcome::Lease { lease } = claimed else {
            panic!("claimed: {claimed:?}");
        };
        store
            .execute(&Command::Hold {
                owner: "x".into(),
                lease: lease.clone(),
                session: ext.session_id.clone(),
            })
            .unwrap();
        // A starting external session is left alone too: no `gap`.
        let fresh = open_external(&mut store, "f");
        start(&mut store, 1, &fresh.session_id, "launch-f");

        let booted = store.session_boot("svc", "boot-b", None, 40).unwrap();
        let settled: Vec<_> = booted.settled.iter().map(|s| &s.session_id).collect();
        assert_eq!(settled, [&managed.session_id], "only the managed one");
        let (row, turns) = store.session_show(&ext.session_id).unwrap().unwrap();
        assert_eq!(row.state, State::Running);
        assert_eq!(row.reason, None);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].ended_ms, None, "its turn is still open");
        assert_eq!(turns[0].exit, None);
        assert_eq!(held_by(&store, &ext.session_id), [lease.0]);
        let (fresh_row, _) = store.session_show(&fresh.session_id).unwrap().unwrap();
        assert_eq!(fresh_row.state, State::Starting);
        let (m, _) = store.session_show(&managed.session_id).unwrap().unwrap();
        assert_eq!(m.state, State::Interrupted);
    }

    /// K1 R3: after a boot, an external session's writer moves and
    /// touches it with no incarnation, or the old one, and the record
    /// carries the newest; a managed session's stale writer is still
    /// refused, and a managed write must name an incarnation.
    #[test]
    fn external_writes_are_fenced_by_the_session_not_the_incarnation() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", None, 1).unwrap();
        let managed = open(&mut store, 1, "m", None);
        let ext = open_external(&mut store, "e");
        start(&mut store, 1, &ext.session_id, "launch-e");
        store.session_boot("svc", "boot-a", None, 25).unwrap();

        // The writer from incarnation 1 confirms the start it made.
        let mut running = to(&mut store, 1, &ext.session_id, State::Running);
        running.turn = Some(1);
        running.pid = Some(4242);
        running.pid_start = Some("1794850000".into());
        running.boot_id = Some("boot-a".into());
        let moved = store.session_transition("svc", 1, &running, 30).unwrap();
        assert_eq!(moved.session.state, State::Running);
        assert!(
            store
                .session_touch(None, &ext.session_id, 1, 100)
                .unwrap()
                .written
        );
        assert!(
            store.session_touch(1, &ext.session_id, 2, 200).is_err(),
            "still fenced by its open turn"
        );
        let mut wait = to(&mut store, 2, &ext.session_id, State::Waiting);
        wait.reason = Some("answer".into());
        assert!(store.session_vet(None, &wait).unwrap());
        store.session_transition("svc", None, &wait, 40).unwrap();
        // ... and by its own state: the table still applies.
        let again = to(&mut store, 2, &ext.session_id, State::Running);
        assert!(matches!(
            store.session_transition("svc", None, &again, 41),
            Err(SessionError::BadTransition { .. })
        ));
        let last = kinds(&store).pop().unwrap().1;
        assert_eq!(last["to"], "waiting");
        assert_eq!(last["incarnation"], 2, "the newest, not the one it named");

        // A managed session's writer is fenced as before.
        let mut held = to(&mut store, 1, &managed.session_id, State::Held);
        held.reason = Some("stop".into());
        assert!(matches!(
            store.session_transition("svc", 1, &held, 50),
            Err(SessionError::StaleIncarnation {
                given: 1,
                current: 2
            })
        ));
        assert!(matches!(
            store.session_transition("svc", None, &held, 50),
            Err(SessionError::Field {
                field: "incarnation",
                ..
            })
        ));
        assert!(matches!(
            store.session_touch(1, &managed.session_id, 1, 50),
            Err(SessionError::StaleIncarnation { .. })
        ));
        store.session_transition("svc", 2, &held, 51).unwrap();
        // A stale writer naming no session hears it is stale.
        let ghost = to(&mut store, 1, "no-such-session", State::Held);
        assert!(matches!(
            store.session_transition("svc", 1, &ghost, 52),
            Err(SessionError::StaleIncarnation { .. })
        ));
    }

    /// An external session needs no boot: before the first, it opens and
    /// starts under incarnation 0.
    #[test]
    fn an_external_session_needs_no_incarnation() {
        let (_d, mut store) = store();
        let ext = open_external(&mut store, "e");
        let moved = start(&mut store, 7, &ext.session_id, "launch-e");
        assert_eq!(moved.turn.unwrap().incarnation, 0);
        let spec = OpenSpec {
            key: "m".into(),
            kind: "worker".into(),
            ..OpenSpec::default()
        };
        assert!(matches!(
            store.session_open("svc", 1, &spec, 10, minter()),
            Err(SessionError::NoIncarnation)
        ));
    }

    /// K1 R4: the `owner` column is nullable and added by a guarded ALTER.
    /// A store from before it reads every row as managed (reads don't
    /// alter it), and a build from before it reads and writes a store
    /// this build wrote through its own column lists.
    #[test]
    fn stores_from_before_and_after_the_owner_column_read_both_ways() {
        let (_d, mut store) = store();
        // A store a build before the column wrote: its schema and insert.
        store.conn.execute_batch(SCHEMA).unwrap();
        let old_insert = "INSERT INTO sessions (session_id, open_key, type, state, turn, \
             created_ms, updated_ms, open_context) VALUES (?1, ?2, 'worker', 'running', 1, 5, 5, '[]')";
        store
            .conn
            .execute(
                old_insert,
                params!["01a1e500-0000-7000-8000-00000000000a", "old"],
            )
            .unwrap();
        assert!(!has_owner(&store.conn).unwrap());
        let (row, _) = store
            .session_show("01a1e500-0000-7000-8000-00000000000a")
            .unwrap()
            .unwrap();
        assert_eq!(row.owner, Owner::Managed);
        assert_eq!(
            store.session_list(&Filter::default()).unwrap().len(),
            1,
            "a list reads it too"
        );
        assert_eq!(
            may_hold(&store.conn, "01a1e500-0000-7000-8000-00000000000a").unwrap(),
            Holdable::Live
        );
        assert!(!has_owner(&store.conn).unwrap(), "reads never alter");

        // This build's first write adds the column; the old row stays
        // managed, so the boot interrupts it.
        let booted = store.session_boot("svc", "boot-a", None, 10).unwrap();
        assert!(has_owner(&store.conn).unwrap());
        assert_eq!(booted.settled.len(), 1);
        let ext = open_external(&mut store, "e");

        // A build before the column: its select and insert by name.
        let old_columns = "session_id, open_key, type, flow, task, reports_to, harness, \
             model, effort, harness_session, harness_session_reason, cwd, branch, head, state, \
             reason, wait_on, turn, created_ms, updated_ms, closed_ms";
        let seen: Vec<(String, String)> = store
            .conn
            .prepare(&format!(
                "SELECT {old_columns}, open_context FROM sessions ORDER BY session_id"
            ))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(14)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.contains(&(ext.session_id.clone(), "planned".to_string())));
        store
            .conn
            .execute(
                old_insert,
                params!["01a1e500-0000-7000-8000-00000000000b", "old-2"],
            )
            .unwrap();
        let (row, _) = store
            .session_show("01a1e500-0000-7000-8000-00000000000b")
            .unwrap()
            .unwrap();
        assert_eq!(row.owner, Owner::Managed, "its rows read as managed");
    }

    /// Schema "9" boot dispositions: `session.boot` atomically persists caller-
    /// validated `hold`/`resume` dispositions in the same SQLite transaction
    /// that interrupts running sessions; dispositions survive a subsequent
    /// crash/reboot until explicitly cleared or cleared on transition.
    #[test]
    fn boot_persists_hold_and_resume_dispositions_and_survives_crash_reboots() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
        let s1 = open(&mut store, 1, "k1", None).session_id;
        let s2 = open(&mut store, 1, "k2", None).session_id;
        let s_planned = open(&mut store, 1, "k3", None).session_id;
        let _ext = open_external(&mut store, "ext");

        for (id, launch, pid) in [(&s1, "l1", 101), (&s2, "l2", 102)] {
            let mut start = to(&mut store, 1, id, State::Starting);
            start.key = Some(launch.into());
            store.session_transition("svc", 1, &start, 10).unwrap();
            let mut run = to(&mut store, 1, id, State::Running);
            run.turn = Some(1);
            run.pid = Some(pid);
            run.pid_start = Some(format!("start-{pid}"));
            run.boot_id = Some("boot-a".into());
            store.session_transition("svc", 1, &run, 11).unwrap();
        }

        let specs = vec![
            BootDispositionSpec {
                session_id: s1.clone(),
                turn: 1,
                disposition: BootDispositionKind::Hold,
                reason: Some("unproven_process".into()),
                deadline_ms: None,
            },
            BootDispositionSpec {
                session_id: s2.clone(),
                turn: 1,
                disposition: BootDispositionKind::Resume,
                reason: None,
                deadline_ms: Some(30_020),
            },
        ];
        let boot2 = store
            .session_boot_with_dispositions("svc", "boot-a", Some(2), &specs, 20)
            .unwrap();
        assert_eq!(boot2.incarnation.incarnation, 2);
        assert_eq!(boot2.settled.len(), 2);
        assert_eq!(boot2.dispositions.len(), 2);
        assert_eq!(boot2.dispositions[0].session_id, s1);
        assert_eq!(boot2.dispositions[0].disposition, BootDispositionKind::Hold);
        assert_eq!(
            boot2.dispositions[0].reason.as_deref(),
            Some("unproven_process")
        );
        assert_eq!(boot2.dispositions[0].turn, 1);
        assert_eq!(boot2.dispositions[1].session_id, s2);
        assert_eq!(
            boot2.dispositions[1].disposition,
            BootDispositionKind::Resume
        );
        assert_eq!(boot2.dispositions[1].deadline_ms, Some(30_020));

        // Durable read APIs reflect both dispositions in one snapshot.
        let all = store.session_boot_dispositions().unwrap();
        assert_eq!(all, boot2.dispositions);
        assert_eq!(
            store.session_boot_disposition(&s1).unwrap(),
            Some(boot2.dispositions[0].clone())
        );
        assert_eq!(store.session_boot_disposition(&s_planned).unwrap(), None);

        let filtered = store
            .session_index(&Filter {
                has_boot_disposition: true,
                ..Filter::default()
            })
            .unwrap();
        let filtered_ids: Vec<&str> = filtered
            .sessions
            .iter()
            .map(|(s, _)| s.session_id.as_str())
            .collect();
        assert_eq!(filtered_ids, vec![s1.as_str(), s2.as_str()]);
        assert_eq!(filtered.boot_dispositions.len(), 2);

        // Simulated crash between `session.boot` and downstream `settle` enqueue:
        // a fresh incarnation booting with empty dispositions MUST NOT wipe
        // unconsumed dispositions from incarnation 2.
        let boot3 = store.session_boot("svc", "boot-a", Some(3), 30).unwrap();
        assert_eq!(boot3.incarnation.incarnation, 3);
        assert!(boot3.settled.is_empty());
        assert!(boot3.dispositions.is_empty());
        assert_eq!(
            store.session_boot_dispositions().unwrap(),
            boot2.dispositions
        );

        // Stale incarnation cannot clear; current incarnation clears and
        // advances the log head (F5), while a repeat no-op clear does not.
        assert!(matches!(
            store.session_clear_boot_disposition("svc", 2, &s2),
            Err(SessionError::StaleIncarnation {
                given: 2,
                current: 3
            })
        ));
        let head_before_clear = crate::log::head(&store.conn).unwrap();
        assert!(store.session_clear_boot_disposition("svc", 3, &s2).unwrap());
        let head_after_clear = crate::log::head(&store.conn).unwrap();
        assert_ne!(head_after_clear, head_before_clear);
        assert!(!store.session_clear_boot_disposition("svc", 3, &s2).unwrap());
        assert_eq!(crate::log::head(&store.conn).unwrap(), head_after_clear);
        assert_eq!(store.session_boot_disposition(&s2).unwrap(), None);

        // Transitioning `s1` out of `Interrupted` (e.g., to `Starting` for
        // turn 2, even without `clear_boot_disposition: true`) atomically
        // clears the turn-1 disposition so it never leaks into turn 2 (F2).
        let mut launch_turn2 = to(&mut store, 3, &s1, State::Starting);
        launch_turn2.key = Some("l1-turn2".into());
        store
            .session_transition("svc", 3, &launch_turn2, 40)
            .unwrap();
        assert_eq!(store.session_boot_disposition(&s1).unwrap(), None);
        assert!(store.session_boot_dispositions().unwrap().is_empty());

        // A later boot interrupting turn 2 must NOT resurface turn 1's cleared
        // disposition.
        let boot4 = store.session_boot("svc", "boot-a", Some(4), 50).unwrap();
        assert_eq!(boot4.settled.len(), 1);
        assert_eq!(boot4.settled[0].turn, 2);
        assert!(store.session_boot_dispositions().unwrap().is_empty());
        store.verify_log().expect("chain valid");
    }

    /// Schema "9" boot dispositions (negative): invalid/unknown/external/non-interrupted or
    /// malformed boot dispositions abort the entire `session.boot` transaction
    /// atomically without partial state updates; legacy calls without
    /// dispositions leave existing behavior and log format unchanged.
    #[test]
    fn boot_with_invalid_disposition_aborts_atomically_and_legacy_stays_unchanged() {
        let (_d, mut store) = store();
        store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
        let running = open(&mut store, 1, "run", None).session_id;
        let planned = open(&mut store, 1, "plan", None).session_id;
        let ext = open_external(&mut store, "ext").session_id;

        let mut start = to(&mut store, 1, &running, State::Starting);
        start.key = Some("l-run".into());
        store.session_transition("svc", 1, &start, 10).unwrap();
        let mut run = to(&mut store, 1, &running, State::Running);
        run.turn = Some(1);
        run.pid = Some(55);
        run.pid_start = Some("p-55".into());
        run.boot_id = Some("boot-a".into());
        store.session_transition("svc", 1, &run, 11).unwrap();

        // Also claim a managed queue item under incarnation 1 to prove a failed
        // boot does NOT partially requeue it.
        let queued = store
            .queue_enqueue(
                "svc",
                1,
                &crate::queue::EnqueueSpec {
                    key: "q-atomic".into(),
                    kind: "work".into(),
                    class: "work".into(),
                    priority: 1,
                    subject: running.clone(),
                    handler: "rule".into(),
                    agent: Some("lane".into()),
                    deadline_ms: Some(900),
                },
                12,
                || "qi-atomic".into(),
            )
            .unwrap();
        store
            .queue_claim(
                "svc",
                1,
                &crate::queue::ClaimSpec {
                    by: "svc".into(),
                    limit: 1,
                    ..crate::queue::ClaimSpec::default()
                },
                13,
            )
            .unwrap();

        let head_before = crate::log::head(&store.conn).unwrap();

        // 1. Unknown session ID (paired with valid running session) aborts all.
        let err = store
            .session_boot_with_dispositions(
                "svc",
                "boot-a",
                Some(2),
                &[
                    BootDispositionSpec {
                        session_id: running.clone(),
                        turn: 1,
                        disposition: BootDispositionKind::Resume,
                        reason: None,
                        deadline_ms: Some(1000),
                    },
                    BootDispositionSpec {
                        session_id: "01a1e500-0000-7000-8000-999999999999".into(),
                        turn: 1,
                        disposition: BootDispositionKind::Hold,
                        reason: Some("unproven_process".into()),
                        deadline_ms: None,
                    },
                ],
                20,
            )
            .unwrap_err();
        assert!(matches!(err, SessionError::NotFound(_)), "{err:?}");

        // 2. External session aborts all.
        let err = store
            .session_boot_with_dispositions(
                "svc",
                "boot-a",
                Some(2),
                &[BootDispositionSpec {
                    session_id: ext.clone(),
                    turn: 1,
                    disposition: BootDispositionKind::Hold,
                    reason: None,
                    deadline_ms: None,
                }],
                20,
            )
            .unwrap_err();
        assert!(matches!(err, SessionError::Field { .. }), "{err:?}");

        // 3. Non-interrupted managed session (`planned`) aborts all.
        let err = store
            .session_boot_with_dispositions(
                "svc",
                "boot-a",
                Some(2),
                &[BootDispositionSpec {
                    session_id: planned.clone(),
                    turn: 1,
                    disposition: BootDispositionKind::Resume,
                    reason: None,
                    deadline_ms: None,
                }],
                20,
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                SessionError::BadTransition {
                    from: State::Planned,
                    to: State::Interrupted
                }
            ),
            "{err:?}"
        );

        // 3b. Observed turn mismatch (e.g. caller validated turn 2 while live
        // row is on turn 1, or vice versa) aborts the entire boot tx (F1).
        let err = store
            .session_boot_with_dispositions(
                "svc",
                "boot-a",
                Some(2),
                &[BootDispositionSpec {
                    session_id: running.clone(),
                    turn: 2,
                    disposition: BootDispositionKind::Resume,
                    reason: None,
                    deadline_ms: Some(1000),
                }],
                20,
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                SessionError::TurnMismatch {
                    given: 2,
                    current: 1
                }
            ),
            "{err:?}"
        );

        // 4. Duplicate session, bad reason token, turn == 0, deadline on `hold`,
        // and deadline > i64::MAX all abort.
        for bad in [
            vec![
                BootDispositionSpec {
                    session_id: running.clone(),
                    turn: 1,
                    disposition: BootDispositionKind::Hold,
                    reason: None,
                    deadline_ms: None,
                },
                BootDispositionSpec {
                    session_id: running.clone(),
                    turn: 1,
                    disposition: BootDispositionKind::Resume,
                    reason: None,
                    deadline_ms: None,
                },
            ],
            vec![BootDispositionSpec {
                session_id: running.clone(),
                turn: 0,
                disposition: BootDispositionKind::Hold,
                reason: None,
                deadline_ms: None,
            }],
            vec![BootDispositionSpec {
                session_id: running.clone(),
                turn: 1,
                disposition: BootDispositionKind::Hold,
                reason: Some("BAD REASON".into()),
                deadline_ms: None,
            }],
            vec![BootDispositionSpec {
                session_id: running.clone(),
                turn: 1,
                disposition: BootDispositionKind::Hold,
                reason: None,
                deadline_ms: Some(100),
            }],
            vec![BootDispositionSpec {
                session_id: running.clone(),
                turn: 1,
                disposition: BootDispositionKind::Resume,
                reason: None,
                deadline_ms: Some(u64::MAX),
            }],
        ] {
            let err = store
                .session_boot_with_dispositions("svc", "boot-a", Some(2), &bad, 20)
                .unwrap_err();
            assert!(matches!(err, SessionError::Field { .. }), "{err:?}");
        }

        // Verify ZERO partial state updates landed across all failed attempts.
        assert_eq!(store.session_incarnation().unwrap().unwrap().incarnation, 1);
        let (row, turns) = store.session_show(&running).unwrap().unwrap();
        assert_eq!(row.state, State::Running);
        assert_eq!(turns[0].exit, None);
        assert_eq!(
            store
                .queue_show(&queued.item.item_id, 20)
                .unwrap()
                .unwrap()
                .state,
            crate::queue::ItemState::Claimed
        );
        assert!(store.session_boot_dispositions().unwrap().is_empty());
        assert_eq!(crate::log::head(&store.conn).unwrap(), head_before);

        // Legacy call without dispositions still succeeds and leaves log body free
        // of any `dispositions` field.
        let legacy = store.session_boot("svc", "boot-a", Some(2), 25).unwrap();
        assert!(legacy.dispositions.is_empty());
        let record: String = store
            .conn
            .query_row(
                "SELECT record FROM log WHERE seq = ?1",
                [i(legacy.seq)],
                |r| r.get(0),
            )
            .unwrap();
        let parsed: Value = serde_json::from_str(&record).unwrap();
        assert!(parsed["body"].get("dispositions").is_none(), "{parsed}");
    }
}
