//! Who may do what, and the checks every op passes first: the actor's
//! class on the node, the transition rules, the bounds on titles, texts
//! and names, and the commits an op cites.

use super::rows::{lease_on, load};
use super::{
    Anchor, Change, Class, Entry, EntryError, EntryRef, Env, NodeFolder, TEXT_MAX, TITLE_MAX,
};
use crate::ledger::{NodeLink, check_entry_id};
use rusqlite::Connection;

/// Which ops each class may make (A27, rule 4's table).
pub(super) fn allowed(class: Class, rule: Rule) -> bool {
    use Class::*;
    match rule {
        Rule::Ask => true,
        Rule::Decide | Rule::Issue => matches!(class, Worker | Reviewer | Person | Coordinator),
        Rule::Review => matches!(class, Reviewer | Person | Coordinator),
        Rule::Fix => matches!(class, Worker | Person | Coordinator),
        Rule::Verify | Rule::Complete => matches!(class, Reviewer | Person),
        Rule::Residual | Rule::Confirm => matches!(class, Person | Coordinator),
    }
}

/// The rows of A27's "Who may do what".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rule {
    /// `ask`, `answer`, `withdraw`, `close` a question: everyone, on
    /// questions asked of them or their own.
    Ask,
    /// `propose`, `decide`, and rejecting a proposal.
    Decide,
    /// `add` an issue, `resolve`, `move`.
    Issue,
    /// `add` a finding, `reopen`, `dispute`, `duplicate`, `outdated`,
    /// `close` a rejected or disputed finding.
    Review,
    /// `fix`, `reject`, `attest` a finding; `attest` an unmet requirement.
    Fix,
    /// `verify`, `req met`, `req unmet`.
    Verify,
    /// `residual`, `req waived`, `done --residual`.
    Residual,
    /// `confirm` a finding its fixer recorded by attesting.
    Confirm,
    /// `review.complete`, by a round's named reviewer.
    Complete,
}

impl Rule {
    pub(super) const ALL: [Self; 9] = [
        Self::Ask,
        Self::Decide,
        Self::Issue,
        Self::Review,
        Self::Fix,
        Self::Verify,
        Self::Residual,
        Self::Confirm,
        Self::Complete,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Decide => "decide",
            Self::Issue => "issue",
            Self::Review => "review",
            Self::Fix => "fix",
            Self::Verify => "verify",
            Self::Residual => "residual",
            Self::Confirm => "confirm",
            Self::Complete => "complete",
        }
    }
}

/// A reviewer's verdict, round completion or verify at `head` is given
/// where `head` is checked out, never from a stale checkout that read other
/// code: refused with [`EntryError::HeadMismatch`] naming both heads. Only
/// the reviewer class is checked; a person may act from anywhere.
pub(super) fn reviewed_here(
    c: &Change<'_>,
    env: &dyn Env,
    entry: impl FnOnce() -> String,
    head: &str,
) -> Result<(), EntryError> {
    // The ops whose nodes the interfaces resolve on the graph authority
    // are exactly those checked here (ROUNDNODE).
    debug_assert!(c.op.action.checks_head(), "{}", c.op.action.name());
    if c.class != Class::Reviewer {
        return Ok(());
    }
    let checkout = env.checkout_head()?;
    if checkout != head {
        return Err(EntryError::HeadMismatch {
            entry: entry(),
            request: head.to_string(),
            checkout,
        });
    }
    Ok(())
}

pub(super) fn check_allowed(class: Class, rule: Rule, op: &str) -> Result<(), EntryError> {
    if allowed(class, rule) {
        Ok(())
    } else {
        Err(EntryError::NotAllowed {
            class,
            op: op.to_string(),
        })
    }
}

pub(super) fn check_title(title: &str) -> Result<(), EntryError> {
    if title.trim().is_empty() || title.len() > TITLE_MAX || title.chars().any(char::is_control) {
        return Err(EntryError::BadText("title"));
    }
    Ok(())
}

pub(super) fn check_text(text: Option<&str>) -> Result<(), EntryError> {
    match text {
        Some(t) if t.len() > TEXT_MAX => Err(EntryError::BadText("text")),
        _ => Ok(()),
    }
}

/// A severity: `blocker`, `major`, `minor`, `info`, or another short
/// lowercase word (the set is open).
pub(super) fn check_severity(s: &str) -> Result<(), EntryError> {
    let ok = (1..=32).contains(&s.len())
        && s.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(EntryError::BadOp("severity".into()))
    }
}

pub(super) fn check_anchor(a: &Anchor) -> Result<(), EntryError> {
    if a.path.is_empty()
        || a.path.len() > 512
        || a.path.chars().any(char::is_control)
        || a.line == Some(0)
    {
        return Err(EntryError::BadOp("anchor".into()));
    }
    Ok(())
}

/// A short name an op stores as given: an actor, a slot.
pub(super) fn check_name(field: &'static str, s: &str) -> Result<(), EntryError> {
    let ok = (1..=200).contains(&s.len())
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-' | b'@' | b'/')
        });
    if ok {
        Ok(())
    } else {
        Err(EntryError::BadOp(field.into()))
    }
}

pub(super) fn check_req_id(id: &str) -> Result<(), EntryError> {
    if id.starts_with('R') && check_entry_id(id).is_ok() {
        Ok(())
    } else {
        Err(EntryError::BadOp("requirement".into()))
    }
}

