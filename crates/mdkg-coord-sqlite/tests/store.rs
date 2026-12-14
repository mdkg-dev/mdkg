//! The store persists, replays and serializes writers across connections.

#[path = "common/temp.rs"]
mod temp;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use mdkg_coord::{Command, Error, LeaseId, Outcome, Scope};
use mdkg_coord_sqlite::{Store, StoreError, Upgrade};

/// Opens a store with an explicit allow, as a host's activation or
/// `--allow-store-upgrade` does: one that upgrades even a managed store.
fn allowing(path: &std::path::Path, ttl: u64) -> Result<Store, StoreError> {
    Store::open_with(path, ttl, Upgrade::Allow)
}

/// A scratch directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = temp::dir(&format!("mdkg-coord-sqlite-{name}"));
        Scratch(dir)
    }

    fn db(&self) -> PathBuf {
        self.0.join("mdkg").join("coord.sqlite")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn register(leaf: &str) -> Command {
    Command::Register {
        leaf: Scope::new(leaf),
        content: format!("{leaf}@0"),
    }
}

fn claim(owner: &str, scope: &str, now: u64) -> Command {
    Command::Claim {
        owner: owner.into(),
        scope: Scope::new(scope),
        mode: mdkg_coord::Mode::Exclusive,
        now,
        request: None,
        node: None,
        branch: None,
    }
}

#[test]
fn read_only_open_never_creates_or_writes_the_store() {
    let dir = Scratch::new("read-only");
    assert!(Store::open_read_only(&dir.db()).unwrap().is_none());
    assert!(!dir.db().parent().unwrap().exists());
    let mut writer = allowing(&dir.db(), 100).unwrap();
    writer.execute(&register("w/a")).unwrap();
    let before = writer.coordinator().unwrap();
    let journal = writer.journal().unwrap();
    let mut reader = Store::open_read_only(&dir.db()).unwrap().unwrap();
    assert_eq!(reader.ttl(), 100);
    assert_eq!(reader.coordinator().unwrap(), before);
    assert!(matches!(
        reader.execute(&register("w/b")),
        Err(StoreError::Sqlite(_))
    ));
    assert_eq!(writer.journal().unwrap(), journal);
    writer.execute(&register("w/c")).unwrap();
    assert_eq!(reader.coordinator().unwrap(), writer.coordinator().unwrap());
}

#[test]
fn read_only_open_refuses_an_old_schema_without_upgrading_it() {
    let dir = Scratch::new("read-only-old");
    drop(allowing(&dir.db(), 100).unwrap());
    let conn = rusqlite::Connection::open(dir.db()).unwrap();
    conn.execute("UPDATE meta SET value = '3' WHERE key = 'schema'", [])
        .unwrap();
    assert!(Store::open_read_only(&dir.db()).is_err());
    let schema: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(schema, "3");
    assert_eq!(
        std::fs::read_dir(dir.db().parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".pre-"))
            .count(),
        0
    );
}

#[test]
fn observation_recording_is_zero_wait_and_never_upgrades() {
    let dir = Scratch::new("observation-write");
    let store = allowing(&dir.db(), 100).unwrap();
    let observation = mdkg_coord::Observation {
        read_generation: store.coordinator().unwrap().generation(),
        leaves: Default::default(),
        merged: Default::default(),
        prefix: None,
    };
    let conn = rusqlite::Connection::open(dir.db()).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(
        Store::try_record_observation(&dir.db(), &observation).unwrap(),
        Some("store busy")
    );
    conn.execute_batch("ROLLBACK; UPDATE meta SET value = '3' WHERE key = 'schema';")
        .unwrap();
    assert_eq!(
        Store::try_record_observation(&dir.db(), &observation).unwrap(),
        Some("schema not current")
    );
    let schema: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(schema, "3");
    let missing = dir.0.join("missing.sqlite");
    assert!(Store::try_record_observation(&missing, &observation).is_err());
    assert!(!missing.exists());
    assert_eq!(
        std::fs::read_dir(dir.db().parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".pre-"))
            .count(),
        0
    );
}

#[test]
fn observation_recording_leaves_a_newer_coordinator_and_its_records_untouched() {
    let dir = Scratch::new("observation-raced");
    let mut writer = allowing(&dir.db(), 100).unwrap();
    writer.execute(&register("w/a")).unwrap();
    let slow = mdkg_coord::Observation {
        read_generation: writer.coordinator().unwrap().generation(),
        leaves: [(Scope::new("w/a"), "slow".into())].into(),
        ..Default::default()
    };
    writer
        .execute(&Command::ObserveMain {
            observation: mdkg_coord::Observation {
                leaves: [(Scope::new("w/a"), "newer".into())].into(),
                ..slow.clone()
            },
        })
        .unwrap();
    let state = writer.coordinator().unwrap();
    let journal = writer.journal().unwrap();
    let log = writer.log_texts().unwrap();
    let log_head = writer.log_head().unwrap();
    assert_eq!(
        Store::try_record_observation(&dir.db(), &slow).unwrap(),
        Some("coordinator changed")
    );
    assert_eq!(writer.coordinator().unwrap(), state);
    assert_eq!(writer.journal().unwrap(), journal);
    assert_eq!(writer.log_texts().unwrap(), log);
    assert_eq!(writer.log_head().unwrap(), log_head);
    writer.verify().unwrap();
}

#[test]
fn an_old_observation_cannot_settle_an_unlanded_revert() {
    let dir = Scratch::new("observation-revert-race");
    let mut store = allowing(&dir.db(), 100).unwrap();
    store.execute(&register("w/a")).unwrap();
    let mut commit = |owner: &str, content: &str, now| {
        let lease = match store.execute(&claim(owner, "w/a", now)).unwrap() {
            Outcome::Lease { lease } => lease,
            other => panic!("{other:?}"),
        };
        match store
            .execute(&Command::Commit {
                owner: owner.into(),
                lease,
                changes: [(Scope::new("w/a"), Some(content.into()))].into(),
                source: None,
                now: now + 1,
                landed: false,
            })
            .unwrap()
        {
            Outcome::Committed { changeset } => changeset,
            other => panic!("{other:?}"),
        }
    };
    let c = commit("c", "B", 0);
    let d = commit("d", "w/a@0", 2);
    let slow = mdkg_coord::Observation {
        read_generation: store.coordinator().unwrap().generation(),
        leaves: [(Scope::new("w/a"), "w/a@0".into())].into(),
        ..Default::default()
    };
    // C lands after status's snapshot; D's revert has never landed.
    store
        .execute(&Command::ObserveMain {
            observation: mdkg_coord::Observation {
                leaves: [(Scope::new("w/a"), "B".into())].into(),
                ..slow.clone()
            },
        })
        .unwrap();
    let before = store.coordinator().unwrap();
    assert_eq!(
        before.changeset(c).unwrap().state,
        mdkg_coord::Settlement::Committed
    );
    assert_eq!(
        before.changeset(d).unwrap().state,
        mdkg_coord::Settlement::Sequenced
    );
    let mut unsafe_projection = before.clone();
    unsafe_projection.apply(&Command::ObserveMain {
        observation: slow.clone(),
    });
    assert_eq!(
        unsafe_projection.changeset(d).unwrap().state,
        mdkg_coord::Settlement::Committed,
        "the kernel's External-only guard does not protect this Settle action"
    );
    let journal = store.journal().unwrap();
    let log = store.log_head().unwrap();
    assert_eq!(
        Store::try_record_observation(&dir.db(), &slow).unwrap(),
        Some("coordinator changed")
    );
    assert_eq!(store.coordinator().unwrap(), before);
    assert_eq!(store.journal().unwrap(), journal);
    assert_eq!(store.log_head().unwrap(), log);
}

#[test]
fn state_survives_reopening() {
    let dir = Scratch::new("reopen");
    let mut store = Store::open(&dir.db(), 100).unwrap();
    store.execute(&register("w/a")).unwrap();
    let outcome = store.execute(&claim("x", "w/a", 0)).unwrap();
    assert!(matches!(outcome, Outcome::Lease { .. }));
    let before = store.coordinator().unwrap();
    drop(store);
    let store = Store::open(&dir.db(), 5).unwrap();
    assert_eq!(
        store.ttl(),
        100,
        "the ttl is fixed when the store is created"
    );
    assert_eq!(store.coordinator().unwrap(), before);
    store.verify().unwrap();
}

#[test]
fn refusals_are_journaled_and_replay_identically() {
    let dir = Scratch::new("refusals");
    let mut store = Store::open(&dir.db(), 100).unwrap();
    store.execute(&register("w/a")).unwrap();
    store.execute(&claim("x", "w/a", 0)).unwrap();
    let held = store.execute(&claim("y", "w/a", 1)).unwrap();
    assert!(matches!(
        held,
        Outcome::Refused {
            error: Error::Held(_)
        }
    ));
    let not_owner = store
        .execute(&Command::Release {
            owner: "y".into(),
            lease: LeaseId("lease-0".into()),
            now: 2,
        })
        .unwrap();
    assert_eq!(not_owner.error(), Some(&Error::NotOwner));
    assert_eq!(store.journal().unwrap().len(), 4);
    store.verify().unwrap();
}

