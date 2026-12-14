//! The ledger's shared steps: an op object's secret check, a node's
//! ledger link, what an op changed, and the requirement rows `entry list`
//! and `req list` read from a node's body.

use std::collections::{HashMap, HashSet};

use mdkg_coord_sqlite::entries::reads::{LedgerReads, RecordedRequirement, ReqStates};
use mdkg_coord_sqlite::entries::{self, Applied, Entry, Kind, gate::Filter};
use mdkg_coord_sqlite::ledger::NodeLink;
use mdkg_format::Code;
use mdkg_graph::requirements::Requirement;
use mdkg_graph::{GraphError, IndexNode};
use serde_json::{Map, Value};

use super::records::{ChangedOut, UnverifiedOut};
use crate::credentials::looks_secret;
use crate::leases::repo::Repo;

/// The state a body requirement with no ledger entry reads as: an entry
/// is created by the requirement's first verdict.
pub const UNVERIFIED: &str = "unverified";

/// The state `entry list` gives a requirement the body marks retired.
pub const RETIRED: &str = "retired";

fn unjudged(r: &Requirement) -> String {
    let state = if r.retired { RETIRED } else { UNVERIFIED };
    state.into()
}

fn duplicate_active_ids(requirements: &[Requirement]) -> HashSet<String> {
    let mut seen = HashSet::new();
    requirements
        .iter()
        .filter(|r| !r.retired && !seen.insert(&r.id))
        .map(|r| r.id.clone())
        .collect()
}

