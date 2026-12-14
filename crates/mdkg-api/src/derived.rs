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
//! Each sync that writes the index records the graph tip (a commit) its
//! graph was read at ([`sync_tip`]), with a digest of the rows it left.
//!
//! A read-only graph (`--read-only`, [`crate::OpenOptions::read_only`])
//! writes no index: it reads the kept file as it stands, saying how far
//! it is behind the graph and the tip it was last synced at, or builds
//! one in memory when there's no file it can read without writing. Its
//! [`IndexRead`] says which it read.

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
/// whatever the umask; an existing one keeps its mode, as the store leaves
/// it. The search index and `work localize` come through here, and the store
/// and the graph-ref writer make it 0700 too. Other creators (install's
/// `mdkg/graph`, the hooks' `waiting` folder, some dry runs) still use the
/// umask's mode. See CHANGELOG.md.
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
    /// Which index a read-only read read ([`read_kept`]); `None` for any
    /// other read, which syncs the saved index or builds a current one in
    /// memory.
    pub index: Option<IndexRead>,
}

/// The derived index a read-only read used, the receipt of its answer:
/// the saved file as it stands, which may be behind the graph, or one
/// built in memory from the graph as read now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IndexRead {
    /// `saved`: the saved index file, read as it stands, never synced;
    /// `memory`: an index built in memory for this read from the graph as
    /// read now, current and kept nowhere.
    pub read: IndexReadKind,
    /// The saved index is behind the graph (a `store.read_only` warning
    /// says by how many nodes), so a hit may have matched older text than
    /// its receipt describes, and the answer may miss or misrank nodes.
    /// Never true for `memory`.
    pub stale: bool,
    /// The graph tip (the checkout's `HEAD` commit) the saved index was
    /// last synced at, as that sync recorded it. Always given when
    /// `stale`: a saved index behind the graph that holds no recorded tip
    /// still matching its rows (its last sync was an earlier build's, or
    /// had no commit to name) isn't read, and the search builds one in
    /// memory instead. Absent for `memory`, and for a current saved index
    /// that holds no such tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_at: Option<String>,
}

/// Which derived index a read-only read used: the saved file or memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IndexReadKind {
    /// The saved index file, as it stands.
    Saved,
    /// An index built in memory for this read.
    Memory,
}

/// The graph tip `call`'s graph files are at, for a sync to record
/// ([`mdkg_index::Db::set_tip`]): the checkout's `HEAD`. `None` for a
/// read-only call, which syncs nothing; in ref mode, whose graph cache
/// sits in the git folder and keeps no saved index, and whose bound files
/// aren't the checkout's `HEAD`; and when there's no commit to name (an
/// unborn `HEAD`, no git repository, a `HEAD` that can't be read).
pub(crate) fn sync_tip(call: &crate::Call) -> Option<String> {
    if call.switch().read_only() {
        return None;
    }
    let graph = call.graph().ok()?;
    // No git repository: no index file to record it in, and no tip.
    graph.store().ok()?;
    if graph.mode != crate::Mode::Checkout {
        return None;
    }
    crate::leases::status::commit_named(call.top(), "HEAD")
        .ok()
        .flatten()
}

/// The tip a sync records for a graph (and its pointer nodes' text) read
/// between two samples of [`sync_tip`]: `before`, taken before the graph
/// was read, while `after`, taken once the reading is done, still names
/// it; `None` when the checkout moved in between (or there was no tip
/// before), since the rows may then be of either tip. `after` isn't asked
/// when there's no tip `before`.
pub(crate) fn held_tip(
    before: Option<String>,
    after: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let before = before?;
    (after().as_deref() == Some(before.as_str())).then_some(before)
}

/// The text each pointer node in `graph` (as read, before any coordinator
/// state is laid over it) names, for the index's `source` column: the
/// whole file, or the section its anchor names, uncut, from `excerpts`'
/// one read of each node, which also gives its pack text and receipt. In
/// a read that syncs the index, or builds one in memory, a hit's receipt
/// describes the read the hit matched; a read-only read of the saved
/// index as it stands ([`read_kept`]) matches the text that index was
/// last synced with, which its [`IndexRead`] says may be older. The texts
/// are the only copy: `excerpts` keeps each read without its whole text.
/// Each node's read must be its first through `excerpts`. Read in-process from the worktree, a local repository or the
/// source cache, never the network; a node that may not carry a source (a
/// `rule`, an accepted `dec`) and a target that can't be read (not
/// cached, a folder, not UTF-8) give nothing, and that isn't an error
/// here: `validate` and `pack` report it. Sources are opened only when a
/// node has source keys.
pub(crate) fn source_texts(graph: &Index, excerpts: &crate::pack::Excerpts<'_>) -> SourceTexts {
    let mut texts = SourceTexts::new();
    for node in &graph.nodes {
        if let Some(text) = excerpts.index_text(node) {
            texts.insert(node.qid.clone(), text);
        }
    }
    texts
}

