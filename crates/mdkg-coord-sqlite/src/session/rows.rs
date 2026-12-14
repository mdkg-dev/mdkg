//! Reading session, turn and incarnation rows, and the writer fence.

use super::*;

/// Whether the sessions table has column `name` yet (`owner`, `lane`).
pub(super) fn has_column(conn: &Connection, name: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = ?1")?
        .exists([name])?)
}

/// The columns a session read selects on `conn`: a store a build before
/// the `owner` column wrote, and no session write of this build has
/// touched since, reads every row as managed, and one before the `lane`
/// column every row with no lane.
pub(super) fn session_columns(conn: &Connection) -> Result<String, StoreError> {
    let columns = match (has_column(conn, "owner")?, has_column(conn, "lane")?) {
        (true, true) => session_columns!("owner", "lane"),
        (true, false) => session_columns!("owner", "NULL"),
        (false, true) => session_columns!("NULL", "lane"),
        (false, false) => session_columns!("NULL", "NULL"),
    };
    // A pre-upgrade snapshot has no receipt table. A missing table on
    // schema 10 is an error, never permission to replay an old launch.
    let cause =
        if crate::store::meta(conn, "schema")?.as_deref() == Some(crate::store::SCHEMA_VERSION) {
            "(SELECT cause FROM session_abandonments a WHERE a.session_id = sessions.session_id)"
        } else {
            "NULL"
        };
    Ok(format!("{columns}, {cause}"))
}

pub(super) const TURN_COLUMNS: &str = "session_id, turn, launch_key, incarnation, pid, pid_start, boot_id, \
     started_ms, running_ms, last_output_ms, ended_ms, exit";

pub(super) fn u(n: i64) -> u64 {
    u64::try_from(n).unwrap_or_default()
}

pub(super) fn ou(n: Option<i64>) -> Option<u64> {
    n.map(u)
}

pub(super) fn i(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(super) fn session_row(r: &Row<'_>) -> rusqlite::Result<SessionRow> {
    let state: String = r.get(14)?;
    Ok(SessionRow {
        abandonment_cause: r.get(23)?,
        session_id: r.get(0)?,
        open_key: r.get(1)?,
        kind: r.get(2)?,
        flow: r.get(3)?,
        task: r.get(4)?,
        lane: r.get(22)?,
        reports_to: r.get(5)?,
        harness: r.get(6)?,
        model: r.get(7)?,
        effort: r.get(8)?,
        harness_session: r.get(9)?,
        harness_session_reason: r.get(10)?,
        cwd: r.get(11)?,
        branch: r.get(12)?,
        head: r.get(13)?,
        state: State::parse(&state).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                14,
                rusqlite::types::Type::Text,
                format!("unknown session state {state:?}").into(),
            )
        })?,
        reason: r.get(15)?,
        wait_on: r.get(16)?,
        turn: u(r.get(17)?),
        created_ms: u(r.get(18)?),
        updated_ms: u(r.get(19)?),
        closed_ms: ou(r.get(20)?),
        owner: match r.get::<_, Option<String>>(21)? {
            None => Owner::Managed,
            Some(text) => Owner::parse(&text).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    21,
                    rusqlite::types::Type::Text,
                    format!("unknown session owner {text:?}").into(),
                )
            })?,
        },
    })
}

pub(super) fn turn_row(r: &Row<'_>) -> rusqlite::Result<TurnRow> {
    Ok(TurnRow {
        session_id: r.get(0)?,
        turn: u(r.get(1)?),
        launch_key: r.get(2)?,
        incarnation: u(r.get(3)?),
        pid: r
            .get::<_, Option<i64>>(4)?
            .and_then(|p| u32::try_from(p).ok()),
        pid_start: r.get(5)?,
        boot_id: r.get(6)?,
        started_ms: u(r.get(7)?),
        running_ms: ou(r.get(8)?),
        last_output_ms: ou(r.get(9)?),
        ended_ms: ou(r.get(10)?),
        exit: r.get(11)?,
    })
}

