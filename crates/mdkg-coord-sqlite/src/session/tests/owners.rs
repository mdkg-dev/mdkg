//! Field checks, ends, touches, owners and the `owner` column.

use super::*;

#[test]
fn reasons_turns_and_fields_are_checked() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let a = open(&mut store, 1, "a", None);
    let id = a.session_id.clone();
    let mut spec = to(&mut store, 1, &id, State::Starting);
    assert!(matches!(
        store.session_transition("svc", 1, &spec, 2),
        Err(SessionError::Field { field: "key", .. })
    ));
    spec.key = Some("l1".into());
    spec.reason = Some("why".into());
    assert!(matches!(
        store.session_transition("svc", 1, &spec, 2),
        Err(SessionError::BadReason { .. })
    ));
    start(&mut store, 1, &id, "l1");
    let mut wrong = to(&mut store, 1, &id, State::Running);
    wrong.turn = Some(7);
    assert!(matches!(
        store.session_transition("svc", 1, &wrong, 3),
        Err(SessionError::TurnMismatch {
            given: 7,
            current: 1
        })
    ));
    run(&mut store, 1, &id, 1);
    let mut wait = to(&mut store, 1, &id, State::Waiting);
    wait.reason = Some("nap".into());
    assert!(matches!(
        store.session_transition("svc", 1, &wait, 4),
        Err(SessionError::BadReason { .. })
    ));
    wait.reason = Some("review".into());
    wait.wait_on = Some("head 0123abcd".into());
    wait.exit = Some("handoff".into());
    let moved = store.session_transition("svc", 1, &wait, 5).unwrap();
    assert_eq!(moved.session.wait_on.as_deref(), Some("head 0123abcd"));
    let turn = moved.turn.unwrap();
    assert_eq!(turn.exit.as_deref(), Some("handoff"));
    assert_eq!(turn.ended_ms, Some(5));
    // `exit` on a move that ends no turn is refused.
    let mut park = to(&mut store, 1, &id, State::Parked);
    park.reason = Some("stop".into());
    park.exit = Some("x".into());
    assert!(matches!(
        store.session_transition("svc", 1, &park, 6),
        Err(SessionError::Field { field: "exit", .. })
    ));
    // Replacing the harness session needs a reason.
    let mut resume = to(&mut store, 1, &id, State::Starting);
    resume.key = Some("l2".into());
    resume.harness_session = Some("h1".into());
    store.session_transition("svc", 1, &resume, 7).unwrap();
    let mut stop = to(&mut store, 1, &id, State::Interrupted);
    stop.reason = Some("spawn_failed".into());
    store.session_transition("svc", 1, &stop, 8).unwrap();
    let mut rotate = to(&mut store, 1, &id, State::Starting);
    rotate.key = Some("l3".into());
    rotate.harness_session = Some("h2".into());
    assert!(matches!(
        store.session_transition("svc", 1, &rotate, 9),
        Err(SessionError::Field {
            field: "harness_session_reason",
            ..
        })
    ));
    rotate.harness_session_reason = Some("context_full".into());
    let moved = store.session_transition("svc", 1, &rotate, 9).unwrap();
    assert_eq!(moved.session.harness_session.as_deref(), Some("h2"));
    assert_eq!(moved.session.turn, 3);
}

