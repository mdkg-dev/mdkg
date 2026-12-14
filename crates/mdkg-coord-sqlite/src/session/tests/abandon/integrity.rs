//! Negative and upgrade cases for the abandonment boundary.
use super::*;

#[test]
fn missing_expectations_attestation_or_extraneous_evidence_fail_closed() {
    let (_dir, mut db) = store();
    db.session_boot("svc", "b", None, 1).unwrap();
    let id = open(&mut db, 1, "a", None).session_id;
    let spec = request(&id, State::Planned, 0);
    let before = db.log_head().unwrap();
    assert!(db.session_transition("svc", None, &spec, 10).is_err());
    for bad in 0..16 {
        let mut s = spec.clone();
        match bad {
            0 => s.expected_from = None,
            1 => s.expected_turn = None,
            2 => s.attestation = None,
            3 => s.attestation = Some("  ".into()),
            4 => s.attestation = Some("a\nb".into()),
            5 => s.cause = None,
            6 => s.cause = Some("unknown".into()),
            7 => s.reason = Some("report".into()),
            8 => s.pid = Some(123),
            9 => s.clear_boot_disposition = true,
            10 => s.harness_session = Some("replacement".into()),
            11 => s.harness_session_reason = Some("alone".into()),
            12 => s.clear_harness_session = true,
            13 => s.key = Some("unused".into()),
            14 => s.park.push("lease".into()),
            _ => s.turn = Some(0),
        }
        assert!(
            matches!(
                db.session_transition("svc", 1, &s, 12),
                Err(SessionError::Field { .. })
            ),
            "{s:?}"
        );
    }
    assert_eq!(db.log_head().unwrap(), before);
}

#[test]
fn missing_open_and_inconsistent_turns_never_become_receipts() {
    for mutation in [
        "DELETE FROM session_turns",
        "UPDATE session_turns SET ended_ms=NULL",
        "UPDATE session_turns SET pid=NULL",
        "UPDATE session_turns SET pid=-1, pid_start=NULL, boot_id=NULL, running_ms=NULL",
        "UPDATE session_turns SET running_ms=NULL",
        "UPDATE session_turns SET pid_start=NULL",
        "UPDATE session_turns SET boot_id=NULL",
    ] {
        let (_dir, mut db) = store();
        db.session_boot("svc", "b", None, 1).unwrap();
        let id = open(&mut db, 1, "a", None).session_id;
        start(&mut db, 1, &id, "launch");
        run(&mut db, 1, &id, 1);
        db.session_boot("svc", "b", None, 40).unwrap();
        db.conn.execute(mutation, []).unwrap();
        let before = db.log_head().unwrap();
        let spec = request(&id, State::Interrupted, 1);
        assert!(matches!(
            db.session_transition("svc", 2, &spec, 41),
            Err(SessionError::InvalidIdentity)
        ));
        assert_eq!(db.log_head().unwrap(), before);
    }
}

#[test]
fn parked_gap_and_legacy_queue_have_no_invented_identity() {
    let (_dir, mut db) = store();
    db.session_boot("svc", "a", None, 1).unwrap();
    let id = open(&mut db, 1, "a", None).session_id;
    start(&mut db, 1, &id, "launch");
    db.session_boot("svc", "a", None, 30).unwrap();
    let mut park = to(&mut db, 2, &id, State::Parked);
    park.reason = Some("stop".into());
    db.session_transition("svc", 2, &park, 40).unwrap();
    enqueue(&mut db, 2, "resume", &id, RESUME_HANDLER);
    // Simulate a pre-lease queue. Rebuild from its original column list.
    db.conn
        .execute_batch(
            "ALTER TABLE queue_items RENAME TO original;
        CREATE TABLE queue_items AS SELECT pos,item_id,key,kind,class,priority,subject,
        handler,agent,deadline_ms,state,reason,claimed_by,claim_incarnation,enqueued_ms,
        claimed_ms,ended_ms,updated_ms FROM original;
        DROP TABLE original;",
        )
        .unwrap();
    let spec = request(&id, State::Parked, 1);
    let receipt = db
        .session_transition("svc", 2, &spec, 51)
        .unwrap()
        .receipt
        .unwrap();
    assert_eq!(receipt.cancelled, ["resume"]);
    assert_eq!(
        (receipt.pid, receipt.pid_start, receipt.boot_id),
        (None, None, None)
    );
}

