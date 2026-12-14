//! What a client needs to re-attach to an agent (API v1 A18): its state,
//! its supervisor, its current and last turns, and `follow_from`, the
//! agent-follow position for this snapshot. Read-only: from the
//! supervisor records, the turn index and the journals, never the harness.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::index;
use crate::supervise::{registry, stop};
use mdkg_format::{Code, time::rfc3339_ms};
use mdkg_graph::GraphError;
use mdkg_session::builds::Build;
use mdkg_session::journal;
use mdkg_session::seam::classify::HarnessTurn;

/// The supervisor running the agent, or the last one whose record names
/// it when that one is gone (`stale`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SupervisorView {
    pub supervisor_id: String,
    pub pid: u32,
    pub started_at: String,
    /// The build this process recorded when it registered: the one
    /// compiled into the running image, not the binary now on disk.
    pub build: Option<Build>,
    /// When that build began running: the process's start, or its latest
    /// re-exec onto a replaced binary, which keeps `pid` and `started_at`.
    /// Null from an older build's record.
    pub build_since: Option<String>,
    /// Set for a running supervisor whose build differs from the build
    /// that reads its status (the installed one, for the `mdkg` on PATH):
    /// one still draining toward its re-exec, or that can't re-exec.
    /// Absent when they match or either is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_build: Option<StaleBuild>,
    /// `running` or `stale` (its record is there, its process is gone).
    pub state: String,
    /// The supervisor's child starts and wakes, as its record last wrote
    /// them (`mdkg.run.supervisor_counts.v1`); null from an older build.
    pub counts: Option<registry::Counts>,
    /// How its start waited for a graph writer mid-commit (`waited`), or
    /// ended still waiting (`failed`); absent when it didn't wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_wait: Option<registry::SyncWait>,
}

/// A running supervisor's build beside the build reading its status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StaleBuild {
    /// The supervisor's recorded build.
    pub running: Build,
    /// The build that read the status.
    pub current: Build,
}

