//! Plan and create agent worktrees, and prepare and advance the shared graph
//! checkout without merging work.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use mdkg_format::program::BIN;
use mdkg_format::shell::shell_word;
use mdkg_git as git;
use mdkg_git::history::{ancestor_args, ancestor_status};
use serde::Serialize;

use crate::branch::{BranchRule, check_planned_branch};
use crate::launcher_git::{
    commit_of, full_hex, git_err, git_in, git_in_within, list_worktrees, lookup, named,
    note_object_format, short_ref,
};
use crate::{RunError, orchestration::Names};

mod journal;
mod tracked;
pub use journal::{Change as JournalChange, WriteJournal, begin as journal_graph_write};
use tracked::tracked_in_process;

const BRANCH: &str = "mdkg-graph";
/// The rule that keeps agents' worktrees out of git: a `.gitignore` line
/// in checkout mode, a common `info/exclude` line in ref mode.
pub const IGNORE: &str = "/.worktrees/";
/// The common `info/exclude` line that keeps `node edit`'s copies in
/// `.mdkg-edit/` out of every commit (edd-01a18867, R45).
pub const EDIT_IGNORE: &str = "/.mdkg-edit/";
const CAP: u64 = 1 << 20;
const MAX_DECLARATIONS: usize = 1024;
/// The largest tree the identity check reads.
const TREE_CAP: u64 = 64 * CAP;
const CONFIG_PATH_CAP: usize = 4096;
const CONFIG_DEPTH_CAP: usize = 64;

fn refused(why: impl Into<String>) -> RunError {
    RunError::usage("install.unsupported_layout", why)
}

fn primary(root: &Path) -> Result<PathBuf, RunError> {
    known_primary(root)?.ok_or_else(|| refused("the repository has no primary checkout"))
}

fn same_folder(a: &Path, b: &Path) -> Result<bool, RunError> {
    let a = fs::metadata(a).map_err(|e| RunError::io("can't inspect checkout identity", e))?;
    let b = fs::metadata(b).map_err(|e| RunError::io("can't inspect checkout identity", e))?;
    Ok(a.is_dir() && b.is_dir() && (a.dev(), a.ino()) == (b.dev(), b.ino()))
}

/// Separate Git directories need not record a primary checkout. A linked
/// entry at the front of the list must not be mistaken for the missing one.
fn known_primary(root: &Path) -> Result<Option<PathBuf>, RunError> {
    let common =
        git::common_dir(root).map_err(|e| RunError::io("can't inspect caller repository", e))?;
    let Some(candidate) = git::worktrees(root)
        .map_err(|e| RunError::io("can't list worktrees", e))?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    // The usual primary has the common directory as its .git folder. Its
    // identity is enough; preserve the caller's existing Git-check cache.
    if same_folder(&candidate.join(".git"), &common)? {
        return Ok(Some(candidate));
    }
    let checkout = mdkg_git::check_worktree_with_trust(
        &candidate,
        &mdkg_git::WorktreeTrust {
            common: Some(common.clone()),
            worktree: Some(candidate.clone()),
        },
    )
    .map_err(|e| RunError::io("can't inspect primary checkout", e))?;
    Ok(same_folder(&checkout.git_dir, &common)?.then_some(candidate))
}

fn plain_folder(path: &Path) -> Result<(), RunError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(refused(format!(
            "{} must be a plain folder",
            path.display()
        ))),
    }
}

fn ignore_file(root: &Path, create: bool) -> Result<Option<File>, RunError> {
    let path = root.join(".gitignore");
    let file = fs::OpenOptions::new()
        .read(true)
        .append(create)
        .create(create)
        .mode(0o644)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(&path);
    let file = match file {
        Ok(f) => f,
        Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RunError::io("can't open .gitignore", e)),
    };
    let m = file
        .metadata()
        .map_err(|e| RunError::io("can't inspect .gitignore", e))?;
    if !m.is_file() || m.nlink() != 1 || m.len() > CAP {
        return Err(refused(
            ".gitignore must be a plain file with one link, at most 1 MiB",
        ));
    }
    Ok(Some(file))
}

/// The clone's primary checkout, validated: the first listed worktree
/// whose git folder is the common one. `None` when there's none (a
/// separate git folder recording no primary).
pub fn primary_checkout(root: &Path) -> Result<Option<PathBuf>, RunError> {
    known_primary(root)
}

/// The registered graph checkout, validated as install validates it (its
/// records, admin folder, `gitdir` resolved from the admin folder, no
/// links, the exact checkout), wherever it is. `None` with no records.
pub fn registered_graph_checkout(root: &Path) -> Result<Option<PathBuf>, RunError> {
    let records = identities(root)?;
    if records.is_empty() {
        return Ok(None);
    }
    registered_checkout(root, &records).map(Some)
}

/// The 0.7 graph ids committed at `reference`: the root graph's and each
/// declared workspace's or subgraph's, as install records them.
pub fn graph_ids_on(root: &Path, reference: &str) -> Result<Vec<String>, RunError> {
    graph_ids_at(root, reference)
}

/// Add the worktree ignore rule to the tracked `.gitignore` when creating
/// the first worktree, preserving the user's content: checkout mode's rule.
/// A ref-mode clone keeps it in `info/exclude` instead, and its callers
/// choose that before calling here. A dry run checks the file but creates
/// nothing.
pub fn ignore_worktrees(root: &Path, dry_run: bool) -> Result<(), RunError> {
    ignore_line(root, IGNORE, &[".worktrees/"], dry_run).map(drop)
}

/// Adds `line` to the primary checkout's `.gitignore` unless it, or one of
/// `same`, is there, preserving the user's content: whether it was added.
/// A dry run checks the file but creates nothing.
pub fn ignore_line(
    root: &Path,
    line: &str,
    same: &[&str],
    dry_run: bool,
) -> Result<bool, RunError> {
    let root = primary(root)?;
    // Only a dry run finds no file: it would add the line.
    let Some(mut file) = ignore_file(&root, !dry_run)? else {
        return Ok(true);
    };
    if !dry_run {
        #[expect(
            clippy::disallowed_methods,
            reason = "serializes edits to the worktree ignore file"
        )]
        file.lock()
            .map_err(|e| RunError::io("can't lock .gitignore", e))?;
    }
    let mut text = String::new();
    (&mut file)
        .take(CAP + 1)
        .read_to_string(&mut text)
        .map_err(|e| RunError::io("can't read .gitignore", e))?;
    if text.len() as u64 > CAP {
        return Err(refused(".gitignore is over 1 MiB"));
    }
    let held = text.lines().any(|l| {
        let l = l.trim_end_matches('\r');
        l == line || same.contains(&l)
    });
    if dry_run || held {
        return Ok(dry_run && !held);
    }
    let sep = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    file.write_all(format!("{sep}{line}\n").as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| RunError::io("can't update .gitignore", e))?;
    Ok(true)
}

fn identity_error(why: impl std::fmt::Display) -> RunError {
    refused(format!("graph checkout identity needs repair: {why}; inspect the clone-local mdkg.graph.<graph_id>.worktree records and rerun {BIN} install from the primary checkout"))
        .with_hint(format!("Run git config --local --get-regexp '^mdkg\\.graph\\..*\\.worktree$'; after verifying the checkout, remove only an incorrect record with git config --local --unset-all <key>, then rerun {BIN} install. No checkout or record is reset automatically."))
}

#[derive(Debug)]
struct Identity {
    id: String,
    admin: String,
}

impl Identity {
    fn key(&self) -> String {
        format!("mdkg.graph.{}.worktree", self.id)
    }
}

/// Pin and bound the physical source before Git parses it. A config linked
/// to another file cannot establish or receive trusted local identity.
fn local_config(root: &Path) -> Result<Vec<u8>, RunError> {
    let common = git::common_dir(root).map_err(|e| RunError::io("can't inspect repository", e))?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(common.join("config"))
        .map_err(|e| identity_error(format!("cannot open local Git config: {e}")))?;
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() <= CAP)
    {
        return Err(identity_error(
            "local Git config must be a plain file with one link, at most 1 MiB",
        ));
    }
    let mut bytes = Vec::new();
    file.take(CAP + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| identity_error(format!("cannot read local Git config: {e}")))?;
    if bytes.len() as u64 > CAP {
        return Err(identity_error("local Git config is over 1 MiB"));
    }
    Ok(bytes)
}

/// Only the clone's common config establishes identity. Parse one checked
/// snapshot without includes, global config or config.worktree overrides.
fn identities(root: &Path) -> Result<Vec<Identity>, RunError> {
    let bytes = local_config(root)?;
    // Parsed in-process: nothing starts on this read path.
    let listing = mdkg_git::parse_config_snapshot(root, &bytes)
        .map_err(|e| identity_error(format!("cannot parse local Git config: {e}")))?;
    let mut records = Vec::new();
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let mut fields = entry.splitn(2, |b| *b == b'\n');
        let key = fields.next().unwrap_or_default();
        let Some(id) = key
            .strip_prefix(b"mdkg.graph.")
            .and_then(|s| s.strip_suffix(b".worktree"))
        else {
            continue;
        };
        let id = std::str::from_utf8(id)
            .map_err(|_| identity_error("graph identity key must be UTF-8"))?;
        let value = fields.next().filter(|v| !v.is_empty()).ok_or_else(|| {
            identity_error(format!(
                "mdkg.graph.{id}.worktree requires a non-empty worktree admin name"
            ))
        })?;
        let admin = std::str::from_utf8(value)
            .map_err(|_| identity_error("graph admin name must be UTF-8"))?;
        records.push(Identity {
            id: id.into(),
            admin: admin.into(),
        });
    }
    Ok(records)
}

fn admin_name(checkout: &git::Checkout) -> Result<String, RunError> {
    if checkout.git_dir.parent() != Some(checkout.common.join("worktrees").as_path()) {
        return Err(identity_error("the graph must be a linked worktree"));
    }
    checkout
        .git_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .ok_or_else(|| identity_error("the worktree admin name must be UTF-8"))
}

#[derive(Debug, PartialEq, Eq)]
struct TreeEntry {
    mode: String,
    kind: String,
    object: String,
}

type ConfigTree = BTreeMap<Vec<u8>, TreeEntry>;

/// Exact, prefix-free paths keep the tree read from listing unrelated
/// children. Bound both path size and ancestor amplification before reading.
fn config_paths(paths: &[PathBuf]) -> Result<BTreeSet<PathBuf>, RunError> {
    let paths: BTreeSet<_> = paths.iter().cloned().collect();
    for path in &paths {
        if path.as_os_str().as_bytes().len() > CONFIG_PATH_CAP
            || path.components().count() > CONFIG_DEPTH_CAP
        {
            return Err(identity_error(format!(
                "declared config paths must fit {CONFIG_PATH_CAP} bytes and {CONFIG_DEPTH_CAP} components"
            )));
        }
        if path
            .ancestors()
            .skip(1)
            .any(|parent| paths.contains(parent))
        {
            return Err(identity_error(
                "declared config paths must not contain one another",
            ));
        }
    }
    Ok(paths)
}

fn tree_entries(
    root: &Path,
    revision: &str,
    paths: &BTreeSet<PathBuf>,
) -> Result<ConfigTree, RunError> {
    // What `git ls-tree -t --full-tree <revision> -- <paths>` lists, read
    // in-process: each path's entry, and every tree on the way to it. No
    // path names another's parent ([`config_paths`]), where git would list
    // the named folder's children too.
    let failed = |e: std::io::Error| RunError::io("can't list committed graph configs", e);
    let root_tree = mdkg_git::rev_verify(root, &format!("{revision}^{{tree}}"))
        .map_err(failed)?
        .ok_or_else(|| identity_error("cannot list committed graph configs"))?;
    let mut reader = mdkg_git::ObjectReader::open(root).map_err(failed)?;
    let mut read: BTreeMap<String, Vec<mdkg_git::TreeEntry>> = BTreeMap::new();
    let mut tree = BTreeMap::new();
    for path in paths {
        let parts: Vec<&[u8]> = path.as_os_str().as_bytes().split(|b| *b == b'/').collect();
        let mut at = root_tree.clone();
        let mut prefix = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            if !read.contains_key(&at) {
                let (_, entries) = reader
                    .tree(&at, TREE_CAP)
                    .map_err(failed)?
                    .ok_or_else(|| identity_error("cannot list committed graph configs"))?;
                read.insert(at.clone(), entries);
            }
            let Some(entry) = read[&at].iter().find(|e| e.name == *part) else {
                break;
            };
            let mode = u32::from_str_radix(&entry.mode, 8)
                .map_err(|_| identity_error("invalid graph tree entry"))?;
            let kind = match mode {
                0o040000 => "tree",
                0o160000 => "commit",
                _ => "blob",
            };
            let last = i + 1 == parts.len();
            if !last && kind != "tree" {
                break;
            }
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(part);
            let object = entry.oid.clone();
            tree.insert(
                prefix.clone(),
                TreeEntry {
                    mode: format!("{mode:06o}"),
                    kind: kind.into(),
                    object: object.clone(),
                },
            );
            at = object;
        }
    }
    Ok(tree)
}

/// Query declared paths only, against one pinned tree. An exact descendant
/// query omits a blocking symlink/gitlink, so also query each first missing
/// prefix. These prefixes cannot be existing directories in this snapshot.
fn config_tree(root: &Path, revision: &str, paths: &[PathBuf]) -> Result<ConfigTree, RunError> {
    let paths = config_paths(paths)?;
    let mut tree = tree_entries(root, revision, &paths)?;
    let mut missing = BTreeSet::new();
    for path in &paths {
        let mut prefix = PathBuf::new();
        for part in path.components() {
            prefix.push(part);
            if !tree.contains_key(prefix.as_os_str().as_bytes()) {
                missing.insert(prefix);
                break;
            }
        }
    }
    let missing = config_paths(&missing.into_iter().collect::<Vec<_>>())?;
    tree.extend(tree_entries(root, revision, &missing)?);
    Ok(tree)
}

fn config_object<'a>(
    tree: &'a ConfigTree,
    path: &Path,
    subgraph: bool,
) -> Result<Option<&'a str>, RunError> {
    for parent in path
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
    {
        if let Some(entry) = tree.get(parent.as_os_str().as_bytes())
            && (entry.mode != "040000" || entry.kind != "tree")
        {
            if entry.mode == "160000" || entry.kind == "commit" {
                if subgraph {
                    return Ok(None); // Another repository owns this graph's identity.
                }
                return Err(refused(format!(
                    "graph checkout identity needs repair: declared workspace {} crosses Git submodule {}; workspaces must belong to this repository",
                    path.display(), parent.display()
                )).with_hint(format!(
                    "Declare the submodule graph as a subgraph with source_path instead of a workspace, commit the correction to the configured main ref, then rerun {BIN} install from the primary checkout. Repair or install the submodule's own graph in its own repository. Keep the parent identity records; parent repair never traverses a gitlink."
                )));
            }
            return Err(identity_error(format!(
                "committed {} must be a directory to serve declared {}",
                parent.display(),
                path.display()
            )));
        }
    }
    let Some(entry) = tree.get(path.as_os_str().as_bytes()) else {
        return Ok(None);
    };
    if entry.kind != "blob" || !matches!(entry.mode.as_str(), "100644" | "100755") {
        return Err(identity_error(format!(
            "committed {} must be a regular config file",
            path.display()
        )));
    }
    Ok(Some(&entry.object))
}

/// Bound blobs before reading them: each object once, by its immutable id
/// (never by path), and none over 1 MiB. Unselected blobs stay unread.
fn committed_configs(
    root: &Path,
    tree: &ConfigTree,
    paths: &[PathBuf],
    subgraphs: &BTreeSet<PathBuf>,
    mut visit: impl FnMut(&Path, &serde_json::Value) -> Result<(), RunError>,
) -> Result<(), RunError> {
    let mut objects: BTreeMap<String, Vec<&Path>> = BTreeMap::new();
    for path in paths {
        if let Some(object) = config_object(tree, path, subgraphs.contains(path))? {
            objects.entry(object.into()).or_default().push(path);
        }
    }
    if objects.is_empty() {
        return Ok(());
    }
    // Read in-process ([`mdkg_git::ObjectReader`]); each blob's size is
    // checked before its contents are read.
    let mut reader = mdkg_git::ObjectReader::open(root)
        .map_err(|e| RunError::io("can't read config blobs", e))?;
    for (object, paths) in &objects {
        let info = reader
            .info(object)
            .map_err(|e| RunError::io("can't inspect config blobs", e))?
            .filter(|info| info.kind == "blob" && info.oid == *object)
            .ok_or_else(|| identity_error("cannot read graph config blob metadata"))?;
        if info.size > CAP {
            return Err(identity_error(format!(
                "committed {} is over 1 MiB",
                paths[0].display()
            )));
        }
        let (_, data) = reader
            .contents(object, CAP)
            .map_err(|e| RunError::io("can't read config blobs", e))?
            .ok_or_else(|| identity_error("cannot read graph config blobs"))?;
        let config: serde_json::Value = serde_json::from_slice(&data).map_err(|_| {
            identity_error(format!(
                "committed {} is not valid JSON",
                paths[0].display()
            ))
        })?;
        if !config.is_object() {
            return Err(identity_error(format!(
                "committed {} must be a JSON object",
                paths[0].display()
            )));
        }
        for path in paths.iter() {
            visit(path, &config)?;
        }
    }
    Ok(())
}

/// Match config workspace path spelling without reading the working copy.
/// Subgraphs may name external paths; those have no entry in this tree.
fn contained_declaration(value: &str) -> Option<PathBuf> {
    let value = mdkg_format::js::trim(value);
    let bytes = value.as_bytes();
    if value.is_empty()
        || value.contains('\0')
        || value.starts_with(['/', '\\'])
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
    {
        return None;
    }
    if value.split(['/', '\\']).any(|part| part == "..") {
        return None;
    }
    // Graph readers use Unix paths verbatim: backslashes are validated as
    // separators for containment but are literal directory-name characters.
    Some(
        Path::new(value)
            .components()
            .filter(|part| *part != std::path::Component::CurDir)
            .collect(),
    )
}

