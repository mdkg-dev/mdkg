//! In-process subscriptions: one shape for every stream
//! operation. A [`Subscription`] reads its family's events from a cursor
//! ([`Source`]), and when there's nothing new it waits on the store's
//! doorbell, so it costs nothing while nothing happens: a ring wakes it at
//! once, and so does its stop, which rings its own socket. An idle
//! subscription takes no timed wake: the doorbell's safety look, when the
//! host sets one, is its only timed activity. A
//! family whose writers ring a doorbell of their own waits on that one
//! ([`Subscription::on`]); a stream with an end ends with it
//! ([`Source::finished`]); and a source whose writers don't ring yet says
//! how soon to look again ([`Source::look_within`]), a timed look.
//!
//! ```ignore
//! let mut sub = mail::watch(&call, &query)?;
//! let stop = sub.stopper(); // from any thread: `next` returns `None` at once
//! while let Some(item) = sub.next(Instant::now() + Duration::from_secs(30))? {
//!     match item { Item::Event(e) => handle(e), _ => {} }
//! }
//! ```

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use mdkg_coord_sqlite::wake::{self, Waiter, Woke};
use mdkg_format::{Code, Diagnostic};
use mdkg_ops::wire::Event;
use mdkg_ops::{GraphRef, Report};
use serde::Serialize;

use crate::Call;
use crate::kernel::Switch;

pub use mdkg_ops::sub::{Feed, Item, Stopper};

/// Where a subscription's events come from: one family's reader of its
/// store or log, from a cursor.
pub trait Source: Send + 'static {
    type Event;

    /// The events just after `after` (`None`: from the start), oldest
    /// first: at most one page, and none when there's nothing new. Cheap
    /// when nothing changed, since a wake can carry no news (every commit
    /// to the store rings). It opens what it reads each time, or again
    /// after an error: the store can be replaced under a subscription.
    fn read(&mut self, after: Option<&str>) -> Result<Vec<Self::Event>, Report<()>>;

    /// The cursor just after `event`: where a subscription resumes. The
    /// same opaque value the event's CLI command prints for it.
    fn cursor(&self, event: &Self::Event) -> String;

    /// Whether every event this source will ever give has been read: a
    /// stream with an end (one turn's output, up to its end). The
    /// subscription ends ([`Subscription::next`] gives `None`) once it has
    /// given them all. A source whose stream never ends answers false.
    fn finished(&self) -> bool {
        false
    }

    /// How soon to look again with nothing rung, while what it reads can
    /// change without a ring (a writer that doesn't ring its doorbell);
    /// `None` waits for a ring (or the doorbell's safety look, when the
    /// machine sets one). Such a
    /// source's looks are timed, so it belongs on the timer allowlist.
    fn look_within(&self) -> Option<Duration> {
        None
    }

    /// Whether a writer rang for `event`: false for news no write
    /// announces (a process found gone), so that finding it at the
    /// doorbell's safety look isn't taken for a writer that didn't ring
    /// (`msg.wake_missed`).
    fn rung(&self, _event: &Self::Event) -> bool {
        true
    }

    /// What the source has to say about how it follows its events (a
    /// watch of its own that couldn't start), each note once.
    fn take_notes(&mut self) -> Vec<Diagnostic> {
        Vec::new()
    }

    /// Whether its last read, which gave nothing, stopped before the end
    /// of what it reads (a page of events its filter leaves out, with more
    /// behind it): the subscription reads again without waiting, but only
    /// after its stop and its caller's deadline, so a long filtered backlog
    /// still stops at once and still idles on time.
    fn reading_on(&self) -> bool {
        false
    }

    /// Where its reads have got to, past events it read and left out: a
    /// cursor at or after the last event it gave, from which a reader
    /// opened again misses nothing it selects. `None`: no further than
    /// the subscription's own cursor.
    fn read_to(&self) -> Option<String> {
        None
    }

    /// The data of the failure its last read returned, as its operation's
    /// refusal carries it (a cursor the log can't resume after names the
    /// log's head), once; `None` when it has none.
    fn take_failure(&mut self) -> Option<serde_json::Value> {
        None
    }
}

