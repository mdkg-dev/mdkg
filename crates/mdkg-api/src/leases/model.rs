//! Lease records and coordinator projections. These are the existing
//! engine helpers, shared without changing their transactions or wire shapes.

use super::graph::git;
use super::repo::Repo;
use crate::place::{STORE_SCOPE_PREFIX, is_store_name};
use crate::store::git_error;
use crate::view::{is_role_or_turn, settlement_name};
use mdkg_coord::{Coordinator, EntryState, Error as CoordError, Lease, Mode, Scope, Status};
use mdkg_format::program::BIN;
use mdkg_format::time::rfc3339;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError, config, index};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// How long `status` keeps showing a lease that expired.
const EXPIRED_SHOWN_MS: u64 = 24 * 60 * 60 * 1000;

/// Text used for a session-held lease wherever a term would appear.
pub const NO_LEASE_TERM: &str = "no term (session-held)";

/// The term to include in a diagnostic about a blocking lease.
pub(crate) fn blocking_lease_term(lease: &Lease) -> String {
    if lease.session.is_some() {
        format!("with {NO_LEASE_TERM}")
    } else {
        format!("until {}", rfc3339(lease.deadline))
    }
}

/// A coordinator refusal as an error with its exit class.
pub fn refusal(e: &CoordError) -> GraphError {
    let (kind, code) = match e {
        CoordError::Held(_) => (ErrorKind::Conflict, Code::CoordLeaseHeld),
        CoordError::CasFailed => (ErrorKind::Conflict, Code::CoordCasFailed),
        CoordError::PastDeadline => (ErrorKind::Conflict, Code::CoordPastDeadline),
        CoordError::NotOwner => (ErrorKind::Conflict, Code::CoordNotOwner),
        CoordError::NotActive | CoordError::NotConfirmed => {
            (ErrorKind::Conflict, Code::CoordNotActive)
        }
        CoordError::AlreadySettled(_) => (ErrorKind::Conflict, Code::CoordAlreadySettled),
        CoordError::ObservationRaced(_) => (ErrorKind::Conflict, Code::CoordObservationRaced),
        CoordError::KeyReused(_) => (ErrorKind::Conflict, Code::CoordKeyReused),
        CoordError::DuplicateLease(_) => (ErrorKind::Conflict, Code::CoordDuplicateLease),
        CoordError::HeldBySession(_) => (ErrorKind::Conflict, Code::CoordHeldBySession),
        CoordError::UnknownLease => (ErrorKind::NotFound, Code::CoordUnknownLease),
        CoordError::UnknownChangeset(_) => (ErrorKind::NotFound, Code::CoordUnknownChangeset),
        CoordError::OutOfScope(_) => (ErrorKind::Usage, Code::CoordOutOfScope),
        CoordError::Offline
        | CoordError::AlreadyConfirmed
        | CoordError::AlreadyRegistered(_)
        | CoordError::NotDue => (ErrorKind::Failure, Code::CoordStoreFailed),
    };
    // What to do next (the audit's E1), naming nothing that was typed. A
    // caller with a better hint sets its own.
    let bin = BIN;
    let hint = match e {
        CoordError::Held(_) => Some(format!(
            "pick other work, or see who holds what with `{bin} status`"
        )),
        CoordError::CasFailed => Some("someone changed it first; run the command again".into()),
        CoordError::PastDeadline => Some("the lease ended; claim it again".into()),
        CoordError::NotOwner => Some(format!(
            "only the lease's owner can do that; see who holds what with `{bin} status`"
        )),
        CoordError::NotActive | CoordError::NotConfirmed => {
            Some("that lease isn't active; claim it again".into())
        }
        CoordError::AlreadySettled(_) => Some(format!(
            "it's settled already (merged or abandoned); `{bin} status` shows what's still open"
        )),
        CoordError::ObservationRaced(_) => {
            Some("another command observed main at the same time; run it again".into())
        }
        CoordError::UnknownLease => Some(format!("see your leases with `{bin} status`")),
        CoordError::UnknownChangeset(_) => Some(format!("see open changesets with `{bin} status`")),
        CoordError::Offline
        | CoordError::AlreadyConfirmed
        | CoordError::AlreadyRegistered(_)
        | CoordError::NotDue => Some(format!("`{bin} doctor` checks the store")),
        CoordError::HeldBySession(_) => Some(format!(
            "another session holds it: only that session renews or releases it, and its end \
             releases it; see who holds what with `{bin} status`"
        )),
        CoordError::OutOfScope(_) | CoordError::KeyReused(_) | CoordError::DuplicateLease(_) => {
            None
        }
    };
    let error = GraphError::new(kind, Diagnostic::error(code, e.to_string()));
    match hint {
        Some(h) => error.with_hint(h),
        None => error,
    }
}

