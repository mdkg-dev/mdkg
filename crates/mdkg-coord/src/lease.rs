//! Leases and claims, as specified in `spec/lease.qnt`.
//!
//! The coordinator is the single authority for a shard. It is sans-IO: the
//! caller passes the current time, and every lease change is also recorded
//! as an event in an outbox the caller drains into the event log.
//!
//! Semantics, all checked against the Quint model's traces:
//! - A claim on a free scope is confirmed; a claim on a held scope is
//!   recorded as a `Conflict` lease (reason `Held`), never silently queued.
//! - Heartbeats extend the deadline; a lease past its deadline can't
//!   heartbeat or commit, and the coordinator expires it.
//! - Commit is compare-and-swap on the base snapshot; a stale base ends the
//!   lease in `Conflict` (reason `CasFailed`) and leaves the scope as is.
//! - Offline (provisional) leases are reconciled on reconnect: confirmed if
//!   still in time, unheld and not stale; otherwise `Expired` or `Conflict`.
//!   The coordinator assigns the confirmed lease its id and caps its
//!   deadline at its own TTL.
//!
//! Leases come in two modes. An exclusive lease
//! overlaps no other active lease; shared leases may overlap each other, but
//! never an exclusive one. Compare-and-swap still guards every commit, so a
//! shared holder can't silently overwrite another's settled change. Which
//! paths may be shared is the caller's policy, not the coordinator's.
//!
//! Beyond the single-node model, scopes nest, and snapshots are computed
//! rather than stored: the coordinator keeps a version chain per leaf (one
//! node file), and a scope's snapshot is derived from the current content of
//! the leaves inside it (see [`crate::settlement`]). A commit inside a scope
//! changes the snapshot of every scope containing a changed leaf, so nothing
//! is ever refreshed from a worktree.

use std::collections::{BTreeMap, BTreeSet};

use mdkg_format::Digest;
use serde::{Deserialize, Serialize};

use crate::scope::Scope;
use crate::settlement::{Changes, ChangesetId, Leaf, Source, snapshot_of};

/// Milliseconds (or any monotonic unit the caller chooses).
pub type Ms = u64;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LeaseId(pub String);

impl std::fmt::Display for LeaseId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Active,
    Committed,
    Released,
    Expired,
    Conflict,
}

/// How a lease shares its scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Overlaps no other active lease (the default, and the Quint model's).
    #[default]
    Exclusive,
    /// May overlap other shared leases, never an exclusive one.
    Shared,
}

