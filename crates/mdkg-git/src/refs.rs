//! Ref and HEAD reads in-process, through gix: no `git` child process.
//!
//! Each answers as the git command it replaces does, for the worktree
//! `dir` is in (checked through [`crate::checkout_for`]). A repository gix
//! isn't built to read here (SHA-256 objects) runs that git command
//! instead, and so does a name these don't parse themselves (an
//! abbreviated object id, a revision expression).

use std::io;
use std::path::Path;

use gix::bstr::ByteSlice as _;

use crate::{checkout_for, command, failure, objects};

thread_local! {
    static LOOKUPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many names this thread resolved in-process ([`rev_verify`]), for tests
/// that check a read is kept.
#[cfg(test)]
pub(crate) fn lookups() -> u64 {
    LOOKUPS.with(std::cell::Cell::get)
}

pub(crate) fn in_process(dir: &Path) -> io::Result<Option<gix::Repository>> {
    objects::repo_for(&checkout_for(dir)?)
}

/// Refuses a name one of whose ref files is a FIFO or another special
/// file, which would block an in-process read for good ([`objects::special`]).
fn plain_ref_files(dir: &Path, name: &str) -> io::Result<()> {
    let checkout = checkout_for(dir)?;
    ref_files_in(&checkout.git_dir, &checkout.common, name)
}

fn ref_files_in(git_dir: &Path, common: &Path, name: &str) -> io::Result<()> {
    let mut paths = Vec::new();
    for base in [git_dir, common] {
        for rule in ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
            paths.push(base.join(format!("{rule}{name}")));
        }
        paths.push(base.join(format!("refs/remotes/{name}/HEAD")));
    }
    objects::special(&paths)
}

/// The most symbolic refs a chain may pass through, as git's own limit.
pub(crate) const MAX_HOPS: usize = 5;

/// [`plain_ref_files`] for `name` and for every ref a symbolic ref leads
/// to from it, one hop at a time, each checked before gix opens it: a
/// FIFO at the branch HEAD names would otherwise block a read that
/// follows HEAD for good.
pub(crate) fn plain_ref_chain(repo: &gix::Repository, name: &str) -> io::Result<()> {
    let (git_dir, common) = (repo.git_dir(), repo.common_dir());
    ref_files_in(git_dir, common, name)?;
    let Ok(partial) = <&gix::refs::PartialNameRef>::try_from(name) else {
        return Ok(());
    };
    let Some(found) = repo
        .try_find_reference(partial)
        .map_err(|e| read_error(name, e))?
    else {
        return Ok(());
    };
    let mut target = found.target().into_owned();
    for _ in 0..MAX_HOPS {
        let gix::refs::Target::Symbolic(to) = target else {
            return Ok(());
        };
        let to_name = to
            .as_bstr()
            .to_str()
            .map_err(|_| failure(format!("{name} leads to a ref whose name isn't UTF-8")))?;
        ref_files_in(git_dir, common, to_name)?;
        let Some(next) = repo
            .try_find_reference(to.as_ref().as_partial_name())
            .map_err(|e| read_error(to_name, e))?
        else {
            return Ok(());
        };
        target = next.target().into_owned();
    }
    Ok(())
}

fn read_error(what: &str, e: impl std::fmt::Display) -> io::Error {
    failure(format!("git couldn't read {what}: {e}"))
}

/// A plain ref or object name: no revision syntax, no option.
pub(crate) fn plain(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains(['^', '~', ':', '@', '{', '}', '[', '?', '*', '\\', ' '])
}

/// Whether `git check-ref-format <name>` accepts `name`, judged here by
/// git's rules (refs.c `check_refname_format`, no options): at least two
/// `/`-separated components, none empty, none starting with `.` or ending
/// with `.lock`; no `..`, no `@{`, no ASCII control character, space,
/// `~`, `^`, `:`, `?`, `*`, `[` or backslash; no trailing `.`; and not
/// the name `@`. Anything else is allowed, `@` and braces included
/// (`refs/heads/feature/attached@review`, `refs/heads/release{stable}`).
pub fn check_ref_format(name: &str) -> bool {
    let bad_byte = |b: u8| b < 0x20 || b == 0x7f || b" ~^:?*[\\".contains(&b);
    let components: Vec<&str> = name.split('/').collect();
    name != "@"
        && components.len() >= 2
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name.bytes().any(bad_byte)
        && components
            .iter()
            .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

/// A full ref name (`refs/...`) git takes literally: one
/// [`check_ref_format`] accepts. Such a name is no revision expression
/// (no `^`, `~`, `:` or `@{`), so it names that ref and nothing else.
pub(crate) fn literal_full(name: &str) -> bool {
    name.starts_with("refs/") && check_ref_format(name)
}

/// `name` as a full object id of the repository's own hash (40 hex digits
/// for SHA-1, 64 for SHA-256).
fn full_oid(repo: &gix::Repository, name: &str) -> Option<gix::ObjectId> {
    (name.len() == repo.object_hash().len_in_hex())
        .then(|| gix::ObjectId::from_hex(name.as_bytes()).ok())
        .flatten()
}

/// The object `spec` names, as `git rev-parse --verify --quiet <spec>`
/// answers: `None` when it exits 1. `spec` is a ref name or a full object
/// id, optionally peeled with `^{commit}` or `^{tree}`. A ref that can't
/// be read (a torn ref file) is an error, never absence.
pub fn rev_verify(dir: &Path, spec: &str) -> io::Result<Option<String>> {
    let (base, peel) = if let Some(base) = spec.strip_suffix("^{commit}") {
        (base, Some(gix::object::Kind::Commit))
    } else if let Some(base) = spec.strip_suffix("^{tree}") {
        (base, Some(gix::object::Kind::Tree))
    } else {
        (spec, None)
    };
    // A full ref name git's rules allow is read literally, `@` and braces
    // included; any other name with revision syntax is git's to parse.
    let repo = match in_process(dir)? {
        Some(repo) if plain(base) || literal_full(base) => repo,
        _ => return rev_verify_git(dir, spec),
    };
    match verify_in(&repo, base, peel)? {
        Some(answer) => Ok(answer),
        None => rev_verify_git(dir, spec),
    }
}

/// [`rev_verify`]'s answer for the plain name `base`, peeled to `peel`,
/// read in `repo`; `None` for an abbreviated id, which git matches.
pub(crate) fn verify_in(
    repo: &gix::Repository,
    base: &str,
    peel: Option<gix::object::Kind>,
) -> io::Result<Option<Option<String>>> {
    // An abbreviated id is matched against objects only by git.
    let full = full_oid(repo, base);
    if full.is_none() && base.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    LOOKUPS.with(|n| n.set(n.get() + 1));
    let id = if let Some(id) = full {
        if !repo.has_object(id) {
            return Ok(Some(None));
        }
        id
    } else {
        let Ok(name) = <&gix::refs::PartialNameRef>::try_from(base) else {
            return Ok(Some(None));
        };
        plain_ref_chain(repo, base)?;
        let Some(mut found) = repo
            .try_find_reference(name)
            .map_err(|e| read_error(base, e))?
        else {
            return Ok(Some(None));
        };
        // Followed to the object it names, unpeeled and unread, as git
        // prints a ref naming a missing object.
        match found.follow_to_object() {
            Ok(id) => id.detach(),
            Err(_) => return Ok(Some(None)),
        }
    };
    let Some(kind) = peel else {
        return Ok(Some(Some(id.to_string())));
    };
    Ok(Some(
        repo.find_object(id)
            .ok()
            .and_then(|object| object.peel_to_kind(kind).ok())
            .map(|object| object.id.to_string()),
    ))
}

fn rev_verify_git(dir: &Path, spec: &str) -> io::Result<Option<String>> {
    let out = command(dir)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options", spec])
        .run(None)?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
        Some(1) => Ok(None),
        code => Err(failure(format!(
            "git couldn't resolve {spec} (exit {code:?})"
        ))),
    }
}

