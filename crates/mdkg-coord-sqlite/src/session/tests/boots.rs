//! Boot dispositions.

use super::*;

/// Schema "9" boot dispositions: `session.boot` atomically persists caller-
/// validated `hold`/`resume` dispositions in the same SQLite transaction
/// that interrupts running sessions; dispositions survive a subsequent
/// crash/reboot until explicitly cleared or cleared on transition.
#[test]
fn boot_persists_hold_and_resume_dispositions_and_survives_crash_reboots() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
    let s1 = open(&mut store, 1, "k1", None).session_id;
    let s2 = open(&mut store, 1, "k2", None).session_id;
    let s_planned = open(&mut store, 1, "k3", None).session_id;
    let _ext = open_external(&mut store, "ext");

    for (id, launch, pid) in [(&s1, "l1", 101), (&s2, "l2", 102)] {
        let mut start = to(&mut store, 1, id, State::Starting);
        start.key = Some(launch.into());
        store.session_transition("svc", 1, &start, 10).unwrap();
        let mut run = to(&mut store, 1, id, State::Running);
        run.turn = Some(1);
        run.pid = Some(pid);
        run.pid_start = Some(format!("start-{pid}"));
        run.boot_id = Some("boot-a".into());
        store.session_transition("svc", 1, &run, 11).unwrap();
    }

    let specs = vec![
        BootDispositionSpec {
            session_id: s1.clone(),
            turn: 1,
            disposition: BootDispositionKind::Hold,
            reason: Some("unproven_process".into()),
            deadline_ms: None,
        },
        BootDispositionSpec {
            session_id: s2.clone(),
            turn: 1,
            disposition: BootDispositionKind::Resume,
            reason: None,
            deadline_ms: Some(30_020),
        },
    ];
    let boot2 = store
        .session_boot_with_dispositions("svc", "boot-a", Some(2), &specs, 20)
        .unwrap();
    assert_eq!(boot2.incarnation.incarnation, 2);
    assert_eq!(boot2.settled.len(), 2);
    assert_eq!(boot2.dispositions.len(), 2);
    assert_eq!(boot2.dispositions[0].session_id, s1);
    assert_eq!(boot2.dispositions[0].disposition, BootDispositionKind::Hold);
    assert_eq!(
        boot2.dispositions[0].reason.as_deref(),
        Some("unproven_process")
    );
    assert_eq!(boot2.dispositions[0].turn, 1);
    assert_eq!(boot2.dispositions[1].session_id, s2);
    assert_eq!(
        boot2.dispositions[1].disposition,
        BootDispositionKind::Resume
    );
    assert_eq!(boot2.dispositions[1].deadline_ms, Some(30_020));

    // Durable read APIs reflect both dispositions in one snapshot.
    let all = store.session_boot_dispositions().unwrap();
    assert_eq!(all, boot2.dispositions);
    assert_eq!(
        store.session_boot_disposition(&s1).unwrap(),
        Some(boot2.dispositions[0].clone())
    );
    assert_eq!(store.session_boot_disposition(&s_planned).unwrap(), None);

    let filtered = store
        .session_index(&Filter {
            has_boot_disposition: true,
            ..Filter::default()
        })
        .unwrap();
    let filtered_ids: Vec<&str> = filtered
        .sessions
        .iter()
        .map(|(s, _)| s.session_id.as_str())
        .collect();
    assert_eq!(filtered_ids, vec![s1.as_str(), s2.as_str()]);
    assert_eq!(filtered.boot_dispositions.len(), 2);

    // Simulated crash between `session.boot` and downstream `settle` enqueue:
    // a fresh incarnation booting with empty dispositions MUST NOT wipe
    // unconsumed dispositions from incarnation 2.
    let boot3 = store.session_boot("svc", "boot-a", Some(3), 30).unwrap();
    assert_eq!(boot3.incarnation.incarnation, 3);
    assert!(boot3.settled.is_empty());
    assert!(boot3.dispositions.is_empty());
    assert_eq!(
        store.session_boot_dispositions().unwrap(),
        boot2.dispositions
    );

    // Stale incarnation cannot clear; current incarnation clears and
    // advances the log head, while a repeat no-op clear does not.
    assert!(matches!(
        store.session_clear_boot_disposition("svc", 2, &s2),
        Err(SessionError::StaleIncarnation {
            given: 2,
            current: 3
        })
    ));
    let head_before_clear = crate::log::head(&store.conn).unwrap();
    assert!(store.session_clear_boot_disposition("svc", 3, &s2).unwrap());
    let head_after_clear = crate::log::head(&store.conn).unwrap();
    assert_ne!(head_after_clear, head_before_clear);
    assert!(!store.session_clear_boot_disposition("svc", 3, &s2).unwrap());
    assert_eq!(crate::log::head(&store.conn).unwrap(), head_after_clear);
    assert_eq!(store.session_boot_disposition(&s2).unwrap(), None);

    // Transitioning `s1` out of `Interrupted` (e.g., to `Starting` for
    // turn 2, even without `clear_boot_disposition: true`) atomically
    // clears the turn-1 disposition so it never leaks into turn 2 (F2).
    let mut launch_turn2 = to(&mut store, 3, &s1, State::Starting);
    launch_turn2.key = Some("l1-turn2".into());
    store
        .session_transition("svc", 3, &launch_turn2, 40)
        .unwrap();
    assert_eq!(store.session_boot_disposition(&s1).unwrap(), None);
    assert!(store.session_boot_dispositions().unwrap().is_empty());

    // A later boot interrupting turn 2 must NOT resurface turn 1's cleared
    // disposition.
    let boot4 = store.session_boot("svc", "boot-a", Some(4), 50).unwrap();
    assert_eq!(boot4.settled.len(), 1);
    assert_eq!(boot4.settled[0].turn, 2);
    assert!(store.session_boot_dispositions().unwrap().is_empty());
    store.verify_log().expect("chain valid");
}

