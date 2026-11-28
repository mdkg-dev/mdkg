//! `agents stop --drain` (API v1 A18): a graceful stop from outside the
//! supervisor. It writes a stop request for each agent's running
//! supervisor ([`supervise::stop`]); the supervisor lets a turn in flight
//! finish, finishes the agent's watch and stops admitting its turns.
//! Nothing is killed. `agents stop --now` first interrupts the turn in
//! flight: the supervisor sends its harness SIGINT, then the harness's
//! process group SIGTERM after a grace period, records the turn as
//! stopped, releases the agent's clean path leases and names those it
//! kept, then drains the agent the same way.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::supervise::{self, registry};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::{GraphRef as _, Report};
use mdkg_session::state;
use serde::{Deserialize, Serialize};

use super::config;
use mdkg_api::agents::{configured, graph_id, in_git, known, run_error};
use mdkg_api::{Call, op};

/// What to stop, and how: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StopRequest {
    /// The agents to stop.
    #[serde(default)]
    pub agents: Vec<String>,
    /// Every agent a running supervisor runs.
    #[serde(default)]
    pub all: bool,
    /// Let a turn in flight finish, then admit no more.
    #[serde(default)]
    pub drain: bool,
    /// Interrupt the turn in flight (SIGINT to its harness, SIGTERM to the
    /// harness's process group after a grace period), then stop as a drain
    /// does.
    #[serde(default)]
    pub now: bool,
    /// Wait up to this many seconds for each agent to stop.
    #[serde(default, deserialize_with = "op::count")]
    #[schemars(with = "Option<u64>")]
    pub wait: Option<u64>,
}

/// `agents stop` on the call's graph, as the call's actor: [`check`]ed,
/// refused on a graph with no git checkout (`in_git`) and on a
/// read-only graph (its stop requests and lifecycle events
/// are writes, outside the store the read-only switch guards), refused
/// for a caller in an agent's turn unless it stops only that agent
/// ([`only_itself_in_a_turn`]), then [`stop`]ped.
pub(crate) fn handle(call: &Call, req: &StopRequest) -> Report<StopData> {
    let stopped = check(req)
        .and_then(|()| in_git(call))
        .and_then(|()| writable(call))
        .and_then(|()| only_itself_in_a_turn(call, req))
        .and_then(|()| {
            // `Call::run` admits a stop only in a call that names its
            // actor; a direct call that names none is refused the same way.
            let actor = call.actor().ok_or_else(|| {
                GraphError::usage(Code::UsageInvalidArguments, "a call names no actor")
            })?;
            stop(call.root(), call.top(), actor, req)
        });
    stopped.unwrap_or_else(op::failed)
}

/// A read-only graph creates and changes nothing, so it stops nothing.
fn writable(call: &Call) -> Result<(), GraphError> {
    if !call.read_only() {
        return Ok(());
    }
    Err(GraphError::usage(
        Code::StoreReadOnly,
        "agents stop writes a stop request and a lifecycle event, and the graph is open \
         read-only; nothing was written",
    )
    .with_hint("stop it on a graph opened for writes"))
}

