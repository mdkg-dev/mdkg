//! Where a graph is, as its reads and lease keys need it: its root, the
//! worktree's top, the root's path inside it, and in ref mode the cache
//! folder that holds the graph's folders. A lease key and a scope are
//! worked out here, with no git call beyond the graph ref's committed
//! workspaces.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mdkg_coord::Scope;
use mdkg_graph::config;

/// Ref mode's part of a place: the cache folder that is the graph root,
/// and the graph-owned folders (repository-relative: `.mdkg`, ...) it
/// holds. Any other path is in the checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefPaths {
    pub root: PathBuf,
    pub paths: Vec<String>,
}

impl RefPaths {
    /// Whether repository-relative `rel` lies in a graph folder (as scopes
    /// match: ASCII case ignored).
    pub fn holds(&self, rel: &str) -> bool {
        let scope = Scope::new(rel.trim_start_matches("./"));
        self.paths
            .iter()
            .any(|p| Scope::new(p.as_str()).contains(&scope))
    }
}

/// A graph's place: see the module's documentation.
#[derive(Debug)]
pub struct Place {
    pub root: PathBuf,
    /// The worktree's top folder; leaf paths are relative to it.
    pub top: PathBuf,
    /// The graph root's path inside the worktree (`""` or `sub/dir/`).
    pub prefix: String,
    /// Ref mode: the cache and the graph folders it holds.
    pub refs: Option<Arc<RefPaths>>,
    /// The node folders' names and scopes, read from the config once.
    folders: OnceCell<(Vec<String>, Vec<Scope>)>,
    /// Under `work.committed: none`, the store's work folder.
    store_work: OnceCell<Option<PathBuf>>,
    /// Each store-folder node file's UUID, read once per command;
    /// `None` for a file that names no id.
    store_ids: RefCell<HashMap<PathBuf, Option<String>>>,
    /// The graph ref's tip, when the graph is read there from git, with no
    /// folder of its files ([`crate::Graph::bind_tip_files`]).
    tip: Option<Arc<crate::graph_ref::TipFiles>>,
}

impl Place {
    pub fn new(root: PathBuf, top: PathBuf, prefix: String, refs: Option<Arc<RefPaths>>) -> Self {
        Self {
            root,
            top,
            prefix,
            refs,
            folders: OnceCell::new(),
            store_work: OnceCell::new(),
            store_ids: RefCell::default(),
            tip: None,
        }
    }

    /// The place of a graph-ref graph read at the graph ref's tip, from
    /// git, in the checkout at `top`: no folder holds its files, so its
    /// node folders and store folder are the tip config's, its files'
    /// spellings are the tree's own, and its files are read from the tip
    /// ([`Place::graph_file`]).
    pub fn at_tip(
        top: PathBuf,
        tip: Arc<crate::graph_ref::TipFiles>,
    ) -> Result<Self, mdkg_graph::GraphError> {
        let paths = mdkg_graph::graphref::graph_paths(tip.config())
            .map_err(crate::leases::graph::from_ref)?;
        let place = Self {
            tip: Some(Arc::clone(&tip)),
            ..Self::new(
                top.clone(),
                top.clone(),
                String::new(),
                Some(Arc::new(RefPaths { root: top, paths })),
            )
        };
        place
            .store_work
            .set(tip.config().store_work_dir.clone())
            .ok();
        Ok(place)
    }

    /// A graph file's bytes, `rel` from the graph root (an absolute path
    /// is a store-folder node's): from the graph ref's tip when the place
    /// is read there, else from disk. `None` when it can't be read.
    pub fn graph_file(&self, rel: &str) -> Option<Vec<u8>> {
        match &self.tip {
            Some(tip) => tip.file(rel),
            None => std::fs::read(self.root.join(rel)).ok(),
        }
    }

    pub fn scope_for(&self, graph_path: &str) -> Scope {
        if let Some(scope) = self.store_scope(graph_path) {
            return scope;
        }
        Scope::new(format!("{}{graph_path}", self.prefix))
    }

