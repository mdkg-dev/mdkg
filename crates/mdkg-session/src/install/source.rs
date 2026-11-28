//! Where a worktree's skills come from ([`skills_source`]): its own
//! `.mdkg/skills`, or, in a linked worktree that isn't on the settle
//! branch, that branch's commit of them, copied once into this user's
//! private folder.

use std::fs;
use std::path::{Path, PathBuf};

use super::mirrors::write_refused;
use super::{CODE_READ, CODE_WRITE, skill_md};
use crate::error::RunError;

/// Where a checkout-mode worktree's skills come from: [`skills_source`]'s
/// answer.
#[derive(Debug)]
pub struct SkillsSource {
    /// The folder whose `.mdkg/skills/` is projected, listed and shown.
    pub dir: PathBuf,
    /// The graph the skills' includes are filled from: the worktree's own,
    /// or for a copy the graph committed with it.
    pub graph: skill_md::Graph,
    /// The settle branch's commit the skills were read from, or `None`
    /// for the worktree's own files.
    pub committed: Option<CommittedSkills>,
}

/// The commit a worktree's skills were read from, when it isn't the
/// worktree's own files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedSkills {
    /// The branch work settles on (`mdkg.mainRef`, then `main`).
    pub branch: String,
    /// Its commit, a full id.
    pub commit: String,
}

impl CommittedSkills {
    /// "the skills committed on main at <commit>", as sync's note and
    /// show's text put it.
    pub fn describe(&self) -> String {
        format!("the skills committed on {} at {}", self.branch, self.commit)
    }
}

/// The folder whose `.mdkg/skills/` a checkout-mode worktree at `top`
/// projects its skill mirrors from, and lists and shows its skills from,
/// with the graph their includes are filled from: one rule for `skills
/// sync`, the mirror check, `skills list` and `skills show` (DECISION D1,
/// 2026-11-13). The repository's primary checkout uses its own files on
/// any branch, edits not yet committed included (DECISION D2,
/// 2026-11-13); so does a linked worktree on the branch work settles on
/// (`mdkg.mainRef` in the repository's config, then `main`; never the
/// environment), and any worktree of a repository without that branch, or
/// whose branch has no skills folder. Any other linked worktree, such as a
/// lane's on a task branch, reads the settle branch's
/// committed skills and fills their includes from the graph of that same
/// commit, so a stale or candidate-edited copy never reaches the mirrors
/// agents read. That tree is read in-process from git objects into a folder
/// under the repository's git folder named by its tree id: a new commit
/// there is read on the next call, with nothing to invalidate, and the
/// copies of older trees are removed. The copy is checked against the tree
/// on every call and written again when it differs. A process the git
/// folder refuses writes to (an agent's sandbox) keeps that copy in this
/// user's own folder under the temporary folder instead, by the same rule.
/// Read only when called (no watcher, no timer).
pub fn skills_source(top: &Path) -> Result<SkillsSource, RunError> {
    let own = || {
        Ok(SkillsSource {
            dir: top.to_path_buf(),
            graph: skill_md::Graph::at(top),
            committed: None,
        })
    };
    let Ok(checkout) = mdkg_git::checked_worktree(top) else {
        return own();
    };
    // The primary checkout (its git folder is the common one) keeps its
    // own files on any branch: only a linked worktree reads the settle
    // branch's commit.
    let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if real(&checkout.git_dir) == real(&checkout.common) {
        return own();
    }
    // A graph below the worktree's top keeps its own files: the settle
    // branch's skills folder is at the top.
    if fs::canonicalize(&checkout.top).ok() != fs::canonicalize(top).ok() {
        return own();
    }
    let settle = mdkg_git::configured_main_ref(top);
    // An unborn branch has nothing committed to compare.
    let Ok((_, branch)) = mdkg_git::head(top) else {
        return own();
    };
    if branch == settle {
        return own();
    }
    let cant = |e: std::io::Error| {
        RunError::failure(
            CODE_READ,
            format!("can't read the skills committed on {settle}: {e}"),
        )
    };
    let Some(commit) =
        mdkg_git::rev_verify(top, &format!("refs/heads/{settle}^{{commit}}")).map_err(cant)?
    else {
        return own();
    };
    let Some(tree) = mdkg_git::subtree(top, &commit, ".mdkg/skills").map_err(cant)? else {
        return own();
    };
    let files = mdkg_git::tree_files(top, &tree).map_err(cant)?;
    let made = |under: &str, e: std::io::Error| {
        RunError::failure(
            CODE_WRITE,
            format!("can't copy the skills committed on {settle} {under}: {e}"),
        )
    };
    let shared = checkout.common.join("mdkg").join("skills");
    let copy = match copy_skills_tree(&shared, &tree, &files) {
        Ok(copy) => copy,
        // A sandbox that writes the worktree but not the git folder: the
        // same copy goes in this user's own folder under the temporary
        // folder instead, checked against the tree on every call alike.
        Err(e) if write_refused(&e) => private_skills_copies(true)
            .and_then(|copies| copy_skills_tree(&copies, &tree, &files))
            .map_err(|e| made("in the temporary folder", e))?,
        Err(e) => return Err(made("under the git folder", e)),
    };
    Ok(SkillsSource {
        dir: copy,
        graph: skill_md::Graph::committed(top, &commit),
        committed: Some(CommittedSkills {
            branch: settle,
            commit,
        }),
    })
}