/// A far deadline for hosts with no safety poll: a week, which the
/// doorbell splits into day-long receives no caller sees.
pub const IDLE_WAIT: Duration = Duration::from_secs(7 * 86_400);

/// Cancels a call that waits: sets its cancel flag
/// ([`crate::CallInputs::cancel`]) and closes each registered cancel
/// pipe, which wakes the waiter even if its store doorbell disappeared. The
/// interfaces cancel through this, never by setting the flag alone.
pub fn cancel(flag: &AtomicBool) {
    flag.store(true, Ordering::SeqCst);
    let key = std::ptr::from_ref(flag) as usize;
    let mut bells = CANCEL_BELLS.lock().unwrap_or_else(PoisonError::into_inner);
    for (_, _, wake) in bells.iter_mut().filter(|(k, ..)| *k == key) {
        wake.cancel();
    }
}

/// The private pipes a cancel closes, indexed by the cancel flag's
/// address. Each registered waiter keeps the flag alive.
static CANCEL_BELLS: Mutex<Vec<(usize, u64, wake::CancelWake)>> = Mutex::new(Vec::new());
static NEXT_BELL: AtomicU64 = AtomicU64::new(0);

/// One waiter's place in [`CANCEL_BELLS`], given up when it drops.
pub(crate) struct CancelBell(u64);

impl CancelBell {
    pub(crate) fn on(flag: &AtomicBool, waiter: &mut Waiter) -> Option<Self> {
        let wake = waiter.cancel_waker()?;
        let id = NEXT_BELL.fetch_add(1, Ordering::Relaxed);
        let key = std::ptr::from_ref(flag) as usize;
        CANCEL_BELLS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((key, id, wake));
        Some(Self(id))
    }
}

impl Drop for CancelBell {
    fn drop(&mut self) {
        CANCEL_BELLS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(_, id, _)| *id != self.0);
    }
}

/// What a typed stream operation gives: its subscription, or the refusal
/// with the data it carries (`R`; none by default).
pub type Subscribed<E, R = ()> = Result<Subscription<E>, Report<R>>;

/// A stream operation's events, pulled with [`Subscription::next`]
/// (DECISION 5, 2026-11-12: blocking, with no async runtime). A read page
/// stays buffered here, at most one page, and is never skipped: a
/// subscription opened again from [`Subscription::cursor`] reads the rest
/// again.
pub struct Subscription<E> {
    /// Its graph: every read and wait runs under the graph's write
    /// switch, as a call does.
    switch: Arc<Switch>,
    inputs: crate::CallInputs,
    source: Box<dyn Source<Event = E>>,
    buffered: VecDeque<E>,
    cursor: Option<String>,
    /// `None` for a source finished when it opened: it never waits, so
    /// it arms nothing.
    waiter: Option<Waiter>,
    stopped: Arc<AtomicBool>,
    nudge: Option<wake::Nudge>,
    /// The next `next` reads before it waits: a new subscription, each
    /// wake, and once a page is used up (a backlog can hold more pages).
    look: bool,
    /// What keeps the position of an event the caller handled
    /// ([`Subscription::keeping`]).
    keeper: Option<Box<Keeper>>,
    /// The cursor of the event given last, kept when the next is asked.
    unkept: Option<String>,
    /// Keeps this subscription's pipe registered for the call's [`cancel`].
    _bell: Option<CancelBell>,
}

/// Keeps a handled event's cursor as the subscriber's position.
type Keeper = dyn FnMut(&str) -> Result<(), Report<()>> + Send;

