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
use crate::entries::judge::{gate_judged, gate_of, landing_residue};
use crate::entries::ledger::{
    body_requirement_rows_opt, changed_out, check_secrets, node_link, unverified_out,
};
use crate::entries::records::{
    EntryEvent, EntryRecord, GateData, GateReceipt, GateReceiptVerdict, LandingData, ListData,
    ListManyData, ListOutput, OpResult, RoundsData, ShowData, UpdateData,
};
use crate::entries::{entry_failure, op_failure};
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

/// `entry list`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// The nodes: ids, qids or unique prefixes. One lists that node; none,
    /// several or `all`, a list per node.
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub node: Vec<String>,
    /// Every node's entries (the same as naming none).
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub all: bool,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub asked_of: Option<String>,
    /// `true` or `false`; absent, either.
    #[serde(default, deserialize_with = "maybe_switch")]
    pub blocking: Option<bool>,
}

/// `entry show`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {
    pub node: String,
    /// The entry: `F3`.
    pub entry: String,
}

/// `entry gate`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateRequest {
    pub node: String,
    /// The head to check at (default: the checkout's HEAD).
    #[serde(default)]
    pub at: Option<String>,
}

/// `entry landing`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LandingRequest {
    pub node: String,
    /// The head to check at (default: the checkout's HEAD).
    #[serde(default)]
    pub at: Option<String>,
}

/// `review rounds`' request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoundsRequest {
    /// The node: an id, a qid or a unique prefix.
    pub node: String,
}

/// `entry update`'s request: the node ops act on when they name none,
/// and the ops, one op object or a list of op lines. A list item that
/// isn't an object is its line's `entry.bad_op`, as an op file's line
/// that isn't one is.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRequest {
    pub node: String,
    pub op: Value,
}

/// An op command's request (`entry add`, `entry fix`, ...): the fields
/// given, by the CLI's long names. Each op refuses a field it doesn't
/// take, naming it.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpRequest {
    /// The node: an id, a qid or a unique prefix. The head-checked ops
    /// (`verify`, `review.verdict`, `review.complete`) take only its full
    /// id (`<type>-<uuid>`), as the review request gave it.
    pub node: String,
    /// The entry the op acts on (`F3`; `R2` for `req`; `V1` for
    /// `complete`).
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// The text: a reason, an answer, a note.
    #[serde(default, alias = "reason")]
    pub text: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub anchor: Option<String>,
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub requirement: Vec<String>,
    #[serde(default)]
    pub asked_of: Option<String>,
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub blocking: bool,
    #[serde(default)]
    pub slot: Option<String>,
    #[serde(default, rename = "ref", deserialize_with = "crate::op::one_or_many")]
    pub refs: Vec<String>,
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub supersedes: Vec<String>,
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub sha: Option<String>,
    #[serde(
        default,
        rename = "commit",
        deserialize_with = "crate::op::one_or_many"
    )]
    pub commits: Vec<String>,
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub supersede: bool,
    #[serde(default)]
    pub repoint: Option<String>,
    /// For `fix`: a path `sha` changed that fixes the finding, its
    /// narrowed scope once a reviewer confirms it. For `residual` with
    /// `range`: a path whose content failure the walk didn't cause.
    #[serde(default, rename = "path", deserialize_with = "crate::op::one_or_many")]
    pub paths: Vec<String>,
    /// For `verify`: the paths whose later edit re-flags the finding,
    /// every one its fix declared and any more; for `complete` with a
    /// clean verdict, `F<n>:<path>` each, for the findings it verifies.
    #[serde(default, deserialize_with = "crate::op::one_or_many")]
    pub confirm_fix_paths: Vec<String>,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub of: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub range: Option<String>,
    #[serde(default)]
    pub verdict: Option<String>,
    /// For `decide`, `req` and `residual`, by the node's coordinator
    /// outside any turn: the person (`human:<name>`) whose ruling, given
    /// in chat, this records as theirs, with `ruling`.
    #[serde(default, rename = "for")]
    pub for_person: Option<String>,
    /// With `for`: the person's words, as they gave them.
    #[serde(default)]
    pub ruling: Option<String>,
    /// For `decide`: the policy the decision overrides once, typed:
    /// `round_cap`, one more code review round on the node, when a person
    /// decides it (their own, or their ruling recorded with `for`).
    #[serde(default, rename = "override")]
    pub override_of: Option<String>,
}

