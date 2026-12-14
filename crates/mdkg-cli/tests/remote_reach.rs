//! A stand-in for a second machine, end to end. Two clones with separate git
//! common dirs, so separate stores: the hub H, and the stand-in S, whose
//! machine-local config routes it to H with the transport
//! `mdkg --root H serve --stdio` (written by `machine join`). Every command S
//! runs, and every MCP tool, runs on H's store; S's own store is never
//! created. With the transport's failures (R4, R5), the far side's refusals
//! (R3), the join's undo (R7) and the hooks (R8).

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

#[path = "remote_reach/abandon.rs"]
mod abandon;
mod common;

const MDKG: &str = env!("CARGO_BIN_EXE_mdkg");

/// A folder of clones, removed when dropped.
struct Fixture(common::temp::Root);

impl Drop for Fixture {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

fn isolated(c: &mut Command) -> &mut Command {
    common::without_launcher_env(c)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("MDKG_NOW_MS")
}

fn git(dir: &Path, args: &[&str]) {
    let out = isolated(Command::new("git").arg("-C").arg(dir).args(args))
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// The store a clone would make, which a routed clone never does.
fn store(clone: &Path) -> PathBuf {
    clone.join(".git/mdkg/coord.sqlite")
}

fn code(v: &Value) -> &str {
    v["diagnostics"][0]["code"].as_str().unwrap_or_default()
}

impl Fixture {
    /// H, initialized and committed, and its graph id.
    fn new() -> (Self, String) {
        let dir = common::temp::dir("mdkg-reach");
        let f = Self(dir.canonical());
        let graph = f.make_hub("hub");
        (f, graph)
    }

    /// A hub graph of its own in the folder `name`, initialized and
    /// committed: its graph id.
    fn make_hub(&self, name: &str) -> String {
        let hub = self.0.join(name);
        fs::create_dir_all(&hub).expect("the hub's folder");
        git(&hub, &["init", "-q", "-b", "main"]);
        let (init, _) = self.run(
            &hub,
            "hub-root",
            &["init", "--graph-only", "--work", "shared", "--no-gitignore"],
            &[],
        );
        assert_eq!(init["ok"], true, "{init}");
        git(&hub, &["add", "-A"]);
        git(&hub, &["commit", "-q", "-m", "graph", "--allow-empty"]);
        let config: Value =
            serde_json::from_slice(&fs::read(hub.join(".mdkg/config.json")).expect("config"))
                .expect("config JSON");
        config["graph_id"].as_str().expect("a graph id").to_owned()
    }

    fn hub(&self) -> PathBuf {
        self.0.join("hub")
    }

    /// A fresh clone of H named `name`: its own git common dir, so its own
    /// (absent) store.
    fn clone(&self, name: &str) -> PathBuf {
        let to = self.0.join(name);
        let out = isolated(
            Command::new("git")
                .arg("clone")
                .arg("-q")
                .arg(self.hub())
                .arg(&to),
        )
        .output()
        .expect("git clone");
        assert!(out.status.success(), "{out:?}");
        to
    }

    /// Writes a clone's machine-local config by hand (a route `machine
    /// join` wouldn't keep).
    fn route(&self, clone: &Path, graph: &str, transport: &[&str]) {
        self.route_to(clone, graph, &self.hub(), transport);
    }

    /// [`Fixture::route`] to the hub at `hub`.
    fn route_to(&self, clone: &Path, graph: &str, hub: &Path, transport: &[&str]) {
        fs::create_dir_all(clone.join(".git/mdkg")).expect("the clone's mdkg folder");
        let config = json!({"machine": {"id": "standin"}, "reach": {graph: {
            "host": "hub", "root": hub, "transport": transport}}});
        fs::write(
            clone.join(".git/mdkg/config.local.json"),
            config.to_string(),
        )
        .expect("the machine-local config");
    }

    fn command(&self, dir: &Path, actor: &str, args: &[&str], env: &[(&str, String)]) -> Command {
        let mut c = Command::new(MDKG);
        isolated(&mut c)
            .current_dir(dir)
            .args(["--as", actor])
            .args(args);
        for (k, v) in env {
            c.env(k, v);
        }
        c
    }

    /// `mdkg <args> --json` in `dir` as `actor`: its envelope and exit code.
    fn run(&self, dir: &Path, actor: &str, args: &[&str], env: &[(&str, String)]) -> (Value, i32) {
        let out = self
            .command(dir, actor, args, env)
            .arg("--json")
            .output()
            .expect("mdkg runs");
        let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {out:?}"));
        (v, out.status.code().unwrap_or(-1))
    }

    /// A hook, `hooks run --harness <harness> --native <native>`, given
    /// `input` on stdin, in `dir` as `actor`: its output.
    fn hook(
        &self,
        dir: &Path,
        actor: &str,
        harness: &str,
        native: &str,
        input: &Value,
    ) -> std::process::Output {
        let mut hook = self
            .command(
                dir,
                actor,
                &["hooks", "run", "--harness", harness, "--native", native],
                &[],
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hook");
        hook.stdin
            .take()
            .expect("stdin")
            .write_all(input.to_string().as_bytes())
            .expect("input");
        hook.wait_with_output().expect("hook output")
    }

    fn ok(&self, dir: &Path, actor: &str, args: &[&str]) -> Value {
        let (v, exit) = self.run(dir, actor, args, &[]);
        assert_eq!(v["ok"], true, "{args:?}: {v}");
        assert_eq!(exit, 0, "{v}");
        v["data"].clone()
    }

    /// The stand-in S, joined to H by `machine join`.
    fn standin(&self, graph: &str) -> PathBuf {
        let s = self.clone("standin");
        let joined = self.ok(
            &s,
            "standin-root",
            &[
                "machine",
                "join",
                graph,
                "--machine",
                "standin",
                "--host",
                "hub",
                "--host-root",
                self.hub().to_str().expect("a UTF-8 path"),
                "--json",
                "--transport",
                MDKG,
            ],
        );
        assert_eq!(joined["checked"], "status", "{joined}");
        assert_eq!(joined["transport"], json!([MDKG]));
        assert!(!store(&s).exists(), "the join's check ran on H");
        s
    }
}

/// `events wait` marks mail delivered to its reader shown only once the
/// body is out: in text mode, the whole body as `msg wait` prints it, then
/// the mark, and none when the output failed; in JSON mode, with the
/// envelope. Until it's marked, an ack is refused.
#[test]
fn routed_events_wait_marks_a_body_only_once_it_is_out() {
    let (f, graph) = Fixture::new();
    let near = f.clone("standin");
    let requests = f.0.join("requests");
    f.route(
        &near,
        &graph,
        &[
            "/bin/sh",
            "-c",
            r#"tee -a "$0" | "$@""#,
            requests.to_str().unwrap(),
            MDKG,
        ],
    );
    let hub = f.hub();
    let send = |id: &str, text: &str| {
        f.ok(
            &hub,
            "sender",
            &[
                "msg", "send", "--to", "reader", "--kind", "note", "--id", id, "--text", text,
            ],
        );
    };
    send("m1", "message body");
    let wait = |after: &str| {
        [
            "events",
            "wait",
            "--mailbox",
            "reader",
            "--types",
            "mdkg.message.sent",
            "--after",
            after,
            "--timeout",
            "0",
        ]
        .map(str::to_owned)
    };
    let args = wait("start");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let not_shown = |id: &str| {
        let (unshown, exit) = f.run(&hub, "reader", &["msg", "ack", id], &[]);
        assert_ne!(exit, 0, "{unshown}");
        assert_eq!(code(&unshown), "msg.not_shown", "{unshown}");
    };
    not_shown("m1");

    // Its stdout's reader is gone: nothing reached anyone, so nothing is
    // marked, and the wait fails.
    let (closed, gone) = std::io::pipe().expect("a pipe");
    drop(closed);
    let failed = f
        .command(&near, "reader", &args, &[])
        .stdout(gone)
        .stderr(Stdio::null())
        .status()
        .expect("events wait");
    assert!(failed.code().is_some_and(|code| code != 0), "{failed:?}");
    not_shown("m1");

    let text = f.command(&near, "reader", &args, &[]).output().unwrap();
    assert!(text.status.success(), "{text:?}");
    let stdout = String::from_utf8(text.stdout).unwrap();
    assert!(
        stdout.contains("mdkg.message.sent") && stdout.contains("message body"),
        "{stdout}"
    );
    let cursor = stdout
        .lines()
        .find_map(|l| l.strip_prefix("cursor "))
        .expect("a cursor")
        .to_owned();
    f.ok(&hub, "reader", &["msg", "ack", "m1"]);

    send("m2", "second body");
    let args = wait(&cursor);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let shown = f.ok(&near, "reader", &args);
    assert_eq!(
        shown["event"]["data"]["message"]["parts"][0]["text"],
        "second body"
    );
    f.ok(&hub, "reader", &["msg", "ack", "m2"]);
    let requests = fs::read_to_string(requests).unwrap();
    let calls: Vec<Value> = requests
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        calls
            .iter()
            .map(|call| call["op"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "events.wait",
            "events.wait",
            "msg.inbox",
            "events.wait",
            "msg.inbox"
        ]
    );
    for wait in calls.iter().filter(|c| c["op"] == "events.wait") {
        assert_eq!(wait["body"]["defer_mark"], true, "{wait}");
    }
    assert!(!store(&near).exists());
}

/// An external session, opened and running, as `actor` in `dir`.
fn session(f: &Fixture, dir: &Path, actor: &str, key: &str) -> String {
    let opened = f.ok(
        dir,
        actor,
        &[
            "session", "open", "--owner", "external", "--key", key, "--type", "worker",
        ],
    );
    let id = opened["session"]["session"]
        .as_str()
        .expect("session id")
        .to_owned();
    f.ok(
        dir,
        actor,
        &[
            "session",
            "transition",
            &id,
            "--to",
            "starting",
            "--key",
            &format!("{key}-s"),
        ],
    );
    f.ok(
        dir,
        actor,
        &[
            "session",
            "transition",
            &id,
            "--to",
            "running",
            "--turn",
            "1",
            "--pid",
            "4242",
            "--pid-start",
            "1794850000",
            "--boot-id",
            "boot-a",
        ],
    );
    id
}

/// An MCP server, `mdkg mcp` in `dir` as `actor`, initialized.
struct Mcp {
    child: std::process::Child,
    input: Option<std::process::ChildStdin>,
    output: BufReader<std::process::ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(f: &Fixture, dir: &Path, actor: &str) -> Self {
        Self::spawn(f.command(dir, actor, &["mcp"], &[]))
    }

    fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("mcp");
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().expect("stdout"));
        let mut mcp = Self {
            child,
            input,
            output,
            next: 0,
        };
        mcp.ask(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
        );
        mcp
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let input = self.input.as_mut().expect("stdin");
        writeln!(
            input,
            "{}",
            json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params})
        )
        .expect("write");
        input.flush().expect("flush");
        let mut line = String::new();
        self.output.read_line(&mut line).expect("read");
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("{line}"))
    }

    /// A tool's envelope.
    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.ask("tools/call", json!({"name": name, "arguments": arguments}));
        let text = reply["result"]["content"]
            .as_array()
            .and_then(|c| c.last())
            .and_then(|c| c["text"].as_str())
            .unwrap_or_else(|| panic!("{reply}"))
            .to_owned();
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("{text}"))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        self.input = None;
        self.child.wait().ok();
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_millis() as u64
}

