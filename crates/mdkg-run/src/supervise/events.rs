//! Supervisor lifecycle events: each transition a supervisor makes
//! (started, an agent idle or in a turn, a turn ended or refused at
//! admission, a fault, a drain, an exit, stopped), one record each on the
//! coordinator's log, so a reader replays them from a cursor instead of
//! polling status. The event stream (`msg watch`, the in-process
//! subscription) carries the same records as `mdkg.supervisor.<kind>`, and
//! `agents events` reads them here: one log, no second copy.
//!
//! - Each event names its supervisor (the id a re-exec keeps) and its
//!   incarnation (a UUIDv7 per process image), with a revision that
//!   counts up within the incarnation.
//! - Reasons are diagnostic codes only, never messages or values.
//! - A supervisor killed outright writes nothing more. The next supervisor
//!   to start removes its stale record and appends `vanished`: observed,
//!   not recorded by the one that ended.
//! - Which incarnations are open (started, with no end yet), and which of
//!   those still run, comes from the supervisors' registry records, never
//!   from a scan of the log.
//! - An append waits briefly for the store's write lock
//!   ([`mdkg_api::events::lifecycle::APPEND_WAIT`]). A busy or unreadable
//!   store leaves the transition unrecorded, with a warning ([`warn`]);
//!   the supervisor goes on and no turn waits longer than that. The
//!   append rings the store's watchers, so a reader waits on the store's
//!   doorbell ([`doorbell`]) instead of polling.
//! - A page's cursor is the event stream's (`c1.<store>.<generation>.<seq>.<hash>`):
//!   one from another store, or from before a restore, reads as a reset.
//!   The log is never pruned, so there are no gaps.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use mdkg_api::events::lifecycle;
use mdkg_api::events::{CursorProblem, ReadError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use mdkg_session::RunError;

const SCHEMA: &str = "mdkg.run.supervisor_event.v2";

/// The most events one read returns.
pub const MAX_PAGE: usize = lifecycle::MAX_PAGE;

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The supervisor started, or a re-exec's new image took over
    /// (`reason: re_exec`).
    Started,
    /// An agent waits for mail.
    Idle,
    /// An agent's turn started.
    TurnStarted,
    /// An agent's turn ended; `reason` is the failure's code and `cause`
    /// its class, if it failed.
    TurnEnded,
    /// An agent's wake was refused at admission; `reason` is the code.
    Refused,
    /// An agent's worker failed, which stops the supervisor; `reason` is
    /// the code.
    Faulted,
    /// A drain began: `agents stop` asked for one (`agent` set, `reason:
    /// requested`, or `requested_now` for `--now`, which interrupts the
    /// turn in flight; recorded by the stop when it asks, so with no
    /// incarnation), or the supervisor finishes its turns before it ends
    /// (no `agent`; `reason`: `signal`, `restart`).
    Draining,
    /// The supervisor let go of an agent; `reason` is why (`cap`,
    /// `manual`, `mode_changed`, `once`, `drained`, `signal`, `failed:<code>`).
    Exited,
    /// An agent was drained (`agent` set), or the supervisor ended cleanly
    /// (no `agent`).
    Stopped,
    /// Another supervisor found this one gone without a recorded stop: it
    /// was killed or crashed. Observed, so it has no incarnation.
    Vanished,
    /// An agent's failed turn runs again at `retry_at_ms` (`retry:
    /// backoff`); `reason` is the failed turn's cause, and `narrow_scope`
    /// when the retry's turn is told to narrow its scope.
    RetryScheduled,
    /// An agent's turn failed on a context or memory limit again after a
    /// narrowed retry, so it won't retry on its own; `reason` is the cause.
    NeedsPerson,
    /// The supervisor found the graph checkout frozen by a graph writer
    /// mid-commit and waited for it before starting; `reason` is the
    /// whole seconds waited.
    SyncWaited,
    /// A re-execed supervisor found the graph checkout still frozen at its
    /// bound (`coordination.agents.sync_lock_wait_s`) and ended; `reason`
    /// is the freeze's code.
    SyncFailed,
}