/// The node a profile C scope (`node:<uuid>`) names, so a reader never
/// sees a bare UUID alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeName {
    /// Its current full id.
    pub id: String,
    pub title: String,
}

impl NodeName {
    /// ` (<id>: <title>)`, for a text line.
    pub fn suffix(name: Option<&NodeName>) -> String {
        name.map_or(String::new(), |n| format!(" ({}: {})", n.id, n.title))
    }
}

/// The node each profile C scope in this graph names, read from the graph
/// (empty when it can't be read: the scopes are then shown alone).
pub fn store_names(repo: &Repo) -> std::collections::HashMap<String, NodeName> {
    let Ok(config) = config::load(&repo.root) else {
        return Default::default();
    };
    let Ok(graph) = index::build(&repo.root, &config) else {
        return Default::default();
    };
    graph
        .nodes
        .iter()
        .filter_map(|n| {
            let scope = repo.store_scope(&n.path)?;
            (scope.as_str() != STORE_SCOPE_PREFIX).then(|| {
                (
                    scope.to_string(),
                    NodeName {
                        id: n.id.clone(),
                        title: n.title.clone(),
                    },
                )
            })
        })
        .collect()
}

/// Names each record's profile C scope, reading the graph only when one has.
pub fn name_store_scopes<'a>(
    repo: &Repo,
    records: impl IntoIterator<Item = (&'a str, &'a mut Option<NodeName>)>,
) {
    let mut names: Option<std::collections::HashMap<String, NodeName>> = None;
    for (scope, slot) in records {
        if is_store_name(scope) {
            let names = names.get_or_insert_with(|| store_names(repo));
            *slot = names.get(scope).cloned();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LeaseRecord {
    pub id: String,
    pub owner: String,
    pub scope: String,
    /// For a profile C scope (`node:<uuid>`): the node it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeName>,
    pub status: String,
    /// When the lease ends, RFC 3339 UTC.
    pub until: String,
    pub deadline_ms: u64,
    /// `exclusive`, or `shared` when the config lets others share the path.
    pub mode: String,
    /// Owners of other active leases overlapping a shared one, or one
    /// held on a branch (theirs on other branches).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
    /// The branch a path lease holds its scope on, where the repository
    /// scopes path leases by branch; absent for one held on every branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The session holding the lease: it has no TTL (`until` is a time
    /// about 285,000 years away) and lasts until released, which the
    /// session's end does. Absent for a lease with a TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changeset: Option<String>,
    /// In `status`: whether the lease is the acting actor's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mine: Option<bool>,
    /// In `status`: true when an active lease is in the last eighth of its
    /// time (15 minutes of the default 2 hours); `mdkg renew` extends
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiring: Option<bool>,
    /// In `status`: true for a path lease with no changes in its owner's
    /// worktree, past the first quarter of its term, while no
    /// turn of the owner's (`run:<owner>`) runs. `mdkg renew` won't keep
    /// it, and its owner can give it up with `mdkg release <path>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<bool>,
    /// In `status` and `holds`, for an active lease: milliseconds since it
    /// was last claimed, claimed again or renewed (read from its deadline
    /// and the store's term).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
    /// In `status` and `holds`, for an active path lease: true when its
    /// paths have no changes, staged or not, in its owner's worktree. Absent
    /// when git can't say or the owner's worktree isn't found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean: Option<bool>,
    /// In `status` and `holds`, beside `clean`: true when the owner has
    /// committed the lease's paths since it was granted, nothing in them
    /// is uncommitted, and the owner works in that worktree. Its owner's
    /// `mdkg release --committed` releases such a lease; nothing releases
    /// it by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed: Option<bool>,
    /// In `status`, for your shared path leases: each co-holder whose
    /// branch head conflicts with yours (by `git merge-tree`, committed
    /// content only) in files under the lease. Advisory: nothing is
    /// refused, and the merge settles it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_conflicts: Vec<MergeConflict>,
}

/// A co-holder's branch that conflicts with yours under a shared lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeConflict {
    /// The co-holder.
    pub owner: String,
    /// The conflicting files under the lease, relative to the top.
    pub paths: Vec<String>,
}

pub fn status_name(s: Status) -> &'static str {
    match s {
        Status::Active => "active",
        Status::Committed => "committed",
        Status::Released => "released",
        Status::Expired => "expired",
        Status::Conflict => "conflict",
    }
}

pub fn lease_record(l: &Lease) -> LeaseRecord {
    LeaseRecord {
        id: l.id.to_string(),
        owner: l.owner.clone(),
        scope: l.scope.to_string(),
        node: None,
        status: status_name(l.status).into(),
        until: rfc3339(l.deadline),
        deadline_ms: l.deadline,
        mode: mode_name(l.mode).into(),
        shared_with: Vec::new(),
        branch: l.branch.clone(),
        session: l.session.clone(),
        changeset: l.changeset.map(|c| c.to_string()),
        mine: None,
        expiring: None,
        idle: None,
        age_ms: None,
        clean: None,
        committed: None,
        merge_conflicts: Vec::new(),
    }
}

pub fn mode_name(m: Mode) -> &'static str {
    match m {
        Mode::Exclusive => "exclusive",
        Mode::Shared => "shared",
    }
}