impl Mode {
    /// Whether a lease in this mode can be active beside one in `other`
    /// on overlapping scopes.
    pub fn coexists_with(self, other: Mode) -> bool {
        self == Mode::Shared && other == Mode::Shared
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictReason {
    /// Another confirmed lease held an overlapping scope.
    Held,
    /// A provisional lease's base no longer matched the scope's snapshot.
    Stale,
    /// Commit-time compare-and-swap failed.
    CasFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub id: LeaseId,
    pub owner: String,
    pub scope: Scope,
    /// Exclusive unless the claim asked to share (absent in older stores).
    #[serde(default)]
    pub mode: Mode,
    /// Snapshot of the scope when the lease was taken.
    pub base: String,
    pub deadline: Ms,
    pub status: Status,
    /// Accepted by the coordinator (false for an unreconciled offline lease).
    pub confirmed: bool,
    /// Taken while the coordinator was unreachable.
    pub offline: bool,
    pub committed_at: Option<Ms>,
    /// Snapshot of the scope after a successful commit.
    pub result: Option<String>,
    pub reason: Option<ConflictReason>,
    /// For a reconciled offline lease: the agent's provisional id.
    pub local_id: Option<LeaseId>,
    /// The changeset a successful commit recorded.
    pub changeset: Option<ChangesetId>,
    /// The node the lease holds, when its scope is a node file: the node
    /// is held under this id whatever path another worktree gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The branch the lease holds its scope on, when the claimant asked
    /// for a branch-scoped lease: it then never blocks, nor is blocked by,
    /// a lease that names another branch. `None` holds the scope on every
    /// branch, as every lease did before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The session holding the lease, when one does: it then has no TTL
    /// (its deadline is [`HELD_BY_SESSION`]) and lasts until it is
    /// released, which a session's end does for every lease it holds.
    /// `None` is a TTL lease, as every lease was before sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// For a session's lease: when it was last granted, which a TTL lease
    /// reads from its deadline ([`Lease::granted`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted: Option<Ms>,
}

/// The deadline of a lease a session holds: never due (about 285,000
/// years away), so no expiry selects it and renewing it changes nothing.
/// The largest integer every record and reader carries exactly: the
/// log's canonical JSON, SQLite's integers and a JavaScript number.
pub const HELD_BY_SESSION: Ms = 9_007_199_254_740_991;

impl Lease {
    /// When the lease was last claimed, claimed again or renewed: a
    /// session's lease records it, a TTL lease's is its deadline less the
    /// store's `ttl`.
    pub fn granted(&self, ttl: Ms) -> Ms {
        self.granted
            .unwrap_or_else(|| self.deadline.saturating_sub(ttl))
    }

    /// Whether this lease and one on `branch` hold their scopes on two
    /// different branches, so neither blocks the other.
    pub fn on_other_branch(&self, branch: Option<&str>) -> bool {
        on_other_branches(self.branch.as_deref(), branch)
    }

    /// Whether another session than `caller`'s holds this lease: then
    /// only its own session renews, releases or settles it (LEASESESSION).
    /// A caller in no session (`None`: a person or a coordinator acting as
    /// the owner) is never refused by this rule, nor is anyone for a lease
    /// no session holds. The coordinator's commands carry no caller
    /// session: the kernel refuses before it journals any (so the journal
    /// replays the same in every build).
    pub fn held_by_other_session(&self, caller: Option<&str>) -> bool {
        matches!((self.session.as_deref(), caller), (Some(held), Some(caller)) if held != caller)
    }

    /// Whether this lease holds its scope for a checkout on `branch`
    /// (`None`: detached): a lease on every branch always does, one on a
    /// branch only there.
    pub fn holds_on(&self, branch: Option<&str>) -> bool {
        self.branch.is_none() || self.branch.as_deref() == branch
    }

    /// Checks whether this lease is confirmed, active, and past its deadline
    /// at `now`.
    pub(crate) fn check_due(&self, now: Ms) -> Result<(), Error> {
        if !self.confirmed || self.status != Status::Active {
            return Err(Error::NotActive);
        }
        if now < self.deadline {
            return Err(Error::NotDue);
        }
        Ok(())
    }
}

/// Whether two leases' branches are named and differ.
pub fn on_other_branches(a: Option<&str>, b: Option<&str>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a != b)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    Offline,
    UnknownLease,
    /// `register` was called for a leaf the coordinator already tracks.
    AlreadyRegistered(String),
    NotOwner,
    NotActive,
    NotConfirmed,
    AlreadyConfirmed,
    PastDeadline,
    NotDue,
    /// The claim was recorded as a `Conflict` lease with this id.
    Held(LeaseId),
    /// The commit was refused and the lease ended in `Conflict`.
    CasFailed,
    /// A commit changed a leaf outside the lease's scope; nothing changed.
    OutOfScope(String),
    /// A main-branch observation was read before a later change to this
    /// leaf; read main again.
    ObservationRaced(String),
    UnknownChangeset(ChangesetId),
    /// The changeset is already committed or abandoned.
    AlreadySettled(ChangesetId),
    /// An idempotency key was reused for a different owner or scope.
    KeyReused(String),
    /// A different provisional lease with this local id was already reconciled.
    DuplicateLease(LeaseId),
    /// The lease is held by another session.
    HeldBySession(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Offline => write!(f, "the coordinator is unreachable"),
            Error::UnknownLease => write!(f, "unknown lease"),
            Error::AlreadyRegistered(s) => write!(f, "leaf {s} is already registered"),
            Error::NotOwner => write!(f, "lease belongs to another actor"),
            Error::NotActive => write!(f, "lease is not active"),
            Error::NotConfirmed => write!(f, "lease is not confirmed"),
            Error::AlreadyConfirmed => write!(f, "lease is already confirmed"),
            Error::PastDeadline => write!(f, "lease deadline has passed"),
            Error::NotDue => write!(f, "lease deadline has not passed"),
            Error::Held(id) => write!(f, "scope is held; recorded conflict lease {id}"),
            Error::CasFailed => write!(f, "base snapshot is stale; lease ended in conflict"),
            Error::OutOfScope(s) => write!(f, "{s} is outside the lease's scope"),
            Error::ObservationRaced(s) => write!(
                f,
                "main was read before a later change to {s}; read main again"
            ),
            Error::UnknownChangeset(id) => write!(f, "unknown changeset {id}"),
            Error::AlreadySettled(id) => write!(f, "changeset {id} is already settled"),
            Error::KeyReused(k) => write!(f, "idempotency key {k} was used for a different claim"),
            Error::DuplicateLease(id) => write!(
                f,
                "provisional lease {id} was already reconciled differently"
            ),
            Error::HeldBySession(session) => write!(f, "lease is held by session {session}"),
        }
    }
}

impl std::error::Error for Error {}

/// What happened, for the event log (`mdkg.lease.<verb>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Claim,
    Conflict,
    Heartbeat,
    Release,
    Expire,
    Commit,
    Confirm,
    /// A claim granted after the owner's refused claims of the same scope:
    /// it follows the `Claim` event and carries `wait_ms`.
    Granted,
}

