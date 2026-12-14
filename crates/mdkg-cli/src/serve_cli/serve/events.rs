//! `GET /v1/events`: the event stream as SSE, each `data:` line the line
//! `mdkg msg watch --json` prints, because both are the kernel's one stream
//! (`mdkg_api::events::watch`, msg.watch's stream handler), opened in this
//! process through the registry's dispatcher. So the two transports can't
//! drift apart, and no child process runs.
//!
//! - **The query** is the request: `after` (a cursor, or `start`), `types`
//!   (comma-separated), `channel` (repeatable), `mailbox`. Anything else,
//!   or a repeated `after` or `mailbox`, is refused. `Last-Event-ID` is
//!   never read: a client resumes with `after`.
//! - **The actor** is the request's `Mdkg-Actor`, required as an
//!   operation's is; on loopback the call's caller is unidentified. It
//!   names who reads, never what: the query alone selects.
//! - **A refusal at the start** (a bad or reset cursor) is the envelope
//!   `msg watch` gives, with its failure's status.
//! - **The frames:** an event's SSE `id:` is its `cursor` when it's
//!   durable, its `event:` its `type`. A failure after the start is a last
//!   `mdkg.stream.error` frame.
//! - **The end:** when `serve` drains, each stream gets one last
//!   `mdkg.stream.error` frame with `api.draining`, then closes. A client
//!   resumes from its last `id:` (see docs/api.md).
//!
//! The subscription runs on a thread of its own, blocked on the store's
//! doorbell with no deadline, so an idle stream reads nothing on a timer;
//! the frames it gives are buffered for the connection's writer. Dropping
//! the stream stops it.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use mdkg_api::events::{StreamEvent, WatchRequest};
use mdkg_api::sub::Stopper;
use mdkg_api::{ErrorKind, OpSpec};
use mdkg_format::{Code, Diagnostic};
use mdkg_serve::http::HeadExt;
use mdkg_wire::codec::{RequestHead, Response};
use serde_json::json;

use super::binary::Binary;
use super::local::{Peer, envelope, refusal};

/// The events stream's row when `method path` is its served route: the
/// merged table's `msg.watch` ([`crate::registry::ops`]), so the stream
/// is served only while that row is a stream with this route, and a
/// missing row or route leaves no endpoint.
pub fn routed(method: &str, path: &str) -> Option<&'static OpSpec> {
    routed_in(crate::registry::ops(), method, path)
}

fn routed_in(ops: &'static [OpSpec], method: &str, path: &str) -> Option<&'static OpSpec> {
    ops.iter().find(|op| {
        op.name == "msg.watch"
            && op.stream.is_some()
            && op
                .http
                .is_some_and(|r| r.method.as_str() == method && r.path == path)
    })
}

/// Frames buffered between the subscription and the client: past this
/// the subscription waits for the writer, so a slow client slows it, never
/// serve's memory.
const BUFFER: usize = 1024;

/// How long the subscription's thread blocks with nothing new before it
/// waits again: the doorbell splits it into day-long receives.
const IDLE_BLOCK: Duration = Duration::from_secs(7 * 86_400);

/// What opens the stream.
#[derive(Debug, Clone)]
pub struct Watch {
    /// serve's own program, checked before each stream opens.
    pub binary: Arc<Binary>,
    /// The graph's root.
    pub root: PathBuf,
}

/// An open stream: the frames its subscription gives.
pub struct Stream {
    frames: Receiver<Next>,
    /// Stops the subscription's thread when the stream is dropped.
    stop: Stopper,
    /// The last durable cursor sent, for the closing frame's `head`.
    last: Option<String>,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream").finish_non_exhaustive()
    }
}

/// What a stream gives next.
pub enum Next {
    /// A line: its `id:` (a durable event's cursor), its `event:` (its
    /// type) and the line itself.
    Frame(Option<String>, String, String),
    /// Nothing yet.
    Idle,
    /// The stream ended.
    Ended,
}

fn bad(reason: &str) -> Response {
    refusal(
        ErrorKind::Usage,
        Diagnostic::error(Code::UsageInvalidArguments, reason),
    )
}