fn declared_configs(
    config: &serde_json::Value,
) -> Result<(Vec<PathBuf>, BTreeSet<PathBuf>), RunError> {
    let count = 1 + ["workspaces", "subgraphs"]
        .iter()
        .filter_map(|name| config.get(name).and_then(|v| v.as_object()))
        .map(|entries| entries.len())
        .sum::<usize>();
    if count > MAX_DECLARATIONS {
        return Err(identity_error(format!(
            "at most {MAX_DECLARATIONS} graph declarations are supported, including the root"
        )));
    }
    let mut paths = vec![PathBuf::from(mdkg_graph::config::CONFIG_PATH)];
    if let Some(workspaces) = config.get("workspaces") {
        let workspaces = workspaces
            .as_object()
            .ok_or_else(|| identity_error("committed workspaces must be an object"))?;
        for (alias, entry) in workspaces {
            if !entry.is_object() {
                return Err(identity_error(format!(
                    "committed workspaces.{alias} must be an object"
                )));
            }
            let path = entry
                .get("path")
                .and_then(|v| v.as_str())
                .or_else(|| (alias == "root" && entry.get("path").is_none()).then_some("."))
                .and_then(contained_declaration);
            let folder = match entry.get("mdkg_dir") {
                None => Some(PathBuf::from(".mdkg")),
                Some(value) => value.as_str().and_then(contained_declaration),
            };
            let (Some(path), Some(folder)) = (path, folder) else {
                return Err(identity_error(format!(
                    "committed workspaces.{alias} requires contained path and mdkg_dir values"
                )));
            };
            paths.push(path.join(folder).join("config.json"));
        }
    }
    let owned: BTreeSet<_> = paths.iter().cloned().collect();
    let mut external = BTreeSet::new();
    if let Some(subgraphs) = config.get("subgraphs") {
        let subgraphs = subgraphs
            .as_object()
            .ok_or_else(|| identity_error("committed subgraphs must be an object"))?;
        for (alias, entry) in subgraphs {
            match entry.get("source_path") {
                None => (), // An external reference need not have a local source.
                Some(serde_json::Value::String(value)) => {
                    if let Some(path) = contained_declaration(value) {
                        let path = path.join(mdkg_graph::config::CONFIG_PATH);
                        if !owned.contains(&path) {
                            external.insert(path.clone());
                        }
                        paths.push(path);
                    }
                }
                Some(_) => {
                    return Err(identity_error(format!(
                        "committed subgraphs.{alias}.source_path must be a string"
                    )));
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    Ok((paths, external))
}

/// The root and only its declared workspace/subgraph configs establish
/// identity. Missing child configs are document workspaces or external graphs,
/// not separate graphs served by this repository's checkout.
fn graph_ids(root: &Path) -> Result<Vec<String>, RunError> {
    graph_ids_at(root, "HEAD")
}

fn graph_ids_at(root: &Path, reference: &str) -> Result<Vec<String>, RunError> {
    let revision = mdkg_git::rev_verify(root, &format!("{reference}^{{tree}}"))
        .map_err(|e| RunError::io("can't inspect graph", e))?
        .ok_or_else(|| identity_error("cannot pin the graph config tree"))?;
    let revision = revision.as_str();
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(identity_error("invalid graph config tree identity"));
    }
    let root_path = Path::new(mdkg_graph::config::CONFIG_PATH);
    let tree = config_tree(root, revision, &[root_path.to_owned()])?;
    let mut root_config = None;
    committed_configs(
        root,
        &tree,
        &[root_path.to_owned()],
        &BTreeSet::new(),
        |_, config| {
            root_config = Some(config.clone());
            Ok(())
        },
    )?;
    let root_config =
        root_config.ok_or_else(|| identity_error("the checkout has no committed root graph"))?;
    let mut ids = Vec::new();
    let (paths, subgraphs) = declared_configs(&root_config)?;
    let tree = config_tree(root, revision, &paths)?;
    let mut visit = |path: &Path, config: &serde_json::Value| {
        let v07 = config.get("schema_version").and_then(|v| v.as_f64())
            == Some(mdkg_graph::config::V07_SCHEMA_VERSION as f64);
        let legacy = config.get("schema_version").is_none_or(|v| {
            v.as_f64().is_some_and(|n| {
                n >= 0.0 && n.fract() == 0.0 && n < mdkg_graph::config::V07_SCHEMA_VERSION as f64
            })
        });
        let id = (v07
            && config.get("format_version").and_then(|v| v.as_str())
                == Some(mdkg_graph::config::FORMAT_VERSION_07))
        .then(|| config.get("graph_id").and_then(|v| v.as_str()))
        .flatten()
        .filter(|id| mdkg_format::Uuid::parse(id).is_ok());
        match id {
            Some(id) if !ids.iter().any(|existing| existing == id) => ids.push(id.to_owned()),
            Some(_) => (),
            None if path == root_path
                || !legacy
                || config.get("format_version").is_some()
                || config.get("graph_id").is_some() =>
            {
                let hint = if path == root_path {
                    format!(
                        "If this graph is unmigrated, run {BIN} migrate --dry-run from its primary \
                         checkout, review the plan, then {BIN} migrate --apply <plan-hash>. If it \
                         was already migrated, restore its valid committed graph identity. Ensure \
                         any existing graph checkout contains that valid identity commit before \
                         rerunning {BIN} install from the primary checkout. No checkout or \
                         identity record is reset automatically."
                    )
                } else {
                    format!(
                        "Restore the correct {} graph identity in {} and commit any correction. \
                         Ensure any existing graph checkout contains that valid identity commit before \
                         rerunning {BIN} install from the primary checkout. No checkout or \
                         identity record is reset automatically.",
                        mdkg_graph::config::FORMAT_VERSION_07,
                        path.display()
                    )
                };
                return Err(refused(format!(
                    "graph checkout identity needs repair: committed {} has no valid {} graph identity",
                    path.display(),
                    mdkg_graph::config::FORMAT_VERSION_07
                ))
                .with_hint(hint));
            }
            None => (), // A declared legacy document workspace has no 0.7 identity.
        }
        Ok(())
    };
    visit(root_path, &root_config)?;
    let children: Vec<_> = paths.into_iter().filter(|path| path != root_path).collect();
    committed_configs(root, &tree, &children, &subgraphs, visit)?;
    Ok(ids)
}

fn registered_checkout(root: &Path, records: &[Identity]) -> Result<PathBuf, RunError> {
    let common = git::common_dir(root).map_err(|e| RunError::io("can't inspect repository", e))?;
    let first = records
        .first()
        .ok_or_else(|| identity_error("missing identity record"))?;
    for record in records {
        let mut components = Path::new(&record.admin).components();
        if mdkg_format::Uuid::parse(&record.id).is_err()
            || !matches!(components.next(), Some(std::path::Component::Normal(_)))
            || components.next().is_some()
            || record.admin != first.admin
            || records.iter().filter(|r| r.id == record.id).count() != 1
        {
            return Err(identity_error(format!(
                "invalid or conflicting record {}",
                record.key()
            )));
        }
    }
    let admin = common.join("worktrees").join(&first.admin);
    plain_folder(&common.join("worktrees"))?;
    plain_folder(&admin)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(admin.join("gitdir"))
        .map_err(|e| identity_error(format!("cannot read {} registration: {e}", first.admin)))?;
    if !file.metadata().is_ok_and(|m| m.is_file() && m.len() <= CAP) {
        return Err(identity_error(
            "registration must be a plain file at most 1 MiB",
        ));
    }
    let mut back = String::new();
    file.take(CAP + 1)
        .read_to_string(&mut back)
        .map_err(|e| identity_error(format!("cannot read registration: {e}")))?;
    if back.len() as u64 > CAP {
        return Err(identity_error("registration is over 1 MiB"));
    }
    let back = admin.join(back.trim_end_matches(['\n', '\r']));
    if back.file_name().is_none_or(|name| name != ".git") {
        return Err(identity_error(
            "the worktree registration must name its .git file",
        ));
    }
    let path = back
        .parent()
        .ok_or_else(|| identity_error("invalid worktree registration"))?;
    // A registered path may move, but may not redirect through a symlink.
    for ancestor in path.ancestors() {
        plain_folder(ancestor)?;
    }
    let checkout = mdkg_git::check_worktree_with_trust(
        path,
        &mdkg_git::WorktreeTrust {
            common: Some(common),
            worktree: Some(path.into()),
        },
    )
    .map_err(|e| {
        identity_error(format!(
            "worktree {} does not match its registration: {e}",
            first.admin
        ))
    })?;
    if admin_name(&checkout)? != first.admin || !same_folder(&admin, &checkout.git_dir)? {
        return Err(identity_error(
            "the record points at a different worktree admin directory",
        ));
    }
    Ok(checkout.top)
}

fn check_identities(
    root: &Path,
    records: &[Identity],
    allow_missing: bool,
) -> Result<(), RunError> {
    check_identities_at(root, records, allow_missing, "HEAD")
}

fn check_identities_at(
    root: &Path,
    records: &[Identity],
    allow_missing: bool,
    reference: &str,
) -> Result<(), RunError> {
    let ids = graph_ids_at(root, reference)?;
    let checkout = git::check_worktree(root).map_err(|e| RunError::io("can't inspect graph", e))?;
    let admin = admin_name(&checkout)?;
    // Guidance must not make a valid identity depend on an available primary.
    // Resolve its path only when a record actually needs repair.
    let install = || match known_primary(root) {
        Ok(Some(primary)) => format!(
            "{} --root {} install",
            shell_word(BIN.as_str()),
            shell_word(&primary.to_string_lossy())
        ),
        _ => format!("{BIN} install from the primary checkout"),
    };
    for record in records {
        if record.admin != admin {
            let target = registered_checkout(root, records)?;
            return Err(identity_error(format!(
                "{} names worktree admin {}, not caller admin {admin}", record.key(), record.admin
            )).with_hint(format!(
                "This record belongs to the registered checkout {}. Run from that checkout instead: {} --root {} doctor. Preserve the record while verifying its registration.",
                target.display(), shell_word(BIN.as_str()), shell_word(&target.to_string_lossy())
            )));
        }
        if !ids.contains(&record.id) {
            return Err(identity_error(format!(
                "{} does not identify this graph checkout",
                record.key()
            )).with_hint(format!(
                "After verifying this record is incorrect or its graph was removed, remove only this key: git -C {} config --local --unset-all {}; then run {}. No checkout or record is reset automatically.",
                shell_word(&root.to_string_lossy()), shell_word(&record.key()), install()
            )));
        }
    }
    if !allow_missing {
        for id in ids {
            if !records.iter().any(|r| r.id == id) {
                return Err(identity_error(format!("missing mdkg.graph.{id}.worktree"))
                    .with_hint(format!("Register the committed graphs from the primary checkout: {}. Existing conflicting records are never overwritten.", install())));
            }
        }
    }
    Ok(())
}

fn record_identities(root: &Path) -> Result<(), RunError> {
    let records = identities(root)?;
    check_identities(root, &records, true)?;
    let checkout = git::check_worktree(root).map_err(|e| RunError::io("can't inspect graph", e))?;
    let admin = admin_name(&checkout)?;
    for id in graph_ids(root)? {
        if !records.iter().any(|record| record.id == id) {
            let key = format!("mdkg.graph.{id}.worktree");
            // Recheck the physical publication target for each Git update.
            local_config(root)?;
            if !output(
                root,
                &["config", "--local", "--no-includes", "--add", &key, &admin],
            )?
            .status
            .success()
            {
                return Err(identity_error(format!("cannot write {key}")));
            }
        }
    }
    Ok(())
}

/// Locate an existing graph only: durable registration wins; without one,
/// use the standard slot or the unique checkout on mdkg-graph. Never create,
/// advance or infer identity from an ordinary worker checkout.
fn identity_repair_plan(root: &Path) -> Result<Option<(PathBuf, Vec<Identity>)>, RunError> {
    let common = git::common_dir(root).map_err(|e| RunError::io("can't inspect repository", e))?;
    let records = identities(root)?;
    let graph = if records.is_empty() {
        let standard = known_primary(root)?.map(|p| p.join(".worktrees/graph"));
        if let Some(path) = standard.filter(|p| fs::symlink_metadata(p).is_ok()) {
            path
        } else {
            let mut candidates = Vec::new();
            for path in git::worktrees(root).map_err(|e| RunError::io("can't list worktrees", e))? {
                let trust = mdkg_git::WorktreeTrust {
                    common: Some(common.clone()),
                    worktree: Some(path.clone()),
                };
                if mdkg_git::with_worktree_trust(&trust, || git::head(&path))
                    .is_ok_and(|(_, branch)| branch == BRANCH)
                {
                    candidates.push(path);
                }
            }
            match candidates.len() {
                0 => return Ok(None),
                1 => candidates.remove(0),
                _ => {
                    return Err(identity_error(
                        "several unregistered graph checkouts; verify their registrations manually",
                    ));
                }
            }
        }
    } else {
        registered_checkout(root, &records)?
    };
    for ancestor in graph.ancestors() {
        plain_folder(ancestor)?;
    }
    let trust = mdkg_git::WorktreeTrust {
        common: Some(common.clone()),
        worktree: Some(graph.clone()),
    };
    let missing = mdkg_git::with_worktree_trust(&trust, || {
        let checkout = git::check_worktree(&graph)
            .map_err(|e| RunError::io("can't inspect graph checkout", e))?;
        if !same_folder(&checkout.top, &graph)? {
            return Err(identity_error(
                "the graph must be the exact registered checkout",
            ));
        }
        check_identities(&graph, &records, true)?;
        if let Some(status) = repair_checkout(graph.clone(), &common)? {
            return Err(status.error());
        }
        let admin = admin_name(&checkout)?;
        Ok(graph_ids(&graph)?
            .into_iter()
            .filter(|id| !records.iter().any(|record| record.id == *id))
            .map(|id| Identity {
                id,
                admin: admin.clone(),
            })
            .collect::<Vec<_>>())
    })?;
    Ok(Some((graph, missing)))
}

/// Preview or add missing clone-local identity records for an existing,
/// validated graph checkout. This never opens the coordinator, refreshes
/// HEAD, writes projections or replaces a conflicting record. Install and
/// repair share the graph lock and the same identity validation/publication.
pub fn repair_identities(root: &Path, apply: bool) -> Result<Vec<String>, RunError> {
    let Some((_, missing)) = identity_repair_plan(root)? else {
        return Ok(Vec::new());
    };
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let commands = |records: &[Identity]| {
        records
            .iter()
            .map(|record| {
                format!(
                    "git config --local --add {} {}",
                    shell_word(&record.key()),
                    shell_word(&record.admin)
                )
            })
            .collect::<Vec<_>>()
    };
    if !apply {
        return Ok(commands(&missing));
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't inspect repository", e))?;
    let _lock = graph_lock(&common)?;
    // Replan under the same lock as install and sync. A concurrent repair
    // either supplies the record first or leaves this one the sole writer.
    let Some((graph, missing)) = identity_repair_plan(root)? else {
        return Err(identity_error(
            "graph checkout disappeared before identity repair",
        ));
    };
    let writes = commands(&missing);
    if !missing.is_empty() {
        let trust = mdkg_git::WorktreeTrust {
            common: Some(common),
            worktree: Some(graph.clone()),
        };
        mdkg_git::with_worktree_trust(&trust, || record_identities(&graph))?;
    }
    Ok(writes)
}

/// No commit to start a worker's worktree from (an unborn code base, or no
/// base named and no branch in the main checkout).
pub const CODE_NO_BASE: &str = "run.no_base";

/// A dependency of the node a worker's new worktree is for, done at `at`
/// (its settle record's code SHA, or another clone's `Mdkg-Settle`
/// trailer): G21.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub node: String,
    pub at: String,
}

/// What [`resolve_base`] chooses from, in this order: the committed
/// definition's `base`; a done dependency's `at` that `main_ref` doesn't
/// hold (G21); `main_ref` (the config value, or `$MDKG_MAIN_REF`); the
/// main checkout's current branch.
#[derive(Debug, Clone, Copy, Default)]
pub struct BaseInputs<'a> {
    pub definition: Option<&'a str>,
    pub dependencies: &'a [Dependency],
    pub main_ref: Option<&'a str>,
}

/// Which rule chose a work base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseSource {
    Definition,
    Dependency,
    MainRef,
    Checkout,
    /// Read back from the branch's reflog, where `worktree add -b`
    /// records the commit it was created from: the launcher's own record
    /// was lost (a crash before the state was saved), or the branch was
    /// made again since.
    Recovered,
}

/// The commit a worker's worktree was cut from, recorded as its
/// `work_base`: for hand-edit detection, `changed_graph_paths` and G21.
/// It plays no part in a-flow's anchoring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct WorkBase {
    pub commit: String,
    /// What named it: a full ref, or the commit itself.
    pub from: String,
    pub source: BaseSource,
    /// What the resolver noticed (a dependency not yet in the code base, a
    /// code base not here), shown in the worker's prompt until a turn has
    /// run since (`turns`), so a restart before then doesn't lose it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// The agent's turn count when the worktree was made.
    #[serde(default)]
    pub turns: u64,
}

impl WorkBase {
    fn new(commit: String, from: String, source: BaseSource, notes: Vec<String>) -> Self {
        Self {
            commit,
            from,
            source,
            notes,
            turns: 0,
        }
    }
}

/// The base resolver (edd graph-ref-authority, "The base resolver";
/// R32, R40): the one place a worker's new worktree gets its start.
/// A named base that can't be read refuses; a `main_ref` that doesn't
/// exist (not fetched yet, or a default `main` the repository lacks)
/// falls through to the main checkout's branch, with a note, unless that
/// branch is the graph ref. An unborn
/// base refuses with [`CODE_NO_BASE`]; nothing here needs main. A git
/// failure refuses rather than read as a missing ref.
pub fn resolve_base(common: &Path, inputs: &BaseInputs) -> Result<WorkBase, RunError> {
    let mut notes = Vec::new();
    if let Some(b) = inputs.definition {
        let Some((from, commit)) = named(common, b)? else {
            return Err(RunError::usage(
                CODE_NO_BASE,
                format!(
                    "the agent's base {} names no commit here",
                    crate::digest::clean(b)
                ),
            )
            .with_hint("fix `base` in the agent's definition, or fetch the ref it names"));
        };
        return Ok(WorkBase::new(commit, from, BaseSource::Definition, notes));
    }
    let main = match inputs.main_ref {
        Some(m) => named(common, m)?,
        None => None,
    };
    let main_name = inputs.main_ref.map(short_ref).unwrap_or("the code base");
    if !inputs.dependencies.is_empty() {
        // The dependencies `main_ref` doesn't hold, or can't be known to.
        let mut open: Vec<(&Dependency, String)> = Vec::new();
        let mut missing = false;
        for d in inputs.dependencies {
            let at = if full_hex(&d.at) {
                commit_of(common, &d.at)?
            } else {
                None
            };
            match at {
                None => {
                    missing = true;
                    notes.push(format!(
                        "depends on {}, done at {}, whose commits aren't in this clone; merge it \
                         once they are",
                        d.node,
                        sha12(&d.at)
                    ));
                }
                Some(at) => {
                    let held = match &main {
                        Some((_, m)) => ancestor(common, &at, m)?,
                        None => false,
                    };
                    if !held {
                        open.push((d, at));
                    }
                }
            }
        }
        // The one that contains every other, else none: `main_ref`, and
        // a note for each to merge. A dependency whose objects are missing
        // can't be known to be contained, so `main_ref` too (edd, "The
        // objects may be missing").
        let mut top = None;
        if !missing {
            for (d, a) in &open {
                let mut all = true;
                for (_, other) in &open {
                    if other != a && !ancestor(common, other, a)? {
                        all = false;
                        break;
                    }
                }
                if all {
                    top = Some((*d, a.clone()));
                    break;
                }
            }
        }
        match top {
            Some((d, at)) => {
                for (other, _) in &open {
                    notes.push(format!(
                        "depends on {}, done at {}, not yet in {main_name}",
                        other.node,
                        sha12(&other.at)
                    ));
                }
                return Ok(WorkBase::new(
                    at,
                    d.at.clone(),
                    BaseSource::Dependency,
                    notes,
                ));
            }
            None => {
                for (d, _) in &open {
                    notes.push(format!(
                        "depends on {}, done at {}, not yet in {main_name}; merge it \
                         (`git merge {}`)",
                        d.node,
                        sha12(&d.at),
                        d.at
                    ));
                }
            }
        }
    }
    if let Some((from, commit)) = main {
        return Ok(WorkBase::new(commit, from, BaseSource::MainRef, notes));
    }
    let unborn = |what: String| {
        RunError::usage(CODE_NO_BASE, what)
            .with_hint("make the first code commit, or set `git config mdkg.mainRef <ref>`")
    };
    // The main checkout's current branch, read only.
    let head = git_in(common, &["symbolic-ref", "--quiet", "HEAD"])?;
    let branch = String::from_utf8_lossy(&head.stdout).trim().to_string();
    if !head.status.success() || !branch.starts_with("refs/heads/") {
        return Err(unborn(
            "no base for the worker's worktree: no mainRef, and the main checkout is on no \
             branch"
                .into(),
        ));
    }
    // A main checkout on the graph ref holds the graph, not the code: no
    // worker starts from it (Opus final of L5b).
    let graph = graph_ref_setting(common)?;
    if graph.as_deref() == Some(branch.as_str()) {
        return Err(RunError::usage(
            CODE_NO_BASE,
            format!(
                "no base for the worker's worktree: no mainRef, and the main checkout is on \
                 the graph ref {}",
                short_ref(&branch)
            ),
        )
        .with_hint("set `git config mdkg.mainRef <ref>` to the code base"));
    }
    let Some(commit) = commit_of(common, &branch)? else {
        return Err(unborn(format!(
            "no base for the worker's worktree: {} has no commit yet",
            short_ref(&branch)
        )));
    };
    if let Some(m) = inputs.main_ref {
        notes.push(format!(
            "{} isn't in this clone, so the worktree starts from {}",
            crate::digest::clean(m),
            short_ref(&branch)
        ));
    }
    Ok(WorkBase::new(commit, branch, BaseSource::Checkout, notes))
}

/// The commit an existing agent branch was created from, as its reflog's
/// first entry records it (`branch: Created from …`), or `None` when the
/// reflog doesn't go back that far (expired, or reflogs off).
pub fn branch_base(
    common: &Path,
    agent: &str,
    names: &crate::orchestration::Names,
) -> Result<Option<WorkBase>, RunError> {
    let full = format!("refs/heads/{}", names.branch_for(agent));
    if lookup(common, &["show-ref", "--verify", "--quiet", &full])?.is_none() {
        return Ok(None);
    }
    let out = git_in(
        common,
        &[
            "reflog",
            "show",
            "--format=%H %gs",
            "--end-of-options",
            &full,
        ],
    )?;
    if !out.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some((commit, subject)) = text.lines().last().and_then(|l| l.split_once(' ')) else {
        return Ok(None);
    };
    if !full_hex(commit) || !subject.starts_with("branch: Created from ") {
        return Ok(None);
    }
    Ok(Some(WorkBase::new(
        commit.to_string(),
        full,
        BaseSource::Recovered,
        Vec::new(),
    )))
}

