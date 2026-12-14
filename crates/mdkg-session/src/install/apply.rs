//! Applying an install plan: every path checked before anything is
//! written (where it lands, links, shared and secret landings), the
//! changes staged and applied by handle, and the plan recorded for
//! `install --undo` around them ([`execute`]), under the undo record's
//! lock ([`lock_undo`]).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::mirrors::refuse_mirror_link;
use super::record::{record_after, record_before};
use super::{
    CODE_READ, CODE_WRITE, Content, Op, Planned, at, file_error, files_under, inside, rel,
    same_file, sha256, tree, unmergeable,
};
use crate::error::RunError;
use mdkg_format::diag::Code;

/// Where a planned path really leads, checked before anything is written:
/// every folder on the way must be a folder in the project (a symlinked
/// mirror pointing outside it is refused), or a file this install removes
/// first; a symlinked file must resolve inside the project (a dangling
/// AGENTS.md link is refused, not silently created).
pub(crate) fn check_destination(
    root: &Path,
    canon_root: &Path,
    path: &Path,
    removed: &[PathBuf],
) -> Result<(), RunError> {
    let refuse = |why: &str| Err(unmergeable(root, path, why));
    let mut ancestors: Vec<&Path> = path
        .ancestors()
        .skip(1)
        .take_while(|a| a.starts_with(root) && *a != root)
        .collect();
    ancestors.reverse();
    for a in ancestors {
        match fs::symlink_metadata(a) {
            Ok(m) if m.file_type().is_symlink() => match fs::canonicalize(a) {
                Ok(t) if t.is_dir() && t.starts_with(canon_root) => {}
                Ok(t) if t.is_dir() => {
                    return refuse("is under a folder linked outside the project");
                }
                _ => return refuse("is under a dangling or non-folder link"),
            },
            Ok(m) if m.is_dir() => {}
            Ok(_) if removed.iter().any(|r| r == a) => {}
            Ok(_) => return refuse("is under a file where a folder should be"),
            Err(_) => {}
        }
    }
    if let Ok(m) = fs::symlink_metadata(path)
        && m.file_type().is_symlink()
    {
        match fs::canonicalize(path) {
            Ok(t) if t.starts_with(canon_root) => {}
            Ok(_) => return refuse("is a link to a file outside the project"),
            Err(_) => {
                // The target comes from the repository: no control
                // characters reach the terminal.
                let target = fs::read_link(path)
                    .map(|t| crate::digest::clean(&t.display().to_string()))
                    .unwrap_or_default();
                return Err(unmergeable(
                    root,
                    path,
                    &format!("is a link to {target}, which doesn't exist"),
                )
                .with_hint(format!(
                    "replace the link {} with a file, then run install again",
                    rel(root, path)
                )));
            }
        }
    }
    if lands_in_git(canon_root, path) {
        return refuse("leads into a .git folder");
    }
    refuse_mirror_link(root, path)
}

/// Whether a write to `path` would land in a `.git` folder of the project
/// (the main checkout's git folder is inside it), through any link on the
/// way.
pub(crate) fn lands_in_git(canon_root: &Path, path: &Path) -> bool {
    landing(canon_root, path).is_some_and(|r| {
        r.components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
    })
}

/// Where a write to `path` really lands, relative to the project, through
/// any link on the way: the deepest part that exists, resolved, and the
/// rest as named. `None` outside the project.
pub(crate) fn landing(canon_root: &Path, path: &Path) -> Option<PathBuf> {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = fs::canonicalize(existing) {
            let full = rest.iter().rev().fold(real, |a, n| a.join(n));
            return full.strip_prefix(canon_root).ok().map(Path::to_path_buf);
        }
        match (existing.parent(), existing.file_name()) {
            (Some(up), Some(name)) => {
                rest.push(name);
                existing = up;
            }
            _ => return None,
        }
    }
}

