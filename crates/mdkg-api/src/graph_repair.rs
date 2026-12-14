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

/// Whether the write gate can recover a journal or lock a shared checkout.
/// Checking registration alone leaves both the journal and lock untouched.
pub fn is_graph_checkout(
    root: &Path,
    config_files: Option<&[PathBuf]>,
) -> Result<bool, GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(false);
    };
    if ref_mode(&repo.top, config_files) {
        return Ok(false);
    }
    worktree::is_graph_checkout(&repo.top).map_err(RunError::into_graph_error)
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

/// Inspection-only counterpart to [`require_writable`] for previews and
/// dry-run commands: reports whether a registered graph checkout is frozen
/// without creating `graph-worktree.lock` or recovering a crashed writer's
/// journal. Returns `Ok(Some(warning))` when an interrupted writer journal is
/// recoverable and left intact for the next writing command.
pub fn inspect_writable(
    root: &Path,
    config_files: Option<&[PathBuf]>,
) -> Result<Option<String>, GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(None);
    };
    if ref_mode(&repo.top, config_files) {
        return Ok(None);
    }
    worktree::inspect_graph_writable(&repo.top).map_err(RunError::into_graph_error)
}

/// Write-gate mode selected by the CLI before parsing config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteGate {
    /// Standard freeze gate for graph-mutating commands.
    Standard,
    /// `agents up`: allows a writer mid-commit freeze to wait once config is read.
    MidCommit,
    /// `context render` (without `--check`): allows unstaged edits/deletions of
    /// tracked generated `.mdkg/context/*.md` files so render can repair them.
    ContextRender,
}

/// Run the selected graph checkout write gate.
pub fn require_writable_gate(
    root: &Path,
    config_files: Option<&[PathBuf]>,
    gate: WriteGate,
) -> Result<(), GraphError> {
    match gate {
        WriteGate::Standard => require_writable(root, config_files),
        WriteGate::MidCommit => require_writable_or_mid_commit(root, config_files),
        WriteGate::ContextRender => {
            let Some(repo) = checkout_topology(root, config_files)? else {
                return Ok(());
            };
            require_writable_for_context_render_top(&repo.top, ref_mode(&repo.top, config_files))
        }
    }
}

/// [`crate::leases::repo::require_writable`] for `context render`: permits ONLY
/// unstaged edits or deletions of tracked generated `.mdkg/context/*.md` files
/// (stamped with [`crate::context::GENERATED_MARKER`] at `HEAD`) so
/// `context render` can repair them in the registered graph checkout without
/// unfreezing any other tracked, staged, flagged, lock, or hand-written damage.
pub(crate) fn require_writable_for_context_render_top(
    top: &Path,
    ref_mode: bool,
) -> Result<(), GraphError> {
    if ref_mode {
        return Ok(());
    }
    match worktree::ensure_graph_writable(top) {
        Ok(()) => Ok(()),
        Err(err) => {
            if unstaged_generated_context_doc_paths(top).is_some() {
                Ok(())
            } else {
                Err(err.into_graph_error())
            }
        }
    }
}

/// [`lock_writer`] paired with [`WriteGate`]: for `WriteGate::ContextRender`,
/// allows acquiring the graph writer lock when the only freeze is unstaged
/// edits/deletions of tracked generated `.mdkg/context/*.md` files.
pub fn lock_writer_gate(
    root: &Path,
    config_files: Option<&[PathBuf]>,
    gate: WriteGate,
) -> Result<Option<worktree::GraphWriteGuard>, GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(None);
    };
    if ref_mode(&repo.top, config_files) {
        return Ok(None);
    }
    match gate {
        WriteGate::ContextRender => lock_writer_for_context_render_top(&repo.top),
        WriteGate::Standard | WriteGate::MidCommit => {
            worktree::lock_graph_writer(&repo.top).map_err(RunError::into_graph_error)
        }
    }
}

pub(crate) fn lock_writer_unless_held_for_context_render(
    top: &Path,
) -> Result<Option<worktree::GraphWriteGuard>, GraphError> {
    if !worktree::is_graph_checkout(top).map_err(RunError::into_graph_error)? {
        return Ok(None);
    }
    let common = mdkg_git::common_dir(top).map_err(git_error)?;
    let lock_path = common.join("mdkg/graph-worktree.lock");
    if let Ok(meta) = std::fs::symlink_metadata(&lock_path)
        && worktree::holds_graph_writer(&meta)
    {
        require_writable_for_context_render_top(top, false)?;
        return Ok(None);
    }
    lock_writer_for_context_render_top(top)
}