/// The ref the ref `name` (a full name, or `HEAD`) points to when it's a
/// symbolic ref, as `git symbolic-ref -q <name>` prints it: the chain of
/// symbolic refs followed to its last name (a ref naming an object, or
/// none), the way git resolves it; `None` for a ref naming an object, or
/// none. Read in-process; git answers what that read can't say as git
/// would: refs gix can't read, a chain longer than git follows (or a
/// loop), and a target that isn't UTF-8, which is refused rather than
/// altered.
pub fn symbolic_ref(dir: &Path, name: &str) -> io::Result<Option<String>> {
    let Some(repo) = in_process(dir)? else {
        return symbolic_ref_git(dir, name);
    };
    let mut at = name.to_owned();
    let mut target = None;
    // git reads at most MAX_HOPS refs for a name: the last must be no
    // symbolic ref (four hops), else git refuses it.
    for _ in 0..MAX_HOPS {
        let Ok(partial) = <&gix::refs::PartialNameRef>::try_from(at.as_str()) else {
            return match target {
                None => Err(failure(format!("{name} isn't a valid ref name"))),
                Some(_) => symbolic_ref_git(dir, name),
            };
        };
        plain_ref_files(dir, &at)?;
        let found = repo
            .try_find_reference(partial)
            .map_err(|e| read_error(&at, e))?;
        let Some(found) = found else {
            return Ok(target);
        };
        match found.target() {
            gix::refs::TargetRef::Object(_) => return Ok(target),
            gix::refs::TargetRef::Symbolic(to) => match to.as_bstr().to_str() {
                Ok(to) => {
                    at = to.to_owned();
                    target = Some(at.clone());
                }
                Err(_) => return symbolic_ref_git(dir, name),
            },
        }
    }
    symbolic_ref_git(dir, name)
}

/// [`symbolic_ref`]'s answer from `git symbolic-ref -q`.
fn symbolic_ref_git(dir: &Path, name: &str) -> io::Result<Option<String>> {
    let out = command(dir).args(["symbolic-ref", "-q", name]).run(None)?;
    match out.status.code() {
        Some(0) => {
            let mut raw = out.stdout;
            if raw.last() == Some(&b'\n') {
                raw.pop();
            }
            String::from_utf8(raw)
                .map(Some)
                .map_err(|_| failure(format!("{name} names a ref that isn't UTF-8")))
        }
        Some(1) => Ok(None),
        code => Err(failure(format!("git couldn't read {name} (exit {code:?})"))),
    }
}

/// Whether the ref with exactly this full name exists, read with ref
/// paranoia: a ref file that can't be read is an error.
pub fn ref_exists(dir: &Path, full_name: &str) -> io::Result<bool> {
    let Some(repo) = in_process(dir)? else {
        let out = command(dir)
            .env("GIT_REF_PARANOIA", "1")
            .args([
                "for-each-ref",
                "--format=%(refname)",
                "--end-of-options",
                full_name,
            ])
            .run(None)?;
        if !out.status.success() || !out.stderr.is_empty() {
            return Err(failure(format!("git couldn't list {full_name} cleanly")));
        }
        return Ok(out
            .stdout
            .split(|b| *b == b'\n')
            .any(|line| line == full_name.as_bytes()));
    };
    let Ok(name) = <&gix::refs::FullNameRef>::try_from(full_name) else {
        return Err(failure(format!("{full_name} isn't a full ref name")));
    };
    plain_ref_files(dir, full_name)?;
    let found = repo
        .refs
        .try_find(name)
        .map_err(|e| read_error(full_name, e))?;
    Ok(found.is_some_and(|r| r.name.as_bstr() == full_name.as_bytes().as_bstr()))
}