/// Refuses a write that would split a user's file from its other hard
/// links (orchestrator, 2026-10-21). What counts is where the write lands:
/// a mirror file linked to a user's file is the user's. Mirror files are
/// install's own, so a rename simply cuts their extra links. Only a write:
/// removing one name leaves the others as they were.
pub(crate) fn refuse_linked(root: &Path, canon_root: &Path, p: &Planned) -> Result<(), RunError> {
    if let Op::Write(..) = p.op
        && let Ok(lands) = fs::canonicalize(&p.path)
        && !owned(canon_root, &lands)
        && linked_elsewhere(&lands)
    {
        let at = if lands.starts_with(canon_root) {
            lands.clone()
        } else {
            p.path.clone()
        };
        let name = rel(canon_root, &at);
        let why = if name == rel(root, &p.path) {
            "has other hard links".to_string()
        } else {
            format!("leads to {name}, which has other hard links")
        };
        return Err(unmergeable(root, &p.path, &why).with_hint(format!(
            "replace {name} with a plain copy, or make the other names symlinks to it, then \
             run install again"
        )));
    }
    Ok(())
}

/// Whether install owns the file: the skill mirrors are its own; config
/// files and AGENTS.md are the user's.
pub(crate) fn owned(root: &Path, path: &Path) -> bool {
    path.starts_with(root.join(".agents/skills")) || path.starts_with(root.join(".claude/skills"))
}

/// Whether a regular file has other hard links (a folder always has more
/// than one; a folder where a file goes is removed first).
pub(crate) fn linked_elsewhere(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).is_ok_and(|m| m.is_file() && m.nlink() > 1)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Writes `bytes` to a new private file (mode 0600 until it's complete),
/// syncs it, then sets the final mode. Errors name `name`, the file it's
/// for.
pub(crate) fn stage(
    root: &Path,
    at: &Path,
    name: &Path,
    bytes: &[u8],
    final_mode: Option<u32>,
) -> Result<(), RunError> {
    use std::io::Write as _;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut f = options
        .open(at)
        .map_err(|e| file_error(CODE_WRITE, root, name, "stage", e))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| file_error(CODE_WRITE, root, name, "stage", e))?;
    #[cfg(unix)]
    if let Some(m) = final_mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(at, fs::Permissions::from_mode(m))
            .map_err(|e| file_error(CODE_WRITE, root, name, "set the mode of", e))?;
    }
    #[cfg(not(unix))]
    let _ = final_mode;
    Ok(())
}

/// Applies a plan in phases, so a failure leaves as little as possible
/// half done: (1) every new file is staged in a private folder under the
/// root, which changes nothing the user sees; (2) removals; (3) each staged
/// file is renamed into place, so no file is ever written in place. The
/// staging folder always goes. A root install can't write is refused before
/// anything changes: its own files are renamed into it anyway.
pub(crate) fn apply_all(root: &Path, plan: &[Planned]) -> Result<(), RunError> {
    apply(root, plan, None)
}

