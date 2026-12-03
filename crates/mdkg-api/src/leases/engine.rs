//! The claim-state decisions over an already resolved plan. Transaction
//! boundaries and operation framing stay with the existing caller.
use super::cap::{at_lease_cap, lease_cap_error};
use super::model::*;
use super::paths::*;
use super::repo::Repo;
use super::repo::{Target, hidden_characters, is_named_scope, is_path_argument};
use crate::store::store_error;
use mdkg_coord::{
    Command, Coordinator, Error as CoordError, Lease, LeaseId, Mode, Outcome, Scope, Status,
};
use mdkg_coord_sqlite::Store;
use mdkg_format::program::BIN;
use mdkg_format::time::rfc3339;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::Report;
use std::path::Path;

/// A wider claim over your own narrower leases: keep what you hold.
/// Releasing to make room lets another actor take it first, and leaves
/// you holding neither.
pub fn narrower_hint(retry: String) -> String {
    format!(
        "keep claiming the narrower scope; to widen, every lease you hold inside it must go \
         first, and anyone may take them in between: {retry}"
    )
}

/// "Release that, then claim this again", with the commands as typed. A
/// host (a canonical claim) says it without commands: its paths are the
/// repository's, not the worker's graph's.
pub fn retry_hint(
    repo: &Repo,
    held: &Scope,
    canonical: bool,
    target: &str,
    new: bool,
    exclusive: bool,
) -> String {
    if canonical {
        return format!(
            "release your lease on {} first, then claim again",
            crate::shown::shown(held.as_str())
        );
    }
    let mut claim = format!("{BIN} claim");
    if new {
        claim.push_str(" --new");
    }
    if exclusive {
        claim.push_str(" --exclusive");
    }
    format!(
        "release it first (`{BIN} release {}`), then `{claim} {target}`",
        safe_target(repo, held)
    )
}

/// Warnings about the claimed thing itself: missing, or already done.
pub fn claim_notes(
    state: &Coordinator,
    scope: &Scope,
    label: &str,
    target: &str,
    missing: bool,
    node: Option<bool>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if missing {
        diagnostics.push(
            Diagnostic::warning(
                Code::CoordPathMissing,
                format!("{label} doesn't exist in any worktree"),
            )
            .with_hint(format!(
                "check the path; to create it, claim it with `{BIN} claim --new {target}`"
            )),
        );
    }
    if node.is_some_and(|done| done || state.done_mark(scope).is_some()) {
        diagnostics.push(
            Diagnostic::warning(Code::CoordNodeDone, format!("{label} is already done")).with_hint(
                format!("fine for editing its record; otherwise pick other work with `{BIN} next`"),
            ),
        );
    }
    diagnostics
}

pub fn sync_note(count: usize, label: &str, target: &str) -> Diagnostic {
    Diagnostic::warning(
        Code::CoordSyncNeeded,
        format!("{count} file(s) in {label} have unmerged versions this worktree lacks"),
    )
    .with_hint(format!("run `{BIN} sync {target}` before editing"))
}

/// A claim resolved and checked locally, before anything is granted.
#[derive(Debug)]
pub struct Plan<R> {
    pub repo: R,
    pub scope: Scope,
    pub label: String,
    pub missing: bool,
    pub node: Option<bool>,
    pub qid: Option<String>,
    pub node_key: Option<String>,
    pub mode: Mode,
    pub actor: String,
    pub target: String,
    pub new: bool,
    pub exclusive: bool,
    /// A host's claim of a canonical scope (`--mode`): the worker adds the
    /// notes about its own worktree, so none come from here.
    pub canonical: bool,
    /// The branch a branch-scoped path lease holds its scope on.
    pub branch: Option<String>,
    /// The session the lease is held for, with no TTL.
    pub session: Option<String>,
    /// The caller's own session, from the call (`MDKG_SESSION`), never
    /// from the request: what a renewal of a session's lease is judged by
    /// (LEASESESSION). A request may name the session to hold a new
    /// lease, not the session it acts as.
    pub caller_session: Option<String>,
}

/// Refuses a claim whose `command` renews a lease another session than
/// the caller's (`session`, the caller's own: [`Plan::caller_session`])
/// holds (LEASESESSION).
pub fn check_claim_session(
    c: &Coordinator,
    session: Option<&str>,
    command: &Command,
) -> Result<(), GraphError> {
    match command {
        Command::Heartbeat { lease, .. } => {
            c.lease(lease).map_or(Ok(()), |l| check_session(l, session))
        }
        _ => Ok(()),
    }
}

/// A claim's checks against your own leases, over the state its command
/// was built from ([`ClaimChecks::own`]).
pub type OwnChecks<'a> = &'a dyn Fn(&Coordinator) -> Result<(), GraphError>;

/// The checks a claim's command passes before it's journaled, beyond the
/// exclusivity the coordinator holds: the one place for every claim the
/// claim op makes, of one target or many ([`ClaimChecks::of`]), and for
/// `agents up`'s room lease ([`super::supervisor::ROOM`], which says what
/// it leaves out and why). They run inside the claim's store transaction,
/// on the state its command was built from, in this order; the first
/// refusal wins and nothing is journaled.
#[derive(Clone, Copy)]
pub struct ClaimChecks<'a> {
    /// The checks against your own leases, which name the claim as typed
    /// ([`claim_checks`] over its plan); `None` makes none.
    pub own: Option<OwnChecks<'a>>,
    /// The caller's own session: a renewal of a lease another session
    /// holds is refused ([`check_claim_session`]).
    pub session: Option<&'a str>,
    /// The per-actor lease cap: a new lease for an owner already at it is
    /// refused ([`lease_cap_error`]); a renewal is no new lease. `None`
    /// applies none.
    pub cap: Option<mdkg_graph::config::MaxLeases>,
}

impl std::fmt::Debug for ClaimChecks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimChecks")
            .field("own", &self.own.is_some())
            .field("session", &self.session)
            .field("cap", &self.cap)
            .finish()
    }
}

impl<'a> ClaimChecks<'a> {
    /// Every check, for the claim op's `plan` (`own`: [`claim_checks`]
    /// over it) under the graph's committed `cap`.
    pub fn of(
        plan: &'a Plan<impl AsRef<Repo>>,
        own: OwnChecks<'a>,
        cap: mdkg_graph::config::MaxLeases,
    ) -> Self {
        Self {
            own: Some(own),
            session: plan.caller_session.as_deref(),
            cap: Some(cap),
        }
    }

    /// Refuses `command`, built from `c`, when a check does.
    pub fn admit(&self, c: &Coordinator, command: &Command) -> Result<(), GraphError> {
        if let Some(own) = self.own {
            own(c)?;
        }
        check_claim_session(c, self.session, command)?;
        if let (Some(cap), Command::Claim { owner, now, .. }) = (self.cap, command)
            && at_lease_cap(c, owner, *now, cap)
        {
            return Err(lease_cap_error(cap));
        }
        Ok(())
    }
}

