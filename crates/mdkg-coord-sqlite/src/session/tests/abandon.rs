//! Abandonment competes with other writers on the same disposable database.
mod integrity;
use super::*;
use crate::queue::{ClaimSpec, EnqueueSpec, ItemState, QueueError, RESUME_HANDLER, Writer};
use mdkg_coord::{Command, Mode, Outcome, Scope};

fn request(id: &str, from: State, turn: u64) -> TransitionSpec {
    TransitionSpec {
        session_id: id.into(),
        to: Some(State::Done),
        reason: Some("abandoned".into()),
        expected_from: Some(from),
        expected_turn: Some(turn),
        cause: Some("launcher_lost".into()),
        attestation: Some(" Operator checked the launcher. ".into()),
        ..Default::default()
    }
}

fn enqueue(
    db: &mut Store,
    inc: u64,
    key: &str,
    subject: &str,
    handler: &str,
) -> crate::queue::Moved {
    db.queue_enqueue(
        "svc",
        inc,
        &EnqueueSpec {
            key: key.into(),
            kind: "interrupted".into(),
            class: "resume".into(),
            subject: subject.into(),
            handler: handler.into(),
            priority: 1,
            agent: Some("worker".into()),
            deadline_ms: Some(100_000),
        },
        50,
        || key.to_owned(),
    )
    .unwrap()
}

fn claim(db: &mut Store, inc: u64, session: &str, key: &str) -> Result<(), QueueError> {
    db.queue_claim(
        "svc",
        Writer {
            incarnation: Some(inc),
            session: Some(session),
        },
        &ClaimSpec {
            by: "worker".into(),
            item_id: Some(key.into()),
            limit: 1,
            ..Default::default()
        },
        51,
    )
    .map(drop)
}

fn last_queue_move(db: &Store, item: &str) -> Value {
    let record = db
        .log_texts()
        .unwrap()
        .into_iter()
        .rev()
        .map(|text| serde_json::from_str::<Value>(&text).unwrap())
        .find(|r| r["kind"] == crate::queue::TRANSITION && r["body"]["item"] == item)
        .expect("queue transition");
    record["body"].clone()
}

fn hold(db: &mut Store, session: &str) -> String {
    let Outcome::Lease { lease } = db
        .execute(&Command::Claim {
            owner: "worker".into(),
            scope: Scope::new("work"),
            mode: Mode::Exclusive,
            now: 40,
            request: None,
            node: None,
            branch: None,
        })
        .unwrap()
    else {
        panic!("claim failed")
    };
    assert_eq!(
        db.execute(&Command::Hold {
            owner: "worker".into(),
            lease: lease.clone(),
            session: session.into()
        })
        .unwrap(),
        Outcome::Done
    );
    lease.0
}

