use std::path::Path;
use std::process::Command;

use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::entries::{Change, Class, EntryError, Env, op::Op};
use mdkg_coord_sqlite::ledger::NodeLink;
use serde_json::{Value, json};

use crate::{Caller, Kernel, OpenOptions, Options, Request};

struct SeedEnv<'a>(&'a crate::entries::env::RepoEnv<'a>);

impl Env for SeedEnv<'_> {
    fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
        self.0.main_tips()
    }
    fn requirement_digest(&self, node: &NodeLink, req: &str) -> Result<Option<String>, EntryError> {
        self.0.requirement_digest(node, req)
    }

    fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
        NodeLink::of(handle).map_err(|_| EntryError::NodeNotFound(handle.into()))
    }

    fn commit(&self, sha: &str) -> Result<String, EntryError> {
        self.0.commit(sha)
    }

    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
        self.0.contains(ancestor, head)
    }

    fn holds(&self, _actor: &str, _role: &str) -> bool {
        false
    }
}

fn req(op: &'static str, body: Value) -> Request {
    Request { op, body }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn make_op(value: Value) -> Op {
    let map = value.as_object().expect("op object");
    Op::from_object(map).expect("valid op")
}

// The single-node read operations use the batch reader too. Compare
// directly with the scalar judgments after checking for read side effects.
fn assert_scalar(
    call: &crate::Call,
    id: &str,
    head: Option<&str>,
    gate: &super::GateData,
    landing: Option<&super::LandingData>,
) {
    use crate::entries::judge;

    let repo = super::Repo::of_call(call).expect("repo");
    let (node, _) = crate::entries::env::resolve_node(&repo, id).expect("node");
    let mut path = repo.top.join(".git/mdkg/coord.sqlite");
    if !path.exists() {
        // Use a separate empty ledger for the absent-store comparison.
        path = repo.top.join(".git/empty.sqlite");
    }
    let open = || Store::open(&path, 60_000).map_err(crate::store::store_error);
    let inputs = super::inputs(call, &open);
    let merge = head.and_then(|head| {
        let picked = judge::gate_judged(&repo, &inputs, &node, head).expect("gate target");
        let done = judge::judged_head(&repo, &inputs, &node, Some(head), None).expect("done");
        assert_eq!(picked, done.head, "merge for {id}");
        picked
    });
    let (at, verdict) =
        judge::gate_of(&repo, &inputs, &node, merge.as_deref().or(head)).expect("scalar gate");
    let shown = merge.and(head).map(str::to_owned);
    let expected = super::GateData::of(node.id.clone(), at, shown, verdict);
    assert_eq!(json!(gate), json!(expected), "gate for {id}");
    if let Some(landing) = landing {
        let (at, found) =
            judge::landing_residue(&repo, &inputs, &node, None).expect("scalar landing");
        let expected = super::LandingData::of(node.id, at, found.as_ref());
        assert_eq!(json!(landing), json!(expected), "landing for {id}");
    }
}

#[test]
fn gate_many_and_landing_order_200_tasks_equivalent_and_cold_store_clean() {
    let dir =
        std::env::temp_dir().join(format!("mdkg-api-batch-200-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(dir.join(".mdkg/work")).expect("mkdir");
    std::fs::write(
        dir.join(".mdkg/config.json"),
        json!({
            "schema_version": 3,
            "format_version": "0.7",
            "graph_id": "0192f3a0-0000-7000-8000-0000000000f1",
            "workspaces": {
                "root": { "path": ".", "enabled": true, "mdkg_dir": ".mdkg" }
            }
        })
        .to_string(),
    )
    .expect("config");

    let mut ids = Vec::with_capacity(200);
    let mut links = Vec::with_capacity(200);
    for i in 1..=200usize {
        let id = format!("task-0192f3a4-0000-7000-8000-{i:012x}");
        let body = match (i - 1) % 5 {
            3 => "\n## Requirements\n\n- R1: First requirement\n- R2: Second requirement\n",
            4 => "\n## Requirements\n\n- R1: Waived requirement\n",
            _ => "",
        };
        std::fs::write(
            dir.join(format!(".mdkg/work/{id}.md")),
            format!(
                "---\nid: {id}\ntype: task\ntitle: Task {i}\nstatus: todo\n\
                 created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n{body}"
            ),
        )
        .expect("write task");
        links.push(NodeLink::of(&id).expect("link"));
        ids.push(id);
    }

    crate::test_git::init(&dir, "main");
    git(&dir, &["add", "."]);
    crate::test_git::commit(&dir, &["-q", "-m", "init"]);

    // Create a lane commit merged with --no-ff so real git history is exercised.
    git(&dir, &["checkout", "-q", "-b", "lane"]);
    std::fs::write(dir.join("work.txt"), "lane change\n").expect("work");
    git(&dir, &["add", "work.txt"]);
    crate::test_git::commit(&dir, &["-q", "-m", "lane work"]);
    let fix_sha = git(&dir, &["rev-parse", "HEAD"]);
    git(&dir, &["checkout", "-q", "main"]);
    git(
        &dir,
        &["merge", "-q", "--no-ff", "lane", "-m", "merge lane"],
    );
    let head_sha = git(&dir, &["rev-parse", "HEAD"]);

    // Seed 200 tasks with varied ledger states, then close the writer cleanly.
    let store_path = dir.join(".git/mdkg/coord.sqlite");
    let wal_path = dir.join(".git/mdkg/coord.sqlite-wal");
    let shm_path = dir.join(".git/mdkg/coord.sqlite-shm");
    let lock_path = dir.join(".git/mdkg/graph-worktree.lock");

    let expected_upto = {
        let mut store = Store::open_for_repo(&dir, 60_000).expect("open store");
        let repo = crate::leases::repo::Repo::open(&dir, None, None).expect("repo");
        let open_err = || {
            Err(mdkg_graph::GraphError::usage(
                mdkg_format::Code::StoreReadOnly,
                "unused",
            ))
        };
        let seed_inputs = crate::entries::env::Inputs {
            now: 50_000,
            turn_marked: false,
            actor_named: None,
            open_store: &open_err,
            fail_after: None,
            launcher_read: None,
        };
        let repo_env = crate::entries::env::RepoEnv::git_only(&repo, &seed_inputs).expect("env");
        let env = SeedEnv(&repo_env);
        let mut ops: Vec<(usize, &'static str, Class, Op)> = Vec::new();
        for i in 0..200usize {
            match i % 5 {
                0 => {}
                1 => ops.push((
                    i,
                    "reviewer",
                    Class::Reviewer,
                    make_op(json!({
                        "op": "add",
                        "kind": "finding",
                        "severity": "major",
                        "title": format!("finding {i}")
                    })),
                )),
                2 => {
                    ops.push((
                        i,
                        "reviewer",
                        Class::Reviewer,
                        make_op(json!({
                            "op": "add",
                            "kind": "finding",
                            "severity": "major",
                            "title": format!("fixed {i}")
                        })),
                    ));
                    ops.push((
                        i,
                        "worker",
                        Class::Worker,
                        make_op(json!({
                            "op": "fix",
                            "entry": "F1",
                            "sha": fix_sha
                        })),
                    ));
                }
                3 => ops.push((
                    i,
                    "reviewer",
                    Class::Reviewer,
                    make_op(json!({
                        "op": "req",
                        "req": "R1",
                        "state": "met"
                    })),
                )),
                4 => {
                    ops.push((
                        i,
                        "coordinator",
                        Class::Coordinator,
                        make_op(json!({
                            "op": "req",
                            "req": "R1",
                            "state": "waived",
                            "text": "waived"
                        })),
                    ));
                    ops.push((
                        i,
                        "worker",
                        Class::Worker,
                        make_op(json!({
                            "op": "ask",
                            "title": format!("question {i}"),
                            "blocking": true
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
                now_ms: 50_000 + idx as u64,
            })
            .collect();
        store
            .entry_apply_all(&changes, &env)
            .expect("seed 200 tasks");
        store.entry_gates(&[], &env).expect("global upto").upto
    };

    assert!(expected_upto > 0);
    assert!(store_path.exists());
    assert!(
        !wal_path.exists(),
        "cold store must have no -wal before read"
    );
    assert!(
        !shm_path.exists(),
        "cold store must have no -shm before read"
    );
    assert!(!lock_path.exists());
    let cold_bytes = std::fs::read(&store_path).expect("cold store bytes");

    let kernel = Kernel::new(Options::default());
    let graph = kernel
        .open(&dir, OpenOptions::default())
        .expect("open graph");
    let call = graph.call(Caller::this_process()).expect("call");

    // 1. Run 200-task `entry.gate_many` over the cold store.
    let opens_before = mdkg_coord_sqlite::read_only_opens_on_this_thread();
    let gate_report = call.run(
        "entry.gate_many",
        &req("entry.gate_many", json!({ "nodes": ids })),
    );
    assert!(gate_report.failure.is_none(), "{gate_report:?}");
    assert_eq!(
        mdkg_coord_sqlite::read_only_opens_on_this_thread() - opens_before,
        1,
        "entry.gate_many must open the read-only store once for all 200 tasks"
    );
    assert!(!wal_path.exists(), "entry.gate_many must not create -wal");
    assert!(!shm_path.exists(), "entry.gate_many must not create -shm");
    assert!(
        !lock_path.exists(),
        "entry.gate_many must not create graph-worktree.lock"
    );
    assert_eq!(std::fs::read(&store_path).expect("bytes"), cold_bytes);

    let gate_data: crate::entries::records::GateManyData =
        serde_json::from_value(gate_report.data.expect("gate_many data")).expect("decode");
    assert_eq!(gate_data.at, head_sha);
    assert_eq!(gate_data.upto, expected_upto);
    assert_eq!(gate_data.gates.len(), 200);

    // 2. Run 200-task `entry.landing_order` over the cold store.
    let opens_before = mdkg_coord_sqlite::read_only_opens_on_this_thread();
    let landing_report = call.run(
        "entry.landing_order",
        &req("entry.landing_order", json!({ "nodes": ids })),
    );
    assert!(landing_report.failure.is_none(), "{landing_report:?}");
    assert_eq!(
        mdkg_coord_sqlite::read_only_opens_on_this_thread() - opens_before,
        1,
        "entry.landing_order must open the read-only store once for all 200 tasks"
    );
    assert!(
        !wal_path.exists(),
        "entry.landing_order must not create -wal"
    );
    assert!(
        !shm_path.exists(),
        "entry.landing_order must not create -shm"
    );
    assert!(
        !lock_path.exists(),
        "entry.landing_order must not create graph-worktree.lock"
    );
    assert_eq!(std::fs::read(&store_path).expect("bytes"), cold_bytes);

    let landing_data: crate::entries::records::LandingOrderData =
        serde_json::from_value(landing_report.data.expect("landing_order data")).expect("decode");
    assert_eq!(landing_data.at, head_sha);
    assert_eq!(landing_data.upto, expected_upto);
    assert_eq!(landing_data.landings.len(), 200);

    // 3. Compare scalar gates and landings across every state bucket.
    for i in [0usize, 1, 2, 3, 4, 195, 196, 197, 198, 199] {
        assert_scalar(
            &call,
            &ids[i],
            None,
            &gate_data.gates[i],
            Some(&landing_data.landings[i]),
        );
    }

    // Verify all 200 tasks' ok/failure/upto invariants directly.
    for (i, id) in ids.iter().enumerate() {
        let g = &gate_data.gates[i];
        assert_eq!(&g.node, id);
        assert_eq!(g.at, head_sha);
        match i % 5 {
            0 => {
                assert!(g.ok, "task {i} should pass");
                assert_eq!(g.upto, 0);
            }
            1 => {
                assert!(!g.ok);
                assert_eq!(g.failures[0]["reason"], "findings_open");
                assert!(g.upto > 0);
            }
            2 => {
                assert!(!g.ok);
                assert_eq!(g.failures[0]["reason"], "fixes_unverified");
                assert!(g.upto > 0);
            }
            3 => {
                assert!(!g.ok);
                assert_eq!(g.failures[0]["reason"], "requirements_open");
                assert_eq!(g.failures[0]["items"], json!(["R2"]));
                assert!(g.upto > 0);
            }
            4 => {
                assert!(!g.ok);
                assert_eq!(g.failures[0]["reason"], "input_required");
                assert!(g.upto > 0);
            }
            _ => unreachable!(),
        }
        let l = &landing_data.landings[i];
        assert_eq!(&l.node, id);
        assert_eq!(l.at, head_sha);
        assert!(l.ok);
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn gate_many_and_landing_order_absent_store_creates_no_files() {
    let dir = std::env::temp_dir().join(format!(
        "mdkg-api-batch-absent-{}",
        mdkg_format::Uuid7::now()
    ));
    std::fs::create_dir_all(dir.join(".mdkg/work")).expect("mkdir");
    std::fs::write(
        dir.join(".mdkg/config.json"),
        json!({
            "schema_version": 3,
            "format_version": "0.7",
            "graph_id": "0192f3a0-0000-7000-8000-0000000000f2",
            "workspaces": {
                "root": { "path": ".", "enabled": true, "mdkg_dir": ".mdkg" }
            }
        })
        .to_string(),
    )
    .expect("config");
    let clean_id = "task-0192f3a4-0000-7000-8000-000000000301";
    let req_id = "task-0192f3a4-0000-7000-8000-000000000302";
    std::fs::write(
        dir.join(".mdkg/work/clean.md"),
        format!(
            "---\nid: {clean_id}\ntype: task\ntitle: Clean\nstatus: todo\n\
             created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n"
        ),
    )
    .expect("clean");
    std::fs::write(
        dir.join(".mdkg/work/req.md"),
        format!(
            "---\nid: {req_id}\ntype: task\ntitle: Req\nstatus: todo\n\
             created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n\n## Requirements\n\n- R1: Must pass\n"
        ),
    )
    .expect("req");
    crate::test_git::init(&dir, "main");
    git(&dir, &["add", "."]);
    crate::test_git::commit(&dir, &["-q", "-m", "init"]);

    let store_path = dir.join(".git/mdkg/coord.sqlite");
    assert!(!store_path.exists());

    let kernel = Kernel::new(Options::default());
    let graph = kernel.open(&dir, OpenOptions::default()).expect("open");
    let call = graph.call(Caller::this_process()).expect("call");

    let gate_report = call.run(
        "entry.gate_many",
        &req("entry.gate_many", json!({ "nodes": [clean_id, req_id] })),
    );
    assert!(gate_report.failure.is_none(), "{gate_report:?}");
    let gate_data: crate::entries::records::GateManyData =
        serde_json::from_value(gate_report.data.expect("data")).expect("decode");
    assert_eq!(gate_data.upto, 0);
    assert!(gate_data.gates[0].ok);
    assert!(!gate_data.gates[1].ok);
    assert_eq!(
        gate_data.gates[1].failures[0]["reason"],
        "requirements_open"
    );

    let landing_report = call.run(
        "entry.landing_order",
        &req(
            "entry.landing_order",
            json!({ "nodes": [clean_id, req_id] }),
        ),
    );
    assert!(landing_report.failure.is_none(), "{landing_report:?}");
    let landing_data: crate::entries::records::LandingOrderData =
        serde_json::from_value(landing_report.data.expect("data")).expect("decode");
    assert_eq!(landing_data.upto, 0);
    assert_eq!(landing_data.landings.len(), 2);
    assert!(landing_data.landings.iter().all(|l| l.ok && !l.reviewed));

    assert!(!store_path.exists(), "must not create coord.sqlite");
    assert!(
        !dir.join(".git/mdkg/coord.sqlite-wal").exists(),
        "must not create -wal"
    );
    assert!(
        !dir.join(".git/mdkg/coord.sqlite-shm").exists(),
        "must not create -shm"
    );

    std::fs::remove_dir_all(&dir).ok();
}

mod history;
mod pending;