/// SESSIONTIPCLEAR: an end that leaves the harness session out keeps
/// the session's tip; an end that clears it leaves none, with its
/// reason, so the next turn names a new one with no replace reason.
#[test]
fn an_end_clears_the_harness_session_only_when_it_says_so() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let id = open(&mut store, 1, "a", None).session_id;
    let run = |store: &mut Store, key: &str, turn: u64, now: u64| {
        let mut s = to(store, 1, &id, State::Starting);
        s.key = Some(key.into());
        if turn == 1 {
            s.harness_session = Some("h1".into());
        }
        store.session_transition("svc", 1, &s, now).unwrap();
        let mut r = to(store, 1, &id, State::Running);
        r.turn = Some(turn);
        r.pid = Some(4242);
        r.pid_start = Some("1".into());
        r.boot_id = Some("boot-a".into());
        store.session_transition("svc", 1, &r, now + 1).unwrap();
    };
    run(&mut store, "l1", 1, 2);
    // An end that omits the harness session keeps it.
    let mut wait = to(&mut store, 1, &id, State::Waiting);
    wait.reason = Some("answer".into());
    let kept = store.session_transition("svc", 1, &wait, 4).unwrap();
    assert_eq!(kept.session.harness_session.as_deref(), Some("h1"));
    assert_eq!(kept.session.harness_session_reason, None);
    run(&mut store, "l2", 2, 5);
    // A clear names no harness session, and needs a reason.
    let mut end = to(&mut store, 1, &id, State::Interrupted);
    end.reason = Some("resume_conflict".into());
    end.exit = Some("resume_conflict".into());
    end.clear_harness_session = true;
    end.harness_session = Some("h2".into());
    end.harness_session_reason = Some("resume_conflict".into());
    assert!(matches!(
        store.session_transition("svc", 1, &end, 7),
        Err(SessionError::Field {
            field: "clear_harness_session",
            ..
        })
    ));
    end.harness_session = None;
    end.harness_session_reason = None;
    assert!(matches!(
        store.session_transition("svc", 1, &end, 7),
        Err(SessionError::Field {
            field: "harness_session_reason",
            ..
        })
    ));
    let (row, _) = store.session_show(&id).unwrap().unwrap();
    assert_eq!(row.harness_session.as_deref(), Some("h1"), "refused");
    // The clear leaves none, with its reason, on the row and its read.
    end.harness_session_reason = Some("resume_conflict".into());
    let cleared = store.session_transition("svc", 1, &end, 7).unwrap();
    assert_eq!(cleared.session.harness_session, None);
    assert_eq!(
        cleared.session.harness_session_reason.as_deref(),
        Some("resume_conflict")
    );
    let (row, _) = store.session_show(&id).unwrap().unwrap();
    assert_eq!(row.harness_session, None);
    assert_eq!(
        row.harness_session_reason.as_deref(),
        Some("resume_conflict")
    );
    // The next turn names a new harness session: nothing to replace.
    let mut fresh = to(&mut store, 1, &id, State::Starting);
    fresh.key = Some("l3".into());
    fresh.harness_session = Some("h3".into());
    let moved = store.session_transition("svc", 1, &fresh, 8).unwrap();
    assert_eq!(moved.session.harness_session.as_deref(), Some("h3"));
}

#[test]
fn touch_writes_at_most_once_a_minute_and_records_nothing() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let a = open(&mut store, 1, "a", None);
    start(&mut store, 1, &a.session_id, "l1");
    assert!(matches!(
        store.session_touch(1, &a.session_id, 1, 100),
        Err(SessionError::BadTransition { .. })
    ));
    run(&mut store, 1, &a.session_id, 1);
    let records = kinds(&store).len();
    assert!(
        store
            .session_touch(1, &a.session_id, 1, 100)
            .unwrap()
            .written
    );
    assert!(
        !store
            .session_touch(1, &a.session_id, 1, 100 + 59_999)
            .unwrap()
            .written
    );
    assert!(
        store
            .session_touch(1, &a.session_id, 1, 100 + 60_000)
            .unwrap()
            .written
    );
    assert_eq!(kinds(&store).len(), records);
    let (_, turns) = store.session_show(&a.session_id).unwrap().unwrap();
    assert_eq!(turns[0].last_output_ms, Some(60_100));
}

#[test]
fn a_store_with_no_sessions_reads_as_none_and_lists_filter() {
    let (_d, mut store) = store();
    assert_eq!(store.session_list(&Filter::default()).unwrap(), vec![]);
    assert_eq!(store.session_incarnation().unwrap(), None);
    assert_eq!(store.session_show("nope").unwrap(), None);
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let a = open(&mut store, 1, "a", Some("task-a"));
    let b = open(&mut store, 1, "b", Some("task-b"));
    let mut done = to(&mut store, 1, &b.session_id, State::Done);
    done.reason = Some("report".into());
    store.session_transition("svc", 1, &done, 5).unwrap();
    let live = store
        .session_list(&Filter {
            live: true,
            ..Filter::default()
        })
        .unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].session_id, a.session_id);
    let by_task = store
        .session_list(&Filter {
            task: Some("task-b".into()),
            states: vec![State::Done],
            ..Filter::default()
        })
        .unwrap();
    assert_eq!(by_task.len(), 1);
    let mut close = to(&mut store, 1, &b.session_id, State::Closed);
    close.reason = None;
    let closed = store.session_transition("svc", 1, &close, 6).unwrap();
    assert_eq!(closed.session.closed_ms, Some(6));
    assert!(matches!(
        store.session_transition("svc", 1, &close, 7),
        Err(SessionError::BadTransition { .. })
    ));
}