    /// Under profile C, a node file in the store's work folder is leased
    /// and recorded as `node:<uuid>`, its id's UUID (format 3.1, 9.1):
    /// a name, the same from every worktree and under any file
    /// name or type, so a rename or a retype keeps its lease and states, and
    /// never a path git settles. The only place such a scope is built. A
    /// file there that names no id gets the empty `node:`, which
    /// a lease never takes.
    pub fn store_scope(&self, graph_path: &str) -> Option<Scope> {
        if !mdkg_graph::store_work::is_store_path(graph_path) {
            return None;
        }
        // Only a file in this graph's store work folder: any other absolute
        // path is a path, never a node's name.
        let dir = self
            .store_work
            .get_or_init(|| config::load(&self.root).ok().and_then(|c| c.store_work_dir))
            .as_ref()?;
        let full = self.root.join(graph_path);
        if !full.starts_with(dir) {
            return None;
        }
        let uuid = self
            .store_ids
            .borrow_mut()
            .entry(full.clone())
            .or_insert_with(|| store_node_uuid(&full, graph_path))
            .clone();
        Some(Scope::new(format!(
            "{STORE_SCOPE_PREFIX}{}",
            uuid.unwrap_or_default()
        )))
    }

    pub fn graph_scope(&self) -> Scope {
        self.scope_for(".mdkg")
    }

    /// Another graph in this worktree, its root at `dir` (from the top):
    /// it shares this one's top, so deriving each node's lease key needs
    /// no git call.
    pub fn nested(&self, dir: &str) -> Place {
        Place::new(
            self.disk_base(dir).join(dir),
            self.top.clone(),
            if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            },
            self.refs.clone(),
        )
    }

    /// Where repository-relative `rel` is on disk: in ref mode, a graph
    /// path is in the cache, which mirrors the repository's layout; any
    /// other path is in the checkout.
    pub fn disk_base(&self, rel: &str) -> &Path {
        match &self.refs {
            Some(refs) if refs.holds(rel) => &refs.root,
            _ => &self.top,
        }
    }

    /// `rel` (from the repository's top) as the disk spells it: each
    /// existing segment matched in any letter case, the rest as given.
    pub fn on_disk(&self, rel: &str) -> String {
        // At the tip the tree's spellings are the index's own.
        if self.tip.is_some() {
            return rel.to_owned();
        }
        let mut here = self.disk_base(rel).to_path_buf();
        let mut out: Vec<String> = Vec::new();
        let mut parts = rel.split('/').filter(|p| !p.is_empty()).peekable();
        while let Some(part) = parts.next() {
            let found = if here.join(part).exists() {
                Some(part.to_string())
            } else {
                std::fs::read_dir(&here).ok().and_then(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .find(|name| name.eq_ignore_ascii_case(part))
                })
            };
            match found {
                Some(name) => {
                    here.push(&name);
                    out.push(name);
                }
                None => {
                    out.push(part.to_string());
                    out.extend(parts.map(String::from));
                    break;
                }
            }
        }
        out.join("/")
    }

    /// The graph that has `scope` as a node file: the nearest graph root
    /// above it (this graph's included) whose node folders hold it, `None`
    /// for this graph or when none does. In a repository with several
    /// graphs it may not be this one.
    pub fn graph_of(&self, scope: &Scope) -> Option<Place> {
        // Ref mode's graph is the repository root's, alone at its tip.
        if self.tip.is_some() {
            return None;
        }
        let spelled = self.on_disk(scope.as_str());
        let parts: Vec<&str> = spelled.split('/').collect();
        for i in (0..parts.len()).rev() {
            let dir = parts[..i].join("/");
            if dir.eq_ignore_ascii_case(self.prefix.trim_end_matches('/')) {
                if self.node_file(scope) {
                    return None;
                }
                continue;
            }
            if self
                .disk_base(&dir)
                .join(&dir)
                .join(config::CONFIG_PATH)
                .is_file()
            {
                let graph = self.nested(&dir);
                if graph.node_file(scope) {
                    return Some(graph);
                }
            }
        }
        None
    }

    /// The node folders, by folder name (lowercase) and by scope: this
    /// graph's `.mdkg` and each workspace's (`.` is the graph root's own),
    /// the lease-key input. The workspaces are the graph ref's committed
    /// config's, the list the gate reads a node's leases by, never the
    /// checkout's own edit (Terra's code review #10490, the major; #6919
    /// call 2); the checkout's config only where no graph-ref config
    /// resolves (`graph_ref_workspaces`, a residual the
    /// edd names). A config that can't be read gives this graph's `.mdkg`
    /// alone.
    pub fn node_folders(&self) -> &(Vec<String>, Vec<Scope>) {
        self.folders.get_or_init(|| {
            let mut names = vec![".mdkg".to_string()];
            let mut folders = vec![self.graph_scope()];
            let at_tip = self.tip.as_ref().map(|t| t.config().workspaces.clone());
            let workspaces = at_tip
                .or_else(|| crate::graph_ref::graph_ref_workspaces(&self.top, &self.prefix))
                .unwrap_or_else(|| {
                    config::load(&self.root)
                        .map(|c| c.workspaces)
                        .unwrap_or_default()
                });
            for w in workspaces {
                if let Some(name) = w.mdkg_dir.trim_matches('/').rsplit('/').next() {
                    names.push(name.to_lowercase());
                }
                folders.push(self.scope_for(&workspace_folder(&w)));
            }
            (names, folders)
        })
    }

    /// The node folder holding `scope`, the innermost if folders nest.
    pub fn node_folder_of(&self, scope: &Scope) -> Option<&Scope> {
        innermost_node_folder(&self.node_folders().1, scope)
    }

    /// The key a node's lease is held under: the node folder holding its
    /// file and its bare id, so every graph that opens the file keys it
    /// the same (ids repeat across graphs and workspaces).
    pub fn node_key(&self, scope: &Scope, qid: &str) -> String {
        // In the graph that has the file as a node, so every graph keys it
        // the same, even where one graph's workspace sits in another's.
        let other = self.graph_of(scope);
        let graph = other.as_ref().unwrap_or(self);
        let folder = graph
            .node_folder_of(scope)
            .cloned()
            .unwrap_or_else(|| graph.graph_scope());
        let id = qid.split_once(':').map_or(qid, |(_, id)| id);
        format!(
            "{}#{}",
            folder.as_str().to_lowercase(),
            id.to_ascii_lowercase()
        )
    }

    /// Whether `scope` may be a node's file: a `.md` file in a node folder.
    pub fn node_file(&self, scope: &Scope) -> bool {
        scope.as_str().to_ascii_lowercase().ends_with(".md") && self.node_folder_of(scope).is_some()
    }
}

