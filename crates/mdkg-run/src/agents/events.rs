//! `agents events`: the supervisors' lifecycle events, replayed from a
//! cursor (started, idle, turn started and ended, refused, faulted,
//! draining, exited, stopped, vanished). Reads only: nothing is written,
//! pruned or reconciled, and no lease is taken.
//!
//! A wait is a long poll, and a follow a stream of pages ([`follow`], a
//! subscription). Both block on the coordinator store's doorbell, which
//! every append rings, so a reader looks again only when the store
//! changes; where the doorbell can't arm, it polls and says so once.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mdkg_api::wake::{self, Woke};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use mdkg_session::state;

use crate::supervise::events::{self, Page};
use mdkg_api::agents::in_git;
use mdkg_api::sub::{Source, Subscribed, Subscription};
use mdkg_api::wake::code as note_code;
use mdkg_api::{Call, op};

const DEFAULT_LIMIT: usize = 200;

/// The longest wait, in seconds: `msg wait`'s own.
pub const MAX_WAIT_SECS: u64 = 600;

/// `agents events`' data: one page of the log.
pub type EventsData = Page;

/// The page size `limit` asks for: 200 by default, 1 to [`events::MAX_PAGE`].
fn limit(limit: Option<usize>) -> Result<usize, GraphError> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > events::MAX_PAGE {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("`--limit` is 1 to {}", events::MAX_PAGE),
        ));
    }
    Ok(limit)
}

/// The run folder of the checkout whose top is `top`.
fn run_dir(top: &Path) -> Result<PathBuf, GraphError> {
    state::run_dir(top).map_err(mdkg_session::RunError::into_graph_error)
}

/// One read of the log from `after`; which supervisors are open, and
/// which run now, from their registry records (read-only).
fn read(dir: &Path, after: Option<&str>, limit: usize) -> Result<Page, GraphError> {
    events::read(dir, after, limit).map_err(mdkg_session::RunError::into_graph_error)
}

/// What a reader arms the doorbell for: the coordinator store.
fn doorbell(dir: &Path) -> Result<PathBuf, GraphError> {
    events::doorbell(dir).map_err(mdkg_session::RunError::into_graph_error)
}

/// Which supervisors a page shows open, by process image, and whether
/// each is live.
fn liveness(page: &Page) -> Vec<(String, Option<String>, bool)> {
    page.open
        .iter()
        .map(|o| (o.supervisor_id.clone(), o.incarnation.clone(), o.live))
        .collect()
}

/// Whether `page` answers a wait whose reader last saw `seen`: events, a
/// reset, or an open supervisor that started or stopped running.
fn news(page: &Page, seen: &[(String, Option<String>, bool)]) -> bool {
    !page.events.is_empty() || page.reset || liveness(page) != seen
}

/// The doorbell's notes, each once, as warnings.
#[derive(Debug, Default)]
struct Notes {
    said: BTreeSet<&'static str>,
    out: Vec<Diagnostic>,
}

impl Notes {
    fn hear(&mut self, n: &wake::Note) {
        let code = note_code(n);
        if self.said.insert(code.as_str()) {
            let what = match n {
                wake::Note::Polling(why) => {
                    format!("waiting by polling the supervisor event log: {why}")
                }
                wake::Note::Missed => format!(
                    "an event was appended without ringing the doorbell (an older mdkg, or a \
                     sandbox that refuses the send); polling every {} ms for the rest of this \
                     wait",
                    wake::fallback_poll().as_millis()
                ),
            };
            self.out.push(Diagnostic::warning(code, what));
        }
    }
}

/// Waits until a page from `after` has news for a reader that saw what
/// the first look shows, or `deadline` passes; then answers the page as
/// it is.
///
/// Only an append rings. A find with no events (an open supervisor found
/// gone, a log removed) is seen at the safety poll by design, so it isn't
/// taken as a writer that didn't ring (`msg.wake_missed`).
fn wait_page(
    dir: &Path,
    after: Option<&str>,
    limit: usize,
    deadline: Instant,
    safety_poll: Option<Duration>,
    notes: &mut Notes,
) -> Result<Page, GraphError> {
    let mut seen = None;
    let bell = doorbell(dir)?;
    loop {
        let mut waiter = wake::Waiter::arm(&bell).with_safety_poll(safety_poll);
        let woke = loop {
            for n in waiter.take_notes() {
                notes.hear(&n);
            }
            let page = read(dir, after, limit)?;
            let seen = seen.get_or_insert_with(|| liveness(&page));
            if news(&page, seen) {
                if !page.events.is_empty() {
                    waiter.found();
                    for n in waiter.take_notes() {
                        notes.hear(&n);
                    }
                }
                return Ok(page);
            }
            if Instant::now() >= deadline {
                break Woke::Deadline;
            }
            match waiter.wait(deadline, None) {
                Woke::Rung | Woke::Safety | Woke::Deadline => {}
                other => break other,
            }
        };
        match woke {
            // The store was removed or replaced: arm anew.
            Woke::Stale if Instant::now() < deadline => {}
            _ => return read(dir, after, limit),
        }
    }
}

