//! Reflog selection, preparation and writes under the ref locks.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use gix::bstr::ByteSlice as _;
use gix::refs::FullName;

use super::{RefUpdate, ident, record_answer, ref_base};
use crate::failure;

pub(super) struct PlannedReflogs {
    destinations: Vec<ReflogDestination>,
    line: Vec<u8>,
}

impl PlannedReflogs {
    pub(super) fn select(
        repo: &gix::Repository,
        log_names: &[FullName],
        change_ids: Option<(gix::ObjectId, gix::ObjectId)>,
        update: &RefUpdate<'_>,
    ) -> io::Result<Option<Self>> {
        let destinations = log_names
            .iter()
            .map(|name| ReflogDestination::select(repo, name))
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let line = if let Some((old_id, new_id)) = change_ids.filter(|_| !destinations.is_empty()) {
            let Some(ident) = update.ident.filter(|ident| ident.stored_as_is()) else {
                return Ok(None);
            };
            let signature = if let Some(seconds) = update.seconds {
                ident.signature(seconds)
            } else {
                let Some(time) = ident::reflog_time(ident.offset_minutes) else {
                    return Ok(None);
                };
                gix::actor::Signature {
                    time,
                    ..ident.signature(time.seconds)
                }
            };
            reflog_line(&signature, old_id, new_id, update.message)?
        } else {
            Vec::new()
        };
        Ok(Some(Self { destinations, line }))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.destinations.is_empty()
    }

    pub(super) fn prepare<'repo>(
        self,
        transaction: gix::refs::file::Transaction<'repo, 'repo>,
        unchanged_ref_lock: Option<gix::lock::Marker>,
        recovery: Recovery<'repo>,
    ) -> io::Result<PreparedRefUpdate<'repo>> {
        let logs = self
            .destinations
            .into_iter()
            .map(Reflog::prepare)
            .collect::<io::Result<_>>()?;
        Ok(PreparedRefUpdate {
            logs,
            transaction,
            unchanged_ref_lock,
            line: self.line,
            recovery,
        })
    }
}

/// What a failed swap needs to find out what it left: the ref, the
/// values it was moving between, and every lock the transaction held (the
/// leaf, each symbolic link on the way to it, and `packed-refs` when it
/// took that lock), to take again.
pub(super) struct Recovery<'repo> {
    pub(super) repo: &'repo gix::Repository,
    pub(super) name: String,
    pub(super) old: gix::ObjectId,
    /// `None` for a delete.
    pub(super) new: Option<gix::ObjectId>,
    /// In the order the transaction took them.
    pub(super) locks: Vec<RetakeLock>,
}

/// One lock a ref transaction held: the file it guards, the folder its
/// lock may create folders up to, and how long to wait for it.
pub(super) struct RetakeLock {
    pub(super) resource: PathBuf,
    pub(super) boundary: PathBuf,
    pub(super) timeout: gix::lock::acquire::Fail,
}

/// Proof that every lock the ref transaction held is held now: the
/// transaction itself before it commits, or each of its locks taken again
/// after a failed commit. The one rule (KCOMMITGAPS F1, F2): after the
/// appends, nothing changes a reflog or a reflog folder (a line taken back,
/// a created log removed, a replaced folder put back or its saved copy
/// deleted) except under it; without it every log is only disarmed, left
/// on the disk as it is. The ref is read and judged only under it, and
/// only a judgement made under it lets a caller restore the index.
pub(super) struct Held<'a>(std::marker::PhantomData<&'a ()>);

impl<'a> Held<'a> {
    fn by_transaction(_live: &'a gix::refs::file::Transaction<'_, '_>) -> Self {
        Self(std::marker::PhantomData)
    }

    fn retaken(_every: &'a [gix::lock::Marker]) -> Self {
        Self(std::marker::PhantomData)
    }
}

pub(crate) struct PreparedRefUpdate<'repo> {
    // Reservations roll back before the transaction releases the ref locks.
    logs: Vec<Reflog>,
    transaction: gix::refs::file::Transaction<'repo, 'repo>,
    unchanged_ref_lock: Option<gix::lock::Marker>,
    line: Vec<u8>,
    recovery: Recovery<'repo>,
}

