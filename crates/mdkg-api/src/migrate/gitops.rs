//! The git plumbing a migration uses, all through the hardened runner
//! (`mdkg_coord_sqlite::git::command`): no hooks, filters or attributes.
//!
//! The migration commit is built from objects alone (blobs, `mktree`,
//! `commit-tree`), so building it touches neither the index nor the
//! worktree; only `update-ref` makes it visible.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use crate::doctor::migration::run;
use mdkg_coord_sqlite::git;

fn failure(what: &str, out: &std::process::Output) -> io::Error {
    io::Error::other(format!(
        "git {what} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

fn line(bytes: Vec<u8>) -> io::Result<String> {
    String::from_utf8(bytes)
        .map(|s| s.trim().to_string())
        .map_err(|_| io::Error::other("git printed something that isn't UTF-8"))
}

/// The commit HEAD names.
pub fn head(dir: &Path) -> io::Result<String> {
    line(run(dir, &["rev-parse", "--verify", "HEAD^{commit}"], None)?)
}

/// Whether the repository honors Unix executable file mode bits
/// (`core.fileMode`, defaulting to `true` when unset). Read in-process from
/// the repository's own config without spawning `git`.
pub fn file_mode(dir: &Path) -> io::Result<bool> {
    let common = git::common_dir(dir)?;
    let entries = mdkg_git::config::own_entries(&common)?;
    let last = entries
        .iter()
        .rev()
        .find(|(k, _)| k == "core.filemode")
        .map(|(_, v)| v.as_deref());
    Ok(match last {
        None | Some(None) => true,
        Some(Some(raw)) => !matches!(
            String::from_utf8_lossy(raw)
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "false" | "no" | "off" | "0" | ""
        ),
    })
}

/// Whether the worktree has any change git can see: staged, unstaged or
/// untracked. Ignored files don't count, nor do submodules at other
/// commits: the migration never touches either.
pub fn dirty(dir: &Path) -> io::Result<Vec<String>> {
    dirty_under(dir, None)
}

/// [`dirty`], for the paths under `prefix` only (relative to the top).
pub fn dirty_under(dir: &Path, prefix: Option<&str>) -> io::Result<Vec<String>> {
    let mut args = vec![
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--no-renames",
        "--ignore-submodules=all",
    ];
    let spec = prefix.map(|p| format!(":(top,literal){p}"));
    if let Some(spec) = &spec {
        args.extend(["--", spec.as_str()]);
    }
    let out = run(dir, &args, None)?;
    Ok(out
        .split(|b| *b == 0)
        .filter(|e| e.len() > 3)
        .map(|e| String::from_utf8_lossy(&e[3..]).into_owned())
        .collect())
}

/// Which of `paths` (relative to the top) the ignore rules match, judged
/// from the patterns alone, never from git's index.
pub fn ignored(dir: &Path, paths: &[String]) -> io::Result<BTreeSet<String>> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut input = paths.join("\0");
    input.push('\0');
    let out = git::command(dir)
        .args(["check-ignore", "--no-index", "-z", "--stdin"])
        .run(Some(input.as_bytes()))?;
    // 1: nothing is ignored.
    if !(out.status.success() || out.status.code() == Some(1)) {
        return Err(failure("check-ignore", &out));
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .map(|e| String::from_utf8_lossy(e).into_owned())
        .collect())
}

/// The oldest root commit reachable from HEAD, with its commit time in
/// milliseconds: the repository's identity for minting a graph id.
pub fn root_commit(dir: &Path) -> io::Result<(String, u64)> {
    let out = line(run(
        dir,
        &["log", "--max-parents=0", "--format=%ct %H", "HEAD"],
        None,
    )?)?;
    let mut roots: Vec<(u64, String)> = out
        .lines()
        .filter_map(|l| {
            let (t, h) = l.split_once(' ')?;
            Some((t.parse().ok()?, h.to_string()))
        })
        .collect();
    roots.sort();
    let (secs, sha) = roots
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::other("HEAD has no root commit"))?;
    Ok((sha, secs * 1000))
}

/// Every tracked path, relative to the repository's top, and apart from
/// them, lossily decoded for messages, the paths that aren't UTF-8 (which
/// the migration can't name in text, so the caller refuses those it must
/// read).
pub fn tracked(dir: &Path) -> io::Result<(Vec<String>, Vec<String>)> {
    let out = run(dir, &["ls-files", "-z", "--full-name"], None)?;
    let (mut paths, mut undecodable) = (Vec::new(), Vec::new());
    for e in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        match std::str::from_utf8(e) {
            Ok(path) => paths.push(path.to_string()),
            Err(_) => undecodable.push(String::from_utf8_lossy(e).into_owned()),
        }
    }
    Ok((paths, undecodable))
}

