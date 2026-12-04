//! Orchestrator handover. Graph checkpoints carry the author's summary;
//! the handover pin and retry receipts live beside the coordinator store.
mod destination;
mod render;
mod state;

use std::fs;
use std::path::{Path, PathBuf};

use mdkg_format::{Code, Digest};
use mdkg_graph::GraphError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Call, Report};
use destination::{Access, Destination};
use state::{Journal, Pin};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HandoverRequest {
    pub to: String,
    pub notes: String,
    pub summary_dir: String,
    #[serde(default)]
    pub repo: Vec<String>,
    #[serde(default, deserialize_with = "crate::op::count")]
    pub budget: Option<u64>,
    pub request_id: Option<String>,
    /// Preview while preserving coordinator data and graph caches. By default,
    /// a read of an idle WAL store may create an empty -wal file and a -shm index.
    /// --read-only creates no files and refuses with store.read_idle_wal
    /// if both WAL side files are absent. A live connection holding both open
    /// permits the full preview.
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub roleless: bool,
}

/// Read the recipient's saved pack without opening the coordinator. An
/// explicit goal, a live request or the absence of a pin selects a live read.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OrientRequest {
    pub goal: Option<String>,
    /// Render caller-visible coordination data while preserving records and
    /// graph caches. By default, SQLite may create an empty -wal file and a
    /// -shm index on an idle WAL store. --read-only creates no files and reports
    /// coordination sources unavailable (store.read_idle_wal) if both WAL
    /// side files are absent.
    /// A live connection holding both files open permits the full read.
    #[serde(default)]
    pub live: bool,
    #[serde(default, deserialize_with = "crate::op::count")]
    pub budget: Option<u64>,
}

