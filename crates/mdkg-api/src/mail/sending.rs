//! `msg send` as an operation: one handler every interface runs through
//! its call (the CLI, MCP, serve and a linked host). A
//! request takes the CLI's arguments by their long names; the CLI reads
//! its `--text-file` and `--data-file` files itself and gives their
//! contents as `text` and `data`.
//!
//! A review request that names one node and a range opens the node's review
//! round in the send's own transaction, subject to the round cap: a refused
//! round sends nothing.
//!
//! Over MCP, a call is an agent's own (the MCP rules, 2026-10-21): a
//! channel post needs the actor itself to be a member, not a role it
//! holds, and a post to a channel it isn't in, or that doesn't exist, gets
//! one refusal, so neither the channel's existence nor a join hint shows.
//! Over serve, an `Idempotency-Key` is the message's id.

use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::entries::EntryRef;
use mdkg_coord_sqlite::mail::{self, To};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report, Transport};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use super::actor::{self, Outside};
use super::{
    CommittedAgents, MAX_BODY, Send, SendData, ack_grace_days, check_body, check_message_id,
    check_recipient, check_room, check_sent_id, check_sent_kind, ledger_error, mint_id,
    not_an_import, to_another_graph, turn_active, usage,
};
use crate::Call;
use crate::actor::{check_actor, has_person_prefix, is_person, names_another_graph};
use crate::leases::repo::Repo;
use crate::op::{count, failed, list, one_or_many};

/// `msg send`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendRequest {
    /// Post to this channel's members.
    #[serde(default)]
    pub channel: Option<String>,
    /// `channel`'s older name.
    #[serde(default)]
    pub room: Option<String>,
    /// Send to these mailboxes. `Some` of an empty list was given empty,
    /// which no destination is.
    #[serde(default, deserialize_with = "given_list")]
    #[schemars(with = "Option<Vec<String>>")]
    pub to: Option<Vec<String>>,
    /// review_request, findings, resolution, question, decision, handoff,
    /// note or notice.
    pub kind: String,
    /// Decision scope: implement, test, commit, design or review.
    #[serde(default)]
    pub action: Option<String>,
    /// A committed node holding the decision content; required for
    /// decision mail.
    #[serde(default, rename = "ref")]
    pub node_ref: Option<String>,
    /// The message id (minted if left out; pass your own to retry safely).
    #[serde(default)]
    pub id: Option<String>,
    /// The conversation (default: the replied-to message's, else a new one).
    #[serde(default)]
    pub context: Option<String>,
    /// The ids of messages this replies to.
    #[serde(default, deserialize_with = "one_or_many")]
    pub reply_to: Vec<String>,
    /// Text parts, in order.
    #[serde(default, deserialize_with = "one_or_many")]
    pub text: Vec<String>,
    /// Data parts' JSON values, in order. A JSON request gives one: its
    /// `data` is that one part's value, whatever it is, `null` included.
    #[serde(
        default,
        deserialize_with = "one_data",
        serialize_with = "one_data_out",
        skip_serializing_if = "Vec::is_empty"
    )]
    #[schemars(with = "Option<Value>")]
    pub data: Vec<Value>,
    /// Files whose text is a text part each, after `text` (`-`: this
    /// process's stdin): the CLI's `--text-file`, read where the send's
    /// checks reach them, after its destination, sender and ids. A JSON
    /// request names no file.
    #[serde(skip)]
    #[schemars(skip)]
    pub text_files: Vec<std::path::PathBuf>,
    /// Files holding a JSON value each, a data part after `data`'s: the
    /// CLI's `--data-file`, read as `text_files` are.
    #[serde(skip)]
    #[schemars(skip)]
    pub data_files: Vec<std::path::PathBuf>,
    /// URL parts, in order.
    #[serde(default, deserialize_with = "one_or_many")]
    pub url: Vec<String>,
    /// The nodes this message is about: ids, qids or unique prefixes. A
    /// review_request names exactly one, and opens a review round on it
    /// with `range`.
    #[serde(default, deserialize_with = "one_or_many")]
    pub node: Vec<String>,
    /// With `node` on a review_request: the range under review,
    /// `<base>..<sha>`, which the review round records.
    #[serde(default)]
    pub range: Option<String>,
    /// With `node`, `range`, `to` and a stable `id` on a review_request:
    /// withdraw this round (`V<n>` on the node), a routing request's
    /// untaken round over the same range, as this request's round opens in
    /// its place, in one transaction (`review.withdraw`). Only that request's
    /// sole recipient (a mailbox the graph designates for routing) or the
    /// node's coordinator may.
    #[serde(default)]
    pub withdraw_round: Option<String>,
    /// With `withdraw_round`: the id of the request that opened it.
    #[serde(default)]
    pub source_request: Option<String>,
    /// With `withdraw_round`: why, kept on the withdrawal's record.
    #[serde(default)]
    pub withdraw_reason: Option<String>,
    /// With `node` and `range` on a review_request: a verify round, which
    /// judges only the commits after the node's newest closed round and
    /// doesn't count toward the round cap. Accepted only when the range
    /// starts at a closed round's base, its head descends from the newest
    /// closed round's head, and the node's latest round is closed
    /// (`entry.verify_refused` otherwise).
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub verify: bool,
    /// With `node`: add, as the last part, the first node's context pack in
    /// this many tokens.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub pack_budget: Option<u64>,
    /// Messages of the sender's this one replaces.
    #[serde(default, deserialize_with = "one_or_many")]
    pub supersedes: Vec<String>,
    /// Replaces the sender's earlier unacked messages with this slot and
    /// the same first node (or none).
    #[serde(default)]
    pub slot: Option<String>,
}

