//! A worktree's tracked changes, read in-process through gix: what
//! `git diff --cached HEAD`, `git diff` and `git ls-files -v` say about it,
//! with no `git` child process (the architecture boundary rule: a read
//! path starts no process).
//!
//! [`tracked`] reads through the checkout its caller checked, under one
//! deterministic [`Budget`]: the top is opened once and must still be the
//! folder that was checked, every folder below is opened from its parent's
//! descriptor without following a link, and a file is hashed as it streams,
//! never read whole. An unborn HEAD is the empty tree, and an intent-to-add
//! entry is unstaged, as git answers.
//!
//! The answer is git's for the layouts read here. Anything else is a typed
//! [`Refusal::Unanswered`], which a caller may hand to git: refs in
//! reftable, a sparse index, a submodule, symbolic links switched off
//! (`core.symlinks=false`), a HEAD that is neither a commit nor unborn,
//! and, for [`Conversion::Exact`], a file whose contents must be read
//! while git attributes may apply to it (they may convert it: `ident`,
//! `eol`, `text`, `working-tree-encoding` or a filter driver) or a changed
//! file holding a carriage return, which `core.autocrlf` in any config may
//! convert before git compares it. [`Conversion::Changed`] counts such a
//! file as changed instead. A file whose stat data can be trusted is read
//! as git reads it, whatever the attributes. An `info/attributes` that only
//! selects merge or diff drivers (mdkg's node-file merge driver, say)
//! converts nothing, so it doesn't count.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use gix::index::entry::{Flags, Mode, Stage};
use gix::objs::tree::EntryKind;
use rustix::fs::{AtFlags, CWD, FileType, OFlags};
use rustix::io::Errno;

use crate::{Checkout, failure, objects};

pub mod budget;
pub mod committed;
pub mod walk;
pub mod working;

pub(crate) use budget::Spent;
pub use budget::{Budget, Layout, Limit, Refusal};

/// A worktree diff needs Git's stat-only change filtering, which can refresh
/// the index even with optional locks disabled. Let it refresh a private copy.
#[derive(Debug)]
pub struct DiffIndex(PathBuf);

impl DiffIndex {
    /// Keep the content check on and any refreshed index self-contained.
    pub const OPTIONS: [&str; 4] = [
        "-c",
        "diff.autoRefreshIndex=true",
        "-c",
        "core.splitIndex=false",
    ];

    /// Copy the active index, including an alternate index selected by a hook.
    /// A missing index stays missing, which Git interprets as an empty index.
    pub fn copy_from(source: &Path) -> io::Result<Self> {
        use std::fs::{DirBuilder, File};
        use std::hash::{BuildHasher as _, RandomState};
        use std::os::unix::fs::DirBuilderExt as _;

        let id = RandomState::new().hash_one(std::process::id());
        let dir = std::env::temp_dir()
            .canonicalize()?
            .join(format!("mdkg-diff-{id:016x}"));
        DirBuilder::new().mode(0o700).create(&dir)?;
        let private = Self(dir);
        if let Some(fd) = admin_file(source)? {
            let mut original = File::from(fd);
            let mut copy = File::create_new(private.path())?;
            io::copy(&mut original, &mut copy)?;
            // A newer index timestamp could hide a same-size edit made
            // within the original index's timestamp resolution.
            copy.set_modified(original.metadata()?.modified()?)?;
        }
        Ok(private)
    }

    pub fn path(&self) -> PathBuf {
        self.0.join("index")
    }

    /// Use the same checked worktree as the hardened command.
    pub fn run(dir: &Path, git: crate::Git, args: &[&str]) -> io::Result<std::process::Output> {
        let index = Self::copy_from(&crate::checkout_for(dir)?.git_dir.join("index"))?;
        git.env("GIT_INDEX_FILE", index.path())
            .args(Self::OPTIONS)
            .args(args)
            .run(None)
    }
}

impl Drop for DiffIndex {
    fn drop(&mut self) {
        std::fs::remove_file(self.0.join("index.lock")).ok();
        std::fs::remove_file(self.path()).ok();
        std::fs::remove_dir(&self.0).ok();
    }
}

/// A worktree's tracked changes, as git's reads give them: paths relative
/// to the worktree's top, each once, in no set order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tracked {
    /// `git diff --no-renames --cached --name-only HEAD`: where the index
    /// differs from HEAD's tree.
    pub staged: Vec<PathBuf>,
    /// `git diff --no-renames --name-only`: where the worktree differs from
    /// the index.
    pub unstaged: Vec<PathBuf>,
    /// The paths `git ls-files -v` tags assume-unchanged (a lowercase tag)
    /// or skip-worktree (`S`).
    pub flagged: Vec<PathBuf>,
    /// `git ls-tree -r --name-only HEAD`: every non-tree path in HEAD.
    pub head: Vec<PathBuf>,
    /// `git ls-files --cached`: every path in the index, once.
    pub cached: Vec<PathBuf>,
}

/// How [`tracked`] answers a changed file whose status depends on git's
/// conversion (attributes that may convert it, or a carriage return).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conversion {
    /// The caller claims git's exact status: such a file refuses
    /// ([`Layout::Conversion`]).
    Exact,
    /// A lease audit: such a file counts as changed, a safe over-report.
    Changed,
}

/// How every folder is opened: for reading, never through a link.
const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// How a file is opened to be read: never through a link, never waiting
/// on a FIFO, and never making a terminal this process's own (a device
/// swapped in after it was classified; its `fstat` then refuses it).
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// The tracked changes of the checked worktree `checkout`, read in process
/// under `budget`, with no process started. A checkout whose top is no
/// longer the folder that was checked (a worktree removed and re-added at
/// the same path) is checked once more and read again: the cached check is
/// dropped first, and the second check is a fresh one ([`recheck`]).
/// [`Refusal::Moved`] when that check doesn't place the same top in the
/// same repository in process, or the second read finds the same.
pub fn tracked(
    checkout: &Checkout,
    conversion: Conversion,
    budget: &Budget,
) -> Result<Tracked, Refusal> {
    let read = |checkout: &Checkout| {
        let mut spent = Spent::new(*budget);
        crate::children::without_spawn(|| tracked_in(checkout, conversion, &mut spent))
            .map_err(|e| Refusal::io(Path::new(""), &e))?
    };
    match read(checkout) {
        Err(Refusal::Moved { top }) => {
            forget_checkout(checkout);
            let fresh = recheck(checkout).ok_or(Refusal::Moved { top })?;
            read(&fresh)
        }
        answer => answer,
    }
}

/// `checkout`'s top checked afresh, in process: never a binding's or the
/// cache's answer (a fresh check replaces both), and never a git process
/// (a layout discovery leaves to git refuses). `None` unless it places the
/// same top in the same repository.
fn recheck(checkout: &Checkout) -> Option<Checkout> {
    let trust = crate::WorktreeTrust::current();
    let fresh =
        crate::children::without_spawn(|| crate::check_worktree_with_trust(&checkout.top, &trust));
    match fresh {
        Ok(Ok(fresh)) if fresh.top == checkout.top && fresh.common == checkout.common => {
            Some(fresh)
        }
        _ => None,
    }
}

/// The (device, inode) of a checkout's top, as a check records it.
pub(crate) fn top_identity(top: &Path) -> io::Result<(u64, u64)> {
    let meta = std::fs::symlink_metadata(top)?;
    Ok((meta.dev(), meta.ino()))
}

/// Drops what [`crate::checked_worktree`] kept for `checkout`'s top, and the
/// repository this thread opened for its git folder, so the next read checks
/// the folder again.
fn forget_checkout(checkout: &Checkout) {
    if let Ok(mut list) = crate::CHECKOUTS.lock() {
        list.retain(|(_, _, c)| c.top != checkout.top);
    }
    objects::forget_dir(&checkout.git_dir);
}

/// The checkout's top, opened once, still the folder that was checked.
pub(crate) fn open_top(checkout: &Checkout) -> Result<OwnedFd, Refusal> {
    let moved = || Refusal::Moved {
        top: checkout.top.clone(),
    };
    let top = match rustix::fs::openat(CWD, &checkout.top, FOLDER, rustix::fs::Mode::empty()) {
        Ok(top) => top,
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Err(moved()),
        Err(e) => return Err(Refusal::errno(Path::new(""), e)),
    };
    let stat = rustix::fs::fstat(&top).map_err(|e| Refusal::errno(Path::new(""), e))?;
    if Disk::of(&stat).id() != checkout.top_id {
        return Err(moved());
    }
    Ok(top)
}

/// A checkout's repository and its index, read once for a call that both
/// reads the tracked changes and walks ([`walk::changes`]).
pub(crate) struct Indexed {
    pub(crate) repo: gix::Repository,
    pub(crate) index: gix::index::File,
}

/// `checkout`'s repository, opened in process, and its index, read under
/// `spent` ([`read_index_with`], intent-to-add entries included).
pub(crate) fn indexed(checkout: &Checkout, spent: &mut Spent) -> Result<Indexed, Refusal> {
    let here = Path::new("");
    let repo = objects::repo_for(checkout)
        .map_err(|e| Refusal::io(here, &e))?
        .ok_or_else(|| Refusal::unanswered(Layout::Reftable, here))?;
    let index = read_index_with(&repo, checkout, true, spent)?;
    Ok(Indexed { repo, index })
}

