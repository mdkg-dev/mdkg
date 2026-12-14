use super::*;
use crate::entries::op::Op;
use crate::entries::tests::requirement;
use crate::entries::{Change, Class};
use crate::ledger::NodeLink;
use serde_json::json;

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const FIX: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

struct BatchEnv;

impl Env for BatchEnv {
    fn requirement_digest(
        &self,
        _node: &NodeLink,
        req: &str,
    ) -> Result<Option<String>, EntryError> {
        Ok(Some(requirement(req).digest))
    }

    fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
        NodeLink::of(handle).map_err(|_| EntryError::NodeNotFound(handle.into()))
    }

    fn commit(&self, sha: &str) -> Result<String, EntryError> {
        for full in [BASE, FIX, HEAD] {
            if full.starts_with(sha) {
                return Ok(full.into());
            }
        }
        Err(EntryError::UnknownCommit(sha.into()))
    }

    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
        let rank = |s: &str| match s {
            BASE => Some(0),
            FIX => Some(1),
            HEAD => Some(2),
            _ => None,
        };
        Ok(matches!((rank(ancestor), rank(head)), (Some(a), Some(h)) if a <= h))
    }

    fn holds(&self, _actor: &str, _role: &str) -> bool {
        false
    }

    fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
        Ok(Some(vec![HEAD.into()]))
    }

    fn commit_paths(
        &self,
        sha: &str,
    ) -> Result<(std::collections::BTreeSet<String>, Option<String>), EntryError> {
        match sha {
            FIX => Ok((
                std::collections::BTreeSet::from(["src/lib.rs".into()]),
                None,
            )),
            _ => Ok((std::collections::BTreeSet::new(), None)),
        }
    }
}

fn task_link(index: usize) -> NodeLink {
    let id = format!("task-0192f3a4-0000-7000-8000-{index:012x}");
    NodeLink::of(&id).expect("valid task link")
}

fn make_op(value: Value) -> Op {
    let map = value.as_object().expect("op object");
    Op::from_object(map).expect("valid op")
}