impl EventKind {
    pub fn event_type(self) -> &'static str {
        match self {
            EventKind::Claim => "mdkg.lease.claim",
            EventKind::Conflict => "mdkg.lease.conflict",
            EventKind::Heartbeat => "mdkg.lease.heartbeat",
            EventKind::Release => "mdkg.lease.release",
            EventKind::Expire => "mdkg.lease.expire",
            EventKind::Commit => "mdkg.lease.commit",
            EventKind::Confirm => "mdkg.lease.confirm",
            EventKind::Granted => "mdkg.lease.granted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub kind: EventKind,
    pub lease: LeaseId,
    pub actor: String,
    pub scope: Scope,
    pub at: Ms,
    /// For a `Conflict`: the actor whose lease was refused or ended in
    /// conflict (`actor` is the coordinator for a reconciled lease).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<String>,
    /// For a `Conflict` because the scope was held: a lease in the way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<Holder>,
    /// For `Granted`: milliseconds from the owner's first refused claim of
    /// this scope since its last grant of it, to this grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<Ms>,
}

/// The lease that held a scope when a claim of it was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub owner: String,
    pub lease: LeaseId,
}

/// A claim's idempotency key and the end of its dedup window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub key: String,
    pub valid_until: Ms,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordedRequest {
    owner: String,
    scope: Scope,
    #[serde(default)]
    mode: Mode,
    pub(crate) outcome: Result<LeaseId, Error>,
    valid_until: Ms,
}

/// Limits on refused claims the state keeps per owner, and in all.
pub const MAX_DENIED_PER_OWNER: usize = 8;
pub const MAX_DENIED: usize = 128;

/// The coordinator's whole state. It serializes, so a backend can persist it
/// and a replica can rebuild it by replaying commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coordinator {
    pub(crate) ttl: Ms,
    /// Version chain per leaf (one node file).
    pub(crate) leaves: BTreeMap<Scope, Leaf>,
    /// Counts changes to leaves; each change gets the next generation.
    pub(crate) generation: u64,
    pub(crate) leases: BTreeMap<LeaseId, Lease>,
    pub(crate) order: Vec<LeaseId>,
    pub(crate) next: u64,
    pub(crate) changesets: BTreeMap<ChangesetId, crate::settlement::Changeset>,
    pub(crate) next_changeset: u64,
    pub(crate) requests: BTreeMap<String, RecordedRequest>,
    /// owner -> provisional id -> coordinator lease id.
    pub(crate) reconciled: BTreeMap<String, BTreeMap<LeaseId, LeaseId>>,
    /// Readable aliases issued so far.
    #[serde(default)]
    pub(crate) aliases: crate::aliases::Aliases,
    /// Temporary work states per leaf (`review`, `blocked`).
    #[serde(default)]
    pub(crate) work: BTreeMap<Scope, crate::work::WorkStatus>,
    /// `done` marks per leaf, kept apart from temporary states so clearing
    /// one doesn't lose the other.
    #[serde(default)]
    pub(crate) done: BTreeMap<Scope, crate::work::DoneMark>,
    #[serde(skip)]
    pub(crate) outbox: Vec<Event>,
}

pub const COORDINATOR: &str = "coordinator";

impl Coordinator {
    /// A coordinator granting leases of `ttl` per claim or heartbeat.
    pub fn new(ttl: Ms) -> Self {
        Self {
            ttl,
            leaves: BTreeMap::new(),
            generation: 0,
            leases: BTreeMap::new(),
            order: Vec::new(),
            next: 0,
            changesets: BTreeMap::new(),
            next_changeset: 1,
            requests: BTreeMap::new(),
            reconciled: BTreeMap::new(),
            aliases: crate::aliases::Aliases::new(),
            work: BTreeMap::new(),
            done: BTreeMap::new(),
            outbox: Vec::new(),
        }
    }

    pub fn ttl(&self) -> Ms {
        self.ttl
    }

    /// Registers a leaf with its content hash, as already settled on main.
    pub fn register(&mut self, leaf: Scope, content: impl Into<String>) -> Result<(), Error> {
        if self.leaves.contains_key(&leaf) {
            return Err(Error::AlreadyRegistered(leaf.to_string()));
        }
        self.generation += 1;
        self.leaves
            .insert(leaf, Leaf::settled(content.into(), self.generation));
        Ok(())
    }

    /// The change generation. Read it *before* reading main, and pass it in
    /// the [`crate::settlement::Observation`].
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The scope's current snapshot: a lone leaf's content, or the Merkle
    /// root of the leaves inside the scope.
    pub fn snapshot(&self, scope: &Scope) -> String {
        snapshot_of(self.current(), scope)
    }

    fn current(&self) -> impl Iterator<Item = (&Scope, &str)> {
        self.leaves
            .iter()
            .filter_map(|(s, l)| l.current().map(|c| (s, c)))
    }

    /// Every live leaf's current content.
    pub fn leaves(&self) -> BTreeMap<Scope, String> {
        self.current()
            .map(|(s, c)| (s.clone(), c.to_string()))
            .collect()
    }

    pub fn leaf(&self, leaf: &Scope) -> Option<&Leaf> {
        self.leaves.get(leaf)
    }

