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

/// A harness an agent definition may name that this launcher never runs:
/// its host launches it (as a host runs `agy` lanes), so it has no adapter and
/// no place in [`harness_registry`]. Its id is the serde spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostedHarness {
    Agy,
}

impl HostedHarness {
    /// Every hosted harness.
    pub const ALL: [Self; 1] = [Self::Agy];

    /// The harness's id.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
        }
    }
}

/// The harness an agent definition names (`mdkg.agent.v1`'s `harness`),
/// serialized as its id: one this launcher runs, or a hosted one only its
/// host launches. Any other id is refused when read, by a deserialize
/// error naming it, never a panic; that is how a build that predates a
/// harness refuses a definition naming it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentHarness {
    Launched(Harness),
    Hosted(HostedHarness),
}

impl AgentHarness {
    /// Every harness a definition may name: the launcher's, in the
    /// registry's order, then the hosted ones.
    pub fn all() -> impl Iterator<Item = Self> {
        Harness::ALL
            .into_iter()
            .map(Self::Launched)
            .chain(HostedHarness::ALL.into_iter().map(Self::Hosted))
    }

    /// The harness with this id.
    pub fn parse(id: &str) -> Option<Self> {
        Self::all().find(|h| h.as_str() == id)
    }

    /// The harness's id.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Launched(h) => h.as_str(),
            Self::Hosted(h) => h.as_str(),
        }
    }

    /// The harness, when this launcher runs it.
    pub fn launched(self) -> Option<Harness> {
        match self {
            Self::Launched(h) => Some(h),
            Self::Hosted(_) => None,
        }
    }
}

impl From<Harness> for AgentHarness {
    fn from(h: Harness) -> Self {
        Self::Launched(h)
    }
}

impl serde::Serialize for AgentHarness {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for AgentHarness {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let id = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        Self::parse(&id).ok_or_else(|| {
            let known: Vec<_> = Self::all().map(|h| format!("`{}`", h.as_str())).collect();
            serde::de::Error::custom(format!(
                "unknown variant `{id}`, expected one of {}",
                known.join(", ")
            ))
        })
    }
}

impl schemars::JsonSchema for AgentHarness {
    // Published as `Harness`, the name the definition schemas have always
    // given it, so adding a hosted id only extends the enum.
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Harness".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let ids: Vec<_> = Self::all().map(Self::as_str).collect();
        schemars::json_schema!({ "type": "string", "enum": ids })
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
        assert_eq!(Harness::parse("agy"), None);
    }

    #[test]
    fn agent_harnesses_add_the_hosted_ids_and_round_trip() {
        let ids: Vec<_> = AgentHarness::all().map(AgentHarness::as_str).collect();
        assert_eq!(ids, ["claude", "codex", "opencode", "agy"]);
        for h in AgentHarness::all() {
            assert_eq!(AgentHarness::parse(h.as_str()), Some(h));
            let json = serde_json::to_string(&h).expect("serialize");
            assert_eq!(json, format!("\"{}\"", h.as_str()));
            assert_eq!(
                serde_json::from_str::<AgentHarness>(&json).expect("deserialize"),
                h
            );
        }
        for h in Harness::ALL {
            assert_eq!(AgentHarness::from(h).launched(), Some(h));
        }
        let agy = AgentHarness::parse("agy").expect("agy");
        assert_eq!(agy, AgentHarness::Hosted(HostedHarness::Agy));
        assert_eq!(agy.launched(), None);
        let schema = serde_json::to_value(schemars::schema_for!(AgentHarness)).expect("schema");
        assert_eq!(
            schema["enum"],
            serde_json::json!(["claude", "codex", "opencode", "agy"])
        );
    }

    #[test]
    fn an_unknown_agent_harness_is_a_deserialize_error_naming_it() {
        for id in ["neon", "Agy", ""] {
            let e = serde_json::from_value::<AgentHarness>(serde_json::json!(id))
                .expect_err("unknown harness");
            assert!(e.to_string().contains(&format!("`{id}`")), "{e}");
        }
        assert!(serde_json::from_value::<AgentHarness>(serde_json::json!(7)).is_err());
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
