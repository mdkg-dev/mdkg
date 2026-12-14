//! Whether an actor holds a scope, through the shared lease engine.

use std::path::Path;

use mdkg_coord::{Scope, Status};
use mdkg_coord_sqlite::Store;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Severity};
use mdkg_graph::{GraphError, config};
use mdkg_ops::Clock;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::engine::{asking_branch, checked_out_branch, safe_target};
use super::graph::git;
use super::model::{HoldsData, LeaseRecord, covering_lease_where, lease_record_in};
use super::repo::{committed_lease_policy, is_named_scope, refuse_hidden};
use super::{authority, repo::Repo};
use crate::config::CallerEnv;
use crate::store::{git_error, store_error, store_error_in};
use crate::{Call, GraphRef, Report};

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HoldsRequest {
    pub scope: String,
    pub node: Option<String>,
    pub branch: Option<String>,
    #[serde(default)]
    pub detached: bool,
    pub actor: Option<String>,
}

// The flattened holds wire data with context for its text printer.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(with = "HoldsData")]
pub struct HoldsOutput {
    #[serde(flatten)]
    pub data: HoldsData,
    #[serde(skip)]
    pub scope: String,
    #[serde(skip)]
    pub actor: Option<String>,
    #[serde(skip)]
    pub claim: Option<String>,
}

pub(crate) fn holds(call: &Call, req: &HoldsRequest) -> Report<HoldsOutput> {
    let mut notices = Vec::new();
    let mut claim = None;
    let result = (|| {
        if req.branch.is_some() && req.detached
            || req.actor.is_some() && (req.node.is_some() || req.branch.is_some() || req.detached)
        {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "conflicting holds options",
            ));
        }
        if let Some(actor) = &req.actor {
            return pure(call.root(), actor, &req.scope, call.clock());
        }
        if let Some(branch) = &req.branch {
            refuse_hidden(branch)?;
        }
        refuse_hidden(&req.scope)?;
        let inputs = super::inputs::Inputs::of(call)?;
        let repo = inputs.repo(call.root())?;
        // A claim takes a path from the graph root; holds names its scope
        // from the repository top. The printer needs the translated hint.
        let target = super::engine::safe_target(&repo, &Scope::new(&req.scope));
        let target = match target.strip_prefix("./") {
            Some(rest) if rest.contains('/') && !rest.starts_with('-') => rest.to_owned(),
            _ if target.starts_with('-') => format!("./{target}"),
            _ => target,
        };
        claim = Some(format!(
            "; `{} claim {target}` takes it",
            mdkg_format::program::BIN
        ));
        let mut report = report_with(
            &repo,
            call.actor().unwrap_or_default(),
            req,
            true,
            call.clock(),
            call.env(),
            &mut notices,
            &mut None,
            Some(call),
        )?;
        report
            .diagnostics
            .extend(authority::committed_key_warning(&repo.root, call.env()));
        Ok(report)
    })();
    let mut result = result.unwrap_or_else(crate::op::failed);
    result.diagnostics.extend(notices);
    Report {
        data: result.data.map(|data| HoldsOutput {
            data,
            scope: req.scope.clone(),
            actor: req.actor.clone(),
            claim,
        }),
        diagnostics: result.diagnostics,
        failure: result.failure,
        busy: result.busy,
    }
}

/// [`report`] for an edit hook's check on the graph at `root`: a scope
/// with hidden characters is refused before the repository opens, the
/// actor is the one `inputs` names (else the worktree's), and the clock,
/// `now`, is read once the repository is open.
pub fn check_at(
    root: &Path,
    inputs: &super::inputs::Inputs,
    scope: &str,
    node: Option<&str>,
    now: fn() -> u64,
    notices: &mut Vec<crate::Diagnostic>,
) -> Result<Report<HoldsData>, GraphError> {
    refuse_hidden(scope)?;
    let repo = inputs.repo(root)?;
    let actor = repo.actor(inputs.actor.clone());
    let req = HoldsRequest {
        scope: scope.to_string(),
        node: node.map(str::to_string),
        ..Default::default()
    };
    let clock = Clock {
        now_ms: now(),
        lease_ttl_ms: inputs.clock.lease_ttl_ms,
    };
    report(&repo, &actor, &req, false, clock, &inputs.env, notices)
}

/// The same check for edits and internal callers, with all inputs explicit.
pub fn report(
    repo: &Repo,
    actor: &str,
    req: &HoldsRequest,
    detail: bool,
    clock: Clock,
    env: &CallerEnv,
    notices: &mut Vec<crate::Diagnostic>,
) -> Result<Report<HoldsData>, GraphError> {
    report_with(
        repo, actor, req, detail, clock, env, notices, &mut None, None,
    )
}