    pub fn lease(&self, id: &LeaseId) -> Option<&Lease> {
        self.leases.get(id)
    }

    /// Every recorded temporary work state.
    pub fn work_states(&self) -> impl Iterator<Item = (&Scope, &crate::work::WorkStatus)> {
        self.work.iter()
    }

    /// Every lease, in the order the coordinator recorded them.
    pub fn leases(&self) -> impl Iterator<Item = &Lease> {
        self.order.iter().filter_map(|id| self.leases.get(id))
    }

    /// Confirmed, active leases overlapping `scope`.
    pub fn holders<'a>(&'a self, scope: &'a Scope) -> impl Iterator<Item = &'a Lease> + 'a {
        self.leases
            .values()
            .filter(move |l| l.confirmed && l.status == Status::Active && l.scope.overlaps(scope))
    }

    /// Holders overlapping `scope` that a new lease in `mode` on `branch`
    /// can't be active beside: every holder for an exclusive claim, and
    /// exclusive holders for a shared one, except a holder on another
    /// branch (both named).
    pub fn blockers<'a>(
        &'a self,
        scope: &'a Scope,
        mode: Mode,
        branch: Option<&'a str>,
    ) -> impl Iterator<Item = &'a Lease> + 'a {
        self.holders(scope)
            .filter(move |l| !mode.coexists_with(l.mode) && !l.on_other_branch(branch))
    }

    /// Takes the events recorded since the last drain.
    pub fn drain_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.outbox)
    }

    fn emit(&mut self, kind: EventKind, lease: &Lease, actor: &str, at: Ms) {
        let requester = (kind == EventKind::Conflict).then(|| lease.owner.clone());
        self.outbox.push(Event {
            kind,
            lease: lease.id.clone(),
            actor: actor.to_string(),
            scope: lease.scope.clone(),
            at,
            requester,
            holder: None,
            wait_ms: None,
        });
    }

    /// [`Self::emit`] for a claim refused because `holder` holds its scope.
    fn emit_held(&mut self, lease: &Lease, actor: &str, at: Ms, holder: Option<Holder>) {
        self.emit(EventKind::Conflict, lease, actor, at);
        if let Some(event) = self.outbox.last_mut() {
            event.holder = holder;
        }
    }

    /// A lease that keeps a claim of `scope` (holding `node`, on `branch`)
    /// from being granted: a blocker, else the lease holding the node
    /// under another path.
    fn holder_of(
        &self,
        scope: &Scope,
        mode: Mode,
        node: Option<&str>,
        branch: Option<&str>,
    ) -> Option<Holder> {
        self.blockers(scope, mode, branch)
            .next()
            .or_else(|| node.and_then(|qid| self.node_holder(qid)))
            .map(|l| Holder {
                owner: l.owner.clone(),
                lease: l.id.clone(),
            })
    }

    /// When `owner`'s claims of exactly `scope` were refused because it was
    /// held since its last granted lease of it: the time of the first of
    /// those refusals still in the state. A refused claim's time is its
    /// deadline less the term, as the claim set it. An offline lease that
    /// reconciled unconfirmed (refused or already lapsed) neither starts
    /// nor ends a wait: its owner worked offline rather than waiting, and
    /// its deadline isn't the time of the refusal.
    pub(crate) fn waiting_since(&self, owner: &str, scope: &Scope) -> Option<Ms> {
        // Only the owner's leases of exactly this scope count, in the order
        // recorded: found in one pass over the map, then put in order.
        let theirs: BTreeSet<&LeaseId> = self
            .leases
            .values()
            .filter(|l| l.owner == owner && l.scope == *scope)
            .map(|l| &l.id)
            .collect();
        let mut since = None;
        for l in self.in_order(&theirs) {
            if l.local_id.is_some() && !l.confirmed {
                continue;
            }
            match (l.status, l.reason) {
                (Status::Conflict, Some(ConflictReason::Held)) => {
                    since = since.or(Some(l.deadline.saturating_sub(self.ttl)));
                }
                // An offline lease refused for its stale base was never
                // granted, and isn't a wait for a holder either.
                (Status::Conflict, Some(ConflictReason::Stale)) => {}
                // Granted at some point: a wait before it ended there.
                _ => since = None,
            }
        }
        since
    }

    /// Makes room for one more refused claim: the state keeps only the
    /// newest few per owner, and a bounded number in all, so refusals
    /// can't grow the snapshot every command rewrites without bound. The
    /// journal and events keep the full record.
    pub(crate) fn prune_denied(&mut self, owner: &str) {
        // Only plain refused claims: never a reconciled offline lease (its
        // provisional id must keep resolving), nor one an idempotent
        // request's recorded outcome names.
        let named: BTreeSet<LeaseId> = self
            .requests
            .values()
            .filter_map(|r| match &r.outcome {
                Ok(id) | Err(Error::Held(id)) => Some(id.clone()),
                Err(_) => None,
            })
            .collect();
        let denied = |l: &Lease| {
            !l.confirmed
                && l.status == Status::Conflict
                && l.reason == Some(ConflictReason::Held)
                && l.local_id.is_none()
                && !named.contains(&l.id)
        };
        // One pass over the map finds the refusals; the order, which says
        // which are oldest, is walked only when some must go.
        let (mut all, mut mine) = (BTreeSet::new(), BTreeSet::new());
        for l in self.leases.values().filter(|l| denied(l)) {
            all.insert(&l.id);
            if l.owner == owner {
                mine.insert(&l.id);
            }
        }
        let over_mine = (mine.len() + 1).saturating_sub(MAX_DENIED_PER_OWNER);
        let over_all = (all.len() + 1).saturating_sub(MAX_DENIED);
        if over_mine == 0 && over_all == 0 {
            return;
        }
        let drop: BTreeSet<LeaseId> = self
            .in_order(&mine)
            .take(over_mine)
            .chain(self.in_order(&all).take(over_all))
            .map(|l| l.id.clone())
            .collect();
        self.order.retain(|id| !drop.contains(id));
        for id in &drop {
            self.leases.remove(id);
        }
    }

    /// The leases named in `ids`, in the order the coordinator recorded
    /// them. The order lists each lease once, so the walk ends at the last
    /// of them, and looks up only those.
    fn in_order<'a>(&'a self, ids: &'a BTreeSet<&LeaseId>) -> impl Iterator<Item = &'a Lease> + 'a {
        self.order
            .iter()
            .filter(|id| ids.contains(id))
            .take(ids.len())
            .filter_map(|id| self.leases.get(id))
    }

    fn insert(&mut self, lease: Lease) {
        self.order.push(lease.id.clone());
        self.leases.insert(lease.id.clone(), lease);
    }

    fn fresh_id(&mut self) -> LeaseId {
        let id = LeaseId(format!("lease-{}", self.next));
        self.next += 1;
        id
    }

    fn live(&mut self, owner: &str, id: &LeaseId) -> Result<&mut Lease, Error> {
        let lease = self.leases.get_mut(id).ok_or(Error::UnknownLease)?;
        if lease.owner != owner {
            return Err(Error::NotOwner);
        }
        if !lease.confirmed {
            return Err(Error::NotConfirmed);
        }
        if lease.status != Status::Active {
            return Err(Error::NotActive);
        }
        Ok(lease)
    }

    /// Claims `scope` exclusively for `owner`; see [`Self::claim_mode`].
    pub fn claim(
        &mut self,
        owner: &str,
        scope: &Scope,
        now: Ms,
        request: Option<Request>,
    ) -> Result<LeaseId, Error> {
        self.claim_mode(owner, scope, Mode::Exclusive, now, request)
    }

    /// Claims `scope` for `owner` in `mode`. With a request, a repeat of the
    /// same key by the same owner for the same scope and mode inside its
    /// window returns the original outcome (idempotency); any other reuse of
    /// the key is refused.
    pub fn claim_mode(
        &mut self,
        owner: &str,
        scope: &Scope,
        mode: Mode,
        now: Ms,
        request: Option<Request>,
    ) -> Result<LeaseId, Error> {
        self.claim_node(owner, scope, mode, None, now, request)
    }

    /// The active lease, if any, holding the node `qid` (ids compare in any
    /// letter case).
    pub fn node_holder(&self, qid: &str) -> Option<&Lease> {
        self.leases.values().find(|l| {
            l.confirmed
                && l.status == Status::Active
                && l.node
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(qid))
        })
    }

    /// A claim of `scope`, which holds the node `node` when given: refused
    /// when anything overlapping the scope blocks it, or when the node is
    /// held under another path (a file renamed in one worktree).
    pub fn claim_node(
        &mut self,
        owner: &str,
        scope: &Scope,
        mode: Mode,
        node: Option<&str>,
        now: Ms,
        request: Option<Request>,
    ) -> Result<LeaseId, Error> {
        self.claim_on_branch(owner, scope, mode, node, None, now, request)
    }

    /// [`Self::claim_node`] for a lease that holds `scope` on `branch`
    /// only, when given: one on another branch neither blocks it nor is
    /// blocked by it.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_on_branch(
        &mut self,
        owner: &str,
        scope: &Scope,
        mode: Mode,
        node: Option<&str>,
        branch: Option<&str>,
        now: Ms,
        request: Option<Request>,
    ) -> Result<LeaseId, Error> {
        if let Some(req) = &request
            && let Some(recorded) = self.requests.get(&req.key)
            && now <= recorded.valid_until
        {
            if recorded.owner != owner || recorded.scope != *scope || recorded.mode != mode {
                return Err(Error::KeyReused(req.key.clone()));
            }
            return recorded.outcome.clone();
        }
        let base = self.snapshot(scope);
        let id = self.fresh_id();
        let held = self.blockers(scope, mode, branch).next().is_some()
            || node.is_some_and(|qid| self.node_holder(qid).is_some_and(|l| l.scope != *scope));
        let holder = held
            .then(|| self.holder_of(scope, mode, node, branch))
            .flatten();
        let waited = (!held).then(|| self.waiting_since(owner, scope)).flatten();
        let lease = Lease {
            id: id.clone(),
            owner: owner.to_string(),
            scope: scope.clone(),
            mode,
            base,
            deadline: now.saturating_add(self.ttl),
            status: if held {
                Status::Conflict
            } else {
                Status::Active
            },
            confirmed: !held,
            offline: false,
            committed_at: None,
            result: None,
            reason: held.then_some(ConflictReason::Held),
            local_id: None,
            changeset: None,
            node: node.map(str::to_string),
            branch: branch.map(str::to_string),
            session: None,
            granted: None,
        };
        if held {
            self.emit_held(&lease, owner, now, holder);
            self.prune_denied(owner);
        } else {
            self.emit(EventKind::Claim, &lease, owner, now);
            if let Some(since) = waited {
                self.emit(EventKind::Granted, &lease, owner, now);
                if let Some(event) = self.outbox.last_mut() {
                    event.wait_ms = Some(now.saturating_sub(since));
                }
            }
        }
        self.insert(lease);
        let outcome = if held { Err(Error::Held(id)) } else { Ok(id) };
        if let Some(req) = request {
            self.requests.insert(
                req.key,
                RecordedRequest {
                    owner: owner.to_string(),
                    scope: scope.clone(),
                    mode,
                    outcome: outcome.clone(),
                    valid_until: req.valid_until,
                },
            );
        }
        outcome
    }

    /// Extends a live lease's deadline.
    pub fn heartbeat(&mut self, owner: &str, id: &LeaseId, now: Ms) -> Result<Ms, Error> {
        let ttl = self.ttl;
        let lease = self.live(owner, id)?;
        if now >= lease.deadline {
            return Err(Error::PastDeadline);
        }
        if lease.session.is_some() {
            // A session's lease has no TTL to extend.
            return Ok(lease.deadline);
        }
        lease.deadline = now.saturating_add(ttl);
        let (deadline, snapshot) = (lease.deadline, lease.clone());
        self.emit(EventKind::Heartbeat, &snapshot, owner, now);
        Ok(deadline)
    }

    /// Puts a live lease in `session`'s hands: it has no TTL from now on,
    /// and lasts until it is released. Holding it again for the same
    /// session changes nothing; another session's lease is refused.
    pub fn hold(&mut self, owner: &str, id: &LeaseId, session: &str) -> Result<(), Error> {
        let ttl = self.ttl;
        let lease = self.live(owner, id)?;
        match lease.session.as_deref() {
            Some(held) if held != session => Err(Error::HeldBySession(held.to_string())),
            Some(_) => Ok(()),
            None => {
                lease.granted = Some(lease.granted(ttl));
                lease.session = Some(session.to_string());
                lease.deadline = HELD_BY_SESSION;
                Ok(())
            }
        }
    }

    /// The active leases `session` holds, in id order.
    pub fn session_leases<'a>(&'a self, session: &'a str) -> impl Iterator<Item = &'a Lease> + 'a {
        self.leases()
            .filter(move |l| l.status == Status::Active && l.session.as_deref() == Some(session))
    }

    /// Ends a live lease without committing.
    pub fn release(&mut self, owner: &str, id: &LeaseId, now: Ms) -> Result<(), Error> {
        let lease = self.live(owner, id)?;
        lease.status = Status::Released;
        let snapshot = lease.clone();
        self.emit(EventKind::Release, &snapshot, owner, now);
        Ok(())
    }

    /// Confirmed, active leases whose deadline has passed at `now`, in the
    /// order the coordinator recorded them.
    pub fn due(&self, now: Ms) -> impl Iterator<Item = &Lease> {
        self.leases().filter(move |l| l.check_due(now).is_ok())
    }

    /// Expires one confirmed lease whose deadline has passed.
    pub fn expire(&mut self, id: &LeaseId, now: Ms) -> Result<(), Error> {
        let lease = self.leases.get_mut(id).ok_or(Error::UnknownLease)?;
        lease.check_due(now)?;
        lease.status = Status::Expired;
        let snapshot = lease.clone();
        self.emit(EventKind::Expire, &snapshot, COORDINATOR, now);
        Ok(())
    }

    /// Expires every lease that is due; returns their ids.
    pub fn expire_due(&mut self, now: Ms) -> Vec<LeaseId> {
        let due: Vec<LeaseId> = self.due(now).map(|l| l.id.clone()).collect();
        for id in &due {
            self.expire(id, now).ok();
        }
        due
    }

    /// Commits a live lease: compare-and-swap of the scope's snapshot from
    /// the lease's base, applying `changes` (leaf -> new content, `None` to
    /// delete) as one changeset. `source` names the git commit holding the
    /// changes, so other worktrees can check them out.
    pub fn commit(
        &mut self,
        owner: &str,
        id: &LeaseId,
        changes: &Changes,
        source: Option<Source>,
        now: Ms,
    ) -> Result<ChangesetId, Error> {
        self.commit_landed(owner, id, changes, source, now, false)
    }

    /// [`Self::commit`], where `landed` says the caller checked that main
    /// already holds the changes and nothing of main's is lost to them (the
    /// holder committed on main itself, or its branch merged). Then a
    /// stale base passes when applying the changes inside the scope would
    /// change nothing: main's content there is already the holder's. Anything
    /// else, or `landed` false, is the compare-and-swap as before.
    pub fn commit_landed(
        &mut self,
        owner: &str,
        id: &LeaseId,
        changes: &Changes,
        source: Option<Source>,
        now: Ms,
        landed: bool,
    ) -> Result<ChangesetId, Error> {
        let lease = self.live(owner, id)?;
        if now >= lease.deadline {
            return Err(Error::PastDeadline);
        }
        let scope = lease.scope.clone();
        let base = lease.base.clone();
        // A change outside the scope is allowed only when it creates a leaf
        // that doesn't exist yet: its path is unique by its issued alias.
        let creates = |leaf: &Scope, content: &Option<String>| {
            content.is_some() && self.leaves.get(leaf).is_none_or(|l| l.current().is_none())
        };
        if let Some((outside, _)) = changes
            .iter()
            .find(|(leaf, content)| !scope.contains(leaf) && !creates(leaf, content))
        {
            return Err(Error::OutOfScope(outside.to_string()));
        }
        let current = self.snapshot(&scope);
        let inside: Vec<_> = changes.iter().filter(|(l, _)| scope.contains(l)).collect();
        // The holder names the scope's whole content (every live leaf in
        // it), and it must be main's already.
        let named = |leaf: &Scope| inside.iter().any(|(l, _)| *l == leaf);
        let already = landed
            && !inside.is_empty()
            && inside.iter().all(|(leaf, content)| {
                self.leaves.get(*leaf).and_then(|l| l.current()) == content.as_deref()
            })
            && self
                .leaves
                .iter()
                .filter(|(leaf, l)| scope.contains(leaf) && l.current().is_some())
                .all(|(leaf, _)| named(leaf));
        if current != base && !already {
            let lease = self.leases.get_mut(id).ok_or(Error::UnknownLease)?;
            lease.status = Status::Conflict;
            lease.reason = Some(ConflictReason::CasFailed);
            let snapshot = lease.clone();
            self.emit(EventKind::Conflict, &snapshot, owner, now);
            return Err(Error::CasFailed);
        }
        let changeset = self.record_changeset(id, owner, &scope, changes, source, now);
        let result = self.snapshot(&scope);
        let lease = self.leases.get_mut(id).ok_or(Error::UnknownLease)?;
        lease.status = Status::Committed;
        lease.committed_at = Some(now);
        lease.result = Some(result);
        lease.changeset = Some(changeset);
        let snapshot = lease.clone();
        self.emit(EventKind::Commit, &snapshot, owner, now);
        Ok(changeset)
    }

    /// Reconciles a provisional (offline) lease presented on reconnect and
    /// returns the coordinator's id for it. Presenting the same provisional
    /// lease again returns the original outcome.
    pub fn reconcile(&mut self, mut lease: Lease, now: Ms) -> Result<(LeaseId, Status), Error> {
        if let Some(existing) = self
            .reconciled
            .get(&lease.owner)
            .and_then(|by_local| by_local.get(&lease.id))
            .cloned()
        {
            let recorded = self.leases.get(&existing).ok_or(Error::UnknownLease)?;
            if recorded.scope != lease.scope || recorded.base != lease.base {
                return Err(Error::DuplicateLease(lease.id));
            }
            return Ok((existing, recorded.status));
        }
        if lease.confirmed {
            return Err(Error::AlreadyConfirmed);
        }
        if lease.status != Status::Active {
            return Err(Error::NotActive);
        }
        let local_id = lease.id.clone();
        lease.id = self.fresh_id();
        lease.local_id = Some(local_id.clone());
        let owner = lease.owner.clone();
        if now >= lease.deadline {
            lease.status = Status::Expired;
            self.emit(EventKind::Expire, &lease, COORDINATOR, now);
        } else if self
            .blockers(&lease.scope, lease.mode, lease.branch.as_deref())
            .next()
            .is_some()
        {
            lease.status = Status::Conflict;
            lease.reason = Some(ConflictReason::Held);
            let holder = self.holder_of(&lease.scope, lease.mode, None, lease.branch.as_deref());
            self.emit_held(&lease, COORDINATOR, now, holder);
        } else if self.snapshot(&lease.scope) != lease.base {
            lease.status = Status::Conflict;
            lease.reason = Some(ConflictReason::Stale);
            self.emit(EventKind::Conflict, &lease, COORDINATOR, now);
        } else {
            // The coordinator, not the agent, decides how long a lease lasts.
            lease.deadline = lease.deadline.min(now.saturating_add(self.ttl));
            lease.confirmed = true;
            self.emit(EventKind::Confirm, &lease, &owner, now);
        }
        let status = lease.status;
        let id = lease.id.clone();
        self.reconciled
            .entry(owner)
            .or_default()
            .insert(local_id, id.clone());
        self.insert(lease);
        Ok((id, status))
    }

    /// Drops idempotency records whose windows have closed (invariant 15).
    pub fn prune_requests(&mut self, now: Ms) -> usize {
        let before = self.requests.len();
        self.requests.retain(|_, r| r.valid_until >= now);
        before - self.requests.len()
    }
}