/// The owner is fixed at open, shown on the row, carried in
/// every transition's record, and part of what a replayed open must
/// match; absent, it is managed.
#[test]
fn a_session_s_owner_is_recorded_and_carried() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let managed = open(&mut store, 1, "m", None);
    assert_eq!(managed.owner, Owner::Managed);
    let ext = open_external(&mut store, "e");
    assert_eq!(ext.owner, Owner::External);
    let (row, _) = store.session_show(&ext.session_id).unwrap().unwrap();
    assert_eq!(row.owner, Owner::External);
    let listed = store.session_list(&Filter::default()).unwrap();
    let owners: Vec<_> = listed.iter().map(|r| r.owner).collect();
    assert_eq!(owners, [Owner::External, Owner::Managed], "in id order");
    let stored: Vec<Option<String>> = store
        .conn
        .prepare("SELECT owner FROM sessions ORDER BY session_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        stored,
        [Some("external".to_string()), Some("managed".to_string())],
        "both owners are written, not left null"
    );
    start(&mut store, 1, &ext.session_id, "launch-1");
    let bodies: Vec<Value> = kinds(&store)
        .into_iter()
        .filter(|(k, _)| k == TRANSITION)
        .map(|(_, b)| b)
        .collect();
    let owners: Vec<_> = bodies.iter().map(|b| b["owner"].clone()).collect();
    assert_eq!(
        owners,
        [json!("managed"), json!("external"), json!("external")]
    );
    // The same key as another owner is another session's key.
    let other = OpenSpec {
        key: "e".into(),
        kind: "worker".into(),
        harness: Some("claude".into()),
        ..OpenSpec::default()
    };
    assert!(matches!(
        store.session_open("svc", 1, &other, 11, minter()),
        Err(SessionError::KeyReused { .. })
    ));
}

/// K1 R2: a boot interrupts the managed sessions the old incarnation
/// left running and leaves an external one as it was: its state, its
/// open turn and the leases it holds.
#[test]
fn an_external_running_session_survives_a_boot() {
    use mdkg_coord::{Command, Outcome, Scope};
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let managed = open(&mut store, 1, "m", None);
    start(&mut store, 1, &managed.session_id, "launch-m");
    run(&mut store, 1, &managed.session_id, 1);
    let ext = open_external(&mut store, "e");
    start(&mut store, 1, &ext.session_id, "launch-e");
    run(&mut store, 1, &ext.session_id, 1);
    let claimed = store
        .execute(&Command::Claim {
            owner: "x".into(),
            scope: Scope::new("src/lib.rs"),
            mode: mdkg_coord::Mode::Exclusive,
            now: 31,
            request: None,
            node: None,
            branch: None,
        })
        .unwrap();
    let Outcome::Lease { lease } = claimed else {
        panic!("claimed: {claimed:?}");
    };
    store
        .execute(&Command::Hold {
            owner: "x".into(),
            lease: lease.clone(),
            session: ext.session_id.clone(),
        })
        .unwrap();
    // A starting external session is left alone too: no `gap`.
    let fresh = open_external(&mut store, "f");
    start(&mut store, 1, &fresh.session_id, "launch-f");

    let booted = store.session_boot("svc", "boot-b", None, 40).unwrap();
    let settled: Vec<_> = booted.settled.iter().map(|s| &s.session_id).collect();
    assert_eq!(settled, [&managed.session_id], "only the managed one");
    let (row, turns) = store.session_show(&ext.session_id).unwrap().unwrap();
    assert_eq!(row.state, State::Running);
    assert_eq!(row.reason, None);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].ended_ms, None, "its turn is still open");
    assert_eq!(turns[0].exit, None);
    assert_eq!(held_by(&store, &ext.session_id), [lease.0]);
    let (fresh_row, _) = store.session_show(&fresh.session_id).unwrap().unwrap();
    assert_eq!(fresh_row.state, State::Starting);
    let (m, _) = store.session_show(&managed.session_id).unwrap().unwrap();
    assert_eq!(m.state, State::Interrupted);
}

/// K1 R3: after a boot, an external session's writer moves and
/// touches it with no incarnation, or the old one, and the record
/// carries the newest; a managed session's stale writer is still
/// refused, and a managed write must name an incarnation.
#[test]
fn external_writes_are_fenced_by_the_session_not_the_incarnation() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let managed = open(&mut store, 1, "m", None);
    let ext = open_external(&mut store, "e");
    start(&mut store, 1, &ext.session_id, "launch-e");
    store.session_boot("svc", "boot-a", None, 25).unwrap();

    // The writer from incarnation 1 confirms the start it made.
    let mut running = to(&mut store, 1, &ext.session_id, State::Running);
    running.turn = Some(1);
    running.pid = Some(4242);
    running.pid_start = Some("1794850000".into());
    running.boot_id = Some("boot-a".into());
    let moved = store.session_transition("svc", 1, &running, 30).unwrap();
    assert_eq!(moved.session.state, State::Running);
    assert!(
        store
            .session_touch(None, &ext.session_id, 1, 100)
            .unwrap()
            .written
    );
    assert!(
        store.session_touch(1, &ext.session_id, 2, 200).is_err(),
        "still fenced by its open turn"
    );
    let mut wait = to(&mut store, 2, &ext.session_id, State::Waiting);
    wait.reason = Some("answer".into());
    assert!(store.session_vet("svc", None, &wait).unwrap());
    store.session_transition("svc", None, &wait, 40).unwrap();
    // ... and by its own state: the table still applies.
    let again = to(&mut store, 2, &ext.session_id, State::Running);
    assert!(matches!(
        store.session_transition("svc", None, &again, 41),
        Err(SessionError::BadTransition { .. })
    ));
    let last = kinds(&store).pop().unwrap().1;
    assert_eq!(last["to"], "waiting");
    assert_eq!(last["incarnation"], 2, "the newest, not the one it named");

    // A managed session's writer is fenced as before.
    let mut held = to(&mut store, 1, &managed.session_id, State::Held);
    held.reason = Some("stop".into());
    assert!(matches!(
        store.session_transition("svc", 1, &held, 50),
        Err(SessionError::StaleIncarnation {
            given: 1,
            current: 2
        })
    ));
    assert!(matches!(
        store.session_transition("svc", None, &held, 50),
        Err(SessionError::Field {
            field: "incarnation",
            ..
        })
    ));
    assert!(matches!(
        store.session_touch(1, &managed.session_id, 1, 50),
        Err(SessionError::StaleIncarnation { .. })
    ));
    store.session_transition("svc", 2, &held, 51).unwrap();
    // A stale writer naming no session hears it is stale.
    let ghost = to(&mut store, 1, "no-such-session", State::Held);
    assert!(matches!(
        store.session_transition("svc", 1, &ghost, 52),
        Err(SessionError::StaleIncarnation { .. })
    ));
}

