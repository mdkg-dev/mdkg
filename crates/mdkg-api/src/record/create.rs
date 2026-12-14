//! Node creation (`new`, and `done --checkpoint`'s checkpoint): the
//! node's file from its template, written under the graph's rules for its
//! type and placed without overwriting another (checkout and local work),
//! or published on the graph ref (graph-ref mode), with request receipts
//! so a rerun with the same request id returns the same node.

use std::collections::BTreeMap;
use std::path::Path;

use mdkg_coord::{Command, Outcome};
use mdkg_coord_sqlite::Store;
use mdkg_format::NodeId;
use mdkg_format::frontmatter::{self, Frontmatter, Value as FmValue};
use mdkg_format::node::{FormatVersion, WORK_TYPES};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::resolve::Resolution;
use mdkg_graph::{Config, ErrorKind, GraphError, Index, IndexNode, config, index, templates};
use mdkg_index::resolve::{handle_error, resolve_handle, resolve_noted};
use mdkg_session::install::{same_file, worktree};

use crate::leases::graph::git;
use crate::leases::model::blocking_lease_term;
use crate::leases::repo::Repo;
use crate::record::publish::Effects;
use crate::store::{git_error, store_error};
use mdkg_format::time::{rfc3339, rfc3339_ms};

/// Design node types, kept in the design folder.
pub const DESIGN_TYPES: &[&str] = &["edd", "dec", "prd", "prop"];
/// Core node types, kept in the core folder.
pub const CORE_TYPES: &[&str] = &["rule"];
/// Lasting statuses stored in node files.
pub const LASTING: &[&str] = &["backlog", "todo", "done"];
/// What a checkpoint records.
pub const CHECKPOINT_KINDS: &[&str] = &[
    "implementation",
    "test-proof",
    "goal-closeout",
    "audit",
    "handoff",
];

/// `slugifyTitle` from 0.6.0.
pub(crate) fn slugify(title: &str) -> String {
    let lowered = title.trim().to_lowercase();
    let mut slug = String::new();
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        return "node".into();
    }
    if slug.len() > 80 {
        return slug[..80].trim_end_matches('-').to_string();
    }
    slug
}

fn prefix_for(node_type: &str) -> &str {
    if node_type == "checkpoint" {
        "chk"
    } else {
        node_type
    }
}

pub(crate) fn folder_for(node_type: &str) -> Option<&'static str> {
    if CORE_TYPES.contains(&node_type) {
        Some("core")
    } else if DESIGN_TYPES.contains(&node_type) {
        Some("design")
    } else if WORK_TYPES.contains(&node_type) {
        Some("work")
    } else {
        None
    }
}

fn list(values: &[String]) -> Option<FmValue> {
    let items: Vec<String> = values
        .iter()
        .map(|v| v.trim().to_lowercase())
        .filter(|v| !v.is_empty())
        .collect();
    (!items.is_empty()).then_some(FmValue::List(items))
}

fn is_placeholder(value: &str) -> Option<&str> {
    let inner = value.strip_prefix("{{")?.strip_suffix("}}")?;
    inner
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        .then_some(inner)
}

/// `renderTemplate` from 0.6.0: placeholders are filled from `context` or
/// dropped, literal values stay, and keys come out in the default order.
pub(crate) fn render(
    template: &str,
    context: &BTreeMap<&str, FmValue>,
) -> Result<String, GraphError> {
    let parsed = frontmatter::parse(template, "<template>")
        .map_err(|e| GraphError::from_format(&e, Path::new("")))?;
    let mut fm = Frontmatter::default();
    for (key, value) in parsed.frontmatter.entries() {
        // A legacy_id names the one node that had that 0.6.0 id, so a
        // template copied from a migrated node never passes it on.
        if key == "legacy_id" {
            continue;
        }
        match value {
            FmValue::String(s) if is_placeholder(s).is_some() => {
                if let Some(v) = is_placeholder(s).and_then(|t| context.get(t)) {
                    fm.insert(key.clone(), v.clone());
                }
            }
            other => fm.insert(key.clone(), other.clone()),
        }
    }
    for (key, value) in context {
        if parsed.frontmatter.contains(key) {
            fm.insert(*key, value.clone());
        }
    }
    let mut body = parsed.body.trim_start().to_string();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    Ok(frontmatter::write(&fm, &body))
}

/// What a new node needs beyond its type and title.
#[derive(Debug, Default)]
pub struct NewSpec {
    pub node_type: String,
    pub title: String,
    pub status: Option<String>,
    pub priority: Option<i64>,
    pub parent: Option<String>,
    pub epic: Option<String>,
    pub prev: Option<String>,
    pub next: Option<String>,
    pub tags: Vec<String>,
    pub owners: Vec<String>,
    pub refs: Vec<String>,
    pub relates: Vec<String>,
    pub blocked_by: Vec<String>,
    pub blocks: Vec<String>,
    pub skills: Vec<String>,
    pub scope: Vec<String>,
    pub kind: Option<String>,
    /// The caller's request id (`--request-id`): a retry with it and the
    /// same request returns the node the first call made.
    pub request_id: Option<String>,
    /// The node's body, replacing its template's ([`check_body`]); the
    /// front matter is still the template's, filled.
    pub body: Option<String>,
}

/// Checks a caller's request id: 1 to 128 of A-Z, a-z, 0-9, `.`, `_`, `:`
/// and `-`, starting with a letter or a digit, so it reads the same in a
/// commit subject, a file name and a log.
fn check_request_id(id: &str) -> Result<(), GraphError> {
    let ok = id.len() <= 128
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(
            bad(Code::UsageInvalidArguments, "that isn't a valid request id").with_hint(
                "a request id is 1 to 128 of A-Z, a-z, 0-9, `.`, `_`, `:` and `-`, \
             starting with a letter or a digit",
            ),
        )
    }
}

/// The digest of what a `new` asks for: its type, title and every option,
/// as given. A retry under the same request id must ask for the same. A
/// body is in it only when one is given, so a request without one digests
/// as it did before bodies could be given.
fn new_request(spec: &NewSpec) -> Result<String, GraphError> {
    let mut request = serde_json::json!({
        "type": spec.node_type,
        "title": spec.title,
        "status": spec.status,
        "priority": spec.priority,
        "parent": spec.parent,
        "epic": spec.epic,
        "prev": spec.prev,
        "next": spec.next,
        "tags": spec.tags,
        "owners": spec.owners,
        "refs": spec.refs,
        "relates": spec.relates,
        "blocked_by": spec.blocked_by,
        "blocks": spec.blocks,
        "skills": spec.skills,
        "scope": spec.scope,
        "kind": spec.kind,
    });
    if let Some(body) = &spec.body {
        request["body"] = serde_json::Value::String(body.clone());
    }
    mdkg_format::Digest::of_record(&request)
        .map(|d| d.to_string())
        .map_err(|e| GraphError::failure(Code::UsageInvalidArguments, e.to_string()))
}

/// A request id used before for something else: as for a request id
/// another kind of write used.
fn request_reused(id: &str) -> GraphError {
    GraphError::failure(
        Code::NodeExists,
        format!("request {id} already made a different node"),
    )
    .with_hint("pass a new --request-id")
}

/// What a checkout-mode `new` under a request id records before it writes
/// the node, so a retry makes the same node, under the same id, at most
/// once.
#[derive(serde::Serialize, serde::Deserialize)]
struct NewReceipt {
    request_id: String,
    /// [`new_request`]'s digest.
    request: String,
    /// The node id the request mints.
    id: String,
    /// The worktree a checkout node is written in (empty for local work
    /// beside the store, which every worktree reads).
    #[serde(default)]
    top: String,
}