/// [`apply_all`], where `prune` (for undo) names the only folders that go
/// once empty, removed deepest first between the removals and the renames
/// (so a file can take the place of a folder install made); without it,
/// any mirror folder a removal empties goes after the renames.
///
/// Every write, removal and rename goes through folder handles opened from
/// the root ([`at`]), never by path: a launched agent that swaps a folder
/// for a link after the checks can't redirect one.
/// Each goes to the landing recorded when the file was planned and read,
/// by a walk that follows no link, and nothing starts unless every planned
/// path still leads there.
pub(crate) fn apply(
    root: &Path,
    plan: &[Planned],
    prune: Option<&[PathBuf]>,
) -> Result<(), RunError> {
    #[cfg(any(test, feature = "__test-points"))]
    super::test_points::fire("apply");
    let tree = tree(root)?;
    for p in plan.iter().filter(|p| !matches!(p.op, Op::Keep)) {
        let follow = matches!(p.op, Op::Write(..));
        let now = tree
            .locate(&inside(root, &p.path), follow)
            .map_err(|e| file_error(CODE_WRITE, root, &p.path, "write", e))?;
        if now != p.at {
            return Err(unmergeable(
                root,
                &p.path,
                "leads somewhere else than when install read it (a link changed)",
            )
            .with_hint(
                "leave the project's links alone while install runs, then run install again",
            ));
        }
    }
    let staging =
        std::ffi::OsString::from(format!(".mdkg-install-{}", uuid::Uuid::now_v7().simple()));
    // The folders staged files are in (the staging folder first), and each
    // staged file: its folder's index and its name.
    let mut dirs: Vec<at::Folder> = Vec::new();
    let mut staged: Vec<(usize, std::ffi::OsString)> = Vec::new();
    let inside = |p: &Path| inside(root, p);
    let result = (|| {
        let writes: Vec<(&Planned, &Vec<u8>, Option<u32>)> = plan
            .iter()
            .filter_map(|p| match &p.op {
                Op::Write(bytes, m) => Some((p, bytes, *m)),
                _ => None,
            })
            .collect();
        if writes.is_empty()
            && !plan
                .iter()
                .any(|p| matches!(p.op, Op::Remove | Op::RemoveDir))
        {
            return Ok(());
        }
        dirs.push(tree.private_dir(&staging).map_err(|e| {
            file_error(
                CODE_WRITE,
                root,
                Path::new("."),
                "create a staging folder in",
                e,
            )
        })?);
        let staging_path = root.join(&staging);
        let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let removed: Vec<&Path> = plan
            .iter()
            .filter(|p| matches!(p.op, Op::Remove | Op::RemoveDir))
            .map(|p| p.path.as_path())
            .collect();
        for (i, (p, bytes, want_mode)) in writes.iter().enumerate() {
            // A new file gets the mode asked for, else the old file's, else
            // the usual 0644.
            let target = canon_root.join(&p.at.folder).join(&p.at.name);
            let final_mode = want_mode.or_else(|| tree.mode(&p.at)).or(Some(0o644));
            // A target on another file system (a folder mounted inside the
            // project) is staged beside it, in its nearest existing folder
            // that nothing removes, so a rename still lands it.
            // The device first: the identity walk is only for the rare
            // target on another file system.
            let near_other = target
                .ancestors()
                .skip(1)
                .find(|a| a.is_dir())
                .is_some_and(|d| other_device(&staging_path, d));
            let beside = near_other
                .then(|| beside_folder(&target, &removed))
                .flatten()
                .filter(|dir| other_device(&staging_path, dir))
                .and_then(|dir| {
                    let rel = dir
                        .strip_prefix(root)
                        .or_else(|_| dir.strip_prefix(&canon_root))
                        .ok()?
                        .to_path_buf();
                    tree.folder(&rel, false, at::Links::Allowed).ok()
                });
            let at = match beside {
                Some(dir) => {
                    dirs.push(dir);
                    let name = format!(".mdkg-install-{}", uuid::Uuid::now_v7().simple());
                    (dirs.len() - 1, name.into())
                }
                None => (0, i.to_string().into()),
            };
            staged.push(at.clone());
            stage_at(root, &dirs[at.0].fd, &at.1, &p.path, bytes, final_mode)?;
        }
        for p in plan
            .iter()
            .filter(|p| matches!(p.op, Op::Remove | Op::RemoveDir))
        {
            let gone = |r: std::io::Result<()>| match r {
                // Two mirrors can be one folder (a symlink): the second
                // removal finds the file gone.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other.map_err(|e| file_error(CODE_WRITE, root, &p.path, "remove", e)),
            };
            let folder = match tree.exact(&p.at, false) {
                Ok(Some(f)) => f,
                Ok(None) => continue,
                Err(e) => return Err(file_error(CODE_WRITE, root, &p.path, "remove", e)),
            };
            match p.op {
                Op::Remove => gone(at::unlink(&folder.fd, &p.at.name))?,
                Op::RemoveDir => gone(at::remove_tree_at(&folder.fd, &p.at.name))?,
                _ => {}
            }
        }
        for d in prune.unwrap_or_default() {
            let _ = tree.remove_empty_dir(&inside(d));
        }
        for (i, (p, _, _)) in writes.iter().enumerate() {
            let cant = |e| file_error(CODE_WRITE, root, &p.path, "write", e);
            let folder = tree
                .exact(&p.at, true)
                .map_err(cant)?
                .ok_or_else(|| cant(std::io::ErrorKind::NotFound.into()))?;
            let name = &p.at.name;
            let (d, staged_name) = &staged[i];
            match at::rename(&dirs[*d].fd, staged_name, &folder.fd, name) {
                // A target on another file system (a folder mounted inside
                // the project): staged again beside it, then renamed, so it's
                // still never written in place.
                Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                    let beside: std::ffi::OsString =
                        format!(".mdkg-install-{}", uuid::Uuid::now_v7().simple()).into();
                    let (bytes, m) = read_staged(&dirs[*d].fd, staged_name).map_err(cant)?;
                    let moved =
                        stage_at(root, &folder.fd, &beside, &p.path, &bytes, m).and_then(|()| {
                            at::rename(&folder.fd, &beside, &folder.fd, name).map_err(cant)
                        });
                    if moved.is_err() {
                        let _ = at::unlink(&folder.fd, &beside);
                    }
                    moved?;
                }
                other => other.map_err(cant)?,
            }
        }
        // Folders a removal or a rename emptied in a mirror go too (on a
        // case-sensitive disk `A/B/x.md` becoming `a/b/x.md` leaves `A/B/`).
        for p in plan
            .iter()
            .filter(|p| prune.is_none() && matches!(p.op, Op::Remove | Op::RemoveDir))
        {
            for dir in p.path.ancestors().skip(1) {
                if !owned(root, dir)
                    || dir == root.join(".agents/skills")
                    || dir == root.join(".claude/skills")
                    || tree.remove_empty_dir(&inside(dir)).is_err()
                {
                    break;
                }
            }
        }
        Ok(())
    })();
    for (d, name) in &staged {
        let _ = at::unlink(&dirs[*d].fd, name);
    }
    let _ = tree.remove_tree(Path::new(&staging));
    result
}

