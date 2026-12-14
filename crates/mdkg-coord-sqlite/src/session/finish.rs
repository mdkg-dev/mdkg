//! Finishing a transition: turns, saves and lease releases.

use super::*;

/// Ends `session`'s open turn with `exit`, returning it as it ends.
pub(super) fn end_turn(
    conn: &Connection,
    session: &SessionRow,
    exit: &str,
    now_ms: u64,
) -> Result<Option<TurnRow>, StoreError> {
    conn.execute(
        "UPDATE session_turns SET ended_ms = ?3, exit = ?4
         WHERE session_id = ?1 AND turn = ?2 AND ended_ms IS NULL",
        params![session.session_id, i(session.turn), i(now_ms), exit],
    )?;
    load_turn(conn, &session.session_id, session.turn)
}

/// Writes every field of `session` to its row.
pub(super) fn save(conn: &Connection, s: &SessionRow) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE sessions SET flow = ?2, task = ?3, reports_to = ?4, harness = ?5, model = ?6,
         effort = ?7, harness_session = ?8, harness_session_reason = ?9, cwd = ?10,
         branch = ?11, head = ?12, state = ?13, reason = ?14, wait_on = ?15, turn = ?16,
         updated_ms = ?17, closed_ms = ?18
         WHERE session_id = ?1",
        params![
            s.session_id,
            s.flow,
            s.task,
            s.reports_to,
            s.harness,
            s.model,
            s.effort,
            s.harness_session,
            s.harness_session_reason,
            s.cwd,
            s.branch,
            s.head,
            s.state.as_str(),
            s.reason,
            s.wait_on,
            i(s.turn),
            i(s.updated_ms),
            s.closed_ms.map(i),
        ],
    )?;
    Ok(())
}

/// Whether `session` may hold a new lease, read in the caller's
/// transaction: it exists and isn't `done` or `closed`.
pub fn may_hold(conn: &Connection, session: &str) -> Result<Holdable, StoreError> {
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !exists {
        return Ok(Holdable::NotFound);
    }
    Ok(match load(conn, session)? {
        None => Holdable::NotFound,
        Some(row) if matches!(row.state, State::Done | State::Closed) => Holdable::Ended(row.state),
        Some(_) => Holdable::Live,
    })
}

/// What [`may_hold`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holdable {
    Live,
    NotFound,
    Ended(State),
}

/// Applies the already-vetted transition inside `tx` without committing.
pub(super) fn finish_transition_in_tx(
    tx: &rusqlite::Transaction<'_>,
    actor: &str,
    ttl: mdkg_coord::Ms,
    incarnation: u64,
    checked: CheckedMove,
    spec: &TransitionSpec,
    now_ms: u64,
) -> Result<Moved, SessionError> {
    let to = *need("to", &spec.to)?;
    let CheckedMove {
        mut session,
        identity,
    } = checked;
    let from = session.state;
    let changes = if spec.cause.is_some() {
        session.abandonment_cause.clone_from(&spec.cause);
        Some(crate::queue::abandon(
            tx,
            actor,
            &session.session_id,
            incarnation,
            now_ms,
        )?)
    } else {
        None
    };
    let mut turn = None;
    match to {
        State::Starting => {
            let key = need("key", &spec.key)?;
            session.turn += 1;
            tx.execute(
                "INSERT INTO session_turns (session_id, turn, launch_key, incarnation, started_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    session.session_id,
                    i(session.turn),
                    key,
                    i(incarnation),
                    i(now_ms)
                ],
            )?;
        }
        State::Running => {
            let given = *need("turn", &spec.turn)?;
            if given != session.turn {
                return Err(SessionError::TurnMismatch {
                    given,
                    current: session.turn,
                });
            }
            let pid = *need("pid", &spec.pid)?;
            let pid_start = need("pid_start", &spec.pid_start)?;
            let boot_id = need("boot_id", &spec.boot_id)?;
            tx.execute(
                "UPDATE session_turns SET pid = ?3, pid_start = ?4, boot_id = ?5,
                 running_ms = ?6 WHERE session_id = ?1 AND turn = ?2",
                params![
                    session.session_id,
                    i(session.turn),
                    i64::from(pid),
                    pid_start,
                    boot_id,
                    i(now_ms)
                ],
            )?;
        }
        _ if from.has_process() => {
            let exit = spec.exit.as_deref().unwrap_or(ENDED);
            turn = end_turn(tx, &session, exit, now_ms)?;
        }
        _ => {}
    }
    if spec.clear_harness_session {
        session.harness_session = None;
        session
            .harness_session_reason
            .clone_from(&spec.harness_session_reason);
    } else if let Some(new) = &spec.harness_session
        && session
            .harness_session
            .as_ref()
            .is_some_and(|old| old != new)
    {
        need("harness_session_reason", &spec.harness_session_reason)?;
        session.harness_session_reason = spec.harness_session_reason.clone();
    }
    let keep = |old: &mut Option<String>, new: &Option<String>| {
        if new.is_some() {
            old.clone_from(new);
        }
    };
    keep(&mut session.harness_session, &spec.harness_session);
    keep(&mut session.cwd, &spec.cwd);
    keep(&mut session.branch, &spec.branch);
    keep(&mut session.head, &spec.head);
    session.state = to;
    session.reason = spec.reason.clone();
    session.wait_on = spec.wait_on.clone();
    session.updated_ms = now_ms;
    if to == State::Closed {
        session.closed_ms = Some(now_ms);
    }
    save(tx, &session)?;
    if turn.is_none() && to.has_process() {
        turn = load_turn(tx, &session.session_id, session.turn)?;
    }
    let seq = record(tx, actor, &session, Some(from), incarnation, turn.as_ref())?;
    // An external session's claims last while it does: its end re-opens
    // them, rather than waiting for their leases to run out.
    if changes.is_none()
        && session.owner == Owner::External
        && matches!(to, State::Done | State::Closed | State::Interrupted)
    {
        crate::queue::release_session(tx, actor, &session.session_id, incarnation, now_ms)?;
    }
    if from == State::Interrupted
        || to == State::Done
        || to == State::Closed
        || spec.clear_boot_disposition
    {
        boot::clear_in_tx(tx, &session.session_id)?;
    }
    let released = if to == State::Done {
        // A session's end releases everything it holds, and it has
        // nothing left to claim again.
        tx.execute(
            "DELETE FROM session_released WHERE session_id = ?1",
            params![session.session_id],
        )?;
        release_leases(tx, ttl, &session.session_id, None, now_ms)?
    } else {
        release_leases(tx, ttl, &session.session_id, Some(&spec.park), now_ms)?
    };
    let receipt = if let Some(changes) = changes {
        let receipt = Abandonment {
            session_id: session.session_id.clone(),
            from,
            turn: session.turn,
            incarnation,
            actor: actor.into(),
            cause: need("cause", &spec.cause)?.clone(),
            attestation: need("attestation", &spec.attestation)?.clone(),
            pid: identity.as_ref().map(|t| t.pid),
            pid_start: identity.as_ref().map(|t| t.pid_start.clone()),
            boot_id: identity.map(|t| t.boot_id),
            harness_session_reason: spec.harness_session_reason.clone(),
            recorded_ms: now_ms,
            log_seq: seq,
            released: released.clone(),
            cancelled: changes.cancelled,
            reopened: changes.reopened,
        };
        receipt.save(tx)?;
        Some(receipt)
    } else {
        None
    };
    Ok(Moved {
        receipt,
        session,
        turn,
        from: Some(from),
        replayed: false,
        seq: Some(seq),
        released,
    })
}

