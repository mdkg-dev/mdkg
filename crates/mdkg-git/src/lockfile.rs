//! git's `<file>.lock` protocol, shared by the in-process writers of the
//! index and of config files: the lock is created exclusively (O_EXCL)
//! next to the file, the new contents are written to it and flushed to
//! the disk, and it's renamed over the file. A lock that's already there,
//! held by a running writer or left by one that died, is refused at once:
//! never waited on and never removed.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// The lock at `<path>.lock`, taken at once, or `Err(Held(lock path))`
/// when it exists. `follow` resolves `path`'s symbolic links first, as
/// git's lock does without `LOCK_NO_DEREF`, so the file a link names is
/// the one replaced.
pub(crate) fn acquire(path: &Path, follow: bool) -> Result<gix::lock::File, Refused> {
    let resolve: Option<&dyn Fn(&Path) -> PathBuf> = if follow {
        Some(&gix::lock::acquire::resolve_symlink)
    } else {
        None
    };
    gix::lock::File::acquire(
        path,
        gix::lock::acquire::Fail::Immediately,
        None,
        0,
        resolve,
    )
    .map_err(|e| match e.downcast_any_ref::<io::Error>() {
        Some(io) if io.kind() == io::ErrorKind::AlreadyExists => {
            let resource = if follow {
                gix::lock::acquire::resolve_symlink(path)
            } else {
                path.to_owned()
            };
            let mut lock = resource.into_os_string();
            lock.push(".lock");
            Refused::Held(lock.into())
        }
        Some(io) => Refused::Io(io::Error::new(io.kind(), e.to_string())),
        None => Refused::Io(io::Error::other(e.to_string())),
    })
}

/// Why a lock wasn't taken.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The lock file exists.
    Held(PathBuf),
    Io(io::Error),
}

/// `bytes` written to the held `lock`, flushed to the disk, then renamed
/// over its file. Returns the file replaced.
pub(crate) fn install(mut lock: gix::lock::File, bytes: &[u8]) -> io::Result<PathBuf> {
    lock.write_all(bytes)?;
    lock.with_mut(|f| f.sync_all())?;
    lock.commit().map(|(path, _)| path).map_err(|e| e.error)
}
