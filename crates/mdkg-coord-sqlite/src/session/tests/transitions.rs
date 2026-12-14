//! Transition expectations and reused start keys.

use super::*;

#[test]
fn transition_expected_from_and_turn_checks_in_tx_with_zero_writes_on_mismatch() {
    let (_dir, mut store) = store();
    store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
    let opened = store
        .session_open(
            "svc",
            1,
            &OpenSpec {
                key: "k-cas".into(),
                kind: "worker".into(),
                ..OpenSpec::default()
            },
            2,
            || "s-cas".into(),
        )
        .unwrap();
    assert_eq!(opened.session.state, State::Planned);
    assert_eq!(opened.session.turn, 0);

    // Planned session with turn 0: mismatched expected_from or expected_turn
    // writes nothing; matching expected_from + expected_turn (0) succeeds.
    let head_planned = crate::log::head(&store.conn).unwrap();
    let bad_state = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Starting),
        expected_from: Some(State::Interrupted),
        expected_turn: Some(0),
        key: Some("l-1".into()),
        ..TransitionSpec::default()
    };
    assert!(matches!(
        store.session_vet("svc", 1, &bad_state),
        Err(SessionError::StateMismatch {
            expected: State::Interrupted,
            current: State::Planned,
        })
    ));
    assert!(matches!(
        store.session_transition("svc", 1, &bad_state, 3),
        Err(SessionError::StateMismatch {
            expected: State::Interrupted,
            current: State::Planned,
        })
    ));
    let bad_turn = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Starting),
        expected_from: Some(State::Planned),
        expected_turn: Some(1),
        key: Some("l-1".into()),
        ..TransitionSpec::default()
    };
    assert!(matches!(
        store.session_vet("svc", 1, &bad_turn),
        Err(SessionError::ExpectedTurnMismatch {
            given: 1,
            current: 0,
        })
    ));
    let err = store
        .session_transition("svc", 1, &bad_turn, 3)
        .unwrap_err();
    assert!(matches!(
        err,
        SessionError::ExpectedTurnMismatch {
            given: 1,
            current: 0,
        }
    ));
    assert_eq!(
        err.to_string(),
        "turn 1 isn't the session's current turn (0)"
    );
    assert_eq!(crate::log::head(&store.conn).unwrap(), head_planned);
    assert_eq!(
        store.session_show("s-cas").unwrap().unwrap().0.state,
        State::Planned
    );
    assert_eq!(store.session_show("s-cas").unwrap().unwrap().0.turn, 0);

    // Matching both expected_from = Planned and expected_turn = 0 starts turn 1.
    let start1 = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Starting),
        expected_from: Some(State::Planned),
        expected_turn: Some(0),
        key: Some("l-1".into()),
        ..TransitionSpec::default()
    };
    assert!(store.session_vet("svc", 1, &start1).unwrap());
    let moved = store.session_transition("svc", 1, &start1, 4).unwrap();
    assert_eq!(moved.session.state, State::Starting);
    assert_eq!(moved.session.turn, 1);

    // Idempotent retry of the same launch key still replays cleanly.
    assert!(!store.session_vet("svc", 1, &start1).unwrap());
    let replayed = store.session_transition("svc", 1, &start1, 5).unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.session.turn, 1);

    // Confirm turn 1 running, then boot 2 interrupts turn 1.
    let run1 = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Running),
        expected_from: Some(State::Starting),
        expected_turn: Some(1),
        turn: Some(1),
        pid: Some(100),
        pid_start: Some("st-1".into()),
        boot_id: Some("boot-a".into()),
        ..TransitionSpec::default()
    };
    store.session_transition("svc", 1, &run1, 6).unwrap();
    store.session_boot("svc", "boot-a", Some(2), 10).unwrap();

    // Another writer resumes turn 2 (`interrupted -> starting -> running`).
    let start2 = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Starting),
        key: Some("l-2".into()),
        ..TransitionSpec::default()
    };
    store.session_transition("svc", 2, &start2, 11).unwrap();
    let run2 = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Running),
        turn: Some(2),
        pid: Some(200),
        pid_start: Some("st-2".into()),
        boot_id: Some("boot-a".into()),
        ..TransitionSpec::default()
    };
    store.session_transition("svc", 2, &run2, 12).unwrap();

    // Stale end targeting `interrupted` turn 1 must be refused even though
    // `running -> done` is allowed by the transition table, with zero writes.
    let head_running = crate::log::head(&store.conn).unwrap();
    let stale_end_both = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Done),
        expected_from: Some(State::Interrupted),
        expected_turn: Some(1),
        reason: Some("report".into()),
        ..TransitionSpec::default()
    };
    assert!(matches!(
        store.session_transition("svc", 2, &stale_end_both, 13),
        Err(SessionError::StateMismatch {
            expected: State::Interrupted,
            current: State::Running,
        })
    ));
    // Only expected_from set -> StateMismatch, zero writes.
    let stale_end_state_only = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Done),
        expected_from: Some(State::Interrupted),
        reason: Some("report".into()),
        ..TransitionSpec::default()
    };
    assert!(matches!(
        store.session_transition("svc", 2, &stale_end_state_only, 14),
        Err(SessionError::StateMismatch {
            expected: State::Interrupted,
            current: State::Running,
        })
    ));
    // Only expected_turn set -> ExpectedTurnMismatch, zero writes.
    let stale_end_turn_only = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Done),
        expected_turn: Some(1),
        reason: Some("report".into()),
        ..TransitionSpec::default()
    };
    assert!(matches!(
        store.session_transition("svc", 2, &stale_end_turn_only, 15),
        Err(SessionError::ExpectedTurnMismatch {
            given: 1,
            current: 2,
        })
    ));
    assert_eq!(crate::log::head(&store.conn).unwrap(), head_running);
    let (row, turns) = store.session_show("s-cas").unwrap().unwrap();
    assert_eq!(row.state, State::Running);
    assert_eq!(row.turn, 2);
    assert_eq!(row.updated_ms, 12);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].ended_ms, None);
    assert_eq!(turns[1].exit, None);

    // Boot 3 interrupts turn 2 with a boot disposition: now state is `interrupted`
    // again, so state matches `expected_from = Interrupted`, but `expected_turn = 1`
    // still fails with TurnMismatch and leaves row, disposition, and log untouched.
    store
        .session_boot_with_dispositions(
            "svc",
            "boot-a",
            Some(3),
            &[BootDispositionSpec {
                session_id: "s-cas".into(),
                turn: 2,
                disposition: BootDispositionKind::Hold,
                reason: Some("unproven_process".into()),
                deadline_ms: None,
            }],
            20,
        )
        .unwrap();
    let head_interrupted = crate::log::head(&store.conn).unwrap();
    let stale_turn_same_state = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Done),
        expected_from: Some(State::Interrupted),
        expected_turn: Some(1),
        reason: Some("report".into()),
        ..TransitionSpec::default()
    };
    assert!(matches!(
        store.session_transition("svc", 3, &stale_turn_same_state, 21),
        Err(SessionError::ExpectedTurnMismatch {
            given: 1,
            current: 2,
        })
    ));
    assert_eq!(crate::log::head(&store.conn).unwrap(), head_interrupted);
    let shown = store
        .session_show_with_disposition("s-cas")
        .unwrap()
        .unwrap();
    assert_eq!(shown.session.state, State::Interrupted);
    assert_eq!(shown.session.turn, 2);
    assert!(shown.boot_disposition.is_some());

    // Matching both expected_from = Interrupted and expected_turn = 2 succeeds.
    let matching_end = TransitionSpec {
        session_id: "s-cas".into(),
        to: Some(State::Done),
        expected_from: Some(State::Interrupted),
        expected_turn: Some(2),
        reason: Some("report".into()),
        ..TransitionSpec::default()
    };
    let done = store
        .session_transition("svc", 3, &matching_end, 22)
        .unwrap();
    assert_eq!(done.session.state, State::Done);
    assert_eq!(done.from, Some(State::Interrupted));
    assert!(done.seq.is_some());
    assert!(
        store
            .session_show_with_disposition("s-cas")
            .unwrap()
            .unwrap()
            .boot_disposition
            .is_none()
    );

    // Omitted-field case: behaves identically to before (`running -> done`).
    store
        .session_open(
            "svc",
            3,
            &OpenSpec {
                key: "k-omit".into(),
                kind: "worker".into(),
                ..OpenSpec::default()
            },
            30,
            || "s-omit".into(),
        )
        .unwrap();
    let start_o = TransitionSpec {
        session_id: "s-omit".into(),
        to: Some(State::Starting),
        key: Some("lo-1".into()),
        ..TransitionSpec::default()
    };
    store.session_transition("svc", 3, &start_o, 31).unwrap();
    let run_o = TransitionSpec {
        session_id: "s-omit".into(),
        to: Some(State::Running),
        turn: Some(1),
        pid: Some(300),
        pid_start: Some("st-3".into()),
        boot_id: Some("boot-a".into()),
        ..TransitionSpec::default()
    };
    store.session_transition("svc", 3, &run_o, 32).unwrap();
    let end_o = TransitionSpec {
        session_id: "s-omit".into(),
        to: Some(State::Done),
        reason: Some("merge_ready".into()),
        ..TransitionSpec::default()
    };
    let done_o = store.session_transition("svc", 3, &end_o, 33).unwrap();
    assert_eq!(done_o.session.state, State::Done);
    assert_eq!(done_o.from, Some(State::Running));
}

