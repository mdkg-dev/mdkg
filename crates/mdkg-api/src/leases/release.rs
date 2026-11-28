//! Single and batch release through the shared lease engine.

use super::engine::{Pick, ReleaseTarget, is_lease_id};
use super::holds::{branch_flag, branch_option};
use super::paths::owns_worktree;
use super::{
    authority,
    inputs::Inputs,
    model::*,
    repo::{Repo, Target, is_named_scope, refuse_hidden},
};
use crate::shown::shown;
use crate::store::store_error;
use crate::{Call, GraphRef, Report};
use mdkg_coord::{Command, LeaseId, Scope, Status};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReleaseRequest {
    pub target: Option<String>,
    pub more: Vec<String>,
    pub scope: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub all: bool,
    pub clean: bool,
    pub committed: bool,
}

pub(crate) fn release(call: &Call, req: &ReleaseRequest) -> Report<ReleaseOutput> {
    let inputs = match Inputs::of(call) {
        Ok(inputs) => inputs,
        Err(e) => return crate::op::failed(e),
    };
    let mut notices = Vec::new();
    let result = (|| {
        let selectors = [req.all, req.clean, req.committed]
            .into_iter()
            .filter(|v| *v)
            .count();
        if selectors > 1
            || req.target.is_some() && req.scope.is_some()
            || req.branch.is_some() && req.detached
            || req.scope.is_none() && (req.branch.is_some() || req.detached)
            || !req.more.is_empty() && req.target.is_none()
            || selectors > 0
                && (req.target.is_some() || req.scope.is_some() || !req.more.is_empty())
        {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "conflicting release options",
            ));
        }
        let selection = if req.all {
            Some(ReleaseSelection::All)
        } else if req.clean {
            Some(ReleaseSelection::Clean)
        } else if req.committed {
            Some(ReleaseSelection::Committed)
        } else {
            None
        };
        if let Some(selection) = selection {
            return selected(call.root(), &inputs, selection, &mut notices)
                .map(|r| output(r, ReleaseOutput::Many));
        }
        if let Some(scope) = &req.scope {
            let scope = inputs.admission.target("release", scope)?;
            let branch = req.branch.as_deref().or(req.detached.then_some(""));
            return single(
                call.root(),
                &inputs,
                ReleaseTarget::Scope(&scope, branch),
                &mut notices,
            )
            .map(|r| output(r, |d| ReleaseOutput::One(Box::new(d))));
        }
        let target = req.target.as_deref().ok_or_else(|| {
            GraphError::usage(
                Code::UsageInvalidArguments,
                "release needs a target, --all, --clean or --committed",
            )
        })?;
        let target = inputs.admission.target("release", target)?;
        let report = if req.more.is_empty() {
            single(
                call.root(),
                &inputs,
                ReleaseTarget::Named(&target),
                &mut notices,
            )?
        } else {
            let mut targets = vec![target.into_owned()];
            for target in &req.more {
                targets.push(inputs.admission.target("release", target)?.into_owned());
            }
            many(call.root(), &inputs, &targets, &mut notices)?
        };
        Ok(output(report, |d| ReleaseOutput::One(Box::new(d))))
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report.diagnostics.extend(authority::committed_key_warning(
        inputs.files(call.root()),
        &inputs.env,
    ));
    report
}

fn output<T>(report: Report<T>, f: impl FnOnce(T) -> ReleaseOutput) -> Report<ReleaseOutput> {
    Report {
        data: report.data.map(f),
        diagnostics: report.diagnostics,
        failure: report.failure,
        busy: report.busy,
    }
}

/// Local release also used by launcher lifecycle operations.
pub fn local(
    repo: &Repo,
    inputs: &Inputs,
    which: ReleaseTarget<'_>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ReleaseData>, GraphError> {
    let mut store = inputs.store(repo, notices)?;
    super::engine::release_local(
        repo,
        &mut store,
        repo.actor(inputs.actor.clone()),
        inputs.env.session.as_deref(),
        which,
        inputs.clock.now_ms,
        notices,
    )
}

/// What git's post-commit hook gives back (`lease.committed`): the path
/// leases `release --committed` releases, for the actor the worktree at
/// `at`'s root is named after only, since it reads this worktree's own
/// commits. HEAD is the commit just made: it counts after a claim in its
/// second. It runs under the host's write switch, and read-only options
/// release nothing (refused before anything opens). The clock
/// is read once the store is open, so a lease whose deadline passes
/// meanwhile has expired. The scopes released; a lease whose release
/// failed is left to lapse.
pub fn after_commit(
    at: crate::kernel::Library<'_>,
    inputs: &Inputs,
    actor: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<Vec<String>, GraphError> {
    at.writable("lease.committed releases leases")?;
    at.guarded(|graph| {
        let repo = inputs.repo(graph.root())?;
        if !owns_worktree(&repo, actor) {
            return Ok(Vec::new());
        }
        let head = super::paths::head_commit(&repo.top);
        let mut store = inputs.store(&repo, notices)?;
        // The committing process's session releases only its own
        // session's leases (LEASESESSION).
        let report = super::engine::release_all_local_with(
            &repo,
            actor,
            inputs.env.session.as_deref(),
            ReleaseSelection::Committed,
            head,
            &mut store,
            graph.now_ms(),
        )?;
        Ok(report
            .data
            .map(|d| d.released.into_iter().map(|l| l.scope).collect())
            .unwrap_or_default())
    })
}

/// A release handle refuses ambiguity with a lease id for single and batch calls.
fn release_thing(
    repo: &Repo,
    target: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<Option<Target>, GraphError> {
    let thing = match super::engine::release_handle(repo, target, notices) {
        Ok(t) => Some(t),
        Err(e) if e.kind == ErrorKind::Ambiguous => return Err(e),
        Err(_) => None,
    };
    if is_lease_id(target) && thing.is_some() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("`{target}` is both a lease id and a node or file here"),
        )
        .with_hint(format!(
            "release the node or file as `./{target}`, or the lease by its scope"
        )));
    }
    Ok(thing)
}