/// The recipient's saved pack needs no coordinator read. With --live, with
/// --goal, or before the first handover, orient renders current caller-visible
/// data. Reads preserve the database schema, user_version, records, and graph
/// and pack caches. By default, SQLite may create an empty -wal file and a
/// -shm index on an idle WAL store.
/// --read-only creates no files. If both WAL side files are absent,
/// coordination sources show as unavailable (store.read_idle_wal).
/// A live connection holding both files open permits the full read.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct OrientData {
    pub markdown: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RepositoryResult {
    pub repo: PathBuf,
    pub title: String,
    pub prior_pin: Option<String>,
    pub role_lease: Option<String>,
    pub checkpoint: Option<String>,
    pub pin: Option<String>,
    pub message_id: Option<String>,
    pub release: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HandoverData {
    pub request_id: String,
    pub recipient: String,
    pub note: PathBuf,
    /// True for a validated preview. The database schema, user_version,
    /// records, and graph and pack caches stay unchanged. By default, SQLite
    /// may create an empty -wal file and a -shm index on an idle WAL store.
    /// --read-only creates no files and refuses the preview
    /// with store.read_idle_wal if both WAL side files are absent. A live
    /// connection holding both files open permits the full preview.
    pub dry_run: bool,
    pub repositories: Vec<RepositoryResult>,
}

fn invalid(text: impl Into<String>) -> GraphError {
    GraphError::usage(Code::UsageInvalidArguments, text.into())
}

fn io(path: &Path, error: impl std::fmt::Display) -> GraphError {
    GraphError::failure(Code::IoWriteFailed, format!("{}: {error}", path.display()))
}

fn read_error(path: &Path, error: impl std::fmt::Display) -> GraphError {
    GraphError::failure(Code::IoReadFailed, format!("{}: {error}", path.display()))
}

fn budget(value: Option<u64>) -> Result<usize, GraphError> {
    let n = usize::try_from(value.unwrap_or(20_000))
        .map_err(|_| invalid("budget exceeds this platform's size limit"))?;
    if n < mdkg_index::pack::MIN_BUDGET {
        return Err(invalid(format!(
            "budget must be at least {} tokens",
            mdkg_index::pack::MIN_BUDGET
        )));
    }
    Ok(n)
}

fn digest(bytes: &[u8]) -> String {
    Digest::of_bytes(bytes).to_string()
}

fn in_process<T>(run: impl FnOnce() -> Result<T, GraphError>) -> Result<T, GraphError> {
    mdkg_git::children::without_spawn(run)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?
}

pub(crate) fn orient(call: &Call, req: &OrientRequest) -> Report<OrientData> {
    let result = in_process(|| {
        let dest = Destination::open(call.top())?;
        let limit = budget(req.budget)?;
        // A pin is published after its checkpoint. Bind the immutable graph tip
        // after selecting the pin so it always contains that checkpoint.
        let pin = if req.goal.is_none() {
            dest.pin()?
        } else {
            None
        };
        dest.with_call(call, Access::Read, |child| {
            let markdown = match (req.goal.as_deref(), pin) {
                (Some(goal), _) => render::live(child, render::Seed::Goal(goal), limit, false)?,
                (None, Some(pin)) if req.live => render::live(child, render::Seed::Checkpoint(&pin.checkpoint), limit, false)?,
                (None, Some(pin)) => {
                    if Some(pin.recipient.as_str()) != child.actor() {
                        return Err(invalid("this snapshot is for its recipient; use orient --live for caller-visible work"));
                    }
                    if req.budget.is_some() {
                        return Err(invalid("--budget applies to a live render; use --live"));
                    }
                    render::check_pin(child, &pin.checkpoint)?;
                    dest.read_snapshot(&pin.checkpoint)?
                }
                (None, None) => render::live(child, render::Seed::Active, limit, false)?,
            };
            Ok(OrientData { markdown })
        })
    });
    crate::op::done(result.map(|d| (d, vec![])))
}

pub(crate) fn handover(call: &Call, req: &HandoverRequest) -> Report<HandoverData> {
    let mut progress = None;
    let result = in_process(|| execute(call, req, &mut progress));
    match result {
        Ok(data) => Report::ok(data),
        Err(e) => {
            let mut report = crate::op::failed(e);
            report.data = progress;
            report
        }
    }
}

fn execute(
    call: &Call,
    req: &HandoverRequest,
    progress: &mut Option<HandoverData>,
) -> Result<HandoverData, GraphError> {
    let actor = call
        .actor()
        .ok_or_else(|| invalid("handover needs a sender"))?;
    crate::actor::check_actor(&req.to).map_err(|e| {
        invalid(format!(
            "invalid --to recipient: {}",
            mdkg_graph::GraphError::from(e)
        ))
    })?;
    crate::mail::check_new_mailbox(&req.to)
        .map_err(|e| invalid(format!("invalid --to recipient: {e}")))?;
    if actor == req.to {
        return Err(invalid("--to recipient must differ from the sender"));
    }
    if call.graph()?.options.is_read_only() && !req.dry_run {
        return Err(invalid("handover requires a writable call or --dry-run"));
    }
    let limit = budget(req.budget)?;
    let plan = state::Plan::read(call, req, actor, limit)?;
    let id = req
        .request_id
        .clone()
        .unwrap_or_else(|| mdkg_format::Uuid7::now().to_string());
    state::check_id(&id)?;
    let origin = Destination::open(call.top())?;
    let ledger = origin.state.join(format!("request-{id}.json"));
    let mut journal = plan.preflight(call, &ledger, &id, progress)?;
    if req.dry_run {
        return Ok(journal.report(true));
    }
    let locks = state::lock_all(&origin, &plan.destinations)?;
    // Another invocation may have finished between preflight and locking.
    journal = plan.preflight(call, &ledger, &id, progress)?;
    *progress = Some(journal.report(false));
    // Taking each lock can create <common>/mdkg/handovers and its parent.
    // Their entries must survive before relying on the journal or a pin.
    call.fault("handover.state_parent_sync")?;
    for lock in &locks {
        for parent in lock.path().ancestors().skip(2).take(2) {
            state::sync_directory(parent)?;
        }
    }
    journal.save(&ledger)?;
    let result = publish(call, &plan, &ledger, &mut journal);
    *progress = Some(journal.report(false));
    result?;
    Ok(journal.report(false))
}

fn publish(
    call: &Call,
    plan: &state::Plan,
    ledger: &Path,
    journal: &mut Journal,
) -> Result<(), GraphError> {
    for (i, dest) in plan.destinations.iter().enumerate() {
        if journal.rows[i].result.message_id.is_some() {
            continue;
        }
        plan.check_live(call, dest, &journal.rows[i])?;
        if journal.rows[i].result.checkpoint.is_none() {
            call.fault(&format!("handover.checkpoint.{}", i + 1))?;
            let checkpoint = dest.checkpoint(call, &plan.summaries[i], &journal.rows[i])?;
            journal.rows[i].result.checkpoint = Some(checkpoint);
            journal.save(ledger)?;
        }
        let row = &mut journal.rows[i];
        let checkpoint = row.checkpoint()?.to_owned();
        // Once a reader can see the new pin, both its checkpoint and its
        // exact dated pack must already exist, even if the process stops.
        let snapshot = dest.snapshot(&checkpoint);
        if !snapshot.try_exists().map_err(|e| io(&snapshot, e))? {
            call.fault(&format!("handover.snapshot.{}", i + 1))?;
            let text = dest.with_call(call, Access::Read, |c| {
                render::live(c, render::Seed::Checkpoint(&checkpoint), plan.limit, true)
            })?;
            state::write(&snapshot, text.as_bytes())?;
        }
        let pin = Pin {
            checkpoint: checkpoint.clone(),
            request_id: journal.id.clone(),
            recipient: plan.recipient.clone(),
        };
        call.fault(&format!("handover.pin.{}", i + 1))?;
        dest.publish_pin(&pin, row.result.prior_pin.as_deref(), || {
            call.fault(&format!("handover.pin_sync.{}", i + 1))
        })?;
        row.result.pin = Some(checkpoint);
        journal.save(ledger)?;
    }
    let output = journal
        .note
        .parent()
        .ok_or_else(|| invalid("invalid notes path"))?;
    fs::create_dir_all(output).map_err(|e| io(output, e))?;
    for (i, dest) in plan.destinations.iter().enumerate() {
        let row = &journal.rows[i];
        let checkpoint = row.checkpoint()?;
        let pack = dest.read_snapshot(checkpoint)?;
        state::same_or_new(
            &output.join(format!("pack-{}.md", dest.name)),
            pack.as_bytes(),
        )?;
    }
    call.fault("handover.note")?;
    state::same_or_new(&journal.note, plan.start_note(journal)?.as_bytes())?;
    // A retry can find every note file already in place. Sync both the
    // contents and the new directory entry before delivering any mail.
    state::sync_directory(output)?;
    call.fault("handover.notes_parent_sync")?;
    state::sync_directory(
        output
            .parent()
            .ok_or_else(|| invalid("invalid notes directory"))?,
    )?;
    let mut first = None;
    for (i, dest) in plan.destinations.iter().enumerate() {
        if journal.rows[i].released {
            continue;
        }
        let result: Result<(), GraphError> = (|| {
            let row = &mut journal.rows[i];
            if row.result.message_id.is_none() {
                plan.check_live(call, dest, row)?;
                let checkpoint = row.checkpoint()?;
                let pack = dest.read_snapshot(checkpoint)?;
                dest.send(call, &plan.recipient, checkpoint, &row.mail_key, pack)?;
                row.result.message_id = Some(row.mail_key.clone());
                call.fault("handover.mail_receipt")?;
                journal.save(ledger)?;
            }
            let row = &mut journal.rows[i];
            row.result.release = if let Some(lease) = &row.result.role_lease {
                call.fault("handover.release")?;
                dest.release(call, lease)?
            } else {
                "not applicable".into()
            };
            row.released = true;
            journal.save(ledger)
        })();
        if let Err(mut err) = result {
            if journal.rows[i].result.message_id.is_some() && !journal.rows[i].released {
                journal.rows[i].result.release = "failed".into();
            }
            err.diagnostic
                .path
                .get_or_insert_with(|| dest.repo.display().to_string());
            first.get_or_insert(err);
        }
    }
    first.map_or(Ok(()), Err)
}
