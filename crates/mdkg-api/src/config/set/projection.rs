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

/// Checkout-mode commit message from a single-line subject and optional
/// `Key: value` trailers (matching ref mode's `trailers` block).
pub(super) fn format_checkout_message(subject: &str, trailers: &[(String, String)]) -> String {
    if trailers.is_empty() {
        return subject.to_owned();
    }
    let mut out = format!("{subject}\n\n");
    for (i, (key, value)) in trailers.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!("{key}: {value}"));
    }
    out
}

/// Stable directory identity captured at planning time (via `symlink_metadata`,
/// never following symlinks) so a same-path directory swap between planning
/// and `run_at` is caught before any config read or coordinator store open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirId {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(not(unix))]
    canonical: PathBuf,
}

impl DirId {
    pub(crate) fn of_plain_dir(path: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_dir() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                canonical: fs::canonicalize(path).ok()?,
            })
        }
    }
}

/// Explicit target binding when `config::set::run_at` redirects a
/// document-only write from another checkout into a registered graph worktree:
/// pins planning-time `(dev, ino)` directory identities of `root`,
/// `common_dir`, and `git_dir` (plus worktree `admin`) BEFORE any config read
/// or coordinator store open, and preserves the caller's resolved actor.
#[derive(Debug, Clone)]
pub(crate) struct Redirect {
    pub(crate) root: PathBuf,
    pub(crate) root_id: DirId,
    pub(crate) common_dir: PathBuf,
    pub(crate) common_id: DirId,
    pub(crate) git_dir: PathBuf,
    pub(crate) git_dir_id: DirId,
    pub(crate) admin: String,
    pub(crate) actor: String,
}

pub(super) fn verify_redirect(redirect: &Redirect) -> Result<(), GraphError> {
    let mismatch = |why: String| crate::leases::graph::graph_error("graph.identity_mismatch", why);
    for ancestor in redirect.root.ancestors() {
        if !ancestor.as_os_str().is_empty()
            && !fs::symlink_metadata(ancestor).is_ok_and(|m| m.is_dir())
        {
            return Err(mismatch(format!(
                "redirected checkout path {} traverses a non-directory or symlink",
                redirect.root.display()
            )));
        }
    }
    if DirId::of_plain_dir(&redirect.root).as_ref() != Some(&redirect.root_id) {
        return Err(mismatch(
            "redirected checkout directory identity changed since planning".to_owned(),
        ));
    }
    if DirId::of_plain_dir(&redirect.common_dir).as_ref() != Some(&redirect.common_id) {
        return Err(mismatch(
            "redirected repository common_dir identity changed since planning".to_owned(),
        ));
    }
    if DirId::of_plain_dir(&redirect.git_dir).as_ref() != Some(&redirect.git_dir_id) {
        return Err(mismatch(
            "redirected worktree git_dir identity changed since planning".to_owned(),
        ));
    }
    let checked = mdkg_git::check_worktree_with_trust(
        &redirect.root,
        &mdkg_git::WorktreeTrust {
            common: Some(redirect.common_dir.clone()),
            worktree: None,
        },
    )
    .map_err(|e| mismatch(format!("redirected checkout identity check failed: {e}")))?;
    if DirId::of_plain_dir(&checked.common).as_ref() != Some(&redirect.common_id) {
        return Err(mismatch(
            "redirected checkout belongs to a different repository".to_owned(),
        ));
    }
    if DirId::of_plain_dir(&checked.git_dir).as_ref() != Some(&redirect.git_dir_id) {
        return Err(mismatch(
            "redirected checkout worktree git dir changed".to_owned(),
        ));
    }
    let expected_admin = checked.common.join("worktrees").join(&redirect.admin);
    if checked.git_dir.file_name().and_then(|n| n.to_str()) != Some(redirect.admin.as_str())
        || DirId::of_plain_dir(&expected_admin).as_ref() != Some(&redirect.git_dir_id)
    {
        return Err(mismatch(format!(
            "redirected checkout does not match registered worktree admin {:?}",
            redirect.admin
        )));
    }
    Ok(())
}

