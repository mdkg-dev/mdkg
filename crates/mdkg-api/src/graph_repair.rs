//! Observe graph checkout damage before config parsing or graph mutation:
//! the freeze and view gates an interface runs before a command that
//! writes the graph. The repository they open and the repair state a
//! status read reports are doctor's ([`crate::doctor::checkout_topology`],
//! [`crate::doctor::inspect_graph_checkout`]).

use std::path::{Path, PathBuf};

use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_session::RunError;
use mdkg_session::install::worktree;

use crate::config::{RefProbe, ref_mode_probe};
use crate::doctor::checkout_topology;
use crate::store::git_error;

/// Whether the repository is in ref mode. A repository whose mode can't be
/// read keeps the checkout-mode gates; the command's own probe reports why.
fn ref_mode(root: &Path, config_files: Option<&[PathBuf]>) -> bool {
    matches!(ref_mode_probe(root, config_files), RefProbe::Ref(_))
}

/// Gate the physical shared graph checkout, including a nested graph root.
/// Other checkouts remain writable even when repository diagnostics warn.
/// Ref mode has no graph checkout: its writes bind the graph ref, from a
/// `.worktrees/graph` view too (which setup leaves unregistered), and the
/// one command that writes its own checkout is held by `refuse_view`.
pub fn require_writable(root: &Path, config_files: Option<&[PathBuf]>) -> Result<(), GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(());
    };
    crate::leases::repo::require_writable(&repo.top, ref_mode(&repo.top, config_files))
}

/// [`require_writable`] for a command that waits for a graph writer
/// mid-commit once its config gives the bound (`agents up`): a freeze such
/// a writer leaves passes here ([`worktree::ensure_graph_writable_or_mid_commit`]),
/// and every other freeze or identity refusal fails at once, before the
/// command parses any config.
pub fn require_writable_or_mid_commit(
    root: &Path,
    config_files: Option<&[PathBuf]>,
) -> Result<(), GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(());
    };
    if ref_mode(&repo.top, config_files) {
        return Ok(());
    }
    worktree::ensure_graph_writable_or_mid_commit(&repo.top).map_err(RunError::into_graph_error)
}

/// [`require_writable`], waiting up to `bound` for a graph writer that's
/// mid-commit ([`worktree::wait_graph_writable`]); how long it waited.
pub fn wait_writable(
    root: &Path,
    config_files: Option<&[PathBuf]>,
    bound: std::time::Duration,
) -> Result<Option<std::time::Duration>, GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(None);
    };
    if ref_mode(&repo.top, config_files) {
        return Ok(None);
    }
    worktree::wait_graph_writable(&repo.top, bound).map_err(RunError::into_graph_error)
}

/// Keep the graph stable from the command's first read until its last write.
/// Ordinary checkouts and non-repositories do not acquire a graph lock;
/// ref mode's writes take the graph ref's own lock.
pub fn lock_writer(
    root: &Path,
    config_files: Option<&[PathBuf]>,
) -> Result<Option<worktree::GraphWriteGuard>, GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(None);
    };
    if ref_mode(&repo.top, config_files) {
        return Ok(None);
    }
    worktree::lock_graph_writer(&repo.top).map_err(RunError::into_graph_error)
}

/// Hold a writable checkout for migration. An in-process caller may
/// already hold the checkout's writer guard on this thread.
pub(crate) fn lock_for_migration(
    root: &Path,
    config_files: Option<&[PathBuf]>,
) -> Result<Option<worktree::GraphWriteGuard>, GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(None);
    };
    let mode = ref_mode_probe(&repo.top, config_files);
    let ref_mode = matches!(mode, RefProbe::Ref(_));
    crate::leases::repo::require_writable(&repo.top, ref_mode)?;
    refuse_view(&repo.top, mode)?;
    if ref_mode {
        return Ok(None);
    }
    worktree::lock_graph_writer_unless_held(&repo.top).map_err(RunError::into_graph_error)
}

/// Ref mode: `migrate` writes and commits the checkout it runs in, so it
/// refuses in a graph view: its commit would land on the view's detached
/// HEAD, never the graph ref, and be lost at the next refresh. A view is
/// told by git alone (orchestrator #15983): a linked worktree whose HEAD
/// is detached, wherever it lives and whatever state its owner is in. A
/// primary checkout always passes. A view whose mode can't be read is
/// refused too: ref mode may be configured there.
fn refuse_view(top: &Path, mode: RefProbe) -> Result<(), GraphError> {
    if !is_view(top)? {
        return Ok(());
    }
    let why = match mode {
        RefProbe::Checkout => return Ok(()),
        RefProbe::Ref(_) => "in ref mode".to_owned(),
        RefProbe::Unreadable(e) | RefProbe::Broken(e) => {
            format!("and the mode can't be read: {}", e.diagnostic.message)
        }
    };
    // The rule is git's (#15977): a detached linked worktree, which is
    // what a graph view is, though a code checkout can be one too.
    Err(GraphError::failure(
        Code::GraphView,
        format!(
            "migrate writes the checkout it runs in, and {} is a linked worktree with a \
             detached HEAD {why}, as a view of the graph ref is",
            top.display()
        ),
    )
    .with_hint(VIEW_HINT))
}

/// The view gate's way out: never "attach a branch" for the graph view,
/// whose refresh needs it detached (Terra #16191, #16437).
const VIEW_HINT: &str = "run migrate from the primary checkout or another code checkout on a \
     branch; in the graph view (.worktrees/graph) leave it detached, since `install --view` \
     refreshes only a detached view, and only a detached code worktree should `git switch \
     <branch>`";

/// `top` is a linked worktree (its own git folder sits under the clone's
/// `<common>/worktrees/`) with a detached HEAD. Anything git can't answer
/// is an error, never "not a view".
fn is_view(top: &Path) -> Result<bool, GraphError> {
    // The checked worktree's folders and HEAD, read in-process.
    let checkout = mdkg_git::checked_worktree(top).map_err(|_| {
        GraphError::failure(
            Code::IoGitFailed,
            format!("can't find the git folder of {}", top.display()),
        )
    })?;
    let common = std::fs::canonicalize(&checkout.common).map_err(git_error)?;
    let dir = std::fs::canonicalize(&checkout.git_dir).map_err(git_error)?;
    if dir.parent() != Some(common.join("worktrees").as_path()) {
        return Ok(false);
    }
    // A detached HEAD names no ref.
    match mdkg_git::symbolic_ref(top, "HEAD") {
        Ok(Some(_)) => Ok(false),
        Ok(None) => Ok(true),
        Err(_) => Err(GraphError::failure(
            Code::IoGitFailed,
            format!("can't read the HEAD of {}", top.display()),
        )),
    }
}

#[cfg(test)]
mod view_hint_tests {
    /// Review #16437: the hint keeps the view detached and offers `git
    /// switch` only to a detached code worktree.
    #[test]
    fn the_view_hint_keeps_the_graph_view_detached() {
        let hint = super::VIEW_HINT;
        assert!(hint.contains("in the graph view (.worktrees/graph) leave it detached"));
        assert!(hint.contains("only a detached code worktree should `git switch <branch>`"));
        assert!(!hint.contains("--detach"), "{hint}");
        assert!(hint.contains("primary checkout"));
    }
}
