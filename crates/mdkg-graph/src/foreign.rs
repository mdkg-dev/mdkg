//! Graph refs into other graphs (format 0.7, section 5): listing a graph's
//! refs into other graphs, and checking them against another repository's
//! graph read read-only. The caller says where each graph is: this module
//! keeps no map of graphs and reads no list of them.

use std::path::Path;

use mdkg_format::{Code, NodeRef, Uuid7};

use crate::config::WorkCommitted;
use crate::index::{Index, RefTarget};
use crate::{
    GraphError, committed, config, discovery, fs_walk, graphref, index, store_work, templates,
    validate,
};

/// One graph ref, written in a node of this graph, naming a node of another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignRef {
    /// The qid of the node holding it.
    pub qid: String,
    /// The key holding it, or `link` for a body link.
    pub key: &'static str,
    /// The ref as written.
    pub value: String,
    /// The graph it names.
    pub graph_id: Uuid7,
    /// The node id it names in that graph.
    pub target: String,
    /// The pin's 64 hex digits, when one is written.
    pub pin: Option<String>,
}

/// Every graph ref into another graph, node by node in index order: the
/// keys that take graph refs (`refs`, `context_refs`, `evidence_refs`,
/// `scope_refs`, `active_node`, `last_active_node`), then body links. A
/// value repeated under one key of one node is listed once. A legacy graph
/// has none: it has no `graph_id`, so no ref is foreign to it.
pub fn foreign_refs(index: &Index) -> Vec<ForeignRef> {
    let mut out = Vec::new();
    for node in &index.nodes {
        let mut values: Vec<(&'static str, &str)> = Vec::new();
        values.extend(node.refs.iter().map(|v| ("refs", v.as_str())));
        values.extend(
            node.edges
                .context_refs
                .iter()
                .map(|v| ("context_refs", v.as_str())),
        );
        values.extend(
            node.edges
                .evidence_refs
                .iter()
                .map(|v| ("evidence_refs", v.as_str())),
        );
        if let Some(list) = node.attributes.get("scope_refs").and_then(|v| v.as_list()) {
            values.extend(list.iter().map(|v| ("scope_refs", v.as_str())));
        }
        for key in ["active_node", "last_active_node"] {
            if let Some(v) = node.attributes.get(key).and_then(|v| v.as_str()) {
                values.push((key, v));
            }
        }
        values.extend(
            validate::body_links(&node.body)
                .into_iter()
                .map(|v| ("link", v)),
        );
        let mut seen: Vec<(&'static str, &str)> = Vec::new();
        for (key, value) in values {
            if seen.contains(&(key, value)) || !matches!(index.target(value), RefTarget::Foreign) {
                continue;
            }
            seen.push((key, value));
            let Ok(r) = NodeRef::parse(value) else {
                continue;
            };
            let Some(graph_id) = r.graph else {
                continue;
            };
            out.push(ForeignRef {
                qid: node.qid.clone(),
                key,
                value: value.to_string(),
                graph_id,
                target: r.id.to_string(),
                pin: r.pin,
            });
        }
    }
    out
}

/// How a repository's graph was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    /// At its graph ref's tip (`mdkg.graph.ref`), from git objects.
    Ref,
    /// From its checkout's files.
    Checkout,
}

impl ReadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadMode::Ref => "ref",
            ReadMode::Checkout => "checkout",
        }
    }
}

/// Reads the graph `graph_id` from the repository at `repo`, read-only:
/// at its graph ref in ref mode, otherwise from its checkout, with its
/// local work (`work.location: "local"`) in both. Its coordinator store is
/// never opened and nothing is written there. Its config's identity is
/// checked before any node is read. `Err` gives the reason the repository
/// can't serve as that graph: it can't be read, its format is one this
/// build can't read, or it holds another graph.
pub fn read_graph(repo: &Path, graph_id: Uuid7) -> Result<(Index, ReadMode), String> {
    read(repo, Some(graph_id)).map_err(|e| e.diagnostic.message.clone())
}

/// Reads the graph at `root`, this command's own, as [`read_graph`] reads a
/// mapped one: at the graph ref's tip in ref mode, with no cache refresh
/// and no pending graph write replayed.
pub fn read_own(root: &Path) -> Result<(Index, ReadMode), GraphError> {
    read(root, None)
}