/// Where a checkout-mode request's receipt lives: beside the coordinator
/// store, which every worktree of the clone shares, keyed by the graph
/// root and the request id.
fn receipt_path(repo: &Repo, request_id: &str) -> Result<std::path::PathBuf, GraphError> {
    let store = git::store_path(&repo.top).map_err(git_error)?;
    let dir = store
        .parent()
        .ok_or_else(|| GraphError::failure(Code::IoGitFailed, "the store has no folder"))?
        .join("requests")
        .join("new");
    let key = mdkg_format::Digest::of_bytes(format!("{}\0{request_id}", repo.prefix).as_bytes())
        .to_string();
    let hex = key.strip_prefix("sha256:").unwrap_or(&key);
    Ok(dir.join(format!("{hex}.json")))
}

fn read_receipt(path: &Path) -> Result<Option<NewReceipt>, GraphError> {
    let unreadable = |e: String| {
        GraphError::failure(
            Code::IoReadFailed,
            format!("can't read the request's receipt: {e}"),
        )
    };
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| unreadable(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(unreadable(e.to_string())),
    }
}

/// Records `receipt` at `path`, never replacing one: the file is written
/// whole and synced under a temporary name, then linked into place. When
/// another call recorded the request meanwhile, that receipt is returned.
fn record_receipt(path: &Path, receipt: &NewReceipt) -> Result<Option<NewReceipt>, GraphError> {
    let failed = |e: std::io::Error| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("can't record the request's receipt: {e}"),
        )
    };
    let dir = path
        .parent()
        .ok_or_else(|| GraphError::failure(Code::IoWriteFailed, "the receipt has no folder"))?;
    // `<common>/mdkg/requests/new`: every folder made here survives a
    // crash, or a retry would find no receipt and make a second node.
    create_dir_durably(dir, store_base(dir)).map_err(failed)?;
    let bytes = serde_json::to_vec(receipt)
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, e.to_string()))?;
    let tmp = TempFile(dir.join(format!(
        "{NEW_TEMP_PREFIX}{}.tmp",
        mdkg_format::Uuid7::now()
    )));
    write_synced(&tmp.0, &bytes).map_err(failed)?;
    match std::fs::hard_link(&tmp.0, path) {
        Ok(()) => {
            drop(tmp);
            mdkg_format::fs::sync_dir_on_unix(dir).map_err(failed)?;
            Ok(None)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_receipt(path),
        Err(e) => Err(failed(e)),
    }
}

pub fn bad(code: Code, message: impl Into<String>) -> GraphError {
    GraphError::usage(code, message)
}

/// A body as a node file keeps it: CRLF line ends become LF, blank lines
/// before the first line with text and after the last are dropped, and it
/// ends with one line break. Every other byte is kept, indentation and
/// trailing spaces included; a body with no text becomes empty.
pub(crate) fn normalize_body(body: &str) -> String {
    let body = body.replace("\r\n", "\n");
    let lines: Vec<&str> = body.split('\n').collect();
    let blank = |line: &&str| line.trim().is_empty();
    let Some(first) = lines.iter().position(|l| !blank(l)) else {
        return String::new();
    };
    let last = lines.iter().rposition(|l| !blank(l)).unwrap_or(first);
    let mut text = lines[first..=last].join("\n");
    text.push('\n');
    text
}

/// Refuses a body `new` can't put under the template's front matter, with
/// nothing read from the store or written: one over the graph's
/// `index.limits.max_file_bytes` (`index.limit_exceeded`), one with no
/// text (`node.body_empty`), or one that opens with a block the front
/// matter parser reads as front matter, a whole node file rather than its
/// body (`node.body_invalid`). A `---` that parses as no front matter,
/// such as a Markdown thematic break, is body text.
pub(crate) fn check_body(config: &Config, body: &str) -> Result<(), GraphError> {
    let limit = config.limits.max_file_bytes;
    if body.len() as u64 > limit {
        return Err(GraphError::failure(
            Code::IndexLimitExceeded,
            format!("the body exceeds index.limits.max_file_bytes ({limit})"),
        ));
    }
    let body = normalize_body(body);
    if body.is_empty() {
        return Err(bad(Code::NodeBodyEmpty, "the body is empty").with_hint(
            "give the node's Markdown body, or leave the body out to start from the template",
        ));
    }
    if frontmatter::parse(&body, "<body>").is_ok() {
        return Err(
            bad(Code::NodeBodyInvalid, "the body opens with front matter").with_hint(
                "give only the Markdown after the front matter; `new` writes the front matter",
            ),
        );
    }
    Ok(())
}

/// `content`, a node its template rendered, with its body replaced by
/// `body` when one is given ([`normalize_body`]), after the rendered
/// front matter. `new` and `batch` both place a body this way.
pub(crate) fn with_body(content: String, body: Option<&str>) -> Result<String, GraphError> {
    let Some(body) = body else {
        return Ok(content);
    };
    let bounds = frontmatter::source_bounds(&content, "<new>")
        .map_err(|e| GraphError::from_format(&e, Path::new("")))?;
    Ok(format!(
        "{}{}",
        &content[..bounds.body_start],
        normalize_body(body)
    ))
}

