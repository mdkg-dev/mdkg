//! Opening entries: from an op, or from a question or review request
//! sent by mail.

use super::op::{Action, Op};
use super::reqs::truncate;
use super::rounds::{RoundKind, check_round_cap, check_verify};
use super::rows::{
    bad_transition, insert, load, load_all, next_id, plain, record, stamp, transition,
};
use super::rules::{
    check_anchor, check_name, check_req_id, check_severity, check_text, check_title, find, full_oid,
};
use super::{
    Anchor, Change, Changed, Class, DEFAULT_SEVERITY, Entry, EntryError, EntryRef, Env, Kind, New,
    TITLE_MAX, close,
};
use crate::ledger::NodeLink;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

/// Opens a new entry of `kind` on `node` in `state`, from `new`.
#[allow(clippy::too_many_arguments)]
pub(super) fn open(
    tx: &Connection,
    node: &NodeLink,
    kind: Kind,
    state: &str,
    new: &New,
    refs: Vec<String>,
    extra: Map<String, Value>,
    c: &Change<'_>,
) -> Result<(Entry, Changed), EntryError> {
    check_title(&new.title)?;
    check_text(new.text.as_deref())?;
    let mut data = Map::new();
    data.insert("node".into(), node.id.clone().into());
    data.insert("opened".into(), stamp(c));
    if let Some(a) = &new.anchor {
        check_anchor(a)?;
        data.insert("anchor".into(), a.to_json());
    }
    for r in &new.requirement {
        check_req_id(r)?;
    }
    if !new.requirement.is_empty() {
        data.insert("requirement".into(), json!(new.requirement));
    }
    if let Some(who) = &new.asked_of {
        check_name("asked_of", who)?;
        data.insert("asked_of".into(), who.clone().into());
    }
    if !refs.is_empty() {
        data.insert("refs".into(), json!(refs));
    }
    if let Some(slot) = &new.slot {
        check_name("slot", slot)?;
    }
    data.extend(extra);
    let severity = match (kind, &new.severity) {
        (_, Some(s)) => {
            check_severity(s)?;
            Some(s.clone())
        }
        (Kind::Finding, None) => Some(DEFAULT_SEVERITY.to_string()),
        _ => None,
    };
    let id = next_id(tx, &node.uuid, kind)?;
    let e = Entry {
        node: node.clone(),
        id,
        kind,
        state: state.to_string(),
        severity,
        slot: new.slot.clone(),
        blocking: kind == Kind::Question && new.blocking,
        title: new.title.clone(),
        text: new.text.clone(),
        data,
        opened_ms: c.now_ms,
        updated_ms: c.now_ms,
    };
    insert(tx, &e)?;
    let changed = record(tx, &e, plain("open", None), c)?;
    Ok((e, changed))
}

/// The most evidence one decision carries.
const MAX_EVIDENCE: usize = 32;

/// A decision's evidence, typed, as the `extra` fields [`open`] stores
/// (none when none was given). Each item is one of:
/// - an `http://` or `https://` URL, with a host and no user info;
/// - a commit: 4 to 64 hex digits (the commit resolver's range) that
///   name one, stored as its full SHA;
/// - a repository place, `path` or `path:line`, as an anchor is given.
///
/// A duplicate is kept once. Anything else is refused naming `evidence`.
pub(super) fn evidence(given: &[String], env: &dyn Env) -> Result<Map<String, Value>, EntryError> {
    let mut extra = Map::new();
    if given.is_empty() {
        return Ok(extra);
    }
    let bad = || EntryError::BadOp("evidence".into());
    if given.len() > MAX_EVIDENCE {
        return Err(bad());
    }
    let mut items: Vec<Value> = Vec::new();
    for s in given {
        if s.is_empty() || s.len() > 2048 || s.chars().any(char::is_control) {
            return Err(bad());
        }
        let lower = s.to_ascii_lowercase();
        let after_scheme = ["https://", "http://"]
            .iter()
            .find_map(|scheme| lower.strip_prefix(scheme));
        let item = if let Some(rest) = after_scheme {
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
            if host.is_empty() || host.contains('@') || s.chars().any(char::is_whitespace) {
                return Err(bad());
            }
            json!({"kind": "url", "url": s})
        } else if (4..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            json!({"kind": "commit", "sha": env.commit(s)?})
        } else {
            let a = Anchor::parse(s).ok_or_else(bad)?;
            check_anchor(&a).map_err(|_| bad())?;
            json!({"kind": "anchor", "path": a.path, "line": a.line})
        };
        if !items.contains(&item) {
            items.push(item);
        }
    }
    extra.insert("evidence".into(), Value::Array(items));
    Ok(extra)
}