/// [`crate::op::switch`] where absent means neither.
fn maybe_switch<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    use serde::de::Error as _;
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(b)),
        Some(Value::String(s)) => match s.trim() {
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            _ => Err(D::Error::custom("the text given isn't true or false")),
        },
        Some(other) => Err(D::Error::custom(format!(
            "{} isn't true or false",
            crate::op::kind_of(&other)
        ))),
    }
}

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
    // The nodes named, resolved against one index; none (or `all`) reads
    // the entries of every node of this graph, tagged with its current
    // id: the store may hold other graphs' nodes, or nodes since removed.
    let config = mdkg_graph::config::load(&repo.root)?;
    let index = mdkg_graph::index::build(&repo.root, &config)?;
    let mut notes = Vec::new();
    let links: Vec<NodeLink> = if a.node.is_empty() {
        index
            .nodes
            .iter()
            .filter_map(|n| NodeLink::of(&n.id).ok())
            .collect()
    } else {
        a.node
            .iter()
            .map(|handle| {
                let (node, more) = noted_node(&index, handle, "id")?;
                notes.extend(more);
                node_link(node)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    let nodes = if a.node.is_empty() {
        entries::gate::NodeSet::Of(&links)
    } else {
        entries::gate::NodeSet::Named(&links)
    };
    let store = call.open_read_only_store()?;
    let mut lists = match &store {
        Some(store) => store.entry_lists(nodes, &filter).map_err(entry_failure)?,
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
            empty
        }
    };
    body_requirement_rows_opt(store.as_ref(), &index, &links, nodes, &filter, &mut lists)?;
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
    let (node, notes) = resolve_node(&repo, &a.node)?;
    let link = node_link(&node)?;
    let store = store(call)?;
    let entry = store
        .entry(&link.uuid, &a.entry)
        .map_err(entry_failure)?
        .ok_or_else(|| entry_failure(EntryError::NotFound(format!("{}#{}", link.id, a.entry))))?;
    let history = store
        .entry_history(&link.uuid, &a.entry)
        .map_err(entry_failure)?;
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
    let count = store(call)?
        .entry_round_count(&link, &env)
        .map_err(entry_failure)?;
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

/// `entry gate`: what `done` would refuse for. A failing gate is a check that
/// found errors, with its data: the failures are the answer (e2e UX).
pub(crate) fn gate(call: &Call, req: &GateRequest) -> Report<GateData> {
    match gate_in(call, req) {
        Ok(r) => match r.data {
            Some(d) if !d.ok => gate_failed(d, r.diagnostics),
            _ => r,
        },
        Err(e) => crate::op::failed(e),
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

fn gate_in(call: &Call, a: &GateRequest) -> Result<Report<GateData>, GraphError> {
    let repo = Repo::of_call(call)?;
    let open = || store(call);
    let inputs = inputs(call, &open);
    // On the room's graph, then this checkout: a node filed on the graph is
    // gated before the checkout syncs. It reads committed objects (or files,
    // as the checkout lookup always has), so it takes no graph lock: the
    // gate's own is its one.
    let (node, notes) = RepoEnv::git_only(&repo, &inputs)?.resolve_graph_first(&a.node)?;
    // `at` a head a merge brought into HEAD's history is judged where
    // `done --at` judges it: at that merge, which `at` names, with the
    // head in `head`.
    let merge = match a.at.as_deref() {
        Some(h) => gate_judged(&repo, &inputs, &node, h)?,
        None => None,
    };
    let head = match (&merge, a.at.as_deref()) {
        (Some(_), Some(h)) => Some(
            RepoEnv::git_only(&repo, &inputs)?
                .commit(h)
                .map_err(entry_failure)?,
        ),
        _ => None,
    };
    let (at, gate) = gate_of(&repo, &inputs, &node, merge.as_deref().or(a.at.as_deref()))?;
    Ok(with_notes(
        GateData {
            node: node.id.clone(),
            at,
            head,
            ok: gate.ok(),
            upto: gate.upto,
            failures: gate
                .failures
                .iter()
                .map(entries::gate::GateFailure::to_json)
                .collect(),
            warnings: gate
                .warnings
                .iter()
                .map(entries::gate::GateFailure::to_json)
                .collect(),
            landings: gate.landings,
            attested: gate.attested,
            final_round: gate.final_round,
            rounds: gate.rounds.into_iter().map(Into::into).collect(),
            receipts: gate
                .receipts
                .into_iter()
                .map(|r| GateReceipt {
                    wave: r.wave,
                    seq: r.seq,
                    base: r.base,
                    head: r.head,
                    verdict: GateReceiptVerdict::Landed,
                })
                .collect(),
        },
        notes,
    ))
}

/// `entry landing`: the task's landing check alone, what the gate's condition
/// 2 judges of its landings, writing nothing.
pub(crate) fn landing(call: &Call, req: &LandingRequest) -> Report<LandingData> {
    report(landing_in(call, req))
}

fn landing_in(call: &Call, a: &LandingRequest) -> Result<Report<LandingData>, GraphError> {
    let repo = Repo::of_call(call)?;
    let open = || store(call);
    let inputs = inputs(call, &open);
    let (node, notes) = resolve_node(&repo, &a.node)?;
    let (at, found) = landing_residue(&repo, &inputs, &node, a.at.as_deref())?;
    Ok(with_notes(
        LandingData::of(node.id.clone(), at, found.as_ref()),
        notes,
    ))
}

/// One op line: its object, or the code it was refused with.
type OpLine = Result<Map<String, Value>, String>;

/// `entry update`: op objects on a node, each in its own savepoint of
/// one transaction, so a refused line doesn't stop the others.
pub(crate) fn update(call: &Call, req: &UpdateRequest) -> Report<UpdateData> {
    let bad = || Err("entry.bad_op".to_string());
    let lines: Vec<OpLine> = match &req.op {
        Value::Object(m) => vec![Ok(m.clone())],
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Object(m) => Ok(m.clone()),
                _ => bad(),
            })
            .collect(),
        _ => vec![bad()],
    };
    let single = req.op.is_object();
    report(apply(call, &req.node, lines).map(|mut r| {
        if single {
            refusal_diagnostics(&mut r);
        }
        r
    }))
}

/// A one-object request's refusal in full: the refused line's diagnostic
/// (its message and hint) joins the envelope's diagnostics, as a one-op
/// command's refusal does, while its result keeps the code. A list's
/// refusals stay codes per line.
fn refusal_diagnostics(r: &mut Report<UpdateData>) {
    let Some(data) = r.data.as_mut() else {
        return;
    };
    for result in data.results.iter_mut().filter(|res| !res.ok) {
        let full = published(result.refusal.take(), result);
        r.diagnostics.push(*full.diagnostic);
    }
}

/// Applies op objects on `node_handle` as the call's actor.
fn apply(
    call: &Call,
    node_handle: &str,
    lines: Vec<OpLine>,
) -> Result<Report<UpdateData>, GraphError> {
    let repo = Repo::of_call(call)?;
    let actor = repo.actor(call.actor().map(str::to_owned));
    // The store classes the actor inside the op's transaction
    // (`Env::definitions`); this is only the starting value.
    let class = if crate::actor::is_person(&actor) {
        Class::Person
    } else {
        Class::Other
    };
    let now = call.clock().now_ms;
    let mut results: Vec<OpResult> = Vec::new();
    let mut ops: Vec<(usize, Op)> = Vec::new();
    for (i, line) in lines.into_iter().enumerate() {
        let parsed = line.map_err(|code| (code, None)).and_then(|obj| {
            check_secrets(&obj).map_err(|e| (e.code().as_str().to_string(), Some(e)))?;
            Op::from_object(&obj).map_err(|e| {
                let code = e.code().unwrap_or("entry.bad_op").to_string();
                let op = obj.get("op").and_then(Value::as_str);
                (code, Some(op_failure(e, op)))
            })
        });
        match parsed {
            Ok(op) => ops.push((i + 1, op)),
            Err((code, refusal)) => results.push(OpResult {
                line: i + 1,
                ok: false,
                code: Some(code),
                changed: Vec::new(),
                existing: None,
                unverified: Vec::new(),
                refusal,
            }),
        }
    }
    // A head-checked op takes its node only by its full id, refused before
    // any node is read; the op parser holds the op's own handles to the same
    // rule.
    if ops.iter().any(|(_, op)| op.action.checks_head()) && !entries::op::is_full_id(node_handle) {
        return Err(entry_failure(EntryError::ShortHandle("node".into())));
    }
    // A person's ruling (`for`) is refused inside an agent's turn. The
    // caller's own turn counts, whoever `--as` names: its turn mark, a
    // live turn of the named actor, or a launcher among the calling
    // process's ancestors, as every person check outside the store judges
    // it ([`crate::mail::actor::outside_turns`]); one that can't be ruled
    // out refuses. The store then refuses the op as made inside a turn.
    let in_a_turn = ops.iter().any(|(_, op)| op.delegation.is_some())
        && crate::mail::actor::outside_turns(call, &actor).is_err();
    let open = || self::store(call);
    let mut inputs = inputs(call, &open);
    inputs.turn_marked |= in_a_turn;
    let all_fix = ops
        .iter()
        .all(|(_, op)| matches!(op.action, entries::op::Action::Fix { .. }));
    let preflight = if ops.is_empty() {
        let env = RepoEnv::new(&repo, &inputs)?;
        let (link, _, notes) = op_nodes(&env, node_handle, &ops)?;
        Some((link, notes, Vec::new()))
    } else if all_fix {
        let pre = call.graph()?.open_fix_preflight_store()?;
        let mut env = RepoEnv::new(&repo, &inputs)?;
        let (link, graph_link, mut notes) = op_nodes(&env, node_handle, &ops)?;
        let changes = make_changes(&ops, &actor, class, &link, &graph_link, now);
        let out = match &pre {
            None => Some(
                changes
                    .iter()
                    .map(|c| Ok(Err(absent_fix_refusal(c, &env)?)))
                    .collect::<Result<Vec<_>, GraphError>>()?,
            ),
            Some(pre) => {
                env.set_store(&pre.store);
                pre.store
                    .entry_preflight_fix(&changes, &env)
                    .map_err(entry_failure)?
            }
        };
        out.map(|outcomes| {
            notes.extend(env.take_notes());
            (link, notes, outcomes)
        })
    } else {
        None
    };
    let (link, notes, outcomes) = match preflight {
        Some(done) => done,
        None => {
            let held = self::store(call)?;
            let mut store = self::store(call)?;
            held.set_no_ckpt_on_close(true)
                .map_err(|e| entry_failure(EntryError::Store(e)))?;
            store
                .set_no_ckpt_on_close(true)
                .map_err(|e| entry_failure(EntryError::Store(e)))?;
            let mut env = RepoEnv::new(&repo, &inputs)?;
            env.set_store(&held);
            let (link, graph_link, mut notes) = op_nodes(&env, node_handle, &ops)?;
            let changes = make_changes(&ops, &actor, class, &link, &graph_link, now);
            let outcomes = store
                .entry_apply_each(&changes, &env)
                .map_err(entry_failure)?;
            if outcomes
                .iter()
                .any(|r| r.as_ref().is_ok_and(|a| !a.changed.is_empty()))
            {
                held.set_no_ckpt_on_close(false)
                    .map_err(|e| entry_failure(EntryError::Store(e)))?;
            }
            notes.extend(env.take_notes());
            (link, notes, outcomes)
        }
    };
    for ((line, _), outcome) in ops.iter().zip(outcomes) {
        results.push(match outcome {
            Ok(a) => OpResult {
                line: *line,
                ok: true,
                code: None,
                changed: changed_out(&a),
                existing: a.existing.clone(),
                unverified: unverified_out(&link.id, &a),
                refusal: None,
            },
            Err(e) => {
                if e.code().is_none() {
                    return Err(entry_failure(e));
                }
                OpResult {
                    line: *line,
                    ok: false,
                    code: e.code().map(str::to_string),
                    changed: Vec::new(),
                    existing: None,
                    unverified: Vec::new(),
                    refusal: Some(entry_failure(e)),
                }
            }
        });
    }
    results.sort_by_key(|r| r.line);
    Ok(with_notes(
        UpdateData {
            node: link.id,
            results,
        },
        notes,
    ))
}

fn make_changes<'a>(
    ops: &'a [(usize, Op)],
    actor: &'a str,
    class: Class,
    link: &'a NodeLink,
    graph_link: &'a NodeLink,
    now_ms: u64,
) -> Vec<Change<'a>> {
    ops.iter()
        .map(|(_, op)| Change {
            op,
            actor,
            class,
            node: Some(if op.action.checks_head() {
                graph_link
            } else {
                link
            }),
            message: None,
            turn: None,
            now_ms,
        })
        .collect()
}