/// [`tracked`]'s one read of `checkout`, charging `spent`.
pub(crate) fn tracked_in(
    checkout: &Checkout,
    conversion: Conversion,
    spent: &mut Spent,
) -> Result<Tracked, Refusal> {
    // The top first: a checkout moved or re-created is `Moved`, whatever
    // its repository's open then says.
    let top = open_top(checkout)?;
    let ix = indexed(checkout, spent)?;
    tracked_of(checkout, &ix, top, conversion, spent)
}

/// [`tracked_in`] over an index already read, from `top`, the checkout's
/// top already opened and identity-checked.
pub(crate) fn tracked_of(
    checkout: &Checkout,
    ix: &Indexed,
    top: OwnedFd,
    conversion: Conversion,
    spent: &mut Spent,
) -> Result<Tracked, Refusal> {
    let here = Path::new("");
    let (repo, index) = (&ix.repo, &ix.index);
    let config = repo.config_snapshot();
    if config.boolean("core.symlinks") == Some(false) {
        return Err(Refusal::unanswered(Layout::SymlinksOff, here));
    }
    let file_mode = config.boolean("core.fileMode").unwrap_or(true);
    let entries = index.entries();
    let mut head = match head_tree_id(repo)? {
        Some(tree) => head_tree(repo, tree, spent)?,
        // An unborn HEAD: git compares the index with the empty tree.
        None => BTreeMap::new(),
    };
    let mut attributes = Attributes::of(checkout, index);
    let mut out = Tracked {
        head: head.keys().map(|p| path_of(p)).collect(),
        ..Tracked::default()
    };
    let racy_after = index.timestamp();
    let racy_after = (racy_after.unix_seconds(), racy_after.nanoseconds());
    let mut folders = Folders {
        top,
        open: Vec::new(),
    };
    let mut unmerged = HashSet::new();
    let reads = Reads {
        repo,
        file_mode,
        racy_after,
        conversion,
    };
    for entry in entries {
        let name = entry.path(index);
        let rel = path_of(name);
        if out.cached.last() != Some(&rel) {
            out.cached.push(rel.clone());
        }
        let stage = entry.flags.stage();
        if entry.flags.contains(Flags::ASSUME_VALID)
            || (stage == Stage::Unconflicted && entry.flags.contains(Flags::SKIP_WORKTREE))
        {
            named(&mut out.flagged, &rel, spent)?;
        }
        let bytes: &[u8] = name.as_ref();
        let in_head = head.remove(bytes);
        if stage != Stage::Unconflicted {
            // An unmerged path: named once by each diff.
            if unmerged.insert(rel.clone()) {
                named(&mut out.staged, &rel, spent)?;
                named(&mut out.unstaged, &rel, spent)?;
            }
            continue;
        }
        let hidden = entry
            .flags
            .intersects(Flags::ASSUME_VALID | Flags::SKIP_WORKTREE);
        if entry.flags.contains(Flags::INTENT_TO_ADD) {
            // Not in the index for `diff --cached` (a HEAD path it shadows
            // reads as removed), and a change for `diff` unless a flag
            // hides it, as Git 2.50.1 answers.
            if in_head.is_some() {
                named(&mut out.staged, &rel, spent)?;
            }
            if !hidden {
                named(&mut out.unstaged, &rel, spent)?;
            }
            continue;
        }
        let kind = kind_of(entry.mode).map_err(|e| Refusal::io(&rel, &e))?;
        if in_head.is_none_or(|(k, id)| k != kind || id != entry.id) {
            named(&mut out.staged, &rel, spent)?;
        }
        if hidden {
            continue;
        }
        if reads.changed(&mut folders, &rel, entry, kind, &mut attributes, spent)? {
            named(&mut out.unstaged, &rel, spent)?;
        }
    }
    // What HEAD has and the index doesn't: deleted from the index.
    for gone in head.keys() {
        named(&mut out.staged, &path_of(gone), spent)?;
    }
    Ok(out)
}

/// `rel` added to an answer's `list`, charged as one name.
fn named(list: &mut Vec<PathBuf>, rel: &Path, spent: &mut Spent) -> Result<(), Refusal> {
    spent.name(rel)?;
    list.push(rel.to_path_buf());
    Ok(())
}

/// HEAD's tree, or `None` for an unborn HEAD (a branch with no commit
/// yet). A HEAD that is neither is [`Layout::Head`].
fn head_tree_id(repo: &gix::Repository) -> Result<Option<gix::ObjectId>, Refusal> {
    let at = Path::new("HEAD");
    let bad = |why: &dyn std::fmt::Display| Refusal::Unreadable {
        at: at.to_path_buf(),
        kind: io::ErrorKind::InvalidData,
        why: why.to_string(),
    };
    match crate::refs::verify_in(repo, "HEAD", Some(gix::object::Kind::Tree)) {
        Ok(Some(Some(tree))) => gix::ObjectId::from_hex(tree.as_bytes())
            .map(Some)
            .map_err(|e| bad(&e)),
        Ok(Some(None)) => match repo.head() {
            Ok(head) if head.is_unborn() => Ok(None),
            Ok(_) => Err(Refusal::unanswered(Layout::Head, at)),
            Err(e) => Err(bad(&e)),
        },
        Ok(None) => Err(Refusal::unanswered(Layout::Head, at)),
        Err(e) => Err(Refusal::io(at, &e)),
    }
}

/// HEAD's tree flattened: each non-tree path's kind and object. Every tree
/// entry visited is charged as an index entry, as it's visited.
fn head_tree(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    spent: &mut Spent,
) -> Result<BTreeMap<Vec<u8>, (EntryKind, gix::ObjectId)>, Refusal> {
    let at = Path::new("HEAD");
    let read = |e: &dyn std::fmt::Display| Refusal::Unreadable {
        at: at.to_path_buf(),
        kind: io::ErrorKind::InvalidData,
        why: format!("HEAD's tree can't be read: {e}"),
    };
    let tree = repo.find_tree(tree).map_err(|e| read(&e))?;
    let mut counted = Counted {
        inner: gix::traverse::tree::Recorder::default(),
        left: spent.index_entries_left(),
        visited: 0,
        over: false,
    };
    let walked = tree.traverse().breadthfirst(&mut counted);
    if counted.over {
        return Err(Refusal::Incomplete {
            limit: Limit::IndexEntries,
            at: at.to_path_buf(),
        });
    }
    walked.map_err(|e| read(&e))?;
    spent.index_entries(counted.visited, at)?;
    Ok(counted
        .inner
        .records
        .into_iter()
        .filter(|r| !r.mode.is_tree())
        .map(|r| (r.filepath.into(), (r.mode.kind(), r.oid)))
        .collect())
}

/// A tree walk that stops once it has visited `left` entries.
struct Counted {
    inner: gix::traverse::tree::Recorder,
    left: u64,
    visited: u64,
    over: bool,
}

impl Counted {
    fn visit(&mut self) -> gix::traverse::tree::visit::Action {
        if self.visited == self.left {
            self.over = true;
            return std::ops::ControlFlow::Break(());
        }
        self.visited += 1;
        std::ops::ControlFlow::Continue(true)
    }
}

impl gix::traverse::tree::Visit for Counted {
    fn pop_back_tracked_path_and_set_current(&mut self) {
        self.inner.pop_back_tracked_path_and_set_current();
    }
    fn pop_front_tracked_path_and_set_current(&mut self) {
        self.inner.pop_front_tracked_path_and_set_current();
    }
    fn push_back_tracked_path_component(&mut self, component: &gix::bstr::BStr) {
        self.inner.push_back_tracked_path_component(component);
    }
    fn push_path_component(&mut self, component: &gix::bstr::BStr) {
        self.inner.push_path_component(component);
    }
    fn pop_path_component(&mut self) {
        self.inner.pop_path_component();
    }
    fn visit_tree(
        &mut self,
        entry: &gix::objs::tree::EntryRef<'_>,
    ) -> gix::traverse::tree::visit::Action {
        self.visit()?;
        self.inner.visit_tree(entry)
    }
    fn visit_nontree(
        &mut self,
        entry: &gix::objs::tree::EntryRef<'_>,
    ) -> gix::traverse::tree::visit::Action {
        self.visit()?;
        self.inner.visit_nontree(entry)
    }
}

/// The folders above the index entry being read, each opened from its
/// parent's descriptor without following a link: the top, then one per
/// level of the entry's folder path. The index is sorted, so each folder's
/// entries come together and the stack only follows the walk.
struct Folders {
    top: OwnedFd,
    /// Each open folder below the top: its name and descriptor.
    open: Vec<(Vec<u8>, OwnedFd)>,
}

impl Folders {
    /// The deepest open folder.
    fn current(&self) -> BorrowedFd<'_> {
        self.open
            .last()
            .map_or_else(|| self.top.as_fd(), |(_, fd)| fd.as_fd())
    }

    /// The open folder `depth` levels below the top (0 is the top).
    fn at(&self, depth: usize) -> BorrowedFd<'_> {
        match depth {
            0 => self.top.as_fd(),
            d => self.open[d - 1].1.as_fd(),
        }
    }

    /// Opens the folders of `parents` (an index path's folder, `/`
    /// separated), keeping those already open: `false` when one of them
    /// isn't a plain folder (missing, a link or a file), which git reads as
    /// every path under it removed.
    fn enter(&mut self, parents: &[u8], spent: &Spent) -> Result<bool, Refusal> {
        let parts: Vec<&[u8]> = if parents.is_empty() {
            Vec::new()
        } else {
            parents.split(|b| *b == b'/').collect()
        };
        let keep = self
            .open
            .iter()
            .zip(&parts)
            .take_while(|((open, _), part)| open.as_slice() == **part)
            .count();
        self.open.truncate(keep);
        // Where the part being opened ends in `parents`.
        let mut end = parts[..keep].iter().map(|p| p.len() + 1).sum::<usize>();
        for (depth, part) in parts.iter().enumerate().skip(keep) {
            end += part.len();
            let at = path_of(&parents[..end]);
            end += 1;
            spent.depth(depth + 1, &at)?;
            plain_name(part, &at)?;
            let fd = match rustix::fs::openat(
                self.current(),
                OsStr::from_bytes(part),
                FOLDER,
                rustix::fs::Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(false),
                Err(e) => return Err(Refusal::errno(&at, e)),
            };
            self.open.push((part.to_vec(), fd));
        }
        Ok(true)
    }
}

