//! Resolving a user-supplied id or qid to one node, as 0.6.0 does.

use mdkg_format::ids;

use crate::index::{Index, IndexNode, RefTarget};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Ok(String),
    Missing(Vec<String>),
    Ambiguous(Vec<String>),
}

/// Resolves `value` (an id, `ws:id` qid, or identity ref) against the index.
///
/// In a format 0.7 graph a full id or a ref to this graph's node resolves by
/// UUID (a stale type too), and an exact `legacy_id` resolves to its node:
/// unqualified, or qualified with one of the graph's workspaces
/// (`aux:task-1`), which names that workspace's node ([`LegacyHandle`]).
/// Prefixes and titles go through mdkg-format's handle resolution
/// (`mdkg_format::handle`).
pub fn resolve_qid(index: &Index, value: &str, ws_hint: Option<&str>) -> Resolution {
    let value = mdkg_format::js::trim(value);
    // A full id names the node with its UUID or nothing: it never falls
    // through to a legacy_id that happens to look the same.
    match index.target(value) {
        RefTarget::Local { node, .. } => return Resolution::Ok(node.qid.clone()),
        RefTarget::Missing | RefTarget::Foreign => return Resolution::Missing(Vec::new()),
        RefTarget::NotARef => {}
    }
    let resolved = resolve_legacy(index, value, ws_hint);
    if !matches!(resolved, Resolution::Missing(_)) {
        return resolved;
    }
    let Some(legacy) = LegacyHandle::parse(index, value, ws_hint) else {
        return resolved;
    };
    let mut matches: Vec<String> = index
        .nodes
        .iter()
        .filter(|n| legacy.names(n))
        .map(|n| n.qid.clone())
        .collect();
    matches.sort();
    match matches.len() {
        0 => resolved,
        1 => Resolution::Ok(matches.remove(0)),
        _ => Resolution::Ambiguous(matches),
    }
}

/// A handle written as `<workspace>:<legacy id>`, trimmed and lowercased
/// (`lower`): its two halves, when both are valid (an alias and a portable
/// id), whether or not the graph has that workspace. Such a handle names a
/// node by its legacy id or nothing: never a title (format 0.7, section 6).
pub fn qualified_legacy(lower: &str) -> Option<(&str, &str)> {
    let (ws, id) = lower.split_once(':')?;
    (ids::is_workspace_alias(ws) && ids::is_portable_id(id)).then_some((ws, id))
}

/// The legacy id a handle names a node by, read alike by [`resolve_qid`]
/// and mdkg-index's handles: trimmed, case ignored, unqualified (in
/// `ws_hint`'s workspace, when given) or qualified with one of the graph's
/// workspaces (`aux:task-1`), which names that workspace's node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyHandle {
    ws: Option<String>,
    id: String,
}

impl LegacyHandle {
    /// `None` for a handle that can name no node by legacy id: one
    /// qualified with a workspace the graph doesn't have, or another than
    /// `ws_hint`.
    pub fn parse(index: &Index, handle: &str, ws_hint: Option<&str>) -> Option<Self> {
        let lower = mdkg_format::js::trim(handle).to_lowercase();
        let (ws, id) = match qualified_legacy(&lower) {
            Some((ws, id)) => {
                let known = index.workspaces.iter().any(|w| w == ws);
                if !known || ws_hint.is_some_and(|h| h != ws) {
                    return None;
                }
                (Some(ws.to_string()), id.to_string())
            }
            None => (ws_hint.map(str::to_string), lower),
        };
        Some(LegacyHandle { ws, id })
    }

    /// Whether `node` is the one it names (one of several, for an
    /// unqualified id two workspaces share).
    pub fn names(&self, node: &IndexNode) -> bool {
        self.ws.as_deref().is_none_or(|w| node.ws == w)
            && node
                .legacy_id
                .as_deref()
                .is_some_and(|l| l.to_lowercase() == self.id)
    }
}

