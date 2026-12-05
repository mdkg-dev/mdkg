//! `queue.*`: the graph's work queue ([`mdkg_coord_sqlite::queue`]), one
//! function per operation.
//!
//! - Writes (`enqueue`, `claim`, `complete`, `cancel`) are the agent
//!   service's, or a session's. A write for no session, or for a managed
//!   one, names the session incarnation `session boot` minted, and the
//!   kernel refuses any other (`session.stale_incarnation`); a write for an
//!   external session (`session`) is fenced by that session instead. The
//!   kernel checks each move against the item's state
//!   (`queue.bad_transition`), and records it, which the event stream
//!   carries as `mdkg.queue.<state>`.
//! - A claim for an external session holds a lease (`lease_ms`, the
//!   graph's lease time when absent) that `session touch` renews; it is
//!   re-opened when the lease expires or the session ends, never by a
//!   boot. A managed claim is re-opened by the next boot.
//! - Only a claim's holder completes it (`queue.not_holder`): its session,
//!   or, for a claim made for no session, its `by` (the actor when
//!   absent). The holder, a person, or the service that booted the newest
//!   incarnation cancels it.
//! - Reads (`list`, `show`, `summary`) answer from the rows; a graph with
//!   no store, or none with a queue yet, has an empty queue. `summary` is
//!   each agent's claimable and in-flight work, read from its own index
//!   without reading the items.

use mdkg_coord_sqlite::queue::{
    AgentWork, ClaimSpec, DueFilter, DueState, EnqueueSpec, Filter, ItemRow, ItemState,
    LOWEST_PRIORITY, MAX_CLAIM, MAX_LIST, Moved, QueueError, Writer,
};
use mdkg_coord_sqlite::{Store, StoreError};
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_graph::resolve::{Resolution, resolve_qid};
use mdkg_ops::{GraphRef as _, Report};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Call;
use crate::leases::claim::{has_template_body, template_body_error};
use crate::records::{comma_list, flag, integer};

/// The priority an enqueue gets when it names none.
pub const DEFAULT_PRIORITY: u8 = 2;

/// The items a list returns when it names no limit.
pub const DEFAULT_LIST: u64 = 100;

/// `queue enqueue`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnqueueRequest {
    /// The incarnation `session boot` minted.
    #[serde(default, deserialize_with = "integer")]
    pub incarnation: Option<i64>,
    /// The caller's idempotency key: the same key names the same item.
    pub key: String,
    /// What happened, a token the caller's rules name.
    pub kind: String,
    /// The class the caller orders and coalesces by, a token.
    pub class: String,
    /// 0 (highest) to 9; 2 when absent.
    #[serde(default, deserialize_with = "integer")]
    pub priority: Option<i64>,
    /// What the item is about: a node id, a session id, a message id.
    pub subject: String,
    /// What acts on it, a token the caller names.
    pub handler: String,
    /// The agent whose pending work it is.
    pub agent: Option<String>,
    /// When it is due, in milliseconds since the epoch.
    #[serde(default, deserialize_with = "integer")]
    pub deadline_ms: Option<i64>,
}

/// `queue claim`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClaimRequest {
    /// The incarnation `session boot` minted: required unless `session`
    /// names an external session.
    #[serde(default, deserialize_with = "integer")]
    pub incarnation: Option<i64>,
    /// Who claims, recorded with the claim: its holder when the claim is
    /// made for no session.
    pub by: String,
    /// The session the claim is made for, and so its holder. An external
    /// session's claim holds a lease instead of the incarnation.
    pub session: Option<String>,
    /// An external session's lease, in milliseconds (1000 to 86400000);
    /// the graph's lease time when absent. `session touch` renews it.
    #[serde(default, deserialize_with = "integer")]
    pub lease_ms: Option<i64>,
    /// One item by id; otherwise the highest open items the filters
    /// select.
    pub item: Option<String>,
    pub agent: Option<String>,
    pub class: Option<String>,
    pub handler: Option<String>,
    pub kind: Option<String>,
    /// How many at most, 1 to 100; 1 when absent.
    #[serde(default, deserialize_with = "integer")]
    pub limit: Option<i64>,
}