impl<E: 'static> Subscription<E> {
    /// A subscription to `source` from `after` (`None`: from the start), on
    /// the store of the graph `call` runs on. `mailbox` names the mailbox
    /// whose deliveries are all it looks for, so commits that deliver only
    /// to others don't wake it; `None` wakes on every commit (a watcher).
    /// On a graph opened read-only it writes nothing and makes nothing
    /// beside the store, now or later: it waits on a doorbell that is
    /// already there, or polls, and its source reads with store writes
    /// forbidden.
    pub fn new(
        call: &Call,
        mailbox: Option<&str>,
        after: Option<String>,
        source: impl Source<Event = E>,
    ) -> Self {
        Self::armed(call, call.store_path(), mailbox, after, source)
    }

    /// [`Subscription::new`] for a source whose writers ring their own
    /// doorbell, not the store's: it waits on the doorbell beside `bell`,
    /// as [`Waiter::arm`] takes it (the file or folder its writers ring),
    /// so commits to the store don't wake it. Every ring of that doorbell
    /// wakes it. On a graph opened read-only it makes nothing there.
    pub fn on(
        call: &Call,
        bell: &Path,
        after: Option<String>,
        source: impl Source<Event = E>,
    ) -> Self {
        Self::armed(call, Some(bell), None, after, source)
    }

    /// [`Subscription::new`] handing over a doorbell [`Waiter`] the caller
    /// already armed before fixing its start position (K8 §4 step 1).
    pub(crate) fn with_waiter(
        call: &Call,
        after: Option<String>,
        source: impl Source<Event = E>,
        waiter: Waiter,
    ) -> Self {
        let switch = Arc::clone(call.switch());
        let waiter = (!source.finished()).then_some(waiter);
        Self::finish(call, switch, after, source, waiter)
    }

    fn armed(
        call: &Call,
        bell: Option<&Path>,
        mailbox: Option<&str>,
        after: Option<String>,
        source: impl Source<Event = E>,
    ) -> Self {
        let switch = Arc::clone(call.switch());
        // A graph no git repository holds has no store to ring: it polls,
        // and its source's first read of the store is `io.git_failed`.
        let waiter = match bell {
            _ if source.finished() => None,
            Some(bell) => Some(
                call.inputs
                    .scope(|| switch.guarded(|| Waiter::arm_for(bell, mailbox)))
                    .with_safety_poll(call.wake_safety_poll()),
            ),
            None => Some(Waiter::polling(
                "the graph has no store: no git repository holds it",
            )),
        };
        Self::finish(call, switch, after, source, waiter)
    }

    fn finish(
        call: &Call,
        switch: Arc<Switch>,
        after: Option<String>,
        source: impl Source<Event = E>,
        mut waiter: Option<Waiter>,
    ) -> Self {
        let nudge = waiter.as_ref().map(Waiter::nudge);
        let bell = call
            .inputs
            .cancel
            .as_deref()
            .zip(waiter.as_mut())
            .and_then(|(flag, waiter)| CancelBell::on(flag, waiter));
        Self {
            switch,
            inputs: call.inputs.clone(),
            source: Box::new(source),
            buffered: VecDeque::new(),
            cursor: after,
            waiter,
            stopped: Arc::new(AtomicBool::new(false)),
            nudge,
            look: true,
            keeper: None,
            unkept: None,
            _bell: bell,
        }
    }

    /// The subscription with `keep` run for each event it gives once the
    /// caller asks for the next, so the caller has handled it: the
    /// position a subscriber keeps moves at least once, never past an
    /// event it didn't handle. A keep that fails ends the subscription
    /// with its refusal, as a read's error does.
    pub fn keeping(
        mut self,
        keep: impl FnMut(&str) -> Result<(), Report<()>> + Send + 'static,
    ) -> Self {
        self.keeper = Some(Box::new(keep));
        self
    }

    /// The next event, blocking until one comes or `until`
    /// ([`Item::Idle`]); `None` once stopped, or once a finished source's
    /// events are all given ([`Source::finished`]). The call's [`cancel`]
    /// (a long poll's) stops it as its stopper does, ringing it. A read's
    /// error ends the subscription; open it again from
    /// [`Subscription::cursor`].
    pub fn next(&mut self, until: Instant) -> Result<Option<Item<E>>, Report<()>> {
        // The caller asking again has handled the event given last.
        if let Some(cursor) = self.unkept.take()
            && let Some(keep) = self.keeper.as_mut()
        {
            self.inputs
                .scope(|| self.switch.guarded(|| keep(&cursor)))?;
        }
        // The look after the deadline: nothing then is Idle.
        let mut last = false;
        loop {
            if self.stopped.load(Ordering::Relaxed) || self.cancelled() {
                return Ok(None);
            }
            if let Some(event) = self.buffered.pop_front() {
                let cursor = self.source.cursor(&event);
                if self.keeper.is_some() {
                    self.unkept = Some(cursor.clone());
                }
                self.cursor = Some(cursor);
                return Ok(Some(Item::Event(event)));
            }
            if self.source.finished() {
                return Ok(None);
            }
            if std::mem::take(&mut self.look) {
                let (source, cursor) = (&mut self.source, self.cursor.as_deref());
                let page = self
                    .inputs
                    .scope(|| self.switch.guarded(|| source.read(cursor)))?;
                if !page.is_empty() {
                    if page.iter().any(|event| self.source.rung(event))
                        && let Some(waiter) = self.waiter.as_mut()
                    {
                        waiter.found();
                    }
                    self.buffered.extend(page);
                    // More may be waiting already: read again once these
                    // are given, before waiting.
                    self.look = true;
                    continue;
                }
                if self.source.reading_on() {
                    self.look = true;
                    if last || Instant::now() >= until {
                        return Ok(Some(Item::Idle));
                    }
                    continue;
                }
                if last {
                    return Ok(Some(Item::Idle));
                }
            }
            // Even past `until`, the wait takes the rings already queued,
            // so a caller whose deadlines always come first still reads.
            let stopped = Arc::clone(&self.stopped);
            let cancel = self.inputs.cancel.clone();
            let stop = move || {
                stopped.load(Ordering::Relaxed)
                    || cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst))
            };
            // A source that changes unrung looks again within its bound.
            let look_by = self
                .source
                .look_within()
                .map(|d| Instant::now() + d)
                .filter(|at| *at < until);
            // A safety look can bind the doorbell again: under the switch,
            // a read-only graph's never makes its folder.
            let Some(waiter) = self.waiter.as_mut() else {
                // Finished when it opened: nothing more comes.
                return Ok(None);
            };
            let wait_until = look_by.unwrap_or(until);
            // A stop rings the waiter's own socket ([`Subscription::stopper`],
            // [`Subscription::signal_stop`]), so a waiter on it is never
            // sliced to ask the flag: an idle one takes no timed wake. One
            // that polls, or that bound a new socket since its stoppers
            // took theirs, isn't reached by that ring, and asks the flag
            // every 200 ms instead. A call's cancel wakes its private pipe.
            let stop_rings = !waiter.polls()
                && waiter.nudge().path() == self.nudge.as_ref().and_then(wake::Nudge::path);
            let asked: Option<&dyn Fn() -> bool> = if stop_rings { None } else { Some(&stop) };
            match self
                .inputs
                .scope(|| self.switch.guarded(|| waiter.wait(wait_until, asked)))
            {
                // A ring, the safety look, or a replaced store (the
                // source opens it again): look.
                Woke::Rung | Woke::Safety | Woke::Stale => self.look = true,
                // The source's own bound, before the caller's deadline.
                Woke::Deadline if look_by.is_some() => self.look = true,
                // One last look before idling.
                Woke::Deadline => {
                    self.look = true;
                    last = true;
                }
                Woke::Stopped => return Ok(None),
            }
        }
    }

    /// Whether the call's cancel is set.
    fn cancelled(&self) -> bool {
        self.inputs
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
    }

    /// Where the subscription resumes: just after the last event
    /// [`Subscription::next`] gave, or the cursor it was opened at; `None`
    /// for the start.
    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    /// Where its reads have got to with nothing more to give
    /// ([`Source::read_to`]): past the events its selection left out, so
    /// a subscription opened again there neither misses an event it
    /// selects nor reads those again. Its cursor when the source can't
    /// say, and `None` for the start.
    pub fn read_to(&self) -> Option<String> {
        if !self.buffered.is_empty() {
            return self.cursor.clone();
        }
        self.source.read_to().or_else(|| self.cursor.clone())
    }

    /// What stops it from any thread, at once: an armed wait is woken
    /// through its own socket, and a polling one asks within 200 ms.
    pub fn stopper(&self) -> Stopper {
        let stopped = Arc::clone(&self.stopped);
        let nudge = self.nudge.clone();
        Stopper::new(move || {
            stopped.store(true, Ordering::Relaxed);
            if let Some(nudge) = &nudge {
                nudge.send();
            }
        })
    }

    /// What a signal handler stops it with, since a handler may only set
    /// a flag and write a byte: the flag [`Subscription::stopper`] sets,
    /// and the socket its ring goes to. Register both for the signal, the
    /// flag first (signal-hook runs a signal's actions in the order they
    /// were registered), then a byte to the socket
    /// (`signal_hook::low_level::pipe` on a datagram socket connected to
    /// it): the wait then wakes at once and finds the flag set. A signal
    /// whose byte can't be registered must keep its default action, since
    /// a waiter on its socket asks the flag only when woken. With no socket
    /// (a waiter that polls), the flag alone stops it within 200 ms.
    pub fn signal_stop(&self) -> SignalStop {
        SignalStop {
            flag: Arc::clone(&self.stopped),
            socket: self
                .nudge
                .as_ref()
                .and_then(wake::Nudge::path)
                .map(Path::to_path_buf),
        }
    }

    /// How it waits, when there's something to say (it polls the store
    /// instead of waiting on the doorbell, and why), and the side files a
    /// read-only graph's reads saw appear ([`Call::run`]'s warning): each
    /// note once.
    pub fn take_notes(&mut self) -> Vec<Diagnostic> {
        let mut notes: Vec<Diagnostic> = self
            .waiter
            .as_mut()
            .map(Waiter::take_notes)
            .unwrap_or_default()
            .iter()
            .map(|note| Diagnostic::warning(crate::wake::code(note), note.message()))
            .collect();
        notes.extend(self.source.take_notes());
        notes.extend(crate::call::side_file_warnings(&self.switch));
        notes
    }

    /// The data of the failure [`Subscription::next`] returned last, as
    /// the operation's refusal before the stream would carry it
    /// ([`Source::take_failure`]), once.
    pub fn take_failure(&mut self) -> Option<serde_json::Value> {
        self.source.take_failure()
    }

    /// What rings this subscription's own doorbell socket, for a watch of
    /// the source's that finds news no store write announces; `None` for
    /// one that never waits.
    pub(crate) fn nudge(&self) -> Option<wake::Nudge> {
        self.nudge.clone()
    }
}