/// The checks a claim of `plan` makes against your own leases before
/// anything is granted.
pub fn claim_checks(state: &Coordinator, plan: &Plan<impl AsRef<Repo>>) -> Result<(), GraphError> {
    let Plan {
        repo,
        scope,
        label,
        actor,
        target,
        new,
        exclusive,
        canonical,
        ..
    } = plan;
    let repo = repo.as_ref();
    let (target, new, exclusive, canonical) = (target.as_str(), *new, *exclusive, *canonical);
    // A lease an older build granted on a scope this one refuses
    // isn't renewed by claiming inside it: it lapses.
    if let Some(l) = covering_lease(state, actor, scope)
        && !repo.lease_still_granted(&l.scope)
    {
        return Err(GraphError::conflict(
            Code::CoordLeaseHeld,
            format!(
                "your lease {} covers this, on a scope this build doesn't lease",
                l.id
            ),
        )
        .with_hint(format!(
            "release it (`{BIN} release {}`) or let it lapse, then claim again",
            l.id
        )));
    }
    if let Some(l) = covering_lease(state, actor, scope)
        && exclusive
        && l.mode == Mode::Shared
    {
        return Err(GraphError::conflict(
            Code::CoordLeaseHeld,
            format!(
                "you hold {} on {} shared, so it can't become exclusive",
                l.id, l.scope
            ),
        )
        .with_hint(retry_hint(repo, &l.scope, canonical, target, new, true)));
    }
    // A wider claim over your own narrower lease: refused in every
    // mode, as the coordinator refuses it for exclusive leases.
    if covering_lease(state, actor, scope).is_none()
        && let Some(h) = state
            .holders(scope)
            .find(|l| l.owner == *actor && l.scope != *scope)
    {
        return Err(GraphError::conflict(
            Code::CoordLeaseHeld,
            format!("you hold {} on {}, inside {label}", h.id, h.scope),
        )
        .with_hint(narrower_hint(retry_hint(
            repo, &h.scope, canonical, target, new, exclusive,
        ))));
    }
    Ok(())
}

/// The command that grants `plan` from the current state `c`: a renewal
/// of your lease covering it, or a new claim. A turn is always a claim;
/// a role's is the one renew-or-claim of a role
/// ([`super::supervisor::renew_or_claim`]), which `agents up`'s room
/// lease makes too.
pub fn claim_command(c: &Coordinator, plan: &Plan<impl AsRef<Repo>>, now: u64) -> Command {
    if plan.scope.as_str().starts_with("role:") {
        return super::supervisor::renew_or_claim(c, &plan.actor, &plan.scope, now);
    }
    let turn = plan.scope.as_str().starts_with("run:");
    // The node held under another path, by anyone, isn't renewed
    // by a lease that happens to cover this one:
    // the claim goes to the coordinator, which refuses it.
    let elsewhere = plan
        .node_key
        .as_deref()
        .and_then(|k| c.node_holder(k))
        .is_some_and(|h| h.scope != plan.scope && h.deadline > now);
    // A lease you hold on another branch (your worktree switched) isn't
    // renewed for this one, nor a branch's for a claim on every branch
    // (a detached checkout): the claim asks for its own (Terra #21585 F2).
    let covering = covering_lease_where(c, &plan.actor, &plan.scope, |l| {
        l.holds_on(plan.branch.as_deref())
    })
    .filter(|_| !turn && !elsewhere);
    match covering {
        Some(l) => Command::Heartbeat {
            owner: plan.actor.clone(),
            lease: l.id.clone(),
            now,
        },
        None => Command::Claim {
            owner: plan.actor.clone(),
            scope: plan.scope.clone(),
            mode: plan.mode,
            now,
            request: None,
            node: plan.node_key.clone(),
            branch: plan.branch.clone(),
        },
    }
}

/// The lease a claim of `plan` was granted, and whether it was a renewal,
/// or the refusal as `claim` reports it. `own_turn` is your turn on the
/// scope as the refusing transaction saw it.
pub fn claim_granted(
    state: &Coordinator,
    plan: &Plan<impl AsRef<Repo>>,
    outcome: &Outcome,
    own_turn: Option<&(LeaseId, u64)>,
) -> Result<(Lease, bool), GraphError> {
    let Plan {
        repo,
        scope,
        label,
        qid,
        node_key,
        mode,
        actor,
        target,
        new,
        exclusive,
        canonical,
        branch,
        ..
    } = plan;
    let repo = repo.as_ref();
    let (target, new, exclusive, canonical, mode) =
        (target.as_str(), *new, *exclusive, *canonical, *mode);
    let branch = branch.as_deref();
    let (lease, renewed) = match outcome {
        Outcome::Lease { lease } => (state.lease(lease).cloned(), false),
        Outcome::Deadline { .. } => (
            covering_lease_where(state, actor, scope, |l| l.holds_on(branch)).cloned(),
            true,
        ),
        Outcome::Refused {
            error: CoordError::Held(_),
        } => {
            if let Some((id, deadline)) = own_turn {
                return Err(GraphError::conflict(
                    Code::CoordLeaseHeld,
                    format!(
                        "{actor} already holds the turn {label} until {} ({id})",
                        rfc3339(*deadline)
                    ),
                )
                .with_hint(format!(
                    "a turn isn't re-entrant: if this process holds it, `{BIN} renew` \
                     extends it; otherwise another process acting as {actor} holds it, so \
                     pick other work or wait (release it only if that holder is gone)"
                )));
            }
            // The node held under another path first: a lease covering
            // this path can't explain the refusal then.
            let holder = node_key
                .as_deref()
                .and_then(|k| state.node_holder(k))
                .filter(|h| h.scope != *scope)
                .or_else(|| {
                    state
                        .blockers(scope, mode, branch)
                        .find(|l| l.owner != *actor || l.scope != *scope)
                });
            return Err(match holder {
                // Another session of yours holds it: only that session
                // releases it (LEASESESSION), so no hint to.
                Some(h)
                    if h.owner == *actor
                        && h.held_by_other_session(plan.caller_session.as_deref()) =>
                {
                    held_by_session(h).at(h.scope.to_string(), None)
                }
                Some(h) if h.owner == *actor && !h.scope.overlaps(scope) => GraphError::conflict(
                    Code::CoordLeaseHeld,
                    format!("you hold {label} under another path ({})", h.id),
                )
                .at(h.scope.to_string(), None)
                .with_hint(format!(
                    "release that lease (`{BIN} release {}`), then claim it again",
                    h.id
                )),
                Some(h) if h.owner == *actor => GraphError::conflict(
                    Code::CoordLeaseHeld,
                    format!("you hold {} on {}, inside {label}", h.id, h.scope),
                )
                .with_hint(narrower_hint(retry_hint(
                    repo, &h.scope, canonical, target, new, exclusive,
                ))),
                Some(h) => {
                    // Its holder and scope are data, never prose:
                    // another actor chose them.
                    let mut d = Diagnostic::error(
                        Code::CoordLeaseHeld,
                        format!(
                            "{label} is held by another lease {} ({})",
                            blocking_lease_term(h),
                            h.id
                        ),
                    )
                    .at(h.scope.to_string(), None)
                    .held_by([h.owner.clone()])
                    .with_hint("pick other work, or wait for the lease to end");
                    if let Some(q) = qid {
                        d = d.for_node(q.clone());
                    }
                    GraphError::new(ErrorKind::Conflict, d)
                }
                None => GraphError::conflict(Code::CoordLeaseHeld, format!("{label} is held"))
                    .with_hint("pick other work, or wait for the lease to end"),
            });
        }
        Outcome::Refused { error } => return Err(refusal(error)),
        other => {
            return Err(GraphError::failure(
                Code::CoordStoreFailed,
                format!("unexpected outcome {other:?}"),
            ));
        }
    };
    let lease = lease
        .ok_or_else(|| GraphError::failure(Code::CoordStoreFailed, "the new lease is missing"))?;
    Ok((lease, renewed))
}