/// The type (`blob`, `tree` or `commit`) of the entry at `path` in commit
/// `commit`'s tree, as `git ls-tree --full-tree <commit> -- <path>` lists
/// it, or `None` when there's none. `path` is literal, `/`-separated.
pub fn tree_entry_kind(dir: &Path, commit: &str, path: &str) -> io::Result<Option<String>> {
    let Some(repo) = in_process(dir)? else {
        let out = command(dir)
            .args([
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                "--full-tree",
                "--end-of-options",
                commit,
                "--",
                path,
            ])
            .run(None)?;
        if !out.status.success() {
            return Err(failure(format!(
                "git couldn't list {path} at {commit} (exit {:?})",
                out.status.code()
            )));
        }
        let Some(entry) = out.stdout.split(|b| *b == 0).find(|e| !e.is_empty()) else {
            return Ok(None);
        };
        let entry = String::from_utf8_lossy(entry);
        return Ok(entry.split_whitespace().nth(1).map(str::to_owned));
    };
    let id = rev_verify(dir, &format!("{commit}^{{tree}}"))?
        .ok_or_else(|| failure(format!("{commit} names no tree")))?;
    let id = gix::ObjectId::from_hex(id.as_bytes()).map_err(|e| read_error(commit, e))?;
    let parts = Path::new(path)
        .components()
        .map(|c| c.as_os_str().as_encoded_bytes());
    Ok(crate::plumbing::lookup(&repo, id, parts)?
        .map(|(kind, _)| crate::history::mode(kind).1.to_owned()))
}

/// The id of the folder at `path` in commit `commit`'s tree, as `git
/// rev-parse --verify --quiet <commit>:<path>` answers for a tree; `None`
/// when the commit has nothing there, or a file. `path` is literal,
/// `/`-separated.
pub fn subtree(dir: &Path, commit: &str, path: &str) -> io::Result<Option<String>> {
    let Some(repo) = in_process(dir)? else {
        if tree_entry_kind(dir, commit, path)?.as_deref() != Some("tree") {
            return Ok(None);
        }
        return rev_verify_git(dir, &format!("{commit}:{path}"));
    };
    let id = rev_verify(dir, &format!("{commit}^{{tree}}"))?
        .ok_or_else(|| failure(format!("{commit} names no tree")))?;
    let id = gix::ObjectId::from_hex(id.as_bytes()).map_err(|e| read_error(commit, e))?;
    let tree = repo
        .find_object(id)
        .map_err(|e| read_error(commit, e))?
        .into_tree();
    let entry = tree
        .lookup_entry_by_path(path)
        .map_err(|e| read_error(path, e))?;
    Ok(entry
        .filter(|e| e.mode().is_tree())
        .map(|e| e.object_id().to_string()))
}

/// What a file in a tree is, by its mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// `100644`.
    File,
    /// `100755`.
    Executable,
    /// `120000`: its content is the link's target.
    Link,
}

/// One file of a tree with its content: what `git ls-tree -r` lists, read
/// as `git cat-file blob` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFile {
    /// `/`-separated, relative to the tree.
    pub path: String,
    pub kind: FileKind,
    pub data: Vec<u8>,
}

/// Every file below the tree `tree` (a full id), in git's order, with its
/// content. A submodule's entry isn't a file and is left out. A name that
/// isn't UTF-8 is an error.
pub fn tree_files(dir: &Path, tree: &str) -> io::Result<Vec<TreeFile>> {
    let Some(repo) = in_process(dir)? else {
        return tree_files_git(dir, tree);
    };
    let id = full_oid(&repo, tree).ok_or_else(|| failure(format!("{tree} isn't a full id")))?;
    let mut files = Vec::new();
    walk(&repo, id, "", &mut files)?;
    Ok(files)
}

fn walk(
    repo: &gix::Repository,
    id: gix::ObjectId,
    prefix: &str,
    files: &mut Vec<TreeFile>,
) -> io::Result<()> {
    let shown = if prefix.is_empty() {
        "the tree"
    } else {
        prefix
    };
    let tree = repo
        .find_object(id)
        .map_err(|e| read_error(shown, e))?
        .try_into_tree()
        .map_err(|e| read_error(shown, e))?;
    for entry in tree.iter() {
        let entry = entry.map_err(|e| read_error(shown, e))?;
        let name = entry
            .filename()
            .to_str()
            .map_err(|_| failure(format!("a name in {shown} isn't UTF-8")))?;
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let mode = entry.mode();
        if mode.is_tree() {
            walk(repo, entry.object_id(), &path, files)?;
            continue;
        }
        if mode.is_commit() {
            continue;
        }
        let data = repo
            .find_object(entry.object_id())
            .map_err(|e| read_error(&path, e))?
            .detach()
            .data;
        files.push(TreeFile {
            kind: kind_of(mode.is_link(), mode.is_executable()),
            path,
            data,
        });
    }
    Ok(())
}

fn kind_of(link: bool, executable: bool) -> FileKind {
    match (link, executable) {
        (true, _) => FileKind::Link,
        (false, true) => FileKind::Executable,
        (false, false) => FileKind::File,
    }
}

/// [`tree_files`] through `git`, for a repository read in-process can't
/// open (reftable refs).
fn tree_files_git(dir: &Path, tree: &str) -> io::Result<Vec<TreeFile>> {
    let out = command(dir)
        .args([
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            "--end-of-options",
            tree,
        ])
        .run(None)?;
    if !out.status.success() {
        return Err(failure(format!(
            "git couldn't list {tree} (exit {:?})",
            out.status.code()
        )));
    }
    let mut files = Vec::new();
    for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = std::str::from_utf8(entry)
            .map_err(|_| failure(format!("a name in {tree} isn't UTF-8")))?;
        let (meta, path) = entry
            .split_once('\t')
            .ok_or_else(|| failure(format!("git listed {tree} oddly")))?;
        let mut meta = meta.split(' ');
        let (Some(mode), Some(kind), Some(id)) = (meta.next(), meta.next(), meta.next()) else {
            return Err(failure(format!("git listed {tree} oddly")));
        };
        if kind != "blob" {
            continue;
        }
        let blob = command(dir)
            .args(["cat-file", "blob", "--end-of-options", id])
            .run(None)?;
        if !blob.status.success() {
            return Err(failure(format!("git couldn't read {path} in {tree}")));
        }
        files.push(TreeFile {
            path: path.to_owned(),
            kind: kind_of(mode == "120000", mode == "100755"),
            data: blob.stdout,
        });
    }
    Ok(files)
}