/// One entry of a tree listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub mode: String,
    pub kind: String,
    pub oid: String,
}

/// Every entry of `commit`'s tree, recursively, trees included, by path.
pub fn ls_tree(dir: &Path, commit: &str) -> io::Result<BTreeMap<String, Entry>> {
    let out = run(
        dir,
        &["ls-tree", "-r", "-t", "-z", "--full-tree", commit],
        None,
    )?;
    parse_ls_tree(&out)
}

/// Returns true iff `oid` is a canonical full lowercase hex Git object ID
/// (40 hex digits for SHA-1 or 64 hex digits for SHA-256), never a ref name.
pub fn is_full_hex_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64)
        && oid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Every entry (blobs, symlinks, gitlinks, and trees including empty
/// subtrees) of `commit`'s tree, keyed by exact raw path bytes, rejecting
/// duplicate path entries.
pub fn ls_tree_raw(dir: &Path, commit: &str) -> io::Result<BTreeMap<Vec<u8>, Entry>> {
    let out = run(
        dir,
        &["ls-tree", "-r", "-t", "-z", "--full-tree", commit],
        None,
    )?;
    parse_ls_tree_raw(&out)
}

fn parse_ls_tree_raw(out: &[u8]) -> io::Result<BTreeMap<Vec<u8>, Entry>> {
    let mut entries = BTreeMap::new();
    for e in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let tab = e
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(|| io::Error::other("unexpected ls-tree output"))?;
        let meta = std::str::from_utf8(&e[..tab])
            .map_err(|_| io::Error::other("unexpected non-UTF-8 ls-tree metadata"))?;
        let path = e[tab + 1..].to_vec();
        let mut parts = meta.split(' ');
        let (Some(mode), Some(kind), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(io::Error::other("unexpected ls-tree output"));
        };
        if parts.next().is_some() {
            return Err(io::Error::other("unexpected ls-tree output"));
        }
        if entries
            .insert(
                path,
                Entry {
                    mode: mode.into(),
                    kind: kind.into(),
                    oid: oid.into(),
                },
            )
            .is_some()
        {
            return Err(io::Error::other("duplicate path in ls-tree output"));
        }
    }
    Ok(entries)
}

/// The resolved commit id and parent commit ids of `commit`, in order.
pub fn parents_of(dir: &Path, commit: &str) -> io::Result<(String, Vec<String>)> {
    let out = run(dir, &["rev-list", "--no-walk", "--parents", commit], None)?;
    let text = String::from_utf8(out)
        .map_err(|_| io::Error::other("git printed something that isn't UTF-8"))?;
    let mut lines = text.lines().filter(|l| !l.is_empty());
    let first = lines
        .next()
        .ok_or_else(|| io::Error::other("unexpected rev-list output"))?;
    if lines.next().is_some() {
        return Err(io::Error::other("unexpected multi-line rev-list output"));
    }
    let mut parts = first.split_whitespace();
    let self_oid = parts
        .next()
        .ok_or_else(|| io::Error::other("unexpected rev-list output"))?
        .to_string();
    Ok((self_oid, parts.map(str::to_string).collect()))
}

/// The files under `folders` (paths from the repository's top, taken
/// literally) in `commit`, recursively: what [`ls_tree`] lists there, without
/// reading the rest of the tree.
pub fn ls_tree_under(
    dir: &Path,
    commit: &str,
    folders: &[String],
) -> io::Result<BTreeMap<String, Entry>> {
    let mut args = vec![
        "--literal-pathspecs",
        "ls-tree",
        "-r",
        "-z",
        "--full-tree",
        commit,
        "--",
    ];
    args.extend(folders.iter().map(String::as_str));
    parse_ls_tree(&run(dir, &args, None)?)
}

