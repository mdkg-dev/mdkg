//! `agents use-key <agent>`: after an agent's subscription hit its usage
//! limit, bills its next turn, one, on the user's API key
//! ([`crate::auth::use_key`]'s mark), and sends the agent a note that
//! wakes its supervisor. Only a person may: it's refused for an agent's
//! actor and inside an agent turn, its MCP server's included
//! ([`not_in_a_turn`]).

use std::path::{Path, PathBuf};

use mdkg_api::agents::{configured, run_error, unknown_agent};
use mdkg_api::{Call, Caller, op};
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use mdkg_session::state;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::policy::Policy;

/// Whose next turn to bill: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UseKeyRequest {
    /// The agent's name (its actor id).
    pub agent: String,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UseKeyData {
    pub agent: String,
    pub harness: mdkg_session::Harness,
    /// The mark the agent's next turn consumes at admission, billing that
    /// one turn on the key.
    pub mark: PathBuf,
    /// Whether the note that wakes the agent's supervisor was sent. It
    /// wakes a supervisor that's running and triggered by mail; otherwise
    /// the key turn runs when the agent next runs. The turn knows it by the
    /// id recorded for it, and sets it aside unseen when it comes from the
    /// launcher's own actor.
    pub note_sent: bool,
    /// Why the note couldn't be sent: the mark stands, and the next mail
    /// wakes the turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note_problem: Option<String>,
}

/// `agents use-key` on the call's graph, as the call's actor: the agent's
/// harness as made, else as configured, and its policy from the config.
/// Its wake note is sent through the `mdkg` program the launcher names to
/// its agents ([`crate::program::this_binary`]). Its diagnostics are
/// redacted for every interface ([`mdkg_api::agents::redact_diagnostic`]):
/// a configured value it quotes may be a credential.
pub(crate) fn handle(call: &Call, req: &UseKeyRequest) -> Report<UseKeyData> {
    let mut report = use_key(call, &req.agent).map_or_else(op::failed, Report::ok);
    for diagnostic in &mut report.diagnostics {
        mdkg_api::agents::redact_diagnostic(diagnostic);
    }
    report
}

fn use_key(call: &Call, agent: &str) -> Result<UseKeyData, GraphError> {
    state::check_name(agent).map_err(run_error)?;
    // As the command always opened it: git's own message, with the hint
    // that coordination needs a repository.
    mdkg_api::leases::repo::Repo::open(call.top(), None, None)?;
    writable(call)?;
    let (root, top) = (call.root(), call.top());
    let dir = state::run_dir(top).map_err(run_error)?;
    let snapshot = super::config(root)?;
    let cfg = &snapshot.effective.values;
    // `Call::run` admits use-key only in a call that names its actor; a
    // direct call that names none is refused the same way.
    let caller = call
        .actor()
        .ok_or_else(|| GraphError::usage(Code::UsageInvalidArguments, "a call names no actor"))?;
    not_in_a_turn(call, top, &dir, cfg, caller)?;
    let policy = Policy::for_agent(cfg, agent).map_err(run_error)?;
    let harness = state::load::<crate::AgentState>(&dir, agent)
        .ok()
        .flatten()
        .map(|s| s.spec.harness)
        .or_else(|| {
            cfg.get("agents")
                .and_then(|a| a.get(agent))
                .and_then(|e| e.get("harness"))
                .and_then(Value::as_str)
                .and_then(mdkg_session::Harness::parse)
        })
        .ok_or_else(|| unknown_agent(agent))?;
    let mark = crate::auth::use_key(&dir, agent, harness, &policy.auth).map_err(run_error)?;
    // Wakes the agent's supervisor, which waits for mail newer than the
    // limited turn's: a note from you, so the next turn runs and takes up
    // the mail the limit left unread. The mark stands if it can't be sent.
    // Its id is minted and recorded here first, so the turn knows the note
    // by the id, never by its text (orchestrator, 2026-10-29, on #6209).
    let id = uuid::Uuid::now_v7().to_string();
    let sent = crate::auth::record_wake(&dir, agent, &id)
        .map_err(|e| e.message)
        .and_then(|()| send_wake_note(root, caller, agent, &id));
    Ok(UseKeyData {
        agent: agent.to_string(),
        harness,
        mark,
        note_sent: sent.is_ok(),
        note_problem: sent.err(),
    })
}

