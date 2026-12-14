//! Ledger operation inputs.
use super::*;

/// `entry list`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// The nodes: ids, qids or unique prefixes. One lists that node; none,
    /// several or `all`, a list per node.
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub node: Vec<String>,
    /// Every node's entries (the same as naming none).
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub all: bool,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub asked_of: Option<String>,
    /// `true` or `false`; absent, either.
    #[serde(default, deserialize_with = "maybe_switch")]
    pub blocking: Option<bool>,
}

/// `entry show`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {
    pub node: String,
    /// The entry: `F3`.
    pub entry: String,
}

/// `entry gate`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateRequest {
    pub node: String,
    /// The head to check at (default: the checkout's HEAD).
    #[serde(default)]
    pub at: Option<String>,
    /// Request proof at an explicit candidate, without changing the verdict.
    #[serde(default)]
    pub pending_wave: Option<PendingWaveRequest>,
}

/// Optional preflight evidence for the scalar gate.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PendingWaveRequest {
    pub lane: String,
    pub base: String,
}

/// `entry landing`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LandingRequest {
    pub node: String,
    /// The head to check at (default: the checkout's HEAD).
    #[serde(default)]
    pub at: Option<String>,
}

/// `review rounds`' request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoundsRequest {
    /// The node: an id, a qid or a unique prefix.
    pub node: String,
}

/// `entry update`'s request: the node ops act on when they name none,
/// and the ops, one op object or a list of op lines. A list item that
/// isn't an object is its line's `entry.bad_op`, as an op file's line
/// that isn't one is.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRequest {
    pub node: String,
    pub op: Value,
}

/// An op command's request (`entry add`, `entry fix`, ...): the fields
/// given, by the CLI's long names. Each op refuses a field it doesn't
/// take, naming it.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpRequest {
    /// The node: an id, a qid or a unique prefix. The head-checked ops
    /// (`verify`, `review.verdict`, `review.complete`) take only its full
    /// id (`<type>-<uuid>`), as the review request gave it.
    pub node: String,
    /// The entry the op acts on (`F3`; `R2` for `req`; `V1` for
    /// `complete`).
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// The text: a reason, an answer, a note.
    #[serde(default, alias = "reason")]
    pub text: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub anchor: Option<String>,
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub requirement: Vec<String>,
    #[serde(default)]
    pub asked_of: Option<String>,
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub blocking: bool,
    #[serde(default)]
    pub slot: Option<String>,
    #[serde(default, rename = "ref", deserialize_with = "crate::op::one_or_many")]
    pub refs: Vec<String>,
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub supersedes: Vec<String>,
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub sha: Option<String>,
    #[serde(
        default,
        rename = "commit",
        deserialize_with = "crate::op::one_or_many"
    )]
    pub commits: Vec<String>,
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub supersede: bool,
    #[serde(default)]
    pub repoint: Option<String>,
    /// For `fix`: a path `sha` changed that fixes the finding, its
    /// narrowed scope once a reviewer confirms it. For `residual` with
    /// `range`: a path whose content failure the walk didn't cause.
    #[serde(default, rename = "path", deserialize_with = "crate::op::one_or_many")]
    pub paths: Vec<String>,
    /// For `verify`: the paths whose later edit re-flags the finding,
    /// every one its fix declared and any more; for `complete` with a
    /// clean verdict, `F<n>:<path>` each, for the findings it verifies.
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub confirm_fix_paths: Vec<String>,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub of: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub range: Option<String>,
    #[serde(default)]
    pub verdict: Option<String>,
    /// For `decide`, `req` and `residual`, by the node's coordinator
    /// outside any turn: the person (`human:<name>`) whose ruling, given
    /// in chat, this records as theirs, with `ruling`.
    #[serde(default, rename = "for")]
    pub for_person: Option<String>,
    /// With `for`: the person's words, as they gave them.
    #[serde(default)]
    pub ruling: Option<String>,
    /// For `decide`: the policy the decision overrides once, typed:
    /// `round_cap`, one more code review round on the node, when a person
    /// decides it (their own, or their ruling recorded with `for`).
    #[serde(default, rename = "override")]
    pub override_of: Option<String>,
}

/// [`crate::op::switch`] where absent means neither.
pub(super) fn maybe_switch<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    use serde::de::Error as _;
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(b)),
        Some(Value::String(s)) => match s.trim() {
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            _ => Err(D::Error::custom("the text given isn't true or false")),
        },
        Some(other) => Err(D::Error::custom(format!(
            "{} isn't true or false",
            crate::op::kind_of(&other)
        ))),
    }
}
