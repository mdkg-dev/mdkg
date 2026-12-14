//! Applying and rolling back a migration, so that a crash at any point
//! leaves the old graph or the new one, never a partially migrated graph.
//!
//! Each graph folder changes in one atomic step: the new `.mdkg` folder is
//! built beside the old one and the two are exchanged with one `rename`
//! call (`RENAME_EXCHANGE` on Linux, `RENAME_SWAP` on macOS). Everything
//! before that step is invisible to readers, and everything after it is
//! bookkeeping that a re-run finishes. A graph of several workspaces has a
//! folder each, exchanged one after another: each carries its own marker,
//! so a re-run swaps the ones still old and a rollback the ones already
//! new, and the graph is validated and HEAD moves only once all are new. A journal in the git common
//! folder names the plan and the steps taken; each step finds out from the
//! world whether it already happened, so it can always be run again:
//!
//! 1. Backups: a `mdkg-pre-0.7` tag at the base commit, a snapshot of the
//!    coordinator store, and a copy of `.mdkg` outside the worktree.
//! 2. Records: the log records, written to the coordination plane.
//! 3. The commit, built from git objects alone (nothing visible yet).
//! 4. The swap: the new `.mdkg` replaces the old one, atomically.
//! 5. HEAD moves to the commit, only if it still names the base.
//! 6. The index is reset to the commit, and the old folder removed.
//!
//! Rollback runs the same steps backwards from the backups.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::migration_fs::{
    caller_can_write, copy_tree, exchange, inventory, inventory_and_folders, modes_match,
    partial_of, publish_copy, publish_copy_faulted, remove_in, remove_owned_tree, write_atomic,
    write_in,
};
use mdkg_format::{Code, Digest};
use mdkg_graph::GraphError;
use serde::{Deserialize, Serialize};

use super::Faults;
use super::gitops::{self, Edit};
use super::plan::{Action, FileChange, Plan};
use crate::doctor::migration::run as run_git;
use crate::leases::repo::Repo;
use crate::store::git_error;

/// The tag the base commit gets (a suffix is added when another migration
/// of this repository took it).
pub const TAG: &str = "mdkg-pre-0.7";

/// How far a migration got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    Started,
    BackedUp,
    Recorded,
    Built,
    Swapped,
    Committed,
    Done,
    RollingBack,
    RolledBack,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Started => "started",
            Stage::BackedUp => "backed-up",
            Stage::Recorded => "recorded",
            Stage::Built => "built",
            Stage::Swapped => "swapped",
            Stage::Committed => "committed",
            Stage::Done => "done",
            Stage::RollingBack => "rolling-back",
            Stage::RolledBack => "rolled-back",
        }
    }
}

/// One graph folder a migration replaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Folder {
    /// The folder (absolute), and relative to the repository's top
    /// (`aux/.mdkg/`).
    pub graph_dir: PathBuf,
    pub rel_prefix: String,
    /// Where its replacement is built, beside it (absolute).
    pub staging: PathBuf,
    /// The digest of its full listing, taken just before its swap.
    #[serde(default)]
    pub inventory: Option<String>,
}

/// The migration's journal: what it set out to do and how far it got.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Journal {
    pub plan: String,
    pub base: String,
    /// The migration commit, once built.
    pub commit: Option<String>,
    /// The graph folder being replaced (absolute), and relative to the
    /// repository's top (`.mdkg/`): recovery reads both from here, never
    /// from the graph, whose config may already be 0.7.0's.
    pub graph_dir: PathBuf,
    #[serde(default)]
    pub rel_prefix: String,
    /// Where its replacement is built, beside it (absolute).
    pub staging: PathBuf,
    /// This migration's folder in the git common folder: the plan, the
    /// patch and the `.mdkg` copy.
    pub folder: PathBuf,
    /// The store snapshot, once taken.
    pub snapshot: Option<PathBuf>,
    /// The tag naming the base, and whether this migration created it.
    pub tag: Option<String>,
    pub tag_created: bool,
    /// Whether the patch outside the graph is applied too.
    pub rewrite_refs: bool,
    /// The digest of the old `.mdkg`'s full listing, taken just before the
    /// swap: after it, the old folder must still match, or a write raced.
    #[serde(default)]
    pub inventory: Option<String>,
    /// The graph's other workspace folders, after the one above (a 0.7.0
    /// journal has none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<Folder>,
    /// Set while a graph that didn't validate is swapped back out: until
    /// it's cleared, a staging folder holding the new graph's marker (the
    /// live folder holding none) is that rejected graph, edits saved into
    /// it included, and is kept, never deleted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rejecting: bool,
    /// Where rejected graphs were kept: every report on the migration
    /// names them from then on, a resumed run's or a rollback's too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
    pub stage: Stage,
}

fn failure(code: Code, message: impl Into<String>) -> GraphError {
    GraphError::failure(code, message)
}

fn step_failed(what: &str, e: impl std::fmt::Display) -> GraphError {
    failure(Code::IoWriteFailed, format!("{what}: {e}"))
}

/// A failed copy: `migrate.step_failed` when a folder's mode didn't come
/// back, else as [`step_failed`].
fn copy_failed(what: &str, e: io::Error) -> GraphError {
    if crate::migration_fs::is_mode_mismatch(&e) {
        failure(Code::MigrateStepFailed, format!("{what}: {e}"))
    } else {
        step_failed(what, e)
    }
}

/// Replaces the file at `path` with `bytes` only if it holds the content
/// whose digest is `expected`, with no window for an edit to be lost: the
/// new content is written beside it, the two are exchanged in one rename,
/// and the displaced file is checked. If it isn't what was expected (an
/// edit landed in between), the exchange is undone, keeping the edit, and
/// the migration stops (`migrate.dirty`).
fn replace_if(
    path: &Path,
    bytes: &[u8],
    expected: &str,
    faults: &Faults,
) -> Result<(), GraphError> {
    let fail = |e: io::Error| step_failed("replacing a patched file", e);
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.migrate-{}", std::process::id()));
    let result = (|| -> Result<(), GraphError> {
        let mut f = File::create(&tmp).map_err(fail)?;
        f.write_all(bytes).map_err(fail)?;
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_file()
        {
            f.set_permissions(meta.permissions()).map_err(fail)?;
        }
        f.sync_all().map_err(fail)?;
        race_hook(path, faults);
        exchange(&tmp, path).map_err(fail)?;
        let displaced = file_digest(&tmp).map_err(fail)?;
        if displaced.as_deref() == Some(expected) {
            return Ok(());
        }
        exchange(&tmp, path).map_err(fail)?;
        Err(failure(
            Code::MigrateDirty,
            format!("{} changed while the migration ran", path.display()),
        )
        .with_hint("undo that change, then run the same command again, or roll back"))
    })();
    fs::remove_file(&tmp).ok();
    result
}

/// Simulate an editor saving just before the file is replaced.
fn race_hook(path: &Path, faults: &Faults) {
    if cfg!(debug_assertions)
        && let Some((file, text)) = &faults.race_file
        && fs::canonicalize(file).ok() == fs::canonicalize(path).ok()
    {
        fs::write(path, text).ok();
    }
}

impl Journal {
    /// Every graph folder, the first one first.
    pub fn folders(&self) -> Vec<Folder> {
        let mut all = vec![Folder {
            graph_dir: self.graph_dir.clone(),
            rel_prefix: self.rel_prefix.clone(),
            staging: self.staging.clone(),
            inventory: self.inventory.clone(),
        }];
        all.extend(self.extra.iter().cloned());
        all
    }

    fn set_inventory(&mut self, i: usize, inventory: Option<String>) {
        match i.checked_sub(1) {
            None => self.inventory = inventory,
            Some(j) => {
                if let Some(f) = self.extra.get_mut(j) {
                    f.inventory = inventory;
                }
            }
        }
    }

    /// The backup copy of folder `i`: `mdkg` for the first, `mdkg-<i>`.
    pub fn copy_of(&self, i: usize) -> PathBuf {
        if i == 0 {
            self.folder.join("mdkg")
        } else {
            self.folder.join(format!("mdkg-{i}"))
        }
    }

    pub fn path(folder_root: &Path) -> PathBuf {
        folder_root.join("journal.json")
    }

    pub fn load(folder_root: &Path) -> Result<Option<Self>, GraphError> {
        let path = Self::path(folder_root);
        match crate::migration_fs::read_regular_no_follow(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
                failure(
                    Code::IoReadFailed,
                    format!(
                        "the migration journal {} can't be read: {e}",
                        path.display()
                    ),
                )
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failure(
                Code::IoReadFailed,
                format!(
                    "the migration journal {} can't be read: {e}",
                    path.display()
                ),
            )),
        }
    }

    pub fn save(&self, folder_root: &Path) -> Result<(), GraphError> {
        let bytes = serde_json::to_vec_pretty(self).unwrap_or_default();
        write_atomic(&Self::path(folder_root), &bytes)
            .map_err(|e| step_failed("writing the migration journal", e))
    }
}

/// Where this worktree's migrations live: `<git common dir>/mdkg/migrate/<key>`,
/// with the key derived from the worktree's path (one writer per worktree).
/// Git's common folder for the worktree `top`: the trusted folder the
/// migration's own files (backups, kept graphs) are removed through.
pub(super) fn common_dir(top: &Path) -> Result<PathBuf, GraphError> {
    mdkg_coord_sqlite::git::common_dir(top).map_err(git_error)
}

