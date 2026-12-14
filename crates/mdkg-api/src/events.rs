//! The graph's API event stream, in process: a [`Subscription`] over the
//! store's event log, selected as `msg watch` selects (event types,
//! channels, one mailbox), that waits on the store's doorbell, so a host
//! follows the graph with no `msg watch` child and no timer.
//!
//! A watch can name itself ([`EventWatch::name`]): the store then keeps
//! how far it got, per actor, selection and name, and the watch resumes
//! after that position when it's opened again, so events written while no
//! watch ran are read then. The watcher moves the position itself, with
//! [`keep`], once it has handled an event: a position moved as events are
//! given would lose them to a watcher that stops before handling them, and
//! one moved by the watcher can only give an event again (at least once).
//! A new named watch keeps the head it starts from.
//!
//! A watch can select by agent ([`EventWatch::agent`]): the events that
//! name it as their subject (queue items for it or claimed by it, review
//! rounds it reviews or requested, its supervisor's moves) and the mail
//! delivered to its mailbox. [`wait`] blocks for the first such event
//! after a cursor (`events.wait`), the wake of an attached session.
//!
//! A watch that selects `mdkg.graph.head_changed` also follows the graph's
//! head ([`head`]): it gives one such event naming the head it starts
//! from, and one each time the head moves, read when the ref's files
//! change. Those are hints, as in `msg watch`: never kept in the log, so
//! a watch opened again announces the head it finds then, not the moves
//! it missed.
//!
//! A host opens it as `msg.watch`, through the registry; a named watch
//! there keeps each event's position once the next is asked for:
//!
//! ```ignore
//! let watch = WatchRequest { types: vec!["mdkg.message.*".into()], watch: Some("rules".into()), ..Default::default() };
//! let mut sub = call.stream_as::<_, StreamEvent, WatchRefusal>("msg.watch", watch)?;
//! while let Some(Item::Event(event)) = sub.next(deadline)? {
//!     handle(&event);
//! }
//! ```

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use mdkg_coord_sqlite::events::{self, Checkpoints, Event, Reader};
use mdkg_coord_sqlite::watch_cursor::EventArmed;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::{GraphRef, Report};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Call;
use crate::sub::{Source, Subscribed, Subscription};

pub mod head;
mod idle;
pub mod wait;

pub(crate) use wait::wait;
pub use wait::{WaitData, WaitRequest};

/// The cursor just after the store's newest event: where a stream that
/// starts now begins (`agents status`' `event_cursor`).
pub use mdkg_coord_sqlite::events::head as log_head;
/// How a read of the store's event log from a cursor fails.
pub use mdkg_coord_sqlite::events::{CursorProblem, ReadError};

/// The supervisors' lifecycle log in the store: their appends and a
/// reader's pages (mdkg-run's supervisors and `agents events`). Defined
/// once, in the store; this is the one place mdkg-api exposes it (RUNWAKE).
pub mod lifecycle {
    pub use mdkg_coord_sqlite::lifecycle::{APPEND_WAIT, MAX_PAGE, append, read};
}

/// The events one read takes from the log at most.
const PAGE: usize = 256;

/// What an event watch selects, where it starts, and its name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventWatch {
    /// Event types; a trailing `*` matches a prefix. Empty: every type.
    pub types: Vec<String>,
    /// Events of these channels, including messages posted to them.
    pub channels: Vec<String>,
    /// Events for messages delivered to this mailbox.
    pub mailbox: Option<String>,
    /// Events for this agent: those with its `agents/<name>` subject
    /// (queue items for it or claimed by it, review rounds it reviews or
    /// requested, its supervisor's), and messages delivered to its
    /// mailbox, which is its name.
    pub agent: Option<String>,
    /// Select only changes to this graph's work queue.
    pub queue: bool,
    /// Without a name: just after this opaque event cursor, `start` for
    /// the whole history, or `None` for new events only. With one: kept
    /// as the watch's position first, then resumed after.
    pub after: Option<String>,
    /// The watch's name (1 to 64 of a-z, 0-9, `.`, `_` and `-`): the store
    /// keeps its position for the call's actor and this selection.
    pub name: Option<String>,
    /// A stream in a process that forbids every store write waits on an
    /// idle WAL store (no -wal, no -shm) instead of refusing it with
    /// `store.read_idle_wal`, and writes nothing ([`IdleWal::Wait`]).
    pub idle_wal: bool,
}

fn type_matches(pattern: &str, kind: &str) -> bool {
    pattern
        .strip_suffix('*')
        .map_or_else(|| pattern == kind, |prefix| kind.starts_with(prefix))
}

impl EventWatch {
    /// Refuses a channel, mailbox or agent that isn't a valid name, a type
    /// pattern with a `*` anywhere but at its end, and a bad watch name.
    pub fn validate(&self) -> Result<(), GraphError> {
        for channel in &self.channels {
            crate::mail::check_room(channel)?;
        }
        if let Some(mailbox) = &self.mailbox {
            crate::actor::check_mailbox(mailbox)?;
        }
        if let Some(agent) = &self.agent {
            crate::actor::check_mailbox(agent)?;
        }
        if self
            .types
            .iter()
            .any(|p| p.is_empty() || p.strip_suffix('*').unwrap_or(p).contains('*'))
        {
            return Err(crate::mail::usage(
                Code::UsageInvalidArguments,
                "--types accepts event names or a prefix followed by one *",
            ));
        }
        if self.idle_wal && self.name.is_some() {
            return Err(crate::mail::usage(
                Code::UsageInvalidArguments,
                "idle_wal=wait can't be used with a named watch: arming one needs a strict read",
            )
            .with_hint("leave the name out; pass the cursor a read returned as `after`"));
        }
        if let Some(name) = &self.name {
            crate::mail::check_watch_name(name)?;
            if self.after.as_deref() == Some("start") {
                return Err(crate::mail::usage(
                    Code::UsageInvalidArguments,
                    "a named watch resumes from its kept position; `start` isn't one",
                )
                .with_hint("pass a cursor to keep, or leave `after` out"));
            }
        }
        Ok(())
    }

    /// Whether the watch selects `event`.
    pub fn matches(&self, event: &Event) -> bool {
        self.selects(&event.kind, &event.subjects)
    }

