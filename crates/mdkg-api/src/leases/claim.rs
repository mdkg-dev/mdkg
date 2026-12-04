//! Claim planning and atomic grants, shared by every interface.

use mdkg_coord::{Command, Coordinator, LeaseId, Mode};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError, config, index};
use serde::Deserialize;
use std::path::Path;

use super::engine::{
    ClaimChecks, checked_out_branch, claim_checks, claim_command, claim_granted, claim_notes,
    sync_note,
};
use super::repo::{
    Repo, Target, aliases_named, check_scope_text, committed_lease_policy, is_named_scope,
    refuse_ambiguous, refuse_hidden,
};
use super::{authority, inputs::Inputs, model::*};
use crate::store::store_error;
use crate::{Call, GraphRef, Report};

type Plan = super::engine::Plan<Repo>;

/// Recognize the two pieces of placeholder text in the bundled task.
pub(crate) fn has_template_body(body: &str) -> bool {
    static MARKERS: std::sync::LazyLock<[&str; 2]> = std::sync::LazyLock::new(|| {
        let template = mdkg_graph::bundled::BUNDLED_DEFAULT
            .iter()
            .find(|(kind, _)| *kind == "task")
            .expect("bundled task")
            .1;
        let overview = template
            .split_once("# Overview\n")
            .and_then(|(_, section)| section.lines().find(|line| !line.trim().is_empty()))
            .expect("bundled task overview");
        let example = template
            .lines()
            .find(|line| line.starts_with("- R1: "))
            .expect("bundled task requirement example");
        [overview.trim(), example.trim()]
    });
    body.lines().any(|line| MARKERS.contains(&line.trim()))
}

