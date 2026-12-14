//! The ledger's failures as diagnostics: one mapping, whichever interface
//! an entry op or a send's review round came through.

pub mod batch;
pub mod env;
pub mod gate;
pub mod judge;
pub mod ledger;
pub mod ops;
pub mod records;
pub mod settling;

use mdkg_coord_sqlite::entries::EntryError;
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;

use crate::shown::shown_path;
use crate::store::store_error;

/// Why classes and node folders fail closed in checkout mode with no graph
/// checkout recorded.
pub const NO_GRAPH: &str = "no graph ref or registered graph checkout";

pub fn entry_failure(e: EntryError) -> GraphError {
    op_failure(e, None)
}

/// [`entry_failure`] for an op object that `op` names, so a refused field
/// can say what that op takes.
pub fn op_failure(e: EntryError, op: Option<&str>) -> GraphError {
    let message = e.to_string();
    let Some(code) = e.code().and_then(Code::parse) else {
        return match e {
            EntryError::Store(s) => store_error(s),
            _ => GraphError::failure(Code::EntryGit, message),
        };
    };
    match e {
        EntryError::NotFound(_) | EntryError::NodeNotFound(_) => {
            GraphError::not_found(code, message)
        }
        EntryError::Unclassed(why) if why == NO_GRAPH => GraphError::conflict(code, message)
            .with_hint(format!(
                "agent classes come from the graph ref, or a registered graph checkout, never \
                 this checkout's HEAD: run `{} install`, or act as a person (`--as human:<name>`) \
                 outside a turn",
                BIN
            )),
        EntryError::Unclassed(_) => GraphError::conflict(code, message).with_hint(
            "classes come from the agent definitions committed on the graph ref (or the \
             registered graph checkout), as git objects: commit them there, keep each running \
             agent's launcher spec in step with them, and retry",
        ),
        // Refusals on the ledger's current state, never a misused command.
        // How to go on: who may act, as the class table says.
        EntryError::NotAllowed { op, .. } => {
            GraphError::conflict(code, message).with_hint(class_refusal_hint(&op))
        }
        EntryError::RoundCapNeedsPerson => GraphError::conflict(code, message).with_hint(
            "the node's coordinator can record a person's ruling outside any turn with \
             `--for human:<name> --ruling \"<the person's words>\"`",
        ),
        EntryError::NotAllowedOnNode { op, context, .. } => {
            let holder = |actor: Option<&str>| match actor {
                Some(actor) => format!("`{}`", shown_path(actor)),
                None => "none".to_string(),
            };
            GraphError::conflict(code, message).with_hint(format!(
                "node `{}`; live holder: {}; most recent worker: {}. {}",
                shown_path(&context.node),
                holder(context.live_holder.as_deref()),
                holder(context.most_recent_worker.as_deref()),
                class_refusal_hint(&op),
            ))
        }
        EntryError::BadTransition { .. }
        | EntryError::StaleRequirement { .. }
        | EntryError::FixAfterRange { .. }
        | EntryError::NotCovered { .. }
        | EntryError::RangeMismatch { .. }
        | EntryError::VerdictUnbacked { .. }
        | EntryError::FixAbsent { .. }
        | EntryError::WalkLimit(_) => GraphError::conflict(code, message),
        // How to go on: a fix made after the verdict, or a reviewer's verdict
        // at the head reviewed.
        EntryError::FixBeforeVerdict { .. } => GraphError::conflict(code, message).with_hint(
            "commit the fix after the head the requirement was judged unmet at, and attest that \
             commit; or have a reviewer record the verdict at the head reviewed"
                .to_string(),
        ),
        // How to go on: a re-point never changes what was fixed, so a fix
        // with other content is reviewed.
        EntryError::RepointRefused(_) => GraphError::conflict(code, message).with_hint(
            "a re-point names one of the finding's fix commits (`entry show <node> <entry>` \
             lists them) and a commit with the same tree; a fix with other content is verified \
             by a reviewer at a head that holds it, or reopened and fixed again"
                .to_string(),
        ),
        // How to go on: a fix made after the last review, or a reviewer's
        // finding.
        EntryError::FixBeforeReview { .. } => GraphError::conflict(code, message).with_hint(
            "attest only the commits made after the last closed review round's head; a finding \
             a review hasn't reported is a reviewer's to record"
                .to_string(),
        ),
        // How to override: a person, outside any turn, records one decision
        // or issue naming the cap per extra round, or the node's coordinator
        // records a person's ruling for them.
        EntryError::RoundCap { ref node, .. } => {
            GraphError::conflict(code, message).with_hint(format!(
                "a round that only verifies the commits after the last closed round needs no \
                 override: send it with `--verify`; otherwise a person overrides, outside any \
                 turn, once per extra round, each with its own title: `{BIN} entry decide {node} \
                 --override round_cap --title \"<why>\" --as human:<name>`; an orchestrator \
                 records a person's ruling from chat for them, as the node's coordinator outside \
                 its turn: `{BIN} entry decide {node} --override round_cap --title \"<why>\" \
                 --for human:<name> --ruling \"<their words>\"`; then send the request again; \
                 `{BIN} review rounds {node}` shows the count; graph (design) rounds aren't capped"
            ))
        }
        EntryError::VerifyRefused { ref node, .. } => GraphError::conflict(code, message)
            .with_hint(format!(
                "a verify round reviews only the fixes after the node's last closed round: wait \
                 for that round to close, then send `--range <a closed round's base>..<a head \
                 after its head> --verify`; `{BIN} entry list {node} --kind review` shows each \
                 round's range and state"
            )),
        EntryError::ReopenOutOfScope { .. } => GraphError::conflict(code, message)
            .with_hint("open a separate follow-up finding or node for this concern"),
        // How to go on: the full id the request gave.
        EntryError::ShortHandle(_) => GraphError::usage(code, message).with_hint(format!(
            "give the full id from your review request (`<type>-<uuid>`, as `task-01a2...`), \
             never a prefix, qid, legacy id or title: `{BIN} entry list <full id> --kind review` \
             shows the node's rounds"
        )),
        EntryError::HeadMismatch { ref request, .. } => {
            let hint = format!(
                "review in a checkout at the request's head (`git checkout --detach {request}`), then try again from there"
            );
            GraphError::conflict(code, message).with_hint(hint)
        }
        // How to go on: the round stays counted; a withdrawn one sends its
        // reviewer to the round it went to.
        EntryError::NotWithdrawable { .. } => GraphError::conflict(code, message).with_hint(
            "only a routing request's untaken round is withdrawn, by the review request that \
             opens its named reviewer's round over the same range; `entry list <node> --kind \
             review` shows each round's recipients, state and routing mark"
                .to_string(),
        ),
        EntryError::RoundWithdrawn { .. } => GraphError::conflict(code, message).with_hint(
            "review the round it was withdrawn for: `entry show <node>#<round>` names it under \
             `withdrawn.successor_round`"
                .to_string(),
        ),
        EntryError::Git(_) | EntryError::Graph(..) => GraphError::failure(code, message),
        // A missing or bad field names where it's given first (e2e N5):
        // its flag, or its argument; a field no command takes, only the
        // op file's key.
        EntryError::BadOp(field) => {
            let key = shown_path(&field);
            let give = match bad_op_flag(&field) {
                Some(Given::Flag(flag)) => format!("check `--{flag}` (`{key}` in an op file); "),
                Some(Given::Argument) => {
                    // The help's name for the position (review of a7a7c7c3).
                    format!("check the [ENTRY] argument (`{key}` in an op file); ")
                }
                None if field == "op" => String::new(),
                None => format!("check `{key}` in the op file; "),
            };
            GraphError::usage(code, message).with_hint(format!(
                "{give}`{} entry <op> --help` lists each op's flags; {}",
                BIN,
                kinds_hint(op)
            ))
        }
        _ => GraphError::usage(code, message),
    }
}

