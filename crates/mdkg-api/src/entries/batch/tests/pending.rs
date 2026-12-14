//! Registry to real Git and SQLite, including the committed agent definition.
use super::*;
use mdkg_coord_sqlite::entries::rounds::RoundKind;

const NODE: &str = "task-0192f3a4-0000-7000-8000-000000000401";

#[test]
fn pending_wave_retained_fix_hint_reopens_supersedes_and_reattests() {
    use super::super::{GateData, pending_wave::Refusal, refusal};

    let gate = GateData::of(NODE.into(), "candidate".into(), None, Default::default());
    let d = refusal(
        &gate,
        Refusal::Supersede {
            entry: "F1".into(),
            commit: "old-sha".into(),
        },
    );
    assert!(d.message.contains("F1") && d.message.contains("old-sha"));
    let hint = d.hint.unwrap();
    assert!(hint.contains(&format!("entry reopen {NODE} F1 --at candidate")));
    assert!(hint.contains(&format!("entry fix {NODE} F1 --sha <new> --supersede")));
    assert!(hint.contains(&format!("entry attest {NODE} F1 --at candidate")));
    assert!(!hint.contains("review_request"));
}

#[test]
fn pending_wave_is_scalar_advisory_and_byte_invariant() {
    let dir = std::env::temp_dir().join(format!("mdkg-api-pending-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
    std::fs::create_dir_all(dir.join(".mdkg/agents")).unwrap();
    let write = |path: &str, value: &str| std::fs::write(dir.join(path), value).unwrap();
    write(".mdkg/config.json", &json!({
        "schema_version":3, "format_version":"0.7", "graph_id":"0192f3a0-0000-7000-8000-0000000000f3",
        "workspaces":{"root":{"path":".","enabled":true,"mdkg_dir":".mdkg"}}
    }).to_string());
    write(
        ".mdkg/work/task.md",
        &format!(
            "---\nid: {NODE}\ntype: task\ntitle: Pending\nstatus: todo\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n"
        ),
    );
    write(".mdkg/agents/worker.json", &json!({"schema":"mdkg.agent.v1", "harness":"codex", "role":"worker","reports_to":"orchestrator","mode":"auto"}).to_string());
    crate::test_git::init(&dir, "main");
    let commit = |text: &str| {
        write("code", text);
        git(&dir, &["add", "."]);
        crate::test_git::commit(&dir, &["-qm", text]);
        git(&dir, &["rev-parse", "HEAD"])
    };
    let base = commit("base");
    git(&dir, &["checkout", "-qb", "lane"]);
    let head = commit("reviewed");
    let at = commit("fix");
    git(
        &dir,
        &[
            "worktree",
            "add",
            "-q",
            ".worktrees/graph",
            "-b",
            "mdkg-graph",
            &base,
        ],
    );
    git(
        &dir,
        &[
            "config",
            "mdkg.graph.0192f3a0-0000-7000-8000-0000000000f3.worktree",
            "graph",
        ],
    );
    let kernel = Kernel::new(Options::default());
    let gate = |args| {
        let call = kernel
            .open_for(
                &dir,
                OpenOptions::default(),
                crate::find("entry.gate").unwrap(),
                &crate::CallInputs::default(),
            )
            .unwrap()
            .call(Caller::this_process())
            .unwrap();
        call.run("entry.gate", &req("entry.gate", args))
    };
    let p = json!({"lane":"worker","base":base});
    let ask = json!({"node":NODE,"at":at,"pending_wave":p});
    // Compare the exact serialized wire data of an ordinary empty gate.
    let empty = gate(json!({"node":NODE,"at":at}));
    assert_eq!(
        serde_json::to_vec(&empty.data).unwrap(),
        serde_json::to_vec(
            &json!({"node":NODE,"at":at,"ok":true,"upto":0,"failures":[],"warnings":[]})
        )
        .unwrap()
    );
    assert!(
        serde_json::from_value::<super::super::GateManyRequest>(
            json!({"nodes":[NODE],"at":at,"pending_wave":p})
        )
        .is_err()
    );
    let absent = gate(ask.clone());
    assert!(absent.failure.is_none(), "{absent:?}");
    assert!(absent.data.unwrap().get("pending_wave").is_none());
    let path = dir.join(".git/mdkg/coord.sqlite");
    assert!(!path.exists());

    let node = NodeLink::of(NODE).unwrap();
    let repo = crate::leases::repo::Repo::open(&dir, None, None).unwrap();
    let inputs = crate::entries::env::Inputs {
        now: 1,
        turn_marked: false,
        actor_named: None,
        open_store: &|| unreachable!(),
        fail_after: None,
        launcher_read: None,
    };
    let repo_env = crate::entries::env::RepoEnv::git_only(&repo, &inputs).unwrap();
    let env = SeedEnv(&repo_env);
    let apply = |s: &mut Store, actor, class, value| {
        s.entry_apply(
            &Change {
                op: &make_op(value),
                actor,
                class,
                node: Some(&node),
                message: None,
                turn: None,
                now_ms: 5,
            },
            &env,
        )
        .unwrap();
    };
    let mut store = Store::open_for_repo(&dir, 60_000).unwrap();
    store
        .entry_open_round(
            &node,
            "review",
            (&base, &head),
            &["human:reviewer".into()],
            "worker",
            "first",
            1,
            RoundKind::Code,
            &env,
        )
        .unwrap();
    apply(
        &mut store,
        "human:reviewer",
        Class::Person,
        json!({"op":"review.complete","round":"V1","range":format!("{base}..{head}"),"verdict":"clean"}),
    );
    store
        .entry_open_round(
            &node,
            "review",
            (&base, &head),
            &["human:reviewer".into()],
            "worker",
            "request",
            1,
            RoundKind::Code,
            &env,
        )
        .unwrap();
    apply(
        &mut store,
        "human:reviewer",
        Class::Person,
        json!({"op":"add","kind":"finding","title":"fix it","severity":"minor"}),
    );
    apply(
        &mut store,
        "human:reviewer",
        Class::Person,
        json!({"op":"review.complete","round":"V2","range":format!("{base}..{head}"),"verdict":"findings"}),
    );
    apply(
        &mut store,
        "worker",
        Class::Worker,
        json!({"op":"fix","entry":"F1","sha":at}),
    );
    let incomplete = gate(json!({"node":NODE, "at":head, "pending_wave":p}));
    assert!(
        incomplete
            .diagnostics
            .iter()
            .any(|d| d.message.contains("F1")
                && d.message.contains(&at)
                && d.hint
                    .as_deref()
                    .is_some_and(|h| h.contains("entry fix") && !h.contains("entry attest"))),
        "{incomplete:?}"
    );
    let missing = gate(ask.clone());
    assert!(
        missing.diagnostics.iter().any(|d| d
            .hint
            .as_deref()
            .is_some_and(|h| h.contains(&format!("entry attest {NODE} F1 --at {at}")))),
        "{missing:?}"
    );
    apply(
        &mut store,
        "worker",
        Class::Worker,
        json!({"op":"attest","entry":"F1","at":at}),
    );
    let close = store.entry_gate(&node.uuid, &[], &at, &repo_env).unwrap();
    assert!(!close.ok());
    assert!(close.attested.is_empty());
    drop(store);
    let before = std::fs::read(&path).unwrap();
    let ordinary = gate(json!({"node":NODE,"at":at}));
    let proof = gate(ask.clone());
    assert_eq!(ordinary.failure, proof.failure);
    assert_eq!(ordinary.diagnostics, proof.diagnostics);
    assert_eq!(
        proof.data.as_ref().unwrap()["failures"][0]["data"]["uncovered"][0]["why"],
        "fast_forward"
    );
    let mut data = proof.data.clone().unwrap();
    assert_eq!(
        data["pending_wave"],
        json!({"lane":"worker","base":base,"round":"V2","fixes":[{"entry":"F1","blocking":false,"commits":[at]}]}),
        "{proof:?}"
    );
    assert_eq!(data["final_round"], "V1");
    assert_eq!(data["warnings"][0]["reason"], "fixes_unverified");
    data.as_object_mut().unwrap().remove("pending_wave");
    let expected = super::super::GateData::of(NODE.into(), at.clone(), None, close);
    assert_eq!(
        serde_json::to_vec(&data).unwrap(),
        serde_json::to_vec(&json!(expected)).unwrap()
    );
    assert_eq!(
        serde_json::to_vec(&ordinary.data).unwrap(),
        serde_json::to_vec(&data).unwrap()
    );
    let again = gate(json!({"node":NODE,"at":at}));
    assert_eq!(
        serde_json::to_vec(&ordinary.data).unwrap(),
        serde_json::to_vec(&again.data).unwrap()
    );
    for bad in [
        json!({"node":NODE,"pending_wave":p}),
        json!({"node":NODE,"at":&at[..12],"pending_wave":p}),
        json!({"node":NODE,"at":at,"pending_wave":{"base":at,"lane":"worker"}}),
        json!({"node":NODE,"at":at,"pending_wave":{"base":&base[..10],"lane":"worker"}}),
        json!({"node":NODE,"at":at,"pending_wave":{"base":base,"lane":"human:reviewer"}}),
    ] {
        let refused = gate(bad);
        assert!(
            refused.data.as_ref().unwrap().get("pending_wave").is_none(),
            "{refused:?}"
        );
    }
    assert_eq!(before, std::fs::read(&path).unwrap());
    assert!(!path.with_extension("sqlite-wal").exists());
    assert!(!path.with_extension("sqlite-shm").exists());
    git(&dir, &["checkout", "-qb", "integration", "main"]);
    git(&dir, &["merge", "-q", "--no-ff", "lane", "-m", "land"]);
    let redirected = gate(ask).data.unwrap();
    assert_eq!(redirected["head"], at);
    assert!(redirected.get("pending_wave").is_none());
    std::fs::remove_dir_all(dir).unwrap();
}