fn absent_fix_refusal(c: &Change<'_>, env: &RepoEnv<'_>) -> Result<EntryError, GraphError> {
    if c.class == Class::Person && env.in_turn(c.actor).map_err(entry_failure)? {
        return Ok(EntryError::NotAllowed {
            class: c.class,
            op: "fix".into(),
        });
    }
    let fallback = c.node.map(|n| n.id.clone()).unwrap_or_default();
    let entries::op::Action::Fix {
        entry,
        commits,
        supersede,
        repoint,
        paths,
        ..
    } = &c.op.action
    else {
        return Ok(EntryError::NotFound(fallback));
    };
    if repoint.is_some() && (*supersede || !commits.is_empty() || !paths.is_empty()) {
        return Ok(EntryError::BadOp("repoint".into()));
    }
    let id = match entry.node.as_deref().or(c.op.node.as_deref()) {
        Some(h) => match env.node(h) {
            Ok(n) => n.id,
            Err(e) => return Ok(e),
        },
        None => fallback,
    };
    Ok(EntryError::NotFound(format!("{id}#{}", entry.id)))
}

/// The node `handle` names for `ops`: in this checkout for the ops that
/// don't check the reviewer's head, on the graph authority, by its full id
/// alone, for those that do ([`RepoEnv::resolve_head_checked`]), each read
/// only when an op needs it. The first is the call's node, the second the
/// head-checked ops' (the same link when only one kind is given). A full id
/// names one UUID wherever it's read, so the two never differ.
fn op_nodes(
    env: &RepoEnv<'_>,
    handle: &str,
    ops: &[(usize, Op)],
) -> Result<(NodeLink, NodeLink, Vec<Diagnostic>), GraphError> {
    let graph = ops.iter().any(|(_, op)| op.action.checks_head());
    let local = !graph || ops.iter().any(|(_, op)| !op.action.checks_head());
    let mut notes = Vec::new();
    let mut read = |found: Result<(mdkg_graph::IndexNode, Vec<Diagnostic>), GraphError>| {
        let (node, more) = found?;
        notes.extend(more);
        node_link(&node)
    };
    let there = graph
        .then(|| read(env.resolve_head_checked(handle)))
        .transpose()?;
    let here = match &there {
        Some(t) if !local => t.clone(),
        _ => read(env.resolve(handle))?,
    };
    let there = there.unwrap_or_else(|| here.clone());
    Ok((here, there, notes))
}