fn parse_ls_tree(out: &[u8]) -> io::Result<BTreeMap<String, Entry>> {
    let mut entries = BTreeMap::new();
    for e in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let text = String::from_utf8_lossy(e);
        let (meta, path) = text
            .split_once('\t')
            .ok_or_else(|| io::Error::other("unexpected ls-tree output"))?;
        let mut parts = meta.split(' ');
        let (Some(mode), Some(kind), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(io::Error::other("unexpected ls-tree output"));
        };
        entries.insert(
            path.to_string(),
            Entry {
                mode: mode.into(),
                kind: kind.into(),
                oid: oid.into(),
            },
        );
    }
    Ok(entries)
}

/// Every local branch's tip commit, by ref name.
pub fn branch_tips(dir: &Path) -> io::Result<Vec<(String, String)>> {
    let out = run(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
        None,
    )?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| {
            let (name, sha) = l.rsplit_once(' ')?;
            Some((name.to_string(), sha.to_string()))
        })
        .collect())
}

/// The branches, local and remote-tracking, that have `commit` in their
/// history, but for the one HEAD is on (none when it's detached), by ref
/// name, sorted. A symbolic ref (a remote's `HEAD`) is skipped: the branch
/// it names is listed itself. Output that isn't UTF-8 is an error.
pub fn other_branches_with(dir: &Path, commit: &str) -> io::Result<Vec<String>> {
    // In-process; `None` on a detached HEAD.
    let current = mdkg_git::symbolic_ref(dir, "HEAD")?;
    let out = run(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(symref)",
            "--contains",
            commit,
            "refs/heads",
            "refs/remotes",
        ],
        None,
    )?;
    let text = String::from_utf8(out).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "git for-each-ref printed a ref name that isn't UTF-8",
        )
    })?;
    let mut names = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (name, symref) = line.split_once('\0').ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "unexpected for-each-ref output")
        })?;
        if symref.is_empty() && current.as_deref() != Some(name) {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// The contents of `oids` (blobs), in order, read in one `cat-file` run.
pub fn read_blobs(dir: &Path, oids: &[String]) -> io::Result<Vec<Vec<u8>>> {
    if oids.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = oids.join("\n");
    input.push('\n');
    let out = run(dir, &["cat-file", "--batch"], Some(input.as_bytes()))?;
    let mut blobs = Vec::with_capacity(oids.len());
    let mut rest = out.as_slice();
    for _ in oids {
        let nl = rest
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(|| io::Error::other("cat-file output ended early"))?;
        let header = String::from_utf8_lossy(&rest[..nl]).into_owned();
        rest = &rest[nl + 1..];
        let size: usize = header
            .rsplit(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .filter(|_| !header.ends_with(" missing"))
            .ok_or_else(|| io::Error::other(format!("cat-file: {header}")))?;
        if rest.len() < size + 1 {
            return Err(io::Error::other("cat-file output ended early"));
        }
        blobs.push(rest[..size].to_vec());
        rest = &rest[size + 1..];
    }
    Ok(blobs)
}

/// Maximum blob size read during rollback verification when `plan.json`'s
/// `contents` table was damaged and an exact expected length isn't available.
const MAX_ROLLBACK_VERIFY_BLOB_BYTES: usize = 64 * 1024 * 1024;

/// Verifies each blob's exact object type (`blob`) and byte size with
/// `git cat-file --batch-check` before reading any blob payload bytes, then
/// reads and returns the blobs in order. When `want_size` is `Some(n)`, fails
/// closed unless the blob is exactly `n` bytes; when `None` (rollback with
/// damaged stored `contents`), enforces `size <= MAX_ROLLBACK_VERIFY_BLOB_BYTES`.
pub fn read_blobs_checked(
    dir: &Path,
    expected: &[(String, Option<usize>)],
) -> io::Result<Vec<Vec<u8>>> {
    if expected.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = String::new();
    for (oid, _) in expected {
        input.push_str(oid);
        input.push('\n');
    }
    let check = run(
        dir,
        &["cat-file", "--batch-check=%(objecttype) %(objectsize)"],
        Some(input.as_bytes()),
    )?;
    let text = String::from_utf8(check)
        .map_err(|_| io::Error::other("git cat-file --batch-check printed non-UTF-8"))?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() != expected.len() {
        return Err(io::Error::other(
            "cat-file --batch-check returned unexpected line count",
        ));
    }
    let mut checked_sizes = Vec::with_capacity(expected.len());
    for (line, (oid, want_size)) in lines.iter().zip(expected) {
        if line.ends_with(" missing") {
            return Err(io::Error::other(format!("git object {oid} is missing")));
        }
        let Some((kind, size_str)) = line.split_once(' ') else {
            return Err(io::Error::other(format!("cat-file: {oid} {line}")));
        };
        let size: usize = size_str
            .parse()
            .map_err(|_| io::Error::other(format!("cat-file: {oid} {line}")))?;
        if kind != "blob" {
            return Err(io::Error::other(format!(
                "git object {oid} is {kind}, expected blob"
            )));
        }
        match want_size {
            Some(want) if size != *want => {
                return Err(io::Error::other(format!(
                    "git blob {oid} has size {size}, expected {want}"
                )));
            }
            None if size > MAX_ROLLBACK_VERIFY_BLOB_BYTES => {
                return Err(io::Error::other(format!(
                    "git blob {oid} has size {size}, exceeding limit {MAX_ROLLBACK_VERIFY_BLOB_BYTES}"
                )));
            }
            _ => {}
        }
        checked_sizes.push(size);
    }
    let oids: Vec<String> = expected.iter().map(|(oid, _)| oid.clone()).collect();
    let blobs = read_blobs(dir, &oids)?;
    for ((blob, (oid, _)), want_size) in blobs.iter().zip(expected).zip(checked_sizes) {
        if blob.len() != want_size {
            return Err(io::Error::other(format!(
                "git blob {oid} read {} bytes, expected {want_size}",
                blob.len()
            )));
        }
    }
    Ok(blobs)
}

/// Writes one blob and returns its id.
pub fn write_blob(dir: &Path, content: &[u8]) -> io::Result<String> {
    line(run(
        dir,
        &["hash-object", "-w", "--no-filters", "--stdin"],
        Some(content),
    )?)
}

/// The blob ids of files on disk, as `hash-object` computes them (not
/// written), in order.
pub fn hash_paths(dir: &Path, paths: &[String]) -> io::Result<Vec<String>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = paths.join("\n");
    input.push('\n');
    let out = run(
        dir,
        &["hash-object", "--no-filters", "--stdin-paths"],
        Some(input.as_bytes()),
    )?;
    let oids: Vec<String> = String::from_utf8_lossy(&out)
        .lines()
        .map(str::to_string)
        .collect();
    if oids.len() != paths.len() {
        return Err(io::Error::other(
            "hash-object printed the wrong number of ids",
        ));
    }
    Ok(oids)
}

/// A file's new state in the commit: its content, or deleted.
pub enum Edit<'a> {
    Write(&'a [u8]),
    Delete,
}

/// Builds the tree of `base` with `edits` applied, and returns its id.
/// Only the folders on an edited path are rebuilt; every other entry,
/// submodules included, keeps its object.
pub fn edited_tree(dir: &Path, base: &str, edits: &[(String, Edit<'_>)]) -> io::Result<String> {
    let mut entries = ls_tree(dir, base)?;
    let mut dirty_dirs: BTreeSet<String> = BTreeSet::new();
    dirty_dirs.insert(String::new());
    for (path, edit) in edits {
        let mut parent = path.as_str();
        while let Some((p, _)) = parent.rsplit_once('/') {
            dirty_dirs.insert(p.to_string());
            parent = p;
        }
        match edit {
            Edit::Write(content) => {
                let oid = write_blob(dir, content)?;
                let mode = entries
                    .get(path)
                    .filter(|e| e.kind == "blob")
                    .map_or("100644".to_string(), |e| e.mode.clone());
                entries.insert(
                    path.clone(),
                    Entry {
                        mode,
                        kind: "blob".into(),
                        oid,
                    },
                );
                // Folders a new file lands in exist from here on.
                let mut parent = path.as_str();
                while let Some((p, _)) = parent.rsplit_once('/') {
                    entries.entry(p.to_string()).or_insert(Entry {
                        mode: "040000".into(),
                        kind: "tree".into(),
                        oid: String::new(),
                    });
                    parent = p;
                }
            }
            Edit::Delete => {
                entries.remove(path);
            }
        }
    }
    // Deepest folders first, so each parent sees its children's new ids.
    let mut order: Vec<String> = dirty_dirs.into_iter().collect();
    order.sort_by_key(|d| {
        std::cmp::Reverse(if d.is_empty() {
            0
        } else {
            d.matches('/').count() + 1
        })
    });
    let mut root = String::new();
    for d in order {
        let prefix = if d.is_empty() {
            String::new()
        } else {
            format!("{d}/")
        };
        let mut listing = Vec::new();
        for (path, e) in entries.range(prefix.clone()..) {
            let Some(name) = path.strip_prefix(&prefix) else {
                break;
            };
            if name.is_empty() || name.contains('/') {
                continue;
            }
            listing
                .extend_from_slice(format!("{} {} {}\t{name}", e.mode, e.kind, e.oid).as_bytes());
            listing.push(0);
        }
        if d.is_empty() {
            root = line(run(dir, &["mktree", "-z"], Some(&listing))?)?;
            continue;
        }
        let oid = if listing.is_empty() {
            None
        } else {
            Some(line(run(dir, &["mktree", "-z"], Some(&listing))?)?)
        };
        match oid {
            Some(oid) => {
                entries.insert(
                    d.clone(),
                    Entry {
                        mode: "040000".into(),
                        kind: "tree".into(),
                        oid,
                    },
                );
            }
            // A folder left empty disappears, as git keeps no empty trees.
            None => {
                entries.remove(&d);
            }
        }
    }
    Ok(root)
}

/// Creates a commit of `tree` on `parent`, with the repository's identity.
pub fn commit_tree(dir: &Path, tree: &str, parent: &str, message: &str) -> io::Result<String> {
    line(run(
        dir,
        &[
            "commit-tree",
            "--no-gpg-sign",
            tree,
            "-p",
            parent,
            "-F",
            "-",
        ],
        Some(message.as_bytes()),
    )?)
}

/// The tree git's index holds, written as an object.
pub fn index_tree(dir: &Path) -> io::Result<String> {
    line(run(dir, &["write-tree"], None)?)
}

/// The tree a commit names.
pub fn tree_of(dir: &Path, commit: &str) -> io::Result<String> {
    line(run(
        dir,
        &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
        None,
    )?)
}

/// Moves HEAD (or the branch it names) from `old` to `new`, only if it
/// still names `old`.
pub fn move_head(dir: &Path, new: &str, old: &str, reason: &str) -> io::Result<()> {
    run(dir, &["update-ref", "-m", reason, "HEAD", new, old], None).map(|_| ())
}

/// Whether git's index has unmerged entries (conflict stages).
pub fn unmerged(dir: &Path) -> io::Result<bool> {
    Ok(!run(dir, &["ls-files", "-u", "-z"], None)?.is_empty())
}

/// Moves the index from `from`'s tree to `to`'s (the worktree's files
/// already match `to`), then refreshes its stat data. An index-only
/// two-tree merge (`read-tree -m -i <from> <to>`): git holds its own index
/// lock throughout, the entries that differ between the trees take `to`'s,
/// and every other entry is carried forward as it is, so someone else's
/// staged change (a submodule pointer), staged before or while this runs,
/// is kept. An unmerged index (a conflicted `git apply --3way`) is refused,
/// its conflict stages untouched. `-i` skips the check against the
/// worktree, whose files the swap already changed.
pub fn reset_index(dir: &Path, from: &str, to: &str) -> io::Result<()> {
    run(dir, &["read-tree", "-m", "-i", from, to], None)?;
    // A refresh that finds changes exits 1; the files are checked after.
    git::command(dir)
        .args(["update-index", "-q", "--refresh"])
        .run(None)?;
    Ok(())
}

/// Creates `refs/tags/<name>` at `commit` if no such tag exists. Returns
/// whether the tag now names `commit`.
pub fn tag(dir: &Path, name: &str, commit: &str) -> io::Result<bool> {
    let refname = format!("refs/tags/{name}");
    // `rev-parse --verify --quiet`, read in-process.
    if let Some(tagged) = mdkg_git::rev_verify(dir, &format!("{refname}^{{commit}}"))? {
        return Ok(tagged == commit);
    }
    // Zero old value: create only.
    let zero = "0".repeat(commit.len());
    run(dir, &["update-ref", &refname, commit, &zero], None)?;
    Ok(true)
}

/// Quotes a path label using Git's C-style quoting when it contains spaces,
/// quotes, backslashes, control characters, or non-ASCII bytes.
fn git_quote(path: &str) -> String {
    let needs_quote = path
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b >= 0x80 || b == b'"' || b == b'\\' || b == b' ');
    if !needs_quote {
        return path.to_string();
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for b in path.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x07 => out.push_str("\\a"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x0b => out.push_str("\\v"),
            b if b < 0x20 || b == 0x7f || b >= 0x80 => {
                out.push_str(&format!("\\{:03o}", b));
            }
            b => out.push(b as char),
        }
    }
    out.push('"');
    out
}

/// A unified diff of `old` to `new` content for `path`, as git writes it,
/// without writing loose objects into the repository's `.git/objects`.
pub fn diff(dir: &Path, path: &str, old: &[u8], new: &[u8]) -> io::Result<String> {
    if old == new {
        return Ok(String::new());
    }
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir_path = std::env::temp_dir().join(format!(
        "mdkg-migrate-diff-{}-{}",
        std::process::id(),
        mdkg_format::Uuid7::now()
    ));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(&dir_path)?;
    let _guard = TempDir(dir_path.clone());
    let a = dir_path.join("old");
    let b = dir_path.join("new");
    std::fs::write(&a, old)?;
    std::fs::write(&b, new)?;
    let scratch_str = dir_path
        .to_str()
        .ok_or_else(|| io::Error::other("temporary diff path is not UTF-8"))?;
    // Keep `dir` as the hardened checkout context (empty attr-source + hooks off),
    // then switch cwd via `-C <scratch>` with CRLF conversion and attribute
    // lookup disabled so repo `.gitattributes` and user `core.autocrlf` /
    // `core.safecrlf` never strip CRLF bytes or inject stderr warnings.
    let out = run(
        dir,
        &[
            "-C",
            scratch_str,
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.attributesFile=/dev/null",
            "diff",
            "--no-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            "old",
            "new",
        ],
        None,
    )?;
    if out.is_empty() {
        return Err(io::Error::other(
            "git diff --no-index produced empty output for differing inputs",
        ));
    }
    let a_label = git_quote(&format!("a/{path}"));
    let b_label = git_quote(&format!("b/{path}"));
    let mut rewritten = Vec::with_capacity(out.len() + path.len() * 4);
    let mut in_header = true;
    for chunk in out.split_inclusive(|b| *b == b'\n') {
        if in_header {
            if chunk.starts_with(b"@@ ") {
                in_header = false;
                rewritten.extend_from_slice(chunk);
            } else if chunk.starts_with(b"diff --git ") {
                rewritten.extend_from_slice(format!("diff --git {a_label} {b_label}\n").as_bytes());
            } else if chunk.starts_with(b"--- ") {
                rewritten.extend_from_slice(format!("--- {a_label}\n").as_bytes());
            } else if chunk.starts_with(b"+++ ") {
                rewritten.extend_from_slice(format!("+++ {b_label}\n").as_bytes());
            } else {
                rewritten.extend_from_slice(chunk);
            }
        } else {
            rewritten.extend_from_slice(chunk);
        }
    }
    Ok(String::from_utf8_lossy(&rewritten).into_owned())
}

#[cfg(test)]
mod tests;