/// Whether a ref update that reported an error moved the ref, judged by
/// what the ref holds afterwards for this operation: an update landed at
/// its new value, a delete at no ref; an unchanged update (old equals
/// new) is expected at its old value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Landed {
    /// The ref holds its old value (a create: it's still missing).
    Unmoved,
    /// The ref holds what the update would leave.
    Moved,
    /// Anything else, or the ref couldn't be read.
    Other,
    /// Not judged: a lock the transaction held couldn't be taken again,
    /// so the ref isn't read and nothing is undone.
    Unjudged,
}

/// What a failed update left in the reflogs it appended to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReflogLeft {
    /// Each log is as it was: our line taken back, a log this update
    /// created removed (a folder it replaced put back).
    RolledBack,
    /// Each log keeps our line: the ref moved.
    Kept,
    /// A log may still hold our line, and why it wasn't taken back.
    MayHoldLine(String),
}

/// A ref update [`PreparedRefUpdate::finish`] couldn't report as made.
#[derive(Debug)]
pub(crate) struct SwapFailed {
    pub(crate) error: io::Error,
    /// The transaction's commit returned success: the update is known
    /// made. (Only a test's `After` failpoint reports an error then.)
    pub(crate) completed: bool,
    pub(crate) landed: Landed,
    /// The ref as read afterwards (under every ref lock taken again), or
    /// why it couldn't be read; `None` when the update failed before the
    /// transaction committed (it's then its old value, by construction).
    pub(crate) observed: Option<Result<super::RefIs, String>>,
    pub(crate) reflog: ReflogLeft,
    /// Every ref lock taken again, held until this is dropped: the caller
    /// restores the index while the branch it judged can't move.
    pub(crate) _held: Vec<gix::lock::Marker>,
}

impl std::fmt::Display for SwapFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let at = match &self.observed {
            None => "it didn't move".to_owned(),
            Some(Ok(super::RefIs::Object(id))) => format!("it's at {id}"),
            Some(Ok(super::RefIs::Missing)) => "it's missing".to_owned(),
            Some(Ok(super::RefIs::Symbolic)) => "it's a symbolic ref".to_owned(),
            Some(Err(why)) => format!("it can't be read ({why})"),
        };
        let logs = match &self.reflog {
            ReflogLeft::RolledBack => "its reflogs are as they were".to_owned(),
            ReflogLeft::Kept => "its reflogs keep the update's line".to_owned(),
            ReflogLeft::MayHoldLine(why) => format!("a reflog may hold the update's line ({why})"),
        };
        write!(f, "{}; {at}; {logs}", self.error)
    }
}

