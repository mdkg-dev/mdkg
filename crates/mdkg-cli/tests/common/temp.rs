//! Reserve test fixture roots without relying on clock resolution.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::ops::Deref;
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mdkg_session::install::at::{Folder, Kind, entries};
use rustix::fs::{self as at, AtFlags, Mode, OFlags};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The caller owns this newly created directory and is responsible for cleanup.
pub fn dir(prefix: &str) -> Root {
    create_in(&std::env::temp_dir(), prefix, &NEXT).expect("reserve test directory")
}

/// [`dir`] under a short root, for fixtures whose commands wait for mail.
///
/// The mail doorbell binds a Unix socket beside the coordinator store, and a
/// socket path has at most 103 bytes. macOS's temporary folder
/// (`/var/folders/...`) is long enough that a fixture's socket path wouldn't
/// fit, so its waiters would poll instead, unlike on Linux. The temporary
/// folder is kept when its real path is short (Linux's `/tmp`, or a short
/// `TMPDIR` a test run sets); otherwise the root is `/tmp`.
#[allow(dead_code)] // Not every binary that includes this file waits for mail.
pub fn short(prefix: &str) -> Root {
    create_in(&short_root(), prefix, &NEXT).expect("reserve short test directory")
}

/// The longest real temporary folder [`short`] keeps: room for a fixture
/// folder, `repo/.git/mdkg/wake/` and a socket name within 103 bytes.
#[allow(dead_code)]
const SHORT_ROOT: usize = 32;

#[allow(dead_code)]
fn short_root() -> PathBuf {
    let temp = std::env::temp_dir();
    match fs::canonicalize(&temp) {
        Ok(real) if real.as_os_str().len() <= SHORT_ROOT => real,
        _ => fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp")),
    }
}

/// [`dir`], created so only this user can read or change it: for a build
/// whose result is kept and reused (a fixture template), which nobody else
/// may add to while it runs.
#[allow(dead_code)] // Binaries that include this file alone don't build templates.
pub fn private(prefix: &str) -> Root {
    create_mode(&std::env::temp_dir(), prefix, &NEXT, Mode::RWXU)
        .expect("reserve private directory")
}

// A separate counter lets the regression tests force a stale-name collision.
pub(crate) fn create_in(parent: &Path, prefix: &str, next: &AtomicU64) -> io::Result<Root> {
    create_mode(parent, prefix, next, Mode::RWXU | Mode::RWXG | Mode::RWXO)
}

