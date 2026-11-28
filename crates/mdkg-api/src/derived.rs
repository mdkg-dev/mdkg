//! The derived index: where a graph keeps it, reading through it, and
//! `index status` and `index rebuild`.
//!
//! Each pointer node's source text goes in the index's `source` column
//! ([`source_texts`]), read in-process from the worktree, the source's
//! local repository or the source cache: never the network, and no
//! process started. A target that can't be read indexes nothing.
//!
//! The index file sits beside the coordinator store, in
//! `<git common dir>/mdkg/index/`, one per worktree. Outside a git
//! repository, or where that folder can't be written (an agent sandbox),
//! the index is built in memory for the one read, with a warning.
//!
//! A read-only graph (`--read-only`, [`crate::OpenOptions::read_only`])
//! writes no index: it reads the kept file as it stands, saying how far
//! it is behind the graph, or builds one in memory when there's no file
//! it can read without writing.

use std::path::{Path, PathBuf};

use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{GraphError, Index, config, index};
use mdkg_index::{Db, IndexInfo, SourceTexts, SyncStats};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use mdkg_format::program::BIN;

/// Where the graph at `root` keeps its index: `None` outside a git
/// repository.
pub fn index_path(root: &Path) -> Option<PathBuf> {
    let common = mdkg_coord_sqlite::git::common_dir(root).ok()?;
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    Some(
        common
            .join("mdkg")
            .join("index")
            .join(mdkg_index::index_file_name(&root)),
    )
}

/// `<common>/mdkg`, the clone's state folder, made 0700 when missing,
/// whatever the umask (Opus #16893); an existing one keeps its mode, as
/// the store leaves it. The search index and `work localize` come
/// through here, and the store and the graph-ref writer make it 0700 too.
/// Other creators (install's `mdkg/graph`, the hooks' `waiting` folder,
/// some dry runs) still use the umask's mode; see RELEASE_NOTES.
pub fn state_dir(common: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    let dir = common.join("mdkg");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        // The umask may have narrowed it further: exactly 0700.
        Ok(()) => std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if !std::fs::symlink_metadata(&dir)?.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} must be a folder, not a link or file",
            dir.display()
        )));
    }
    Ok(dir)
}

