//! Install's undo record: what each changed file was before install
//! first changed it, kept in the launcher's folder in the common dir
//! ([`undo_dir`]), the checkout it's for, and the restore `install
//! --undo` plans from it ([`undo_files`]).

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::apply::{
    Clash, apply, check_destination, clashing_writes, emptied_by, hash_of, landing, refuse_linked,
    refuse_secret_landings,
};
use super::ignore::{
    EXCLUDE_RECORD, ExcludeRecord, IGNORE_RECORD, IgnoreRecord, exclude_file_of, exclude_undo,
    ignore_undo, load_exclude_record, load_ignore_record, save_exclude_record,
};
use super::mirrors::{load_unrecorded, unrecorded_journal};
use super::{
    Action, CODE_READ, CODE_WRITE, Change, InstallReport, Op, Planned, at, file_error, inside,
    locate, read_at, rel, same_file, sha256, sync_dir, tree, unmergeable, write_atomically,
};
use crate::error::{ErrorKind, RunError};
use mdkg_format::diag::Code;

const MANIFEST_FILE: &str = "manifest.json";
const UNDO_RECORDS: [&str; 3] = [MANIFEST_FILE, IGNORE_RECORD, EXCLUDE_RECORD];

/// The paths (repository-relative) install recorded changing in this
/// checkout, as `undo_dir`'s manifest holds them: kept across a failed or
/// interrupted install. None when there's no record, or it can't be read.
pub fn recorded_paths(root: &Path, undo_dir: &Path) -> Vec<String> {
    load_manifest(root, undo_dir)
        .ok()
        .flatten()
        .map(|m| m.records.into_iter().map(|r| r.path).collect())
        .unwrap_or_default()
}

/// Whether install created `path` (repository-relative) in this checkout,
/// as `undo_dir`'s manifest records it: kept across a failed or
/// interrupted install, so a retry still sees the file as install's.
pub fn created_by_install(root: &Path, undo_dir: &Path, path: &str) -> bool {
    load_manifest(root, undo_dir)
        .ok()
        .flatten()
        .is_some_and(|m| {
            m.records
                .iter()
                .any(|r| r.path == path && r.before.is_none())
        })
}

/// The suffix of an undo folder set aside: another checkout's, at this
/// path before ([`set_aside_stale`]).
pub(crate) const STALE: &str = ".stale-";

/// The suffix of the folder [`set_aside_stale`] makes its successor
/// record in before moving it in.
pub(crate) const NEXT: &str = ".next";

/// The file in a checkout's own git folder that names it for install's
/// records ([`checkout_stamp`]).
pub(crate) const CHECKOUT_ID: &str = "mdkg-checkout-id";

/// The checkout's own git folder: `.git`, or the `gitdir` a linked
/// worktree's `.git` file names (`<common>/worktrees/<name>`), which git
/// removes with the worktree and a recreated one gets anew.
pub(crate) fn git_dir_of(root: &Path) -> Option<PathBuf> {
    let dot = root.join(".git");
    match fs::symlink_metadata(&dot) {
        Ok(m) if m.is_file() => fs::read_to_string(&dot).ok().and_then(|t| {
            t.lines()
                .next()
                .and_then(|l| l.strip_prefix("gitdir:"))
                .map(|p| root.join(p.trim()))
        }),
        Ok(m) if m.is_dir() => Some(dot),
        // A `.git` link to a git folder, or to a gitfile: layouts git
        // accepts.
        Ok(m) if m.file_type().is_symlink() => match fs::metadata(&dot) {
            Ok(t) if t.is_dir() => Some(dot),
            Ok(t) if t.is_file() => fs::read_to_string(&dot).ok().and_then(|t| {
                t.lines()
                    .next()
                    .and_then(|l| l.strip_prefix("gitdir:"))
                    .map(|p| root.join(p.trim()))
            }),
            _ => None,
        },
        _ => None,
    }
    .filter(|d| d.is_dir())
}

/// Which checkout `root` is, so a record is never applied to another one
/// later made at the same path: a random id kept in its git folder
/// ([`CHECKOUT_ID`]), never an inode a filesystem may hand out again. Empty
/// when it has none yet. The id is read only from a plain file (never
/// through a link), and only when it is one (a UUID): anything else is no
/// id, so nothing else a link could lead to is ever copied into a record.
pub(crate) fn checkout_stamp(root: &Path) -> String {
    git_dir_of(root)
        .and_then(|d| read_plain(&d.join(CHECKOUT_ID)))
        .and_then(|b| String::from_utf8(b).ok())
        .map(|t| t.trim().to_owned())
        .filter(|t| uuid::Uuid::parse_str(t).is_ok())
        .unwrap_or_default()
}

/// [`checkout_stamp`] for a record about to be written: the id is made
/// first if the checkout has none. Empty with no git folder to keep it in.
pub(crate) fn stamp_checkout(root: &Path) -> Result<String, RunError> {
    let now = checkout_stamp(root);
    if !now.is_empty() {
        return Ok(now);
    }
    let Some(dir) = git_dir_of(root) else {
        return Ok(String::new());
    };
    let id = uuid::Uuid::now_v7().to_string();
    write_atomically(root, &dir.join(CHECKOUT_ID), format!("{id}\n").as_bytes())?;
    Ok(id)
}

/// Whether a record stamped `stamp` was written for another checkout than
/// `root` is now: a stamped record and a checkout with another id, or with
/// none (a new git folder). Unknowable, so accepted, with no git folder.
pub(crate) fn is_stale(root: &Path, stamp: &str) -> bool {
    !stamp.is_empty() && git_dir_of(root).is_some() && stamp != checkout_stamp(root)
}

/// A record stamped for another checkout than `root` now is: never
/// applied (undo refuses it; install sets its folder aside first).
pub(crate) fn refuse_stale(root: &Path, path: &Path, stamp: &str) -> Result<(), RunError> {
    if is_stale(root, stamp) {
        return Err(unmergeable(
            root,
            path,
            "is the record of an earlier checkout at this path, so it isn't this one's to undo",
        )
        .with_hint("run install here to set it aside and start a new record"));
    }
    Ok(())
}

