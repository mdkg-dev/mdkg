//! `serve --stdio`, the far side of a reach transport: each
//! request line on stdin ([`mdkg_api::reach::Line`]) is answered with one
//! line on stdout ([`mdkg_api::reach::Reply`]) carrying its id and this
//! build's protocol version, until stdin closes. Each request runs through
//! the CLI's own op table and dispatcher ([`crate::dispatch::answer`]),
//! acting as the actor it names, as serve's `Mdkg-Actor` is trusted, with
//! its caller unidentified: a turn or launcher check refuses it. The kernel
//! admits only `any`-class operations by agents, for the graph this serves
//! ([`mdkg_api::reach::answer_line`]). A read-only near call runs
//! read-only here; an MCP server's runs as MCP runs it, with MCP's own
//! restrictions and lease admission.

use std::io::{BufRead, Write as _};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};

/// The bounds on what serve holds of its peer's requests: a request line's
/// length, and how much of the lines read but not yet answered is held.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// The longest request line, its `\n` not counted.
    max_line: usize,
    /// The capacity of the lines read and not yet answered at which the
    /// reader stops reading.
    in_flight: usize,
    /// The count of lines read and not yet answered at which it stops.
    queue: usize,
}

impl Limits {
    /// The reach protocol's: one frame limit both ways, and room for one
    /// frame-sized line, or 32 lines, read ahead of their answers.
    const REACH: Self = Self {
        max_line: mdkg_api::reach::MAX_LINE,
        in_flight: mdkg_api::reach::MAX_LINE,
        queue: 32,
    };
}

/// What the reader hands the dispatcher, with what it was charged.
enum Frame {
    /// A request line.
    Line(Vec<u8>),
    /// A line over the limit, skipped: answered `api.too_large`.
    TooLong,
    /// stdin couldn't be read.
    Failed,
}

/// What the reader holds back: the lines read and not yet answered, by
/// count and capacity, and whether the dispatcher is gone. The reader
/// waits on `freed`, under `held`'s lock, for room; that's its only
/// parking place besides stdin itself.
struct Budget {
    limits: Limits,
    held: Mutex<Held>,
    freed: Condvar,
}

#[derive(Debug, Default)]
struct Held {
    bytes: usize,
    frames: usize,
    gone: bool,
    /// How many times the reader parked for room, for tests to wait on.
    #[cfg(test)]
    parks: usize,
}

impl Budget {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            held: Mutex::default(),
            freed: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until another line may be read: false once the dispatcher is
    /// gone.
    fn wait_room(&self) -> bool {
        let mut held = self.lock();
        let full = |h: &Held| h.bytes >= self.limits.in_flight || h.frames >= self.limits.queue;
        if !held.gone && full(&held) {
            #[cfg(test)]
            {
                held.parks += 1;
                self.freed.notify_all();
            }
            while !held.gone && full(&held) {
                held = self
                    .freed
                    .wait(held)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        !held.gone
    }

    fn charge(&self, bytes: usize) {
        let mut held = self.lock();
        held.bytes += bytes;
        held.frames += 1;
    }

    fn release(&self, bytes: usize) {
        let mut held = self.lock();
        held.bytes = held.bytes.saturating_sub(bytes);
        held.frames = held.frames.saturating_sub(1);
        self.freed.notify_all();
    }

    /// The dispatcher is gone: a parked reader returns.
    fn close(&self) {
        self.lock().gone = true;
        self.freed.notify_all();
    }
}

/// Closes the budget however the dispatcher returns.
struct Closing<'a>(&'a Budget);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The reader thread: each line of `input` to `frames`, charged to
/// `budget`, until the input ends or the dispatcher is gone. It waits for
/// input before it waits for room, so the end of the input is seen while
/// the lines it already read run, a long poll among them: then it cancels
/// `closed`, which ends that poll `api.draining`. Lines still unread when
/// it waits for room hide the end from it; [`watch_hangup`] sees it then.
/// A blank line is dropped unanswered.
fn read_frames(
    input: &mut impl BufRead,
    budget: &Budget,
    frames: &mpsc::Sender<(Frame, usize)>,
    closed: &AtomicBool,
) {
    loop {
        match input.fill_buf() {
            Ok([]) => break,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                budget.charge(0);
                frames.send((Frame::Failed, 0)).ok();
                break;
            }
        }
        if !budget.wait_room() {
            return;
        }
        let mut line = Vec::new();
        let (frame, cost) =
            match mdkg_api::reach::read_line(input, &mut line, budget.limits.max_line) {
                Ok(mdkg_api::reach::Frame::End) => break,
                Ok(mdkg_api::reach::Frame::Line) if line.iter().all(u8::is_ascii_whitespace) => {
                    continue;
                }
                Ok(mdkg_api::reach::Frame::Line) => {
                    line.shrink_to_fit();
                    let cost = line.capacity();
                    (Frame::Line(line), cost)
                }
                Ok(mdkg_api::reach::Frame::TooLong) => (Frame::TooLong, 0),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => (Frame::Failed, 0),
            };
        let failed = matches!(frame, Frame::Failed);
        budget.charge(cost);
        if frames.send((frame, cost)).is_err() {
            return;
        }
        if failed {
            break;
        }
    }
    // The near side is gone: a wait running for it stops.
    mdkg_api::sub::cancel(closed);
}

