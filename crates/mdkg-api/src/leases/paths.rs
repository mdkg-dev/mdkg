//! A lease's path and merge state, read once per operation. The existing
//! queries and conservative failure behavior are shared without change.
use super::graph::git;
use super::model::*;
use super::repo::{Repo, is_named_scope};
use mdkg_coord::{Coordinator, Lease, LeaseId, Scope, Status};
use mdkg_format::{Code, Diagnostic};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

/// The worktree's own commits, newest first, from its HEAD reflog: each
/// `commit:`, `commit (amend):` or `commit (initial):` entry (never a
/// fast-forward, merge, pull, rebase, cherry-pick or reset: what those
/// bring in is someone else's work, or the holder's replayed, #16988),
/// with the entry's time in milliseconds. `None` when git can't say.
pub fn own_commits(top: &Path) -> Option<Vec<OwnCommit>> {
    let out = git::command(top)
        .args([
            "reflog",
            "show",
            "--max-count=500",
            "--date=unix",
            "--format=%H %gd %gs",
            "HEAD",
        ])
        .run(None)
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut commits = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let mut parts = line.splitn(3, ' ');
        let (Some(sha), Some(at), Some(subject)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Some(at) = at
            .strip_prefix("HEAD@{")
            .and_then(|t| t.strip_suffix('}'))
            .and_then(|t| t.parse::<u64>().ok())
            .map(|secs| secs.saturating_mul(1000))
        else {
            continue;
        };
        let own = ["commit:", "commit (amend):", "commit (initial):"]
            .iter()
            .any(|p| subject.starts_with(p));
        if own && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            // The reflog is newest first: the next entry is the HEAD an
            // amend replaced. One the window cut off is unknown.
            let replaced = subject
                .starts_with("commit (amend):")
                .then(|| {
                    lines
                        .peek()
                        .and_then(|l| l.split(' ').next())
                        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
                        .map(str::to_string)
                })
                .flatten();
            commits.push(OwnCommit {
                at,
                sha: sha.to_string(),
                replaced,
            });
        }
    }
    Some(commits)
}

/// Whether the commit `sha`, recorded in the reflog second that began at
/// `at`, was made at or after `since_ms` (LEASEPARKSCAN R2). A commit
/// recorded in a later second was, and one in an earlier second wasn't.
/// The reflog can't order a commit in `since_ms`'s own second, so its
/// object's write time decides, to the millisecond: `git commit` writes
/// the commit object just before the reflog entry, and a loose object's
/// modified time is when it was written. Written at or after `since_ms`,
/// it counts (a commit in the same second as its lease grant, after it);
/// written before, it doesn't (a claim made just after a commit keeps its
/// protection). A write time that can't be the commit's (more than a
/// second from its reflog entry: a dated commit, or an object written
/// again later) or none (the object was packed since) leaves the tie
/// unordered, and an unordered tie doesn't count, as before. That is
/// deliberately conservative (review 1 F3): it keeps a clean lease held,
/// never frees one whose commit might predate it, and git has no other
/// sub-second record of the commit to read in-process.
pub fn made_since(top: &Path, sha: &str, at: u64, since_ms: u64) -> bool {
    if at >= since_ms {
        return true;
    }
    if at.saturating_add(1000) <= since_ms {
        return false;
    }
    object_written_ms(top, sha).is_some_and(|written| {
        written.saturating_add(1000) >= at
            && written < at.saturating_add(1000)
            && written >= since_ms
    })
}

/// When the loose object `sha` of the repository `top` belongs to was
/// written, in milliseconds since the epoch: its file's modified time,
/// read in-process. `None` when it isn't a loose object there.
pub fn object_written_ms(top: &Path, sha: &str) -> Option<u64> {
    if sha.len() < 3 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let common = mdkg_git::checked_worktree(top).ok()?.common;
    let (dir, file) = sha.split_at(2);
    let modified = std::fs::symlink_metadata(common.join("objects").join(dir).join(file))
        .ok()?
        .modified()
        .ok()?;
    let ms = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    u64::try_from(ms).ok()
}

/// One of a worktree's own commits in its HEAD reflog ([`own_commits`]).
#[derive(Debug, Clone)]
pub struct OwnCommit {
    /// When the reflog recorded it, in whole seconds as milliseconds.
    pub at: u64,
    pub sha: String,
    /// For an amend, the commit it replaced, when the reflog still has it.
    pub replaced: Option<String>,
}

/// The paths an amend of `replaced` into `sha` changed: those of `sha`'s
/// own change that also differ from `replaced`. A path the amended commit
/// carries over unchanged was committed by the earlier commit, not now.
pub fn amend_paths(top: &Path, replaced: &str, sha: &str) -> Option<Vec<Scope>> {
    let own = commit_paths(top, sha)?;
    let out = git::command(top)
        .args([
            "diff-tree",
            "-r",
            "--no-commit-id",
            "--name-only",
            "-z",
            replaced,
            sha,
        ])
        .run(None)
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let changed: Vec<&[u8]> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .collect();
    Some(
        own.into_iter()
            .filter(|p| changed.iter().any(|c| *c == p.as_str().as_bytes()))
            .collect(),
    )
}

/// The paths commit `sha`'s own change touches, relative to the top.
pub fn commit_paths(top: &Path, sha: &str) -> Option<Vec<Scope>> {
    let out = git::command(top)
        .args([
            "diff-tree",
            "-r",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-z",
            sha,
        ])
        .run(None)
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| Scope::new(String::from_utf8_lossy(p).into_owned()))
            .collect(),
    )
}

/// What the strict clean test reads from git in one worktree, once a
/// command, for a layout the in-process read ([`strictly_clean_here`])
/// leaves to git: git status's untracked and ignored entries and changes,
/// and the index's entries with their tags. Paths are relative to the
/// worktree's top, as git spells them.
#[derive(Debug)]
pub struct StrictRead {
    /// `git status` entries: (path, is a folder entry).
    pub status: Vec<(String, bool)>,
    /// `git ls-files -v -s` entries: (path, hidden, submodule), hidden
    /// meaning assume-unchanged, skip-worktree or a submodule.
    pub index: Vec<(String, bool, bool)>,
}

