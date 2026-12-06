//! The native hook formats: a harness's hook payload in, its hook response
//! out, for Claude Code, Codex and OpenCode. One implementation, moved here
//! from mdkg-run so mdkg-run's harness table, the `mdkg hooks` router and
//! coordinating hosts all parse and render through it. Each caller applies
//! its own policy to the result.
//!
//! A payload is an untrusted external format, read once per call:
//! - [`parse`] refuses one over the caller's byte limit before decoding it;
//! - unknown fields are ignored, and a field the harness's parse requires is
//!   refused when missing;
//! - every diagnostic names fields, never their contents.
//!
//! Where this module's contract differs from what mdkg did before, the result
//! is typed, and the caller picks the outcome:
//! - an `edit` event naming a tool no parse here has a rule for sets
//!   [`Input::tool_unknown`] (its `paths` are empty because mdkg can't say
//!   what it writes, not because it writes nothing);
//! - an event and outcome pair a harness has no response for renders as
//!   [`Unsupported`], never an empty response.
//!
//! Designed against mistakes (a renamed or added field, a newer patch
//! grammar, a large Write), not a forged payload.

mod claude;
mod codex;
mod opencode;

pub mod apply_patch;

use std::path::{Path, PathBuf};

use mdkg_session::Harness;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The mdkg event that observed a thread. Waits and edits do not change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum HookEvent {
    Start,
    Stop,
}

/// Only harness events that mdkg uses to observe a thread. Never store a
/// caller's free text in an event field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum HarnessEvent {
    SessionStart,
    UserPromptSubmit,
    Stop,
    #[serde(rename = "context")]
    Context,
    #[serde(rename = "session.execution.succeeded")]
    SessionExecutionSucceeded,
}

impl HarnessEvent {
    /// The event `name` for `harness`.
    pub fn parse(harness: Harness, event: HookEvent, name: &str) -> Option<Self> {
        match (harness, event, name) {
            (Harness::Claude | Harness::Codex, HookEvent::Start, "SessionStart") => {
                Some(Self::SessionStart)
            }
            (Harness::Claude | Harness::Codex, HookEvent::Start, "UserPromptSubmit") => {
                Some(Self::UserPromptSubmit)
            }
            (Harness::Claude | Harness::Codex, HookEvent::Stop, "Stop") => Some(Self::Stop),
            (Harness::OpenCode, HookEvent::Start, "context") => Some(Self::Context),
            (Harness::OpenCode, HookEvent::Stop, "session.execution.succeeded") => {
                Some(Self::SessionExecutionSucceeded)
            }
            _ => None,
        }
    }

    /// Whether this event is one `harness` (by id) sends for `event`.
    pub fn matches(self, harness: &str, event: HookEvent) -> bool {
        let Some(harness) = Harness::parse(harness) else {
            return false;
        };
        matches!(
            (harness, event, self),
            (
                Harness::Claude | Harness::Codex,
                HookEvent::Start,
                Self::SessionStart | Self::UserPromptSubmit
            ) | (
                Harness::Claude | Harness::Codex,
                HookEvent::Stop,
                Self::Stop
            ) | (Harness::OpenCode, HookEvent::Start, Self::Context)
                | (
                    Harness::OpenCode,
                    HookEvent::Stop,
                    Self::SessionExecutionSucceeded
                )
        )
    }
}

/// The allowed reasons for a SessionStart, including Codex's `source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StartSource {
    Startup,
    Resume,
    Clear,
    Compact,
    Fork,
}

impl StartSource {
    pub fn parse(source: &str) -> Option<Self> {
        match source {
            "startup" => Some(Self::Startup),
            "resume" => Some(Self::Resume),
            "clear" => Some(Self::Clear),
            "compact" => Some(Self::Compact),
            "fork" => Some(Self::Fork),
            _ => None,
        }
    }
}

/// A subagent id, bounded and restricted to ASCII letters, digits, `_`
/// and `-`. The private field and validated deserializer enforce the same
/// grammar for hook input and stored records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct AgentId(String);

impl AgentId {
    pub fn parse(id: &str) -> Option<Self> {
        Self::try_from(id.to_string()).ok()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AgentId {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        if !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            Ok(Self(id))
        } else {
            Err("invalid subagent id")
        }
    }
}

impl From<AgentId> for String {
    fn from(id: AgentId) -> Self {
        id.0
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StartProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<StartSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentId>,
}

impl StartProvenance {
    pub fn parse(source: Option<&str>, agent_id: Option<&str>) -> Self {
        Self {
            source: source.and_then(StartSource::parse),
            agent_id: agent_id.and_then(AgentId::parse),
        }
    }
}

/// OpenCode tools that write the file their input names (`path` in 2.1's
/// `write`, `filePath` in older tools).
pub const OPENCODE_FILE_TOOLS: &[&str] = &["edit", "write", "multiedit"];

/// OpenCode tools that write the files a patch names.
pub const OPENCODE_PATCH_TOOLS: &[&str] = &["patch", "apply_patch"];

/// OpenCode's shell tool, whose git pushes `git.protect` reads: `bash` in
/// 2.1, `shell` in 2.2, whose built-in input repair also renames a model's
/// `bash` call to `shell` before any plugin sees it.
pub const OPENCODE_SHELL_TOOLS: &[&str] = &["bash", "shell"];

/// The events a hook entry names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Turn or session start, and each user prompt: the mail line.
    Start,
    /// Before the agent stops: block once on unread wake-worthy mail.
    Stop,
    /// An idle session's wait: wake it when wake-worthy mail arrives.
    Wait,
    /// Before a tool call: refuse an edit to a path the agent doesn't hold.
    Edit,
}

