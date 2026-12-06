//! The graph writer's git plumbing in-process, through gix: no `git` child
//! process on a graph write's path (the architecture boundary rule, no
//! spawn on a hot path).
//!
//! [`answer`] answers the command shapes the graph ref's writer and cache
//! run (`git <args>` against a repository's common folder), with what git
//! prints for them and the code it exits with, so each caller parses the
//! answer as it parsed git's. It answers [`crate::history::read`]'s shapes
//! and the ones listed at [`answer`]; for any other, for a refusal git
//! would explain on its standard error, and for a repository whose history
//! git reads differently from gix (grafts, a shallow clone) or whose refs
//! gix can't read (reftable), it answers `None` and the caller runs git.
//!
//! Writes keep git's durability as the writer runs it
//! (`core.fsync=objects,reference`, `core.fsyncMethod=fsync`): a loose
//! object is written to a temporary file, flushed to the disk, then linked
//! into place, so no object is visible before its bytes are durable; a ref
//! update's lock file is flushed before it's renamed over the ref, and a
//! delete that would rewrite the packed refs is git's ([`update_ref`]). Commits are built by [`commit_tree`], which takes the
//! identity its caller read.

use std::io::{self, Write as _};
use std::path::Path;

use gix::bstr::ByteSlice as _;
use gix::objs::tree::EntryKind;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::refs::{FullName, Target};

use crate::history::{self, Named, Output};
use crate::{failure, objects, refs};

#[cfg(test)]
pub(crate) use self::reflog::{
    AFTER_RELEASE, FAIL_CLEANUP, FAIL_SWAP, FailSwap, HELD_WHEN_REFUSED, LOCKS_AT_ROLLBACK,
    SHORT_WRITE,
};
pub(crate) use self::reflog::{Landed, ReflogLeft};
use self::reflog::{PlannedReflogs, PreparedRefUpdate, Recovery, RetakeLock};

pub mod ident;
mod reflog;