pub fn folder_root(repo: &Repo) -> Result<PathBuf, GraphError> {
    let common = mdkg_coord_sqlite::git::common_dir(&repo.top).map_err(git_error)?;
    let key = Digest::of_bytes(format!("{}\0{}", repo.top.display(), repo.prefix).as_bytes());
    Ok(common.join("mdkg").join("migrate").join(&key.hex()[..12]))
}

/// The short form of a plan hash used in folder names.
pub fn short(plan: &str) -> &str {
    let hex = plan.strip_prefix("sha256:").unwrap_or(plan);
    &hex[..hex.floor_char_boundary(12)]
}

/// Holds the folder's lock for as long as it lives: one migrate at a time
/// per worktree. The OS releases it when the process dies.
pub struct Lock {
    _file: File,
}

#[cfg(unix)]
fn open_lock_file(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags};

    let fd = rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io::Error::from)?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "migration lock path is not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "migration lock path is a symbolic link or not a regular file",
        ));
    }
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

pub fn lock(root: &Path) -> Result<Lock, GraphError> {
    fs::create_dir_all(root).map_err(|e| step_failed("creating the migration folder", e))?;
    let file = open_lock_file(&root.join("lock"))
        .map_err(|e| step_failed("opening the migration lock", e))?;
    #[expect(
        clippy::disallowed_methods,
        reason = "serializes migration in this worktree"
    )]
    let acquired = file.try_lock();
    match acquired {
        Ok(()) => Ok(Lock { _file: file }),
        Err(fs::TryLockError::WouldBlock) => Err(GraphError::conflict(
            Code::MigrateInProgress,
            "another migrate is running in this worktree",
        )
        .with_hint("wait for it to finish")),
        Err(fs::TryLockError::Error(e)) => Err(step_failed("taking the migration lock", e)),
    }
}

/// The root a folder's replacement is built in, beside it:
/// `<name>.migrate-<plan>`, holding `<name>` (`.mdkg.migrate-<plan>/.mdkg`).
pub fn staging_for(graph_dir: &Path, plan: &str) -> PathBuf {
    let name = graph_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".mdkg".into());
    graph_dir
        .with_file_name(format!("{name}.migrate-{}", short(plan)))
        .join(name)
}

/// Validates every folder's staging path against `top` and `journal.plan`
/// before removing any staging folder, partial build, or sibling staging root.
fn remove_staging(top: &Path, journal: &Journal) -> Result<(), GraphError> {
    let mut verified = Vec::new();
    for f in journal.folders() {
        verified.push(super::verify::verify_staging_path(top, &journal.plan, &f)?);
    }
    for (staging, root) in verified {
        for leftover in [staging.clone(), partial_of(&staging), root] {
            match fs::symlink_metadata(&leftover) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(failure(
                        Code::MigrateStepFailed,
                        format!(
                            "the migration staging path {} is a symbolic link",
                            leftover.display()
                        ),
                    ));
                }
                Ok(_) => {
                    remove_owned_tree(top, &leftover)
                        .map_err(|e| step_failed("removing the staging folder", e))?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(step_failed("inspecting the staging folder", e)),
            }
        }
    }
    Ok(())
}

/// The links inside a folder, by path relative to it. The migration
/// refuses a graph folder holding any: a staged write through a copied
/// link would land outside the staging folder, in the live graph or
/// beyond it.
pub fn links_in(dir: &Path) -> io::Result<Vec<String>> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                let path = entry.path();
                out.push(
                    path.strip_prefix(base)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .into_owned(),
                );
            } else if kind.is_dir() {
                walk(base, &entry.path(), out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    out.sort();
    Ok(out)
}

/// Digest of a file, or `None` when it's absent.
fn file_digest(path: &Path) -> io::Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(Digest::of_bytes(&bytes).to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The file the new `.mdkg` carries from the moment it's staged until the
/// migration is tidied up: where it is says, exactly, whether the swap
/// happened (one rename moves it with its folder).
pub fn marker(plan: &str) -> String {
    format!(".migrate-{}", short(plan))
}

/// Whether a folder's new graph is the one in place: its marker is.
pub(super) fn swapped(f: &Folder, plan: &str) -> bool {
    fs::symlink_metadata(f.graph_dir.join(marker(plan))).is_ok()
}

/// Whether `path` (from the repository's top) lies in one of the folders.
pub fn inside(path: &str, folders: &[Folder]) -> bool {
    folders.iter().any(|f| path.starts_with(&f.rel_prefix))
}

/// Applies repository-relative `changes` under `rel_prefix` to `dir` without
/// following links. [`write_in`] syncs a temporary file, keeps the old mode
/// on replacement, renames it atomically and attempts a folder sync per
/// write. [`remove_in`] handles deletions.
fn apply_files(dir: &Path, rel_prefix: &str, changes: &[&FileChange]) -> io::Result<()> {
    for c in changes {
        let rel = c
            .path
            .strip_prefix(rel_prefix)
            .ok_or_else(|| io::Error::other(format!("{} is outside the graph folder", c.path)))?;
        match c.action {
            Action::Write => {
                let bytes = c
                    .verify_content()
                    .map_err(io::Error::other)?
                    .ok_or_else(|| {
                        io::Error::other(format!("{} is missing its content", c.path))
                    })?;
                write_in(dir, rel, bytes)?;
            }
            Action::Delete => {
                c.verify_content().map_err(io::Error::other)?;
                remove_in(dir, rel)?;
            }
        }
    }
    Ok(())
}

/// What the coordinator store's log says about this migration's import (every
/// store write appends a log record, and an import leaves its head hash in
/// `meta` as `import:<id>`), read from the store itself, so a crash anywhere
/// can't lose it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportState {
    /// The `log.import` marker's seq, and the head hash the import left.
    marker: u64,
    head_after: String,
    /// The store's head now.
    head_now: Option<(u64, String)>,
}

fn store_error(e: rusqlite::Error) -> GraphError {
    failure(Code::CoordStoreFailed, format!("reading the store: {e}"))
}

fn read_only(path: &Path) -> Result<rusqlite::Connection, GraphError> {
    mdkg_coord_sqlite::Store::open_raw_read_only(path)
        .map_err(crate::store::store_error)?
        .ok_or_else(|| failure(Code::CoordStoreFailed, "coordinator store is absent"))
}

fn log_head(conn: &rusqlite::Connection) -> Result<Option<(u64, String)>, GraphError> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT seq, hash FROM log ORDER BY seq DESC LIMIT 1",
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )
    .optional()
    .map(|o| o.map(|(seq, hash)| (u64::try_from(seq).unwrap_or_default(), hash)))
    .map_err(store_error)
}

/// The import of `import_id` in the store at `path`, if it landed.
fn import_state(path: &Path, import_id: &str) -> Result<Option<ImportState>, GraphError> {
    use rusqlite::OptionalExtension;
    let Some(conn) =
        mdkg_coord_sqlite::Store::open_raw_read_only(path).map_err(crate::store::store_error)?
    else {
        return Ok(None);
    };
    // A store with no tables yet (an empty file) holds no import.
    let has_meta: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
            [],
            |r| r.get(0),
        )
        .map_err(store_error)?;
    if !has_meta {
        return Ok(None);
    }
    let head_after: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [format!("import:{import_id}")],
            |r| r.get(0),
        )
        .optional()
        .map_err(store_error)?;
    let Some(head_after) = head_after else {
        return Ok(None);
    };
    let mut stmt = conn
        .prepare("SELECT seq, record FROM log WHERE record LIKE '%\"log.import\"%' ORDER BY seq")
        .map_err(store_error)?;
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(store_error)?
        .collect::<Result<_, _>>()
        .map_err(store_error)?;
    let marker = rows.into_iter().find_map(|(seq, text)| {
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        (v["kind"] == "log.import" && v["body"]["import_id"] == import_id)
            .then(|| u64::try_from(seq).unwrap_or_default())
    });
    let Some(marker) = marker else {
        return Err(failure(
            Code::CoordStoreFailed,
            "the store names this migration's import but its log has no marker for it",
        ));
    };
    Ok(Some(ImportState {
        marker,
        head_after,
        head_now: log_head(&conn)?,
    }))
}

