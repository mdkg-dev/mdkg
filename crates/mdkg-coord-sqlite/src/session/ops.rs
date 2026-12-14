//! The session writes and reads on [`Store`].

use super::*;

impl Store {
    pub(super) fn session_tx(&mut self) -> Result<rusqlite::Transaction<'_>, SessionError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::store::check_schema(&tx)?;
        // Nothing here shows anyone mail: the commit rings the event
        // watchers only.
        crate::wake::attribute(&tx);
        tx.execute_batch(SCHEMA)?;
        boot::create(&tx)?;
        // Added after the tables shipped: nullable, so a build that
        // predates it reads and writes the rows as before.
        if !has_column(&tx, "owner")? {
            tx.execute_batch("ALTER TABLE sessions ADD COLUMN owner TEXT")?;
        }
        if !has_column(&tx, "lane")? {
            tx.execute_batch("ALTER TABLE sessions ADD COLUMN lane TEXT")?;
        }
        Ok(tx)
    }

    /// Mints the store's next incarnation for a service on `boot_id`
    /// (the machine's boot), and settles what older incarnations left
    /// with a process: each managed `starting` or `running` session
    /// becomes `interrupted`, its open turn ending `lost`. An external
    /// session's process isn't the service's, so it is left as it is. All
    /// in one transaction.
    pub fn session_boot(
        &mut self,
        actor: &str,
        boot_id: &str,
        pid: Option<u32>,
        now_ms: u64,
    ) -> Result<Booted, SessionError> {
        self.session_boot_with_dispositions(actor, boot_id, pid, &[], now_ms)
    }

    /// Opens a session in `planned`, minting its id with `mint`: a managed
    /// one under `incarnation`, which must be the newest; an external one
    /// with no fence ([`writer`]). The same key with the same fields
    /// returns the session it opened, writing nothing.
    pub fn session_open(
        &mut self,
        actor: &str,
        incarnation: impl Into<Option<u64>>,
        spec: &OpenSpec,
        now_ms: u64,
        mint: impl FnOnce() -> String,
    ) -> Result<Moved, SessionError> {
        spec.check()?;
        let tx = self.session_tx()?;
        let incarnation = writer(&tx, spec.owner, incarnation.into())?;
        let earlier = tx
            .query_row(
                &format!(
                    "SELECT {}, open_context FROM sessions WHERE open_key = ?1",
                    session_columns(&tx)?
                ),
                [&spec.key],
                |r| Ok((session_row(r)?, r.get::<_, String>(24)?)),
            )
            .optional()?;
        if let Some((row, context)) = earlier {
            if !spec.same(&row, &context) {
                return Err(SessionError::KeyReused {
                    session_id: row.session_id,
                });
            }
            return Ok(Moved {
                receipt: None,
                session: row,
                turn: None,
                from: None,
                replayed: true,
                seq: None,
                released: Vec::new(),
            });
        }
        if let Some(task) = &spec.task {
            // One live session per task and type; for a reviewer with a
            // lane, per lane: it shares the task with other lanes, never
            // with its own lane or with a reviewer that names none. The
            // immediate transaction makes the check and the insert one.
            // A node id's UUID is its identity: a row opened under the
            // node's type before a retype holds it under the new type
            // too (a node type has no `-`, so the UUID follows the first).
            let busy: Option<String> = tx
                .query_row(
                    "SELECT session_id FROM sessions
                     WHERE (task = ?1 OR substr(task, instr(task, '-') + 1) = ?4)
                     AND type = ?2 AND state NOT IN ('done', 'closed')
                     AND (?3 IS NULL OR lane IS NULL OR lane = ?3)
                     ORDER BY session_id LIMIT 1",
                    params![task, spec.kind, spec.lane, node_uuid(task)],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(session_id) = busy {
                return Err(SessionError::TaskBusy { session_id });
            }
        }
        let session = SessionRow {
            abandonment_cause: None,
            session_id: mint(),
            open_key: spec.key.clone(),
            kind: spec.kind.clone(),
            owner: spec.owner,
            flow: spec.flow.clone(),
            task: spec.task.clone(),
            lane: spec.lane.clone(),
            reports_to: spec.reports_to.clone(),
            harness: spec.harness.clone(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            harness_session: spec.harness_session.clone(),
            harness_session_reason: None,
            cwd: spec.cwd.clone(),
            branch: spec.branch.clone(),
            head: spec.head.clone(),
            state: State::Planned,
            reason: None,
            wait_on: None,
            turn: 0,
            created_ms: now_ms,
            updated_ms: now_ms,
            closed_ms: None,
        };
        tx.execute(
            "INSERT INTO sessions (session_id, open_key, type, state, turn, created_ms, updated_ms,
             open_context, owner, lane)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?5, ?6, ?7, ?8)",
            params![
                session.session_id,
                session.open_key,
                session.kind,
                session.state.as_str(),
                i(now_ms),
                spec.context(),
                session.owner.as_str(),
                session.lane
            ],
        )?;
        save(&tx, &session)?;
        let seq = record(&tx, actor, &session, None, incarnation, None)?;
        tx.commit()?;
        Ok(Moved {
            receipt: None,
            session,
            turn: None,
            from: None,
            replayed: false,
            seq: Some(seq),
            released: Vec::new(),
        })
    }

    /// Whether `spec` would move its session, without moving it: `false`
    /// when it replays an earlier start or abandonment,
    /// `true` when it moves, else the error the move itself would give.
    /// The checks that decide it are the move's own, read in one snapshot,
    /// so work done for a move before its transaction (claiming a session's
    /// leases again) is done only for a move that will be made.
    pub fn session_vet(
        &self,
        actor: &str,
        incarnation: impl Into<Option<u64>>,
        spec: &TransitionSpec,
    ) -> Result<bool, SessionError> {
        let to = spec.check()?;
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Err(SessionError::NoIncarnation);
        }
        Ok(matches!(
            vet(&tx, actor, incarnation.into(), spec, to)?,
            (Vetted::Moves(_), _)
        ))
    }

    /// Moves a session, if the transition table allows it: a managed one
    /// under `incarnation`, which must be the newest; an external one
    /// fenced by its own id and state ([`writer`]). A move to `starting`
    /// with a launch key the session already used returns that turn,
    /// writing nothing.
    pub fn session_transition(
        &mut self,
        actor: &str,
        incarnation: impl Into<Option<u64>>,
        spec: &TransitionSpec,
        now_ms: u64,
    ) -> Result<Moved, SessionError> {
        let to = spec.check()?;
        let ttl = self.ttl;
        let tx = self.session_tx()?;
        let (session, incarnation) = match vet(&tx, actor, incarnation.into(), spec, to)? {
            (Vetted::Replay(moved), _) => return Ok(*moved),
            (Vetted::Moves(session), incarnation) => (*session, incarnation),
        };
        let moved = finish_transition_in_tx(&tx, actor, ttl, incarnation, session, spec, now_ms)?;
        tx.commit()?;
        Ok(moved)
    }

    /// Notes that a running session's open turn `turn` gave output at
    /// `now_ms`, at most once every [`TOUCH_EVERY_MS`], and renews the
    /// lease of every queue claim the session holds that hasn't expired
    /// ([`crate::queue`]), every time: a liveness hint, with no record and
    /// no event. A managed session's writer names the newest incarnation;
    /// an external one's is fenced by the session's id, state and open
    /// turn ([`writer`]).
    ///
    /// An external session holds claims in every state but done, closed
    /// and interrupted ([`State::holds_claims`]), so its touch renews them
    /// in any of those states: one that isn't running has no open turn to
    /// note, and `turn`, if named, must be its newest.
    pub fn session_touch(
        &mut self,
        incarnation: impl Into<Option<u64>>,
        session_id: &str,
        turn: impl Into<Option<u64>>,
        now_ms: u64,
    ) -> Result<Touched, SessionError> {
        let (incarnation, turn) = (incarnation.into(), turn.into());
        let tx = self.session_tx()?;
        let session = found(&tx, incarnation, session_id)?;
        writer(&tx, session.owner, incarnation)?;
        let renews_only = session.owner == Owner::External
            && session.state != State::Running
            && session.state.holds_claims();
        if session.state != State::Running && !renews_only {
            return Err(SessionError::BadTransition {
                from: session.state,
                to: State::Running,
            });
        }
        if let Some(given) = turn
            && given != session.turn
        {
            return Err(SessionError::TurnMismatch {
                given,
                current: session.turn,
            });
        }
        let changed = if renews_only {
            0
        } else {
            let turn = *need("turn", &turn)?;
            tx.execute(
                "UPDATE session_turns SET last_output_ms = ?3
                 WHERE session_id = ?1 AND turn = ?2
                 AND (last_output_ms IS NULL OR last_output_ms <= ?3 - ?4)",
                params![session_id, i(turn), i(now_ms), i(TOUCH_EVERY_MS)],
            )?
        };
        let renewed = crate::queue::renew(&tx, session_id, now_ms)?;
        tx.commit()?;
        Ok(Touched {
            written: changed > 0,
            renewed,
        })
    }

    /// The newest incarnation, if any was booted.
    pub fn session_incarnation(&self) -> Result<Option<Incarnation>, StoreError> {
        if !present(&self.conn)? {
            return Ok(None);
        }
        newest(&self.conn)
    }

    /// The leases `session` gave up while waiting, to claim again when it
    /// resumes, in scope order. A store with no session tables has none.
    pub fn session_released(&self, session: &str) -> Result<Vec<Parked>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        reclaim::parked_in_tx(&tx, session)
    }

    /// Forgets a parked lease of `session` once its scope is claimed
    /// again. Keyed by the lease given up, not its scope: a session may
    /// have held one path on two branches.
    pub fn session_reclaimed(&mut self, session: &str, lease: &str) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::store::check_schema(&tx)?;
        tx.execute_batch(SCHEMA)?;
        tx.execute(
            "DELETE FROM session_released WHERE session_id = ?1 AND lease = ?2",
            params![session, lease],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The newest incarnation and the sessions `filter` selects, oldest
    /// first, each `starting` or `running` one with its open turn: all
    /// read in one snapshot, so a session and its process always agree.
    pub fn session_index(&self, filter: &Filter) -> Result<SessionIndex, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(SessionIndex::default());
        }
        let rows = list_sessions(&tx, filter)?;
        let mut open = tx.prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM session_turns WHERE session_id = ?1 AND turn = ?2
             AND ended_ms IS NULL"
        ))?;
        let mut sessions = Vec::with_capacity(rows.len());
        for row in rows {
            let process = if row.state.has_process() {
                open.query_row(params![row.session_id, i(row.turn)], turn_row)
                    .optional()?
            } else {
                None
            };
            sessions.push((row, process));
        }
        drop(open);
        let incarnation = newest(&tx)?;
        let boot_dispositions = boot::load_map(&tx)?;
        Ok(SessionIndex {
            incarnation,
            sessions,
            boot_dispositions,
        })
    }

    /// The sessions `filter` selects, oldest first.
    pub fn session_list(&self, filter: &Filter) -> Result<Vec<SessionRow>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(Vec::new());
        }
        list_sessions(&tx, filter)
    }
}

