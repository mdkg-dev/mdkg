//! A task claimed inside a turn waits for the next turn (decided
//! 2026-11-14): the turn that claims a task can't work on it, and the
//! supervisor starts the agent's next turn fresh on the claim. One check,
//! for every write that works on a node: `update`, `done`, and the
//! harness hooks' edit and commit guard.
//!
//! A lease was claimed in the running turn when it sits after the actor's
//! active turn lease (`run:<actor>`, which the launcher takes as each turn
//! begins) in the coordinator's lease order. A renewal keeps a lease's
//! place, so a lease held across turns stays before the turn's. A node
//! the agent makes and claims in one turn waits too, as the supervisor
//! starts the next turn on any task a turn claims.

use mdkg_coord::{Coordinator, Lease, Scope, Status};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};

/// The refusal's words, which every interface shows the same.
pub const CLAIMED_IN_TURN: &str = "claimed in this turn; your next turn starts fresh on it";

fn live(l: &Lease, now: u64) -> bool {
    l.confirmed && l.status == Status::Active && l.deadline > now
}

/// Whether `owner` holds a live lease on `scope` at `now`: confirmed,
/// active and unexpired, as a live turn lease is (`agents prepare` asks it
/// of `role:orchestrator`).
pub fn holds_live(state: &Coordinator, owner: &str, scope: &str, now: u64) -> bool {
    state
        .leases()
        .any(|l| l.owner == owner && live(l, now) && l.scope.as_str() == scope)
}

/// The names whose turn lease (`run:<name>`) is live at `now`, in lease
/// order: the turns running in the clone, as the coordinator records them.
pub fn live_turns(state: &Coordinator, now: u64) -> impl Iterator<Item = &str> {
    state
        .leases()
        .filter(move |l| live(l, now))
        .filter_map(|l| l.scope.as_str().strip_prefix("run:"))
}

/// `actor`'s node leases claimed during its running turn, in claim order;
/// none when no turn of `actor`'s is running.
pub fn claimed_in_turn<'a>(state: &'a Coordinator, actor: &str, now: u64) -> Vec<&'a Lease> {
    let turn = format!("run:{actor}");
    let mut in_turn = false;
    let mut found = Vec::new();
    for l in state.leases() {
        if !live(l, now) {
            continue;
        }
        if l.scope.as_str() == turn {
            // A turn isn't re-entrant: only the newest live one counts.
            in_turn = true;
            found.clear();
            continue;
        }
        if in_turn && l.owner == actor && l.node.is_some() {
            found.push(l);
        }
    }
    found
}

/// The bare node id a node lease holds (its key is `<folder>#<id>`).
pub fn node_id(l: &Lease) -> Option<&str> {
    l.node
        .as_deref()
        .map(|k| k.rsplit_once('#').map_or(k, |(_, id)| id))
}

/// Refuses `actor`'s write to `scope` when it holds the node there under a
/// lease claimed in its running turn.
pub fn refuse_in_turn(
    state: &Coordinator,
    actor: &str,
    scope: &Scope,
    now: u64,
) -> Result<(), GraphError> {
    let Some(l) = claimed_in_turn(state, actor, now)
        .into_iter()
        .find(|l| l.scope == *scope)
    else {
        return Ok(());
    };
    let id = node_id(l).unwrap_or(scope.as_str());
    Err(GraphError::new(
        ErrorKind::Conflict,
        Diagnostic::error(
            Code::CoordClaimedInTurn,
            format!("{id} was {CLAIMED_IN_TURN}"),
        )
        .at(scope.to_string(), None)
        .with_hint("end this turn now; work on it in the next"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_coord::Mode;

    const NOW: u64 = 1_000;

    fn claim(c: &mut Coordinator, owner: &str, scope: &str, node: Option<&str>) {
        c.claim_node(owner, &Scope::new(scope), Mode::Exclusive, node, NOW, None)
            .expect("claim");
    }

    fn state() -> Coordinator {
        Coordinator::new(10_000)
    }

    fn ids(c: &Coordinator, actor: &str) -> Vec<String> {
        claimed_in_turn(c, actor, NOW)
            .iter()
            .filter_map(|l| node_id(l).map(String::from))
            .collect()
    }

    /// A task held before the turn began is worked; one claimed after it
    /// isn't, until the next turn.
    #[test]
    fn only_a_claim_after_the_turn_lease_waits() {
        let mut c = state();
        claim(&mut c, "lane", "work/old.md", Some("work#task-old"));
        claim(&mut c, "launcher@run-1", "run:lane", None);
        claim(&mut c, "lane", "work/new.md", Some("work#task-new"));
        claim(&mut c, "lane", "src/lib.rs", None);
        assert_eq!(ids(&c, "lane"), ["task-new"]);
        assert!(refuse_in_turn(&c, "lane", &Scope::new("work/old.md"), NOW).is_ok());
        let e = refuse_in_turn(&c, "lane", &Scope::new("work/new.md"), NOW).unwrap_err();
        assert_eq!(e.diagnostic.code, Code::CoordClaimedInTurn);
        assert!(e.diagnostic.message.contains(CLAIMED_IN_TURN), "{e:?}");
        // Another actor's turn holds nothing back for this one.
        assert!(ids(&c, "other").is_empty());
    }

    /// With no turn running (a person's shell), nothing waits.
    #[test]
    fn no_turn_holds_nothing_back() {
        let mut c = state();
        claim(&mut c, "lane", "work/new.md", Some("work#task-new"));
        assert!(ids(&c, "lane").is_empty());
    }

    /// The next turn's lease comes after the claim, so the task is
    /// worked there.
    #[test]
    fn the_next_turn_works_the_claim() {
        let mut c = state();
        claim(&mut c, "launcher@run-1", "run:lane", None);
        claim(&mut c, "lane", "work/new.md", Some("work#task-new"));
        assert_eq!(ids(&c, "lane"), ["task-new"]);
        let first = c
            .leases()
            .find(|l| l.scope.as_str() == "run:lane")
            .map(|l| l.id.clone())
            .expect("turn");
        c.release("launcher@run-1", &first, NOW).expect("release");
        claim(&mut c, "launcher@run-2", "run:lane", None);
        assert!(ids(&c, "lane").is_empty());
    }
}
