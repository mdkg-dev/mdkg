//! Strict, in-process proof that a worktree is exactly its HEAD commit:
//! the read an affected check makes before it plans and after its tests.
//! It starts no `git`: a layout the in-process reads can't answer (a
//! discovery override, reftable, a sparse or intent-to-add index, a
//! submodule) is refused, never handed to git.
//!
//! Refused besides: a worktree whose top isn't the folder asked about, a
//! HEAD other than the one expected, an index entry flagged
//! assume-unchanged or skip-worktree, an unmerged index, an untracked file
//! (or nested repository) the ignore rules don't ignore, an index that
//! differs from HEAD's tree, and a tracked file whose bytes, type or
//! executable bit differ from HEAD's. Each tracked file is read raw,
//! through no-follow opens from the top down, so a linked parent folder
//! can't stand in for a tracked one, and hashed as git hashes a blob: no
//! attribute or filter applies, so an `eol` rule can't hide a change.
//! Writes restored between two reads aren't seen.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use gix::index::entry::{Flags, Stage};
use gix::objs::tree::EntryKind;
use rustix::fs::{CWD, FileType, Mode, OFlags};

use crate::{Checkout, discover, failure, objects, status};

pub(super) fn located(dir: &Path) -> io::Result<Checkout> {
    let (git_dir, common, top, format) = discover::locate(dir)
        .ok_or_else(|| {
            failure(format!(
                "{}: only git can read this checkout's layout, and a strict read starts no git",
                dir.display()
            ))
        })?
        .map_err(|why| failure(format!("{}: {why}", dir.display())))?;
    Ok(Checkout {
        top_id: status::top_identity(&top)?,
        top,
        git_dir,
        common,
        empty_tree: if format == "sha256" {
            crate::EMPTY_TREE_SHA256
        } else {
            crate::EMPTY_TREE_SHA1
        },
        pinned: false,
    })
}

type Entries = BTreeMap<Vec<u8>, (EntryKind, gix::ObjectId)>;

/// Verifies that the worktree whose top is `root` is its HEAD, committed
/// and clean, and that HEAD is `expected` when one is given. Returns
/// HEAD's id. Every refusal is an error naming what was found. It runs
/// under [`crate::children::without_spawn`], so a read that would fall
/// back to git fails the verification instead.
pub fn verify(root: &Path, expected: Option<&str>) -> io::Result<String> {
    crate::children::without_spawn(|| verify_in_process(root, expected)).and_then(|found| found)
}

fn verify_in_process(root: &Path, expected: Option<&str>) -> io::Result<String> {
    let root = root
        .canonicalize()
        .map_err(|e| failure(format!("affected verification can't read the root: {e}")))?;
    let checkout = located(&root)?;
    if checkout.top != root {
        return Err(failure(
            "affected checkout identity differs from the verification root",
        ));
    }
    let unanswered = || failure("affected verification needs git for this repository's layout");
    let repo = objects::repo_for(&checkout)?.ok_or_else(unanswered)?;
    let head = repo
        .head_commit()
        .map_err(|e| failure(format!("affected verification can't read HEAD: {e}")))?;
    let head_id = head.id.to_string();
    drop(head);
    if expected.is_some_and(|e| e != head_id) {
        return Err(failure(
            "incomplete affected verification: HEAD changed during the run",
        ));
    }
    let index = status::read_index(&repo, &checkout)?.ok_or_else(|| {
        failure("incomplete affected verification: a submodule, sparse or intent-to-add index needs separate checks")
    })?;
    let indexed = index_entries(&index)?;
    let tree = head_entries(&checkout, &head_id)?;
    let ix = status::Indexed { repo, index };
    untracked(&checkout, &ix)?;
    let repo = ix.repo;
    if tree != indexed {
        return Err(failure(
            "affected verification requires a clean committed index",
        ));
    }
    let hash = repo.object_hash();
    for (name, (kind, id)) in &tree {
        let bytes = read_raw(&root, name, *kind)?;
        let actual = gix::objs::compute_hash(hash, gix::objs::Kind::Blob, &bytes).map_err(|e| {
            failure(format!(
                "affected verification can't hash a tracked input: {e}"
            ))
        })?;
        if actual != *id {
            return Err(failure(
                "affected verification requires tracked bytes to match HEAD",
            ));
        }
    }
    Ok(head_id)
}

