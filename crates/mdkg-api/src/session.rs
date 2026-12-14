//! `session.*`: the graph's index of agent sessions and their turns
//! ([`mdkg_coord_sqlite::session`]), one function per operation.
//!
//! - Writes (`boot`, `open`, `transition`, `touch`) to a managed
//!   session are the agent service's: each but `boot` names the
//!   incarnation `boot` minted, and the kernel refuses any other
//!   (`session.stale_incarnation`). An external session (`owner:
//!   external`, an attached harness session the service didn't start) is
//!   fenced by its own id and state instead, so a service restart doesn't
//!   strand it. Every move is checked against the transition table
//!   (`session.bad_transition`) and recorded, which the event stream
//!   carries as `mdkg.session.<state>`.
//! - `boot` interrupts the managed sessions older incarnations left with
//!   a process, leaves external ones alone, and re-opens the queue items
//!   older incarnations had claimed ([`mdkg_coord_sqlite::queue`]), in the
//!   same transaction; an external session's claims last while their
//!   leases do. `touch` renews those leases, and an external session's
//!   move to done, closed or interrupted re-opens its claims.
//! - Reads (`list`, `show`) answer from the rows; a graph with no store,
//!   or none with sessions yet, lists none. `turns` and `events` page
//!   through one session's turns and transitions from a cursor
//!   ([`pages`]).

mod abandon;
pub use abandon::AbandonmentData;
mod lane;
mod pages;
pub use pages::{EventsData, PageRequest, PagedTurn, SessionEventData, TurnsData};
pub(crate) use pages::{events, turns};

use mdkg_coord_sqlite::session::{
    BootDispositionKind, BootDispositionRow, BootDispositionSpec, Booted, Filter, Moved, OpenSpec,
    Owner, SessionError, SessionRow, State, TransitionSpec, TurnRow,
};
use mdkg_coord_sqlite::{Store, StoreError};
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Call;
use crate::records::{comma_list, flag, integer};

/// One caller-validated boot disposition supplied to `session.boot`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BootDispositionRequest {
    /// The managed session id (must be interrupted by this boot or already interrupted).
    pub session: String,
    /// The session turn observed by the caller when validating this decision;
    /// must match the live row inside the boot transaction before settling.
    #[serde(default, deserialize_with = "integer")]
    pub turn: Option<i64>,
    /// `hold` or `resume`.
    pub disposition: String,
    /// Optional short lowercase reason token (e.g. `unproven_process`).
    pub reason: Option<String>,
    /// Optional due timestamp in milliseconds since the epoch (`resume` only).
    #[serde(default, deserialize_with = "integer")]
    pub deadline_ms: Option<i64>,
}

/// `session boot`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BootRequest {
    /// The machine's boot id: a new one means the machine restarted.
    pub boot_id: String,
    /// The service's process id.
    #[serde(default, deserialize_with = "integer")]
    pub pid: Option<i64>,
    /// Optional caller-validated boot dispositions persisted atomically inside
    /// the `session.boot` transaction.
    #[serde(default)]
    pub dispositions: Vec<BootDispositionRequest>,
}

/// `session clear-boot-disposition`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClearBootDispositionRequest {
    /// The session's id.
    pub session: String,
    /// The incarnation `session boot` minted.
    #[serde(default, deserialize_with = "integer")]
    pub incarnation: Option<i64>,
}

/// `session open`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenRequest {
    /// The incarnation `session boot` minted: required for a managed
    /// session, ignored for an external one.
    #[serde(default, deserialize_with = "integer")]
    pub incarnation: Option<i64>,
    /// The caller's idempotency key: the same key opens the same session.
    pub key: String,
    /// The session's type (a token the caller's flows name).
    #[serde(rename = "type")]
    pub kind: String,
    /// Who runs its processes: `managed` (the agent service; the default)
    /// or `external` (an attached session the service didn't start, left
    /// alone by `session boot` and fenced by its own id and state).
    pub owner: Option<String>,
    pub flow: Option<String>,
    /// The node the session is assigned (`task-<uuid>`).
    pub task: Option<String>,
    /// A `reviewer` session's lane (the reviewer agent it runs), an agent
    /// name (1 to 120 of `a-z0-9-_.:`): a task holds one live reviewer
    /// session per lane, where a reviewer with no lane holds the task alone. Refused on any other type. A
    /// committed reviewer agent opening its own session runs in the lane
    /// of its name: left out, it's that name, and any other is refused.
    pub lane: Option<String>,
    /// The session this one reports to.
    pub reports_to: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub harness_session: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
}

/// `session transition`'s request.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransitionRequest {
    /// The session's id.
    pub session: String,
    /// The state to move to.
    pub to: String,
    /// If set, refuse the move unless the session is currently in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_from: Option<String>,
    /// If set, refuse the move unless the session's current turn matches.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "integer"
    )]
    pub expected_turn: Option<i64>,
    /// The incarnation `session boot` minted: required for a managed
    /// session, ignored for an external one.
    #[serde(default, deserialize_with = "integer")]
    pub incarnation: Option<i64>,
    pub reason: Option<String>,
    /// For done/abandoned only, launcher_lost or superseded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// Operator evidence, preserved byte for byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<String>,
    /// What a `waiting` session waits on.
    pub wait_on: Option<String>,
    /// The launch key, for `starting`: the same key starts the same turn.
    pub key: Option<String>,
    /// The open turn, for `running`.
    #[serde(default, deserialize_with = "integer")]
    pub turn: Option<i64>,
    #[serde(default, deserialize_with = "integer")]
    pub pid: Option<i64>,
    /// The process's start time, as the caller reads it.
    pub pid_start: Option<String>,
    pub boot_id: Option<String>,
    /// How the open turn ended, for a move that ends it.
    pub exit: Option<String>,
    pub harness_session: Option<String>,
    /// Why the harness session was replaced or cleared: required to
    /// replace one, and to clear it.
    pub harness_session_reason: Option<String>,
    /// Clear the harness session to none, with `harness_session_reason`
    /// (a resume that conflicted, say). Leaving `harness_session` out
    /// keeps the session's old one.
    #[serde(default, deserialize_with = "flag")]
    pub clear_harness_session: bool,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
    /// Clear any pending durable boot disposition for this session inside the
    /// same transaction.
    #[serde(default, deserialize_with = "flag")]
    pub clear_boot_disposition: bool,
}

/// `session touch`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TouchRequest {
    pub session: String,
    /// The open turn: required while the session is running. An external
    /// session that isn't running (but not done, closed or interrupted)
    /// only renews its queue claims' leases, and needs none.
    #[serde(default, deserialize_with = "integer")]
    pub turn: Option<i64>,
    /// The incarnation `session boot` minted: required for a managed
    /// session, ignored for an external one.
    #[serde(default, deserialize_with = "integer")]
    pub incarnation: Option<i64>,
}

/// `session list`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// Only sessions in these states.
    #[serde(default, deserialize_with = "comma_list")]
    pub state: Vec<String>,
    /// Only sessions not done or closed.
    #[serde(default, deserialize_with = "flag")]
    pub live: bool,
    pub task: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// Only sessions with a pending durable boot disposition.
    #[serde(default, deserialize_with = "flag")]
    pub boot_dispositions: bool,
}

/// `session show`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {
    pub session: String,
}

/// A turn: one process a session ran.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TurnData {
    pub turn: u64,
    pub launch_key: String,
    /// The incarnation that started it.
    pub incarnation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    pub started_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
}

impl From<TurnRow> for TurnData {
    fn from(t: TurnRow) -> Self {
        Self {
            turn: t.turn,
            launch_key: t.launch_key,
            incarnation: t.incarnation,
            pid: t.pid,
            pid_start: t.pid_start,
            boot_id: t.boot_id,
            started_ms: t.started_ms,
            running_ms: t.running_ms,
            last_output_ms: t.last_output_ms,
            ended_ms: t.ended_ms,
            exit: t.exit,
        }
    }
}

/// A session as its row holds it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandonment_cause: Option<String>,
    /// Its id, a UUIDv7.
    pub session: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// `managed` (the agent service runs it) or `external` (attached).
    pub owner: String,
    /// `planned`, `starting`, `running`, `waiting`, `done`, `closed`,
    /// `interrupted`, `held` or `parked`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_on: Option<String>,
    /// Its newest turn; 0 before the first.
    pub turn: u64,
    pub open_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// A reviewer session's lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reports_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_ms: Option<u64>,
    /// The open turn of a `starting` or `running` session: its process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<TurnData>,
    /// Pending durable boot disposition recorded by `session.boot`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_disposition: Option<BootDispositionData>,
}

impl From<SessionRow> for SessionData {
    fn from(s: SessionRow) -> Self {
        Self {
            abandonment_cause: s.abandonment_cause,
            session: s.session_id,
            kind: s.kind,
            owner: s.owner.as_str().into(),
            state: s.state.as_str().into(),
            reason: s.reason,
            wait_on: s.wait_on,
            turn: s.turn,
            open_key: s.open_key,
            flow: s.flow,
            task: s.task,
            lane: s.lane,
            reports_to: s.reports_to,
            harness: s.harness,
            model: s.model,
            effort: s.effort,
            harness_session: s.harness_session,
            harness_session_reason: s.harness_session_reason,
            cwd: s.cwd,
            branch: s.branch,
            head: s.head,
            created_ms: s.created_ms,
            updated_ms: s.updated_ms,
            closed_ms: s.closed_ms,
            process: None,
            boot_disposition: None,
        }
    }
}