/// The actor's class on `node` (A27 rule 4, R52), judged in the op's
/// transaction from the definitions [`Env::definitions`] reads now and
/// the lease state this transaction reads: a coordinator on a node whose
/// worker (the owner of its live work lease, else of its most recent)
/// is another agent naming the actor as its `reports_to`, unless the
/// actor holds a live lease on the node itself; its own definition's
/// class everywhere else, and inside a running turn.
pub(crate) fn class_on(
    tx: &Connection,
    c: &Change<'_>,
    env: &dyn Env,
    node: Option<&NodeLink>,
) -> Result<Class, EntryError> {
    class_of(
        tx,
        &Who {
            actor: c.actor,
            class: c.class,
            turn: c.turn,
            now_ms: c.now_ms,
        },
        env,
        node,
    )
}

/// The parts of a [`Change`] its actor's class is judged from.
pub(super) struct Who<'a> {
    pub(super) actor: &'a str,
    pub(super) class: Class,
    pub(super) turn: Option<&'a str>,
    pub(super) now_ms: u64,
}

pub(super) fn class_of(
    tx: &Connection,
    who: &Who<'_>,
    env: &dyn Env,
    node: Option<&NodeLink>,
) -> Result<Class, EntryError> {
    let (base, subordinates) = env
        .definitions(who.actor)?
        .unwrap_or((who.class, Vec::new()));
    let (Some(node), false) = (node, base == Class::Person || subordinates.is_empty()) else {
        return Ok(base);
    };
    let state = crate::store::coordinator_in(tx)?;
    let folder = env.node_folder(node)?;
    let live = |l: &mdkg_coord::Lease| {
        l.confirmed && l.status == mdkg_coord::lease::Status::Active && l.deadline > who.now_ms
    };
    // Unconfirmed leases (a denied claim, an unreconciled offline one)
    // never made anyone the node's worker.
    let leases: Vec<&mdkg_coord::Lease> = state
        .leases()
        .filter(|l| l.confirmed && lease_on(l, node, &folder))
        .collect();
    if leases.iter().any(|l| live(l) && l.owner == who.actor) {
        return Ok(base);
    }
    // Never its own work, wherever its lease is keyed: by the node's id
    // or UUID in any folder, the actor's own live lease, or the actor as
    // the owner of the node's live lease, else of its most recent, makes
    // it no coordinator. A key split from the gate's folder (a checkout
    // that moved the node's file to another workspace folder, or a
    // workspace list that changed since the claim) then only ever takes
    // the class away, never grants it (Terra's code review #10490; A27
    // rule 4, "Never its own work"). Format 0.7 ids carry the node's
    // UUID, so another node matches only through a copied file, the
    // stated UUID residual, and that too refuses.
    if own_work(&state, who.actor, node, who.now_ms) {
        return Ok(base);
    }
    let worker = leases
        .iter()
        .rev()
        .find(|l| live(l))
        .or_else(|| leases.last())
        .map(|l| l.owner.as_str());
    match worker {
        Some(w) if w != who.actor && subordinates.iter().any(|s| s == w) => {
            // A ledger block (`turn` set) is the turn's own channel; the
            // CLI or MCP by an actor with a turn running isn't.
            if who.turn.is_none() && env.in_turn(who.actor)? {
                Ok(base)
            } else {
                Ok(Class::Coordinator)
            }
        }
        _ => Ok(base),
    }
}

/// Whether `node` is `actor`'s own work, wherever its lease is keyed (by
/// the node's id or UUID in any folder): the actor holds a live lease on
/// it, or owns its live lease, else its most recent (A27 rule 4, "Never
/// its own work"). [`class_of`] reads it for a coordinator, and
/// [`replace_round_in`](super::withdraw::replace_round_in) for a routing mailbox's withdrawal.
pub(super) fn own_work(
    state: &mdkg_coord::Coordinator,
    actor: &str,
    node: &NodeLink,
    now_ms: u64,
) -> bool {
    let live = |l: &mdkg_coord::Lease| {
        l.confirmed && l.status == mdkg_coord::lease::Status::Active && l.deadline > now_ms
    };
    let anywhere: Vec<&mdkg_coord::Lease> = state
        .leases()
        .filter(|l| l.confirmed && lease_on(l, node, &NodeFolder::Any))
        .collect();
    let holder = anywhere
        .iter()
        .rev()
        .find(|l| live(l))
        .or_else(|| anywhere.last())
        .map(|l| l.owner.as_str());
    holder == Some(actor) || anywhere.iter().any(|l| live(l) && l.owner == actor)
}

/// The node an op is about: the op's own `node`, else the implied one.
pub(super) fn target(c: &Change<'_>, env: &dyn Env) -> Result<NodeLink, EntryError> {
    match &c.op.node {
        Some(handle) => env.node(handle),
        None => c.node.cloned().ok_or(EntryError::NoNode),
    }
}

/// The node an entry reference names: its own node, else the op's, else
/// the implied one.
pub(super) fn node_of(r: &EntryRef, c: &Change<'_>, env: &dyn Env) -> Result<NodeLink, EntryError> {
    match &r.node {
        Some(handle) => env.node(handle),
        None => target(c, env),
    }
}

pub(super) fn find(
    tx: &Connection,
    r: &EntryRef,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Entry, EntryError> {
    let node = node_of(r, c, env)?;
    load(tx, &node.uuid, &r.id)?
        .ok_or_else(|| EntryError::NotFound(format!("{}#{}", node.id, r.id)))
}

/// Whether `s` is a full commit id as git prints one: 40 (SHA-1) or 64
/// (SHA-256) lowercase hex digits. A review round's range is stored only
/// so (Terra's code review #10220, major 4).
pub(crate) fn full_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `sha` resolved to the full lowercase id of the one commit it names,
/// else [`EntryError::UnknownCommit`].
pub(super) fn full_commit(env: &dyn Env, sha: &str) -> Result<String, EntryError> {
    let full = env.commit(sha)?.to_ascii_lowercase();
    if full_oid(&full) {
        Ok(full)
    } else {
        Err(EntryError::UnknownCommit(sha.into()))
    }
}
