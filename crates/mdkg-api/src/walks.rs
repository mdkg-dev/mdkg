//! The graph's walks as operations: a node's refs and backrefs
//! (`graph.refs`, `graph.backrefs`), the ready set (`graph.ready`) and the
//! critical path to a goal (`graph.critical_path`), on the call's graph
//! files with its coordination view.

use mdkg_format::{Code, Diagnostic};
use mdkg_graph::resolve::Resolution;
use mdkg_graph::{GraphError, Index, IndexNode, config, index};
use mdkg_index::graph as walk;
use mdkg_index::resolve::{handle_error, resolve_handle, shadowed};
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::goals::{self, Holds, PassedOver, Purpose};
use crate::leases::inputs::Inputs;
use crate::records::{self, NodeRecord};
use crate::view::{self, View};
use crate::{Call, GraphRef};

/// One edge from the node asked about.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct EdgeRecord {
    pub kind: String,
    /// The other node's id, as agents write it (`ws:id` outside the root
    /// workspace).
    pub id: String,
    /// Absent for a node outside this graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub node_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub exists: bool,
    /// The revision a ref pins (the 64 hex digits after `@sha256:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
}

/// `graph refs` and `graph backrefs`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct EdgesData {
    /// The node asked about.
    #[schemars(with = "NodeRecord")]
    pub node: Value,
    /// Its edges, out (refs) or in (backrefs).
    pub edges: Vec<EdgeRecord>,
}

/// `graph refs` and `graph backrefs`' request: the CLI's arguments, by
/// their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EdgesRequest {
    /// A full id, a unique id prefix or a title fragment.
    pub node: String,
    /// Workspace hint.
    #[serde(default)]
    pub ws: Option<String>,
}

/// `graph ready`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReadyData {
    /// The ready set, in the order `next` picks, up to --limit.
    #[schemars(with = "Vec<NodeRecord>")]
    pub nodes: Vec<Value>,
    /// Every ready item, before --limit.
    pub count: usize,
    /// Items ready but for a lease or a review that holds them, which
    /// aren't offered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passed_over: Vec<PassedOver>,
}

/// `graph ready`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadyRequest {
    /// At most this many (default: all).
    #[serde(default, deserialize_with = "crate::op::signed")]
    #[schemars(with = "Option<i64>")]
    pub limit: Option<i64>,
}

/// `graph critical-path`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CriticalPathData {
    /// The goal.
    #[schemars(with = "NodeRecord")]
    pub goal: Value,
    /// The longest chain of unfinished work, first to last.
    #[schemars(with = "Vec<NodeRecord>")]
    pub nodes: Vec<Value>,
    /// Unfinished work items in the goal's scope.
    pub remaining: usize,
    /// Work items in a blocking cycle; empty when there's none.
    pub cycle: Vec<String>,
    /// The path's items a lease or a review holds, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<PassedOver>,
}

/// `graph critical-path`'s request: the CLI's arguments.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CriticalPathRequest {
    /// The goal (default: the active goal).
    #[serde(default)]
    pub goal: Option<String>,
}

const CARD_FIELDS: &[&str] = &[
    "id",
    "legacy_id",
    "type",
    "title",
    "status",
    "priority",
    "path",
];

fn card_fields() -> Vec<String> {
    CARD_FIELDS.iter().map(|f| f.to_string()).collect()
}

/// A handle's node, with a note in `notes` when a legacy id shadowed a
/// prefix.
fn resolve<'a>(
    graph: &'a Index,
    handle: &str,
    ws: Option<&str>,
    label: &str,
    notes: &mut Vec<Diagnostic>,
) -> Result<&'a IndexNode, GraphError> {
    let resolved = resolve_handle(graph, handle, ws);
    notes.extend(shadowed(graph, handle, ws, &resolved));
    match resolved {
        Resolution::Ok(qid) => graph
            .get(&qid)
            .ok_or_else(|| GraphError::not_found(Code::NodeNotFound, format!("{label} not found"))),
        other => Err(handle_error(graph, label, handle, &other, ws)),
    }
}

