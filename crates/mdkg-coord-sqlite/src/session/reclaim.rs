//! Atomic transaction support for session transitions that reclaim parked
//! leases or send fenced lease requests inside the same SQLite `IMMEDIATE`
//! transaction as [`super::vet`].

use mdkg_coord::{Command, Coordinator, Ms, Outcome};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{
    Moved, Parked, SessionError, SessionRow, TransitionSpec, Vetted, finish_transition_in_tx, vet,
};
use crate::ledger::{ExpiryPolicy, SendFlow};
use crate::mail::{MailError, Message, Outgoing, body_digest, purge_due, request_digest, send_in};
use crate::store::{Store, StoreError};

/// Outcome returned by an in-transaction callback after [`vet`] succeeds.
#[derive(Debug)]
pub enum ReclaimTxOutcome<T, B> {
    /// Commit the callback's writes (and, for `session_transition_with`,
    /// the session transition itself) atomically.
    Proceed(T),
    /// Roll back the transaction with zero writes and return `B` to the caller.
    Abort(B),
}

/// Result of [`Store::session_transition_with`].
#[derive(Debug)]
pub enum TransitionWithOutcome<T, B> {
    /// Transition committed atomically with hook output (`Some(T)`), or
    /// replayed an earlier start with zero writes (`None`).
    Moved(Box<Moved>, Option<T>),
    /// Callback aborted the transaction (rolled back cleanly, zero writes).
    Aborted(B),
}

/// Result of [`Store::session_vet_and_commit`].
#[derive(Debug)]
pub enum VetCommitOutcome<T, B> {
    /// Callback committed its writes under the vetted precondition.
    Committed(T),
    /// Precondition matched an earlier start replay; nothing was written.
    Replayed(Box<Moved>),
    /// Callback aborted the transaction (rolled back cleanly, zero writes).
    Aborted(B),
}

/// Error from [`Store::session_transition_with`] or [`Store::session_vet_and_commit`].
#[derive(Debug)]
pub enum TransitionWithError<E> {
    Session(SessionError),
    Hook(E),
}

/// Handle to a vetted session transition's `IMMEDIATE` SQLite transaction.
///
/// Every read and write through this handle participates in the same SQLite
/// transaction as [`vet`]: if the callback aborts or returns an error, SQLite
/// rolls back every lease mutation, `session_released` deletion, and mail
/// record written through it.
pub struct TransitionTx<'tx, 'conn> {
    tx: &'tx Transaction<'conn>,
    session: &'tx SessionRow,
    ttl: Ms,
    ack_grace_ms: u64,
    loaded: Option<(i64, Coordinator, bool)>,
}

impl std::fmt::Debug for TransitionTx<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransitionTx")
            .field("session", &self.session.session_id)
            .field("ttl", &self.ttl)
            .field("loaded", &self.loaded.is_some())
            .finish()
    }
}

impl<'tx, 'conn> TransitionTx<'tx, 'conn> {
    fn new(
        tx: &'tx Transaction<'conn>,
        session: &'tx SessionRow,
        ttl: Ms,
        ack_grace_ms: u64,
    ) -> Self {
        Self {
            tx,
            session,
            ttl,
            ack_grace_ms,
            loaded: None,
        }
    }

    pub fn session(&self) -> &SessionRow {
        self.session
    }

    /// Reads the session's parked rows inside the current transaction.
    pub fn parked(&self) -> Result<Vec<Parked>, StoreError> {
        parked_in_tx(self.tx, &self.session.session_id)
    }

    fn ensure_loaded(&mut self) -> Result<&mut (i64, Coordinator, bool), StoreError> {
        if self.loaded.is_none() {
            let (seq, coordinator) = crate::store::load(self.tx, self.ttl)?;
            return Ok(self.loaded.insert((seq, coordinator, false)));
        }
        match self.loaded.as_mut() {
            Some(slot) => Ok(slot),
            None => Err(StoreError::Schema("coordinator state not loaded".into())),
        }
    }

