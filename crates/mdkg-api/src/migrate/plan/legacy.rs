//! The planner's handling of what 0.6 kept outside its ref keys: the
//! strings in loops' and agent workflow types' keys that may name nodes,
//! and legacy archive sidecars, whose nodes are written to new files.

use mdkg_format::Digest;
use mdkg_format::ids::is_portable_id_ref;

use super::{
    Action, FileChange, Ids, NodeFile, PlanError, Source, Target, canonical, is_edge_key,
    list_items, split,
};
use crate::migrate::archives;

/// Whether `key` holds strings the format doesn't interpret, of which
/// `migrate` rewrites only exact 0.6.0 ids (section 5): the `*_refs` keys
/// of loops and agent workflow types, and any other `*_refs` key that isn't
/// a ref on `node_type`.
fn is_opaque_refs_key(key: &str, node_type: &str) -> bool {
    key.ends_with("_refs") && !is_extension(key) && !is_edge_key(key, node_type)
}

/// Whether `key` names one node from an agent workflow node, as 0.6's work
/// contracts wrote them: `agent_id`, `work_id`, `work_order_id`,
/// `receipt_id`, `target_id`, and any other `*_id` or `*_ref` key of those
/// types (`request_ref`, `source_ref`, a template's `approval_ref`).
fn is_relationship_key(key: &str, node_type: &str) -> bool {
    mdkg_format::node::is_agent_type(node_type)
        && (key.ends_with("_id") || key.ends_with("_ref"))
        && !matches!(key, "legacy_id" | "graph_id" | "node_id")
        && !is_extension(key)
}

fn is_extension(key: &str) -> bool {
    key.starts_with("x_") || key.starts_with("x-")
}

/// A value of `key` on a node of `node_type` rewritten, when the key holds
/// strings that may name nodes; `None` for any other key. The inner `None`
/// drops a scalar's line.
///
/// - An opaque `*_refs` value has each item that is exactly the 0.6.0 id of
///   a node that stays replaced by its new id; every other item (a
///   qualified id, a URI, any string) stays as written, in place.
/// - A workflow relationship key's value (or each item of a list) names
///   one node by its 0.6.0 id, unqualified or workspace-qualified, in any
///   case ([`relationship`]): it becomes that node's id. One this branch
///   holds no node for goes to `removed`, as a ref field's does
///   ([`moved`]). Anything else (an id no node has, a URI, any string)
///   stays as written.
pub(super) fn node_names(
    key: &str,
    node_type: &str,
    value: &str,
    ids: &Ids<'_>,
    removed: &mut Vec<(String, String)>,
) -> Option<Option<String>> {
    let opaque = is_opaque_refs_key(key, node_type);
    if !opaque && !is_relationship_key(key, node_type) {
        return None;
    }
    let mut one = |item: &str| -> Option<String> {
        if opaque {
            return Some(
                ids.local
                    .get(&ids.here(item))
                    .cloned()
                    .unwrap_or_else(|| item.to_string()),
            );
        }
        match relationship(item, ids) {
            Some(Target::Node(new)) => Some(new),
            Some(t) if moved(key, item, &t, removed) => None,
            _ => Some(item.to_string()),
        }
    };
    Some(match list_items(value) {
        Some(items) => {
            let kept: Vec<String> = items.into_iter().filter_map(&mut one).collect();
            Some(format!("[{}]", kept.join(", ")))
        }
        None => one(value),
    })
}

/// What a relationship value names: as written, or, when that names
/// nothing and it's a valid id or `workspace:id` in another case
/// (`ROOT:WORK.A`), what it names lowercased, as 0.6's ids are.
fn relationship(item: &str, ids: &Ids<'_>) -> Option<Target> {
    let named = |t: &Option<Target>| t.as_ref().is_some_and(|t| *t != Target::Unknown);
    let found = ids.resolve_ref(item);
    if named(&found) || !is_portable_id_ref(item) {
        return found;
    }
    let lower = ids.resolve_ref(&item.to_lowercase());
    if named(&lower) { lower } else { found }
}