pub(crate) fn template_body_error() -> GraphError {
    GraphError::conflict(
        Code::ClaimTemplateBody,
        "the node still contains placeholders from the bundled task template",
    )
    .with_hint("replace the placeholder Overview and Requirements before claiming the node")
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRequest {
    pub target: String,
    #[serde(default)]
    pub more: Vec<String>,
    #[serde(default)]
    pub new: bool,
    #[serde(default)]
    pub exclusive: bool,
    pub mode: Option<String>,
    pub node: Option<String>,
    pub branch: Option<String>,
    /// The session to hold the lease, with no TTL while it lives.
    #[serde(default)]
    pub session: Option<String>,
    #[serde(skip)]
    pub exact: bool,
}

pub(crate) fn claim(call: &Call, req: &ClaimRequest) -> Report<ClaimData> {
    let inputs = match Inputs::of(call) {
        Ok(inputs) => inputs,
        Err(e) => return crate::op::failed(e),
    };
    let mut notices = Vec::new();
    let result = (|| {
        for target in std::iter::once(&req.target).chain(&req.more) {
            inputs.admission.target("claim", target)?;
        }
        if req.new && req.mode.is_some()
            || req.node.is_some() && req.mode.is_none()
            || req.branch.is_some() && (req.mode.is_none() || req.node.is_some())
        {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "conflicting claim options",
            ));
        }
        let opts = ClaimOptions {
            new: req.new,
            exclusive: req.exclusive,
            mode: match req.mode.as_deref() {
                None => None,
                Some("exclusive") => Some(Mode::Exclusive),
                Some("shared") => Some(Mode::Shared),
                Some(_) => {
                    return Err(GraphError::usage(
                        Code::UsageInvalidArguments,
                        "--mode takes exclusive or shared",
                    ));
                }
            },
            node: req.node.clone(),
            branch: req.branch.clone(),
            exact: req.exact,
            session: req.session.clone(),
        };
        if req.more.is_empty() {
            single(call.root(), &inputs, &req.target, opts, &mut notices)
        } else {
            let targets = std::iter::once(req.target.clone())
                .chain(req.more.iter().cloned())
                .collect::<Vec<_>>();
            many(call.root(), &inputs, &targets, &opts, &mut notices)
        }
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report.diagnostics.extend(authority::committed_key_warning(
        inputs.files(call.root()),
        &inputs.env,
    ));
    report
}

fn claim_local(
    inputs: &Inputs,
    plan: Plan,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ClaimData>, GraphError> {
    let mut store = inputs.store(&plan.repo, notices)?;
    super::engine::claim_local(&plan, &mut store, inputs.clock.now_ms)
}

pub fn single(
    root: &Path,
    inputs: &Inputs,
    target: &str,
    opts: ClaimOptions,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ClaimData>, GraphError> {
    let plan = plan(root, inputs, target, &opts, notices)?;
    claim_planned(inputs, plan, notices)
}

/// [`single`] for an exact claim a caller needs to hold (a launcher's
/// turn) at `at`'s root, under the host's write switch: read-only options
/// are refused before anything opens or any authority is asked;
/// an authority's refusal, which its report carries, fails the call as a
/// local one would; and a committed lease-authority key's warning joins
/// the report's diagnostics.
pub fn required(
    at: crate::kernel::Library<'_>,
    inputs: &Inputs,
    target: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ClaimData>, GraphError> {
    at.writable("a claim writes a lease")?;
    at.guarded(|graph| {
        let root = graph.root();
        let mut report = single(root, inputs, target, ClaimOptions::exact(), notices)?;
        report
            .diagnostics
            .extend(authority::committed_key_warning(root, &inputs.env));
        match (
            report.failure,
            report
                .diagnostics
                .iter()
                .find(|d| d.severity == mdkg_format::Severity::Error),
        ) {
            (Some(kind), Some(d)) => Err(GraphError::new(kind, d.clone())),
            _ => Ok(report),
        }
    })
}

/// Claims what [`plan`] resolved, through the lease authority when
/// one is configured, else in the local store.
fn claim_planned(
    inputs: &Inputs,
    plan: Plan,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ClaimData>, GraphError> {
    // Roles and turns are per node and per store: never delegated
    // (orchestrator, 2026-10-21), so a link outage can't stop a turn.
    if is_named_scope(&plan.scope) {
        return claim_local(inputs, plan, notices);
    }
    let Some(authority) = authority::find(&plan.repo, &inputs.env)? else {
        return claim_local(inputs, plan, notices);
    };
    // A session's lease lives beside the session records, in this store:
    // a lease authority has neither.
    if plan.session.is_some() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "a lease held by a session is claimed in this repository's own store, \
             and this one grants leases through a lease authority",
        )
        .with_hint("claim without a session (unset MDKG_SESSION) to take a lease with a TTL"));
    }
    // The authority grants the scope and mode resolved here.
    let mut options = vec![("--mode", Some(mode_name(plan.mode).to_string()))];
    if plan.exclusive {
        options.push(("--exclusive", None));
    }
    if let Some(q) = &plan.qid {
        // The qualified id, so a host with the id in two workspaces
        // knows which.
        options.push(("--node", Some(q.clone())));
    }
    if let Some(b) = &plan.branch {
        options.push(("--branch", Some(b.clone())));
    }
    options.push(("--as", Some(plan.actor.clone())));
    let mut report: Report<ClaimData> = authority.delegate(
        &plan.repo.root,
        "claim",
        &[plan.scope.to_string()],
        &options,
    )?;
    if report.failure.is_none() {
        // What only this worktree can tell (versions it lacks, a missing
        // path, a done node), read once granted, so it's current; a local
        // failure must never turn a granted claim into a refusal.
        match local_notes(inputs, &plan, notices) {
            Ok((sync, notes)) => {
                if let Some(d) = report.data.as_mut() {
                    d.sync = sync;
                }
                report.diagnostics.extend(notes);
            }
            Err(e) => {
                report.diagnostics.extend([Diagnostic::warning(
                    Code::CoordStoreFailed,
                    format!(
                        "the claim was granted, but this worktree's notes couldn't be read: {}",
                        e.diagnostic.message
                    ),
                )]);
            }
        }
    }
    Ok(report)
}

/// The notes a claim of `plan` gets from this worktree's own store.
fn local_notes(
    inputs: &Inputs,
    plan: &Plan,
    notices: &mut Vec<Diagnostic>,
) -> Result<(Vec<FileRecord>, Vec<Diagnostic>), GraphError> {
    let mut store = inputs.store(&plan.repo, notices)?;
    plan.repo.observe(&mut store, inputs.clock.now_ms)?;
    let state = store.coordinator().map_err(store_error)?;
    let sync = missing_versions(&plan.repo, &state, &plan.scope)?;
    let mut notes = claim_notes(
        &state,
        &plan.scope,
        &plan.label,
        &plan.target,
        plan.missing && !plan.new,
        plan.node,
    );
    if !sync.is_empty() {
        notes.push(sync_note(sync.len(), &plan.label, &plan.target));
    }
    Ok((sync, notes))
}

/// Resolves and checks a claim: the scope, its mode, the actor, and a
/// node body that isn't still the bundled task template. Nothing is
/// granted, locally or by an authority.
pub fn plan(
    root: &Path,
    inputs: &Inputs,
    target: &str,
    opts: &ClaimOptions,
    notices: &mut Vec<Diagnostic>,
) -> Result<Plan, GraphError> {
    let (plan, template_body) = resolve(root, inputs, target, opts, notices)?;
    if template_body {
        return Err(template_body_error());
    }
    Ok(plan)
}

/// [`plan`] without the template-body refusal, which it reports instead:
/// a lease request asks a holder first and refuses nothing for it
/// (LEASEREQ-TEMPLATE).
pub(crate) fn resolve(
    root: &Path,
    inputs: &Inputs,
    target: &str,
    opts: &ClaimOptions,
    notices: &mut Vec<Diagnostic>,
) -> Result<(Plan, bool), GraphError> {
    {
        // Nothing hidden reaches a message, even a refusal's.
        refuse_hidden(target)?;
        let repo = inputs.repo(root)?;
        // `graph:` names another graph's actor, so no role or turn here
        // takes it. A lease an older build granted is still released and
        // renewed, and a role the store already holds mail for may be
        // claimed again to read it, never a turn.
        if !target.contains('/')
            && crate::mail::scope_names_another_graph(target)
            && !(target.starts_with("role:") && holds_mail_for(&repo, target)?)
        {
            return Err(GraphError::usage(
                Code::MsgBadId,
                "a role or a turn can't be named `graph:*`",
            )
            .with_hint(crate::actor::GRAPH_HINT));
        }
        let mut config = config::load(&repo.root)?;
        // Which paths are shared is committed authority: an uncommitted
        // edit can't share a path someone holds exclusively (orchestrator,
        // 2026-11-02, #15277).
        config.leases = committed_lease_policy(&repo)?;
        // A role or a turn is a name, never a path; read as a path under a
        // subfolder root it would quietly become `sub/run:x`.
        if opts.new && aliases_named(target) {
            let well_formed = ["role:", "run:"].iter().any(|p| {
                target
                    .strip_prefix(p)
                    .is_some_and(crate::actor::is_lower_name)
            });
            let hint = if well_formed && !repo.prefix.is_empty() && !aliases_named(&repo.prefix) {
                format!(
                    "claim the {} without --new (`{BIN} claim {target}`), or the path in this \
                     graph as `./{target}`",
                    if target.starts_with("run:") {
                        "turn"
                    } else {
                        "role"
                    }
                )
            } else if well_formed {
                format!("claim it without --new: `{BIN} claim {target}`")
            } else {
                "a role or a turn is `role:<name>` or `run:<name>`, lowercase; \
                 a path in a subfolder graph is written `./<path>`"
                    .to_string()
            };
            return Err(GraphError::usage(
                Code::MsgBadId,
                format!("{target} is a role or a turn, not a path"),
            )
            .with_hint(hint));
        }
        // A claim refuses rather than guess (a release of a turn taken
        // earlier still works).
        refuse_ambiguous(&config, target)?;
        let mut resolved = if opts.mode.is_some() {
            repo.canonical_target(target, opts.node.as_deref())?
        } else if opts.new {
            repo.path_target(target)?
        } else if opts.exact {
            repo.resolve(target)?
        } else {
            repo.resolve_claim_target(target, notices)?
        };
        // A path that is a node's file holds that node: its lease is keyed
        // on the node's id too.
        // In whichever graph has the file as a node: one opened from
        // another graph is the same node.
        if resolved.qid.is_none() && !resolved.folder && !is_named_scope(&resolved.scope) {
            let other = repo.graph_of(&resolved.scope);
            let graph = other.as_ref().unwrap_or(&repo.place);
            if graph.node_file(&resolved.scope) {
                let config = config::load(&graph.root)?;
                let index = index::build(&graph.root, &config)?;
                let node = index
                    .nodes
                    .iter()
                    .find(|n| graph.scope_for(&n.path) == resolved.scope);
                resolved.qid = node.map(|n| n.qid.clone());
                resolved.template_body = node.is_some_and(|n| has_template_body(&n.body));
                resolved.node_key = resolved
                    .qid
                    .as_deref()
                    .map(|q| graph.node_key(&resolved.scope, q));
            }
        }
        if let Some(uuid) = resolved
            .scope
            .as_str()
            .strip_prefix(crate::place::STORE_SCOPE_PREFIX)
            .and_then(|text| mdkg_format::Uuid7::parse(text).ok())
            && resolved.qid.is_none()
        {
            let index = index::build(&repo.root, &config)?;
            resolved.template_body = index
                .by_uuid(uuid)
                .is_some_and(|node| has_template_body(&node.body));
        }
        // The config's mode; a host's `--mode` can only make it stricter, so
        // nobody can ask for a shared lease on a node, a role, a turn or a
        // path the config keeps exclusive.
        let computed = repo.lease_mode(&config, &resolved, opts.exclusive);
        let mode = match opts.mode {
            Some(Mode::Exclusive) => Mode::Exclusive,
            _ => computed,
        };
        check_scope_text(&resolved.scope)?;
        if repo.node_folder_lease(&resolved)? {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "a lease can't hold a node folder wholesale",
            )
            .with_hint("claim the nodes you'll edit by id, or the files inside the folder"));
        }
        if repo.whole_graph(&resolved.scope) {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "a lease can't cover the whole graph or repository",
            )
            .with_hint("claim the nodes, files or folders you'll edit"));
        }
        let branch = lease_branch(&repo, &config.leases, &resolved, opts)?;
        let Target {
            scope,
            label,
            missing,
            node,
            qid,
            node_key,
            template_body,
            ..
        } = resolved;
        // A launcher's session holds what its process claims; a role or a
        // turn is the launcher's own, never the session's: not by default,
        // and not when named.
        if is_named_scope(&scope) && opts.session.is_some() {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                format!("{label} can't be held by a session: a role or a turn keeps its own lease"),
            )
            .with_hint("claim it without a session"));
        }
        let session = opts.session.clone().or_else(|| {
            (!is_named_scope(&scope))
                .then(|| inputs.env.session.clone())
                .flatten()
        });
        let named = inputs.actor_named;
        let actor = repo.actor(inputs.actor.clone());
        crate::actor::check_actor(&actor)?;
        // Every holder is named to other actors, so it needs a mailbox's
        // name: no hidden characters to forge text with.
        crate::mail::check_actor_mailbox(&actor, named)?;
        let plan = Plan {
            repo,
            scope,
            label,
            missing,
            node,
            qid,
            node_key,
            mode,
            actor,
            target: target.to_string(),
            new: opts.new,
            exclusive: opts.exclusive,
            canonical: opts.mode.is_some(),
            branch,
            // A launcher's session holds what its process claims; a
            // role or a turn is the launcher's own, never the session's.
            session,
            caller_session: inputs.env.session.clone(),
        };
        Ok((plan, template_body))
    }
}