/// Before install records anything: an undo folder holding an earlier
/// checkout's records (one removed, and another made at the same path)
/// is set aside, renamed `<id>.stale-<time>` and never deleted, and
/// install starts afresh. A note says where it went. Whether `undo_dir`
/// holds an earlier checkout's records at this path, which
/// [`set_aside_stale`] would set aside: told from the records' stamps,
/// never from an error's wording.
pub fn records_stale(root: &Path, undo_dir: &Path) -> bool {
    let stamp_of = |name: &str| -> Option<String> {
        let bytes = fs::read(undo_dir.join(name)).ok()?;
        let v: Value = serde_json::from_slice(&bytes).ok()?;
        v.get("checkout")?.as_str().map(str::to_owned)
    };
    UNDO_RECORDS
        .iter()
        .filter_map(|n| stamp_of(n))
        .any(|s| is_stale(root, &s))
}

pub fn set_aside_stale(root: &Path, undo_dir: &Path) -> Result<Option<String>, RunError> {
    let name = undo_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The successor record is made beside the folder first, and moved in
    // once the folder is set aside: one an interruption left there is
    // moved in now, so ownership of the exclude lines is never lost
    // between the two.
    let next = undo_dir.with_file_name(format!("{name}{NEXT}"));
    if !undo_dir.exists() && next.is_dir() {
        fs::rename(&next, undo_dir)
            .map_err(|e| file_error(CODE_WRITE, root, &next, "move in", e))?;
    }
    if !records_stale(root, undo_dir) {
        return Ok(None);
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let aside = undo_dir.with_file_name(format!("{name}{STALE}{secs}"));
    // The lines the earlier checkout added to the clone's common exclude
    // file outlive it, and the scan skips the set-aside folder: this
    // checkout owns them now, so its undo (or the last one relying on
    // them) takes them out. The .gitignore record too: one that can't be
    // read or understood refuses the set-aside, naming it.
    let ignore_path = undo_dir.join(IGNORE_RECORD);
    match fs::read(&ignore_path) {
        Ok(b) => {
            serde_json::from_slice::<IgnoreRecord>(&b).map_err(|_| {
                unmergeable(
                    root,
                    &ignore_path,
                    "isn't install's record of its .gitignore lines",
                )
            })?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(file_error(CODE_READ, root, &ignore_path, "read", e)),
    }
    // One that can't be read or understood refuses the set-aside: its
    // lines would lose their owner.
    let record_path = undo_dir.join(EXCLUDE_RECORD);
    let carried = match fs::read(&record_path) {
        Ok(b) => Some(serde_json::from_slice::<ExcludeRecord>(&b).map_err(|_| {
            unmergeable(
                root,
                &record_path,
                "isn't install's record of its info/exclude lines",
            )
        })?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(file_error(CODE_READ, root, &record_path, "read", e)),
    }
    .filter(|r| {
        exclude_file_of(undo_dir).is_some_and(|f| Path::new(&r.file) == f.as_path())
            && canonical_root(root).is_ok_and(|c| c == r.root)
            && !r.lines.is_empty()
    });
    let _ = fs::remove_dir_all(&next);
    if let Some(old) = &carried {
        let record = ExcludeRecord {
            root: old.root.clone(),
            checkout: stamp_checkout(root)?,
            file: old.file.clone(),
            lines: old.lines.clone(),
            relied: Vec::new(),
        };
        save_exclude_record(root, &next, &record)?;
        sync_dir(root, &next)?;
    }
    let parent = undo_dir.parent().unwrap_or(root);
    sync_dir(root, parent)?;
    fs::rename(undo_dir, &aside)
        .map_err(|e| file_error(CODE_WRITE, root, undo_dir, "set aside", e))?;
    sync_dir(root, parent)?;
    if carried.is_some() {
        fs::rename(&next, undo_dir)
            .map_err(|e| file_error(CODE_WRITE, root, &next, "move in", e))?;
        sync_dir(root, parent)?;
    }
    Ok(Some(format!(
        "an earlier checkout at this path left an install record; it's set aside in {}, \
         and install starts a new one",
        aside.display()
    )))
}

/// Reads every record in `undo_dir` (the manifest, and install's
/// `.gitignore` and `info/exclude` lines) before install writes anything:
/// one it can't use (another project's, or unreadable) refuses the
/// install up front, never after other files were written.
pub fn check_records(root: &Path, undo_dir: &Path) -> Result<(), RunError> {
    // Each copy undo would put back must be there and intact, unless the
    // file holds those bytes again now: then [`repair_records`] stores the
    // copy anew, since a sync that leaves the file as it is never stores it
    // (a mode-only change). Read-only here: a dry run, a refused turn and
    // the rollback write nothing. The file is read only then, and only as a
    // plain file of bounded size: a FIFO or a link to a device can't hang
    // or exhaust install.
    for_each_lost_copy(root, undo_dir, &mut |_| Ok(()))?;
    load_ignore_record(root, undo_dir)?;
    load_exclude_record(root, undo_dir)?;
    Ok(())
}

/// Stores anew each copy undo would put back that's missing or damaged
/// while its file holds those bytes again ([`check_records`]): only for an
/// install that holds the turns and isn't a dry run.
pub fn repair_records(root: &Path, undo_dir: &Path) -> Result<(), RunError> {
    for_each_lost_copy(root, undo_dir, &mut |bytes| {
        store_object(root, undo_dir, bytes).map(drop)
    })
}

/// Each lost copy whose file holds its bytes again goes to `found`; one
/// that doesn't refuses.
pub(crate) fn for_each_lost_copy(
    root: &Path,
    undo_dir: &Path,
    found: &mut dyn FnMut(&[u8]) -> Result<(), RunError>,
) -> Result<(), RunError> {
    if let Some(m) = load_manifest(root, undo_dir)? {
        for r in &m.records {
            let Some(id) = &r.before else { continue };
            let object = undo_dir.join("objects").join(id);
            let intact = fs::read(&object).is_ok_and(|b| sha256(&b) == *id);
            if intact {
                continue;
            }
            // Read as install and undo read it: in-project links resolved
            // (AGENTS.md -> CLAUDE.md), only a regular file, never through
            // a FIFO or device.
            let path = root.join(&r.path);
            let again = locate(root, &path, true)
                .and_then(|at| read_at(root, &path, &at))
                .ok()
                .flatten()
                .map(|(b, _)| b);
            if let Some(bytes) = &again
                && bytes.len() as u64 > PLAIN_CAP
            {
                return Err(unmergeable(
                    root,
                    &object,
                    &format!(
                        "is install's copy of {} from before it, and it's missing; the file \
                         is over 16 MiB, more than install recovers a copy from",
                        crate::digest::clean(&r.path)
                    ),
                )
                .with_hint(format!(
                    "put {} back as it was before install by hand, then run install --undo; \
                     or delete the record folder {} to keep the files as they are",
                    crate::digest::clean(&r.path),
                    undo_dir.display()
                )));
            }
            if let Some(bytes) = again.filter(|b| sha256(b) == *id) {
                found(&bytes)?;
                continue;
            }
            {
                return Err(unmergeable(
                    root,
                    &object,
                    &format!(
                        "is install's copy of {} from before it, and it's damaged or missing, \
                         so install --undo couldn't put that file back",
                        crate::digest::clean(&r.path)
                    ),
                )
                .with_hint(format!(
                    "put {} back as it was before install, then run install again; or delete \
                     the record folder {} to keep the files as they are",
                    crate::digest::clean(&r.path),
                    undo_dir.display()
                )));
            }
        }
    }
    load_ignore_record(root, undo_dir)?;
    load_exclude_record(root, undo_dir)?;
    Ok(())
}

/// The most install reads of a file it recovers a copy from, or of its
/// checkout id ([`read_plain`]).
pub(crate) const PLAIN_CAP: u64 = 16 << 20;

/// `path`'s bytes when it's a plain file (no link, FIFO or device) of at
/// most 16 MiB; `None` otherwise.
pub(crate) fn read_plain(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    const CAP: u64 = PLAIN_CAP;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > CAP {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(CAP + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= CAP).then_some(bytes)
}

/// What install changed in one project, so `install --undo` can put it
/// back: kept in the launcher's folder in the common dir, which no
/// launched agent can write.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) version: u32,
    /// The project root it's for (canonical).
    pub(crate) root: String,
    pub(crate) records: Vec<Record>,
    /// Folders install made (`.codex`, `.agents`, `.claude` and folders in
    /// the skill mirrors), which undo removes once empty, and only those.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) created_dirs: Vec<String>,
    /// The checkout it's for ([`checkout_stamp`]); empty in 0.7.0's.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) checkout: String,
}

/// One file install changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    /// Relative to the project root.
    pub(crate) path: String,
    /// The file before install first changed it (or before the user's own
    /// later edit, which then counts as theirs): its object (a SHA-256 of
    /// the bytes, stored in `objects/`), or `None` when install created it.
    pub(crate) before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) before_mode: Option<u32>,
    /// The file as install last left it: its SHA-256, or `None` when it
    /// isn't there.
    pub(crate) after: Option<String>,
    /// And its mode, so a `chmod` since counts as a change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) after_mode: Option<u32>,
    /// What an install under way set out to write, saved before it writes
    /// anything: after one that stopped halfway, the file may be as `after`
    /// or as this, and undo takes either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending: Option<Pending>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub(crate) after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) after_mode: Option<u32>,
}

impl Record {
    /// Whether a file with this hash and mode is as install left it, or as
    /// an install that stopped meant to leave it.
    pub(crate) fn by_install(&self, now: &Option<String>, mode: Option<u32>) -> bool {
        let same = |hash: &Option<String>, m: Option<u32>| {
            hash == now && (hash.is_none() || m.is_none() || m == mode)
        };
        same(&self.after, self.after_mode)
            || self
                .pending
                .as_ref()
                .is_some_and(|p| same(&p.after, p.after_mode))
    }

    /// The same, by content alone: a mode that drifted since (a checkout
    /// under another umask, a user's `chmod`) doesn't make install's output
    /// the user's.
    pub(crate) fn by_install_content(&self, now: &Option<String>) -> bool {
        self.after == *now || self.pending.as_ref().is_some_and(|p| p.after == *now)
    }

    /// Whether install did or meant to do anything to the file.
    pub(crate) fn worth_keeping(&self) -> bool {
        self.before.is_some()
            || self.after.is_some()
            || self.pending.as_ref().is_some_and(|p| p.after.is_some())
    }
}

pub(crate) const MANIFEST_VERSION: u32 = 1;

/// Code for an undo that would overwrite the user's edits, or has nothing
/// to undo.
pub const CODE_UNDO_CHANGED: &str = "install.unmergeable";

/// The folders install may make, parents first.
pub(crate) const OWNED_DIRS: [&str; 13] = [
    ".codex",
    ".agents",
    ".agents/skills",
    ".claude",
    ".claude/skills",
    ".opencode",
    ".opencode/plugins",
    ".opencode/plugins/mdkg",
    ".mdkg/hooks",
    ".mdkg/hooks/claude",
    ".mdkg/hooks/codex",
    ".mdkg/hooks/opencode",
    ".mdkg/hooks/opencode/mdkg",
];

/// The files install manages outside the skill mirrors: the projections',
/// the hooks' canonical files and the config that lists them.
pub(crate) const CONFIG_FILES: [&str; 12] = [
    ".mcp.json",
    ".codex/config.toml",
    "opencode.json",
    "AGENTS.md",
    ".mdkg/config.json",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".codex/hooks.json",
    ".opencode/plugins/mdkg/server.ts",
    ".mdkg/hooks/claude/settings.json",
    ".mdkg/hooks/codex/hooks.json",
    ".mdkg/hooks/opencode/mdkg/server.ts",
];

/// The undo folder for a project: one per worktree, named for its path.
pub fn undo_dir(install_root: &Path, project: &Path) -> PathBuf {
    let canon = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    install_root.join(&sha256(canon.to_string_lossy().as_bytes())[..16])
}

/// Whether a record's path is one install manages: a config file or a
/// skill mirror file, relative, with no `..` or other odd component.
pub(crate) fn managed_path(path: &str) -> bool {
    let normal = !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    normal
        && (CONFIG_FILES.contains(&path)
            || path.starts_with(".agents/skills/")
            || path.starts_with(".claude/skills/"))
}

/// Whether the recorded name `name` and `path` are one file that exists,
/// in one folder: another spelling of the same name (case, Unicode case or
/// normalization), not another name linked to it.
pub(crate) fn same_name_here(root: &Path, name: &str, path: &Path) -> bool {
    let other = root.join(name);
    other != path && one_entry(&other, path)
}

/// Whether `a` and `b` are one entry on disk: the same file, under one
/// name in one folder. Where the last names are equal, the folders decide
/// (a case-only folder rename); where they differ, the folders must be one
/// entry too (not merely one folder through a link) and the names
/// spellings the folder lists once, as a hard link is a second entry.
pub(crate) fn one_entry(a: &Path, b: &Path) -> bool {
    if !same_file(a, b) {
        return false;
    }
    match (a.parent(), b.parent(), a.file_name(), b.file_name()) {
        (Some(pa), Some(pb), Some(x), Some(y)) if x == y => pa == pb || one_entry(pa, pb),
        // One folder entry, not merely one folder through a link: across
        // mirrors joined by a link, each mirror's name stays its own.
        (Some(pa), Some(pb), Some(x), Some(y)) => {
            (pa == pb || one_entry(pa, pb))
                && !fs::read_dir(pa).is_ok_and(|entries| {
                    let names: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
                    names.iter().any(|n| n == x) && names.iter().any(|n| n == y)
                })
        }
        _ => a == b,
    }
}

/// Whether a recorded folder is one install may make.
pub(crate) fn managed_dir(path: &str) -> bool {
    let normal = Path::new(path)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    normal
        && (OWNED_DIRS.contains(&path)
            || path.starts_with(".agents/skills/")
            || path.starts_with(".claude/skills/"))
}

pub(crate) fn canonical_root(root: &Path) -> Result<String, RunError> {
    fs::canonicalize(root)
        .map(|r| r.display().to_string())
        .map_err(|e| file_error(CODE_READ, root, root, "resolve", e))
}

pub(crate) fn load_manifest(root: &Path, dir: &Path) -> Result<Option<Manifest>, RunError> {
    let path = dir.join(MANIFEST_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(file_error(CODE_READ, root, &path, "read", e)),
    };
    let m: Manifest = serde_json::from_str(&text)
        .map_err(|_| unmergeable(root, &path, "isn't an install record this version can read"))?;
    if m.version != MANIFEST_VERSION {
        return Err(unmergeable(
            root,
            &path,
            "is from another version of install",
        ));
    }
    if m.root != canonical_root(root)? {
        return Err(unmergeable(root, &path, "is the record of another project"));
    }
    refuse_stale(root, &path, &m.checkout)?;
    let stray = m
        .records
        .iter()
        .map(|r| &r.path)
        .find(|p| !managed_path(p))
        .or_else(|| m.created_dirs.iter().find(|d| !managed_dir(d)));
    if let Some(name) = stray {
        return Err(unmergeable(
            root,
            &path,
            &format!(
                "names {}, which install doesn't manage",
                crate::digest::clean(name)
            ),
        ));
    }
    Ok(Some(m))
}

/// Keeps `bytes` as an object named by its hash; one already there is
/// rewritten unless it holds exactly those bytes.
pub(crate) fn store_object(root: &Path, dir: &Path, bytes: &[u8]) -> Result<String, RunError> {
    let id = sha256(bytes);
    let object = dir.join("objects").join(&id);
    let intact = fs::read(&object).is_ok_and(|b| sha256(&b) == id);
    if !intact {
        write_atomically(root, &object, bytes)?;
    }
    Ok(id)
}

pub(crate) fn save_manifest(
    root: &Path,
    dir: &Path,
    manifest: &mut Manifest,
) -> Result<(), RunError> {
    manifest.records.sort_by(|a, b| a.path.cmp(&b.path));
    let path = dir.join(MANIFEST_FILE);
    if manifest.records.is_empty() && manifest.created_dirs.is_empty() {
        // Nothing to undo: no empty record that would make undo a silent
        // no-op.
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(file_error(CODE_WRITE, root, &path, "remove", e))
            }
            _ => Ok(()),
        };
    }
    let text = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    write_atomically(root, &path, text.as_bytes())
}

