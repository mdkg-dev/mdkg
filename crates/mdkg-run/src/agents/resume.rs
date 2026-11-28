//! `agents resume <agent>`: lets the threads the loop guard paused run
//! again, one (`thread`) or all of an agent's, and recovers a supervisor's
//! durable progress that an unfinished invocation left behind: retained as
//! it is, or with its full context in an immutable archive
//! (`archive_context`), once `store` confirms the physical store a foreign
//! record names. For an interactive receiver without `thread`, it also
//! resets the receiver's route, so the next primary prompt selects one.

use std::path::{Path, PathBuf};

use crate::receiver;
use crate::supervise::{self, Guard};
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use mdkg_session::state;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use mdkg_api::agents::{bad_agent, graph_id, run_error};
use mdkg_api::{Call, op};

/// What to resume: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeRequest {
    /// The agent's name (its actor id).
    pub agent: String,
    /// Clear only this loop-guard thread. Without it, an interactive
    /// receiver also waits for a new primary prompt to select its route.
    #[serde(default)]
    pub thread: Option<String>,
    /// Confirm the current physical store when retaining a foreign record.
    #[serde(default)]
    pub store: Option<String>,
    /// Preserve full recovery context in an immutable archive.
    #[serde(default)]
    pub archive_context: bool,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ResumeData {
    pub agent: String,
    /// The threads let run again.
    pub resumed: Vec<String>,
    pub waiting_for_prompt: bool,
    /// Exact pre-recovery record shown before mutation, retained as context.
    pub progress_before: Option<Value>,
    pub recovery_archive: Option<PathBuf>,
}

/// `agents resume` on the call's graph: refused outside a git repository
/// ([`in_repository`]) and on a read-only graph (its guard, progress and
/// route writes are outside the store the read-only switch guards; the
/// CLI refuses `--read-only` for it before any call), then [`resume`]d.
/// Its mail runs through the `mdkg` program the launcher names to its
/// agents ([`crate::program::this_binary`]).
///
/// Nothing is printed here: the supervisor record locked before any
/// recovery is `progress_before`, and a host shows it ([`RECOVERY_METADATA`]
/// is the CLI's line). A recovery that fails after the lock still answers
/// that record, in its failure's data ([`resume`]), so it's never lost.
pub(crate) fn handle(call: &Call, req: &ResumeRequest) -> Report<ResumeData> {
    // As the command always checked: the name, then the repository.
    let checked = state::check_name(&req.agent)
        .map_err(run_error)
        .and_then(|()| in_repository(call))
        .and_then(|()| writable(call));
    match checked {
        Ok(()) => resume(call.root(), call.top(), &crate::program::this_binary(), req),
        Err(e) => op::failed(e),
    }
}

/// What the CLI's stderr line showing a supervisor's locked record starts
/// with, before the result or the error.
pub const RECOVERY_METADATA: &str = "supervisor recovery metadata: ";

/// The checkout's repository, refused as the command has always refused
/// it ([`mdkg_api::leases::repo::Repo::open`]: git's own message, with the
/// hint that coordination needs a repository).
fn in_repository(call: &Call) -> Result<(), GraphError> {
    mdkg_api::leases::repo::Repo::open(call.top(), None, None).map(|_| ())
}

/// A read-only graph changes nothing, so it resumes nothing.
fn writable(call: &Call) -> Result<(), GraphError> {
    if !call.read_only() {
        return Ok(());
    }
    Err(GraphError::usage(
        Code::StoreReadOnly,
        "agents resume writes the loop guard, the supervisor's progress and a receiver's \
         route, and the graph is open read-only; nothing was written",
    )
    .with_hint("resume it on a graph opened for writes"))
}

/// [`handle`] on the graph at `root`, in the checkout `top`; `program` is
/// the `mdkg` an interactive receiver's mail runs. A recovery that fails
/// after it locked the supervisor's record answers its failure with
/// [`ResumeData`] too, holding that record and any archive already written,
/// so a host can show the record before the error, as the CLI does.
fn resume(root: &Path, top: &Path, program: &Path, req: &ResumeRequest) -> Report<ResumeData> {
    let mut partial = ResumeData {
        agent: req.agent.clone(),
        resumed: Vec::new(),
        waiting_for_prompt: false,
        progress_before: None,
        recovery_archive: None,
    };
    match recover(root, top, program, req, &mut partial) {
        Ok(data) => Report::ok(data),
        Err(e) => {
            let mut failed = op::failed(e);
            if partial.progress_before.is_some() {
                failed.data = Some(partial);
            }
            failed
        }
    }
}