/// Whether `l` may be held beside other actors' leases: a shared lease,
/// or one held on a branch.
pub fn co_holdable(l: &Lease) -> bool {
    l.mode == Mode::Shared || l.branch.is_some()
}

/// Other actors' active leases overlapping `l`, for a lease held beside
/// them ([`co_holdable`]).
pub fn co_holders<'a>(state: &'a Coordinator, l: &'a Lease) -> Vec<&'a Lease> {
    if !co_holdable(l) || l.status != Status::Active {
        return Vec::new();
    }
    state
        .holders(&l.scope)
        .filter(|h| h.owner != l.owner)
        .collect()
}

/// A lease's record with the owners it shares its scope with.
pub fn lease_record_in(state: &Coordinator, l: &Lease) -> LeaseRecord {
    let mut owners: Vec<String> = co_holders(state, l)
        .into_iter()
        .map(|h| h.owner.clone())
        .collect();
    owners.sort();
    owners.dedup();
    LeaseRecord {
        shared_with: owners,
        ..lease_record(l)
    }
}

/// The notices for a lease held beside others: `coord.lease_shared` for
/// co-holders on its branch (or every branch), `coord.lease_other_branch`
/// for those on other branches.
pub fn co_hold_notices(state: &Coordinator, l: &Lease) -> Vec<Diagnostic> {
    shared_notice(state, l)
        .into_iter()
        .chain(other_branch_notice(state, l))
        .collect()
}

/// The `coord.lease_other_branch` notice for a lease with co-holders on
/// other branches.
pub fn other_branch_notice(state: &Coordinator, l: &Lease) -> Option<Diagnostic> {
    let others: Vec<&Lease> = co_holders(state, l)
        .into_iter()
        .filter(|h| h.on_other_branch(l.branch.as_deref()))
        .collect();
    if others.is_empty() {
        return None;
    }
    // Their names are data, never prose: other actors chose them.
    Some(
        Diagnostic::warning(
            Code::CoordLeaseOtherBranch,
            format!(
                "your lease {} overlaps {} other holder(s)' on other branches",
                l.id,
                others.len()
            ),
        )
        .at(l.scope.to_string(), None)
        .held_by(others.iter().map(|h| h.owner.clone()))
        .with_hint(
            "this repository scopes path leases by branch; tell them what you change, \
             and expect to merge",
        ),
    )
}

/// The `coord.lease_shared` notice for a shared lease with co-holders on
/// its branch, or on every branch.
pub fn shared_notice(state: &Coordinator, l: &Lease) -> Option<Diagnostic> {
    let others: Vec<&Lease> = co_holders(state, l)
        .into_iter()
        .filter(|h| !h.on_other_branch(l.branch.as_deref()))
        .collect();
    if others.is_empty() {
        return None;
    }
    // Their names are data, never prose: other actors chose them.
    Some(
        Diagnostic::warning(
            Code::CoordLeaseShared,
            format!(
                "your lease {} is shared with {} other holder(s)",
                l.id,
                others.len()
            ),
        )
        .at(l.scope.to_string(), None)
        .held_by(others.iter().map(|h| h.owner.clone()))
        .with_hint("the config shares this path; tell them what you change, and expect to merge"),
    )
}