/// Makes the folder the index file at `path` goes in: `.git/mdkg` through
/// [`state_dir`], then `index/` in it, 0700 as well.
fn index_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    if let Some(common) = dir.parent().and_then(Path::parent) {
        state_dir(common)?;
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// What a command read from the index.
#[derive(Debug)]
pub struct Opened<T> {
    pub value: T,
    pub sync: SyncStats,
    /// The index file; `None` when it was built in memory.
    pub path: Option<PathBuf>,
    pub warnings: Vec<Diagnostic>,
}

/// The text each pointer node in `graph` (as read, before any coordinator
/// state is laid over it) names, for the index's `source` column: the
/// whole file, or the section its anchor names, uncut. The graph at `root`
/// is in the checkout `top` (in ref mode, not `root`). Read as a pack
/// reads it, in-process from the worktree, a local repository or the
/// source cache, never the network; a node that may not carry a source (a
/// `rule`, an accepted `dec`) and a target that can't be read (not
/// cached, a folder, not UTF-8) give nothing, and that isn't an error
/// here: `validate` and `pack` report it. Sources are opened only when a
/// node has source keys.
pub fn source_texts(
    root: &Path,
    top: &Path,
    config: &config::Config,
    graph: &Index,
) -> SourceTexts {
    use mdkg_graph::source::Sources;
    use mdkg_graph::source_excerpt::excerpt;
    let mut texts = SourceTexts::new();
    let mut opened: Option<Result<Sources, String>> = None;
    for node in &graph.nodes {
        let Some(keys) = mdkg_format::source::read(&node.extensions) else {
            continue;
        };
        let sources = opened.get_or_insert_with(|| {
            Sources::open(root, top, config.source_limits).map_err(|e| e.diagnostic.message.clone())
        });
        let e = excerpt(
            sources.as_ref().map_err(String::as_str),
            &node.node_type,
            node.status.as_deref(),
            &keys,
            usize::MAX,
        );
        if let Some(text) = e.text.filter(|_| e.state.has_text()) {
            texts.insert(node.qid.clone(), text);
        }
    }
    texts
}

/// Syncs the index with the graph as just read (before any coordinator
/// state is laid over it) and `sources`, its pointer nodes' text
/// ([`source_texts`] of that graph), and runs `read` on it in the same
/// transaction, so the answer matches that graph. Problems keeping the
/// file come back as warnings, with an index in memory instead.
///
/// `read_only` (the call's graph is read-only) writes no index:
/// [`read_kept`].
pub fn read<T>(
    root: &Path,
    graph: &Index,
    sources: &SourceTexts,
    read_only: bool,
    mut read: impl FnMut(&Db) -> Result<T, mdkg_index::IndexError>,
) -> Result<Opened<T>, GraphError> {
    if read_only {
        return read_kept(root, graph, sources, read);
    }
    let mut warnings = Vec::new();
    if let Some(path) = index_path(root) {
        let opened = index_dir(&path)
            .map_err(mdkg_index::IndexError::from)
            .and_then(|()| Db::open_synced_then(&path, root, graph, sources, &mut read));
        match opened {
            Ok((_, sync, value)) => {
                return Ok(Opened {
                    value,
                    sync,
                    path: Some(path),
                    warnings,
                });
            }
            Err(e) => warnings.push(
                Diagnostic::warning(
                    Code::IoWriteFailed,
                    format!("the derived index was built in memory for this command: {e}"),
                )
                .with_hint(format!(
                    "the index is kept at {}; `{BIN} index rebuild` makes it again",
                    path.display()
                )),
            ),
        }
    }
    in_memory(root, graph, sources, read, warnings)
}

/// [`read`] on an index built in memory for this one read.
fn in_memory<T>(
    root: &Path,
    graph: &Index,
    sources: &SourceTexts,
    read: impl FnMut(&Db) -> Result<T, mdkg_index::IndexError>,
    warnings: Vec<Diagnostic>,
) -> Result<Opened<T>, GraphError> {
    let failed =
        |e: mdkg_index::IndexError| GraphError::failure(Code::IoWriteFailed, e.to_string());
    let mut db = Db::in_memory().map_err(failed)?;
    let (sync, value) = db.sync_then(root, graph, sources, read).map_err(failed)?;
    Ok(Opened {
        value,
        sync,
        path: None,
        warnings,
    })
}

/// [`read`] for a read-only graph, which writes no index, its folder
/// included: the kept file is read as it stands ([`Db::open_read_only`]),
/// never synced, and when it's behind the graph a `store.read_only`
/// warning says by how many nodes, since the answer may miss or misrank
/// them. `sync` is then what a sync would change. With no file it can
/// read that way (none yet, another schema's, one a process has open),
/// or one written while it was read, the index is built in memory for
/// the read, which keeps nothing and is current.
pub fn read_kept<T>(
    root: &Path,
    graph: &Index,
    sources: &SourceTexts,
    mut read: impl FnMut(&Db) -> Result<T, mdkg_index::IndexError>,
) -> Result<Opened<T>, GraphError> {
    if let Some(path) = index_path(root)
        && let Ok(Some(db)) = Db::open_read_only(&path)
        && let Ok((sync, value)) = db.read_as_is(root, graph, sources, &mut read)
        && db.unchanged()
    {
        let behind = sync.added + sync.updated + sync.removed;
        let warnings = if behind == 0 {
            Vec::new()
        } else {
            vec![behind_warning(&sync, behind)]
        };
        return Ok(Opened {
            value,
            sync,
            path: Some(path),
            warnings,
        });
    }
    in_memory(root, graph, sources, read, Vec::new())
}

/// The warning that the kept index, read as it stands, is `behind` nodes
/// behind the graph: how many were added, changed and removed since its
/// last sync.
fn behind_warning(sync: &SyncStats, behind: usize) -> Diagnostic {
    let nodes = if behind == 1 { "node" } else { "nodes" };
    Diagnostic::warning(
        Code::StoreReadOnly,
        format!(
            "--read-only read the derived index as it stands, {behind} {nodes} behind the graph \
             ({} added, {} changed and {} removed since its last sync), so these results may \
             miss or misrank them; the index wasn't synced",
            sync.added, sync.updated, sync.removed
        ),
    )
    .with_hint(format!(
        "`{BIN} index status`, without --read-only, brings it up to date"
    ))
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct IndexData {
    /// The index file; absent when it's in memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub index: IndexInfo,
    /// What bringing it up to date changed.
    pub sync: SyncStats,
}

/// `index status`, or with `rebuild` `index rebuild`, on the graph at
/// `root` in the checkout `top`: the index brought up to date (or built
/// anew in one transaction), where it is and what it holds, with any
/// warnings. A read-only graph's status reads the index as it stands
/// ([`read_kept`]).
fn status(
    root: &Path,
    top: &Path,
    rebuild: bool,
    read_only: bool,
) -> Result<(IndexData, Vec<Diagnostic>), GraphError> {
    let config = config::load(root)?;
    let graph = index::build(root, &config)?;
    let sources = source_texts(root, top, &config, &graph);
    let failed =
        |e: mdkg_index::IndexError| GraphError::failure(Code::IoWriteFailed, e.to_string());
    let opened = match index_path(root) {
        // Built anew in one transaction; a file that can't be opened
        // is removed first.
        Some(path) if rebuild => {
            index_dir(&path).map_err(|e| failed(mdkg_index::IndexError::from(e)))?;
            let mut db = Db::open(&path).map_err(failed)?;
            let sync = db.rebuild(root, &graph, &sources).map_err(failed)?;
            Opened {
                value: db.info().map_err(failed)?,
                sync,
                path: Some(path),
                warnings: Vec::new(),
            }
        }
        _ => read(root, &graph, &sources, read_only, Db::info)?,
    };
    Ok((
        IndexData {
            path: opened.path.map(|p| p.display().to_string()),
            index: opened.value,
            sync: opened.sync,
        },
        opened.warnings,
    ))
}

/// `index status`' and `index rebuild`'s request: the CLI's arguments,
/// by their long names.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusRequest {
    /// The CLI's timing on stderr; the operation's result doesn't change.
    #[serde(default)]
    pub verbose: bool,
}

/// `index.status`: [`status`] on the call's graph files, the index
/// brought up to date.
pub(crate) fn index_status(call: &crate::Call, _req: &StatusRequest) -> crate::Report<IndexData> {
    on_call(call, false)
}

/// `index.rebuild`, a host write: [`status`] on the call's graph files,
/// the index dropped and built anew in one transaction. Outside a git
/// repository there's no file to keep, and it's built in memory as
/// `index status` builds it.
pub(crate) fn index_rebuild(call: &crate::Call, _req: &StatusRequest) -> crate::Report<IndexData> {
    on_call(call, true)
}

fn on_call(call: &crate::Call, rebuild: bool) -> crate::Report<IndexData> {
    match call
        .files()
        .and_then(|root| status(root, call.top(), rebuild, call.switch().read_only()))
    {
        Ok((data, warnings)) => crate::Report {
            diagnostics: warnings,
            ..crate::Report::ok(data)
        },
        Err(e) => crate::op::failed(e),
    }
}