/// The request's query as `msg watch`'s request, each value data whatever
/// it starts with.
pub fn request(head: &RequestHead) -> Result<WatchRequest, Response> {
    let pairs = head
        .query_pairs()
        .map_err(|_| bad("the query isn't well formed"))?;
    let mut req = WatchRequest::default();
    let mut queue = None;
    let mut idle_wal = None;
    for (name, value) in pairs {
        match name.as_str() {
            "after" if req.after.is_none() => {
                if value.is_empty() {
                    return Err(refusal(
                        ErrorKind::Usage,
                        Diagnostic::error(Code::ApiBadCursor, "after is empty"),
                    ));
                }
                req.after = Some(value);
            }
            "mailbox" if req.mailbox.is_none() => req.mailbox = Some(value),
            "agent" if req.agent.is_none() => req.agent = Some(value),
            "queue" if queue.is_none() => {
                queue = Some(
                    value
                        .parse::<bool>()
                        .map_err(|_| bad("queue takes true or false"))?,
                );
            }
            "idle_wal" if idle_wal.is_none() => {
                idle_wal = Some(match value.as_str() {
                    "refuse" => mdkg_api::events::IdleWal::Refuse,
                    "wait" => mdkg_api::events::IdleWal::Wait,
                    _ => return Err(bad("idle_wal takes refuse or wait")),
                });
            }
            "types" => req.types.extend(
                value
                    .split(',')
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned),
            ),
            "channel" => req.channel.push(value),
            "after" | "mailbox" | "agent" | "queue" | "idle_wal" => {
                return Err(bad("a query parameter is repeated"));
            }
            _ => {
                return Err(bad(
                    "the events stream takes after, types, channel, mailbox, agent, queue and idle_wal",
                ));
            }
        }
    }
    req.queue = queue.unwrap_or(false);
    req.idle_wal = idle_wal.unwrap_or_default();
    Ok(req)
}

impl Watch {
    pub fn new(binary: Arc<Binary>, root: PathBuf) -> Self {
        Self { binary, root }
    }

    /// Opens the stream for the request, as `actor`, the request's
    /// `Mdkg-Actor` (none, or a blank one, is refused as an operation's
    /// is: never the checkout's own actor), from `peer`: a stream, or the
    /// envelope its start refused with. Its query alone selects what it
    /// streams.
    pub fn open(
        &self,
        op: &'static OpSpec,
        head: &RequestHead,
        actor: Option<&str>,
        peer: Peer,
    ) -> Result<Stream, Response> {
        let req = request(head)?;
        let actor = actor.unwrap_or_default();
        crate::ops_exec::served::require_actor(op, actor).map_err(|report| Response {
            status: mdkg_ops::codes::http_status(Some(op), &report),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: report
                .data
                .map(|data| serde_json::to_vec(&data).unwrap_or_default())
                .unwrap_or_default(),
        })?;
        // Once serve's program was replaced, nothing more opens: it drains.
        self.binary.program()?;
        let on = self.on(actor, peer);
        let (sub, notes) =
            crate::dispatch::open_stream::<_, _, mdkg_api::events::WatchRefusal>(op, req, on, None)
                .map_err(|report| {
                    let status = mdkg_ops::codes::http_status(
                        Some(op),
                        &mdkg_ops::wire::Report::<()> {
                            data: None,
                            diagnostics: report.diagnostics.clone(),
                            failure: report.failure,
                            busy: false,
                        },
                    );
                    let data = report
                        .data
                        .and_then(|r| r.head)
                        .map(|head| json!({ "head": head }));
                    envelope(
                        &mdkg_api::envelope::schema_id("msg.watch"),
                        status,
                        data,
                        &report.diagnostics,
                    )
                })?;
        log_notes(notes);
        let stop = sub.stopper();
        let (tx, frames) = std::sync::mpsc::sync_channel(BUFFER);
        std::thread::spawn(move || follow(sub, &tx));
        Ok(Stream {
            frames,
            stop,
            last: None,
        })
    }