thread_local! {
    static ANSWERS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many commands this thread answered in-process through [`answer`].
pub fn answers() -> u64 {
    ANSWERS.with(std::cell::Cell::get)
}

/// The repository at `common`, when its plumbing can be answered
/// in-process: refs gix reads (not reftable) and history git reads as gix
/// does (no grafts, not shallow).
pub(crate) fn repo(common: &Path) -> io::Result<Option<gix::Repository>> {
    if history::git_reads_differently(common) {
        return Ok(None);
    }
    objects::repo_at_common(common)
}

/// `git --git-dir <common> <args>` (with `input` on its standard input)
/// answered in-process, or `None` when git must run it. Besides
/// [`history::read`]'s shapes:
///
/// - `check-ref-format <name>`, judged by git's rules;
/// - `rev-parse --show-object-format`;
/// - `symbolic-ref -q <full name>`;
/// - `rev-parse --verify --quiet [--end-of-options] <spec>`, `<spec>`
///   being `<name>`, `<name>^<n>`, either peeled with `^{commit}` or
///   `^{tree}`, or `<commit>:<path>`; and `rev-parse <commit>^{tree}`;
/// - `ls-tree --full-tree -z <tree-ish>`, `ls-tree -r -z -l --full-tree
///   --end-of-options <commit> -- <path>...` and `ls-tree -r -z
///   --name-only <commit> -- :(literal)<folder>/`;
/// - `cat-file commit <id>`, `cat-file -e <id>`, `cat-file
///   --batch-check=%(objecttype) %(objectsize)` and `cat-file --batch`;
/// - `hash-object [--no-filters] --stdin`, and `hash-object -w
///   --no-filters --stdin`, which writes the blob;
/// - `mktree -z`, which writes the tree;
/// - `diff-tree -r -z --no-renames --name-only --no-commit-id <a> <b>`
///   (or `--root <commit>`), and `diff-tree -r -z --no-renames --name-only
///   --end-of-options <a> <b> -- <path>...`;
/// - `log --no-show-signature --fixed-strings [--first-parent]
///   --grep=<text> --format=%H%x00%s%x00 <commit or range> --`, `log
///   --fixed-strings --format=%H%x00%s --grep=<text> <commit> --` and
///   `log -1 --no-show-signature --format=%s <commit> --`;
/// - `rev-list --parents -n <n> <commit>`;
/// - `for-each-ref --format=%(refname)%00%(objectname) <folder>/`.
///
/// Names are full object ids or full ref names; a path is a plain
/// repository path. Anything else goes to git, as does any refusal git
/// would explain (an exit other than 0 or 1).
pub fn answer(common: &Path, args: &[&str], input: Option<&[u8]>) -> io::Result<Option<Output>> {
    // git warns on its standard error about a full id that also names a
    // ref ("refname '<id>' is ambiguous"): its answer, warning and all.
    if names_a_ref_too(common, args)? {
        return Ok(None);
    }
    let out = match input {
        None => match history::read(common, args)? {
            Some(out) => Some(out),
            None => match repo(common)? {
                Some(repo) => read(&repo, args)?,
                None => None,
            },
        },
        Some(input) => match repo(common)? {
            Some(repo) => with_input(&repo, common, args, input)?,
            None => None,
        },
    };
    // A refusal git explains on its standard error is git's to give.
    let out = out.filter(|o| o.code == 0 || o.code == 1);
    if out.is_some() {
        ANSWERS.with(|n| n.set(n.get() + 1));
    }
    Ok(out)
}

/// Whether an argument (before any `--`) names a full object id, alone,
/// peeled, with a path, or as an end of a range, that is also the name of
/// a ref where git looks a name up: `<id>`, `refs/<id>`, `refs/tags/<id>`,
/// `refs/heads/<id>`, `refs/remotes/<id>` and `refs/remotes/<id>/HEAD`.
/// git still reads the id, and warns. A ref it can't look up counts.
fn names_a_ref_too(common: &Path, args: &[&str]) -> io::Result<bool> {
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(false);
    };
    let len = repo.object_hash().len_in_hex();
    let hex = |b: &u8| b.is_ascii_hexdigit();
    for arg in args.iter().take_while(|a| **a != "--") {
        if arg.starts_with('-') {
            continue;
        }
        for end in arg.split("..") {
            let end = end.trim_start_matches('.');
            let end = end.split_once(':').map_or(end, |(at, _)| at);
            let run = end.bytes().take_while(hex).count();
            if run != len || !matches!(end.as_bytes().get(run), None | Some(b'^' | b'~')) {
                continue;
            }
            let id = &end[..run];
            if common.join(id).exists() {
                return Ok(true);
            }
            for name in [
                format!("refs/{id}"),
                format!("refs/tags/{id}"),
                format!("refs/heads/{id}"),
                format!("refs/remotes/{id}"),
                format!("refs/remotes/{id}/HEAD"),
            ] {
                if !matches!(repo.try_find_reference(name.as_str()), Ok(None)) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn read(repo: &gix::Repository, args: &[&str]) -> io::Result<Option<Output>> {
    Ok(match args {
        ["check-ref-format", name] => check_ref_format(name),
        ["rev-parse", "--show-object-format"] => {
            Some(Output::ok(format!("{}\n", repo.object_hash()).into_bytes()))
        }
        ["symbolic-ref", "-q", name] => symbolic(repo, name)?,
        ["rev-parse", "--verify", "--quiet", "--end-of-options", spec]
        | ["rev-parse", "--verify", "--quiet", spec] => verify(repo, spec)?,
        ["rev-parse", spec] => match spec.strip_suffix("^{tree}") {
            Some(base) => match peel(repo, base, gix::object::Kind::Tree)? {
                Some(Some(id)) => Some(Output::ok(format!("{id}\n").into_bytes())),
                _ => None,
            },
            None => None,
        },
        ["ls-tree", "--full-tree", "-z", treeish] => ls_tree(repo, treeish)?,
        [
            "ls-tree",
            "-r",
            "-z",
            "-l",
            "--full-tree",
            "--end-of-options",
            at,
            "--",
            paths @ ..,
        ] => ls_tree_long(repo, at, paths)?,
        ["ls-tree", "-r", "-z", "--name-only", at, "--", spec] => {
            match spec
                .strip_prefix(":(literal)")
                .and_then(|f| f.strip_suffix('/'))
            {
                Some(folder) => names_under(repo, at, folder)?,
                None => None,
            }
        }
        ["cat-file", "commit", oid] => cat_commit(repo, oid)?,
        ["cat-file", "-e", oid] => {
            full_id(repo, oid).map(|id| Output::exit(if repo.has_object(id) { 0 } else { 1 }))
        }
        [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            "--no-commit-id",
            rest @ ..,
        ] => {
            let mut args = vec![
                "diff-tree",
                "--ignore-submodules=none",
                "-r",
                "--no-commit-id",
                "--no-renames",
                "--name-only",
                "-z",
            ];
            args.extend(rest);
            history_read(repo, &args)?
        }
        [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            "--end-of-options",
            a,
            b,
            "--",
            paths @ ..,
        ] => diff_under(repo, a, b, paths)?,
        ["log", rest @ ..] => log(repo, rest)?,
        ["rev-list", "--parents", "-n", n, commit] if n.parse::<usize>().is_ok() => {
            let limit = format!("--max-count={n}");
            history_read(
                repo,
                &["rev-list", "--parents", &limit, "--end-of-options", commit],
            )?
        }
        [
            "for-each-ref",
            "--format=%(refname)%00%(objectname)",
            prefix,
        ] => refs_with_ids(repo, prefix)?,
        _ => None,
    })
}

fn with_input(
    repo: &gix::Repository,
    common: &Path,
    args: &[&str],
    input: &[u8],
) -> io::Result<Option<Output>> {
    Ok(match args {
        ["hash-object", "--stdin"] | ["hash-object", "--no-filters", "--stdin"] => {
            let id = hash(repo, gix::object::Kind::Blob, input)?;
            Some(Output::ok(format!("{id}\n").into_bytes()))
        }
        ["hash-object", "-w", "--no-filters", "--stdin"] | ["mktree", "-z"]
            if !writes_in_process(repo) =>
        {
            None
        }
        ["hash-object", "-w", "--no-filters", "--stdin"] => {
            let id = write_object(repo, common, gix::object::Kind::Blob, input)?;
            Some(Output::ok(format!("{id}\n").into_bytes()))
        }
        ["mktree", "-z"] => mktree(repo, common, input)?,
        ["cat-file", "--batch-check=%(objecttype) %(objectsize)"] => batch(repo, input, false)?,
        ["cat-file", "--batch"] => batch(repo, input, true)?,
        _ => None,
    })
}

/// [`history::read`] for a repository already open.
fn history_read(repo: &gix::Repository, args: &[&str]) -> io::Result<Option<Output>> {
    history::read(repo.common_dir(), args)
}

/// `name` as a full object id of the repository's hash.
fn full_id(repo: &gix::Repository, name: &str) -> Option<gix::ObjectId> {
    (name.len() == repo.object_hash().len_in_hex())
        .then(|| gix::ObjectId::from_hex(name.as_bytes()).ok())
        .flatten()
}

/// `check-ref-format <name>`: exit 0 for a name git's rules allow, 1 for
/// any other ([`refs::check_ref_format`]), as git exits without a word.
/// A name starting with `-` is an option to git: git's to read.
fn check_ref_format(name: &str) -> Option<Output> {
    if name.starts_with('-') {
        return None;
    }
    Some(Output::exit(if refs::check_ref_format(name) {
        0
    } else {
        1
    }))
}

/// `symbolic-ref -q <name>`: the ref a symbolic ref leads to at the end of
/// its chain, or exit 1 for a ref naming an object, or none.
fn symbolic(repo: &gix::Repository, name: &str) -> io::Result<Option<Output>> {
    if !name.starts_with("refs/") || !refs::plain(name) {
        return Ok(None);
    }
    refs::plain_ref_chain(repo, name)?;
    let Ok(full) = <&gix::refs::FullNameRef>::try_from(name) else {
        return Ok(None);
    };
    let Some(found) = repo
        .try_find_reference(full.as_partial_name())
        .map_err(|e| history::read_error(name, e))?
    else {
        return Ok(Some(Output::exit(1)));
    };
    if found.name().as_bstr() != name.as_bytes().as_bstr() {
        return Ok(None);
    }
    let mut target = found.target().into_owned();
    let mut last = None;
    for _ in 0..5 {
        let gix::refs::Target::Symbolic(to) = target else {
            return Ok(Some(match last {
                Some(to) => Output::ok(format!("{to}\n").into_bytes()),
                None => Output::exit(1),
            }));
        };
        let Ok(to_name) = to.as_bstr().to_str() else {
            return Ok(None);
        };
        last = Some(to_name.to_owned());
        match repo
            .try_find_reference(to.as_ref().as_partial_name())
            .map_err(|e| history::read_error(to_name, e))?
        {
            // A chain that ends at a ref yet to be born ends there.
            None => {
                return Ok(Some(Output::ok(format!("{to_name}\n").into_bytes())));
            }
            Some(next) => target = next.target().into_owned(),
        }
    }
    Ok(None)
}

/// The object `name` (a full id or a full ref name) peeled to `kind`:
/// `Some(None)` when it names nothing of that kind, `None` when git must
/// read the name.
fn peel(
    repo: &gix::Repository,
    name: &str,
    kind: gix::object::Kind,
) -> io::Result<Option<Option<gix::ObjectId>>> {
    Ok(match history::peeled(repo, name, kind)? {
        None => None,
        Some(Named::Refused) => Some(None),
        Some(Named::Found(id)) => Some(Some(id)),
    })
}

/// `rev-parse --verify --quiet <spec>`: the id and a newline, or exit 1.
fn verify(repo: &gix::Repository, spec: &str) -> io::Result<Option<Output>> {
    let answer = |found: Option<gix::ObjectId>| match found {
        Some(id) => Output::ok(format!("{id}\n").into_bytes()),
        None => Output::exit(1),
    };
    if let Some((at, path)) = spec.split_once(':') {
        let Some(found) = peel(repo, at, gix::object::Kind::Tree)? else {
            return Ok(None);
        };
        let Some(tree) = found else {
            return Ok(Some(Output::exit(1)));
        };
        if !plain_path(path) {
            return Ok(None);
        }
        let parts = path.split('/').map(str::as_bytes);
        return Ok(Some(answer(lookup(repo, tree, parts)?.map(|(_, id)| id))));
    }
    let (rest, kind) = if let Some(base) = spec.strip_suffix("^{commit}") {
        (base, Some(gix::object::Kind::Commit))
    } else if let Some(base) = spec.strip_suffix("^{tree}") {
        (base, Some(gix::object::Kind::Tree))
    } else {
        (spec, None)
    };
    let (base, nth) = match rest.rsplit_once('^') {
        Some((base, n)) if n.len() == 1 && matches!(n.as_bytes()[0], b'1'..=b'9') => {
            (base, Some(usize::from(n.as_bytes()[0] - b'0')))
        }
        _ => (rest, None),
    };
    if !refs::plain(base) || !(base.starts_with("refs/") || full_id(repo, base).is_some()) {
        return Ok(None);
    }
    let id = match nth {
        None if kind.is_none() => {
            // Unpeeled: what the name holds, read or not, as git prints it;
            // a full id is printed without being read.
            if let Some(id) = full_id(repo, base) {
                return Ok(Some(Output::ok(format!("{id}\n").into_bytes())));
            }
            let Some(found) = refs::verify_in(repo, base, None)? else {
                return Ok(None);
            };
            return Ok(Some(match found {
                Some(id) => Output::ok(format!("{id}\n").into_bytes()),
                None => Output::exit(1),
            }));
        }
        None => peel(repo, base, kind.unwrap_or(gix::object::Kind::Commit))?,
        Some(n) => match peel(repo, base, gix::object::Kind::Commit)? {
            None => None,
            Some(None) => Some(None),
            Some(Some(commit)) => Some(history::parents(repo, commit)?.get(n - 1).copied()),
        },
    };
    let Some(id) = id else {
        return Ok(None);
    };
    let Some(id) = id else {
        return Ok(Some(Output::exit(1)));
    };
    // A parent peeled again: a commit is itself, its tree its tree.
    let id = match (nth, kind) {
        (Some(_), Some(kind)) => repo
            .find_object(id)
            .ok()
            .and_then(|o| o.peel_to_kind(kind).ok())
            .map(|o| o.id),
        _ => Some(id),
    };
    Ok(Some(answer(id)))
}

/// A path git stores as written: no empty, `.` or `..` part.
fn plain_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// The entry at a literal path in `tree`: its kind and id. Decode each
/// ancestor as a tree so a damaged object can't look like an absent path.
pub(crate) fn lookup<'a>(
    repo: &gix::Repository,
    mut tree: gix::ObjectId,
    parts: impl Iterator<Item = &'a [u8]>,
) -> io::Result<Option<(EntryKind, gix::ObjectId)>> {
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        let entries = tree_entries(repo, tree)?;
        let Some((kind, id)) = entries
            .into_iter()
            .find(|(name, _, _)| name.as_slice() == part)
            .map(|(_, kind, id)| (kind, id))
        else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            return Ok(Some((kind, id)));
        }
        if kind != EntryKind::Tree {
            return Ok(None);
        }
        tree = id;
    }
    Ok(None)
}

/// A tree's entries, in its order: name, kind, id.
fn tree_entries(
    repo: &gix::Repository,
    tree: gix::ObjectId,
) -> io::Result<Vec<(Vec<u8>, EntryKind, gix::ObjectId)>> {
    let object = repo
        .find_object(tree)
        .map_err(|e| history::read_error(&tree.to_string(), e))?;
    let tree = object
        .try_into_tree()
        .map_err(|e| history::read_error("a tree", e))?;
    let decoded = tree
        .decode()
        .map_err(|e| history::read_error("a tree", e))?;
    decoded
        .entries
        .into_iter()
        .map(|e| {
            if !valid_tree_component(e.filename.as_ref()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid tree entry name",
                ));
            }
            Ok((e.filename.to_vec(), e.mode.kind(), e.oid.to_owned()))
        })
        .collect()
}

