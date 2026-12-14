//! Batched read-only `entry.gate_many` and `entry.landing_order` operations:
//! evaluate many task IDs over a single read-only store handle (`with_read_only`)
//! and a single preview git environment, returning per-task results plus the
//! store-wide `entry_events` watermark (`upto`) with zero `-wal`/`-shm`
//! sidecar writes on a cold store and zero file creation on an absent store.

use mdkg_coord_sqlite::entries::{
    Env as _, GateQuery, LandingQuery, RequirementKey,
    batch::{HistoricalContext, evaluate_empty_gate, pending_wave},
    rounds::Starts,
};
use mdkg_coord_sqlite::ledger::NodeLink;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{GraphError, IndexNode};
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::Call;
use crate::entries::entry_failure;
use crate::entries::env::{RepoEnv, noted_node};
use crate::entries::gate::requirement_keys;
use crate::entries::judge::merges_bringing;
use crate::entries::ledger::node_link;
use crate::entries::ops::{PendingWaveRequest, inputs};
use crate::entries::records::{
    GateData, GateManyData, LandingData, LandingOrderData, PendingFix, PendingWave,
};
use crate::git_env::git_error;
use crate::leases::repo::Repo;

/// `entry gate-many`'s request: multiple task handles evaluated at one head
/// over a single read-only store handle.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateManyRequest {
    /// The nodes: ids, qids or unique prefixes.
    #[serde(default, alias = "node", deserialize_with = "crate::op::one_or_many")]
    pub nodes: Vec<String>,
    /// The head to check at (default: the checkout's HEAD).
    #[serde(default)]
    pub at: Option<String>,
}

/// `entry landing-order`'s request: multiple task handles whose landing
/// residue is evaluated at one head over a single read-only store handle.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LandingOrderRequest {
    /// The nodes: ids, qids or unique prefixes.
    #[serde(default, alias = "node", deserialize_with = "crate::op::one_or_many")]
    pub nodes: Vec<String>,
    /// The head to check at (default: the checkout's HEAD).
    #[serde(default)]
    pub at: Option<String>,
}

struct ResolvedGateNode {
    node: IndexNode,
    link: NodeLink,
    requirements: Vec<RequirementKey>,
}

struct ResolvedLandingNode {
    node: IndexNode,
    link: NodeLink,
}

/// Evaluates gates for all requested nodes over a single read-only store
/// handle, returning per-task [`GateData`] plus the snapshot watermark `upto`.
pub fn gate_many(call: &Call, req: &GateManyRequest) -> Report<GateManyData> {
    gates(call, req, None)
}

pub(super) fn gates(
    call: &Call,
    req: &GateManyRequest,
    pending: Option<&PendingWaveRequest>,
) -> Report<GateManyData> {
    gate_many_in(call, req, pending).unwrap_or_else(crate::op::failed)
}

/// Evaluates landing checks for all requested nodes over a single read-only
/// store handle, returning per-task [`LandingData`] plus the snapshot
/// watermark `upto`.
pub fn landing_order(call: &Call, req: &LandingOrderRequest) -> Report<LandingOrderData> {
    landing_order_in(call, req).unwrap_or_else(crate::op::failed)
}

/// Read HEAD before the strict `--at` lookup, as the scalar gate does.
/// On reftable repositories this lets the no-spawn scope record the Git
/// fallback before the in-process commit lookup can refuse the layout.
fn gate_heads(
    repo: &Repo,
    env: &RepoEnv<'_>,
    at: Option<&str>,
) -> Result<(String, Option<String>), GraphError> {
    let top = mdkg_git::commit_of(&repo.top, "HEAD");
    match at {
        Some(sha) => Ok((env.commit(sha).map_err(entry_failure)?, top.ok())),
        None => Ok((top.map_err(git_error).map_err(entry_failure)?, None)),
    }
}

/// Computes `(top, merges)` for a historical `--at <head>` query when `head` is
/// a strict ancestor of `HEAD` (`top`) brought into `HEAD`'s history by one or
/// more merges (oldest first). The batch reader chooses among the same
/// candidates as `done --at` ([`crate::entries::judge::judged_head`]).
fn historical_merges(
    env: &RepoEnv<'_>,
    top: Option<String>,
    head_sha: &str,
) -> Result<Option<(String, Vec<String>)>, GraphError> {
    let Some(top) = top else {
        return Ok(None);
    };
    if head_sha == top || !env.contains(head_sha, &top).map_err(entry_failure)? {
        return Ok(None);
    }
    let merges = merges_bringing(env, head_sha, &top).map_err(entry_failure)?;
    if merges.is_empty() {
        return Ok(None);
    }
    Ok(Some((top, merges)))
}

