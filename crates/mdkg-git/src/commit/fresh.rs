//! A new repository written in process from a tree the caller has already
//! read: `git init`, `git add -A` and `git commit` with no git started
//! (xtask's `check --ci-env`, docs/design/xcheck.md §6.4 steps 4 and 8).
//!
//! [`init`] claims `<top>/.git` with one exclusive `mkdirat` through the
//! caller's held folder, so a `.git` already there (another run's, or a
//! link) is refused and left alone. It records the folder's identity and
//! writes `git init`'s layout through descriptors held from it: `HEAD`
//! (`ref: refs/heads/main`), `objects/{info,pack}`, `refs/{heads,tags}`
//! and a `config` holding the keys gix's `create::into` writes, its file
//! system answers probed by `gix::fs::Capabilities::probe`. No hooks, no
//! description and no `info/exclude` are written, and no person's config
//! is read: the repository is reopened through the isolated reader.
//!
//! [`Fresh::add`] writes the caller's bytes as a loose blob and keeps the
//! caller's `fstat` for the index. [`Fresh::commit`] writes the trees, a
//! version 2 index without extensions, one parentless commit and
//! `refs/heads/main`. The bytes committed are exactly the bytes handed in;
//! nothing is read from the worktree again.
//!
//! Designed against mistakes, not a hostile process (dec-01a2118b-1d00).

use std::fmt;
use std::io::{self, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use gix::bstr::BStr;
use gix::index::entry::{Flags, Mode as IndexMode};
use gix::objs::tree::EntryKind;
use rustix::fs::{AtFlags, Mode, OFlags, Stat};

use crate::plumbing::{self, Ident};
use crate::{failure, objects};

const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const NEW_FILE: OFlags = OFlags::WRONLY
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A repository [`init`] made: its `.git` claimed and laid out, its
/// staged files, and the identity that lets [`Fresh::remove`] take back
/// only what it made.
pub struct Fresh {
    top: PathBuf,
    git_dir: PathBuf,
    git_stat: Stat,
    repo: gix::Repository,
    ignore_case: bool,
    staged: Vec<Staged>,
}

impl fmt::Debug for Fresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fresh")
            .field("git_dir", &self.git_dir)
            .field("staged", &self.staged.len())
            .finish_non_exhaustive()
    }
}

struct Staged {
    path: Vec<u8>,
    executable: bool,
    id: gix::ObjectId,
    stat: gix::index::entry::Stat,
}

fn errno(what: &str, e: rustix::io::Errno) -> io::Error {
    io::Error::new(io::Error::from(e).kind(), format!("{what}: {e}"))
}

fn folder_at(parent: BorrowedFd<'_>, name: &str) -> io::Result<OwnedFd> {
    rustix::fs::mkdirat(parent, name, Mode::from_raw_mode(0o755))
        .map_err(|e| errno(&format!(".git/{name}"), e))?;
    rustix::fs::openat(parent, name, FOLDER, Mode::empty())
        .map_err(|e| errno(&format!(".git/{name}"), e))
}

fn file_at(parent: BorrowedFd<'_>, name: &str, bytes: &[u8]) -> io::Result<()> {
    let fd = rustix::fs::openat(parent, name, NEW_FILE, Mode::from_raw_mode(0o644))
        .map_err(|e| errno(&format!(".git/{name}"), e))?;
    let mut file = std::fs::File::from(fd);
    file.write_all(bytes)?;
    file.sync_all()
}

/// Claims `<top>/.git` through `top_fd` (the caller's held descriptor of
/// `top`) and writes `git init`'s layout in it. A `.git` already there is
/// an [`io::ErrorKind::AlreadyExists`] error, and nothing is touched.
pub fn init(top: &Path, top_fd: BorrowedFd<'_>) -> io::Result<Fresh> {
    rustix::fs::mkdirat(top_fd, ".git", Mode::from_raw_mode(0o755)).map_err(|e| match e {
        rustix::io::Errno::EXIST => io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{}/.git is already there; it is left alone", top.display()),
        ),
        e => errno(".git", e),
    })?;
    let opened = rustix::fs::openat(top_fd, ".git", FOLDER, Mode::empty())
        .and_then(|git| rustix::fs::fstat(&git).map(|stat| (git, stat)));
    let (git, git_stat) = match opened {
        Ok(found) => found,
        Err(e) => {
            // Removes the folder only while it is empty, as it was made.
            let _ = rustix::fs::unlinkat(top_fd, ".git", AtFlags::REMOVEDIR);
            return Err(errno(".git", e));
        }
    };
    let git_dir = top.join(".git");
    let repo = match layout(&git, &git_dir) {
        Ok(repo) => repo,
        Err(e) => {
            drop(git);
            let _ = remove_if_ours(&git_dir, &git_stat);
            return Err(e);
        }
    };
    let ignore_case = repo
        .config_snapshot()
        .boolean("core.ignoreCase")
        .unwrap_or(false);
    Ok(Fresh {
        top: top.to_owned(),
        git_dir,
        git_stat,
        repo,
        ignore_case,
        staged: Vec::new(),
    })
}

