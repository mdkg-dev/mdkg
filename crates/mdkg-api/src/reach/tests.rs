use std::path::{Path, PathBuf};

use mdkg_format::Code;
use mdkg_graph::ErrorKind;
use serde_json::{Value, json};

use super::*;

const GRAPH: &str = "0192f3a0-0000-7000-8000-00000000a001";

/// A git repository holding a format 0.7 graph's config, removed when
/// dropped.
pub(super) struct Repo(PathBuf);

impl Repo {
    pub(super) fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("mdkg-reach-{tag}-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        let mut git = std::process::Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                git.env_remove(key);
            }
        }
        let init = git
            .args(["init", "-q"])
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(init.success());
        std::fs::write(
            dir.join(".mdkg/config.json"),
            json!({"schema_version": 3, "format_version": "0.7", "graph_id": GRAPH}).to_string(),
        )
        .unwrap();
        Self(std::fs::canonicalize(&dir).unwrap())
    }

    pub(super) fn root(&self) -> &Path {
        &self.0
    }

    fn local(&self) -> PathBuf {
        self.0.join(".git/mdkg/config.local.json")
    }

    fn write_local(&self, value: &Value) {
        std::fs::create_dir_all(self.0.join(".git/mdkg")).unwrap();
        std::fs::write(self.local(), value.to_string()).unwrap();
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn op(name: &str) -> &'static OpSpec {
    crate::registry::find(name).unwrap_or_else(|| panic!("{name}"))
}

/// A route whose transport is `sh -c <script>`: the far side's `--root
/// <root> serve --stdio` become the script's `$0` and arguments.
fn shell(script: &str) -> Route {
    Route {
        graph_id: GRAPH.into(),
        machine: Some("standin".into()),
        reach: Reach {
            host: "hub".into(),
            root: "/nowhere".into(),
            transport: vec!["/bin/sh".into(), "-c".into(), script.into()],
            peer: None,
            timeout_s: None,
        },
    }
}

/// An agent's CLI call, read-write.
fn as_lane() -> Calling<'static> {
    Calling {
        actor: Some("lane-a"),
        read_only: false,
        interface: Interface::Cli,
    }
}

fn code(report: &Report) -> Code {
    report.diagnostics[0].code
}

#[test]
fn a_reach_entry_for_the_checkout_s_graph_routes_it_and_nothing_else_does() {
    let repo = Repo::new("route");
    assert_eq!(route(repo.root()).unwrap(), None, "no machine-local config");
    repo.write_local(&json!({"coordination": {"store": {"managed": false}}}));
    assert_eq!(route(repo.root()).unwrap(), None, "no reach");
    repo.write_local(&json!({"reach": {"0192f3a0-0000-7000-8000-00000000ffff": {
        "host": "hub", "root": "/g", "transport": ["/bin/true"]}}}));
    // A reach for another graph never lets this checkout run here.
    let e = route(repo.root()).expect_err("another graph's reach");
    assert_eq!(e.diagnostic.code, Code::RemoteUnsupported);
    repo.write_local(&json!({"machine": {"id": "mac"}, "reach": {GRAPH: {
        "host": "hub", "root": "/g", "transport": ["ssh", "hub", "/bin/mdkg-beta"]}}}));
    let routed = route(repo.root()).unwrap().expect("routed");
    assert_eq!(routed.machine.as_deref(), Some("mac"));
    assert_eq!(
        routed.argv(),
        [
            "ssh",
            "hub",
            "/bin/mdkg-beta",
            "'--root'",
            "'/g'",
            "'serve'",
            "'--stdio'"
        ]
    );
    // A reach entry that's there but can't be used is an error, never a
    // fall back to the local store.
    for bad in [
        json!({"reach": []}),
        json!({"reach": {GRAPH: {"host": "hub", "root": "/g", "transport": []}}}),
        json!({"reach": {GRAPH: {"host": "hub"}}}),
        json!({"machine": {"id": 7}, "reach": {GRAPH: {"host": "h", "root": "/g", "transport": ["x"]}}}),
    ] {
        repo.write_local(&bad);
        let e = route(repo.root()).expect_err("refused");
        assert_eq!(e.diagnostic.code, Code::ConfigInvalid, "{bad}");
    }
}

