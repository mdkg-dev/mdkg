//! Durable boot dispositions recorded atomically inside `session.boot`
//! (Schema "9").
//!
//! The service validates which interrupted managed sessions should be held or
//! resumed and supplies that list to `session.boot`. The kernel persists those
//! dispositions in the same SQLite `IMMEDIATE` transaction that transitions
//! `starting`/`running` sessions to `interrupted{lost}` and exposes durable
//! read/clear access so a crash between `session.boot` and downstream `settle`
//! actions never loses disposition state.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::session::{
    Booted, Incarnation, LOST, Owner, SessionError, SessionRow, Settled, State, TURN_COLUMNS,
    TurnRow, check_text, check_token, end_turn, found, i, load, newest, obj, ou,
    present as sessions_present, record, save, session_row, turn_row, u, writer,
};
use crate::store::{Store, StoreError};

/// Schema "9" DDL for durable boot dispositions.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_boot_dispositions (
    session_id TEXT PRIMARY KEY,
    incarnation INTEGER NOT NULL,
    turn INTEGER NOT NULL,
    disposition TEXT NOT NULL CHECK (disposition IN ('hold', 'resume')),
    reason TEXT,
    deadline_ms INTEGER,
    recorded_ms INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS session_boot_dispositions_incarnation
    ON session_boot_dispositions (incarnation, session_id);
";

/// What the service decided for an interrupted managed session on boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BootDispositionKind {
    Hold,
    Resume,
}

impl BootDispositionKind {
    pub const ALL: [Self; 2] = [Self::Hold, Self::Resume];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Resume => "resume",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == text)
    }
}

impl fmt::Display for BootDispositionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The record kind appended when a pending boot disposition is cleared
/// explicitly by [`Store::session_clear_boot_disposition`].
pub const BOOT_DISPOSITION_CLEAR: &str = "session.clear_boot_disposition";

/// One caller-validated boot disposition supplied to `session.boot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootDispositionSpec {
    pub session_id: String,
    /// The session turn observed by the caller when validating this decision.
    /// Must match the live row inside the boot transaction before settling.
    pub turn: u64,
    pub disposition: BootDispositionKind,
    pub reason: Option<String>,
    pub deadline_ms: Option<u64>,
}

/// One durable boot disposition stored in `session_boot_dispositions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootDispositionRow {
    pub session_id: String,
    pub incarnation: u64,
    pub turn: u64,
    pub disposition: BootDispositionKind,
    pub reason: Option<String>,
    pub deadline_ms: Option<u64>,
    pub recorded_ms: u64,
}

/// Creates the Schema "9" boot-disposition table and index idempotently.
pub(crate) fn create(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

/// Whether `session_boot_dispositions` exists in this store.
pub(crate) fn present(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_boot_dispositions'",
        )?
        .exists([])?)
}

fn row_from(r: &Row<'_>) -> rusqlite::Result<BootDispositionRow> {
    let kind: String = r.get(3)?;
    Ok(BootDispositionRow {
        session_id: r.get(0)?,
        incarnation: u(r.get(1)?),
        turn: u(r.get(2)?),
        disposition: BootDispositionKind::parse(&kind).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                format!("unknown boot disposition {kind:?}").into(),
            )
        })?,
        reason: r.get(4)?,
        deadline_ms: ou(r.get(5)?),
        recorded_ms: u(r.get(6)?),
    })
}