#[test]
fn reused_start_key_honors_expectations_and_ignores_imported_transitions() {
    let (_dir, mut store) = store();
    store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
    let opened = open(&mut store, 1, "replay-f2", None);
    let id = opened.session_id.clone();

    // Turn 1 starts from planned (turn 0) with key `k1`.
    let mut s1 = to(&mut store, 1, &id, State::Starting);
    s1.key = Some("k1".into());
    s1.expected_from = Some(State::Planned);
    s1.expected_turn = Some(0);
    let m1 = store.session_transition("svc", 1, &s1, 10).unwrap();
    assert!(!m1.replayed);
    assert_eq!(m1.session.turn, 1);

    let head_after_s1 = crate::log::head(&store.conn).unwrap();

    // Exact retry of original expectations replays turn 1 with zero writes.
    assert!(!store.session_vet("svc", 1, &s1).unwrap());
    let r1 = store.session_transition("svc", 1, &s1, 11).unwrap();
    assert!(r1.replayed);
    assert_eq!(r1.turn.unwrap().turn, 1);

    // Expectation-free retry replays turn 1 with zero writes.
    let mut s1_bare = to(&mut store, 1, &id, State::Starting);
    s1_bare.key = Some("k1".into());
    assert!(!store.session_vet("svc", 1, &s1_bare).unwrap());
    assert!(
        store
            .session_transition("svc", 1, &s1_bare, 12)
            .unwrap()
            .replayed
    );

    // Reusing `k1` with wrong expected_from=Held (even though held -> starting
    // is allowed in the table) MUST be refused as StateMismatch, not replayed!
    let mut s1_wrong_from = s1.clone();
    s1_wrong_from.expected_from = Some(State::Held);
    assert!(matches!(
        store.session_vet("svc", 1, &s1_wrong_from),
        Err(SessionError::StateMismatch {
            expected: State::Held,
            current: State::Starting,
        })
    ));
    assert!(matches!(
        store.session_transition("svc", 1, &s1_wrong_from, 13),
        Err(SessionError::StateMismatch {
            expected: State::Held,
            current: State::Starting,
        })
    ));

    // Reusing `k1` with wrong expected_turn=2 (and no expected_from) -> ExpectedTurnMismatch.
    let mut s1_wrong_turn = s1_bare.clone();
    s1_wrong_turn.expected_turn = Some(2);
    assert!(matches!(
        store.session_vet("svc", 1, &s1_wrong_turn),
        Err(SessionError::ExpectedTurnMismatch {
            given: 2,
            current: 1,
        })
    ));
    assert!(matches!(
        store.session_transition("svc", 1, &s1_wrong_turn, 14),
        Err(SessionError::ExpectedTurnMismatch {
            given: 2,
            current: 1,
        })
    ));
    assert_eq!(crate::log::head(&store.conn).unwrap(), head_after_s1);

    // Run turn 1, then boot 2 interrupts turn 1 (state=Interrupted, turn=1).
    run(&mut store, 1, &id, 1);
    store.session_boot("svc", "boot-a", Some(2), 20).unwrap();
    let head_interrupted = crate::log::head(&store.conn).unwrap();

    // Reusing `k1` with current state/turn (Interrupted, turn 1) must be refused
    // with LaunchKeyReused (k1 opened turn 1 from planned/0, not turn 2 from interrupted/1).
    let mut s1_current = to(&mut store, 2, &id, State::Starting);
    s1_current.key = Some("k1".into());
    s1_current.expected_from = Some(State::Interrupted);
    s1_current.expected_turn = Some(1);
    assert!(matches!(
        store.session_vet("svc", 2, &s1_current),
        Err(SessionError::LaunchKeyReused { turn: 1, .. })
    ));
    assert!(matches!(
        store.session_transition("svc", 2, &s1_current, 21),
        Err(SessionError::LaunchKeyReused { turn: 1, .. })
    ));
    assert_eq!(crate::log::head(&store.conn).unwrap(), head_interrupted);

    // Start turn 2 from Interrupted (turn 1) with key `k2`, then confirm Running.
    let mut s2 = to(&mut store, 2, &id, State::Starting);
    s2.key = Some("k2".into());
    s2.expected_from = Some(State::Interrupted);
    s2.expected_turn = Some(1);
    store.session_transition("svc", 2, &s2, 22).unwrap();
    run(&mut store, 2, &id, 2);

    // Import a conflicting `session.transition` (`from: held`, `to: starting`, `turn: 2`)
    // inside a `log.import` span: it must NEVER spoof or shadow the local `interrupted` start!
    store
        .import_records(
            "imp-f2",
            &[crate::log::Imported {
                ts_ms: 23,
                actor: "foreign".into(),
                kind: TRANSITION.into(),
                subject: vec![format!("session:{id}")],
                body: obj(json!({
                    "session": id,
                    "type": "worker",
                    "owner": "managed",
                    "from": "held",
                    "to": "starting",
                    "incarnation": 2,
                    "turn": 2,
                })),
            }],
        )
        .unwrap();
    let head_after_import = crate::log::head(&store.conn).unwrap();

    // Authentic retry (`expected_from: Interrupted, expected_turn: 1`) still replays turn 2.
    assert!(!store.session_vet("svc", 2, &s2).unwrap());
    let r2 = store.session_transition("svc", 2, &s2, 25).unwrap();
    assert!(r2.replayed);
    assert_eq!(r2.turn.unwrap().turn, 2);

    // Spoofed `expected_from: Held` (matching the imported row, NOT the local start)
    // must be refused as StateMismatch, with zero writes!
    let mut s2_spoof = s2.clone();
    s2_spoof.expected_from = Some(State::Held);
    assert!(matches!(
        store.session_vet("svc", 2, &s2_spoof),
        Err(SessionError::StateMismatch {
            expected: State::Held,
            current: State::Running,
        })
    ));
    assert!(matches!(
        store.session_transition("svc", 2, &s2_spoof, 26),
        Err(SessionError::StateMismatch {
            expected: State::Held,
            current: State::Running,
        })
    ));
    assert_eq!(crate::log::head(&store.conn).unwrap(), head_after_import);

    // If the local start record is absent from the log (cannot establish predecessor),
    // an explicit expected_from must be refused (never fall back to allowed()),
    // while retries omitting expected_from still replay cleanly.
    store
            .conn
            .execute(
                "DELETE FROM log WHERE json_extract(record, '$.kind') = 'session.transition'
                 AND json_extract(record, '$.body.session') = ?1
                 AND json_extract(record, '$.body.to') = 'starting'
                 AND json_extract(record, '$.body.turn') = 2
                 AND seq < (SELECT MAX(seq) FROM log WHERE json_extract(record, '$.kind') = 'log.import')",
                [&id],
            )
            .unwrap();
    assert!(matches!(
        store.session_vet("svc", 2, &s2),
        Err(SessionError::StateMismatch {
            expected: State::Interrupted,
            current: State::Running,
        })
    ));
    assert!(matches!(
        store.session_vet("svc", 2, &s2_spoof),
        Err(SessionError::StateMismatch {
            expected: State::Held,
            current: State::Running,
        })
    ));
    let mut s2_no_from = s2.clone();
    s2_no_from.expected_from = None;
    assert!(!store.session_vet("svc", 2, &s2_no_from).unwrap());
    let r2_no_from = store.session_transition("svc", 2, &s2_no_from, 27).unwrap();
    assert!(r2_no_from.replayed);
    assert_eq!(r2_no_from.turn.unwrap().turn, 2);
}

