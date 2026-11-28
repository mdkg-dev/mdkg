//! `end` (the edd's turn.end): closes a turn in the kernel's order, A7's:
//! the shows a launcher-side failure takes back, `turn.ended` in the
//! journal, durable progress, the receipt, the index's end line, then the
//! run lease and the agent's clean path leases. A failed write never undoes
//! an earlier one, and never changes the turn's result.

use std::fs;
use std::path::Path;

use super::Turn;
use crate::mail::LauncherMail;
use crate::state::AgentState;
use crate::turn::{TurnReport, index, otlp, receipt, release_turn, remove_turn_files};
use mdkg_session::error::RunError;
use mdkg_session::journal;

/// What `end` hands back: the turn's report with its receipt attached, and
/// the two later steps' results, each kept apart so the runner reports them
/// in today's order.
pub(crate) struct Closed {
    pub(crate) report: Result<TurnReport, RunError>,
    /// Durable progress's completion (D6).
    pub(crate) completed: Result<(), RunError>,
    /// The run lease's release.
    pub(crate) released: Result<(), RunError>,
}

/// The outcome an indexed attempt ends with: its report's, `failed` when
/// its harness run returned an error, `not_started` when nothing spawned.
fn indexed_outcome(
    result: &Result<TurnReport, RunError>,
    journal: Option<&journal::Writer>,
    spawned: bool,
) -> String {
    match result {
        Ok(report) => serde_json::to_value(report.outcome)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "ran".into()),
        // `agents stop --now` interrupted it: stopped, not failed.
        Err(e) if e.code == mdkg_session::error::CODE_STOPPED => "stopped".into(),
        Err(_) if spawned || journal.is_some_and(journal::Writer::harness_started) => {
            "failed".into()
        }
        Err(_) => "not_started".into(),
    }
}

/// What a stopped turn's clean lease release did, in a few words: the
/// leases released, and those kept, each with the reason.
fn stopped_leases(done: &mdkg_session::mail::CleanRelease) -> String {
    let released = if done.released.is_empty() {
        "no lease released".to_string()
    } else {
        format!("released {}", done.released.join(", "))
    };
    let kept = done
        .kept
        .iter()
        .map(|(scope, why)| format!("{scope} ({why})"))
        .collect::<Vec<_>>();
    let kept = if kept.is_empty() {
        "none kept".to_string()
    } else {
        format!("kept {}", kept.join(", "))
    };
    mdkg_session::digest::clean(&format!("{released}; {kept}"))
}