fn create_mode(parent: &Path, prefix: &str, next: &AtomicU64, mode: Mode) -> io::Result<Root> {
    let canonical_parent = parent.canonicalize()?;
    let parent_fd = at::open(&canonical_parent, DIR_FLAGS, Mode::empty())?;
    loop {
        let n = next.fetch_add(1, Ordering::Relaxed);
        let name = format!("{prefix}-{}-{n}", std::process::id());
        if Path::new(&name).file_name() != Some(OsStr::new(&name)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        match at::mkdirat(&parent_fd, &name, mode) {
            Ok(()) => {
                let fd = open_dir(&parent_fd, OsStr::new(&name), DIR_FLAGS).map_err(|error| {
                    // The new directory is empty and the parent is already open.
                    // Removing it does not need another descriptor.
                    match at::unlinkat(&parent_fd, &name, AtFlags::REMOVEDIR) {
                        Ok(()) => error,
                        Err(rollback) => io::Error::new(
                            error.kind(),
                            format!(
                                "failed to open test fixture {}: {error}. Failed to remove it after allocation: {rollback}",
                                parent.join(&name).display()
                            ),
                        ),
                    }
                })?;
                return Ok(Root {
                    path: parent.join(&name),
                    canonical: canonical_parent.join(&name),
                    name,
                    parent: parent_fd,
                    fd,
                });
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// The directory reserved by one fixture. The paths are for setup and
/// assertions. Only the held descriptors authorize teardown.
#[allow(dead_code)] // Some binaries only use the allocator.
#[derive(Debug)]
pub struct Root {
    path: PathBuf,
    canonical: PathBuf,
    name: String,
    parent: OwnedFd,
    fd: OwnedFd,
}

impl Deref for Root {
    type Target = PathBuf;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<Path> for Root {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<OsStr> for Root {
    fn as_ref(&self) -> &OsStr {
        self.path.as_os_str()
    }
}

#[allow(dead_code)]
impl Root {
    pub fn canonical(mut self) -> Self {
        self.path.clone_from(&self.canonical);
        self
    }

    pub fn cleanup(&self) {
        report_teardown(&self.path, self.remove(&self.path));
    }

    /// Remove an intentionally replaced directory within this fixture.
    pub fn cleanup_inside(&self, path: &Path) {
        report_teardown(path, self.remove(path));
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let relative = path
            .strip_prefix(&self.path)
            .or_else(|_| path.strip_prefix(&self.canonical))
            .map_err(|_| io::Error::other(format!("outside fixture {}", self.path.display())))?;
        let root = at::fstat(&self.fd)?;
        let verify_root = || -> io::Result<()> {
            let current = at::statat(&self.parent, &self.name, AtFlags::SYMLINK_NOFOLLOW)?;
            if (root.st_dev, root.st_ino) != (current.st_dev, current.st_ino) {
                return Err(io::Error::other("fixture root was replaced"));
            }
            Ok(())
        };
        verify_root()?;
        if relative.as_os_str().is_empty() {
            make_writable(&self.fd)?;
            empty_dir(&self.fd, path)?;
            verify_root()?;
            return Ok(at::unlinkat(&self.parent, &self.name, AtFlags::REMOVEDIR)?);
        }
        let mut parent = self.fd.try_clone()?;
        let name = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let relative_parent = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
        for part in relative_parent.components() {
            let Component::Normal(component) = part else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            parent = open_dir(&parent, component, DIR_FLAGS)?;
        }
        remove_dir(&parent, name, path)
    }
}

#[allow(dead_code)]
pub fn report_teardown(path: &Path, result: io::Result<()>) {
    if let Err(error) = result {
        let message = format!(
            "failed to clean up test fixture {}: {error}",
            path.display()
        );
        if std::thread::panicking() {
            eprintln!("{message}");
        } else {
            panic!("{message}");
        }
    }
}

fn remove_dir(parent: &OwnedFd, name: &OsStr, path: &Path) -> io::Result<()> {
    let here = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
    let fd = writable_dir(parent, name).map_err(here)?;
    empty_dir(&fd, path)?;
    at::unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(|e| here(e.into()))
}

fn empty_dir(fd: &OwnedFd, path: &Path) -> io::Result<()> {
    let dir = Folder {
        fd: fd.try_clone()?,
        rel: path.to_owned(),
    };
    for (entry, kind) in entries(&dir)? {
        let result = if kind == Kind::Dir {
            remove_dir(fd, &entry, &dir.rel.join(&entry))
        } else {
            // Unlinking needs write access on the parent only. Never chmod
            // a file, which could be hard-linked outside the fixture.
            at::unlinkat(fd, &entry, AtFlags::empty()).map_err(|e| {
                io::Error::new(
                    io::Error::from(e).kind(),
                    format!("{}: {e}", dir.rel.join(&entry).display()),
                )
            })
        };
        if let Err(e) = result
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
    }
    Ok(())
}

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(not(target_os = "linux"))]
fn open_dir(parent: &OwnedFd, name: &OsStr, flags: OFlags) -> io::Result<OwnedFd> {
    let fd = at::openat(parent, name, flags, Mode::empty())?;
    if at::fstat(&fd)?.st_dev != at::fstat(parent)?.st_dev {
        return Err(rustix::io::Errno::XDEV.into());
    }
    Ok(fd)
}

fn writable_dir(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    let open = || open_dir(parent, name, DIR_FLAGS);
    let fd = match open() {
        #[cfg(target_os = "macos")]
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let stat = at::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if stat.st_dev != at::fstat(parent)?.st_dev {
                return Err(rustix::io::Errno::XDEV.into());
            }
            // A mode-000 directory cannot be opened for reading yet. Darwin's
            // AT_SYMLINK_NOFOLLOW_ANY plus the trailing slash requires a real
            // directory even if the entry changes before chmodat.
            let no_links = AtFlags::from_bits_retain(0x0800);
            at::chmodat(
                parent,
                Path::new(name).join(""),
                Mode::from_raw_mode(stat.st_mode) | Mode::RWXU,
                no_links,
            )?;
            open()?
        }
        #[cfg(target_os = "linux")]
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            use std::os::fd::AsRawFd as _;
            // O_PATH pins even a mode-000 directory. fchmod rejects O_PATH
            // handles, but procfs names that same pinned inode.
            let pin = open_dir(parent, name, DIR_FLAGS | OFlags::PATH)?;
            let mode = Mode::from_raw_mode(at::fstat(&pin)?.st_mode);
            at::chmod(
                format!("/proc/self/fd/{}", pin.as_raw_fd()),
                mode | Mode::RWXU,
            )?;
            at::openat(&pin, ".", DIR_FLAGS, Mode::empty())?
        }
        result => result?,
    };
    make_writable(&fd)?;
    Ok(fd)
}

fn make_writable(fd: &OwnedFd) -> io::Result<()> {
    let mode = Mode::from_raw_mode(at::fstat(fd)?.st_mode);
    if !mode.contains(Mode::RWXU) {
        at::fchmod(fd, mode | Mode::RWXU)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_dir(parent: &OwnedFd, name: &OsStr, flags: OFlags) -> io::Result<OwnedFd> {
    use std::os::fd::AsRawFd as _;

    // A bind mount may have the same device number as its parent.
    match at::openat2(
        parent,
        name,
        flags,
        Mode::empty(),
        at::ResolveFlags::NO_XDEV,
    ) {
        Err(rustix::io::Errno::NOSYS | rustix::io::Errno::PERM) => {
            let fd = at::openat(parent, name, flags, Mode::empty())?;
            let mount_id = |fd: &OwnedFd| -> io::Result<String> {
                fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?
                    .lines()
                    .find(|line| line.starts_with("mnt_id:"))
                    .map(str::to_owned)
                    .ok_or_else(|| io::Error::other("missing mount ID"))
            };
            if mount_id(&fd)? != mount_id(parent)? {
                return Err(rustix::io::Errno::XDEV.into());
            }
            Ok(fd)
        }
        result => result.map_err(Into::into),
    }
}