#[test]
fn receipt_cancellation_claims_and_leases_share_the_commit() {
    let (dir, mut db) = store();
    db.session_boot("svc", "a", None, 1).unwrap();
    let id = open(&mut db, 1, "s", None).session_id;
    start(&mut db, 1, &id, "launch");
    run(&mut db, 1, &id, 1);
    let lease = hold(&mut db, &id);
    db.session_boot_with_dispositions(
        "svc",
        "b",
        None,
        &[BootDispositionSpec {
            session_id: id.clone(),
            turn: 1,
            disposition: BootDispositionKind::Resume,
            reason: None,
            deadline_ms: Some(9000),
        }],
        45,
    )
    .unwrap();
    let other = open_external(&mut db, "other").session_id;
    for (key, target, handler) in [
        ("pending", id.as_str(), RESUME_HANDLER),
        ("claimed", &id, RESUME_HANDLER),
        ("held", &id, "rule"),
        ("untouched", &other, RESUME_HANDLER),
    ] {
        enqueue(&mut db, 2, key, target, handler);
    }
    claim(&mut db, 2, &other, "claimed").unwrap();
    claim(&mut db, 2, &id, "held").unwrap();
    db.conn.execute("INSERT INTO session_released VALUES (?1,'file','worker','exclusive',NULL,NULL,'old',1)", [&id]).unwrap();

    let spec = request(&id, State::Interrupted, 1);
    let before = db.log_head().unwrap();
    let summary = db.queue_summary(None, 52).unwrap();
    assert!(db.session_vet("svc", 2, &spec).unwrap());
    assert!(matches!(
        db.session_transition("lane", 2, &spec, 52),
        Err(SessionError::ActorNotAllowed)
    ));
    db.conn
        .execute_batch(
            "CREATE TEMP TRIGGER reject_receipt BEFORE INSERT ON session_abandonments
        BEGIN SELECT RAISE(ABORT,'injected'); END",
        )
        .unwrap();
    let error = db.session_transition("svc", 2, &spec, 52).unwrap_err();
    assert!(error.to_string().contains("injected"), "{error}");
    db.conn
        .execute_batch("DROP TRIGGER reject_receipt")
        .unwrap();
    assert_eq!(db.log_head().unwrap(), before);
    assert_eq!(db.queue_summary(None, 52).unwrap(), summary);
    assert_eq!(
        db.session_show(&id).unwrap().unwrap().0.state,
        State::Interrupted
    );
    assert!(db.session_boot_disposition(&id).unwrap().is_some());
    assert_eq!(db.session_released(&id).unwrap().len(), 1);
    assert_eq!(held_by(&db, &id), std::slice::from_ref(&lease));
    let first = db.session_transition("svc", 2, &spec, 53).unwrap();
    assert!(!first.replayed);
    let receipt = first.receipt.unwrap();
    assert_eq!(first.seq, Some(receipt.log_seq));
    assert_eq!(receipt.actor, "svc");
    assert_eq!(receipt.attestation, spec.attestation.clone().unwrap());
    assert_eq!(
        (receipt.turn, receipt.incarnation, receipt.recorded_ms),
        (1, 2, 53)
    );
    assert_eq!(receipt.pid, Some(4242));
    assert_eq!(receipt.pid_start.as_deref(), Some("1794850000"));
    assert_eq!(receipt.boot_id.as_deref(), Some("boot-a"));
    assert_eq!(receipt.cancelled, ["pending", "claimed"]);
    assert_eq!(receipt.reopened, ["held"]);
    let live = last_queue_move(&db, "claimed");
    assert_eq!(live["from"], "claimed");
    assert_eq!(live["to"], "cancelled");
    assert_eq!(live["by"], "worker");
    assert_eq!(live["session"], other);
    assert_eq!(last_queue_move(&db, "pending")["from"], "open");
    assert_eq!(last_queue_move(&db, "held")["from"], "claimed");
    assert_eq!(receipt.released, [lease]);
    assert!(held_by(&db, &id).is_empty());
    assert!(db.session_released(&id).unwrap().is_empty());
    assert!(db.session_boot_disposition(&id).unwrap().is_none());
    for key in ["pending", "claimed"] {
        assert_eq!(
            db.queue_show(key, 54).unwrap().unwrap().state,
            ItemState::Cancelled
        );
    }
    for key in ["held", "untouched"] {
        let row = db.queue_show(key, 54).unwrap().unwrap();
        assert_eq!(row.state, ItemState::Open);
        assert_eq!(row.claim_session, None);
    }
    let work = db
        .queue_summary(Some("worker"), 54)
        .unwrap()
        .agents
        .remove(0);
    assert_eq!((work.claimable, work.in_flight), (2, 0));
    let events: Vec<_> = kinds(&db)
        .into_iter()
        .filter(|(_, b)| b["to"] == "done")
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1["cause"], "launcher_lost");
    let head = db.log_head().unwrap();
    assert!(matches!(
        claim(&mut db, 2, &id, "held"),
        Err(QueueError::SessionEnded { .. })
    ));
    let repeated = enqueue(&mut db, 2, "pending", &id, RESUME_HANDLER);
    assert!(repeated.replayed);
    assert_eq!(repeated.item.state, ItemState::Cancelled);
    drop(db);
    let mut db = Store::open(&dir.0.join("coord.sqlite"), 60_000).unwrap();
    assert!(!db.session_vet("svc", 2, &spec).unwrap());
    let replay = db.session_transition("svc", 2, &spec, 55).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.seq, None);
    assert_eq!(replay.turn, None);
    assert_eq!(replay.from, Some(State::Interrupted));
    assert_eq!(replay.released, first.released);
    assert_eq!(replay.receipt, Some(receipt.clone()));
    assert_eq!(db.log_head().unwrap(), head);
    let close = to(&mut db, 2, &id, State::Closed);
    db.session_transition("svc", 2, &close, 56).unwrap();
    db.session_boot("svc", "c", None, 57).unwrap();
    let head = db.log_head().unwrap();
    assert!(matches!(
        db.session_transition("svc", 2, &spec, 58),
        Err(SessionError::StaleIncarnation { .. })
    ));
    let replay = db.session_transition("svc", 3, &spec, 58).unwrap();
    assert_eq!(replay.session.state, State::Closed);
    assert_eq!(replay.receipt, Some(receipt));
    for key in ["launch", "fresh"] {
        let mut start = to(&mut db, 3, &id, State::Starting);
        start.key = Some(key.into());
        assert!(matches!(
            db.session_transition("svc", 3, &start, 59),
            Err(SessionError::Abandoned)
        ));
    }
    assert_eq!(db.log_head().unwrap(), head);
}