/// A scope as a command in a hint names it, if every character is one no
/// shell reads specially; otherwise `<path>` (the path is in the
/// diagnostic's `path`): a file or branch name is anyone's to choose, and
/// a hint may be pasted into a shell.
pub fn safe_target(repo: &Repo, scope: &Scope) -> String {
    let t = repo.target_of(scope);
    if t.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-' | ':'))
    {
        t
    } else {
        "<path>".to_string()
    }
}

/// Grants a planned claim in the local store.
pub fn claim_local(
    plan: &Plan<impl AsRef<Repo>>,
    store: &mut Store,
    now: u64,
) -> Result<Report<ClaimData>, GraphError> {
    plan.repo.as_ref().observe(store, now)?;
    // A turn isn't re-entrant: claiming one you hold is refused, not a
    // renewal, so two launchers acting as one actor never share it
    // (orchestrator, 2026-10-21). The coordinator refuses the second
    // claim inside its transaction; `renew` extends a turn.
    let turn = plan.scope.as_str().starts_with("run:");
    // Your own turn, as the refusing transaction saw it.
    let mut own_turn: Option<(LeaseId, u64)> = None;
    // The checks against your own leases on the state just read too: their
    // refusals come before the cap's read and the transaction's own
    // failures (a busy store), as they always have. `admit` runs them
    // again on the state the transaction writes.
    let own = |c: &Coordinator| claim_checks(c, plan);
    own(&store.coordinator().map_err(store_error)?)?;
    let cap = super::repo::committed_lease_policy(plan.repo.as_ref())?.max_per_actor;
    let checks = ClaimChecks::of(plan, &own, cap);
    let renewing: std::cell::Cell<Option<LeaseId>> = std::cell::Cell::new(None);
    let refused: std::cell::RefCell<Option<GraphError>> = std::cell::RefCell::new(None);
    let build = |c: &Coordinator| {
        if turn {
            own_turn = own_lease(c, &plan.actor, &plan.scope).map(|l| (l.id.clone(), l.deadline));
        }
        let command = claim_command(c, plan, now);
        // Refused before anything is journaled.
        if let Err(e) = checks.admit(c, &command) {
            *refused.borrow_mut() = Some(e);
            // Rolls the transaction back; `refused` says why.
            return Err(mdkg_coord_sqlite::StoreError::Schema("refused".into()));
        }
        if let Command::Heartbeat { lease, .. } = &command {
            renewing.set(Some(lease.clone()));
        }
        Ok(command)
    };
    let outcome = match plan.session.as_deref() {
        None => store.execute_with(build).map_err(store_error),
        Some(session) => {
            let holds = SessionHolds::new(session, &plan.actor);
            let chain = store.execute_with_chain(
                build,
                |c, o| holds.next(c, o, renewing.take()),
                Some(&mut |conn| holds.check(conn)),
            );
            if let Some(e) = refused.borrow_mut().take() {
                return Err(e);
            }
            holds
                .finish(chain.map_err(store_error)?)
                .map(|mut outcomes| outcomes.remove(0))
        }
    };
    if let Some(e) = refused.borrow_mut().take() {
        return Err(e);
    }
    let outcome = outcome?;
    let state = store.coordinator().map_err(store_error)?;
    let (lease, renewed) = claim_granted(&state, plan, &outcome, own_turn.as_ref())?;
    claim_finish(&state, plan, lease, renewed)
}

/// The report of a granted claim of `plan`: the lease, and the notes
/// this worktree adds.
pub fn claim_finish(
    state: &Coordinator,
    plan: &Plan<impl AsRef<Repo>>,
    lease: Lease,
    renewed: bool,
) -> Result<Report<ClaimData>, GraphError> {
    let Plan {
        repo,
        scope,
        label,
        missing,
        node,
        actor,
        target,
        new,
        canonical,
        ..
    } = plan;
    let repo = repo.as_ref();
    let (target, canonical) = (target.as_str(), *canonical);
    // A host leaves the notes about the worktree to the worker.
    let sync = if canonical {
        Vec::new()
    } else {
        missing_versions(repo, state, scope)?
    };
    let mut diagnostics = if canonical {
        Vec::new()
    } else {
        claim_notes(state, scope, label, target, *missing && !*new, *node)
    };
    diagnostics.extend(co_hold_notices(state, &lease));
    // The shared-lease merge advisory (#16942): a co-holder's branch that conflicts with
    // yours under a shared lease, warned at the claim.
    if !canonical {
        let mut changes = Changes::default();
        diagnostics.extend(
            lease_merge_conflicts(repo, actor, state, &lease, &mut changes)
                .iter()
                .map(merge_conflict_notice),
        );
    }
    let mut record = lease_record_in(state, &lease);
    name_store_scopes(repo, [(record.scope.clone().as_str(), &mut record.node)]);
    let mut report = Report::ok(ClaimData {
        lease: record,
        renewed,
        sync: sync.clone(),
        claims: Vec::new(),
    });
    if !sync.is_empty() {
        diagnostics.push(sync_note(sync.len(), label, target));
    }
    if !diagnostics.is_empty() {
        report.diagnostics.extend(diagnostics);
    }
    Ok(report)
}