/// The skills tree `tree` (its `files`) copied into `copies/<tree>`, unless
/// a copy there already holds exactly those files; copies of other trees
/// are removed. Returns the copy's folder.
pub(crate) fn copy_skills_tree(
    copies: &Path,
    tree: &str,
    files: &[mdkg_git::TreeFile],
) -> std::io::Result<PathBuf> {
    let copy = copies.join(tree);
    let base = copy.join(".mdkg").join("skills");
    // A copy is trusted only while it still holds exactly the tree's files.
    if copy_matches(&base, files) {
        return Ok(copy);
    }
    fs::create_dir_all(copies)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let partial = copies.join(format!(".{tree}.{}.{nanos}", std::process::id()));
    if let Err(e) = write_skills_copy(&partial, files) {
        fs::remove_dir_all(&partial).ok();
        return Err(e);
    }
    // A copy that no longer matches the tree is replaced.
    if fs::symlink_metadata(&copy).is_ok() {
        fs::remove_dir_all(&copy).ok();
    }
    if let Err(e) = fs::rename(&partial, &copy) {
        fs::remove_dir_all(&partial).ok();
        // Another process made the same copy first.
        if !copy_matches(&base, files) {
            return Err(e);
        }
    }
    // Older trees' copies are of no further use: a worktree reads the
    // settle branch's tip. Best effort; a copy still being read is left.
    for entry in fs::read_dir(copies).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name != tree && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            fs::remove_dir_all(entry.path()).ok();
        }
    }
    Ok(copy)
}

/// This user's folder for skills copies under the temporary folder, for a
/// process that can't write the git folder: made private when `create`,
/// and refused when it's a link or another user's.
pub(crate) fn private_skills_copies(create: bool) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        let uid = rustix::process::geteuid().as_raw();
        let dir = std::env::temp_dir().join(format!("mdkg-skills-{uid}"));
        if create {
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} isn't a private folder of this user's", dir.display()),
            ));
        }
        Ok(dir)
    }
    #[cfg(not(unix))]
    {
        let dir = std::env::temp_dir().join("mdkg-skills");
        if create {
            fs::create_dir_all(&dir)?;
        }
        Ok(dir)
    }
}

