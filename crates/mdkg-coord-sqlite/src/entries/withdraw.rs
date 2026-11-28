//! Withdrawing a review round and replacing it with a successor.

use super::op::{Action, Fields, Op};
use super::rounds::{RoundKind, open_round_with};
use super::rows::{load, next_id, plain, transition};
use super::rules::{Who, check_text, class_of, find, own_work};
use super::{Applied, Change, Changed, Class, Entry, EntryError, EntryRef, Env, Kind};
use crate::ledger::{NodeLink, check_entry_id};
use crate::store::StoreError;
use mdkg_format::actor::is_person;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

/// A round [`open_round_in`](super::rounds::open_round_in) opened, and how it's anchored (`main`,
/// `first`, or none: A27 rule 8's anchoring).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundOpened {
    pub changed: Changed,
    pub anchored: Option<&'static str>,
    /// The findings its range's `Fixes:` trailers fixed as it opened.
    pub fixed: Vec<Changed>,
}

/// The source round of a withdraw-and-replace (`review.withdraw`,
/// REVIEWWITHDRAW), as its successor's request names it: the round's id on
/// the node and the request that opened it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WithdrawRound<'a> {
    /// `V<n>`, on the successor's node.
    pub round: &'a str,
    /// The request that opened it.
    pub request: &'a str,
    /// Why, kept on the withdrawal's history event (at most a text's
    /// size). None records the successor's request instead.
    pub reason: Option<&'a str>,
}

/// What [`replace_round_in`] did, or did before (`repeat`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundReplaced {
    /// The withdrawn round, `<node-id>#V<n>`, and its request.
    pub withdrawn: String,
    pub withdrawn_request: String,
    /// The successor, `<node-id>#V<n>`, and how it's anchored.
    pub successor: String,
    pub anchored: Option<String>,
    /// The withdrawal, the successor's open and the fixes its range's
    /// trailers recorded; none on a repeat.
    pub changed: Vec<Changed>,
    /// The same request withdrew the same round before: nothing changed.
    pub repeat: bool,
}

/// The importer's check of a round's disposition, inside its write
/// transaction and before it stores any provenance for a reply: a late
/// reply to a withdrawn round imports nothing (REVIEWWITHDRAW R5). The
/// one guard every import step on a round goes through, a completion from
/// an imported reply's verdict or its findings included.
pub(super) fn importable(round: &Entry) -> Result<(), EntryError> {
    if round.is_withdrawn() {
        return Err(withdrawn_error(round));
    }
    Ok(())
}

/// The most withdrawals `abandon --branch` follows from one round to the
/// round its chain ends at.
pub(super) const WITHDRAW_CHAIN: usize = 64;

/// The refusal of an op on a withdrawn round, naming the request its
/// successor came in.
pub(super) fn withdrawn_error(e: &Entry) -> EntryError {
    EntryError::RoundWithdrawn {
        entry: e.path(),
        successor: e
            .data
            .get("withdrawn")
            .and_then(|w| w.get("successor"))
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// The routing mailbox a round's request went to alone, as its open
/// recorded it: refused for a round opened before rounds were marked
/// (only a coordinator's checked repair withdraws one), for one whose
/// request didn't go to a routing mailbox alone (a named reviewer's
/// assignment, mixed recipients), and for a self-addressed one.
fn routed_to(e: &Entry) -> Result<String, EntryError> {
    let not = |why| EntryError::NotWithdrawable {
        entry: e.path(),
        why,
    };
    let recipient = match e.data.get("routing") {
        None => {
            return Err(not(
                "it was opened before rounds were marked for routing: a coordinator's checked \
                 repair (`review.withdraw` naming its request, recipient, range and successor) \
                 withdraws it",
            ));
        }
        Some(Value::String(m)) => m.clone(),
        Some(_) => return Err(not("its request didn't go to a routing mailbox alone")),
    };
    if e.reviewers() != [recipient.as_str()] {
        return Err(not("its request didn't go to a routing mailbox alone"));
    }
    if e.opened_by() == Some(recipient.as_str()) {
        return Err(not("its request was addressed to its own sender"));
    }
    Ok(recipient)
}

/// Refuses withdrawing `e` unless no review is attributable to it, judged
/// in the write transaction: still `requested`, no completion, no import
/// of a reply, nothing in its history but its open, and no finding or
/// requirement verdict its recipient recorded on the node since it
/// opened. Where attribution is unclear the round stays counted.
fn untaken(tx: &Connection, e: &Entry, recipient: &str) -> Result<(), EntryError> {
    let not = |why| EntryError::NotWithdrawable {
        entry: e.path(),
        why,
    };
    if e.is_abandoned() {
        return Err(not("`abandon --branch` closed it"));
    }
    if e.state != "requested" || !e.completed_by().is_empty() {
        return Err(not("a reviewer answered or completed it"));
    }
    if e.data
        .get("review_imports")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty())
    {
        return Err(not("a reviewer's reply to it was imported"));
    }
    let moved: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM entry_events
                        WHERE node_uuid = ?1 AND entry_id = ?2 AND op != 'open')",
        params![e.node.uuid, e.id],
        |r| r.get(0),
    )?;
    if moved {
        return Err(not("its history records review activity"));
    }
    let acted: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM entry_events
          WHERE node_uuid = ?1 AND actor = ?2
            AND (entry_id LIKE 'F%' OR entry_id LIKE 'R%')
            AND seq > (SELECT MIN(seq) FROM entry_events
                       WHERE node_uuid = ?1 AND entry_id = ?3))",
        params![e.node.uuid, recipient, e.id],
        |r| r.get(0),
    )?;
    if acted {
        return Err(not(
            "its recipient recorded a finding or a requirement verdict on the node since it opened",
        ));
    }
    Ok(())
}