/// An index path's part as a name to open: never empty, `.` or `..`.
fn plain_name(part: &[u8], at: &Path) -> Result<(), Refusal> {
    if part.is_empty() || part == b"." || part == b".." {
        return Err(Refusal::Unreadable {
            at: at.to_path_buf(),
            kind: io::ErrorKind::InvalidData,
            why: "an index path that isn't plain".into(),
        });
    }
    Ok(())
}

/// A file's stat data, as git compares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Disk {
    mode: rustix::fs::RawMode,
    dev: u64,
    ino: u64,
    uid: u32,
    gid: u32,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Disk {
    #[allow(
        clippy::unnecessary_cast,
        reason = "the stat fields' types differ by platform"
    )]
    fn of(s: &rustix::fs::Stat) -> Disk {
        Disk {
            mode: s.st_mode as rustix::fs::RawMode,
            dev: s.st_dev as u64,
            ino: s.st_ino as u64,
            uid: s.st_uid as u32,
            gid: s.st_gid as u32,
            size: s.st_size as u64,
            mtime: (s.st_mtime as i64, s.st_mtime_nsec as i64),
            ctime: (s.st_ctime as i64, s.st_ctime_nsec as i64),
        }
    }

    fn id(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }

    fn kind(&self) -> FileType {
        FileType::from_raw_mode(self.mode)
    }
}

/// What [`Reads::changed`] needs of one [`tracked_in`] read.
struct Reads<'a> {
    repo: &'a gix::Repository,
    file_mode: bool,
    racy_after: (i64, u32),
    conversion: Conversion,
}

impl Reads<'_> {
    /// Whether the worktree's file at `rel` differs from its index entry,
    /// as `git diff` decides: missing, under a link or a file, of another
    /// type, with another executable bit (`core.fileMode`), or with other
    /// contents. A file whose stat data matches the entry, written before
    /// the index was, isn't read; any other is hashed as it streams, its
    /// bytes charged first. A file whose answer depends on a conversion (it
    /// must be read while attributes may apply to it, or it changed and
    /// holds a carriage return) is [`Conversion`]'s to answer.
    fn changed(
        &self,
        folders: &mut Folders,
        rel: &Path,
        entry: &gix::index::Entry,
        kind: EntryKind,
        attributes: &mut Attributes,
        spent: &mut Spent,
    ) -> Result<bool, Refusal> {
        let bytes = rel.as_os_str().as_bytes();
        let (parents, name) = match bytes.iter().rposition(|b| *b == b'/') {
            Some(slash) => (&bytes[..slash], &bytes[slash + 1..]),
            None => (&bytes[..0], bytes),
        };
        plain_name(name, rel)?;
        if !folders.enter(parents, spent)? {
            return Ok(true);
        }
        let name = OsStr::from_bytes(name);
        let folder = folders.current();
        let disk = match rustix::fs::statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Disk::of(&stat),
            Err(Errno::NOENT | Errno::NOTDIR) => return Ok(true),
            Err(e) => return Err(Refusal::errno(rel, e)),
        };
        let file = disk.kind();
        let same_type = match kind {
            EntryKind::Blob | EntryKind::BlobExecutable => file == FileType::RegularFile,
            EntryKind::Link => file == FileType::Symlink,
            EntryKind::Tree | EntryKind::Commit => false,
        };
        if !same_type {
            return Ok(true);
        }
        let regular = file == FileType::RegularFile;
        if self.file_mode && regular {
            let executable = disk.mode & 0o100 != 0;
            if executable != (kind == EntryKind::BlobExecutable) {
                return Ok(true);
            }
        }
        if stat_clean(&entry.stat, &disk, self.racy_after) {
            return Ok(false);
        }
        // git compares a converted copy: `ident` contracts `$Id: ... $`, a
        // filter or an encoding rewrites the file, `text` normalizes line
        // endings, even in a file that hashes the same as its entry.
        if regular
            && attributes
                .may_apply_at(folders, rel)
                .map_err(|e| Refusal::io(rel, &e))?
        {
            return self.converted(rel);
        }
        let folder = folders.current();
        let (id, carriage_return) = if regular {
            match hash_file(folder, name, &disk, self.repo, rel, spent)? {
                Some(hashed) => hashed,
                // Gone since its stat data was read.
                None => return Ok(true),
            }
        } else {
            let text = rustix::fs::readlinkat(folder, name, Vec::new())
                .map_err(|e| Refusal::errno(rel, e))?;
            let text = text.as_bytes();
            spent.hashed(text.len() as u64, rel)?;
            let id = gix::objs::compute_hash(self.repo.object_hash(), gix::objs::Kind::Blob, text)
                .map_err(|e| Refusal::io(rel, &io::Error::other(e)))?;
            (id, false)
        };
        if id == entry.id {
            return Ok(false);
        }
        if carriage_return {
            return self.converted(rel);
        }
        Ok(true)
    }

    /// A changed file whose answer depends on git's conversion.
    fn converted(&self, rel: &Path) -> Result<bool, Refusal> {
        match self.conversion {
            Conversion::Exact => Err(Refusal::unanswered(Layout::Conversion, rel)),
            Conversion::Changed => Ok(true),
        }
    }
}

/// The blob id of the regular file `name` in `folder` (whose stat data is
/// `disk`), hashed as it streams, and whether it holds a carriage return.
/// Its size is charged before it's read. `None` when the file is gone by
/// then (git reads it as removed). A file replaced since its stat data was
/// read (a link, a FIFO or another file in its place), or whose stat data
/// changed while it was read, refuses: the read can't say what git would.
fn hash_file(
    folder: BorrowedFd<'_>,
    name: &OsStr,
    disk: &Disk,
    repo: &gix::Repository,
    rel: &Path,
    spent: &mut Spent,
) -> Result<Option<(gix::ObjectId, bool)>, Refusal> {
    spent.hashed(disk.size, rel)?;
    #[cfg(test)]
    BEFORE_HASH.with(|swap| swap.borrow_mut().as_mut().map(|swap| swap(rel)));
    let replaced = || Refusal::Unreadable {
        at: rel.to_path_buf(),
        kind: io::ErrorKind::Other,
        why: "it was replaced or changed while it was read".into(),
    };
    let fd = match rustix::fs::openat(folder, name, FILE, rustix::fs::Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::NOTDIR) => return Ok(None),
        Err(Errno::LOOP) => return Err(replaced()),
        Err(e) => return Err(Refusal::errno(rel, e)),
    };
    let stat = |fd: BorrowedFd<'_>| {
        rustix::fs::fstat(fd)
            .map(|s| Disk::of(&s))
            .map_err(|e| Refusal::errno(rel, e))
    };
    let before = stat(fd.as_fd())?;
    if before.kind() != FileType::RegularFile
        || before.id() != disk.id()
        || before.size != disk.size
    {
        return Err(replaced());
    }
    let mut file = std::fs::File::from(fd);
    let mut scan = Scan {
        inner: (&mut file).take(disk.size),
        carriage_return: false,
    };
    let id = gix::objs::compute_stream_hash(
        repo.object_hash(),
        gix::objs::Kind::Blob,
        &mut scan,
        disk.size,
        &mut gix::progress::Discard,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .map_err(|e| Refusal::io(rel, &io::Error::other(e)))?;
    let carriage_return = scan.carriage_return;
    let after = stat(file.as_fd())?;
    if (after.size, after.mtime, after.ctime) != (before.size, before.mtime, before.ctime) {
        return Err(replaced());
    }
    Ok(Some((id, carriage_return)))
}

#[cfg(test)]
type Swap = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// A test's swap, run with a tracked file's path just before it's
    /// opened to be hashed (the design note's seam 4).
    pub(crate) static BEFORE_HASH: std::cell::RefCell<Option<Swap>> =
        const { std::cell::RefCell::new(None) };
}

/// A reader that notes whether a carriage return passed through it.
struct Scan<R> {
    inner: R,
    carriage_return: bool,
}

impl<R: io::Read> io::Read for Scan<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.carriage_return |= buf[..n].contains(&b'\r');
        Ok(n)
    }
}

/// Where a worktree path sits against the paths a [`walk::walk`] is asked
/// about, as its caller matches them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Nothing asked about is at or under it: never read.
    Outside,
    /// A folder above a path asked about: read only for that path.
    Above,
    /// Asked about: it, and everything under it, counts.
    Under,
}