/// A read-only graph changes nothing, so it bills nothing: the key's mark
/// and the wake note are writes (the CLI refuses `--read-only` for it
/// before any call).
fn writable(call: &Call) -> Result<(), GraphError> {
    if !call.read_only() {
        return Ok(());
    }
    Err(GraphError::usage(
        Code::StoreReadOnly,
        "agents use-key writes the agent's key mark and sends it a note, and the graph is open \
         read-only; nothing was written",
    )
    .with_hint("run it on a graph opened for writes"))
}

/// The user's choice, never an agent's (review of 6b4ee963; orchestrator,
/// 2026-10-29, for person-class actions): refused for an agent's actor
/// (`caller`, one the config defines or with saved state in `dir`), under
/// a live turn of this repository anywhere in the call's caller's process
/// chain (its MCP server included), which `env -i` can't hide, as the git
/// hooks read it, and whenever that chain can't be read; and with the turn
/// mark in the caller's environment, as `abandon` is. A call that names no
/// caller is refused: nothing could rule a turn out. A non-agent actor the
/// caller names is accepted only when no turn is found.
fn not_in_a_turn(
    call: &Call,
    top: &Path,
    dir: &Path,
    cfg: &Value,
    caller: &str,
) -> Result<(), GraphError> {
    let refuse = |why: String| {
        Err(GraphError::usage(
            Code::RunUnsupported,
            format!("use-key is refused in an agent turn: {why}"),
        ))
    };
    let Some(Caller { pid, mark, .. }) = call.caller() else {
        return refuse("the call names no caller whose turn could be checked".into());
    };
    if mark.as_ref().is_some_and(|mark| !mark.is_empty()) {
        return refuse("the turn's mark is in the environment".into());
    }
    // The caller's own saved state, looked up exactly and never read or
    // followed (reviews of 807dde3a and 9989c849): anything at its path, a
    // dangling link or an unreadable file included, refuses, and only its
    // absence counts as no agent. A name no agent could have (`/`, `..`)
    // builds no path at all.
    // Agent names are lowercase, and a case-insensitive filesystem finds
    // `Lane`'s state as `lane`'s: the caller is compared lowercased in
    // both checks (review of ce3e9b4d).
    let probe = caller.to_ascii_lowercase();
    if configured(cfg)
        .iter()
        .any(|a| a.eq_ignore_ascii_case(caller))
    {
        return refuse(format!("{caller} is an agent"));
    }
    if state::check_name(&probe).is_ok() {
        match std::fs::symlink_metadata(state::state_path(dir, &probe)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return refuse(format!("{caller} is an agent")),
            Err(e) => {
                return refuse(format!("can't tell whether {caller} is an agent: {e}"));
            }
        }
    }
    let common = mdkg_git::common_dir(top)
        .map_err(|e| run_error(mdkg_session::RunError::io("can't find git common dir", e)))?;
    // Fails closed: a chain that can't be read counts as inside a turn.
    match mdkg_api::hook::ancestry::ancestor_turn_checked(&common, *pid) {
        Ok(None) => Ok(()),
        Ok(Some(turn)) => refuse(format!("this runs under {turn}'s turn")),
        Err(why) => refuse(format!(
            "it can't rule out running inside a turn ({why}); run it from your own terminal"
        )),
    }
}

/// Sends `agent` use-key's wake note as `caller`, with the id use-key
/// recorded for it.
fn send_wake_note(root: &Path, caller: &str, agent: &str, id: &str) -> Result<(), String> {
    let out = std::process::Command::new(crate::program::this_binary())
        .arg("--root")
        .arg(root)
        .args(["--as", caller, "msg", "send", "--kind=note", "--json"])
        .arg(format!("--to={agent}"))
        .arg(format!("--id={id}"))
        .arg(format!("--text={}", crate::auth::USE_KEY_NOTE))
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("can't run msg send: {e}"))?;
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    if envelope["ok"] == true {
        Ok(())
    } else {
        Err(envelope["diagnostics"][0]["message"].as_str().map_or_else(
            || "msg send failed".to_string(),
            mdkg_api::redact::display_text,
        ))
    }
}
