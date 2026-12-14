//! Checkout safety checks for migration, before reading the legacy config.

use mdkg_graph::config;
use mdkg_session::install::worktree::GraphWriteGuard;

use crate::leases::repo::Repo;
use crate::{Call, Code, GraphError, GraphRef};

pub(super) fn prepare(call: &Call) -> Result<Option<GraphWriteGuard>, GraphError> {
    if call.read_only() {
        return Err(GraphError::failure(
            Code::StoreReadOnly,
            "migrate requires a call opened for writes",
        ));
    }
    let root = call.folder();
    let writer =
        crate::graph_repair::lock_for_migration(root, call.inputs.git_config_files.as_deref())?;
    check_config(call, root)?;
    Ok(writer)
}

/// `check` (a roots preflight) on the checkout, before [`prepare`] takes
/// the graph writers' lock (creating its file if it's missing) or recovers
/// a crashed writer's journal, so a graph root this user can't write is
/// refused having made and changed nothing. Read only. Whatever else it can't
/// settle (no config, a call
/// opened read only, a worktree or migration folder that doesn't check
/// out) passes, for the checks under the locks to report; those check the
/// roots again.
pub(super) fn roots_preflight(
    call: &Call,
    check: impl FnOnce(&Repo, &std::path::Path) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    let root = call.folder();
    if call.read_only() || check_config(call, root).is_err() {
        return Ok(());
    }
    let Ok(repo) = super::open_repo(call, root) else {
        return Ok(());
    };
    let Ok(root_dir) = super::apply::folder_root(&repo) else {
        return Ok(());
    };
    if super::verify::verify_migration_root(&repo.top, &root_dir).is_err() {
        return Ok(());
    }
    check(&repo, &root_dir)
}

/// Non-writing preflight for `migrate --dry-run`, history-restore preview, and
/// `migrate --status`: checks checkout status and legacy config without
/// creating `graph-worktree.lock` or recovering interrupted writer journals.
pub(super) fn prepare_read_only(call: &Call) -> Result<Option<String>, GraphError> {
    let root = call.folder();
    let pending =
        crate::graph_repair::inspect_for_migration(root, call.inputs.git_config_files.as_deref())?;
    check_config(call, root)?;
    Ok(pending)
}

fn check_config(call: &Call, root: &std::path::Path) -> Result<(), GraphError> {
    if !config::has_config(root) {
        return Err(GraphError::usage(
            Code::ConfigMissing,
            format!("no .mdkg/config.json at {}", root.display()),
        )
        .with_hint(crate::init::missing_config_hint(
            root,
            crate::setup::entry_limit(call.env()),
        )));
    }
    config::check_version_for_migrate(root)?;
    Ok(())
}
