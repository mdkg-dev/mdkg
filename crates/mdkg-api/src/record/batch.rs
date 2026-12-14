//! `node.batch`: a declarative batch of node creates and edits, applied as
//! one graph commit through the node writers ([`crate::record::create`]'s
//! rendering and [`crate::record::edits`]'s recording).
//!
//! The whole batch is checked first, with nothing written: every key,
//! `{KEY}` placeholder and edge resolves, each new and edited node parses,
//! and the graph with all of them in it passes the checks the index makes.
//! `dry` stops there and returns the plan. Otherwise the new files and the
//! edits are recorded together, and the result maps each key to the id
//! minted for it.

use std::collections::{BTreeMap, BTreeSet};

use mdkg_format::frontmatter::Value as FmValue;
use mdkg_format::node::{FormatVersion, WORK_TYPES};
use mdkg_format::{Code, Diagnostic, NodeId};
use mdkg_graph::{Config, ErrorKind, GraphError, Index, IndexNode, config, index, templates};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::leases::holds::require_authority_hold;
use crate::leases::inputs::Inputs;
use crate::leases::repo::{Repo, require_writable};
use crate::record::create::{NewSpec, require_registered_writer, today};
use crate::record::edits::{Change, Edit, NewFile, apply_changes, lexical};
use crate::record::publish::{Effects, RequestIds};
use crate::{Call, GraphRef, Report};
use mdkg_format::time::rfc3339_ms;

/// `node.batch`'s request: the batch, as the CLI's `--data-file` gives it,
/// and whether to only plan it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRequest {
    pub data: BatchSpec,
    /// Check and plan only; nothing is written.
    #[serde(default, deserialize_with = "switch")]
    pub dry: bool,
}

/// The batch.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchSpec {
    /// Nodes to create, each under a key the batch names it by.
    #[serde(default)]
    pub nodes: Vec<BatchNode>,
    /// Edits to existing nodes, or to nodes this batch creates.
    #[serde(default)]
    pub edits: Vec<BatchEdit>,
    /// Keys from earlier batches, or nodes of another graph: key to id.
    #[serde(default)]
    pub known: BTreeMap<String, String>,
    /// The commit's subject (one line); a default names the counts.
    #[serde(default)]
    pub message: Option<String>,
}

/// A node to create.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchNode {
    /// `[A-Z][A-Z0-9_]*`: `{KEY}` in any text, and the key in an edge,
    /// name this node's id.
    pub key: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub title: String,
    /// The body, replacing the type's template body.
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub epic: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default)]
    pub relates: Vec<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// Other frontmatter fields to set.
    #[serde(default)]
    pub fields: BTreeMap<String, FieldValue>,
}

/// An edit to one node.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchEdit {
    /// A key of this batch or of `known`, or a node's id or handle.
    pub node: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub epic: Option<String>,
    /// Values added to each list, each once.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Tags taken off: what reopens an item an `archived`, `folded` or
    /// `superseded` tag withdrew from assignment (`goal next`'s `reopen`).
    #[serde(default)]
    pub untag: Vec<String>,
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default)]
    pub relates: Vec<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// Nodes taken out of `blocked_by`.
    #[serde(default)]
    pub unblock: Vec<String>,
    /// Other frontmatter fields to set.
    #[serde(default)]
    pub fields: BTreeMap<String, FieldValue>,
    /// Level-1 sections by heading: the new text under the heading, or
    /// null to remove the section.
    #[serde(default)]
    pub sections: BTreeMap<String, Option<String>>,
    /// Exact body text to replace, in order.
    #[serde(default)]
    pub replace: Vec<Replace>,
    /// A paragraph added at the end of the body.
    #[serde(default)]
    pub append: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Replace {
    pub old: String,
    pub new: String,
}

/// A frontmatter value: text, a number or a switch (written as text), or
/// a list of text.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum FieldValue {
    Text(String),
    Number(i64),
    Switch(bool),
    List(Vec<String>),
}

/// What `node.batch` reports.
#[derive(Debug, Default, PartialEq, serde::Deserialize, Serialize, JsonSchema)]
pub struct BatchData {
    /// Nothing was written: the plan only.
    pub dry: bool,
    pub plan: BatchPlan,
    /// Each created node's key and its minted id (a real run only).
    pub ids: BTreeMap<String, String>,
    /// The commit holding the batch; empty on a dry run, or when nothing
    /// reached git.
    pub commit: String,
    /// The changesets recorded for the edited nodes' leases.
    pub changesets: Vec<String>,
}