/// A test's injected failure of the ref transaction's commit (never
/// constructed outside the tests).
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailSwap {
    /// The transaction is dropped uncommitted, and an error reported.
    Before,
    /// The transaction commits, and an error is reported all the same.
    After,
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_SWAP: std::cell::Cell<Option<FailSwap>> = const { std::cell::Cell::new(None) };
    /// Run once the transaction's locks are released after a failed
    /// commit, before they're taken again: a second writer.
    pub(crate) static AFTER_RELEASE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    /// The log (by its place among the appended ones) whose append writes
    /// half the line and fails.
    pub(crate) static SHORT_WRITE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Removing a log this update created fails.
    pub(crate) static FAIL_CLEANUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The ref lock files there when a failed update's logs were judged.
    pub(crate) static LOCKS_AT_ROLLBACK: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The locks a failed update held again when taking the next one was
    /// refused (by the file each guards), in the order taken.
    pub(crate) static HELD_WHEN_REFUSED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn fail_swap() -> Option<FailSwap> {
    #[cfg(test)]
    return FAIL_SWAP.with(std::cell::Cell::get);
    #[cfg(not(test))]
    None
}

fn append(log: &mut Reflog, line: &[u8], at: usize) -> io::Result<()> {
    #[cfg(test)]
    if SHORT_WRITE.with(std::cell::Cell::get) == Some(at) {
        log.file.write_all(&line[..line.len() / 2])?;
        return Err(failure(
            "a reflog append wrote half its line (a test's injected failure)",
        ));
    }
    let _ = at;
    log.file.write_all(line)
}

impl PreparedRefUpdate<'_> {
    /// Appends the reflog lines, then commits the ref transaction. A
    /// failure is a [`SwapFailed`]:
    ///
    /// - An append that fails, before the transaction commits, takes every
    ///   append back under the transaction's own locks (the update is
    ///   known not made).
    /// - A commit that fails has already released the ref locks (gix
    ///   drops them on its error), and may have moved the ref. Every lock
    ///   the transaction held is taken again and the ref is read under
    ///   them. Only when it holds its old value are the lines taken back,
    ///   each log only if it's still the file appended to and ends with
    ///   exactly our line (a log this update created: holds exactly our
    ///   line); any other log is left as it is and reported. The locks
    ///   stay held in the [`SwapFailed`] until the caller drops it. If any
    ///   lock can't be taken again, the ref is neither read nor judged
    ///   ([`Landed::Unjudged`]) and every log is kept.
    pub(crate) fn finish(self) -> Result<(), SwapFailed> {
        let Self {
            mut logs,
            transaction,
            unchanged_ref_lock,
            line,
            recovery,
        } = self;
        for index in 0..logs.len() {
            if let Err(error) = append(&mut logs[index], &line, index) {
                // Still under every ref lock: the update isn't made, and
                // no other writer could append since.
                let reflog = undo_appends(logs, &Held::by_transaction(&transaction));
                drop(transaction);
                return Err(SwapFailed {
                    error,
                    completed: false,
                    landed: Landed::Unmoved,
                    observed: None,
                    reflog,
                    _held: Vec::new(),
                });
            }
        }
        let injected = fail_swap();
        let committed = if injected == Some(FailSwap::Before) {
            drop(transaction);
            Err(failure(
                "the ref transaction failed (a test's injected failure)",
            ))
        } else {
            transaction
                .commit(None)
                .map(drop)
                .map_err(|e| failure(format!("{} can't be updated: {e}", recovery.name)))
        };
        drop(unchanged_ref_lock);
        match committed {
            Ok(()) => {
                for log in logs {
                    if let Some(creation) = log.creation {
                        creation.keep();
                    }
                }
                record_answer();
                if injected == Some(FailSwap::After) {
                    return Err(SwapFailed {
                        error: failure("the ref transaction failed (a test's injected failure)"),
                        completed: true,
                        landed: Landed::Moved,
                        observed: None,
                        reflog: ReflogLeft::Kept,
                        _held: Vec::new(),
                    });
                }
                Ok(())
            }
            Err(error) => {
                #[cfg(test)]
                if let Some(writer) = AFTER_RELEASE.with(|w| w.borrow_mut().take()) {
                    writer();
                }
                Err(recover(error, logs, &line, &recovery))
            }
        }
    }
}

/// After an append failed, still under the transaction's locks: each
/// existing log cut back to its length before, each created one removed.
fn undo_appends(logs: Vec<Reflog>, _held: &Held<'_>) -> ReflogLeft {
    let mut problems = Vec::new();
    for log in logs {
        match log.creation {
            None => {
                if let Err(e) = log.file.set_len(log.original_len) {
                    problems.push(format!("{}: {e}", log.path.display()));
                }
            }
            Some(creation) => {
                if let Err(e) = creation.undo() {
                    problems.push(e.to_string());
                }
            }
        }
    }
    if problems.is_empty() {
        ReflogLeft::RolledBack
    } else {
        ReflogLeft::MayHoldLine(problems.join("; "))
    }
}