/// [`Subscription::signal_stop`]'s parts.
#[derive(Debug, Clone)]
pub struct SignalStop {
    /// Set, the subscription's `next` returns `None` at its next wake.
    pub flag: Arc<AtomicBool>,
    /// The socket a byte wakes its wait through; `None` for a waiter that
    /// polls, which asks the flag every 200 ms.
    pub socket: Option<std::path::PathBuf>,
}

impl<E> std::fmt::Debug for Subscription<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("cursor", &self.cursor)
            .field("buffered", &self.buffered.len())
            .field("waiter", &self.waiter)
            .finish()
    }
}

impl<E: Serialize + Send + 'static> Subscription<E> {
    /// The JSON form every interface but a linked host reads: each event
    /// as its cursor and its JSON text.
    pub fn into_feed(self) -> Box<dyn Feed> {
        Box::new(Json(self))
    }
}

/// [`Subscription::into_feed`]'s form.
struct Json<E>(Subscription<E>);

impl<E: Serialize + Send + 'static> Feed for Json<E> {
    fn next(&mut self, until: Instant) -> Result<Option<Item<Event>>, Report<()>> {
        let before = self.0.cursor.clone();
        let event = match self.0.next(until)? {
            Some(Item::Event(event)) => event,
            Some(_) => return Ok(Some(Item::Idle)),
            None => return Ok(None),
        };
        let data = match serde_json::to_string(&event) {
            Ok(data) => data,
            Err(e) => {
                // Not given, so not passed: the cursor stays before it, a
                // subscription opened again from there reads it again, and
                // a keeper never keeps it.
                self.0.buffered.push_front(event);
                self.0.cursor = before;
                self.0.unkept = None;
                return Err(Report::refused(
                    mdkg_graph::ErrorKind::Failure,
                    Diagnostic::error(
                        Code::ApiUnsupported,
                        format!("an event can't be encoded: {e}"),
                    ),
                ));
            }
        };
        let id = self.0.cursor().unwrap_or_default().to_owned();
        Ok(Some(Item::Event(Event { id, data })))
    }

    fn cursor(&self) -> Option<&str> {
        self.0.cursor()
    }

    fn stopper(&self) -> Stopper {
        self.0.stopper()
    }

    fn take_notes(&mut self) -> Vec<Diagnostic> {
        self.0.take_notes()
    }
}