pub fn entry_name(s: EntryState) -> &'static str {
    match s {
        EntryState::Committed => "committed",
        EntryState::Pending => "pending",
        EntryState::Conflicted => "conflicted",
        EntryState::Abandoned => "abandoned",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChangesetRecord {
    pub id: String,
    pub lease: String,
    pub owner: String,
    pub scope: String,
    /// `sequenced` or `conflicted` while it waits for main.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Changesets that must merge first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Files it changes.
    pub files: Vec<String>,
}

pub fn changeset_record(c: &mdkg_coord::Changeset) -> ChangesetRecord {
    ChangesetRecord {
        id: c.id.to_string(),
        lease: c.lease.to_string(),
        owner: c.owner.clone(),
        scope: c.scope.to_string(),
        state: settlement_name(c.state).into(),
        branch: c.source.as_ref().map(|s| s.branch.clone()),
        commit: c.source.as_ref().map(|s| s.commit.clone()),
        depends_on: c.depends_on.iter().map(ToString::to_string).collect(),
        files: c.changes.keys().map(ToString::to_string).collect(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FileRecord {
    pub path: String,
    /// The coordinator's version: `pending` until it reaches main.
    pub state: String,
    /// The version's content hash; absent for a deletion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Pending versions in `scope` that the worktree doesn't hold. A version is
/// held when its commit is in HEAD's history, so editing after `sync`
/// doesn't make it missing again, or when the file has its exact content.
pub fn missing_versions(
    repo: &Repo,
    state: &Coordinator,
    scope: &Scope,
) -> Result<Vec<FileRecord>, GraphError> {
    let mut out = Vec::new();
    for e in state.expected(scope) {
        if e.state != EntryState::Pending {
            continue;
        }
        // Ref mode: a graph file's version is held when the graph ref has
        // its commit, or the cache its content.
        let graph = repo.mode.as_ref().filter(|m| m.holds(e.leaf.as_str()));
        let in_history = match (&e.source, graph) {
            (Some(s), Some(m)) => {
                mdkg_git::history::is_ancestor_of(&repo.top, &s.commit, &m.graph.name)
                    .unwrap_or(false)
            }
            (Some(s), None) => {
                mdkg_git::history::is_ancestor_of(&repo.top, &s.commit, "HEAD").unwrap_or(false)
            }
            (None, _) => false,
        };
        if in_history {
            continue;
        }
        let have = if graph.is_some() {
            let seam = repo.graph_git();
            let path = seam.disk_spelling(e.leaf.as_str());
            seam.file_digest(&path)
        } else {
            let path = git::disk_spelling(&repo.top, e.leaf.as_str());
            git::file_digest(&repo.top, &path)
        }
        .map_err(git_error)?;
        if have != e.content {
            out.push(FileRecord {
                path: e.leaf.to_string(),
                state: entry_name(e.state).into(),
                content: e.content.clone(),
                branch: e.source.as_ref().map(|s| s.branch.clone()),
                commit: e.source.as_ref().map(|s| s.commit.clone()),
            });
        }
    }
    Ok(out)
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ClaimData {
    pub lease: LeaseRecord,
    /// True when an existing lease of yours was renewed.
    pub renewed: bool,
    /// Unmerged versions in the scope this worktree lacks; run `sync`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync: Vec<FileRecord>,
    /// With several targets: each one's claim, in the order given, one
    /// lease per target (the fields above are the first's). Absent for one
    /// target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claims: Vec<ClaimedTarget>,
}

/// One target's claim in a `claim` of several.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ClaimedTarget {
    /// The target as given.
    pub target: String,
    pub lease: LeaseRecord,
    /// True when an existing lease of yours was renewed.
    pub renewed: bool,
    /// Unmerged versions in the scope this worktree lacks; run `sync`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync: Vec<FileRecord>,
}

pub fn own_lease<'a>(state: &'a Coordinator, actor: &str, scope: &Scope) -> Option<&'a Lease> {
    state.leases().find(|l| {
        l.owner == actor && l.confirmed && l.status == Status::Active && l.scope == *scope
    })
}

/// [`own_lease`] for a checkout on the branch `here` gives (`None`:
/// detached), read only when the actor holds `scope` on more than one
/// branch: the one held there, else the first (Terra #21585 F4).
pub fn own_lease_here<'a>(
    state: &'a Coordinator,
    actor: &str,
    scope: &Scope,
    here: impl FnOnce() -> Option<String>,
) -> Option<&'a Lease> {
    let mine: Vec<&Lease> = state
        .leases()
        .filter(|l| {
            l.owner == actor && l.confirmed && l.status == Status::Active && l.scope == *scope
        })
        .collect();
    if mine.len() < 2 {
        return mine.first().copied();
    }
    let here = here();
    mine.iter()
        .find(|l| l.holds_on(here.as_deref()))
        .or(mine.first())
        .copied()
}

/// The actor's active lease on `scope` or on a folder containing it, so
/// claiming a file inside a folder you hold renews the folder.
pub fn covering_lease<'a>(state: &'a Coordinator, actor: &str, scope: &Scope) -> Option<&'a Lease> {
    covering_lease_where(state, actor, scope, |_| true)
}