/// Validates a caller-supplied disposition list before touching the store.
pub(crate) fn validate_specs(specs: &[BootDispositionSpec]) -> Result<(), SessionError> {
    let mut seen = BTreeSet::new();
    for spec in specs {
        if spec.session_id.trim() != spec.session_id {
            return Err(SessionError::Field {
                field: "session",
                why: "must not have leading or trailing whitespace".into(),
            });
        }
        check_text("session", &Some(spec.session_id.clone()))?;
        if !seen.insert(spec.session_id.as_str()) {
            return Err(SessionError::Field {
                field: "dispositions",
                why: format!("lists session {} more than once", spec.session_id),
            });
        }
        if spec.turn == 0 {
            return Err(SessionError::Field {
                field: "turn",
                why: "must be at least 1".into(),
            });
        }
        if let Some(reason) = &spec.reason {
            check_token("reason", reason)?;
        }
        if let Some(deadline_ms) = spec.deadline_ms {
            if spec.disposition != BootDispositionKind::Resume {
                return Err(SessionError::Field {
                    field: "deadline_ms",
                    why: "is only for a resume disposition".into(),
                });
            }
            if i64::try_from(deadline_ms).is_err() {
                return Err(SessionError::Field {
                    field: "deadline_ms",
                    why: "exceeds the store's integer range".into(),
                });
            }
        }
    }
    Ok(())
}

/// Checks each disposition target's existence, ownership, eligibility, and
/// observed `turn` inside the `session.boot` transaction BEFORE settling
/// running sessions, so any mismatch rolls back atomically before any write.
fn check_targets_before_settle(
    tx: &Connection,
    specs: &[BootDispositionSpec],
) -> Result<(), SessionError> {
    for spec in specs {
        let session = load(tx, &spec.session_id)?
            .ok_or_else(|| SessionError::NotFound(spec.session_id.clone()))?;
        if session.owner != Owner::Managed {
            return Err(SessionError::Field {
                field: "dispositions",
                why: format!(
                    "session {} is {}: boot dispositions apply only to managed sessions",
                    session.session_id, session.owner
                ),
            });
        }
        if !matches!(
            session.state,
            State::Starting | State::Running | State::Interrupted
        ) {
            return Err(SessionError::BadTransition {
                from: session.state,
                to: State::Interrupted,
            });
        }
        if session.turn != spec.turn {
            return Err(SessionError::TurnMismatch {
                given: spec.turn,
                current: session.turn,
            });
        }
    }
    Ok(())
}

/// Validates each target session inside the `session.boot` transaction and
/// persists all dispositions atomically. Any error aborts the caller's
/// transaction without partial state updates.
pub(crate) fn persist_in_boot(
    tx: &Connection,
    incarnation: u64,
    specs: &[BootDispositionSpec],
    now_ms: u64,
) -> Result<Vec<BootDispositionRow>, SessionError> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let session = load(tx, &spec.session_id)?
            .ok_or_else(|| SessionError::NotFound(spec.session_id.clone()))?;
        if session.owner != Owner::Managed {
            return Err(SessionError::Field {
                field: "dispositions",
                why: format!(
                    "session {} is {}: boot dispositions apply only to managed sessions",
                    session.session_id, session.owner
                ),
            });
        }
        if session.state != State::Interrupted {
            return Err(SessionError::BadTransition {
                from: session.state,
                to: State::Interrupted,
            });
        }
        if session.turn != spec.turn {
            return Err(SessionError::TurnMismatch {
                given: spec.turn,
                current: session.turn,
            });
        }
        tx.execute(
            "INSERT OR REPLACE INTO session_boot_dispositions
             (session_id, incarnation, turn, disposition, reason, deadline_ms, recorded_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session.session_id,
                i(incarnation),
                i(session.turn),
                spec.disposition.as_str(),
                spec.reason,
                spec.deadline_ms.map(i),
                i(now_ms),
            ],
        )?;
        out.push(BootDispositionRow {
            session_id: session.session_id,
            incarnation,
            turn: session.turn,
            disposition: spec.disposition,
            reason: spec.reason.clone(),
            deadline_ms: spec.deadline_ms,
            recorded_ms: now_ms,
        });
    }
    Ok(out)
}

/// Reads one session's pending boot disposition, if any.
pub(crate) fn load_one(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<BootDispositionRow>, StoreError> {
    if !present(conn)? {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT session_id, incarnation, turn, disposition, reason, deadline_ms, recorded_ms
             FROM session_boot_dispositions WHERE session_id = ?1",
            [session_id],
            row_from,
        )
        .optional()?)
}

