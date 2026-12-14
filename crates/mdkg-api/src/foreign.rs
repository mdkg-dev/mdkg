//! `refs --foreign`: the foreign references in a graph, and, with a map
//! of graph ids to repositories, whether each still names a node there.
//! A host runs it, not an agent's tool: it reads the repositories the
//! caller's map names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mdkg_format::{Code, Diagnostic, Uuid7};
use mdkg_graph::foreign::{self, Checked, ForeignRef};
use mdkg_graph::{ErrorKind, GraphError, index};
use schemars::JsonSchema;
use serde::Serialize;

use crate::Report;
use crate::shown::shown_path;

/// Largest map file read: a map is a short list of repositories.
const MAX_MAP_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Serialize, JsonSchema)]
pub struct RefsData {
    /// This graph's `graph_id`; absent for a format 0.6 graph, which has
    /// no refs into other graphs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph_id: Option<String>,
    /// Whether a map was given, so each ref and graph carries a `status`.
    pub checked: bool,
    /// Every graph ref into another graph, node by node.
    pub refs: Vec<ForeignRefRecord>,
    /// With a map: each graph the refs name, once.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub graphs: Vec<GraphRecord>,
    /// With a map: how many refs have each status.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub counts: BTreeMap<String, usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ForeignRefRecord {
    /// The id of the node holding the ref.
    pub node: String,
    /// The node's workspace, outside the root workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws: Option<String>,
    /// The node's file, relative to the repository root.
    pub path: String,
    /// The key holding the ref (`refs`, `context_refs`, `evidence_refs`,
    /// `scope_refs`, `active_node`, `last_active_node`), or `link` for a
    /// body link.
    pub key: String,
    /// The ref as written.
    pub value: String,
    /// The graph it names.
    pub graph_id: String,
    /// The node id it names there.
    pub target: String,
    /// The pin's 64 hex digits, when one is written (never verified).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// With a map: `ok`, `missing` (the mapped graph has no such node),
    /// `stale_type` (it has the node under another type), `map_mismatch`
    /// (the mapped repository isn't that graph, or can't be read) or
    /// `unmapped` (the map doesn't name the graph).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// With `stale_type`: the node's id in its graph now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub found: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GraphRecord {
    pub graph_id: String,
    /// The repository the map names; absent when it names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `ok` (read), `map_mismatch` or `unmapped`.
    pub status: String,
    /// How it was read: `ref` (at its graph ref) or `checkout`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<String>,
    /// With `map_mismatch`: why nothing was checked there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// How many listed refs name it.
    pub refs: usize,
}

/// Reads the caller's map: a JSON object of lowercase graph ids to
/// absolute repository paths.
fn read_map(path: &Path) -> Result<BTreeMap<Uuid7, PathBuf>, GraphError> {
    let bad = |message: String| {
        GraphError::usage(Code::UsageBadMap, message)
            .with_hint("pass a JSON object such as {\"<graph_id>\": \"/abs/path/to/repository\"}")
    };
    let shown = path.display();
    let len = std::fs::metadata(path)
        .map_err(|e| bad(format!("can't read the map {shown}: {e}")))?
        .len();
    if len > MAX_MAP_BYTES {
        return Err(bad(format!(
            "the map {shown} is over {MAX_MAP_BYTES} bytes"
        )));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| bad(format!("can't read the map {shown}: {e}")))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| bad(format!("the map {shown} isn't JSON: {e}")))?;
    let Some(object) = value.as_object() else {
        return Err(bad(format!("the map {shown} isn't a JSON object")));
    };
    let mut map = BTreeMap::new();
    for (key, value) in object {
        let id = Uuid7::parse(key)
            .ok()
            .filter(|id| id.to_string() == *key)
            .ok_or_else(|| bad(format!("map key {key:?} isn't a lowercase graph id")))?;
        let repo = value
            .as_str()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| {
                bad(format!(
                    "map value for {key} must be an absolute repository path"
                ))
            })?;
        map.insert(id, repo);
    }
    Ok(map)
}