#[test]
fn comparison_and_resume_serialize_in_both_orders() {
    let (dir, mut a) = store();
    a.session_boot("svc", "b", None, 1).unwrap();
    let mut b = Store::open(&dir.0.join("coord.sqlite"), 60_000).unwrap();
    let id = open(&mut a, 1, "one", None).session_id;
    let spec = request(&id, State::Planned, 0);
    assert!(a.session_vet("svc", 1, &spec).unwrap());
    start(&mut b, 1, &id, "first");
    run(&mut b, 1, &id, 1);
    let head = b.log_head().unwrap();
    assert!(matches!(
        a.session_transition("svc", 1, &spec, 40),
        Err(SessionError::StateMismatch {
            current: State::Running,
            ..
        })
    ));
    assert_eq!(a.log_head().unwrap(), head);
    b.session_boot("svc", "b", None, 41).unwrap();
    let interrupted = request(&id, State::Interrupted, 1);
    assert!(a.session_vet("svc", 2, &interrupted).unwrap());
    start(&mut b, 2, &id, "resume");
    run(&mut b, 2, &id, 2);
    assert!(matches!(
        a.session_transition("svc", 2, &interrupted, 42),
        Err(SessionError::StateMismatch {
            current: State::Running,
            ..
        })
    ));
    b.session_boot("svc", "b", None, 43).unwrap();
    let head = b.log_head().unwrap();
    assert!(matches!(
        a.session_transition("svc", 3, &interrupted, 44),
        Err(SessionError::ExpectedTurnMismatch { current: 2, .. })
    ));
    let current = request(&id, State::Interrupted, 2);
    assert!(matches!(
        a.session_transition("svc", 2, &current, 44),
        Err(SessionError::StaleIncarnation { .. })
    ));
    assert_eq!(a.log_head().unwrap(), head);
    let mut resume = to(&mut b, 3, &id, State::Starting);
    resume.key = Some("third".into());
    assert!(b.session_vet("svc", 3, &resume).unwrap());
    a.session_transition("svc", 3, &current, 45).unwrap();
    assert!(matches!(
        b.session_transition("svc", 3, &resume, 46),
        Err(SessionError::Abandoned)
    ));
    assert_eq!(
        may_hold(&b.conn, &id).unwrap(),
        Holdable::Ended(State::Done)
    );
}

#[test]
fn matching_expectations_never_authorize_starting_running_waiting_or_held() {
    let (_d, mut db) = store();
    db.session_boot("svc", "b", None, 1).unwrap();
    let id = open(&mut db, 1, "s", None).session_id;
    for state in [State::Starting, State::Running, State::Waiting, State::Held] {
        match state {
            State::Starting => {
                start(&mut db, 1, &id, "l");
            }
            State::Running => {
                run(&mut db, 1, &id, 1);
            }
            _ => {
                let mut move_to = to(&mut db, 1, &id, state);
                move_to.reason = Some("review".into());
                db.session_transition("svc", 1, &move_to, 40).unwrap();
            }
        }
        let head = db.log_head().unwrap();
        let spec = request(&id, state, 1);
        assert!(matches!(
            db.session_vet("svc", 1, &spec),
            Err(SessionError::BadTransition { .. })
        ));
        assert!(matches!(
            db.session_transition("svc", 1, &spec, 41),
            Err(SessionError::BadTransition { .. })
        ));
        assert_eq!(db.log_head().unwrap(), head);
    }
}

#[test]
fn external_replay_matches_every_input_and_skips_hooks() {
    let (_d, mut db) = store();
    let id = open_external(&mut db, "e").session_id;
    let mut spec = request(&id, State::Planned, 0);
    spec.cause = Some("superseded".into());
    spec.clear_harness_session = true;
    spec.harness_session_reason = Some("replaced".into());
    let actor = "human:op";
    let before = db.log_head().unwrap();
    for invalid in ["", "  ", "svc", "human:op\n", crate::log::SYSTEM_ACTOR] {
        assert!(matches!(
            db.session_transition(invalid, None, &spec, 12),
            Err(SessionError::ActorNotAllowed)
        ));
    }
    assert!(matches!(
        db.session_vet_and_commit::<(), (), ()>(actor, None, &spec, |_| panic!()),
        Err(TransitionWithError::Session(_))
    ));
    assert!(matches!(
        db.session_transition_with::<(), (), _>(actor, None, &spec, 11, |_| Err("stop")),
        Err(TransitionWithError::Hook("stop"))
    ));
    assert_eq!(before, db.log_head().unwrap());
    let TransitionWithOutcome::Moved(first, Some(())) = db
        .session_transition_with::<_, (), ()>(actor, None, &spec, 12, |_| {
            Ok(ReclaimTxOutcome::Proceed(()))
        })
        .unwrap()
    else {
        panic!()
    };
    let receipt = first.receipt.unwrap();
    assert_eq!((receipt.pid, receipt.incarnation), (None, 0));
    assert_eq!(receipt.cause, "superseded");
    db.session_boot("svc", "b", None, 13).unwrap();
    let head = db.log_head().unwrap();
    let TransitionWithOutcome::Moved(replayed, None) = db
        .session_transition_with::<(), (), ()>(actor, None, &spec, 14, |_| panic!())
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(replayed.receipt, Some(receipt));
    for change in 0..6 {
        let mut different = spec.clone();
        let mut by = actor;
        match change {
            0 => different.expected_from = Some(State::Parked),
            1 => different.expected_turn = Some(1),
            2 => different.cause = Some("launcher_lost".into()),
            3 => different.attestation = Some(spec.attestation.as_ref().unwrap().trim().into()),
            4 => different.harness_session_reason = Some("other".into()),
            _ => by = "human:other",
        }
        assert!(matches!(
            db.session_transition(by, None, &different, 15),
            Err(SessionError::AbandonConflict)
        ));
    }
    assert_eq!(head, db.log_head().unwrap());
}