#[test]
fn external_claim_fence_does_not_break_an_earlier_completion_replay() {
    let (_dir, mut db) = store();
    db.session_boot("svc", "a", None, 1).unwrap();
    let id = open_external(&mut db, "e").session_id;
    let writer = Writer {
        session: Some(&id),
        incarnation: None,
    };
    for key in ["completed", "held", "expired"] {
        enqueue(
            &mut db,
            1,
            key,
            &id,
            if key == "expired" {
                RESUME_HANDLER
            } else {
                "rule"
            },
        );
        claim(&mut db, 1, &id, key).unwrap();
    }
    db.queue_complete("worker", writer, "completed", None, None, 52)
        .unwrap();
    db.conn
        .execute(
            "UPDATE queue_items SET lease_until_ms=53 WHERE item_id='expired'",
            [],
        )
        .unwrap();
    let spec = request(&id, State::Planned, 0);
    let receipt = db
        .session_transition("human:op", None, &spec, 54)
        .unwrap()
        .receipt
        .unwrap();
    assert_eq!(receipt.cancelled, ["expired"]);
    assert_eq!(receipt.reopened, ["held"]);
    let expired = last_queue_move(&db, "expired");
    assert_eq!(expired["from"], "open");
    assert_eq!(expired["to"], "cancelled");
    for field in ["by", "session", "lease_until_ms"] {
        assert!(expired.get(field).is_none(), "{expired}");
    }
    assert!(
        db.queue_show("expired", 55)
            .unwrap()
            .unwrap()
            .claim_session
            .is_none()
    );
    assert!(matches!(
        claim(&mut db, 1, &id, "held"),
        Err(QueueError::SessionEnded { .. })
    ));
    assert!(
        db.queue_complete("worker", writer, "completed", None, None, 56)
            .unwrap()
            .replayed
    );
}

#[test]
fn upgrade_from_nine_preserves_history_verifies_backup_and_checks_snapshots() {
    use crate::{Upgrade, snapshot};
    let (dir, mut db) = store();
    db.session_boot("svc", "a", None, 1).unwrap();
    let id = open(&mut db, 1, "old", None).session_id;
    let path = dir.0.join("coord.sqlite").canonicalize().unwrap();
    let head = db.log_head().unwrap();
    db.conn
        .execute_batch(
            "DROP TABLE session_abandonments;
        UPDATE meta SET value='9' WHERE key='schema';
        UPDATE sessions SET state='done',reason='abandoned';",
        )
        .unwrap();
    assert!(
        db.session_show(&id)
            .unwrap()
            .unwrap()
            .0
            .abandonment_cause
            .is_none()
    );
    assert!(
        db.session_index(&Filter::default()).unwrap().sessions[0]
            .0
            .abandonment_cause
            .is_none()
    );
    drop(db);
    assert!(Store::open_read_only(&path).is_err());
    crate::store::FAIL_AT.with(|f| f.set(Some("verify_upgrade_copy")));
    let failed = Store::open_with(&path, 60_000, Upgrade::Allow);
    crate::store::FAIL_AT.with(|f| f.set(None));
    assert!(
        matches!(failed, Err(StoreError::Backup(ref error)) if error.contains("verify_upgrade_copy"))
    );
    let unmodified = Connection::open(&path).unwrap();
    assert_eq!(
        crate::store::meta(&unmodified, "schema")
            .unwrap()
            .as_deref(),
        Some("9")
    );
    assert!(
        unmodified
            .prepare("SELECT * FROM session_abandonments")
            .is_err()
    );
    assert!(
        !path
            .with_file_name("coord.sqlite.pre-9+msg5-to-10+msg5.sqlite")
            .exists()
    );
    drop(unmodified);
    let mut db = Store::open_with(&path, 60_000, Upgrade::Allow).unwrap();
    let backup = db.backup().unwrap().to_owned();
    assert!(backup.ends_with("coord.sqlite.pre-9+msg5-to-10+msg5.sqlite"));
    crate::check_restore_source(&path, &backup).unwrap();
    assert_eq!(head, db.log_head().unwrap());
    assert!(matches!(
        db.session_transition("svc", 1, &request(&id, State::Planned, 0), 42),
        Err(SessionError::BadTransition { .. })
    ));
    let old = Connection::open(&backup).unwrap();
    assert_eq!(
        crate::store::meta(&old, "schema").unwrap().as_deref(),
        Some("9")
    );
    assert!(old.prepare("SELECT * FROM session_abandonments").is_err());
    drop(old);
    drop(db);
    let restored = crate::restore(&path, &backup).unwrap();
    assert_eq!(restored.replaced, "10+msg5");
    assert_eq!(restored.restored, "9+msg5");
    let db = Store::open_with(&path, 60_000, Upgrade::Allow).unwrap();
    assert_eq!(head, db.log_head().unwrap());
    drop(db);
    let snapdir = Scratch(dir.0.with_extension("snapshot"));
    std::fs::create_dir_all(&snapdir.0).unwrap();
    let snap = snapdir.0.canonicalize().unwrap().join("copy.sqlite");
    snapshot::allow_single_op_cli_capture();
    snapshot::CliCapture::for_host()
        .unwrap()
        .capture(&path, &snap)
        .unwrap();
    snapshot::verify(&snap).unwrap();
    for p in [&path, &snap] {
        Connection::open(p)
            .unwrap()
            .execute("DROP TABLE session_abandonments", [])
            .unwrap();
    }
    assert!(
        snapshot::verify(&snap)
            .unwrap_err()
            .to_string()
            .contains("session_abandonments")
    );
    assert!(matches!(
        Store::open(&path, 60_000),
        Err(StoreError::BadMeta(_))
    ));
}