fn read(repo: &Path, expect: Option<Uuid7>) -> Result<(Index, ReadMode), GraphError> {
    let git = |e: graphref::Error| {
        GraphError::failure(Code::ConfigInvalid, format!("{}: {}", e.code, e.message))
    };
    match graphref::resolve(repo).map_err(git)? {
        Some(graph) => {
            let tip = graphref::tip(repo, &graph).map_err(git)?;
            let (root, dir) = location(repo, &graph, expect);
            // The identity first, from the config alone (R3).
            let file = committed::config_file_dir(repo, &tip, &root, &dir)?;
            let value = serde_json::from_slice(&file.bytes).map_err(|e| {
                GraphError::failure(
                    Code::ConfigUnreadable,
                    format!("invalid committed config: {e}"),
                )
            })?;
            identity(&config::from_snapshot(value)?, expect)?;
            let snapshot = committed::load_at_dir(repo, &tip, &root, &dir)?;
            let index = if snapshot.config.work_committed == WorkCommitted::None {
                with_local_work(
                    snapshot.index,
                    &snapshot.config,
                    &store_work::under(&graph.common, &root),
                )?
            } else {
                snapshot.index
            };
            Ok((index, ReadMode::Ref))
        }
        None => {
            config::check_version(repo)?;
            let config = config::load(repo)?;
            identity(&config, expect)?;
            Ok((
                index::build_tolerant_scope_refs(repo, &config)?,
                ReadMode::Checkout,
            ))
        }
    }
}

/// Where in the repository the graph is: its registered root and folder
/// for `expect`; for this command's own graph, the registered graph rooted
/// where `repo` is, else `repo`'s own folder.
fn location(repo: &Path, graph: &graphref::GraphRef, expect: Option<Uuid7>) -> (String, String) {
    let id = match expect {
        Some(id) => Some(id.to_string()),
        None => {
            let prefix = mdkg_format::settings::git::discover(repo)
                .ok()
                .flatten()
                .map(|r| {
                    r.prefix
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/")
                })
                .unwrap_or_default();
            match graph.graph_roots.iter().find(|(_, r)| **r == prefix) {
                Some((id, _)) => Some(id.clone()),
                None => return (prefix, committed::DEFAULT_DIR.to_string()),
            }
        }
    };
    let id = id.unwrap_or_default();
    (
        graph.graph_roots.get(&id).cloned().unwrap_or_default(),
        graph
            .graph_dirs
            .get(&id)
            .cloned()
            .unwrap_or_else(|| committed::DEFAULT_DIR.to_string()),
    )
}

/// Refuses a config that isn't the graph `expect` names, before any node
/// is read.
fn identity(config: &config::Config, expect: Option<Uuid7>) -> Result<(), GraphError> {
    let Some(want) = expect else {
        return Ok(());
    };
    let why = match config.graph_id {
        Some(found) if found == want => return Ok(()),
        Some(found) => format!("it holds graph {found}, not {want}"),
        None => format!("it holds a format 0.6 graph, which has no graph_id, not {want}"),
    };
    Err(GraphError::failure(Code::RefsMapMismatch, why))
}

/// `committed` with the local work beside the store, at `dir`, as a
/// checkout-mode read includes it. Read tolerantly: a file that doesn't
/// parse is skipped, and refs between local and committed nodes aren't
/// checked here (`validate` does that).
fn with_local_work(
    committed: Index,
    config: &config::Config,
    dir: &Path,
) -> Result<Index, GraphError> {
    let Some(ws) = config
        .workspaces
        .iter()
        .find(|w| config::is_root_workspace(w))
    else {
        return Ok(committed);
    };
    if !dir.is_dir() {
        return Ok(committed);
    }
    let mut local_config = config.clone();
    local_config.tolerant = true;
    local_config.store_work_dir = Some(dir.to_path_buf());
    let files = fs_walk::markdown_files(dir, config.limits.max_depth)?;
    let schemas = templates::from_documents(&local_config, std::iter::empty())?.schemas;
    let documents = discovery::Documents {
        by_workspace: vec![(ws.clone(), files)],
    };
    let local = index::build_from(
        Path::new(""),
        &local_config,
        &schemas,
        &documents,
        |p: &Path| index::read_document(p),
    )?;
    let graph_id = committed.graph_id;
    let workspaces = committed.workspaces;
    let mut nodes = committed.nodes;
    nodes.extend(local.nodes);
    Ok(Index::assemble_in(nodes, workspaces, graph_id))
}

/// What a foreign ref names in its own graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// The node, with the type the ref's id names.
    Ok,
    /// No node of that graph has the ref's UUID.
    Missing,
    /// The node, under another type: its id now.
    StaleType(String),
}

/// Checks `r` against `other`, the graph it names, as [`read_graph`] read it.
pub fn check(other: &Index, r: &ForeignRef) -> Checked {
    match other.target(&r.value) {
        RefTarget::Local { stale: false, .. } => Checked::Ok,
        RefTarget::Local { node, stale: true } => Checked::StaleType(node.id.clone()),
        _ => Checked::Missing,
    }
}
