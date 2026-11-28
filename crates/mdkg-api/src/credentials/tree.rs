//! Scan files under a root for credentials. The repository checker and
//! other callers use the same detector ([`super::find`]) and exception
//! list ([`super::exceptions`]).
//! The answer is all or nothing: any refusal voids every problem found.
//! Designed against mistakes, not a hostile writer racing the scan
//! (dec-01a2118b-1d00).
//!
//! **One trust point.** The caller names the root and its (device,
//! inode). The root is opened once, by mdkg-git's rule for a whole-tree
//! top ([`walk::open_tree`]), and must be that folder, else `the root
//! moved` before anything is read. After that every folder and file is
//! opened with `openat` from a descriptor the read holds, never through a
//! link, so a later swap of the root or an ancestor isn't seen.
//!
//! **Leaves.** A regular file is read as its bytes and a link as its own
//! text, never followed. A folder on a path that is a link or no folder,
//! a FIFO, device or socket, and a file that isn't, once opened, the one
//! its no-follow stat saw ([`walk::open_file`]) are refused. The
//! exception list is read the same way, as a regular file only.
//!
//! **Budgets** ([`Limits`]). A regular file's first [`BINARY_PROBE`]
//! bytes are read first; a NUL there makes it binary and nothing more is
//! read. A text file over the per-file cap refuses, naming it, and every
//! byte read (probes, text, link text, the list) is charged to the total,
//! charged first, so the total wins whenever it runs out. Each read asks
//! for at most the remaining total plus one witness byte. At most depth +
//! 2 descriptors are open: the root, the current path's folders and one
//! leaf.
//!
//! **Inputs** ([`Input`]): the paths a caller lists (the gate's
//! `mdkg_git::working::files`), or the whole tree with no index and no
//! ignore rules ([`walk::walk_tree_from`], handed the root once the list
//! is read). The read runs under `mdkg_git::children::without_spawn` and
//! starts no process. The recorded corpus
//! (tests/fixtures/credentials/gate-corpus.json) holds the cases.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Read as _;
use std::ops::ControlFlow;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use mdkg_git::walk::{self, Class, Excludes, Kind, Walk};
use mdkg_git::{Budget, Limit, Refusal};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;

use super::exceptions::{self, Exceptions};

/// A file whose first this-many bytes hold a NUL is binary and isn't read
/// further, as git's own binary test reads.
pub const BINARY_PROBE: usize = 8 * 1024;

/// The machine profile's keys for [`Limits::file_bytes`] and
/// [`Limits::total_bytes`] (`mdkg_api::host::credential_limits`).
pub const FILE_BYTES_KEY: &str = "credential_max_file_bytes";
pub const TOTAL_BYTES_KEY: &str = "credential_max_bytes";

/// The most a read is asked for at once.
const CHUNK: u64 = 64 * 1024;

/// The text of a refusal for a file swapped since its stat (mdkg-git's).
const REPLACED: &str = "it was replaced while it was read";

/// How every folder is opened: for reading, never through a link.
const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Scan limits supplied by the caller. The repository checker reads its
/// per-file and total byte limits from the machine profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most bytes of one text file (or the exception list, or a
    /// link's text).
    pub file_bytes: u64,
    /// The most bytes read in all.
    pub total_bytes: u64,
    /// The most folders on a path below the root.
    pub depth: usize,
    /// A whole-tree walk's directory entries.
    pub entries: u64,
    /// A whole-tree walk's files and links.
    pub files: u64,
    /// A whole-tree walk's bytes of path names.
    pub name_bytes: u64,
}

impl Limits {
    /// The defaults (xcheck.md §4.1): 16 MiB a file, as the commit scan's
    /// [`super::scan::BLOB_MAX`]; 1 GiB in all; and the walker's depth and
    /// entries, with room for an export's names.
    pub const DEFAULT: Limits = Limits {
        file_bytes: super::scan::BLOB_MAX,
        total_bytes: 1 << 30,
        depth: Budget::DEFAULT.depth,
        entries: Budget::DEFAULT.entries,
        files: 100_000,
        name_bytes: 16 << 20,
    };

