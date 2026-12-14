//! Shared file operations for format migration and localizing work.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use mdkg_format::Digest;
use mdkg_session::install::at::{self, Kind};

/// Syncs a temporary file beside `path`, renames it atomically over `path`,
/// then attempts to sync the folder. An existing regular file keeps its
/// permissions. A new file gets the process umask default. Refuses links
/// and other non-regular targets and propagates metadata errors except
/// `NotFound`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, false, &mut || Ok(()))
}

/// [`write_atomic`] for private state or export artifacts, with the same
/// refusal of links, other non-regular targets and metadata errors except
/// `NotFound`. On Unix a new file starts at `0o600` and a replacement
/// keeps only the old file's owner read and write bits (`mode & 0o600`).
pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, true, &mut || Ok(()))
}

/// [`write_atomic_private`] that runs `staged` between the synced
/// temporary file (with its final mode) and the rename: a fault there, as
/// a crash would, leaves the old file's bytes and mode, and its error
/// removes the temporary file.
pub fn write_atomic_private_staged(
    path: &Path,
    bytes: &[u8],
    staged: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    write_atomic_inner(path, bytes, true, staged)
}

/// The temporary file is new (`O_CREAT|O_EXCL`, never through a link at
/// its random name, so nothing there is truncated or followed). It is made
/// `0o600` when `private` or when a regular file is there to replace, and
/// keeps that until it is given its final mode. Only a new non-private
/// file takes the umask default.
fn write_atomic_inner(
    path: &Path,
    bytes: &[u8],
    private: bool,
    staged: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let replaced = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Some(meta),
        Ok(meta) if meta.is_symlink() => {
            return Err(io::Error::other(format!(
                "refusing to write through symbolic link {}",
                path.display()
            )));
        }
        Ok(_) => {
            return Err(io::Error::other(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let suffix = format!(".tmp-{}-{}", std::process::id(), mdkg_format::Uuid7::now());
    let tmp = if 1 + name.len() + suffix.len() > 255 {
        dir.join(suffix)
    } else {
        dir.join(format!(".{name}{suffix}"))
    };
    let mut created = false;
    let result = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
            if private || replaced.is_some() {
                opts.mode(0o600);
            }
        }
        let mut f = opts.open(&tmp)?;
        created = true;
        f.write_all(bytes)?;
        if let Some(meta) = &replaced {
            let mut permissions = meta.permissions();
            #[cfg(unix)]
            if private {
                use std::os::unix::fs::PermissionsExt as _;
                permissions.set_mode(permissions.mode() & 0o600);
            }
            f.set_permissions(permissions)?;
        }
        f.sync_all()?;
        staged()?;
        fs::rename(&tmp, path)?;
        // Best effort: some filesystems can't sync a folder.
        mdkg_format::fs::sync_dir(dir).ok();
        Ok(())
    })();
    if result.is_err() && created {
        fs::remove_file(&tmp).ok();
    }
    result
}

/// Copies files, folders and symbolic links (as links) to `dst` under `trusted`.
/// Other entries are refused. Backups preserve file data and permission
/// bits only. They do not preserve extended attributes, ACLs or file flags
/// or use copy-on-write clones. Files are synced before `dst.partial` is
/// renamed to `dst` (see [`publish_copy`]).
pub fn copy_tree(src: &Path, trusted: &Path, dst: &Path) -> io::Result<()> {
    publish_copy(src, trusted, dst, |_| Ok(()))
}

/// A new folder at `dst`, exactly 0700 whatever the umask.
fn private_dir(dst: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    fs::DirBuilder::new().mode(0o700).create(dst)?;
    // The umask may have narrowed it further: exactly 0700.
    fs::set_permissions(dst, fs::Permissions::from_mode(0o700))
}

/// Keep the OS error as the cause when naming a refused source entry.
#[derive(Debug)]
struct CopySource(PathBuf, io::Error);

impl std::fmt::Display for CopySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0.display(), self.1)
    }
}

impl std::error::Error for CopySource {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.1)
    }
}

fn copy_error(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), CopySource(path.to_path_buf(), e))
}

/// Copies `src` into the new folder `dst`, every folder made 0700, and
/// records the mode (`& 0o7777`) each folder is to get by its
/// path relative to the copy's root, the root (`""`) first, parents before
/// children: the mode of the folder at that path under `modes_from` (the
/// copy's source, or a tree with the same folders).
fn copy_into(
    parent: std::os::fd::BorrowedFd<'_>,
    src: &Path,
    dst: &Path,
    modes_from: &Path,
    rel: &Path,
    modes: &mut Vec<(PathBuf, u32)>,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, Mode, OFlags};
    use std::ffi::OsStr;
    use std::os::fd::AsFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    // Only the root is opened by path. All later lookups use one name
    // relative to the folder whose entries we listed.
    let name = rel.file_name().unwrap_or(src.as_os_str());
    let named = |e: rustix::io::Errno| copy_error(src, e.into());
    let seen = rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(named)?;
    #[cfg(test)]
    if !rel.as_os_str().is_empty() {
        hooks::before_read(src);
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(parent, name, flags, Mode::empty()).map_err(named)?;
    let held = rustix::fs::fstat(&fd).map_err(named)?;
    if (held.st_dev, held.st_ino) != (seen.st_dev, seen.st_ino) {
        return Err(named(rustix::io::Errno::STALE));
    }
    private_dir(dst)?;
    let from = under(modes_from, rel);
    let file = File::from(fd);
    let meta = if from == src {
        file.metadata()
    } else {
        fs::symlink_metadata(&from)
    }
    .map_err(|e| copy_error(&from, e))?;
    if !meta.is_dir() {
        return Err(io::Error::other(format!(
            "{} isn't a folder to take a mode from",
            from.display()
        )));
    }
    modes.push((rel.to_path_buf(), meta.permissions().mode() & 0o7777));
    let folder = at::Folder {
        fd: file.into(),
        rel: rel.to_path_buf(),
    };
    let listed = at::entries(&folder).map_err(|e| copy_error(src, e))?;
    for (name, kind) in &listed {
        let from = src.join(name);
        let to = dst.join(name);
        if *kind == Kind::Link {
            let target = rustix::fs::readlinkat(&folder.fd, name.as_os_str(), Vec::new())
                .map_err(|e| copy_error(&from, e.into()))?;
            std::os::unix::fs::symlink(OsStr::from_bytes(target.as_bytes()), &to)?;
        } else if *kind == Kind::Dir {
            copy_into(
                folder.fd.as_fd(),
                &from,
                &to,
                modes_from,
                &rel.join(name),
                modes,
            )?;
            // Best effort: some filesystems can't sync a folder.
            mdkg_format::fs::sync_dir(&to).ok();
        } else if *kind == Kind::File {
            #[cfg(test)]
            hooks::before_read(&from);
            let mut source = at::open_file(&folder.fd, name).map_err(|e| copy_error(&from, e))?;
            let mut target = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&to)?;
            io::copy(&mut source, &mut target)?;
            target.set_permissions(source.metadata()?.permissions())?;
            target.sync_all()?;
        } else {
            return Err(io::Error::other(format!(
                "{} is neither a file, a folder nor a link",
                from.display()
            )));
        }
    }
    check_staged_names(dst, listed)
}