/// The field an op command's entry argument fills.
pub fn entry_key(op: &str) -> &'static str {
    match op {
        "req" => "req",
        "review.complete" => "round",
        _ => "entry",
    }
}

/// Whether the ledger op `op` takes the field `field`: what an op
/// command's help lists ([`entries::op::op_fields`]).
pub fn accepts(op: &str, field: &str) -> bool {
    entries::op::op_fields(op).is_some_and(|f| f.contains(&field))
}

/// Narrow the typed request to the ledger operation's accepted and
/// required fields, using the ledger's field contract.
pub(crate) fn mcp_request(name: &str, mut schema: Value) -> Value {
    let command = name.strip_prefix("entry.").expect("entry operation");
    let op = OP_COMMANDS
        .iter()
        .find_map(|(cmd, op)| (*cmd == command).then_some(*op))
        .expect("one-op ledger command");
    let required = entries::op::op_required_fields(op).expect("ledger fields");
    let properties = schema["properties"]
        .as_object_mut()
        .expect("ledger request properties");
    let mut required_keys = vec!["node".to_owned()];
    properties.retain(|key, property| {
        let field = match key.as_str() {
            "entry" => entry_key(op),
            "ref" => "refs",
            "commit" => "commits",
            "path" => "paths",
            key => key,
        };
        if required.contains(&field) {
            required_keys.push(key.clone());
            let property = property.as_object_mut().expect("required field schema");
            property.insert("type".into(), json!("string"));
            property.remove("default");
        }
        key == "node" || accepts(op, field)
    });
    assert_eq!(required_keys.len(), required.len() + 1);
    schema["required"] = json!(required_keys);
    if op == "attest" {
        // The parser attests an existing entry or records a new finding.
        // A new finding needs at least one fix commit. A null optional
        // field is omitted from the ledger object.
        schema["properties"]["commit"]
            .as_object_mut()
            .expect("attestation commit schema")
            .remove("default");
        schema["oneOf"] = json!([
            {"required": ["entry"], "properties": {
                "entry": {"type": "string"}, "title": {"type": "null"},
                "text": {"type": "null"}, "severity": {"type": "null"},
                "anchor": {"type": "null"}
            }},
            {"required": ["title", "commit"], "properties": {
                "entry": {"type": "null"}, "title": {"type": "string"},
                "commit": {"minItems": 1}
            }}
        ]);
    }
    schema
}

