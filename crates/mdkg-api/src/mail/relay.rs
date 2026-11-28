//! Mail relayed in from another graph, and `msg relay-in` as an
//! operation: one handler every interface runs through its call (the CLI
//! and a linked host), so carrying a message in starts no
//! mdkg process.
//!
//! Whoever carries mail between graphs (the operator, or the sending
//! graph's orchestrator) stores it here as data, not as a body line every
//! reader must parse: the sender is `graph:<graph_id>/<actor>`, which no
//! local name can be (the `graph:` prefix is reserved), and a data part of
//! media type [`MEDIA_TYPE`] records the source graph, its message id, the
//! kind it was sent as and who relayed it. Readers trust that part only on
//! a message whose sender has that form ([`relayed`]).
//!
//! It is stored once per source message: the id is derived from the source
//! graph and message id, so a retry of the same request returns the first
//! message and writes nothing. A relayed message is ordinary mail from then
//! on: it's delivered, wakes and is acked like any other, and a reply to it
//! is local mail.

use std::path::Path;

use crate::Caller;
use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::mail::{self, Message, Outgoing, To};
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::sending::{caller_file, own_graph_id};
use super::{
    SendData, ack_grace_days, actor, check_body, check_message_id, check_new_mailbox,
    check_sent_kind, human_hold_days, mail_error, message_record, read_input, retention,
    turn_active, usage,
};
use crate::Call;
use crate::actor::{
    GRAPH_PREFIX, check_actor, check_mailbox, has_person_prefix, has_prefix, names_another_graph,
};
use crate::op::{failed, one_or_many};

/// The prefix of a relayed message's id: `relay:` and 32 hex digits of
/// the source graph and message id's digest. Reserved: no send or context
/// may use it.
pub const ID_PREFIX: &str = "relay:";

/// The media type of the data part that says where a relayed message came
/// from.
pub const MEDIA_TYPE: &str = "application/vnd.mdkg.relayed+json";

/// Where a relayed message came from (schema only; the data part's
/// `data`, as stored).
#[derive(Debug, Serialize, JsonSchema)]
pub struct Relayed {
    /// The source graph's `graph_id`.
    pub source_graph: String,
    /// The message's id in the source graph.
    pub source_message_id: String,
    /// The kind it was sent as there; differs from the stored kind for a
    /// `receipt` or `fault`, which arrive as `note`.
    pub kind: String,
    /// The local actor that ran `msg relay-in`. Not authenticated: a name,
    /// as every actor is. On a retry by another actor, still the first.
    pub relayed_by: String,
    /// What it refers to in the source graph (`--refs`), as given; left
    /// out when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
}

/// Where `m` was relayed in from: its [`MEDIA_TYPE`] part's data, when its
/// sender is another graph's name. A local message carrying such a part
/// (a forward of a relayed one) isn't relayed.
pub fn relayed(m: &Message) -> Option<Value> {
    if !has_prefix(&m.sender, GRAPH_PREFIX) {
        return None;
    }
    m.parts
        .as_ref()?
        .as_array()?
        .iter()
        .find(|p| p["kind"] == "data" && p["mediaType"] == MEDIA_TYPE)
        .map(|p| p["data"].clone())
}

/// The most `--refs` one message carries, and the longest one.
const MAX_REFS: usize = 64;
const MAX_REF_LEN: usize = 256;

/// Checks the `--refs`: each 1 to [`MAX_REF_LEN`] bytes with no
/// whitespace or control character, and at most [`MAX_REFS`] of them.
fn check_refs(refs: &[String]) -> Result<(), GraphError> {
    if refs.len() > MAX_REFS {
        return Err(usage(
            Code::UsageInvalidArguments,
            format!("at most {MAX_REFS} --refs"),
        ));
    }
    for r in refs {
        if r.is_empty()
            || r.len() > MAX_REF_LEN
            || r.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(usage(
                Code::UsageInvalidArguments,
                "a --refs value isn't a reference",
            )
            .with_hint(format!(
                "a reference is 1 to {MAX_REF_LEN} bytes with no spaces or control characters"
            )));
        }
    }
    Ok(())
}

/// The relayed message's id: [`ID_PREFIX`] and 32 hex digits of the
/// digest of its source graph and message id.
fn relay_id(source_graph: &str, source_id: &str) -> Result<String, GraphError> {
    let digest = mdkg_format::hash::Digest::of_record(
        &json!({"source_graph": source_graph, "source_message_id": source_id}),
    )
    .map_err(|e| usage(Code::UsageInvalidArguments, e.to_string()))?
    .to_string();
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    Ok(format!("{ID_PREFIX}{}", &hex[..32]))
}