    /// Loads (or returns the already-loaded) lease coordinator inside the
    /// current transaction.
    pub fn coordinator(&mut self) -> Result<&Coordinator, StoreError> {
        Ok(&self.ensure_loaded()?.1)
    }

    /// Applies one lease command inside the current transaction. A refused
    /// command is not journaled; a succeeding command is recorded and marks
    /// the coordinator snapshot dirty for flushing before commit.
    pub fn apply_lease(&mut self, command: &Command) -> Result<Outcome, StoreError> {
        let tx = self.tx;
        let (seq, coordinator, dirty) = self.ensure_loaded()?;
        if matches!(command, Command::Claim { scope, .. } if scope.as_str().starts_with("role:")) {
            crate::wake::rings_everyone();
        }
        let outcome = coordinator.apply(command);
        if outcome.error().is_none() {
            *seq += 1;
            Store::save_record(tx, *seq, command, &outcome, coordinator)?;
            *dirty = true;
        }
        Ok(outcome)
    }

    /// Deletes one parked row for this session inside the current transaction.
    pub fn delete_parked(&mut self, lease: &str) -> Result<(), StoreError> {
        self.tx.execute(
            "DELETE FROM session_released WHERE session_id = ?1 AND lease = ?2",
            params![self.session.session_id, lease],
        )?;
        Ok(())
    }

    /// Sends one plain (non-decision) mail message inside the current
    /// transaction.
    pub fn send_mail(&mut self, out: &Outgoing) -> Result<(Message, bool), MailError> {
        if out.kind == "decision" {
            return Err(MailError::Store(StoreError::Schema(
                "decisions require the validated outside-turn delegate send path".into(),
            )));
        }
        let (text, digest, size) = body_digest(&out.parts)?;
        let request = request_digest(out, &digest)?;
        crate::store::check_mail_schema(self.tx)?;
        purge_due(self.tx, out.now_ms)?;
        let (message, duplicate, _) = send_in(
            self.tx,
            out,
            None,
            &request,
            &text,
            &digest,
            size,
            &SendFlow::default(),
            &ExpiryPolicy::default(),
            self.ack_grace_ms,
        )?;
        Ok((message, duplicate))
    }

    fn flush_coordinator(&mut self) -> Result<(), StoreError> {
        if let Some((seq, coordinator, dirty)) = self.loaded.as_mut()
            && *dirty
        {
            Store::save_snapshot(self.tx, *seq, coordinator)?;
            *dirty = false;
        }
        Ok(())
    }
}

