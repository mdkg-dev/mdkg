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
    ) -> io::Result<PreparedRefUpdate<'repo>> {
        let logs = self
            .destinations
            .into_iter()
            .map(Reflog::prepare)
            .collect::<io::Result<_>>()?;
        Ok(PreparedRefUpdate {
            logs,
            transaction,
            _unchanged_ref_lock: unchanged_ref_lock,
            line: self.line,
        })
    }
}

pub(crate) struct PreparedRefUpdate<'repo> {
    // Reservations roll back before the transaction releases the ref locks.
    logs: Vec<Reflog>,
    transaction: gix::refs::file::Transaction<'repo, 'repo>,
    _unchanged_ref_lock: Option<gix::lock::Marker>,
    line: Vec<u8>,
}

impl PreparedRefUpdate<'_> {
    pub(crate) fn finish(mut self, name: &str) -> io::Result<()> {
        for index in 0..self.logs.len() {
            if let Err(error) = self.logs[index].file.write_all(&self.line) {
                // An append (including the failed one) may have written
                // a prefix. Roll it back before dropping any ref lock.
                let mut rollback_error = None;
                for log in &self.logs[..=index] {
                    if log.creation.is_none()
                        && let Err(rollback) = log.file.set_len(log.original_len)
                    {
                        rollback_error.get_or_insert(rollback);
                    }
                }
                if let Some(rollback) = rollback_error {
                    return Err(failure(format!(
                        "reflog append failed ({error}); restoring its length also failed ({rollback})"
                    )));
                }
                return Err(error);
            }
        }
        for log in self.logs {
            if let Some(creation) = log.creation {
                creation.keep();
            }
        }
        self.transaction
            .commit(None)
            .map_err(|e| failure(format!("{name} can't be updated: {e}")))?;
        record_answer();
        Ok(())
    }
}

enum ReflogDestination {
    Existing(PathBuf),
    Create(PathBuf),
    ReplaceEmptyDirectory(PathBuf),
}

struct Reflog {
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
        let file = std::fs::OpenOptions::new()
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