/// Watches for a hang-up so a long poll can release its lease even while
/// the reader is parked on a full budget. On Apple targets, XNU maps a
/// `POLLHUP` request to a one-shot read filter that ordinary data can
/// consume before the writer closes. For anonymous pipes we request
/// `POLLOUT` instead. On the read end, XNU's `pipe_kqfilter` makes the
/// write filter fire only at EOF, which `poll` reports as `POLLHUP` even
/// with unread data in the pipe.
///
/// On macOS and other Apple targets, every other kind of stdin, including
/// sockets, named FIFOs, ttys and ptys, keeps the `POLLHUP` request. If
/// data consumes that filter, only the reader reaching EOF detects the
/// close, which can take until the long poll times out.
///
/// Other targets request `POLLHUP`, plus `POLLRDHUP` on Linux and Android.
/// Only a hang-up or error cancels the wait. A `POLLNVAL` result leaves
/// cancellation to the reader.
fn watch_hangup(input: impl std::os::fd::AsFd, closed: &AtomicBool) {
    use rustix::event::{PollFd, PollFlags, poll};
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let hangup = PollFlags::HUP | PollFlags::RDHUP;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let hangup = PollFlags::HUP;
    #[cfg(target_vendor = "apple")]
    let mut interest = {
        use rustix::fs::{FileType, fstat};

        // XNU's pipe_stat leaves the device zero, unlike a named FIFO.
        if fstat(&input)
            .is_ok_and(|st| st.st_dev == 0 && FileType::from_raw_mode(st.st_mode) == FileType::Fifo)
        {
            PollFlags::OUT
        } else {
            hangup
        }
    };
    #[cfg(not(target_vendor = "apple"))]
    let mut interest = hangup;
    loop {
        let mut fds = [PollFd::new(&input, interest)];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return,
        }
        let events = fds[0].revents();
        if events.intersects(hangup | PollFlags::ERR) {
            mdkg_api::sub::cancel(closed);
            return;
        }
        // XNU's EVFILT_WRITE on a pipe's read end should fire only at EOF.
        // If a kernel reports writability instead, fall back once to POLLHUP.
        if interest == PollFlags::OUT && events.contains(PollFlags::OUT) {
            interest = hangup;
        } else {
            return;
        }
    }
}

/// The answer to a line over the limit, which is never parsed: no id.
fn too_large(max_line: usize) -> mdkg_api::reach::Reply {
    mdkg_api::reach::refusal(
        String::new(),
        "serve",
        mdkg_api::GraphError::usage(
            mdkg_format::Code::ApiTooLarge,
            format!("the request line is over {max_line} bytes"),
        ),
    )
}