pub(super) fn incarnation_row(r: &Row<'_>) -> rusqlite::Result<Incarnation> {
    Ok(Incarnation {
        incarnation: u(r.get(0)?),
        boot_id: r.get(1)?,
        pid: r
            .get::<_, Option<i64>>(2)?
            .and_then(|p| u32::try_from(p).ok()),
        actor: r.get(3)?,
        started_ms: u(r.get(4)?),
    })
}

/// Whether the session tables exist yet.
pub(super) fn present(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions'")?
        .exists([])?)
}

/// The store's newest incarnation, if any session write minted one. The
/// queue reads it to tell a live claim from a stranded one
/// ([`crate::queue`]).
pub(crate) fn newest(conn: &Connection) -> Result<Option<Incarnation>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT incarnation, boot_id, pid, actor, started_ms FROM session_incarnations
             ORDER BY incarnation DESC LIMIT 1",
            [],
            incarnation_row,
        )
        .optional()?)
}

/// Whether any incarnation table exists yet: a store no session write
/// touched has none, and so no incarnation.
pub(crate) fn booted(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .prepare(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_incarnations'",
        )?
        .exists([])?)
}

/// What [`vet`] found a transition to be.
pub(super) struct CheckedMove {
    pub session: SessionRow,
    pub identity: Option<abandon::Identity>,
}

pub(super) enum Vetted {
    /// A start or abandonment whose original move already committed.
    Replay(Box<Moved>),
    /// A move the table allows, of this session.
    Moves(Box<CheckedMove>),
}

/// The checks a transition passes before it writes anything: the session
/// and its writer's fence ([`writer`]), a replayed start, any expected
/// current state or turn, the table, the reason and the exit. Returns
/// the incarnation the move records too.
pub(super) fn vet(
    conn: &Connection,
    actor: &str,
    incarnation: Option<u64>,
    spec: &TransitionSpec,
    to: State,
) -> Result<(Vetted, u64), SessionError> {
    let session = found(conn, incarnation, &spec.session_id)?;
    let incarnation = writer(conn, session.owner, incarnation)?;
    let from = session.state;
    if spec.cause.is_some() {
        abandon::authorize(conn, actor)?;
        if !from.live() {
            return Ok((abandon::replay(conn, actor, session, spec)?, incarnation));
        }
    }
    if to == State::Starting {
        if session.abandonment_cause.is_some() {
            return Err(SessionError::Abandoned);
        }
        let key = need("key", &spec.key)?;
        if let Some(turn) = turn_by_key(conn, &session.session_id, key)? {
            let turn_ok = spec
                .expected_turn
                .is_none_or(|expected| turn.turn.checked_sub(1) == Some(expected));
            let from_ok = match spec.expected_from {
                None => true,
                Some(expected) => {
                    pages::local_start_from(conn, &session.session_id, turn.turn)? == Some(expected)
                }
            };
            if from_ok && turn_ok {
                return Ok((
                    Vetted::Replay(Box::new(Moved {
                        receipt: None,
                        session,
                        turn: Some(turn),
                        from: Some(from),
                        replayed: true,
                        seq: None,
                        released: Vec::new(),
                    })),
                    incarnation,
                ));
            }
            if let Some(expected) = spec.expected_from
                && from != expected
            {
                return Err(SessionError::StateMismatch {
                    expected,
                    current: from,
                });
            }
            if let Some(expected) = spec.expected_turn
                && session.turn != expected
            {
                return Err(SessionError::ExpectedTurnMismatch {
                    given: expected,
                    current: session.turn,
                });
            }
            return Err(SessionError::LaunchKeyReused {
                session_id: session.session_id,
                turn: turn.turn,
            });
        }
    }
    if let Some(expected) = spec.expected_from
        && from != expected
    {
        return Err(SessionError::StateMismatch {
            expected,
            current: from,
        });
    }
    if let Some(expected) = spec.expected_turn
        && session.turn != expected
    {
        return Err(SessionError::ExpectedTurnMismatch {
            given: expected,
            current: session.turn,
        });
    }
    if !allowed(from, to) {
        return Err(SessionError::BadTransition { from, to });
    }
    check_reason(to, &spec.reason)?;
    let ends_turn = from.has_process() && !to.has_process();
    if spec.exit.is_some() && !ends_turn {
        return Err(SessionError::Field {
            field: "exit",
            why: "is only for a move that ends a turn".into(),
        });
    }
    let identity = if spec.cause.is_some() {
        abandon::identity(conn, &session)?
    } else {
        None
    };
    Ok((
        Vetted::Moves(Box::new(CheckedMove { session, identity })),
        incarnation,
    ))
}