/// Writes the layout through `git` (the claimed `.git`) and opens it.
fn layout(git: &OwnedFd, git_dir: &Path) -> io::Result<gix::Repository> {
    let objects = folder_at(git.as_fd(), "objects")?;
    layout_fault()?;
    folder_at(objects.as_fd(), "info")?;
    folder_at(objects.as_fd(), "pack")?;
    let refs = folder_at(git.as_fd(), "refs")?;
    folder_at(refs.as_fd(), "heads")?;
    folder_at(refs.as_fd(), "tags")?;
    file_at(git.as_fd(), "HEAD", b"ref: refs/heads/main\n")?;
    // The probe looks for HEAD in another case, so HEAD goes first.
    let caps = gix::fs::Capabilities::probe(git_dir);
    let yes = |b: bool| if b { "true" } else { "false" };
    let mut config = String::from("[core]\n\trepositoryformatversion = 0\n");
    config.push_str(&format!("\tfilemode = {}\n", yes(caps.executable_bit)));
    config.push_str("\tbare = false\n\tlogallrefupdates = true\n");
    if !caps.symlink {
        config.push_str("\tsymlinks = false\n");
    }
    config.push_str(&format!("\tignorecase = {}\n", yes(caps.ignore_case)));
    config.push_str(&format!(
        "\tprecomposeunicode = {}\n",
        yes(caps.precompose_unicode)
    ));
    file_at(git.as_fd(), "config", config.as_bytes())?;
    objects::open_repo(git_dir)
}

// The tests' seam: a layout write that fails part way.
#[cfg(test)]
thread_local! {
    static LAYOUT_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn layout_fault() -> io::Result<()> {
    if LAYOUT_FAILS.with(std::cell::Cell::get) {
        return Err(failure("a layout write failed (test)"));
    }
    Ok(())
}

#[cfg(not(test))]
fn layout_fault() -> io::Result<()> {
    Ok(())
}

/// Removes `git` while it is still the folder `made` describes.
fn remove_if_ours(git: &Path, made: &Stat) -> io::Result<bool> {
    match rustix::fs::statat(rustix::fs::CWD, git, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(now) if now.st_dev == made.st_dev && now.st_ino == made.st_ino => {
            std::fs::remove_dir_all(git)?;
            Ok(true)
        }
        Ok(_) | Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(e) => Err(errno(".git", e)),
    }
}

/// Whether a path component is one git refuses to hold in a tree, as its
/// fsck's `hasDotgit` and `verify_path` read names on every platform:
/// `.git` in any case; HFS+'s view of it, with the code points HFS+ ignores
/// (U+200C-U+200F, U+202A-U+202E, U+206A-U+206F, U+FEFF) anywhere in it;
/// and NTFS's, `.git` or its short name `git~1` followed only by spaces and
/// dots, or by a `:` stream, with `\` a separator. Also an empty name, `.`
/// and `..` (review 1 F3).
pub fn git_protected(component: &[u8]) -> bool {
    if component.is_empty() || component == b"." || component == b".." {
        return true;
    }
    hfs_dotgit(component) || component.split(|b| *b == b'\\').any(ntfs_dotgit)
}

fn hfs_dotgit(name: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(name) else {
        return false;
    };
    let ignorable = |c: &char| {
        matches!(
            c,
            '\u{200C}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{206A}'..='\u{206F}' | '\u{FEFF}'
        )
    };
    let mut kept = text.chars().filter(|c| !ignorable(c));
    ".git"
        .chars()
        .all(|want| kept.next().is_some_and(|c| c.eq_ignore_ascii_case(&want)))
        && kept.next().is_none()
}

fn ntfs_dotgit(name: &[u8]) -> bool {
    let rest = if name.len() >= 4 && name[0] == b'.' && name[1..4].eq_ignore_ascii_case(b"git") {
        &name[4..]
    } else if name.len() >= 5 && name[..3].eq_ignore_ascii_case(b"git") && &name[3..5] == b"~1" {
        &name[5..]
    } else {
        return false;
    };
    for &b in rest {
        match b {
            b':' => return true,
            b' ' | b'.' => {}
            _ => return false,
        }
    }
    true
}

/// The index's record of the file at `path`, from the caller's `fstat`.
/// The field types differ by platform (rustix's `Stat`: the `_nsec`
/// fields are `i64` on macOS and `u64` on 64-bit Linux, `st_dev` `i32`
/// and `u64`), so each converts by value. The times and the size must fit
/// the index's 32-bit fields, or the file is refused (`InvalidInput`),
/// never cut. `dev` and `ino` keep their low 32 bits, as git's own index
/// does: git compares only those, and a 64-bit inode number is ordinary.
fn index_stat(path: &[u8], stat: &Stat) -> io::Result<gix::index::entry::Stat> {
    let time = |name: &str, secs, nsecs| -> io::Result<gix::index::entry::stat::Time> {
        Ok(gix::index::entry::stat::Time {
            secs: fits(path, name, secs)?,
            nsecs: fits(path, name, nsecs)?,
        })
    };
    Ok(gix::index::entry::Stat {
        mtime: time("mtime", stat.st_mtime, stat.st_mtime_nsec)?,
        ctime: time("ctime", stat.st_ctime, stat.st_ctime_nsec)?,
        dev: low_32_bits(stat.st_dev),
        ino: low_32_bits(stat.st_ino),
        uid: stat.st_uid,
        gid: stat.st_gid,
        size: fits(path, "size", stat.st_size)?,
    })
}

/// `value` as one of the index's 32-bit fields, or a refusal naming the
/// file and the field.
fn fits<T>(path: &[u8], name: &str, value: T) -> io::Result<u32>
where
    u32: TryFrom<T>,
{
    u32::try_from(value).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{}: its {name} doesn't fit the index's 32-bit field",
                String::from_utf8_lossy(path)
            ),
        )
    })
}