/// Refuses a caller inside a turn this graph's launcher started: the
/// launcher ancestry of this coordinator's live turns only. The turn mark
/// isn't read, since a turn in another graph (the sending orchestrator)
/// carries one too, and neither is the caller's name, since two graphs
/// both have an `orchestrator`: the check is given the `graph:` form,
/// which no local turn's actor can be. Like every turn check, a guard
/// rail: a process an agent detaches from its turn isn't caught.
fn outside_own_turns(top: &Path, caller: &Caller, relayed_as: &str) -> Result<(), GraphError> {
    let refuse = || turn_active("msg relay-in is refused inside a turn of this graph");
    let common = mdkg_coord_sqlite::git::common_dir(top).map_err(|_| refuse())?;
    mdkg_session::approval::outside_turn_by_ancestry(
        &common,
        relayed_as,
        &[top],
        caller.marked(),
        caller.pid,
    )
    .map_err(|_| refuse())
}

/// `msg relay-in`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RelayInRequest {
    /// The graph the message comes from: its `graph_id`.
    pub source_graph: String,
    /// The message's id in that graph. With the source graph, it names
    /// this message here, so relaying it again stores nothing new.
    pub source_id: String,
    /// The actor who sent it in that graph; stored as
    /// `graph:<graph_id>/<actor>`.
    pub from: String,
    /// The local mailbox it goes to.
    pub to: String,
    /// The kind it was sent as. `receipt` and `fault` arrive as `note`,
    /// with the original kind recorded; `decision` is refused.
    pub kind: String,
    /// The body's file, as text. A relative path is in the caller's
    /// folder; `-` is stdin.
    pub text_file: String,
    /// Local messages this answers: `to` must have taken part in each, and
    /// the message joins its conversation.
    #[serde(default, deserialize_with = "one_or_many")]
    pub reply_to: Vec<String>,
    /// What the message refers to in its own graph: a node id or any other
    /// reference there, kept as given and never resolved here.
    #[serde(default, deserialize_with = "one_or_many")]
    pub refs: Vec<String>,
}

/// `msg relay-in` on the call's graph, relayed by its actor: the message,
/// marked a duplicate on a retry. Refused inside a turn of this graph.
pub(crate) fn relay_in(call: &Call, req: &RelayInRequest) -> Report<SendData> {
    match relayed_in(call, req) {
        Ok((data, diagnostics)) => Report {
            diagnostics,
            ..Report::ok(data)
        },
        Err(e) => failed(e),
    }
}

fn relayed_in(
    call: &Call,
    req: &RelayInRequest,
) -> Result<(SendData, Vec<mdkg_format::Diagnostic>), GraphError> {
    // A read-only call writes nothing, whoever calls the handler: refused
    // before any store is opened.
    super::reads::refuse_read_only(call)?;
    let lease = crate::leases::inputs::Inputs::of(call)?;
    let repo = lease.repo(call.root())?;
    let mut diagnostics = Vec::new();
    let mut store = lease.store(&repo, &mut diagnostics)?;
    let config = repo.committed_config()?;
    store.set_ack_grace_days(ack_grace_days(&config)?);
    let relayer = actor::name(call);
    let own_graph = own_graph_id(&repo)?;
    // The turn check judges the caller's ancestry and the live turns, not
    // its turn mark: the sending graph's orchestrator carries one too.
    let caller = call
        .caller()
        .map(Caller::unmarked)
        .ok_or_else(|| turn_active("msg relay-in is refused inside a turn of this graph"))?;
    let file = caller_file(call, &req.text_file)?;
    let request = RelayIn {
        source_graph: &req.source_graph,
        source_id: &req.source_id,
        from: &req.from,
        to: &req.to,
        kind: &req.kind,
        body: &file,
        reply_to: &req.reply_to,
        refs: &req.refs,
    };
    let data = stored(
        &mut store,
        &request,
        relayer,
        own_graph.as_deref(),
        &repo.top,
        &caller,
        &config,
        &|| call.now_ms(),
    )?;
    // A crash here, after the message is stored and before the caller
    // hears: a retry returns it.
    call.fault("relayed")?;
    Ok((data, diagnostics))
}

/// One message carried in from another graph (`msg relay-in`).
#[derive(Debug)]
struct RelayIn<'a> {
    /// The graph it comes from: its `graph_id`.
    pub source_graph: &'a str,
    /// Its id in that graph.
    pub source_id: &'a str,
    /// The actor who sent it there.
    pub from: &'a str,
    /// The local mailbox it goes to.
    pub to: &'a str,
    /// The kind it was sent as.
    pub kind: &'a str,
    /// The body's file, as the caller named it (`-`: stdin).
    pub body: &'a Path,
    /// Local messages this answers.
    pub reply_to: &'a [String],
    /// What it refers to in its own graph, kept as given.
    pub refs: &'a [String],
}