    /// Whether the watch selects an event of type `kind` about `subjects`.
    pub fn selects(&self, kind: &str, subjects: &[String]) -> bool {
        (self.types.is_empty() || self.types.iter().any(|t| type_matches(t, kind)))
            && (!self.queue || kind.starts_with("mdkg.queue."))
            && (self.channels.is_empty()
                || self
                    .channels
                    .iter()
                    .any(|name| subjects.contains(&events::path("channels", name))))
            && self.mailbox.as_ref().is_none_or(|name| {
                kind.starts_with(mdkg_format::event_type::MESSAGE_PREFIX)
                    && subjects.contains(&events::path("mailboxes", name))
            })
            && self.agent.as_ref().is_none_or(|name| {
                subjects.contains(&events::path("agents", name))
                    || (kind.starts_with(mdkg_format::event_type::MESSAGE_PREFIX)
                        && subjects.contains(&events::path("mailboxes", name)))
            })
    }

    /// The key of what the watch selects, each list sorted: watches that
    /// select different events keep different positions. A watch with no
    /// agent keeps the key it had before the agent selector, so its kept
    /// position stays its own.
    pub fn selection(&self) -> String {
        let sorted = |list: &[String]| {
            let mut list = list.to_vec();
            list.sort_unstable();
            list.dedup();
            list
        };
        let (types, channels) = (sorted(&self.types), sorted(&self.channels));
        if self.queue {
            return json!([1, types, channels, self.mailbox, self.agent, "queue"]).to_string();
        }
        match &self.agent {
            None => json!([1, types, channels, self.mailbox]),
            Some(agent) => json!([1, types, channels, self.mailbox, agent]),
        }
        .to_string()
    }
}

/// One API event (`mdkg.api.event.v1`), as `msg watch` prints it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StreamEvent {
    pub schema: String,
    pub id: String,
    /// Where a watch resumes just after this event.
    pub cursor: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub time: String,
    pub actor: String,
    pub subjects: Vec<String>,
    pub durable: bool,
    pub data: Value,
}

impl From<Event> for StreamEvent {
    fn from(e: Event) -> Self {
        Self {
            schema: e.schema.to_owned(),
            id: e.id,
            cursor: e.cursor,
            kind: e.kind,
            time: e.time,
            actor: e.actor,
            subjects: e.subjects,
            durable: e.durable,
            data: e.data,
        }
    }
}

/// An ephemeral event (`durable: false`) of type `kind` the stream itself
/// writes, at `cursor`, from `mdkg`, naming no subject: a watch's
/// heartbeat and error frames (`mdkg.stream.heartbeat`,
/// `mdkg.stream.error`).
pub fn ephemeral(kind: &str, cursor: String, data: Value, now_ms: u64) -> StreamEvent {
    StreamEvent {
        schema: "mdkg.api.event.v1".to_owned(),
        id: uuid::Uuid::now_v7().to_string(),
        cursor,
        kind: kind.to_owned(),
        time: mdkg_format::time::rfc3339_ms(now_ms),
        actor: "mdkg".to_owned(),
        subjects: Vec::new(),
        durable: false,
        data,
    }
}

/// The ephemeral `mdkg.graph.head_changed` event (A9) for `graph`'s head
/// (`None`: it names no commit), at `cursor`, the log position the watch
/// had read to: one shape for `msg watch` and the subscription.
pub fn head_changed(graph: &str, head: Option<String>, cursor: String, now_ms: u64) -> StreamEvent {
    StreamEvent {
        subjects: vec![events::path("graphs", graph)],
        ..ephemeral(
            head::HEAD_CHANGED,
            cursor,
            json!({"graph": graph, "head": head}),
            now_ms,
        )
    }
}

/// What a refused watch carries: the log's head, when the refusal was its
/// cursor's, so the caller can read again and resume from there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct WatchRefusal {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

/// A cursor the log can't resume after, as its refusal: `head` is the
/// log's head now.
pub fn cursor_error(problem: CursorProblem) -> GraphError {
    let (code, message) = match problem {
        CursorProblem::Bad => (Code::ApiBadCursor, "the event cursor isn't well formed"),
        CursorProblem::Reset => (
            Code::ApiCursorReset,
            "the event cursor's history was restored or replaced",
        ),
        CursorProblem::Foreign => (
            Code::ApiCursorForeign,
            "the event cursor names another coordinator",
        ),
        CursorProblem::Expired => (
            Code::ApiCursorExpired,
            "the event cursor's history was pruned",
        ),
    };
    let kind = if problem == CursorProblem::Bad {
        ErrorKind::Usage
    } else {
        ErrorKind::Conflict
    };
    GraphError::new(
        kind,
        Diagnostic::error(code, message)
            .with_hint("re-read the resources and resume from their event_cursor"),
    )
}

/// A read of the event log's failure, and the log's head when the cursor
/// was the trouble. `root` is where a writing command must run for the
/// store, which a recovery or upgrade hint names.
pub fn read_error(error: ReadError, root: &Path) -> (GraphError, Option<String>) {
    match error {
        ReadError::Store(error) => (crate::store::store_error_in(error, Some(root)), None),
        ReadError::Cursor { problem, head } => (cursor_error(problem), Some(head)),
    }
}

/// The graph's head, followed for a watch that selects its moves.
struct Followed {
    head: head::GraphHead<Box<dyn FnMut() -> head::HeadRead + Send>>,
    /// The folder watch, set once the subscription's doorbell is armed;
    /// dropped with the subscription, which ends its thread.
    _watch: Arc<OnceLock<head::HeadWatch>>,
}

/// The event log of one store, read for one watch: a [`Source`].
struct Log {
    path: PathBuf,
    root: PathBuf,
    graph: String,
    watch: EventWatch,
    checkpoints: Checkpoints,
    /// Open while reads succeed and follow on from each other.
    reader: Option<Reader>,
    /// A one-shot wait can keep waiting without a readable WAL snapshot.
    wait: bool,
    /// A timed wait's deadline, which bounds each read's wait for a held
    /// lock ([`mdkg_coord_sqlite::with_read_deadline`]).
    deadline: Option<Instant>,
    saw_idle_wal: bool,
    /// The cursor the subscription passes when its next read follows on
    /// from the last page this source gave: the reader can go on.
    given: Option<String>,
    /// Set when the watch selects the head's moves.
    head: Option<Followed>,
    /// Notices from binding the graph and from its folder watch.
    notes: Arc<Mutex<Vec<Diagnostic>>>,
    /// The last read's page held no event the watch selects, and more
    /// follow it ([`Source::reading_on`]).
    reading_on: bool,
    /// The log's head when the last read failed on its cursor
    /// ([`Source::take_failure`]).
    failure: Option<String>,
    clock: fn() -> u64,
    /// Set when the watch reads an idle WAL store through idle looks.
    idle: Option<idle::Idle>,
}