/// The session a write names. A writer that names an incarnation is
/// fenced before it learns whether the session exists, as before owners:
/// a stale managed writer hears it is stale, not that a session is gone.
pub(super) fn found(
    conn: &Connection,
    incarnation: Option<u64>,
    id: &str,
) -> Result<SessionRow, SessionError> {
    match load(conn, id)? {
        Some(session) => Ok(session),
        None => {
            if let Some(given) = incarnation {
                fence(conn, given)?;
            }
            Err(SessionError::NotFound(id.into()))
        }
    }
}

/// The fence for a write to a session `owner` owns, and the incarnation
/// the write records. A managed session's writer must name the store's
/// newest incarnation. An external session's process isn't the service's,
/// so a restart of the service doesn't make its writer stale: its writes
/// are fenced by its id and state alone, any incarnation it names is
/// ignored, and it records the newest (0 before the first boot).
pub(super) fn writer(
    conn: &Connection,
    owner: Owner,
    given: Option<u64>,
) -> Result<u64, SessionError> {
    match owner {
        Owner::Managed => {
            let given = given.ok_or_else(|| SessionError::Field {
                field: "incarnation",
                why: "is required for a managed session: the number `session boot` returned".into(),
            })?;
            fence(conn, given)?;
            Ok(given)
        }
        Owner::External => Ok(newest(conn)?.map_or(0, |n| n.incarnation)),
    }
}

/// The session a queue write is made for ([`crate::queue::Writer`]), past
/// the fence a write to it passes ([`writer`]), and the incarnation the
/// write records. A store with no session tables has no session: a writer
/// that names an incarnation hears there was no boot.
pub(crate) fn writer_of(
    conn: &Connection,
    id: &str,
    incarnation: Option<u64>,
) -> Result<(SessionRow, u64), SessionError> {
    if !present(conn)? {
        return Err(match incarnation {
            Some(_) => SessionError::NoIncarnation,
            None => SessionError::NotFound(id.into()),
        });
    }
    let session = found(conn, incarnation, id)?;
    let recorded = writer(conn, session.owner, incarnation)?;
    Ok((session, recorded))
}

/// Refuses unless `given` is the newest incarnation. The queue's writes
/// use the same fence ([`crate::queue`]).
pub(crate) fn fence(conn: &Connection, given: u64) -> Result<(), SessionError> {
    match newest(conn)? {
        None => Err(SessionError::NoIncarnation),
        Some(n) if n.incarnation == given => Ok(()),
        Some(n) => Err(SessionError::StaleIncarnation {
            given,
            current: n.incarnation,
        }),
    }
}

pub(super) fn load(conn: &Connection, id: &str) -> Result<Option<SessionRow>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {} FROM sessions WHERE session_id = ?1",
                session_columns(conn)?
            ),
            [id],
            session_row,
        )
        .optional()?)
}

pub(super) fn load_turn(
    conn: &Connection,
    id: &str,
    turn: u64,
) -> Result<Option<TurnRow>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {TURN_COLUMNS} FROM session_turns WHERE session_id = ?1 AND turn = ?2"
            ),
            params![id, i(turn)],
            turn_row,
        )
        .optional()?)
}

pub(super) fn turn_by_key(
    conn: &Connection,
    id: &str,
    key: &str,
) -> Result<Option<TurnRow>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {TURN_COLUMNS} FROM session_turns WHERE session_id = ?1 AND launch_key = ?2"
            ),
            params![id, key],
            turn_row,
        )
        .optional()?)
}

pub(super) fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}