/// Resolves entry references to `<node-id>#<id>`, each of which must
/// exist.
pub(super) fn ref_paths(
    tx: &Connection,
    refs: &[EntryRef],
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Vec<String>, EntryError> {
    let mut out: Vec<String> = Vec::new();
    for r in refs {
        let path = find(tx, r, c, env)?.path();
        if !out.contains(&path) {
            out.push(path);
        }
    }
    Ok(out)
}

/// The decisions on `node` that `supersedes` names: each must be on
/// the same node and a decision.
pub(super) fn superseded_ids(
    tx: &Connection,
    node: &NodeLink,
    supersedes: &[EntryRef],
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Vec<String>, EntryError> {
    let mut out = Vec::new();
    for r in supersedes {
        let e = find(tx, r, c, env)?;
        if e.node.uuid != node.uuid || e.kind != Kind::Decision {
            return Err(EntryError::BadOp("supersedes".into()));
        }
        if !out.contains(&e.id) {
            out.push(e.id);
        }
    }
    Ok(out)
}

/// Supersedes each named decision by `by` (`accepted` →
/// `superseded`). One that isn't accepted is refused, so nothing lands.
pub(super) fn supersede(
    tx: &Connection,
    node: &NodeLink,
    ids: &[String],
    by: &str,
    c: &Change<'_>,
    out: &mut Vec<Changed>,
) -> Result<(), EntryError> {
    for id in ids {
        let mut old = load(tx, &node.uuid, id)?
            .ok_or_else(|| EntryError::NotFound(format!("{}#{id}", node.id)))?;
        if old.state != "accepted" {
            return Err(bad_transition(&old, "supersede"));
        }
        old.data
            .insert("superseded_by".into(), format!("{}#{by}", node.id).into());
        out.push(transition(
            tx,
            &mut old,
            "superseded",
            plain("supersede", None),
            c,
        )?);
    }
    Ok(())
}

/// Seconds the open finding on `node` that `new` repeats, if any: the repeat records a `second` event, its text kept on the
/// event, and a higher severity raises the finding's; nothing is ever
/// lowered. `None` when `new` repeats none, which then opens. The one
/// path for a reviewer's `add` and an imported reply's findings; an
/// import's second also appends its `provenance` to the finding's
/// `seconds`.
pub(super) fn second_finding(
    tx: &Connection,
    node: &NodeLink,
    new: &New,
    provenance: Option<Value>,
    c: &Change<'_>,
) -> Result<Option<(Entry, Changed)>, EntryError> {
    let Some(mut e) = same_open_finding(tx, node, new)? else {
        return Ok(None);
    };
    check_text(new.text.as_deref())?;
    // An omitted severity is the default, `major`.
    let sev = new.severity.clone().unwrap_or_else(|| "major".into());
    check_severity(&sev)?;
    if close::rank(Some(&sev)) > close::rank(e.severity.as_deref()) {
        e.severity = Some(sev);
    }
    if let Some(p) = provenance {
        match e.data.get_mut("seconds").and_then(Value::as_array_mut) {
            Some(seconds) => seconds.push(p),
            None => {
                e.data.insert("seconds".into(), json!([p]));
            }
        }
    }
    let state = e.state.clone();
    let ch = transition(tx, &mut e, &state, plain("second", new.text.clone()), c)?;
    Ok(Some((e, ch)))
}

/// Whether `actor` opened, reopened or seconded a finding on `round`'s
/// node since the round opened: what backs its findings verdict.
pub(super) fn findings_since(
    tx: &Connection,
    round: &Entry,
    actor: &str,
) -> Result<bool, EntryError> {
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM entry_events
          WHERE node_uuid = ?1 AND entry_id LIKE 'F%' AND actor = ?2
            AND op IN ('open', 'reopen', 'second')
            AND seq > (SELECT MIN(seq) FROM entry_events
                       WHERE node_uuid = ?1 AND entry_id = ?3))",
        params![round.node.uuid, actor, round.id],
        |r| r.get(0),
    )?)
}

/// An open finding on `node` with the same anchor and title, compared by title digest so the comparison is exact.
fn same_open_finding(
    tx: &Connection,
    node: &NodeLink,
    new: &New,
) -> Result<Option<Entry>, EntryError> {
    let anchor = new.anchor.as_ref().map(Anchor::to_json);
    // Only an `open` or `reopened` finding is repeated: a fixed, rejected or
    // disputed one takes a new finding.
    Ok(load_all(tx, &node.uuid)?.into_iter().find(|e| {
        e.kind == Kind::Finding
            && matches!(e.state.as_str(), "open" | "reopened")
            && crate::log::text_digest(&e.title) == crate::log::text_digest(&new.title)
            && e.data.get("anchor").cloned() == anchor
    }))
}

