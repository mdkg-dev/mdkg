use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

use super::*;
use crate::session::{OpenSpec, TransitionSpec};

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn scratch() -> (Scratch, std::path::PathBuf) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mdkg-session-pages-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("coord.sqlite");
    (Scratch(dir), path)
}

/// A booted store: its scratch folder, its path and the incarnation.
fn booted() -> (Scratch, std::path::PathBuf, Store, u64) {
    let (dir, path) = scratch();
    let mut store = Store::open(&path, 60_000).unwrap();
    let inc = store
        .session_boot("svc", "boot-a", None, 1)
        .unwrap()
        .incarnation
        .incarnation;
    (dir, path, store, inc)
}

fn open(store: &mut Store, inc: u64, n: u64) -> String {
    let spec = OpenSpec {
        key: format!("open-{n}"),
        kind: "worker".into(),
        ..OpenSpec::default()
    };
    let id = format!("01a1e500-0000-7000-8000-{n:012}");
    store
        .session_open("svc", inc, &spec, 10, move || id)
        .unwrap()
        .session
        .session_id
}

fn moved(store: &mut Store, inc: u64, spec: TransitionSpec) {
    store.session_transition("svc", inc, &spec, 20).unwrap();
}

/// Runs one more turn of `id` to its end: starting, running, waiting
/// (three transitions, one turn).
fn turn(store: &mut Store, inc: u64, id: &str) {
    let next = store.session_show(id).unwrap().unwrap().0.turn + 1;
    let at = |to| TransitionSpec {
        session_id: id.into(),
        to: Some(to),
        ..TransitionSpec::default()
    };
    moved(
        store,
        inc,
        TransitionSpec {
            key: Some(format!("{id}-launch-{next}")),
            ..at(State::Starting)
        },
    );
    moved(
        store,
        inc,
        TransitionSpec {
            turn: Some(next),
            pid: Some(4242),
            pid_start: Some("1794850000".into()),
            boot_id: Some("boot-a".into()),
            ..at(State::Running)
        },
    );
    moved(
        store,
        inc,
        TransitionSpec {
            reason: Some("answer".into()),
            ..at(State::Waiting)
        },
    );
}

fn turns_of(page: &Page<TurnEntry>) -> Vec<u64> {
    page.rows.iter().map(|r| r.turn.turn).collect()
}

fn seqs_of(page: &Page<EventRow>) -> Vec<u64> {
    page.rows.iter().map(|r| r.seq).collect()
}

/// Every page from `after` on, `limit` at a time, with how many pages.
fn all_turns(store: &Store, id: &str, after: Option<String>, limit: usize) -> (Vec<u64>, String) {
    let (mut got, mut at) = (Vec::new(), after);
    loop {
        let page = store.session_turns_page(id, at.as_deref(), limit).unwrap();
        got.extend(turns_of(&page));
        assert!(page.rows.len() <= limit);
        at = page.cursor.clone();
        if !page.more {
            return (got, at.expect("a cursor once a turn was read"));
        }
    }
}

fn all_events(store: &Store, id: &str, after: Option<String>, limit: usize) -> (Vec<u64>, String) {
    let (mut got, mut at) = (Vec::new(), after);
    loop {
        let page = store.session_events_page(id, at.as_deref(), limit).unwrap();
        got.extend(seqs_of(&page));
        assert!(page.rows.len() <= limit);
        at = page.cursor.clone();
        if !page.more {
            return (got, at.expect("a session always has its open event"));
        }
    }
}

/// The seqs of `id`'s transitions, read the slow way.
fn transitions(store: &Store, id: &str) -> Vec<u64> {
    let mut stmt = store
        .conn
        .prepare("SELECT seq, record FROM log ORDER BY seq")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .filter(|(_, text)| {
            let v: Value = serde_json::from_str(text).unwrap();
            v["kind"] == TRANSITION && v["body"]["session"] == id
        })
        .map(|(seq, _)| seq as u64)
        .collect()
}