/// The kinds of the records in `path`'s log with seq in `range`, counted
/// (`lease.claim ×2, msg.send`), for a refusal to name what it would lose.
fn kinds_in(path: &Path, from: u64, to: u64) -> Result<String, GraphError> {
    let conn = read_only(path)?;
    let mut stmt = conn
        .prepare("SELECT record FROM log WHERE seq >= ?1 AND seq <= ?2 ORDER BY seq")
        .map_err(store_error)?;
    let lo = i64::try_from(from).unwrap_or(i64::MAX);
    let hi = i64::try_from(to).unwrap_or(i64::MAX);
    let texts: Vec<String> = stmt
        .query_map([lo, hi], |r| r.get(0))
        .map_err(store_error)?
        .collect::<Result<_, _>>()
        .map_err(store_error)?;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for t in texts {
        let kind = serde_json::from_str::<serde_json::Value>(&t)
            .ok()
            .and_then(|v| v["kind"].as_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".into());
        *counts.entry(kind).or_default() += 1;
    }
    Ok(counts
        .into_iter()
        .map(|(k, n)| if n > 1 { format!("{k} ×{n}") } else { k })
        .collect::<Vec<_>>()
        .join(", "))
}

/// Whether rollback restores the store, and to which head: `None` when
/// the import never landed (or was already rolled back), so there's
/// nothing to take out; `Some(head)` when the store is exactly the snapshot
/// plus the import, restored only while its head is still `head`. Any
/// other write since the snapshot, before or after the import, refuses
/// the rollback (`--force` restores anyway: `Some("")`).
fn store_restore(
    store: &Path,
    snapshot: Option<&Path>,
    import_id: &str,
    force: bool,
) -> Result<Option<String>, GraphError> {
    let Some(state) = import_state(store, import_id)? else {
        return Ok(None);
    };
    let Some(snapshot) = snapshot else {
        return Err(failure(
            Code::MigrateStepFailed,
            "the store holds this migration's import, but there's no snapshot to restore",
        ));
    };
    let meta = fs::symlink_metadata(snapshot).map_err(|e| {
        failure(
            Code::MigrateStepFailed,
            format!(
                "the store snapshot {} can't be read: {e}",
                snapshot.display()
            ),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(failure(
            Code::MigrateStepFailed,
            format!(
                "the store snapshot {} is a symbolic link or not a regular file",
                snapshot.display()
            ),
        ));
    }
    mdkg_coord_sqlite::check_restore_source(store, snapshot).map_err(|e| {
        failure(
            Code::MigrateStepFailed,
            format!(
                "the store snapshot {} cannot be restored: {e}",
                snapshot.display()
            ),
        )
    })?;
    if force {
        return Ok(Some(String::new()));
    }
    let snap_head = log_head(&read_only(snapshot)?)?.map_or(0, |(seq, _)| seq);
    let end = state.head_now.as_ref().map_or(0, |(seq, _)| *seq);
    let import_end = state.marker + {
        // The import's own records: from its marker to the head it left.
        let conn = read_only(store)?;
        let seq: Option<i64> = rusqlite::OptionalExtension::optional(conn.query_row(
            "SELECT seq FROM log WHERE hash = ?1",
            [&state.head_after],
            |r| r.get(0),
        ))
        .map_err(store_error)?;
        seq.and_then(|s| u64::try_from(s).ok())
            .map_or(0, |s| s.saturating_sub(state.marker))
    };
    let before = state.marker.saturating_sub(snap_head + 1);
    let after = end.saturating_sub(import_end);
    let head_ok = state.head_now.as_ref().map(|(_, h)| h) == Some(&state.head_after);
    if before == 0 && after == 0 && head_ok {
        return Ok(Some(state.head_after));
    }
    let mut lost = Vec::new();
    if before > 0 {
        lost.push(kinds_in(store, snap_head + 1, state.marker - 1)?);
    }
    if after > 0 {
        lost.push(kinds_in(store, import_end + 1, end)?);
    }
    Err(GraphError::conflict(
        Code::MigrateStoreChanged,
        format!(
            "the coordinator store has writes besides the migration's since its snapshot: {}",
            lost.join(", ")
        ),
    )
    .with_hint(
        "rolling back restores the store as it was before the migration, losing those \
         writes: stop every agent and pass --force to do it anyway",
    ))
}

/// Snapshots the coordinator store beside itself, with the store's
/// `snapshot`, so `store snapshots` lists the copy and `store restore` takes
/// it.
pub fn snapshot_store(store: &Path, plan: &str) -> Result<PathBuf, GraphError> {
    mdkg_coord_sqlite::snapshot(store, &format!("migrate-{}", short(plan)))
        .map_err(|e| step_failed("snapshotting the coordinator store", e))
}

/// Where the log records go. The coordination plane's log takes them in one
/// transaction, keyed by the plan, so writing twice is a no-op.
pub trait RecordSink {
    fn write(&mut self, plan: &Plan) -> Result<(), GraphError>;
}

/// Imports the records into the coordinator store's log (the store's
/// `import_records`): one transaction, keyed by the plan hash, so a second
/// write after a crash appends nothing.
pub struct StoreImport<'a> {
    pub call: &'a crate::Call,
    pub repo: &'a Repo,
    pub notices: &'a mut Vec<crate::Diagnostic>,
}

impl RecordSink for StoreImport<'_> {
    fn write(&mut self, plan: &Plan) -> Result<(), GraphError> {
        // Nothing to import: the store isn't touched (and has no snapshot
        // to roll back to).
        if plan.records.is_empty() {
            return Ok(());
        }
        // A record another migration of this repository already imported
        // (main's, when an unmerged branch migrates after it) is skipped by
        // its migrate_digest, which the store looks up inside the import's
        // own transaction; the import marker counts what was skipped. After
        // a rollback of that migration, the records are imported afresh.
        let records: Vec<mdkg_coord_sqlite::log::Imported> = plan
            .records
            .iter()
            .map(|r| mdkg_coord_sqlite::log::Imported {
                ts_ms: super::records::ts_ms(&r.ts),
                actor: r.actor.clone(),
                kind: serde_json::to_value(r.kind)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
                subject: r.subject.clone(),
                body: {
                    let mut m = match &r.body {
                        serde_json::Value::Object(m) => m.clone(),
                        other => {
                            let mut m = serde_json::Map::new();
                            m.insert("value".into(), other.clone());
                            m
                        }
                    };
                    // What the summary lines left in nodes cite: the log's own
                    // hashes (over seq and prev) aren't known at plan time.
                    m.insert("migrate_digest".into(), r.digest.clone().into());
                    m
                },
            })
            .collect();
        let mut store = super::open_store(self.call, self.repo, self.notices)?;
        store
            .import_records(&plan.hash(), &records)
            .map_err(|e| step_failed("importing the log records", e))?;
        Ok(())
    }
}

/// The world a migration acts on.
pub struct Ctx<'a> {
    pub repo: &'a Repo,
    pub lease_ttl_ms: u64,
    pub faults: &'a Faults,
    pub plan: &'a Plan,
    pub store: PathBuf,
    pub sink: &'a mut dyn RecordSink,
    /// Called after each stage is saved; a test stops the run here.
    pub after_stage: &'a mut dyn FnMut(Stage) -> Result<(), GraphError>,
}

fn moved_on(head: &str) -> GraphError {
    GraphError::conflict(
        Code::MigrateMovedOn,
        format!("HEAD is at {head}, neither the migration's base nor its commit"),
    )
    .with_hint("a commit landed in between; reset the branch to one of them, or roll back")
}

/// Refuses a rollback once another branch has the migration commit (a
/// trial's main fast-forwarded to it, a branch made from it, a push):
/// rolling back here would leave the migrated graph there, with the store
/// as it was before. Checked on every rollback run, a resumed one too, and
/// again just before the store is restored; `--force` never overrides it.
fn published(top: &Path, commit: Option<&str>) -> Result<(), GraphError> {
    let Some(commit) = commit else { return Ok(()) };
    let branches = gitops::other_branches_with(top, commit).map_err(git_error)?;
    if branches.is_empty() {
        return Ok(());
    }
    Err(GraphError::conflict(
        Code::MigrateMovedOn,
        format!(
            "{} already ha{} the migration commit {commit}",
            branches.join(", "),
            if branches.len() == 1 { "s" } else { "ve" }
        ),
    )
    .with_hint(format!(
        "revert the migration with `git revert` there and restore the store with \
         `{} store restore <snapshot>`, or reset or delete those branches first",
        mdkg_format::program::BIN,
    )))
}

/// Refuses a graph folder (`dir`, `rel` from the repository's top) that
/// holds a symbolic link: a staged write through a copied link would land
/// outside the staging folder, in the live graph or beyond it.
pub fn refuse_links(dir: &Path, rel: &str) -> Result<(), GraphError> {
    let links =
        links_in(dir).map_err(|e| failure(Code::IoReadFailed, format!("reading {rel}: {e}")))?;
    if links.is_empty() {
        return Ok(());
    }
    let shown: Vec<&str> = links.iter().take(5).map(String::as_str).collect();
    Err(failure(
        Code::MigrateUnsupported,
        format!(
            "the graph folder {rel} holds symbolic links: {}",
            shown.join(", ")
        ),
    )
    .with_hint("replace each link with the file or folder it names, commit, and plan again"))
}