/// Inside an agent's turn, `agents stop` may name only that agent
/// (DECISION on review 11899, option b): a worker's turn can't drain the
/// other lanes or the orchestrator. The call's caller is judged, whoever
/// runs the call: by the turn mark it carries, which must name a live
/// turn, and by the live turn it runs under, found from the repository's
/// live-turn records by its process ancestry, which `env -i` can't hide.
/// Failing closed: a process table that can't be read refuses. Every turn
/// found must be the one agent named, and `wait` is refused there: it
/// would wait for the caller's own turn to end.
fn only_itself_in_a_turn(call: &Call, req: &StopRequest) -> Result<(), GraphError> {
    let refuse = |why: String| {
        Err(GraphError::usage(
            Code::RunUnsupported,
            format!(
                "agents stop is refused in an agent turn unless it stops only that agent: {why}"
            ),
        )
        .with_hint("stop other agents from your own terminal"))
    };
    let Some(caller) = call.caller() else {
        return refuse("the call names no caller to judge".into());
    };
    let common = mdkg_git::common_dir(call.top())
        .map_err(|e| run_error(mdkg_session::RunError::io("can't find git common dir", e)))?;
    let mut turns = Vec::new();
    if let Some(mark) = caller.mark.as_ref().filter(|m| !m.is_empty()) {
        match mark
            .to_str()
            .and_then(|m| mdkg_session::hooks::live_turn_context(&common, m))
        {
            Some(turn) => turns.push(turn.actor),
            None => {
                return refuse("the caller carries a turn's mark that names no live turn".into());
            }
        }
    }
    match mdkg_session::approval::turn_of(&common, caller.pid) {
        Ok(None) => {}
        Ok(Some((_, turn))) => turns.push(turn.actor),
        Err(why) => {
            return refuse(format!(
                "it can't rule out running inside a turn ({why}); run it from your own terminal"
            ));
        }
    }
    let Some(turn) = turns.first() else {
        return Ok(());
    };
    if turns.iter().any(|t| t != turn) {
        return refuse(format!("this runs under {}'s turns", turns.join(" and ")));
    }
    if req.all || req.agents.iter().any(|n| n != turn) {
        return refuse(format!("this runs under {turn}'s turn"));
    }
    if req.wait.is_some() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("`wait` inside {turn}'s own turn would wait for that turn to end"),
        )
        .with_hint("drop `wait`: the drain takes effect when this turn ends"));
    }
    if req.now {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("`now` inside {turn}'s own turn would interrupt the turn that asks"),
        )
        .with_hint("use `drain`: the agent stops when this turn ends"));
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StopData {
    pub agents: Vec<StoppedAgent>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StoppedAgent {
    pub name: String,
    /// The supervisor asked to stop it; null when none runs it.
    pub supervisor_id: Option<String>,
    /// `draining` (a turn is still finishing, or the supervisor hasn't
    /// reached its next check), `stopped`, or `not_running` (no supervisor
    /// runs it, or it had already stopped).
    pub state: String,
    /// The turn it's finishing, by turn id, while draining.
    pub in_flight_turn: Option<String>,
}

/// The modes a stop may ask for: `drain`, or `now`, one of them.
pub fn check(req: &StopRequest) -> Result<(), GraphError> {
    // The CLI's parser refuses these too; a request from elsewhere is
    // checked here.
    match (req.all, req.agents.is_empty()) {
        (true, false) => {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "name agents or `all`, not both",
            ));
        }
        (false, true) => {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "name the agents to stop, or `all`",
            ));
        }
        _ => {}
    }
    match (req.drain, req.now) {
        (true, true) => Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "agents stop takes --drain or --now, not both",
        )
        .with_hint("--now interrupts the turn in flight, then drains")),
        (false, false) => Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "agents stop needs a mode: --drain or --now",
        )
        .with_hint(
            "--drain lets a turn in flight finish; --now interrupts it, releases the \
             agent's clean path leases and keeps those with uncommitted changes",
        )),
        _ => Ok(()),
    }
}

