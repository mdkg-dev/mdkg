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
    AgentWork, ClaimSpec, EnqueueSpec, Filter, ItemRow, ItemState, LOWEST_PRIORITY, MAX_CLAIM,
    MAX_LIST, Moved, QueueError, Writer,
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