fn sha12(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// Whether commit `a` is an ancestor of (or is) commit `b`.
fn ancestor(repo: &Path, a: &str, b: &str) -> Result<bool, RunError> {
    Ok(lookup(repo, &ancestor_args(a, b))?.is_some())
}

/// The graph ref as a full name, `None` in checkout mode, read as the
/// graph authority reads it (`graphref::resolve`), so the launcher can't
/// disagree with it on spelling, case or a conflicting value. A setting it
/// can't read refuses: it can't be taken for checkout mode (reviews of
/// 06a74292 to 9c0e5000). It reads in the launcher's pinned worktree when
/// there is one, which alone passes the pin check, else in the main one
/// (review of ed66b104).
pub fn graph_ref_setting(common: &Path) -> Result<Option<String>, RunError> {
    let top = match mdkg_git::WorktreeTrust::current()
        .worktree
        .filter(|t| t.is_absolute() && t.is_dir())
    {
        Some(pinned) => pinned,
        None => list_worktrees(common)?.main,
    };
    mdkg_graph::graphref::resolve(&top)
        .map(|g| g.map(|g| g.name))
        .map_err(|e| {
            RunError::usage(
                CODE_NO_BASE,
                format!(
                    "can't read the graph ref settings: {}",
                    crate::digest::clean(&e.to_string())
                ),
            )
            .with_hint("fix mdkg.graph.ref in the repository's git config, then retry")
        })
}

/// Worktree creation may populate a large checkout with a cold cache.
const WORKTREE_CREATE_LIMIT: Duration = Duration::from_secs(600);

/// The worktree `mdkg run --worktree` gives an agent: the
/// `orchestration.worktree` pattern from the main checkout (by default
/// `.worktrees/<agent>`) on the `orchestration.branch` one (by default
/// `agent/<agent>`; a `:` in the name becomes `%3A`), made from `main_ref`
/// as [`resolve_base`] reads it the first time and reused after. Found and
/// made through the common dir alone. One inside the main checkout has its
/// top folder added to the repository's exclude file, so it never shows
/// as untracked there.
pub fn agent_worktree(
    common: &Path,
    agent: &str,
    main_ref: &str,
    names: &crate::orchestration::Names,
) -> Result<PathBuf, RunError> {
    let inputs = BaseInputs {
        main_ref: Some(main_ref),
        ..BaseInputs::default()
    };
    agent_worktree_from(common, agent, &inputs, names).map(|(path, _)| path)
}

/// [`agent_worktree`] from every input of [`resolve_base`]. The base it
/// cut a new branch from comes back, to record as the agent's
/// `work_base`; `None` when the worktree or its branch already existed.
pub fn agent_worktree_from(
    common: &Path,
    agent: &str,
    inputs: &BaseInputs,
    names: &crate::orchestration::Names,
) -> Result<(PathBuf, Option<WorkBase>), RunError> {
    worktree_for(common, agent, inputs, names, true, true)
}

/// Where [`agent_worktree`] would put the agent's worktree, with every
/// check it makes, but nothing made: a dry run's plan. An existing one is
/// its folder as it is. A new one's branch gets the real turn's branch
/// checks here, before a turn could return idle (`protect` is the agent's;
/// reviews of b9bc3d0 and 92f3ef5). Its base isn't resolved: install plans
/// the graph checkout with this before it knows whether to defer on an
/// unborn main (wave E2), and its own creation checks the base then.
pub fn plan_agent_worktree(
    common: &Path,
    agent: &str,
    main_ref: &str,
    names: &crate::orchestration::Names,
    protect: &[String],
) -> Result<PathBuf, RunError> {
    let inputs = BaseInputs {
        main_ref: Some(main_ref),
        ..BaseInputs::default()
    };
    plan(common, agent, &inputs, names, protect, false).map(|(path, _)| path)
}

/// [`plan_agent_worktree`] from every input of [`resolve_base`], with the
/// base a new branch would start from.
pub fn plan_agent_worktree_from(
    common: &Path,
    agent: &str,
    inputs: &BaseInputs,
    names: &crate::orchestration::Names,
    protect: &[String],
) -> Result<(PathBuf, Option<WorkBase>), RunError> {
    plan(common, agent, inputs, names, protect, true)
}

/// The plan, resolving a new branch's base only when `check_base` (a
/// worker's: an unborn code base refuses with [`CODE_NO_BASE`] here too).
fn plan(
    common: &Path,
    agent: &str,
    inputs: &BaseInputs,
    names: &crate::orchestration::Names,
    protect: &[String],
    check_base: bool,
) -> Result<(PathBuf, Option<WorkBase>), RunError> {
    let (path, base) = worktree_for(common, agent, inputs, names, false, check_base)?;
    if fs::symlink_metadata(&path).is_err() {
        check_planned_branch(&BranchRule {
            common: common.to_path_buf(),
            agent: agent.to_string(),
            own: names.branch_for(agent),
            names: names.clone(),
            protect: protect.to_vec(),
            top: None,
        })?;
    }
    Ok((path, base))
}

fn worktree_for(
    common: &Path,
    agent: &str,
    inputs: &BaseInputs,
    names: &crate::orchestration::Names,
    make: bool,
    check_base: bool,
) -> Result<(PathBuf, Option<WorkBase>), RunError> {
    let fail = |what: String| RunError::usage(crate::error::CODE_CWD_OUTSIDE, what);
    // `worktree add` checks files out, which reads attributes.
    note_object_format(common)?;
    // The same encoding as the agent's state file: two names never share a
    // worktree (`codex:pr1` and `codex-pr1` would under `:`→`-`).
    let rel = names.worktree_for(agent);
    let list = list_worktrees(common)?;
    // A bare repository has no main checkout to hold the worktrees.
    if list.bare {
        return Err(fail(
            "the repository is bare, with no main checkout to hold agents' worktrees".into(),
        )
        .with_hint("make a worktree for the agent yourself and pass --cwd <folder>"));
    }
    let tops = list.tops();
    let main = fs::canonicalize(&list.main)
        .map_err(|_| fail("can't find the repository's main checkout".into()))?;
    // Only the folder holding it is resolved: a link at the agent's own
    // name (`.worktrees/b -> a`) must not make two agents share a
    // worktree. The pattern puts the name in the last part.
    let (Some(parent), Some(last)) = (rel.parent(), rel.file_name()) else {
        return Err(fail(format!("{} names no folder", rel.display())));
    };
    let path = resolve_new(&main.join(parent)).join(last);
    let real_common = fs::canonicalize(common).unwrap_or_else(|_| common.to_path_buf());
    if path.starts_with(&real_common) {
        return Err(fail(format!(
            "{} is inside the repository's git folder",
            path.display()
        )));
    }
    let real_tops: Vec<PathBuf> = tops
        .iter()
        .filter_map(|t| fs::canonicalize(t).ok())
        .collect();
    if real_tops.contains(&path) {
        return Ok((path, None));
    }
    // A new one only inside the folder that holds the main checkout, links
    // followed: a cloned repository's config (`../../x/{agent}`) or link
    // (`.worktrees -> /elsewhere`) can't send a checkout out of the
    // project. One the user made earlier keeps working, above.
    let home = main.parent().unwrap_or(&main).to_path_buf();
    let outside = |p: &Path| {
        fail(format!(
            "{} is outside the folder that holds the main checkout",
            p.display()
        ))
        .with_hint(
            "keep `orchestration.worktree` inside the checkout or beside it, with no link out",
        )
    };
    if !path.starts_with(&home) {
        return Err(outside(&path));
    }
    // Every registered worktree where it is or would be, a missing one too
    // (its folder deleted, never pruned; review of c302af0).
    let located: Vec<PathBuf> = tops.iter().map(|t| resolve_new(t)).collect();
    // Never inside another worktree but the main checkout (which holds
    // `.worktrees`), nor holding one: two agents' writable folders never
    // overlap (review of 9915a6f).
    if let Some(t) = located
        .iter()
        .find(|t| (**t != main && path.starts_with(t)) || t.starts_with(&path))
    {
        return Err(fail(format!(
            "{} would overlap the worktree {}",
            path.display(),
            t.display()
        ))
        .with_hint("change `orchestration.worktree` so agents' worktrees sit side by side"));
    }
    if fs::symlink_metadata(&path).is_ok() {
        return Err(fail(format!(
            "{} exists but isn't one of the repository's worktrees",
            path.display()
        )));
    }
    let branch = names.branch_for(agent);
    let valid = git_in(common, &["check-ref-format", "--branch", &branch])?;
    if !valid.status.success() {
        return Err(fail(format!(
            "{agent} can't name a git branch ({branch}); give the agent a plainer name"
        )));
    }
    let full = format!("refs/heads/{branch}");
    let exists = git_in(common, &["show-ref", "--verify", "--quiet", &full])?
        .status
        .success();
    // A new branch needs a base: read only, so a worker's plan checks it
    // too.
    let base = if exists || !(make || check_base) {
        None
    } else {
        Some(resolve_base(common, inputs)?)
    };
    if !make {
        return Ok((path, base));
    }
    let target = path.display().to_string();
    let out = match &base {
        None => git_in_within(
            common,
            &["worktree", "add", "--quiet", &target, &branch],
            WORKTREE_CREATE_LIMIT,
        )?,
        // The commit itself, never the ref, which may have moved since.
        Some(b) => git_in_within(
            common,
            &[
                "worktree",
                "add",
                "--quiet",
                "--no-track",
                "-b",
                &branch,
                &target,
                &b.commit,
            ],
            WORKTREE_CREATE_LIMIT,
        )?,
    };
    if !out.status.success() {
        return Err(fail(format!(
            "can't make the worktree {}: {}",
            path.display(),
            git_err(&out.stderr)
        )));
    }
    if let Ok(inside) = path.strip_prefix(&main)
        && let Some(rel) = inside.to_str()
    {
        exclude(common, &format!("/{}/", ignore_literal(rel)));
    }
    let made =
        fs::canonicalize(&path).map_err(|e| RunError::io("can't find the new worktree", e))?;
    // A link put in its way after the check above: refuse to use it.
    if !made.starts_with(&home) {
        return Err(outside(&made));
    }
    Ok((made, base))
}

/// A path as it will be: its existing part resolved, links included, and
/// the rest, which doesn't exist yet and so holds no link, taken as
/// written, `..` going up a level. A `..` that cancels every missing part
/// is back in an existing folder, so resolving resumes there (reviews of
/// 9915a6f and c302af0).
fn resolve_new(path: &Path) -> PathBuf {
    let mut cur = PathBuf::new();
    // Parts pushed that don't exist yet.
    let mut missing = 0usize;
    for c in path.components() {
        if missing == 0
            && let Ok(r) = fs::canonicalize(cur.join(c.as_os_str()))
        {
            cur = r;
            continue;
        }
        match c {
            Component::ParentDir => {
                cur.pop();
                missing = missing.saturating_sub(1);
            }
            Component::CurDir => {}
            other => {
                cur.push(other.as_os_str());
                missing += 1;
            }
        }
    }
    cur
}

/// `rel` as a gitignore pattern that matches only itself: every pattern
/// character escaped.
fn ignore_literal(rel: &str) -> String {
    rel.chars()
        .flat_map(|c| {
            let esc = matches!(c, '*' | '?' | '[' | ']' | '\\' | '!' | '#' | ' ');
            esc.then_some('\\').into_iter().chain(std::iter::once(c))
        })
        .collect()
}

/// Adds a line to the repository's `info/exclude` unless it's there: best
/// effort, since a worktree that shows as untracked is only noise.
fn exclude(common: &Path, line: &str) {
    let file = common.join("info").join("exclude");
    let text = fs::read_to_string(&file).unwrap_or_default();
    if text.lines().any(|l| l.trim() == line) {
        return;
    }
    let _ = fs::create_dir_all(common.join("info"));
    let sep = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .and_then(|mut f| f.write_all(format!("{sep}{line}\n").as_bytes()));
}

/// A checked install plan. Only `create` changes the repository.
#[derive(Debug)]
pub struct GraphPlan {
    pub path: PathBuf,
    root: PathBuf,
    common: PathBuf,
    main_ref: String,
    no_graph_commit: bool,
    /// Checkout mode with no main branch to make the graph checkout
    /// from: deferred, never refused (row 16: install needs no main).
    missing_main: bool,
}

impl GraphPlan {
    pub fn inspect(root: &Path, main_ref: &str) -> Result<Self, RunError> {
        let root = primary(root)?;
        let common =
            git::common_dir(&root).map_err(|e| RunError::io("can't find git folder", e))?;
        let records = identities(&root)?;
        let path = if records.is_empty() {
            plain_folder(&root.join(".worktrees"))?;
            root.join(".worktrees/graph")
        } else {
            registered_checkout(&root, &records)?
        };
        plain_folder(&path)?;
        let main_ref = main_ref.strip_prefix("refs/heads/").unwrap_or(main_ref);
        if main_ref == BRANCH {
            return Err(refused("mdkg-graph cannot also be the main branch"));
        }
        let unborn = !git::has_ref(&root, &format!("refs/heads/{main_ref}"));
        let missing_main =
            unborn && !git::no_commits(&root).map_err(|e| RunError::io("can't inspect HEAD", e))?;
        let config = format!("refs/heads/{main_ref}:.mdkg/config.json");
        let no_graph_commit = unborn || !object_exists(&root, &common, &config)?;
        if path.exists() {
            let checkout = mdkg_git::check_worktree_with_trust(
                &path,
                &mdkg_git::WorktreeTrust {
                    common: Some(common.clone()),
                    worktree: Some(path.clone()),
                },
            )
            .map_err(|e| RunError::io("can't check graph worktree", e))?;
            if !same_folder(&checkout.top, &path)? {
                return Err(identity_error(
                    "the graph must be the exact registered checkout",
                ));
            }
            mdkg_git::with_worktree_trust(
                &mdkg_git::WorktreeTrust {
                    common: Some(common.clone()),
                    worktree: Some(path.clone()),
                },
                || {
                    // Install may advance past a committed declaration error.
                    // Registration and checkout safety are checked before the update;
                    // graph identities are checked afterwards, before publication.
                    if let Some(status) = repair_checkout(path.clone(), &common)? {
                        return Err(status.error());
                    }
                    Ok(())
                },
            )?;
        } else {
            plan_agent_worktree(&common, "graph", main_ref, &names()?, &[])?;
            ignore_worktrees(&root, true)?;
        }
        Ok(Self {
            path,
            root,
            common,
            main_ref: main_ref.into(),
            no_graph_commit,
            missing_main,
        })
    }

    /// Whether create could fast-forward this checkout across a change to
    /// an ignore file governing the supplied repository-relative hook targets.
    /// Uses the install refresh preflight without changing repository state.
    pub fn would_refresh_ignores(&self, targets: &[&str]) -> Result<bool, RunError> {
        if self.missing_main || self.no_graph_commit || !self.path.exists() {
            return Ok(false);
        }
        mdkg_git::with_worktree_trust(
            &mdkg_git::WorktreeTrust {
                common: Some(self.common.clone()),
                worktree: Some(self.path.clone()),
            },
            || {
                let old = git::commit_of(&self.path, "HEAD")
                    .map_err(|e| RunError::io("can't read graph HEAD", e))?;
                let target = git::commit_of(&self.path, &format!("refs/heads/{}", self.main_ref))
                    .map_err(|e| RunError::io("can't read main", e))?;
                if old == target || preflight(&self.path, &old, &target, false)?.is_some() {
                    return Ok(false);
                }
                let mut paths = BTreeSet::from([PathBuf::from(".gitignore")]);
                for target in targets {
                    for parent in Path::new(target).ancestors().skip(1) {
                        paths.insert(parent.join(".gitignore"));
                    }
                }
                // info/exclude lives in the common Git directory, outside
                // both committed trees: a checkout refresh cannot change it.
                // Compare object IDs, including additions and removals,
                // and the entry's type: a regular file and a symlink with
                // the same blob are read differently (#15041). Executable-
                // mode changes alone are still ignored, not worktree bytes.
                let blobs = |revision| -> Result<BTreeMap<_, _>, RunError> {
                    let tree = tree_entries(&self.path, revision, &paths)?;
                    Ok(paths
                        .iter()
                        .filter_map(|path| {
                            let key = path.as_os_str().as_bytes();
                            tree.get(key).map(|entry| {
                                let link = entry.mode == "120000";
                                (
                                    key.to_vec(),
                                    (entry.kind.clone(), link, entry.object.clone()),
                                )
                            })
                        })
                        .collect())
                };
                Ok(blobs(&old)? != blobs(&target)?)
            },
        )
    }

    /// Create the graph checkout on its own branch. Undo never removes a
    /// worktree or branch, since either may contain subsequent user work.
    pub fn create(&self, dry_run: bool) -> Result<String, RunError> {
        let _lock = if dry_run {
            None
        } else {
            Some(graph_lock(&self.common)?)
        };
        // Recheck after the lock: another installer may have made it, or
        // main may have received its first commit since planning.
        let plan = Self::inspect(&self.root, &self.main_ref)?;
        if plan.missing_main {
            // `MDKG_MAIN_REF` comes before the config: naming the branch
            // there alone would change nothing.
            let name_it = if std::env::var_os(mdkg_git::MAIN_REF_ENV).is_some() {
                "`MDKG_MAIN_REF` names it in this environment: set it to an existing branch, \
                 or unset it and name one with `git config mdkg.mainRef <branch>`"
            } else {
                "name one with `git config mdkg.mainRef <branch>`"
            };
            if plan.path.exists() {
                // Not the move to the graph ref: it would start from this
                // checkout, which may be behind main's last graph.
                return Ok(format!(
                    "graph worktree: {} (kept, and it may be behind: there's no main branch {} \
                     to refresh it from; {name_it}, then run install again, before any move \
                     to the graph ref)",
                    plan.path.display(),
                    self.main_ref
                ));
            }
            // The move to the graph ref, which needs no main, is offered
            // by install only when it keeps the graph (#14187).
            return Ok(format!(
                "graph worktree deferred: there's no main branch {} to make it from; {name_it}",
                self.main_ref
            ));
        }
        if plan.no_graph_commit {
            return Ok(
                "graph worktree deferred: commit the initial graph, then run install again".into(),
            );
        }
        if plan.path.exists() {
            drop(_lock);
            return plan.with_refresh_note(
                format!("graph worktree: {} (kept)", plan.path.display()),
                dry_run,
            );
        }
        if dry_run {
            return Ok(format!(
                "would create graph worktree: {} on {BRANCH}",
                self.path.display()
            ));
        }
        ignore_worktrees(&self.root, false)?;
        agent_worktree(&self.common, "graph", &self.main_ref, &names()?)?;
        drop(_lock);
        plan.with_refresh_note(
            format!(
                "graph worktree: {} on {BRANCH}; launch with {} --root {} agents up",
                plan.path.display(),
                shell_word(BIN.as_str()),
                shell_word(&plan.path.to_string_lossy())
            ),
            false,
        )
    }

    fn with_refresh_note(&self, mut note: String, dry_run: bool) -> Result<String, RunError> {
        let _lock = if dry_run {
            None
        } else {
            Some(graph_lock(&self.common)?)
        };
        let current = Self::inspect(&self.root, &self.main_ref)?;
        if !same_folder(&current.path, &self.path)? {
            return Err(identity_error(
                "graph registration changed before install update",
            ));
        }
        let sync = mdkg_git::with_worktree_trust(
            &mdkg_git::WorktreeTrust {
                common: Some(self.common.clone()),
                worktree: Some(self.path.clone()),
            },
            || {
                // Only install can recover a refused graph by advancing to a
                // committed config correction. Ordinary sync keeps its strict
                // identity gate. Hold the same lock over update and publication.
                let sync = advance_checkout(&self.path, &self.main_ref, dry_run, false)?;
                let finalize = || -> Result<(), RunError> {
                    if let Some(status) = repair_checkout(self.path.clone(), &self.common)? {
                        return Err(status.error());
                    }
                    if !dry_run {
                        record_identities(&self.path)?;
                        ensure_graph_writable(&self.path)?;
                    }
                    Ok(())
                };
                finalize().map_err(|mut error| {
                    if sync.updated
                        && let Some(head) = &sync.head
                    {
                        error.message.push_str(&format!(
                            "; graph checkout was already updated to {head} before this refusal"
                        ));
                    }
                    error
                })?;
                Ok(sync)
            },
        )?;
        if let Some(update) = sync.note() {
            note.push_str("; ");
            note.push_str(&update);
        }
        Ok(note)
    }
}

fn names() -> Result<Names, RunError> {
    Names::new("mdkg-{agent}", ".worktrees/{agent}")
}

fn graph_lock(common: &Path) -> Result<File, RunError> {
    let file = graph_lock_file(common)?;
    wait_graph_lock(file, common, std::time::Duration::from_secs(60))
}

fn try_graph_lock(file: &File) -> Result<bool, RunError> {
    #[expect(clippy::disallowed_methods, reason = "locks the graph worktree")]
    let acquired = file.try_lock();
    match acquired {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(e)) => Err(RunError::io("can't lock graph worktree", e)),
    }
}

fn wait_graph_lock(
    file: File,
    common: &Path,
    timeout: std::time::Duration,
) -> Result<File, RunError> {
    let started = std::time::Instant::now();
    loop {
        if try_graph_lock(&file)? {
            return Ok(file);
        }
        let Some(remaining) = timeout
            .checked_sub(started.elapsed())
            .filter(|d| !d.is_zero())
        else {
            return Err(RunError::failure(
                "run.io_failed",
                format!(
                    "graph checkout busy: timed out waiting for {}",
                    common.join("mdkg/graph-worktree.lock").display()
                ),
            )
            .with_hint(
                "Let the active graph writer finish, then retry. Do not remove the lock file.",
            ));
        };
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(50)));
    }
}

fn graph_lock_file(common: &Path) -> Result<File, RunError> {
    let folder = common.join("mdkg");
    fs::create_dir_all(&folder).map_err(|e| RunError::io("can't create graph lock folder", e))?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(folder.join("graph-worktree.lock"))
        .map_err(|e| RunError::io("can't open graph lock", e))?;
    if !file.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1) {
        return Err(refused("graph lock must be a plain file with one link"));
    }
    Ok(file)
}

/// Holds off graph sync for the entire read/modify/commit operation. CLI
/// dispatch owns this guard; MCP mutations dispatch through the same CLI.
#[must_use = "keep this guard until the graph operation has finished"]
#[derive(Debug)]
pub struct GraphWriteGuard {
    _lock: File,
    held: Held,
}

/// A held guard: the thread that took it and its lock file's identity.
type Held = (std::thread::ThreadId, u64, u64);

/// The writers' locks this process holds through a [`GraphWriteGuard`].
/// flock locks on two open files of one lock file conflict even in one
/// process, so a read that runs inside a guarded write must not lock the
/// file again: it would wait on its own guard ([`holds_graph_writer`]).
static HELD: std::sync::Mutex<Vec<Held>> = std::sync::Mutex::new(Vec::new());

fn held_guards() -> std::sync::MutexGuard<'static, Vec<Held>> {
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Drop for GraphWriteGuard {
    fn drop(&mut self) {
        let mut held = held_guards();
        if let Some(i) = held.iter().position(|h| *h == self.held) {
            held.swap_remove(i);
        }
    }
}

/// Whether this thread holds, through a [`GraphWriteGuard`], the writers'
/// lock exclusive on the file `meta` describes. A read taken inside that
/// write is covered by the guard (no other writer or sync can run until
/// it drops), so it reads under the guard instead of locking again.
/// Another thread's guard doesn't count: it can drop mid-read.
pub fn holds_graph_writer(meta: &fs::Metadata) -> bool {
    let id = (std::thread::current().id(), meta.dev(), meta.ino());
    held_guards().contains(&id)
}

pub fn lock_graph_writer(root: &Path) -> Result<Option<GraphWriteGuard>, RunError> {
    if !is_graph_checkout(root)? {
        return Ok(None);
    }
    lock_checked(root, ensure_graph_writable).map(Some)
}

/// [`lock_graph_writer`] for a graph write dispatched on any interface:
/// `None` when this thread already holds the writers' lock, as the CLI's
/// dispatch does from before the command's first read, and the write runs
/// under that guard (locking again would wait on it). The freeze gate is
/// checked either way.
pub fn lock_graph_writer_unless_held(root: &Path) -> Result<Option<GraphWriteGuard>, RunError> {
    if !is_graph_checkout(root)? {
        return Ok(None);
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    let meta = graph_lock_file(&common)?
        .metadata()
        .map_err(|e| RunError::io("can't read graph lock", e))?;
    if holds_graph_writer(&meta) {
        ensure_graph_writable(root)?;
        return Ok(None);
    }
    lock_checked(root, ensure_graph_writable).map(Some)
}

/// [`lock_graph_writer`] for a commit of the files `named` (paths
/// relative to the graph checkout `root`): the checkout may hold tracked
/// changes, but only to those files. Any other freeze, or a tracked change
/// to any other path, refuses before the lock is taken and again once it's
/// held (`graph.checkout_dirty` names those paths).
pub fn lock_graph_for_commit(root: &Path, named: &[PathBuf]) -> Result<GraphWriteGuard, RunError> {
    if !is_graph_checkout(root)? {
        return Err(refused("a graph commit runs in the graph checkout"));
    }
    lock_checked(root, |root| writable_except(root, named))
}

/// Whether the graph checkout `root` is writable, tracked changes to the
/// files `named` aside.
fn writable_except(root: &Path, named: &[PathBuf]) -> Result<(), RunError> {
    // The states and paths only: the restore guidance is read only for a
    // refusal that shows it.
    let Some(status) = repair_status_with(root, false)? else {
        return Ok(());
    };
    if status.states.iter().any(|s| s != TRACKED_STATE) {
        return Err(repair_status(root)?.unwrap_or(status).error());
    }
    let other: Vec<String> = status
        .paths
        .iter()
        .filter(|p| !named.contains(p))
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    if other.is_empty() {
        return Ok(());
    }
    Err(RunError::new(
        crate::error::ErrorKind::Conflict,
        "graph.checkout_dirty",
        format!(
            "the graph checkout {} has tracked changes the commit doesn't name: {}",
            status.checkout.display(),
            other.join(", ")
        ),
    )
    .with_hint(format!(
        "Name every changed path, or restore the others first ({})",
        status_command(&status.checkout)
    )))
}

/// The graph-worktree lock, taken once `check` passes, and `check` again
/// once it's held: a sync may have changed the checkout meanwhile.
fn lock_checked(
    root: &Path,
    check: impl Fn(&Path) -> Result<(), RunError>,
) -> Result<GraphWriteGuard, RunError> {
    // Preserve immediate freeze diagnostics without creating lock state.
    check(root)?;
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    let lock = graph_lock(&common)?;
    let meta = lock
        .metadata()
        .map_err(|e| RunError::io("can't read graph lock", e))?;
    let held = (std::thread::current().id(), meta.dev(), meta.ino());
    held_guards().push(held);
    // From here the guard's drop forgets it, whatever fails.
    let guard = GraphWriteGuard { _lock: lock, held };
    // Sync may have changed the checkout while this writer waited.
    check(root)?;
    Ok(guard)
}

/// Result carried into a turn receipt. A stale graph does not block work.
#[derive(Debug, Clone, Default)]
pub struct GraphSync {
    pub head: Option<String>,
    pub updated: bool,
    pub reason: Option<String>,
}

impl GraphSync {
    /// Human-readable outcome for install notes or a supervisor's reporting
    /// channel. An up-to-date or unrelated checkout has nothing to report.
    pub fn note(&self) -> Option<String> {
        self.reason.clone().or_else(|| {
            self.updated
                .then(|| format!("graph synced to {}", self.head.as_deref().unwrap_or("HEAD")))
        })
    }
}

/// Best-effort automatic refresh for startup and between settled turns.
/// Callers report `note()` without ending an already-running supervisor.
/// Identity and freeze errors still stop this update, and retain their repair
/// guidance. Actual graph writers continue to use the strict writable gate.
pub fn refresh_graph(root: &Path, main_ref: &str, dry_run: bool) -> GraphSync {
    match sync_graph(root, main_ref, dry_run) {
        Ok(sync) => sync,
        Err(error) => GraphSync {
            reason: Some(format!(
                "graph not synced: {}{}",
                error.message,
                error.hint.map_or(String::new(), |hint| format!("; {hint}"))
            )),
            ..GraphSync::default()
        },
    }
}

fn output(root: &Path, args: &[&str]) -> Result<std::process::Output, RunError> {
    git::command(root)
        .args(args)
        .run(None)
        .map_err(|e| RunError::io("can't inspect graph", e))
}

/// Read the caller's own linked-worktree registration without following the
/// graph slot, which may alias an unrelated checkout or be unresolvable.
fn registered_graph(checkout: &git::Checkout, primary: &Path) -> Result<bool, RunError> {
    if checkout.git_dir == checkout.common {
        // An unpinned .git entry may lend the common directory to a different
        // folder. Only the actual primary gets the non-graph exemption.
        let expected = fs::metadata(primary)
            .map_err(|e| RunError::io("can't identify primary checkout", e))?;
        let actual = fs::metadata(&checkout.top)
            .map_err(|e| RunError::io("can't identify common-directory caller", e))?;
        if (expected.dev(), expected.ino()) != (actual.dev(), actual.ino()) {
            // A separate Git directory named .git makes Git infer its parent
            // as primary even when the caller is an independent checkout.
            // Require graph identity before treating that caller as damaged.
            match fs::metadata(primary.join(".worktrees/graph")) {
                Ok(graph) if (graph.dev(), graph.ino()) != (actual.dev(), actual.ino()) => {
                    return Ok(false);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(false);
                }
                _ => (),
            }
            return Err(refused(
                "a checkout using the common Git directory must be the primary checkout; repair its .git entry before writing",
            ));
        }
        return Ok(false);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(checkout.git_dir.join("gitdir"))
        .map_err(|e| RunError::io("can't read caller worktree registration", e))?;
    if !file.metadata().is_ok_and(|m| m.is_file() && m.len() <= CAP) {
        return Err(refused(
            "caller worktree registration must be a plain file at most 1 MiB",
        ));
    }
    let mut back = String::new();
    file.take(CAP + 1)
        .read_to_string(&mut back)
        .map_err(|e| RunError::io("can't read caller worktree registration", e))?;
    if back.len() as u64 > CAP {
        return Err(refused("caller worktree registration is over 1 MiB"));
    }
    registration_uses_graph(
        &checkout.git_dir.join(back.trim_end_matches(['\n', '\r'])),
        primary,
    )
}

// Resolve registration aliases one component at a time, remembering passage
// through the standard graph slot before following a link there. A final
// canonical path alone loses that information when the slot has been moved.
fn registration_uses_graph(path: &Path, primary: &Path) -> Result<bool, RunError> {
    let primary_meta =
        fs::metadata(primary).map_err(|e| RunError::io("can't inspect primary checkout", e))?;
    let graph = primary.join(".worktrees/graph");
    let mut path = path.to_path_buf();
    for _ in 0..64 {
        let mut at = PathBuf::new();
        let mut parts = path.components();
        let mut redirect = None;
        while let Some(part) = parts.next() {
            match part {
                std::path::Component::ParentDir => {
                    at.pop();
                }
                std::path::Component::CurDir => continue,
                other => at.push(other),
            }
            // Recognize the pending graph destination before a linked
            // .worktrees parent redirects traversal away from its spelling.
            let mut named = PathBuf::new();
            for component in at.join(parts.as_path()).components() {
                match component {
                    std::path::Component::ParentDir => {
                        named.pop();
                    }
                    std::path::Component::CurDir => (),
                    other => named.push(other),
                }
            }
            if named.starts_with(&graph) {
                return Ok(true);
            }
            let meta = fs::symlink_metadata(&at)
                .map_err(|e| RunError::io("can't inspect registration path", e))?;
            if meta.is_symlink() {
                let target = fs::read_link(&at)
                    .map_err(|e| RunError::io("can't read registration alias", e))?;
                redirect = Some(
                    at.parent()
                        .unwrap_or(Path::new("/"))
                        .join(target)
                        .join(parts.as_path()),
                );
                break;
            }
            if meta.is_dir() && (meta.dev(), meta.ino()) == (primary_meta.dev(), primary_meta.ino())
            {
                at = primary.to_path_buf();
            }
        }
        match redirect {
            Some(next) => path = next,
            None => return Ok(false),
        }
    }
    Err(refused("worktree registration has too many aliases"))
}

/// Identify the standard checkout before validating its layout. Canonical
/// path spelling changes when a parent is moved behind a link, so compare
/// the actual folder and Git directory identities instead.
fn unregistered_graph_checkout(root: &Path) -> Result<bool, RunError> {
    let checkout =
        git::check_worktree(root).map_err(|e| RunError::io("can't inspect caller checkout", e))?;
    let Some(primary) = known_primary(root)? else {
        // No managed standard graph can be located without a recorded
        // primary. This checked checkout remains an ordinary writable one.
        return Ok(false);
    };
    let graph = primary.join(".worktrees/graph");
    let plain_slot = fs::symlink_metadata(primary.join(".worktrees")).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(&graph).is_ok_and(|m| m.is_dir());
    // Plain slots are identified physically before inspecting registration
    // spelling, including case-only moves on case-insensitive filesystems.
    let physical = plain_slot && same_folder(&checkout.top, &graph)?;
    if !physical && !registered_graph(&checkout, &primary)? {
        // A linked registration changed to an unrelated path must still be
        // reciprocal, not a truncated or rewritten graph backlink.
        if checkout.git_dir != checkout.common {
            git::check_worktree(root)
                .map_err(|e| RunError::io("can't recheck independent checkout", e))?;
        }
        return Ok(false);
    }
    let expected = match fs::metadata(&graph) {
        Ok(meta) => meta,
        Err(e) => return Err(RunError::io("can't identify graph checkout", e)),
    };
    let actual = fs::metadata(&checkout.top)
        .map_err(|e| RunError::io("can't identify caller checkout", e))?;
    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
        return Err(refused(
            "registered graph checkout changed during inspection",
        ));
    }
    let at_graph = mdkg_git::check_worktree_with_trust(
        &graph,
        &mdkg_git::WorktreeTrust {
            common: Some(checkout.common.clone()),
            worktree: Some(checkout.top.clone()),
        },
    )
    .map_err(|e| RunError::io("can't identify graph Git directory", e))?;
    let actual_git = fs::metadata(&checkout.git_dir)
        .map_err(|e| RunError::io("can't identify caller Git directory", e))?;
    let graph_git = fs::metadata(&at_graph.git_dir)
        .map_err(|e| RunError::io("can't identify graph Git directory", e))?;
    if (actual_git.dev(), actual_git.ino()) != (graph_git.dev(), graph_git.ino()) {
        return Err(refused(
            "graph checkout Git directory changed during inspection",
        ));
    }
    Ok(true)
}

/// The durable record identifies managed checkouts even after a move or a
/// branch switch. Legacy layout detection is used only to refuse an absent
/// record, never to authorize a graph operation without one. The same
/// answer decides whether [`lock_graph_writer`] locks, so a writer that
/// asks it knows the graph writer's lock is what a dispatched command holds.
pub fn is_graph_checkout(root: &Path) -> Result<bool, RunError> {
    let checkout =
        git::check_worktree(root).map_err(|e| RunError::io("can't inspect caller checkout", e))?;
    let records = identities(root)?;
    let admin = admin_name(&checkout).ok();
    if records.iter().any(|r| Some(&r.admin) == admin.as_ref()) {
        let graph = registered_checkout(root, &records)?;
        if !same_folder(&graph, &checkout.top)? {
            return Err(identity_error(
                "the registered checkout differs from the caller",
            ));
        }
        check_identities(root, &records, false)?;
        return Ok(true);
    }
    if git::head(root).is_ok_and(|(_, b)| b == BRANCH) || unregistered_graph_checkout(root)? {
        return Err(identity_error(
            "missing or mismatched identity record for this checkout",
        ));
    }
    Ok(false)
}

/// Advance the standard graph checkout only when clean and behind main.
/// Other launcher checkouts are left alone. Git owns the ref, index and
/// checkout update; interrupted writes require operator repair, never replay.
pub fn sync_graph(root: &Path, main_ref: &str, dry_run: bool) -> Result<GraphSync, RunError> {
    if !is_graph_checkout(root)? {
        return Ok(GraphSync::default());
    }
    let root = git::toplevel(root).map_err(|e| RunError::io("can't find graph checkout", e))?;
    ensure_graph_writable(&root)?;
    let common = git::common_dir(&root).map_err(|e| RunError::io("can't find git folder", e))?;
    let _lock = if dry_run {
        None
    } else {
        let lock = graph_lock_file(&common)?;
        if !try_graph_lock(&lock)? {
            return Ok(GraphSync {
                reason: Some(
                    "graph not synced: a graph writer or another sync holds the checkout".into(),
                ),
                ..GraphSync::default()
            });
        }
        Some(lock)
    };
    // A second launcher or an operator may have changed it while we waited.
    ensure_graph_writable(&root)?;
    advance_checkout(&root, main_ref, dry_run, true)
}

/// Caller holds the graph lock and has checked registration and checkout state.
/// Install validates graph identities after this guarded update; ordinary sync
/// also validates them before calling it.
fn advance_checkout(
    root: &Path,
    main_ref: &str,
    dry_run: bool,
    identity: bool,
) -> Result<GraphSync, RunError> {
    let old = git::commit_of(root, "HEAD").map_err(|e| RunError::io("can't read graph HEAD", e))?;
    let main = format!(
        "refs/heads/{}",
        main_ref.strip_prefix("refs/heads/").unwrap_or(main_ref)
    );
    let target = git::commit_of(root, &main).map_err(|e| RunError::io("can't read main", e))?;
    let reason = preflight(root, &old, &target, identity)?;
    if dry_run && !identity {
        // A preview validates the exact target tree only if the guarded
        // update could proceed. A refused update still validates current HEAD.
        let reference = if reason.is_none() { &target } else { &old };
        check_identities_at(root, &identities(root)?, true, reference)?;
    }
    let mut result = GraphSync {
        head: Some(old.clone()),
        ..GraphSync::default()
    };
    if let Some(reason) = reason {
        result.reason = Some(format!("graph not synced: {reason} at {old}"));
    } else if target != old {
        if dry_run {
            result.reason = Some(format!("graph would fast-forward from {old} to {target}"));
        } else if let Some(reason) = if identity {
            advance_graph(root, &old, &target, |_| ())?
        } else {
            advance_with_identity(root, &old, &target, |_| (), merge, false)?
        } {
            result.reason = Some(format!("graph not synced: {reason} at {old}"));
        } else {
            result.head = Some(target);
            result.updated = true;
        }
    }
    Ok(result)
}

/// What [`sync_checkout`] did. Commits are full ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutSync {
    /// Main and the graph branch were at one commit already.
    InStep { head: String },
    /// The graph checkout fast-forwarded to main.
    GraphForwarded { from: String, to: String },
    /// Main fast-forwarded to the graph branch.
    MainForwarded { from: String, to: String },
    /// The two had diverged with no file changed on both sides: main was
    /// merged into the graph branch (`merge`), then main fast-forwarded to it.
    Merged {
        main: String,
        graph: String,
        merge: String,
    },
}