impl Log {
    fn read_page(&mut self, after: Option<&str>) -> Result<Vec<StreamEvent>, ReadError> {
        mdkg_coord_sqlite::with_read_deadline(self.deadline, || self.read_page_by(after))
    }

    fn read_page_by(&mut self, after: Option<&str>) -> Result<Vec<StreamEvent>, ReadError> {
        if self.idle.is_some() {
            return self.read_idle(after);
        }
        if self.reader.is_none() || self.given.as_deref() != after {
            self.reader = None;
            let reader = if self.wait {
                Reader::open_for_wait(&self.path, &self.graph, after)
            } else {
                Reader::open_with(
                    &self.path,
                    &self.graph,
                    Some(after.unwrap_or("start")),
                    self.checkpoints.clone(),
                )
            }?;
            self.reader = Some(reader);
            self.given = after.map(str::to_owned);
        }
        let Some(reader) = self.reader.as_mut() else {
            return Ok(Vec::new());
        };
        let page = reader.poll(PAGE)?;
        Ok(self.select(page))
    }

    /// [`Log::read_page`] through idle looks: the reader opened at the
    /// subscription's cursor and its page read in one admitted look each,
    /// the reader's state kept only when the look stands. A look to read
    /// again sets `reading_on`; one to wait gives an empty page.
    fn read_idle(&mut self, after: Option<&str>) -> Result<Vec<StreamEvent>, ReadError> {
        let mut notes = Vec::new();
        self.reading_on = false;
        let (mut reader, opened_for) = match self.reader.clone() {
            Some(reader) if self.given.as_deref() == after => (reader, None),
            _ => {
                let (path, graph) = (self.path.clone(), self.graph.clone());
                let checkpoints = self.checkpoints.clone();
                let from = Some(after.unwrap_or("start"));
                let open = |conn: &rusqlite::Connection| {
                    Reader::open_on(conn, &path, &graph, from, checkpoints)
                };
                let Some(idle) = self.idle.as_mut() else {
                    return Ok(Vec::new());
                };
                match idle.look(&mut notes, open) {
                    Ok(idle::Step::Found(reader)) => (reader, Some(after.map(str::to_owned))),
                    Ok(idle::Step::Again) => return self.idle_step(true, notes),
                    Ok(idle::Step::Wait) => return self.idle_step(false, notes),
                    Err(e) => return Err(e),
                }
            }
        };
        let Some(idle) = self.idle.as_mut() else {
            return Ok(Vec::new());
        };
        let page = match idle.look(&mut notes, |conn| reader.poll_on(conn, PAGE)) {
            Ok(idle::Step::Found(page)) => page,
            Ok(idle::Step::Again) => return self.idle_step(true, notes),
            Ok(idle::Step::Wait) => return self.idle_step(false, notes),
            Err(e) => return Err(e),
        };
        if let Some(given) = opened_for {
            self.given = given;
        }
        self.reader = Some(reader);
        self.note(notes);
        Ok(self.select(page))
    }

    /// An idle look that didn't stand: read again at once, or wait.
    fn idle_step(
        &mut self,
        again: bool,
        notes: Vec<Diagnostic>,
    ) -> Result<Vec<StreamEvent>, ReadError> {
        self.note(notes);
        self.reading_on = again;
        Ok(Vec::new())
    }

    fn note(&self, mut notes: Vec<Diagnostic>) {
        if !notes.is_empty()
            && let Ok(mut held) = self.notes.lock()
        {
            held.append(&mut notes);
        }
    }

    /// The events of `page` the watch selects, the reader moved past the
    /// rest, and the head's move when it follows the head.
    fn select(&mut self, page: events::Page) -> Vec<StreamEvent> {
        let Some(reader) = self.reader.as_mut() else {
            return Vec::new();
        };
        // Events the watch leaves out move the reader on, not the
        // subscription's cursor. One page a read: a page it leaves all out,
        // with more behind it, says so ([`Source::reading_on`]), and the
        // subscription reads on after its stop and its deadline.
        let (more, log_head) = (page.more, page.head);
        let mut selected: Vec<StreamEvent> = page
            .events
            .into_iter()
            .filter(|event| self.watch.matches(event))
            .map(StreamEvent::from)
            .collect();
        self.reading_on = more && selected.is_empty();
        if let Some(last) = selected.last() {
            self.given = Some(last.cursor.clone());
        }
        // The head, at each read (each wake): with git only when its ref's
        // files changed. Its event names where the reader got to, past
        // events the watch leaves out, so the reader goes on from there.
        if let Some(followed) = self.head.as_mut()
            && let Some(moved) = followed.head.moved()
        {
            let cursor = reader.cursor().unwrap_or(log_head);
            self.given = Some(cursor.clone());
            selected.push(head_changed(
                followed.head.graph(),
                moved,
                cursor,
                (self.clock)(),
            ));
        }
        selected
    }
}

impl Source for Log {
    type Event = StreamEvent;

    fn read(&mut self, after: Option<&str>) -> Result<Vec<StreamEvent>, Report<()>> {
        match self.read_page(after) {
            Ok(page) => Ok(page),
            Err(ReadError::Store(e)) if self.wait && waits(&e) => {
                // An empty page makes the subscription block on its doorbell.
                // Keep any existing reader's replay position for the next wake.
                self.reading_on = false;
                self.saw_idle_wal |= matches!(e, mdkg_coord_sqlite::StoreError::ReadIdleWal);
                Ok(Vec::new())
            }
            Err(e) => {
                self.reader = None;
                let (error, head) = read_error(e, &self.root);
                self.failure = head;
                Err(crate::op::failed(error))
            }
        }
    }

    fn cursor(&self, event: &StreamEvent) -> String {
        event.cursor.clone()
    }

    fn reading_on(&self) -> bool {
        self.reading_on
    }

