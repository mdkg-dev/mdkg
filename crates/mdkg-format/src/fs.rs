//! Regular-file opens and folder syncs. `sync_all` is `F_FULLFSYNC` on macOS.

use std::fs::File;
use std::io;
use std::path::Path;

#[cfg(all(unix, any(feature = "settings-fs", feature = "directory-fd")))]
#[derive(Debug)]
pub(crate) struct NotRegularFile;

#[cfg(all(unix, any(feature = "settings-fs", feature = "directory-fd")))]
impl std::fmt::Display for NotRegularFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a regular file")
    }
}

#[cfg(all(unix, any(feature = "settings-fs", feature = "directory-fd")))]
impl std::error::Error for NotRegularFile {}

/// Opens a regular file without following a link at the leaf or waiting
/// for a FIFO writer. Returns `None` if the file is absent.
#[cfg(all(unix, any(feature = "settings-fs", feature = "directory-fd")))]
pub fn open_regular(path: &Path) -> io::Result<Option<File>> {
    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;

    let fd = match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, NotRegularFile));
    }
    let flags = rustix::fs::fcntl_getfl(&file)?;
    rustix::fs::fcntl_setfl(&file, flags - OFlags::NONBLOCK)?;
    Ok(Some(file))
}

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