/// The agent side: online state, the leaves it last synced, and the
/// provisional leases it took while offline.
#[derive(Debug, Clone)]
pub struct Agent {
    pub name: String,
    online: bool,
    seen: BTreeMap<Scope, String>,
    provisional: BTreeMap<LeaseId, Lease>,
    next_local: u64,
}

impl Agent {
    pub fn new(name: &str, coord: &Coordinator) -> Self {
        Self {
            name: name.to_string(),
            online: true,
            seen: coord.leaves(),
            provisional: BTreeMap::new(),
            next_local: 0,
        }
    }

    pub fn online(&self) -> bool {
        self.online
    }

    pub fn provisional(&self) -> impl Iterator<Item = &Lease> {
        self.provisional.values()
    }

    fn require_online(&self) -> Result<(), Error> {
        if self.online {
            Ok(())
        } else {
            Err(Error::Offline)
        }
    }

    pub fn disconnect(&mut self, coord: &Coordinator) {
        self.seen = coord.leaves();
        self.online = false;
    }

    pub fn reconnect(&mut self) {
        self.online = true;
    }

    pub fn claim(
        &mut self,
        coord: &mut Coordinator,
        scope: &Scope,
        now: Ms,
    ) -> Result<LeaseId, Error> {
        self.require_online()?;
        coord.claim(&self.name, scope, now, None)
    }