fn valid_tree_component(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') && !name.contains(&0)
}

/// The tree a tree-ish names: a full id or full ref name, optionally
/// with `^{tree}`.
fn tree_of(repo: &gix::Repository, treeish: &str) -> io::Result<Option<Option<gix::ObjectId>>> {
    let base = treeish.strip_suffix("^{tree}").unwrap_or(treeish);
    peel(repo, base, gix::object::Kind::Tree)
}

/// `ls-tree --full-tree -z <tree-ish>`: each entry, in the tree's order.
fn ls_tree(repo: &gix::Repository, treeish: &str) -> io::Result<Option<Output>> {
    let Some(Some(tree)) = tree_of(repo, treeish)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for (name, kind, id) in tree_entries(repo, tree)? {
        history::record(&mut out, kind, id, &name);
    }
    Ok(Some(Output::ok(out)))
}

/// Whether a plain pathspec (no magic, no wildcard) can select a path.
fn plain_spec(spec: &str) -> bool {
    !spec.is_empty()
        && !spec.starts_with(':')
        && !spec.contains(['*', '?', '[', '\\'])
        && plain_path(spec.trim_end_matches('/'))
}

/// Whether `path` is selected by a plain pathspec: the path itself, or
/// anything under it (only under it when it ends in `/`).
fn selects(spec: &str, path: &[u8]) -> bool {
    let spec = spec.as_bytes();
    if spec.ends_with(b"/") {
        return path.len() > spec.len() && path.starts_with(spec);
    }
    path == spec || (path.len() > spec.len() && path.starts_with(spec) && path[spec.len()] == b'/')
}

/// Whether a folder at `path` may hold something a spec selects.
fn may_hold(spec: &str, path: &[u8]) -> bool {
    let bytes = spec.as_bytes();
    // The folder is on the spec's way, is the spec's folder, or is under it.
    (bytes.len() > path.len() && bytes.starts_with(path) && bytes[path.len()] == b'/')
        || selects(spec, path)
}

/// Every file under `tree` (folders entered, not listed), depth first in
/// tree order, with its full path. `None` for `specs` selects every file.
pub(crate) fn walk_files(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    prefix: &[u8],
    specs: Option<&[&str]>,
    out: &mut Vec<(Vec<u8>, EntryKind, gix::ObjectId)>,
) -> io::Result<()> {
    for (name, kind, id) in tree_entries(repo, tree)? {
        let mut path = prefix.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&name);
        if kind == EntryKind::Tree {
            if specs.is_none_or(|specs| specs.iter().any(|s| may_hold(s, &path))) {
                walk_files(repo, id, &path, specs, out)?;
            }
        } else if specs.is_none_or(|specs| specs.iter().any(|s| selects(s, &path))) {
            out.push((path, kind, id));
        }
    }
    Ok(())
}

/// `ls-tree -r -z -l --full-tree --end-of-options <commit> -- <path>...`.
fn ls_tree_long(repo: &gix::Repository, at: &str, specs: &[&str]) -> io::Result<Option<Output>> {
    if specs.is_empty() || !specs.iter().all(|s| plain_spec(s)) {
        return Ok(None);
    }
    let Some(Some(tree)) = tree_of(repo, at)? else {
        return Ok(None);
    };
    let mut files = Vec::new();
    walk_files(repo, tree, b"", Some(specs), &mut files)?;
    let mut out = Vec::new();
    for (path, kind, id) in files {
        let (mode, type_) = history::mode(kind);
        let size = match kind {
            EntryKind::Commit => "-".to_owned(),
            _ => repo
                .find_header(id)
                .map_err(|e| history::read_error(&id.to_string(), e))?
                .size()
                .to_string(),
        };
        out.extend_from_slice(format!("{mode} {type_} {id} {size:>7}\t").as_bytes());
        out.extend_from_slice(&path);
        out.push(0);
    }
    Ok(Some(Output::ok(out)))
}

/// `ls-tree -r -z --name-only <commit> -- :(literal)<folder>/`.
fn names_under(repo: &gix::Repository, at: &str, folder: &str) -> io::Result<Option<Output>> {
    if !plain_path(folder) {
        return Ok(None);
    }
    let Some(Some(tree)) = tree_of(repo, at)? else {
        return Ok(None);
    };
    let spec = format!("{folder}/");
    let mut files = Vec::new();
    walk_files(repo, tree, b"", Some(&[spec.as_str()]), &mut files)?;
    let mut out = Vec::new();
    for (path, _, _) in files {
        out.extend_from_slice(&path);
        out.push(0);
    }
    Ok(Some(Output::ok(out)))
}

