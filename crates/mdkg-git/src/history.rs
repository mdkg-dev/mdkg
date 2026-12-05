//! History reads in-process, through gix: no `git` child process.
//!
//! The entry gate and `done` read commits, trees and history from a
//! repository's common folder (`git --git-dir <common> <args>`). [`read`]
//! answers the read commands they run with what git prints for them and
//! the code git exits with, so each caller parses the answer as it parsed
//! git's. It answers only the command shapes listed at [`read`]; for any
//! other, and for a repository whose history git reads differently from
//! gix (grafts, a shallow clone) or whose refs gix can't read (reftable),
//! it answers `None` and the caller runs git.
//!
//! Every list of paths compares trees with no rename detection, as
//! `--no-renames` does, and lists submodule changes, as
//! `--ignore-submodules=none` does. A path is listed as git lists it; the
//! order of a path list isn't kept, since every caller reads it as a set.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::Path;

use gix::bstr::{BStr, BString, ByteSlice as _};
use gix::objs::tree::EntryKind;

use crate::{failure, objects, refs};

mod strict;
pub use strict::{
    TreeEntry, VerificationHistory, blob_prefix, bounded_blob, first_parent_ranges, tree_entries,
};

/// What a git command printed on its standard output, and its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// The exit code: 0, or what git exits with for the same refusal.
    pub code: i32,
    /// Standard output.
    pub stdout: Vec<u8>,
}

impl Output {
    pub(crate) fn ok(stdout: Vec<u8>) -> Self {
        Self { code: 0, stdout }
    }

    pub(crate) fn exit(code: i32) -> Self {
        Self {
            code,
            stdout: Vec::new(),
        }
    }

    /// Whether git would have exited 0.
    pub fn success(&self) -> bool {
        self.code == 0
    }
}

/// git's exit code for a name it can't read as the object it needs.
pub(crate) const FATAL: i32 = 128;

thread_local! {
    static READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many commands this thread answered in-process, for tests that
/// check a read started no `git`.
pub fn reads() -> u64 {
    READS.with(std::cell::Cell::get)
}

/// The one ancestry query, `git merge-base --is-ancestor` (KERNELFIRST
/// P2HELPERS), for a caller whose own runner holds the repository context
/// (a hook's environment, a pinned reader). [`read`] answers it in-process.
pub fn ancestor_args<'a>(ancestor: &'a str, head: &'a str) -> [&'a str; 5] {
    [
        "merge-base",
        "--is-ancestor",
        "--end-of-options",
        ancestor,
        head,
    ]
}

/// What an [`ancestor_args`] query's exit code says: yes (0), no (1), or
/// `None` when git couldn't tell, which the caller words its own way.
pub fn ancestor_status(code: Option<i32>) -> Option<bool> {
    match code {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Whether a revision is in the history of another in this checkout.
/// Resolve the revisions there first, so `HEAD` names this worktree's.
pub fn is_ancestor_of(repo: &Path, ancestor: &str, head: &str) -> io::Result<bool> {
    let ancestor = crate::refs::commit_of(repo, ancestor)?;
    let head = crate::refs::commit_of(repo, head)?;
    is_ancestor_in_common(&crate::common_dir(repo)?, &ancestor, &head)
}

/// Ancestry for two commits from their shared Git directory. Fall back
/// to the hardened runner for layouts the in-process reader defers.
pub fn is_ancestor_in_common(common: &Path, ancestor: &str, head: &str) -> io::Result<bool> {
    // Named as a path, so the spawn guard counts this start
    // (guard/spawn-allowlist.toml).
    use crate as git;
    let args = ancestor_args(ancestor, head);
    let code = match read(common, &args)? {
        Some(out) => Some(out.code),
        None => git::common_command(common)
            .args(args)
            .run(None)?
            .status
            .code(),
    };
    ancestor_status(code)
        .ok_or_else(|| failure(format!("can't tell whether {ancestor} is in {head}")))
}

/// `git --git-dir <common> <args>` answered in-process, or `None` when it
/// isn't one of these shapes (git runs it instead):
///
/// - `rev-list [--first-parent] [--parents] [--max-count=<n>]
///   --end-of-options <commit or base..head>`, and `rev-list
///   --walk-reflogs [--max-count=<n>] --end-of-options <full ref>`;
/// - `log --no-show-signature --diff-merges=first-parent
///   --ignore-submodules=none --no-renames --name-only -z --format=
///   <base..head>`, and `log --no-show-signature --first-parent
///   --no-merges --ignore-submodules=none --no-renames --name-only -z
///   --format= --end-of-options <base..head>`;
/// - `diff --ignore-submodules=none --name-only --no-renames -z <a> <b>`;
/// - `diff-tree --ignore-submodules=none -r --no-commit-id --no-renames
///   --name-only -z <a> <b>` (or `--root <root commit>`);
/// - `merge-base [--end-of-options] <a> <b>`, `merge-base --is-ancestor
///   <a> <b>`, `merge-base --independent <commit>...`;
/// - `--literal-pathspecs ls-tree -z --full-tree <commit> -- <path>` and
///   `ls-tree -z <tree>`;
/// - `cat-file -t|-s|blob <object id>`;
/// - `rev-parse --verify --quiet <name>[^{commit}|^{tree}|^<n>]`;
/// - `show-ref --verify --quiet <full ref>`;
/// - `for-each-ref --format=%(refname) <prefix>/...`, each prefix a full
///   ref folder such as `refs/heads/`.
///
/// A commit or object is named by its full id or a full ref name
/// (`refs/...`); anything else goes to git. A ref, and each ref a symbolic
/// ref leads to, is checked for special files before it's read
/// ([`refs::plain_ref_chain`]).
pub fn read(common: &Path, args: &[&str]) -> io::Result<Option<Output>> {
    let Some(repo) = crate::plumbing::repo(common)? else {
        return Ok(None);
    };
    let out = match args {
        ["rev-list", rest @ ..] => rev_list(&repo, rest)?,
        ["log", rest @ ..] => log(&repo, rest)?,
        [
            "diff",
            "--ignore-submodules=none",
            "--name-only",
            "--no-renames",
            "-z",
            a,
            b,
        ] => diff(&repo, a, b)?,
        [
            "diff-tree",
            "--ignore-submodules=none",
            "-r",
            "--no-commit-id",
            "--no-renames",
            "--name-only",
            "-z",
            rest @ ..,
        ] => diff_tree(&repo, rest)?,
        ["merge-base", "--is-ancestor", a, b]
        | ["merge-base", "--is-ancestor", "--end-of-options", a, b] => {
            is_ancestor_cmd(&repo, a, b)?
        }
        ["merge-base", "--independent", heads @ ..] => independent(&repo, heads)?,
        ["merge-base", "--end-of-options", a, b] | ["merge-base", a, b] => merge_base(&repo, a, b)?,
        [
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            at,
            "--",
            path,
        ] => ls_tree_path(&repo, at, path)?,
        ["ls-tree", "-z", tree] => ls_tree(&repo, tree)?,
        ["cat-file", how @ ("-t" | "-s" | "blob"), oid] => cat_file(&repo, how, oid, None)?,
        ["rev-parse", "--verify", "--quiet", spec] => rev_parse(&repo, spec)?,
        ["show-ref", "--verify", "--quiet", full] => show_ref(&repo, full)?,
        ["for-each-ref", "--format=%(refname)", prefixes @ ..] => ref_names(&repo, prefixes)?,
        _ => None,
    };
    if out.is_some() {
        READS.with(|n| n.set(n.get() + 1));
    }
    Ok(out)
}

/// Grafts and a shallow clone's boundary change the parents git reads,
/// which gix's walks don't follow the same way: git reads those.
pub(crate) fn git_reads_differently(common: &Path) -> bool {
    ["info/grafts", "shallow"]
        .iter()
        .any(|f| std::fs::symlink_metadata(common.join(f)).is_ok())
}

pub(crate) fn read_error(what: &str, e: impl std::fmt::Display) -> io::Error {
    failure(format!("git couldn't read {what}: {e}"))
}

/// What a commit or object argument names.
pub(crate) enum Named {
    /// The object, peeled as the command asked.
    Found(gix::ObjectId),
    /// Nothing, or nothing of the kind asked for: git exits [`FATAL`].
    Refused,
}

/// The object `name` names: a full object id of the repository's hash, or
/// a full ref name, plain or any other name git's ref rules allow, which
/// is taken literally (`@` and braces included, [`refs::literal_full`]).
/// `None` for any other name, which git reads.
pub(crate) fn object(repo: &gix::Repository, name: &str) -> io::Result<Option<Named>> {
    if name.len() == repo.object_hash().len_in_hex()
        && let Ok(id) = gix::ObjectId::from_hex(name.as_bytes())
    {
        let found = if repo.has_object(id) {
            Named::Found(id)
        } else {
            Named::Refused
        };
        return Ok(Some(found));
    }
    let plain = name.starts_with("refs/") && refs::plain(name);
    if !plain && !refs::literal_full(name) {
        return Ok(None);
    }
    Ok(refs::verify_in(repo, name, None)?.map(|found| match found {
        Some(id) => gix::ObjectId::from_hex(id.as_bytes())
            .map(Named::Found)
            .unwrap_or(Named::Refused),
        None => Named::Refused,
    }))
}

/// `name` peeled to `kind` (a tag to its commit, a commit to its tree).
pub(crate) fn peeled(
    repo: &gix::Repository,
    name: &str,
    kind: gix::object::Kind,
) -> io::Result<Option<Named>> {
    let Some(named) = object(repo, name)? else {
        return Ok(None);
    };
    let Named::Found(id) = named else {
        return Ok(Some(Named::Refused));
    };
    let object = repo.find_object(id).map_err(|e| read_error(name, e))?;
    Ok(Some(match object.peel_to_kind(kind) {
        Ok(object) => Named::Found(object.id),
        Err(_) => Named::Refused,
    }))
}

/// Unwraps a [`Named`] read, returning from the command with git's
/// answer when there's no object.
macro_rules! named {
    ($read:expr) => {
        match $read? {
            None => return Ok(None),
            Some(Named::Refused) => return Ok(Some(Output::exit(FATAL))),
            Some(Named::Found(id)) => id,
        }
    };
}

pub(crate) fn commit(repo: &gix::Repository, name: &str) -> io::Result<Option<Named>> {
    peeled(repo, name, gix::object::Kind::Commit)
}

pub(crate) fn parents(repo: &gix::Repository, id: gix::ObjectId) -> io::Result<Vec<gix::ObjectId>> {
    let commit = repo
        .find_commit(id)
        .map_err(|e| read_error(&id.to_string(), e))?;
    Ok(commit.parent_ids().map(gix::Id::detach).collect())
}

fn lines(ids: impl IntoIterator<Item = String>) -> Vec<u8> {
    let mut out = Vec::new();
    for id in ids {
        out.extend_from_slice(id.as_bytes());
        out.push(b'\n');
    }
    out
}

/// A `base..head` range's two ends; `None` for any other spelling.
pub(crate) fn range(spec: &str) -> Option<(&str, &str)> {
    let (base, head) = spec.split_once("..")?;
    (!base.is_empty() && !head.is_empty() && !head.starts_with('.')).then_some((base, head))
}

/// The commits a walk from `head` lists, newest first by commit time as
/// git lists them, skipping those `hidden` reaches, at most `limit`.
pub(crate) fn walk(
    repo: &gix::Repository,
    head: gix::ObjectId,
    hidden: Option<gix::ObjectId>,
    first_parent: bool,
    limit: Option<usize>,
) -> io::Result<Vec<gix::ObjectId>> {
    let Some(hidden) = hidden else {
        return walk_all(repo, head, first_parent, limit);
    };
    let mut out = Limited::new(repo).run(head, &[hidden], first_parent)?;
    if let Some(n) = limit {
        out.truncate(n);
    }
    Ok(out)
}

fn walk_all(
    repo: &gix::Repository,
    head: gix::ObjectId,
    first_parent: bool,
    limit: Option<usize>,
) -> io::Result<Vec<gix::ObjectId>> {
    let mut platform = repo
        .rev_walk([head])
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
        ));
    if first_parent {
        platform = platform.first_parent_only();
    }
    let walk = platform
        .all()
        .map_err(|e| read_error(&head.to_string(), e))?;
    let mut out = Vec::new();
    for info in walk {
        if limit.is_some_and(|n| out.len() >= n) {
            break;
        }
        let info = info.map_err(|e| read_error(&head.to_string(), e))?;
        out.push(info.id);
    }
    Ok(out)
}