/// One `git status --porcelain=v1 -z` read in `top`, over `dir` (a folder
/// as git spelled it) or the whole worktree: (path, is a folder entry).
pub fn status_entries(top: &Path, dir: Option<&str>) -> Option<Vec<(String, bool)>> {
    let cmd = git::command(top).args([
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
    ]);
    let cmd = match dir {
        // Inside an untracked or ignored folder: each file by itself.
        Some(d) => cmd
            .args(["--untracked-files=all", "--ignored=traditional", "--"])
            .arg(format!(":(literal){d}")),
        // The whole worktree: such a folder as one entry, so nothing walks
        // a large ignored folder (`target/`) unless a lease is in it.
        None => cmd.args(["--untracked-files=normal", "--ignored=matching"]),
    };
    let out = cmd.run(None).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|e| e.len() > 3)
            .map(|e| {
                let path = String::from_utf8_lossy(&e[3..]).into_owned();
                let folder = path.ends_with('/');
                (path, folder)
            })
            .collect(),
    )
}

impl StrictRead {
    pub fn of(top: &Path) -> Option<StrictRead> {
        let status = status_entries(top, None)?;
        let files = git::command(top)
            .args(["ls-files", "-v", "-s", "-z"])
            .run(None)
            .ok()?;
        if !files.status.success() {
            return None;
        }
        // `ls-files -v -s`: `<tag> <mode> <object> <stage>\t<path>`. A
        // lowercase tag is assume-unchanged, `S` skip-worktree, and mode
        // 160000 a submodule.
        let index = files
            .stdout
            .split(|b| *b == 0)
            .filter_map(|e| {
                let tab = e.iter().position(|b| *b == b'\t')?;
                let tag = *e.first()?;
                let submodule = e.get(2..8) == Some(b"160000");
                let hidden = tag.is_ascii_lowercase() || tag == b'S' || submodule;
                Some((
                    String::from_utf8_lossy(&e[tab + 1..]).into_owned(),
                    hidden,
                    submodule,
                ))
            })
            .collect();
        Some(StrictRead { status, index })
    }
}

/// Whether `scope` has nothing uncommitted in the worktree at `top` by a
/// stricter test than [`Changes::of`] (#16983, #17070), for `release
/// --clean` and `--committed` and for status's and holds' `clean`: git
/// status with submodules and ignored files must find nothing under it (an
/// ignored draft is open work, #17073), and no index entry
/// under it may be assume-unchanged or skip-worktree (git status can't see
/// edits to those) or a submodule (edits inside one aren't this index's to
/// see). Every entry is matched to the scope by [`Scope`] alone, the
/// comparison claims use (any letter case, #18144): git is never asked to
/// match the scope. `None` when git can't say.
pub fn strictly_clean(top: &Path, scope: &Scope, read: &StrictRead) -> Option<bool> {
    let exists = || top.join(scope.as_str()).symlink_metadata().is_ok();
    let mut around = Vec::new();
    for (raw, folder) in &read.status {
        let path = Scope::new(raw.as_str());
        if scope.contains(&path) {
            return Some(false);
        }
        // An untracked or ignored folder around the scope: what's in it
        // is read file by file, below. A sibling's folder isn't open work
        // under the scope (#18021).
        if *folder && path.contains(scope) {
            around.push(raw.as_str());
        }
    }
    for dir in around {
        for (raw, folder) in status_entries(top, Some(dir))? {
            let path = Scope::new(raw.as_str());
            // A folder git won't list inside (an untracked nested
            // repository) is open work under the scope only when the
            // scope's path is there (#17125).
            if scope.contains(&path) || (folder && path.contains(scope) && exists()) {
                return Some(false);
            }
        }
    }
    // A hidden entry under the scope, or a submodule around it (the scope
    // is inside a submodule, whose edits this index can't see).
    // A hidden file above the scope (a sparse checkout's skipped file over
    // a `--new` path) isn't (#18265).
    let hidden = read.index.iter().any(|(raw, hidden, submodule)| {
        let path = Scope::new(raw.as_str());
        (*hidden && scope.contains(&path)) || (*submodule && path.contains(scope))
    });
    Some(!hidden)
}

/// [`strictly_clean`] answered in process (LEASECLEAN), from the worktree's
/// own index read (`tracked`, [`mdkg_git::tracked`]) and the checkout
/// walker over the scope's folders ([`mdkg_git::walk`]), with no `git`
/// started: a change git sees, an assume-unchanged or skip-worktree entry,
/// or anything the index doesn't list (an untracked or ignored file, an
/// ignored folder, a nested repository) under the scope, or a nested
/// repository around the scope that holds its path (#17125). Every path is
/// matched to the scope by [`Scope`] alone, as there. A layout the walk
/// doesn't read is [`mdkg_git::Refusal::Unanswered`], which [`StrictRead`]
/// then reads; any other refusal (its budget, a moved checkout) is the
/// caller's "can't say".
pub fn strictly_clean_here(
    top: &Path,
    scope: &Scope,
    tracked: &mdkg_git::Tracked,
) -> Result<bool, mdkg_git::Refusal> {
    use mdkg_git::Place;
    use mdkg_git::walk::Class;
    use mdkg_git::walk::{Anchor, CHECKOUT_CLASSES, Excludes, Walk};
    let scope_of = |p: &Path| Scope::new(String::from_utf8_lossy(p.as_os_str().as_bytes()));
    let under = |p: &std::path::PathBuf| scope.contains(&scope_of(p));
    if tracked
        .staged
        .iter()
        .chain(&tracked.unstaged)
        .chain(&tracked.flagged)
        .any(under)
    {
        return Ok(false);
    }
    let checkout = mdkg_git::children::without_spawn(|| mdkg_git::checked_worktree(top))
        .ok()
        .and_then(Result::ok)
        .ok_or(mdkg_git::Refusal::Unanswered {
            layout: mdkg_git::Layout::Discovery,
            at: PathBuf::new(),
        })?;
    let place = |rel: &Path| {
        let path = scope_of(rel);
        if scope.contains(&path) {
            Place::Under
        } else if path.contains(scope) {
            Place::Above
        } else {
            Place::Outside
        }
    };
    let how = Walk {
        scope: &place,
        want: CHECKOUT_CLASSES,
        excludes: Excludes::Refuse,
    };
    let mut open = None;
    mdkg_git::walk::walk(
        Anchor::Checkout(&checkout),
        &how,
        &mdkg_git::Budget::DEFAULT,
        &mut |entry| {
            let found = match (entry.place, entry.class) {
                (Place::Under, _) => Ok(true),
                // A nested repository around the scope: open work only
                // when the scope's own path is in it (#17125).
                (Place::Above, Class::Nested) => {
                    let depth = entry.path.components().count();
                    let below: PathBuf =
                        Path::new(scope.as_str()).components().skip(depth).collect();
                    entry.holds(&below)
                }
                _ => Ok(false),
            };
            match found {
                Ok(false) => std::ops::ControlFlow::Continue(()),
                found => {
                    open = Some(found);
                    std::ops::ControlFlow::Break(())
                }
            }
        },
    )?;
    match open {
        Some(found) => found.map(|open| !open),
        None => Ok(true),
    }
}

