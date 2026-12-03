use std::fmt;
use std::path::Path;

use mdkg_format::{Code, Diagnostic, FormatError};

use crate::index::relative_label;

/// How an error maps to a stable process exit code in the output contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Bad arguments (exit 1).
    Usage,
    /// Validation failed (exit 2).
    Validation,
    /// A lookup reported no match (exit 3).
    NotFound,
    /// The graph can't be read, or an internal failure (exit 4).
    Failure,
    /// A conflict or refusal based on current state (exit 5).
    Conflict,
    /// A blocking operation reached its deadline (exit 6).
    Timeout,
    /// A handle names several nodes (exit 7); the diagnostic lists them.
    Ambiguous,
    /// The graph's store is on another machine, and its transport didn't
    /// answer (exit 69, sysexits' `EX_UNAVAILABLE`).
    Unavailable,
}

impl ErrorKind {
    /// Every kind, in exit-code order: the published exit-code contract
    /// (docs/commands.md's "Exit codes", generated from this).
    pub const ALL: [ErrorKind; 8] = [
        ErrorKind::Usage,
        ErrorKind::Validation,
        ErrorKind::NotFound,
        ErrorKind::Failure,
        ErrorKind::Conflict,
        ErrorKind::Timeout,
        ErrorKind::Ambiguous,
        ErrorKind::Unavailable,
    ];

    /// What the exit code tells a caller, for the published contract.
    pub fn meaning(self) -> &'static str {
        match self {
            ErrorKind::Usage => "Bad arguments: an unknown command or flag, a missing or bad value",
            ErrorKind::Validation => {
                "A check found errors: `validate`, `verify`, `doctor`, `skills validate`, \
                 `entry gate` or `export`'s anchor check, or a write refused because the graph it would leave \
                 doesn't validate"
            }
            ErrorKind::NotFound => {
                "A lookup reported no match, such as `agents logs` for an unknown agent or \
                 `goal next` with no active goal. The status depends on the command: `agents stop` \
                 exits 1 for an unknown agent, and `goal current` exits 0 with no active goal."
            }
            ErrorKind::Failure => {
                "The graph, store or Keychain can't be read or written, or another failure"
            }
            ErrorKind::Conflict => {
                "A conflict or refusal based on current state, such as a lease someone else holds, \
                 a claim blocked by task template placeholders, or `migrate --dry-run` on an \
                 already migrated graph. Read the diagnostic before retrying."
            }
            ErrorKind::Timeout => "`msg wait` or `agents stop --wait` ran out of time",
            ErrorKind::Ambiguous => "A handle names several nodes; the diagnostic lists them",
            ErrorKind::Unavailable => {
                "The graph's store is on another machine (a reach entry in the machine-local \
                 config), and its transport couldn't be started or exited without an answer. \
                 Nothing ran locally."
            }
        }
    }

    /// The kind's place in [`ErrorKind::ALL`]. A new kind needs an arm here
    /// and in the test that lists every kind, which checks ALL holds it.
    pub const fn index(self) -> usize {
        match self {
            ErrorKind::Usage => 0,
            ErrorKind::Validation => 1,
            ErrorKind::NotFound => 2,
            ErrorKind::Failure => 3,
            ErrorKind::Conflict => 4,
            ErrorKind::Timeout => 5,
            ErrorKind::Ambiguous => 6,
            ErrorKind::Unavailable => 7,
        }
    }

    pub fn exit_code(self) -> u8 {
        match self {
            ErrorKind::Usage => 1,
            ErrorKind::Validation => 2,
            ErrorKind::NotFound => 3,
            ErrorKind::Failure => 4,
            ErrorKind::Conflict => 5,
            ErrorKind::Timeout => 6,
            ErrorKind::Ambiguous => 7,
            ErrorKind::Unavailable => 69,
        }
    }

    /// The kind a command's exit code names: `None` for 0 (success) and for
    /// a code no kind has. The inverse of [`ErrorKind::exit_code`], for a
    /// caller reading another mdkg's exit code.
    pub fn from_exit_code(code: i32) -> Option<ErrorKind> {
        ErrorKind::ALL
            .into_iter()
            .find(|k| i32::from(k.exit_code()) == code)
    }
}

