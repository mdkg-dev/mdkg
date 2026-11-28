//! Leases held by sessions: the ones a session waiting for review gives
//! up, and claiming them back when it resumes.
//!
//! A session waiting for review keeps no lease on a path it has
//! committed and left clean in the lease's own worktree (DECISION 1,
//! 2026-11-16; LEASEPARKSCAN reads only that worktree): someone else may
//! take it meanwhile. Its node leases, and any path with
//! uncommitted work, stay held. On resume each one is claimed again for
//! the session; one someone else took meanwhile gets a lease request
//! (which releases it at once when its holder has committed and left it
//! clean), and the resume waits for it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::engine::checked_out_branch;
use super::inputs::Inputs;
use super::model::{ClaimOptions, granted_at, is_path_lease};
use super::paths::Changes;
use super::repo::is_named_scope;
use crate::store::store_error;
use crate::{Call, GraphRef};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;

/// The leases of `session` a wait for review gives up: path leases
/// committed since they were granted, and clean, in the lease's own
/// worktrees. None when the session names no worktree, or one that isn't
/// a worktree of the leases' repository.
///
/// The session's worktree is the top of the one `cwd` is in, resolved
/// in-process, and only when its git common folder is the repository's
/// (review 2 F4: another repository's commit, or a subfolder's relative
/// index paths, must never free a lease). A lease's own worktrees are the
/// session's, or for a lease held on a branch, every worktree that has
/// that branch checked out (review 1 F1, review 2 F5): it's given up only
/// when it's clean in each of them and committed in one. Only those
/// worktrees are read (LEASEPARKSCAN): judging every worktree of the
/// repository started a `git status` in each on every handoff (about 155
/// in mdkg-next). Finding a branch's worktrees reads only HEADs,
/// in-process. A path a lease's worktree lacks counts as clean there when
/// a commit since the grant deleted it, with no look at another worktree
/// (F2); one no commit touched (a `--new` path not written yet) stays
/// held.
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

/// What `reclaim` did.
#[derive(Debug, Default)]
pub struct Reclaimed {
    /// The scopes claimed again, in scope order.
    pub claimed: Vec<String>,
    /// The scopes someone else holds, each with a lease request sent.
    pub blocked: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Claims every lease `session` gave up while waiting again, for the
/// session and as its owner. A scope someone else holds gets a lease
/// request, and is claimed again at once if the request released it;
/// else it stays parked for the next resume. Running it again converges:
/// a scope already claimed again is a renewal.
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
                "the session that held it resumes after waiting for review",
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
