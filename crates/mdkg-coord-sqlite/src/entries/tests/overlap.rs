//! Review rounds that overlap: two lanes' rounds open at one head, each
//! completing on its own, under the round cap.

use super::*;

/// Opens a code round on NODE_A over `base..head` for `reviewer`, from
/// review request `request`, against `env` (its round cap).
fn lane_round(
    s: &mut Store,
    env: &Fake,
    range: (&str, &str),
    reviewer: &str,
    request: &str,
) -> Result<(), EntryError> {
    let tx = s.conn.transaction().expect("tx");
    open_review_from_mail_in(
        &tx,
        &node(NODE_A),
        "review",
        (&sha(range.0), &sha(range.1)),
        &[reviewer.into()],
        "orchestrator",
        request,
        1,
        Some("first"),
        &Default::default(),
        RoundKind::Code,
        None,
        env,
    )?;
    tx.commit().expect("commit");
    Ok(())
}

fn round_state(s: &Store, id: &str) -> String {
    load(&s.conn, &node(NODE_A).uuid, id)
        .expect("load")
        .expect("round")
        .state
}

fn complete(s: &mut Store, env: &Fake, reviewer: &str, round: &str) -> Result<Applied, EntryError> {
    run_env(
        s,
        env,
        reviewer,
        Reviewer,
        json!({"op": "review.complete", "round": round, "range": "c1..c3", "verdict": "clean"}),
    )
}

#[test]
fn plain_req_requires_the_assigned_head() {
    let dir = Scratch::new("req-head");
    let mut s = dir.store();
    let mut env = Fake::new();
    lane_round(&mut s, &env, ("c1", "c2"), "reviewer", "first").expect("round");
    env.terms = "edited";
    let wrong = json!({"op": "req", "req": "R1", "state": "met", "at": "c3"});
    let result = run_env(&mut s, &env, "reviewer", Reviewer, wrong);
    assert_eq!(code(result), "entry.not_allowed");
    let missing = json!({"op": "req", "req": "R1", "state": "met"});
    let err = run_env(&mut s, &env, "reviewer", Reviewer, missing).expect_err("missing head");
    assert_eq!(err.code(), Some("entry.not_allowed"));
    assert!(err.to_string().contains("--at <sha>"));
    assert!(s.entry(&node(NODE_A).uuid, "R1").expect("read").is_none());
}

#[test]
fn plain_req_ignores_legacy_rounds() {
    let dir = Scratch::new("req-legacy");
    let mut s = dir.store();
    let env = Fake::new();
    lane_round(&mut s, &env, ("c1", "c2"), "reviewer", "first").expect("round");
    let mut round = entry_a(&s, "V1");
    round.data.remove("requirement_digests");
    crate::entries::rows::update(&s.conn, &round).expect("legacy round");
    let met = json!({"op": "req", "req": "R1", "state": "met"});
    run_env(&mut s, &env, "reviewer", Reviewer, met).expect("no head");
    let unmet = json!({"op": "req", "req": "R1", "state": "unmet", "at": "c3"});
    run_env(&mut s, &env, "reviewer", Reviewer, unmet).expect("another head");
}

#[test]
fn plain_req_checks_every_round_at_the_head() {
    let dir = Scratch::new("req-rounds");
    let mut s = dir.store();
    let mut env = Fake::new();
    lane_round(&mut s, &env, ("c1", "c3"), "reviewer", "first").expect("round");
    env.terms = "edited";
    env.round_terms[0].digest = "R1-edited".into();
    lane_round(&mut s, &env, ("c1", "c3"), "reviewer", "second").expect("round");
    let op = json!({"op": "req", "req": "R1", "state": "met", "at": "c3"});
    let result = run_env(&mut s, &env, "reviewer", Reviewer, op.clone());
    assert!(matches!(result, Err(EntryError::StaleRequirement { .. })));
    complete(&mut s, &env, "reviewer", "V1").expect("close old round");
    run_env(&mut s, &env, "reviewer", Reviewer, op).expect("revised terms");
    complete(&mut s, &env, "reviewer", "V2").expect("close new round");
    let other = json!({"op": "req", "req": "R2", "state": "met", "at": "c2"});
    let result = run_env(&mut s, &env, "reviewer", Reviewer, other);
    assert_eq!(code(result), "entry.not_allowed");
}