fn gate_many_in(
    call: &Call,
    req: &GateManyRequest,
    pending: Option<&PendingWaveRequest>,
) -> Result<Report<GateManyData>, GraphError> {
    let repo = Repo::of_call(call)?;
    let no_open = || {
        Err(GraphError::usage(
            Code::StoreReadOnly,
            "entry.gate_many reads only through its held read-only store",
        ))
    };
    let inputs = inputs(call, &no_open);
    let resolve_env = RepoEnv::git_only(&repo, &inputs)?;
    let mut resolved = Vec::with_capacity(req.nodes.len());
    let mut notes: Vec<Diagnostic> = Vec::new();
    for handle in &req.nodes {
        let (node, node_notes) = resolve_env.resolve_graph_first(handle)?;
        let link = node_link(&node)?;
        let requirements = requirement_keys(&node.body);
        notes.extend(node_notes);
        resolved.push(ResolvedGateNode {
            node,
            link,
            requirements,
        });
    }

    let evaluated = call.with_read_only_store(|store| {
        let mut env = RepoEnv::preview(&repo, &inputs)?;
        env.set_store(store);
        let (head_sha, top) = gate_heads(&repo, &env, req.at.as_deref())?;
        let merges = historical_merges(&env, top, &head_sha)?;
        let history = merges.as_ref().map(|(top, list)| HistoricalContext {
            head: &head_sha,
            top,
            merges: list,
        });

        let queries: Vec<GateQuery<'_>> = resolved
            .iter()
            .map(|item| GateQuery {
                node_uuid: &item.link.uuid,
                requirements: &item.requirements,
                at: &head_sha,
            })
            .collect();

        let batch = match (pending, queries.as_slice()) {
            (Some(p), [query]) => store.entry_gate_with_pending_wave(
                *query,
                history,
                &env,
                pending_wave::Request {
                    lane: &p.lane,
                    base: &p.base,
                    at: req.at.as_deref(),
                },
            ),
            _ => store.entry_gates_with_history(&queries, history, &env, Starts::AtGate),
        }
        .map_err(entry_failure)?;
        let mut gates = Vec::with_capacity(resolved.len());
        for (item, mut eval) in resolved.iter().zip(batch.gates) {
            for round in &mut eval.gate.rounds {
                if round.node.uuid == item.link.uuid {
                    round.node.id.clone_from(&item.link.id);
                }
            }
            let mut data = GateData::of(item.node.id.clone(), eval.at, eval.head, eval.gate);
            if let (Some(p), Some(proof)) = (pending, eval.pending_wave) {
                match proof {
                    Ok(proof) => {
                        data.pending_wave = Some(PendingWave {
                            lane: p.lane.clone(),
                            base: p.base.clone(),
                            round: proof.round,
                            fixes: proof
                                .fixes
                                .into_iter()
                                .map(|f| PendingFix {
                                    entry: f.entry,
                                    blocking: f.blocking,
                                    commits: f.commits,
                                })
                                .collect(),
                        })
                    }
                    Err(reason) => notes.push(refusal(&data, reason)),
                }
            }
            gates.push(data);
        }
        Ok(GateManyData {
            at: head_sha,
            upto: batch.upto,
            gates,
        })
    })?;

    let data = match evaluated {
        Some(data) => data,
        None => {
            let (head_sha, top) = gate_heads(&repo, &resolve_env, req.at.as_deref())?;
            let merge = historical_merges(&resolve_env, top, &head_sha)?
                .and_then(|(_, list)| list.into_iter().next());
            let eval_at = merge.clone().unwrap_or_else(|| head_sha.clone());
            let reported_head = merge.is_some().then(|| head_sha.clone());
            let gates = resolved
                .iter()
                .map(|item| {
                    let gate = evaluate_empty_gate(&item.requirements);
                    let data = GateData::of(
                        item.node.id.clone(),
                        eval_at.clone(),
                        reported_head.clone(),
                        gate,
                    );
                    if pending.is_some() {
                        notes.push(refusal(
                            &data,
                            pending_wave::Refusal::Review("no ledger".into()),
                        ));
                    }
                    data
                })
                .collect();
            GateManyData {
                at: head_sha,
                upto: 0,
                gates,
            }
        }
    };

    Ok(Report {
        diagnostics: notes,
        ..Report::ok(data)
    })
}