/// R1, R2, R10: the queue, mail both ways, a node write and the MCP tools,
/// all through the stand-in's route, landing in H's store and graph; S's
/// store never exists.
#[test]
fn a_stand_in_works_on_the_hub_s_store_and_never_opens_its_own() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let s = f.standin(&graph);

    // The queue: H enqueues two `any` items and a `linux` one; S's session
    // claims one (`limit 1`, `class any`), atomically on H's store; H's own
    // claim then takes only the other `any` item, never S's.
    f.ok(
        &hub,
        "hub-root",
        &["session", "boot", "--boot-id", "boot-a", "--pid", "100"],
    );
    for (key, class, priority) in [
        ("w-a1", "any", "1"),
        ("w-a2", "any", "2"),
        ("w-l", "linux", "1"),
    ] {
        f.ok(
            &hub,
            "hub-root",
            &[
                "queue",
                "enqueue",
                "--incarnation",
                "1",
                "--key",
                key,
                "--kind",
                "work",
                "--class",
                class,
                "--priority",
                priority,
                "--subject",
                "task-x",
                "--handler",
                "worker",
                "--agent",
                "standin-root",
            ],
        );
    }
    let ext = session(&f, &s, "standin-root", "standin");
    let claimed = f.ok(
        &s,
        "standin-root",
        &[
            "queue",
            "claim",
            "--session",
            &ext,
            "--by",
            "standin-root",
            "--class",
            "any",
            "--limit",
            "1",
            "--lease-ms",
            "600000",
        ],
    );
    let items = claimed["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "the limit holds: {claimed}");
    let item = items[0]["item"].as_str().expect("an item").to_owned();
    assert_eq!(items[0]["claim_session"], ext.as_str());
    let hub_take = f.ok(
        &hub,
        "hub-root",
        &[
            "queue",
            "claim",
            "--incarnation",
            "1",
            "--by",
            "hub-root",
            "--class",
            "any",
            "--limit",
            "5",
        ],
    );
    let taken: Vec<&str> = hub_take["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|i| i["item"].as_str())
        .collect();
    assert_eq!(taken.len(), 1, "only the other `any` item: {hub_take}");
    assert!(
        !taken.contains(&item.as_str()),
        "H can't take S's claim: {hub_take}"
    );
    let shown = f.ok(&hub, "hub-root", &["queue", "show", &item]);
    assert_eq!(shown["item"]["state"], "claimed", "{shown}");

    // Once its lease lapses, the item reopens for H.
    let later = (now_ms() + 3_600_000).to_string();
    let (v, exit) = f.run(
        &hub,
        "hub-root",
        &[
            "queue",
            "claim",
            "--incarnation",
            "1",
            "--by",
            "hub-root",
            "--class",
            "any",
            "--limit",
            "5",
        ],
        &[("MDKG_NOW_MS", later)],
    );
    assert_eq!(exit, 0, "{v}");
    assert_eq!(
        v["data"]["items"][0]["item"],
        item.as_str(),
        "reopened: {v}"
    );

    // Mail from S's actor wakes H's `msg wait`; H's reply to it wakes S's.
    let waiting = f
        .command(
            &hub,
            "hub-root",
            &["msg", "wait", "--timeout", "60", "--json"],
            &[],
        )
        .stdout(Stdio::piped())
        .spawn()
        .expect("H waits");
    let asked = f.ok(
        &s,
        "standin-worker",
        &[
            "msg",
            "send",
            "--to",
            "hub-root",
            "--kind",
            "question",
            "--text",
            "from the stand-in",
        ],
    );
    let question = asked["message"]["messageId"]
        .as_str()
        .unwrap_or_else(|| panic!("{asked}"))
        .to_owned();
    let woke: Value = serde_json::from_slice(&waiting.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(woke["ok"], true, "{woke}");
    assert!(
        woke.to_string().contains(&question),
        "H woke for S's question: {woke}"
    );
    let waiting = f
        .command(
            &s,
            "standin-worker",
            &["msg", "wait", "--timeout", "60", "--json"],
            &[],
        )
        .stdout(Stdio::piped())
        .spawn()
        .expect("S waits over its route");
    let replied = f.ok(
        &hub,
        "hub-root",
        &[
            "msg",
            "send",
            "--to",
            "standin-worker",
            "--kind",
            "question",
            "--reply-to",
            &question,
            "--text",
            "from the hub",
        ],
    );
    let reply = replied["message"]["messageId"]
        .as_str()
        .expect("an id")
        .to_owned();
    let woke: Value = serde_json::from_slice(&waiting.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(woke["ok"], true, "{woke}");
    let said = woke.to_string();
    assert!(
        said.contains(&reply) && said.contains(&question),
        "S woke for the reply to its question: {woke}"
    );

    // A node H made, which S claims and finishes: the edit lands in H's
    // graph file.
    let made = f.ok(
        &hub,
        "hub-root",
        &["new", "task", "Finished on the stand-in"],
    );
    let id = made["id"]
        .as_str()
        .or(made["node"]["id"].as_str())
        .unwrap_or_else(|| panic!("{made}"))
        .to_owned();
    // A real task, not the template's placeholders, which a claim refuses.
    let path = fs::read_dir(hub.join(".mdkg/work"))
        .expect("work folder")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| fs::read_to_string(p).is_ok_and(|t| t.contains(&id)))
        .unwrap_or_else(|| panic!("{id}'s file: {made}"));
    let text = fs::read_to_string(&path).expect("node");
    let (head, _) = text
        .match_indices("---")
        .nth(1)
        .map(|(at, _)| text.split_at(at + 3))
        .expect("front matter");
    fs::write(
        &path,
        format!("{head}\n\n# Overview\n\nFinish it from the stand-in.\n"),
    )
    .expect("body");
    git(&hub, &["add", "-A"]);
    git(&hub, &["commit", "-q", "-m", "a real task"]);
    let before = f.ok(&hub, "hub-root", &["show", &id]);
    f.ok(&s, "standin-worker", &["claim", &id]);
    f.ok(&s, "standin-worker", &["done", &id]);
    let after = f.ok(&hub, "hub-root", &["show", &id]);
    assert_ne!(before, after, "S's edit changed H's node");
    assert!(after.to_string().contains("\"done\""), "{after}");

    // The MCP server on S answers its tools from H's store, and keeps
    // MCP's own restrictions: a channel post naming a node and range
    // without `withdraw_round` is refused as it is by H's own MCP server.
    let mut mcp = Mcp::start(&f, &s, "standin-worker");
    let listed = mcp.tool("queue_list", json!({}));
    assert!(
        listed.to_string().contains(&item),
        "H's queue over MCP: {listed}"
    );
    let inbox = mcp.tool("inbox", json!({}));
    assert!(inbox.to_string().contains("from the hub"), "{inbox}");
    let post =
        json!({"channel": "review", "kind": "note", "text": "x", "node": id, "range": "a..b"});
    let routed = mcp.tool("channel_post", post.clone());
    drop(mcp);
    let mut local = Mcp::start(&f, &hub, "standin-worker");
    let here = local.tool("channel_post", post);
    drop(local);
    assert_eq!(routed["ok"], false, "{routed}");
    assert_eq!(code(&routed), code(&here), "routed {routed} / local {here}");
    assert_eq!(
        routed["diagnostics"][0]["message"], here["diagnostics"][0]["message"],
        "MCP's own refusal: routed {routed} / local {here}"
    );
    assert!(routed.to_string().contains("withdraw_round"), "{routed}");

    assert!(!store(&s).exists(), "S never made a store of its own");
    assert!(store(&hub).exists());
}

/// A join whose host root serves another graph writes nothing: the far
/// side answers no request for a graph it doesn't serve.
#[test]
fn a_join_to_another_graph_s_root_writes_nothing() {
    let (f, graph) = Fixture::new();
    let other = f.make_hub("other");
    assert_ne!(graph, other);
    let s = f.clone("misjoined");
    let (v, exit) = f.run(
        &s,
        "standin-root",
        &[
            "machine",
            "join",
            &graph,
            "--machine",
            "standin",
            "--host",
            "hub",
            "--host-root",
            f.0.join("other").to_str().expect("UTF-8"),
            "--transport",
            MDKG,
        ],
        &[],
    );
    assert_ne!(exit, 0, "{v}");
    assert_eq!(code(&v), "api.graph_unknown", "{v}");
    assert!(
        !s.join(".git/mdkg/config.local.json").exists(),
        "nothing written"
    );
    // And a line routed there by hand is refused before it runs.
    f.route_to(&s, &graph, &f.0.join("other"), &[MDKG]);
    let (v, _) = f.run(
        &s,
        "standin-worker",
        &[
            "msg", "send", "--to", "hub-root", "--kind", "note", "--text", "astray",
        ],
        &[],
    );
    assert_eq!(code(&v), "api.graph_unknown", "{v}");
    let inbox = f.ok(&f.0.join("other"), "hub-root", &["msg", "inbox", "--all"]);
    assert!(!inbox.to_string().contains("astray"), "{inbox}");
    assert!(!store(&s).exists());
}

/// F2, F3: on a routed checkout, no command opens, reads, copies or
/// restores the local store, an older one left from before the join
/// included; and a reach for another graph refuses rather than running
/// here.
#[test]
fn a_routed_checkout_never_touches_its_own_store() {
    let (f, graph) = Fixture::new();
    let s = f.clone("old-store");
    f.ok(
        &s,
        "standin-root",
        &["session", "boot", "--boot-id", "boot-s", "--pid", "100"],
    );
    assert!(store(&s).exists(), "a store from before the join");
    let copy = s.join(".git/mdkg/coord.copy.sqlite");
    fs::copy(store(&s), &copy).expect("a copy");
    f.route(&s, &graph, &[MDKG]);
    let before = fs::read(store(&s)).expect("store bytes");
    let side = |p: &str| s.join(format!(".git/mdkg/coord.sqlite{p}"));
    let (wal, shm) = (side("-wal").exists(), side("-shm").exists());
    for args in [
        &["doctor", "--only", "store"][..],
        &["verify"],
        &["store", "restore", copy.to_str().expect("UTF-8")],
    ] {
        let (v, _) = f.run(&s, "standin-root", args, &[]);
        assert_eq!(v["ok"], false, "{args:?}: {v}");
        assert!(
            v.to_string().contains("is on another machine"),
            "{args:?}: {v}"
        );
        assert_eq!(
            fs::read(store(&s)).expect("store bytes"),
            before,
            "{args:?}"
        );
        assert_eq!(
            (side("-wal").exists(), side("-shm").exists()),
            (wal, shm),
            "{args:?}"
        );
    }
    // A machine-local config that no longer reads as config:
    // still refused, and the store still untouched, read-only reads too.
    fs::write(s.join(".git/mdkg/config.local.json"), "{ not JSON").expect("broken config");
    for args in [
        &["--read-only", "status"][..],
        &["doctor", "--only", "store"],
        &["status"],
    ] {
        let (v, exit) = f.run(&s, "standin-root", args, &[]);
        assert_ne!(exit, 0, "{args:?}: {v}");
        assert_eq!(
            fs::read(store(&s)).expect("store bytes"),
            before,
            "{args:?}"
        );
        assert_eq!(
            (side("-wal").exists(), side("-shm").exists()),
            (wal, shm),
            "{args:?}"
        );
    }
    // A reach naming another graph only: refused, and no store is made.
    let t = f.clone("elsewhere");
    f.route(&t, "0192f3a0-0000-7000-8000-00000000ffff", &[MDKG]);
    let (v, exit) = f.run(&t, "standin-root", &["status"], &[]);
    assert_eq!(code(&v), "remote.unsupported", "{v}");
    assert_ne!(exit, 0);
    assert!(!store(&t).exists());
}

/// F6: a routed `--read-only` read runs read-only on the hub: the hub's
/// store, its WAL included, is byte for byte what it was, where the same
/// read without the flag marks the mail it shows there.
#[test]
fn a_routed_read_only_read_writes_nothing_on_the_hub() {
    let (f, graph) = Fixture::new();
    let s = f.clone("reader");
    f.route(&s, &graph, &[MDKG]);
    let hub = f.hub();
    f.ok(
        &hub,
        "hub-root",
        &[
            "msg",
            "send",
            "--to",
            "standin-worker",
            "--kind",
            "note",
            "--text",
            "unread here",
        ],
    );
    // A read-only request opens the store for itself first, so the WAL
    // it finds missing may be left there empty: no content.
    let bytes = || {
        let wal = store(&hub).with_file_name("coord.sqlite-wal");
        (
            fs::read(store(&hub)).expect("store"),
            fs::read(wal).unwrap_or_default(),
        )
    };
    let before = bytes();
    // It shows the mail, or, with no process holding the hub's store
    // open, refuses as a local read-only read does.
    let (v, _) = f.run(&s, "standin-worker", &["--read-only", "msg", "inbox"], &[]);
    assert!(
        v.to_string().contains("unread here") || code(&v) == "store.read_idle_wal",
        "{v}"
    );
    assert!(
        bytes() == before,
        "the read-only read wrote the hub's store: {v}"
    );
    let v = f.ok(&s, "standin-worker", &["msg", "inbox"]);
    assert!(v.to_string().contains("unread here"), "{v}");
    assert!(
        bytes() != before,
        "the read-write read marked it, so the check can tell"
    );
}

/// R4: a transport that exits 255, or a program that isn't there, is
/// `remote.unreachable` (exit 69), and S's store is never made in its place.
#[test]
fn a_dead_transport_is_unreachable_and_never_the_local_store() {
    let (f, graph) = Fixture::new();
    for (name, transport) in [
        ("exits", vec!["/bin/sh", "-c", "exit 255"]),
        ("missing", vec!["/nonexistent/mdkg"]),
    ] {
        let s = f.clone(name);
        f.route(&s, &graph, &transport);
        for args in [
            &["status"][..],
            &[
                "msg", "send", "--to", "hub-root", "--kind", "note", "--text", "x",
            ],
        ] {
            let (v, exit) = f.run(&s, "standin-worker", args, &[]);
            assert_eq!(exit, 69, "{name} {args:?}: {v}");
            assert_eq!(code(&v), "remote.unreachable", "{v}");
        }
        assert!(!store(&s).exists(), "{name}: no local store");
    }
}

/// The far side, killed with its whole group once it has written its
/// answer: the write ran, and its answer never reaches the near side.
const KILLED_AFTER_ANSWER: &str = "\"$0\" \"$@\" | { IFS= read -r answer; kill -KILL 0; }";

#[test]
fn a_routed_send_with_a_lost_answer_prints_only_the_diagnostic() {
    let (f, graph) = Fixture::new();
    let s = f.clone("lossy");
    f.route(&s, &graph, &["/bin/sh", "-c", KILLED_AFTER_ANSWER, MDKG]);
    let out = f
        .command(
            &s,
            "standin-worker",
            &[
                "msg",
                "send",
                "--to",
                "hub-root",
                "--kind",
                "note",
                "--text",
                "lost reply",
            ],
            &[],
        )
        .output()
        .expect("text mode");
    assert_eq!(out.status.code(), Some(69), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("remote.unreachable"), "{stderr}");
    let request_id = stderr
        .split_once("the request ")
        .and_then(|(_, tail)| tail.split_once(" was sent, so it may have run there"))
        .map(|(id, _)| id);
    assert!(
        request_id.is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
        "{stderr}"
    );
    assert!(out.stdout.is_empty(), "{out:?}");
}

/// R5, F5: the far side runs a write and is killed before its answer
/// arrives: the call answers `outcome: unknown` with its request id, exit
/// 69, through every printer (`msg send` and `msg ack`, JSON and text), and
/// the write ran once.
#[test]
fn a_lost_answer_after_a_write_is_unknown_and_not_retried() {
    let (f, graph) = Fixture::new();
    let s = f.clone("lossy");
    f.route(&s, &graph, &["/bin/sh", "-c", KILLED_AFTER_ANSWER, MDKG]);
    let unknown = |v: &Value| {
        assert_eq!(code(v), "remote.unreachable", "{v}");
        assert_eq!(v["data"]["outcome"], "unknown", "{v}");
        assert!(
            v["data"]["request_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "{v}"
        );
    };
    let (v, exit) = f.run(
        &s,
        "standin-worker",
        &[
            "msg",
            "send",
            "--to",
            "hub-root",
            "--kind",
            "note",
            "--text",
            "maybe landed",
        ],
        &[],
    );
    assert_eq!(exit, 69, "{v}");
    unknown(&v);
    let inbox = f.ok(&f.hub(), "hub-root", &["msg", "inbox", "--all"]);
    assert_eq!(
        inbox.to_string().matches("maybe landed").count(),
        1,
        "ran once: {inbox}"
    );

    let sent = f.ok(
        &f.hub(),
        "hub-root",
        &[
            "msg",
            "send",
            "--to",
            "standin-worker",
            "--kind",
            "note",
            "--text",
            "ack me",
        ],
    );
    let id = sent["message"]["messageId"]
        .as_str()
        .expect("an id")
        .to_owned();
    let (v, exit) = f.run(&s, "standin-worker", &["msg", "ack", &id], &[]);
    assert_eq!(exit, 69, "{v}");
    unknown(&v);
    let text = f
        .command(&s, "standin-worker", &["msg", "ack", &id], &[])
        .output()
        .expect("text mode");
    assert_eq!(text.status.code(), Some(69), "{text:?}");
    assert!(
        String::from_utf8_lossy(&text.stderr).contains("remote.unreachable"),
        "{text:?}"
    );
    assert!(!store(&s).exists());
}

/// R2, R3: `serve --stdio` answers each line with its id and version, and
/// refuses a person, a host, an operator and a launcher operation without
/// running them; and the stand-in's own refusals send nothing.
#[test]
fn the_far_side_answers_by_id_and_refuses_people_and_host_operations() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let mut far = isolated(&mut Command::new(MDKG))
        .args(["--root", hub.to_str().unwrap(), "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("serve --stdio");
    let mut input = far.stdin.take().unwrap();
    let mut output = BufReader::new(far.stdout.take().unwrap());
    let mut ask = |line: Value| -> Value {
        writeln!(input, "{line}").unwrap();
        input.flush().unwrap();
        let mut reply = String::new();
        output.read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap_or_else(|_| panic!("{reply}"))
    };
    let status = ask(
        json!({"v": 1, "id": "a", "graph": graph, "op": "coordination.status", "body": {}, "actor": "lane-a"}),
    );
    assert_eq!(
        (
            status["v"].as_u64(),
            status["id"].as_str(),
            status["exit"].as_u64()
        ),
        (Some(1), Some("a"), Some(0)),
        "{status}"
    );
    assert_eq!(status["envelope"]["ok"], true, "{status}");
    for (id, op, actor) in [
        ("b", "msg.send", "human:alice"),
        ("c", "node.edit", "lane-a"),
        ("d", "goal.activate", "lane-a"),
        ("l", "msg.import", "lane-a"),
    ] {
        let refused = ask(
            json!({"v": 1, "id": id, "graph": graph, "op": op, "body": {"to": "hub-root", "kind": "note", "text": "refused-text"}, "actor": actor}),
        );
        assert_eq!(refused["id"], id);
        assert_ne!(refused["exit"], 0);
        assert_eq!(
            refused["envelope"]["diagnostics"][0]["code"], "remote.unsupported",
            "{refused}"
        );
    }
    let skewed = ask(
        json!({"v": 2, "id": "e", "graph": graph, "op": "coordination.status", "body": {}, "actor": "lane-a"}),
    );
    assert_eq!(
        skewed["envelope"]["diagnostics"][0]["code"], "remote.version",
        "{skewed}"
    );
    drop(input);
    assert!(far.wait().unwrap().success());
    let inbox = f.ok(&hub, "hub-root", &["msg", "inbox", "--all"]);
    assert!(
        !inbox.to_string().contains("refused-text"),
        "nothing was sent: {inbox}"
    );

    // The stand-in refuses a person and a host operation before it sends.
    let s = f.clone("refusing");
    f.route(&s, &graph, &[MDKG]);
    let (v, exit) = f.run(
        &s,
        "human:alice",
        &[
            "msg", "send", "--to", "hub-root", "--kind", "note", "--text", "x",
        ],
        &[],
    );
    assert_eq!(code(&v), "remote.unsupported", "{v}");
    assert_eq!(exit, 1);
    let (v, _) = f.run(&s, "lane-a", &["agents", "up", "--once"], &[]);
    assert_eq!(code(&v), "remote.unsupported", "{v}");
    assert!(!store(&s).exists());
}

/// R7: a join whose `status` check fails keeps nothing; R8: a routed
/// checkout's stop rules say `remote.hook_unsupported` and allow, an
/// unbound edit is refused, and no hook opens a store.
#[test]
fn a_failed_join_keeps_nothing_and_routed_hooks_allow_with_a_notice() {
    let (f, graph) = Fixture::new();
    let s = f.clone("joining");
    let (v, exit) = f.run(
        &s,
        "standin-root",
        &[
            "machine",
            "join",
            &graph,
            "--machine",
            "standin",
            "--host",
            "hub",
            "--host-root",
            "/nowhere",
            "--transport",
            "/bin/false",
        ],
        &[],
    );
    assert_ne!(exit, 0, "{v}");
    assert_eq!(code(&v), "remote.unreachable", "{v}");
    assert!(
        !s.join(".git/mdkg/config.local.json").exists(),
        "the join was taken back"
    );

    f.route(&s, &graph, &[MDKG]);
    // A stop's store-reading rules don't run here, and the stop goes on
    // (their notice is context, which a Claude stop doesn't show).
    let stop = json!({"hook_event_name": "Stop", "session_id": "s-1", "cwd": s, "stop_hook_active": false});
    let out = f.hook(&s, "standin-worker", "claude", "Stop", &stop);
    assert!(out.status.success(), "{out:?}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("block"),
        "{out:?}"
    );
    // An unbound Codex session's edit is refused, as on any
    // checkout: the owner checks its lease, so the actor must be sure.
    fs::write(s.join("notes.txt"), "a\n").expect("a file");
    let edit = json!({"session_id": "019a1111-1111-7111-8111-111111111111", "cwd": s,
        "hook_event_name": "PreToolUse", "turn_id": "t", "tool_name": "apply_patch",
        "tool_input": {"command": "*** Begin Patch\n*** Update File: notes.txt\n@@\n-a\n+b\n*** End Patch"}});
    let out = f.hook(&s, "standin-worker", "codex", "PreToolUse", &edit);
    assert_eq!(out.status.code(), Some(2), "Codex's deny: {out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("can't read this session's binding"),
        "{out:?}"
    );
    assert!(!store(&s).exists(), "the hooks opened no store");
}

/// A routed checkout's hooks ask the hub. The session start names the
/// stand-in's mail on H, marking nothing shown there (its ack is still
/// refused); an edit is placed in S and refused until S's actor holds its
/// lease on H, and git's folder is refused without asking; git's pre-commit
/// refuses an agent's staged file H shows no lease on, and passes it once
/// leased. S's store is never made.
#[test]
fn a_routed_checkout_s_hooks_ask_the_hub_for_mail_and_leases() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    fs::write(hub.join("notes.txt"), "a\n").expect("a file");
    git(&hub, &["add", "notes.txt"]);
    git(&hub, &["commit", "-q", "-m", "notes"]);
    let s = f.standin(&graph);
    let sent = f.ok(
        &hub,
        "hub-root",
        &[
            "msg",
            "send",
            "--to",
            "standin-worker",
            "--kind",
            "note",
            "--text",
            "for the stand-in",
        ],
    );
    let id = sent["message"]["messageId"]
        .as_str()
        .expect("an id")
        .to_owned();

    let started = json!({"hook_event_name": "SessionStart", "session_id": "s-1", "cwd": s, "source": "startup"});
    let out = f.hook(&s, "standin-worker", "claude", "SessionStart", &started);
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("You have mdkg mail") && said.contains("note from hub-root"),
        "{out:?}"
    );
    assert!(!said.contains("for the stand-in"), "never a body: {out:?}");
    assert!(!said.contains("remote.hook_unsupported"), "{out:?}");
    let (v, _) = f.run(&hub, "standin-worker", &["msg", "ack", &id], &[]);
    assert!(
        v.to_string().contains("not_shown"),
        "the notice marked nothing shown: {v}"
    );

    let write = |path: &Path| {
        json!({"session_id": "s-1", "cwd": s, "hook_event_name": "PreToolUse",
            "tool_name": "Write", "tool_input": {"file_path": path, "content": "b\n"}})
    };
    let denied = |out: &std::process::Output| String::from_utf8_lossy(&out.stdout).contains("deny");
    let out = f.hook(
        &s,
        "standin-worker",
        "claude",
        "PreToolUse",
        &write(&s.join("notes.txt")),
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        denied(&out) && String::from_utf8_lossy(&out.stdout).contains("no lease of yours"),
        "unleased on H: {out:?}"
    );
    let out = f.hook(
        &s,
        "standin-worker",
        "claude",
        "PreToolUse",
        &write(&s.join(".git/config")),
    );
    assert!(
        denied(&out) && String::from_utf8_lossy(&out.stdout).contains("git's own folder"),
        "{out:?}"
    );

    let pre_commit = || {
        f.command(
            &s,
            "standin-worker",
            &["hooks", "run", "--harness", "git", "--native", "pre-commit"],
            &[("AI_AGENT", "1".to_owned())],
        )
        .stdin(Stdio::null())
        .output()
        .expect("git hook")
    };
    fs::write(s.join("notes.txt"), "b\n").expect("an edit");
    git(&s, &["add", "notes.txt"]);
    let out = pre_commit();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no lease of yours on 1 staged file"),
        "{out:?}"
    );

    f.ok(&s, "standin-worker", &["claim", "notes.txt"]);
    let out = f.hook(
        &s,
        "standin-worker",
        "claude",
        "PreToolUse",
        &write(&s.join("notes.txt")),
    );
    assert!(out.status.success(), "{out:?}");
    assert!(!denied(&out), "leased on H: {out:?}");
    let out = pre_commit();
    assert!(out.status.success(), "{out:?}");
    assert!(!store(&s).exists(), "the hooks opened no store");
}

/// A hub that doesn't answer within the rule's deadline (a transport that
/// hangs, or one that can't start), or a machine-local config that can't be
/// read (it may route here): the session start says the mail is unavailable,
/// an edit is refused, and each hook ends well before the hanging transport
/// would.
#[test]
fn a_routed_hook_that_can_t_reach_the_hub_says_so_and_refuses_edits() {
    const MISSING_TRANSPORT: &str = "/nonexistent/mdkg";

    let (f, graph) = Fixture::new();
    for (name, transport) in [
        ("missing", Some(vec![MISSING_TRANSPORT])),
        ("hangs", Some(vec!["/bin/sh", "-c", "sleep 30"])),
        ("unreadable", None),
    ] {
        let s = f.clone(name);
        match transport {
            Some(transport) => f.route(&s, &graph, &transport),
            None => {
                fs::create_dir_all(s.join(".git/mdkg")).expect("the clone's mdkg folder");
                fs::write(s.join(".git/mdkg/config.local.json"), "{ not JSON")
                    .expect("a broken config");
            }
        }
        let started = std::time::Instant::now();
        let input = json!({"hook_event_name": "SessionStart", "session_id": "s-1", "cwd": s, "source": "startup"});
        let out = f.hook(&s, "standin-worker", "claude", "SessionStart", &input);
        assert!(out.status.success(), "{name}: {out:?}");
        let notice = String::from_utf8_lossy(&out.stdout);
        assert!(!notice.contains(MISSING_TRANSPORT), "{name}: {notice}");
        assert!(
            notice.contains("mail is unavailable (the owner's inbox couldn't be read)"),
            "{name}: {out:?}"
        );
        let edit = json!({"session_id": "s-1", "cwd": s, "hook_event_name": "PreToolUse",
            "tool_name": "Write", "tool_input": {"file_path": s.join("notes.txt"), "content": "b\n"}});
        let out = f.hook(&s, "standin-worker", "claude", "PreToolUse", &edit);
        assert!(out.status.success(), "{name}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("deny")
                && String::from_utf8_lossy(&out.stdout).contains("couldn't check your lease"),
            "{name}: {out:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{name}: both hooks ended by their deadlines, in {:?}",
            started.elapsed()
        );
        assert!(!store(&s).exists(), "{name}: no local store");
    }
}

/// `git` in `dir` with `args`, its stdout.
fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = isolated(Command::new("git").arg("-C").arg(dir).args(args))
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The store's bytes and its WAL's (none read as empty): a hook's read
/// changes neither.
fn store_bytes(clone: &Path) -> (Vec<u8>, Vec<u8>) {
    let wal = clone.join(".git/mdkg/coord.sqlite-wal");
    (
        fs::read(store(clone)).unwrap_or_default(),
        fs::read(wal).unwrap_or_default(),
    )
}

/// A Claude `Write` of `path` from `dir`.
fn claude_write(dir: &Path, path: &Path) -> Value {
    json!({"session_id": "s-1", "cwd": dir, "hook_event_name": "PreToolUse",
        "tool_name": "Write", "tool_input": {"file_path": path, "content": "b\n"}})
}

/// A hook's reads create no store on a hub that has none, and change none on
/// a hub that has one.
#[test]
fn a_routed_hook_s_reads_neither_create_nor_change_the_hub_s_store() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    assert!(!store(&hub).exists(), "a fresh hub has no store yet");
    let s = f.clone("fresh");
    f.route(&s, &graph, &[MDKG]);
    let started = json!({"hook_event_name": "SessionStart", "session_id": "s-1", "cwd": s, "source": "startup"});
    let out = f.hook(&s, "standin-worker", "claude", "SessionStart", &started);
    assert!(out.status.success(), "{out:?}");
    // No store yet is no mail, not unavailable mail.
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "{out:?}"
    );
    let out = f.hook(
        &s,
        "standin-worker",
        "claude",
        "PreToolUse",
        &claude_write(&s, &s.join("notes.txt")),
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("deny"),
        "{out:?}"
    );
    assert!(!store(&hub).exists(), "the hooks made the hub no store");

    f.ok(&s, "standin-worker", &["claim", "--new", "notes.txt"]);
    let before = store_bytes(&hub);
    let out = f.hook(&s, "standin-worker", "claude", "SessionStart", &started);
    assert!(out.status.success(), "{out:?}");
    let out = f.hook(
        &s,
        "standin-worker",
        "claude",
        "PreToolUse",
        &claude_write(&s, &s.join("notes.txt")),
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("deny"),
        "leased: {out:?}"
    );
    assert!(
        store_bytes(&hub) == before,
        "the hooks wrote nothing on the hub"
    );
}

