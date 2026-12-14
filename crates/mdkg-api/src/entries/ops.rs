//! The ledger's operations: `entry list`, `show` and `gate`, and the ledger
//! writes (`entry update` and one command per op), on the call's graph files
//! and its repository's store. Every interface runs them through the
//! registry.

use mdkg_coord_sqlite::entries::{
    self, Change, Class, EntryError, Env as _, Kind, gate::Filter, op::Op,
};
use mdkg_coord_sqlite::ledger::NodeLink;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use crate::Call;
use crate::entries::env::{Inputs, RepoEnv, noted_node, resolve_node};
use crate::entries::ledger::{
    body_requirement_rows, changed_out, check_secrets, node_link, project_entries, unverified_out,
};
use crate::entries::records::{
    EntryEvent, EntryRecord, GateData, LandingData, ListData, ListManyData, ListOutput, OpResult,
    RoundsData, ShowData, UpdateData,
};
use crate::entries::{batch, entry_failure, op_failure};
use crate::leases::repo::Repo;

/// The subject whose committed graph standing to look up.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StandingRequest {
    #[serde(alias = "subject")]
    pub actor: String,
}

/// Graph roles and the write classes they grant. This report is advisory:
/// live turns, node leases and write-specific gates are judged at write time.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StandingData {
    pub actor: String,
    /// The base ledger class and any coordinator standing derived from reports.
    pub roles: Vec<String>,
    /// The base class's ledger write classes, plus `main.wave` when the
    /// graph standing permits a receipt outside a turn.
    pub write_classes: Vec<String>,
    /// Write classes on a subordinate's node when its leases and turn
    /// state qualify the actor as that node's coordinator.
    pub coordinator_write_classes: Vec<String>,
}