/// `diff-tree ... --end-of-options <a> <b> -- <path>...`: the changed
/// files `paths` select.
fn diff_under(
    repo: &gix::Repository,
    a: &str,
    b: &str,
    specs: &[&str],
) -> io::Result<Option<Output>> {
    if specs.is_empty() || !specs.iter().all(|s| plain_spec(s)) {
        return Ok(None);
    }
    let (Some(Some(a)), Some(Some(b))) = (tree_of(repo, a)?, tree_of(repo, b)?) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for path in history::changed(repo, Some(a), Some(b))? {
        if specs.iter().any(|s| selects(s, &path)) {
            out.extend_from_slice(&path);
            out.push(0);
        }
    }
    Ok(Some(Output::ok(out)))
}

/// `cat-file commit <id>`: the commit's stored bytes.
fn cat_commit(repo: &gix::Repository, oid: &str) -> io::Result<Option<Output>> {
    let Some(id) = full_id(repo, oid) else {
        return Ok(None);
    };
    let Some(object) = repo
        .try_find_object(id)
        .map_err(|e| history::read_error(oid, e))?
    else {
        return Ok(None);
    };
    if object.kind != gix::object::Kind::Commit {
        return Ok(None);
    }
    Ok(Some(Output::ok(object.detach().data)))
}

/// `cat-file --batch-check=%(objecttype) %(objectsize)` and `--batch` for
/// a list of full ids, one a line.
fn batch(repo: &gix::Repository, input: &[u8], bodies: bool) -> io::Result<Option<Output>> {
    let mut out = Vec::new();
    for line in input.lines() {
        let Ok(name) = line.to_str() else {
            return Ok(None);
        };
        let Some(id) = full_id(repo, name) else {
            return Ok(None);
        };
        let Some(object) = repo
            .try_find_object(id)
            .map_err(|e| history::read_error(name, e))?
        else {
            out.extend_from_slice(format!("{name} missing\n").as_bytes());
            continue;
        };
        if bodies {
            out.extend_from_slice(
                format!("{id} {} {}\n", object.kind, object.data.len()).as_bytes(),
            );
            out.extend_from_slice(&object.data);
            out.push(b'\n');
        } else {
            out.extend_from_slice(format!("{} {}\n", object.kind, object.data.len()).as_bytes());
        }
    }
    Ok(Some(Output::ok(out)))
}

/// `for-each-ref --format=%(refname)%00%(objectname) <folder>/`: each ref
/// under the folder that names an object, sorted by name.
fn refs_with_ids(repo: &gix::Repository, prefix: &str) -> io::Result<Option<Output>> {
    if !prefix.starts_with("refs/") || !prefix.ends_with('/') || !refs::plain(prefix) {
        return Ok(None);
    }
    let platform = repo
        .references()
        .map_err(|e| history::read_error("the refs", e))?;
    let mut found = std::collections::BTreeMap::new();
    for r in platform
        .prefixed(prefix)
        .map_err(|e| history::read_error(prefix, e))?
    {
        let r = r.map_err(|e| history::read_error(prefix, e))?;
        let gix::refs::TargetRef::Object(id) = r.target() else {
            // A symbolic ref's object is git's to resolve.
            return Ok(None);
        };
        found.insert(r.name().as_bstr().to_owned(), id.to_owned());
    }
    let mut out = Vec::new();
    for (name, id) in found {
        out.extend_from_slice(&name);
        out.push(0);
        out.extend_from_slice(format!("{id}\n").as_bytes());
    }
    Ok(Some(Output::ok(out)))
}

/// The `log` shapes listed at [`answer`].
fn log(repo: &gix::Repository, args: &[&str]) -> io::Result<Option<Output>> {
    enum Format {
        /// `%H%x00%s%x00`, each commit ending with a newline.
        IdSubjectNul,
        /// `%H%x00%s`.
        IdSubject,
        /// `%s`.
        Subject,
    }
    let (grep, format, first_parent, spec, limit) = match args {
        [
            "--no-show-signature",
            "--fixed-strings",
            "--first-parent",
            grep,
            "--format=%H%x00%s%x00",
            spec,
            "--",
        ] => (Some(*grep), Format::IdSubjectNul, true, *spec, None),
        [
            "--no-show-signature",
            "--fixed-strings",
            grep,
            "--format=%H%x00%s%x00",
            spec,
            "--",
        ] => (Some(*grep), Format::IdSubjectNul, false, *spec, None),
        ["--fixed-strings", "--format=%H%x00%s", grep, spec, "--"] => {
            // Without `--no-show-signature`, the config may add a check.
            if repo
                .config_snapshot()
                .boolean("log.showSignature")
                .unwrap_or(false)
            {
                return Ok(None);
            }
            (Some(*grep), Format::IdSubject, false, *spec, None)
        }
        ["-1", "--no-show-signature", "--format=%s", spec, "--"] => {
            (None, Format::Subject, false, *spec, Some(1))
        }
        _ => return Ok(None),
    };
    let grep = match grep {
        Some(g) => match g.strip_prefix("--grep=") {
            Some(text) if !text.is_empty() => Some(text),
            _ => return Ok(None),
        },
        None => None,
    };
    // Messages are matched and printed as git re-encodes them: UTF-8
    // stored, UTF-8 out.
    if let Some(encoding) = repo.config_snapshot().string("i18n.logOutputEncoding")
        && !utf8_name(encoding.to_str_lossy().as_ref())
    {
        return Ok(None);
    }
    let (hidden, head) = match history::range(spec) {
        Some((base, head)) => match (
            peel(repo, base, gix::object::Kind::Commit)?,
            peel(repo, head, gix::object::Kind::Commit)?,
        ) {
            (Some(Some(base)), Some(Some(head))) => (Some(base), head),
            _ => return Ok(None),
        },
        None if spec.contains("..") => return Ok(None),
        None => match peel(repo, spec, gix::object::Kind::Commit)? {
            Some(Some(head)) => (None, head),
            _ => return Ok(None),
        },
    };
    let mut out = Vec::new();
    let mut listed = 0;
    for id in history::walk(repo, head, hidden, first_parent, None)? {
        if limit.is_some_and(|n| listed >= n) {
            break;
        }
        let object = repo
            .find_commit(id)
            .map_err(|e| history::read_error(&id.to_string(), e))?;
        let decoded = object
            .decode()
            .map_err(|e| history::read_error(&id.to_string(), e))?;
        if decoded
            .encoding
            .is_some_and(|e| !utf8_name(e.to_str_lossy().as_ref()))
        {
            return Ok(None);
        }
        let message: &[u8] = decoded.message;
        if let Some(text) = grep
            && message.find(text.as_bytes()).is_none()
        {
            continue;
        }
        listed += 1;
        let subject = subject(message);
        match format {
            Format::IdSubjectNul => {
                out.extend_from_slice(format!("{id}\0").as_bytes());
                out.extend_from_slice(&subject);
                out.extend_from_slice(b"\0\n");
            }
            Format::IdSubject => {
                out.extend_from_slice(format!("{id}\0").as_bytes());
                out.extend_from_slice(&subject);
                out.push(b'\n');
            }
            Format::Subject => {
                out.extend_from_slice(&subject);
                out.push(b'\n');
            }
        }
    }
    Ok(Some(Output::ok(out)))
}

fn utf8_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("utf-8") || name.eq_ignore_ascii_case("utf8")
}