/// `queue complete`'s and `queue cancel`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EndRequest {
    /// The item's id.
    pub item: String,
    /// The incarnation `session boot` minted: required unless `session`
    /// names an external session.
    #[serde(default, deserialize_with = "integer")]
    pub incarnation: Option<i64>,
    /// Who ends it: a claim made for no session is its `by`'s to
    /// complete. The call's actor when absent.
    pub by: Option<String>,
    /// The session ending it: a claim made for a session is that
    /// session's to complete.
    pub session: Option<String>,
    /// A short lowercase token saying why.
    pub reason: Option<String>,
}

/// `queue list`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// Only items in these states.
    #[serde(default, deserialize_with = "comma_list")]
    pub state: Vec<String>,
    /// Only open or claimed items.
    #[serde(default, deserialize_with = "flag")]
    pub pending: bool,
    pub agent: Option<String>,
    pub class: Option<String>,
    pub handler: Option<String>,
    pub kind: Option<String>,
    pub subject: Option<String>,
    /// How many at most, 1 to 1000; 100 when absent.
    #[serde(default, deserialize_with = "integer")]
    pub limit: Option<i64>,
}

/// `queue show`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {
    pub item: String,
}

/// `queue summary`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SummaryRequest {
    /// Only this agent's row.
    pub agent: Option<String>,
}

/// `queue due`'s request: earliest-due pending item query.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DueRequest {
    /// Only items handled by these handlers (comma-separated or repeated).
    #[serde(default, deserialize_with = "comma_list")]
    pub handler: Vec<String>,
    /// Deadline filter relative to now: `any` (default), `ready` (`<= now`),
    /// or `future` (`> now`).
    pub due: Option<String>,
    /// Only items with `deadline_ms > after_ms`.
    #[serde(default, deserialize_with = "integer")]
    pub after_ms: Option<i64>,
    /// Only items with `deadline_ms <= until_ms`.
    #[serde(default, deserialize_with = "integer")]
    pub until_ms: Option<i64>,
}

/// An item as its row holds it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ItemData {
    /// Its id, a UUIDv7.
    pub item: String,
    pub key: String,
    pub kind: String,
    pub class: String,
    pub priority: u8,
    pub subject: String,
    pub handler: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// `open`, `claimed`, `done` or `cancelled`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The claim's holder, while claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
    /// The incarnation a managed claim was made under, while claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_incarnation: Option<u64>,
    /// The session the claim was made for: its holder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_session: Option<String>,
    /// An external session's claim: its lease length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_ms: Option<u64>,
    /// An external session's claim: when its lease ends unless `session
    /// touch` renews it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_until_ms: Option<u64>,
    pub enqueued_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
    pub updated_ms: u64,
}