pub(crate) fn standing(call: &Call, req: &StandingRequest) -> Report<StandingData> {
    let ran = (|| {
        let actor = req.actor.trim();
        if !crate::actor::is_person(actor) {
            crate::actor::check_actor(actor)?;
            mdkg_session::state::check_name(actor).map_err(|e| {
                GraphError::usage(Code::UsageInvalidArguments, e.message)
                    .with_hint(e.hint.unwrap_or_default())
            })?;
        }
        let repo = Repo::for_committed_read(call)?;
        let open = || {
            Err(GraphError::usage(
                Code::StoreReadOnly,
                "standing reads only the graph",
            ))
        };
        let inputs = inputs(call, &open);
        let env = RepoEnv::preview(&repo, &inputs)?;
        let (class, subordinates) = env
            .definitions(actor)
            .map_err(entry_failure)?
            .unwrap_or((Class::Other, Vec::new()));
        let coordinates = !subordinates.is_empty();
        let mut roles = vec![class.as_str().to_string()];
        let mut write_classes: Vec<_> = class.write_classes().map(str::to_string).collect();
        if mdkg_coord_sqlite::wave_receipt::recording_class(class, coordinates) {
            write_classes.push("main.wave".into());
        }
        let coordinator_write_classes = if coordinates {
            roles.push(Class::Coordinator.as_str().into());
            Class::Coordinator
                .write_classes()
                .map(str::to_string)
                .collect()
        } else {
            Vec::new()
        };
        Ok(StandingData {
            actor: actor.into(),
            roles,
            write_classes,
            coordinator_write_classes,
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

mod requests;
mod writes;
pub use requests::*;
pub use writes::*;

/// The call's store, opened under its graph's switches; a read-only call
/// on a repository with no store yet has none to read.
fn store(call: &Call) -> Result<mdkg_coord_sqlite::Store, GraphError> {
    let store = call.graph()?.open_store()?.ok_or_else(|| {
        GraphError::not_found(
            Code::CoordStoreFailed,
            "this repository has no coordinator store yet",
        )
    })?;
    call.record_store_notices(&store);
    Ok(store)
}

/// The entry ops' inputs from the call: the caller's clock, turn mark
/// and `MDKG_ACTOR`, never this process's own.
pub(crate) fn inputs<'a>(
    call: &Call,
    open: &'a dyn Fn() -> Result<mdkg_coord_sqlite::Store, GraphError>,
) -> Inputs<'a> {
    let caller = call.caller();
    Inputs {
        now: call.clock().now_ms,
        turn_marked: caller
            .and_then(|c| c.mark.as_ref())
            .is_some_and(|m| !m.is_empty()),
        actor_named: caller
            .and_then(|c| c.actor.clone())
            .filter(|a| !a.is_empty()),
        open_store: open,
        fail_after: call.inputs.fail_after.clone(),
        launcher_read: call.host().launcher_read,
    }
}

/// `data`, with `notes` among its diagnostics.
fn with_notes<T>(data: T, notes: Vec<Diagnostic>) -> Report<T> {
    Report {
        diagnostics: notes,
        ..Report::ok(data)
    }
}

fn report<T>(ran: Result<Report<T>, GraphError>) -> Report<T> {
    ran.unwrap_or_else(crate::op::failed)
}

/// `entry list`: a node's entries, several nodes' or every node's, each
/// node's body requirements included. An unfiltered list includes the
/// latest recorded completion reason.
pub(crate) fn list(call: &Call, req: &ListRequest) -> Report<ListOutput> {
    report(list_in(call, req))
}

fn list_in(call: &Call, a: &ListRequest) -> Result<Report<ListOutput>, GraphError> {
    if a.all && !a.node.is_empty() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "`all` lists every node: name no node with it",
        ));
    }
    let repo = Repo::of_call(call)?;
    let kind = match &a.kind {
        Some(k) => Some(Kind::parse(k).ok_or_else(|| {
            GraphError::usage(Code::EntryBadOp, "not an entry kind")
                .with_hint("question, decision, finding, issue, review or req")
        })?),
        None => None,
    };
    let filter = Filter {
        kind,
        state: a.state.clone(),
        severity: a.severity.clone(),
        asked_of: a.asked_of.clone(),
        blocking: a.blocking,
    };
    // With no handles, only nodes in this checkout belong in the list.
    // The authority may still hold a node that was removed here.
    let config = mdkg_graph::config::load(&repo.root)?;
    let local = mdkg_graph::index::build(&repo.root, &config)?;
    let mut links = Vec::new();
    if a.node.is_empty() {
        links.extend(local.nodes.iter().filter_map(|n| NodeLink::of(&n.id).ok()));
    }
    // Use the gate's terms for those nodes and resolve explicit handles
    // against the same graph-first view.
    let index = if kind.is_none_or(|k| k == Kind::Req) {
        super::env::requirement_view(&repo, local)?
    } else {
        local
    };
    let mut notes = Vec::new();
    for handle in &a.node {
        let (node, more) = noted_node(&index, handle, "id")?;
        notes.extend(more);
        links.push(node_link(node)?);
    }
    let nodes = if a.node.is_empty() {
        entries::gate::NodeSet::Of(&links)
    } else {
        entries::gate::NodeSet::Named(&links)
    };
    let lists = match call.with_read_only_store(|store| {
        let mut lists = store
            .entry_lists_for_projection(nodes, &filter)
            .map_err(entry_failure)?;
        body_requirement_rows(&repo, Some(store), &index, nodes, &filter, &mut lists)?;
        Ok(lists)
    })? {
        Some(lists) => lists,
        None => {
            let mut empty: Vec<entries::gate::NodeEntries> = Vec::new();
            if matches!(nodes, entries::gate::NodeSet::Named(_)) {
                for link in &links {
                    if !empty.iter().any(|n| n.node.uuid == link.uuid) {
                        empty.push(entries::gate::NodeEntries {
                            node: link.clone(),
                            entries: Vec::new(),
                            done_reason: None,
                            input_required: Vec::new(),
                            decisions_in_force: Vec::new(),
                        });
                    }
                }
            }
            body_requirement_rows(&repo, None, &index, nodes, &filter, &mut empty)?;
            empty
        }
    };
    let shown = |n: entries::gate::NodeEntries| ListData {
        node: n.node.id,
        entries: n.entries.iter().map(EntryRecord::from).collect(),
        done_reason: n.done_reason,
        input_required: n.input_required,
        decisions_in_force: n.decisions_in_force,
    };
    let mut lists: Vec<ListData> = lists.into_iter().map(shown).collect();
    // One node named prints its list as `entry list <node>` always did.
    let out = match (a.node.len(), lists.pop()) {
        (1, Some(one)) => ListOutput::One(one),
        (_, last) => {
            lists.extend(last);
            ListOutput::Many(ListManyData { nodes: lists })
        }
    };
    Ok(with_notes(out, notes))
}

/// `entry show`: one entry and its history.
pub(crate) fn show(call: &Call, req: &ShowRequest) -> Report<ShowData> {
    report(show_in(call, req))
}