/// Answers request lines until stdin closes; 0 then, 1 when stdout is gone,
/// stdin can't be read, or the graph has no id to serve (the near side
/// reads it as unreachable). A long poll running when stdin closes is
/// cancelled; other requests read before the close run to the end. A line
/// over [`mdkg_api::reach::MAX_LINE`] is answered `api.too_large`, and
/// while the lines read and not yet answered fill [`Limits::REACH`], no
/// more is read, so a peer that doesn't read its answers stalls on its own
/// writes; stdin's hang-up still cancels then ([`watch_hangup`]). `gate`
/// is the ref-mode graph's committed authority.
pub fn serve(root: &Path, gate: Option<&mdkg_api::graph_ref::Authority>, name: Option<&str>) -> u8 {
    let (served, peer) =
        match mdkg_api::reach::peer::bind(root, gate, name, &crate::config_cmd::caller_env()) {
            Ok(bound) => bound,
            Err(e) => return refuse_startup(e),
        };
    let mut watches = Watches {
        root,
        armed: Default::default(),
    };
    let limits = Limits::REACH;
    let budget = Arc::new(Budget::new(limits));
    // A reader thread takes the lines, so stdin closing is seen while a
    // request runs: a long poll then running (`msg.wait`, with a named
    // watch's lease) is cancelled, as a gone loopback client's is, and ends
    // `api.draining`, releasing what it holds.
    let closed = Arc::new(AtomicBool::new(false));
    {
        // Detached: it ends at the hang-up, or with the process. Without
        // it, the reader's own end of input still cancels.
        let closed = Arc::clone(&closed);
        std::thread::Builder::new()
            .name("serve-hangup".into())
            .spawn(move || watch_hangup(std::io::stdin(), &closed))
            .ok();
    }
    let (lines, incoming) = mpsc::channel::<(Frame, usize)>();
    let reader = {
        let closed = Arc::clone(&closed);
        let budget = Arc::clone(&budget);
        // Named, so a test can find it parked among serve's threads.
        std::thread::Builder::new()
            .name("serve-stdin".into())
            .spawn(move || {
                read_frames(&mut std::io::stdin().lock(), &budget, &lines, &closed);
            })
            .expect("spawn serve's stdin reader")
    };
    let _closing = Closing(&budget);
    let mut output = std::io::stdout().lock();
    loop {
        let Ok((frame, cost)) = incoming.recv() else {
            drop(incoming);
            reader.join().ok();
            return 0;
        };
        let mut is_wait = false;
        let reply = match frame {
            Frame::Failed => return 1,
            Frame::TooLong => too_large(limits.max_line),
            Frame::Line(line) => mdkg_api::reach::answer_line_checked(
                &line,
                &served,
                |name| crate::registry::ops().iter().find(|op| op.name == name),
                |req| match &peer {
                    Some(p) => p.admit(root, req),
                    None => Ok(None),
                },
                |op, req, warning| {
                    is_wait = op.name == "msg.wait";
                    watches.dispatch(op, req, peer.as_ref(), &closed, warning)
                },
            ),
        };
        let written = serde_json::to_string(&reply)
            .map_err(std::io::Error::other)
            .and_then(|text| writeln!(output, "{text}"))
            .and_then(|()| output.flush());
        budget.release(cost);
        let fenced = is_wait
            && reply.envelope["diagnostics"]
                .as_array()
                .is_some_and(|ds| ds.iter().any(|d| d["code"] == "msg.watch_fenced"));
        if written.is_err() || fenced {
            return 1;
        }
    }
}

/// The answer `refuse_startup` gives its one request, at most `max_line`
/// bytes of it read: the startup failure `e`, with the request's id, or
/// `api.too_large` for a line over the limit, which is never parsed. None
/// when there's no request.
fn startup_reply(
    input: &mut impl BufRead,
    e: mdkg_api::GraphError,
    max_line: usize,
) -> Result<mdkg_api::reach::Reply, mdkg_api::GraphError> {
    let mut line = Vec::new();
    match mdkg_api::reach::read_line(input, &mut line, max_line) {
        Ok(mdkg_api::reach::Frame::Line) => {
            let request: serde_json::Value = serde_json::from_slice(&line).unwrap_or_default();
            let id = request["id"].as_str().unwrap_or_default().to_owned();
            let command = crate::registry::ops()
                .iter()
                .find(|op| Some(op.name) == request["op"].as_str())
                .map_or_else(|| "serve".to_owned(), |op| op.cli.join("."));
            Ok(mdkg_api::reach::refusal(id, &command, e))
        }
        Ok(mdkg_api::reach::Frame::TooLong) => {
            report_startup(&e);
            Ok(too_large(max_line))
        }
        Ok(mdkg_api::reach::Frame::End) | Err(_) => Err(e),
    }
}