/// Runs the migration's remaining steps, from wherever its journal says it
/// got to. Every step checks whether it already happened.
pub fn advance(
    ctx: &mut Ctx<'_>,
    folder_root: &Path,
    journal: &mut Journal,
) -> Result<(), GraphError> {
    let top = ctx.repo.top.clone();
    let plan = ctx.plan;
    super::verify::verify_journal_paths(&top, folder_root, &ctx.store, plan, journal)?;
    super::verify::verify_journal_commit(&top, plan, journal)?;
    let save =
        |j: &mut Journal, stage: Stage, after: &mut dyn FnMut(Stage) -> Result<(), GraphError>| {
            j.stage = stage;
            j.save(folder_root)?;
            after(stage)
        };
    if journal.stage == Stage::Started {
        // 1. Backups.
        if journal.tag.is_none() {
            let (name, created) = take_tag(&top, &journal.base)?;
            journal.tag = Some(name);
            journal.tag_created = created;
            journal.save(folder_root)?;
        }
        if journal.snapshot.is_none() && fs::symlink_metadata(&ctx.store).is_ok() {
            journal.snapshot = Some(snapshot_store(&ctx.store, &journal.plan)?);
            journal.save(folder_root)?;
        }
        let common = common_dir(&top)?;
        for (i, f) in journal.folders().iter().enumerate() {
            let copy = journal.copy_of(i);
            if !copy.exists() {
                copy_tree(&f.graph_dir, &common, &copy)
                    .map_err(|e| copy_failed("copying .mdkg", e))?;
            }
        }
        save(journal, Stage::BackedUp, ctx.after_stage)?;
    }
    if journal.stage == Stage::BackedUp {
        // 2. Records: imported once (by the plan hash), whatever a crash
        // interrupted.
        ctx.sink.write(plan)?;
        save(journal, Stage::Recorded, ctx.after_stage)?;
    }
    if journal.stage == Stage::Recorded {
        // 3. The commit, from objects only.
        if journal.commit.is_none() {
            let mut edits: Vec<(String, Edit<'_>)> = Vec::new();
            for c in plan
                .files
                .iter()
                .chain(plan.patch.iter().filter(|_| journal.rewrite_refs))
            {
                let edit = match c.verify_content().map_err(|why| {
                    failure(Code::MigrateStepFailed, format!("the migration plan {why}"))
                })? {
                    Some(bytes) => Edit::Write(bytes),
                    None => Edit::Delete,
                };
                edits.push((c.path.clone(), edit));
            }
            let tree = gitops::edited_tree(&top, &journal.base, &edits).map_err(git_error)?;
            let message = commit_message(plan, journal.rewrite_refs);
            let commit =
                gitops::commit_tree(&top, &tree, &journal.base, &message).map_err(git_error)?;
            journal.commit = Some(commit);
            journal.save(folder_root)?;
        }
        save(journal, Stage::Built, ctx.after_stage)?;
    }
    if journal.stage == Stage::Built {
        // A rejected graph a stopped swap-back left at a staging path is
        // kept before anything there is rebuilt.
        keep_rejected(&top, folder_root, journal, ctx.faults)?;
        // 4. The swap, folder by folder; each one swapped already (before
        // the journal said so) is checked as it would have been. The first
        // folder, which holds the config, goes last: until it does, the
        // graph's config is still the old one.
        let commit = journal.commit.clone().ok_or_else(|| {
            failure(
                Code::MigrateStepFailed,
                "the migration journal is missing its commit",
            )
        })?;
        let mark = marker(&journal.plan);
        let mut swaps = 0;
        for (i, f) in journal.folders().iter().enumerate().rev() {
            if swapped(f, &journal.plan) {
                raced(f)?;
                continue;
            }
            // The graph's changes in this folder, and with --rewrite-refs
            // the patch's files inside it too (the rest come after the swap).
            let changes: Vec<&FileChange> = plan
                .files
                .iter()
                .chain(plan.patch.iter().filter(|_| journal.rewrite_refs))
                .filter(|c| c.path.starts_with(&f.rel_prefix))
                .collect();
            // A link added since the plan (a resumed apply) is refused
            // before anything is copied or written.
            refuse_links(&f.graph_dir, &f.rel_prefix)?;
            // Listed first, then checked against the base: an edit before
            // the listing fails the check, and one after it fails the
            // comparison after the swap.
            let before = inventory(&f.graph_dir).map_err(|e| step_failed("reading .mdkg", e))?;
            unchanged_since_base(&top, &f.rel_prefix, &f.graph_dir, &changes)?;
            super::verify::verify_backup_before_swap(f, &journal.copy_of(i), &before)?;
            let skip_mode = ctx.faults.skip_mode.as_deref().map(Path::new);
            publish_copy_faulted(&f.graph_dir, &top, &f.staging, skip_mode, |staged| {
                apply_files(staged, &f.rel_prefix, &changes)?;
                let mut out = File::create(staged.join(&mark))?;
                out.write_all(journal.plan.as_bytes())?;
                out.sync_all()
            })
            .map_err(|e| copy_failed("building the new .mdkg", e))?;
            // The staged folder must hold exactly the commit's files.
            let wrong = tree_mismatches(&top, &commit, &f.rel_prefix, &f.staging, &mark)?;
            if !wrong.is_empty() {
                return Err(failure(
                    Code::MigrateStepFailed,
                    format!(
                        "the new .mdkg doesn't match the commit: {}",
                        wrong.join(", ")
                    ),
                ));
            }
            journal.set_inventory(i, Some(before));
            journal.save(folder_root)?;
            exchange(&f.graph_dir, &f.staging).map_err(|e| step_failed("swapping .mdkg in", e))?;
            raced(&journal.folders()[i])?;
            swaps += 1;
            ctx.faults
                .crash_if(ctx.faults.after_swaps.as_deref() == Some(&swaps.to_string()));
        }
        validate_in_place(&ctx.repo.root, &top, folder_root, journal, ctx.faults)?;
        save(journal, Stage::Swapped, ctx.after_stage)?;
    }
    if journal.stage == Stage::Swapped {
        // 5. The patch outside the graph, then HEAD.
        let folders = journal.folders();
        if journal.rewrite_refs {
            for c in plan.patch.iter().filter(|c| !inside(&c.path, &folders)) {
                let path = top.join(&c.path);
                let now =
                    file_digest(&path).map_err(|e| step_failed("reading a patched file", e))?;
                // Written only over the content the plan read; already
                // written is fine; anything else is someone's edit.
                if now == c.after {
                    continue;
                }
                if now.as_deref() != Some(c.before.as_str()) {
                    return Err(failure(
                        Code::MigrateDirty,
                        format!("{} changed while the migration ran", c.path),
                    )
                    .with_hint("undo that change, then run the same --apply again, or roll back"));
                }
                let bytes = c
                    .verify_content()
                    .map_err(|why| {
                        failure(Code::MigrateStepFailed, format!("the migration plan {why}"))
                    })?
                    .ok_or_else(|| {
                        failure(
                            Code::MigrateStepFailed,
                            format!("the migration plan is missing content for {}", c.path),
                        )
                    })?;
                replace_if(&path, bytes, &c.before, ctx.faults)?;
            }
        }
        let commit = journal.commit.clone().ok_or_else(|| {
            failure(
                Code::MigrateStepFailed,
                "the migration journal is missing its commit",
            )
        })?;
        let head = gitops::head(&top).map_err(git_error)?;
        if head == journal.base {
            gitops::move_head(&top, &commit, &journal.base, "mdkg migrate").map_err(git_error)?;
        } else if head != commit {
            return Err(moved_on(&head));
        }
        save(journal, Stage::Committed, ctx.after_stage)?;
    }
    if journal.stage == Stage::Committed {
        // 6. Tidy up.
        let commit = journal.commit.clone().ok_or_else(|| {
            failure(
                Code::MigrateStepFailed,
                "the migration journal is missing its commit",
            )
        })?;
        // The test hook: debug builds stage someone else's submodule pointer
        // just before the reset, as a concurrent `git add` might.
        if cfg!(debug_assertions)
            && let Some(entry) = &ctx.faults.race_index
        {
            run_git(&top, &["update-index", "--add", "--cacheinfo", entry], None)
                .map_err(git_error)?;
        }
        // Or leave a path unmerged (stages 1 and 2), as a conflicted
        // `git apply --cached --3way` would.
        if cfg!(debug_assertions)
            && let Some(path) = &ctx.faults.race_unmerged
        {
            let oid = String::from_utf8_lossy(
                &run_git(&top, &["rev-parse", &format!(":{path}")], None).map_err(git_error)?,
            )
            .trim()
            .to_string();
            run_git(&top, &["update-index", "--force-remove", path], None).map_err(git_error)?;
            let info = format!("100644 {oid} 1\t{path}\n100644 {oid} 2\t{path}\n");
            run_git(
                &top,
                &["update-index", "--index-info"],
                Some(info.as_bytes()),
            )
            .map_err(git_error)?;
        }
        gitops::reset_index(&top, &journal.base, &commit).map_err(git_error)?;
        remove_staging(&top, journal)?;
        // Last: until here the markers tell a resume the swaps happened (and
        // HEAD names the commit from here on).
        for f in journal.folders() {
            match fs::remove_file(f.graph_dir.join(marker(&journal.plan))) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(step_failed("removing the swap marker", e)),
            }
        }
        save(journal, Stage::Done, ctx.after_stage)?;
    }
    Ok(())
}

