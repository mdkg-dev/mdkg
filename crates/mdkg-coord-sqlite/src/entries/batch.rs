//! Batched read-only gate and landing queries over one transaction and one
//! read-only store handle.
//!
//! Loads entries and per-node watermarks in bounded `IN (...)` chunks,
//! captures the store-wide `entry_events` watermark `upto` in the same read
//! transaction, and evaluates every requested node with the exact same logic as
//! scalar [`Store::entry_gate_from`] and [`Store::entry_landing`].

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, params_from_iter};
use serde_json::Value;

use super::gate::{Containment, Gate, GateFailure, evaluate_gate};
use super::landing::LandingResidue;
use super::rounds::Starts;
use super::rows::row_of;
use super::{Entry, EntryError, Env, RequirementKey, ms};
use crate::store::Store;

#[path = "pending_wave.rs"]
pub mod pending_wave;
use pending_wave::{Proof, Refusal, Request};

/// Maximum bind parameters per SQLite `IN (...)` chunk (comfortably below
/// SQLite's historical 999-parameter default).
const CHUNK_SIZE: usize = 500;

/// One node's gate query in a batched [`Store::entry_gates`] call.
#[derive(Debug, Clone, Copy)]
pub struct GateQuery<'a> {
    /// Lowercase node UUID.
    pub node_uuid: &'a str,
    /// Active requirements from the node's body.
    pub requirements: &'a [RequirementKey],
    /// Full lowercase commit SHA to evaluate the gate at.
    pub at: &'a str,
}

/// Historical merge-target context for a batched gate evaluation when `--at`
/// names a commit brought into `HEAD` (`top`) by one or more merges (`merges`,
/// oldest first).
#[derive(Debug, Clone, Copy)]
pub struct HistoricalContext<'a> {
    /// Full lowercase commit SHA requested by `--at`.
    pub head: &'a str,
    /// Full lowercase commit SHA of `HEAD` (`top`).
    pub top: &'a str,
    /// Merges that brought `head` into `top`, oldest first (non-empty).
    pub merges: &'a [String],
}

/// One node's resolved historical target and [`Gate`] verdict from
/// [`Store::entry_gates_with_history`].
#[derive(Debug, Clone)]
pub struct EvaluatedGate {
    /// Commit SHA the gate was evaluated at (the chosen merge or `query.at`).
    pub at: String,
    /// Requested topic head SHA when evaluated at a merge; `None` otherwise.
    pub head: Option<String>,
    pub gate: Gate,
    /// Requested proof or an actionable refusal. Neither changes the gate.
    pub pending_wave: Option<Result<Proof, Refusal>>,
}

/// Result of a historical-aware batched gate read: the store-wide
/// `entry_events` watermark and one [`EvaluatedGate`] per query in input order.
#[derive(Debug, Clone, Default)]
pub struct HistoricalGateBatch {
    /// Store-wide `MAX(seq)` from `entry_events` in the batch's snapshot
    /// transaction (`0` when no entry events exist yet).
    pub upto: u64,
    pub gates: Vec<EvaluatedGate>,
}

/// Result of a batched gate read: the store-wide `entry_events` watermark and
/// one [`Gate`] per query, in the input order.
#[derive(Debug, Clone, Default)]
pub struct GateBatch {
    /// Store-wide `MAX(seq)` from `entry_events` in the batch's snapshot
    /// transaction (`0` when no entry events exist yet).
    pub upto: u64,
    pub gates: Vec<Gate>,
}

/// One node's landing query in a batched [`Store::entry_landings`] call.
#[derive(Debug, Clone, Copy)]
pub struct LandingQuery<'a> {
    /// Lowercase node UUID.
    pub node_uuid: &'a str,
    /// Full lowercase commit SHA to evaluate landings at.
    pub at: &'a str,
}

/// Result of a batched landing read: the store-wide `entry_events` watermark
/// and one optional [`LandingResidue`] per query, in the input order.
#[derive(Debug, Clone, Default)]
pub struct LandingBatch {
    /// Store-wide `MAX(seq)` from `entry_events` in the batch's snapshot
    /// transaction (`0` when no entry events exist yet).
    pub upto: u64,
    pub landings: Vec<Option<LandingResidue>>,
}

/// Evaluates a gate for a node when no coordinator store exists yet (empty
/// ledger, `upto = 0`), matching [`evaluate_gate`] over zero entries without
/// creating or touching any SQLite file.
pub fn evaluate_empty_gate(requirements: &[RequirementKey]) -> Gate {
    let mut gate = Gate::default();
    if !requirements.is_empty() {
        gate.failures.push(GateFailure {
            condition: 4,
            reason: "requirements_open",
            items: requirements.iter().map(|r| r.id.clone()).collect(),
            residual: true,
            hint: super::reqs::duplicate_hint(requirements).unwrap_or_else(|| {
                "a reviewer marks each requirement met, a coordinator waives it, or, for one \
                 a review left unmet, a worker attests the fix commits made after that verdict \
                 (`entry attest R<n> --commits <sha>,...`), each lands in a main tip, and a \
                 closed round's walk from an anchored one is in this head's history"
                    .into()
            }),
            data: Value::Null,
        });
    }
    gate
}

