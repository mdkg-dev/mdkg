//! Cancellation over the real socket and production dispatcher.

use std::io::{self, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use mdkg_wire::client_conn::{ClientConnection, ResponseHead};
use mdkg_wire::sign::Outgoing;
use serde_json::Value;

use super::super::local::{Dispatch, Reply, Request, WATCH};
use super::{Answer, Fixture, Running, agents_request, send};

const STATUS: &str = "/v1/agents";
const WRITE: &str = "/v1/messages";
const TEST_WAIT: Duration = Duration::from_secs(5);

type Outcome = (u16, Value);

struct Hold {
    path: &'static str,
    entered: mpsc::Sender<Arc<AtomicBool>>,
    resume: mpsc::Receiver<()>,
    outcome: mpsc::Sender<Outcome>,
}

struct PausedDispatch {
    production: Arc<dyn Dispatch>,
    hold: Mutex<Option<Hold>>,
}

impl Dispatch for PausedDispatch {
    fn handle(&self, req: &Request<'_>) -> Reply {
        let hold = {
            let mut hold = self.hold.lock().unwrap();
            if hold.as_ref().is_some_and(|h| req.head.path == h.path) {
                hold.take()
            } else {
                None
            }
        };
        let Some(hold) = hold else {
            return self.production.handle(req);
        };
        let flag = req.cancel.poll.clone();
        let pause = move || {
            hold.entered.send(flag).unwrap();
            hold.resume.recv_timeout(TEST_WAIT).unwrap();
        };
        if hold.path == STATUS {
            mdkg_run::agents::status::test_points::before_checkpoint(pause);
        } else {
            pause();
        }
        let reply = self.production.handle(req);
        if let Reply::Response(response) = &reply {
            let body = serde_json::from_slice(&response.body).unwrap();
            hold.outcome.send((response.status, body)).unwrap();
        }
        reply
    }
}

struct Paused {
    server: Running,
    entered: mpsc::Receiver<Arc<AtomicBool>>,
    resume: mpsc::Sender<()>,
    outcome: mpsc::Receiver<Outcome>,
}

impl Paused {
    fn start(f: &Fixture, path: &'static str) -> Self {
        let mut ready = f.ready(Answer::Production).unwrap();
        ready.settings.limits.connections = 1;
        let (entered, at_checkpoint) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let (done, outcome) = mpsc::channel();
        ready.dispatch = Arc::new(PausedDispatch {
            production: ready.dispatch,
            hold: Mutex::new(Some(Hold {
                path,
                entered,
                resume: wait,
                outcome: done,
            })),
        });
        Self {
            server: Running::from_ready(ready),
            entered: at_checkpoint,
            resume,
            outcome,
        }
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.server.data.socket).unwrap()
    }
}

fn wait_for_flag(flag: &AtomicBool, limit: Duration) {
    let deadline = Instant::now() + limit;
    while !flag.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "serve did not flag cancellation");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn read_json(client: &mut ClientConnection, limit: Duration) -> io::Result<(ResponseHead, Value)> {
    let head = client.read_head(limit)?;
    let body = client.read_body(&head, 1 << 20, limit)?;
    Ok((head, serde_json::from_slice(&body)?))
}

fn assert_draining((status, body): Outcome) {
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["diagnostics"][0]["code"], "api.draining", "{body}");
}