    /// The reader's position: past every record read, the ones the watch
    /// left out included (`start` before the first). `None` before a reader
    /// opened.
    fn read_to(&self) -> Option<String> {
        let reader = self.reader.as_ref()?;
        Some(reader.cursor().unwrap_or_else(|| "start".to_owned()))
    }

    /// A head move is found by a read, not announced by a store write.
    fn rung(&self, event: &StreamEvent) -> bool {
        event.durable
    }

    /// A cursor the log can't resume after names the log's head
    /// ([`WatchRefusal`]), so the reader can read again and resume there.
    fn take_failure(&mut self) -> Option<Value> {
        self.failure
            .take()
            .map(|head| json!(WatchRefusal { head: Some(head) }))
    }

    /// The head watch's notes, and a saved replay state the reader passed
    /// over for a replay from further back (once).
    fn take_notes(&mut self) -> Vec<Diagnostic> {
        let mut notes = self
            .notes
            .lock()
            .map(|mut notes| std::mem::take(&mut *notes))
            .unwrap_or_default();
        if std::mem::take(&mut self.saw_idle_wal) {
            let error = crate::store::store_error_in(
                mdkg_coord_sqlite::StoreError::ReadIdleWal,
                Some(&self.root),
            );
            let mut idle = *error.diagnostic;
            idle.severity = Severity::Info;
            notes.push(idle);
        }
        if let Some(why) = self.reader.as_mut().and_then(Reader::take_passed_over) {
            notes.push(Diagnostic::new(
                Code::MsgReplayPassedOver,
                Severity::Info,
                format!(
                    "the event stream passed over a saved replay state ({why}) and \
                     replayed from further back; the events are the same"
                ),
            ));
        }
        notes
    }
}

/// Whether a waiting read that met `e` waits for the next wake and reads
/// again: the WAL coordinator is idle, or a writer held the store's lock
/// past the read's bounded wait. Any other store error surfaces.
fn waits(e: &mdkg_coord_sqlite::StoreError) -> bool {
    matches!(e, mdkg_coord_sqlite::StoreError::ReadIdleWal) || e.is_contended()
}

/// The replay states a reader starts from and saves, keyed by the replay
/// format as `msg watch` keys its own, so any build of that format reads
/// the states another saved. Timed waits and read-only graphs save none. A
/// reader opening at a cursor then replays at most
/// [`events::CHECKPOINT_EVERY`] records after the nearest save, not the
/// whole log before it (on a 130,000 record log, under a second against
/// about four minutes).
fn checkpoints(call: &Call, stream: bool) -> Checkpoints {
    if !stream || mdkg_coord_sqlite::store_writes_forbidden() || call.switch().read_only() {
        Checkpoints::read()
    } else {
        Checkpoints::save()
    }
}

/// The store's path, or the refusal of a graph no git repository holds.
fn store_path(call: &Call) -> Result<PathBuf, GraphError> {
    call.store_path().map(Path::to_path_buf).ok_or_else(|| {
        GraphError::new(
            ErrorKind::Failure,
            Diagnostic::error(
                Code::IoGitFailed,
                "the graph has no coordinator store: no git repository holds it",
            ),
        )
    })
}

/// The call's actor, which a named watch keeps its position for.
fn actor(call: &Call) -> Result<&str, GraphError> {
    call.actor().filter(|a| !a.is_empty()).ok_or_else(|| {
        crate::mail::usage(
            Code::UsageInvalidArguments,
            "a named watch keeps its position for an actor, and the call names none",
        )
    })
}

fn read_only_refusal() -> GraphError {
    crate::mail::usage(
        Code::StoreReadOnly,
        "keeping a named watch's position writes to the store, and the graph is read-only",
    )
}

/// The writable store of the call's graph, or the read-only refusal.
fn writable(call: &Call) -> Result<mdkg_coord_sqlite::Store, GraphError> {
    if mdkg_coord_sqlite::store_writes_forbidden() {
        return Err(read_only_refusal());
    }
    call.graph()?.open_store()?.ok_or_else(read_only_refusal)
}

/// Keeps `cursor` as how far the named `watch` of the call's actor got,
/// once the watcher has handled the event it names: the next
/// `msg.watch` of the same watch resumes just after it. A cursor the
/// store's log can't resume after is refused with the log's head, and
/// nothing is kept.
pub fn keep(
    call: &Call,
    watch: &EventWatch,
    cursor: &str,
) -> Result<(), (GraphError, Option<String>)> {
    let plain = |e: GraphError| (e, None);
    let name = watch.name.as_deref().ok_or_else(|| {
        plain(crate::mail::usage(
            Code::UsageInvalidArguments,
            "only a named watch keeps its position",
        ))
    })?;
    watch.validate().map_err(plain)?;
    let actor = actor(call).map_err(plain)?;
    let selection = watch.selection();
    call.inputs.scope(|| {
        call.switch().guarded(|| {
            let mut store = writable(call).map_err(plain)?;
            match store
                .keep_event_watch(actor, &selection, name, cursor, call.now_ms())
                .map_err(|e| plain(crate::store::store_error_in(e, Some(call.folder()))))?
            {
                EventArmed::After(_) => Ok(()),
                EventArmed::Refused { problem, head } => Err((cursor_error(problem), Some(head))),
            }
        })
    })
}

/// Where a named watch starts: its `after`, kept first when given; else
/// the position the store keeps, or for a new watch the head now, kept.
/// On a read-only graph it keeps nothing, and a new watch starts at the
/// head.
fn arm(
    call: &Call,
    watch: &EventWatch,
    name: &str,
) -> Result<String, (GraphError, Option<String>)> {
    if let Some(after) = &watch.after {
        keep(call, watch, after)?;
        return Ok(after.clone());
    }
    let actor = actor(call).map_err(|e| (e, None))?;
    let selection = watch.selection();
    let path = store_path(call).map_err(|e| (e, None))?;
    let in_store = |e| (crate::store::store_error_in(e, Some(call.folder())), None);
    if mdkg_coord_sqlite::store_writes_forbidden() {
        let store = mdkg_coord_sqlite::Store::open_read_only(&path)
            .map_err(in_store)?
            .ok_or_else(|| (read_only_refusal(), None))?;
        return match store
            .event_watch_position(actor, &selection, name)
            .map_err(in_store)?
        {
            Some(armed) => resumed(armed),
            None => events::head(&path).map_err(in_store),
        };
    }
    let mut store = call
        .graph()
        .and_then(|g| g.open_store())
        .map_err(|e| (e, None))?
        .ok_or_else(|| (read_only_refusal(), None))?;
    resumed(
        store
            .arm_event_watch(actor, &selection, name, call.now_ms())
            .map_err(in_store)?,
    )
}