/// Where `repo`'s path leases hold: `git config mdkg.leaseScope` in the
/// repository's own config (so a clone can choose without a tracked
/// change), else the committed `coordination.leases.scope`.
use super::holds::lease_scope;

/// Whether a lease on `target` may hold its scope on one branch: a path,
/// never a node, a role, a turn, or anything holding a graph's files,
/// which settle on one branch whatever the claimant's.
fn branch_scopable(repo: &Repo, target: &Target) -> bool {
    target.qid.is_none()
        && target.node_key.is_none()
        && target.node.is_none()
        && !is_named_scope(&target.scope)
        && !target.scope.overlaps(&repo.graph_scope())
        && !target
            .scope
            .as_str()
            .split('/')
            .any(|s| s.eq_ignore_ascii_case(".mdkg"))
}

/// The branch a claim of `target` holds its scope on: the claimant
/// worktree's (or, for a host, the worker's `--branch`) where the
/// repository scopes path leases by branch, else none.
fn lease_branch(
    repo: &Repo,
    policy: &config::LeasePolicy,
    target: &Target,
    opts: &ClaimOptions,
) -> Result<Option<String>, GraphError> {
    if !branch_scopable(repo, target) {
        return Ok(None);
    }
    if lease_scope(repo, policy)? != config::LeaseScope::Branch {
        return Ok(None);
    }
    if opts.mode.is_some() {
        if let Some(b) = &opts.branch {
            refuse_hidden(b)?;
        }
        return Ok(opts.branch.clone());
    }
    Ok(checked_out_branch(&repo.top))
}