/// Schema "9" boot dispositions (negative): invalid/unknown/external/non-interrupted or
/// malformed boot dispositions abort the entire `session.boot` transaction
/// atomically without partial state updates; legacy calls without
/// dispositions leave existing behavior and log format unchanged.
#[test]
fn boot_with_invalid_disposition_aborts_atomically_and_legacy_stays_unchanged() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
    let running = open(&mut store, 1, "run", None).session_id;
    let planned = open(&mut store, 1, "plan", None).session_id;
    let ext = open_external(&mut store, "ext").session_id;

    let mut start = to(&mut store, 1, &running, State::Starting);
    start.key = Some("l-run".into());
    store.session_transition("svc", 1, &start, 10).unwrap();
    let mut run = to(&mut store, 1, &running, State::Running);
    run.turn = Some(1);
    run.pid = Some(55);
    run.pid_start = Some("p-55".into());
    run.boot_id = Some("boot-a".into());
    store.session_transition("svc", 1, &run, 11).unwrap();

    // Also claim a managed queue item under incarnation 1 to prove a failed
    // boot does NOT partially requeue it.
    let queued = store
        .queue_enqueue(
            "svc",
            1,
            &crate::queue::EnqueueSpec {
                key: "q-atomic".into(),
                kind: "work".into(),
                class: "work".into(),
                priority: 1,
                subject: running.clone(),
                handler: "rule".into(),
                agent: Some("lane".into()),
                deadline_ms: Some(900),
            },
            12,
            || "qi-atomic".into(),
        )
        .unwrap();
    store
        .queue_claim(
            "svc",
            1,
            &crate::queue::ClaimSpec {
                by: "svc".into(),
                limit: 1,
                ..crate::queue::ClaimSpec::default()
            },
            13,
        )
        .unwrap();

    let head_before = crate::log::head(&store.conn).unwrap();

    // 1. Unknown session ID (paired with valid running session) aborts all.
    let err = store
        .session_boot_with_dispositions(
            "svc",
            "boot-a",
            Some(2),
            &[
                BootDispositionSpec {
                    session_id: running.clone(),
                    turn: 1,
                    disposition: BootDispositionKind::Resume,
                    reason: None,
                    deadline_ms: Some(1000),
                },
                BootDispositionSpec {
                    session_id: "01a1e500-0000-7000-8000-999999999999".into(),
                    turn: 1,
                    disposition: BootDispositionKind::Hold,
                    reason: Some("unproven_process".into()),
                    deadline_ms: None,
                },
            ],
            20,
        )
        .unwrap_err();
    assert!(matches!(err, SessionError::NotFound(_)), "{err:?}");

    // 2. External session aborts all.
    let err = store
        .session_boot_with_dispositions(
            "svc",
            "boot-a",
            Some(2),
            &[BootDispositionSpec {
                session_id: ext.clone(),
                turn: 1,
                disposition: BootDispositionKind::Hold,
                reason: None,
                deadline_ms: None,
            }],
            20,
        )
        .unwrap_err();
    assert!(matches!(err, SessionError::Field { .. }), "{err:?}");

    // 3. Non-interrupted managed session (`planned`) aborts all.
    let err = store
        .session_boot_with_dispositions(
            "svc",
            "boot-a",
            Some(2),
            &[BootDispositionSpec {
                session_id: planned.clone(),
                turn: 1,
                disposition: BootDispositionKind::Resume,
                reason: None,
                deadline_ms: None,
            }],
            20,
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            SessionError::BadTransition {
                from: State::Planned,
                to: State::Interrupted
            }
        ),
        "{err:?}"
    );

    // 3b. Observed turn mismatch (e.g. caller validated turn 2 while live
    // row is on turn 1, or vice versa) aborts the entire boot tx (F1).
    let err = store
        .session_boot_with_dispositions(
            "svc",
            "boot-a",
            Some(2),
            &[BootDispositionSpec {
                session_id: running.clone(),
                turn: 2,
                disposition: BootDispositionKind::Resume,
                reason: None,
                deadline_ms: Some(1000),
            }],
            20,
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            SessionError::TurnMismatch {
                given: 2,
                current: 1
            }
        ),
        "{err:?}"
    );

    // 4. Duplicate session, bad reason token, turn == 0, deadline on `hold`,
    // and deadline > i64::MAX all abort.
    for bad in [
        vec![
            BootDispositionSpec {
                session_id: running.clone(),
                turn: 1,
                disposition: BootDispositionKind::Hold,
                reason: None,
                deadline_ms: None,
            },
            BootDispositionSpec {
                session_id: running.clone(),
                turn: 1,
                disposition: BootDispositionKind::Resume,
                reason: None,
                deadline_ms: None,
            },
        ],
        vec![BootDispositionSpec {
            session_id: running.clone(),
            turn: 0,
            disposition: BootDispositionKind::Hold,
            reason: None,
            deadline_ms: None,
        }],
        vec![BootDispositionSpec {
            session_id: running.clone(),
            turn: 1,
            disposition: BootDispositionKind::Hold,
            reason: Some("BAD REASON".into()),
            deadline_ms: None,
        }],
        vec![BootDispositionSpec {
            session_id: running.clone(),
            turn: 1,
            disposition: BootDispositionKind::Hold,
            reason: None,
            deadline_ms: Some(100),
        }],
        vec![BootDispositionSpec {
            session_id: running.clone(),
            turn: 1,
            disposition: BootDispositionKind::Resume,
            reason: None,
            deadline_ms: Some(u64::MAX),
        }],
    ] {
        let err = store
            .session_boot_with_dispositions("svc", "boot-a", Some(2), &bad, 20)
            .unwrap_err();
        assert!(matches!(err, SessionError::Field { .. }), "{err:?}");
    }

    // Verify ZERO partial state updates landed across all failed attempts.
    assert_eq!(store.session_incarnation().unwrap().unwrap().incarnation, 1);
    let (row, turns) = store.session_show(&running).unwrap().unwrap();
    assert_eq!(row.state, State::Running);
    assert_eq!(turns[0].exit, None);
    assert_eq!(
        store
            .queue_show(&queued.item.item_id, 20)
            .unwrap()
            .unwrap()
            .state,
        crate::queue::ItemState::Claimed
    );
    assert!(store.session_boot_dispositions().unwrap().is_empty());
    assert_eq!(crate::log::head(&store.conn).unwrap(), head_before);

    // Legacy call without dispositions still succeeds and leaves log body free
    // of any `dispositions` field.
    let legacy = store.session_boot("svc", "boot-a", Some(2), 25).unwrap();
    assert!(legacy.dispositions.is_empty());
    let record: String = store
        .conn
        .query_row(
            "SELECT record FROM log WHERE seq = ?1",
            [i(legacy.seq)],
            |r| r.get(0),
        )
        .unwrap();
    let parsed: Value = serde_json::from_str(&record).unwrap();
    assert!(parsed["body"].get("dispositions").is_none(), "{parsed}");
}