fn show_in(call: &Call, a: &ShowRequest) -> Result<Report<ShowData>, GraphError> {
    let repo = Repo::of_call(call)?;
    let (node, mut notes) = if a.entry.starts_with('R') {
        let open = || store(call);
        let inputs = inputs(call, &open);
        RepoEnv::git_only(&repo, &inputs)?.resolve_graph_first(&a.node)?
    } else {
        resolve_node(&repo, &a.node)?
    };
    let link = node_link(&node)?;
    let missing = || entry_failure(EntryError::NotFound(format!("{}#{}", link.id, a.entry)));
    let (entry, history) = call
        .with_read_only_store(|store| {
            let mut entry = store
                .entry(&link.uuid, &a.entry)
                .map_err(entry_failure)?
                .ok_or_else(missing)?;
            if entry.kind == Kind::Req {
                let parsed = mdkg_graph::requirements::parse(&node.body);
                project_entries(
                    &repo,
                    store,
                    &node,
                    &parsed.requirements,
                    std::slice::from_mut(&mut entry),
                    &mut None,
                )?;
            }
            let history = store
                .entry_history(&link.uuid, &a.entry)
                .map_err(entry_failure)?;
            Ok((entry, history))
        })?
        .ok_or_else(missing)?;
    if entry.kind == Kind::Req && entry.state == super::ledger::UNVERIFIED {
        notes.push(Diagnostic::warning(
            Code::EntryBadTransition,
            entries::STALE_REQUIREMENT,
        ));
    }
    Ok(with_notes(
        ShowData {
            entry: EntryRecord::from(&entry),
            history: history.iter().map(EntryEvent::from).collect(),
        },
        notes,
    ))
}

/// `review rounds` (`review.rounds`): the node's review rounds as the round
/// cap counts them, by the one rule a review request is refused by
/// ([`entries::rounds::round_count`]), against the graph's committed cap.
pub(crate) fn rounds(call: &Call, req: &RoundsRequest) -> Report<RoundsData> {
    report(rounds_in(call, req))
}

fn rounds_in(call: &Call, a: &RoundsRequest) -> Result<Report<RoundsData>, GraphError> {
    let repo = Repo::of_call(call)?;
    let (node, notes) = resolve_node(&repo, &a.node)?;
    let link = node_link(&node)?;
    // The env a review request's round is judged by: graph ranges against
    // the pinned graph commit, and the committed cap.
    let env = crate::git_env::GitEnv::new(&repo.top)?
        .with_graph(&repo.prefix)
        .map_err(entry_failure)?
        .with_round_cap(crate::mail::round_cap(&repo.committed_config()?)?);
    let count = match call
        .with_read_only_store(|store| store.entry_round_count(&link, &env).map_err(entry_failure))?
    {
        Some(count) => count,
        None => entries::rounds::round_count(&[], &env).map_err(entry_failure)?,
    };
    Ok(with_notes(
        RoundsData {
            node: link.id,
            rounds: count.rounds,
            verify: count.verify,
            overrides: count.overrides,
            cap: count.cap,
            allowed: count.allowed(),
            opens: count.opens(),
        },
        notes,
    ))
}

/// Keep the scalar reply and diagnostics while using the batch reader's
/// preview environment and single snapshot, including historical queries.
fn single<T, U>(report: Report<T>, take: impl FnOnce(T) -> Option<U>) -> Report<U> {
    Report {
        data: report.data.and_then(take),
        diagnostics: report.diagnostics,
        failure: report.failure,
        busy: report.busy,
    }
}

/// `entry gate`: what `done` would refuse for. A failing gate is a check that
/// found errors, with its data: the failures are the answer (e2e UX).
pub(crate) fn gate(call: &Call, req: &GateRequest) -> Report<GateData> {
    let query = batch::GateManyRequest {
        nodes: vec![req.node.clone()],
        at: req.at.clone(),
    };
    let r = single(
        batch::gates(call, &query, req.pending_wave.as_ref()),
        |mut d| d.gates.pop(),
    );
    match r.data {
        Some(d) if !d.ok => gate_failed(d, r.diagnostics),
        _ => r,
    }
}

fn gate_failed(d: GateData, mut diagnostics: Vec<Diagnostic>) -> Report<GateData> {
    let failed = Diagnostic::error(
        Code::EntryGateFailed,
        format!(
            "{}'s gate fails at {}{}: {} failing condition{}",
            d.node,
            d.at,
            d.head
                .as_deref()
                .map(|h| format!(", the merge that brought in {h}"))
                .unwrap_or_default(),
            d.failures.len(),
            if d.failures.len() == 1 { "" } else { "s" }
        ),
    )
    .with_hint("settle each listed failure, then run `done` (or the gate) again");
    diagnostics.push(failed);
    Report {
        diagnostics,
        failure: Some(ErrorKind::Validation),
        ..Report::ok(d)
    }
}

/// `entry landing`: the task's landing check alone, what the gate's condition
/// 2 judges of its landings, writing nothing.
pub(crate) fn landing(call: &Call, req: &LandingRequest) -> Report<LandingData> {
    let query = batch::LandingOrderRequest {
        nodes: vec![req.node.clone()],
        at: req.at.clone(),
    };
    single(batch::landing_order(call, &query), |mut d| d.landings.pop())
}

#[cfg(test)]
mod tests;