/// [`covering_lease`] among the leases `keep` accepts: an actor whose
/// worktree switched branches may hold one lease per branch.
pub fn covering_lease_where<'a>(
    state: &'a Coordinator,
    actor: &str,
    scope: &Scope,
    keep: impl Fn(&Lease) -> bool,
) -> Option<&'a Lease> {
    own_lease(state, actor, scope)
        .filter(|l| keep(l))
        .or_else(|| {
            state.leases().find(|l| {
                // A role or a turn covers only itself: never renewed by a claim
                // of a scope inside it (a node squatting a `role:x/...` folder).
                l.owner == actor
                    && l.confirmed
                    && l.status == Status::Active
                    && l.scope.contains(scope)
                    && !is_role_or_turn(&l.scope)
                    && keep(l)
            })
        })
}

/// How to claim.
#[derive(Debug, Clone, Default)]
pub struct ClaimOptions {
    /// The target is a path you're about to create: read it as a path,
    /// and don't warn that it's missing.
    pub new: bool,
    /// Take an exclusive lease even where the config shares the path.
    pub exclusive: bool,
    /// The target is a canonical scope (relative to the repository's top)
    /// taken in this mode: how a lease authority's host is asked to grant
    /// what a worker resolved.
    pub mode: Option<Mode>,
    /// With `mode`: the node the scope is, by id (always exclusive).
    pub node: Option<String>,
    /// With `mode`: the branch the worker's checkout has, for a
    /// repository that scopes path leases by branch.
    pub branch: Option<String>,
    /// The target is an id or scope this build already resolved (`goal
    /// claim`'s pick, a turn's scope): taken exactly, never as a handle, so
    /// a file named like it can't take its place.
    pub exact: bool,
    /// The session to hold the lease: it then has no TTL, and lasts until
    /// released, which the session's end does.
    pub session: Option<String>,
}