pub fn many(
    root: &Path,
    inputs: &Inputs,
    targets: &[String],
    opts: &ClaimOptions,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<ClaimData>, GraphError> {
    if opts.mode.is_some() || opts.node.is_some() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "--mode and --node take one target",
        ));
    }
    let plans = targets
        .iter()
        .map(|t| plan(root, inputs, t, opts, notices))
        .collect::<Result<Vec<Plan>, GraphError>>()?;
    // Beside a lease authority, one target at a time (#17108): its grants
    // can't join this store's transaction.
    if !matches!(authority::find(&plans[0].repo, &inputs.env), Ok(None)) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "with a lease authority configured, claim takes one target at a time",
        )
        .with_hint(format!(
            "claim each target on its own: `{BIN} claim <target>`"
        )));
    }
    let count = plans.len();
    let none_of = |e: GraphError, target: &str| {
        let mut d = *e.diagnostic;
        d.message = format!("{target}: {}", d.message);
        let undo = format!("none of the {count} targets was claimed");
        d.hint = Some(match d.hint.take() {
            Some(h) => format!("{h}; {undo}"),
            None => undo,
        });
        GraphError::new(e.kind, d)
    };
    // Two targets naming one lease (a turn twice, a node by two
    // spellings) or overlapping (a file and the folder around it, in
    // either order): refused up front, since a refusal's explanation is
    // read after the rollback, which no longer has the first one's grant.
    for (i, plan) in plans.iter().enumerate() {
        if let Some(other) = plans[..i].iter().find(|o| {
            o.scope.overlaps(&plan.scope)
                || (plan.node_key.is_some() && o.node_key == plan.node_key)
        }) {
            let (a, b) = (
                crate::shown::shown(&other.target),
                crate::shown::shown(&plan.target),
            );
            let same = other.scope == plan.scope
                || (plan.node_key.is_some() && other.node_key == plan.node_key);
            let (why, fix) = if same {
                (
                    format!("{a} and {b} name the same lease"),
                    "name each target once",
                )
            } else if other.scope.contains(&plan.scope) {
                (
                    format!("{b} is inside {a}"),
                    "claim the folder or what's inside it, not both",
                )
            } else {
                (
                    format!("{a} is inside {b}"),
                    "claim the folder or what's inside it, not both",
                )
            };
            return Err(GraphError::usage(Code::UsageInvalidArguments, why)
                .with_hint(format!("{fix}; none of the {count} targets was claimed")));
        }
    }
    refuse_held(inputs, &plans, notices)?;
    let mut store = inputs.store(&plans[0].repo, notices)?;
    let now = inputs.clock.now_ms;
    plans[0].repo.observe(&mut store, now)?;
    let cap = committed_lease_policy(&plans[0].repo)?.max_per_actor;
    // Every command is built and admitted from the state it's written on,
    // inside the transaction: the first from the locked state, each later
    // one from the state the ones before it left (ROLECLAIM review 1 F1).
    let build = |c: &Coordinator, plan: &Plan| -> Result<Command, GraphError> {
        let command = claim_command(c, plan, now);
        let own = |c: &Coordinator| claim_checks(c, plan);
        ClaimChecks::of(plan, &own, cap).admit(c, &command)?;
        Ok(command)
    };
    // The first checked on the state just read too, as `claim` checks it:
    // its refusals come before the transaction's own failures (a busy
    // store), as they always have. The transaction admits it again.
    {
        let state = store.coordinator().map_err(store_error)?;
        build(&state, &plans[0]).map_err(|e| none_of(e, &plans[0].target))?;
    }
    #[cfg(test)]
    if let Some(between) = tests::BETWEEN_READ_AND_WRITE.with(|hook| hook.borrow_mut().take()) {
        between();
    }
    // A check that refuses a later target ends the transaction with a
    // command the coordinator always refuses (a renewal of no lease),
    // which rolls back every one before it.
    let mut stopped: Option<(usize, GraphError)> = None;
    let mut next = 1;
    // A plan held for a session: a `Hold` follows its claim, and the
    // check before commit refuses a session that can't hold leases.
    let renewed = |command: &Command| match command {
        Command::Heartbeat { lease, .. } => Some(lease.clone()),
        _ => None,
    };
    let renewing: std::cell::Cell<Option<LeaseId>> = std::cell::Cell::new(None);
    let holds: Vec<Option<super::engine::SessionHolds>> = plans
        .iter()
        .map(|p| {
            p.session
                .as_deref()
                .map(|s| super::engine::SessionHolds::new(s, &p.actor))
        })
        .collect();
    let mut checked: Option<usize> = None;
    // The plan whose hold was the last command run, while it is.
    let mut holding: Option<usize> = None;
    // The first, built and admitted on the locked state: a lease taken
    // meanwhile (another session's, or one more toward the cap) is refused
    // before anything is journaled.
    let mut first_refused: Option<GraphError> = None;
    let chain = store.execute_with_chain(
        |c| match build(c, &plans[0]) {
            Ok(command) => {
                renewing.set(renewed(&command));
                Ok(command)
            }
            Err(e) => {
                first_refused = Some(e);
                // Rolls the transaction back; `first_refused` says why.
                Err(mdkg_coord_sqlite::StoreError::Schema("refused".into()))
            }
        },
        |c, last| {
            holding = None;
            if last.error().is_some() {
                return None;
            }
            if let Some(h) = &holds[next - 1]
                && let Some(hold) = h.next(c, last, renewing.take())
            {
                holding = Some(next - 1);
                return Some(hold);
            }
            if next == count {
                return None;
            }
            let i = next;
            next += 1;
            match build(c, &plans[i]) {
                Ok(command) => {
                    renewing.set(renewed(&command));
                    Some(command)
                }
                Err(e) => {
                    stopped = Some((i, e));
                    Some(Command::Heartbeat {
                        owner: plans[i].actor.clone(),
                        lease: LeaseId(String::new()),
                        now,
                    })
                }
            }
        },
        Some(&mut |conn| {
            for (i, h) in holds.iter().enumerate() {
                if let Some(h) = h
                    && !h.check(conn)?
                {
                    checked = Some(i);
                    return Ok(false);
                }
            }
            Ok(true)
        }),
    );
    if let Some(e) = first_refused {
        return Err(none_of(e, &plans[0].target));
    }
    let chain = chain.map_err(store_error)?;
    if let Some((i, e)) = stopped {
        return Err(none_of(e, &plans[i].target));
    }
    if let Some(i) = checked
        && let Some(h) = &holds[i]
    {
        return Err(none_of(
            h.finish(chain).err().unwrap_or_else(|| {
                GraphError::failure(Code::CoordStoreFailed, "the session check refused")
            }),
            &plans[i].target,
        ));
    }
    if let Some(i) = holding
        && let Some(e) = chain.outcomes.last().and_then(mdkg_coord::Outcome::error)
    {
        return Err(none_of(super::model::refusal(e), &plans[i].target));
    }
    // Drop the holds' outcomes (`Done`, which no claim or renewal has):
    // one outcome per plan from here on.
    let chain = mdkg_coord_sqlite::ChainOutcomes {
        outcomes: chain
            .outcomes
            .into_iter()
            .filter(|o| !matches!(o, mdkg_coord::Outcome::Done))
            .collect(),
        ..chain
    };
    let state = store.coordinator().map_err(store_error)?;
    if let Some((i, outcome)) = chain
        .outcomes
        .iter()
        .enumerate()
        .find(|(_, o)| o.error().is_some())
    {
        let plan = &plans[i];
        // A turn you already hold, as `claim` reports it.
        let own_turn = plan
            .scope
            .as_str()
            .starts_with("run:")
            .then(|| own_lease(&state, &plan.actor, &plan.scope))
            .flatten()
            .map(|l| (l.id.clone(), l.deadline));
        let e = match claim_granted(&state, plan, outcome, own_turn.as_ref()) {
            Err(e) => e,
            Ok(_) => GraphError::failure(
                Code::CoordStoreFailed,
                format!("the claim of {} was refused", plan.target),
            ),
        };
        return Err(none_of(e, &plan.target));
    }
    if !chain.recorded || chain.outcomes.len() != count {
        return Err(GraphError::failure(
            Code::CoordStoreFailed,
            "the claims weren't recorded",
        ));
    }
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut claims = Vec::new();
    // Every target is held from here on: what fails now is a note, never
    // a refusal that reads as all or none.
    for (plan, outcome) in plans.iter().zip(&chain.outcomes) {
        let (lease, renewed) = claim_granted(&state, plan, outcome, None).map_err(|e| {
            GraphError::failure(
                Code::CoordStoreFailed,
                format!(
                    "all {count} targets were claimed, but the lease of {} couldn't be read: {}",
                    plan.target, e.diagnostic.message
                ),
            )
            .with_hint(format!("see them with `{BIN} status --mine`"))
        })?;
        let report = match super::engine::claim_finish(&state, plan, lease.clone(), renewed) {
            Ok(report) => report,
            Err(e) => {
                let mut record = lease_record_in(&state, &lease);
                name_store_scopes(
                    &plan.repo,
                    [(record.scope.clone().as_str(), &mut record.node)],
                );
                let mut report = Report::ok(ClaimData {
                    lease: record,
                    renewed,
                    sync: Vec::new(),
                    claims: Vec::new(),
                });
                report.diagnostics.extend([Diagnostic::warning(
                    Code::CoordStoreFailed,
                    format!(
                        "{} was claimed, but this worktree's notes couldn't be read: {}",
                        plan.target, e.diagnostic.message
                    ),
                )]);
                report
            }
        };
        for n in report.diagnostics {
            if !diagnostics.contains(&n) {
                diagnostics.push(n);
            }
        }
        if let Some(data) = report.data {
            claims.push(ClaimedTarget {
                target: plan.target.clone(),
                lease: data.lease,
                renewed: data.renewed,
                sync: data.sync,
            });
        }
    }
    let first = &claims[0];
    let data = ClaimData {
        lease: first.lease.clone(),
        renewed: first.renewed,
        sync: first.sync.clone(),
        claims,
    };
    let mut report = Report::ok(data);
    report.diagnostics.extend(diagnostics);
    Ok(report)
}