impl SupervisorView {
    /// Flags this supervisor when it runs and its recorded build differs
    /// from `current`. Reads nothing: both builds are already in hand. A
    /// build whose commit is `unknown` (one built without git, or a
    /// kernel host that gave none) knows no difference, so it never flags.
    pub fn compare_build(&mut self, current: &Build) {
        let known = |b: &Build| b.commit != "unknown";
        self.stale_build = match &self.build {
            Some(running)
                if self.state == "running"
                    && known(running)
                    && known(current)
                    && running != current =>
            {
                Some(StaleBuild {
                    running: running.clone(),
                    current: current.clone(),
                })
            }
            _ => None,
        };
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CurrentTurn {
    pub turn_id: String,
    pub number: u64,
    pub started_at: String,
    /// The latest `seq` in its output journal.
    pub output_after: u64,
    /// When its harness last produced output: the newest event in its
    /// journal that isn't a lifecycle event (`turn.started`,
    /// `harness.starting`); null before its first output.
    pub last_output_at: Option<String>,
    /// The harness's pid and the group it leads, from the turn's live
    /// record once its harness is spawned; null before, or with no record.
    pub harness_pid: Option<u32>,
    pub harness_group: Option<u32>,
    /// Which session the turn started in, and why: `resumed`, or a fresh
    /// one for `new_task`, `rotation`, `capacity` or `first_turn`; null
    /// from an older build.
    pub session_start: Option<String>,
    /// What started the turn when it wasn't mail or a person:
    /// `resumed_after_restart` for a supervisor's resume after a reload,
    /// `claimed_task` for the turn that starts a task the last turn
    /// claimed; null for every other turn.
    pub cause: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LastTurn {
    pub turn_id: String,
    pub number: u64,
    /// `replied`, `no_reply`, `ran`, `idle`, `dry_run`, `failed`,
    /// `interrupted` or `not_started`; an open set.
    pub outcome: Option<String>,
    pub ended_at: Option<String>,
    /// Which session the turn started in, and why: `resumed`, or a fresh
    /// one for `new_task`, `rotation`, `capacity` or `first_turn`; null
    /// from an older build.
    pub session_start: Option<String>,
    /// What started the turn when it wasn't mail or a person:
    /// `resumed_after_restart` for a supervisor's resume after a reload,
    /// `claimed_task` for the turn that starts a task the last turn
    /// claimed; null for every other turn.
    pub cause: Option<String>,
}

/// One agent, for re-attaching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct AgentView {
    /// `stopped`, `idle`, `running`, `draining` or `paused`; an open set.
    pub state: String,
    pub supervisor: Option<SupervisorView>,
    pub current_turn: Option<CurrentTurn>,
    pub last_turn: Option<LastTurn>,
    /// Where `agents logs <agent> --follow --after` picks up: the running
    /// turn's `<turn_id>:<output_after>`, else the last turn's
    /// `<turn_id>:end`, else `turn:<N>` for its next turn.
    pub follow_from: String,
}

/// The latest `seq` in a turn's journal; 0 when there's none.
pub fn output_after(run_dir: &Path, agent: &str, turn_id: &str) -> u64 {
    journal::read(run_dir, agent, turn_id)
        .ok()
        .flatten()
        .and_then(|events| events.iter().filter_map(|e| e.seq).max())
        .unwrap_or(0)
}

/// The agent's state in its supervisor, from `found` (the supervisor
/// records, read once per snapshot). `paused` says the loop guard pauses
/// some of its threads.
pub fn agent_state(
    run_dir: &Path,
    agent: &str,
    found: &[registry::Found],
    running_turn: bool,
    paused: bool,
) -> String {
    match registry::running(found, agent) {
        None | Some((_, registry::AgentState::Stopped)) => "stopped",
        Some((record, _)) if stop::requested(run_dir, agent, &record.supervisor_id) => "draining",
        Some(_) if running_turn => "running",
        Some((_, registry::AgentState::Running)) => "running",
        Some(_) if paused => "paused",
        Some(_) => "idle",
    }
    .into()
}

/// The supervisor running `agent`, else the newest stale one naming it.
pub fn supervisor(found: &[registry::Found], agent: &str) -> Option<SupervisorView> {
    let view = |f: &registry::Found| SupervisorView {
        supervisor_id: f.record.supervisor_id.clone(),
        pid: f.record.pid,
        started_at: rfc3339_ms(f.record.started_ms),
        build: f.record.build.clone(),
        build_since: f.record.build_since_ms.map(rfc3339_ms),
        stale_build: None,
        state: if f.live { "running" } else { "stale" }.into(),
        counts: f.record.counts.clone(),
        sync_wait: f.record.sync_wait.clone(),
    };
    found
        .iter()
        .rev()
        .find(|f| f.live && f.record.agents.contains_key(agent))
        .or_else(|| {
            found
                .iter()
                .rev()
                .find(|f| f.record.agents.contains_key(agent))
        })
        .map(view)
}

/// The agent's re-attach view.
pub fn agent(run_dir: &Path, agent: &str, found: &[registry::Found], paused: bool) -> AgentView {
    agent_with(run_dir, agent, found, paused, &[], &|| false).expect("uncancelled agent view")
}

/// The agent's re-attach view, given its turns' live records (`live`,
/// from [`mdkg_session::seam::classify::running`]). A turn whose record is
/// `live` (its launcher holds the record's lock) is running whatever its
/// pid shows, so a reader that can't read the launcher (a sandbox) still
/// reports it; the record gives the harness's pid and group.
pub fn agent_with(
    run_dir: &Path,
    agent: &str,
    found: &[registry::Found],
    paused: bool,
    live: &[HarnessTurn],
    cancelled: &dyn Fn() -> bool,
) -> Result<AgentView, GraphError> {
    let turns = index::read(run_dir, agent).unwrap_or_default();
    let mut current = None;
    let mut last = None;
    for entry in turns.entries.iter().rev() {
        if cancelled() {
            return Err(GraphError::conflict(Code::ApiDraining, "request cancelled"));
        }
        let events = journal::read(run_dir, agent, &entry.start.turn_id)
            .ok()
            .flatten();
        let record = live.iter().find(|r| r.turn_id == entry.start.turn_id);
        let derived = index::derive(run_dir, agent, entry, events.as_deref(), |start| {
            record.is_some_and(|r| r.state == "live") || index::launcher_alive(start)
        });
        if derived.state == "running" {
            if current.is_none() && last.is_none() {
                // From the journal's end: its whole read stops at a cap,
                // and a long turn's newest output lies past it.
                let newest = journal::newest(run_dir, agent, &entry.start.turn_id)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                current = Some(CurrentTurn {
                    turn_id: entry.start.turn_id.clone(),
                    number: entry.start.number,
                    started_at: entry.start.started_at.clone(),
                    output_after: newest.seq.unwrap_or(0),
                    last_output_at: newest.output_at,
                    harness_pid: record.and_then(|r| r.pid),
                    harness_group: record.and_then(|r| r.group),
                    session_start: entry.start.session_start.clone(),
                    cause: entry.start.cause.clone(),
                });
            }
            continue;
        }
        last = Some(LastTurn {
            turn_id: entry.start.turn_id.clone(),
            number: entry.start.number,
            outcome: derived.outcome,
            ended_at: derived.ended_at,
            session_start: entry.start.session_start.clone(),
            cause: entry.start.cause.clone(),
        });
        break;
    }
    let follow_from = match (&current, &last) {
        (Some(c), _) => format!("{}:{}", c.turn_id, c.output_after),
        (None, Some(l)) => format!("{}:end", l.turn_id),
        (None, None) => format!("turn:{}", turns.next_number()),
    };
    Ok(AgentView {
        state: agent_state(run_dir, agent, found, current.is_some(), paused),
        supervisor: supervisor(found, agent),
        current_turn: current,
        last_turn: last,
        follow_from,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::index::tests::start;

    fn live(turn_id: &str, state: &str) -> HarnessTurn {
        HarnessTurn {
            turn_id: turn_id.into(),
            state: state.into(),
            pid: Some(4242),
            group: Some(4242),
            deadline: None,
            code: None,
        }
    }

    #[test]
    fn agent_observation_checks_cancellation_at_each_turn() {
        let scratch = crate::supervise::Scratch::new("observe-cancel");
        let run = scratch.run_dir();
        let older = "01a1d069-0000-7000-8000-000000000001";
        let newer = "01a1d069-0000-7000-8000-000000000002";
        index::append(&run, "a", &start(older, 1)).unwrap();
        index::append(&run, "a", &start(newer, 2)).unwrap();

        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() == 2
        };
        let error =
            agent_with(&run, "a", &[], false, &[live(newer, "live")], &cancelled).unwrap_err();
        assert_eq!(error.diagnostic.code, Code::ApiDraining);
    }

    /// `agents status` names why a turn started, on the running turn and
    /// then on the last one: a supervisor's resume after a reload, beside
    /// the session it started in. A turn with no cause shows null.
    #[test]
    fn a_resumed_turn_names_its_cause_while_it_runs_and_after() {
        let scratch = crate::supervise::Scratch::new("observe-cause");
        let run = scratch.run_dir();
        let id = "01a1d069-0000-7000-8000-000000000002";
        let index::Line::Start(mut s) = start(id, 1) else {
            unreachable!()
        };
        s.cause = Some(crate::turn::RESUMED_AFTER_RESTART.into());
        s.session_start = Some(crate::turn::session::RESUMED.into());
        index::append(&run, "a", &index::Line::Start(s)).unwrap();

        let view = agent_with(&run, "a", &[], false, &[live(id, "live")], &|| false).unwrap();
        let current = view.current_turn.expect("current");
        assert_eq!(current.cause.as_deref(), Some("resumed_after_restart"));
        assert_eq!(current.session_start.as_deref(), Some("resumed"));

        let view = agent_with(&run, "a", &[], false, &[], &|| false).unwrap();
        let last = view.last_turn.expect("last");
        assert_eq!(last.cause.as_deref(), Some("resumed_after_restart"));
        assert_eq!(last.session_start.as_deref(), Some("resumed"));

        let other = "01a1d069-0000-7000-8000-000000000003";
        index::append(&run, "a", &start(other, 2)).unwrap();
        let view = agent_with(&run, "a", &[], false, &[live(other, "live")], &|| false).unwrap();
        assert_eq!(view.current_turn.expect("current").cause, None);
    }

    /// A turn whose launcher can't be shown running (gone by its start
    /// line here, as a sandboxed reader would see it) still runs while its live record
    /// is `live`; the record names the harness. Only `live` counts.
    #[test]
    fn a_live_record_keeps_a_turn_current_and_names_its_harness() {
        let scratch = crate::supervise::Scratch::new("observe-live");
        let run = scratch.run_dir();
        let id = "01a1d069-0000-7000-8000-000000000001";
        index::append(&run, "a", &start(id, 1)).unwrap();

        let view = agent_with(&run, "a", &[], false, &[], &|| false).unwrap();
        assert!(view.current_turn.is_none(), "{view:?}");
        assert_eq!(view.last_turn.expect("last").turn_id, id);
        for other in ["orphaned", "uncertain"] {
            let view = agent_with(&run, "a", &[], false, &[live(id, other)], &|| false).unwrap();
            assert!(view.current_turn.is_none(), "{other}: {view:?}");
        }
        let view =
            agent_with(&run, "a", &[], false, &[live("another", "live")], &|| false).unwrap();
        assert!(view.current_turn.is_none(), "{view:?}");

        let view = agent_with(&run, "a", &[], false, &[live(id, "live")], &|| false).unwrap();
        let current = view.current_turn.clone().expect("current");
        assert_eq!(current.turn_id, id);
        assert_eq!(current.number, 1);
        assert_eq!(current.harness_pid, Some(4242));
        assert_eq!(current.harness_group, Some(4242));
        assert_eq!(current.output_after, 0);
        assert_eq!(current.last_output_at, None, "no journal yet");
        assert!(view.last_turn.is_none(), "{view:?}");
        assert_eq!(view.follow_from, format!("{id}:0"));

        // A started harness with no output yet has no last output.
        let mut w = journal::Writer::create(&run, "a", id, 1).unwrap();
        w.harness_starting(mdkg_session::Harness::Claude).unwrap();
        let current = agent_with(&run, "a", &[], false, &[live(id, "live")], &|| false)
            .unwrap()
            .current_turn
            .expect("current");
        assert_eq!(current.output_after, 2);
        assert_eq!(current.last_output_at, None, "lifecycle isn't output");
        w.write("text", serde_json::json!({"text": "hi"}), false)
            .unwrap();
        let current = agent_with(&run, "a", &[], false, &[live(id, "live")], &|| false)
            .unwrap()
            .current_turn
            .expect("current");
        assert_eq!(current.output_after, 3);
        assert!(current.last_output_at.is_some(), "{current:?}");
    }
}