/// A lease id as the coordinator mints them: `lease-<digits>`, or
/// `lease-~<hex>` offline. Anything else that starts with `lease-` is a
/// node or a file when one by that name is here (`lease-plan`), and
/// otherwise a lease authority's id (whose ids start with `lease-`): name a
/// file not created yet as `./lease-notes.md`.
/// A node or path `release` names: by any handle `claim` takes (RC1 audit
/// U1), except a name shaped like a lease id (`lease-…`, an authority's
/// too), which only an exact id or path matches, so no title or prefix
/// stands in for a lease.
pub fn release_handle(
    repo: &Repo,
    target: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<Target, GraphError> {
    if target.starts_with("lease-") {
        repo.resolve(target)
    } else {
        repo.resolve_handle_target(target, notices)
    }
}

pub fn is_lease_id(target: &str) -> bool {
    match target.strip_prefix("lease-") {
        Some(rest) => match rest.strip_prefix('~') {
            Some(hex) => !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()),
            None => !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()),
        },
        None => false,
    }
}

/// Finds the lease `release` of `which` takes in `state`, without
/// releasing it: [`release_local`] and [`release_many_report`] share it.
pub fn release_pick(
    repo: &Repo,
    state: &Coordinator,
    actor: &str,
    which: ReleaseTarget<'_>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Pick, GraphError> {
    let actor = actor.to_string();
    {
        let target = match which {
            ReleaseTarget::Named(t) | ReleaseTarget::Scope(t, _) => t,
        };
        let mut missing_path = false;
        let lease = if let ReleaseTarget::Scope(scope, asked) = which {
            let resolved = repo.canonical_target(scope, None)?;
            missing_path = is_path_argument(scope) && resolved.missing;
            let scope = resolved.scope;
            if own_lease(state, &actor, &scope).is_none()
                && let Some(l) = ended_lease(state, &actor, &scope)
            {
                return Ok(Pick::Ended(l.clone()));
            }
            own_lease_here(state, &actor, &scope, || asking_branch(repo, asked)).cloned()
        } else if is_lease_id(target) {
            let named = state.lease(&LeaseId(target.to_string())).cloned();
            // Your own lease that has already ended: nothing left to do.
            if let Some(l) = named.as_ref().filter(|l| {
                l.owner == actor
                    && matches!(
                        l.status,
                        Status::Expired | Status::Released | Status::Committed
                    )
            }) {
                return Ok(Pick::Ended(l.clone()));
            }
            named
        } else {
            // A node by any handle claim takes (RC1 audit U1); a path you
            // claimed with `--new` may still not exist, and a top-level one
            // then reads as an unknown node id.
            let scope = match release_handle(repo, target, notices) {
                Ok(t) => {
                    missing_path = is_path_argument(target) && t.missing;
                    t.scope
                }
                Err(e) => match repo.path_target(target) {
                    Ok(t)
                        if state
                            .leases()
                            .any(|l| l.owner == actor && l.scope == t.scope) =>
                    {
                        t.scope
                    }
                    _ => return Err(e),
                },
            };
            if let (None, Some(l)) = (
                own_lease(state, &actor, &scope),
                covering_lease(state, &actor, &scope),
            ) {
                return Err(GraphError::not_found(
                    Code::CoordNoLease,
                    format!("{target} is covered by your lease {} on {}", l.id, l.scope),
                )
                .with_hint(format!(
                    "release the whole lease with `{BIN} release {}`",
                    safe_target(repo, &l.scope)
                )));
            }
            // Your own lease that has already ended: nothing left to do.
            if own_lease(state, &actor, &scope).is_none()
                && let Some(l) = ended_lease(state, &actor, &scope)
            {
                return Ok(Pick::Ended(l.clone()));
            }
            own_lease_here(state, &actor, &scope, || checked_out_branch(&repo.top)).cloned()
        };
        let Some(lease) = lease else {
            return Err(GraphError::not_found(
                Code::CoordNoLease,
                if missing_path {
                    "that target names neither a held path nor a node"
                } else {
                    "you hold no active lease on that"
                },
            )
            .with_hint(format!("see your leases with `{} status`", BIN)));
        };
        Ok(Pick::Active(lease))
    }
}

/// The refusal of a lease another session holds (`coord.held_by_session`).
pub fn held_by_session(lease: &Lease) -> GraphError {
    refusal(&mdkg_coord::Error::HeldBySession(
        lease.session.clone().unwrap_or_default(),
    ))
}

/// Refuses `lease` to a caller in `session` when another session holds
/// it (LEASESESSION): only the holding session renews, releases or
/// settles a session's lease. A caller in no session (a person or a
/// coordinator acting as the actor) keeps the actor's rule.
pub fn check_session(lease: &Lease, session: Option<&str>) -> Result<(), GraphError> {
    if lease.held_by_other_session(session) {
        return Err(held_by_session(lease));
    }
    Ok(())
}

/// The lease a renewal, release or commit acts on.
fn acted_on(command: &Command) -> Option<&LeaseId> {
    match command {
        Command::Heartbeat { lease, .. }
        | Command::Release { lease, .. }
        | Command::Commit { lease, .. } => Some(lease),
        _ => None,
    }
}

/// Runs `command` for a caller in `session`, checked against the lease
/// as the store's write lock holds it ([`check_session`]). A refusal is
/// made before the command reaches the journal, so nothing is recorded
/// and every build replays the journal the same (the commands carry no
/// caller session).
pub fn execute_for_session(
    store: &mut Store,
    command: Command,
    session: Option<&str>,
) -> Result<Outcome, GraphError> {
    let refused: std::cell::RefCell<Option<GraphError>> = std::cell::RefCell::new(None);
    let outcome = store.execute_with(|c| {
        if let Some(l) = acted_on(&command).and_then(|id| c.lease(id))
            && let Err(e) = check_session(l, session)
        {
            *refused.borrow_mut() = Some(e);
            return Err(mdkg_coord_sqlite::StoreError::Schema(
                "held_by_session".into(),
            ));
        }
        Ok(command.clone())
    });
    if let Some(e) = refused.into_inner() {
        return Err(e);
    }
    outcome.map_err(store_error)
}