/// Reads `session`'s parked rows inside `conn`'s current transaction.
pub(super) fn parked_in_tx(conn: &Connection, session: &str) -> Result<Vec<Parked>, StoreError> {
    let present: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_released'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !present {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT scope, owner, mode, node, branch, lease, released_ms FROM session_released
         WHERE session_id = ?1 ORDER BY scope, lease",
    )?;
    let rows = stmt
        .query_map([session], |r| {
            let mode: String = r.get(2)?;
            Ok(Parked {
                scope: r.get(0)?,
                owner: r.get(1)?,
                mode: if mode == "shared" {
                    mdkg_coord::Mode::Shared
                } else {
                    mdkg_coord::Mode::Exclusive
                },
                node: r.get(3)?,
                branch: r.get(4)?,
                lease: r.get(5)?,
                released_ms: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

impl Store {
    /// Like [`Store::session_transition`], running `before_transition` inside
    /// the same `IMMEDIATE` transaction *after* [`vet`] succeeds and *before*
    /// the transition writes commit.
    ///
    /// If [`vet`] fails or replays, `before_transition` is never called and
    /// nothing is written. If `before_transition` aborts or errors, SQLite
    /// rolls back every write it made and nothing is committed.
    pub fn session_transition_with<T, B, E>(
        &mut self,
        actor: &str,
        incarnation: impl Into<Option<u64>>,
        spec: &TransitionSpec,
        now_ms: u64,
        before_transition: impl FnOnce(&mut TransitionTx<'_, '_>) -> Result<ReclaimTxOutcome<T, B>, E>,
    ) -> Result<TransitionWithOutcome<T, B>, TransitionWithError<E>> {
        let to = spec.check().map_err(TransitionWithError::Session)?;
        let ttl = self.ttl;
        let ack_grace_ms = self.ack_grace_ms;
        let tx = self.session_tx().map_err(TransitionWithError::Session)?;
        let (session, incarnation) = match vet(&tx, actor, incarnation.into(), spec, to)
            .map_err(TransitionWithError::Session)?
        {
            (Vetted::Replay(moved), _) => return Ok(TransitionWithOutcome::Moved(moved, None)),
            (Vetted::Moves(session), incarnation) => (*session, incarnation),
        };
        let mut ttx = TransitionTx::new(&tx, &session.session, ttl, ack_grace_ms);
        let hook_data = match before_transition(&mut ttx).map_err(TransitionWithError::Hook)? {
            ReclaimTxOutcome::Proceed(data) => data,
            ReclaimTxOutcome::Abort(abort) => return Ok(TransitionWithOutcome::Aborted(abort)),
        };
        ttx.flush_coordinator()
            .map_err(|e| TransitionWithError::Session(e.into()))?;
        let moved = finish_transition_in_tx(&tx, actor, ttl, incarnation, session, spec, now_ms)
            .map_err(TransitionWithError::Session)?;
        tx.commit()
            .map_err(|e| TransitionWithError::Session(e.into()))?;
        Ok(TransitionWithOutcome::Moved(
            Box::new(moved),
            Some(hook_data),
        ))
    }

    /// Runs `on_vetted` inside an `IMMEDIATE` transaction fenced by [`vet`]
    /// without performing the session transition itself (used to commit
    /// lease-request mail atomically when a resume is blocked, while writing
    /// nothing if the session's state, turn, or incarnation changed).
    pub fn session_vet_and_commit<T, B, E>(
        &mut self,
        actor: &str,
        incarnation: impl Into<Option<u64>>,
        spec: &TransitionSpec,
        on_vetted: impl FnOnce(&mut TransitionTx<'_, '_>) -> Result<ReclaimTxOutcome<T, B>, E>,
    ) -> Result<VetCommitOutcome<T, B>, TransitionWithError<E>> {
        let to = spec.check().map_err(TransitionWithError::Session)?;
        let ttl = self.ttl;
        let ack_grace_ms = self.ack_grace_ms;
        let tx = self.session_tx().map_err(TransitionWithError::Session)?;
        if to == super::State::Done {
            return Err(TransitionWithError::Session(SessionError::Field {
                field: "to",
                why: "cannot end a session without committing its transition".into(),
            }));
        }
        let session = match vet(&tx, actor, incarnation.into(), spec, to)
            .map_err(TransitionWithError::Session)?
        {
            (Vetted::Replay(moved), _) => return Ok(VetCommitOutcome::Replayed(moved)),
            (Vetted::Moves(session), _) => *session,
        };
        let mut ttx = TransitionTx::new(&tx, &session.session, ttl, ack_grace_ms);
        let data = match on_vetted(&mut ttx).map_err(TransitionWithError::Hook)? {
            ReclaimTxOutcome::Proceed(data) => data,
            ReclaimTxOutcome::Abort(abort) => return Ok(VetCommitOutcome::Aborted(abort)),
        };
        ttx.flush_coordinator()
            .map_err(|e| TransitionWithError::Session(e.into()))?;
        tx.commit()
            .map_err(|e| TransitionWithError::Session(e.into()))?;
        Ok(VetCommitOutcome::Committed(data))
    }
}