/// One data part's value: a JSON request's `data`, whatever it is, an
/// explicit `null` included (MCP and serve carried it as a data part);
/// only a request that leaves `data` out has none.
fn one_data<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Value>, D::Error> {
    Ok(vec![Value::deserialize(d)?])
}

/// `data` as a JSON request gives it ([`one_data`]): its one part's
/// value. A request with more than one data part (from more than one
/// `--data-file`, which the send reads itself) has no JSON form.
fn one_data_out<S: serde::Serializer>(data: &[Value], s: S) -> Result<S::Ok, S::Error> {
    use serde::ser::Error as _;
    match data {
        [one] => one.serialize(s),
        _ => Err(S::Error::custom(
            "a JSON request carries one data part; this one has more",
        )),
    }
}

/// A list of names as [`list`] takes it, kept apart from none: `null` is
/// none, and `[]` (or `""`) a list given empty.
fn given_list<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    use serde::de::Error as _;
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(v) => list(v).map(Some).map_err(D::Error::custom),
    }
}

/// `msg send` on the call's graph, as its actor: the message, with the
/// recipient checks' warnings and, for a ranged review request, its
/// round.
pub(crate) fn send(call: &Call, req: &SendRequest) -> Report<SendData> {
    let legacy = req.room.is_some();
    match sent(call, req) {
        Ok((data, diagnostics)) => Report {
            diagnostics,
            ..Report::ok(data)
        },
        Err(e)
            if call.transport() == Transport::Mcp
                && matches!(
                    e.diagnostic.code,
                    Code::RoomUnknown
                        | Code::RoomNotMember
                        | Code::ChannelUnknown
                        | Code::ChannelNotMember
                ) =>
        {
            failed(not_a_member(legacy))
        }
        Err(e) => failed(e),
    }
}

/// The one refusal a post over MCP gets for a channel the actor itself
/// isn't in, whether or not it exists.
fn not_a_member(legacy: bool) -> GraphError {
    let code = if legacy {
        Code::RoomNotMember
    } else {
        Code::ChannelNotMember
    };
    GraphError::conflict(code, "you aren't a member of this channel")
        .with_hint("ask a member to add you")
}