#[test]
fn legacy_turn_mismatch_preserves_open_turn_wording() {
    let (_dir, mut store) = store();
    store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
    let a = open(&mut store, 1, "legacy-f6", None);
    start(&mut store, 1, &a.session_id, "l1");

    // Legacy `starting -> running` with wrong `turn` and `expected_turn` unset.
    let mut wrong = to(&mut store, 1, &a.session_id, State::Running);
    wrong.turn = Some(7);
    let err = store.session_transition("svc", 1, &wrong, 3).unwrap_err();
    assert!(matches!(
        err,
        SessionError::TurnMismatch {
            given: 7,
            current: 1,
        }
    ));
    assert_eq!(err.to_string(), "turn 7 isn't the session's open turn (1)");

    // Explicit `expected_turn` mismatch uses current-turn wording.
    let mut expected_wrong = to(&mut store, 1, &a.session_id, State::Running);
    expected_wrong.turn = Some(1);
    expected_wrong.expected_turn = Some(7);
    let err2 = store
        .session_transition("svc", 1, &expected_wrong, 4)
        .unwrap_err();
    assert!(matches!(
        err2,
        SessionError::ExpectedTurnMismatch {
            given: 7,
            current: 1,
        }
    ));
    assert_eq!(
        err2.to_string(),
        "turn 7 isn't the session's current turn (1)"
    );
}
