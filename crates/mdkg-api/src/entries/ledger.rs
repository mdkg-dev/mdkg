//! The ledger's shared steps: an op object's secret check, a node's
//! ledger link, what an op changed, and the requirement rows `entry list`
//! and `req list` read from a node's body.

use std::collections::HashMap;

use mdkg_coord_sqlite::entries::{self, Applied, Entry, Kind, gate::Filter};
use mdkg_coord_sqlite::ledger::NodeLink;
use mdkg_format::Code;
use mdkg_graph::requirements::Requirement;
use mdkg_graph::{GraphError, IndexNode};
use serde_json::{Map, Value};

use super::entry_failure;
use super::records::{ChangedOut, UnverifiedOut};
use crate::credentials::looks_secret;

/// The state a body requirement with no ledger entry reads as: an entry
/// is created by the requirement's first verdict.
pub const UNVERIFIED: &str = "unverified";

/// The state `entry list` gives a requirement the body marks retired and
/// no verdict has recorded, so its rows always match the body.
pub const RETIRED: &str = "retired";

/// The node body's requirements, each with its ledger state: its entry's,
/// or [`UNVERIFIED`] while it has none. A retired requirement has no state,
/// and none has one when `states` (the ledger, by requirement id) can't be
/// read. `req list` and `entry list` both read requirements through this.
pub fn with_states(
    requirements: Vec<Requirement>,
    states: Option<&HashMap<String, String>>,
) -> Vec<(Requirement, Option<String>)> {
    requirements
        .into_iter()
        .map(|r| {
            let state = if r.retired {
                None
            } else {
                states.map(|s| s.get(&r.id).cloned().unwrap_or_else(|| UNVERIFIED.into()))
            };
            (r, state)
        })
        .collect()
}

/// Every title, text and evidence item in an op object, through the mail
/// secret filter: a URL can carry a token in its query.
pub fn check_secrets(obj: &Map<String, Value>) -> Result<(), GraphError> {
    let hit = obj
        .iter()
        .filter(|(k, _)| matches!(k.as_str(), "title" | "text" | "evidence" | "ruling"))
        .flat_map(|(_, v)| match v {
            Value::Array(items) => items.iter().collect(),
            v => vec![v],
        })
        .filter_map(Value::as_str)
        .any(looks_secret);
    if hit {
        return Err(GraphError::usage(
            Code::MsgSecretRefused,
            "an entry's title, text, evidence or ruling looks like it holds a credential; refused",
        )
        .with_hint("never put keys or tokens in entries; refer to where they're kept instead"));
    }
    Ok(())
}

pub fn node_link(node: &IndexNode) -> Result<NodeLink, GraphError> {
    NodeLink::of(&node.id).map_err(|_| {
        GraphError::usage(
            Code::NodeNotFound,
            "the ledger takes format 0.7 nodes (an id with a UUID)",
        )
    })
}

pub fn changed_out(a: &Applied) -> Vec<ChangedOut> {
    a.changed
        .iter()
        .map(|c| ChangedOut {
            entry: c.path(),
            op: c.op.clone(),
            from: c.from.clone(),
            to: c.to.clone(),
        })
        .collect()
}

/// The fixed findings of `node` (its id) a clean round's completion
/// didn't verify, as an op's result lists them.
pub fn unverified_out(node: &str, a: &Applied) -> Vec<UnverifiedOut> {
    a.unverified
        .iter()
        .map(|u| UnverifiedOut {
            entry: format!("{node}#{}", u.entry),
            code: u.code.clone(),
            reason: u.reason.clone(),
        })
        .collect()
}

/// A requirement's entry is created by its first verdict, so each body
/// requirement of a listed node with none yet is added as a row in a
/// recorded entry's shape, read as `req list` reads it
/// ([`with_states`]): `unverified`, or `retired` if the body
/// retires it. One more batch read of the nodes' requirement entries;
/// the bodies come from the index already built.
pub fn body_requirement_rows(
    store: &mdkg_coord_sqlite::Store,
    index: &mdkg_graph::index::Index,
    links: &[NodeLink],
    nodes: entries::gate::NodeSet<'_>,
    filter: &Filter,
    lists: &mut Vec<entries::gate::NodeEntries>,
) -> Result<(), GraphError> {
    body_requirement_rows_opt(Some(store), index, links, nodes, filter, lists)
}

pub(crate) fn body_requirement_rows_opt(
    store: Option<&mdkg_coord_sqlite::Store>,
    index: &mdkg_graph::index::Index,
    links: &[NodeLink],
    nodes: entries::gate::NodeSet<'_>,
    filter: &Filter,
    lists: &mut Vec<entries::gate::NodeEntries>,
) -> Result<(), GraphError> {
    let reqs = Filter {
        kind: Some(Kind::Req),
        ..Filter::default()
    };
    let entry_lists = match store {
        Some(store) => store.entry_lists(nodes, &reqs).map_err(entry_failure)?,
        None => Vec::new(),
    };
    let recorded: std::collections::HashMap<String, std::collections::HashMap<String, String>> =
        entry_lists
            .into_iter()
            .map(|n| {
                let states = n.entries.into_iter().map(|e| (e.id, e.state)).collect();
                (n.node.uuid, states)
            })
            .collect();
    let bodies: std::collections::HashMap<String, &str> = index
        .nodes
        .iter()
        .filter_map(|n| Some((NodeLink::of(&n.id).ok()?.uuid, n.body.as_str())))
        .collect();
    let none = std::collections::HashMap::new();
    let mut added = false;
    for link in links {
        let Some(body) = bodies.get(&link.uuid) else {
            continue;
        };
        let parsed = mdkg_graph::requirements::parse(body).requirements;
        if parsed.is_empty() {
            continue;
        }
        let have = recorded.get(&link.uuid).unwrap_or(&none);
        let rows: Vec<Entry> = with_states(parsed, Some(have))
            .into_iter()
            .filter(|(r, _)| !have.contains_key(&r.id))
            .map(|(r, state)| {
                // `req list` gives a retired requirement no state; here
                // it's a row.
                let state = state.unwrap_or_else(|| RETIRED.into());
                let mut data = Map::new();
                data.insert("node".into(), link.id.clone().into());
                Entry {
                    node: link.clone(),
                    title: r.id.clone(),
                    id: r.id,
                    kind: Kind::Req,
                    state,
                    severity: None,
                    slot: None,
                    blocking: false,
                    text: None,
                    data,
                    opened_ms: 0,
                    updated_ms: 0,
                }
            })
            .filter(|e| filter.matches(e))
            .collect();
        if rows.is_empty() {
            continue;
        }
        added = true;
        match lists.iter_mut().find(|n| n.node.uuid == link.uuid) {
            Some(n) => n.entries.extend(rows),
            None => lists.push(entries::gate::NodeEntries {
                node: link.clone(),
                entries: rows,
                done_reason: None,
                input_required: Vec::new(),
                decisions_in_force: Vec::new(),
            }),
        }
    }
    if added && matches!(nodes, entries::gate::NodeSet::Of(_)) {
        lists.sort_by(|a, b| a.node.id.cmp(&b.node.id));
    }
    Ok(())
}
