//! Agent session identities: which harness a session runs in and the role
//! it runs as.
//!
//! The ids, the launcher's error ([`RunError`], with its stable codes), a
//! failed turn's class ([`cause::Cause`]), the launcher's folder, the
//! plain records in it and the reader of an agent's saved state
//! ([`state`]), the supervisor's progress records and their reader
//! ([`progress`]), a process's build ([`builds::Build`]), the mail a turn
//! reads and sends with the slim [`mail::Mail`] trait, the prompt and
//! digest built from it ([`digest`], [`digest_view`]), this machine's host
//! and boot and a process's start time ([`host`]), a turn attempt's output
//! journal ([`journal`]), the seam's process table, live-turn records and
//! their classes ([`seam`]), the hooks' contract with the launcher
//! ([`hooks`]), the shape of a turn policy in config ([`policy_shape`]),
//! a decision's provenance, the operator's delegations and the
//! outside-turn checks ([`approval`]), who may be judged as another
//! process and that process's folder ([`caller`]), the orchestration
//! settings, the graph authority readers and the committed agent
//! definitions ([`orchestration`]), the projections a config enables
//! ([`projection`]) and its telemetry file ([`otlp`]), the launcher's
//! hardened git runner ([`launcher_git`]) and the bounded output it runs
//! through ([`bounded`]), the protected branches and a planned worker
//! branch's checks ([`branch`]), and what the installer shares with the
//! kernel: folders opened by handle, SKILL.md projection, the merge
//! driver, the graph checkout, a shell word, and the installer's plan,
//! apply, undo record and skill mirrors ([`install`]). Each
//! harness's behaviour (launch, parsing, projections) is its adapter's,
//! looked up from an id by `mdkg_run::harness::Adapted`.

pub mod approval;
pub mod bounded;
pub mod branch;
pub mod builds;
pub mod caller;
pub mod cause;
pub mod digest;
pub mod digest_view;
pub mod env;
pub mod error;
pub mod hooks;
pub mod host;
pub mod install;
pub mod journal;
pub mod launcher_git;
pub mod mail;
pub mod orchestration;
pub mod otlp;
pub mod policy_shape;
pub mod program;
pub mod progress;
pub mod projection;
pub mod seam;
pub mod state;

pub use error::{ErrorKind, RunError};

/// The single list of built-in agent harnesses: each entry is the enum
/// variant, its id (the serde and CLI spelling) and the name of its
/// adapter in mdkg-run. Every consumer that needs one item per harness
/// (an enum, a CLI flag, a projection) expands this list, so a fourth
/// entry cannot silently miss one.
#[macro_export]
macro_rules! harness_registry {
    ($with:ident) => {
        $with! {
            (Claude, "claude", Claude),
            (Codex, "codex", Codex),
            (OpenCode, "opencode", OpenCode),
        }
    };
}

macro_rules! harness_enum {
    ($(($variant:ident, $id:literal, $adapter:ident)),* $(,)?) => {
        // A built-in agent harness, serialized as its id. No doc comment:
        // schemars would add it to every schema that names the type.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
                 serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
        pub enum Harness {
            $(#[serde(rename = $id)] $variant),*
        }

        impl Harness {
            /// Every harness, in the registry's order.
            pub const ALL: [Self; [$(stringify!($variant)),*].len()] = [$(Self::$variant),*];

            /// The harness's id.
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $id),* }
            }
        }
    };
}
harness_registry!(harness_enum);

impl Harness {
    /// The harness with this id.
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.as_str() == id)
    }

    /// The harness's id; the same as [`Self::as_str`].
    pub fn name(self) -> &'static str {
        self.as_str()
    }
}

// What a session may do: a worker writes in its worktree, a reviewer only
// reads. No doc comment, for the same reason as `Harness`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Worker,
    Reviewer,
}

impl Role {
    /// Every role.
    pub const ALL: [Self; 2] = [Role::Worker, Role::Reviewer];

    /// The role named `s`.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }

    /// The role's name.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Worker => "worker",
            Role::Reviewer => "reviewer",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_ids_round_trip_through_parse_and_serde() {
        assert_eq!(
            Harness::ALL,
            [Harness::Claude, Harness::Codex, Harness::OpenCode]
        );
        for h in Harness::ALL {
            assert_eq!(Harness::parse(h.as_str()), Some(h));
            assert_eq!(h.name(), h.as_str());
            let json = serde_json::to_string(&h).expect("serialize");
            assert_eq!(json, format!("\"{}\"", h.as_str()));
            assert_eq!(
                serde_json::from_str::<Harness>(&json).expect("deserialize"),
                h
            );
        }
        assert_eq!(Harness::parse("OpenCode"), None);
    }

    #[test]
    fn roles_round_trip_through_parse_and_serde() {
        for (r, id) in [(Role::Worker, "worker"), (Role::Reviewer, "reviewer")] {
            assert_eq!(r.as_str(), id);
            assert_eq!(Role::parse(id), Some(r));
            assert_eq!(
                serde_json::to_string(&r).expect("serialize"),
                format!("\"{id}\"")
            );
        }
        assert_eq!(Role::parse("Worker"), None);
    }
}

#[cfg(test)]
#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