#[test]
fn turns_page_through_in_order_and_resume_exactly_after_each_page() {
    let (_dir, _path, mut store, inc) = booted();
    let (a, b) = (open(&mut store, inc, 1), open(&mut store, inc, 2));
    for _ in 0..5 {
        turn(&mut store, inc, &a);
        turn(&mut store, inc, &b);
    }
    let first = store.session_turns_page(&a, None, 2).unwrap();
    assert_eq!(turns_of(&first), [1, 2]);
    assert!(first.more);
    assert_eq!(first.cursor.as_deref(), Some(first.rows[1].cursor.as_str()));
    let second = store
        .session_turns_page(&a, first.cursor.as_deref(), 2)
        .unwrap();
    assert_eq!(turns_of(&second), [3, 4]);
    assert!(second.more);
    let third = store
        .session_turns_page(&a, second.cursor.as_deref(), 2)
        .unwrap();
    assert_eq!(turns_of(&third), [5]);
    assert!(!third.more);
    // Past the last turn: nothing, and the cursor holds.
    let none = store
        .session_turns_page(&a, third.cursor.as_deref(), 2)
        .unwrap();
    assert!(none.rows.is_empty() && !none.more);
    assert_eq!(none.cursor, third.cursor);
    // The pages are `session show`'s turns, row for row.
    let shown = store.session_show(&a).unwrap().unwrap().1;
    let paged: Vec<TurnRow> = [first, second, third]
        .into_iter()
        .flat_map(|p| p.rows.into_iter().map(|r| r.turn))
        .collect();
    assert_eq!(paged, shown);
    assert!(paged.iter().all(|t| t.session_id == a));
    // A last page that is exactly full says no more follow.
    let full = store
        .session_turns_page(&a, first_cursor(&store, &a, 1).as_deref(), 4)
        .unwrap();
    assert_eq!((turns_of(&full), full.more), (vec![2, 3, 4, 5], false));
    let whole = store.session_turns_page(&a, None, 5).unwrap();
    assert_eq!((whole.rows.len(), whole.more), (5, false));
}

/// The cursor after `id`'s first `n` turns.
fn first_cursor(store: &Store, id: &str, n: usize) -> Option<String> {
    store.session_turns_page(id, None, n).unwrap().cursor
}

#[test]
fn events_page_through_only_this_sessions_transitions_and_resume() {
    let (_dir, _path, mut store, inc) = booted();
    let (a, b) = (open(&mut store, inc, 1), open(&mut store, inc, 2));
    for _ in 0..3 {
        turn(&mut store, inc, &a);
        turn(&mut store, inc, &b);
    }
    let expected = transitions(&store, &a);
    assert_eq!(expected.len(), 10, "open, then three per turn");
    for limit in [1, 3, 10, MAX_PAGE] {
        let (got, _) = all_events(&store, &a, None, limit);
        assert_eq!(got, expected, "limit {limit}");
    }
    // A last page that is exactly full says no more follow.
    let first = store.session_events_page(&a, None, 5).unwrap();
    assert!(first.more);
    let second = store
        .session_events_page(&a, first.cursor.as_deref(), 5)
        .unwrap();
    assert_eq!(second.rows.len(), 5);
    assert!(!second.more);
    let whole = store.session_events_page(&a, None, 10).unwrap();
    assert_eq!((whole.rows.len(), whole.more), (10, false));
    let page = store.session_events_page(&a, None, 2).unwrap();
    assert_eq!(page.rows[0].kind, "mdkg.session.planned");
    assert_eq!(page.rows[1].kind, "mdkg.session.starting");
    assert_eq!(page.rows[0].body["session"], a.as_str());
    assert!(page.rows[0].id.starts_with("sha256:"));
    assert!(page.rows[0].cursor.starts_with("c1."));
    assert_eq!(page.cursor.as_deref(), Some(page.rows[1].cursor.as_str()));
}

#[test]
fn an_empty_session_gives_an_empty_page_and_no_cursor() {
    let (_dir, _path, mut store, inc) = booted();
    let a = open(&mut store, inc, 1);
    let page = store.session_turns_page(&a, None, 10).unwrap();
    assert_eq!(
        page,
        Page {
            rows: Vec::new(),
            cursor: None,
            more: false
        }
    );
    // Its one event is its open.
    let events = store.session_events_page(&a, None, 10).unwrap();
    assert_eq!(events.rows.len(), 1);
    assert!(!events.more);
}

#[test]
fn an_unknown_session_and_a_store_with_no_sessions_are_not_found() {
    let (_dir, path) = scratch();
    let store = Store::open(&path, 60_000).unwrap();
    let id = "01a1e500-0000-7000-8000-000000000001";
    assert!(matches!(
        store.session_turns_page(id, None, 10),
        Err(PageError::NotFound(_))
    ));
    assert!(matches!(
        store.session_events_page(id, None, 10),
        Err(PageError::NotFound(_))
    ));
    drop(store);
    let (_dir, _path, mut store, inc) = booted();
    open(&mut store, inc, 1);
    assert!(matches!(
        store.session_turns_page("01a1e500-0000-7000-8000-000000000009", None, 10),
        Err(PageError::NotFound(_))
    ));
}

