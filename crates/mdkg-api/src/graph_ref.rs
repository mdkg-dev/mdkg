//! Reads of the graph ref's committed tree: its config and workspaces,
//! and the bounded tree-entry and blob reads they stand on.

use std::path::{Path, PathBuf};

use mdkg_coord_sqlite::entries::EntryError;
use mdkg_coord_sqlite::git;
use serde_json::Value;

use crate::git_env::{git_read, graph_commit, unclassed};

/// The graph ref's committed authority (its graph id, config and agent
/// definitions), as a ref-mode command reads it before it runs.
pub use mdkg_graph::graphref::Authority;

/// The graph's committed config at the graph ref's commit `tip`
/// (`<prefix>.mdkg/config.json`), validated: `None` when the tip holds
/// none, or one in a format before 0.7; a link or folder there, a file
/// that doesn't validate, or any git failure, refuses.
pub fn graph_ref_config(
    common: &Path,
    tip: &str,
    prefix: &str,
) -> Result<Option<mdkg_graph::config::Config>, EntryError> {
    let Some((mode, _, oid)) = tree_item(common, tip, &format!("{prefix}.mdkg/config.json"))?
    else {
        return Ok(None);
    };
    if mode != "100644" && mode != "100755" {
        return Err(unclassed("config.json on the graph ref isn't a file"));
    }
    let config = mdkg_graph::config::from_snapshot(json_of(
        &blob(common, &oid, "config.json")?,
        "config.json",
    )?)
    .map_err(|_| unclassed("config.json on the graph ref doesn't validate"))?;
    Ok((config.format == mdkg_format::node::FormatVersion::V07).then_some(config))
}

/// The workspaces of the graph at `prefix` in the worktree at `top` as the
/// graph ref commits them, the lease-key input ([`Repo::node_key`]'s
/// folders): the list the gate's [`graph_ref_folder`] reads, so a checkout's
/// own workspace edit, committed or not, never splits a node's lease key from
/// the folder the gate reads its leases in, at the commit [`graph_commit`]
/// pins. `None` when no graph-ref config resolves: no graph ref and no
/// registered graph checkout, no format 0.7 config at `<prefix>.mdkg` there,
/// or a read that fails. Only then does lease creation fall back to the
/// checkout's config, a known residual; the gate confers no coordinator class
/// in any of those cases (it finds no node, or refuses).
///
/// Read without the graph lock: the pinned commit's objects never change,
/// so the read is one consistent snapshot. The lock orders a class read
/// before the op's commit; a lease key is a stored name, and the gate reads
/// the folders again under the lock in the op's own transaction. Taking it
/// here would also make every claim wait on a graph writer, or on its own
/// process's exclusive hold. The config is read once per commit, prefix
/// and repository in a process (a command opens its repository several
/// times).
pub fn graph_ref_workspaces(
    top: &Path,
    prefix: &str,
) -> Option<Vec<mdkg_graph::config::Workspace>> {
    type Read = Option<Vec<mdkg_graph::config::Workspace>>;
    static READ: std::sync::Mutex<std::collections::BTreeMap<(PathBuf, String, String), Read>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let tip = graph_commit(top, prefix).ok()??;
    let key = (top.to_path_buf(), prefix.to_string(), tip);
    if let Some(read) = READ.lock().ok().and_then(|r| r.get(&key).cloned()) {
        return read;
    }
    let read = git::common_dir(top)
        .ok()
        .and_then(|common| graph_ref_config(&common, &key.2, prefix).ok())
        .flatten()
        .map(|c| c.workspaces);
    if let Ok(mut r) = READ.lock() {
        r.insert(key, read.clone());
    }
    read
}

/// The most a committed definition or config may be.
pub const DEFINITION_CAP: usize = 1 << 20;

/// `path`'s entry in commit `tip`'s tree as `(mode, type, oid)`: `None` only
/// when git lists the tree and the path isn't in it; any failure of git is an
/// error.
pub fn tree_item(
    common: &Path,
    tip: &str,
    path: &str,
) -> Result<Option<(String, String, String)>, EntryError> {
    let out = git_read(
        common,
        &[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            tip,
            "--",
            path,
        ],
    )?
    .ok_or_else(|| unclassed(format!("can't list {path} on the graph ref")))?;
    let Some(record) = out.split(|b| *b == 0).find(|r| !r.is_empty()) else {
        return Ok(None);
    };
    let record = String::from_utf8_lossy(record);
    let parsed = record.split_once('\t').and_then(|(meta, name)| {
        let mut meta = meta.split(' ');
        match (meta.next(), meta.next(), meta.next(), name == path) {
            (Some(mode), Some(kind), Some(oid), true) => {
                Some((mode.to_string(), kind.to_string(), oid.to_string()))
            }
            _ => None,
        }
    });
    parsed
        .map(Some)
        .ok_or_else(|| unclassed(format!("can't read {path}'s entry on the graph ref")))
}