#[test]
fn a_lost_snapshot_is_detected_and_rebuilt_from_the_journal() {
    let dir = Scratch::new("rebuild");
    let mut store = Store::open(&dir.db(), 100).unwrap();
    for leaf in ["w/a", "w/b"] {
        store.execute(&register(leaf)).unwrap();
    }
    store.execute(&claim("x", "w", 0)).unwrap();
    let before = store.coordinator().unwrap();
    drop(store);

    rusqlite::Connection::open(dir.db())
        .unwrap()
        .execute("DELETE FROM state", [])
        .unwrap();
    let mut store = Store::open(&dir.db(), 100).unwrap();
    assert!(matches!(
        store.coordinator(),
        Err(StoreError::Inconsistent { .. })
    ));
    assert_eq!(store.rebuild().unwrap(), before);
    assert_eq!(store.coordinator().unwrap(), before);
    store.execute(&claim("y", "w/a", 1)).unwrap();
    store.verify().unwrap();
}

#[test]
fn concurrent_writers_take_turns() {
    let dir = Scratch::new("concurrent");
    let mut store = Store::open(&dir.db(), 1_000).unwrap();
    for t in 0..4 {
        for i in 0..25 {
            store.execute(&register(&format!("w/{t}/{i}"))).unwrap();
        }
    }
    let db = dir.db();
    let handles: Vec<_> = (0..4)
        .map(|t| {
            let db = db.clone();
            std::thread::spawn(move || {
                let mut store = Store::open(&db, 1_000).expect("open");
                (0..25)
                    .map(|i| {
                        match store
                            .execute(&claim(&format!("agent-{t}"), &format!("w/{t}/{i}"), i))
                            .expect("execute")
                        {
                            Outcome::Lease { lease } => lease,
                            other => panic!("claim refused: {other:?}"),
                        }
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let leases: Vec<LeaseId> = handles
        .into_iter()
        .flat_map(|h| h.join().expect("thread"))
        .collect();
    let unique: BTreeSet<_> = leases.iter().collect();
    assert_eq!(unique.len(), 100, "every claim got its own lease id");
    assert_eq!(store.journal().unwrap().len(), 200);
    store.verify().unwrap();
}

#[test]
fn reads_never_see_a_half_written_state_while_another_worktree_writes() {
    let dir = Scratch::new("reads");
    let mut writer = Store::open(&dir.db(), 1_000).expect("open");
    writer.execute(&register("w/a")).expect("register");
    let path = dir.db();
    // Opened before the writer starts: every open takes the write lock
    // briefly, and SQLite's busy wait isn't fair, so an open racing a
    // writer that never pauses can wait out the whole busy timeout under
    // load (seconds were seen). This test is about reads during writes.
    let reader = Store::open(&dir.db(), 1_000).expect("open");
    let mut w = Store::open(&path, 1_000).expect("open");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let handle = std::thread::spawn(move || {
        let mut now = 0;
        while !flag.load(std::sync::atomic::Ordering::Relaxed) {
            now += 1;
            w.execute(&Command::ExpireDue { now }).expect("write");
        }
    });
    for _ in 0..3_000 {
        reader.coordinator().expect("a consistent read");
    }
    reader.verify().expect("verify reads one snapshot");
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    handle.join().expect("writer");
}

#[test]
fn rebuild_never_drops_a_command_another_worktree_wrote() {
    let dir = Scratch::new("rebuild-race");
    let mut store = Store::open(&dir.db(), 1_000).expect("open");
    store.execute(&register("w/0")).expect("register");
    let path = dir.db();
    let handle = std::thread::spawn(move || {
        let mut w = Store::open(&path, 1_000).expect("open");
        for i in 1..200 {
            w.execute(&register(&format!("w/{i}"))).expect("register");
        }
    });
    for _ in 0..60 {
        store.rebuild().expect("rebuild");
    }
    handle.join().expect("writer");
    let replayed = store.replay().expect("replay");
    assert_eq!(
        store.coordinator().expect("state"),
        replayed,
        "rebuild lost writes"
    );
    assert_eq!(replayed.leaves().len(), 200);
}

#[test]
fn an_observation_that_changes_nothing_is_not_journaled() {
    let dir = Scratch::new("quiet");
    let mut store = Store::open(&dir.db(), 1_000).expect("open");
    store.execute(&register("w/a")).expect("register");
    let observe = Command::ObserveMain {
        observation: mdkg_coord::Observation {
            read_generation: store.coordinator().expect("state").generation(),
            leaves: [(Scope::new("w/a"), "w/a@0".to_string())].into(),
            ..Default::default()
        },
    };
    let before = store.journal().expect("journal").len();
    for _ in 0..5 {
        store.execute(&observe).expect("observe");
    }
    assert_eq!(store.journal().expect("journal").len(), before);
    store.verify().expect("state still matches the journal");
}

fn schema_of(db: &std::path::Path) -> String {
    rusqlite::Connection::open(db)
        .expect("store")
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })
        .expect("store")
}

fn set_schema(db: &std::path::Path, version: &str) {
    rusqlite::Connection::open(db)
        .expect("store")
        .execute("UPDATE meta SET value = ?1 WHERE key = 'schema'", [version])
        .expect("store");
}

/// Leases carry a mode since schema "2", every write a record since "3",
/// and the flow tables since "4". A "1" store upgrades in place and keeps
/// its state; any other version is refused, as an older binary refuses "2".
#[test]
fn a_schema_1_store_upgrades_in_place_and_others_are_refused() {
    let dir = Scratch::new("schema");
    let mut store = allowing(&dir.db(), 100).unwrap();
    store.execute(&register("w/a")).unwrap();
    store.execute(&claim("x", "w/a", 0)).unwrap();
    let before = store.coordinator().unwrap();
    drop(store);
    assert_eq!(schema_of(&dir.db()), "10");

    // A store as a pre-mode binary left it: schema "1", leases without a
    // mode field.
    set_schema(&dir.db(), "1");
    {
        let conn = rusqlite::Connection::open(dir.db()).unwrap();
        let json: String = conn
            .query_row("SELECT coordinator FROM state WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mut state: serde_json::Value = serde_json::from_str(&json).unwrap();
        for lease in state["leases"].as_object_mut().unwrap().values_mut() {
            lease.as_object_mut().unwrap().remove("mode");
        }
        conn.execute(
            "UPDATE state SET coordinator = ?1 WHERE id = 1",
            [state.to_string()],
        )
        .unwrap();
        // The journal too: a pre-mode build wrote claims without a mode.
        let rows: Vec<(i64, String)> = conn
            .prepare("SELECT seq, command FROM journal")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (seq, command) in rows {
            let mut command: serde_json::Value = serde_json::from_str(&command).unwrap();
            if let Some(o) = command.as_object_mut() {
                o.remove("mode");
            }
            conn.execute(
                "UPDATE journal SET command = ?1 WHERE seq = ?2",
                rusqlite::params![command.to_string(), seq],
            )
            .unwrap();
        }
    }
    let store = allowing(&dir.db(), 100).unwrap();
    assert_eq!(store.coordinator().unwrap(), before);
    store.verify().unwrap();
    drop(store);
    assert_eq!(schema_of(&dir.db()), "10", "upgraded in place");

    set_schema(&dir.db(), "11");
    assert!(matches!(
        allowing(&dir.db(), 100),
        Err(StoreError::Schema(v)) if v == "11"
    ));
    // A value no build wrote is damage, not a newer build's store.
    for damaged in ["", "0", "two"] {
        set_schema(&dir.db(), damaged);
        assert!(
            matches!(allowing(&dir.db(), 100), Err(StoreError::BadMeta(_))),
            "{damaged:?}"
        );
    }
}

/// A handle that opened before another build changed the schema can't write
/// over it.
#[test]
fn a_handle_opened_before_an_upgrade_refuses_to_write() {
    let dir = Scratch::new("schema-race");
    let mut store = allowing(&dir.db(), 100).unwrap();
    store.execute(&register("w/a")).unwrap();
    set_schema(&dir.db(), "11");
    assert!(matches!(
        store.execute(&claim("x", "w/a", 0)),
        Err(StoreError::Schema(v)) if v == "11"
    ));
    assert!(matches!(store.coordinator(), Err(StoreError::Schema(_))));
    assert!(matches!(store.rebuild(), Err(StoreError::Schema(_))));
    assert!(matches!(store.replay(), Err(StoreError::Schema(_))));
    assert!(matches!(store.journal(), Err(StoreError::Schema(_))));
}

/// Leases may name a branch since schema "5": a "4" store, as a build
/// before branches left it, upgrades in place, copied first. Its leases
/// name no branch, so they keep holding on every branch, and its chain
/// goes on. A build that refuses upgrades leaves it alone, and an older
/// build meets a newer store as one past its own schema (the refusal
/// `a_handle_opened_before_an_upgrade_refuses_to_write` and the ledger's
/// `a_store_past_this_builds_schema_is_refused_as_newer` show).
#[test]
fn a_schema_4_store_upgrades_to_5_and_its_leases_hold_on_every_branch() {
    let dir = Scratch::new("schema-5");
    let mut store = allowing(&dir.db(), 100).unwrap();
    store.execute(&claim("x", "src/lib.rs", 0)).unwrap();
    let before = store.coordinator().unwrap();
    drop(store);
    set_schema(&dir.db(), "4");
    match Store::open_with(&dir.db(), 100, Upgrade::Refuse) {
        Err(StoreError::UpgradeRefused { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("4+msg5", "10+msg5"));
        }
        Err(other) => panic!("refused for another reason: {other}"),
        Ok(_) => panic!("a refusing build upgraded the store"),
    }
    assert_eq!(schema_of(&dir.db()), "4");
    assert!(copies_of(&dir.db()).is_empty());

    let mut store = allowing(&dir.db(), 100).unwrap();
    assert_eq!(schema_of(&dir.db()), "10");
    assert_eq!(
        copies_of(&dir.db()),
        ["coord.sqlite.pre-4+msg5-to-10+msg5.sqlite"]
    );
    assert_eq!(store.coordinator().unwrap(), before);
    store.verify_log().expect("the chain goes on");
    // The old lease holds on every branch: a claim on a branch is refused.
    let branched = Command::Claim {
        owner: "y".into(),
        scope: Scope::new("src/lib.rs"),
        mode: mdkg_coord::Mode::Exclusive,
        now: 1,
        request: None,
        node: None,
        branch: Some("feature".into()),
    };
    assert!(matches!(
        store.execute(&branched).unwrap(),
        Outcome::Refused {
            error: Error::Held(_)
        }
    ));
}

/// Leases may be held by a session since schema "6": a "5" store, as a
/// build before sessions left it, upgrades in place, copied first. Its
/// leases keep their TTL, its chain goes on, and a lease held for a
/// session after the upgrade keeps its holder and its unbounded deadline
/// across a reopen (the state a "5" build would have saved without them).
#[test]
fn a_schema_5_store_upgrades_to_6_and_a_session_lease_survives_a_reopen() {
    let dir = Scratch::new("schema-6");
    let mut store = allowing(&dir.db(), 100).unwrap();
    store.execute(&claim("x", "src/lib.rs", 0)).unwrap();
    let before = store.coordinator().unwrap();
    drop(store);
    set_schema(&dir.db(), "5");
    match Store::open_with(&dir.db(), 100, Upgrade::Refuse) {
        Err(StoreError::UpgradeRefused { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("5+msg5", "10+msg5"));
        }
        Err(other) => panic!("refused for another reason: {other}"),
        Ok(_) => panic!("a refusing build upgraded the store"),
    }
    assert_eq!(schema_of(&dir.db()), "5");
    assert!(copies_of(&dir.db()).is_empty());

    let mut store = allowing(&dir.db(), 100).unwrap();
    assert_eq!(schema_of(&dir.db()), "10");
    assert_eq!(
        copies_of(&dir.db()),
        ["coord.sqlite.pre-5+msg5-to-10+msg5.sqlite"]
    );
    assert_eq!(store.coordinator().unwrap(), before);
    store.verify_log().expect("the chain goes on");
    let ttl_lease = before.leases().next().expect("lease").clone();
    assert_eq!(ttl_lease.session, None);
    assert_eq!(ttl_lease.deadline, 100);

    // Held for a session: no TTL, and the holder is saved with the state.
    let Outcome::Lease { lease } = store.execute(&claim("x", "src/main.rs", 10)).unwrap() else {
        panic!("claimed");
    };
    let held = store
        .execute(&Command::Hold {
            owner: "x".into(),
            lease: lease.clone(),
            session: "s-1".into(),
        })
        .unwrap();
    assert_eq!(held, Outcome::Done);
    drop(store);
    let mut store = allowing(&dir.db(), 100).unwrap();
    let state = store.coordinator().unwrap();
    let l = state.lease(&lease).expect("held lease");
    assert_eq!(l.session.as_deref(), Some("s-1"));
    assert_eq!(l.deadline, mdkg_coord::HELD_BY_SESSION);
    assert_eq!(l.granted, Some(10));
    // Expiry passes it by; renewing it changes nothing.
    let Outcome::Expired { leases } = store
        .execute(&Command::ExpireDue { now: 1_000_000 })
        .unwrap()
    else {
        panic!("expired");
    };
    assert_eq!(leases, vec![ttl_lease.id]);
    assert_eq!(
        store
            .execute(&Command::Heartbeat {
                owner: "x".into(),
                lease: lease.clone(),
                now: 1_000_000,
            })
            .unwrap(),
        Outcome::Deadline {
            deadline: mdkg_coord::HELD_BY_SESSION
        }
    );
    // Another session can't take it over.
    assert!(matches!(
        store
            .execute(&Command::Hold {
                owner: "x".into(),
                lease,
                session: "s-2".into(),
            })
            .unwrap(),
        Outcome::Refused {
            error: Error::HeldBySession(_)
        }
    ));
    store.verify().expect("the journal replays to the state");
}

/// A round can be withdrawn since schema "7": a "6" store, as a build
/// before withdrawals left it, upgrades in place, copied first, and a build
/// that refuses upgrades leaves it alone. Its review rounds read as they
/// were written: a round a "6" build opened carries no `routing` mark (so
/// only a coordinator's checked repair can withdraw it), and its chain goes
/// on. The fence is the version itself: a "6" build meets the upgraded
/// store as one past its own schema, which it refuses before any read or
/// write (as `a_handle_opened_before_an_upgrade_refuses_to_write` shows for
/// a handle open across the upgrade).
#[test]
fn a_schema_6_store_upgrades_to_7_and_keeps_its_rounds_unmarked() {
    let dir = Scratch::new("schema-7");
    let mut store = allowing(&dir.db(), 100).unwrap();
    store.execute(&claim("x", "src/lib.rs", 0)).unwrap();
    let before = store.coordinator().unwrap();
    drop(store);
    // A round as a "6" build opened it: requested, its request's sole
    // recipient a mailbox, no routing mark.
    let data = serde_json::json!({
        "node": "task-r", "opened": {"by": "worker", "at": 1},
        "range": {"base": "a".repeat(40), "sha": "b".repeat(40)},
        "reviewers": ["host"], "completed": [], "request": "rr-old",
        "tasks": [], "anchored": "main", "graph": false,
    });
    rusqlite::Connection::open(dir.db())
        .unwrap()
        .execute(
            "INSERT INTO entries (node_uuid, entry_id, kind, state, severity, slot, blocking,
                                  title, text, data, opened_ms, updated_ms)
             VALUES ('u-1', 'V1', 'review', 'requested', NULL, NULL, 0, 'review', NULL, ?1, 1, 1)",
            [data.to_string()],
        )
        .unwrap();
    set_schema(&dir.db(), "6");
    match Store::open_with(&dir.db(), 100, Upgrade::Refuse) {
        Err(StoreError::UpgradeRefused { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("6+msg5", "10+msg5"));
        }
        Err(other) => panic!("refused for another reason: {other}"),
        Ok(_) => panic!("a refusing build upgraded the store"),
    }
    assert_eq!(schema_of(&dir.db()), "6");
    assert!(copies_of(&dir.db()).is_empty());

    let store = allowing(&dir.db(), 100).unwrap();
    assert_eq!(schema_of(&dir.db()), "10");
    assert_eq!(
        copies_of(&dir.db()),
        ["coord.sqlite.pre-6+msg5-to-10+msg5.sqlite"]
    );
    assert_eq!(store.coordinator().unwrap(), before);
    store.verify_log().expect("the chain goes on");
    let round = store.entry("u-1", "V1").unwrap().expect("the round");
    assert_eq!(round.state, "requested");
    assert_eq!(round.data, *data.as_object().unwrap(), "read as written");
    assert!(
        !round.data.contains_key("routing"),
        "a pre-7 round is unmarked"
    );
    drop(store);
    // A "6" build reads the schema first and refuses any other version.
    set_schema(&dir.db(), "11");
    assert!(matches!(
        allowing(&dir.db(), 100),
        Err(StoreError::Schema(v)) if v == "11"
    ));
}

fn has_table(db: &std::path::Path, table: &str) -> bool {
    rusqlite::Connection::open(db)
        .expect("store")
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")
        .expect("query")
        .exists([table])
        .expect("tables")
}

/// A named watch's lease, its attempts and failure parking need schema "8".
/// A "7" store, as a build before them left it, upgrades in place on the
/// allowed path, copied first, gaining the four tables; a build that
/// refuses upgrades leaves it alone. The fence is the version itself: a "7"
/// build meets the upgraded store as one past its own schema and refuses it
/// before any read or write, as this build refuses a "9" store, so no build
/// waits without the lease beside one that holds it, or delivers parked
/// mail again.
#[test]
fn a_schema_7_store_upgrades_to_8_with_the_watch_tables_and_older_builds_refuse_it() {
    const TABLES: [&str; 4] = [
        "watch_leases",
        "watch_attempts",
        "msg_failures",
        "msg_parked",
    ];
    let dir = Scratch::new("schema-8");
    let mut store = allowing(&dir.db(), 100).unwrap();
    store.execute(&claim("x", "src/lib.rs", 0)).unwrap();
    let before = store.coordinator().unwrap();
    drop(store);
    // The store as a "7" build left it: no watch tables.
    {
        let raw = rusqlite::Connection::open(dir.db()).unwrap();
        for table in TABLES {
            raw.execute_batch(&format!("DROP TABLE {table}")).unwrap();
        }
    }
    set_schema(&dir.db(), "7");
    match Store::open_with(&dir.db(), 100, Upgrade::Refuse) {
        Err(StoreError::UpgradeRefused { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("7+msg5", "10+msg5"));
        }
        Err(other) => panic!("refused for another reason: {other}"),
        Ok(_) => panic!("a refusing build upgraded the store"),
    }
    assert_eq!(schema_of(&dir.db()), "7");
    assert!(TABLES.iter().all(|t| !has_table(&dir.db(), t)));
    assert!(copies_of(&dir.db()).is_empty());

    let store = allowing(&dir.db(), 100).unwrap();
    assert_eq!(schema_of(&dir.db()), "10");
    assert_eq!(
        copies_of(&dir.db()),
        ["coord.sqlite.pre-7+msg5-to-10+msg5.sqlite"]
    );
    assert!(TABLES.iter().all(|t| has_table(&dir.db(), t)));
    assert_eq!(store.coordinator().unwrap(), before);
    store.verify_log().expect("the chain goes on");
    drop(store);
    // A build past this one's schema is refused the same way an older
    // build refuses "9".
    let newer = Scratch::new("schema-10");
    drop(allowing(&newer.db(), 100).unwrap());
    set_schema(&newer.db(), "11");
    assert!(matches!(
        allowing(&newer.db(), 100),
        Err(StoreError::Schema(v)) if v == "11"
    ));
}

/// Schema "8" -> "10" upgrade: an existing Schema "8" store (with sessions, turns,
/// leases, and queued items with deadlines) upgrades forward-only and
/// additively to Schema "10", creating `coord.sqlite.pre-8+msg5-to-10+msg5.sqlite`,
/// adding `session_boot_dispositions` and the partial earliest-due indexes with
/// zero data loss, is idempotent on reopen, refuses older/newer mismatches, and
/// restores cleanly back to Schema "8" via `mdkg_coord_sqlite::restore`.
#[test]
fn a_schema_8_store_upgrades_to_10_additively_with_backup_restore_and_idempotency() {
    use mdkg_coord_sqlite::queue::{DueFilter, DueState, EnqueueSpec};
    use mdkg_coord_sqlite::session::OpenSpec;

    let has_index = |db: &std::path::Path, index: &str| -> bool {
        rusqlite::Connection::open(db)
            .expect("store")
            .prepare("SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1")
            .expect("query")
            .exists([index])
            .expect("indexes")
    };

    let dir = Scratch::new("schema-9-upgrade");
    let mut store = allowing(&dir.db(), 100).unwrap();
    store.execute(&claim("x", "src/lib.rs", 0)).unwrap();
    let boot = store.session_boot("svc", "boot-8", Some(42), 10).unwrap();
    let opened = store
        .session_open(
            "svc",
            boot.incarnation.incarnation,
            &OpenSpec {
                key: "open-s8".into(),
                kind: "worker".into(),
                ..OpenSpec::default()
            },
            11,
            || "ses-8".into(),
        )
        .unwrap();
    let queued = store
        .queue_enqueue(
            "svc",
            boot.incarnation.incarnation,
            &EnqueueSpec {
                key: "resume:ses-8:1".into(),
                kind: "interrupted".into(),
                class: "resume".into(),
                priority: 1,
                subject: opened.session.session_id.clone(),
                handler: "turn-resume".into(),
                agent: Some("lane-a".into()),
                deadline_ms: Some(500),
            },
            12,
            || "qi-8".into(),
        )
        .unwrap();
    let before = store.coordinator().unwrap();
    drop(store);

    // Simulate a genuine Schema "8" store before Schema "9" tables/indexes existed.
    {
        let raw = rusqlite::Connection::open(dir.db()).unwrap();
        raw.execute_batch(
            "DROP TABLE IF EXISTS session_abandonments;
             DROP TABLE IF EXISTS session_boot_dispositions;
             DROP INDEX IF EXISTS queue_items_due;
             DROP INDEX IF EXISTS queue_items_due_all;",
        )
        .unwrap();
    }
    set_schema(&dir.db(), "8");

    // Refusing opener leaves Schema "8" untouched with no backup or DDL.
    match Store::open_with(&dir.db(), 100, Upgrade::Refuse) {
        Err(StoreError::UpgradeRefused { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("8+msg5", "10+msg5"));
        }
        other => panic!("expected UpgradeRefused, got {other:?}"),
    }
    assert_eq!(schema_of(&dir.db()), "8");
    assert!(!has_table(&dir.db(), "session_boot_dispositions"));
    assert!(!has_index(&dir.db(), "queue_items_due"));
    assert!(!has_index(&dir.db(), "queue_items_due_all"));
    assert!(copies_of(&dir.db()).is_empty());

    // The upgrade backs up first, preserves data and adds schema 9 and 10 objects.
    let store = allowing(&dir.db(), 100).unwrap();
    assert_eq!(schema_of(&dir.db()), "10");
    assert_eq!(
        copies_of(&dir.db()),
        ["coord.sqlite.pre-8+msg5-to-10+msg5.sqlite"]
    );
    assert!(has_table(&dir.db(), "session_boot_dispositions"));
    assert!(has_index(&dir.db(), "queue_items_due"));
    assert!(has_index(&dir.db(), "queue_items_due_all"));
    assert_eq!(store.coordinator().unwrap(), before);
    store
        .verify_log()
        .expect("chain intact after 8 -> 9 upgrade");
    let (sess, _) = store.session_show("ses-8").unwrap().expect("session kept");
    assert_eq!(sess.session_id, "ses-8");
    let due = store
        .queue_earliest_due(
            &DueFilter {
                handlers: vec!["turn-resume".into()],
                due: DueState::Future,
                ..DueFilter::default()
            },
            100,
        )
        .unwrap()
        .expect("migrated queue item queryable via indexed due lookup");
    assert_eq!(due.deadline_ms, 500);
    assert_eq!(due.item.item_id, queued.item.item_id);
    drop(store);

    // Idempotency: reopening an already-upgraded Schema "10" store creates no second backup.
    let reopened = allowing(&dir.db(), 100).unwrap();
    assert!(reopened.backup().is_none());
    assert_eq!(
        copies_of(&dir.db()),
        ["coord.sqlite.pre-8+msg5-to-10+msg5.sqlite"]
    );
    drop(reopened);

    // Restore from pre-8-to-10 backup cleanly reverts to Schema "8" without losing data.
    let backup = dir
        .db()
        .with_file_name("coord.sqlite.pre-8+msg5-to-10+msg5.sqlite");
    let restored = mdkg_coord_sqlite::restore(&dir.db(), &backup).expect("restore to 8");
    assert_eq!(restored.replaced, "10+msg5");
    assert_eq!(restored.restored, "8+msg5");
    assert_eq!(schema_of(&dir.db()), "8");
    assert!(!has_table(&dir.db(), "session_boot_dispositions"));

    // Re-upgrading after restore succeeds cleanly and retains original queue + session rows.
    let reupgraded = allowing(&dir.db(), 100).unwrap();
    assert_eq!(schema_of(&dir.db()), "10");
    assert!(reupgraded.session_show("ses-8").unwrap().is_some());
    assert!(reupgraded.queue_show("qi-8", 100).unwrap().is_some());
    reupgraded
        .verify_log()
        .expect("chain intact after restore + reupgrade");
    drop(reupgraded);

    // Newer-schema refusal (downgrade guard): Schema "11" is refused cleanly.
    set_schema(&dir.db(), "11");
    assert!(matches!(
        allowing(&dir.db(), 100),
        Err(StoreError::Schema(v)) if v == "11"
    ));
}

fn meta_of(db: &std::path::Path, key: &str) -> Option<String> {
    use rusqlite::OptionalExtension;
    rusqlite::Connection::open(db)
        .expect("store")
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
        .expect("meta")
}

/// A store left at schema "1" with one registered worktree and a claim.
fn schema_1_store(dir: &Scratch) -> mdkg_coord::Coordinator {
    let mut store = allowing(&dir.db(), 100).expect("store");
    store.execute(&register("w/a")).expect("register");
    store.execute(&claim("x", "w/a", 0)).expect("claim");
    let state = store.coordinator().expect("state");
    drop(store);
    set_schema(&dir.db(), "1");
    state
}

/// Upgrade safety: an upgrade first copies the store beside it, synced, and
/// a copy that fails stops the upgrade.
#[test]
fn an_upgrade_copies_the_store_first_or_not_at_all() {
    let dir = Scratch::new("backup");
    let before = schema_1_store(&dir);
    let copy = dir
        .db()
        .with_file_name("coord.sqlite.pre-1+msg5-to-10+msg5.sqlite");

    // The copy can't be written (its folder takes no new files, while a
    // held connection keeps the WAL the store itself writes to): nothing
    // is upgraded.
    {
        use std::os::unix::fs::PermissionsExt;
        let folder = dir.db().parent().unwrap().to_path_buf();
        let held = rusqlite::Connection::open(dir.db()).unwrap();
        let _: String = held
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                r.get(0)
            })
            .unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let opened = allowing(&dir.db(), 100);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        drop(held);
        assert!(matches!(opened, Err(StoreError::Backup(_))), "{opened:?}");
    }
    assert_eq!(schema_of(&dir.db()), "1", "not upgraded");
    assert!(!copy.exists());

    let store = allowing(&dir.db(), 100).unwrap();
    assert_eq!(store.backup(), Some(copy.as_path()));
    assert_eq!(store.coordinator().unwrap(), before);
    drop(store);
    assert_eq!(schema_of(&dir.db()), "10");
    assert_eq!(schema_of(&copy), "1", "the copy is the store as it was");
    assert_eq!(
        meta_of(&copy, "backup_of").as_deref(),
        Some(std::fs::canonicalize(dir.db()).unwrap().to_str().unwrap())
    );
    // Opening again upgrades nothing and copies nothing.
    let store = allowing(&dir.db(), 100).unwrap();
    assert_eq!(store.backup(), None);
    drop(store);
    let listed = mdkg_coord_sqlite::backups(&dir.db()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, copy);
    assert_eq!(listed[0].schema.as_deref(), Some("1"));
}

/// Upgrade safety: a restore lands the copy whole, over a WAL a crashed
/// process left behind, after copying the store as it was; it refuses
/// while anything has the store open, and refuses copies of other stores,
/// copies a newer build wrote, and files that aren't copies.
#[test]
fn a_restore_lands_whole_and_refuses_what_it_cant_trust() {
    let dir = Scratch::new("restore");
    let before = schema_1_store(&dir);
    let mut store = allowing(&dir.db(), 100).unwrap();
    let copy = store.backup().unwrap().to_path_buf();
    store.execute(&register("w/b")).unwrap();
    drop(store);

    // Something has the store open: refused, nothing changed.
    let held = allowing(&dir.db(), 100).unwrap();
    let refused = mdkg_coord_sqlite::restore(&dir.db(), &copy);
    assert!(
        matches!(&refused, Err(StoreError::Restore(m)) if m.contains("open")),
        "{refused:?}"
    );
    drop(held);
    assert_eq!(schema_of(&dir.db()), "10");

    // A WAL left behind with a write in it, and nothing holding it.
    let db = dir.db();
    let wal = db.with_extension("sqlite-wal");
    let shm = db.with_extension("sqlite-shm");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('wal-marker', '1')",
            [],
        )
        .unwrap();
        for (from, to) in [(&db, "db"), (&wal, "wal"), (&shm, "shm")] {
            std::fs::copy(from, dir.0.join(to)).unwrap();
        }
    }
    for (to, from) in [(&db, "db"), (&wal, "wal"), (&shm, "shm")] {
        std::fs::copy(dir.0.join(from), to).unwrap();
    }
    assert!(wal.exists() && std::fs::metadata(&wal).unwrap().len() > 0);

    let restored = mdkg_coord_sqlite::restore(&dir.db(), &copy).unwrap();
    assert_eq!(
        (restored.replaced.as_str(), restored.restored.as_str()),
        ("10+msg5", "1+msg5")
    );
    assert!(!wal.exists(), "no WAL left behind");
    assert_eq!(schema_of(&dir.db()), "1");
    assert_eq!(meta_of(&dir.db(), "backup_of"), None);
    assert_eq!(meta_of(&dir.db(), "wal-marker"), None, "the copy, whole");
    assert_eq!(
        meta_of(&restored.previous, "wal-marker").as_deref(),
        Some("1"),
        "the store as it was, its WAL included, is kept"
    );
    // It opens (and upgrades again, copying first) to the copied state.
    let store = allowing(&dir.db(), 100).unwrap();
    assert!(store.backup().is_some());
    assert_eq!(store.coordinator().unwrap(), before);
    store.verify().unwrap();
    drop(store);

    // A copy a newer build wrote.
    let newer = dir.db().with_file_name("coord.sqlite.pre-11-to-12.sqlite");
    std::fs::copy(&copy, &newer).unwrap();
    set_schema(&newer, "11");
    let refused = mdkg_coord_sqlite::restore(&dir.db(), &newer);
    assert!(
        matches!(&refused, Err(StoreError::Restore(m)) if m.contains("newer build")),
        "{refused:?}"
    );
    // A copy of another repository's store.
    let other = Scratch::new("restore-other");
    drop(allowing(&other.db(), 100).unwrap());
    let refused = mdkg_coord_sqlite::restore(&other.db(), &copy);
    assert!(
        matches!(&refused, Err(StoreError::Restore(m)) if m.contains("not of this")),
        "{refused:?}"
    );
    // A store that isn't a copy.
    let refused = mdkg_coord_sqlite::restore(&dir.db(), &other.db());
    assert!(
        matches!(&refused, Err(StoreError::Restore(m)) if m.contains("isn't a copy")),
        "{refused:?}"
    );
    assert_eq!(schema_of(&dir.db()), "10", "none of them changed the store");
}

