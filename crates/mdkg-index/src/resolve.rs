//! Handles: every command that takes a node accepts a
//! full id, a unique id prefix (as with git's short SHAs) or a title
//! fragment. An ambiguous handle lists its matches.
//!
//! [`Handles`] is mdkg-format's [`HandleIndex`] over the graph as read, so
//! resolution follows mdkg-format's [`handle::resolve`] order and never
//! depends on the derived file being current. `HandleIndex` speaks 0.7 ids
//! only; on a graph not migrated yet, 0.6.0 ids resolve exactly, as before,
//! and title fragments through the same rules.

use mdkg_format::handle::{self, Candidate, HandleIndex, Via};
use mdkg_format::id::{IdPrefix, NodeId, NodeRef, Uuid7};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::index::RefTarget;
use mdkg_graph::resolve::{
    LegacyHandle, Resolution, format_resolve_error, qualified_legacy, resolve_qid,
};
use mdkg_graph::{GraphError, Index, IndexNode};

/// The most matches an ambiguity error lists.
pub const MAX_LISTED: usize = 5;

/// A migrated node's 0.6.0 id.
fn legacy_id(node: &IndexNode) -> Option<&str> {
    node.legacy_id.as_deref()
}

/// The graph as read, as a [`HandleIndex`]: its nodes with 0.7 ids, in one
/// workspace or all.
#[derive(Debug)]
pub struct Handles<'a> {
    index: &'a Index,
    /// Each 0.7 node's parsed id, with its place in `index.nodes`.
    ids: Vec<(NodeId, usize)>,
}

impl<'a> Handles<'a> {
    pub fn new(index: &'a Index, ws: Option<&str>) -> Self {
        let ids = index
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| ws.is_none_or(|w| n.ws == w))
            .filter_map(|(i, n)| NodeId::parse(&n.id).ok().map(|id| (id, i)))
            .collect();
        Handles { index, ids }
    }

    fn matching(&self, keep: impl Fn(&NodeId, &IndexNode) -> bool) -> Vec<Candidate> {
        self.ids
            .iter()
            .filter(|(id, i)| keep(id, &self.index.nodes[*i]))
            .map(|(id, i)| Candidate {
                id: id.clone(),
                title: self.index.nodes[*i].title.clone(),
            })
            .collect()
    }

    /// The qid of a node this index handed out.
    fn qid(&self, id: &NodeId) -> Option<String> {
        self.ids
            .iter()
            .find(|(i, _)| i == id)
            .map(|(_, n)| self.index.nodes[*n].qid.clone())
    }
}

impl HandleIndex for Handles<'_> {
    fn by_uuid(&self, uuid: Uuid7) -> Option<Candidate> {
        self.matching(|id, _| id.uuid() == uuid).into_iter().next()
    }

    /// Exact: unqualified, or qualified with one of the graph's workspaces
    /// as 0.6 wrote refs (`aux:task-1`), which names that workspace's node
    /// (format 0.7, section 6).
    /// Read as [`resolve_qid`] reads it ([`LegacyHandle`]).
    fn by_legacy_id(&self, legacy: &str) -> Vec<Candidate> {
        match LegacyHandle::parse(self.index, legacy, None) {
            Some(handle) => self.matching(|_, n| handle.names(n)),
            None => Vec::new(),
        }
    }

    fn by_prefix(&self, prefix: &IdPrefix) -> Vec<Candidate> {
        self.matching(|id, _| prefix.matches(id))
    }

    fn by_title(&self, fragment: &str) -> Vec<Candidate> {
        let words = title_words(fragment);
        self.matching(|_, n| title_has(&n.title, &words))
    }
}

