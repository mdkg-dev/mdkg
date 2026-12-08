//! Shared file operations for format migration and localizing work.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use mdkg_format::Digest;

/// Writes `bytes` to `path` atomically: a temporary file beside it, synced,
/// then renamed over it, then the folder synced. A file that existed keeps
/// its permissions (an executable script stays executable); a new file gets
/// the process umask default.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, false)
}

/// [`write_atomic`] for private state or export artifacts (mode `0o600` on
/// Unix when creating a new file).
pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, true)
}

fn write_atomic_inner(path: &Path, bytes: &[u8], private: bool) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::other(format!(
            "refusing to write through symbolic link {}",
            path.display()
        )));
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        mdkg_format::Uuid7::now()
    ));
    let mut created = false;
    let result = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        created = true;
        f.write_all(bytes)?;
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_file()
        {
            f.set_permissions(meta.permissions())?;
        }
        f.sync_all()?;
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

/// Copies a folder tree: files (synced), folders and symbolic links (as
/// links); anything else is refused. Written to `dst.partial`, then
/// renamed to `dst`, so a copy that exists is complete.
pub fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    publish_copy(src, dst, |_| Ok(()))
}

fn copy_into(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir(dst)?;
    let mut entries: Vec<_> = fs::read_dir(src)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let target = fs::read_link(&from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &to)?;
            #[cfg(not(unix))]
            return Err(io::Error::other(format!(
                "{} is a link, which this platform can't copy",
                from.display()
            )));
        } else if kind.is_dir() {
            copy_into(&from, &to)?;
            // Best effort: some filesystems can't sync a folder.
            mdkg_format::fs::sync_dir(&to).ok();
        } else if kind.is_file() {
            fs::copy(&from, &to)?;
            File::open(&to)?.sync_all()?;
        } else {
            return Err(io::Error::other(format!(
                "{} is neither a file, a folder nor a link",
                from.display()
            )));
        }
    }
    Ok(())
}

/// The digest of a folder's whole listing: every entry's path and kind,
/// with each file's content digest and permissions and each link's
/// target, so any write, addition or removal inside shows.
pub fn inventory(dir: &Path) -> io::Result<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<u8>) -> io::Result<()> {
        let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path)?;
            let line = if meta.file_type().is_symlink() {
                format!("L {rel} {}", fs::read_link(&path)?.display())
            } else if meta.is_dir() {
                format!("D {rel}")
            } else {
                let digest = Digest::of_bytes(&fs::read(&path)?);
                #[cfg(unix)]
                let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
                #[cfg(not(unix))]
                let mode = u32::from(meta.permissions().readonly());
                format!("F {rel} {digest} {mode:o}")
            };
            out.extend_from_slice(line.as_bytes());
            out.push(0);
            if meta.is_dir() {
                walk(base, &path, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    Ok(Digest::of_bytes(&out).to_string())
}

/// Builds `dst` as a copy of `src` changed by `edit`, in `dst.partial`
/// first, then renamed: a `dst` that exists is always complete.
pub fn publish_copy(
    src: &Path,
    dst: &Path,
    edit: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let partial = partial_of(dst);
    for stale in [&partial, dst] {
        if fs::symlink_metadata(stale).is_ok() {
            fs::remove_dir_all(stale)?;
        }
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    copy_into(src, &partial)?;
    edit(&partial)?;
    // Best effort: some filesystems can't sync a folder.
    mdkg_format::fs::sync_dir(&partial).ok();
    fs::rename(&partial, dst)?;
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

/// Writes `bytes` to `dir`/`rel` (synced) as a new file, never through a
/// link: a file there is replaced (its permissions kept), a link or a
/// folder is an error, and the new file is made with `create_new`.
pub fn write_in(dir: &Path, rel: &str, bytes: &[u8]) -> io::Result<()> {
    let parent = parent_in(dir, rel, true)?.unwrap_or_else(|| dir.to_path_buf());
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let target = parent.join(name);
    let mut permissions = None;
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_file() => {
            permissions = Some(meta.permissions());
            fs::remove_file(&target)?;
        }
        Ok(_) => {
            return Err(io::Error::other(format!(
                "{} is a link or a folder, not a file",
                target.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)?;
    f.write_all(bytes)?;
    if let Some(permissions) = permissions {
        f.set_permissions(permissions)?;
    }
    f.sync_all()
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
