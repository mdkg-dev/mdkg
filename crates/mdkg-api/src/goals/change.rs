//! `goal activate`, `goal pause` and `goal done` (`goal.activate`,
//! `goal.pause`, `goal.done`): a goal's state changed in its file and
//! recorded under its lease, through the record engine. Activating a goal
//! pauses every other active one in the same commit. Completing one also
//! anchors the coordinator store's chain at that milestone, through
//! `record.anchor`'s own write, as a notice. Operator writes: the CLI's,
//! never served and no MCP tool.

use mdkg_format::Code;
use mdkg_format::frontmatter::Value as FmValue;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use super::active_goals;
use crate::leases::holds::require_authority_hold;
use crate::leases::inputs::Inputs;
use crate::record::create::{bad, today};
use crate::record::done::{node_value, release_at_authority};
use crate::record::edits::{Edit, record_edits};
use crate::record::publish::{Effects, RequestIds};
use crate::{Call, GraphRef, Report};

/// `goal activate`, `goal pause` and `goal done`'s request: the goal.
#[derive(Debug, Clone, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalChangeRequest {
    /// The goal's id.
    pub goal: String,
}

/// `goal activate`, `goal pause` and `goal done`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GoalChangeData {
    /// The goal as it is now.
    #[schemars(with = "crate::records::NodeRecord")]
    pub goal: Value,
    /// The changesets recorded.
    pub changesets: Vec<String>,
}

/// Which change: the goal's new state, and the commit message's verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Activate,
    Pause,
    Done,
}

/// The registry's handlers: `goal.activate` makes the goal active and
/// pauses every other active goal; `goal.pause` pauses it; `goal.done`
/// achieves it and anchors the coordinator's chain, as a notice.
pub(crate) fn activate_op(call: &Call, req: &GoalChangeRequest) -> Report<GoalChangeData> {
    change(call, req, Change::Activate)
}

pub(crate) fn pause_op(call: &Call, req: &GoalChangeRequest) -> Report<GoalChangeData> {
    change(call, req, Change::Pause)
}

pub(crate) fn done_op(call: &Call, req: &GoalChangeRequest) -> Report<GoalChangeData> {
    change(call, req, Change::Done)
}