/// The commit HEAD names in the worktree at `top`, if any.
pub fn head_commit(top: &Path) -> Option<String> {
    // In-process where it can be (no `git` started), as `rev-parse
    // --verify --quiet HEAD^{commit}` answers.
    let sha = mdkg_git::rev_verify(top, "HEAD^{commit}").ok()??;
    (!sha.is_empty() && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

/// The files under `scope` that conflict when the commits `ours` and
/// `theirs` are merged, by `git merge-tree --write-tree` in `top` (git
/// 2.38 or later; it writes only objects, never a ref or the worktree).
/// `None` when git can't say: no common history, an older git, or an
/// error.
pub fn merge_tree_conflicts(
    top: &Path,
    ours: &str,
    theirs: &str,
    scope: &Scope,
) -> Option<Vec<String>> {
    if ours == theirs {
        return Some(Vec::new());
    }
    let out = git::command(top)
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            ours,
            theirs,
        ])
        .run(None)
        .ok()?;
    match out.status.code() {
        Some(0) => return Some(Vec::new()),
        Some(1) => {}
        _ => return None,
    }
    let mut paths: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .skip(1)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .filter(|p| scope.overlaps(&Scope::new(p.clone())))
        .collect();
    paths.sort();
    paths.dedup();
    Some(paths)
}

/// Whether git config, in any scope, defines a merge driver
/// (`merge.<name>.driver`) other than mdkg's own node-file driver exactly
/// as install and init write it for this binary, or makes mdkg's driver
/// the default (`merge.default`): then a merge-tree probe could run it, so
/// the advisory check doesn't run (#17101). mdkg's driver is selected only
/// by the graph's committed `.mdkg/.gitattributes`, which mdkg's own git
/// never reads (its attributes come from the empty tree), so the probe
/// starts no driver. Another command under that driver's name could be
/// selected by `info/attributes`, and counts as any other driver. True too
/// when git can't say.
pub fn merge_drivers_configured(top: &Path, own: Option<&str>) -> bool {
    let Ok(out) = git::command(top)
        .args([
            "config",
            "--null",
            "--get-regexp",
            r"^merge\.(default|.+\.driver)$",
        ])
        .run(None)
    else {
        return true;
    };
    // Exit 1: no such key.
    match out.status.code() {
        Some(1) => false,
        Some(0) => other_merge_driver(&out.stdout, own),
        _ => true,
    }
}

/// Whether `git config --null --get-regexp` output (each entry a key, a
/// line break and its value, then a NUL) holds a driver whose command
/// isn't `own`, mdkg's node-file driver for this binary, or makes mdkg's
/// driver the default.
pub fn other_merge_driver(listing: &[u8], own: Option<&str>) -> bool {
    let key_of_own = format!("merge.{}.driver", mdkg_git::merge::DRIVER);
    listing
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .any(|entry| {
            let text = String::from_utf8_lossy(entry);
            match text.split_once('\n') {
                Some(("merge.default", value)) => value == mdkg_git::merge::DRIVER,
                Some((key, value)) => key != key_of_own || own != Some(value),
                None => true,
            }
        })
}

/// The shared-lease merge advisory (#16942): for `l`, a shared or
/// branch-held path lease of `actor`'s, each co-holder whose worktree is
/// found and whose branch head conflicts with this worktree's under the
/// lease.
/// Committed content only; a co-holder whose worktree isn't found, or a
/// merge git can't judge, is left out.
pub fn lease_merge_conflicts(
    repo: &Repo,
    actor: &str,
    state: &Coordinator,
    l: &Lease,
    changes: &mut Changes,
) -> Vec<MergeConflict> {
    // `git merge-tree --write-tree` writes objects: never under
    // `--read-only`, which changes nothing in git (#18694).
    if !co_holdable(l)
        || !is_path_lease(l)
        || is_named_scope(&l.scope)
        || mdkg_coord_sqlite::store_writes_forbidden()
    {
        return Vec::new();
    }
    let mut owners: Vec<&str> = co_holders(state, l)
        .into_iter()
        .map(|h| h.owner.as_str())
        .filter(|o| *o != actor)
        .collect();
    owners.sort_unstable();
    owners.dedup();
    if owners.is_empty() {
        return Vec::new();
    }
    let Some(ours) = head_commit(&repo.top) else {
        return Vec::new();
    };
    // Never run a configured merge driver to give advice (#17101).
    if merge_drivers_configured(&repo.top, repo.own_merge_driver.as_deref()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for owner in owners {
        let Some(top) = owner_top(repo, actor, owner, changes) else {
            continue;
        };
        let Some(theirs) = head_commit(&top) else {
            continue;
        };
        if let Some(paths) = merge_tree_conflicts(&repo.top, &ours, &theirs, &l.scope)
            && !paths.is_empty()
        {
            out.push(MergeConflict {
                owner: owner.to_string(),
                paths,
            });
        }
    }
    out
}

/// The `coord.merge_conflict` warning for one co-holder's conflicts under
/// a shared lease. The paths are locations and the owner a holder, never prose.
pub fn merge_conflict_notice(c: &MergeConflict) -> Diagnostic {
    let mut d = Diagnostic::warning(
        Code::CoordMergeConflict,
        format!(
            "a merge of a co-holder's branch with yours conflicts in {} file(s) under your shared \
             lease (the files are this warning's locations, the co-holder its holder)",
            c.paths.len()
        ),
    )
    .held_by([c.owner.clone()]);
    let mut paths = c.paths.iter();
    if let Some(first) = paths.next() {
        d = d.at(first.clone(), None);
    }
    for p in paths {
        d = d.also_at(p.clone(), None);
    }
    d.with_hint("tell them what you change, or merge their work first; nothing is refused")
}

/// What `status` and `holds` say about an active path lease's paths, read
/// in its owner's worktree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathState {
    /// No changes, staged or not; `None` when git can't say or the
    /// owner's worktree isn't found.
    pub clean: Option<bool>,
    /// Clean, committed by the owner since it was granted, and judged in
    /// the owner's own worktree: the owner's `release --committed`
    /// releases it.
    pub committed: bool,
}