/// Checks a spec and fills defaults; returns the frontmatter context.
pub(crate) fn context_for<'a>(
    spec: &'a NewSpec,
    config: &Config,
    index: &Index,
    id: &'a str,
    date: &str,
    fx: &mut Effects<'_>,
) -> Result<BTreeMap<&'a str, FmValue>, GraphError> {
    let t = spec.node_type.as_str();
    let work = WORK_TYPES.contains(&t);
    let mut ctx: BTreeMap<&str, FmValue> = BTreeMap::new();
    let s = |v: &str| FmValue::String(v.to_string());
    ctx.insert("id", s(id));
    ctx.insert("type", s(t));
    ctx.insert("title", s(&spec.title));
    ctx.insert("created", s(date));
    ctx.insert("updated", s(date));
    let status = spec.status.as_deref().map(str::to_lowercase);
    if work {
        let default = match t {
            "checkpoint" => "done",
            "goal" => "todo",
            _ => config.status_enum.first().map_or("backlog", String::as_str),
        };
        let status = status.unwrap_or_else(|| default.to_string());
        if !LASTING.contains(&status.as_str()) {
            return Err(bad(
                Code::UsageBadStatus,
                format!("status {status} isn't a lasting status"),
            )
            .with_hint("files keep backlog, todo or done; claim work for progress, and use `update` for review or blocked"));
        }
        ctx.insert("status", s(&status));
        let priority = spec.priority.unwrap_or(config.priority_max);
        if priority < config.priority_min || priority > config.priority_max {
            return Err(bad(
                Code::NodeBadPriority,
                format!(
                    "priority must be between {} and {}",
                    config.priority_min, config.priority_max
                ),
            ));
        }
        ctx.insert("priority", s(&priority.to_string()));
    } else if t == "dec" {
        let status = status.unwrap_or_else(|| "proposed".into());
        if !mdkg_format::node::DEC_STATUS.contains(&status.as_str()) {
            return Err(bad(
                Code::UsageBadStatus,
                format!(
                    "status must be one of {}",
                    mdkg_format::node::DEC_STATUS.join(", ")
                ),
            ));
        }
        ctx.insert("status", s(&status));
    } else if status.is_some() {
        return Err(bad(
            Code::UsageBadValue,
            "--status is only for work items and decisions",
        ));
    }
    if !work && spec.priority.is_some() {
        return Err(bad(
            Code::UsageBadValue,
            "--priority is only for work items",
        ));
    }
    for (key, value) in [
        ("parent", &spec.parent),
        ("epic", &spec.epic),
        ("prev", &spec.prev),
        ("next", &spec.next),
    ] {
        if let Some(v) = value {
            if !work {
                return Err(bad(
                    Code::UsageBadValue,
                    format!("--{key} is only for work items"),
                ));
            }
            let v = v.trim().to_string();
            let (target, written) =
                edge_value(index, config.format == FormatVersion::V07, key, &v, fx)?;
            // A chain edge needs the target's edge back to the new node,
            // which can't exist yet unless the target already names it.
            let back = index.get(&target).and_then(|n| match key {
                "prev" => n.edges.next.clone(),
                "next" => n.edges.prev.clone(),
                _ => Some(String::new()),
            });
            let names_us = back
                .as_deref()
                .is_some_and(|b| b == id || b.ends_with(&format!(":{id}")));
            if matches!(key, "prev" | "next") && !names_us {
                let opposite = if key == "prev" { "next" } else { "prev" };
                return Err(GraphError::new(
                    ErrorKind::Validation,
                    Diagnostic::error(
                        Code::EdgePrevNextAsymmetric,
                        format!("{v} has no {opposite} edge back to the new node"),
                    )
                    .with_hint(format!(
                        "create the node first, then add `{key}` here and `{opposite}` on {v}"
                    )),
                ));
            }
            // Format 0.7 refs are full ids, whatever handle named them.
            ctx.insert(key, s(&written));
        }
    }
    for (key, values) in [
        ("relates", &spec.relates),
        ("blocked_by", &spec.blocked_by),
        ("blocks", &spec.blocks),
    ] {
        if let Some(FmValue::List(items)) = list(values) {
            let mut resolved = Vec::with_capacity(items.len());
            for v in items {
                let (_, written) =
                    edge_value(index, config.format == FormatVersion::V07, key, &v, fx)?;
                resolved.push(written);
            }
            ctx.insert(key, FmValue::List(resolved));
        }
    }
    for (key, values) in [
        ("tags", &spec.tags),
        ("owners", &spec.owners),
        ("skills", &spec.skills),
    ] {
        if let Some(v) = list(values) {
            ctx.insert(key, v);
        }
    }
    // Node refs given as handles are written as full ids in a format 0.7
    // graph: scope names nodes only, refs may also hold URIs.
    for (key, values) in [("refs", &spec.refs), ("scope", &spec.scope)] {
        let Some(FmValue::List(items)) = list(values) else {
            continue;
        };
        let v07 = config.format == FormatVersion::V07;
        let mut resolved = Vec::with_capacity(items.len());
        for v in items {
            // A written ref keeps its graph and pin; only the id is made
            // current. A handle becomes the node's full id.
            if v07 && let Ok(r) = mdkg_format::NodeRef::parse(&v) {
                match index.target(&v) {
                    mdkg_graph::index::RefTarget::Local { node, .. } => {
                        let id = NodeId::parse(&node.id).unwrap_or(r.id.clone());
                        resolved.push(mdkg_format::NodeRef { id, ..r }.to_string());
                        continue;
                    }
                    mdkg_graph::index::RefTarget::Foreign if key == "refs" => {
                        resolved.push(v);
                        continue;
                    }
                    _ => return Err(no_match(key)),
                }
            }
            // An external URI in refs stays as written (by the URI grammar,
            // so a title holding `://` is still a handle).
            if key == "refs" && mdkg_format::ids::is_uri_ref(&v) {
                resolved.push(v);
                continue;
            }
            // Any other value names a node by a handle, in either format;
            // a ref that names none stays as written, but scope names
            // nodes only. All before anything is allocated or written.
            match resolve_handle(index, &v, None) {
                Resolution::Ok(_) => {
                    let (qid, written) = edge_value(index, v07, key, &v, fx)?;
                    // 0.6.0's scope takes bare ids only.
                    resolved.push(match index.get(&qid) {
                        Some(n) if key == "scope" && !v07 => n.id.clone(),
                        _ => written,
                    });
                }
                other @ Resolution::Ambiguous(_) => {
                    return Err(handle_error(index, key, &v, &other, None));
                }
                _ if key == "scope" => return Err(no_match(key)),
                _ => resolved.push(v),
            }
        }
        ctx.insert(key, FmValue::List(resolved));
    }
    if t == "checkpoint" {
        let kind = spec.kind.clone().unwrap_or_else(|| "implementation".into());
        if !CHECKPOINT_KINDS.contains(&kind.as_str()) {
            return Err(bad(
                Code::UsageBadValue,
                format!(
                    "checkpoint kind must be one of {}",
                    CHECKPOINT_KINDS.join(", ")
                ),
            ));
        }
        ctx.insert("checkpoint_kind", s(&kind));
    }
    if t == "goal" {
        let active = index.nodes.iter().any(|n| {
            n.node_type == "goal"
                && n.attributes.get("goal_state").and_then(|v| v.as_str()) == Some("active")
        });
        ctx.insert("goal_state", s(if active { "paused" } else { "active" }));
        ctx.insert("goal_condition", s(&spec.title));
        ctx.insert("max_iterations", s("25"));
        ctx.insert("blocked_after_attempts", s("3"));
    }
    Ok(ctx)
}

/// The highest `<prefix>-<n>` in the worktree's index.
fn local_floor(index: &Index, prefix: &str) -> u64 {
    index
        .nodes
        .iter()
        .filter_map(|n| {
            n.id.strip_prefix(prefix)?
                .strip_prefix('-')?
                .parse::<u64>()
                .ok()
        })
        .max()
        .unwrap_or(0)
}

/// Creates a node file and returns (id, graph-relative path).
pub fn create(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    spec: &NewSpec,
    now: u64,
    fx: &mut Effects<'_>,
) -> Result<(String, String), GraphError> {
    let config = config::load(&repo.root)?;
    create_with_config(repo, store, actor, spec, config, now, fx)
}

