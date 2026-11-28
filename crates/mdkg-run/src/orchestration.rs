//! The launcher's side of the orchestration settings: committed agent
//! definitions ([`agent`]) and the runtime snapshot ([`runtime`]). The
//! settings themselves and the graph authority readers are
//! [`mdkg_session::orchestration`]'s.

use std::path::Path;

use serde_json::Value;

// The authority readers this module's children read as `super::`. Private
// imports, not re-exports: every other caller names mdkg_session.
use mdkg_session::error::RunError;
use mdkg_session::orchestration::{CODE_CONFIG, authority};

pub mod agent;
pub mod runtime;

/// Agent configuration with committed definition files overlaid on the
/// legacy inline entries. Other config consumers do not read agent files.
pub fn load_agent_config(root: &Path) -> Result<Value, RunError> {
    AGENT_CONFIG_LOADS.with(|n| n.set(n.get() + 1));
    agent::authority_config(&authority(root)?)
}

thread_local! {
    static AGENT_CONFIG_LOADS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has called [`load_agent_config`]: each call
/// reads the graph's authority with git, so a caller that reports on many
/// agents loads it once and passes it down. Tests hold callers to that.
pub fn agent_config_loads() -> u64 {
    AGENT_CONFIG_LOADS.with(std::cell::Cell::get)
}