fn report_startup(e: &mdkg_api::GraphError) {
    eprintln!(
        "serve --stdio: {}: {}",
        e.code().as_str(),
        e.diagnostic.message
    );
}

pub(crate) fn refuse_startup(e: mdkg_api::GraphError) -> u8 {
    let reply = startup_reply(&mut std::io::stdin().lock(), e, Limits::REACH.max_line);
    match reply {
        Ok(reply) => {
            let mut out = std::io::stdout().lock();
            let _ = serde_json::to_writer(&mut out, &reply)
                .map_err(std::io::Error::other)
                .and_then(|()| writeln!(out))
                .and_then(|()| out.flush());
        }
        Err(e) => report_startup(&e),
    }
    1
}

struct Watches<'a> {
    root: &'a Path,
    armed: std::collections::BTreeSet<(String, String)>,
}

impl Watches<'_> {
    fn track(
        &mut self,
        mailbox: String,
        watch: String,
        done: bool,
        answer: &crate::dispatch::Answer,
    ) {
        if done {
            if answer.failure.is_none() {
                self.armed.remove(&(mailbox, watch));
            }
        } else if answer.failure.is_none()
            || answer.diagnostics.iter().any(|d| {
                matches!(
                    d.code,
                    mdkg_format::Code::MsgWaitTimeout | mdkg_format::Code::StoreDiskFull
                )
            })
        {
            self.armed.insert((mailbox, watch));
        }
    }

    fn dispatch(
        &mut self,
        op: &'static mdkg_api::OpSpec,
        req: mdkg_api::reach::Line,
        peer: Option<&mdkg_api::reach::peer::BoundPeer>,
        closed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
        warning: Option<mdkg_format::Diagnostic>,
    ) -> (serde_json::Value, u8) {
        let root = self.root;
        let watch = (op.name == "msg.wait")
            .then(|| req.body["watch"].as_str())
            .flatten()
            .map(str::to_owned);
        let mailbox = match req.interface {
            mdkg_api::reach::Interface::Mcp => req.actor.as_deref(),
            mdkg_api::reach::Interface::Cli => {
                req.body["mailbox"].as_str().or(req.actor.as_deref())
            }
        }
        .map(str::to_owned);
        let done = req.body["done"] == true || req.body["done"] == "true";
        // An MCP server's call keeps MCP's restrictions (its posts,
        // its member check, its lease targets); a CLI's is served.
        let (transport, leases) = match req.interface {
            mdkg_api::reach::Interface::Mcp => (
                mdkg_api::Transport::Mcp,
                mdkg_api::leases::inputs::Admission::paths_and_nodes().with_release_paths(),
            ),
            mdkg_api::reach::Interface::Cli => (mdkg_api::Transport::Remote, Default::default()),
        };
        let on = crate::dispatch::On {
            root,
            actor: req.actor,
            caller: mdkg_api::Caller {
                mark: None,
                actor: None,
                ..mdkg_api::Caller::this_process()
            },
            options: crate::dispatch::options(mdkg_api::Upgrade::for_this_process(), req.read_only),
            transport,
            idempotency_key: None,
            // The near call's own trace, when valid; never another
            // request's, and never this process's.
            traceparent: req
                .traceparent
                .clone()
                .filter(|t| mdkg_api::host::valid_traceparent(t)),
            leases,
            // Only a long poll is cancelled when stdin closes: a
            // request read before the close otherwise runs whole.
            cancel: op.long_poll().map(|_| std::sync::Arc::clone(closed)),
            now_ms: None,
            caller_unidentified: true,
        };
        // A read-only request reads the store as it is, opened
        // for this request only; nothing is held across requests.
        if req.read_only {
            mdkg_api::reach::ready_store_sides(root);
        }
        // Legacy lines cannot establish a named, non-overridden coordinator.
        // Neither the transport nor the operation body supplies a default.
        let origin = (op.name == "session.transition").then(|| {
            req.actor_origin
                .map_or((false, true), |a| (a.named, a.overridden))
        });
        let answer = match peer {
            Some(p) => {
                let mut inputs = mdkg_api::CallInputs::default();
                if let Some((named, overridden)) = origin {
                    inputs.actor_named = Some(named);
                    inputs.actor_override = Some(overridden);
                }
                inputs.peer_status = Some(p.status.clone());
                inputs.peer_mailbox = Some(p.status.mailbox.clone());
                if watch.is_some() {
                    inputs.watch_owner = req.watch_owner;
                }
                mdkg_api::store::with_peer_disk(root, p.min_free_bytes, || {
                    crate::dispatch::answer_peer(op, req.body, on, inputs, warning)
                })
            }
            None => match origin {
                Some(origin) => crate::dispatch::answer_with_actor(op, req.body, on, origin),
                None => crate::dispatch::answer(op, req.body, on),
            },
        };
        if let (Some(watch), Some(mailbox)) = (watch, mailbox) {
            self.track(mailbox, watch, done, &answer);
        }
        let exit = answer.failure.map_or(0, |kind| kind.exit_code());
        (answer.envelope, exit)
    }
}

