//! Node records, the fields a read picks from them, and the filters
//! `list` and `search` take: what the graph reads return.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use mdkg_coord::Scope;
use mdkg_format::Code;
use mdkg_graph::query::{Filters, TagsMode};
use mdkg_graph::{Config, GraphError, IndexNode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::view::{CoordinationRecord, View};

pub mod receipt;

/// The source for a turn's named task reads. Ref-mode reads are pinned to
/// the published graph tip and never bind the writable cache or store.
#[derive(Debug)]
pub struct TaskTagReader {
    root: PathBuf,
    top: PathBuf,
    config: Config,
    committed: Option<(mdkg_git::source::SourceRepo, String)>,
    templates: mdkg_graph::templates::Templates,
}

impl TaskTagReader {
    pub fn open(root: &Path) -> Result<Self, GraphError> {
        let io_error = |e: std::io::Error| GraphError::failure(Code::IoReadFailed, e.to_string());
        let checkout = mdkg_git::checked_worktree(root).map_err(io_error)?;
        let root = root.canonicalize().map_err(io_error)?;
        let resolved = if root == checkout.top {
            crate::record::publish::resolve(&checkout.top, &root)?
        } else {
            // A graph in a checkout subfolder owns its local files, as
            // the kernel's graph open does for the same root.
            None
        };
        let (config, committed) = match resolved {
            Some(resolved) => (
                resolved.config,
                Some((
                    mdkg_git::source::SourceRepo::of_checkout(&root).map_err(io_error)?,
                    resolved.tip,
                )),
            ),
            None => (mdkg_graph::config::load(&root)?, None),
        };
        let templates = mdkg_graph::templates::load(&root, &config)?;
        Ok(Self {
            root,
            top: checkout.top,
            config,
            committed,
            templates,
        })
    }

    /// `path` is the node lease's scope relative to the repository root.
    /// Only a readable node with the exact id in this graph can opt in.
    pub fn has_tag(&self, id: &str, path: &Path, tag: &str) -> Option<bool> {
        use mdkg_graph::discovery::is_node_document;
        let prefix = self.root.strip_prefix(&self.top).ok()?;
        let rel = path.strip_prefix(prefix).ok()?.to_str()?;
        let in_workspace = self
            .config
            .workspaces
            .iter()
            .filter(|w| w.enabled)
            .any(|w| {
                let dir = Scope::new(format!("{}/{}", w.path, w.mdkg_dir));
                Path::new(rel)
                    .strip_prefix(dir.as_str())
                    .ok()
                    .and_then(Path::to_str)
                    .is_some_and(|name| is_node_document(name, self.config.limits.max_depth))
            });
        if !in_workspace {
            return None;
        }
        let limit = self.config.limits.max_file_bytes;
        let bytes = match &self.committed {
            Some((repo, tip)) => repo.read_regular_file(tip, rel, limit).ok()??,
            None => read_task_file(&self.top, path, limit)?,
        };
        let options = mdkg_graph::index::parse_options(&self.config, &self.templates.schemas);
        let node =
            mdkg_format::node::parse_node(std::str::from_utf8(&bytes).ok()?, id, &options).ok()?;
        (node.id == id
            && node.identity.is_none()
            && mdkg_graph::store_work::STORE_WORK_TYPES.contains(&node.node_type.as_str()))
        .then(|| node.tags.iter().any(|value| value == tag))
    }
}

fn read_task_file(top: &Path, path: &Path, limit: u64) -> Option<Vec<u8>> {
    use rustix::fs::{Mode, OFlags, open};
    crate::record::edits::refuse_linked_folders(top, path.to_str()?).ok()?;
    let fd = open(
        top.join(path),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = std::fs::File::from(fd);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// A reference as agents should write it: the bare id in the root
/// workspace, `ws:id` elsewhere.
pub fn display_ref(qid: &str) -> String {
    qid.strip_prefix("root:").unwrap_or(qid).to_string()
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum FieldValue {
    String(String),
    Bool(bool),
    List(Vec<String>),
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct Edges {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relates: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_refs: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
}

impl Edges {
    fn is_empty(&self) -> bool {
        self.parent.is_none()
            && self.epic.is_none()
            && self.prev.is_none()
            && self.next.is_none()
            && self.relates.is_empty()
            && self.refs.is_empty()
            && self.blocked_by.is_empty()
            && self.blocks.is_empty()
            && self.context_refs.is_empty()
            && self.evidence_refs.is_empty()
    }
}

/// One node. Only `id` is always present: commands pick fields.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct NodeRecord {
    pub id: String,
    /// The id a migrated node had in 0.6.0 (`task-4`), still a handle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_id: Option<String>,
    /// Present only outside the root workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub node_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The effective status: the coordinator's state if it has one,
    /// otherwise the lasting status in the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// `false` for a node that reads `done (unsettled)`: a done file whose
    /// revision didn't settle. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edges: Option<Edges>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// Relative to the repository root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Type-specific frontmatter (goal, loop and archive keys).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, FieldValue>,
    /// The node's extension keys (`x-<namespace>.<field>…`, format 0.7
    /// section 8), each under its full stored key with its stored value.
    /// mdkg never interprets them. Absent when the node has none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, FieldValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordination: Option<CoordinationRecord>,
    /// The markdown after the frontmatter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

pub const NODE_FIELDS: &[&str] = &[
    "id",
    "ws",
    "type",
    "title",
    "status",
    "settled",
    "priority",
    "tags",
    "owners",
    "links",
    "artifacts",
    "aliases",
    "skills",
    "edges",
    "created",
    "updated",
    "path",
    "fields",
    "extensions",
    "coordination",
    "body",
    "legacy_id",
];

/// Default compact node fields for `list` and `search` output.
pub const DEFAULT_LIST_FIELDS: &[&str] = &[
    "id",
    "legacy_id",
    "ws",
    "type",
    "title",
    "status",
    "priority",
    "path",
];

fn refs(values: &[String]) -> Vec<String> {
    values.iter().map(|v| display_ref(v)).collect()
}

impl NodeRecord {
    pub fn from_node(node: &IndexNode) -> Self {
        let e = &node.edges;
        let edges = Edges {
            parent: e.parent.as_deref().map(display_ref),
            epic: e.epic.as_deref().map(display_ref),
            prev: e.prev.as_deref().map(display_ref),
            next: e.next.as_deref().map(display_ref),
            relates: refs(&e.relates),
            refs: refs(&node.refs),
            blocked_by: refs(&e.blocked_by),
            blocks: refs(&e.blocks),
            context_refs: refs(&e.context_refs),
            evidence_refs: refs(&e.evidence_refs),
        };
        let values = |fm: &mdkg_format::Frontmatter| -> BTreeMap<String, FieldValue> {
            fm.entries()
                .iter()
                .map(|(k, v)| {
                    let value = match v {
                        mdkg_format::Value::String(s) => FieldValue::String(s.clone()),
                        mdkg_format::Value::Bool(b) => FieldValue::Bool(*b),
                        mdkg_format::Value::List(items) => FieldValue::List(items.clone()),
                    };
                    (k.clone(), value)
                })
                .collect()
        };
        let fields = values(&node.attributes);
        let extensions = values(&node.extensions);
        let body = node
            .body
            .trim_end_matches(mdkg_format::js::is_js_whitespace)
            .trim_start_matches(['\n', '\r']);
        Self {
            id: node.id.clone(),
            legacy_id: node.legacy_id.clone(),
            ws: (node.ws != "root").then(|| node.ws.clone()),
            node_type: Some(node.node_type.clone()),
            title: Some(node.title.clone()),
            status: node.status.clone(),
            settled: (node.status.as_deref() == Some(crate::settled::UNSETTLED)).then_some(false),
            priority: node.priority,
            tags: node.tags.clone(),
            owners: node.owners.clone(),
            links: node.links.clone(),
            artifacts: node.artifacts.clone(),
            aliases: node.aliases.clone(),
            skills: node.skills.clone(),
            edges: (!edges.is_empty()).then_some(edges),
            created: Some(node.created.clone()),
            updated: Some(node.updated.clone()),
            path: Some(node.path.clone()),
            fields,
            extensions,
            coordination: None,
            body: (!body.is_empty()).then(|| body.to_string()),
        }
    }

    /// The record with only `fields` (empty means all). `id` and `ws` are
    /// always kept, so records from different workspaces stay distinct;
    /// `settled` comes with `status`.
    pub fn select(&self, fields: &[String]) -> Value {
        let value = serde_json::to_value(self).unwrap_or(Value::Null);
        if fields.is_empty() {
            return value;
        }
        match value {
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .filter(|(k, _)| {
                        k == "id"
                            || k == "ws"
                            || fields
                                .iter()
                                .any(|f| f == k || (k == "settled" && f == "status"))
                    })
                    .collect(),
            ),
            other => other,
        }
    }
}

/// Parses `--fields`. `None` means the command's default; `all` means every
/// field.
pub fn parse_fields(raw: Option<&str>, default: &[&str]) -> Result<Vec<String>, GraphError> {
    let Some(raw) = raw else {
        return Ok(default.iter().map(|f| f.to_string()).collect());
    };
    // `refs` is what `new --refs` writes and `show` prints; its field is
    // `edges`, which holds them with the other edge kinds.
    let mut names: Vec<String> = Vec::new();
    for f in raw.split(',').map(|f| f.trim().to_lowercase()) {
        let f = if f == "refs" { "edges".to_string() } else { f };
        if !f.is_empty() && !names.contains(&f) {
            names.push(f);
        }
    }
    if names.is_empty() {
        return Err(
            GraphError::usage(Code::UsageUnknownField, "--fields names no field")
                .with_hint(format!("valid fields: {}, or all", NODE_FIELDS.join(", "))),
        );
    }
    if names.iter().any(|n| n == "all") {
        return Ok(Vec::new());
    }
    if let Some(bad) = names.iter().find(|n| !NODE_FIELDS.contains(&n.as_str())) {
        return Err(
            GraphError::usage(Code::UsageUnknownField, format!("unknown field {bad}")).with_hint(
                format!(
                    "valid fields: {}, or all (refs is edges)",
                    NODE_FIELDS.join(", ")
                ),
            ),
        );
    }
    Ok(names)
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListData {
    pub count: usize,
    #[schemars(with = "Vec<NodeRecord>")]
    pub nodes: Vec<Value>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ShowData {
    #[schemars(with = "NodeRecord")]
    pub node: Value,
    /// For a pointer node (one with `x-mdkg.source.*` keys), what reading
    /// its source gave, as `pack` gives it in `data.sources`; the target's
    /// text isn't shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_read: Option<crate::pack::PointerRead>,
}

/// Flag values are matched case-insensitively, as 0.6.0 does. An empty
/// `--ws` is a usage error, as for the other filters.
pub fn workspace_filter(value: Option<&str>) -> Result<Option<String>, GraphError> {
    let Some(v) = value.map(|v| mdkg_format::js::trim(v).to_lowercase()) else {
        return Ok(None);
    };
    if v.is_empty() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "--ws names no value",
        ));
    }
    Ok(Some(v).filter(|v| v != "all"))
}

/// An unknown workspace isn't quoted: what was typed may be anything.
pub fn check_workspace(config: &Config, ws: Option<&str>) -> Result<(), GraphError> {
    if let Some(ws) = ws
        && !config.workspaces.iter().any(|w| w.alias == ws)
        && !config.subgraphs.iter().any(|s| s == ws)
    {
        // Only workspaces that are indexed: a disabled one or a subgraph
        // would match nothing.
        let mut known: Vec<&str> = config
            .workspaces
            .iter()
            .filter(|w| w.enabled)
            .map(|w| w.alias.as_str())
            .collect();
        known.push("all");
        return Err(GraphError::not_found(
            Code::ConfigUnknownWorkspace,
            "--ws names a workspace that isn't configured",
        )
        .with_hint(format!("workspaces: {}", known.join(", "))));
    }
    Ok(())
}

/// A comma-separated filter's values, trimmed and lowercased. A flag given
/// with no value at all is a usage error, not "no filter".
fn filter_values(flag: &str, raw: &[String], code: Code) -> Result<Vec<String>, GraphError> {
    let values: Vec<String> = raw
        .iter()
        .map(|v| mdkg_format::js::trim(v).to_lowercase())
        .filter(|v| !v.is_empty())
        .collect();
    if values.is_empty() && !raw.is_empty() {
        return Err(GraphError::usage(code, format!("{flag} names no value")));
    }
    Ok(values)
}

/// Every status a node can show: the config's work statuses, `archived`
/// for goals, decision statuses, and the coordinator's effective ones.
fn known_statuses(config: &Config) -> Vec<String> {
    let mut known: Vec<String> = config
        .status_enum
        .iter()
        .map(|s| s.to_lowercase())
        .collect();
    let extra = [
        "archived",
        "progress",
        "review",
        "blocked",
        crate::settled::UNSETTLED,
        crate::settled::UNKNOWN,
    ];
    for s in extra.iter().chain(mdkg_format::node::DEC_STATUS) {
        if !known.iter().any(|k| k == s) {
            known.push((*s).to_string());
        }
    }
    known
}

/// The filter flags `list` and `search` take, as typed.
#[derive(Debug, Clone, Copy, Default)]
pub struct FilterFlags<'a> {
    pub node_type: &'a [String],
    pub status: &'a [String],
    pub tags: &'a [String],
    /// Nodes need all the tags, not any.
    pub tags_all: bool,
}

/// The filters for `list` and `search`. A value that can't match any node,
/// such as a misspelt status, is a usage error rather than an empty result.
pub fn filters(
    flags: FilterFlags<'_>,
    config: &Config,
    ws: Option<String>,
) -> Result<Filters, GraphError> {
    let node_types = filter_values("--type", flags.node_type, Code::UsageUnknownType)?;
    if node_types
        .iter()
        .any(|t| !mdkg_format::node::ALLOWED_TYPES.contains(&t.as_str()))
    {
        return Err(GraphError::usage(
            Code::UsageUnknownType,
            "--type names a value that isn't a node type",
        )
        .with_hint(format!(
            "valid types: {}",
            mdkg_format::node::ALLOWED_TYPES.join(", ")
        )));
    }
    let statuses = filter_values("--status", flags.status, Code::UsageUnknownStatus)?;
    let known = known_statuses(config);
    if statuses.iter().any(|s| !known.contains(s)) {
        return Err(GraphError::usage(
            Code::UsageUnknownStatus,
            "--status names a value that isn't a status",
        )
        .with_hint(format!("valid statuses: {}", known.join(", "))));
    }
    let tags = filter_values("--tags", flags.tags, Code::UsageInvalidArguments)?;
    Ok(Filters {
        ws,
        node_types,
        statuses,
        tags,
        tags_mode: if flags.tags_all {
            TagsMode::All
        } else {
            TagsMode::Any
        },
        ..Filters::default()
    })
}

/// Sets each node's effective status and settlement state from the view.
pub fn set_effective(view: &View, nodes: &mut [IndexNode]) {
    for n in nodes.iter_mut() {
        n.status = view.effective_status(&n.path, Some(&n.qid), n.status.as_deref());
    }
    view.mark_unsettled(nodes);
}

/// Without the coordinator: only the store can say a done node settled, so a
/// done node with a ledger reads `done (unknown)`.
pub fn mark_unknown(nodes: &mut [IndexNode]) {
    for n in nodes.iter_mut() {
        if crate::settled::unknown_without_store(n) {
            n.status = Some(crate::settled::UNKNOWN.into());
        }
    }
}

/// Node records with the chosen fields, with coordinator state when a chosen
/// field needs it.
pub fn records(view: Option<&View>, nodes: &[&IndexNode], fields: &[String]) -> Vec<Value> {
    let wants_coordination = fields.is_empty() || fields.iter().any(|f| f == "coordination");
    nodes
        .iter()
        .map(|n| {
            let mut record = NodeRecord::from_node(n);
            if wants_coordination && let Some(view) = view {
                record.coordination = view.record(&n.path, Some(&n.qid));
            }
            record.select(fields)
        })
        .collect()
}

/// A list a request gives as an array of texts or as comma-separated text
/// (the CLI's `--type a,b`, a query's form, an MCP array): every value,
/// split at its commas, as the CLI's flags split them.
pub(crate) fn comma_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Given {
        One(String),
        Many(Vec<String>),
    }
    let given = match <Option<Given> as serde::Deserialize>::deserialize(d)? {
        None => return Ok(Vec::new()),
        Some(Given::One(s)) => vec![s],
        Some(Given::Many(v)) => v,
    };
    Ok(given
        .iter()
        .flat_map(|s| s.split(','))
        .map(str::to_owned)
        .collect())
}

/// Words given as one text or as the CLI's words, joined with spaces, as
/// the CLI joins unquoted words.
pub(crate) fn words<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Given {
        One(String),
        Many(Vec<String>),
    }
    Ok(match <Given as serde::Deserialize>::deserialize(d)? {
        Given::One(s) => s,
        Given::Many(v) => v.join(" "),
    })
}