/// Check the private staging tree against the pinned listing before edits.
fn check_staged_names(src: &Path, listed: Vec<(std::ffi::OsString, Kind)>) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(src)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    let names = entries.iter().map(fs::DirEntry::file_name);
    if names.ne(listed.into_iter().map(|(name, _)| name)) {
        return Err(copy_error(src, rustix::io::Errno::STALE.into()));
    }
    Ok(())
}

/// `rel` under `base`; `base` itself for the root (`""`), with no trailing
/// separator, which would follow a link there.
fn under(base: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    }
}

/// Gives each recorded folder in `root` its mode, children first and the
/// root last, through a descriptor opened without following a link. A
/// folder the edit removed is skipped. Debug builds skip `skip` (a source
/// folder's path, under `src`), as the fault hook asks.
fn restore_modes(
    src: &Path,
    root: &Path,
    modes: &[(PathBuf, u32)],
    skip: Option<&Path>,
) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags};
    for (rel, mode) in modes.iter().rev() {
        if cfg!(debug_assertions) && skip.is_some_and(|s| under(src, rel) == s) {
            continue;
        }
        let path = under(root, rel);
        let fd = match rustix::fs::open(
            &path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        };
        #[allow(
            clippy::useless_conversion,
            reason = "RawMode is u32 on Linux and u16 on macOS"
        )]
        let raw_mode = match *mode {
            0..=0o7777 => (*mode).try_into().ok(),
            _ => None,
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{}: directory mode {mode:#o} is out of range",
                    path.display()
                ),
            )
        })?;
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(raw_mode))?;
    }
    Ok(())
}

/// The first of `folders` (paths relative to `src`, as [`copy_into`]
/// records them or [`inventory_and_folders`] lists them) whose permission
/// bits (`& 0o777`) differ in `copy`. `None` when they all match. A folder
/// the edit removed from `copy`, or made something else, isn't compared.
/// Links are never followed. Reads no folder: the list says which to
/// compare.
pub fn mode_mismatch<'a>(
    src: &Path,
    copy: &Path,
    folders: impl IntoIterator<Item = &'a Path>,
) -> io::Result<Option<PathBuf>> {
    use std::os::unix::fs::PermissionsExt as _;
    for rel in folders {
        let (from, to) = (under(src, rel), under(copy, rel));
        let want = fs::symlink_metadata(&from)?.permissions().mode() & 0o777;
        match fs::symlink_metadata(&to) {
            Ok(meta) if meta.is_dir() => {
                if meta.permissions().mode() & 0o777 != want {
                    return Ok(Some(rel.to_path_buf()));
                }
            }
            // Removed by the edit, or no longer a folder: not compared.
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// A copied folder whose permission bits aren't its source's: the build
/// stops before its rename.
#[derive(Debug)]
pub struct ModeMismatch(pub PathBuf);

impl std::fmt::Display for ModeMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the copy of {} doesn't have its permissions",
            self.0.display()
        )
    }
}

impl std::error::Error for ModeMismatch {}

/// Whether `e` is a [`ModeMismatch`].
pub fn is_mode_mismatch(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<ModeMismatch>())
}

/// Whether `copy`'s `folders` have `src`'s permission bits (see
/// [`mode_mismatch`]).
pub fn modes_match(src: &Path, copy: &Path, folders: &[PathBuf]) -> io::Result<bool> {
    Ok(mode_mismatch(src, copy, folders.iter().map(PathBuf::as_path))?.is_none())
}

/// Whether `dir` is a folder (not a link to one) this process can write,
/// by its effective user and groups (`faccessat` with `AT_EACCESS` and
/// `W_OK`): a folder renamed into or out of place needs it, and so does a
/// marker removed from it afterwards. Root, and a member of a group that
/// may write a shared checkout, can; an owner who took their own write
/// permission away can't.
pub fn caller_can_write(dir: &Path) -> io::Result<bool> {
    use rustix::fs::{Access, AtFlags, CWD};
    use rustix::io::Errno;
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Ok(false);
    }
    match rustix::fs::accessat(CWD, dir, Access::WRITE_OK, AtFlags::EACCESS) {
        Ok(()) => Ok(true),
        Err(Errno::ACCESS | Errno::ROFS | Errno::PERM) => Ok(false),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", dir.display()))),
    }
}