/// Use the same placement policy that `node.new` checked before opening
/// the store. Reloading it here could turn local work into a checkout write.
pub(super) fn create_with_config(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    spec: &NewSpec,
    config: Config,
    now: u64,
    fx: &mut Effects<'_>,
) -> Result<(String, String), GraphError> {
    let t = spec.node_type.as_str();
    // A name that isn't a type is usage.unknown_type (D2); a real type
    // `new` can't make is usage.unsupported_type, and may be named.
    let folder = folder_for(t).ok_or_else(|| {
        let creates =
            "task, bug, feat, spike, test, epic, goal, checkpoint, edd, dec, prd, prop, rule";
        if mdkg_format::node::ALLOWED_TYPES.contains(&t) {
            bad(
                Code::UsageUnsupportedType,
                format!("`new` doesn't create {t} nodes yet"),
            )
            .with_hint(format!("types `new` creates: {creates}"))
        } else {
            bad(Code::UsageUnknownType, "that isn't a node type")
                .with_hint(format!("types `new` creates: {creates}"))
        }
    })?;
    // The public creator and done's checkpoint also enter here without
    // node.new's preflight. Check before recording a receipt or issuing an alias.
    require_node_writer(repo, &config, t)?;
    if config.format == FormatVersion::V07 {
        // Ref mode: a request already published returns its node before
        // the graph is indexed or a new node rendered and checked, which a
        // graph the first call filled, or a parent changed since, refuses.
        if let (Some(rid), Some(mode)) = (&spec.request_id, &repo.mode)
            && !in_store_work(&config, t)
        {
            check_request_id(rid)?;
            if let Some(commit) = crate::record::publish::published_request(mode, rid)? {
                return made_by_request(mode, &commit, rid, &new_request(spec)?, fx);
            }
        }
        let index = index::build(&repo.root, &config)?;
        return create_v07(repo, store, actor, spec, &config, &index, folder, fx);
    }
    let index = index::build(&repo.root, &config)?;
    if spec.request_id.is_some() {
        return Err(bad(
            Code::UsageInvalidArguments,
            "--request-id needs a format 0.7 graph",
        )
        .with_hint("migrate the graph to format 0.7, or create the node without it"));
    }
    let prefix = prefix_for(t).to_string();
    let (template, _bundled) = templates::template_text(&repo.root, &config, t)?;
    // Check the spec with a stand-in id first, so a bad request uses up no
    // alias.
    let stand_in = format!("{prefix}-0");
    let checked = with_body(
        render(
            &template,
            &context_for(spec, &config, &index, &stand_in, &today(repo, now), fx)?,
        )?,
        spec.body.as_deref(),
    )?;
    // Within index.limits.max_file_bytes, or no alias is used up: a real
    // alias's number is at most 19 digits longer than the stand-in's `0`.
    let limit = config.limits.max_file_bytes;
    if checked.len() as u64 + 19 > limit {
        return Err(GraphError::failure(
            Code::IndexLimitExceeded,
            format!("the new node would exceed index.limits.max_file_bytes ({limit})"),
        ));
    }
    // Before an alias is used up: never through a linked folder.
    crate::record::edits::refuse_linked_folders(&repo.root, &format!(".mdkg/{folder}/new.md"))?;
    let floor = local_floor(&index, &prefix);
    let alias = match store
        .execute(&Command::IssueAlias {
            prefix: prefix.clone(),
            node: format!("{actor}@{now}"),
            floor,
        })
        .map_err(store_error)?
    {
        Outcome::Alias { alias } => alias,
        other => {
            return Err(GraphError::failure(
                Code::CoordStoreFailed,
                format!("unexpected outcome {other:?}"),
            ));
        }
    };
    let ctx = context_for(spec, &config, &index, &alias, &today(repo, now), fx)?;
    let content = with_body(render(&template, &ctx)?, spec.body.as_deref())?;
    let rel = format!(".mdkg/{folder}/{alias}-{}.md", slugify(&spec.title));
    let path = repo.root.join(&rel);
    // A dangling link is there too, and is never written through.
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err(GraphError::failure(
            Code::NodeExists,
            format!("{rel} already exists"),
        ));
    }
    // Never inside another actor's exclusive lease on the new file or a
    // folder holding it. With a lease authority those leases
    // are there, not here: this sees only local ones.
    let leaf = repo.leaf(&rel)?;
    crate::leases::repo::check_scope_text(&leaf)?;
    if let Some(h) = store
        .coordinator()
        .map_err(store_error)?
        .holders(&leaf)
        .find(|l| l.owner != actor && l.mode == mdkg_coord::Mode::Exclusive && l.deadline > now)
    {
        return Err(GraphError::new(
            ErrorKind::Conflict,
            Diagnostic::error(
                Code::CoordLeaseHeld,
                format!(
                    "the new node's file is held by another lease {} ({})",
                    blocking_lease_term(h),
                    h.id
                ),
            )
            .at(h.scope.to_string(), None)
            .held_by([h.owner.clone()])
            .with_hint("pick other work, or wait for the lease to end"),
        ));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| {
            GraphError::failure(
                Code::IoWriteFailed,
                format!("can't create {}: {e}", dir.display()),
            )
        })?;
    }
    require_node_writer(repo, &config, t)?;
    // Created, never opened: a link that appeared meanwhile isn't followed.
    write_synced(&path, content.as_bytes())
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, format!("can't write {rel}: {e}")))?;
    // The new file must leave the graph valid; undo it if not.
    if let Err(e) = index::build(&repo.root, &config) {
        std::fs::remove_file(&path).ok();
        return Err(e);
    }
    Ok((alias, rel))
}

/// A format 0.7 node's file stem and content under `id`, rendered from
/// its template and checked in memory with the graph it joins, as `new`
/// makes it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_v07(
    repo: &Repo,
    config: &Config,
    index: &Index,
    spec: &NewSpec,
    folder: &str,
    store_dir: Option<&Path>,
    id: &NodeId,
    fx: &mut Effects<'_>,
) -> Result<(String, String), GraphError> {
    let t = spec.node_type.as_str();
    // Minted ids are UUIDv7s, so the time is always there.
    let stamp = rfc3339_ms(id.uuid().unix_ms().unwrap_or_else(|| (fx.clock)()));
    let (template, _bundled) = templates::template_text(&repo.root, config, t)?;
    let id_text = id.to_string();
    let ctx = context_for(spec, config, index, &id_text, &stamp, fx)?;
    let content = with_body(render(&template, &ctx)?, spec.body.as_deref())?;
    let stem = format!("{t}-{}", slugify(&spec.title));
    check_new_in_memory(repo, config, index, folder, store_dir, &stem, &content)?;
    Ok((stem, content))
}