/// A blob's bytes, capped before they're read; anything else (a tree, a link)
/// refuses.
pub fn blob(common: &Path, oid: &str, what: &str) -> Result<Vec<u8>, EntryError> {
    blob_capped(common, oid, what, DEFINITION_CAP)
}

/// [`blob`] with its own cap: a node file takes the graph's index limit.
pub fn blob_capped(
    common: &Path,
    oid: &str,
    what: &str,
    cap: usize,
) -> Result<Vec<u8>, EntryError> {
    let kind = git_read(common, &["cat-file", "-t", oid])?.unwrap_or_default();
    if String::from_utf8_lossy(&kind).trim() != "blob" {
        return Err(unclassed(format!("{what} on the graph ref isn't a file")));
    }
    let size = git_read(common, &["cat-file", "-s", oid])?
        .and_then(|o| String::from_utf8_lossy(&o).trim().parse::<usize>().ok())
        .ok_or_else(|| unclassed(format!("can't read {what}'s size on the graph ref")))?;
    if size > cap {
        return Err(unclassed(format!("{what} on the graph ref is too large")));
    }
    let bytes = git_read(common, &["cat-file", "blob", oid])?
        .ok_or_else(|| unclassed(format!("can't read {what} on the graph ref")))?;
    if bytes.len() > cap {
        return Err(unclassed(format!("{what} on the graph ref is too large")));
    }
    Ok(bytes)
}

pub fn json_of(bytes: &[u8], what: &str) -> Result<Value, EntryError> {
    serde_json::from_slice(bytes)
        .map_err(|_| unclassed(format!("{what} on the graph ref isn't JSON")))
}

/// The graph the authority commits at `commit`, in the clone whose
/// checkout is at `top`, read in process from its git objects: the graph
/// at `graph_root` (repository-relative, `""` for the root) in its folder
/// `dir`. Under `work.committed: none` the store's work nodes join it, as
/// a worktree read at `root` (the invoking checkout's graph root) finds
/// them. Node paths are the graph root's, as a worktree read gives them.
/// `goal current` and `goal next` read it, and so does a head-checked
/// ledger op's node lookup ([`crate::entries::env::RepoEnv`]).
pub fn committed_graph(
    root: &Path,
    top: &Path,
    commit: &str,
    graph_root: &str,
    dir: &str,
) -> Result<(mdkg_graph::Config, mdkg_graph::Index), mdkg_graph::GraphError> {
    use mdkg_graph::committed;
    let store_work = mdkg_graph::store_work::work_dir(root)
        .map_err(|e| mdkg_graph::GraphError::failure(mdkg_format::Code::IoReadFailed, e))?;
    let snapshot = match &store_work {
        Some(store) => committed::load_at_dir_with_work(top, commit, graph_root, dir, store)?,
        None => committed::load_at_dir(top, commit, graph_root, dir)?,
    };
    let (config, mut index) = (snapshot.config, snapshot.index);
    // Committed paths are the repository's; a worktree read's are the
    // graph root's, as the coordinator keys them.
    if !graph_root.is_empty() {
        let prefix = format!("{graph_root}/");
        for node in &mut index.nodes {
            if let Some(rest) = node.path.strip_prefix(&prefix) {
                node.path = rest.to_owned();
            }
        }
    }
    Ok((config, index))
}

/// A graph-ref graph's files at one tip, read from the tip's committed tree
/// in process: what a read binds when the graph cache isn't current and the
/// read may write nothing ([`crate::Graph::bind_tip_files`]). The config and
/// the index are read once, when it's made; a node file's bytes on demand (a
/// settled read's). Nothing on disk is read but git's objects (and, under
/// `work.committed: none`, the store's work folder, as every graph read reads
/// it).
#[derive(Debug)]
pub struct TipFiles {
    top: PathBuf,
    commit: String,
    snapshot: mdkg_graph::committed::Snapshot,
    /// Under `work.committed: none`, the clone's local work folder and
    /// what was in it when the index read it ([`work_stamp`]).
    work: Option<(PathBuf, Vec<WorkEntry>)>,
}

/// One file or folder of a local work folder, as [`work_stamp`] sees it:
/// its path, kind, length, modification and change times, and inode.
type WorkEntry = (PathBuf, bool, u64, (i64, i64), (i64, i64), u64);

