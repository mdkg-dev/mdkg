//! Leases held by sessions: the ones a session waiting for review gives
//! up, and claiming them back when it resumes.
//!
//! A session waiting for review keeps no lease on a path it has committed and
//! left clean in the lease's own worktree (only that worktree is read):
//! someone else may take it meanwhile. Its node leases, and any path with
//! uncommitted work, stay held. On resume each one is claimed again for the
//! session; one someone else took meanwhile gets a lease request (which
//! releases it at once when its holder has committed and left it clean), and
//! the resume waits for it.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::engine::{
    ClaimChecks, Plan, checked_out_branch, claim_checks, claim_command, claim_granted,
};
use super::inputs::Inputs;
use super::model::{ClaimOptions, granted_at, is_path_lease};
use super::paths::Changes;
use super::repo::{Repo, is_named_scope};
use super::request::{BlockerPrep, PreparedAsk, PreparedCleanRelease, prepare_blocker_actions};
use crate::store::store_error;
use crate::{Call, GraphRef};
use mdkg_coord::{Command, Coordinator, Lease, LeaseId, Outcome, Scope, Status};
use mdkg_coord_sqlite::session::{
    Moved, Parked, ReclaimTxOutcome, TransitionSpec, TransitionTx, TransitionWithError,
    TransitionWithOutcome, VetCommitOutcome,
};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;

/// The leases of `session` a wait for review gives up: path leases
/// committed since they were granted, and clean, in the lease's own
/// worktrees. None when the session names no worktree, or one that isn't
/// a worktree of the leases' repository.
///
/// The session's worktree is the top of the one `cwd` is in, resolved
/// in-process, and only when its git common folder is the repository's
/// (another repository's commit, or a subfolder's relative index paths, must
/// never free a lease). A lease's own worktrees are the session's, or for a
/// lease held on a branch, every worktree that has that branch checked out:
/// it's given up only when it's clean in each of them and committed in one.
/// Only those worktrees are read: judging every worktree of the repository
/// started a `git status` in each on every handoff (about 155 in mdkg-beta).
/// Finding a branch's worktrees reads only HEADs, in-process. A path a
/// lease's worktree lacks counts as clean there when a commit since the grant
/// deleted it, with no look at another worktree; one no commit touched (a
/// `--new` path not written yet) stays held.
pub(crate) fn parkable(
    call: &Call,
    session: &str,
    cwd: Option<&str>,
) -> Result<Vec<String>, GraphError> {
    let Some(cwd) = cwd.map(PathBuf::from).filter(|p| p.is_dir()) else {
        return Ok(Vec::new());
    };
    call.bind_ref_context()?;
    let inputs = Inputs::of(call)?;
    let repo = inputs.repo(call.root())?;
    let (Ok(here), Ok(ours)) = (
        mdkg_git::checked_worktree(&cwd),
        mdkg_git::checked_worktree(&repo.top),
    ) else {
        return Ok(Vec::new());
    };
    let same = |p: &Path| std::fs::canonicalize(p).ok();
    if same(&here.common).is_none() || same(&here.common) != same(&ours.common) {
        return Ok(Vec::new());
    }
    let cwd = here.top;
    let mut notices = Vec::new();
    let mut store = inputs.store(&repo, &mut notices)?;
    let now = inputs.clock.now_ms;
    repo.observe(&mut store, now)?;
    let state = store.coordinator().map_err(store_error)?;
    let mut changes = Changes::default();
    let mut tops: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut out = Vec::new();
    for l in state.session_leases(session) {
        if !is_path_lease(l) || is_named_scope(&l.scope) {
            continue;
        }
        let tops = match l.branch.as_deref() {
            None => vec![cwd.clone()],
            Some(branch) => tops
                .entry(branch.to_string())
                .or_insert_with(|| branch_worktrees(&cwd, &here.common, branch, &mut changes))
                .clone(),
        };
        // A branch no worktree has checked out: nothing to judge it in.
        if tops.is_empty() {
            continue;
        }
        let since = granted_at(&state, l);
        if tops
            .iter()
            .all(|top| changes.strictly_clean_in(top, &l.scope) == Some(true))
            && tops
                .iter()
                .any(|top| changes.committed_since(top, &l.scope, since, now) == Some(true))
        {
            out.push(l.id.0.clone());
        }
    }
    Ok(out)
}