/// `new` in a format 0.7 graph: a minted id, no alias and no counter, and
/// the file `<type>-<slug>.md`, with `-2`, `-3`… on a clash.
///
/// The node and the graph with it are checked in memory first. The file is
/// then written whole to a temporary name and linked into place, which
/// fails rather than replace a file that appeared meanwhile, so a crash or
/// a race never leaves a partial, overwritten or invalid node.
#[allow(clippy::too_many_arguments)]
fn create_v07(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    spec: &NewSpec,
    config: &Config,
    index: &Index,
    folder: &str,
    fx: &mut Effects<'_>,
) -> Result<(String, String), GraphError> {
    let fault = fx.fault;
    let t = spec.node_type.as_str();
    let request = match &spec.request_id {
        Some(rid) => {
            check_request_id(rid)?;
            Some((rid.as_str(), new_request(spec)?))
        }
        None => None,
    };
    // Profile C (`work.committed: none`): work-type nodes go
    // beside the coordinator store, which git never sees and every
    // worktree reads. Creators there take turns: each re-reads the graph
    // under the lock and checks before publishing, so no node another
    // worktree may already depend on is ever taken back.
    let in_store = in_store_work(config, t);
    let store_dir = in_store
        .then(|| {
            config.store_work_dir.clone().ok_or_else(|| {
                GraphError::failure(
                    Code::IoGitFailed,
                    "work.committed \"none\" keeps work nodes beside the coordinator store, \
                     which needs a git repository",
                )
            })
        })
        .transpose()?;
    let _turn = store_dir.as_deref().map(store_work_lock).transpose()?;
    let fresh;
    let index = if in_store {
        fresh = index::build(&repo.root, config)?;
        &fresh
    } else {
        index
    };
    // Under a request id, the receipt an earlier call recorded names the
    // request it made. Every create records one, so local work and nodes
    // the graph commits share one set of request ids. Checkout mode and
    // local work recover the node from it; ref mode finds its earlier
    // publish on the graph ref instead.
    let ref_mode = repo.mode.clone().filter(|_| !in_store);
    let receipt = match &request {
        Some((rid, digest)) => {
            let path = receipt_path(repo, rid)?;
            let recorded = read_receipt(&path)?;
            if recorded.as_ref().is_some_and(|r| r.request != *digest) {
                return Err(request_reused(rid));
            }
            Some((path, recorded))
        }
        None => None,
    };
    let recorded = receipt
        .as_ref()
        .and_then(|(_, r)| r.as_ref())
        .filter(|_| ref_mode.is_none());
    // The node it made, found by its UUID: a retype since keeps it.
    if let Some(r) = recorded
        && let Ok(made) = NodeId::parse(&r.id)
        && let Some(node) = index
            .nodes
            .iter()
            .find(|n| NodeId::parse(&n.id).is_ok_and(|id| id.uuid() == made.uuid()))
    {
        recovered(&node.id, fx);
        return Ok((node.id.clone(), node.path.clone()));
    }
    let top = if in_store {
        String::new()
    } else {
        repo.top.to_string_lossy().into_owned()
    };
    // Made in another worktree of the clone: remaking it here would put a
    // second file under one id.
    if let Some(r) = recorded
        && r.top != top
    {
        let hint = if !in_store
            && worktree::registered_graph_checkout(&repo.top)
                .map_err(mdkg_session::RunError::into_graph_error)?
                .is_some()
        {
            format!(
                "check {} for {}. If it exists, move the node here with its ID intact. \
                 If it was never created, use a new --request-id here.",
                r.top, r.id
            )
        } else {
            format!("retry it from {}", r.top)
        };
        return Err(GraphError::failure(
            Code::NodeExists,
            format!("request {} made {} in another worktree", r.request_id, r.id),
        )
        .with_hint(crate::shown::shown_path(&hint)));
    }
    // A recorded request whose node isn't here yet (a crash before its
    // file got its name) makes it again under the same id: the content
    // is the same, since the id fixes its time.
    let id = match recorded {
        Some(r) => NodeId::parse(&r.id)
            .ok()
            .filter(|id| id.node_type() == t)
            .ok_or_else(|| {
                GraphError::failure(
                    Code::IoReadFailed,
                    "the request's receipt names no valid node id",
                )
            })?,
        None => NodeId::mint(t).map_err(|e| bad(Code::UsageUnsupportedType, e.to_string()))?,
    };
    let (stem, content) = render_v07(
        repo,
        config,
        index,
        spec,
        folder,
        store_dir.as_deref(),
        &id,
        fx,
    )?;
    // Ref mode: a node the graph commits is created on the graph ref (local
    // work stays beside the store, above).
    if let Some(mode) = ref_mode {
        if let Some((rid, digest)) = &request {
            // Its receipt only claims the id for this request; the graph
            // ref's publish is what a retry returns.
            if let Some((path, None)) = &receipt {
                let mine = NewReceipt {
                    request_id: (*rid).to_owned(),
                    request: digest.clone(),
                    id: id.to_string(),
                    top: String::new(),
                };
                if record_receipt(path, &mine)?.is_some_and(|theirs| theirs.request != *digest) {
                    return Err(request_reused(rid));
                }
            }
            fx.requests.set(Some((*rid).to_owned()));
        }
        return create_ref(
            repo,
            &mode,
            store,
            actor,
            &id.to_string(),
            folder,
            &stem,
            &content,
            request
                .as_ref()
                .map(|(rid, digest)| (*rid, digest.as_str())),
            fx,
        );
    }
    // Recorded before the file is written: a crash after it leaves a
    // receipt a retry makes the same node from.
    if let Some((path, None)) = &receipt
        && let Some((rid, digest)) = &request
    {
        let mine = NewReceipt {
            request_id: (*rid).to_owned(),
            request: digest.clone(),
            id: id.to_string(),
            top,
        };
        if let Some(theirs) = record_receipt(path, &mine)? {
            // Another call under this request recorded first.
            return Err(if theirs.request == *digest {
                GraphError::failure(
                    Code::NodeExists,
                    format!("request {rid} is making {} now", theirs.id),
                )
                .with_hint("retry once it's done; it returns that node")
            } else {
                request_reused(rid)
            });
        }
    }
    let dir = match &store_dir {
        Some(d) => d.clone(),
        None => repo.root.join(".mdkg").join(folder),
    };
    let base = match &store_dir {
        Some(d) => store_base(d),
        None => {
            // Refuse a linked folder that leads out of the repository.
            // The store's folder is in the git folder.
            crate::record::edits::refuse_linked_folders(
                &repo.root,
                &format!(".mdkg/{folder}/{stem}.md"),
            )?;
            repo.root.as_path()
        }
    };
    create_dir_durably(&dir, base).map_err(|e| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("can't create {}: {e}", dir.display()),
        )
    })?;
    sweep_new_temps(&dir);
    let tmp = TempFile(dir.join(format!("{NEW_TEMP_PREFIX}{}.tmp", id.uuid())));
    if recorded.is_some() {
        // The request's own temporary file, which a crash before its node
        // got its name left behind: the id is the receipt's, so it's ours.
        let _ = std::fs::remove_file(&tmp.0);
    }
    // The whole file is on disk before it gets its name: profile C keeps
    // no other copy of it.
    write_synced(&tmp.0, content.as_bytes())
        .map_err(|e| {
            GraphError::failure(
                Code::IoWriteFailed,
                format!("can't write .mdkg/{folder}: {e}"),
            )
        })
        .and_then(|()| fault("staged"))?;
    let rel = if in_store {
        place_in_store(&tmp.0, &dir, &stem)?
    } else {
        place_new(repo, store, actor, &tmp.0, folder, &stem, fx.clock)?
    };
    drop(tmp);
    // And its name is, before `new` reports it.
    let published = mdkg_format::fs::sync_dir_on_unix(&dir)
        .map_err(|e| {
            GraphError::failure(
                Code::IoWriteFailed,
                format!("can't sync {}: {e}", dir.display()),
            )
        })
        .and_then(|()| fault("linked"));
    if in_store {
        // Checked under the lock already; once published, another
        // worktree may refer to it, so it stays.
        return match published {
            Ok(()) => Ok((id.to_string(), rel)),
            Err(e) => Err(e.with_hint(format!(
                "{id} is at {rel} and stays there, but a crash may still lose it; \
                 check that it's there after a restart"
            ))),
        };
    }
    // Checked in memory already; this is the last guard against a graph
    // that changed meanwhile.
    if let Err(e) = published.and_then(|()| index::build(&repo.root, config).map(drop)) {
        return Err(match std::fs::remove_file(repo.root.join(&rel)) {
            Ok(()) => e,
            Err(io) => e.with_hint(format!("the new file {rel} couldn't be removed: {io}")),
        });
    }
    Ok((id.to_string(), rel))
}

/// `new` in ref mode: the node's file is written in a write session under
/// the first name free at the graph tip, and published on the graph ref.
/// The name is chosen inside the session, after it has caught up under the
/// exclusive lock, so a node another writer published meanwhile is never
/// replaced (a cache read before the lock can be behind the tip). No lease
/// holds a new file, so the journaled intent is its commit point. A rerun
/// with the same request id returns the node that run made (R41): no
/// second node is minted.
#[allow(clippy::too_many_arguments)]
fn create_ref(
    repo: &Repo,
    mode: &crate::leases::graph::RefMode,
    store: &mut Store,
    actor: &str,
    id: &str,
    folder: &str,
    stem: &str,
    content: &str,
    request: Option<(&str, &str)>,
    fx: &mut Effects<'_>,
) -> Result<(String, String), GraphError> {
    use crate::record::publish::{Publish, Wrote, prepare_record_publish};
    let (fault, clock) = (fx.fault, fx.clock);
    let request_id = fx.requests.next_id();
    let wrote = prepare_record_publish(
        mode,
        store,
        (&request_id, "new", actor),
        |w, store| {
            let taken = names_at(mode, w.base(), folder)?;
            let rel = free_name(folder, stem, |candidate| {
                taken.contains(&candidate.to_ascii_lowercase())
                    || mode.root().join(candidate).exists()
            })?;
            check_new_file_lease(repo, store, actor, &rel, clock)?;
            let leaf = repo.scope_for(&rel);
            w.write(leaf.as_str(), content.as_bytes())?;
            fault("staged")?;
            Ok((
                Publish {
                    message: format!("new {id}"),
                    leases: Vec::new(),
                    allowed: vec![leaf],
                    trailers: request
                        .map(|(_, digest)| vec![(REQUEST_TRAILER.to_owned(), digest.to_owned())])
                        .unwrap_or_default(),
                },
                rel,
            ))
        },
        // A new file holds no lease, so there's no changeset to record.
        |_, _| Ok(()),
        fx,
    )?;
    match wrote {
        Wrote::Done(rel, _) => Ok((id.to_owned(), rel)),
        Wrote::Already(w) => match request {
            Some((rid, digest)) => made_by_request(mode, &w.receipt.commit, rid, digest, fx),
            None => {
                let (id, rel) = published_new(mode, &w.receipt.commit)?;
                recovered(&id, fx);
                Ok((id, rel))
            }
        },
    }
}

