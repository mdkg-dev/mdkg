//! Ownership of disposable graph copies. Only a marker published under
//! a directory lock lets another process reclaim a copy after last close.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions, TryLockError};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use mdkg_git::walk;
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, Stat, fchmod, fstat, mkdirat, openat, statat, unlinkat,
};

use crate::refwrite::{GraphLock, LockKind, network_filesystem};
use crate::store_work;

pub const MATERIALIZED_PREFIX: &str = "mdkg-read-only-graph-";

/// Older sweepers ignore the nonnumeric version in this name.
pub fn materialized_folder(temp: &Path) -> PathBuf {
    temp.canonicalize()
        .unwrap_or_else(|_| temp.to_owned())
        .join(format!(
            "{MATERIALIZED_PREFIX}v1-{}",
            mdkg_format::Uuid7::now()
        ))
}

fn marker_name(name: &OsStr) -> Option<String> {
    let id = name
        .to_str()?
        .strip_prefix(MATERIALIZED_PREFIX)?
        .strip_prefix("v1-")?;
    (mdkg_format::Uuid7::parse(id).ok()?.version() == 7).then(|| format!(".mdkg-owner-{id}"))
}

fn invalid() -> io::Error {
    io::Error::other("unrecognized or replaced temporary graph")
}

fn parent(path: &Path) -> io::Result<(PathBuf, File)> {
    let dir = path.canonicalize()?;
    let fd = walk::open_tree(&dir, None).map_err(|_| invalid())?;
    Ok((dir, fd.into()))
}

fn named(dir: &File, name: &OsStr) -> io::Result<Stat> {
    Ok(statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?)
}

fn same(a: &Stat, b: &Stat) -> io::Result<()> {
    if (a.st_dev, a.st_ino) != (b.st_dev, b.st_ino) {
        return Err(invalid());
    }
    Ok(())
}

fn child(dir: &File, name: &OsStr) -> io::Result<File> {
    let fd = walk::open_dir_at(dir.as_fd(), Path::new(name)).map_err(|_| invalid())?;
    if fstat(&fd)?.st_dev != fstat(dir)?.st_dev {
        return Err(invalid());
    }
    Ok(fd.into())
}

fn owned(stat: &Stat) -> bool {
    stat.st_uid == rustix::process::geteuid().as_raw()
}

fn trusted(parent: &File, dir: &File) -> bool {
    [parent, dir]
        .into_iter()
        .all(|fd| matches!(network_filesystem(fd), Ok(None)))
}

fn exclusive(dir: &File) -> Result<(), TryLockError> {
    GraphLock::try_file(dir, LockKind::Exclusive)
}

const CREATE: OFlags = OFlags::WRONLY
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

/// A sweeper opens the same inode independently. Only the registry owns
/// this description, including while doctor has already dropped its Cache.
pub(crate) struct Materialized {
    pub(crate) root: PathBuf,
    pub(crate) common: PathBuf,
    parent: File,
    dir: File,
    marker: Option<String>,
}

impl Materialized {
    fn create(into: &Path, common: &Path) -> io::Result<Self> {
        let name = into.file_name().ok_or_else(invalid)?;
        let (base, parent) = parent(into.parent().ok_or_else(invalid)?)?;
        mkdirat(&parent, name, Mode::RWXU)?;
        let dir = child(&parent, name)?;
        let stat = fstat(&dir)?;
        if !owned(&stat) {
            return Err(invalid());
        }
        same(&stat, &named(&parent, name)?)?;
        if let Err(e) = fchmod(&dir, Mode::RWXU) {
            let _ = remove_empty(&parent, name, &dir);
            return Err(e.into());
        }
        Ok(Self {
            root: base.join(name),
            common: common.to_owned(),
            parent,
            dir,
            marker: None,
        })
    }

    fn publish(
        mut self,
        marker: String,
        local: bool,
        lock: impl FnOnce(&File) -> Result<(), TryLockError>,
    ) -> io::Result<Self> {
        if !local {
            return Ok(self);
        }
        match lock(&self.dir) {
            Ok(()) => {}
            Err(TryLockError::Error(_)) => return Ok(self),
            Err(TryLockError::WouldBlock) => return Err(invalid()),
        }
        let mode = Mode::RUSR | Mode::WUSR;
        let fd = openat(&self.dir, marker.as_str(), CREATE, mode).inspect_err(|_| {
            // Never clear a pre-existing entry on a marker collision.
            if let Some(name) = self.root.file_name() {
                let _ = remove_empty(&self.parent, name, &self.dir);
            }
        })?;
        fchmod(fd, mode).inspect_err(|_| {
            let _ = unlinkat(&self.dir, marker.as_str(), AtFlags::empty());
            if let Some(name) = self.root.file_name() {
                let _ = remove_empty(&self.parent, name, &self.dir);
            }
        })?;
        self.marker = Some(marker);
        Ok(self)
    }