/// Refuses a successor that isn't a named reviewer's round. Each of its
/// recipients must be able to complete it as `review.complete` judges a
/// completion: a local agent whose committed definition is a reviewer, or
/// a person, named directly (never a role mailbox, a worker, another
/// graph's address or an undefined name), and none may be the routing
/// mailbox, the source's sender, the withdrawing actor or any designated
/// routing mailbox. `classes` reads the definitions, in the write
/// transaction; one it can't judge refuses.
fn named_successor(
    source: &Entry,
    recipient: &str,
    reviewers: &[String],
    actor: &str,
    env: &dyn Env,
    classes: &dyn Env,
) -> Result<(), EntryError> {
    let routing = env.routing_mailboxes()?;
    let refused = || EntryError::NotWithdrawable {
        entry: source.path(),
        why: "its successor must go to named local reviewers (committed reviewer agents, or \
              persons), none a routing mailbox, the source's sender or the withdrawing actor",
    };
    if reviewers.is_empty() {
        return Err(refused());
    }
    for r in reviewers {
        if r == recipient
            || Some(r.as_str()) == source.opened_by()
            || r == actor
            || routing.contains(r)
        {
            return Err(refused());
        }
        let completes =
            is_person(r) || matches!(classes.definitions(r)?, Some((Class::Reviewer, _)));
        if !completes {
            return Err(refused());
        }
    }
    Ok(())
}

/// Who may withdraw a routing request's round (REVIEWWITHDRAW R2): its
/// sole recipient, the routing mailbox itself, outside any turn and never
/// on work it holds; or the node's recognized coordinator, judged as
/// [`class_of`] judges one (its reports, the node's leases, its turn). A
/// worker on its own request, a person or anyone else is refused, and
/// none of them gains a reviewer's verdict authority by it.
fn may_withdraw(
    tx: &Connection,
    source: &Entry,
    recipient: &str,
    actor: &str,
    turn: Option<&str>,
    now_ms: u64,
    classes: &dyn Env,
) -> Result<(), EntryError> {
    let who = Who {
        actor,
        class: if is_person(actor) {
            Class::Person
        } else {
            Class::Other
        },
        turn,
        now_ms,
    };
    let class = class_of(tx, &who, classes, Some(&source.node))?;
    let refuse = |why: &str| EntryError::NotAllowed {
        class,
        op: format!("review.withdraw ({why})"),
    };
    if source.opened_by() == Some(actor) {
        return Err(refuse("your own request"));
    }
    if actor == recipient {
        if turn.is_some() || classes.in_turn(actor)? {
            return Err(refuse("inside a turn"));
        }
        if own_work(
            &crate::store::coordinator_in(tx)?,
            actor,
            &source.node,
            now_ms,
        ) {
            return Err(refuse("work you hold"));
        }
        return Ok(());
    }
    if class == Class::Coordinator {
        return Ok(());
    }
    Err(refuse(
        "only the routing mailbox it went to, or the node's coordinator",
    ))
}

/// Closes `source` with the `withdrawn` disposition (`review.withdraw`):
/// who, when, the successor's request and round, and whether a repair
/// did it; its opener, recipients, range, request and empty completions
/// stay as they were.
fn withdraw_in(
    tx: &Connection,
    source: &mut Entry,
    successor_request: &str,
    successor_round: &str,
    repair: bool,
    reason: Option<&str>,
    c: &Change<'_>,
) -> Result<Changed, EntryError> {
    check_text(reason)?;
    source.data.insert(
        "withdrawn".into(),
        json!({
            "by": c.actor, "at": c.now_ms, "successor": successor_request,
            "successor_round": successor_round, "repair": repair,
        }),
    );
    let note = reason.map_or_else(
        || format!("replaced by the round request {successor_request} opens"),
        str::to_string,
    );
    transition(
        tx,
        source,
        "closed",
        plain("review.withdraw", Some(note)),
        c,
    )
}