/// One durable boot disposition recorded by `session.boot`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BootDispositionData {
    pub session: String,
    pub incarnation: u64,
    pub turn: u64,
    /// `hold` or `resume`.
    pub disposition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    pub recorded_ms: u64,
}

impl From<BootDispositionRow> for BootDispositionData {
    fn from(d: BootDispositionRow) -> Self {
        Self {
            session: d.session_id,
            incarnation: d.incarnation,
            turn: d.turn,
            disposition: d.disposition.as_str().into(),
            reason: d.reason,
            deadline_ms: d.deadline_ms,
            recorded_ms: d.recorded_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ClearBootDispositionData {
    pub session: String,
    /// Whether a pending boot disposition existed and was cleared.
    pub cleared: bool,
}

/// One session a boot interrupted.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SettledData {
    pub session: String,
    /// `starting` or `running`.
    pub from: String,
    /// `gap`, `boot` or `restart`.
    pub reason: String,
    pub turn: u64,
    pub seq: u64,
}

/// One queue item a boot re-opened.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RequeuedData {
    pub item: String,
    /// The incarnation whose claim it was; absent for an external
    /// session's claim, whose lease had expired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<u64>,
    /// The session the claim was made for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BootData {
    /// The new incarnation: every session write names it.
    pub incarnation: u64,
    pub boot_id: String,
    /// The incarnation it replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<u64>,
    /// The machine restarted since the previous incarnation.
    pub rebooted: bool,
    /// The managed sessions the previous incarnations left with a
    /// process, now interrupted. External sessions are never settled.
    pub settled: Vec<SettledData>,
    /// The queue items older incarnations had claimed, and those whose
    /// claim leases had expired, open again. An external session's claim
    /// with a live lease is never re-opened by a boot.
    pub requeued: Vec<RequeuedData>,
    /// The caller-validated boot dispositions atomically persisted by this
    /// boot; omitted when empty for backward compatibility.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispositions: Vec<BootDispositionData>,
    /// The `session.boot` record's seq.
    pub seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MovedData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<AbandonmentData>,
    pub session: SessionData,
    /// The state before; absent for an open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The turn this move started, confirmed or ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnData>,
    /// The key was used before: nothing was written.
    pub replayed: bool,
    /// The record's seq; absent when nothing was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// The leases the move released: all the session held for `done`;
    /// for a wait for review, its committed, clean path leases, which a
    /// resume claims again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub released: Vec<String>,
    /// For a resume (`starting`): the scopes it claimed again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reclaimed: Vec<String>,
}

impl From<Moved> for MovedData {
    fn from(m: Moved) -> Self {
        Self {
            receipt: m.receipt.map(Into::into),
            session: m.session.into(),
            from: m.from.map(|s| s.as_str().into()),
            turn: m.turn.map(Into::into),
            replayed: m.replayed,
            seq: m.seq,
            released: m.released,
            reclaimed: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TouchData {
    /// Whether it wrote the turn's last output time: at most once a
    /// minute per turn.
    pub written: bool,
    /// The queue claims whose leases it renewed: an external session's
    /// unexpired ones, every touch.
    pub renewed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListData {
    /// The newest incarnation; absent before the first boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<u64>,
    pub sessions: Vec<SessionData>,
    /// Listed sessions recorded as `starting` or `running`, even without an open turn or PID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<usize>,
    /// Listed sessions recorded as `interrupted`, `parked`, `held`, `planned` or `waiting`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<usize>,
}

impl ListData {
    /// Returns (running, unresolved) for the listed sessions. Older v1 replies
    /// omit the counts, so derive them from the same recorded states.
    pub fn counts(&self) -> (usize, usize) {
        if let (Some(running), Some(unresolved)) = (self.running, self.unresolved) {
            return (running, unresolved);
        }
        count_states(self.sessions.iter().filter_map(|s| State::parse(&s.state)))
    }
}

fn count_states(states: impl Iterator<Item = State>) -> (usize, usize) {
    let (mut running, mut unresolved) = (0, 0);
    for state in states {
        running += usize::from(state.is_running());
        unresolved += usize::from(state.is_unresolved());
    }
    (running, unresolved)
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ShowData {
    pub session: SessionData,
    /// Every turn, oldest first.
    pub turns: Vec<TurnData>,
}

fn actor(call: &Call) -> &str {
    call.actor().unwrap_or(mdkg_coord_sqlite::log::SYSTEM_ACTOR)
}

fn usage(why: impl Into<String>) -> GraphError {
    GraphError::usage(Code::UsageInvalidArguments, why)
}

pub(crate) fn session_error(e: SessionError) -> GraphError {
    let text = e.to_string();
    match e {
        SessionError::ActorNotAllowed => GraphError::usage(Code::ApiActorNotAllowed, text),
        SessionError::AbandonConflict => GraphError::conflict(Code::SessionAbandonConflict, text),
        SessionError::Abandoned => GraphError::conflict(Code::SessionEnded, text),
        SessionError::InvalidIdentity => GraphError::failure(Code::StoreIntegrity, text),
        SessionError::NoIncarnation => GraphError::conflict(Code::SessionNoIncarnation, text)
            .with_hint("the agent service runs `session boot` first"),
        SessionError::StaleIncarnation { .. } => {
            GraphError::conflict(Code::SessionStaleIncarnation, text)
        }
        SessionError::NotFound(_) => GraphError::not_found(Code::SessionNotFound, text),
        SessionError::BadTransition { .. } => {
            GraphError::conflict(Code::SessionBadTransition, text)
        }
        SessionError::BadReason { .. } => GraphError::usage(Code::SessionBadReason, text),
        SessionError::Field { .. } => usage(text),
        SessionError::KeyReused { .. } | SessionError::LaunchKeyReused { .. } => {
            GraphError::conflict(Code::SessionKeyReused, text)
        }
        SessionError::TaskBusy { .. } => GraphError::conflict(Code::SessionTaskBusy, text),
        SessionError::StateMismatch { .. } => {
            GraphError::conflict(Code::SessionStateMismatch, text)
        }
        SessionError::TurnMismatch { .. } | SessionError::ExpectedTurnMismatch { .. } => {
            GraphError::conflict(Code::SessionTurnMismatch, text)
        }
        SessionError::Store(e) => crate::store::store_error(e),
        SessionError::Lease(e) => crate::leases::model::refusal(&e),
    }
}

fn store_error(e: StoreError) -> GraphError {
    crate::store::store_error(e)
}

/// Whether `session` holds a lease a wait for review could give up
/// ([`crate::leases::session::parkable`] judges which).
fn holds_path_leases(store: &Store, session: &str) -> Result<bool, GraphError> {
    let state = store.coordinator().map_err(store_error)?;
    Ok(state.session_leases(session).any(|l| {
        crate::leases::model::is_path_lease(l) && !crate::leases::repo::is_named_scope(&l.scope)
    }))
}

fn writable_store(call: &Call) -> Result<Store, GraphError> {
    call.graph()?.open_store()?.ok_or_else(|| {
        crate::kernel::store_error(mdkg_coord_sqlite::StoreError::WritesForbidden, call.root())
    })
}

/// A resume refused because someone else holds a lease the session gave
/// up while waiting: each has a lease request now.
pub(crate) fn lease_wait(session: &str, blocked: &[String]) -> GraphError {
    let shown: Vec<String> = blocked.iter().map(|s| crate::shown::shown(s)).collect();
    GraphError::conflict(
        Code::SessionLeaseWait,
        format!(
            "session {} can't resume yet: someone else holds {}; each was sent a lease request",
            crate::shown::shown(session),
            shown.join(", ")
        ),
    )
    .with_hint("move it to `waiting` with reason `lease`, and resume it once the leases are free")
}

fn positive(field: &str, given: Option<i64>) -> Result<Option<u64>, GraphError> {
    given
        .map(|n| {
            u64::try_from(n)
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| usage(format!("`{field}` is a positive whole number")))
        })
        .transpose()
}

fn non_negative(field: &str, given: Option<i64>) -> Result<Option<u64>, GraphError> {
    given
        .map(|n| {
            u64::try_from(n).map_err(|_| usage(format!("`{field}` is a non-negative whole number")))
        })
        .transpose()
}

fn pid(given: Option<i64>) -> Result<Option<u32>, GraphError> {
    given
        .map(|n| {
            u32::try_from(n)
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| usage("`pid` is a process id"))
        })
        .transpose()
}

/// A node id as the session rows hold it: refused unless it parses.
fn node(given: &str) -> Result<String, GraphError> {
    mdkg_format::id::NodeId::parse(given.trim())
        .map(|id| id.to_string())
        .map_err(|_| usage("`task` is a node id, such as task-<uuid>"))
}

fn owner(given: Option<&str>) -> Result<Owner, GraphError> {
    given.map_or(Ok(Owner::Managed), |text| {
        Owner::parse(text.trim()).ok_or_else(|| {
            usage(format!(
                "a session owner is one of: {}",
                Owner::ALL.map(Owner::as_str).join(", ")
            ))
        })
    })
}

fn state(given: &str) -> Result<State, GraphError> {
    State::parse(given.trim()).ok_or_else(|| {
        usage(format!(
            "a session state is one of: {}",
            State::ALL.map(State::as_str).join(", ")
        ))
    })
}

fn disposition_kind(given: &str) -> Result<BootDispositionKind, GraphError> {
    BootDispositionKind::parse(given).ok_or_else(|| {
        usage(format!(
            "a boot disposition is one of: {}",
            BootDispositionKind::ALL
                .map(BootDispositionKind::as_str)
                .join(", ")
        ))
    })
}

fn boot_dispositions(
    raw: &[BootDispositionRequest],
) -> Result<Vec<BootDispositionSpec>, GraphError> {
    raw.iter()
        .map(|entry| {
            let turn = positive("turn", entry.turn)?.ok_or_else(|| {
                usage("`turn` is required: the session turn observed before boot")
            })?;
            let deadline_ms = entry
                .deadline_ms
                .map(|n| {
                    u64::try_from(n)
                        .map_err(|_| usage("`deadline_ms` is milliseconds since the epoch"))
                })
                .transpose()?;
            Ok(BootDispositionSpec {
                session_id: entry.session.clone(),
                turn,
                disposition: disposition_kind(&entry.disposition)?,
                reason: entry.reason.clone(),
                deadline_ms,
            })
        })
        .collect()
}

/// `session.boot`: mints the store's next incarnation, interrupts the managed
/// sessions older incarnations left with a process, and atomically records any
/// caller-validated boot dispositions.
pub(crate) fn boot(call: &Call, req: &BootRequest) -> Report<BootData> {
    let ran = (|| {
        let pid = pid(req.pid)?;
        let dispositions = boot_dispositions(&req.dispositions)?;
        let mut store = writable_store(call)?;
        let Booted {
            incarnation,
            previous,
            settled,
            requeued,
            dispositions,
            seq,
        } = store
            .session_boot_with_dispositions(
                actor(call),
                &req.boot_id,
                pid,
                &dispositions,
                call.now_ms(),
            )
            .map_err(session_error)?;
        Ok(BootData {
            incarnation: incarnation.incarnation,
            rebooted: previous
                .as_ref()
                .is_some_and(|p| p.boot_id != incarnation.boot_id),
            boot_id: incarnation.boot_id,
            previous: previous.map(|p| p.incarnation),
            settled: settled
                .into_iter()
                .map(|s| SettledData {
                    session: s.session_id,
                    from: s.from.as_str().into(),
                    reason: s.reason,
                    turn: s.turn,
                    seq: s.seq,
                })
                .collect(),
            requeued: requeued
                .into_iter()
                .map(|r| RequeuedData {
                    item: r.item_id,
                    incarnation: r.incarnation,
                    session: r.session,
                    seq: r.seq,
                })
                .collect(),
            dispositions: dispositions.into_iter().map(Into::into).collect(),
            seq,
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `session.clear-boot-disposition`: clears a pending durable boot disposition
/// for a session under the current incarnation.
pub(crate) fn clear_boot_disposition(
    call: &Call,
    req: &ClearBootDispositionRequest,
) -> Report<ClearBootDispositionData> {
    let ran = (|| {
        let inc = positive("incarnation", req.incarnation)?.ok_or_else(|| {
            usage("`incarnation` is required: the number `session boot` returned")
        })?;
        let session = req.session.clone();
        let mut store = writable_store(call)?;
        let cleared = store
            .session_clear_boot_disposition(actor(call), inc, &session)
            .map_err(session_error)?;
        Ok(ClearBootDispositionData { session, cleared })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `session.open`: a new session in `planned`, or the one its key opened.
pub(crate) fn open(call: &Call, req: &OpenRequest) -> Report<MovedData> {
    let ran = (|| {
        let inc = positive("incarnation", req.incarnation)?;
        let spec = OpenSpec {
            key: req.key.clone(),
            kind: req.kind.clone(),
            owner: owner(req.owner.as_deref())?,
            flow: req.flow.clone(),
            task: req.task.as_deref().map(node).transpose()?,
            lane: lane::bound(call, actor(call), &req.kind, req.lane.as_deref())?,
            reports_to: req.reports_to.clone(),
            harness: req.harness.clone(),
            model: req.model.clone(),
            effort: req.effort.clone(),
            harness_session: req.harness_session.clone(),
            cwd: req.cwd.clone(),
            branch: req.branch.clone(),
            head: req.head.clone(),
        };
        let mut store = writable_store(call)?;
        let moved = store
            .session_open(actor(call), inc, &spec, call.now_ms(), || {
                uuid::Uuid::now_v7().to_string()
            })
            .map_err(session_error)?;
        Ok(MovedData::from(moved))
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `session.transition`: moves a session, as the transition table allows.
pub(crate) fn transition(call: &Call, req: &TransitionRequest) -> Report<MovedData> {
    let ran = (|| {
        let inc = positive("incarnation", req.incarnation)?;
        let mut spec = TransitionSpec {
            session_id: req.session.trim().to_string(),
            to: Some(state(&req.to)?),
            expected_from: req.expected_from.as_deref().map(state).transpose()?,
            expected_turn: non_negative("expected_turn", req.expected_turn)?,
            cause: req.cause.clone(),
            attestation: req.attestation.clone(),
            reason: req.reason.clone(),
            wait_on: req.wait_on.clone(),
            key: req.key.clone(),
            turn: positive("turn", req.turn)?,
            pid: pid(req.pid)?,
            pid_start: req.pid_start.clone(),
            boot_id: req.boot_id.clone(),
            exit: req.exit.clone(),
            harness_session: req.harness_session.clone(),
            harness_session_reason: req.harness_session_reason.clone(),
            clear_harness_session: req.clear_harness_session,
            cwd: req.cwd.clone(),
            branch: req.branch.clone(),
            head: req.head.clone(),
            park: Vec::new(),
            clear_boot_disposition: req.clear_boot_disposition,
        };
        abandon::admit(call, &spec)?;
        let mut notices = Vec::new();
        let mut reclaimed = Vec::new();
        let leases = spec.to == Some(State::Starting)
            || (spec.to == Some(State::Waiting) && spec.reason.as_deref() == Some("review"));
        // A move that releases, parks or claims again a session's leases
        // is that session's own, or a caller's in no session (the agent
        // service, a person or a coordinator): never another session's
        // (LEASESESSION).
        if (leases || spec.to == Some(State::Done))
            && let Some(caller) = call.env().session.as_deref()
            && caller != spec.session_id
        {
            return Err(GraphError::conflict(
                Code::CoordHeldBySession,
                format!(
                    "session {} can't move session {} to {}: that moves its leases, which \
                     only that session, or a caller in no session, may do",
                    crate::shown::shown(caller),
                    crate::shown::shown(&spec.session_id),
                    req.to.trim()
                ),
            )
            .with_hint("move a session from its own processes, or from the agent service"));
        }
        let mut store = writable_store(call)?;
        // A session's leases move only for a move that will be made: past
        // its writer's fence, allowed by the table, and no replay of an
        // earlier start. The move checks all of it again in its own
        // transaction.
        if leases
            && store
                .session_vet(actor(call), inc, &spec)
                .map_err(session_error)?
        {
            let row = store
                .session_show(&spec.session_id)
                .map_err(store_error)?
                .map(|(row, _)| row)
                .ok_or_else(|| session_error(SessionError::NotFound(spec.session_id.clone())))?;
            // Only a move with leases to move reads the leases' context (a
            // graph-ref graph's binding): a session holding no path lease
            // parks nothing, and one that parked nothing claims nothing
            // back, so neither waits on the graph (REFMODEREAD).
            if spec.to == Some(State::Waiting) {
                if row.state == State::Running && holds_path_leases(&store, &row.session_id)? {
                    let cwd = spec.cwd.as_deref().or(row.cwd.as_deref());
                    spec.park = crate::leases::session::parkable(call, &row.session_id, cwd)?;
                }
            } else if !store
                .session_released(&row.session_id)
                .map_err(store_error)?
                .is_empty()
            {
                if spec.expected_from.is_some() || spec.expected_turn.is_some() {
                    drop(store);
                    let done = crate::leases::session::transition_reclaiming(
                        call,
                        actor(call),
                        inc,
                        &spec,
                        call.now_ms(),
                    )?;
                    let mut data = MovedData::from(done.moved);
                    data.reclaimed = done.reclaimed;
                    let mut report = Report::ok(data);
                    report.diagnostics.extend(done.diagnostics);
                    return Ok(report);
                }
                // Legacy unconditional resume (both expectations omitted):
                // preserve partial reclaim of free scopes and consume their
                // parked rows before returning `session.lease_wait`, so a
                // retry after contention clears only reports newly reclaimed
                // scopes.
                let done = crate::leases::session::reclaim(call, &row.session_id)?;
                notices.extend(done.diagnostics);
                if !done.blocked.is_empty() {
                    return Err(lease_wait(&row.session_id, &done.blocked));
                }
                reclaimed = done.claimed;
            }
        }
        let moved = store
            .session_transition(actor(call), inc, &spec, call.now_ms())
            .map_err(session_error)?;
        let mut data = MovedData::from(moved);
        data.reclaimed = reclaimed;
        let mut report = Report::ok(data);
        report.diagnostics.extend(notices);
        Ok(report)
    })();
    ran.unwrap_or_else(crate::op::failed)
}

/// `session.touch`: notes a running turn's output, at most once a minute,
/// and renews the leases of the queue claims the session holds.
pub(crate) fn touch(call: &Call, req: &TouchRequest) -> Report<TouchData> {
    let ran = (|| {
        let inc = positive("incarnation", req.incarnation)?;
        // Required for a running session's open turn, which the kernel
        // judges: an external session that isn't running only renews its
        // claims' leases.
        let turn = positive("turn", req.turn)?;
        let mut store = writable_store(call)?;
        let touched = store
            .session_touch(inc, req.session.trim(), turn, call.now_ms())
            .map_err(session_error)?;
        Ok(TouchData {
            written: touched.written,
            renewed: touched.renewed,
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `session.list` counts the filtered rows by recorded state, independently
/// of whether the snapshot contains an open turn or a PID.
pub(crate) fn list(call: &Call, req: &ListRequest) -> Report<ListData> {
    let ran = (|| {
        let filter = Filter {
            states: req
                .state
                .iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| state(s))
                .collect::<Result<_, _>>()?,
            live: req.live,
            task: req.task.as_deref().map(node).transpose()?,
            kind: req.kind.clone(),
            has_boot_disposition: req.boot_dispositions,
        };
        let mut index = call
            .with_read_only_store(|store| store.session_index(&filter).map_err(store_error))?
            .unwrap_or_default();
        let (running, unresolved) = count_states(index.sessions.iter().map(|(row, _)| row.state));
        let sessions = index
            .sessions
            .into_iter()
            .map(|(row, open)| {
                let disposition = index.boot_dispositions.remove(&row.session_id);
                let mut data = SessionData::from(row);
                data.process = open.map(Into::into);
                data.boot_disposition = disposition.map(Into::into);
                data
            })
            .collect();
        Ok(ListData {
            incarnation: index.incarnation.map(|i| i.incarnation),
            sessions,
            running: Some(running),
            unresolved: Some(unresolved),
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `session.show`: one session with every turn.
pub(crate) fn show(call: &Call, req: &ShowRequest) -> Report<ShowData> {
    let ran = (|| {
        let id = req.session.trim();
        let missing = || session_error(SessionError::NotFound(id.to_string()));
        let shown = call
            .with_read_only_store(|store| {
                store.session_show_with_disposition(id).map_err(store_error)
            })?
            .flatten()
            .ok_or_else(missing)?;
        let (row, turns, disposition) = (shown.session, shown.turns, shown.boot_disposition);
        let mut session = SessionData::from(row.clone());
        session.boot_disposition = disposition.map(Into::into);
        if row.state.is_running() {
            session.process = turns
                .iter()
                .find(|t| t.turn == row.turn && t.ended_ms.is_none())
                .cloned()
                .map(Into::into);
        }
        Ok(ShowData {
            session,
            turns: turns.into_iter().map(Into::into).collect(),
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

#[cfg(test)]
mod tests {
    mod abandon;
    use mdkg_format::Code;
    use serde_json::json;

    use crate::{Caller, Kernel, OpenOptions, Options, Request};

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn fixture(tag: &str) -> (Scratch, Kernel, crate::Graph) {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-api-session-{tag}-{}",
            mdkg_format::Uuid7::now()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(
            dir.join(".mdkg/config.json"),
            r#"{"schema_version":3,"format_version":"0.7","graph_id":"0192f3a0-0000-7000-8000-000000000001","workspaces":{"root":{"path":".","enabled":true,"mdkg_dir":".mdkg"}}}"#,
        )
        .unwrap();
        crate::test_git::init(&dir, "main");
        let dir = std::fs::canonicalize(dir).unwrap();
        let kernel = Kernel::new(Options::default());
        let graph = kernel.open(&dir, OpenOptions::default()).unwrap();
        (Scratch(dir), kernel, graph)
    }

    fn call(graph: &crate::Graph) -> crate::Call {
        graph
            .call(Caller {
                actor: Some("svc".into()),
                ..Caller::this_process()
            })
            .unwrap()
    }

    #[test]
    fn session_counts_empty_filtered_unresolved() {
        let (scratch, _k, graph) = fixture("counts");
        let run = |op: &'static str, body| {
            let report = call(&graph).run(op, &Request { op, body });
            assert!(report.failure.is_none(), "{report:?}");
            report.data.expect("session response")
        };
        let check = |filter, running: usize, unresolved: usize, total: usize| {
            let data = run("session.list", filter);
            assert_eq!(data["running"], running, "{data}");
            assert_eq!(data["unresolved"], unresolved, "{data}");
            assert_eq!(data["sessions"].as_array().map(Vec::len), Some(total));
        };

        check(json!({}), 0, 0, 0);
        run("session.boot", json!({"boot_id": "b1"}));
        check(json!({}), 0, 0, 0);
        for (state, reason) in [
            ("interrupted", "restart"),
            ("parked", "stop"),
            ("held", "review"),
        ] {
            let id = open_running_session(&graph, &scratch.0, state, state);
            run(
                "session.transition",
                json!({"session": id, "incarnation": 1, "to": state, "reason": reason}),
            );
        }
        check(json!({"live": true}), 0, 3, 3);

        open_running_session(&graph, &scratch.0, "running", "launch");
        let done = open_running_session(&graph, &scratch.0, "done", "finish");
        run(
            "session.transition",
            json!({"session": done, "incarnation": 1, "to": "done", "reason": "report"}),
        );
        check(json!({}), 1, 3, 5);
        check(json!({"live": true}), 1, 3, 4);
        check(json!({"state": "parked,held"}), 0, 2, 2);
        check(json!({"state": "running"}), 1, 0, 1);
        check(json!({"state": "waiting"}), 0, 0, 0);
        check(json!({"state": "done"}), 0, 0, 1);

        let open = |key: &str| {
            let opened = run(
                "session.open",
                json!({"incarnation": 1, "key": key, "type": "worker"}),
            );
            opened["session"]["session"].clone()
        };
        open("planned");
        let starting = open("starting");
        run(
            "session.transition",
            json!({"session": starting, "incarnation": 1, "to": "starting", "key": "start"}),
        );
        let waiting = open_running_session(&graph, &scratch.0, "waiting", "wait");
        run(
            "session.transition",
            json!({"session": waiting, "incarnation": 1, "to": "waiting", "reason": "answer"}),
        );
        check(json!({"state": "planned"}), 0, 1, 1);
        check(json!({"state": "starting"}), 1, 0, 1);
        check(json!({"state": "waiting"}), 0, 1, 1);
        check(json!({}), 2, 5, 8);
        check(json!({"live": true}), 2, 5, 7);
    }

    #[test]
    fn api_boot_dispositions_roundtrip_crash_recovery_and_atomicity() {
        let (_s, _k, graph) = fixture("dispositions");
        let run =
            |op: &'static str, body: serde_json::Value| call(&graph).run(op, &Request { op, body });

        // Legacy boot omits empty `dispositions` for exact response compatibility (N1).
        let b1 = run("session.boot", json!({"boot_id": "b1", "pid": 100}));
        assert!(b1.failure.is_none(), "{b1:?}");
        let b1_data = b1.data.unwrap();
        assert!(b1_data.get("dispositions").is_none(), "{b1_data}");
        assert_eq!(b1_data["incarnation"], 1);

        let open = |key: &str| {
            let r = run(
                "session.open",
                json!({"incarnation": 1, "key": key, "type": "worker"}),
            );
            assert!(r.failure.is_none(), "{r:?}");
            r.data.unwrap()["session"]["session"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let s1 = open("k1");
        let s2 = open("k2");
        for (s, key, pid) in [(&s1, "l1", 111), (&s2, "l2", 222)] {
            assert!(
                run(
                    "session.transition",
                    json!({"session": s, "to": "starting", "key": key, "incarnation": 1})
                )
                .failure
                .is_none()
            );
            assert!(
                run(
                    "session.transition",
                    json!({"session": s, "to": "running", "turn": 1, "pid": pid, "pid_start": "st", "boot_id": "b1", "incarnation": 1})
                )
                .failure
                .is_none()
            );
        }

        // Malformed disposition, padded ID/token, missing/wrong turn, or unknown
        // session aborts the entire boot atomically.
        let bad_kind = run(
            "session.boot",
            json!({
                "boot_id": "b1",
                "pid": 101,
                "dispositions": [{"session": s1, "turn": 1, "disposition": "explode"}]
            }),
        );
        assert!(bad_kind.failure.is_some());
        assert_eq!(bad_kind.diagnostics[0].code, Code::UsageInvalidArguments);

        let padded_kind = run(
            "session.boot",
            json!({
                "boot_id": "b1",
                "pid": 101,
                "dispositions": [{"session": s1, "turn": 1, "disposition": " resume "}]
            }),
        );
        assert!(padded_kind.failure.is_some());
        assert_eq!(padded_kind.diagnostics[0].code, Code::UsageInvalidArguments);

        let padded_session = run(
            "session.boot",
            json!({
                "boot_id": "b1",
                "pid": 101,
                "dispositions": [{"session": format!("{s1}\n"), "turn": 1, "disposition": "resume"}]
            }),
        );
        assert!(padded_session.failure.is_some());
        assert_eq!(
            padded_session.diagnostics[0].code,
            Code::UsageInvalidArguments
        );

        let missing_turn = run(
            "session.boot",
            json!({
                "boot_id": "b1",
                "pid": 101,
                "dispositions": [{"session": s1, "disposition": "resume"}]
            }),
        );
        assert!(missing_turn.failure.is_some());
        assert_eq!(
            missing_turn.diagnostics[0].code,
            Code::UsageInvalidArguments
        );

        let wrong_turn = run(
            "session.boot",
            json!({
                "boot_id": "b1",
                "pid": 101,
                "dispositions": [{"session": s1, "turn": 2, "disposition": "resume"}]
            }),
        );
        assert!(wrong_turn.failure.is_some());
        assert_eq!(wrong_turn.diagnostics[0].code, Code::SessionTurnMismatch);

        let bad_missing = run(
            "session.boot",
            json!({
                "boot_id": "b1",
                "pid": 101,
                "dispositions": [
                    {"session": s1, "turn": 1, "disposition": "resume", "deadline_ms": 5000},
                    {"session": "missing-session", "turn": 1, "disposition": "hold"}
                ]
            }),
        );
        assert!(bad_missing.failure.is_some());
        assert_eq!(bad_missing.diagnostics[0].code, Code::SessionNotFound);

        // Verify incarnation stayed at 1 and s1 stayed `running`.
        let show1 = run("session.show", json!({"session": s1})).data.unwrap();
        assert_eq!(show1["session"]["state"], "running");
        assert!(show1["session"].get("boot_disposition").is_none());

        // Valid atomic boot with hold + resume dispositions (R1).
        let b2 = run(
            "session.boot",
            json!({
                "boot_id": "b1",
                "pid": 102,
                "dispositions": [
                    {"session": s1, "turn": 1, "disposition": "hold", "reason": "unproven_process"},
                    {"session": s2, "turn": 1, "disposition": "resume", "deadline_ms": 9000}
                ]
            }),
        );
        assert!(b2.failure.is_none(), "{b2:?}");
        let b2_data = b2.data.unwrap();
        assert_eq!(b2_data["incarnation"], 2);
        assert_eq!(b2_data["dispositions"].as_array().unwrap().len(), 2);

        // Simulated crash & reboot preserves unconsumed dispositions.
        let b3 = run("session.boot", json!({"boot_id": "b1", "pid": 103}));
        assert!(b3.failure.is_none(), "{b3:?}");
        assert!(b3.data.unwrap().get("dispositions").is_none());

        let pending = run("session.list", json!({"boot_dispositions": true}))
            .data
            .unwrap();
        assert_eq!(pending["sessions"].as_array().unwrap().len(), 2);

        // Clear s2 explicitly via `session.clear_boot_disposition` (idempotent).
        let cleared = run(
            "session.clear_boot_disposition",
            json!({"session": s2, "incarnation": 3}),
        );
        assert!(cleared.failure.is_none(), "{cleared:?}");
        assert_eq!(cleared.data.unwrap()["cleared"], true);
        let cleared2 = run(
            "session.clear_boot_disposition",
            json!({"session": s2, "incarnation": 3}),
        );
        assert_eq!(cleared2.data.unwrap()["cleared"], false);

        // Clear s1 atomically via `session.transition`.
        let held = run(
            "session.transition",
            json!({
                "session": s1,
                "to": "held",
                "reason": "unproven_process",
                "incarnation": 3,
                "clear_boot_disposition": true
            }),
        );
        assert!(held.failure.is_none(), "{held:?}");
        let after = run("session.list", json!({"boot_dispositions": true}))
            .data
            .unwrap();
        assert_eq!(after["sessions"].as_array().unwrap().len(), 0);
    }

    /// `session.turns` and `session.events` through the kernel, with
    /// `limit` and `after` given as text, as a served query gives them.
    #[test]
    fn api_session_pages_take_text_arguments_and_refuse_a_bad_limit() {
        let (_s, _k, graph) = fixture("pages");
        let run =
            |op: &'static str, body: serde_json::Value| call(&graph).run(op, &Request { op, body });
        assert!(
            run("session.boot", json!({"boot_id": "b1"}))
                .failure
                .is_none()
        );
        let opened = run(
            "session.open",
            json!({"incarnation": 1, "key": "k1", "type": "worker"}),
        );
        let id = opened.data.unwrap()["session"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        for (key, n) in [("l1", 1), ("l2", 2)] {
            for body in [
                json!({"session": id, "to": "starting", "key": key, "incarnation": 1}),
                json!({"session": id, "to": "running", "turn": n, "pid": 7, "pid_start": "st", "boot_id": "b1", "incarnation": 1}),
                json!({"session": id, "to": "waiting", "reason": "answer", "incarnation": 1}),
            ] {
                let moved = run("session.transition", body);
                assert!(moved.failure.is_none(), "{moved:?}");
            }
        }
        let first = run("session.turns", json!({"session": id, "limit": "1"}));
        let first = first.data.expect("a page");
        assert_eq!(first["turns"][0]["turn"], 1, "{first}");
        assert_eq!(first["more"], true, "{first}");
        let next = run(
            "session.turns",
            json!({"session": id, "after": first["cursor"], "limit": "5"}),
        )
        .data
        .expect("a page");
        assert_eq!(next["turns"].as_array().unwrap().len(), 1, "{next}");
        assert_eq!(next["turns"][0]["turn"], 2, "{next}");
        assert_eq!(next["more"], false, "{next}");
        let events = run("session.events", json!({"session": id}))
            .data
            .expect("a page");
        assert_eq!(events["events"].as_array().unwrap().len(), 7, "{events}");
        assert_eq!(events["events"][0]["type"], "mdkg.session.planned");
        for limit in [json!(0), json!("1001"), json!(-1)] {
            let refused = run("session.events", json!({"session": id, "limit": limit}));
            assert_eq!(
                refused.diagnostics[0].code,
                Code::UsageInvalidArguments,
                "{limit}"
            );
        }
        let refused = run(
            "session.events",
            json!({"session": id, "after": first["cursor"]}),
        );
        assert_eq!(refused.diagnostics[0].code, Code::ApiBadCursor);
    }

    #[test]
    fn api_transition_expected_from_and_turn_protocol_and_validation() {
        use super::TransitionRequest;

        // R2 / N1: unset expected fields are omitted when serialized and older
        // client payloads without them deserialize cleanly.
        let unset = TransitionRequest {
            session: "s1".into(),
            to: "done".into(),
            reason: Some("report".into()),
            ..TransitionRequest::default()
        };
        let wire = serde_json::to_value(&unset).unwrap();
        let obj = wire.as_object().unwrap();
        assert!(!obj.contains_key("expected_from"), "{wire}");
        assert!(!obj.contains_key("expected_turn"), "{wire}");

        let legacy: TransitionRequest = serde_json::from_value(json!({
            "session": "s1",
            "to": "done",
            "reason": "report",
            "incarnation": 1
        }))
        .unwrap();
        assert_eq!(legacy.expected_from, None);
        assert_eq!(legacy.expected_turn, None);

        let with_expected: TransitionRequest = serde_json::from_value(json!({
            "session": "s1",
            "to": "done",
            "expected_from": "interrupted",
            "expected_turn": "2",
            "reason": "report",
            "incarnation": 1
        }))
        .unwrap();
        assert_eq!(with_expected.expected_from.as_deref(), Some("interrupted"));
        assert_eq!(with_expected.expected_turn, Some(2));
        let wire_set = serde_json::to_value(&with_expected).unwrap();
        assert_eq!(wire_set["expected_from"], "interrupted");
        assert_eq!(wire_set["expected_turn"], 2);

        let (_s, _k, graph) = fixture("expected-from");
        let run =
            |op: &'static str, body: serde_json::Value| call(&graph).run(op, &Request { op, body });

        assert!(
            run("session.boot", json!({"boot_id": "b1", "pid": 100}))
                .failure
                .is_none()
        );
        let open = |key: &str| {
            run(
                "session.open",
                json!({"incarnation": 1, "key": key, "type": "worker"}),
            )
            .data
            .unwrap()["session"]["session"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let s1 = open("k1");
        let s2 = open("k2");

        // Usage validation on bad expected_from / negative expected_turn.
        let bad_state = run(
            "session.transition",
            json!({
                "session": s1,
                "to": "done",
                "expected_from": "not_a_state",
                "reason": "report",
                "incarnation": 1
            }),
        );
        assert_eq!(bad_state.diagnostics[0].code, Code::UsageInvalidArguments);
        let neg_turn = run(
            "session.transition",
            json!({
                "session": s1,
                "to": "done",
                "expected_turn": -1,
                "reason": "report",
                "incarnation": 1
            }),
        );
        assert_eq!(neg_turn.diagnostics[0].code, Code::UsageInvalidArguments);

        // Matching transition with expected_from = planned, expected_turn = 0.
        let started = run(
            "session.transition",
            json!({
                "session": s1,
                "to": "starting",
                "expected_from": "planned",
                "expected_turn": 0,
                "key": "l1",
                "incarnation": 1
            }),
        );
        assert!(started.failure.is_none(), "{started:?}");
        assert!(
            run(
                "session.transition",
                json!({
                    "session": s1,
                    "to": "running",
                    "expected_from": "starting",
                    "expected_turn": "1",
                    "turn": 1,
                    "pid": 101,
                    "pid_start": "st",
                    "boot_id": "b1",
                    "incarnation": 1
                })
            )
            .failure
            .is_none()
        );

        let events_before = run("session.events", json!({"session": s1})).data.unwrap()["events"]
            .as_array()
            .unwrap()
            .len();

        // State mismatch (running != interrupted) refuses with session.state_mismatch and writes nothing.
        let state_err = run(
            "session.transition",
            json!({
                "session": s1,
                "to": "done",
                "expected_from": "interrupted",
                "expected_turn": 1,
                "reason": "report",
                "incarnation": 1
            }),
        );
        assert_eq!(state_err.failure, Some(crate::ErrorKind::Conflict));
        assert_eq!(state_err.diagnostics[0].code, Code::SessionStateMismatch);

        // Turn mismatch (turn 1 != 2) refuses with session.turn_mismatch and writes nothing.
        let turn_err = run(
            "session.transition",
            json!({
                "session": s1,
                "to": "done",
                "expected_from": "running",
                "expected_turn": 2,
                "reason": "report",
                "incarnation": 1
            }),
        );
        assert_eq!(turn_err.failure, Some(crate::ErrorKind::Conflict));
        assert_eq!(turn_err.diagnostics[0].code, Code::SessionTurnMismatch);

        let events_after = run("session.events", json!({"session": s1})).data.unwrap()["events"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(events_after, events_before);
        assert_eq!(
            run("session.show", json!({"session": s1})).data.unwrap()["session"]["state"],
            "running"
        );

        // Matching both expected_from and expected_turn succeeds.
        let matched = run(
            "session.transition",
            json!({
                "session": s1,
                "to": "done",
                "expected_from": "running",
                "expected_turn": 1,
                "reason": "merge_ready",
                "incarnation": 1
            }),
        );
        assert!(matched.failure.is_none(), "{matched:?}");
        assert_eq!(matched.data.unwrap()["session"]["state"], "done");

        // Omitted-field legacy request on s2 succeeds unchanged.
        let legacy_ok = run(
            "session.transition",
            json!({
                "session": s2,
                "to": "done",
                "reason": "report",
                "incarnation": 1
            }),
        );
        assert!(legacy_ok.failure.is_none(), "{legacy_ok:?}");
        assert_eq!(legacy_ok.data.unwrap()["session"]["state"], "done");
    }

    fn git_add_commit(dir: &std::path::Path, path: &str, content: &str, msg: &str) {
        let full = dir.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["add", path])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        crate::test_git::commit(dir, &["-q", "-m", msg]);
    }

    fn call_as(graph: &crate::Graph, actor: &str) -> crate::Call {
        graph
            .call(Caller {
                actor: Some(actor.into()),
                ..Caller::this_process()
            })
            .unwrap()
    }

    fn db_counts_for(graph: &crate::Graph, mailbox: &str) -> (i64, i64, i64) {
        let store = graph.state.open_store().unwrap().unwrap();
        let journal = store.journal().unwrap().len() as i64;
        let log_head = store.log_head().unwrap().0 as i64;
        let listed = call_as(graph, "human:test").run(
            "msg.list",
            &Request {
                op: "msg.list",
                body: json!({"to": [mailbox]}),
            },
        );
        assert!(listed.failure.is_none(), "{listed:?}");
        let msgs = listed.data.unwrap()["messages"].as_array().unwrap().len() as i64;
        (journal, log_head, msgs)
    }

    fn db_counts(graph: &crate::Graph) -> (i64, i64, i64) {
        db_counts_for(graph, "bob")
    }

    /// Sets up a waiting session at turn 1 with parked path leases.
    fn waiting_session_with_parked(
        tag: &str,
        paths: &[&str],
    ) -> (Scratch, Kernel, std::sync::Arc<crate::Graph>, String) {
        let (scratch, kernel, graph) = fixture(tag);
        let graph = std::sync::Arc::new(graph);
        git_add_commit(
            &scratch.0,
            ".mdkg/config.json",
            r#"{"schema_version":3,"format_version":"0.7","graph_id":"0192f3a0-0000-7000-8000-000000000001","workspaces":{"root":{"path":".","enabled":true,"mdkg_dir":".mdkg"}}}"#,
            "init",
        );
        for path in paths {
            git_add_commit(&scratch.0, path, "v0\n", &format!("add {path}"));
        }
        let run =
            |op: &'static str, body: serde_json::Value| call(&graph).run(op, &Request { op, body });
        assert!(
            run("session.boot", json!({"boot_id": "b1", "pid": 100}))
                .failure
                .is_none()
        );
        let id = run(
            "session.open",
            json!({
                "incarnation": 1,
                "key": "k-park",
                "type": "worker",
                "cwd": scratch.0.to_string_lossy()
            }),
        )
        .data
        .unwrap()["session"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            run(
                "session.transition",
                json!({"session": id, "to": "starting", "key": "l1", "incarnation": 1})
            )
            .failure
            .is_none()
        );
        assert!(
            run(
                "session.transition",
                json!({"session": id, "to": "running", "turn": 1, "pid": 200, "pid_start": "st", "boot_id": "b1", "incarnation": 1})
            )
            .failure
            .is_none()
        );
        for path in paths {
            let claimed = call_as(&graph, "w").run(
                "lease.claim",
                &Request {
                    op: "lease.claim",
                    body: json!({"target": path, "session": id}),
                },
            );
            assert!(claimed.failure.is_none(), "{claimed:?}");
            git_add_commit(&scratch.0, path, "v1\n", &format!("edit {path}"));
        }
        let waited = run(
            "session.transition",
            json!({
                "session": id,
                "to": "waiting",
                "reason": "review",
                "cwd": scratch.0.to_string_lossy(),
                "incarnation": 1
            }),
        );
        assert!(waited.failure.is_none(), "{waited:?}");
        assert_eq!(
            waited.data.unwrap()["released"].as_array().unwrap().len(),
            paths.len()
        );
        let store = graph.state.open_store().unwrap().unwrap();
        assert_eq!(store.session_released(&id).unwrap().len(), paths.len());
        (scratch, kernel, graph, id)
    }

    #[test]
    fn conditional_resume_writes_nothing_when_moved_to_held_after_preflight() {
        let (_s, _k, graph, id) = waiting_session_with_parked("f1-held", &["src/a.rs", "src/b.rs"]);

        let g_hook = graph.clone();
        let id_hook = id.clone();
        let counts_after_held = std::sync::Arc::new(std::sync::Mutex::new((0i64, 0i64, 0i64)));
        let counts_slot = counts_after_held.clone();
        crate::leases::session::test_hooks::AFTER_PREFLIGHT.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let held = call(&g_hook).run(
                    "session.transition",
                    &Request {
                        op: "session.transition",
                        body: json!({
                            "session": id_hook,
                            "to": "held",
                            "reason": "operator",
                            "incarnation": 1
                        }),
                    },
                );
                assert!(held.failure.is_none(), "{held:?}");
                *counts_slot.lock().unwrap() = db_counts(&g_hook);
            }));
        });

        let res = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": id,
                    "to": "starting",
                    "expected_from": "waiting",
                    "expected_turn": 1,
                    "key": "l2",
                    "incarnation": 1
                }),
            },
        );
        assert_eq!(res.failure, Some(crate::ErrorKind::Conflict), "{res:?}");
        assert_eq!(res.diagnostics[0].code, Code::SessionStateMismatch);

        // Zero writes after the concurrent writer's `waiting -> held`:
        // neither parked scope claimed, no journal/log writes, both parked rows intact.
        assert_eq!(db_counts(&graph), *counts_after_held.lock().unwrap());
        let store = graph.state.open_store().unwrap().unwrap();
        assert_eq!(store.session_released(&id).unwrap().len(), 2);
        let coord = store.coordinator().unwrap();
        assert_eq!(coord.session_leases(&id).count(), 0);
        store.verify().unwrap();
    }

    #[test]
    fn conditional_resume_writes_nothing_when_reboot_fences_incarnation_after_preflight() {
        let (_s, _k, graph, id) = waiting_session_with_parked("f1-reboot", &["src/a.rs"]);

        let g_hook = graph.clone();
        let counts_after_boot = std::sync::Arc::new(std::sync::Mutex::new((0i64, 0i64, 0i64)));
        let counts_slot = counts_after_boot.clone();
        crate::leases::session::test_hooks::AFTER_PREFLIGHT.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let boot2 = call(&g_hook).run(
                    "session.boot",
                    &Request {
                        op: "session.boot",
                        body: json!({"boot_id": "b2", "pid": 101}),
                    },
                );
                assert!(boot2.failure.is_none(), "{boot2:?}");
                *counts_slot.lock().unwrap() = db_counts(&g_hook);
            }));
        });

        // Waiting session stays waiting/turn 1 across boot, but incarnation 1 is stale!
        let res = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": id,
                    "to": "starting",
                    "expected_from": "waiting",
                    "expected_turn": 1,
                    "key": "l2",
                    "incarnation": 1
                }),
            },
        );
        assert_eq!(res.failure, Some(crate::ErrorKind::Conflict), "{res:?}");
        assert_eq!(res.diagnostics[0].code, Code::SessionStaleIncarnation);

        assert_eq!(db_counts(&graph), *counts_after_boot.lock().unwrap());
        let store = graph.state.open_store().unwrap().unwrap();
        assert_eq!(store.session_released(&id).unwrap().len(), 1);
        assert_eq!(store.coordinator().unwrap().session_leases(&id).count(), 0);
        store.verify().unwrap();
    }

    #[test]
    fn conditional_resume_fences_blocked_mail_and_clean_release_on_held_interposition() {
        // Sub-case A: dirty blocker held by `bob`, `waiting -> held` interposed before mail commit.
        let (scratch, _k, graph, id) =
            waiting_session_with_parked("f1-dirty-blocker", &["src/a.rs", "src/b.rs"]);
        let bob_claim = call_as(&graph, "bob").run(
            "lease.claim",
            &Request {
                op: "lease.claim",
                body: json!({"target": "src/a.rs"}),
            },
        );
        assert!(bob_claim.failure.is_none(), "{bob_claim:?}");
        // Leave src/a.rs dirty so bob's lease is NOT clean/committed.
        std::fs::write(scratch.0.join("src/a.rs"), "dirty\n").unwrap();

        let g_hook = graph.clone();
        let id_hook = id.clone();
        let counts_after_held = std::sync::Arc::new(std::sync::Mutex::new((0i64, 0i64, 0i64)));
        let counts_slot = counts_after_held.clone();
        crate::leases::session::test_hooks::BEFORE_BLOCKED_MAIL.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let held = call(&g_hook).run(
                    "session.transition",
                    &Request {
                        op: "session.transition",
                        body: json!({
                            "session": id_hook,
                            "to": "held",
                            "reason": "operator",
                            "incarnation": 1
                        }),
                    },
                );
                assert!(held.failure.is_none(), "{held:?}");
                *counts_slot.lock().unwrap() = db_counts(&g_hook);
            }));
        });

        let res = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": id,
                    "to": "starting",
                    "expected_from": "waiting",
                    "expected_turn": 1,
                    "key": "l2",
                    "incarnation": 1
                }),
            },
        );
        assert_eq!(res.failure, Some(crate::ErrorKind::Conflict), "{res:?}");
        assert_eq!(res.diagnostics[0].code, Code::SessionStateMismatch);
        assert_eq!(db_counts(&graph), *counts_after_held.lock().unwrap());
        let store = graph.state.open_store().unwrap().unwrap();
        assert_eq!(store.session_released(&id).unwrap().len(), 2);
        assert_eq!(store.coordinator().unwrap().session_leases(&id).count(), 0);
        // Zero mail sent to bob!
        assert_eq!(db_counts(&graph).2, 0);

        // Sub-case B: clean committed blocker held by the worktree's own actor,
        // `waiting -> held` interposed right before the clean-release + reclaim atomic tx.
        let (scratch2, _k2, graph2, id2) =
            waiting_session_with_parked("f1-clean-blocker", &["src/a.rs"]);
        let holder = scratch2
            .0
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let holder_claim = call_as(&graph2, &holder).run(
            "lease.claim",
            &Request {
                op: "lease.claim",
                body: json!({"target": "src/a.rs"}),
            },
        );
        assert!(holder_claim.failure.is_none(), "{holder_claim:?}");
        git_add_commit(
            &scratch2.0,
            "src/a.rs",
            "holder-clean\n",
            "holder clean edit",
        );

        let g_hook2 = graph2.clone();
        let id_hook2 = id2.clone();
        let holder_hook = holder.clone();
        let counts_after_held2 = std::sync::Arc::new(std::sync::Mutex::new((0i64, 0i64, 0i64)));
        let counts_slot2 = counts_after_held2.clone();
        crate::leases::session::test_hooks::BEFORE_CLEAN_RELEASE.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let held = call(&g_hook2).run(
                    "session.transition",
                    &Request {
                        op: "session.transition",
                        body: json!({
                            "session": id_hook2,
                            "to": "held",
                            "reason": "operator",
                            "incarnation": 1
                        }),
                    },
                );
                assert!(held.failure.is_none(), "{held:?}");
                *counts_slot2.lock().unwrap() = db_counts_for(&g_hook2, &holder_hook);
            }));
        });

        let res2 = call(&graph2).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": id2,
                    "to": "starting",
                    "expected_from": "waiting",
                    "expected_turn": 1,
                    "key": "l2",
                    "incarnation": 1
                }),
            },
        );
        assert_eq!(res2.failure, Some(crate::ErrorKind::Conflict), "{res2:?}");
        assert_eq!(res2.diagnostics[0].code, Code::SessionStateMismatch);
        assert_eq!(
            db_counts_for(&graph2, &holder),
            *counts_after_held2.lock().unwrap()
        );
        let store2 = graph2.state.open_store().unwrap().unwrap();
        // Holder's clean committed lease is STILL active, zero notice sent, parked row intact!
        assert_eq!(store2.session_released(&id2).unwrap().len(), 1);
        assert_eq!(
            store2
                .coordinator()
                .unwrap()
                .leases()
                .filter(|l| l.status == mdkg_coord::Status::Active && l.owner == holder)
                .count(),
            1
        );
        assert_eq!(db_counts_for(&graph2, &holder).2, 0);

        // Sub-case C: without concurrent move, conditional resume atomically releases holder's
        // clean committed lease (with notice), reclaims src/a.rs, and starts turn 2.
        let res3 = call(&graph2).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": id2,
                    "to": "starting",
                    "expected_from": "held",
                    "expected_turn": 1,
                    "key": "l2",
                    "incarnation": 1
                }),
            },
        );
        assert!(res3.failure.is_none(), "{res3:?}");
        let data3 = res3.data.unwrap();
        assert_eq!(data3["session"]["state"], "starting");
        assert_eq!(data3["reclaimed"], json!(["src/a.rs"]));
        let store2 = graph2.state.open_store().unwrap().unwrap();
        assert!(store2.session_released(&id2).unwrap().is_empty());
        assert_eq!(
            store2.coordinator().unwrap().session_leases(&id2).count(),
            1
        );
        assert_eq!(
            db_counts_for(&graph2, &holder).2,
            1,
            "holder received clean-release notice"
        );
        store2.verify().unwrap();
    }

    #[test]
    fn concurrent_conditional_resumes_serialize_atomically_without_orphan_leases() {
        let (_s, _k, graph, id) =
            waiting_session_with_parked("f1-concurrent", &["src/a.rs", "src/b.rs"]);

        let g_b = graph.clone();
        let id_b = id.clone();
        let b_res = std::sync::Arc::new(std::sync::Mutex::new(None));
        let b_slot = b_res.clone();
        // Interpose a second conditional resume B right after A's preflight!
        // B runs to completion and wins; A must then fail with StateMismatch and zero writes,
        // leaving B's active leases untouched.
        crate::leases::session::test_hooks::AFTER_PREFLIGHT.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let res = call(&g_b).run(
                    "session.transition",
                    &Request {
                        op: "session.transition",
                        body: json!({
                            "session": id_b,
                            "to": "starting",
                            "expected_from": "waiting",
                            "expected_turn": 1,
                            "key": "l-b",
                            "incarnation": 1
                        }),
                    },
                );
                *b_slot.lock().unwrap() = Some((res, db_counts(&g_b)));
            }));
        });

        let a_res = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": id,
                    "to": "starting",
                    "expected_from": "waiting",
                    "expected_turn": 1,
                    "key": "l-a",
                    "incarnation": 1
                }),
            },
        );
        let (b_report, counts_after_b) = b_res.lock().unwrap().take().unwrap();
        assert!(b_report.failure.is_none(), "{b_report:?}");
        assert_eq!(
            b_report.data.unwrap()["reclaimed"],
            json!(["src/a.rs", "src/b.rs"])
        );
        assert_eq!(a_res.failure, Some(crate::ErrorKind::Conflict), "{a_res:?}");
        assert_eq!(a_res.diagnostics[0].code, Code::SessionStateMismatch);
        assert_eq!(db_counts(&graph), counts_after_b);
        let store = graph.state.open_store().unwrap().unwrap();
        assert!(store.session_released(&id).unwrap().is_empty());
        assert_eq!(store.coordinator().unwrap().session_leases(&id).count(), 2);
        store.verify().unwrap();
    }

    #[test]
    fn api_legacy_turn_mismatch_and_reused_key_diagnostics() {
        let (_s, _k, graph) = fixture("f2-f6-diag");
        let run =
            |op: &'static str, body: serde_json::Value| call(&graph).run(op, &Request { op, body });
        assert!(
            run("session.boot", json!({"boot_id": "b1", "pid": 100}))
                .failure
                .is_none()
        );
        let id = run(
            "session.open",
            json!({"incarnation": 1, "key": "k-f6", "type": "worker"}),
        )
        .data
        .unwrap()["session"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            run(
                "session.transition",
                json!({"session": id, "to": "starting", "expected_from": "planned", "expected_turn": 0, "key": "l1", "incarnation": 1})
            )
            .failure
            .is_none()
        );

        // F6: Legacy starting -> running with wrong `turn` and unset `expected_turn` preserves
        // exact "open turn" diagnostic wording.
        let legacy_wrong = run(
            "session.transition",
            json!({
                "session": id,
                "to": "running",
                "turn": 9,
                "pid": 101,
                "pid_start": "st",
                "boot_id": "b1",
                "incarnation": 1
            }),
        );
        assert_eq!(legacy_wrong.diagnostics[0].code, Code::SessionTurnMismatch);
        assert_eq!(
            legacy_wrong.diagnostics[0].message,
            "turn 9 isn't the session's open turn (1)"
        );

        // F6: Explicit `expected_turn` mismatch uses "current turn" wording.
        let expected_wrong = run(
            "session.transition",
            json!({
                "session": id,
                "to": "running",
                "expected_turn": 9,
                "turn": 1,
                "pid": 101,
                "pid_start": "st",
                "boot_id": "b1",
                "incarnation": 1
            }),
        );
        assert_eq!(
            expected_wrong.diagnostics[0].code,
            Code::SessionTurnMismatch
        );
        assert_eq!(
            expected_wrong.diagnostics[0].message,
            "turn 9 isn't the session's current turn (1)"
        );

        // F2: Reusing `l1` with wrong expected_from=held refuses with session.state_mismatch.
        let wrong_replay = run(
            "session.transition",
            json!({
                "session": id,
                "to": "starting",
                "expected_from": "held",
                "expected_turn": 0,
                "key": "l1",
                "incarnation": 1
            }),
        );
        assert_eq!(wrong_replay.diagnostics[0].code, Code::SessionStateMismatch);

        // Move to running -> interrupted (turn 1), then reuse `l1` with current expectations
        // (interrupted, turn 1) -> session.key_reused.
        assert!(
            run(
                "session.transition",
                json!({"session": id, "to": "running", "turn": 1, "pid": 101, "pid_start": "st", "boot_id": "b1", "incarnation": 1})
            )
            .failure
            .is_none()
        );
        assert!(
            run(
                "session.transition",
                json!({"session": id, "to": "interrupted", "reason": "stop", "incarnation": 1})
            )
            .failure
            .is_none()
        );
        let key_reused = run(
            "session.transition",
            json!({
                "session": id,
                "to": "starting",
                "expected_from": "interrupted",
                "expected_turn": 1,
                "key": "l1",
                "incarnation": 1
            }),
        );
        assert_eq!(key_reused.diagnostics[0].code, Code::SessionKeyReused);
    }

    fn open_running_session(
        graph: &crate::Graph,
        cwd: &std::path::Path,
        key: &str,
        launch_key: &str,
    ) -> String {
        let run =
            |op: &'static str, body: serde_json::Value| call(graph).run(op, &Request { op, body });
        let id = run(
            "session.open",
            json!({
                "incarnation": 1,
                "key": key,
                "type": "worker",
                "cwd": cwd.to_string_lossy()
            }),
        )
        .data
        .unwrap()["session"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            run(
                "session.transition",
                json!({"session": id, "to": "starting", "key": launch_key, "incarnation": 1})
            )
            .failure
            .is_none()
        );
        assert!(
            run(
                "session.transition",
                json!({
                    "session": id,
                    "to": "running",
                    "turn": 1,
                    "pid": 201,
                    "pid_start": "st2",
                    "boot_id": "b1",
                    "incarnation": 1
                })
            )
            .failure
            .is_none()
        );
        id
    }

    #[test]
    fn legacy_unconditional_resume_preserves_partial_reclaim_and_retry_reports_only_remaining() {
        let (scratch, _k, graph, s1) =
            waiting_session_with_parked("f7-legacy", &["src/a.rs", "src/b.rs"]);

        // Have another session hold B (`src/b.rs`) while A (`src/a.rs`) is free.
        // Leave `src/b.rs` dirty so the lease request does not auto-release it.
        let s2 = open_running_session(&graph, &scratch.0, "k-other-legacy", "l-other-1");
        let bob_claim = call_as(&graph, "bob").run(
            "lease.claim",
            &Request {
                op: "lease.claim",
                body: json!({"target": "src/b.rs", "session": s2}),
            },
        );
        assert!(bob_claim.failure.is_none(), "{bob_claim:?}");
        std::fs::write(scratch.0.join("src/b.rs"), "dirty by bob\n").unwrap();

        // Legacy unconditional resume (both expected_from and expected_turn omitted):
        // commits A's claim/hold and consumes A's parked row before returning
        // session.lease_wait for B.
        let blocked = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": s1,
                    "to": "starting",
                    "key": "l-legacy-1",
                    "incarnation": 1
                }),
            },
        );
        assert_eq!(
            blocked.failure,
            Some(crate::ErrorKind::Conflict),
            "{blocked:?}"
        );
        assert_eq!(blocked.diagnostics[0].code, Code::SessionLeaseWait);
        assert!(blocked.diagnostics[0].message.contains("src/b.rs"));
        assert!(!blocked.diagnostics[0].message.contains("src/a.rs"));

        let store = graph.state.open_store().unwrap().unwrap();
        assert_eq!(
            store.session_show(&s1).unwrap().unwrap().0.state,
            super::State::Waiting
        );
        let parked_after: Vec<String> = store
            .session_released(&s1)
            .unwrap()
            .into_iter()
            .map(|p| p.scope)
            .collect();
        assert_eq!(parked_after, vec!["src/b.rs".to_string()]);
        let held_after: Vec<String> = store
            .coordinator()
            .unwrap()
            .session_leases(&s1)
            .map(|l| l.scope.to_string())
            .collect();
        assert_eq!(held_after, vec!["src/a.rs".to_string()]);

        // Another claimant cannot take A in the interim because s1 holds it.
        let steal_a = call_as(&graph, "carol").run(
            "lease.claim",
            &Request {
                op: "lease.claim",
                body: json!({"target": "src/a.rs"}),
            },
        );
        assert_eq!(
            steal_a.failure,
            Some(crate::ErrorKind::Conflict),
            "{steal_a:?}"
        );
        assert_eq!(steal_a.diagnostics[0].code, Code::CoordLeaseHeld);

        // Clear B by finishing s2, then retry legacy unconditional resume.
        let end_s2 = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": s2,
                    "to": "done",
                    "reason": "merge_ready",
                    "incarnation": 1
                }),
            },
        );
        assert!(end_s2.failure.is_none(), "{end_s2:?}");

        let resumed = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": s1,
                    "to": "starting",
                    "key": "l-legacy-2",
                    "incarnation": 1
                }),
            },
        );
        assert!(resumed.failure.is_none(), "{resumed:?}");
        let data = resumed.data.unwrap();
        assert_eq!(data["session"]["state"], "starting");
        assert_eq!(data["reclaimed"], json!(["src/b.rs"]));

        let store = graph.state.open_store().unwrap().unwrap();
        assert!(store.session_released(&s1).unwrap().is_empty());
        let mut held_final: Vec<String> = store
            .coordinator()
            .unwrap()
            .session_leases(&s1)
            .map(|l| l.scope.to_string())
            .collect();
        held_final.sort();
        assert_eq!(
            held_final,
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
        store.verify().unwrap();
    }

    #[test]
    fn conditional_resume_rolls_back_all_reclaims_on_contention() {
        let (scratch, _k, graph, s1) =
            waiting_session_with_parked("f7-cond", &["src/a.rs", "src/b.rs"]);

        let s2 = open_running_session(&graph, &scratch.0, "k-other-cond", "l-other-1");
        let bob_claim = call_as(&graph, "bob").run(
            "lease.claim",
            &Request {
                op: "lease.claim",
                body: json!({"target": "src/b.rs", "session": s2}),
            },
        );
        assert!(bob_claim.failure.is_none(), "{bob_claim:?}");
        std::fs::write(scratch.0.join("src/b.rs"), "dirty by bob\n").unwrap();

        // Whether only expected_from, only expected_turn, or both are supplied,
        // contention on B rolls back A's claim/hold and keeps both parked rows.
        for (key, body) in [
            (
                "expected_from only",
                json!({
                    "session": s1,
                    "to": "starting",
                    "expected_from": "waiting",
                    "key": "l-cond-from",
                    "incarnation": 1
                }),
            ),
            (
                "expected_turn only",
                json!({
                    "session": s1,
                    "to": "starting",
                    "expected_turn": 1,
                    "key": "l-cond-turn",
                    "incarnation": 1
                }),
            ),
            (
                "both expectations",
                json!({
                    "session": s1,
                    "to": "starting",
                    "expected_from": "waiting",
                    "expected_turn": 1,
                    "key": "l-cond-both",
                    "incarnation": 1
                }),
            ),
        ] {
            let blocked = call(&graph).run(
                "session.transition",
                &Request {
                    op: "session.transition",
                    body,
                },
            );
            assert_eq!(
                blocked.failure,
                Some(crate::ErrorKind::Conflict),
                "{key}: {blocked:?}"
            );
            assert_eq!(blocked.diagnostics[0].code, Code::SessionLeaseWait, "{key}");
            let store = graph.state.open_store().unwrap().unwrap();
            assert_eq!(
                store.session_show(&s1).unwrap().unwrap().0.state,
                super::State::Waiting,
                "{key}"
            );
            assert_eq!(
                store.coordinator().unwrap().session_leases(&s1).count(),
                0,
                "{key}: scope A claim/hold must roll back atomically"
            );
            let parked: Vec<String> = store
                .session_released(&s1)
                .unwrap()
                .into_iter()
                .map(|p| p.scope)
                .collect();
            assert_eq!(
                parked,
                vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
                "{key}: both parked rows must remain intact"
            );
        }

        // After B clears, conditional retry atomically reclaims and reports both A and B.
        let end_s2 = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": s2,
                    "to": "done",
                    "reason": "merge_ready",
                    "incarnation": 1
                }),
            },
        );
        assert!(end_s2.failure.is_none(), "{end_s2:?}");

        let resumed = call(&graph).run(
            "session.transition",
            &Request {
                op: "session.transition",
                body: json!({
                    "session": s1,
                    "to": "starting",
                    "expected_from": "waiting",
                    "expected_turn": 1,
                    "key": "l-cond-ok",
                    "incarnation": 1
                }),
            },
        );
        assert!(resumed.failure.is_none(), "{resumed:?}");
        let data = resumed.data.unwrap();
        assert_eq!(data["session"]["state"], "starting");
        assert_eq!(data["reclaimed"], json!(["src/a.rs", "src/b.rs"]));

        let store = graph.state.open_store().unwrap().unwrap();
        assert!(store.session_released(&s1).unwrap().is_empty());
        assert_eq!(store.coordinator().unwrap().session_leases(&s1).count(), 2);
        store.verify().unwrap();
    }
}