/// Closes `lifecycle`'s turn with the runner's `result`.
pub(crate) fn end(
    mail: &mut dyn LauncherMail,
    dir: &Path,
    agent: &mut AgentState,
    lifecycle: &mut Turn<'_, '_>,
    mut result: Result<TurnReport, RunError>,
) -> Closed {
    // A show stands only when the turn failed because of what it ran; a
    // launcher-side failure (the turn lease lost, run.mail_failed, journal
    // or receipt I/O, a timeout) takes it back, so load alone never sets
    // mail aside (dec-01a18ee0 item 8). Still under the turn lease. A
    // failed write of the take-back is accepted, like the window a
    // launcher crash leaves: the show stays counted, so it takes that
    // failure on top of two earlier counted shows to set the mail aside.
    // A set-aside acks only once its fault to `reports_to` is recorded:
    // sent, or kept as a local pending file with a warning when the send
    // fails (orchestrator #19789).
    if result.is_err() && !lifecycle.own_failure && !lifecycle.counted.is_empty() {
        let mut shows = mdkg_session::state::Shows::load(dir, &agent.spec.name);
        shows.unshown(&lifecycle.counted);
        if let Err(e) = shows.save(dir, &agent.spec.name) {
            eprintln!(
                "warning: can't take back the mail's shows: {}",
                mdkg_session::digest::terminal_safe(&e.message)
            );
        }
    }
    // A7's order after the harness: `turn.ended` to the journal, the
    // receipt, D6 completion, then the index's end line. A failed write
    // never undoes an earlier one, and never changes the turn's result.
    let outcome = indexed_outcome(
        &result,
        lifecycle.journal.as_ref(),
        !lifecycle.process_exits.is_empty(),
    );
    if let Some(journal) = lifecycle.journal.as_mut()
        && let Err(e) = journal.ended(&outcome)
    {
        eprintln!(
            "warning: {}",
            mdkg_session::digest::terminal_safe(&e.message)
        );
    }
    // Save the held result before release. A release error cannot undo a
    // successful turn's count, and a failed save must still release the lease.
    let completed = if let Some(watch) = lifecycle.watch.as_mut() {
        watch
            .complete(
                &result,
                lifecycle.recovery_in_prompt && lifecycle.prompt_delivered,
            )
            .map(|_| ())
    } else {
        Ok(())
    };
    // The turn's usage, from its receipt, for its spans.
    let usage = lifecycle.receipt.as_ref().and_then(|r| r.usage.clone());
    if let Some(admission) = lifecycle.receipt.take() {
        let status = admission.finish(mail, dir, agent, &result, &lifecycle.process_exits);
        // Only a durable full receipt may replace the fallback output. Keep
        // protection if retention or D6 completion failed. A failed harness
        // retains its logs until the next success, as before.
        if status.path.is_some()
            && completed.is_ok()
            && let Some((turns, keep)) = lifecycle.cleanup.take()
            && fs::remove_file(keep).is_ok()
            && let Ok(report) = &mut result
        {
            remove_turn_files(&turns);
            report.logs = None;
        }
        lifecycle.receipt_status = Some(status.clone());
        receipt::delivery::attach(&mut result, status);
    }
    // The turn's spans, once its journal and receipt are written: the
    // export never changes the turn's result.
    if let (Some(cfg), Some(turn_id)) = (lifecycle.telemetry.as_ref(), &lifecycle.indexed) {
        let role = serde_json::to_value(agent.spec.role).ok();
        let info = otlp::TurnInfo {
            agent: &agent.spec.name,
            role: role.as_ref().and_then(|r| r.as_str()).unwrap_or_default(),
            harness: agent.spec.harness.as_str(),
            turn_id,
            outcome: &outcome,
            session: agent.session.as_deref(),
            usage: usage.as_ref(),
        };
        if let Err(e) = otlp::export(cfg, dir, &info) {
            eprintln!("warning: {}", mdkg_session::digest::terminal_safe(&e));
        }
    }
    if let Some(turn_id) = lifecycle.indexed.take()
        && let Err(e) = index::append(
            dir,
            &agent.spec.name,
            &index::Line::End(index::End {
                turn_id,
                ended_at: mdkg_format::time::rfc3339_ms(mdkg_format::time::now_ms()),
                outcome,
            }),
        )
    {
        eprintln!(
            "warning: {}",
            mdkg_session::digest::terminal_safe(&e.message)
        );
    }
    let released = release_turn(mail, dir, &agent.spec.name);
    // Then the agent's clean path leases go, as the agent in its worktree
    // (step 5; orchestrator, #12639): a file lease protects uncommitted
    // edits only, so one on a file the turn committed doesn't wait out its
    // term. After the turn lease, whatever the turn's end. A failed
    // release warns and is recorded, so the supervisor tries it again
    // between turns (friction 148): a busy store that failed the turn's
    // end mustn't leave its path leases held until they expire.
    if lifecycle.claimed {
        match mdkg_git::toplevel(&agent.spec.cwd) {
            Err(e) => eprintln!(
                "warning: can't release {}'s clean leases: {}",
                mdkg_session::digest::clean(&agent.spec.name),
                mdkg_session::digest::terminal_safe(
                    &RunError::io("can't find the agent's worktree", e).message
                )
            ),
            Ok(top) => {
                let done = crate::turn::release_clean_noted(mail, dir, &agent.spec.name, &top);
                // A turn `agents stop --now` interrupted also lets go of
                // the leases it committed in the last 30 minutes, which
                // `--clean` keeps for a turn that comes back, and names
                // what it released and every path lease it kept.
                if let Err(e) = result.as_mut()
                    && e.code == mdkg_session::error::CODE_STOPPED
                {
                    let committed = mail.release_committed(&agent.spec.name, &top);
                    let note = match (done, committed) {
                        (Some(clean), Ok(committed)) => stopped_leases(&clean.then(committed)),
                        (Some(clean), Err(w)) => format!(
                            "{}; can't release its committed leases: {}",
                            stopped_leases(&clean),
                            mdkg_session::digest::clean(&w.message)
                        ),
                        (None, Ok(committed)) => stopped_leases(&committed),
                        (None, Err(_)) => "its leases weren't released".to_string(),
                    };
                    e.message = format!("{}; {note}", e.message);
                }
            }
        }
    }
    Closed {
        report: result,
        completed,
        released,
    }
}