/// Releases the lease `which` names for `actor`, called in `session`
/// (`MDKG_SESSION`): a lease another session of the actor holds is
/// refused with `coord.held_by_session` (LEASESESSION). A caller in no
/// session keeps the owner's rule alone.
pub fn release_local(
    repo: &Repo,
    store: &mut Store,
    actor: String,
    session: Option<&str>,
    which: ReleaseTarget<'_>,
    now: u64,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ReleaseData>, GraphError> {
    repo.observe(store, now)?;
    let state = store.coordinator().map_err(store_error)?;
    let lease = match release_pick(repo, &state, &actor, which, notices)? {
        Pick::Ended(l) => {
            return Ok(Report::ok(ReleaseData {
                lease: lease_record(&l),
                releases: Vec::new(),
            }));
        }
        Pick::Active(l) => l,
    };
    let outcome = execute_for_session(
        store,
        Command::Release {
            owner: actor.clone(),
            lease: lease.id.clone(),
            now,
        },
        session,
    )?;
    if let Some(error) = outcome.error() {
        return Err(refusal(error));
    }
    let state = store.coordinator().map_err(store_error)?;
    let released = state.lease(&lease.id).unwrap_or(&lease);
    Ok(Report::ok(ReleaseData {
        lease: lease_record(released),
        releases: Vec::new(),
    }))
}

/// Releases `lease` for its holder, because a lease request found its work
/// committed and its paths clean (decided 2026-11-13: a request on a
/// committed, clean lease releases it). It runs inside the request call:
/// nothing polls for it. The journal records an ordinary release of the
/// holder's lease, and its log record names the requester (the process's
/// actor), so the release on someone else's behalf is on the record.
/// Returns the lease as released, or the refusal when the lease ended
/// meanwhile.
pub fn release_on_request(store: &mut Store, lease: &Lease, now: u64) -> Result<Lease, GraphError> {
    let outcome = store
        .execute(&Command::Release {
            owner: lease.owner.clone(),
            lease: lease.id.clone(),
            now,
        })
        .map_err(store_error)?;
    if let Some(error) = outcome.error() {
        return Err(refusal(error));
    }
    let state = store.coordinator().map_err(store_error)?;
    Ok(state.lease(&lease.id).cloned().unwrap_or_else(|| {
        let mut l = lease.clone();
        l.status = Status::Released;
        l
    }))
}

/// The one notice a holder gets when [`release_on_request`] released its
/// lease: who asked and why go in the data part, never in the text.
pub fn released_on_request_parts(
    lease: &Lease,
    requested: &Scope,
    requester: &str,
    reason: &str,
) -> serde_json::Value {
    serde_json::json!([
        {
            "kind": "text",
            "text": format!(
                "Released on request: another actor needed {}, which your lease {} held. \
                 You had committed your work there and left nothing uncommitted, so the \
                 request released it for you. The data part says who and why. Claim it \
                 again (`{BIN} claim <path>`) if you still need it.",
                crate::shown::shown(lease.scope.as_str()),
                lease.id
            ),
        },
        {
            "kind": "data",
            "mediaType": "application/json",
            "data": {
                "kind": "lease_released",
                "lease": lease.id.to_string(),
                "path": lease.scope.to_string(),
                "requested": requested.to_string(),
                "requester": requester,
                "reason": reason,
                "committed": true,
            },
        },
    ])
}

/// What a request did with a committed, clean lease
/// ([`release_committed_on_request`]).
#[derive(Debug)]
pub struct ReleasedOnRequest {
    /// The holder's one notice. A retry of the same request finds it
    /// already sent (`duplicate`) and sends nothing new.
    pub sent: crate::mail::SendData,
    /// The lease as the release left it, or the store's refusal: the
    /// lease ended between the request's read and its release.
    pub released: Result<Lease, GraphError>,
}

/// The notice's message id: one per lease and request (who asked, for
/// what and why), so a request retried after a crash between the notice
/// and the release finds its notice sent and doesn't send it again.
pub fn released_on_request_id(parts: &serde_json::Value, lease: &Lease) -> String {
    let digest = mdkg_coord_sqlite::mail::body_digest(parts)
        .map(|(_, digest, _)| digest)
        .unwrap_or_default();
    let hex: String = digest
        .rsplit(':')
        .next()
        .unwrap_or_default()
        .chars()
        .take(24)
        .collect();
    format!("lease-released:{}:{hex}", lease.id)
}

/// A lease request's release of `lease`, which its holder committed and
/// left clean, for its holder (decided 2026-11-13), from inside the
/// request call. The holder's one notice goes first, in the request's
/// conversation `context`, from `requester`; then the release
/// ([`release_on_request`]). So a notice that can't be sent (a reason too
/// long for a body, a failed mail write) releases nothing, and the request
/// can ask instead; a crash after the notice leaves the lease held, and
/// the request retried sends no second notice (its id is the request's,
/// [`released_on_request_id`]) and releases it then. `config` is the
/// committed configuration the mail's retention comes from.
#[allow(clippy::too_many_arguments)]
pub fn release_committed_on_request(
    store: &mut Store,
    lease: &Lease,
    requested: &Scope,
    requester: &str,
    reason: &str,
    context: &str,
    config: &serde_json::Value,
    now: u64,
) -> Result<ReleasedOnRequest, GraphError> {
    use crate::mail;
    use mdkg_coord_sqlite::ledger::{ExpiryPolicy, SendFlow};
    use mdkg_coord_sqlite::mail::{Outgoing, To};
    use mdkg_session::mail::NOTICE_KIND;
    let parts = released_on_request_parts(lease, requested, requester, reason);
    mail::check_body(&parts)?;
    mail::check_message_id(context)?;
    mail::check_new_mailbox(&lease.owner)?;
    let message_id = released_on_request_id(&parts, lease);
    mail::check_message_id(&message_id)?;
    let to = To::Mailboxes(vec![lease.owner.clone()]);
    mail::refuse_graph_members(store, &to)?;
    let out = Outgoing {
        message_id,
        context_id: Some(context.to_string()),
        kind: NOTICE_KIND.to_string(),
        sender_mailboxes: mail::own_mailboxes(store, requester, now)?,
        sender: requester.to_string(),
        via: None,
        to,
        reference_ids: Vec::new(),
        parts,
        retention: mail::retention(config)?,
        human_hold_days: mail::human_hold_days(config)?,
        now_ms: now,
    };
    let (message, duplicate, _) = store
        .send_flow(
            &out,
            &SendFlow::default(),
            &ExpiryPolicy::default(),
            &mut |_, _| Ok(()),
        )
        .map_err(mail::mail_error)?;
    let sent = mail::SendData {
        message: mail::message_record(&message),
        duplicate,
        round: None,
        superseded: Vec::new(),
    };
    Ok(ReleasedOnRequest {
        sent,
        released: release_on_request(store, lease, now),
    })
}

/// The actor's most recent lease on exactly `scope`, if it has ended
/// (expired, released, or committed by `done`): releasing it again has
/// nothing left to do.
pub fn ended_lease<'a>(state: &'a Coordinator, actor: &str, scope: &Scope) -> Option<&'a Lease> {
    state
        .leases()
        .filter(|l| l.owner == actor && l.confirmed && l.scope == *scope)
        .last()
        .filter(|l| {
            matches!(
                l.status,
                Status::Expired | Status::Released | Status::Committed
            )
        })
}

