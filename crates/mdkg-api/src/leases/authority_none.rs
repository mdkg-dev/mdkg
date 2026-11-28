//! No lease authority off Unix: its trust checks (ownership, modes,
//! process groups) are Unix's, so elsewhere none is ever configured.

use std::path::Path;

use mdkg_format::Diagnostic;
use mdkg_graph::GraphError;
use serde::de::DeserializeOwned;

use super::repo::Repo;
use crate::Report;
use crate::config::CallerEnv;

#[derive(Debug)]
pub enum Authority {}

pub fn find(_repo: &Repo, _env: &CallerEnv) -> Result<Option<Authority>, GraphError> {
    Ok(None)
}

impl Authority {
    pub fn name(&self) -> &str {
        match *self {}
    }

    pub fn delegate<T: DeserializeOwned>(
        &self,
        _root: &Path,
        _command: &str,
        _args: &[String],
        _options: &[(&str, Option<String>)],
    ) -> Result<Report<T>, GraphError> {
        match *self {}
    }
}

pub fn committed_key_warning(_root: &Path, _env: &CallerEnv) -> Option<Diagnostic> {
    None
}
