//! Crash recovery for writes in the shared graph checkout.
//!
//! A tracked file left changed in the graph checkout freezes every graph
//! writer of the repository ([`super::ensure_graph_writable`]). A writer
//! there commits what it writes in the same command, under the graph
//! writer's lock, and puts the old bytes back when the commit fails; only
//! a crash between its rename and its commit can leave the file changed.
//!
//! So before its first rename, such a writer records a journal (each
//! path, with the git blob ids of its bytes before and after the write,
//! and the HEAD it started from) in the common git folder, and removes it once
//! the command ends. A journal left behind is a writer that crashed. The
//! freeze gate reads it only when the checkout is frozen: under the graph
//! writer's lock, when the checkout's only damage is tracked changes, every
//! changed path is a journaled one, HEAD hasn't moved, and each journaled
//! path holds, in the folder and in the index, either its old bytes or the
//! crashed writer's new ones, the paths go back to HEAD and the journal
//! goes. Anything else (another
//! change, a moved HEAD, Git's index lock, a journal that can't be read)
//! keeps the freeze and its repair guidance, journal and all.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use mdkg_git as git;

use super::{
    RepairStatus, TRACKED_STATE, graph_lock_file, holds_graph_writer, is_graph_checkout,
    try_graph_lock,
};
use crate::RunError;

/// The journal's name in `<common>/mdkg`.
const NAME: &str = "graph-write.journal";
/// The most a journal may hold; one is a few hundred bytes a file.
const CAP: u64 = 1 << 20;

#[derive(serde::Serialize, serde::Deserialize)]
struct Journal {
    /// The HEAD commit the writer started from.
    head: String,
    entries: Vec<Entry>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Entry {
    /// Relative to the graph checkout's top, `/`-separated.
    path: String,
    /// The git blob id of the bytes before the write; `None` when the file
    /// was absent.
    old: Option<String>,
    /// The git blob id of the bytes after it; `None` when the write
    /// removes the file.
    new: Option<String>,
}

/// One file a graph checkout write changes: its path (absolute, or
/// relative to the current folder as the writer names it) and its bytes
/// before and after (`None` for absent).
#[derive(Debug, Clone, Copy)]
pub struct Change<'a> {
    pub path: &'a Path,
    pub old: Option<&'a [u8]>,
    pub new: Option<&'a [u8]>,
}

/// A journal recorded for a write in progress, removed when this drops:
/// the command ended, committing the write or putting the old bytes back.
/// Only a crash leaves it.
#[must_use = "keep the journal until the write is committed or put back"]
#[derive(Debug)]
pub struct WriteJournal {
    file: PathBuf,
}

impl Drop for WriteJournal {
    fn drop(&mut self) {
        fs::remove_file(&self.file).ok();
    }
}

/// The git blob id of `bytes` in the hash of the repository whose commit
/// `head` is; `Some(None)` for absent bytes, `None` for an unknown hash.
fn blob(bytes: Option<&[u8]>, head: &str) -> Option<Option<String>> {
    match bytes {
        None => Some(None),
        Some(b) => mdkg_git::blob_id(b, head).map(Some),
    }
}

fn file(common: &Path) -> PathBuf {
    common.join("mdkg").join(NAME)
}

/// Records the journal for a write in the graph checkout `root` about to
/// make `changes`, before its first rename; `None` (and nothing written)
/// when `root` isn't the graph checkout. The caller holds the graph
/// writer's lock, as every dispatched graph write does there.
pub fn begin(root: &Path, changes: &[Change<'_>]) -> Result<Option<WriteJournal>, RunError> {
    if changes.is_empty() || !is_graph_checkout(root)? {
        return Ok(None);
    }
    let checkout =
        git::check_worktree(root).map_err(|e| RunError::io("can't inspect graph checkout", e))?;
    let top = fs::canonicalize(&checkout.top)
        .map_err(|e| RunError::io("can't inspect graph checkout", e))?;
    let head = mdkg_git::rev_verify(&top, "HEAD^{commit}")
        .map_err(|e| RunError::io("can't read the graph checkout's HEAD", e))?
        .ok_or_else(|| RunError::failure("io.write_failed", "the graph checkout has no HEAD"))?;
    let mut entries = Vec::with_capacity(changes.len());
    for change in changes {
        // A hash git's ids can't be computed in: no journal, and the write
        // goes on as before it had one.
        let (Some(old), Some(new)) = (blob(change.old, &head), blob(change.new, &head)) else {
            return Ok(None);
        };
        entries.push(Entry {
            path: relative(&top, change.path)?,
            old,
            new,
        });
    }
    let bytes = serde_json::to_vec(&Journal { head, entries })
        .map_err(|e| RunError::failure("io.write_failed", format!("can't write journal: {e}")))?;
    let folder = checkout.common.join("mdkg");
    fs::create_dir_all(&folder).map_err(|e| RunError::io("can't create journal folder", e))?;
    let target = file(&checkout.common);
    let tmp = folder.join(format!(".{NAME}.{}.tmp", mdkg_format::Uuid7::now()));
    let written = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, &target)?;
        mdkg_format::fs::sync_dir(&folder)
    })();
    if let Err(e) = written {
        fs::remove_file(&tmp).ok();
        return Err(RunError::io("can't write the graph write journal", e));
    }
    Ok(Some(WriteJournal { file: target }))
}