/// Everything under `dir`, by metadata alone (no file is read), sorted:
/// any edit, addition, removal or rename there changes it. Empty when the
/// folder is absent.
fn work_stamp(dir: &Path) -> Vec<WorkEntry> {
    use std::os::unix::fs::MetadataExt as _;
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(meta) = e.path().symlink_metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(e.path());
            }
            out.push((
                e.path(),
                meta.is_dir(),
                meta.len(),
                (meta.mtime(), meta.mtime_nsec()),
                (meta.ctime(), meta.ctime_nsec()),
                meta.ino(),
            ));
        }
    }
    out.sort();
    out
}

impl TipFiles {
    /// The graph at the graph ref's `commit`, in the clone whose checkout
    /// is at `top`. Ref mode keeps the root graph at `.mdkg`.
    pub fn read(top: &Path, commit: &str) -> Result<Self, mdkg_graph::GraphError> {
        use mdkg_graph::committed;
        let dir = committed::DEFAULT_DIR;
        let snapshot = committed::load_at_dir(top, commit, "", dir)?;
        let (snapshot, work) =
            if snapshot.config.work_committed == mdkg_graph::config::WorkCommitted::None {
                let work = mdkg_graph::store_work::work_dir(top)
                    .ok()
                    .flatten()
                    .ok_or_else(|| {
                        mdkg_graph::GraphError::failure(
                            mdkg_format::Code::IoReadFailed,
                            "can't find the folder beside the coordinator store",
                        )
                    })?;
                // Stamped before it's read: a change during the read
                // makes the next binding read it again.
                let stamp = work_stamp(&work);
                let snapshot = committed::load_at_dir_with_work(top, commit, "", dir, &work)?;
                (snapshot, Some((work, stamp)))
            } else {
                (snapshot, None)
            };
        Ok(Self {
            top: top.to_path_buf(),
            commit: commit.to_owned(),
            snapshot,
            work,
        })
    }

    /// The top of the checkout whose repository holds the commit.
    pub(crate) fn top(&self) -> &Path {
        &self.top
    }

    /// The commit the files are read at.
    pub fn commit(&self) -> &str {
        &self.commit
    }

    /// Whether the clone's local work folder is as the index read it
    /// (always, for a graph with no local work): the files can be read
    /// again at the same commit.
    pub fn local_work_unchanged(&self) -> bool {
        self.work
            .as_ref()
            .is_none_or(|(dir, stamp)| work_stamp(dir) == *stamp)
    }

    /// The graph's config at the tip.
    pub fn config(&self) -> &mdkg_graph::Config {
        &self.snapshot.config
    }

    /// The graph's index at the tip.
    pub fn index(&self) -> &mdkg_graph::Index {
        &self.snapshot.index
    }

    /// A graph file's bytes at the tip, `rel` repository-relative; `None`
    /// when it isn't a regular file there or can't be read. An absolute
    /// path (a store-folder node, under `work.committed: none`) is read
    /// from disk, as the index read it.
    pub fn file(&self, rel: &str) -> Option<Vec<u8>> {
        if Path::new(rel).is_absolute() {
            return std::fs::read(rel).ok();
        }
        self.read_at_tip(rel, self.snapshot.config.limits.max_file_bytes)
            .ok()
            .flatten()
    }

    /// The source lock as the tip's commit holds it (empty when there's
    /// none), read within the lock's own bound
    /// ([`mdkg_format::source_lock::MAX_BYTES`]) as a files-backed read
    /// reads it, not the index's file limit.
    pub(crate) fn source_lock(
        &self,
    ) -> Result<mdkg_format::source_lock::Lock, mdkg_graph::GraphError> {
        use mdkg_format::source_lock::{MAX_BYTES, PATH};
        match self.read_at_tip(PATH, MAX_BYTES) {
            Ok(None) => Ok(Default::default()),
            Ok(Some(bytes)) => mdkg_graph::source::parse_lock(&bytes),
            Err(e) => Err(mdkg_graph::GraphError::failure(
                mdkg_format::Code::IoReadFailed,
                format!("can't read {PATH} at the tip: {e}"),
            )
            .at(PATH, None)),
        }
    }

    /// A regular file's bytes at the tip, within `limit`: `None` when it
    /// isn't one there.
    fn read_at_tip(&self, rel: &str, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
        // Opened for each read: an in-process repository is held by one
        // thread, and the tip's files are shared by a graph's calls.
        mdkg_git::source::SourceRepo::of_checkout(&self.top)?.read_regular_file(
            &self.commit,
            rel,
            limit,
        )
    }
}