fn class_refusal_hint(op: &str) -> String {
    let recovery = if op.split_whitespace().next() == Some("review.withdraw") {
        "For `review.withdraw`, the routing mailbox the request went to alone sends the \
         replacement itself, outside any turn and never on work it holds; otherwise the node's \
         coordinator does, outside its turn. A worker never withdraws its own request, and a \
         repair of a round opened before routing marks is the coordinator's alone"
    } else if op.split_whitespace().next() == Some("review.finding") {
        "For `review.finding`, open findings only on a node an open review round names you \
         on, as a reviewer, before you complete that round; once it closes, or on any other \
         node, report it to the round's coordinator instead. If that assignment is missing, \
         ask the coordinator to send a review_request with --node and --range naming you"
    } else if op.split_whitespace().next() == Some("review.verdict") {
        "For `review.verdict`, ask the assigned reviewer to submit its own verdict with \
         `req_verdict`: its committed definition must be a reviewer, and an open review \
         round on this node must name it directly at the reviewed head. If that assignment \
         is missing, ask the coordinator to send a review_request with --node and --range \
         naming that reviewer"
    } else if op.contains(" --for ") {
        "For a person's ruling (`--for human:<name> --ruling <their words>`), the node's \
         coordinator records it outside its turn, or the person records their own with \
         `--as human:<name>` outside an agent's turn; a worker, a reviewer or a person never \
         records one for someone else"
    } else {
        "For a coordinator decision, ask the assigned subordinate lane to claim the node; \
         alternatively record the decision in the node's body within your edit authority, \
         or ask a person to decide with `--as human:<name>` outside an agent's turn, or \
         record their ruling as the node's coordinator with `--for human:<name> --ruling \
         <their words>`"
    };
    format!(
        "Who may record this entry: worker and reviewer classes come from committed agent \
         definitions (`{BIN} agents status`). An actor coordinates another agent's node \
         only when its live holder, or its most recent confirmed worker if no live lease \
         remains, names the actor in `reports_to`; it never coordinates its own work. During \
         a running turn, its coordinator authority applies only through its ledger block. \
         {recovery}"
    )
}

