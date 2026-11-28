//! Temporary node state: the existing guarded coordinator transaction.
use super::repo::require_writable;
use super::{model::refusal, repo::Repo};
use crate::store::store_error;
use crate::{GraphRef, Report};
use mdkg_coord::{Command, Scope};
use mdkg_coord_sqlite::{Store, StoreError};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::resolve::{Resolution, resolve_qid};
use mdkg_graph::{ErrorKind, GraphError, Index, IndexNode, config, index};
use mdkg_index::resolve::{describe, resolve_noted};
use schemars::JsonSchema;
use serde::Serialize;

/// Temporary states recorded in the coordinator, never lasting frontmatter states.
pub const TEMPORARY: &[&str] = &["review", "blocked"];

#[derive(Debug, serde::Deserialize, Serialize, JsonSchema)]
pub struct UpdateData {
    /// The node's id; for `--clear` on a state whose node isn't in this
    /// worktree, the file path it was recorded at.
    pub node: String,
    /// The effective status after the update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRequest {
    pub target: String,
    pub status: Option<String>,
    #[serde(default)]
    pub clear: bool,
}

/// Set or clear temporary state through the same guarded transaction.
pub(crate) fn update(call: &crate::Call, req: &UpdateRequest) -> crate::Report<UpdateData> {
    let inputs = match super::inputs::Inputs::of(call) {
        Ok(inputs) => inputs,
        Err(error) => return crate::op::failed(error),
    };
    let mut notices = Vec::new();
    let result = (|| -> Result<crate::Report<UpdateData>, GraphError> {
        let repo = inputs.repo(call.root())?;
        require_writable(&repo.top, repo.mode.is_some())?;
        let target = req.target.as_str();
        let clear = req.clear;
        let wanted = req.status.as_deref().map(str::to_lowercase);
        let set = match (wanted.as_deref(), clear) {
            (_, true) => None,
            (Some(s), false) if TEMPORARY.contains(&s) => Some(s.to_string()),
            (Some("progress"), false) => {
                return Err(GraphError::usage(
                    Code::UsageBadStatus,
                    "progress comes from holding a lease",
                )
                .with_hint(format!("run `{BIN} claim <id>`")));
            }
            // Don't echo typed text, which may contain secrets.
            (Some(_), false) => {
                return Err(GraphError::usage(
                    Code::UsageBadStatus,
                    "that isn't a temporary status",
                )
                .with_hint("`update` sets review or blocked; finish work with `done`"));
            }
            (None, false) => {
                return Err(GraphError::usage(
                    Code::UsageBadStatus,
                    "give --status review|blocked or --clear",
                ));
            }
        };
        // One index for the command (a typed path is resolved against the
        // graph once more, by `path_leaf`).
        let config = config::load(&repo.root)?;
        let index = index::build(&repo.root, &config)?;
        // A slash given to `--clear` selects a recorded path, never a
        // title. Node-only status updates still accept slash titles.
        let path_like =
            clear && (super::repo::is_path_argument(target) || repo.root.join(target).exists());
        let (resolved, notes) = if path_like {
            (resolve_qid(&index, target, None), Vec::new())
        } else {
            resolve_noted(&index, target, None)
        };
        let ambiguous = |candidates: &[String]| {
            GraphError::ambiguous(format!("that handle names {} nodes", candidates.len()))
                .with_hint(format!(
                    "matches: {}; give more of the id, or the full id",
                    describe(&index, candidates).join("; ")
                ))
        };
        let mut node = match resolved {
            Resolution::Ok(qid) => {
                notices.extend(notes);
                index.get(&qid).cloned()
            }
            // The candidates come from the graph, so they may be named.
            Resolution::Ambiguous(candidates) => return Err(ambiguous(&candidates)),
            // A state whose node isn't in this worktree (deleted on main,
            // only on an abandoned branch, or on someone else's branch) is
            // cleared by its file path, even when the node is no longer here.
            _ if clear => None,
            _ => {
                return Err(super::repo::no_node_matches());
            }
        };
        let named = inputs.actor_named;
        let actor = repo.actor(inputs.actor.clone());
        // A state's owner is a mailbox name shown to other actors: check it
        // before storing it, as with a claim's owner. Clearing stores nothing,
        // so an older build's state is still cleared by its owner.
        if set.is_some() {
            crate::mail::check_actor_mailbox(&actor, named)?;
        }
        // A node's leaf is guarded (no `role:`/`run:` folder) and checked
        // with a lease authority before the store opens; a path's is found
        // in the stored states below, then checked the same way.
        // A typed path is resolved now too, so a refused one never opens
        // the store.
        let from_root = match &node {
            Some(_) => None,
            None => path_scope(&repo, target)?,
        };
        let node_leaf = match &node {
            Some(n) => Some(repo.leaf(&n.path)?),
            None => None,
        };
        if let (Some(leaf), Some(n)) = (&node_leaf, &node) {
            super::holds::require_authority_hold(
                &repo,
                &actor,
                leaf,
                Some(&n.qid),
                inputs.clock,
                &inputs.env,
                &mut notices,
            )?;
        }
        let mut store = inputs.store(&repo, &mut notices)?;
        let now = inputs.clock.now_ms;
        repo.observe(&mut store, now)?;
        let (leaf, label) = match (&node, node_leaf) {
            (Some(n), Some(leaf)) => (leaf, crate::records::display_ref(&n.qid)),
            _ => {
                let state = store.coordinator().map_err(store_error)?;
                let leaf = path_leaf(&repo, &index, &state, target, from_root)?;
                // A path that names a node here is that node.
                node = node_at(&repo, &index, &leaf);
                super::holds::require_authority_hold(
                    &repo,
                    &actor,
                    &leaf,
                    node.as_ref().map(|n| n.qid.as_str()),
                    inputs.clock,
                    &inputs.env,
                    &mut notices,
                )?;
                let label = match &node {
                    Some(n) => crate::records::display_ref(&n.qid),
                    // The path as the coordinator stored it, not as typed.
                    None => state
                        .work_states()
                        .find(|(k, _)| **k == leaf)
                        .map_or(leaf.to_string(), |(k, _)| k.to_string()),
                };
                (leaf, label)
            }
        };
        // A state set is shown to others; clearing one stores nothing new.
        if set.is_some() {
            super::repo::check_scope_text(&leaf)?;
        }
        set_work(&mut store, &leaf, &actor, set, node.is_none(), now)?;
        call.fault("marked")?;
        // The effective status after the update, from the same index.
        let mut warnings = Vec::new();
        let status = node.and_then(|mut n| {
            warnings = crate::view::effective_or_warn(
                crate::view::open(call, &mut notices),
                std::slice::from_mut(&mut n),
            )
            .1;
            n.status
        });
        let mut report = Report::ok(UpdateData {
            node: label,
            status,
        });
        report.diagnostics.extend(warnings);
        Ok(report)
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report
}

pub fn set_work(
    store: &mut Store,
    leaf: &Scope,
    actor: &str,
    set: Option<String>,
    by_path: bool,
    now: u64,
) -> Result<(), GraphError> {
    // Only the actor that set a state may clear it by path, since its
    // node may be alive on another branch (orchestrator, 2026-10-21).
    // Checked on the locked state, so a state set meanwhile by someone
    // else isn't cleared.
    let mut refused: Option<Option<String>> = None;
    // A state set on a task claimed in this turn waits for the next turn
    // ([`super::turn`]); clearing one is always allowed.
    let mut in_turn: Option<GraphError> = None;
    let outcome = store.execute_with(|c| {
        if set.is_some()
            && let Err(e) = super::turn::refuse_in_turn(c, actor, leaf, now)
        {
            in_turn = Some(e);
            return Err(StoreError::Schema("refused".into()));
        }
        match path_refusal(c, by_path, leaf, actor) {
            Some(owner) => {
                refused = Some(owner);
                // An error from here rolls the transaction back, so
                // nothing is written. The error itself is a stand-in:
                // `refused` says why, and is read before it below.
                Err(StoreError::Schema("refused".into()))
            }
            None => Ok(Command::SetWork {
                leaf: leaf.clone(),
                status: set.clone(),
                changeset: None,
                actor: actor.to_string(),
                now,
            }),
        }
    });
    // Before `outcome`: a refusal mustn't surface as a store error.
    if let Some(e) = in_turn {
        return Err(e);
    }
    match refused {
        Some(None) => return Err(e_not_found()),
        Some(Some(owner)) => {
            // Who set it is data, never prose: they chose the name.
            return Err(GraphError::new(
                ErrorKind::Conflict,
                Diagnostic::error(
                    Code::CoordNotOwner,
                    "another actor set that state, and its node isn't in this worktree",
                )
                .at(leaf.to_string(), None)
                .held_by([owner])
                .with_hint(
                    "ask the actor in `holders`: the node may be alive on their branch; to \
                         clear it anyway, run as them with --as",
                ),
            ));
        }
        None => {}
    }
    let outcome = outcome.map_err(store_error)?;
    if let Some(error) = outcome.error() {
        return Err(refusal(error));
    }
    Ok(())
}

/// Neither a node nor a path with a recorded state. What was typed isn't
/// quoted, because it may contain secrets.
pub fn e_not_found() -> GraphError {
    GraphError::not_found(
        Code::NodeNotFound,
        "no node, and no review or blocked state recorded at that path",
    )
    .with_hint(format!("`update --clear` takes a node id, or a path `{BIN} status` lists for a state whose node isn't in this worktree"))
}

/// Why a path clear is refused, judged on the locked state: `Some(owner)`
/// when someone else (`Some(Some(actor))`) set the state, or nobody does any
/// more (`Some(None)`); `None` when it may go ahead.
pub fn path_refusal(
    state: &mdkg_coord::Coordinator,
    by_path: bool,
    leaf: &Scope,
    actor: &str,
) -> Option<Option<String>> {
    if !by_path {
        return None;
    }
    let owner = state.work(leaf).map(|w| w.actor.clone());
    (owner.as_deref() != Some(actor)).then_some(owner)
}

/// Where a typed path resolves from the graph root (`None` when nothing is
/// there), refused without echoing typed text: outside the worktree reads as
/// not found, and a `role:`/`run:` folder as that overlap.
pub fn path_scope(repo: &Repo, target: &str) -> Result<Option<Scope>, GraphError> {
    let overlap = || {
        GraphError::usage(Code::MsgBadId, "that path would overlap a role or a turn")
            .with_hint("`role:<name>` and `run:<name>` name roles and turns, never paths")
    };
    // A profile C node's state, by the work: name `status` lists it under.
    if crate::place::is_store_name(target) && !target.contains("..") && !target.contains('\\') {
        return Ok(Some(Scope::new(target)));
    }
    match repo.resolve(target) {
        // A role or a turn itself (`run:x`) has no state to clear.
        Ok(t) if crate::view::is_role_or_turn(&t.scope) => Err(overlap()),
        Ok(t) => Ok(Some(t.scope)),
        Err(e) if e.code() == Code::NodeNotFound => Ok(None),
        Err(e) if e.code() == Code::UsagePathOutsideWorktree => Err(e_not_found()),
        Err(e) if e.code() == Code::MsgBadId => Err(overlap()),
        Err(e) => Err(e),
    }
}

/// The leaf a `--clear` path names: relative to the graph root, as `claim`
/// reads paths (`from_root`, from `path_scope`), or to the worktree's top
/// folder, as `status` prints them (they differ when the graph sits in a
/// subfolder).
pub fn path_leaf(
    repo: &Repo,
    index: &Index,
    state: &mdkg_coord::Coordinator,
    target: &str,
    from_root: Option<Scope>,
) -> Result<Scope, GraphError> {
    // The stored spelling can still name a scope under a role's or a turn's
    // folder (a state an older build wrote for a graph inside one): never
    // that, since the lease authority isn't asked about such scopes.
    [from_root, Some(Scope::new(target))]
        .into_iter()
        .flatten()
        .filter(|leaf| {
            crate::place::is_store_scope(leaf) || !super::repo::aliases_named(leaf.as_str())
        })
        .find(|leaf| state.work(leaf).is_some() || node_at(repo, index, leaf).is_some())
        .ok_or_else(e_not_found)
}

/// The node in this worktree whose file is `leaf`, if any.
pub fn node_at(repo: &Repo, index: &Index, leaf: &Scope) -> Option<IndexNode> {
    index
        .nodes
        .iter()
        .find(|n| repo.scope_for(&n.path) == *leaf)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_clear_is_judged_on_the_state_it_runs_against() {
        let leaf = Scope::new(".mdkg/work/task-9-x.md");
        let mut state = mdkg_coord::Coordinator::new(1_000);
        // Nobody holds a state there any more: refused, with no owner.
        assert_eq!(path_refusal(&state, true, &leaf, "a"), Some(None));
        state
            .set_work(&leaf, Some("review".into()), None, "b", 1)
            .expect("set");
        // Someone else's state is refused, naming them; your own isn't.
        assert_eq!(
            path_refusal(&state, true, &leaf, "a"),
            Some(Some("b".into()))
        );
        assert_eq!(path_refusal(&state, true, &leaf, "b"), None);
        // A clear by id (the node is in this worktree) has no owner rule.
        assert_eq!(path_refusal(&state, false, &leaf, "a"), None);
    }
}
