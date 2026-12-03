//! Delivery and acknowledgement on separate HTTP connections.

use super::super::binary::Binary;
use super::super::local::{Dispatch, Peer, Reply, Request};
use super::super::ops::Ops;
use super::{Answer, Fixture, send};
use mdkg_wire::client_conn::ClientConnection;
use mdkg_wire::sign::Outgoing;
use serde_json::{Value, json};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn mail_request(method: &str, path: &str, query: Option<&str>, body: Option<Value>) -> Outgoing {
    let mut request = Outgoing::new(method, path, query.map(str::to_owned));
    request.header("Mdkg-Actor", "reader").unwrap();
    if let Some(body) = body {
        request.body(serde_json::to_vec(&body).unwrap()).unwrap();
    }
    request
}

fn send_note(socket: &str) {
    let mut request = Outgoing::new("POST", "/v1/messages", None);
    request.header("Mdkg-Actor", "sender").unwrap();
    request
        .body(
            serde_json::to_vec(&json!({"id":"m1","to":"reader","kind":"note","text":"body"}))
                .unwrap(),
        )
        .unwrap();
    let (_, sent) = send(socket, &request);
    assert_eq!(sent["ok"], true, "{sent}");
}

#[test]
fn events_wait_over_http_marks_only_when_the_reader_did_not_defer() {
    let f = Fixture::new();
    let server = f.start(Answer::Production);
    let socket = &server.data.socket;
    send_note(socket);
    let query = "mailbox=reader&after=start&types=mdkg.message.sent&timeout=0";
    let ack = mail_request(
        "POST",
        "/v1/mailboxes/reader:ack",
        None,
        Some(json!({"ids":["m1"]})),
    );
    for defer in [true, false] {
        let query = if defer {
            format!("{query}&defer_mark=true")
        } else {
            query.into()
        };
        let wait = mail_request("GET", "/v1/events:wait", Some(&query), None);
        let (status, page) = send(socket, &wait);
        assert_eq!(status, 200, "{page}");
        assert_eq!(page["data"]["delivery"]["mailbox"], "reader", "{page}");
        assert_eq!(
            page["data"]["event"]["data"]["message"]["messageId"], "m1",
            "{page}"
        );
        let (_, answer) = send(socket, &ack);
        if defer {
            assert_eq!(
                answer["diagnostics"][0]["code"], "msg.not_shown",
                "{answer}"
            );
        } else {
            assert_eq!(answer["ok"], true, "{answer}");
        }
    }
}

/// Hold the receipt after the wait body is on the wire, until the test has
/// issued the ack on a separate connection and observed it waiting.
#[test]
fn an_http_ack_waits_for_the_receipt_of_the_body_just_read() {
    ack_during_receipt(false);
}

#[test]
fn another_mailbox_can_ack_during_a_paused_receipt() {
    ack_during_receipt(true);
}

fn ack_during_receipt(other_mailbox: bool) {
    use std::sync::{Mutex, mpsc};
    struct PausedReceipt {
        ops: Ops,
        ack_arrived: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl Dispatch for PausedReceipt {
        fn handle(&self, req: &Request<'_>) -> Reply {
            if req.head.path == "/v1/mailboxes/reader:ack" {
                self.ack_arrived.send(()).unwrap();
            }
            self.ops.answer(req).into()
        }
        fn delivered(&self, actor: String, mark: mdkg_api::mail::reads::InboxRequest, peer: Peer) {
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            self.ops.mark_delivered(actor, mark, peer);
        }
    }
    let f = Fixture::new();
    let (ack_arrived, arrived) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let binary = Arc::new(Binary::fixed(Path::new("/nonexistent")));
    let ops = Ops::new(crate::registry::ops(), &f.repo, "test", binary);
    let server = f.start(Answer::With(Arc::new(PausedReceipt {
        ops,
        ack_arrived,
        resume: Mutex::new(paused),
    })));
    let socket = &server.data.socket;
    send_note(socket);
    let (status, page) = send(
        socket,
        &mail_request(
            "GET",
            "/v1/mailboxes/reader:wait",
            Some("watch=test&timeout=0"),
            None,
        ),
    );
    assert_eq!(status, 200, "{page}");
    if other_mailbox {
        let mut ack = Outgoing::new("POST", "/v1/mailboxes/sender:ack", None);
        ack.header("Mdkg-Actor", "sender").unwrap();
        ack.body(serde_json::to_vec(&json!({"through": 1})).unwrap())
            .unwrap();
        let mut client = ClientConnection::new(Box::new(UnixStream::connect(socket).unwrap()));
        let limit = Duration::from_secs(5);
        client.send(&ack, limit).unwrap();
        let head = client.read_head(limit).unwrap();
        assert_eq!(head.status, 200);
    }
    let token = page["data"]["attempt"].as_str().unwrap();
    let id = page["data"]["messages"][0]["messageId"].as_str().unwrap();
    let ack = mail_request(
        "POST",
        "/v1/mailboxes/reader:ack",
        None,
        Some(json!({"ids":[id],"attempt":token})),
    );
    let mut client = ClientConnection::new(Box::new(UnixStream::connect(socket).unwrap()));
    let limit = Duration::from_secs(10);
    client.send(&ack, limit).unwrap();
    arrived.recv_timeout(limit).unwrap();
    assert_eq!(
        client
            .read_head(Duration::from_millis(200))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::TimedOut
    );
    resume.send(()).unwrap();
    let head = client.read_head(limit).unwrap();
    let body = client.read_body(&head, 1 << 20, limit).unwrap();
    let acked: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(head.status, 200, "{acked}");
    assert_eq!(acked["data"]["acked"][0]["messageId"], id, "{acked}");
}