/// One transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Event {
    pub schema: String,
    /// Its place in the coordinator's log: climbing, with gaps where
    /// other records sit between.
    pub seq: u64,
    /// When it was recorded, in ms since the epoch.
    pub at_ms: u64,
    pub event: Kind,
    /// The supervisor's id, which a re-exec keeps.
    pub supervisor_id: String,
    /// The process image that recorded it; none on what another process
    /// records about it (`vanished`, and `agents stop`'s `draining`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    /// Counts up from 1 within the incarnation, in the log's order; none
    /// when there's no incarnation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// The supervisor's process id.
    pub pid: u32,
    /// Its start time as `ps` prints it, so a reused pid isn't mistaken
    /// for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_started_at: Option<String>,
    /// The agent it's about; none for the supervisor as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The turn's number for the agent, where it's known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    /// The turn's id, minted by the supervisor before the turn starts. On
    /// `turn_ended` only when admission indexed the turn under it, so the
    /// agent's turn index and its `/v1/agents/<agent>/turns/<id>` resource
    /// name it; on `turn_started` always, and that id may never be
    /// admitted (mail all set aside, a refusal, a lease another holds),
    /// in which case its end, or the next `idle`, names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// A diagnostic code, never a message or a value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// A failed turn's class (`turn_ended`): `cap`, `context`, `oom`,
    /// `network`, `provider_5xx`, `timeout`, `tool`, `auth`, `stopped` or
    /// `unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<mdkg_session::cause::Cause>,
    /// When a scheduled retry runs (`retry_scheduled`), in ms since the
    /// epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
}

/// What a caller records; the log fills in the rest.
#[derive(Debug, Clone, Default)]
pub struct Note<'a> {
    pub agent: Option<&'a str>,
    pub turn: Option<u64>,
    pub turn_id: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub cause: Option<mdkg_session::cause::Cause>,
    pub retry_at_ms: Option<u64>,
}

/// The event a turn's end makes: `refused` when admission refused it,
/// else `turn_ended`, with its failure's code. `number` is the turn its
/// start named.
pub fn turn_end(
    result: &Result<crate::turn::TurnReport, RunError>,
    number: u64,
) -> (Kind, Option<u64>, Option<&str>) {
    match result {
        Ok(report) => (Kind::TurnEnded, report.turn.or(Some(number)), None),
        Err(e) if crate::fault::admission_refusal(&e.code) => {
            (Kind::Refused, Some(number), Some(e.code.as_str()))
        }
        Err(e) => (Kind::TurnEnded, Some(number), Some(e.code.as_str())),
    }
}

/// A turn's end as its lifecycle event records it: [`turn_end`], with a
/// failed turn's class and the turn's id, `turn_id`, which its start named.
pub fn turn_end_note<'a>(
    result: &'a Result<crate::turn::TurnReport, RunError>,
    number: u64,
    turn_id: Option<&'a str>,
) -> (Kind, Note<'a>) {
    let (kind, turn, reason) = turn_end(result, number);
    let cause = match (kind, result) {
        (Kind::TurnEnded, Err(e)) => Some(mdkg_session::cause::of(e)),
        _ => None,
    };
    (
        kind,
        Note {
            agent: None,
            turn,
            turn_id,
            reason,
            cause,
            retry_at_ms: None,
        },
    )
}

/// This process image's incarnation: a UUIDv7, the same for every event
/// it records and in its registry record.
pub fn incarnation() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::now_v7().to_string())
}

fn own_started_at() -> Option<String> {
    static AT: OnceLock<Option<String>> = OnceLock::new();
    AT.get_or_init(|| {
        mdkg_session::host::started(std::process::id())
            .ok()
            .flatten()
    })
    .clone()
}

static REVISION: AtomicU64 = AtomicU64::new(0);