/// Removes `path` and everything under it, never following a link (a link
/// is removed itself). `path` must lie under `trusted` (the repository's
/// top or git's common folder): `trusted` is opened as given, then each
/// folder below it down to `path` is opened from its parent's descriptor
/// without following a link, so a link anywhere on the way is refused and
/// nothing outside `trusted` is reached. Each folder this user owns that
/// this user can't read, search or write is first made exactly 0700 (it's
/// about to go), so a copy that kept a read-only or unreadable folder's
/// mode can still be removed. A missing `path` is fine.
pub fn remove_owned_tree(trusted: &Path, path: &Path) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;
    use std::path::Component;
    let invalid = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} {why} {}", path.display(), trusted.display()),
        )
    };
    let rel = path
        .strip_prefix(trusted)
        .map_err(|_| invalid("isn't under"))?;
    let mut parts = Vec::new();
    for part in rel.components() {
        match part {
            Component::Normal(name) => parts.push(name),
            _ => return Err(invalid("isn't a plain path under")),
        }
    }
    let Some(name) = parts.pop() else {
        return Err(invalid("names no folder to remove under"));
    };
    let mut dir = rustix::fs::open(
        trusted,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut at = trusted.to_path_buf();
    for part in parts {
        at.push(part);
        dir = match rustix::fs::openat(
            &dir,
            part,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(()),
            Err(e @ (Errno::LOOP | Errno::NOTDIR)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} is a link or a file, not a folder: refusing to remove {} ({e})",
                        at.display(),
                        path.display()
                    ),
                ));
            }
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", at.display()))),
        };
    }
    remove_owned_at(&dir, name)
}

/// Opens the folder `name` in `dir` without following a link. One this
/// user can't read is made exactly 0700 first when it's this user's: it
/// is checked (`lstat`) to be a folder this user owns, changed, then
/// opened without following a link and checked to be that same folder.
/// Linux can't change a mode without following a link at the leaf, so a
/// link swapped in between the check and the change could set another
/// folder of this user's (never another user's) to exactly 0700, its
/// group and other permissions dropped and its owner's granted; the open
/// after it then refuses to go on, and that folder keeps 0700.
fn open_owned_dir(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::openat(dir, name, flags, Mode::empty()) {
        Err(Errno::ACCESS) => {}
        other => return other,
    }
    let seen = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if !FileType::from_raw_mode(seen.st_mode).is_dir()
        || seen.st_uid != rustix::process::geteuid().as_raw()
    {
        return Err(Errno::ACCESS);
    }
    rustix::fs::chmodat(dir, name, Mode::from_raw_mode(0o700), AtFlags::empty())?;
    let fd = rustix::fs::openat(dir, name, flags, Mode::empty())?;
    let now = rustix::fs::fstat(&fd)?;
    if (now.st_dev, now.st_ino) != (seen.st_dev, seen.st_ino) {
        return Err(Errno::STALE);
    }
    Ok(fd)
}

/// Removes `name` in `dir`: a folder with everything in it, anything else
/// (a link included) as itself. Install's `remove_tree_at`, except that
/// each folder this user owns and can't read, search or write is first
/// made exactly 0700. Folders are listed by install's walker
/// ([`at::entries`]), which never follows a link.
fn remove_owned_at(dir: &std::os::fd::OwnedFd, name: &std::ffi::OsStr) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType, Mode};
    use rustix::io::Errno;
    let fd = match open_owned_dir(dir, name) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => {
            return match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(s) if !FileType::from_raw_mode(s.st_mode).is_dir() => {
                    rustix::fs::unlinkat(dir, name, AtFlags::empty()).map_err(Into::into)
                }
                _ => Err(e.into()),
            };
        }
    };
    let stat = rustix::fs::fstat(&fd)?;
    if stat.st_uid == rustix::process::geteuid().as_raw() && stat.st_mode & 0o700 != 0o700 {
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o700))?;
    }
    let folder = at::Folder {
        fd,
        rel: PathBuf::from(name),
    };
    for (n, kind) in at::entries(&folder)? {
        if kind == Kind::Dir {
            remove_owned_at(&folder.fd, &n)?;
        } else {
            match rustix::fs::unlinkat(&folder.fd, n.as_os_str(), AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The digest of a folder's whole listing: every entry's path and kind,
/// with each file's content digest and permissions and each link's
/// target, so any write, addition or removal inside shows. A FIFO, a
/// socket or a device is refused without being opened, a file is read
/// without following a link or blocking, and an entry that vanishes
/// between the listing and the read is an error, never skipped.
pub fn inventory(dir: &Path) -> io::Result<String> {
    Ok(inventory_and_folders(dir)?.0)
}

/// [`inventory`], with every folder in the listing by its path relative to
/// `dir`: `dir` itself (`""`) first, parents before children (the list
/// [`mode_mismatch`] takes).
pub fn inventory_and_folders(dir: &Path) -> io::Result<(String, Vec<PathBuf>)> {
    fn named(rel: &str, e: io::Error) -> io::Error {
        io::Error::new(e.kind(), format!("{rel}: {e}"))
    }
    fn walk(
        base: &Path,
        dir: &Path,
        out: &mut Vec<u8>,
        folders: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        // A folder that vanished or became unreadable since its listing is
        // named too; the root by its own path.
        let here = match dir.strip_prefix(base) {
            Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().into_owned(),
            _ => dir.display().to_string(),
        };
        let mut entries: Vec<_> = fs::read_dir(dir)
            .and_then(|list| list.collect::<Result<_, _>>())
            .map_err(|e| named(&here, e))?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).map_err(|e| named(&rel, e))?;
            let kind = meta.file_type();
            let line = if kind.is_symlink() {
                format!(
                    "L {rel} {}",
                    fs::read_link(&path).map_err(|e| named(&rel, e))?.display()
                )
            } else if kind.is_dir() {
                format!("D {rel}")
            } else if kind.is_file() {
                #[cfg(test)]
                hooks::before_read(&path);
                let bytes = read_regular_no_follow(&path).map_err(|e| named(&rel, e))?;
                let digest = Digest::of_bytes(&bytes);
                #[cfg(unix)]
                let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
                #[cfg(not(unix))]
                let mode = u32::from(meta.permissions().readonly());
                format!("F {rel} {digest} {mode:o}")
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{rel} is a special file"),
                ));
            };
            out.extend_from_slice(line.as_bytes());
            out.push(0);
            if kind.is_dir() {
                folders.push(path.strip_prefix(base).unwrap_or(&path).to_path_buf());
                walk(base, &path, out, folders)?;
            }
        }
        Ok(())
    }
    // The root is looked at without following a link, as every entry under
    // it is: a link or a file in its place is refused, never listed.
    let root = fs::symlink_metadata(dir).map_err(|e| named(&dir.display().to_string(), e))?;
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} isn't a folder (a link isn't followed)", dir.display()),
        ));
    }
    let mut out = Vec::new();
    let mut folders = vec![PathBuf::new()];
    walk(dir, dir, &mut out, &mut folders)?;
    Ok((Digest::of_bytes(&out).to_string(), folders))
}