fn sent(call: &Call, req: &SendRequest) -> Result<(SendData, Vec<Diagnostic>), GraphError> {
    // Decision mail relays a person's answer from their own channel: never
    // from an agent's MCP tools, and never over HTTP or a reach transport.
    if req.kind.trim().eq_ignore_ascii_case("decision") {
        match call.transport() {
            Transport::Mcp => {
                return Err(usage(
                    Code::UsageInvalidArguments,
                    "a channel post doesn't send a `decision`: decisions come only from your human's channel",
                ));
            }
            Transport::Http | Transport::Remote => {
                return Err(usage(
                    Code::UsageInvalidArguments,
                    "a decision isn't sent over HTTP or a reach transport: decisions come only from your human's channel",
                ));
            }
            _ => {}
        }
    }
    // Over MCP a post names a node and a range only to withdraw a routing
    // request's round as its replacement opens, whose authority the send
    // checks: an agent's tools open no other review round and bind no other
    // mail to a node, as before.
    if call.transport() == Transport::Mcp
        && (!req.node.is_empty() || req.range.is_some())
        && req.withdraw_round.is_none()
    {
        return Err(usage(
            Code::UsageInvalidArguments,
            "over MCP, `node` and `range` go only with `withdraw_round`: a post opens no other \
             review round",
        )
        .with_hint("send the review request with `msg send --node <id> --range <base>..<sha>`"));
    }
    let channel = check_target_conflict(
        req.channel.as_deref(),
        req.room.as_deref(),
        req.to.is_some(),
    )?;
    let mailboxes = req.to.as_deref().unwrap_or_default();
    if channel.is_none() && mailboxes.is_empty() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "give `channel` or `to`: a send needs somewhere to go",
        ));
    }
    let lease = crate::leases::inputs::Inputs::of(call)?;
    let repo = lease.repo(call.root())?;
    let mut diagnostics = Vec::new();
    // Over MCP a post can't be taken back, so a channel post checks first,
    // before anything else, that the actor itself is a member, not by a
    // role it holds: the send would count the role (the MCP rules,
    // 2026-10-21).
    let mut store = None;
    if call.transport() == Transport::Mcp
        && let Some(room) = channel
    {
        let mut opened = write_store(call, &repo)?;
        if !super::reads::a_member_itself(call, &mut opened, room)? {
            return Err(usage(Code::ChannelNotMember, "not a member"));
        }
        store = Some(opened);
    }
    let to = destination(&repo, channel, mailboxes)?;
    let agents = recipient_agents(&repo, &to)?;
    // A person sends as themselves, unsigned, while no person is enforced
    // here; an agent as itself. A person is the exact lowercase `human:` and
    // a well-formed name: any other human spelling is refused as no actor
    // (`msg.human_actor`).
    let named = actor::name(call);
    if has_person_prefix(named) && !is_person(named) {
        check_actor(named)?;
    }
    let person = actor::human_actor(call)?.map(|(human, _)| human);
    let sender = match &person {
        Some(human) => {
            unsigned_person_send(call, human, &req.kind)?;
            human.clone()
        }
        None => actor::agent(call)?,
    };
    check_sent_kind(&req.kind, &sender, true)?;
    let decision = if req.kind == "decision" {
        let (grant, warnings) = super::decision::grant(
            call,
            &repo,
            &sender,
            req.action.as_deref(),
            req.node_ref.as_deref(),
            !req.reply_to.is_empty(),
        )?;
        diagnostics.extend(warnings);
        Some(grant)
    } else {
        if req.action.is_some() || req.node_ref.is_some() {
            return Err(super::decision::refused(
                "--action and --ref belong only to decision mail",
            )
            .with_hint(
                "use --node <id> to name the node this message is about; omit --action and --ref",
            ));
        }
        None
    };
    if req.kind == "decision" && to_another_graph(&to) {
        return Err(usage(
            Code::MsgBadKind,
            "decision mail never goes to another graph",
        )
        .with_hint("send in the graph the decision binds (--root <graph>), with --to <mailbox> naming a recipient there"));
    }
    if let Some(c) = &req.context {
        check_message_id(c)?;
        not_an_import(c)?;
    }
    for r in &req.reply_to {
        check_message_id(r)?;
    }
    for r in &req.supersedes {
        check_message_id(r)?;
    }
    if let Some(slot) = &req.slot {
        mdkg_coord_sqlite::ledger::check_slot(slot, &sender).map_err(ledger_error)?;
    }
    let mut parts = parts_of(call, req)?;
    if decision.is_some() && parts.as_array().is_some_and(Vec::is_empty) {
        // Keep ordinary body's required-part and purge semantics; this fixed
        // context is not the approval, which lives only in store provenance.
        parts = json!([{"kind": "text", "text": "Delegated decision; see coordinator provenance for the approved action and node version."}]);
    }
    // A review's pack and the terms recorded with its round share the
    // graph lock through the send, including a withdrawal's class check.
    let open_store = || write_store(call, &repo);
    let inputs = crate::entries::ops::inputs(call, &open_store);
    let classes = (req.kind == "review_request" && req.range.is_some())
        .then(|| crate::entries::env::RepoEnv::new(&repo, &inputs))
        .transpose()?;
    let pack_budget = match req.pack_budget {
        Some(budget) => {
            let budget = usize::try_from(budget).unwrap_or(usize::MAX);
            parts = with_pack(call, &repo, req, parts, budget, &mut diagnostics)?;
            Some(budget)
        }
        None => None,
    };
    check_body(&parts)?;
    let now = call.now_ms();
    let message_id = match message_id(call, req)? {
        Some(id) => {
            check_sent_id(&id, &sender)?;
            not_an_import(&id)?;
            id
        }
        None => mint_id(now),
    };
    // The nodes it's about, and a review request's round:
    // refused whole, with nothing sent, before the store is written.
    let (nodes, notes) = crate::entries::judge::send_nodes(&repo, &req.node)?;
    diagnostics.extend(notes);
    if req.range.is_some() && req.kind != "review_request" {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--range belongs only to a review_request",
        )
        .with_hint("use --node <id> without --range to name a node; for a ranged review, use --kind review_request --node <id> --range <base>..<sha>"));
    }
    if req.range.is_some() && nodes.is_empty() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--range needs --node: it names the range of a node's review",
        )
        .with_hint("add --node <id>"));
    }
    if req.verify && (req.kind != "review_request" || req.range.is_none()) {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--verify belongs only to a review_request with --node and --range",
        )
        .with_hint("send the verify round as --kind review_request --node <id> --range <base>..<sha> --verify"));
    }
    let withdraw = withdrawal(call, req)?;
    let mut round = None;
    if req.kind == "review_request" && !nodes.is_empty() {
        if nodes.len() > 1 {
            return Err(usage(
                Code::MsgReviewMultiNode,
                "a review request names exactly one node",
            )
            .with_hint("send one request per node, with one --node <id> in each request"));
        }
        let Some(range) = &req.range else {
            return Err(usage(
                Code::MsgReviewUnranged,
                "a review request with --node needs --range <base>..<sha>",
            )
            .with_hint("give --range <base>..<sha>, or omit --node"));
        };
        let title = parts_title(&parts);
        let committed = repo.committed_config()?;
        let mut opened = crate::git_env::SendRound::new(
            &repo.top,
            &repo.prefix,
            nodes[0].clone(),
            range,
            &title,
        )?
        .with_landing_ref(call.inputs.review_landing_ref.clone())
        .with_routing(super::routing_mailboxes(&committed)?)
        .with_round_cap(super::round_cap(&committed)?);
        if req.verify {
            let mut findings = Vec::new();
            let bad_scope = || {
                usage(
                    Code::UsageInvalidArguments,
                    "verify request data.findings must be an array of local finding IDs (F1, F2, ...)",
                )
            };
            for value in mdkg_coord_sqlite::entries::rounds::finding_scopes(&parts) {
                for item in value.as_array().ok_or_else(bad_scope)? {
                    let id = item.as_str().ok_or_else(bad_scope)?;
                    let entry = EntryRef::parse(id).map_err(|_| bad_scope())?;
                    if entry.node.is_some() || !entry.id.starts_with('F') {
                        return Err(bad_scope());
                    }
                    findings.push(entry.id);
                }
            }
            findings.sort_unstable();
            findings.dedup();
            opened = opened.verifying()?.with_findings(findings);
        }
        if let Some((round, source, reason)) = withdraw.clone() {
            if !matches!(to, To::Mailboxes(_)) {
                return Err(usage(
                    Code::UsageInvalidArguments,
                    "--withdraw-round goes with --to: the replacement names its reviewer",
                ));
            }
            opened = opened.withdrawing(round, source, reason);
        }
        round = Some(opened);
    } else if withdraw.is_some() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--withdraw-round belongs only to a review_request with --node and --range",
        )
        .with_hint("send the replacement as --kind review_request --node <id> --range <base>..<sha> --to <reviewer> --id <id>"));
    }
    let config = repo.committed_config()?;
    if let (Some(opened), Some(env)) = (&mut round, &classes) {
        let (node, notes) = env.resolve_graph_first(&nodes[0].id)?;
        diagnostics.extend(notes);
        opened.pin_requirements(crate::entries::gate::requirement_keys(&node.body));
    }
    let mut store = match store {
        Some(store) => store,
        None => write_store(call, &repo)?,
    };
    store.set_ack_grace_days(ack_grace_days(&config)?);
    if person.is_some() {
        refuse_if_enforced(person_enforced(&store))?;
    }
    let request = Send {
        kind: &req.kind,
        context: req.context.as_deref(),
        reply_to: &req.reply_to,
        supersedes: &req.supersedes,
        slot: req.slot.as_deref(),
        pack_budget,
        classes: classes
            .as_ref()
            .map(|c| c as &dyn mdkg_coord_sqlite::entries::Env),
    };
    let (data, warnings) = super::send(
        &mut store,
        &request,
        message_id,
        sender,
        to,
        agents.as_ref(),
        &config,
        parts,
        nodes,
        decision,
        round.as_mut(),
        now,
    )?;
    diagnostics.extend(warnings);
    Ok((data, diagnostics))
}