impl Event {
    pub fn observation(self) -> Option<HookEvent> {
        match self {
            Self::Start => Some(HookEvent::Start),
            Self::Stop => Some(HookEvent::Stop),
            Self::Wait | Self::Edit => None,
        }
    }
}

/// What a harness's hook input says, harness-neutrally.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Input {
    /// The folder the agent works in, when the harness says.
    pub cwd: Option<PathBuf>,
    /// The harness's session, for the stop guard's memory.
    pub session: Option<String>,
    /// The harness's turn, where it names one (Codex's `turn_id`).
    pub turn: Option<String>,
    /// The validated harness event, distinct from mdkg's start/stop event.
    pub harness_event: Option<HarnessEvent>,
    /// Only a SessionStart carries this whitelisted provenance.
    pub start_provenance: Option<StartProvenance>,
    /// The harness says this stop already follows a block (Claude's
    /// `stop_hook_active`).
    pub stop_active: bool,
    /// The tool about to run (`edit`).
    pub tool: Option<String>,
    /// An `edit` event's tool is one no parse here has a rule for, or it
    /// names none: `paths` is empty because mdkg can't say what the tool
    /// writes, not because it writes nothing. The caller decides.
    pub tool_unknown: bool,
    /// A shell tool's command text, when the tool runs one.
    pub command: Option<String>,
    /// The paths that tool would write: empty for a tool that writes none.
    pub paths: Vec<String>,
}

/// What a hook decides, harness-neutrally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to say: the harness goes on.
    Silent,
    /// Context for the agent's turn.
    Context(String),
    /// Keep the agent from stopping, with why.
    Block(String),
    /// Refuse the tool call, with why.
    Deny(String),
    /// Wake an idle session with this line.
    Wake(String),
}

/// A harness's output for an outcome.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub stdout: String,
    pub stderr: String,
    pub exit: u8,
}

/// The harness has no response for this event and outcome: the caller chooses
/// what to print, never an empty response by default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported {
    /// What mdkg printed for this pair before this module's contract: an
    /// empty response for Claude and Codex, the outcome's JSON line for
    /// OpenCode. `mdkg hooks` prints this response. A coordinating host can
    /// use the row's blocking form.
    pub legacy: Rendered,
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the harness has no response for this event and outcome")
    }
}

impl std::error::Error for Unsupported {}

/// A payload's bytes as JSON: refused when over `limit` bytes, before any
/// decoding, and when it isn't UTF-8 JSON. The diagnostic names where the
/// JSON breaks, never what it holds.
pub fn decode(payload: &[u8], limit: usize) -> Result<Value, String> {
    if payload.len() > limit {
        return Err(format!("the hook's payload is over {limit} bytes"));
    }
    let text = std::str::from_utf8(payload).map_err(|_| "the hook's payload isn't UTF-8")?;
    serde_json::from_str(text).map_err(|e| {
        format!(
            "the hook's payload isn't JSON (line {}, column {})",
            e.line(),
            e.column()
        )
    })
}

/// `harness`'s hook payload for `event`, from its bytes: [`decode`], then
/// [`parse_value`].
pub fn parse(
    harness: Harness,
    event: Event,
    payload: &[u8],
    limit: usize,
) -> Result<Input, String> {
    parse_value(harness, event, &decode(payload, limit)?)
}

/// `harness`'s decoded hook payload for `event`. An error for a payload the
/// harness's parse can't read (an `apply_patch` it can't parse): an edit
/// is then refused, never read as one that writes nothing.
pub fn parse_value(harness: Harness, event: Event, payload: &Value) -> Result<Input, String> {
    match harness {
        Harness::Claude => claude::parse(event, payload),
        Harness::Codex => codex::parse(event, payload),
        Harness::OpenCode => opencode::parse(event, payload),
    }
}

/// [`parse_value`] as mdkg-run's callers read a payload before the native
/// hook formats moved here, for a caller that keeps today's output (the
/// `mdkg hooks` router): a field only the contract requires (Claude's event
/// fields, Codex's `stop_hook_active`) may be missing, and a Stop missing one
/// reads as a first stop, not refused; an OpenCode patch's paths are its file
/// headers alone. A refused Stop there would print nothing, so the agent
/// would stop unchecked. A coordinating host can use [`parse`] to get the
/// row's blocking form on refusal.
pub fn parse_value_as_before(
    harness: Harness,
    event: Event,
    payload: &Value,
) -> Result<Input, String> {
    match harness {
        Harness::Claude => claude::parse_as_before(event, payload),
        Harness::Codex => codex::parse_as_before(event, payload),
        Harness::OpenCode => opencode::parse_as_before(event, payload),
    }
}

/// `harness`'s response to `outcome` on `event`.
pub fn render(harness: Harness, event: Event, outcome: &Outcome) -> Result<Rendered, Unsupported> {
    match harness {
        Harness::Claude => claude::render(event, outcome),
        Harness::Codex => codex::render(event, outcome),
        Harness::OpenCode => opencode::render(event, outcome),
    }
}

/// The actor `harness`'s own binding names for this input. Codex binds by
/// the worktree it runs in: the input must name its folder, which
/// `resolve` maps to an actor (the caller's identity read). Claude and
/// OpenCode have no binding of their own.
pub fn bound_actor<E: std::fmt::Display>(
    harness: Harness,
    input: &Input,
    resolve: impl FnOnce(&Path) -> Result<Option<String>, E>,
) -> Result<Option<String>, String> {
    match harness {
        Harness::Codex => codex::bound_actor(input, resolve),
        Harness::Claude | Harness::OpenCode => Ok(None),
    }
}

#[cfg(test)]
mod tests;