/// Reads a regular file without following a symbolic link at the leaf,
/// and without blocking on a FIFO: opened `O_NONBLOCK` and refused unless
/// `fstat` says it's a regular file.
#[cfg(unix)]
pub(crate) fn read_regular_no_follow(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read as _;

    let mut file = mdkg_format::fs::open_regular(path)?.ok_or(io::ErrorKind::NotFound)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Reads a regular file without following a symbolic link at the leaf.
#[cfg(not(unix))]
pub(crate) fn read_regular_no_follow(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is a symbolic link or not a regular file",
        ));
    }
    fs::read(path)
}

/// Test hooks, on this thread only: a closure run between an entry's
/// classification and its read, and one run after a copy's modes are
/// restored.
#[cfg(test)]
pub(crate) mod hooks {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn FnMut(&Path)>;

    type Fail = Box<dyn FnMut(&Path) -> std::io::Result<()>>;

    thread_local! {
        static BEFORE_READ: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static AFTER_MODES: RefCell<Option<Fail>> = const { RefCell::new(None) };
    }

    /// Runs `hook` on each copy `publish_copy` builds, after its folders'
    /// modes are restored and before they're checked; an error fails the
    /// build there. Until the guard drops.
    pub(crate) fn set_after_modes(
        hook: impl FnMut(&Path) -> std::io::Result<()> + 'static,
    ) -> Reset {
        AFTER_MODES.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        Reset
    }

    pub(super) fn after_modes(path: &Path) -> std::io::Result<()> {
        AFTER_MODES.with(|h| match h.borrow_mut().as_mut() {
            Some(hook) => hook(path),
            None => Ok(()),
        })
    }

    /// Runs before each file read and before descending into a copied folder.
    pub(crate) fn set_before_read(hook: impl FnMut(&Path) + 'static) -> Reset {
        BEFORE_READ.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        Reset
    }

    pub(crate) struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            BEFORE_READ.with(|h| *h.borrow_mut() = None);
            AFTER_MODES.with(|h| *h.borrow_mut() = None);
        }
    }

    pub(super) fn before_read(path: &Path) {
        BEFORE_READ.with(|h| {
            if let Some(hook) = h.borrow_mut().as_mut() {
                hook(path);
            }
        });
    }

    /// Makes a FIFO at `path` with `mkfifo`.
    #[cfg(unix)]
    pub(crate) fn mkfifo(path: &Path) {
        let made = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo");
        assert!(made.success(), "mkfifo {}", path.display());
    }

    /// Runs `f` on a thread and waits at most five seconds for it. On
    /// timeout it opens each FIFO in `fifos` for writing (without
    /// blocking), which releases a reader stuck opening one, then fails.
    #[cfg(unix)]
    pub(crate) fn within_deadline<T: Send + 'static>(
        fifos: &[std::path::PathBuf],
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::os::unix::fs::OpenOptionsExt as _;
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(f()).ok();
        });
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(value) => {
                worker.join().expect("worker");
                value
            }
            Err(_) => {
                for fifo in fifos {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
                        .open(fifo)
                        .ok();
                }
                panic!("blocked past the five-second deadline");
            }
        }
    }
}

/// Builds `dst` as a copy of `src` changed by `edit`, in `dst.partial`
/// first, then renamed: a `dst` that exists is always complete. Every
/// folder is built 0700, so `edit` can change a read-only one; after the
/// edit each source folder gets its source's mode back (children first),
/// and the copy is checked against the source before the rename. A leftover
/// `dst.partial` or `dst` is removed first, read-only folders and all,
/// through no link below `trusted` (see [`remove_owned_tree`]).
pub fn publish_copy(
    src: &Path,
    trusted: &Path,
    dst: &Path,
    edit: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    publish_copy_faulted(src, trusted, dst, None, edit)
}

/// [`publish_copy`], with the migration's fault hook: debug builds leave
/// the copy of the source folder `skip_mode` (its path under `src`) at
/// 0700, so the mode check fails.
pub fn publish_copy_faulted(
    src: &Path,
    trusted: &Path,
    dst: &Path,
    skip_mode: Option<&Path>,
    edit: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    build_copy(src, src, trusted, dst, skip_mode, edit)
}

/// [`publish_copy`] whose folders get the modes of `modes_from`'s folders
/// instead of `src`'s, and are checked against them: a tree with the same
/// folders (localize stages from its backup but keeps the live graph's
/// modes, which the owner may have changed since the backup was made).
pub fn publish_copy_with_modes_of(
    src: &Path,
    modes_from: &Path,
    trusted: &Path,
    dst: &Path,
    edit: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    build_copy(src, modes_from, trusted, dst, None, edit)
}

fn build_copy(
    src: &Path,
    modes_from: &Path,
    trusted: &Path,
    dst: &Path,
    skip_mode: Option<&Path>,
    edit: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let partial = partial_of(dst);
    for stale in [&partial, dst] {
        if fs::symlink_metadata(stale).is_ok() {
            remove_owned_tree(trusted, stale)?;
        }
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut modes = Vec::new();
    let built = (|| {
        copy_into(
            rustix::fs::CWD,
            src,
            &partial,
            modes_from,
            Path::new(""),
            &mut modes,
        )?;
        edit(&partial)?;
        restore_modes(modes_from, &partial, &modes, skip_mode)?;
        #[cfg(test)]
        hooks::after_modes(&partial)?;
        if let Some(rel) =
            mode_mismatch(modes_from, &partial, modes.iter().map(|(r, _)| r.as_path()))?
        {
            return Err(io::Error::other(ModeMismatch(under(modes_from, &rel))));
        }
        // Best effort: some filesystems can't sync a folder.
        mdkg_format::fs::sync_dir(&partial).ok();
        fs::rename(&partial, dst)
    })();
    if let Err(e) = built {
        // Best effort: the next attempt removes whatever is left.
        if fs::symlink_metadata(&partial).is_ok() {
            remove_owned_tree(trusted, &partial).ok();
        }
        return Err(e);
    }
    if let Some(parent) = dst.parent() {
        // Best effort: some filesystems can't sync a folder.
        mdkg_format::fs::sync_dir(parent).ok();
    }
    Ok(())
}

/// Where a folder is built before it's published.
pub fn partial_of(dst: &Path) -> PathBuf {
    let mut name = dst
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".partial");
    dst.with_file_name(name)
}