fn copies_of(db: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(db.parent().expect("dir"))
        .expect("read dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".pre-"))
        // A copy's proof of its final barrier sits beside it.
        .filter(|n| !n.ends_with(".synced"))
        .collect();
    names.sort();
    names
}

/// Mail-only upgrades copy first too; an upgrade that fails after the copy
/// leaves none behind; copies read without a WAL.
#[test]
fn every_upgrade_copies_and_a_failed_one_leaves_nothing() {
    // Mail tables at "2".
    let dir = Scratch::new("mail-up");
    drop(allowing(&dir.db(), 100).unwrap());
    rusqlite::Connection::open(dir.db())
        .unwrap()
        .execute("UPDATE meta SET value = '2' WHERE key = 'msg_schema'", [])
        .unwrap();
    let store = allowing(&dir.db(), 100).unwrap();
    assert!(
        store
            .backup()
            .is_some_and(|b| b.ends_with("coord.sqlite.pre-10+msg2-to-10+msg5.sqlite")),
        "{:?}",
        store.backup()
    );
    drop(store);
    // No mail tables at all (a lease-guard build's store).
    let dir = Scratch::new("mail-new");
    drop(allowing(&dir.db(), 100).unwrap());
    {
        let conn = rusqlite::Connection::open(dir.db()).unwrap();
        // Remove mail tables only; schema 4's flow tables also use msg_
        // names and must remain present for a mail-only upgrade fixture.
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name IN \
                ('msg_rooms','msg_members','msg_messages','msg_bodies','msg_deliveries','msg_decisions')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for t in tables {
            conn.execute_batch(&format!("DROP TABLE {t}")).unwrap();
        }
        conn.execute("DELETE FROM meta WHERE key = 'msg_schema'", [])
            .unwrap();
    }
    let store = allowing(&dir.db(), 100).unwrap();
    assert!(
        store
            .backup()
            .is_some_and(|b| b.ends_with("coord.sqlite.pre-10-to-10+msg5.sqlite")),
        "{:?}",
        store.backup()
    );
    drop(store);
    // Listing reads a copy without leaving a WAL beside it.
    let listed = mdkg_coord_sqlite::backups(&dir.db()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].schema.as_deref(), Some("10"));
    assert_eq!(
        copies_of(&dir.db()),
        vec!["coord.sqlite.pre-10-to-10+msg5.sqlite"]
    );

    // The upgrade fails after the copy (a damaged ttl): nothing is left,
    // however often it's tried.
    let dir = Scratch::new("failed-up");
    schema_1_store(&dir);
    rusqlite::Connection::open(dir.db())
        .unwrap()
        .execute("UPDATE meta SET value = 'bogus' WHERE key = 'ttl'", [])
        .unwrap();
    for _ in 0..3 {
        assert!(matches!(
            allowing(&dir.db(), 100),
            Err(StoreError::BadMeta(_))
        ));
    }
    assert_eq!(copies_of(&dir.db()), Vec::<String>::new());
    assert_eq!(schema_of(&dir.db()), "1");
}