/// 0.6.0's resolution: ids, qids and identity refs.
fn resolve_legacy(index: &Index, value: &str, ws_hint: Option<&str>) -> Resolution {
    if ids::parse_identity_ref(value).is_some() {
        let mut matches: Vec<String> = index
            .nodes
            .iter()
            .filter(|n| {
                n.identity
                    .as_ref()
                    .is_some_and(|i| format!("mdkg://{}/{}", i.graph_id, i.node_id) == value)
                    && ws_hint.is_none_or(|ws| n.ws == ws)
            })
            .map(|n| n.qid.clone())
            .collect();
        matches.sort();
        return match matches.len() {
            1 => Resolution::Ok(matches.remove(0)),
            0 => Resolution::Missing(matches),
            _ => Resolution::Ambiguous(matches),
        };
    }
    if ids::has_mdkg_scheme(value) {
        return Resolution::Missing(Vec::new());
    }
    let normalized = value.to_lowercase();
    if normalized.contains(':') {
        return if index.contains(&normalized) {
            Resolution::Ok(normalized)
        } else {
            Resolution::Missing(Vec::new())
        };
    }
    let mut matches: Vec<String> = index
        .nodes
        .iter()
        .filter(|n| n.id == normalized)
        .map(|n| n.qid.clone())
        .collect();
    matches.sort();
    if let Some(ws) = ws_hint {
        let mut in_ws: Vec<String> = matches
            .iter()
            .filter(|q| index.get(q).is_some_and(|n| n.ws == ws))
            .cloned()
            .collect();
        return match in_ws.len() {
            1 => Resolution::Ok(in_ws.remove(0)),
            0 => Resolution::Missing(matches),
            _ => Resolution::Ambiguous(in_ws),
        };
    }
    match matches.len() {
        1 => Resolution::Ok(matches.remove(0)),
        0 => Resolution::Missing(Vec::new()),
        _ => Resolution::Ambiguous(matches),
    }
}

/// An unresolved value as an error: `node.not_found` or `node.ambiguous`,
/// with [`resolve_hint`].
pub fn resolve_error(
    label: &str,
    value: &str,
    result: &Resolution,
    ws_hint: Option<&str>,
) -> crate::GraphError {
    let message = format_resolve_error(label, value, result, ws_hint);
    let error = match result {
        // Ambiguity uses exit 7, distinct from a node that isn't there.
        Resolution::Ambiguous(_) => crate::GraphError::ambiguous(message),
        _ => crate::GraphError::not_found(mdkg_format::Code::NodeNotFound, message),
    };
    error.with_hint(resolve_hint(result))
}

/// The error text for an unresolved value. What was typed is never quoted,
/// even for 0.6.0 aliases, because it may be a secret. The stable diagnostic
/// code is the contract, and the hint says what matched.
pub fn format_resolve_error(
    label: &str,
    _value: &str,
    result: &Resolution,
    ws_hint: Option<&str>,
) -> String {
    match result {
        Resolution::Missing(_) if ws_hint.is_some() => {
            "no node matches that handle in that workspace".to_string()
        }
        Resolution::Missing(_) => "no node matches that handle".to_string(),
        Resolution::Ambiguous(candidates) => {
            format!("that handle names {} nodes", candidates.len())
        }
        Resolution::Ok(qid) => format!("{label} resolved: {qid}"),
    }
}

/// What to do about an unresolved value: the near misses, the matches, or
/// how to find the node.
pub fn resolve_hint(result: &Resolution) -> String {
    match result {
        Resolution::Missing(candidates) if !candidates.is_empty() => {
            format!("did you mean {}?", candidates.join(", "))
        }
        Resolution::Ambiguous(candidates) => format!(
            "matches: {}; give more of the id, or the full id",
            candidates.join(", ")
        ),
        _ => "`search <words>` or `list` finds it; a handle is a full id, a unique id prefix or a \
              title fragment"
            .to_string(),
    }
}

#[cfg(test)]
mod quoting {
    use super::*;

