//! The one checkout walker (docs/design/checkout-changes.md §2-4, §6): what
//! `git status --untracked-files=all` lists beside the tracked changes,
//! read in process, anchored and under the call's one [`Budget`].
//!
//! **Anchored.** The top is opened once (a folder, never through a link)
//! and must still be the folder its caller checked. Every folder below is
//! opened from its parent's descriptor, never by a joined path, and read
//! through the descriptor it was opened with. A link is a leaf: it is
//! listed, never followed, and a folder swapped for a link fails its open.
//! The administrative files (the index, `info/exclude`, an excludes file
//! and a nested repository's markers) are opened by path, never through a
//! link on their last component and never waiting on a FIFO.
//!
//! **Classes** ([`Class`]), each entry judged in this order:
//! 1. a path the index lists is skipped (the tracked read judges it);
//! 2. a folder the index holds paths in is entered, even when it is ignored
//!    or holds `.git`; inside an ignored one everything untracked is
//!    [`Class::Ignored`];
//! 3. an ignored folder is one [`Class::IgnoredFolder`] entry and isn't
//!    read, unless it holds the caller's scope ([`Place::Above`]): then it is
//!    entered along the scope, everything in it is ignored, and an empty
//!    folder in it lists nothing;
//! 4. a nested repository (git's test: a `.git` folder whose `HEAD` names a
//!    ref or an object, beside `objects/` and `refs/`, or a `.git` file
//!    naming such a folder) is one [`Class::Nested`] entry, never entered.
//!    Anything else named `.git` leaves the folder an ordinary one. A
//!    marker git would follow a link to (a `.git` link, `objects/`,
//!    `refs/` or `commondir` as a link, or the folder a `.git` file names
//!    as one) is never followed: [`Layout::NestedLink`]. In an ignored
//!    folder entered along the scope, a nested repository under the scope
//!    is one [`Class::IgnoredFolder`] entry;
//! 5. any other folder is entered;
//! 6. a file or link is [`Class::Ignored`] or [`Class::Untracked`];
//! 7. anything else (a FIFO, socket or device) is skipped, as git lists
//!    none.
//!
//! An entry named `.git` is never listed. With `core.precomposeUnicode` on
//! (on macOS, the one platform git honours it on), every name is
//! precomposed before it is matched or listed (the disk's
//! spelling still opens it); with `core.ignoreCase` on, the index is looked
//! up and the rules matched folding ASCII case, as git's `fspathcmp` does.
//!
//! **Ignore rules** are read as git reads them, anchored: an excludes file
//! (only under [`Excludes::Read`]), then `info/exclude`, then each entered
//! folder's `.gitignore`, opened from the folder's descriptor (a link or a
//! folder there reads as absent, as git ≥ 2.32 reads it; a FIFO, socket or
//! device is [`Layout::IgnoreFile`]). A `.gitignore` missing from the disk
//! that the index marks skip-worktree is read from the index's blob. The
//! repository opens isolated, so no global excludes file is read, and
//! config includes aren't followed: under [`Excludes::Refuse`] a
//! repository config with an include refuses as [`Layout::ExcludesFile`]
//! (the included file could set one). Each list's patterns are counted
//! from its lines before it's parsed, so the pattern cap bounds what is
//! kept.
//!
//! **Whole-tree mode** ([`Anchor::Tree`]) is for a folder that isn't a
//! checkout (an export): no index and no rules, every folder entered and
//! every regular file and link listed as [`Class::File`]; a FIFO, socket or
//! device refuses ([`Refusal::Special`]). The folder's name is opened as
//! the export digest opens its root: trailing slashes dropped (one makes
//! `O_NOFOLLOW` follow a final link on Darwin), a final `.` or `..`
//! refused, and the descriptor must be the folder an `lstat` of the name
//! sees ([`open_tree`]). A caller that reads through the top first (the
//! credential gate's tree read, docs/design/xcheck.md §4.1) opens it so
//! and hands it to [`walk_tree_from`], so it is opened once.
//!
//! **Budget.** Each directory entry read, each folder's depth, each name a
//! caller keeps (its `want`) and each ignore list read is charged as it is
//! read; one past a limit is [`Refusal::Incomplete`]. A refusal voids what
//! was already streamed: a caller collects entries and drops them on one.
//! No process starts, and nothing here keeps state between calls.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _};
use std::ops::ControlFlow;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use gix::index::entry::Flags;
use rustix::fs::{AtFlags, CWD, Dir, FileType};
use rustix::io::Errno;

use super::{
    Budget, Conversion, Disk, FILE, FOLDER, Indexed, Layout, Place, Refusal, Spent, Tracked,
    admin_file,
};
use crate::Checkout;

/// Where a walk starts.
#[derive(Debug, Clone, Copy)]
pub enum Anchor<'a> {
    /// The checked worktree: its top, its index and its ignore rules.
    Checkout(&'a Checkout),
    /// A folder that needn't be a checkout, walked whole with no index and
    /// no rules. With `id`, its (device, inode) must be that one, else
    /// [`Refusal::Moved`].
    Tree {
        folder: &'a Path,
        id: Option<(u64, u64)>,
    },
}

/// What a checkout walk does with `core.excludesFile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Excludes<'a> {
    /// One set in the repository's config refuses ([`Layout::ExcludesFile`]):
    /// its rules could hide a file from the caller.
    Refuse,
    /// The caller resolved it: read the file at this path (none when
    /// `None`), opened as an administrative file.
    Read(Option<&'a Path>),
}

/// What a walk found at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    /// A file or link the index doesn't list and no rule ignores.
    Untracked,
    /// A file or link the index doesn't list that a rule ignores, or that is
    /// in an ignored folder.
    Ignored,
    /// An ignored folder, one entry, never read.
    IgnoredFolder,
    /// A nested repository, one entry, never entered.
    Nested,
    /// A regular file or link in a whole-tree walk.
    File,
}

/// Every class a checkout walk gives.
pub const CHECKOUT_CLASSES: &[Class] = &[
    Class::Untracked,
    Class::Ignored,
    Class::IgnoredFolder,
    Class::Nested,
];

/// What an entry is on the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Link,
    Folder,
}

/// What to walk and what to keep.
pub struct Walk<'a> {
    /// Where each path sits against what the caller asks about: an
    /// [`Place::Outside`] path is never read, an [`Place::Above`] folder is
    /// read only along the paths asked about, and everything at or under a
    /// [`Place::Under`] path counts.
    pub scope: &'a dyn Fn(&Path) -> Place,
    /// The classes the caller keeps: only these reach the sink, and only
    /// these are charged as names.
    pub want: &'a [Class],
    /// What a checkout walk does with `core.excludesFile`.
    pub excludes: Excludes<'a>,
}

impl std::fmt::Debug for Walk<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Walk")
            .field("want", &self.want)
            .field("excludes", &self.excludes)
            .finish_non_exhaustive()
    }
}