/// Refuses a claim of several targets when another actor's live lease in
/// this store blocks one, before any is granted. A target the lease
/// authority holds is left to the authority, which the claim then asks.
fn refuse_held(
    inputs: &Inputs,
    plans: &[Plan],
    notices: &mut Vec<Diagnostic>,
) -> Result<(), GraphError> {
    let Some(first) = plans.first() else {
        return Ok(());
    };
    let local = matches!(authority::find(&first.repo, &inputs.env), Ok(None));
    let store = inputs.store(&first.repo, notices)?;
    let state = store.coordinator().map_err(store_error)?;
    let now = inputs.clock.now_ms;
    for plan in plans {
        if !local && !is_named_scope(&plan.scope) {
            continue;
        }
        if let Some(h) = state
            .blockers(&plan.scope, plan.mode, plan.branch.as_deref())
            .find(|l| l.owner != plan.actor && l.deadline > now)
        {
            let mut d = Diagnostic::error(
                Code::CoordLeaseHeld,
                format!(
                    "{}: {} is held by another lease {} ({})",
                    plan.target,
                    plan.label,
                    blocking_lease_term(h),
                    h.id
                ),
            )
            .at(h.scope.to_string(), None)
            .held_by([h.owner.clone()])
            .with_hint(format!(
                "none of the {} targets was claimed; pick other work, or wait for the lease to \
                 end",
                plans.len()
            ));
            if let Some(q) = &plan.qid {
                d = d.for_node(q.clone());
            }
            return Err(GraphError::new(ErrorKind::Conflict, d));
        }
    }
    Ok(())
}

