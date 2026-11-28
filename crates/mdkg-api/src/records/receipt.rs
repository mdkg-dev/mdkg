//! Graph interpretation for advisory task receipts. All configuration and
//! documents come from bounded immutable Git objects ([`Captured`]), never
//! the current checkout, local settings or a coordinator/index refresh.
//! Format 0.7 has fixed schemas; legacy graphs need captured templates and
//! are unavailable here. Active config changes, malformed nodes or
//! ambiguous identities refuse the phase. Construction is capped at 30 s and
//! 1024 graph/workspace/document roots. Unrelated config blobs count against
//! capture capacity but their content is not interpreted as active policy.
//! The launcher's receipt collector (`mdkg-run`) captures the span and
//! resolves its tasks through [`TaskGraphs`].

use std::collections::BTreeSet;

use mdkg_coord::Scope;
use mdkg_format::{
    NodeId,
    node::{FormatVersion, Node, ParseOptions, WORK_TYPES, parse_node},
    settings,
};
use mdkg_graph::config::{self, Config};

/// The bounded, immutable inputs a span captured: its graph configs, its
/// tracked folders and leaf spellings.
pub trait Captured {
    /// Every graph root a policy file sits under, removed ones included.
    fn policy_roots(&self) -> BTreeSet<String>;
    /// The graph config at `graph_root`, refused when it changed in the span.
    fn config(&self, graph_root: &str) -> Result<&[u8], String>;
    /// Refuses a folder a tracked leaf obstructs; an absent one passes.
    fn directory(&self, path: &str) -> Result<(), String>;
    /// Exact tracked leaf spellings, paths removed during the span included.
    fn paths(&self) -> Box<dyn Iterator<Item = &str> + '_>;
}

/// A work document's receipt facts: its coordinator key
/// (`<node folder>#<bare id>`, lowercase), whether it's done, its type and
/// title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDoc {
    pub key: String,
    pub done: bool,
    pub node_type: String,
    pub title: String,
}

#[derive(Debug)]
struct Graph {
    root: Scope,
    config: Config,
    /// Discovery uses enabled workspaces; coordinator keys use every folder.
    documents: Vec<String>,
    folders: Vec<Scope>,
}

/// The graphs a captured span holds below one selected root, validated for
/// one stable layout across the span.
#[derive(Debug)]
pub struct TaskGraphs {
    graphs: Vec<Graph>,
    roots: Vec<String>,
}