/// A moved repository's copies still restore (the store's own id matches),
/// a damaged copy is refused, and a restore leaves no rollback journal
/// behind.
#[test]
fn a_moved_store_restores_its_copies_and_damage_is_refused() {
    let dir = Scratch::new("moved");
    schema_1_store(&dir);
    // Every store in the field predates ids: the upgrading open mints one
    // before copying, so the copy carries it.
    rusqlite::Connection::open(dir.db())
        .unwrap()
        .execute("DELETE FROM meta WHERE key = 'store_id'", [])
        .unwrap();
    let store = allowing(&dir.db(), 100).unwrap();
    let copy = store.backup().unwrap().to_path_buf();
    drop(store);
    let id = meta_of(&dir.db(), "store_id");
    assert!(id.is_some());
    assert_eq!(meta_of(&copy, "store_id"), id, "the copy carries the id");
    // A copy written as 1e2b400 wrote them, in WAL mode: restoring it must
    // leave no journal either.
    rusqlite::Connection::open(&copy)
        .unwrap()
        .pragma_update(None, "journal_mode", "WAL")
        .unwrap();
    // The repository moves: the store and its copy, as `cp -a` would.
    let moved = Scratch::new("moved-to");
    std::fs::create_dir_all(moved.db().parent().unwrap()).unwrap();
    std::fs::copy(dir.db(), moved.db()).unwrap();
    let moved_copy = moved.db().with_file_name(copy.file_name().unwrap());
    std::fs::copy(&copy, &moved_copy).unwrap();
    // Listed as its own, and restored.
    let listed = mdkg_coord_sqlite::backups(&moved.db()).unwrap();
    assert!(listed.iter().any(|b| b.path == moved_copy
        && mdkg_coord_sqlite::copy_of(
            &moved.db(),
            &b.path,
            b.backup_of.as_deref(),
            b.store_id.as_deref()
        )));
    // Another clone's copy, by its own path, is refused though the ids
    // match: only a copy beside the store goes by id.
    let refused = mdkg_coord_sqlite::restore(&moved.db(), &copy);
    assert!(
        matches!(&refused, Err(StoreError::Restore(m)) if m.contains("not of this")),
        "{refused:?}"
    );
    let restored = mdkg_coord_sqlite::restore(&moved.db(), &moved_copy).unwrap();
    assert_eq!(restored.restored, "1+msg5");
    let journal = moved.db().with_file_name("coord.sqlite-journal");
    assert!(!journal.exists(), "no journal left behind");

    // Without ids on both sides, a moved copy doesn't match.
    for db in [&moved.db(), &moved_copy] {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute("DELETE FROM meta WHERE key = 'store_id'", [])
            .unwrap();
    }
    let refused = mdkg_coord_sqlite::restore(&moved.db(), &moved_copy);
    assert!(
        matches!(&refused, Err(StoreError::Restore(m)) if m.contains("not of this")),
        "{refused:?}"
    );

    // A damaged copy.
    let damaged = moved.db().with_file_name("coord.sqlite.pre-x-to-y.sqlite");
    std::fs::write(&damaged, b"not a database at all, just bytes").unwrap();
    let refused = mdkg_coord_sqlite::restore(&moved.db(), &damaged);
    assert!(
        matches!(&refused, Err(StoreError::Restore(m)) if m.contains("can't be read") || m.contains("damaged")),
        "{refused:?}"
    );
}