/// After a failed commit: every ref lock taken again, the ref read under
/// them, and the logs judged by what it holds.
fn recover(
    error: io::Error,
    logs: Vec<Reflog>,
    line: &[u8],
    recovery: &Recovery<'_>,
) -> SwapFailed {
    let mut held = Vec::new();
    let mut unlocked = None;
    for (at, lock) in recovery.locks.iter().enumerate() {
        match gix::lock::Marker::acquire_to_hold_resource(
            &lock.resource,
            lock.timeout,
            Some(lock.boundary.clone()),
            0,
        ) {
            Ok(marker) => held.push(marker),
            Err(e) => {
                #[cfg(test)]
                HELD_WHEN_REFUSED.with(|seen| {
                    *seen.borrow_mut() = recovery.locks[..at]
                        .iter()
                        .map(|l| l.resource.clone())
                        .collect();
                });
                let _ = at;
                unlocked = Some(format!(
                    "{} can't be locked again: {e}",
                    lock.resource.display()
                ));
                break;
            }
        }
    }
    if let Some(why) = unlocked {
        // Not every lock is ours: another writer may hold one and move the
        // ref. Nothing is read, judged or undone; every log is disarmed.
        drop(held);
        let left = disarm_all(logs, why.clone());
        return SwapFailed {
            error,
            completed: false,
            landed: Landed::Unjudged,
            observed: Some(Err(why)),
            reflog: left,
            _held: Vec::new(),
        };
    }
    let observed = super::ref_is(recovery.repo, &recovery.name).map_err(|e| e.to_string());
    let landed = match (&observed, recovery.new) {
        (Ok(super::RefIs::Object(id)), _) if *id == recovery.old => Landed::Unmoved,
        (Ok(super::RefIs::Missing), _) if recovery.old.is_null() => Landed::Unmoved,
        (Ok(super::RefIs::Object(id)), Some(new)) if *id == new => Landed::Moved,
        (Ok(super::RefIs::Missing), None) => Landed::Moved,
        _ => Landed::Other,
    };
    #[cfg(test)]
    LOCKS_AT_ROLLBACK.with(|seen| {
        *seen.borrow_mut() = recovery
            .locks
            .iter()
            .map(|lock| {
                let mut lock = lock.resource.clone().into_os_string();
                lock.push(".lock");
                PathBuf::from(lock)
            })
            .filter(|lock| lock.exists())
            .collect();
    });
    let every = Held::retaken(&held);
    let reflog = match landed {
        Landed::Unmoved => take_back(logs, line, &every),
        Landed::Moved => keep_all(logs, &every),
        Landed::Other | Landed::Unjudged => {
            disarm_all(logs, "the ref holds neither value".to_owned())
        }
    };
    SwapFailed {
        error,
        completed: false,
        landed,
        observed: Some(observed),
        reflog,
        _held: held,
    }
}

/// Under every lock: each log keeps the line (the ref moved to the new
/// value), a created log is kept and a replaced folder's saved copy goes.
fn keep_all(logs: Vec<Reflog>, _held: &Held<'_>) -> ReflogLeft {
    for log in logs {
        if let Some(creation) = log.creation {
            creation.keep();
        }
    }
    ReflogLeft::Kept
}

/// Without every lock, or with the ref elsewhere: nothing on the disk is
/// changed. Each created log stays as it is, with the line, and a folder
/// it replaced stays saved where it is; both are named in the result.
fn disarm_all(logs: Vec<Reflog>, why: String) -> ReflogLeft {
    let mut notes = vec![why];
    for log in logs {
        if let Some(creation) = log.creation {
            notes.extend(creation.disarm());
        }
    }
    ReflogLeft::MayHoldLine(notes.join("; "))
}