#[test]
fn a_limit_of_zero_or_over_the_cap_is_refused() {
    let (_dir, _path, mut store, inc) = booted();
    let a = open(&mut store, inc, 1);
    for limit in [0, MAX_PAGE + 1, usize::MAX] {
        assert!(matches!(
            store.session_turns_page(&a, None, limit),
            Err(PageError::Limit(n)) if n == limit
        ));
        assert!(matches!(
            store.session_events_page(&a, None, limit),
            Err(PageError::Limit(n)) if n == limit
        ));
    }
    assert!(store.session_turns_page(&a, None, MAX_PAGE).is_ok());
    assert!(store.session_events_page(&a, None, 1).is_ok());
}

fn turn_problem(store: &Store, id: &str, cursor: &str) -> PageError {
    store.session_turns_page(id, Some(cursor), 10).unwrap_err()
}

fn event_problem(store: &Store, id: &str, cursor: &str) -> PageError {
    store.session_events_page(id, Some(cursor), 10).unwrap_err()
}

fn is_cursor(e: &PageError, problem: CursorProblem) -> bool {
    matches!(e, PageError::Cursor(p) if *p == problem)
}

#[test]
fn a_cursor_from_another_session_is_refused() {
    let (_dir, path, mut store, inc) = booted();
    let (a, b) = (open(&mut store, inc, 1), open(&mut store, inc, 2));
    turn(&mut store, inc, &a);
    turn(&mut store, inc, &b);
    let b_turn = store
        .session_turns_page(&b, None, 1)
        .unwrap()
        .cursor
        .unwrap();
    let b_event = store
        .session_events_page(&b, None, 1)
        .unwrap()
        .cursor
        .unwrap();
    assert!(matches!(
        turn_problem(&store, &a, &b_turn),
        PageError::OtherSession
    ));
    assert!(matches!(
        event_problem(&store, &a, &b_event),
        PageError::OtherSession
    ));
    // The event stream's head is a good cursor of this store, but not one
    // of this session's events.
    store.session_boot("svc", "boot-b", None, 50).unwrap();
    let boot = crate::events::head(&path).unwrap();
    let head = store.session_events_page(&a, None, MAX_PAGE).unwrap();
    assert_ne!(Some(boot.clone()), head.cursor);
    assert!(matches!(
        event_problem(&store, &a, &boot),
        PageError::NotAnEvent
    ));
    // A turns cursor whose session tag was changed reads as another
    // session's: the tag is the session's, whatever else the cursor holds.
    let mut retagged = store
        .session_turns_page(&a, None, 1)
        .unwrap()
        .cursor
        .unwrap();
    let at = retagged.len() - 16;
    let swapped = if &retagged[at..at + 1] == "0" {
        "1"
    } else {
        "0"
    };
    retagged.replace_range(at..at + 1, swapped);
    assert!(matches!(
        turn_problem(&store, &a, &retagged),
        PageError::OtherSession
    ));
    // One kind's cursor isn't the other's.
    let a_turn = store
        .session_turns_page(&a, None, 1)
        .unwrap()
        .cursor
        .unwrap();
    let a_event = store
        .session_events_page(&a, None, 1)
        .unwrap()
        .cursor
        .unwrap();
    assert!(is_cursor(
        &event_problem(&store, &a, &a_turn),
        CursorProblem::Bad
    ));
    assert!(is_cursor(
        &turn_problem(&store, &a, &a_event),
        CursorProblem::Bad
    ));
}

/// `cursor` with its `index`th dot-separated field replaced.
fn with_field(cursor: &str, index: usize, value: &str) -> String {
    let mut parts: Vec<String> = cursor.split('.').map(Into::into).collect();
    parts[index] = value.into();
    parts.join(".")
}