/// One commit's parents, subject and committer time, as `rev-list
/// --parents -n 1 <c>` and `log -1 --format=%s` and `%ct` print them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitHead {
    pub parents: Vec<String>,
    /// The message's subject, as `%s` prints it, read as UTF-8 (lossily;
    /// a commit naming another encoding isn't re-encoded).
    pub subject: String,
    /// The committer's time, in seconds since the epoch (`%ct`).
    pub committer_seconds: i64,
}

/// `commit`'s parents, subject and committer time, read from that one commit object
/// ([`crate::ObjectReader`]: in-process, or git's own reader for a layout
/// gix doesn't read), with no walk: no ancestor is read. `None` when
/// there's no such commit.
pub fn commit_head(dir: &Path, commit: &str) -> io::Result<Option<CommitHead>> {
    let mut reader = crate::ObjectReader::open(dir)?;
    let Some((info, data)) = reader.contents(commit, u64::MAX)? else {
        return Ok(None);
    };
    if info.kind != "commit" {
        return Ok(None);
    }
    let kind = gix::hash::Kind::from_hex_len(info.oid.len())
        .ok_or_else(|| history::read_error(commit, "an object id of no known length"))?;
    let decoded = gix::objs::CommitRef::from_bytes(&data, kind)
        .map_err(|e| history::read_error(commit, e))?;
    let committer_seconds = decoded
        .committer()
        .and_then(|signature| signature.time())
        .map_err(|e| history::read_error(commit, e))?
        .seconds;
    Ok(Some(CommitHead {
        parents: decoded.parents().map(|id| id.to_string()).collect(),
        subject: String::from_utf8_lossy(&subject(decoded.message)).into_owned(),
        committer_seconds,
    }))
}

/// A message's subject as `%s` prints it: blank lines skipped, then the
/// first paragraph's lines, each without its trailing white space, joined
/// with a space.
fn subject(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut started = false;
    for line in message.split_inclusive(|&b| b == b'\n') {
        let trimmed = line.trim_end_with(|c| c.is_ascii_whitespace());
        if trimmed.is_empty() {
            if started {
                break;
            }
            continue;
        }
        if started {
            out.push(b' ');
        }
        out.extend_from_slice(trimmed);
        started = true;
    }
    out
}

/// Whether objects and refs can be written in-process: not in a
/// repository shared with a group (`core.sharedRepository`), whose files
/// git gives the shared permissions.
pub(crate) fn writes_in_process(repo: &gix::Repository) -> bool {
    let config = repo.config_snapshot();
    let shared = config.string("core.sharedRepository");
    let shared = shared
        .as_ref()
        .map(|s| s.to_str_lossy().to_ascii_lowercase());
    matches!(
        shared.as_deref(),
        None | Some("false" | "no" | "off" | "0" | "umask")
    )
}

/// The id git gives an object of `kind` holding `data`.
pub(crate) fn hash(
    repo: &gix::Repository,
    kind: gix::object::Kind,
    data: &[u8],
) -> io::Result<gix::ObjectId> {
    gix::objs::compute_hash(repo.object_hash(), kind, data)
        .map_err(|e| failure(format!("an object's id can't be computed: {e}")))
}

/// Writes an object as a loose object, as git does with
/// `core.fsync=objects`: compressed into a temporary file beside its
/// place, flushed to the disk, then linked into place. An object the
/// repository already holds (loose, packed or in an alternate) isn't
/// written again.
pub(crate) fn write_object(
    repo: &gix::Repository,
    common: &Path,
    kind: gix::object::Kind,
    data: &[u8],
) -> io::Result<gix::ObjectId> {
    let id = hash(repo, kind, data)?;
    write_hashed_object(repo, common, kind, id, data)?;
    Ok(id)
}

/// Installs the already hashed object with the same durability as [`write_object`].
pub(crate) fn write_hashed_object(
    repo: &gix::Repository,
    common: &Path,
    kind: gix::object::Kind,
    id: gix::ObjectId,
    data: &[u8],
) -> io::Result<()> {
    if repo.has_object(id) {
        return Ok(());
    }
    let hex = id.to_string();
    let dir = common.join("objects").join(&hex[..2]);
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let target = dir.join(&hex[2..]);
    let mut compressed = gix::zlib::stream::deflate::Write::new(
        Vec::with_capacity(data.len() / 2 + 64),
        gix::zlib::Compression::BEST_SPEED,
    );
    compressed.write_all(&gix::objs::encode::loose_header(kind, data.len() as u64))?;
    compressed.write_all(data)?;
    compressed.flush()?;
    let compressed = compressed.into_inner();
    let temp = temp_file(&dir)?;
    let written = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).open(&temp.0)?;
        file.write_all(&compressed)?;
        file.sync_all()?;
        drop(file);
        // Read-only, as git leaves an object, within the umask the file
        // was created under: no permission is added (git's `0444` mode,
        // which the umask also masks).
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&temp.0)?.permissions().mode() & 0o444;
        std::fs::set_permissions(&temp.0, std::fs::Permissions::from_mode(mode))?;
        match std::fs::hard_link(&temp.0, &target) {
            Ok(()) => Ok(()),
            // Another writer put the same object there first.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(_) => std::fs::rename(&temp.0, &target),
        }
    })();
    drop(temp);
    written
}

/// A new, empty temporary file in `dir`, removed when dropped.
struct Temp(std::path::PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

fn temp_file(dir: &Path) -> io::Result<Temp> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = dir.join(format!("tmp_obj_{}_{n}_{nanos}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(Temp(path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(failure("no temporary object file could be created"))
}

/// `mktree -z`: the tree of the entries on the input, each `<mode> <type>
/// <id>\t<name>` and a NUL, written. Every entry must name an object of
/// its type the repository holds, as git's check without `--missing`.
fn mktree(repo: &gix::Repository, common: &Path, input: &[u8]) -> io::Result<Option<Output>> {
    let mut entries = Vec::new();
    for record in input.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            return Ok(None);
        };
        let (head, name) = (&record[..tab], &record[tab + 1..]);
        let Ok(head) = head.to_str() else {
            return Ok(None);
        };
        let fields: Vec<&str> = head.split(' ').collect();
        let [mode, type_, oid] = fields.as_slice() else {
            return Ok(None);
        };
        let kind = match (*mode, *type_) {
            ("100644", "blob") => EntryKind::Blob,
            ("100755", "blob") => EntryKind::BlobExecutable,
            ("120000", "blob") => EntryKind::Link,
            ("040000", "tree") => EntryKind::Tree,
            _ => return Ok(None),
        };
        if !valid_tree_component(name) {
            return Ok(None);
        }
        let Some(id) = full_id(repo, oid) else {
            return Ok(None);
        };
        let Ok(header) = repo.find_header(id) else {
            return Ok(None);
        };
        if header.kind().to_string() != *type_ {
            return Ok(None);
        }
        entries.push(gix::objs::tree::Entry {
            mode: kind.into(),
            filename: name.into(),
            oid: id,
        });
    }
    entries.sort();
    if entries.windows(2).any(|w| w[0].filename == w[1].filename) {
        return Ok(None);
    }
    let tree = gix::objs::Tree { entries };
    let mut data = Vec::new();
    gix::objs::WriteTo::write_to(&tree, &mut data)
        .map_err(|e| failure(format!("a tree can't be encoded: {e}")))?;
    let id = write_object(repo, common, gix::object::Kind::Tree, &data)?;
    Ok(Some(Output::ok(format!("{id}\n").into_bytes())))
}

/// Who a commit or a ref's log entry is by: a name and an email as `git
/// var GIT_COMMITTER_IDENT` printed them, and the time zone it printed,
/// in minutes east of UTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    pub name: String,
    pub email: String,
    pub offset_minutes: i32,
    /// The prepared commit's timestamp when replay dates a reflog.
    /// Ordinary ref updates resolve their date from the environment.
    pub reflog_seconds: Option<i64>,
}