/// Under every ref lock taken again: each log that is still the file
/// appended to and ends with exactly our line loses it; a created log
/// that holds exactly our line is removed. Any other log is kept.
fn take_back(logs: Vec<Reflog>, line: &[u8], _held: &Held<'_>) -> ReflogLeft {
    use std::os::unix::fs::{FileExt as _, MetadataExt as _};
    let mut problems = Vec::new();
    for log in logs {
        let path = log.path.display().to_string();
        let ours = (|| -> io::Result<bool> {
            let open = log.file.metadata()?;
            let there = match std::fs::symlink_metadata(&log.path) {
                Ok(there) => there,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            if (open.dev(), open.ino()) != (there.dev(), there.ino()) {
                return Ok(false);
            }
            let expected = log.original_len + line.len() as u64;
            if open.len() != expected {
                return Ok(false);
            }
            let mut tail = vec![0; line.len()];
            log.file.read_exact_at(&mut tail, log.original_len)?;
            Ok(tail == line)
        })();
        match (ours, log.creation) {
            (Ok(true), None) => {
                if let Err(e) = log.file.set_len(log.original_len) {
                    problems.push(format!("{path}: {e}"));
                }
            }
            (Ok(true), Some(creation)) => {
                if let Err(e) = creation.undo() {
                    problems.push(e.to_string());
                }
            }
            (ours, creation) => {
                problems.push(match ours {
                    Ok(_) => format!("{path} changed since the append"),
                    Err(e) => format!("{path}: {e}"),
                });
                // Not ours to change: left as it is, a replaced folder
                // still saved.
                if let Some(creation) = creation {
                    problems.extend(creation.disarm());
                }
            }
        }
    }
    if problems.is_empty() {
        ReflogLeft::RolledBack
    } else {
        ReflogLeft::MayHoldLine(problems.join("; "))
    }
}

enum ReflogDestination {
    Existing(PathBuf),
    Create(PathBuf),
    ReplaceEmptyDirectory(PathBuf),
}

struct Reflog {
    path: PathBuf,
    file: std::fs::File,
    original_len: u64,
    creation: Option<ReflogCreation>,
}

/// A new log is opened at its final path under the ref lock to check that
/// it can actually be created. Until publication it holds no log entry.
/// If preparation fails, remove just the paths this operation created.
struct ReflogCreation {
    path: PathBuf,
    parents: Vec<PathBuf>,
    backup: Option<PathBuf>,
    created: bool,
}

impl ReflogDestination {
    /// Apply Git's policy to each ref independently. A worktree has its
    /// own HEAD log, while its branch log is shared with the common dir.
    fn select(repo: &gix::Repository, name: &FullName) -> io::Result<Option<Self>> {
        let base = ref_base(repo, name);
        let name = name.as_bstr().to_str().expect("validated UTF-8 ref name");
        let path = base.join("logs").join(name);
        let config = repo.config_snapshot();
        let setting = "core.logAllRefUpdates";
        let create = config
            .string(setting)
            .is_some_and(|v| v.eq_ignore_ascii_case(b"always"))
            || (config.boolean(setting).unwrap_or(!repo.is_bare()) && standard_logged(name));
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => Ok(Some(Self::Existing(path))),
            Ok(meta) if meta.is_dir() && !create => Ok(None),
            Ok(meta) if meta.is_dir() && std::fs::symlink_metadata(&path)?.is_dir() => {
                Ok(Some(Self::ReplaceEmptyDirectory(path)))
            }
            Ok(_) => Err(failure(format!(
                "{} isn't a regular reflog file",
                path.display()
            ))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Ok(create.then_some(Self::Create(path)))
            }
            Err(e) => Err(e),
        }
    }
}

impl Reflog {
    fn prepare(destination: ReflogDestination) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let (path, mut creation) = match destination {
            ReflogDestination::Existing(path) => (path, None),
            ReflogDestination::Create(path) => (path.clone(), Some(ReflogCreation::new(path))),
            ReflogDestination::ReplaceEmptyDirectory(path) => {
                let mut creation = ReflogCreation::new(path.clone());
                creation.save_empty_directory()?;
                (path, Some(creation))
            }
        };
        if let Some(creation) = &mut creation {
            create_reflog_parents(
                path.parent().expect("a reflog has a parent"),
                &mut creation.parents,
            )?;
        }
        // Readable too: a failed update reads its line back before taking
        // it back.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(creation.is_some())
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(&path)
            .map_err(|e| failure(format!("can't open reflog {}: {e}", path.display())))?;
        if let Some(creation) = &mut creation {
            creation.created = true;
        }
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(failure(format!(
                "{} isn't a regular reflog file",
                path.display()
            )));
        }
        Ok(Self {
            path,
            file,
            original_len: metadata.len(),
            creation,
        })
    }
}