#[test]
fn empty_digests_never_match_verdicts_or_residuals() {
    let dir = Scratch::new("empty-digests");
    let mut s = dir.store();
    let met = json!({"op": "req", "req": "R1", "state": "met"});
    run(&mut s, "reviewer", Reviewer, met).expect("verdict");
    let issue = json!({"op": "add", "kind": "issue", "title": "later", "requirement": ["R2"]});
    run(&mut s, "worker", Worker, issue).expect("issue");
    let accept = json!({"op": "residual", "entry": "I1", "text": "later"});
    run(&mut s, "coordinator", Coordinator, accept).expect("residual");

    let mut met = entry_a(&s, "R1");
    let mut issue = entry_a(&s, "I1");
    met.data.insert("requirement_digest".into(), json!(""));
    let digests = json!({"R2": ""});
    issue.data.insert("requirement_digests".into(), digests);
    let keys = ["R1", "R2"].map(|id| RequirementKey {
        id: id.into(),
        digest: String::new(),
    });
    let gate = crate::entries::gate::evaluate_gate(
        &[met, issue],
        &keys,
        &sha("c3"),
        0,
        &Fake::new(),
        &s.conn,
        Starts::AtGate,
    )
    .expect("gate");
    assert_eq!(gate.failures[0].items, ["R1", "R2"]);
    let empty = crate::entries::batch::evaluate_empty_gate(&keys);
    assert_eq!(empty.failures[0].hint, gate.failures[0].hint);
    assert!(gate.failures[0].hint.contains("R1, R2"));
}

/// A fixture whose main merged c3 (the reviewed head) at m1, off c1.
fn landed() -> Fake {
    let mut env = Fake::new();
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "c3");
    env.paths.insert("c2", vec!["src/x.rs"]);
    env.trees
        .insert(("c3", "src/x.rs"), "100644 blob aaa\tsrc/x.rs");
    env
}

/// Two lanes' rounds (R1 and R2) open at one head before either
/// completes. Each closes on its own reviewer's completion, which can't
/// complete the other's; the gate holds while a finding of one is open
/// and passes once both are closed.
#[test]
fn two_lanes_rounds_at_one_head_each_complete_on_their_own() {
    let dir = Scratch::new("overlap");
    let mut s = dir.store();
    let env = landed();
    lane_round(&mut s, &env, ("c1", "c3"), "rev-a", "m-r1").expect("R1");
    lane_round(&mut s, &env, ("c1", "c3"), "rev-b", "m-r2").expect("R2");
    assert_eq!(
        (round_state(&s, "V1"), round_state(&s, "V2")),
        ("requested".into(), "requested".into())
    );
    // R2's reviewer can't complete R1's round, and R1's round is untouched.
    let other = complete(&mut s, &env, "rev-b", "V1");
    assert!(
        matches!(&other, Err(EntryError::NotAllowedOnNode { op, .. })
            if op.contains("a round that doesn't name you")),
        "{:?}",
        other.map(|_| ())
    );
    assert_eq!(round_state(&s, "V1"), "requested");
    // R2 records a finding; R1 completes clean and closes alone.
    run_env(&mut s, &env, "rev-b", Reviewer, finding("Off by one")).expect("finding");
    let a = complete(&mut s, &env, "rev-a", "V1").expect("R1 completes");
    assert_eq!(a.changed[0].id, "V1");
    assert_eq!(
        (round_state(&s, "V1"), round_state(&s, "V2")),
        ("closed".into(), "requested".into())
    );
    let gate = |s: &Store| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
            .expect("gate")
    };
    let held = gate(&s);
    assert!(
        held.failures.iter().any(|f| f.reason == "findings_open"),
        "{:?}",
        held.failures
    );
    // Its author marks the finding outdated; R2 then completes and closes.
    run_env(
        &mut s,
        &env,
        "rev-b",
        Reviewer,
        json!({"op": "outdated", "entry": "F1"}),
    )
    .expect("outdated");
    complete(&mut s, &env, "rev-b", "V2").expect("R2 completes");
    assert_eq!(round_state(&s, "V2"), "closed");
    let passed = gate(&s);
    assert!(passed.ok(), "{:?}", passed.failures);
}

/// The round cap counts the overlapping lanes' rounds as before: two code
/// rounds by default, so a third lane's (R3) is `entry.round_cap`, and a
/// graph whose cap is 3 takes all three with no override. Verify rounds
/// stay uncounted.
#[test]
fn three_lanes_need_a_cap_of_three_or_an_override() {
    let dir = Scratch::new("overlap-cap");
    let mut s = dir.store();
    let mut env = landed();
    for (lane, request) in [("rev-a", "m-r1"), ("rev-b", "m-r2")] {
        lane_round(&mut s, &env, ("c1", "c3"), lane, request).expect("within the cap");
    }
    let refused = lane_round(&mut s, &env, ("c1", "c3"), "rev-c", "m-r3");
    assert!(
        matches!(refused, Err(EntryError::RoundCap { .. })),
        "{refused:?}"
    );
    env.round_cap = 3;
    lane_round(&mut s, &env, ("c1", "c3"), "rev-c", "m-r3").expect("cap 3");
    for (lane, round) in [("rev-a", "V1"), ("rev-b", "V2"), ("rev-c", "V3")] {
        complete(&mut s, &env, lane, round).expect("completes");
        assert_eq!(round_state(&s, round), "closed");
    }
    let count = s.entry_round_count(&node(NODE_A), &env).expect("count");
    assert_eq!((count.rounds, count.cap, count.opens()), (3, 3, false));
}