/// The worktree `owner`'s changes are judged in: this one for `actor`,
/// else the one named after the owner (an actor's default name), if
/// exactly one is.
pub fn owner_top(repo: &Repo, actor: &str, owner: &str, changes: &mut Changes) -> Option<PathBuf> {
    if owner == actor {
        return Some(repo.top.clone());
    }
    let named: Vec<&PathBuf> = changes
        .worktrees(&repo.top)
        .iter()
        .filter(|wt| {
            wt.file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(owner))
        })
        .collect();
    match named.as_slice() {
        [one] => Some((*one).clone()),
        _ => None,
    }
}

/// Each active path lease's [`PathState`], for every owner whose worktree
/// is found.
pub fn path_states(
    repo: &Repo,
    actor: &str,
    state: &Coordinator,
    now: u64,
) -> std::collections::HashMap<LeaseId, PathState> {
    let mut changes = Changes::default();
    let mut tops: std::collections::HashMap<String, Option<PathBuf>> =
        std::collections::HashMap::new();
    let mut out = std::collections::HashMap::new();
    for l in state.leases() {
        if !(l.confirmed && l.status == Status::Active && l.deadline > now && is_path_lease(l))
            || is_named_scope(&l.scope)
        {
            continue;
        }
        let ps = path_state(repo, actor, state, l, now, &mut changes, &mut tops);
        out.insert(l.id.clone(), ps);
    }
    out
}

/// One active path lease's [`PathState`], as `actor` sees it; `tops`
/// caches each owner's worktree.
pub fn path_state(
    repo: &Repo,
    actor: &str,
    state: &Coordinator,
    l: &Lease,
    now: u64,
    changes: &mut Changes,
    tops: &mut std::collections::HashMap<String, Option<PathBuf>>,
) -> PathState {
    let top = tops
        .entry(l.owner.clone())
        .or_insert_with(|| owner_top(repo, actor, &l.owner, changes))
        .clone();
    let Some(top) = top else {
        return PathState::default();
    };
    let clean = changes.strictly_clean(&top, l);
    // `release --committed` runs only in the holder's own worktree
    // (#18021): no promise where another actor works.
    let committed = clean == Some(true)
        && (l.owner != actor || owns_worktree(repo, actor))
        && changes.committed_since(&top, &l.scope, granted_at(state, l), now) == Some(true);
    PathState { clean, committed }
}

/// Whether `l`'s paths are clean in every worktree of the repository
/// whose folder is there, not only in the one its owner's changes are
/// judged in ([`owner_top`], by the owner's name): a holder may have
/// claimed from a worktree named otherwise, and a lease that still guards
/// uncommitted work anywhere is never released for its holder. `false`
/// when git can't say for one of them. It reads each worktree once a
/// command ([`Changes`]); a request calls it only for a lease whose owner's
/// worktree already shows it committed and clean.
pub fn clean_in_every_worktree(repo: &Repo, l: &Lease, changes: &mut Changes) -> bool {
    let worktrees: Vec<PathBuf> = changes
        .worktrees(&repo.top)
        .iter()
        .filter(|wt| wt.is_dir())
        .cloned()
        .collect();
    // Fails closed: a repository always lists its own worktree, so an
    // empty list means git couldn't enumerate them, and nothing is known
    // clean anywhere.
    !worktrees.is_empty()
        && worktrees
            .iter()
            .all(|wt| changes.strictly_clean_in(wt, &l.scope) == Some(true))
}

pub fn owns_worktree(repo: &Repo, actor: &str) -> bool {
    // Not `$MDKG_ACTOR`: a local authority wrapper inherits the client's
    // (#17066). An actor named otherwise keeps the first-quarter rule.
    repo.folder_actor().eq_ignore_ascii_case(actor)
}

/// The tracked paths with changes git can see in the worktree at `top`,
/// relative to the top: staged or unstaged. Untracked and ignored files
/// are [`strictly_clean`]'s to find, file by file: an untracked folder
/// listed as itself would make a missing path in it look dirty for a
/// sibling's sake (#18021). `None` when git can't say. Read by git only
/// for a layout the in-process index read leaves to it
/// ([`Changes::in_worktree`]).
pub fn changed_paths(top: &Path) -> Option<Vec<Scope>> {
    let out = git::command(top)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
            "--no-renames",
            "--ignore-submodules=all",
        ])
        .run(None)
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|e| e.len() > 3)
            .map(|e| Scope::new(String::from_utf8_lossy(&e[3..]).into_owned()))
            .collect(),
    )
}

/// Whether `l`'s path, anything in it, or a tracked file around it has
/// changes.
pub fn has_changes(l: &Lease, changed: &[Scope]) -> bool {
    changed.iter().any(|p| l.scope.overlaps(p))
}

/// Each worktree's changed paths, read once a command. A file lease
/// protects uncommitted edits only (decided 2026-10-30, #11980).
#[derive(Debug, Default)]
pub struct Changes {
    pub read: std::collections::HashMap<PathBuf, Option<Vec<Scope>>>,
    pub worktrees: Option<Vec<PathBuf>>,
    /// Each worktree's own commits ([`own_commits`]), read once.
    pub commits: std::collections::HashMap<PathBuf, Option<Vec<OwnCommit>>>,
    /// Each commit's paths ([`commit_paths`]), read once (#17074).
    pub paths: std::collections::HashMap<String, Option<Vec<Scope>>>,
    /// Each worktree's index read in process ([`mdkg_git::tracked`]),
    /// read once; `None` for a layout it leaves to git.
    pub tracked: std::collections::HashMap<PathBuf, Option<mdkg_git::Tracked>>,
    /// The worktrees whose in-process read refused for anything but a layout
    /// it doesn't answer (its budget, out of descriptors, a moved checkout, a
    /// file it couldn't read): git isn't asked for them, so such a refusal
    /// never escapes through git ("can't say"; design note §7).
    pub gave_up: std::collections::HashSet<PathBuf>,
    /// Each worktree's [`StrictRead`], read once, only for a scope the
    /// in-process read leaves to git.
    pub strict: std::collections::HashMap<PathBuf, Option<StrictRead>>,
    /// The commit git's post-commit hook runs for ([`release_after_commit`]).
    pub just_made: Option<String>,
}