    /// A provisional lease, based on the leaves seen before disconnecting.
    /// Its id is content-derived, so it is unique even across agent restarts.
    pub fn claim_offline(&mut self, scope: &Scope, now: Ms, ttl: Ms) -> Result<LeaseId, Error> {
        if self.online {
            return Err(Error::AlreadyConfirmed);
        }
        let base = snapshot_of(self.seen.iter().map(|(s, c)| (s, c.as_str())), scope);
        let seed = format!("{}\n{scope}\n{base}\n{now}\n{}", self.name, self.next_local);
        let digest = Digest::of_bytes(seed.as_bytes());
        let id = LeaseId(format!("lease-~{}", &digest.hex()[..16]));
        self.next_local += 1;
        self.provisional.insert(
            id.clone(),
            Lease {
                id: id.clone(),
                owner: self.name.clone(),
                scope: scope.clone(),
                mode: Mode::Exclusive,
                base,
                deadline: now.saturating_add(ttl),
                status: Status::Active,
                confirmed: false,
                offline: true,
                committed_at: None,
                result: None,
                reason: None,
                local_id: None,
                changeset: None,
                node: None,
                branch: None,
                session: None,
                granted: None,
            },
        );
        Ok(id)
    }

    pub fn heartbeat(
        &mut self,
        coord: &mut Coordinator,
        id: &LeaseId,
        now: Ms,
    ) -> Result<Ms, Error> {
        self.require_online()?;
        coord.heartbeat(&self.name, id, now)
    }