/// A `hidden..head` walk as git's `limit_list` does it (revision.c): a
/// queue newest first by commit time, where commits of one time leave in
/// the order they came; a hidden commit marks every parent hidden, also
/// those already reached from `head`; and the walk goes on while the
/// queue holds a commit from `head`'s side, or one as new as the last
/// listed, and for git's five commits of slop after that. Commits that
/// share a time are why it can't be gix's walk with hidden tips: that
/// walk stops before a later hidden path reaches a commit it listed.
struct Limited<'r> {
    repo: &'r gix::Repository,
    boundary: &'r [gix::ObjectId],
    /// Commits read so far: their commit time and parents.
    parsed: std::collections::HashMap<gix::ObjectId, (i64, Vec<gix::ObjectId>)>,
    seen: HashSet<gix::ObjectId>,
    hidden: HashSet<gix::ObjectId>,
    /// (time, arrival, commit): the greatest time first, then the first
    /// to arrive.
    queue: std::collections::BinaryHeap<(i64, std::cmp::Reverse<u64>, gix::ObjectId)>,
    arrivals: u64,
}

/// git's `SLOP`: how many more hidden commits the walk takes once
/// nothing in the queue can still be listed.
const SLOP: u32 = 5;

impl<'r> Limited<'r> {
    fn new(repo: &'r gix::Repository) -> Self {
        Self {
            repo,
            boundary: &[],
            parsed: Default::default(),
            seen: HashSet::new(),
            hidden: HashSet::new(),
            queue: Default::default(),
            arrivals: 0,
        }
    }

    fn parse(&mut self, id: gix::ObjectId) -> io::Result<i64> {
        if let Some((time, _)) = self.parsed.get(&id) {
            return Ok(*time);
        }
        let commit = self
            .repo
            .find_commit(id)
            .map_err(|e| read_error(&id.to_string(), e))?;
        let time = commit
            .time()
            .map_err(|e| read_error(&id.to_string(), e))?
            .seconds;
        let parents = if self.boundary.binary_search(&id).is_ok() {
            Vec::new()
        } else {
            commit.parent_ids().map(gix::Id::detach).collect()
        };
        self.parsed.insert(id, (time, parents));
        Ok(time)
    }

    fn parents(&self, id: &gix::ObjectId) -> Vec<gix::ObjectId> {
        self.parsed
            .get(id)
            .map(|(_, parents)| parents.clone())
            .unwrap_or_default()
    }

    fn push(&mut self, id: gix::ObjectId) -> io::Result<()> {
        let time = self.parse(id)?;
        self.arrivals += 1;
        self.queue
            .push((time, std::cmp::Reverse(self.arrivals), id));
        Ok(())
    }

    /// git's `mark_parents_uninteresting`: hides the parents of `id`, and
    /// on through every commit already read.
    fn hide_parents(&mut self, id: &gix::ObjectId) {
        let mut pending = self.parents(id);
        while let Some(next) = pending.pop() {
            if self.hidden.insert(next) {
                pending.extend(self.parents(&next));
            }
        }
    }

    /// git's `still_interesting`: the slop left after taking a hidden
    /// commit, 0 to stop.
    fn still_interesting(&self, last_listed: i64, slop: u32) -> u32 {
        let Some((newest, _, _)) = self.queue.peek() else {
            return 0;
        };
        if last_listed <= *newest
            || self
                .queue
                .iter()
                .any(|(_, _, id)| !self.hidden.contains(id))
        {
            return SLOP;
        }
        slop - 1
    }

    fn run(
        mut self,
        head: gix::ObjectId,
        hidden: &[gix::ObjectId],
        first_parent: bool,
    ) -> io::Result<Vec<gix::ObjectId>> {
        // git sorts `^hidden head` by time, stably: the hidden ends first.
        self.hidden.extend(hidden.iter().copied());
        for &start in hidden.iter().chain([&head]) {
            if self.seen.insert(start) {
                self.push(start)?;
            }
        }
        let (mut listed, mut last_listed, mut slop) = (Vec::new(), i64::MAX, SLOP);
        while let Some((time, _, id)) = self.queue.pop() {
            if self.hidden.contains(&id) {
                for parent in self.parents(&id) {
                    self.hidden.insert(parent);
                    self.parse(parent)?;
                    self.hide_parents(&parent);
                    if self.seen.insert(parent) {
                        self.push(parent)?;
                    }
                }
                self.hide_parents(&id);
                slop = self.still_interesting(last_listed, slop);
                if slop == 0 {
                    break;
                }
                continue;
            }
            for parent in self.parents(&id) {
                self.parse(parent)?;
                if self.seen.insert(parent) {
                    self.push(parent)?;
                }
                if first_parent {
                    break;
                }
            }
            last_listed = time;
            listed.push(id);
        }
        listed.retain(|id| !self.hidden.contains(id));
        Ok(listed)
    }
}

fn rev_list(repo: &gix::Repository, args: &[&str]) -> io::Result<Option<Output>> {
    let (mut first_parent, mut with_parents, mut reflogs, mut limit) = (false, false, false, None);
    let mut rest = args;
    loop {
        match rest {
            ["--end-of-options", spec] => {
                rest = std::slice::from_ref(spec);
                break;
            }
            ["--first-parent", tail @ ..] => (first_parent, rest) = (true, tail),
            ["--parents", tail @ ..] => (with_parents, rest) = (true, tail),
            ["--walk-reflogs", tail @ ..] => (reflogs, rest) = (true, tail),
            [flag, tail @ ..] if flag.starts_with("--max-count=") => {
                let Ok(n) = flag["--max-count=".len()..].parse::<usize>() else {
                    return Ok(None);
                };
                (limit, rest) = (Some(n), tail);
            }
            _ => return Ok(None),
        }
    }
    let spec = rest[0];
    if reflogs {
        if first_parent || with_parents {
            return Ok(None);
        }
        return reflog(repo, spec, limit);
    }
    let (hidden, head) = match range(spec) {
        Some((base, head)) => (Some(named!(commit(repo, base))), named!(commit(repo, head))),
        None if spec.contains("..") => return Ok(None),
        None => (None, named!(commit(repo, spec))),
    };
    let mut rows = Vec::new();
    for id in walk(repo, head, hidden, first_parent, limit)? {
        let mut row = id.to_string();
        if with_parents {
            for p in parents(repo, id)? {
                row.push(' ');
                row.push_str(&p.to_string());
            }
        }
        rows.push(row);
    }
    Ok(Some(Output::ok(lines(rows))))
}

/// For each of `commits` (full ids or full ref names, a ref taken
/// literally whatever characters git's ref rules let it hold), whether it
/// is `tip` or in its history, answered with one repository open,
/// in-process: no git starts. A shallow clone is read as git reads it,
/// each boundary commit without parents. A commit that names nothing here
/// reads as not in it. `None` when the repository's history git reads
/// otherwise than these reads do (grafts, replace refs, a reftable), or
/// `tip` names no commit.
pub fn in_history_of(common: &Path, commits: &[&str], tip: &str) -> io::Result<Option<Vec<bool>>> {
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(None);
    };
    in_history_of_in(&repo, commits, tip)
}

/// [`in_history_of`] in an already-open repository, its names read in
/// that repository's ref context: a linked worktree's own refs
/// (`HEAD`, `refs/worktree/...`) are that worktree's.
pub(crate) fn in_history_of_in(
    repo: &gix::Repository,
    commits: &[&str],
    tip: &str,
) -> io::Result<Option<Vec<bool>>> {
    if std::fs::symlink_metadata(repo.common_dir().join("info/grafts")).is_ok() || replaced(repo)? {
        return Ok(None);
    }
    let Some(Named::Found(tip)) = commit(repo, tip)? else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(commits.len());
    for c in commits {
        out.push(match commit(repo, c)? {
            Some(Named::Found(id)) => is_ancestor(repo, id, tip)?,
            _ => false,
        });
    }
    Ok(Some(out))
}

/// Whether the repository has replace refs (`refs/replace/`), which git
/// follows when it reads a commit's parents and these reads never do.
fn replaced(repo: &gix::Repository) -> io::Result<bool> {
    let platform = repo.references().map_err(|e| read_error("the refs", e))?;
    let mut under = platform
        .prefixed("refs/replace/")
        .map_err(|e| read_error("refs/replace/", e))?;
    Ok(under.next().is_some())
}

/// A commit's full id and its message's stored bytes.
pub type CommitMessage = (String, Vec<u8>);

/// The commits `head` has and `base` hasn't, each its full id and its
/// message as the commit stores it, in `rev-list`'s order, read
/// in-process: no git starts, whatever the answer. Each message is its
/// bytes, never re-encoded: a commit that names another encoding gives
/// its stored bytes, so an ASCII line such as a `Task:` trailer reads
/// alike in every encoding git can store (all keep ASCII). `base` and
/// `head` are full ids, full ref names or `HEAD`, resolved against the common
/// directory. `None` when the repository is one git would read differently,
/// or either end names no commit.
pub fn range_messages(
    common: &Path,
    base: &str,
    head: &str,
) -> io::Result<Option<Vec<CommitMessage>>> {
    if git_reads_differently(common) {
        return Ok(None);
    }
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(None);
    };
    range_messages_in(&repo, base, head)
}

/// Read a range in the ref context of an already-open repository.
pub(crate) fn range_messages_in(
    repo: &gix::Repository,
    base: &str,
    head: &str,
) -> io::Result<Option<Vec<CommitMessage>>> {
    let found = |name: &str| -> io::Result<Option<gix::ObjectId>> {
        if name == "HEAD" {
            let id = refs::verify_in(repo, name, Some(gix::object::Kind::Commit))?.flatten();
            return id
                .map(|id| gix::ObjectId::from_hex(id.as_bytes()).map_err(|e| read_error(name, e)))
                .transpose();
        }
        Ok(match commit(repo, name)? {
            Some(Named::Found(id)) => Some(id),
            _ => None,
        })
    };
    let (Some(base), Some(head)) = (found(base)?, found(head)?) else {
        return Ok(None);
    };
    Ok(Some(messages(
        repo,
        walk(repo, head, Some(base), false, None)?,
    )?))
}

/// A branch's own commits since a base, and the landed commits
/// that it builds on ([`own_commits_in`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnCommits {
    /// The non-merge commits the base and landed tips don't reach, each
    /// with its full id and stored message, newest first.
    pub commits: Vec<CommitMessage>,
    /// The commits a landed tip has, and the base doesn't, that a commit
    /// of the branch has as a parent, full ids, each once.
    pub credited: Vec<String>,
}

/// `head`'s own commits since `base`: with landed tips, every non-merge
/// commit outside their histories and the base's, on whichever parent
/// line, and the landed commits the range builds on ([`OwnCommits::credited`]).
/// Without a landed tip, only non-merge commits on `head`'s first-parent
/// line outside `base`, and nothing credited. Read in-process. `None` for
/// grafts or replace refs, which git follows and this walk doesn't.
pub(crate) fn own_commits_in(
    repo: &gix::Repository,
    base: gix::ObjectId,
    head: gix::ObjectId,
    mut landed: Vec<gix::ObjectId>,
) -> io::Result<Option<OwnCommits>> {
    if std::fs::symlink_metadata(repo.common_dir().join("info/grafts")).is_ok() || replaced(repo)? {
        return Ok(None);
    }
    if landed.is_empty() {
        let mut own = Vec::new();
        for id in walk(repo, head, Some(base), true, None)? {
            if parents(repo, id)?.len() < 2 {
                own.push(id);
            }
        }
        return Ok(Some(OwnCommits {
            commits: messages(repo, own)?,
            credited: Vec::new(),
        }));
    }
    landed.insert(0, base);
    let range = Limited::new(repo).run(head, &landed, false)?;
    let in_range: HashSet<gix::ObjectId> = range.iter().copied().collect();
    let since_base: HashSet<gix::ObjectId> = walk(repo, head, Some(base), false, None)?
        .into_iter()
        .collect();
    let (mut own, mut credited) = (Vec::new(), Vec::new());
    for &id in &range {
        let parents = parents(repo, id)?;
        if parents.len() < 2 {
            own.push(id);
        }
        // A parent outside the range that the base doesn't reach is landed.
        for parent in parents {
            if !in_range.contains(&parent) && since_base.contains(&parent) {
                let parent = parent.to_string();
                if !credited.contains(&parent) {
                    credited.push(parent);
                }
            }
        }
    }
    Ok(Some(OwnCommits {
        commits: messages(repo, own)?,
        credited,
    }))
}

/// Each of `ids` with its message as the commit stores it.
fn messages(
    repo: &gix::Repository,
    ids: impl IntoIterator<Item = gix::ObjectId>,
) -> io::Result<Vec<CommitMessage>> {
    let mut out = Vec::new();
    for id in ids {
        let commit = repo
            .find_commit(id)
            .map_err(|e| read_error(&id.to_string(), e))?;
        let decoded = commit
            .decode()
            .map_err(|e| read_error(&id.to_string(), e))?;
        out.push((id.to_string(), decoded.message.to_vec()));
    }
    Ok(out)
}