/// Writes `bytes` to the new private file `name` in the folder `dir` (mode
/// 0600 until it's complete), syncs it, then sets the final mode. Errors
/// name `for_path`, the file it's for.
pub(crate) fn stage_at(
    root: &Path,
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    for_path: &Path,
    bytes: &[u8],
    final_mode: Option<u32>,
) -> Result<(), RunError> {
    use std::io::Write as _;
    let cant = |e| file_error(CODE_WRITE, root, for_path, "stage", e);
    let mut f = at::create_file(dir, name).map_err(cant)?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(cant)?;
    if let Some(m) = final_mode {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(m))
            .map_err(|e| file_error(CODE_WRITE, root, for_path, "set the mode of", e))?;
    }
    Ok(())
}

/// A staged file's bytes and mode.
pub(crate) fn read_staged(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> std::io::Result<Content> {
    use std::io::Read as _;
    use std::os::unix::fs::PermissionsExt;
    let mut f = at::open_file(dir, name)?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    let m = f.metadata()?.permissions().mode() & 0o777;
    Ok((bytes, Some(m)))
}

/// Refuses two planned files that land on one (review of c99eb3b): two
/// config files linked to the same file would each write it, and the last
/// rename would win. Both mirrors' copies of one skill file are one file
/// when a mirror root links to the other, with the same bytes, so that
/// pair is fine. What counts is the file, not how the path got there: a
/// plain `opencode.json` and `AGENTS.md -> opencode.json` are one file
/// (review of 08ff0f9), and nor is its spelling: on APFS `OPENCODE.JSON`
/// is `opencode.json`, so files are compared by device and inode (review
/// of 13b3e6e). Two mirror files that are one (hard links in a mirror)
/// are install's own, renamed apart. A config file or AGENTS.md that leads
/// into a skill mirror is refused too: install rewrites or removes the
/// mirror's files on its own.
pub(crate) fn refuse_shared_landings(root: &Path, plan: &[Planned]) -> Result<(), RunError> {
    #[derive(PartialEq, Eq, Hash)]
    enum Key {
        Id(at::FileId),
        Spelled(PathBuf, std::ffi::OsString),
    }
    let tree = tree(root)?;
    let mut seen: std::collections::HashMap<Key, &Planned> = std::collections::HashMap::new();
    for p in plan
        .iter()
        .filter(|p| matches!(p.op, Op::Write(..) | Op::Keep))
    {
        let mut lands: Vec<std::ffi::OsString> =
            p.at.folder
                .components()
                .map(|c| c.as_os_str().to_os_string())
                .collect();
        lands.push(p.at.name.clone());
        if !owned(root, &p.path) && at::mirror_of(&lands).is_some() {
            return Err(unmergeable(
                root,
                &p.path,
                &format!(
                    "leads into a skill mirror ({}), whose files install manages",
                    crate::digest::clean(&lands.iter().collect::<PathBuf>().to_string_lossy())
                ),
            )
            .with_hint(format!(
                "point {} at a file outside .agents/skills and .claude/skills, then run install \
                 again",
                crate::digest::clean(&rel(root, &p.path))
            )));
        }
        let key = match tree.identity(&p.at) {
            Some(id) => Key::Id(id),
            None => Key::Spelled(p.at.folder.clone(), p.at.name.clone()),
        };
        match seen.get(&key) {
            // Both mirror files (twins included): install's own.
            Some(q) if !(owned(root, &q.path) && owned(root, &p.path)) => {
                return Err(unmergeable(
                    root,
                    &p.path,
                    &format!(
                        "leads to the same file as {}, so one write would undo the other",
                        crate::digest::clean(&rel(root, &q.path))
                    ),
                )
                .with_hint("make them two files (or remove one link), then run install again"));
            }
            Some(_) => {}
            None => {
                seen.insert(key, p);
            }
        }
    }
    Ok(())
}

/// Refuses a write outside the skill mirrors that lands on a secret: a
/// config file or AGENTS.md linked to a `.env` or a private key would get
/// install's text in it (review of c99eb3b). The launcher's own classifier
/// decides, by the landing's real path. A skill's own files are mirrored
/// as they are.
pub(crate) fn refuse_secret_landings(
    root: &Path,
    canon_root: &Path,
    plan: &[Planned],
) -> Result<(), RunError> {
    for p in plan
        .iter()
        .filter(|p| matches!(p.op, Op::Write(..)) && !owned(root, &p.path))
    {
        let lands = p.at.folder.join(&p.at.name);
        let lands = lands.to_string_lossy().replace('\\', "/");
        if super::secret::is_secret_at(canon_root, &lands) {
            let why = if p.at.linked {
                format!(
                    "leads to {}, a secret file install never writes",
                    crate::digest::clean(&lands)
                )
            } else {
                "is a secret file install never writes".to_string()
            };
            return Err(unmergeable(root, &p.path, &why).with_hint(format!(
                "point {} at a plain file, then run install again",
                crate::digest::clean(&rel(root, &p.path))
            )));
        }
    }
    Ok(())
}

/// The nearest existing folder of `target` that no removal touches, by
/// identity, not name: on a case-insensitive disk `to/dir` is the `to/Dir`
/// a case-only rename removes.
pub(crate) fn beside_folder(target: &Path, removed: &[&Path]) -> Option<PathBuf> {
    target
        .ancestors()
        .skip(1)
        .filter(|a| a.is_dir())
        .find(|a| {
            // By name and by real path: a folder reached through a link
            // whose target is in a removed folder counts as in it.
            let real = fs::canonicalize(a).ok();
            !a.ancestors()
                .chain(real.iter().flat_map(|r| r.ancestors()))
                .any(|x| removed.iter().any(|r| same_file(x, r)))
        })
        .map(Path::to_path_buf)
}

/// Whether `dir` is on another file system than `staging`.
pub(crate) fn other_device(staging: &Path, dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(staging), fs::metadata(dir)) {
            (Ok(a), Ok(b)) => a.dev() != b.dev(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (staging, dir);
        false
    }
}

/// Holds the exclusive lock beside the undo record until dropped. Apply
/// holds it while planning, reading and writing the record, so one apply
/// never saves a record another changed meanwhile. Previews inspect the
/// existing record without taking or creating the lock.
pub fn lock_undo(undo_dir: Option<&Path>, dry_run: bool) -> Result<Option<fs::File>, RunError> {
    open_undo_lock(undo_dir, dry_run).map_err(undo_lock_failed)
}

pub(crate) fn undo_lock_failed(e: std::io::Error) -> RunError {
    RunError::io("can't lock install's undo record", e)
}

/// Checks whether a preview should plan a recorded sync, without creating
/// or taking the undo lock. A first sync may have to create its parents.
pub(crate) fn check_undo_lock_writable(dir: &Path) -> std::io::Result<()> {
    use rustix::fs::{Access, Mode, OFlags, access, open};

    let path = dir.with_extension("lock");
    match fs::symlink_metadata(&path) {
        Ok(_) => open(
            &path,
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(drop)
        .map_err(Into::into),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            for parent in path.ancestors().skip(1) {
                let parent = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                match access(parent, Access::WRITE_OK | Access::EXEC_OK) {
                    Err(rustix::io::Errno::NOENT) => continue,
                    result => return result.map_err(Into::into),
                }
            }
            Err(e)
        }
        Err(e) => Err(e),
    }
}

/// [`lock_undo`]'s lock, with the error as the file system gave it.
pub(crate) fn open_undo_lock(
    undo_dir: Option<&Path>,
    dry_run: bool,
) -> std::io::Result<Option<fs::File>> {
    let Some(dir) = undo_dir.filter(|_| !dry_run) else {
        return Ok(None);
    };
    let path = dir.with_extension("lock");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "serializes installation and its undo record"
    )]
    file.lock()?;
    Ok(Some(file))
}