/// Records in `removed` (the node's body lists them) a ref under `key` to
/// a node this branch holds no node for, by what it names: `false` for a
/// node that stays, or nothing known.
pub(super) fn moved(
    key: &str,
    item: &str,
    target: &Target,
    removed: &mut Vec<(String, String)>,
) -> bool {
    let note = match target {
        // By the id it will have, until its branch merges.
        Target::Elsewhere(new) => format!("{new} ({item}, on another branch)"),
        // A record there, after that branch migrates: kept as written,
        // since no record on this branch holds it.
        Target::ElsewhereRecord => {
            format!("{item} (a checkpoint or finished test on another branch)")
        }
        Target::Converted(_) => format!("{item} (a checkpoint or finished test, now a log record)"),
        Target::Node(_) | Target::Unknown => return false,
    };
    removed.push((key.to_string(), note));
    true
}

/// The value of the `x-local.<key>` line a key outside the node schema
/// becomes: a workflow relationship key's (a template's `approval_ref`)
/// names rewritten first, as [`node_names`] does; any other value as 0.6.0
/// read it. `None` drops the line.
pub(super) fn local_value(
    key: &str,
    node_type: &str,
    value: &str,
    ids: &Ids<'_>,
    removed: &mut Vec<(String, String)>,
) -> Option<String> {
    let v = match is_relationship_key(key, node_type) {
        true => node_names(key, node_type, value, ids, removed)
            .unwrap_or_else(|| Some(value.to_string()))?,
        false => value.to_string(),
    };
    Some(canonical(key, &v))
}

/// The change that writes `file`'s migrated `content`: over the file
/// itself, or, for a legacy archive sidecar, which stays as it is, as a new
/// node file ([`archives::node_path`]) that lists the archive's folder in
/// its `artifacts`.
pub(super) fn written(
    source: &Source,
    file: &NodeFile,
    content: String,
) -> Result<FileChange, PlanError> {
    let target = source
        .folders
        .get(&file.ws)
        .and_then(|folder| archives::node_path(&file.path, folder));
    let (path, before, content) = match target {
        Some(target) => {
            let content = with_artifact(&content, &file.path, archives::folder_of(&file.path))?;
            (target, String::new(), content)
        }
        None => (
            file.path.clone(),
            Digest::of_bytes(file.content.as_bytes()).to_string(),
            content,
        ),
    };
    Ok(FileChange {
        path,
        action: Action::Write,
        before,
        after: Some(Digest::of_bytes(content.as_bytes()).to_string()),
        content: Some(content),
    })
}

/// `content` with `item` added to its frontmatter's `artifacts` list (made
/// when it has none), once. An item the list syntax can't hold as one item
/// (a `,`, `[` or `]`, a line break, or space at either end, which reading
/// it back would split or trim) stops the plan.
fn with_artifact(content: &str, path: &str, item: &str) -> Result<String, PlanError> {
    let edge = |c: char| c.is_whitespace() || c == '\u{feff}';
    if item.is_empty()
        || item.contains([',', '[', ']', '\r', '\n'])
        || item.trim_matches(edge) != item
    {
        return Err(PlanError {
            path: path.to_string(),
            message: format!(
                "the archive folder {item:?} can't be listed in the node's artifacts: a list \
                 item can't hold `,`, `[`, `]`, a line break or space at either end; rename it"
            ),
        });
    }
    let s = split(content, path)?;
    let mut out = s.open.to_string();
    let mut added = false;
    for line in &s.lines {
        if line.key == Some("artifacts") {
            // A value that isn't a list stays as written (and fails
            // validation before the swap), never a second key.
            added = true;
            if let Some(mut items) = list_items(line.value) {
                if !items.contains(&item) {
                    items.push(item);
                }
                out.push_str(&format!("artifacts: [{}]{}", items.join(", "), line.ending));
                continue;
            }
        }
        out.push_str(line.raw);
    }
    if !added {
        let ending = s.lines.last().map_or("\n", |l| l.ending);
        out.push_str(&format!("artifacts: [{item}]{ending}"));
    }
    out.push_str(s.close);
    out.push_str(s.body);
    Ok(out)
}

#[cfg(test)]
mod tests;