/// Where a command takes an op field.
#[derive(Debug, PartialEq)]
pub enum Given {
    Flag(&'static str),
    Argument,
}

/// The `entry` flag or argument that gives an op field, if any: the op
/// file's keys mostly match the flags, a few are renamed, and `entry`,
/// `round` and `req` are positional (review of 6baee0b9).
pub fn bad_op_flag(field: &str) -> Option<Given> {
    Some(match field {
        "refs" => Given::Flag("ref"),
        "commits" => Given::Flag("commit"),
        "paths" => Given::Flag("path"),
        "confirm_fix_paths" => Given::Flag("confirm-fix-path"),
        "asked_of" => Given::Flag("asked-of"),
        "kind" => Given::Flag("kind"),
        "title" => Given::Flag("title"),
        "text" => Given::Flag("text"),
        "severity" => Given::Flag("severity"),
        "anchor" => Given::Flag("anchor"),
        "requirement" => Given::Flag("requirement"),
        "blocking" => Given::Flag("blocking"),
        "slot" => Given::Flag("slot"),
        "supersedes" => Given::Flag("supersedes"),
        "evidence" => Given::Flag("evidence"),
        "supersede" => Given::Flag("supersede"),
        "repoint" => Given::Flag("repoint"),
        "sha" => Given::Flag("sha"),
        "at" => Given::Flag("at"),
        "of" => Given::Flag("of"),
        "to" => Given::Flag("to"),
        "state" => Given::Flag("state"),
        "range" => Given::Flag("range"),
        "verdict" => Given::Flag("verdict"),
        "override" => Given::Flag("override"),
        "entry" | "round" | "req" => Given::Argument,
        _ => return None,
    })
}

fn kinds_hint(op: Option<&str>) -> String {
    match op {
        Some("ask") => format!(
            "`{bin} entry ask` takes only `--kind question`, its default, so leave `--kind` \
             out; for a decision, `{bin} entry propose` proposes one and `{bin} entry decide` \
             records one; `{bin} entry add --kind finding` (or `issue`) opens the others",
            bin = BIN
        ),
        _ => "`--kind` takes question, decision, finding or issue".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_coord_sqlite::entries::Class;

    #[test]
    fn class_refusals_explain_the_coordinator_rule_and_recovery() {
        let error = entry_failure(EntryError::NotAllowed {
            class: Class::Other,
            op: "decide".into(),
        });
        assert_eq!(error.code(), Code::EntryNotAllowed);
        assert_eq!(error.exit_code(), 5);
        assert!(error.diagnostic.message.contains("other"));
        let hint = error.diagnostic.hint.as_deref().expect("recovery hint");
        for want in [
            "committed",
            "reports_to",
            "most recent",
            "own",
            "turn",
            "ledger block",
            "claim",
            "body",
            "--as human:<name>",
        ] {
            assert!(hint.contains(want), "missing {want}: {hint}");
        }
    }

    #[test]
    fn review_verdict_refusals_name_the_assigned_reviewers_route() {
        use mdkg_coord_sqlite::entries::ClassRefusal;
        for error in [
            EntryError::NotAllowed {
                class: Class::Worker,
                op: "review.verdict".into(),
            },
            EntryError::NotAllowedOnNode {
                class: Class::Reviewer,
                op: "review.verdict (no open review round on this node names you at that head)"
                    .into(),
                context: Box::new(ClassRefusal {
                    node: "task-1".into(),
                    live_holder: Some("worker".into()),
                    most_recent_worker: Some("worker".into()),
                }),
            },
        ] {
            let error = entry_failure(error);
            assert_eq!(error.code(), Code::EntryNotAllowed);
            assert_eq!(error.exit_code(), 5);
            let hint = error.diagnostic.hint.as_deref().expect("hint");
            for want in [
                "assigned reviewer",
                "open review round",
                "reviewed head",
                "req_verdict",
            ] {
                assert!(hint.contains(want), "missing {want}: {hint}");
            }
            for wrong in ["claim the node", "node's body", "--as human:<name>"] {
                assert!(!hint.contains(wrong), "unavailable route {wrong}: {hint}");
            }
        }
    }
}
