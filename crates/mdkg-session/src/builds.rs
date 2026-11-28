//! A process's build: the identity a running launcher or MCP server
//! publishes in its build receipt, and that `agents status` compares with
//! the installed binary's.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub version: String,
    pub commit: String,
    pub dirty: Option<bool>,
    pub built: String,
}