/// Whether a process upgrades an existing store is the store's marker's
/// call, never where the binary is. This test binary sits in a Cargo build
/// folder and is standalone all the same: it upgrades an unmarked store,
/// and refuses one whose machine-local config marks it managed, changing
/// and copying nothing, while it still creates new stores; an explicit
/// allow upgrades either.
#[test]
fn a_managed_store_refuses_a_standalone_upgrade() {
    assert_eq!(Upgrade::for_this_process(), Upgrade::Standalone);
    let managed = |dir: &Scratch| {
        std::fs::write(
            dir.db().with_file_name("config.local.json"),
            r#"{"coordination": {"store": {"managed": true}}}"#,
        )
        .unwrap();
    };

    // A new store is no upgrade, managed or not.
    let fresh = Scratch::new("guard-new");
    std::fs::create_dir_all(fresh.db().parent().unwrap()).unwrap();
    managed(&fresh);
    drop(Store::open(&fresh.db(), 100).expect("a new store"));
    assert_eq!(schema_of(&fresh.db()), "10");

    let dir = Scratch::new("guard");
    let before = schema_1_store(&dir);
    managed(&dir);
    for _ in 0..2 {
        match Store::open(&dir.db(), 100) {
            Err(StoreError::UpgradeManaged { from, to }) => {
                assert_eq!((from.as_str(), to.as_str()), ("1+msg5", "10+msg5"));
            }
            other => panic!("not refused: {other:?}"),
        }
    }
    assert_eq!(schema_of(&dir.db()), "1", "not upgraded");
    assert_eq!(copies_of(&dir.db()), Vec::<String>::new(), "nothing copied");

    // Mail-only upgrades are upgrades too.
    let mail = Scratch::new("guard-mail");
    drop(Store::open(&mail.db(), 100).unwrap());
    rusqlite::Connection::open(mail.db())
        .unwrap()
        .execute("UPDATE meta SET value = '2' WHERE key = 'msg_schema'", [])
        .unwrap();
    managed(&mail);
    assert!(matches!(
        Store::open(&mail.db(), 100),
        Err(StoreError::UpgradeManaged { .. })
    ));
    assert!(matches!(
        Store::open_with(&mail.db(), 100, Upgrade::Refuse),
        Err(StoreError::UpgradeRefused { .. })
    ));
    assert_eq!(meta_of(&mail.db(), "msg_schema").as_deref(), Some("2"));

    // Allowed, it upgrades as before.
    let store = allowing(&dir.db(), 100).unwrap();
    assert!(store.backup().is_some());
    assert_eq!(store.coordinator().unwrap(), before);
    drop(store);
    // At this build's schema there's nothing to refuse.
    drop(Store::open(&dir.db(), 100).expect("current schema opens"));

    // Unmarked, the same standalone process upgrades it, copying first.
    let open = Scratch::new("guard-open");
    let before = schema_1_store(&open);
    let store = Store::open(&open.db(), 100).expect("upgraded");
    assert!(store.backup().is_some());
    assert_eq!(store.coordinator().unwrap(), before);
    drop(store);
    assert_eq!(schema_of(&open.db()), "10");
}