#[test]
fn a_routed_session_notice_reports_a_store_upgrade_as_unavailable_mail() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let s = f.clone("older-store");
    f.route(&s, &graph, &[MDKG]);
    f.ok(&hub, "hub-root", &["claim", "--new", "notes.txt"]);
    let db = common::hold_store(&store(&hub));
    db.execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
        .expect("an older schema");
    let before = store_bytes(&hub);

    let started = json!({"hook_event_name": "SessionStart", "session_id": "s-1", "cwd": s, "source": "startup"});
    let out = f.hook(&s, "standin-worker", "claude", "SessionStart", &started);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains("mail is unavailable (the coordinator store needs an upgrade)"),
        "{out:?}"
    );
    assert!(
        store_bytes(&hub) == before,
        "the hook changed the hub store"
    );
    assert!(!store(&s).exists(), "the hook made no local store");
}

#[test]
fn a_routed_session_notice_reports_crash_recovery_and_leaves_the_journal() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let s = f.clone("crashed-store");
    f.route(&s, &graph, &[MDKG]);
    f.ok(&hub, "hub-root", &["claim", "--new", "notes.txt"]);
    let path = store(&hub);
    let (journal, database_bytes, journal_bytes) = common::crash_store(&path);

    let started = json!({"hook_event_name": "SessionStart", "session_id": "s-1", "cwd": s, "source": "startup"});
    let out = f.hook(&s, "standin-worker", "claude", "SessionStart", &started);
    assert!(out.status.success(), "{out:?}");
    assert!(
        fs::read(path).expect("database") == database_bytes,
        "the hook changed the database"
    );
    assert!(
        fs::read(journal).expect("journal") == journal_bytes,
        "the hook changed the hot journal"
    );
    assert!(!store(&s).exists(), "the hook made no local store");
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains("mail is unavailable (the coordinator store needs crash recovery)"),
        "{out:?}"
    );
}