impl Ident {
    /// Whether git would store the name and email as given: nothing it
    /// strips from either end, and no `<`, `>` or newline in either.
    pub(crate) fn stored_as_is(&self) -> bool {
        let crud = |c: char| {
            c <= ' ' || matches!(c, '.' | ',' | ':' | ';' | '<' | '>' | '"' | '\\' | '\'')
        };
        [&self.name, &self.email].iter().all(|s| {
            !s.is_empty()
                && !s.starts_with(crud)
                && !s.ends_with(crud)
                && !s.contains(['<', '>', '\n'])
        }) && self.offset_minutes.unsigned_abs() < 24 * 60
    }

    fn signature(&self, seconds: i64) -> gix::actor::Signature {
        gix::actor::Signature {
            name: self.name.as_str().into(),
            email: self.email.as_str().into(),
            time: gix::date::Time::new(seconds, self.offset_minutes * 60),
        }
    }
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `commit-tree --no-gpg-sign <tree> -p <parent>...` with the message
/// `message`, authored and committed by `ident` now, written in-process:
/// its id, or `None` when git must write it (an author or committer date
/// in the environment, a commit encoding other than UTF-8, an identity git
/// would store otherwise, a tree or parent that isn't one).
pub fn commit_tree(
    common: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
    ident: &Ident,
) -> io::Result<Option<String>> {
    let Some(seconds) = commit_seconds() else {
        return Ok(None);
    };
    commit_tree_at(common, tree, parents, message, ident, seconds)
}

/// The default commit time, when neither date is supplied by git's caller.
pub(crate) fn commit_seconds() -> Option<i64> {
    (!["GIT_AUTHOR_DATE", "GIT_COMMITTER_DATE"]
        .iter()
        .any(|v| std::env::var_os(v).is_some()))
    .then(now_seconds)
}

/// Rebuild a replayed commit using the prepared commit's committer. The
/// prepared object supplies its identity, independent of process config.
pub fn rebuild_prepared_commit(
    common: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
    prepared: &[u8],
) -> io::Result<Option<String>> {
    let ident = prepared_commit_ident(prepared, tree.len())?;
    commit_tree_at(common, tree, parents, message, &ident, now_seconds())
}

/// The committer stored in a prepared commit, for replay's reflog and any
/// rebuild on a newer tip.
pub fn prepared_commit_ident(prepared: &[u8], oid_hex_len: usize) -> io::Result<Ident> {
    let refused = || failure("can't read the prepared commit's committer");
    let kind = gix::hash::Kind::from_hex_len(oid_hex_len).ok_or_else(refused)?;
    let commit = gix::objs::CommitRef::from_bytes(prepared, kind).map_err(|_| refused())?;
    let signature = commit.committer().map_err(|_| refused())?;
    let time = signature.time().map_err(|_| refused())?;
    let utf8 = |text: &gix::bstr::BStr| {
        std::str::from_utf8(text)
            .map(str::to_owned)
            .map_err(|_| refused())
    };
    Ok(Ident {
        name: utf8(signature.name)?,
        email: utf8(signature.email)?,
        offset_minutes: time.offset / 60,
        reflog_seconds: Some(time.seconds),
    })
}

fn commit_tree_at(
    common: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
    ident: &Ident,
    seconds: i64,
) -> io::Result<Option<String>> {
    if !ident.stored_as_is() {
        return Ok(None);
    }
    let Some(repo) = repo(common)? else {
        return Ok(None);
    };
    if !allows_commit(&repo) {
        return Ok(None);
    }
    let Some(tree) = object_of_kind(&repo, tree, gix::object::Kind::Tree) else {
        return Ok(None);
    };
    let mut parent_ids = Vec::new();
    for p in parents {
        let Some(id) = object_of_kind(&repo, p, gix::object::Kind::Commit) else {
            return Ok(None);
        };
        parent_ids.push(id);
    }
    let data = encode_commit(tree, parent_ids, message, ident, seconds)?;
    let id = write_object(&repo, common, gix::object::Kind::Commit, &data)?;
    record_answer();
    Ok(Some(id.to_string()))
}

/// Whether the common repository's settings allow in-process commits.
pub(crate) fn allows_commit(repo: &gix::Repository) -> bool {
    writes_in_process(repo)
        && repo
            .config_snapshot()
            .string("i18n.commitEncoding")
            .is_none_or(|encoding| utf8_name(encoding.to_str_lossy().as_ref()))
}

pub(crate) fn object_of_kind(
    repo: &gix::Repository,
    name: &str,
    kind: gix::object::Kind,
) -> Option<gix::ObjectId> {
    let id = full_id(repo, name)?;
    (repo.find_header(id).ok()?.kind() == kind).then_some(id)
}

/// Commit bytes can be encoded and hashed before their tree is published.
pub(crate) fn encode_commit(
    tree: gix::ObjectId,
    parents: Vec<gix::ObjectId>,
    message: &str,
    ident: &Ident,
    seconds: i64,
) -> io::Result<Vec<u8>> {
    let signature = ident.signature(seconds);
    let commit = gix::objs::Commit {
        tree,
        parents: parents.into(),
        author: signature.clone(),
        committer: signature,
        encoding: None,
        message: message.into(),
        extra_headers: Vec::new(),
    };
    let mut data = Vec::new();
    gix::objs::WriteTo::write_to(&commit, &mut data)
        .map_err(|e| failure(format!("a commit can't be encoded: {e}")))?;
    Ok(data)
}

pub(crate) fn record_answer() {
    ANSWERS.with(|n| n.set(n.get() + 1));
}

/// How a ref update ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Updated {
    /// The ref holds the new value (or, for a delete, is gone).
    Done,
    /// git must make this update ([`update_ref`]'s list).
    Git,
}

/// `update-ref --no-deref [-m <message>] <name> <new> <old>`, or with
/// `new` `None`, `update-ref --no-deref -d <name> <old>`, made
/// in-process: `old` all zeros means the ref must not exist yet. The lock
/// file is flushed to the disk before it's renamed over the ref, as git
/// does with `core.fsync=reference`, and a log entry is written where
/// git writes one, by `ident`. An update to the ref HEAD directly names
/// also logs to HEAD under the same policy.
///
/// A create (`old` all zeros) is refused whenever the ref exists, holding
/// any value, as git refuses it (gix alone takes a ref that already holds
/// `new`); git makes a create whose name is a folder of another ref or
/// inside one, loose or packed, so git's refusal is the one given (gix
/// alone sees only the loose files' conflict).
///
/// `core.logAllRefUpdates` is read from the repository's own config, as
/// git reads it with no global or system config (the graph writer's
/// runner); a caller whose git reads the user's config too gets that
/// config's answer only from git.
///
/// [`Updated::Git`] when git must make it: refs gix can't write here, a
/// log entry to write and no `ident` to write it as, a create whose name
/// conflicts with another ref's, or a committer date that must be read
/// by git. An error when the update can't be made,
/// a ref that no longer holds `old` (or, for a create, exists) included;
/// the caller reads the ref again to tell a lost race from a failure.
///
/// A failed ref transaction is never reported as made, even with the ref
/// found at the new value afterwards (another writer may have put it
/// there). Its reflog lines are taken back when the ref is found at the
/// old value, under every ref lock taken again, each log only while it
/// ends with exactly that line; any other log is left as it is and the
/// error says so. This one path differs from git, whose files backend
/// leaves the line after a failed rename (KCOMMITGAPS B1).
pub fn update_ref(
    common: &Path,
    name: &str,
    new: Option<&str>,
    old: &str,
    message: Option<&str>,
    ident: Option<&Ident>,
) -> io::Result<Updated> {
    let Some(repo) = repo(common)? else {
        return Ok(Updated::Git);
    };
    let store = ref_update_store(&repo);
    let update = RefUpdate {
        name,
        new,
        old,
        message: message.unwrap_or_default(),
        ident,
        seconds: ident.and_then(|i| i.reflog_seconds),
        through_head: false,
    };
    let Some(transaction) = prepare_ref_update(&update, &repo, &store, |id| repo.has_object(id))?
    else {
        return Ok(Updated::Git);
    };
    match transaction.finish() {
        Ok(()) => {
            crate::refs::sync_ref_parent_dir(common, name)?;
            Ok(Updated::Done)
        }
        // Known made: the transaction's commit returned success.
        Err(failed) if failed.completed => {
            crate::refs::sync_ref_parent_dir(common, name)?;
            Ok(Updated::Done)
        }
        // A failed commit is never taken as made, even with the ref at
        // the new value: another writer may have put it there.
        Err(failed) => Err(failure(format!("{name} can't be updated: {failed}"))),
    }
}

