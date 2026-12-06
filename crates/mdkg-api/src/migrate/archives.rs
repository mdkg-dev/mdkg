//! Legacy archives: mdkg 0.6 kept each archive in its own folder under a
//! workspace's `archive/` folder, a sidecar `<name>.md` beside its ZIP
//! (`.mdkg/archive/<archive id>/<name>.md`). That's outside the folders a
//! graph's nodes live in (`core/`, `design/`, `work/`), so a migration that
//! only converts those leaves every archive out of the migrated graph.
//!
//! The migration keeps the sidecar and the ZIP exactly as they are and
//! writes the archive's node, with a new id and its 0.6 id as `legacy_id`,
//! under the workspace's `work/archive/`, at the sidecar's own path there
//! (`.mdkg/work/archive/<archive id>/<name>.md`). The node lists the
//! archive's folder in its `artifacts`.
//!
//! Each archive folder is checked as a unit before anything is planned, and
//! anything the migration can't convert exactly stops the plan
//! (`migrate.unsupported`): a folder with no sidecar or several, a sidecar
//! that's a link, sits under one, isn't UTF-8 or has no archive's
//! frontmatter, an id another node or archive has (ignoring case), or a
//! node path something already has, on disk too.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::path::Path;

use mdkg_format::{Code, frontmatter};
use mdkg_git::{Refusal, walk};
use mdkg_graph::GraphError;

use super::plan::NodeFile;

/// Where the node of the sidecar at `path` is written, for a workspace
/// whose folder is `folder` (with its trailing `/`): the sidecar's path
/// under `archive/`, under `work/archive/` instead. `None` for a path that
/// isn't a sidecar's: one markdown file in a folder of its own, directly
/// under `archive/`.
pub fn node_path(path: &str, folder: &str) -> Option<String> {
    let rest = path.strip_prefix(folder)?.strip_prefix("archive/")?;
    let (dir, name) = rest.split_once('/')?;
    (!dir.is_empty() && is_sidecar_name(name)).then(|| format!("{folder}work/archive/{rest}"))
}

fn is_sidecar_name(name: &str) -> bool {
    name.len() > ".md".len() && name.ends_with(".md") && !name.contains('/')
}

/// The folder holding the sidecar at `path`, with its trailing `/`.
pub fn folder_of(path: &str) -> &str {
    path.rfind('/').map_or(path, |i| &path[..=i])
}

/// Whether `path` (from the repository's top) lies in a workspace's
/// `archive/` folder (`dirs`: each workspace's folder, no trailing `/`),
/// whose files the migration keeps byte for byte.
pub fn in_archive(path: &str, dirs: &[String]) -> bool {
    dirs.iter()
        .any(|d| path.starts_with(&format!("{d}/archive/")))
}

/// The legacy archive sidecars among `tracked` (paths from the repository's
/// top), in each enabled workspace (`dirs`: alias and folder, as
/// [`super::gather::workspace_folders`] lists them), each archive folder
/// checked as a unit (the module's list). `taken` holds the
/// `<workspace>:<id>` of every node the graph already has, and `nodes`
/// their files.
pub fn sidecars(
    top: &Path,
    tracked: &[String],
    dirs: &[(String, String)],
    taken: &BTreeSet<String>,
    nodes: &[NodeFile],
) -> Result<Vec<NodeFile>, GraphError> {
    let mut ids: BTreeMap<String, String> = taken
        .iter()
        .map(|k| (k.to_lowercase(), format!("the node {k}")))
        .collect();
    // Every path a node or a tracked file has, case-folded: a node path
    // must clash with none, on a filesystem that ignores case too.
    let mut paths: BTreeSet<String> = nodes
        .iter()
        .map(|n| n.path.to_lowercase())
        .chain(tracked.iter().map(|p| p.to_lowercase()))
        .collect();
    let mut found = Vec::new();
    for (ws, dir) in dirs {
        let archive = format!("{dir}/archive/");
        // Each archive folder's tracked files, by folder name.
        let mut folders: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for path in tracked {
            if let Some((name, rest)) = path
                .strip_prefix(&archive)
                .and_then(|rest| rest.split_once('/'))
            {
                folders.entry(name).or_default().push(rest);
            }
        }
        for (name, files) in folders {
            let folder = format!("{archive}{name}/");
            let sidecar = one_sidecar(&folder, &files)?;
            let path = format!("{folder}{sidecar}");
            let content = read_regular(top, &path)?;
            let id = archive_id(&content, &path)?;
            let key = format!("{ws}:{id}").to_lowercase();
            if let Some(other) = ids.insert(key, format!("the archive {path}")) {
                return Err(unsupported(
                    &path,
                    format!("{other} in workspace {ws} already has its id, {id} (ignoring case)"),
                ));
            }
            let target = format!("{dir}/work/archive/{name}/{sidecar}");
            if !paths.insert(target.to_lowercase()) {
                return Err(unsupported(
                    &path,
                    format!("its node's path {target} is another node's or file's (ignoring case)"),
                ));
            }
            if let Some(why) = on_disk(top, &target).map_err(|e| read_failed(&target, e))? {
                return Err(unsupported(
                    &path,
                    format!("its node's path {target} {why}"),
                ));
            }
            found.push(NodeFile {
                path,
                content,
                ws: ws.clone(),
            });
        }
    }
    Ok(found)
}