/// `fields` as the CLI gives it (one comma-separated text) or as an array.
fn fields_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Given {
        One(String),
        Many(Vec<String>),
    }
    Ok(
        match <Option<Given> as serde::Deserialize>::deserialize(d)? {
            None => None,
            Some(Given::One(s)) => Some(s),
            Some(Given::Many(v)) => Some(v.join(",")),
        },
    )
}

/// A whole number as a request gives it: a JSON number, integral even
/// when written `5.0` (as MCP's own argument check takes it), or its
/// digits (the CLI and a query give every value as text). `None` for
/// anything else; the refusal never quotes what was given.
pub(crate) fn whole_number(given: &Value) -> Option<i64> {
    match given {
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0)
                .map(|f| f as i64)
        }),
        Value::String(t) => t.trim().parse().ok(),
        _ => None,
    }
}

/// An optional [`whole_number`].
pub(crate) fn integer<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    match <Option<Value> as serde::Deserialize>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(given) => whole_number(&given)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("a number argument isn't a whole number")),
    }
}

/// A flag as a request gives it: a JSON boolean, or the text `true` or
/// `false` (a query gives every value as text, as serve's reads do).
/// Absent or null is `false`; the refusal never quotes what was given.
pub(crate) fn flag<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    match <Option<Value> as serde::Deserialize>::deserialize(d)? {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(b),
        Some(Value::String(t)) if t == "true" || t == "false" => Ok(t == "true"),
        Some(_) => Err(serde::de::Error::custom("a flag argument is true or false")),
    }
}

