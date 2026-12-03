//! Text output for `new`, `done`, `update`, `next`,
//! `goal` and `format`.

use std::path::Path;

use mdkg_api::GraphError;
use serde_json::Value;

use crate::coord::LeaseRecord;
use crate::output;

use mdkg_api::goals::{
    GoalCurrentData, GoalNextData, GoalSource, NextData, PassedOver, PursuedGoal,
};

use mdkg_api::leases::update::UpdateData;
use mdkg_api::record::{done::DoneData, format::FormatData, new::NewData};

/// The test hook simulates crashes and failed writes: debug builds stop after
/// the step `MDKG_CRASH_AFTER` names, as a crash would, or fail it, as one
/// failed write would, when `MDKG_FAIL_AFTER` names it. Steps: `leased` and
/// `written` in [`mdkg_api::record::edits::record_edits`]; `marked` (the
/// store's status) and `released` (a store node's lease) in `done`;
/// `marked` in `update`;
/// `staged` (the synced temporary file) and `linked` (the published name,
/// synced) in `new`; `file_written` between a checkout-mode graph file's
/// write and its commit (`skills add`). Two more `MDKG_FAIL_AFTER` values
/// are read where the ledger settles (`mdkg_api::entries::settling::Settling`): `settle` refuses the settle, and
/// `unsettled` evaluates its gate but drops its record, as an earlier
/// build's done left it.
/// Release builds never read either.
pub(crate) fn fault(step: &str) -> Result<(), GraphError> {
    let mut inputs = mdkg_api::CallInputs::default();
    fault_inputs(&mut inputs);
    inputs.fault(step)
}

/// Capture the debug-only write hooks at the process edge, including for
/// operations that now run in the kernel.
pub(crate) fn fault_inputs(inputs: &mut mdkg_api::CallInputs) {
    if !cfg!(debug_assertions) {
        return;
    }
    inputs.crash_after = std::env::var("MDKG_CRASH_AFTER").ok();
    inputs.fail_after = std::env::var("MDKG_FAIL_AFTER").ok();
}

/// Text output for the write operations that now dispatch through the registry.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    use crate::dispatch::run_decoded;
    match op.name {
        "node.update" => run_decoded(op, matches, global, print_update),
        "node.done" => run_decoded(op, matches, global, print_done),
        "node.new" => {
            let root = global.root;
            run_decoded(op, matches, global, |data| print_new(root, data))
        }
        "node.batch" => run_decoded(op, matches, global, print_batch),
        "node.format" => run_decoded(op, matches, global, print_format),
        "node.retype" => run_decoded(op, matches, global, print_retype),
        "node.next" => run_decoded(op, matches, global, print_next),
        "goal.current" => run_decoded(op, matches, global, print_goal_current),
        "goal.next" => run_decoded(op, matches, global, print_goal_next),
        "goal.activate" | "goal.pause" | "goal.done" => {
            run_decoded(op, matches, global, print_goal_change)
        }
        _ => unreachable!("write operation has no CLI printer"),
    }
}

fn print_batch(d: &mdkg_api::record::batch::BatchData) {
    let verb = if d.dry { "would create" } else { "created" };
    for c in &d.plan.creates {
        let id = d.ids.get(&c.key).map_or("-", String::as_str);
        let line = if d.dry {
            format!("{verb} {} {} ({})", c.key, c.node_type, c.path)
        } else {
            format!("{verb} {} {id} ({})", c.key, c.path)
        };
        println!("{}", output::shown_path(&line));
    }
    let verb = if d.dry { "would edit" } else { "edited" };
    for e in &d.plan.edits {
        println!(
            "{}",
            output::shown_path(&format!("{verb} {} ({})", e.node, e.changes.join(", ")))
        );
    }
    if !d.commit.is_empty() {
        println!("commit {}", &d.commit[..d.commit.len().min(12)]);
    }
}

fn print_format(d: &FormatData) {
    let verb = if d.written {
        "formatted"
    } else {
        "would format"
    };
    // File names are anyone's to choose: escape hidden characters.
    for f in &d.files {
        if d.skipped.contains(f) {
            println!("skipped {}", output::shown_path(f));
        } else {
            println!("{verb} {}", output::shown_path(f));
        }
    }
    if d.files.is_empty() {
        println!("already formatted");
    }
}

fn print_retype(d: &mdkg_api::record::retype::RetypeData) {
    println!(
        "retyped {} to {} ({} files)",
        d.from,
        d.node["id"].as_str().unwrap_or("-"),
        d.rewritten.len()
    );
}