/// The node `commit` published for request `rid`, when that publish
/// recorded the same request (`digest`); a different one is refused.
fn made_by_request(
    mode: &crate::leases::graph::RefMode,
    commit: &str,
    rid: &str,
    digest: &str,
    fx: &mut Effects<'_>,
) -> Result<(String, String), GraphError> {
    let (id, rel) = published_new(mode, commit)?;
    if published_trailer(mode, commit, REQUEST_TRAILER)?.as_deref() != Some(digest) {
        return Err(request_reused(rid));
    }
    recovered(&id, fx);
    Ok((id, rel))
}

/// Whether a node of type `t` is local work beside the coordinator store
/// (profile C, `work.committed: none`), which git never sees.
pub(crate) fn in_store_work(config: &Config, t: &str) -> bool {
    config.work_committed == mdkg_graph::config::WorkCommitted::None
        && mdkg_graph::store_work::STORE_WORK_TYPES.contains(&t)
}

/// Only graph-owned files in checkout mode need a registered destination.
pub(super) fn require_node_writer(repo: &Repo, config: &Config, t: &str) -> Result<(), GraphError> {
    if repo.mode.is_none() && !in_store_work(config, t) {
        require_registered_writer(&repo.top)?;
    }
    Ok(())
}

/// A writable code checkout can share the writer's commit. Only the
/// registered checkout may create graph files when there is a writer.
pub(crate) fn require_registered_writer(top: &Path) -> Result<(), GraphError> {
    if let Some(writer) = worktree::registered_graph_checkout(top)
        .map_err(mdkg_session::RunError::into_graph_error)?
        && !same_file(top, &writer)
    {
        return Err(GraphError::failure(
            Code::ConfigInvalid,
            format!(
                "create nodes in the registered graph checkout at {}",
                crate::shown::shown_path(&writer.to_string_lossy())
            ),
        ));
    }
    Ok(())
}

/// The trailer a `new` under a caller's request id publishes its
/// [`new_request`] digest in.
const REQUEST_TRAILER: &str = "Mdkg-Request";

/// Says a request was found made, rather than made now.
fn recovered(id: &str, fx: &mut Effects<'_>) {
    fx.notice(Diagnostic::new(
        Code::GraphIntents,
        mdkg_format::Severity::Info,
        format!("recovered: this request already made {id}"),
    ));
}