impl Changes {
    /// Whether the worktree at `top` committed to `scope` since `since_ms`
    /// itself (#16988): one of its own commits ([`own_commits`]), made at
    /// or after `since_ms` ([`made_since`]) and recorded not after `now`,
    /// whose own change touches the scope. Every entry in the window
    /// counts, in any order (#17074: a backdated commit can be recorded
    /// after a later one). One dated in the future (a skewed clock)
    /// doesn't. `None` when git can't say.
    pub fn committed_since(
        &mut self,
        top: &Path,
        scope: &Scope,
        since_ms: u64,
        now: u64,
    ) -> Option<bool> {
        let commits = self
            .commits
            .entry(top.to_path_buf())
            .or_insert_with(|| own_commits(top))
            .clone()?;
        for OwnCommit { at, sha, replaced } in commits {
            // The commit git's post-commit hook runs for was made now,
            // after every claim still active: the reflog's whole second
            // can't order it against a claim in that second.
            let at = if self.just_made.as_deref() == Some(sha.as_str()) {
                now
            } else {
                at
            };
            if at > now || !made_since(top, &sha, at, since_ms) {
                continue;
            }
            // An amend counts only what it changed: a path it carries
            // over was settled by the commit it replaced (Terra #21577 F2).
            let key = match &replaced {
                Some(r) => format!("{r}..{sha}"),
                None => sha.clone(),
            };
            let paths = self
                .paths
                .entry(key)
                .or_insert_with(|| match &replaced {
                    Some(r) => amend_paths(top, r, &sha),
                    None => commit_paths(top, &sha),
                })
                .as_deref()?;
            // A path the lease contains: never an ancestor file, which a
            // lease on a path beneath it (one about to replace the file
            // with a folder) hasn't been committed to (#17128).
            if paths.iter().any(|p| scope.contains(p)) {
                return Some(true);
            }
        }
        Some(false)
    }

    /// The tracked paths with changes in the worktree at `top`, read once:
    /// in process, or by [`changed_paths`] for a layout that read leaves to
    /// git.
    pub fn in_worktree(&mut self, top: &Path) -> Option<&[Scope]> {
        if !self.read.contains_key(top) {
            let read: Option<Vec<Scope>> = self.tracked_in(top).map(|t| {
                t.staged
                    .iter()
                    .chain(&t.unstaged)
                    .map(|p| Scope::new(String::from_utf8_lossy(p.as_os_str().as_bytes())))
                    .collect()
            });
            let changed = match read {
                Some(scopes) => Some(scopes),
                None if self.gave_up.contains(top) => None,
                None => changed_paths(top),
            };
            self.read.insert(top.to_path_buf(), changed);
        }
        self.read.get(top)?.as_deref()
    }

    /// The worktree's index read in process ([`mdkg_git::tracked`]), once;
    /// `None` for a layout it leaves to git (or one it can't read). Any other
    /// refusal is noted in [`Self::gave_up`].
    fn tracked_in(&mut self, top: &Path) -> Option<&mdkg_git::Tracked> {
        if !self.tracked.contains_key(top) {
            let read = mdkg_git::checked_worktree(top).ok().map(|checkout| {
                mdkg_git::tracked(
                    &checkout,
                    mdkg_git::Conversion::Exact,
                    &mdkg_git::Budget::DEFAULT,
                )
            });
            if let Some(Err(refused)) = &read
                && !matches!(refused, mdkg_git::Refusal::Unanswered { .. })
            {
                self.gave_up.insert(top.to_path_buf());
            }
            self.tracked
                .insert(top.to_path_buf(), read.and_then(Result::ok));
        }
        self.tracked.get(top)?.as_ref()
    }

    /// Every worktree of the repository `top` belongs to.
    pub fn worktrees(&mut self, top: &Path) -> &[PathBuf] {
        self.worktrees
            .get_or_insert_with(|| git::worktrees(top).unwrap_or_default())
    }

    /// [`Self::of`] then [`strictly_clean`], in `top` and in the worktree
    /// `of` judged the path in when `top` lacks it (#17070): whether `l`'s
    /// paths are clean enough for `release --clean` and `--committed` and for
    /// `clean`.
    pub fn strictly_clean(&mut self, top: &Path, l: &Lease) -> Option<bool> {
        match self.of(top, l) {
            Some(false) => {}
            other => return other.map(|dirty| !dirty),
        }
        let rel = l.scope.as_str();
        let elsewhere = if top.join(rel).symlink_metadata().is_ok() {
            None
        } else {
            self.worktrees(top)
                .iter()
                .find(|wt| wt.as_path() != top && wt.join(rel).symlink_metadata().is_ok())
                .cloned()
        };
        let here = self.strictly_clean_in(top, &l.scope)?;
        match elsewhere {
            Some(wt) if here => self.strictly_clean_in(&wt, &l.scope),
            _ => Some(here),
        }
    }

    /// [`strictly_clean`] in the worktree at `top`: in process
    /// ([`strictly_clean_here`]), or over git's read, once, for a layout
    /// that leaves to git; never over git's after any other refusal.
    pub fn strictly_clean_in(&mut self, top: &Path, scope: &Scope) -> Option<bool> {
        if let Some(tracked) = self.tracked_in(top) {
            match strictly_clean_here(top, scope, tracked) {
                Ok(clean) => return Some(clean),
                Err(mdkg_git::Refusal::Unanswered { .. }) => {}
                // Its budget, a moved checkout: never asked of git.
                Err(_) => return None,
            }
        }
        if self.gave_up.contains(top) {
            return None;
        }
        let read = self
            .strict
            .entry(top.to_path_buf())
            .or_insert_with(|| StrictRead::of(top))
            .as_ref()?;
        strictly_clean(top, scope, read)
    }