/// Opens a `question` entry from a `question` message sent with `--node`: asked of its recipient, blocking as `--blocking` says.
/// A binding defaulted from leases or inherited by a reply never comes
/// here (R36).
#[allow(clippy::too_many_arguments)]
// The send path calls it with P2's call sites in `mail.rs`.
#[allow(dead_code)]
pub(crate) fn open_question_from_mail_in(
    tx: &Connection,
    node: &NodeLink,
    title: &str,
    asked_of: Option<&str>,
    blocking: bool,
    sender: &str,
    message_id: &str,
    now_ms: u64,
) -> Result<Changed, EntryError> {
    let op = Op {
        node: None,
        action: Action::Add {
            kind: Kind::Question,
            new: New::default(),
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
    let new = New {
        title: truncate(title, TITLE_MAX),
        asked_of: asked_of.map(str::to_string),
        blocking,
        ..New::default()
    };
    Ok(open(
        tx,
        node,
        Kind::Question,
        "open",
        &new,
        Vec::new(),
        Map::new(),
        &c,
    )?
    .1)
}

/// Opens a `review` entry from a `review_request` message sent with
/// `--node` and `--range`: its range (full SHAs, resolved
/// by the caller), and its recipient mailboxes as its reviewers. Only
/// `review.complete` moves it after this, or `review.withdraw` a routing
/// request's round.
///
/// A request whose sole recipient is a mailbox the graph designates for
/// routing ([`Env::routing_mailboxes`]), other than its sender, opens a
/// round marked `routing` with that mailbox; every other round records
/// `routing: null`, so a round opened before the mark (store schema 7)
/// is told apart by having no `routing` at all. `predecessor` is the
/// round a withdrawal replaced with this one ([`replace_round_in`](super::withdraw::replace_round_in)).
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_review_from_mail_in(
    tx: &Connection,
    node: &NodeLink,
    title: &str,
    range: (&str, &str),
    reviewers: &[String],
    sender: &str,
    message_id: &str,
    now_ms: u64,
    anchored: Option<&str>,
    tasks: &BTreeSet<String>,
    kind: RoundKind<'_>,
    predecessor: Option<&str>,
    env: &dyn Env,
) -> Result<Option<Changed>, EntryError> {
    // Stored only as full lowercase commit ids, which the gate's history
    // reads match exactly: callers resolve the range first
    // ([`Store::entry_open_round`]).
    if !full_oid(range.0) || !full_oid(range.1) {
        return Err(EntryError::BadOp(format!(
            "a review round's range must be two full lowercase commit ids, not {}..{}",
            range.0, range.1
        )));
    }
    // One request opens one round, on whichever node opens it first (the
    // send's primary node): a resend, or a second node of the same
    // request, opens nothing more, so a request's expiry notice and its
    // answered state each read one round.
    let opened: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM entries
                        WHERE kind = 'review' AND json_extract(data, '$.request') = ?1)",
        params![message_id],
        |r| r.get(0),
    )?;
    if opened {
        return Ok(None);
    }
    // A graph range (a design node's text) is exempt from the cap; every
    // round is marked, so a graph round never counts as a code round. A
    // verify round is exempt once it meets its conditions, and keeps its
    // mark, so it never counts either.
    let verify = match kind {
        RoundKind::Code => {
            check_round_cap(tx, node, env)?;
            None
        }
        RoundKind::Graph => None,
        RoundKind::Verify | RoundKind::ScopedVerify(_) => Some(check_verify(tx, node, range, env)?),
    };
    let op = Op {
        node: None,
        action: Action::Add {
            kind: Kind::Review,
            new: New::default(),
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
    let new = New {
        title: truncate(title, TITLE_MAX),
        ..New::default()
    };
    let mut extra = Map::new();
    extra.insert("range".into(), json!({"base": range.0, "sha": range.1}));
    extra.insert("reviewers".into(), json!(reviewers));
    extra.insert("completed".into(), json!([]));
    extra.insert("request".into(), message_id.into());
    if let Some(keys) = env.round_requirements() {
        let terms: Map<_, _> = keys
            .iter()
            .map(|k| (k.id.clone(), Value::from(k.digest.clone())))
            .collect();
        extra.insert("requirement_digests".into(), terms.into());
    }
    // The nodes its range's commits name on a `Task:` line, fixed with
    // the range.
    extra.insert("tasks".into(), json!(tasks));
    // [`anchored_in`]'s answer, read by the caller in this transaction.
    extra.insert("anchored".into(), anchored.map_or(Value::Null, Value::from));
    extra.insert("graph".into(), (kind == RoundKind::Graph).into());
    // Only a verify round has the key, so every other round's data stays
    // as before.
    if let Some(verify) = verify {
        extra.insert("verify".into(), verify);
    }
    if let RoundKind::ScopedVerify(findings) = kind {
        extra.insert("scope".into(), json!(findings));
    }
    // The routing designation, judged now from the graph's committed
    // config and kept with the round: never from the message.
    let routing = match reviewers {
        [only] if only != sender && env.routing_mailboxes()?.iter().any(|m| m == only) => {
            Value::from(only.as_str())
        }
        _ => Value::Null,
    };
    extra.insert("routing".into(), routing);
    if let Some(predecessor) = predecessor {
        extra.insert("predecessor".into(), predecessor.into());
    }
    Ok(open(
        tx,
        node,
        Kind::Review,
        "requested",
        &new,
        Vec::new(),
        extra,
        &c,
    )?
    .1
    .into())
}