/// A refusal doesn't checkpoint a WAL that a crashed writer left: the store
/// file and its WAL stay as they were.
#[test]
fn a_refusal_leaves_a_crashed_writers_wal_alone() {
    let dir = Scratch::new("guard-wal");
    schema_1_store(&dir);
    set_schema(&dir.db(), "2");
    // A writer moves it back to "1" in its WAL and "crashes": the files
    // are copied while it still has them open, so nothing checkpointed.
    let crashed = Scratch::new("guard-wal-copy");
    std::fs::create_dir_all(crashed.db().parent().unwrap()).unwrap();
    {
        let writer = rusqlite::Connection::open(dir.db()).unwrap();
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        writer
            .execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
            .unwrap();
        let wal = |p: &std::path::Path| p.with_file_name("coord.sqlite-wal");
        std::fs::copy(dir.db(), crashed.db()).unwrap();
        std::fs::copy(wal(&dir.db()), wal(&crashed.db())).unwrap();
    }
    let wal = crashed.db().with_file_name("coord.sqlite-wal");
    let (db_before, wal_before) = (
        std::fs::read(crashed.db()).unwrap(),
        std::fs::read(&wal).unwrap(),
    );
    assert!(!wal_before.is_empty());
    match Store::open_with(&crashed.db(), 100, Upgrade::Refuse) {
        Err(StoreError::UpgradeRefused { from, .. }) => assert_eq!(from, "1+msg5"),
        other => panic!("not refused: {other:?}"),
    }
    assert_eq!(
        std::fs::read(crashed.db()).unwrap(),
        db_before,
        "store file"
    );
    assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "its WAL");
}

/// A refusal writes nothing at all, not even a store id or the journal
/// mode; the store's file is byte for byte the same.
#[test]
fn a_refused_upgrade_leaves_the_file_unchanged() {
    let dir = Scratch::new("guard-bytes");
    schema_1_store(&dir);
    {
        let conn = rusqlite::Connection::open(dir.db()).unwrap();
        conn.execute("DELETE FROM meta WHERE key = 'store_id'", [])
            .unwrap();
        // As a restore leaves it.
        let mode: String = conn
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
    let before = std::fs::read(dir.db()).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            Store::open_with(&dir.db(), 100, Upgrade::Refuse),
            Err(StoreError::UpgradeRefused { .. })
        ));
    }
    assert_eq!(std::fs::read(dir.db()).unwrap(), before, "unchanged");
    assert_eq!(meta_of(&dir.db(), "store_id"), None);
    assert_eq!(copies_of(&dir.db()), Vec::<String>::new());
}

#[test]
fn a_chained_command_is_recorded_with_the_first_or_neither_is() {
    let dir = Scratch::new("chained");
    let mut store = Store::open(&dir.db(), 1_000).expect("open");
    store.execute(&register("w/a")).expect("register");
    store.execute(&register("w/b")).expect("register");
    let before = store.journal().expect("journal").len();

    // Both recorded: a claim, then a second claim built from its outcome.
    let chained = store
        .execute_then(&claim("x", "w/a", 1), |_, outcome| {
            matches!(outcome, Outcome::Lease { .. }).then(|| claim("x", "w/b", 1))
        })
        .expect("chained");
    assert!(chained.recorded);
    assert_eq!(store.journal().expect("journal").len(), before + 2);

    // The second refused (y releases a lease it doesn't own): the first
    // is rolled back with it, and nothing is journaled.
    let lease = match chained.first {
        Outcome::Lease { lease } => lease,
        other => panic!("{other:?}"),
    };
    let chained = store
        .execute_then(&register("w/c"), |_, _| {
            Some(Command::Release {
                owner: "y".into(),
                lease: lease.clone(),
                now: 2,
            })
        })
        .expect("chained");
    assert!(!chained.recorded);
    assert!(chained.second.as_ref().is_some_and(|o| o.error().is_some()));
    assert_eq!(store.journal().expect("journal").len(), before + 2);
    let state = store.coordinator().expect("state");
    assert!(
        state.leaf(&Scope::new("w/c")).is_none(),
        "w/c was rolled back"
    );

    // No second command: the first alone, as execute does.
    let chained = store
        .execute_then(&register("w/c"), |_, _| None)
        .expect("chained");
    assert!(chained.recorded && chained.second.is_none());
    assert_eq!(store.journal().expect("journal").len(), before + 3);
    store.verify().expect("the journal replays to the state");
}