/// Everything under a checkout or a tree counts.
pub fn everywhere(_: &Path) -> Place {
    Place::Under
}

/// One path a walk found, handed to its sink while the folder it is in is
/// still held open.
#[derive(Debug)]
pub struct Entry<'a> {
    /// Relative to the top, precomposed when the checkout asks for it.
    pub path: &'a Path,
    pub class: Class,
    pub kind: Kind,
    /// [`Place::Under`], or [`Place::Above`] for a nested repository around
    /// a path asked about.
    pub place: Place,
    folder: BorrowedFd<'a>,
    raw: &'a OsStr,
    ino: u64,
    /// How many folders below the top this entry is, and the most the
    /// walk's budget opens.
    depth: usize,
    max_depth: usize,
}

impl Entry<'_> {
    /// The regular file this entry names, opened from its folder's
    /// descriptor for reading as [`open_file`] opens one. Its own (device,
    /// inode) is taken first with a no-follow stat, so the opened
    /// descriptor is compared with the leaf's own identity, never one
    /// guessed from its folder; that stat must be a regular file with the
    /// inode the listing named. Anything else in its place (another file, a
    /// link, a FIFO) refuses. A file mounted over the entry still fails that
    /// inode check, since the listing names the inode it covers.
    pub fn open_leaf(&self) -> Result<OwnedFd, Refusal> {
        let seen = match rustix::fs::statat(self.folder, self.raw, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Disk::of(&stat),
            Err(Errno::NOENT | Errno::NOTDIR) => return Err(replaced(self.path)),
            Err(e) => return Err(Refusal::errno(self.path, e)),
        };
        if seen.kind() != FileType::RegularFile || seen.ino != self.ino {
            return Err(replaced(self.path));
        }
        open_file(self.folder, self.raw, self.path, seen.id())
    }

    /// The link this entry names: its own text, read from its folder's
    /// descriptor as [`read_link_at`] reads one, or `None` when the text
    /// is longer than `max` bytes.
    pub fn read_link(&self, max: u64) -> Result<Option<Vec<u8>>, Refusal> {
        read_link_at(self.folder, self.raw, self.path, max)
    }

    /// Whether `below`, a path of plain parts relative to this folder entry,
    /// is there: each folder on the way opened from the one above it, never
    /// through a link, and the last part looked at without following it.
    /// The folders opened are charged against the walk's depth budget: one
    /// past it is [`Limit::Depth`](super::Limit::Depth), before any is
    /// opened.
    pub fn holds(&self, below: &Path) -> Result<bool, Refusal> {
        let parts: Vec<&OsStr> = match below
            .components()
            .map(|c| match c {
                Component::Normal(part) => Some(part),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
        {
            Some(parts) if !parts.is_empty() => parts,
            _ => return Ok(true),
        };
        if self.depth.saturating_add(parts.len() - 1) > self.max_depth {
            return Err(Refusal::Incomplete {
                limit: super::Limit::Depth,
                at: self.path.join(below),
            });
        }
        let mut folder = match open_folder(self.folder, self.raw, self.path, Some(self.ino))? {
            Some(fd) => fd,
            None => return Ok(false),
        };
        let (last, above) = parts.split_last().expect("not empty");
        for part in above {
            folder = match open_folder(folder.as_fd(), part, self.path, None)? {
                Some(fd) => fd,
                None => return Ok(false),
            };
        }
        match rustix::fs::statat(&folder, *last, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT | Errno::NOTDIR) => Ok(false),
            Err(e) => Err(Refusal::errno(self.path, e)),
        }
    }
}

/// How a walk ended without a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Walked {
    /// Every path asked about was read.
    Done,
    /// The sink stopped it.
    Stopped,
}

/// What a sink is handed each entry by.
pub type Sink<'s> = dyn FnMut(&Entry<'_>) -> ControlFlow<()> + 's;

/// Walks `anchor` as `how` asks, under `budget`, handing `sink` each entry
/// it keeps, with no process started. A checkout whose top is no longer the
/// folder that was checked is checked once more and walked again, as
/// [`super::tracked`] does; nothing has been streamed by then.
pub fn walk(
    anchor: Anchor<'_>,
    how: &Walk<'_>,
    budget: &Budget,
    sink: &mut Sink<'_>,
) -> Result<Walked, Refusal> {
    match anchor {
        Anchor::Checkout(checkout) => {
            let once = |checkout: &Checkout, sink: &mut Sink<'_>| {
                let mut spent = Spent::new(*budget);
                spawnless(|| {
                    let top = super::open_top(checkout)?;
                    let ix = super::indexed(checkout, &mut spent)?;
                    walk_checkout_at(checkout, &ix, top, how, &mut spent, sink)
                })
            };
            match once(checkout, sink) {
                Err(Refusal::Moved { top }) => {
                    super::forget_checkout(checkout);
                    let fresh = super::recheck(checkout).ok_or(Refusal::Moved { top })?;
                    once(&fresh, sink)
                }
                answer => answer,
            }
        }
        Anchor::Tree { folder, id } => spawnless(|| {
            let top = open_tree(folder, id)?;
            walk_tree(top, folder, how, &mut Spent::new(*budget), sink)
        }),
    }
}

/// A whole-tree walk ([`Anchor::Tree`]) from `top`, a folder its caller
/// already opened with [`open_tree`] and has read through, handed over so
/// the walk holds it as its own top and nothing reopens the folder by
/// path. `folder` is its name, for refusals. No process starts.
pub fn walk_tree_from(
    top: OwnedFd,
    folder: &Path,
    how: &Walk<'_>,
    budget: &Budget,
    sink: &mut Sink<'_>,
) -> Result<Walked, Refusal> {
    spawnless(|| walk_tree(top, folder, how, &mut Spent::new(*budget), sink))
}

/// Step component-by-component from a held folder descriptor into a relative
/// subfolder (`rel`), never following a symlink or accepting `.`, `..`, or
/// root/prefix components.
pub fn open_dir_at(parent: BorrowedFd<'_>, rel: &Path) -> Result<OwnedFd, Refusal> {
    let mut current: Option<OwnedFd> = None;
    let mut so_far = PathBuf::new();
    for part in rel.components() {
        let Component::Normal(name) = part else {
            return Err(Refusal::Unreadable {
                at: rel.to_path_buf(),
                kind: io::ErrorKind::InvalidInput,
                why: "relative subfolder must have plain components".into(),
            });
        };
        so_far.push(name);
        one_name(name, &so_far)?;
        let dir = current.as_ref().map_or(parent, OwnedFd::as_fd);
        let fd = match rustix::fs::openat(dir, name, FOLDER, rustix::fs::Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOTDIR | Errno::LOOP) => {
                return Err(Refusal::Unreadable {
                    at: so_far,
                    kind: io::ErrorKind::NotADirectory,
                    why: "it isn't a folder (a link to one is never followed)".into(),
                });
            }
            Err(e) => return Err(Refusal::errno(&so_far, e)),
        };
        let named = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| Refusal::errno(&so_far, e))?;
        let held = Disk::of(&rustix::fs::fstat(&fd).map_err(|e| Refusal::errno(&so_far, e))?);
        let named = Disk::of(&named);
        if named.kind() != FileType::Directory || named.id() != held.id() {
            return Err(Refusal::Unreadable {
                at: so_far,
                kind: io::ErrorKind::NotADirectory,
                why: "it isn't a folder (a link to one is never followed)".into(),
            });
        }
        current = Some(fd);
    }
    current.ok_or_else(|| Refusal::Unreadable {
        at: PathBuf::new(),
        kind: io::ErrorKind::InvalidInput,
        why: "relative subfolder path is empty".into(),
    })
}