/// Checks every path a plan changes, then (unless `dry_run`) applies it,
/// recording what each file was before in `undo_dir`.
pub fn execute(
    root: &Path,
    plan: &[Planned],
    dry_run: bool,
    undo_dir: Option<&Path>,
) -> Result<(), RunError> {
    // Every path that changes is checked before anything is written.
    let canon_root =
        fs::canonicalize(root).map_err(|e| file_error(CODE_READ, root, root, "resolve", e))?;
    let removed: Vec<PathBuf> = plan
        .iter()
        .filter(|p| matches!(p.op, Op::Remove | Op::RemoveDir))
        .map(|p| p.path.clone())
        .collect();
    for p in plan.iter().filter(|p| !matches!(p.op, Op::Keep)) {
        check_destination(root, &canon_root, &p.path, &removed)?;
        refuse_linked(root, &canon_root, p)?;
        // A folder goes whole, so it may hold nothing install doesn't plan
        // (and record) one by one: no link, no special file.
        if let Op::RemoveDir = p.op
            && let Some(odd) = unplanned_entry(&p.path)
        {
            return Err(unmergeable(
                root,
                &odd,
                "is a link or a special file in a folder install would remove",
            ));
        }
    }
    refuse_shared_landings(root, plan)?;
    refuse_secret_landings(root, &canon_root, plan)?;
    if !dry_run {
        // What each changed file was before, kept so `install --undo` can
        // put it back (orchestrator, 2026-10-21).
        let pending = match undo_dir {
            Some(dir) => Some(record_before(root, dir, plan)?),
            None => None,
        };
        #[cfg(any(test, feature = "__test-points"))]
        super::test_points::pause::here(root);
        apply_all(root, plan)?;
        if let (Some(dir), Some(manifest)) = (undo_dir, pending) {
            record_after(root, dir, manifest, plan)?;
        }
    }
    Ok(())
}