/// The subject of [`sync_checkout`]'s merge of main into the graph branch.
pub const SYNC_MERGE_SUBJECT: &str =
    "graph: merge main into mdkg-graph (no file changed on both sides)";

/// Keeps main (`main_ref`) and the graph checkout's branch on one line of
/// history, under the graph-worktree lock: fast-forwards whichever is
/// behind; when they've diverged and no file changed on both sides since
/// their merge base, merges main into the graph branch and fast-forwards
/// main to the merge. Never forces. Any file changed on both sides refuses
/// (`graph.checkout_diverged`), naming both heads and the files, and
/// changes nothing.
///
/// A branch a worktree has checked out moves by `git merge --ff-only` in
/// that worktree (git updates its files); a branch no worktree has checked
/// out moves by compare-and-swap of its ref. The merge's tree is computed
/// first as objects only (`git merge-tree --write-tree`), checked, then
/// committed (`git commit-tree`, the graph branch first) and both branches
/// fast-forwarded to it. Ancestry and changed files are read in-process.
///
/// With `only_mdkg`, main moves only when every file it would gain is
/// under `.mdkg/`: the files that differ between main and the commit or
/// merge tree it would move to are read under the same lock, before
/// anything is written, and
/// any other path refuses (`graph.checkout_outside_mdkg`, naming them) and
/// changes nothing. The graph branch taking main's files is never refused.
pub fn sync_checkout(
    root: &Path,
    main_ref: &str,
    only_mdkg: bool,
) -> Result<CheckoutSync, RunError> {
    let Some(_guard) = lock_graph_writer(root)? else {
        return Err(refused("a checkout sync runs in the graph checkout"));
    };
    let root = git::toplevel(root).map_err(|e| RunError::io("can't find graph checkout", e))?;
    let common = git::common_dir(&root).map_err(|e| RunError::io("can't find git folder", e))?;
    let main = format!(
        "refs/heads/{}",
        main_ref.strip_prefix("refs/heads/").unwrap_or(main_ref)
    );
    let m = git::commit_of(&root, &main).map_err(|e| RunError::io("can't read main", e))?;
    let g = git::commit_of(&root, "HEAD").map_err(|e| RunError::io("can't read graph HEAD", e))?;
    if m == g {
        return Ok(CheckoutSync::InStep { head: g });
    }
    if is_ancestor(&common, &g, &m)? {
        let synced = advance_checkout(&root, main_ref, false, true)?;
        if let Some(reason) = synced.reason {
            return Err(RunError::failure("io.write_failed", reason));
        }
        return Ok(CheckoutSync::GraphForwarded { from: g, to: m });
    }
    if is_ancestor(&common, &m, &g)? {
        if only_mdkg {
            only_under_mdkg(
                &main,
                &m,
                &g,
                &changed_names(&common, &Some(m.clone()), &g)?,
            )?;
        }
        forward_branch(&common, &main, &m, &g)?;
        return Ok(CheckoutSync::MainForwarded { from: m, to: g });
    }
    let base = merge_base(&common, &m, &g)?;
    let on_main = changed_names(&common, &base, &m)?;
    let on_graph = changed_names(&common, &base, &g)?;
    let both: Vec<&String> = on_main.intersection(&on_graph).collect();
    if base.is_none() || !both.is_empty() {
        let files = both
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(RunError::new(
            crate::error::ErrorKind::Conflict,
            "graph.checkout_diverged",
            format!(
                "main {m} and {BRANCH} {g} have diverged{}; changing nothing",
                if base.is_none() {
                    ", with no common history".to_owned()
                } else {
                    format!(" and both changed: {files}")
                }
            ),
        )
        .with_hint("Merge the two by hand, resolving the files both changed, then sync again."));
    }
    // The merge is computed first, as objects only (`merge-tree`), so
    // every check judges the tree main would take, and a refusal leaves
    // both branches, the graph checkout and its ORIG_HEAD as they were.
    let tree = merged_tree(&root, &main, &m, &g)?;
    if only_mdkg {
        only_under_mdkg(
            &main,
            &m,
            &format!("its merge with {BRANCH} {g} (tree {tree})"),
            &changed_names(&common, &Some(m.clone()), &tree)?,
        )?;
    }
    // Main must be able to take the merge before the merge is made: its
    // checkout's files where the merge writes are checked first, so a
    // failed sync changes nothing.
    main_can_forward(&common, &main, &m, &m, &tree)?;
    let made = output(
        &root,
        &[
            "commit-tree",
            &tree,
            "-p",
            &g,
            "-p",
            &m,
            "-m",
            SYNC_MERGE_SUBJECT,
        ],
    )?;
    let merge = String::from_utf8_lossy(&made.stdout).trim().to_owned();
    if !made.status.success() || merge.is_empty() {
        return Err(RunError::failure(
            "io.write_failed",
            format!(
                "git can't write the merge of main {m} into {BRANCH} {g}: {}; changing nothing",
                String::from_utf8_lossy(&made.stderr).trim()
            ),
        ));
    }
    // The graph branch takes only the checked merge, by fast-forward in its
    // checkout (git updates its files; a refusal writes nothing).
    forward_branch(&common, &format!("refs/heads/{BRANCH}"), &g, &merge)?;
    if let Err(failed) = forward_branch(&common, &main, &m, &merge) {
        // Put the graph branch back, so the sync changes nothing.
        let back = output(&root, &["reset", "--keep", "-q", &g]);
        let restored = back.as_ref().is_ok_and(|o| o.status.success())
            && git::commit_of(&root, "HEAD").is_ok_and(|head| head == g);
        let mut failed = failed;
        failed.message = if restored {
            format!(
                "{}; {BRANCH} was put back to {g}, and nothing changed",
                failed.message
            )
        } else {
            format!(
                "{}; {BRANCH} holds the merge {merge} and couldn't be put back to {g}",
                failed.message
            )
        };
        return Err(failed);
    }
    Ok(CheckoutSync::Merged {
        main: m,
        graph: g,
        merge,
    })
}

/// The tree of main (`main`, at `m`) merged into the graph branch at `g`,
/// as `git merge` would make it, written as objects only by `git
/// merge-tree --write-tree` (no ref, index or file changes). A merge
/// that doesn't come out clean (a rename on one side and a change on the
/// other) refuses (`graph.checkout_diverged`), naming its files.
fn merged_tree(root: &Path, main: &str, m: &str, g: &str) -> Result<String, RunError> {
    let out = output(
        root,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            g,
            m,
        ],
    )?;
    let mut fields = out.stdout.split(|b| *b == 0);
    let tree = fields
        .next()
        .map(|t| String::from_utf8_lossy(t).trim().to_owned())
        .unwrap_or_default();
    match out.status.code() {
        Some(0) if !tree.is_empty() => Ok(tree),
        Some(1) => {
            let mut files: Vec<String> = fields
                .take_while(|f| !f.is_empty())
                .map(|f| String::from_utf8_lossy(f).into_owned())
                .collect();
            files.dedup();
            Err(RunError::new(
                crate::error::ErrorKind::Conflict,
                "graph.checkout_diverged",
                format!(
                    "{main} {m} and {BRANCH} {g} have diverged and don't merge cleanly: {}; changing nothing",
                    files.join(", ")
                ),
            )
            .with_hint("Merge the two by hand, resolving those files, then sync again."))
        }
        code => Err(RunError::failure(
            "io.git_failed",
            format!(
                "git can't merge {main} {m} into {BRANCH} {g} (exit {}): {}",
                code.unwrap_or(-1),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        )),
    }
}

/// How many of the paths outside `.mdkg/` a refusal names; it counts the
/// rest.
const OUTSIDE_NAMED: usize = 50;

/// [`sync_checkout`]'s guard: refuses (`graph.checkout_outside_mdkg`) when
/// any of `gains`, the files main (`main`, at `m`) would gain by moving to
/// `to`, isn't under `.mdkg/`, naming them.
fn only_under_mdkg(
    main: &str,
    m: &str,
    to: &str,
    gains: &BTreeSet<String>,
) -> Result<(), RunError> {
    let outside: Vec<&str> = gains
        .iter()
        .map(String::as_str)
        .filter(|p| !p.starts_with(".mdkg/"))
        .collect();
    if outside.is_empty() {
        return Ok(());
    }
    let mut named = outside
        .iter()
        .take(OUTSIDE_NAMED)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if outside.len() > OUTSIDE_NAMED {
        named.push_str(&format!(", and {} more", outside.len() - OUTSIDE_NAMED));
    }
    Err(RunError::new(
        crate::error::ErrorKind::Conflict,
        "graph.checkout_outside_mdkg",
        format!(
            "{main} {m} would gain files outside .mdkg/ by moving to {to}: {named}; changing nothing"
        ),
    )
    .with_hint("Land those files on main through their own reviewed path, then sync again."))
}

/// Whether main's checkout, if a worktree has main checked out, can take
/// the changes from `base` to `graph` (a commit or a tree) by
/// fast-forward: none of
/// those paths holds a tracked change there, or untracked or ignored
/// content where an incoming file goes (`graph.checkout_blocked`).
fn main_can_forward(
    common: &Path,
    main: &str,
    m: &str,
    base: &str,
    graph: &str,
) -> Result<(), RunError> {
    let Some(top) = checkout_of(common, main)? else {
        return Ok(());
    };
    let blocked = |why: String| {
        RunError::new(
            crate::error::ErrorKind::Conflict,
            "graph.checkout_blocked",
            format!(
                "{main} in {} can't take the graph branch's changes: {why}; changing nothing",
                top.display()
            ),
        )
        .with_hint(format!(
            "Commit, move or remove what's in the way (git -C {} status), then sync again.",
            top.display()
        ))
    };
    let head = git::commit_of(&top, "HEAD").map_err(|e| RunError::io("can't read HEAD", e))?;
    if head != m {
        return Err(blocked(format!("its HEAD is {head}, not {m}")));
    }
    let changes = changed_paths(&top, base, graph)?;
    let read = git::checked_worktree(&top).map_or(Ok(None), |c| tracked_in_process(&c));
    let changed: Vec<PathBuf> = match read.map_err(|why| blocked(why.to_string()))? {
        Some(t) => t.staged.into_iter().chain(t.unstaged).collect(),
        None => names_from(output(
            &top,
            &["diff-index", "--name-only", "-z", "HEAD", "--"],
        )?)?,
    };
    let touched: Vec<String> = changes
        .iter()
        .filter(|c| changed.contains(&c.path))
        .map(|c| c.path.display().to_string())
        .collect();
    if !touched.is_empty() {
        return Err(blocked(format!(
            "tracked changes to {}",
            touched.join(", ")
        )));
    }
    paths_clear(&top, &changes).map_err(blocked)
}

/// A git read against the common folder, answered in-process where
/// [`mdkg_git::history::read`] can, else by git.
fn common_read(common: &Path, args: &[&str]) -> Result<(i32, Vec<u8>), RunError> {
    if let Some(out) =
        mdkg_git::history::read(common, args).map_err(|e| RunError::io("can't read history", e))?
    {
        return Ok((out.code, out.stdout));
    }
    let out = git::common_command(common)
        .args(args)
        .run(None)
        .map_err(|e| RunError::io("can't read history", e))?;
    Ok((out.status.code().unwrap_or(-1), out.stdout))
}

/// `git cat-file -e <full ref>:<path>`: whether the object that entry
/// names exists (a dangling gitlink doesn't), answered in-process through
/// [`mdkg_git::plumbing::answer`] where it can, else by git.
fn object_exists(root: &Path, common: &Path, spec: &str) -> Result<bool, RunError> {
    let answer = |args: &[&str]| {
        mdkg_git::plumbing::answer(common, args, None)
            .map_err(|e| RunError::io("can't inspect graph", e))
    };
    if let Some(entry) = answer(&["rev-parse", "--verify", "--quiet", spec])? {
        let id = String::from_utf8_lossy(&entry.stdout).trim().to_owned();
        if entry.code != 0 || id.is_empty() {
            return Ok(false);
        } else if let Some(found) = answer(&["cat-file", "-e", &id])? {
            return Ok(found.code == 0);
        }
    }
    Ok(output(root, &["cat-file", "-e", spec])?.status.success())
}

/// Whether the commit `a` is in the history of `b`.
fn is_ancestor(common: &Path, a: &str, b: &str) -> Result<bool, RunError> {
    let code = common_read(common, &ancestor_args(a, b))?.0;
    ancestor_status(Some(code)).ok_or_else(|| {
        RunError::failure(
            "io.git_failed",
            format!("git can't tell whether {a} is in {b}'s history (exit {code})"),
        )
    })
}

/// The merge base of `a` and `b`, or `None` when they share no history.
fn merge_base(common: &Path, a: &str, b: &str) -> Result<Option<String>, RunError> {
    let (code, out) = common_read(common, &["merge-base", "--end-of-options", a, b])?;
    match code {
        0 => Ok(Some(String::from_utf8_lossy(&out).trim().to_owned())),
        1 => Ok(None),
        code => Err(RunError::failure(
            "io.git_failed",
            format!("git can't find the merge base of {a} and {b} (exit {code})"),
        )),
    }
}

/// The files that differ between the commits `base` (none: nothing to
/// compare) and `tip`.
fn changed_names(
    common: &Path,
    base: &Option<String>,
    tip: &str,
) -> Result<BTreeSet<String>, RunError> {
    let Some(base) = base else {
        return Ok(BTreeSet::new());
    };
    let (code, out) = common_read(
        common,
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
    )?;
    if code != 0 {
        return Err(RunError::failure(
            "io.git_failed",
            format!("git can't list what changed from {base} to {tip} (exit {code})"),
        ));
    }
    Ok(out
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|n| String::from_utf8_lossy(n).into_owned())
        .collect())
}