    /// The call a stream runs as: `actor`, and on loopback, which has no
    /// peer pid, with its caller unidentified, as an operation's call is.
    fn on(&self, actor: &str, peer: Peer) -> crate::dispatch::On<'_> {
        crate::dispatch::On {
            root: &self.root,
            actor: Some(actor.to_owned()),
            caller: mdkg_api::Caller {
                mark: None,
                actor: None,
                ..mdkg_api::Caller::this_process()
            },
            options: crate::dispatch::options(mdkg_api::Upgrade::for_this_process(), false),
            transport: mdkg_api::Transport::Http,
            idempotency_key: None,
            traceparent: None,
            leases: mdkg_api::leases::inputs::Admission::paths_and_nodes(),
            cancel: None,
            now_ms: None,
            caller_unidentified: peer == Peer::Loopback,
        }
    }
}

/// The subscription's thread: each event as a frame, a failure as the
/// last one, until it ends, fails or the stream is dropped. Its notes go
/// to serve's log.
fn follow(mut sub: mdkg_api::sub::Subscription<StreamEvent>, tx: &SyncSender<Next>) {
    loop {
        let next = sub.next(Instant::now() + IDLE_BLOCK);
        log_notes(sub.take_notes());
        let frame = match next {
            Ok(Some(mdkg_api::Item::Event(event))) => frame(&event),
            Ok(Some(_)) => continue,
            Ok(None) => return,
            Err(report) => {
                let head = sub
                    .take_failure()
                    .and_then(|d| d["head"].as_str().map(str::to_owned));
                let _ = tx.send(error_frame(&report.diagnostics, sub.cursor(), head));
                return;
            }
        };
        if tx.send(frame).is_err() {
            return;
        }
    }
}

/// A stream's notes, to serve's log: those its open had, before the
/// stream's first wait, and those each read has after it.
fn log_notes(notes: Vec<Diagnostic>) {
    for note in notes {
        super::log::line(
            "warn",
            "serve.events_note",
            json!({"code": note.code.as_str(), "message": note.message}),
        );
    }
}

/// An event's frame: its line as `msg watch` prints it.
fn frame(event: &StreamEvent) -> Next {
    let line = serde_json::to_string(event).unwrap_or_default();
    let id = event.durable.then(|| event.cursor.clone());
    Next::Frame(id, event.kind.clone(), line)
}

/// The last frame of a stream that failed after its start, at the
/// `cursor` it read to, naming the log's `head` when the failure gives it.
fn error_frame(diagnostics: &[Diagnostic], cursor: Option<&str>, head: Option<String>) -> Next {
    let cursor = cursor.map(str::to_owned);
    let line = closing(diagnostics, cursor.clone(), head.or(cursor));
    Next::Frame(None, mdkg_format::event_type::STREAM_ERROR.to_owned(), line)
}

/// An `mdkg.stream.error` line with `diagnostics`, at `cursor`, naming
/// `head`.
fn closing(diagnostics: &[Diagnostic], cursor: Option<String>, head: Option<String>) -> String {
    let diagnostics: Vec<_> = diagnostics
        .iter()
        .map(mdkg_api::envelope::DiagnosticOut::from)
        .collect();
    json!({
        "schema": "mdkg.api.event.v1",
        "id": uuid::Uuid::now_v7().to_string(),
        "cursor": cursor.unwrap_or_default(),
        "type": mdkg_format::event_type::STREAM_ERROR,
        "time": mdkg_format::time::rfc3339_ms(mdkg_format::time::now_ms()),
        "actor": "mdkg",
        "subjects": [],
        "durable": false,
        "data": {
            "diagnostics": diagnostics,
            "head": head,
        },
    })
    .to_string()
}

impl Stream {
    /// The next frame, waiting up to `wait`.
    pub fn next(&mut self, wait: Duration) -> Next {
        match self.frames.recv_timeout(wait) {
            Ok(next) => {
                if let Next::Frame(Some(id), ..) = &next {
                    self.last = Some(id.clone());
                }
                next
            }
            Err(RecvTimeoutError::Timeout) => Next::Idle,
            Err(RecvTimeoutError::Disconnected) => Next::Ended,
        }
    }

