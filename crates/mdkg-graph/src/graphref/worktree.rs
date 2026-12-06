//! In-process validation of a registered graph checkout's admin registration
//! (`<common>/worktrees/<admin>/gitdir` <-> `<checkout>/.git`), rejecting any
//! symlinked ancestor or directory component before reading `<checkout>/.git`.

use std::fs;
use std::path::{Component, Path, PathBuf};

use super::{Error, gone};

fn plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn same_plain_dir(a: &Path, b: &Path) -> bool {
    let Ok(ma) = fs::symlink_metadata(a) else {
        return false;
    };
    let Ok(mb) = fs::symlink_metadata(b) else {
        return false;
    };
    if !ma.is_dir() || !mb.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        (ma.dev(), ma.ino()) == (mb.dev(), mb.ino())
    }
    #[cfg(not(unix))]
    {
        fs::canonicalize(a).ok() == fs::canonicalize(b).ok()
    }
}

enum StepErr {
    Symlink,
    Missing,
}

fn check_dir(path: &Path) -> Result<(), StepErr> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(m) if m.file_type().is_symlink() => Err(StepErr::Symlink),
        _ => Err(StepErr::Missing),
    }
}

/// Step lexically from `base` through `raw` (preserving relative `..` pointers
/// like Git's `worktree.useRelativePaths`), refusing any symlinked directory
/// component or ancestor before returning the path.
fn resolve_plain_path(base: &Path, raw: &str, expect_file: bool) -> Result<PathBuf, StepErr> {
    let raw_path = Path::new(raw);
    let mut cur = if raw_path.is_absolute() {
        PathBuf::new()
    } else {
        base.to_path_buf()
    };
    let comps: Vec<_> = raw_path.components().collect();
    if comps.is_empty() {
        return Err(StepErr::Missing);
    }
    for (i, comp) in comps.iter().enumerate() {
        let is_last = i + 1 == comps.len();
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                check_dir(&cur)?;
                if !cur.pop() {
                    return Err(StepErr::Missing);
                }
            }
            Component::Normal(seg) => {
                cur.push(seg);
                let is_final_file = expect_file && is_last;
                if !is_final_file {
                    check_dir(&cur)?;
                }
            }
        }
    }
    let dir_to_check = if expect_file {
        cur.parent().ok_or(StepErr::Missing)?
    } else {
        cur.as_path()
    };
    for ancestor in dir_to_check.ancestors() {
        if !ancestor.as_os_str().is_empty() {
            check_dir(ancestor)?;
        }
    }
    Ok(cur)
}

fn read_plain(path: &Path) -> Result<String, StepErr> {
    let meta = fs::symlink_metadata(path).map_err(|_| StepErr::Missing)?;
    if meta.file_type().is_symlink() {
        return Err(StepErr::Symlink);
    }
    if !meta.is_file() {
        return Err(StepErr::Missing);
    }
    // Line endings only: a path may end in a space.
    mdkg_git::read_small(path)
        .map(|s| s.trim_end_matches(['\n', '\r']).to_owned())
        .map_err(|_| StepErr::Missing)
}

fn symlink_error(admin: &str) -> Error {
    Error::new(
        "graph.identity_mismatch",
        format!("registered worktree {admin:?} points through a symlink"),
    )
}

/// Validate that `<common>/worktrees/<admin>/gitdir` and `<checkout>/.git`
/// still point at each other without crossing any symlinked directory
/// component or ancestor.
pub(super) fn registered_checkout(common: &Path, admin: &str) -> Result<PathBuf, Error> {
    let worktrees_dir = common.join("worktrees");
    let admin_dir = worktrees_dir.join(admin);
    for dir in [&worktrees_dir, &admin_dir] {
        match check_dir(dir) {
            Ok(()) => {}
            Err(StepErr::Symlink) => return Err(symlink_error(admin)),
            Err(StepErr::Missing) => return Err(gone(admin)),
        }
    }
    let gitdir = match read_plain(&admin_dir.join("gitdir")) {
        Ok(s) => s,
        Err(StepErr::Symlink) => return Err(symlink_error(admin)),
        Err(StepErr::Missing) => return Err(gone(admin)),
    };
    let dot_git = match resolve_plain_path(&admin_dir, &gitdir, true) {
        Ok(p) => p,
        Err(StepErr::Symlink) => return Err(symlink_error(admin)),
        Err(StepErr::Missing) => return Err(gone(admin)),
    };
    if dot_git.file_name().is_none_or(|n| n != ".git") {
        return Err(gone(admin));
    }
    let checkout = dot_git.parent().ok_or_else(|| gone(admin))?;
    let back = match read_plain(&dot_git) {
        Ok(s) => s,
        Err(StepErr::Symlink) => return Err(symlink_error(admin)),
        Err(StepErr::Missing) => return Err(gone(admin)),
    };
    let back = back.strip_prefix("gitdir: ").ok_or_else(|| gone(admin))?;
    let resolved_back = match resolve_plain_path(checkout, back, false) {
        Ok(p) => p,
        Err(StepErr::Symlink) => return Err(symlink_error(admin)),
        Err(StepErr::Missing) => return Err(gone(admin)),
    };
    if !plain_dir(&resolved_back) || !same_plain_dir(&resolved_back, &admin_dir) {
        return Err(gone(admin));
    }
    Ok(checkout.to_path_buf())
}