fn edge_records(graph: &Index, edges: Vec<walk::Edge>) -> Vec<EdgeRecord> {
    edges
        .into_iter()
        .map(|e| {
            let node = graph.get(&e.qid);
            EdgeRecord {
                title: node.map(|n| n.title.clone()),
                node_type: node.map(|n| n.node_type.clone()),
                status: node.and_then(|n| n.status.clone()),
                kind: e.kind,
                id: records::display_ref(&e.qid),
                exists: e.exists,
                pin: e.pin,
            }
        })
        .collect()
}

/// The graph with its coordination view, for one query.
struct Loaded {
    config: config::Config,
    graph: Index,
    view: Option<View>,
    warnings: Vec<Diagnostic>,
}

fn load(call: &Call) -> Result<Loaded, GraphError> {
    let root = call.files()?;
    let config = config::load(root)?;
    let mut graph = index::build(root, &config)?;
    let mut notices = Vec::new();
    let opened = view::open(call, &mut notices);
    let (view, mut warnings) = view::effective_or_warn(opened, &mut graph.nodes);
    warnings.extend(notices);
    Ok(Loaded {
        config,
        graph,
        view,
        warnings,
    })
}

/// The report of `run`, or its failure.
fn report<T>(run: Result<Report<T>, GraphError>) -> Report<T> {
    run.unwrap_or_else(crate::op::failed)
}

/// `graph.refs`: the nodes a node points at.
pub(crate) fn refs(call: &Call, req: &EdgesRequest) -> Report<EdgesData> {
    report(edges(call, req, true))
}

/// `graph.backrefs`: the nodes that point at a node.
pub(crate) fn backrefs(call: &Call, req: &EdgesRequest) -> Report<EdgesData> {
    report(edges(call, req, false))
}

fn edges(call: &Call, req: &EdgesRequest, out: bool) -> Result<Report<EdgesData>, GraphError> {
    let mut l = load(call)?;
    let ws = records::workspace_filter(req.ws.as_deref())?;
    records::check_workspace(&l.config, ws.as_deref())?;
    let n = resolve(&l.graph, &req.node, ws.as_deref(), "id", &mut l.warnings)?;
    let edges = if out {
        walk::refs(&l.graph, &n.qid)
    } else {
        walk::backrefs(&l.graph, &n.qid)
    };
    let node = records::records(l.view.as_ref(), &[n], &card_fields())
        .pop()
        .unwrap_or_default();
    Ok(with(
        EdgesData {
            node,
            edges: edge_records(&l.graph, edges),
        },
        l.warnings,
    ))
}

/// What holds items back, and the actor it's judged for: outside a git
/// repository, no ledger and the caller's own name. These reads only show
/// work, so an unreadable ledger is warned about in `notices` and the
/// items are shown, unverified.
fn holds(call: &Call, notices: &mut Vec<Diagnostic>) -> Result<(Holds, String), GraphError> {
    let lease = Inputs::of(call)?;
    let Ok(repo) = lease.repo(call.root()) else {
        let actor = lease.actor.clone().unwrap_or_else(|| "agent".into());
        return Ok((Holds::absent(), actor));
    };
    let actor = repo.actor(lease.actor.clone());
    let holds = Holds::read(&repo, || crate::goals::holds_store(call, notices));
    notices.extend(holds.unverified(Purpose::Display));
    Ok((holds, actor))
}

/// `graph.ready`: the work items ready to start, in the order `next`
/// picks, and those a lease or a review holds, passed over.
pub(crate) fn ready(call: &Call, req: &ReadyRequest) -> Report<ReadyData> {
    report(ready_report(call, req))
}