/// Visit the immediate names in an opened folder, without inspecting or entering its children.
pub fn visit_names(folder: OwnedFd, mut visit: impl FnMut(&OsStr)) -> Result<(), Refusal> {
    read_entries(folder, Path::new(""), |name, _| {
        visit(name);
        Ok(())
    })?;
    Ok(())
}

/// Return the open listing so the walker can resolve children from the same descriptor.
fn read_entries(
    fd: OwnedFd,
    rel: &Path,
    mut visit: impl FnMut(&OsStr, &rustix::fs::DirEntry) -> Result<(), Refusal>,
) -> Result<Dir, Refusal> {
    let mut dir = Dir::new(fd).map_err(|e| Refusal::errno(rel, e))?;
    for found in dir.by_ref() {
        let found = found.map_err(|e| Refusal::errno(rel, e))?;
        let raw = found.file_name().to_bytes();
        if raw != b"." && raw != b".." {
            visit(OsStr::from_bytes(raw), &found)?;
        }
    }
    Ok(dir)
}

/// The regular file `name` in `folder` (`at` names it in a refusal),
/// opened to be read, never through a link, never waiting on a FIFO and
/// never taking a terminal as this process's own. The opened descriptor
/// must be the regular file whose (device, inode) a no-follow stat of the
/// name saw, `seen`: anything else in its place (another file, a link, a
/// FIFO or a device swapped in since that stat) refuses as replaced
/// before a byte is read.
pub fn open_file(
    folder: BorrowedFd<'_>,
    name: &OsStr,
    at: &Path,
    seen: (u64, u64),
) -> Result<OwnedFd, Refusal> {
    one_name(name, at)?;
    let fd = match rustix::fs::openat(folder, name, FILE, rustix::fs::Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::LOOP | Errno::NOENT | Errno::NOTDIR) => return Err(replaced(at)),
        Err(e) => return Err(Refusal::errno(at, e)),
    };
    let held = Disk::of(&rustix::fs::fstat(&fd).map_err(|e| Refusal::errno(at, e))?);
    if held.kind() != FileType::RegularFile || held.id() != seen {
        return Err(replaced(at));
    }
    Ok(fd)
}

/// The own text of the link `name` in `folder` (`at` names it in a
/// refusal), never followed, or `None` when it is longer than `max`
/// bytes. Its length comes from a no-follow stat (a link's size is its
/// text's): one longer than `max` is `None` with nothing read, and
/// otherwise one read of a buffer one byte longer must give exactly that
/// many bytes. So the bytes read are the bytes returned, and the buffer is
/// the text's own size, whatever `max` is. Anything but a link in its
/// place, or a link whose text changed length since the stat, refuses as
/// replaced.
pub fn read_link_at(
    folder: BorrowedFd<'_>,
    name: &OsStr,
    at: &Path,
    max: u64,
) -> Result<Option<Vec<u8>>, Refusal> {
    one_name(name, at)?;
    let stat = match rustix::fs::statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Disk::of(&stat),
        Err(Errno::NOENT | Errno::NOTDIR) => return Err(replaced(at)),
        Err(e) => return Err(Refusal::errno(at, e)),
    };
    if stat.kind() != FileType::Symlink {
        return Err(replaced(at));
    }
    if stat.size > max {
        return Ok(None);
    }
    let size = usize::try_from(stat.size).map_err(|_| replaced(at))?;
    let mut text = vec![0; size.saturating_add(1)];
    let read = match rustix::fs::readlinkat_raw(folder, name, &mut text[..]) {
        Ok(read) => read,
        Err(Errno::INVAL | Errno::NOENT | Errno::NOTDIR) => return Err(replaced(at)),
        Err(e) => return Err(Refusal::errno(at, e)),
    };
    if read != size {
        return Err(replaced(at));
    }
    text.truncate(read);
    Ok(Some(text))
}

/// Refuses a `name` that isn't one plain entry of its folder: empty, `.`,
/// `..`, or holding a `/`, which `openat` would resolve through the
/// folders it names, links among them.
fn one_name(name: &OsStr, at: &Path) -> Result<(), Refusal> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(Refusal::Unreadable {
            at: at.to_path_buf(),
            kind: io::ErrorKind::InvalidInput,
            why: "not one name in its folder".into(),
        });
    }
    Ok(())
}

/// A checkout's changes, as `git status --porcelain=v1 --untracked-files=all
/// --ignored=matching` sorts them: the tracked read ([`super::tracked`])
/// and the walk, both under one `budget`, from one index read. Paths are
/// relative to the top, each once, sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// Staged, unstaged and flagged paths, and the index's and HEAD's
    /// lists, as [`super::tracked`] gives them.
    pub tracked: Tracked,
    /// Files and links no rule ignores.
    pub untracked: Vec<PathBuf>,
    /// Ignored files and links, and each ignored folder as one entry.
    pub ignored: Vec<PathBuf>,
    /// Nested repositories, one entry each.
    pub nested: Vec<PathBuf>,
}

/// The changes of the checked worktree `checkout` under `budget`: its
/// tracked changes read under `conversion`, and the walked classes `want`
/// names, over the whole checkout, refusing `core.excludesFile`. Read in
/// process with no process started; a moved checkout is checked once more
/// and read again, as [`super::tracked`] does.
pub fn changes(
    checkout: &Checkout,
    conversion: Conversion,
    want: &[Class],
    budget: &Budget,
) -> Result<Changes, Refusal> {
    changes_left(checkout, conversion, want, &everywhere, budget).map(|(changes, _)| changes)
}