/// Records `kind` for this process's supervisor `supervisor_id`.
pub fn record(
    run_dir: &Path,
    supervisor_id: &str,
    kind: Kind,
    note: Note<'_>,
) -> Result<(), RunError> {
    append(
        run_dir,
        Event {
            schema: SCHEMA.into(),
            seq: 0,
            at_ms: 0,
            event: kind,
            supervisor_id: supervisor_id.into(),
            incarnation: Some(incarnation().into()),
            // Taken under the store's write lock, so revisions climb in
            // log order.
            revision: None,
            pid: std::process::id(),
            pid_started_at: own_started_at(),
            agent: note.agent.map(str::to_string),
            turn: note.turn,
            turn_id: note.turn_id.map(str::to_string),
            reason: note.reason.map(str::to_string),
            cause: note.cause,
            retry_at_ms: note.retry_at_ms,
        },
    )
}

/// Records that supervisor `supervisor_id` (process `pid`, started at
/// `pid_started_at`) was found gone with no recorded stop.
pub fn record_vanished(
    run_dir: &Path,
    supervisor_id: &str,
    pid: u32,
    pid_started_at: Option<String>,
) -> Result<(), RunError> {
    record_about(
        run_dir,
        Kind::Vanished,
        supervisor_id,
        pid,
        pid_started_at,
        Note::default(),
    )
}

/// Records `kind` about another process's supervisor `supervisor_id`
/// (process `pid`, started at `pid_started_at`): `vanished`, or the
/// `draining` that `agents stop` asks for, when it asks. Not the
/// supervisor's own, so it has no incarnation or revision.
pub fn record_about(
    run_dir: &Path,
    kind: Kind,
    supervisor_id: &str,
    pid: u32,
    pid_started_at: Option<String>,
    note: Note<'_>,
) -> Result<(), RunError> {
    append(
        run_dir,
        Event {
            schema: SCHEMA.into(),
            seq: 0,
            at_ms: 0,
            event: kind,
            supervisor_id: supervisor_id.into(),
            incarnation: None,
            revision: None,
            pid,
            pid_started_at,
            agent: note.agent.map(str::to_string),
            turn: note.turn,
            turn_id: note.turn_id.map(str::to_string),
            reason: note.reason.map(str::to_string),
            cause: note.cause,
            retry_at_ms: note.retry_at_ms,
        },
    )
}

/// Records are for readers: a failure to write one is a warning, never
/// the supervisor's exit code.
pub fn warn(result: Result<(), RunError>) {
    if let Err(e) = result {
        eprintln!(
            "warning: can't record a supervisor event: {}",
            mdkg_session::digest::terminal_safe(&e.message)
        );
    }
}

/// The coordinator store beside `run_dir` (`<git common dir>/mdkg/run`,
/// [`mdkg_session::state::run_dir`]).
/// A folder of any other shape has none: nothing is written outside it.
fn store_of(run_dir: &Path) -> Result<PathBuf, RunError> {
    let mdkg = run_dir
        .parent()
        .filter(|_| run_dir.file_name().is_some_and(|n| n == "run"))
        .filter(|m| m.file_name().is_some_and(|n| n == "mdkg"));
    mdkg.and_then(Path::parent)
        .map(mdkg_api::store::store_in)
        .ok_or_else(|| {
            RunError::failure(
                "coord.store_failed",
                "the run folder has no coordinator store beside it",
            )
        })
}

fn store_failed(e: impl std::fmt::Display) -> RunError {
    RunError::failure("coord.store_failed", e.to_string())
}

