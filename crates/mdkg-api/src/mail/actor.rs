//! Who a mail call acts as, and what it may read: the rules every mail
//! operation applies to its call's actor, whatever interface it came
//! through. An agent acts as itself; a human acks and reads only their own
//! mail, reads threads and leaves channels (the human-actor rules,
//! 2026-10-21); an actor named `graph:*`, which an older build allowed,
//! still reads and acks its own mailboxes; and a person's or the role
//! holder's reads across mailboxes run only outside an agent's turn.
//!
//! The call's actor is the one its interface resolved (the CLI's `--as`,
//! then `$MDKG_ACTOR`, then the worktree's folder name), and its caller is
//! the process the turn checks judge.

use std::path::Path;

use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_ops::Transport;

use super::{check_actor_mailbox, foreign_address, own_human_mailbox, role, turn_active, usage};
use crate::Call;
use crate::actor::{check_actor, has_person_prefix, is_person, names_another_graph};

/// The call's actor: every mail operation acts as someone, so a call
/// naming none is refused before its handler runs ([`Call::run`] and the
/// registry's `needs_actor`).
pub fn name(call: &Call) -> &str {
    call.actor().unwrap_or_default()
}

/// The sole mailbox an MCP caller can read or ack.
pub(super) fn mcp_mailbox(call: &Call) -> Option<&str> {
    (call.transport() == Transport::Mcp).then_some(name(call))
}

/// Resolve an optional mailbox on requests that expose the choice. MCP
/// defaults to the caller's mailbox and refuses any explicit alternative.
pub(super) fn selected_mailbox<'a>(
    call: &'a Call,
    requested: Option<&'a str>,
) -> Result<Option<&'a str>, GraphError> {
    let Some(own) = mcp_mailbox(call) else {
        return Ok(requested);
    };
    if requested.is_some_and(|mailbox| mailbox != own) {
        return Err(GraphError::conflict(
            Code::MsgNotHolder,
            "MCP can act only on deliveries to your own mailbox",
        ));
    }
    Ok(Some(own))
}

/// Whether someone named the call's actor, as the CLI's refusals word it:
/// an actor that is the checkout's folder name, and not the caller's own
/// `$MDKG_ACTOR`, is taken as the CLI's default (a blank `--as` hides the
/// variable). It changes only which message a refused name gets.
fn named(call: &Call) -> bool {
    let actor = name(call);
    let from_caller = call.caller().and_then(|c| c.actor.as_deref()) == Some(actor);
    from_caller || folder_name(call.top()).as_deref() != Some(actor)
}