/// The low 32 bits of a device or inode number, git's index value.
fn low_32_bits(value: impl Into<i128>) -> u32 {
    let low = value.into() & i128::from(u32::MAX);
    u32::try_from(low).unwrap_or(u32::MAX)
}

impl Fresh {
    /// The claimed `.git` folder's `fstat`, taken when it was made.
    pub fn git_stat(&self) -> &Stat {
        &self.git_stat
    }

    /// The first of `paths` (each `/`-joined, with whether it is a folder)
    /// that the `.gitignore` files `ignores` (each its path and bytes)
    /// ignore, matched against those bytes alone: no `info/exclude` and no
    /// global excludes. A deeper file's rules outrank a shallower one's,
    /// and case folds as the probed `core.ignoreCase` says, as git reads
    /// them. A path inside an ignored folder is found at its folder when
    /// `paths` lists folders before their contents.
    pub fn first_ignored<'p>(
        &self,
        ignores: &[(&[u8], &[u8])],
        paths: impl IntoIterator<Item = (&'p [u8], bool)>,
    ) -> io::Result<Option<&'p [u8]>> {
        if ignores.is_empty() {
            return Ok(None);
        }
        let mut ordered = ignores.to_vec();
        ordered.sort_by_key(|(path, _)| path.iter().filter(|b| **b == b'/').count());
        let base = Path::new("/");
        let mut search = gix::ignore::Search::default();
        for (path, bytes) in ordered {
            use std::os::unix::ffi::OsStrExt as _;
            let source = base.join(std::ffi::OsStr::from_bytes(path));
            search.add_patterns_buffer(bytes, source, Some(base), Default::default())?;
        }
        let case = if self.ignore_case {
            gix::glob::pattern::Case::Fold
        } else {
            gix::glob::pattern::Case::Sensitive
        };
        for (path, folder) in paths {
            let found = search.pattern_matching_relative_path(BStr::new(path), Some(folder), case);
            if found.is_some_and(|m| !m.pattern.is_negative()) {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    /// Writes `bytes` as a loose blob and stages it at `path` (`/`-joined,
    /// relative to the top) with `stat`, the caller's `fstat` of the file
    /// those bytes were read from. Paths must come in git's order (byte
    /// order of the full paths).
    pub fn add(
        &mut self,
        path: &[u8],
        executable: bool,
        bytes: &[u8],
        stat: &Stat,
    ) -> io::Result<()> {
        if path.split(|b| *b == b'/').any(git_protected) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} names a path git refuses to hold",
                    String::from_utf8_lossy(path)
                ),
            ));
        }
        if self
            .staged
            .last()
            .is_some_and(|last| last.path.as_slice() >= path)
        {
            return Err(failure(
                "files must be staged once each, in byte order of their paths",
            ));
        }
        let stat = index_stat(path, stat)?;
        let id = plumbing::write_object(&self.repo, &self.git_dir, gix::object::Kind::Blob, bytes)?;
        self.staged.push(Staged {
            path: path.to_vec(),
            executable,
            id,
            stat,
        });
        Ok(())
    }

    /// Writes the staged files' trees, the index, a parentless commit of
    /// them by `ident` at `seconds` with `message`, and `refs/heads/main`.
    /// Returns the commit's id.
    pub fn commit(&mut self, ident: &Ident, seconds: i64, message: &str) -> io::Result<String> {
        if !ident.stored_as_is() {
            return Err(failure("the commit identity isn't one git stores as given"));
        }
        if self.staged.is_empty() {
            return Err(failure("there is nothing to commit"));
        }
        let tree = self.tree(&self.staged, 0)?;
        let mut state = gix::index::State::new(self.repo.object_hash());
        for file in &self.staged {
            let mode = if file.executable {
                IndexMode::FILE_EXECUTABLE
            } else {
                IndexMode::FILE
            };
            state.dangerously_push_entry(
                file.stat,
                file.id,
                Flags::empty(),
                mode,
                BStr::new(&file.path),
            );
        }
        state.sort_entries();
        let options = gix::index::write::Options {
            extensions: gix::index::write::Extensions::Given {
                tree_cache: false,
                end_of_index_entry: false,
            },
            skip_hash: false,
        };
        let mut index = Vec::new();
        gix::index::File::from_state(state, self.git_dir.join("index"))
            .write_to(&mut index, options)
            .map_err(|e| failure(format!("the index can't be encoded: {e}")))?;
        new_file(&self.git_dir.join("index"), &index)?;
        let data = plumbing::encode_commit(tree, Vec::new(), message, ident, seconds)?;
        let id =
            plumbing::write_object(&self.repo, &self.git_dir, gix::object::Kind::Commit, &data)?;
        let hex = id.to_string();
        new_file(
            &self.git_dir.join("refs/heads/main"),
            format!("{hex}\n").as_bytes(),
        )?;
        Ok(hex)
    }

    /// The tree of `files` (sorted, sharing the `prefix` bytes before
    /// `at`), its subtrees written first.
    fn tree(&self, files: &[Staged], at: usize) -> io::Result<gix::ObjectId> {
        let mut entries = Vec::new();
        let mut i = 0;
        while i < files.len() {
            let rest = &files[i].path[at..];
            match rest.iter().position(|b| *b == b'/') {
                None => {
                    let kind = if files[i].executable {
                        EntryKind::BlobExecutable
                    } else {
                        EntryKind::Blob
                    };
                    entries.push(gix::objs::tree::Entry {
                        mode: kind.into(),
                        filename: rest.into(),
                        oid: files[i].id,
                    });
                    i += 1;
                }
                Some(slash) => {
                    let name = &rest[..=slash];
                    let end = i + files[i..]
                        .iter()
                        .take_while(|f| f.path[at..].starts_with(name))
                        .count();
                    let oid = self.tree(&files[i..end], at + name.len())?;
                    entries.push(gix::objs::tree::Entry {
                        mode: EntryKind::Tree.into(),
                        filename: rest[..slash].into(),
                        oid,
                    });
                    i = end;
                }
            }
        }
        let mut data = Vec::new();
        gix::objs::WriteTo::write_to(&gix::objs::Tree { entries }, &mut data)
            .map_err(|e| failure(format!("a tree can't be encoded: {e}")))?;
        plumbing::write_object(&self.repo, &self.git_dir, gix::object::Kind::Tree, &data)
    }

    /// Removes the `.git` [`init`] made, only while `<top>/.git` is still
    /// that folder. Returns whether it was removed.
    pub fn remove(self) -> io::Result<bool> {
        drop(self.repo);
        remove_if_ours(&self.top.join(".git"), &self.git_stat)
    }
}

fn new_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests;
