//! A node body's requirements and their states in the entry ledger, as
//! the graph reads report them (`pack`, `req list`, `entry list`).

use std::borrow::Cow;
use std::cell::OnceCell;
use std::path::{Path, PathBuf};

use mdkg_coord_sqlite::entries::reads::{LedgerReads, ReqStates, RequirementStateReader};
use mdkg_coord_sqlite::ledger::NodeLink;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::IndexNode;
use mdkg_graph::requirements::{EarsShape, RelationKind, Requirement};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::entries::env::{requirement_reader, requirement_states_unknown};
use crate::leases::repo::Repo;
use crate::settled::{UNKNOWN, UNSETTLED};

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RelationOut {
    pub kind: Cow<'static, str>,
    pub node: String,
    pub requirement: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RequirementOut {
    pub id: String,
    pub relations: Vec<RelationOut>,
    pub statement: String,
    pub verify: Option<String>,
    /// One-based line within the node body.
    pub line: usize,
    pub retired: bool,
    pub ears: Option<Cow<'static, str>>,
    /// Null for a retired item or when the coordinator cannot be read.
    pub state: Option<String>,
}

fn shape(shape: EarsShape) -> &'static str {
    match shape {
        EarsShape::Ubiquitous => "ubiquitous",
        EarsShape::EventDriven => "event_driven",
        EarsShape::StateDriven => "state_driven",
        EarsShape::Unwanted => "unwanted",
        EarsShape::OptionalFeature => "optional_feature",
        EarsShape::Complex => "complex",
    }
}

pub use crate::entries::ledger::{RETIRED, UNVERIFIED, with_states};

/// Format parsed text without claiming that unavailable state is unverified.
pub fn format_requirements(
    requirements: Vec<Requirement>,
    states: Option<&ReqStates>,
) -> Vec<RequirementOut> {
    with_states(requirements, states)
        .into_iter()
        .map(|(r, state)| RequirementOut {
            id: r.id,
            relations: r
                .relations
                .into_iter()
                .map(|rel| RelationOut {
                    kind: Cow::Borrowed(match rel.kind {
                        RelationKind::Adds => "adds",
                        RelationKind::Changes => "changes",
                        RelationKind::Removes => "removes",
                    }),
                    node: rel.node,
                    requirement: rel.requirement,
                })
                .collect(),
            statement: r.statement,
            verify: r.verify,
            line: r.line,
            retired: r.retired,
            ears: r.ears.map(|s| Cow::Borrowed(shape(s))),
            state,
        })
        .collect()
}

/// The coordinator's requirement states, opened once for every node a
/// command reports, through the entry ledger's read-only reader (it never
/// creates or upgrades a store). An unavailable coordinator means state is
/// unknown, not that every requirement is unverified.
pub struct Ledger {
    repo: Option<Repo>,
    reader: Result<RequirementStateReader, Diagnostic>,
    settlements: OnceCell<Result<LedgerReads, Diagnostic>>,
}

impl std::fmt::Debug for Ledger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ledger")
            .field("repo", &self.repo.as_ref().map(|r| &r.top))
            .field("readable", &self.reader.is_ok())
            .finish()
    }
}

impl Ledger {
    /// The ledger of the graph at `root`, read with the git config files
    /// `config_files` names.
    pub fn open(root: &Path, config_files: Option<&[PathBuf]>) -> Self {
        match Repo::open(root, config_files, None) {
            Ok(repo) => Self::at(repo),
            Err(e) => Self {
                repo: None,
                reader: Err(requirement_states_unknown(&e)),
                settlements: OnceCell::new(),
            },
        }
    }

    /// The ledger of the repository `repo` places the graph in.
    pub fn at(repo: Repo) -> Self {
        Self {
            reader: requirement_reader(&repo),
            repo: Some(repo),
            settlements: OnceCell::new(),
        }
    }