/// What a full ref names, read fresh from disk (packed refs reread).
/// Nothing is peeled, so no object is read.
pub(crate) enum RefIs {
    Missing,
    Object(gix::ObjectId),
    Symbolic,
}

impl std::fmt::Debug for RefIs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("Missing"),
            Self::Object(id) => write!(f, "Object({id})"),
            Self::Symbolic => f.write_str("Symbolic"),
        }
    }
}

pub(crate) fn ref_is(repo: &gix::Repository, name: &str) -> io::Result<RefIs> {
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

/// Use gix for CAS and ref locks. Its Disable mode skips even existing
/// logs, and its other modes can create logs Git would leave absent.
pub(crate) fn ref_update_store(repo: &gix::Repository) -> gix::refs::file::Store {
    let mut store = repo.refs.clone();
    store.write_reflog = gix::refs::store::WriteReflog::Disable;
    store
}

pub(crate) struct RefUpdate<'a> {
    pub name: &'a str,
    pub new: Option<&'a str>,
    pub old: &'a str,
    pub message: &'a str,
    pub ident: Option<&'a Ident>,
    /// A named commit or replay supplies the timestamp encoded in its
    /// object. An ordinary update resolves the committer date.
    pub seconds: Option<i64>,
    /// A named commit follows every symbolic link from HEAD. A direct
    /// update only checks HEAD's immediate target.
    pub through_head: bool,
}

