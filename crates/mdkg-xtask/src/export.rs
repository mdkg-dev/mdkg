//! The public export's path rules, in process (this repository's export
//! policy lives here), and what they change in the tree export-public.sh
//! writes.
//!
//! [`shipped`] (`xtask export-paths`) reads a commit's
//! `scripts/export-public.policy` and tree from the object store (no git
//! starts, nothing in the working tree is read, a shallow clone is
//! enough) and lists what the public export ships: each tracked file or
//! link at or under a `[keep]` path, less each `[drop]` path, each `[drop]`
//! folder (an entry ending in `/`: the path itself and everything under
//! it), and each `[drop_cases]` case's `conformance/cases/<case>` and
//! `conformance/expected/<case>`. A `[drop]` entry without the `/` that
//! names a folder is refused, as is an export with nothing kept.
//! export-public.sh lists exactly these and archives only them, so it
//! removes nothing afterwards.
//!
//! [`project`] (`xtask export-project`) removes a baseline row only for a
//! regular file classified as a script at the source commit and excluded
//! by its policy. Missing paths and non-scripts remain for the guard to
//! report. It also removes dropped cases from `conformance/passing.txt`.
//!
//! Filesystem traversal (the hazard class): the only files read or written
//! are in the export folder the caller names, and that folder came from the
//! revision, which may hold links. The folder is opened without following a
//! link, `guard.toml` is read through the guard's own no-link reader, and
//! each file is opened one folder at a time with no link followed, as a
//! regular file with one link, then rewritten through the same descriptor,
//! so a link in the revision can't carry the write outside the export.

mod markdown;
pub mod scan;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::Path;

use mdkg_api::guard::{self, Check};
use mdkg_git::source::SourceRepo;
use rustix::fs::{CWD, FileType, Mode, OFlags};

/// The policy file, from the repository root.
pub const POLICY: &str = "scripts/export-public.policy";
/// The largest policy the exporter reads.
const MAX_POLICY: u64 = 65536;
/// The conformance suite's list of passing cases.
const PASSING: &str = "conformance/passing.txt";
/// The largest file the projection rewrites.
pub(crate) const MAX_REWRITE: u64 = 1 << 20;

/// `scripts/export-public.policy`: literal paths in three sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub keep: Vec<String>,
    pub drop: Vec<String>,
    pub drop_cases: Vec<String>,
}

impl Policy {
    /// Parses the policy as the exporter's reader (leak-scan.py's
    /// `parse_policy`) does: UTF-8 lines, `#` comments and blank lines
    /// skipped, each section once, every entry a literal relative path of
    /// `[A-Za-z0-9_.-]` names (a `[drop]` entry may end in `/`), and at
    /// least one `[keep]` path.
    pub fn parse(bytes: &[u8]) -> Result<Policy, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "export policy isn't UTF-8")?;
        let mut sections: [Option<Vec<String>>; 3] = [None, None, None];
        let mut current = None;
        for line in text.split('\n') {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(at) = ["[keep]", "[drop]", "[drop_cases]"]
                .iter()
                .position(|header| *header == line)
            {
                if sections[at].replace(Vec::new()).is_some() {
                    return Err("duplicate export policy section".into());
                }
                current = Some(at);
                continue;
            }
            let at = current
                .filter(|&at| literal(line, at == 1))
                .ok_or("export policy needs literal relative paths")?;
            sections[at]
                .get_or_insert_with(Vec::new)
                .push(line.to_owned());
        }
        match sections {
            [Some(keep), Some(drop), Some(drop_cases)] if !keep.is_empty() => Ok(Policy {
                keep,
                drop,
                drop_cases,
            }),
            _ => Err("export policy needs keep, drop and drop_cases sections".into()),
        }
    }

    /// What ships of `listed`, the tracked files and links at or under the
    /// `[keep]` paths.
    pub fn ships(&self, listed: BTreeSet<Vec<u8>>) -> Result<BTreeSet<Vec<u8>>, String> {
        if listed.is_empty() {
            return Err("no KEEP path matches the revision; refusing an empty export".into());
        }
        if let Some(d) = self
            .drop
            .iter()
            .find(|d| !d.ends_with('/') && listed.iter().any(|path| under(path, d.as_bytes())))
        {
            return Err(format!(
                "the [drop] entry {d} names a folder in the revision; write it as {d}/"
            ));
        }
        let folders: Vec<String> = self
            .drop
            .iter()
            .filter_map(|d| d.strip_suffix('/').map(str::to_owned))
            .chain(self.drop_cases.iter().flat_map(|case| {
                ["cases", "expected"].map(|kind| format!("conformance/{kind}/{case}"))
            }))
            .collect();
        Ok(listed
            .into_iter()
            .filter(|path| {
                !self.drop.iter().any(|d| path == d.as_bytes())
                    && !folders
                        .iter()
                        .any(|f| path == f.as_bytes() || under(path, f.as_bytes()))
            })
            .collect())
    }
}

