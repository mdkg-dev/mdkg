//! The launcher's agents operations: the supervisors' lifecycle and the
//! agents they run (`agents up`, `status`, `logs`, `turns`, `events`,
//! `stop`, `prepare`, `resume` and `use-key`), their rows in [`crate::ops::OPS`],
//! and what they share: the
//! runtime snapshot of the graph's agent config, an agent's effective
//! settings, a receipt's warning and the limit reading a host keeps.
//! What the kernel's agents family shares with them (the agents a graph
//! knows, its id, the family's errors) is `mdkg_api::agents`'.

use std::collections::BTreeMap;
use std::path::Path;

use mdkg_api::Graph;
use mdkg_api::agents::run_error;
use mdkg_api::config::{OriginData, at_or_below};
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_graph::graphref::Authority;
use mdkg_session::Harness;
use mdkg_session::state;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::orchestration::runtime::Snapshot;
use crate::turn::limit::Reading;

pub mod events;
pub mod logs;
pub mod prepare;
pub mod resume;
pub mod status;
pub mod stop;
pub mod turns;
pub mod up;
pub mod use_key;

/// Records the latest subscription limit reading for the harness's login
/// in the run folder read by `agents status`. The host supplies the agent
/// and its turn number. Each reading replaces the previous one for that login.
///
/// Library-only so agents cannot forge admission readings through MCP or serve.
pub fn limit_keep(
    graph: &Graph,
    harness: Harness,
    agent: &str,
    turn: u64,
    reached: bool,
    reading: Reading,
) -> Result<(), GraphError> {
    if graph.read_only() {
        return Err(GraphError::usage(
            Code::StoreReadOnly,
            "can't keep a limit reading on a graph open read-only",
        ));
    }
    let dir = state::run_dir(graph.top()).map_err(run_error)?;
    crate::turn::limit::keep_reading(&dir, harness, agent, turn, reached, reading).map_err(|e| {
        run_error(mdkg_session::RunError::io(
            "can't keep the limit reading",
            e,
        ))
    })
}

/// Capture runtime inputs once; management continues to load authored values.
pub fn config(root: &Path) -> Result<Snapshot, GraphError> {
    let authority = mdkg_session::orchestration::authority(root).map_err(run_error)?;
    config_with(root, authority)
}

/// The configuration of the graph at `root`, built from an authority the
/// operation already pinned (R1): committed objects only, never the
/// worktree's files.
pub fn config_with(root: &Path, authority: Authority) -> Result<Snapshot, GraphError> {
    let snapshot = crate::orchestration::runtime::load_with(root, authority).map_err(run_error)?;
    if !snapshot.authored_inline_agents.is_empty() {
        eprintln!(
            "warning: inline agents in .mdkg/config.json are deprecated; use .mdkg/agents/<name>.json (see docs/agent-definitions.md)"
        );
    }
    Ok(snapshot)
}

/// The warning a delivery receipt's error gives, with where its bytes are.
pub fn receipt_warning(
    agent: &str,
    receipt: &crate::turn::receipt::delivery::DeliveryStatus,
) -> Option<mdkg_format::Diagnostic> {
    receipt.error.as_ref().map(|error| {
        mdkg_format::Diagnostic::new(
            Code::RunMailFailed,
            mdkg_format::Severity::Warning,
            format!("{agent}: receipt: {error}"),
        )
        .with_hint(match &receipt.path {
            Some(path) => format!(
                "receipt bytes retained at {}; the agent will not be rerun",
                path.display()
            ),
            None => "no local receipt bytes were retained; the agent will not be rerun".into(),
        })
    })
}

/// Source-attributed settings used for a file-backed agent's next preparation.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct EffectiveAgentData {
    pub values: Value,
    /// Full config JSON pointers, matching `config show --effective`.
    pub origins: BTreeMap<String, OriginData>,
    pub redacted: Vec<String>,
}

/// The effective settings of the agent `name` defines in a file, with
/// where each came from, redacted for display; `None` for an agent no
/// definition file names.
pub fn effective_agent(snapshot: &Snapshot, name: &str) -> Option<EffectiveAgentData> {
    if !snapshot.definition_names.contains(name) {
        return None;
    }
    let root = format!("/agents/{}", name.replace('~', "~0").replace('/', "~1"));
    let mut values = snapshot.effective.values.get("agents")?.get(name)?.clone();
    let mut redacted = Vec::new();
    let renames = mdkg_api::redact::tree(&mut values, &root, &mut redacted);
    let origins = snapshot
        .effective
        .origins
        .iter()
        .filter(|(p, _)| at_or_below(p, &root))
        .map(|(p, o)| {
            (
                renames.pointer(p),
                OriginData {
                    layer: o.layer.into(),
                    path: o.path.clone(),
                },
            )
        })
        .collect();
    Some(EffectiveAgentData {
        values,
        origins,
        redacted,
    })
}