/// [`changes`], its walk only where `scope` places a path, with what is
/// left of `budget` after the read that answered: each count less what it
/// charged, the depth unchanged. A caller with more reads to make under one
/// budget passes the rest on.
pub fn changes_left(
    checkout: &Checkout,
    conversion: Conversion,
    want: &[Class],
    scope: &dyn Fn(&Path) -> Place,
    budget: &Budget,
) -> Result<(Changes, Budget), Refusal> {
    let once = |checkout: &Checkout| {
        let mut spent = Spent::new(*budget);
        spawnless(|| changes_in(checkout, conversion, want, scope, &mut spent))
            .map(|changes| (changes, spent.left()))
    };
    match once(checkout) {
        Err(Refusal::Moved { top }) => {
            super::forget_checkout(checkout);
            let fresh = super::recheck(checkout).ok_or(Refusal::Moved { top })?;
            once(&fresh)
        }
        answer => answer,
    }
}

fn changes_in(
    checkout: &Checkout,
    conversion: Conversion,
    want: &[Class],
    scope: &dyn Fn(&Path) -> Place,
    spent: &mut Spent,
) -> Result<Changes, Refusal> {
    // One held top for both halves (R1), opened first: the walk reads a
    // duplicate of the same open folder.
    let top = super::open_top(checkout)?;
    let ix = super::indexed(checkout, spent)?;
    let walk_top = top
        .try_clone()
        .map_err(|e| Refusal::io(Path::new(""), &e))?;
    let tracked = super::tracked_of(checkout, &ix, top, conversion, spent)?;
    let mut out = Changes {
        tracked,
        ..Changes::default()
    };
    let how = Walk {
        scope,
        want,
        excludes: Excludes::Refuse,
    };
    walk_checkout_at(checkout, &ix, walk_top, &how, spent, &mut |entry| {
        let list = match entry.class {
            Class::Untracked => &mut out.untracked,
            Class::Ignored | Class::IgnoredFolder => &mut out.ignored,
            Class::Nested => &mut out.nested,
            Class::File => return ControlFlow::Continue(()),
        };
        list.push(entry.path.to_path_buf());
        ControlFlow::Continue(())
    })?;
    for list in [&mut out.untracked, &mut out.ignored, &mut out.nested] {
        list.sort();
    }
    Ok(out)
}

/// `read` under [`crate::children::without_spawn`].
fn spawnless<T>(read: impl FnOnce() -> Result<T, Refusal>) -> Result<T, Refusal> {
    crate::children::without_spawn(read).map_err(|e| Refusal::io(Path::new(""), &e))?
}

/// A walk of the checkout `checkout`, whose index `ix` has been read,
/// charging `spent`.
pub(crate) fn walk_checkout(
    checkout: &Checkout,
    ix: &Indexed,
    how: &Walk<'_>,
    spent: &mut Spent,
    sink: &mut Sink<'_>,
) -> Result<Walked, Refusal> {
    let top = super::open_top(checkout)?;
    walk_checkout_at(checkout, ix, top, how, spent, sink)
}

/// [`walk_checkout`] from `top`, the checkout's top already opened and
/// identity-checked.
fn walk_checkout_at(
    checkout: &Checkout,
    ix: &Indexed,
    top: OwnedFd,
    how: &Walk<'_>,
    spent: &mut Spent,
    sink: &mut Sink<'_>,
) -> Result<Walked, Refusal> {
    let config = ix.repo.config_snapshot();
    let fold = config.boolean("core.ignoreCase") == Some(true);
    // Git precomposes only where it's built to, on macOS (its
    // precompose_utf8 is compiled for Darwin alone): elsewhere the setting
    // is read and ignored, and a decomposed name stays as the disk has it.
    let precompose =
        cfg!(target_os = "macos") && config.boolean("core.precomposeUnicode") == Some(true);
    // The repository opens isolated, so an include isn't followed: what it
    // names could set an excludes file (review 1 F5).
    let includes = ["include", "includeIf"].iter().any(|name| {
        config
            .plumbing()
            .sections_by_name(name)
            .is_some_and(|mut found| found.next().is_some())
    });
    let excludes_set = config.string("core.excludesFile").is_some() || includes;
    let mut rules = Rules {
        search: gix::ignore::Search::default(),
        top: checkout.top.clone(),
        case: if fold {
            gix::glob::pattern::Case::Fold
        } else {
            gix::glob::pattern::Case::Sensitive
        },
    };
    match how.excludes {
        Excludes::Refuse if excludes_set => {
            return Err(Refusal::unanswered(Layout::ExcludesFile, Path::new("")));
        }
        Excludes::Refuse | Excludes::Read(None) => {}
        Excludes::Read(Some(file)) => rules.admin(file, spent)?,
    }
    rules.admin(&checkout.common.join("info").join("exclude"), spent)?;
    let walker = Walker {
        how,
        listing: Some(Listing::of(&ix.index, fold)),
        repo: Some(&ix.repo),
        rules,
        precompose,
        fold,
    };
    walker.run(top, spent, sink)
}

/// A whole-tree walk from `top`, the folder `folder` names.
fn walk_tree(
    top: OwnedFd,
    folder: &Path,
    how: &Walk<'_>,
    spent: &mut Spent,
    sink: &mut Sink<'_>,
) -> Result<Walked, Refusal> {
    let walker = Walker {
        how,
        listing: None,
        repo: None,
        rules: Rules {
            search: gix::ignore::Search::default(),
            top: folder.to_path_buf(),
            case: gix::glob::pattern::Case::Sensitive,
        },
        precompose: false,
        fold: false,
    };
    walker.run(top, spent, sink)
}

/// The folder `folder` names, as the export digest opens its root (review
/// 1 F1): trailing slashes dropped, since one makes `O_NOFOLLOW` follow a
/// final link on Darwin; a final `.` or `..` refused, since it names a
/// folder through its parent; and the descriptor must be the folder an
/// `lstat` of the same name sees. With `id`, anything else is
/// [`Refusal::Moved`]. The one rule for opening a whole-tree top: the
/// walk's own ([`Anchor::Tree`]), and a caller's that reads through the
/// folder before it hands it to [`walk_tree_from`].
pub fn open_tree(folder: &Path, id: Option<(u64, u64)>) -> Result<OwnedFd, Refusal> {
    let here = Path::new("");
    let refuse = |why: &str| {
        if id.is_some() {
            Refusal::Moved {
                top: folder.to_path_buf(),
            }
        } else {
            Refusal::Unreadable {
                at: PathBuf::new(),
                kind: io::ErrorKind::NotADirectory,
                why: why.into(),
            }
        }
    };
    let bytes = folder.as_os_str().as_bytes();
    let end = bytes.iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1);
    let name: &[u8] = if end == 0 && !bytes.is_empty() {
        b"/"
    } else {
        &bytes[..end]
    };
    let last = name.rsplit(|b| *b == b'/').next().unwrap_or_default();
    if name.is_empty() || last == b"." || last == b".." {
        return Err(Refusal::Unreadable {
            at: PathBuf::new(),
            kind: io::ErrorKind::InvalidInput,
            why: "the folder's name is empty or ends in `.` or `..`".into(),
        });
    }
    let name = OsStr::from_bytes(name);
    let not_folder = "it isn't a folder (a link to one is never followed)";
    let top = match rustix::fs::openat(CWD, name, FOLDER, rustix::fs::Mode::empty()) {
        Ok(top) => top,
        Err(Errno::NOENT) if id.is_some() => return Err(refuse(not_folder)),
        Err(Errno::NOTDIR | Errno::LOOP) => return Err(refuse(not_folder)),
        Err(e) => return Err(Refusal::errno(here, e)),
    };
    let named = rustix::fs::statat(CWD, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| Refusal::errno(here, e))?;
    let held = Disk::of(&rustix::fs::fstat(&top).map_err(|e| Refusal::errno(here, e))?);
    let named = Disk::of(&named);
    if named.kind() != FileType::Directory || named.id() != held.id() {
        return Err(refuse(not_folder));
    }
    if id.is_some_and(|id| held.id() != id) {
        return Err(refuse(not_folder));
    }
    Ok(top)
}