/// An external session needs no boot: before the first, it opens and
/// starts under incarnation 0.
#[test]
fn an_external_session_needs_no_incarnation() {
    let (_d, mut store) = store();
    let ext = open_external(&mut store, "e");
    let moved = start(&mut store, 7, &ext.session_id, "launch-e");
    assert_eq!(moved.turn.unwrap().incarnation, 0);
    let spec = OpenSpec {
        key: "m".into(),
        kind: "worker".into(),
        ..OpenSpec::default()
    };
    assert!(matches!(
        store.session_open("svc", 1, &spec, 10, minter()),
        Err(SessionError::NoIncarnation)
    ));
}

/// K1 R4: the `owner` column is nullable and added by a guarded ALTER.
/// A store from before it reads every row as managed (reads don't
/// alter it), and a build from before it reads and writes a store
/// this build wrote through its own column lists.
#[test]
fn stores_from_before_and_after_the_owner_column_read_both_ways() {
    let (_d, mut store) = store();
    // A store a build before the column wrote: its schema and insert.
    store.conn.execute_batch(SCHEMA).unwrap();
    let old_insert = "INSERT INTO sessions (session_id, open_key, type, state, turn, \
             created_ms, updated_ms, open_context) VALUES (?1, ?2, 'worker', 'running', 1, 5, 5, '[]')";
    store
        .conn
        .execute(
            old_insert,
            params!["01a1e500-0000-7000-8000-00000000000a", "old"],
        )
        .unwrap();
    assert!(!has_column(&store.conn, "owner").unwrap());
    let (row, _) = store
        .session_show("01a1e500-0000-7000-8000-00000000000a")
        .unwrap()
        .unwrap();
    assert_eq!(row.owner, Owner::Managed);
    assert_eq!(
        store.session_list(&Filter::default()).unwrap().len(),
        1,
        "a list reads it too"
    );
    assert_eq!(
        may_hold(&store.conn, "01a1e500-0000-7000-8000-00000000000a").unwrap(),
        Holdable::Live
    );
    assert!(
        !has_column(&store.conn, "owner").unwrap(),
        "reads never alter"
    );

    // This build's first write adds the column; the old row stays
    // managed, so the boot interrupts it.
    let booted = store.session_boot("svc", "boot-a", None, 10).unwrap();
    assert!(has_column(&store.conn, "owner").unwrap());
    assert_eq!(booted.settled.len(), 1);
    let ext = open_external(&mut store, "e");

    // A build before the column: its select and insert by name.
    let old_columns = "session_id, open_key, type, flow, task, reports_to, harness, \
             model, effort, harness_session, harness_session_reason, cwd, branch, head, state, \
             reason, wait_on, turn, created_ms, updated_ms, closed_ms";
    let seen: Vec<(String, String)> = store
        .conn
        .prepare(&format!(
            "SELECT {old_columns}, open_context FROM sessions ORDER BY session_id"
        ))
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(14)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen.contains(&(ext.session_id.clone(), "planned".to_string())));
    store
        .conn
        .execute(
            old_insert,
            params!["01a1e500-0000-7000-8000-00000000000b", "old-2"],
        )
        .unwrap();
    let (row, _) = store
        .session_show("01a1e500-0000-7000-8000-00000000000b")
        .unwrap()
        .unwrap();
    assert_eq!(row.owner, Owner::Managed, "its rows read as managed");
}
