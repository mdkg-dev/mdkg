//! `serve --stdio`, the far side of a reach transport (REACH1 R2, R3): each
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

use std::io::{BufRead as _, Write as _};
use std::path::Path;

/// Answers request lines until stdin closes; 0 then, 1 when stdout is gone,
/// stdin can't be read, or the graph has no id to serve (the near side
/// reads it as unreachable). A long poll running when stdin closes is
/// cancelled; other requests read before the close run to the end.
/// `gate` is the ref-mode graph's committed authority.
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
    // A reader thread takes the lines, so stdin closing is seen while a
    // request runs: a long poll then running (`msg.wait`, with a named
    // watch's lease) is cancelled, as a gone loopback client's is, and ends
    // `api.draining`, releasing what it holds.
    let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (lines, incoming) = std::sync::mpsc::channel::<std::io::Result<Vec<u8>>>();
    let reader = {
        let closed = std::sync::Arc::clone(&closed);
        std::thread::spawn(move || {
            let mut input = std::io::stdin().lock();
            loop {
                let mut line = Vec::new();
                match input.read_until(b'\n', &mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if lines.send(Ok(line)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        lines.send(Err(e)).ok();
                        break;
                    }
                }
            }
            // The near side is gone: a wait running for it stops.
            mdkg_api::sub::cancel(&closed);
        })
    };
    let mut output = std::io::stdout().lock();
    loop {
        let line = match incoming.recv() {
            Ok(Ok(line)) => line,
            Ok(Err(_)) => return 1,
            Err(_) => {
                reader.join().ok();
                return 0;
            }
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let mut is_wait = false;
        let reply = mdkg_api::reach::answer_line_checked(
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
        );
        let written = serde_json::to_string(&reply)
            .map_err(std::io::Error::other)
            .and_then(|text| writeln!(output, "{text}"))
            .and_then(|()| output.flush());
        let fenced = is_wait
            && reply.envelope["diagnostics"]
                .as_array()
                .is_some_and(|ds| ds.iter().any(|d| d["code"] == "msg.watch_fenced"));
        if written.is_err() || fenced {
            return 1;
        }
    }
}

pub(crate) fn refuse_startup(e: mdkg_api::GraphError) -> u8 {
    let mut line = Vec::new();
    let mut input = std::io::stdin().lock();
    if matches!(input.read_until(b'\n', &mut line), Ok(n) if n > 0) {
        let request: serde_json::Value = serde_json::from_slice(&line).unwrap_or_default();
        let id = request["id"].as_str().unwrap_or_default().to_owned();
        let command = crate::registry::ops()
            .iter()
            .find(|op| Some(op.name) == request["op"].as_str())
            .map_or_else(|| "serve".to_owned(), |op| op.cli.join("."));
        let reply = mdkg_api::reach::refusal(id, &command, e);
        let mut out = std::io::stdout().lock();
        let _ = serde_json::to_writer(&mut out, &reply)
            .map_err(std::io::Error::other)
            .and_then(|()| writeln!(out))
            .and_then(|()| out.flush());
    } else {
        eprintln!(
            "serve --stdio: {}: {}",
            e.code().as_str(),
            e.diagnostic.message
        );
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
            traceparent: None,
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
        let answer = match peer {
            Some(p) => {
                let mut inputs = mdkg_api::CallInputs::default();
                inputs.peer_status = Some(p.status.clone());
                inputs.peer_mailbox = Some(p.status.mailbox.clone());
                if watch.is_some() {
                    inputs.watch_owner = req.watch_owner;
                }
                mdkg_api::store::with_peer_disk(root, p.min_free_bytes, || {
                    crate::dispatch::answer_peer(op, req.body, on, inputs, warning)
                })
            }
            None => crate::dispatch::answer(op, req.body, on),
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