/// Syncs the index with the graph as just read (before any coordinator
/// state is laid over it) and `sources`, its pointer nodes' text
/// ([`source_texts`] of that graph), and runs `read` on it in the same
/// transaction, so the answer matches that graph. The sync records `tip`,
/// the graph tip that graph was read at ([`sync_tip`]). Problems keeping
/// the file come back as warnings, with an index in memory instead.
///
/// `read_only` (the call's graph is read-only) writes no index:
/// [`read_kept`].
pub fn read<T>(
    root: &Path,
    graph: &Index,
    sources: &SourceTexts,
    read_only: bool,
    tip: Option<&str>,
    mut read: impl FnMut(&Db) -> Result<T, mdkg_index::IndexError>,
) -> Result<Opened<T>, GraphError> {
    if read_only {
        return read_kept(root, graph, sources, read);
    }
    let mut warnings = Vec::new();
    if let Some(path) = index_path(root) {
        let opened = index_dir(&path)
            .map_err(mdkg_index::IndexError::from)
            .and_then(|()| Db::open_synced_then(&path, root, graph, sources, tip, &mut read));
        match opened {
            Ok((_, sync, value)) => {
                return Ok(Opened {
                    value,
                    sync,
                    path: Some(path),
                    warnings,
                    index: None,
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
        index: None,
    })
}

/// [`read`] for a read-only graph, which writes no index, its folder
/// included: the kept file is read as it stands ([`Db::open_read_only`]),
/// never synced, and when it's behind the graph a `store.read_only`
/// warning says by how many nodes, since the answer may miss or misrank
/// them, and the tip it was last synced at. `sync` is then what a sync
/// would change. With no file it can read that way (none yet, another
/// schema's, one a process has open), one written while it was read, or
/// one behind the graph that records no tip matching its rows (last
/// synced by an earlier build, or with no commit to name), so a stale
/// answer always names the tip it is of, the index is built in memory for
/// the read, which keeps nothing and is current. Either way `index` says
/// which it read.
pub fn read_kept<T>(
    root: &Path,
    graph: &Index,
    sources: &SourceTexts,
    mut read: impl FnMut(&Db) -> Result<T, mdkg_index::IndexError>,
) -> Result<Opened<T>, GraphError> {
    if let Some(path) = index_path(root)
        && let Ok(Some(db)) = Db::open_read_only(&path)
        && let Ok((sync, (value, built_at))) =
            db.read_as_is(root, graph, sources, |db| Ok((read(db)?, db.synced_tip()?)))
        && db.unchanged()
        && let behind = sync.added + sync.updated + sync.removed
        && (behind == 0 || built_at.is_some())
    {
        let warnings = match &built_at {
            Some(tip) if behind > 0 => vec![behind_warning(&sync, behind, tip)],
            _ => Vec::new(),
        };
        return Ok(Opened {
            value,
            sync,
            path: Some(path),
            warnings,
            index: Some(IndexRead {
                read: IndexReadKind::Saved,
                stale: behind > 0,
                built_at,
            }),
        });
    }
    let mut opened = in_memory(root, graph, sources, read, Vec::new())?;
    opened.index = Some(IndexRead {
        read: IndexReadKind::Memory,
        stale: false,
        built_at: None,
    });
    Ok(opened)
}

/// The warning that the kept index, read as it stands, is `behind` nodes
/// behind the graph: how many were added, changed and removed since its
/// last sync, and the tip that sync recorded (`built_at`).
fn behind_warning(sync: &SyncStats, behind: usize, built_at: &str) -> Diagnostic {
    let nodes = if behind == 1 { "node" } else { "nodes" };
    Diagnostic::warning(
        Code::StoreReadOnly,
        format!(
            "--read-only read the derived index as it stands, {behind} {nodes} behind the graph \
             ({} added, {} changed and {} removed since its last sync at {built_at}), so these results \
             may miss or misrank them; the index wasn't synced",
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
/// warnings. The sync records the tip `sync_tip` names both before and
/// after the graph is read ([`held_tip`]). A read-only graph's status
/// reads the index as it stands ([`read_kept`]).
fn status(
    root: &Path,
    top: &Path,
    rebuild: bool,
    read_only: bool,
    sync_tip: &dyn Fn() -> Option<String>,
) -> Result<(IndexData, Vec<Diagnostic>), GraphError> {
    let config = config::load(root)?;
    let before = sync_tip();
    let graph = index::build(root, &config)?;
    let excerpts =
        crate::pack::Excerpts::new(crate::pack::LockAt::Files(root), top, &config, read_only);
    let sources = source_texts(&graph, &excerpts);
    let tip = held_tip(before, sync_tip);
    let tip = tip.as_deref();
    let failed =
        |e: mdkg_index::IndexError| GraphError::failure(Code::IoWriteFailed, e.to_string());
    let opened = match index_path(root) {
        // Built anew in one transaction; a file that can't be opened
        // is removed first.
        Some(path) if rebuild => {
            index_dir(&path).map_err(|e| failed(mdkg_index::IndexError::from(e)))?;
            let mut db = Db::open(&path).map_err(failed)?;
            db.set_tip(tip);
            let sync = db.rebuild(root, &graph, &sources).map_err(failed)?;
            Opened {
                value: db.info().map_err(failed)?,
                sync,
                path: Some(path),
                warnings: Vec::new(),
                index: None,
            }
        }
        _ => read(root, &graph, &sources, read_only, tip, Db::info)?,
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
    match call.files().and_then(|root| {
        status(
            root,
            call.top(),
            rebuild,
            call.switch().read_only(),
            &|| sync_tip(call),
        )
    }) {
        Ok((data, warnings)) => crate::Report {
            diagnostics: warnings,
            ..crate::Report::ok(data)
        },
        Err(e) => crate::op::failed(e),
    }
}
