//! A task's live reviewer sessions, one per lane ([`Store::session_open`]).

use super::*;

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// A booted store (incarnation 1) in its own scratch folder.
fn booted() -> (Scratch, Store) {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mdkg-session-lane-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let mut store = Store::open(&dir.join("coord.sqlite"), 60_000).unwrap();
    store.session_boot("svc", "boot-a", None, 1).unwrap();
    (Scratch(dir), store)
}

/// A spec opening a `kind` session on `task-x` under `key`, in `lane`.
fn spec(key: &str, kind: &str, lane: Option<&str>) -> OpenSpec {
    OpenSpec {
        key: key.into(),
        kind: kind.into(),
        task: Some("task-x".into()),
        lane: lane.map(Into::into),
        ..OpenSpec::default()
    }
}

/// Opens `spec`, its id minted from its key.
fn open(store: &mut Store, spec: &OpenSpec) -> Result<Moved, SessionError> {
    let id = format!("01a1e500-0000-7000-8000-{:0>12}", spec.key);
    store.session_open("svc", 1, spec, 2, move || id)
}

fn busy_with(e: Result<Moved, SessionError>) -> String {
    match e {
        Err(SessionError::TaskBusy { session_id }) => session_id,
        other => panic!("want task_busy, got {other:?}"),
    }
}

fn end(store: &mut Store, id: &str) {
    let spec = TransitionSpec {
        session_id: id.into(),
        to: Some(State::Done),
        reason: Some("verdict".into()),
        ..TransitionSpec::default()
    };
    store.session_transition("svc", 1, &spec, 3).unwrap();
}

/// R1: two lanes review one task at once; a second live session of a lane
/// is refused, naming the first, until the first ends.
#[test]
fn a_task_holds_one_live_reviewer_session_per_lane() {
    let (_d, mut store) = booted();
    let r1 = open(&mut store, &spec("r1", REVIEWER, Some("r-astra-1"))).unwrap();
    let r2 = open(&mut store, &spec("r2", REVIEWER, Some("r-neon-1"))).unwrap();
    assert_eq!(r1.session.lane.as_deref(), Some("r-astra-1"));
    assert_eq!(r2.session.lane.as_deref(), Some("r-neon-1"));
    let (shown, _) = store.session_show(&r2.session.session_id).unwrap().unwrap();
    assert_eq!(
        shown.lane.as_deref(),
        Some("r-neon-1"),
        "the lane is stored"
    );
    // The same lane again, under a new key: refused, naming the live one.
    let dup = spec("r1b", REVIEWER, Some("r-astra-1"));
    assert_eq!(
        busy_with(open(&mut store, &dup)),
        r1.session.session_id,
        "a duplicate lane"
    );
    // A worker on the task is another type, as before.
    open(&mut store, &spec("w1", "worker", None)).unwrap();
    // Once the lane's session ends, the lane opens again.
    end(&mut store, &r1.session.session_id);
    open(&mut store, &dup).unwrap();
}

/// A reviewer that names no lane keeps today's rule: it shares the task
/// with no reviewer, and none shares it with it.
#[test]
fn a_reviewer_with_no_lane_is_alone_on_its_task() {
    let (_d, mut store) = booted();
    let plain = open(&mut store, &spec("p1", REVIEWER, None)).unwrap();
    let laned = spec("l1", REVIEWER, Some("r-neon-1"));
    assert_eq!(
        busy_with(open(&mut store, &laned)),
        plain.session.session_id
    );
    let again = spec("p2", REVIEWER, None);
    assert_eq!(
        busy_with(open(&mut store, &again)),
        plain.session.session_id
    );
    end(&mut store, &plain.session.session_id);
    let l1 = open(&mut store, &laned).unwrap();
    assert_eq!(busy_with(open(&mut store, &again)), l1.session.session_id);
}