fn record(index: &index::Index, r: &ForeignRef) -> ForeignRefRecord {
    let node = index.get(&r.qid);
    ForeignRefRecord {
        node: node.map_or_else(|| r.qid.clone(), |n| n.id.clone()),
        ws: node.filter(|n| n.ws != "root").map(|n| n.ws.clone()),
        path: node.map(|n| n.path.clone()).unwrap_or_default(),
        key: r.key.to_string(),
        value: r.value.clone(),
        graph_id: r.graph_id.to_string(),
        target: r.target.clone(),
        pin: r.pin.clone(),
        status: None,
        found: None,
    }
}

pub fn list(root: &Path, map: Option<&Path>) -> Result<Report<RefsData>, GraphError> {
    let map = map.map(read_map).transpose()?;
    // Read as a mapped graph is: in ref mode at the graph ref's tip, with
    // no cache refresh and no pending graph write replayed (R1).
    let (graph, _) = foreign::read_own(root)?;
    let found = foreign::foreign_refs(&graph);
    let mut refs: Vec<ForeignRefRecord> = found.iter().map(|r| record(&graph, r)).collect();
    let mut diagnostics: Vec<Diagnostic> = mdkg_graph::graph_checks::missing_scope_refs(&graph)
        .into_iter()
        .map(|missing| {
            Diagnostic::warning(
                Code::GoalScopeRefMissing,
                shown_path(&format!(
                    "{} scope_refs references missing node {}",
                    missing.node, missing.value
                )),
            )
            .at(&missing.path, None)
            .for_node(&missing.qid)
        })
        .collect();
    let mut data = RefsData {
        graph_id: graph.graph_id.map(|g| g.to_string()),
        checked: map.is_some(),
        refs: Vec::new(),
        graphs: Vec::new(),
        counts: BTreeMap::new(),
    };
    let Some(map) = map else {
        data.refs = refs;
        let mut report = Report::ok(data);
        report.diagnostics = diagnostics;
        return Ok(report);
    };
    // Each named graph once, in the order the refs first name it.
    let mut named: Vec<Uuid7> = Vec::new();
    for r in &found {
        if !named.contains(&r.graph_id) {
            named.push(r.graph_id);
        }
    }
    for id in named {
        let count = found.iter().filter(|r| r.graph_id == id).count();
        let mut g = GraphRecord {
            graph_id: id.to_string(),
            path: None,
            status: "unmapped".into(),
            read: None,
            reason: None,
            refs: count,
        };
        let other = match map.get(&id) {
            None => None,
            Some(repo) => {
                g.path = Some(repo.display().to_string());
                match foreign::read_graph(repo, id) {
                    Ok((other, mode)) => {
                        g.status = "ok".into();
                        g.read = Some(mode.as_str().into());
                        Some(other)
                    }
                    Err(reason) => {
                        g.status = "map_mismatch".into();
                        diagnostics.push(Diagnostic::error(
                            Code::RefsMapMismatch,
                            shown_path(&format!(
                                "the map names {} for graph {id}, but {reason}; its {count} ref(s) weren't checked",
                                repo.display()
                            )),
                        ));
                        g.reason = Some(reason);
                        None
                    }
                }
            }
        };
        for (r, rec) in found.iter().zip(refs.iter_mut()) {
            if r.graph_id != id {
                continue;
            }
            let status = match &other {
                Some(other) => match foreign::check(other, r) {
                    Checked::Ok => "ok",
                    Checked::Missing => {
                        diagnostics.push(
                            Diagnostic::error(
                                Code::RefsForeignMissing,
                                shown_path(&format!(
                                    "{} {} names {} in graph {id}, which has no such node",
                                    rec.node, rec.key, rec.target
                                )),
                            )
                            .at(&rec.path, None),
                        );
                        "missing"
                    }
                    Checked::StaleType(now) => {
                        diagnostics.push(
                            Diagnostic::error(
                                Code::RefsForeignStaleType,
                                shown_path(&format!(
                                    "{} {} names {} in graph {id}, which is now {now}",
                                    rec.node, rec.key, rec.target
                                )),
                            )
                            .at(&rec.path, None),
                        );
                        rec.found = Some(now);
                        "stale_type"
                    }
                },
                None => g.status.as_str(),
            };
            rec.status = Some(status.to_string());
            *data.counts.entry(status.to_string()).or_default() += 1;
        }
        data.graphs.push(g);
    }
    let failed = diagnostics
        .iter()
        .any(|d| d.severity == mdkg_format::Severity::Error);
    data.refs = refs;
    let mut report = Report::ok(data);
    report.diagnostics = diagnostics;
    if failed {
        report.failure = Some(ErrorKind::Validation);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_format::Severity;

    #[test]
    fn foreign_list_isolates_dangling_scope_ref_while_validate_stays_strict() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-api-foreign-scope-{}",
            mdkg_format::Uuid7::now()
        ));
        let graph_id = "0192f3a0-0000-7000-8000-0000000000d1";
        let other_id = "0192f3a0-0000-7000-8000-0000000000d2";
        let goal_id = "goal-0192f3a4-0000-7000-8000-0000000000d1";
        let task_id = "task-0192f3a4-0000-7000-8000-0000000000d2";
        let missing_id = "task-0192f3a4-0000-7000-8000-0000000000d9";
        let foreign_target = "task-0192f3a4-0000-7000-8000-0000000000e1";

        std::fs::create_dir_all(dir.join(".mdkg/work")).expect("mkdir");
        std::fs::write(
            dir.join(".mdkg/config.json"),
            serde_json::json!({
                "schema_version": 3,
                "format_version": "0.7",
                "graph_id": graph_id,
                "workspaces": {
                    "root": { "path": ".", "enabled": true, "mdkg_dir": ".mdkg" }
                }
            })
            .to_string(),
        )
        .expect("config");
        std::fs::write(
            dir.join(".mdkg/work/task.md"),
            format!(
                "---\nid: {task_id}\ntype: task\ntitle: Present task\nstatus: todo\n\
                 created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n"
            ),
        )
        .expect("task");
        std::fs::write(
            dir.join(".mdkg/work/goal.md"),
            format!(
                "---\nid: {goal_id}\ntype: goal\ntitle: Goal with dangling scope\nstatus: todo\n\
                 goal_state: active\ngoal_condition: done\n\
                 scope_refs: [{task_id}, {missing_id}, mdkg://{other_id}/{foreign_target}]\n\
                 created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n"
            ),
        )
        .expect("goal");
        crate::test_git::init(&dir, "main");

        let report = list(&dir, None).expect("foreign::list must not abort on dangling scope_ref");
        assert!(report.failure.is_none(), "{report:?}");
        let data = report.data.as_ref().expect("data");
        assert_eq!(data.graph_id.as_deref(), Some(graph_id));
        assert_eq!(data.refs.len(), 1);
        assert_eq!(data.refs[0].target, foreign_target);
        assert_eq!(report.diagnostics.len(), 1);
        assert_eq!(report.diagnostics[0].code, Code::GoalScopeRefMissing);
        assert_eq!(report.diagnostics[0].severity, Severity::Warning);
        assert!(report.diagnostics[0].message.contains(missing_id));
        assert!(report.diagnostics[0].message.contains("missing"));

        // Explicit mdkg_graph::validate stays strict.
        let config = mdkg_graph::config::load(&dir).expect("config");
        let receipt = mdkg_graph::validate::validate(&dir, &config).expect("validate runs");
        assert!(!receipt.ok());
        assert!(
            receipt
                .errors
                .iter()
                .any(|d| d.code == Code::GoalScopeRefMissing && d.severity == Severity::Error),
            "{:?}",
            receipt.errors
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