fn join(parts: &[&str]) -> String {
    parts
        .iter()
        .flat_map(|p| p.split('/'))
        .filter(|p| !p.is_empty() && *p != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn below(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.starts_with('/'))
}

impl Graph {
    fn discovers(&self, path: &str) -> bool {
        path.ends_with(".md")
            && !path.ends_with("/core/core.md")
            && self.documents.iter().any(|folder| below(path, folder))
    }

    fn parse(&self, path: &str, bytes: &[u8]) -> Result<Node, String> {
        let options = ParseOptions {
            work_status: &self.config.status_enum,
            priority_min: self.config.priority_min,
            priority_max: self.config.priority_max,
            templates: mdkg_format::schema07::schemas(),
            allow_extension_keys: true,
            format: self.config.format,
        };
        let node = parse_node(
            std::str::from_utf8(bytes).map_err(|_| "node is not UTF-8")?,
            path,
            &options,
        )
        .map_err(|e| e.to_string())?;
        if node.identity.is_some() {
            return Err("legacy node identity is unsupported".into());
        }
        Ok(node)
    }
}

impl TaskGraphs {
    /// The graphs at and below `selected_root` (repository-relative) that
    /// `captured` holds, refusing an ambiguous or obstructed layout.
    pub fn new(captured: &dyn Captured, selected_root: &str) -> Result<Self, String> {
        let started = std::time::Instant::now();
        let selected = Scope::new(selected_root);
        if selected.as_str() != selected_root || selected_root.starts_with("..") {
            return Err("invalid selected graph root".into());
        }
        let policy_roots = captured.policy_roots();
        if policy_roots.len() > 1024 {
            return Err("too many captured graph roots".into());
        }
        let mut pending = BTreeSet::from([selected_root.to_string()]);
        let mut visited = BTreeSet::new();
        let mut workspace_count = 0usize;
        let mut graphs = Vec::new();
        let mut roots = BTreeSet::new();
        let mut graph_roots = BTreeSet::new();
        while let Some(root) = pending.pop_first() {
            if !visited.insert(root.clone()) {
                continue;
            }
            if started.elapsed() > std::time::Duration::from_secs(30) {
                return Err("configuration parsing time limit exceeded".into());
            }
            let bytes = captured.config(&root)?;
            let path = join(&[&root, config::CONFIG_PATH]);
            let root_scope = Scope::new(&root);
            if !graph_roots.insert(root_scope.clone()) {
                return Err("ambiguous graph roots".into());
            }
            let input = settings::Input::parse(
                settings::Origin::file(settings::Layer::Project, &path),
                bytes,
            )
            .map_err(|e| e.to_string())?;
            let config = config::from_snapshot(input.value).map_err(|e| e.to_string())?;
            if config.format != FormatVersion::V07 {
                return Err("legacy graph schemas are unavailable".into());
            }
            workspace_count = workspace_count.saturating_add(config.workspaces.len());
            if workspace_count > 1024 {
                return Err("too many captured workspaces".into());
            }
            let mut folders = BTreeSet::from([Scope::new(join(&[&root, ".mdkg"]))]);
            let mut documents = BTreeSet::new();
            for workspace in &config.workspaces {
                let folder = join(&[&root, &workspace.path, &workspace.mdkg_dir]);
                captured.directory(&folder)?;
                folders.insert(Scope::new(&folder));
                if workspace.enabled {
                    for section in ["core", "design", "work"] {
                        let dir = join(&[&folder, section]);
                        captured.directory(&dir)?;
                        documents.insert(dir.clone());
                        roots.insert(dir);
                    }
                }
            }
            for candidate in &policy_roots {
                let candidate_scope = Scope::new(candidate);
                if selected.contains(&candidate_scope)
                    && documents.iter().any(|d| {
                        let document = Scope::new(d);
                        document.overlaps(&candidate_scope)
                    })
                    && !visited.contains(candidate)
                {
                    pending.insert(candidate.clone());
                }
            }
            // A graph index would discover a node twice under overlapping
            // enabled document roots. Refuse that ambiguous layout.
            let dirs: Vec<_> = documents.iter().map(Scope::new).collect();
            for (i, dir) in dirs.iter().enumerate() {
                if dirs[i + 1..].iter().any(|other| dir.overlaps(other)) {
                    return Err("overlapping enabled document roots".into());
                }
            }
            graphs.push(Graph {
                root: root_scope,
                config,
                documents: documents.into_iter().collect(),
                folders: folders.into_iter().collect(),
            });
        }
        if roots.len() > 1024 {
            return Err("too many captured document roots".into());
        }
        // Detect case-folded aliases even on a case-sensitive checkout.
        let mut scopes = BTreeSet::new();
        for root in &roots {
            if !scopes.insert(Scope::new(root)) {
                return Err("ambiguous document roots".into());
            }
        }
        // Git pathspecs are literal and case-sensitive; coordinator scopes are
        // not. Never silently omit a differently spelled subtree (including a
        // path removed earlier in the span), or follow an obstructing ancestor.
        let spellings: Vec<_> = roots.iter().map(|r| (r, Scope::new(r))).collect();
        for path in captured.paths() {
            if started.elapsed() > std::time::Duration::from_secs(30) {
                return Err("configuration parsing time limit exceeded".into());
            }
            let path_scope = Scope::new(path);
            for (folder, scope) in &spellings {
                if path_scope.contains(scope) {
                    return Err("document root is obstructed by a tracked leaf".into());
                }
                if scope.contains(&path_scope) && !below(path, folder) {
                    return Err("document root spelling differs from the committed tree".into());
                }
            }
        }
        Ok(Self {
            graphs,
            roots: roots.into_iter().collect(),
        })
    }

    /// Repository-relative node folders from the validated layout, passed
    /// as literal Git pathspecs.
    pub fn roots(&self) -> &[String] {
        &self.roots
    }

    /// Whether some graph discovers a document at `path`.
    pub fn candidate(&self, path: &str) -> bool {
        self.graphs.iter().any(|g| g.discovers(path))
    }

    /// The work document at `path`, read from `bytes` by the innermost
    /// graph that discovers it; `None` for a valid non-work document.
    pub fn resolve(&self, path: &str, bytes: &[u8]) -> Result<Option<TaskDoc>, String> {
        let graph = self
            .graphs
            .iter()
            .filter(|g| g.discovers(path))
            .max_by_key(|g| g.root.as_str().len())
            .ok_or("no discovering graph")?;
        let node = graph.parse(path, bytes)?;
        if !WORK_TYPES.contains(&node.node_type.as_str()) {
            return Ok(None);
        }
        let folder = self.identity_folder(path)?;
        Ok(Some(TaskDoc {
            key: format!(
                "{}#{}",
                folder.as_str().to_lowercase(),
                node.id.to_ascii_lowercase()
            ),
            done: node.status.as_deref() == Some("done"),
            node_type: node.node_type,
            title: node.title,
        }))
    }

    /// Graph-wide identities of the document at `path`, one per graph that
    /// discovers it.
    pub fn unique_identities(&self, path: &str, bytes: &[u8]) -> Result<Vec<String>, String> {
        // One document may be discovered by an outer graph and a nested one.
        // Validate under every applicable config and enforce each UUID domain.
        self.graphs
            .iter()
            .filter(|g| g.discovers(path))
            .map(|g| {
                let node = g.parse(path, bytes)?;
                let id = NodeId::parse(&node.id).map_err(|e| e.to_string())?;
                Ok(format!("{}#{}", g.root.as_str().to_lowercase(), id.uuid()))
            })
            .collect()
    }

    fn identity_folder(&self, path: &str) -> Result<&Scope, String> {
        let scope = Scope::new(path);
        self.graphs
            .iter()
            .filter(|g| g.root.contains(&scope))
            .filter_map(|g| {
                g.folders
                    .iter()
                    .filter(|f| **f != scope && f.contains(&scope))
                    .max_by_key(|f| f.as_str().len())
                    .map(|f| (g, f))
            })
            .max_by_key(|(g, _)| g.root.as_str().len())
            .map(|(_, f)| f)
            .ok_or_else(|| "no canonical node folder".into())
    }
}