/// `path` relative to the checkout's (canonical) top, `/`-separated. Its
/// nearest folder that exists is resolved, so a writer naming it through
/// another spelling of the graph root still lands on the path `git` lists,
/// and a file whose folder the write will create (a new skill's) still has
/// one.
fn relative(top: &Path, path: &Path) -> Result<String, RunError> {
    let outside = || {
        RunError::failure(
            "io.write_failed",
            format!(
                "{} isn't in the graph checkout {}",
                path.display(),
                top.display()
            ),
        )
    };
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| RunError::io("can't resolve a journaled path", e))?
            .join(path)
    };
    // The folders below the nearest one that exists, kept as named.
    let mut rest = Vec::new();
    let mut existing = path.as_path();
    loop {
        if !matches!(
            existing.components().next_back(),
            Some(std::path::Component::Normal(_))
        ) {
            return Err(outside());
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            return Err(outside());
        };
        rest.push(name);
        existing = parent;
        match fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(RunError::io("can't resolve a journaled path", e)),
        }
    }
    let mut rel = fs::canonicalize(existing)
        .map_err(|e| RunError::io("can't resolve a journaled path", e))?;
    rel.extend(rest.iter().rev());
    let rel = rel.strip_prefix(top).map_err(|_| outside())?;
    rel.to_str()
        .map(str::to_owned)
        .ok_or_else(|| RunError::failure("io.write_failed", "a journaled path isn't UTF-8"))
}

/// The freeze gate's repair: `true` when the graph checkout `root`, frozen
/// as `status` says, was a crashed writer's and is now put back, so the
/// caller goes on; `false` keeps the freeze. Looks for a journal only when
/// tracked changes are all of the freeze (one file check), and repairs
/// only under the graph writer's lock: this thread's guard, or taken here
/// without waiting (a writer holding it is alive, and its changes are its
/// own to commit).
pub(super) fn recover(root: &Path, status: &RepairStatus) -> Result<bool, RunError> {
    if status.states.iter().any(|s| s != TRACKED_STATE) {
        return Ok(false);
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    let journal = file(&common);
    if fs::symlink_metadata(&journal).is_err() {
        return Ok(false);
    }
    let lock = graph_lock_file(&common)?;
    let meta = lock
        .metadata()
        .map_err(|e| RunError::io("can't read graph lock", e))?;
    if !holds_graph_writer(&meta) && !try_graph_lock(&lock)? {
        return Ok(false);
    }
    // Looked at again under the lock: a writer may have finished.
    let Some(status) = super::repair_status(root)? else {
        fs::remove_file(&journal).ok();
        return Ok(true);
    };
    if !put_back(&status, &journal, true)? {
        return Ok(false);
    }
    if super::repair_status(root)?.is_some() {
        return Ok(false);
    }
    fs::remove_file(&journal).ok();
    Ok(true)
}

pub(super) const LOCK_HELD_MSG: &str =
    "a graph writer currently holds the graph checkout lock; retry once it finishes";

const LOCK_HELD_MID_COMMIT_MSG: &str = "a graph writer currently holds the graph checkout lock; \
    its in-progress changes were left untouched; retry once it finishes";

const PENDING_RECOVERY_MSG: &str = "pending graph checkout recovery: an interrupted graph write \
    journal is present and was left untouched for the next writing command";

/// Non-creating, non-blocking check for whether another process currently holds
/// `<common>/mdkg/graph-worktree.lock` exclusive. Opens the lock file only if
/// it already exists (never creates it, never follows symbolic links) and
/// reuses [`super::try_graph_lock`] so no extra lock primitive is introduced.
pub(super) fn writer_lock_busy(common: &Path) -> Result<bool, RunError> {
    let path = common.join("mdkg").join("graph-worktree.lock");
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(RunError::io("can't inspect graph lock", e)),
    };
    let meta = file
        .metadata()
        .map_err(|e| RunError::io("can't inspect graph lock", e))?;
    if !meta.is_file() || holds_graph_writer(&meta) {
        return Ok(false);
    }
    if try_graph_lock(&file)? {
        let _ = file.unlock();
        Ok(false)
    } else {
        Ok(true)
    }
}