fn single(
    root: &Path,
    inputs: &Inputs,
    which: ReleaseTarget<'_>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ReleaseData>, GraphError> {
    let repo = inputs.repo(root)?;
    let target = match which {
        ReleaseTarget::Named(t) | ReleaseTarget::Scope(t, _) => t,
    };
    // Its refusals quote the target: never include hidden characters.
    refuse_hidden(target)?;
    if let ReleaseTarget::Scope(_, Some(b)) = which {
        refuse_hidden(b)?;
    }
    // A role or a turn is named alone (`./role:x` is a path): always
    // local, whatever the authority's state.
    if !target.contains('/') && is_named_scope(&Scope::new(target)) {
        return local(&repo, inputs, which, notices);
    }
    let authority = authority::find(&repo, &inputs.env)?;
    let ReleaseTarget::Named(target) = which else {
        // A canonical scope (as a host is asked): through the authority
        // when there is one, with the branch it was asked on.
        let scope = repo.canonical_target(target, None)?.scope;
        let branch = match which {
            ReleaseTarget::Scope(_, Some(b)) => Some(branch_flag(Some(b.to_string()))),
            _ => branch_option(&repo)?,
        };
        return match authority {
            Some(a) if !is_named_scope(&scope) => {
                let mut options = vec![
                    ("--scope", Some(scope.to_string())),
                    ("--as", Some(repo.actor(inputs.actor.clone()))),
                ];
                options.extend(branch);
                a.delegate(&repo.root, "release", &[], &options)
            }
            _ => local(&repo, inputs, which, notices),
        };
    };
    // A lease id, or a node (by any handle claim takes: RC1 audit U1)
    // or a path. A name shaped like a lease id, an authority's
    // `lease-remote-1` included, is read exactly, so no title can
    // shadow it; a handle naming several nodes refuses (exit 7).
    let thing = release_thing(&repo, target, notices)?;
    let looks_like_id = is_lease_id(target) || (target.starts_with("lease-") && thing.is_none());
    let Some(authority) = authority else {
        return local(&repo, inputs, which, notices);
    };
    let actor = repo.actor(inputs.actor.clone());
    if looks_like_id {
        // Ids are numbered by each store: one that names an active
        // lease of yours here, of any kind, is ambiguous with the
        // authority's. Anyone else's, or one that ended, can't be what
        // you meant (releasing it here would change nothing).
        let mut store = inputs.store(&repo, notices)?;
        repo.expire_due(&mut store, inputs.clock.now_ms)?;
        let state = store.coordinator().map_err(store_error)?;
        if let Some(l) = state
            .lease(&LeaseId(target.to_string()))
            .filter(|l| l.owner == actor && l.status == Status::Active)
        {
            let hint = if crate::view::is_role_or_turn(&l.scope) {
                format!(
                    "release a role or a turn by name (`{BIN} release {}`), and the \
                     authority's leases by their paths",
                    l.scope
                )
            } else {
                format!(
                    "release the authority's lease by its path (`{BIN} release <path>`); \
                 this worktree's own lease ends when it expires"
                )
                .to_string()
            };
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                format!(
                    "`{target}` is your lease on {} here ({}), and may also be a lease at \
                     the authority",
                    l.scope,
                    status_name(l.status)
                ),
            )
            .with_hint(hint));
        }
        return authority.delegate(
            &repo.root,
            "release",
            &[target.to_string()],
            &[("--as", Some(actor))],
        );
    }
    let scope = match thing {
        Some(t) => t.scope,
        None => repo.path_target(target)?.scope,
    };
    if is_named_scope(&scope) {
        return local(&repo, inputs, which, notices);
    }
    let mut options = vec![("--scope", Some(scope.to_string())), ("--as", Some(actor))];
    options.extend(branch_option(&repo)?);
    authority.delegate(&repo.root, "release", &[], &options)
}

