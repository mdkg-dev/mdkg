//! `validate --ready <goal>`: whether each open task in a goal's scope is
//! ready to pull. A task isn't when its file still holds template text or
//! lacks EARS requirements, Out of scope, Limits or Done when, or when its
//! latest reviewed head is already in the code base (`mdkg.mainRef`,
//! else `main`) with its gate passing there while it isn't done (landed,
//! not closed).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::graph_checks::goal_scope;
use mdkg_graph::{ErrorKind, GraphError, IndexNode, config, index, validate as v};
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ValidateData;
use crate::Call;
use crate::goals::{Holds, Purpose, withdrawn};
use crate::leases::repo::Repo;
use mdkg_format::program::BIN;

/// What `validate --ready` reports about the goal's scope.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReadyData {
    /// The goal's id.
    pub goal: String,
    /// Open tasks in the goal's scope (not done, archived or withdrawn),
    /// each checked.
    pub tasks: usize,
    /// Of those, the ones ready to pull.
    pub ready: usize,
    /// Tasks in the scope already done, not checked.
    pub done: usize,
    /// Each open task that isn't ready, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_ready: Vec<NotReady>,
}

/// An open scope task that isn't ready to pull.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct NotReady {
    /// The task's id.
    pub id: String,
    /// Its file, relative to the graph root.
    pub path: String,
    /// The codes of its problems, each once, in the order found; the
    /// diagnostics carry each in full.
    pub problems: Vec<String>,
    /// Its latest reviewed head, when that head is in the code base
    /// (`mdkg.mainRef`, else `main`) and its gate passes there
    /// (`goal.landed_not_closed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<String>,
}

/// The goal `goal`'s scope tasks, checked from the call's graph files.
pub(super) fn run(call: &Call, goal: &str) -> Result<Report<ValidateData>, GraphError> {
    let root = call.files()?;
    let config = config::load(root)?;
    let (index, graph_errors) = index::build_with_graph_diagnostics(root, &config)?;
    let mut notices = Vec::new();
    let goal = crate::goals::named_goal(&index, goal, &mut notices);
    let strict_graph_failure = !graph_errors.is_empty();
    // Missing refs in this goal are readiness findings too. Preserve the
    // first graph error for other invalid graphs and for failed goal lookups.
    if let Some(first) = graph_errors.first()
        && !goal.as_ref().is_ok_and(|goal| {
            graph_errors.iter().all(|d| {
                d.code == Code::GoalScopeRefMissing && d.node.as_deref() == Some(goal.qid.as_str())
            })
        })
    {
        return Err(GraphError::new(ErrorKind::Failure, first.clone()));
    }
    let goal = goal?;
    let scope = goal_scope(&index, &goal);
    let scoped: Vec<&IndexNode> = index
        .nodes
        .iter()
        .filter(|n| scope.qids.contains(&n.qid))
        .collect();
    let done = scoped
        .iter()
        .filter(|n| scope.actionable.contains(&n.qid) && n.status.as_deref() == Some("done"))
        .count();
    let open: Vec<&IndexNode> = scoped
        .into_iter()
        .filter(|n| !mdkg_index::graph::is_finished(n.status.as_deref()) && withdrawn(n).is_none())
        .collect();
    let open_tasks = open
        .iter()
        .filter(|n| scope.actionable.contains(&n.qid))
        .count();
    let mut diagnostics = graph_errors;
    if scope.actionable.is_empty() {
        diagnostics.push(
            Diagnostic::error(
                Code::GoalScopeEmpty,
                format!("goal {}'s scope holds no task", goal.id),
            )
            .with_hint(format!(
                "add tasks to its scope_refs (`{BIN} show {}` lists them)",
                goal.id
            )),
        );
    }
    if config.tolerant {
        diagnostics.extend(scope.missing_refs.iter().map(|reference| {
            Diagnostic::error(
                Code::GoalScopeRefMissing,
                format!(
                    "scope_refs references missing node {}",
                    crate::shown::shown_path(reference)
                ),
            )
            .at(&goal.path, None)
            .for_node(&goal.qid)
        }));
    }
    let landed = Landed::read(call, &open);
    diagnostics.extend(
        landed
            .holds
            .as_ref()
            .and_then(|h| h.unverified(Purpose::Display)),
    );
    let mut not_ready = Vec::new();
    for n in &open {
        let mut found = if n.node_type == "task" {
            body_problems(root, n)
        } else {
            Vec::new()
        };
        found.extend(blocked(&index, n));
        let head = landed.heads.get(&n.id).cloned();
        let mut problems: Vec<String> = Vec::new();
        for d in &found {
            let code = d.code.as_str().to_string();
            if !problems.contains(&code) {
                problems.push(code);
            }
        }
        diagnostics.extend(found);
        if let Some(head) = &head {
            problems.push(Code::GoalLandedNotClosed.as_str().to_string());
            diagnostics.push(
                Diagnostic::error(
                    Code::GoalLandedNotClosed,
                    format!(
                        "{}'s reviewed head {} is in the code base and its gate passes \
                         there, but the task isn't done",
                        n.id,
                        head.get(..12).unwrap_or(head)
                    ),
                )
                .at(&n.path, None)
                .with_hint(format!("close it with `{BIN} done {}`", n.id)),
            );
        }
        if !problems.is_empty() && scope.actionable.contains(&n.qid) {
            not_ready.push(NotReady {
                id: n.id.clone(),
                path: n.path.clone(),
                problems,
                landed: head,
            });
        }
    }
    let errors = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    let warnings = diagnostics.len() - errors;
    let mut report = Report::ok(ValidateData {
        checked: open.len(),
        errors,
        warnings,
        changed: None,
        legacy_tasks: None,
        baseline: None,
        ready: Some(ReadyData {
            goal: goal.id.clone(),
            tasks: open_tasks,
            ready: open_tasks - not_ready.len(),
            done,
            not_ready,
        }),
    });
    // The counted findings first, then the run's notices, as validate
    // orders them.
    report.diagnostics = diagnostics.into_iter().chain(notices).collect();
    if strict_graph_failure {
        report.failure = Some(ErrorKind::Failure);
    } else if errors > 0 {
        report.failure = Some(ErrorKind::Validation);
    }
    Ok(report)
}