impl Drop for Watches<'_> {
    fn drop(&mut self) {
        mdkg_api::mail::release_session_watches(self.root, &self.armed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_api::reach::peer::{BoundPeer, PEER_V1_MAX_VERBS, PeerStatus};
    use serde_json::{Value, json};

    /// A reader over a pipe, with `limits`: the pipe's writing end, the
    /// budget, the frames it sends, its cancel flag and its thread.
    struct Reading {
        input: Option<std::io::PipeWriter>,
        budget: Arc<Budget>,
        frames: mpsc::Receiver<(Frame, usize)>,
        closed: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Reading {
        fn start(limits: Limits) -> Self {
            let (pipe, input) = std::io::pipe().expect("pipe");
            let budget = Arc::new(Budget::new(limits));
            let closed = Arc::new(AtomicBool::new(false));
            let (tx, frames) = mpsc::channel();
            {
                let (pipe, closed) = (pipe.try_clone().expect("clone"), Arc::clone(&closed));
                std::thread::spawn(move || watch_hangup(pipe, &closed));
            }
            let thread = {
                let (budget, closed) = (Arc::clone(&budget), Arc::clone(&closed));
                std::thread::spawn(move || {
                    read_frames(&mut std::io::BufReader::new(pipe), &budget, &tx, &closed);
                })
            };
            Self {
                input: Some(input),
                budget,
                frames,
                closed,
                thread: Some(thread),
            }
        }

        fn send(&mut self, bytes: &[u8]) {
            self.input
                .as_mut()
                .expect("open")
                .write_all(bytes)
                .expect("write");
        }

        /// Waits until the reader parked for room `n` times; the deadline
        /// only keeps a broken reader from hanging the test.
        fn parked(&self, n: usize) -> std::sync::MutexGuard<'_, Held> {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut held = self.budget.lock();
            while held.parks < n {
                let left = until.saturating_duration_since(std::time::Instant::now());
                assert!(!left.is_zero(), "never parked: {held:?}");
                held = self.budget.freed.wait_timeout(held, left).expect("wait").0;
            }
            held
        }

        fn line(&self) -> (Vec<u8>, usize) {
            match self.frames.recv_timeout(std::time::Duration::from_secs(30)) {
                Ok((Frame::Line(line), cost)) => (line, cost),
                Ok(_) => panic!("not a line"),
                Err(e) => panic!("no frame: {e}"),
            }
        }

        fn join(&mut self) {
            self.thread
                .take()
                .expect("running")
                .join()
                .expect("the reader");
        }
    }

    fn line(n: usize, len: usize) -> Vec<u8> {
        let mut bytes = format!("{n:02}").into_bytes();
        bytes.resize(len, b'a');
        bytes.push(b'\n');
        bytes
    }

    /// Unanswered lines stop the reader once their capacity reaches the
    /// budget: what it holds is at most the budget and one line. Each line
    /// answered lets one more in, and all of them arrive, in order.
    #[test]
    fn the_reader_parks_at_its_byte_budget_and_resumes_as_lines_are_answered() {
        let limits = Limits {
            max_line: 64,
            in_flight: 128,
            queue: 32,
        };
        let mut r = Reading::start(limits);
        for n in 0..20 {
            r.send(&line(n, 59));
        }
        {
            let held = r.parked(1);
            assert_eq!(held.frames, 3, "{held:?}");
            assert!(
                held.bytes <= limits.in_flight + limits.max_line + 1,
                "{held:?}"
            );
        }
        let mut got = Vec::new();
        for n in 0..20 {
            let (bytes, cost) = r.line();
            assert_eq!(bytes, line(n, 59));
            assert!(cost >= bytes.len());
            got.push(n);
            r.budget.release(cost);
            let held = r.budget.lock();
            assert!(
                held.bytes <= limits.in_flight + limits.max_line + 1,
                "{held:?}"
            );
        }
        assert_eq!(got, (0..20).collect::<Vec<_>>());
        r.input = None;
        r.join();
        assert!(
            r.closed.load(std::sync::atomic::Ordering::SeqCst),
            "the end cancels"
        );
    }

    /// The count bound holds for lines however short, and blank lines are
    /// neither charged nor answered.
    #[test]
    fn the_reader_parks_at_its_frame_count_and_drops_blank_lines() {
        let limits = Limits {
            max_line: 64,
            in_flight: 1 << 20,
            queue: 4,
        };
        let mut r = Reading::start(limits);
        for _ in 0..20 {
            r.send(b"x\n");
        }
        let held = r.parked(1);
        assert_eq!(held.frames, 4, "{held:?}");
        drop(held);
        assert_eq!(r.frames.try_iter().count(), 4);

        let mut blank = Reading::start(limits);
        for _ in 0..10_000 {
            blank.send(b" \t\r\n");
        }
        blank.input = None;
        blank.join();
        assert_eq!(blank.frames.try_iter().count(), 0);
        let held = blank.budget.lock();
        assert_eq!((held.frames, held.bytes, held.parks), (0, 0, 0));
    }

    /// The dispatcher's going releases a reader parked on either bound,
    /// and the reader cancels nothing: the input didn't end.
    #[test]
    fn a_parked_reader_returns_when_the_dispatcher_is_gone() {
        for (limits, line) in [
            (
                Limits {
                    max_line: 64,
                    in_flight: 128,
                    queue: 32,
                },
                [vec![b'a'; 63], b"\n".to_vec()].concat(),
            ),
            (
                Limits {
                    max_line: 64,
                    in_flight: 1 << 20,
                    queue: 4,
                },
                b"x\n".to_vec(),
            ),
        ] {
            let mut r = Reading::start(limits);
            for _ in 0..20 {
                r.send(&line);
            }
            drop(r.parked(1));
            r.budget.close();
            r.join();
            assert!(!r.closed.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    /// A single request of the longest legal line fills the whole budget
    /// at the production ratio while it runs (its charge is held until its
    /// answer); the end of the input is still seen, and cancels it.
    #[test]
    fn the_end_of_input_cancels_even_when_one_line_fills_the_budget() {
        let limits = Limits {
            max_line: 64,
            in_flight: 64,
            queue: 32,
        };
        let mut r = Reading::start(limits);
        r.send(&[vec![b'a'; 64], b"\n".to_vec()].concat());
        let (bytes, cost) = r.line();
        assert_eq!(bytes.len(), 65);
        assert!(
            r.budget.lock().bytes >= limits.in_flight,
            "the budget is full"
        );
        // Not released: the request is still running.
        r.input = None;
        r.join();
        assert!(
            r.closed.load(std::sync::atomic::Ordering::SeqCst),
            "cancelled"
        );
        assert_eq!(
            r.budget.lock().parks,
            0,
            "it waited on the input, not for room"
        );
        r.budget.release(cost);
    }

    /// Lines left unread while the reader waits for room hide the end of
    /// the input from it, but not from the hang-up watcher: a running long
    /// poll is cancelled while the reader is still parked, and the lines it
    /// held are read and answered afterwards.
    #[test]
    fn the_end_of_input_cancels_while_the_reader_is_parked_for_room() {
        let limits = Limits {
            max_line: 64,
            in_flight: 64,
            queue: 32,
        };
        let mut r = Reading::start(limits);
        r.send(&[vec![b'a'; 64], b"\n".to_vec(), line(1, 10)].concat());
        // The long poll: read, charged, and not released while it runs.
        let (bytes, cost) = r.line();
        assert_eq!(bytes.len(), 65);
        drop(r.parked(1));
        // The parked reader can't prefetch this line into its BufReader,
        // so unread bytes remain in the kernel pipe when the writer closes.
        r.send(&line(2, 10));
        assert!(!r.closed.load(std::sync::atomic::Ordering::SeqCst));
        r.input = None;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !r.closed.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(std::time::Instant::now() < until, "never cancelled");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        {
            let held = r.budget.lock();
            assert_eq!((held.parks, held.frames), (1, 1), "still parked: {held:?}");
        }
        assert!(!r.thread.as_ref().expect("running").is_finished());
        r.budget.release(cost);
        assert_eq!(r.line().0, line(1, 10));
        assert_eq!(r.line().0, line(2, 10));
        r.join();
    }

    /// A line over the limit is answered in its turn, uncharged, and the
    /// next line is read intact.
    #[test]
    fn a_line_over_the_limit_is_a_too_large_frame_and_the_next_reads_whole() {
        let mut r = Reading::start(Limits {
            max_line: 64,
            in_flight: 128,
            queue: 32,
        });
        r.send(&[vec![b'a'; 65], b"\n".to_vec(), line(1, 10)].concat());
        match r.frames.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok((Frame::TooLong, 0)) => {}
            _ => panic!("not too long"),
        }
        assert_eq!(r.line().0, line(1, 10));
        r.input = None;
        r.join();
        let reply = too_large(64);
        assert_eq!((reply.id.as_str(), reply.exit), ("", 1));
        assert_eq!(
            reply.envelope["schema"], "mdkg.serve.v1",
            "{:?}",
            reply.envelope
        );
        assert_eq!(reply.envelope["diagnostics"][0]["code"], "api.too_large");
    }

    /// The one request a serve that couldn't start reads: an over-long one
    /// is refused as any is, and a valid one gets the startup failure with
    /// its id.
    #[test]
    fn a_startup_refusal_reads_its_request_within_the_limit() {
        let failure = || {
            mdkg_api::GraphError::usage(mdkg_format::Code::ConfigInvalid, "no graph id to serve")
        };
        let mut over = std::io::Cursor::new([vec![b'a'; 65], b"\n".to_vec()].concat());
        let reply = startup_reply(&mut over, failure(), 64).expect("a reply");
        assert_eq!(reply.id, "");
        assert_eq!(reply.envelope["diagnostics"][0]["code"], "api.too_large");
        let request = json!({"v": 1, "id": "q", "op": "coordination.status"}).to_string();
        let mut valid = std::io::Cursor::new(format!("{request}\n").into_bytes());
        let reply = startup_reply(&mut valid, failure(), 64).expect("a reply");
        assert_eq!(reply.id, "q");
        assert_eq!(reply.envelope["diagnostics"][0]["code"], "config.invalid");
        let mut none = std::io::Cursor::new(Vec::new());
        assert!(startup_reply(&mut none, failure(), 64).is_err());
    }

    #[test]
    fn disk_full_completion_keeps_the_watch_armed() {
        let mut watches = Watches {
            root: Path::new("."),
            armed: Default::default(),
        };
        let mailbox = "lane-a".to_owned();
        let watch = "loop".to_owned();
        let key = (mailbox.clone(), watch.clone());
        let full = crate::dispatch::Answer {
            envelope: Value::Null,
            failure: Some(mdkg_api::ErrorKind::Unavailable),
            diagnostics: vec![mdkg_format::Diagnostic::error(
                mdkg_format::Code::StoreDiskFull,
                "coordinator filesystem is full",
            )],
        };
        watches.track(mailbox.clone(), watch.clone(), false, &full);
        assert!(watches.armed.contains(&key));
        watches.track(mailbox.clone(), watch.clone(), true, &full);
        assert!(watches.armed.contains(&key));
        let complete = crate::dispatch::Answer {
            envelope: Value::Null,
            failure: None,
            diagnostics: Vec::new(),
        };
        watches.track(mailbox, watch, true, &complete);
        assert!(watches.armed.is_empty());
    }

    #[test]
    fn admitted_peer_calls_use_the_exact_mailbox_and_read_only_status() {
        let root = crate::dispatch::tests::graph("peer-status");
        let graph_id = "0192f3a0-0000-7000-8000-00000000a001";
        std::fs::write(
            root.join(".mdkg/config.json"),
            json!({"schema_version":3,"format_version":"0.7","graph_id":graph_id}).to_string(),
        )
        .unwrap();
        let defs = root.join(".mdkg/agents");
        std::fs::create_dir(&defs).unwrap();
        std::fs::write(defs.join("lane-a.json"), r#"{"schema":"mdkg.agent.v1"}"#).unwrap();
        std::fs::write(defs.join("broken.json"), "{").unwrap();
        assert!(
            std::process::Command::new("git")
                .current_dir(&root)
                .args(["add", ".mdkg"])
                .status()
                .unwrap()
                .success()
        );
        crate::test_git::commit(&root, &["-qm", "graph"]);
        let mut peer = BoundPeer {
            status: PeerStatus {
                name: "mac".into(),
                graph_id: graph_id.into(),
                actor: "lane-a".into(),
                mailbox: "lane-a".into(),
                verbs: PEER_V1_MAX_VERBS.map(str::to_owned).to_vec(),
            },
            min_free_bytes: u64::MAX,
        };
        let mut watches = Watches {
            root: &root,
            armed: Default::default(),
        };
        let closed = Default::default();
        let mut call = |peer: Option<&BoundPeer>, actor: &str, op: &str, body: Value| {
            let request =
                json!({"v":1,"id":"q","graph":graph_id,"op":op,"actor":actor,"body":body});
            mdkg_api::reach::answer_line_checked(
                request.to_string().as_bytes(),
                graph_id,
                |name| crate::registry::ops().iter().find(|o| o.name == name),
                |req| match peer {
                    Some(p) => p.admit(&root, req),
                    None => Ok(None),
                },
                |op, req, w| watches.dispatch(op, req, peer, &closed, w),
            )
        };
        let claim = call(
            None,
            "lane-a",
            "lease.claim",
            json!({"target":"role:reviewer"}),
        );
        assert_eq!(claim.exit, 0, "{claim:?}");
        for to in ["role:reviewer", "lane-a"] {
            let post = call(
                None,
                "sender",
                "msg.send",
                json!({"to":to,"kind":"note","text":"waiting"}),
            );
            assert_eq!(post.exit, 0, "{post:?}");
        }
        let db = rusqlite::Connection::open_with_flags(
            mdkg_coord_sqlite::git::store_path(&root).unwrap(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let version = || {
            db.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let before = version();
        let status = call(Some(&peer), "lane-a", "coordination.status", json!({}));
        assert_eq!(status.exit, 0, "{status:?}");
        assert_eq!(version(), before, "status wrote to the store");
        let data = &status.envelope["data"];
        assert_eq!(data["mail"].as_array().unwrap().len(), 1, "{data}");
        assert_eq!(data["peer"]["mailbox"], "lane-a");
        assert!(
            status.envelope["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "store.disk_full" && d["severity"] == "warning")
        );
        let mail = call(Some(&peer), "lane-a", "msg.inbox", json!({"no_mark":true}));
        assert_eq!(
            mail.envelope["data"]["mailboxes"],
            json!(["lane-a"]),
            "{mail:?}"
        );
        let send = json!({"to":"sender","kind":"note","id":"retry","text":"body"});
        let full = call(Some(&peer), "lane-a", "msg.send", send.clone());
        assert_eq!(full.exit, 69, "{full:?}");
        peer.min_free_bytes = 0;
        let retry = call(Some(&peer), "lane-a", "msg.send", send);
        assert_eq!(retry.exit, 0, "{retry:?}");
        drop(watches);
        std::fs::remove_dir_all(root).unwrap();
    }
}