/// What [`Store::session_index`] read, in one snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionIndex {
    pub incarnation: Option<Incarnation>,
    /// Each session with its open turn, if it has a process.
    pub sessions: Vec<(SessionRow, Option<TurnRow>)>,
    /// Pending durable boot dispositions keyed by session id, from the same snapshot.
    pub boot_dispositions: BTreeMap<String, BootDispositionRow>,
}

pub(super) fn list_sessions(
    conn: &Connection,
    filter: &Filter,
) -> Result<Vec<SessionRow>, StoreError> {
    let mut sql = format!(
        "SELECT {} FROM sessions WHERE 1 = 1",
        session_columns(conn)?
    );
    let mut args: Vec<String> = Vec::new();
    if !filter.states.is_empty() {
        let marks: Vec<String> = filter
            .states
            .iter()
            .map(|s| {
                args.push(s.as_str().into());
                format!("?{}", args.len())
            })
            .collect();
        sql.push_str(&format!(" AND state IN ({})", marks.join(", ")));
    }
    if filter.live {
        sql.push_str(" AND state NOT IN ('done', 'closed')");
    }
    if let Some(task) = &filter.task {
        args.push(task.clone());
        sql.push_str(&format!(" AND task = ?{}", args.len()));
    }
    if let Some(kind) = &filter.kind {
        args.push(kind.clone());
        sql.push_str(&format!(" AND type = ?{}", args.len()));
    }
    if filter.has_boot_disposition {
        if !boot::present(conn)? {
            return Ok(Vec::new());
        }
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM session_boot_dispositions d \
             WHERE d.session_id = sessions.session_id)",
        );
    }
    sql.push_str(" ORDER BY created_ms, session_id");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), session_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

impl Store {
    /// One session with its turns, oldest first, read in one snapshot.
    pub fn session_show(
        &self,
        session_id: &str,
    ) -> Result<Option<(SessionRow, Vec<TurnRow>)>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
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
        Ok(Some((session, turns)))
    }

    /// Open served turns (`turns` table with `end_seq IS NULL`), as
    /// `(turn_id, agent)`. Returns empty when serve tables are absent.
    pub fn open_served_turns(&self) -> Result<Vec<(String, String)>, StoreError> {
        let has_turns: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'turns')",
            [],
            |r| r.get(0),
        )?;
        if !has_turns {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT turn_id, agent FROM turns WHERE end_seq IS NULL ORDER BY agent, number",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}