/// Validates the new graph where it now is, with the whole validator, as
/// `validate` runs it (the 0.7.0 reader, its templates, skills and config as
/// they really are), before HEAD moves. A graph that fails is swapped back
/// out, in one rename, so readers see the old graph again, and the migration
/// stops.
fn validate_in_place(
    root: &Path,
    top: &Path,
    folder_root: &Path,
    journal: &mut Journal,
    faults: &Faults,
) -> Result<(), GraphError> {
    // The test hooks: debug builds break the new graph's config here, as a
    // planner bug would, or save a 0.6.0 node into it, as an editor might.
    if cfg!(debug_assertions) {
        if faults.break_staged {
            fs::write(journal.graph_dir.join("config.json"), "not json")
                .map_err(|e| step_failed("the test hook", e))?;
        }
        if let Some(text) = &faults.race_graph {
            fs::write(journal.graph_dir.join("work/task-90-raced.md"), text)
                .map_err(|e| step_failed("the test hook", e))?;
        }
    }
    let problem = match mdkg_graph::config::load(root)
        .and_then(|cfg| mdkg_graph::validate::validate(root, &cfg))
    {
        Ok(receipt) => receipt.errors.into_iter().next(),
        Err(e) => Some(*e.diagnostic),
    };
    let Some(d) = problem else {
        return Ok(());
    };
    journal.rejecting = true;
    journal.save(folder_root)?;
    for f in journal.folders() {
        if !(f.staging.exists() && swapped(&f, &journal.plan)) {
            continue;
        }
        exchange(&f.graph_dir, &f.staging)
            .map_err(|e| step_failed("swapping the old .mdkg back", e))?;
    }
    // The test hook: debug builds stop dead here, as a crash between the
    // swap back and keeping the rejected graph would.
    faults.crash_if(faults.in_swap_back);
    // The rejected graph, now at the staging path, would be deleted by a
    // retry or a rollback, with any edit saved into it while it was in
    // place (ignored files too): it's always kept, out of their way.
    let kept = keep_rejected(top, folder_root, journal, faults)?;
    let kept = if kept.is_empty() {
        String::new()
    } else {
        format!(
            "; the rejected graph, with anything saved into it while it was in place, is kept in {}",
            kept.join(", ")
        )
    };
    let at = d
        .path
        .as_ref()
        .map(|p| format!(" ({p})"))
        .unwrap_or_default();
    Err(failure(
        Code::MigrateStepFailed,
        format!(
            "the migrated graph doesn't validate: {} {}{at}{kept}",
            d.code.as_str(),
            d.message
        ),
    )
    .with_hint(
        "the old graph is back in place: roll back with `migrate --rollback`, and report the plan",
    ))
}

/// While `journal.rejecting`, moves each folder's rejected graph (at its
/// staging path, with the new graph's marker, the live folder holding
/// none) to `kept-<ms>[-<i>]` in the migration's folder, then clears the
/// flag. Returns where they went.
fn keep_rejected(
    top: &Path,
    folder_root: &Path,
    journal: &mut Journal,
    faults: &Faults,
) -> Result<Vec<String>, GraphError> {
    let mut kept = Vec::new();
    if !journal.rejecting {
        return Ok(kept);
    }
    let common = common_dir(top)?;
    let stamp = mdkg_format::time::now_ms();
    let mark = marker(&journal.plan);
    for (i, f) in journal.folders().iter().enumerate() {
        let rejected = f.staging.join(&mark).exists() && !swapped(f, &journal.plan);
        if !rejected {
            continue;
        }
        let dest = journal.folder.join(match i {
            0 => format!("kept-{stamp}"),
            _ => format!("kept-{stamp}-{i}"),
        });
        // Recorded before the move, so a crash between the two can't leave
        // a kept graph no report names (one recorded but never moved isn't
        // there, and reports leave it out).
        journal.kept.push(dest.display().to_string());
        journal.save(folder_root)?;
        move_dir(top, &f.staging, &common, &dest)
            .map_err(|e| step_failed("keeping the rejected .mdkg", e))?;
        kept.push(dest.display().to_string());
        // The test hook: debug builds stop dead after keeping one folder.
        faults.crash_if(faults.after_keep);
    }
    journal.rejecting = false;
    journal.save(folder_root)?;
    Ok(kept)
}

/// Moves a folder `from` (under the trusted folder `from_in`) to `to`
/// (under `to_in`): one rename when it can, else a whole copy (folder modes
/// kept), then the original removed, read-only folders and all, through no
/// link below either trusted folder.
fn move_dir(from_in: &Path, from: &Path, to_in: &Path, to: &Path) -> io::Result<()> {
    move_dir_with(from_in, from, to_in, to, |a, b| fs::rename(a, b))
}

/// [`move_dir`] with its rename supplied, so a test can take the copy path.
fn move_dir_with(
    from_in: &Path,
    from: &Path,
    to_in: &Path,
    to: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    match rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            copy_tree(from, to_in, to)?;
            remove_owned_tree(from_in, from)
        }
    }
}

/// The folders a rollback of `journal` moves: every live graph root, and
/// every backup root there is.
pub(super) fn rollback_roots(journal: &Journal) -> Vec<PathBuf> {
    let folders = journal.folders();
    let copies = (0..folders.len()).map(|i| journal.copy_of(i));
    let live = folders.into_iter().map(|f| f.graph_dir);
    live.chain(copies.filter(|c| fs::symlink_metadata(c).is_ok()))
        .collect()
}

/// Refuses, changing nothing, unless this process can write every folder
/// in `roots` (see [`caller_can_write`]): the migration renames each one in or
/// out of place and removes its swap marker after the commit, which a
/// read-only folder would refuse partway. A missing
/// folder is refused too.
pub(super) fn roots_writable<'a>(
    roots: impl IntoIterator<Item = &'a Path>,
) -> Result<(), GraphError> {
    for root in roots {
        let ok = caller_can_write(root)
            .map_err(|e| step_failed(&format!("inspecting {}", root.display()), e))?;
        if !ok {
            return Err(failure(
                Code::MigrateStepFailed,
                format!(
                    "{} isn't writable by this user, who needs write permission on the \
                     folder to move it",
                    root.display()
                ),
            )
            .with_hint("give this user write permission (chmod), then run it again"));
        }
    }
    Ok(())
}

/// The graph folder must be exactly the base before it's copied: nothing
/// under it that `git status` sees (staged, unstaged or untracked), and
/// every file the plan changes still as the plan read it.
fn unchanged_since_base(
    top: &Path,
    rel_prefix: &str,
    graph_dir: &Path,
    changes: &[&FileChange],
) -> Result<(), GraphError> {
    let mut changed = gitops::dirty_under(top, Some(rel_prefix)).map_err(git_error)?;
    for c in changes {
        let now = file_digest(&graph_dir.join(&c.path[rel_prefix.len()..]))
            .map_err(|e| step_failed("reading .mdkg", e))?;
        // An empty `before`: a file the plan makes, which isn't there yet.
        if now.as_deref() != Some(c.before.as_str()).filter(|b| !b.is_empty()) {
            changed.push(c.path.clone());
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    changed.sort();
    changed.dedup();
    let shown: Vec<&str> = changed.iter().take(5).map(String::as_str).collect();
    Err(failure(
        Code::MigrateDirty,
        format!(
            "the graph folder changed since the migration started: {}",
            shown.join(", ")
        ),
    )
    .with_hint("commit or undo that change, then plan again, or roll back"))
}

/// Whether a rollback swaps the backup copy in, refusing one that would
/// discard work (`--force` skips the refusal). Judged from the world on
/// every run, a resumed one too:
/// - the graph is exactly the base's files: nothing to swap;
/// - it's exactly the migration commit's: swap the copy in;
/// - otherwise it was edited. If the new graph is in place (its marker is,
///   or HEAD names the commit), that's work done since the migration:
///   refused. Else the swap never happened, and the live graph, edits and
///   all, stays.
fn restore_needed(
    top: &Path,
    journal: &Journal,
    f: &Folder,
    force: bool,
) -> Result<bool, GraphError> {
    let mark = marker(&journal.plan);
    let is = |commit: &str| -> Result<Vec<String>, GraphError> {
        tree_mismatches(top, commit, &f.rel_prefix, &f.graph_dir, &mark)
    };
    if is(&journal.base)?.is_empty() {
        return Ok(false);
    }
    let Some(commit) = journal.commit.as_deref() else {
        if swapped(f, &journal.plan) {
            return Err(failure(
                Code::MigrateStepFailed,
                "the migrated graph is in place, but the migration journal is missing its commit",
            ));
        }
        return Ok(false);
    };
    let wrong = is(commit)?;
    if wrong.is_empty() {
        return Ok(true);
    }
    let head = gitops::head(top).map_err(git_error)?;
    if !(swapped(f, &journal.plan) || head == commit) {
        return Ok(false);
    }
    if force {
        return Ok(true);
    }
    let shown: Vec<&str> = wrong.iter().take(5).map(String::as_str).collect();
    Err(failure(
        Code::MigrateDirty,
        format!(
            "the migrated graph changed since the migration: {}; rolling back would discard it",
            shown.join(", ")
        ),
    )
    .with_hint("commit or undo it first, or pass --force to roll back anyway"))
}

/// An `archive/` folder's listing, `None` when there's none. A link or a
/// file in its place is refused, never followed ([`inventory`]).
fn archive_listing(dir: &Path) -> Result<Option<String>, GraphError> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => inventory(dir)
            .map(Some)
            .map_err(|e| step_failed("reading the archive folder", e)),
    }
}

/// Refuses, `--force` too, to swap a folder's backup in over an `archive/`
/// that isn't exactly the backup's: an archive's ignored payload (its
/// `source/` copy, which `.gitignore` keeps out of git) added, removed or
/// edited since the migration would be lost with the swap, and git holds no
/// copy of it. Returns the verified backup archive listing.
fn archives_kept(f: &Folder, copy: &Path) -> Result<Option<String>, GraphError> {
    // A missing copy is refused where it's used.
    if !copy.exists() {
        return Ok(None);
    }
    let live = archive_listing(&f.graph_dir.join("archive"))?;
    let expected = archive_listing(&copy.join("archive"))?;
    if live == expected {
        return Ok(expected);
    }
    Err(failure(
        Code::MigrateDirty,
        format!(
            "{}archive/ changed since the migration (ignored archive payloads count); \
             rolling back would discard it",
            f.rel_prefix
        ),
    )
    .with_hint(
        "move the added or edited files out of the archive folder (or put back what was \
         removed), then roll back again; --force doesn't override this",
    ))
}