fn change(call: &Call, req: &GoalChangeRequest, change: Change) -> Report<GoalChangeData> {
    // A read-only graph changes nothing: a goal's state is written to its
    // file and committed, so it's refused before anything is read or
    // locked, as retype is.
    if call.read_only() {
        return crate::op::failed(
            GraphError::usage(
                Code::StoreReadOnly,
                "a goal's state is written to its node file, and the graph is open read-only; \
                 nothing was written",
            )
            .with_hint("change the goal on a graph opened for writes"),
        );
    }
    let lease = match Inputs::of(call) {
        Ok(lease) => lease,
        Err(error) => return crate::op::failed(error),
    };
    let mut notices = Vec::new();
    // Said whether or not what follows recording fails.
    let mut released = Vec::new();
    let result = (|| -> Result<Report<GoalChangeData>, GraphError> {
        let repo = lease.repo(call.root())?;
        // The CLI holds the writers' lock from before its first read; any
        // other in-process caller takes it here, in a checkout.
        let _writer = match repo.mode {
            None => mdkg_session::install::worktree::lock_graph_writer_unless_held(&repo.top)
                .map_err(|e| e.into_graph_error())?,
            Some(_) => None,
        };
        let actor = repo.actor(lease.actor.clone());
        let config = mdkg_graph::config::load(&repo.root)?;
        let index = mdkg_graph::index::build(&repo.root, &config)?;
        let goal = {
            let (node, notes) = crate::entries::env::noted_node(&index, &req.goal, "goal")?;
            notices.extend(notes);
            node.clone()
        };
        // The handle was typed, so it isn't echoed in an error.
        if goal.node_type != "goal" {
            return Err(bad(
                Code::GoalNotGoal,
                format!("that node is a {}, not a goal", goal.node_type),
            )
            .with_hint(format!("`{BIN} list --type goal` lists the goals")));
        }
        let now = lease.clock.now_ms;
        let s = |v: &str| FmValue::String(v.into());
        let today = today(&repo, now);
        let state = |node: &mdkg_graph::IndexNode, fields: Vec<(&'static str, FmValue)>| Edit {
            node: node.clone(),
            fields,
            content: None,
            changes: Vec::new(),
            expect: None,
        };
        let mut edits = Vec::new();
        let verb = match change {
            Change::Activate => {
                for other in active_goals(&index) {
                    if other.qid != goal.qid {
                        edits.push(state(
                            other,
                            vec![("goal_state", s("paused")), ("updated", s(&today))],
                        ));
                    }
                }
                edits.push(state(
                    &goal,
                    vec![("goal_state", s("active")), ("updated", s(&today))],
                ));
                "activate"
            }
            Change::Pause => {
                edits.push(state(
                    &goal,
                    vec![("goal_state", s("paused")), ("updated", s(&today))],
                ));
                "pause"
            }
            Change::Done => {
                edits.push(state(
                    &goal,
                    vec![
                        ("goal_state", s("achieved")),
                        ("status", s("done")),
                        ("updated", s(&today)),
                    ],
                ));
                "done"
            }
        };
        // A lease authority must say the actor holds every file it edits
        // exclusively, as for done and retype.
        let mut held = Vec::new();
        for e in &edits {
            let leaf = repo.leaf(&e.node.path)?;
            let hold = require_authority_hold(
                &repo,
                &actor,
                &leaf,
                Some(&e.node.qid),
                lease.clock,
                &lease.env,
                &mut notices,
            )?;
            held.push((leaf, hold));
        }
        let mut store = repo.store_with_ttl(lease.clock.lease_ttl_ms)?;
        repo.observe(&mut store, now)?;
        let fault = |step: &str| call.fault(step);
        let clock = || lease.clock.now_ms;
        let mut fx = Effects {
            fault: &fault,
            notices: Vec::new(),
            lease_ttl_ms: lease.clock.lease_ttl_ms,
            requests: RequestIds::default(),
            clock: &clock,
            session: lease.env.session.clone(),
        };
        let message = format!("{}: goal {verb}", crate::records::display_ref(&goal.qid));
        let recorded = record_edits(
            &repo,
            &mut store,
            &actor,
            &edits,
            &[],
            &message,
            now,
            &mut fx,
        );
        notices.append(&mut fx.notices);
        let recorded = recorded?;
        recorded.release_store_leases(&mut store, &actor, now)?;
        // Recorded: each edited node's own lease goes there too.
        released = held
            .iter()
            .filter_map(|(leaf, hold)| {
                release_at_authority(&repo, &actor, leaf, hold.as_ref(), &lease.env)
            })
            .collect();
        let (value, warnings) = node_value(call, &repo, &goal.qid, &mut notices)?;
        // Completing a goal anchors the store's chain at that milestone,
        // through record.anchor's write: the goal is done either way.
        let anchored = (change == Change::Done).then(|| {
            let anchored = crate::record::anchor::on_goal_done(
                &repo.root,
                repo.mode.as_deref(),
                &mut store,
                &actor,
                now,
                &mut fx,
            );
            notices.append(&mut fx.notices);
            anchored
        });
        let mut report = Report::ok(GoalChangeData {
            goal: value,
            changesets: recorded.changesets,
        });
        report.diagnostics.extend(warnings);
        report.diagnostics.extend(anchored);
        Ok(report)
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(released);
    report.diagnostics.extend(notices);
    report
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::{Caller, Kernel, OpenOptions, Options, Request};

    const G1: &str = "goal-01920000-0000-7000-8000-000000000001";
    const G2: &str = "goal-01920000-0000-7000-8000-000000000002";

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A checkout holding two active goals, each scoping one task, all
    /// committed on main, removed when dropped.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("mdkg-goal-change-{name}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
            let config = serde_json::json!({
                "schema_version": 3, "format_version": "0.7",
                "graph_id": "01920000-0000-7000-8000-0000000000aa",
                "work": {"location": "git"}
            });
            std::fs::write(dir.join(".mdkg/config.json"), config.to_string()).unwrap();
            std::fs::write(dir.join(".gitignore"), ".mdkg/index/\n").unwrap();
            for (n, goal) in [(1, G1), (2, G2)] {
                let task = format!("task-01930000-0000-7000-8000-{n:012x}");
                std::fs::write(
                    dir.join(format!(".mdkg/work/goal-{n}.md")),
                    format!(
                        "---\nid: {goal}\ntype: goal\ntitle: Goal {n}\nstatus: todo\n\
                         goal_state: active\ngoal_condition: Its task finishes\n\
                         scope_refs: [{task}]\ncreated: 2026-11-01T00:00:00.000Z\n\
                         updated: 2026-11-01T00:00:00.000Z\n---\n# Objective\nFinish.\n"
                    ),
                )
                .unwrap();
                std::fs::write(
                    dir.join(format!(".mdkg/work/task-{n}.md")),
                    format!(
                        "---\nid: {task}\ntype: task\ntitle: Task {n}\nstatus: todo\n\
                         priority: 2\ncreated: 2026-11-01T00:00:00.000Z\n\
                         updated: 2026-11-01T00:00:00.000Z\n---\n# Requirements\nDo it.\n"
                    ),
                )
                .unwrap();
            }
            git(&dir, &["init", "-q", "-b", "main"]);
            git(&dir, &["config", "user.name", "Test"]);
            git(&dir, &["config", "user.email", "test@example.invalid"]);
            git(&dir, &["add", "-A"]);
            git(&dir, &["commit", "-q", "-m", "seed"]);
            Self(dir)
        }

        fn root(&self) -> &Path {
            &self.0
        }

        /// Each goal's `goal_state` and `status` lines, as its file has them.
        fn states(&self) -> Vec<(String, String)> {
            [1, 2]
                .iter()
                .map(|n| {
                    let text =
                        std::fs::read_to_string(self.0.join(format!(".mdkg/work/goal-{n}.md")))
                            .unwrap();
                    let line = |key: &str| {
                        text.lines()
                            .find_map(|l| l.strip_prefix(key))
                            .unwrap_or_default()
                            .trim()
                            .to_owned()
                    };
                    (line("goal_state:"), line("status:"))
                })
                .collect()
        }

        fn commits(&self) -> usize {
            git(&self.0, &["rev-list", "--count", "HEAD"])
                .trim()
                .parse()
                .unwrap()
        }

        fn head(&self) -> String {
            git(&self.0, &["rev-parse", "HEAD"])
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn call_on(root: &Path, options: OpenOptions) -> crate::Call {
        call_with(root, options, "lane-a")
    }

    fn call_as(root: &Path, actor: &str) -> crate::Call {
        call_with(root, OpenOptions::default(), actor)
    }

    fn call_with(root: &Path, options: OpenOptions, actor: &str) -> crate::Call {
        let kernel = Kernel::new(Options::default());
        let graph = kernel.open(root, options).unwrap();
        graph
            .call(Caller {
                actor: Some(actor.into()),
                ..Caller::this_process()
            })
            .unwrap()
    }

    /// `name` on `goal` through the registry, the only way in
    /// (TYPEDPRIVATE).
    fn run(call: &Call, name: &str, goal: &str) -> Report {
        let op = crate::registry::find(name).unwrap();
        assert!(op.handler.is_some(), "{name} has its handler");
        call.run(
            op.name,
            &Request {
                op: op.name,
                body: serde_json::json!({ "goal": goal }),
            },
        )
    }

    /// The registry's runs change goal states, files, changesets and
    /// commits. Activate pauses the other active goal in one commit; done
    /// achieves the goal, sets it done, and anchors the coordinator's
    /// chain as a notice.
    #[test]
    fn the_registry_runs_change_goals() {
        let steps = [("goal.pause", G1), ("goal.activate", G1), ("goal.done", G2)];
        let fx = Fixture::new("json");
        let call = call_on(fx.root(), OpenOptions::default());
        let mut seen = Vec::new();
        for (name, goal) in steps {
            let report = run(&call, name, goal);
            assert_eq!(report.failure, None, "{name}: {:?}", report.diagnostics);
            let anchored = report
                .diagnostics
                .iter()
                .any(|d| d.code == Code::LogAnchored);
            assert_eq!(anchored, name == "goal.done", "{name}: {report:?}");
            let data = report.data.unwrap();
            assert_eq!(data["goal"]["id"], goal, "{name}");
            assert!(data["changesets"].is_array(), "{name}: {data}");
            seen.push(fx.states());
        }
        let s = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            seen,
            [
                vec![s("paused", "todo"), s("active", "todo")],
                vec![s("active", "todo"), s("paused", "todo")],
                vec![s("active", "todo"), s("achieved", "done")],
            ]
        );
        // The seed, then one commit per step: activate's two files in one.
        assert_eq!(fx.commits(), 4);
        let anchors = std::fs::read_dir(fx.root().join(".mdkg/anchors")).unwrap();
        assert_eq!(anchors.count(), 1, "goal done wrote the chain's anchor");
        // A node that isn't a goal is refused.
        let task = "task-01930000-0000-7000-8000-000000000001";
        let refused = run(&call, "goal.activate", task);
        assert_eq!(refused.diagnostics[0].code, Code::GoalNotGoal);
        assert_eq!(fx.commits(), 4);
    }

    /// A read-only graph refuses all three before anything is read,
    /// locked or written.
    #[test]
    fn a_read_only_graph_refuses_every_goal_change() {
        let fx = Fixture::new("read-only");
        let store = fx.root().join(".git/mdkg/coord.sqlite");
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        drop(mdkg_coord_sqlite::Store::open(&store, 1000).unwrap());
        // A held store, as a running service holds it: a read-only open
        // refuses a store nothing holds.
        let live = rusqlite::Connection::open(&store).unwrap();
        live.query_row("PRAGMA schema_version", [], |_| Ok(()))
            .unwrap();
        let (states, head, bytes) = (fx.states(), fx.head(), std::fs::read(&store).unwrap());
        let call = call_on(fx.root(), OpenOptions::default().read_only(true));
        for name in ["goal.activate", "goal.pause", "goal.done"] {
            let report = run(&call, name, G1);
            assert_eq!(
                report.diagnostics[0].code,
                Code::StoreReadOnly,
                "{name}: {:?}",
                report.diagnostics
            );
            assert!(report.failure.is_some());
        }
        assert_eq!(fx.states(), states, "no goal file changed");
        assert_eq!(fx.head(), head, "nothing committed");
        assert_eq!(std::fs::read(&store).unwrap(), bytes, "the store as it was");
        drop(live);
    }

    /// Two hosts' calls, as two actors, activating different goals at
    /// once: each edits both goal files, so the coordinator's leases let at
    /// most one record its commit, and refuse the other with
    /// `coord.lease_held` before it writes anything. Nothing is left
    /// half-written, and the goals end as the recorded change left them.
    /// (The writers' lock serializes writes in a managed graph checkout;
    /// in a plain checkout the leases are what keep two actors apart.)
    #[test]
    fn concurrent_activations_by_two_actors_record_at_most_one() {
        for round in 0..3 {
            let fx = Fixture::new(&format!("concurrent-{round}"));
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let runs: Vec<_> = [(G1, "lane-a"), (G2, "lane-b")]
                .into_iter()
                .map(|(goal, actor)| {
                    let (root, start) = (fx.root().to_path_buf(), std::sync::Arc::clone(&start));
                    std::thread::spawn(move || {
                        let call = call_as(&root, actor);
                        start.wait();
                        (goal, run(&call, "goal.activate", goal))
                    })
                })
                .collect();
            let mut recorded = Vec::new();
            for run in runs {
                let (goal, report) = run.join().unwrap();
                match report.failure {
                    None => recorded.push(goal),
                    Some(_) => assert_eq!(
                        report.diagnostics[0].code,
                        Code::CoordLeaseHeld,
                        "{:?}",
                        report.diagnostics
                    ),
                }
            }
            assert!(recorded.len() <= 1, "{recorded:?}");
            let active = |s: &str| (s.to_owned(), "todo".to_owned());
            let paused = || ("paused".to_owned(), "todo".to_owned());
            let want = match recorded.first() {
                Some(&G1) => vec![active("active"), paused()],
                Some(_) => vec![paused(), active("active")],
                None => vec![active("active"), active("active")],
            };
            assert_eq!(fx.states(), want, "round {round}");
            assert_eq!(fx.commits(), 1 + recorded.len(), "round {round}");
            let status = git(fx.root(), &["status", "--porcelain"]);
            assert!(status.trim().is_empty(), "round {round}: {status}");
        }
    }
}