/// The op object an op command stands for: only the fields given.
pub fn object_of(op: &str, a: &OpRequest) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("op".into(), op.into());
    let mut put = |k: &str, v: &Option<String>| {
        if let Some(v) = v {
            m.insert(k.into(), v.clone().into());
        }
    };
    put(entry_key(op), &a.entry);
    put("kind", &a.kind);
    put("title", &a.title);
    put("text", &a.text);
    put("severity", &a.severity);
    put("anchor", &a.anchor);
    put("asked_of", &a.asked_of);
    put("slot", &a.slot);
    put("sha", &a.sha);
    put("repoint", &a.repoint);
    put("at", &a.at);
    put("of", &a.of);
    put("to", &a.to);
    put("state", &a.state);
    put("range", &a.range);
    put("verdict", &a.verdict);
    put("for", &a.for_person);
    put("ruling", &a.ruling);
    put("override", &a.override_of);
    let mut list = |k: &str, v: &[String]| {
        if !v.is_empty() {
            m.insert(k.into(), json!(v));
        }
    };
    list("requirement", &a.requirement);
    list("refs", &a.refs);
    list("supersedes", &a.supersedes);
    list("evidence", &a.evidence);
    list("commits", &a.commits);
    list("paths", &a.paths);
    list("confirm_fix_paths", &a.confirm_fix_paths);
    if a.blocking {
        m.insert("blocking".into(), true.into());
    }
    if a.supersede {
        m.insert("supersede".into(), true.into());
    }
    m
}