#[test]
fn a_malformed_or_tampered_cursor_is_refused() {
    let (_dir, _path, mut store, inc) = booted();
    let a = open(&mut store, inc, 1);
    for _ in 0..3 {
        turn(&mut store, inc, &a);
    }
    let good_turn = store
        .session_turns_page(&a, None, 1)
        .unwrap()
        .cursor
        .unwrap();
    let good_event = store
        .session_events_page(&a, None, 1)
        .unwrap()
        .cursor
        .unwrap();
    assert!(store.session_turns_page(&a, Some(&good_turn), 1).is_ok());
    assert!(store.session_events_page(&a, Some(&good_event), 1).is_ok());
    let flip = |s: &str| {
        let last = s.chars().last().unwrap();
        let swapped = if last == '0' { '1' } else { '0' };
        format!("{}{swapped}", &s[..s.len() - 1])
    };
    for bad in [
        String::new(),
        "garbage".into(),
        "t1".into(),
        with_field(&good_turn, 0, "t2"),
        with_field(&good_turn, 1, "ABC"),
        with_field(&good_turn, 3, "0"),
        with_field(&good_turn, 3, "-1"),
        with_field(&good_turn, 3, "01"),
        with_field(&good_turn, 2, "00"),
        with_field(&good_turn, 4, "abc"),
        format!("{good_turn}.1"),
    ] {
        assert!(
            is_cursor(&turn_problem(&store, &a, &bad), CursorProblem::Bad),
            "{bad:?}"
        );
    }
    for bad in [
        String::new(),
        with_field(&good_event, 0, "c2"),
        with_field(&good_event, 2, "00"),
        with_field(&good_event, 3, "0"),
        with_field(
            &good_event,
            3,
            &format!("0{}", good_event.split('.').nth(3).unwrap()),
        ),
        with_field(&good_event, 4, "xyz"),
    ] {
        assert!(
            is_cursor(&event_problem(&store, &a, &bad), CursorProblem::Bad),
            "{bad:?}"
        );
    }
    // Well formed, but altered: another turn, another check, another
    // generation, a turn past the last; a seq past the head or a hash
    // the log doesn't hold.
    for bad in [
        with_field(&good_turn, 3, "2"),
        with_field(&good_turn, 3, "9"),
        flip(&good_turn),
        with_field(&good_turn, 2, "7"),
    ] {
        assert!(
            is_cursor(&turn_problem(&store, &a, &bad), CursorProblem::Reset),
            "{bad:?}"
        );
    }
    let seq: u64 = good_event.split('.').nth(3).unwrap().parse().unwrap();
    for bad in [
        flip(&good_event),
        with_field(&good_event, 3, &(seq + 1000).to_string()),
        with_field(&good_event, 2, "7"),
    ] {
        assert!(
            is_cursor(&event_problem(&store, &a, &bad), CursorProblem::Reset),
            "{bad:?}"
        );
    }
    // Another store's cursor.
    let foreign = "0123456789abcdef0123456789abcdef";
    assert!(is_cursor(
        &turn_problem(&store, &a, &with_field(&good_turn, 1, foreign)),
        CursorProblem::Foreign
    ));
    assert!(is_cursor(
        &event_problem(&store, &a, &with_field(&good_event, 1, foreign)),
        CursorProblem::Foreign
    ));
}

#[test]
fn rows_appended_after_a_page_come_on_the_next_page_exactly_once() {
    let (_dir, _path, mut store, inc) = booted();
    let (a, b) = (open(&mut store, inc, 1), open(&mut store, inc, 2));
    turn(&mut store, inc, &a);
    let (turns, turn_at) = all_turns(&store, &a, None, 2);
    let (events, event_at) = all_events(&store, &a, None, 2);
    assert_eq!(turns, [1]);
    // More of this session's, and another's in between.
    for _ in 0..3 {
        turn(&mut store, inc, &b);
        turn(&mut store, inc, &a);
    }
    let (new_turns, _) = all_turns(&store, &a, Some(turn_at), 2);
    assert_eq!(new_turns, [2, 3, 4]);
    let (new_events, last) = all_events(&store, &a, Some(event_at), 2);
    let mut joined = events.clone();
    joined.extend(&new_events);
    assert_eq!(joined, transitions(&store, &a));
    assert!(new_events.iter().all(|s| !events.contains(s)));
    // Nothing new: nothing again, preserving the canonical cursor verbatim.
    let again = store.session_events_page(&a, Some(&last), 2).unwrap();
    assert!(again.rows.is_empty());
    assert_eq!(again.cursor.as_deref(), Some(last.as_str()));
    // Non-canonical leading-zero event cursors are rejected (MINOR-4),
    // matching TurnCursor's canonical spelling check.
    let seq = last.split('.').nth(3).unwrap();
    let padded = with_field(&last, 3, &format!("0{seq}"));
    assert!(is_cursor(
        &event_problem(&store, &a, &padded),
        CursorProblem::Bad
    ));
    let padded_gen = with_field(&last, 2, "00");
    assert!(is_cursor(
        &event_problem(&store, &a, &padded_gen),
        CursorProblem::Bad
    ));
}