/// A review request's withdrawal of a routing request's round, checked as
/// given: `withdraw_round` (`V<n>`) and `source_request` together, a
/// reason within a text's bounds and with no credential in it, and the
/// send's own stable id (`id`, or serve's `Idempotency-Key`) so a retry
/// is the same exchange.
fn withdrawal(
    call: &Call,
    req: &SendRequest,
) -> Result<Option<(String, String, Option<String>)>, GraphError> {
    let (round, source) = match (&req.withdraw_round, &req.source_request) {
        (None, None) => {
            if req.withdraw_reason.is_some() {
                return Err(usage(
                    Code::UsageInvalidArguments,
                    "--withdraw-reason goes only with --withdraw-round",
                ));
            }
            return Ok(None);
        }
        (Some(round), Some(source)) => (round, source),
        _ => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "--withdraw-round and --source-request go together",
            )
            .with_hint("name the round to withdraw (V<n>) and the request that opened it"));
        }
    };
    if req.kind != "review_request" {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--withdraw-round belongs only to a review_request with --node and --range",
        ));
    }
    let round_ok = round.strip_prefix('V').is_some_and(|n| {
        !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
    });
    if !round_ok || round.len() > 12 {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--withdraw-round names a review round on the node, such as V1",
        ));
    }
    check_message_id(source)?;
    if req.id.is_none() && call.idempotency_key().is_none() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--withdraw-round needs the send's own stable --id, so a retry is the same exchange",
        )
        .with_hint("pass --id <id>, and the same one again on a retry"));
    }
    if let Some(reason) = &req.withdraw_reason {
        if reason.trim().is_empty()
            || reason.len() > 4096
            || reason.chars().any(|c| c.is_control() && c != '\n')
        {
            return Err(usage(
                Code::UsageInvalidArguments,
                "--withdraw-reason is 1 to 4096 bytes of text",
            ));
        }
        if crate::credentials::looks_secret(reason) {
            return Err(usage(
                Code::UsageInvalidArguments,
                "--withdraw-reason looks like it holds a credential; nothing was sent",
            ));
        }
    }
    Ok(Some((
        round.clone(),
        source.clone(),
        req.withdraw_reason.clone(),
    )))
}

/// The message's id: the request's, or serve's `Idempotency-Key`, which
/// must then be the same; `None` mints one.
fn message_id(call: &Call, req: &SendRequest) -> Result<Option<String>, GraphError> {
    match (call.idempotency_key(), &req.id) {
        (Some(key), Some(id)) if key != id => Err(usage(
            Code::UsageInvalidArguments,
            "the idempotency key and `id` differ",
        )),
        (Some(key), None) => Ok(Some(key.to_owned())),
        (_, id) => Ok(id.clone()),
    }
}

impl SendRequest {
    /// The request with its files' contents in it: each `--text-file`'s
    /// text after `text`, each `--data-file`'s JSON after `data`, read
    /// here, in this process's folder, and the files gone from it. For a
    /// request a reach transport sends ([`crate::reach`]): the paths are
    /// this machine's, and a JSON request names no file.
    pub fn inlined(self) -> Result<Self, GraphError> {
        self.inlined_for(None)
    }