/// Before install writes: each changed file's earlier content kept as an
/// object, and the record saved with what install is about to write, so an
/// install that stops halfway (a crash, or a write that fails) leaves a
/// record undo can still use. A file install already changed and nobody
/// touched since keeps its first record; one a case-only rename made into
/// another name of the same file takes over its record.
pub(crate) fn record_before(
    root: &Path,
    dir: &Path,
    plan: &[Planned],
) -> Result<Manifest, RunError> {
    let mut manifest = load_manifest(root, dir)?.unwrap_or_else(|| Manifest {
        version: MANIFEST_VERSION,
        root: String::new(),
        records: Vec::new(),
        created_dirs: Vec::new(),
        checkout: String::new(),
    });
    manifest.root = canonical_root(root)?;
    manifest.checkout = stamp_checkout(root)?;
    // What unrecorded syncs wrote (a sandbox's) is still install's output:
    // a file one replaced keeps the before-image install recorded.
    let unrecorded = unrecorded_journal(&manifest.root, false)
        .map(|j| load_unrecorded(&j, &manifest.root))
        .unwrap_or_default();
    let writes: Vec<&Planned> = plan
        .iter()
        .filter(|p| matches!(p.op, Op::Write(..) | Op::Remove))
        .collect();
    for p in writes.iter().filter(|p| matches!(p.op, Op::Write(..))) {
        let mut made: Vec<String> = p
            .path
            .ancestors()
            .skip(1)
            .take_while(|a| a.starts_with(root) && *a != root)
            .filter(|a| !a.is_dir())
            .map(|a| rel(root, a))
            .filter(|d| managed_dir(d) && !manifest.created_dirs.contains(d))
            .collect();
        made.reverse();
        manifest.created_dirs.extend(made);
    }
    let mut fresh = Vec::new();
    let mut superseded = Vec::new();
    for p in writes {
        let path = rel(root, &p.path);
        // Where the write goes, never another file a link leads to now.
        let now = read_at(root, &p.path, &p.at)?;
        let now_hash = now.as_ref().map(|(b, _)| sha256(b));
        let now_mode = now.as_ref().and_then(|(_, m)| *m);
        let earlier = match manifest.records.iter().find(|r| r.path == path) {
            Some(r) => Some(r),
            None => manifest
                .records
                .iter()
                .find(|r| same_name_here(root, &r.path, &p.path)),
        }
        .filter(|r| r.by_install_content(&now_hash) || unrecorded.holds(&path, &now_hash))
        .cloned();
        let (before, before_mode) = match (&earlier, now) {
            (Some(r), _) => {
                if r.path != path {
                    superseded.push(r.path.clone());
                }
                // A mode changed since install is the user's (or the
                // checkout's) to keep.
                // Install's mode is that of whichever state matched.
                // A file only an unrecorded sync vouches for matched no
                // recorded state: its before mode stands.
                let modes: Vec<Option<u32>> = std::iter::once((&r.after, r.after_mode))
                    .chain(r.pending.iter().map(|p| (&p.after, p.after_mode)))
                    .filter(|(hash, _)| **hash == now_hash)
                    .map(|(_, m)| m)
                    .collect();
                let drifted =
                    !modes.is_empty() && modes.iter().all(|m| m.is_some() && *m != now_mode);
                let kept = if r.before.is_some() && drifted {
                    now_mode
                } else {
                    r.before_mode
                };
                (r.before.clone(), kept)
            }
            (None, None) => (None, None),
            // Made by an unrecorded sync where nothing was: install's own.
            (None, Some(_)) if unrecorded.holds(&path, &now_hash) => (None, None),
            (None, Some((bytes, m))) => (Some(store_object(root, dir, &bytes)?), m),
        };
        fresh.push(Record {
            path,
            before,
            before_mode,
            // As found: install's own output, or the user's file as it was.
            after: now_hash,
            after_mode: now_mode,
            pending: Some(Pending {
                after: hash_of(&p.op),
                // As `apply` sets it.
                after_mode: match &p.op {
                    Op::Write(_, m) => m.or(now_mode).or(Some(0o644)),
                    _ => None,
                },
            }),
        });
    }
    // A name another took over is that file: its own removal (the old name
    // of a case-only rename) needs no record of its own.
    fresh.retain(|f| !superseded.contains(&f.path));
    manifest
        .records
        .retain(|r| !superseded.contains(&r.path) && !fresh.iter().any(|f| f.path == r.path));
    manifest
        .records
        .extend(fresh.into_iter().filter(Record::worth_keeping));
    save_manifest(root, dir, &mut manifest)?;
    Ok(manifest)
}