/// Whether the repository has no commit at all yet: no branch, tag or
/// other ref names anything, and HEAD names no commit (a fresh `git
/// init`; a detached HEAD whose branches were deleted still has commits).
pub fn no_commits(repo: &Path) -> io::Result<bool> {
    let refs = command(repo)
        .args(["for-each-ref", "--count=1", "--format=%(refname)"])
        .run(None)?;
    if !refs.status.success() {
        return Err(failure(format!(
            "git for-each-ref --count=1 --format=%(refname): {}",
            String::from_utf8_lossy(&refs.stderr).trim()
        )));
    }
    if !refs.stdout.is_empty() {
        return Ok(false);
    }
    let head = command(repo)
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .run(None)?;
    Ok(!head.status.success())
}

/// The commit `refname` names, read in-process where git's own files can
/// be ([`rev_verify`] runs git otherwise); an error when it
/// names none, as `rev-parse --verify` fails.
pub fn commit_of(repo: &Path, refname: &str) -> io::Result<String> {
    crate::cached_ref(repo, refname, "coord_commit", || {
        rev_verify(repo, &format!("{refname}^{{commit}}"))?
            .ok_or_else(|| io::Error::other(format!("git rev-parse: {refname} names no commit")))
    })
}

/// The worktree's HEAD commit and its branch's short name (`HEAD` when
/// detached), as `git rev-parse HEAD` and `git rev-parse --abbrev-ref
/// HEAD` print them. An unborn branch is an error.
pub fn head(dir: &Path) -> io::Result<(String, String)> {
    let commit =
        rev_verify(dir, "HEAD^{commit}")?.ok_or_else(|| failure("HEAD names no commit"))?;
    let branch = match symbolic_ref(dir, "HEAD")? {
        None => "HEAD".to_owned(),
        Some(full) => match full.strip_prefix("refs/heads/") {
            // A short name another ref also answers to is spelled
            // `heads/<name>`, as git does.
            Some(short) => match rev_full_name(dir, short)? {
                Some(other) if other != full => format!("heads/{short}"),
                _ => short.to_owned(),
            },
            None => full,
        },
    };
    Ok((commit, branch))
}

/// The full name git's lookup rules find for `short` first.
fn rev_full_name(dir: &Path, short: &str) -> io::Result<Option<String>> {
    let Some(repo) = in_process(dir)? else {
        return Ok(None);
    };
    let Ok(name) = <&gix::refs::PartialNameRef>::try_from(short) else {
        return Ok(None);
    };
    plain_ref_files(dir, short)?;
    Ok(repo
        .try_find_reference(name)
        .map_err(|e| read_error(short, e))?
        .and_then(|r| r.name().as_bstr().to_str().ok().map(str::to_owned)))
}

/// [`crate::code_main_ref`]'s rule, from `mdkg.mainRef`'s value and a test of
/// which full refs exist: a full name as it is, else the local branch,
/// or the remote-tracking ref of that name when only it exists.
pub(crate) fn main_ref_name(
    configured: Option<String>,
    mut exists: impl FnMut(&str) -> io::Result<bool>,
) -> io::Result<String> {
    let value = configured
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "main".to_string());
    if value.starts_with("refs/") {
        return Ok(value);
    }
    let local = format!("refs/heads/{value}");
    let remote = format!("refs/remotes/{value}");
    if !exists(&local)? && exists(&remote)? {
        return Ok(remote);
    }
    Ok(local)
}

/// Reads `full_name` in `common` without dereferencing symbolic refs:
/// `Ok(None)` if absent, `Ok(Some(oid))` if direct, `Err` if symbolic or
/// unreadable.
pub fn ref_direct_oid(common: &Path, full_name: &str) -> io::Result<Option<String>> {
    if !literal_full(full_name) {
        return Err(failure(format!(
            "{full_name:?} isn't a valid full ref name"
        )));
    }
    if let Some(repo) = objects::repo_at_common(common)? {
        ref_files_in(common, common, full_name)?;
        return match crate::plumbing::ref_is(&repo, full_name)? {
            crate::plumbing::RefIs::Missing => Ok(None),
            crate::plumbing::RefIs::Object(id) => Ok(Some(id.to_string())),
            crate::plumbing::RefIs::Symbolic => Err(failure(format!(
                "{full_name} is a symbolic ref, not a direct ref"
            ))),
        };
    }
    let sym = crate::common_command(common)
        .args(["symbolic-ref", "-q", full_name])
        .run(None)?;
    if sym.status.success() {
        return Err(failure(format!(
            "{full_name} is a symbolic ref, not a direct ref"
        )));
    }
    let out = crate::common_command(common)
        .args(["rev-parse", "--verify", "--quiet", full_name])
        .run(None)?;
    if !out.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Ok((!oid.is_empty()).then_some(oid))
}

/// Lists `(full_ref_name, object_id)` entries whose name begins with `prefix`
/// (e.g. `"refs/mdkg/pending/"`), in-process via gix when supported.
pub fn list_refs_with_prefix(common: &Path, prefix: &str) -> io::Result<Vec<(String, String)>> {
    let args = [
        "for-each-ref",
        "--format=%(refname)%00%(objectname)",
        prefix,
    ];
    let stdout = match crate::plumbing::answer(common, &args, None)? {
        Some(out) if out.code == 0 => out.stdout,
        _ => {
            let out = crate::common_command(common)
                .env("GIT_REF_PARANOIA", "1")
                .args(args)
                .run(None)?;
            if !out.status.success() {
                return Err(failure(format!(
                    "git for-each-ref {prefix} failed (exit {:?})",
                    out.status.code()
                )));
            }
            out.stdout
        }
    };
    let mut found = Vec::new();
    for line in stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let mut parts = line.splitn(2, |b| *b == 0);
        let name = parts
            .next()
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or_else(|| failure("non-UTF-8 ref name in for-each-ref"))?;
        let oid = parts
            .next()
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or_default();
        found.push((name.to_owned(), oid.to_owned()));
    }
    Ok(found)
}