    /// Whether `l`'s path has tracked changes, judged in the worktree at
    /// `top`. A path `top` doesn't have is judged in the worktree that has
    /// it, as a claim finds it there (#11980); a path no worktree has (a
    /// `--new` file not written yet) has none. `None` when git can't say.
    pub fn of(&mut self, top: &Path, l: &Lease) -> Option<bool> {
        if has_changes(l, self.in_worktree(top)?) {
            return Some(true);
        }
        let rel = l.scope.as_str();
        if top.join(rel).symlink_metadata().is_ok() {
            return Some(false);
        }
        let elsewhere = self
            .worktrees(top)
            .iter()
            .find(|wt| wt.as_path() != top && wt.join(rel).symlink_metadata().is_ok())
            .cloned();
        match elsewhere {
            Some(wt) => self.in_worktree(&wt).map(|c| has_changes(l, c)),
            None => Some(false),
        }
    }
}

/// Path leases whose path has no changes in their owner's worktree, that
/// weren't just claimed, while no turn of the owner's runs: nothing is
/// working in them, renew won't keep them, and they block others until
/// they're released or lapse. `actor`'s worktree is this one; another
/// owner's is the worktree named after it (an actor's default name), and
/// an owner with no such worktree, or one git can't read, has none idle.
pub fn idle_leases(
    repo: &Repo,
    actor: &str,
    state: &Coordinator,
    now: u64,
) -> std::collections::HashSet<LeaseId> {
    let mut by_owner: std::collections::BTreeMap<&str, Vec<&Lease>> =
        std::collections::BTreeMap::new();
    for l in state.leases() {
        if l.confirmed
            && l.status == Status::Active
            && l.deadline > now
            && is_path_lease(l)
            && !just_claimed(state, l, now)
        {
            by_owner.entry(l.owner.as_str()).or_default().push(l);
        }
    }
    let mut changes = Changes::default();
    let mut idle = std::collections::HashSet::new();
    for (owner, leases) in by_owner {
        if in_a_turn(state, owner, now) {
            continue;
        }
        let Some(top) = owner_top(repo, actor, owner, &mut changes) else {
            continue;
        };
        for l in leases {
            // As renew and `release --clean` judge it (#17125).
            if changes.strictly_clean(&top, l) == Some(true) {
                idle.insert(l.id.clone());
            }
        }
    }
    idle
}

/// `record` with the lease's age, and for a path lease whose owner's
/// worktree is found, whether its paths are clean and committed.
pub fn with_path_state(
    record: LeaseRecord,
    state: &Coordinator,
    l: &Lease,
    path: Option<PathState>,
    now: u64,
) -> LeaseRecord {
    let path = path.unwrap_or_default();
    LeaseRecord {
        age_ms: Some(now.saturating_sub(granted_at(state, l))),
        clean: path.clean,
        committed: path.clean.map(|_| path.committed),
        ..record
    }
}