/// The owner checks the lease on the routed checkout's own branch, never its
/// own: a lease taken on `main` doesn't let the stand-in edit once it works
/// on `feature`, with lease scope `branch`.
#[test]
fn a_routed_lease_check_asks_for_the_stand_in_s_branch() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    git(&hub, &["config", "mdkg.leaseScope", "branch"]);
    let s = f.standin(&graph);
    git(&s, &["config", "mdkg.leaseScope", "branch"]);
    f.ok(&s, "standin-worker", &["claim", "--new", "notes.txt"]);
    let edit = claude_write(&s, &s.join("notes.txt"));
    let out = f.hook(&s, "standin-worker", "claude", "PreToolUse", &edit);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("deny"),
        "on main: {out:?}"
    );
    git(&s, &["checkout", "-q", "-b", "feature"]);
    assert_eq!(git_out(&s, &["branch", "--show-current"]), "feature");
    let out = f.hook(&s, "standin-worker", "claude", "PreToolUse", &edit);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("no lease of yours"),
        "main's lease doesn't cover feature: {out:?}"
    );
}

/// The far side, answering each line two seconds late.
const SLOW_ANSWERS: &str =
    "\"$0\" \"$@\" | while IFS= read -r answer; do sleep 2; printf '%s\\n' \"$answer\"; done";

/// One budget for the hook, however many paths it asks about: three leased
/// staged files whose answers take two seconds each don't fit a five-second
/// rule, so the agent's commit is refused.
#[test]
fn a_routed_pre_commit_has_one_budget_for_every_staged_path() {
    let (f, graph) = Fixture::new();
    let s = f.clone("slow");
    f.route(&s, &graph, &[MDKG]);
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(s.join(name), "x\n").expect("a file");
        f.ok(&s, "standin-worker", &["claim", "--new", name]);
    }
    git(&s, &["add", "a.txt", "b.txt", "c.txt"]);
    f.route(&s, &graph, &["/bin/sh", "-c", SLOW_ANSWERS, MDKG]);
    let started = std::time::Instant::now();
    let out = f
        .command(
            &s,
            "standin-worker",
            &["hooks", "run", "--harness", "git", "--native", "pre-commit"],
            &[("AI_AGENT", "1".to_owned())],
        )
        .stdin(Stdio::null())
        .output()
        .expect("git hook");
    assert!(!out.status.success(), "past its budget: {out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("couldn't check your leases"),
        "{out:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "one budget, in {:?}",
        started.elapsed()
    );
}