fn ready_report(call: &Call, req: &ReadyRequest) -> Result<Report<ReadyData>, GraphError> {
    let limit = match req.limit {
        None => usize::MAX,
        Some(n) if n >= 1 => usize::try_from(n).unwrap_or(usize::MAX),
        Some(_) => {
            return Err(GraphError::usage(
                Code::UsageBadLimit,
                "--limit must be a positive integer",
            )
            .with_hint("pass 1 or more, or leave it out for every ready item"));
        }
    };
    let mut l = load(call)?;
    // Every status `next` offers, and those the coordinator sets while
    // someone is on an item, so a held item is reported whatever its
    // status; one nothing holds is ready only in a ready status.
    let mut statuses = l.config.next_status_preference.clone();
    for s in goals::COORDINATED {
        if !statuses.iter().any(|p| p == s) {
            statuses.push((*s).to_string());
        }
    }
    let ready = walk::ready_set(
        &l.graph,
        goals::NEXT_TYPES,
        &statuses,
        l.config.priority_max,
    );
    // An item a lease or a review holds is reported, not offered. A
    // withdrawn one (archived, folded, superseded) isn't ready at all, and
    // isn't listed: a graph holds hundreds after a bulk archive, and `goal
    // next` names the reopen command for those in a goal's scope.
    let (holds, actor) = holds(call, &mut l.warnings)?;
    let mut passed_over = Vec::new();
    let ready: Vec<&IndexNode> = ready
        .into_iter()
        .filter(|n| goals::withdrawn(n).is_none())
        .filter(
            |n| match holds.hold(n, l.view.as_ref(), &actor, Purpose::Display) {
                None => !n
                    .status
                    .as_deref()
                    .is_some_and(|s| goals::COORDINATED.contains(&s)),
                Some(hold) => {
                    passed_over.push(PassedOver::of(n, hold));
                    false
                }
            },
        )
        .collect();
    let count = ready.len();
    let shown: Vec<&IndexNode> = ready.into_iter().take(limit).collect();
    Ok(with(
        ReadyData {
            nodes: records::records(l.view.as_ref(), &shown, &card_fields()),
            count,
            passed_over,
        },
        l.warnings,
    ))
}

/// The active goal, when exactly one is active.
fn active_goal(graph: &Index) -> Result<&IndexNode, GraphError> {
    match goals::active_goals(graph).as_slice() {
        [one] => Ok(one),
        [] => Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "no goal is active; name one",
        )),
        many => Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "several goals are active; name one",
        )
        .with_hint(
            // Bare ids in a format 0.7 graph, where they're unique.
            many.iter()
                .map(|g| mdkg_index::resolve::display_id(graph, &g.qid))
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}

/// `graph.critical_path`: the longest chain of unfinished work a goal
/// waits on, and which of its items a lease or a review holds.
pub(crate) fn critical_path(call: &Call, req: &CriticalPathRequest) -> Report<CriticalPathData> {
    report(critical_path_report(call, req))
}

fn critical_path_report(
    call: &Call,
    req: &CriticalPathRequest,
) -> Result<Report<CriticalPathData>, GraphError> {
    let mut l = load(call)?;
    let g = match &req.goal {
        Some(h) => resolve(&l.graph, h, None, "goal", &mut l.warnings)?,
        None => active_goal(&l.graph)?,
    };
    // The handle was typed, so the error doesn't echo it as a node name.
    if g.node_type != "goal" {
        return Err(GraphError::usage(
            Code::GoalNotGoal,
            format!("that node is a {}, not a goal", g.node_type),
        )
        .with_hint(format!(
            "`{} list --type goal` lists the goals",
            mdkg_format::program::BIN
        )));
    }
    let cp = walk::critical_path(&l.graph, g);
    let path: Vec<&IndexNode> = cp.path.iter().filter_map(|q| l.graph.get(q)).collect();
    let fields = card_fields();
    let (holds, actor) = holds(call, &mut l.warnings)?;
    let held = path
        .iter()
        .filter_map(|n| {
            holds
                .hold(n, l.view.as_ref(), &actor, Purpose::Display)
                .map(|hold| PassedOver::of(n, hold))
        })
        .collect();
    Ok(with(
        CriticalPathData {
            goal: records::records(l.view.as_ref(), &[g], &fields)
                .pop()
                .unwrap_or_default(),
            nodes: records::records(l.view.as_ref(), &path, &fields),
            remaining: cp.remaining,
            cycle: cp.cycle,
            held,
        },
        l.warnings,
    ))
}

/// `data`'s report, with `warnings`.
fn with<T>(data: T, warnings: Vec<Diagnostic>) -> Report<T> {
    Report {
        diagnostics: warnings,
        ..Report::ok(data)
    }
}