/// The folder `rel`'s file goes in, under `dir`, each folder on the way
/// made (when `make`) or checked: a link or a file where a folder belongs
/// is an error, so nothing is ever written or removed through a link.
/// `None` when a folder is missing and `make` is unset.
fn parent_in(dir: &Path, rel: &str, make: bool) -> io::Result<Option<PathBuf>> {
    let mut at = dir.to_path_buf();
    let mut parts: Vec<&str> = rel.split('/').collect();
    parts.pop();
    for part in parts {
        if matches!(part, "" | "." | "..") {
            return Err(io::Error::other(format!(
                "{rel} isn't a plain relative path"
            )));
        }
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "{} is a link or a file, not a folder",
                    at.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && make => fs::create_dir(&at)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(Some(at))
}

/// Atomically writes `bytes` to `dir`/`rel`, keeping a replaced file's
/// permissions. A link anywhere on the way or a non-file is an error.
pub fn write_in(dir: &Path, rel: &str, bytes: &[u8]) -> io::Result<()> {
    let parent = parent_in(dir, rel, true)?.unwrap_or_else(|| dir.to_path_buf());
    let name = rel.rsplit('/').next().unwrap_or(rel);
    write_atomic(&parent.join(name), bytes)
}

/// Removes the file `dir`/`rel`, if it's there, never through a link in
/// the folders above it (a link itself is removed, not what it names).
pub fn remove_in(dir: &Path, rel: &str) -> io::Result<()> {
    let Some(parent) = parent_in(dir, rel, false)? else {
        return Ok(());
    };
    match fs::remove_file(parent.join(rel.rsplit('/').next().unwrap_or(rel))) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Exchanges two paths in one step: after it, each names what the other
/// did. Both must exist on the same filesystem.
pub fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE).map_err(io::Error::from)?;
    if let Some(parent) = a.parent() {
        // Best effort: some filesystems can't sync a folder.
        mdkg_format::fs::sync_dir(parent).ok();
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::hooks::{mkfifo, set_after_modes, set_before_read, within_deadline};
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// The permission bits of `path`, not following a link.
    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path)
            .expect("mode")
            .permissions()
            .mode()
            & 0o777
    }

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    }

    #[test]
    fn write_in_accepts_a_230_byte_name() {
        let dir = temp("long-name");
        let name = "x".repeat(230);
        write_in(&dir, &name, b"old").expect("create");
        write_in(&dir, &name, b"new").expect("replace");
        assert_eq!(fs::read(dir.join(name)).expect("read"), b"new");
        cleanup(&dir);
    }

    #[test]
    fn write_in_preserves_modes_and_private_writes_clamp_them() {
        let dir = temp("write-modes");
        let path = dir.join("file");
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).expect("link");
        for bits in [0o600, 0o400, 0o644, 0o755] {
            write_in(&dir, "file", b"old").expect("prepare");
            chmod(&path, bits);
            write_in(&dir, "file", b"new").expect("replace");
            assert_eq!(fs::read(&path).expect("read"), b"new");
            assert_eq!(mode(&path), bits);
            write_atomic_private(&path, b"private").expect("private");
            assert_eq!(mode(&path), bits & 0o600);
            write_in(&dir, "link", b"replacement").expect_err("refuse link");
            assert_eq!(fs::read_link(&link).expect("link intact"), path);
            assert_eq!(fs::read(&path).expect("target intact"), b"private");
            assert_eq!(mode(&path), bits & 0o600);
        }
        cleanup(&dir);
    }

    /// A source tree under umask 022: a 0700 root, `team` 0750, `team/ro`
    /// 0500 holding `node.md`, and `open` 0755.
    fn moded_source(dir: &Path) -> PathBuf {
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
        let src = dir.join("src");
        fs::create_dir_all(src.join("team/ro")).expect("tree");
        fs::create_dir(src.join("open")).expect("open");
        fs::write(src.join("team/ro/node.md"), "node").expect("node");
        fs::write(src.join("top.md"), "top").expect("top");
        chmod(&src.join("team/ro"), 0o500);
        chmod(&src.join("team"), 0o750);
        chmod(&src.join("open"), 0o755);
        chmod(&src, 0o700);
        src
    }

    /// Every folder under `root` (itself included) with its mode, parents
    /// first, by the inventory's listing.
    fn folder_modes(root: &Path) -> Vec<(PathBuf, u32)> {
        let (_, folders) = inventory_and_folders(root).expect("list");
        folders
            .into_iter()
            .map(|rel| {
                let m = mode(&under(root, &rel));
                (rel, m)
            })
            .collect()
    }

    #[test]
    fn restore_modes_refuses_out_of_range_bits_and_restores_valid_bits() {
        let dir = temp("restore-mode");
        let path = dir.join("folder");
        private_dir(&path).expect("private folder");
        for invalid in [0o10_750, 0o200_750] {
            let err = restore_modes(&dir, &dir, &[("folder".into(), invalid)], None)
                .expect_err("out-of-range mode");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(
                err.to_string().contains(&path.display().to_string()),
                "{err}"
            );
            assert!(err.to_string().contains(&format!("{invalid:#o}")), "{err}");
            assert_eq!(mode(&path), 0o700);
        }
        restore_modes(&dir, &dir, &[("folder".into(), 0o750)], None).expect("restore mode");
        assert_eq!(mode(&path), 0o750);
        cleanup(&dir);
    }

    #[test]
    fn a_copy_is_built_private_edited_then_given_its_source_modes() {
        let dir = temp("modes");
        let src = moded_source(&dir);
        let dst = dir.join("dst");
        let before = folder_modes(&src);
        publish_copy(&src, &dir, &dst, |partial| {
            // Between the copy and the edit: every folder exactly 0700.
            for (rel, m) in folder_modes(partial) {
                assert_eq!(m, 0o700, "{} under umask 022", rel.display());
            }
            // The edit reaches into the read-only folder, and adds one.
            fs::write(partial.join("team/ro/new.md"), "new")?;
            fs::remove_file(partial.join("team/ro/node.md"))?;
            fs::create_dir(partial.join("team/ro/added"))
        })
        .expect("publish");
        let mut after = folder_modes(&dst);
        // A folder the edit added keeps the umask's mode under its
        // restored (read-only) parent.
        let added = after
            .iter()
            .position(|(rel, _)| rel == Path::new("team/ro/added"))
            .expect("added");
        assert_eq!(after.remove(added).1, 0o755);
        assert_eq!(after, before, "every source folder has its source's mode");
        assert_eq!(mode(&dst.join("team/ro")), 0o500);
        assert_eq!(
            fs::read_to_string(dst.join("team/ro/new.md")).expect("new"),
            "new"
        );
        assert!(!dst.join("team/ro/node.md").exists());
        assert!(!partial_of(&dst).exists());
        assert_eq!(folder_modes(&src), before, "the source is untouched");
        // A plain copy (the backup) keeps the inventory: same tree, same digest.
        let backup = dir.join("backup");
        copy_tree(&src, &dir, &backup).expect("copy");
        assert_eq!(inventory(&backup).expect("b"), inventory(&src).expect("s"));
        assert_eq!(folder_modes(&backup), before);
        cleanup(&dir);
    }

    #[test]
    fn a_folder_whose_mode_didnt_come_back_fails_before_the_rename() {
        let dir = temp("skip");
        let src = moded_source(&dir);
        let dst = dir.join("dst");
        let before = folder_modes(&src);
        let skip = src.join("team");
        let e = publish_copy_faulted(&src, &dir, &dst, Some(&skip), |_| Ok(()))
            .expect_err("the 0750 folder stayed 0700");
        assert!(
            e.to_string().contains("team doesn't have its permissions"),
            "{e}"
        );
        assert!(!dst.exists(), "never renamed into place");
        assert!(!partial_of(&dst).exists(), "the failed build is removed");
        assert_eq!(folder_modes(&src), before);
        let (_, folders) = inventory_and_folders(&src).expect("listing");
        assert!(modes_match(&src, &src, &folders).expect("same"));
        cleanup(&dir);
    }

    #[test]
    fn a_build_that_failed_after_its_modes_came_back_is_rebuilt() {
        let dir = temp("retry");
        let src = moded_source(&dir);
        let dst = dir.join("dst");
        // A failure once the modes are back: a read-only folder is inside.
        let failed = {
            let _reset = set_after_modes(|partial| {
                assert_eq!(mode(&partial.join("team/ro")), 0o500);
                Err(io::Error::other("injected"))
            });
            publish_copy(&src, &dir, &dst, |_| Ok(()))
        };
        assert!(
            failed
                .expect_err("injected")
                .to_string()
                .contains("injected")
        );
        publish_copy(&src, &dir, &dst, |_| Ok(())).expect("the next attempt");
        assert_eq!(folder_modes(&dst), folder_modes(&src));
        // A build stopped dead (nothing removed it) and a stale copy, each
        // holding a read-only folder: the next attempt removes both.
        let partial = partial_of(&dst);
        fs::create_dir_all(partial.join("ro")).expect("stale");
        fs::write(partial.join("ro/x"), "x").expect("x");
        chmod(&partial.join("ro"), 0o500);
        chmod(&partial, 0o500);
        chmod(&dst.join("team/ro"), 0o500);
        chmod(&dst, 0o500);
        publish_copy(&src, &dir, &dst, |_| Ok(())).expect("over the leftovers");
        assert!(!partial.exists());
        assert_eq!(folder_modes(&dst), folder_modes(&src));
        cleanup(&dir);
    }

    #[test]
    fn remove_owned_tree_opens_read_only_folders_and_never_follows_links() {
        let dir = temp("remove");
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("keep")).expect("outside");
        fs::write(outside.join("keep/x"), "x").expect("x");
        chmod(&outside.join("keep"), 0o500);
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("a/b")).expect("tree");
        fs::write(tree.join("a/b/f"), "f").expect("f");
        std::os::unix::fs::symlink(&outside, tree.join("a/link")).expect("link");
        chmod(&tree.join("a/b"), 0o500);
        chmod(&tree.join("a"), 0o500);
        chmod(&tree, 0o500);
        remove_owned_tree(&dir, &tree).expect("remove");
        assert!(fs::symlink_metadata(&tree).is_err());
        assert_eq!(
            fs::read_to_string(outside.join("keep/x")).expect("kept"),
            "x"
        );
        assert_eq!(mode(&outside.join("keep")), 0o500, "not followed");
        // A link at the top is removed itself; a missing path is fine.
        std::os::unix::fs::symlink(&outside, dir.join("top")).expect("top");
        remove_owned_tree(&dir, &dir.join("top")).expect("link");
        assert!(outside.join("keep/x").exists());
        remove_owned_tree(&dir, &dir.join("missing")).expect("missing");
        cleanup(&dir);
    }

    /// Removes a test's folder, read-only folders and all.
    fn cleanup(dir: &Path) {
        remove_owned_tree(&std::env::temp_dir(), dir).expect("cleanup");
    }

    #[test]
    fn remove_owned_tree_refuses_a_link_on_the_way_and_leaves_its_target() {
        let dir = temp("linked-ancestor");
        // `linked` leads to `real`, which holds the victim: a read-only
        // folder and a file.
        let victim = dir.join("real/victim");
        fs::create_dir_all(victim.join("ro")).expect("victim");
        fs::write(victim.join("ro/x"), "x").expect("x");
        chmod(&victim.join("ro"), 0o500);
        std::os::unix::fs::symlink(dir.join("real"), dir.join("linked")).expect("link");
        let e = remove_owned_tree(&dir, &dir.join("linked/victim")).expect_err("a linked ancestor");
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
        assert!(e.to_string().contains("is a link or a file"), "{e}");
        assert_eq!(fs::read_to_string(victim.join("ro/x")).expect("kept"), "x");
        assert_eq!(mode(&victim.join("ro")), 0o500, "nothing widened");
        // Deeper down the same, and a path outside the trusted folder or
        // climbing out of it is refused before anything is opened.
        std::os::unix::fs::symlink(&victim, dir.join("real/again")).expect("link");
        remove_owned_tree(&dir, &dir.join("real/again/ro")).expect_err("a deeper link");
        remove_owned_tree(&dir.join("real"), &dir.join("linked/victim"))
            .expect_err("not under the trusted folder");
        remove_owned_tree(&dir, &dir.join("real/../real/victim")).expect_err("climbs");
        assert!(victim.join("ro/x").exists());
        cleanup(&dir);
    }

    #[test]
    fn remove_owned_tree_removes_folders_this_user_cant_read() {
        let dir = temp("unreadable");
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("a/b")).expect("tree");
        fs::write(tree.join("a/b/f"), "f").expect("f");
        fs::write(tree.join("a/g"), "g").expect("g");
        chmod(&tree.join("a/b"), 0o000);
        chmod(&tree.join("a"), 0o300);
        chmod(&tree, 0o100);
        remove_owned_tree(&dir, &tree).expect("remove");
        assert!(fs::symlink_metadata(&tree).is_err());
        cleanup(&dir);
    }

    #[test]
    fn a_folder_inventory_cant_list_is_named() {
        if rustix::process::geteuid().is_root() {
            return; // root lists any folder
        }
        let dir = temp("unlistable");
        fs::create_dir_all(dir.join("work/sub")).expect("tree");
        fs::write(dir.join("work/sub/a.md"), "a").expect("a");
        chmod(&dir.join("work/sub"), 0o000);
        let e = inventory(&dir).expect_err("unlistable");
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        assert!(e.to_string().starts_with("work/sub: "), "{e}");
        chmod(&dir.join("work/sub"), 0o700);
        fs::remove_dir_all(dir.join("work/sub")).expect("rm");
        let e = inventory(&dir.join("gone")).expect_err("a missing root");
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        assert!(e.to_string().contains("gone"), "{e}");
        cleanup(&dir);
    }

    #[test]
    fn inventory_refuses_a_linked_or_file_root_without_following_it() {
        let dir = temp("linked-root");
        fs::create_dir_all(dir.join("target")).expect("target");
        fs::write(dir.join("target/a.md"), "a").expect("a");
        std::os::unix::fs::symlink(dir.join("target"), dir.join("link")).expect("link");
        fs::write(dir.join("file"), "f").expect("file");
        for root in [dir.join("link"), dir.join("file")] {
            let e = inventory(&root).expect_err("not a folder");
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
            assert!(e.to_string().contains("isn't a folder"), "{e}");
        }
        assert!(inventory(&dir.join("target")).is_ok());
        cleanup(&dir);
    }

    #[test]
    fn a_folder_counts_as_writable_when_this_process_can_write_it() {
        let dir = temp("writable");
        chmod(&dir, 0o700);
        assert!(caller_can_write(&dir).expect("0700"));
        fs::write(dir.join("f"), "f").expect("f");
        assert!(!caller_can_write(&dir.join("f")).expect("a file"));
        std::os::unix::fs::symlink(&dir, dir.join("link")).expect("link");
        assert!(!caller_can_write(&dir.join("link")).expect("a link to a folder"));
        // Its owner took their write permission away: only root still can.
        chmod(&dir, 0o500);
        let root = rustix::process::geteuid().is_root();
        assert_eq!(caller_can_write(&dir).expect("0500"), root);
        // Group write doesn't help the owner, whose own bits decide.
        chmod(&dir, 0o570);
        assert_eq!(caller_can_write(&dir).expect("0570"), root);
        chmod(&dir, 0o700);
        // Another user's folder this user may write (a sticky shared
        // temporary folder, as a group-writable shared checkout would be)
        // counts: no ownership is required.
        for shared in ["/tmp", "/var/tmp"].map(Path::new) {
            use std::os::unix::fs::MetadataExt as _;
            let Ok(meta) = fs::symlink_metadata(shared) else {
                continue;
            };
            if meta.is_dir()
                && meta.uid() != rustix::process::geteuid().as_raw()
                && meta.mode() & 0o002 != 0
            {
                assert!(
                    caller_can_write(shared).expect("shared"),
                    "{}",
                    shared.display()
                );
            }
        }
        cleanup(&dir);
    }

    #[test]
    fn modes_are_compared_only_for_the_listed_folders() {
        let dir = temp("listed");
        let src = moded_source(&dir);
        let copy = dir.join("copy");
        copy_tree(&src, &dir, &copy).expect("copy");
        let (_, folders) = inventory_and_folders(&copy).expect("listing");
        assert_eq!(folders[0], PathBuf::new(), "the root first");
        let listed = || folders.iter().map(PathBuf::as_path);
        assert!(modes_match(&src, &copy, &folders).expect("same"));
        chmod(&copy.join("team/ro"), 0o700);
        assert_eq!(
            mode_mismatch(&src, &copy, listed()).expect("differs"),
            Some(PathBuf::from("team/ro"))
        );
        // A folder left off the list isn't compared; one gone from the
        // copy isn't either.
        let without: Vec<_> = folders
            .iter()
            .filter(|r| !r.ends_with("ro"))
            .cloned()
            .collect();
        assert!(modes_match(&src, &copy, &without).expect("unlisted"));
        chmod(&copy.join("team/ro"), 0o500);
        remove_owned_tree(&dir, &copy.join("team/ro")).expect("rm");
        assert!(modes_match(&src, &copy, &folders).expect("removed"));
        cleanup(&dir);
    }

    #[test]
    fn a_folder_made_accessible_for_removal_gets_exactly_0700() {
        if rustix::process::geteuid().is_root() {
            return; // root opens any folder, so none is changed
        }
        let dir = temp("exact");
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("a")).expect("tree");
        // Unreadable by its owner but open to the group and others: the
        // change grants the owner and drops the rest.
        chmod(&tree.join("a"), 0o077);
        let top = rustix::fs::open(
            &tree,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
            rustix::fs::Mode::empty(),
        )
        .expect("open");
        let fd = open_owned_dir(&top, std::ffi::OsStr::new("a")).expect("opened");
        assert_eq!(
            rustix::fs::fstat(&fd).expect("stat").st_mode & 0o7777,
            0o700
        );
        drop((fd, top));
        cleanup(&dir);
    }

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mdkg-migfs-{name}-{}", mdkg_format::Uuid7::now()));
        fs::create_dir_all(&dir).expect("temp");
        dir
    }

    #[test]
    fn a_normal_tree_lists_byte_for_byte_as_before() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp("golden");
        fs::create_dir(dir.join("a")).expect("a");
        fs::write(dir.join("a/x"), "x").expect("x");
        fs::set_permissions(dir.join("a/x"), fs::Permissions::from_mode(0o644)).expect("chmod");
        std::os::unix::fs::symlink("a/x", dir.join("l")).expect("link");
        let x = Digest::of_bytes(b"x");
        let listing = format!("D a\0F a/x {x} 100644\0L l a/x\0");
        assert_eq!(
            inventory(&dir).expect("inventory"),
            Digest::of_bytes(listing.as_bytes()).to_string()
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_fifo_or_a_socket_is_refused_without_being_opened() {
        let dir = temp("special");
        fs::create_dir(dir.join("work")).expect("work");
        fs::write(dir.join("work/a.md"), "a").expect("a");
        let fifo = dir.join("work/pipe");
        mkfifo(&fifo);
        let at = dir.clone();
        let e = within_deadline(std::slice::from_ref(&fifo), move || inventory(&at))
            .expect_err("a writerless FIFO");
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(e.to_string().contains("work/pipe is a special file"), "{e}");
        fs::remove_file(&fifo).expect("rm fifo");
        let socket = dir.join("work/sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("socket");
        let e = inventory(&dir).expect_err("a socket");
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(e.to_string().contains("work/sock is a special file"), "{e}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copy_tree_refuses_a_swapped_folder() {
        for link in [true, false] {
            let dir = temp("folder-swap");
            let src = dir.join("src");
            let dst = dir.join("backup");
            fs::create_dir_all(src.join("sub")).expect("source");
            fs::create_dir(dir.join("outside")).expect("outside");
            fs::write(dir.join("outside/file"), b"outside").expect("file");
            let _reset = set_before_read(move |path| {
                assert!(path.ends_with("sub"));
                fs::rename(path, path.with_file_name("original")).expect("move");
                if link {
                    std::os::unix::fs::symlink("../outside", path).expect("link");
                } else {
                    fs::create_dir(path).expect("different folder");
                }
            });
            let err = copy_tree(&src, &dir, &dst).expect_err("folder replaced after listing");
            assert!(err.to_string().contains("src/sub"), "{err}");
            assert!(!dst.exists() && !partial_of(&dst).exists());
            cleanup(&dir);
        }
    }

    #[test]
    fn copy_tree_refuses_swapped_symlinks_and_fifos() {
        let dir = temp("copy-swap");
        fs::create_dir(dir.join("src")).expect("source");
        fs::write(dir.join("outside"), b"outside").expect("target");
        let file = dir.join("src/file");
        let dst = dir.join("backup");
        for fifo in [false, true] {
            fs::write(&file, b"original").expect("file");
            let root = dir.clone();
            let err = within_deadline(std::slice::from_ref(&file), move || {
                let _reset = set_before_read(move |path| {
                    fs::remove_file(path).expect("remove listed file");
                    if fifo {
                        mkfifo(path);
                    } else {
                        std::os::unix::fs::symlink("../outside", path).expect("link");
                    }
                });
                copy_tree(&root.join("src"), &root, &root.join("backup"))
            })
            .expect_err("swapped after listing");
            assert!(err.to_string().contains("src/file"), "{err}");
            let cause = err
                .get_ref()
                .and_then(|e| e.source())
                .and_then(|e| e.downcast_ref::<io::Error>())
                .expect("original source error");
            assert_eq!(err.kind(), cause.kind());
            if fifo {
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
            } else {
                let expected = rustix::io::Errno::LOOP.raw_os_error();
                assert_eq!(cause.raw_os_error(), Some(expected));
                assert!(file.is_symlink());
            }
            assert!(!dst.exists() && !partial_of(&dst).exists());
            fs::remove_file(&file).expect("remove replacement");
        }
        cleanup(&dir);
    }

    /// Runs inventory of `dir` with `swap` applied to `file` between its
    /// classification and its read, under the deadline.
    fn swapped_inventory(
        dir: &Path,
        file: &Path,
        swap: impl Fn(&Path) + Send + 'static,
    ) -> io::Error {
        let (dir, at) = (dir.to_path_buf(), file.to_path_buf());
        within_deadline(&[file.to_path_buf()], move || {
            let _reset = set_before_read(move |p| {
                if p == at {
                    fs::remove_file(p).expect("rm");
                    swap(p);
                }
            });
            inventory(&dir)
        })
        .expect_err("swapped after the listing")
    }

    #[test]
    fn a_file_swapped_for_a_fifo_or_a_link_after_listing_is_refused() {
        let dir = temp("swap");
        let file = dir.join("a.md");
        fs::write(&file, "a").expect("a");
        fs::write(dir.join("outside"), "secret").expect("outside");
        // A FIFO in its place, between the lstat and the open: refused
        // without blocking.
        let e = swapped_inventory(&dir, &file, mkfifo);
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
        assert!(e.to_string().starts_with("a.md: "), "{e}");
        fs::remove_file(&file).expect("rm fifo");
        fs::write(&file, "a").expect("a again");
        // A link in its place: never followed.
        let target = dir.join("outside");
        let e = swapped_inventory(&dir, &file, move |p| {
            std::os::unix::fs::symlink(&target, p).expect("link");
        });
        assert!(e.to_string().starts_with("a.md: "), "{e}");
        fs::remove_file(&file).expect("rm link");
        fs::write(&file, "a").expect("a again");
        // Gone between the listing and the read: an error, not a skip.
        let e = swapped_inventory(&dir, &file, |_| {});
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        assert!(e.to_string().starts_with("a.md: "), "{e}");
        fs::remove_dir_all(&dir).ok();
    }
}