/// `path` is strictly under the folder `folder`.
fn under(path: &[u8], folder: &[u8]) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.first() == Some(&b'/'))
}

/// `name(/name)*` of `[A-Za-z0-9_.-]`, with no `.` or `..` part and no
/// leading `-`; with `folder`, an optional trailing `/`.
fn literal(line: &str, folder: bool) -> bool {
    let body = match line.strip_suffix('/') {
        Some(body) if folder => body,
        _ => line,
    };
    !line.starts_with('-')
        && body.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        })
}

/// The export of a commit: its policy and the paths it ships.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Export {
    pub policy: Policy,
    pub shipped: BTreeSet<Vec<u8>>,
}

/// The export of `commit` (a full id) in the repository `repo` is in,
/// read from its object store with no git started.
pub fn shipped(repo: &Path, commit: &str) -> Result<Export, String> {
    mdkg_git::children::without_spawn(|| read(repo, commit))
        .map_err(|e| format!("{}: {e}", repo.display()))?
}

fn read(repo: &Path, commit: &str) -> Result<Export, String> {
    let source = SourceRepo::of_checkout(repo).map_err(|e| format!("the repository: {e}"))?;
    let policy = source
        .read_regular_file(commit, POLICY, MAX_POLICY)
        .map_err(|e| format!("{POLICY} at {commit}: {e}"))?
        .ok_or("revision has no regular export policy; use its matching exporter")?;
    let policy = Policy::parse(&policy)?;
    let mut listed = BTreeSet::new();
    for keep in &policy.keep {
        let blobs = mdkg_git::history::blobs_under(repo, commit, keep)
            .map_err(|e| format!("{keep} at {commit}: {e}"))?
            .ok_or_else(|| format!("{keep} at {commit} can't be listed in process"))?;
        listed.extend(blobs.into_iter().map(|blob| blob.path));
    }
    let shipped = policy.ships(listed)?;
    Ok(Export { policy, shipped })
}

/// `xtask export-paths`: the shipped paths of `commit`, each followed by
/// a NUL.
pub fn list(repo: &Path, commit: &str) -> Result<(), String> {
    let mut out = io::stdout().lock();
    for path in shipped(repo, commit)?.shipped {
        out.write_all(&path)
            .and_then(|()| out.write_all(b"\0"))
            .map_err(|e| format!("stdout: {e}"))?;
    }
    out.flush().map_err(|e| format!("stdout: {e}"))
}

const CI_SUBJECT: &str = "CI-like export of ";
const EXCLUSIONS: &str = "\n\nExcluded source scripts: ";

/// The wave hashes the export before --ci-env runs. Carry only the exact
/// excluded source rows in the fresh commit, outside the receipted tree.
/// A producer that already projected the rows needs no special input.
pub(crate) fn ci_message(
    root: &Path,
    head: &str,
    baseline: Option<&[u8]>,
) -> Result<String, String> {
    let mut message = format!("{CI_SUBJECT}{head}");
    if let Some(bytes) = baseline {
        let text = std::str::from_utf8(bytes).map_err(|_| "script baseline isn't UTF-8")?;
        let export = shipped(root, head)?;
        let (_, excluded) = source_projection(root, head, text, &export.shipped)?;
        if !excluded.is_empty() {
            message.push_str(EXCLUSIONS);
            message.push_str(&serde_json::to_string(&excluded).map_err(|e| e.to_string())?);
        }
    }
    message.push('\n');
    Ok(message)
}