/// After install wrote: each of this install's records confirmed where the
/// file is now as planned (or as planned under another of its names). One
/// that isn't, because something else wrote it meanwhile, stays pending,
/// so undo refuses it rather than take that write for install's.
pub(crate) fn record_after(
    root: &Path,
    dir: &Path,
    mut manifest: Manifest,
    plan: &[Planned],
) -> Result<(), RunError> {
    let writes: Vec<&Planned> = plan
        .iter()
        .filter(|p| matches!(p.op, Op::Write(..) | Op::Remove))
        .collect();
    for r in &mut manifest.records {
        let path = root.join(&r.path);
        if r.pending.is_none() || !writes.iter().any(|p| p.path == path) {
            continue;
        }
        // By handle, as install read it; a path that leads nowhere install
        // would follow now just stays unconfirmed.
        let found = tree(root)?
            .locate(&inside(root, &path), true)
            .ok()
            .and_then(|at| tree(root).ok()?.read(&at).ok().flatten());
        let now = found.as_ref().map(|(b, _)| sha256(b));
        let as_planned = writes
            .iter()
            .any(|p| hash_of(&p.op) == now && (p.path == path || same_file(&p.path, &path)));
        if as_planned {
            r.after = now;
            r.after_mode = found.and_then(|(_, m)| m);
            r.pending = None;
        }
    }
    manifest.records.retain(Record::worth_keeping);
    save_manifest(root, dir, &mut manifest)
}