/// Only a verdict for unique active terms supplies a state. Retired items
/// and nodes whose ledger was unavailable have no state.
pub fn with_states(
    requirements: Vec<Requirement>,
    states: Option<&ReqStates>,
) -> Vec<(Requirement, Option<String>)> {
    let duplicates = duplicate_active_ids(&requirements);
    requirements
        .into_iter()
        .map(|r| {
            let state = if r.retired {
                None
            } else {
                states.map(|s| {
                    s.get(&r.id)
                        .filter(|_| !duplicates.contains(&r.id))
                        .filter(|v| v.digest.as_ref() == Some(&r.digest()))
                        .map_or_else(|| UNVERIFIED.into(), |v| v.state.clone())
                })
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

/// Infer legacy terms only from the receipt's own revision. A later edit
/// to prose or another requirement leaves each unchanged verdict intact.
/// These bindings are for display only and are never given to a gate.
pub(crate) fn settled_states(repo: &Repo, node: &IndexNode, reads: &LedgerReads) -> ReqStates {
    let Ok(link) = NodeLink::of(&node.id) else {
        return ReqStates::new();
    };
    let Some(record) = reads.settles(&link.uuid).first() else {
        return ReqStates::new();
    };
    receipt_states(repo, node, record)
}

fn legacy_body(repo: &Repo, node: &IndexNode, record: &Value) -> Option<String> {
    use mdkg_coord_sqlite::entries::Env;

    let revision = record.get("revision")?.as_str()?;
    let matches = |bytes: &[u8]| {
        crate::settled::file_says_done(bytes) && super::settling::revision(bytes) == revision
    };
    let bytes = match repo.graph_file(&node.path) {
        Some(bytes) if matches(&bytes) => bytes,
        _ => {
            if repo.store_scope(&node.path).is_some() {
                return None;
            }
            let git = crate::git_env::GitEnv::new(&repo.top).ok()?;
            let path = format!("{}{}", repo.prefix, node.path);
            let entry = git.tree_entry(record["at"].as_str()?, &path).ok()??;
            let oid = entry.split('\t').next()?.split(' ').nth(2)?;
            let bytes = git.blob(oid).ok()?;
            if !matches(&bytes) {
                return None;
            }
            bytes
        }
    };
    let text = std::str::from_utf8(&bytes).ok()?;
    let bounds = mdkg_format::frontmatter::source_bounds(text, &node.path).ok()?;
    Some(text[bounds.body_start..].to_string())
}

pub(crate) fn receipt_states(repo: &Repo, node: &IndexNode, record: &Value) -> ReqStates {
    let Some(rows) = record["requirements"].as_array() else {
        return ReqStates::new();
    };
    let historical = if rows.iter().any(|r| r.get("requirement_digest").is_none()) {
        legacy_body(repo, node, record)
    } else {
        None
    };
    project_receipt(&node.body, rows, historical.as_deref())
}

fn project_receipt(body: &str, rows: &[Value], historical: Option<&str>) -> ReqStates {
    let mut states = ReqStates::new();
    let legacy = historical
        .map(super::gate::requirement_keys)
        .unwrap_or_default();
    for key in super::gate::requirement_keys(body) {
        if key.digest.is_empty() {
            continue;
        }
        let Some(row) = rows
            .iter()
            .find(|r| r["id"] == key.id && r.get("status").is_none())
        else {
            continue;
        };
        let matches = match row.get("requirement_digest") {
            Some(digest) => digest == key.digest.as_str(),
            None => legacy.contains(&key),
        };
        if matches && let Some(state) = row["state"].as_str() {
            states.insert(
                key.id,
                RecordedRequirement {
                    state: state.into(),
                    digest: Some(key.digest),
                },
            );
        }
    }
    states
}

/// Keep the audit history intact while showing the current body state.
fn project_requirement(
    e: &mut Entry,
    requirements: &[Requirement],
    duplicates: &HashSet<String>,
    settled: &ReqStates,
) {
    let Some(r) = requirements
        .iter()
        .filter(|r| r.id == e.id)
        .min_by_key(|r| r.retired)
    else {
        return;
    };
    let unique = !r.retired && !duplicates.contains(&r.id);
    if unique && e.requirement_digest() == Some(r.digest().as_str()) {
        return;
    }
    let historical = settled
        .get(&r.id)
        .filter(|_| unique && e.requirement_digest().is_none());
    if historical.is_some_and(|v| v.state == e.state) {
        return;
    }
    e.state = historical.map_or_else(|| unjudged(r), |v| v.state.clone());
    for key in ["verified", "attested", "review_receipt", "delegated"] {
        e.data.remove(key);
    }
}

pub(super) fn project_entries(
    repo: &Repo,
    store: &mdkg_coord_sqlite::Store,
    node: &IndexNode,
    requirements: &[Requirement],
    rows: &mut [Entry],
    evidence: &mut Option<LedgerReads>,
) -> Result<(), GraphError> {
    let legacy = |e: &Entry| e.kind == Kind::Req && e.requirement_digest().is_none();
    let settled = if node.status.as_deref() == Some("done") && rows.iter().any(legacy) {
        let reads = match evidence {
            Some(reads) => reads,
            None => evidence.insert(store.ledger_reads().map_err(super::entry_failure)?),
        };
        settled_states(repo, node, reads)
    } else {
        ReqStates::new()
    };
    let duplicates = duplicate_active_ids(requirements);
    for e in rows.iter_mut().filter(|e| e.kind == Kind::Req) {
        project_requirement(e, requirements, &duplicates, &settled);
    }
    Ok(())
}

/// Project recorded entries and add missing body rows from one ledger
/// read, before filtering by state. Named nodes remain even when empty.
pub(super) fn body_requirement_rows(
    repo: &Repo,
    store: Option<&mdkg_coord_sqlite::Store>,
    index: &mdkg_graph::index::Index,
    nodes: entries::gate::NodeSet<'_>,
    filter: &Filter,
    lists: &mut Vec<entries::gate::NodeEntries>,
) -> Result<(), GraphError> {
    use entries::gate::{NodeEntries, NodeSet};
    let mut evidence = None;
    let (NodeSet::Named(links) | NodeSet::Of(links)) = nodes;
    let bodies: HashMap<String, &IndexNode> = index
        .nodes
        .iter()
        .filter_map(|n| Some((NodeLink::of(&n.id).ok()?.uuid, n)))
        .collect();
    let mut positions: HashMap<_, _> = lists
        .iter()
        .enumerate()
        .map(|(i, n)| (n.node.uuid.clone(), i))
        .collect();
    for link in links {
        let Some(node) = bodies.get(&link.uuid) else {
            continue;
        };
        let parsed = mdkg_graph::requirements::parse(&node.body).requirements;
        if parsed.is_empty() {
            continue;
        }
        let pos = positions.entry(link.uuid.clone()).or_insert_with(|| {
            lists.push(NodeEntries {
                node: link.clone(),
                entries: Vec::new(),
                done_reason: None,
                input_required: Vec::new(),
                decisions_in_force: Vec::new(),
            });
            lists.len() - 1
        });
        let rows = &mut lists[*pos].entries;
        if let Some(store) = store {
            project_entries(repo, store, node, &parsed, rows, &mut evidence)?;
        }
        for r in &parsed {
            if rows.iter().any(|e| e.id == r.id)
                || r.retired
                    && parsed
                        .iter()
                        .any(|other| other.id == r.id && !other.retired)
            {
                continue;
            }
            let mut data = Map::new();
            data.insert("node".into(), link.id.clone().into());
            rows.push(Entry {
                node: link.clone(),
                title: r.id.clone(),
                state: unjudged(r),
                id: r.id.clone(),
                kind: Kind::Req,
                severity: None,
                slot: None,
                blocking: false,
                text: None,
                data,
                opened_ms: 0,
                updated_ms: 0,
            });
        }
    }
    for n in lists.iter_mut() {
        n.entries.retain(|e| filter.matches(e));
    }
    if matches!(nodes, NodeSet::Of(_)) {
        lists.retain(|n| !n.entries.is_empty() || n.done_reason.is_some());
        lists.sort_by(|a, b| a.node.id.cmp(&b.node.id));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn duplicate_ids_without_a_ledger_have_unknown_states() {
        let body = "# Requirements\n- R1: Save.\n- R1: Copy.\n- R2: Read.\n";
        let parsed = mdkg_graph::requirements::parse(body);
        let rows = with_states(parsed.requirements, None);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|(_, state)| state.is_none()));
    }

    #[test]
    fn duplicate_ids_never_match_receipts() {
        let old = "# Requirements\n- R1: Save.\n- R1: Read.\n";
        let new = "# Requirements\n- R1: Copy.\n- R1: Drop.\n";
        for row in [
            json!({"id": "R1", "state": "met"}),
            json!({"id": "R1", "state": "met", "requirement_digest": ""}),
        ] {
            assert!(project_receipt(new, &[row], Some(old)).is_empty());
        }
    }

    #[test]
    fn legacy_receipt() {
        let body = "# Requirements\n- R1: Save.\n- R2: Read.\n- R3: Close.\n";
        let rows = [
            json!({"id": "R1", "state": "met"}),
            json!({"id": "R2", "state": "waived"}),
            json!({"id": "R3", "state": "met", "requirement_digest": "different"}),
        ];
        let notes = format!("Notes.\n{body}\n# Notes\nMore.");
        let states = project_receipt(&notes, &rows, Some(body));
        assert!(project_receipt(&notes, &rows, None).is_empty());
        let edited = project_receipt(&notes.replace("Save", "Drop"), &rows, Some(body));
        assert!(!edited.contains_key("R1"));
        assert_eq!(edited["R2"].state, "waived");
        let parsed = mdkg_graph::requirements::parse(body);
        let projected = with_states(parsed.requirements, Some(&states));
        assert_eq!(projected[0].1.as_deref(), Some("met"));
        assert_eq!(projected[1].1.as_deref(), Some("waived"));
        assert_eq!(projected[2].1.as_deref(), Some(UNVERIFIED));
    }
}