/// The worktree's index, read in-process, or `None` for one this module
/// doesn't read: a sparse index, an intent-to-add entry or a submodule.
/// Read as [`read_index_with`] reads it, unbudgeted.
pub(crate) fn read_index(
    repo: &gix::Repository,
    checkout: &crate::Checkout,
) -> io::Result<Option<gix::index::File>> {
    let mut spent = Spent::new(Budget::UNLIMITED);
    match read_index_with(repo, checkout, false, &mut spent) {
        Ok(index) => Ok(Some(index)),
        Err(Refusal::Unanswered { .. }) => Ok(None),
        Err(refused) => Err(refused.into()),
    }
}

/// [`read_index`] under `spent`, naming the layout it doesn't read; an
/// intent-to-add entry is read when `intent_to_add` is set. The index is an
/// administrative file: opened by path, never through a link on its last
/// component and never waiting on a FIFO, `fstat`-checked as a regular file,
/// and its entry count, from its header, charged before gix decodes it. gix
/// reads the descriptor that was checked (through `/dev/fd`). A split
/// index's shared parts are checked and charged the same way, then read by
/// path, since gix finds the shared part beside the index: a swap in that
/// window is a hostile turn's, outside the threat model.
pub(crate) fn read_index_with(
    repo: &gix::Repository,
    checkout: &crate::Checkout,
    intent_to_add: bool,
    spent: &mut Spent,
) -> Result<gix::index::File, Refusal> {
    read_index_found(repo, checkout, intent_to_add, spent).map(|(index, _)| index)
}

/// [`read_index_with`], and whether its open found an index file: `false`
/// when there was none, and the index answered is empty.
pub(crate) fn read_index_found(
    repo: &gix::Repository,
    checkout: &crate::Checkout,
    intent_to_add: bool,
    spent: &mut Spent,
) -> Result<(gix::index::File, bool), Refusal> {
    let (index, present) = decode_index(repo, checkout, spent)?;
    let layout = |layout| Refusal::unanswered(layout, Path::new("index"));
    let entries = index.entries();
    if entries.iter().any(|e| e.mode == Mode::COMMIT) {
        return Err(layout(Layout::Submodule));
    }
    if !intent_to_add
        && entries
            .iter()
            .any(|e| e.flags.contains(Flags::INTENT_TO_ADD))
    {
        return Err(layout(Layout::IntentToAdd));
    }
    Ok((index, present))
}

/// The shared index decoder, with sparse directories refused because they
/// stand in for paths that aren't listed in the index.
pub(crate) fn decode_index(
    repo: &gix::Repository,
    checkout: &Checkout,
    spent: &mut Spent,
) -> Result<(gix::index::File, bool), Refusal> {
    let path = checkout.git_dir.join("index");
    let unreadable = |e: &dyn std::fmt::Display| Refusal::Unreadable {
        at: path.clone(),
        kind: io::ErrorKind::InvalidData,
        why: format!("the index can't be read: {e}"),
    };
    let Some(fd) = admin_file(&path)? else {
        let empty = gix::index::State::new(repo.object_hash());
        return Ok((gix::index::File::from_state(empty, path), false));
    };
    let mut entries = index_header(&fd, &path)?;
    let mut shared = 0;
    let listing = shared_indexes(checkout).map_err(|e| Refusal::io(&path, &e))?;
    for found in listing {
        let name = found.map_err(|e| Refusal::io(&path, &e))?;
        let part = checkout.git_dir.join(name);
        if let Some(fd) = admin_file(&part)? {
            shared = shared.max(index_header(&fd, &part)?);
        }
    }
    entries = entries.saturating_add(shared);
    spent.index_entries(entries, Path::new("index"))?;
    let (from, options) = (repo.object_hash(), gix::index::decode::Options::default());
    let index = if shared == 0 {
        let checked = PathBuf::from(format!("/dev/fd/{}", fd.as_raw_fd()));
        let mut index = gix::index::File::at(&checked, from, false, options);
        if let Ok(index) = &mut index {
            index.set_path(&path);
        }
        index
    } else {
        gix::index::File::at(&path, from, false, options)
    }
    .map_err(|e| unreadable(&e))?;
    if index.is_sparse() {
        return Err(Refusal::unanswered(Layout::SparseIndex, Path::new("index")));
    }
    Ok((index, true))
}

/// Names of shared index files in Git's administrative directory. Callers
/// choose how to handle an individual directory entry error.
pub(crate) fn shared_indexes(
    checkout: &crate::Checkout,
) -> io::Result<impl Iterator<Item = io::Result<std::ffi::OsString>>> {
    let listing = std::fs::read_dir(&checkout.git_dir)?;
    Ok(listing.filter_map(|entry| match entry {
        Err(e) => Some(Err(e)),
        Ok(entry) => {
            let name = entry.file_name();
            name.as_bytes()
                .starts_with(b"sharedindex.")
                .then_some(Ok(name))
        }
    }))
}

/// An administrative file opened by path, never through a link on its last
/// component and never waiting on a FIFO, and checked as a regular file;
/// `None` when it's missing.
pub(crate) fn admin_file(path: &Path) -> Result<Option<OwnedFd>, Refusal> {
    let not_plain = || Refusal::Unreadable {
        at: path.to_path_buf(),
        kind: io::ErrorKind::InvalidData,
        why: "it isn't a regular file, so it isn't read".into(),
    };
    let fd = match rustix::fs::openat(CWD, path, FILE, rustix::fs::Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(not_plain()),
        Err(e) => return Err(Refusal::errno(path, e)),
    };
    let stat = rustix::fs::fstat(&fd).map_err(|e| Refusal::errno(path, e))?;
    if Disk::of(&stat).kind() != FileType::RegularFile {
        return Err(not_plain());
    }
    Ok(Some(fd))
}

/// The entry count an index file's header gives (`DIRC`, version, count),
/// read before anything else of it; 0 for a header gix will refuse.
fn index_header(fd: &OwnedFd, path: &Path) -> Result<u64, Refusal> {
    let mut header = [0u8; 12];
    let mut read = 0;
    while read < header.len() {
        match rustix::io::pread(fd, &mut header[read..], read as u64) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(Errno::INTR) => {}
            Err(e) => return Err(Refusal::errno(path, e)),
        }
    }
    if read < header.len() || &header[..4] != b"DIRC" {
        return Ok(0);
    }
    Ok(u64::from(u32::from_be_bytes([
        header[8], header[9], header[10], header[11],
    ])))
}

/// Where git attributes may apply. git reads them, for the reads this
/// answers, from `info/attributes` and from each `.gitattributes` in the
/// worktree or the index (mdkg's git runs leave out the system and global
/// files). Any of them may convert a file before git compares it.
#[derive(Default)]
pub(crate) struct Attributes {
    /// `info/attributes` may set a converting attribute on any path
    /// ([`may_convert`]).
    everywhere: bool,
    /// Folders whose `.gitattributes` the index lists ("" for the top).
    listed: HashSet<PathBuf>,
    /// Folders looked at in the worktree: whether `.gitattributes` is there.
    seen: HashMap<PathBuf, bool>,
}

/// The most of `info/attributes` read to tell; a larger one may convert.
const INFO_ATTRIBUTES_CAP: u64 = 1 << 20;

/// Whether the attributes file at `path` may set an attribute that
/// converts a file before git compares it ([`converts`]). A file that isn't
/// a plain one it can read whole may. No file: nothing converts.
fn may_convert(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Err(e) if missing(&e) => return false,
        Err(_) => return true,
        Ok(m) if !m.is_file() || m.len() > INFO_ATTRIBUTES_CAP => return true,
        Ok(_) => {}
    }
    let Ok(text) = std::fs::read(path) else {
        return true;
    };
    converts(&text)
}

/// [`may_convert`] for the `.gitattributes` in `folder`, which exists:
/// opened from the folder's descriptor, never through a link (a link may),
/// never waiting on a FIFO, and read no further than the cap. Out of
/// descriptors is an error (the read's own refusal), never "it may".
fn may_convert_at(folder: BorrowedFd<'_>) -> io::Result<bool> {
    let fd = match rustix::fs::openat(folder, ".gitattributes", FILE, rustix::fs::Mode::empty()) {
        Ok(fd) => fd,
        Err(e @ (Errno::MFILE | Errno::NFILE)) => return Err(e.into()),
        Err(_) => return Ok(true),
    };
    let plain = rustix::fs::fstat(&fd).is_ok_and(|s| {
        let disk = Disk::of(&s);
        disk.kind() == FileType::RegularFile && disk.size <= INFO_ATTRIBUTES_CAP
    });
    if !plain {
        return Ok(true);
    }
    let mut text = Vec::new();
    match std::fs::File::from(fd)
        .take(INFO_ATTRIBUTES_CAP + 1)
        .read_to_end(&mut text)
    {
        Ok(n) if n as u64 <= INFO_ATTRIBUTES_CAP => Ok(converts(&text)),
        _ => Ok(true),
    }
}

/// Whether attributes `text` may set an attribute that converts a file
/// before git compares it. Only lines that set `merge`,
/// `conflict-marker-size` or `diff` (a merge or diff driver, read only when
/// git merges or shows a diff) are known not to; any other attribute, a
/// macro (`[attr]`) or a quoted pattern may.
fn converts(text: &[u8]) -> bool {
    text.split(|b| *b == b'\n').any(|line| {
        let line = line.trim_ascii();
        if line.is_empty() || line.starts_with(b"#") {
            return false;
        }
        if line.starts_with(b"\"") || line.starts_with(b"[attr]") {
            return true;
        }
        let mut words = line
            .split(u8::is_ascii_whitespace)
            .filter(|w| !w.is_empty());
        words.next();
        words.any(|attr| {
            let attr = attr
                .strip_prefix(b"-")
                .or_else(|| attr.strip_prefix(b"!"))
                .unwrap_or(attr);
            let name = attr.split(|b| *b == b'=').next().unwrap_or(attr);
            !matches!(name, b"merge" | b"conflict-marker-size" | b"diff")
        })
    })
}

