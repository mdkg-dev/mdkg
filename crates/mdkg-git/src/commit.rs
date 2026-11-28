//! A commit of exactly the named paths of a worktree, made in-process
//! through gix: what git's commit with named paths does, with no `git`
//! child process (the architecture boundary rule, no spawn on a hot path).
//!
//! Each named file's worktree contents are committed on top of HEAD, and
//! the index is updated to match, as git's commit with named paths does; no
//! other path changes. The caller decides which paths may be named and
//! which operations it authorizes (its check); this module commits, under
//! KCOMMITCAS's contract (the B0 managed-turn contract, §6):
//!
//! - **The expected head binds.** [`commit_at`] commits only at the
//!   [`ExpectedHead`] it's given: the repository (its common folder's
//!   device and inode), the worktree (its git folder), the branch HEAD is
//!   on and that branch's commit. Another repository, another worktree, a
//!   detached HEAD, another branch at the same tip or a moved tip refuses
//!   before anything is written. It never picks the branch itself.
//! - **Every named operation is checked.** Each named path names its
//!   [`Op`], a write or a delete. The check sees each one before anything
//!   is written ([`Seen`]): what it is (an add, a modify, a mode change, a
//!   delete, or unchanged), the bytes to be committed (none for a delete),
//!   the new mode and HEAD's copy and mode. A write is classified here, so
//!   one named as a content edit may reach the check as a mode change or
//!   an add: the check authorizes each [`Operation`] it sees. A path gone
//!   from the worktree that isn't named a delete refuses, and so does a
//!   delete of a file that's still there: nothing is deleted by accident.
//! - **The checked bytes are the committed bytes.** Each blob is hashed
//!   from the buffer the check saw. A file that changes between its read
//!   and the write refuses.
//! - **No stray paths.** A path with a `.git` component, or inside a
//!   nested repository, refuses. Index entries the request doesn't name
//!   keep their path, mode, object, stage and flags; only git's racy-clean
//!   smudge of their size ([`smudge_racily_clean`]) may touch them.
//! - **Three outcomes, by type** ([`Stopped`]): refused before anything is
//!   written; failed after the objects were published, with every ref and
//!   the index as they were (unreferenced objects may remain); committed
//!   ([`Committed`]). A layout this doesn't write is
//!   [`Stopped::Unsupported`], which callers refuse.
//! - **Settling a crash.** [`settle`] reads the branch to tell a caller
//!   whether a commit it may not have heard back from landed. The caller
//!   keeps its receipts ([`Prepared`] gives it what one holds before the
//!   objects are published); this module keeps none.
//!
//! It prepares the objects, index lock and branch compare-and-swap before
//! publishing objects ([`crate::plumbing`]). It then installs the flushed
//! index and moves the branch. A swap that fails puts the old index back.
//! A crash between the index and the swap leaves the named files staged
//! as they'd be committed, which a commit of the same files completes.
//!
//! Unsupported: whatever [`crate::plumbing`] leaves to git, an unborn
//! branch, a split or sparse index or one of version 4, `index.skipHash`,
//! symbolic links switched off, a named file git attributes may convert or
//! holding a carriage return (`core.autocrlf` may convert it), and a named
//! path where a folder is, in HEAD or the index.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use gix::bstr::{BStr, ByteSlice as _};
use gix::index::entry::{Flags, Mode, Stage};
use gix::objs::tree::EntryKind;

use crate::plumbing::{self, Ident};
use crate::status::{self, Attributes};
use crate::{Checkout, checkout_for, failure, objects, refs};

/// A repository's identity: its common folder's device and inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RepositoryId {
    pub device: u64,
    pub inode: u64,
}

/// The head a commit must find, read by [`expected_head`] when the
/// caller's work began and passed back with each commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedHead {
    /// The repository, by its common folder's identity.
    pub repository: RepositoryId,
    /// The worktree, by its own git folder (canonical): the common folder
    /// for the main worktree, `<common>/worktrees/<name>` for a linked one.
    pub git_dir: PathBuf,
    /// The branch HEAD is on, as its full name.
    pub branch: String,
    /// The branch's commit, as a full id.
    pub commit: String,
}

/// What a request does to one named path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Commit the file the worktree holds. The kernel classifies it
    /// against HEAD: a Write may be an [`Operation::Add`], a
    /// [`Operation::Modify`], an [`Operation::ModeChange`] (the same
    /// bytes, another mode) or [`Operation::Unchanged`]. The check must
    /// authorize each [`Operation`] it sees, not the Write it was named
    /// as: it gets the bytes, the new mode and HEAD's copy and mode to
    /// decide with.
    Write,
    /// Commit the path as deleted: it must be gone from the worktree.
    Delete,
}

/// One named path and its operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    /// Relative to the top of the worktree.
    pub path: PathBuf,
    pub op: Op,
}

/// What a named path's commit does, against HEAD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// HEAD has no file there.
    Add,
    /// Other contents (the mode may change too).
    Modify,
    /// The same contents, another mode.
    ModeChange,
    /// HEAD's file (or the index's) goes.
    Delete,
    /// HEAD's contents and mode: only the index may change.
    Unchanged,
}

/// A file's mode, in the commit or in HEAD. A commit writes only regular
/// and executable files; HEAD may hold a link or a submodule there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMode {
    Regular,
    Executable,
    /// A symbolic link: HEAD's copy is its target.
    Symlink,
    /// A submodule's commit (a gitlink): HEAD has no copy to show.
    Gitlink,
}

/// What the check sees of one named path, before anything is written.
#[derive(Debug, Clone, Copy)]
pub struct Seen<'a> {
    pub path: &'a Path,
    pub operation: Operation,
    /// The bytes to be committed: exactly those the blob is hashed from.
    /// `None` for a delete.
    pub data: Option<&'a [u8]>,
    /// The mode to be committed; `None` for a delete.
    pub mode: Option<FileMode>,
    /// HEAD's copy, when HEAD has a file or a link there (a link's copy
    /// is its target).
    pub head: Option<&'a [u8]>,
    /// HEAD's mode there, when HEAD has an entry there.
    pub head_mode: Option<FileMode>,
}

/// What sees each named operation before a commit is written. An error
/// refuses the commit.
pub type Check<'a> = dyn FnMut(&Seen<'_>) -> io::Result<()> + 'a;

/// The commit about to be made, once every refusal has passed and before
/// its objects are published: what a caller's pending receipt holds, for
/// [`settle`] after a crash. Full ids.
#[derive(Debug, Clone, Copy)]
pub struct Prepared<'a> {
    pub commit: &'a str,
    pub parent: &'a str,
    pub tree: &'a str,
    pub branch: &'a str,
}