/// Where an armed watch resumes, or the refusal of a kept position the
/// store's log no longer has, with the head.
fn resumed(armed: EventArmed) -> Result<String, (GraphError, Option<String>)> {
    match armed {
        EventArmed::After(cursor) => Ok(cursor),
        EventArmed::Refused { problem, head } => Err((cursor_error(problem), Some(head))),
    }
}

/// The graph's API events that `watch` selects, from where it starts
/// ([`EventWatch::after`], or a named watch's kept position), as a
/// [`Subscription`] that waits on the store's doorbell: the in-process
/// form of `msg watch`. A refusal before the first event (a bad selection,
/// a cursor the log can't resume after, a named watch with no actor) is
/// an ordinary report, carrying the log's head when the cursor was the
/// trouble. On a read-only graph a named watch resumes from its kept
/// position, or a new one from the head, and keeps nothing; a named
/// watch's `after` there is refused, since keeping it writes.
pub(crate) fn subscribe(call: &Call, watch: &EventWatch) -> Subscribed<StreamEvent, WatchRefusal> {
    open(call, watch, None)
}

/// The read-only snapshot preflight of a named watch's arm, so older
/// schemas and hot journals fail closed untouched instead of reaching
/// writable `open_store()`. A writer holding the store's lock past a read's
/// bounded wait is waited out ([`past_writers`]).
fn preflight(call: &Call, path: &Path) -> Result<(), GraphError> {
    past_writers(call, mdkg_coord_sqlite::StoreError::is_contended, || {
        mdkg_coord_sqlite::Store::open_read_only(path)
    })?
    .map(drop)
    .map_err(|e| crate::store::store_error_in(e, Some(call.folder())))
}

/// The time between two of [`past_writers`]'s reads, so a lock error
/// SQLite answers at once can't make it loop hot.
const REREAD_GAP: Duration = Duration::from_millis(50);

/// Runs `read` again while a writer holds the store's lock past the read's
/// own wait, as a waiting read waits for one, until the call's cancel or
/// deadline: a call stopped then answers `api.draining` ([`stopped`]),
/// whatever its read found, as one stopped while its read waited does when
/// the writer lets go, so a stopped call never reports ready. Each read's
/// wait ends at the deadline; the gap between reads is the store's
/// uncounted polling waiter's.
fn past_writers<T, E>(
    call: &Call,
    contended: impl Fn(&E) -> bool,
    mut read: impl FnMut() -> Result<T, E>,
) -> Result<Result<T, E>, GraphError> {
    let deadline = call.inputs.deadline;
    let waited = mdkg_coord_sqlite::wake::Waiter::polling("a writer holds the store's lock")
        .uncounted()
        .with_poll_bounds(REREAD_GAP, REREAD_GAP)
        .wait_for_rung(deadline, None, &mut |_| {}, || -> Result<_, GraphError> {
            let done = mdkg_coord_sqlite::with_read_deadline(deadline, &mut read);
            stopped(call)?;
            match done {
                Err(e) if contended(&e) => Ok(None),
                done => Ok(Some(done)),
            }
        })?;
    match waited {
        mdkg_coord_sqlite::wake::Waited::Found(done) => Ok(done),
        // Past the deadline after a last read: the call is stopped.
        mdkg_coord_sqlite::wake::Waited::Deadline
        | mdkg_coord_sqlite::wake::Waited::Stopped
        | mdkg_coord_sqlite::wake::Waited::Stale => {
            stopped(call)?;
            Err(idle::deadline_exceeded())
        }
    }
}

/// Whether a reader's open met a writer holding the store's lock.
fn contended_open(e: &ReadError) -> bool {
    matches!(e, ReadError::Store(e) if e.is_contended())
}