impl ClaimOptions {
    /// Options for a target taken exactly, never as a handle: an id this
    /// build already resolved, or a 0.6.0 alias's id.
    pub fn exact() -> Self {
        ClaimOptions {
            exact: true,
            ..ClaimOptions::default()
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseData {
    pub lease: LeaseRecord,
    /// With several targets: each one's lease, in the order given (`lease`
    /// above is the first's). Absent for one target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub releases: Vec<ReleasedTarget>,
}

/// One target's lease in a `release` of several.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReleasedTarget {
    /// The target as given.
    pub target: String,
    /// The lease, released by this call or already ended before it.
    pub lease: LeaseRecord,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct HoldsData {
    /// Whether the actor holds an active lease covering the scope.
    pub holds: bool,
    /// That lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseRecord>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseManyData {
    /// Leases this run released, each in its own transaction.
    pub released: Vec<LeaseRecord>,
    /// Leases left as they are, each with the reason: `--committed` lists
    /// each path lease of yours it kept (`uncommitted`, `not_committed` or
    /// `unknown`); `--clean` each one past its first quarter it kept
    /// (`uncommitted` or `unknown`); `--all` lists none.
    pub skipped: Vec<KeptLease>,
    /// Leases whose release failed, read back from the store afterwards:
    /// `why: failed` ones are still held (as each record shows), and
    /// `why: uncertain` ones may be held or may have ended (the store
    /// couldn't be read back; the record is as it was before the run).
    /// Running the same command again retries them. A failed release the
    /// store shows ended is listed in `released`.
    pub failed: Vec<KeptLease>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct KeptLease {
    pub lease: LeaseRecord,
    pub why: KeptWhy,
    /// The reason, for people.
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KeptWhy {
    /// The release failed, and the store still holds the lease.
    Failed,
    /// The release failed and the store couldn't be read back: the lease
    /// may still be held, or may have ended. Claim its path again before
    /// editing it.
    Uncertain,
    /// Its paths have uncommitted, staged or ignored changes in this
    /// worktree (or open work git can't see: hidden index entries,
    /// submodules).
    Uncommitted,
    /// No commit of yours in this worktree touched its paths since you
    /// claimed it, claimed it again or renewed it.
    NotCommitted,
    /// Git couldn't say whether its paths are clean or committed.
    Unknown,
}

impl KeptWhy {
    /// The reason, for people, of a lease `release` kept.
    pub fn reason(self) -> &'static str {
        match self {
            KeptWhy::Failed => "the release failed",
            KeptWhy::Uncertain => "the release failed; whether the lease still holds is unknown",
            KeptWhy::Uncommitted => "its paths have uncommitted, staged or ignored changes",
            KeptWhy::NotCommitted => "no commit of yours touched its paths since you claimed it",
            KeptWhy::Unknown => "git couldn't say whether its paths are clean and committed",
        }
    }
}

/// The shapes `release` prints: one lease, or what `--all` did with each
/// of the actor's leases.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ReleaseOutput {
    // Boxed: a lease record is large beside the list shape (serde and
    // the schema see through it).
    One(Box<ReleaseData>),
    Many(ReleaseManyData),
}

/// Which of the actor's leases `release` with no target takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseSelection {
    /// `--all`: every active lease.
    All,
    /// `--clean`: path leases with nothing uncommitted, not just claimed.
    Clean,
    /// `--committed`: path leases with nothing uncommitted that a commit of
    /// the holder's in this worktree touched since the claim.
    Committed,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RenewData {
    /// The actor's active leases, each renewed for another full term.
    pub renewed: Vec<LeaseRecord>,
    /// Leases of the actor's that expired in the last 24 hours and weren't
    /// claimed again: renewing can't revive them, claiming again can.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expired: Vec<LeaseRecord>,
    /// Path leases whose path has no changes in this worktree, past the
    /// first quarter of their term (30 minutes by default): not renewed,
    /// so they lapse at their deadline. Claiming one again keeps it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_renewed: Vec<LeaseRecord>,
    /// Path leases with no changes in this worktree, still in the first
    /// quarter of their term: not renewed, and they keep their time. A
    /// renew once their path has changes extends them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<LeaseRecord>,
}

/// `lease stats`: the window and its figures.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct LeaseStatsData {
    /// The window's start, RFC 3339 UTC; it runs to now.
    pub since: String,
    /// The window's start in milliseconds since the epoch.
    pub since_ms: u64,
    /// Claims granted in the window, every scope.
    pub claims: u64,
    /// Claims refused in the window because another lease held the scope.
    pub conflicts: u64,
    /// Holds that ended in the window (by release, expiry or commit).
    pub holds: DurationStats,
    /// Waits that ended in a grant in the window: from an actor's first
    /// refused claim of a scope since its last grant of it, to its next
    /// grant of it.
    pub waits: DurationStats,
    /// Leases held now.
    pub open: u64,
    /// Each scope with anything in the window, most conflicts first.
    pub scopes: Vec<ScopeLeaseStats>,
    /// Coordinator records this build couldn't read, skipped (a newer
    /// build's). Absent when zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unread: u64,
}

pub fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One scope's figures in `lease stats`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ScopeLeaseStats {
    /// The leased path or folder, as claimed.
    pub scope: String,
    pub claims: u64,
    pub conflicts: u64,
    pub holds: DurationStats,
    pub waits: DurationStats,
    pub open: u64,
}

/// A set of durations in milliseconds. Percentiles are nearest-rank, and
/// zero with no samples.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DurationStats {
    pub count: u64,
    pub total_ms: u64,
    pub median_ms: u64,
    pub p90_ms: u64,
    pub max_ms: u64,
}

impl From<&mdkg_coord_sqlite::lease_stats::Summary> for DurationStats {
    fn from(s: &mdkg_coord_sqlite::lease_stats::Summary) -> Self {
        DurationStats {
            count: s.count,
            total_ms: s.total_ms,
            median_ms: s.median_ms,
            p90_ms: s.p90_ms,
            max_ms: s.max_ms,
        }
    }
}