#[test]
fn a_cursor_outlives_the_process_that_read_it() {
    let (_dir, path, mut store, inc) = booted();
    let a = open(&mut store, inc, 1);
    turn(&mut store, inc, &a);
    turn(&mut store, inc, &a);
    let turns = store.session_turns_page(&a, None, 1).unwrap();
    let events = store.session_events_page(&a, None, 4).unwrap();
    drop(store);
    // A new open, as a new process makes, and a read-only one.
    let mut store = Store::open(&path, 60_000).unwrap();
    turn(&mut store, inc, &a);
    let next = store
        .session_turns_page(&a, turns.cursor.as_deref(), 10)
        .unwrap();
    assert_eq!(turns_of(&next), [2, 3]);
    drop(store);
    let reader = Store::open_read_only(&path).unwrap().expect("a store");
    let rest = reader
        .session_events_page(&a, events.cursor.as_deref(), MAX_PAGE)
        .unwrap();
    let mut joined = seqs_of(&events);
    joined.extend(seqs_of(&rest));
    assert_eq!(joined, transitions(&reader, &a));
}

/// A damaged log row that quotes the kind but isn't JSON stays out of the
/// session index, so building the index (as an open of a store from
/// before it does) never fails on it.
#[test]
fn a_damaged_row_never_fails_building_the_index() {
    let (_dir, path) = scratch();
    let store = Store::open(&path, 60_000).unwrap();
    store
        .conn
        .execute_batch(
            "DROP INDEX log_session_transitions_by_session;
             INSERT INTO log (seq, hash, record) VALUES
               ((SELECT max(seq) + 1 FROM log), 'damaged-1', '{\"kind\":\"session.transition\"'),
               ((SELECT max(seq) + 2 FROM log), 'damaged-2', '{\"kind\":\"log.import\"');",
        )
        .unwrap();
    store.conn.execute_batch(crate::store::SCHEMA).unwrap();
    let built: bool = store
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' \
             AND name = 'log_session_transitions_by_session')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(built);
}

/// Counts the SELECT statements prepared on `store`'s connection while
/// `read` runs. With no statement cache, a statement run once per row
/// (cached or not) is prepared once per row, so it is counted per row.
fn selects<T>(store: &Store, read: impl FnOnce(&Store) -> T) -> (usize, T) {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    store.conn.flush_prepared_statement_cache();
    store.conn.set_prepared_statement_cache_capacity(0);
    store
        .conn
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(ctx.action, AuthAction::Select) {
                seen.fetch_add(1, Ordering::Relaxed);
            }
            Authorization::Allow
        }))
        .unwrap();
    let out = read(store);
    store
        .conn
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    (count.load(Ordering::Relaxed), out)
}

#[test]
fn a_page_runs_the_same_few_statements_whatever_its_size() {
    let (_dir, _path, mut store, inc) = booted();
    let (a, b) = (open(&mut store, inc, 1), open(&mut store, inc, 2));
    for _ in 0..20 {
        turn(&mut store, inc, &a);
        turn(&mut store, inc, &b);
    }
    let (one, page) = selects(&store, |s| s.session_turns_page(&a, None, 1).unwrap());
    let (many, all) = selects(&store, |s| s.session_turns_page(&a, None, 50).unwrap());
    assert_eq!((page.rows.len(), all.rows.len()), (1, 20));
    assert_eq!(one, many, "turns: no statement per row");
    let at = page.cursor.clone();
    let (resumed, _) = selects(&store, |s| {
        s.session_turns_page(&a, at.as_deref(), 50).unwrap()
    });
    // The cursor's own lookup, and nothing more.
    assert_eq!(resumed, many + 1);
    assert!(many <= 12, "{many} statements for a turns page");

    let (one, page) = selects(&store, |s| s.session_events_page(&a, None, 1).unwrap());
    let (many, all) = selects(&store, |s| s.session_events_page(&a, None, 100).unwrap());
    assert_eq!((page.rows.len(), all.rows.len()), (1, 61));
    assert_eq!(one, many, "events: no statement per row");
    let at = page.cursor.clone();
    let (resumed, _) = selects(&store, |s| {
        s.session_events_page(&a, at.as_deref(), 100).unwrap()
    });
    assert!(resumed <= many + 2, "{resumed} vs {many}");
    assert!(many <= 12, "{many} statements for an events page");
}