#[test]
fn batched_200_task_gates_and_landings_match_scalar_without_cold_store_sidecars() {
    let dir = std::env::temp_dir().join(format!(
        "mdkg-coord-batch-200-{}",
        mdkg_format::Uuid7::now()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("coord.sqlite");
    let wal = dir.join("coord.sqlite-wal");
    let shm = dir.join("coord.sqlite-shm");
    let env = BatchEnv;

    let links: Vec<NodeLink> = (1..=200).map(task_link).collect();
    let reqs_per_task: Vec<Vec<RequirementKey>> = (0..200)
        .map(|i| match i % 7 {
            4 => vec![requirement("R1"), requirement("R2")],
            5 => vec![requirement("R1")],
            _ => Vec::new(),
        })
        .collect();

    // Seed 200 tasks with varied ledger states in one write transaction.
    let (expected_gates, expected_landings, expected_upto) = {
        let mut store = Store::open(&path, 60_000).expect("open store");
        let mut ops: Vec<(usize, &'static str, Class, Op)> = Vec::new();
        for i in 0..200 {
            match i % 7 {
                0 => {}
                1 => {
                    ops.push((
                        i,
                        "reviewer",
                        Class::Reviewer,
                        make_op(json!({
                            "op": "add",
                            "kind": "finding",
                            "severity": "major",
                            "title": format!("major finding {i}")
                        })),
                    ));
                }
                2 => {
                    ops.push((
                        i,
                        "reviewer",
                        Class::Reviewer,
                        make_op(json!({
                            "op": "add",
                            "kind": "finding",
                            "severity": "major",
                            "title": format!("fixed finding {i}")
                        })),
                    ));
                    ops.push((
                        i,
                        "worker",
                        Class::Worker,
                        make_op(json!({
                            "op": "fix",
                            "entry": "F1",
                            "sha": FIX
                        })),
                    ));
                }
                3 => {
                    ops.push((
                        i,
                        "worker",
                        Class::Worker,
                        make_op(json!({
                            "op": "ask",
                            "title": format!("blocking question {i}"),
                            "blocking": true
                        })),
                    ));
                }
                4 => {
                    ops.push((
                        i,
                        "reviewer",
                        Class::Reviewer,
                        make_op(json!({
                            "op": "req",
                            "req": "R1",
                            "state": "met"
                        })),
                    ));
                }
                5 => {
                    ops.push((
                        i,
                        "coordinator",
                        Class::Coordinator,
                        make_op(json!({
                            "op": "req",
                            "req": "R1",
                            "state": "waived",
                            "text": "waived in test"
                        })),
                    ));
                }
                6 => {
                    ops.push((
                        i,
                        "worker",
                        Class::Worker,
                        make_op(json!({
                            "op": "ask",
                            "title": format!("answered question {i}"),
                            "asked_of": "coordinator",
                            "blocking": true
                        })),
                    ));
                    ops.push((
                        i,
                        "coordinator",
                        Class::Coordinator,
                        make_op(json!({
                            "op": "answer",
                            "entry": "Q1",
                            "text": "answered"
                        })),
                    ));
                    ops.push((
                        i,
                        "reviewer",
                        Class::Reviewer,
                        make_op(json!({
                            "op": "add",
                            "kind": "finding",
                            "severity": "minor",
                            "title": format!("minor finding {i}")
                        })),
                    ));
                }
                _ => unreachable!(),
            }
        }
        let changes: Vec<Change<'_>> = ops
            .iter()
            .enumerate()
            .map(|(idx, (task_idx, actor, class, op))| Change {
                op,
                actor,
                class: *class,
                node: Some(&links[*task_idx]),
                message: None,
                turn: None,
                now_ms: 10_000 + idx as u64,
            })
            .collect();
        store
            .entry_apply_all(&changes, &env)
            .expect("seed 200 tasks");

        let expected_upto = global_entry_upto(&store.conn).expect("global upto");
        assert!(expected_upto > 0);
        let mut scalar_gates = Vec::with_capacity(200);
        let mut scalar_landings = Vec::with_capacity(200);
        for i in 0..200 {
            scalar_gates.push(
                store
                    .entry_gate(&links[i].uuid, &reqs_per_task[i], HEAD, &env)
                    .expect("scalar gate"),
            );
            scalar_landings.push(
                store
                    .entry_landing(&links[i].uuid, HEAD, &env)
                    .expect("scalar landing"),
            );
        }
        (scalar_gates, scalar_landings, expected_upto)
    };

    // Writer is dropped: store must be a cold idle WAL store with zero sidecars.
    assert!(!wal.exists(), "cold store must have no -wal before read");
    assert!(!shm.exists(), "cold store must have no -shm before read");
    let cold_bytes = std::fs::read(&path).expect("cold store bytes");

    let gate_queries: Vec<GateQuery<'_>> = (0..200)
        .map(|i| GateQuery {
            node_uuid: &links[i].uuid,
            requirements: &reqs_per_task[i],
            at: HEAD,
        })
        .collect();
    let landing_queries: Vec<LandingQuery<'_>> = (0..200)
        .map(|i| LandingQuery {
            node_uuid: &links[i].uuid,
            at: HEAD,
        })
        .collect();

    // Batched gate read over 200 tasks: 1 read-only open, exact equivalence, zero sidecars.
    let opens_before = crate::read_only_opens_on_this_thread();
    let gate_batch = Store::entry_gates_read_only(&path, &gate_queries, &env)
        .expect("batched gates")
        .expect("store exists");
    assert_eq!(
        crate::read_only_opens_on_this_thread() - opens_before,
        1,
        "200-task gate batch must use one read-only open"
    );
    assert!(!wal.exists(), "cold-store gate batch must not create -wal");
    assert!(!shm.exists(), "cold-store gate batch must not create -shm");
    assert_eq!(std::fs::read(&path).expect("bytes"), cold_bytes);
    assert_eq!(gate_batch.upto, expected_upto);
    assert_eq!(gate_batch.gates.len(), 200);
    for (i, (got, want)) in gate_batch
        .gates
        .iter()
        .zip(expected_gates.iter())
        .enumerate()
    {
        assert_eq!(got.ok(), want.ok(), "task {i} ok mismatch");
        assert_eq!(got.upto, want.upto, "task {i} upto mismatch");
        assert_eq!(
            got.failures.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
            want.failures
                .iter()
                .map(|f| f.to_json())
                .collect::<Vec<_>>(),
            "task {i} failures mismatch"
        );
        assert_eq!(
            got.warnings.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
            want.warnings
                .iter()
                .map(|f| f.to_json())
                .collect::<Vec<_>>(),
            "task {i} warnings mismatch"
        );
        assert_eq!(got.landings, want.landings, "task {i} landings mismatch");
        assert_eq!(got.attested, want.attested, "task {i} attested mismatch");
        assert_eq!(
            got.final_round, want.final_round,
            "task {i} final_round mismatch"
        );
        assert_eq!(got.rounds, want.rounds, "task {i} rounds mismatch");
        assert_eq!(got.receipts, want.receipts, "task {i} receipts mismatch");
    }

    // Batched landing read over 200 tasks: 1 read-only open, exact equivalence, zero sidecars.
    let opens_before = crate::read_only_opens_on_this_thread();
    let landing_batch = Store::entry_landings_read_only(&path, &landing_queries, &env)
        .expect("batched landings")
        .expect("store exists");
    assert_eq!(
        crate::read_only_opens_on_this_thread() - opens_before,
        1,
        "200-task landing batch must use one read-only open"
    );
    assert!(
        !wal.exists(),
        "cold-store landing batch must not create -wal"
    );
    assert!(
        !shm.exists(),
        "cold-store landing batch must not create -shm"
    );
    assert_eq!(std::fs::read(&path).expect("bytes"), cold_bytes);
    assert_eq!(landing_batch.upto, expected_upto);
    assert_eq!(landing_batch.landings, expected_landings);

    // Append one more event, close writer (cold again), and verify watermark advances.
    let new_upto = {
        let mut store = Store::open(&path, 60_000).expect("reopen store");
        let op = make_op(json!({
            "op": "add",
            "kind": "finding",
            "severity": "major",
            "title": "watermark advance"
        }));
        let change = Change {
            op: &op,
            actor: "reviewer",
            class: Class::Reviewer,
            node: Some(&links[0]),
            message: None,
            turn: None,
            now_ms: 99_999,
        };
        store
            .entry_apply_all(&[change], &env)
            .expect("append watermark event");
        global_entry_upto(&store.conn).expect("new global upto")
    };
    assert!(new_upto > expected_upto);
    assert!(!wal.exists() && !shm.exists());
    let after = Store::entry_gates_read_only(&path, &gate_queries[..1], &env)
        .expect("after batch")
        .expect("store exists");
    assert_eq!(after.upto, new_upto);
    assert_eq!(after.gates[0].upto, new_upto);
    assert!(!after.gates[0].ok());
    assert!(!wal.exists() && !shm.exists());

    // Absent store returns Ok(None) and creates zero files.
    let absent = dir.join("missing.sqlite");
    assert!(
        Store::entry_gates_read_only(&absent, &gate_queries[..1], &env)
            .expect("absent gates")
            .is_none()
    );
    assert!(
        Store::entry_landings_read_only(&absent, &landing_queries[..1], &env)
            .expect("absent landings")
            .is_none()
    );
    assert!(!absent.exists());
    assert!(!dir.join("missing.sqlite-wal").exists());
    assert!(!dir.join("missing.sqlite-shm").exists());

    std::fs::remove_dir_all(&dir).ok();
}

/// F1 (sqlite layer) + F2: historical target selection, verdict
/// computation, repeated task IDs, and global `upto` all read from ONE
/// SQLite snapshot transaction even if a concurrent writer commits mid-batch;
/// and cold WAL batch reads succeed under explicit `without_store_writes`
/// with zero `-wal`/`-shm` sidecars created.
#[test]
fn historical_batch_pins_snapshot_across_concurrent_write_and_repeated_ids() {
    use std::cell::Cell;

    let dir = std::env::temp_dir().join(format!(
        "mdkg-coord-batch-hist-snap-{}",
        mdkg_format::Uuid7::now()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("coord.sqlite");
    let wal = dir.join("coord.sqlite-wal");
    let shm = dir.join("coord.sqlite-shm");

    let link_a = task_link(1);
    let link_b = task_link(2);
    let reqs_empty = [];
    let reqs_b = [requirement("R1")];

    let pre_write_upto = {
        let mut store = Store::open(&path, 60_000).expect("open store");
        let env = BatchEnv;
        let op_r1 = make_op(json!({
            "op": "req",
            "req": "R1",
            "state": "met"
        }));
        let change = Change {
            op: &op_r1,
            actor: "reviewer",
            class: Class::Reviewer,
            node: Some(&link_b),
            message: None,
            turn: None,
            now_ms: 10_000,
        };
        store.entry_apply_all(&[change], &env).expect("seed");
        global_entry_upto(&store.conn).expect("pre upto")
    };

    // Cold WAL read under explicit `without_store_writes` must succeed with zero sidecars.
    assert!(!wal.exists() && !shm.exists());
    let cold_bytes = std::fs::read(&path).expect("cold bytes");
    let merges = vec![HEAD.to_string()];
    let history = HistoricalContext {
        head: FIX,
        top: HEAD,
        merges: &merges,
    };
    let queries = [
        GateQuery {
            node_uuid: &link_a.uuid,
            requirements: &reqs_empty,
            at: FIX,
        },
        GateQuery {
            node_uuid: &link_b.uuid,
            requirements: &reqs_b,
            at: FIX,
        },
        GateQuery {
            node_uuid: &link_a.uuid,
            requirements: &reqs_empty,
            at: FIX,
        },
    ];
    let (cold_res, side_files) = crate::without_store_writes(|| {
        Store::entry_gates_with_history_read_only(
            &path,
            &queries,
            Some(history),
            &BatchEnv,
            Starts::AtGate,
        )
    });
    assert!(side_files.is_empty(), "{side_files:?}");
    let cold_batch = cold_res.expect("cold read-only batch").expect("exists");
    assert_eq!(cold_batch.upto, pre_write_upto);
    assert_eq!(cold_batch.gates.len(), 3);
    assert!(cold_batch.gates.iter().all(|g| g.gate.ok()));
    assert!(cold_batch.gates.iter().all(|g| g.at == HEAD));
    assert!(
        cold_batch
            .gates
            .iter()
            .all(|g| g.head.as_deref() == Some(FIX))
    );
    assert!(!wal.exists() && !shm.exists());
    assert_eq!(std::fs::read(&path).expect("bytes"), cold_bytes);

    // Now keep a live WAL reader open while a concurrent writer commits mid-batch:
    // target selection, verdicts, repeated IDs, and `upto` must all remain pinned
    // to the single snapshot transaction.
    struct ConcurrentWriterEnv<'a> {
        path: &'a Path,
        link_a: &'a NodeLink,
        written: Cell<bool>,
        post_upto: Cell<u64>,
    }

    impl Env for ConcurrentWriterEnv<'_> {
        fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
            BatchEnv.node(handle)
        }
        fn commit(&self, sha: &str) -> Result<String, EntryError> {
            BatchEnv.commit(sha)
        }
        fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
            if !self.written.replace(true) {
                let mut writer = Store::open(self.path, 60_000).expect("concurrent writer");
                let op = make_op(json!({
                    "op": "add",
                    "kind": "finding",
                    "severity": "major",
                    "title": "mid-batch concurrent finding"
                }));
                let change = Change {
                    op: &op,
                    actor: "reviewer",
                    class: Class::Reviewer,
                    node: Some(self.link_a),
                    message: None,
                    turn: None,
                    now_ms: 20_000,
                };
                writer
                    .entry_apply_all(&[change], &BatchEnv)
                    .expect("concurrent commit");
                self.post_upto
                    .set(global_entry_upto(&writer.conn).expect("post upto"));
            }
            BatchEnv.contains(ancestor, head)
        }
        fn holds(&self, actor: &str, role: &str) -> bool {
            BatchEnv.holds(actor, role)
        }
        fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
            BatchEnv.main_tips()
        }
        fn commit_paths(
            &self,
            sha: &str,
        ) -> Result<(std::collections::BTreeSet<String>, Option<String>), EntryError> {
            BatchEnv.commit_paths(sha)
        }
        fn blocking_severity(&self) -> Result<&'static str, EntryError> {
            // Trigger concurrent write inside `evaluate_gate` right after
            // the read transaction's snapshot has started.
            let _ = self.contains(FIX, HEAD)?;
            Ok("major")
        }
    }

    let live_holder = Store::open(&path, 60_000).expect("hold live WAL");
    let reader = Store::open_read_only(&path)
        .expect("open reader")
        .expect("store exists");
    let hook_env = ConcurrentWriterEnv {
        path: &path,
        link_a: &link_a,
        written: Cell::new(false),
        post_upto: Cell::new(0),
    };
    let batch = reader
        .entry_gates_with_history(&queries, Some(history), &hook_env, Starts::AtGate)
        .expect("snapshot batch");
    assert!(hook_env.written.get(), "concurrent writer must have fired");
    let post_upto = hook_env.post_upto.get();
    assert!(post_upto > pre_write_upto);

    // Snapshot pinned: global upto, repeated task_a verdicts, and targets all pre-write.
    assert_eq!(batch.upto, pre_write_upto);
    assert_eq!(batch.gates.len(), 3);
    assert!(batch.gates[0].gate.ok(), "first task_a must see pre-write");
    assert!(batch.gates[2].gate.ok(), "repeated task_a must match first");
    assert_eq!(batch.gates[0].at, batch.gates[2].at);
    assert_eq!(batch.gates[0].head, batch.gates[2].head);
    assert_eq!(batch.gates[0].gate, batch.gates[2].gate);

    // Next read sees the committed write and advanced watermark.
    let after = reader
        .entry_gates_with_history(&queries, Some(history), &BatchEnv, Starts::AtGate)
        .expect("post-write batch");
    assert_eq!(after.upto, post_upto);
    assert!(!after.gates[0].gate.ok());
    assert_eq!(after.gates[0].gate, after.gates[2].gate);

    drop(reader);
    drop(live_holder);
    std::fs::remove_dir_all(&dir).ok();
}