fn title_words(fragment: &str) -> Vec<String> {
    fragment
        .split(mdkg_format::js::is_js_whitespace)
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn title_has(title: &str, words: &[String]) -> bool {
    let title = title.to_lowercase();
    !words.is_empty() && words.iter().all(|w| title.contains(w.as_str()))
}

/// Resolves a handle by its id alone: steps 1 and 2 of [`resolve_handle`],
/// never a title fragment. For text that names nodes only by id, such as a
/// skill's include markers and rule citations.
pub fn resolve_id(index: &Index, handle: &str, ws: Option<&str>) -> Resolution {
    by_id(index, handle, ws).unwrap_or_else(|| Resolution::Missing(Vec::new()))
}

/// Steps 1 and 2 of [`resolve_handle`]: what the handle names by id, or
/// None when only a title fragment could still match it.
fn by_id(index: &Index, handle: &str, ws: Option<&str>) -> Option<Resolution> {
    let handle = mdkg_format::js::trim(handle);
    if handle.is_empty() {
        return Some(Resolution::Missing(Vec::new()));
    }
    match resolve_qid(index, handle, ws) {
        Resolution::Missing(candidates) if candidates.is_empty() => {}
        found => return Some(found),
    }
    let handles = Handles::new(index, ws);
    let to_qids = |matches: &[Candidate]| -> Vec<String> {
        let mut qids: Vec<String> = matches.iter().filter_map(|c| handles.qid(&c.id)).collect();
        qids.sort();
        qids
    };
    match handle::resolve(handle, index.graph_id, &handles) {
        handle::Resolution::Found { candidate, via, .. } if via != Via::Title => {
            if let Some(qid) = handles.qid(&candidate.id) {
                return Some(Resolution::Ok(qid));
            }
        }
        handle::Resolution::Ambiguous { matches, via } if via != Via::Title => {
            return Some(Resolution::Ambiguous(to_qids(&matches)));
        }
        handle::Resolution::OtherGraph(_) => return Some(Resolution::Missing(Vec::new())),
        // A full id or ref that names no node is final (format 0.7,
        // section 6): never a title.
        handle::Resolution::NotFound if NodeRef::parse(handle).is_ok() => {
            return Some(Resolution::Missing(Vec::new()));
        }
        // Titles are matched by `resolve_handle`, once, across 0.7 nodes
        // and nodes still on 0.6.0 ids (which HandleIndex can't name), by
        // the same rules.
        _ => {}
    }
    // A workspace-qualified legacy id (`aux:task-1`, `nope:task-1`) names
    // its node or nothing: never a title that happens to hold it.
    if qualified_legacy(&handle.to_lowercase()).is_some() {
        return Some(Resolution::Missing(Vec::new()));
    }
    None
}

/// Resolves a handle to one node's qid:
/// 1. an exact 0.6.0 id, qid or identity ref, as 0.6.0 resolves them;
/// 2. mdkg-format's order over 0.7 ids: a full id or ref, a `legacy_id`, a
///    unique UUID prefix (4+ hex digits, type optional);
/// 3. a title fragment, over every node.
///
/// A title fragment matches titles holding every word, ignoring case; one
/// title equal to the whole handle wins over the rest. `ws` limits every
/// step to one workspace.
pub fn resolve_handle(index: &Index, handle: &str, ws: Option<&str>) -> Resolution {
    if let Some(found) = by_id(index, handle, ws) {
        return found;
    }
    let handle = mdkg_format::js::trim(handle);
    let words = title_words(handle);
    let lower = handle.to_lowercase();
    let titled: Vec<&IndexNode> = index
        .nodes
        .iter()
        .filter(|n| ws.is_none_or(|w| n.ws == w))
        .filter(|n| title_has(&n.title, &words))
        .collect();
    let exact: Vec<&IndexNode> = titled
        .iter()
        .copied()
        .filter(|n| n.title.to_lowercase() == lower)
        .collect();
    let mut chosen = if exact.len() == 1 { exact } else { titled };
    match chosen.len() {
        0 => Resolution::Missing(Vec::new()),
        1 => Resolution::Ok(chosen[0].qid.clone()),
        _ => {
            chosen.sort_by(|a, b| a.qid.cmp(&b.qid));
            Resolution::Ambiguous(chosen.into_iter().map(|n| n.qid.clone()).collect())
        }
    }
}

/// When a handle resolved as a legacy id (a migrated node's `legacy_id`,
/// or a 0.6.0 id) that is also a prefix of 0.7 ids, a warning naming
/// both: the legacy id wins, and the prefix's nodes need their full id or
/// a longer prefix. A numbered legacy task id can also be a type-qualified
/// UUID prefix for tasks minted in the corresponding stretch of time.
pub fn shadowed(
    index: &Index,
    handle: &str,
    ws: Option<&str>,
    resolved: &Resolution,
) -> Option<Diagnostic> {
    let Resolution::Ok(qid) = resolved else {
        return None;
    };
    let node = index.get(qid)?;
    let lower = mdkg_format::js::trim(handle).to_lowercase();
    let by_legacy = legacy_id(node).is_some_and(|l| l.to_lowercase() == lower)
        || (NodeId::parse(&node.id).is_err() && (node.id == lower || node.qid == lower));
    if !by_legacy {
        return None;
    }
    let prefix = IdPrefix::parse(&lower)?;
    let handles = Handles::new(index, ws);
    let mut others: Vec<String> = handles
        .by_prefix(&prefix)
        .iter()
        .filter_map(|c| handles.qid(&c.id))
        .filter(|q| q != qid)
        .collect();
    if others.is_empty() {
        return None;
    }
    others.sort();
    Some(
        Diagnostic::warning(
            Code::NodeAmbiguous,
            format!(
                "the handle is {}'s legacy id, which wins; it is also a prefix of {} other node id(s)",
                display_id(index, qid),
                others.len()
            ),
        )
        .with_hint(format!(
            "for those, give the full id or a longer prefix: {}",
            describe(index, &others).join("; ")
        )),
    )
}

/// Resolves a handle as [`resolve_handle`] does, with what to tell the
/// actor: a `node.resolved` note naming the node (full id and title) for
/// any handle that isn't the node's full id or qid, and [`shadowed`]'s
/// warning when a legacy id also spells another node's prefix.
pub fn resolve_noted(
    index: &Index,
    handle: &str,
    ws: Option<&str>,
) -> (Resolution, Vec<Diagnostic>) {
    let resolved = resolve_handle(index, handle, ws);
    let mut notes: Vec<Diagnostic> = shadowed(index, handle, ws, &resolved).into_iter().collect();
    if let Resolution::Ok(qid) = &resolved
        && let Some(node) = index.get(qid)
        && !is_full_id(index, node, handle)
    {
        notes.push(Diagnostic::new(
            Code::NodeResolved,
            mdkg_format::Severity::Info,
            format!(
                "the handle names {}: {}",
                display_id(index, qid),
                node.title
            ),
        ));
    }
    (resolved, notes)
}

/// Whether a handle is `node`'s full id or qid, as written or as a ref
/// to it under its current type.
fn is_full_id(index: &Index, node: &IndexNode, handle: &str) -> bool {
    let lower = mdkg_format::js::trim(handle).to_lowercase();
    if lower == node.id || lower == node.qid {
        return true;
    }
    // A stale type still finds the node; it gets the note, which names
    // the node's current id.
    matches!(index.target(&lower), RefTarget::Local { node: t, stale: false } if t.qid == node.qid)
}

/// A migrated graph's ids share their time prefix, so a short prefix
/// rarely picks one node: a legacy id among the matches (else any in the
/// graph) to suggest instead, so the hint offers a usable handle.
fn legacy_example(index: &Index, qids: &[String]) -> Option<String> {
    qids.iter()
        .filter_map(|q| index.get(q))
        .chain(index.nodes.iter())
        .find_map(|n| n.legacy_id.clone())
}

/// How a node is named to a reader: its bare id in a format 0.7 graph,
/// where every id is unique, else its qid.
pub fn display_id(index: &Index, qid: &str) -> String {
    match index.get(qid) {
        Some(n) if index.graph_id.is_some() => n.id.clone(),
        _ => qid.to_string(),
    }
}

/// The matches of an ambiguous handle as `id  title` lines (`id (legacy
/// id)` for a migrated node), at most [`MAX_LISTED`], with a count of the
/// rest.
pub fn describe(index: &Index, qids: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = qids
        .iter()
        .take(MAX_LISTED)
        .map(|q| match index.get(q) {
            Some(n) => match &n.legacy_id {
                Some(legacy) => format!("{} ({legacy})  {}", display_id(index, q), n.title),
                None => format!("{}  {}", display_id(index, q), n.title),
            },
            None => q.clone(),
        })
        .collect();
    if qids.len() > MAX_LISTED {
        lines.push(format!("… and {} more", qids.len() - MAX_LISTED));
    }
    lines
}

/// An unresolved handle as an error: `node.not_found`, or `node.ambiguous`
/// (exit 7) listing the matches with their titles in the hint.
pub fn handle_error(
    index: &Index,
    label: &str,
    handle: &str,
    result: &Resolution,
    ws: Option<&str>,
) -> GraphError {
    match result {
        // The count in the message, the matches (with titles) only in the
        // hint: nothing typed is quoted.
        Resolution::Ambiguous(qids) => GraphError::ambiguous(format_resolve_error(
            label, handle, result, ws,
        ))
        .with_hint(format!(
            "matches: {}; give more of the id, or the full id{}",
            describe(index, qids).join("; "),
            legacy_example(index, qids)
                .map(|l| format!("; a legacy id like {l} works too"))
                .unwrap_or_default()
        )),
        other => GraphError::not_found(
            Code::NodeNotFound,
            format_resolve_error(label, handle, other, ws),
        )
        .with_hint(mdkg_graph::resolve::resolve_hint(other)),
    }
}

#[cfg(test)]
mod tests {
    use mdkg_graph::IndexNode;

    use super::*;

    const ROOT: &str = "task-01930000-0000-7000-8000-000000000001";
    const AUX: &str = "task-01930000-0000-7000-8000-000000000002";
    const FIX: &str = "task-01930000-0000-7000-8000-000000000003";

    fn node(id: &str, ws: &str, legacy: Option<&str>, title: &str) -> IndexNode {
        IndexNode {
            id: id.into(),
            legacy_id: legacy.map(str::to_string),
            identity: None,
            qid: format!("{ws}:{id}"),
            ws: ws.into(),
            node_type: "task".into(),
            title: title.into(),
            status: Some("todo".into()),
            priority: None,
            created: "2026-10-24".into(),
            updated: "2026-10-24".into(),
            tags: vec![],
            owners: vec![],
            links: vec![],
            artifacts: vec![],
            refs: vec![],
            aliases: vec![],
            skills: vec![],
            scope: vec![],
            attributes: Default::default(),
            extensions: Default::default(),
            path: format!(".mdkg/work/{id}.md"),
            edges: Default::default(),
            body: String::new(),
        }
    }

    /// `root` and `aux` each with a node migrated from their own `task-1`;
    /// titles that hold qualified handles, and one with a colon and a space.
    fn graph() -> Index {
        Index::assemble(
            vec![
                node(ROOT, "root", Some("task-1"), "nope:task-1"),
                node(AUX, "aux", Some("task-1"), "aux:task-2"),
                node(FIX, "root", None, "Fix: something"),
            ],
            vec!["root".into(), "aux".into()],
        )
    }

    #[test]
    fn handles_read_a_qualified_legacy_id_as_resolve_qid_does() {
        let index = graph();
        let handles = Handles::new(&index, None);
        let ids = |found: Vec<Candidate>| -> Vec<String> {
            found.into_iter().map(|c| c.id.to_string()).collect()
        };
        assert_eq!(ids(handles.by_legacy_id("aux:task-1")), [AUX]);
        assert_eq!(ids(handles.by_legacy_id("root:task-1")), [ROOT]);
        assert_eq!(ids(handles.by_legacy_id("task-1")).len(), 2);
        assert!(handles.by_legacy_id("nope:task-1").is_empty());
        // Limited to one workspace, a qualifier for another names nothing.
        let in_root = Handles::new(&index, Some("root"));
        assert!(in_root.by_legacy_id("aux:task-1").is_empty());
        for (handle, ws) in [
            ("AUX:TASK-1", None),
            (" root:task-1 ", None),
            ("aux:task-1", Some("root")),
            ("task-1", Some("aux")),
        ] {
            assert_eq!(
                resolve_handle(&index, handle, ws),
                resolve_qid(&index, handle, ws),
                "{handle} in {ws:?}"
            );
        }
    }

    /// A workspace-qualified handle that names no node is final: it never
    /// matches a title that holds it. A title with a colon and a space still
    /// matches as a title.
    #[test]
    fn a_failed_qualified_handle_never_falls_through_to_a_title() {
        let index = graph();
        for handle in ["nope:task-1", "aux:task-2", "NOPE:TASK-1"] {
            assert_eq!(
                resolve_handle(&index, handle, None),
                Resolution::Missing(vec![]),
                "{handle}"
            );
            assert_eq!(
                resolve_id(&index, handle, None),
                Resolution::Missing(vec![])
            );
        }
        assert_eq!(
            resolve_handle(&index, "aux:task-1", None),
            Resolution::Ok(format!("aux:{AUX}"))
        );
        assert_eq!(
            resolve_handle(&index, "fix: something", None),
            Resolution::Ok(format!("root:{FIX}"))
        );
    }
}