/// `key`'s value in `commit`'s trailers, if it has one.
fn published_trailer(
    mode: &crate::leases::graph::RefMode,
    commit: &str,
    key: &str,
) -> Result<Option<String>, GraphError> {
    let out = git::command(&mode.checkout)
        .args(["log", "-1"])
        .arg(format!("--format=%(trailers:key={key},valueonly,unfold)"))
        .arg(commit)
        .run(None)
        .map_err(git_error)?;
    if !out.status.success() {
        return Err(git_error(std::io::Error::other(format!(
            "git log: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned))
}

/// The first of `.mdkg/<folder>/<stem>.md`, `<stem>-2.md`, ... that isn't
/// `taken`.
pub(crate) fn free_name(
    folder: &str,
    stem: &str,
    taken: impl Fn(&str) -> bool,
) -> Result<String, GraphError> {
    (1..=10_000u32)
        .map(|n| match n {
            1 => format!(".mdkg/{folder}/{stem}.md"),
            n => format!(".mdkg/{folder}/{stem}-{n}.md"),
        })
        .find(|candidate| !taken(candidate))
        .ok_or_else(|| {
            GraphError::failure(
                Code::NodeExists,
                format!("every name for .mdkg/{folder}/{stem}.md is taken"),
            )
        })
}

/// The paths under `.mdkg/<folder>` in `commit`'s tree, ASCII-lowercased
/// (paths match as scopes do, ignoring ASCII case).
pub(crate) fn names_at(
    mode: &crate::leases::graph::RefMode,
    commit: &str,
    folder: &str,
) -> Result<std::collections::BTreeSet<String>, GraphError> {
    let spec = format!(":(literal).mdkg/{folder}/");
    let out = mode
        .git_output(
            &["ls-tree", "-r", "-z", "--name-only", commit, "--", &spec],
            None,
        )
        .map_err(git_error)?;
    if !out.status.success() {
        return Err(git_error(std::io::Error::other(format!(
            "git ls-tree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))));
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|r| !r.is_empty())
        .map(|r| String::from_utf8_lossy(r).to_ascii_lowercase())
        .collect())
}

/// The node an earlier `new` published in `commit`: its id from the
/// subject (`mdkg: new <id> [...]`) and its file from the commit's change.
fn published_new(
    mode: &crate::leases::graph::RefMode,
    commit: &str,
) -> Result<(String, String), GraphError> {
    let subject = mode.subject(commit).map_err(git_error)?;
    let id = subject
        .strip_prefix("mdkg: new ")
        .and_then(|r| r.split_whitespace().next())
        .ok_or_else(|| {
            GraphError::failure(
                Code::NodeExists,
                "this request id was used by another kind of write",
            )
            .with_hint("pass a new --request-id")
        })?
        .to_owned();
    let rel = mode
        .changed(commit)
        .map_err(git_error)?
        .into_iter()
        .find(|l| l.ends_with(".md"))
        .ok_or_else(|| {
            GraphError::failure(Code::NodeExists, "the earlier new published no node")
        })?;
    Ok((id, rel))
}

/// Writes a new file and syncs it; an existing one is never replaced.
fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// `create_dir_all`, then syncs every folder from `dir`'s parent up to
/// `base`, so `dir` survives a crash. Whoever made a folder: another
/// creator may have made it and not synced it yet (Codex, 4fea836).
fn create_dir_durably(dir: &Path, base: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut at = dir;
    while at != base {
        let Some(parent) = at.parent() else { break };
        mdkg_format::fs::sync_dir_on_unix(parent)?;
        at = parent;
    }
    Ok(())
}

/// The folder a profile C work folder (`<common>/mdkg/work/<key>`) is
/// made under: the git common folder, which git keeps.
fn store_base(dir: &Path) -> &Path {
    dir.ancestors().nth(3).unwrap_or(dir)
}

/// The temporary names `new` writes nodes under before linking them.
const NEW_TEMP_PREFIX: &str = ".mdkg-new-";

/// A temporary file, removed when dropped (every error path included).
struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

/// Removes `new`'s temporary files left by a crash: only mdkg's own names,
/// and only ones older than ten minutes, so a running `new` keeps its own.
fn sweep_new_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ours = (name.starts_with(NEW_TEMP_PREFIX) || name.starts_with(".mdkg-write-"))
            && name.ends_with(".tmp");
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff);
        if ours && old && entry.file_type().is_ok_and(|t| t.is_file()) {
            std::fs::remove_file(entry.path()).ok();
        }
    }
}

/// The new node, and the graph with it, as `index::build` would check them.
fn check_new_in_memory(
    repo: &Repo,
    config: &Config,
    index: &Index,
    folder: &str,
    store_dir: Option<&Path>,
    stem: &str,
    content: &str,
) -> Result<(), GraphError> {
    // Where the node will be: profile C's store folder keeps its absolute
    // path, as the index does.
    let rel = match store_dir {
        Some(dir) => dir
            .join(format!("{stem}.md"))
            .to_string_lossy()
            .into_owned(),
        None => format!(".mdkg/{folder}/{stem}.md"),
    };
    // The index limits too, so a node that would put the graph over them is
    // never placed.
    let limits = &config.limits;
    let documents = mdkg_graph::discovery::discover(&repo.root, config)?;
    let (mut files, mut bytes) = (1u64, content.len() as u64);
    for (_, docs) in &documents.by_workspace {
        for f in docs {
            files += 1;
            bytes += std::fs::metadata(f).map_or(0, |m| m.len());
        }
    }
    let over = if content.len() as u64 > limits.max_file_bytes {
        Some("index.limits.max_file_bytes")
    } else if files > limits.max_files {
        Some("index.limits.max_files")
    } else if bytes > limits.max_total_bytes {
        Some("index.limits.max_total_bytes")
    } else {
        None
    };
    if let Some(limit) = over {
        return Err(GraphError::failure(
            Code::IndexLimitExceeded,
            format!("the new node would exceed {limit}"),
        ));
    }
    let schemas = templates::load(&repo.root, config)?.schemas;
    let opts = mdkg_format::node::ParseOptions {
        work_status: &config.status_enum,
        priority_min: config.priority_min,
        priority_max: config.priority_max,
        templates: &schemas,
        allow_extension_keys: true,
        format: config.format,
    };
    let node = mdkg_format::node::parse_node(content, &rel, &opts)
        .map_err(|e| GraphError::from_format(&e, &repo.root))?;
    mdkg_graph::validate::check_task_fields(&node.frontmatter, &node.body, content, &rel)?;
    // The workspace at the repository root, which `.mdkg/` belongs to.
    let ws = config
        .workspaces
        .iter()
        .find(|w| w.enabled && matches!(w.path.trim_end_matches('/'), "." | "" | "./."))
        .map_or("root", |w| w.alias.as_str());
    // What index::build refuses of a single node, so a profile C node,
    // which can't be taken back once published, never breaks the graph.
    if node.identity.is_some() {
        return Err(GraphError::failure(
            Code::NodeIdentityUnsupported,
            "identity-bearing node requires an explicit v2 graph manifest; no implicit migration",
        )
        .at(rel, None)
        .with_hint("remove graph_id and node_id from the template"));
    }
    if let Some(legacy) = &node.legacy_id
        && !config.tolerant
        && let Some(first) = index
            .nodes
            .iter()
            .find(|n| n.ws == ws && n.legacy_id.as_deref() == Some(legacy.as_str()))
    {
        return Err(GraphError::new(
            ErrorKind::Failure,
            mdkg_graph::index::duplicate_legacy_id(legacy, ws, &node.id, &rel, &first.path),
        ));
    }
    let qid = format!("{ws}:{}", node.id);
    let mut nodes = index.nodes.clone();
    nodes.push(IndexNode::from_parsed(node, ws, rel));
    let mut preview = Index::assemble_in(nodes, index.workspaces.clone(), config.graph_id);
    preview.private_work = index.private_work;
    let external: std::collections::HashSet<&str> =
        config.subgraphs.iter().map(String::as_str).collect();
    // And, in profile C, no committed node of its naming a work node git
    // never holds.
    let private = mdkg_graph::graph_checks::private_targets(&preview)
        .into_iter()
        .filter(|d| d.node.as_deref() == Some(qid.as_str()));
    match mdkg_graph::graph_checks::collect(&preview, config.tolerant, &external)
        .into_iter()
        .chain(private)
        .next()
    {
        Some(first) => Err(GraphError::new(ErrorKind::Validation, first)),
        None => Ok(()),
    }
}

/// Links `tmp` into `.mdkg/<folder>/` as `<stem>.md`, or `<stem>-2.md` and
/// so on when the name is taken, and returns the graph-relative path.
pub(crate) fn place_new(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    tmp: &Path,
    folder: &str,
    stem: &str,
    clock: &dyn Fn() -> u64,
) -> Result<String, GraphError> {
    for n in 1..=10_000u32 {
        let name = if n == 1 {
            format!("{stem}.md")
        } else {
            format!("{stem}-{n}.md")
        };
        let rel = format!(".mdkg/{folder}/{name}");
        let path = repo.root.join(&rel);
        if path.exists() {
            continue;
        }
        check_new_file_lease(repo, store, actor, &rel, clock)?;
        // Registration may have changed while the file was staged.
        require_registered_writer(&repo.top)?;
        match std::fs::hard_link(tmp, &path) {
            Ok(()) => return Ok(rel),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(GraphError::failure(
                    Code::IoWriteFailed,
                    format!("can't write {rel}: {e}"),
                ));
            }
        }
    }
    Err(GraphError::failure(
        Code::NodeExists,
        format!("every name for .mdkg/{folder}/{stem}.md is taken"),
    ))
}

/// A batch's new node file in checkout mode, as `new` writes one: whole
/// to a temporary name, then linked at `rel`, which must not exist, and
/// its folder synced. The error says whether the file was linked, so the
/// caller takes back exactly what this made.
pub(crate) fn place_at(
    repo: &Repo,
    file: &crate::record::edits::NewFile,
    rel: &str,
) -> Result<(), (GraphError, bool)> {
    let path = repo.root.join(rel);
    let dir = path.parent().unwrap_or(&repo.root).to_path_buf();
    let unlinked = |e: GraphError| (e, false);
    create_dir_durably(&dir, repo.root.as_path())
        .map_err(|e| {
            GraphError::failure(
                Code::IoWriteFailed,
                format!("can't create {}: {e}", dir.display()),
            )
        })
        .map_err(unlinked)?;
    sweep_new_temps(&dir);
    let uuid = NodeId::parse(&file.id)
        .map(|id| id.uuid().to_string())
        .unwrap_or_else(|_| file.id.clone());
    let tmp = TempFile(dir.join(format!("{NEW_TEMP_PREFIX}{uuid}.tmp")));
    write_synced(&tmp.0, file.content.as_bytes())
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, format!("can't write {rel}: {e}")))
        .map_err(unlinked)?;
    require_registered_writer(&repo.top).map_err(unlinked)?;
    std::fs::hard_link(&tmp.0, &path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                GraphError::failure(Code::NodeExists, format!("{rel} appeared meanwhile"))
                    .with_hint("run the same batch again")
            } else {
                GraphError::failure(Code::IoWriteFailed, format!("can't write {rel}: {e}"))
            }
        })
        .map_err(unlinked)?;
    drop(tmp);
    mdkg_format::fs::sync_dir_on_unix(&dir).map_err(|e| {
        (
            GraphError::failure(
                Code::IoWriteFailed,
                format!("can't sync {}: {e}", dir.display()),
            ),
            true,
        )
    })
}

/// The lock profile C's creators take turns on: a file in the store's
/// work folder, held exclusively until the returned handle drops.
pub fn store_work_lock(dir: &Path) -> Result<std::fs::File, GraphError> {
    let fail = |e: std::io::Error| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("can't lock {}: {e}", dir.display()),
        )
    };
    create_dir_durably(dir, store_base(dir)).map_err(fail)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".mdkg-new.lock"))
        .map_err(fail)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "serializes local node allocation in this graph"
    )]
    file.lock().map_err(fail)?;
    Ok(file)
}

/// Links the new node's file into the store's work folder (profile C)
/// under the first free name, and returns its path, absolute: it is
/// outside every worktree, so no path lease covers it.
fn place_in_store(tmp: &Path, dir: &Path, stem: &str) -> Result<String, GraphError> {
    for n in 1..=10_000u32 {
        let name = if n == 1 {
            format!("{stem}.md")
        } else {
            format!("{stem}-{n}.md")
        };
        let path = dir.join(&name);
        match std::fs::hard_link(tmp, &path) {
            Ok(()) => return Ok(path.to_string_lossy().into_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(GraphError::failure(
                    Code::IoWriteFailed,
                    format!("can't write {}: {e}", path.display()),
                ));
            }
        }
    }
    Err(GraphError::failure(
        Code::NodeExists,
        format!("every name for {stem}.md in {} is taken", dir.display()),
    ))
}