/// After the swap, the old folder (now at the staging path) must be exactly
/// as it was listed before: a write, an addition or a removal that raced
/// the swap would otherwise be lost with it. If anything changed, the swap
/// is undone and the migration stops.
fn raced(f: &Folder) -> Result<(), GraphError> {
    let Some(before) = &f.inventory else {
        return Err(failure(
            Code::MigrateStepFailed,
            "the journal has no listing of the old .mdkg to check the swap against",
        ));
    };
    if !f.staging.exists() {
        // Tidied up already (a stage later than this one).
        return Ok(());
    }
    // An entry the listing can't read (a FIFO, a socket, one that vanished)
    // counts as a change: the swap is undone before the error.
    let after = match inventory(&f.staging) {
        Ok(after) => after,
        Err(e) => {
            exchange(&f.graph_dir, &f.staging)
                .map_err(|e| step_failed("swapping .mdkg back after an unreadable entry", e))?;
            return Err(failure(
                Code::MigrateStepFailed,
                format!("reading the old .mdkg: {e}"),
            )
            .with_hint("remove that entry from .mdkg, then run the same --apply again"));
        }
    };
    if after == *before {
        return Ok(());
    }
    exchange(&f.graph_dir, &f.staging)
        .map_err(|e| step_failed("swapping .mdkg back after a racing write", e))?;
    Err(failure(
        Code::MigrateDirty,
        ".mdkg changed while the migration ran (one writer per worktree)",
    )
    .with_hint("commit or undo that change, then run the same --apply again"))
}

/// Refuses when git's index holds anything but the base's tree or the
/// migration commit's: staged work (perhaps only in the index) that
/// resetting the index would discard.
fn index_is_ours(top: &Path, journal: &Journal) -> Result<(), GraphError> {
    if gitops::unmerged(top).map_err(git_error)? {
        return Err(failure(
            Code::MigrateDirty,
            "git's index has unmerged entries (a conflict someone is resolving)",
        )
        .with_hint("resolve or abort that conflict, then run the command again"));
    }
    let index = gitops::index_tree(top).map_err(git_error)?;
    let mut ours = vec![gitops::tree_of(top, &journal.base).map_err(git_error)?];
    if let Some(commit) = &journal.commit {
        ours.push(gitops::tree_of(top, commit).map_err(git_error)?);
    }
    if ours.contains(&index) {
        return Ok(());
    }
    Err(failure(
        Code::MigrateDirty,
        "git's index holds staged changes that are neither the base's nor the migration's",
    )
    .with_hint("commit or unstage them (git restore --staged), then run the command again"))
}