/// One op command: its op on the node, whose refusal is the command's.
fn one(call: &Call, op: &str, req: &OpRequest) -> Report<UpdateData> {
    let ran = apply(call, &req.node, vec![Ok(object_of(op, req))]).and_then(|r| {
        let notes = r.diagnostics;
        let Some(d) = r.data else {
            return Err(GraphError::failure(
                Code::EntryBadOp,
                "the op gave no result",
            ));
        };
        match d.results.into_iter().next() {
            Some(mut r) if !r.ok => {
                let full = r.refusal.take();
                Err(published(full, &r))
            }
            r => Ok(with_notes(
                UpdateData {
                    node: d.node,
                    results: r.into_iter().collect(),
                },
                notes,
            )),
        }
    });
    report(ran)
}

/// A refused op's diagnostic as the caller sees it: in full, unless any
/// of it (message, hint, path, facts) looks like it holds a credential,
/// as a value the caller passed may (a credential given as `at` is quoted
/// by the unknown-commit refusal). Then only its code goes out.
fn published(refusal: Option<GraphError>, r: &OpResult) -> GraphError {
    refusal
        .filter(|e| {
            let d = &e.diagnostic;
            let texts = [Some(d.message.as_str()), d.hint.as_deref()];
            // The text fields as written, then every field (facts and
            // locations included) as one debug rendering.
            !texts
                .into_iter()
                .flatten()
                .any(crate::credentials::looks_secret)
                && !crate::credentials::looks_secret(&format!("{d:?}"))
        })
        .unwrap_or_else(|| single_refusal(r))
}

fn single_refusal(r: &OpResult) -> GraphError {
    let code = r
        .code
        .as_deref()
        .and_then(Code::parse)
        .unwrap_or(Code::EntryBadOp);
    GraphError::conflict(code, format!("refused: {}", code.as_str()))
}

/// The op commands, each its op on the node named: `entry add` makes an
/// `add`, `entry complete` a `review.complete`, and so on.
macro_rules! op_commands {
    ($($name:ident $command:literal => $op:literal),* $(,)?) => {
        $(
            #[doc = concat!("`entry ", $command, "`: one `", $op, "` op.")]
            pub(crate) fn $name(call: &Call, req: &OpRequest) -> Report<UpdateData> {
                one(call, $op, req)
            }
        )*
        /// Each op command's name under `entry`, with its op.
        pub const OP_COMMANDS: &[(&str, &str)] = &[$(($command, $op)),*];
    };
}