/// What sees the [`Prepared`] commit. An error refuses the commit, with
/// nothing written.
pub type BeforePublish<'a> = dyn FnMut(&Prepared<'_>) -> io::Result<()> + 'a;

/// A named-path commit's request.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub expected: &'a ExpectedHead,
    pub named: &'a [Named],
    pub message: &'a str,
    pub ident: &'a Ident,
    /// The most bytes the commit may read: the named files and HEAD's
    /// copies of them. More refuses before the file over it is read.
    pub max_bytes: u64,
}

/// A named-path commit's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The commit made, or `None` when the named files already match HEAD.
    pub commit: Option<String>,
    /// The commit the branch named before: the expected one.
    pub parent: String,
    /// The tree committed (HEAD's when no commit was made).
    pub tree: String,
    /// The branch, as its full name.
    pub branch: String,
}

/// Why a commit (or a head read) stopped short.
#[derive(Debug)]
pub enum Stopped {
    /// Refused before anything was written.
    Refused(io::Error),
    /// Failed after the objects were published: every ref and the index
    /// are as they were; unreferenced objects may remain. (The one
    /// exception, a failed swap whose index can't be put back either,
    /// says so: the named files show as staged.)
    Failed(io::Error),
    /// A layout this doesn't write (the module's list), with nothing
    /// written. Callers refuse it.
    Unsupported(String),
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(e) | Self::Failed(e) => e.fmt(f),
            Self::Unsupported(why) => write!(f, "not committed in process: {why}"),
        }
    }
}

impl std::error::Error for Stopped {}

/// Any I/O error before publication is a refusal.
impl From<io::Error> for Stopped {
    fn from(e: io::Error) -> Self {
        Self::Refused(e)
    }
}

/// What [`settle`] finds on the branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// The commit landed: the tip, whose parent is the expected commit and
    /// whose tree and message are the ones given.
    Applied(String),
    /// Nothing happened: the tip is still the expected commit.
    NotApplied,
    /// Anything else.
    Moved,
}

fn refused(message: impl Into<String>) -> Stopped {
    Stopped::Refused(failure(message))
}

fn unsupported(why: impl Into<String>) -> Stopped {
    Stopped::Unsupported(why.into())
}

/// One named path's new state.
enum Change {
    /// The file, of this kind, holds this blob; its stat data as read.
    Set(EntryKind, gix::ObjectId, gix::index::entry::Stat),
    /// Gone from the worktree: deleted.
    Delete,
}

/// Encoded objects kept private until the commit can go ahead.
struct ObjectsToWrite<'a> {
    repo: &'a gix::Repository,
    objects: Vec<(gix::object::Kind, gix::ObjectId, Vec<u8>)>,
}