    /// The ledger of the call's graph. A graph-ref graph's ledger keys
    /// its nodes as the checkout does.
    pub(crate) fn of_call(call: &crate::Call, root: &Path) -> Self {
        let place = match call.graph().map(|g| g.mode) {
            Ok(crate::kernel::Mode::Ref) => crate::view::ref_place(call).ok(),
            _ => None,
        };
        match place {
            Some(place) => Self::at(Repo {
                place,
                committed: std::cell::OnceCell::new(),
                mode: None,
                own_merge_driver: None,
            }),
            None => Self::open(root, None),
        }
    }

    pub(crate) fn view(
        &self,
        local: mdkg_graph::Index,
    ) -> Result<mdkg_graph::Index, mdkg_graph::GraphError> {
        match &self.repo {
            Some(repo) => crate::entries::env::requirement_view(repo, local),
            None => Ok(local),
        }
    }

    /// Keep the pack's search index local. Select the authoritative body
    /// for each included requirement before rendering text and states.
    pub(crate) fn pack_bodies(
        &self,
        nodes: &mut [IndexNode],
    ) -> Result<(), mdkg_graph::GraphError> {
        let Some(repo) = &self.repo else {
            return Ok(());
        };
        let Some(graph) = crate::entries::env::requirement_authority(repo)? else {
            return Ok(());
        };
        for node in nodes {
            if let Ok(id) = mdkg_format::NodeId::parse(&node.id)
                && let Some(current) = graph.by_uuid(id.uuid())
                && (current.body != node.body || current.status != node.status)
                && (current.body.contains("Requirements") || node.body.contains("Requirements"))
            {
                node.body.clone_from(&current.body);
                node.status.clone_from(&current.status);
                node.path.clone_from(&current.path);
            }
        }
        Ok(())
    }

    /// Each requirement id's state, or why it is unknown. A node without a
    /// 0.7 id has no ledger, so nothing is recorded for it. Entries are
    /// keyed by the node's folder as its lease key spells it.
    #[allow(clippy::result_large_err)]
    pub fn states(&self, node: &IndexNode) -> Result<ReqStates, Diagnostic> {
        let reader = self.reader.as_ref().map_err(Clone::clone)?;
        if NodeLink::of(&node.id).is_err() {
            return Ok(ReqStates::new());
        }
        let states = reader.states(&self.folder(node)?, &node.id)?;
        self.project(node, states)
    }

    /// Consult settlement evidence at most once per read, and only for
    /// done nodes that actually have legacy rows.
    #[allow(clippy::result_large_err)]
    fn project(&self, node: &IndexNode, mut states: ReqStates) -> Result<ReqStates, Diagnostic> {
        // Pack annotates done nodes by whole-file revision. Even a notes
        // edit can change that status while the receipt still proves the terms.
        if matches!(node.status.as_deref(), Some("done" | UNSETTLED | UNKNOWN))
            && states.values().any(|v| v.digest.is_none())
            && let Some(repo) = &self.repo
        {
            let reader = self.reader.as_ref().map_err(Clone::clone)?;
            let reads = self
                .settlements
                .get_or_init(|| reader.ledger_reads())
                .as_ref()
                .map_err(Clone::clone)?;
            for (id, settled) in crate::entries::ledger::settled_states(repo, node, reads) {
                if let Some(row) = states.get_mut(&id)
                    && row.digest.is_none()
                {
                    *row = settled;
                }
            }
        }
        Ok(states)
    }

    /// The node's folder as its lease key spells it.
    #[allow(clippy::result_large_err)]
    fn folder(&self, node: &IndexNode) -> Result<String, Diagnostic> {
        let repo = self
            .repo
            .as_ref()
            .ok_or_else(|| unknown_states("the repository can't be opened"))?;
        let leaf = repo.leaf(&node.path).map_err(|e| *e.diagnostic)?;
        let key = repo.node_key(&leaf, &node.qid);
        // A folder may hold `#`; an id never does.
        Ok(key
            .rsplit_once('#')
            .map_or(key.as_str(), |(f, _)| f)
            .to_string())
    }