/// The paths where `dir` (standing for `rel_prefix`) and `commit`'s tree
/// disagree, judged from the files on disk, not git's index: a file the
/// commit has that's missing or different, or a file it doesn't have
/// (staged or not). Ignored files and the swap marker don't count.
pub(super) fn tree_mismatches(
    top: &Path,
    commit: &str,
    rel_prefix: &str,
    dir: &Path,
    marker: &str,
) -> Result<Vec<String>, GraphError> {
    let entries = gitops::ls_tree(top, commit).map_err(git_error)?;
    let wanted: BTreeMap<String, &gitops::Entry> = entries
        .iter()
        .filter(|(p, e)| e.kind == "blob" && p.starts_with(rel_prefix))
        .map(|(p, e)| (p.clone(), e))
        .collect();
    let present: Vec<String> = files_in(dir)
        .map_err(|e| step_failed("reading .mdkg", e))?
        .into_iter()
        .filter(|rel| rel != marker)
        .map(|rel| format!("{rel_prefix}{rel}"))
        .collect();
    let ignored = gitops::ignored(top, &present).map_err(git_error)?;
    let present: Vec<String> = present
        .into_iter()
        // An ignored path the tree tracks is still compared.
        .filter(|p| !ignored.contains(p) || wanted.contains_key(p))
        .collect();
    let mut wrong: Vec<String> = wanted
        .keys()
        .filter(|p| !present.contains(p))
        .cloned()
        .collect();
    let mut known = Vec::new();
    for p in present {
        match wanted.get(&p) {
            Some(e) => known.push((p, e.oid.clone(), e.mode.clone())),
            None => wrong.push(p),
        }
    }
    let paths: Vec<String> = known
        .iter()
        .map(|(p, _, _)| {
            dir.join(&p[rel_prefix.len()..])
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let oids = gitops::hash_paths(top, &paths).map_err(git_error)?;
    let check_mode = gitops::file_mode(top).map_err(git_error)?;
    for (((p, want_oid, want_mode), oid), disk_path) in known.into_iter().zip(oids).zip(&paths) {
        if want_oid != oid || !disk_mode_matches(Path::new(disk_path), &want_mode, check_mode)? {
            wrong.push(p);
        }
    }
    wrong.sort();
    Ok(wrong)
}

#[cfg(unix)]
fn disk_mode_matches(path: &Path, git_mode: &str, check_mode: bool) -> Result<bool, GraphError> {
    use std::os::unix::fs::PermissionsExt as _;

    let meta = fs::symlink_metadata(path).map_err(|e| step_failed("reading .mdkg", e))?;
    if !meta.is_file() {
        return Ok(false);
    }
    if !check_mode {
        return Ok(matches!(git_mode, "100644" | "100755"));
    }
    let exec = meta.permissions().mode() & 0o100 != 0;
    Ok(match git_mode {
        "100755" => exec,
        "100644" => !exec,
        _ => false,
    })
}

#[cfg(not(unix))]
fn disk_mode_matches(path: &Path, git_mode: &str, _check_mode: bool) -> Result<bool, GraphError> {
    let meta = fs::symlink_metadata(path).map_err(|e| step_failed("reading .mdkg", e))?;
    Ok(meta.is_file() && matches!(git_mode, "100644" | "100755"))
}

/// Every file under `dir` (links count as files), by path relative to it.
fn files_in(dir: &Path) -> io::Result<Vec<String>> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                walk(base, &path, out)?;
            } else {
                out.push(
                    path.strip_prefix(base)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    out.sort();
    Ok(out)
}

/// Tags the base `mdkg-pre-0.7`, or `mdkg-pre-0.7-<base>` when another
/// migration of this repository holds that name. Returns the tag and
/// whether this call created it.
fn take_tag(top: &Path, base: &str) -> Result<(String, bool), GraphError> {
    let exists = |name: &str| mdkg_coord_sqlite::git::has_ref(top, &format!("refs/tags/{name}"));
    for name in [
        TAG.to_string(),
        format!("{TAG}-{}", &base[..base.len().min(12)]),
    ] {
        let existed = exists(&name);
        if gitops::tag(top, &name, base).map_err(git_error)? {
            return Ok((name, !existed));
        }
    }
    Err(failure(
        Code::MigrateStepFailed,
        "the tags mdkg-pre-0.7 and its per-commit form both name other commits",
    ))
}

fn commit_message(plan: &Plan, rewrite_refs: bool) -> String {
    let stays = plan.nodes.iter().filter(|n| n.id.is_some()).count();
    let left = plan.nodes.iter().filter(|n| n.record.is_some()).count();
    let history = match plan.history {
        super::plan::History::Git => {
            "the work history stays in git (checkpoints and finished tests stay nodes)".to_string()
        }
        super::plan::History::Store => format!(
            "{left} checkpoints and finished tests become log records; {} records in all",
            plan.records.len()
        ),
    };
    let mut m = format!(
        "mdkg: migrate the graph to format 0.7 (plan {})\n\n\
         {stays} nodes get UUIDv7 ids with their legacy_id; {history}. Rollback: \
         `mdkg migrate --rollback`.\n",
        plan.hash(),
    );
    if rewrite_refs && !plan.patch.is_empty() {
        m.push_str(&format!(
            "\nAlso rewrites ids and 0.6.0 commands in {} instruction file(s) (--rewrite-refs).\n",
            plan.patch.len()
        ));
    }
    m
}

fn swap_back_folders(
    top: &Path,
    journal: &Journal,
    folders: &[Folder],
    needed: &[bool],
    wanted_invs: &[Option<String>],
    wanted_archives: &[Option<String>],
) -> Result<(), GraphError> {
    let mut swapped_back = Vec::new();
    for (i, f) in folders.iter().enumerate().filter(|(i, _)| needed[*i]) {
        let copy = journal.copy_of(i);
        let wanted = wanted_invs[i].as_deref().ok_or_else(|| {
            failure(
                Code::MigrateStepFailed,
                format!("the backup copy {} was not verified", copy.display()),
            )
        })?;
        // Reused only with the backup's contents and folder modes both. A
        // stage this user can't read or list (its owner took the
        // permission away) isn't reusable either: it's rebuilt, the old one
        // removed whatever its folders' modes. With the same inventory the
        // stage's folders are the backup's, so its listing names the
        // folders whose modes are compared.
        let staged = fs::symlink_metadata(&f.staging).is_ok_and(|m| m.is_dir())
            && inventory_and_folders(&f.staging).is_ok_and(|(inv, dirs)| {
                inv == wanted && modes_match(&copy, &f.staging, &dirs).unwrap_or(false)
            });
        if !staged {
            publish_copy(&copy, top, &f.staging, |_| Ok(()))
                .map_err(|e| copy_failed("restoring .mdkg", e))?;
            if inventory(&f.staging).map_err(|e| step_failed("reading the staging folder", e))?
                != wanted
            {
                return Err(failure(
                    Code::MigrateStepFailed,
                    format!(
                        "the restored staging copy {} changed before swap",
                        f.staging.display()
                    ),
                ));
            }
        }
        exchange(&f.graph_dir, &f.staging).map_err(|e| step_failed("swapping .mdkg back", e))?;
        swapped_back.push(i);
        // Re-verify the displaced archive before `remove_staging` can delete it:
        // a concurrent edit or read error reverses every swap so nothing is lost.
        let displaced_ok = match archive_listing(&f.staging.join("archive")) {
            Ok(actual) if actual == wanted_archives[i] => Ok(()),
            Ok(_) => Err(failure(
                Code::MigrateDirty,
                format!(
                    "{}archive/ changed during rollback (ignored archive payloads count); \
                     restored the live graph so nothing was lost",
                    f.rel_prefix
                ),
            )
            .with_hint(
                "move the added or edited files out of the archive folder (or put back what was \
                 removed), then roll back again; --force doesn't override this",
            )),
            Err(e) => Err(e),
        };
        if let Err(err) = displaced_ok {
            for k in swapped_back.into_iter().rev() {
                exchange(&folders[k].graph_dir, &folders[k].staging)
                    .map_err(|e| step_failed("restoring live .mdkg after archive race", e))?;
            }
            return Err(err);
        }
    }
    Ok(())
}

/// Rolls a migration back, from any stage: the old `.mdkg` back in place,
/// HEAD back to the base, the patch undone, the store restored.
pub fn roll_back(
    ctx: &mut Ctx<'_>,
    folder_root: &Path,
    journal: &mut Journal,
    force: bool,
) -> Result<(), GraphError> {
    let top = ctx.repo.top.clone();
    let plan = ctx.plan;
    if journal.stage == Stage::RolledBack {
        return Err(GraphError::conflict(
            Code::MigrateNotMigrated,
            "this migration was already rolled back",
        ));
    }
    super::verify::verify_journal_paths(&top, folder_root, &ctx.store, plan, journal)?;
    super::verify::verify_rollback_journal(&top, plan, journal)?;
    // Every live root and every backup root there is must be ours to move:
    // refused before anything is read or changed (checked before the lock
    // too, and again here under it).
    roots_writable(rollback_roots(journal).iter().map(PathBuf::as_path))?;
    // Never once another branch has the migration commit, on every run (a
    // resumed one too), before the store is read: refused, it changes
    // nothing.
    published(&top, journal.commit.as_deref())?;
    // The store first, on every run (a resumed one too): refused, it
    // changes nothing.
    let restore_to = store_restore(
        &ctx.store,
        journal.snapshot.as_deref(),
        &journal.plan,
        force,
    )?;
    // A rejected graph a stopped swap-back left at a staging path is kept
    // before the rollback clears those paths.
    keep_rejected(&top, folder_root, journal, ctx.faults)?;
    if journal.stage != Stage::RollingBack {
        // A finished migration's worktree must be as it left it.
        if journal.stage == Stage::Done {
            let dirty = gitops::dirty(&top).map_err(git_error)?;
            if !dirty.is_empty() {
                return Err(failure(
                    Code::MigrateDirty,
                    format!("the worktree has changes: {}", dirty.join(", ")),
                )
                .with_hint("commit or undo them first"));
            }
        }
        let head = gitops::head(&top).map_err(git_error)?;
        if head != journal.base && Some(&head) != journal.commit.as_ref() {
            return Err(moved_on(&head));
        }
        // Checked before RollingBack is saved, so a refusal leaves the run
        // where it was (an apply can still finish it).
        if !force {
            index_is_ours(&top, journal)?;
        }
    } else if !force {
        index_is_ours(&top, journal)?;
    }
    // The old folder back in place, only where the new one was swapped in,
    // and never over work done since (decided afresh on every run). Every
    // backup copy is verified against the recorded pre-swap inventory and
    // base commit tree before `RollingBack` is saved or any folder swaps.
    let folders = journal.folders();
    let mut needed = Vec::new();
    let mut wanted_invs = Vec::new();
    let mut wanted_archives = Vec::new();
    for (i, f) in folders.iter().enumerate() {
        let need = restore_needed(&top, journal, f, force)?;
        let (wanted, archive) = if need {
            let copy = journal.copy_of(i);
            let inv = super::verify::verify_rollback_backup(&top, journal, f, &copy)?;
            let expected_archive = archives_kept(f, &copy)?;
            (Some(inv), expected_archive)
        } else {
            (None, None)
        };
        needed.push(need);
        wanted_invs.push(wanted);
        wanted_archives.push(archive);
    }
    if journal.stage != Stage::RollingBack {
        journal.stage = Stage::RollingBack;
        journal.save(folder_root)?;
        (ctx.after_stage)(Stage::RollingBack)?;
    }
    swap_back_folders(
        &top,
        journal,
        &folders,
        &needed,
        &wanted_invs,
        &wanted_archives,
    )?;
    // The patch undone (its files inside the graph folders came back with them).
    for c in plan.patch.iter().filter(|c| !inside(&c.path, &folders)) {
        let path = top.join(&c.path);
        let now = file_digest(&path).map_err(|e| step_failed("reading a patched file", e))?;
        if now == c.after && now.as_ref() != Some(&c.before) {
            let old = run_git(
                &top,
                &["show", &format!("{}:{}", journal.base, c.path)],
                None,
            )
            .map_err(git_error)?;
            if let Some(after) = &c.after {
                replace_if(&path, &old, after, ctx.faults)?;
            }
        }
    }
    // HEAD back.
    let head = gitops::head(&top).map_err(git_error)?;
    if let Some(commit) = journal.commit.as_deref()
        && head == commit
    {
        gitops::move_head(&top, &journal.base, commit, "mdkg migrate --rollback")
            .map_err(git_error)?;
    }
    if let Some(commit) = journal.commit.as_deref() {
        gitops::reset_index(&top, commit, &journal.base).map_err(git_error)?;
    }
    // The store as it was, if the import reached it. Under the store's
    // exclusive lock, the store's restore_if_head checks the log still ends
    // at the import's last record, so a write that landed since the check
    // above is refused, not lost (--force restores anyway).
    if let (Some(head), Some(snapshot)) = (&restore_to, &journal.snapshot) {
        // A branch that took the commit while the rollback ran keeps the
        // store as the migration left it.
        published(&top, journal.commit.as_deref())?;
        // The test hook: debug builds have another writer append to the
        // store here, between the check and the restore.
        if cfg!(debug_assertions) && ctx.faults.race_store {
            ctx.repo
                .store_with_ttl(ctx.lease_ttl_ms)?
                .import_records("race-test", &[])
                .map_err(|e| step_failed("the test hook", e))?;
        }
        let restored = if head.is_empty() {
            mdkg_coord_sqlite::restore(&ctx.store, snapshot)
        } else {
            mdkg_coord_sqlite::restore_if_head(&ctx.store, snapshot, head)
        };
        restored.map_err(|e| match e {
            mdkg_coord_sqlite::StoreError::Restore(why) if why.contains("head") => {
                GraphError::conflict(
                    Code::MigrateStoreChanged,
                    format!("the coordinator store changed during the rollback: {why}"),
                )
                .with_hint(
                    "run --rollback again to see what changed, or stop every agent and pass --force",
                )
            }
            other => step_failed("restoring the coordinator store", other),
        })?;
    }
    remove_staging(&top, journal)?;
    journal.stage = Stage::RolledBack;
    journal.save(folder_root)?;
    (ctx.after_stage)(Stage::RolledBack)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-migrate-apply-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        fs::create_dir_all(&dir).expect("temp");
        dir
    }

    fn journal(graph_dir: PathBuf, staging: PathBuf, inventory: Option<String>) -> Journal {
        Journal {
            plan: "sha256:00".into(),
            base: "b".into(),
            commit: None,
            graph_dir,
            rel_prefix: ".mdkg/".into(),
            staging,
            folder: PathBuf::new(),
            snapshot: None,
            tag: None,
            tag_created: false,
            rewrite_refs: false,
            inventory,
            extra: Vec::new(),
            rejecting: false,
            kept: Vec::new(),
            stage: Stage::Built,
        }
    }

    #[test]
    fn an_archive_listing_refuses_a_link_or_a_file_without_following_it() {
        let dir = temp("archive-link");
        fs::create_dir_all(dir.join("elsewhere")).expect("elsewhere");
        fs::write(dir.join("elsewhere/a.md"), "a").expect("a");
        assert_eq!(archive_listing(&dir.join("archive")).expect("none"), None);
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("archive")).expect("link");
        let e = archive_listing(&dir.join("archive")).expect_err("a link");
        assert!(e.diagnostic.message.contains("isn't a folder"), "{e:?}");
        fs::remove_file(dir.join("archive")).expect("unlink");
        fs::write(dir.join("archive"), "f").expect("file");
        let e = archive_listing(&dir.join("archive")).expect_err("a file");
        assert!(e.diagnostic.message.contains("isn't a folder"), "{e:?}");
        fs::remove_file(dir.join("archive")).expect("rm");
        fs::rename(dir.join("elsewhere"), dir.join("archive")).expect("folder");
        assert!(
            archive_listing(&dir.join("archive"))
                .expect("listed")
                .is_some()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_racing_the_swap_swaps_back() {
        let dir = temp("race");
        let (graph, staging) = (dir.join(".mdkg"), dir.join(".mdkg.migrate-x"));
        fs::create_dir_all(graph.join("work")).expect("graph");
        fs::write(graph.join("work/task-1.md"), "old").expect("old");
        fs::create_dir_all(&staging).expect("staging");
        fs::write(staging.join("new.md"), "new").expect("new");
        let before = inventory(&graph).expect("inventory");
        exchange(&graph, &staging).expect("swap");
        // Unchanged: fine.
        let j = journal(graph.clone(), staging.clone(), Some(before.clone()));
        assert!(raced(&j.folders()[0]).is_ok());
        // A new file written into the old folder after the listing.
        fs::write(staging.join("work/task-3.md"), "racing").expect("race");
        let e = raced(&j.folders()[0]).expect_err("raced");
        assert_eq!(e.code(), Code::MigrateDirty);
        // Swapped back: the racing write is in the live folder again.
        assert!(graph.join("work/task-3.md").exists());
        assert!(staging.join("new.md").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unreadable_entry_after_the_swap_swaps_back() {
        use crate::migration_fs::hooks::{mkfifo, within_deadline};
        use std::os::unix::fs::FileTypeExt as _;
        let dir = temp("fifo-race");
        let (graph, staging) = (dir.join(".mdkg"), dir.join(".mdkg.migrate-x"));
        fs::create_dir_all(graph.join("work")).expect("graph");
        fs::write(graph.join("work/task-1.md"), "old").expect("old");
        fs::create_dir_all(&staging).expect("staging");
        fs::write(staging.join("new.md"), "new").expect("new");
        let before = inventory(&graph).expect("inventory");
        // A FIFO with no writer, added after the copy and before the swap.
        mkfifo(&graph.join("work/pipe"));
        exchange(&graph, &staging).expect("swap");
        let j = journal(graph.clone(), staging.clone(), Some(before));
        let f = j.folders()[0].clone();
        let e =
            within_deadline(&[staging.join("work/pipe")], move || raced(&f)).expect_err("raced");
        assert_eq!(e.code(), Code::MigrateStepFailed);
        assert!(e.diagnostic.message.contains("work/pipe"), "{e:?}");
        // Swapped back: the live folder is the original again, FIFO and all.
        assert_eq!(
            fs::read_to_string(graph.join("work/task-1.md")).expect("old"),
            "old"
        );
        assert!(
            fs::symlink_metadata(graph.join("work/pipe"))
                .expect("pipe")
                .file_type()
                .is_fifo(),
            "the FIFO is back in the live folder"
        );
        assert!(!graph.join("new.md").exists());
        assert!(staging.join("new.md").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Sets `path`'s permission bits.
    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    }

    /// `path`'s permission bits.
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::symlink_metadata(path)
            .expect("mode")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn a_reusable_rollback_stage_with_other_modes_is_rebuilt() {
        let dir = temp("restage");
        let (graph, staging) = (dir.join(".mdkg"), dir.join(".mdkg.migrate-x/.mdkg"));
        let mut j = journal(graph.clone(), staging.clone(), None);
        j.folder = dir.join("m");
        // The verified backup: a 0700 root and a 0750 folder.
        let copy = j.copy_of(0);
        fs::create_dir_all(copy.join("work")).expect("backup");
        fs::write(copy.join("work/task-1.md"), "old").expect("old");
        chmod(&copy.join("work"), 0o750);
        chmod(&copy, 0o700);
        let wanted = inventory(&copy).expect("inventory");
        // The live (migrated) graph.
        fs::create_dir_all(graph.join("work")).expect("graph");
        fs::write(graph.join("work/task-1.md"), "new").expect("new");
        // A stage with the backup's contents, left by a stopped rollback,
        // then widened to 0755.
        copy_tree(&copy, &dir, &staging).expect("stage");
        chmod(&staging.join("work"), 0o755);
        chmod(&staging, 0o755);
        assert_eq!(
            inventory(&staging).expect("stage"),
            wanted,
            "contents match"
        );
        let folders = j.folders();
        swap_back_folders(&dir, &j, &folders, &[true], &[Some(wanted)], &[None])
            .expect("swap back");
        assert_eq!(
            fs::read_to_string(graph.join("work/task-1.md")).expect("restored"),
            "old"
        );
        assert_eq!(mode(&graph), 0o700, "rebuilt with the backup's modes");
        assert_eq!(mode(&graph.join("work")), 0o750);
        remove_owned_tree(&std::env::temp_dir(), &dir).expect("cleanup");
    }

    #[test]
    fn a_rollback_stage_this_user_cant_read_is_rebuilt() {
        let dir = temp("restage-unreadable");
        let (graph, staging) = (dir.join(".mdkg"), dir.join(".mdkg.migrate-x/.mdkg"));
        let mut j = journal(graph.clone(), staging.clone(), None);
        j.folder = dir.join("m");
        let copy = j.copy_of(0);
        fs::create_dir_all(copy.join("work/deep")).expect("backup");
        fs::write(copy.join("work/task-1.md"), "old").expect("old");
        fs::write(copy.join("work/deep/x.md"), "x").expect("x");
        chmod(&copy.join("work"), 0o750);
        chmod(&copy, 0o700);
        let wanted = inventory(&copy).expect("inventory");
        fs::create_dir_all(graph.join("work")).expect("graph");
        fs::write(graph.join("work/task-1.md"), "new").expect("new");
        let folders = j.folders();
        // A stage left by a stopped rollback whose owner then took read
        // permission away: the root unlistable, a folder in it unreadable.
        for (deep, root) in [(0o000, 0o300), (0o300, 0o000)] {
            copy_tree(&copy, &dir, &staging).expect("stage");
            chmod(&staging.join("work/deep"), deep);
            chmod(&staging, root);
            swap_back_folders(
                &dir,
                &j,
                &folders,
                &[true],
                &[Some(wanted.clone())],
                &[None],
            )
            .expect("rebuilt and swapped back");
            assert_eq!(
                fs::read_to_string(graph.join("work/task-1.md")).expect("restored"),
                "old"
            );
            assert_eq!(inventory(&graph).expect("live"), wanted);
            assert_eq!(mode(&graph), 0o700, "the backup's modes");
            assert_eq!(mode(&graph.join("work")), 0o750);
            // The migrated graph back in place for the next case; its
            // stage is replaced by the next copy.
            exchange(&graph, &staging).expect("migrated graph back");
        }
        remove_owned_tree(&std::env::temp_dir(), &dir).expect("cleanup");
    }

    #[test]
    fn keeping_a_rejected_graph_across_filesystems_removes_its_read_only_folders() {
        let dir = temp("keep-copy");
        let (from, to) = (dir.join("staging/.mdkg"), dir.join("m/kept-1"));
        fs::create_dir_all(from.join("work/ro")).expect("rejected");
        fs::write(from.join("work/ro/task-1.md"), "kept").expect("task");
        chmod(&from.join("work/ro"), 0o500);
        chmod(&from.join("work"), 0o750);
        // The rename fails as it does across filesystems: copied, then the
        // original removed, read-only folder and all.
        move_dir_with(&dir, &from, &dir, &to, |_, _| {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        })
        .expect("move");
        assert!(fs::symlink_metadata(&from).is_err(), "the original is gone");
        assert_eq!(
            fs::read_to_string(to.join("work/ro/task-1.md")).expect("kept"),
            "kept"
        );
        assert_eq!(mode(&to.join("work/ro")), 0o500);
        assert_eq!(mode(&to.join("work")), 0o750);
        remove_owned_tree(&std::env::temp_dir(), &dir).expect("cleanup");
    }

    #[test]
    fn a_root_this_user_cant_write_is_refused_by_name() {
        let dir = temp("roots");
        let ok = dir.join("ok");
        let ro = dir.join("ro");
        fs::create_dir_all(&ok).expect("ok");
        fs::create_dir_all(&ro).expect("ro");
        chmod(&ro, 0o500);
        roots_writable([ok.as_path()]).expect("writable");
        let e = roots_writable([ok.as_path(), ro.as_path()]).expect_err("0500");
        assert_eq!(e.code(), Code::MigrateStepFailed);
        assert!(
            e.diagnostic.message.contains(&ro.display().to_string()),
            "{e:?}"
        );
        assert!(e.diagnostic.message.contains("write permission"), "{e:?}");
        remove_owned_tree(&std::env::temp_dir(), &dir).expect("cleanup");
    }

    #[test]
    fn listings_see_content_permissions_and_links() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("inventory");
        fs::write(dir.join("a"), "x").expect("a");
        let one = inventory(&dir).expect("one");
        fs::set_permissions(dir.join("a"), fs::Permissions::from_mode(0o755)).expect("chmod");
        let two = inventory(&dir).expect("two");
        assert_ne!(one, two);
        std::os::unix::fs::symlink("a", dir.join("l")).expect("link");
        assert_ne!(inventory(&dir).expect("three"), two);
        assert_eq!(links_in(&dir).expect("links"), ["l"]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn atomic_writes_keep_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("perm");
        let f = dir.join("s.sh");
        fs::write(&f, "a").expect("write");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o751)).expect("chmod");
        write_atomic(&f, b"b").expect("atomic");
        assert_eq!(fs::read(&f).expect("read"), b"b");
        assert_eq!(
            fs::metadata(&f).expect("meta").permissions().mode() & 0o777,
            0o751
        );
        fs::remove_dir_all(&dir).ok();
    }
}
