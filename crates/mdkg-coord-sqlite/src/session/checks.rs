//! Records and field checks for opens and transitions.

use super::*;

/// Appends one `session.transition` record about `session`.
pub(super) fn record(
    conn: &Connection,
    actor: &str,
    session: &SessionRow,
    from: Option<State>,
    incarnation: u64,
    turn: Option<&TurnRow>,
) -> Result<u64, StoreError> {
    let mut body = obj(json!({
        "session": session.session_id,
        "type": session.kind,
        "owner": session.owner.as_str(),
        "from": from.map(State::as_str),
        "to": session.state.as_str(),
        "incarnation": incarnation,
        "turn": session.turn,
    }));
    let mut put = |key: &str, value: &Option<String>| {
        if let Some(v) = value {
            body.insert(key.into(), v.clone().into());
        }
    };
    put("reason", &session.reason);
    if session.state == State::Done {
        put("cause", &session.abandonment_cause);
    }
    put("wait_on", &session.wait_on);
    put("task", &session.task);
    put("head", &session.head);
    if let Some(t) = turn {
        if let Some(pid) = t.pid {
            body.insert("pid".into(), pid.into());
        }
        if let Some(exit) = &t.exit {
            body.insert("exit".into(), exit.clone().into());
        }
    }
    let subject = vec![format!("session:{}", session.session_id)];
    let (seq, _) = crate::log::append(conn, actor, TRANSITION, subject, body)?;
    Ok(seq)
}

pub(super) fn check_reason(to: State, reason: &Option<String>) -> Result<(), SessionError> {
    let ok = match (to.reasons(), reason.as_deref()) {
        (Some([]), None) => true,
        (Some([]), Some(_)) => false,
        (Some(list), Some(r)) => list.contains(&r),
        (Some(_), None) => false,
        (None, Some(r)) => token(r),
        (None, None) => false,
    };
    if ok {
        Ok(())
    } else {
        Err(SessionError::BadReason {
            to,
            reason: reason.clone(),
        })
    }
}

pub(super) fn need<'a, T>(
    field: &'static str,
    value: &'a Option<T>,
) -> Result<&'a T, SessionError> {
    value.as_ref().ok_or(SessionError::Field {
        field,
        why: "is required for this move".into(),
    })
}

pub(super) fn check_token(field: &'static str, value: &str) -> Result<(), SessionError> {
    if token(value) {
        Ok(())
    } else {
        Err(SessionError::Field {
            field,
            why: "is a short lowercase token (letters, digits, `_`, `-`)".into(),
        })
    }
}

/// A lane is a reviewer agent's name, so it takes the grammar of every
/// committed agent name ([`mdkg_session::state::check_name`]): 1 to 120 of
/// lowercase letters, digits, `-`, `_`, `.` and `:`, no reserved prefix. A
/// short token alone would refuse a legal reviewer's first session.
pub(super) fn check_lane(lane: &str) -> Result<(), SessionError> {
    mdkg_session::state::check_name(lane).map_err(|_| SessionError::Field {
        field: "lane",
        why: "is an agent name: 1 to 120 of lowercase letters, digits, `-`, `_`, `.` and `:`, \
              not human:*, role:*, run:*, mdkg:* or graph:*"
            .into(),
    })
}

pub(super) fn check_text(field: &'static str, value: &Option<String>) -> Result<(), SessionError> {
    match value {
        Some(v) if v.is_empty() || v.len() > 4096 || v.chars().any(char::is_control) => {
            Err(SessionError::Field {
                field,
                why: "is 1 to 4096 characters with no control characters".into(),
            })
        }
        _ => Ok(()),
    }
}

/// The UUID of `task` when it is a node id (`<type>-<uuid>`): the part
/// a retype keeps.
pub(super) fn node_uuid(task: &str) -> Option<String> {
    mdkg_format::id::NodeId::parse(task)
        .ok()
        .map(|id| id.uuid().to_string())
}

impl OpenSpec {
    pub(super) fn check(&self) -> Result<(), SessionError> {
        check_text("key", &Some(self.key.clone()))?;
        check_token("type", &self.kind)?;
        if let Some(lane) = &self.lane {
            check_lane(lane)?;
            if self.kind != REVIEWER {
                return Err(SessionError::Field {
                    field: "lane",
                    why: format!("is only for a `{REVIEWER}` session"),
                });
            }
        }
        for (field, value) in [
            ("flow", &self.flow),
            ("task", &self.task),
            ("reports_to", &self.reports_to),
            ("harness", &self.harness),
            ("model", &self.model),
            ("effort", &self.effort),
            ("harness_session", &self.harness_session),
            ("cwd", &self.cwd),
            ("branch", &self.branch),
            ("head", &self.head),
        ] {
            check_text(field, value)?;
        }
        Ok(())
    }

    /// The launch context this spec opens with, as stored: a later
    /// transition may move the row's own copies, so a replay compares
    /// against this. A lane is its fifth element: a build from before
    /// lanes compares this text against its own four-element context, so
    /// it never replays a laned session's key as one with no lane, while
    /// an open with no lane stores the context it always did.
    pub(super) fn context(&self) -> String {
        let (hs, cwd, branch, head) = (&self.harness_session, &self.cwd, &self.branch, &self.head);
        match &self.lane {
            None => json!([hs, cwd, branch, head]),
            Some(lane) => json!([hs, cwd, branch, head, lane]),
        }
        .to_string()
    }

    /// Whether `row`, opened with launch context `context`, is the
    /// session this spec opened: every field it names must match.
    pub(super) fn same(&self, row: &SessionRow, context: &str) -> bool {
        row.open_key == self.key
            && row.kind == self.kind
            && row.owner == self.owner
            && row.flow == self.flow
            && row.task == self.task
            && row.lane == self.lane
            && row.reports_to == self.reports_to
            && row.harness == self.harness
            && row.model == self.model
            && row.effort == self.effort
            && context == self.context()
    }
}

impl TransitionSpec {
    pub(super) fn check(&self) -> Result<State, SessionError> {
        let to = *need("to", &self.to)?;
        for (field, value) in [
            ("wait_on", &self.wait_on),
            ("key", &self.key),
            ("pid_start", &self.pid_start),
            ("boot_id", &self.boot_id),
            ("harness_session", &self.harness_session),
            ("cwd", &self.cwd),
            ("branch", &self.branch),
            ("head", &self.head),
        ] {
            check_text(field, value)?;
        }
        if let Some(exit) = &self.exit {
            check_token("exit", exit)?;
        }
        if let Some(r) = &self.harness_session_reason {
            check_token("harness_session_reason", r)?;
        }
        if self.clear_harness_session {
            if self.harness_session.is_some() {
                return Err(SessionError::Field {
                    field: "clear_harness_session",
                    why: "is not given with harness_session".into(),
                });
            }
            need("harness_session_reason", &self.harness_session_reason)?;
        }
        if self.wait_on.is_some() && to != State::Waiting {
            return Err(SessionError::Field {
                field: "wait_on",
                why: "is only for a move to waiting".into(),
            });
        }
        if !self.park.is_empty() && to != State::Waiting {
            return Err(SessionError::Field {
                field: "park",
                why: "is only for a move to waiting".into(),
            });
        }
        self.check_abandonment(to)?;
        Ok(to)
    }
}
