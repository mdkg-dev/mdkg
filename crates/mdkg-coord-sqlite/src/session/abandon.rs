//! Abandonment is a reason-specific transition. The only write to a receipt
//! is its insert, in the transaction that recorded Done and released work.

use super::*;

pub(crate) fn create_schema_10(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_abandonments (
            session_id TEXT PRIMARY KEY,
            predecessor TEXT NOT NULL CHECK (predecessor IN ('planned','interrupted','parked')),
            turn INTEGER NOT NULL,
            incarnation INTEGER NOT NULL,
            actor TEXT NOT NULL,
            cause TEXT NOT NULL CHECK (cause IN ('launcher_lost','superseded')),
            attestation TEXT NOT NULL,
            pid INTEGER, pid_start TEXT, boot_id TEXT,
            harness_session_reason TEXT,
            recorded_ms INTEGER NOT NULL,
            log_seq INTEGER NOT NULL UNIQUE,
            released TEXT NOT NULL, cancelled TEXT NOT NULL, reopened TEXT NOT NULL,
            CHECK ((pid IS NULL AND pid_start IS NULL AND boot_id IS NULL) OR
                   (pid IS NOT NULL AND pid_start IS NOT NULL AND boot_id IS NOT NULL))
        ) WITHOUT ROWID;",
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Abandonment {
    pub session_id: String,
    pub from: State,
    pub turn: u64,
    pub incarnation: u64,
    pub actor: String,
    pub cause: String,
    pub attestation: String,
    pub pid: Option<u32>,
    pub pid_start: Option<String>,
    pub boot_id: Option<String>,
    pub harness_session_reason: Option<String>,
    pub recorded_ms: u64,
    pub log_seq: u64,
    pub released: Vec<String>,
    pub cancelled: Vec<String>,
    pub reopened: Vec<String>,
}

impl TransitionSpec {
    pub(super) fn check_abandonment(&self, to: State) -> Result<(), SessionError> {
        let invalid = |field, why: &str| SessionError::Field {
            field,
            why: why.into(),
        };
        if to != State::Done || self.reason.as_deref() != Some("abandoned") {
            if self.cause.is_some() || self.attestation.is_some() {
                return Err(invalid("cause/attestation", "requires done/abandoned"));
            }
            return Ok(());
        }
        if self.session_id.trim().is_empty() {
            return Err(invalid("session", "must not be blank"));
        }
        need("expected_from", &self.expected_from)?;
        need("expected_turn", &self.expected_turn)?;
        if !matches!(
            need("cause", &self.cause)?.as_str(),
            "launcher_lost" | "superseded"
        ) {
            return Err(invalid("cause", "must be launcher_lost or superseded"));
        }
        check_text("attestation", &self.attestation)?;
        if need("attestation", &self.attestation)?.trim().is_empty() {
            return Err(invalid("attestation", "must not be blank"));
        }
        if self.turn.is_some()
            || self.key.is_some()
            || self.pid.is_some()
            || self.pid_start.is_some()
            || self.boot_id.is_some()
            || self.exit.is_some()
            || self.harness_session.is_some()
            || self.clear_harness_session != self.harness_session_reason.is_some()
            || self.cwd.is_some()
            || self.branch.is_some()
            || self.head.is_some()
            || self.clear_boot_disposition
        {
            return Err(invalid(
                "abandoned",
                "only permits additional harness clearing with a reason",
            ));
        }
        Ok(())
    }
}

/// The actor comes from the call, never the evidence. These are exactly the
/// actors who can also cancel another session's live claim.
pub(super) fn authorize(conn: &Connection, actor: &str) -> Result<(), SessionError> {
    if actor.trim().is_empty()
        || actor.chars().any(char::is_control)
        || actor == crate::log::SYSTEM_ACTOR
        || !crate::queue::coordinates(conn, actor)?
    {
        return Err(SessionError::ActorNotAllowed);
    }
    Ok(())
}

pub(super) struct Identity {
    pub pid: u32,
    pub pid_start: String,
    pub boot_id: String,
}

pub(super) fn identity(
    conn: &Connection,
    session: &SessionRow,
) -> Result<Option<Identity>, SessionError> {
    let id = &session.session_id;
    let turn = session.turn;
    if !matches!(
        session.state,
        State::Planned | State::Interrupted | State::Parked
    ) {
        return Err(SessionError::BadTransition {
            from: session.state,
            to: State::Done,
        });
    }
    if turn == 0 {
        return Ok(None);
    }
    // Read the raw PID. The display projection treats an out-of-range
    // value as absent, which could falsely identify a pre-launch gap.
    let mut stmt = conn.prepare(
        "SELECT running_ms IS NOT NULL, pid, pid_start, boot_id FROM session_turns
         WHERE session_id = ?1 AND turn = ?2 AND ended_ms IS NOT NULL",
    )?;
    let mut rows = stmt.query(params![id, i(turn)])?;
    let row = rows.next()?.ok_or(SessionError::InvalidIdentity)?;
    let ran: bool = row.get(0)?;
    let pid: Option<i64> = row.get(1)?;
    match (ran, pid, row.get(2)?, row.get(3)?) {
        (false, None, None, None) => Ok(None),
        (true, Some(pid), Some(pid_start), Some(boot_id)) => Ok(Some(Identity {
            pid: pid.try_into().map_err(|_| SessionError::InvalidIdentity)?,
            pid_start,
            boot_id,
        })),
        _ => Err(SessionError::InvalidIdentity),
    }
}

impl Abandonment {
    pub(super) fn save(&self, tx: &Connection) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO session_abandonments
             (session_id, predecessor, turn, incarnation, actor, cause, attestation,
              pid, pid_start, boot_id, harness_session_reason, recorded_ms, log_seq,
              released, cancelled, reopened)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                self.session_id,
                self.from.as_str(),
                i(self.turn),
                i(self.incarnation),
                self.actor,
                self.cause,
                self.attestation,
                self.pid,
                self.pid_start,
                self.boot_id,
                self.harness_session_reason,
                i(self.recorded_ms),
                i(self.log_seq),
                serde_json::to_string(&self.released)?,
                serde_json::to_string(&self.cancelled)?,
                serde_json::to_string(&self.reopened)?
            ],
        )?;
        Ok(())
    }

    fn load(conn: &Connection, session: &SessionRow) -> Result<Self, SessionError> {
        let mut stmt = conn.prepare(
            "SELECT predecessor, turn, incarnation, actor, cause, attestation, pid, pid_start,
                boot_id, harness_session_reason, recorded_ms, log_seq, released, cancelled, reopened
             FROM session_abandonments WHERE session_id = ?1",
        )?;
        let mut rows = stmt.query([&session.session_id])?;
        let row = rows.next()?.ok_or(SessionError::BadTransition {
            from: session.state,
            to: State::Done,
        })?;
        let ids = |index: usize| -> Result<Vec<String>, StoreError> {
            Ok(serde_json::from_str(&row.get::<_, String>(index)?)?)
        };
        Ok(Self {
            session_id: session.session_id.clone(),
            from: State::parse(&row.get::<_, String>(0)?).ok_or(SessionError::InvalidIdentity)?,
            turn: u(row.get(1)?),
            incarnation: u(row.get(2)?),
            actor: row.get(3)?,
            cause: row.get(4)?,
            attestation: row.get(5)?,
            pid: row.get(6)?,
            pid_start: row.get(7)?,
            boot_id: row.get(8)?,
            harness_session_reason: row.get(9)?,
            recorded_ms: u(row.get(10)?),
            log_seq: u(row.get(11)?),
            released: ids(12)?,
            cancelled: ids(13)?,
            reopened: ids(14)?,
        })
    }
}

/// The caller has already passed the current writer fence. A boot can
/// change the incarnation without changing which abandonment committed.
pub(super) fn replay(
    conn: &Connection,
    actor: &str,
    session: SessionRow,
    spec: &TransitionSpec,
) -> Result<Vetted, SessionError> {
    let receipt = Abandonment::load(conn, &session)?;
    if spec.expected_from != Some(receipt.from)
        || spec.expected_turn != Some(receipt.turn)
        || receipt.actor != actor
        || spec.cause.as_ref() != Some(&receipt.cause)
        || spec.attestation.as_ref() != Some(&receipt.attestation)
        || spec.harness_session_reason != receipt.harness_session_reason
    {
        return Err(SessionError::AbandonConflict);
    }
    Ok(Vetted::Replay(Box::new(Moved {
        session,
        from: Some(receipt.from),
        released: receipt.released.clone(),
        receipt: Some(receipt),
        turn: None,
        seq: None,
        replayed: true,
    })))
}