/// Use only the outer run's explicit exclusions. Neither the export index
/// nor a dirty working tree decides which rows the source policy dropped.
pub(crate) fn check_tree(
    root: &Path,
    request: &guard::GuardRequest,
) -> Result<mdkg_api::Report<guard::GuardData>, String> {
    let ordinary = || guard::check_repository(root, request);
    if request.base.is_some() {
        return Ok(ordinary());
    }
    let repo = SourceRepo::confined(root).map_err(|e| format!("open the checkout: {e}"))?;
    let Some(head) = repo.head_commit().map_err(|e| format!("read HEAD: {e}"))? else {
        return Ok(ordinary());
    };
    let message = repo
        .commit_message(&head)
        .map_err(|e| format!("read {head}: {e}"))?;
    let Some((source, json)) = std::str::from_utf8(&message)
        .ok()
        .and_then(|m| m.strip_prefix(CI_SUBJECT))
        .and_then(|m| m.split_once(EXCLUSIONS))
    else {
        return Ok(ordinary());
    };
    if !matches!(source.len(), 40 | 64)
        || !source
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Ok(ordinary());
    }
    let commit = mdkg_git::children::without_spawn(|| mdkg_git::plumbing::commit_head(root, &head))
        .and_then(|r| r)
        .map_err(|e| format!("read export commit: {e}"))?;
    if !commit.is_some_and(|c| c.parents.is_empty()) {
        return Ok(ordinary());
    }
    for path in crate::leaks::EXPORT_TOOLS {
        if repo
            .read_regular_file(&head, path, crate::leaks::tree::MAX_FILE as u64)
            .map_err(|e| format!("read {path}: {e}"))?
            .is_some()
        {
            return Ok(ordinary());
        }
    }
    let excluded =
        serde_json::from_str(json).map_err(|e| format!("export script exclusions: {e}"))?;
    Ok(guard::check_export_repository(root, request, &excluded))
}

/// `xtask export-project`: rewrites, in the export of `commit` that `out`
/// holds, the `script-files` baseline and `conformance/passing.txt`.
pub fn project(repo: &Path, commit: &str, out: &Path) -> Result<(), String> {
    let root = open_folder(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let export = shipped(repo, commit)?;
    if let Some(baseline) = baseline_path(out)? {
        let dropped = rewrite(&root, &baseline, |text| {
            source_projection(repo, commit, text, &export.shipped)
                .map(|(text, rows)| (!rows.is_empty()).then_some((text, rows.len())))
        })?;
        println!(
            "export-project: {baseline}: removed {dropped} row(s) for excluded source scripts"
        );
    }
    if !export.policy.drop_cases.is_empty() {
        let dropped = rewrite(&root, PASSING, |text| {
            let (text, n) = drop_cases(text, &export.policy.drop_cases);
            Ok((n > 0).then_some((text, n)))
        })?;
        println!("export-project: {PASSING}: removed {dropped} line(s) of dropped cases");
    }
    Ok(())
}

/// The `script-files` baseline's path in the exported tree, from its
/// `guard.toml` (read by the guard's own reader, which refuses links):
/// `None` without a `guard.toml`.
pub(crate) fn baseline_path(out: &Path) -> Result<Option<String>, String> {
    let config = guard::CONFIG;
    match std::fs::symlink_metadata(out.join(config)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{config}: {e}")),
        Ok(_) => {}
    }
    let config = guard::Config::load(out).map_err(|e| e.to_string())?;
    Ok(Some(config.baseline(Check::ScriptFiles)))
}

const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The export folder itself, which must not be a link.
fn open_folder(out: &Path) -> io::Result<OwnedFd> {
    Ok(rustix::fs::openat(CWD, out, FOLDER, Mode::empty())?)
}

/// Opens `rel` under `root` for reading and writing, one part at a time,
/// following no link: `None` when a part is missing. The file must be a
/// regular file with one link.
fn open_no_follow(root: &OwnedFd, rel: &str) -> io::Result<Option<File>> {
    let mut parts = rel.split('/').filter(|part| *part != ".").peekable();
    let mut dir: Option<OwnedFd> = None;
    while let Some(part) = parts.next() {
        if part == ".." || part.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a plain path",
            ));
        }
        let flags = if parts.peek().is_none() {
            OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC
        } else {
            FOLDER
        };
        let at = dir.as_ref().unwrap_or(root);
        dir = Some(match rustix::fs::openat(at, part, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        });
    }
    let file = dir.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "an empty path"))?;
    let stat = rustix::fs::fstat(&file)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file with one link",
        ));
    }
    Ok(Some(File::from(file)))
}