pub(super) fn verify_opened_redirect(
    redirect: &Redirect,
    opened_top: &Path,
) -> Result<(), GraphError> {
    verify_redirect(redirect)?;
    let opened_ck = mdkg_git::checked_worktree(opened_top).map_err(|e| {
        crate::leases::graph::graph_error(
            "graph.identity_mismatch",
            format!("opened checkout identity check failed: {e}"),
        )
    })?;
    if DirId::of_plain_dir(&opened_ck.common).as_ref() != Some(&redirect.common_id)
        || DirId::of_plain_dir(&opened_ck.git_dir).as_ref() != Some(&redirect.git_dir_id)
    {
        return Err(crate::leases::graph::graph_error(
            "graph.identity_mismatch",
            "opened checkout no longer matches the planned repository identity",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod redirect_tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).expect("mkdir");
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["config", "user.name", "Redirect Test"]);
        git(dir, &["config", "user.email", "redirect@example.invalid"]);
        fs::write(dir.join("README.md"), "hi\n").expect("readme");
        git(dir, &["add", "README.md"]);
        git(dir, &["commit", "-q", "-m", "init"]);
    }

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn verify_redirect_refuses_mismatched_common_dir_admin_symlink_and_same_path_swap() {
        let base = fs::canonicalize(std::env::temp_dir())
            .expect("tmp")
            .join(format!("mdkg-redirect-{}", mdkg_format::Uuid7::now()));
        fs::create_dir_all(&base).expect("mkdir");
        let _tmp = TempDir(base.clone());
        let root = base;
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        init_repo(&repo_a);
        init_repo(&repo_b);

        let wt_graph = repo_a.join(".worktrees/graph");
        let wt_other = repo_a.join(".worktrees/other");
        git(
            &repo_a,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "mdkg-sync",
                wt_graph.to_str().expect("utf-8"),
            ],
        );
        git(
            &repo_a,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "other-branch",
                wt_other.to_str().expect("utf-8"),
            ],
        );
        let common_a = repo_a.join(".git");
        let git_dir_graph = common_a.join("worktrees/graph");

        // Valid redirect captured at planning time succeeds.
        let valid = Redirect {
            root: wt_graph.clone(),
            root_id: DirId::of_plain_dir(&wt_graph).expect("root_id"),
            common_dir: common_a.clone(),
            common_id: DirId::of_plain_dir(&common_a).expect("common_id"),
            git_dir: git_dir_graph.clone(),
            git_dir_id: DirId::of_plain_dir(&git_dir_graph).expect("git_dir_id"),
            admin: "graph".to_owned(),
            actor: "repo-a".to_owned(),
        };
        assert!(verify_redirect(&valid).is_ok());

        // Mismatched repository refuses.
        let wrong_repo = Redirect {
            root: repo_b.clone(),
            ..valid.clone()
        };
        let err = verify_redirect(&wrong_repo).expect_err("wrong repo must refuse");
        assert_eq!(err.code(), Code::GraphIdentityMismatch);

        // Mismatched worktree admin refuses.
        let wrong_wt = Redirect {
            root: wt_other.clone(),
            ..valid.clone()
        };
        let err = verify_redirect(&wrong_wt).expect_err("wrong worktree must refuse");
        assert_eq!(err.code(), Code::GraphIdentityMismatch);

        // Symlinked ancestor refuses.
        #[cfg(unix)]
        {
            let link = root.join("link-to-graph");
            std::os::unix::fs::symlink(&wt_graph, &link).expect("symlink");
            let via_link = Redirect {
                root: link,
                ..valid.clone()
            };
            let err = verify_redirect(&via_link).expect_err("symlinked path must refuse");
            assert_eq!(err.code(), Code::GraphIdentityMismatch);
        }

        // Same-path repository replacement (identical pathnames, new dev/ino!) refuses (A-M3).
        let moved_a = root.join("repo-a-moved");
        fs::rename(&repo_a, &moved_a).expect("move repo-a");
        init_repo(&repo_a);
        git(
            &repo_a,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "mdkg-sync",
                wt_graph.to_str().expect("utf-8"),
            ],
        );
        let err = verify_redirect(&valid).expect_err("same-path replacement must refuse");
        assert_eq!(err.code(), Code::GraphIdentityMismatch);
    }
}