impl From<ItemRow> for ItemData {
    fn from(r: ItemRow) -> Self {
        Self {
            item: r.item_id,
            key: r.key,
            kind: r.kind,
            class: r.class,
            priority: r.priority,
            subject: r.subject,
            handler: r.handler,
            agent: r.agent,
            deadline_ms: r.deadline_ms,
            state: r.state.as_str().into(),
            reason: r.reason,
            claimed_by: r.claimed_by,
            claim_incarnation: r.claim_incarnation,
            claim_session: r.claim_session,
            lease_ms: r.lease_ms,
            lease_until_ms: r.lease_until_ms,
            enqueued_ms: r.enqueued_ms,
            claimed_ms: r.claimed_ms,
            ended_ms: r.ended_ms,
            updated_ms: r.updated_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MovedData {
    pub item: ItemData,
    /// The state before; absent for an enqueue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The key, or the move, was made before: nothing was written.
    pub replayed: bool,
    /// The record's seq; absent when nothing was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

impl From<Moved> for MovedData {
    fn from(m: Moved) -> Self {
        Self {
            item: m.item.into(),
            from: m.from.map(|s| s.as_str().into()),
            replayed: m.replayed,
            seq: m.seq,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ClaimData {
    /// The items claimed, highest first; empty when none was open.
    pub items: Vec<ItemData>,
    /// The named item was already this holder's (under this incarnation,
    /// for a managed claim): nothing was written.
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListData {
    /// Highest first, then in the order they were enqueued.
    pub items: Vec<ItemData>,
    /// More items matched than the limit.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ShowData {
    pub item: ItemData,
}

/// One agent's pending work.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentData {
    /// Absent for the items enqueued with no agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Its open items.
    pub claimable: u64,
    /// Its claimed items.
    pub in_flight: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_claimable_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_in_flight_ms: Option<u64>,
    /// The earliest deadline among its open and claimed items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_deadline_ms: Option<u64>,
    /// The seq of the last record that changed its work.
    pub revision: u64,
    pub updated_ms: u64,
}

impl From<AgentWork> for AgentData {
    fn from(a: AgentWork) -> Self {
        Self {
            agent: a.agent,
            claimable: a.claimable,
            in_flight: a.in_flight,
            oldest_claimable_ms: a.oldest_claimable_ms,
            oldest_in_flight_ms: a.oldest_in_flight_ms,
            next_deadline_ms: a.next_deadline_ms,
            revision: a.revision,
            updated_ms: a.updated_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SummaryData {
    /// Every agent the queue has held work for, in name order (no agent
    /// first). An agent with none left stays, at zero: a known empty set.
    /// An agent the queue never held work for has no row.
    pub agents: Vec<AgentData>,
    /// The highest revision among them: it moves whenever any agent's
    /// pending work changes. 0 for an empty queue.
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DueData {
    /// Earliest matching pending due timestamp in milliseconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// Whether the earliest item is already due (`deadline_ms <= now_ms`).
    pub due_now: bool,
    /// Matching item metadata; absent when no matching due item exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemData>,
}

fn actor(call: &Call) -> &str {
    call.actor().unwrap_or(mdkg_coord_sqlite::log::SYSTEM_ACTOR)
}

fn usage(why: impl Into<String>) -> GraphError {
    GraphError::usage(Code::UsageInvalidArguments, why)
}

fn queue_error(e: QueueError) -> GraphError {
    let text = e.to_string();
    match e {
        QueueError::Fence(e) => crate::session::session_error(e),
        QueueError::NotHolder { .. } => GraphError::conflict(Code::QueueNotHolder, text).with_hint(
            "only the claim's holder completes it: its session, or the `by` that claimed it; \
                 a person or the service that booted the newest incarnation may cancel it",
        ),
        QueueError::SessionEnded { .. } => GraphError::conflict(Code::SessionEnded, text),
        QueueError::NotFound(_) => GraphError::not_found(Code::QueueNotFound, text),
        QueueError::BadTransition { .. } => GraphError::conflict(Code::QueueBadTransition, text),
        QueueError::Field { .. } => usage(text),
        QueueError::ClaimRefused(diagnostic) => {
            let kind = if diagnostic.code == Code::ClaimTemplateBody {
                mdkg_graph::ErrorKind::Conflict
            } else {
                mdkg_graph::ErrorKind::Failure
            };
            GraphError { kind, diagnostic }
        }
        QueueError::KeyReused { .. } => GraphError::conflict(Code::QueueKeyReused, text),
        QueueError::Store(e) => crate::store::store_error(e),
    }
}

fn store_error(e: StoreError) -> GraphError {
    crate::store::store_error(e)
}

fn writable_store(call: &Call) -> Result<Store, GraphError> {
    call.graph()?.open_store()?.ok_or_else(|| {
        crate::kernel::store_error(mdkg_coord_sqlite::StoreError::WritesForbidden, call.root())
    })
}

fn incarnation(given: Option<i64>) -> Result<u64, GraphError> {
    let n = given
        .ok_or_else(|| usage("`incarnation` is required: the number `session boot` returned"))?;
    u64::try_from(n)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| usage("`incarnation` is a positive whole number"))
}

/// Who writes: a session, when `session` names one (its incarnation
/// required only when it is managed, which the kernel judges), else the
/// agent service under the incarnation it names.
fn writer<'a>(given: Option<i64>, session: Option<&'a str>) -> Result<Writer<'a>, GraphError> {
    let session = session.map(str::trim).filter(|s| !s.is_empty());
    let incarnation = match session {
        None => Some(incarnation(given)?),
        Some(_) => given.map(|n| incarnation(Some(n))).transpose()?,
    };
    Ok(Writer {
        incarnation,
        session,
    })
}

fn bounded(field: &str, given: Option<i64>, default: u64, max: u64) -> Result<u64, GraphError> {
    given.map_or(Ok(default), |n| {
        u64::try_from(n)
            .ok()
            .filter(|n| (1..=max).contains(n))
            .ok_or_else(|| usage(format!("`{field}` is 1 to {max}")))
    })
}

fn state(given: &str) -> Result<ItemState, GraphError> {
    ItemState::parse(given.trim()).ok_or_else(|| {
        usage(format!(
            "a queue item state is one of: {}",
            ItemState::ALL.map(ItemState::as_str).join(", ")
        ))
    })
}

/// `queue.enqueue`: a new open item, or the one its key made.
pub(crate) fn enqueue(call: &Call, req: &EnqueueRequest) -> Report<MovedData> {
    let ran = (|| {
        let inc = incarnation(req.incarnation)?;
        let priority = match req.priority {
            None => DEFAULT_PRIORITY,
            Some(n) => u8::try_from(n)
                .ok()
                .filter(|n| *n <= LOWEST_PRIORITY)
                .ok_or_else(|| usage("`priority` is 0 (highest) to 9"))?,
        };
        let deadline_ms = req
            .deadline_ms
            .map(|n| {
                u64::try_from(n).map_err(|_| usage("`deadline_ms` is milliseconds since the epoch"))
            })
            .transpose()?;
        let spec = EnqueueSpec {
            key: req.key.clone(),
            kind: req.kind.clone(),
            class: req.class.clone(),
            priority,
            subject: req.subject.trim().to_string(),
            handler: req.handler.clone(),
            agent: req.agent.clone(),
            deadline_ms,
        };
        let mut store = writable_store(call)?;
        let moved = store
            .queue_enqueue(actor(call), inc, &spec, call.now_ms(), || {
                uuid::Uuid::now_v7().to_string()
            })
            .map_err(queue_error)?;
        Ok(MovedData::from(moved))
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `queue.claim`: claims open items, highest first, for `by` (and
/// `session`, when it names one).
pub(crate) fn claim(call: &Call, req: &ClaimRequest) -> Report<ClaimData> {
    let ran = (|| {
        let writer = writer(req.incarnation, req.session.as_deref())?;
        let lease_ms = req
            .lease_ms
            .map(|n| {
                u64::try_from(n)
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| usage("`lease_ms` is a positive whole number"))
            })
            .transpose()?;
        let spec = ClaimSpec {
            by: req.by.clone(),
            lease_ms,
            item_id: req.item.as_deref().map(|s| s.trim().to_string()),
            agent: req.agent.clone(),
            class: req.class.clone(),
            handler: req.handler.clone(),
            kind: req.kind.clone(),
            limit: bounded("limit", req.limit, 1, MAX_CLAIM)?,
        };
        let mut store = writable_store(call)?;
        let claimed = store
            .queue_claim_checked(actor(call), writer, &spec, call.now_ms(), |items| {
                let subjects = items
                    .iter()
                    .map(|item| item.subject.as_str())
                    .filter(|subject| mdkg_format::ids::is_portable_id_ref(subject));
                let mut subjects = subjects.peekable();
                if subjects.peek().is_none() {
                    return Ok(());
                }
                let index = call
                    .graph_config()
                    .and_then(|config| call.graph_index(&config))
                    .map_err(|e| e.diagnostic)?;
                for subject in subjects {
                    if let Resolution::Ok(qid) = resolve_qid(&index, subject, None)
                        && index
                            .get(&qid)
                            .is_some_and(|node| has_template_body(&node.body))
                    {
                        return Err(template_body_error().diagnostic);
                    }
                }
                Ok(())
            })
            .map_err(queue_error)?;
        Ok(ClaimData {
            items: claimed.items.into_iter().map(Into::into).collect(),
            replayed: claimed.replayed,
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `queue.complete`: a claimed item is done, by its holder.
pub(crate) fn complete(call: &Call, req: &EndRequest) -> Report<MovedData> {
    let ran = (|| {
        let writer = writer(req.incarnation, req.session.as_deref())?;
        let mut store = writable_store(call)?;
        let moved = store
            .queue_complete(
                actor(call),
                writer,
                req.item.trim(),
                req.by.as_deref(),
                req.reason.as_deref(),
                call.now_ms(),
            )
            .map_err(queue_error)?;
        Ok(MovedData::from(moved))
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `queue.cancel`: an open or claimed item is cancelled; a claimed one by
/// its holder, a person or the queue's coordinator.
pub(crate) fn cancel(call: &Call, req: &EndRequest) -> Report<MovedData> {
    let ran = (|| {
        let writer = writer(req.incarnation, req.session.as_deref())?;
        let mut store = writable_store(call)?;
        let moved = store
            .queue_cancel(
                actor(call),
                writer,
                req.item.trim(),
                req.by.as_deref(),
                req.reason.as_deref(),
                call.now_ms(),
            )
            .map_err(queue_error)?;
        Ok(MovedData::from(moved))
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `queue.list`: the items the filters select.
pub(crate) fn list(call: &Call, req: &ListRequest) -> Report<ListData> {
    list_with_store(call, req, || {
        call.graph()?
            .open_store_or_read_only()
            .map(|(store, _)| store)
    })
}

/// The same pending-work projection for a caller supplying its read handle.
pub(crate) fn list_with_store(
    call: &Call,
    req: &ListRequest,
    open: impl FnOnce() -> Result<Option<Store>, GraphError>,
) -> Report<ListData> {
    let ran = (|| {
        let filter = Filter {
            states: req
                .state
                .iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| state(s))
                .collect::<Result<_, _>>()?,
            pending: req.pending,
            agent: req.agent.clone(),
            class: req.class.clone(),
            handler: req.handler.clone(),
            kind: req.kind.clone(),
            subject: req.subject.as_deref().map(|s| s.trim().to_string()),
            limit: bounded("limit", req.limit, DEFAULT_LIST, MAX_LIST)?,
        };
        let Some(store) = open()? else {
            return Ok(ListData {
                items: Vec::new(),
                truncated: false,
            });
        };
        let listing = store
            .queue_list(&filter, call.now_ms())
            .map_err(queue_error)?;
        Ok(ListData {
            items: listing.items.into_iter().map(Into::into).collect(),
            truncated: listing.truncated,
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `queue.show`: one item.
pub(crate) fn show(call: &Call, req: &ShowRequest) -> Report<ShowData> {
    let ran = (|| {
        let id = req.item.trim();
        let missing = || queue_error(QueueError::NotFound(id.to_string()));
        let (store, _) = call.graph()?.open_store_or_read_only()?;
        let store = store.ok_or_else(missing)?;
        let item = store
            .queue_show(id, call.now_ms())
            .map_err(store_error)?
            .ok_or_else(missing)?;
        Ok(ShowData { item: item.into() })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

/// `queue.summary`: each agent's claimable and in-flight work.
pub(crate) fn summary(call: &Call, req: &SummaryRequest) -> Report<SummaryData> {
    let ran = (|| {
        let (store, _) = call.graph()?.open_store_or_read_only()?;
        let Some(store) = store else {
            return Ok(SummaryData {
                agents: Vec::new(),
                revision: 0,
            });
        };
        let summary = store
            .queue_summary(req.agent.as_deref(), call.now_ms())
            .map_err(store_error)?;
        Ok(SummaryData {
            agents: summary.agents.into_iter().map(Into::into).collect(),
            revision: summary.revision,
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

fn due_state(given: Option<&str>) -> Result<DueState, GraphError> {
    given.map_or(Ok(DueState::Any), |text| {
        DueState::parse(text).ok_or_else(|| {
            usage(format!(
                "`due` is one of: {}",
                DueState::ALL.map(DueState::as_str).join(", ")
            ))
        })
    })
}

/// `queue.due`: earliest-due pending item matching optional handler(s) and
/// deadline window, backed by the partial due indexes in one read-only
/// snapshot transaction (never acquires a writer lock or creates a store).
pub(crate) fn due(call: &Call, req: &DueRequest) -> Report<DueData> {
    let ran = (|| {
        let after_ms = req
            .after_ms
            .map(|n| {
                u64::try_from(n).map_err(|_| usage("`after_ms` is milliseconds since the epoch"))
            })
            .transpose()?;
        let until_ms = req
            .until_ms
            .map(|n| {
                u64::try_from(n).map_err(|_| usage("`until_ms` is milliseconds since the epoch"))
            })
            .transpose()?;
        let filter = DueFilter {
            handlers: req.handler.clone(),
            due: due_state(req.due.as_deref())?,
            after_ms,
            until_ms,
        };
        let graph = call.graph()?;
        let path = graph.store()?;
        crate::store::unreachable_store(path)?;
        let store = match call.take_snapshot(path) {
            Some(store) => store,
            None => Store::open_read_only(path)
                .map_err(|e| crate::kernel::store_error(e, call.root()))?,
        };
        let Some(store) = store else {
            return Ok(DueData {
                deadline_ms: None,
                due_now: false,
                item: None,
            });
        };
        let found = store
            .queue_earliest_due(&filter, call.now_ms())
            .map_err(queue_error)?;
        Ok(match found {
            Some(earliest) => DueData {
                deadline_ms: Some(earliest.deadline_ms),
                due_now: earliest.due_now,
                item: Some(earliest.item.into()),
            },
            None => DueData {
                deadline_ms: None,
                due_now: false,
                item: None,
            },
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
            "mdkg-api-queue-{tag}-{}",
            mdkg_format::Uuid7::now()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(
            dir.join(".mdkg/config.json"),
            r#"{"schema_version":3,"format_version":"0.7","graph_id":"0192f3a0-0000-7000-8000-000000000002","workspaces":{"root":{"path":".","enabled":true,"mdkg_dir":".mdkg"}}}"#,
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
    fn api_queue_due_filters_handlers_and_ready_future_states() {
        let (scratch, kernel, graph) = fixture("due");
        let run =
            |op: &'static str, body: serde_json::Value| call(&graph).run(op, &Request { op, body });

        // Empty/absent store returns no due item cleanly and NEVER creates the
        // coordinator store file (F4).
        let store_path = scratch.0.join(".git/mdkg/coord.sqlite");
        assert!(!store_path.exists());
        let due_op = crate::registry::find("queue.due").unwrap();
        let read_graph = kernel
            .open_for(
                &scratch.0,
                OpenOptions::default(),
                due_op,
                &crate::CallInputs::default(),
            )
            .unwrap();
        let empty = call(&read_graph)
            .run(
                "queue.due",
                &Request {
                    op: "queue.due",
                    body: json!({}),
                },
            )
            .data
            .unwrap();
        assert!(empty.get("deadline_ms").is_none(), "{empty}");
        assert!(empty.get("item").is_none(), "{empty}");
        assert_eq!(empty["due_now"], false);
        assert!(
            !store_path.exists(),
            "queue.due must not create an absent coordinator store"
        );

        assert!(
            run("session.boot", json!({"boot_id": "b1", "pid": 1}))
                .failure
                .is_none()
        );
        let enq = |key: &str, handler: &str, deadline_ms: u64| {
            let r = run(
                "queue.enqueue",
                json!({
                    "incarnation": 1,
                    "key": key,
                    "kind": "interrupted",
                    "class": "resume",
                    "subject": format!("ses-{key}"),
                    "handler": handler,
                    "deadline_ms": deadline_ms
                }),
            );
            assert!(r.failure.is_none(), "{r:?}");
            r.data.unwrap()["item"]["item"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let imm = enq("imm", "turn-resume", 500);
        let claimed = enq("claimed", "turn-resume", 400);
        let fut = enq("fut", "turn-resume", 9_999_999_999_999);
        let _other = enq("other", "escalate", 300);

        assert!(
            run(
                "queue.claim",
                json!({"incarnation": 1, "by": "svc", "item": claimed})
            )
            .failure
            .is_none()
        );

        let any = run("queue.due", json!({"handler": ["turn-resume"]}))
            .data
            .unwrap();
        assert_eq!(any["deadline_ms"], 500);
        assert_eq!(any["due_now"], true);
        assert_eq!(any["item"]["item"], imm);

        let future = run(
            "queue.due",
            json!({"handler": "turn-resume", "due": "future"}),
        )
        .data
        .unwrap();
        assert_eq!(future["deadline_ms"], 9_999_999_999_999_u64);
        assert_eq!(future["due_now"], false);
        assert_eq!(future["item"]["item"], fut);

        let none_future = run(
            "queue.due",
            json!({"handler": "turn-resume", "due": "future", "after_ms": 9_999_999_999_999_u64}),
        )
        .data
        .unwrap();
        assert!(none_future.get("deadline_ms").is_none());
        assert!(none_future.get("item").is_none());

        // Bad `due` filter and blank/padded handler entries are rejected (F9),
        // never silently broadened to all handlers.
        let bad = run("queue.due", json!({"due": "bogus"}));
        assert!(bad.failure.is_some());
        assert_eq!(bad.diagnostics[0].code, Code::UsageInvalidArguments);

        for bad_handler in [json!([" "]), json!([""]), json!(["turn-resume", " "])] {
            let refused = run("queue.due", json!({"handler": bad_handler}));
            assert!(
                refused.failure.is_some(),
                "expected refusal for {bad_handler}"
            );
            assert_eq!(
                refused.diagnostics[0].code,
                Code::UsageInvalidArguments,
                "{refused:?}"
            );
        }

        // Explicitly empty handler list stays unfiltered (returns `other` at 300).
        let unfiltered = run("queue.due", json!({"handler": []})).data.unwrap();
        assert_eq!(unfiltered["deadline_ms"], 300);

        // Distinct handler cap (F11): 64 distinct handlers succeeds, 65 fails
        // with `usage.invalid_arguments` (never a raw SQLite compound error).
        let sixty_four: Vec<String> = (0..64).map(|n| format!("h-{n}")).collect();
        let ok_64 = run("queue.due", json!({"handler": sixty_four}));
        assert!(ok_64.failure.is_none(), "{ok_64:?}");
        let sixty_five: Vec<String> = (0..65).map(|n| format!("h-{n}")).collect();
        let bad_65 = run("queue.due", json!({"handler": sixty_five}));
        assert!(bad_65.failure.is_some());
        assert_eq!(bad_65.diagnostics[0].code, Code::UsageInvalidArguments);

        // Concurrent writer holding an IMMEDIATE write transaction must not
        // block or fail a read-only snapshot `queue.due` call (F4).
        let writer = rusqlite::Connection::open(&store_path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let snap_graph = kernel
            .open_for(
                &scratch.0,
                OpenOptions::default(),
                due_op,
                &crate::CallInputs::default(),
            )
            .unwrap();
        let while_locked = call(&snap_graph).run(
            "queue.due",
            &Request {
                op: "queue.due",
                body: json!({"handler": ["turn-resume"]}),
            },
        );
        assert!(while_locked.failure.is_none(), "{while_locked:?}");
        assert_eq!(while_locked.data.unwrap()["deadline_ms"], 500);
        writer.execute_batch("ROLLBACK").unwrap();
    }
}