/// The prefix of a profile C node's scope, `node:<uuid>` (format 9.1);
/// [`Place::store_scope`] is the only place one is built.
pub const STORE_SCOPE_PREFIX: &str = "node:";

/// The UUID a store-folder node file's id names, read with the format's
/// own frontmatter parser. `None` when the file can't be read or names no
/// node id.
fn store_node_uuid(path: &Path, label: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    // Store nodes exist only in format 0.7 graphs: its lexical rules.
    let lex = mdkg_format::frontmatter::Lexical::Ascii;
    let parsed = mdkg_format::frontmatter::parse_with(&text, label, lex).ok()?;
    let id = parsed.frontmatter.get("id")?.as_str()?;
    let id = mdkg_format::NodeId::parse(id).ok()?;
    Some(id.uuid().to_string().to_ascii_lowercase())
}

/// Whether `scope` is a profile C node's: the one test every
/// caller uses, so the scope's spelling lives in one place.
pub fn is_store_scope(scope: &Scope) -> bool {
    is_store_name(scope.as_str())
}

/// [`is_store_scope`] for text a user typed or a record holds.
pub fn is_store_name(text: &str) -> bool {
    text.starts_with(STORE_SCOPE_PREFIX)
}

/// A workspace's node folder relative to its graph's root: its `path`
/// then its `mdkg_dir`, without `.` or empty segments (the root
/// workspace's is `.mdkg`). Enabled or not, as lease keys have always
/// counted it.
pub fn workspace_folder(w: &config::Workspace) -> String {
    let dir: Vec<&str> = w
        .path
        .split('/')
        .chain(w.mdkg_dir.split('/'))
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    dir.join("/")
}

/// The lease-key rule for the folder of the node file at `file`: of
/// `folders` (a graph's node folders, [`workspace_folder`]'s), the
/// innermost that holds it, so a file under a workspace nested in
/// another's folder keys in the nested one. Lease creation
/// ([`Place::node_key`]) and the ledger's graph-ref lookup
/// (`entry::graph_ref_folder`) both call it, so a node's lease and the
/// gate's view of who holds it never disagree (Terra's code review
/// #10220, blocker 1, with the orchestrator's call).
pub fn innermost_node_folder<'a>(folders: &'a [Scope], file: &Scope) -> Option<&'a Scope> {
    folders
        .iter()
        .filter(|f| f.contains(file) && *f != file)
        .max_by_key(|f| f.as_str().len())
}
