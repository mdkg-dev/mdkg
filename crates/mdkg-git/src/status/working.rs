//! A worktree's files as `git ls-files --cached --others
//! --exclude-standard` names them, read strictly in-process: the
//! credential gate's scope (docs/design/xcheck.md §4). It starts no `git`:
//! a layout the in-process reads can't answer (a discovery override,
//! reftable, a sparse index, a submodule, `core.excludesFile`) is refused,
//! never handed to git. The untracked files come from the one checkout
//! walker ([`super::walk`]), under [`super::Budget::DEFAULT`].

use std::collections::BTreeSet;
use std::io;
use std::ops::ControlFlow;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use super::walk::{Class, Excludes, Walk, everywhere};
use crate::{failure, status};

/// Every path the index lists (once, whatever its stage) and every file
/// or symbolic link the ignore rules don't ignore, relative to the
/// worktree's top `root`, in byte order. The ignore rules are the
/// `.gitignore` files and `info/exclude`; a repository whose own config
/// sets `core.excludesFile` is refused, since its rules could hide a file
/// from the caller. A nested repository the rules don't ignore, a folder
/// that can't be read and a walk past its budget are errors naming them.
/// A listed path may be gone from the worktree (an unstaged deletion): the
/// caller reads what is there. It runs under
/// [`crate::children::without_spawn`].
pub fn files(root: &Path) -> io::Result<Vec<PathBuf>> {
    crate::children::without_spawn(|| files_in_process(root)).and_then(|found| found)
}

fn files_in_process(root: &Path) -> io::Result<Vec<PathBuf>> {
    let root = root
        .canonicalize()
        .map_err(|e| failure(format!("{}: {e}", root.display())))?;
    let checkout = super::committed::located(&root)?;
    if checkout.top != root {
        return Err(failure(format!(
            "{}: not a worktree's top ({} is)",
            root.display(),
            checkout.top.display()
        )));
    }
    let refused = |r: status::Refusal| failure(format!("{}: {r}", root.display()));
    let mut spent = status::Spent::new(status::Budget::DEFAULT);
    let ix = status::indexed(&checkout, &mut spent).map_err(refused)?;
    let mut out: BTreeSet<Vec<u8>> = ix
        .index
        .entries()
        .iter()
        .map(|e| e.path(&ix.index).to_vec())
        .collect();
    let how = Walk {
        scope: &everywhere,
        want: &[Class::Untracked, Class::Nested],
        excludes: Excludes::Refuse,
    };
    let mut nested = None;
    status::walk::walk_checkout(&checkout, &ix, &how, &mut spent, &mut |entry| {
        if entry.class == Class::Nested {
            nested = Some(entry.path.to_path_buf());
            return ControlFlow::Break(());
        }
        out.insert(entry.path.as_os_str().as_bytes().to_vec());
        ControlFlow::Continue(())
    })
    .map_err(refused)?;
    if let Some(rel) = nested {
        return Err(failure(format!(
            "{}: a nested repository the ignore rules don't ignore",
            rel.display()
        )));
    }
    Ok(out.into_iter().map(|p| status::path_of(&p)).collect())
}

#[cfg(test)]
mod tests;
