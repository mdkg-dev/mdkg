//! `agents turns <agent>`: an agent's turns from its turn index, newest
//! first, a page at a time (`limit`, `before`), or one turn (`turn`). Each
//! turn's state and outcome are derived from its evidence as `agents logs`
//! derives them: the receipt, the index's end line, the journal's
//! `turn.ended`, then a live launcher. Reads only.

use std::path::{Path, PathBuf};

use crate::supervise::registry;
use crate::turn::index::{self, Entry};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::{GraphRef as _, Report};
use mdkg_session::journal;
use mdkg_session::state;
use serde::{Deserialize, Serialize};

use super::config;
use mdkg_api::agents::{configured, in_git, known, run_error, unknown_agent};
use mdkg_api::{Call, op};

/// The most turns one page holds.
pub const MAX_LIMIT: u64 = 500;
const DEFAULT_LIMIT: u64 = 50;

/// `agents turns`' request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TurnsRequest {
    /// The agent's name.
    pub agent: String,
    /// At most this many turns, newest first (default 50, at most 500).
    #[serde(default, deserialize_with = "op::count")]
    #[schemars(with = "Option<u64>")]
    pub limit: Option<u64>,
    /// Only turns numbered below N: the last page's `next_before`.
    #[serde(default, deserialize_with = "op::count")]
    #[schemars(with = "Option<u64>")]
    pub before: Option<u64>,
    /// Only turn number N.
    #[serde(default, deserialize_with = "op::count")]
    #[schemars(with = "Option<u64>")]
    pub turn: Option<u64>,
}

/// One turn.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TurnRow {
    /// The turn's id, a UUID: `agents logs <agent> --turn <turn_id>`.
    pub turn_id: String,
    /// Its number within the agent, from 1; never reused.
    pub number: u64,
    /// When its attempt was admitted (RFC 3339, UTC).
    pub started: String,
    /// When it ended, if its evidence records that.
    pub ended: Option<String>,
    /// `running`, `ended` or `interrupted`.
    pub state: String,
    /// Once it isn't running: `replied`, `no_reply`, `ran`, `idle`, `dry_run`,
    /// `failed`, `interrupted` or `not_started`; an open set. Null while
    /// running, or when no evidence names one.
    pub outcome: Option<String>,
    /// Its retained receipt, its lasting record; null when there's none
    /// (yet, or any more).
    pub receipt: Option<PathBuf>,
    /// The turn's own usage from its receipt: tokens and cost of this turn
    /// alone, the session's running totals and id, the model, effort,
    /// start, end and duration, and `breakdown` saying why a part is null.
    /// Null when the receipt has none (an older receipt, or a turn whose
    /// harness never started).
    pub usage: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TurnsData {
    pub agent: String,
    /// Newest first.
    pub turns: Vec<TurnRow>,
    /// Pass as `--before` for the next, older page; null on the last page
    /// and with `--turn`.
    pub next_before: Option<u64>,
}

fn row(dir: &Path, agent: &str, entry: &Entry) -> TurnRow {
    let id = &entry.start.turn_id;
    // The journal only when the index alone can't settle it.
    let events = entry
        .end
        .is_none()
        .then(|| journal::read(dir, agent, id).ok().flatten())
        .flatten();
    let derived = index::derive(dir, agent, entry, events.as_deref(), index::launcher_alive);
    let receipt = index::receipt_path(dir, agent, id);
    let usage = receipt_usage(&receipt);
    TurnRow {
        turn_id: id.clone(),
        number: entry.start.number,
        started: entry.start.started_at.clone(),
        ended: derived.ended_at,
        state: derived.state.into(),
        outcome: derived.outcome,
        receipt: receipt.is_file().then_some(receipt),
        usage,
    }
}

/// The most bytes of a receipt read for its usage: receipts are at most
/// 4 MiB.
const MAX_RECEIPT_BYTES: u64 = 4 << 20;

/// A retained receipt's `usage` block: from its first JSON line, the
/// receipt's data. None for a missing or unreadable receipt, or one
/// without the block.
fn receipt_usage(path: &Path) -> Option<serde_json::Value> {
    use std::io::Read as _;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut text = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_RECEIPT_BYTES)
        .read_to_end(&mut text)
        .ok()?;
    let text = String::from_utf8_lossy(&text);
    let line = text.lines().find(|l| l.starts_with('{'))?;
    let mut data: serde_json::Value = serde_json::from_str(line).ok()?;
    Some(data.get_mut("usage")?.take()).filter(serde_json::Value::is_object)
}

/// `agents turns` on the call's graph: a page of the agent's turns, or the
/// one `turn` names.
pub(crate) fn handle(call: &Call, req: &TurnsRequest) -> Report<TurnsData> {
    turns(call, req).map_or_else(op::failed, Report::ok)
}

fn turns(call: &Call, req: &TurnsRequest) -> Result<TurnsData, GraphError> {
    in_git(call)?;
    let agent = &req.agent;
    state::check_name(agent).map_err(run_error)?;
    if req.before.is_some() && req.turn.is_some() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "`before` and `turn` don't go together: a page, or one turn",
        ));
    }
    let limit = req.limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return Err(GraphError::usage(
            Code::UsageBadValue,
            format!("--limit takes 1 to {MAX_LIMIT}"),
        ));
    }
    let dir = state::run_dir(call.top()).map_err(run_error)?;
    let index = index::read(&dir, agent).map_err(run_error)?;
    if index.entries.is_empty() {
        let (found, _) = registry::list(&dir).unwrap_or_default();
        let defined = found.iter().any(|f| f.record.agents.contains_key(agent))
            || known(&dir).contains(agent)
            || configured(&config(call.root())?.effective.values).contains(agent);
        if !defined {
            return Err(unknown_agent(agent));
        }
    }
    if let Some(n) = req.turn {
        let entry = index.by_number(n).ok_or_else(|| {
            GraphError::new(
                ErrorKind::NotFound,
                Diagnostic::error(Code::ApiUnknownResource, format!("{agent} has no turn {n}")),
            )
            .with_hint(format!("list them with `agents turns {agent}`"))
        })?;
        return Ok(TurnsData {
            agent: agent.clone(),
            turns: vec![row(&dir, agent, entry)],
            next_before: None,
        });
    }
    let mut older = index
        .entries
        .iter()
        .rev()
        .filter(|e| req.before.is_none_or(|b| e.start.number < b));
    let page: Vec<&Entry> = older
        .by_ref()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .collect();
    let next_before = match (older.next(), page.last()) {
        (Some(_), Some(last)) => Some(last.start.number),
        _ => None,
    };
    Ok(TurnsData {
        agent: agent.clone(),
        turns: page.into_iter().map(|e| row(&dir, agent, e)).collect(),
        next_before,
    })
}