fn append(run_dir: &Path, event: Event) -> Result<(), RunError> {
    if mdkg_api::store::store_writes_forbidden() {
        return Ok(());
    }
    let store = store_of(run_dir)?;
    let mut subject = vec![format!("supervisor:{}", event.supervisor_id)];
    if let Some(agent) = &event.agent {
        subject.push(format!("agent:{agent}"));
    }
    // The body, and its revision, are made once the store's write lock is
    // held: revisions climb in the log's order with no lock of this
    // process's, so each append waits for the store on its own.
    let body = move || {
        let mut event = event;
        if event.incarnation.is_some() {
            event.revision = Some(REVISION.fetch_add(1, Ordering::SeqCst) + 1);
        }
        let mut body = match serde_json::to_value(&event) {
            Ok(Value::Object(body)) => body,
            _ => serde_json::Map::new(),
        };
        // The log's own record holds these.
        for key in ["schema", "seq", "at_ms"] {
            body.remove(key);
        }
        body
    };
    lifecycle::append(&store, subject, body).map_err(store_failed)?;
    Ok(())
}

/// What a reader arms the doorbell for to wait on events: the coordinator
/// store, whose watchers every append rings.
pub fn doorbell(run_dir: &Path) -> Result<PathBuf, RunError> {
    store_of(run_dir)
}

/// A supervisor with a registry record: started, and with no end
/// recorded yet (no `stopped`, and no `vanished` recorded by the next
/// supervisor to start).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Open {
    pub supervisor_id: String,
    /// Its process image; none for an older build's record.
    pub incarnation: Option<String>,
    pub pid: u32,
    /// When this process image started, in ms since the epoch.
    pub since_ms: u64,
    /// Whether its supervisor is running now. `false`: it's gone with no
    /// recorded end (killed, or it crashed), and no later supervisor has
    /// recorded it `vanished` yet.
    pub live: bool,
}

/// One read of the events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Page {
    /// Events after the cursor, oldest first.
    pub events: Vec<Event>,
    /// Pass as `--after` to read on from here: the event stream's cursor.
    /// Null while there's no coordinator store.
    pub cursor: Option<String>,
    /// The cursor named another store, or one from before a restore:
    /// events are read from the start.
    pub reset: bool,
    /// More events follow this page.
    pub more: bool,
    /// Supervisors started and not ended, live or not.
    pub open: Vec<Open>,
    /// Records that don't read as events (a newer build's kind), left out.
    pub skipped: u64,
}

/// Events after `after` (from the start when none), at most `limit`
/// (capped at [`MAX_PAGE`]). Reads only: nothing is written or
/// reconciled.
pub fn read(run_dir: &Path, after: Option<&str>, limit: usize) -> Result<Page, RunError> {
    let store = store_of(run_dir)?;
    // A cursor an older build gave (`<log id>.<seq>`, its own log's) names
    // a log that's gone: it reads as a reset, from the start, as a cursor
    // from another store does.
    let older = after.filter(|a| older_cursor(a));
    let after = if older.is_some() { None } else { after };
    let page = lifecycle::read(&store, after, limit).map_err(|e| match e {
        ReadError::Cursor {
            problem: CursorProblem::Bad,
            ..
        } => RunError::usage(
            "usage.invalid_arguments",
            "a cursor is one a page's `cursor` gave",
        ),
        ReadError::Cursor { problem, .. } => store_failed(format!("cursor: {problem:?}")),
        ReadError::Store(e) => store_failed(e),
    })?;
    let mut skipped = 0;
    let events = page
        .rows
        .into_iter()
        .filter_map(|row| {
            let mut body = row.body;
            body.insert("schema".into(), SCHEMA.into());
            body.insert("seq".into(), row.seq.into());
            body.insert("at_ms".into(), row.at_ms.into());
            let event = serde_json::from_value::<Event>(Value::Object(body)).ok();
            if event.is_none() {
                skipped += 1;
            }
            event
        })
        .collect();
    Ok(Page {
        events,
        cursor: page.cursor,
        reset: page.reset || older.is_some(),
        more: page.more,
        open: open(run_dir),
        skipped,
    })
}