/// The checkout's folder name: the CLI's default actor, and the worktree
/// an ack by a human records it was made from.
fn folder_name(top: &Path) -> Option<String> {
    top.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// The call's actor as an agent: a reserved name (a human, a role, a turn,
/// another graph's or the launcher's) is refused, as is one that isn't a
/// valid mailbox.
pub fn agent(call: &Call) -> Result<String, GraphError> {
    let actor = name(call);
    check_actor(actor)?;
    check_actor_mailbox(actor, named(call))?;
    Ok(actor.to_owned())
}

/// A human acting for themselves, where that's allowed: acking their own
/// mail, reading their own mailbox, `msg thread`, and leaving a channel.
/// Returns the human's mailbox and the checkout's folder name, recorded
/// on an ack since the actor isn't authenticated; `None` for an agent. A
/// human the caller's `$MDKG_ACTOR` doesn't name is refused: that's
/// someone else speaking for them.
pub fn human_actor(call: &Call) -> Result<Option<(String, String)>, GraphError> {
    let actor = name(call);
    if !has_person_prefix(actor) {
        return Ok(None);
    }
    check_actor_mailbox(actor, named(call))?;
    if let Some(env) = call.caller().and_then(|c| c.actor.as_deref())
        && !env.trim().is_empty()
        && env != actor
    {
        let who = if has_person_prefix(env) {
            "another human"
        } else {
            "the agent"
        };
        return Err(usage(
            Code::MsgHumanActor,
            format!("$MDKG_ACTOR names {who}, which can't act as that human"),
        )
        .with_hint("only the human runs commands as human:<name>, from their own shell"));
    }
    let via = folder_name(call.top()).unwrap_or_else(|| "agent".into());
    Ok(Some((actor.to_owned(), via)))
}

/// An actor named `graph:*`, which an older build allowed: it may still
/// read, ack and leave (as a human may), on its own mailbox and any role
/// it still holds, so mail delivered to it isn't stranded. `None` for any
/// other actor.
pub fn legacy_graph_actor(call: &Call) -> Result<Option<String>, GraphError> {
    let actor = name(call);
    if !names_another_graph(actor) {
        return Ok(None);
    }
    check_actor_mailbox(actor, named(call))?;
    Ok(Some(actor.to_owned()))
}

/// Who reads mail: an agent (or a legacy `graph:*` actor), or a human
/// reading their own mailbox. Mail waiting for another graph is read only
/// by a person outside an agent's turn, and the orchestrator mailbox by
/// its role's holder outside one.
pub fn reader(call: &Call, mailbox: Option<&str>) -> Result<String, GraphError> {
    foreign_reader(call, mailbox)?;
    if let Some((human, _)) = human_actor(call)? {
        own_human_mailbox(&human, mailbox, "reads")?;
        return Ok(human);
    }
    let agent = match legacy_graph_actor(call)? {
        Some(legacy) => legacy,
        None => agent(call)?,
    };
    // The role holder's read of mailbox `orchestrator`: outside an agent's
    // turn; the store checks the lease.
    if role::reads_role_mailbox(&agent, mailbox) {
        role_grant(call, &agent, "reading the orchestrator mailbox by role")?;
    }
    Ok(agent)
}

/// Refuses a read or ack of another graph's address unless a person runs it
/// outside an agent's turn: that mail is waiting to be carried out, and
/// an agent that acked it would drop it.
pub fn foreign_reader(call: &Call, mailbox: Option<&str>) -> Result<(), GraphError> {
    if mailbox.and_then(foreign_address).is_none() {
        return Ok(());
    }
    person_outside_turns(
        call,
        "only a person reads or acks mail waiting for another graph",
        "reading mail waiting for another graph is refused inside an agent's turn",
    )
    .map(drop)
}

/// The person a read across mailboxes runs as, refused unless it is a
/// well-formed lowercase `human:` name run outside an agent's turn: by the
/// turn mark, a live turn's actor and the launcher ancestry, not by the
/// checkout a turn works in, so an agent at work in the same checkout
/// doesn't refuse it. Like every turn check, a guard rail, not a boundary.
pub fn person_outside_turns(
    call: &Call,
    not_a_person: &str,
    in_a_turn: &str,
) -> Result<String, GraphError> {
    let refuse = |message: &str| {
        usage(Code::ApiActorNotAllowed, message).with_hint(
            "run it as a person (`--as human:<name>`) from your own shell, outside an \
             agent's turn; an agent reads its own mail with `msg inbox`",
        )
    };
    let person = human_actor(call)?
        .map(|(human, _)| human)
        .filter(|a| is_person(a));
    let Some(person) = person else {
        return Err(refuse(not_a_person));
    };
    outside_turns(call, &person).map_err(|why| match why {
        Outside::Unknown(what) => refuse(what),
        Outside::InATurn => turn_active(in_a_turn),
    })?;
    Ok(person)
}

/// The turn check every role read makes before the store checks the
/// lease: refused with `run.turn_active` inside an agent's turn (the turn
/// mark, a live turn whose actor is `actor`, or a launcher among the
/// caller's ancestors), as a person's `msg list` is.
pub fn role_grant(call: &Call, actor: &str, what: &str) -> Result<(), GraphError> {
    outside_turns(call, actor)
        .map_err(|_| turn_active(&format!("{what} is refused inside an agent's turn")))
}

/// Why a turn check refused.
#[derive(Debug)]
pub enum Outside {
    /// The coordinator or the caller's folder can't be found: what.
    Unknown(&'static str),
    /// The caller runs inside an agent's turn, or that can't be ruled out.
    InATurn,
}

/// Whether the call's caller runs outside every agent's turn, judged for
/// `actor` by its ancestry, its turn mark and the live turns' records.
pub fn outside_turns(call: &Call, actor: &str) -> Result<(), Outside> {
    let top = call.top();
    let common = mdkg_coord_sqlite::git::common_dir(top)
        .map_err(|_| Outside::Unknown("the coordinator can't be identified"))?;
    let caller = call
        .caller()
        .ok_or(Outside::Unknown("the call names no caller to judge"))?;
    let cwd = caller
        .cwd
        .as_ref()
        .ok_or(Outside::Unknown("the working folder can't be identified"))?;
    mdkg_session::approval::outside_turn_by_ancestry(
        &common,
        actor,
        &[top, cwd],
        caller.marked(),
        caller.pid,
    )
    .map_err(|_| Outside::InATurn)
}