impl Call {
    /// [`Call::stream`] for a linked host that holds the typed request and
    /// keeps the typed events (to print them as text, say): `op`'s own
    /// registry stream handler is given `req` in place of a JSON body, and
    /// its subscription, or its refusal's data, is given back unencoded,
    /// opened through `stream` under the same admission, actor check and
    /// write switch. A request, event or refusal that isn't the handler's
    /// own type is refused (`api.unsupported`), as is a stream whose family
    /// hasn't moved.
    pub fn stream_as<Req, E, R>(&self, op: &str, req: Req) -> Subscribed<E, R>
    where
        Req: Send + 'static,
        E: 'static,
        R: 'static,
    {
        let typed = crate::op::Typed {
            request: Box::new(req),
            data: std::any::TypeId::of::<E>(),
            refusal: Some(std::any::TypeId::of::<R>()),
        };
        let request = mdkg_ops::Request {
            op: self.row(op).map_or("", |row| row.name),
            body: serde_json::Value::Null,
        };
        let (opened, reply) = self.stream_in(op, &request, Some(typed));
        match opened {
            Ok(_) => match reply.map(|reply| reply.downcast::<Subscription<E>>()) {
                Some(Ok(sub)) => Ok(*sub),
                // A feed from a handler that took no typed request.
                _ => Err(crate::call::mistyped(op, "request")),
            },
            Err(refused) if refused.data.is_some() => Err(crate::call::mistyped(op, "request")),
            Err(Report {
                diagnostics,
                failure,
                busy,
                ..
            }) => {
                let data = match reply.map(|reply| reply.downcast::<R>()) {
                    None => None,
                    Some(Ok(data)) => Some(*data),
                    Some(Err(_)) => return Err(crate::call::mistyped(op, "refusal")),
                };
                Err(Report {
                    data,
                    diagnostics,
                    failure,
                    busy,
                })
            }
        }
    }
}

/// The feed a typed open returns in place of the JSON one, which
/// [`Call::stream_as`] drops: the subscription itself went to the host.
pub(crate) fn kept() -> Box<dyn Feed> {
    Box::new(Kept)
}

/// [`kept`]'s feed: nothing, ever.
struct Kept;

impl Feed for Kept {
    fn next(&mut self, _: Instant) -> Result<Option<Item<Event>>, Report<()>> {
        Ok(None)
    }

    fn cursor(&self) -> Option<&str> {
        None
    }

    fn stopper(&self) -> Stopper {
        Stopper::new(|| {})
    }

    fn take_notes(&mut self) -> Vec<Diagnostic> {
        Vec::new()
    }
}