    /// [`Self::inlined`], validating destination shape and recipients against
    /// `own_graph` before reading `--text-file` / `--data-file` or stdin.
    pub fn inlined_for(mut self, own_graph: Option<&str>) -> Result<Self, GraphError> {
        if let Some(to) = &self.to {
            to.iter().try_for_each(|m| check_recipient(m, own_graph))?;
        }
        let channel = check_target_conflict(
            self.channel.as_deref(),
            self.room.as_deref(),
            self.to.is_some(),
        )?;
        if let Some(room) = channel {
            check_room(room)?;
        } else if self.to.as_deref().unwrap_or_default().is_empty() {
            return Err(usage(
                Code::UsageInvalidArguments,
                "give `channel` or `to`: a send needs somewhere to go",
            ));
        }
        for f in std::mem::take(&mut self.text_files) {
            self.text.push(read_text_input(&f, "--text-file")?);
        }
        for f in std::mem::take(&mut self.data_files) {
            let text = read_input(&f, "--data-file")?;
            self.data.push(serde_json::from_str(&text).map_err(|e| {
                usage(
                    Code::UsageInvalidArguments,
                    format!("a --data-file file isn't JSON: {e}"),
                )
            })?);
        }
        Ok(self)
    }
}

/// Writable store for `StoreOpening::Handler` mail writes: preserves kernel
/// store-error codes (`coord.store_too_new` / `coord.store_upgrade_needed`)
/// and records upgrade notices on the call so they survive later errors.
pub(super) fn write_store(call: &Call, repo: &Repo) -> Result<Store, GraphError> {
    if let Some(error) = call.local_store_failure() {
        return Err(error.clone());
    }
    super::reads::refuse_read_only(call)?;
    let graph = call.graph()?;
    crate::store::unreachable_store(graph.store()?)?;
    let store = super::reads::opened(call, graph.open_store()?)?;
    call.record_store_notices(&store);
    Ok(repo.configure_store(store))
}

pub(super) fn check_target_conflict<'a>(
    channel: Option<&'a str>,
    room: Option<&'a str>,
    has_to: bool,
) -> Result<Option<&'a str>, GraphError> {
    if channel.is_some() && room.is_some() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "`channel` and `room` can't be given together",
        ));
    }
    let ch = channel.or(room);
    if ch.is_some() && has_to {
        return Err(usage(
            Code::UsageInvalidArguments,
            "`channel` and `to` can't be given together",
        ));
    }
    Ok(ch)
}

fn read_io_err(flag: &str, e: impl std::fmt::Display) -> GraphError {
    GraphError::failure(
        Code::IoReadFailed,
        format!("can't read the {flag} file: {e}"),
    )
}

/// Reads raw UTF-8 bytes from `path` (`-` for stdin) verbatim.
pub fn read_input(path: &std::path::Path, flag: &str) -> Result<String, GraphError> {
    if path == std::path::Path::new("-") {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
            .map_err(|e| read_io_err(flag, e))?;
        Ok(s)
    } else {
        std::fs::read_to_string(path).map_err(|e| read_io_err(flag, e))
    }
}

/// Reads raw UTF-8 bytes for a `--text-file` (`-` for stdin, or a regular
/// file) verbatim up to [`MAX_BODY`] bytes without template or shell
/// expansion, refusing non-regular files without blocking.
pub fn read_text_input(path: &std::path::Path, flag: &str) -> Result<String, GraphError> {
    if path == std::path::Path::new("-") {
        read_text_from(std::io::stdin().lock(), flag, MAX_BODY)
    } else {
        read_text_from(open_regular_text_file(path, flag)?, flag, MAX_BODY)
    }
}

fn open_regular_text_file(path: &std::path::Path, flag: &str) -> Result<std::fs::File, GraphError> {
    #[cfg(unix)]
    let file =
        {
            use rustix::fs::{Mode, OFlags, open};
            let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
            std::fs::File::from(open(path, flags, Mode::empty()).map_err(|e| {
                read_io_err(flag, std::io::Error::from_raw_os_error(e.raw_os_error()))
            })?)
        };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).map_err(|e| read_io_err(flag, e))?;
    if !file.metadata().map_err(|e| read_io_err(flag, e))?.is_file() {
        return Err(read_io_err(flag, "not a regular file"));
    }
    Ok(file)
}

fn read_text_from(reader: impl std::io::Read, flag: &str, cap: u64) -> Result<String, GraphError> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    reader
        .take(cap.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| read_io_err(flag, e))?;
    if buf.len() as u64 > cap {
        return Err(usage(
            Code::MsgTooLarge,
            format!("the {flag} input is over the {cap}-byte cap"),
        )
        .with_hint("send a URL or a path instead of the content"));
    }
    String::from_utf8(buf).map_err(|e| read_io_err(flag, e.utf8_error()))
}

/// The request's parts, in the CLI's order: text (`text`, then each text
/// file's), data (`data`, then each data file's), then URLs. A file is
/// read here, after the send's other checks; a typed path is never quoted
/// in an error, the flag is named instead.
fn parts_of(call: &Call, req: &SendRequest) -> Result<Value, GraphError> {
    let mut parts = Vec::new();
    for t in &req.text {
        parts.push(json!({"kind": "text", "text": t}));
    }
    for f in &req.text_files {
        let resolved = caller_file_path(call, f)?;
        parts.push(json!({"kind": "text", "text": read_text_input(&resolved, "--text-file")?}));
    }
    let mut data = req.data.clone();
    for f in &req.data_files {
        let resolved = caller_file_path(call, f)?;
        let text = read_input(&resolved, "--data-file")?;
        data.push(serde_json::from_str(&text).map_err(|e| {
            usage(
                Code::UsageInvalidArguments,
                format!("a --data-file file isn't JSON: {e}"),
            )
        })?);
    }
    for d in data {
        parts.push(json!({"kind": "data", "data": d, "mediaType": "application/json"}));
    }
    for u in &req.url {
        parts.push(json!({"kind": "url", "url": u}));
    }
    Ok(Value::Array(parts))
}