/// Where a ref is now, and what it added since a commit it was at before
/// ([`ref_advance`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefAdvance {
    /// The ref's commit, its full id; `None` when the ref names no commit.
    pub tip: Option<String>,
    /// The earlier commit is neither the tip nor in its history, or names
    /// no commit here: the ref was rewritten, not advanced.
    pub rewritten: bool,
    /// The commits the tip has and the earlier commit hasn't, each its
    /// full id and stored message ([`range_messages`]), in `rev-list`'s
    /// order. With no earlier commit, or a rewritten ref, the tip's whole
    /// history when asked for (`whole`), else nothing.
    pub commits: Vec<CommitMessage>,
}

/// `refname` (a full ref name) as it is now, and the commits it gained
/// since `from` (a full commit id), read in-process: no git starts,
/// whatever the answer. Only a fast-forward from `from` walks just the
/// new commits; with no `from`, or when `from` isn't in the tip's history,
/// the whole history is walked only when `whole` asks for it. `None` when
/// the repository is one git would read differently, or `refname` isn't
/// a plain full ref name.
pub fn ref_advance(
    common: &Path,
    refname: &str,
    from: Option<&str>,
    whole: bool,
) -> io::Result<Option<RefAdvance>> {
    if git_reads_differently(common) {
        return Ok(None);
    }
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(None);
    };
    let tip = match commit(&repo, refname)? {
        None => return Ok(None),
        Some(Named::Refused) => {
            return Ok(Some(RefAdvance {
                tip: None,
                rewritten: false,
                commits: Vec::new(),
            }));
        }
        Some(Named::Found(id)) => id,
    };
    let from = match from {
        None => None,
        Some(name) => Some(match commit(&repo, name)? {
            Some(Named::Found(id)) => Some(id),
            _ => None,
        }),
    };
    let (hidden, rewritten) = match from {
        None => (None, false),
        Some(None) => (None, true),
        Some(Some(id)) if id == tip => (Some(id), false),
        Some(Some(id)) if is_ancestor(&repo, id, tip)? => (Some(id), false),
        Some(Some(_)) => (None, true),
    };
    let commits = match hidden {
        Some(id) if id == tip => Vec::new(),
        Some(_) => messages(&repo, walk(&repo, tip, hidden, false, None)?)?,
        None if whole => messages(&repo, walk(&repo, tip, None, false, None)?)?,
        None => Vec::new(),
    };
    Ok(Some(RefAdvance {
        tip: Some(tip.to_string()),
        rewritten,
        commits,
    }))
}

/// Whether merge commit `merge` holds, at each of `paths`, only what a
/// clean three-way merge of its two parents gives there: an empty remerge
/// diff for those paths, read in-process with no merge driver or filter,
/// so no process starts. A path where the merge took one parent's entry
/// is clean when the other parent's entry there is the merge base's or
/// the same, as git's trivial merge gives it; a merge that took one
/// parent's entry where the other changed it dropped that change, which
/// its remerge diff shows (GATEPATHS F4). Otherwise the parents and their
/// one merge base must all have
/// the path as a file of the same mode as the merge's, none of them
/// binary (a NUL in the first 8000 bytes, as git judges it), and the
/// built-in text merge (histogram, or failing that myers) must complete
/// with no conflict and give the merge's own content. A merge with no
/// single merge base (a criss-cross merge) is clean only at a path where
/// the merge and both parents agree: its virtual base isn't modeled
/// (GATEPATHS F7). `Some(false)` for anything else: not two parents, a
/// rename, a conflict, or a hand edit. `None` as [`range_messages`] gives
/// it.
pub fn clean_remerge(common: &Path, merge: &str, paths: &[String]) -> io::Result<Option<bool>> {
    let Some(repo) = crate::plumbing::repo(common)? else {
        return Ok(None);
    };
    let Some(Named::Found(id)) = commit(&repo, merge)? else {
        return Ok(None);
    };
    clean_remerge_in(&repo, id, paths).map(Some)
}