/// `api.draining` once the call's cancel is set or its deadline passed.
fn stopped(call: &Call) -> Result<(), GraphError> {
    if call
        .inputs
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst))
    {
        return Err(idle::drained());
    }
    if call.inputs.deadline.is_some_and(|at| Instant::now() >= at) {
        return Err(idle::deadline_exceeded());
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// A test's hook, run once after this thread's next named arm.
    static AFTER_ARM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `hook` once, right after this thread's next named watch arms and
/// before it opens its reader: a test's window between the two. Test
/// support only: it exists only in this crate's own unit tests.
#[cfg(test)]
fn after_arm(hook: impl FnOnce() + 'static) {
    AFTER_ARM.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
}

/// A stream binds an unbound graph ref for its open and follows the head
/// if the watch selects its moves. [`wait`] only reads the log's events,
/// for `timeout`'s seconds, to its deadline.
fn open(
    call: &Call,
    watch: &EventWatch,
    timeout: Option<(u64, Instant)>,
) -> Subscribed<StreamEvent, WatchRefusal> {
    let stream = timeout.is_none();
    // A timed wait's reads wait for a held lock to its deadline, no longer.
    let deadline = timeout.map(|(_, at)| at);
    let defer_idle = timeout.is_some_and(|(secs, _)| secs > 0);
    let refuse = |(error, head): (GraphError, Option<String>)| {
        let mut report = crate::op::failed(error);
        report.data = head.map(|head| WatchRefusal { head: Some(head) });
        report
    };
    watch.validate().map_err(|e| refuse((e, None)))?;
    let mut binding_notes = Vec::new();
    let opened = call.inputs.scope(|| {
        call.switch().guarded(|| {
            // Hosts can open a stream directly on an unbound graph. Hold
            // its binding only while opening the log and resolving the ref.
            let files = call.files();
            let binding = if stream
                && files
                    .as_ref()
                    .is_err_and(|e| e.diagnostic.code == Code::ConfigMissing)
            {
                call.graph()
                    .and_then(|graph| {
                        graph.call_files(&call.inputs, call.transport(), &mut binding_notes)
                    })
                    .map_err(|e| (e, None))?
            } else {
                None
            };
            let mode = binding.as_ref().and_then(crate::FilesLock::ref_mode);
            let files = match mode {
                Some(mode) => mode.root(),
                None => files.map_err(|e| (e, None))?,
            };
            let graph = mdkg_graph::config::load(files)
                .map_err(|e| (e, None))?
                .graph_id
                .ok_or_else(|| {
                    (
                        crate::mail::usage(
                            Code::ConfigInvalid,
                            "the event stream requires a format 0.7 graph",
                        ),
                        None,
                    )
                })?
                .to_string();
            let path = store_path(call).map_err(|e| (e, None))?;
            // A stream asked to wait on an idle WAL, in a process whose
            // store writes are forbidden, reads through looks; where those
            // can't hold their guarantee the mode is refused before
            // anything is read. With writes allowed it changes nothing.
            let mut idle =
                (stream && watch.idle_wal && mdkg_coord_sqlite::store_writes_forbidden())
                    .then(|| idle::Idle::new(&path, call.folder()))
                    .transpose()
                    .map_err(|e| (e, None))?;
            let after = match &watch.name {
                Some(name) => {
                    // A cancelled or expired re-arm keeps no position:
                    // the preflight's read answers `api.draining` then.
                    preflight(call, &path).map_err(|e| (e, None))?;
                    let after = arm(call, watch, name)?;
                    #[cfg(test)]
                    if let Some(hook) = AFTER_ARM.with(|h| h.borrow_mut().take()) {
                        hook();
                    }
                    Some(after)
                }
                None => watch.after.clone(),
            };
            // Resolve the starting cursor at open. A timed wait on an idle WAL
            // or a held lock resolves it on the first readable look after
            // arming instead, noting only the idle WAL.
            let mut deferred_on_idle = false;
            let checkpoints = checkpoints(call, stream);
            let (reader, waiter) = match idle.as_mut() {
                Some(idle) => {
                    let (reader, waiter) = idle::start(
                        call,
                        idle,
                        &path,
                        &graph,
                        after.as_deref(),
                        &checkpoints,
                        &mut binding_notes,
                    )?;
                    (Some(reader), Some(waiter))
                }
                None => {
                    // Keep a strict stream's explicit idle-WAL refusal.
                    if stream && mdkg_coord_sqlite::store_writes_forbidden() {
                        preflight(call, &path).map_err(|e| (e, None))?;
                    }
                    // Arm before taking the initial cursor so a commit during
                    // the first read can wake the wait immediately.
                    let waiter = (!stream).then(|| {
                        use mdkg_coord_sqlite::wake::Waiter;

                        let waiter = if mdkg_coord_sqlite::store_writes_forbidden() {
                            Waiter::arm_for_existing(&path, None)
                        } else {
                            Waiter::arm_for(&path, None)
                        };
                        waiter.with_safety_poll(call.wake_safety_poll())
                    });
                    let open = || {
                        if stream {
                            Reader::open_with(&path, &graph, after.as_deref(), checkpoints.clone())
                        } else {
                            Reader::open_for_wait(&path, &graph, after.as_deref())
                        }
                    };
                    // A named re-arm waits out a writer from its preflight to
                    // its first read: its position is already kept. One
                    // stopped by then answers `api.draining`, not ready.
                    let opened = if watch.name.is_some() {
                        past_writers(call, contended_open, open).map_err(|e| (e, None))?
                    } else {
                        mdkg_coord_sqlite::with_read_deadline(deadline, open)
                    };
                    let reader = match opened {
                        Ok(reader) => Some(reader),
                        Err(ReadError::Store(mdkg_coord_sqlite::StoreError::ReadIdleWal))
                            if defer_idle =>
                        {
                            deferred_on_idle = true;
                            None
                        }
                        Err(ReadError::Store(e)) if deadline.is_some() && e.is_contended() => None,
                        Err(e) => {
                            let failure = read_error(e, call.folder());
                            // A zero-time idle wait returns before a subscription
                            // can collect the doorbell's polling note.
                            if failure.0.code() == Code::StoreReadIdleWal
                                && let Some(mut waiter) = waiter
                            {
                                for note in waiter.take_notes() {
                                    let code = crate::wake::code(&note);
                                    binding_notes.push(Diagnostic::warning(code, note.message()));
                                }
                            }
                            return Err(failure);
                        }
                    };
                    (reader, waiter)
                }
            };
            let head =
                if stream && watch.selects(head::HEAD_CHANGED, &[events::path("graphs", &graph)]) {
                    Some(head_of(call, mode.map(Arc::as_ref)).map_err(|e| (e, None))?)
                } else {
                    None
                };
            Ok((graph, path, reader, head, idle, waiter, deferred_on_idle))
        })
    });
    let (graph, path, reader, head, idle, waiter, deferred_on_idle) = opened.map_err(|e| {
        let mut report = refuse(e);
        report.diagnostics.append(&mut binding_notes);
        report
    })?;
    let cursor = match &reader {
        Some(reader) => reader.cursor(),
        None => watch.after.clone(),
    };
    let notes = Arc::new(Mutex::new(binding_notes));
    let started = Arc::new(OnceLock::new());
    let followed = head.as_ref().map(|(top, refname)| {
        let (top, refname) = (top.clone(), refname.clone());
        let mut gated = head::GatedHead::new(head::HeadFiles::of(&top, &refname), move || {
            head::read_head(&top, &refname)
        });
        let read: Box<dyn FnMut() -> head::HeadRead + Send> = Box::new(move || gated.read());
        Followed {
            head: head::GraphHead::new(graph.clone(), read),
            _watch: Arc::clone(&started),
        }
    });
    let source = Log {
        path,
        root: call.folder().to_path_buf(),
        graph,
        watch: watch.clone(),
        checkpoints: checkpoints(call, stream),
        saw_idle_wal: deferred_on_idle,
        reader,
        wait: !stream,
        deadline,
        given: cursor.clone(),
        head: followed,
        notes: Arc::clone(&notes),
        reading_on: false,
        failure: None,
        clock: call.host().clock,
        idle,
    };
    let subscription = match waiter {
        Some(waiter) => Subscription::with_waiter(call, cursor, source, waiter),
        None => Subscription::new(call, None, cursor, source),
    };
    // The head's folder watch rings this subscription's doorbell, armed
    // before its first read, so no move after that read is missed.
    if let Some((top, refname)) = head {
        let warn = {
            let notes = Arc::clone(&notes);
            move |note| notes.lock().map(|mut n| n.push(note)).unwrap_or(())
        };
        let watched = head::HeadFiles::of(&top, &refname)
            .ok_or_else(|| "the head's ref isn't kept in loose and packed files".to_owned())
            .and_then(|files| {
                let nudge = subscription
                    .nudge()
                    .ok_or("the subscription has no doorbell")?;
                head::HeadWatch::start(files, nudge, warn)
            });
        match watched {
            Ok(running) => {
                let _ = started.set(running);
            }
            Err(why) => notes
                .lock()
                .map(|mut n| {
                    n.push(Diagnostic::warning(
                        Code::MsgHeadWatchOff,
                        format!(
                            "the graph head is read only when the subscription's doorbell \
                             rings: {why}"
                        ),
                    ))
                })
                .unwrap_or(()),
        }
    }
    Ok(subscription)
}

/// `msg watch`'s request: the CLI's arguments, by their long names, and
/// a served query's (`GET /v1/events`).
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WatchRequest {
    /// Resume just after this opaque event cursor (`start` replays the
    /// whole history).
    #[serde(default)]
    pub after: Option<String>,
    /// Replay from the first record, then follow new events.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub from_start: bool,
    /// Event types, comma-separated; a trailing `*` matches a prefix.
    #[serde(default, deserialize_with = "crate::op::list")]
    pub types: Vec<String>,
    /// Events of these channels, including messages posted to them.
    #[serde(default, deserialize_with = "crate::op::list")]
    pub channel: Vec<String>,
    /// Events for messages delivered to this mailbox.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Events for this agent: those naming it (queue items for it or
    /// claimed by it, review rounds it reviews or requested), and
    /// messages delivered to its mailbox.
    #[serde(default)]
    pub agent: Option<String>,
    /// Select only changes to this graph's work queue.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub queue: bool,
    /// The watch's name: the store keeps how far it got for the call's
    /// actor and this selection, moved as each event is handled (the next
    /// is asked for), and it resumes there when opened again.
    #[serde(default)]
    pub watch: Option<String>,
    /// A heartbeat frame after this many seconds with nothing sent: the
    /// CLI's printer's, not the subscription's.
    #[serde(default, deserialize_with = "crate::op::count")]
    #[schemars(with = "Option<u64>")]
    pub heartbeat_secs: Option<u64>,
    /// What a watch does on a coordinator store with neither a -wal nor a
    /// -shm beside it (an idle WAL) when its process forbids every store
    /// write (the CLI's `--read-only`): `refuse` (the default) with
    /// `store.read_idle_wal`, or `wait` for events, reading the store under
    /// a shared lock and writing nothing. Elsewhere `wait` is refused
    /// with `api.idle_wal_unsupported`, and with writes allowed it changes
    /// nothing.
    #[serde(default)]
    pub idle_wal: IdleWal,
}

/// A watch's choice for an idle WAL store ([`WatchRequest::idle_wal`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum IdleWal {
    /// Refuse it with `store.read_idle_wal`, as a strict read does.
    #[default]
    Refuse,
    /// Wait for events, writing nothing.
    Wait,
}