/// `7d`, `24h` or `90m` as milliseconds.
pub fn window_ms(since: &str) -> Option<u64> {
    let (n, unit) = since.split_at(since.len().checked_sub(1)?);
    let n: u64 = n
        .parse()
        .ok()
        .filter(|_| n.bytes().all(|b| b.is_ascii_digit()))?;
    let unit: u64 = match unit {
        "d" => 86_400_000,
        "h" => 3_600_000,
        "m" => 60_000,
        _ => return None,
    };
    n.checked_mul(unit)
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StatusData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<crate::reach::peer::PeerStatus>,
    /// Who this worktree acts as.
    pub actor: String,
    /// The branch work settles on: in ref mode, the graph ref (as
    /// `graph.ref`). Always present, as the published schema requires.
    pub main: String,
    /// The graph's head: in ref mode the graph ref work settles on and its
    /// tip; in checkout mode `ref` null and the worktree's `HEAD`. Absent
    /// only in checkout mode when `HEAD` names no commit yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<GraphStatus>,
    /// Ref mode: the read-only code base (`mdkg.mainRef`), when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_base: Option<String>,
    /// The coordinator store's own id, as `anchor` names it: stable for the
    /// store's life, across restores of its snapshots, and the same from
    /// every worktree of the repository. Null before anything has created
    /// the store.
    pub store_id: Option<String>,
    /// Active leases, everyone's; `mine` marks the actor's own.
    pub leases: Vec<LeaseRecord>,
    /// The actor's leases (everyone's with `--all`) that expired in the
    /// last 24 hours and weren't claimed again since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expired: Vec<LeaseRecord>,
    /// Changesets not yet on main, in the order they must merge.
    pub queue: Vec<ChangesetRecord>,
    /// Temporary statuses (`review`, `blocked`) recorded with `update`, by
    /// file path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work: Vec<WorkRecord>,
    /// Unacked mail in the actor's mailboxes (its own and the roles it
    /// holds), for the mailboxes that have any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mail: Vec<MailCount>,
    /// Present only when the caller carries a turn mark (`MDKG_RUN_TURN`,
    /// or under `--as-caller-pid` the turn its pid runs in) and no `--as`
    /// names the actor: whether that mark is a live turn of this
    /// repository acting as `actor`. The mark itself
    /// is never shown. Serve refuses callers inside a turn, so it never
    /// carries this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnHere>,
    /// Present only when the graph config wasn't read: run in a graph
    /// checkout that needs repair, whose config can't be trusted. Why, and
    /// the fields left empty instead of read ([`STATUS_UNREAD_FIELDS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_unread: Option<mdkg_session::install::worktree::ConfigUnread>,
}

/// The fields of `status` that need the graph config: the node a leased
/// or marked file is, named from the graph's nodes. Left null when that
/// config isn't read.
pub const STATUS_UNREAD_FIELDS: &[&str] = &["leases[].node", "expired[].node", "work[].node"];

/// `status`'s answer to "is the turn I'm in this repository's?".
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TurnHere {
    /// True only when this repository's turn record for the mark exists, is
    /// locked by its running turn, and names the resolved actor.
    pub here: bool,
}

/// The graph ref, as `status` reports it in ref mode (edd-01a18867).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GraphStatus {
    /// The graph ref's full name; null in checkout mode.
    #[serde(rename = "ref")]
    pub name: Option<String>,
    /// The commit read: the graph ref's tip, or the worktree's `HEAD`.
    pub tip: String,
    /// `mdkg.graph.remote`, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// Graph edits found outside the graph ref, reported and never read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hand_edits: Vec<HandEditRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HandEditRecord {
    /// `checkout`, `branch` or `rescued`.
    pub source: String,
    /// A repository-relative path, a commit, or a rescued folder.
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkRecord {
    pub scope: String,
    /// For a profile C scope (`node:<uuid>`): the node it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeName>,
    pub status: String,
    /// Who set it.
    pub actor: String,
    /// When it was set, RFC 3339 UTC.
    pub since: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MailCount {
    pub mailbox: String,
    pub unacked: u64,
}

/// What a `done` left behind: `actor`'s active path leases (never a role,
/// a turn or a node) after its latest `done` at or after `since_ms`, with
/// that done's time. `None` when there was no such done, or when the actor
/// holds a node: it has taken new work. The hooks' `lease.done` reads it.
pub fn held_after_done<'a>(
    state: &'a Coordinator,
    actor: &str,
    since_ms: u64,
    now: u64,
) -> Option<(u64, Vec<&'a Lease>)> {
    let mine: Vec<&Lease> = state.leases().filter(|l| l.owner == actor).collect();
    let done = mine
        .iter()
        .filter(|l| l.node.is_some() && l.status == Status::Committed)
        .filter_map(|l| l.committed_at)
        .filter(|at| *at >= since_ms)
        .max()?;
    let active = |l: &Lease| l.status == Status::Active && l.deadline > now;
    if mine.iter().any(|l| active(l) && l.node.is_some()) {
        return None;
    }
    let held = mine
        .into_iter()
        .filter(|l| active(l))
        .filter(|l| !is_role_or_turn(&l.scope))
        .collect();
    Some((done, held))
}