fn clean_remerge_in(
    repo: &gix::Repository,
    id: gix::ObjectId,
    paths: &[String],
) -> io::Result<bool> {
    use gix::diff::blob::{Algorithm, InternedInput};
    use gix::merge::blob::{Resolution, builtin_driver};

    let [ours, theirs] = parents(repo, id)?[..] else {
        return Ok(false);
    };
    let bases = strict::remerge_bases(repo, ours, theirs)?;
    let [base] = bases[..] else {
        // No single merge base (a criss-cross merge, or none): no path the
        // merge changed is clean (GATEPATHS F7). Only one whose entry is
        // the merge's and both parents' is.
        let trees = [
            tree_of(repo, id)?,
            tree_of(repo, ours)?,
            tree_of(repo, theirs)?,
        ];
        for path in paths {
            let mut entries = Vec::with_capacity(3);
            for tree in trees {
                entries.push(path_entry(repo, tree, path)?);
            }
            if entries[0] != entries[1] || entries[0] != entries[2] {
                return Ok(false);
            }
        }
        return Ok(true);
    };
    let trees = [
        tree_of(repo, id)?,
        tree_of(repo, ours)?,
        tree_of(repo, theirs)?,
        tree_of(repo, base.detach())?,
    ];
    let blob = |id: gix::ObjectId| -> io::Result<Vec<u8>> {
        Ok(repo
            .find_blob(id)
            .map_err(|e| read_error(&id.to_string(), e))?
            .data
            .clone())
    };
    let binary = |data: &[u8]| data[..data.len().min(8000)].contains(&0);
    for path in paths {
        let mut entries = Vec::with_capacity(4);
        for tree in trees {
            entries.push(path_entry(repo, tree, path)?);
        }
        let (merged, mine, other) = (entries[0], entries[1], entries[2]);
        if (merged == mine && (other == entries[3] || other == mine))
            || (merged == other && (mine == entries[3] || mine == other))
        {
            continue;
        }
        let file = |e: Option<(EntryKind, gix::ObjectId)>| {
            e.filter(|(kind, _)| matches!(kind, EntryKind::Blob | EntryKind::BlobExecutable))
        };
        let (Some(m), Some(o), Some(t), Some(b)) =
            (file(merged), file(mine), file(other), file(entries[3]))
        else {
            return Ok(false);
        };
        if [o.0, t.0, b.0].iter().any(|kind| *kind != m.0) {
            return Ok(false);
        }
        let (want, current, other, ancestor) = (blob(m.1)?, blob(o.1)?, blob(t.1)?, blob(b.1)?);
        if [&want, &current, &other, &ancestor]
            .iter()
            .any(|d| binary(d))
        {
            return Ok(false);
        }
        let mut clean = false;
        for diff_algorithm in [Algorithm::Histogram, Algorithm::Myers] {
            let mut out = Vec::new();
            let mut input = InternedInput::default();
            let resolution = builtin_driver::text(
                &mut out,
                &mut input,
                Default::default(),
                &current,
                &ancestor,
                &other,
                builtin_driver::text::Options {
                    diff_algorithm,
                    ..Default::default()
                },
            );
            if resolution == Resolution::Complete && out == want {
                clean = true;
                break;
            }
        }
        if !clean {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `path`'s entry (kind and object) in `tree`, a `/`-separated path from
/// the tree's top, or `None` when it has none there.
fn path_entry(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    path: &str,
) -> io::Result<Option<(EntryKind, gix::ObjectId)>> {
    let parts: Vec<&str> = path.split('/').collect();
    let mut tree = tree;
    for (i, part) in parts.iter().enumerate() {
        let entries = entries(repo, Some(tree))?;
        let Some((kind, id)) = entries.get(BStr::new(part.as_bytes())) else {
            return Ok(None);
        };
        if i + 1 == parts.len() {
            return Ok(Some((*kind, *id)));
        }
        if *kind != EntryKind::Tree {
            return Ok(None);
        }
        tree = *id;
    }
    Ok(None)
}

/// `rev-list --walk-reflogs <ref>`: the commit each of the ref's reflog
/// entries moved it to, newest first. A ref with no reflog lists nothing.
fn reflog(repo: &gix::Repository, name: &str, limit: Option<usize>) -> io::Result<Option<Output>> {
    if !name.starts_with("refs/") || !refs::plain(name) {
        return Ok(None);
    }
    refs::plain_ref_chain(repo, name)?;
    let Some(found) = repo
        .try_find_reference(name)
        .map_err(|e| read_error(name, e))?
    else {
        return Ok(Some(Output::exit(FATAL)));
    };
    // The log is read the way git reads it: a symbolic ref's own.
    objects::special(&[repo.common_dir().join("logs").join(name)])?;
    let mut platform = found.log_iter();
    let Some(entries) = platform.rev().map_err(|e| read_error(name, e))? else {
        return Ok(Some(Output::ok(Vec::new())));
    };
    let mut ids = Vec::new();
    for entry in entries {
        if limit.is_some_and(|n| ids.len() >= n) {
            break;
        }
        let entry = entry.map_err(|e| read_error(name, e))?;
        if entry.new_oid.is_null() {
            continue;
        }
        if !repo.has_object(entry.new_oid) {
            return Ok(None);
        }
        ids.push(entry.new_oid.to_string());
    }
    Ok(Some(Output::ok(lines(ids))))
}

/// One reflog entry: its old id (`None` where it created the ref) and the
/// commit it moved the ref to ([`reflog_moves`]).
pub type ReflogMove = (Option<String>, String);

/// Ref `name`'s (a full ref name) reflog read in-process, newest first,
/// at most `limit` entries: each entry's old id (`None` where the entry
/// created the ref) and the commit it moved the ref to. No git command
/// prints an entry's old id; it is what keeps a move readable when older
/// entries were expired. `None` when it can't be read here (the repository
/// reads differently, the name isn't a plain ref, or an entry's commit is
/// missing), the ref absent, or it has no reflog.
pub fn reflog_moves(
    common: &Path,
    name: &str,
    limit: usize,
) -> io::Result<Option<Vec<ReflogMove>>> {
    if git_reads_differently(common) || !name.starts_with("refs/") || !refs::plain(name) {
        return Ok(None);
    }
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(None);
    };
    refs::plain_ref_chain(&repo, name)?;
    let Some(found) = repo
        .try_find_reference(name)
        .map_err(|e| read_error(name, e))?
    else {
        return Ok(None);
    };
    objects::special(&[repo.common_dir().join("logs").join(name)])?;
    let mut platform = found.log_iter();
    let Some(entries) = platform.rev().map_err(|e| read_error(name, e))? else {
        return Ok(None);
    };
    let mut moves = Vec::new();
    for entry in entries {
        if moves.len() >= limit {
            break;
        }
        let entry = entry.map_err(|e| read_error(name, e))?;
        if entry.new_oid.is_null() || !repo.has_object(entry.new_oid) {
            return Ok(None);
        }
        let old = (!entry.previous_oid.is_null()).then(|| entry.previous_oid.to_string());
        moves.push((old, entry.new_oid.to_string()));
    }
    Ok((!moves.is_empty()).then_some(moves))
}

fn log(repo: &gix::Repository, args: &[&str]) -> io::Result<Option<Output>> {
    const NAMES: [&str; 6] = [
        "--ignore-submodules=none",
        "--no-renames",
        "--name-only",
        "-z",
        "--format=",
        "",
    ];
    let (first_parent_line, spec) = match args {
        [
            "--no-show-signature",
            "--diff-merges=first-parent",
            a,
            b,
            c,
            d,
            e,
            spec,
        ] if [*a, *b, *c, *d, *e] == NAMES[..5] => (false, spec),
        [
            "--no-show-signature",
            "--first-parent",
            "--no-merges",
            a,
            b,
            c,
            d,
            e,
            "--end-of-options",
            spec,
        ] if [*a, *b, *c, *d, *e] == NAMES[..5] => (true, spec),
        _ => return Ok(None),
    };
    let Some((base, head)) = range(spec) else {
        return Ok(None);
    };
    let (base, head) = (named!(commit(repo, base)), named!(commit(repo, head)));
    let show_root = repo
        .config_snapshot()
        .boolean("log.showRoot")
        .unwrap_or(true);
    let mut out = Vec::new();
    for id in walk(repo, head, Some(base), first_parent_line, None)? {
        let parents = parents(repo, id)?;
        if first_parent_line && parents.len() > 1 {
            continue;
        }
        let paths = match parents.first() {
            Some(p) => changed(repo, Some(tree_of(repo, *p)?), Some(tree_of(repo, id)?))?,
            None if show_root => changed(repo, None, Some(tree_of(repo, id)?))?,
            None => continue,
        };
        nul_list(&mut out, paths);
    }
    Ok(Some(Output::ok(out)))
}

fn nul_list(out: &mut Vec<u8>, paths: BTreeSet<BString>) {
    for p in paths {
        out.extend_from_slice(&p);
        out.push(0);
    }
}

fn tree_of(repo: &gix::Repository, commit: gix::ObjectId) -> io::Result<gix::ObjectId> {
    let commit = repo
        .find_commit(commit)
        .map_err(|e| read_error(&commit.to_string(), e))?;
    commit
        .tree_id()
        .map(gix::Id::detach)
        .map_err(|e| read_error("a commit's tree", e))
}

fn diff(repo: &gix::Repository, a: &str, b: &str) -> io::Result<Option<Output>> {
    let tree = gix::object::Kind::Tree;
    let (a, b) = (named!(peeled(repo, a, tree)), named!(peeled(repo, b, tree)));
    let mut out = Vec::new();
    nul_list(&mut out, changed(repo, Some(a), Some(b))?);
    Ok(Some(Output::ok(out)))
}

fn diff_tree(repo: &gix::Repository, args: &[&str]) -> io::Result<Option<Output>> {
    let tree = gix::object::Kind::Tree;
    let paths = match args {
        ["--root", c] => {
            let c = named!(commit(repo, c));
            // With a parent, git compares the commit with it: git reads that.
            if !parents(repo, c)?.is_empty() {
                return Ok(None);
            }
            changed(repo, None, Some(tree_of(repo, c)?))?
        }
        [a, b] if !a.starts_with('-') && !b.starts_with('-') => {
            let (a, b) = (named!(peeled(repo, a, tree)), named!(peeled(repo, b, tree)));
            changed(repo, Some(a), Some(b))?
        }
        _ => return Ok(None),
    };
    let mut out = Vec::new();
    nul_list(&mut out, paths);
    Ok(Some(Output::ok(out)))
}

type Entries = BTreeMap<BString, (EntryKind, gix::ObjectId)>;

fn entries(repo: &gix::Repository, tree: Option<gix::ObjectId>) -> io::Result<Entries> {
    let Some(tree) = tree else {
        return Ok(Entries::new());
    };
    let object = repo
        .find_object(tree)
        .map_err(|e| read_error(&tree.to_string(), e))?;
    let tree = object
        .try_into_tree()
        .map_err(|e| read_error("a tree", e))?;
    let decoded = tree.decode().map_err(|e| read_error("a tree", e))?;
    Ok(decoded
        .entries
        .iter()
        .map(|e| (e.filename.to_owned(), (e.mode.kind(), e.oid.to_owned())))
        .collect())
}

/// The paths of files (blobs, links and submodules) that differ between
/// trees `a` and `b`, `None` being an empty tree, as `git diff --name-only
/// --no-renames --ignore-submodules=none` lists them: a file whose content
/// or mode changed, and every file under a folder one side lacks. A file
/// that became a folder lists the file and the folder's files.
pub(crate) fn changed(
    repo: &gix::Repository,
    a: Option<gix::ObjectId>,
    b: Option<gix::ObjectId>,
) -> io::Result<BTreeSet<BString>> {
    let mut out = BTreeSet::new();
    changed_under(repo, a, b, BStr::new(""), &mut out)?;
    Ok(out)
}

fn changed_under(
    repo: &gix::Repository,
    a: Option<gix::ObjectId>,
    b: Option<gix::ObjectId>,
    prefix: &BStr,
    out: &mut BTreeSet<BString>,
) -> io::Result<()> {
    if a == b {
        return Ok(());
    }
    let (old, new) = (entries(repo, a)?, entries(repo, b)?);
    let names: BTreeSet<&BString> = old.keys().chain(new.keys()).collect();
    for name in names {
        let mut path = BString::from(prefix.to_vec());
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(name);
        let (o, n) = (old.get(name), new.get(name));
        let tree = |e: Option<&(EntryKind, gix::ObjectId)>| {
            e.filter(|(k, _)| *k == EntryKind::Tree).map(|(_, id)| *id)
        };
        let file = |e: Option<&(EntryKind, gix::ObjectId)>| {
            e.filter(|(k, _)| *k != EntryKind::Tree).copied()
        };
        // Folders on either side are compared below; a file on either
        // side is listed when the other side has no equal file.
        if tree(o).is_some() || tree(n).is_some() {
            changed_under(repo, tree(o), tree(n), path.as_bstr(), out)?;
        }
        if (file(o).is_some() || file(n).is_some()) && file(o) != file(n) {
            out.insert(path);
        }
    }
    Ok(())
}

/// Whether `ancestor` is `head` or in its history, as `git merge-base
/// --is-ancestor` answers. In a shallow clone a commit on the shallow
/// boundary has no parents, as git reads it, so the walk stops there: its
/// parents are absent, or, fetched by another way, not its history here.
fn is_ancestor(
    repo: &gix::Repository,
    ancestor: gix::ObjectId,
    head: gix::ObjectId,
) -> io::Result<bool> {
    if ancestor == head {
        return Ok(true);
    }
    let shallow = repo
        .shallow_commits()
        .map_err(|e| read_error("the shallow boundary", e))?;
    if let Some(boundary) = shallow {
        let boundary: HashSet<gix::ObjectId> = boundary.iter().copied().collect();
        let mut seen = HashSet::from([head]);
        let mut next = vec![head];
        while let Some(id) = next.pop() {
            if id == ancestor {
                return Ok(true);
            }
            if boundary.contains(&id) {
                continue;
            }
            for parent in parents(repo, id)? {
                if seen.insert(parent) {
                    next.push(parent);
                }
            }
        }
        return Ok(false);
    }
    strict::stored_ancestor(repo, ancestor, head)
}

fn is_ancestor_cmd(repo: &gix::Repository, a: &str, b: &str) -> io::Result<Option<Output>> {
    let (a, b) = (named!(commit(repo, a)), named!(commit(repo, b)));
    Ok(Some(Output::exit(if is_ancestor(repo, a, b)? {
        0
    } else {
        1
    })))
}

fn merge_base(repo: &gix::Repository, a: &str, b: &str) -> io::Result<Option<Output>> {
    if a.starts_with('-') || b.starts_with('-') {
        return Ok(None);
    }
    let (a, b) = (named!(commit(repo, a)), named!(commit(repo, b)));
    let bases = repo
        .merge_bases_many(a, &[b])
        .map_err(|e| read_error("a merge base", e))?;
    match bases.as_slice() {
        [] => Ok(Some(Output::exit(1))),
        [one] => Ok(Some(Output::ok(lines([one.to_string()])))),
        // Which of several bases git prints is git's to say.
        _ => Ok(None),
    }
}

/// `merge-base --independent`: the heads no other head reaches, each once.
fn independent(repo: &gix::Repository, heads: &[&str]) -> io::Result<Option<Output>> {
    if heads.is_empty() {
        return Ok(None);
    }
    let mut ids: Vec<gix::ObjectId> = Vec::new();
    for h in heads {
        if h.starts_with('-') {
            return Ok(None);
        }
        let id = named!(commit(repo, h));
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let mut kept = Vec::new();
    for a in &ids {
        let mut reached = false;
        for b in &ids {
            if a != b && is_ancestor(repo, *a, *b)? {
                reached = true;
                break;
            }
        }
        if !reached {
            kept.push(a.to_string());
        }
    }
    Ok(Some(Output::ok(lines(kept))))
}

pub(crate) fn mode(kind: EntryKind) -> (&'static str, &'static str) {
    match kind {
        EntryKind::Tree => ("040000", "tree"),
        EntryKind::Blob => ("100644", "blob"),
        EntryKind::BlobExecutable => ("100755", "blob"),
        EntryKind::Link => ("120000", "blob"),
        EntryKind::Commit => ("160000", "commit"),
    }
}

pub(crate) fn record(out: &mut Vec<u8>, kind: EntryKind, id: gix::ObjectId, name: &[u8]) {
    let (mode, kind) = mode(kind);
    out.extend_from_slice(format!("{mode} {kind} {id}\t").as_bytes());
    out.extend_from_slice(name);
    out.push(0);
}

/// `ls-tree --full-tree <commit> -- <path>` for a literal path naming one
/// entry: its record, or nothing when the tree has none there.
fn ls_tree_path(repo: &gix::Repository, at: &str, path: &str) -> io::Result<Option<Output>> {
    let odd = path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains("//")
        || path.split('/').any(|c| c == "." || c == "..");
    if odd {
        return Ok(None);
    }
    let mut tree = named!(peeled(repo, at, gix::object::Kind::Tree));
    let parts: Vec<&str> = path.split('/').collect();
    let mut out = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let entries = entries(repo, Some(tree))?;
        let Some((kind, id)) = entries.get(BStr::new(part.as_bytes())) else {
            break;
        };
        if i + 1 == parts.len() {
            record(&mut out, *kind, *id, path.as_bytes());
        } else if *kind == EntryKind::Tree {
            tree = *id;
        } else {
            break;
        }
    }
    Ok(Some(Output::ok(out)))
}

/// `ls-tree <tree>`: each entry, in the tree's order.
fn ls_tree(repo: &gix::Repository, tree: &str) -> io::Result<Option<Output>> {
    let id = named!(peeled(repo, tree, gix::object::Kind::Tree));
    let object = repo
        .find_object(id)
        .map_err(|e| read_error(tree, e))?
        .into_tree();
    let decoded = object.decode().map_err(|e| read_error(tree, e))?;
    let mut out = Vec::new();
    for e in &decoded.entries {
        record(&mut out, e.mode.kind(), e.oid.to_owned(), e.filename);
    }
    Ok(Some(Output::ok(out)))
}

fn cat_file(
    repo: &gix::Repository,
    how: &str,
    oid: &str,
    max_bytes: Option<usize>,
) -> io::Result<Option<Output>> {
    if oid.len() != repo.object_hash().len_in_hex() {
        return Ok(None);
    }
    let id = named!(object(repo, oid));
    let header = repo.find_header(id).map_err(|e| read_error(oid, e))?;
    Ok(Some(match how {
        "-t" => Output::ok(format!("{}\n", header.kind()).into_bytes()),
        "-s" => Output::ok(format!("{}\n", header.size()).into_bytes()),
        _ if header.kind() != gix::object::Kind::Blob => Output::exit(FATAL),
        _ => {
            if let Some(cap) = max_bytes
                && header.size() > cap as u64
            {
                return Err(failure(format!("blob {oid} exceeds the {cap}-byte limit")));
            }
            let object = repo.find_object(id).map_err(|e| read_error(oid, e))?;
            Output::ok(object.detach().data)
        }
    }))
}

/// `rev-parse --verify --quiet`: the object id and a newline, or exit 1.
fn rev_parse(repo: &gix::Repository, spec: &str) -> io::Result<Option<Output>> {
    let answer = |found: Option<String>| match found {
        Some(id) => Output::ok(lines([id])),
        None => Output::exit(1),
    };
    let (base, peel) = if let Some(base) = spec.strip_suffix("^{commit}") {
        (base, Some(gix::object::Kind::Commit))
    } else if let Some(base) = spec.strip_suffix("^{tree}") {
        (base, Some(gix::object::Kind::Tree))
    } else if let Some((base, n)) = spec.rsplit_once('^')
        && let Ok(n) = n.parse::<usize>()
        && (1..=9).contains(&n)
        && n.to_string().len() == 1
        && refs::plain(base)
    {
        // The n-th parent of the commit `base` peels to.
        let Some(found) = refs::verify_in(repo, base, Some(gix::object::Kind::Commit))? else {
            return Ok(None);
        };
        let Some(id) = found else {
            return Ok(Some(Output::exit(1)));
        };
        let id = gix::ObjectId::from_hex(id.as_bytes()).map_err(|e| read_error(base, e))?;
        return Ok(Some(answer(
            parents(repo, id)?.get(n - 1).map(ToString::to_string),
        )));
    } else {
        (spec, None)
    };
    if !refs::plain(base) {
        return Ok(None);
    }
    // git prints a full id it isn't asked to peel without reading it.
    if peel.is_none()
        && base.len() == repo.object_hash().len_in_hex()
        && gix::ObjectId::from_hex(base.as_bytes()).is_ok()
    {
        return Ok(Some(answer(Some(base.to_ascii_lowercase()))));
    }
    Ok(refs::verify_in(repo, base, peel)?.map(answer))
}

/// `show-ref --verify --quiet <full ref>`: exit 0 when the ref exists,
/// 1 when it doesn't.
fn show_ref(repo: &gix::Repository, full: &str) -> io::Result<Option<Output>> {
    if !full.starts_with("refs/") || !refs::plain(full) {
        return Ok(None);
    }
    refs::plain_ref_chain(repo, full)?;
    let Ok(name) = <&gix::refs::FullNameRef>::try_from(full) else {
        return Ok(Some(Output::exit(1)));
    };
    let Some(mut found) = repo
        .try_find_reference(name.as_partial_name())
        .map_err(|e| read_error(full, e))?
    else {
        return Ok(Some(Output::exit(1)));
    };
    // A shorter rule's match isn't the full name asked for.
    if found.name().as_bstr() != full.as_bytes().as_bstr() {
        return Ok(Some(Output::exit(1)));
    }
    // A symbolic ref leading nowhere: git's answer to give.
    if found.follow_to_object().is_err() {
        return Ok(None);
    }
    Ok(Some(Output::exit(0)))
}

/// `for-each-ref --format=%(refname) <prefix>/...`: the full names of
/// the refs under each folder, sorted by name and listed once, as git
/// lists them. `None` (git answers) for no folder, or one that isn't a
/// full ref folder ending in `/`.
fn ref_names(repo: &gix::Repository, prefixes: &[&str]) -> io::Result<Option<Output>> {
    if prefixes.is_empty()
        || prefixes
            .iter()
            .any(|p| !p.starts_with("refs/") || !p.ends_with('/'))
    {
        return Ok(None);
    }
    let platform = repo.references().map_err(|e| read_error("the refs", e))?;
    let mut names = BTreeSet::new();
    for prefix in prefixes {
        let under = platform
            .prefixed(*prefix)
            .map_err(|e| read_error(prefix, e))?;
        for r in under {
            let r = r.map_err(|e| read_error(prefix, e))?;
            // A symbolic ref leading to no ref is broken: git skips it.
            if !leads_somewhere(repo, r.target().into_owned())? {
                continue;
            }
            names.insert(r.name().as_bstr().to_owned());
        }
    }
    let mut out = Vec::new();
    for name in names {
        out.extend_from_slice(&name);
        out.push(b'\n');
    }
    Ok(Some(Output::ok(out)))
}

/// Whether a ref's target is an object, or a chain of symbolic refs (at
/// most five, as git follows) that ends at a ref naming one.
fn leads_somewhere(repo: &gix::Repository, mut target: gix::refs::Target) -> io::Result<bool> {
    for _ in 0..=5 {
        let gix::refs::Target::Symbolic(to) = target else {
            return Ok(true);
        };
        match repo
            .try_find_reference(to.as_ref().as_partial_name())
            .map_err(|e| read_error(&to.to_string(), e))?
        {
            Some(next) => target = next.target().into_owned(),
            None => return Ok(false),
        }
    }
    Ok(false)
}

/// The commit a full object id or a full ref name (`refs/...`) names,
/// peeled from a tag, read in-process as `git rev-parse --verify --quiet
/// <name>^{commit}` reads it, with the name taken literally: a full ref
/// git's ref-name rules allow is read whatever characters it holds (`@`,
/// braces), which [`read`]'s revision arguments leave to git ([`ref_commit`]
/// reads it). A shallow or grafted clone is read too: no parent is read.
/// `Some(None)` when it names no commit; `None` when git must say (refs
/// kept in a reftable, a name that's neither, or an id of another hash's
/// length).
pub fn commit_of_full(common: &Path, name: &str) -> io::Result<Option<Option<String>>> {
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(None);
    };
    commit_of_full_in(&repo, name)
}

/// [`commit_of_full`] in an already-open repository, a ref read in its
/// ref context.
pub(crate) fn commit_of_full_in(
    repo: &gix::Repository,
    name: &str,
) -> io::Result<Option<Option<String>>> {
    let len = repo.object_hash().len_in_hex();
    if name.len() == len && gix::ObjectId::from_hex(name.as_bytes()).is_ok() {
        let found = refs::verify_in(repo, name, Some(gix::object::Kind::Commit))?;
        if found.is_some() {
            READS.with(|n| n.set(n.get() + 1));
        }
        return Ok(found);
    }
    if !name.starts_with("refs/") {
        return Ok(None);
    }
    Ok(Some(match ref_commit_in(repo, name)? {
        RefCommit::Commit(id) => Some(id),
        RefCommit::Absent | RefCommit::NotACommit => None,
    }))
}

/// What a full ref name holds, read literally ([`ref_commit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefCommit {
    /// No ref has the name (or it isn't one git's ref rules allow).
    Absent,
    /// The commit the ref names, peeled from a tag, as a full id.
    Commit(String),
    /// The ref exists and names no commit: a tree, a blob, a tag of
    /// one, an object that's missing, or a symbolic ref that leads to no
    /// ref.
    NotACommit,
}