impl Attributes {
    /// Where attributes may apply in `checkout`, whose index is `index`.
    pub(crate) fn of(checkout: &crate::Checkout, index: &gix::index::File) -> Attributes {
        let mut attributes = Attributes {
            everywhere: may_convert(&checkout.common.join("info").join("attributes")),
            ..Attributes::default()
        };
        for entry in index.entries() {
            let name: &[u8] = entry.path(index).as_ref();
            if name == b".gitattributes" || name.ends_with(b"/.gitattributes") {
                let rel = path_of(name);
                let dir = rel.parent().map(Path::to_path_buf).unwrap_or_default();
                attributes.listed.insert(dir);
            }
        }
        attributes
    }

    /// Whether attributes that may convert apply to `rel`: from `info`, or
    /// from a `.gitattributes` in its folder or any folder above it, whose
    /// worktree copy may convert ([`may_convert`]) or which only the index
    /// holds.
    pub(crate) fn may_apply(&mut self, top: &Path, rel: &Path) -> io::Result<bool> {
        self.may_apply_with(rel, |d| {
            let file = top.join(d).join(".gitattributes");
            match std::fs::symlink_metadata(&file) {
                Ok(_) => Ok(Some(may_convert(&file))),
                Err(e) if missing(&e) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    /// [`Self::may_apply`] through `folders`, which hold `rel`'s folders
    /// open: each `.gitattributes` is looked at from its folder's
    /// descriptor ([`may_convert_at`]).
    fn may_apply_at(&mut self, folders: &Folders, rel: &Path) -> io::Result<bool> {
        self.may_apply_with(rel, |d| {
            let folder = folders.at(d.components().count());
            match rustix::fs::statat(folder, ".gitattributes", AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(Some(may_convert_at(folder)?)),
                Err(Errno::NOENT) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
    }

    /// The walk up `rel`'s folders both reads share. `probe` tells whether
    /// a folder's worktree `.gitattributes` may convert, or `None` when the
    /// worktree has none.
    fn may_apply_with(
        &mut self,
        rel: &Path,
        mut probe: impl FnMut(&Path) -> io::Result<Option<bool>>,
    ) -> io::Result<bool> {
        if self.everywhere {
            return Ok(true);
        }
        let mut dir = rel.parent();
        while let Some(d) = dir {
            let here = match self.seen.get(d) {
                Some(here) => *here,
                None => {
                    // git reads a folder's `.gitattributes` from the
                    // worktree, and from the index only when the worktree
                    // has none.
                    let here = probe(d)?.unwrap_or_else(|| self.listed.contains(d));
                    self.seen.insert(d.to_path_buf(), here);
                    here
                }
            };
            if here {
                return Ok(true);
            }
            dir = d.parent();
        }
        Ok(false)
    }
}

pub(crate) fn path_of(name: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(name))
}

/// An index entry's kind, as a tree records it.
pub(crate) fn kind_of(mode: Mode) -> io::Result<EntryKind> {
    mode.to_tree_entry_mode()
        .map(|m| m.kind())
        .ok_or_else(|| failure(format!("an index entry has mode {:o}", mode.bits())))
}

pub(crate) fn missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Whether every folder above `rel` is a real folder, not a link or a
/// file: git reads a path under a link as removed. Each folder is looked at
/// once per read.
pub(crate) fn plain_parents(
    top: &Path,
    rel: &Path,
    dirs: &mut HashMap<PathBuf, bool>,
) -> io::Result<bool> {
    let mut parent = PathBuf::new();
    let mut parts = rel.components().peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        parent.push(part);
        let plain = match dirs.get(&parent) {
            Some(plain) => *plain,
            None => {
                let plain = match std::fs::symlink_metadata(top.join(&parent)) {
                    Ok(meta) => meta.file_type().is_dir(),
                    Err(e) if missing(&e) => false,
                    Err(e) => return Err(e),
                };
                dirs.insert(parent.clone(), plain);
                plain
            }
        };
        if !plain {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the file's stat data is the entry's, as git compares it (all of
/// mtime, ctime, inode, owner and size; nanoseconds when the entry
/// records them), and the entry was written before the index: an entry
/// as new as its index may hide a change made in the same moment, so it
/// is read. Comparing more than git does only reads more files.
fn stat_clean(stat: &gix::index::entry::Stat, disk: &Disk, racy_after: (i64, u32)) -> bool {
    let time = |entry: gix::index::entry::stat::Time, (secs, nsecs): (i64, i64)| {
        entry.secs == secs as u32 && (entry.nsecs == 0 || entry.nsecs == nsecs as u32)
    };
    // Seconds only: as racy as git built without nanoseconds would judge.
    let racy = i64::from(stat.mtime.secs) >= racy_after.0;
    !racy
        && time(stat.mtime, disk.mtime)
        && time(stat.ctime, disk.ctime)
        && stat.ino == disk.ino as u32
        && stat.uid == disk.uid
        && stat.gid == disk.gid
        && stat.size == disk.size as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only merge and diff drivers convert nothing; everything else, or
    /// what can't be read plainly, may.
    #[test]
    fn only_merge_and_diff_attributes_never_convert() {
        let s = fixture("sha1");
        let file = s.0.join("attributes");
        assert!(!may_convert(&file), "no file");
        for (text, converts) in [
            ("", false),
            ("# comment\n\n/.mdkg/work/*.md merge=mdkg-node\n", false),
            ("*.md -merge !diff conflict-marker-size=9\n*.png\n", false),
            ("*.md merge=x text\n", true),
            ("*.md eol=lf\n", true),
            ("*.id ident\n", true),
            ("*.bin binary\n", true),
            ("[attr]mine merge=x\n", true),
            ("\"a b.md\" merge=x\n", true),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(may_convert(&file), converts, "{text:?}");
        }
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(may_convert(&file), "a folder");
    }
    use std::process::Command;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn run(dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap()
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = run(dir, args);
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// Git's names from one `-z` read, sorted and each once.
    fn names(dir: &Path, args: &[&str]) -> Vec<PathBuf> {
        let out = run(dir, args);
        assert!(out.status.success(), "git {args:?}: {out:?}");
        let mut names: Vec<PathBuf> = out
            .stdout
            .split(|b| *b == 0)
            .filter(|n| !n.is_empty())
            .map(path_of)
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// The answer git gives, from the commands repair status runs.
    fn git_answer(dir: &Path) -> Tracked {
        let flags = run(dir, &["ls-files", "--cached", "-v", "-z"]);
        let mut flagged: Vec<PathBuf> = flags
            .stdout
            .split(|b| *b == 0)
            .filter(|e| e.len() > 2 && (e[0].is_ascii_lowercase() || e[0] == b'S'))
            .map(|e| path_of(&e[2..]))
            .collect();
        flagged.sort();
        flagged.dedup();
        Tracked {
            staged: names(
                dir,
                &[
                    "diff",
                    "--no-renames",
                    "--cached",
                    "--name-only",
                    "-z",
                    "HEAD",
                    "--",
                ],
            ),
            unstaged: names(dir, &["diff", "--no-renames", "--name-only", "-z", "--"]),
            flagged,
            head: names(dir, &["ls-tree", "-r", "--name-only", "-z", "HEAD"]),
            cached: names(dir, &["ls-files", "--cached", "-z"]),
        }
    }

    fn sorted(mut t: Tracked) -> Tracked {
        for list in [
            &mut t.staged,
            &mut t.unstaged,
            &mut t.flagged,
            &mut t.head,
            &mut t.cached,
        ] {
            list.sort();
            let before = list.len();
            list.dedup();
            assert_eq!(list.len(), before, "a path named twice");
        }
        t
    }

    /// The in-process answer for git's exact status, read with nothing
    /// started; `None` for a layout it leaves to its caller.
    fn ours(dir: &Path) -> Option<Tracked> {
        match read(dir, Conversion::Exact, &Budget::DEFAULT) {
            Ok(t) => Some(t),
            Err(Refusal::Unanswered { .. }) => None,
            Err(e) => panic!("{e}"),
        }
    }

    /// [`tracked`] of `dir`, freshly checked, sorted, with nothing started.
    fn read(dir: &Path, conversion: Conversion, budget: &Budget) -> Result<Tracked, Refusal> {
        crate::with_worktree_trust(&crate::WorktreeTrust::default(), || {
            crate::fresh_reads();
            let checkout = crate::checked_worktree(dir).unwrap();
            let before = (crate::children::spawned_here(), crate::git_runs());
            let answer = tracked(&checkout, conversion, budget);
            assert_eq!(
                (crate::children::spawned_here(), crate::git_runs()),
                before,
                "nothing started"
            );
            answer.map(sorted)
        })
    }

    #[track_caller]
    fn same_as_git(dir: &Path, step: &str) -> Tracked {
        let want = git_answer(dir);
        let got = ours(dir).unwrap_or_else(|| panic!("{step}: read in-process"));
        assert_eq!(got, want, "{step}");
        got
    }

    fn fixture(format: &str) -> Scratch {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mdkg-git-status-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        git(
            &dir,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ],
        );
        for (path, text) in [
            ("a.md", "a\n"),
            ("b.md", "b\n"),
            ("same.md", "same\n"),
            ("flag.md", "flag\n"),
            ("skip.md", "skip\n"),
            ("sub/c.md", "c\n"),
            ("sub/d.md", "d\n"),
            ("dir/e.md", "e\n"),
            ("dir/deep/f.md", "f\n"),
            ("run.sh", "#!/bin/sh\n"),
            ("crlf.txt", "one\r\ntwo\r\n"),
        ] {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        std::os::unix::fs::symlink("a.md", dir.join("link")).unwrap();
        set_mode(&dir.join("run.sh"), 0o755);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        Scratch(dir)
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_worktree_s_changes_are_read_as_git_reads_them_without_starting_it() {
        for format in ["sha1", "sha256"] {
            changes_as_git_reads_them(format);
        }
    }

    fn changes_as_git_reads_them(format: &str) {
        let s = fixture(format);
        let dir = s.0.as_path();
        let clean = same_as_git(dir, "clean");
        assert!(clean.staged.is_empty() && clean.unstaged.is_empty());
        assert_eq!(clean.head.len(), 12);

        // Each kind of worktree change, written in the index's second, so
        // the stat data of some can't be trusted.
        std::fs::write(dir.join("a.md"), "z\n").unwrap(); // same size
        std::fs::write(dir.join("sub/c.md"), "longer\n").unwrap();
        std::fs::remove_file(dir.join("b.md")).unwrap();
        set_mode(&dir.join("run.sh"), 0o644);
        set_mode(&dir.join("sub/d.md"), 0o755);
        std::fs::remove_file(dir.join("link")).unwrap();
        std::fs::write(dir.join("link"), "a.md").unwrap();
        // Touched, contents unchanged: not a change.
        std::fs::write(dir.join("same.md"), "same\n").unwrap();
        // A file under a link is gone, as git reads it.
        std::fs::rename(dir.join("dir"), dir.join("dir.real")).unwrap();
        std::os::unix::fs::symlink("dir.real", dir.join("dir")).unwrap();
        let dirty = same_as_git(dir, "dirty worktree");
        assert_eq!(dirty.unstaged.len(), 8, "{dirty:?}");

        // A file a folder took the place of; untracked files don't count.
        std::fs::remove_file(dir.join("sub/c.md")).unwrap();
        std::fs::create_dir(dir.join("sub/c.md")).unwrap();
        std::fs::write(dir.join("sub/c.md/inner.md"), "i\n").unwrap();
        std::fs::write(dir.join("untracked.md"), "u\n").unwrap();
        same_as_git(dir, "a folder in a file's place");

        // Flags hide worktree changes, and are listed.
        std::fs::write(dir.join("flag.md"), "changed\n").unwrap();
        std::fs::remove_file(dir.join("skip.md")).unwrap();
        git(dir, &["update-index", "--assume-unchanged", "flag.md"]);
        git(dir, &["update-index", "--skip-worktree", "skip.md"]);
        let flagged = same_as_git(dir, "flags");
        assert_eq!(
            flagged.flagged,
            [PathBuf::from("flag.md"), "skip.md".into()]
        );

        // Staged changes: an edit, a new file, a removal from the index.
        std::fs::write(dir.join("new.md"), "n\n").unwrap();
        git(dir, &["add", "a.md", "new.md"]);
        git(dir, &["rm", "-q", "--cached", "sub/d.md"]);
        let staged = same_as_git(dir, "staged");
        assert_eq!(staged.staged.len(), 3, "{staged:?}");

        // A later second: stat data is trusted, and still agrees.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        // Exits 1 while files differ: only its rewrite of the index counts.
        run(dir, &["update-index", "--refresh", "-q"]);
        same_as_git(dir, "after a refresh");
        std::fs::write(dir.join("same.md"), "SAME\n").unwrap();
        same_as_git(dir, "an edit after the index was written");

        // Every tracked file gone.
        for path in git_answer(dir).cached {
            let full = dir.join(&path);
            if std::fs::symlink_metadata(&full).is_ok_and(|m| !m.is_dir()) {
                std::fs::remove_file(full).unwrap();
            }
        }
        same_as_git(dir, "missing files");

        // No index at all: everything HEAD has is staged as removed.
        std::fs::remove_file(dir.join(".git/index")).unwrap();
        let empty = same_as_git(dir, "no index");
        assert_eq!(empty.staged.len(), 12);
    }

    #[test]
    fn a_merge_in_progress_is_read_as_git_reads_it() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        git(dir, &["switch", "-q", "-c", "side"]);
        std::fs::write(dir.join("a.md"), "side\n").unwrap();
        std::fs::remove_file(dir.join("b.md")).unwrap();
        std::fs::write(dir.join("sub/c.md"), "side c\n").unwrap();
        git(dir, &["commit", "-qam", "side"]);
        git(dir, &["switch", "-q", "main"]);
        std::fs::write(dir.join("a.md"), "main\n").unwrap();
        std::fs::write(dir.join("b.md"), "main b\n").unwrap();
        std::fs::write(dir.join("dir/e.md"), "main e\n").unwrap();
        git(dir, &["commit", "-qam", "main"]);
        assert!(!run(dir, &["merge", "-q", "side"]).status.success());
        let merging = same_as_git(dir, "mid-merge");
        assert!(
            merging.staged.contains(&PathBuf::from("a.md")),
            "{merging:?}"
        );
        assert!(
            merging.unstaged.contains(&PathBuf::from("b.md")),
            "{merging:?}"
        );
        std::fs::write(dir.join("a.md"), "resolved\n").unwrap();
        git(dir, &["add", "a.md"]);
        same_as_git(dir, "one path resolved");
    }

    #[test]
    fn what_git_may_convert_or_this_doesn_t_read_goes_to_git() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        // A tracked file with carriage returns, unchanged, reads in-process.
        same_as_git(dir, "clean");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(dir.join("crlf.txt"), "one\r\ntwo\r\nthree\r\n").unwrap();
        assert_eq!(ours(dir), None, "a changed file with a carriage return");
        std::fs::write(dir.join("crlf.txt"), "one\r\ntwo\r\n").unwrap();
        same_as_git(dir, "the same carriage returns again");

        std::fs::write(dir.join("ita.md"), "i\n").unwrap();
        git(dir, &["add", "-N", "ita.md"]);
        // As git answers it: unstaged, never staged.
        let ita = same_as_git(dir, "an intent-to-add entry");
        assert!(ita.unstaged.contains(&PathBuf::from("ita.md")), "{ita:?}");
        assert!(!ita.staged.contains(&PathBuf::from("ita.md")), "{ita:?}");
        git(dir, &["rm", "-q", "--cached", "ita.md"]);
        same_as_git(dir, "no intent-to-add entry");

        // The repository's own attributes: files whose stat data is
        // trusted read in-process; a file that must be read goes to git.
        std::fs::write(dir.join(".git/info/attributes"), "*.md text\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        run(dir, &["update-index", "--refresh", "-q"]);
        same_as_git(dir, "the repository's own attributes, nothing to read");
        std::fs::write(dir.join("a.md"), "a\n").unwrap();
        assert_eq!(ours(dir), None, "a file to read under its own attributes");
        // Only a merge driver selected: nothing converts, so in-process.
        std::fs::write(
            dir.join(".git/info/attributes"),
            "# mdkg\n/a.md merge=mdkg-node\n*.md -diff conflict-marker-size=9\n",
        )
        .unwrap();
        same_as_git(dir, "attributes that only select merge and diff drivers");
        std::fs::write(dir.join(".git/info/attributes"), "*.md merge=x eol=lf\n").unwrap();
        // Another size, so its stat data can't pass for the entry's.
        std::fs::write(dir.join("a.md"), "a, changed\n").unwrap();
        assert_eq!(
            ours(dir),
            None,
            "a converting attribute beside a merge driver"
        );
        std::fs::write(dir.join("a.md"), "a\n").unwrap();
        std::fs::remove_file(dir.join(".git/info/attributes")).unwrap();

        git(dir, &["config", "core.symlinks", "false"]);
        assert_eq!(ours(dir), None, "symbolic links switched off");
        git(dir, &["config", "--unset", "core.symlinks"]);

        // A split index is read whole, its shared part included.
        git(dir, &["update-index", "--split-index"]);
        std::fs::write(dir.join("b.md"), "split\n").unwrap();
        git(dir, &["add", "b.md"]);
        same_as_git(dir, "a split index");
        git(dir, &["update-index", "--no-split-index"]);
        same_as_git(dir, "a whole index again");

        git(dir, &["commit", "-qm", "split"]);
        // `checkout --orphan` keeps the index, so every entry is new.
        git(dir, &["checkout", "-q", "--orphan", "unborn"]);
        // An unborn HEAD is the empty tree, as `git diff --cached` (no
        // HEAD named) and `git status` read it.
        let unborn = ours(dir).expect("an unborn HEAD reads in process");
        let staged = names(
            dir,
            &["diff", "--no-renames", "--cached", "--name-only", "-z"],
        );
        assert!(!staged.is_empty());
        assert_eq!(unborn.staged, staged, "staged");
        assert_eq!(unborn.staged, unborn.cached, "every index path is new");
        assert!(unborn.head.is_empty(), "{unborn:?}");
        let unstaged = names(dir, &["diff", "--no-renames", "--name-only", "-z", "--"]);
        assert_eq!(unborn.unstaged, unstaged, "unstaged");
    }

    /// In a lease audit, a file whose answer depends on git's conversion
    /// counts as changed, a safe over-report, where git's exact answer
    /// refuses. A top-level `.gitattributes` sets `whitespace=` on some
    /// paths. This reader can't rule out conversion, so every stat-dirty
    /// file counts.
    #[test]
    fn a_conversion_dependent_change_counts_as_changed_in_a_lease_audit() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        std::fs::write(
            dir.join(".gitattributes"),
            "sdks/typescript/src/**/*_pb.ts whitespace=-blank-at-eof\n",
        )
        .unwrap();
        git(dir, &["add", ".gitattributes"]);
        git(dir, &["commit", "-qm", "attributes"]);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        run(dir, &["update-index", "--refresh", "-q"]);
        let clean = read(dir, Conversion::Changed, &Budget::DEFAULT).unwrap();
        assert_eq!(clean.unstaged, Vec::<PathBuf>::new(), "stat data trusted");
        // Rewritten unchanged (git: no change), and edited (git: a change).
        std::fs::write(dir.join("a.md"), "a\n").unwrap();
        std::fs::write(dir.join("sub/c.md"), "c, edited\n").unwrap();
        assert!(git_answer(dir).unstaged == [PathBuf::from("sub/c.md")]);
        assert!(matches!(
            read(dir, Conversion::Exact, &Budget::DEFAULT),
            Err(Refusal::Unanswered {
                layout: Layout::Conversion,
                ..
            })
        ));
        let audit = read(dir, Conversion::Changed, &Budget::DEFAULT).unwrap();
        assert_eq!(
            audit.unstaged,
            [PathBuf::from("a.md"), "sub/c.md".into()],
            "both count as changed, never a refusal"
        );
        // A changed file holding a carriage return, too.
        std::fs::remove_file(dir.join(".gitattributes")).unwrap();
        git(dir, &["rm", "-q", "--cached", ".gitattributes"]);
        git(dir, &["commit", "-qm", "no attributes"]);
        git(dir, &["reset", "-q", "--hard"]);
        std::fs::write(dir.join("crlf.txt"), "one\r\nthree\r\n").unwrap();
        assert_eq!(ours(dir), None, "exact: refused");
        let audit = read(dir, Conversion::Changed, &Budget::DEFAULT).unwrap();
        assert_eq!(audit.unstaged, [PathBuf::from("crlf.txt")]);
    }

    /// A repository holding `files` (path, contents), committed.
    fn repo_with(files: &[(&str, &str)]) -> Scratch {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mdkg-git-budget-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        crate::test_git::init(&dir, "main");
        for (path, text) in files {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        Scratch(dir)
    }

    /// One deterministic budget over the whole read. Each limit admits
    /// exactly its units and refuses one past it, by name: a large
    /// stat-dirty file at its hashed bytes, the names answered, the index
    /// and HEAD tree entries read, and the folders opened.
    #[test]
    fn the_read_refuses_one_unit_past_each_budget_limit() {
        let refused = |dir: &Path, budget: Budget| match read(dir, Conversion::Exact, &budget) {
            Err(Refusal::Incomplete { limit, .. }) => Some(limit),
            Ok(_) => None,
            Err(e) => panic!("{e}"),
        };
        let big = repo_with(&[("big.bin", &"x".repeat(4096))]);
        // Another size: hashed whatever the stat data says.
        std::fs::write(big.0.join("big.bin"), "y".repeat(5000)).unwrap();
        let at = |hashed_bytes| Budget {
            hashed_bytes,
            ..Budget::DEFAULT
        };
        assert_eq!(refused(&big.0, at(5000)), None);
        assert_eq!(refused(&big.0, at(4999)), Some(Limit::HashedBytes));

        let two = repo_with(&[("a.md", "a\n"), ("b.md", "b\n")]);
        std::fs::write(two.0.join("a.md"), "a, edited\n").unwrap();
        std::fs::write(two.0.join("b.md"), "b, edited\n").unwrap();
        let names = |names| Budget {
            names,
            ..Budget::DEFAULT
        };
        assert_eq!(refused(&two.0, names(2)), None);
        assert_eq!(refused(&two.0, names(1)), Some(Limit::Names));
        // Two index entries, then two tree entries.
        let entries = |index_entries| Budget {
            index_entries,
            ..Budget::DEFAULT
        };
        assert_eq!(refused(&two.0, entries(4)), None);
        assert_eq!(refused(&two.0, entries(3)), Some(Limit::IndexEntries));
        assert_eq!(refused(&two.0, entries(1)), Some(Limit::IndexEntries));

        let deep = repo_with(&[("a/b/f.md", "f\n")]);
        let depth = |depth| Budget {
            depth,
            ..Budget::DEFAULT
        };
        assert_eq!(refused(&deep.0, depth(2)), None);
        assert_eq!(refused(&deep.0, depth(1)), Some(Limit::Depth));
    }

    /// A worktree removed and re-added at the same path is a new folder. A
    /// read through the check made before refuses as `Moved`; `tracked`
    /// drops that check, checks once more and answers. The strict reader's
    /// own check records the same top identity.
    #[test]
    fn a_recreated_worktree_is_checked_again_and_answers() {
        let s = fixture("sha1");
        let main = s.0.as_path();
        let wt = main.join("wt");
        let old = main.join("old");
        git(
            main,
            &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()],
        );
        crate::with_worktree_trust(&crate::WorktreeTrust::default(), || {
            crate::fresh_reads();
            let stale = crate::checked_worktree(&wt).unwrap();
            assert_eq!(
                committed::located(&wt).unwrap().top_id,
                stale.top_id,
                "the strict reader's identity"
            );
            // The old folder stays, so the new one can't reuse its inode.
            std::fs::rename(&wt, &old).unwrap();
            git(main, &["worktree", "prune"]);
            git(
                main,
                &["worktree", "add", "-q", wt.to_str().unwrap(), "side"],
            );
            std::fs::write(wt.join("a.md"), "edited in the new worktree\n").unwrap();
            let mut spent = Spent::new(Budget::DEFAULT);
            assert!(matches!(
                tracked_in(&stale, Conversion::Exact, &mut spent),
                Err(Refusal::Moved { .. })
            ));
            let answer = tracked(&stale, Conversion::Exact, &Budget::DEFAULT).unwrap();
            assert_eq!(sorted(answer), git_answer(&wt));
            assert_ne!(crate::checked_worktree(&wt).unwrap().top_id, stale.top_id);
        });
    }

    #[test]
    fn a_file_git_reads_through_its_attributes_is_never_read_as_changed() {
        let s = repo_with(&[(".gitattributes", "*.id ident\n"), ("v.id", "$Id$\n")]);
        let dir = s.0.as_path();
        // Checked out again, the file holds its expanded id.
        let id = dir.join("v.id");
        std::fs::remove_file(&id).unwrap();
        git(dir, &["checkout", "--", "v.id"]);
        let expanded = std::fs::read(&id).unwrap();
        assert!(expanded.starts_with(b"$Id: "), "{expanded:?}");

        // Both cached mtimes must predate the index for status to trust them.
        let old = std::time::UNIX_EPOCH;
        let file = std::fs::File::open(&id).unwrap();
        file.set_modified(old).unwrap();
        std::fs::File::open(dir.join(".gitattributes"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        git(dir, &["update-index", "--refresh", "-q"]);
        let status = || read(dir, Conversion::Exact, &Budget::DEFAULT);
        assert!(status().unwrap().unstaged.is_empty());

        // Touch only v.id. Check the refusal before Git's diff can refresh
        // its cached stat after comparing the contracted contents.
        file.set_modified(old + std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            status(),
            Err(Refusal::Unanswered {
                layout: Layout::Conversion,
                at: PathBuf::from("v.id"),
            })
        );
        git(dir, &["diff", "--quiet", "--", "v.id"]);
    }

    #[test]
    fn an_untracked_attributes_file_counts_for_the_folders_under_it() {
        let s = repo_with(&[("a.md", "a\n"), ("sub/c.md", "c\n")]);
        let dir = s.0.as_path();
        let inside = PathBuf::from("sub/c.md");
        let outside = PathBuf::from("a.md");
        let attributes = PathBuf::from("sub/.gitattributes");
        let read_status = || read(dir, Conversion::Exact, &Budget::DEFAULT);
        let conversion = Err(Refusal::Unanswered {
            layout: Layout::Conversion,
            at: inside.clone(),
        });

        // Record an mtime older than the index so the untouched file below
        // the attributes is stat-clean even when the fixture was just made.
        std::fs::File::open(dir.join(&inside))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        git(dir, &["update-index", "--refresh", "-q"]);
        std::fs::write(dir.join(&attributes), "*.md text\n").unwrap();
        std::fs::write(dir.join(&outside), "outside edit\n").unwrap();
        assert_eq!(
            read_status().unwrap().unstaged,
            std::slice::from_ref(&outside)
        );

        // A different size forces a content check even after Git refreshes
        // the index while staging the attributes file below.
        std::fs::write(dir.join(&inside), "inside edit\n").unwrap();
        assert_eq!(read_status(), conversion, "untracked converting attributes");
        // One that only names a merge driver converts nothing, tracked or
        // not; tracked and gone from the worktree, git reads the index's.
        std::fs::write(dir.join(&attributes), "/*.md merge=mine\n").unwrap();
        let edited = [outside, inside];
        assert_eq!(read_status().unwrap().unstaged, edited);
        git(dir, &["add", "sub/.gitattributes"]);
        let tracked = read_status().unwrap();
        assert_eq!(tracked.unstaged, edited);
        assert_eq!(tracked.staged, std::slice::from_ref(&attributes));
        std::fs::remove_file(dir.join(&attributes)).unwrap();
        assert_eq!(read_status(), conversion, "attributes only the index holds");
    }

    #[test]
    fn a_fifo_in_the_index_s_place_is_refused_without_blocking() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        std::fs::remove_file(dir.join(".git/index")).unwrap();
        let made = Command::new("mkfifo")
            .arg(dir.join(".git/index"))
            .status()
            .unwrap();
        assert!(made.success());
        let refused = crate::with_worktree_trust(&crate::WorktreeTrust::default(), || {
            crate::fresh_reads();
            let checkout = crate::checked_worktree(dir).unwrap();
            tracked(&checkout, Conversion::Exact, &Budget::DEFAULT)
        });
        assert!(refused.is_err());
        // Nor in a shared index's.
        std::fs::remove_file(dir.join(".git/index")).unwrap();
        git(dir, &["reset", "-q"]);
        let shared = dir.join(".git/sharedindex.0000000000000000000000000000000000000000");
        let made = Command::new("mkfifo").arg(&shared).status().unwrap();
        assert!(made.success());
        let refused = crate::with_worktree_trust(&crate::WorktreeTrust::default(), || {
            crate::fresh_reads();
            let checkout = crate::checked_worktree(dir).unwrap();
            tracked(&checkout, Conversion::Exact, &Budget::DEFAULT)
        });
        assert!(refused.is_err());
    }

    /// An index's entry count, from its header, is charged before gix
    /// decodes it, a split index's shared part's too: one that claims more
    /// entries than the budget admits refuses at the budget, never after
    /// decoding them.
    #[test]
    fn an_index_is_charged_from_its_header_before_it_is_decoded() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        let tree = names(dir, &["ls-tree", "-r", "-t", "--name-only", "-z", "HEAD"]).len() as u64;
        let header = |path: &Path| {
            let fd = admin_file(path).unwrap().unwrap();
            index_header(&fd, path).unwrap()
        };
        let index = dir.join(".git/index");
        let budget = |index_entries| Budget {
            index_entries,
            ..Budget::DEFAULT
        };
        // A split index: its own entries and its shared part's.
        git(dir, &["update-index", "--split-index"]);
        std::fs::write(dir.join("b.md"), "split\n").unwrap();
        git(dir, &["add", "b.md"]);
        let shared = std::fs::read_dir(dir.join(".git"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .as_bytes()
                    .starts_with(b"sharedindex.")
            })
            .expect("a shared index");
        let exact = header(&index) + header(&shared) + tree;
        assert!(read(dir, Conversion::Exact, &budget(exact)).is_ok());
        assert!(matches!(
            read(dir, Conversion::Exact, &budget(exact - 1)),
            Err(Refusal::Incomplete {
                limit: Limit::IndexEntries,
                ..
            })
        ));
        git(dir, &["update-index", "--no-split-index"]);
        for entry in std::fs::read_dir(dir.join(".git")).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .as_bytes()
                .starts_with(b"sharedindex.")
            {
                std::fs::remove_file(path).unwrap();
            }
        }
        // A header claiming a million entries over bytes gix can't decode.
        let mut claimed = b"DIRC\0\0\0\x02".to_vec();
        claimed.extend_from_slice(&1_000_000u32.to_be_bytes());
        claimed.resize(4096, 0);
        std::fs::write(&index, &claimed).unwrap();
        assert!(matches!(
            read(dir, Conversion::Exact, &budget(999_999)),
            Err(Refusal::Incomplete {
                limit: Limit::IndexEntries,
                ..
            })
        ));
        assert!(matches!(
            read(dir, Conversion::Exact, &budget(1_000_000)),
            Err(Refusal::Unreadable { .. })
        ));
    }

    /// The index is an administrative file, so a link in its place (to
    /// another checkout's regular index, say) is refused, never followed,
    /// by the budgeted read and the unbudgeted one alike.
    #[test]
    fn a_link_in_the_index_s_place_is_refused_not_followed() {
        let s = fixture("sha1");
        let other = fixture("sha1");
        let dir = s.0.as_path();
        let index = dir.join(".git/index");
        std::fs::remove_file(&index).unwrap();
        std::os::unix::fs::symlink(other.0.join(".git/index"), &index).unwrap();
        let refused = read(dir, Conversion::Exact, &Budget::DEFAULT);
        assert!(
            matches!(&refused, Err(Refusal::Unreadable { at, .. }) if *at == index),
            "{refused:?}"
        );
        crate::with_worktree_trust(&crate::WorktreeTrust::default(), || {
            crate::fresh_reads();
            let checkout = crate::checked_worktree(dir).unwrap();
            let repo = objects::repo_for(&checkout).unwrap().unwrap();
            let unbudgeted = read_index(&repo, &checkout);
            assert!(unbudgeted.is_err(), "{:?}", unbudgeted.map(|_| ()));
        });
    }

    /// Under a binding of the stale check (`with_checkout`), a
    /// recreated worktree is checked afresh, not through the binding, with
    /// no process started; a folder that is no longer that worktree (a
    /// plain folder of the enclosing repository now) refuses as `Moved`.
    #[test]
    fn a_bound_recreated_worktree_is_checked_afresh_in_process() {
        let s = fixture("sha1");
        let main = s.0.as_path();
        let wt = main.join("wt");
        git(
            main,
            &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()],
        );
        let started = || (crate::children::spawned_here(), crate::git_runs());
        crate::with_worktree_trust(&crate::WorktreeTrust::default(), || {
            crate::fresh_reads();
            let stale = crate::checked_worktree(&wt).unwrap();
            std::fs::rename(&wt, main.join("old")).unwrap();
            git(main, &["worktree", "prune"]);
            git(
                main,
                &["worktree", "add", "-q", wt.to_str().unwrap(), "side"],
            );
            std::fs::write(wt.join("a.md"), "edited in the new worktree\n").unwrap();
            let before = started();
            let answer = crate::with_checkout(&stale, || {
                tracked(&stale, Conversion::Exact, &Budget::DEFAULT)
            });
            assert_eq!(started(), before, "nothing started");
            assert_eq!(sorted(answer.unwrap()), git_answer(&wt));

            let stale = crate::checked_worktree(&wt).unwrap();
            std::fs::rename(&wt, main.join("older")).unwrap();
            git(main, &["worktree", "prune"]);
            std::fs::create_dir(&wt).unwrap();
            std::fs::write(wt.join("f.md"), "a plain folder\n").unwrap();
            let before = started();
            let answer = crate::with_checkout(&stale, || {
                tracked(&stale, Conversion::Exact, &Budget::DEFAULT)
            });
            assert_eq!(started(), before, "nothing started");
            assert!(
                matches!(&answer, Err(Refusal::Moved { top }) if *top == stale.top),
                "{answer:?}"
            );
        });
    }

    /// A tracked file swapped for a link or a FIFO just before its hash
    /// read refuses, without blocking, never a changed answer.
    #[test]
    fn a_file_swapped_before_its_hash_read_refuses() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        for swap in ["link", "fifo"] {
            // Same size, other contents: stat-dirty, so it's hashed.
            std::fs::write(dir.join("a.md"), "A\n").unwrap();
            let top = dir.to_path_buf();
            BEFORE_HASH.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |rel: &Path| {
                    if rel != Path::new("a.md") {
                        return;
                    }
                    let path = top.join(rel);
                    std::fs::remove_file(&path).unwrap();
                    if swap == "link" {
                        std::os::unix::fs::symlink("b.md", &path).unwrap();
                    } else {
                        assert!(
                            Command::new("mkfifo")
                                .arg(&path)
                                .status()
                                .unwrap()
                                .success()
                        );
                    }
                }));
            });
            let refused = read(dir, Conversion::Exact, &Budget::DEFAULT);
            BEFORE_HASH.with(|hook| hook.borrow_mut().take());
            assert!(
                matches!(&refused, Err(Refusal::Unreadable { at, .. }) if at == Path::new("a.md")),
                "{swap}: {refused:?}"
            );
            std::fs::remove_file(dir.join("a.md")).unwrap();
        }
    }

    /// An intent-to-add entry a flag hides (assume-unchanged or
    /// skip-worktree) is in neither diff, and one over a HEAD path is still
    /// staged, as Git 2.50.1 answers.
    #[test]
    fn a_flagged_intent_to_add_entry_is_read_as_git_reads_it() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        std::fs::write(dir.join("ita.md"), "ita\n").unwrap();
        std::fs::write(dir.join("sk.md"), "sk\n").unwrap();
        git(dir, &["add", "-N", "ita.md", "sk.md"]);
        git(dir, &["update-index", "--assume-unchanged", "ita.md"]);
        git(dir, &["update-index", "--skip-worktree", "sk.md"]);
        git(dir, &["rm", "-q", "--cached", "a.md"]);
        git(dir, &["add", "-N", "a.md"]);
        git(dir, &["update-index", "--assume-unchanged", "a.md"]);
        let got = same_as_git(dir, "flagged intent-to-add entries");
        for hidden in ["ita.md", "sk.md", "a.md"] {
            assert!(!got.unstaged.contains(&PathBuf::from(hidden)), "{hidden}");
            assert!(got.flagged.contains(&PathBuf::from(hidden)), "{hidden}");
        }
        assert!(got.staged.contains(&PathBuf::from("a.md")));
    }
}
