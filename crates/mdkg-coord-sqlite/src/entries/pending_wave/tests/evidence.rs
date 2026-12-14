use super::*;
use crate::entries::{ReviewImportEvidence, rows, settle::import_findings};

fn imported_case(second: bool) -> Case {
    let mut c = Case::new();
    let text = "F9: major. Missed a case";
    if second {
        c.add("peer", text, "major");
    }
    c.open("one", &["rev"], RoundKind::Code);
    let mut round = c.s.entry(&c.node.uuid, "V1").unwrap().unwrap();
    let proof = ReviewImportEvidence {
        reviewer: "rev",
        launcher: "host",
        turn: "turn",
        message: "answer",
        digest: "test",
        requests: &["one".into()],
        now_ms: 5,
    };
    round.data.insert(
        "review_imports".into(),
        json!({"answer":{"message":"answer","reviewer":"rev","sha":sha(2),"launcher":"host"}}),
    );
    let op = Op::from_object(
        json!({"op":"add","kind":"finding","title":"import"})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    let change = Change {
        op: &op,
        actor: "host",
        class: Class::Other,
        node: None,
        message: Some("answer"),
        turn: Some("turn"),
        now_ms: 5,
    };
    import_findings(
        &c.s.conn,
        &mut round,
        &proof,
        "major",
        text,
        &sha(2),
        &change,
        &c.git,
    )
    .unwrap();
    c.fix("F1", 3);
    c.attest("F1", 3);
    c
}

#[test]
fn imported_open_and_second_bind_exact_message_reviewer_round_and_finding() {
    for second in [false, true] {
        let c = imported_case(second);
        let mut f = c.s.entry(&c.node.uuid, "F1").unwrap().unwrap();
        let mut r = c.s.entry(&c.node.uuid, "V1").unwrap().unwrap();
        let proof = c.bound_proof(3, 1).unwrap();
        assert_eq!(proof.round, "V1");
        assert_eq!(proof.fixes[0].entry, "F1");
        let original = r.clone();
        for pointer in [
            "/answer/message",
            "/answer/reviewer",
            "/answer/findings/opened/0/entry",
            "/answer/findings/opened/0/label",
        ] {
            *r.data
                .get_mut("review_imports")
                .unwrap()
                .pointer_mut(pointer)
                .unwrap() = json!("other");
            rows::update(&c.s.conn, &r).unwrap();
            assert!(c.proof(3).is_err(), "{pointer}");
            r = original.clone();
        }
        rows::update(&c.s.conn, &r).unwrap();
        let provenance = if second {
            &mut f.data.get_mut("seconds").unwrap()[0]
        } else {
            f.data.get_mut("recorded").unwrap()
        };
        provenance["round"] = json!("V2");
        rows::update(&c.s.conn, &f).unwrap();
        assert!(c.proof(3).is_err());
    }
}

#[test]
fn snapshot_binds_verdict_and_fix_event_to_the_same_read() {
    let c = Case::ready();
    c.git.concurrent.replace(Some(c.dir.join("coord.sqlite")));
    assert_eq!(c.proof(3).unwrap()[0].commits, [sha(3)]);
    assert!(c.git.concurrent.borrow().is_none());
    assert_eq!(
        c.proof(3),
        Err(Refusal::MissingCommit {
            entry: "F1".into(),
            commit: sha(4)
        })
    );
}

#[test]
fn pending_never_settles_or_changes_close() {
    use crate::entries::settle::{Settle, SettleError, settle_in};
    let c = Case::ready();
    let before = c.s.entry_gate(&c.node.uuid, &[], &sha(3), &c.git).unwrap();
    assert_eq!(c.proof(3).unwrap().len(), 1);
    let settle = Settle {
        node: &c.node,
        requirements: &[],
        at: &sha(3),
        revision: "revision",
        changeset: None,
        reason: None,
    };
    let Err(SettleError::Gate(gate)) = settle_in(&c.s.conn, "lane", &settle, &c.git) else {
        panic!("settled pending fixes")
    };
    assert_eq!(*gate, before);
}

#[test]
fn malformed_mixed_and_individual_rows_are_ineligible() {
    let c = Case::ready();
    let mut g = c.s.entry_gate(&c.node.uuid, &[], &sha(3), &c.git).unwrap();
    let pending = BTreeSet::from([sha(3)]);
    let index = g
        .failures
        .iter()
        .position(|f| f.reason == "not_covered")
        .unwrap();
    let fast = g.failures[index].data["uncovered"][0].clone();
    let linear = json!({"commit":sha(2),"why":"linear_landing","paths":[],"note":landing::Note::Unanchored.text()});
    for rows in [
        json!([]),
        json!([{}]),
        json!([fast, linear]),
        json!([{"why":"fast_forward","commit":sha(3),"paths":[]}]),
        json!([{"why":"linear_landing","commit":sha(2),"paths":[],"note":landing::Note::Unread.text()}]),
        json!([{"why":"fast_forward","commit":sha(4),"paths":["code"]}]),
    ] {
        g.failures[index].data["uncovered"] = rows;
        assert!(check_uncovered(&g, &pending).is_err());
    }
    g.failures[index].data["uncovered"] = json!([linear]);
    assert!(check_uncovered(&g, &pending).is_ok());
    g.failures[index].items.push("F0".into());
    assert!(check_uncovered(&g, &pending).is_err());
}

#[test]
fn earlier_or_sibling_commits_are_never_post_review_fixes() {
    let mut c = Case::reviewed();
    c.fix("F1", 2);
    c.attest("F1", 3);
    assert!(c.proof(3).is_err());
    let mut c = Case::reviewed();
    c.git.parents.insert(3, vec![1]);
    c.git.parents.insert(4, vec![2, 3]);
    c.fix("F1", 3);
    c.attest("F1", 4);
    assert!(c.proof(4).is_err());
}

#[test]
fn landed_part_is_checked_but_only_pending_part_is_listed() {
    let mut c = Case::reviewed();
    c.sql("UPDATE entries SET data=json_remove(data,'$.anchored') WHERE entry_id='V1'");
    c.act(
        "lane",
        json!({"op":"fix","entry":"F1","sha":sha(3),"commits":[sha(4)]}),
    );
    c.git.tips.push(3);
    c.attest("F1", 4);
    assert_eq!(c.at(4, 3).unwrap()[0].commits, [sha(4)]);
    c.git.parents.insert(4, vec![2]);
    assert_eq!(
        c.at(4, 3),
        Err(Refusal::MissingCommit {
            entry: "F1".into(),
            commit: sha(3)
        })
    );
}

#[test]
fn clean_verdict_and_unreadable_fix_log_cannot_grant_proof() {
    let mut c = Case::new();
    c.open("one", &["rev"], RoundKind::Code);
    c.add("rev", "bug", "minor");
    c.complete("rev", "V1", "clean");
    c.fix("F1", 3);
    c.attest("F1", 3);
    assert!(c.proof(3).is_err());

    let c = Case::ready();
    c.sql("UPDATE entry_events SET log_seq=9999 WHERE op='fix'");
    assert!(c.proof(3).is_err());
    c.sql("UPDATE entry_events SET log_seq=NULL WHERE op='fix'");
    assert!(c.proof(3).is_ok());
}

#[test]
fn a_reviewed_side_is_covered_but_does_not_supply_task_fixes() {
    let mut c = Case::ready();
    c.sql("UPDATE entries SET data=json_remove(data,'$.anchored') WHERE entry_id='V1'");
    c.git.parents.insert(9, vec![1]);
    c.git.parents.insert(4, vec![3, 9]);
    assert!(c.proof(4).is_err());
    let task = std::mem::replace(
        &mut c.node,
        NodeLink::of("task-0192f3a4-0000-7000-8000-000000000402").unwrap(),
    );
    c.git.head = 9;
    c.open("other", &["rev"], RoundKind::Code);
    c.complete("rev", "V1", "clean");
    c.node = task;
    assert_eq!(c.proof(4).unwrap()[0].commits, [sha(3)]);
}

#[test]
fn live_role_overlap_survives_open_abandoned_and_other_holder_outcomes() {
    use crate::entries::reads::RoundHead;
    for assignee in ["rev", "role:second"] {
        for outcome in ["open", "abandoned", "other holder"] {
            let mut c = Case::new();
            c.open("one", &["role:reviewer"], RoundKind::Code);
            c.open("two", &[assignee], RoundKind::Code);
            c.add("rev", "ambiguous", "major");
            c.complete("rev", "V2", "findings");
            match outcome {
                "abandoned" => {
                    let first = RoundHead {
                        node_uuid: c.node.uuid.clone(),
                        id: "V1".into(),
                        head: sha(2),
                        tasks: None,
                    };
                    assert_eq!(
                        c.s.abandon_rounds(&[first], "lane", "dropped", "coordinator", 6)
                            .unwrap()
                            .len(),
                        1
                    );
                }
                "other holder" => c.complete("rev2", "V1", "clean"),
                "open" => {}
                _ => unreachable!(),
            }
            c.fix("F1", 3);
            c.attest("F1", 3);
            assert!(c.proof(3).is_err(), "{assignee} / {outcome}");
        }
    }
}

#[test]
fn same_head_clean_then_findings_proves_second_round_without_changing_gate() {
    let mut c = Case::new();
    c.open("one", &["role:reviewer", "peer"], RoundKind::Code);
    c.complete("rev2", "V1", "clean");
    c.open("two", &["rev"], RoundKind::Code);
    c.add("rev", "second review", "major");
    c.complete("peer", "V1", "clean");
    c.complete("rev", "V2", "findings");
    c.fix("F1", 3);
    c.attest("F1", 3);
    let ordinary = c.s.entry_gate(&c.node.uuid, &[], &sha(3), &c.git).unwrap();
    assert_eq!(ordinary.final_round.as_deref(), Some("V1"));
    let proof = c.bound_proof(3, 1).unwrap();
    assert_eq!(proof.round, "V2");
    assert_eq!(proof.fixes[0].entry, "F1");
}

#[test]
fn linked_log_without_fix_snapshot_cannot_supply_the_event_sha() {
    let c = Case::ready();
    c.sql(
        "UPDATE log SET record=json_remove(record,'$.body.snapshot.fix')
           WHERE seq IN (SELECT log_seq FROM entry_events WHERE op='fix')",
    );
    assert!(c.proof(3).is_err());
}

#[test]
fn merge_fix_cannot_drop_a_graph_edit_from_another_parent() {
    let mut c = Case::ready();
    c.git.parents.insert(9, vec![1]);
    c.git.parents.insert(3, vec![2, 9]);
    c.sql("UPDATE entries SET data=json_remove(data,'$.anchored') WHERE entry_id='V1'");
    assert_eq!(c.at(3, 9).unwrap()[0].commits, [sha(3)]);
    // Only the diff against the base parent reveals the dropped graph change.
    c.git.parent_paths.insert((9, 3), ".mdkg/config.json");
    assert!(c.at(3, 9).is_err());
}

#[test]
fn newest_same_head_findings_win_without_retrying_older_proofs() {
    let mut c = Case::ready();
    c.open("two", &["peer"], RoundKind::Code);
    c.add("peer", "new finding", "minor");
    c.complete("peer", "V2", "findings");
    // V1's valid fix cannot replace the missing proof for V2.
    assert!(c.proof(3).is_err());
    c.fix("F2", 3);
    c.attest("F2", 3);
    let proof = c.bound_proof(3, 1).unwrap();
    assert_eq!(proof.round, "V2");
    assert_eq!(proof.fixes.len(), 1);
    assert_eq!(proof.fixes[0].entry, "F2");
}

#[test]
fn later_clean_round_does_not_displace_the_newest_findings_at_that_head() {
    let mut c = Case::ready();
    c.open("two", &["peer"], RoundKind::Code);
    c.complete("peer", "V2", "clean");
    assert_eq!(c.bound_proof(3, 1).unwrap().round, "V1");
}