/// Syncs the parent directory chain of `full_name` under `common` (from the
/// nearest existing parent directory up to `<common>/refs`, plus `<common>`
/// when `packed-refs` exists, or `<common>/reftable` on reftable repos).
/// Never discards `sync_dir` errors (F4).
pub fn sync_ref_parent_dir(common: &Path, full_name: &str) -> io::Result<()> {
    let reftable = common.join("reftable");
    if reftable.is_dir() {
        return mdkg_format::fs::sync_dir(&reftable);
    }
    let refs_root = common.join("refs");
    let mut cur = common.join(full_name).parent().map(Path::to_path_buf);
    while let Some(dir) = cur {
        if dir.is_dir() {
            mdkg_format::fs::sync_dir(&dir)?;
        }
        if dir == refs_root || dir == common {
            break;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
    if common.join("packed-refs").exists() {
        mdkg_format::fs::sync_dir(common)?;
    }
    Ok(())
}

/// Checks whether creating `full_name` under `common` would hit a loose,
/// packed, or reftable directory/file (D/F) ref namespace conflict (either an
/// ancestor ref like `refs/heads/a` blocking `refs/heads/a/b`, or a
/// descendant ref like `refs/heads/a/b` blocking `refs/heads/a`).
pub fn ref_name_conflicts(common: &Path, full_name: &str) -> io::Result<bool> {
    if !literal_full(full_name) {
        return Err(failure(format!(
            "{full_name:?} isn't a valid full ref name"
        )));
    }
    if let Some(repo) = objects::repo_at_common(common)?
        && crate::plumbing::name_conflicts(&repo, full_name)?
    {
        return Ok(true);
    }
    // Descendant refs (covers loose, packed, and reftable).
    if !list_refs_with_prefix(common, &format!("{full_name}/"))?.is_empty() {
        return Ok(true);
    }
    // Ancestor refs (skipping `refs`).
    for (i, _) in full_name.match_indices('/').skip(1) {
        let ancestor = &full_name[..i];
        match ref_direct_oid(common, ancestor) {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => {}
            // A symbolic ref at an ancestor is also a namespace conflict.
            Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

/// Atomically creates, updates, or deletes a direct ref `name` under `common`
/// with CAS (`old` = `None` for must-not-exist, or `Some(expected_oid)`) and
/// `--no-deref` semantics (never dereferencing a symbolic ref).
pub fn update_ref_no_deref(
    common: &Path,
    name: &str,
    new: Option<&str>,
    old: Option<&str>,
    message: Option<&str>,
) -> io::Result<()> {
    // Reject symbolic refs before updating or deleting so we never deref.
    let _ = ref_direct_oid(common, name)?;
    let zero_oid;
    let old_str = match old {
        Some(o) => o,
        None => {
            let hex_len = new.map_or(40, str::len);
            zero_oid = "0".repeat(if hex_len == 64 { 64 } else { 40 });
            &zero_oid
        }
    };
    match crate::plumbing::update_ref(common, name, new, old_str, message, None)? {
        crate::plumbing::Updated::Done => {
            sync_ref_parent_dir(common, name)?;
            Ok(())
        }
        crate::plumbing::Updated::Git => {
            let mut args: Vec<&str> = vec![
                "-c",
                "core.fsync=objects,reference",
                "-c",
                "core.fsyncMethod=fsync",
                "update-ref",
                "--no-deref",
            ];
            if let Some(msg) = message {
                args.push("-m");
                args.push(msg);
            }
            match new {
                Some(new_oid) => {
                    args.push(name);
                    args.push(new_oid);
                    args.push(old_str);
                }
                None => {
                    args.push("-d");
                    args.push(name);
                    args.push(old_str);
                }
            }
            let out = crate::common_command(common).args(args).run(None)?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                return Err(failure(format!("git update-ref {name} failed: {err}")));
            }
            sync_ref_parent_dir(common, name)?;
            Ok(())
        }
    }
}

/// Updates symbolic ref `name` (typically `"HEAD"`) in `git_dir` (a linked
/// worktree's admin dir or `.git`) from `expected_old` to `new_target` with
/// strict expected-target CAS under `<name>.lock` + fsync + dir sync.
/// Idempotent when `name` already points to `new_target` (still enforces
/// parent dir sync barrier on replay). Refuses reftable repositories
/// explicitly with `ErrorKind::Unsupported` (F11).
pub fn set_symbolic_ref_cas(
    git_dir: &Path,
    name: &str,
    expected_old: &str,
    new_target: &str,
) -> io::Result<()> {
    if name != "HEAD" && !literal_full(name) {
        return Err(failure(format!("{name:?} isn't a valid symbolic ref name")));
    }
    if !literal_full(expected_old) || !literal_full(new_target) {
        return Err(failure(format!(
            "symbolic ref target must be a full ref name ({expected_old:?} -> {new_target:?})"
        )));
    }
    if is_reftable_git_dir(git_dir) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic symbolic-ref CAS is not supported on reftable repositories",
        ));
    }
    let path = git_dir.join(name);
    objects::special(std::slice::from_ref(&path))?;
    let lock = crate::lockfile::acquire(&path, false).map_err(|e| match e {
        crate::lockfile::Refused::Held(p) => failure(format!("{} is locked", p.display())),
        crate::lockfile::Refused::Io(io) => io,
    })?;
    let raw = std::fs::read_to_string(&path)?;
    let current = raw.trim_end_matches(['\r', '\n']);
    let want_old = format!("ref: {expected_old}");
    let want_new = format!("ref: {new_target}");
    let parent = path
        .parent()
        .ok_or_else(|| failure(format!("{} has no parent directory", path.display())))?;
    if current == want_new {
        drop(lock);
        mdkg_format::fs::sync_dir(parent)?;
        return Ok(());
    }
    if current != want_old {
        return Err(failure(format!(
            "{} points to {current:?}, expected {want_old:?}",
            path.display()
        )));
    }
    let body = format!("{want_new}\n");
    crate::lockfile::install(lock, body.as_bytes())?;
    mdkg_format::fs::sync_dir(parent)?;
    Ok(())
}

/// True when `git_dir` (or its linked worktree's common directory) uses
/// Git's reftable backend.
pub fn is_reftable_git_dir(git_dir: &Path) -> bool {
    if git_dir.join("reftable").exists() {
        return true;
    }
    if let Ok(commondir) = std::fs::read_to_string(git_dir.join("commondir")) {
        let rel = commondir.trim();
        if !rel.is_empty() && git_dir.join(rel).join("reftable").exists() {
            return true;
        }
    }
    false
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

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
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
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A chain of symbolic refs is followed to its last name, as `git
    /// symbolic-ref -q` prints it, in-process; a dangling end is that
    /// name; a loop and a target that isn't UTF-8 are git's, refused
    /// (review 1 F1 of GITSPAWNS-SESSION).
    #[test]
    fn symbolic_ref_follows_a_chain_as_git_does() {
        let dir = fixture("sha1");
        let dir = dir.0.as_path();
        git(dir, &["symbolic-ref", "refs/heads/a", "refs/heads/b"]);
        git(dir, &["symbolic-ref", "refs/heads/b", "refs/heads/main"]);
        git(dir, &["symbolic-ref", "HEAD", "refs/heads/a"]);
        crate::fresh_reads();
        for (start, git_says) in [
            ("HEAD", "refs/heads/main"),
            ("refs/heads/a", "refs/heads/main"),
        ] {
            assert_eq!(git(dir, &["symbolic-ref", "-q", start]), git_says);
            let before = crate::children::spawned_here();
            assert_eq!(symbolic_ref(dir, start).unwrap().as_deref(), Some(git_says));
            assert_eq!(
                crate::children::spawned_here(),
                before,
                "{start} in-process"
            );
        }
        // git's depth: four symbolic hops resolve, five are refused.
        git(dir, &["symbolic-ref", "refs/heads/b", "refs/heads/c"]);
        git(dir, &["symbolic-ref", "refs/heads/c", "refs/heads/main"]);
        crate::fresh_reads();
        assert_eq!(git(dir, &["symbolic-ref", "-q", "HEAD"]), "refs/heads/main");
        assert_eq!(
            symbolic_ref(dir, "HEAD").unwrap().as_deref(),
            Some("refs/heads/main")
        );
        git(dir, &["symbolic-ref", "refs/heads/c", "refs/heads/d"]);
        git(dir, &["symbolic-ref", "refs/heads/d", "refs/heads/main"]);
        crate::fresh_reads();
        assert_eq!(git(dir, &["symbolic-ref", "-q", "HEAD"]), "");
        assert!(symbolic_ref(dir, "HEAD").is_err());
        git(dir, &["symbolic-ref", "refs/heads/b", "refs/heads/missing"]);
        crate::fresh_reads();
        assert_eq!(
            git(dir, &["symbolic-ref", "-q", "HEAD"]),
            "refs/heads/missing"
        );
        assert_eq!(
            symbolic_ref(dir, "HEAD").unwrap().as_deref(),
            Some("refs/heads/missing")
        );
        assert_eq!(symbolic_ref(dir, "refs/heads/main").unwrap(), None);
        assert_eq!(symbolic_ref(dir, "refs/heads/nothere").unwrap(), None);
        // A loop: git refuses it, and so does this.
        git(dir, &["symbolic-ref", "refs/heads/b", "refs/heads/a"]);
        crate::fresh_reads();
        assert!(symbolic_ref(dir, "HEAD").is_err());
        // A target that isn't UTF-8: git prints its bytes; this refuses it
        // rather than read it as detached or alter it.
        std::fs::write(dir.join(".git/refs/heads/b"), b"ref: refs/heads/\xff\n").unwrap();
        crate::fresh_reads();
        let printed = Command::new("git")
            .args(["-C"])
            .arg(dir)
            .args(["symbolic-ref", "-q", "HEAD"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert_eq!(printed.stdout, b"refs/heads/\xff\n");
        let refused = symbolic_ref(dir, "HEAD").expect_err("not UTF-8");
        assert!(refused.to_string().contains("isn't UTF-8"), "{refused}");
    }

    fn fixture(format: &str) -> Scratch {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mdkg-git-refs-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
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
        std::fs::write(dir.join("a.md"), "a\n").unwrap();
        std::fs::write(dir.join("sub/b.md"), "b\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        git(&dir, &["tag", "-a", "-m", "t", "v1"]);
        // A tag sharing a branch's short name.
        git(&dir, &["branch", "twin"]);
        git(&dir, &["tag", "twin"]);
        std::fs::write(
            dir.join(".git/refs/heads/broken"),
            format!(
                "{}\n",
                "0".repeat(git(&dir, &["rev-parse", "HEAD"]).len() - 1) + "1"
            ),
        )
        .unwrap();
        Scratch(dir)
    }

    fn trusted<T>(f: impl FnOnce() -> T) -> T {
        crate::with_worktree_trust(&crate::WorktreeTrust::default(), f)
    }

    /// A folder's tree id and its files read in-process, as git answers,
    /// and as the git fallback reads them.
    #[test]
    fn reads_a_folder_s_files_as_git_does() {
        for format in ["sha1", "sha256"] {
            let s = fixture(format);
            let dir = s.0.as_path();
            std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
            std::fs::write(dir.join("sub/deep/run.sh"), "#!/bin/sh\n").unwrap();
            git(
                dir,
                &["update-index", "--add", "--chmod=+x", "sub/deep/run.sh"],
            );
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink("b.md", dir.join("sub/to-b")).unwrap();
                git(dir, &["add", "sub/to-b"]);
            }
            git(dir, &["commit", "-q", "-m", "two"]);
            trusted(|| {
                crate::checked_worktree(dir).unwrap();
                let want = git(dir, &["rev-parse", "HEAD:sub"]);
                let id = subtree(dir, "HEAD", "sub").unwrap();
                assert_eq!(id.as_deref(), Some(want.as_str()), "{format}");
                assert_eq!(subtree(dir, "HEAD", "a.md").unwrap(), None);
                assert_eq!(subtree(dir, "HEAD", "nope").unwrap(), None);
                let files = tree_files(dir, &want).unwrap();
                let mut expected = vec![
                    ("b.md", FileKind::File, &b"b\n"[..]),
                    ("deep/run.sh", FileKind::Executable, &b"#!/bin/sh\n"[..]),
                ];
                if cfg!(unix) {
                    expected.push(("to-b", FileKind::Link, &b"b.md"[..]));
                }
                let got: Vec<_> = files
                    .iter()
                    .map(|f| (f.path.as_str(), f.kind, f.data.as_slice()))
                    .collect();
                assert_eq!(got, expected, "{format}");
                assert_eq!(tree_files_git(dir, &want).unwrap(), files, "{format}");
            });
        }
    }

    #[test]
    fn answers_as_git_does_without_starting_it() {
        for format in ["sha1", "sha256"] {
            answers_as_git_does_in(format);
        }
    }

    fn answers_as_git_does_in(format: &str) {
        let s = fixture(format);
        let dir = s.0.as_path();
        trusted(|| {
            crate::checked_worktree(dir).unwrap();
            let specs = [
                "HEAD",
                "HEAD^{commit}",
                "HEAD^{tree}",
                "main",
                "refs/heads/main",
                "v1",
                "v1^{commit}",
                "refs/tags/v1",
                "twin",
                "broken",
                "broken^{commit}",
                "nothing",
                "nothing^{commit}",
            ];
            let expected: Vec<Option<String>> = specs
                .iter()
                .map(|spec| {
                    let out = git(dir, &["rev-parse", "--verify", "--quiet", spec]);
                    (!out.is_empty()).then_some(out)
                })
                .collect();
            let before = (crate::children::spawned_here(), crate::git_runs());
            for (spec, want) in specs.iter().zip(&expected) {
                assert_eq!(&rev_verify(dir, spec).unwrap(), want, "{format} {spec}");
            }
            // A full object id of the repository's own hash.
            let head = expected[0].clone().unwrap();
            assert_eq!(rev_verify(dir, &head).unwrap().as_ref(), Some(&head));
            let commit = format!("{head}^{{commit}}");
            assert_eq!(rev_verify(dir, &commit).unwrap().as_ref(), Some(&head));
            assert_eq!(
                symbolic_ref(dir, "HEAD").unwrap().as_deref(),
                Some("refs/heads/main")
            );
            assert_eq!(symbolic_ref(dir, "refs/heads/main").unwrap(), None);
            assert!(ref_exists(dir, "refs/heads/main").unwrap());
            assert!(!ref_exists(dir, "refs/heads/mai").unwrap());
            for (path, kind) in [
                ("a.md", Some("blob")),
                ("sub", Some("tree")),
                ("sub/b.md", Some("blob")),
                ("none.md", None),
            ] {
                assert_eq!(
                    tree_entry_kind(dir, &head, path).unwrap().as_deref(),
                    kind,
                    "{path}"
                );
            }
            assert_eq!(head_of(dir), (head.clone(), "main".to_owned()));
            assert_eq!(
                (crate::children::spawned_here(), crate::git_runs()),
                before,
                "nothing started"
            );
            // A branch whose short name a tag shares, and a detached HEAD.
            git(dir, &["checkout", "-q", "twin"]);
            crate::fresh_reads();
            crate::checked_worktree(dir).unwrap();
            assert_eq!(
                head_of(dir).1,
                git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
            );
            git(dir, &["checkout", "-q", "--detach"]);
            assert_eq!(head_of(dir).1, "HEAD");
        });
    }

    #[test]
    fn a_fifo_where_a_read_looks_is_refused_without_blocking() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        let fifo = |path: &Path| {
            assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
        };
        trusted(|| {
            fifo(&dir.join(".git/refs/heads/stuck"));
            crate::fresh_reads();
            crate::checked_worktree(dir).unwrap();
            let refused = rev_verify(dir, "stuck").unwrap_err();
            assert!(
                refused.to_string().contains("isn't a regular file"),
                "{refused}"
            );
            std::fs::remove_file(dir.join(".git/refs/heads/stuck")).unwrap();
            std::fs::create_dir_all(dir.join(".git/objects/info")).unwrap();
            fifo(&dir.join(".git/objects/info/alternates"));
            crate::fresh_reads();
            crate::checked_worktree(dir).unwrap();
            let refused = crate::ObjectReader::open(dir).unwrap_err();
            assert!(
                refused.to_string().contains("isn't a regular file"),
                "{refused}"
            );
            assert!(rev_verify(dir, "HEAD").is_err());
        });
    }

    #[test]
    fn a_fifo_a_symbolic_ref_leads_to_is_refused_without_blocking() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        let refused = |e: io::Error| {
            assert!(e.to_string().contains("isn't a regular file"), "{e}");
        };
        trusted(|| {
            crate::fresh_reads();
            crate::checked_worktree(dir).unwrap();
            let mut reader = crate::ObjectReader::open(dir).unwrap();
            assert!(
                Command::new("mkfifo")
                    .arg(dir.join(".git/refs/heads/stuck"))
                    .status()
                    .unwrap()
                    .success()
            );
            // One hop: a ref naming the FIFO.
            std::fs::write(dir.join(".git/refs/heads/alias"), "ref: refs/heads/stuck\n").unwrap();
            refused(rev_verify(dir, "alias").unwrap_err());
            refused(rev_verify(dir, "alias^{commit}").unwrap_err());
            // HEAD naming the FIFO: what `head` and `HEAD:<path>` follow.
            // Written by hand: `git symbolic-ref` would open the FIFO.
            std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/stuck\n").unwrap();
            refused(rev_verify(dir, "HEAD^{commit}").unwrap_err());
            refused(head(dir).unwrap_err());
            refused(reader.info("HEAD:a.md").unwrap_err());
            refused(reader.info("HEAD^{tree}").unwrap_err());
        });
    }

    #[test]
    fn migrate_ref_helpers_cas_no_deref_and_symbolic_head() {
        let s = fixture("sha1");
        let dir = s.0.as_path();
        let common = std::fs::canonicalize(dir.join(".git")).unwrap();
        let main_oid = rev_verify(dir, "refs/heads/main").unwrap().unwrap();

        // ref_direct_oid reads direct refs, returns None for missing, refuses symbolic refs.
        assert_eq!(
            ref_direct_oid(&common, "refs/heads/main")
                .unwrap()
                .as_deref(),
            Some(main_oid.as_str())
        );
        assert_eq!(ref_direct_oid(&common, "refs/heads/missing").unwrap(), None);
        std::fs::write(common.join("refs/heads/sym"), "ref: refs/heads/main\n").unwrap();
        assert!(ref_direct_oid(&common, "refs/heads/sym").is_err());

        // update_ref_no_deref refuses symbolic refs, creates with None CAS, deletes with Some CAS.
        assert!(
            update_ref_no_deref(&common, "refs/heads/sym", None, Some(&main_oid), None).is_err()
        );
        update_ref_no_deref(
            &common,
            "refs/heads/mdkg-sync",
            Some(&main_oid),
            None,
            Some("create"),
        )
        .unwrap();
        assert_eq!(
            ref_direct_oid(&common, "refs/heads/mdkg-sync")
                .unwrap()
                .as_deref(),
            Some(main_oid.as_str())
        );
        // Creating again with None CAS fails.
        assert!(
            update_ref_no_deref(&common, "refs/heads/mdkg-sync", Some(&main_oid), None, None)
                .is_err()
        );

        // list_refs_with_prefix lists matching refs.
        update_ref_no_deref(&common, "refs/mdkg/pending/p1", Some(&main_oid), None, None).unwrap();
        let listed = list_refs_with_prefix(&common, "refs/mdkg/pending/").unwrap();
        assert_eq!(
            listed,
            vec![("refs/mdkg/pending/p1".to_owned(), main_oid.clone())]
        );

        // Delete with wrong CAS fails; right CAS succeeds.
        assert!(
            update_ref_no_deref(
                &common,
                "refs/heads/mdkg-sync",
                None,
                Some(&"1".repeat(40)),
                None
            )
            .is_err()
        );
        update_ref_no_deref(
            &common,
            "refs/heads/mdkg-sync",
            None,
            Some(&main_oid),
            Some("delete"),
        )
        .unwrap();
        assert_eq!(
            ref_direct_oid(&common, "refs/heads/mdkg-sync").unwrap(),
            None
        );

        // set_symbolic_ref_cas enforces expected old target and is idempotent on replay.
        assert!(
            set_symbolic_ref_cas(&common, "HEAD", "refs/heads/other", "refs/heads/mdkg-sync")
                .is_err()
        );
        set_symbolic_ref_cas(&common, "HEAD", "refs/heads/main", "refs/heads/mdkg-sync").unwrap();
        // Idempotent replay succeeds.
        set_symbolic_ref_cas(&common, "HEAD", "refs/heads/main", "refs/heads/mdkg-sync").unwrap();
        assert_eq!(
            std::fs::read_to_string(common.join("HEAD")).unwrap().trim(),
            "ref: refs/heads/mdkg-sync"
        );

        // F9: ref_name_conflicts detects loose & packed ancestor/descendant D/F conflicts.
        assert!(!ref_name_conflicts(&common, "refs/heads/free-branch").unwrap());
        assert!(ref_name_conflicts(&common, "refs/heads/main/sub").unwrap());
        update_ref_no_deref(&common, "refs/heads/ns/topic", Some(&main_oid), None, None).unwrap();
        assert!(ref_name_conflicts(&common, "refs/heads/ns").unwrap());
        assert!(
            Command::new("git")
                .current_dir(dir)
                .args(["pack-refs", "--all"])
                .status()
                .unwrap()
                .success()
        );
        assert!(ref_name_conflicts(&common, "refs/heads/ns").unwrap());
        assert!(ref_name_conflicts(&common, "refs/heads/ns/topic/child").unwrap());

        // F11: set_symbolic_ref_cas refuses reftable directories cleanly.
        let rt_dir = dir.join(".git/fake-reftable-wt");
        std::fs::create_dir_all(rt_dir.join("reftable")).unwrap();
        std::fs::write(rt_dir.join("HEAD"), "ref: refs/heads/.invalid\n").unwrap();
        let err = set_symbolic_ref_cas(
            &rt_dir,
            "HEAD",
            "refs/heads/mdkg-graph",
            "refs/heads/mdkg-sync",
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);

        // F7: set_batch_cas atomically verifies & updates all keys under one lock,
        // and leaves the file untouched if any key diverged.
        let cfg = common.join("config");
        crate::config::set(&cfg, "mdkg.graph.ref", "refs/heads/old").unwrap();
        crate::config::set(&cfg, "mdkg.graph.id1.ref", "refs/heads/old").unwrap();
        let before = std::fs::read(&cfg).unwrap();
        let diverged = crate::config::set_batch_cas(
            &cfg,
            &[
                crate::config::ConfigUpdate {
                    key: "mdkg.graph.ref",
                    expected_old: Some("refs/heads/old"),
                    new: "refs/heads/new",
                },
                crate::config::ConfigUpdate {
                    key: "mdkg.graph.id1.ref",
                    expected_old: Some("refs/heads/WRONG"),
                    new: "refs/heads/new",
                },
            ],
        );
        assert!(matches!(
            diverged,
            Err(crate::config::WriteError::Diverged { .. })
        ));
        assert_eq!(std::fs::read(&cfg).unwrap(), before);
        let ok = crate::config::set_batch_cas(
            &cfg,
            &[
                crate::config::ConfigUpdate {
                    key: "mdkg.graph.ref",
                    expected_old: Some("refs/heads/old"),
                    new: "refs/heads/new",
                },
                crate::config::ConfigUpdate {
                    key: "mdkg.graph.id1.ref",
                    expected_old: Some("refs/heads/old"),
                    new: "refs/heads/new",
                },
            ],
        )
        .unwrap();
        assert!(ok);
        // Replay is idempotent and returns false (already at target).
        let replay = crate::config::set_batch_cas(
            &cfg,
            &[
                crate::config::ConfigUpdate {
                    key: "mdkg.graph.ref",
                    expected_old: Some("refs/heads/old"),
                    new: "refs/heads/new",
                },
                crate::config::ConfigUpdate {
                    key: "mdkg.graph.id1.ref",
                    expected_old: Some("refs/heads/old"),
                    new: "refs/heads/new",
                },
            ],
        )
        .unwrap();
        assert!(!replay);
    }

    fn head_of(dir: &Path) -> (String, String) {
        head(dir).unwrap()
    }
}
