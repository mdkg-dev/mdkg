//! Explicit values used by the shared lease commands and their internal
//! callers. The enclosing Call supplies trust and main-ref scope.

use std::path::{Path, PathBuf};

use mdkg_coord_sqlite::Store;
use mdkg_ops::Clock;

use super::repo::Repo;
use crate::config::CallerEnv;
use crate::{Call, Diagnostic, GraphError};

/// The lease targets an interface admits, independent of its transport label.
/// Native callers keep named scopes and lease ids; constrained callers
/// can name only nodes and paths, as their existing public surfaces do.
#[derive(Debug, Clone, Copy)]
pub struct Admission {
    named_scopes: bool,
    lease_ids: bool,
    release_prefix_is_path: bool,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            named_scopes: true,
            lease_ids: true,
            release_prefix_is_path: false,
        }
    }
}

impl Admission {
    pub const fn paths_and_nodes() -> Self {
        Self {
            named_scopes: false,
            lease_ids: false,
            release_prefix_is_path: false,
        }
    }

    /// A release whose target starts with `lease-` names a path, after
    /// numeric lease ids have been refused.
    pub const fn with_release_paths(mut self) -> Self {
        self.release_prefix_is_path = true;
        self
    }

    pub fn target<'a>(
        &self,
        operation: &str,
        target: &'a str,
    ) -> Result<std::borrow::Cow<'a, str>, GraphError> {
        let named = target.trim().to_ascii_lowercase();
        if !self.named_scopes && (named.starts_with("run:") || named.starts_with("role:")) {
            return Err(GraphError::usage(
                crate::Code::UsageInvalidArguments,
                "this call doesn't take `run:` or `role:` scopes: turns belong to the launcher, and roles are for interactive sessions",
            ));
        }
        if operation == "release" {
            if !self.lease_ids
                && named
                    .strip_prefix("lease-")
                    .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(GraphError::usage(
                    crate::Code::UsageInvalidArguments,
                    "release takes the node id or path you claimed, not a lease id; release a node spelled like a lease id by its qid, a path as `./<path>`",
                ));
            }
            if self.release_prefix_is_path && target.starts_with("lease-") {
                return Ok(std::borrow::Cow::Owned(format!("./{target}")));
            }
        }
        Ok(std::borrow::Cow::Borrowed(target))
    }
}

#[derive(Debug, Clone)]
pub struct Inputs {
    pub actor: Option<String>,
    pub actor_named: bool,
    pub clock: Clock,
    pub env: CallerEnv,
    pub git_config_files: Option<Vec<PathBuf>>,
    pub own_merge_driver: Option<String>,
    pub ref_context: Option<std::sync::Arc<super::graph::RefMode>>,
    pub admission: Admission,
    pub local_store_failure: Option<GraphError>,
    /// The trust pins the interface captured: what the checkout audit
    /// places its checkout with ([`super::audit`]), never the process's.
    pub trust: mdkg_git::WorktreeTrust,
    /// Whether the caller's environment leaves repository discovery to git
    /// (`GIT_CEILING_DIRECTORIES` and the like): the audit then refuses.
    pub git_discovery_overridden: bool,
}

impl Inputs {
    pub(crate) fn of(call: &Call) -> Result<Self, GraphError> {
        let graph = call.graph()?;
        let ref_context = match graph.mode {
            crate::Mode::Checkout => None,
            crate::Mode::Ref => {
                let context = graph
                    .ref_context
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                Some(context.ok_or_else(|| {
                    GraphError::usage(crate::Code::ConfigMissing,
                        "the graph ref's lease context isn't bound for this call")
                        .with_hint("bind the graph ref through the common graph opening before a lease operation")
                })?)
            }
        };
        Ok(Self {
            actor: call.actor().map(str::to_string),
            actor_named: call.actor_named(),
            clock: call.clock(),
            env: call.env().clone(),
            git_config_files: call.inputs.git_config_files.clone(),
            ref_context,
            admission: call.inputs.leases,
            local_store_failure: call.local_store_failure().cloned(),
            trust: call.inputs.trust.clone(),
            git_discovery_overridden: call.inputs.git_discovery_overridden,
            own_merge_driver: call
                .host()
                .merge_driver
                .as_deref()
                .and_then(Path::to_str)
                .map(mdkg_git::merge::driver_command),
        })
    }

    pub fn repo(&self, root: &Path) -> Result<Repo, GraphError> {
        if let Some(mode) = &self.ref_context {
            return Ok(Repo::from_ref_mode(
                std::sync::Arc::clone(mode),
                self.own_merge_driver.clone(),
            ));
        }
        Repo::open(
            root,
            self.git_config_files.as_deref(),
            self.own_merge_driver.clone(),
        )
    }

    pub fn files<'a>(&'a self, root: &'a Path) -> &'a Path {
        self.ref_context.as_ref().map_or(root, |mode| mode.root())
    }

    pub fn store(&self, repo: &Repo, notices: &mut Vec<Diagnostic>) -> Result<Store, GraphError> {
        if let Some(error) = &self.local_store_failure {
            return Err(error.clone());
        }
        let store = repo.store_with_ttl(self.clock.lease_ttl_ms)?;
        notices.extend(crate::store::upgrade_notices(&store));
        Ok(store)
    }
}