/// Every worktree of `cwd`'s repository (whose common folder is `common`)
/// that has `branch` checked out, by their HEADs alone. When the HEAD
/// files name it once and `cwd` has it, that's `cwd`, with no other
/// worktree opened.
fn branch_worktrees(
    cwd: &Path,
    common: &Path,
    branch: &str,
    changes: &mut Changes,
) -> Vec<PathBuf> {
    let here = checked_out_branch(cwd).as_deref() == Some(branch);
    let full = format!("refs/heads/{branch}");
    let once = mdkg_git::plumbing::checked_out_branches(common)
        .ok()
        .flatten()
        .is_some_and(|all| all.iter().filter(|b| **b == full).count() == 1);
    if here && once {
        return vec![cwd.to_path_buf()];
    }
    let mut found: Vec<PathBuf> = here.then(|| cwd.to_path_buf()).into_iter().collect();
    found.extend(
        changes
            .worktrees(cwd)
            .iter()
            .filter(|wt| wt.as_path() != cwd && checked_out_branch(wt).as_deref() == Some(branch))
            .cloned(),
    );
    found
}

/// What legacy unconditional `reclaim` did.
#[derive(Debug, Default)]
pub(crate) struct Reclaimed {
    /// The scopes claimed again, in scope order.
    pub claimed: Vec<String>,
    /// The scopes someone else holds, each with a lease request sent.
    pub blocked: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Claims every lease `session` gave up while waiting again, for the
/// session and as its owner (legacy unconditional resume path, used when
/// both `expected_from` and `expected_turn` are omitted).
///
/// Each scope that succeeds is committed and its `session_released` row is
/// consumed immediately so another claimant cannot take it while a sibling
/// scope waits on `session.lease_wait`, and a subsequent retry only reclaims
/// and reports the remaining parked scopes. A scope someone else holds gets
/// a lease request, and is claimed again at once if the request released it;
/// else it stays parked for the next resume.
pub(crate) fn reclaim(call: &Call, session: &str) -> Result<Reclaimed, GraphError> {
    call.bind_ref_context()?;
    let inputs = Inputs::of(call)?;
    let mut done = Reclaimed::default();
    let parked = {
        let repo = inputs.repo(call.root())?;
        let store = inputs.store(&repo, &mut done.diagnostics)?;
        store.session_released(session).map_err(store_error)?
    };
    let mut owners: HashMap<String, Inputs> = HashMap::new();
    for p in parked {
        let as_owner = owners.entry(p.owner.clone()).or_insert_with(|| {
            let mut i = inputs.clone();
            i.actor = Some(p.owner.clone());
            i.actor_named = true;
            i
        });
        let opts = ClaimOptions {
            mode: Some(p.mode),
            node: p.node.clone(),
            branch: p.branch.clone(),
            session: Some(session.to_string()),
            exact: true,
            ..ClaimOptions::default()
        };
        let claim = |notices: &mut Vec<Diagnostic>| {
            super::claim::single(call.root(), as_owner, &p.scope, opts.clone(), notices)
        };
        let mut claimed = claim(&mut done.diagnostics);
        if matches!(&claimed, Err(e) if e.code() == Code::CoordLeaseHeld) {
            let request_opts = ClaimOptions {
                session: None,
                ..opts.clone()
            };
            super::request::lease_request_report(
                call.root(),
                as_owner,
                &p.scope,
                &request_opts,
                RECLAIM_REASON,
                &mut done.diagnostics,
            )?;
            claimed = claim(&mut done.diagnostics);
        }
        match claimed {
            Ok(_) => {
                let repo = as_owner.repo(call.root())?;
                let mut store = as_owner.store(&repo, &mut done.diagnostics)?;
                store
                    .session_reclaimed(session, &p.lease)
                    .map_err(store_error)?;
                done.claimed.push(p.scope);
            }
            // Held by another actor, or by another session of this one
            // (whose own end or wait for review frees it; a lease request
            // to the owner itself has no one else to ask): the resume waits.
            Err(e) if matches!(e.code(), Code::CoordLeaseHeld | Code::CoordHeldBySession) => {
                done.blocked.push(p.scope);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Outcome of an atomic reclaiming resume (`session.transition --to starting`).
pub(crate) struct ReclaimedTransition {
    pub moved: Moved,
    pub reclaimed: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
}

struct BlockedScope {
    scope: String,
    requested: Scope,
    requester: String,
    blockers: Vec<Lease>,
}

enum AttemptAbort {
    NeedsReplan,
    Blocked {
        state: Box<Coordinator>,
        blocked_other: Vec<BlockedScope>,
        blocked_same_actor: Vec<String>,
    },
}

enum MailAbort {
    BlockersCleared,
}

const RECLAIM_REASON: &str = "the session that held it resumes after waiting for review";
const MAX_RECLAIM_ATTEMPTS: usize = 8;

fn other_actor_blockers(state: &Coordinator, plan: &Plan<Repo>) -> Vec<Lease> {
    let mut blocking: Vec<Lease> = Vec::new();
    let node_holder = plan.node_key.as_deref().and_then(|k| state.node_holder(k));
    for l in node_holder.into_iter().chain(state.blockers(
        &plan.scope,
        plan.mode,
        plan.branch.as_deref(),
    )) {
        if l.owner != plan.actor && !blocking.iter().any(|b| b.id == l.id) {
            blocking.push(l.clone());
        }
    }
    blocking
}

fn lease_still_active(state: &Coordinator, lease: &Lease) -> bool {
    state.lease(&lease.id).is_some_and(|l| {
        l.status == Status::Active && l.owner == lease.owner && l.scope == lease.scope
    })
}

fn plan_missing(
    call: &Call,
    inputs: &Inputs,
    session: &str,
    parked: Vec<Parked>,
    planned: &mut HashMap<String, (Parked, Plan<Repo>)>,
    owners: &mut HashMap<String, Inputs>,
    notices: &mut Vec<Diagnostic>,
) -> Result<(), GraphError> {
    for p in parked {
        if planned.get(&p.lease).is_some_and(|(old, _)| *old == p) {
            continue;
        }
        let as_owner = owners.entry(p.owner.clone()).or_insert_with(|| {
            let mut i = inputs.clone();
            i.actor = Some(p.owner.clone());
            i.actor_named = true;
            i
        });
        let opts = ClaimOptions {
            mode: Some(p.mode),
            node: p.node.clone(),
            branch: p.branch.clone(),
            session: Some(session.to_string()),
            exact: true,
            ..ClaimOptions::default()
        };
        let plan = super::claim::plan(call.root(), as_owner, &p.scope, &opts, notices)?;
        planned.insert(p.lease.clone(), (p, plan));
    }
    Ok(())
}

fn reclaim_in_tx(
    ttx: &mut TransitionTx<'_, '_>,
    planned: &HashMap<String, (Parked, Plan<Repo>)>,
    pending_clean: &[PreparedCleanRelease],
    cap: mdkg_graph::config::MaxLeases,
    now_ms: u64,
) -> Result<ReclaimTxOutcome<Vec<String>, AttemptAbort>, GraphError> {
    let tx_parked = ttx.parked().map_err(store_error)?;
    if tx_parked.is_empty() {
        return Ok(ReclaimTxOutcome::Proceed(Vec::new()));
    }
    for p in &tx_parked {
        if !planned.get(&p.lease).is_some_and(|(old, _)| old == p) {
            return Ok(ReclaimTxOutcome::Abort(AttemptAbort::NeedsReplan));
        }
    }
    let due: Vec<LeaseId> = ttx
        .coordinator()
        .map_err(store_error)?
        .due(now_ms)
        .map(|l| l.id.clone())
        .collect();
    for lease in due {
        let out = ttx
            .apply_lease(&Command::Expire { lease, now: now_ms })
            .map_err(store_error)?;
        if let Some(err) = out.error() {
            return Err(super::model::refusal(err));
        }
    }
    for rel in pending_clean {
        if !lease_still_active(ttx.coordinator().map_err(store_error)?, &rel.lease) {
            continue;
        }
        if ttx.send_mail(&rel.notice).is_ok() {
            let _ = ttx
                .apply_lease(&Command::Release {
                    owner: rel.lease.owner.clone(),
                    lease: rel.lease.id.clone(),
                    now: now_ms,
                })
                .map_err(store_error)?;
        }
    }

    let session_id = ttx.session().session_id.clone();
    let mut claimed = Vec::with_capacity(tx_parked.len());
    let mut blocked_other = Vec::new();
    let mut blocked_same_actor = Vec::new();

    for p in &tx_parked {
        let Some((_, plan)) = planned.get(&p.lease) else {
            return Ok(ReclaimTxOutcome::Abort(AttemptAbort::NeedsReplan));
        };
        let command = {
            let state = ttx.coordinator().map_err(store_error)?;
            let command = claim_command(state, plan, now_ms);
            let own = |c: &Coordinator| claim_checks(c, plan);
            match ClaimChecks::of(plan, &own, cap).admit(state, &command) {
                Ok(()) => command,
                Err(e) if e.code() == Code::CoordHeldBySession => {
                    blocked_same_actor.push(p.scope.clone());
                    continue;
                }
                Err(e) if e.code() == Code::CoordLeaseHeld => {
                    let blockers = other_actor_blockers(state, plan);
                    if blockers.is_empty() {
                        blocked_same_actor.push(p.scope.clone());
                    } else {
                        blocked_other.push(BlockedScope {
                            scope: p.scope.clone(),
                            requested: plan.scope.clone(),
                            requester: plan.actor.clone(),
                            blockers,
                        });
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
        };

        let outcome = ttx.apply_lease(&command).map_err(store_error)?;
        if outcome.error().is_some() {
            let state = ttx.coordinator().map_err(store_error)?;
            match claim_granted(state, plan, &outcome, None) {
                Err(e) if e.code() == Code::CoordLeaseHeld => {
                    let blockers = other_actor_blockers(state, plan);
                    if blockers.is_empty() {
                        blocked_same_actor.push(p.scope.clone());
                    } else {
                        blocked_other.push(BlockedScope {
                            scope: p.scope.clone(),
                            requested: plan.scope.clone(),
                            requester: plan.actor.clone(),
                            blockers,
                        });
                    }
                    continue;
                }
                Err(e) if e.code() == Code::CoordHeldBySession => {
                    blocked_same_actor.push(p.scope.clone());
                    continue;
                }
                Err(e) => return Err(e),
                Ok(_) => {
                    return Err(GraphError::failure(
                        Code::CoordStoreFailed,
                        format!("unexpected refusal outcome for {}", p.scope),
                    ));
                }
            }
        }

        let lease_id = match (&command, &outcome) {
            (_, Outcome::Lease { lease }) => lease.clone(),
            (Command::Heartbeat { lease, .. }, Outcome::Deadline { .. }) => lease.clone(),
            _ => {
                return Err(GraphError::failure(
                    Code::CoordStoreFailed,
                    format!("unexpected lease outcome for {}", p.scope),
                ));
            }
        };
        let hold = ttx
            .apply_lease(&Command::Hold {
                owner: plan.actor.clone(),
                lease: lease_id,
                session: session_id.clone(),
            })
            .map_err(store_error)?;
        if let Some(err) = hold.error() {
            return Err(super::model::refusal(err));
        }
        ttx.delete_parked(&p.lease).map_err(store_error)?;
        claimed.push(p.scope.clone());
    }

    if blocked_other.is_empty() && blocked_same_actor.is_empty() {
        Ok(ReclaimTxOutcome::Proceed(claimed))
    } else {
        let state = Box::new(ttx.coordinator().map_err(store_error)?.clone());
        Ok(ReclaimTxOutcome::Abort(AttemptAbort::Blocked {
            state,
            blocked_other,
            blocked_same_actor,
        }))
    }
}

fn send_blocked_mail_in_tx(
    ttx: &mut TransitionTx<'_, '_>,
    clean_releases: &[PreparedCleanRelease],
    asks: &[PreparedAsk],
    has_same_actor_blocker: bool,
    now_ms: u64,
) -> Result<ReclaimTxOutcome<(), MailAbort>, GraphError> {
    let any_active_ask = {
        let state = ttx.coordinator().map_err(store_error)?;
        asks.iter().any(|a| lease_still_active(state, &a.lease))
    };
    if !any_active_ask && !has_same_actor_blocker {
        return Ok(ReclaimTxOutcome::Abort(MailAbort::BlockersCleared));
    }
    for rel in clean_releases {
        if lease_still_active(ttx.coordinator().map_err(store_error)?, &rel.lease)
            && ttx.send_mail(&rel.notice).is_ok()
        {
            let _ = ttx
                .apply_lease(&Command::Release {
                    owner: rel.lease.owner.clone(),
                    lease: rel.lease.id.clone(),
                    now: now_ms,
                })
                .map_err(store_error)?;
        }
    }
    for ask in asks {
        if !lease_still_active(ttx.coordinator().map_err(store_error)?, &ask.lease) {
            continue;
        }
        ttx.send_mail(&ask.question)
            .map_err(crate::mail::mail_error)?;
        if let Some(copy) = &ask.copy {
            let _ = ttx.send_mail(copy);
        }
    }
    Ok(ReclaimTxOutcome::Proceed(()))
}

/// Atomically reclaims every lease `spec.session_id` parked while waiting,
/// removes its `session_released` rows, and commits the move to `starting` in
/// one SQLite `IMMEDIATE` transaction fenced by `vet()`.
///
/// If the session's state, turn, or incarnation no longer matches when the
/// write lock is acquired, nothing is written: no lease claim/hold/release, no
/// `session_released` deletion, and no lease-request mail.
pub(crate) fn transition_reclaiming(
    call: &Call,
    actor: &str,
    inc: Option<u64>,
    spec: &TransitionSpec,
    now_ms: u64,
) -> Result<ReclaimedTransition, GraphError> {
    call.bind_ref_context()?;
    let inputs = Inputs::of(call)?;
    let repo = inputs.repo(call.root())?;
    if super::authority::find(&repo, &inputs.env)?.is_some() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "a lease held by a session is claimed in this repository's own store, \
             and this one grants leases through a lease authority",
        )
        .with_hint("claim without a session (unset MDKG_SESSION) to take a lease with a TTL"));
    }

    let mut diagnostics = Vec::new();
    let mut store = inputs.store(&repo, &mut diagnostics)?;
    let cap = super::repo::committed_lease_policy(&repo)?.max_per_actor;
    let mut owners: HashMap<String, Inputs> = HashMap::new();
    let mut planned: HashMap<String, (Parked, Plan<Repo>)> = HashMap::new();
    let mut pending_clean: Vec<PreparedCleanRelease> = Vec::new();
    let mut tried_clean_ids: BTreeSet<LeaseId> = BTreeSet::new();

    for _attempt in 0..MAX_RECLAIM_ATTEMPTS {
        let parked = store
            .session_released(&spec.session_id)
            .map_err(store_error)?;
        plan_missing(
            call,
            &inputs,
            &spec.session_id,
            parked,
            &mut planned,
            &mut owners,
            &mut diagnostics,
        )?;
        #[cfg(test)]
        if _attempt == 0 {
            test_hooks::fire(&test_hooks::AFTER_PREFLIGHT);
        }

        let res = store.session_transition_with(actor, inc, spec, now_ms, |ttx| {
            reclaim_in_tx(ttx, &planned, &pending_clean, cap, now_ms)
        });
        match res {
            Err(TransitionWithError::Session(e)) => return Err(crate::session::session_error(e)),
            Err(TransitionWithError::Hook(e)) => return Err(e),
            Ok(TransitionWithOutcome::Moved(moved, reclaimed)) => {
                return Ok(ReclaimedTransition {
                    moved: *moved,
                    reclaimed: reclaimed.unwrap_or_default(),
                    diagnostics,
                });
            }
            Ok(TransitionWithOutcome::Aborted(AttemptAbort::NeedsReplan)) => {
                pending_clean.clear();
            }
            Ok(TransitionWithOutcome::Aborted(AttemptAbort::Blocked {
                state,
                blocked_other,
                mut blocked_same_actor,
            })) => {
                if blocked_other.is_empty() {
                    blocked_same_actor.sort();
                    blocked_same_actor.dedup();
                    return Err(crate::session::lease_wait(
                        &spec.session_id,
                        &blocked_same_actor,
                    ));
                }
                let mut clean_releases = Vec::new();
                let mut asks = Vec::new();
                let mut seen_clean: BTreeSet<(LeaseId, String)> = BTreeSet::new();
                let mut seen_ask: BTreeSet<(LeaseId, String)> = BTreeSet::new();
                let mut ask_scopes = Vec::new();
                let mut grace = 0u32;

                for group in &blocked_other {
                    let prep = BlockerPrep {
                        repo: &repo,
                        store: &store,
                        state: &state,
                        requested: &group.requested,
                        requester: &group.requester,
                        reason: RECLAIM_REASON,
                        now: now_ms,
                    };
                    let prepared = prepare_blocker_actions(&prep, &group.blockers)?;
                    grace = grace.max(prepared.ack_grace_days);
                    diagnostics.extend(prepared.diagnostics);
                    if !prepared.asks.is_empty() {
                        ask_scopes.push(group.scope.clone());
                    }
                    for rel in prepared.clean_releases {
                        if seen_clean.insert((rel.lease.id.clone(), group.requester.clone())) {
                            clean_releases.push(rel);
                        }
                    }
                    for ask in prepared.asks {
                        if seen_ask.insert((ask.lease.id.clone(), group.requester.clone())) {
                            asks.push(ask);
                        }
                    }
                }
                store.set_ack_grace_days(grace);

                let has_new_clean = clean_releases
                    .iter()
                    .any(|rel| !tried_clean_ids.contains(&rel.lease.id));
                if blocked_same_actor.is_empty()
                    && asks.is_empty()
                    && !clean_releases.is_empty()
                    && has_new_clean
                {
                    for rel in &clean_releases {
                        tried_clean_ids.insert(rel.lease.id.clone());
                    }
                    pending_clean = clean_releases;
                    #[cfg(test)]
                    test_hooks::fire(&test_hooks::BEFORE_CLEAN_RELEASE);
                    continue;
                }

                #[cfg(test)]
                test_hooks::fire(&test_hooks::BEFORE_BLOCKED_MAIL);

                let mail_res = store.session_vet_and_commit(actor, inc, spec, |ttx| {
                    send_blocked_mail_in_tx(
                        ttx,
                        &clean_releases,
                        &asks,
                        !blocked_same_actor.is_empty(),
                        now_ms,
                    )
                });
                match mail_res {
                    Err(TransitionWithError::Session(e)) => {
                        return Err(crate::session::session_error(e));
                    }
                    Err(TransitionWithError::Hook(e)) => return Err(e),
                    Ok(VetCommitOutcome::Replayed(moved)) => {
                        return Ok(ReclaimedTransition {
                            moved: *moved,
                            reclaimed: Vec::new(),
                            diagnostics,
                        });
                    }
                    Ok(VetCommitOutcome::Aborted(MailAbort::BlockersCleared)) => {
                        pending_clean.clear();
                    }
                    Ok(VetCommitOutcome::Committed(())) => {
                        let mut blocked: Vec<String> = blocked_same_actor;
                        blocked.extend(ask_scopes);
                        if blocked.is_empty() {
                            blocked.extend(blocked_other.into_iter().map(|g| g.scope));
                        }
                        blocked.sort();
                        blocked.dedup();
                        return Err(crate::session::lease_wait(&spec.session_id, &blocked));
                    }
                }
            }
        }
    }

    Err(GraphError::conflict(
        Code::CoordStoreFailed,
        format!(
            "session {} couldn't settle its parked leases after {MAX_RECLAIM_ATTEMPTS} attempts",
            crate::shown::shown(&spec.session_id)
        ),
    ))
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        pub(crate) static AFTER_PREFLIGHT: RefCell<Option<Hook>> = RefCell::new(None);
        pub(crate) static BEFORE_CLEAN_RELEASE: RefCell<Option<Hook>> = RefCell::new(None);
        pub(crate) static BEFORE_BLOCKED_MAIL: RefCell<Option<Hook>> = RefCell::new(None);
    }

    pub(crate) fn fire(slot: &'static std::thread::LocalKey<RefCell<Option<Hook>>>) {
        if let Some(hook) = slot.with(|cell| cell.borrow_mut().take()) {
            hook();
        }
    }
}