#[cfg(test)]
thread_local! {
    /// How many times [`report_with`] opened a store on this thread.
    pub(crate) static STORE_OPENS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The scopes of `scopes` that `inputs`' actor holds no lease on in the
/// repository `repo`, in their order: [`report`]'s check for each, with the
/// coordinator store opened once for them all (the stop audit's lease
/// half; docs/design/checkout-changes.md §1). `now` is read once.
///
/// A folder lease's folder is read in process once under `budget`; one it
/// can't read there is the refusal, never a git listing.
pub(crate) fn unheld(
    repo: &Repo,
    inputs: &super::inputs::Inputs,
    scopes: &[String],
    now: fn() -> u64,
    budget: &mdkg_git::Budget,
) -> Result<Vec<String>, super::checkout::AuditError> {
    let actor = repo.actor(inputs.actor.clone());
    let clock = Clock {
        now_ms: now(),
        lease_ttl_ms: inputs.clock.lease_ttl_ms,
    };
    let (answer, refused) =
        super::repo::folder_memo::run(*budget, || unheld_each(repo, inputs, scopes, &actor, clock));
    if let Some(refused) = refused {
        return Err(super::checkout::AuditError::Refused(refused));
    }
    answer.map_err(super::checkout::AuditError::Lease)
}

/// [`unheld`]'s check of each scope, in one run of folder answers.
fn unheld_each(
    repo: &Repo,
    inputs: &super::inputs::Inputs,
    scopes: &[String],
    actor: &str,
    clock: Clock,
) -> Result<Vec<String>, String> {
    let mut store = None;
    let mut out = Vec::new();
    for scope in scopes {
        let req = HoldsRequest {
            scope: scope.clone(),
            ..Default::default()
        };
        let report = report_with(
            repo,
            actor,
            &req,
            false,
            clock,
            &inputs.env,
            &mut Vec::new(),
            &mut store,
            None,
        )
        .map_err(|e| e.diagnostic.message)?;
        match report.data {
            Some(d) if d.holds => {}
            Some(_) => out.push(scope.clone()),
            None => {
                return Err(report
                    .diagnostics
                    .first()
                    .map_or_else(|| "no answer".to_string(), |d| d.message.clone()));
            }
        }
    }
    Ok(out)
}

/// [`report`] with the coordinator store `store`, opened here the first
/// time a check needs it and kept for the next.
#[allow(
    clippy::too_many_arguments,
    reason = "report's inputs and the kept store"
)]
fn report_with(
    repo: &Repo,
    actor: &str,
    req: &HoldsRequest,
    detail: bool,
    clock: Clock,
    env: &CallerEnv,
    notices: &mut Vec<crate::Diagnostic>,
    store: &mut Option<Store>,
    call: Option<&Call>,
) -> Result<Report<HoldsData>, GraphError> {
    let scope = req.scope.as_str();
    let node = req.node.as_deref();
    let asked = req.branch.as_deref().or(req.detached.then_some(""));
    if let Some(branch) = asked {
        refuse_hidden(branch)?;
    }
    refuse_hidden(scope)?;
    // A bare node id would read as a top-level path and quietly answer no.
    if !scope.contains('/')
        && !repo.top.join(scope).exists()
        && let Ok(t) = repo.resolve(scope)
        && t.node.is_some()
    {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("`{scope}` is a node id; `holds` takes a scope"),
        )
        // The file's path is data (`path`): a node file's name is anyone's.
        .with_hint("name the node's file (in `path`), relative to the repository's top")
        .at(t.scope.to_string(), None));
    }
    // With `--node`, the same checks a claim gets: the
    // node where this graph has it, and nobody holding it elsewhere.
    let target = repo.canonical_target(scope, node)?;
    if !is_named_scope(&target.scope)
        && let Some(authority) = authority::find(repo, env)?
    {
        let mut options = vec![("--as", Some(actor.to_string()))];
        if let Some(q) = &target.qid {
            options.push(("--node", Some(q.clone())));
        }
        match asked {
            Some(b) => options.push(branch_flag(Some(b.to_string()))),
            None => options.extend(branch_option(repo)?),
        }
        let mut report: Report<HoldsData> =
            authority.delegate(&repo.root, "holds", &[target.scope.to_string()], &options)?;
        // A host that can't take `--branch` judged the lease on its own
        // checkout: one it reports held on another branch is checked here.
        if let Some(d) = report.data.as_mut()
            && d.lease
                .as_ref()
                .is_some_and(|l| !held_on_this_branch(repo, asked, l.branch.as_deref()))
        {
            d.holds = false;
            d.lease = None;
        }
        return Ok(report);
    }
    // The public lease check always reads a snapshot. Internal edit and
    // audit checks can still reuse an observing store when writes are allowed.
    if call.is_some() || mdkg_coord_sqlite::store_writes_forbidden() {
        let snapshot = match call {
            Some(call) => {
                call.with_read_only_store(|store| lease_snapshot(store).map_err(store_error))?
            }
            None => {
                let path = git::store_path(&repo.top).map_err(git_error)?;
                Store::with_read_only_snapshot(&path, lease_snapshot)
                    .map_err(|e| store_error_in(e, Some(repo.command_root())))?
            }
        };
        let Some((state, warnings)) = snapshot else {
            return Ok(Report::ok(HoldsData {
                holds: false,
                lease: None,
            }));
        };
        notices.extend(warnings);
        return Ok(super::engine::holds_in(
            repo,
            state,
            &target,
            actor.to_string(),
            detail,
            asked,
            clock.now_ms,
        ));
    }
    let store = match store {
        Some(store) => store,
        None => {
            #[cfg(test)]
            STORE_OPENS.with(|n| n.set(n.get() + 1));
            let opened = repo.store_with_ttl(clock.lease_ttl_ms)?;
            notices.extend(crate::store::upgrade_notices(&opened));
            store.insert(opened)
        }
    };
    let now = clock.now_ms;
    super::engine::holds_local(repo, store, &target, actor.to_string(), detail, asked, now)
}