/// Stores `a`, relayed by `relayer`, once per source message. `own_graph`
/// is this graph's id; `top` and `caller` judge the turn check. A retry
/// returns the first message, marked a duplicate.
#[allow(clippy::too_many_arguments)]
fn stored(
    store: &mut Store,
    a: &RelayIn<'_>,
    relayer: &str,
    own_graph: Option<&str>,
    top: &Path,
    caller: &Caller,
    config: &Value,
    clock: &dyn Fn() -> u64,
) -> Result<SendData, GraphError> {
    check_actor(relayer)?;

    // The source: another graph, named by its id.
    let source_graph = a.source_graph;
    if mdkg_format::Uuid::parse(source_graph).is_err()
        || source_graph != source_graph.to_ascii_lowercase()
    {
        return Err(usage(Code::MsgBadId, "--source-graph isn't a graph id")
            .with_hint("a graph id is the lowercase UUID in that graph's config (`graph_id`)"));
    }
    if own_graph == Some(source_graph) {
        return Err(usage(Code::MsgBadId, "--source-graph is this graph")
            .with_hint("relay-in takes mail from another graph; send local mail with `msg send`"));
    }
    check_message_id(a.source_id)?;
    let sender = format!("{GRAPH_PREFIX}{source_graph}/{}", a.from);
    outside_own_turns(
        top,
        caller,
        &format!("{GRAPH_PREFIX}{source_graph}/{relayer}"),
    )?;

    // Its sender: an actor of that graph, never a person, and never
    // itself another graph's name.
    check_mailbox(a.from)?;
    if has_person_prefix(a.from) {
        return Err(
            usage(Code::MsgHumanActor, "`--from` can't name a human:* sender").with_hint(
                "a person's word isn't relayed between graphs; send it in their own graph",
            ),
        );
    }
    if names_another_graph(a.from) {
        return Err(
            usage(Code::MsgBadId, "`--from` is already another graph's name")
                .with_hint("name the actor as its own graph knows it"),
        );
    }

    // Its kind: decisions never cross; the kernel's own kinds arrive as
    // notes, since only this graph's mdkg sends them here.
    if a.kind == "decision" {
        return Err(usage(Code::MsgBadKind, "decision mail is never relayed")
            .with_hint("a decision comes from this graph's own delegate, outside a turn"));
    }
    let kind = if mail::RESERVED_KINDS.contains(&a.kind) {
        "note".to_owned()
    } else {
        check_sent_kind(a.kind, relayer, false)?;
        a.kind.to_owned()
    };

    // Its recipient: one local mailbox.
    check_new_mailbox(a.to)?;

    // A reply joins a local conversation only one `--to` took part in.
    // The store admits a reply from a sender in the conversation, which a
    // relayed sender never is here, so the replied messages' other
    // participants stand in for it: none of them is a recipient, so none
    // loses a copy.
    let mut participants = Vec::new();
    for id in a.reply_to {
        check_message_id(id)?;
        let m = store.message(id, clock()).map_err(mail_error)?;
        let took_part =
            |name: &str| m.sender == name || m.deliveries.iter().any(|d| d.mailbox == name);
        if !took_part(a.to) {
            return Err(usage(
                Code::MsgUnknownContext,
                format!("{} took no part in {id}", a.to),
            )
            .with_hint("reply to a message the recipient sent or received"));
        }
        participants.extend(
            std::iter::once(m.sender.clone())
                .chain(m.deliveries.iter().map(|d| d.mailbox.clone()))
                .filter(|p| p != a.to),
        );
    }
    participants.sort();
    participants.dedup();

    check_refs(a.refs)?;
    let text = read_input(a.body, "--text-file")?;
    let mut relayed_data = json!({
        "source_graph": source_graph,
        "source_message_id": a.source_id,
        "kind": a.kind,
        "relayed_by": relayer,
    });
    if !a.refs.is_empty() {
        relayed_data["refs"] = json!(a.refs);
    }
    let parts = json!([
        {"kind": "text", "text": text},
        {"kind": "data", "mediaType": MEDIA_TYPE, "data": relayed_data},
    ]);
    check_body(&parts)?;
    let now = clock();
    let message_id = relay_id(source_graph, a.source_id)?;
    let out = Outgoing {
        message_id: message_id.clone(),
        context_id: None,
        kind,
        sender,
        // No writer: `via` names a mailbox that gets no copy, and the
        // relayer may share its name with the recipient (both graphs'
        // orchestrators). The part records who relayed it.
        via: None,
        sender_mailboxes: participants,
        to: To::Mailboxes(vec![a.to.to_owned()]),
        reference_ids: a.reply_to.to_vec(),
        parts,
        retention: retention(config)?,
        human_hold_days: human_hold_days(config)?,
        now_ms: now,
    };
    let (message, duplicate) = match store.send(&out) {
        Ok(sent) => sent,
        // The store matches a retry by its whole request, which names the
        // relayer and the text. This is idempotent on the source message
        // alone (R3): a retry by another relayer, or with other text,
        // returns the first message and writes nothing.
        Err(mail::MailError::IdReused(_)) => {
            let first = store.message(&message_id, now).map_err(mail_error)?;
            let same = relayed(&first).is_some_and(|r| {
                r["source_graph"] == source_graph && r["source_message_id"] == a.source_id
            });
            if !same {
                return Err(mail_error(mail::MailError::IdReused(message_id)));
            }
            (first, true)
        }
        Err(e) => return Err(mail_error(e)),
    };
    Ok(SendData {
        message: message_record(&message),
        duplicate,
        round: None,
        superseded: Vec::new(),
    })
}