/// Whether `base` holds exactly `files` (a skills tree's): each with its
/// content and kind, and nothing else. Links are compared only where they
/// are written (unix).
pub(crate) fn copy_matches(base: &Path, files: &[mdkg_git::TreeFile]) -> bool {
    fn count(dir: &Path, n: &mut usize) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let Ok(kind) = entry.file_type() else {
                return false;
            };
            if kind.is_dir() {
                if !count(&entry.path(), n) {
                    return false;
                }
            } else {
                *n += 1;
            }
        }
        true
    }
    let written = |f: &&mdkg_git::TreeFile| cfg!(unix) || f.kind != mdkg_git::FileKind::Link;
    let mut found = 0;
    if !fs::symlink_metadata(base).is_ok_and(|m| m.is_dir()) || !count(base, &mut found) {
        return false;
    }
    found == files.iter().filter(written).count()
        && files.iter().filter(written).all(|f| {
            let path = base.join(&f.path);
            let Ok(meta) = fs::symlink_metadata(&path) else {
                return false;
            };
            match f.kind {
                mdkg_git::FileKind::Link => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::ffi::OsStrExt as _;
                        meta.file_type().is_symlink()
                            && fs::read_link(&path)
                                .is_ok_and(|t| t.as_os_str().as_bytes() == f.data.as_slice())
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                }
                mdkg_git::FileKind::File | mdkg_git::FileKind::Executable => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        let executable = meta.permissions().mode() & 0o111 != 0;
                        if executable != (f.kind == mdkg_git::FileKind::Executable) {
                            return false;
                        }
                    }
                    meta.is_file() && fs::read(&path).is_ok_and(|d| d == f.data)
                }
            }
        })
}

/// Writes `files` (a skills tree's) into `<into>/.mdkg/skills/`, each with
/// its kind: a plain file, an executable or a link. A path with an empty,
/// `.`, `..` or `.git` part is refused: a tree git accepts has none. So is
/// a tree with two paths that name one file on a filesystem that ignores
/// case or Unicode normalization (macOS's default), such as a link `X`
/// beside a folder `x/`: written in order, the folder would resolve
/// through the link. Every write also checks that each folder above it is
/// a real folder, never a link, and creates a file or link only where
/// nothing is yet, so nothing is written outside the copy (the paths and
/// symlinks boundary rule).
pub(crate) fn write_skills_copy(into: &Path, files: &[mdkg_git::TreeFile]) -> std::io::Result<()> {
    let refuse = |what: String| std::io::Error::new(std::io::ErrorKind::InvalidData, what);
    for f in files {
        let bad = f.path.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part.eq_ignore_ascii_case(".git")
        });
        if bad {
            return Err(refuse(format!("the tree names {:?}", f.path)));
        }
    }
    if let Some((a, b)) = colliding_paths(files) {
        return Err(refuse(format!(
            "the tree names {a:?} and {b:?}, one file where case or Unicode normalization is ignored"
        )));
    }
    let base = into.join(".mdkg").join("skills");
    fs::create_dir_all(&base)?;
    for f in files {
        let parts: Vec<&str> = f.path.split('/').collect();
        let (name, folders) = parts.split_last().expect("split gives one part at least");
        let mut parent = base.clone();
        for part in folders {
            parent.push(part);
            match fs::symlink_metadata(&parent) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    return Err(refuse(format!(
                        "{} is in the copy already and isn't a folder",
                        parent.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&parent)?,
                Err(e) => return Err(e),
            }
        }
        let dest = parent.join(name);
        match f.kind {
            mdkg_git::FileKind::Link => {
                // symlink(2) never follows, and fails where anything is.
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt as _;
                    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&f.data), &dest)?;
                }
            }
            mdkg_git::FileKind::File | mdkg_git::FileKind::Executable => {
                use std::io::Write as _;
                // O_CREAT | O_EXCL: fails on anything there, a link included.
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dest)?;
                file.write_all(&f.data)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let executable = f.kind == mdkg_git::FileKind::Executable;
                    let mode = if executable { 0o755 } else { 0o644 };
                    file.set_permissions(fs::Permissions::from_mode(mode))?;
                }
            }
        }
    }
    Ok(())
}