/// A check before commit (`done`'s settle) sees the chain's writes and,
/// refusing, rolls every command back.
#[test]
fn a_refused_check_before_commit_rolls_the_chain_back() {
    let dir = Scratch::new("checked");
    let mut store = Store::open(&dir.db(), 1_000).expect("open");
    store.execute(&register("w/a")).expect("register");
    let before = store.journal().expect("journal").len();
    let mut saw = 0;
    let mut refuse = |tx: &rusqlite::Connection| -> Result<bool, mdkg_coord_sqlite::StoreError> {
        saw = tx.query_row("SELECT MAX(seq) FROM journal", [], |r| r.get::<_, i64>(0))?;
        Ok(false)
    };
    let chained = store
        .execute_then_checked(
            &claim("x", "w/a", 1),
            |_, outcome| matches!(outcome, Outcome::Lease { .. }).then(|| register("w/b")),
            Some(&mut refuse),
        )
        .expect("chained");
    assert!(!chained.recorded && !chained.checked);
    assert_eq!(saw as usize, before + 2, "the check saw both commands");
    assert_eq!(store.journal().expect("journal").len(), before);
    assert!(
        store
            .coordinator()
            .expect("state")
            .leaf(&Scope::new("w/b"))
            .is_none()
    );
    let mut pass =
        |_: &rusqlite::Connection| -> Result<bool, mdkg_coord_sqlite::StoreError> { Ok(true) };
    let chained = store
        .execute_then_checked(&register("w/b"), |_, _| None, Some(&mut pass))
        .expect("chained");
    assert!(chained.recorded && chained.checked);
    assert_eq!(store.journal().expect("journal").len(), before + 1);
    // A local completion refused by its check journals nothing.
    let mut refuse =
        |_: &rusqlite::Connection| -> Result<bool, mdkg_coord_sqlite::StoreError> { Ok(false) };
    let done = store
        .complete_local_checked(
            &Scope::new("w/b"),
            "g#w/b",
            "alice",
            "sha256:r",
            3,
            Some(&mut refuse),
        )
        .expect("complete");
    assert!(!done.recorded && !done.checked);
    assert_eq!(store.journal().expect("journal").len(), before + 1);
    store.verify().expect("the journal replays to the state");
}

/// Schema "9" structure validation requires `session_boot_dispositions`
/// with its exact v9 column/PK shape (and permits its absence on schema
/// "8").
#[test]
fn schema_9_validation_rejects_missing_or_incompatible_boot_dispositions_table() {
    let dir = Scratch::new("v9-missing-table");
    let snap_dir = Scratch::new("v9-missing-table-snap");
    drop(Store::open(&dir.db(), 1_000).expect("create v9 store"));
    let db_path = std::fs::canonicalize(dir.db()).expect("canonicalize store path");
    let snap_path = std::fs::canonicalize(&snap_dir.0)
        .expect("canonicalize snapshot dir")
        .join("snap.sqlite");
    mdkg_coord_sqlite::snapshot::allow_single_op_cli_capture();
    mdkg_coord_sqlite::snapshot::CliCapture::for_host()
        .unwrap()
        .capture(&db_path, &snap_path)
        .unwrap();
    mdkg_coord_sqlite::snapshot::verify(&snap_path).expect("valid current snapshot");

    // Drop `session_boot_dispositions` on the current store and snapshot.
    // writable open and snapshot verification must both reject it before DDL.
    for path in [dir.db(), snap_path.clone()] {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DROP TABLE session_boot_dispositions", [])
            .unwrap();
    }
    let err = Store::open(&dir.db(), 1_000).unwrap_err();
    assert!(
        matches!(&err, StoreError::BadMeta(m) if m.contains("session_boot_dispositions")),
        "expected missing session_boot_dispositions error, got {err:?}"
    );
    let snap_err = mdkg_coord_sqlite::snapshot::verify(&snap_path).unwrap_err();
    assert!(
        snap_err.to_string().contains("session_boot_dispositions"),
        "expected missing session_boot_dispositions snapshot error, got {snap_err}"
    );

    // Recreate `session_boot_dispositions` with an incompatible column/PK shape:
    // both writable open and snapshot verification must reject it.
    for path in [dir.db(), snap_path.clone()] {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "CREATE TABLE session_boot_dispositions (session_id TEXT, disposition TEXT)",
            [],
        )
        .unwrap();
    }
    let err = Store::open(&dir.db(), 1_000).unwrap_err();
    assert!(
        matches!(&err, StoreError::BadMeta(m) if m.contains("session_boot_dispositions")),
        "expected incompatible column error, got {err:?}"
    );
    let snap_err = mdkg_coord_sqlite::snapshot::verify(&snap_path).unwrap_err();
    assert!(
        snap_err.to_string().contains("session_boot_dispositions"),
        "expected incompatible snapshot error, got {snap_err}"
    );

    // On Schema "8", absence of `session_boot_dispositions` is permitted by
    // `check_coordinator_structure` and upgrades cleanly to Schema "10" on open.
    {
        let conn = rusqlite::Connection::open(dir.db()).unwrap();
        conn.execute("DROP TABLE session_boot_dispositions", [])
            .unwrap();
        conn.execute("UPDATE meta SET value = '8' WHERE key = 'schema'", [])
            .unwrap();
    }
    drop(Store::open(&dir.db(), 1_000).expect("schema 8 store upgrades to 10"));
    assert_eq!(schema_of(&dir.db()), "10");
}

/// `session_clear_boot_disposition` appends a log record when a row
/// is removed so `restore_if_head` refuses to overwrite a post-head clear.
#[test]
fn clear_boot_disposition_advances_log_head_and_fences_restore_if_head() {
    let dir = Scratch::new("v9-clear-head");
    let mut store = Store::open(&dir.db(), 1_000).expect("open");
    store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
    let sess = store
        .session_open(
            "svc",
            1,
            &mdkg_coord_sqlite::session::OpenSpec {
                key: "k1".into(),
                kind: "worker".into(),
                ..Default::default()
            },
            2,
            || "01a23f46-0000-7000-8000-000000000001".into(),
        )
        .unwrap()
        .session
        .session_id;
    let start = mdkg_coord_sqlite::session::TransitionSpec {
        session_id: sess.clone(),
        to: Some(mdkg_coord_sqlite::session::State::Starting),
        key: Some("l1".into()),
        ..Default::default()
    };
    store.session_transition("svc", 1, &start, 3).unwrap();
    store
        .session_boot_with_dispositions(
            "svc",
            "boot-a",
            Some(2),
            &[mdkg_coord_sqlite::session::BootDispositionSpec {
                session_id: sess.clone(),
                turn: 1,
                disposition: mdkg_coord_sqlite::session::BootDispositionKind::Hold,
                reason: Some("unproven_process".into()),
                deadline_ms: None,
            }],
            4,
        )
        .unwrap();
    let (_, expected_head) = store.log_head().unwrap();
    drop(store);

    // Take an mdkg backup copy while the disposition is pending.
    let copy = mdkg_coord_sqlite::snapshot(&dir.db(), "pre-clear").unwrap();

    // Clear the disposition: log head must advance, and a second no-op clear
    // must keep the log head unchanged.
    let mut store = Store::open(&dir.db(), 1_000).expect("reopen");
    assert!(
        store
            .session_clear_boot_disposition("svc", 2, &sess)
            .unwrap()
    );
    let (_, after_clear_head) = store.log_head().unwrap();
    assert_ne!(after_clear_head, expected_head);
    assert!(
        !store
            .session_clear_boot_disposition("svc", 2, &sess)
            .unwrap()
    );
    assert_eq!(store.log_head().unwrap().1, after_clear_head);
    drop(store);

    // `restore_if_head` with the pre-clear head MUST refuse to roll back the clear!
    let err = mdkg_coord_sqlite::restore_if_head(&dir.db(), &copy, &expected_head).unwrap_err();
    assert!(
        matches!(&err, StoreError::Restore(m) if m.contains("head moved")),
        "expected restore_if_head refusal after clear, got {err:?}"
    );
}