/// Withdraws a routing request's untaken round and opens its named
/// reviewer's round in its place, inside the caller's transaction (the
/// successor's send, so the two and the message commit together or not at
/// all; REVIEWWITHDRAW). The source and successor are on `node` over the
/// same resolved range; the successor's request is `message_id`, fresh,
/// from `sender` (the withdrawing actor) to `reviewers`. The source is
/// withdrawn before the round cap checks the successor, so a node holding
/// a real review and a placeholder can take the replacement.
///
/// `env` is the send's own (commits, anchoring, the routing designation);
/// `classes` judges who may withdraw ([`Env::definitions`], leases and
/// turns). The same request withdrawing the same round again returns the
/// first receipt with nothing changed; a withdrawn round named by any
/// other request is [`EntryError::RoundWithdrawn`].
#[allow(clippy::too_many_arguments)]
pub fn replace_round_in(
    tx: &Connection,
    node: &NodeLink,
    title: &str,
    range: (&str, &str),
    reviewers: &[String],
    sender: &str,
    message_id: &str,
    now_ms: u64,
    kind: RoundKind,
    withdraw: &WithdrawRound<'_>,
    env: &dyn Env,
    classes: &dyn Env,
) -> Result<RoundReplaced, EntryError> {
    crate::store::check_mail_schema(tx)?;
    if !withdraw.round.starts_with('V') || check_entry_id(withdraw.round).is_err() {
        return Err(EntryError::BadOp("withdraw_round".into()));
    }
    let mut source = load(tx, &node.uuid, withdraw.round)?
        .ok_or_else(|| EntryError::NotFound(format!("{}#{}", node.id, withdraw.round)))?;
    let not = |e: &Entry, why| EntryError::NotWithdrawable {
        entry: e.path(),
        why,
    };
    if source.kind != Kind::Review || source.get_str("request") != Some(withdraw.request) {
        return Err(not(&source, "that request didn't open it"));
    }
    if source.is_withdrawn() {
        let w = &source.data["withdrawn"];
        let round = w.get("successor_round").and_then(Value::as_str);
        if w.get("successor").and_then(Value::as_str) == Some(message_id)
            && let Some(successor) = round
                .map(|id| load(tx, &node.uuid, id))
                .transpose()?
                .flatten()
            && successor.get_str("request") == Some(message_id)
        {
            return Ok(RoundReplaced {
                withdrawn: source.path(),
                withdrawn_request: withdraw.request.to_string(),
                successor: successor.path(),
                anchored: successor.get_str("anchored").map(str::to_string),
                changed: Vec::new(),
                repeat: true,
            });
        }
        return Err(withdrawn_error(&source));
    }
    let recipient = routed_to(&source)?;
    untaken(tx, &source, &recipient)?;
    if source.range() != Some((range.0.to_string(), range.1.to_string())) {
        return Err(not(&source, "its successor must review its own range"));
    }
    if message_id == withdraw.request {
        return Err(not(&source, "its successor needs a request of its own"));
    }
    named_successor(&source, &recipient, reviewers, sender, env, classes)?;
    may_withdraw(tx, &source, &recipient, sender, None, now_ms, classes)?;
    let successor_round = next_id(tx, &node.uuid, Kind::Review)?;
    // A placeholder op, as `abandon --branch` makes one: the step names
    // the op.
    let op = Op {
        node: None,
        action: Action::Close {
            entry: EntryRef {
                node: None,
                id: source.id.clone(),
            },
        },
        delegation: None,
    };
    let c = Change {
        op: &op,
        actor: sender,
        class: Class::Other,
        node: Some(node),
        message: Some(message_id),
        turn: None,
        now_ms,
    };
    let mut changed = vec![withdraw_in(
        tx,
        &mut source,
        message_id,
        &successor_round,
        false,
        withdraw.reason,
        &c,
    )?];
    let Some(opened) = open_round_with(
        tx,
        node,
        title,
        range,
        reviewers,
        sender,
        message_id,
        now_ms,
        kind,
        Some(&source.path()),
        env,
    )?
    else {
        return Err(not(
            &source,
            "its successor's request already opened a round",
        ));
    };
    if opened.changed.id != successor_round {
        return Err(EntryError::Store(StoreError::BadMeta(format!(
            "the successor of {} opened as {}, not {successor_round}",
            source.path(),
            opened.changed.id
        ))));
    }
    let successor = opened.changed.path();
    changed.push(opened.changed);
    changed.extend(opened.fixed);
    Ok(RoundReplaced {
        withdrawn: source.path(),
        withdrawn_request: withdraw.request.to_string(),
        successor,
        anchored: opened.anchored.map(str::to_string),
        changed,
        repeat: false,
    })
}