/// The index's paths, as the walk looks them up.
struct Listing {
    /// Every path the index lists.
    names: HashSet<Vec<u8>>,
    /// Every folder above one of them.
    folders: HashSet<Vec<u8>>,
    /// Folders whose `.gitignore` the index marks skip-worktree: its blob.
    skipped_rules: HashMap<Vec<u8>, gix::ObjectId>,
}

impl Listing {
    /// `index`'s paths, ASCII-folded when `fold`.
    fn of(index: &gix::index::File, fold: bool) -> Listing {
        let key = |name: &[u8]| {
            if fold {
                name.to_ascii_lowercase()
            } else {
                name.to_vec()
            }
        };
        let mut out = Listing {
            names: HashSet::new(),
            folders: HashSet::new(),
            skipped_rules: HashMap::new(),
        };
        for entry in index.entries() {
            let name: &[u8] = entry.path(index).as_ref();
            out.names.insert(key(name));
            if !fold {
                // Folded, the exact spelling is found by its folded key.
                out.names.insert(name.to_vec());
            }
            let mut end = name.len();
            while let Some(slash) = name[..end].iter().rposition(|b| *b == b'/') {
                if !out.folders.insert(key(&name[..slash])) {
                    break;
                }
                end = slash;
            }
            let folder = match name.strip_suffix(b".gitignore") {
                Some(b"") => Some(&b""[..]),
                Some(rest) => rest.strip_suffix(b"/"),
                None => None,
            };
            if let Some(folder) = folder
                && entry.flags.contains(Flags::SKIP_WORKTREE)
            {
                // Looked up as the index's other paths are (review 1 F14).
                out.skipped_rules.insert(key(folder), entry.id);
            }
        }
        out
    }
}

/// The ignore rules in force at the folder being read.
struct Rules {
    search: gix::ignore::Search,
    top: PathBuf,
    case: gix::glob::pattern::Case,
}

impl Rules {
    /// The administrative ignore file at `path` (an excludes file or
    /// `info/exclude`), when it's there: read whole within the rule budget
    /// and pushed below every list already read.
    fn admin(&mut self, path: &Path, spent: &mut Spent) -> Result<(), Refusal> {
        let Some(fd) = admin_file(path)? else {
            return Ok(());
        };
        let bytes = read_capped(fd, path, spent)?;
        self.push(bytes, path.to_path_buf(), None, path, spent)
    }

    /// `bytes`, the rules read from `source`, pushed as one list, relative
    /// to the folder `source` is in when `root` is the top.
    fn push(
        &mut self,
        bytes: Vec<u8>,
        source: PathBuf,
        root: Option<&Path>,
        at: &Path,
        spent: &mut Spent,
    ) -> Result<(), Refusal> {
        // Bounded before the parser keeps them (review 1 F9).
        spent.patterns_fit(pattern_lines(&bytes), at)?;
        self.search
            .add_patterns_buffer(&bytes, source, root, gix::ignore::search::Ignore::default())
            .map_err(|e| Refusal::io(at, &e))?;
        let patterns = self.search.patterns.last().map_or(0, |l| l.patterns.len());
        spent.rules(bytes.len() as u64, patterns as u64, at)
    }

    /// Whether a rule ignores `rel` (a folder when `folder`).
    fn ignores(&self, rel: &[u8], folder: bool) -> bool {
        self.search
            .pattern_matching_relative_path(rel.into(), Some(folder), self.case)
            .is_some_and(|found| !found.pattern.is_negative())
    }
}

/// The patterns the ignore list `bytes` holds, counted by gix's own parser
/// with the options [`Rules::push`] parses them with, one pattern at a time
/// and none kept, so the bound is checked before the list is built and is
/// exactly the patterns parsed: a byte-order mark, a comment, a blank line
/// of any whitespace and either line end are read as the parser reads them
/// (review V2 F20, V3 F24).
fn pattern_lines(bytes: &[u8]) -> u64 {
    let parse = gix::ignore::search::Ignore::default();
    gix::ignore::parse(bytes, parse.support_precious).count() as u64
}

/// The rest of `fd`'s bytes, within the rule budget (one byte more is read,
/// so a file that grew past it is caught).
fn read_capped(fd: OwnedFd, at: &Path, spent: &mut Spent) -> Result<Vec<u8>, Refusal> {
    let left = spent.rule_bytes_left();
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take(left.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| Refusal::io(at, &e))?;
    // Charged with its patterns once parsed ([`Rules::push`]).
    spent.rules_fit(bytes.len() as u64, at)?;
    Ok(bytes)
}

/// One folder being read: its listing, sorted, and how far through it the
/// walk is.
struct Frame {
    dir: Dir,
    rel: PathBuf,
    depth: usize,
    /// Everything in it counts.
    under: bool,
    /// Whether it is in an ignored folder (or is one).
    excluded: Excluded,
    /// How many ignore lists were in force before its own.
    mark: usize,
    items: Vec<Item>,
    next: usize,
}

/// One name a folder's listing gave.
struct Item {
    raw: OsString,
    /// Precomposed, when the checkout asks for that.
    name: OsString,
    kind: FileType,
    ino: u64,
}

/// Whether a folder is in an ignored folder. In one, everything untracked
/// is ignored and no rule is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Excluded {
    No,
    /// An ignored folder the index holds paths in, read whole as git reads
    /// it: an untracked folder in it is one ignored folder.
    Matching,
    /// An ignored folder read only along the caller's scope (it holds the
    /// scope): every file under the scope in it is listed, one by one, and
    /// an empty folder lists nothing.
    Region,
}

/// What to do after an entry.
enum Next {
    Go,
    Stop,
    Enter {
        fd: OwnedFd,
        rel: PathBuf,
        under: bool,
        excluded: Excluded,
    },
}

struct Walker<'a> {
    how: &'a Walk<'a>,
    /// The index's paths; `None` for a whole-tree walk.
    listing: Option<Listing>,
    repo: Option<&'a gix::Repository>,
    rules: Rules,
    precompose: bool,
    fold: bool,
}