#[test]
fn execute_with_chain_persists_coordinator_snapshot_once_per_transaction() {
    let dir = Scratch::new("chain-single-snapshot");
    let mut store = allowing(&dir.db(), 100).expect("open store");
    let mut ids = std::collections::BTreeSet::new();
    for i in 0..5 {
        let Outcome::Lease { lease } = store
            .execute(&claim("a", &format!("src/f{i}.rs"), 10))
            .expect("claim")
        else {
            panic!("expected lease");
        };
        ids.insert(lease);
    }
    let conn = rusqlite::Connection::open(dir.db()).expect("sqlite");
    conn.execute_batch(
        "CREATE TABLE state_writes (n INTEGER NOT NULL);
         INSERT INTO state_writes VALUES (0);
         CREATE TRIGGER count_state_insert AFTER INSERT ON state
         BEGIN UPDATE state_writes SET n = n + 1; END;
         CREATE TRIGGER count_state_update AFTER UPDATE ON state
         BEGIN UPDATE state_writes SET n = n + 1; END;",
    )
    .expect("triggers");
    let journal_before: i64 = conn
        .query_row("SELECT count(*) FROM journal", [], |r| r.get(0))
        .expect("journal before");
    let log_before: i64 = conn
        .query_row("SELECT count(*) FROM log", [], |r| r.get(0))
        .expect("log before");

    let mut rest = ids.into_iter();
    let first = rest.next().expect("first lease");
    let chain = store
        .execute_with_chain(
            |_| {
                Ok(Command::Expire {
                    lease: first,
                    now: 500,
                })
            },
            |_, last| {
                if last.error().is_some() {
                    return None;
                }
                rest.next().map(|lease| Command::Expire { lease, now: 500 })
            },
            None,
        )
        .expect("expire chain");
    assert!(chain.recorded);
    assert_eq!(chain.outcomes.len(), 5);

    let state_writes: i64 = conn
        .query_row("SELECT n FROM state_writes", [], |r| r.get(0))
        .expect("state_writes");
    let journal_after: i64 = conn
        .query_row("SELECT count(*) FROM journal", [], |r| r.get(0))
        .expect("journal after");
    let log_after: i64 = conn
        .query_row("SELECT count(*) FROM log", [], |r| r.get(0))
        .expect("log after");
    assert_eq!(
        state_writes, 1,
        "coordinator snapshot must be persisted once per chain transaction, not once per lease"
    );
    assert_eq!(journal_after - journal_before, 5);
    assert_eq!(log_after - log_before, 5);
    store
        .verify()
        .expect("snapshot matches full journal replay");
}

#[test]
fn execute_with_optional_chain_none_rolls_back_without_writing() {
    let dir = Scratch::new("chain-optional-none");
    let mut store = allowing(&dir.db(), 100).expect("open store");
    store
        .execute(&claim("a", "src/x.rs", 10))
        .expect("seed claim");

    let conn = rusqlite::Connection::open(dir.db()).expect("sqlite");
    let journal_before: i64 = conn
        .query_row("SELECT count(*) FROM journal", [], |r| r.get(0))
        .expect("journal before");
    let log_before: i64 = conn
        .query_row("SELECT count(*) FROM log", [], |r| r.get(0))
        .expect("log before");
    let events_before: i64 = conn
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .expect("events before");

    let outcome = store
        .execute_with_optional_chain(|_| Ok(None), |_, _| unreachable!(), None)
        .expect("optional chain ok");
    assert!(outcome.is_none());

    let journal_after: i64 = conn
        .query_row("SELECT count(*) FROM journal", [], |r| r.get(0))
        .expect("journal after");
    let log_after: i64 = conn
        .query_row("SELECT count(*) FROM log", [], |r| r.get(0))
        .expect("log after");
    let events_after: i64 = conn
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .expect("events after");
    assert_eq!(journal_after, journal_before);
    assert_eq!(log_after, log_before);
    assert_eq!(events_after, events_before);
    store
        .verify()
        .expect("snapshot matches full journal replay");
}

#[test]
fn cold_schema8_wal_refusal_and_probes_create_no_sidecars() {
    let dir = Scratch::new("cold-s8-no-sidecars");
    let mut store = allowing(&dir.db(), 100).expect("seed store");
    store
        .execute(&claim("a", "src/x.rs", 10))
        .expect("seed claim");
    drop(store);

    // Downgrade to schema 8 and checkpoint/close cleanly so -wal and -shm are absent.
    {
        let raw = rusqlite::Connection::open(dir.db()).expect("sqlite");
        raw.execute_batch(
            "DROP TABLE IF EXISTS session_boot_dispositions;
             DROP INDEX IF EXISTS queue_items_due;
             DROP INDEX IF EXISTS queue_items_due_all;
             UPDATE meta SET value = '8' WHERE key = 'schema';
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .expect("downgrade");
    }
    let wal = dir.db().with_file_name("coord.sqlite-wal");
    let shm = dir.db().with_file_name("coord.sqlite-shm");
    assert!(!wal.exists(), "precondition: cold store has no -wal");
    assert!(!shm.exists(), "precondition: cold store has no -shm");
    let before_bytes = fs::read(dir.db()).expect("read primary");

    // 1. Upgrade::Refuse leaves primary DB byte-identical and creates no sidecars or backups.
    match Store::open_with(&dir.db(), 100, Upgrade::Refuse) {
        Err(StoreError::UpgradeRefused { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("8+msg5", "10+msg5"));
        }
        other => panic!("expected UpgradeRefused, got {other:?}"),
    }
    assert!(!wal.exists(), "Upgrade::Refuse must not create -wal");
    assert!(!shm.exists(), "Upgrade::Refuse must not create -shm");
    assert_eq!(fs::read(dir.db()).expect("primary"), before_bytes);
    assert!(copies_of(&dir.db()).is_empty());

    // 2. Upgrade::Held leaves primary DB byte-identical and creates no sidecars.
    match Store::open_with(&dir.db(), 100, Upgrade::Held) {
        Err(StoreError::UpgradeHeld { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("8+msg5", "10+msg5"));
        }
        other => panic!("expected UpgradeHeld, got {other:?}"),
    }
    assert!(!wal.exists(), "Upgrade::Held must not create -wal");
    assert!(!shm.exists(), "Upgrade::Held must not create -shm");
    assert_eq!(fs::read(dir.db()).expect("primary"), before_bytes);
    assert!(copies_of(&dir.db()).is_empty());

    // 3. Managed store under Upgrade::Standalone leaves primary DB byte-identical and creates no sidecars.
    let local_cfg = dir.db().with_file_name("config.local.json");
    fs::write(&local_cfg, r#"{"coordination":{"store":{"managed":true}}}"#).expect("managed cfg");
    match Store::open_with(&dir.db(), 100, Upgrade::Standalone) {
        Err(StoreError::UpgradeManaged { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("8+msg5", "10+msg5"));
        }
        other => panic!("expected UpgradeManaged, got {other:?}"),
    }
    assert!(!wal.exists(), "UpgradeManaged must not create -wal");
    assert!(!shm.exists(), "UpgradeManaged must not create -shm");
    assert_eq!(fs::read(dir.db()).expect("primary"), before_bytes);
    assert!(copies_of(&dir.db()).is_empty());

    // 4. check_on_open, stored_label, with_raw_read_only, and open_read_only refusal create no sidecars.
    let checked = mdkg_coord_sqlite::check_on_open(&dir.db()).expect("check_on_open");
    assert_eq!(checked.label.as_deref(), Some("8+msg5"));
    assert_eq!(
        checked.upgrade,
        Some(("8+msg5".to_string(), "10+msg5".to_string()))
    );
    assert!(!wal.exists(), "check_on_open must not create -wal");
    assert!(!shm.exists(), "check_on_open must not create -shm");

    assert_eq!(
        mdkg_coord_sqlite::stored_label(&dir.db()).expect("stored_label"),
        Some("8+msg5".to_string())
    );
    assert!(!wal.exists(), "stored_label must not create -wal");
    assert!(!shm.exists(), "stored_label must not create -shm");

    let probed = Store::with_raw_read_only(&dir.db(), |conn| {
        let s: String = conn.query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })?;
        Ok(s)
    })
    .expect("with_raw_read_only");
    assert_eq!(probed.as_deref(), Some("8"));
    assert!(!wal.exists(), "with_raw_read_only must not create -wal");
    assert!(!shm.exists(), "with_raw_read_only must not create -shm");

    match Store::open_read_only(&dir.db()) {
        Err(StoreError::ReadUpgradeRequired { from, to }) => {
            assert_eq!((from.as_str(), to.as_str()), ("8+msg5", "10+msg5"));
        }
        other => panic!("expected ReadUpgradeRequired, got {other:?}"),
    }
    assert!(!wal.exists(), "open_read_only refusal must not create -wal");
    assert!(!shm.exists(), "open_read_only refusal must not create -shm");
    assert_eq!(fs::read(dir.db()).expect("primary"), before_bytes);

    // 5. Concurrent cold-store probes serialize without creating sidecars.
    let db_path = dir.db();
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let p = db_path.clone();
            std::thread::spawn(move || {
                for _ in 0..5 {
                    match i % 4 {
                        0 => {
                            let c = mdkg_coord_sqlite::check_on_open(&p).expect("check");
                            assert_eq!(c.label.as_deref(), Some("8+msg5"));
                        }
                        1 => {
                            assert_eq!(
                                mdkg_coord_sqlite::stored_label(&p)
                                    .expect("label")
                                    .as_deref(),
                                Some("8+msg5")
                            );
                        }
                        2 => {
                            let s = Store::with_raw_read_only(&p, |conn| {
                                let v: String = conn.query_row(
                                    "SELECT value FROM meta WHERE key = 'schema'",
                                    [],
                                    |r| r.get(0),
                                )?;
                                Ok(v)
                            })
                            .expect("raw");
                            assert_eq!(s.as_deref(), Some("8"));
                        }
                        _ => {
                            assert!(matches!(
                                Store::open_with(&p, 100, Upgrade::Refuse),
                                Err(StoreError::UpgradeRefused { .. })
                            ));
                        }
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread");
    }
    assert!(!wal.exists(), "concurrent probes must not create -wal");
    assert!(!shm.exists(), "concurrent probes must not create -shm");
    assert_eq!(fs::read(dir.db()).expect("primary"), before_bytes);
}