fn blocked(index: &mdkg_graph::Index, node: &IndexNode) -> Option<Diagnostic> {
    let blockers = mdkg_index::graph::open_blockers(index, node);
    (!blockers.is_empty()).then(|| {
        Diagnostic::error(
            Code::GoalScopeBlocked,
            format!(
                "{} has unresolved prerequisites: {}",
                node.id,
                blockers.join(", ")
            ),
        )
        .at(&node.path, None)
        .for_node(&node.qid)
    })
}

/// The task file's authoring problems, read from the graph files so each
/// is reported at its file line.
fn body_problems(root: &std::path::Path, n: &IndexNode) -> Vec<Diagnostic> {
    match fs::read_to_string(root.join(&n.path)) {
        Ok(content) => v::task_ready_diagnostics(&content, &n.path),
        Err(e) => vec![
            Diagnostic::error(
                Code::IoReadFailed,
                format!("can't read the task's file: {e}"),
            )
            .at(&n.path, None),
        ],
    }
}

/// The scope's landed, not closed tasks: each open task's latest reviewed
/// head that the code base holds, with its gate passing there, by task
/// id. The code base is `mdkg.mainRef`, else `main` (in graph-ref mode
/// `mdkg.mainRef` alone, never the graph ref), its commit read once and
/// used for both the ancestry check and the gate's merge choice. The
/// ledger and every gate are read in one scoped read-only store read,
/// which never creates, upgrades or recovers the store, nor gives a cold
/// one WAL or SHM files. Outside a repository, with no code base or no
/// coordinator store, nothing has landed; a gate that can't be judged
/// doesn't pass.
struct Landed {
    heads: BTreeMap<String, String>,
    holds: Option<Holds>,
}

impl Landed {
    fn read(call: &Call, open: &[&IndexNode]) -> Self {
        let none = |holds| Self {
            heads: BTreeMap::new(),
            holds,
        };
        let Ok(repo) = Repo::of_call(call) else {
            return none(None);
        };
        if let Some(unopened) = Holds::unopened(&repo) {
            return none(Some(unopened));
        }
        let Some((common, tip)) = code_tip(&repo) else {
            return none(None);
        };
        let refuse = || {
            Err(GraphError::usage(
                Code::StoreReadOnly,
                "validate --ready reads only the store it holds",
            ))
        };
        let inputs = crate::entries::ops::inputs(call, &refuse);
        let read = call.with_read_only_store(|store| {
            let holds = Holds::of_store(store, Some((common.clone(), tip.clone())));
            let mut heads = BTreeMap::new();
            for n in open {
                let Some(head) = holds.landed_head(n) else {
                    continue;
                };
                let passes =
                    crate::entries::judge::landed_gate_passes(&repo, &inputs, n, head, &tip, store);
                if matches!(passes, Ok(true)) {
                    heads.insert(n.id.clone(), head.to_string());
                }
            }
            Ok((holds, heads))
        });
        match read {
            Ok(Some((holds, heads))) => Self {
                heads,
                holds: Some(holds),
            },
            Ok(None) => none(None),
            Err(e) => none(Some(Holds::didnt_open(&e))),
        }
    }
}

/// The common git directory and the code base's commit, read once: `None`
/// with no code base, or one that names no commit.
fn code_tip(repo: &Repo) -> Option<(PathBuf, String)> {
    let common = mdkg_git::common_dir(&repo.top).ok()?;
    let main = crate::git_env::code_base_ref(&repo.top).ok()??;
    let tip = mdkg_git::history::commit_of_full(&common, &main).ok()??;
    Some((common, tip?))
}