impl ReflogCreation {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            parents: Vec::new(),
            backup: None,
            created: false,
        }
    }

    fn save_empty_directory(&mut self) -> io::Result<()> {
        let mut dirs = vec![self.path.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    return Err(failure(format!(
                        "there are still logs under {}",
                        self.path.display()
                    )));
                }
                dirs.push(entry.path());
            }
        }
        // A ref name can't end in .lock. Keep the old directory intact
        // until all log destinations have been opened successfully.
        let mut backup = self.path.clone().into_os_string();
        backup.push(".lock");
        let backup = PathBuf::from(backup);
        std::fs::create_dir(&backup)?;
        if let Err(error) = std::fs::rename(&self.path, backup.join("previous")) {
            let _ = std::fs::remove_dir(&backup);
            return Err(error);
        }
        self.backup = Some(backup);
        Ok(())
    }

    /// What [`Drop`] does, under the ref locks, with each error reported:
    /// the created log removed, a folder it replaced put back, and the
    /// folders made for it removed when empty.
    fn undo(mut self) -> io::Result<()> {
        let mut problems = Vec::new();
        if self.created {
            #[cfg(test)]
            let injected = FAIL_CLEANUP.with(std::cell::Cell::get);
            #[cfg(not(test))]
            let injected = false;
            let removed = if injected {
                Err(failure("removing it failed (a test's injected failure)"))
            } else {
                std::fs::remove_file(&self.path)
            };
            match removed {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => problems.push(format!("{} can't be removed: {e}", self.path.display())),
            }
            self.created = false;
        }
        if let Some(backup) = self.backup.take() {
            match std::fs::rename(backup.join("previous"), &self.path) {
                Ok(()) => {
                    if let Err(e) = std::fs::remove_dir(&backup) {
                        problems.push(format!("{} can't be removed: {e}", backup.display()));
                    }
                }
                Err(e) => problems.push(format!(
                    "{} can't be put back from {}: {e}",
                    self.path.display(),
                    backup.display()
                )),
            }
        }
        for parent in std::mem::take(&mut self.parents).iter().rev() {
            match std::fs::remove_dir(parent) {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(e) => problems.push(format!("{} can't be removed: {e}", parent.display())),
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(failure(problems.join("; ")))
        }
    }

    /// Left on the disk as it is, nothing removed or put back: the created
    /// log stays, and a replaced folder stays saved. What was left, if any.
    fn disarm(mut self) -> Option<String> {
        let saved = self.backup.take();
        let created = std::mem::replace(&mut self.created, false);
        self.parents.clear();
        match (created, saved) {
            (_, Some(saved)) => Some(format!(
                "{} was created in place of an empty folder, which is kept at {}",
                self.path.display(),
                saved.join("previous").display()
            )),
            (true, None) => Some(format!("{} was created and is kept", self.path.display())),
            (false, None) => None,
        }
    }

    fn keep(mut self) {
        self.created = false;
        self.parents.clear();
        if let Some(backup) = self.backup.take() {
            // Never remove a file that appeared inside the saved tree.
            let _ = gix::tempfile::remove_dir::empty_depth_first(backup);
        }
    }
}

impl Drop for ReflogCreation {
    fn drop(&mut self) {
        if self.created {
            let _ = std::fs::remove_file(&self.path);
        }
        if let Some(backup) = &self.backup
            && std::fs::rename(backup.join("previous"), &self.path).is_ok()
        {
            let _ = std::fs::remove_dir(backup);
        }
        for parent in self.parents.iter().rev() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn create_reflog_parents(path: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => created.push(path.to_owned()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                create_reflog_parents(parent, created)?;
                return create_reflog_parents(path, created);
            }
            return Err(e);
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

fn reflog_line(
    signature: &gix::actor::Signature,
    old: gix::ObjectId,
    new: gix::ObjectId,
    message: &str,
) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    write!(line, "{old} {new} ")?;
    signature.write_to(&mut line)?;
    // Git collapses spaces, tabs and line endings, and omits the tab when
    // no message remains. Keep other bytes, including non-ASCII spaces.
    for (index, word) in message
        .split([' ', '\t', '\r', '\n'])
        .filter(|s| !s.is_empty())
        .enumerate()
    {
        line.push(if index == 0 { b'\t' } else { b' ' });
        line.extend_from_slice(word.as_bytes());
    }
    line.push(b'\n');
    Ok(line)
}

fn standard_logged(name: &str) -> bool {
    name == "HEAD"
        || ["refs/heads/", "refs/remotes/", "refs/notes/"]
            .iter()
            .any(|p| name.starts_with(p))
}