#[test]
fn a_join_s_write_keeps_the_config_s_other_keys_and_refuses_a_held_lock() {
    let repo = Repo::new("join");
    let route = Route {
        graph_id: GRAPH.into(),
        machine: Some("standin".into()),
        reach: Reach {
            host: "hub".into(),
            root: "/g".into(),
            transport: vec!["/bin/mdkg-beta".into()],
            peer: None,
            timeout_s: None,
        },
    };
    repo.write_local(&json!({"coordination": {"store": {"managed": true}}}));
    write_join(&repo.local(), &route).unwrap();
    let written: Value = serde_json::from_slice(&std::fs::read(repo.local()).unwrap()).unwrap();
    assert_eq!(written["coordination"]["store"]["managed"], true);
    assert_eq!(written["machine"]["id"], "standin");
    assert_eq!(
        written["reach"][GRAPH]["transport"],
        json!(["/bin/mdkg-beta"])
    );
    assert_eq!(
        super::route(repo.root()).unwrap().unwrap().reach,
        route.reach
    );
    assert!(
        !repo.local().with_extension("json.lock").exists(),
        "unlocked"
    );
    // Another join holding the file's lock: refused, and nothing lost.
    let before = std::fs::read(repo.local()).unwrap();
    std::fs::write(repo.local().with_extension("json.lock"), "").unwrap();
    let other = Route {
        graph_id: "0192f3a0-0000-7000-8000-00000000ffff".into(),
        ..route.clone()
    };
    let e = write_join(&repo.local(), &other).expect_err("held");
    assert_eq!(e.kind, ErrorKind::Conflict);
    assert_eq!(std::fs::read(repo.local()).unwrap(), before);
}

#[test]
fn only_any_class_one_shot_operations_by_agents_cross_a_transport() {
    assert!(admit(op("msg.send"), Some("lane-a")).is_ok());
    assert!(admit(op("queue.claim"), Some("lane-a")).is_ok());
    assert!(admit(op("node.list"), None).is_ok());
    for (name, actor) in [
        ("msg.send", Some("human:alice")),
        ("queue.claim", Some("human:alice")),
        ("goal.activate", Some("lane-a")),
        ("node.edit", Some("lane-a")),
        ("msg.watch", Some("lane-a")),
    ] {
        let e = admit(op(name), actor).expect_err(name);
        assert_eq!(e.diagnostic.code, Code::RemoteUnsupported, "{name}");
    }
    assert_eq!(
        op("goal.activate").class,
        Class::Operator,
        "the refusal above is an operator op's"
    );
    assert_eq!(op("node.edit").class, Class::Host);
}

#[test]
fn the_far_side_answers_each_line_with_its_id_and_version_and_runs_only_what_it_admits() {
    let find = |name: &str| crate::registry::find(name);
    let line = |v: u32, graph: &str, op: &str, actor: &str| {
        serde_json::to_vec(&Line {
            watch_owner: None,
            v,
            id: "r-1".into(),
            graph: graph.into(),
            op: op.into(),
            body: json!({}),
            actor: Some(actor.into()),
            machine: Some("standin".into()),
            read_only: true,
            interface: Interface::Mcp,
        })
        .unwrap()
    };
    let ran = answer_line(
        &line(PROTOCOL, GRAPH, "node.list", "lane-a"),
        GRAPH,
        find,
        |op, req| {
            assert_eq!(op.name, "node.list");
            assert_eq!(req.actor.as_deref(), Some("lane-a"));
            assert!(req.read_only, "read-only, as the near call");
            assert_eq!(req.interface, Interface::Mcp);
            (json!({"ran": true}), 0)
        },
    );
    assert_eq!((ran.v, ran.id.as_str(), ran.exit), (PROTOCOL, "r-1", 0));
    assert_eq!(ran.envelope, json!({"ran": true}));
    let never = |_: &'static OpSpec, _: Line| -> (Value, u8) { panic!("nothing runs") };
    for (bytes, code) in [
        (
            line(PROTOCOL + 1, GRAPH, "node.list", "lane-a"),
            "remote.version",
        ),
        // A request for another graph runs nothing here.
        (
            line(
                PROTOCOL,
                "0192f3a0-0000-7000-8000-00000000ffff",
                "node.list",
                "lane-a",
            ),
            "api.graph_unknown",
        ),
        (
            line(PROTOCOL, GRAPH, "msg.import", "lane-a"),
            "remote.unsupported",
        ),
        (
            line(PROTOCOL, GRAPH, "msg.send", "human:alice"),
            "remote.unsupported",
        ),
        (
            line(PROTOCOL, GRAPH, "goal.activate", "lane-a"),
            "remote.unsupported",
        ),
        (
            line(PROTOCOL, GRAPH, "no.such", "lane-a"),
            "api.unsupported",
        ),
        (b"not a request".to_vec(), "usage.invalid_arguments"),
    ] {
        let refused = answer_line(&bytes, GRAPH, find, never);
        assert_eq!(refused.v, PROTOCOL);
        assert_ne!(refused.exit, 0);
        assert_eq!(refused.envelope["ok"], false);
        assert_eq!(refused.envelope["diagnostics"][0]["code"], code);
    }
}