/// Whether `cursor` is one an older build's own log gave: a UUID, a dot
/// and a number.
fn older_cursor(cursor: &str) -> bool {
    cursor.rsplit_once('.').is_some_and(|(id, seq)| {
        uuid::Uuid::parse_str(id).is_ok()
            && !seq.is_empty()
            && seq.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The supervisors the registry holds a record of, oldest first.
fn open(run_dir: &Path) -> Vec<Open> {
    let (found, _) = super::registry::list(run_dir).unwrap_or_default();
    let mut open: Vec<Open> = found
        .into_iter()
        .map(|f| Open {
            since_ms: f.record.build_since_ms.unwrap_or(f.record.started_ms),
            supervisor_id: f.record.supervisor_id,
            incarnation: f.record.incarnation,
            pid: f.record.pid,
            live: f.live,
        })
        .collect();
    open.sort_by_key(|o| o.since_ms);
    open
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run folder under `/tmp`, short enough for a socket's path (at
    /// most 103 bytes), where the system's temp folder may not be, with
    /// the coordinator store beside it.
    struct Short(PathBuf);

    impl Short {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let path = PathBuf::from("/tmp").join(format!("mdkg-ev-{}", &id[id.len() - 10..]));
            std::fs::create_dir_all(path.join("common/mdkg/run")).expect("scratch");
            Self(path)
        }

        fn run_dir(&self) -> PathBuf {
            self.0.join("common/mdkg/run")
        }
    }

    impl Drop for Short {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn kinds(page: &Page) -> Vec<Kind> {
        page.events.iter().map(|e| e.event).collect()
    }

    #[test]
    fn an_append_rings_a_waiter_armed_on_the_store() {
        use mdkg_api::wake::{Waiter, Woke};
        use std::time::{Duration, Instant};
        let short = Short::new();
        let run = short.run_dir();
        record(&run, "sup", Kind::Started, Note::default()).expect("started");
        let bell = doorbell(&run).expect("doorbell");
        assert_eq!(bell, short.0.join("common/mdkg/coord.sqlite"));
        let mut waiter = Waiter::arm(&bell);
        assert!(!waiter.polls(), "{:?}", waiter.take_notes());
        let quiet = waiter.wait(Instant::now() + Duration::from_millis(200), None);
        assert_eq!(quiet, Woke::Deadline, "nothing appended, nothing rang");
        record(&run, "sup", Kind::Idle, Note::default()).expect("idle");
        let started = Instant::now();
        let woke = waiter.wait(Instant::now() + Duration::from_secs(10), None);
        assert_eq!(woke, Woke::Rung);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(read(&run, None, 10).expect("read").events.len(), 2);
    }

    /// A failed turn's `turn_ended` carries its class; a good one's and a
    /// refusal's carry none.
    #[test]
    fn a_failed_turns_end_records_its_cause() {
        use mdkg_session::cause::Cause;
        let short = Short::new();
        let run = short.run_dir();
        let failed: Result<crate::turn::TurnReport, RunError> = Err(RunError::failure(
            mdkg_session::error::CODE_AGENT_FAILED,
            "the agent exited with exit status: 1",
        )
        .with_cause(Cause::Network));
        let (kind, note) = turn_end_note(&failed, 4, Some("t-4"));
        assert_eq!(kind, Kind::TurnEnded);
        assert_eq!(note.cause, Some(Cause::Network));
        record(&run, "sup", kind, note).expect("turn ended");
        // An error with no class of its own takes its code's.
        let login: Result<crate::turn::TurnReport, RunError> = Err(RunError::failure(
            mdkg_session::error::CODE_LOGIN_REQUIRED,
            "not signed in",
        ));
        let (kind, note) = turn_end_note(&login, 5, Some("t-5"));
        assert_eq!(note.cause, Some(Cause::Auth));
        record(&run, "sup", kind, note).expect("turn ended");
        let page = read(&run, None, 10).expect("read");
        let causes: Vec<_> = page.events.iter().map(|e| e.cause).collect();
        assert_eq!(causes, [Some(Cause::Network), Some(Cause::Auth)]);
        let ids: Vec<_> = page.events.iter().map(|e| e.turn_id.as_deref()).collect();
        assert_eq!(ids, [Some("t-4"), Some("t-5")]);
        let refused: Result<crate::turn::TurnReport, RunError> = Err(RunError::failure(
            mdkg_session::error::CODE_CWD_OUTSIDE,
            "the agent's folder is outside the worktrees",
        ));
        let (kind, note) = turn_end_note(&refused, 6, Some("t-6"));
        assert_eq!((kind, note.cause), (Kind::Refused, None));
    }

    #[test]
    fn events_replay_from_a_cursor_in_order() {
        let short = Short::new();
        let run = short.run_dir();
        let none = read(&run, None, 10).expect("read");
        assert!(none.cursor.is_none() && none.events.is_empty());
        record(&run, "sup", Kind::Started, Note::default()).expect("started");
        let agent = Note {
            agent: Some("worker"),
            ..Note::default()
        };
        record(&run, "sup", Kind::Idle, agent.clone()).expect("idle");
        record(
            &run,
            "sup",
            Kind::TurnStarted,
            Note {
                turn: Some(1),
                ..agent.clone()
            },
        )
        .expect("turn");
        let first = read(&run, None, 2).expect("read");
        assert_eq!(kinds(&first), [Kind::Started, Kind::Idle]);
        assert!(first.more);
        assert!(first.events[0].seq < first.events[1].seq);
        assert!(
            first
                .events
                .iter()
                .all(|e| e.schema == SCHEMA && e.at_ms > 0)
        );
        let revisions: Vec<Option<u64>> = first.events.iter().map(|e| e.revision).collect();
        assert!(revisions[0] < revisions[1], "{revisions:?}");
        assert_eq!(first.events[0].incarnation.as_deref(), Some(incarnation()));
        let next = read(&run, first.cursor.as_deref(), 10).expect("read");
        assert_eq!(kinds(&next), [Kind::TurnStarted]);
        assert_eq!(next.events[0].turn, Some(1));
        assert_eq!(next.events[0].agent.as_deref(), Some("worker"));
        assert!(!next.more && !next.reset);
        let again = read(&run, next.cursor.as_deref(), 10).expect("read");
        assert!(again.events.is_empty());
        assert_eq!(again.cursor, next.cursor);
        assert!(
            next.cursor.as_deref().is_some_and(|c| c.starts_with("c1.")),
            "{:?}",
            next.cursor
        );
    }

    #[test]
    fn a_cursor_from_another_store_reads_as_a_reset_and_a_bad_one_is_refused() {
        let short = Short::new();
        let run = short.run_dir();
        record(&run, "sup", Kind::Started, Note::default()).expect("started");
        let page = read(&run, None, 10).expect("read");
        std::fs::remove_dir_all(short.0.join("common/mdkg")).expect("remove the store");
        std::fs::create_dir_all(&run).expect("run dir");
        record(&run, "sup2", Kind::Started, Note::default()).expect("started");
        let after = read(&run, page.cursor.as_deref(), 10).expect("read");
        assert!(after.reset);
        assert_eq!(after.events.len(), 1);
        assert_eq!(after.events[0].supervisor_id, "sup2");
        let bad = read(&run, Some("not-a-cursor"), 10).expect_err("refused");
        assert_eq!(bad.code, "usage.invalid_arguments");
        // An older build's cursor names its own log, now gone: a reset.
        let older = format!("{}.42", uuid::Uuid::now_v7());
        let page = read(&run, Some(&older), 10).expect("read");
        assert!(page.reset, "{page:?}");
        assert_eq!(page.events.len(), 1);
    }

    #[test]
    fn a_vanished_supervisor_is_recorded_with_no_incarnation() {
        let short = Short::new();
        let run = short.run_dir();
        record_vanished(&run, "dead", 1, None).expect("vanished");
        let page = read(&run, None, 10).expect("read");
        let vanished = page.events.last().expect("vanished");
        assert_eq!(vanished.event, Kind::Vanished);
        assert!(vanished.incarnation.is_none() && vanished.revision.is_none());
        assert!(page.open.is_empty(), "no registry record, none open");
    }

    /// A store that won't take the write leaves the event unrecorded and
    /// says so, within the append's wait: the supervisor goes on.
    #[test]
    fn a_busy_store_leaves_the_event_unrecorded_within_the_wait() {
        let short = Short::new();
        let run = short.run_dir();
        record(&run, "sup", Kind::Started, Note::default()).expect("started");
        let store = doorbell(&run).expect("store");
        let mut holder = rusqlite::Connection::open(&store).expect("conn");
        let tx = holder
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("hold the write lock");
        let started = std::time::Instant::now();
        let busy = record(&run, "sup", Kind::Idle, Note::default());
        let waited = started.elapsed();
        let err = busy.expect_err("busy");
        assert_eq!(err.code, "coord.store_failed");
        assert!(waited < lifecycle::APPEND_WAIT * 5, "{waited:?}");
        warn(Err(err));
        drop(tx);
        record(&run, "sup", Kind::Stopped, Note::default()).expect("then it lands");
        let page = read(&run, None, 10).expect("read");
        assert_eq!(kinds(&page), [Kind::Started, Kind::Stopped]);
    }

    /// Callers on a busy store each wait for it on their own, at once,
    /// never one after another's wait: a turn that records waits at most
    /// the append's own wait, however many others record with it.
    #[test]
    fn busy_appends_wait_side_by_side_not_in_a_queue() {
        let short = Short::new();
        let run = short.run_dir();
        record(&run, "sup", Kind::Started, Note::default()).expect("started");
        let store = doorbell(&run).expect("store");
        let mut holder = rusqlite::Connection::open(&store).expect("conn");
        let tx = holder
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("hold the write lock");
        let started = std::time::Instant::now();
        let waits: Vec<std::time::Duration> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        let at = std::time::Instant::now();
                        let busy = record(&run, "sup", Kind::Idle, Note::default());
                        assert!(busy.is_err(), "the store is held");
                        at.elapsed()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().expect("thread"))
                .collect()
        });
        let all = started.elapsed();
        drop(tx);
        assert!(
            all < lifecycle::APPEND_WAIT * 2,
            "four busy appends took {all:?}: {waits:?}"
        );
        assert!(
            waits.iter().all(|w| *w < lifecycle::APPEND_WAIT * 2),
            "{waits:?}"
        );
        // None of them landed, and the next does.
        record(&run, "sup", Kind::Stopped, Note::default()).expect("then it lands");
        let page = read(&run, None, 10).expect("read");
        assert_eq!(kinds(&page), [Kind::Started, Kind::Stopped]);
    }

    #[test]
    fn revisions_climb_in_the_log_s_order_across_threads() {
        let short = Short::new();
        let run = short.run_dir();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..25 {
                        // This test checks the order of committed events. Under load,
                        // SQLite can refuse an append at the bounded lock wait.
                        for retries_left in (0..=4).rev() {
                            match record(&run, "sup", Kind::Idle, Note::default()) {
                                Ok(()) => break,
                                Err(err)
                                    if retries_left > 0
                                        && err.code == "coord.store_failed"
                                        && err.message.ends_with(
                                            "(bounded lock wait; SQLite does not report the lock holder)",
                                        ) =>
                                {
                                    continue;
                                }
                                Err(err) => panic!("record: {err:?}"),
                            }
                        }
                    }
                });
            }
        });
        let page = read(&run, None, MAX_PAGE).expect("read");
        assert_eq!(page.events.len(), 100);
        let revisions: Vec<u64> = page
            .events
            .iter()
            .map(|e| e.revision.expect("incarnation revision"))
            .collect();
        assert!(revisions.windows(2).all(|w| w[0] < w[1]), "{revisions:?}");
        let times: Vec<u64> = page.events.iter().map(|e| e.at_ms).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]), "{times:?}");
    }
}