impl WatchRequest {
    /// The kernel's selection for this request: one filter for `msg
    /// watch`, `GET /v1/events` and a linked host.
    pub fn selection(&self) -> Result<EventWatch, GraphError> {
        if self.from_start && self.after.is_some() {
            return Err(crate::mail::usage(
                Code::UsageInvalidArguments,
                "`after` and `from_start` can't be given together",
            ));
        }
        if self.after.as_deref() == Some("") {
            return Err(GraphError::usage(Code::ApiBadCursor, "after is empty"));
        }
        let watch = EventWatch {
            types: self.types.clone(),
            channels: self.channel.clone(),
            mailbox: self.mailbox.clone(),
            agent: self.agent.clone(),
            queue: self.queue,
            after: if self.from_start {
                Some("start".to_owned())
            } else {
                self.after.clone()
            },
            name: self.watch.clone(),
            idle_wal: self.idle_wal == IdleWal::Wait,
        };
        watch.validate()?;
        Ok(watch)
    }
}

/// `msg watch`, the stream operation: [`subscribe`] for the request's
/// selection. A named watch's position moves as the transport handles
/// each event: once it asks for the next ([`Subscription::keeping`]), so
/// an event it never wrote is given again when the watch is opened again
/// (at least once). On a read-only graph it resumes and keeps nothing.
pub(crate) fn watch(call: &Call, req: &WatchRequest) -> Subscribed<StreamEvent, WatchRefusal> {
    let selection = req.selection().map_err(crate::op::failed)?;
    let subscription = subscribe(call, &selection)?;
    let Some(name) = selection.name.clone() else {
        return Ok(subscription);
    };
    if mdkg_coord_sqlite::store_writes_forbidden() || call.switch().read_only() {
        return Ok(subscription);
    }
    let graph = Arc::clone(call.graph().map_err(crate::op::failed)?);
    let actor = actor(call).map_err(crate::op::failed)?.to_owned();
    let key = selection.selection();
    let clock = call.host().clock;
    let folder = call.folder().to_path_buf();
    Ok(subscription.keeping(move |cursor| {
        let refused = |e| crate::op::failed::<()>(e);
        let mut store = graph
            .open_store()
            .map_err(refused)?
            .ok_or_else(|| refused(read_only_refusal()))?;
        match store
            .keep_event_watch(&actor, &key, &name, cursor, clock())
            .map_err(|e| refused(crate::store::store_error_in(e, Some(&folder))))?
        {
            EventArmed::After(_) => Ok(()),
            EventArmed::Refused { problem, .. } => Err(refused(cursor_error(problem))),
        }
    }))
}