/// Moves the branch `name` (a full name) from `old` to `new`, a commit
/// whose history holds `old`. In a worktree that has it checked out, git
/// fast-forwards it there and updates the files; otherwise the ref moves
/// by compare-and-swap, in-process where it can.
fn forward_branch(common: &Path, name: &str, old: &str, new: &str) -> Result<(), RunError> {
    if let Some(top) = checkout_of(common, name)? {
        let head = git::commit_of(&top, "HEAD").map_err(|e| RunError::io("can't read HEAD", e))?;
        if head != old {
            return Err(RunError::failure(
                "io.write_failed",
                format!("{name} moved to {head} in {} while syncing", top.display()),
            ));
        }
        let out = output(
            &top,
            &[
                "-c",
                "merge.autoStash=false",
                "-c",
                "submodule.recurse=false",
                "merge",
                "--ff-only",
                "--no-overwrite-ignore",
                "--no-stat",
                "--no-progress",
                new,
            ],
        )?;
        if !out.status.success() {
            return Err(RunError::failure(
                "io.write_failed",
                format!(
                    "{name} in {} did not fast-forward to {new}: {}",
                    top.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            )
            .with_hint(format!("Inspect it with git -C {} status", top.display())));
        }
        return Ok(());
    }
    let moved = mdkg_git::plumbing::update_ref(
        common,
        name,
        Some(new),
        old,
        Some("graph sync-checkout: fast-forward"),
        None,
    )
    .map_err(|e| RunError::io(&format!("can't move {name}"), e))?;
    if moved == mdkg_git::plumbing::Updated::Git {
        let out = git::common_command(common)
            .args([
                "update-ref",
                "-m",
                "graph sync-checkout: fast-forward",
                name,
                new,
                old,
            ])
            .run(None)
            .map_err(|e| RunError::io(&format!("can't move {name}"), e))?;
        if !out.status.success() {
            return Err(RunError::failure(
                "io.write_failed",
                format!(
                    "{name} did not move from {old} to {new}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
    }
    Ok(())
}

/// The top of the worktree that has the branch `name` checked out, if
/// any: the primary checkout (its `HEAD` in the common folder) or a linked
/// one (`worktrees/<id>/HEAD`, its top the folder holding the `.git` file
/// its `gitdir` names).
fn checkout_of(common: &Path, name: &str) -> Result<Option<PathBuf>, RunError> {
    let names = |path: &Path| -> Result<bool, RunError> {
        match mdkg_git::read_capped(path, 4096) {
            Ok(text) => Ok(String::from_utf8_lossy(&text)
                .strip_prefix("ref:")
                .is_some_and(|t| t.trim() == name)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(RunError::io("can't read a worktree's HEAD", e)),
        }
    };
    if common.file_name().is_some_and(|n| n == ".git") && names(&common.join("HEAD"))? {
        return Ok(common.parent().map(Path::to_path_buf));
    }
    let worktrees = match fs::read_dir(common.join("worktrees")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RunError::io("can't list worktrees", e)),
    };
    for entry in worktrees {
        let dir = entry
            .map_err(|e| RunError::io("can't list worktrees", e))?
            .path();
        if !names(&dir.join("HEAD"))? {
            continue;
        }
        let gitdir = mdkg_git::read_capped(&dir.join("gitdir"), 4096)
            .map_err(|e| RunError::io("can't read a worktree's gitdir", e))?;
        let gitdir = PathBuf::from(String::from_utf8_lossy(&gitdir).trim());
        return Ok(gitdir.parent().map(Path::to_path_buf));
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdvancePhase {
    BeforeMerge,
    AfterMerge,
}

#[derive(Debug)]
struct Change {
    path: PathBuf,
    old: bool,
    incoming: bool,
}

fn changed_paths(root: &Path, old: &str, target: &str) -> Result<Vec<Change>, RunError> {
    let diff = output(
        root,
        &[
            "diff-tree",
            "-r",
            "--no-commit-id",
            "--no-renames",
            "--raw",
            "--no-abbrev",
            "-z",
            old,
            target,
        ],
    )?;
    if !diff.status.success() {
        return Err(RunError::failure(
            "io.read_failed",
            "can't compute graph sync paths",
        ));
    }
    let mut fields: Vec<&[u8]> = diff.stdout.split(|b| *b == 0).collect();
    if fields.last() == Some(&b"".as_slice()) {
        fields.pop();
    }
    if !fields.len().is_multiple_of(2) {
        return Err(refused("invalid changed-path output"));
    }
    let mut result = Vec::new();
    for pair in fields.chunks_exact(2) {
        let header =
            std::str::from_utf8(pair[0]).map_err(|_| refused("invalid graph tree entry"))?;
        let modes: Vec<&str> = header
            .trim_start_matches(':')
            .split_ascii_whitespace()
            .collect();
        let allowed = ["000000", "100644", "100755", "120000"];
        if modes.len() != 5 || !allowed.contains(&modes[0]) || !allowed.contains(&modes[1]) {
            return Err(refused(
                "graph sync does not change submodules or special tree entries",
            ));
        }
        let path = PathBuf::from(
            std::str::from_utf8(pair[1]).map_err(|_| refused("graph sync paths must be UTF-8"))?,
        );
        if path.components().any(
            |c| !matches!(c, std::path::Component::Normal(n) if !n.eq_ignore_ascii_case(".git")),
        ) || path.as_os_str().is_empty()
        {
            return Err(refused("invalid graph sync path"));
        }
        result.push(Change {
            path,
            old: modes[0] != "000000",
            incoming: modes[1] != "000000",
        });
    }
    Ok(result)
}

fn names_from(output: std::process::Output) -> Result<Vec<PathBuf>, RunError> {
    if !output.status.success() {
        return Err(RunError::failure(
            "io.read_failed",
            "can't inspect graph paths",
        ));
    }
    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(std::ffi::OsStr::from_bytes(p)))
        .collect())
}

/// Walk each component with lstat. A missing leaf under a symlink must
/// never be mistaken for an empty incoming path that Git may replace.
fn paths_clear(root: &Path, changes: &[Change]) -> Result<(), String> {
    paths_clear_in(root, changes, None)
}

/// [`paths_clear`] with the index's paths already read (`cached`), or read
/// from git when `None`.
fn paths_clear_in(
    root: &Path,
    changes: &[Change],
    cached: Option<&[PathBuf]>,
) -> Result<(), String> {
    let tracked = match cached {
        Some(cached) => cached.to_vec(),
        None => names_from(output(root, &["ls-files", "--cached", "-z"]).map_err(|e| e.message)?)
            .map_err(|e| e.message)?,
    };
    for change in changes.iter().filter(|c| c.incoming) {
        let mut relative = PathBuf::new();
        let mut parts = change.path.components().peekable();
        while let Some(part) = parts.next() {
            relative.push(part);
            let parent = parts.peek().is_some();
            let meta = match fs::symlink_metadata(root.join(&relative)) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => {
                    return Err(format!(
                        "incoming path {} could not be inspected",
                        relative.display()
                    ));
                }
            };
            if parent && !meta.is_dir() {
                return Err(format!(
                    "incoming parent {} is not a plain directory",
                    relative.display()
                ));
            }
            let tracked_here = if parent {
                tracked
                    .iter()
                    .any(|p| p.starts_with(&relative) && p != &relative)
            } else {
                change.old && tracked.contains(&relative) && (meta.is_file() || meta.is_symlink())
            };
            let ignored = git::command(root)
                .args(["check-ignore", "-q", "--"])
                .arg(&relative)
                .run(None)
                .map_err(|e| format!("can't inspect ignored path: {e}"))?;
            if !matches!(ignored.status.code(), Some(0 | 1)) {
                return Err("can't inspect ignored incoming paths".into());
            }
            if !tracked_here || ignored.status.success() {
                return Err(format!(
                    "incoming {} {} is existing ignored or untracked content",
                    if parent { "parent" } else { "path" },
                    relative.display()
                ));
            }
        }
    }
    Ok(())
}

/// Whether HEAD is on the graph branch at `commit`. HEAD's branch is
/// `git symbolic-ref -q HEAD`'s, chain followed ([`git::symbolic_ref`]);
/// what that refuses (a loop, a chain longer than git follows, a name
/// that isn't UTF-8) is no graph branch, as git's failed or other answer
/// was here.
fn expected_head(root: &Path, commit: &str) -> Result<bool, RunError> {
    let branch = git::symbolic_ref(root, "HEAD").ok().flatten();
    Ok(branch.as_deref() == Some("refs/heads/mdkg-graph")
        && git::commit_of(root, "HEAD").is_ok_and(|head| head == commit))
}

fn checkout_ready(root: &Path, identity: bool) -> Result<(), RunError> {
    if identity {
        return ensure_graph_writable(root);
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    if let Some(status) = repair_checkout(root.to_owned(), &common)? {
        return Err(status.error());
    }
    Ok(())
}

fn preflight(
    root: &Path,
    old: &str,
    target: &str,
    identity: bool,
) -> Result<Option<String>, RunError> {
    checkout_ready(root, identity)?;
    if !expected_head(root, old)? {
        return Ok(Some("branch or HEAD changed before fast-forward".into()));
    }
    let status = output(
        root,
        &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
    )?;
    if !status.status.success() {
        return Ok(Some("status unavailable".into()));
    }
    if !status.stdout.is_empty() {
        return Ok(Some("dirty".into()));
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    let code = common_read(&common, &ancestor_args(old, target))?.0;
    match ancestor_status(Some(code)) {
        Some(true) => (),
        Some(false) => return Ok(Some("diverged".into())),
        None => return Ok(Some("ancestry unavailable".into())),
    }
    let sparse = output(root, &["config", "--bool", "core.sparseCheckout"])?;
    if sparse.status.success() && String::from_utf8_lossy(&sparse.stdout).trim() == "true" {
        return Ok(Some(
            "fast-forward unavailable: sparse graph checkout requires a manual update".into(),
        ));
    }
    let changes = match changed_paths(root, old, target) {
        Ok(changes) => changes,
        Err(e) => return Ok(Some(format!("fast-forward unavailable: {}", e.message))),
    };
    Ok(paths_clear(root, &changes)
        .err()
        .map(|s| format!("fast-forward unavailable: {s}")))
}

fn merge(root: &Path, target: &str) -> Result<bool, RunError> {
    output(
        root,
        &[
            "-c",
            "merge.autoStash=false",
            "-c",
            "submodule.recurse=false",
            "merge",
            "--ff-only",
            "--no-overwrite-ignore",
            "--no-edit",
            "--no-stat",
            "--no-progress",
            target,
        ],
    )
    .map(|out| out.status.success())
}

fn advance_graph(
    root: &Path,
    old: &str,
    target: &str,
    probe: impl FnMut(AdvancePhase),
) -> Result<Option<String>, RunError> {
    advance_with(root, old, target, probe, merge)
}

fn advance_with(
    root: &Path,
    old: &str,
    target: &str,
    probe: impl FnMut(AdvancePhase),
    merge: impl FnMut(&Path, &str) -> Result<bool, RunError>,
) -> Result<Option<String>, RunError> {
    advance_with_identity(root, old, target, probe, merge, true)
}

fn advance_with_identity(
    root: &Path,
    old: &str,
    target: &str,
    mut probe: impl FnMut(AdvancePhase),
    mut merge: impl FnMut(&Path, &str) -> Result<bool, RunError>,
    identity: bool,
) -> Result<Option<String>, RunError> {
    if let Some(reason) = preflight(root, old, target, identity)? {
        return Ok(Some(reason));
    }
    probe(AdvancePhase::BeforeMerge);
    // Recheck at the mutation boundary. A branch switch in the remaining
    // window is a documented residual: Git may fast-forward that branch,
    // but loses no commits. The postflight reports it and writers freeze.
    if let Some(reason) = preflight(root, old, target, identity)? {
        return Ok(Some(reason));
    }
    let merged = merge(root, target);
    probe(AdvancePhase::AfterMerge);
    checkout_ready(root, identity)?;
    let expected = if matches!(merged, Ok(true)) {
        target
    } else {
        old
    };
    if !expected_head(root, expected)? {
        return Err(RunError::failure(
            "io.write_failed",
            format!(
                "graph sync postflight failed: HEAD or mdkg-graph changed; inspect with {}",
                status_command(root)
            ),
        ));
    }
    match merged {
        Ok(true) => Ok(None),
        // A refused merge with no damage does not freeze an intact checkout.
        Ok(false) => Ok(Some(
            "git merge --ff-only refused; checkout unchanged".into(),
        )),
        Err(error) => Err(error),
    }
}

/// Observed repair state. Only a crashed graph writer's journal restores
/// anything ([`journal::recover`]); this state never does.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct RepairStatus {
    pub checkout: PathBuf,
    /// Why graph writes are frozen (index lock, branch, flags or tracked changes).
    pub states: Vec<String>,
    /// Affected tracked paths, relative to the graph checkout.
    pub paths: Vec<PathBuf>,
    /// Operator guidance; starts with a read-only Git status command.
    pub guidance: Vec<String>,
    pub reason: String,
}

impl RepairStatus {
    fn error(&self) -> RunError {
        RunError::failure("io.write_failed", self.reason.clone()).with_hint(self.hint())
    }

    /// The guidance as one multi-line hint, the only way it's joined, for
    /// every caller: a line each, any newline left inside a line (data a
    /// line shows unquoted) escaped, so no path prints a line that reads
    /// as a step. Quoted paths are `$'...'` already (e2e B8, orchestrator
    /// #16197).
    pub fn hint(&self) -> String {
        self.guidance
            .iter()
            .map(|line| line.replace('\n', "\\u{a}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn status_command(root: &Path) -> String {
    format!("git -C {} status", shell_word(&root.to_string_lossy()))
}

/// A status read's mark that it read no graph config, since the graph
/// checkout it ran in needs repair and its config can't be trusted: the
/// listed fields of its data hold defaults, not the configuration, and
/// mean nothing.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct ConfigUnread {
    /// Why the config can't be trusted.
    pub reason: String,
    /// The fields left at defaults, by their JSON path (`agents[].policy`).
    pub unavailable: Vec<String>,
}

/// Repository-wide, read-only diagnostics. No graph config, lock acquisition,
/// index refresh, marker creation or recovery is needed to observe damage.
pub fn repair_status(root: &Path) -> Result<Option<RepairStatus>, RunError> {
    repair_status_with(root, true)
}

/// [`repair_status`], with its restore guidance only when `guidance` is
/// set ([`observe_checkout`]).
fn repair_status_with(root: &Path, guidance: bool) -> Result<Option<RepairStatus>, RunError> {
    // Validate the caller under its existing pins before deriving a sibling
    // checkout. Only that checked common directory may be inspected below.
    let common =
        git::common_dir(root).map_err(|e| RunError::io("can't inspect caller repository", e))?;
    let records = identities(root)?;
    if records.is_empty() {
        if let Some(primary) = known_primary(root)?
            && fs::symlink_metadata(primary.join(".worktrees/graph")).is_ok()
        {
            return Err(identity_error("missing graph identity record"));
        }
        // Missing records never authorize a role. The expected branch is
        // enough evidence to diagnose a missing record even after a move.
        for path in git::worktrees(root).map_err(|e| RunError::io("can't list worktrees", e))? {
            let on_graph = if same_folder(&path, root).unwrap_or(false) {
                // The caller was already checked under its own pins.
                // Re-pinning it here would replace that cached checkout and
                // force both this read and the next caller read to reopen it.
                git::head(root).is_ok_and(|(_, branch)| branch == BRANCH)
            } else {
                mdkg_git::with_worktree_trust(
                    &mdkg_git::WorktreeTrust {
                        common: Some(common.clone()),
                        worktree: Some(path.clone()),
                    },
                    || git::head(&path).is_ok_and(|(_, branch)| branch == BRANCH),
                )
            };
            if on_graph {
                return Err(identity_error(format!(
                    "missing graph identity record for {}",
                    path.display()
                )));
            }
        }
        return Ok(None);
    }
    let graph = registered_checkout(root, &records)?;
    let trust = mdkg_git::WorktreeTrust {
        common: Some(common.clone()),
        worktree: Some(graph.clone()),
    };
    mdkg_git::with_worktree_trust(&trust, || {
        check_identities(&graph, &records, false)?;
        observe_checkout(graph, &common, guidance)
    })
}

/// Ordinary diffs deliberately trust these flags, so they cannot establish
/// that every tracked path matches HEAD until the flags have been cleared.
fn flagged_index_paths(root: &Path) -> Result<Vec<PathBuf>, RunError> {
    let flags = output(root, &["ls-files", "--cached", "-v", "-z"])?;
    if !flags.status.success() {
        return Err(refused("can't read graph index flags"));
    }
    let mut paths = Vec::new();
    for entry in flags.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        if entry.len() < 3 || entry[1] != b' ' || !entry[0].is_ascii_alphabetic() {
            return Err(refused("invalid graph index flags"));
        }
        // Lowercase tags mark assume-unchanged; S/s marks skip-worktree.
        if entry[0].is_ascii_lowercase() || entry[0] == b'S' {
            paths.push(PathBuf::from(std::ffi::OsStr::from_bytes(&entry[2..])));
        }
    }
    Ok(paths)
}

fn repair_checkout(graph: PathBuf, common: &Path) -> Result<Option<RepairStatus>, RunError> {
    observe_checkout(graph, common, true)
}

/// [`repair_checkout`], with the restore guidance built only when
/// `guidance` is set: building it reads the checkout again, through git
/// (`check-ignore` for each changed path's folders), which a caller that
/// only needs the states and paths skips.
fn observe_checkout(
    graph: PathBuf,
    common: &Path,
    guidance: bool,
) -> Result<Option<RepairStatus>, RunError> {
    let checkout =
        git::check_worktree(&graph).map_err(|e| RunError::io("can't inspect graph checkout", e))?;
    if !same_folder(&checkout.top, &graph)? || !same_folder(&checkout.common, common)? {
        return Err(refused(
            ".worktrees/graph must be the exact checkout of the expected repository",
        ));
    }
    let mut states = Vec::new();
    let lock = checkout.git_dir.join("index.lock");
    let lock_exists = match fs::symlink_metadata(&lock) {
        Ok(_) => {
            states.push(INDEX_LOCK_STATE.into());
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(RunError::io("can't inspect graph index lock", e)),
    };
    let on_graph = mdkg_git::symbolic_ref(&graph, "HEAD")
        .map_err(|e| RunError::io("can't inspect graph", e))?
        .is_some_and(|head| head == "refs/heads/mdkg-graph");
    if !on_graph {
        states.push("HEAD is not refs/heads/mdkg-graph".into());
    }
    // Read in-process: the index against HEAD, the worktree against the
    // index, and the index flags, with no git started. A layout that read
    // doesn't cover is asked of git, as before; any other refusal is a state.
    let read = tracked_in_process(&checkout);
    if let Err(why) = &read {
        states.push(format!("Git cannot read tracked changes ({why})"));
    }
    let tracked = read.as_ref().ok().and_then(Option::as_ref);
    let mut paths = Vec::new();
    let git_diffs: &[Vec<&str>] = if !matches!(read, Ok(None)) {
        &[]
    } else {
        &[
            vec![
                "diff",
                "--no-renames",
                "--cached",
                "--name-only",
                "-z",
                "HEAD",
                "--",
            ],
            vec!["diff", "--no-renames", "--name-only", "-z", "--"],
        ]
    };
    if let Some(tracked) = tracked {
        paths.extend(tracked.staged.iter().cloned());
        paths.extend(tracked.unstaged.iter().cloned());
    }
    for args in git_diffs {
        match names_from(output(&graph, args)?) {
            Ok(changes) => paths.extend(changes),
            Err(_) => {
                states.push("Git cannot read tracked changes; inspect the index and HEAD".into())
            }
        }
    }
    if !paths.is_empty() {
        states.push(TRACKED_STATE.into());
    }
    let flags = match (&read, tracked) {
        (_, Some(tracked)) => Ok(tracked.flagged.clone()),
        (Ok(_), None) => flagged_index_paths(&graph),
        (Err(_), None) => Err(refused("the index flags weren't read")),
    };
    let flagged = match flags {
        Ok(flagged) => {
            if !flagged.is_empty() {
                states.push(
                    "index flags hide tracked changes (assume-unchanged or skip-worktree)".into(),
                );
                paths.extend(flagged.iter().cloned());
            }
            Some(flagged)
        }
        Err(_) => {
            states.push(
                "Git cannot read index flags; inspect the index before restoring paths".into(),
            );
            None
        }
    };
    paths.sort();
    paths.dedup();
    if states.is_empty() {
        return Ok(None);
    }
    let mut lines = Vec::new();
    if guidance {
        let guidance = &mut lines;
        let git = format!("git -C {}", shell_word(&graph.to_string_lossy()));
        guidance.extend([status_command(&graph), format!("{git} diff HEAD --")]);
        if lock_exists {
            guidance.push(format!("Only after confirming no Git process is running for this worktree, remove the leftover lock: rm -- {}",
                shell_word(&lock.to_string_lossy())));
        }
        if flagged.is_none() {
            guidance.push("Git cannot read index flags. Inspect the index manually and rerun doctor before switching branches or restoring paths.".into());
        } else if let Some(flagged) = flagged.filter(|f| !f.is_empty()) {
            if flagged.iter().any(|p| p.to_str().is_none()) {
                guidance.push("Non-UTF-8 index-flagged paths require manual review before clearing flags, switching branches or restoring files.".into());
            } else {
                let listed = flagged
                    .iter()
                    .map(|p| shell_word(&p.to_string_lossy()))
                    .collect::<Vec<_>>()
                    .join(" ");
                guidance.push("Save any wanted file contents outside this checkout first. Clear both flags with the following commands, then rerun doctor before switching branches or restoring paths.".into());
                // update-index applies only the last flag-selection option, so
                // clear the two independent bits in separate invocations.
                guidance.push(format!("Clear assume-unchanged: {git} --literal-pathspecs update-index --no-assume-unchanged -- {listed}"));
                guidance.push(format!("Clear skip-worktree: {git} --literal-pathspecs update-index --no-skip-worktree -- {listed}"));
            }
        } else if !on_graph {
            guidance.push(format!("Preserve any wanted edits first, then return to the graph branch: {git} switch --no-overwrite-ignore mdkg-graph; rerun doctor before restoring paths."));
        } else if paths.iter().any(|p| p.to_str().is_none()) {
            guidance.push(
                "Non-UTF-8 paths require manual review before restoring the index or files.".into(),
            );
        } else if !paths.is_empty() {
            let listed = paths
                .iter()
                .map(|p| shell_word(&p.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(" ");
            guidance.push(format!("Save any wanted tracked edits outside this checkout first. Then restore the index from HEAD: {git} --literal-pathspecs restore --source=HEAD --staged -- {listed}"));
            // Index-only restore leaves any newly added files untracked, rather
            // than deleting them. Only paths present in HEAD get a worktree restore.
            let head_paths = match &tracked {
                Some(tracked) => tracked.head.clone(),
                None => names_from(output(
                    &graph,
                    &["ls-tree", "-r", "--name-only", "-z", "HEAD"],
                )?)?,
            };
            let changes: Vec<_> = paths
                .iter()
                .filter(|p| head_paths.contains(p))
                .map(|p| Change {
                    path: p.clone(),
                    old: true,
                    incoming: true,
                })
                .collect();
            if !changes.is_empty() {
                let cached = tracked.as_ref().map(|t| t.cached.as_slice());
                match paths_clear_in(&graph, &changes, cached) {
                    Ok(()) => guidance.push(format!("After saving edits and restoring the index, restore the listed HEAD paths: {git} --literal-pathspecs restore --source=HEAD --worktree -- {}",
                        changes.iter().map(|c| shell_word(&c.path.to_string_lossy())).collect::<Vec<_>>().join(" "))),
                    Err(reason) => guidance.push(format!("Before restoring tracked files, move this collision aside without deleting it, then rerun doctor: {reason}")),
                }
            }
        }
        guidance.push("Untracked and ignored content is left in place; move any incoming-path collisions aside yourself before retrying sync.".into());
    }
    let reason = format!(
        "graph worktree needs repair: {}; checkout {}; paths: {}",
        states.join("; "),
        graph.display(),
        if paths.is_empty() {
            "(none)".into()
        } else {
            paths
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    Ok(Some(RepairStatus {
        checkout: graph,
        states,
        paths,
        guidance: lines,
        reason,
    }))
}

/// A state [`repair_checkout`] names for Git's index lock.
const INDEX_LOCK_STATE: &str = "leftover index.lock (or a Git operation still running)";
/// A state [`repair_checkout`] names for tracked changes against HEAD.
const TRACKED_STATE: &str = "tracked files or index do not match HEAD";

impl RepairStatus {
    /// Why the graph checkout's own config can't be trusted in this state,
    /// or `None` when it can: when the only damage is tracked changes, and
    /// every changed path is a Markdown file (a node, never the config or
    /// an agent definition). Git's index lock, a HEAD off the graph
    /// branch, hidden or unreadable index flags and an unreadable diff
    /// each leave the checkout's files unknown, so the config with them.
    pub fn untrusted_config(&self) -> Option<String> {
        let other: Vec<&str> = self
            .states
            .iter()
            .map(String::as_str)
            .filter(|s| *s != TRACKED_STATE)
            .collect();
        if !other.is_empty() {
            return Some(other.join("; "));
        }
        let changed: Vec<String> = self
            .paths
            .iter()
            .filter(|p| p.extension().is_none_or(|e| e != "md"))
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        (!changed.is_empty()).then(|| {
            format!(
                "tracked files other than Markdown nodes changed: {}",
                changed.join(", ")
            )
        })
    }

    /// Why a status read run in the checkout `caller` (its top folder;
    /// `None` when it can't be told) reads no graph config, or `None` when
    /// it reads it: only in the graph checkout itself, and only when its
    /// config can't be trusted ([`Self::untrusted_config`]). Another
    /// checkout reads its own config, which this damage doesn't touch. A
    /// caller that can't be told counts as the graph checkout.
    pub fn config_unread_in(&self, caller: Option<&Path>) -> Option<String> {
        let canonical = |p: &Path| fs::canonicalize(p).ok();
        let in_graph = caller.is_none_or(|top| {
            canonical(top).is_none() || canonical(top) == canonical(&self.checkout)
        });
        self.untrusted_config().filter(|_| in_graph)
    }

    /// The repair state as a status read's warning (`graph.needs_repair`):
    /// the reason, the recovery commands as the hint, and each path,
    /// relative to the graph checkout the reason names, as a related
    /// location.
    pub fn warning(&self) -> mdkg_format::Diagnostic {
        let mut d = mdkg_format::Diagnostic::warning(
            mdkg_format::Code::GraphNeedsRepair,
            self.reason.clone(),
        )
        .with_hint(self.hint());
        d.related = self
            .paths
            .iter()
            .map(|p| mdkg_format::diag::Location {
                path: p.to_string_lossy().into_owned(),
                line: None,
            })
            .collect();
        d
    }

    /// The second warning of a status read that read no graph config
    /// (`why`, [`Self::config_unread_in`]), naming what it `left_out`.
    pub fn unread_warning(&self, why: &str, left_out: &str) -> mdkg_format::Diagnostic {
        mdkg_format::Diagnostic::warning(
            mdkg_format::Code::GraphNeedsRepair,
            format!(
                "the graph config was not read, since this graph checkout's files can't be \
                 trusted ({why}); left out: {left_out}"
            ),
        )
        .with_hint(self.hint())
    }

    /// Whether this freeze can be a graph writer's commit in progress, so
    /// a bounded wait may see it clear: only Git's index lock and tracked
    /// changes, and the changes only with the index lock or with the
    /// graph-worktree lock `held`. Hidden index flags, a HEAD off the
    /// graph branch or an unreadable index are no writer's: they refuse
    /// at once, as does tracked damage with neither lock.
    fn mid_commit(&self, held: bool) -> bool {
        let index_lock = self.states.iter().any(|s| s == INDEX_LOCK_STATE);
        self.states
            .iter()
            .all(|s| s == INDEX_LOCK_STATE || s == TRACKED_STATE)
            && (held || index_lock)
    }
}

/// One look at the graph checkout under the graph-worktree lock (taken
/// and let go, or found held): writable (`Ok(None)`), frozen in a way a
/// writer mid-commit leaves (`Ok(Some(held))`), or frozen in a way no
/// writer does, or an identity refusal (`Err`).
fn look_once(
    root: &Path,
    lock: &fs::File,
    held_checked: &mut bool,
) -> Result<Option<bool>, RunError> {
    // A held lock is looked under once: a freeze no writer leaves
    // still refuses at once, and after that the wait only sleeps.
    let (status, held) = if try_graph_lock(lock)? {
        let status = repair_status(root);
        lock.unlock()
            .map_err(|e| RunError::io("can't unlock graph worktree", e))?;
        (status?, false)
    } else if *held_checked {
        return Ok(Some(true));
    } else {
        *held_checked = true;
        (repair_status(root)?, true)
    };
    match status {
        None if held => Ok(Some(true)),
        None => Ok(None),
        // A crashed writer's change, put back ([`journal::recover`]).
        Some(status) if !held && journal::recover(root, &status)? => Ok(None),
        Some(status) if status.mid_commit(held) => Ok(Some(held)),
        Some(status) => Err(status.error()),
    }
}

/// [`ensure_graph_writable`], except that a freeze a graph writer
/// mid-commit leaves (Git's index lock, or tracked changes while the
/// graph-worktree lock is held) passes, for a caller that waits for it
/// once it has read its bound ([`wait_graph_writable`]). Every other
/// freeze and identity refusal fails at once, before the caller reads
/// anything of the graph.
pub fn ensure_graph_writable_or_mid_commit(root: &Path) -> Result<(), RunError> {
    if !is_graph_checkout(root)? {
        return Ok(());
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    let lock = graph_lock_file(&common)?;
    look_once(root, &lock, &mut false).map(|_| ())
}

/// [`ensure_graph_writable`], waiting up to `bound` for a graph writer to
/// finish. A writer holds the graph-worktree lock from its first read to
/// its last write, and what it leaves while it commits (Git's index lock,
/// staged files) clears before it lets go, so each try takes that lock and
/// checks under it: a held lock waits even while the checkout still looks
/// clean, and a checkout frozen by Git's index lock waits for it to clear.
/// Only those wait: a freeze no writer leaves (hidden index flags, a HEAD
/// off the graph branch, tracked changes with neither lock) and an
/// identity refusal fail at once, without waiting. One try finds a free
/// lock and a writable checkout at once, with no timer, so a caller with
/// nothing pending never waits. Returns how long it waited (`None` when
/// it didn't). At the bound a writable checkout goes ahead though the
/// lock is still held (nothing a writer left is in it), and a frozen one
/// fails with the last check's error, saying how long it waited. A zero
/// bound checks once, without the lock.
pub fn wait_graph_writable(
    root: &Path,
    bound: std::time::Duration,
) -> Result<Option<std::time::Duration>, RunError> {
    if bound.is_zero() || !is_graph_checkout(root)? {
        return ensure_graph_writable(root).map(|()| None);
    }
    let common = git::common_dir(root).map_err(|e| RunError::io("can't find git folder", e))?;
    let lock = graph_lock_file(&common)?;
    let started = std::time::Instant::now();
    let mut waited = false;
    let mut held_checked = false;
    let waited_for = |mut error: RunError| {
        error.message = format!(
            "{} (waited {} s for a graph writer to finish)",
            error.message,
            started.elapsed().as_secs()
        );
        error
    };
    loop {
        match look_once(root, &lock, &mut held_checked) {
            Ok(None) => return Ok(waited.then(|| started.elapsed())),
            Ok(Some(_)) => (),
            Err(error) if waited => return Err(waited_for(error)),
            Err(error) => return Err(error),
        }
        let Some(remaining) = bound
            .checked_sub(started.elapsed())
            .filter(|d| !d.is_zero())
        else {
            return match ensure_graph_writable(root) {
                Ok(()) => Ok(Some(started.elapsed())),
                Err(error) => Err(waited_for(error)),
            };
        };
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(50)));
        waited = true;
    }
}

/// Refuse writes through the graph checkout, leaving other checkouts usable.
/// A checkout a crashed graph writer left changed is put back first, under
/// the graph writer's lock, when its journal accounts for every change
/// ([`journal::recover`]); a writable checkout reads no journal.
pub fn ensure_graph_writable(root: &Path) -> Result<(), RunError> {
    if !is_graph_checkout(root)? {
        return Ok(());
    }
    match repair_status(root)? {
        Some(status) if journal::recover(root, &status)? => Ok(()),
        Some(status) => Err(status.error()),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_path_resolves_its_existing_part_and_takes_the_rest_as_written() {
        let base = fs::canonicalize(std::env::temp_dir())
            .expect("tmp")
            .join(format!("mdkg-resolve-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(base.join("repo/.git")).expect("mkdir");
        std::os::unix::fs::symlink(base.join("repo/.git"), base.join("link")).expect("link");
        assert_eq!(
            resolve_new(&base.join("repo/../repo/.git/new/x")),
            base.join("repo/.git/new/x")
        );
        assert_eq!(
            resolve_new(&base.join("link/new/../y")),
            base.join("repo/.git/y")
        );
        assert_eq!(resolve_new(&base.join("none/../repo")), base.join("repo"));
        // A link after a missing part that `..` cancels is followed.
        assert_eq!(
            resolve_new(&base.join("missing/../link/trees/w")),
            base.join("repo/.git/trees/w")
        );
        assert_eq!(
            resolve_new(&base.join("a/b/../../link")),
            base.join("repo/.git")
        );
        assert_eq!(resolve_new(&base.join("a/b/../c")), base.join("a/c"));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn an_ignore_pattern_matches_only_its_path() {
        assert_eq!(ignore_literal("src/wt-a"), "src/wt-a");
        assert_eq!(ignore_literal("w[1]/*x?"), "w\\[1\\]/\\*x\\?");
        assert_eq!(ignore_literal("!a #b"), "\\!a\\ \\#b");
    }

    /// Only tracked changes to Markdown nodes leave the graph checkout's
    /// config trusted; any other state, or any other changed file, doesn't.
    #[test]
    fn only_changed_markdown_nodes_leave_the_config_trusted() {
        let state = |states: &[&str], paths: &[&str]| RepairStatus {
            checkout: PathBuf::from("/repo/.worktrees/graph"),
            states: states.iter().map(|s| (*s).to_owned()).collect(),
            paths: paths.iter().map(PathBuf::from).collect(),
            guidance: Vec::new(),
            reason: String::new(),
        };
        let node = ".mdkg/work/task-held.md";
        assert_eq!(state(&[TRACKED_STATE], &[node]).untrusted_config(), None);
        let config = state(&[TRACKED_STATE], &[node, ".mdkg/config.json"]);
        assert!(
            config
                .untrusted_config()
                .is_some_and(|why| why.contains(".mdkg/config.json") && !why.contains(node))
        );
        for path in [".mdkg/agents/worker.json", ".mdkg/work/no-extension"] {
            assert!(
                state(&[TRACKED_STATE], &[path])
                    .untrusted_config()
                    .is_some()
            );
        }
        let locked = state(&[INDEX_LOCK_STATE, TRACKED_STATE], &[node]);
        assert_eq!(locked.untrusted_config().as_deref(), Some(INDEX_LOCK_STATE));
        assert!(
            state(&["HEAD is not refs/heads/mdkg-graph"], &[])
                .untrusted_config()
                .is_some()
        );
    }

    /// A quoted path's newline stays inside `$'...'`, and the hint keeps
    /// one line per step, any newline left inside a line escaped (e2e B8,
    /// orchestrator #16197).
    #[test]
    fn repair_guidance_keeps_a_path_s_newline_off_its_own_line() {
        let path = "/repo/a\nrun this forged step";
        assert_eq!(shell_word(path), "$'/repo/a\\nrun this forged step'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        // A backslash and ESC: `\\` and `\x1b` inside `$'...'`.
        assert_eq!(shell_word("a\\b\u{1b}"), "$'a\\\\b\\x1b'");
        let state = RepairStatus {
            checkout: PathBuf::from("/repo"),
            states: Vec::new(),
            paths: Vec::new(),
            guidance: vec![
                status_command(Path::new("/repo")),
                format!("remove {}", shell_word(path)),
                format!("look at {path}"),
            ],
            reason: String::new(),
        };
        let hint = state.hint();
        assert_eq!(hint.lines().count(), 3, "{hint}");
        assert!(
            !hint.lines().any(|l| l.starts_with("run this forged")),
            "{hint}"
        );
        assert!(
            hint.contains("remove $'/repo/a\\nrun this forged step'"),
            "{hint}"
        );
        assert!(
            hint.contains("look at /repo/a\\u{a}run this forged step"),
            "{hint}"
        );
    }

    use super::tracked::ASK_GIT;

    /// Repair status of `caller`, and how many processes it started.
    fn status_and_starts(caller: &Path, ask_git: bool) -> (String, u64) {
        ASK_GIT.with(|a| a.set(ask_git));
        mdkg_git::fresh_reads();
        // Every process this one starts, git or not.
        let before = mdkg_git::children::spawned();
        let status = format!("{:?}", repair_status(caller));
        let after = mdkg_git::children::spawned();
        ASK_GIT.with(|a| a.set(false));
        (status, after - before)
    }

    /// Repair status reads the checkout as git answered it, starting
    /// `starts` processes where the git read started more.
    #[track_caller]
    fn as_git_answered(caller: &Path, step: &str, starts: u64) -> String {
        let (git_answer, git_starts) = status_and_starts(caller, true);
        let (ours, ours_started) = status_and_starts(caller, false);
        assert_eq!(ours, git_answer, "{step}");
        assert_eq!(ours_started, starts, "{step}");
        assert!(
            starts == 0 || git_starts > starts,
            "{step}: git {git_starts}"
        );
        ours
    }

    #[test]
    fn repair_status_reads_the_checkout_in_process_as_git_answered_it() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, _, _) = setup();
            for (path, text) in [(".mdkg/work/a.md", "a\n"), (".mdkg/work/b.md", "b\n")] {
                fs::create_dir_all(graph.join(path).parent().expect("parent")).expect("dir");
                fs::write(graph.join(path), text).expect("node");
            }
            command(&graph, &["add", "."]);
            command(&graph, &["commit", "-qm", "nodes"]);

            // Clean: symbolic-ref, both diffs and ls-files -v, all in-process.
            let clean = as_git_answered(&graph, "clean", 0);
            assert!(clean.contains("Ok(None)"), "{clean}");

            // Dirty: an edit, a removal and a staged file. Its restore
            // guidance reads HEAD's and the index's paths in-process too;
            // only `check-ignore` still asks git, once for each part of
            // a.md's and b.md's paths that exists (five), after the one
            // hooks read a first git command makes.
            fs::write(graph.join(".mdkg/work/a.md"), "edited\n").expect("edit");
            fs::remove_file(graph.join(".mdkg/work/b.md")).expect("remove");
            fs::write(graph.join(".mdkg/work/c.md"), "c\n").expect("new");
            command(&graph, &["add", ".mdkg/work/c.md"]);
            let dirty = as_git_answered(&graph, "dirty", 6);
            assert!(
                dirty.contains("tracked files or index do not match HEAD"),
                "{dirty}"
            );

            // Flags: shown, and their paths listed.
            command(&graph, &["reset", "-q", "--hard"]);
            command(
                &graph,
                &["update-index", "--skip-worktree", ".mdkg/work/a.md"],
            );
            let flagged = as_git_answered(&graph, "flagged", 0);
            assert!(flagged.contains("index flags hide"), "{flagged}");
            command(
                &graph,
                &["update-index", "--no-skip-worktree", ".mdkg/work/a.md"],
            );

            // Mid-merge, on the graph branch.
            command(&graph, &["switch", "-q", "-c", "side"]);
            fs::write(graph.join(".mdkg/work/a.md"), "side\n").expect("side");
            command(&graph, &["commit", "-qam", "side"]);
            command(&graph, &["switch", "-q", "mdkg-graph"]);
            fs::write(graph.join(".mdkg/work/a.md"), "graph\n").expect("graph");
            command(&graph, &["commit", "-qam", "graph"]);
            let merge = std::process::Command::new("git")
                .args(["-C"])
                .arg(&graph)
                .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
                .args(["merge", "-q", "side"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("merge");
            assert!(!merge.status.success(), "a conflict");
            // `check-ignore` for .mdkg, work and a.md, and the hooks read.
            let merging = as_git_answered(&graph, "mid-merge", 4);
            assert!(merging.contains(".mdkg/work/a.md"), "{merging}");
            command(&graph, &["merge", "--abort"]);
            as_git_answered(&graph, "merge aborted", 0);

            // The repository's own attributes: a clean checkout whose stat
            // data is trusted still starts nothing. (A file that must be
            // read while attributes may convert it is git's to answer.)
            let info = root.0.join(".git/info");
            fs::create_dir_all(&info).expect("info");
            fs::write(info.join("attributes"), "*.md text\n").expect("attributes");
            std::thread::sleep(std::time::Duration::from_millis(1100));
            command(&graph, &["update-index", "--refresh", "-q"]);
            as_git_answered(&graph, "own attributes, clean", 0);
            fs::remove_file(info.join("attributes")).expect("no attributes");

            // A missing graph checkout: the same refusal, before any read
            // this moved in-process (locating the checkout that isn't
            // there still asks git, either way).
            fs::remove_dir_all(&graph).expect("remove checkout");
            let (missing, git_starts) = status_and_starts(&root.0, true);
            assert_eq!(
                status_and_starts(&root.0, false),
                (missing.clone(), git_starts)
            );
            assert!(missing.starts_with("Err("), "{missing}");
        });
    }

    /// CHANGES-A review 1 F4: a refusal that isn't a layout's (a link in
    /// the index's place) is a repair state of its own, and git is asked
    /// nothing: no diff and no flags read.
    #[test]
    fn repair_status_reports_a_refused_read_and_asks_git_nothing() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, _, _) = setup();
            let index = git::check_worktree(&graph)
                .expect("checked")
                .git_dir
                .join("index");
            let copy = root.0.join("index-copy");
            fs::copy(&index, &copy).expect("copy");
            fs::remove_file(&index).expect("rm");
            std::os::unix::fs::symlink(&copy, &index).expect("link");
            let (status, starts) = status_and_starts(&graph, false);
            assert!(status.contains("isn't a regular file"), "{status}");
            assert!(
                status.contains("Git cannot read tracked changes"),
                "{status}"
            );
            assert_eq!(starts, 0, "{status}");
        });
    }

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn command(root: &Path, args: &[&str]) -> String {
        let mut command = std::process::Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        let out = command
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("UTF-8").trim().into()
    }

    const CONFIG: &str = r#"{"schema_version":3,"format_version":"0.7","graph_id":"0192f3a0-0000-7000-8000-000000000000"}"#;

    fn setup() -> (Scratch, PathBuf, String, String) {
        let root = std::env::temp_dir().join(format!("mdkg-graph-race-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(root.join(".mdkg")).expect("graph");
        fs::write(root.join(".mdkg/config.json"), CONFIG).expect("config");
        command(&root, &["init", "-qb", "main"]);
        command(&root, &["add", ".mdkg"]);
        command(&root, &["commit", "-qm", "initial graph"]);
        GraphPlan::inspect(&root, "main")
            .expect("plan")
            .create(false)
            .expect("graph checkout");
        let graph = root.join(".worktrees/graph");
        let old = command(&graph, &["rev-parse", "HEAD"]);
        command(&graph, &["branch", "other", &old]);
        fs::write(root.join("new-main"), "new main content").expect("file");
        command(&root, &["add", "new-main"]);
        command(&root, &["commit", "-qm", "advance main"]);
        let target = command(&root, &["rev-parse", "HEAD"]);
        (Scratch(root), graph, old, target)
    }

    #[test]
    fn refresh_probe_is_read_only_and_uses_the_install_preflight() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, old, _) = setup();
            let plan = GraphPlan::inspect(&root.0, "main").expect("plan");
            let targets = [".codex/hooks.json"];
            assert!(
                !plan
                    .would_refresh_ignores(&targets)
                    .expect("unrelated change")
            );
            fs::write(
                root.0.join(".gitignore"),
                "/.worktrees/\n!/.codex/hooks.json\n",
            )
            .expect("ignore change");
            command(&root.0, &["add", ".gitignore"]);
            command(&root.0, &["commit", "-qm", "change ignore rules"]);
            let target = command(&root.0, &["rev-parse", "HEAD"]);
            let config = fs::read(root.0.join(".git/config")).expect("config");
            let index = fs::read(root.0.join(".git/worktrees/graph/index")).expect("index");
            assert!(plan.would_refresh_ignores(&targets).expect("preview"));
            assert!(
                plan.would_refresh_ignores(&targets)
                    .expect("repeat preview")
            );
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
            assert_eq!(
                fs::read(root.0.join(".git/config")).expect("config"),
                config
            );
            assert_eq!(
                fs::read(root.0.join(".git/worktrees/graph/index")).expect("index"),
                index
            );
            fs::write(graph.join("untracked"), "user content").expect("untracked");
            assert!(!plan.would_refresh_ignores(&targets).expect("dirty preview"));
            fs::remove_file(graph.join("untracked")).expect("remove fixture file");
            plan.create(false).expect("separate refresh");
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), target);
            assert!(
                !plan
                    .would_refresh_ignores(&targets)
                    .expect("already current")
            );
        });
    }

    #[test]
    fn refresh_probe_compares_ignore_blobs_on_the_hook_path() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, _, _, _) = setup();
            let plan = GraphPlan::inspect(&root.0, "main").expect("plan");
            let targets = [".opencode/plugins/mdkg/server.ts"];
            // Common excludes are not in either tree and cannot change in
            // a fast-forward. Existing rules are checked by the caller.
            fs::write(
                root.0.join(".git/info/exclude"),
                "!/.opencode/plugins/mdkg/server.ts\n",
            )
            .expect("common exclude");
            assert!(!plan.would_refresh_ignores(&targets).expect("same ignores"));
            for path in [
                ".opencode/.gitignore",
                ".opencode/plugins/.gitignore",
                ".opencode/plugins/mdkg/.gitignore",
            ] {
                let file = root.0.join(path);
                fs::create_dir_all(file.parent().expect("parent")).expect("folder");
                fs::write(&file, "# new rules\n").expect("ignore");
                command(&root.0, &["add", path]);
                command(&root.0, &["commit", "-qm", "add nested ignore"]);
                assert!(plan.would_refresh_ignores(&targets).expect("addition"));
                assert!(
                    !plan
                        .would_refresh_ignores(&[".codex/hooks.json"])
                        .expect("unrelated nested ignore")
                );
                plan.create(false).expect("refresh addition");
                command(&root.0, &["update-index", "--chmod=+x", path]);
                command(&root.0, &["commit", "-qm", "change mode only"]);
                assert!(!plan.would_refresh_ignores(&targets).expect("same blob"));
                fs::write(&file, "!server.ts\n").expect("changed rule");
                command(&root.0, &["add", path]);
                command(&root.0, &["commit", "-qm", "modify ignore"]);
                assert!(plan.would_refresh_ignores(&targets).expect("modification"));
                plan.create(false).expect("refresh modification");
                // A regular file turned into a symlink whose target text
                // is the same bytes: one blob, but read differently
                // (#15041). Back to a file the same way.
                let rule = fs::read(&file).expect("rule");
                let text = String::from_utf8(rule).expect("UTF-8");
                fs::remove_file(&file).expect("file");
                std::os::unix::fs::symlink(&text, &file).expect("link");
                command(&root.0, &["add", path]);
                command(&root.0, &["commit", "-qm", "ignore file to symlink"]);
                assert!(plan.would_refresh_ignores(&targets).expect("to a link"));
                plan.create(false).expect("refresh to a link");
                fs::remove_file(&file).expect("link");
                fs::write(&file, &text).expect("file again");
                command(&root.0, &["add", path]);
                command(&root.0, &["commit", "-qm", "ignore symlink to file"]);
                assert!(plan.would_refresh_ignores(&targets).expect("to a file"));
                plan.create(false).expect("refresh to a file");
                command(&root.0, &["rm", "-q", path]);
                command(&root.0, &["commit", "-qm", "remove ignore"]);
                assert!(plan.would_refresh_ignores(&targets).expect("removal"));
                plan.create(false).expect("refresh removal");
            }
        });
    }

    #[test]
    fn selected_config_trees_exclude_unrelated_entries_and_keep_blockers() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let root = Scratch(
                std::env::temp_dir().join(format!("mdkg-selected-tree-{}", uuid::Uuid::now_v7())),
            );
            fs::create_dir_all(root.0.join("unrelated/deep")).expect("unrelated");
            fs::write(root.0.join("unrelated/deep/config.json"), "unrelated")
                .expect("unrelated blob");
            let mut paths = Vec::new();
            // Enough argument bytes to cross a query batch boundary.
            for i in 0..100 {
                let path = PathBuf::from(format!(
                    "packages/{}-{i}/.mdkg/config.json",
                    "x".repeat(200)
                ));
                fs::create_dir_all(root.0.join(&path).parent().expect("parent")).expect("folder");
                fs::write(root.0.join(&path), CONFIG).expect("config");
                paths.push(path);
            }
            fs::create_dir_all(root.0.join("nested")).expect("nested");
            std::os::unix::fs::symlink("../unrelated", root.0.join("nested/linked")).expect("link");
            paths.push(PathBuf::from("nested/linked/.mdkg/config.json"));
            paths.push(PathBuf::from("missing/.mdkg/config.json"));
            command(&root.0, &["init", "-qb", "main"]);
            command(&root.0, &["add", "."]);
            command(&root.0, &["commit", "-qm", "selected trees"]);
            let revision = command(&root.0, &["rev-parse", "HEAD^{tree}"]);
            let tree = config_tree(&root.0, &revision, &paths).expect("selective index");
            assert!(tree.keys().all(|p| !p.starts_with(b"unrelated")));
            assert_eq!(tree.len(), 303); // packages + 100 triples + nested/link
            for path in &paths[..100] {
                assert!(config_object(&tree, path, false).expect("config").is_some());
            }
            assert!(
                config_object(&tree, &paths[100], false)
                    .expect_err("link parent")
                    .message
                    .contains("directory")
            );
            assert!(
                config_object(&tree, &paths[101], false)
                    .expect("absent child")
                    .is_none()
            );
            assert!(
                config_object(&tree, &paths[100], true)
                    .expect_err("subgraph symlink parent")
                    .message
                    .contains("directory")
            );
            // A selected directory stays one entry and cannot expand its children.
            let directory =
                config_tree(&root.0, &revision, &[PathBuf::from("unrelated")]).expect("directory");
            assert_eq!(directory.len(), 1);
            assert!(config_object(&directory, Path::new("unrelated"), false).is_err());
        });
    }

    /// `git ls-tree -t --full-tree <revision> -- <paths>`, parsed as the
    /// identity check read it before the read moved in-process.
    fn ls_tree_by_git(root: &Path, revision: &str, paths: &BTreeSet<PathBuf>) -> ConfigTree {
        let mut args = vec![
            "--literal-pathspecs",
            "ls-tree",
            "-t",
            "-z",
            "--full-tree",
            revision,
            "--",
        ];
        let names: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        args.extend(names.iter().map(String::as_str));
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(&args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("ls-tree");
        assert!(out.status.success(), "{out:?}");
        let mut tree = BTreeMap::new();
        for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let at = entry.iter().position(|b| *b == b'\t').expect("tab");
            let fields: Vec<_> = std::str::from_utf8(&entry[..at])
                .expect("UTF-8")
                .split_ascii_whitespace()
                .collect();
            tree.insert(
                entry[at + 1..].to_vec(),
                TreeEntry {
                    mode: fields[0].into(),
                    kind: fields[1].into(),
                    object: fields[2].into(),
                },
            );
        }
        tree
    }

    #[test]
    fn committed_trees_are_read_in_process_as_git_ls_tree_lists_them() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let root = Scratch(
                std::env::temp_dir().join(format!("mdkg-tree-read-{}", uuid::Uuid::now_v7())),
            );
            for (path, text) in [
                ("a/b/c/config.json", "{}"),
                ("a/b/other.md", "o"),
                ("a/file", "f"),
                ("top.json", "{}"),
                ("run.sh", "#!/bin/sh\n"),
            ] {
                fs::create_dir_all(root.0.join(path).parent().expect("parent")).expect("folder");
                fs::write(root.0.join(path), text).expect("file");
            }
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(root.0.join("run.sh"), fs::Permissions::from_mode(0o755))
                .expect("mode");
            std::os::unix::fs::symlink("a", root.0.join("linked")).expect("link");
            command(&root.0, &["init", "-qb", "main"]);
            command(&root.0, &["add", "."]);
            command(&root.0, &["commit", "-qm", "one"]);
            let head = command(&root.0, &["rev-parse", "HEAD"]);
            command(
                &root.0,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{head},sub"),
                ],
            );
            command(&root.0, &["commit", "-qm", "a submodule"]);
            let revision = command(&root.0, &["rev-parse", "HEAD^{tree}"]);
            for paths in [
                vec!["a/b/c/config.json"],
                vec!["a/b/c/missing.json", "a/missing/x", "missing"],
                vec![
                    "a/file/below",
                    "linked/b/c/config.json",
                    "sub/.mdkg/config.json",
                ],
                vec!["a/b", "top.json", "run.sh", "linked", "sub"],
                vec!["a"],
                vec!["a/b/c/config.json", "a/b/other.md", "top.json"],
            ] {
                let paths: BTreeSet<PathBuf> = paths.iter().map(PathBuf::from).collect();
                let ours = tree_entries(&root.0, &revision, &paths).expect("in-process");
                assert_eq!(
                    ours,
                    ls_tree_by_git(&root.0, &revision, &paths),
                    "{paths:?}"
                );
                // A commit names the same tree.
                let by_commit = tree_entries(&root.0, "HEAD", &paths).expect("by commit");
                assert_eq!(by_commit, ours, "{paths:?}");
            }
        });
    }

    #[test]
    fn config_path_limits_prevent_query_expansion() {
        for paths in [
            vec![
                PathBuf::from("a/config.json"),
                PathBuf::from("a/config.json/child"),
            ],
            vec![PathBuf::from("x".repeat(CONFIG_PATH_CAP + 1))],
            vec![PathBuf::from(format!(
                "{}config.json",
                "x/".repeat(CONFIG_DEPTH_CAP)
            ))],
        ] {
            assert!(config_paths(&paths).is_err(), "{paths:?}");
        }
        assert_eq!(
            config_paths(&[
                PathBuf::from("a/config.json"),
                PathBuf::from("a/config.json")
            ])
            .expect("deduplicated")
            .len(),
            1
        );
    }

    #[test]
    fn graph_declaration_limit_counts_aliases_before_deduplication() {
        let mut config: serde_json::Value = serde_json::from_str(CONFIG).expect("config");
        let workspaces = (0..MAX_DECLARATIONS - 1)
            .map(|i| (format!("alias{i}"), serde_json::json!({"path":"same"})))
            .collect::<serde_json::Map<_, _>>();
        config["workspaces"] = workspaces.into();
        assert_eq!(declared_configs(&config).expect("at limit").0.len(), 2);
        config["subgraphs"] = serde_json::json!({"external": {}});
        assert!(
            declared_configs(&config)
                .expect_err("over limit")
                .message
                .contains("1024")
        );
    }

    #[test]
    fn graph_config_batches_preserve_literal_paths_and_shared_objects() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let root = Scratch(
                std::env::temp_dir().join(format!("mdkg-config-batches-{}", uuid::Uuid::now_v7())),
            );
            fs::create_dir_all(root.0.join(".mdkg")).expect("root");
            let mut config: serde_json::Value = serde_json::from_str(CONFIG).expect("config");
            let mut workspaces = serde_json::Map::new();
            // Five distinct near-cap objects span multiple bounded content batches.
            for i in 0..5 {
                let path = format!("child[{i}]\nline");
                let folder = root.0.join(&path).join(".mdkg");
                fs::create_dir_all(&folder).expect("child");
                let child = serde_json::json!({"schema_version":3,"format_version":"0.7","graph_id":uuid::Uuid::now_v7().to_string(),"padding":" ".repeat(900_000)});
                fs::write(folder.join("config.json"), child.to_string()).expect("config");
                workspaces.insert(format!("child{i}"), serde_json::json!({"path":path}));
            }
            fs::create_dir_all(root.0.join("copy/.mdkg")).expect("copy");
            fs::copy(
                root.0.join("child[0]\nline/.mdkg/config.json"),
                root.0.join("copy/.mdkg/config.json"),
            )
            .expect("duplicate object");
            workspaces.insert("copy".into(), serde_json::json!({"path":"copy"}));
            config["workspaces"] = workspaces.into();
            fs::write(root.0.join(".mdkg/config.json"), config.to_string()).expect("root config");
            command(&root.0, &["init", "-qb", "main"]);
            command(&root.0, &["add", "."]);
            command(&root.0, &["commit", "-qm", "batched graphs"]);
            assert_eq!(graph_ids(&root.0).expect("bounded config batches").len(), 6);
        });
    }

    #[test]
    fn writer_lock_wait_is_bounded_and_retries_after_release() {
        let root =
            Scratch(std::env::temp_dir().join(format!("mdkg-lock-wait-{}", uuid::Uuid::now_v7())));
        let holder = graph_lock_file(&root.0).expect("holder");
        #[expect(
            clippy::disallowed_methods,
            reason = "simulates a graph worktree writer"
        )]
        holder.lock().expect("lock");
        let contender = graph_lock_file(&root.0).expect("contender");
        let error =
            wait_graph_lock(contender, &root.0, std::time::Duration::ZERO).expect_err("busy");
        assert_eq!(error.kind, crate::ErrorKind::Failure);
        assert_eq!(error.code, "run.io_failed");
        assert_eq!(error.kind.exit_code(), 4);
        assert!(error.message.contains("graph checkout busy"));
        assert!(
            error.message.contains(
                root.0
                    .join("mdkg/graph-worktree.lock")
                    .to_str()
                    .expect("path")
            )
        );
        assert!(
            error
                .hint
                .expect("retry guidance")
                .contains("Do not remove")
        );
        drop(holder);
        let contender = graph_lock_file(&root.0).expect("contender");
        wait_graph_lock(contender, &root.0, std::time::Duration::ZERO)
            .expect("available immediately");
    }

    #[test]
    fn refresh_skips_a_writer_and_resumes_after_the_guard_drops() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, old, target) = setup();
            assert!(
                lock_graph_writer(&root.0)
                    .expect("ordinary checkout")
                    .is_none()
            );
            let guard = lock_graph_writer(&graph)
                .expect("writer guard")
                .expect("graph");
            let skipped = refresh_graph(&graph, "main", false);
            assert!(!skipped.updated);
            assert!(
                skipped
                    .note()
                    .expect("busy note")
                    .contains("holds the checkout")
            );
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
            // The guard's thread holds the writers' lock; no other does,
            // and nothing does once it drops.
            let meta = fs::metadata(root.0.join(".git/mdkg/graph-worktree.lock")).expect("lock");
            assert!(holds_graph_writer(&meta));
            let elsewhere = std::thread::scope(|s| {
                s.spawn(|| holds_graph_writer(&meta))
                    .join()
                    .expect("thread")
            });
            assert!(!elsewhere);
            drop(guard);
            assert!(!holds_graph_writer(&meta));
            let synced = refresh_graph(&graph, "main", false);
            assert!(synced.updated, "{synced:?}");
            assert_eq!(synced.head.as_deref(), Some(target.as_str()));
        });
    }

    #[test]
    fn a_dispatched_write_locks_once_and_runs_under_the_dispatchers_guard() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, _, _) = setup();
            assert!(
                lock_graph_writer_unless_held(&root.0)
                    .expect("ordinary checkout")
                    .is_none()
            );
            // No guard yet: the write takes the lock itself.
            let own = lock_graph_writer_unless_held(&graph)
                .expect("writer guard")
                .expect("locked");
            let meta = fs::metadata(root.0.join(".git/mdkg/graph-worktree.lock")).expect("lock");
            assert!(holds_graph_writer(&meta));
            drop(own);
            assert!(!holds_graph_writer(&meta));
            // Under the dispatcher's guard it doesn't lock again, which
            // would wait on that guard, and the guard still holds after.
            let guard = lock_graph_writer(&graph)
                .expect("writer guard")
                .expect("graph");
            assert!(
                lock_graph_writer_unless_held(&graph)
                    .expect("under the guard")
                    .is_none()
            );
            assert!(holds_graph_writer(&meta));
            drop(guard);
            assert!(!holds_graph_writer(&meta));
        });
    }

    #[test]
    fn a_record_for_another_checkout_guides_the_caller_without_removing_it() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, _, _) = setup();
            let sibling = root.0.join("ordinary");
            command(
                &root.0,
                &["worktree", "add", sibling.to_str().expect("path"), "other"],
            );
            let records = identities(&sibling).expect("records");
            let error = check_identities(&sibling, &records, false).expect_err("wrong caller");
            assert!(error.message.contains("names worktree admin graph"));
            let hint = error.hint.expect("hint");
            // The hint names git's registration, which git records with
            // symlinks resolved (a symlinked TMPDIR, macOS's /var).
            let registered = fs::canonicalize(&graph).expect("graph path");
            assert!(hint.contains(registered.to_str().expect("graph path")));
            assert!(hint.contains("Run from that checkout instead"));
            assert!(!hint.contains("unset"));
        });
    }

    /// The fast-forward preflight reads HEAD's branch and the ancestry
    /// in-process (GITSPAWNS-SESSION): no git child for either, and a
    /// target outside the graph branch's history is "diverged".
    #[test]
    fn the_fast_forward_preflight_reads_head_and_ancestry_in_process() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, old, target) = setup();
            let before = mdkg_git::children::spawned_here();
            assert!(expected_head(&graph, &old).expect("head"));
            assert!(!expected_head(&graph, &target).expect("other commit"));
            let common = git::common_dir(&graph).expect("common");
            assert!(is_ancestor(&common, &old, &target).expect("ancestry"));
            assert_eq!(mdkg_git::children::spawned_here(), before, "no git child");
            let tree = command(&graph, &["rev-parse", "HEAD^{tree}"]);
            let orphan = command(&graph, &["commit-tree", &tree, "-m", "orphan"]);
            assert_eq!(
                preflight(&graph, &old, &orphan, false).expect("preflight"),
                Some("diverged".into())
            );
        });
    }

    /// HEAD naming the graph branch, itself a symbolic ref to another
    /// branch, is that other branch's, as `git symbolic-ref -q HEAD` says:
    /// the preflight refuses, and the other branch never moves (review 1
    /// F1; the chain is followed in mdkg_git::symbolic_ref).
    #[test]
    fn a_chained_head_is_the_branch_at_its_end_and_never_fast_forwarded() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, old, target) = setup();
            command(
                &graph,
                &["symbolic-ref", "refs/heads/mdkg-graph", "refs/heads/other"],
            );
            mdkg_git::fresh_reads();
            assert_eq!(
                command(&graph, &["symbolic-ref", "-q", "HEAD"]),
                "refs/heads/other"
            );
            assert!(!expected_head(&graph, &old).expect("chained head"));
            // The repair check, which reads HEAD's branch the same way,
            // refuses before the fast-forward's own check.
            let refused = preflight(&graph, &old, &target, false).expect_err("chained head");
            assert!(
                refused
                    .message
                    .contains("HEAD is not refs/heads/mdkg-graph"),
                "{refused:?}"
            );
            assert_eq!(command(&graph, &["rev-parse", "refs/heads/other"]), old);
        });
    }

    /// `cat-file -e <ref>:<path>` is whether the object the entry names
    /// exists: a dangling gitlink is absent, as git says (review 1 F2),
    /// answered in-process.
    #[test]
    fn a_dangling_gitlink_is_no_committed_object() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, _graph, _, _) = setup();
            let dangling = format!("160000,{},dangling", "1".repeat(40));
            command(
                &root.0,
                &["update-index", "--add", "--cacheinfo", &dangling],
            );
            command(&root.0, &["commit", "-qm", "dangling gitlink"]);
            mdkg_git::fresh_reads();
            let common = git::common_dir(&root.0).expect("common");
            let before = mdkg_git::children::spawned_here();
            let exists = |spec: &str| object_exists(&root.0, &common, spec).expect(spec);
            assert!(exists("refs/heads/main:.mdkg/config.json"));
            assert!(!exists("refs/heads/main:dangling"));
            assert!(!exists("refs/heads/main:absent"));
            assert_eq!(mdkg_git::children::spawned_here(), before, "no git child");
            let plan = GraphPlan::inspect(&root.0, "main").expect("plan");
            assert!(!plan.no_graph_commit);
        });
    }

    #[test]
    fn a_branch_switch_before_merge_is_refused_without_moving_either_branch() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, old, target) = setup();
            let error = advance_graph(&graph, &old, &target, |phase| {
                if phase == AdvancePhase::BeforeMerge {
                    command(&graph, &["switch", "-q", "other"]);
                }
            })
            .expect_err("wrong branch freezes writes");
            assert!(error.message.contains("HEAD is not"));
            assert_eq!(command(&graph, &["rev-parse", "mdkg-graph"]), old);
            assert_eq!(command(&graph, &["rev-parse", "other"]), old);
            assert!(!graph.join("new-main").exists());
        });
    }

    #[test]
    fn a_branch_switch_after_merge_is_reported_without_rollback() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, old, target) = setup();
            let error = advance_graph(&graph, &old, &target, |phase| {
                if phase == AdvancePhase::AfterMerge {
                    command(&graph, &["switch", "-q", "other"]);
                }
            })
            .expect_err("postflight freezes writes");
            assert!(error.message.contains("HEAD is not"));
            assert_eq!(command(&graph, &["rev-parse", "mdkg-graph"]), target);
            assert_eq!(command(&graph, &["rev-parse", "other"]), old);
            let status = repair_status(&graph).expect("status").expect("frozen");
            assert!(
                status
                    .guidance
                    .iter()
                    .any(|g| g.contains("switch --no-overwrite-ignore mdkg-graph"))
            );
            command(&graph, &["switch", "mdkg-graph"]);
            assert!(repair_status(&graph).expect("status").is_none());
        });
    }

    #[test]
    fn a_branch_switch_in_the_final_window_is_detected_and_loses_no_commits() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, old, target) = setup();
            let error = advance_with(
                &graph,
                &old,
                &target,
                |_| (),
                |root, target| {
                    command(root, &["switch", "-q", "other"]);
                    merge(root, target)
                },
            )
            .expect_err("postflight detects documented race");
            assert!(error.message.contains("HEAD is not"));
            assert_eq!(command(&graph, &["rev-parse", "mdkg-graph"]), old);
            assert_eq!(command(&graph, &["rev-parse", "other"]), target);
            assert!(repair_status(&graph).expect("status").is_some());
        });
    }

    #[test]
    fn a_concurrent_graph_commit_is_never_rewound() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, old, target) = setup();
            let reason = advance_graph(&graph, &old, &target, |phase| {
                if phase == AdvancePhase::BeforeMerge {
                    command(&graph, &["commit", "--allow-empty", "-qm", "other writer"]);
                }
            })
            .expect("safe skip")
            .expect("reason");
            assert!(reason.contains("HEAD changed"));
            let concurrent = command(&graph, &["rev-parse", "HEAD"]);
            assert_ne!(concurrent, old);
            assert_ne!(concurrent, target);
            assert_eq!(command(&graph, &["rev-parse", "HEAD^"]), old);
            assert!(repair_status(&graph).expect("status").is_none());
        });
    }

    #[test]
    fn a_refused_or_failed_merge_that_changed_nothing_does_not_freeze() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, old, target) = setup();
            let result = advance_with(&graph, &old, &target, |_| (), |_, _| Ok(false))
                .expect("safe refusal");
            assert!(result.expect("reason").contains("checkout unchanged"));
            assert!(
                advance_with(
                    &graph,
                    &old,
                    &target,
                    |_| (),
                    |_, _| Err(RunError::failure(
                        "io.write_failed",
                        "injected process failure"
                    ))
                )
                .is_err()
            );
            assert!(repair_status(&graph).expect("status").is_none());
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
            assert!(sync_graph(&graph, "main", false).expect("retry").updated);
        });
    }

    #[test]
    fn an_ignored_parent_symlink_is_never_replaced_by_checkout() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, old, _) = setup();
            fs::create_dir_all(root.0.join("ignored")).expect("directory");
            fs::write(root.0.join("ignored/incoming"), "incoming").expect("file");
            command(&root.0, &["add", "ignored/incoming"]);
            command(&root.0, &["commit", "-qm", "add nested path"]);
            fs::OpenOptions::new()
                .append(true)
                .open(root.0.join(".git/info/exclude"))
                .expect("exclude")
                .write_all(b"\nignored\n")
                .expect("ignore");
            let outside = root.0.join("outside");
            fs::create_dir(&outside).expect("outside");
            fs::write(outside.join("keep"), "keep").expect("unrelated");
            std::os::unix::fs::symlink(&outside, graph.join("ignored")).expect("link");
            assert!(command(&graph, &["status", "--porcelain"]).is_empty());
            let result = sync_graph(&graph, "main", false).expect("safe skip");
            assert!(
                result
                    .reason
                    .expect("reason")
                    .contains("not a plain directory")
            );
            assert_eq!(
                fs::read_link(graph.join("ignored")).expect("link preserved"),
                outside
            );
            assert_eq!(
                fs::read_to_string(outside.join("keep")).expect("outside"),
                "keep"
            );
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
        });
    }

    #[test]
    fn an_existing_ignored_parent_directory_or_file_blocks_an_absent_incoming_leaf() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            for directory in [true, false] {
                let (root, graph, old, _) = setup();
                fs::create_dir_all(root.0.join("ignored")).expect("directory");
                fs::write(root.0.join("ignored/incoming"), "incoming").expect("file");
                command(&root.0, &["add", "ignored/incoming"]);
                command(&root.0, &["commit", "-qm", "incoming path"]);
                fs::OpenOptions::new()
                    .append(true)
                    .open(root.0.join(".git/info/exclude"))
                    .expect("exclude")
                    .write_all(b"\nignored\n")
                    .expect("ignore");
                if directory {
                    fs::create_dir(graph.join("ignored")).expect("directory");
                } else {
                    fs::write(graph.join("ignored"), "keep").expect("file");
                }
                let result = sync_graph(&graph, "main", false).expect("skip");
                assert!(result.reason.expect("reason").contains("incoming parent"));
                assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
                if directory {
                    assert!(graph.join("ignored").is_dir());
                } else {
                    assert_eq!(
                        fs::read_to_string(graph.join("ignored")).expect("file"),
                        "keep"
                    );
                }
                assert!(repair_status(&graph).expect("status").is_none());
            }
        });
    }

    #[test]
    fn an_untracked_collision_is_skipped_without_freezing_or_overwriting() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, old, _) = setup();
            fs::write(graph.join("new-main"), "local content").expect("untracked");
            let result = sync_graph(&graph, "main", false).expect("skip");
            assert!(result.reason.expect("reason").contains("dirty"));
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
            assert_eq!(
                fs::read_to_string(graph.join("new-main")).expect("local"),
                "local content"
            );
            assert!(repair_status(&graph).expect("status").is_none());
        });
    }

    #[test]
    fn a_modified_path_does_not_follow_a_symlink_parent() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (fixture, graph, old, _) = setup();
            fs::write(fixture.0.join(".mdkg/config.json"), "new config").expect("main edit");
            command(&fixture.0, &["add", ".mdkg/config.json"]);
            command(&fixture.0, &["commit", "-qm", "modify nested path"]);
            let target = command(&fixture.0, &["rev-parse", "HEAD"]);
            let outside = fixture.0.join("outside");
            fs::create_dir(&outside).expect("outside");
            fs::write(outside.join("config.json"), "{}").expect("outside file");
            fs::rename(graph.join(".mdkg"), graph.join("saved-mdkg")).expect("move");
            std::os::unix::fs::symlink(&outside, graph.join(".mdkg")).expect("link");
            let changes = changed_paths(&graph, &old, &target).expect("paths");
            assert!(
                paths_clear(&graph, &changes)
                    .expect_err("reject parent")
                    .contains("parent .mdkg")
            );
            assert!(sync_graph(&graph, "main", false).is_err());
            assert_eq!(fs::read_link(graph.join(".mdkg")).expect("link"), outside);
            assert_eq!(
                fs::read_to_string(outside.join("config.json")).expect("outside"),
                "{}"
            );
        });
    }

    /// A checkout frozen while a writer commits under the graph-worktree
    /// lock is waited for, and writable once the writer lets go; a freeze
    /// nobody clears fails at the bound, saying it waited; a zero bound
    /// fails at once; a writable checkout doesn't wait. A held lock over a
    /// clean checkout is waited for too, and passed at the bound.
    #[test]
    fn a_frozen_checkout_is_waited_for_until_its_writer_lets_go_or_the_bound() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_fixture, graph, _old, _target) = setup();
            let wait = std::time::Duration::from_secs(10);
            assert_eq!(wait_graph_writable(&graph, wait).expect("writable"), None);
            let index_lock = git::check_worktree(&graph)
                .expect("checkout")
                .git_dir
                .join("index.lock");
            let common = git::common_dir(&graph).expect("common");
            // A writer mid-commit: its lock held, Git's index lock present.
            let holder = graph_lock_file(&common).expect("holder");
            #[expect(
                clippy::disallowed_methods,
                reason = "simulates a graph worktree writer"
            )]
            holder.lock().expect("lock");
            fs::write(&index_lock, b"a commit in progress").expect("index lock");
            let error =
                wait_graph_writable(&graph, std::time::Duration::ZERO).expect_err("no wait");
            assert_eq!(error.kind.exit_code(), 4);
            assert!(!error.message.contains("waited"), "{}", error.message);
            let writer = {
                let index_lock = index_lock.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    fs::remove_file(&index_lock).expect("commit ends");
                    drop(holder);
                })
            };
            let waited = wait_graph_writable(&graph, wait)
                .expect("writable after the writer")
                .expect("it waited");
            writer.join().expect("writer");
            assert!(
                waited >= std::time::Duration::from_millis(250),
                "{waited:?}"
            );
            // A leftover index lock with no writer: fails at the bound.
            fs::write(&index_lock, b"interrupted Git write").expect("index lock");
            let started = std::time::Instant::now();
            let error = wait_graph_writable(&graph, std::time::Duration::from_millis(300))
                .expect_err("still frozen");
            assert!(started.elapsed() >= std::time::Duration::from_millis(300));
            assert_eq!(error.kind.exit_code(), 4);
            assert!(error.message.contains("index.lock"), "{}", error.message);
            assert!(
                error.message.contains("waited 0 s for a graph writer"),
                "{}",
                error.message
            );
            fs::remove_file(&index_lock).expect("clean again");
            // A writer holding the lock before its first edit: a clean
            // checkout waits for it too.
            let holder = graph_lock_file(&common).expect("holder");
            #[expect(
                clippy::disallowed_methods,
                reason = "simulates a graph worktree writer"
            )]
            holder.lock().expect("lock");
            let writer = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                drop(holder);
            });
            let waited = wait_graph_writable(&graph, wait)
                .expect("writable after the writer")
                .expect("it waited for the lock");
            writer.join().expect("writer");
            assert!(
                waited >= std::time::Duration::from_millis(250),
                "{waited:?}"
            );
            // A lock held past the bound over a clean checkout: it goes
            // ahead at the bound, having waited.
            let holder = graph_lock_file(&common).expect("holder");
            #[expect(
                clippy::disallowed_methods,
                reason = "simulates a graph worktree writer"
            )]
            holder.lock().expect("lock");
            let waited = wait_graph_writable(&graph, std::time::Duration::from_millis(300))
                .expect("clean at the bound")
                .expect("it waited");
            assert!(
                waited >= std::time::Duration::from_millis(300),
                "{waited:?}"
            );
            drop(holder);
        });
    }

    /// Only a writer's freeze waits or passes the dispatch check: Git's
    /// index lock, or tracked changes under a held graph-worktree lock.
    /// Hidden index flags refuse at once, the lock held or not, and
    /// tracked changes with neither lock refuse at once too.
    #[test]
    fn a_freeze_no_writer_leaves_refuses_at_once_without_waiting() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_fixture, graph, _old, _target) = setup();
            let wait = std::time::Duration::from_secs(30);
            let common = git::common_dir(&graph).expect("common");
            let index_lock = git::check_worktree(&graph)
                .expect("checkout")
                .git_dir
                .join("index.lock");
            // Git's index lock alone may be a commit in progress.
            fs::write(&index_lock, b"a commit in progress").expect("index lock");
            ensure_graph_writable_or_mid_commit(&graph).expect("a writer's freeze passes");
            fs::remove_file(&index_lock).expect("commit ends");
            // Tracked changes with neither lock are no writer's.
            let config = graph.join(".mdkg/config.json");
            let committed = fs::read(&config).expect("config");
            fs::write(&config, b"{}").expect("edit");
            let error = ensure_graph_writable_or_mid_commit(&graph).expect_err("frozen");
            assert!(
                error.message.contains("do not match HEAD"),
                "{}",
                error.message
            );
            let started = std::time::Instant::now();
            let error = wait_graph_writable(&graph, wait).expect_err("frozen");
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            assert!(!error.message.contains("waited"), "{}", error.message);
            // The same changes under a held lock are a writer's.
            let holder = graph_lock_file(&common).expect("holder");
            #[expect(
                clippy::disallowed_methods,
                reason = "simulates a graph worktree writer"
            )]
            holder.lock().expect("lock");
            ensure_graph_writable_or_mid_commit(&graph).expect("a writer's staged files pass");
            drop(holder);
            fs::write(&config, &committed).expect("restore");
            // Hidden index flags refuse at once, even under a held lock.
            command(
                &graph,
                &["update-index", "--assume-unchanged", ".mdkg/config.json"],
            );
            let holder = graph_lock_file(&common).expect("holder");
            #[expect(
                clippy::disallowed_methods,
                reason = "simulates a graph worktree writer"
            )]
            holder.lock().expect("lock");
            let error = ensure_graph_writable_or_mid_commit(&graph).expect_err("flags");
            assert!(error.message.contains("index flags"), "{}", error.message);
            let started = std::time::Instant::now();
            let error = wait_graph_writable(&graph, wait).expect_err("flags");
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            assert!(error.message.contains("index flags"), "{}", error.message);
            drop(holder);
        });
    }

    #[test]
    fn a_leftover_git_index_lock_freezes_without_a_marker() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (fixture, graph, _old, _target) = setup();
            let lock = git::check_worktree(&graph)
                .expect("checkout")
                .git_dir
                .join("index.lock");
            fs::write(&lock, b"interrupted Git write").expect("lock");
            let before = fs::read(&lock).expect("lock bytes");
            let status = repair_status(&graph).expect("status").expect("frozen");
            assert!(status.reason.contains("index.lock"));
            assert!(status.guidance[0].ends_with(" status"));
            assert!(
                status
                    .guidance
                    .iter()
                    .any(|g| g.contains("no Git process is running"))
            );
            assert!(
                repair_status(&fixture.0)
                    .expect("primary diagnostic")
                    .is_some()
            );
            assert!(ensure_graph_writable(&fixture.0).is_ok());
            assert!(ensure_graph_writable(&graph).is_err());
            assert!(sync_graph(&graph, "main", true).is_err());
            assert!(GraphPlan::inspect(&fixture.0, "main").is_err());
            assert_eq!(fs::read(&lock).expect("unchanged"), before);
            fs::remove_file(lock).expect("operator removed stale lock");
            assert!(repair_status(&graph).expect("status").is_none());
            assert!(sync_graph(&graph, "main", false).expect("retry").updated);
        });
    }

    #[test]
    fn staged_and_unstaged_changes_that_cancel_still_freeze_the_index() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, _, _) = setup();
            fs::write(graph.join(".mdkg/config.json"), "staged").expect("change");
            command(&graph, &["add", ".mdkg/config.json"]);
            fs::write(graph.join(".mdkg/config.json"), CONFIG).expect("restore only worktree");
            let status = repair_status(&graph).expect("status").expect("frozen");
            assert_eq!(status.paths, vec![PathBuf::from(".mdkg/config.json")]);
        });
    }

    #[test]
    fn sparse_checkouts_are_skipped_without_checkout_writes() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_fixture, graph, old, _) = setup();
            command(&graph, &["config", "core.sparseCheckout", "true"]);
            let result = sync_graph(&graph, "main", false).expect("skip");
            assert!(
                result
                    .reason
                    .expect("reason")
                    .contains("sparse graph checkout")
            );
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
            assert!(!graph.join("new-main").exists());
        });
    }

    fn partial_checkout(root: &Path, target: &str) {
        // Exercise actual Git index and checkout writes, then fail before the
        // remaining path is written. HEAD has not advanced yet.
        command(root, &["read-tree", target]);
        command(
            root,
            &["checkout-index", "--force", "--", ".mdkg/config.json"],
        );
    }

    fn partial_setup() -> (Scratch, PathBuf, String, String) {
        let (root, graph, old, _) = setup();
        fs::write(root.0.join(".mdkg/config.json"), "{\"new\":true}").expect("new config");
        command(&root.0, &["add", ".mdkg/config.json"]);
        command(&root.0, &["commit", "-qm", "change config"]);
        let target = command(&root.0, &["rev-parse", "HEAD"]);
        (root, graph, old, target)
    }

    fn assert_frozen_and_repair(fixture: &Path, graph: &Path, old: &str) {
        assert_eq!(command(graph, &["rev-parse", "HEAD"]), old);
        assert_eq!(
            fs::read_to_string(graph.join(".mdkg/config.json")).expect("partial"),
            "{\"new\":true}"
        );
        assert!(!graph.join("new-main").exists(), "checkout did not finish");
        let status = repair_status(fixture).expect("read-only").expect("frozen");
        assert!(status.paths.contains(&PathBuf::from(".mdkg/config.json")));
        assert!(status.paths.contains(&PathBuf::from("new-main")));
        let before = command(graph, &["diff", "--cached", "--raw"]);
        assert!(ensure_graph_writable(graph).is_err());
        assert!(sync_graph(graph, "main", false).is_err());
        assert!(GraphPlan::inspect(fixture, "main").is_err());
        assert_eq!(command(graph, &["diff", "--cached", "--raw"]), before);
        // Later local files must survive both repeated diagnostics and the
        // documented, explicitly selected restore of tracked paths.
        command(graph, &["config", "core.excludesFile", "/dev/null"]);
        fs::OpenOptions::new()
            .append(true)
            .open(fixture.join(".git/info/exclude"))
            .expect("exclude")
            .write_all(b"\nlocal-cache\n")
            .expect("ignore");
        fs::write(graph.join("local-cache"), "ignored").expect("ignored");
        fs::write(graph.join("local-notes"), "untracked").expect("untracked");
        for guidance in status
            .guidance
            .iter()
            .filter(|g| g.contains("restore --source=HEAD"))
        {
            let cmd = guidance.split_once(": git ").expect("command").1;
            let restored = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("git {cmd}")])
                .status()
                .expect("operator restore");
            assert!(restored.success());
        }
        assert!(repair_status(fixture).expect("repaired").is_none());
        assert_eq!(
            fs::read_to_string(graph.join("local-cache")).expect("ignored"),
            "ignored"
        );
        assert_eq!(
            fs::read_to_string(graph.join("local-notes")).expect("untracked"),
            "untracked"
        );
        assert_eq!(
            fs::read_to_string(graph.join(".mdkg/config.json")).expect("restored"),
            CONFIG
        );
    }

    #[test]
    fn a_failed_partial_git_checkout_freezes_and_printed_commands_repair_it() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (fixture, graph, old, target) = partial_setup();
            let error = advance_with(
                &graph,
                &old,
                &target,
                |_| (),
                |root, target| {
                    partial_checkout(root, target);
                    Ok(false)
                },
            )
            .expect_err("partial checkout freezes");
            assert!(error.message.contains("graph worktree needs repair"));
            assert_frozen_and_repair(&fixture.0, &graph, &old);
        });
    }

    #[test]
    fn recovery_guidance_leaves_newly_staged_content_in_place() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (fixture, graph, _, _) = setup();
            fs::write(graph.join("added-file"), "wanted new data").expect("new file");
            command(&graph, &["add", "added-file"]);
            fs::write(graph.join(".mdkg/config.json"), "changed config").expect("tracked edit");
            let status = repair_status(&graph).expect("status").expect("frozen");
            for guidance in status
                .guidance
                .iter()
                .filter(|g| g.contains("restore --source=HEAD"))
            {
                let cmd = guidance.split_once(": git ").expect("command").1;
                assert!(
                    std::process::Command::new("/bin/sh")
                        .args(["-c", &format!("git {cmd}")])
                        .status()
                        .expect("restore")
                        .success()
                );
            }
            assert_eq!(
                fs::read_to_string(graph.join("added-file")).expect("new data preserved"),
                "wanted new data"
            );
            assert!(repair_status(&fixture.0).expect("status").is_none());
        });
    }

    #[test]
    fn an_unreadable_index_is_frozen_instead_of_assumed_clean() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_fixture, graph, _, _) = setup();
            let index = git::check_worktree(&graph)
                .expect("checkout")
                .git_dir
                .join("index");
            fs::write(&index, b"broken index").expect("simulate interrupted index write");
            let status = repair_status(&graph).expect("status").expect("frozen");
            assert!(status.reason.contains("Git cannot read tracked changes"));
            assert!(ensure_graph_writable(&graph).is_err());
            assert_eq!(fs::read(index).expect("untouched"), b"broken index");
        });
    }

    #[test]
    fn a_staged_deletion_and_untracked_recreation_never_get_worktree_restore_guidance() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (_root, graph, _, _) = setup();
            fs::write(graph.join("f"), "committed").expect("file");
            command(&graph, &["add", "f"]);
            command(&graph, &["commit", "-qm", "tracked fixture path"]);
            command(&graph, &["rm", "-q", "f"]);
            fs::write(graph.join("f"), "wanted untracked replacement").expect("replacement");
            let status = repair_status(&graph).expect("status").expect("frozen");
            assert!(
                !status
                    .guidance
                    .iter()
                    .any(|g| g.contains("--worktree -- f")),
                "{status:?}"
            );
            assert!(
                status
                    .guidance
                    .iter()
                    .any(|g| g.contains("move this collision aside")),
                "{status:?}"
            );
            assert_eq!(
                fs::read_to_string(graph.join("f")).expect("replacement"),
                "wanted untracked replacement"
            );
        });
    }

    #[test]
    fn a_pinned_sibling_can_read_graph_repair_without_losing_the_common_pin() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, old, _) = setup();
            let worker = root.0.join("sibling");
            command(
                &root.0,
                &[
                    "worktree",
                    "add",
                    "-qb",
                    "sibling",
                    worker.to_str().expect("path"),
                    &old,
                ],
            );
            fs::write(graph.join(".mdkg/config.json"), "partial config").expect("partial");
            for caller in [&root.0, &worker] {
                let pin = mdkg_git::WorktreeTrust {
                    common: Some(root.0.join(".git")),
                    worktree: Some(caller.clone()),
                };
                mdkg_git::with_worktree_trust(&pin, || {
                    let status = repair_status(caller)
                        .expect("pinned repository diagnostics")
                        .expect("frozen");
                    assert!(status.paths.contains(&PathBuf::from(".mdkg/config.json")));
                    assert_eq!(mdkg_git::WorktreeTrust::current(), pin);
                });
            }
            let wrong = mdkg_git::WorktreeTrust {
                common: Some(root.0.join("foreign.git")),
                worktree: Some(worker.clone()),
            };
            mdkg_git::with_worktree_trust(&wrong, || {
                assert!(
                    repair_status(&worker).is_err(),
                    "the caller's common pin stays authoritative"
                );
                assert_eq!(mdkg_git::WorktreeTrust::current(), wrong);
            });
        });
    }

    #[test]
    fn a_post_preflight_ignored_collision_is_preserved_by_git() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, old, target) = setup();
            fs::OpenOptions::new()
                .append(true)
                .open(root.0.join(".git/info/exclude"))
                .expect("exclude")
                .write_all(b"\nnew-main\n")
                .expect("ignore");
            let result = advance_with(
                &graph,
                &old,
                &target,
                |_| (),
                |root, target| {
                    fs::write(root.join("new-main"), "late ignored content")
                        .expect("racing writer");
                    merge(root, target)
                },
            )
            .expect("safe refusal");
            assert!(result.expect("reason").contains("checkout unchanged"));
            assert_eq!(
                fs::read_to_string(graph.join("new-main")).expect("preserved"),
                "late ignored content"
            );
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
            assert!(repair_status(&graph).expect("status").is_none());
        });
    }

    #[test]
    fn the_printed_branch_repair_preserves_ignored_content() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, old, target) = setup();
            assert!(merge(&graph, &target).expect("advance graph"));
            command(&graph, &["switch", "-q", "other"]);
            fs::OpenOptions::new()
                .append(true)
                .open(root.0.join(".git/info/exclude"))
                .expect("exclude")
                .write_all(b"\nnew-main\n")
                .expect("ignore");
            fs::write(graph.join("new-main"), "wanted ignored content").expect("ignored");
            let status = repair_status(&root.0)
                .expect("status")
                .expect("wrong branch");
            let guidance = status
                .guidance
                .iter()
                .find(|g| g.contains(" switch "))
                .expect("switch command");
            let cmd = guidance
                .split_once(": git ")
                .expect("command")
                .1
                .split(';')
                .next()
                .expect("switch");
            let run = || {
                std::process::Command::new("/bin/sh")
                    .args(["-c", &format!("git {cmd}")])
                    .output()
                    .expect("operator switch")
            };
            assert!(
                !run().status.success(),
                "switch must refuse the ignored collision"
            );
            assert_eq!(
                fs::read_to_string(graph.join("new-main")).expect("preserved"),
                "wanted ignored content"
            );
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
            fs::rename(graph.join("new-main"), root.0.join("saved-content")).expect("move aside");
            assert!(run().status.success());
            assert_eq!(command(&graph, &["rev-parse", "HEAD"]), target);
            assert!(repair_status(&root.0).expect("status").is_none());
            assert_eq!(
                fs::read_to_string(root.0.join("saved-content")).expect("saved"),
                "wanted ignored content"
            );
        });
    }

    #[test]
    fn a_symlinked_worktrees_parent_is_refused_before_inspecting_its_graph() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, _, _) = setup();
            let saved = root.0.join("saved-worktrees");
            fs::rename(root.0.join(".worktrees"), &saved).expect("move worktrees");
            std::os::unix::fs::symlink(&saved, root.0.join(".worktrees")).expect("parent link");
            fs::write(graph.join(".mdkg/config.json"), "partial config").expect("damage");
            let error = repair_status(&root.0).expect_err("never traverse parent link");
            assert!(
                error.message.contains(".worktrees must be a plain folder"),
                "{error:?}"
            );
            assert_eq!(
                fs::read_to_string(saved.join("graph/.mdkg/config.json")).expect("untouched"),
                "partial config"
            );
        });
    }

    #[test]
    fn graph_write_and_sync_guards_identify_the_checkout_through_parent_or_leaf_links() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            for parent in [true, false] {
                let (root, graph, old, _) = setup();
                let (entry, moved, actual) = if parent {
                    (
                        root.0.join(".worktrees"),
                        root.0.join("saved-worktrees"),
                        root.0.join("saved-worktrees/graph"),
                    )
                } else {
                    (
                        graph.clone(),
                        root.0.join("saved-graph"),
                        root.0.join("saved-graph"),
                    )
                };
                fs::rename(&entry, &moved).expect("move graph");
                std::os::unix::fs::symlink(&moved, &entry).expect("link");
                for caller in [&graph, &actual] {
                    assert!(
                        ensure_graph_writable(caller).is_err(),
                        "writer through {caller:?}"
                    );
                    assert!(
                        sync_graph(caller, "main", false).is_err(),
                        "sync through {caller:?}"
                    );
                }
                assert!(
                    ensure_graph_writable(&root.0).is_ok(),
                    "primary checkout remains usable"
                );
                assert_eq!(command(&actual, &["rev-parse", "HEAD"]), old);
                assert!(!actual.join("new-main").exists());
            }
        });
    }

    #[test]
    fn an_unresolvable_graph_link_does_not_block_independent_checkouts() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, old, _) = setup();
            let worker = root.0.join("worker");
            command(
                &root.0,
                &[
                    "worktree",
                    "add",
                    "-qb",
                    "worker",
                    worker.to_str().expect("path"),
                    &old,
                ],
            );
            let moved = root.0.join("saved-graph");
            fs::rename(&graph, &moved).expect("move graph");
            std::os::unix::fs::symlink(&graph, &graph).expect("unresolvable link");
            for caller in [&root.0, &worker] {
                ensure_graph_writable(caller).expect("independent checkout");
                assert!(
                    !sync_graph(caller, "main", false)
                        .expect("no graph sync")
                        .updated
                );
            }
            assert!(
                ensure_graph_writable(&moved).is_err(),
                "broken graph backlink must refuse"
            );
            assert!(sync_graph(&moved, "main", false).is_err());
            assert_eq!(
                fs::read_to_string(moved.join(".mdkg/config.json")).expect("untouched"),
                CONFIG
            );
        });
    }

    #[test]
    fn a_relative_graph_registration_keeps_the_same_write_guard() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, _, _) = setup();
            let checkout = git::check_worktree(&graph).expect("checkout");
            fs::write(
                checkout.git_dir.join("gitdir"),
                "../../../.worktrees/graph/.git\n",
            )
            .expect("relative backlink");
            ensure_graph_writable(&graph).expect("clean graph");
            fs::write(graph.join(".mdkg/config.json"), "partial config").expect("damage");
            assert!(ensure_graph_writable(&graph).is_err());
            assert!(ensure_graph_writable(&root.0).is_ok());
        });
    }

    #[test]
    fn a_case_only_git_move_cannot_skip_freeze_on_a_case_insensitive_filesystem() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, _, _) = setup();
            let upper = root.0.join(".worktrees/Graph");
            if !upper.exists() {
                eprintln!("not run: filesystem is case-sensitive");
                return;
            }
            let temporary = root.0.join(".worktrees/moving-graph");
            command(
                &root.0,
                &[
                    "worktree",
                    "move",
                    graph.to_str().expect("path"),
                    temporary.to_str().expect("path"),
                ],
            );
            command(
                &root.0,
                &[
                    "worktree",
                    "move",
                    temporary.to_str().expect("path"),
                    upper.to_str().expect("path"),
                ],
            );
            ensure_graph_writable(&upper).expect("clean case variant");
            let admin = git::check_worktree(&upper).expect("checkout").git_dir;
            fs::write(admin.join("index.lock"), "interrupted").expect("lock");
            assert!(
                ensure_graph_writable(&upper).is_err(),
                "case variant must freeze"
            );
            assert!(sync_graph(&upper, "main", false).is_err());
            let status = repair_status(&root.0).expect("status").expect("frozen");
            assert!(status.reason.contains("index.lock"));
            fs::remove_file(admin.join("index.lock")).expect("repair");
            ensure_graph_writable(&upper).expect("case variant thaws");
            GraphPlan::inspect(&root.0, "main").expect("install keeps case variant");
        });
    }

    #[test]
    fn an_alias_registration_cannot_hide_a_frozen_or_relocated_graph() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            for moved in [false, true] {
                let (root, graph, _, _) = setup();
                let checkout = git::check_worktree(&graph).expect("checkout");
                let alias = root.0.join("graph-alias");
                std::os::unix::fs::symlink(&graph, &alias).expect("alias");
                fs::write(
                    checkout.git_dir.join("gitdir"),
                    format!("{}\n", alias.join(".git").display()),
                )
                .expect("alias registration");
                fs::write(checkout.git_dir.join("index.lock"), "interrupted").expect("lock");
                let actual = if moved {
                    let actual = root.0.join("saved-graph");
                    fs::rename(&graph, &actual).expect("move");
                    std::os::unix::fs::symlink(&actual, &graph).expect("slot link");
                    actual
                } else {
                    graph.clone()
                };
                assert!(ensure_graph_writable(&actual).is_err());
                assert!(sync_graph(&actual, "main", false).is_err());
                ensure_graph_writable(&root.0).expect("independent primary");
            }
        });
    }

    #[test]
    fn a_graph_git_entry_retargeted_to_the_common_directory_cannot_skip_freeze() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            for link in [false, true] {
                let (root, graph, _, _) = setup();
                let entry = graph.join(".git");
                if link {
                    fs::remove_file(&entry).expect("remove pointer");
                    std::os::unix::fs::symlink(root.0.join(".git"), &entry).expect("linked common");
                } else {
                    fs::write(
                        &entry,
                        format!("gitdir: {}\n", root.0.join(".git").display()),
                    )
                    .expect("retargeted pointer");
                }
                let index = fs::read(root.0.join(".git/index")).expect("primary index");
                assert!(ensure_graph_writable(&graph).is_err(), "retargeted graph");
                assert!(sync_graph(&graph, "main", false).is_err());
                assert_eq!(
                    fs::read(root.0.join(".git/index")).expect("untouched primary index"),
                    index
                );
                ensure_graph_writable(&root.0).expect("actual primary still usable");
            }
        });
    }

    #[test]
    fn a_foreign_checkout_under_a_symlinked_parent_is_never_reported_as_our_graph() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, _, _, _) = setup();
            let (foreign, foreign_graph, _, _) = setup();
            fs::rename(root.0.join(".worktrees"), root.0.join("saved-worktrees"))
                .expect("move worktrees");
            std::os::unix::fs::symlink(foreign.0.join(".worktrees"), root.0.join(".worktrees"))
                .expect("foreign parent link");
            fs::write(foreign_graph.join(".mdkg/config.json"), "foreign edits").expect("damage");
            let error = repair_status(&root.0).expect_err("foreign graph");
            assert!(
                error.message.contains(".worktrees must be a plain folder"),
                "{error:?}"
            );
            assert_eq!(
                fs::read_to_string(foreign_graph.join(".mdkg/config.json")).expect("untouched"),
                "foreign edits"
            );
        });
    }

    #[test]
    fn a_plain_foreign_graph_checkout_is_refused_by_the_common_directory_pin() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (root, graph, _, _) = setup();
            fs::rename(&graph, root.0.join("saved-graph")).expect("move graph");
            fs::create_dir(&graph).expect("replacement");
            command(&graph, &["init", "-qb", "mdkg-graph"]);
            fs::write(graph.join("foreign"), "foreign content").expect("foreign");
            command(&graph, &["add", "foreign"]);
            command(&graph, &["commit", "-qm", "foreign repository"]);
            let error = repair_status(&root.0).expect_err("wrong common directory");
            assert!(error.message.contains("isn't the trusted one"), "{error:?}");
            assert_eq!(
                fs::read_to_string(graph.join("foreign")).expect("untouched"),
                "foreign content"
            );
        });
    }

    #[test]
    fn index_flags_freeze_hidden_changes_until_the_printed_flag_repair() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            for flag in ["--assume-unchanged", "--skip-worktree"] {
                let (root, graph, old, _) = setup();
                let relative = ".mdkg/config.json";
                command(&graph, &["update-index", flag, "--", relative]);
                if flag == "--assume-unchanged" {
                    fs::write(graph.join(relative), "wanted hidden edit").expect("modify");
                } else {
                    fs::remove_file(graph.join(relative)).expect("missing skip-worktree file");
                }
                assert!(
                    command(&graph, &["diff", "--name-only"]).is_empty(),
                    "ordinary diff hides {flag}"
                );
                let index = git::check_worktree(&graph)
                    .expect("checkout")
                    .git_dir
                    .join("index");
                let before = fs::read(&index).expect("index");
                let status = repair_status(&root.0)
                    .expect("status")
                    .expect("index flags freeze writes");
                assert!(status.reason.contains("index flags"), "{status:?}");
                assert_eq!(status.paths, vec![PathBuf::from(relative)]);
                assert!(ensure_graph_writable(&graph).is_err());
                assert!(sync_graph(&graph, "main", false).is_err());
                assert!(GraphPlan::inspect(&root.0, "main").is_err());
                assert_eq!(command(&graph, &["rev-parse", "HEAD"]), old);
                assert_eq!(fs::read(&index).expect("read-only diagnostics"), before);
                assert!(!graph.join("new-main").exists());
                assert!(
                    !status.guidance.iter().any(|g| g.contains(" restore ")),
                    "unhide paths and rerun doctor before any restore"
                );
                let commands: Vec<_> = status
                    .guidance
                    .iter()
                    .filter(|g| g.contains(" update-index "))
                    .collect();
                assert_eq!(commands.len(), 2);
                for guidance in commands {
                    let cmd = guidance.split_once(": git ").expect("command").1;
                    assert!(
                        std::process::Command::new("/bin/sh")
                            .args(["-c", &format!("git {cmd}")])
                            .status()
                            .expect("operator flag repair")
                            .success()
                    );
                }
                let revealed = repair_status(&root.0)
                    .expect("status")
                    .expect("ordinary diff now sees the damage");
                assert!(!revealed.reason.contains("index flags"), "{revealed:?}");
                assert!(revealed.paths.contains(&PathBuf::from(relative)));
                if flag == "--assume-unchanged" {
                    assert_eq!(
                        fs::read_to_string(graph.join(relative)).expect("preserved"),
                        "wanted hidden edit"
                    );
                } else {
                    assert!(!graph.join(relative).exists());
                }
            }
        });
    }

    #[test]
    fn index_flags_also_freeze_clean_files() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            for flag in ["--assume-unchanged", "--skip-worktree"] {
                let (root, graph, _, _) = setup();
                command(&graph, &["update-index", flag, "--", ".mdkg/config.json"]);
                let status = repair_status(&root.0)
                    .expect("status")
                    .expect("flags alone freeze writes");
                assert!(status.reason.contains("index flags"), "{status:?}");
                assert!(
                    !status
                        .reason
                        .contains("tracked files or index do not match HEAD"),
                    "{status:?}"
                );
            }
        });
    }
    const CRASH_TEST: &str = "MDKG_GRAPH_SYNC_CRASH_TEST";
    #[test]
    fn interrupted_sync_child() {
        let Some(data) = std::env::var_os(CRASH_TEST) else {
            return;
        };
        let (root, old, target): (PathBuf, String, String) =
            serde_json::from_str(&data.to_string_lossy()).expect("fixture");
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let _ = advance_with(
                &root,
                &old,
                &target,
                |_| (),
                |root, target| {
                    partial_checkout(root, target);
                    std::process::exit(77);
                },
            );
        });
        panic!("crash point not reached");
    }

    #[test]
    fn a_process_exit_mid_checkout_is_observed_without_any_journal() {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let (fixture, graph, old, target) = partial_setup();
            let mut child =
                std::process::Command::new(std::env::current_exe().expect("test binary"))
                    .args([
                        "--exact",
                        "install::worktree::tests::interrupted_sync_child",
                        "--nocapture",
                    ])
                    .env(
                        CRASH_TEST,
                        serde_json::to_string(&(&graph, &old, &target)).expect("fixture"),
                    )
                    .spawn()
                    .expect("child");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
            let exit = loop {
                if let Some(exit) = child.try_wait().expect("wait") {
                    break exit;
                }
                if std::time::Instant::now() > deadline {
                    child.kill().ok();
                    child.wait().ok();
                    panic!("crash child timed out");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            assert_eq!(exit.code(), Some(77));
            assert_frozen_and_repair(&fixture.0, &graph, &old);
            assert!(!fixture.0.join(".git/mdkg/graph-sync.json").exists());
        });
    }
}