/// The branch the checkout asking about a lease is on: the `--branch` a
/// lease authority's client named (empty: `--detached`), else `repo`'s own.
pub fn asking_branch(repo: &Repo, asked: Option<&str>) -> Option<String> {
    match asked {
        Some(b) => Some(b).filter(|b| !b.is_empty()).map(str::to_string),
        None => checked_out_branch(&repo.top),
    }
}

/// The branch the worktree at `top` has checked out, without
/// `refs/heads/`: `None` for a detached HEAD, or when git can't say.
pub fn checked_out_branch(top: &Path) -> Option<String> {
    // In-process where it can be (no `git` started), as `git symbolic-ref
    // -q HEAD` answers.
    let name = mdkg_git::symbolic_ref(top, "HEAD").ok()??;
    name.trim()
        .strip_prefix("refs/heads/")
        .filter(|b| !b.is_empty() && !hidden_characters(b))
        .map(str::to_string)
}

/// Releases the leases of `actor` that `selection` picks, with
/// `just_made` the commit a post-commit hook runs for. Called in
/// `session`, it picks none another session of the actor holds
/// (LEASESESSION): those are kept, and a warning names them.
pub fn release_all_local_with(
    repo: &Repo,
    actor: &str,
    session: Option<&str>,
    selection: ReleaseSelection,
    just_made: Option<String>,
    store: &mut Store,
    now: u64,
) -> Result<Report<ReleaseManyData>, GraphError> {
    repo.observe(store, now)?;
    let state = store.coordinator().map_err(store_error)?;
    let mut changes = Changes {
        just_made,
        ..Changes::default()
    };
    let mut skipped = Vec::new();
    // Another session's leases of this actor are that session's to
    // release (LEASESESSION): kept, and named below.
    let theirs: Vec<String> = state
        .leases()
        .filter(|l| {
            l.owner == actor
                && l.confirmed
                && l.status == Status::Active
                && l.held_by_other_session(session)
                && (selection == ReleaseSelection::All || is_path_lease(l))
        })
        .map(|l| format!("{} ({})", crate::shown::shown(l.scope.as_str()), l.id))
        .collect();
    let mine: Vec<Lease> = match selection {
        ReleaseSelection::All => state
            .leases()
            .filter(|l| {
                l.owner == actor && l.status == Status::Active && !l.held_by_other_session(session)
            })
            .cloned()
            .collect(),
        // `--clean`: only path leases renew wouldn't extend (a file lease
        // protects uncommitted edits only, #11980): nothing uncommitted,
        // by the strict test (ignored files, hidden index entries and
        // submodules count as open work, #17070), in this worktree (or
        // the one that has the path), and not claimed in the first
        // quarter of the term. Never a node's, a role's or a turn's; when
        // git can't say, the lease is kept. A path lease kept for its open
        // work, or because git can't say, is listed with the reason, so a
        // stop that releases an agent's clean leases names what it kept.
        ReleaseSelection::Clean => {
            let mut due = Vec::new();
            for l in state.leases().filter(|l| {
                l.owner == actor
                    && l.status == Status::Active
                    && l.confirmed
                    && l.deadline > now
                    && is_path_lease(l)
                    && !l.held_by_other_session(session)
                    && !just_claimed(&state, l, now)
            }) {
                let why = match changes.strictly_clean(&repo.top, l) {
                    Some(true) => {
                        due.push(l.clone());
                        continue;
                    }
                    Some(false) => KeptWhy::Uncommitted,
                    None => KeptWhy::Unknown,
                };
                skipped.push(KeptLease {
                    lease: lease_record_in(&state, l),
                    why,
                    reason: why.reason().to_string(),
                });
            }
            due
        }
        // `--committed`: the holder asks, so
        // there's no first-quarter wait; a lease with no commit since its
        // claim is kept, with the reason.
        ReleaseSelection::Committed => {
            let mut due = Vec::new();
            for l in state.leases().filter(|l| {
                l.owner == actor
                    && l.confirmed
                    && l.status == Status::Active
                    && l.deadline > now
                    && is_path_lease(l)
                    && !is_named_scope(&l.scope)
                    && !l.held_by_other_session(session)
            }) {
                let why = match changes.strictly_clean(&repo.top, l) {
                    Some(false) => Some(KeptWhy::Uncommitted),
                    None => Some(KeptWhy::Unknown),
                    Some(true) => {
                        match changes.committed_since(
                            &repo.top,
                            &l.scope,
                            granted_at(&state, l),
                            now,
                        ) {
                            Some(true) => None,
                            Some(false) => Some(KeptWhy::NotCommitted),
                            None => Some(KeptWhy::Unknown),
                        }
                    }
                };
                match why {
                    None => due.push(l.clone()),
                    Some(why) => skipped.push(KeptLease {
                        lease: lease_record_in(&state, l),
                        why,
                        reason: why.reason().to_string(),
                    }),
                }
            }
            due
        }
    };
    // No `?` from here: a release that landed is always reported.
    let mut released: Vec<LeaseId> = Vec::new();
    let mut errors: Vec<(Lease, GraphError)> = Vec::new();
    for lease in &mine {
        let result = execute_for_session(
            store,
            Command::Release {
                owner: actor.to_string(),
                lease: lease.id.clone(),
                now,
            },
            session,
        )
        .and_then(|outcome| match outcome.error() {
            Some(error) => Err(refusal(error)),
            None => Ok(()),
        });
        match result {
            Ok(()) => released.push(lease.id.clone()),
            Err(e) => errors.push((lease.clone(), e)),
        }
    }
    // Leases as the store now holds them. A store error may come after the
    // write landed (#17077): a failed release the store shows ended is
    // released; one it shows active is held (`failed`); one it can't read
    // back is `uncertain`, reported as it was before the run.
    let after = store.coordinator().ok();
    let mut failed = Vec::new();
    let mut first_error: Option<GraphError> = None;
    for (lease, e) in errors {
        match after.as_ref().and_then(|s| s.lease(&lease.id)) {
            Some(held) if held.status != Status::Active => released.push(lease.id.clone()),
            Some(held) => {
                failed.push(KeptLease {
                    lease: lease_record(held),
                    why: KeptWhy::Failed,
                    reason: e.diagnostic.message.clone(),
                });
                first_error.get_or_insert(e);
            }
            None => {
                failed.push(KeptLease {
                    lease: lease_record(&lease),
                    why: KeptWhy::Uncertain,
                    reason: format!(
                        "the release failed and the store couldn't be read back, so whether \
                         the lease still holds is unknown: {}",
                        e.diagnostic.message
                    ),
                });
                first_error.get_or_insert(e);
            }
        }
    }
    let released = released
        .iter()
        .filter_map(|id| {
            after
                .as_ref()
                .and_then(|s| s.lease(id))
                .or_else(|| mine.iter().find(|l| &l.id == id))
        })
        .map(lease_record)
        .collect();
    let data = ReleaseManyData {
        released,
        skipped,
        failed,
    };
    let kept_for_session = (!theirs.is_empty()).then(|| {
        Diagnostic::warning(
            Code::CoordHeldBySession,
            format!(
                "kept {} lease(s) another session holds: {}",
                theirs.len(),
                theirs.join(", ")
            ),
        )
        .with_hint("only the session holding a lease releases it; its end releases them all")
    });
    let mut report = match first_error {
        None => Report::ok(data),
        Some(e) => {
            let n = data.failed.len();
            Report {
                data: Some(data),
                diagnostics: vec![
                    Diagnostic {
                        message: format!(
                            "{n} lease(s) couldn't be released, the first: {}",
                            e.diagnostic.message
                        ),
                        ..*e.diagnostic
                    }
                    .with_hint("run the same command again to retry them"),
                ],
                failure: Some(e.kind),
                busy: false,
            }
        }
    };
    report.diagnostics.extend(kept_for_session);
    Ok(report)
}