/// A graph nested in its repository is routed by the graph's own root, which
/// pre-commit finds from `--root`, not the repository's top.
#[test]
fn a_nested_graph_s_pre_commit_asks_the_hub_by_the_graph_s_root() {
    let (f, _) = Fixture::new();
    let hub = f.0.join("nested-hub");
    fs::create_dir_all(hub.join("nested")).expect("the hub's folders");
    git(&hub, &["init", "-q", "-b", "main"]);
    let (init, _) = f.run(
        &hub.join("nested"),
        "hub-root",
        &["init", "--graph-only", "--work", "shared", "--no-gitignore"],
        &[],
    );
    assert_eq!(init["ok"], true, "{init}");
    git(&hub, &["add", "-A"]);
    git(&hub, &["commit", "-q", "-m", "graph"]);
    let config: Value =
        serde_json::from_slice(&fs::read(hub.join("nested/.mdkg/config.json")).expect("config"))
            .expect("config JSON");
    let graph = config["graph_id"].as_str().expect("a graph id").to_owned();
    let s = f.0.join("nested-standin");
    let out = isolated(Command::new("git").arg("clone").arg("-q").arg(&hub).arg(&s))
        .output()
        .expect("git clone");
    assert!(out.status.success(), "{out:?}");
    f.route_to(&s, &graph, &hub.join("nested"), &[MDKG]);
    let nested = s.join("nested");
    fs::write(nested.join("notes.txt"), "x\n").expect("a file");
    git(&s, &["add", "nested/notes.txt"]);
    let root = nested.to_str().expect("a UTF-8 path").to_owned();
    let pre_commit = || {
        f.command(
            &s,
            "standin-worker",
            &[
                "--root",
                &root,
                "hooks",
                "run",
                "--harness",
                "git",
                "--native",
                "pre-commit",
            ],
            &[("AI_AGENT", "1".to_owned())],
        )
        .stdin(Stdio::null())
        .output()
        .expect("git hook")
    };
    let out = pre_commit();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no lease of yours on 1 staged file"),
        "the hub answered: {out:?}"
    );
    f.ok(&nested, "standin-worker", &["claim", "--new", "notes.txt"]);
    let out = pre_commit();
    assert!(out.status.success(), "leased on the hub: {out:?}");
    assert!(!store(&s).exists(), "no local store");
}

/// The watch lease holds across separate `serve --stdio` processes on the
/// hub. While one far side's named wait waits, another's wait on the same
/// mailbox and watch, with another filter, is refused busy; the first wakes
/// for its thread's mail only, with an attempt token the other process acks
/// under.
#[test]
fn separate_stdio_far_sides_share_one_watch_lease() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let (mut far_a, ask_a) = far_side(&hub);
    let (mut far_b, mut ask_b) = far_side(&hub);
    let line = |id: &str, op: &str, body: Value| json!({"v": 1, "id": id, "graph": graph, "op": op, "body": body, "actor": "lane-a"});
    let wait = line(
        "a1",
        "msg.wait",
        json!({"watch": "loop", "thread": "thread-u1k", "timeout": 60}),
    );
    let woke = std::thread::scope(|scope| {
        let mut ask_a = ask_a;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let waiting = 'armed: loop {
            let wait = wait.clone();
            let waiting = scope.spawn(move || {
                let reply = ask_a(wait);
                (reply, ask_a)
            });
            loop {
                assert!(std::time::Instant::now() < until, "never refused busy");
                if waiting.is_finished() {
                    // Its arm met the probe's own short lease: arm again.
                    let (ended, back) = waiting.join().expect("the wait answers");
                    assert_eq!(code(&ended["envelope"]), "msg.watch_busy", "{ended}");
                    ask_a = back;
                    continue 'armed;
                }
                let other = ask_b(line(
                    "b1",
                    "msg.wait",
                    json!({"watch": "loop", "kind": "handoff", "timeout": 0}),
                ));
                match code(&other["envelope"]) {
                    "msg.watch_busy" => break 'armed waiting,
                    "msg.wait_timeout" => {
                        // B's process keeps the lease it timed out with
                        // until it completes the watch.
                        let done = ask_b(line(
                            "b2",
                            "msg.wait",
                            json!({"watch": "loop", "done": true}),
                        ));
                        assert_eq!(done["envelope"]["ok"], true, "{done}");
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    _ => panic!("{other}"),
                }
            }
        };
        // Mail outside the thread doesn't end the wait; the thread's does.
        for (id, context) in [("off-thread", None), ("on-thread", Some("thread-u1k"))] {
            let mut args = vec!["msg", "send", "--to", "lane-a", "--kind", "note"];
            args.extend(["--id", id, "--text", id]);
            if let Some(context) = context {
                args.extend(["--context", context]);
            }
            f.ok(&hub, "hub-root", &args);
        }
        waiting.join().expect("the wait answers").0
    });
    assert_eq!(woke["envelope"]["ok"], true, "{woke}");
    let data = &woke["envelope"]["data"];
    let got: Vec<&str> = data["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|m| m["messageId"].as_str())
        .collect();
    assert_eq!(got, vec!["on-thread"], "{woke}");
    let attempt = data["attempt"].as_str().expect("an attempt").to_owned();
    // Acked from the other process, under the attempt.
    let acked = ask_b(line(
        "b3",
        "msg.ack",
        json!({"ids": ["on-thread"], "attempt": attempt}),
    ));
    assert_eq!(acked["envelope"]["ok"], true, "{acked}");
    assert_eq!(
        acked["envelope"]["data"]["acked"][0]["messageId"],
        "on-thread"
    );
    drop(ask_b);
    assert!(far_b.wait().expect("far side B").success());
    far_a.kill().ok();
    far_a.wait().ok();
}