impl ObjectsToWrite<'_> {
    fn add(&mut self, kind: gix::object::Kind, data: Vec<u8>) -> io::Result<gix::ObjectId> {
        let id = plumbing::hash(self.repo, kind, &data)?;
        self.objects.push((kind, id, data));
        Ok(id)
    }

    /// An object whose id was computed from `data` already.
    fn add_hashed(&mut self, kind: gix::object::Kind, id: gix::ObjectId, data: Vec<u8>) {
        self.objects.push((kind, id, data));
    }

    fn publish(self) -> io::Result<()> {
        for (kind, id, data) in self.objects {
            plumbing::write_hashed_object(self.repo, self.repo.common_dir(), kind, id, &data)?;
        }
        Ok(())
    }

    /// Like Git's cache-tree update, refuse a tree that would retain a
    /// missing object. Gitlinks name commits in another repository.
    fn check_tree(&self, root: gix::ObjectId) -> io::Result<()> {
        let pending: HashMap<_, _> = self
            .objects
            .iter()
            .map(|(_, id, data)| (*id, data.as_slice()))
            .collect();
        let mut trees = vec![root];
        let mut seen = HashSet::new();
        while let Some(id) = trees.pop() {
            if !seen.insert(id) {
                continue;
            }
            let stored;
            let data = if let Some(data) = pending.get(&id) {
                data
            } else {
                stored = self
                    .repo
                    .find_tree(id)
                    .map_err(|e| failure(format!("tree {id} can't be read: {e}")))?;
                stored.data.as_slice()
            };
            for entry in gix::objs::TreeRefIter::from_bytes(data, id.kind()) {
                let entry =
                    entry.map_err(|e| failure(format!("tree {id} can't be decoded: {e}")))?;
                let entry_id = entry.oid.to_owned();
                match entry.mode.kind() {
                    EntryKind::Tree => trees.push(entry_id),
                    EntryKind::Commit => {}
                    _ if pending.contains_key(&entry_id) || self.repo.has_object(entry_id) => {}
                    _ => {
                        return Err(failure(format!(
                            "tree {id} names a missing blob {entry_id} ({})",
                            entry.filename
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// A worktree opened for a commit: what it is on, read in-process.
struct Opened {
    checkout: Checkout,
    repo: gix::Repository,
    writer: gix::Repository,
    file_mode: bool,
    branch: String,
    tip: String,
    /// The tree of the commit `tip` names, read from that commit object.
    head_tree: gix::ObjectId,
}

/// The worktree `dir` is in, opened for a commit: HEAD's branch, its
/// commit, and that commit's tree. No git process is started: a
/// discovery or a ref read that would need one is unsupported. Refused
/// for a detached HEAD, one naming no branch, or a branch name that isn't
/// UTF-8; unsupported for the module's list of layouts.
fn open(dir: &Path) -> Result<Opened, Stopped> {
    match crate::children::without_spawn(|| open_in_process(dir)) {
        Ok(opened) => opened,
        Err(_) => Err(unsupported(
            "a layout the in-process reads can't answer without starting git",
        )),
    }
}

fn open_in_process(dir: &Path) -> Result<Opened, Stopped> {
    let checkout = checkout_for(dir)?;
    let Some(repo) = objects::repo_for(&checkout)? else {
        return Err(unsupported("refs kept in reftable"));
    };
    // The writer's own checks: history git reads as gix does, files it
    // may write here.
    let Some(writer) = plumbing::repo(&checkout.common)? else {
        return Err(unsupported(
            "history git reads differently (grafts, a shallow clone, replace refs) or refs in reftable",
        ));
    };
    if !plumbing::writes_in_process(&repo) {
        return Err(unsupported(
            "a repository shared with a group (core.sharedRepository)",
        ));
    }
    let config = repo.config_snapshot();
    if config.boolean("core.symlinks") == Some(false) {
        return Err(unsupported("symbolic links switched off (core.symlinks)"));
    }
    if config.boolean("index.skipHash") == Some(true) {
        return Err(unsupported("index.skipHash"));
    }
    let file_mode = config.boolean("core.fileMode").unwrap_or(true);
    if head_names_non_utf8(&repo)? {
        return Err(refused(
            "HEAD names a branch whose name isn't UTF-8: there's no branch to commit on",
        ));
    }
    let Some(branch) = refs::symbolic_ref(dir, "HEAD")? else {
        return Err(refused("HEAD is detached: there's no branch to commit on"));
    };
    if !branch.starts_with("refs/heads/") {
        return Err(refused(format!("HEAD names {branch}, not a branch")));
    }
    let Some(tip) = refs::rev_verify(dir, "HEAD^{commit}")? else {
        return Err(unsupported(format!("an unborn branch ({branch})")));
    };
    // The tree from the commit just read, never a second read of HEAD,
    // which could name another commit by then.
    let unread = |e: &dyn std::fmt::Display| failure(format!("{tip}: its tree can't be read: {e}"));
    let head_tree = repo
        .find_commit(oid(&tip)?)
        .map_err(|e| unread(&e))?
        .tree_id()
        .map_err(|e| unread(&e))?
        .detach();
    Ok(Opened {
        checkout,
        repo,
        writer,
        file_mode,
        branch,
        tip,
        head_tree,
    })
}

/// Whether HEAD, or a symbolic ref it names, names a ref whose name isn't
/// UTF-8 (git allows one, and commits on it; this refuses it).
fn head_names_non_utf8(repo: &gix::Repository) -> io::Result<bool> {
    let mut at = String::from("HEAD");
    // git follows at most five symbolic refs.
    for _ in 0..5 {
        let found = repo
            .try_find_reference(at.as_str())
            .map_err(|e| failure(format!("{at} can't be read: {e}")))?;
        let Some(found) = found else {
            return Ok(false);
        };
        match found.target() {
            gix::refs::TargetRef::Object(_) => return Ok(false),
            gix::refs::TargetRef::Symbolic(to) => match to.as_bstr().to_str() {
                Ok(to) => at = to.to_owned(),
                Err(_) => return Ok(true),
            },
        }
    }
    Ok(false)
}

/// The repository's identity: its common folder's device and inode.
fn repository_id(common: &Path) -> io::Result<RepositoryId> {
    let meta = std::fs::metadata(common)?;
    Ok(RepositoryId {
        device: meta.dev(),
        inode: meta.ino(),
    })
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Refused unless `checkout` is the expected head's repository and
/// worktree.
fn bind(checkout: &Checkout, expected: &ExpectedHead) -> Result<(), Stopped> {
    if repository_id(&checkout.common)? != expected.repository {
        return Err(refused(format!(
            "{} is in another repository than the expected head's",
            checkout.top.display()
        )));
    }
    let git_dir = canonical(&checkout.git_dir);
    if git_dir != canonical(&expected.git_dir) {
        return Err(refused(format!(
            "{} is another worktree (git folder {}) than the expected head's ({})",
            checkout.top.display(),
            git_dir.display(),
            expected.git_dir.display()
        )));
    }
    Ok(())
}

/// The head the worktree `dir` is on now, for a later [`commit_at`] or
/// [`settle`] to bind: its repository, worktree, branch and commit.
/// Refused for a detached HEAD or a branch name that isn't UTF-8;
/// unsupported, as a commit is, for the module's list of layouts (an
/// unborn branch among them). Starts no git process.
pub fn expected_head(dir: &Path) -> Result<ExpectedHead, Stopped> {
    let opened = open(dir)?;
    Ok(ExpectedHead {
        repository: repository_id(&opened.checkout.common)?,
        git_dir: canonical(&opened.checkout.git_dir),
        branch: opened.branch,
        commit: opened.tip,
    })
}

/// The digest [`settle`] compares a commit's message by: the SHA-256 git
/// object id of a blob holding the message's bytes, as hex.
pub fn message_digest(message: &str) -> String {
    digest(message.as_bytes())
}

fn digest(bytes: &[u8]) -> String {
    gix::objs::compute_hash(gix::hash::Kind::Sha256, gix::object::Kind::Blob, bytes)
        .map_or_else(|_| String::new(), |id| id.to_string())
}

/// What a full ref names, read fresh from disk (packed refs reread).
/// Nothing is peeled, so no object is read.
enum RefIs {
    Missing,
    Object(gix::ObjectId),
    Symbolic,
}

fn ref_target(repo: &gix::Repository, name: &str) -> io::Result<RefIs> {
    // No packed refs is fine: then every ref is a loose file.
    if let Err(e) = repo.refs.force_refresh_packed_buffer()
        && std::fs::symlink_metadata(repo.common_dir().join("packed-refs")).is_ok()
    {
        return Err(failure(format!("packed refs can't be read: {e}")));
    }
    let found = repo
        .try_find_reference(name)
        .map_err(|e| failure(format!("{name} can't be read: {e}")))?;
    Ok(match found.as_ref().map(gix::Reference::target) {
        None => RefIs::Missing,
        Some(gix::refs::TargetRef::Object(id)) => RefIs::Object(id.to_owned()),
        Some(gix::refs::TargetRef::Symbolic(_)) => RefIs::Symbolic,
    })
}

/// After a commit at `expected` that may have crashed: whether it landed,
/// read from the expected branch's tip (one commit read, nothing
/// written, no git process). [`Settled::NotApplied`] when the branch
/// still names the expected commit, compared before any object is read;
/// [`Settled::Applied`] when the tip's only parent is the expected commit
/// and its tree is `tree` and its message's [`message_digest`] is
/// `message_digest`; [`Settled::Moved`] for any other tip, a branch gone
/// or made symbolic included. Refused in another repository or worktree
/// than the expected head's, and when the tip can't be read: a read
/// error is never an answer.
pub fn settle(
    dir: &Path,
    expected: &ExpectedHead,
    tree: &str,
    message_digest: &str,
) -> Result<Settled, Stopped> {
    let opened = crate::children::without_spawn(|| -> Result<_, Stopped> {
        let checkout = checkout_for(dir)?;
        let Some(repo) = objects::repo_for(&checkout)? else {
            return Err(unsupported("refs kept in reftable"));
        };
        Ok((checkout, repo))
    });
    let (checkout, repo) = match opened {
        Ok(opened) => opened?,
        Err(_) => {
            return Err(unsupported(
                "a layout the in-process reads can't answer without starting git",
            ));
        }
    };
    bind(&checkout, expected)?;
    let tip = match ref_target(&repo, &expected.branch)? {
        RefIs::Object(tip) => tip,
        // Gone, or made symbolic: not the branch the commit was bound to.
        RefIs::Missing | RefIs::Symbolic => return Ok(Settled::Moved),
    };
    if tip == oid(&expected.commit)? {
        return Ok(Settled::NotApplied);
    }
    let commit = repo
        .find_commit(tip)
        .map_err(|e| failure(format!("{tip} can't be read: {e}")))?;
    let decoded = commit
        .decode()
        .map_err(|e| failure(format!("{tip} can't be decoded: {e}")))?;
    let parents: Vec<String> = decoded.parents().map(|id| id.to_string()).collect();
    let applied = parents == [expected.commit.as_str()]
        && oid(tree).is_ok_and(|tree| tree == decoded.tree())
        && digest(decoded.message) == message_digest;
    Ok(if applied {
        Settled::Applied(tip.to_string())
    } else {
        Settled::Moved
    })
}

/// A named path as given, refused unless it's a plain relative path
/// spelled one way only: no root or prefix, no empty, `.` or `..`
/// segment, no trailing `/`, and no `.git` segment in any case (a
/// case-insensitive disk reads `.GIT` as `.git`). Checked before anything
/// is read for it.
fn check_spelling(rel: &Path) -> Result<Vec<u8>, Stopped> {
    let key = rel.as_os_str().as_encoded_bytes();
    let bad = |why: &str| refused(format!("{:?} {why}", rel.as_os_str()));
    if key.is_empty() {
        return Err(bad("is empty"));
    }
    if key.starts_with(b"/") {
        return Err(bad("isn't relative to the top of the worktree"));
    }
    for segment in key.split(|b| *b == b'/') {
        match segment {
            b"" => return Err(bad("has an empty segment (a doubled or trailing /)")),
            b"." | b".." => return Err(bad("has a . or .. segment")),
            s if s.eq_ignore_ascii_case(b".git") => {
                return Err(bad("has a .git folder on its path"));
            }
            _ => {}
        }
    }
    Ok(key.to_vec())
}

/// Whether a folder above `rel` (below `top`) holds a `.git`: a nested
/// repository or worktree.
fn in_nested_repository(top: &Path, rel: &Path) -> io::Result<bool> {
    let mut at = top.to_path_buf();
    let mut parts = rel.components().peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        at.push(part);
        match std::fs::symlink_metadata(at.join(".git")) {
            Ok(_) => return Ok(true),
            Err(e) if status::missing(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Whether HEAD or the index has a file (anything but a folder) where a
/// folder above `key` goes: git would replace it; this doesn't.
fn file_above(
    repo: &gix::Repository,
    head_tree: gix::ObjectId,
    index: &gix::index::File,
    key: &[u8],
) -> io::Result<bool> {
    for (i, _) in key.iter().enumerate().filter(|(_, b)| **b == b'/') {
        let above = &key[..i];
        if index.entry_index_by_path(BStr::new(above)).is_ok() || has_stage(index, above) {
            return Ok(true);
        }
        if tree_entry(repo, head_tree, above)?.is_some_and(|(kind, _)| kind != EntryKind::Tree) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn file_mode_of(kind: EntryKind) -> FileMode {
    match kind {
        EntryKind::BlobExecutable => FileMode::Executable,
        EntryKind::Link => FileMode::Symlink,
        EntryKind::Commit => FileMode::Gitlink,
        EntryKind::Blob | EntryKind::Tree => FileMode::Regular,
    }
}

/// HEAD's copy of a named path, when HEAD has a file or a link there (a
/// link's copy is its target), counted against `budget`.
fn head_copy(
    repo: &gix::Repository,
    rel: &Path,
    in_head: Option<(EntryKind, gix::ObjectId)>,
    budget: &mut u64,
    max: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some((EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link, id)) = in_head else {
        return Ok(None);
    };
    let unreadable = |e: &dyn std::fmt::Display| {
        failure(format!("{}: HEAD's copy can't be read: {e}", rel.display()))
    };
    let size = repo.find_header(id).map_err(|e| unreadable(&e))?.size();
    take(budget, size, max, rel)?;
    Ok(Some(
        repo.find_object(id)
            .map_err(|e| unreadable(&e))?
            .detach()
            .data,
    ))
}

/// `size` bytes taken from `budget`, or refused once the commit's limit
/// `max` would be passed.
fn take(budget: &mut u64, size: u64, max: u64, rel: &Path) -> io::Result<()> {
    *budget = budget.checked_sub(size).ok_or_else(|| {
        failure(format!(
            "{}: the named files pass the commit's limit of {max} bytes",
            rel.display()
        ))
    })?;
    Ok(())
}

/// Whether `now` is the file `before` described: the same inode, size,
/// mode, modification and change times. A rewrite, a `chmod`, or a save
/// that puts the old modification time back each change one.
fn unchanged(before: &std::fs::Metadata, now: &std::fs::Metadata) -> bool {
    now.file_type().is_file()
        && before.dev() == now.dev()
        && before.ino() == now.ino()
        && before.len() == now.len()
        && before.mode() == now.mode()
        && (before.mtime(), before.mtime_nsec()) == (now.mtime(), now.mtime_nsec())
        && (before.ctime(), before.ctime_nsec()) == (now.ctime(), now.ctime_nsec())
}

/// Refused unless each file read is still as it was read and each deleted
/// path is still gone.
fn revalidate(
    top: &Path,
    read: &[(&Path, std::fs::Metadata)],
    deleted: &[&Path],
) -> Result<(), Stopped> {
    for (rel, before) in read {
        match std::fs::symlink_metadata(top.join(rel)) {
            Ok(now) if unchanged(before, &now) => {}
            Ok(_) => return Err(changed(rel)),
            Err(e) if status::missing(&e) => return Err(changed(rel)),
            Err(e) => return Err(e.into()),
        }
    }
    for rel in deleted {
        match std::fs::symlink_metadata(top.join(rel)) {
            Err(e) if status::missing(&e) => {}
            Ok(_) => {
                return Err(refused(format!(
                    "{} is back in the worktree since it was named a delete; commit again",
                    rel.display()
                )));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// The branch's ref lock, held while the index alone changes, with the
/// branch checked under it to name `parent` still, and HEAD to be on it:
/// the compare-and-swap an index-only update needs, since no ref moves.
fn hold_branch(
    dir: &Path,
    checkout: &Checkout,
    repo: &gix::Repository,
    branch: &str,
    parent: &str,
) -> Result<gix::lock::File, Stopped> {
    let lock =
        crate::lockfile::acquire(&checkout.common.join(branch), false).map_err(|e| match e {
            crate::lockfile::Refused::Held(lock) => refused(format!(
                "{} is taken: a git process is moving {branch}, or left it behind",
                lock.display()
            )),
            crate::lockfile::Refused::Io(e) => Stopped::Refused(e),
        })?;
    let tip = match ref_target(repo, branch)? {
        RefIs::Object(tip) => tip.to_string(),
        RefIs::Missing => "nothing".to_owned(),
        RefIs::Symbolic => "a symbolic ref".to_owned(),
    };
    if tip != parent {
        return Err(refused(format!(
            "{branch} moved: it's at {tip}, not the expected {parent}"
        )));
    }
    let on = match crate::children::without_spawn(|| refs::symbolic_ref(dir, "HEAD")) {
        Ok(on) => on?,
        Err(_) => return Err(unsupported("HEAD can't be read without starting git")),
    };
    if on.as_deref() != Some(branch) {
        return Err(refused(format!(
            "HEAD moved off {branch} while the commit was prepared"
        )));
    }
    Ok(lock)
}

/// Commits the paths `request` names, at its expected head, in-process,
/// starting no git process.
///
/// Before anything is written: the expected head must bind (repository,
/// worktree, branch, commit), and it's compared again under the branch's
/// lock, for a commit and for an index-only update alike; `check` sees
/// every named operation; a path gone from the worktree must be named a
/// delete and a delete must be gone, and each stays so to the end; a path
/// that isn't plain and relative (or has a `.git` segment), one in a
/// nested repository, a folder above it that's a link or a file, a file
/// that changed since it was read (contents, mode or times), git's index
/// lock taken, the commit's byte limit passed and `before_publish`'s
/// error each refuse ([`Stopped::Refused`]). A layout this doesn't write
/// is [`Stopped::Unsupported`] (the module's list). After the objects are
/// published, a failure is [`Stopped::Failed`]: the index and every ref
/// as they were. git's index lock is held from before the index is read
/// again until after the branch moved or the old index is back.
/// `before_publish` sees the commit about to be made (none when the named
/// files already match HEAD).
pub fn commit_at(
    dir: &Path,
    request: &Request<'_>,
    check: &mut Check<'_>,
    before_publish: &mut BeforePublish<'_>,
) -> Result<Committed, Stopped> {
    let Opened {
        checkout,
        repo,
        writer,
        file_mode,
        branch: on,
        tip,
        head_tree,
    } = open(dir)?;
    let expected = request.expected;
    bind(&checkout, expected)?;
    if on != expected.branch {
        return Err(refused(format!(
            "HEAD is on {on}, not the expected {}",
            expected.branch
        )));
    }
    if tip != expected.commit {
        return Err(refused(format!(
            "{on} moved: it's at {tip}, not the expected {}",
            expected.commit
        )));
    }
    // The branch and commit committed on are the expected head's, and the
    // tree is that commit's own.
    let branch = expected.branch.as_str();
    let parent = expected.commit.as_str();
    let index_path = checkout.git_dir.join("index");
    let index_stamp = crate::file_stamp(&index_path);
    let Some(mut index) = status::read_index(&repo, &checkout)? else {
        return Err(unsupported("an index the in-process reader doesn't read"));
    };
    if index.link().is_some() || split_index(&checkout, &index)? {
        return Err(unsupported("a split index"));
    }
    if index.version() == gix::index::Version::V4 {
        return Err(unsupported("an index of version 4"));
    }
    let mut attributes = Attributes::of(&checkout, &index);

    let mut names: Vec<&Named> = request.named.iter().collect();
    names.sort_by(|a, b| a.path.cmp(&b.path));
    names.dedup();
    if let Some(twice) = names.windows(2).find(|w| w[0].path == w[1].path) {
        return Err(refused(format!(
            "{} is named both a write and a delete",
            twice[0].path.display()
        )));
    }
    let max = request.max_bytes;
    let mut budget = max;
    let mut dirs = HashMap::new();
    let mut changes: BTreeMap<Vec<u8>, Change> = BTreeMap::new();
    // Each file read, as it was read, and each path deleted: checked
    // again before anything is written.
    let mut read: Vec<(&Path, std::fs::Metadata)> = Vec::new();
    let mut deleted: Vec<&Path> = Vec::new();
    let mut pending = ObjectsToWrite {
        repo: &writer,
        objects: Vec::new(),
    };
    for named in names {
        let rel = named.path.as_path();
        // The spelling first, then the folders above it: nothing is read
        // through a link, outside the worktree, or in a nested repository.
        let key = check_spelling(rel)?;
        if !status::plain_parents(&checkout.top, rel, &mut dirs)? {
            return Err(refused(format!(
                "{}: a folder above it is a link or a file",
                rel.display()
            )));
        }
        if in_nested_repository(&checkout.top, rel)? {
            return Err(refused(format!(
                "{} is inside a nested repository",
                rel.display()
            )));
        }
        if attributes.may_apply(&checkout.top, rel)? {
            return Err(unsupported(format!(
                "{}: git attributes may convert it",
                rel.display()
            )));
        }
        let in_index =
            index.entry_index_by_path(BStr::new(&key)).is_ok() || has_stage(&index, &key);
        let in_head = tree_entry(&repo, head_tree, &key)?;
        if matches!(in_head, Some((EntryKind::Tree, _))) || index_has_folder(&index, &key) {
            return Err(unsupported(format!(
                "{}: a folder is there, in HEAD or the index",
                rel.display()
            )));
        }
        if file_above(&repo, head_tree, &index, &key)? {
            return Err(unsupported(format!(
                "{}: a file is where a folder above it goes, in HEAD or the index",
                rel.display()
            )));
        }
        let head_mode = in_head.map(|(kind, _)| file_mode_of(kind));
        let full = checkout.top.join(rel);
        let before = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if status::missing(&e) => {
                if in_head.is_none() && !in_index {
                    return Err(refused(format!(
                        "{} matches no file, in the worktree, the index or HEAD",
                        rel.display()
                    )));
                }
                if named.op != Op::Delete {
                    return Err(refused(format!(
                        "{} is gone from the worktree, but it isn't named a delete",
                        rel.display()
                    )));
                }
                let head = head_copy(&repo, rel, in_head, &mut budget, max)?;
                check(&Seen {
                    path: rel,
                    operation: Operation::Delete,
                    data: None,
                    mode: None,
                    head: head.as_deref(),
                    head_mode,
                })?;
                deleted.push(rel);
                changes.insert(key, Change::Delete);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if named.op == Op::Delete {
            return Err(refused(format!(
                "{} is named a delete, but the worktree holds it",
                rel.display()
            )));
        }
        if !before.file_type().is_file() {
            return Err(refused(format!("{} is not a file", rel.display())));
        }
        take(&mut budget, before.len(), max, rel)?;
        let data = crate::read_capped(&full, before.len().saturating_add(1))?;
        let after = gix::index::fs::Metadata::from_path_no_follow(&full)?;
        if !same_file(&before, &after, data.len())
            || !unchanged(&before, &std::fs::symlink_metadata(&full)?)
        {
            return Err(changed(rel));
        }
        if data.contains(&b'\r') {
            return Err(unsupported(format!(
                "{} holds a carriage return (core.autocrlf may convert it)",
                rel.display()
            )));
        }
        let head = head_copy(&repo, rel, in_head, &mut budget, max)?;
        let executable = if file_mode {
            before.mode() & 0o111 != 0
        } else {
            // git keeps the recorded bit when the file system's isn't trusted.
            in_head.is_some_and(|(k, _)| k == EntryKind::BlobExecutable)
        };
        let (kind, mode) = if executable {
            (EntryKind::BlobExecutable, FileMode::Executable)
        } else {
            (EntryKind::Blob, FileMode::Regular)
        };
        // The blob is hashed from the buffer the check sees.
        let id = plumbing::hash(&writer, gix::object::Kind::Blob, &data)?;
        let operation = match in_head {
            None => Operation::Add,
            Some((_, was)) if was != id => Operation::Modify,
            Some((was, _)) if was != kind => Operation::ModeChange,
            Some(_) => Operation::Unchanged,
        };
        check(&Seen {
            path: rel,
            operation,
            data: Some(&data),
            mode: Some(mode),
            head: head.as_deref(),
            head_mode,
        })?;
        let stat = gix::index::entry::Stat::from_fs(&after)
            .map_err(|e| failure(format!("{}: its times can't be read: {e}", rel.display())))?;
        read.push((rel, before));
        pending.add_hashed(gix::object::Kind::Blob, id, data);
        changes.insert(key, Change::Set(kind, id, stat));
    }

    let tree = edit_tree(&repo, &mut pending, Some(head_tree), &changes)?
        .unwrap_or_else(|| gix::ObjectId::empty_tree(repo.object_hash()));
    let racy_after = index.timestamp();
    let racy_after = (racy_after.unix_seconds(), racy_after.nanoseconds());
    let smudged = smudge_racily_clean(
        &mut index,
        &changes,
        &checkout.top,
        &repo,
        racy_after,
        &mut budget,
    )?;
    let index_changed = update_index(&mut index, &changes) || smudged;
    let mut result = Committed {
        commit: None,
        parent: parent.to_owned(),
        tree: tree.to_string(),
        branch: branch.to_owned(),
    };
    if tree == head_tree && !index_changed {
        revalidate(&checkout.top, &read, &deleted)?;
        return Ok(result);
    }
    let prepared = if tree == head_tree {
        None
    } else {
        let Some(seconds) = plumbing::commit_seconds() else {
            return Err(unsupported(
                "a commit date set in the environment (GIT_AUTHOR_DATE or GIT_COMMITTER_DATE)",
            ));
        };
        if !request.ident.stored_as_is() {
            return Err(unsupported("an identity git wouldn't store as given"));
        }
        if !plumbing::allows_commit(&writer) {
            return Err(unsupported("a commit encoding other than UTF-8"));
        }
        let Some(parent_id) = plumbing::object_of_kind(&writer, parent, gix::object::Kind::Commit)
        else {
            return Err(unsupported(format!(
                "{parent} isn't a commit the writer reads"
            )));
        };
        let data = plumbing::encode_commit(
            tree,
            vec![parent_id],
            request.message,
            request.ident,
            seconds,
        )?;
        pending.check_tree(tree)?;
        Some((pending.add(gix::object::Kind::Commit, data)?, seconds))
    };

    // git's index lock is taken now and held to the end: the new index
    // goes in place before the branch moves, and the old one back if the
    // branch doesn't move, with no git writer between. A crash between the
    // two leaves the named files staged as committed, which a commit of the
    // same files completes, never a branch whose commit the index doesn't
    // hold.
    let lock = lock_index(&index_path, &checkout.top)?;
    if index_stamp.is_none() || index_stamp != crate::file_stamp(&index_path) {
        return Err(refused("the index changed while it was read; commit again"));
    }
    let old_index = match std::fs::read(&index_path) {
        Ok(bytes) => Some(bytes),
        Err(e) if status::missing(&e) => None,
        Err(e) => return Err(e.into()),
    };
    let options = gix::index::write::Options {
        // The tree cache would name trees this commit replaced.
        extensions: gix::index::write::Extensions::Given {
            tree_cache: false,
            end_of_index_entry: false,
        },
        skip_hash: false,
    };
    let mut new_index = Vec::new();
    index
        .write_to(&mut new_index, options)
        .map_err(|e| failure(format!("the index can't be encoded: {e}")))?;

    let store = plumbing::ref_update_store(&repo);
    let (transaction, _branch_lock) = match prepared {
        Some((id, seconds)) => {
            let commit = id.to_string();
            let subject = request.message.split('\n').next().unwrap_or_default();
            let reflog = format!("commit: {subject}");
            let update = plumbing::RefUpdate {
                name: branch,
                new: Some(&commit),
                old: parent,
                message: &reflog,
                ident: Some(request.ident),
                seconds: Some(seconds),
                through_head: true,
            };
            let Some(transaction) =
                plumbing::prepare_ref_update(&update, &repo, &store, |new| new == id)?
            else {
                return Err(unsupported(
                    "a ref update the in-process writer leaves to git",
                ));
            };
            before_publish(&Prepared {
                commit: &commit,
                parent,
                tree: &result.tree,
                branch,
            })?;
            result.commit = Some(commit);
            (Some(transaction), None)
        }
        // No ref moves: the branch is held, and checked, all the same.
        None => (
            None,
            Some(hold_branch(dir, &checkout, &repo, branch, parent)?),
        ),
    };
    // The last look before publication: each file still as it was read,
    // each deleted path still gone.
    revalidate(&checkout.top, &read, &deleted)?;

    // All hand-offs, refusals and lock/CAS refusals precede publication.
    // The index and ref still become visible only after the objects do.
    // From here, a failure leaves every ref and the index as they were,
    // and may leave unreferenced objects.
    let failed = |e: io::Error| {
        Stopped::Failed(failure(format!(
            "{e}; unreferenced objects may remain in the store"
        )))
    };
    pending.publish().map_err(failed)?;
    if transaction.is_some() {
        plumbing::record_answer();
    }
    put_index(&index_path, Some(&new_index)).map_err(|e| {
        failed(failure(format!(
            "the index couldn't be written ({e}); nothing was committed"
        )))
    })?;
    #[cfg(test)]
    INDEX_LOCK_AT_SWAP.with(|held| held.set(Some(lock_path(&index_path).exists())));

    if let Some(transaction) = transaction {
        let swapped = if fail_swap() {
            Err(failure(
                "the branch swap failed (a test's injected failure)",
            ))
        } else {
            transaction.finish(branch)
        };
        if let Err(error) = swapped {
            // Still under the index lock: no git writer staged anything
            // since, so the old index goes back over only this commit's.
            put_index(&index_path, old_index.as_deref()).map_err(|e| {
                // The one exit that leaves the index changed: say so.
                failed(failure(format!(
                    "{branch} didn't move ({error}), and the index couldn't be put back \
                     ({e}): the named files show as staged; commit them again"
                )))
            })?;
            return Err(failed(error));
        }
    }
    // Released only now (removed, never renamed over the index).
    drop(lock);
    Ok(result)
}

fn changed(rel: &Path) -> Stopped {
    refused(format!(
        "{} changed while it was read; commit again",
        rel.display()
    ))
}

/// Whether the index on disk is split: its link to a shared index is
/// what the in-process reader dissolves on reading, so the raw file is
/// decoded again here, only when a shared index is there to link to.
fn split_index(checkout: &Checkout, read: &gix::index::File) -> io::Result<bool> {
    let shared = status::shared_indexes(checkout)?
        .find_map(Result::ok)
        .is_some();
    if !shared {
        return Ok(false);
    }
    let path = checkout.git_dir.join("index");
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if status::missing(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    let (state, _) = gix::index::State::from_bytes(
        &raw,
        read.timestamp(),
        read.object_hash(),
        gix::index::decode::Options::default(),
    )
    .map_err(|e| failure(format!("{}: the index can't be read: {e}", path.display())))?;
    Ok(state.link().is_some())
}

#[cfg(test)]
thread_local! {
    /// A test's injected failure of the branch swap.
    pub(crate) static FAIL_SWAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether git's index lock was there when the branch was about to
    /// move, the new index already in place.
    pub(crate) static INDEX_LOCK_AT_SWAP: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn fail_swap() -> bool {
    #[cfg(test)]
    if FAIL_SWAP.with(std::cell::Cell::get) {
        return true;
    }
    false
}

#[cfg(test)]
fn lock_path(index: &Path) -> PathBuf {
    let mut lock = index.as_os_str().to_owned();
    lock.push(".lock");
    lock.into()
}

/// git's index lock at `index`, taken at once or refused.
fn lock_index(index: &Path, top: &Path) -> io::Result<gix::lock::File> {
    crate::lockfile::acquire(index, false).map_err(|e| match e {
        crate::lockfile::Refused::Held(lock) => failure(format!(
            "{} is taken: a git process is running in {}, or left it behind",
            lock.display(),
            top.display()
        )),
        crate::lockfile::Refused::Io(e) => e,
    })
}

/// `bytes` put in place as the index at `index` (`None`: no index), while
/// the caller holds git's index lock: written to a file beside it, flushed
/// to the disk and renamed over it, so a reader sees the old index or the
/// new one, whole.
fn put_index(index: &Path, bytes: Option<&[u8]>) -> io::Result<()> {
    use std::io::Write as _;
    let Some(bytes) = bytes else {
        return match std::fs::remove_file(index) {
            Err(e) if !status::missing(&e) => Err(e),
            _ => Ok(()),
        };
    };
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = index.as_os_str().to_owned();
    name.push(format!(".mdkg-{}-{n}.new", std::process::id()));
    let temp = PathBuf::from(name);
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, index)
    })();
    if written.is_err() {
        std::fs::remove_file(&temp).ok();
    }
    written
}

/// The index mode of a file of `kind`.
fn index_mode(kind: EntryKind) -> Mode {
    match kind {
        EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
        _ => Mode::FILE,
    }
}

fn oid(hex: &str) -> io::Result<gix::ObjectId> {
    gix::ObjectId::from_hex(hex.as_bytes()).map_err(|e| failure(format!("{hex}: {e}")))
}

/// Whether the file read is the one `before` described, as `after` finds
/// it, and `len` bytes long: not replaced or changed while it was read.
fn same_file(before: &std::fs::Metadata, after: &gix::index::fs::Metadata, len: usize) -> bool {
    after.is_file()
        && before.ino() == after.ino()
        && before.dev() == after.dev()
        && before.len() == after.len()
        && before.len() == len as u64
        && before.modified().ok() == after.modified()
}

/// Whether the index holds `path` at a conflict stage.
fn has_stage(index: &gix::index::File, path: &[u8]) -> bool {
    [Stage::Base, Stage::Ours, Stage::Theirs]
        .into_iter()
        .any(|stage| {
            index
                .entry_index_by_path_and_stage(BStr::new(path), stage)
                .is_some()
        })
}

/// Whether the index holds entries under `path` as a folder.
fn index_has_folder(index: &gix::index::File, path: &[u8]) -> bool {
    let mut prefix = path.to_vec();
    prefix.push(b'/');
    index
        .entries()
        .iter()
        .any(|e| e.path(index).starts_with(&prefix))
}

/// The entry at `path` in the tree `tree`: its kind and object.
fn tree_entry(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    path: &[u8],
) -> io::Result<Option<(EntryKind, gix::ObjectId)>> {
    let mut at = tree;
    let mut parts = path.split(|b| *b == b'/').peekable();
    while let Some(part) = parts.next() {
        let Some((kind, id)) = entries(repo, at)?
            .into_iter()
            .find(|e| e.filename.as_slice() == part)
            .map(|e| (e.mode.kind(), e.oid))
        else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            return Ok(Some((kind, id)));
        }
        if kind != EntryKind::Tree {
            return Ok(None);
        }
        at = id;
    }
    Ok(None)
}

fn entries(repo: &gix::Repository, tree: gix::ObjectId) -> io::Result<Vec<gix::objs::tree::Entry>> {
    let tree = repo
        .find_tree(tree)
        .map_err(|e| failure(format!("tree {tree} can't be read: {e}")))?;
    let decoded = tree
        .decode()
        .map_err(|e| failure(format!("a tree can't be decoded: {e}")))?;
    Ok(decoded
        .entries
        .iter()
        .map(|e| gix::objs::tree::Entry {
            mode: e.mode,
            filename: e.filename.to_owned(),
            oid: e.oid.to_owned(),
        })
        .collect())
}

/// The tree `tree` (`None`: an empty one) with `changes` (paths relative
/// to it) made, written; `None` when it ends up empty, as git leaves out a
/// folder with no files.
fn edit_tree(
    repo: &gix::Repository,
    pending: &mut ObjectsToWrite<'_>,
    tree: Option<gix::ObjectId>,
    changes: &BTreeMap<Vec<u8>, Change>,
) -> io::Result<Option<gix::ObjectId>> {
    let mut list = match tree {
        Some(tree) => entries(repo, tree)?,
        None => Vec::new(),
    };
    // Changes here, and changes under each sub-folder.
    let mut below: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, &Change>> = BTreeMap::new();
    for (path, change) in changes {
        match path.iter().position(|b| *b == b'/') {
            None => {
                list.retain(|e| e.filename.as_slice() != path.as_slice());
                if let Change::Set(kind, id, _) = change {
                    list.push(gix::objs::tree::Entry {
                        mode: (*kind).into(),
                        filename: path.as_slice().into(),
                        oid: *id,
                    });
                }
            }
            Some(slash) => {
                below
                    .entry(path[..slash].to_vec())
                    .or_default()
                    .insert(path[slash + 1..].to_vec(), change);
            }
        }
    }
    for (folder, inner) in below {
        let old = list
            .iter()
            .position(|e| e.filename.as_slice() == folder.as_slice());
        let sub = match old.map(|i| &list[i]) {
            Some(e) if e.mode.is_tree() => Some(e.oid),
            // A file where a folder goes: the caller refused it already.
            Some(_) => return Err(failure("a named path's folder is a file in HEAD")),
            None => None,
        };
        let inner: BTreeMap<Vec<u8>, Change> = inner
            .into_iter()
            .map(|(k, c)| {
                (
                    k,
                    match c {
                        Change::Set(kind, id, stat) => Change::Set(*kind, *id, *stat),
                        Change::Delete => Change::Delete,
                    },
                )
            })
            .collect();
        let new = edit_tree(repo, pending, sub, &inner)?;
        if let Some(i) = old {
            list.remove(i);
        }
        if let Some(id) = new {
            list.push(gix::objs::tree::Entry {
                mode: EntryKind::Tree.into(),
                filename: folder.as_slice().into(),
                oid: id,
            });
        }
    }
    if list.is_empty() {
        return Ok(None);
    }
    list.sort();
    let mut data = Vec::new();
    gix::objs::WriteTo::write_to(&gix::objs::Tree { entries: list }, &mut data)
        .map_err(|e| failure(format!("a tree can't be encoded: {e}")))?;
    pending.add(gix::object::Kind::Tree, data).map(Some)
}

/// git's racy-clean smudge, which a rewrite of the index must keep: an
/// entry no older than the index it was read from (`racy_after`) may hide
/// a change its stat data can't show (a same-size edit within the same
/// timestamp). git rechecks such entries against the old index's time, but
/// the rewritten index is newer, so each one whose file now differs is
/// smudged (its size set to 0), as git smudges them when it writes an
/// index; git then sees it as changed. Entries `changes` replaces are left
/// out. Whether any entry was smudged.
///
/// Each file read here counts against the commit's `budget`, and no read
/// goes through a folder that's a link or a file. An entry it can't read
/// within the budget, or only through such a folder, is smudged unread:
/// git then hashes it again, which only costs time. Only the size in an
/// entry's stat data changes, as git's own smudge changes it.
fn smudge_racily_clean(
    index: &mut gix::index::File,
    changes: &BTreeMap<Vec<u8>, Change>,
    top: &Path,
    repo: &gix::Repository,
    racy_after: (i64, u32),
    budget: &mut u64,
) -> io::Result<bool> {
    let mut dirs = HashMap::new();
    let mut racy = Vec::new();
    for (i, entry) in index.entries().iter().enumerate() {
        // Seconds only, as git built without nanoseconds judges: a
        // superset of what a nanosecond build calls racy.
        let mtime = i64::from(entry.stat.mtime.secs);
        let file = entry.mode == Mode::FILE || entry.mode == Mode::FILE_EXECUTABLE;
        if file
            && entry.flags.stage() == Stage::Unconflicted
            && mtime >= racy_after.0
            && entry.stat.size != 0
            && !changes.contains_key(entry.path(index).as_bytes())
        {
            racy.push(i);
        }
    }
    let mut smudged = false;
    for i in racy {
        let (path, id, size) = {
            let entry = &index.entries()[i];
            (
                status::path_of(entry.path(index)),
                entry.id,
                entry.stat.size,
            )
        };
        if !status::plain_parents(top, &path, &mut dirs)? {
            index.entries_mut()[i].stat.size = 0;
            smudged = true;
            continue;
        }
        let full = top.join(&path);
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_file() => meta,
            // Gone or not a file: git sees that from the stat data.
            Ok(_) => continue,
            Err(e) if status::missing(&e) => continue,
            Err(e) => return Err(e),
        };
        if meta.len() != u64::from(size) {
            continue;
        }
        let Some(left) = budget.checked_sub(meta.len()) else {
            index.entries_mut()[i].stat.size = 0;
            smudged = true;
            continue;
        };
        *budget = left;
        let data = crate::read_capped(&full, meta.len().saturating_add(1))?;
        let now = gix::objs::compute_hash(repo.object_hash(), gix::object::Kind::Blob, &data)
            .map_err(|e| failure(format!("{}: {e}", path.display())))?;
        if now != id {
            index.entries_mut()[i].stat.size = 0;
            smudged = true;
        }
    }
    Ok(smudged)
}

/// The index with `changes` made: each set file's entry at stage 0 with
/// its blob, mode and stat data, and no conflict stages or flags; each
/// deleted file's entries gone. Whether anything changed.
fn update_index(index: &mut gix::index::File, changes: &BTreeMap<Vec<u8>, Change>) -> bool {
    let mut changed = false;
    index.remove_entries(|_, path, entry| {
        let Some(change) = changes.get(path.as_bytes()) else {
            return false;
        };
        let keep = match change {
            Change::Delete => false,
            Change::Set(kind, id, stat) => {
                if entry.flags.stage() != Stage::Unconflicted {
                    false
                } else {
                    let mode = index_mode(*kind);
                    let flags = entry.flags - (Flags::ASSUME_VALID | Flags::SKIP_WORKTREE);
                    if entry.id != *id || entry.mode != mode || entry.flags != flags {
                        changed = true;
                    }
                    entry.id = *id;
                    entry.mode = mode;
                    entry.flags = flags;
                    entry.stat = *stat;
                    true
                }
            }
        };
        changed |= !keep;
        !keep
    });
    for (path, change) in changes {
        if let Change::Set(kind, id, stat) = change
            && index
                .entry_index_by_path_and_stage(BStr::new(path), Stage::Unconflicted)
                .is_none()
        {
            index.dangerously_push_entry(
                *stat,
                *id,
                Flags::empty(),
                index_mode(*kind),
                BStr::new(path),
            );
            changed = true;
        }
    }
    index.sort_entries();
    changed
}

/// A new repository written in process from a tree the caller read.
pub mod fresh;

#[cfg(test)]
mod tests;