/// One page of the log of the checkout whose top is `top`: the events
/// after `after` (from the start without one), at most `limit` of them.
/// With a `wait` of 1 to [`MAX_WAIT_SECS`] seconds, a page with nothing
/// new waits that long for news, then answers as it is: a long poll. A
/// reset, or an open supervisor found gone also answers it. The
/// doorbell's notes come back as warnings.
pub fn page(
    top: &Path,
    after: Option<&str>,
    limit_asked: Option<usize>,
    wait: Option<u64>,
    safety_poll: Option<Duration>,
) -> Result<(EventsData, Vec<Diagnostic>), GraphError> {
    let limit = limit(limit_asked)?;
    let wait = wait.unwrap_or(0);
    if wait > MAX_WAIT_SECS {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("`--wait` is 0 to {MAX_WAIT_SECS} seconds"),
        ));
    }
    let dir = run_dir(top)?;
    if wait == 0 {
        return Ok((read(&dir, after, limit)?, Vec::new()));
    }
    let mut notes = Notes::default();
    let deadline = Instant::now() + Duration::from_secs(wait);
    let page = wait_page(&dir, after, limit, deadline, safety_poll, &mut notes)?;
    Ok((page, notes.out))
}

/// `agents events`' request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventsRequest {
    /// Only events after this cursor: the last page's `cursor`.
    #[serde(default)]
    pub after: Option<String>,
    /// At most this many events, oldest first (default 200, at most 1000).
    #[serde(default, deserialize_with = "op::count")]
    #[schemars(with = "Option<u64>")]
    pub limit: Option<u64>,
    /// When nothing follows the cursor, wait up to this many seconds (at
    /// most 600) for news, then answer the page: a long poll.
    #[serde(default, deserialize_with = "op::count")]
    #[schemars(with = "Option<u64>")]
    pub wait: Option<u64>,
    /// A stream of pages: the CLI's `--follow`, not a request's.
    #[serde(default)]
    pub follow: bool,
}

/// `agents events` on the call's graph: one page of its supervisors'
/// lifecycle log, after a long poll when the request waits ([`page`]).
pub(crate) fn events(call: &Call, req: &EventsRequest) -> Report<EventsData> {
    if req.follow {
        return op::failed(
            GraphError::usage(
                Code::UsageInvalidArguments,
                "`follow` is a stream of pages, not one answer",
            )
            .with_hint("read a page, then ask again from its `cursor`, or wait with `wait`"),
        );
    }
    if let Err(e) = in_git(call) {
        return op::failed(e);
    }
    let limit = req.limit.map(|n| usize::try_from(n).unwrap_or(usize::MAX));
    match page(
        call.root(),
        req.after.as_deref(),
        limit,
        req.wait,
        call.wake_safety_poll(),
    ) {
        Ok((page, notes)) => Report {
            diagnostics: notes,
            ..Report::ok(page)
        },
        Err(e) => op::failed(e),
    }
}

/// `agents events --follow` on the call's graph: a subscription whose
/// events are the log's pages, from `after` (the start without one). The
/// first page comes at once; then a page each time there's news: events,
/// a reset, or an open supervisor that started or stopped running. It
/// waits on the coordinator store's doorbell, which every append rings.
pub(crate) fn follow(call: &Call, req: &EventsRequest) -> Subscribed<EventsData> {
    let opened = (|| {
        if req.wait.is_some() {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "`wait` is one page's long poll; a follow waits for each page",
            ));
        }
        let limit = limit(req.limit.map(|n| usize::try_from(n).unwrap_or(usize::MAX)))?;
        // A graph no git repository holds refuses as one page does.
        in_git(call)?;
        Ok((run_dir(call.root())?, limit))
    })();
    let (dir, limit) = opened.map_err(op::failed)?;
    let bell = doorbell(&dir).map_err(op::failed)?;
    let pages = Pages {
        dir,
        limit,
        seen: None,
        more: false,
    };
    Ok(Subscription::on(call, &bell, req.after.clone(), pages))
}

/// A follower's pages: the first at once, then each with news for what
/// the last one showed.
#[derive(Debug)]
struct Pages {
    dir: PathBuf,
    limit: usize,
    /// What the last page sent showed open; `None` before the first.
    seen: Option<Vec<(String, Option<String>, bool)>>,
    /// The last page sent said more follow: the next is sent as it is.
    more: bool,
}

impl Source for Pages {
    type Event = Page;

    fn read(&mut self, after: Option<&str>) -> Result<Vec<Page>, Report<()>> {
        // No store yet leaves no cursor: read from the start.
        let after = after.filter(|a| !a.is_empty());
        let page = read(&self.dir, after, self.limit).map_err(op::failed)?;
        let send = match &self.seen {
            None => true,
            Some(seen) => self.more || news(&page, seen),
        };
        if !send {
            return Ok(Vec::new());
        }
        self.seen = Some(liveness(&page));
        self.more = page.more;
        Ok(vec![page])
    }

    fn cursor(&self, page: &Page) -> String {
        page.cursor.clone().unwrap_or_default()
    }

    fn rung(&self, page: &Page) -> bool {
        !page.events.is_empty()
    }
}