fn plan(store: &Store, sql: &str) -> String {
    let mut stmt = store
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap();
    stmt.query_map(params!["x", 0, 10], |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .join("; ")
}

#[test]
fn each_page_seeks_an_index() {
    let (_dir, _path, mut store, inc) = booted();
    open(&mut store, inc, 1);
    let events = plan(&store, EVENTS_PAGE);
    assert!(
        events.contains("USING INDEX log_session_transitions_by_session"),
        "{events}"
    );
    assert!(!events.contains("TEMP B-TREE"), "{events}");
    let imports = {
        let mut stmt = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {IMPORT_MARKERS}"))
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join("; ")
    };
    assert!(
        imports.contains("USING INDEX log_session_transitions_by_session"),
        "{imports}"
    );
    assert!(!imports.contains("TEMP B-TREE"), "{imports}");
    let turns = plan(&store, &turns_page());
    assert!(turns.contains("USING PRIMARY KEY"), "{turns}");
    assert!(!turns.contains("TEMP B-TREE"), "{turns}");
    // Unindexed store: bounded scan seeks the log primary key with no sort.
    store
        .conn
        .execute_batch("DROP INDEX log_session_transitions_by_session;")
        .unwrap();
    let unindexed = plan(&store, EVENTS_PAGE_UNINDEXED);
    assert!(
        unindexed.contains("USING INTEGER PRIMARY KEY"),
        "{unindexed}"
    );
    assert!(!unindexed.contains("TEMP B-TREE"), "{unindexed}");
}

/// Appends `n` sealed `kind` log records with `body` in one transaction,
/// advancing `meta.log_head` so the store remains chain-consistent.
fn append_bulk_records(store: &Store, kind: &str, body: Map<String, Value>, n: usize) {
    let tx = store.conn.unchecked_transaction().unwrap();
    let (mut seq, mut hash) = crate::log::head(&tx).unwrap().unwrap();
    for _ in 0..n {
        let record = Record::next(
            Some((seq, hash.as_str())),
            1_700_000_000_000,
            "bulk",
            kind,
            Vec::new(),
            body.clone(),
        );
        let (text, sealed) = record.seal().unwrap();
        seq = record.seq;
        hash = sealed;
        tx.execute(
            "INSERT INTO log (seq, hash, record) VALUES (?1, ?2, ?3)",
            params![i(seq), hash, text],
        )
        .unwrap();
    }
    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('log_head', ?1)",
        [format!("{seq} {hash}")],
    )
    .unwrap();
    tx.commit().unwrap();
}

fn vm_steps(store: &Store, sql: &str, p1: &str, p2: i64, p3: i64) -> i32 {
    let mut stmt = store.conn.prepare(sql).unwrap();
    let mut rows = stmt.query(params![p1, p2, p3]).unwrap();
    while rows.next().unwrap().is_some() {}
    drop(rows);
    stmt.get_status(rusqlite::StatementStatus::VmStep)
}

/// Imported transitions covered by `log.import` must never leak
/// into local session event pages, and their cursors must be refused on
/// resume (both indexed and unindexed read-only).
#[test]
fn imported_transitions_are_excluded_from_pages_and_cursors() {
    let (_dir, path, mut store, inc) = booted();
    let a = open(&mut store, inc, 1);
    turn(&mut store, inc, &a);
    let local_before = all_events(&store, &a, None, 10).0;
    assert_eq!(local_before.len(), 4);

    // Import two transitions for session `a`, including a forged `closed`.
    let mut closed_body = Map::new();
    closed_body.insert("session".into(), a.clone().into());
    closed_body.insert("type".into(), "worker".into());
    closed_body.insert("owner".into(), "managed".into());
    closed_body.insert("from".into(), "waiting".into());
    closed_body.insert("to".into(), "closed".into());
    closed_body.insert("incarnation".into(), inc.into());
    closed_body.insert("turn".into(), 1u64.into());
    let imported = vec![
        crate::log::Imported {
            ts_ms: 25,
            actor: "import-src".into(),
            kind: TRANSITION.into(),
            subject: vec![format!("session:{a}")],
            body: closed_body.clone(),
        },
        crate::log::Imported {
            ts_ms: 26,
            actor: "import-src".into(),
            kind: TRANSITION.into(),
            subject: vec![format!("session:{a}")],
            body: closed_body,
        },
    ];
    let outcome = store
        .import_records("imp-session-pages", &imported)
        .unwrap();
    assert_eq!(outcome.appended, 3, "marker + 2 imported transitions");
    let imported_cursor = crate::events::head(&path).unwrap();

    // Append another local turn after the import span.
    turn(&mut store, inc, &a);
    let expected_local_len = local_before.len() + 3;

    // Indexed reads exclude imported transitions and refuse imported cursors.
    for limit in [1, 2, 10] {
        let (got, last) = all_events(&store, &a, None, limit);
        assert_eq!(got.len(), expected_local_len, "indexed limit {limit}");
        let page = store.session_events_page(&a, None, MAX_PAGE).unwrap();
        assert!(
            page.rows.iter().all(|r| r.kind != "mdkg.session.closed"),
            "imported closed transition leaked"
        );
        let empty = store.session_events_page(&a, Some(&last), 1).unwrap();
        assert!(empty.rows.is_empty() && !empty.more);
    }
    assert!(matches!(
        event_problem(&store, &a, &imported_cursor),
        PageError::NotAnEvent
    ));

    // Unindexed read-only store enforces the exact same exclusion.
    store
        .conn
        .execute_batch("DROP INDEX log_session_transitions_by_session;")
        .unwrap();
    drop(store);
    let reader = Store::open_read_only(&path).unwrap().expect("a store");
    for limit in [1, 2, 10] {
        let (got, _) = all_events(&reader, &a, None, limit);
        assert_eq!(got.len(), expected_local_len, "unindexed limit {limit}");
    }
    let page = reader.session_events_page(&a, None, MAX_PAGE).unwrap();
    assert!(
        page.rows.iter().all(|r| r.kind != "mdkg.session.closed"),
        "unindexed read leaked imported closed transition"
    );
    assert!(matches!(
        event_problem(&reader, &a, &imported_cursor),
        PageError::NotAnEvent
    ));
}