/// Reads all pending boot dispositions, ordered by `(incarnation, session_id)`.
pub(crate) fn list_all(conn: &Connection) -> Result<Vec<BootDispositionRow>, StoreError> {
    if !present(conn)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT session_id, incarnation, turn, disposition, reason, deadline_ms, recorded_ms
         FROM session_boot_dispositions ORDER BY incarnation, session_id",
    )?;
    let rows = stmt
        .query_map([], row_from)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Reads all pending boot dispositions keyed by `session_id` in one snapshot.
pub(crate) fn load_map(
    conn: &Connection,
) -> Result<BTreeMap<String, BootDispositionRow>, StoreError> {
    Ok(list_all(conn)?
        .into_iter()
        .map(|row| (row.session_id.clone(), row))
        .collect())
}

/// Deletes a session's pending boot disposition inside an active write
/// transaction. Returns whether a row was removed.
pub(crate) fn clear_in_tx(conn: &Connection, session_id: &str) -> Result<bool, StoreError> {
    let changed = conn.execute(
        "DELETE FROM session_boot_dispositions WHERE session_id = ?1",
        [session_id],
    )?;
    Ok(changed > 0)
}

/// One session with its turns and any pending durable boot disposition,
/// read in a single snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionShown {
    pub session: SessionRow,
    pub turns: Vec<TurnRow>,
    pub boot_disposition: Option<BootDispositionRow>,
}

impl Store {
    /// Like [`Store::session_boot`], and atomically persists caller-validated
    /// `dispositions` (`hold`/`resume`) for interrupted managed sessions inside
    /// the same SQLite transaction. Any invalid, unknown, external, or
    /// non-interrupted session aborts the entire transaction with no partial
    /// writes.
    pub fn session_boot_with_dispositions(
        &mut self,
        actor: &str,
        boot_id: &str,
        pid: Option<u32>,
        dispositions: &[BootDispositionSpec],
        now_ms: u64,
    ) -> Result<Booted, SessionError> {
        check_text("boot_id", &Some(boot_id.to_string()))?;
        validate_specs(dispositions)?;
        let tx = self.session_tx()?;
        check_targets_before_settle(&tx, dispositions)?;
        let previous = newest(&tx)?;
        let number = previous.as_ref().map_or(1, |p| p.incarnation + 1);
        tx.execute(
            "INSERT INTO session_incarnations (incarnation, boot_id, pid, actor, started_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![i(number), boot_id, pid.map(i64::from), actor, i(now_ms)],
        )?;
        let incarnation = Incarnation {
            incarnation: number,
            boot_id: boot_id.into(),
            pid,
            actor: actor.into(),
            started_ms: now_ms,
        };
        let rebooted = previous.as_ref().is_some_and(|p| p.boot_id != boot_id);
        let mut body = obj(json!({
            "incarnation": number,
            "boot_id": boot_id,
            "previous": previous.as_ref().map(|p| p.incarnation),
            "rebooted": rebooted,
        }));
        if let Some(pid) = pid {
            body.insert("pid".into(), pid.into());
        }
        if !dispositions.is_empty() {
            let entries: Vec<Value> = dispositions
                .iter()
                .map(|d| {
                    let mut entry = obj(json!({
                        "session": d.session_id,
                        "turn": d.turn,
                        "disposition": d.disposition.as_str(),
                    }));
                    if let Some(reason) = &d.reason {
                        entry.insert("reason".into(), reason.clone().into());
                    }
                    if let Some(deadline_ms) = d.deadline_ms {
                        entry.insert("deadline_ms".into(), deadline_ms.into());
                    }
                    Value::Object(entry)
                })
                .collect();
            body.insert("dispositions".into(), Value::Array(entries));
        }
        let (seq, _) = crate::log::append(&tx, actor, crate::session::BOOT, vec![], body)?;
        let open: Vec<SessionRow> = {
            let mut stmt = tx.prepare(
                "SELECT session_id, open_key, type, flow, task, reports_to, harness, model, \
                 effort, harness_session, harness_session_reason, cwd, branch, head, state, \
                 reason, wait_on, turn, created_ms, updated_ms, closed_ms, owner \
                 FROM sessions WHERE state IN ('starting', 'running') \
                 AND owner IS NOT 'external' ORDER BY session_id",
            )?;
            stmt.query_map([], session_row)?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut settled = Vec::new();
        for mut session in open {
            let from = session.state;
            let reason = if from == State::Starting {
                "gap"
            } else if rebooted {
                "boot"
            } else {
                "restart"
            };
            let turn = end_turn(&tx, &session, LOST, now_ms)?;
            session.state = State::Interrupted;
            session.reason = Some(reason.into());
            session.wait_on = None;
            session.updated_ms = now_ms;
            save(&tx, &session)?;
            let seq = record(&tx, actor, &session, Some(from), number, turn.as_ref())?;
            settled.push(Settled {
                session_id: session.session_id.clone(),
                from,
                reason: reason.into(),
                turn: session.turn,
                seq,
            });
        }
        let requeued = crate::queue::requeue(&tx, actor, number, now_ms)?;
        let recorded_dispositions = persist_in_boot(&tx, number, dispositions, now_ms)?;
        tx.commit()?;
        Ok(Booted {
            incarnation,
            previous,
            settled,
            requeued,
            dispositions: recorded_dispositions,
            seq,
        })
    }

    /// Reads one session's pending durable boot disposition, if any.
    pub fn session_boot_disposition(
        &self,
        session_id: &str,
    ) -> Result<Option<BootDispositionRow>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        load_one(&tx, session_id)
    }