/// Workers keep one live session per task: a lane is refused on any type
/// but `reviewer`, and must be an agent name.
#[test]
fn a_lane_is_only_for_a_reviewer_and_is_an_agent_name() {
    let (_d, mut store) = booted();
    let worker = spec("w1", "worker", Some("lane-a"));
    assert!(
        matches!(
            open(&mut store, &worker),
            Err(SessionError::Field { field: "lane", .. })
        ),
        "a worker with a lane"
    );
    let too_long = "a".repeat(121);
    for bad in ["Not A Token", ".rev", "role:rev", "human:x", &too_long] {
        assert!(
            matches!(
                open(&mut store, &spec("r1", REVIEWER, Some(bad))),
                Err(SessionError::Field { field: "lane", .. })
            ),
            "{bad}"
        );
    }
    // F6 (V3): every legal agent name is a lane, past the short token.
    let long = "b".repeat(120);
    for (key, good) in [("g1", "rev.one:x"), ("g2", long.as_str())] {
        let mut task = spec(key, REVIEWER, Some(good));
        task.task = Some(format!("task-{key}"));
        assert_eq!(
            open(&mut store, &task).unwrap().session.lane.as_deref(),
            Some(good)
        );
    }
    let w1 = open(&mut store, &spec("w1", "worker", None)).unwrap();
    assert_eq!(
        busy_with(open(&mut store, &spec("w2", "worker", None))),
        w1.session.session_id,
        "a second live worker, as before"
    );
}

/// The lane is part of what an open key opened: the same key with the
/// same lane replays, with another lane it is a reused key.
#[test]
fn an_open_key_replays_only_with_its_lane() {
    let (_d, mut store) = booted();
    let first = open(&mut store, &spec("r1", REVIEWER, Some("r-astra-1"))).unwrap();
    let again = open(&mut store, &spec("r1", REVIEWER, Some("r-astra-1"))).unwrap();
    assert!(again.replayed);
    assert_eq!(again.session.session_id, first.session.session_id);
    for lane in [Some("r-neon-1"), None] {
        assert!(matches!(
            open(&mut store, &spec("r1", REVIEWER, lane)),
            Err(SessionError::KeyReused { .. })
        ));
    }
}

/// A store a build before the `lane` column wrote (it has `owner`) reads
/// its rows with no lane, and its live reviewer still holds the task
/// against a laned one once this build's write adds the column.
#[test]
fn a_store_from_before_the_lane_column_reads_no_lane() {
    let (_d, mut store) = booted();
    store
        .conn
        .execute_batch("ALTER TABLE sessions DROP COLUMN lane")
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO sessions (session_id, open_key, type, task, state, turn, created_ms,
             updated_ms, open_context, owner)
             VALUES (?1, 'old', 'reviewer', 'task-x', 'planned', 0, 5, 5, '[]', 'managed')",
            ["01a1e500-0000-7000-8000-00000000000a"],
        )
        .unwrap();
    assert!(!has_column(&store.conn, "lane").unwrap());
    let (row, _) = store
        .session_show("01a1e500-0000-7000-8000-00000000000a")
        .unwrap()
        .unwrap();
    assert_eq!((row.owner, row.lane), (Owner::Managed, None));
    assert!(
        !has_column(&store.conn, "lane").unwrap(),
        "reads never alter"
    );
    let laned = spec("l1", REVIEWER, Some("r-neon-1"));
    assert_eq!(
        busy_with(open(&mut store, &laned)),
        "01a1e500-0000-7000-8000-00000000000a"
    );
    assert!(
        !has_column(&store.conn, "lane").unwrap(),
        "a refused open writes nothing"
    );
    open(&mut store, &spec("w1", "worker", None)).unwrap();
    assert!(has_column(&store.conn, "lane").unwrap(), "a write adds it");
}