/// `list` and `search`'s shared filters.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
pub struct FilterRequest {
    /// Only nodes of these types.
    #[serde(default, rename = "type", deserialize_with = "comma_list")]
    pub node_type: Vec<String>,
    /// Only nodes with these statuses.
    #[serde(default, deserialize_with = "comma_list")]
    pub status: Vec<String>,
    /// Only nodes with these tags (any of them, or all with `tags_mode`).
    #[serde(default, deserialize_with = "comma_list")]
    pub tags: Vec<String>,
    /// `any` (the default) or `all`.
    #[serde(default)]
    pub tags_mode: Option<String>,
    /// Only this workspace.
    #[serde(default)]
    pub ws: Option<String>,
    /// The fields each node gives, comma-separated.
    #[serde(default, deserialize_with = "fields_text")]
    pub fields: Option<String>,
}

impl FilterRequest {
    /// Whether nodes need all the tags: `tags_mode` `all`.
    fn tags_all(&self) -> Result<bool, GraphError> {
        match self.tags_mode.as_deref() {
            None | Some("any") => Ok(false),
            Some("all") => Ok(true),
            Some(_) => Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "tags_mode is `any` or `all`",
            )),
        }
    }

    /// The filters these ask for, on `config`'s graph, in workspace `ws`.
    pub fn filters(&self, config: &Config, ws: Option<String>) -> Result<Filters, GraphError> {
        let flags = FilterFlags {
            node_type: &self.node_type,
            status: &self.status,
            tags: &self.tags,
            tags_all: self.tags_all()?,
        };
        filters(flags, config, ws)
    }
}