impl Store {
    /// Evaluates [`Self::entry_gate`] for every query in `queries` inside one
    /// read transaction, returning each gate in input order alongside the
    /// transaction's global `entry_events` watermark (`upto`).
    pub fn entry_gates(
        &self,
        queries: &[GateQuery<'_>],
        env: &dyn Env,
    ) -> Result<GateBatch, EntryError> {
        self.entry_gates_from(queries, env, Starts::AtGate)
    }

    /// [`Self::entry_gates`] with explicit [`Starts`].
    pub fn entry_gates_from(
        &self,
        queries: &[GateQuery<'_>],
        env: &dyn Env,
        starts: Starts,
    ) -> Result<GateBatch, EntryError> {
        let batch = self.entry_gates_with_history(queries, None, env, starts)?;
        Ok(GateBatch {
            upto: batch.upto,
            gates: batch.gates.into_iter().map(|g| g.gate).collect(),
        })
    }

    /// Evaluates gates for every query in `queries` inside ONE read-only
    /// snapshot transaction, pinning historical target selection
    /// (`Starts::Stored` at `top` and merge selection across `merges`), final
    /// verdict computation (`starts`), repeated task IDs, and the store-wide
    /// `MAX(seq)` watermark (`upto`) to the exact same SQLite snapshot.
    pub fn entry_gates_with_history(
        &self,
        queries: &[GateQuery<'_>],
        history: Option<HistoricalContext<'_>>,
        env: &dyn Env,
        starts: Starts,
    ) -> Result<HistoricalGateBatch, EntryError> {
        self.entry_gates_with_history_in(queries, history, env, starts, None)
    }

    /// Scalar preflight uses the same snapshot and historical selection as a
    /// normal gate. Explicit input is retained to reject implicit or short at.
    pub fn entry_gate_with_pending_wave(
        &self,
        query: GateQuery<'_>,
        history: Option<HistoricalContext<'_>>,
        env: &dyn Env,
        request: Request<'_>,
    ) -> Result<HistoricalGateBatch, EntryError> {
        self.entry_gates_with_history_in(&[query], history, env, Starts::AtGate, Some(request))
    }

    fn entry_gates_with_history_in(
        &self,
        queries: &[GateQuery<'_>],
        history: Option<HistoricalContext<'_>>,
        env: &dyn Env,
        starts: Starts,
        request: Option<Request<'_>>,
    ) -> Result<HistoricalGateBatch, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let global_upto = global_entry_upto(&tx)?;
        if queries.is_empty() {
            return Ok(HistoricalGateBatch {
                upto: global_upto,
                gates: Vec::new(),
            });
        }
        let unique = unique_uuids(queries.iter().map(|q| q.node_uuid));
        let by_node = load_entries_batched(&tx, &unique)?;
        let upto_by_node = load_uptos_batched(&tx, &unique)?;
        let mut gates = Vec::with_capacity(queries.len());
        for query in queries {
            let entries = by_node.get(query.node_uuid).map_or(&[][..], Vec::as_slice);
            let node_upto = upto_by_node.get(query.node_uuid).copied().unwrap_or(0);
            let (eval_at, reported_head) = match history {
                Some(hist) if !hist.merges.is_empty() => {
                    let stored_at_top = evaluate_gate(
                        entries,
                        query.requirements,
                        hist.top,
                        node_upto,
                        env,
                        &tx,
                        Starts::Stored,
                    )?;
                    let merge = if let Some((_, f)) = stored_at_top.range
                        && !env.contains(&f, hist.head)?
                    {
                        None
                    } else if hist.merges.len() > 1 {
                        let mut chosen = None;
                        for m in hist.merges {
                            let candidate = evaluate_gate(
                                entries,
                                query.requirements,
                                m,
                                node_upto,
                                env,
                                &tx,
                                Starts::Stored,
                            )?;
                            if candidate.ok() {
                                chosen = Some(m.clone());
                                break;
                            }
                        }
                        Some(chosen.unwrap_or_else(|| hist.merges[0].clone()))
                    } else {
                        Some(hist.merges[0].clone())
                    };
                    match merge {
                        Some(m) => (m, Some(hist.head.to_string())),
                        None => (query.at.to_string(), None),
                    }
                }
                _ => (query.at.to_string(), None),
            };
            let gate = evaluate_gate(
                entries,
                query.requirements,
                &eval_at,
                node_upto,
                env,
                &tx,
                starts,
            )?;
            let pending_wave = request
                .map(|req| req.prove(&tx, env, entries, &gate, &eval_at, reported_head.is_some()));
            gates.push(EvaluatedGate {
                pending_wave,
                at: eval_at,
                head: reported_head,
                gate,
            });
        }
        Ok(HistoricalGateBatch {
            upto: global_upto,
            gates,
        })
    }

    /// Evaluates [`Self::entry_landing`] for every query in `queries` inside
    /// one read transaction, returning each landing result in input order
    /// alongside the transaction's global `entry_events` watermark (`upto`).
    pub fn entry_landings(
        &self,
        queries: &[LandingQuery<'_>],
        env: &dyn Env,
    ) -> Result<LandingBatch, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let global_upto = global_entry_upto(&tx)?;
        if queries.is_empty() {
            return Ok(LandingBatch {
                upto: global_upto,
                landings: Vec::new(),
            });
        }
        let unique = unique_uuids(queries.iter().map(|q| q.node_uuid));
        let by_node = load_entries_batched(&tx, &unique)?;
        let mut landings = Vec::with_capacity(queries.len());
        for query in queries {
            let entries = by_node.get(query.node_uuid).map_or(&[][..], Vec::as_slice);
            let found = Containment::new(entries, query.at, env, &tx, Starts::AtGate)?.landed()?;
            landings.push(found);
        }
        Ok(LandingBatch {
            upto: global_upto,
            landings,
        })
    }

    /// Runs [`Self::entry_gates`] against `path` through
    /// [`Self::with_read_only_snapshot`] so a cold idle WAL store is read
    /// immutably with zero `-wal`/`-shm` sidecar writes (even under explicit
    /// read-only policy), and an absent store returns `Ok(None)` without
    /// creating any file.
    pub fn entry_gates_read_only(
        path: &Path,
        queries: &[GateQuery<'_>],
        env: &dyn Env,
    ) -> Result<Option<GateBatch>, EntryError> {
        Self::with_read_only_snapshot(path, |store| Ok(store.entry_gates(queries, env)))?
            .transpose()
    }

    /// Runs [`Self::entry_gates_with_history`] against `path` through
    /// [`Self::with_read_only_snapshot`] with zero `-wal`/`-shm` sidecar writes
    /// on a cold idle WAL store.
    pub fn entry_gates_with_history_read_only(
        path: &Path,
        queries: &[GateQuery<'_>],
        history: Option<HistoricalContext<'_>>,
        env: &dyn Env,
        starts: Starts,
    ) -> Result<Option<HistoricalGateBatch>, EntryError> {
        Self::with_read_only_snapshot(path, |store| {
            Ok(store.entry_gates_with_history(queries, history, env, starts))
        })?
        .transpose()
    }

    /// Runs [`Self::entry_landings`] against `path` through
    /// [`Self::with_read_only_snapshot`] so a cold idle WAL store is read
    /// immutably with zero `-wal`/`-shm` sidecar writes (even under explicit
    /// read-only policy), and an absent store returns `Ok(None)` without
    /// creating any file.
    pub fn entry_landings_read_only(
        path: &Path,
        queries: &[LandingQuery<'_>],
        env: &dyn Env,
    ) -> Result<Option<LandingBatch>, EntryError> {
        Self::with_read_only_snapshot(path, |store| Ok(store.entry_landings(queries, env)))?
            .transpose()
    }
}

fn unique_uuids<'a>(iter: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for uuid in iter {
        if seen.insert(uuid) {
            out.push(uuid);
        }
    }
    out
}

fn global_entry_upto(conn: &Connection) -> Result<u64, EntryError> {
    let top: Option<i64> = conn.query_row("SELECT MAX(seq) FROM entry_events", [], |r| r.get(0))?;
    Ok(top.map(ms).unwrap_or(0))
}

fn load_entries_batched(
    conn: &Connection,
    uuids: &[&str],
) -> Result<HashMap<String, Vec<Entry>>, EntryError> {
    let mut by_node: HashMap<String, Vec<Entry>> = HashMap::new();
    for chunk in uuids.chunks(CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT entry_id, kind, state, severity, slot, blocking, title, text, data,
                    opened_ms, updated_ms, node_uuid
             FROM entries
             WHERE node_uuid IN ({placeholders})
             ORDER BY node_uuid, substr(entry_id, 1, 1), CAST(substr(entry_id, 2) AS INTEGER)"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
            let uuid: String = r.get(11)?;
            row_of(&uuid, r)
        })?;
        for row in rows {
            let entry = row??;
            by_node
                .entry(entry.node.uuid.clone())
                .or_default()
                .push(entry);
        }
    }
    Ok(by_node)
}

fn load_uptos_batched(
    conn: &Connection,
    uuids: &[&str],
) -> Result<HashMap<String, u64>, EntryError> {
    let mut by_node: HashMap<String, u64> = HashMap::new();
    for chunk in uuids.chunks(CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT node_uuid, MAX(seq)
             FROM entry_events
             WHERE node_uuid IN ({placeholders})
             GROUP BY node_uuid"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })?;
        for row in rows {
            let (uuid, top) = row?;
            by_node.insert(uuid, top.map(ms).unwrap_or(0));
        }
    }
    Ok(by_node)
}

#[cfg(test)]
mod tests;