/// Whether anyone holds `owner`'s turn (`run:<owner>`) now.
pub fn in_a_turn(state: &Coordinator, owner: &str, now: u64) -> bool {
    state.leases().any(|l| {
        l.confirmed
            && l.status == Status::Active
            && l.deadline > now
            && l.scope
                .as_str()
                .strip_prefix("run:")
                .is_some_and(|name| name.eq_ignore_ascii_case(owner))
    })
}

/// A lease on a path: not a node's, a role's or a turn's. `renew` extends
/// one only while its path has changes in the holder's worktree.
pub fn is_path_lease(l: &Lease) -> bool {
    l.node.is_none() && !is_role_or_turn(&l.scope)
}

/// Whether `l` was claimed, claimed again or renewed in the first quarter
/// of its term (30 minutes of the default 2 hours, #11931): a clean one
/// isn't reported as lapsing then, nor marked idle. The store records no
/// grant time, so it's read from the deadline; renew never extends a
/// clean lease, so renewing can't keep one "just claimed". That reading
/// assumes every lease got the store's default term: a lease granted with
/// another term would have its first quarter misplaced.
pub fn just_claimed(state: &Coordinator, l: &Lease, now: u64) -> bool {
    let ttl = state.ttl();
    l.granted(ttl).saturating_add(ttl / 4) > now
}

/// When `l` was last claimed, claimed again or renewed, read from its
/// deadline as [`just_claimed`] reads it: the store records no grant time.
pub fn granted_at(state: &Coordinator, l: &Lease) -> u64 {
    l.granted(state.ttl())
}

/// Whether an active lease is in the last eighth of its time.
pub fn expiring(state: &Coordinator, l: &Lease, now: u64) -> bool {
    l.session.is_none() && l.deadline.saturating_sub(now) <= state.ttl() / 8
}

/// Leases that expired in the last 24 hours, by `actor` (anyone's when
/// `None`), and that their owner hasn't claimed again since.
pub fn recently_expired<'a>(
    state: &'a Coordinator,
    actor: Option<&str>,
    now: u64,
) -> Vec<&'a Lease> {
    let leases: Vec<&Lease> = state.leases().collect();
    leases
        .iter()
        .enumerate()
        .filter(|(_, l)| {
            l.status == Status::Expired
                && l.confirmed
                && actor.is_none_or(|a| l.owner == a)
                && now.saturating_sub(l.deadline) < EXPIRED_SHOWN_MS
        })
        .filter(|(i, l)| {
            !leases[i + 1..]
                .iter()
                .any(|later| later.owner == l.owner && later.confirmed && later.scope == l.scope)
        })
        .map(|(_, l)| *l)
        .collect()
}

/// The lease statistics' existing wire projection, with its window.
pub fn stats_data(
    stats: &mdkg_coord_sqlite::lease_stats::LeaseStats,
    since_ms: u64,
) -> LeaseStatsData {
    LeaseStatsData {
        since: rfc3339(since_ms),
        since_ms,
        claims: stats.claims,
        conflicts: stats.conflicts,
        holds: (&stats.holds).into(),
        waits: (&stats.waits).into(),
        open: stats.open,
        scopes: stats
            .scopes
            .iter()
            .map(|s| ScopeLeaseStats {
                scope: s.scope.clone(),
                claims: s.claims,
                conflicts: s.conflicts,
                holds: (&s.holds).into(),
                waits: (&s.waits).into(),
                open: s.open,
            })
            .collect(),
        unread: stats.unread,
    }
}