/// Rewrites `rel` under `root` with what `edit` makes of its text, when it
/// makes anything, and returns the count `edit` gave (0 when `rel` is
/// missing or `edit` changes nothing, and then nothing is written).
fn rewrite(
    root: &OwnedFd,
    rel: &str,
    edit: impl FnOnce(&str) -> Result<Option<(String, usize)>, String>,
) -> Result<usize, String> {
    let fail = |e: io::Error| format!("{rel}: {e}");
    let Some(mut file) = open_no_follow(root, rel).map_err(fail)? else {
        return Ok(0);
    };
    let mut text = String::new();
    (&mut file)
        .take(MAX_REWRITE + 1)
        .read_to_string(&mut text)
        .map_err(fail)?;
    if text.len() as u64 > MAX_REWRITE {
        return Err(format!("{rel}: over {MAX_REWRITE} bytes"));
    }
    let Some((edited, count)) = edit(&text).map_err(|e| format!("{rel}: {e}"))? else {
        return Ok(0);
    };
    file.rewind()
        .and_then(|()| file.set_len(0))
        .and_then(|()| file.write_all(edited.as_bytes()))
        .and_then(|()| file.sync_all())
        .map_err(fail)?;
    Ok(count)
}

/// A row is removable only if its source is an actual script at the
/// specified commit and the policy excludes it. A typo or deleted script
/// stays in the baseline, even when it falls outside every keep path.
fn source_projection(
    repo: &Path,
    commit: &str,
    text: &str,
    shipped: &BTreeSet<Vec<u8>>,
) -> Result<(String, BTreeSet<String>), String> {
    let source = SourceRepo::of_checkout(repo).map_err(|e| format!("the repository: {e}"))?;
    project_rows(text, |path| {
        if shipped.contains(path.as_bytes()) {
            return Ok(false);
        }
        let Some(bytes) = source
            .read_regular_file(commit, path, crate::leaks::tree::MAX_FILE as u64)
            .map_err(|e| format!("script at {commit}: {e}"))?
        else {
            return Ok(false);
        };
        guard::is_script(Path::new(path), || Ok(bytes.starts_with(b"#!")))
            .map_err(|e| e.to_string())
    })
}

/// Retain the original order, comments and formatting of the kept rows.
fn project_rows(
    text: &str,
    exclude: impl Fn(&str) -> Result<bool, String>,
) -> Result<(String, BTreeSet<String>), String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|_| "the baseline isn't valid TOML".to_owned())?;
    let Some(rows) = doc.get_mut("script") else {
        return Ok((text.to_owned(), BTreeSet::new()));
    };
    let rows = rows
        .as_array_of_tables_mut()
        .ok_or("expected [[script]] rows")?;
    let mut dropped = BTreeSet::new();
    for row in rows.iter() {
        let path = row
            .get("path")
            .and_then(|path| path.as_str())
            .ok_or("a [[script]] row has no path")?;
        if exclude(path)? {
            dropped.insert(path.to_owned());
        }
    }
    if dropped.is_empty() {
        return Ok((text.to_owned(), BTreeSet::new()));
    }
    // The file's leading comment is the first row's prefix: it stays at
    // the top whichever rows go.
    let lead = rows.get(0).and_then(|row| row.decor().prefix().cloned());
    rows.retain(|row| !row["path"].as_str().is_some_and(|p| dropped.contains(p)));
    if let (Some(lead), Some(first)) = (lead, rows.get_mut(0)) {
        first.decor_mut().set_prefix(lead);
    }
    Ok((doc.to_string(), dropped))
}

/// `passing.txt` without the lines of the dropped `cases` (a line naming
/// `<case>/...`), and how many lines went.
pub fn drop_cases(text: &str, cases: &[String]) -> (String, usize) {
    let mut dropped = 0;
    let kept = text
        .split_inclusive('\n')
        .filter(|line| {
            let gone = cases.iter().any(|case| {
                line.strip_prefix(case.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            });
            dropped += usize::from(gone);
            !gone
        })
        .collect();
    (kept, dropped)
}

#[cfg(test)]
mod tests;
