//! A session's state and owner, the transition table, and its errors.

use super::*;

/// A session's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    Planned,
    Starting,
    Running,
    Waiting,
    Done,
    Closed,
    Interrupted,
    Held,
    Parked,
}

impl State {
    pub const ALL: [State; 9] = [
        State::Planned,
        State::Starting,
        State::Running,
        State::Waiting,
        State::Done,
        State::Closed,
        State::Interrupted,
        State::Held,
        State::Parked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            State::Planned => "planned",
            State::Starting => "starting",
            State::Running => "running",
            State::Waiting => "waiting",
            State::Done => "done",
            State::Closed => "closed",
            State::Interrupted => "interrupted",
            State::Held => "held",
            State::Parked => "parked",
        }
    }

    pub fn parse(text: &str) -> Option<State> {
        State::ALL.into_iter().find(|s| s.as_str() == text)
    }

    pub(crate) fn event_type(self) -> &'static str {
        use mdkg_format::event_type as kind;
        match self {
            State::Planned => kind::SESSION_PLANNED,
            State::Starting => kind::SESSION_STARTING,
            State::Running => kind::SESSION_RUNNING,
            State::Waiting => kind::SESSION_WAITING,
            State::Done => kind::SESSION_DONE,
            State::Closed => kind::SESSION_CLOSED,
            State::Interrupted => kind::SESSION_INTERRUPTED,
            State::Held => kind::SESSION_HELD,
            State::Parked => kind::SESSION_PARKED,
        }
    }

    /// Whether the recorded state indicates an open turn, regardless of process evidence.
    pub fn is_running(self) -> bool {
        matches!(self, State::Starting | State::Running)
    }

    /// Compatibility alias for [`Self::is_running`].
    pub fn has_process(self) -> bool {
        self.is_running()
    }

    /// Whether the recorded state is live without being `starting` or `running`.
    pub fn is_unresolved(self) -> bool {
        self.live() && !self.is_running()
    }

    /// Whether the session still counts as live: not `done` or `closed`.
    pub fn live(self) -> bool {
        !matches!(self, State::Done | State::Closed)
    }

    /// Whether an external session in this state may hold queue claims
    /// ([`crate::queue`]): not `done`, `closed` or `interrupted`. Its
    /// touch renews their leases in any of these states.
    pub fn holds_claims(self) -> bool {
        !matches!(self, State::Done | State::Closed | State::Interrupted)
    }

    /// The reasons a move to this state takes: `Some(list)` for a fixed
    /// set, `Some(&[])` for none, `None` for any short token.
    pub fn reasons(self) -> Option<&'static [&'static str]> {
        match self {
            State::Waiting => Some(&["review", "answer", "wave", "lease", "escalation"]),
            State::Done => Some(&["merge_ready", "verdict", "report", "abandoned"]),
            State::Parked => Some(&["stop", "usage"]),
            State::Interrupted | State::Held => None,
            State::Planned | State::Starting | State::Running | State::Closed => Some(&[]),
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who runs a session's processes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owner {
    /// The agent service: its writes are fenced by the incarnation, and a
    /// boot interrupts what it left running.
    #[default]
    Managed,
    /// An attached session the service didn't start: fenced by its own id
    /// and state, and left alone by a boot.
    External,
}

impl Owner {
    pub const ALL: [Owner; 2] = [Owner::Managed, Owner::External];

    pub fn as_str(self) -> &'static str {
        match self {
            Owner::Managed => "managed",
            Owner::External => "external",
        }
    }

    pub fn parse(text: &str) -> Option<Owner> {
        Owner::ALL.into_iter().find(|o| o.as_str() == text)
    }
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The transition table: whether a session in `from` may move to `to`.
pub fn allowed(from: State, to: State) -> bool {
    use State::*;
    match from {
        Planned => matches!(to, Starting | Held | Parked | Done),
        Starting => matches!(to, Running | Interrupted),
        Running => matches!(to, Waiting | Done | Interrupted | Held | Parked),
        Waiting => matches!(to, Starting | Waiting | Done | Held | Parked),
        Interrupted => matches!(to, Starting | Held | Parked | Done),
        Held => matches!(to, Starting | Parked | Done),
        Parked => matches!(to, Starting | Parked | Held | Done),
        Done => matches!(to, Closed),
        Closed => false,
    }
}

/// A short token: 1 to 64 lowercase ASCII letters, digits, `_` or `-`.
pub fn token(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Why a session write changed nothing.
#[derive(Debug)]
pub enum SessionError {
    ActorNotAllowed,
    AbandonConflict,
    InvalidIdentity,
    Abandoned,
    /// No incarnation was ever booted in this store.
    NoIncarnation,
    /// The write named an incarnation that isn't the newest.
    StaleIncarnation {
        given: u64,
        current: u64,
    },
    /// No session has this id.
    NotFound(String),
    /// The transition table refuses this move.
    BadTransition {
        from: State,
        to: State,
    },
    /// The reason doesn't fit the state moved to.
    BadReason {
        to: State,
        reason: Option<String>,
    },
    /// A field the move needs is missing, or isn't well formed.
    Field {
        field: &'static str,
        why: String,
    },
    /// An open key was used before, for a session with other fields.
    KeyReused {
        session_id: String,
    },
    /// A launch key was used before, for a different turn or predecessor.
    LaunchKeyReused {
        session_id: String,
        turn: u64,
    },
    /// A live session already has this task and type (for a reviewer with a
    /// lane: this lane, or a reviewer with no lane).
    TaskBusy {
        session_id: String,
    },
    /// The session's current state isn't the expected `from` state.
    StateMismatch {
        expected: State,
        current: State,
    },
    /// `running`, `touch`, or `boot` named a turn that isn't the session's open turn.
    TurnMismatch {
        given: u64,
        current: u64,
    },
    /// `expected_turn` didn't match the session's current turn.
    ExpectedTurnMismatch {
        given: u64,
        current: u64,
    },
    Store(StoreError),
    /// The lease engine refused a release the move needed.
    Lease(mdkg_coord::Error),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ActorNotAllowed => {
                f.write_str("only a person or the current coordinator may abandon a session")
            }
            Self::AbandonConflict => {
                f.write_str("the request differs from the recorded abandonment")
            }
            Self::InvalidIdentity => {
                f.write_str("the session's recorded turn or process identity is inconsistent")
            }
            Self::Abandoned => f.write_str("an abandoned session cannot start again"),
            Self::NoIncarnation => f.write_str("no service incarnation was booted in this store"),
            Self::StaleIncarnation { given, current } => write!(
                f,
                "incarnation {given} is not the store's newest ({current}): its writer was replaced"
            ),
            Self::NotFound(id) => write!(f, "no session {id}"),
            Self::BadTransition { from, to } => {
                write!(f, "a {from} session can't move to {to}")
            }
            Self::BadReason { to, reason: None } => write!(f, "a move to {to} needs a reason"),
            Self::BadReason {
                to,
                reason: Some(_),
            } => match to.reasons() {
                Some([]) => write!(f, "a move to {to} takes no reason"),
                Some(list) => write!(f, "a move to {to} takes one of: {}", list.join(", ")),
                None => write!(f, "a {to} reason is a short lowercase token"),
            },
            Self::Field { field, why } => write!(f, "`{field}` {why}"),
            Self::KeyReused { session_id } => write!(
                f,
                "the open key was used for session {session_id}, with other fields"
            ),
            Self::LaunchKeyReused { session_id, turn } => write!(
                f,
                "the launch key was already used for turn {turn} of session {session_id}"
            ),
            Self::TaskBusy { session_id } => write!(
                f,
                "session {session_id} is live with the same task and type (for a reviewer, \
                 the same lane, or a reviewer naming none)"
            ),
            Self::StateMismatch { expected, current } => {
                write!(f, "session is in {current}, not the expected {expected}")
            }
            Self::TurnMismatch { given, current } => {
                write!(f, "turn {given} isn't the session's open turn ({current})")
            }
            Self::ExpectedTurnMismatch { given, current } => {
                write!(
                    f,
                    "turn {given} isn't the session's current turn ({current})"
                )
            }
            Self::Store(e) => write!(f, "{e}"),
            Self::Lease(e) => write!(f, "{e}"),
        }
    }
}

impl From<StoreError> for SessionError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<rusqlite::Error> for SessionError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(e.into())
    }
}