    /// Reads all pending durable boot dispositions, ordered by
    /// `(incarnation, session_id)`.
    pub fn session_boot_dispositions(&self) -> Result<Vec<BootDispositionRow>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        list_all(&tx)
    }

    /// Clears a managed session's pending durable boot disposition under the
    /// current `incarnation`, appending a [`BOOT_DISPOSITION_CLEAR`] log record
    /// in the same transaction when a row is removed so `restore_if_head`
    /// observes the change. Idempotent when no disposition is pending (no log
    /// record appended); refuses stale incarnations and unknown sessions.
    pub fn session_clear_boot_disposition(
        &mut self,
        actor: &str,
        incarnation: u64,
        session_id: &str,
    ) -> Result<bool, SessionError> {
        let tx = self.session_tx()?;
        let session = found(&tx, Some(incarnation), session_id)?;
        writer(&tx, session.owner, Some(incarnation))?;
        let Some(existing) = load_one(&tx, &session.session_id)? else {
            return Ok(false);
        };
        let cleared = clear_in_tx(&tx, &session.session_id)?;
        if cleared {
            let body = obj(json!({
                "session": session.session_id,
                "incarnation": incarnation,
                "cleared_incarnation": existing.incarnation,
                "turn": existing.turn,
                "disposition": existing.disposition.as_str(),
            }));
            crate::log::append(
                &tx,
                actor,
                BOOT_DISPOSITION_CLEAR,
                vec![session.session_id],
                body,
            )?;
        }
        tx.commit()?;
        Ok(cleared)
    }

    /// One session with its turns and any pending durable boot disposition,
    /// read in one snapshot.
    pub fn session_show_with_disposition(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionShown>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !sessions_present(&tx)? {
            return Ok(None);
        }
        let Some(session) = load(&tx, session_id)? else {
            return Ok(None);
        };
        let mut stmt = tx.prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM session_turns WHERE session_id = ?1 ORDER BY turn"
        ))?;
        let turns = stmt
            .query_map([session_id], turn_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let boot_disposition = load_one(&tx, session_id)?;
        Ok(Some(SessionShown {
            session,
            turns,
            boot_disposition,
        }))
    }
}