/// `list`'s request: the CLI's flags.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    #[serde(flatten)]
    pub filters: FilterRequest,
    /// Only the nodes under this epic.
    #[serde(default)]
    pub epic: Option<String>,
    /// Only nodes of this priority.
    #[serde(default, deserialize_with = "integer")]
    pub priority: Option<i64>,
    /// Only blocked nodes.
    #[serde(default, deserialize_with = "flag")]
    pub blocked: bool,
}

/// `show`'s request: the CLI's arguments.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {
    /// The node: a full id, a unique id prefix or a title fragment.
    pub id: String,
    /// The workspace the handle is read in.
    #[serde(default)]
    pub ws: Option<String>,
    /// Every field but the body.
    #[serde(default, deserialize_with = "flag")]
    pub meta: bool,
    /// The fields to give, comma-separated.
    #[serde(default, deserialize_with = "fields_text")]
    pub fields: Option<String>,
}

/// The call's coordinator view ([`crate::view::open`]), with each node's
/// effective status set ([`crate::view::effective_or_warn`]), and its
/// warnings and the store's notices.
pub(crate) fn effective_view(
    call: &crate::Call,
    nodes: &mut [IndexNode],
) -> (Option<View>, Vec<mdkg_format::Diagnostic>) {
    let mut notices = Vec::new();
    let opened = crate::view::open(call, &mut notices);
    let (view, mut warnings) = crate::view::effective_or_warn(opened, nodes);
    warnings.extend(notices);
    (view, warnings)
}