    /// [`Self::states`] for many nodes from one store read.
    #[allow(clippy::result_large_err)]
    pub fn states_of(&self, nodes: &[&IndexNode]) -> Result<Vec<ReqStates>, Diagnostic> {
        let reader = self.reader.as_ref().map_err(Clone::clone)?;
        let mut all = reader.states_all()?;
        nodes
            .iter()
            .map(|node| {
                let Ok(link) = NodeLink::of(&node.id) else {
                    return Ok(ReqStates::new());
                };
                let key = (self.folder(node)?.to_lowercase(), link.uuid);
                self.project(node, all.remove(&key).unwrap_or_default())
            })
            .collect()
    }
}

/// The warning for requirement states the coordinator couldn't give.
pub fn unknown_states(why: impl std::fmt::Display) -> Diagnostic {
    Diagnostic::warning(
        Code::CoordStoreFailed,
        format!("requirement states are unknown: {why}"),
    )
}

/// `states` as a read-only command reports it: the reason becomes a
/// warning and the states unknown.
pub fn states_or_warn(
    ledger: &Ledger,
    node: &IndexNode,
    warnings: &mut Vec<Diagnostic>,
) -> Option<ReqStates> {
    match ledger.states(node) {
        Ok(states) => Some(states),
        Err(d) => {
            // The reader's own failure already says the states are unknown.
            let warning = if d.code == Code::CoordStoreFailed {
                Diagnostic::warning(d.code, d.message)
            } else {
                unknown_states(&d.message)
            };
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
            None
        }
    }
}

/// `req.list`'s request: the CLI's arguments.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// Node ids, qualified ids, unique prefixes or title fragments, as an
    /// array or as one text (a route's `{node}`). One gives that node's
    /// list; several give a list per node.
    #[serde(default, deserialize_with = "handles")]
    pub node: Vec<String>,
    /// Every node whose body has requirements, one list per node.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub all: bool,
}

/// Handles given as the CLI's words or as one text.
fn handles<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Given {
        One(String),
        Many(Vec<String>),
    }
    Ok(
        match <Option<Given> as serde::Deserialize>::deserialize(d)? {
            None => Vec::new(),
            Some(Given::One(s)) => vec![s],
            Some(Given::Many(v)) => v,
        },
    )
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListData {
    pub node: String,
    pub requirements: Vec<RequirementOut>,
}

/// What `req list` prints: one node's list (one node named), or a list
/// per node (several named, or `--all`).
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ListOutput {
    One(ListData),
    Many(ListManyData),
}

/// Each node's requirements, with every state read from the store at
/// once: in the order named, or with `--all` every node whose body has
/// requirements, by node id.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListManyData {
    pub nodes: Vec<ListData>,
}

/// The `req.list` operation on the call's graph: the requirements in the
/// nodes named (or every node's, with `all`) and their ledger states.
pub(crate) fn list(call: &crate::Call, req: &ListRequest) -> crate::Report<ListOutput> {
    list_report(call, req).unwrap_or_else(crate::op::failed)
}