fn holds_mail_for(repo: &Repo, mailbox: &str) -> Result<bool, GraphError> {
    let path = mdkg_coord_sqlite::git::store_path(&repo.top)
        .map_err(|e| store_error(mdkg_coord_sqlite::StoreError::from(e)))?;
    let Some(conn) = mdkg_coord_sqlite::Store::open_raw_read_only(&path)
        .map_err(|e| GraphError::failure(Code::CoordStoreFailed, e.to_string()))?
    else {
        return Ok(false);
    };
    let query = || -> Result<bool, rusqlite::Error> {
        let has_mail = conn
            .prepare(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'msg_deliveries'",
            )?
            .exists([])?;
        if !has_mail {
            return Ok(false);
        }
        conn.prepare("SELECT 1 FROM msg_deliveries WHERE mailbox = ?1 LIMIT 1")?
            .exists([mailbox])
    };
    query().map_err(|e| GraphError::failure(Code::CoordStoreFailed, e.to_string()))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{CallInputs, Kernel, OpenOptions, Options, Transport};
    use mdkg_coord::Scope;
    use mdkg_coord_sqlite::Store;
    use std::path::PathBuf;

    thread_local! {
        /// Runs once on this thread in [`many`], between its read of the
        /// store and its write transaction, for the test of that window.
        pub(super) static BETWEEN_READ_AND_WRITE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            std::cell::RefCell::new(None);
    }

    const NOW: u64 = 100_000;
    const TTL: u64 = 60_000;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repository whose committed graph caps each actor at `cap` leases.
    fn fixture(cap: usize) -> Fixture {
        let root = std::env::temp_dir().join(format!("mdkg-claim-many-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join(".mdkg")).expect("graph folder");
        let fx = Fixture(std::fs::canonicalize(root).expect("fixture path"));
        std::fs::write(
            fx.0.join(".mdkg/config.json"),
            serde_json::json!({"coordination": {"leases": {"max_per_actor": cap}}}).to_string(),
        )
        .expect("graph config");
        crate::test_git::init(&fx.0, "main");
        git(&fx.0, &["add", "-A"]);
        git(
            &fx.0,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "-m",
                "fixture",
            ],
        );
        fx
    }

    fn claim_as(root: &Path, actor: &str, targets: &[&str]) -> Report<ClaimData> {
        let kernel = Kernel::new(Options::default());
        let inputs = CallInputs {
            clock: Some(mdkg_ops::Clock {
                now_ms: NOW,
                lease_ttl_ms: TTL,
            }),
            ..CallInputs::default()
        };
        let graph = kernel
            .open_with(root, OpenOptions::default(), &inputs)
            .expect("open");
        let caller = crate::Caller {
            actor: Some(actor.into()),
            ..crate::Caller::this_process()
        };
        let call = graph
            .call_via_with(caller, None, Transport::Library, None, inputs)
            .expect("call");
        call.run_as(
            "lease.claim",
            ClaimRequest {
                target: targets[0].into(),
                more: targets[1..].iter().map(|t| t.to_string()).collect(),
                ..ClaimRequest::default()
            },
        )
    }

    fn live(root: &Path, actor: &str) -> usize {
        let store = Store::open_for_repo(root, TTL).expect("store");
        let state = store.coordinator().expect("state");
        state
            .leases()
            .filter(|l| {
                l.owner == actor
                    && l.confirmed
                    && l.status == mdkg_coord::Status::Active
                    && l.deadline > NOW
            })
            .count()
    }

    /// ROLECLAIM review 1 F1: a batch is admitted on the state it writes.
    /// With a cap of 2, an actor holding `role:reviewer` claims a fresh
    /// `role:writer` and renews the reviewer in one batch; another command
    /// of the actor's takes an unrelated lease after the batch read the
    /// store and before its transaction. The batch is refused at the cap,
    /// and the actor holds 2 leases, never 3.
    #[test]
    fn a_batch_is_admitted_on_the_state_it_writes() {
        let fx = fixture(2);
        let first = claim_as(&fx.0, "lane-a", &["role:reviewer"]);
        assert_eq!(first.failure, None, "{:?}", first.diagnostics);
        let root = fx.0.clone();
        BETWEEN_READ_AND_WRITE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let mut store = Store::open_for_repo(&root, TTL).expect("store");
                let outcome = store
                    .execute(&Command::Claim {
                        owner: "lane-a".into(),
                        scope: Scope::new("src/other.rs"),
                        mode: Mode::Exclusive,
                        now: NOW,
                        request: None,
                        node: None,
                        branch: None,
                    })
                    .expect("claim");
                assert!(outcome.error().is_none(), "{outcome:?}");
            }));
        });
        let batch = claim_as(&fx.0, "lane-a", &["role:writer", "role:reviewer"]);
        assert!(
            BETWEEN_READ_AND_WRITE.with(|hook| hook.borrow().is_none()),
            "the window never opened"
        );
        assert!(batch.failure.is_some(), "granted: {:?}", batch.data);
        assert_eq!(
            batch.diagnostics.first().map(|d| d.code),
            Some(Code::CoordLeaseLimit),
            "{:?}",
            batch.diagnostics
        );
        assert_eq!(live(&fx.0, "lane-a"), 2);
    }
}