/// The `node.list` operation: the nodes matching every filter, sorted by
/// qid, each with the requested fields.
pub(crate) fn list(call: &crate::Call, req: &ListRequest) -> crate::Report<ListData> {
    list_report(call, req).unwrap_or_else(crate::op::failed)
}

fn list_report(
    call: &crate::Call,
    req: &ListRequest,
) -> Result<crate::Report<ListData>, GraphError> {
    use mdkg_graph::resolve::Resolution;
    use mdkg_index::resolve::{handle_error, resolve_handle, shadowed};
    // Unbound graph files refuse first, before the request is read.
    if call.tip().is_none() {
        call.files()?;
    }
    let fields = parse_fields(req.filters.fields.as_deref(), DEFAULT_LIST_FIELDS)?;
    let config = call.graph_config()?;
    let ws = workspace_filter(req.filters.ws.as_deref())?;
    check_workspace(&config, ws.as_deref())?;
    if req
        .priority
        .is_some_and(|p| !(config.priority_min..=config.priority_max).contains(&p))
    {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "--priority is outside the configured range",
        )
        .with_hint(format!(
            "priorities run from {} to {}",
            config.priority_min, config.priority_max
        )));
    }
    if req
        .filters
        .node_type
        .iter()
        .any(|t| mdkg_format::js::trim(t).eq_ignore_ascii_case("skill"))
    {
        return Err(GraphError::usage(
            Code::UsageUnsupportedType,
            "--type skill is not supported here",
        )
        .with_hint(format!(
            "`{} skills list` lists the skills",
            mdkg_format::program::BIN
        )));
    }
    let mut f = req.filters.filters(&config, ws.clone())?;
    let mut index = call.graph_index(&config)?;
    let (view, mut warnings) = effective_view(call, &mut index.nodes);
    f.priority = req.priority;
    f.blocked = req.blocked;
    if let Some(epic) = &req.epic {
        let epic = mdkg_format::js::trim(epic).to_string();
        if epic.is_empty() {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "--epic names no value",
            ));
        }
        let resolved = resolve_handle(&index, &epic, ws.as_deref());
        warnings.extend(shadowed(&index, &epic, ws.as_deref(), &resolved));
        match resolved {
            Resolution::Ok(qid) => f.epic = Some(qid),
            other => return Err(handle_error(&index, "epic", &epic, &other, ws.as_deref())),
        }
    }
    let mut nodes = mdkg_graph::query::filter(index.nodes.iter(), &f);
    mdkg_graph::query::sort_by_qid(&mut nodes);
    let mut report = crate::Report::ok(ListData {
        count: nodes.len(),
        nodes: records(view.as_ref(), &nodes, &fields),
    });
    report.diagnostics = warnings;
    Ok(report)
}