impl Walker<'_> {
    fn tree(&self) -> bool {
        self.listing.is_none()
    }

    fn key<'k>(&self, rel: &'k [u8]) -> Cow<'k, [u8]> {
        if self.fold {
            Cow::Owned(rel.to_ascii_lowercase())
        } else {
            Cow::Borrowed(rel)
        }
    }

    fn listed(&self, rel: &[u8]) -> bool {
        self.listing
            .as_ref()
            .is_some_and(|l| l.names.contains(self.key(rel).as_ref()))
    }

    fn holds_index(&self, rel: &[u8]) -> bool {
        self.listing
            .as_ref()
            .is_some_and(|l| l.folders.contains(self.key(rel).as_ref()))
    }

    fn wants(&self, class: Class) -> bool {
        self.how.want.contains(&class)
    }

    fn run(
        mut self,
        top: OwnedFd,
        spent: &mut Spent,
        sink: &mut Sink<'_>,
    ) -> Result<Walked, Refusal> {
        let place = (self.how.scope)(Path::new(""));
        if place == Place::Outside {
            return Ok(Walked::Done);
        }
        let mut stack = vec![self.frame(
            top,
            PathBuf::new(),
            0,
            place == Place::Under,
            Excluded::No,
            spent,
        )?];
        loop {
            let Some(frame) = stack.last_mut() else {
                return Ok(Walked::Done);
            };
            if frame.next == frame.items.len() {
                let mark = frame.mark;
                stack.pop();
                self.rules.search.patterns.truncate(mark);
                continue;
            }
            let at = frame.next;
            frame.next += 1;
            match self.entry(frame, at, spent, sink)? {
                Next::Go => {}
                Next::Stop => return Ok(Walked::Stopped),
                Next::Enter {
                    fd,
                    rel,
                    under,
                    excluded,
                } => {
                    let depth = frame.depth + 1;
                    let child = self.frame(fd, rel, depth, under, excluded, spent)?;
                    stack.push(child);
                }
            }
        }
    }

    /// The folder `fd` at `rel` opened for reading: its rules pushed (a
    /// checkout's, outside an ignored folder) and its listing read whole,
    /// each entry charged as it's read, sorted by name.
    fn frame(
        &mut self,
        fd: OwnedFd,
        rel: PathBuf,
        depth: usize,
        under: bool,
        excluded: Excluded,
        spent: &mut Spent,
    ) -> Result<Frame, Refusal> {
        let mark = self.rules.search.patterns.len();
        if !self.tree() && excluded == Excluded::No {
            self.folder_rules(fd.as_fd(), &rel, spent)?;
        }
        #[cfg(test)]
        AFTER_OPEN.with(|swap| swap.borrow_mut().as_mut().map(|swap| swap(&rel)));
        // The listing owns the descriptor opened (never a second one), and
        // the folder's entries are opened from it.
        let mut items = Vec::new();
        let dir = read_entries(fd, &rel, |raw, found| {
            spent.entry(&rel)?;
            let raw = raw.to_owned();
            let name = if self.precompose {
                gix::utils::str::precompose_os_string(Cow::Borrowed(raw.as_os_str())).into_owned()
            } else {
                raw.clone()
            };
            items.push(Item {
                raw,
                name,
                kind: found.file_type(),
                ino: found.ino(),
            });
            Ok(())
        })?;
        items.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        Ok(Frame {
            dir,
            rel,
            depth,
            under,
            excluded,
            mark,
            items,
            next: 0,
        })
    }

    /// The `.gitignore` in the checkout folder `fd` at `rel`, pushed when
    /// it's there.
    fn folder_rules(
        &mut self,
        fd: BorrowedFd<'_>,
        rel: &Path,
        spent: &mut Spent,
    ) -> Result<(), Refusal> {
        let at = rel.join(".gitignore");
        let source = self.rules.top.join(&at);
        #[cfg(test)]
        BEFORE_RULES.with(|swap| swap.borrow_mut().as_mut().map(|swap| swap(rel)));
        let file = match rustix::fs::openat(fd, ".gitignore", FILE, rustix::fs::Mode::empty()) {
            Ok(file) => file,
            Err(Errno::NOENT) => return self.skipped_rules(rel, source, &at, spent),
            // A link: absent, as git reads it.
            Err(Errno::LOOP) => return Ok(()),
            Err(Errno::NXIO | Errno::OPNOTSUPP) => {
                return Err(Refusal::unanswered(Layout::IgnoreFile, &at));
            }
            Err(e) => return Err(Refusal::errno(&at, e)),
        };
        let stat = rustix::fs::fstat(&file).map_err(|e| Refusal::errno(&at, e))?;
        match Disk::of(&stat).kind() {
            FileType::RegularFile => {}
            // A folder named `.gitignore`: absent.
            FileType::Directory => return Ok(()),
            _ => return Err(Refusal::unanswered(Layout::IgnoreFile, &at)),
        }
        let bytes = read_capped(file, &at, spent)?;
        let top = self.rules.top.clone();
        self.rules.push(bytes, source, Some(&top), &at, spent)
    }

    /// The `.gitignore` the disk lacks at `rel`, read from the index's blob
    /// when the index marks it skip-worktree, as git reads it.
    fn skipped_rules(
        &mut self,
        rel: &Path,
        source: PathBuf,
        at: &Path,
        spent: &mut Spent,
    ) -> Result<(), Refusal> {
        let (Some(listing), Some(repo)) = (&self.listing, self.repo) else {
            return Ok(());
        };
        let key = self.key(rel.as_os_str().as_bytes());
        let Some(id) = listing.skipped_rules.get(key.as_ref()).copied() else {
            return Ok(());
        };
        let unreadable = |e: &dyn std::fmt::Display| Refusal::Unreadable {
            at: at.to_path_buf(),
            kind: io::ErrorKind::InvalidData,
            why: format!("its index blob can't be read: {e}"),
        };
        let size = repo.find_header(id).map_err(|e| unreadable(&e))?.size();
        spent.rules_fit(size, at)?;
        let blob = repo.find_object(id).map_err(|e| unreadable(&e))?;
        let bytes = blob.data.clone();
        let top = self.rules.top.clone();
        self.rules.push(bytes, source, Some(&top), at, spent)
    }

    /// Judges `frame`'s item `at`, handing the sink what it keeps.
    fn entry(
        &self,
        frame: &Frame,
        at: usize,
        spent: &mut Spent,
        sink: &mut Sink<'_>,
    ) -> Result<Next, Refusal> {
        let item = &frame.items[at];
        let checkout = !self.tree();
        if checkout && self.key(item.name.as_bytes()).as_ref() == b".git" {
            return Ok(Next::Go);
        }
        let rel = frame.rel.join(&item.name);
        let place = if frame.under {
            Place::Under
        } else {
            (self.how.scope)(&rel)
        };
        if place == Place::Outside {
            return Ok(Next::Go);
        }
        let folder = frame.dir.fd().map_err(|e| Refusal::errno(&rel, e))?;
        let kind = match item.kind {
            FileType::Unknown => {
                match rustix::fs::statat(folder, &item.raw, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) => Disk::of(&stat).kind(),
                    Err(Errno::NOENT) => return Ok(Next::Go),
                    Err(e) => return Err(Refusal::errno(&rel, e)),
                }
            }
            kind => kind,
        };
        let bytes = rel.as_os_str().as_bytes();
        let leaf = match kind {
            FileType::RegularFile => Kind::File,
            FileType::Symlink => Kind::Link,
            FileType::Directory => Kind::Folder,
            _ if checkout => return Ok(Next::Go),
            _ => return Err(Refusal::Special { at: rel }),
        };
        let emit = |class: Class, place: Place, spent: &mut Spent, sink: &mut Sink<'_>| {
            if !self.wants(class) {
                return Ok(Next::Go);
            }
            spent.name(&rel)?;
            let entry = Entry {
                path: &rel,
                class,
                kind: leaf,
                place,
                folder,
                raw: &item.raw,
                ino: item.ino,
                depth: frame.depth + 1,
                max_depth: spent.max_depth(),
            };
            Ok(match sink(&entry) {
                ControlFlow::Continue(()) => Next::Go,
                ControlFlow::Break(()) => Next::Stop,
            })
        };
        if leaf != Kind::Folder {
            let class = if !checkout {
                Class::File
            } else if self.listed(bytes) {
                return Ok(Next::Go);
            } else if frame.excluded != Excluded::No || self.rules.ignores(bytes, false) {
                Class::Ignored
            } else {
                Class::Untracked
            };
            if place != Place::Under {
                return Ok(Next::Go);
            }
            return emit(class, place, spent, sink);
        }
        let under = place == Place::Under;
        if !checkout {
            return self.enter(folder, item, rel, frame.depth, under, Excluded::No, spent);
        }
        let ignored = frame.excluded != Excluded::No || self.rules.ignores(bytes, true);
        if self.holds_index(bytes) {
            let excluded = match (ignored, frame.excluded) {
                (false, _) => Excluded::No,
                (true, Excluded::Region) => Excluded::Region,
                (true, _) => Excluded::Matching,
            };
            return self.enter(folder, item, rel, frame.depth, under, excluded, spent);
        }
        if ignored && under && frame.excluded != Excluded::Region {
            return emit(Class::IgnoredFolder, place, spent, sink);
        }
        spent.depth(frame.depth + 1, &rel)?;
        let Some(fd) = open_folder(folder, &item.raw, &rel, Some(item.ino))? else {
            return Ok(Next::Go);
        };
        if nested(fd.as_fd(), &rel)? {
            // In an ignored folder entered along the scope, it stays
            // ignored (review 1 F13); above the scope it is still the
            // nested repository the scope is in.
            let class = if ignored && under {
                Class::IgnoredFolder
            } else {
                Class::Nested
            };
            return emit(class, place, spent, sink);
        }
        Ok(Next::Enter {
            fd,
            rel,
            under,
            excluded: if ignored {
                Excluded::Region
            } else {
                Excluded::No
            },
        })
    }

    /// The folder `item` in `folder`, to be read next.
    #[allow(clippy::too_many_arguments, reason = "one walk step's state")]
    fn enter(
        &self,
        folder: BorrowedFd<'_>,
        item: &Item,
        rel: PathBuf,
        depth: usize,
        under: bool,
        excluded: Excluded,
        spent: &mut Spent,
    ) -> Result<Next, Refusal> {
        spent.depth(depth + 1, &rel)?;
        Ok(
            match open_folder(folder, &item.raw, &rel, Some(item.ino))? {
                Some(fd) => Next::Enter {
                    fd,
                    rel,
                    under,
                    excluded,
                },
                None => Next::Go,
            },
        )
    }
}