op_commands! {
    add "add" => "add",
    ask "ask" => "ask",
    answer "answer" => "answer",
    decide "decide" => "decide",
    propose "propose" => "propose",
    complete "complete" => "review.complete",
    finding "finding" => "review.finding",
    fix "fix" => "fix",
    verify "verify" => "verify",
    attest "attest" => "attest",
    reopen "reopen" => "reopen",
    reject "reject" => "reject",
    dispute "dispute" => "dispute",
    residual "residual" => "residual",
    duplicate "duplicate" => "duplicate",
    outdated "outdated" => "outdated",
    withdraw "withdraw" => "withdraw",
    close "close" => "close",
    confirm "confirm" => "confirm",
    resolve "resolve" => "resolve",
    r#move "move" => "move",
    req "req" => "req",
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `entry fix --path` reaches the op as `paths`, each Git name literal: a
    /// comma, a glob or a tab is part of it, never a separator.
    #[test]
    fn a_fix_s_paths_reach_the_op_literally() {
        let paths = ["a,b.rs", "src/*.rs", "t\tab.rs"];
        let a: OpRequest = serde_json::from_value(json!({
            "node": "n", "entry": "F1", "sha": "c1", "path": paths,
        }))
        .expect("request");
        let obj = object_of("fix", &a);
        assert_eq!(obj["paths"], json!(paths));
        assert!(Op::from_object(&obj).is_ok());
    }

    #[test]
    fn an_op_request_builds_only_the_fields_it_was_given() {
        let a: OpRequest = serde_json::from_value(json!({
            "node": "n", "entry": "V1", "range": "a1..b2", "verdict": "clean",
        }))
        .expect("request");
        let obj = object_of("review.complete", &a);
        assert_eq!(
            Value::Object(obj.clone()),
            json!({"op": "review.complete", "round": "V1", "range": "a1..b2", "verdict": "clean"})
        );
        assert!(Op::from_object(&obj).is_ok());
        // The CLI's names for the renamed lists, and a flag as text.
        let a: OpRequest = serde_json::from_value(json!({
            "node": "n", "ref": ["a"], "commit": "c1", "blocking": "true", "reason": "why",
        }))
        .expect("request");
        let obj = object_of("add", &a);
        assert_eq!(obj["refs"], json!(["a"]));
        assert_eq!(obj["commits"], json!(["c1"]));
        assert_eq!(obj["blocking"], json!(true));
        assert_eq!(obj["text"], json!("why"));
        assert!(serde_json::from_value::<OpRequest>(json!({"node": "n", "bogus": 1})).is_err());
    }

    #[test]
    fn a_list_request_takes_its_flags_as_text_or_values() {
        let a: ListRequest =
            serde_json::from_value(json!({"node": "t", "blocking": "false"})).expect("one");
        assert_eq!(a.node, ["t"]);
        assert_eq!(a.blocking, Some(false));
        let a: ListRequest =
            serde_json::from_value(json!({"node": ["a", "b"], "all": "true"})).expect("several");
        assert_eq!(a.node, ["a", "b"]);
        assert!(a.all);
        let a: ListRequest = serde_json::from_value(json!({})).expect("none");
        assert_eq!(a.blocking, None);
        assert!(serde_json::from_value::<ListRequest>(json!({"blocking": "maybe"})).is_err());
    }

    /// A refused request value is named by its kind, never echoed, since a
    /// refusal reaches the caller's output and logs and a value may be a
    /// credential.
    #[test]
    fn a_refused_request_value_is_never_echoed() {
        let secret = concat!("sk-", "live-", "0123456789abcdef");
        let refusals = [
            json!({"node": [{"token": secret}]}),
            json!({"node": {"token": secret}}),
            json!({"blocking": secret}),
            json!({"blocking": {"token": secret}}),
            json!({"all": secret}),
            json!({"all": [secret]}),
        ];
        for body in refusals {
            let e = serde_json::from_value::<ListRequest>(body.clone())
                .expect_err("refused")
                .to_string();
            assert!(!e.contains(secret), "{body}: {e}");
        }
        let e = serde_json::from_value::<OpRequest>(
            json!({"node": "n", "ref": [7, secret, {"k": secret}]}),
        )
        .expect_err("refused")
        .to_string();
        assert!(!e.contains(secret), "{e}");
        assert!(e.contains("a number in the list isn't a string"), "{e}");
    }

    #[test]
    fn every_op_command_names_an_op_the_ledger_parses() {
        for (name, op) in OP_COMMANDS {
            assert!(
                entries::op::op_fields(op).is_some(),
                "{name}: {op} isn't a ledger op"
            );
        }
        assert_eq!(OP_COMMANDS.len(), 22);
    }
}