/// F4: two lanes' rounds at c3, the later (V2) closing first while the
/// earlier (V1) is still requested. A verify round past c3 is refused
/// (`latest_round_open`), as it is when they close in order, and opens
/// once V1 closes too.
#[test]
fn a_verify_waits_for_an_earlier_lanes_round_that_closes_last() {
    let dir = Scratch::new("overlap-verify");
    let mut s = dir.store();
    let mut env = landed();
    env.parents.insert("c4", Some("c3"));
    lane_round(&mut s, &env, ("c1", "c3"), "rev-a", "m-r1").expect("V1");
    lane_round(&mut s, &env, ("c1", "c3"), "rev-b", "m-r2").expect("V2");
    complete(&mut s, &env, "rev-b", "V2").expect("V2 closes first");
    assert_eq!(round_state(&s, "V1"), "requested");
    let verify = |s: &mut Store, request: &str| {
        s.entry_open_round(
            &node(NODE_A),
            "review",
            ("c1", "c4"),
            &["rev-b".into()],
            "orchestrator",
            request,
            1,
            RoundKind::Verify,
            &env,
        )
    };
    match verify(&mut s, "m-v1") {
        Err(e @ EntryError::VerifyRefused { .. }) => {
            assert_eq!(e.data()["why"], "latest_round_open");
        }
        other => panic!("a verify with V1 open: {other:?}"),
    }
    assert!(
        load(&s.conn, &node(NODE_A).uuid, "V3")
            .expect("load")
            .is_none(),
        "the refusal opens nothing"
    );
    complete(&mut s, &env, "rev-a", "V1").expect("V1 closes");
    verify(&mut s, "m-v2")
        .expect("both lanes closed")
        .expect("a verify round");
}

/// F5: a rewrite drops F1's verified fix (c2), and two lanes' rounds open
/// at the rebuilt head e2. The earlier lane's reviewer (V2's) may reopen
/// F1 there, as the later lane's (V3's) may; a reviewer neither names
/// can't.
#[test]
fn either_lanes_reviewer_at_the_latest_head_reopens_a_dropped_verified_fix() {
    let dir = Scratch::new("overlap-reopen");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("e2", Some("e1"));
    env.round_cap = 3;
    run_env(&mut s, &env, "rev-a", Reviewer, finding("Off by one")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    lane_round(&mut s, &env, ("c1", "c3"), "rev-a", "m-r1").expect("V1");
    run_env(
        &mut s,
        &env,
        "rev-a",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c3"}),
    )
    .expect("verify");
    complete(&mut s, &env, "rev-a", "V1").expect("V1 closes");
    lane_round(&mut s, &env, ("c1", "e2"), "rev-a", "m-r2").expect("V2");
    lane_round(&mut s, &env, ("c1", "e2"), "rev-b", "m-r3").expect("V3");
    let reopen =
        json!({"op": "reopen", "entry": "F1", "at": "e2", "text": "c2 dropped by the rewrite"});
    let other = run_env(&mut s, &env, "rev-c", Reviewer, reopen.clone());
    assert_eq!(
        code(other),
        "entry.not_allowed",
        "a reviewer no round at e2 names"
    );
    run_env(&mut s, &env, "rev-a", Reviewer, reopen).expect("the earlier lane reopens");
    let f = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f.state, "reopened");
}

/// F4 (V3): a graph round (V1) left requested, then a code round (V2) at
/// c3 that closes. A verify round past c3 is refused while V1 is still
/// under review (`latest_round_open`), though V1 is older than V2 and no
/// code round, and opens once V1 closes.
#[test]
fn a_verify_waits_for_an_earlier_graph_round_still_open() {
    let dir = Scratch::new("overlap-verify-graph");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("c4", Some("c3"));
    env.graph_heads = vec!["e1"];
    let a = node(NODE_A);
    open_over(&mut s, &env, &a, ("c1", "e1"), "g1", RoundKind::Graph)
        .expect("a design round")
        .expect("V1");
    open_over(&mut s, &env, &a, ("c1", "c3"), "m1", RoundKind::Code)
        .expect("a code round")
        .expect("V2");
    s.conn
        .execute(
            "UPDATE entries SET state = 'closed' WHERE node_uuid = ?1 AND entry_id = 'V2'",
            params![a.uuid],
        )
        .expect("V2 closes");
    assert_eq!(round_state(&s, "V1"), "requested");
    match open_over(&mut s, &env, &a, ("c1", "c4"), "v1", RoundKind::Verify) {
        Err(e @ EntryError::VerifyRefused { .. }) => {
            assert_eq!(e.data()["why"], "latest_round_open");
        }
        other => panic!("a verify with graph V1 open: {other:?}"),
    }
    assert!(
        load(&s.conn, &a.uuid, "V3").expect("load").is_none(),
        "the refusal opens nothing"
    );
    close_rounds(&mut s, &a);
    open_over(&mut s, &env, &a, ("c1", "c4"), "v2", RoundKind::Verify)
        .expect("every round closed")
        .expect("a verify round");
}