/// F1: a node's UUID, not its typed spelling, is what a session holds. A
/// reviewer opened on `task-<uuid>` before the node was retyped to a bug
/// still holds its lane when a scheduler opens the lane as `bug-<uuid>`,
/// and the other way round; another node in the lane is unaffected.
#[test]
fn a_retyped_node_keeps_one_live_reviewer_per_lane() {
    const UUID: &str = "01a1e500-0000-7000-8000-0000000f1a01";
    let (_d, mut store) = booted();
    let on = |key: &str, task: String, lane: Option<&str>, kind: &str| OpenSpec {
        task: Some(task),
        ..spec(key, kind, lane)
    };
    let stale = open(
        &mut store,
        &on("r1", format!("task-{UUID}"), Some("r-astra-1"), REVIEWER),
    )
    .unwrap();
    let retyped = on("r2", format!("bug-{UUID}"), Some("r-astra-1"), REVIEWER);
    assert_eq!(
        busy_with(open(&mut store, &retyped)),
        stale.session.session_id,
        "the lane, under the node's new type"
    );
    let plain = on("r3", format!("bug-{UUID}"), None, REVIEWER);
    assert_eq!(
        busy_with(open(&mut store, &plain)),
        stale.session.session_id,
        "a reviewer naming no lane, under the new type"
    );
    // Another lane on the retyped node, and the lane on another node.
    open(
        &mut store,
        &on("r4", format!("bug-{UUID}"), Some("r-neon-1"), REVIEWER),
    )
    .unwrap();
    let other = "01a1e500-0000-7000-8000-0000000f1a02";
    open(
        &mut store,
        &on("r5", format!("task-{other}"), Some("r-astra-1"), REVIEWER),
    )
    .unwrap();
    // A worker's one session per node holds across the retype too.
    let w1 = open(&mut store, &on("w1", format!("bug-{UUID}"), None, "worker")).unwrap();
    assert_eq!(
        busy_with(open(
            &mut store,
            &on("w2", format!("task-{UUID}"), None, "worker")
        )),
        w1.session.session_id
    );
    // Once the stale session ends, the lane opens under the new type.
    end(&mut store, &stale.session.session_id);
    open(&mut store, &retyped).unwrap();
}

/// F2: a build from before lanes replays an open key when the stored
/// launch context equals the four-element one it computes for its
/// request, which can name no lane. A laned open stores a context no such
/// request matches, so retrying a named reviewer's key through the older
/// build is a reused key, not that session; an open with no lane keeps
/// the four-element context the older build replays.
#[test]
fn an_older_writer_never_replays_a_laned_open_key() {
    let (_d, mut store) = booted();
    let stored = |store: &Store, key: &str| -> String {
        store
            .conn
            .query_row(
                "SELECT open_context FROM sessions WHERE open_key = ?1",
                [key],
                |r| r.get(0),
            )
            .unwrap()
    };
    // What the older build compares a replay against: its request's
    // harness session, cwd, branch and head.
    let older = |spec: &OpenSpec| {
        json!([spec.harness_session, spec.cwd, spec.branch, spec.head]).to_string()
    };
    let named = OpenSpec {
        cwd: Some("/w".into()),
        head: Some("abc".into()),
        ..spec("r1", REVIEWER, Some("r-astra-1"))
    };
    open(&mut store, &named).unwrap();
    let retry = OpenSpec {
        lane: None,
        ..named.clone()
    };
    assert_ne!(
        stored(&store, "r1"),
        older(&retry),
        "the older build's retry of a laned key does not match"
    );
    let plain = OpenSpec {
        key: "p1".into(),
        task: Some("task-y".into()),
        ..retry
    };
    open(&mut store, &plain).unwrap();
    assert_eq!(
        stored(&store, "p1"),
        older(&plain),
        "an open with no lane stores the context it always did"
    );
    // This build replays both, and refuses the laned key with no lane.
    assert!(open(&mut store, &named).unwrap().replayed);
    assert!(open(&mut store, &plain).unwrap().replayed);
    assert!(matches!(
        open(
            &mut store,
            &OpenSpec {
                key: "r1".into(),
                ..plain.clone()
            }
        ),
        Err(SessionError::KeyReused { .. })
    ));
}