/// The first entry under the folder `dir` that isn't a plain file or
/// folder.
pub(crate) fn unplanned_entry(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    entries.flatten().find_map(|e| {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => unplanned_entry(&p),
            Ok(t) if t.is_file() => None,
            _ => Some(p),
        }
    })
}

/// Why two restores can't both be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Clash {
    /// They land on one file: one name now, or names the disk takes for
    /// one (case, Unicode case and normalization alike).
    OneFile,
    /// One is a file where the other needs a folder.
    FileAndFolder,
}

/// The pairs of `paths` (by index) that can't both be written, where each
/// really lands (through links). On apply, probe the names in a scratch
/// folder so the disk itself says which names are one. A preview can verify
/// distinct ASCII names and refuses names that need a filesystem probe.
pub(crate) fn clashing_writes(
    root: &Path,
    canon_root: &Path,
    paths: &[&Path],
    dry_run: bool,
) -> Result<Vec<(usize, usize, Clash)>, RunError> {
    if dry_run {
        return preview_write_clashes(root, canon_root, paths);
    }
    let mut pairs = Vec::new();
    if paths.len() < 2 {
        return Ok(pairs);
    }
    #[cfg(any(test, feature = "__test-points"))]
    super::test_points::fire("undo-name-probe");
    let name = format!(".mdkg-install-{}", uuid::Uuid::now_v7().simple());
    let scratch = root.join(&name);
    let cant = |e: std::io::Error| file_error(CODE_WRITE, root, root, "check names in", e);
    let index_at =
        |p: &Path| -> Option<usize> { fs::read_to_string(p).ok().and_then(|t| t.parse().ok()) };
    // Made by handle, following no link, like install's writes.
    let tree = at::Tree::open(root).map_err(cant)?;
    let result = (|| {
        tree.private_dir(name.as_ref()).map_err(cant)?;
        for (i, path) in paths.iter().enumerate() {
            // Outside the project: refused before this.
            let Some(land) = landing(canon_root, path) else {
                continue;
            };
            let probe = scratch.join(&land);
            let in_scratch = Path::new(&name).join(land.parent().unwrap_or(Path::new("")));
            let folder = match tree.folder(&in_scratch, true, at::Links::Never) {
                Ok(f) => f,
                Err(e)
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::NotADirectory | std::io::ErrorKind::AlreadyExists
                    ) =>
                {
                    return Err(cant(e));
                }
                Err(e) => {
                    // Another restore's file where this one needs a folder: the
                    // first file on the way down.
                    let mut on_the_way: Vec<&Path> = probe
                        .ancestors()
                        .skip(1)
                        .take_while(|a| *a != scratch)
                        .collect();
                    on_the_way.reverse();
                    let file = on_the_way
                        .into_iter()
                        .find(|a| fs::symlink_metadata(a).is_ok_and(|m| m.is_file()));
                    match file.and_then(index_at) {
                        Some(j) => pairs.push((j, i, Clash::FileAndFolder)),
                        None => return Err(cant(e)),
                    }
                    continue;
                }
            };
            let file_name = land.file_name().unwrap_or_default();
            match at::create_file(&folder.fd, file_name) {
                Ok(mut f) => {
                    use std::io::Write as _;
                    f.write_all(i.to_string().as_bytes()).map_err(cant)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    match index_at(&probe) {
                        Some(j) => pairs.push((j, i, Clash::OneFile)),
                        // A folder: other restores' files go in it.
                        None => pairs.extend(
                            files_under(&probe, false)
                                .iter()
                                .filter_map(|f| index_at(&probe.join(f)))
                                .map(|j| (j, i, Clash::FileAndFolder)),
                        ),
                    }
                }
                Err(e) => return Err(cant(e)),
            }
        }
        Ok(pairs)
    })();
    let _ = tree.remove_tree(Path::new(&name));
    result
}