/// A body file a request names, as its caller named it: `-` (the
/// caller's stdin) as it is, an absolute path as it is, and a relative
/// one in the caller's own folder ([`Call::caller_path`]).
pub(super) fn caller_file(call: &Call, path: &str) -> Result<std::path::PathBuf, GraphError> {
    caller_file_path(call, std::path::Path::new(path))
}

fn caller_file_path(call: &Call, path: &std::path::Path) -> Result<std::path::PathBuf, GraphError> {
    if path == std::path::Path::new("-") {
        return Ok(path.to_path_buf());
    }
    call.caller_path_buf(path)
}

/// Pure recipient/member preflight before graph binding or store open.
pub fn preflight_recipients(
    op_name: &str,
    body: &Value,
    actor: Option<&str>,
) -> Result<(), GraphError> {
    let Some(obj) = body.as_object() else {
        return Ok(());
    };
    let check = |field: &str, f: fn(&str) -> Result<(), GraphError>| -> Result<(), GraphError> {
        let items: Vec<&str> = match obj.get(field) {
            Some(Value::String(s)) => s.split(',').collect(),
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .flat_map(|s| s.split(','))
                .collect(),
            _ => return Ok(()),
        };
        items.into_iter().try_for_each(f)
    };
    match op_name {
        "msg.send" | "msg.forward" | "msg.import" => {
            let has = |k: &str| obj.get(k).is_some_and(|v| !v.is_null());
            let has_to = has("to");
            if has_to {
                check("to", |m| check_recipient(m, None))?;
            }
            check_target_conflict(
                has("channel").then_some(""),
                has("room").then_some(""),
                has_to,
            )?;
            Ok(())
        }
        "msg.relay_in" => obj
            .get("to")
            .and_then(Value::as_str)
            .map_or(Ok(()), super::check_new_mailbox),
        "channel.create" | "channel.join" => {
            check("member", super::check_new_mailbox)?;
            if (op_name == "channel.create" || obj.get("member").is_none_or(Value::is_null))
                && let Some(a) = actor
            {
                crate::actor::check_not_flag_shaped(a)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `pack_budget`: the message's parts, then a text part holding the first
/// node's context pack, built now from the sender's graph with `pack`'s
/// own selection and budgeting. The pack carries the node as the sender
/// sees it when sending, not as the recipient's checkout has it. The pack
/// follows at least one part of the sender's own: the store digests those
/// parts and the budget as the request, so a retry is still a duplicate
/// after the graph moves or the body is purged.
fn with_pack(
    call: &Call,
    repo: &Repo,
    req: &SendRequest,
    parts: Value,
    budget: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Value, GraphError> {
    let max = usize::try_from(MAX_BODY / 4).unwrap_or(usize::MAX);
    if !(mdkg_index::pack::MIN_BUDGET..=max).contains(&budget) {
        return Err(usage(
            Code::UsageBadLimit,
            format!(
                "--pack-budget must be {} to {max} tokens",
                mdkg_index::pack::MIN_BUDGET
            ),
        ));
    }
    let Some(handle) = req.node.first() else {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--pack-budget needs --node",
        ));
    };
    let (mut nodes, notes) = crate::entries::judge::send_nodes(repo, std::slice::from_ref(handle))?;
    diagnostics.extend(notes);
    let node = nodes.remove(0).id;
    let mut list = parts.as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        return Err(usage(
            Code::MsgNoParts,
            "a message needs at least one part besides its pack",
        )
        .with_hint("add --text, --text-file, --data-file or --url"));
    }
    let packed = crate::pack::pack(call, &crate::pack::PackRequest::of_node(&node, budget));
    let pack = match (packed.data, packed.failure) {
        (Some(pack), None) => pack,
        (_, failure) => {
            let refusal = packed
                .diagnostics
                .into_iter()
                .find(|d| d.severity == mdkg_format::Severity::Error)
                .unwrap_or_else(|| {
                    Diagnostic::error(Code::CoordStoreFailed, "pack returned no data")
                });
            return Err(GraphError::new(
                failure.unwrap_or(mdkg_graph::ErrorKind::Failure),
                refusal,
            ));
        }
    };
    list.push(json!({
        "kind": "text",
        "text": format!(
            "Context pack of {node} ({} of {budget} tokens), from the sender's graph when this was sent:\n\n{}",
            pack.tokens, pack.markdown
        ),
    }));
    Ok(Value::Array(list))
}

/// A review round's title: the request's first text line, or `review`.
fn parts_title(parts: &Value) -> String {
    parts
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["kind"] == "text")
        .filter_map(|p| p["text"].as_str())
        .flat_map(str::lines)
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("review")
        .to_string()
}

// ------------------------------------------------- where the mail goes

/// This graph's own `graph_id`, from its committed config; `None` for a
/// graph that has none (format 0.6).
pub fn own_graph_id(repo: &Repo) -> Result<Option<String>, GraphError> {
    Ok(repo.committed_config()?["graph_id"]
        .as_str()
        .map(str::to_ascii_lowercase))
}

/// Where new mail goes: `channel`'s members, or the mailboxes `to` names,
/// each a mailbox here or an address in another graph.
pub fn destination(repo: &Repo, channel: Option<&str>, to: &[String]) -> Result<To, GraphError> {
    match channel {
        Some(room) => {
            check_room(room)?;
            Ok(To::Room(room.to_owned()))
        }
        None => {
            let own = if to.iter().any(|m| names_another_graph(m)) {
                own_graph_id(repo)?
            } else {
                None
            };
            for m in to {
                check_recipient(m, own.as_deref())?;
            }
            Ok(To::Mailboxes(to.to_vec()))
        }
    }
}

/// The committed agents, read with the config in one lookup, for mail to
/// mailboxes: call it before anything else reads the config. A channel
/// post doesn't check its members, so it reads none.
pub fn recipient_agents(repo: &Repo, to: &To) -> Result<Option<CommittedAgents>, GraphError> {
    match to {
        To::Mailboxes(_) => committed_agents(repo).map(Some),
        To::Room(_) => Ok(None),
    }
}

/// [`CommittedAgents`], read with the config in [`Repo::committed_config`]'s
/// one lookup (the same object reader, so no further git process) when a
/// send asks before anything reads the config. Read on its own only if the
/// config was already read without them.
fn committed_agents(repo: &Repo) -> Result<CommittedAgents, GraphError> {
    if let Some((_, Some(agents))) = repo.committed.get() {
        return Ok(agents.clone());
    }
    let root = if repo.mode.is_some() {
        &repo.top
    } else {
        &repo.root
    };
    let (config, agents) =
        mdkg_session::orchestration::config_agents_authority_or_absent_checked(root)
            .map_err(mdkg_session::RunError::into_graph_error)?
            .map_or((Value::Null, CommittedAgents::default()), |authority| {
                (authority.config, *authority.agents)
            });
    if repo.committed.get().is_none() {
        let _ = repo.committed.set((config, Some(agents.clone())));
    }
    Ok(agents)
}

// ------------------------------------------------------ a person's mail

/// A person's unsigned send: only as a well-formed lowercase `human:` name
/// (the call's actor checks have already refused a `$MDKG_ACTOR` naming
/// anyone else), of the kinds people and agents send each other, `resolution`
/// (an answer) among them, and never from inside an agent's turn: the turn
/// mark, a live turn's actor and the launcher ancestry ledger decisions
/// check, but not their checkout rule, which would refuse every person send
/// over the socket while any agent works in the served checkout. Like every
/// turn check it's a guard rail, not a boundary: a process an agent detaches
/// from its turn isn't caught, the accepted cost until a person is enforced
/// ([`person_enforced`]).
fn unsigned_person_send(call: &Call, person: &str, kind: &str) -> Result<(), GraphError> {
    let refuse = |message: &str| {
        usage(Code::ApiActorNotAllowed, message).with_hint(
            "send as a person (`--as human:<name>`) from your own shell, outside an \
             agent's turn; an agent sends as itself",
        )
    };
    if !is_person(person) {
        return Err(refuse(
            "a person sends only as a well-formed lowercase human:<name>",
        ));
    }
    if kind == "decision" || mail::RESERVED_KINDS.contains(&kind) {
        return Err(usage(Code::MsgBadKind, "a person doesn't send that kind")
            .with_hint("use --kind question|note|handoff|findings|review_request|resolution"));
    }
    actor::outside_turns(call, person).map_err(|why| match why {
        Outside::Unknown("the coordinator can't be identified") => {
            refuse("msg send can't identify the coordinator")
        }
        Outside::Unknown(_) => refuse("msg send can't identify the working folder"),
        Outside::InATurn => turn_active("a person's mail is refused inside an agent's turn"),
    })
}

/// Whether any person is enforced in this coordinator, so a person's
/// unsigned write is refused. This store schema has no person tables, so
/// none is; person keys make it real (a person's enforcement rows, and a
/// policy file's `require`).
fn person_enforced(_store: &Store) -> bool {
    #[cfg(test)]
    if FORCE_ENFORCED.with(std::cell::Cell::get) {
        return true;
    }
    false
}

#[cfg(test)]
thread_local! {
    /// The test seam: makes [`person_enforced`] answer true.
    static FORCE_ENFORCED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Refuses a person's unsigned write once a person is enforced.
fn refuse_if_enforced(enforced: bool) -> Result<(), GraphError> {
    if enforced {
        return Err(usage(
            Code::PersonProofRequired,
            "a person is enforced in this coordinator, so a person's unsigned mail is refused",
        )
        .with_hint("sign the write with a key registered to that person"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_graph::ErrorKind;
    use serde_json::json;

    /// A JSON request takes MCP's and serve's forms: one text or several,
    /// one data value whatever it is, and comma-separated mailboxes.
    #[test]
    fn a_json_request_takes_each_interface_s_forms() {
        let req: SendRequest = serde_json::from_value(json!({
            "to": "a,b", "kind": "note", "text": "hi", "data": [1, 2],
            "reply_to": "m-1", "ref": "n", "pack_budget": "100",
        }))
        .expect("decodes");
        assert_eq!(req.to, Some(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(req.text, ["hi"]);
        assert_eq!(req.data, [json!([1, 2])], "one data part");
        assert_eq!(req.reply_to, ["m-1"]);
        assert_eq!(req.node_ref.as_deref(), Some("n"));
        assert_eq!(req.pack_budget, Some(100));
        // An explicit `null` is a data part; leaving `data` out is none.
        let null: SendRequest =
            serde_json::from_value(json!({"to": "a", "kind": "note", "data": null})).unwrap();
        assert_eq!(null.data, [Value::Null]);
        let none: SendRequest = serde_json::from_value(json!({"to": "a", "kind": "note"})).unwrap();
        assert!(none.data.is_empty());
        // `to` given empty is kept apart from `to` left out or null.
        let empty: SendRequest =
            serde_json::from_value(json!({"channel": "dev", "to": [], "kind": "note"})).unwrap();
        assert_eq!(empty.to, Some(Vec::new()));
        let unset: SendRequest =
            serde_json::from_value(json!({"channel": "dev", "to": null, "kind": "note"})).unwrap();
        assert_eq!(unset.to, None);
        // No JSON request names a file for the kernel to read.
        assert!(
            serde_json::from_value::<SendRequest>(
                json!({"to": "a", "kind": "note", "text_files": ["/etc/hosts"]})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<SendRequest>(json!({"kind": "note", "colour": 1})).is_err()
        );
        assert!(serde_json::from_value::<SendRequest>(json!({"to": "a"})).is_err());
    }

    /// The enforcement hook: no person is enforced at this store schema, and
    /// once one is, a person's unsigned send is refused with
    /// `person.proof_required` before the store holds anything of it. Sent
    /// through [`send`] in a child process with no turn mark and no
    /// `$MDKG_ACTOR`, so the turn this test may run in doesn't refuse the
    /// send first.
    #[test]
    fn an_enforced_person_s_unsigned_send_is_refused_before_the_store() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-person-enforced-{}",
            mdkg_format::Uuid7::now()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(dir.join(".mdkg/config.json"), "{}\n").unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "git {args:?}");
        };
        crate::test_git::init(&dir, "main");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "c"]);
        let dir = std::fs::canonicalize(&dir).unwrap();
        let home = dir.join(".home");
        std::fs::create_dir(&home).unwrap();
        // The child finds its repository as its folder, marked so: the
        // kernel's code reads no environment variable, its tests included.
        std::fs::write(dir.join(CHILD_MARK), "").unwrap();
        let out = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "mail::sending::tests::a_person_s_send_in_a_child_process",
                "--test-threads=1",
            ])
            .current_dir(&dir)
            .env_remove(mdkg_ops::caller::TURN_MARK)
            .env_remove(mdkg_ops::caller::ACTOR_ENV)
            .env_remove(mdkg_git::TRUSTED_WORKTREE_ENV)
            .env_remove(mdkg_git::TRUSTED_COMMON_DIR_ENV)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("CODEX_HOME", home.join(".codex"))
            .output()
            .expect("child");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("1 passed"), "{out:?}");
        // The child ran in the repository: its send made the store.
        assert!(dir.join(".git/mdkg/coord.sqlite").is_file(), "{out:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Marks the repository the child half runs in, under its git folder.
    const CHILD_MARK: &str = ".git/mdkg-person-send-child";

    /// The child half of the test above, in the folder it was started in;
    /// run alone it has no marked repository to send in, and passes.
    #[test]
    fn a_person_s_send_in_a_child_process() {
        let Some(dir) = std::env::current_dir()
            .ok()
            .filter(|dir| dir.join(CHILD_MARK).is_file())
        else {
            return;
        };
        let op = crate::find("msg.send").expect("send's row");
        let graph = crate::Kernel::new(crate::Options::default())
            .open(&dir, crate::OpenOptions::default())
            .expect("the graph");
        let caller = crate::Caller {
            actor: None,
            ..crate::Caller::this_process()
        };
        let send_as_person = |id: &str| {
            graph
                .call_via(
                    caller.clone(),
                    Some("human:ana".to_string()),
                    Transport::Library,
                    None,
                )
                .expect("a call")
                .run_as::<_, SendData>(
                    op.name,
                    SendRequest {
                        to: Some(vec!["a".into()]),
                        kind: "note".into(),
                        id: Some(id.into()),
                        text: vec!["hi".into()],
                        ..SendRequest::default()
                    },
                )
        };
        let id = |n: u8| format!("01a1aa00-0000-7000-8000-00000000000{n}");
        // Enforced: refused, and nothing of it is stored.
        FORCE_ENFORCED.with(|f| f.set(true));
        let refused = send_as_person(&id(1));
        FORCE_ENFORCED.with(|f| f.set(false));
        assert_eq!(refused.failure, Some(ErrorKind::Usage));
        assert_eq!(
            refused.diagnostics[0].code,
            Code::PersonProofRequired,
            "{:?}",
            refused.diagnostics
        );
        // Not enforced, as at this schema: the same send goes.
        let sent = send_as_person(&id(2));
        assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
        let db = dir.join(".git/mdkg/coord.sqlite");
        let conn =
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("store");
        let mut stmt = conn.prepare("SELECT record FROM log").expect("log");
        let records: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .expect("rows")
            .map(|r| r.expect("row"))
            .collect();
        assert!(!records.iter().any(|r| r.contains(&id(1))), "{records:?}");
        assert!(records.iter().any(|r| r.contains(&id(2))), "{records:?}");
    }
}