/// Two of `files`' paths, or a path and a folder above another, that name
/// one entry once case and Unicode normalization are ignored: `X` and
/// `x/a`, or a composed and a decomposed `é`.
pub(crate) fn colliding_paths(files: &[mdkg_git::TreeFile]) -> Option<(String, String)> {
    use unicode_normalization::UnicodeNormalization as _;
    let fold = |s: &str| -> String {
        let lower = s.nfd().collect::<String>().to_lowercase();
        lower.nfc().collect()
    };
    // Each folded name, with the name as written and whether it's a folder.
    let mut seen: std::collections::HashMap<String, (String, bool)> =
        std::collections::HashMap::new();
    for f in files {
        let parts: Vec<&str> = f.path.split('/').collect();
        for end in 1..=parts.len() {
            let name = parts[..end].join("/");
            let folder = end < parts.len();
            match seen.get(&fold(&name)) {
                Some((other, was_folder)) if *other == name && *was_folder && folder => {}
                Some((other, _)) => return Some((other.clone(), name)),
                None => {
                    seen.insert(fold(&name), (name, folder));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::test_points::root;

    fn tree_file(path: &str, kind: mdkg_git::FileKind, data: &[u8]) -> mdkg_git::TreeFile {
        mdkg_git::TreeFile {
            path: path.to_owned(),
            kind,
            data: data.to_vec(),
        }
    }

    /// Paths that name one file where case or Unicode normalization is
    /// ignored collide, a name and a folder above another included; one
    /// folder named twice doesn't.
    #[test]
    fn colliding_skill_paths_are_found() {
        use mdkg_git::FileKind::{File, Link};
        let pair = |a: &str, b: &str| {
            colliding_paths(&[tree_file(a, Link, b"t"), tree_file(b, File, b"")])
        };
        assert!(pair("X", "x/post-checkout").is_some());
        assert!(pair("a/B.md", "a/b.md").is_some());
        assert!(pair("caf\u{e9}/SKILL.md", "cafe\u{301}/SKILL.md").is_some());
        assert!(pair("a", "a/b").is_some());
        assert!(pair("a/one.md", "a/two.md").is_none());
        assert!(pair("x/a", "y/a").is_none());
    }

    /// A link beside a folder whose name differs only in case is refused
    /// before anything is written, and a link where a folder should be is
    /// never written through: nothing lands outside the copy (review 2 of
    /// SKILLSFROMGRAPH, F1; the paths and symlinks boundary rule).
    #[cfg(unix)]
    #[test]
    fn the_skills_copy_never_writes_through_a_link() {
        use mdkg_git::FileKind::{Executable, Link};
        let r = root("copy-links");
        let outside = r.join("hooks");
        fs::create_dir_all(&outside).expect("mkdir");
        let into = r.join("copy");
        let files = [
            tree_file("X", Link, outside.to_str().expect("utf-8").as_bytes()),
            tree_file("x/post-checkout", Executable, b"#!/bin/sh\n"),
        ];
        let e = write_skills_copy(&into, &files).expect_err("case collision");
        assert!(e.to_string().contains("one file"), "{e}");
        assert!(!into.exists(), "refused before writing");
        // The same names exactly, which no git tree holds: the link is
        // written, and the folder through it is refused.
        let files = [
            tree_file("x", Link, outside.to_str().expect("utf-8").as_bytes()),
            tree_file("x/post-checkout", Executable, b"#!/bin/sh\n"),
        ];
        assert!(colliding_paths(&files).is_some());
        let base = into.join(".mdkg/skills");
        fs::create_dir_all(&base).expect("mkdir");
        std::os::unix::fs::symlink(&outside, base.join("y")).expect("link");
        let through = [tree_file("y/post-checkout", Executable, b"#!/bin/sh\n")];
        let e = write_skills_copy(&into, &through).expect_err("through a link");
        assert!(e.to_string().contains("isn't a folder"), "{e}");
        // A file over an existing link is refused too.
        std::os::unix::fs::symlink(outside.join("post-checkout"), base.join("z")).expect("link");
        let over = [tree_file("z", Executable, b"#!/bin/sh\n")];
        assert!(write_skills_copy(&into, &over).is_err());
        assert_eq!(fs::read_dir(&outside).expect("hooks").count(), 0);
        let _ = fs::remove_dir_all(r);
    }
}
