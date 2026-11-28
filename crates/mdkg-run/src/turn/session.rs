//! Which session a turn starts in, and why: a new task starts a fresh
//! harness session (decided 2026-11-13), so a worker never carries one
//! task's conversation into the next.
//!
//! The decision is made once per turn, where the turn already decides
//! whether its saved session can be resumed, and it uses that one path:
//! a turn that starts fresh forgets the saved session, and the harness
//! starts a new one as on any first turn. Nothing here spawns or polls:
//! the agent's held node leases are one in-process coordinator read, and
//! the waking mail's nodes come with the inbox the turn already read.

use serde::{Deserialize, Serialize};

use mdkg_session::mail::Message;

/// The turn started a fresh session because it begins on a task its
/// session hasn't worked.
pub const NEW_TASK: &str = "new_task";
/// The operator asked for a fresh session (`--fresh`): a context-limit
/// rotation restarts the supervisor with it.
pub const ROTATION: &str = "rotation";
/// Two capacity failures in a row on the resumed session
/// (the supervisor's capacity recovery).
pub const CAPACITY: &str = "capacity";
/// No session to resume: the agent's first turn, or a session that was
/// cleared (a changed definition) or can no longer be resumed.
pub const FIRST_TURN: &str = "first_turn";
/// The turn resumed the agent's saved session.
pub const RESUMED: &str = "resumed";

/// Node types that are a unit of work a lane takes: what "a task" means
/// here. Containers (goals, epics, features) and records (decisions,
/// designs) don't start a session.
const TASK_TYPES: &[&str] = &["task", "bug", "spike", "test", "checkpoint"];

/// The task nodes one session has worked, kept with the session id they
/// belong to: a record from another session counts for nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worked {
    pub session: String,
    pub tasks: Vec<String>,
}

/// Whether a node id names a task: its type, the part before the first
/// `-`, is one of [`TASK_TYPES`].
pub fn is_task(node: &str) -> bool {
    node.split_once('-')
        .is_some_and(|(t, _)| TASK_TYPES.contains(&t))
}

/// The task ids among the agent's held node leases, which the coordinator
/// keys `<node folder>#<id>`: bare ids, as mail names nodes, sorted.
pub fn held_tasks(keys: impl Iterator<Item = impl AsRef<str>>) -> Vec<String> {
    let mut tasks: Vec<String> = keys
        .map(|key| {
            let key = key.as_ref();
            key.rsplit_once('#').map_or(key, |(_, id)| id).to_owned()
        })
        .filter(|id| is_task(id))
        .collect();
    tasks.sort();
    tasks.dedup();
    tasks
}

/// The tasks a turn begins on: the tasks the agent holds leases on
/// ([`held_tasks`]), and those named by the mail it's shown from `reports_to` (the actor that
/// assigns its work). Sorted, without repeats.
pub fn begins_on(
    held: &[String],
    messages: &[Message],
    shown: &[String],
    reports_to: &str,
) -> Vec<String> {
    let named = messages
        .iter()
        .filter(|m| m.sender == reports_to && shown.contains(&m.message_id))
        .flat_map(|m| m.nodes.iter());
    let mut tasks: Vec<String> = held
        .iter()
        .chain(named)
        .filter(|n| is_task(n))
        .cloned()
        .collect();
    tasks.sort();
    tasks.dedup();
    tasks
}

/// Whether a turn that would resume `session` begins on a new task: one
/// of `begins` that the session hasn't worked. With no record for this
/// session (one an older build started), the session counts as working
/// what the agent holds now, so only a task the mail names and the agent
/// doesn't hold is new.
pub fn new_task(
    worked: Option<&Worked>,
    session: &str,
    held: &[String],
    begins: &[String],
) -> bool {
    let known: &[String] = match worked {
        Some(w) if w.session == session => &w.tasks,
        _ => held,
    };
    begins.iter().any(|t| !known.contains(t))
}

/// The record after a turn in `session`: what it had worked (if the
/// record is this session's), plus the tasks the turn began on. A task
/// claimed during the turn counts only as the session's first: one that
/// had worked no task and began on none adopts the tasks the agent holds
/// at the turn's end (`held_after`; a supervised turn passes none, since
/// its supervisor starts the claimed task in a turn of its own). A task
/// claimed after another (a worker that finishes one and takes the next)
/// is new, so the next turn starts it in a fresh session.
pub fn worked_after(
    before: Option<&Worked>,
    session: &str,
    begins: &[String],
    held_after: &[String],
) -> Worked {
    let mut tasks: Vec<String> = before
        .filter(|w| w.session == session)
        .map(|w| w.tasks.clone())
        .unwrap_or_default();
    tasks.extend(begins.iter().cloned());
    if tasks.is_empty() {
        tasks.extend(held_after.iter().filter(|n| is_task(n)).cloned());
    }
    tasks.sort();
    tasks.dedup();
    Worked {
        session: session.to_string(),
        tasks,
    }
}

