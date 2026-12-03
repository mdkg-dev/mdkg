//! WAL side-file checks for a strict read-only coordinator open.
use std::{fs::File, path::Path};

use super::{READ_IDLE_WAL, READ_WOULD_CREATE, side_path};

/// Whether a file is there and, on Unix, its device and inode: a file
/// deleted and made again reads as another. Linux file systems hand a freed
/// inode number out again at once, so the WAL is held open across the
/// strict read's window ([`hold_wal`]); a deleted file held open keeps its
/// inode, and the new one gets another.
pub(super) type SideIdentity = (bool, Option<(u64, u64)>);

/// The store's WAL, opened for reading and held while a strict read's
/// open runs, or `None` when it isn't a plain file. Only the WAL: SQLite
/// keeps its locks on the -shm file, and closing a second handle to a
/// file drops every POSIX lock this process holds on it; the WAL takes
/// none. A -shm made again on the same inode in one clock tick isn't seen,
/// and the WAL's report covers the window.
pub(super) fn hold_wal(path: &Path) -> Option<File> {
    let wal = side_path(path, "-wal");
    std::fs::symlink_metadata(&wal)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    File::open(&wal).ok()
}

pub(super) fn side_identity(side: &Path) -> std::io::Result<SideIdentity> {
    match std::fs::symlink_metadata(side) {
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                Ok((true, Some((meta.dev(), meta.ino()))))
            }
            #[cfg(not(unix))]
            {
                let _ = meta;
                Ok((true, None))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((false, None)),
        Err(error) => Err(error),
    }
}

/// For a strict read of the store at `path`: its two side files'
/// identities when both exist, `None` in rollback mode, or a typed
/// failure distinguishing an idle WAL from a single missing side file.
/// Reads the main file's format bytes through SQLite's own descriptor.
pub(super) fn strict_read_sides(
    path: &Path,
) -> rusqlite::Result<Option<[(&'static str, SideIdentity); 2]>> {
    crate::snapshot::with_source_gate(path, || {
        let probe = crate::sqlite_header::HeaderConnection::open_read_only(path)?;
        if !probe.read_format_versions()?.contains(&2) {
            return Ok(None);
        }
        wal_sides(path).map(Some)
    })
    .map_err(|error| {
        let code = if error.kind() == std::io::ErrorKind::WouldBlock {
            rusqlite::ffi::SQLITE_BUSY
        } else {
            rusqlite::ffi::SQLITE_CANTOPEN
        };
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), Some(error.to_string()))
    })?
}

pub(super) fn wal_sides(path: &Path) -> rusqlite::Result<[(&'static str, SideIdentity); 2]> {
    let side = |end| {
        side_identity(&side_path(path, end))
            .map(|id| (end, id))
            .map_err(|e| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                    Some(e.to_string()),
                )
            })
    };
    let sides = [side("-wal")?, side("-shm")?];
    if sides.iter().all(|(_, (there, _))| !there) {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
            Some(READ_IDLE_WAL.to_owned()),
        ));
    }
    match sides.iter().find(|(_, (there, _))| !there) {
        Some((missing, _)) => Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
            Some(format!("{READ_WOULD_CREATE}{missing}")),
        )),
        None => Ok(sides),
    }
}