/// `queue.transition` records that contain `"session.transition"`
/// in their body and share the same `body.session` must not enter
/// `log_session_transitions_by_session`.
#[test]
fn unrelated_queue_transitions_quoting_kind_are_excluded_from_the_index() {
    let (_dir, _path, mut store, inc) = booted();
    let a = open(&mut store, inc, 1);
    turn(&mut store, inc, &a);
    let (seqs, last) = all_events(&store, &a, None, 10);
    let last_seq = *seqs.last().unwrap() as i64;

    let mut qbody = Map::new();
    qbody.insert("item".into(), "item-1".into());
    qbody.insert("kind".into(), TRANSITION.into());
    qbody.insert("session".into(), a.clone().into());
    qbody.insert("to".into(), "claimed".into());
    append_bulk_records(&store, "queue.transition", qbody, 5_000);

    let steps = vm_steps(&store, EVENTS_PAGE, &a, last_seq, 2);
    assert!(
        steps < 200,
        "partial index admitted unrelated queue.transition rows ({steps} VM steps)"
    );
    let empty = store.session_events_page(&a, Some(&last), 1).unwrap();
    assert!(empty.rows.is_empty() && !empty.more);
    assert_eq!(empty.cursor.as_deref(), Some(last.as_str()));
}

/// On an unindexed read-only store without `log_session_transitions_by_session`,
/// `session_events_page` uses a bounded index-free path: small tails finish
/// cleanly, and long unrelated tails fail closed at `UNINDEXED_SCAN_LIMIT`
/// with constant VM work regardless of tail length.
#[test]
fn unindexed_read_only_empty_resumed_page_is_bounded_against_long_tail() {
    let (_dir, path, mut store, inc) = booted();
    let a = open(&mut store, inc, 1);
    turn(&mut store, inc, &a);
    let (seqs, last) = all_events(&store, &a, None, 10);
    let last_seq = *seqs.last().unwrap() as i64;

    store
        .conn
        .execute_batch("DROP INDEX log_session_transitions_by_session;")
        .unwrap();
    drop(store);

    // Zero tail (`from == head.seq`): succeeds with zero log rows scanned.
    let reader = Store::open_read_only(&path).unwrap().expect("a store");
    let at_head = reader.session_events_page(&a, Some(&last), 1).unwrap();
    assert!(at_head.rows.is_empty() && !at_head.more);
    assert_eq!(at_head.cursor.as_deref(), Some(last.as_str()));
    drop(reader);

    // Short unrelated tail (`<= UNINDEXED_SCAN_LIMIT`): succeeds within bound.
    let mut other_body = Map::new();
    other_body.insert("session".into(), "other-session".into());
    other_body.insert("to".into(), "waiting".into());
    let conn = Store::open(&path, 60_000).unwrap();
    conn.conn
        .execute_batch("DROP INDEX log_session_transitions_by_session;")
        .unwrap();
    append_bulk_records(&conn, TRANSITION, other_body.clone(), 50);
    drop(conn);

    let reader = Store::open_read_only(&path).unwrap().expect("a store");
    let short = reader.session_events_page(&a, Some(&last), 1).unwrap();
    assert!(short.rows.is_empty() && !short.more);
    assert_eq!(short.cursor.as_deref(), Some(last.as_str()));
    drop(reader);

    // Long unrelated tail (6,000 rows, then 12,000 rows): fails closed at
    // `UNINDEXED_SCAN_LIMIT` and runs the exact same bounded VM steps.
    let conn = Store::open(&path, 60_000).unwrap();
    conn.conn
        .execute_batch("DROP INDEX log_session_transitions_by_session;")
        .unwrap();
    append_bulk_records(&conn, TRANSITION, other_body.clone(), 6_000);
    drop(conn);

    let reader = Store::open_read_only(&path).unwrap().expect("a store");
    let err = reader.session_events_page(&a, Some(&last), 1).unwrap_err();
    assert!(
        matches!(
            err,
            PageError::IndexRequired { scanned, remaining }
            if scanned == UNINDEXED_SCAN_LIMIT && remaining > 0
        ),
        "expected IndexRequired, got {err:?}"
    );
    let steps_6k = vm_steps(
        &reader,
        EVENTS_PAGE_UNINDEXED,
        &a,
        last_seq,
        last_seq + UNINDEXED_SCAN_LIMIT as i64,
    );
    drop(reader);

    let conn = Store::open(&path, 60_000).unwrap();
    conn.conn
        .execute_batch("DROP INDEX log_session_transitions_by_session;")
        .unwrap();
    append_bulk_records(&conn, TRANSITION, other_body, 6_000);
    drop(conn);

    let reader = Store::open_read_only(&path).unwrap().expect("a store");
    let err = reader.session_events_page(&a, Some(&last), 1).unwrap_err();
    assert!(matches!(
        err,
        PageError::IndexRequired { scanned, .. } if scanned == UNINDEXED_SCAN_LIMIT
    ));
    let steps_12k = vm_steps(
        &reader,
        EVENTS_PAGE_UNINDEXED,
        &a,
        last_seq,
        last_seq + UNINDEXED_SCAN_LIMIT as i64,
    );
    assert_eq!(
        steps_6k, steps_12k,
        "unindexed scan work must not grow with unrelated tail length"
    );
    drop(reader);

    // One writable open builds the index; read-only resume then succeeds in O(log N).
    let writer = Store::open(&path, 60_000).unwrap();
    drop(writer);
    let reader = Store::open_read_only(&path).unwrap().expect("a store");
    let indexed = reader.session_events_page(&a, Some(&last), 1).unwrap();
    assert!(indexed.rows.is_empty() && !indexed.more);
    let indexed_steps = vm_steps(&reader, EVENTS_PAGE, &a, last_seq, 2);
    assert!(
        indexed_steps < 200,
        "indexed empty resume should take ~50 VM steps, got {indexed_steps}"
    );
}