fn lock_writer_for_context_render_top(
    top: &Path,
) -> Result<Option<worktree::GraphWriteGuard>, GraphError> {
    match worktree::lock_graph_writer(top) {
        Ok(guard) => Ok(guard),
        Err(err) => match unstaged_generated_context_doc_paths(top) {
            Some(paths) => worktree::lock_graph_for_commit(top, &paths)
                .map(Some)
                .map_err(RunError::into_graph_error),
            None => Err(err.into_graph_error()),
        },
    }
}

fn is_context_doc_path(path: &Path) -> bool {
    let mut parts = Vec::new();
    for comp in path.components() {
        let std::path::Component::Normal(s) = comp else {
            return false;
        };
        let Some(s) = s.to_str() else {
            return false;
        };
        parts.push(s);
    }
    let len = parts.len();
    len >= 3
        && parts[len - 3] == ".mdkg"
        && parts[len - 2] == "context"
        && parts[len - 1].ends_with(".md")
        && !parts[..len - 3].contains(&".mdkg")
}

fn unstaged_generated_context_doc_paths(top: &Path) -> Option<Vec<PathBuf>> {
    let status = worktree::repair_status_with(top, false).ok()??;
    if status.states.len() != 1
        || status.states[0] != "tracked files or index do not match HEAD"
        || status.paths.is_empty()
        || !status.paths.iter().all(|p| is_context_doc_path(p))
    {
        return None;
    }
    let checkout = mdkg_git::checked_worktree(&status.checkout).ok()?;
    let tracked = mdkg_git::tracked(
        &checkout,
        mdkg_git::Conversion::Changed,
        &mdkg_git::Budget::DEFAULT,
    )
    .ok()?;
    if !tracked.staged.is_empty() || !tracked.flagged.is_empty() {
        return None;
    }
    let (head, _) = mdkg_git::head(&status.checkout).ok()?;
    let prefix_len = crate::context::GENERATED_MARKER.len() + 1;
    let mut dirs: std::collections::BTreeMap<&Path, Vec<&str>> = std::collections::BTreeMap::new();
    for p in &status.paths {
        let (parent, rel) = (p.parent()?, p.to_str()?);
        dirs.entry(parent).or_default().push(rel);
    }
    for (dir, rels) in dirs {
        let dir_str = dir.to_str()?;
        let blobs = mdkg_git::history::blobs_under(&status.checkout, &head, dir_str).ok()??;
        for rel in rels {
            let blob = blobs.iter().find(|b| b.path == rel.as_bytes())?;
            let prefix =
                mdkg_git::history::blob_prefix(&checkout.common, &blob.oid, prefix_len).ok()?;
            if !crate::context::is_generated_doc(&prefix) {
                return None;
            }
        }
    }
    Some(status.paths)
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

/// Inspection-only migration preflight for `--dry-run`, history-restore
/// preview, and `--status`: verifies checkout cleanliness and refuses graph
/// views without creating `graph-worktree.lock` or recovering writer journals.
pub(crate) fn inspect_for_migration(
    root: &Path,
    config_files: Option<&[PathBuf]>,
) -> Result<Option<String>, GraphError> {
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(None);
    };
    let mode = ref_mode_probe(&repo.top, config_files);
    let ref_mode = matches!(mode, RefProbe::Ref(_));
    let pending = if !ref_mode {
        worktree::inspect_graph_writable(&repo.top).map_err(RunError::into_graph_error)?
    } else {
        None
    };
    refuse_view(&repo.top, mode)?;
    Ok(pending)
}

/// Ref mode: `migrate` writes and commits the checkout it runs in, so it
/// refuses in a graph view: its commit would land on the view's detached
/// HEAD, never the graph ref, and be lost at the next refresh. A view is told
/// by git alone: a linked worktree whose HEAD is detached, wherever it lives
/// and whatever state its owner is in. A primary checkout always passes. A
/// view whose mode can't be read is refused too: ref mode may be configured
/// there.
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
    // The rule is git's: a detached linked worktree, which is what a graph
    // view is, though a code checkout can be one too.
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

/// The view gate's way out: never "attach a branch" for the graph view, whose
/// refresh needs it detached.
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
    /// The hint keeps the view detached and offers `git switch` only to a
    /// detached code worktree.
    #[test]
    fn the_view_hint_keeps_the_graph_view_detached() {
        let hint = super::VIEW_HINT;
        assert!(hint.contains("in the graph view (.worktrees/graph) leave it detached"));
        assert!(hint.contains("only a detached code worktree should `git switch <branch>`"));
        assert!(!hint.contains("--detach"), "{hint}");
        assert!(hint.contains("primary checkout"));
    }
}