type RecordStamp = (u64, u64, i64, i64);

/// Records are replaced by rename. Compare identity as well as change time
/// so a rewrite with the same contents also invalidates the preview.
fn undo_record_stamps(
    root: &Path,
    dir: &Path,
) -> Result<[Option<RecordStamp>; UNDO_RECORDS.len()], RunError> {
    let mut stamps = [None; UNDO_RECORDS.len()];
    for (stamp, name) in stamps.iter_mut().zip(UNDO_RECORDS) {
        let path = dir.join(name);
        match fs::metadata(&path) {
            Ok(m) => *stamp = Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(file_error(CODE_READ, root, &path, "inspect", e)),
        }
    }
    Ok(stamps)
}

const UNDO_PREVIEW_ATTEMPTS: usize = 3;

fn undo_concurrent_change() -> RunError {
    RunError::new(
        ErrorKind::Conflict,
        Code::InstallUndoConcurrentChange.as_str(),
        "install's undo record is pending or changed during the preview",
    )
    .with_hint("wait for install or skills sync to finish, then retry install --undo --dry-run")
}

/// `mdkg install --undo`'s files: puts back every file install changed in
/// this project, as it was before install first changed it, and refuses
/// (with nothing changed) where a file was edited since install last wrote
/// it. It can be run again after a crash, of install or of undo: a file
/// already as it was before is left alone. With `dry_run`, reports what
/// would change without taking the undo lock or writing files. `None` when
/// install recorded nothing here. For apply, the caller holds the undo lock
/// ([`super::apply::lock_undo`]); `hooks:git` is also the caller's.
pub fn undo_files(
    root: &Path,
    dir: &Path,
    dry_run: bool,
) -> Result<Option<InstallReport>, RunError> {
    if !dry_run {
        return undo_files_once(root, dir, false);
    }
    for _ in 0..UNDO_PREVIEW_ATTEMPTS {
        let before = undo_record_stamps(root, dir)?;
        let result = undo_files_once(root, dir, true);
        if result
            .as_ref()
            .is_err_and(|e| e.code == Code::InstallUndoConcurrentChange.as_str())
        {
            return result;
        }
        let after = undo_record_stamps(root, dir)?;
        let [manifest_before, ..] = before;
        let [manifest_after, ..] = after;
        // A sync can publish and confirm a pending manifest between reads.
        // A replacement means that this preview may have overlapped its writes.
        if manifest_after != manifest_before {
            return Err(undo_concurrent_change());
        }
        if after == before {
            return result;
        }
    }
    Err(undo_concurrent_change())
}

