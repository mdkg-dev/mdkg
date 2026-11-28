//! Lease events name who holds a refused claim's scope, and how long a
//! refused actor waited for its grant.

use mdkg_coord::{Coordinator, Error, Event, EventKind, Holder, Lease, Mode, Scope, Status};

fn s(x: &str) -> Scope {
    Scope::new(x)
}

fn kinds(events: &[Event]) -> Vec<EventKind> {
    events.iter().map(|e| e.kind).collect()
}

#[test]
fn a_conflict_names_the_holder_and_the_requester_and_a_grant_after_a_wait_its_wait() {
    let mut c = Coordinator::new(1_000);
    let a = c.claim("a", &s("src/lib.rs"), 0, None).unwrap();
    let claimed = c.drain_events();
    assert_eq!(kinds(&claimed), [EventKind::Claim]);
    assert_eq!(
        (
            &claimed[0].requester,
            &claimed[0].holder,
            claimed[0].wait_ms
        ),
        (&None, &None, None),
        "a plain grant names no holder and no wait"
    );

    // b is refused twice while a holds the file.
    for now in [100, 250] {
        let Err(Error::Held(refused)) = c.claim("b", &s("src/lib.rs"), now, None) else {
            panic!("a holds the file");
        };
        let events = c.drain_events();
        assert_eq!(kinds(&events), [EventKind::Conflict]);
        let e = &events[0];
        assert_eq!(e.kind.event_type(), "mdkg.lease.conflict");
        assert_eq!(
            (e.lease.clone(), e.actor.as_str(), e.at),
            (refused, "b", now)
        );
        assert_eq!(e.requester.as_deref(), Some("b"));
        assert_eq!(
            e.holder,
            Some(Holder {
                owner: "a".into(),
                lease: a.clone(),
            })
        );
    }

    // a releases; b's next claim is granted, and the wait runs from its
    // first refusal.
    c.release("a", &a, 400).unwrap();
    c.drain_events();
    let b = c.claim("b", &s("src/lib.rs"), 600, None).unwrap();
    let events = c.drain_events();
    assert_eq!(kinds(&events), [EventKind::Claim, EventKind::Granted]);
    let granted = &events[1];
    assert_eq!(granted.kind.event_type(), "mdkg.lease.granted");
    assert_eq!(
        (granted.lease.clone(), granted.actor.as_str(), granted.at),
        (b.clone(), "b", 600)
    );
    assert_eq!(granted.wait_ms, Some(500));
    assert_eq!(granted.holder, None);

    // Its next grant of the file came with no refusal since: no wait.
    c.release("b", &b, 700).unwrap();
    c.claim("b", &s("src/lib.rs"), 800, None).unwrap();
    assert_eq!(
        kinds(&c.drain_events()),
        [EventKind::Release, EventKind::Claim]
    );

    // A refusal of another scope isn't a wait for this one.
    c.claim("a", &s("src/main.rs"), 900, None).unwrap();
    assert!(c.claim("b", &s("src/main.rs"), 910, None).is_err());
    c.drain_events();
    let other = c.claim("b", &s("Cargo.toml"), 920, None).unwrap();
    let events = c.drain_events();
    assert_eq!(kinds(&events), [EventKind::Claim], "{events:?}");
    assert_eq!(events[0].lease, other);
}

#[test]
fn the_event_fields_are_optional_on_the_wire() {
    let mut c = Coordinator::new(1_000);
    c.claim("a", &s("f"), 0, None).unwrap();
    let event = c.drain_events().remove(0);
    let text = serde_json::to_string(&event).unwrap();
    assert!(
        !text.contains("holder") && !text.contains("wait_ms"),
        "{text}"
    );
    // An event stored before these fields reads back.
    let old: Event = serde_json::from_str(
        r#"{"kind":"conflict","lease":"lease-2","actor":"b","scope":"f","at":5}"#,
    )
    .unwrap();
    assert_eq!((old.requester, old.holder, old.wait_ms), (None, None, None));
}

#[test]
fn a_shared_claim_refused_by_an_exclusive_holder_names_it() {
    let mut c = Coordinator::new(1_000);
    let a = c.claim("a", &s("src"), 0, None).unwrap();
    assert!(
        c.claim_mode("b", &s("src/lib.rs"), Mode::Shared, 1, None)
            .is_err()
    );
    let events = c.drain_events();
    assert_eq!(
        events.last().and_then(|e| e.holder.clone()),
        Some(Holder {
            owner: "a".into(),
            lease: a,
        })
    );
}

#[test]
fn an_offline_lease_reconciled_into_a_held_scope_names_its_holder() {
    let mut c = Coordinator::new(1_000);
    let a = c.claim("a", &s("f"), 0, None).unwrap();
    c.drain_events();
    let offline = Lease {
        id: mdkg_coord::LeaseId("local-1".into()),
        owner: "b".into(),
        scope: s("f"),
        mode: Mode::Exclusive,
        base: String::new(),
        deadline: 500,
        status: Status::Active,
        confirmed: false,
        offline: true,
        committed_at: None,
        result: None,
        reason: None,
        local_id: None,
        changeset: None,
        node: None,
        branch: None,
        session: None,
        granted: None,
    };
    let (_, status) = c.reconcile(offline, 10).unwrap();
    assert_eq!(status, Status::Conflict);
    let events = c.drain_events();
    let e = events.last().unwrap();
    assert_eq!(e.kind, EventKind::Conflict);
    assert_eq!(e.actor, "coordinator");
    assert_eq!(e.requester.as_deref(), Some("b"));
    assert_eq!(
        e.holder,
        Some(Holder {
            owner: "a".into(),
            lease: a.clone(),
        })
    );
    // b worked offline rather than waiting, and the reconciled lease's
    // deadline isn't a refusal time: its next grant reports no wait.
    c.release("a", &a, 20).unwrap();
    c.drain_events();
    c.claim("b", &s("f"), 30, None).unwrap();
    let events = c.drain_events();
    assert!(
        events.iter().all(|e| e.kind != EventKind::Granted),
        "{events:?}"
    );
}