    /// The defaults with the two byte limits a machine profile sets, each
    /// read by `number`: absent keeps the default, and anything but a
    /// whole number above 0 is refused, naming its key.
    pub(crate) fn from_profile_values<T>(
        [file, total]: [Option<T>; 2],
        number: impl Fn(T) -> Option<u64>,
    ) -> Result<Limits, String> {
        let read = |key: &str, default: u64, value: Option<T>| match value {
            None => Ok(default),
            Some(value) => number(value)
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("profile {key}: must be a whole number above 0")),
        };
        Ok(Limits {
            file_bytes: read(FILE_BYTES_KEY, Limits::DEFAULT.file_bytes, file)?,
            total_bytes: read(TOTAL_BYTES_KEY, Limits::DEFAULT.total_bytes, total)?,
            ..Limits::DEFAULT
        })
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits::DEFAULT
    }
}

/// The folder a read starts at, and the (device, inode) it must be.
#[derive(Debug, Clone, Copy)]
pub struct Root<'a> {
    pub folder: &'a Path,
    pub id: (u64, u64),
}

/// What a read reads under its root.
#[derive(Debug, Clone, Copy)]
pub enum Input<'a> {
    /// These paths, `/`-separated from the root. One that's gone (an
    /// unstaged deletion) is skipped.
    Listed(&'a [String]),
    /// Every regular file and link under the root, with no index and no
    /// ignore rules: a `.gitignore` is a file like any other, and `.git/`
    /// a folder like any other.
    Tree,
}

/// A read's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scanned {
    /// Every problem, each a line: `path:line: shape` for a finding, and
    /// `<list>: a stale exception, which excuses nothing: exception N` for
    /// an entry that excused nothing in a file that was read.
    pub problems: Vec<String>,
    /// The files and links the input named.
    pub files: usize,
    /// Every byte read, the list's included.
    pub bytes: u64,
}

/// Why a read gave no answer: a path it won't read or read through, a
/// budget it ran out of, or an exception list it won't use. The text
/// names a path, never what a file holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Reads `input` under `root` within `limits`, with the exception list
/// read first, and gives every problem or the one refusal. No process
/// starts.
pub fn scan(root: Root<'_>, input: Input<'_>, limits: &Limits) -> Result<Scanned, Refused> {
    let mut reader = Reader {
        limits,
        charged: 0,
        read: HashSet::new(),
        problems: Vec::new(),
    };
    mdkg_git::children::without_spawn(|| reader.run(root, input))
        .map_err(|e| Refused(e.to_string()))?
}

fn refuse(at: &str, why: impl std::fmt::Display) -> Refused {
    Refused(format!("{at}: {why}"))
}

/// mdkg-git's refusal as this read words it (xcheck.md §4.1's table).
fn refused(r: Refusal, root: &Path) -> Refused {
    let shown = |p: &Path| {
        if p.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            p.display().to_string()
        }
    };
    match r {
        Refusal::Unreadable { at, why, .. } if why == REPLACED => refuse(&shown(&at), why),
        Refusal::Special { at } => refuse(&shown(&at), "not a regular file or link"),
        Refusal::Moved { .. } => refuse(&root.display().to_string(), "the root moved"),
        Refusal::Descriptors => Refused("out of file descriptors".into()),
        other => Refused(other.to_string()),
    }
}

fn depth_refusal(at: &str) -> Refused {
    Refused(
        Refusal::Incomplete {
            limit: Limit::Depth,
            at: PathBuf::from(at),
        }
        .to_string(),
    )
}

#[allow(
    clippy::unnecessary_cast,
    reason = "the stat fields' types differ by platform"
)]
fn id_of(stat: &rustix::fs::Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

/// The folders of the current listed path, held open so the next sorted
/// path reuses the prefix it shares.
#[derive(Default)]
struct Chain(Vec<(String, OwnedFd)>);

impl Chain {
    /// The folder `folders` names under `top`, each opened from the one
    /// above it: `None` when one is gone.
    fn descend<'s>(
        &'s mut self,
        top: BorrowedFd<'s>,
        folders: &[&str],
        rel: &str,
    ) -> Result<Option<BorrowedFd<'s>>, Refused> {
        let keep = self
            .0
            .iter()
            .zip(folders)
            .take_while(|((held, _), part)| held == *part)
            .count();
        self.0.truncate(keep);
        for part in &folders[keep..] {
            let parent = self.0.last().map_or(top, |(_, fd)| fd.as_fd());
            match rustix::fs::openat(parent, *part, FOLDER, Mode::empty()) {
                Ok(fd) => self.0.push(((*part).to_owned(), fd)),
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    return Err(refuse(
                        rel,
                        "a folder on its path is a link or not a folder",
                    ));
                }
                Err(e) => return Err(refuse(rel, format_args!("can't be read: {e}"))),
            }
        }
        Ok(Some(self.0.last().map_or(top, |(_, fd)| fd.as_fd())))
    }
}