/// A walked path that is no longer what its listing named.
fn replaced(at: &Path) -> Refusal {
    Refusal::Unreadable {
        at: at.to_path_buf(),
        kind: io::ErrorKind::Other,
        why: "it was replaced while it was read".into(),
    }
}

/// The folder `name` in `parent`, never through a link: `None` when it's
/// gone. A listed folder must still have the inode found in the listing.
fn open_folder(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    rel: &Path,
    listed_ino: Option<u64>,
) -> Result<Option<OwnedFd>, Refusal> {
    #[cfg(test)]
    BEFORE_FOLDER.with(|swap| swap.borrow_mut().as_mut().map(|swap| swap(rel)));
    match rustix::fs::openat(parent, name, FOLDER, rustix::fs::Mode::empty()) {
        Ok(fd) => {
            if let Some(ino) = listed_ino {
                let stat = rustix::fs::fstat(&fd).map_err(|e| Refusal::errno(rel, e))?;
                if Disk::of(&stat).ino != ino {
                    return Err(replaced(rel));
                }
            }
            Ok(Some(fd))
        }
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => Err(replaced(rel)),
        Err(e) => Err(Refusal::errno(rel, e)),
    }
}

/// The most of a nested repository's marker file (`HEAD`, a `.git` file,
/// `commondir`) read.
const MARKER_CAP: u64 = 4096;

/// Whether the folder `folder` (at `rel`) is a nested repository, as git's
/// `is_nonbare_repository_dir` tells one, read without following a link:
/// where git would follow one (a `.git` link, or a `.git` file naming a
/// link), the answer is [`Layout::NestedLink`] (review 1 F7).
fn nested(folder: BorrowedFd<'_>, rel: &Path) -> Result<bool, Refusal> {
    let at = rel.join(".git");
    let stat = match rustix::fs::statat(folder, ".git", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT | Errno::NOTDIR) => return Ok(false),
        Err(e) => return Err(Refusal::errno(&at, e)),
    };
    match Disk::of(&stat).kind() {
        FileType::Symlink => Err(Refusal::unanswered(Layout::NestedLink, &at)),
        FileType::Directory => match marker_folder(folder, OsStr::new(".git"), &at)? {
            Some(git) => git_folder(git.as_fd(), &at),
            None => Ok(false),
        },
        FileType::RegularFile => {
            let Some(text) = marker(folder, ".git", &at)? else {
                return Ok(false);
            };
            // git's `read_gitfile_gently`: exactly `gitdir: `, then the
            // path with its line ends dropped.
            let Some(target) = text.strip_prefix(b"gitdir: ") else {
                return Ok(false);
            };
            let target = line_ends_dropped(target);
            if target.is_empty() {
                return Ok(false);
            }
            // Relative to the folder the `.git` file is in.
            match marker_folder(folder, OsStr::from_bytes(target), &at)? {
                Some(git) => git_folder(git.as_fd(), &at),
                None => Ok(false),
            }
        }
        _ => Ok(false),
    }
}