/// What the batch does: the same on a dry run and the real one.
#[derive(Debug, Default, Clone, PartialEq, serde::Deserialize, Serialize, JsonSchema)]
pub struct BatchPlan {
    pub creates: Vec<PlannedCreate>,
    pub edits: Vec<PlannedEdit>,
    /// The graph paths the commit holds, sorted.
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize, Serialize, JsonSchema)]
pub struct PlannedCreate {
    pub key: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub title: String,
    /// The file's graph path (a name taken meanwhile gets `-2`…).
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize, Serialize, JsonSchema)]
pub struct PlannedEdit {
    /// The node's id.
    pub node: String,
    pub path: String,
    /// What the edit changes: field names, `section:<heading>`, `replace`
    /// and `append`, in order.
    pub changes: Vec<String>,
}

/// A batch checked and rendered, before anything is written.
struct Planned {
    plan: BatchPlan,
    new: Vec<NewFile>,
    edits: Vec<Edit>,
    ids: BTreeMap<String, String>,
}

/// Fields a batch never sets: the node's identity and its times are the
/// writers'.
/// `status` too: it has its own property, whose `done` a batch refuses.
const FIXED: &[&str] = &["id", "type", "created", "updated", "status"];

/// A status only `done` sets on work, after its gate: a batch never
/// finishes work, by its edits or by creating it finished.
fn finishes(node_type: &str, status: Option<&str>) -> bool {
    WORK_TYPES.contains(&node_type) && status.is_some_and(|s| s.trim().eq_ignore_ascii_case("done"))
}

fn finishing(who: &str) -> Diagnostic {
    problem(format!("{who}: a batch doesn't finish work"))
        .with_hint(format!("use `{} done`", mdkg_format::program::BIN))
}

fn problem(message: impl Into<String>) -> Diagnostic {
    Diagnostic::error(Code::UsageInvalidArguments, message)
}