/// An error that stops a command, carrying its coded diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphError {
    pub kind: ErrorKind,
    /// Boxed: errors travel in `Result`s, and a diagnostic is large.
    pub diagnostic: Box<Diagnostic>,
}

/// A refused actor or mailbox name is a usage error.
impl From<mdkg_format::actor::ActorError> for GraphError {
    fn from(e: mdkg_format::actor::ActorError) -> Self {
        Self {
            kind: ErrorKind::Usage,
            diagnostic: e.diagnostic,
        }
    }
}

impl GraphError {
    pub fn new(kind: ErrorKind, diagnostic: Diagnostic) -> Self {
        Self {
            kind,
            diagnostic: Box::new(diagnostic),
        }
    }

    pub fn failure(code: Code, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Failure, Diagnostic::error(code, message))
    }

    pub fn not_found(code: Code, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, Diagnostic::error(code, message))
    }

    pub fn usage(code: Code, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Usage, Diagnostic::error(code, message))
    }

    /// `node.ambiguous`: a handle names several nodes.
    pub fn ambiguous(message: impl Into<String>) -> Self {
        Self::new(
            ErrorKind::Ambiguous,
            Diagnostic::error(Code::NodeAmbiguous, message),
        )
    }

    pub fn conflict(code: Code, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, Diagnostic::error(code, message))
    }

    /// A format error found under `root`, with its path made relative.
    pub fn from_format(e: &FormatError, root: &Path) -> Self {
        Self::new(
            if e.is_usage() {
                ErrorKind::Usage
            } else {
                ErrorKind::Failure
            },
            e.to_diagnostic(|p| relative_label(root, p)),
        )
    }

    pub fn at(mut self, path: impl Into<String>, line: Option<usize>) -> Self {
        self.diagnostic.path = Some(path.into());
        self.diagnostic.line = line;
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.diagnostic.hint = Some(hint.into());
        self
    }

    pub fn code(&self) -> Code {
        self.diagnostic.code
    }

    pub fn exit_code(&self) -> u8 {
        self.kind.exit_code()
    }
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.diagnostic.fmt(f)
    }
}

impl std::error::Error for GraphError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_is_in_the_published_contract_once() {
        // Every kind, by an exhaustive match: a new one doesn't compile
        // until it's added to this list, which must then match ALL.
        let listed = |k: ErrorKind| match k {
            ErrorKind::Usage
            | ErrorKind::Validation
            | ErrorKind::NotFound
            | ErrorKind::Failure
            | ErrorKind::Conflict
            | ErrorKind::Timeout
            | ErrorKind::Ambiguous
            | ErrorKind::Unavailable => k,
        };
        let every = [
            ErrorKind::Usage,
            ErrorKind::Validation,
            ErrorKind::NotFound,
            ErrorKind::Failure,
            ErrorKind::Conflict,
            ErrorKind::Timeout,
            ErrorKind::Ambiguous,
            ErrorKind::Unavailable,
        ]
        .map(listed);
        assert_eq!(every, ErrorKind::ALL);
        // 1 to 7 in order, then sysexits' 69 for a store out of reach.
        let codes: Vec<u8> = ErrorKind::ALL.iter().map(|k| k.exit_code()).collect();
        assert_eq!(codes, [1, 2, 3, 4, 5, 6, 7, 69]);
        for (i, kind) in ErrorKind::ALL.iter().enumerate() {
            assert_eq!(kind.index(), i, "{kind:?}");
            assert_eq!(
                ErrorKind::from_exit_code(i32::from(kind.exit_code())),
                Some(*kind)
            );
        }
        assert_eq!(ErrorKind::from_exit_code(0), None);
        assert_eq!(ErrorKind::from_exit_code(8), None);
    }
}