/// [`resume`]'s work. `partial` gets the supervisor record it locked,
/// before any recovery, guard reset or route mutation, and the archive
/// once one is written.
fn recover(
    root: &Path,
    top: &Path,
    program: &Path,
    req: &ResumeRequest,
    partial: &mut ResumeData,
) -> Result<ResumeData, GraphError> {
    let (agent, thread, store) = (
        req.agent.as_str(),
        req.thread.as_deref(),
        req.store.as_deref(),
    );
    let archive_context = req.archive_context;
    let dir = state::run_dir(top).map_err(run_error)?;
    let common = mdkg_git::common_dir(top)
        .map_err(|e| run_error(mdkg_session::RunError::io("can't find git common dir", e)))?;
    let graph = graph_id(root, top)?;
    let view = mdkg_session::progress::inspect_recovery(&dir, graph, agent).map_err(run_error)?;
    if thread.is_some() && (store.is_some() || archive_context) {
        return Err(bad_agent(agent, "--thread cannot recover durable progress"));
    }
    if let Some(view) = &view {
        if let Some(error) = &view.archive_problem {
            return Err(run_error(error.clone()));
        }
        if store.is_some_and(|id| id != view.current_store_id()) {
            return Err(bad_agent(
                agent,
                format!(
                    "store confirmation does not match current {}",
                    view.current_store_id()
                ),
            ));
        }
        if store.is_none() {
            view.require_current_store().map_err(run_error)?;
        }
        if thread.is_some() {
            view.record.require_ready().map_err(run_error)?;
        }
    } else if store.is_some() || archive_context {
        return Err(bad_agent(agent, "no supervisor progress to recover"));
    }
    let mut saved = if thread.is_none() && view.is_some() {
        Some(supervise::progress::Locked::open_for_resume(&dir, graph, agent).map_err(run_error)?)
    } else {
        None
    };
    // Locking re-reads and validates the record. Keep that exact snapshot,
    // taken before any recovery, guard reset, or receiver route mutation.
    let progress_before = saved
        .as_ref()
        .and_then(|s| s.record())
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| bad_agent(agent, e))?;
    partial.progress_before.clone_from(&progress_before);
    let mut recovery_archive = None;
    let interactive =
        receiver::mode(root, &dir, agent).map_err(run_error)? == receiver::Mode::Interactive;
    if view.is_none()
        && state::load::<crate::AgentState>(&dir, agent)
            .map_err(run_error)?
            .is_none()
        && !match receiver::route::read(&common, agent) {
            Ok(route) => {
                route.is_some()
                    || (interactive
                        && thread.is_none()
                        && receiver::route::actors(&common)
                            .iter()
                            .any(|name| name == agent))
            }
            // Existence only, never dispatch authority: an explicit complete
            // reset may preserve damaged evidence under the run/route locks.
            Err(_) if interactive && thread.is_none() => receiver::route::actors(&common)
                .iter()
                .any(|name| name == agent),
            Err(e) => return Err(run_error(e)),
        }
    {
        return Err(
            GraphError::not_found(Code::RunUnknownAgent, "no agent has that name yet")
                .with_hint(format!("`{BIN} agents status` lists the agents")),
        );
    }
    if let Some(saved) = &mut saved {
        let recovered = if archive_context {
            saved.archive_context(store)
        } else {
            saved.resume(store)
        }
        .map_err(run_error)?;
        recovery_archive = recovered.archive;
        partial.recovery_archive.clone_from(&recovery_archive);
    }
    let clear_guard = || {
        Guard::update(&dir, agent, true, |g| {
            let resumed = match thread {
                Some(t) => g
                    .threads
                    .contains_key(t)
                    .then(|| t.to_string())
                    .into_iter()
                    .collect(),
                None => g.threads.keys().cloned().collect(),
            };
            g.clear(thread);
            Ok(resumed)
        })
    };
    let waiting_for_prompt = interactive && thread.is_none();
    let resumed = if interactive {
        // Serialize reset with the whole queue attempt, not only its route
        // write. A reset cannot revoke the route after reservation but before
        // the dispatcher launches its already-admitted submission.
        let mut mail = crate::CliMail::new(program.to_path_buf(), root.to_path_buf(), agent.into());
        mail.trusted_common = Some(common.clone());
        mail.trusted_worktree = Some(top.to_path_buf());
        receiver::with_mode(&mut mail, root, &dir, agent, top, |mode, _| {
            if mode != receiver::Mode::Interactive {
                return Err(mdkg_session::RunError::failure(
                    "run.unknown_agent",
                    "actor mode changed; retry resume",
                ));
            }
            if waiting_for_prompt {
                receiver::route::reset(&common, agent)?;
            }
            clear_guard()
        })
        .map_err(run_error)?
    } else {
        clear_guard().map_err(run_error)?
    };
    Ok(ResumeData {
        agent: agent.into(),
        resumed,
        waiting_for_prompt,
        progress_before,
        recovery_archive,
    })
}