/// A `serve --stdio` connection closed while its named wait waits (the near
/// side gone, its process still running the wait) cancels that wait, which
/// releases its lease: a replacement on another connection isn't busy, and
/// the closed side answers `api.draining` and exits.
#[test]
fn a_closed_stdio_connection_releases_its_waits_lease() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let (mut far_b, mut ask_b) = far_side(&hub);
    let line = |id: &str, body: Value| json!({"v": 1, "id": id, "graph": graph, "op": "msg.wait", "body": body, "actor": "lane-a"});
    let mut far_a = isolated(&mut Command::new(MDKG))
        .args([
            "--root",
            hub.to_str().expect("a UTF-8 path"),
            "serve",
            "--stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("serve --stdio");
    let mut input = far_a.stdin.take().expect("stdin");
    let replies = {
        let output = BufReader::new(far_a.stdout.take().expect("stdout"));
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        std::thread::spawn(move || {
            for reply in output.lines().map_while(Result::ok) {
                if tx
                    .send(serde_json::from_str(&reply).expect("a reply"))
                    .is_err()
                {
                    break;
                }
            }
        });
        rx
    };
    let wait = line("a1", json!({"watch": "loop", "timeout": 60}));
    writeln!(input, "{wait}").expect("a request");
    input.flush().expect("a request");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        assert!(std::time::Instant::now() < until, "never refused busy");
        if let Ok(early) = replies.try_recv() {
            // A's arm met the probe's own short lease: arm it again.
            assert_eq!(code(&early["envelope"]), "msg.watch_busy", "{early}");
            writeln!(input, "{wait}").expect("a request");
            input.flush().expect("a request");
            continue;
        }
        let probe = ask_b(line("b1", json!({"watch": "loop", "timeout": 0})));
        match code(&probe["envelope"]) {
            "msg.watch_busy" => break,
            "msg.wait_timeout" => {
                // B keeps the lease it timed out with until it completes.
                let done = ask_b(line("b3", json!({"watch": "loop", "done": true})));
                assert_eq!(done["envelope"]["ok"], true, "{done}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => panic!("{probe}"),
        }
    }
    // The near side goes away: A's stdin closes while its wait waits.
    drop(input);
    let ended = replies
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the cancelled wait answers");
    assert_eq!(code(&ended["envelope"]), "api.draining", "{ended}");
    assert!(far_a.wait().expect("far side A").success());
    // The replacement on another connection isn't busy.
    let replaced = ask_b(line("b2", json!({"watch": "loop", "timeout": 0})));
    assert_eq!(
        code(&replaced["envelope"]),
        "msg.wait_timeout",
        "{replaced}"
    );
    drop(ask_b);
    assert!(far_b.wait().expect("far side B").success());
}

/// Between two arms of a named watch, the lease stays with the live
/// `serve --stdio` process that ran them: another process trying in that
/// gap is busy, whether the arm ended with a page or a timeout, and the
/// holder's next arm resumes it. Its completion (`done`) frees it at once;
/// after one, its next arm starts afresh; and once its process is gone, the
/// next waiter takes it at once.
#[test]
fn a_live_stdio_holder_keeps_its_watch_between_arms_until_done() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let (mut far_a, mut ask_a) = far_side(&hub);
    let (mut far_b, mut ask_b) = far_side(&hub);
    let line = |id: &str, body: Value| json!({"v": 1, "id": id, "graph": graph, "op": "msg.wait", "body": body, "actor": "lane-a"});
    let arm = json!({"watch": "loop", "timeout": 0});
    let done = json!({"watch": "loop", "done": true});
    // A's arm ends with a timeout: B, between A's arms, is busy.
    let a1 = ask_a(line("a1", arm.clone()));
    assert_eq!(code(&a1["envelope"]), "msg.wait_timeout", "{a1}");
    let b1 = ask_b(line("b1", arm.clone()));
    assert_eq!(code(&b1["envelope"]), "msg.watch_busy", "{b1}");
    // A's next arm resumes it, and ends with a page: B is still busy.
    f.ok(
        &hub,
        "hub-root",
        &[
            "msg", "send", "--to", "lane-a", "--kind", "note", "--id", "m1", "--text", "m1",
        ],
    );
    let a2 = ask_a(line("a2", arm.clone()));
    assert_eq!(a2["envelope"]["ok"], true, "{a2}");
    assert_eq!(a2["envelope"]["data"]["messages"][0]["messageId"], "m1");
    let b2 = ask_b(line("b2", arm.clone()));
    assert_eq!(code(&b2["envelope"]), "msg.watch_busy", "{b2}");
    // B can't complete A's watch either.
    let b3 = ask_b(line("b3", done.clone()));
    assert_eq!(code(&b3["envelope"]), "msg.watch_busy", "{b3}");
    // A completes it: B takes it at once (and gets m1, still unacked),
    // and keeps it after its arm.
    let a3 = ask_a(line("a3", done.clone()));
    assert_eq!(a3["envelope"]["ok"], true, "{a3}");
    assert_eq!(a3["envelope"]["data"]["messages"], json!([]), "{a3}");
    let b4 = ask_b(line("b4", arm.clone()));
    assert_eq!(b4["envelope"]["ok"], true, "{b4}");
    assert_eq!(b4["envelope"]["data"]["messages"][0]["messageId"], "m1");
    let a4 = ask_a(line("a4", arm.clone()));
    assert_eq!(code(&a4["envelope"]), "msg.watch_busy", "{a4}");
    // N2: after B's completion, A's next arm starts a fresh lease.
    let b5 = ask_b(line("b5", done.clone()));
    assert_eq!(b5["envelope"]["ok"], true, "{b5}");
    let a5 = ask_a(line("a5", arm.clone()));
    assert_eq!(a5["envelope"]["ok"], true, "{a5}");
    // A's process has exited but isn't reaped yet: B takes its kept lease at
    // once all the same.
    drop(ask_a);
    let pid = far_a.id();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match mdkg_session::seam::procs::identity(pid) {
            mdkg_session::seam::procs::Lookup::Found(i) if i.zombie => break,
            mdkg_session::seam::procs::Lookup::Found(_) => {}
            other => panic!("A was reaped or unreadable before the check: {other:?}"),
        }
        assert!(std::time::Instant::now() < until, "A never exited");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let b6 = ask_b(line("b6", arm));
    assert_eq!(b6["envelope"]["ok"], true, "{b6}");
    assert!(far_a.wait().expect("far side A").success());
    drop(ask_b);
    assert!(far_b.wait().expect("far side B").success());
}

/// A far side, `serve --stdio` on `hub`: its child and a function asking
/// it one line, its reply.
fn far_side(hub: &Path) -> (std::process::Child, impl FnMut(Value) -> Value) {
    stdio_at(hub, None, &[])
}

fn stdio_at(
    hub: &Path,
    config: Option<&Path>,
    args: &[&str],
) -> (std::process::Child, impl FnMut(Value) -> Value + use<>) {
    let mut command = Command::new(MDKG);
    if let Some(config) = config {
        command.env("XDG_CONFIG_HOME", config);
    }
    stdio_command(&mut command, hub, args)
}

fn stdio_command(
    command: &mut Command,
    hub: &Path,
    args: &[&str],
) -> (std::process::Child, impl FnMut(Value) -> Value + use<>) {
    let mut far = isolated(command)
        .args([
            "--root",
            hub.to_str().expect("a UTF-8 path"),
            "serve",
            "--stdio",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("serve --stdio");
    let mut input = far.stdin.take().expect("stdin");
    let mut output = BufReader::new(far.stdout.take().expect("stdout"));
    let ask = move |line: Value| -> Value {
        writeln!(input, "{line}").expect("a request");
        input.flush().expect("a request");
        let mut reply = String::new();
        output.read_line(&mut reply).expect("a reply");
        serde_json::from_str(&reply).unwrap_or_else(|_| panic!("{reply}"))
    };
    (far, ask)
}

/// The POSIX locks process `pid` holds on the store's files in `clone`,
/// as `/proc/locks` lists them.
#[cfg(target_os = "linux")]
fn store_locks(pid: u32, clone: &Path) -> Vec<String> {
    use std::os::unix::fs::MetadataExt as _;
    let inodes: Vec<String> = ["coord.sqlite", "coord.sqlite-wal", "coord.sqlite-shm"]
        .iter()
        .filter_map(|name| fs::metadata(clone.join(".git/mdkg").join(name)).ok())
        .map(|m| m.ino().to_string())
        .collect();
    fs::read_to_string("/proc/locks")
        .expect("/proc/locks")
        .lines()
        .filter(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            fields.get(4) == Some(&pid.to_string().as_str())
                && fields
                    .get(5)
                    .and_then(|f| f.rsplit(':').next())
                    .is_some_and(|ino| inodes.iter().any(|i| i == ino))
        })
        .map(str::to_owned)
        .collect()
}

/// A far side keeps no store connection across requests. A held one's shared
/// lock on the store is dropped by the next read-only request's strict header
/// read, a plain open and close of the file, after which a writer can close
/// the store last and delete the side files under it, losing the far side's
/// next write. Between requests the far side holds no lock on the store's
/// files at all, and with another process closing the store last, and a
/// second far side holding it with new side files and writing, every write is
/// kept. (With this machine's SQLite the held `-shm` lock kept the side
/// files, so the loss itself didn't reproduce; the dropped lock did.)
#[test]
fn a_far_side_s_write_after_a_read_only_request_is_kept() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let send = |text: &str| {
        f.ok(
            &hub,
            "hub-root",
            &[
                "msg",
                "send",
                "--to",
                "standin-worker",
                "--kind",
                "note",
                "--text",
                text,
            ],
        );
    };
    let write = |id: &str, text: &str| {
        json!({"v": 1, "id": id, "graph": graph, "op": "msg.send",
            "body": {"to": "standin-worker", "kind": "note", "text": text}, "actor": "lane-a"})
    };
    send("before the far sides");
    let (mut first, mut ask_first) = far_side(&hub);
    let read = ask_first(json!({"v": 1, "id": "r", "graph": graph, "op": "msg.inbox",
        "body": {"no_mark": true}, "actor": "standin-worker", "read_only": true}));
    assert_eq!(read["exit"], 0, "{read}");
    #[cfg(target_os = "linux")]
    assert_eq!(
        store_locks(first.id(), &hub),
        Vec::<String>::new(),
        "the far side holds nothing on the store between requests"
    );
    send("from the hub, closing last");
    let (mut second, mut ask_second) = far_side(&hub);
    let read = ask_second(
        json!({"v": 1, "id": "r2", "graph": graph, "op": "msg.inbox",
        "body": {"no_mark": true}, "actor": "standin-worker", "read_only": true}),
    );
    assert_eq!(read["exit"], 0, "{read}");
    let wrote = ask_second(write("w2", "through the second far side"));
    assert_eq!(wrote["exit"], 0, "{wrote}");
    let wrote = ask_first(write("w1", "through the first far side"));
    assert_eq!(wrote["exit"], 0, "{wrote}");
    drop(ask_first);
    assert!(first.wait().expect("the first ends").success());
    drop(ask_second);
    assert!(second.wait().expect("the second ends").success());
    let inbox = f.ok(&hub, "standin-worker", &["msg", "inbox", "--all"]);
    for text in [
        "before the far sides",
        "from the hub, closing last",
        "through the second far side",
        "through the first far side",
    ] {
        assert!(inbox.to_string().contains(text), "{text} kept: {inbox}");
    }
}

fn enroll(f: &Fixture, graph: &str, reserve: u64) {
    let hub = f.hub();
    let defs = hub.join(".mdkg/agents");
    fs::create_dir_all(&defs).expect("create agent definitions directory");
    fs::write(defs.join("lane-a.json"), r#"{"schema":"mdkg.agent.v1"}"#)
        .expect("write lane-a agent definition");
    fs::write(defs.join("broken.json"), b"{").expect("write malformed agent definition");
    git(&hub, &["add", ".mdkg/agents"]);
    git(&hub, &["commit", "-qm", "enrolled agent", "--allow-empty"]);
    fs::create_dir_all(f.0.join("mdkg")).expect("create peer configuration directory");
    fs::write(
        f.0.join("mdkg/peers.json"),
        json!({
            "schema":"mdkg.peers.v1", "min_free_bytes":reserve, "peers":{"mac":{
                "graph_id":graph,"root":hub,"actor":"lane-a",
                "verbs":["coordination.status","msg.inbox","msg.wait","msg.ack","msg.send"]
            }}
        })
        .to_string(),
    )
    .expect("write peer enrollment configuration");
}

fn peer_request(graph: &str, op: &str, body: Value) -> Value {
    json!({"v":1,"id":"request","actor":"lane-a","graph":graph,"op":op,"body":body})
}

#[test]
fn stdio_distinguishes_absent_and_symlinked_config_homes() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let home = f.0.join("fresh-home");
    fs::create_dir(&home).expect("create fresh home");
    let ask_once = |xdg: Option<&Path>, args: &[&str]| {
        let mut command = Command::new(MDKG);
        command.env("HOME", &home).env_remove("XDG_CONFIG_HOME");
        if let Some(xdg) = xdg {
            command.env("XDG_CONFIG_HOME", xdg);
        }
        let (mut child, mut ask) = stdio_command(&mut command, &hub, args);
        let reply = ask(peer_request(&graph, "coordination.status", json!({})));
        drop(ask);
        assert_eq!(
            child.wait().expect("stdio exits").success(),
            reply["exit"] == 0
        );
        reply
    };
    let xdg = f.0.join("missing").join("config");
    for config in [None, Some(xdg.as_path())] {
        let unbound = ask_once(config, &[]);
        assert_eq!(unbound["exit"], 0, "{unbound}");
        let refused = ask_once(config, &["--peer", "mac"]);
        assert_eq!(code(&refused["envelope"]), "config.invalid", "{refused}");
        assert!(
            refused["envelope"]["diagnostics"][0]["message"]
                .as_str()
                .expect("a refusal message")
                .contains("no peer map"),
            "{refused}"
        );
    }
    let real_config = f.0.join("real-config");
    let home_config = home.join(".config");
    std::os::unix::fs::symlink(&real_config, &home_config).expect("link the config directory");
    for dangling in [true, false] {
        if !dangling {
            fs::create_dir(&real_config).expect("create the link target");
        }
        for args in [&[][..], &["--peer", "mac"][..]] {
            let refused = ask_once(None, args);
            assert_eq!(code(&refused["envelope"]), "config.unreadable", "{refused}");
        }
    }
}

#[test]
fn peer_status_join_mail_and_disk_recovery() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let near = f.clone("near");
    f.ok(&hub, "lane-a", &["claim", "role:reviewer"]);
    for to in ["lane-a", "role:reviewer"] {
        f.ok(
            &hub,
            "sender",
            &[
                "msg", "send", "--to", to, "--kind", "note", "--text", "waiting",
            ],
        );
    }
    enroll(&f, &graph, u64::MAX);
    let (mut far, mut ask) = stdio_at(&hub, Some(&f.0), &["--peer", "mac"]);
    let call = |op, b| peer_request(&graph, op, b);
    let status = ask(call("coordination.status", json!({})));
    let envelope = &status["envelope"];
    assert_eq!(envelope["ok"], true, "{status}");
    let data = &envelope["data"];
    assert_eq!(data["peer"]["name"], "mac");
    assert_eq!(data["schema_version"], "10");
    assert!(
        data["features"]
            .as_array()
            .unwrap()
            .contains(&json!("peer_v1"))
    );
    assert_eq!(data["mail"].as_array().unwrap().len(), 1, "{status}");
    assert!(
        envelope["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "store.disk_full" && d["severity"] == "warning")
    );
    for op in ["msg.wait", "msg.inbox", "msg.ack"] {
        let refusal = ask(call(op, json!({"mailbox":"role:reviewer"})));
        assert_eq!(code(&refusal["envelope"]), "api.actor_not_allowed");
    }
    for op in ["msg.wait", "msg.inbox"] {
        let body = if op == "msg.wait" {
            json!({"no_mark":true,"timeout":0,"mailbox":null})
        } else {
            json!({"no_mark":true})
        };
        let reply = ask(call(op, body));
        assert_eq!(
            reply["envelope"]["data"]["mailboxes"],
            json!(["lane-a"]),
            "{reply}"
        );
    }
    let send = call(
        "msg.send",
        json!({"to":"sender","kind":"note","text":"durable","id":"space-retry"}),
    );
    for req in [
        send.clone(),
        call("msg.wait", json!({"watch":"w","timeout":0,"no_mark":true})),
        call("msg.inbox", json!({"no_mark":true,"lease_requests":true})),
    ] {
        let reply = ask(req);
        assert_eq!(reply["exit"], 69, "{reply}");
        assert_eq!(code(&reply["envelope"]), "store.disk_full");
    }
    drop(ask);
    assert!(far.wait().unwrap().success());
    let prefix = [
        "machine",
        "join",
        &graph,
        "--machine",
        "client",
        "--host",
        "hub",
        "--host-root",
        hub.to_str().unwrap(),
    ];
    let join = |rest: &[&str]| {
        f.run(
            &near,
            "lane-a",
            &[prefix.as_slice(), rest].concat(),
            &[("XDG_CONFIG_HOME", f.0.display().to_string())],
        )
    };
    let (late, _) = join(&["--transport", MDKG, "--peer", "mac"]);
    assert_eq!(code(&late), "usage.invalid_arguments", "{late}");
    let (unbound, _) = join(&["--transport", MDKG]);
    assert_eq!(code(&unbound), "api.actor_not_allowed", "{unbound}");
    assert!(!near.join(".git/mdkg/config.local.json").exists());
    let (joined, _) = join(&["--peer", "mac", "--transport", MDKG]);
    assert_eq!(joined["data"]["peer"]["actor"], "lane-a", "{joined}");
    assert_eq!(joined["data"]["hub_schema_version"], "10");
    enroll(&f, &graph, 0);
    let (mut far, mut ask) = stdio_at(&hub, Some(&f.0), &["--peer", "mac"]);
    for _ in 0..2 {
        let r = ask(send.clone());
        assert_eq!(r["exit"], 0, "{r}");
    }
    drop(ask);
    assert!(far.wait().unwrap().success());
    f.ok(&hub, "lane-a", &["verify"]);
}

#[test]
fn peer_stdio_rejects_a_nested_ref_before_reading_requests() {
    let (f, _) = Fixture::new();
    let hub = f.hub();
    let sub = hub.join("sub");
    let nested = uuid::Uuid::now_v7().to_string();
    let mut config: Value =
        serde_json::from_slice(&fs::read(hub.join(".mdkg/config.json")).unwrap()).unwrap();
    config["graph_id"] = nested.clone().into();
    fs::create_dir_all(sub.join(".mdkg")).unwrap();
    fs::write(sub.join(".mdkg/config.json"), config.to_string()).unwrap();
    git(&hub, &["add", "sub"]);
    git(&hub, &["commit", "-qm", "nested graph"]);
    git(&hub, &["branch", "mdkg-graph"]);
    git(&hub, &["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
    git(
        &hub,
        &[
            "config",
            &format!("mdkg.graph.{nested}.ref"),
            "refs/heads/mdkg-graph",
        ],
    );
    git(
        &hub,
        &["config", &format!("mdkg.graph.{nested}.root"), "sub"],
    );
    for args in [&[][..], &["--peer", "mac"][..]] {
        let (mut child, mut ask) = stdio_at(&sub, Some(&f.0), args);
        let refused = ask(peer_request(&nested, "coordination.status", json!({})));
        assert_eq!(code(&refused["envelope"]), "api.unsupported", "{refused}");
        assert!(refused.to_string().contains("nested graph"));
        assert_eq!(child.wait().unwrap().code(), Some(1));
    }
}

#[test]
fn peer_identity_is_committed_and_sibling_store_is_protected() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    enroll(&f, &graph, 0);
    let other = "0192f3a0-0000-7000-8000-00000000a002";
    let config = hub.join(".mdkg/config.json");
    let mut v: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    v["graph_id"] = other.into();
    fs::write(&config, v.to_string()).unwrap();
    let refused = |root: &Path, extra: &[&str], want: &str| {
        let (mut far, mut ask) = stdio_at(root, Some(&f.0), extra);
        let r = ask(peer_request(other, "coordination.status", json!({})));
        assert_eq!(code(&r["envelope"]), want, "{r}");
        assert_eq!(far.wait().unwrap().code(), Some(1));
    };
    for extra in [&[][..], &["--peer", "mac"]] {
        refused(&hub, extra, "graph.identity_mismatch");
    }
    git(&hub, &["restore", ".mdkg/config.json"]);
    let sibling = hub.join("sibling");
    fs::create_dir_all(sibling.join(".mdkg")).unwrap();
    fs::write(sibling.join(".mdkg/config.json"), v.to_string()).unwrap();
    git(&hub, &["add", "sibling"]);
    git(&hub, &["commit", "-qm", "sibling"]);
    refused(&sibling, &[], "api.actor_not_allowed");
}

#[test]
fn peer_reconnection_wakes_and_retires_the_displaced_stdio_arm() {
    check_peer_reconnection(false);
}

#[test]
fn peer_reconnection_completes_kept_and_active_watches() {
    check_peer_reconnection(true);
}

fn check_peer_reconnection(complete: bool) {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    enroll(&f, &graph, 0);
    f.ok(&hub, "lane-a", &["msg", "inbox"]);
    let owner = "0192f3a0-0000-7000-8000-00000000a001";
    let other_owner = "0192f3a0-0000-7000-8000-00000000a002";
    let line = |owner: &str, timeout: u64| {
        let mut r = peer_request(
            &graph,
            "msg.wait",
            json!({"watch":"loop","timeout":timeout,"no_mark":true}),
        );
        r["watch_owner"] = owner.into();
        r
    };
    let done = |owner| {
        let mut r = line(owner, 0);
        r["body"]["done"] = true.into();
        r
    };
    let (mut old, mut ask_old) = stdio_at(&hub, Some(&f.0), &["--peer", "mac"]);
    let (mut new, mut ask_new) = stdio_at(&hub, Some(&f.0), &["--peer", "mac"]);
    assert_ne!(old.id(), new.id());
    if complete {
        let kept = ask_old(line(owner, 0));
        assert_eq!(code(&kept["envelope"]), "msg.wait_timeout", "{kept}");
        let busy = ask_new(done(other_owner));
        assert_eq!(code(&busy["envelope"]), "msg.watch_busy", "{busy}");
        let completed = ask_new(done(owner));
        assert_eq!(completed["exit"], 0, "{completed}");
    }
    let first = line(owner, 120);
    let waiting = std::thread::spawn(move || {
        let reply = ask_old(first);
        (reply, ask_old)
    });
    let db = rusqlite::Connection::open_with_flags(
        store(&hub),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open the watch store");
    let start = std::time::Instant::now();
    while !db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM watch_leases WHERE name='loop' AND arm NOT LIKE 'done:%')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
    {
        assert!(start.elapsed().as_secs() < 15, "first arm did not start");
        std::thread::yield_now();
    }
    let busy = ask_new(if complete {
        done(other_owner)
    } else {
        line(other_owner, 0)
    });
    assert_eq!(code(&busy["envelope"]), "msg.watch_busy", "{busy}");
    let sent = ask_new(peer_request(
        &graph,
        "msg.send",
        json!({"to":"someone","kind":"note","text":"concurrent"}),
    ));
    assert_eq!(sent["exit"], 0, "{sent}");
    if complete {
        let completed = ask_new(done(owner));
        assert_eq!(completed["exit"], 0, "{completed}");
    } else {
        let replacement = ask_new(line(owner, 0));
        assert_eq!(
            code(&replacement["envelope"]),
            "msg.wait_timeout",
            "{replacement}"
        );
    }
    let (reply, still_open) = waiting.join().expect("receive the displaced arm's reply");
    assert_eq!(code(&reply["envelope"]), "msg.watch_fenced", "{reply}");
    assert!(start.elapsed().as_secs() < 30);
    assert_eq!(old.wait().expect("displaced stdio exits").code(), Some(1));
    drop(still_open);
    drop(ask_new);
    assert!(new.wait().expect("replacement stdio exits").success());
    assert!(
        db.query_row(
            "SELECT arm LIKE 'done:%' FROM watch_leases WHERE name='loop'",
            [],
            |r| r.get::<_, bool>(0)
        )
        .expect("read the completed watch")
    );
}

#[test]
fn join_requires_the_hubs_peer_actor_features_and_store_schema() {
    let (f, graph) = Fixture::new();
    let near = f.clone("client");
    let response = f.0.join("response.json");
    let script = r#"IFS= read -r line
test "$5" = "--peer" && test "$6" = "mac" || exit 1
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
sed "s/REQUEST_ID/$id/" "$0""#;
    let reply = |data: &Value| {
        writeln!(fs::File::create(&response).unwrap(),"{}",json!({"id":"REQUEST_ID","v":1,"exit":0,"envelope":{"schema":"mdkg.status.v1","ok":true,"data":data,"diagnostics":[]}})).unwrap();
        f.run(
            &near,
            "lane-a",
            &[
                "machine",
                "join",
                &graph,
                "--machine",
                "client",
                "--host",
                "hub",
                "--host-root",
                "/hub",
                "--peer",
                "mac",
                "--transport",
                "sh",
                "-c",
                script,
                response.to_str().unwrap(),
            ],
            &[],
        )
    };
    let status = json!({"schema_version":"10","features":["peer_v1","watch_lease_v1","disk_full_v1"],"build_commit":"unknown","peer":{"name":"mac","actor":"lane-a","graph_id":graph,"mailbox":"lane-a","verbs":["coordination.status"]}});
    for (path, bad) in [
        ("/peer", Value::Null),
        ("/peer/name", json!("other")),
        ("/peer/actor", json!("other")),
        ("/peer/graph_id", json!("other")),
        ("/schema_version", json!("11")),
        ("/features", json!(["peer_v1"])),
    ] {
        let mut data = status.clone();
        *data.pointer_mut(path).unwrap() = bad;
        let (out, _) = reply(&data);
        assert_eq!(code(&out), "remote.version", "{path}: {out}");
        assert!(!near.join(".git/mdkg/config.local.json").exists());
    }
    let (ok, exit) = reply(&status);
    assert_eq!(exit, 0, "{ok}");
    assert_eq!(ok["data"]["peer"], status["peer"]);
    assert_eq!(ok["data"]["hub_features"], status["features"]);
    let saved: Value =
        serde_json::from_slice(&fs::read(near.join(".git/mdkg/config.local.json")).unwrap())
            .unwrap();
    assert_eq!(saved["reach"][&graph]["peer"], "mac");
}

#[test]
fn a_fenced_msg_ack_keeps_the_stdio_session_and_watch_lease_alive() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    enroll(&f, &graph, 0);
    f.ok(
        &hub,
        "someone",
        &[
            "msg", "send", "--to", "lane-a", "--kind", "note", "--text", "first",
        ],
    );
    let owner = "0192f3a0-0000-7000-8000-00000000a001";
    let other_owner = "0192f3a0-0000-7000-8000-00000000a002";
    let wait_req = |owner: &str, body: Value| {
        let mut r = peer_request(&graph, "msg.wait", body);
        r["watch_owner"] = owner.into();
        r
    };
    let (mut far, mut ask) = stdio_at(&hub, Some(&f.0), &["--peer", "mac"]);
    let first = ask(wait_req(owner, json!({"watch":"loop","timeout":0})));
    assert_eq!(first["exit"], 0, "{first}");
    let stale_attempt = first["envelope"]["data"]["attempt"]
        .as_str()
        .expect("first attempt token")
        .to_owned();
    let cursor = first["envelope"]["data"]["cursor"]
        .as_u64()
        .expect("first cursor");

    // Deliver a second message under a fresh attempt token so `stale_attempt`
    // did not deliver `msg2` and triggers `msg.watch_fenced` on `msg.ack`.
    f.ok(
        &hub,
        "someone",
        &[
            "msg", "send", "--to", "lane-a", "--kind", "note", "--text", "second",
        ],
    );
    let second = ask(wait_req(
        owner,
        json!({"watch":"loop","timeout":0,"after":cursor}),
    ));
    assert_eq!(second["exit"], 0, "{second}");
    let msg_id = second["envelope"]["data"]["messages"][0]["messageId"]
        .as_str()
        .expect("second message id")
        .to_owned();
    let current_attempt = second["envelope"]["data"]["attempt"]
        .as_str()
        .expect("second attempt token")
        .to_owned();
    assert_ne!(stale_attempt, current_attempt);

    // Acknowledging `msg2` with `stale_attempt` fails with msg.watch_fenced,
    // but must keep the stdio session and its kept watch lease alive.
    let fenced_ack = ask(peer_request(
        &graph,
        "msg.ack",
        json!({"ids":[msg_id],"attempt":stale_attempt}),
    ));
    assert_eq!(
        code(&fenced_ack["envelope"]),
        "msg.watch_fenced",
        "{fenced_ack}"
    );
    let status = ask(peer_request(&graph, "coordination.status", json!({})));
    assert_eq!(status["exit"], 0, "{status}");

    let (mut rival, mut ask_rival) = stdio_at(&hub, Some(&f.0), &["--peer", "mac"]);
    let busy = ask_rival(wait_req(other_owner, json!({"watch":"loop","timeout":0})));
    assert_eq!(code(&busy["envelope"]), "msg.watch_busy", "{busy}");
    drop(ask_rival);
    assert!(rival.wait().expect("rival exits").success());

    let ok_ack = ask(peer_request(
        &graph,
        "msg.ack",
        json!({"ids":[msg_id],"attempt":current_attempt}),
    ));
    assert_eq!(ok_ack["exit"], 0, "{ok_ack}");
    let done = ask(wait_req(
        owner,
        json!({"watch":"loop","done":true,"timeout":0}),
    ));
    assert_eq!(done["exit"], 0, "{done}");
    drop(ask);
    assert!(far.wait().expect("stdio session exits cleanly").success());
}

/// `serve --stdio` and its replies: the child, its stdin, and a channel of
/// its reply lines, read on a thread of their own.
fn stdio_piped(
    hub: &Path,
) -> (
    std::process::Child,
    std::process::ChildStdin,
    std::sync::mpsc::Receiver<Value>,
) {
    let mut far = isolated(&mut Command::new(MDKG))
        .args([
            "--root",
            hub.to_str().expect("a UTF-8 path"),
            "serve",
            "--stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("serve --stdio");
    let input = far.stdin.take().expect("stdin");
    let output = BufReader::new(far.stdout.take().expect("stdout"));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for reply in output.lines().map_while(Result::ok) {
            if tx
                .send(serde_json::from_str(&reply).expect("a reply"))
                .is_err()
            {
                break;
            }
        }
    });
    (far, input, rx)
}

/// The longest request line `serve --stdio` reads: the reach protocol's.
const MAX_LINE: usize = 256 << 20;

/// A process's peak resident memory, from `/proc/<pid>/status`, in bytes.
#[cfg(target_os = "linux")]
fn peak_rss(pid: u32) -> usize {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).expect("its status");
    let kb: usize = status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("VmHWM");
    kb * 1024
}