fn many(
    root: &Path,
    inputs: &Inputs,
    targets: &[String],
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ReleaseData>, GraphError> {
    for t in targets {
        refuse_hidden(t)?;
    }
    let repo = inputs.repo(root)?;
    if !matches!(authority::find(&repo, &inputs.env), Ok(None)) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "with a lease authority configured, release takes one target at a time",
        )
        .with_hint(format!(
            "release each target on its own: `{BIN} release <target>`"
        )));
    }
    let count = targets.len();
    let none_of = |e: GraphError, target: &str| {
        let mut d = *e.diagnostic;
        d.message = format!("{target}: {}", d.message);
        let undo = format!("none of the {count} targets was released");
        d.hint = Some(match d.hint.take() {
            Some(h) => format!("{h}; {undo}"),
            None => undo,
        });
        GraphError::new(e.kind, d)
    };
    let actor = repo.actor(inputs.actor.clone());
    let mut store = inputs.store(&repo, notices)?;
    let now = inputs.clock.now_ms;
    repo.observe(&mut store, now)?;
    let state = store.coordinator().map_err(store_error)?;
    let mut picks = Vec::with_capacity(count);
    for t in targets {
        // The checks `release <target>` makes before it picks: a role or a
        // turn is named alone, anything else may be ambiguous.
        if t.contains('/') || !is_named_scope(&Scope::new(t.as_str())) {
            release_thing(&repo, t, notices).map_err(|e| none_of(e, t))?;
        }
        let pick =
            super::engine::release_pick(&repo, &state, &actor, ReleaseTarget::Named(t), notices)
                .map_err(|e| none_of(e, t))?;
        picks.push((t.as_str(), pick));
    }
    // Each active lease once, in the order given.
    let mut ids: Vec<LeaseId> = Vec::new();
    for (_, p) in &picks {
        if let Pick::Active(l) = p
            && !ids.contains(&l.id)
        {
            ids.push(l.id.clone());
        }
    }
    if let Some((first, rest)) = ids.split_first() {
        let release = |id: &LeaseId| Command::Release {
            owner: actor.clone(),
            lease: id.clone(),
            now,
        };
        let mut rest = rest.iter();
        // Another session's lease refuses them all (LEASESESSION), judged
        // by the locked state before anything is journaled.
        let session = inputs.env.session.as_deref();
        let refused: std::cell::RefCell<Option<(LeaseId, GraphError)>> = Default::default();
        let chain = store.execute_with_chain(
            |c| {
                for id in &ids {
                    if let Some(l) = c.lease(id)
                        && let Err(e) = super::engine::check_session(l, session)
                    {
                        *refused.borrow_mut() = Some((id.clone(), e));
                        return Err(mdkg_coord_sqlite::StoreError::Schema(
                            "held_by_session".into(),
                        ));
                    }
                }
                Ok(release(first))
            },
            |_, last| {
                if last.error().is_some() {
                    None
                } else {
                    rest.next().map(release)
                }
            },
            None,
        );
        let target_of = |id: &LeaseId| {
            picks
                .iter()
                .find(|(_, p)| matches!(p, Pick::Active(l) if l.id == *id))
                .map_or("", |(t, _)| *t)
        };
        if let Some((id, e)) = refused.into_inner() {
            return Err(none_of(e, target_of(&id)));
        }
        let chain = chain.map_err(store_error)?;
        if let Some((i, error)) = chain
            .outcomes
            .iter()
            .enumerate()
            .find_map(|(i, o)| o.error().map(|e| (i, e)))
        {
            return Err(none_of(refusal(error), target_of(&ids[i])));
        }
    }
    let state = store.coordinator().map_err(store_error)?;
    let releases: Vec<ReleasedTarget> = picks
        .into_iter()
        .map(|(target, p)| {
            let (Pick::Active(l) | Pick::Ended(l)) = p;
            let lease = state.lease(&l.id).unwrap_or(&l);
            ReleasedTarget {
                target: target.to_string(),
                lease: lease_record(lease),
            }
        })
        .collect();
    Ok(Report::ok(ReleaseData {
        lease: releases[0].lease.clone(),
        releases,
    }))
}

fn selected(
    root: &Path,
    inputs: &Inputs,
    selection: ReleaseSelection,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ReleaseManyData>, GraphError> {
    let repo = inputs.repo(root)?;
    let actor = repo.actor(inputs.actor.clone());
    if selection == ReleaseSelection::Committed && !owns_worktree(&repo, &actor) {
        return Err(GraphError::usage(Code::UsageInvalidArguments, format!(
            "`release --committed` reads this worktree's commits, so it releases only the leases of the actor this worktree is named after ({}), not {}",
            shown(&repo.folder_actor()), shown(&actor)))
            .with_hint("run it in your own worktree, as yourself"));
    }
    let mut store = inputs.store(&repo, notices)?;
    let mut report = super::engine::release_all_local_with(
        &repo,
        &actor,
        inputs.env.session.as_deref(),
        selection,
        None,
        &mut store,
        inputs.clock.now_ms,
    )?;
    if !matches!(authority::find(&repo, &inputs.env), Ok(None)) {
        report.diagnostics.push(Diagnostic::warning(Code::CoordAuthorityRemote,
            "only this repository's own leases were released; the lease authority still holds yours there")
            .with_hint(format!("release those by path: `{BIN} release <path>`")));
    }
    Ok(report)
}