fn preview_write_clashes(
    root: &Path,
    canon_root: &Path,
    paths: &[&Path],
) -> Result<Vec<(usize, usize, Clash)>, RunError> {
    let display = |p| crate::digest::clean(&rel(root, p));
    let unverified = |detail| {
        RunError::usage(
            Code::InstallUndoNamesUnverified.as_str(),
            format!("can't check names without a filesystem probe: {detail}"),
        )
    };
    let collision = |a, b| unverified(format!("{} and {} may collide", display(a), display(b)));
    let mut seen = BTreeMap::new();
    for (i, &path) in paths.iter().enumerate() {
        let name = path.strip_prefix(root).unwrap_or(path);
        let Some(land) = landing(canon_root, path) else {
            return Err(unverified(format!("can't resolve {}", display(path))));
        };
        if !name.as_os_str().is_ascii() || !land.as_os_str().is_ascii() {
            return Err(unverified(format!(
                "{} has a non-ASCII restore name",
                display(path)
            )));
        }
        let folded = PathBuf::from(land.as_os_str().to_ascii_lowercase());
        if let Some((_, j)) = seen.insert(folded, (land, i)) {
            return Err(collision(paths[j], path));
        }
    }
    let mut pairs = Vec::new();
    for (folded, (land, i)) in &seen {
        for (parent, j) in folded.ancestors().skip(1).filter_map(|p| seen.get(p)) {
            if !land.starts_with(parent) {
                return Err(collision(paths[*j], paths[*i]));
            }
            pairs.push((*i, *j, Clash::FileAndFolder));
        }
    }
    Ok(pairs)
}

pub(crate) fn hash_of(op: &Op) -> Option<String> {
    match op {
        Op::Write(bytes, _) => Some(sha256(bytes)),
        _ => None,
    }
}

/// Whether every entry under the folder `dir` is a file in `removed` or a
/// folder in `made` (which undo removes once empty), so that undo empties
/// it.
pub(crate) fn emptied_by(dir: &Path, removed: &[PathBuf], made: &[PathBuf]) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().all(|e| {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => made.contains(&p) && emptied_by(&p, removed, made),
            Ok(_) => removed.contains(&p),
            Err(_) => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::test_points::root;

    #[test]
    fn staging_beside_a_file_never_picks_a_folder_a_rename_removes() {
        let r = root("beside");
        let to = r.join(".agents/skills/s");
        fs::create_dir_all(to.join("Dir")).expect("mkdir");
        let gone = to.join("Dir");
        // On a case-insensitive disk `dir` exists, and is `Dir`.
        let picked = beside_folder(&to.join("dir/a.md"), &[gone.as_path()]).expect("a folder");
        assert!(!same_file(&picked, &gone), "{picked:?}");
        assert_eq!(fs::canonicalize(&picked).ok(), fs::canonicalize(&to).ok());
        let _ = fs::remove_dir_all(r);
    }
}