/// Writes `n` bytes of `a` to `input`, a mebibyte at a time.
#[cfg(target_os = "linux")]
fn flood(input: &mut impl std::io::Write, n: usize) {
    let chunk = vec![b'a'; 1 << 20];
    let mut left = n;
    while left > 0 {
        let k = left.min(chunk.len());
        input.write_all(&chunk[..k]).expect("the flood");
        left -= k;
    }
}

fn reply(replies: &std::sync::mpsc::Receiver<Value>) -> Value {
    replies
        .recv_timeout(std::time::Duration::from_secs(120))
        .expect("a reply")
}

/// A request line over the limit is answered `api.too_large`, with no id
/// as it's never parsed, in its turn; the next is served. One that never
/// ends is skipped as it comes, not held: serve's memory stays within one
/// line's worth however long it runs, and its end gets the same answer.
#[cfg(target_os = "linux")]
#[test]
fn stdio_refuses_a_line_over_the_limit_and_never_holds_more_than_one() {
    let (f, graph) = Fixture::new();
    let (mut far, mut input, replies) = stdio_piped(&f.hub());
    let status = |id: &str| json!({"v": 1, "id": id, "graph": graph, "op": "coordination.status", "body": {}, "actor": "lane-a"});
    writeln!(input, "{}", status("first")).unwrap();
    assert_eq!(reply(&replies)["id"], "first");
    let baseline = peak_rss(far.id());

    flood(&mut input, MAX_LINE + 1);
    input.write_all(b"\n").unwrap();
    writeln!(input, "{}", status("after")).unwrap();
    input.flush().unwrap();
    let refused = reply(&replies);
    assert_eq!(
        (
            refused["v"].as_u64(),
            refused["id"].as_str(),
            refused["exit"].as_u64()
        ),
        (Some(1), Some(""), Some(1)),
        "{refused}"
    );
    assert_eq!(refused["envelope"]["schema"], "mdkg.serve.v1", "{refused}");
    assert_eq!(code(&refused["envelope"]), "api.too_large", "{refused}");
    let after = reply(&replies);
    assert_eq!(
        (after["id"].as_str(), after["exit"].as_u64()),
        (Some("after"), Some(0)),
        "{after}"
    );

    // A line that doesn't end, twice the limit and more.
    flood(&mut input, 2 * MAX_LINE);
    input.flush().unwrap();
    let peak = peak_rss(far.id());
    assert!(
        peak < baseline + MAX_LINE + (64 << 20),
        "serve held {} MiB over its {} MiB at the start",
        (peak - baseline) >> 20,
        baseline >> 20
    );
    drop(input);
    let refused = reply(&replies);
    assert_eq!(code(&refused["envelope"]), "api.too_large", "{refused}");
    assert_eq!(refused["id"], "");
    assert!(far.wait().expect("serve").success());
}