/// Checks the update and takes the ref locks. The object can already be
/// in the repository or be held for publication before finish.
pub(crate) fn prepare_ref_update<'repo>(
    update: &RefUpdate<'_>,
    repo: &'repo gix::Repository,
    store: &'repo gix::refs::file::Store,
    has_new: impl FnOnce(gix::ObjectId) -> bool,
) -> io::Result<Option<PreparedRefUpdate<'repo>>> {
    let RefUpdate {
        name,
        new,
        old,
        through_head,
        ..
    } = *update;
    if !writes_in_process(repo) || !name.starts_with("refs/") || !refs::plain(name) {
        return Ok(None);
    }
    let Ok(full) = gix::refs::FullName::try_from(name) else {
        return Ok(None);
    };
    let Some(old_id) = full_id(repo, old) else {
        return Ok(None);
    };
    refs::plain_ref_chain(repo, name)?;
    let expected = if old_id.is_null() {
        PreviousValue::MustNotExist
    } else {
        PreviousValue::MustExistAndMatch(gix::refs::Target::Object(old_id))
    };
    let mut edits = Vec::new();
    let mut log_names = Vec::new();
    let mut change_ids = None;
    let change = match new {
        Some(new) => {
            let Some(new_id) = full_id(repo, new) else {
                return Ok(None);
            };
            // git refuses a ref to an object it doesn't hold.
            if new_id.is_null() || !has_new(new_id) {
                return Ok(None);
            }
            let Some(links) = head_links(repo, name, through_head)? else {
                return Err(failure(format!(
                    "HEAD no longer names {name}; commit again"
                )));
            };
            if !through_head && old_id != new_id {
                log_names.push(full.clone());
            }
            for (link, target) in links {
                log_names.push(link.clone());
                // Hold and compare each symbolic ref as well. A log-only
                // edit acquires its lock without replacing its contents.
                edits.push(RefEdit {
                    change: Change::Update {
                        log: LogChange {
                            mode: RefLog::Only,
                            ..Default::default()
                        },
                        expected: PreviousValue::MustExistAndMatch(Target::Symbolic(target)),
                        new: Target::Object(new_id),
                    },
                    name: link,
                    deref: false,
                });
            }
            if through_head && old_id != new_id {
                log_names.push(full.clone());
            }
            change_ids = Some((old_id, new_id));
            Change::Update {
                log: LogChange::default(),
                expected,
                new: Target::Object(new_id),
            }
        }
        None => {
            if old_id.is_null() {
                return Ok(None);
            }
            Change::Delete {
                expected,
                log: RefLog::AndReference,
            }
        }
    };
    let timeout = |key: &str, default: i64| {
        let ms = repo.config_snapshot().integer(key).unwrap_or(default);
        if ms < 0 {
            gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(3600))
        } else if ms == 0 {
            gix::lock::acquire::Fail::Immediately
        } else {
            gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_millis(
                ms as u64,
            ))
        }
    };
    let unchanged = change_ids.is_some_and(|(old, new)| old == new);
    let ref_base = ref_base(repo, &full);
    let leaf = RefEdit {
        change,
        name: full,
        deref: false,
    };
    // The leaf goes last, after each symbolic link (HEAD first): gix locks
    // in edit order, an unchanged update locks the leaf again after
    // `prepare`, and a failed commit takes them again, so all three take
    // the links before the leaf (git's own order too: it locks refs sorted
    // by name, `HEAD` before `refs/`).
    edits.push(leaf);
    // Every ref the transaction locks, to lock again after a failed commit,
    // in the order gix-ref 0.69.1 takes them in `prepare`: the packed refs'
    // lock first (store/file/transaction/prepare.rs:306-336), then each
    // ref in the order of the edits (prepare.rs:343-347). The packed refs'
    // lock goes in front once `prepare` shows it took it. One order for
    // every lock this transaction takes or takes again (KCOMMITGAPS F8):
    // with the packed refs first, a writer holding a ref lock never waits
    // for one this recovery holds.
    let mut locks = Vec::with_capacity(edits.len() + 1);
    for edit in &edits {
        let base = self::ref_base(repo, &edit.name);
        let path = edit.name.to_path().map_err(io::Error::other)?;
        locks.push(RetakeLock {
            resource: base.join(path),
            boundary: base.to_path_buf(),
            timeout: timeout("core.filesRefLockTimeout", 100),
        });
    }
    let new_id = change_ids.map(|(_, new)| new);
    let transaction = store
        .transaction()
        .prepare(
            edits,
            timeout("core.filesRefLockTimeout", 100),
            timeout("core.packedRefsTimeout", 1000),
        )
        .map_err(|e| failure(format!("{name} can't be updated: {e}")))?;
    // gix takes the packed refs' lock in `prepare` whenever the file
    // exists, even for an edit of a loose ref, and holds it to the end: its
    // lock file is there now only because this transaction holds it (a
    // lock held elsewhere fails `prepare`).
    let packed = repo.common_dir().join("packed-refs");
    if repo.common_dir().join("packed-refs.lock").exists() {
        locks.insert(
            0,
            RetakeLock {
                resource: packed,
                boundary: repo.common_dir().to_path_buf(),
                timeout: timeout("core.packedRefsTimeout", 1000),
            },
        );
    }
    // A create, checked under the ref's lock and the packed refs' (held
    // from `prepare` whenever the file exists): a ref that exists is
    // refused whatever it holds, and a name another ref's conflicts with
    // is git's to refuse.
    if new.is_some() && old_id.is_null() {
        if repo
            .try_find_reference(name)
            .map_err(|e| history::read_error(name, e))?
            .is_some()
        {
            drop(transaction);
            return Err(failure(format!(
                "{name} can't be updated: the reference already exists"
            )));
        }
        if name_conflicts(repo, name)? {
            drop(transaction);
            return Ok(None);
        }
    }
    // A delete of a packed ref rewrites `packed-refs`, which gix writes
    // and renames into place in `commit`, with no flush between: git
    // makes that one, flushing it as `core.fsync=reference` says. Read
    // after `prepare`, which holds the packed refs' lock whenever the file
    // exists, so no other writer packs the ref in between.
    if new.is_none() && packed_holds(repo, name)? {
        drop(transaction);
        return Ok(None);
    }
    // The ref's lock file holds its new value: on the disk before it's
    // renamed into place.
    if !unchanged {
        match std::fs::File::open(ref_base.join(format!("{name}.lock"))) {
            Ok(file) => file.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let Some(reflogs) = PlannedReflogs::select(repo, &log_names, change_ids, update)? else {
        return Ok(None);
    };
    // Git logs the HEAD side even for an old-to-old update. Gix drops the
    // leaf lock for a no-op, so reacquire it and compare the value again.
    let unchanged_ref_lock = if unchanged && !reflogs.is_empty() {
        let lock = gix::lock::Marker::acquire_to_hold_resource(
            ref_base.join(name),
            timeout("core.filesRefLockTimeout", 100),
            Some(ref_base.to_path_buf()),
            0,
        )
        .map_err(|e| failure(format!("{name} can't be locked: {e}")))?;
        let actual = repo
            .try_find_reference(name)
            .map_err(|e| history::read_error(name, e))?;
        if actual.is_none_or(|r| r.target() != Target::Object(old_id).to_ref()) {
            return Err(failure(format!("{name} changed while it was being locked")));
        }
        Some(lock)
    } else {
        None
    };
    let recovery = Recovery {
        repo,
        name: name.to_owned(),
        old: old_id,
        new: new_id,
        locks,
    };
    reflogs
        .prepare(transaction, unchanged_ref_lock, recovery)
        .map(Some)
}

/// Snapshot the symbolic links involved in a ref update. The ref
/// transaction compares the snapshot under locks before using it.
fn head_links(
    repo: &gix::Repository,
    name: &str,
    through_head: bool,
) -> io::Result<Option<Vec<(FullName, FullName)>>> {
    if through_head {
        refs::plain_ref_chain(repo, "HEAD")?;
    }
    let mut current = FullName::try_from("HEAD").expect("HEAD is a ref name");
    let mut links = Vec::new();
    for _ in 0..refs::MAX_HOPS {
        let path = current.to_path().map_err(io::Error::other)?;
        objects::special(&[ref_base(repo, &current).join(path)])?;
        let Some(reference) = repo
            .try_find_reference(current.as_ref().as_partial_name())
            .map_err(|e| history::read_error(&current.to_string(), e))?
        else {
            break;
        };
        let Target::Symbolic(target) = reference.target().into_owned() else {
            break;
        };
        if target.as_bstr() == name {
            links.push((current, target));
            return Ok(Some(links));
        }
        if !through_head {
            break;
        }
        if !target
            .as_bstr()
            .to_str()
            .ok()
            .is_some_and(|s| s.starts_with("refs/"))
        {
            break;
        }
        links.push((current, target.clone()));
        current = target;
    }
    Ok((!through_head).then(Vec::new))
}

/// Whether another ref, loose or packed, is a folder of `name` or lies
/// inside it (git's `'<other>' exists; cannot create '<name>'`), or a
/// folder stands where `name`'s file would go.
pub(crate) fn name_conflicts(repo: &gix::Repository, name: &str) -> io::Result<bool> {
    let common = repo.common_dir();
    if common.join(name).is_dir() {
        return Ok(true);
    }
    let packed = repo
        .refs
        .cached_packed_buffer()
        .map_err(|e| failure(format!("the packed refs can't be read: {e}")))?;
    // `refs` itself is no ref's name.
    for (i, _) in name.match_indices('/').skip(1) {
        let folder = &name[..i];
        if common.join(folder).is_file() {
            return Ok(true);
        }
        if let Some(packed) = &packed
            && packed
                .try_find(folder)
                .map_err(|e| failure(format!("the packed refs can't be read: {e}")))?
                .is_some()
        {
            return Ok(true);
        }
    }
    let Some(packed) = packed else {
        return Ok(false);
    };
    let inside = packed
        .iter_prefixed(format!("{name}/").into())
        .map_err(|e| failure(format!("the packed refs can't be read: {e}")))?
        .next()
        .is_some();
    Ok(inside)
}

/// Whether the packed refs hold `name`.
fn packed_holds(repo: &gix::Repository, name: &str) -> io::Result<bool> {
    let packed = repo
        .refs
        .cached_packed_buffer()
        .map_err(|e| failure(format!("the packed refs can't be read: {e}")))?;
    let Some(packed) = packed else {
        return Ok(false);
    };
    packed
        .try_find(name)
        .map(|found| found.is_some())
        .map_err(|e| failure(format!("the packed refs can't be read: {e}")))
}

fn ref_base<'a>(repo: &'a gix::Repository, name: &FullName) -> &'a Path {
    if name
        .as_ref()
        .category()
        .is_some_and(|c| c.is_worktree_private())
    {
        repo.git_dir()
    } else {
        repo.common_dir()
    }
}

/// The branches checked out in the repository's worktrees, as `git
/// worktree list --porcelain` names them (`branch <ref>`): the main
/// worktree's `HEAD` (unless the repository is bare), and each linked
/// worktree's whose `gitdir` file reads. `None` when git must list them.
pub fn checked_out_branches(common: &Path) -> io::Result<Option<Vec<String>>> {
    let Some(repo) = repo(common)? else {
        return Ok(None);
    };
    let mut heads = Vec::new();
    if !repo.is_bare() {
        heads.push(common.join("HEAD"));
    }
    let worktrees = common.join("worktrees");
    match std::fs::read_dir(&worktrees) {
        Ok(entries) => {
            let mut dirs: Vec<_> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
            dirs.sort();
            for dir in dirs {
                objects::special(&[dir.join("gitdir"), dir.join("HEAD")])?;
                match crate::read_capped(&dir.join("gitdir"), 4096) {
                    Ok(text) if !text.is_empty() => heads.push(dir.join("HEAD")),
                    _ => {}
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut branches = Vec::new();
    for head in heads {
        objects::special(std::slice::from_ref(&head))?;
        let text = match crate::read_capped(&head, 4096) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Ok(None),
        };
        let text = String::from_utf8_lossy(&text);
        match text.strip_prefix("ref:") {
            Some(target) => branches.push(target.trim().to_owned()),
            // A detached HEAD; anything else git reads its own way.
            None if full_id(&repo, text.trim()).is_some() => {}
            None => return Ok(None),
        }
    }
    Ok(Some(branches))
}

#[cfg(test)]
mod tests;