// A snapshot can retry. Keep only the notices from the accepted read.
fn lease_snapshot(
    store: &mut Store,
) -> Result<(mdkg_coord::Coordinator, Vec<crate::Diagnostic>), mdkg_coord_sqlite::StoreError> {
    Ok((store.coordinator()?, crate::store::upgrade_notices(store)))
}

#[cfg(unix)]
#[test]
fn lease_snapshot_keeps_the_lock_warning_when_the_filesystem_cannot_be_checked() {
    use std::fs;

    let root = std::env::temp_dir().join(format!("holds-{}", mdkg_format::Uuid7::now()));
    let dir = root.join("store");
    let moved = root.join("moved");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("coord.sqlite");
    drop(Store::open(&path, 1_000).unwrap());
    let (_, warnings) = Store::with_read_only_snapshot(&path, |store| {
        assert!(lease_snapshot(store)?.1.is_empty());
        // Keep the snapshot open but make statfs on its path fail with ENOTDIR.
        fs::rename(&dir, &moved).unwrap();
        fs::write(&dir, "").unwrap();
        let read = lease_snapshot(store);
        fs::remove_file(&dir).unwrap();
        fs::rename(&moved, &dir).unwrap();
        read
    })
    .unwrap()
    .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].code, Code::CoordStoreNotLocal);
}

/// A named-scope check reads the existing store without observation or expiry.
pub fn pure(
    root: &Path,
    actor: &str,
    scope: &str,
    clock: Clock,
) -> Result<Report<HoldsData>, GraphError> {
    refuse_hidden(scope)?;
    let asked = Scope::new(scope);
    if !is_named_scope(&asked) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("`holds --actor` asks about a named scope (`run:<name>`, `role:<name>` or a node), not {scope:?}"),
        )
        .with_hint("ask about a path as that actor: `holds <path> --as <actor>`"));
    }
    let actor = actor.trim();
    if actor.is_empty() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "`--actor` names no actor",
        ));
    }
    let repo = Repo::open(root, None, None)?;
    let path = git::store_path(&repo.top).map_err(git_error)?;
    let none = || {
        Report::ok(HoldsData {
            holds: false,
            lease: None,
        })
    };
    // No store yet: nobody holds anything.
    let Some(state) = Store::with_read_only_snapshot(&path, |store| store.coordinator())
        .map_err(|e| store_error_in(e, Some(repo.command_root())))?
    else {
        return Ok(none());
    };
    let now = clock.now_ms;
    let Some(lease) = covering_lease_where(&state, actor, &asked, |l| {
        l.status == Status::Active && l.confirmed
    })
    .filter(|l| l.deadline > now && l.scope == asked) else {
        return Ok(none());
    };
    Ok(Report::ok(HoldsData {
        holds: true,
        lease: Some(lease_record_in(&state, lease)),
    }))
}

fn held_on_this_branch(repo: &Repo, asked: Option<&str>, branch: Option<&str>) -> bool {
    branch.is_none_or(|b| asking_branch(repo, asked).as_deref() == Some(b))
}

pub fn branch_option(repo: &Repo) -> Result<Option<(&'static str, Option<String>)>, GraphError> {
    let policy = committed_lease_policy(repo)?;
    if lease_scope(repo, &policy)? != config::LeaseScope::Branch {
        return Ok(None);
    }
    Ok(Some(branch_flag(Some(
        checked_out_branch(&repo.top).unwrap_or_default(),
    ))))
}