/// LEASECLEAN R2's parity cases: each layout's scopes judged by the
/// in-process strict test and by git's own status and index listing
/// (GITPARITY's rule: the answer is git's, or a declared fallback to
/// git), with the answer each case must give.
#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Repo(PathBuf);

    impl Drop for Repo {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    impl Repo {
        /// Three committed files and an ignore file.
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-leaseclean-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir_all(&dir).expect("dir");
            let repo = Repo(std::fs::canonicalize(dir).expect("canonical"));
            repo.git(&["init", "-q", "-b", "main"]);
            repo.write(".gitignore", "*.draft\ntarget/\n");
            repo.write("src/lib.rs", "lib\n");
            repo.write("src/keep.rs", "keep\n");
            repo.write("doc/a.md", "a\n");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-qm", "base"]);
            repo
        }

        fn git(&self, args: &[&str]) {
            let out = Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
            std::fs::write(path, text).expect("file");
        }

        /// `scope` judged three ways: in process (`None` when that read
        /// leaves it to git), by git's read, and as [`Changes`] answers
        /// it, which must be git's answer, starting nothing whenever the
        /// in-process read answers.
        fn judge(&self, scope: &str) -> (Option<bool>, bool) {
            let top = &self.0;
            let scope = Scope::new(scope);
            mdkg_git::with_worktree_trust(&Default::default(), || {
                mdkg_git::fresh_reads();
                let checkout = mdkg_git::checked_worktree(top).expect("checked");
                let before = mdkg_git::children::spawned_here();
                let read = mdkg_git::tracked(
                    &checkout,
                    mdkg_git::Conversion::Exact,
                    &mdkg_git::Budget::DEFAULT,
                );
                let here = match read.map(|t| strictly_clean_here(top, &scope, &t)) {
                    Ok(Ok(clean)) => Some(clean),
                    Ok(Err(mdkg_git::Refusal::Unanswered { .. }))
                    | Err(mdkg_git::Refusal::Unanswered { .. }) => None,
                    Ok(Err(e)) | Err(e) => panic!("{scope}: {e}"),
                };
                assert_eq!(mdkg_git::children::spawned_here(), before, "{scope}");
                let read = StrictRead::of(top).expect("git's read");
                let git = strictly_clean(top, &scope, &read).expect("git's answer");
                let before = mdkg_git::children::spawned_here();
                let changes = Changes::default().strictly_clean_in(top, &scope);
                assert_eq!(changes, Some(git), "{scope}: through Changes");
                if here.is_some() {
                    assert_eq!(mdkg_git::children::spawned_here(), before, "{scope}");
                }
                (here, git)
            })
        }

        /// Each `(scope, clean)` is git's answer, and the in-process one
        /// too unless the scope is in `to_git`, where that read leaves it
        /// to git; every other scope of [`SCOPES`] gets git's answer or
        /// leaves it to git.
        #[track_caller]
        fn expect(&self, step: &str, cases: &[(&str, bool)], to_git: &[&str]) {
            for scope in SCOPES.iter().chain(cases.iter().map(|(s, _)| s)) {
                let (here, git) = self.judge(scope);
                if let Some((_, clean)) = cases.iter().find(|(s, _)| s == scope) {
                    assert_eq!(git, *clean, "{step}: git on {scope}");
                }
                let want = (!to_git.contains(scope)).then_some(git);
                if to_git.contains(scope) || cases.iter().any(|(s, _)| s == scope) {
                    assert_eq!(here, want, "{step}: in process on {scope}");
                } else {
                    assert!(here.is_none() || here == Some(git), "{step}: {scope}");
                }
            }
        }
    }

    /// Scopes every layout is judged on.
    const SCOPES: &[&str] = &[
        "",
        "src",
        "src/lib.rs",
        "SRC/LIB.RS",
        "src/keep.rs",
        "src/new.rs",
        "doc",
        "doc/a.md",
        "target",
        "target/debug/out",
        "new",
        "new/x.rs",
        "new/missing.rs",
    ];

    #[test]
    fn a_clean_checkout_is_clean_in_process() {
        let r = Repo::new();
        let all: Vec<(&str, bool)> = SCOPES.iter().map(|s| (*s, true)).collect();
        r.expect("clean", &all, &[]);
    }

    #[test]
    fn untracked_and_ignored_files_are_open_work() {
        let r = Repo::new();
        r.write("src/new.rs", "new\n");
        r.expect(
            "untracked file",
            &[
                ("src/new.rs", false),
                ("SRC/NEW.RS", false),
                ("src", false),
                ("", false),
                ("src/lib.rs", true),
            ],
            &[],
        );
        std::fs::remove_file(r.0.join("src/new.rs")).expect("rm");
        r.write("src/wip.draft", "draft\n");
        r.expect(
            "ignored file",
            &[
                ("src/wip.draft", false),
                ("src", false),
                ("src/lib.rs", true),
            ],
            &[],
        );
        std::fs::remove_file(r.0.join("src/wip.draft")).expect("rm");
        r.write("target/debug/out", "built\n");
        r.expect(
            "ignored folder",
            &[
                ("target", false),
                ("target/debug/out", false),
                ("target/debug/other", true),
                ("target/release", true),
                ("src", true),
            ],
            &[],
        );
        r.write("new/x.rs", "x\n");
        r.expect(
            "untracked folder",
            &[
                ("new", false),
                ("new/x.rs", false),
                ("new/missing.rs", true),
                ("new/sub/deeper", true),
            ],
            &[],
        );
        // An empty folder, or one holding only empty folders: git lists
        // neither, and nor does the walk (review 1 F2, answered in process
        // since 1a04).
        std::fs::create_dir_all(r.0.join("empty/sub")).expect("empty");
        r.expect(
            "empty folders",
            &[("empty", true), ("empty/sub", true)],
            &[],
        );
    }

    /// Review 1 F2: an empty folder an ignore rule names (`target/`) is
    /// open work to git's `--ignored=matching` read, and to the walk, which
    /// lists it as one ignored folder (answered in process since 1a04).
    #[test]
    fn an_empty_ignored_folder_is_open_work_in_process() {
        let r = Repo::new();
        std::fs::create_dir_all(r.0.join("target/debug")).expect("empty");
        r.expect(
            "an empty ignored folder",
            &[("target", false), ("", false), ("src", true)],
            &[],
        );
        let (here, git) = r.judge("target/debug");
        assert_eq!(here, Some(git), "inside it, as git reads it");
    }

    /// Review 1 F1: a folder whose name the disk spells decomposed (NFD),
    /// which git on macOS precomposes under `core.precomposeUnicode`, while
    /// the lease names it precomposed (NFC). The walk precomposes as git
    /// does, on macOS only, where git honours the setting (wave kf117's
    /// Linux leg), so an untracked draft in it is never read as clean, and
    /// each answer is git's on either platform.
    #[test]
    fn a_decomposed_name_is_read_as_git_reads_it() {
        let r = Repo::new();
        r.write("doc/cafe\u{301}/draft.md", "draft\n");
        let scopes = [
            "doc/caf\u{e9}",
            "doc/caf\u{e9}/draft.md",
            "doc/cafe\u{301}",
            "doc",
            "",
        ];
        for precompose in ["false", "true"] {
            r.git(&["config", "core.precomposeUnicode", precompose]);
            for scope in scopes {
                let (here, git) = r.judge(scope);
                assert_eq!(here, Some(git), "{precompose}: {scope:?}");
            }
            assert!(!r.judge("doc").1, "the draft is open work");
        }
        if cfg!(target_os = "macos") {
            assert!(!r.judge("doc/caf\u{e9}").1, "precomposed");
        }
    }

    /// Review 1 F3: a nested repository is one entry whatever order the
    /// disk lists its entries in, never entered, so a file in it never
    /// decides a scope by the scope's letter case (`nested/F` and a file
    /// `f`); a scope inside it is open work when its path is there.
    #[test]
    fn a_nested_repository_is_read_as_git_reads_it_in_any_entry_order() {
        let r = Repo::new();
        let nested = Repo(r.0.join("nested"));
        std::fs::create_dir_all(&nested.0).expect("nested");
        nested.git(&["init", "-q", "-b", "main"]);
        for name in ["a", "f", "z"] {
            nested.write(name, "x\n");
        }
        r.expect(
            "a nested repository",
            &[
                ("nested", false),
                ("nested/f", false),
                ("nested/none", true),
                ("src", true),
            ],
            &[],
        );
        for scope in ["nested/F", "nested/A"] {
            let (here, git) = r.judge(scope);
            assert_eq!(here, Some(git), "{scope}");
        }
    }

    #[test]
    fn tracked_changes_are_open_work() {
        let r = Repo::new();
        r.write("src/lib.rs", "changed\n");
        r.expect(
            "unstaged",
            &[("src/lib.rs", false), ("src", false), ("src/keep.rs", true)],
            &[],
        );
        r.git(&["add", "src/lib.rs"]);
        r.expect("staged", &[("src/lib.rs", false), ("doc", true)], &[]);
        r.git(&["reset", "-q", "--hard"]);
        std::fs::remove_file(r.0.join("doc/a.md")).expect("rm");
        r.expect("deleted", &[("doc/a.md", false), ("doc", false)], &[]);
        r.git(&["rm", "-q", "doc/a.md"]);
        r.expect("deleted from the index", &[("doc/a.md", false)], &[]);
        // A tracked file replaced by a folder: the file is gone and the
        // folder's file untracked.
        r.write("doc/a.md/inner", "inner\n");
        r.expect(
            "a file replaced by a folder",
            &[("doc/a.md/inner", false), ("doc/a.md/other", true)],
            &[],
        );
    }

    #[test]
    fn hidden_index_entries_are_open_work() {
        let r = Repo::new();
        r.git(&["update-index", "--assume-unchanged", "src/keep.rs"]);
        r.write("src/keep.rs", "unseen\n");
        r.expect(
            "assume-unchanged",
            &[("src/keep.rs", false), ("src", false), ("src/lib.rs", true)],
            &[],
        );
        r.git(&["update-index", "--no-assume-unchanged", "src/keep.rs"]);
        r.git(&["checkout", "--", "src/keep.rs"]);
        r.git(&["update-index", "--skip-worktree", "doc/a.md"]);
        r.expect(
            "skip-worktree",
            &[("doc/a.md", false), ("doc", false), ("src", true)],
            &[],
        );
        // A skip-worktree file above a path under it (a sparse
        // checkout's skipped file over a `--new` path) isn't (#18265).
        r.expect("above a hidden file", &[("doc/a.md/new.rs", true)], &[]);
    }

    /// An intent-to-add entry (CHANGES-A R2), a nested repository, a name
    /// that isn't ASCII and one the index lists in another case under
    /// `core.ignoreCase`, each answered in process as git answers it (since
    /// 1a04). git's answer stands, through [`Changes`].
    #[test]
    fn rare_layouts_are_read_as_git_reads_them() {
        let r = Repo::new();
        r.write("src/ita.rs", "ita\n");
        r.git(&["add", "--intent-to-add", "src/ita.rs"]);
        // Answered in process now, as git answers it (CHANGES-A R2): an
        // unstaged change.
        r.expect(
            "intent-to-add",
            &[("src/ita.rs", false), ("src", false), ("src/lib.rs", true)],
            &[],
        );
        r.git(&["rm", "-q", "--cached", "src/ita.rs"]);
        std::fs::remove_file(r.0.join("src/ita.rs")).expect("rm");

        let nested = Repo(r.0.join("nested"));
        std::fs::create_dir_all(&nested.0).expect("nested");
        nested.git(&["init", "-q", "-b", "main"]);
        nested.write("f", "f\n");
        r.expect(
            "a nested repository",
            &[
                ("nested", false),
                ("nested/f", false),
                ("nested/none", true),
                ("src", true),
            ],
            &[],
        );
        std::fs::remove_dir_all(&nested.0).expect("rm");

        r.write("src/caf\u{e9}.rs", "accent\n");
        r.expect(
            "a name that isn't ASCII",
            &[("src", false), ("src/lib.rs", true), ("doc", true)],
            &[],
        );
        std::fs::remove_file(r.0.join("src/caf\u{e9}.rs")).expect("rm");

        r.git(&["config", "core.ignoreCase", "true"]);
        r.write("src/Mixed.rs", "mixed\n");
        r.git(&["add", "src/Mixed.rs"]);
        r.git(&["commit", "-qm", "mixed"]);
        std::fs::rename(r.0.join("src/Mixed.rs"), r.0.join("src/x")).expect("mv");
        std::fs::rename(r.0.join("src/x"), r.0.join("src/mixed.rs")).expect("mv");
        // On a case-sensitive disk the old name is gone (a change); on a
        // case-insensitive one git matches the new spelling to the index.
        // Either way the answer is git's.
        r.expect("another case", &[("src/lib.rs", true)], &[]);
    }

    /// A link is a file to git: listed when untracked, never followed.
    #[test]
    fn links_are_files_and_never_followed() {
        let r = Repo::new();
        std::os::unix::fs::symlink("src", r.0.join("link")).expect("link");
        r.expect(
            "an untracked link",
            &[("link", false), ("link/lib.rs", true), ("src", true)],
            &[],
        );
        r.git(&["add", "link"]);
        r.git(&["commit", "-qm", "link"]);
        r.expect(
            "a tracked link",
            &[("link", true), ("link/lib.rs", true)],
            &[],
        );
    }

    /// The changed paths [`Changes::of`] reads are git's, in process.
    #[test]
    fn changed_paths_are_read_in_process() {
        let r = Repo::new();
        r.write("src/lib.rs", "changed\n");
        r.write("src/new.rs", "untracked\n");
        r.git(&["rm", "-q", "--cached", "doc/a.md"]);
        let top = &r.0;
        mdkg_git::with_worktree_trust(&Default::default(), || {
            mdkg_git::checked_worktree(top).expect("checked");
            let mut want = changed_paths(top).expect("git's");
            let before = mdkg_git::children::spawned_here();
            let mut got = Changes::default().in_worktree(top).expect("read").to_vec();
            assert_eq!(mdkg_git::children::spawned_here(), before, "started git");
            want.sort();
            got.sort();
            assert_eq!(got, want);
            assert_eq!(got, [Scope::new("doc/a.md"), Scope::new("src/lib.rs")]);
        });
    }

    /// CHANGES-A review 1 F4: a refusal that isn't a layout's (here a link
    /// in the index's place, which the read refuses as unreadable) is
    /// "can't say": neither strict-clean nor the changed paths ask git
    /// (design note §7).
    #[test]
    fn a_refusal_other_than_a_layout_s_never_asks_git() {
        let r = Repo::new();
        let other = Repo::new();
        let index = r.0.join(".git/index");
        std::fs::remove_file(&index).expect("rm");
        std::os::unix::fs::symlink(other.0.join(".git/index"), &index).expect("link");
        let top = &r.0;
        mdkg_git::with_worktree_trust(&Default::default(), || {
            mdkg_git::fresh_reads();
            mdkg_git::checked_worktree(top).expect("checked");
            let before = mdkg_git::children::spawned_here();
            let mut changes = Changes::default();
            assert_eq!(changes.strictly_clean_in(top, &Scope::new("src")), None);
            assert!(changes.in_worktree(top).is_none());
            assert_eq!(mdkg_git::children::spawned_here(), before, "started git");
            assert!(changes.gave_up.contains(top.as_path()));
        });
    }
}
