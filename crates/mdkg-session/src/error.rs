//! Launcher errors, each with the stable dotted code the CLI
//! reports. Codes from the mail CLI pass through unchanged.

use std::fmt;

/// Maps to the output contract's stable process exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Bad arguments (exit 1).
    Usage,
    /// Not found (exit 3).
    NotFound,
    /// An internal or agent failure (exit 4).
    Failure,
    /// A coordination conflict, such as a turn already running (exit 5).
    Conflict,
}

impl ErrorKind {
    pub fn exit_code(self) -> u8 {
        match self {
            ErrorKind::Usage => 1,
            ErrorKind::NotFound => 3,
            ErrorKind::Failure => 4,
            ErrorKind::Conflict => 5,
        }
    }

    /// The kind for an exit code from the mail CLI.
    pub fn from_exit(code: i32) -> Self {
        match code {
            1 => ErrorKind::Usage,
            3 => ErrorKind::NotFound,
            5 => ErrorKind::Conflict,
            _ => ErrorKind::Failure,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunError {
    pub kind: ErrorKind,
    /// A dotted code such as `run.agent_failed` or `coord.lease_held`.
    pub code: String,
    pub message: String,
    pub hint: Option<String>,
    /// The file the error is about, relative to the project root.
    pub path: Option<String>,
    /// A failed turn's class, where the turn classified it
    /// ([`crate::cause`]); none for other errors.
    pub cause: Option<crate::cause::Cause>,
    /// What the error is about, as data (a diagnostic's `facts`); boxed,
    /// so an error without any stays small.
    pub facts: Option<Box<mdkg_format::Facts>>,
}

impl RunError {
    pub fn new(kind: ErrorKind, code: &str, message: impl Into<String>) -> Self {
        Self {
            kind,
            code: code.to_string(),
            message: message.into(),
            hint: None,
            path: None,
            cause: None,
            facts: None,
        }
    }

    /// The error with a failed turn's class.
    pub fn with_cause(mut self, cause: crate::cause::Cause) -> Self {
        self.cause = Some(cause);
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Adds `hint` after any hint the error already has.
    pub fn and_hint(mut self, hint: impl Into<String>) -> Self {
        let hint = hint.into();
        self.hint = Some(match self.hint.take() {
            Some(h) => format!("{h}; {hint}"),
            None => hint,
        });
        self
    }

    pub fn usage(code: &str, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Usage, code, message)
    }

    pub fn failure(code: &str, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Failure, code, message)
    }

    pub fn io(what: &str, e: std::io::Error) -> Self {
        Self::failure(CODE_IO, format!("{what}: {e}"))
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RunError {}

/// No agent by that name, and no `--harness` and `--role` to create it.
pub const CODE_UNKNOWN_AGENT: &str = "run.unknown_agent";
/// The agent process failed, timed out, or reported an error.
pub const CODE_AGENT_FAILED: &str = "run.agent_failed";
/// The harness's login hit its usage limit and the turn was refused: the
/// receipt and fault carry the limit (window, used_pct, reset_at).
pub const CODE_LIMIT_REACHED: &str = "run.limit_reached";
/// `agents stop --now` interrupted the turn: it's recorded as stopped, not
/// failed, and never retried.
pub const CODE_STOPPED: &str = "run.stopped";
/// The agent ran without the sandbox its role requires.
pub const CODE_SANDBOX_MISMATCH: &str = "run.sandbox_mismatch";
/// The agent finished without a final message to import.
pub const CODE_NO_REPLY: &str = "run.no_reply";
/// The mail CLI couldn't be run, or its output wasn't the JSON contract.
pub const CODE_MAIL_FAILED: &str = "run.mail_failed";
/// The launcher's own files couldn't be read or written.
pub const CODE_IO: &str = "run.io_failed";
/// A harness and role combination v0.1 doesn't run.
pub const CODE_UNSUPPORTED: &str = "run.unsupported";
/// A turn refused before the harness ran: the harness isn't signed in, or
/// only with an API key, and nothing marked the turn to bill mdkg's key.
pub const CODE_LOGIN_REQUIRED: &str = "run.login_required";
/// A worker's turn left its branch, or would commit to a protected one.
pub const CODE_BRANCH: &str = "run.branch_refused";
/// `--watch` stopped after failed turns in a row; the mail waits for a
/// human.
pub const CODE_TOO_MANY_FAILURES: &str = "run.too_many_failures";
/// An agent's folder isn't inside one of the repository's worktrees.
pub const CODE_CWD_OUTSIDE: &str = "run.cwd_outside";
/// An agent's earlier harness still runs with no launcher of its turn, or
/// can't be shown gone: no new turn of the agent starts until it ends.
pub const CODE_HARNESS_ORPHANED: &str = "run.harness_orphaned";
/// `--as-caller-pid` from a process `coordination.trusted_callers` doesn't
/// name.
pub const CODE_CALLER_UNTRUSTED: &str = "run.caller_untrusted";
/// `--as-caller-pid` naming a process that has exited (or isn't this
/// user's, or is this command or its parent): it's never judged as this
/// one.
pub const CODE_CALLER_UNREADABLE: &str = "run.caller_unreadable";

impl RunError {
    /// The graph error a command reports for this one: its kind, its facts,
    /// and its code when it's one the closed set names. Any other code is reported
    /// as a mail failure (`run.mail_failed`), so the code set stays closed.
    pub fn into_graph_error(self) -> mdkg_graph::GraphError {
        let e = self;
        use mdkg_graph::ErrorKind as Graph;
        let kind = match e.kind {
            ErrorKind::Usage => Graph::Usage,
            ErrorKind::NotFound => Graph::NotFound,
            ErrorKind::Failure => Graph::Failure,
            ErrorKind::Conflict => Graph::Conflict,
        };
        let code = mdkg_format::Code::parse(&e.code).unwrap_or(mdkg_format::Code::RunMailFailed);
        let mut d = mdkg_format::Diagnostic::error(code, e.message);
        d.hint = e.hint;
        d.path = e.path;
        if let Some(facts) = e.facts {
            d.facts = *facts;
        }
        mdkg_graph::GraphError::new(kind, d)
    }
}