/// HEAD's files, read by STRICTGITREAD's [`crate::history::tree_entries`]
/// (which refuses a shallow, grafted or reftable repository and a bad
/// tree path). A submodule is refused here.
fn head_entries(checkout: &Checkout, head: &str) -> io::Result<Entries> {
    let mut out = Entries::new();
    for entry in crate::history::tree_entries(&checkout.common, head)? {
        let kind = match entry.mode {
            "100644" => EntryKind::Blob,
            "100755" => EntryKind::BlobExecutable,
            "120000" => EntryKind::Link,
            "160000" => {
                return Err(failure(
                    "incomplete affected verification: submodules need separate checks",
                ));
            }
            other => return Err(failure(format!("HEAD's tree has an entry of mode {other}"))),
        };
        let id = gix::ObjectId::from_hex(entry.oid.as_bytes())
            .map_err(|e| failure(format!("HEAD's tree can't be read: {e}")))?;
        out.insert(entry.path, (kind, id));
    }
    Ok(out)
}

fn index_entries(index: &gix::index::File) -> io::Result<Entries> {
    let mut out = Entries::new();
    for entry in index.entries() {
        if entry
            .flags
            .intersects(Flags::ASSUME_VALID | Flags::SKIP_WORKTREE)
        {
            return Err(failure(
                "affected verification refuses assume-unchanged/skip-worktree index flags",
            ));
        }
        let name = entry.path(index).to_vec();
        if entry.flags.stage() != Stage::Unconflicted || out.contains_key(&name) {
            return Err(failure("affected verification refuses an unmerged index"));
        }
        out.insert(name, (status::kind_of(entry.mode)?, entry.id));
    }
    Ok(out)
}

/// Fails on the first file (or nested repository) git would list as
/// untracked: not in the index and not ignored. Ignored folders aren't
/// entered ([`status::walk`]); a walk past [`status::Budget::DEFAULT`] or a
/// layout it doesn't read fails too.
fn untracked(checkout: &Checkout, ix: &status::Indexed) -> io::Result<()> {
    use status::walk::{Class, Excludes, Walk, everywhere};
    let how = Walk {
        scope: &everywhere,
        want: &[Class::Untracked, Class::Nested],
        excludes: Excludes::Refuse,
    };
    let mut found = None;
    let mut spent = status::Spent::new(status::Budget::DEFAULT);
    status::walk::walk_checkout(checkout, ix, &how, &mut spent, &mut |entry| {
        found = Some(entry.class);
        std::ops::ControlFlow::Break(())
    })
    .map_err(|r| {
        failure(format!(
            "affected verification can't list untracked files: {r}"
        ))
    })?;
    match found {
        None => Ok(()),
        Some(Class::Nested) => Err(failure(
            "affected verification requires a clean checkout (a nested repository)",
        )),
        Some(_) => Err(failure(
            "affected verification requires a clean checkout (untracked files)",
        )),
    }
}

/// A tracked entry's raw bytes (a link's text), read through no-follow
/// opens from `root` down: a link anywhere on the way is refused.
fn read_raw(root: &Path, name: &[u8], kind: EntryKind) -> io::Result<Vec<u8>> {
    let parts: Vec<&[u8]> = name.split(|&b| b == b'/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == b"." || *p == b"..")
    {
        return Err(failure("invalid tracked input path"));
    }
    let unreadable = |_| failure("affected verification cannot read a tracked input");
    let folder_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut folder: OwnedFd =
        rustix::fs::openat(CWD, root, folder_flags, Mode::empty()).map_err(unreadable)?;
    let (last, parents) = parts
        .split_last()
        .ok_or_else(|| failure("invalid tracked input path"))?;
    for part in parents {
        folder = rustix::fs::openat(
            &folder,
            OsStr::from_bytes(part),
            folder_flags,
            Mode::empty(),
        )
        .map_err(unreadable)?;
    }
    let last = OsStr::from_bytes(last);
    match kind {
        EntryKind::Link => {
            let text = rustix::fs::readlinkat(&folder, last, Vec::new()).map_err(unreadable)?;
            Ok(text.into_bytes())
        }
        EntryKind::Blob | EntryKind::BlobExecutable => {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let fd = rustix::fs::openat(&folder, last, flags, Mode::empty()).map_err(unreadable)?;
            let stat = rustix::fs::fstat(&fd).map_err(unreadable)?;
            let executable = stat.st_mode & 0o111 != 0;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
                || executable != (kind == EntryKind::BlobExecutable)
            {
                return Err(failure(
                    "affected verification found a changed tracked file type/mode",
                ));
            }
            let mut bytes = Vec::new();
            std::fs::File::from(fd).read_to_end(&mut bytes)?;
            Ok(bytes)
        }
        EntryKind::Tree | EntryKind::Commit => Err(failure("unsupported tracked file mode")),
    }
}

#[cfg(test)]
mod tests;
