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
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransitionRequest {
    /// The session's id.
    pub session: String,
    /// The state to move to.
    pub to: String,
    /// The incarnation `session boot` minted: required for a managed
    /// session, ignored for an external one.
    #[serde(default, deserialize_with = "integer")]
    pub incarnation: Option<i64>,
    pub reason: Option<String>,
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
        SessionError::KeyReused { .. } => GraphError::conflict(Code::SessionKeyReused, text),
        SessionError::TaskBusy { .. } => GraphError::conflict(Code::SessionTaskBusy, text),
        SessionError::TurnMismatch { .. } => GraphError::conflict(Code::SessionTurnMismatch, text),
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
fn lease_wait(session: &str, blocked: &[String]) -> GraphError {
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
        let mut store = writable_store(call)?;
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
        // A session's leases move only for a move that will be made: past
        // its writer's fence, allowed by the table, and no replay of an
        // earlier start. The move checks all of it again in its own
        // transaction.
        if leases && store.session_vet(inc, &spec).map_err(session_error)? {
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

/// `session.list`: the sessions the filter selects, each `starting` or
/// `running` one with its process.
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
        let Some(store) = call.open_read_only_store()? else {
            return Ok(ListData {
                incarnation: None,
                sessions: Vec::new(),
            });
        };
        let mut index = store.session_index(&filter).map_err(store_error)?;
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
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `session.show`: one session with every turn.
pub(crate) fn show(call: &Call, req: &ShowRequest) -> Report<ShowData> {
    let ran = (|| {
        let id = req.session.trim();
        let missing = || session_error(SessionError::NotFound(id.to_string()));
        let store = call.open_read_only_store()?.ok_or_else(missing)?;
        let shown = store
            .session_show_with_disposition(id)
            .map_err(store_error)?
            .ok_or_else(missing)?;
        let (row, turns, disposition) = (shown.session, shown.turns, shown.boot_disposition);
        let mut session = SessionData::from(row.clone());
        session.boot_disposition = disposition.map(Into::into);
        if row.state.has_process() {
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

        // Malformed disposition, padded ID/token (F7), missing/wrong turn (F1),
        // or unknown session aborts the entire boot atomically (N1).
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
}
