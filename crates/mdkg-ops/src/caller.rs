//! The process a turn check judges: its pid, and the turn mark, actor and
//! folder it runs with. The struct lives here so a [`crate::Ctx`] can
//! carry it; the checks that read it are `mdkg-session`'s: the
//! trusted-callers rule (`caller`), and a pid's turn and the outside-turn
//! checks (`approval`). The kernel's `caller::of_pid` builds one from a pid.

use std::ffi::OsString;
use std::path::PathBuf;

/// The variable marking every process a turn starts, with an id of the
/// turn's own: the launcher finds what the agent left running by it, in
/// whatever session it ended up (review of 7e6f4b7).
pub const TURN_MARK: &str = "MDKG_RUN_TURN";

/// The variable naming the actor a process acts as when no `--as` does
/// ([`Caller::actor`]).
pub const ACTOR_ENV: &str = "MDKG_ACTOR";

/// Who named an actor ([`named`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Named {
    /// `--as`.
    Flag,
    /// [`ACTOR_ENV`].
    Env,
}

/// The actor a caller names, and who named it: `flag` (`--as`), then
/// `env` ([`ACTOR_ENV`]'s value). A blank `--as` hides the variable, and a
/// blank name names nobody. Every command takes its named actor by this
/// one rule, `mdkg mcp` included.
pub fn named(flag: Option<&str>, env: Option<&str>) -> Option<(String, Named)> {
    flag.map(|a| (a, Named::Flag))
        .or_else(|| env.map(|a| (a, Named::Env)))
        .filter(|(a, _)| !a.trim().is_empty())
        .map(|(a, by)| (a.to_owned(), by))
}

/// The variable naming the session a caller acts in (LEASESESSION).
pub const SESSION_ENV: &str = "MDKG_SESSION";

/// What a turn check judges: the process whose ancestry it walks, and the
/// turn mark, actor and folder that caller runs with (under
/// `--as-caller-pid`, the ones of the turn its pid runs in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// The process the ancestry is walked from.
    pub pid: u32,
    /// The caller's turn mark ([`TURN_MARK`]), if any.
    pub mark: Option<OsString>,
    /// The caller's `$MDKG_ACTOR`: `None` when unset or not Unicode.
    pub actor: Option<String>,
    /// The caller's working folder: `None` when it can't be read.
    pub cwd: Option<PathBuf>,
}

impl Caller {
    /// This process: its pid, and the mark, actor and folder it runs with.
    pub fn this_process() -> Self {
        Self {
            pid: std::process::id(),
            mark: std::env::var_os(TURN_MARK),
            actor: std::env::var(ACTOR_ENV).ok(),
            cwd: std::env::current_dir().ok(),
        }
    }

    /// Whether the caller carries a turn mark.
    pub fn marked(&self) -> bool {
        self.mark.is_some()
    }

    /// The same caller with no turn mark: for a check that mustn't read it
    /// (relay-in, whose sender is another graph's turn).
    pub fn unmarked(&self) -> Self {
        Self {
            mark: None,
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_judged_by_its_own_pid_and_unmarked_drops_only_the_mark() {
        let me = Caller::this_process();
        assert_eq!(me.pid, std::process::id());
        let other = Caller {
            pid: 42,
            mark: Some("t1".into()),
            actor: Some("lane-a".into()),
            cwd: Some("/work/lane".into()),
        };
        assert!(other.marked());
        let plain = other.unmarked();
        assert!(!plain.marked());
        assert_eq!(
            (plain.pid, plain.actor, plain.cwd),
            (42, other.actor.clone(), other.cwd.clone())
        );
    }

    #[test]
    fn a_named_actor_is_the_flag_then_the_variable_and_never_blank() {
        let alice = |by| Some(("alice".to_owned(), by));
        assert_eq!(named(Some("alice"), Some("bob")), alice(Named::Flag));
        assert_eq!(named(None, Some("alice")), alice(Named::Env));
        // A blank --as hides the variable; a blank variable names nobody.
        assert_eq!(named(Some(" "), Some("alice")), None);
        assert_eq!(named(None, Some("")), None);
        assert_eq!(named(None, None), None);
    }
}
