//! Session store tests; the longer ones are in the submodules.

mod abandon;
mod boots;
mod owners;
mod transitions;

use super::*;

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn store() -> (Scratch, Store) {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mdkg-session-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("coord.sqlite"), 60_000).unwrap();
    (Scratch(dir), store)
}

fn minter() -> impl FnMut() -> String {
    let mut n = 0;
    move || {
        n += 1;
        format!("01a1e500-0000-7000-8000-{n:012}")
    }
}

fn open(store: &mut Store, inc: u64, key: &str, task: Option<&str>) -> SessionRow {
    let spec = OpenSpec {
        key: key.into(),
        kind: "worker".into(),
        task: task.map(Into::into),
        ..OpenSpec::default()
    };
    let id = format!("01a1e500-0000-7000-8000-{key:0>12}");
    store
        .session_open("svc", inc, &spec, 10, move || id)
        .unwrap()
        .session
}

fn to(store: &mut Store, inc: u64, id: &str, to: State) -> TransitionSpec {
    let _ = (store, inc);
    TransitionSpec {
        session_id: id.into(),
        to: Some(to),
        ..TransitionSpec::default()
    }
}

fn start(store: &mut Store, inc: u64, id: &str, key: &str) -> Moved {
    let mut spec = to(store, inc, id, State::Starting);
    spec.key = Some(key.into());
    store.session_transition("svc", inc, &spec, 20).unwrap()
}

fn run(store: &mut Store, inc: u64, id: &str, turn: u64) -> Moved {
    let mut spec = to(store, inc, id, State::Running);
    spec.turn = Some(turn);
    spec.pid = Some(4242);
    spec.pid_start = Some("1794850000".into());
    spec.boot_id = Some("boot-a".into());
    store.session_transition("svc", inc, &spec, 30).unwrap()
}

fn kinds(store: &Store) -> Vec<(String, Value)> {
    let mut stmt = store
        .conn
        .prepare("SELECT record FROM log ORDER BY seq")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|t| {
            let v: Value = serde_json::from_str(&t.unwrap()).unwrap();
            (v["kind"].as_str().unwrap().to_string(), v["body"].clone())
        })
        .filter(|(k, _)| k.starts_with("session."))
        .collect()
}

#[test]
fn session_counts_all_states() {
    use State::*;
    for state in State::ALL {
        let (running, unresolved) = match state {
            Starting | Running => (true, false),
            Interrupted | Parked | Held | Planned | Waiting => (false, true),
            Done | Closed => (false, false),
        };
        assert_eq!(state.is_running(), running, "{state}");
        assert_eq!(state.has_process(), state.is_running(), "{state}");
        assert_eq!(state.is_unresolved(), unresolved, "{state}");
        assert_eq!(state.live(), running || unresolved, "{state}");
    }
}

#[test]
fn the_transition_table_is_the_contract() {
    use State::*;
    let table: &[(State, &[State])] = &[
        (Planned, &[Starting, Held, Parked, Done]),
        (Starting, &[Running, Interrupted]),
        (Running, &[Waiting, Done, Interrupted, Held, Parked]),
        (Waiting, &[Starting, Waiting, Done, Held, Parked]),
        (Interrupted, &[Starting, Held, Parked, Done]),
        (Held, &[Starting, Parked, Done]),
        (Parked, &[Starting, Parked, Held, Done]),
        (Done, &[Closed]),
        (Closed, &[]),
    ];
    for (from, tos) in table {
        for to in State::ALL {
            assert_eq!(allowed(*from, to), tos.contains(&to), "{from} -> {to}");
        }
    }
    // Only a process state has a process, and every state round-trips.
    for s in State::ALL {
        assert_eq!(State::parse(s.as_str()), Some(s));
        assert_eq!(s.has_process(), matches!(s, Starting | Running));
    }
}

/// A move's lease work runs only for a move that will be made: vet
/// says no for a replayed start and gives the move's own refusal for
/// a stale incarnation or a move the table forbids.
#[test]
fn vet_answers_as_the_move_would() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let a = open(&mut store, 1, "a", None);
    let mut starting = to(&mut store, 1, &a.session_id, State::Starting);
    starting.key = Some("launch-1".into());
    assert!(store.session_vet("svc", 1, &starting).unwrap());
    start(&mut store, 1, &a.session_id, "launch-1");
    assert!(
        !store.session_vet("svc", 1, &starting).unwrap(),
        "a replay moves nothing"
    );
    let mut again = starting.clone();
    again.key = Some("launch-2".into());
    assert!(matches!(
        store.session_vet("svc", 1, &again),
        Err(SessionError::BadTransition { .. })
    ));
    store.session_boot("svc", "boot-a", None, 40).unwrap();
    assert!(matches!(
        store.session_vet("svc", 1, &again),
        Err(SessionError::StaleIncarnation {
            given: 1,
            current: 2
        })
    ));
    assert!(store.session_vet("svc", 2, &again).unwrap());
}