fn print_new(root: &Path, d: &NewData) {
    // The JSON receipt only carries the path. Resolve its storage the same
    // way as the typed API before escaping it for text output (SEC2).
    let path = d.node["path"].as_str();
    let local = path.is_some_and(|p| mdkg_api::record::new::is_local_work_path(root, p));
    let label = if local { "local work at " } else { "" };
    let path = path.unwrap_or("-");
    println!(
        "{}",
        output::shown_path(&format!(
            "created {} ({label}{path})",
            d.node["id"].as_str().unwrap_or("-"),
        ))
    );
}

fn print_done(d: &DoneData) {
    // The id is node-derived: escaped like a path (RC1 SEC2).
    let id = d.node["id"].as_str().unwrap_or("-");
    let line = if d.already_done {
        format!("{id} was already done")
    } else if d.commit.is_empty() {
        // A profile C node: its file is its record, nothing reaches git.
        format!("done {id}")
    } else {
        format!(
            "done {id} in {} ({})",
            &d.commit[..d.commit.len().min(12)],
            d.changesets.join(", ")
        )
    };
    println!("{}", output::shown_path(&line));
}

fn print_update(d: &UpdateData) {
    println!(
        "{}",
        output::shown_path(&format!(
            "{} is {}",
            d.node,
            d.status.as_deref().unwrap_or("-")
        ))
    );
}

fn print_next(d: &NextData) {
    if let Some(n) = &d.node {
        println!("{}", crate::read::show_text(n));
    }
}

fn print_goal_current(d: &GoalCurrentData) {
    goal_text(d.goal.as_ref(), &d.leases, None);
    pursued_text(&d.goals);
    source_text(&d.source);
}

fn print_goal_next(d: &GoalNextData) {
    goal_text(Some(&d.goal), &[], d.node.as_ref());
    passed_over_text(&d.passed_over);
    source_text(&d.source);
}

fn print_goal_change(d: &Value) {
    goal_text(d.get("goal"), &[], None);
}

/// One line per ready item `goal next` passed over, with its reason, and
/// for a withdrawn one the command that reopens it.
pub(crate) fn passed_over_text(items: &[PassedOver]) {
    for p in items {
        println!(
            "{}",
            output::shown(&format!(
                "passed over {} ({}{})",
                p.id,
                p.reason,
                if p.heads.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; heads {}",
                        p.heads
                            .iter()
                            .map(|h| h.get(..12).unwrap_or(h))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            ))
        );
        if let Some(reopen) = &p.reopen {
            println!("{}", output::shown(&format!("  reopen: {reopen}")));
        }
    }
}

/// The line naming the graph a goal read answered from.
fn source_text(source: &GoalSource) {
    let line = match &source.from {
        Some(from) => format!("read from {from}"),
        None => "read from this worktree".to_owned(),
    };
    println!("{}", output::shown(&line));
}

/// What `goal` prints in text mode, whichever subcommand.
fn goal_text(goal: Option<&Value>, leases: &[LeaseRecord], node: Option<&Value>) {
    if let Some(g) = goal {
        // Its title too (RC1 F6), escaped like every node's text (SEC2).
        println!(
            "{}",
            output::shown_path(&format!(
                "goal {} ({}): {}",
                g["id"].as_str().unwrap_or("-"),
                g["fields"]["goal_state"].as_str().unwrap_or("-"),
                g["title"].as_str().unwrap_or("-")
            ))
        );
    }
    for l in leases {
        // Another actor's lease, maybe from an older store: escaped.
        println!(
            "{}",
            output::shown(&format!(
                "lease {} on {} by {} {}",
                l.id,
                l.scope,
                l.owner,
                crate::coord::lease_term_text(l, None)
            ))
        );
    }
    if let Some(n) = node {
        println!("\nnext:\n{}", crate::read::show_text(n));
    }
}

/// What `goal current` prints for the goals being pursued.
fn pursued_text(goals: &[PursuedGoal]) {
    for p in goals {
        let g = &p.goal;
        let next = p
            .next
            .as_ref()
            .and_then(|n| n["id"].as_str())
            .unwrap_or("-");
        let actors = if p.actors.is_empty() {
            "-".to_string()
        } else {
            p.actors.join(", ")
        };
        // Node text and agent names: escaped like every node's text (SEC2).
        println!(
            "{}",
            output::shown_path(&format!(
                "pursuing {} ({}): {}; next {next}; agents {actors}",
                g["id"].as_str().unwrap_or("-"),
                g["fields"]["goal_state"].as_str().unwrap_or("-"),
                g["title"].as_str().unwrap_or("-")
            ))
        );
    }
}