/// The one sidecar among an archive folder's `files` (paths inside it):
/// the markdown file directly in it. None or several stop the plan.
fn one_sidecar<'a>(folder: &str, files: &[&'a str]) -> Result<&'a str, GraphError> {
    let found: Vec<&str> = files
        .iter()
        .copied()
        .filter(|f| is_sidecar_name(f))
        .collect();
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(unsupported(
            folder,
            "the archive folder holds no sidecar (`<name>.md`) beside its files".into(),
        )),
        several => Err(unsupported(
            folder,
            format!(
                "the archive folder holds {} markdown files ({}); an archive has one sidecar",
                several.len(),
                several.join(", ")
            ),
        )),
    }
}

/// The file at `rel` (from `top`), read only when it's a regular file and
/// no folder on the way to it from `top` is a link: a link is never
/// followed, in the repository or out of it. Anything but UTF-8 stops the
/// plan.
fn read_regular(top: &Path, rel: &str) -> Result<String, GraphError> {
    let mut at = top.to_path_buf();
    let mut regular = false;
    for part in rel.split('/') {
        at.push(part);
        let meta = std::fs::symlink_metadata(&at).map_err(|e| read_failed(rel, e))?;
        if meta.file_type().is_symlink() {
            let link = at.strip_prefix(top).unwrap_or(&at).display().to_string();
            return Err(unsupported(rel, format!("{link} is a symbolic link")));
        }
        regular = meta.is_file();
    }
    if !regular {
        return Err(unsupported(rel, "it isn't a regular file".into()));
    }
    let bytes = std::fs::read(&at).map_err(|e| read_failed(rel, e))?;
    String::from_utf8(bytes).map_err(|_| unsupported(rel, "it isn't UTF-8".into()))
}

/// Immediate entry names in `top`/`rel` (via `mdkg_git::walk`, never
/// following symlinks), or `None` when the folder doesn't exist.
fn dir_names(top_fd: BorrowedFd<'_>, rel: &str) -> io::Result<Option<Vec<String>>> {
    let dir_fd = if rel.is_empty() {
        top_fd.try_clone_to_owned()?
    } else {
        match walk::open_dir_at(top_fd, Path::new(rel)) {
            Ok(fd) => fd,
            Err(Refusal::Unreadable {
                kind: io::ErrorKind::NotFound,
                ..
            }) => return Ok(None),
            Err(e) => return Err(io::Error::other(e.to_string())),
        }
    };
    let mut names = Vec::new();
    walk::visit_names(dir_fd, |name| {
        names.push(name.to_string_lossy().into_owned());
    })
    .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(Some(names))
}

/// What already stands at `rel` (from `top`), as a reason the node can't be
/// written there: the path itself, another spelling of one of its parts
/// (on a filesystem that ignores case it's the same), or a link or a file
/// where a folder belongs. `None` when the path is free.
fn on_disk(top: &Path, rel: &str) -> io::Result<Option<String>> {
    let top_fd = match walk::open_tree(top, None) {
        Ok(fd) => fd,
        Err(Refusal::Unreadable {
            kind: io::ErrorKind::NotFound,
            ..
        }) => return Ok(None),
        Err(e) => return Err(io::Error::other(e.to_string())),
    };
    let parts: Vec<&str> = rel.split('/').collect();
    let mut at = top.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        let prefix = parts[..i].join("/");
        let Some(entries) = dir_names(top_fd.as_fd(), &prefix)? else {
            return Ok(None);
        };
        let mut exact = false;
        for name in entries {
            if name == *part {
                exact = true;
            } else if name.to_lowercase() == part.to_lowercase() {
                let mut clash = prefix;
                clash.push_str(if i == 0 { "" } else { "/" });
                clash.push_str(&name);
                return Ok(Some(format!(
                    "clashes with {clash} on disk (ignoring case)"
                )));
            }
        }
        if !exact {
            return Ok(None);
        }
        at.push(part);
        if i + 1 == parts.len() {
            return Ok(Some("is already there, on disk".into()));
        }
        if !std::fs::symlink_metadata(&at)?.is_dir() {
            return Ok(Some(format!(
                "has a link or a file at {}",
                parts[..=i].join("/")
            )));
        }
    }
    Ok(None)
}

/// A sidecar's id: its frontmatter's, which must be an archive's.
fn archive_id(content: &str, path: &str) -> Result<String, GraphError> {
    let parsed = frontmatter::parse(content, path)
        .map_err(|e| unsupported(path, format!("its frontmatter can't be read: {e}")))?;
    let fm = &parsed.frontmatter;
    match fm.get("type").and_then(|v| v.as_str()) {
        Some("archive") => {}
        other => {
            return Err(unsupported(
                path,
                format!(
                    "its type is {}, not archive",
                    other.map_or("missing".into(), |t| format!("`{t}`"))
                ),
            ));
        }
    }
    fm.get("id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| unsupported(path, "its frontmatter has no id".into()))
}

fn read_failed(path: &str, e: io::Error) -> GraphError {
    GraphError::failure(Code::IoReadFailed, format!("failed to read {path}: {e}")).at(path, None)
}

fn unsupported(path: &str, why: String) -> GraphError {
    GraphError::failure(
        Code::MigrateUnsupported,
        format!("the legacy archive {path} can't migrate: {why}"),
    )
    .at(path, None)
    .with_hint(
        "give each archive folder one sidecar with an archive's frontmatter and an id no \
         other node has, make it a plain file, commit, and plan again",
    )
}

#[cfg(test)]
mod tests;