    /// Releases a lease: confirmed leases through the coordinator (online
    /// only); provisional ones locally, online or not.
    pub fn release(&mut self, coord: &mut Coordinator, id: &LeaseId, now: Ms) -> Result<(), Error> {
        if let Some(lease) = self.provisional.get_mut(id) {
            if lease.status != Status::Active {
                return Err(Error::NotActive);
            }
            lease.status = Status::Released;
            return Ok(());
        }
        self.require_online()?;
        coord.release(&self.name, id, now)
    }

    pub fn commit(
        &mut self,
        coord: &mut Coordinator,
        id: &LeaseId,
        changes: &Changes,
        source: Option<Source>,
        now: Ms,
    ) -> Result<ChangesetId, Error> {
        self.require_online()?;
        coord.commit(&self.name, id, changes, source, now)
    }

    /// Presents a provisional lease to the coordinator; returns the
    /// coordinator's id for it and the outcome.
    pub fn reconcile(
        &mut self,
        coord: &mut Coordinator,
        id: &LeaseId,
        now: Ms,
    ) -> Result<(LeaseId, Status), Error> {
        self.require_online()?;
        let lease = self
            .provisional
            .get(id)
            .cloned()
            .ok_or(Error::UnknownLease)?;
        if lease.status != Status::Active {
            return Err(Error::NotActive);
        }
        let outcome = coord.reconcile(lease, now)?;
        self.provisional.remove(id);
        Ok(outcome)
    }
}