/// The tasks held at a turn's end (`after`) that weren't held at its
/// start (`before`): what the turn claimed. Nothing when either lease read
/// failed, so a failed read never starts a turn.
pub fn claimed(before: Option<&[String]>, after: Option<&[String]>) -> Vec<String> {
    match (before, after) {
        (Some(before), Some(after)) => after
            .iter()
            .filter(|t| !before.contains(t))
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// Why a turn whose saved session is `resumes` (after every check that
/// can forget it) starts where it does: [`RESUMED`] when it resumes, else
/// the reason the caller gave (`fresh`), else [`FIRST_TURN`].
pub fn start_reason(resumes: bool, fresh: Option<&'static str>) -> &'static str {
    if resumes {
        RESUMED
    } else {
        fresh.unwrap_or(FIRST_TURN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "task-01a10000-0000-7000-8000-00000000000a";
    const B: &str = "task-01a10000-0000-7000-8000-000000000001";

    fn msg(id: &str, sender: &str, nodes: &[&str]) -> Message {
        Message {
            message_id: id.into(),
            seq: 1,
            digest: String::new(),
            context_id: None,
            kind: "note".into(),
            sender: sender.into(),
            via: None,
            room: None,
            sent_at: None,
            nodes: nodes.iter().map(|n| n.to_string()).collect(),
            supersedes: Vec::new(),
            parts: Vec::new(),
        }
    }

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_work_items_are_tasks() {
        for t in [
            A,
            "bug-01a10000-0000",
            "spike-1",
            "test-2",
            "checkpoint-3",
            "task-12",
        ] {
            assert!(is_task(t), "{t}");
        }
        for n in [
            "goal-01a10000",
            "epic-1",
            "feat-1",
            "dec-01a10000",
            "edd-1",
            "task",
            "",
        ] {
            assert!(!is_task(n), "{n}");
        }
    }

    #[test]
    fn held_lease_keys_become_bare_task_ids() {
        let keys = v(&[
            &format!(".mdkg#{A}"),
            ".mdkg#goal-01a10000",
            &format!("sub/.mdkg#{B}"),
            &format!(".mdkg#{A}"),
        ]);
        assert_eq!(held_tasks(keys.iter()), v(&[B, A]));
    }

    #[test]
    fn a_turn_begins_on_its_held_tasks_and_those_its_supervisor_names() {
        let messages = [
            msg("m1", "orchestrator", &[A, "dec-01a10000"]),
            // Another sender's node, or mail not shown, doesn't count.
            msg("m2", "k-limit", &[B]),
            msg("m3", "orchestrator", &[B]),
        ];
        let shown = v(&["m1", "m2"]);
        assert_eq!(
            begins_on(&v(&["goal-1", A]), &messages, &shown, "orchestrator"),
            v(&[A])
        );
        assert_eq!(begins_on(&[], &messages, &shown, "k-limit"), v(&[B]));
    }

    #[test]
    fn a_task_the_session_has_not_worked_is_new() {
        let worked = Worked {
            session: "s1".into(),
            tasks: v(&[A]),
        };
        // The same task resumes; a new one, held or named, doesn't.
        assert!(!new_task(Some(&worked), "s1", &v(&[A]), &v(&[A])));
        assert!(!new_task(Some(&worked), "s1", &[], &[]));
        assert!(new_task(Some(&worked), "s1", &v(&[B]), &v(&[B])));
        assert!(new_task(Some(&worked), "s1", &[], &v(&[B])));
        // A session that has worked no task yet takes a fresh one for its
        // first task.
        let none = Worked {
            session: "s1".into(),
            tasks: Vec::new(),
        };
        assert!(new_task(Some(&none), "s1", &v(&[A]), &v(&[A])));
    }

    #[test]
    fn with_no_record_for_the_session_its_held_tasks_are_its_own() {
        let other = Worked {
            session: "s0".into(),
            tasks: v(&[B]),
        };
        for worked in [None, Some(&other)] {
            // Mid-task when the build changed: it resumes.
            assert!(!new_task(worked, "s1", &v(&[A]), &v(&[A])));
            // Named a task it doesn't hold: that's new.
            assert!(new_task(worked, "s1", &[], &v(&[A])));
            assert!(new_task(worked, "s1", &v(&[A]), &v(&[A, B])));
        }
    }

    #[test]
    fn the_record_grows_within_a_session_and_restarts_with_a_new_one() {
        // A session's first task, claimed during the turn, is its own.
        // The decision node isn't a task.
        let first = worked_after(None, "s1", &[], &v(&["dec-1", A]));
        assert_eq!(first.tasks, v(&[A]));
        // A task claimed after it isn't: the next turn starts it fresh.
        let claimed = worked_after(Some(&first), "s1", &v(&[A]), &v(&[A, B]));
        assert_eq!(claimed.tasks, v(&[A]));
        assert!(new_task(Some(&claimed), "s1", &v(&[A, B]), &v(&[A, B])));
        let kept = worked_after(Some(&first), "s1", &v(&[B]), &[]);
        // Sorted: B's id sorts before A's.
        assert_eq!(kept.tasks, v(&[B, A]));
        let next = worked_after(Some(&kept), "s2", &v(&[B]), &[]);
        assert_eq!(
            next,
            Worked {
                session: "s2".into(),
                tasks: v(&[B])
            }
        );
    }

    #[test]
    fn a_turn_claims_the_tasks_it_ends_holding_and_a_failed_read_claims_none() {
        let a = v(&["task-a"]);
        let ab = v(&["task-a", "task-b"]);
        assert_eq!(claimed(Some(&a), Some(&ab)), v(&["task-b"]));
        assert!(claimed(Some(&ab), Some(&ab)).is_empty(), "no claim");
        assert!(claimed(Some(&ab), Some(&a)).is_empty(), "a release");
        assert!(claimed(None, Some(&ab)).is_empty(), "start read failed");
        assert!(claimed(Some(&a), None).is_empty(), "end read failed");
    }

    #[test]
    fn the_start_reason_names_resume_the_callers_reason_or_first_turn() {
        assert_eq!(start_reason(true, Some(ROTATION)), RESUMED);
        assert_eq!(start_reason(false, Some(NEW_TASK)), NEW_TASK);
        assert_eq!(start_reason(false, None), FIRST_TURN);
    }
}
