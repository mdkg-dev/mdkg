//! Commit a computed setting and its generated documents at one expected
//! HEAD. Keep the graph writer journal and the coordinator's changesets
//! aligned with exactly those paths.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use mdkg_coord::{Changes, Command, LeaseId, Scope, Source};
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_session::install::worktree::{JournalChange, WriteJournal, journal_graph_write};

use super::{CONFIG, Call, Repo, git_error, store_error};

/// Refuse when any target path is staged or flagged in the checkout index.
pub(super) fn require_clean_index(top: &Path, paths: &[&str]) -> Result<(), GraphError> {
    if paths.is_empty() {
        return Ok(());
    }
    let checkout = mdkg_git::checked_worktree(top).map_err(git_error)?;
    let changes = mdkg_git::tracked(
        &checkout,
        mdkg_git::Conversion::Changed,
        &mdkg_git::Budget::DEFAULT,
    )
    .map_err(|e| GraphError::failure(Code::ConfigUnreadable, e.to_string()))?;
    for path in paths {
        let file = Path::new(path);
        if changes
            .staged
            .iter()
            .chain(&changes.flagged)
            .any(|p| p == file)
        {
            return Err(GraphError::conflict(
                Code::ConfigInvalid,
                format!("{path} is staged or flagged in the index"),
            ));
        }
    }
    Ok(())
}

/// Journal the graph checkout's config change (if any) and every committed edit.
pub(super) fn journal(
    repo: &Repo,
    config: Option<(&Path, &[u8], &[u8])>,
    edits: &[Edit],
) -> Result<Option<WriteJournal>, GraphError> {
    let paths: Vec<_> = edits
        .iter()
        .filter(|e| e.commit)
        .map(|e| (e.absolute(&repo.root), e))
        .collect();
    let mut changes = Vec::new();
    if let Some((path, before, after)) = config {
        changes.push(JournalChange {
            path,
            old: Some(before),
            new: Some(after),
        });
    }
    changes.extend(paths.iter().map(|(path, e)| JournalChange {
        path,
        old: e.old.as_deref(),
        new: e.new.as_deref(),
    }));
    if changes.is_empty() {
        return Ok(None);
    }
    journal_graph_write(&repo.top, &changes).map_err(mdkg_session::RunError::into_graph_error)
}

/// Inputs for a single atomic expected-base checkout commit.
pub(super) struct CommitSpec<'a> {
    pub call: &'a Call,
    pub repo: &'a Repo,
    pub actor: &'a str,
    pub base: &'a str,
    pub message: &'a str,
    pub leases: &'a [(String, Scope)],
    pub edits: &'a [Edit],
    pub config: Option<&'a [u8]>,
}

/// Commit `spec.config` (when `Some`) and every `edit.commit` path atomically
/// at `spec.base`, then record their changesets in one coordinator chain.
pub(super) fn commit(
    spec: &CommitSpec<'_>,
    store: &mut mdkg_coord_sqlite::Store,
) -> Result<(String, Result<Vec<String>, GraphError>), GraphError> {
    let mut files: BTreeMap<PathBuf, Option<&[u8]>> = spec
        .edits
        .iter()
        .filter(|e| e.commit)
        .map(|e| (Path::new(&spec.repo.prefix).join(&e.path), e.new.as_deref()))
        .collect();
    if let Some(config) = spec.config {
        files.insert(Path::new(&spec.repo.prefix).join(CONFIG), Some(config));
    }
    let state = store.coordinator().map_err(store_error)?;
    let made = commit_files(spec.call, &spec.repo.top, spec.base, spec.message, &files)?;
    let commit = made
        .commit
        .ok_or_else(|| GraphError::failure(Code::IoWriteFailed, "no projected files changed"))?;
    let source = Source {
        commit: commit.clone(),
        branch: made.branch.trim_start_matches("refs/heads/").into(),
    };
    let commands: Vec<_> = spec
        .leases
        .iter()
        .map(|(id, scope)| {
            let mut changes = Changes::new();
            let data = files
                .get(Path::new(scope.as_str()))
                .copied()
                .flatten()
                .map(|b| mdkg_format::Digest::of_bytes(b).to_string());
            if data.as_ref() != state.leaves().get(scope) {
                changes.insert(scope.clone(), data);
            }
            Command::Commit {
                owner: spec.actor.into(),
                lease: LeaseId(id.clone()),
                changes,
                source: Some(source.clone()),
                now: spec.call.clock().now_ms,
                landed: false,
            }
        })
        .collect();
    Ok((
        commit,
        crate::record::edits::record_commit_chain(store, &commands),
    ))
}

fn io_error(e: impl std::fmt::Display) -> GraphError {
    GraphError::failure(
        Code::IoWriteFailed,
        format!("writing context projection: {e}"),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    /// Path relative to the graph folder (never pre-prefixed with `graph_root`).
    pub path: String,
    pub(crate) old: Option<Vec<u8>>,
    pub new: Option<Vec<u8>>,
    pub commit: bool,
}

impl Edit {
    pub(crate) fn absolute(&self, root: &Path) -> PathBuf {
        root.join(&self.path)
    }
}

fn write(path: &Path, bytes: Option<&[u8]>) -> Result<(), GraphError> {
    if let Some(bytes) = bytes {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        crate::record::edits::atomic_write(path, bytes).map_err(io_error)
    } else {
        match fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other.map_err(io_error),
        }
    }
}

/// Writes can fail after rename. Restore even the failing entry, in
/// reverse order. The enclosing writer decides when the edit set lands.
pub(crate) struct Applied {
    undo: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl Applied {
    pub fn write(root: &Path, edits: &[Edit]) -> Result<Self, GraphError> {
        let mut applied = Self { undo: Vec::new() };
        for edit in edits.iter().filter(|e| e.old != e.new) {
            let path = edit.absolute(root);
            applied.undo.push((path.clone(), edit.old.clone()));
            write(&path, edit.new.as_deref())?;
        }
        Ok(applied)
    }

    pub fn keep(&mut self) {
        self.undo.clear();
    }
}

impl Drop for Applied {
    fn drop(&mut self) {
        for (path, old) in self.undo.iter().rev() {
            let _ = write(path, old.as_deref());
        }
    }
}

pub(crate) fn commit_files(
    call: &Call,
    top: &Path,
    base: &str,
    message: &str,
    files: &BTreeMap<PathBuf, Option<&[u8]>>,
) -> Result<mdkg_git::commit::Committed, GraphError> {
    use mdkg_git::commit::{self, Named, Op};
    let head = mdkg_git::commit::expected_head(top).map_err(io_error)?;
    if head.commit != base {
        return Err(moved());
    }
    let ident = crate::graph_write::checkpoint_identity(top, &call.inputs.git_commit_config)?;
    let named: Vec<_> = files
        .iter()
        .map(|(path, bytes)| Named {
            path: path.clone(),
            op: if bytes.is_some() {
                Op::Write
            } else {
                Op::Delete
            },
        })
        .collect();
    let request = commit::Request {
        expected: &head,
        named: &named,
        ident: &ident,
        message,
        max_bytes: u64::MAX,
        require_changed_tree: false,
    };
    commit::commit_at(
        top,
        &request,
        &mut |seen| {
            if files.get(seen.path) != Some(&seen.data) {
                return Err(io::Error::other("generated file changed during render"));
            }
            Ok(())
        },
        &mut |_| Ok(()),
    )
    .map_err(io_error)
}

pub(crate) fn moved() -> GraphError {
    GraphError::conflict(
        Code::GraphWriteStale,
        "the checkout or graph ref moved while rendering; retry context render",
    )
}
