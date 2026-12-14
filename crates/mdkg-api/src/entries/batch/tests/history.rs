use super::*;

/// F1: Explicit `OpenOptions::default().read_only(true)` calls for BOTH
/// `entry.gate_many` and `entry.landing_order` succeed on a closed/cold WAL
/// store (both `-wal` and `-shm` absent) with zero sidecars created, and
/// also succeed on a live WAL store.
/// Historical reads with repeated task IDs choose the same merge as
/// `done --at` when two merges brought the topic into history.
#[test]
fn gate_many_and_landing_order_explicit_read_only_cold_and_historical_repeated_ids() {
    let dir = std::env::temp_dir().join(format!(
        "mdkg-api-batch-ro-cold-{}",
        mdkg_format::Uuid7::now()
    ));
    std::fs::create_dir_all(dir.join(".mdkg/work")).expect("mkdir");
    std::fs::write(
        dir.join(".mdkg/config.json"),
        json!({
            "schema_version": 3,
            "format_version": "0.7",
            "graph_id": "0192f3a0-0000-7000-8000-0000000000f3",
            "workspaces": {
                "root": { "path": ".", "enabled": true, "mdkg_dir": ".mdkg" }
            }
        })
        .to_string(),
    )
    .expect("config");

    let id1 = "task-0192f3a4-0000-7000-8000-000000000401";
    let id2 = "task-0192f3a4-0000-7000-8000-000000000402";
    for (file, id, body) in [
        ("t1.md", id1, ""),
        ("t2.md", id2, "\n## Requirements\n\n- R1: Req one\n"),
    ] {
        std::fs::write(
            dir.join(".mdkg/work").join(file),
            format!(
                "---\nid: {id}\ntype: task\ntitle: Task {id}\nstatus: todo\n\
                 created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n{body}"
            ),
        )
        .expect("write task");
    }
    crate::test_git::init(&dir, "main");
    git(&dir, &["add", "."]);
    crate::test_git::commit(&dir, &["-q", "-m", "init"]);

    git(&dir, &["branch", "integration"]);
    git(&dir, &["checkout", "-q", "-b", "topic"]);
    std::fs::write(dir.join("feat.txt"), "topic change\n").expect("feat");
    git(&dir, &["add", "feat.txt"]);
    crate::test_git::commit(&dir, &["-q", "-m", "topic work"]);
    let topic_sha = git(&dir, &["rev-parse", "HEAD"]);
    git(&dir, &["checkout", "-q", "integration"]);
    git(
        &dir,
        &["merge", "-q", "--no-ff", "topic", "-m", "merge topic"],
    );
    let merge_sha = git(&dir, &["rev-parse", "HEAD"]);
    git(&dir, &["checkout", "-q", "main"]);
    git(
        &dir,
        &[
            "merge",
            "-q",
            "--no-ff",
            "integration",
            "-m",
            "merge branch",
        ],
    );
    let top_sha = git(&dir, &["rev-parse", "HEAD"]);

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
        let link1 = NodeLink::of(id1).expect("link1");
        let op = make_op(json!({
            "op": "add",
            "kind": "finding",
            "severity": "major",
            "title": "open major"
        }));
        let change = Change {
            op: &op,
            actor: "reviewer",
            class: Class::Reviewer,
            node: Some(&link1),
            message: None,
            turn: None,
            now_ms: 50_001,
        };
        store.entry_apply_all(&[change], &env).expect("seed");
        store.entry_gates(&[], &env).expect("upto").upto
    };

    assert!(store_path.exists());
    assert!(!wal_path.exists(), "cold store must have no -wal");
    assert!(!shm_path.exists(), "cold store must have no -shm");
    let cold_bytes = std::fs::read(&store_path).expect("cold bytes");

    let kernel = Kernel::new(Options::default());
    let ro = OpenOptions::default().read_only(true);
    let inputs = crate::CallInputs::default();

    // Explicit read-only `entry.gate_many` on cold WAL store with repeated task IDs and `--at`.
    let gate_spec = crate::find("entry.gate_many").expect("gate_many spec");
    let ro_gate_graph = kernel
        .open_for(&dir, ro, gate_spec, &inputs)
        .expect("open_for read_only gate_many");
    let ro_gate_call = ro_gate_graph
        .call(Caller::this_process())
        .expect("ro gate call");
    let gate_report = ro_gate_call.run(
        "entry.gate_many",
        &req(
            "entry.gate_many",
            json!({ "nodes": [id1, id2, id1], "at": topic_sha }),
        ),
    );
    assert!(gate_report.failure.is_none(), "{gate_report:?}");
    assert!(
        !wal_path.exists() && !shm_path.exists() && !lock_path.exists(),
        "explicit read_only gate_many must create zero sidecars"
    );
    assert_eq!(std::fs::read(&store_path).expect("bytes"), cold_bytes);

    let gate_data: crate::entries::records::GateManyData =
        serde_json::from_value(gate_report.data.expect("gate data")).expect("decode");
    assert_eq!(gate_data.at, topic_sha);
    assert_eq!(gate_data.upto, expected_upto);
    assert_eq!(gate_data.gates.len(), 3);
    assert_eq!(gate_data.gates[0].at, merge_sha);
    assert_eq!(gate_data.gates[0].head.as_deref(), Some(topic_sha.as_str()));
    assert_eq!(gate_data.gates[1].at, merge_sha);
    assert_eq!(gate_data.gates[1].head.as_deref(), Some(topic_sha.as_str()));
    assert_eq!(
        serde_json::to_value(&gate_data.gates[0]).expect("g0"),
        serde_json::to_value(&gate_data.gates[2]).expect("g2"),
        "repeated task ID must produce identical gate verdict"
    );

    // Explicit read-only `entry.landing_order` on cold WAL store.
    let land_spec = crate::find("entry.landing_order").expect("landing_order spec");
    let ro_land_graph = kernel
        .open_for(&dir, ro, land_spec, &inputs)
        .expect("open_for read_only landing_order");
    let ro_land_call = ro_land_graph
        .call(Caller::this_process())
        .expect("ro land call");
    let land_report = ro_land_call.run(
        "entry.landing_order",
        &req("entry.landing_order", json!({ "nodes": [id1, id2] })),
    );
    assert!(land_report.failure.is_none(), "{land_report:?}");
    assert!(
        !wal_path.exists() && !shm_path.exists() && !lock_path.exists(),
        "explicit read_only landing_order must create zero sidecars"
    );
    assert_eq!(std::fs::read(&store_path).expect("bytes"), cold_bytes);
    let land_data: crate::entries::records::LandingOrderData =
        serde_json::from_value(land_report.data.expect("land data")).expect("decode");
    assert_eq!(land_data.at, top_sha);
    assert_eq!(land_data.upto, expected_upto);
    assert_eq!(land_data.landings.len(), 2);

    // Also verify explicit read-only succeeds on a LIVE WAL store (both sidecars present).
    {
        let _live = Store::open_for_repo(&dir, 60_000).expect("hold live WAL");
        assert!(wal_path.exists() && shm_path.exists());
        let live_gate = ro_gate_call.run(
            "entry.gate_many",
            &req(
                "entry.gate_many",
                json!({ "nodes": [id1, id2], "at": topic_sha }),
            ),
        );
        assert!(live_gate.failure.is_none(), "{live_gate:?}");
        let live_land = ro_land_call.run(
            "entry.landing_order",
            &req("entry.landing_order", json!({ "nodes": [id1, id2] })),
        );
        assert!(live_land.failure.is_none(), "{live_land:?}");
    }

    for (idx, id) in [id1, id2].into_iter().enumerate() {
        assert_scalar(
            &ro_gate_call,
            id,
            Some(&topic_sha),
            &gate_data.gates[idx],
            Some(&land_data.landings[idx]),
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// F4: On an absent coordinator store, historical `entry.gate_many --at <topic_sha>`
/// applies the exact scalar `merges_bringing` merge-selection rule (reporting
/// `at = merge_sha`, `head = Some(topic_sha)`), creates zero store files, and
/// matches the scalar gate on an empty ledger.
#[test]
fn gate_many_absent_store_historical_merge_matches_scalar_without_creating_store() {
    let dir = std::env::temp_dir().join(format!(
        "mdkg-api-batch-absent-hist-{}",
        mdkg_format::Uuid7::now()
    ));
    std::fs::create_dir_all(dir.join(".mdkg/work")).expect("mkdir");
    std::fs::write(
        dir.join(".mdkg/config.json"),
        json!({
            "schema_version": 3,
            "format_version": "0.7",
            "graph_id": "0192f3a0-0000-7000-8000-0000000000f4",
            "workspaces": {
                "root": { "path": ".", "enabled": true, "mdkg_dir": ".mdkg" }
            }
        })
        .to_string(),
    )
    .expect("config");

    let clean_id = "task-0192f3a4-0000-7000-8000-000000000501";
    let req_id = "task-0192f3a4-0000-7000-8000-000000000502";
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

    // Topic commit brought into main via `--no-ff` merge.
    git(&dir, &["checkout", "-q", "-b", "lane"]);
    std::fs::write(dir.join("work.txt"), "lane change\n").expect("work");
    git(&dir, &["add", "work.txt"]);
    crate::test_git::commit(&dir, &["-q", "-m", "lane work"]);
    let topic_sha = git(&dir, &["rev-parse", "HEAD"]);
    git(&dir, &["checkout", "-q", "main"]);
    git(
        &dir,
        &["merge", "-q", "--no-ff", "lane", "-m", "merge lane"],
    );
    let merge_sha = git(&dir, &["rev-parse", "HEAD"]);

    let store_path = dir.join(".git/mdkg/coord.sqlite");
    assert!(!store_path.exists());

    let kernel = Kernel::new(Options::default());
    let gate_spec = crate::find("entry.gate_many").expect("gate_many");
    let graph = kernel
        .open_for(
            &dir,
            OpenOptions::default().read_only(true),
            gate_spec,
            &crate::CallInputs::default(),
        )
        .expect("open_for read_only");
    let call = graph.call(Caller::this_process()).expect("call");

    let report = call.run(
        "entry.gate_many",
        &req(
            "entry.gate_many",
            json!({ "nodes": [clean_id, req_id], "at": topic_sha }),
        ),
    );
    assert!(report.failure.is_none(), "{report:?}");
    assert!(
        !store_path.exists(),
        "absent-store historical batch must create zero store files"
    );
    assert!(!dir.join(".git/mdkg/coord.sqlite-wal").exists());
    assert!(!dir.join(".git/mdkg/coord.sqlite-shm").exists());

    let data: crate::entries::records::GateManyData =
        serde_json::from_value(report.data.expect("data")).expect("decode");
    assert_eq!(data.at, topic_sha);
    assert_eq!(data.upto, 0);
    assert_eq!(data.gates.len(), 2);
    for g in &data.gates {
        assert_eq!(g.at, merge_sha, "must report landing merge as at");
        assert_eq!(
            g.head.as_deref(),
            Some(topic_sha.as_str()),
            "must report topic SHA as head"
        );
    }
    assert!(data.gates[0].ok);
    assert!(!data.gates[1].ok);

    for (idx, id) in [clean_id, req_id].into_iter().enumerate() {
        assert_scalar(&call, id, Some(&topic_sha), &data.gates[idx], None);
    }
    assert!(!store_path.exists());

    std::fs::remove_dir_all(&dir).ok();
}