/// Never inside another actor's exclusive lease on the new file or a folder
/// holding it. With a lease authority those leases are there,
/// not here: this sees only local ones.
pub(crate) fn check_new_file_lease(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    rel: &str,
    clock: &dyn Fn() -> u64,
) -> Result<(), GraphError> {
    let now = clock();
    let leaf = repo.leaf(rel)?;
    crate::leases::repo::check_scope_text(&leaf)?;
    if let Some(h) = store
        .coordinator()
        .map_err(store_error)?
        .holders(&leaf)
        .find(|l| l.owner != actor && l.mode == mdkg_coord::Mode::Exclusive && l.deadline > now)
    {
        return Err(GraphError::new(
            ErrorKind::Conflict,
            Diagnostic::error(
                Code::CoordLeaseHeld,
                format!(
                    "the new node's file is held by another lease {} ({})",
                    blocking_lease_term(h),
                    h.id
                ),
            )
            .at(h.scope.to_string(), None)
            .held_by([h.owner.clone()])
            .with_hint("pick other work, or wait for the lease to end"),
        ));
    }
    Ok(())
}

/// `updated` (and `created`) for an edit now: in a format 0.7 graph an RFC
/// 3339 UTC timestamp to the millisecond, otherwise the local date, as
/// 0.6.0 writes it.
pub fn today(repo: &Repo, now: u64) -> String {
    if config::load(&repo.root).is_ok_and(|c| c.format == FormatVersion::V07) {
        return rfc3339_ms(now);
    }
    let offset_ms = git::local_offset_minutes(&repo.top) * 60_000;
    let local = i128::from(now) + i128::from(offset_ms);
    rfc3339(u64::try_from(local).unwrap_or_default())[..10].to_string()
}

/// An edge flag of `new`, resolved from a handle: the target's qid,
/// and what the new file writes: a full id in a format 0.7 graph; on a
/// 0.6.0 graph the value as typed when it was the node's id or qid, else
/// its qid. An ambiguous handle refuses (exit 7); a missing one is
/// [`no_match`].
pub(crate) fn edge_value(
    index: &Index,
    v07: bool,
    key: &str,
    v: &str,
    fx: &mut Effects<'_>,
) -> Result<(String, String), GraphError> {
    let (resolved, notes) = resolve_noted(index, v, None);
    match resolved {
        Resolution::Ok(qid) => {
            let Some(n) = index.get(&qid) else {
                return Err(no_match(key));
            };
            notes.into_iter().for_each(|n| fx.notice(n));
            let written = if v07 {
                n.id.clone()
            } else if v.eq_ignore_ascii_case(&n.id) || v.eq_ignore_ascii_case(&n.qid) {
                v.to_lowercase()
            } else {
                n.qid.clone()
            };
            Ok((qid, written))
        }
        other @ Resolution::Ambiguous(_) => Err(handle_error(index, key, v, &other, None)),
        Resolution::Missing(_) => Err(no_match(key)),
    }
}

/// An edge flag's handle that matches no node: the one wording (the
/// orchestrator's E2/E4 ruling), with the flag named and the value not.
fn no_match(key: &str) -> GraphError {
    crate::leases::repo::no_node_matches().with_hint(format!(
        "--{} names no node; `{bin} search <words>` or `{bin} list` finds it",
        key.replace('_', "-"),
        bin = mdkg_format::program::BIN
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_name_skips_every_one_taken() {
        let taken = [".mdkg/work/task-a.md", ".mdkg/work/task-a-2.md"];
        let name = free_name("work", "task-a", |c| taken.contains(&c)).expect("free");
        assert_eq!(name, ".mdkg/work/task-a-3.md");
        let name = free_name("work", "task-b", |c| taken.contains(&c)).expect("free");
        assert_eq!(name, ".mdkg/work/task-b.md");
        assert!(free_name("work", "task-a", |_| true).is_err());
    }

    /// The conformance graph's config, with `max_file_bytes`. Read at run
    /// time, not included: an include of a path outside `crates/` leaves
    /// the affected-test selection unsure of this crate's modules.
    fn config(max_file_bytes: u64) -> Config {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/base/.mdkg/config.json");
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        value["index"]["limits"]["max_file_bytes"] = max_file_bytes.into();
        mdkg_graph::config::from_snapshot(value).unwrap()
    }

    #[test]
    fn a_body_too_big_with_no_text_or_with_front_matter_is_refused() {
        let config = config(64);
        let code = |body: &str| check_body(&config, body).err().map(|e| e.diagnostic.code);
        assert_eq!(code(""), Some(Code::NodeBodyEmpty));
        assert_eq!(code(" \n\t\r\n"), Some(Code::NodeBodyEmpty));
        assert_eq!(code(&"x".repeat(65)), Some(Code::IndexLimitExceeded));
        assert_eq!(code(&"x".repeat(64)), None);
        assert_eq!(code("\n---\ntitle: x\n---\n"), Some(Code::NodeBodyInvalid));
        assert_eq!(
            code("---\r\n---\r\n# Overview\n"),
            Some(Code::NodeBodyInvalid)
        );
        // A thematic break the front matter parser doesn't read as front
        // matter is body text.
        assert_eq!(code("---\n\n# Overview\n"), None);
        assert_eq!(code("---\nA rule, then text.\n"), None);
        assert_eq!(code("# Overview\n\n---\n\nA rule above.\n"), None);
    }

    #[test]
    fn a_body_replaces_the_rendered_one_byte_for_byte() {
        let rendered = "---\nid: task-1\ntitle: A\n---\n# Overview\n\nDescribe it.\n".to_owned();
        assert_eq!(with_body(rendered.clone(), None).unwrap(), rendered);
        assert_eq!(
            with_body(
                rendered.clone(),
                Some("\r\n# Overview\r\n\r\nMine.\r\n\r\n")
            )
            .unwrap(),
            "---\nid: task-1\ntitle: A\n---\n# Overview\n\nMine.\n"
        );
        // Only blank lines go: the first line's indentation (an indented
        // code block, F2) and trailing spaces stay.
        let body = "    let x = 1;  \n\n  - item\n\n\t\ttabbed";
        assert_eq!(
            with_body(rendered, Some(&format!("\n \n{body}\n\n"))).unwrap(),
            format!("---\nid: task-1\ntitle: A\n---\n{body}\n")
        );
        assert_eq!(normalize_body(&format!("{body}\n")), format!("{body}\n"));
    }

    #[test]
    fn a_request_s_body_is_part_of_its_digest_only_when_given() {
        let spec = NewSpec {
            node_type: "task".into(),
            title: "A".into(),
            ..NewSpec::default()
        };
        let without = new_request(&spec).unwrap();
        // The digest a request without a body had before bodies existed.
        let earlier = mdkg_format::Digest::of_record(&serde_json::json!({
            "type": "task", "title": "A", "status": null, "priority": null,
            "parent": null, "epic": null, "prev": null, "next": null,
            "tags": [], "owners": [], "refs": [], "relates": [],
            "blocked_by": [], "blocks": [], "skills": [], "scope": [],
            "kind": null,
        }))
        .unwrap()
        .to_string();
        assert_eq!(without, earlier);
        let with = |body: &str| {
            new_request(&NewSpec {
                body: Some(body.into()),
                ..NewSpec {
                    node_type: "task".into(),
                    title: "A".into(),
                    ..NewSpec::default()
                }
            })
            .unwrap()
        };
        assert_ne!(with("one"), without);
        assert_ne!(with("one"), with("two"));
    }
}