/// One path held on two branches parks as two rows, and claiming one
/// back forgets only that one.
#[test]
fn a_path_held_on_two_branches_parks_both() {
    use mdkg_coord::{Command, Outcome, Scope};
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let a = open(&mut store, 1, "a", None);
    start(&mut store, 1, &a.session_id, "launch-1");
    run(&mut store, 1, &a.session_id, 1);
    let mut ids = Vec::new();
    for branch in ["one", "two"] {
        let claimed = store
            .execute(&Command::Claim {
                owner: "x".into(),
                scope: Scope::new("src/lib.rs"),
                mode: mdkg_coord::Mode::Exclusive,
                now: 30,
                request: None,
                node: None,
                branch: Some(branch.into()),
            })
            .unwrap();
        let Outcome::Lease { lease } = claimed else {
            panic!("claimed on {branch}: {claimed:?}");
        };
        let held = store
            .execute(&Command::Hold {
                owner: "x".into(),
                lease: lease.clone(),
                session: a.session_id.clone(),
            })
            .unwrap();
        assert_eq!(held, Outcome::Done);
        ids.push(lease.0);
    }
    let mut wait = to(&mut store, 1, &a.session_id, State::Waiting);
    wait.reason = Some("review".into());
    wait.park = ids.clone();
    let moved = store.session_transition("svc", 1, &wait, 40).unwrap();
    assert_eq!(moved.released.len(), 2);
    let parked = store.session_released(&a.session_id).unwrap();
    let branches: Vec<_> = parked.iter().map(|p| p.branch.clone()).collect();
    assert_eq!(branches, [Some("one".to_string()), Some("two".to_string())]);
    store.session_reclaimed(&a.session_id, &ids[0]).unwrap();
    let left = store.session_released(&a.session_id).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].lease, ids[1]);
}

#[test]
fn writes_need_the_newest_incarnation() {
    let (_d, mut store) = store();
    let spec = OpenSpec {
        key: "k".into(),
        kind: "worker".into(),
        ..OpenSpec::default()
    };
    assert!(matches!(
        store.session_open("svc", 1, &spec, 1, minter()),
        Err(SessionError::NoIncarnation)
    ));
    let first = store.session_boot("svc", "boot-a", Some(1), 1).unwrap();
    assert_eq!(first.incarnation.incarnation, 1);
    let id = store.session_open("svc", 1, &spec, 2, minter()).unwrap();
    let second = store.session_boot("svc", "boot-a", Some(2), 3).unwrap();
    assert_eq!(second.incarnation.incarnation, 2);
    assert_eq!(second.previous.unwrap().incarnation, 1);
    // The replaced writer changes nothing, on any write.
    let stale = |e| {
        matches!(
            e,
            SessionError::StaleIncarnation {
                given: 1,
                current: 2
            }
        )
    };
    let mut held = to(&mut store, 1, &id.session.session_id, State::Held);
    held.reason = Some("tries".into());
    assert!(stale(
        store.session_transition("svc", 1, &held, 4).unwrap_err()
    ));
    assert!(stale(
        store
            .session_open(
                "svc",
                1,
                &OpenSpec {
                    key: "k2".into(),
                    ..spec.clone()
                },
                4,
                minter()
            )
            .unwrap_err()
    ));
    assert!(stale(
        store
            .session_touch(1, &id.session.session_id, 0, 4)
            .unwrap_err()
    ));
    // A future number is no better than a past one.
    assert!(matches!(
        store.session_transition("svc", 3, &held, 4),
        Err(SessionError::StaleIncarnation {
            given: 3,
            current: 2
        })
    ));
    let row = store.session_show(&id.session.session_id).unwrap().unwrap();
    assert_eq!(row.0.state, State::Planned);
    store.session_transition("svc", 2, &held, 5).unwrap();
}