    /// The listing already validated each relative path. Only create below
    /// the pinned leaf. In particular, never recreate a missing copy root.
    fn place(&self, path: &str, bytes: &[u8], mode: u32) -> io::Result<()> {
        let mut parts = path.split('/');
        let name = parts.next_back().ok_or_else(invalid)?;
        let mut at = self.dir.try_clone()?;
        for part in parts {
            match mkdirat(&at, part, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
            at = child(&at, OsStr::new(part))?;
        }
        let mut file = File::from(openat(&at, name, CREATE, Mode::RUSR | Mode::WUSR)?);
        file.write_all(bytes)?;
        file.sync_all()?;
        file.set_permissions(Permissions::from_mode(mode))?;
        Ok(())
    }

    pub(crate) fn remove(self) -> io::Result<()> {
        let name = self.root.file_name().ok_or_else(invalid)?;
        same(&fstat(&self.dir)?, &named(&self.parent, name)?)?;
        clear(&self.dir, self.marker.as_deref(), 0)?;
        remove_empty(&self.parent, name, &self.dir)
    }
}

/// Register only after exclusive creation. The caller's path may use a
/// symlink for the configured temporary directory, including macOS /tmp.
pub(crate) fn create<'a>(
    into: &Path,
    common: &Path,
    mut paths: impl Iterator<Item = &'a String>,
) -> io::Result<PathBuf> {
    let marker = into.file_name().and_then(marker_name).ok_or_else(invalid)?;
    if paths.any(|p| Path::new(p).starts_with(&marker)) {
        return Err(invalid());
    }
    let copy = Materialized::create(into, common)?;
    let local = trusted(&copy.parent, &copy.dir);
    let copy = copy.publish(marker, local, exclusive)?;
    let root = copy.root.clone();
    store_work::materialized_from(copy);
    Ok(root)
}

pub(crate) fn place(root: &Path, path: &str, bytes: &[u8], mode: u32) -> io::Result<()> {
    store_work::placement(root)?.place(path, bytes, mode)
}

fn private(stat: &Stat) -> bool {
    // Only setgid, inherited from a shared parent, may accompany 0700.
    owned(stat) && stat.st_mode & 0o5777 == 0o700
}

fn marker_valid(s: &Stat, dir: &Stat) -> bool {
    owned(s)
        && s.st_dev == dir.st_dev
        && FileType::from_raw_mode(s.st_mode).is_file()
        && s.st_mode & 0o7777 == 0o600
        && s.st_nlink == 1
        && s.st_size == 0
}

fn check_marker(dir: &File, name: &OsStr, marker: &File) -> io::Result<()> {
    let now = fstat(marker)?;
    same(&now, &named(dir, name)?)?;
    if !marker_valid(&now, &fstat(dir)?) {
        return Err(invalid());
    }
    Ok(())
}

fn probe(parent: &File, name: &OsStr, before_lock: impl FnOnce()) -> io::Result<()> {
    let marker = marker_name(name).ok_or_else(invalid)?;
    let dir = child(parent, name)?;
    let leaf = fstat(&dir)?;
    if !private(&leaf) || !trusted(parent, &dir) {
        return Err(invalid());
    }
    let key = OsStr::new(&marker);
    let seen = named(&dir, key)?;
    if !marker_valid(&seen, &leaf) {
        return Err(invalid());
    }
    let fd = File::from(openat(
        &dir,
        key,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )?);
    same(&seen, &fstat(&fd)?)?;
    check_marker(&dir, key, &fd)?;
    before_lock();
    exclusive(&dir).map_err(io::Error::other)?;
    same(&leaf, &named(parent, name)?)?;
    if !private(&fstat(&dir)?) {
        return Err(invalid());
    }
    check_marker(&dir, key, &fd)?;
    clear(&dir, Some(&marker), 0)?;
    remove_empty(parent, name, &dir)
}

fn names(dir: &File) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    walk::visit_names(dir.try_clone()?.into(), |n| names.push(n.to_owned()))
        .map_err(|_| invalid())?;
    Ok(names)
}

/// The directory lock remains held until the final name check and rmdir.
/// Nested failures leave the marker for the next sweep.
fn clear(dir: &File, marker: Option<&str>, depth: usize) -> io::Result<()> {
    if depth > 64 {
        return Err(invalid());
    }
    let parent = fstat(dir)?;
    for name in names(dir)? {
        if Some(name.as_os_str()) == marker.map(OsStr::new) {
            continue;
        }
        let stat = named(dir, &name)?;
        if stat.st_dev != parent.st_dev {
            return Err(invalid());
        }
        if FileType::from_raw_mode(stat.st_mode).is_dir() {
            let sub = child(dir, &name)?;
            same(&stat, &fstat(&sub)?)?;
            clear(&sub, None, depth + 1)?;
            remove_empty(dir, &name, &sub)?;
        } else {
            unlinkat(dir, &name, AtFlags::empty())?;
        }
    }
    if let Some(marker) = marker {
        unlinkat(dir, marker, AtFlags::empty())?;
    }
    Ok(())
}

fn remove_empty(parent: &File, name: &OsStr, dir: &File) -> io::Result<()> {
    same(&fstat(dir)?, &named(parent, name)?)?;
    Ok(unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

/// Reclaim abandoned v1 copies. Nothing about legacy names, PID visibility
/// or age tells us that a reader in another namespace is finished.
pub fn sweep_materialized(temp: &Path) {
    let Ok((_, parent)) = parent(temp) else {
        return;
    };
    let Ok(entries) = names(&parent) else { return };
    for name in entries {
        let _ = probe(&parent, &name, || {});
    }
}

#[cfg(test)]
mod tests;