#[test]
fn a_transport_that_exits_or_can_t_start_is_unreachable_with_exit_69() {
    for route in [
        shell("exit 255"),
        Route {
            reach: Reach {
                transport: vec!["/nonexistent/mdkg-beta".into()],
                ..shell("").reach
            },
            ..shell("")
        },
    ] {
        let report = match Link::open(&route) {
            Ok(mut link) => link.call(op("node.list"), json!({}), &as_lane()),
            Err(e) => failed(e),
        };
        assert_eq!(report.failure, Some(ErrorKind::Unavailable));
        assert_eq!(ErrorKind::Unavailable.exit_code(), 69);
        assert_eq!(code(&report), Code::RemoteUnreachable);
        assert!(report.data.is_none(), "a read's loss has no outcome");
    }
}

#[test]
fn a_write_whose_transport_dies_after_the_request_is_unknown_and_never_resent() {
    // The far side reads the request, counts it, and dies without an
    // answer.
    let dir = std::env::temp_dir().join(format!("mdkg-reach-lost-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let seen = dir.join("seen");
    let mut link = Link::open(&shell(&format!(
        "read line; echo \"$line\" >> '{}'; exit 1",
        seen.display()
    )))
    .unwrap();
    let report = link.call(
        op("msg.send"),
        json!({"to": "hub-root", "kind": "note", "text": "hi"}),
        &as_lane(),
    );
    assert_eq!(report.failure, Some(ErrorKind::Unavailable));
    assert_eq!(code(&report), Code::RemoteUnreachable);
    let data = report.data.expect("an outcome");
    assert_eq!(data["outcome"], "unknown");
    let id = data["request_id"].as_str().expect("its id").to_owned();
    let sent = std::fs::read_to_string(&seen).unwrap();
    assert_eq!(sent.lines().count(), 1, "sent once, never again");
    let sent: Line = serde_json::from_str(sent.trim()).unwrap();
    assert_eq!((sent.id, sent.op.as_str()), (id, "msg.send"));
    assert!(!link.alive(), "the link is spent");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_far_side_of_another_protocol_version_is_refused_naming_both() {
    let mut link = Link::open(&shell(
        r#"read line; printf '%s\n' '{"v":99,"id":"x","exit":0,"envelope":{}}'"#,
    ))
    .unwrap();
    let report = link.call(op("node.list"), json!({}), &as_lane());
    assert_eq!(code(&report), Code::RemoteVersion);
    let message = &report.diagnostics[0].message;
    assert!(
        message.contains("99") && message.contains(&PROTOCOL.to_string()),
        "{message}"
    );
    assert!(report.failure.is_some());
}

#[test]
fn a_call_s_deadline_is_its_wait_and_its_budget() {
    let wait = op("msg.wait");
    assert_eq!(
        deadline(wait, &json!({"timeout": 30}), CALL_BUDGET),
        CALL_BUDGET + Duration::from_secs(30)
    );
    assert_eq!(
        deadline(op("node.list"), &json!({}), CALL_BUDGET),
        CALL_BUDGET
    );
}

/// A far side that never reads its stdin can't hold a call past its deadline,
/// even with a request larger than the pipe holds; the request was never
/// taken whole, so it's no unknown outcome; and the transport's whole process
/// group is killed, a wrapper's child too.
#[test]
fn a_far_side_that_never_reads_is_cut_off_at_the_deadline_with_its_group() {
    let dir = std::env::temp_dir().join(format!("mdkg-reach-stuck-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid = dir.join("pid");
    let mut route = shell(&format!("echo $$ > '{}'; sleep 60 & wait", pid.display()));
    route.reach.timeout_s = Some(1);
    let mut link = Link::open(&route).unwrap();
    let started = std::time::Instant::now();
    let text = "x".repeat(4 << 20);
    let report = link.call(
        op("msg.send"),
        json!({"to": "hub-root", "kind": "note", "text": text}),
        &as_lane(),
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(code(&report), Code::RemoteUnreachable);
    assert_eq!(report.failure, Some(ErrorKind::Unavailable));
    assert!(
        report.data.is_none(),
        "never taken whole: {:?}",
        report.data
    );
    assert!(!link.alive());
    let group = std::fs::read_to_string(&pid).unwrap().trim().to_owned();
    let gone = (0..100).any(|_| {
        let alive = std::process::Command::new("/bin/kill")
            .args(["-0", "--", &format!("-{group}")])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if alive {
            std::thread::sleep(Duration::from_millis(50));
        }
        !alive
    });
    assert!(gone, "the transport's group {group} outlived the link");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review 2 F1: a machine-local config that's there but can't be read as
/// config may name a reach: the route refuses, and the checkout counts as
/// routed, never as one that runs on its own store.
#[test]
fn an_unreadable_local_config_refuses_rather_than_running_here() {
    let repo = Repo::new("unreadable");
    std::fs::create_dir_all(repo.local().parent().unwrap()).unwrap();
    std::fs::write(repo.local(), "{ not JSON").unwrap();
    let e = route(repo.root()).expect_err("not JSON");
    assert_eq!(e.diagnostic.code, Code::ConfigUnreadable);
    // As the decision reader names the same file it refuses (decisions.rs).
    let named = format!("{} can't be read", repo.local().display());
    assert!(
        e.diagnostic.message.contains(&named),
        "{}",
        e.diagnostic.message
    );
    std::fs::remove_file(repo.local()).unwrap();
    let real = repo.root().join("elsewhere.json");
    std::fs::write(&real, "{}").unwrap();
    std::os::unix::fs::symlink(&real, repo.local()).unwrap();
    assert!(route(repo.root()).is_err(), "a link");
}

/// Review 2 F2: a far side that took a write's request whole and exited
/// without an answer always leaves `outcome: unknown`, however the
/// writer's note and the far side's exit race: many calls at once, each on
/// its own link.
#[test]
fn every_write_a_far_side_took_whole_is_unknown() {
    let calls: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                (0..12)
                    .map(|_| {
                        let mut link = Link::open(&shell("read line; exit 0")).unwrap();
                        link.call(
                            op("msg.send"),
                            json!({"to": "hub-root", "kind": "note", "text": "hi"}),
                            &as_lane(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    for call in calls {
        for report in call.join().unwrap() {
            assert_eq!(code(&report), Code::RemoteUnreachable);
            let outcome = report.data.as_ref().map(|d| d["outcome"].clone());
            assert_eq!(outcome, Some(json!("unknown")), "{:?}", report.diagnostics);
        }
    }
}

#[test]
fn a_huge_wait_or_budget_saturates_the_deadline() {
    let huge = Duration::from_secs(u64::MAX);
    assert_eq!(
        deadline(op("msg.wait"), &json!({"timeout": 30}), huge),
        Duration::MAX
    );
}

#[test]
fn cancelling_a_live_peer_wait_or_check_mode_retires_the_link() {
    assert_eq!(
        deadline(op("msg.wait"), &json!({"done":"true"}), CALL_BUDGET),
        CALL_BUDGET
    );
    let mut link = Link::open(&shell("read line; sleep 120")).unwrap();
    let cancel = link.cancel_handle();
    let waiter = std::thread::spawn(move || {
        let result = link.call(op("msg.wait"), json!({"timeout":120}), &as_lane());
        (code(&result), link.alive())
    });
    cancel.cancel();
    assert_eq!(waiter.join().unwrap(), (Code::ApiDraining, false));
    let mut link = Link::open(&shell(
        "printf 'To authenticate, ' >&2; printf 'visit:' >&2; sleep 120",
    ))
    .unwrap();
    let result = link.call_within(
        op("msg.wait"),
        json!({"done":true}),
        &as_lane(),
        Duration::from_secs(5),
    );
    assert_eq!(code(&result), Code::RemoteAuthRequired);
    assert_eq!(result.failure, Some(ErrorKind::Unavailable));
    assert!(!link.alive());
}

#[test]
fn a_stopped_link_queues_no_write_to_the_transport() {
    for (events, expected) in [
        (vec![], Code::ApiDraining),
        (vec![Event::AuthRequired], Code::RemoteAuthRequired),
        (
            vec![Event::Ended("closed stdout".into()), Event::AuthRequired],
            Code::RemoteAuthRequired,
        ),
        (
            vec![Event::StderrClosed, Event::Ended("closed stdout".into())],
            Code::RemoteUnreachable,
        ),
    ] {
        let (requests, stdin) = mpsc::channel();
        let (events_tx, received) = mpsc::channel();
        let mut link = Link {
            route: shell(""),
            child: None,
            requests: Some(requests),
            events: received,
            events_tx,
            watch_owner: None,
            stderr_open: true,
            stderr: Default::default(),
        };
        link.events_tx
            .send(Event::Written("prior request".into(), true))
            .unwrap();
        link.events_tx.send(Event::Answer(Vec::new())).unwrap();
        if events.is_empty() {
            link.cancel_handle().cancel();
        }
        for event in events {
            link.events_tx.send(event).unwrap();
        }
        let result = link.call(
            op("msg.send"),
            json!({"to":"hub-root","kind":"note","text":"hi"}),
            &as_lane(),
        );
        assert_eq!(code(&result), expected);
        assert!(result.data.is_none(), "an unsent write has no outcome");
        assert!(!link.alive());
        assert!(matches!(
            stdin.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
}

#[test]
fn peer_wait_sends_the_bounded_timeout_and_only_named_watches_carry_an_owner() {
    let dir = std::env::temp_dir().join(format!("mdkg-wire-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let sent = dir.join("request");
    let owner = "0192f3a0-0000-7000-8000-00000000a001".to_owned();
    let mut route = shell(r#"IFS= read -r line && printf '%s\n' "$line" > "$0""#);
    route
        .reach
        .transport
        .push(sent.to_str().unwrap().to_owned());
    route.reach.peer = Some("mac".into());
    for (body, seconds, named) in [
        (json!({"watch":"mail","timeout":729}), 120, true),
        (json!({"watch":"mail","timeout":"729"}), 120, true),
        (json!({"watch":"mail","timeout":"11"}), 11, true),
        (json!({"watch":"mail","done":"true"}), 0, true),
        (json!({}), 120, false),
    ] {
        let mut link = Link::open(&route).unwrap();
        assert!(link.set_watch_owner(Some(owner.to_uppercase())).is_err());
        link.set_watch_owner(Some(owner.clone())).unwrap();
        let report = link.call(op("msg.wait"), body, &as_lane());
        assert_eq!(code(&report), Code::RemoteUnreachable);
        let line: Line = serde_json::from_slice(&std::fs::read(&sent).unwrap()).unwrap();
        assert_eq!(line.body["timeout"], seconds);
        assert_eq!(line.watch_owner.as_deref(), named.then_some(owner.as_str()));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_fenced_answer_retires_even_a_child_still_reading_requests() {
    let mut link = Link::open(&shell("cat >/dev/null")).unwrap();
    let ack_fenced = refusal(
        "a".into(),
        "msg.ack",
        GraphError::conflict(Code::MsgWatchFenced, "stale attempt"),
    );
    let ack_report = link.answered(
        op("msg.ack"),
        "a",
        &serde_json::to_vec(&ack_fenced).unwrap(),
    );
    assert_eq!(code(&ack_report), Code::MsgWatchFenced);
    assert!(link.alive(), "a fenced msg.ack must not tear down the link");
    let answer = refusal(
        "r".into(),
        "msg.wait",
        GraphError::conflict(Code::MsgWatchFenced, "fenced"),
    );
    let report = link.answered(op("msg.wait"), "r", &serde_json::to_vec(&answer).unwrap());
    assert_eq!(code(&report), Code::MsgWatchFenced);
    assert!(!link.alive());
}

#[test]
fn peer_admission_reads_only_the_enrolled_regular_blob_at_the_current_commit() {
    let repo = Repo::new("actor");
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .current_dir(repo.root())
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    let dir = repo.root().join(".mdkg/agents");
    std::fs::create_dir(&dir).unwrap();
    let actor_file = dir.join("lane-a.json");
    let definition = br#"{"schema":"mdkg.agent.v1"}"#;
    std::fs::write(&actor_file, definition).unwrap();
    std::fs::write(dir.join("invalid.json"), b"{").unwrap();
    git(&["add", ".mdkg"]);
    git(&["commit", "-qm", "enroll"]);
    let peer = peer::BoundPeer {
        status: peer::PeerStatus {
            name: "mac".into(),
            graph_id: GRAPH.into(),
            actor: "lane-a".into(),
            mailbox: "lane-a".into(),
            verbs: peer::PEER_V1_MAX_VERBS.map(str::to_owned).to_vec(),
        },
        min_free_bytes: u64::MAX,
    };
    let request = |op: &str, body: Value| {
        serde_json::from_value::<Line>(
            json!({"v":1,"id":"r","graph":GRAPH,"op":op,"body":body,"actor":"lane-a"}),
        )
        .unwrap()
    };
    std::fs::write(&actor_file, b"{").unwrap();
    let mut status = request("coordination.status", json!({}));
    assert_eq!(
        peer.admit(repo.root(), &mut status).unwrap().unwrap().code,
        Code::StoreDiskFull
    );
    assert!(status.read_only);
    assert_eq!(status.body["no_observe"], true);
    let mut pure = request("msg.inbox", json!({"no_mark":true}));
    assert!(peer.admit(repo.root(), &mut pure).unwrap().is_none());
    assert!(pure.read_only);
    let mut send = request("msg.send", json!({}));
    assert_eq!(
        peer.admit(repo.root(), &mut send).unwrap_err().code(),
        Code::StoreDiskFull
    );
    assert!(!repo.root().join(".git/mdkg/coord.sqlite").exists());
    git(&["commit", "-qam", "break enrolled definition"]);
    assert!(peer.admit(repo.root(), &mut status).is_err());
    std::fs::write(dir.join("target.json"), definition).unwrap();
    std::fs::remove_file(actor_file.clone()).unwrap();
    std::os::unix::fs::symlink("target.json", &actor_file).unwrap();
    git(&["add", ".mdkg"]);
    git(&["commit", "-qm", "linked definition"]);
    assert!(peer.admit(repo.root(), &mut status).is_err());
}

#[test]
fn ssh_transport_quotes_remote_args_literally_while_direct_transport_preserves_native_argv() {
    let dir = std::env::temp_dir().join(format!("mdkg-reach-ssh-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(&dir).unwrap();
    let canary = dir.join("pwned");
    let payloads = [
        "/srv/my repo/graph".to_owned(),
        format!("/srv/repo; touch {}", canary.display()),
        format!("/srv/$(touch {})", canary.display()),
        format!("/srv/`touch {}`", canary.display()),
        "/srv/$HOME/graph".to_owned(),
        "/srv/\"quoted\"|cat".to_owned(),
    ];

    for (transport, remote_prefix_len) in [
        (vec!["ssh", "hub", "/usr/local/bin/mdkg"], 2usize),
        (
            vec!["/usr/bin/ssh", "-o", "BatchMode=yes", "hub", "/bin/mdkg"],
            4usize,
        ),
        (
            vec!["tailscale", "ssh", "hub", "/usr/local/bin/mdkg"],
            3usize,
        ),
        (vec!["env", "ssh", "hub", "/usr/local/bin/mdkg"], 3usize),
        (
            vec![
                "/usr/bin/env",
                "-i",
                "-u",
                "SSH_AUTH_SOCK",
                "FOO=bar",
                "/usr/bin/ssh",
                "hub",
                "/usr/local/bin/mdkg",
            ],
            7usize,
        ),
        (
            vec![
                "env",
                "FOO=1",
                "nice",
                "-n",
                "5",
                "timeout",
                "30",
                "ssh",
                "hub",
                "/usr/local/bin/mdkg",
            ],
            9usize,
        ),
        (
            vec![
                "env",
                "--",
                "FOO=1",
                "tailscale",
                "ssh",
                "hub",
                "/usr/local/bin/mdkg",
            ],
            6usize,
        ),
        (
            vec!["env", "-S", "nice -n 5 ssh hub /usr/local/bin/mdkg"],
            2usize,
        ),
        (vec!["env", "-iS", "ssh hub /usr/local/bin/mdkg"], 2usize),
        (
            vec!["env", "--split", "ssh hub /usr/local/bin/mdkg"],
            2usize,
        ),
        (vec!["env", "--split-s=ssh hub /usr/local/bin/mdkg"], 1usize),
        (
            vec![
                "env",
                "-S",
                "FOO=1 timeout 30 tailscale ssh hub /usr/local/bin/mdkg",
            ],
            2usize,
        ),
        (vec!["sudo", "-u", "ops", "ssh", "hub", "/bin/mdkg"], 5usize),
        (vec!["doas", "ssh", "hub", "/bin/mdkg"], 3usize),
        (vec!["sshpass", "-e", "ssh", "hub", "/bin/mdkg"], 4usize),
        (vec!["autossh", "-M", "0", "hub", "/bin/mdkg"], 4usize),
        (vec!["torsocks", "ssh", "hub", "/bin/mdkg"], 3usize),
        (
            vec!["proxychains4", "-q", "ssh", "hub", "/bin/mdkg"],
            4usize,
        ),
        (vec!["dbclient", "hub", "/bin/mdkg"], 2usize),
        (vec!["plink", "hub", "/bin/mdkg"], 2usize),
        (
            vec!["gcloud", "compute", "ssh", "hub", "--", "/bin/mdkg"],
            5usize,
        ),
        (vec!["tsh", "ssh", "hub", "/bin/mdkg"], 3usize),
        (
            vec!["flatpak-spawn", "--host", "ssh", "hub", "/bin/mdkg"],
            4usize,
        ),
    ] {
        let transport: Vec<String> = transport.into_iter().map(str::to_owned).collect();
        for payload in &payloads {
            let route = Route {
                graph_id: GRAPH.into(),
                machine: Some("mac".into()),
                reach: Reach {
                    host: "hub".into(),
                    root: payload.clone(),
                    transport: transport.clone(),
                    timeout_s: None,
                    peer: Some("mac".into()),
                },
            };
            let argv = route.argv();
            assert_eq!(&argv[..transport.len()], transport.as_slice());
            assert_eq!(argv[transport.len()], "'--root'");
            assert_eq!(argv[transport.len() + 1], transport::quote_ssh_arg(payload));
            assert_eq!(argv[transport.len() + 2], "'serve'");
            assert_eq!(argv[transport.len() + 3], "'--stdio'");
            assert_eq!(argv[transport.len() + 4], "'--peer'");
            assert_eq!(argv[transport.len() + 5], "'mac'");

            // Simulate OpenSSH joining remote command words with spaces and
            // passing the result to the remote login shell. Replace the remote
            // program word with a shell function that records each received
            // positional argument verbatim (NUL-separated).
            let mut remote_words = vec!["record".to_owned()];
            remote_words.extend_from_slice(&argv[remote_prefix_len + 1..]);
            let joined_cmd = remote_words.join(" ");
            let script = format!("record() {{ printf '%s\\0' \"$@\"; }}; {joined_cmd}");
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(out.status.success(), "{payload}: {out:?}");
            let mut received: Vec<String> = out
                .stdout
                .split(|b| *b == 0)
                .map(|s| String::from_utf8(s.to_vec()).unwrap())
                .collect();
            assert_eq!(received.pop().as_deref(), Some(""));
            assert_eq!(
                received,
                [
                    "--root",
                    payload.as_str(),
                    "serve",
                    "--stdio",
                    "--peer",
                    "mac"
                ],
                "remote shell altered argv for {payload:?}"
            );
            assert!(
                !canary.exists(),
                "shell injection executed for payload {payload:?}"
            );
        }
    }

    // Direct local transports (even under `env FOO=1` or safe `env -S`) pass native argv without shell single quotes.
    for transport in [
        vec!["/usr/local/bin/mdkg".to_owned()],
        vec![
            "env".to_owned(),
            "FOO=1".to_owned(),
            "/usr/local/bin/mdkg".to_owned(),
        ],
        vec![
            "env".to_owned(),
            "-S".to_owned(),
            "FOO=1 /usr/local/bin/mdkg".to_owned(),
        ],
    ] {
        let direct = Route {
            graph_id: GRAPH.into(),
            machine: Some("standin".into()),
            reach: Reach {
                host: "hub".into(),
                root: "/srv/my repo; id".into(),
                transport: transport.clone(),
                timeout_s: None,
                peer: Some("mac".into()),
            },
        };
        let mut expected = transport;
        expected.extend(
            [
                "--root",
                "/srv/my repo; id",
                "serve",
                "--stdio",
                "--peer",
                "mac",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        assert_eq!(direct.argv(), expected);
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn host_root_with_control_chars_or_empty_is_refused_everywhere() {
    let repo = Repo::new("bad-root");
    let canary = repo.root().join("transport-ran");
    let probe_script = format!("touch '{}'; exit 0", canary.display());
    for bad in [
        "",
        "   ",
        "/srv/a\0b",
        "/srv/a\nid",
        "/srv/a\rid",
        "/srv/a\r\nid",
        "/srv/a\tb",
        "/srv/a\x1bb",
        "/srv/user's repo",
        r"/srv/foo\'; id; echo \'",
        r"/srv/a\b",
    ] {
        // 1. route() refuses bad root in config.local.json with ConfigInvalid.
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": bad, "transport": ["ssh", "hub", "/bin/mdkg"]}}
        }));
        let err = route(repo.root()).expect_err("bad root in route()");
        assert_eq!(err.diagnostic.code, Code::ConfigInvalid, "{bad:?}");

        // 2. Link::open() refuses bad root before spawning anything.
        let r = Route {
            graph_id: GRAPH.into(),
            machine: Some("mac".into()),
            reach: Reach {
                host: "hub".into(),
                root: bad.into(),
                transport: vec!["/bin/sh".into(), "-c".into(), probe_script.clone()],
                timeout_s: None,
                peer: None,
            },
        };
        let err = Link::open(&r).expect_err("bad root in Link::open()");
        assert_eq!(err.diagnostic.code, Code::UsageInvalidArguments, "{bad:?}");

        // 3. machine.join refuses bad host_root before probing transport or writing config.
        std::fs::remove_file(repo.local()).ok();
        let call = crate::Kernel::new(crate::Options::default())
            .at(repo.root(), crate::OpenOptions::default())
            .unwrap()
            .call_as(crate::Caller::this_process(), Some("peer-host".into()))
            .unwrap();
        let req = JoinRequest {
            graph_id: GRAPH.into(),
            machine: "mac".into(),
            host: "hub".into(),
            host_root: bad.into(),
            peer: None,
            transport: vec!["/bin/sh".into(), "-c".into(), probe_script.clone()],
        };
        let report = join_op(&call, &req);
        assert!(report.failure.is_some(), "{bad:?}");
        assert_eq!(
            report.diagnostics[0].code,
            Code::UsageInvalidArguments,
            "{bad:?}"
        );
        assert!(!repo.local().exists(), "bad join wrote config for {bad:?}");
        assert!(!canary.exists(), "transport spawned for bad root {bad:?}");
    }
}

#[test]
fn ambiguous_or_quoted_env_split_string_transports_fail_closed() {
    let repo = Repo::new("bad-env-s");
    for bad_transport in [
        vec!["env", "-S"],
        vec!["env", "-S", ""],
        vec!["env", "-S", "'ssh' hub /bin/mdkg"],
        vec!["env", "-S", "\"ssh\" hub /bin/mdkg"],
        vec!["env", "-S", r"s\sh hub /bin/mdkg"],
        vec!["env", "-S", "$SSH hub /bin/mdkg"],
        vec!["env", "--split-string='ssh' hub /bin/mdkg"],
        vec!["env", "-S", "nice\nssh hub /bin/mdkg"],
    ] {
        let transport: Vec<String> = bad_transport.into_iter().map(str::to_owned).collect();
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": "/g", "transport": transport}}
        }));
        let err = route(repo.root()).expect_err("bad env -S in route()");
        assert_eq!(err.diagnostic.code, Code::ConfigInvalid, "{transport:?}");

        let r = Route {
            graph_id: GRAPH.into(),
            machine: Some("mac".into()),
            reach: Reach {
                host: "hub".into(),
                root: "/g".into(),
                transport: transport.clone(),
                timeout_s: None,
                peer: None,
            },
        };
        let err = Link::open(&r).expect_err("bad env -S in Link::open()");
        assert_eq!(
            err.diagnostic.code,
            Code::UsageInvalidArguments,
            "{transport:?}"
        );

        std::fs::remove_file(repo.local()).ok();
        let call = crate::Kernel::new(crate::Options::default())
            .at(repo.root(), crate::OpenOptions::default())
            .unwrap()
            .call_as(crate::Caller::this_process(), Some("peer-host".into()))
            .unwrap();
        let req = JoinRequest {
            graph_id: GRAPH.into(),
            machine: "mac".into(),
            host: "hub".into(),
            host_root: "/g".into(),
            peer: None,
            transport: transport.clone(),
        };
        let report = join_op(&call, &req);
        assert!(report.failure.is_some(), "{transport:?}");
        assert_eq!(
            report.diagnostics[0].code,
            Code::UsageInvalidArguments,
            "{transport:?}"
        );
    }
}

#[test]
fn unknown_transport_with_non_plain_root_and_tilde_ssh_root_fail_closed() {
    let repo = Repo::new("unknown-and-tilde");
    // 1. Unknown transport (e.g. custom SSH wrapper or non-ssh tailscale subcommand)
    // fails closed whenever host_root contains spaces or shell metacharacters.
    for unknown_transport in [
        vec!["/usr/local/bin/my-ssh", "hub", "/bin/mdkg"],
        vec!["tailscale", "status", "ssh", "hub", "/bin/mdkg"],
        vec!["mdkg-ssh-wrap", "hub", "/bin/mdkg"],
        vec!["/usr/local/bin/mdkg-ssh-wrap", "hub", "/bin/mdkg"],
    ] {
        let transport: Vec<String> = unknown_transport.into_iter().map(str::to_owned).collect();
        for unsafe_root in ["/srv/my repo", "/srv/repo; id", "/srv/$(whoami)"] {
            repo.write_local(&json!({
                "machine": {"id": "mac"},
                "reach": {GRAPH: {"host": "hub", "root": unsafe_root, "transport": transport}}
            }));
            let err = route(repo.root()).expect_err("unknown transport + non-plain root");
            assert_eq!(err.diagnostic.code, Code::ConfigInvalid, "{unsafe_root}");

            let r = Route {
                graph_id: GRAPH.into(),
                machine: Some("mac".into()),
                reach: Reach {
                    host: "hub".into(),
                    root: unsafe_root.into(),
                    transport: transport.clone(),
                    timeout_s: None,
                    peer: None,
                },
            };
            let err = Link::open(&r).expect_err("Link::open unknown transport");
            assert_eq!(err.diagnostic.code, Code::UsageInvalidArguments);

            std::fs::remove_file(repo.local()).ok();
            let call = crate::Kernel::new(crate::Options::default())
                .at(repo.root(), crate::OpenOptions::default())
                .unwrap()
                .call_as(crate::Caller::this_process(), Some("peer-host".into()))
                .unwrap();
            let req = JoinRequest {
                graph_id: GRAPH.into(),
                machine: "mac".into(),
                host: "hub".into(),
                host_root: unsafe_root.into(),
                peer: None,
                transport: transport.clone(),
            };
            let report = join_op(&call, &req);
            assert!(report.failure.is_some(), "{transport:?} {unsafe_root}");
            assert_eq!(
                report.diagnostics[0].code,
                Code::UsageInvalidArguments,
                "{transport:?} {unsafe_root}"
            );
            assert!(
                !repo.local().exists(),
                "refused join must not write config for {transport:?} {unsafe_root}"
            );
        }
        // Strictly shell-plain root still works for unknown/local wrappers.
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": "/srv/plain-graph", "transport": transport}}
        }));
        assert!(route(repo.root()).unwrap().is_some());
    }

    // Direct exact mdkg binaries still receive native argv with spaces in root.
    for direct_bin in ["/usr/local/bin/mdkg", "mdkg"] {
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": "/srv/my repo", "transport": [direct_bin]}}
        }));
        let routed = route(repo.root()).unwrap().expect("direct mdkg route");
        assert_eq!(
            routed.argv(),
            [direct_bin, "--root", "/srv/my repo", "serve", "--stdio"]
        );
    }

    // 2. Tilde-prefixed host_root on SSH routes is refused with an actionable message.
    for tilde_root in ["~", "~/graph", "~/work/mdkg"] {
        repo.write_local(&json!({
            "machine": {"id": "mac"},
            "reach": {GRAPH: {"host": "hub", "root": tilde_root, "transport": ["ssh", "hub", "/bin/mdkg"]}}
        }));
        let err = route(repo.root()).expect_err("tilde root on SSH");
        assert_eq!(err.diagnostic.code, Code::ConfigInvalid, "{tilde_root}");
        assert!(
            err.diagnostic.message.contains("absolute remote path"),
            "{}",
            err.diagnostic.message
        );
    }
}