/// Gives up the shared graph lock the call's interface took to read a
/// graph-ref graph's files, as a write session gives it up for its
/// exclusive one: a call that has read what it needs from the files and
/// then only reads the store (a long wait) keeps no graph write waiting.
/// Nothing on a checkout's graph, which takes no such lock.
fn release_files(call: &Call) {
    let Ok(graph) = call.graph() else {
        return;
    };
    let mode = graph
        .ref_context
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(mode) = mode {
        mode.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// The checkout the graph's head is read in and the head's ref: in
/// graph-ref mode the graph ref, else the checkout's `HEAD`.
fn head_of(
    call: &Call,
    bound: Option<&crate::leases::graph::RefMode>,
) -> Result<(PathBuf, String), GraphError> {
    if let Some(mode) = bound {
        return Ok((mode.checkout.clone(), mode.graph.name.clone()));
    }
    let graph = call.graph()?;
    Ok(match graph.mode {
        crate::Mode::Checkout => (call.top().to_path_buf(), "HEAD".to_owned()),
        crate::Mode::Ref => {
            let mode = graph
                .ref_context
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .ok_or_else(|| {
                    GraphError::usage(
                        Code::ConfigMissing,
                        "the graph ref isn't bound for this call",
                    )
                })?;
            (mode.checkout.clone(), mode.graph.name.clone())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    mod rearm;

    #[test]
    fn a_waiting_read_waits_on_an_idle_wal_or_a_held_lock_and_surfaces_the_rest() {
        use mdkg_coord_sqlite::StoreError;
        let sqlite = |code| {
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("database is locked".into()),
            ))
        };
        assert!(waits(&StoreError::ReadIdleWal));
        assert!(waits(&sqlite(rusqlite::ffi::SQLITE_BUSY)));
        assert!(waits(&sqlite(rusqlite::ffi::SQLITE_LOCKED)));
        for surfaced in [
            StoreError::ReadLockUnconfirmed,
            StoreError::ReadWouldCreate("-shm"),
            StoreError::ReadAbsent,
            sqlite(rusqlite::ffi::SQLITE_CORRUPT),
            sqlite(rusqlite::ffi::SQLITE_CANTOPEN),
        ] {
            assert!(!waits(&surfaced), "{surfaced}");
        }
    }

    fn watch() -> EventWatch {
        EventWatch::default()
    }

    #[test]
    fn a_selection_key_ignores_order_and_repeats_but_not_what_it_selects() {
        let a = EventWatch {
            types: vec!["b".into(), "a".into(), "a".into()],
            ..watch()
        };
        let b = EventWatch {
            types: vec!["a".into(), "b".into()],
            name: Some("w".into()),
            after: Some("x".into()),
            ..watch()
        };
        assert_eq!(a.selection(), b.selection());
        let mailbox = EventWatch {
            mailbox: Some("m".into()),
            ..a.clone()
        };
        assert_ne!(a.selection(), mailbox.selection());
        let channel = EventWatch {
            channels: vec!["a".into()],
            types: Vec::new(),
            ..watch()
        };
        let typed = EventWatch {
            types: vec!["a".into()],
            ..watch()
        };
        assert_ne!(channel.selection(), typed.selection());
    }

    #[test]
    fn queue_filter_composes_with_agent_and_keeps_its_own_cursor() {
        let request: WatchRequest =
            serde_json::from_value(json!({"queue":true, "agent":"worker"})).unwrap();
        let watch = request.selection().unwrap();
        let subjects = vec![events::path("agents", "worker")];
        assert!(watch.selects("mdkg.queue.claimed", &subjects));
        assert!(!watch.selects("mdkg.queue.open", &[]));
        assert!(!watch.selects("mdkg.lease.claimed", &subjects));
        assert_ne!(
            watch.selection(),
            EventWatch {
                queue: false,
                ..watch
            }
            .selection()
        );
    }

    #[test]
    fn types_match_exactly_or_by_a_trailing_star() {
        let w = EventWatch {
            types: vec!["mdkg.message.*".into(), "mdkg.lease.claimed".into()],
            ..watch()
        };
        assert!(w.selects("mdkg.message.sent", &[]));
        assert!(w.selects("mdkg.lease.claimed", &[]));
        assert!(!w.selects("mdkg.lease.released", &[]));
        let mailbox = EventWatch {
            mailbox: Some("a".into()),
            ..watch()
        };
        let to_a = vec![events::path("mailboxes", "a")];
        assert!(mailbox.selects("mdkg.message.delivered", &to_a));
        assert!(!mailbox.selects("mdkg.lease.claimed", &to_a));
        assert!(!mailbox.selects("mdkg.message.delivered", &[]));
    }

    /// An agent selects the events naming it and the mail to its
    /// mailbox, never another domain's mailbox subject; with none, a
    /// watch's key is the one it had before the selector.
    #[test]
    fn an_agent_selects_its_events_and_its_mail() {
        let me = EventWatch {
            agent: Some("l-one".into()),
            ..watch()
        };
        let named = vec![events::path("queue", "q1"), events::path("agents", "l-one")];
        assert!(me.selects("mdkg.queue.open", &named));
        assert!(me.selects("mdkg.entry.changed", &named));
        let mail = vec![events::path("mailboxes", "l-one")];
        assert!(me.selects("mdkg.message.sent", &mail));
        assert!(!me.selects("mdkg.lease.claimed", &mail));
        let other = vec![
            events::path("agents", "l-two"),
            events::path("mailboxes", "l-two"),
        ];
        assert!(!me.selects("mdkg.queue.open", &other));
        assert!(!me.selects("mdkg.message.sent", &other));
        let typed = EventWatch {
            types: vec!["mdkg.queue.*".into()],
            ..me.clone()
        };
        assert!(!typed.selects("mdkg.message.sent", &mail));
        assert_eq!(
            watch().selection(),
            json!([1, [], [], null]).to_string(),
            "the key a watch kept its position under"
        );
        assert_ne!(watch().selection(), me.selection());
        assert!(
            EventWatch {
                agent: Some("Bad Name".into()),
                ..watch()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn a_bad_pattern_name_or_named_start_is_refused() {
        let bad = |w: EventWatch| assert!(w.validate().is_err(), "{w:?}");
        bad(EventWatch {
            types: vec!["a*b".into()],
            ..watch()
        });
        bad(EventWatch {
            types: vec![String::new()],
            ..watch()
        });
        bad(EventWatch {
            name: Some("Bad Name".into()),
            ..watch()
        });
        bad(EventWatch {
            name: Some("w".into()),
            after: Some("start".into()),
            ..watch()
        });
        assert!(
            EventWatch {
                types: vec!["mdkg.*".into()],
                name: Some("rules.r1".into()),
                ..watch()
            }
            .validate()
            .is_ok()
        );
    }
}
