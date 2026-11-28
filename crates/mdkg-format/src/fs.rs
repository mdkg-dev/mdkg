//! Folder syncs, so the entries made or removed in a folder survive a
//! crash: the one home for them (KERNELFIRST P2HELPERS). `sync_all` is
//! `F_FULLFSYNC` on macOS.

use std::fs::File;
use std::io;
use std::path::Path;

/// Synchronize a directory after publishing or removing an entry.
pub fn sync_dir(path: impl AsRef<Path>) -> io::Result<()> {
    sync_open_dir(&File::open(path)?)
}

/// Synchronize the directory held by a caller's existing handle.
pub fn sync_open_dir(dir: &File) -> io::Result<()> {
    dir.sync_all()
}

/// Synchronize a directory on platforms where callers use directory barriers.
pub fn sync_dir_on_unix(path: impl AsRef<Path>) -> io::Result<()> {
    #[cfg(unix)]
    {
        sync_dir(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// A plain `fsync` of a pinned folder descriptor: the barrier for callers
/// that hold a folder by its descriptor and ask `fsync` alone, not
/// macOS's `F_FULLFSYNC` ([`sync_dir_fd`]). An interrupted call is not
/// retried.
#[cfg(all(unix, feature = "directory-fd"))]
pub fn fsync_dir_fd(dir: impl std::os::fd::AsFd) -> io::Result<()> {
    rustix::fs::fsync(dir).map_err(io::Error::from)
}

/// Fully synchronize a pinned directory without reopening or duplicating
/// its descriptor. The attempt hook also runs before an interrupted
/// attempt is retried.
#[cfg(all(unix, feature = "directory-fd"))]
pub fn sync_dir_fd(
    dir: impl std::os::fd::AsFd,
    mut before_attempt: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    loop {
        let result = before_attempt().and_then(|()| {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let result = rustix::fs::fcntl_fullfsync(dir.as_fd());
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let result = rustix::fs::fsync(dir.as_fd());
            result.map_err(io::Error::from)
        });
        if !matches!(&result, Err(e) if e.kind() == io::ErrorKind::Interrupted) {
            return result;
        }
    }
}