    /// The last frame of a drained stream: `mdkg.stream.error` with
    /// `api.draining`, its `head` the last cursor sent.
    pub fn draining_frame(&self) -> String {
        let d = Diagnostic::error(
            Code::ApiDraining,
            "serve is stopping; resume from your last id",
        )
        .with_hint("reconnect with ?after=<the last id you saw> once serve is back");
        closing(&[d], self.last.clone(), self.last.clone())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(query: &str) -> RequestHead {
        RequestHead {
            method: "GET".into(),
            path: "/v1/events".into(),
            query: Some(query.into()),
            headers: vec![],
        }
    }

    /// The stream is served at its row's route, and only while the merged
    /// table has that row with that route.
    #[test]
    fn the_stream_is_served_only_at_its_row_s_route() {
        let op = routed("GET", "/v1/events").expect("msg.watch is served");
        assert_eq!(op.name, "msg.watch");
        assert!(std::ptr::eq(
            op,
            crate::registry::find("msg.watch").unwrap()
        ));
        assert!(routed("POST", "/v1/events").is_none());
        assert!(routed("GET", "/v1/events:wait").is_none());
        let unrouted: &'static [OpSpec] = Box::leak(Box::new([OpSpec { http: None, ..*op }]));
        assert!(routed_in(unrouted, "GET", "/v1/events").is_none());
        let others: &'static [OpSpec] =
            Box::leak(Box::new([*crate::registry::find("msg.inbox").unwrap()]));
        assert!(routed_in(others, "GET", "/v1/events").is_none());
    }

    /// A stream runs as the actor its request names, and on loopback with
    /// its caller unidentified, as an operation's call does.
    #[test]
    fn a_stream_runs_as_its_request_s_actor_unidentified_on_loopback() {
        let watch = Watch::new(
            Arc::new(super::super::binary::Binary::fixed(std::path::Path::new(
                "/nonexistent",
            ))),
            PathBuf::from("/nonexistent"),
        );
        let on = watch.on("alice", Peer::Loopback);
        assert_eq!(on.actor.as_deref(), Some("alice"));
        assert!(on.caller_unidentified);
        let on = watch.on("alice", Peer::Unix { pid: Some(1) });
        assert_eq!(on.actor.as_deref(), Some("alice"));
        assert!(!on.caller_unidentified);
    }

    #[test]
    fn each_value_is_passed_as_data_whatever_it_starts_with() {
        let req = request(&head(
            "after=-h&types=a,b&channel=--help&channel=c&mailbox=m&queue=true&idle_wal=wait",
        ))
        .expect("request");
        assert_eq!(req.after.as_deref(), Some("-h"));
        assert!(req.queue);
        assert_eq!(req.types, ["a", "b"]);
        assert_eq!(req.channel, ["--help", "c"]);
        assert_eq!(req.mailbox.as_deref(), Some("m"));
        assert_eq!(req.idle_wal, mdkg_api::events::IdleWal::Wait);
        for bad in [
            "after=a&after=b",
            "mailbox=a&mailbox=b",
            "queue=false&queue=true",
            "queue=unknown",
            "idle_wal=refuse&idle_wal=wait",
            "idle_wal=unknown",
            "since=1",
            "after=",
        ] {
            assert!(request(&head(bad)).is_err(), "{bad}");
        }
    }

    /// GET /v1/events accepts `idle_wal` omitted (default `refuse`),
    /// `idle_wal=refuse`, and `idle_wal=wait`, and a writable served watch
    /// treats all three identically (a no-op on a writable open).
    #[test]
    fn k8_http_events_accepts_idle_wal_query_param() {
        assert_eq!(
            request(&head("")).unwrap().idle_wal,
            mdkg_api::events::IdleWal::Refuse
        );
        assert_eq!(
            request(&head("idle_wal=refuse")).unwrap().idle_wal,
            mdkg_api::events::IdleWal::Refuse
        );
        assert_eq!(
            request(&head("idle_wal=wait")).unwrap().idle_wal,
            mdkg_api::events::IdleWal::Wait
        );
    }
}