/// Releases the session's leases in `tx`, recording each: every active
/// one it holds when `park` is `None`; else those named in `park`, each
/// remembered in `session_released` for a later resume. A parked id that
/// isn't an active lease of this session is refused, and nothing changes.
pub(super) fn release_leases(
    tx: &rusqlite::Transaction<'_>,
    ttl: mdkg_coord::Ms,
    session: &str,
    park: Option<&[String]>,
    now_ms: u64,
) -> Result<Vec<String>, SessionError> {
    use mdkg_coord::{Command, LeaseId};
    if park.is_some_and(<[String]>::is_empty) {
        return Ok(Vec::new());
    }
    let (mut seq, mut coordinator) = crate::store::load(tx, ttl)?;
    let leases: Vec<mdkg_coord::Lease> = match park {
        None => coordinator.session_leases(session).cloned().collect(),
        Some(ids) => {
            let mut picked = Vec::with_capacity(ids.len());
            for id in ids {
                let lease = coordinator
                    .lease(&LeaseId(id.clone()))
                    .filter(|l| {
                        l.status == mdkg_coord::Status::Active
                            && l.session.as_deref() == Some(session)
                    })
                    .ok_or_else(|| SessionError::Field {
                        field: "park",
                        why: format!("{id} is no active lease of this session"),
                    })?;
                picked.push(lease.clone());
            }
            picked.sort_by(|a, b| a.id.cmp(&b.id));
            picked.dedup_by(|a, b| a.id == b.id);
            picked
        }
    };
    let mut released = Vec::with_capacity(leases.len());
    for lease in leases {
        let command = Command::Release {
            owner: lease.owner.clone(),
            lease: lease.id.clone(),
            now: now_ms,
        };
        let outcome = coordinator.apply(&command);
        if let Some(error) = outcome.error() {
            return Err(SessionError::Lease(error.clone()));
        }
        seq += 1;
        Store::save(tx, seq, &command, &outcome, &mut coordinator)?;
        if park.is_some() {
            let mode = serde_json::to_value(lease.mode).map_err(StoreError::from)?;
            tx.execute(
                "INSERT INTO session_released
                     (session_id, scope, owner, mode, node, branch, lease, released_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (session_id, lease) DO UPDATE SET scope = excluded.scope,
                     owner = excluded.owner, mode = excluded.mode, node = excluded.node,
                     branch = excluded.branch, released_ms = excluded.released_ms",
                params![
                    session,
                    lease.scope.as_str(),
                    lease.owner,
                    mode.as_str().unwrap_or("exclusive"),
                    lease.node,
                    lease.branch,
                    lease.id.0,
                    i(now_ms)
                ],
            )?;
        }
        released.push(lease.id.0);
    }
    Ok(released)
}