fn is_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_uppercase())
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// `text` with each `{KEY}` (an uppercase key, so code and JSON braces are
/// left alone) replaced by its id; an unknown key is a problem.
fn fill(
    text: &str,
    ids: &BTreeMap<String, String>,
    who: &str,
    problems: &mut Vec<Diagnostic>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) if is_key(&after[..close]) => {
                let key = &after[..close];
                match ids.get(key) {
                    Some(id) => out.push_str(id),
                    None => {
                        problems.push(problem(format!("{who}: unresolved placeholder {{{key}}}")));
                        out.push_str(&rest[open..open + close + 2]);
                    }
                }
                rest = &after[close + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn field_value(value: &FieldValue) -> FmValue {
    match value {
        FieldValue::Text(t) => FmValue::String(t.clone()),
        FieldValue::Number(n) => FmValue::String(n.to_string()),
        FieldValue::Switch(b) => FmValue::Bool(*b),
        FieldValue::List(items) => FmValue::List(items.clone()),
    }
}

/// The batch checked whole and rendered in memory. Every problem found is
/// returned, not only the first.
fn plan(
    repo: &Repo,
    req: &BatchSpec,
    now: u64,
    fx: &mut Effects<'_>,
) -> Result<Planned, Vec<Diagnostic>> {
    let one = |e: GraphError| vec![*e.diagnostic];
    let config = config::load(&repo.root).map_err(one)?;
    if config.format != FormatVersion::V07 {
        return Err(vec![problem("node.batch needs a format 0.7 graph")]);
    }
    let index = index::build(&repo.root, &config).map_err(one)?;
    let lex = lexical(&config);
    let mut problems = Vec::new();

    // Keys, and the ids they name.
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    for (key, id) in &req.known {
        if !is_key(key) {
            problems.push(problem(format!("known key `{key}` isn't [A-Z][A-Z0-9_]*")));
        }
        // A known key names a node by its full id (or another graph's
        // node by its reference), never other text.
        if mdkg_format::NodeRef::parse(id.trim()).is_err() {
            problems.push(problem(format!("known key {key} doesn't name a node id")));
            continue;
        }
        ids.insert(key.clone(), id.trim().to_owned());
    }
    let mut created: BTreeMap<String, usize> = BTreeMap::new();
    let mut minted = Vec::with_capacity(req.nodes.len());
    for (i, n) in req.nodes.iter().enumerate() {
        if !is_key(&n.key) {
            problems.push(problem(format!("key `{}` isn't [A-Z][A-Z0-9_]*", n.key)));
        } else if created.contains_key(&n.key) || req.known.contains_key(&n.key) {
            problems.push(problem(format!("key {} is used twice", n.key)));
        }
        created.insert(n.key.clone(), i);
        let t = if n.node_type == "chk" {
            "checkpoint".to_owned()
        } else {
            n.node_type.to_lowercase()
        };
        if finishes(&t, n.status.as_deref()) {
            problems.push(finishing(&n.key));
        }
        if crate::record::create::in_store_work(&config, &t) {
            problems.push(problem(format!(
                "{}: node.batch doesn't create local work (work.committed: none); use `new`",
                n.key
            )));
        }
        let id = match crate::record::create::folder_for(&t) {
            None => {
                problems.push(problem(format!(
                    "{}: `new` doesn't create {t} nodes",
                    n.key
                )));
                None
            }
            // Its key still names an id, so the refusal is said once.
            Some(_) => match NodeId::mint(&t) {
                Ok(id) => Some(id),
                Err(e) => {
                    problems.push(problem(format!("{}: {e}", n.key)));
                    None
                }
            },
        };
        if let Some(id) = &id {
            ids.insert(n.key.clone(), id.to_string());
        }
        minted.push((t, id));
    }

    // An edge value: a key's id, or a node the graph has (a ref may also
    // be a URI or another graph's node, as `new` takes them).
    let edge = |key: &str, v: &str, fx: &mut Effects<'_>, problems: &mut Vec<Diagnostic>| {
        let v = v.trim();
        if let Some(id) = ids.get(v) {
            return Some(id.clone());
        }
        if key == "refs" && mdkg_format::ids::is_uri_ref(v) {
            return Some(v.to_owned());
        }
        match crate::record::create::edge_value(&index, true, key, v, fx) {
            Ok((_, written)) => Some(written),
            Err(_) if is_key(v) => {
                problems.push(problem(format!("{key}: unknown key {v}")));
                None
            }
            Err(e) => {
                problems.push(*e.diagnostic);
                None
            }
        }
    };

    // Each new node, rendered from its type's template as `new` renders it.
    let mut new = Vec::with_capacity(req.nodes.len());
    let mut new_changes: Vec<Vec<Change>> = Vec::new();
    for (n, (t, id)) in req.nodes.iter().zip(&minted) {
        let mut changes = Vec::new();
        let mut spec = NewSpec {
            node_type: t.clone(),
            title: fill(n.title.trim(), &ids, &n.key, &mut problems),
            status: n.status.clone(),
            priority: n.priority,
            tags: n.tags.clone(),
            owners: n.owners.clone(),
            ..NewSpec::default()
        };
        // Edges to this batch's nodes are written once their ids are in
        // the text; the rest resolve as `new`'s do.
        for (key, value, slot) in [
            ("epic", &n.epic, &mut spec.epic),
            ("parent", &n.parent, &mut spec.parent),
        ] {
            if let Some(v) = value {
                match created.get(v.trim()).and_then(|_| ids.get(v.trim())) {
                    Some(id) => changes.push(Change::Set(key.into(), FmValue::String(id.clone()))),
                    None => {
                        *slot = edge(key, v, fx, &mut problems).or(Some(v.clone()));
                    }
                }
            }
        }
        for (key, values, slot) in [
            ("refs", &n.refs, &mut spec.refs),
            ("relates", &n.relates, &mut spec.relates),
            ("blocked_by", &n.blocked_by, &mut spec.blocked_by),
        ] {
            let mut inside = Vec::new();
            for v in values {
                match created.get(v.trim()).and_then(|_| ids.get(v.trim())) {
                    Some(id) => inside.push(id.clone()),
                    None => {
                        if let Some(id) = edge(key, v, fx, &mut problems) {
                            slot.push(id);
                        }
                    }
                }
            }
            if !inside.is_empty() {
                changes.push(Change::Add(key.into(), inside));
            }
        }
        for (field, value) in &n.fields {
            if FIXED.contains(&field.as_str()) {
                problems.push(problem(format!(
                    "{}: `{field}` isn't set by a batch",
                    n.key
                )));
                continue;
            }
            let value = match field_value(value) {
                FmValue::String(s) => FmValue::String(fill(&s, &ids, &n.key, &mut problems)),
                other => other,
            };
            changes.push(Change::Set(field.clone(), value));
        }
        let body = n
            .body
            .as_deref()
            .map(|b| fill(b, &ids, &n.key, &mut problems));
        new_changes.push(changes);
        let Some(id) = id else { continue };
        let id_text = id.to_string();
        let stamp = rfc3339_ms(id.uuid().unix_ms().unwrap_or_else(|| (fx.clock)()));
        let rendered = templates::template_text(&repo.root, &config, t)
            .and_then(|(template, _)| {
                let ctx = crate::record::create::context_for(
                    &spec, &config, &index, &id_text, &stamp, fx,
                )?;
                crate::record::create::render(&template, &ctx)
            })
            .and_then(|content| crate::record::create::with_body(content, body.as_deref()));
        match rendered {
            Ok(content) => new.push(NewFile {
                id: id_text,
                folder: crate::record::create::folder_for(t).expect("checked above"),
                // From the title as given, so the dry run and the real
                // one, which mint different ids, name the same file.
                stem: format!("{t}-{}", crate::record::create::slugify(n.title.trim())),
                content,
            }),
            Err(e) => problems.push(e.diagnostic.with_path_if_none(&n.key)),
        }
    }

    // The edits, each as changes to the node's text.
    let today = today(repo, now);
    let mut edits: Vec<Edit> = Vec::new();
    let mut edited: BTreeSet<String> = BTreeSet::new();
    let mut planned_edits = Vec::new();
    for e in &req.edits {
        let target = e.node.trim();
        let who = target.to_owned();
        let mut changes = Vec::new();
        let mut names = Vec::new();
        let set = |changes: &mut Vec<Change>, names: &mut Vec<String>, k: &str, v: FmValue| {
            changes.push(Change::Set(k.into(), v));
            names.push(k.to_owned());
        };
        if let Some(title) = &e.title {
            let title = fill(title.trim(), &ids, &who, &mut problems);
            set(&mut changes, &mut names, "title", FmValue::String(title));
        }
        if let Some(status) = &e.status {
            set(
                &mut changes,
                &mut names,
                "status",
                FmValue::String(status.to_lowercase()),
            );
        }
        if let Some(p) = e.priority {
            set(
                &mut changes,
                &mut names,
                "priority",
                FmValue::String(p.to_string()),
            );
        }
        if let Some(v) = &e.epic
            && let Some(id) = edge("epic", v, fx, &mut problems)
        {
            set(&mut changes, &mut names, "epic", FmValue::String(id));
        }
        if !e.tags.is_empty() {
            changes.push(Change::Add("tags".into(), e.tags.clone()));
            names.push("tags".into());
        }
        if !e.untag.is_empty() {
            changes.push(Change::Remove("tags".into(), e.untag.clone()));
            names.push("tags".into());
        }
        for (key, values) in [
            ("refs", &e.refs),
            ("relates", &e.relates),
            ("blocked_by", &e.blocked_by),
        ] {
            if values.is_empty() {
                continue;
            }
            let resolved: Vec<String> = values
                .iter()
                .filter_map(|v| edge(key, v, fx, &mut problems))
                .collect();
            changes.push(Change::Add(key.into(), resolved));
            names.push(key.into());
        }
        if !e.unblock.is_empty() {
            let resolved: Vec<String> = e
                .unblock
                .iter()
                .filter_map(|v| edge("blocked_by", v, fx, &mut problems))
                .collect();
            changes.push(Change::Remove("blocked_by".into(), resolved));
            names.push("blocked_by".into());
        }
        for (field, value) in &e.fields {
            if FIXED.contains(&field.as_str()) {
                problems.push(problem(format!("{who}: `{field}` isn't set by a batch")));
                continue;
            }
            let value = match field_value(value) {
                FmValue::String(s) => FmValue::String(fill(&s, &ids, &who, &mut problems)),
                other => other,
            };
            set(&mut changes, &mut names, field, value);
        }
        for (heading, text) in &e.sections {
            let text = text.as_deref().map(|t| fill(t, &ids, &who, &mut problems));
            changes.push(Change::Section(heading.clone(), text));
            names.push(format!("section:{}", heading.trim()));
        }
        for r in &e.replace {
            let old = fill(&r.old, &ids, &who, &mut problems);
            let new_text = fill(&r.new, &ids, &who, &mut problems);
            changes.push(Change::Replace(old, new_text));
            names.push("replace".into());
        }
        if let Some(text) = &e.append {
            changes.push(Change::Append(fill(text, &ids, &who, &mut problems)));
            names.push("append".into());
        }
        // An edit of a node this batch creates is part of its creation.
        if let Some(&i) = created.get(target) {
            if minted
                .get(i)
                .is_some_and(|(t, _)| finishes(t, e.status.as_deref()))
            {
                problems.push(finishing(target));
                continue;
            }
            new_changes[i].extend(changes);
            continue;
        }
        let handle = req.known.get(target).map_or(target, String::as_str);
        let node = match crate::entries::env::noted_node(&index, handle, "node") {
            Ok((node, notes)) => {
                fx.notices.extend(notes);
                node.clone()
            }
            Err(_) if is_key(target) => {
                problems.push(problem(format!("edit: unknown key {target}")));
                continue;
            }
            Err(e) => {
                problems.push(*e.diagnostic);
                continue;
            }
        };
        if !edited.insert(node.qid.clone()) {
            problems.push(problem(format!(
                "{} is edited twice; merge the edits",
                node.id
            )));
            continue;
        }
        // `done` judges its gate and records its mark; a batch never
        // finishes work.
        if finishes(&node.node_type, e.status.as_deref()) {
            problems.push(finishing(&node.id));
            continue;
        }
        planned_edits.push(PlannedEdit {
            node: node.id.clone(),
            path: node.path.clone(),
            changes: names,
        });
        edits.push(Edit {
            node,
            fields: vec![("updated", FmValue::String(today.clone()))],
            content: None,
            changes,
            expect: None,
        });
    }
    // The creations' own changes: their in-batch edges, fields and edits.
    let mut with_changes = Vec::with_capacity(new.len());
    let mut new_iter = new.into_iter();
    for ((n, (_, id)), changes) in req.nodes.iter().zip(&minted).zip(&new_changes) {
        if id.is_none() {
            continue;
        }
        let Some(mut file) = new_iter.next() else {
            break;
        };
        let rel = format!(".mdkg/{}/{}.md", file.folder, file.stem);
        match apply_changes(&file.content, &rel, changes, lex) {
            Ok(content) => file.content = content,
            Err(e) => problems.push(e.diagnostic.with_path_if_none(&n.key)),
        }
        with_changes.push(file);
    }
    let new = with_changes;

    // Names, and the graph with every new and edited node in it, checked
    // as the index checks it.
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut creates = Vec::with_capacity(new.len());
    let mut files: Vec<(String, String)> = Vec::new();
    // The edited nodes' new text, its problems said with the rest.
    for edit in &edits {
        match crate::record::edits::edited_content(repo, lex, edit) {
            Ok(content) => files.push((edit.node.path.clone(), content)),
            Err(e) => problems.push(*e.diagnostic),
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    // With no problems, every node was minted and rendered, in order.
    for ((file, n), (t, _)) in new.iter().zip(&req.nodes).zip(&minted) {
        let rel = crate::record::create::free_name(file.folder, &file.stem, |c| {
            taken.contains(&c.to_ascii_lowercase()) || repo.root.join(c).exists()
        })
        .map_err(one)?;
        taken.insert(rel.to_ascii_lowercase());
        creates.push(PlannedCreate {
            key: n.key.clone(),
            node_type: t.clone(),
            title: n.title.trim().to_owned(),
            path: rel.clone(),
        });
        files.push((rel, file.content.clone()));
    }
    check_preview(repo, &config, &index, &files).map_err(one)?;
    let mut paths: Vec<String> = files.iter().map(|(p, _)| p.clone()).collect();
    paths.sort();
    let created_keys: BTreeMap<String, String> = req
        .nodes
        .iter()
        .filter_map(|n| ids.get(&n.key).map(|id| (n.key.clone(), id.clone())))
        .collect();
    Ok(Planned {
        plan: BatchPlan {
            creates,
            edits: planned_edits,
            paths,
        },
        new,
        edits,
        ids: created_keys,
    })
}

/// The graph as the batch leaves it, checked as `new` checks one node
/// ([`crate::record::create`]'s in-memory check): each file parses, the
/// index limits hold, and the graph checks pass.
fn check_preview(
    repo: &Repo,
    config: &Config,
    index: &Index,
    files: &[(String, String)],
) -> Result<(), GraphError> {
    let limits = &config.limits;
    let documents = mdkg_graph::discovery::discover(&repo.root, config)?;
    let replaced: BTreeSet<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    let (mut count, mut bytes) = (0u64, 0u64);
    for (_, docs) in &documents.by_workspace {
        for f in docs {
            let rel = f
                .strip_prefix(&repo.root)
                .map(|r| r.to_string_lossy().into_owned())
                .unwrap_or_default();
            if replaced.contains(rel.as_str()) {
                continue;
            }
            count += 1;
            bytes += std::fs::metadata(f).map_or(0, |m| m.len());
        }
    }
    for (_, content) in files {
        count += 1;
        bytes += content.len() as u64;
    }
    let over = if files
        .iter()
        .any(|(_, c)| c.len() as u64 > limits.max_file_bytes)
    {
        Some("index.limits.max_file_bytes")
    } else if count > limits.max_files {
        Some("index.limits.max_files")
    } else if bytes > limits.max_total_bytes {
        Some("index.limits.max_total_bytes")
    } else {
        None
    };
    if let Some(limit) = over {
        return Err(GraphError::failure(
            Code::IndexLimitExceeded,
            format!("the batch would exceed {limit}"),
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
    let ws = config
        .workspaces
        .iter()
        .find(|w| w.enabled && matches!(w.path.trim_end_matches('/'), "." | "" | "./."))
        .map_or("root", |w| w.alias.as_str());
    let mut nodes: Vec<IndexNode> = index
        .nodes
        .iter()
        .filter(|n| !replaced.contains(n.path.as_str()))
        .cloned()
        .collect();
    let mut qids = Vec::new();
    for (rel, content) in files {
        let node = mdkg_format::node::parse_node(content, rel, &opts)
            .map_err(|e| GraphError::from_format(&e, &repo.root))?;
        mdkg_graph::validate::check_task_fields(&node.frontmatter, &node.body, content, rel)?;
        if node.identity.is_some() {
            return Err(GraphError::failure(
                Code::NodeIdentityUnsupported,
                "identity-bearing node requires an explicit v2 graph manifest",
            )
            .at(rel.clone(), None));
        }
        qids.push(format!("{ws}:{}", node.id));
        nodes.push(IndexNode::from_parsed(node, ws, rel.clone()));
    }
    let mut preview = Index::assemble_in(nodes, index.workspaces.clone(), config.graph_id);
    preview.private_work = index.private_work;
    let external: std::collections::HashSet<&str> =
        config.subgraphs.iter().map(String::as_str).collect();
    match mdkg_graph::graph_checks::collect(&preview, config.tolerant, &external)
        .into_iter()
        .next()
    {
        Some(first) => Err(GraphError::new(ErrorKind::Validation, first)),
        None => Ok(()),
    }
}

trait PathIfNone {
    fn with_path_if_none(self, path: &str) -> Diagnostic;
}

impl PathIfNone for Box<Diagnostic> {
    fn with_path_if_none(self, path: &str) -> Diagnostic {
        let mut d = *self;
        if d.path.is_none() {
            d.path = Some(path.to_owned());
        }
        d
    }
}

/// A switch given as a boolean or as its word (the CLI and a query give
/// every value as text).
pub(crate) fn switch<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Given {
        Switch(bool),
        Text(String),
    }
    match <Option<Given> as Deserialize>::deserialize(d)? {
        None => Ok(false),
        Some(Given::Switch(b)) => Ok(b),
        Some(Given::Text(t)) => match t.trim() {
            "true" | "1" | "" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(serde::de::Error::custom("`dry` must be true or false")),
        },
    }
}

/// `node.batch`: the batch checked whole, then (unless `dry`) its new
/// nodes and edits recorded as one commit, under the edited nodes' leases.
pub(crate) fn batch(call: &Call, req: &BatchRequest) -> Report<BatchData> {
    let lease = match Inputs::of(call) {
        Ok(lease) => lease,
        Err(error) => return crate::op::failed(error),
    };
    if !req.dry && call.read_only() {
        return crate::op::failed(
            GraphError::usage(
                Code::StoreReadOnly,
                "batch writes node files and coordinator state, and the graph is open read-only; \
                 nothing was written",
            )
            .with_hint("run batch on a graph opened for writes, or pass --dry"),
        );
    }
    if let Some(m) = &req.data.message
        && (m.trim().is_empty() || m.contains(['\n', '\r']) || m.len() > 200)
    {
        return crate::op::failed(GraphError::usage(
            Code::UsageInvalidArguments,
            "`message` must be one line of 1 to 200 bytes",
        ));
    }
    let mut notices = Vec::new();
    let mut released = Vec::new();
    let mut refused: Vec<Diagnostic> = Vec::new();
    let result = (|| -> Result<Report<BatchData>, GraphError> {
        let repo = lease.repo(call.root())?;
        if !req.dry {
            require_writable(&repo.top, repo.mode.is_some())?;
        }
        let actor = repo.actor(lease.actor.clone());
        let now = lease.clock.now_ms;
        let fault = |step: &str| call.fault(step);
        let clock = || lease.clock.now_ms;
        let mut fx = Effects {
            fault: &fault,
            notices: Vec::new(),
            lease_ttl_ms: lease.clock.lease_ttl_ms,
            requests: RequestIds::default(),
            clock: &clock,
            session: lease.env.session.clone(),
        };
        let planned = plan(&repo, &req.data, now, &mut fx);
        notices.append(&mut fx.notices);
        let planned = match planned {
            Ok(p) => p,
            Err(mut problems) => {
                let first = problems.remove(0);
                refused = problems;
                return Err(GraphError::new(ErrorKind::Usage, first));
            }
        };
        // Planning rejects unsupported types and local work. A valid plan
        // must name a writable destination even when only previewed.
        if repo.mode.is_none() && !planned.new.is_empty() {
            require_registered_writer(&repo.top)?;
        }
        if req.dry {
            return Ok(Report::ok(BatchData {
                dry: true,
                plan: planned.plan,
                ..BatchData::default()
            }));
        }
        // With a lease authority, the actor must hold each edited node
        // there, as for `done` and goal edits.
        let mut held = Vec::new();
        for e in &planned.edits {
            let leaf = repo.leaf(&e.node.path)?;
            let lease_record = require_authority_hold(
                &repo,
                &actor,
                &leaf,
                Some(&e.node.qid),
                lease.clock,
                &lease.env,
                &mut notices,
            )?;
            held.push((leaf, lease_record));
        }
        let mut store = repo.store_with_ttl(lease.clock.lease_ttl_ms)?;
        notices.extend(crate::store::upgrade_notices(&store));
        repo.observe(&mut store, now)?;
        let message = req.data.message.clone().unwrap_or_else(|| {
            format!(
                "batch: {} new, {} edited",
                planned.new.len(),
                planned.edits.len()
            )
        });
        let recorded = crate::record::edits::record_with_new(
            &repo,
            &mut store,
            &actor,
            &planned.new,
            &planned.edits,
            &message,
            now,
            &mut fx,
        );
        notices.append(&mut fx.notices);
        let (recorded, placed) = recorded?;
        released.extend(held.iter().filter_map(|(leaf, record)| {
            crate::record::done::release_at_authority(
                &repo,
                &actor,
                leaf,
                record.as_ref(),
                &lease.env,
            )
        }));
        recorded.release_store_leases(&mut store, &actor, now)?;
        // The plan as it ran: a name taken since the check gets `-2`….
        let mut plan = planned.plan;
        for (create, rel) in plan.creates.iter_mut().zip(&placed) {
            create.path = rel.clone();
        }
        let mut paths: Vec<String> = plan
            .creates
            .iter()
            .map(|c| c.path.clone())
            .chain(plan.edits.iter().map(|e| e.path.clone()))
            .collect();
        paths.sort();
        plan.paths = paths;
        Ok(Report::ok(BatchData {
            dry: false,
            plan,
            ids: planned.ids,
            commit: recorded.commit,
            changesets: recorded.changesets,
        }))
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(refused);
    report.diagnostics.extend(released);
    report.diagnostics.extend(notices);
    report
}
