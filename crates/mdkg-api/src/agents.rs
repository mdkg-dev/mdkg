//! The agents family's kernel side: agent definitions ([`definition`])
//! and the agents the settings define ([`list`]), and what the family's
//! operations share: the agents a graph knows, its id and the family's
//! errors. The launcher's agents operations (status, logs, turns, events,
//! stop) and what only they read are `mdkg_run::agents`'.

use std::path::Path;

use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;
use mdkg_graph::graphref::GraphRef;
use mdkg_session::state;
use serde_json::Value;

pub mod definition;
pub mod list;

/// The agents operations' first check: their supervisors' records live
/// in the repository's git folder, so a graph opened with no git checkout
/// (no store) is refused with the store's io.git_failed and its hint, as
/// on every other coordination operation.
pub fn in_git(call: &crate::Call) -> Result<(), GraphError> {
    call.graph()?.store().map(|_| ())
}

/// A run error as the operations report it.
pub fn run_error(e: mdkg_session::RunError) -> GraphError {
    e.into_graph_error()
}

/// The agents the config names, in its order.
pub fn configured(cfg: &Value) -> Vec<String> {
    cfg.get("agents")
        .and_then(Value::as_object)
        .map(|a| a.keys().filter(|k| *k != "defaults").cloned().collect())
        .unwrap_or_default()
}

/// The agents with saved runtime state in the local run folder.
pub fn known(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    let f = e.file_name().to_string_lossy().into_owned();
                    let stem = f.strip_suffix(".json")?.replace("%3A", ":");
                    state::check_name(&stem).is_ok().then_some(stem)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// A name no definition, saved agent or registration has: nothing to act
/// on, exit 3 (e2e B12).
pub fn unknown_agent(name: &str) -> GraphError {
    GraphError::not_found(Code::RunUnknownAgent, format!("no agent named {name}"))
        .with_hint(format!("`{BIN} agents status` lists the agents"))
}

pub fn bad_agent(name: &str, what: impl std::fmt::Display) -> GraphError {
    GraphError::usage(
        Code::UsageInvalidArguments,
        format!("agents.{name}: {what}"),
    )
    .with_hint(format!(
        "see `{BIN} agents --help`, and \"Waking agents\" in docs/agents.md"
    ))
}

/// A diagnostic as the agents family shows it: a message, path or hint
/// that may quote a setting is passed through the display redaction, and
/// a message it hid is replaced whole, with where to look instead. Kept at
/// the output boundary: runtime values and codes are unchanged.
pub fn redact_diagnostic(diagnostic: &mut mdkg_format::Diagnostic) {
    let message = crate::redact::display_text(&diagnostic.message);
    let hidden = message != diagnostic.message;
    diagnostic.message = if hidden {
        "agent configuration or execution failed; credential-like details [redacted]".into()
    } else {
        message
    };
    diagnostic.path = diagnostic
        .path
        .take()
        .map(|s| crate::redact::display_text(&s));
    diagnostic.hint = diagnostic
        .hint
        .take()
        .map(|s| crate::redact::display_text(&s));
    if hidden {
        let repair = format!(
            "inspect `{BIN} config show --effective` for settings and their origins; correct the source setting or command flag, then retry"
        );
        diagnostic.hint = Some(match diagnostic.hint.take() {
            Some(hint) => format!("{repair}; {hint}"),
            None => repair,
        });
    }
}

/// An error as the agents family shows it ([`redact_diagnostic`]).
pub fn display_error(mut error: GraphError) -> GraphError {
    redact_diagnostic(&mut error.diagnostic);
    error
}

/// The id of the graph at `root`, in the checkout whose top is `top`:
/// the graph ref's committed config's in ref mode, else the checkout's.
pub fn graph_id(root: &Path, top: &Path) -> Result<uuid::Uuid, GraphError> {
    // Ref mode: the graph ref's committed config; a checkout holds none.
    let id = if graph_ref(top)?.is_some() {
        mdkg_session::orchestration::authority(root)
            .map_err(run_error)?
            .graph_id
    } else {
        mdkg_graph::config::load(root)?
            .graph_id
            .ok_or_else(|| bad_agent("launcher", "graph_id is required for durable progress"))?
            .to_string()
    };
    uuid::Uuid::parse_str(&id).map_err(|e| bad_agent("launcher", e))
}

/// The graph-ref settings of the clone whose checkout's top is `top`:
/// `None` in checkout mode.
pub fn graph_ref(top: &Path) -> Result<Option<GraphRef>, GraphError> {
    mdkg_graph::graphref::resolve(top).map_err(|e| {
        GraphError::usage(
            Code::parse(e.code).unwrap_or(Code::RunCwdOutside),
            format!("can't read the graph-ref settings: {}", e.message),
        )
    })
}