/// MINOR-5: Resume must verify the record's sealed hash, not trust the
/// stored `hash` column alone when the `record` text has been tampered with.
#[test]
fn resume_refuses_damaged_record_text_with_intact_hash_column() {
    let (_dir, path, mut store, inc) = booted();
    let a = open(&mut store, inc, 1);
    turn(&mut store, inc, &a);
    let page = store.session_events_page(&a, None, 1).unwrap();
    let cursor = page.cursor.clone().unwrap();
    let seq = page.rows[0].seq;

    let original: String = store
        .conn
        .query_row("SELECT record FROM log WHERE seq = ?1", [i(seq)], |r| {
            r.get(0)
        })
        .unwrap();
    let mut tampered: Value = serde_json::from_str(&original).unwrap();
    tampered["actor"] = Value::String("tampered-actor".into());
    let tampered_text = serde_json::to_string(&tampered).unwrap();
    assert_ne!(tampered_text, original);
    // Alter `record` text while leaving the stored `hash` column untouched.
    store
        .conn
        .execute(
            "UPDATE log SET record = ?1 WHERE seq = ?2",
            params![tampered_text, i(seq)],
        )
        .unwrap();

    assert!(matches!(
        event_problem(&store, &a, &cursor),
        PageError::Store(StoreError::Log(_))
    ));

    // Unindexed read-only path must refuse damaged cursor text too.
    store
        .conn
        .execute_batch("DROP INDEX log_session_transitions_by_session;")
        .unwrap();
    drop(store);
    let reader = Store::open_read_only(&path).unwrap().expect("a store");
    assert!(matches!(
        event_problem(&reader, &a, &cursor),
        PageError::Store(StoreError::Log(_))
    ));
}