/// The folder a nested repository's marker names, `name` in `folder`:
/// `None` when there's none there; a link in its place is
/// [`Layout::NestedLink`]. As the whole-tree top is opened: trailing
/// slashes are dropped (one makes `O_NOFOLLOW` follow a final link on
/// Darwin; 1a04 review V2 F7), a final `.` is refused (it names the folder
/// before it, which may be a link), and the folder held must be the one
/// an `lstat` of the name sees. An `O_NOFOLLOW` open of a link fails with
/// `ELOOP`, or with `ENOTDIR` on Darwin.
fn marker_folder(
    folder: BorrowedFd<'_>,
    name: &OsStr,
    at: &Path,
) -> Result<Option<OwnedFd>, Refusal> {
    let bytes = name.as_bytes();
    let end = bytes.iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1);
    let name = match (end, bytes.is_empty()) {
        (_, true) => return Ok(None),
        (0, false) => OsStr::new("/"),
        _ => OsStr::from_bytes(&bytes[..end]),
    };
    // A final `.` names the folder before it, which may be a link: never
    // read through. (A final `..`, as a worktree's `commondir` ends, names
    // a parent, never a link's own folder.)
    let last = name
        .as_bytes()
        .rsplit(|b| *b == b'/')
        .next()
        .unwrap_or_default();
    if last == b"." {
        return Err(Refusal::unanswered(Layout::NestedLink, at));
    }
    let linked = || match rustix::fs::statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match Disk::of(&stat).kind() {
            FileType::Symlink => Err(Refusal::unanswered(Layout::NestedLink, at)),
            _ => Ok(Some(Disk::of(&stat))),
        },
        Err(_) => Ok(None),
    };
    match rustix::fs::openat(folder, name, FOLDER, rustix::fs::Mode::empty()) {
        Ok(fd) => {
            let held = rustix::fs::fstat(&fd).map(|s| Disk::of(&s).id());
            match linked()? {
                Some(named) if named.kind() == FileType::Directory && Ok(named.id()) == held => {
                    Ok(Some(fd))
                }
                _ => Ok(None),
            }
        }
        Err(Errno::MFILE | Errno::NFILE) => Err(Refusal::Descriptors),
        Err(Errno::LOOP | Errno::NOTDIR) => linked().map(|_| None),
        Err(_) => Ok(None),
    }
}

/// `text` without the newlines and carriage returns that end it, as git
/// drops them from a `.git` file or a `commondir`.
fn line_ends_dropped(text: &[u8]) -> &[u8] {
    let end = text
        .iter()
        .rposition(|b| *b != b'\n' && *b != b'\r')
        .map_or(0, |i| i + 1);
    &text[..end]
}

/// Whether the git folder `git` is one, as git's `is_git_directory` tells:
/// a `HEAD` naming a ref or an object, and `objects/` and `refs/` folders
/// in it, or in the folder its `commondir` names.
fn git_folder(git: BorrowedFd<'_>, at: &Path) -> Result<bool, Refusal> {
    if !head_names_something(git, at)? {
        return Ok(false);
    }
    match rustix::fs::statat(git, "commondir", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if Disk::of(&stat).kind() == FileType::Symlink => {
            return Err(Refusal::unanswered(Layout::NestedLink, at));
        }
        _ => {}
    }
    let common = match marker(git, "commondir", at)? {
        Some(text) => match marker_folder(git, OsStr::from_bytes(line_ends_dropped(&text)), at)? {
            Some(common) => Some(common),
            None => return Ok(false),
        },
        None => None,
    };
    let common = common.as_ref().map_or(git, |c| c.as_fd());
    // Looked at without following a link: git follows one (review 1 F7).
    let is_folder = |name: &str| -> Result<bool, Refusal> {
        match rustix::fs::statat(common, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => match Disk::of(&stat).kind() {
                FileType::Directory => Ok(true),
                FileType::Symlink => Err(Refusal::unanswered(Layout::NestedLink, at)),
                _ => Ok(false),
            },
            Err(_) => Ok(false),
        }
    };
    Ok(is_folder("objects")? && is_folder("refs")?)
}

/// Whether the `HEAD` in `git` names a ref (`ref: refs/…`, or a link into
/// `refs/`) or an object id, as git's `validate_headref` reads it.
fn head_names_something(git: BorrowedFd<'_>, at: &Path) -> Result<bool, Refusal> {
    match rustix::fs::readlinkat(git, "HEAD", Vec::new()) {
        Ok(target) => return Ok(target.as_bytes().starts_with(b"refs/")),
        Err(Errno::INVAL) => {}
        Err(Errno::NOENT | Errno::NOTDIR) => return Ok(false),
        Err(e) => return Err(Refusal::errno(at, e)),
    }
    let Some(text) = marker(git, "HEAD", at)? else {
        return Ok(false);
    };
    if let Some(name) = text.strip_prefix(b"ref:") {
        return Ok(name.trim_ascii_start().starts_with(b"refs/"));
    }
    let hex = text.trim_ascii_end();
    Ok(matches!(hex.len(), 40 | 64) && hex.iter().all(u8::is_ascii_hexdigit))
}

/// The small regular file `name` in `folder`, read no further than
/// [`MARKER_CAP`]; `None` when it's missing, isn't a regular file, or is
/// larger.
fn marker(folder: BorrowedFd<'_>, name: &str, at: &Path) -> Result<Option<Vec<u8>>, Refusal> {
    let fd = match rustix::fs::openat(folder, name, FILE, rustix::fs::Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::MFILE | Errno::NFILE) => return Err(Refusal::Descriptors),
        Err(_) => return Ok(None),
    };
    let regular =
        rustix::fs::fstat(&fd).is_ok_and(|s| Disk::of(&s).kind() == FileType::RegularFile);
    if !regular {
        return Ok(None);
    }
    let mut text = Vec::new();
    std::fs::File::from(fd)
        .take(MARKER_CAP + 1)
        .read_to_end(&mut text)
        .map_err(|e| Refusal::io(at, &e))?;
    Ok((text.len() as u64 <= MARKER_CAP).then_some(text))
}

#[cfg(test)]
type Swap = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// A test's swap, run with a folder's path just before it's opened
    /// from its parent (the design note's seam 1).
    pub(crate) static BEFORE_FOLDER: std::cell::RefCell<Option<Swap>> =
        const { std::cell::RefCell::new(None) };
    /// Run with a folder's path after it's opened, before its `.gitignore`
    /// is opened (seams 2 and 3).
    pub(crate) static BEFORE_RULES: std::cell::RefCell<Option<Swap>> =
        const { std::cell::RefCell::new(None) };
    /// Run with a folder's path after its rules are read, before it's
    /// listed.
    pub(crate) static AFTER_OPEN: std::cell::RefCell<Option<Swap>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests;