    /// Nothing typed reaches the message or the hint, including secrets
    /// and hidden characters.
    #[test]
    fn a_refusal_quotes_nothing_typed() {
        for result in [
            Resolution::Missing(Vec::new()),
            Resolution::Missing(vec!["task-1".into()]),
            Resolution::Ambiguous(vec!["task-1".into(), "task-2".into()]),
        ] {
            for ws in [None, Some("aux")] {
                let message = format_resolve_error("id", "a\n[NOTE]\u{202e}b", &result, ws);
                assert!(!message.contains("[NOTE]"), "{message}");
                assert!(!resolve_hint(&result).contains("[NOTE]"));
            }
        }
        assert_eq!(
            format_resolve_error("id", "x", &Resolution::Missing(Vec::new()), None),
            "no node matches that handle"
        );
        assert_eq!(
            format_resolve_error(
                "id",
                "x",
                &Resolution::Ambiguous(vec!["a".into(), "b".into()]),
                None
            ),
            "that handle names 2 nodes"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "task-01930000-0000-7000-8000-000000000001";
    const AUX: &str = "task-01930000-0000-7000-8000-000000000002";

    /// A migrated node: `id` with the legacy id `task-1`, in `ws`.
    fn migrated(id: &str, ws: &str, title: &str) -> IndexNode {
        IndexNode {
            id: id.into(),
            legacy_id: Some("task-1".into()),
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

    /// `root` and `aux` each hold a node migrated from their own `task-1`.
    pub(crate) fn two_workspaces() -> Index {
        Index::assemble(
            vec![
                migrated(ROOT, "root", "Root task"),
                migrated(AUX, "aux", "nope:task-1"),
            ],
            vec!["root".into(), "aux".into()],
        )
    }

    #[test]
    fn a_qualified_legacy_id_names_its_workspace_s_node_trimmed_in_any_case() {
        let index = two_workspaces();
        let ok = |qid: &str| Resolution::Ok(qid.to_string());
        let (root, aux) = (format!("root:{ROOT}"), format!("aux:{AUX}"));
        for (handle, hint, want) in [
            ("aux:task-1", None, ok(&aux)),
            (" ROOT:TASK-1 ", None, ok(&root)),
            ("Aux:Task-1", Some("aux"), ok(&aux)),
            ("task-1", Some("aux"), ok(&aux)),
            (
                "task-1",
                None,
                Resolution::Ambiguous(vec![aux.clone(), root.clone()]),
            ),
            // A workspace the graph lacks, an id it lacks there, or another
            // workspace than the hint's: nothing.
            ("nope:task-1", None, Resolution::Missing(vec![])),
            ("aux:task-2", None, Resolution::Missing(vec![])),
            ("aux:task-1", Some("root"), Resolution::Missing(vec![])),
        ] {
            assert_eq!(
                resolve_qid(&index, handle, hint),
                want,
                "{handle} in {hint:?}"
            );
        }
    }

    #[test]
    fn only_an_alias_and_a_portable_id_make_a_qualified_legacy_id() {
        assert_eq!(qualified_legacy("aux:task-1"), Some(("aux", "task-1")));
        assert_eq!(
            qualified_legacy("nope:work.fixture"),
            Some(("nope", "work.fixture"))
        );
        for not in [
            "task-1",
            "fix: something",
            "fix:",
            ":task-1",
            "a:b:c",
            "mdkg://0192f3a0-0000-7000-8000-000000000000/x",
            "https://example.invalid/x",
            "9ws:task-1",
        ] {
            assert_eq!(qualified_legacy(not), None, "{not}");
        }
        let index = two_workspaces();
        let handle = LegacyHandle::parse(&index, "AUX:TASK-1", None).expect("parsed");
        assert!(handle.names(&index.nodes[1]) && !handle.names(&index.nodes[0]));
        assert_eq!(LegacyHandle::parse(&index, "nope:task-1", None), None);
    }
}