/// A path's folders and its leaf, each a plain part.
fn split(rel: &str) -> Result<(Vec<&str>, &str), Refused> {
    if rel.is_empty() {
        return Err(refuse(rel, "an empty path"));
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err(refuse(rel, "a path that leaves the checkout"));
    }
    let (leaf, folders) = parts.split_last().expect("one part at least");
    Ok((folders.to_vec(), leaf))
}

struct Reader<'l> {
    limits: &'l Limits,
    charged: u64,
    /// The files whose text was read, for the stale check.
    read: HashSet<String>,
    problems: Vec<String>,
}

impl Reader<'_> {
    fn run(&mut self, root: Root<'_>, input: Input<'_>) -> Result<Scanned, Refused> {
        let top =
            walk::open_tree(root.folder, Some(root.id)).map_err(|r| refused(r, root.folder))?;
        #[cfg(test)]
        seams::after_root_open();
        let mut excused = self.exceptions(top.as_fd())?;
        let files = match input {
            Input::Listed(paths) => {
                self.listed(top.as_fd(), paths, &mut excused)?;
                paths.len()
            }
            Input::Tree => self.tree(top, root.folder, &mut excused)?,
        };
        for stale in excused.stale(|path| self.read.contains(path)) {
            self.problems.push(format!(
                "{}: a stale exception, which excuses nothing: {stale}",
                exceptions::FILE
            ));
        }
        Ok(Scanned {
            problems: std::mem::take(&mut self.problems),
            files,
            bytes: self.charged,
        })
    }

    /// The exception list at the root's [`exceptions::FILE`], read as a
    /// regular file only, with the cap and the total but no probe, as
    /// strict UTF-8 and whole TOML. Only its absence is an empty list.
    fn exceptions(&mut self, top: BorrowedFd<'_>) -> Result<Exceptions, Refused> {
        let at = exceptions::FILE;
        let (folders, leaf) = split(at)?;
        if folders.len() > self.limits.depth {
            return Err(depth_refusal(at));
        }
        let mut chain = Chain::default();
        let Some(dir) = chain.descend(top, &folders, at)? else {
            return Ok(Exceptions::default());
        };
        let stat = match rustix::fs::statat(dir, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(Exceptions::default()),
            Err(e) => return Err(refuse(at, format_args!("can't be read: {e}"))),
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(refuse(at, "not a regular file"));
        }
        let bytes = self.regular(dir, leaf, at, id_of(&stat), false)?;
        let text = String::from_utf8(bytes.unwrap_or_default())
            .map_err(|_| refuse(at, "not UTF-8 text"))?;
        Exceptions::parse(&text, &exceptions::today()).map_err(|e| Refused(format!("{at}:\n{e}")))
    }

    fn listed(
        &mut self,
        top: BorrowedFd<'_>,
        paths: &[String],
        excused: &mut Exceptions,
    ) -> Result<(), Refused> {
        let mut chain = Chain::default();
        for rel in paths {
            let (folders, leaf) = split(rel)?;
            if folders.len() > self.limits.depth {
                return Err(depth_refusal(rel));
            }
            let Some(dir) = chain.descend(top, &folders, rel)? else {
                continue;
            };
            let stat = match rustix::fs::statat(dir, leaf, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(e) => return Err(refuse(rel, format_args!("can't be read: {e}"))),
            };
            let bytes = match FileType::from_raw_mode(stat.st_mode) {
                FileType::Symlink => {
                    let left = self.left();
                    let text = walk::read_link_at(dir, OsStr::new(leaf), Path::new(rel), left)
                        .map_err(|r| refused(r, Path::new("")))?;
                    Some(self.link_text(text, rel)?)
                }
                FileType::RegularFile => self.regular(dir, leaf, rel, id_of(&stat), true)?,
                _ => return Err(refuse(rel, "not a regular file or link")),
            };
            if let Some(bytes) = bytes {
                self.judge(rel, &bytes, excused);
            }
        }
        Ok(())
    }

    /// The whole tree from `top`, handed to the walk; the files it lists.
    fn tree(
        &mut self,
        top: OwnedFd,
        folder: &Path,
        excused: &mut Exceptions,
    ) -> Result<usize, Refused> {
        let budget = Budget {
            entries: self.limits.entries,
            depth: self.limits.depth,
            names: self.limits.files,
            bytes: self.limits.name_bytes,
            ..Budget::DEFAULT
        };
        let how = Walk {
            scope: &walk::everywhere,
            want: &[Class::File],
            excludes: Excludes::Refuse,
        };
        let mut files = 0;
        let mut failed = None;
        let walked = walk::walk_tree_from(top, folder, &how, &budget, &mut |entry| {
            files += 1;
            match self.tree_leaf(entry, excused) {
                Ok(()) => ControlFlow::Continue(()),
                Err(why) => {
                    failed = Some(why);
                    ControlFlow::Break(())
                }
            }
        });
        if let Some(why) = failed {
            return Err(why);
        }
        walked.map_err(|r| refused(r, folder))?;
        Ok(files)
    }

    fn tree_leaf(
        &mut self,
        entry: &walk::Entry<'_>,
        excused: &mut Exceptions,
    ) -> Result<(), Refused> {
        let Some(rel) = entry.path.to_str() else {
            return Err(refuse(
                &entry.path.to_string_lossy(),
                "a path that isn't UTF-8",
            ));
        };
        let bytes = match entry.kind {
            Kind::File => {
                #[cfg(test)]
                seams::before_leaf_open(rel);
                let fd = entry.open_leaf().map_err(|r| refused(r, Path::new("")))?;
                #[cfg(test)]
                seams::leaf_opened(rel);
                self.read_file(fd, rel, true)?
            }
            Kind::Link => {
                let text = entry
                    .read_link(self.left())
                    .map_err(|r| refused(r, Path::new("")))?;
                Some(self.link_text(text, rel)?)
            }
            Kind::Folder => None,
        };
        if let Some(bytes) = bytes {
            self.judge(rel, &bytes, excused);
        }
        Ok(())
    }

    /// The regular file `leaf` in `dir`, as its stat `seen` saw it: its
    /// bytes, or `None` for a binary one (with `probe`).
    fn regular(
        &mut self,
        dir: BorrowedFd<'_>,
        leaf: &str,
        rel: &str,
        seen: (u64, u64),
        probe: bool,
    ) -> Result<Option<Vec<u8>>, Refused> {
        #[cfg(test)]
        seams::before_leaf_open(rel);
        let fd = walk::open_file(dir, OsStr::new(leaf), Path::new(rel), seen)
            .map_err(|r| refused(r, Path::new("")))?;
        #[cfg(test)]
        seams::leaf_opened(rel);
        self.read_file(fd, rel, probe)
    }

    /// The bytes the total has left.
    fn left(&self) -> u64 {
        self.limits.total_bytes.saturating_sub(self.charged)
    }

    /// Charges `n` bytes read: past the total, or past what the counter
    /// can hold (a total of `u64::MAX` and one byte more), refuses.
    fn charge(&mut self, n: usize, at: &str) -> Result<(), Refused> {
        match self.charged.checked_add(n as u64) {
            Some(charged) if charged <= self.limits.total_bytes => {
                self.charged = charged;
                Ok(())
            }
            _ => Err(self.total_out(at)),
        }
    }

    fn total_out(&self, at: &str) -> Refused {
        refuse(
            at,
            format_args!(
                "the total budget of {} bytes ran out",
                self.limits.total_bytes
            ),
        )
    }

    fn over_cap(&self, at: &str) -> Refused {
        refuse(
            at,
            format_args!(
                "larger than the per-file cap of {} bytes",
                self.limits.file_bytes
            ),
        )
    }

    /// A link's text, read bounded by what the total has left: `None`
    /// (longer than that) runs the total out, and is charged first; the
    /// cap applies after.
    fn link_text(&mut self, text: Option<Vec<u8>>, at: &str) -> Result<Vec<u8>, Refused> {
        let Some(text) = text else {
            return Err(self.total_out(at));
        };
        self.charge(text.len(), at)?;
        if text.len() as u64 > self.limits.file_bytes {
            return Err(self.over_cap(at));
        }
        Ok(text)
    }

    /// The bytes of the opened regular file `fd`, read in bounded steps:
    /// with `probe`, its first [`BINARY_PROBE`] bytes first (looping on
    /// short reads), and `None` for a NUL there; then the rest, refusing
    /// past the cap.
    fn read_file(
        &mut self,
        fd: OwnedFd,
        at: &str,
        probe: bool,
    ) -> Result<Option<Vec<u8>>, Refused> {
        let mut file = std::fs::File::from(fd);
        let mut bytes = Vec::new();
        let mut eof = false;
        if probe {
            while bytes.len() < BINARY_PROBE {
                let want = (BINARY_PROBE - bytes.len()) as u64;
                if self.read_some(&mut file, &mut bytes, want, at)? == 0 {
                    eof = true;
                    break;
                }
            }
            if bytes.contains(&0) {
                return Ok(None);
            }
        }
        let cap = self.limits.file_bytes;
        if bytes.len() as u64 > cap {
            return Err(self.over_cap(at));
        }
        while !eof {
            // `bytes` holds at most the cap here, so this asks for one at least.
            let want = cap.saturating_add(1) - bytes.len() as u64;
            eof = self.read_some(&mut file, &mut bytes, want, at)? == 0;
            if bytes.len() as u64 > cap {
                return Err(self.over_cap(at));
            }
        }
        Ok(Some(bytes))
    }

    /// One read of at most `want` bytes (and of the total's remainder plus
    /// one witness byte, and of [`CHUNK`]) onto `bytes`, charged: how many
    /// it gave, 0 at the end.
    fn read_some(
        &mut self,
        file: &mut std::fs::File,
        bytes: &mut Vec<u8>,
        want: u64,
        at: &str,
    ) -> Result<usize, Refused> {
        let want = want.min(self.left().saturating_add(1)).min(CHUNK);
        #[cfg(test)]
        let want = seams::short_reads().map_or(want, |most| want.min(most));
        let want = usize::try_from(want).expect("at most a chunk");
        let start = bytes.len();
        bytes.resize(start + want, 0);
        let n = loop {
            match file.read(&mut bytes[start..]) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(refuse(at, format_args!("can't be read: {e}"))),
            }
        };
        bytes.truncate(start + n);
        self.charge(n, at)?;
        Ok(n)
    }

    /// Runs the detector on one file's text (lossy UTF-8) through the list.
    fn judge(&mut self, rel: &str, bytes: &[u8], excused: &mut Exceptions) {
        self.read.insert(rel.to_owned());
        let text = String::from_utf8_lossy(bytes);
        for finding in excused.findings(rel, &text) {
            self.problems
                .push(format!("{rel}:{}: {}", finding.line, finding.shape));
        }
    }
}

/// Test-only seams: a swap after the root opens or before a leaf opens, a
/// count once a leaf is open, and short reads.
#[cfg(test)]
pub(crate) mod seams {
    use std::cell::{Cell, RefCell};

    type Hook = Option<Box<dyn FnMut(&str)>>;

    thread_local! {
        pub(crate) static AFTER_ROOT: RefCell<Hook> = const { RefCell::new(None) };
        pub(crate) static BEFORE_LEAF: RefCell<Hook> = const { RefCell::new(None) };
        pub(crate) static LEAF_OPENED: RefCell<Hook> = const { RefCell::new(None) };
        pub(crate) static SHORT_READS: Cell<Option<u64>> = const { Cell::new(None) };
    }

    pub(super) fn after_root_open() {
        AFTER_ROOT.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook("")));
    }

    pub(super) fn before_leaf_open(rel: &str) {
        BEFORE_LEAF.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook(rel)));
    }

    pub(super) fn leaf_opened(rel: &str) {
        LEAF_OPENED.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook(rel)));
    }

    pub(super) fn short_reads() -> Option<u64> {
        SHORT_READS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests;