/// The ref `full` (a full name, `refs/...`) looked up literally, in-process:
/// exactly that name, whatever characters git's ref rules let it hold
/// (`refs/heads/feature/attached@review`, `refs/heads/release{stable}`),
/// never a revision expression, an abbreviated id or another ref a
/// shorter rule would match; followed through symbolic refs and peeled
/// to a commit as `git show-ref --verify` and `git rev-parse --verify
/// <full>^{commit}` read it. No history is read, so a shallow or grafted
/// clone answers too. `None` only for refs gix can't read (a reftable).
pub fn ref_commit(common: &Path, full: &str) -> io::Result<Option<RefCommit>> {
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(None);
    };
    ref_commit_in(&repo, full).map(Some)
}

pub(crate) fn ref_commit_in(repo: &gix::Repository, full: &str) -> io::Result<RefCommit> {
    if !refs::literal_full(full) {
        return Ok(RefCommit::Absent);
    }
    READS.with(|n| n.set(n.get() + 1));
    refs::plain_ref_chain(repo, full)?;
    let Ok(name) = <&gix::refs::FullNameRef>::try_from(full) else {
        return Ok(RefCommit::Absent);
    };
    let Some(mut found) = repo
        .try_find_reference(name.as_partial_name())
        .map_err(|e| read_error(full, e))?
    else {
        return Ok(RefCommit::Absent);
    };
    // A shorter rule's match isn't the full name asked for.
    if found.name().as_bstr() != full.as_bytes().as_bstr() {
        return Ok(RefCommit::Absent);
    }
    let Ok(id) = found.follow_to_object() else {
        return Ok(RefCommit::NotACommit);
    };
    let Ok(object) = repo.find_object(id) else {
        return Ok(RefCommit::NotACommit);
    };
    Ok(match object.peel_to_kind(gix::object::Kind::Commit) {
        Ok(commit) => RefCommit::Commit(commit.id.to_string()),
        Err(_) => RefCommit::NotACommit,
    })
}

/// The ids of the commits whose ids start with `prefix` (at least 4 hex
/// digits), each peeled from a tag, as `rev-parse --disambiguate` and a
/// `^{commit}` of each list them, sorted after peeling; none for a prefix
/// longer than the repository's ids (41 or more digits under SHA-1).
/// Object ids only, never a ref: a branch named like the prefix
/// (`deadbeef`) is no match. No history is read, so a shallow or grafted
/// clone answers too. `None` when git must say: refs kept in a reftable,
/// or a prefix under 4 digits.
pub fn commits_with_prefix(common: &Path, prefix: &str) -> io::Result<Option<Vec<String>>> {
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(None);
    };
    commits_with_prefix_in(&repo, prefix)
}

/// [`commits_with_prefix`] in an already-open repository.
pub(crate) fn commits_with_prefix_in(
    repo: &gix::Repository,
    prefix: &str,
) -> io::Result<Option<Vec<String>>> {
    let len = repo.object_hash().len_in_hex();
    if prefix.len() < 4 {
        return Ok(None);
    }
    if prefix.len() > len {
        // No id is that long, so no object matches: git need not say.
        READS.with(|n| n.set(n.get() + 1));
        return Ok(Some(Vec::new()));
    }
    // Padded to the repository's own hash, so a SHA-256 prefix is one.
    let padded = format!("{prefix:0<len$}");
    let Ok(padded) = gix::ObjectId::from_hex(padded.as_bytes()) else {
        return Ok(None);
    };
    let prefix_id =
        gix::hash::Prefix::new(&padded, prefix.len()).map_err(|e| read_error(prefix, e))?;
    let mut candidates = HashSet::new();
    if prefix.len() == len && repo.has_object(padded) {
        candidates.insert(padded);
    } else {
        // has_object is a boolean probe: a failed read can also be false.
        // Confirm a miss with the fallible lookup before declaring absence.
        repo.objects
            .lookup_prefix(prefix_id, Some(&mut candidates))
            .map_err(|e| read_error(prefix, e))?;
    }
    let mut found = Vec::new();
    let mut sorted: Vec<_> = candidates.into_iter().collect();
    sorted.sort();
    for id in sorted {
        let object = repo
            .find_object(id)
            .map_err(|e| read_error(&id.to_string(), e))?;
        if let Ok(commit) = object.peel_to_kind(gix::object::Kind::Commit) {
            let id = commit.id.to_string();
            if !found.contains(&id) {
                found.push(id);
            }
        }
    }
    // A tag's commit sorts by its own id, not the tag's.
    found.sort();
    READS.with(|n| n.set(n.get() + 1));
    Ok(Some(found))
}

/// One file in a tree listing: its path from the tree's root, its blob's
/// id and its size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    /// The path, as bytes: git doesn't require UTF-8.
    pub path: Vec<u8>,
    /// The blob's full id.
    pub oid: String,
    /// Its size in bytes.
    pub size: u64,
}

/// The blobs (files and links) at or under the literal path `prefix` in
/// the tree `rev` names, in the worktree `dir` is in, as `git ls-tree -r
/// -l -z --full-tree <rev> -- :(literal)<prefix>` lists them, in its order.
/// A submodule entry isn't a blob. An error when `rev` names no tree, as
/// git's is; `None` when git must read it (refs in reftable, an
/// abbreviated id, a revision expression, an empty prefix, which git
/// refuses as a pathspec).
pub fn blobs_under(dir: &Path, rev: &str, prefix: &str) -> io::Result<Option<Vec<Blob>>> {
    // A trailing slash names a folder only, as in git's pathspec: a file
    // or a link named that way lists nothing.
    let folder_only = prefix.ends_with('/');
    let prefix = prefix.trim_end_matches('/');
    let odd = prefix.is_empty()
        || prefix.starts_with('/')
        || prefix.contains("//")
        || prefix.split('/').any(|c| c == "." || c == "..");
    if odd || !refs::plain(rev) {
        return Ok(None);
    }
    let Some(repo) = refs::in_process(dir)? else {
        return Ok(None);
    };
    let Some(found) = refs::verify_in(&repo, rev, Some(gix::object::Kind::Tree))? else {
        return Ok(None);
    };
    let tree = found.ok_or_else(|| failure(format!("git ls-tree: {rev} names no tree")))?;
    let mut tree = gix::ObjectId::from_hex(tree.as_bytes()).map_err(|e| read_error(rev, e))?;
    let mut out = Vec::new();
    let mut at = BString::default();
    {
        let parts: Vec<&str> = prefix.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            let entries = entries(&repo, Some(tree))?;
            let Some((kind, id)) = entries.get(BStr::new(part.as_bytes())) else {
                return Ok(Some(out));
            };
            if !at.is_empty() {
                at.push(b'/');
            }
            at.extend_from_slice(part.as_bytes());
            match kind {
                EntryKind::Tree => tree = *id,
                EntryKind::Commit => return Ok(Some(out)),
                // A file named as the prefix is listed alone; one met
                // before the last part holds nothing under it.
                _ if i + 1 == parts.len() && !folder_only => {
                    out.push(blob(&repo, at.to_vec(), *id)?);
                    return Ok(Some(out));
                }
                _ => return Ok(Some(out)),
            }
        }
    }
    blobs_in(&repo, tree, at.as_bstr(), &mut out)?;
    Ok(Some(out))
}

fn blob(repo: &gix::Repository, path: Vec<u8>, id: gix::ObjectId) -> io::Result<Blob> {
    let header = repo
        .find_header(id)
        .map_err(|e| read_error(&id.to_string(), e))?;
    Ok(Blob {
        path,
        oid: id.to_string(),
        size: header.size(),
    })
}

/// Every blob under `tree`, depth first in the tree's own order, as `ls-tree
/// -r` lists them.
fn blobs_in(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    at: &BStr,
    out: &mut Vec<Blob>,
) -> io::Result<()> {
    let object = repo
        .find_object(tree)
        .map_err(|e| read_error(&tree.to_string(), e))?
        .try_into_tree()
        .map_err(|e| read_error("a tree", e))?;
    let decoded = object.decode().map_err(|e| read_error("a tree", e))?;
    let listed: Vec<(EntryKind, BString, gix::ObjectId)> = decoded
        .entries
        .iter()
        .map(|e| (e.mode.kind(), e.filename.to_owned(), e.oid.to_owned()))
        .collect();
    for (kind, name, id) in listed {
        let mut path = BString::from(at.to_vec());
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&name);
        match kind {
            EntryKind::Tree => blobs_in(repo, id, path.as_bstr(), out)?,
            EntryKind::Commit => {}
            _ => out.push(blob(repo, path.to_vec(), id)?),
        }
    }
    Ok(())
}