/// The option that passes the branch `asked` on (empty: detached) to a
/// lease authority.
pub fn branch_flag(asked: Option<String>) -> (&'static str, Option<String>) {
    match asked.filter(|b| !b.is_empty()) {
        Some(b) => ("--branch", Some(b)),
        None => ("--detached", None),
    }
}

pub fn lease_scope(
    repo: &Repo,
    policy: &config::LeasePolicy,
) -> Result<config::LeaseScope, GraphError> {
    match mdkg_git::lease_scope(&repo.top) {
        None => Ok(policy.scope),
        Some(name) => config::LeaseScope::named(&name).ok_or_else(|| {
            GraphError::failure(
                Code::ConfigInvalid,
                "git config mdkg.leaseScope must be `repository` or `branch`",
            )
            .with_hint("set it with `git config mdkg.leaseScope branch`, or unset it")
        }),
    }
}

/// The actor's lease on `leaf` (the node `node`, when given) at the lease
/// authority, or `None` when it holds none there. An error when the
/// authority can't be asked or understood.
fn authority_hold(
    repo: &Repo,
    actor: &str,
    leaf: &Scope,
    node: Option<&str>,
    clock: Clock,
    env: &CallerEnv,
    notices: &mut Vec<crate::Diagnostic>,
) -> Result<Option<LeaseRecord>, GraphError> {
    let request = HoldsRequest {
        scope: leaf.to_string(),
        node: node.map(str::to_string),
        ..Default::default()
    };
    let report = report(repo, actor, &request, false, clock, env, notices)?;
    if let (Some(kind), Some(d)) = (
        report.failure,
        report
            .diagnostics
            .iter()
            .find(|d| d.severity == Severity::Error),
    ) {
        return Err(GraphError::new(kind, d.clone()));
    }
    Ok(report.data.and_then(|d| d.lease.filter(|_| d.holds)))
}

/// The actor's exclusive lease on `leaf` at the lease authority, or `None`
/// when it holds none there, or holds it only shared: `format --write`
/// skips such a file where [`require_authority_hold`] refuses. An error
/// when the authority can't be asked or understood.
pub fn authority_exclusive_hold(
    repo: &Repo,
    actor: &str,
    leaf: &Scope,
    node: Option<&str>,
    clock: Clock,
    env: &CallerEnv,
    notices: &mut Vec<crate::Diagnostic>,
) -> Result<Option<LeaseRecord>, GraphError> {
    Ok(
        authority_hold(repo, actor, leaf, node, clock, env, notices)?
            .filter(|l| l.mode == "exclusive"),
    )
}

/// Before `done` or an edit takes a node's local lease: with a lease
/// authority, the actor must hold the node there, exclusively, under the
/// path the authority has it; the edit itself stays local. Fails closed.
/// Returns the authority's lease, when there is one.
pub fn require_authority_hold(
    repo: &Repo,
    actor: &str,
    leaf: &Scope,
    node: Option<&str>,
    clock: Clock,
    env: &CallerEnv,
    notices: &mut Vec<crate::Diagnostic>,
) -> Result<Option<LeaseRecord>, GraphError> {
    if is_named_scope(leaf) || authority::find(repo, env)?.is_none() {
        return Ok(None);
    }
    // Held, and exclusively: a shared lease never covers an edit.
    match authority_hold(repo, actor, leaf, node, clock, env, notices)? {
        Some(l) if l.mode == "exclusive" => return Ok(Some(l)),
        Some(l) => {
            // Paths are data (`path`), and commands in hints name only ids:
            // a file or branch name is anyone's to choose.
            // By path, not the authority's id, which may name another
            // lease here.
            return Err(GraphError::failure(
                Code::CoordAuthorityFailed,
                format!("the lease authority says {actor} holds it only shared"),
            )
            .at(leaf.to_string(), None)
            .with_hint(format!(
                "release it (`{BIN} release {}`), then `{BIN} claim --exclusive {}`",
                safe_target(repo, &Scope::new(l.scope.as_str())),
                claim_ref(repo, node, leaf)
            )));
        }
        None => {}
    }
    Err(GraphError::failure(
        Code::CoordAuthorityFailed,
        format!("the lease authority says {actor} doesn't hold it"),
    )
    .at(leaf.to_string(), None)
    .with_hint(format!(
        "claim it first: `{BIN} claim {}`",
        claim_ref(repo, node, leaf)
    )))
}

/// How a hint names what to claim: the node's id, else the path.
fn claim_ref(repo: &Repo, node: Option<&str>, leaf: &Scope) -> String {
    node.map_or_else(|| safe_target(repo, leaf), crate::records::display_ref)
}