#[test]
fn a_killed_service_s_running_sessions_are_interrupted_at_the_next_boot() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let a = open(&mut store, 1, "a", Some("task-a"));
    start(&mut store, 1, &a.session_id, "launch-1");
    run(&mut store, 1, &a.session_id, 1);
    // Same machine boot: the service was killed and restarted.
    let booted = store.session_boot("svc", "boot-a", None, 50).unwrap();
    assert_eq!(booted.settled.len(), 1);
    assert_eq!(booted.settled[0].reason, "restart");
    assert_eq!(booted.settled[0].from, State::Running);
    let (session, turns) = store.session_show(&a.session_id).unwrap().unwrap();
    assert_eq!(session.state, State::Interrupted);
    assert_eq!(session.reason.as_deref(), Some("restart"));
    assert_eq!(turns[0].exit.as_deref(), Some(LOST));
    assert_eq!(turns[0].ended_ms, Some(50));
    // Then it resumes, under the new incarnation, as turn 2.
    let resumed = start(&mut store, 2, &a.session_id, "launch-2");
    assert_eq!(resumed.session.turn, 2);
    assert_eq!(resumed.turn.unwrap().incarnation, 2);
    let records = kinds(&store);
    let last_boot = records.iter().rposition(|(k, _)| k == BOOT).unwrap();
    assert_eq!(records[last_boot + 1].1["to"], "interrupted");
    assert_eq!(records[last_boot + 1].1["from"], "running");
    assert_eq!(records[last_boot + 1].1["exit"], LOST);
}

#[test]
fn a_reboot_interrupts_with_boot_and_an_unconfirmed_start_with_gap() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let a = open(&mut store, 1, "a", None);
    let b = open(&mut store, 1, "b", None);
    let c = open(&mut store, 1, "c", None);
    start(&mut store, 1, &a.session_id, "la");
    run(&mut store, 1, &a.session_id, 1);
    // b's start was recorded, and the service died before it ran.
    start(&mut store, 1, &b.session_id, "lb");
    let booted = store.session_boot("svc", "boot-b", None, 60).unwrap();
    let reasons: Vec<(String, &str)> = booted
        .settled
        .iter()
        .map(|s| (s.session_id.clone(), s.reason.as_str()))
        .collect();
    assert_eq!(
        reasons,
        vec![
            (a.session_id.clone(), "boot"),
            (b.session_id.clone(), "gap")
        ]
    );
    // A session with no process is left as it was.
    let (c_now, _) = store.session_show(&c.session_id).unwrap().unwrap();
    assert_eq!(c_now.state, State::Planned);
    // The gap's turn never ran; it ended lost too.
    let (_, turns) = store.session_show(&b.session_id).unwrap().unwrap();
    assert_eq!(turns[0].running_ms, None);
    assert_eq!(turns[0].exit.as_deref(), Some(LOST));
    // A confirmation from the old incarnation, arriving late, is refused.
    let mut late = to(&mut store, 1, &b.session_id, State::Running);
    late.turn = Some(1);
    late.pid = Some(1);
    late.pid_start = Some("1".into());
    late.boot_id = Some("boot-a".into());
    assert!(matches!(
        store.session_transition("svc", 1, &late, 61),
        Err(SessionError::StaleIncarnation { .. })
    ));
    // And from the new one it's a bad transition: interrupted can't run.
    assert!(matches!(
        store.session_transition("svc", 2, &late, 61),
        Err(SessionError::BadTransition {
            from: State::Interrupted,
            to: State::Running
        })
    ));
}

#[test]
fn an_open_key_replays_only_with_its_launch_context() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let spec = OpenSpec {
        key: "open-1".into(),
        kind: "worker".into(),
        harness_session: Some("hs-1".into()),
        cwd: Some("/work/a".into()),
        branch: Some("agent/a".into()),
        head: Some("aaaaaaaa".into()),
        ..OpenSpec::default()
    };
    let first = store.session_open("svc", 1, &spec, 2, minter()).unwrap();
    for other in [
        OpenSpec {
            harness_session: Some("hs-2".into()),
            ..spec.clone()
        },
        OpenSpec {
            cwd: Some("/work/b".into()),
            ..spec.clone()
        },
        OpenSpec {
            branch: None,
            ..spec.clone()
        },
        OpenSpec {
            head: Some("bbbbbbbb".into()),
            ..spec.clone()
        },
    ] {
        assert!(
            matches!(
                store.session_open("svc", 1, &other, 3, minter()),
                Err(SessionError::KeyReused { .. })
            ),
            "{other:?}"
        );
    }
    // A transition that moves the session's context doesn't break
    // the replay of the open that made it.
    let id = first.session.session_id;
    let mut moved = to(&mut store, 1, &id, State::Starting);
    moved.key = Some("launch-1".into());
    moved.cwd = Some("/work/c".into());
    moved.head = Some("cccccccc".into());
    store.session_transition("svc", 1, &moved, 4).unwrap();
    let again = store
        .session_open("svc", 1, &spec, 5, || unreachable!("no new id"))
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.session.session_id, id);
}