/// `review.withdraw` as a coordinator's repair of a round opened before
/// rounds were marked for routing (store schema 7): one round at a time,
/// with its request, its sole recipient (a mailbox the graph designates
/// for routing now), its range and its successor (a later round on the
/// node over the same range, for a named reviewer) each named and checked,
/// never inferred from a mailbox's name. The source closes `withdrawn`,
/// and the successor records it as its predecessor (`review.link`). The
/// same repair again changes nothing.
#[allow(clippy::too_many_arguments)]
pub(super) fn repair_withdraw(
    tx: &Connection,
    c: &Change<'_>,
    env: &dyn Env,
    round: &EntryRef,
    request: &str,
    recipient: &str,
    range: &str,
    successor: &EntryRef,
    text: Option<&str>,
) -> Result<Applied, EntryError> {
    if c.class != Class::Coordinator || c.turn.is_some() || env.in_turn(c.actor)? {
        return Err(EntryError::NotAllowed {
            class: c.class,
            op: "review.withdraw (a repair is a coordinator's, outside any turn)".into(),
        });
    }
    let mut source = find(tx, round, c, env)?;
    let mut next = find(tx, successor, c, env)?;
    let not = |e: &Entry, why| EntryError::NotWithdrawable {
        entry: e.path(),
        why,
    };
    if source.kind != Kind::Review || next.kind != Kind::Review {
        return Err(not(&source, "a repair names two review rounds"));
    }
    if source.is_withdrawn() {
        let w = &source.data["withdrawn"];
        if w.get("successor_round").and_then(Value::as_str) == Some(next.id.as_str())
            && next.node.uuid == source.node.uuid
        {
            return Ok(Applied {
                changed: Vec::new(),
                existing: Some(source.path()),
                unverified: Vec::new(),
            });
        }
        return Err(withdrawn_error(&source));
    }
    if source.data.contains_key("routing") {
        return Err(not(
            &source,
            "it was opened with its routing judged: it is withdrawn only as its successor's \
             request is sent",
        ));
    }
    if source.get_str("request") != Some(request) {
        return Err(not(&source, "that request didn't open it"));
    }
    if source.reviewers() != [recipient] || !env.routing_mailboxes()?.iter().any(|m| m == recipient)
    {
        return Err(not(
            &source,
            "its request didn't go to that recipient alone, or the graph doesn't designate it \
             for routing",
        ));
    }
    if source.opened_by() == Some(recipient) || source.opened_by() == Some(c.actor) {
        return Err(not(
            &source,
            "its request was addressed to its own sender, or is yours",
        ));
    }
    let (base, head) = range
        .split_once("..")
        .filter(|(b, h)| !b.is_empty() && !h.is_empty() && !h.starts_with('.'))
        .ok_or_else(|| Fields::bad("range"))?;
    let named = (env.commit(base)?, env.commit(head)?);
    if source.range().as_ref() != Some(&named) || next.range().as_ref() != Some(&named) {
        return Err(EntryError::RangeMismatch {
            entry: source.path(),
        });
    }
    untaken(tx, &source, recipient)?;
    let number = |e: &Entry| e.id[1..].parse::<u64>().unwrap_or(0);
    if next.node.uuid != source.node.uuid
        || number(&next) <= number(&source)
        || next.get_str("request") == source.get_str("request")
        || next.is_withdrawn()
        || next.is_abandoned()
        || next.data.get("predecessor").is_some_and(|p| !p.is_null())
    {
        return Err(not(
            &source,
            "its successor must be a later round on its node, neither withdrawn, abandoned nor \
             another's successor",
        ));
    }
    named_successor(&source, recipient, &next.reviewers(), c.actor, env, env)?;
    let next_request = next.get_str("request").unwrap_or_default().to_string();
    let mut changed = vec![withdraw_in(
        tx,
        &mut source,
        &next_request,
        &next.id,
        true,
        text,
        c,
    )?];
    next.data.insert("predecessor".into(), source.path().into());
    let state = next.state.clone();
    changed.push(transition(
        tx,
        &mut next,
        &state,
        plain("review.link", None),
        c,
    )?);
    Ok(Applied {
        changed,
        existing: None,
        unverified: Vec::new(),
    })
}