fn list_report(
    call: &crate::Call,
    req: &ListRequest,
) -> Result<crate::Report<ListOutput>, mdkg_graph::GraphError> {
    use mdkg_graph::GraphError;
    use mdkg_graph::resolve::Resolution;
    use mdkg_index::resolve::{display_id, handle_error, resolve_handle, shadowed};
    // The CLI's own argument rules, for every interface.
    match (req.all, req.node.is_empty()) {
        (true, false) => {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "`all` lists every node, so it takes no node",
            ));
        }
        (false, true) => {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "name a node, or give `all`",
            ));
        }
        _ => {}
    }
    let root = call.files()?;
    let config = mdkg_graph::config::load(root)?;
    let ledger = Ledger::of_call(call, root);
    let graph = ledger.view(mdkg_graph::index::build(root, &config)?)?;
    let mut warnings: Vec<Diagnostic> = Vec::new();
    // The nodes named, in order and once each; or with `all`, every node
    // whose body has requirements.
    let mut qids: Vec<String> = Vec::new();
    for handle in &req.node {
        let resolved = resolve_handle(&graph, handle, None);
        warnings.extend(shadowed(&graph, handle, None, &resolved));
        let qid = match resolved {
            Resolution::Ok(qid) => qid,
            other => return Err(handle_error(&graph, "id", handle, &other, None)),
        };
        if !qids.contains(&qid) {
            qids.push(qid);
        }
    }
    let mut nodes: Vec<(&IndexNode, Vec<Requirement>)> = Vec::new();
    if req.all {
        for node in &graph.nodes {
            let parsed = mdkg_graph::requirements::parse(&node.body).requirements;
            if !parsed.is_empty() {
                nodes.push((node, parsed));
            }
        }
        nodes.sort_by(|(x, _), (y, _)| x.id.cmp(&y.id));
    } else {
        for qid in &qids {
            let node = graph.get(qid).ok_or_else(|| {
                GraphError::not_found(
                    Code::NodeNotFound,
                    "the resolved node is no longer in the graph",
                )
            })?;
            nodes.push((
                node,
                mdkg_graph::requirements::parse(&node.body).requirements,
            ));
        }
    }
    if !req.all && req.node.len() == 1 {
        let (node, parsed) = nodes.pop().expect("one node named");
        let states = states_or_warn(&ledger, node, &mut warnings);
        let mut report = crate::Report::ok(ListOutput::One(ListData {
            node: display_id(&graph, &node.qid),
            requirements: format_requirements(parsed, states.as_ref()),
        }));
        report.diagnostics = warnings;
        return Ok(report);
    }
    let refs: Vec<&IndexNode> = nodes.iter().map(|(n, _)| *n).collect();
    let states = match ledger.states_of(&refs) {
        Ok(s) => Some(s),
        Err(d) => {
            warnings.push(if d.code == Code::CoordStoreFailed {
                Diagnostic::warning(d.code, d.message)
            } else {
                unknown_states(&d.message)
            });
            None
        }
    };
    let lists = nodes
        .into_iter()
        .enumerate()
        .map(|(i, (node, parsed))| ListData {
            node: display_id(&graph, &node.qid),
            requirements: format_requirements(parsed, states.as_ref().map(|s| &s[i])),
        })
        .collect();
    let mut report = crate::Report::ok(ListOutput::Many(ListManyData { nodes: lists }));
    report.diagnostics = warnings;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_graph::requirements;

    #[test]
    fn unknown_unverified_and_retired_states_stay_distinct() {
        let text =
            "# Requirements\n- R1: The service shall respond.\n- R2 (retired): No longer used.\n";
        let parsed = requirements::parse(text).requirements;
        let unknown = format_requirements(parsed.clone(), None);
        assert_eq!(unknown[0].state, None);
        assert_eq!(unknown[1].state, None);
        assert!(unknown[1].retired);

        let mut states = ReqStates::new();
        let unverified = format_requirements(parsed.clone(), Some(&states));
        assert_eq!(unverified[0].state.as_deref(), Some("unverified"));
        assert_eq!(unverified[1].state, None);
        for r in &parsed {
            states.insert(
                r.id.clone(),
                mdkg_coord_sqlite::entries::reads::RecordedRequirement {
                    state: "met".into(),
                    digest: Some(r.digest()),
                },
            );
        }
        let met = format_requirements(parsed.clone(), Some(&states));
        assert_eq!(met[0].state.as_deref(), Some("met"));
        assert_eq!(met[1].state, None);
        states.get_mut("R1").expect("R1").digest = None;
        let legacy = format_requirements(parsed, Some(&states));
        assert_eq!(legacy[0].state.as_deref(), Some("unverified"));
    }
}