#[test]
fn the_index_pairs_each_session_with_its_process_in_one_snapshot() {
    let (d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let id = open(&mut store, 1, "open-1", None).session_id;
    open(&mut store, 1, "open-2", None);
    let index = store.session_index(&Filter::default()).unwrap();
    assert_eq!(index.incarnation.unwrap().incarnation, 1);
    assert!(index.sessions.iter().all(|(_, p)| p.is_none()));
    // A writer cycles one session through its process states while a
    // reader on its own connection indexes: every session with a
    // process must come with that turn, never none or another one.
    // The race window is too narrow for this to catch reads outside
    // one transaction reliably (a run without the transaction passed);
    // the snapshot itself is SQLite's read-transaction isolation.
    let path = d.0.join("coord.sqlite");
    let writer = {
        let id = id.clone();
        std::thread::spawn(move || {
            for n in 1..=150u64 {
                let mut spec = to(&mut store, 1, &id, State::Starting);
                spec.key = Some(format!("launch-{n}"));
                store.session_transition("svc", 1, &spec, 20).unwrap();
                run(&mut store, 1, &id, n);
                let mut wait = to(&mut store, 1, &id, State::Waiting);
                wait.reason = Some("review".into());
                store.session_transition("svc", 1, &wait, 40).unwrap();
            }
        })
    };
    let reader = Store::open(&path, 60_000).unwrap();
    while !writer.is_finished() {
        let index = reader.session_index(&Filter::default()).unwrap();
        for (row, process) in &index.sessions {
            if row.state.has_process() {
                let p = process.as_ref().expect("a process for a live turn");
                assert_eq!(p.turn, row.turn);
            } else {
                assert!(process.is_none());
            }
        }
        if let Some((row, turns)) = reader.session_show(&id).unwrap() {
            assert_eq!(turns.len() as u64, row.turn, "show reads one snapshot");
        }
    }
    writer.join().unwrap();
}

#[test]
fn launch_keys_and_open_keys_are_idempotent() {
    let (_d, mut store) = store();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    let spec = OpenSpec {
        key: "open-1".into(),
        kind: "worker".into(),
        task: Some("task-x".into()),
        ..OpenSpec::default()
    };
    let first = store.session_open("svc", 1, &spec, 2, minter()).unwrap();
    let again = store
        .session_open("svc", 1, &spec, 3, || unreachable!("no new id"))
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.session.session_id, first.session.session_id);
    let other = OpenSpec {
        model: Some("m".into()),
        ..spec.clone()
    };
    assert!(matches!(
        store.session_open("svc", 1, &other, 3, minter()),
        Err(SessionError::KeyReused { .. })
    ));
    // A second live worker for the task is refused, under a new key.
    let busy = OpenSpec {
        key: "open-2".into(),
        ..spec.clone()
    };
    assert!(matches!(
        store.session_open("svc", 1, &busy, 3, minter()),
        Err(SessionError::TaskBusy { .. })
    ));
    // Another type on the same task is fine.
    let reviewer = OpenSpec {
        key: "open-r".into(),
        kind: "reviewer".into(),
        ..busy.clone()
    };
    store
        .session_open("svc", 1, &reviewer, 3, || "reviewer-1".into())
        .unwrap();
    let id = first.session.session_id;
    let s1 = start(&mut store, 1, &id, "launch-1");
    assert!(!s1.replayed);
    let records = kinds(&store).len();
    let s2 = start(&mut store, 1, &id, "launch-1");
    assert!(s2.replayed);
    assert_eq!(s2.turn.unwrap().turn, 1);
    assert_eq!(kinds(&store).len(), records, "a replay records nothing");
    // Once done, the task takes a new worker.
    run(&mut store, 1, &id, 1);
    let mut done = to(&mut store, 1, &id, State::Done);
    done.reason = Some("merge_ready".into());
    store.session_transition("svc", 1, &done, 40).unwrap();
    store
        .session_open("svc", 1, &busy, 41, || "worker-2".into())
        .unwrap();
}

fn open_external(store: &mut Store, key: &str) -> SessionRow {
    let spec = OpenSpec {
        key: key.into(),
        kind: "worker".into(),
        owner: Owner::External,
        harness: Some("claude".into()),
        ..OpenSpec::default()
    };
    let id = format!("01a1e500-0000-7000-8000-{key:0>12}");
    store
        .session_open("svc", None, &spec, 10, move || id)
        .unwrap()
        .session
}

fn held_by(store: &Store, session: &str) -> Vec<String> {
    let (_, coordinator) = crate::store::load(&store.conn, store.ttl).unwrap();
    coordinator
        .session_leases(session)
        .map(|l| l.id.0.clone())
        .collect()
}