/// The `node.show` operation: one node, with the requested fields (all but
/// the body with `meta`).
pub(crate) fn show(call: &crate::Call, req: &ShowRequest) -> crate::Report<ShowData> {
    show_report(call, req).unwrap_or_else(crate::op::failed)
}

fn show_report(
    call: &crate::Call,
    req: &ShowRequest,
) -> Result<crate::Report<ShowData>, GraphError> {
    use mdkg_graph::resolve::Resolution;
    use mdkg_index::resolve::{handle_error, resolve_handle, shadowed};
    // Unbound graph files refuse first, before the request is read.
    if call.tip().is_none() {
        call.files()?;
    }
    let mut fields = parse_fields(req.fields.as_deref(), &[])?;
    if req.meta {
        if fields.is_empty() {
            fields = NODE_FIELDS.iter().map(|f| f.to_string()).collect();
        }
        fields.retain(|f| f != "body");
        if fields.is_empty() {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "--meta leaves out the body, so --fields body selects nothing",
            )
            .with_hint("drop --meta to get the body"));
        }
    }
    let config = call.graph_config()?;
    let ws = workspace_filter(req.ws.as_deref())?;
    check_workspace(&config, ws.as_deref())?;
    let mut index = call.graph_index(&config)?;
    let (view, mut warnings) = effective_view(call, &mut index.nodes);
    let id = req.id.as_str();
    let resolved = resolve_handle(&index, id, ws.as_deref());
    warnings.extend(shadowed(&index, id, ws.as_deref(), &resolved));
    let node = match resolved {
        Resolution::Ok(qid) => index.get(&qid).cloned(),
        other => return Err(handle_error(&index, "id", id, &other, ws.as_deref())),
    };
    let Some(node) = node else {
        return Err(crate::leases::repo::no_node_matches());
    };
    // A profile C node's refs to knowledge may target another branch.
    let external = config.subgraphs.iter().map(String::as_str).collect();
    warnings.extend(
        mdkg_graph::graph_checks::branch_local_targets(&index, &external)
            .into_iter()
            .filter(|d| d.node.as_deref() == Some(node.qid.as_str())),
    );
    let lock = match call.tip() {
        Some(tip) => crate::pack::LockAt::Tip(tip),
        None => crate::pack::LockAt::Files(call.files()?),
    };
    let pointer_read =
        crate::pack::Excerpts::new(lock, call.top(), &config, call.switch().read_only())
            .pointer_read(&node);
    let node = records(view.as_ref(), &[&node], &fields)
        .pop()
        .unwrap_or(Value::Null);
    let mut report = crate::Report::ok(ShowData { node, pointer_read });
    report.diagnostics = warnings;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_fields_are_usage_errors_with_the_valid_list() {
        let e = parse_fields(Some("id,colour"), DEFAULT_LIST_FIELDS).unwrap_err();
        assert_eq!(e.code(), Code::UsageUnknownField);
        assert!(e.diagnostic.hint.unwrap().contains("title"));
        assert!(
            parse_fields(Some("all"), DEFAULT_LIST_FIELDS)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_request_takes_the_cli_s_texts_and_a_tool_s_values() {
        // The CLI gives every value as text; MCP gives arrays and numbers.
        let cli: ListRequest = serde_json::from_value(serde_json::json!({
            "type": ["task,bug"], "priority": "2", "fields": "id,title", "tags_mode": "all"
        }))
        .expect("cli");
        assert_eq!(cli.filters.node_type, ["task", "bug"]);
        assert_eq!(cli.priority, Some(2));
        assert_eq!(cli.filters.fields.as_deref(), Some("id,title"));
        let tool: ListRequest = serde_json::from_value(serde_json::json!({
            "type": ["task", "bug"], "priority": 2, "fields": ["id", "title"]
        }))
        .expect("tool");
        assert_eq!(tool.filters.node_type, cli.filters.node_type);
        assert_eq!(tool.priority, Some(2));
        assert_eq!(tool.filters.fields.as_deref(), Some("id,title"));
        let words: crate::search::SearchRequest =
            serde_json::from_value(serde_json::json!({"query": ["a", "b"], "limit": "5"}))
                .expect("search");
        assert_eq!(words.query, "a b");
        assert_eq!(words.limit, Some(5));
        assert!(
            serde_json::from_value::<ListRequest>(serde_json::json!({"colour": "red"})).is_err(),
            "an unknown key is refused"
        );
    }

    #[test]
    fn numbers_take_mcp_s_integral_forms_and_refusals_quote_no_value() {
        // MCP's own argument check takes `5.0` as 5, so the handler does too.
        let req: crate::search::SearchRequest =
            serde_json::from_value(serde_json::json!({"query": "a", "limit": 5.0})).expect("5.0");
        assert_eq!(req.limit, Some(5));
        let pack: crate::pack::PackRequest =
            serde_json::from_value(serde_json::json!({"node": "t", "budget": 900.0}))
                .expect("pack");
        assert_eq!(pack.budget, 900);
        // A value that isn't one is refused without quoting it: a caller may
        // have put a credential there.
        let secret = concat!("sk", "_live_", "not-a-real-value");
        for bad in [
            serde_json::json!({"priority": secret}),
            serde_json::json!({"priority": 2.5}),
        ] {
            let e = serde_json::from_value::<ListRequest>(bad).unwrap_err();
            assert!(!e.to_string().contains("live"), "{e}");
            assert!(!e.to_string().contains("2.5"), "{e}");
        }
        let e = serde_json::from_value::<crate::pack::PackRequest>(
            serde_json::json!({"node": "t", "budget": secret}),
        )
        .unwrap_err();
        assert!(!e.to_string().contains("live"), "{e}");
        let tags = FilterRequest {
            tags_mode: Some(secret.to_string()),
            ..FilterRequest::default()
        };
        let e = tags.tags_all().unwrap_err();
        assert_eq!(e.diagnostic.code, Code::UsageInvalidArguments);
        assert!(!e.diagnostic.message.contains("live"), "{e:?}");
    }

    /// A flag takes a JSON boolean or a query's text `true` or `false`,
    /// as serve's reads give it, and refuses anything else without quoting
    /// it.
    #[test]
    fn flags_take_a_boolean_or_its_text_and_refusals_quote_no_value() {
        let list = |v: serde_json::Value| serde_json::from_value::<ListRequest>(v);
        let show = |v: serde_json::Value| serde_json::from_value::<ShowRequest>(v);
        assert!(
            list(serde_json::json!({"blocked": true}))
                .expect("bool")
                .blocked
        );
        assert!(
            list(serde_json::json!({"blocked": "true"}))
                .expect("text")
                .blocked
        );
        assert!(
            !list(serde_json::json!({"blocked": "false"}))
                .expect("text")
                .blocked
        );
        assert!(
            !list(serde_json::json!({"blocked": null}))
                .expect("null")
                .blocked
        );
        assert!(!list(serde_json::json!({})).expect("absent").blocked);
        assert!(
            show(serde_json::json!({"id": "t", "meta": "true"}))
                .expect("text")
                .meta
        );
        assert!(
            !show(serde_json::json!({"id": "t", "meta": false}))
                .expect("bool")
                .meta
        );
        let secret = concat!("sk", "_live_", "not-a-real-value");
        for bad in [
            serde_json::json!(secret),
            serde_json::json!("yes"),
            serde_json::json!(1),
        ] {
            let e = list(serde_json::json!({"blocked": bad})).unwrap_err();
            assert!(!e.to_string().contains("live"), "{e}");
            assert!(!e.to_string().contains("yes"), "{e}");
            let e = show(serde_json::json!({"id": "t", "meta": bad})).unwrap_err();
            assert!(!e.to_string().contains("live"), "{e}");
        }
    }
}