fn refusal(data: &GateData, reason: pending_wave::Refusal) -> Diagnostic {
    let node = &data.node;
    let at = data.head.as_ref().unwrap_or(&data.at);
    let (why, hint) = match reason {
        pending_wave::Refusal::MissingCommit { entry, commit } => (
            format!("the candidate lacks {entry} fix commit {commit}"),
            format!("retry `entry.gate` at a candidate containing {commit}, or for a same-tree \
                replacement run `entry fix {node} {entry} --repoint {commit} --sha <replacement>` \
                as the lane worker"),
        ),
        pending_wave::Refusal::Supersede { entry, commit } => (
            format!("{entry} still lists fix {commit} already in the reviewed head"),
            format!("have a reviewer run `entry reopen {node} {entry} --at {at}`, then as the lane \
                worker run `entry fix {node} {entry} --sha <new> --supersede` with `--commit` for \
                each additional replacement, then `entry attest {node} {entry} --at {at}`"),
        ),
        pending_wave::Refusal::Attest(id) => (
            format!("{id} needs the lane's attestation"),
            format!("run `entry attest {node} {id} --at {at}` as the lane worker"),
        ),
        pending_wave::Refusal::Review(why) => (
            why,
            format!("request coverage with `msg send --to <reviewer> --kind review_request \
                --node {node} --range <base>..{at} --text 'Please review'`"),
        ),
        pending_wave::Refusal::Input => (
            "expected a committed worker, an explicit candidate without redirection and a base excluding it".into(),
            format!("retry `entry.gate` for {node} with pending_wave.lane set to the worker \
                and full SHAs for at and pending_wave.base"),
        ),
    };
    Diagnostic::warning(
        Code::EntryNotCovered,
        format!("{node} at {at}: no pending wave proof: {why}"),
    )
    .with_hint(hint)
}

fn landing_order_in(
    call: &Call,
    req: &LandingOrderRequest,
) -> Result<Report<LandingOrderData>, GraphError> {
    let repo = Repo::of_call(call)?;
    let no_open = || {
        Err(GraphError::usage(
            Code::StoreReadOnly,
            "entry.landing_order reads only through its held read-only store",
        ))
    };
    let inputs = inputs(call, &no_open);
    let config = mdkg_graph::config::load(&repo.root)?;
    let index = mdkg_graph::index::build(&repo.root, &config)?;
    let mut resolved = Vec::with_capacity(req.nodes.len());
    let mut notes: Vec<Diagnostic> = Vec::new();
    for handle in &req.nodes {
        let (node, node_notes) = noted_node(&index, handle, "id")?;
        let link = node_link(node)?;
        notes.extend(node_notes);
        resolved.push(ResolvedLandingNode {
            node: node.clone(),
            link,
        });
    }

    let evaluated = call.with_read_only_store(|store| {
        let mut env = RepoEnv::preview(&repo, &inputs)?;
        env.set_store(store);
        let at = match req.at.as_deref() {
            Some(sha) => env.commit(sha),
            None => mdkg_git::commit_of(&repo.top, "HEAD").map_err(git_error),
        }
        .map_err(entry_failure)?;
        let queries: Vec<LandingQuery<'_>> = resolved
            .iter()
            .map(|item| LandingQuery {
                node_uuid: &item.link.uuid,
                at: &at,
            })
            .collect();
        let batch = store
            .entry_landings(&queries, &env)
            .map_err(entry_failure)?;
        let landings = resolved
            .iter()
            .zip(batch.landings.iter())
            .map(|(item, found)| LandingData::of(item.node.id.clone(), at.clone(), found.as_ref()))
            .collect();
        Ok(LandingOrderData {
            at,
            upto: batch.upto,
            landings,
        })
    })?;

    let data = match evaluated {
        Some(data) => data,
        None => {
            let env = RepoEnv::git_only(&repo, &inputs)?;
            let at = match req.at.as_deref() {
                Some(sha) => env.commit(sha),
                None => mdkg_git::commit_of(&repo.top, "HEAD").map_err(git_error),
            }
            .map_err(entry_failure)?;
            let landings = resolved
                .iter()
                .map(|item| LandingData::of(item.node.id.clone(), at.clone(), None))
                .collect();
            LandingOrderData {
                at,
                upto: 0,
                landings,
            }
        }
    };

    Ok(Report {
        diagnostics: notes,
        ..Report::ok(data)
    })
}

#[cfg(test)]
mod tests;