fn undo_files_once(
    root: &Path,
    dir: &Path,
    dry_run: bool,
) -> Result<Option<InstallReport>, RunError> {
    let ignored = load_ignore_record(root, dir)?;
    let excluded = load_exclude_record(root, dir)?;
    let Some(manifest) = load_manifest(root, dir)?
        .filter(|m| !m.records.is_empty() || !m.created_dirs.is_empty())
        .or_else(|| {
            (ignored.is_some() || excluded.is_some()).then(|| Manifest {
                version: MANIFEST_VERSION,
                root: String::new(),
                records: Vec::new(),
                created_dirs: Vec::new(),
                checkout: String::new(),
            })
        })
    else {
        return Ok(None);
    };
    #[cfg(any(test, feature = "__test-points"))]
    if dry_run {
        super::test_points::fire("undo-preview-manifest");
    }
    // The writer can be changing mirrors while both manifest stamps match.
    if dry_run && manifest.records.iter().any(|r| r.pending.is_some()) {
        return Err(undo_concurrent_change());
    }
    let mut changed = Vec::new();
    let mut plan = Vec::new();
    for r in &manifest.records {
        let path = root.join(&r.path);
        let at = locate(root, &path, true)?;
        let now = read_at(root, &path, &at)?;
        let mut now_hash = now.as_ref().map(|(b, _)| sha256(b));
        let mut now_mode = now.as_ref().and_then(|(_, m)| *m);
        // On a case-insensitive disk, another record's file can answer to
        // this name (install removed `notes.md`, then wrote `Notes.md`): the
        // file is that record's, and this name has none of its own.
        // Only a file install wrote: one it merely found there is the
        // user's, and stays.
        let aliased = !r.by_install(&now_hash, now_mode)
            && manifest.records.iter().any(|q| {
                q.path != r.path
                    && same_name_here(root, &q.path, &path)
                    && q.by_install(&now_hash, now_mode)
                    && now_hash != q.before
            });
        if aliased {
            (now_hash, now_mode) = (None, None);
        }
        // Already as it was before install (a deleted file install made, or
        // an earlier undo that stopped halfway), mode included.
        if now_hash == r.before
            && (r.before.is_none() || r.before_mode.is_none() || now_mode == r.before_mode)
        {
            continue;
        }
        if !r.by_install(&now_hash, now_mode) {
            changed.push(crate::digest::clean(&r.path));
            continue;
        }
        let (op, action) = match &r.before {
            Some(id) => {
                let object = dir.join("objects").join(id);
                let bytes = fs::read(&object)
                    .map_err(|e| file_error(CODE_READ, root, &object, "read", e))?;
                if sha256(&bytes) != *id {
                    return Err(unmergeable(
                        root,
                        &object,
                        "doesn't hold what install recorded",
                    ));
                }
                let action = if now_hash.is_some() {
                    Action::Updated
                } else {
                    Action::Created
                };
                (Op::Write(bytes, r.before_mode), action)
            }
            None => (Op::Remove, Action::Removed),
        };
        let at = match op {
            Op::Remove => locate(root, &path, false)?,
            _ => at,
        };
        plan.push(Planned {
            path,
            action,
            op,
            at,
        });
    }
    // Install's lines in .gitignore, not the file: a later edit there
    // never makes undo refuse.
    if let Some(record) = &ignored
        && let Some(p) = ignore_undo(root, record)?
    {
        plan.push(p);
    }
    // Likewise its lines in the clone's info/exclude, which is outside the
    // checkout: written after the files.
    let (unexcluded, handed) = match &excluded {
        Some(record) => exclude_undo(root, dir, record)?,
        None => (None, Vec::new()),
    };
    let removed: Vec<PathBuf> = plan
        .iter()
        .filter(|p| matches!(p.op, Op::Remove))
        .map(|p| p.path.clone())
        .collect();
    let made: Vec<PathBuf> = manifest.created_dirs.iter().map(|d| root.join(d)).collect();
    // A file goes back where there's now a folder only when install made
    // the folder and this undo empties it; never onto a link to a folder.
    for p in plan.iter().filter(|p| matches!(p.op, Op::Write(..))) {
        let meta = fs::symlink_metadata(&p.path);
        let folder = meta.as_ref().is_ok_and(|m| m.is_dir());
        let linked_folder = meta.is_ok_and(|m| m.file_type().is_symlink()) && p.path.is_dir();
        let name = rel(root, &p.path);
        if linked_folder
            || folder && !(made.contains(&p.path) && emptied_by(&p.path, &removed, &made))
        {
            changed.push(crate::digest::clean(&name));
        }
    }
    if !changed.is_empty() {
        return Err(RunError::usage(
            CODE_UNDO_CHANGED,
            format!(
                "these files changed since install wrote them, so nothing was undone: {}",
                changed.join(", ")
            ),
        )
        .with_hint(format!(
            "put them back as install left them, or remove install's part by hand (the mdkg \
             MCP entries and the AGENTS.md block) and delete the record in {}",
            dir.display()
        )));
    }
    let canon_root =
        fs::canonicalize(root).map_err(|e| file_error(CODE_READ, root, root, "resolve", e))?;
    refuse_secret_landings(root, &canon_root, &plan)?;
    for p in &plan {
        check_destination(root, &canon_root, &p.path, &removed)?;
        refuse_linked(root, &canon_root, p)?;
    }
    // Two restores that can't both be written (one file on this disk, or
    // a file where the other needs a folder): one would be lost, or undo
    // would stop halfway.
    let writes: Vec<&Planned> = plan
        .iter()
        .filter(|p| matches!(p.op, Op::Write(..)))
        .collect();
    let paths: Vec<&Path> = writes.iter().map(|p| p.path.as_path()).collect();
    for (i, j, clash) in clashing_writes(root, &canon_root, &paths, dry_run)? {
        let (a, b) = (writes[i], writes[j]);
        let (Op::Write(x, xm), Op::Write(y, ym)) = (&a.op, &b.op) else {
            continue;
        };
        let why = match clash {
            Clash::OneFile if x == y && xm == ym => continue,
            Clash::OneFile => {
                "are one file on this disk, and each was something else before install"
            }
            Clash::FileAndFolder => {
                "can't both be put back: one is a file where the other needs a folder"
            }
        };
        return Err(RunError::usage(
            CODE_UNDO_CHANGED,
            format!(
                "{} and {} {why}, so nothing was undone",
                crate::digest::clean(&rel(root, &a.path)),
                crate::digest::clean(&rel(root, &b.path))
            ),
        )
        .with_hint(format!(
            "their earlier contents are in {} and {}: put back what you want by hand, then \
             delete the record folder {}",
            dir.join("objects").join(sha256(x)).display(),
            dir.join("objects").join(sha256(y)).display(),
            dir.display()
        )));
    }
    if !dry_run {
        // Deepest first, so a parent goes once its children have; never one
        // a restore lands inside (through a link), which would leave it
        // nowhere to go. One a restored file replaces still goes.
        let lands: Vec<PathBuf> = paths
            .iter()
            .filter_map(|w| landing(&canon_root, w))
            .map(|l| canon_root.join(l))
            .collect();
        let mut made: Vec<PathBuf> = made
            .into_iter()
            .filter(|d| {
                !fs::canonicalize(d).is_ok_and(|real| {
                    lands.iter().any(|l| {
                        l.strip_prefix(&real)
                            .is_ok_and(|r| !r.as_os_str().is_empty())
                    })
                })
            })
            .collect();
        made.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        apply(root, &plan, Some(&made))?;
        if let Ok(tree) = at::Tree::open(root) {
            for d in &made {
                let _ = tree.remove_empty_dir(d.strip_prefix(root).unwrap_or(d));
            }
        }
        for (other, record) in &handed {
            save_exclude_record(root, other, record)?;
        }
        if let (Some(record), Some(text)) = (&excluded, &unexcluded) {
            write_atomically(root, Path::new(&record.file), text.as_bytes())?;
        }
        let _ = fs::remove_dir_all(dir);
    }
    let changes = plan
        .iter()
        .map(|p| Change {
            path: rel(root, &p.path),
            action: p.action,
        })
        .collect();
    let mut notes = Vec::new();
    if unexcluded.is_some() {
        notes.push(if dry_run {
            "dry run: install's lines would leave the clone's info/exclude".to_string()
        } else {
            "install's lines are out of the clone's info/exclude".to_string()
        });
    }
    if dry_run {
        notes.push("dry run: nothing was undone".into());
    }
    Ok(Some(InstallReport { changes, notes }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::ignore::{exclude_lines, ignore_files};
    use crate::install::mirrors::sync_skills;
    use crate::install::test_points::{on, root, skill};

    fn add_ignores_during_preview(root: PathBuf, record: PathBuf, changes: usize) {
        on("undo-preview-manifest", move || {
            ignore_files(&root, &[&format!("during-{changes}")], Some(&record))
                .expect("concurrent ignore write");
            if changes > 1 {
                add_ignores_during_preview(root, record, changes - 1);
            }
        });
    }

    #[test]
    fn undo_preview_retries_after_an_ignore_record_change() {
        let r = root("undo-preview-retry");
        let dir = r.join("install-record");
        skill(&r, &[("notes.md", "0")]);
        sync_skills(&r, false, Some(&dir)).expect("initial sync");
        add_ignores_during_preview(r.clone(), dir.clone(), 1);

        let report = undo_files(&r, &dir, true)
            .expect("consistent preview after retry")
            .expect("undo record");
        fs::remove_dir_all(r).expect("clean fixture");
        assert!(
            report
                .changes
                .iter()
                .any(|change| change.path == ".gitignore" && change.action == Action::Removed)
        );
    }

    #[test]
    fn undo_preview_refuses_after_three_ignore_record_changes() {
        let r = root("undo-preview-retry-limit");
        let dir = r.join("install-record");
        skill(&r, &[("notes.md", "0")]);
        sync_skills(&r, false, Some(&dir)).expect("initial sync");
        add_ignores_during_preview(r.clone(), dir.clone(), 3);

        let preview = undo_files(&r, &dir, true);
        let ignores = fs::read_to_string(r.join(".gitignore")).expect("ignore file");
        fs::remove_dir_all(r).expect("clean fixture");
        assert_eq!(ignores, "/during-3\n/during-2\n/during-1\n");
        assert_eq!(
            preview
                .expect_err("all three attempts overlapped a write")
                .code,
            "install.undo_concurrent_change"
        );
    }

    #[test]
    fn undo_preview_refuses_a_concurrent_recorded_skills_sync() {
        let r = root("undo-preview-sync");
        let dir = r.join("install-record");
        let mirror = ".agents/skills/s/notes.md";
        skill(&r, &[("notes.md", "0")]);
        sync_skills(&r, false, Some(&dir)).expect("initial sync");
        assert!(recorded_paths(&r, &dir).iter().any(|p| p == mirror));
        fs::remove_file(dir.with_extension("lock")).expect("remove fixture lock");
        let project = r.clone();
        let record = dir.clone();
        on("undo-preview-manifest", move || {
            assert!(!record.with_extension("lock").exists());
            skill(&project, &[("notes.md", "1")]);
            sync_skills(&project, false, Some(&record)).expect("concurrent sync");
            fs::remove_file(record.with_extension("lock")).expect("remove writer's lock file");
        });

        let concurrent = undo_files(&r, &dir, true);
        let preview = undo_files(&r, &dir, true);
        let contents = fs::read_to_string(r.join(mirror)).expect("mirror after preview");
        fs::write(r.join(mirror), "user edit").expect("edit mirror after sync");
        let edited = undo_files(&r, &dir, true);
        let lock_created = dir.with_extension("lock").exists();
        fs::remove_dir_all(r).expect("clean fixture");
        assert_eq!(
            concurrent.expect_err("sync ran during preview").code,
            "install.undo_concurrent_change"
        );
        let report = preview
            .expect("consistent preview after sync")
            .expect("undo record");
        assert!(
            report
                .changes
                .iter()
                .any(|change| { change.path == mirror && change.action == Action::Removed })
        );
        assert_eq!(contents, "1");
        assert_eq!(
            edited.expect_err("stable user edit").code,
            CODE_UNDO_CHANGED
        );
        assert!(!lock_created);
    }

    #[test]
    fn undo_preview_refuses_a_pending_file_to_directory_sync() {
        for already_pending in [true, false] {
            let r = root("undo-preview-pending");
            let dir = r.join("install-record");
            let mirror = r.join(".agents/skills/s/notes.md");
            fs::create_dir_all(mirror.parent().expect("mirror folder")).expect("mkdir");
            fs::write(&mirror, "original").expect("original mirror");
            skill(&r, &[("notes.md", "installed")]);
            sync_skills(&r, false, Some(&dir)).expect("initial sync");
            fs::remove_file(dir.with_extension("lock")).expect("remove fixture lock");

            let child = mirror.join("child.md");
            let plan = [
                Planned {
                    at: locate(&r, &mirror, false).expect("locate old file"),
                    path: mirror,
                    op: Op::Remove,
                    action: Action::Removed,
                },
                super::super::plan_text(
                    child.clone(),
                    locate(&r, &child, true).expect("locate child"),
                    None,
                    "child".into(),
                ),
            ];
            if already_pending {
                record_before(&r, &dir, &plan).expect("publish pending manifest before preview");
            }
            let project = r.clone();
            let record = dir.clone();
            on("undo-preview-manifest", move || {
                assert!(!record.with_extension("lock").exists());
                if !already_pending {
                    record_before(&project, &record, &plan)
                        .expect("publish pending manifest during preview");
                }
                // Sync has written the new mirror shape but is still pending.
                super::super::apply::apply_all(&project, &plan).expect("swap file for directory");
            });

            let preview = undo_files(&r, &dir, true);
            let contents = fs::read_to_string(child).expect("child after preview");
            let lock_created = dir.with_extension("lock").exists();
            fs::remove_dir_all(r).expect("clean fixture");
            let err = preview.expect_err("sync is still pending");
            assert_eq!(err.kind, ErrorKind::Conflict);
            assert_eq!(err.code, "install.undo_concurrent_change");
            assert_eq!(contents, "child");
            assert!(!lock_created);
        }
    }

    #[test]
    fn undo_preview_verifies_only_distinct_ascii_restore_names() {
        for (names, verified) in [
            (&["Straße.md", "STRASSE.md"][..], false),
            (&["Straße.md"][..], false),
            (&["notes.md", "NOTES.md"][..], false),
            (&["notes.md", "draft.md"][..], true),
        ] {
            let r = root("undo-preview-absent-restores");
            let dir = r.join("install-record");
            let original = store_object(&r, &dir, b"original").expect("store original bytes");
            let mut manifest = Manifest {
                version: MANIFEST_VERSION,
                root: canonical_root(&r).expect("canonical root"),
                records: names
                    .iter()
                    .map(|name| Record {
                        path: format!(".agents/skills/s/{name}"),
                        before: Some(original.clone()),
                        before_mode: None,
                        after: None,
                        after_mode: None,
                        pending: None,
                    })
                    .collect(),
                ..Manifest::default()
            };
            save_manifest(&r, &dir, &mut manifest).expect("save undo record");
            let preview = undo_files(&r, &dir, true);
            assert!(!r.join(".agents").exists());
            assert!(!dir.with_extension("lock").exists());
            fs::remove_dir_all(r).expect("clean fixture");
            if verified {
                let report = preview.expect("verified names").expect("undo record");
                assert_eq!(report.changes.len(), names.len());
                assert!(report.changes.iter().all(|c| c.action == Action::Created));
            } else {
                assert_eq!(
                    preview.expect_err("unverified restore names").code,
                    "install.undo_names_unverified",
                    "{names:?}"
                );
            }
        }
    }

    #[test]
    fn undo_preview_with_multiple_restores_does_not_probe_the_disk() {
        let r = root("undo-preview-restores");
        let dir = r.join("install-record");
        skill(&r, &[("notes.md", "installed")]);
        for mirror in [".agents", ".claude"] {
            let skill_dir = r.join(mirror).join("skills/s");
            fs::create_dir_all(&skill_dir).expect("mirror folder");
            fs::write(skill_dir.join("notes.md"), "original").expect("existing mirror");
        }
        sync_skills(&r, false, Some(&dir)).expect("initial sync");
        on("undo-name-probe", || {
            panic!("preview cannot create a scratch file")
        });

        let preview = undo_files(&r, &dir, true);
        fs::remove_dir_all(r).expect("clean fixture");
        let report = preview.expect("preview").expect("undo record");
        assert_eq!(
            report
                .changes
                .iter()
                .filter(|c| c.action == Action::Updated)
                .count(),
            2,
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_checkout_id_is_read_only_from_a_plain_file_holding_one() {
        // A link at the id's place, or text that's no id, is no id, so
        // nothing it leads to is copied into a record.
        let r = root("idplain");
        fs::create_dir_all(r.join(".git")).expect("git dir");
        let secret = r.join("secret");
        fs::write(&secret, "01a19b00-0000-7000-8000-000000000000\n").expect("w");
        std::os::unix::fs::symlink(&secret, r.join(".git").join(CHECKOUT_ID)).expect("ln");
        assert_eq!(checkout_stamp(&r), "", "never through a link");
        fs::remove_file(r.join(".git").join(CHECKOUT_ID)).expect("rm");
        fs::write(r.join(".git").join(CHECKOUT_ID), "not an id\n").expect("w");
        assert_eq!(checkout_stamp(&r), "", "no id");
        let id = stamp_checkout(&r).expect("stamp");
        assert!(uuid::Uuid::parse_str(&id).is_ok(), "{id}");
        assert_eq!(checkout_stamp(&r), id);
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_git_folder_reached_through_a_link_has_its_own_id() {
        // `.git` a link to a git folder, which git accepts: a record from
        // the checkout before, at the same path, is stale.
        let r = root("gitlink");
        let first = root("gitlink-first");
        std::os::unix::fs::symlink(&first, r.join(".git")).expect("ln");
        let id = stamp_checkout(&r).expect("stamp");
        assert!(!id.is_empty());
        assert!(!is_stale(&r, &id));
        let second = root("gitlink-second");
        fs::remove_file(r.join(".git")).expect("rm");
        std::os::unix::fs::symlink(&second, r.join(".git")).expect("ln");
        assert!(is_stale(&r, &id), "another git folder now");
        let _ = (
            fs::remove_dir_all(r),
            fs::remove_dir_all(first),
            fs::remove_dir_all(second),
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_git_link_to_a_gitfile_names_its_git_folder() {
        // `.git` a link to a gitfile, which git accepts.
        let r = root("gitfilelink");
        let gitdir = root("gitfilelink-dir");
        let gitfile = root("gitfilelink-file").join("gitfile");
        fs::write(&gitfile, format!("gitdir: {}\n", gitdir.display())).expect("w");
        std::os::unix::fs::symlink(&gitfile, r.join(".git")).expect("ln");
        let id = stamp_checkout(&r).expect("stamp");
        assert!(!id.is_empty());
        assert!(
            gitdir.join(CHECKOUT_ID).is_file(),
            "kept in the git folder it names"
        );
        let _ = (fs::remove_dir_all(r), fs::remove_dir_all(gitdir));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_exclude_record_refuses_the_set_aside() {
        // Its lines would lose their owner.
        use std::os::unix::fs::PermissionsExt as _;
        let r = root("unreadable-aside");
        fs::create_dir_all(r.join(".git")).expect("git dir");
        let common = root("unreadable-aside-common");
        let file = common.join("info/exclude");
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, "").expect("w");
        let dir = common.join("mdkg/install/a");
        exclude_lines(&r, &file, &["/.mcp.json".to_string()], Some(&dir)).expect("added");
        // A readable stale record beside it, so the folder is set aside.
        ignore_files(&r, &[".codex/hooks.json"], Some(&dir)).expect("ignored");
        fs::remove_dir_all(r.join(".git")).expect("rm");
        fs::create_dir_all(r.join(".git")).expect("new git dir");
        let record = dir.join(EXCLUDE_RECORD);
        fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).expect("chmod");
        let readable = fs::read(&record).is_ok();
        let result = set_aside_stale(&r, &dir);
        fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).expect("chmod");
        if !readable {
            assert!(result.is_err(), "refused");
            assert!(dir.join(EXCLUDE_RECORD).is_file(), "left in place");
        }
        // A .gitignore record that isn't one refuses it too.
        fs::write(dir.join(IGNORE_RECORD), "not json").expect("w");
        let e = set_aside_stale(&r, &dir).expect_err("refused");
        assert!(e.message.contains(".gitignore lines"), "{e:?}");
        assert!(dir.join(EXCLUDE_RECORD).is_file(), "left in place");
        let _ = (fs::remove_dir_all(r), fs::remove_dir_all(common));
    }
}