/// Inspection-only counterpart to [`super::ensure_graph_writable`] for
/// previews and status commands: reports whether the registered graph checkout
/// is frozen without creating `graph-worktree.lock` or recovering/removing an
/// interrupted writer's journal.
pub fn inspect_graph_writable(root: &Path) -> Result<Option<String>, RunError> {
    if !is_graph_checkout(root)? {
        return Ok(None);
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    let held = writer_lock_busy(&common)?;
    match super::repair_status(root)? {
        None if held => Ok(Some(LOCK_HELD_MSG.into())),
        None => Ok(None),
        Some(status) if !held && is_recoverable(root, &status)? => {
            Ok(Some(PENDING_RECOVERY_MSG.into()))
        }
        Some(status) if held && status.mid_commit(true) => {
            Ok(Some(LOCK_HELD_MID_COMMIT_MSG.into()))
        }
        Some(status) => Err(status.error()),
    }
}

pub(super) fn check_repair(root: &Path, common: &Path, dry_run: bool) -> Result<(), RunError> {
    let Some(status) = super::repair_checkout(root.to_owned(), common)? else {
        return Ok(());
    };
    if dry_run {
        let held = writer_lock_busy(common)?;
        if (!held && is_recoverable(root, &status)?) || (held && status.mid_commit(true)) {
            return Ok(());
        }
    } else if recover(root, &status)? {
        return Ok(());
    }
    Err(status.error())
}

pub(super) fn checkout_ready(root: &Path, identity: bool, dry_run: bool) -> Result<(), RunError> {
    if identity {
        return if dry_run {
            inspect_graph_writable(root).map(|_| ())
        } else {
            super::ensure_graph_writable(root)
        };
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    check_repair(root, &common, dry_run)
}

pub(super) fn dirty_reason(root: &Path, dry_run: bool) -> Result<Option<String>, RunError> {
    if !dry_run {
        return Ok(Some("dirty".into()));
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    let held = writer_lock_busy(&common)?;
    match super::repair_status(root)? {
        Some(status) if !held && is_recoverable(root, &status)? => {
            Ok(Some(PENDING_RECOVERY_MSG.into()))
        }
        Some(status) if held && status.mid_commit(true) => {
            Ok(Some(LOCK_HELD_MID_COMMIT_MSG.into()))
        }
        _ if held => Ok(Some(LOCK_HELD_MSG.into())),
        _ => Ok(Some("dirty".into())),
    }
}

pub(super) fn preview_sync_graph(
    root: &Path,
    main_ref: &str,
) -> Result<super::GraphSync, RunError> {
    let pending = inspect_graph_writable(root)?;
    let mut sync = super::advance_checkout(root, main_ref, true, true)?;
    if sync.reason.is_none()
        && let Some(msg) = pending
    {
        sync.reason = Some(format!("graph not synced: {msg}"));
    }
    Ok(sync)
}

/// Non-mutating check for previews: `true` when `status` is caused solely by
/// a crashed writer's valid journal that the next writing command will
/// recover automatically (and no live writer currently holds the graph lock).
/// Creates no lock file and leaves both tracked files and the journal untouched.
pub(super) fn is_recoverable(root: &Path, status: &RepairStatus) -> Result<bool, RunError> {
    if status.states.iter().any(|s| s != TRACKED_STATE) {
        return Ok(false);
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    if writer_lock_busy(&common)? {
        return Ok(false);
    }
    let journal = file(&common);
    if fs::symlink_metadata(&journal).is_err() {
        return Ok(false);
    }
    put_back(status, &journal, false)
}

/// Puts the journaled paths back to HEAD when `apply` is true and the journal
/// accounts for every change in `status`; when `apply` is false, validates
/// recoverability without modifying any file, index entry, or journal.
fn put_back(status: &RepairStatus, journal: &Path, apply: bool) -> Result<bool, RunError> {
    if status.states.iter().any(|s| s != TRACKED_STATE) {
        return Ok(false);
    }
    let Ok(bytes) = git::read_capped(journal, CAP + 1) else {
        return Ok(false);
    };
    if bytes.len() as u64 > CAP {
        return Ok(false);
    }
    let Ok(journal) = serde_json::from_slice::<Journal>(&bytes) else {
        return Ok(false);
    };
    let top = &status.checkout;
    let head = mdkg_git::rev_verify(top, "HEAD^{commit}")
        .map_err(|e| RunError::io("can't read the graph checkout's HEAD", e))?;
    if head.as_deref() != Some(journal.head.as_str()) {
        return Ok(false);
    }
    // Every change is the crashed writer's: each changed path is journaled,
    // and each journaled path holds, in the folder and in the index, its
    // bytes from before the write or the writer's own.
    if !status
        .paths
        .iter()
        .all(|p| journal.entries.iter().any(|e| Path::new(&e.path) == p))
    {
        return Ok(false);
    }
    let git = |args: &[&str], paths: &[&Entry]| -> Result<Vec<u8>, RunError> {
        let out = git::command(top)
            .arg("--literal-pathspecs")
            .args(args)
            .arg("--")
            .args(paths.iter().map(|e| e.path.as_str()))
            .run(None)
            .map_err(|e| RunError::io("can't put the graph checkout back", e))?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(RunError::failure(
                "io.write_failed",
                format!(
                    "can't put the graph checkout back: git {} failed: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ))
        }
    };
    let mut in_head = Vec::new();
    let mut not_in_head = Vec::new();
    for entry in &journal.entries {
        // Only plain paths inside the checkout, as [`begin`] writes them.
        if !Path::new(&entry.path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Ok(false);
        }
        let now = match fs::symlink_metadata(top.join(&entry.path)) {
            Ok(m) if m.is_file() => Some(
                fs::read(top.join(&entry.path))
                    .map_err(|e| RunError::io("can't read a journaled file", e))?,
            ),
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(RunError::io("can't read a journaled file", e)),
        };
        let Some(now) = blob(now.as_deref(), &journal.head) else {
            return Ok(false);
        };
        if now != entry.old && now != entry.new {
            return Ok(false);
        }
        let tracked = mdkg_git::tree_entry_kind(top, &journal.head, &entry.path)
            .map_err(|e| RunError::io("can't read the graph checkout's HEAD", e))?;
        match (tracked.as_deref(), &entry.old) {
            (Some("blob"), Some(_)) => in_head.push(entry),
            // Absent before the write and from HEAD: the writer created it.
            (None, None) => not_in_head.push(entry),
            // Bytes from before the write that HEAD doesn't hold can't be
            // put back from it.
            _ => return Ok(false),
        }
    }
    // The index: each journaled path's entry is absent, or holds the old
    // or the new blob at stage 0. Anything else was staged by someone else.
    let all: Vec<&Entry> = journal.entries.iter().collect();
    let staged = git(&["ls-files", "--stage", "-z"], &all)?;
    for record in staged.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(record);
        let Some((meta, path)) = text.split_once('\t') else {
            return Ok(false);
        };
        let mut fields = meta.split(' ');
        let (_mode, id, stage) = (fields.next(), fields.next(), fields.next());
        let Some(entry) = journal.entries.iter().find(|e| e.path == path) else {
            return Ok(false);
        };
        let id = id.map(str::to_owned);
        if stage != Some("0") || (id != entry.old && id != entry.new) {
            return Ok(false);
        }
    }
    if !apply {
        return Ok(true);
    }
    // A created file goes first, as the writer's own undo would remove it:
    // one that can't be removed fails the repair with the index untouched
    // and the journal kept.
    for entry in &not_in_head {
        match fs::remove_file(top.join(&entry.path)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => {
                return Err(RunError::io(
                    &format!(
                        "can't remove {}, which a crashed graph writer created",
                        entry.path
                    ),
                    e,
                ));
            }
        }
    }
    // Then HEAD's copy in the index and the folder, and the created files
    // out of the index.
    if !in_head.is_empty() {
        git(&["checkout", "-q", "HEAD"], &in_head)?;
    }
    if !not_in_head.is_empty() {
        git(&["rm", "--cached", "-q", "--ignore-unmatch"], &not_in_head)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file whose folders the write will create (a new skill's) is
    /// journaled under the checkout's top all the same, through the
    /// nearest folder that exists.
    #[test]
    fn a_path_whose_folders_dont_exist_yet_is_relative_to_the_top() {
        let base = std::env::temp_dir().join(format!(
            "mdkg-journal-relative-{}",
            mdkg_format::Uuid7::now()
        ));
        fs::create_dir_all(base.join(".mdkg/skills")).expect("folders");
        let top = fs::canonicalize(&base).expect("top");
        let new = base.join(".mdkg/skills/new-skill/SKILL.md");
        assert_eq!(
            relative(&top, &new).expect("relative"),
            ".mdkg/skills/new-skill/SKILL.md"
        );
        let existing = base.join(".mdkg/skills/README.md");
        assert_eq!(
            relative(&top, &existing).expect("relative"),
            ".mdkg/skills/README.md"
        );
        assert!(relative(&top, &std::env::temp_dir().join("elsewhere.md")).is_err());
        assert!(relative(&top, &base.join("../escape.md")).is_err());
        fs::remove_dir_all(&base).ok();
    }

    /// Absent bytes have no blob; present ones get git's blob id.
    #[test]
    fn blobs_are_git_s_ids() {
        let sha1 = "0".repeat(40);
        assert_eq!(blob(None, &sha1), Some(None));
        // `git hash-object` of an empty file.
        assert_eq!(
            blob(Some(b""), &sha1),
            Some(Some("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".to_owned()))
        );
        assert_eq!(blob(Some(b"x"), "short"), None);
    }
}