/// Renews `actor`'s leases, called in `session`: none another session of
/// the actor holds is renewed for it (LEASESESSION; such a lease has no
/// term to extend anyway).
pub fn renew_local(
    repo: &Repo,
    store: &mut Store,
    actor: String,
    session: Option<&str>,
    named_only: bool,
    only_turn: Option<&str>,
    now: u64,
) -> Result<Report<RenewData>, GraphError> {
    {
        // Only roles and turns (beside an authority): main doesn't matter.
        if named_only {
            repo.expire_due(store, now)?;
        } else {
            repo.observe(store, now)?;
        }
        let before = store.coordinator().map_err(store_error)?;
        // A file lease protects uncommitted edits only (decided 2026-10-30,
        // #11980; friction items 70 and 75): renew extends a path lease
        // while its path has changes in this worktree (or in the one that
        // has the path). A clean one, committed work included, keeps its
        // time and lapses at its deadline; claiming it again keeps it.
        // When git can't say, the lease is renewed, as before.
        let clean: Vec<LeaseId> = if named_only {
            Vec::new()
        } else {
            let mut changes = Changes::default();
            before
                .leases()
                .filter(|l| l.owner == actor && l.confirmed && l.status == Status::Active)
                // The strict test `release --clean` and status's `clean` use
                // (#17125): ignored drafts, hidden index entries and
                // submodules count as changes, so their lease is renewed.
                .filter(|l| is_path_lease(l) && changes.strictly_clean(&repo.top, l) == Some(true))
                .map(|l| l.id.clone())
                .collect()
        };
        let ids: Vec<LeaseId> = before
            .leases()
            .filter(|l| l.owner == actor && l.confirmed && l.status == Status::Active)
            .filter(|l| !l.held_by_other_session(session))
            .filter(|l| !clean.contains(&l.id))
            .filter(|l| !named_only || is_named_scope(&l.scope))
            .filter(|l| only_turn.is_none_or(|scope| l.scope.as_str() == scope))
            .filter(|l| repo.lease_still_granted(&l.scope))
            .map(|l| l.id.clone())
            .collect();
        for id in &ids {
            let outcome = execute_for_session(
                store,
                Command::Heartbeat {
                    owner: actor.clone(),
                    lease: id.clone(),
                    now,
                },
                session,
            )?;
            if let Some(error) = outcome.error() {
                return Err(refusal(error));
            }
        }
        let state = store.coordinator().map_err(store_error)?;
        let renewed: Vec<LeaseRecord> = ids
            .iter()
            .filter_map(|id| state.lease(id))
            .map(|l| lease_record_in(&state, l))
            .collect();
        let expired: Vec<&Lease> = recently_expired(&state, Some(&actor), now)
            .into_iter()
            .filter(|l| !named_only || is_named_scope(&l.scope))
            .filter(|l| only_turn.is_none_or(|scope| l.scope.as_str() == scope))
            .collect();
        let mut diagnostics: Vec<Diagnostic> = ids
            .iter()
            .filter_map(|id| state.lease(id))
            .flat_map(|l| co_hold_notices(&state, l))
            .collect();
        // Leases an older build granted on scopes this one refuses: not
        // renewed, and said so, by id (their scopes are escaped in `status`).
        let lapsing: Vec<String> = state
            .leases()
            .filter(|l| l.owner == actor && l.confirmed && l.status == Status::Active)
            .filter(|l| !repo.lease_still_granted(&l.scope))
            .map(|l| l.id.to_string())
            .collect();
        if !lapsing.is_empty() {
            diagnostics.push(
                Diagnostic::warning(
                    Code::CoordNotActive,
                    format!(
                        "not renewed, so they'll lapse: {} (scopes this build doesn't lease)",
                        lapsing.join(", ")
                    ),
                )
                .with_hint(
                    "release them to work inside them now; claims inside them are refused until \
                     then, and claim nodes by id",
                ),
            );
        }
        if !expired.is_empty() {
            let scopes: Vec<String> = expired
                .iter()
                .map(|l| crate::shown::shown(l.scope.as_str()))
                .collect();
            diagnostics.push(
                Diagnostic::warning(
                    Code::CoordPastDeadline,
                    format!(
                        "{} lease(s) already expired: {}",
                        scopes.len(),
                        scopes.join(", ")
                    ),
                )
                .with_hint("claim them again to keep working on them"),
            );
        }
        let (kept, not_renewed): (Vec<&Lease>, Vec<&Lease>) = clean
            .iter()
            .filter_map(|id| state.lease(id))
            .partition(|l| just_claimed(&state, l, now));
        let kept: Vec<LeaseRecord> = kept
            .into_iter()
            .map(|l| lease_record_in(&state, l))
            .collect();
        let not_renewed: Vec<LeaseRecord> = not_renewed
            .into_iter()
            .map(|l| lease_record_in(&state, l))
            .collect();
        if !not_renewed.is_empty() {
            diagnostics.push(
                Diagnostic::warning(
                    Code::CoordNotActive,
                    format!(
                        "not renewed, so they'll lapse: {} (no changes in this worktree)",
                        not_renewed
                            .iter()
                            .map(|l| l.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
                .with_hint(format!(
                    "give them up now with `{BIN} release <path>`; to keep one while you edit it, \
                     claim it again"
                )),
            );
        }
        let mut report = Report::ok(RenewData {
            renewed,
            expired: expired.into_iter().map(lease_record).collect(),
            not_renewed,
            kept,
        });
        report.diagnostics.extend(diagnostics);
        Ok(report)
    }
}

/// What to release: a target as a person names it, or a canonical scope
/// (relative to the repository's top) as a lease authority's host is given,
/// with the `--branch` its client's checkout is on (empty: `--detached`).
#[derive(Debug, Clone, Copy)]
pub enum ReleaseTarget<'a> {
    Named(&'a str),
    Scope(&'a str, Option<&'a str>),
}

/// What `release` of one target takes: an active lease to release, or
/// your own lease on it that has already ended (nothing left to do).
#[derive(Debug)]
pub enum Pick {
    Active(Lease),
    Ended(Lease),
}

/// The local holds read over the existing command's store and resolved target.
pub fn holds_local(
    repo: &Repo,
    store: &mut Store,
    target: &Target,
    actor: String,
    detail: bool,
    asked: Option<&str>,
    now: u64,
) -> Result<Report<HoldsData>, GraphError> {
    // A read with store writes forbidden records nothing: what it would
    // observe (a lease due, work landed on main) stays for the next writer,
    // and an expired lease already holds nothing below.
    if !mdkg_coord_sqlite::store_writes_forbidden() {
        repo.observe(store, now)?;
    }
    let state = store.coordinator().map_err(store_error)?;
    let elsewhere = target
        .node_key
        .as_deref()
        .and_then(|k| state.node_holder(k))
        .is_some_and(|h| h.scope != target.scope && h.deadline > now);
    // A lease this build wouldn't grant holds nothing for an edit: it
    // lapses.
    let here = std::cell::OnceCell::new();
    let lease = covering_lease_where(&state, &actor, &target.scope, |l| {
        l.holds_on(here.get_or_init(|| asking_branch(repo, asked)).as_deref())
    })
    .filter(|l| l.deadline > now && !elsewhere && repo.lease_still_granted(&l.scope));
    let mut record = lease.map(|l| {
        if !detail {
            return lease_record_in(&state, l);
        }
        let path = (is_path_lease(l) && !is_named_scope(&l.scope)).then(|| {
            let mut changes = Changes::default();
            let clean = changes.strictly_clean(&repo.top, l);
            PathState {
                clean,
                // As status: no promise where another actor works (#18144).
                committed: clean == Some(true)
                    && owns_worktree(repo, &actor)
                    && changes.committed_since(&repo.top, &l.scope, granted_at(&state, l), now)
                        == Some(true),
            }
        });
        with_path_state(lease_record_in(&state, l), &state, l, path, now)
    });
    if let Some(r) = record.as_mut() {
        let scope = r.scope.clone();
        name_store_scopes(repo, [(scope.as_str(), &mut r.node)]);
    }
    Ok(Report::ok(HoldsData {
        holds: record.is_some(),
        lease: record,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease() -> Lease {
        serde_json::from_value(serde_json::json!({
            "id": "lease-7",
            "owner": "a",
            "scope": "src/lib.rs",
            "base": "",
            "deadline": 1,
            "status": "active",
            "confirmed": true,
            "offline": false,
        }))
        .expect("lease")
    }

    /// A request retried sends its notice under the same id, so the
    /// store finds it sent; another request's notice is a new message.
    #[test]
    fn a_release_notice_s_id_is_its_request_s() {
        let l = lease();
        let scope = Scope::new("src/lib.rs");
        let id = |reason: &str, requester: &str| {
            released_on_request_id(
                &released_on_request_parts(&l, &scope, requester, reason),
                &l,
            )
        };
        assert_eq!(id("one fix", "b"), id("one fix", "b"));
        assert_ne!(id("one fix", "b"), id("another fix", "b"));
        assert_ne!(id("one fix", "b"), id("one fix", "c"));
        assert!(id("one fix", "b").starts_with("lease-released:lease-7:"));
        crate::mail::check_message_id(&id("one fix", "b")).expect("a valid message id");
    }
}

/// Puts the leases a claim granted in a session's hands, inside the
/// claim's transaction: a `Hold` follows each granted command, and the
/// check before commit refuses a session that doesn't exist or has ended,
/// so a lease is never left held by a session that can't release it.
#[derive(Debug)]
pub struct SessionHolds<'a> {
    session: &'a str,
    owner: &'a str,
    /// The last command was a hold: the next outcome is its own.
    held: std::cell::Cell<bool>,
    found: std::cell::Cell<mdkg_coord_sqlite::session::Holdable>,
}

impl<'a> SessionHolds<'a> {
    pub fn new(session: &'a str, owner: &'a str) -> Self {
        Self {
            session,
            owner,
            held: std::cell::Cell::new(false),
            found: std::cell::Cell::new(mdkg_coord_sqlite::session::Holdable::Live),
        }
    }

    /// The hold to run after the claim command whose outcome is `o`
    /// (`renewed`: the lease a renewal extended), or `None` after a hold.
    pub fn next(&self, c: &Coordinator, o: &Outcome, renewed: Option<LeaseId>) -> Option<Command> {
        if self.held.replace(false) {
            return None;
        }
        let lease = match o {
            Outcome::Lease { lease } => c
                .lease(lease)
                .filter(|l| l.status == Status::Active)
                .map(|l| l.id.clone()),
            Outcome::Deadline { .. } => renewed,
            _ => None,
        }?;
        self.held.set(true);
        Some(Command::Hold {
            owner: self.owner.to_string(),
            lease,
            session: self.session.to_string(),
        })
    }

    pub fn check(
        &self,
        conn: &rusqlite::Connection,
    ) -> Result<bool, mdkg_coord_sqlite::StoreError> {
        let found = mdkg_coord_sqlite::session::may_hold(conn, self.session)?;
        self.found.set(found);
        Ok(found == mdkg_coord_sqlite::session::Holdable::Live)
    }

    /// The chain's outcomes, or why the session refused them: a refused
    /// hold is the coordinator's refusal; a refused check, the session's.
    pub fn finish(
        &self,
        chain: mdkg_coord_sqlite::ChainOutcomes,
    ) -> Result<Vec<Outcome>, GraphError> {
        if !chain.checked {
            return Err(session_refusal(self.session, self.found.get()));
        }
        if !chain.recorded
            && let Some(e) = chain.outcomes.iter().skip(1).find_map(Outcome::error)
        {
            return Err(refusal(e));
        }
        Ok(chain.outcomes)
    }
}

/// Why `session` can't hold a lease.
pub fn session_refusal(session: &str, found: mdkg_coord_sqlite::session::Holdable) -> GraphError {
    use mdkg_coord_sqlite::session::Holdable;
    let shown = crate::shown::shown(session);
    match found {
        Holdable::Ended(state) => GraphError::conflict(
            Code::SessionEnded,
            format!("session {shown} is {state}: it can hold no new lease"),
        )
        .with_hint("claim without a session, or in the session that does this work"),
        _ => GraphError::not_found(Code::SessionNotFound, format!("no session {shown}"))
            .with_hint(format!("see the sessions with `{BIN} session list`")),
    }
}
