//! `agents prepare <agent>`: creates or verifies a configured worker's
//! worktree without running a turn, under the agent's turn lease, and
//! answers the canonical folder its turns run in. Outside an agent turn
//! anyone may; inside one, only the calling turn's actor, for an agent it
//! coordinates, and never into the turn's own worktree ([`in_turn`]).

use std::path::{Path, PathBuf};

use mdkg_api::agents::unknown_agent;
use mdkg_api::leases::repo::Repo;
use mdkg_api::{Call, Caller, op};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use mdkg_session::Role;
use mdkg_session::approval::{outside_turn, within_turn};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::Host;
use crate::orchestration::agent;
use crate::policy::Policy;
use crate::watch::{self, PassArgs};

/// What to prepare: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrepareRequest {
    /// The worker's name (its actor id).
    pub agent: String,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrepareData {
    pub agent: String,
    /// The existing or newly created worker worktree, canonicalized.
    pub cwd: PathBuf,
}

/// `agents prepare` on the call's graph, through the interface calls the
/// process registered ([`crate::host::registered`]): the CLI runs it,
/// and no MCP tool or route reaches it. The caller is the process the
/// call's turn checks judge; a call that names none is refused, since no
/// turn check could clear it. Its diagnostics are redacted
/// ([`mdkg_api::agents::redact_diagnostic`]): a definition's fields may
/// carry credentials.
pub(crate) fn handle(call: &Call, req: &PrepareRequest) -> Report<PrepareData> {
    let mut report = match prepare(call, &req.agent) {
        Ok(report) => report,
        Err(e) => op::failed(e),
    };
    for diagnostic in &mut report.diagnostics {
        mdkg_api::agents::redact_diagnostic(diagnostic);
    }
    report
}

fn prepare(call: &Call, name: &str) -> Result<Report<PrepareData>, GraphError> {
    mdkg_session::state::check_name(name).map_err(run_error)?;
    watch::no_inherited_git_env()?;
    writable(call)?;
    let host = crate::host::registered("agents prepare")?;
    let root = call.root();
    let actor = call.actor().map(str::to_owned);
    let repo = (host.open)(root)?;
    // One authority for the runtime values and the committed definition an
    // in-turn prepare compares them with.
    let authority = mdkg_session::orchestration::authority(&repo.root).map_err(run_error)?;
    let committed = authority
        .definitions
        .get(name)
        .map(|definition| definition.value.clone());
    let snapshot = super::config_with(&repo.root, authority)?;
    let cfg = &snapshot.effective.values;
    let dir = mdkg_session::state::run_dir(&repo.top).map_err(run_error)?;
    let existing = mdkg_session::state::load::<crate::AgentState>(&dir, name).map_err(run_error)?;
    let entry = cfg
        .get("agents")
        .and_then(|agents| agents.get(name))
        .ok_or_else(|| {
            if existing.is_some() {
                GraphError::usage(
                    Code::RunUnsupported,
                    "agents prepare requires a configured worker; saved-only agents are not \
                     supported",
                )
            } else {
                unknown_agent(name)
            }
        })?;
    agent::check_execution(cfg, name).map_err(run_error)?;
    Policy::for_agent(cfg, name)
        .and_then(|p| p.check_supported(name))
        .map_err(run_error)?;
    // A pass of one, with none of `agents up`'s options.
    let pass = PassArgs::default();
    let configured = watch::run_args(name, Some(entry), &pass, true)?;
    if !configured.worktree
        || configured.cwd.is_some()
        || !matches!(configured.role, Some(Role::Worker))
    {
        return Err(GraphError::usage(
            Code::RunUnsupported,
            "agents prepare requires a worker configured with a worktree; --cwd agents have no \
             managed worktree",
        ));
    }
    // Existing legacy entries reuse saved execution fields, exactly as up.
    let args = watch::run_args(name, Some(entry), &pass, existing.is_none())?;
    let common = mdkg_git::common_dir(&repo.top).map_err(mdkg_api::store::git_error)?;
    let caller = call.caller().ok_or_else(|| {
        GraphError::usage(
            Code::RunTurnActive,
            "agents prepare is refused: the call names no caller whose turn could be checked",
        )
        .with_hint("run it from a command line, outside any agent turn")
    })?;
    let cwd = caller.cwd.clone().unwrap_or_else(|| repo.top.clone());
    // Inside a launcher turn, only the calling turn's actor may prepare an
    // agent it coordinates; the worktree must not be the turn's own.
    let caller_worktree = match outside_turn(
        &common,
        name,
        &[&repo.top, &cwd],
        caller.marked(),
        caller.pid,
    ) {
        Ok(()) => None,
        Err(why) => Some(
            in_turn(
                &host,
                &repo,
                &common,
                caller,
                actor.clone(),
                name,
                entry,
                committed.as_ref(),
            )
            .map_err(|rule| {
                GraphError::usage(
                    Code::RunTurnActive,
                    format!("agents prepare is refused inside an agent turn: {rule}"),
                )
                .with_hint(format!(
                    "inside a turn, the agent's reports_to or the holder of role:orchestrator \
                         prepares it; otherwise run it outside any agent turn (turn check: {why})"
                ))
            })?,
        ),
    };
    let plan = watch::plan_watch(&host, root, actor, &args, cfg)?;
    if plan.agent.spec.role != Role::Worker {
        return Err(GraphError::usage(
            Code::RunUnsupported,
            "agents prepare requires a worker",
        ));
    }
    // Ref mode: the turn lease is claimed in the graph the ref holds, as
    // `agents up`'s turns claim it through a bound command; this checkout
    // has no `.mdkg` of its own. Checkout mode binds nothing.
    let graph = match mdkg_api::agents::graph_ref(&repo.top)? {
        Some(_) => (host.bind)(root)?,
        None => None,
    };
    let prepared =
        watch::prepare_worktree(plan, &args, graph.as_deref(), caller_worktree.as_deref());
    if graph.is_some() {
        mdkg_api::leases::graph::unbind();
    }
    let cwd = prepared?;
    let warnings: Vec<_> = snapshot
        .warnings
        .iter()
        .map(|w| {
            Diagnostic::warning(
                Code::UsageInvalidArguments,
                mdkg_api::redact::display_text(&w.to_string()),
            )
        })
        .collect();
    let mut report = Report::ok(PrepareData {
        agent: name.into(),
        cwd,
    });
    report.diagnostics.extend(warnings);
    Ok(report)
}