/// How the worktree whose git folder is `git_dir` stands against `main`
/// (a full ref, or a branch or remote-tracking name): `main`'s full ref,
/// and the commits HEAD has that it lacks and it has that HEAD lacks, as
/// `git rev-list --left-right --count HEAD...<main>` counts them. `Some(None)`
/// when either can't be read; `None` when git must read it (refs in
/// reftable, grafts, a shallow clone, a name that isn't plain).
pub fn lag(git_dir: &Path, main: &str) -> Option<Option<(String, u64, u64)>> {
    if !refs::plain(main) {
        return None;
    }
    let common = match crate::read_capped(&git_dir.join("commondir"), 4096) {
        Ok(text) => git_dir.join(String::from_utf8_lossy(&text).trim_end_matches(['\n', '\r'])),
        Err(_) => git_dir.to_path_buf(),
    };
    if git_reads_differently(&common) || std::fs::symlink_metadata(common.join("reftable")).is_ok()
    {
        return None;
    }
    let Ok(repo) = objects::kept(git_dir) else {
        return Some(None);
    };
    let counted = || -> io::Result<Option<(String, u64, u64)>> {
        let candidates = if main.starts_with("refs/") {
            vec![main.to_owned()]
        } else {
            vec![format!("refs/heads/{main}"), format!("refs/remotes/{main}")]
        };
        let mut full = None;
        for name in candidates {
            if show_ref(&repo, &name)?.is_some_and(|out| out.success()) {
                full = Some(name);
                break;
            }
        }
        let Some(full) = full else {
            return Ok(None);
        };
        let commit = |name: &str| -> io::Result<Option<gix::ObjectId>> {
            let found = refs::verify_in(&repo, name, Some(gix::object::Kind::Commit))?.flatten();
            Ok(found.and_then(|id| gix::ObjectId::from_hex(id.as_bytes()).ok()))
        };
        let (Some(head), Some(base)) = (commit("HEAD")?, commit(&full)?) else {
            return Ok(None);
        };
        let ahead = walk(&repo, head, Some(base), false, None)?.len() as u64;
        let behind = walk(&repo, base, Some(head), false, None)?.len() as u64;
        Ok(Some((full, ahead, behind)))
    };
    READS.with(|n| n.set(n.get() + 1));
    Some(counted().ok().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn git(dir: &Path, args: &[&str], when: u32) -> std::process::Output {
        let date = format!("2026-01-01T00:{:02}:{:02}Z", when / 60, when % 60);
        Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap()
    }

    fn ok(dir: &Path, args: &[&str], when: u32) -> String {
        let out = git(dir, args, when);
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    struct Fixture {
        _scratch: Scratch,
        top: PathBuf,
        common: PathBuf,
        commits: Vec<String>,
    }

    /// Merges, a rename, a mode change, a file that becomes a folder, a
    /// link, a submodule entry, an annotated tag, an unrelated root and
    /// reflogs, each commit a second after the last.
    fn fixture(format: &str) -> Fixture {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mdkg-history-{}-{id}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let top = std::fs::canonicalize(&dir).unwrap();
        let scratch = Scratch(top.clone());
        let mut when = 0;
        let mut run = |args: &[&str]| {
            when += 1;
            ok(&top, args, when)
        };
        run(&[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ]);
        let write = |p: &str, text: &str| {
            let path = top.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let mut commits = Vec::new();
        fn commit(run: &mut dyn FnMut(&[&str]) -> String, commits: &mut Vec<String>, msg: &str) {
            run(&["add", "-A"]);
            run(&["commit", "-q", "--allow-empty", "-m", msg]);
            commits.push(run(&["rev-parse", "HEAD"]));
        }
        write("a.md", "alpha\n");
        write("sub/b.md", "beta\n");
        write("run.sh", "echo\n");
        std::os::unix::fs::symlink("a.md", top.join("link")).unwrap();
        commit(&mut run, &mut commits, "root");
        run(&["tag", "-a", "-m", "v1", "v1"]);
        run(&["checkout", "-q", "-b", "side"]);
        write("side.md", "side\n");
        commit(&mut run, &mut commits, "side one");
        run(&["mv", "sub/b.md", "sub/c.md"]);
        commit(&mut run, &mut commits, "side rename");
        run(&["checkout", "-q", "main"]);
        write("a.md", "alpha two\n");
        let mut perms = std::fs::metadata(top.join("run.sh")).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(top.join("run.sh"), perms).unwrap();
        commit(&mut run, &mut commits, "main two");
        write("x", "file\n");
        commit(&mut run, &mut commits, "main x");
        run(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        commits.push(run(&["rev-parse", "HEAD"]));
        std::fs::remove_file(top.join("x")).unwrap();
        write("x/inner.md", "inner\n");
        let gitlink = format!("160000,{},mod", commits[0]);
        run(&["update-index", "--add", "--cacheinfo", &gitlink]);
        commit(&mut run, &mut commits, "x is a folder, with a submodule");
        run(&["checkout", "-q", "--orphan", "other"]);
        run(&["rm", "-q", "-r", "-f", "."]);
        write("o.md", "other\n");
        commit(&mut run, &mut commits, "other root");
        run(&["checkout", "-q", "-f", "main"]);
        let common = top.join(".git");
        Fixture {
            _scratch: scratch,
            top,
            common,
            commits,
        }
    }

    /// `reflog_moves`: each entry's old and new ids, newest first, and the
    /// old id still names where a move started after the entry before it
    /// is deleted (GATELINEAR F1: a pruned rewind can't make an older tip
    /// read as the one a head arrived on). A ref with no reflog, or an
    /// absent one, is `None`.
    #[test]
    fn reflog_moves_keep_each_old_id_when_an_entry_is_deleted() {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mdkg-reflog-{}-{id}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let top = std::fs::canonicalize(&dir).unwrap();
        let _scratch = Scratch(top.clone());
        let mut when = 0;
        let mut run = |args: &[&str]| {
            when += 1;
            ok(&top, args, when)
        };
        crate::test_git::init(&top, "main");
        let mut commit = |name: &str| {
            run(&["commit", "-q", "--allow-empty", "-m", name]);
            run(&["rev-parse", "HEAD"])
        };
        let a = commit("a");
        let b0 = commit("b0");
        let x = commit("x");
        ok(&top, &["reset", "-q", "--hard", &a], 100);
        ok(&top, &["update-ref", "refs/heads/main", &x], 101);
        let common = top.join(".git");
        let moves = reflog_moves(&common, "refs/heads/main", 100)
            .unwrap()
            .expect("moves");
        assert_eq!(
            moves,
            vec![
                (Some(a.clone()), x.clone()),
                (Some(x.clone()), a.clone()),
                (Some(b0.clone()), x.clone()),
                (Some(a.clone()), b0.clone()),
                (None, a.clone()),
            ]
        );
        assert_eq!(
            reflog_moves(&common, "refs/heads/main", 2)
                .unwrap()
                .map(|m| m.len()),
            Some(2)
        );
        // The rewind's entry deleted: the arrival still says it came from a.
        ok(&top, &["reflog", "delete", "refs/heads/main@{1}"], 102);
        let moves = reflog_moves(&common, "refs/heads/main", 100)
            .unwrap()
            .expect("moves");
        assert_eq!(moves[0], (Some(a.clone()), x.clone()));
        assert_eq!(moves[1], (Some(b0.clone()), x));
        assert_eq!(
            reflog_moves(&common, "refs/heads/absent", 100).unwrap(),
            None
        );
        ok(&top, &["branch", "-q", "nolog", &a], 103);
        std::fs::remove_file(common.join("logs/refs/heads/nolog")).unwrap();
        assert_eq!(
            reflog_moves(&common, "refs/heads/nolog", 100).unwrap(),
            None
        );
    }

    #[test]
    fn an_ancestry_answer_is_yes_no_or_unknown() {
        assert_eq!(ancestor_status(Some(0)), Some(true));
        assert_eq!(ancestor_status(Some(1)), Some(false));
        assert_eq!(ancestor_status(Some(128)), None);
        assert_eq!(ancestor_status(None), None);
        assert_eq!(
            ancestor_args("a", "b"),
            ["merge-base", "--is-ancestor", "--end-of-options", "a", "b"]
        );
    }

    /// git's answer to `args` against the common folder.
    fn git_answer(f: &Fixture, args: &[&str]) -> Output {
        let mut full = vec!["--git-dir", f.common.to_str().unwrap()];
        full.extend_from_slice(args);
        let out = git(&f.top, &full, 0);
        Output {
            code: out.status.code().unwrap(),
            stdout: out.stdout,
        }
    }

    fn paths(out: &[u8]) -> BTreeSet<Vec<u8>> {
        out.split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    }

    /// Compares [`read`] with git, byte for byte, or as a set of paths
    /// for the commands whose callers read one.
    fn same(f: &Fixture, args: &[&str]) {
        let ours = read(&f.common, args)
            .unwrap()
            .unwrap_or_else(|| panic!("not read in-process: {args:?}"));
        let theirs = git_answer(f, args);
        assert_eq!(ours.code, theirs.code, "exit code of {args:?}");
        let as_set = matches!(args.first(), Some(&"log" | &"diff" | &"diff-tree"));
        if as_set {
            assert_eq!(paths(&ours.stdout), paths(&theirs.stdout), "{args:?}");
        } else {
            assert_eq!(
                String::from_utf8_lossy(&ours.stdout),
                String::from_utf8_lossy(&theirs.stdout),
                "{args:?}"
            );
        }
    }

    fn every_read_answers_as_git_does(format: &str) {
        let f = fixture(format);
        let c = &f.commits;
        let head = c.last().unwrap().clone();
        let other = ok(&f.top, &["rev-parse", "other"], 0);
        let missing = "1".repeat(head.len());
        let tag = ok(&f.top, &["rev-parse", "v1"], 0);
        let tree = ok(&f.top, &["rev-parse", "HEAD^{tree}"], 0);
        let sub = ok(&f.top, &["rev-parse", "HEAD:sub"], 0);
        let blob = ok(&f.top, &["rev-parse", "HEAD:a.md"], 0);
        let mut ids: Vec<&str> = c.iter().map(String::as_str).collect();
        ids.push(&other);

        for limit in ["--max-count=100", "--max-count=2"] {
            for at in [
                head.as_str(),
                &c[2],
                "refs/heads/main",
                &missing,
                "refs/heads/nope",
            ] {
                same(&f, &["rev-list", limit, "--end-of-options", at]);
                same(
                    &f,
                    &["rev-list", "--first-parent", limit, "--end-of-options", at],
                );
                same(
                    &f,
                    &[
                        "rev-list",
                        "--first-parent",
                        "--parents",
                        limit,
                        "--end-of-options",
                        at,
                    ],
                );
            }
            for r in [
                "refs/heads/main",
                "refs/heads/side",
                "refs/heads/nope",
                "refs/tags/v1",
            ] {
                same(
                    &f,
                    &["rev-list", "--walk-reflogs", limit, "--end-of-options", r],
                );
            }
        }
        for base in &ids {
            for tip in &ids {
                let range = format!("{base}..{tip}");
                same(
                    &f,
                    &[
                        "rev-list",
                        "--first-parent",
                        "--parents",
                        "--end-of-options",
                        &range,
                    ],
                );
                same(
                    &f,
                    &[
                        "log",
                        "--no-show-signature",
                        "--diff-merges=first-parent",
                        "--ignore-submodules=none",
                        "--no-renames",
                        "--name-only",
                        "-z",
                        "--format=",
                        &range,
                    ],
                );
                same(
                    &f,
                    &[
                        "log",
                        "--no-show-signature",
                        "--first-parent",
                        "--no-merges",
                        "--ignore-submodules=none",
                        "--no-renames",
                        "--name-only",
                        "-z",
                        "--format=",
                        "--end-of-options",
                        &range,
                    ],
                );
                same(
                    &f,
                    &[
                        "diff",
                        "--ignore-submodules=none",
                        "--name-only",
                        "--no-renames",
                        "-z",
                        base,
                        tip,
                    ],
                );
                same(
                    &f,
                    &[
                        "diff-tree",
                        "--ignore-submodules=none",
                        "-r",
                        "--no-commit-id",
                        "--no-renames",
                        "--name-only",
                        "-z",
                        base,
                        tip,
                    ],
                );
                same(&f, &["merge-base", base, tip]);
                same(&f, &["merge-base", "--end-of-options", base, tip]);
                same(&f, &["merge-base", "--is-ancestor", base, tip]);
                // The one ancestry query (P2HELPERS) reads in-process and
                // answers as git does.
                same(&f, &ancestor_args(base, tip));
                assert_eq!(
                    is_ancestor_in_common(&f.common, base, tip).unwrap(),
                    git_answer(&f, &ancestor_args(base, tip)).code == 0,
                    "{base} in {tip}"
                );
            }
        }
        for root in [c[0].as_str(), &other] {
            same(
                &f,
                &[
                    "diff-tree",
                    "--ignore-submodules=none",
                    "-r",
                    "--no-commit-id",
                    "--no-renames",
                    "--name-only",
                    "-z",
                    "--root",
                    root,
                ],
            );
        }
        let mut heads = vec!["merge-base", "--independent"];
        heads.extend(ids.iter().copied());
        same(&f, &heads);
        same(&f, &["merge-base", "--independent", &c[1], &c[2], &c[4]]);
        for path in [
            "a.md",
            "sub",
            "sub/c.md",
            "sub/b.md",
            "x",
            "x/inner.md",
            "x/nope",
            "link",
            "mod",
            "run.sh",
            "nope",
            "a.md/deeper",
        ] {
            for at in [head.as_str(), &c[0], &c[3]] {
                same(
                    &f,
                    &[
                        "--literal-pathspecs",
                        "ls-tree",
                        "-z",
                        "--full-tree",
                        at,
                        "--",
                        path,
                    ],
                );
            }
        }
        for t in [tree.as_str(), &sub, &head] {
            same(&f, &["ls-tree", "-z", t]);
        }
        for o in [blob.as_str(), &tree, &head, &tag, &missing] {
            for how in ["-t", "-s", "blob"] {
                same(&f, &["cat-file", how, o]);
            }
        }
        let specs = [
            head.clone(),
            format!("{head}^1"),
            format!("{head}^2"),
            format!("{}^2", c[5]),
            format!("{}^1", c[0]),
            "refs/heads/main".into(),
            "refs/heads/main^{commit}".into(),
            "refs/heads/main^1".into(),
            "refs/tags/v1".into(),
            "refs/tags/v1^{commit}".into(),
            format!("{tag}^{{commit}}"),
            format!("{blob}^{{commit}}"),
            format!("{head}^{{tree}}"),
            missing.clone(),
            format!("{missing}^{{commit}}"),
            "refs/heads/nope".into(),
        ];
        for spec in &specs {
            same(&f, &["rev-parse", "--verify", "--quiet", spec]);
        }
        for r in [
            "refs/heads/main",
            "refs/heads/nope",
            "refs/tags/v1",
            "refs/heads",
        ] {
            same(&f, &["show-ref", "--verify", "--quiet", r]);
        }
        for prefixes in [
            &["refs/heads/"][..],
            &["refs/heads/", "refs/tags/"],
            &["refs/nope/"],
        ] {
            let mut args = vec!["for-each-ref", "--format=%(refname)"];
            args.extend_from_slice(prefixes);
            same(&f, &args);
        }
        // Abbreviated ids: the commits git lists for them, each peeled.
        for prefix in [&head[..7], &tag[..8], &blob[..9], &head[..]] {
            let listed = git_answer(&f, &["rev-parse", &format!("--disambiguate={prefix}")]);
            let mut theirs: Vec<String> = Vec::new();
            for oid in String::from_utf8_lossy(&listed.stdout).lines() {
                let peeled = git_answer(
                    &f,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{oid}^{{commit}}"),
                    ],
                );
                let id = String::from_utf8_lossy(&peeled.stdout).trim().to_owned();
                if peeled.code == 0 && !theirs.contains(&id) {
                    theirs.push(id);
                }
            }
            theirs.sort();
            let ours = commits_with_prefix(&f.common, prefix).unwrap().unwrap();
            assert_eq!(ours, theirs, "--disambiguate={prefix}");
        }
        // Longer than the repository's ids: nothing, answered here.
        let longer = format!("{head}0");
        assert_eq!(
            commits_with_prefix(&f.common, &longer).unwrap(),
            Some(Vec::new())
        );
    }

    #[test]
    fn full_commit_lookup_distinguishes_missing_from_unreadable() {
        let f = fixture("sha1");
        let head = f.commits.last().unwrap();
        let loose = f.common.join("objects").join(&head[..2]).join(&head[2..]);
        std::fs::remove_file(&loose).unwrap();
        assert_eq!(commits_with_prefix(&f.common, head).unwrap(), Some(vec![]));
        std::fs::create_dir(loose).unwrap();
        assert!(commits_with_prefix(&f.common, head).is_err());
    }

    /// [`range_messages`] against `log --format=%H%n%B%x00` over ranges with
    /// merges, then a commit stored in ISO-8859-1: its stored bytes, which
    /// keep an ASCII trailer as git's re-encoded copy does. A missing end
    /// gives `None`, and nothing starts git.
    fn range_messages_read_as_git_logs_them(format: &str) {
        let f = fixture(format);
        let c = &f.commits;
        let head = c.last().unwrap().clone();
        for (base, tip) in [(c[0].as_str(), head.as_str()), (&c[2], &c[0])] {
            let ours = range_messages(&f.common, base, tip).unwrap().unwrap();
            let log = git_answer(
                &f,
                &[
                    "log",
                    "--no-show-signature",
                    "--format=%H%n%B%x00",
                    "--end-of-options",
                    &format!("{base}..{tip}"),
                ],
            );
            let theirs: Vec<(String, Vec<u8>)> = log
                .stdout
                .split(|b| *b == 0)
                .map(|m| m.strip_prefix(b"\n").unwrap_or(m))
                .filter(|m| !m.is_empty())
                .map(|m| {
                    let at = m.iter().position(|b| *b == b'\n').unwrap();
                    (
                        String::from_utf8(m[..at].to_vec()).unwrap(),
                        m[at + 1..].to_vec(),
                    )
                })
                .collect();
            assert_eq!(ours, theirs, "{base}..{tip}");
        }
        let missing = "1".repeat(head.len());
        assert!(
            range_messages(&f.common, &missing, &head)
                .unwrap()
                .is_none()
        );
        assert!(
            range_messages(&f.common, "refs/heads/nope", &head)
                .unwrap()
                .is_none()
        );
        // A commit naming another encoding: caf\xe9 in ISO-8859-1.
        let file = f.top.join("latin1-message");
        std::fs::write(&file, b"caf\xe9 change\n\nTask: task-1\n").unwrap();
        ok(
            &f.top,
            &[
                "-c",
                "i18n.commitEncoding=ISO-8859-1",
                "commit",
                "--quiet",
                "--allow-empty",
                "-F",
                file.to_str().unwrap(),
            ],
            100,
        );
        let latin = ok(&f.top, &["rev-parse", "HEAD"], 0);
        let parent = ok(&f.top, &["rev-parse", "HEAD^"], 0);
        let ours = range_messages(&f.common, &parent, &latin).unwrap().unwrap();
        assert_eq!(
            ours,
            vec![(latin, b"caf\xe9 change\n\nTask: task-1\n".to_vec())]
        );
    }

    /// [`clean_remerge`]: a merge git made of changes to different lines
    /// is clean, and one that took a side's file while the other side
    /// changed it, a hand edit in the merge, a hand-resolved conflict, a
    /// binary file and a commit that isn't a merge aren't.
    #[test]
    fn clean_remerge_accepts_only_what_a_clean_merge_of_the_parents_gives() {
        let f = fixture("sha1");
        let top = &f.top;
        let mut when = 300;
        let mut run = |args: &[&str]| {
            when += 1;
            ok(top, args, when)
        };
        let text = |changes: &[(usize, &str)]| {
            let mut lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
            for (i, l) in changes {
                lines[*i] = (*l).to_string();
            }
            lines.join("\n") + "\n"
        };
        let write = |path: &str, body: &[u8]| std::fs::write(top.join(path), body).unwrap();
        let main = run(&["rev-parse", "--abbrev-ref", "HEAD"]);
        write("a.txt", text(&[]).as_bytes());
        write("b.bin", b"\0base\n");
        run(&["add", "a.txt", "b.bin"]);
        run(&["commit", "--quiet", "-m", "base"]);
        let base = run(&["rev-parse", "HEAD"]);
        let paths = ["a.txt".to_string()];
        // Each case: a side branch and main change the files, then main
        // merges the side, with `edit` run before the merge commits.
        let mut case = |side: &[(usize, &str)],
                        ours: &[(usize, &str)],
                        edit: &dyn Fn(),
                        bin: bool|
         -> String {
            run(&["checkout", "--quiet", "-B", "remerge-main", &base]);
            run(&["checkout", "--quiet", "-B", "remerge-side", &base]);
            write("a.txt", text(side).as_bytes());
            if bin {
                write("b.bin", b"\0side\n");
            }
            run(&["commit", "--quiet", "-am", "side"]);
            run(&["checkout", "--quiet", "remerge-main"]);
            write("a.txt", text(ours).as_bytes());
            if bin {
                write("b.bin", b"\0main\n");
            }
            run(&["commit", "--quiet", "-am", "main"]);
            // A conflicting merge exits non-zero; `edit` resolves it.
            git(
                top,
                &["merge", "--quiet", "--no-ff", "--no-commit", "remerge-side"],
                0,
            );
            edit();
            run(&["add", "-A"]);
            run(&["commit", "--quiet", "--no-edit"]);
            run(&["rev-parse", "HEAD"])
        };
        let clean = case(&[(1, "two, side")], &[(14, "fifteen, main")], &|| {}, false);
        assert_eq!(
            clean_remerge(&f.common, &clean, &paths).unwrap(),
            Some(true)
        );
        let took_ours = case(
            &[(1, "two, side")],
            &[(14, "fifteen, main")],
            &|| {
                write("a.txt", text(&[(14, "fifteen, main")]).as_bytes());
            },
            false,
        );
        // Taking one parent's file where the other changed it drops that
        // change: the remerge diff shows it (GATEPATHS F4).
        assert_eq!(
            clean_remerge(&f.common, &took_ours, &paths).unwrap(),
            Some(false)
        );
        let evil = case(
            &[(1, "two, side")],
            &[(14, "fifteen, main")],
            &|| {
                write(
                    "a.txt",
                    text(&[(1, "two, side"), (9, "ten, by hand"), (14, "fifteen, main")])
                        .as_bytes(),
                );
            },
            false,
        );
        assert_eq!(
            clean_remerge(&f.common, &evil, &paths).unwrap(),
            Some(false)
        );
        let resolved = case(
            &[(1, "two, side")],
            &[(1, "two, main")],
            &|| {
                write("a.txt", text(&[(1, "two, both")]).as_bytes());
            },
            false,
        );
        assert_eq!(
            clean_remerge(&f.common, &resolved, &paths).unwrap(),
            Some(false)
        );
        let binary = case(
            &[(1, "two, side")],
            &[(14, "fifteen, main")],
            &|| {
                write("b.bin", b"\0both\n");
            },
            true,
        );
        assert_eq!(
            clean_remerge(&f.common, &binary, &["b.bin".to_string()]).unwrap(),
            Some(false)
        );
        assert_eq!(
            clean_remerge(&f.common, &binary, &paths).unwrap(),
            Some(true)
        );
        let parent = run(&["rev-parse", &format!("{clean}^1")]);
        assert_eq!(
            clean_remerge(&f.common, &parent, &paths).unwrap(),
            Some(false)
        );
        // A criss-cross merge: x and y merge each other, so the final merge
        // has two merge bases. Its virtual base isn't modeled (GATEPATHS
        // F7): no path it changed is clean, a merge git calls clean
        // included, and a path the merge and both parents agree on is. With
        // x renaming the file y edits, git carries the edit through the
        // rename; a hand resolution there isn't clean either.
        let mut criss_cross = |rename: bool, edit: &dyn Fn()| -> String {
            let file = if rename { "c.txt" } else { "a.txt" };
            run(&["checkout", "--quiet", "-B", "cc-x", &base]);
            if rename {
                run(&["mv", "a.txt", "c.txt"]);
            } else {
                write("a.txt", text(&[(1, "two, x")]).as_bytes());
            }
            run(&["commit", "--quiet", "-am", "x"]);
            let x = run(&["rev-parse", "HEAD"]);
            run(&["checkout", "--quiet", "-B", "cc-y", &base]);
            write("a.txt", text(&[(14, "fifteen, y")]).as_bytes());
            run(&["commit", "--quiet", "-am", "y"]);
            let y = run(&["rev-parse", "HEAD"]);
            run(&["merge", "--quiet", "--no-ff", "--no-edit", &x]);
            run(&["checkout", "--quiet", "cc-x"]);
            run(&["merge", "--quiet", "--no-ff", "--no-edit", &y]);
            let x_line = if rename { (2, "three") } else { (1, "two, x") };
            write(
                file,
                text(&[x_line, (5, "six, x"), (14, "fifteen, y")]).as_bytes(),
            );
            run(&["commit", "--quiet", "-am", "x again"]);
            git(
                top,
                &["merge", "--quiet", "--no-ff", "--no-commit", "cc-y"],
                0,
            );
            edit();
            run(&["add", "-A"]);
            run(&["commit", "--quiet", "--no-edit"]);
            run(&["rev-parse", "HEAD"])
        };
        let crossed = criss_cross(false, &|| {});
        let renamed = criss_cross(true, &|| {
            write(
                "c.txt",
                text(&[(5, "six, x"), (9, "ten, by hand"), (14, "fifteen, y")]).as_bytes(),
            );
        });
        for m in [&crossed, &renamed] {
            let bases = run(&["merge-base", "--all", &format!("{m}^1"), &format!("{m}^2")]);
            assert_eq!(bases.lines().count(), 2, "{bases}");
        }
        assert_eq!(
            clean_remerge(&f.common, &crossed, &paths).unwrap(),
            Some(false)
        );
        assert_eq!(
            clean_remerge(&f.common, &crossed, &["b.bin".to_string()]).unwrap(),
            Some(true)
        );
        assert_eq!(
            clean_remerge(&f.common, &renamed, &["c.txt".to_string()]).unwrap(),
            Some(false)
        );
        run(&["checkout", "--quiet", &main]);
    }

    /// [`in_history_of`] against `merge-base --is-ancestor` for every
    /// commit, a ref, and a missing one; a missing tip gives `None`.
    fn in_history_of_answers_as_git_does(format: &str) {
        let f = fixture(format);
        let head = f.commits.last().unwrap().clone();
        let other = ok(&f.top, &["rev-parse", "other"], 0);
        let missing = "1".repeat(head.len());
        let mut asked: Vec<&str> = f.commits.iter().map(String::as_str).collect();
        asked.extend([other.as_str(), "refs/heads/side", missing.as_str()]);
        for tip in [head.as_str(), &f.commits[2], "refs/heads/main"] {
            let ours = in_history_of(&f.common, &asked, tip).unwrap().unwrap();
            let theirs: Vec<bool> = asked
                .iter()
                .map(|c| git_answer(&f, &["merge-base", "--is-ancestor", c, tip]).code == 0)
                .collect();
            assert_eq!(ours, theirs, "{tip}");
        }
        assert!(
            in_history_of(&f.common, &asked, &missing)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn in_history_of_answers_as_git_does_in_sha1() {
        in_history_of_answers_as_git_does("sha1");
    }

    #[test]
    fn in_history_of_answers_as_git_does_in_sha256() {
        in_history_of_answers_as_git_does("sha256");
    }

    #[test]
    fn range_messages_read_as_git_logs_them_in_sha1() {
        range_messages_read_as_git_logs_them("sha1");
    }

    #[test]
    fn range_messages_read_as_git_logs_them_in_sha256() {
        range_messages_read_as_git_logs_them("sha256");
    }

    #[test]
    fn every_read_answers_as_git_does_in_sha1() {
        every_read_answers_as_git_does("sha1");
    }

    #[test]
    fn every_read_answers_as_git_does_in_sha256() {
        every_read_answers_as_git_does("sha256");
    }

    /// [`blobs_under`] against `ls-tree -r -l` in the worktree.
    fn blobs_list_as_ls_tree_does(format: &str) {
        let f = fixture(format);
        for rev in ["main", "side", "refs/heads/main", "v1"] {
            let none = crate::with_worktree_trust(&crate::WorktreeTrust::default(), || {
                blobs_under(&f.top, rev, "")
            });
            assert_eq!(none.unwrap(), None, "an empty prefix goes to git");
            for prefix in [
                "sub",
                "sub/",
                "x",
                "x/inner.md",
                "a.md",
                "nope",
                "mod",
                "a.md/b",
                "a.md/",
                "x/inner.md/",
                "mod/",
                "link",
                "link/",
            ] {
                let literal = format!(":(literal){prefix}");
                let listed = ok(
                    &f.top,
                    &[
                        "ls-tree",
                        "-r",
                        "-l",
                        "-z",
                        "--full-tree",
                        rev,
                        "--",
                        &literal,
                    ],
                    0,
                );
                let theirs: Vec<Blob> = listed
                    .split('\0')
                    .filter(|r| !r.is_empty())
                    .filter_map(|r| {
                        let (meta, path) = r.split_once('\t')?;
                        let mut m = meta.split_whitespace();
                        let (_, kind, oid, size) = (m.next()?, m.next()?, m.next()?, m.next()?);
                        (kind == "blob").then(|| Blob {
                            path: path.as_bytes().to_vec(),
                            oid: oid.to_owned(),
                            size: size.parse().unwrap(),
                        })
                    })
                    .collect();
                let ours = crate::with_worktree_trust(&crate::WorktreeTrust::default(), || {
                    blobs_under(&f.top, rev, prefix)
                })
                .unwrap()
                .unwrap_or_else(|| panic!("not read in-process: {rev} {prefix}"));
                assert_eq!(ours, theirs, "{rev} -- {prefix:?}");
            }
        }
    }

    #[test]
    fn blobs_list_as_ls_tree_does_in_sha1_and_sha256() {
        blobs_list_as_ls_tree_does("sha1");
        blobs_list_as_ls_tree_does("sha256");
    }

    #[test]
    fn lag_counts_as_rev_list_left_right_does() {
        let f = fixture("sha1");
        let git_dir = f.top.join(".git");
        for head in ["main", "side", "other"] {
            ok(&f.top, &["checkout", "-q", "-f", head], 0);
            for main in ["main", "side", "refs/heads/other", "nope"] {
                let full = ["refs/heads/", "refs/remotes/", ""]
                    .iter()
                    .map(|p| format!("{p}{main}"))
                    .filter(|r| r.starts_with("refs/"))
                    .find(|r| {
                        git(&f.top, &["show-ref", "--verify", "--quiet", r], 0)
                            .status
                            .success()
                    });
                let theirs = full.map(|full| {
                    let counts = ok(
                        &f.top,
                        &[
                            "rev-list",
                            "--left-right",
                            "--count",
                            &format!("HEAD...{full}"),
                        ],
                        0,
                    );
                    let mut n = counts.split_whitespace().map(|n| n.parse::<u64>().unwrap());
                    (full, n.next().unwrap(), n.next().unwrap())
                });
                let ours = lag(&git_dir, main).expect("read in-process");
                assert_eq!(ours, theirs, "HEAD {head} against {main}");
            }
        }
    }

    #[test]
    fn grafts_a_shallow_clone_and_other_shapes_go_to_git() {
        let f = fixture("sha1");
        let head = f.commits.last().unwrap().clone();
        // Shapes it doesn't read.
        for args in [
            vec!["rev-list", "--all"],
            vec!["rev-list", "--end-of-options", "HEAD"],
            vec!["rev-list", "--max-count=1", "--end-of-options", &head[..10]],
            vec!["diff", "-M", "--name-only", "-z", &head, &head],
            vec!["log", "--name-only", &head],
        ] {
            assert_eq!(read(&f.common, &args).unwrap(), None, "{args:?}");
        }
        let walk = [
            "rev-list",
            "--max-count=5",
            "--end-of-options",
            head.as_str(),
        ];
        assert!(read(&f.common, &walk).unwrap().is_some());
        std::fs::write(f.common.join("shallow"), format!("{}\n", f.commits[2])).unwrap();
        assert_eq!(read(&f.common, &walk).unwrap(), None);
        std::fs::remove_file(f.common.join("shallow")).unwrap();
        std::fs::create_dir_all(f.common.join("info")).unwrap();
        std::fs::write(f.common.join("info/grafts"), format!("{}\n", f.commits[2])).unwrap();
        assert_eq!(read(&f.common, &walk).unwrap(), None);
    }

    #[test]
    fn a_fifo_at_a_ref_or_its_log_is_refused_without_blocking() {
        let f = fixture("sha1");
        let fifo = |p: &Path| {
            let status = Command::new("mkfifo").arg(p).status().unwrap();
            assert!(status.success());
        };
        fifo(&f.common.join("refs/heads/stuck"));
        let err = read(
            &f.common,
            &[
                "rev-list",
                "--max-count=5",
                "--end-of-options",
                "refs/heads/stuck",
            ],
        )
        .unwrap_err();
        assert!(err.to_string().contains("isn't a regular file"), "{err}");
        let log = f.common.join("logs/refs/heads/main");
        std::fs::remove_file(&log).unwrap();
        fifo(&log);
        let err = read(
            &f.common,
            &[
                "rev-list",
                "--walk-reflogs",
                "--max-count=5",
                "--end-of-options",
                "refs/heads/main",
            ],
        )
        .unwrap_err();
        assert!(err.to_string().contains("isn't a regular file"), "{err}");
    }

    /// Random histories whose commits all share one commit time, where
    /// a walk can't order commits by time: every `base..head` range, and
    /// its first-parent line, lists exactly the commits `head` reaches
    /// and `base` doesn't, and a sample of them lists what git lists.
    #[test]
    fn ranges_answer_as_git_does_when_commits_share_a_time() {
        for seed in 1..=10u64 {
            let dir = std::env::temp_dir().join(format!("mdkg-ties-{}-{seed}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            let top = std::fs::canonicalize(&dir).unwrap();
            let scratch = Scratch(top.clone());
            crate::test_git::init(&top, "main");
            let tree = ok(&top, &["mktree"], 0);
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut next = |n: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % n as u64) as usize
            };
            let mut commits: Vec<String> = Vec::new();
            for i in 0..24 {
                let mut args = vec!["commit-tree".to_owned(), tree.clone()];
                let msg = format!("c{i}");
                if !commits.is_empty() {
                    let first = commits.len() - 1 - next(commits.len().min(4));
                    args.extend(["-p".to_owned(), commits[first].clone()]);
                    if commits.len() > 3 && next(3) == 0 {
                        let second = next(commits.len());
                        if second != first {
                            args.extend(["-p".to_owned(), commits[second].clone()]);
                        }
                    }
                }
                args.extend(["-m".to_owned(), msg]);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                commits.push(ok(&top, &args, 0));
            }
            let f = Fixture {
                _scratch: scratch,
                common: top.join(".git"),
                top: top.clone(),
                commits: Vec::new(),
            };
            let set = |out: &[u8]| -> BTreeSet<String> {
                String::from_utf8_lossy(out)
                    .lines()
                    .map(str::to_owned)
                    .collect()
            };
            // Each commit's ancestors (itself included), from one listing.
            let mut every = vec!["rev-list", "--parents"];
            every.extend(commits.iter().map(String::as_str));
            let listing = ok(&top, &every, 0);
            let mut parents: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for line in listing.lines() {
                let mut ids = line.split(' ').map(str::to_owned);
                let id = ids.next().unwrap();
                parents.insert(id, ids.collect());
            }
            let reach = |from: &str, first_only: bool| -> BTreeSet<String> {
                let (mut out, mut todo) = (BTreeSet::new(), vec![from.to_owned()]);
                while let Some(id) = todo.pop() {
                    if out.insert(id.clone()) {
                        let ps = &parents[&id];
                        let n = if first_only {
                            ps.len().min(1)
                        } else {
                            ps.len()
                        };
                        todo.extend(ps[..n].iter().cloned());
                    }
                }
                out
            };
            let mut asked = 0;
            for (i, base) in commits.iter().enumerate() {
                let hidden = reach(base, false);
                for (j, head) in commits.iter().enumerate() {
                    let spec = format!("{base}..{head}");
                    for first_parent in [false, true] {
                        let mut args = vec!["rev-list"];
                        if first_parent {
                            args.push("--first-parent");
                        }
                        args.extend(["--end-of-options", &spec]);
                        let ours = read(&f.common, &args).unwrap().unwrap();
                        let ours = set(&ours.stdout);
                        let want: BTreeSet<String> = reach(head, first_parent)
                            .difference(&hidden)
                            .cloned()
                            .collect();
                        assert_eq!(ours, want, "seed {seed}: {args:?}");
                        if (i * 7 + j * 3 + seed as usize).is_multiple_of(31) {
                            asked += 1;
                            let theirs = git_answer(&f, &args);
                            assert_eq!(set(&theirs.stdout), want, "git, seed {seed}: {args:?}");
                        }
                    }
                }
            }
            assert!(asked > 20, "{asked}");
        }
    }
}