/// Whether the far side `pid` holds the watch `name`'s live lease for an
/// arm that still waits: neither kept between arms nor done, nor lapsed (a
/// cancelled arm's ends now).
fn waits_on_watch(hub: &Path, pid: u32, name: &str) -> bool {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_millis();
    let now_ms = i64::try_from(now_ms).expect("a store time");
    rusqlite::Connection::open_with_flags(store(hub), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|db| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM watch_leases WHERE name = ?1 AND holder_pid = ?2
                 AND arm NOT LIKE 'kept:%' AND arm NOT LIKE 'done:%' AND expires_ms > ?3)",
                rusqlite::params![name, pid, now_ms],
                |r| r.get::<_, bool>(0),
            )
        })
        .unwrap_or(false)
}

/// A named long poll whose request is the longest legal line fills the
/// whole in-flight budget while it runs, and the line behind it, unread,
/// keeps the reader waiting for room, where it can't see its input end.
/// Once the wait is armed (this process holds its watch's lease), the near
/// side's going still ends it `api.draining` long before its timeout, its
/// lease is free at once, and the line held behind it is answered.
#[test]
fn stdio_cancels_a_long_poll_of_the_longest_line_when_its_peer_goes() {
    let (f, graph) = Fixture::new();
    let hub = f.hub();
    let (mut far, mut input, replies) = stdio_piped(&hub);
    let mut line = json!({"v": 1, "id": "w", "graph": graph, "op": "msg.wait",
        "body": {"watch": "loop", "timeout": 60}, "actor": "lane-a"})
    .to_string()
    .into_bytes();
    line.resize(MAX_LINE, b' ');
    line.push(b'\n');
    input.write_all(&line).unwrap();
    drop(line);
    let status = json!({"v": 1, "id": "after", "graph": graph,
        "op": "coordination.status", "body": {}, "actor": "lane-a"});
    writeln!(input, "{status}").unwrap();
    input.flush().unwrap();
    // Armed: the liveness deadline is the timeout's, never the assertion.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(50);
    while !waits_on_watch(&hub, far.id(), "loop") {
        assert!(std::time::Instant::now() < until, "the wait never armed");
        if let Ok(early) = replies.try_recv() {
            panic!("answered before its peer went: {early}");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let gone = std::time::Instant::now();
    drop(input);
    let ended = replies
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the wait answers when its peer goes");
    assert_eq!(ended["id"], "w", "{ended}");
    assert_eq!(code(&ended["envelope"]), "api.draining", "{ended}");
    assert!(
        gone.elapsed() < std::time::Duration::from_secs(30),
        "{:?}",
        gone.elapsed()
    );
    assert!(!waits_on_watch(&hub, far.id(), "loop"), "its lease is live");
    let after = reply(&replies);
    assert_eq!(
        (after["id"].as_str(), after["exit"].as_u64()),
        (Some("after"), Some(0)),
        "{after}"
    );
    // Another far side takes the watch at once.
    let (mut other, mut ask) = far_side(&hub);
    let taken = ask(json!({"v": 1, "id": "b", "graph": graph, "op": "msg.wait",
        "body": {"watch": "loop", "timeout": 0}, "actor": "lane-a"}));
    assert_eq!(code(&taken["envelope"]), "msg.wait_timeout", "{taken}");
    assert!(far.wait().expect("serve").success());
    drop(ask);
    assert!(other.wait().expect("the other far side").success());
}

/// The syscalls `write` and `writev`, and `futex`, by number.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const SYSCALLS: ([u64; 2], u64) = ([1, 20], 202);
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const SYSCALLS: ([u64; 2], u64) = ([64, 66], 98);

/// Each thread of process `pid`: its name, and the syscall it's blocked
/// in with that call's first argument (none while it runs), from
/// `/proc/<pid>/task`. A thread gone meanwhile is left out.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn threads_blocked(pid: u32) -> Vec<(String, Option<(u64, u64)>)> {
    let mut threads = Vec::new();
    for task in fs::read_dir(format!("/proc/{pid}/task")).expect("its threads") {
        let dir = task.expect("a thread").path();
        let read = |name: &str| match fs::read_to_string(dir.join(name)) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("{}: {e}", dir.join(name).display()),
        };
        let (Some(name), Some(call)) = (read("comm"), read("syscall")) else {
            continue;
        };
        let mut fields = call.split_whitespace();
        let number = fields.next().and_then(|n| n.parse::<u64>().ok());
        let first = fields
            .next()
            .and_then(|a| u64::from_str_radix(a.trim_start_matches("0x"), 16).ok());
        threads.push((name.trim().to_owned(), number.zip(first)));
    }
    threads
}

/// Whether `serve --stdio` (process `pid`) is stalled for good on a peer
/// that never reads: a thread (the dispatcher) blocked writing to stdout,
/// which a pipe does only when it's full, and then its stdin reader
/// (`serve-stdin`) parked on its budget's condition variable. While
/// stdout isn't read nothing releases the budget, so it reads no more.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn stalled_on_stdout(pid: u32) -> bool {
    let (writes, futex) = SYSCALLS;
    let writing = threads_blocked(pid)
        .iter()
        .any(|(_, call)| call.is_some_and(|(n, fd)| writes.contains(&n) && fd == 1));
    // The reader is looked at after the dispatcher was seen blocked.
    writing
        && threads_blocked(pid)
            .iter()
            .any(|(name, call)| name == "serve-stdin" && call.is_some_and(|(n, _)| n == futex))
}

/// A peer that sends without reading its answers stalls on its own
/// writes: serve, its stdout full, reads no more than the frames it may
/// hold, so its memory stays bounded however much the peer has to send.
/// The peak is read only once serve is seen stalled for good: its stdout
/// full with its dispatcher blocked writing to it, its reader parked for
/// room, and then its stdin filled, the peer's writes refused. The fixture fails if serve
/// never stalls before it takes the whole flood.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn stdio_holds_a_bounded_backlog_for_a_peer_that_never_reads() {
    let (f, graph) = Fixture::new();
    let mut far = isolated(&mut Command::new(MDKG))
        .args([
            "--root",
            f.hub().to_str().expect("a UTF-8 path"),
            "serve",
            "--stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("serve --stdio");
    let mut input = far.stdin.take().expect("stdin");
    let mut output = BufReader::new(far.stdout.take().expect("stdout"));
    let status = json!({"v": 1, "id": "first", "graph": graph, "op": "coordination.status", "body": {}, "actor": "lane-a"});
    writeln!(input, "{status}").unwrap();
    let mut first = String::new();
    output.read_line(&mut first).unwrap();
    let baseline = peak_rss(far.id());
    // From here stdout is never read, and the peer's writes don't block:
    // one refused says serve's stdin is full.
    rustix::io::ioctl_fionbio(&input, true).expect("non-blocking writes");
    let frame = 256 << 10;
    let total = 512 << 20;
    let mut line = json!({"v": 1, "id": "n", "graph": graph, "op": "coordination.status",
        "body": {}, "actor": "lane-a"})
    .to_string()
    .into_bytes();
    line.resize(frame - 1, b' ');
    line.push(b'\n');
    let (mut sent, mut at) = (0_usize, 0);
    let full = |input: &mut std::process::ChildStdin, at: usize| match input.write(&line[at..]) {
        Ok(n) => Some(n),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(e) => panic!("the flood: {e}"),
    };
    // Until serve stalls: a liveness deadline, never the assertion.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        assert!(sent < total, "serve took all {} MiB unanswered", sent >> 20);
        if let Some(n) = full(&mut input, at) {
            sent += n;
            at = (at + n) % line.len();
            continue;
        }
        if stalled_on_stdout(far.id()) {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "serve never stalled on its stdout: {} MiB sent, {:?}",
            sent >> 20,
            threads_blocked(far.id())
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // The reader may have read once more before it parked: fill its stdin
    // again, which it now never reads, so the peer's writes stay refused.
    while let Some(n) = full(&mut input, at) {
        sent += n;
        at = (at + n) % line.len();
        assert!(sent < total, "serve took all {} MiB unanswered", sent >> 20);
    }
    assert!(
        stalled_on_stdout(far.id()),
        "{:?}",
        threads_blocked(far.id())
    );
    assert_eq!(full(&mut input, at), None, "serve read on after it stalled");
    let unread = rustix::io::ioctl_fionread(output.get_ref()).expect("stdout's backlog");
    assert!(unread > 0, "serve's stdout is empty");
    let peak = peak_rss(far.id());
    assert!(
        peak < baseline + (96 << 20),
        "serve held {} MiB over its {} MiB with {} MiB sent",
        (peak - baseline) >> 20,
        baseline >> 20,
        sent >> 20
    );
    far.kill().ok();
    far.wait().ok();
}