/// A read-only graph changes nothing, so it prepares nothing: the turn
/// lease, the worktree and the agent's saved state are writes (the CLI
/// refuses `--read-only` for it before any call).
fn writable(call: &Call) -> Result<(), GraphError> {
    if !call.read_only() {
        return Ok(());
    }
    Err(GraphError::usage(
        Code::StoreReadOnly,
        "agents prepare takes the agent's turn lease and writes its worktree and saved state, \
         and the graph is open read-only; nothing was written",
    )
    .with_hint("prepare it on a graph opened for writes"))
}

/// Who may prepare `name` from inside a launcher turn, or the rule that
/// refuses: the turn the `caller`'s `MDKG_RUN_TURN` mark names must be live
/// and the caller must run under that turn's launcher, the call must act
/// as that turn's actor (`asked`, as the interface resolves it), the agent
/// must be another one, and the turn's actor must be the agent's
/// `reports_to` or hold a live `role:orchestrator` lease. The agent's env,
/// policy.env, sandbox and approvals must be its `committed` definition's:
/// a user or machine-local setting that changes them refuses. Returns the
/// calling turn's canonical worktree, which the prepared one must not be.
#[allow(
    clippy::too_many_arguments,
    reason = "the turn check reads the host, repository, caller, actor and both definitions"
)]
fn in_turn(
    host: &Host,
    repo: &Repo,
    common: &Path,
    caller: &Caller,
    asked: Option<String>,
    name: &str,
    entry: &Value,
    committed: Option<&Value>,
) -> Result<PathBuf, String> {
    let mark = caller
        .mark
        .as_ref()
        .and_then(|mark| mark.to_str())
        .filter(|mark| !mark.is_empty())
        .ok_or("the calling turn can't be identified: no turn mark is set")?;
    let turn = within_turn(common, mark, caller.pid)
        .map_err(|why| format!("the calling turn can't be identified: {why}"))?;
    let turn_actor = turn.actor;
    let acting = (host.actor)(repo, asked);
    if acting != turn_actor {
        return Err(format!(
            "the caller acts as {acting}, but the live turn is {turn_actor}'s"
        ));
    }
    if turn_actor == name {
        return Err(format!(
            "{name} can't prepare its own worktree from inside its turn"
        ));
    }
    // Legacy inline entries take no optional overrides, so only a
    // definition file's entry can differ from what is committed.
    if committed
        .is_some_and(|committed| mdkg_api::config::set::authority_fields_changed(committed, entry))
    {
        return Err(format!(
            "{name}'s env, policy.env, sandbox or approvals differ from its committed \
             definition: a user or machine-local setting changes them"
        ));
    }
    let worktree = mdkg_git::toplevel(&turn.cwd)
        .ok()
        .and_then(|top| std::fs::canonicalize(top).ok())
        .ok_or("the calling turn's worktree can't be found")?;
    // A definition with no reports_to reports to `orchestrator`, as its
    // turns' receipts and faults do.
    let reports_to = entry
        .get("reports_to")
        .and_then(Value::as_str)
        .unwrap_or("orchestrator");
    if reports_to == turn_actor {
        return Ok(worktree);
    }
    let unread = |e: &dyn std::fmt::Display| {
        format!("the coordinator can't be read to check {turn_actor}'s role: {e}")
    };
    let store = repo
        .store_with_ttl((host.ttl_ms)())
        .map_err(|e| unread(&e))?;
    host.notify_upgrades(mdkg_api::store::upgrade_notices(&store));
    let state = store.coordinator().map_err(|e| unread(&e))?;
    let now = (host.now_ms)();
    if mdkg_api::leases::turn::holds_live(&state, &turn_actor, "role:orchestrator", now) {
        Ok(worktree)
    } else {
        Err(format!(
            "{turn_actor} is neither {name}'s reports_to nor the holder of role:orchestrator"
        ))
    }
}

fn run_error(e: mdkg_session::RunError) -> GraphError {
    e.into_graph_error()
}