#[test]
fn disconnected_agents_status_releases_the_only_worker() {
    let f = Fixture::new();
    let paused = Paused::start(&f, STATUS);
    let mut client = ClientConnection::new(Box::new(paused.connect()));
    let request = agents_request();
    client.send(&request, TEST_WAIT).unwrap();
    let flag = paused.entered.recv_timeout(TEST_WAIT).unwrap();
    drop(client);
    wait_for_flag(&flag, 2 * WATCH);
    paused.resume.send(()).unwrap();
    assert_draining(paused.outcome.recv_timeout(2 * WATCH).unwrap());

    // Closing a refused connection and releasing its slot can race the
    // next accept. Retry until the sole slot is available again.
    let deadline = Instant::now() + TEST_WAIT;
    loop {
        let mut next = ClientConnection::new(Box::new(paused.connect()));
        let answer = next
            .send(&request, TEST_WAIT)
            .and_then(|()| read_json(&mut next, TEST_WAIT));
        if let Ok((head, body)) = answer {
            assert_eq!(head.status, 200, "{body}");
            assert_eq!(body["ok"], true, "{body}");
            break;
        }
        assert!(Instant::now() < deadline, "serve kept its only worker");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(paused.server.stop(), 0);
}

#[test]
fn pipelined_agents_status_answers_first_in_full_and_closes() {
    let f = Fixture::new();
    let paused = Paused::start(&f, STATUS);
    let mut socket = paused.connect();
    const GET: &str = "GET /v1/agents HTTP/1.1\r\nHost: localhost\r\nMdkg-Actor: reader\r\n\r\n";
    socket.write_all(GET.repeat(2).as_bytes()).unwrap();
    let flag = paused.entered.recv_timeout(TEST_WAIT).unwrap();
    // Give the watcher time to see read-ahead while the client stays open.
    std::thread::sleep(2 * WATCH);
    assert!(!flag.load(Ordering::SeqCst));
    paused.resume.send(()).unwrap();
    let mut client = ClientConnection::new(Box::new(socket));
    let (head, body) = read_json(&mut client, TEST_WAIT).unwrap();
    assert_eq!(head.status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(head.get("connection"), Some("close"));
    assert_eq!(
        client.read_head(TEST_WAIT).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    drop(client);
    assert_eq!(paused.server.stop(), 0);
}

#[test]
fn disconnected_http_write_completes_durably() {
    let f = Fixture::new();
    let paused = Paused::start(&f, WRITE);
    let mut client = ClientConnection::new(Box::new(paused.connect()));
    let mut request = Outgoing::new("POST", WRITE, None);
    request.header("Mdkg-Actor", "sender").unwrap();
    request
        .body(br#"{"id":"m1","to":"reader","kind":"note","text":"body"}"#.to_vec())
        .unwrap();
    client.send(&request, TEST_WAIT).unwrap();
    let flag = paused.entered.recv_timeout(TEST_WAIT).unwrap();
    drop(client);
    wait_for_flag(&flag, 2 * WATCH);
    paused.resume.send(()).unwrap();
    let (status, body) = paused.outcome.recv_timeout(TEST_WAIT).unwrap();
    assert_eq!(status, 201, "{body}");
    assert_eq!(paused.server.stop(), 0);

    let restarted = f.start(Answer::Production);
    let mut request = Outgoing::new(
        "GET",
        "/v1/events:wait",
        Some("mailbox=reader&after=start&types=mdkg.message.sent&timeout=0&defer_mark=true".into()),
    );
    request.header("Mdkg-Actor", "reader").unwrap();
    let (status, body) = send(&restarted.data.socket, &request);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["event"]["data"]["message"]["messageId"], "m1");
    assert_eq!(restarted.stop(), 0);
}

#[test]
fn stopping_serve_cancels_held_agents_status() {
    let f = Fixture::new();
    let paused = Paused::start(&f, STATUS);
    let mut client = ClientConnection::new(Box::new(paused.connect()));
    client.send(&agents_request(), TEST_WAIT).unwrap();
    let flag = paused.entered.recv_timeout(TEST_WAIT).unwrap();
    paused.server.signal();
    wait_for_flag(&flag, TEST_WAIT);
    paused.resume.send(()).unwrap();
    assert_draining(paused.outcome.recv_timeout(2 * WATCH).unwrap());
    let (head, body) = read_json(&mut client, TEST_WAIT).unwrap();
    assert_draining((head.status, body));
    drop(client);
    assert_eq!(paused.server.stop(), 0);
}

#[test]
fn half_closed_agents_status_returns_draining() {
    let f = Fixture::new();
    let paused = Paused::start(&f, STATUS);
    let socket = paused.connect();
    let mut client = ClientConnection::new(Box::new(socket.try_clone().unwrap()));
    client.send(&agents_request(), TEST_WAIT).unwrap();
    let flag = paused.entered.recv_timeout(TEST_WAIT).unwrap();
    socket.shutdown(Shutdown::Write).unwrap();
    wait_for_flag(&flag, 2 * WATCH);
    paused.resume.send(()).unwrap();
    let (head, body) = read_json(&mut client, TEST_WAIT).unwrap();
    assert_draining((head.status, body));
    drop(client);
    drop(socket);
    assert_eq!(paused.server.stop(), 0);
}