/// How often `--wait` looks: `$MDKG_WAIT_POLL_MS`, else once a second.
fn poll_interval() -> Duration {
    let ms = std::env::var("MDKG_WAIT_POLL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000u64);
    Duration::from_millis(ms.max(10))
}

/// Stops `req`'s agents in the graph at `root`, whose checkout's top is
/// `top`, as `requested_by` asks: a drain request to each one's running
/// supervisor, then, with a wait, a watch until each has stopped. One
/// still draining at the wait's end is a timeout, reported with the data.
/// The caller has checked the request ([`check`]) and that it may stop
/// these agents from where it runs.
pub fn stop(
    root: &Path,
    top: &Path,
    requested_by: &str,
    req: &StopRequest,
) -> Result<Report<StopData>, GraphError> {
    check(req)?;
    let a = req;
    let dir = state::run_dir(top).map_err(run_error)?;
    let (found, _) = registry::list(&dir).map_err(run_error)?;
    let names: Vec<String> = if a.all {
        let mut names: Vec<String> = found
            .iter()
            .filter(|f| f.live)
            .flat_map(|f| f.record.agents.keys().cloned())
            .collect();
        names.sort();
        names.dedup();
        names
    } else {
        let snapshot = config(root)?;
        let mut defined = configured(&snapshot.effective.values);
        defined.extend(known(&dir));
        let mut names = Vec::new();
        for name in &a.agents {
            state::check_name(name).map_err(run_error)?;
            let in_record = found.iter().any(|f| f.record.agents.contains_key(name));
            if !in_record && !defined.contains(name) {
                return Err(run_error(mdkg_session::RunError::usage(
                    "run.unknown_agent",
                    format!("no agent named {name}"),
                )));
            }
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    };
    // Request first, for every agent, then watch them all.
    let mut agents = Vec::new();
    for name in names {
        let entry = match registry::running(&found, &name) {
            Some((record, state)) if state != registry::AgentState::Stopped => {
                let at = mdkg_format::time::rfc3339_ms(mdkg_format::time::now_ms());
                let request = if a.now {
                    supervise::stop::Request::now(requested_by, at, &record.supervisor_id)
                } else {
                    supervise::stop::Request::drain(requested_by, at, &record.supervisor_id)
                };
                // Recorded before the request is written, so it can't land
                // after the drain it begins; once, not again for a repeat,
                // and again when `now` upgrades a drain.
                // Readers see it while a turn in flight may still run.
                if !supervise::stop::requested(&dir, &name, &record.supervisor_id)
                    || (a.now
                        && !supervise::stop::now_requested(&dir, &name, &record.supervisor_id))
                {
                    supervise::events::warn(supervise::events::record_about(
                        &dir,
                        supervise::events::Kind::Draining,
                        &record.supervisor_id,
                        record.pid,
                        record.pid_started_at.clone(),
                        supervise::events::Note {
                            agent: Some(&name),
                            reason: Some(if a.now { "requested_now" } else { "requested" }),
                            ..supervise::events::Note::default()
                        },
                    ));
                }
                supervise::stop::write(&dir, &name, &request).map_err(run_error)?;
                StoppedAgent {
                    name,
                    supervisor_id: Some(record.supervisor_id),
                    state: "draining".into(),
                    in_flight_turn: None,
                }
            }
            _ => StoppedAgent {
                name,
                supervisor_id: None,
                state: "not_running".into(),
                in_flight_turn: None,
            },
        };
        agents.push(entry);
    }
    let graph = graph_id(root, top).ok();
    let started = Instant::now();
    let limit = a.wait.map(Duration::from_secs);
    loop {
        settle(&dir, &mut agents)?;
        let draining = agents.iter().any(|a| a.state == "draining");
        let Some(limit) = limit.filter(|_| draining) else {
            break;
        };
        if started.elapsed() >= limit {
            break;
        }
        std::thread::sleep(poll_interval().min(limit.saturating_sub(started.elapsed())));
    }
    for agent in agents.iter_mut().filter(|a| a.state == "draining") {
        agent.in_flight_turn = graph.and_then(|graph| {
            mdkg_session::progress::inspect_recovery(&dir, graph, &agent.name)
                .ok()
                .flatten()
                .and_then(|view| view.record.current.map(|turn| turn.id))
        });
    }
    let still: Vec<&str> = agents
        .iter()
        .filter(|a| a.state == "draining")
        .map(|a| a.name.as_str())
        .collect();
    if let Some(wait) = a.wait
        && !still.is_empty()
    {
        let message = format!(
            "still draining after {wait}s: {}; their turns finish on their own",
            still.join(", ")
        );
        return Ok(Report {
            data: Some(StopData { agents }),
            diagnostics: vec![
                Diagnostic::error(Code::MsgWaitTimeout, message)
                    .with_hint("run agents stop again with --wait, or read agents status"),
            ],
            failure: Some(ErrorKind::Timeout),
            busy: false,
        });
    }
    Ok(Report::ok(StopData { agents }))
}

/// Moves each draining agent on to `stopped` once its supervisor marked it
/// so, or once the supervisor is gone having removed the request (it
/// stopped its last agent and exited). A supervisor gone with the request
/// still there died: the agent isn't running.
fn settle(dir: &Path, agents: &mut [StoppedAgent]) -> Result<(), GraphError> {
    let (found, _) = registry::list(dir).map_err(run_error)?;
    for agent in agents.iter_mut().filter(|a| a.state == "draining") {
        let Some(id) = agent.supervisor_id.as_deref() else {
            continue;
        };
        let record = found
            .iter()
            .find(|f| f.live && f.record.supervisor_id == id);
        match record.map(|f| f.record.agents.get(&agent.name)) {
            Some(Some(registry::AgentState::Stopped)) => agent.state = "stopped".into(),
            Some(_) => (),
            None => {
                let pending = supervise::stop::read(dir, &agent.name)
                    .map_err(run_error)?
                    .is_some_and(|r| r.supervisor_id == id);
                agent.state = if pending { "not_running" } else { "stopped" }.into();
            }
        }
    }
    Ok(())
}
