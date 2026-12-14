//! `mdkg serve` (serve-local) as a process: the lock and a restart after
//! SIGKILL (SC3), the stop (R5's exit), the local socket's modes (R9), a
//! failed start that binds nothing (R4), and `serve status` across start
//! and stop.
//!
//! Each test has its own repository, home and state folders, so nothing
//! reaches the operator's. serve-local needs no store setup: it opens no
//! store, and asks for no lease mode.

#![cfg(unix)]

#[path = "serve/abandon.rs"]
mod abandon;
mod common;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mdkg_wire::client_conn::ClientConnection;
use mdkg_wire::sign::Outgoing;
use serde_json::{Value, json};

fn isolated<'a>(cmd: &'a mut Command, home: &Path) -> &'a mut Command {
    common::without_launcher_env(cmd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("TMPDIR", home)
        .env_remove("XDG_RUNTIME_DIR")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
}

fn copy_tree(src: &Path, dest: &Path) {
    for entry in std::fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("entry");
        let target = dest.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            std::fs::create_dir_all(&target).expect("mkdir");
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

struct Fixture {
    dir: common::temp::Root,
    repo: PathBuf,
    home: PathBuf,
    /// The `--root` every command gets: the repository, or a linked
    /// worktree of it.
    root: PathBuf,
}

impl Fixture {
    /// A committed format 0.7 repository whose store is served.
    fn new() -> Self {
        // Short, so the socket path fits: macOS's temp folder is long.
        let dir = common::temp::short("mdkg-srvt");
        let dir = dir.canonical();
        let (repo, home) = (dir.join("repo"), dir.join("home"));
        std::fs::create_dir_all(&repo).expect("repo");
        std::fs::create_dir_all(&home).expect("home");
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/base"),
            &repo,
        );
        let path = repo.join(".mdkg/config.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("config")).expect("json");
        config["schema_version"] = 3.into();
        config["format_version"] = "0.7".into();
        config["graph_id"] = mdkg_format::Uuid7::now().to_string().into();
        config["workspaces"] = json!({"root": {"path": ".", "enabled": true, "mdkg_dir": ".mdkg"}});
        std::fs::write(&path, config.to_string()).expect("write config");
        let f = Self::bare(dir, repo, home);
        common::test_git::init(&f.repo, "main");
        for args in [&["add", "."][..], &["commit", "-q", "-m", "init"]] {
            let out = isolated(
                Command::new("git").arg("-C").arg(&f.repo).args(args),
                &f.home,
            )
            .output()
            .expect("git");
            assert!(out.status.success(), "git {args:?}");
        }
        f
    }

    fn bare(dir: common::temp::Root, repo: PathBuf, home: PathBuf) -> Self {
        let root = repo.clone();
        Self {
            dir,
            repo,
            home,
            root,
        }
    }

    /// A repository in graph-ref mode: the graph is committed on
    /// `refs/heads/mdkg-graph`, and the checkout has no `.mdkg`.
    fn ref_mode() -> Self {
        let dir = common::temp::short("mdkg-srvr");
        let dir = dir.canonical();
        let (repo, home) = (dir.join("repo"), dir.join("home"));
        std::fs::create_dir_all(&repo).expect("repo");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::write(repo.join("a.txt"), "a\n").expect("file");
        let f = Self::bare(dir, repo, home);
        common::test_git::init(&f.repo, "main");
        for args in [
            &["add", "."][..],
            &["commit", "-q", "-m", "init"],
            &["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"],
            // Graph commits read git's config for their identity.
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.invalid"],
        ] {
            f.git(args);
        }
        let out = f
            .mdkg()
            .arg("init")
            .stdin(Stdio::null())
            .output()
            .expect("init");
        assert!(
            out.status.success(),
            "init: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!f.repo.join(".mdkg").exists(), "ref mode writes no .mdkg");
        f
    }

    fn git(&self, args: &[&str]) -> String {
        let out = isolated(
            Command::new("git").arg("-C").arg(&self.repo).args(args),
            &self.home,
        )
        .output()
        .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn common(&self) -> PathBuf {
        self.repo.join(".git")
    }

    fn mdkg(&self) -> Command {
        self.mdkg_as("serve-test")
    }

    /// The CLI, as `actor`.
    fn mdkg_as(&self, actor: &str) -> Command {
        self.program_as(Path::new(env!("CARGO_BIN_EXE_mdkg")), actor)
    }

    /// `program` (mdkg, or a copy of it), as `actor`.
    fn program_as(&self, program: &Path, actor: &str) -> Command {
        let mut cmd = Command::new(program);
        isolated(&mut cmd, &self.home)
            .arg("--root")
            .arg(&self.root)
            .args(["--as", actor]);
        cmd
    }

    /// Runs a command to its end: its exit code and envelope.
    fn run(&self, args: &[&str]) -> (i32, Value) {
        let out = self.mdkg().args(args).arg("--json").output().expect("mdkg");
        let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
            panic!(
                "{args:?}: not JSON: {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), v)
    }

    /// Starts `serve` and reads its start envelope.
    fn serve(&self, extra: &[&str]) -> Serving {
        self.serve_from(Path::new(env!("CARGO_BIN_EXE_mdkg")), extra)
    }

    /// Starts `serve` from `program`.
    fn serve_from(&self, program: &Path, extra: &[&str]) -> Serving {
        self.serve_with(program, extra, &[])
    }

    /// Starts `serve` from `program`, with `env` set on top.
    fn serve_with(&self, program: &Path, extra: &[&str], env: &[(&str, &str)]) -> Serving {
        // serve's JSON log lines go to a file, never an unread pipe that a
        // long run could fill.
        let log = self
            .dir
            .join(format!("serve-{}.log", uuid::Uuid::now_v7().simple()));
        let stderr = std::fs::File::create(&log).expect("log file");
        let mut command = self.program_as(program, "serve-test");
        for (k, v) in env {
            command.env(k, v);
        }
        let mut child = command
            // From the fixture, as a person starts it: the CLI calls it
            // runs check turns in its working folder too.
            .current_dir(&self.repo)
            .args(["serve", "--json"])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("serve");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut text = String::new();
        loop {
            let mut line = String::new();
            let n = stdout.read_line(&mut line).expect("read");
            text.push_str(&line);
            if n == 0 || line == "}\n" {
                break;
            }
        }
        let envelope: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
            let err = std::fs::read_to_string(&log).unwrap_or_default();
            panic!("serve's envelope isn't JSON: {text}\n{err}")
        });
        Serving {
            child,
            envelope,
            log,
            _stdout: stdout,
        }
    }

    fn status(&self) -> Value {
        let (code, v) = self.run(&["serve", "status"]);
        assert_eq!(code, 0, "{v}");
        v
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.dir.cleanup();
    }
}

struct Serving {
    child: Child,
    envelope: Value,
    /// serve's JSON log lines.
    log: PathBuf,
    _stdout: BufReader<std::process::ChildStdout>,
}

impl Serving {
    fn data(&self) -> &Value {
        &self.envelope["data"]
    }

    fn socket(&self) -> PathBuf {
        PathBuf::from(self.data()["socket"].as_str().expect("socket"))
    }

    fn signal(&self, sig: &str) {
        let out = Command::new("kill")
            .args([sig, &self.child.id().to_string()])
            .output()
            .expect("kill");
        assert!(out.status.success(), "kill {sig}");
    }

    /// The exit code, waiting at most `limit`.
    fn wait(mut self, limit: Duration) -> Option<i32> {
        let until = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                return Some(status.code().unwrap_or(-1));
            }
            if Instant::now() >= until {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn kill9(mut self) {
        self.child.kill().expect("SIGKILL");
        self.child.wait().expect("reaped");
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).expect("meta").permissions().mode() & 0o7777
}

fn code(v: &Value) -> &str {
    v["diagnostics"][0]["code"].as_str().unwrap_or_default()
}

/// `GET /` over `io`, unsigned: the public fields.
fn get_root(io: Box<dyn mdkg_wire::codec::Io>) -> Value {
    let mut c = ClientConnection::new(io);
    c.send(&Outgoing::new("GET", "/", None), Duration::from_secs(10))
        .expect("send");
    let head = c.read_head(Duration::from_secs(10)).expect("head");
    assert_eq!(head.status, 200);
    let body = c
        .read_body(&head, 1 << 16, Duration::from_secs(10))
        .expect("body");
    serde_json::from_slice(&body).expect("json")
}

#[test]
fn sc3_a_second_serve_is_refused_and_a_restart_after_sigkill_starts() {
    let f = Fixture::new();
    assert_eq!(f.status()["data"]["state"], "absent");
    let first = f.serve(&[]);
    assert_eq!(first.envelope["ok"], true, "{}", first.envelope);
    let socket = first.socket();

    // R9: the socket is 0600, in a 0700 folder.
    assert_eq!(mode(&socket), 0o600);
    assert_eq!(mode(socket.parent().expect("folder")), 0o700);
    let root = get_root(Box::new(
        std::os::unix::net::UnixStream::connect(&socket).expect("connect"),
    ));
    assert_eq!(root["data"]["serve_id"], first.data()["serve_id"]);

    let status = f.status();
    assert_eq!(status["data"]["state"], "running");
    assert_eq!(
        status["data"]["serve"]["serve_id"],
        first.data()["serve_id"]
    );
    assert_eq!(
        status["data"]["serve"]["pid"],
        json!(first.child.id()),
        "serve.json names the process"
    );

    // A second serve is refused, and binds nothing (R3).
    let (exit, v) = f.run(&["serve"]);
    assert_eq!(exit, 5, "{v}");
    assert_eq!(code(&v), "api.serve_running");
    assert_eq!(
        f.status()["data"]["serve"]["serve_id"],
        first.data()["serve_id"]
    );

    // SIGKILL: the lock goes with the process; serve.json is left, stale,
    // and the next start replaces it and the socket.
    let old_id = first.data()["serve_id"].clone();
    first.kill9();
    assert_eq!(f.status()["data"]["state"], "stale");
    let second = f.serve(&[]);
    assert_eq!(second.envelope["ok"], true, "{}", second.envelope);
    assert_ne!(second.data()["serve_id"], old_id);
    assert_eq!(f.status()["data"]["state"], "running");

    // SIGTERM: a clean stop exits 0 and removes the socket and serve.json.
    second.signal("-TERM");
    assert_eq!(second.wait(Duration::from_secs(30)), Some(0));
    assert!(!socket.exists());
    assert_eq!(f.status()["data"]["state"], "absent");
}

#[test]
fn serve_status_fails_as_serve_status_outside_a_repository() {
    // An early failure answers under the status schema, as its success does.
    let f = Fixture::new();
    let outside = f.dir.join("not-a-repo");
    std::fs::create_dir_all(&outside).expect("dir");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = isolated(&mut cmd, &f.home)
        .arg("--root")
        .arg(&outside)
        .args(["serve", "status", "--json"])
        .output()
        .expect("mdkg");
    assert_ne!(out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(v["schema"], "mdkg.serve.status.v1", "{v}");
    assert_eq!(v["ok"], false);
}

#[test]
fn sigint_drains_as_sigterm_does() {
    let f = Fixture::new();
    let s = f.serve(&[]);
    let socket = s.socket();
    s.signal("-INT");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
    assert!(!socket.exists());
}

#[test]
fn r4_a_failed_start_releases_the_lock_and_binds_nothing() {
    let f = Fixture::new();
    // A settings error: refused before the lock, nothing bound.
    let user = f.home.join(".config/mdkg/config.json");
    std::fs::create_dir_all(user.parent().expect("parent")).expect("dir");
    std::fs::write(
        &user,
        json!({"serve": {"drain_grace_s": 99999}}).to_string(),
    )
    .expect("write");
    let (exit, v) = f.run(&["serve"]);
    assert_ne!(exit, 0, "{v}");
    assert_eq!(code(&v), "config.invalid", "{v}");
    assert!(!f.common().join("mdkg/local.sock").exists());
    assert!(!f.common().join("mdkg/serve.json").exists());
    assert!(!mdkg_serve::state::lock_held(&f.common()).expect("probe"));
    std::fs::remove_file(&user).expect("rm");

    // Then it starts.
    let s = f.serve(&[]);
    assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
}

#[test]
fn loopback_listens_with_a_token_file_and_refuses_other_addresses() {
    let f = Fixture::new();
    let (exit, v) = f.run(&["serve", "--listen", "0.0.0.0:7461"]);
    assert_eq!(exit, 1, "{v}");
    assert_eq!(code(&v), "usage.invalid_arguments");
    assert!(
        !v.to_string().contains("0.0.0.0"),
        "never echoes the address"
    );
    assert!(!f.common().join("mdkg/serve.json").exists());

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    let addr = format!("127.0.0.1:{port}");
    let s = f.serve(&["--listen", &addr]);
    assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
    assert_eq!(s.data()["tcp"], addr.as_str());
    let token_file = PathBuf::from(s.data()["token_file"].as_str().expect("token file"));
    assert!(
        token_file.starts_with(&f.home),
        "under the user's state folder"
    );
    assert_eq!(mode(&token_file), 0o600);
    let token = std::fs::read_to_string(&token_file).expect("token");
    assert!(!s.envelope.to_string().contains(token.trim()));
    let json = std::fs::read_to_string(f.common().join("mdkg/serve.json")).expect("serve.json");
    assert!(json.contains(&addr) && !json.contains(token.trim()));
    // A client attaching later finds the file's path, never the token.
    let (exit, st) = f.run(&["serve", "status"]);
    assert_eq!(exit, 0, "{st}");
    assert_eq!(
        st["data"]["serve"]["token_file"].as_str(),
        token_file.to_str(),
        "{st}"
    );
    let shown = st.to_string();
    assert!(!shown.contains(token.trim()));
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `msg watch --json`'s first `n` lines from the log's start.
fn watch_lines(f: &Fixture, n: usize) -> Vec<String> {
    watch_lines_of(f, &[], n)
}

/// [`watch_lines`] of `msg watch` with `args` too.
fn watch_lines_of(f: &Fixture, args: &[&str], n: usize) -> Vec<String> {
    let mut child = f
        .mdkg()
        .args(["msg", "watch", "--json", "--after", "start"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("watch");
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut lines = Vec::new();
    while lines.len() < n {
        let mut line = String::new();
        if out.read_line(&mut line).expect("read") == 0 {
            break;
        }
        let line = line.trim_end().to_owned();
        if !line.contains("mdkg.stream.heartbeat") {
            lines.push(line);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    lines
}

/// `GET <path>?<query>` as the actor `watcher`: the stream's selection is
/// its query alone, so it is graph-wide, as `msg watch`'s is.
fn events_request(path: &str, query: Option<&str>) -> Outgoing {
    let mut req = Outgoing::new("GET", path, query.map(str::to_owned));
    req.header("Mdkg-Actor", "watcher").expect("actor");
    req
}

/// `GET <path>` on the socket, as an event stream.
fn events(socket: &Path, path: &str, query: Option<&str>) -> mdkg_wire::client_conn::Events {
    let mut c = ClientConnection::new(Box::new(
        std::os::unix::net::UnixStream::connect(socket).expect("connect"),
    ));
    c.send(&events_request(path, query), Duration::from_secs(10))
        .expect("send");
    let head = c.read_head(Duration::from_secs(10)).expect("head");
    if head.status != 200 {
        let body = c.read_body(&head, 1 << 20, Duration::from_secs(10));
        panic!(
            "{}: {:?}",
            head.status,
            body.map(|b| String::from_utf8_lossy(&b).into_owned())
        );
    }
    c.into_events(&head, Duration::from_secs(30))
        .expect("events")
}

#[test]
fn events_are_msg_watch_lines_and_a_drain_ends_them_with_a_last_error() {
    use mdkg_ops::wire::EventStream;
    let f = Fixture::new();
    for text in ["one", "two"] {
        let (exit, v) = f.run(&[
            "msg", "send", "--to", "lane-b", "--kind", "note", "--text", text,
        ]);
        assert_eq!(exit, 0, "{v}");
    }
    let expected = watch_lines(&f, 2);
    assert_eq!(expected.len(), 2);
    let s = f.serve(&[]);
    let socket = s.socket();

    // The same records, the same bytes, and each id its cursor.
    let mut stream = events(&socket, "/v1/events", Some("after=start"));
    let mut got = Vec::new();
    while got.len() < 2 {
        let e = stream.next_event().expect("event").expect("an event");
        got.push(e);
    }
    for (e, line) in got.iter().zip(&expected) {
        assert_eq!(&e.data, line, "the msg watch line itself");
        let v: Value = serde_json::from_str(line).expect("json");
        assert_eq!(e.id, v["cursor"].as_str().expect("cursor"));
    }

    // A bad cursor: msg watch's own refusal envelope, as a response.
    let mut c = ClientConnection::new(Box::new(
        std::os::unix::net::UnixStream::connect(&socket).expect("connect"),
    ));
    c.send(
        &events_request("/v1/events", Some("after=nope")),
        Duration::from_secs(10),
    )
    .expect("send");
    let head = c.read_head(Duration::from_secs(10)).expect("head");
    let body = c
        .read_body(&head, 1 << 20, Duration::from_secs(10))
        .expect("body");
    let v: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(head.status, 400, "{v}");
    assert_eq!(v["schema"], "mdkg.msg.watch.v1");
    assert_eq!(code(&v), "api.bad_cursor");

    // SIGTERM: the open stream gets its last mdkg.stream.error, then
    // serve exits 0.
    s.signal("-TERM");
    let end = loop {
        match stream.next_event() {
            Ok(Some(_)) => continue,
            other => break other,
        }
    };
    match end {
        Err(d) => assert_eq!(d[0].code.as_str(), "api.draining", "{d:?}"),
        other => panic!("not a last error frame: {other:?}"),
    }
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// The served stream selects by its query, never by its reader:
/// `mailbox=lane-c`, asked as `watcher`, gives lane-c's mail, the lines
/// `msg watch --mailbox lane-c` prints, and none of lane-b's, before the
/// stream opens or while it runs.
#[test]
fn a_served_stream_selects_the_querys_mailbox_not_its_actors() {
    use mdkg_ops::wire::EventStream;
    let f = Fixture::new();
    let send = |to: &str, text: &str| {
        let (exit, v) = f.run(&["msg", "send", "--to", to, "--kind", "note", "--text", text]);
        assert_eq!(exit, 0, "{v}");
    };
    for (to, text) in [
        ("lane-b", "for-b-1"),
        ("lane-c", "for-c-1"),
        ("lane-b", "for-b-2"),
        ("lane-c", "for-c-2"),
    ] {
        send(to, text);
    }
    let expected = watch_lines_of(&f, &["--mailbox", "lane-c"], 2);
    assert_eq!(expected.len(), 2);
    for (line, text) in expected.iter().zip(["for-c-1", "for-c-2"]) {
        assert!(line.contains(text) && !line.contains("for-b"), "{line}");
    }
    let s = f.serve(&[]);
    let mut stream = events(
        &s.socket(),
        "/v1/events",
        Some("after=start&mailbox=lane-c"),
    );
    let mut next = || stream.next_event().expect("event").expect("an event");
    for line in &expected {
        assert_eq!(&next().data, line, "the msg watch line itself");
    }
    // Live: lane-b's mail is passed over, lane-c's arrives.
    send("lane-b", "for-b-3");
    send("lane-c", "for-c-3");
    let live = next().data;
    assert!(
        live.contains("for-c-3") && !live.contains("for-b"),
        "{live}"
    );
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// The event stream's notes (here, a doorbell that polls) reach serve's
/// log; the stream's frames are unchanged.
#[test]
fn an_event_streams_diagnostics_reach_serves_log() {
    use mdkg_ops::wire::EventStream;
    let f = Fixture::new();
    let (exit, v) = f.run(&[
        "msg", "send", "--to", "lane-b", "--kind", "note", "--text", "one",
    ]);
    assert_eq!(exit, 0, "{v}");
    let expected = watch_lines(&f, 1);
    let s = f.serve_with(
        Path::new(env!("CARGO_BIN_EXE_mdkg")),
        &[],
        &[("MDKG_WAKE", "poll")],
    );
    let mut stream = events(&s.socket(), "/v1/events", Some("after=start"));
    let e = stream.next_event().expect("event").expect("an event");
    assert_eq!(e.data, expected[0], "the msg watch line itself");
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(&s.log).unwrap_or_default();
        let logged = log.lines().any(|l| {
            serde_json::from_str::<Value>(l)
                .is_ok_and(|v| v["event"] == "serve.events_note" && v["code"] == "msg.wake_polling")
        });
        if logged {
            break;
        }
        assert!(Instant::now() < until, "not in serve's log:\n{log}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A served stream whose open passes over a saved replay state (one in
/// another replay format) logs the note before its first wait, even when
/// its filter selects nothing yet: as `msg watch`'s
/// child did when serve ran it.
#[test]
fn an_idle_served_stream_logs_a_passed_over_replay_state_before_it_waits() {
    let f = Fixture::new();
    for text in ["one", "two", "three"] {
        let (exit, v) = f.run(&[
            "msg", "send", "--to", "lane-b", "--kind", "note", "--text", text,
        ]);
        assert_eq!(exit, 0, "{v}");
    }
    let first: Value = serde_json::from_str(&watch_lines(&f, 1)[0]).expect("a line");
    let after = first["cursor"].as_str().expect("a cursor").to_owned();
    let store = mdkg_coord_sqlite::git::store_path(&f.repo).expect("the store");
    let conn = rusqlite::Connection::open(store).expect("the store");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS event_checkpoints (version TEXT NOT NULL, \
         seq INTEGER NOT NULL, hash TEXT NOT NULL, replay TEXT NOT NULL, \
         PRIMARY KEY (version, seq)) WITHOUT ROWID; \
         DELETE FROM event_checkpoints; \
         INSERT INTO event_checkpoints VALUES ('format-1', 1, 'sha256:0', '{}');",
    )
    .expect("a foreign replay state");
    drop(conn);
    let s = f.serve(&[]);
    let _stream = events(
        &s.socket(),
        "/v1/events",
        Some(&format!("after={after}&types=mdkg.message.acked")),
    );
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let log = std::fs::read_to_string(&s.log).unwrap_or_default();
        let note = log.lines().find_map(|l| {
            serde_json::from_str::<Value>(l).ok().filter(|v| {
                v["event"] == "serve.events_note" && v["code"] == "msg.replay_passed_over"
            })
        });
        if let Some(note) = note {
            let message = note["message"].as_str().unwrap_or_default();
            assert!(message.contains("replay format 1"), "{note}");
            break;
        }
        assert!(
            Instant::now() < until,
            "no passed-over note in serve's log before any event:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One request on the socket: its status and JSON body.
fn ask(
    socket: &Path,
    method: &str,
    path: &str,
    actor: Option<&str>,
    body: Option<&Value>,
) -> (u16, Value) {
    ask_with(socket, method, path, actor, body, &[])
}

/// [`ask`] with `headers` added to the request.
fn ask_with(
    socket: &Path,
    method: &str,
    path: &str,
    actor: Option<&str>,
    body: Option<&Value>,
    headers: &[(&str, &str)],
) -> (u16, Value) {
    let io = std::os::unix::net::UnixStream::connect(socket).expect("connect");
    let mut c = ClientConnection::new(Box::new(io));
    let (path, query) = match path.split_once('?') {
        Some((p, q)) => (p, Some(q.to_owned())),
        None => (path, None),
    };
    let mut req = Outgoing::new(method, path, query);
    if let Some(actor) = actor {
        req.header("Mdkg-Actor", actor).expect("actor");
    }
    for &(name, value) in headers {
        req.header(name, value).expect("header");
    }
    if let Some(body) = body {
        req.header("Content-Type", "application/json")
            .expect("type");
        req.body(body.to_string().into_bytes()).expect("body");
    }
    c.send(&req, Duration::from_secs(10)).expect("send");
    let head = c.read_head(Duration::from_secs(60)).expect("head");
    let body = c
        .read_body(&head, 1 << 22, Duration::from_secs(60))
        .expect("body");
    (
        head.status,
        serde_json::from_slice(&body).unwrap_or(Value::Null),
    )
}

/// One request on loopback with the token: its status and JSON body.
fn ask_tcp(
    addr: &str,
    token: &str,
    method: &str,
    path: &str,
    actor: &str,
    body: &Value,
) -> (u16, Value) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(60)))
        .expect("timeout");
    let body = body.to_string();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {}\r\nmdkg-actor: {actor}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        token.trim(),
        body.len()
    );
    s.write_all(req.as_bytes()).expect("write");
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

/// The CLI's exit code and envelope for `args`, run as `actor`.
fn cli_as(f: &Fixture, actor: &str, args: &[&str]) -> (i32, Value) {
    let out = f
        .mdkg_as(actor)
        .args(args)
        .arg("--json")
        .output()
        .expect("mdkg");
    let v = serde_json::from_slice(&out.stdout).expect("json");
    (out.status.code().unwrap_or(-1), v)
}

/// A launcher turn record for `actor`, held live by its lock, whose
/// launcher is the process `launcher`, as the turn check reads it.
fn live_turn(f: &Fixture, actor: &str, launcher: u32) -> std::fs::File {
    let out = Command::new("ps")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &launcher.to_string()])
        .output()
        .expect("ps");
    let started = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let dir = mdkg_session::hooks::dir(&f.common()).join("turns");
    std::fs::create_dir_all(&dir).expect("turns dir");
    let path = dir.join(format!("{actor}.json"));
    let record = json!({
        "actor": actor,
        "harness": "claude",
        "cwd": f.repo,
        "launcher_process": {"pid": launcher, "started": started},
    });
    std::fs::write(&path, record.to_string()).expect("record");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(&path)
        .expect("open");
    #[expect(clippy::disallowed_methods, reason = "simulates a live turn")]
    file.lock().expect("lock");
    file
}

/// In graph-ref mode serve runs against the checkout and serves the graph on
/// the ref, from the repository and from a linked worktree, and
/// `serve status` follows it.
#[test]
fn serve_starts_and_answers_in_ref_mode() {
    let mut f = Fixture::ref_mode();
    let (code, created) = f.run(&["new", "task", "Served from the ref"]);
    assert_eq!(code, 0, "{created}");
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let wt = f.dir.join("wt");
    f.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "wt",
        wt.to_str().expect("utf-8"),
    ]);
    for root in [f.repo.clone(), wt] {
        f.root = root;
        assert_eq!(f.status()["data"]["state"], "absent");
        let s = f.serve(&[]);
        assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
        assert_eq!(s.data()["graph_id"], gid.as_str());
        let socket = s.socket();
        assert_eq!(socket, f.common().join("mdkg/local.sock"));
        let root = get_root(Box::new(
            std::os::unix::net::UnixStream::connect(&socket).expect("connect"),
        ));
        assert_eq!(root["data"]["graph_id"], gid.as_str(), "{root}");
        let status = f.status();
        assert_eq!(status["data"]["state"], "running", "{status}");
        // A read answers the CLI's own envelope, the ref's node in it.
        let nodes = format!("/v1/graphs/{gid}/nodes");
        let (code, http) = ask(&socket, "GET", &nodes, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", &["list"]);
        assert_eq!((code, exit), (200, 0), "{http}");
        assert_eq!(http, cli);
        assert!(http.to_string().contains("Served from the ref"), "{http}");
        s.signal("-TERM");
        assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
        assert_eq!(f.status()["data"]["state"], "absent");
    }
}

/// In graph-ref mode the served event stream opens in process on the
/// ref's files, as `msg watch` reads them from the CLI, and the long poll
/// on mail answers.
#[test]
fn events_stream_in_ref_mode() {
    use mdkg_ops::wire::EventStream;
    let f = Fixture::ref_mode();
    let (exit, v) = f.run(&[
        "msg", "send", "--to", "lane-b", "--kind", "note", "--text", "one",
    ]);
    assert_eq!(exit, 0, "{v}");
    let expected = watch_lines(&f, 1);
    assert_eq!(expected.len(), 1);
    let s = f.serve(&[]);
    let socket = s.socket();
    let mut stream = events(&socket, "/v1/events", Some("after=start"));
    let e = stream.next_event().expect("event").expect("an event");
    assert_eq!(e.data, expected[0], "the msg watch line itself");
    // The long poll on mail answers there too.
    let (status, v) = ask(
        &socket,
        "GET",
        "/v1/mailboxes/lane-b:wait?timeout=10",
        Some("lane-b"),
        None,
    );
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        v["data"]["messages"].as_array().map(Vec::len),
        Some(1),
        "{v}"
    );
    // The cross-domain wait answers its first event for the agent,
    // served and from the CLI alike, with the cursor to wait from next.
    let (status, v) = ask(
        &socket,
        "GET",
        "/v1/events:wait?agent=lane-b&after=start&timeout=10",
        Some("lane-b"),
        None,
    );
    assert_eq!(status, 200, "{v}");
    let first = v["data"]["event"].clone();
    assert_eq!(first["type"], "mdkg.message.sent", "{v}");
    assert!(
        first["subjects"]
            .as_array()
            .is_some_and(|s| s.contains(&json!("/v1/mailboxes/lane-b"))),
        "{v}"
    );
    assert_eq!(v["data"]["cursor"], first["cursor"], "{v}");
    let (exit, cli) = f.run(&[
        "events",
        "wait",
        "--agent",
        "lane-b",
        "--after",
        "start",
        "--timeout",
        "10",
    ]);
    assert_eq!(exit, 0, "{cli}");
    assert_eq!(cli["data"]["event"], first, "{cli}");
    // A wait holds no graph lock while it waits, served or from the CLI
    // (which bound the graph ref before the wait began): the exclusive
    // lock a graph write takes is free meanwhile.
    let lock_free = || {
        let lock = std::fs::File::open(f.common().join("mdkg/graph/lock")).expect("the graph lock");
        #[expect(
            clippy::disallowed_methods,
            reason = "verifies the graph ref lock is free during a wait"
        )]
        let free = lock.try_lock();
        drop(lock);
        free
    };
    let cursor = first["cursor"].as_str().expect("cursor").to_owned();
    let waiting = {
        let socket = socket.clone();
        let cursor = cursor.clone();
        std::thread::spawn(move || {
            let path = format!("/v1/events:wait?agent=nobody&after={cursor}&timeout=3");
            ask(&socket, "GET", &path, Some("lane-b"), None)
        })
    };
    std::thread::sleep(Duration::from_millis(800));
    assert!(lock_free().is_ok(), "the served wait holds the graph lock");
    let (status, v) = waiting.join().expect("the wait");
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["data"]["event"], Value::Null, "{v}");
    let child = f
        .mdkg()
        .args(["events", "wait", "--agent", "nobody", "--after", &cursor])
        .args(["--timeout", "3", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("events wait");
    std::thread::sleep(Duration::from_millis(800));
    let free = lock_free();
    let out = child.wait_with_output().expect("the CLI's wait");
    assert!(
        free.is_ok(),
        "the CLI's wait holds the graph lock: {free:?}"
    );
    let v: Value = serde_json::from_slice(&out.stdout).expect("an envelope");
    assert_eq!(v["data"]["event"], Value::Null, "{v}");
    drop(stream);
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// The graph walks, the index status and the scratch path run in the
/// kernel's library on every interface: in ref mode, serve answers each
/// with the CLI's own envelope.
#[test]
fn moved_graph_reads_answer_as_the_cli_in_ref_mode() {
    let f = Fixture::ref_mode();
    common::claimable_work_template_on_ref(&f.repo, "refs/heads/mdkg-graph", "task");
    let (code, first) = f.run(&["new", "task", "Walked to"]);
    assert_eq!(code, 0, "{first}");
    let first = first["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (code, second) = f.run(&["new", "task", "Walks from", "--relates", &first]);
    assert_eq!(code, 0, "{second}");
    let second = second["data"]["node"]["id"]
        .as_str()
        .expect("id")
        .to_owned();
    // A lease shows in the walk's records only when the view's place keys
    // the ref's node files as the CLI's binding does.
    let (code, claimed) = cli_as(&f, "lane-walk", &["claim", &second]);
    assert_eq!(code, 0, "{claimed}");
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let s = f.serve(&[]);
    let socket = s.socket();
    let g = format!("/v1/graphs/{gid}");
    for (path, args, edges) in [
        (
            format!("{g}/nodes/{second}/refs"),
            vec!["graph", "refs", second.as_str()],
            Some(&first),
        ),
        (
            format!("{g}/nodes/{first}/backrefs"),
            vec!["graph", "backrefs", first.as_str()],
            Some(&second),
        ),
        (
            format!("{g}/nodes/task-nope/refs"),
            vec!["graph", "refs", "task-nope"],
            None,
        ),
        (format!("{g}/index"), vec!["index", "status"], None),
        ("/v1/scratch".to_string(), vec!["scratch", "path"], None),
        (format!("{g}/sources"), vec!["source", "status"], None),
        (
            format!("{g}/nodes/task-nope/source:diff"),
            vec!["source", "diff", "task-nope"],
            None,
        ),
    ] {
        let (status, http) = ask(&socket, "GET", &path, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", &args);
        assert_eq!(http, cli, "{path}");
        let want = match exit {
            0 => 200,
            3 => 404,
            other => panic!("{path}: exit {other}: {cli}"),
        };
        assert_eq!(status, want, "{path}: {http}");
        if let Some(other) = edges {
            assert_eq!(http["data"]["edges"][0]["id"], other.as_str(), "{http}");
            let leased = if other == &first {
                &http["data"]["node"]
            } else {
                &http["data"]["edges"][0]
            };
            assert_eq!(leased["status"], "progress", "{http}");
        }
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `graph ready` and `graph critical-path` run in the kernel's library on
/// every interface: in ref mode, serve answers each with the CLI's own
/// envelope, with the item another lane leases passed over by the ready
/// set and held on the goal's critical path, and refuses a bad limit and a
/// node that isn't a goal as the CLI does.
#[test]
fn graph_ready_and_critical_path_answer_as_the_cli_in_ref_mode() {
    let f = Fixture::ref_mode();
    common::claimable_work_template_on_ref(&f.repo, "refs/heads/mdkg-graph", "task");
    let (code, held) = f.run(&["new", "task", "Held by another lane"]);
    assert_eq!(code, 0, "{held}");
    let held = held["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (code, free) = f.run(&["new", "task", "Free to take"]);
    assert_eq!(code, 0, "{free}");
    let (code, claimed) = cli_as(&f, "lane-other", &["claim", &held]);
    assert_eq!(code, 0, "{claimed}");
    // The goal's scope names the held task, so it's on the critical path.
    let batch = json!({
        "nodes": [{"key": "GOAL", "type": "goal", "title": "Ship it",
                   "fields": {"scope_refs": [held]}}]
    });
    let file = f.dir.join("goal.json");
    std::fs::write(&file, batch.to_string()).expect("batch file");
    let file = file.to_string_lossy().into_owned();
    let (code, goal) = f.run(&["batch", "--data-file", &file]);
    assert_eq!(code, 0, "{goal}");
    let goal = goal["data"]["ids"]["GOAL"]
        .as_str()
        .unwrap_or_else(|| panic!("goal id: {goal}"))
        .to_owned();
    let (code, active) = f.run(&["goal", "activate", &goal]);
    assert_eq!(code, 0, "{active}");
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let s = f.serve(&[]);
    let socket = s.socket();
    let g = format!("/v1/graphs/{gid}");
    for (path, args) in [
        (format!("{g}/nodes:ready"), vec!["graph", "ready"]),
        (
            format!("{g}/nodes:ready?limit=1"),
            vec!["graph", "ready", "--limit", "1"],
        ),
        (
            format!("{g}/nodes:ready?limit=0"),
            vec!["graph", "ready", "--limit", "0"],
        ),
        (
            format!("{g}/goals/{goal}/critical-path"),
            vec!["graph", "critical-path", goal.as_str()],
        ),
        (
            format!("{g}/goals/{held}/critical-path"),
            vec!["graph", "critical-path", held.as_str()],
        ),
    ] {
        let (status, http) = ask(&socket, "GET", &path, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", &args);
        assert_eq!(http, cli, "{path}");
        let want = match exit {
            0 => 200,
            1 => 400,
            other => panic!("{path}: exit {other}: {cli}"),
        };
        assert_eq!(status, want, "{path}: {http}");
    }
    // What they answered: the item another lane holds is passed over by
    // the ready set, with that lane.
    let (_, ready) = ask(
        &socket,
        "GET",
        &format!("{g}/nodes:ready"),
        Some("serve-test"),
        None,
    );
    assert_eq!(ready["data"]["count"], 1, "{ready}");
    assert_eq!(
        ready["data"]["nodes"][0]["title"], "Free to take",
        "{ready}"
    );
    assert_eq!(
        ready["data"]["passed_over"][0]["id"],
        held.as_str(),
        "{ready}"
    );
    assert_eq!(
        ready["data"]["passed_over"][0]["reason"], "taken by lane-other",
        "{ready}"
    );
    let (_, path) = ask(
        &socket,
        "GET",
        &format!("{g}/goals/{goal}/critical-path"),
        Some("serve-test"),
        None,
    );
    assert_eq!(path["data"]["goal"]["id"], goal.as_str(), "{path}");
    // The held task is on the path and held for the other lane: serve's
    // held items are the CLI's (the parity loop above compares them whole).
    assert_eq!(path["data"]["nodes"][0]["id"], held.as_str(), "{path}");
    assert_eq!(path["data"]["held"][0]["id"], held.as_str(), "{path}");
    assert_eq!(
        path["data"]["held"][0]["reason"], "taken by lane-other",
        "{path}"
    );
    let (_, cli_path) = cli_as(&f, "serve-test", &["graph", "critical-path", goal.as_str()]);
    assert_eq!(path["data"]["held"], cli_path["data"]["held"], "{path}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `graph changed-paths` runs in the kernel's library on every interface:
/// in ref mode, serve answers each range with the CLI's own envelope, the
/// two-dot and three-dot paths of the clone's code commits, and refuses
/// as the CLI does a name that isn't a full id or ref (400), one naming
/// no commit (404), and a repository with replace refs (500).
#[test]
fn graph_changed_paths_answers_as_the_cli_in_ref_mode() {
    let f = Fixture::ref_mode();
    let commit = |files: &[(&str, &str)], message: &str| {
        for (path, text) in files {
            let path = f.repo.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
            std::fs::write(path, text).expect("file");
        }
        for (path, _) in files {
            f.git(&["add", "--", path]);
        }
        f.git(&["commit", "-q", "-m", message]);
        f.git(&["rev-parse", "HEAD"]).trim().to_owned()
    };
    let start = f.git(&["rev-parse", "HEAD"]).trim().to_owned();
    f.git(&["switch", "-q", "-c", "topic"]);
    let topic = commit(&[("src/t.rs", "t\n"), ("z.txt", "z\n")], "topic");
    f.git(&["switch", "-q", "main"]);
    let main = commit(&[("a.txt", "a2\n"), ("m.txt", "m\n")], "main");
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let s = f.serve(&[]);
    let socket = s.socket();
    let route = format!("/v1/graphs/{gid}/changed-paths");
    let zero = "0".repeat(40);
    let cases: Vec<(String, Vec<&str>)> = vec![
        (
            format!("{route}?base=refs/heads/main&head=refs/heads/topic"),
            vec!["refs/heads/main", "refs/heads/topic"],
        ),
        (
            format!("{route}?base=refs/heads/main&head=refs/heads/topic&three_dot=true"),
            vec!["refs/heads/main", "refs/heads/topic", "--three-dot"],
        ),
        (
            format!("{route}?base={main}&head={topic}&three_dot=false"),
            vec![main.as_str(), topic.as_str()],
        ),
        (
            format!("{route}?base={}&head={topic}", &main[..12]),
            vec![&main[..12], topic.as_str()],
        ),
        (
            format!("{route}?base=main&head={topic}&three_dot=true"),
            vec!["main", topic.as_str(), "--three-dot"],
        ),
        (
            format!("{route}?base={zero}&head={topic}"),
            vec![zero.as_str(), topic.as_str()],
        ),
    ];
    let check = |cases: &[(String, Vec<&str>)]| {
        for (path, words) in cases {
            let (status, http) = ask(&socket, "GET", path, Some("serve-test"), None);
            let mut args = vec!["graph", "changed-paths"];
            args.extend(words.iter().copied());
            let (exit, cli) = cli_as(&f, "serve-test", &args);
            assert_eq!(http, cli, "{path}");
            let want = match exit {
                0 => 200,
                1 => 400,
                3 => 404,
                4 => 500,
                other => panic!("{path}: exit {other}: {cli}"),
            };
            assert_eq!(status, want, "{path}: {http}");
        }
    };
    check(&cases);
    // What they answered: the trees' difference, and from the merge base.
    let answer = |path: &str| ask(&socket, "GET", path, Some("serve-test"), None).1;
    let two = answer(&cases[0].0);
    assert_eq!(two["schema"], "mdkg.graph.changed-paths.v1", "{two}");
    assert_eq!(two["data"]["base"], main.as_str(), "{two}");
    assert_eq!(two["data"]["head"], topic.as_str(), "{two}");
    assert_eq!(
        two["data"]["paths"],
        json!(["a.txt", "m.txt", "src/t.rs", "z.txt"]),
        "{two}"
    );
    assert!(two["data"].get("merge_base").is_none(), "{two}");
    let three = answer(&cases[1].0);
    assert_eq!(three["data"]["merge_base"], start.as_str(), "{three}");
    assert_eq!(
        three["data"]["paths"],
        json!(["src/t.rs", "z.txt"]),
        "{three}"
    );
    let short = answer(&cases[3].0);
    assert_eq!(
        short["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{short}"
    );
    let unknown = answer(&cases[5].0);
    assert_eq!(
        unknown["diagnostics"][0]["code"], "history.unknown_commit",
        "{unknown}"
    );
    // Replace refs change what git reads: both refuse, and say why.
    f.git(&["update-ref", "refs/replace/x", &topic]);
    check(&cases[..1]);
    let replaced = answer(&cases[0].0);
    assert_eq!(
        replaced["diagnostics"][0]["code"], "history.unreadable",
        "{replaced}"
    );
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `next`, `goal current` and `goal next` run in the kernel's library on
/// every interface: in ref mode, serve answers each with the CLI's own
/// envelope, read from the graph ref (`source` names it), with the leases
/// the coordinator holds, and refuses `from_worktree` there as the CLI
/// does.
#[test]
fn next_and_goal_reads_answer_as_the_cli_in_ref_mode() {
    let f = Fixture::ref_mode();
    common::claimable_work_template_on_ref(&f.repo, "refs/heads/mdkg-graph", "task");
    let (code, held) = f.run(&["new", "task", "Held by another lane"]);
    assert_eq!(code, 0, "{held}");
    let held = held["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (code, free) = f.run(&["new", "task", "Free to take"]);
    assert_eq!(code, 0, "{free}");
    let (code, claimed) = cli_as(&f, "lane-other", &["claim", &held]);
    assert_eq!(code, 0, "{claimed}");
    let (code, goal) = f.run(&["new", "goal", "Ship it"]);
    assert_eq!(code, 0, "{goal}");
    let goal = goal["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (code, active) = f.run(&["goal", "activate", &goal]);
    assert_eq!(code, 0, "{active}");
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let tip = f.git(&["rev-parse", "refs/heads/mdkg-graph"]);
    let s = f.serve(&[]);
    let socket = s.socket();
    let g = format!("/v1/graphs/{gid}");
    for (path, args) in [
        (format!("{g}/nodes:next"), vec!["next"]),
        (
            format!("{g}/nodes:next?id={held}"),
            vec!["next", held.as_str()],
        ),
        (format!("{g}/goals:current"), vec!["goal", "current"]),
        (
            format!("{g}/goals:next?goal={goal}"),
            vec!["goal", "next", goal.as_str()],
        ),
        (format!("{g}/goals:next"), vec!["goal", "next"]),
        (
            format!("{g}/goals:current?from_worktree=true"),
            vec!["goal", "current", "--from-worktree"],
        ),
    ] {
        let (status, http) = ask(&socket, "GET", &path, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", &args);
        assert_eq!(http, cli, "{path}");
        let want = match exit {
            0 => 200,
            1 => 400,
            other => panic!("{path}: exit {other}: {cli}"),
        };
        assert_eq!(status, want, "{path}: {http}");
    }
    // What they answered: the free task, never the one another lane holds;
    // the goal from the graph ref's tip.
    let (_, next) = ask(
        &socket,
        "GET",
        &format!("{g}/nodes:next"),
        Some("serve-test"),
        None,
    );
    assert_eq!(next["data"]["node"]["title"], "Free to take", "{next}");
    let (_, current) = ask(
        &socket,
        "GET",
        &format!("{g}/goals:current"),
        Some("serve-test"),
        None,
    );
    assert_eq!(current["data"]["goal"]["id"], goal.as_str(), "{current}");
    assert_eq!(current["data"]["source"]["read"], "graph", "{current}");
    assert_eq!(
        current["data"]["source"]["from"],
        format!("graph:refs/heads/mdkg-graph@{}", &tip.trim()[..12]),
        "{current}"
    );
    let (status, refused) = ask(
        &socket,
        "GET",
        &format!("{g}/goals:current?from_worktree=true"),
        Some("serve-test"),
        None,
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(
        refused["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{refused}"
    );
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// The readiness holds answer the same on serve as on the CLI, in ref mode:
/// an archived task is passed over by `goal next`, naming the command that
/// reopens it, and left out of the ready set, and with the review ledger
/// unreadable `next` and `goal next` offer nothing while the ready set, the
/// critical path and `goal current` show the free task, each with the
/// `goal.ledger_unreadable` warning.
#[test]
fn readiness_holds_answer_as_the_cli_in_ref_mode() {
    let f = Fixture::ref_mode();
    let (code, old) = f.run(&[
        "new",
        "task",
        "Archived first",
        "--priority",
        "0",
        "--tags",
        "archived-2026-11-16",
    ]);
    assert_eq!(code, 0, "{old}");
    let old = old["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (code, free) = f.run(&["new", "task", "Free to take", "--priority", "2"]);
    assert_eq!(code, 0, "{free}");
    let free = free["data"]["node"]["id"].as_str().expect("id").to_owned();
    let batch = json!({
        "nodes": [{"key": "GOAL", "type": "goal", "title": "Ship it",
                   "fields": {"scope_refs": [old, free]}}]
    });
    let file = f.dir.join("goal.json");
    std::fs::write(&file, batch.to_string()).expect("batch file");
    let file = file.to_string_lossy().into_owned();
    let (code, goal) = f.run(&["batch", "--data-file", &file]);
    assert_eq!(code, 0, "{goal}");
    let goal = goal["data"]["ids"]["GOAL"]
        .as_str()
        .unwrap_or_else(|| panic!("goal id: {goal}"))
        .to_owned();
    let (code, active) = f.run(&["goal", "activate", &goal]);
    assert_eq!(code, 0, "{active}");
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let s = f.serve(&[]);
    let socket = s.socket();
    let g = format!("/v1/graphs/{gid}");
    let reads = [
        (format!("{g}/nodes:next"), vec!["next"]),
        (
            format!("{g}/goals:next?goal={goal}"),
            vec!["goal", "next", goal.as_str()],
        ),
        (format!("{g}/goals:current"), vec!["goal", "current"]),
        (format!("{g}/nodes:ready"), vec!["graph", "ready"]),
        (
            format!("{g}/goals/{goal}/critical-path"),
            vec!["graph", "critical-path", goal.as_str()],
        ),
    ];
    let same = || {
        let mut answers = Vec::new();
        for (path, args) in &reads {
            let (status, http) = ask(&socket, "GET", path, Some("serve-test"), None);
            let (exit, cli) = cli_as(&f, "serve-test", args);
            assert_eq!(http, cli, "{path}");
            assert_eq!((status, exit), (200, 0), "{path}: {http}");
            answers.push(http);
        }
        answers
    };
    let codes = |envelope: &Value| -> Vec<String> {
        envelope["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["code"].as_str().map(str::to_owned))
            .collect()
    };
    let answers = same();
    assert_eq!(
        answers[0]["data"]["node"]["id"],
        free.as_str(),
        "{}",
        answers[0]
    );
    let next = &answers[1]["data"];
    assert_eq!(next["node"]["id"], free.as_str(), "{next}");
    assert_eq!(next["passed_over"][0]["id"], old.as_str(), "{next}");
    assert_eq!(next["passed_over"][0]["reason"], "archived", "{next}");
    assert!(
        next["passed_over"][0]["reopen"]
            .as_str()
            .is_some_and(|r| r.contains(&old) && r.contains("archived-2026-11-16")),
        "{next}"
    );
    // The ready set leaves the withdrawn task out, unlisted.
    assert_eq!(answers[3]["data"]["count"], 1, "{}", answers[3]);
    assert_eq!(answers[3]["data"]["nodes"][0]["id"], free.as_str());
    assert!(
        answers[3]["data"].get("passed_over").is_none(),
        "{}",
        answers[3]
    );
    // The review ledger can't be read: a review row whose data is binary
    // JSON, not text.
    let store = mdkg_coord_sqlite::git::store_path(&f.repo).expect("the store");
    rusqlite::Connection::open(&store)
        .expect("store")
        .execute_batch(
            "INSERT INTO entries (node_uuid, entry_id, kind, state, title, data, \
             opened_ms, updated_ms) VALUES ('0192f3a4-0000-7000-8000-00000000c118', \
             'V1', 'review', 'requested', 'r', jsonb('{}'), 0, 0)",
        )
        .expect("row");
    let answers = same();
    for answer in &answers {
        assert!(
            codes(answer).iter().any(|c| c == "goal.ledger_unreadable"),
            "{answer}"
        );
    }
    assert!(answers[0]["data"]["node"].is_null(), "{}", answers[0]);
    let next = &answers[1]["data"];
    assert!(next["node"].is_null(), "{next}");
    assert_eq!(
        next["passed_over"],
        json!([
            {"id": old, "reason": "archived",
             "reopen": next["passed_over"][0]["reopen"].clone()},
            {"id": free, "reason": "review history unreadable"}
        ]),
        "{next}"
    );
    assert_eq!(answers[3]["data"]["nodes"][0]["id"], free.as_str());
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `validate` runs in the kernel's library on every interface: serve answers
/// it with the CLI's own envelope, in ref mode with and without a code base
/// for `--changed-only`, and in a checkout. Serve answers
/// `GET /v1/main:receipt`, its `wave` bound from the query, with the CLI's
/// own envelope for a recorded wave (its receipt) and a missing one (not
/// recorded).
#[test]
fn main_receipt_answers_as_the_cli_over_serve() {
    let f = Fixture::new();
    let base = f.git(&["rev-parse", "HEAD"]).trim().to_owned();
    f.git(&["commit", "-q", "--allow-empty", "-m", "wave"]);
    let head = f.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let (code, wrote) = cli_as(
        &f,
        "human:peer",
        &["main", "wave", "w1", "--base", &base, "--head", &head],
    );
    assert_eq!(code, 0, "{wrote}");
    let s = f.serve(&[]);
    let socket = s.socket();
    for (wave, recorded) in [("w1", true), ("w2", false)] {
        let path = format!("/v1/main:receipt?wave={wave}");
        let (status, http) = ask(&socket, "GET", &path, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", &["main", "receipt", wave]);
        assert_eq!((status, exit), (200, 0), "{path}: {http}");
        assert_eq!(http, cli, "{path}");
        assert_eq!(http["schema"], "mdkg.main.receipt.v1", "{http}");
        assert_eq!(http["data"]["wave"], wave, "{http}");
        assert_eq!(http["data"]["recorded"], recorded, "{http}");
        if recorded {
            let r = &http["data"]["receipt"];
            assert_eq!(r["base"], base.as_str(), "{http}");
            assert_eq!(r["head"], head.as_str(), "{http}");
            assert_eq!(r["seq"], wrote["data"]["seq"], "{http}");
        } else {
            assert!(http["data"].get("receipt").is_none(), "{http}");
        }
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

#[test]
fn validate_answers_as_the_cli() {
    let f = Fixture::ref_mode();
    let (code, made) = f.run(&["new", "task", "Validated"]);
    assert_eq!(code, 0, "{made}");
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let s = f.serve(&[]);
    let socket = s.socket();
    let path = format!("/v1/graphs/{gid}:validate");
    let changed = format!("{path}?changed_only=true");
    let parity = |path: &str, args: &[&str]| {
        let (status, http) = ask(&socket, "GET", path, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", args);
        assert_eq!((status, exit), (200, 0), "{path}: {http}");
        assert_eq!(http, cli, "{path}");
        http
    };
    let all = parity(&path, &["validate"]);
    assert!(
        all["data"]["checked"].as_u64().expect("checked") > 0,
        "{all}"
    );
    assert!(all["data"].get("changed").is_none(), "{all}");
    // No code base resolves: nothing counts as changed, with the notice
    // after the files' warnings, not counted among them.
    let none = parity(&changed, &["validate", "--changed-only"]);
    assert_eq!(none["data"]["changed"], 0, "{none}");
    let last = none["diagnostics"]
        .as_array()
        .and_then(|d| d.last())
        .expect("a notice");
    assert_eq!(last["code"], "graph.no_code_base", "{none}");
    assert_eq!(none["data"]["warnings"], 0, "{none}");
    // With a code base, the graph files' commit against it: the new
    // node's file is among the changed, and code isn't.
    f.git(&["config", "mdkg.mainRef", "main"]);
    let some = parity(&changed, &["validate", "--changed-only"]);
    assert!(
        some["data"]["changed"].as_u64().expect("changed") > 0,
        "{some}"
    );
    assert!(!some.to_string().contains("graph.no_code_base"), "{some}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));

    let f = Fixture::new();
    let (code, made) = f.run(&["new", "task", "Validated here"]);
    assert_eq!(code, 0, "{made}");
    let s = f.serve(&[]);
    let socket = s.socket();
    let gid = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    let path = format!("/v1/graphs/{gid}:validate");
    for (path, args) in [
        (path.clone(), vec!["validate"]),
        (
            format!("{path}?changed_only=true"),
            vec!["validate", "--changed-only"],
        ),
    ] {
        let (status, http) = ask(&socket, "GET", &path, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", &args);
        assert_eq!((status, exit), (200, 0), "{path}: {http}");
        assert_eq!(http, cli, "{path}");
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// The gate read answers 200 while the gate passes and 422 with its
/// failures when it fails, as `entry gate` exits 2 then.
#[test]
fn the_gate_read_answers_422_with_its_failures_when_it_fails() {
    let f = Fixture::new();
    let (code, created) = f.run(&["new", "task", "Gated"]);
    assert_eq!(code, 0, "{created}");
    let id = created["data"]["node"]["id"]
        .as_str()
        .expect("id")
        .to_owned();
    f.git(&["add", "-A"]);
    f.git(&["commit", "-q", "-m", "a gated task"]);
    let s = f.serve(&[]);
    assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
    let gid = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    let gate = format!("/v1/graphs/{gid}/nodes/{id}/gate");
    let (code, http) = ask(&s.socket(), "GET", &gate, Some("serve-test"), None);
    assert_eq!(code, 200, "{http}");
    assert_eq!(http["data"]["ok"], true, "{http}");
    // A person, outside a turn: no agent class to judge.
    let (exit, added) = cli_as(
        &f,
        "human:peer",
        &[
            "entry",
            "add",
            &id,
            "--kind",
            "finding",
            "--severity",
            "blocker",
            "--title",
            "Broken",
        ],
    );
    assert_eq!(exit, 0, "{added}");
    let (code, http) = ask(&s.socket(), "GET", &gate, Some("serve-test"), None);
    let (exit, cli) = cli_as(&f, "serve-test", &["entry", "gate", &id]);
    assert_eq!((code, exit), (422, 2), "{http}");
    assert_eq!(http["ok"], false, "{http}");
    assert_eq!(http["data"]["ok"], false, "{http}");
    assert!(
        !http["data"]["failures"]
            .as_array()
            .expect("failures")
            .is_empty(),
        "{http}"
    );
    assert_eq!(
        http["diagnostics"][0]["code"], "entry.gate_failed",
        "{http}"
    );
    assert_eq!(http["data"], cli["data"], "{http}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// The requirements read answers over serve the envelope `req list`
/// prints, for one node, several and `all`: one handler behind both, on
/// the same requirement reader.
#[test]
fn the_requirements_read_answers_as_req_list_does() {
    let f = Fixture::new();
    let mut ids = Vec::new();
    for title in ["With requirements", "With more requirements"] {
        let (code, created) = f.run(&["new", "task", title]);
        assert_eq!(code, 0, "{created}");
        ids.push(
            created["data"]["node"]["id"]
                .as_str()
                .expect("id")
                .to_owned(),
        );
        let path = f
            .root
            .join(created["data"]["node"]["path"].as_str().expect("node path"));
        let mut text = std::fs::read_to_string(&path).expect("node file");
        text.push_str(
            "\n# Requirements\n\n- R1: The service shall respond.\n- R2 (retired): No longer used.\n",
        );
        std::fs::write(&path, text).expect("requirements");
    }
    f.git(&["add", "-A"]);
    f.git(&["commit", "-q", "-m", "tasks with requirements"]);
    let s = f.serve(&[]);
    assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
    let gid = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    let route = format!("/v1/graphs/{gid}/requirements");
    let (a, b) = (ids[0].as_str(), ids[1].as_str());
    for (query, words) in [
        (format!("node={a}"), vec![a]),
        (format!("node={b}&node={a}"), vec![b, a]),
        ("all=true".to_owned(), vec!["--all"]),
    ] {
        let (status, http) = ask(
            &s.socket(),
            "GET",
            &format!("{route}?{query}"),
            Some("serve-test"),
            None,
        );
        let mut argv = vec!["req", "list"];
        argv.extend(&words);
        let (exit, cli) = cli_as(&f, "serve-test", &argv);
        assert_eq!((status, exit), (200, 0), "{query}: {http}");
        assert_eq!(http, cli, "{query}");
        assert_eq!(http["schema"], "mdkg.req.list.v1", "{http}");
    }
    let (_, one) = ask(
        &s.socket(),
        "GET",
        &format!("{route}?node={a}"),
        Some("serve-test"),
        None,
    );
    assert_eq!(one["data"]["requirements"][0]["id"], "R1", "{one}");
    assert_eq!(one["data"]["requirements"][1]["retired"], true, "{one}");
    let (_, two) = ask(
        &s.socket(),
        "GET",
        &format!("{route}?node={b}&node={a}"),
        Some("serve-test"),
        None,
    );
    assert_eq!(
        two["data"]["nodes"][0]["node"]
            .as_str()
            .map(|n| n.ends_with(b)),
        Some(true),
        "{two}"
    );
    let (_, all) = ask(
        &s.socket(),
        "GET",
        &format!("{route}?all=true"),
        Some("serve-test"),
        None,
    );
    assert_eq!(
        all["data"]["nodes"].as_array().map(Vec::len),
        Some(2),
        "{all}"
    );
    // The same refusals on both: a node no handle resolves, `all` with a
    // node, and neither.
    for (query, words) in [
        ("node=task-nope", vec!["task-nope"]),
        ("all=true&node=task-nope", vec!["--all", "task-nope"]),
        ("", vec![]),
    ] {
        let target = if query.is_empty() {
            route.clone()
        } else {
            format!("{route}?{query}")
        };
        let (status, http) = ask(&s.socket(), "GET", &target, Some("serve-test"), None);
        let mut argv = vec!["req", "list"];
        argv.extend(&words);
        let (exit, cli) = cli_as(&f, "serve-test", &argv);
        assert_ne!(status, 200, "{query}: {http}");
        assert_ne!(exit, 0, "{query}: {cli}");
        if !words.is_empty() && words[0] == "task-nope" {
            assert_eq!(http["diagnostics"], cli["diagnostics"], "{query}");
        }
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// In ref mode serve starts past a malformed `.mdkg/config.json`
/// in the checkout (not the graph's), still applies the user and local
/// layers, and warns about a `serve` key in the graph ref's committed
/// config, which it ignores.
#[test]
fn ref_mode_serve_reads_the_refs_config_not_the_checkouts() {
    let f = Fixture::ref_mode();
    let config = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let mut config: Value = serde_json::from_str(&config).expect("config");
    config["serve"] = json!({"listen": "127.0.0.1:1"});
    commit_on_graph(&f, ".mdkg/config.json", &config);
    std::fs::create_dir_all(f.repo.join(".mdkg")).expect("checkout .mdkg");
    std::fs::write(f.repo.join(".mdkg/config.json"), "<<<<<<< conflict").expect("broken");
    let user = f.home.join(".config/mdkg/config.json");
    std::fs::create_dir_all(user.parent().expect("parent")).expect("user dir");
    // The user layer's grace applies; the local layer is read too: its
    // listen is ignored with its own warning.
    std::fs::write(&user, json!({"serve": {"drain_grace_s": 11}}).to_string()).expect("user");
    let local = f.common().join("mdkg/config.local.json");
    std::fs::create_dir_all(local.parent().expect("parent")).expect("local dir");
    let listen = json!({"serve": {"listen": "127.0.0.1:2"}});
    std::fs::write(&local, listen.to_string()).expect("local");
    let s = f.serve(&[]);
    assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
    assert_eq!(s.data()["drain_grace_s"], 11, "{}", s.envelope);
    assert_eq!(s.data()["tcp"], Value::Null, "{}", s.envelope);
    let diagnostics = s.envelope["diagnostics"].as_array().expect("diagnostics");
    let with = |text: &str| {
        diagnostics
            .iter()
            .filter(|d| d["message"].as_str().is_some_and(|m| m.contains(text)))
            .collect::<Vec<_>>()
    };
    let committed = with("committed .mdkg/config.json");
    assert_eq!(committed.len(), 1, "{}", s.envelope);
    // The hint names this run's user config, and keeps listen out of the
    // machine-local one.
    let hint = committed[0]["hint"].as_str().expect("hint");
    assert!(hint.contains(user.to_str().expect("utf-8")), "{hint}");
    assert!(hint.contains("ignores serve.listen"), "{hint}");
    let local = with("machine-local config ignored");
    assert_eq!(local.len(), 1, "{}", s.envelope);
    let hint = local[0]["hint"].as_str().expect("hint");
    assert!(hint.contains(user.to_str().expect("utf-8")), "{hint}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// Commits `value` at `path` on the graph ref, as a graph write from
/// another clone would. Git runs isolated, hooks off.
fn commit_on_graph(f: &Fixture, path: &str, value: &Value) {
    let file = f.dir.join("graph-file.json");
    std::fs::write(&file, serde_json::to_vec_pretty(value).expect("json")).expect("write");
    let index = f.dir.join("graph-file.index");
    let git = |args: &[&str]| {
        let out = isolated(&mut Command::new("git"), &f.home)
            .current_dir(&f.repo)
            .env("GIT_INDEX_FILE", &index)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let blob = git(&["hash-object", "-w", file.to_str().expect("utf-8")]);
    git(&["read-tree", "refs/heads/mdkg-graph"]);
    let entry = format!("100644,{blob},{path}");
    git(&["update-index", "--add", "--cacheinfo", &entry]);
    let tree = git(&["write-tree"]);
    let commit = git(&[
        "commit-tree",
        &tree,
        "-p",
        "refs/heads/mdkg-graph",
        "-m",
        path,
    ]);
    git(&["update-ref", "refs/heads/mdkg-graph", &commit]);
}

/// A second graph at sub/.mdkg on the graph ref, as a sync from a clone
/// with a nested graph would leave it; its id. Git runs isolated, hooks
/// off.
fn nested_graph(f: &Fixture) -> String {
    let config = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let mut config: Value = serde_json::from_str(&config).expect("config");
    let nested = uuid::Uuid::now_v7().to_string();
    config["graph_id"] = nested.clone().into();
    let file = f.dir.join("nested-config.json");
    std::fs::write(&file, serde_json::to_vec_pretty(&config).expect("json")).expect("write");
    let index = f.dir.join("nested.index");
    let git = |args: &[&str]| {
        let out = isolated(&mut Command::new("git"), &f.home)
            .current_dir(&f.repo)
            .env("GIT_INDEX_FILE", &index)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let blob = git(&["hash-object", "-w", file.to_str().expect("utf-8")]);
    git(&["read-tree", "refs/heads/mdkg-graph"]);
    let entry = format!("100644,{blob},sub/.mdkg/config.json");
    git(&["update-index", "--add", "--cacheinfo", &entry]);
    let tree = git(&["write-tree"]);
    let commit = git(&[
        "commit-tree",
        &tree,
        "-p",
        "refs/heads/mdkg-graph",
        "-m",
        "nested",
    ]);
    git(&["update-ref", "refs/heads/mdkg-graph", &commit]);
    nested
}

/// `serve` from `f.root`, expected to refuse: bounded, so a regression
/// that starts serving fails the test rather than hanging it.
fn serve_refused(f: &Fixture) -> Value {
    serve_refused_with(f, &[])
}

/// [`serve_refused`] with `env` set on top.
fn serve_refused_with(f: &Fixture, env: &[(&str, &str)]) -> Value {
    let mut command = f.mdkg();
    for (k, v) in env {
        command.env(k, v);
    }
    let mut child = command
        .args(["serve", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("serve");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        if std::time::Instant::now() > deadline {
            child.kill().ok();
            child.wait().ok();
            panic!("serve started instead of refusing");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut child.stdout.take().expect("stdout"), &mut out).expect("read");
    let v: Value = serde_json::from_slice(&out).expect("envelope");
    assert!(!status.success(), "{v}");
    v
}

/// B1 review: served calls bind a ref-mode clone's root graph, so serve
/// refuses a graph whose root isn't the checkout top, whichever way it's
/// recorded, and still serves the root graph.
#[test]
fn serve_refuses_a_nested_graph_in_ref_mode() {
    // `.ref` and `.root` records, and a 0.7.0 `.worktree` record alone.
    for legacy in [false, true] {
        let mut f = Fixture::ref_mode();
        let nested = nested_graph(&f);
        if legacy {
            f.git(&["config", &format!("mdkg.graph.{nested}.worktree"), "graph"]);
        } else {
            f.git(&[
                "config",
                &format!("mdkg.graph.{nested}.ref"),
                "refs/heads/mdkg-graph",
            ]);
            f.git(&["config", &format!("mdkg.graph.{nested}.root"), "sub"]);
        }
        f.root = f.repo.join("sub");
        std::fs::create_dir_all(&f.root).expect("sub");
        let out = serve_refused(&f);
        assert!(out.to_string().contains("nested graph"), "{out}");
        assert_eq!(f.status()["data"]["state"], "absent");
        f.root = f.repo.clone();
        let s = f.serve(&[]);
        assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
        s.signal("-TERM");
        assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
    }
}

/// A legacy nested graph (a `.worktree` record, no `.root`) needs the
/// checkout top. When git has to name it and can't (here a folder whose name
/// ends in a space, which git's output loses), serve doesn't start under the
/// nested graph's id. This trigger is refused before serve's own check, which
/// fails closed for any other one. mdkg finds a plain repository in-process,
/// keeping the space, so a ceiling-directory setting (not an ancestor, so
/// nothing else changes) hands discovery to git here. Found in-process, the
/// top is known: the nested folder is refused as nested, and the top serves
/// the root graph. Marked bare, the repository has no top at all, and both
/// are refused.
///
/// affected: git seam. It depends on the output of the git that mdkg
/// starts, so the affected planner selects it for any change to that seam.
#[test]
fn serve_refuses_when_the_checkout_top_is_unknown() {
    let mut f = Fixture::ref_mode();
    let config = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let config: Value = serde_json::from_str(&config).expect("config");
    let root_graph = config["graph_id"].as_str().expect("graph id").to_owned();
    let nested = nested_graph(&f);
    f.git(&["config", &format!("mdkg.graph.{nested}.worktree"), "graph"]);
    let spaced = f.dir.join("repo ");
    std::fs::rename(&f.repo, &spaced).expect("rename");
    f.repo = spaced.clone();
    f.root = spaced.join("sub");
    std::fs::create_dir_all(&f.root).expect("sub");
    let by_git = [("GIT_CEILING_DIRECTORIES", "/nonexistent-ceiling")];
    serve_refused_with(&f, &by_git);
    let nested_refused = serve_refused(&f);
    assert!(
        nested_refused.to_string().contains("nested graph"),
        "{nested_refused}"
    );
    f.root = spaced;
    serve_refused_with(&f, &by_git);
    let s = f.serve(&[]);
    assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
    assert_eq!(s.data()["graph_id"], root_graph.as_str());
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
    // A top nobody can name, with no setting that sends discovery to git:
    // a repository marked bare has no checkout top, so no graph is found
    // there and serve refuses (serve's own check fails closed after it).
    f.git(&["config", "core.bare", "true"]);
    serve_refused(&f);
    f.root = f.repo.join("sub");
    serve_refused(&f);
}

/// The root graph recorded with `.root = .` is the root, and serves.
#[test]
fn serve_takes_a_dot_root_record_as_the_root() {
    let f = Fixture::ref_mode();
    let config = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let config: Value = serde_json::from_str(&config).expect("config");
    let gid = config["graph_id"].as_str().expect("graph id").to_owned();
    f.git(&["config", &format!("mdkg.graph.{gid}.root"), "."]);
    let s = f.serve(&[]);
    assert_eq!(s.envelope["ok"], true, "{}", s.envelope);
    assert_eq!(s.data()["graph_id"], gid.as_str());
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `skills list` and `show` over serve answer the CLI's own envelope, from
/// a query's text values too.
#[test]
fn skills_list_and_show_over_the_socket_answer_as_the_cli() {
    let f = Fixture::new();
    for (slug, tags) in [
        ("review-code", "[stage:review]"),
        ("plan-work", "[stage:plan]"),
    ] {
        let dir = f.root.join(".mdkg/skills").join(slug);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {slug}\ndescription: d\ntags: {tags}\n---\n\nBody.\n"),
        )
        .expect("write");
    }
    let s = f.serve(&[]);
    let socket = s.socket();
    for (path, args) in [
        ("/v1/skills", &["skills", "list"][..]),
        (
            "/v1/skills?tags=stage:plan,stage:review&tags_mode=all",
            &[
                "skills",
                "list",
                "--tags",
                "stage:plan,stage:review",
                "--tags-mode",
                "all",
            ],
        ),
        (
            "/v1/skills?tags=stage:review",
            &["skills", "list", "--tags", "stage:review"],
        ),
        ("/v1/skills/review-code", &["skills", "show", "review-code"]),
        (
            "/v1/skills/review-code?meta=true",
            &["skills", "show", "review-code", "--meta"],
        ),
        ("/v1/skills/nope", &["skills", "show", "nope"]),
    ] {
        let (status, http) = ask(&socket, "GET", path, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", args);
        assert_eq!(http, cli, "{path}");
        let want = if exit == 0 { 200 } else { 404 };
        assert_eq!(status, want, "{path}: {http}");
    }
    // A query value the request can't take is refused, not dropped.
    let (status, v) = ask(
        &socket,
        "GET",
        "/v1/skills/review-code?meta=maybe",
        Some("serve-test"),
        None,
    );
    assert_eq!(status, 400, "{v}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

#[test]
fn an_operation_over_the_socket_answers_the_cli_s_own_envelope() {
    let f = Fixture::new();
    let s = f.serve(&[]);
    let socket = s.socket();
    let gid = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    let nodes = format!("/v1/graphs/{gid}/nodes");
    // A read: the CLI's envelope, value for value.
    let (status, http) = ask(&socket, "GET", &nodes, Some("serve-test"), None);
    let (exit, cli) = cli_as(&f, "serve-test", &["list"]);
    assert_eq!((status, exit), (200, 0), "{http}");
    assert_eq!(http, cli);
    // A flag in a query is its text, `true` or `false`: the same answer
    // as the CLI's flag, or its absence.
    let first = cli["data"]["nodes"][0]["id"]
        .as_str()
        .unwrap_or("task-nope")
        .to_owned();
    for (path, args) in [
        (format!("{nodes}?blocked=true"), vec!["list", "--blocked"]),
        (format!("{nodes}?blocked=false"), vec!["list"]),
        (
            format!("{nodes}/{first}?meta=true"),
            vec!["show", first.as_str(), "--meta"],
        ),
        (
            format!("{nodes}/{first}?meta=false"),
            vec!["show", first.as_str()],
        ),
    ] {
        let (status, http) = ask(&socket, "GET", &path, Some("serve-test"), None);
        let (exit, cli) = cli_as(&f, "serve-test", &args);
        assert_eq!(http, cli, "{path}");
        assert_eq!(status, if exit == 0 { 200 } else { 404 }, "{path}: {http}");
    }
    // A refusal: the CLI's envelope, with A12's status for its exit code.
    let missing = format!("{nodes}/task-nope");
    let (status, http) = ask(&socket, "GET", &missing, Some("serve-test"), None);
    let (exit, cli) = cli_as(&f, "serve-test", &["show", "task-nope"]);
    assert_eq!(http, cli);
    assert_eq!((status, exit), (404, 3), "{http}");
    // A write through the real backend: the CLI then sees its lease.
    let (status, claimed) = ask(
        &socket,
        "POST",
        "/v1/leases",
        Some("lane-http"),
        Some(&json!({"target": "src/served.rs", "new": true})),
    );
    // A create (POST to a collection) is 201 (A12).
    assert_eq!(status, 201, "{claimed}");
    assert_eq!(claimed["schema"], "mdkg.claim.v1");
    let (_, holds) = cli_as(&f, "lane-http", &["holds", "src/served.rs"]);
    assert!(holds.to_string().contains("lane-http"), "{holds}");
    // Claiming it again renews it: nothing is created, so 200.
    let (status, again) = ask(
        &socket,
        "POST",
        "/v1/leases",
        Some("lane-http"),
        Some(&json!({"target": "src/served.rs", "new": true})),
    );
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["data"]["renewed"], true, "{again}");
    // A read with a body, an unknown graph and no actor: refused before
    // any CLI runs, each in the CLI's envelope.
    let (status, v) = ask(
        &socket,
        "GET",
        "/v1/graphs/other/nodes",
        Some("serve-test"),
        None,
    );
    assert_eq!(status, 404, "{v}");
    let (status, v) = ask(&socket, "GET", &nodes, None, None);
    assert_eq!(status, 400, "{v}");
    assert_eq!(v["ok"], false);
    assert!(
        v["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("Mdkg-Actor")),
        "the refusal names the header: {v}"
    );
    // A positional goes by its argument's name: `new`'s <TYPE> is
    // `node_type`, as docs/serve.md says.
    let (status, made) = ask(
        &socket,
        "POST",
        &nodes,
        Some("lane-http"),
        Some(&json!({"node_type": "task", "title": "Made over serve"})),
    );
    assert_eq!(status, 201, "{made}");
    let (status, v) = ask(
        &socket,
        "POST",
        &nodes,
        Some("lane-http"),
        Some(&json!({"type": "task", "title": "Not made"})),
    );
    assert_eq!(status, 400, "{v}");
    assert!(v.to_string().contains("node_type"), "{v}");
    // An unknown route or method: api.unsupported (A12), with a hint.
    for (method, path) in [("GET", "/v1/nope"), ("PUT", nodes.as_str())] {
        let (status, v) = ask(&socket, method, path, Some("serve-test"), None);
        assert_eq!(status, 501, "{method} {path}: {v}");
        assert_eq!(code(&v), "api.unsupported");
        assert!(v["diagnostics"][0]["hint"].is_string(), "{v}");
    }
    // A long poll over its longest is refused, not cut short (S3).
    let (status, v) = ask(
        &socket,
        "GET",
        "/v1/mailboxes/lane-http:wait?timeout=601",
        Some("lane-http"),
        None,
    );
    assert_eq!(status, 400, "{v}");
    assert_eq!(code(&v), "usage.invalid_arguments");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// A request's records never carry the server's own trace context: a
/// `$TRACEPARENT` that `serve` inherited is no caller's.
#[test]
fn a_served_request_does_not_inherit_the_server_s_traceparent() {
    let f = Fixture::new();
    let inherited = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let s = f.serve_with(
        Path::new(env!("CARGO_BIN_EXE_mdkg")),
        &[],
        &[("TRACEPARENT", inherited)],
    );
    let (status, claimed) = ask(
        &s.socket(),
        "POST",
        "/v1/leases",
        Some("lane-http"),
        Some(&json!({"target": "src/traced.rs", "new": true})),
    );
    assert_eq!(status, 201, "{claimed}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
    let bundle = f.dir.join("records.jsonl");
    let (code, out) = cli_as(
        &f,
        "serve-test",
        &["export", "--work", "--out", bundle.to_str().expect("utf-8")],
    );
    assert_eq!(code, 0, "{out}");
    let text = std::fs::read_to_string(&bundle).expect("bundle");
    let claims: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|r| r["kind"] == "lease.claim")
        .filter(|r| r["subject"].to_string().contains("src/traced.rs"))
        .collect();
    assert_eq!(claims.len(), 1, "{text}");
    assert_eq!(claims[0]["body"].get("traceparent"), None, "{}", claims[0]);
    assert!(!text.contains(inherited), "{text}");
}

/// The `traceparent` of each `lease.claim` record, by the path it claimed,
/// from the store `f` exports.
fn claim_traces(f: &Fixture) -> std::collections::BTreeMap<String, Option<String>> {
    let bundle = f.dir.join("traces.jsonl");
    let (code, out) = cli_as(
        f,
        "serve-test",
        &["export", "--work", "--out", bundle.to_str().expect("utf-8")],
    );
    assert_eq!(code, 0, "{out}");
    let text = std::fs::read_to_string(&bundle).expect("bundle");
    std::fs::remove_file(&bundle).ok();
    let mut traces = std::collections::BTreeMap::new();
    for record in text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|r| r["kind"] == "lease.claim")
    {
        let Some(path) = record["subject"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find_map(|s| s.strip_prefix("path:"))
            .filter(|path| path.starts_with("src/trace-"))
        else {
            continue;
        };
        let trace = record["body"]["traceparent"].as_str().map(String::from);
        assert!(
            traces.insert(path.to_owned(), trace).is_none(),
            "one claim of {path}: {text}"
        );
    }
    traces
}

/// W3C trace context on every way in: the CLI's
/// `--traceparent`, an MCP tool call's `_meta.traceparent`, an HTTP
/// request's `traceparent` header and a `serve --stdio` request line's
/// `traceparent` each stamp the records of that one call. The next call on
/// the same server, naming none or one that isn't valid, carries none of
/// it: an MCP call carries its session's trace again, and a served request
/// none (never serve's own).
#[test]
fn every_surface_stamps_a_supplied_traceparent_on_its_own_call_only() {
    use std::io::Write as _;
    let f = Fixture::new();
    let trace = |n: u8| format!("00-{:032x}-{:016x}-01", 0xa000 + u32::from(n), 0xb0 + n);
    let (cli, mcp, http, stdio) = (trace(1), trace(2), trace(3), trace(4));
    let (session, server) = (trace(5), trace(6));
    let invalid = "00-xyz";
    let quiet = |mut command: Command| {
        command.env_remove("TRACEPARENT");
        command
    };

    // CLI: a command's flag stamps its records; the next command's carry none.
    for (path, flag) in [
        ("src/trace-cli-a.rs", Some(&cli)),
        ("src/trace-cli-b.rs", None),
    ] {
        let mut command = quiet(f.mdkg_as("lane-cli"));
        if let Some(flag) = flag {
            command.args(["--traceparent", flag]);
        }
        let out = command
            .args(["claim", "--new", path, "--json"])
            .output()
            .expect("claim");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // MCP: a call's `_meta` stamps that call; the next carries the
    // session's own trace again.
    let mut child = quiet(f.mdkg_as("lane-mcp"))
        .args(["--traceparent", &session, "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("mcp");
    let mut input = child.stdin.take().expect("stdin");
    let mut output = BufReader::new(child.stdout.take().expect("stdout"));
    for (id, path, meta) in [
        (1, "src/trace-mcp-a.rs", Some(json!({ "traceparent": mcp }))),
        (2, "src/trace-mcp-b.rs", None),
        (
            3,
            "src/trace-mcp-c.rs",
            Some(json!({ "traceparent": invalid })),
        ),
    ] {
        let mut params =
            json!({ "name": "lease_claim", "arguments": { "target": path, "new": true } });
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        let call = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
        writeln!(input, "{call}").expect("call");
        input.flush().expect("call");
        let mut reply = String::new();
        output.read_line(&mut reply).expect("reply");
        let reply: Value = serde_json::from_str(&reply).expect("one JSON reply");
        assert_eq!(reply["id"], id, "{reply}");
        assert_eq!(reply["result"]["isError"], false, "{reply}");
    }
    drop(input);
    assert!(child.wait().expect("mcp exits").success());

    // HTTP: a request's header stamps that request; the next, without one
    // or with one that isn't valid, carries none, never serve's own.
    let s = f.serve_with(
        Path::new(env!("CARGO_BIN_EXE_mdkg")),
        &["--traceparent", &server],
        &[("TRACEPARENT", &server)],
    );
    let graph = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    for (path, header) in [
        ("src/trace-http-a.rs", Some(http.as_str())),
        ("src/trace-http-b.rs", None),
        ("src/trace-http-c.rs", Some(invalid)),
    ] {
        let headers: Vec<(&str, &str)> = header.map(|h| ("traceparent", h)).into_iter().collect();
        let (status, claimed) = ask_with(
            &s.socket(),
            "POST",
            "/v1/leases",
            Some("lane-http"),
            Some(&json!({ "target": path, "new": true })),
            &headers,
        );
        assert_eq!(status, 201, "{claimed}");
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));

    // stdio: a request line's trace stamps that request; the next line's
    // carries none, never the process's own.
    let mut far = quiet(f.mdkg_as("serve-test"))
        .args(["--traceparent", &server, "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("serve --stdio");
    let mut input = far.stdin.take().expect("stdin");
    let mut output = BufReader::new(far.stdout.take().expect("stdout"));
    for (id, path, line_trace) in [
        ("a", "src/trace-stdio-a.rs", Some(stdio.as_str())),
        ("b", "src/trace-stdio-b.rs", None),
        ("c", "src/trace-stdio-c.rs", Some(invalid)),
    ] {
        let mut line = json!({
            "v": 1, "id": id, "graph": graph, "op": "lease.claim",
            "body": { "target": path, "new": true }, "actor": "lane-stdio",
        });
        if let Some(t) = line_trace {
            line["traceparent"] = json!(t);
        }
        writeln!(input, "{line}").expect("request");
        input.flush().expect("request");
        let mut reply = String::new();
        output.read_line(&mut reply).expect("reply");
        let reply: Value = serde_json::from_str(&reply).expect("one JSON reply");
        assert_eq!(
            (reply["id"].as_str(), reply["exit"].as_u64()),
            (Some(id), Some(0)),
            "{reply}"
        );
    }
    drop(input);
    assert!(far.wait().expect("serve --stdio exits").success());

    let got = claim_traces(&f);
    let want: std::collections::BTreeMap<String, Option<String>> = [
        ("src/trace-cli-a.rs", Some(&cli)),
        ("src/trace-cli-b.rs", None),
        ("src/trace-mcp-a.rs", Some(&mcp)),
        ("src/trace-mcp-b.rs", Some(&session)),
        ("src/trace-mcp-c.rs", Some(&session)),
        ("src/trace-http-a.rs", Some(&http)),
        ("src/trace-http-b.rs", None),
        ("src/trace-http-c.rs", None),
        ("src/trace-stdio-a.rs", Some(&stdio)),
        ("src/trace-stdio-b.rs", None),
        ("src/trace-stdio-c.rs", None),
    ]
    .into_iter()
    .map(|(path, trace)| (path.to_owned(), trace.cloned()))
    .collect();
    assert_eq!(got, want);
}

/// A request that runs in serve's own process (a moved operation) carries
/// no trace either: `serve --traceparent` stamps serve's own records, never
/// a caller's. A CLI read keeps its own. Here inbox reads' `msg.shown`
/// records.
#[test]
fn a_served_in_process_read_does_not_carry_the_server_s_traceparent() {
    let f = Fixture::new();
    let server = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let cli = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let (code, sent) = cli_as(
        &f,
        "lane-x",
        &[
            "msg", "send", "--to", "lane-cli", "--kind", "note", "--text", "hi",
        ],
    );
    assert_eq!(code, 0, "{sent}");
    let (code, read) = cli_as(&f, "lane-cli", &["--traceparent", cli, "msg", "inbox"]);
    assert_eq!(code, 0, "{read}");
    let (code, sent) = cli_as(
        &f,
        "lane-x",
        &[
            "msg",
            "send",
            "--to",
            "lane-http",
            "--kind",
            "note",
            "--text",
            "hello",
        ],
    );
    assert_eq!(code, 0, "{sent}");
    let s = f.serve_with(
        Path::new(env!("CARGO_BIN_EXE_mdkg")),
        &["--traceparent", server],
        &[],
    );
    let (status, read) = ask(
        &s.socket(),
        "POST",
        "/v1/mailboxes/lane-http:read",
        Some("lane-http"),
        Some(&json!({})),
    );
    assert_eq!(status, 200, "{read}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
    let bundle = f.dir.join("records.jsonl");
    let (code, out) = cli_as(
        &f,
        "serve-test",
        &["export", "--work", "--out", bundle.to_str().expect("utf-8")],
    );
    assert_eq!(code, 0, "{out}");
    let text = std::fs::read_to_string(&bundle).expect("bundle");
    let shown: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|r| r["kind"] == "msg.shown")
        .collect();
    let trace = |actor: &str| -> Vec<Option<String>> {
        shown
            .iter()
            .filter(|r| r["actor"] == actor)
            .map(|r| r["body"]["traceparent"].as_str().map(String::from))
            .collect()
    };
    assert_eq!(trace("lane-cli"), [Some(cli.to_string())], "{text}");
    assert_eq!(trace("lane-http"), [None], "{text}");
    assert!(!text.contains(server), "{text}");
}

/// A listing's deferred `msg.shown` mark, written once its reply reached
/// the client, is that call's record: it carries the call's own trace
/// (F1). An MCP `inbox` naming `_meta.traceparent` marks with it and the
/// next call's mark with the session's trace again; a served mailbox wait
/// or events wait with a `traceparent` header marks with it, and the next
/// request's with none.
#[test]
fn a_deferred_shown_mark_carries_its_own_call_s_traceparent() {
    use std::io::Write as _;
    let f = Fixture::new();
    let trace = |n: u8| format!("00-{:032x}-{:016x}-01", 0xc000 + u32::from(n), 0xd0 + n);
    let (mcp, http, events, session, server) = (trace(1), trace(2), trace(3), trace(4), trace(5));
    let send = |to: &str, id: &str| {
        let (code, sent) = cli_as(
            &f,
            "lane-x",
            &[
                "msg", "send", "--to", to, "--kind", "note", "--text", "hi", "--id", id,
            ],
        );
        assert_eq!(code, 0, "{sent}");
    };

    // MCP: each listing is acked before the next, so its mark is in (an
    // ack waits for the marks of listings already answered).
    let mut child = f
        .mdkg_as("lane-mcp")
        .env_remove("TRACEPARENT")
        .args(["--traceparent", &session, "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("mcp");
    let mut input = child.stdin.take().expect("stdin");
    let mut output = BufReader::new(child.stdout.take().expect("stdout"));
    let mut id = 0;
    let mut call = |name: &str, arguments: Value, meta: Option<&str>| {
        id += 1;
        let mut params = json!({ "name": name, "arguments": arguments });
        if let Some(t) = meta {
            params["_meta"] = json!({ "traceparent": t });
        }
        let call = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
        writeln!(input, "{call}").expect("call");
        input.flush().expect("call");
        let mut reply = String::new();
        output.read_line(&mut reply).expect("reply");
        let reply: Value = serde_json::from_str(&reply).expect("one JSON reply");
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply.to_string()
    };
    for (message, meta) in [("mcp-a", Some(mcp.as_str())), ("mcp-b", None)] {
        send("lane-mcp", message);
        assert!(call("inbox", json!({}), meta).contains(message));
        call("ack", json!({ "ids": [message] }), None);
    }
    drop(input);
    assert!(child.wait().expect("mcp exits").success());

    // HTTP: a mailbox wait, then an events wait, each acked before the
    // next request (the ack waits for the mailbox's delivered mark).
    let s = f.serve_with(
        Path::new(env!("CARGO_BIN_EXE_mdkg")),
        &["--traceparent", &server],
        &[("TRACEPARENT", &server)],
    );
    let waits = [
        (
            "http-a",
            "lane-http",
            "/v1/mailboxes/lane-http:wait?timeout=10",
            Some(http.as_str()),
        ),
        (
            "http-b",
            "lane-http",
            "/v1/mailboxes/lane-http:wait?timeout=10",
            None,
        ),
        (
            "events-a",
            "lane-ev",
            "/v1/events:wait?mailbox=lane-ev&after=start&types=mdkg.message.sent&timeout=10",
            Some(events.as_str()),
        ),
    ];
    for (message, actor, path, header) in waits {
        send(actor, message);
        let headers: Vec<(&str, &str)> = header.map(|h| ("traceparent", h)).into_iter().collect();
        let (status, waited) = ask_with(&s.socket(), "GET", path, Some(actor), None, &headers);
        assert_eq!(status, 200, "{waited}");
        assert!(waited.to_string().contains(message), "{waited}");
        let (status, acked) = ask(
            &s.socket(),
            "POST",
            &format!("/v1/mailboxes/{actor}:ack"),
            Some(actor),
            Some(&json!({ "ids": [message] })),
        );
        assert_eq!(status, 200, "{acked}");
        assert_eq!(acked["data"]["acked"][0]["messageId"], message, "{acked}");
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));

    let bundle = f.dir.join("shown.jsonl");
    let (code, out) = cli_as(
        &f,
        "serve-test",
        &["export", "--work", "--out", bundle.to_str().expect("utf-8")],
    );
    assert_eq!(code, 0, "{out}");
    let text = std::fs::read_to_string(&bundle).expect("bundle");
    let mut got = std::collections::BTreeMap::new();
    for record in text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|r| r["kind"] == "msg.shown")
    {
        let trace = record["body"]["traceparent"].as_str().map(String::from);
        for shown in record["body"]["shown"].as_array().into_iter().flatten() {
            let message = shown["message_id"].as_str().expect("message id").to_owned();
            assert!(
                got.insert(message, trace.clone()).is_none(),
                "shown once: {text}"
            );
        }
    }
    let want: std::collections::BTreeMap<String, Option<String>> = [
        ("mcp-a", Some(&mcp)),
        ("mcp-b", Some(&session)),
        ("http-a", Some(&http)),
        ("http-b", None),
        ("events-a", Some(&events)),
    ]
    .into_iter()
    .map(|(message, trace)| (message.to_owned(), trace.cloned()))
    .collect();
    assert_eq!(got, want, "{text}");
    assert!(!text.contains(&server), "{text}");
}

#[test]
fn a_request_from_inside_a_live_turn_is_refused_before_routing() {
    // With the real backend wired, a caller descending from a
    // live turn's launcher, or naming a live turn's actor, gets 403
    // api.actor_not_allowed, and no CLI runs.
    let f = Fixture::new();
    let s = f.serve(&[]);
    let socket = s.socket();
    let gid = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    let claim = |actor: &str, path: &str| {
        ask(
            &socket,
            "POST",
            "/v1/leases",
            Some(actor),
            Some(&json!({"target": path, "new": true})),
        )
    };
    // A turn launched by an unrelated process: only its actor is refused.
    let mut other = Command::new("sleep").arg("120").spawn().expect("sleep");
    let turn = live_turn(&f, "a-agent", other.id());
    let (status, v) = claim("a-agent", "src/a.rs");
    assert_eq!(status, 403, "{v}");
    assert_eq!(code(&v), "api.actor_not_allowed");
    let (status, v) = claim("lane-b", "src/b.rs");
    assert_eq!(status, 201, "{v}");
    drop(turn);
    let _ = other.kill();
    let _ = other.wait();
    // A turn launched by this test's process: every request from it is a
    // descendant's, refused whatever actor it names, reads included.
    let mine = live_turn(&f, "b-agent", std::process::id());
    let (status, v) = claim("lane-c", "src/c.rs");
    assert_eq!(status, 403, "{v}");
    assert_eq!(code(&v), "api.actor_not_allowed");
    let (status, _) = ask(
        &socket,
        "GET",
        &format!("/v1/graphs/{gid}/nodes"),
        Some("lane-c"),
        None,
    );
    assert_eq!(status, 403);
    // Nothing ran for the refused claims.
    let (_, holds) = cli_as(&f, "lane-c", &["holds", "src/c.rs"]);
    assert!(
        holds["ok"] == true && !holds.to_string().contains("lane-c"),
        "{holds}"
    );
    drop(mine);
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

#[test]
fn a_person_s_ledger_writes_are_refused_on_loopback_whatever_the_spelling() {
    let f = Fixture::new();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    let addr = format!("127.0.0.1:{port}");
    let s = f.serve(&["--listen", &addr]);
    let gid = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    let token = std::fs::read_to_string(s.data()["token_file"].as_str().expect("token file"))
        .expect("token");
    let done = format!("/v1/graphs/{gid}/nodes/task-nope:done");
    let residual = json!({"residual": "accepted"});
    for actor in ["human:ana", "Human:Ana", "HUMAN:ana", " human:ana "] {
        let (status, v) = ask_tcp(&addr, &token, "POST", &done, actor, &residual);
        assert_eq!(status, 403, "{actor}: {v}");
        assert_eq!(code(&v), "api.actor_not_allowed", "{actor}");
    }
    // An agent's done, and a person's read, reach the CLI (no such node).
    let (status, v) = ask_tcp(&addr, &token, "POST", &done, "lane-a", &residual);
    assert_eq!(status, 404, "{v}");
    // The same person's request over the socket isn't serve's to refuse:
    // the caller's process is checked there, and the CLI answers.
    let (status, v) = ask(
        &s.socket(),
        "POST",
        &done,
        Some("human:ana"),
        Some(&residual),
    );
    assert_eq!(status, 404, "{v}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// A person's unsigned mail: sent over the socket from outside a turn,
/// refused from a turn's caller there, and never sent on loopback, which
/// can't see the caller's process.
#[test]
fn a_person_s_mail_goes_over_the_socket_outside_a_turn_and_never_on_loopback() {
    let f = Fixture::new();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    let addr = format!("127.0.0.1:{port}");
    let s = f.serve(&["--listen", &addr]);
    let token = std::fs::read_to_string(s.data()["token_file"].as_str().expect("token file"))
        .expect("token");
    let socket = s.socket();
    let mail = |id: &str| json!({"to": ["lane-a"], "kind": "note", "id": id, "text": "hi"});
    // Loopback: any spelling of a person is refused before the CLI; an
    // agent's mail goes.
    for actor in ["human:ana", "Human:Ana", "HUMAN:ana"] {
        let (status, v) = ask_tcp(&addr, &token, "POST", "/v1/messages", actor, &mail("l1"));
        assert_eq!(status, 403, "{actor}: {v}");
        assert_eq!(code(&v), "api.actor_not_allowed", "{actor}");
    }
    let (status, v) = ask_tcp(&addr, &token, "POST", "/v1/messages", "lane-b", &mail("l2"));
    assert_eq!(v["ok"], true, "{status} {v}");
    // The socket, from outside a turn: the person's mail is sent.
    let (status, v) = ask(
        &socket,
        "POST",
        "/v1/messages",
        Some("human:ana"),
        Some(&mail("s1")),
    );
    assert_eq!(v["ok"], true, "{status} {v}");
    assert_eq!(v["data"]["message"]["sender"], "human:ana", "{v}");
    // A spelling that isn't a person's is the CLI's refusal.
    let (status, v) = ask(
        &socket,
        "POST",
        "/v1/messages",
        Some("HUMAN:ana"),
        Some(&mail("s2")),
    );
    assert_eq!((status, code(&v)), (400, "msg.human_actor"), "{v}");
    // A live turn in the served checkout that some other process
    // launched refuses nobody: the person's mail still goes.
    let mut other = Command::new("sleep").arg("120").spawn().expect("sleep");
    let theirs = live_turn(&f, "c-agent", other.id());
    let (status, v) = ask(
        &socket,
        "POST",
        "/v1/messages",
        Some("human:ana"),
        Some(&mail("s4")),
    );
    drop(theirs);
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(v["ok"], true, "{status} {v}");
    // A caller descending from a live turn's launcher is refused.
    let mine = live_turn(&f, "b-agent", std::process::id());
    let (status, v) = ask(
        &socket,
        "POST",
        "/v1/messages",
        Some("human:ana"),
        Some(&mail("s3")),
    );
    assert_eq!((status, code(&v)), (403, "api.actor_not_allowed"), "{v}");
    drop(mine);
    // Only the sends that passed reached lane-a.
    let (_, inbox) = cli_as(&f, "lane-a", &["msg", "inbox"]);
    let got: Vec<&str> = inbox["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|m| m["messageId"].as_str())
        .collect();
    assert_eq!(got, ["l2", "s1", "s4"], "{inbox}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

#[test]
fn a_replaced_program_answers_api_draining_and_serve_exits_0() {
    let f = Fixture::new();
    let bin = f.dir.join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let program = bin.join("mdkg");
    std::fs::copy(env!("CARGO_BIN_EXE_mdkg"), &program).expect("copy");
    // A running turn holds the drain's grace open, so serve keeps
    // answering after it sees the change; its launcher is unrelated, so
    // this test's requests aren't refused as a turn's.
    let mut other = Command::new("sleep").arg("120").spawn().expect("sleep");
    let turn = live_turn(&f, "a-agent", other.id());
    let s = f.serve_from(&program, &[]);
    let gid = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    let nodes = format!("/v1/graphs/{gid}/nodes");
    assert_eq!(ask(&s.socket(), "GET", &nodes, Some("lane-b"), None).0, 200);
    // A reinstall: another file renamed over the program.
    let next = bin.join("mdkg.next");
    std::fs::write(&next, "#!/bin/sh\nexit 9\n").expect("next");
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o755)).expect("mode");
    std::fs::rename(&next, &program).expect("replace");
    let (status, v) = ask(&s.socket(), "GET", &nodes, Some("lane-b"), None);
    assert_eq!(status, 503, "{v}");
    assert_eq!(code(&v), "api.draining");
    // The turn ends; serve finishes its drain and exits 0.
    drop(turn);
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(s.wait(Duration::from_secs(60)), Some(0));
    assert!(!f.common().join("mdkg/serve.json").exists());
}

/// The pids of `mdkg msg <sub>` processes started for `f`'s repository.
fn children(f: &Fixture, sub: &str) -> Vec<String> {
    let out = Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
        .expect("ps");
    let repo = f.repo.to_string_lossy().into_owned();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(&repo) && l.contains(&format!(" msg {sub}")))
        .map(|l| l.split_whitespace().next().unwrap_or_default().to_owned())
        .collect()
}

/// The doorbell sockets in `f`'s store's wake folder: one for each wait or
/// stream armed on the store. serve runs both in process, so its waits and
/// streams show here, never as children.
fn waiters(f: &Fixture) -> usize {
    std::fs::read_dir(f.repo.join(".git/mdkg/wake"))
        .map(|dir| dir.filter_map(Result::ok).count())
        .unwrap_or(0)
}

/// Waits up to `limit` for `f`'s armed waits and streams to number `n`.
fn until_waiters(f: &Fixture, n: usize, limit: Duration) -> usize {
    let until = Instant::now() + limit;
    loop {
        let got = waiters(f);
        if got == n || Instant::now() >= until {
            return got;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A long poll sent on its own connection, left open.
fn wait_request(socket: &Path) -> ClientConnection {
    wait_request_raw(socket).0
}

/// [`wait_request`], with the socket itself too.
fn wait_request_raw(socket: &Path) -> (ClientConnection, std::os::unix::net::UnixStream) {
    let io = std::os::unix::net::UnixStream::connect(socket).expect("connect");
    let raw = io.try_clone().expect("clone");
    let mut c = ClientConnection::new(Box::new(io));
    let mut req = Outgoing::new("GET", "/v1/mailboxes/erin:wait", Some("timeout=300".into()));
    req.header("Mdkg-Actor", "erin").expect("actor");
    c.send(&req, Duration::from_secs(10)).expect("send");
    (c, raw)
}

#[test]
fn serve_cancels_wait_on_client_disconnect_and_stop() {
    use std::io::Write;
    let f = Fixture::new();
    // The store exists before any child is killed, so a kill never lands
    // in its creation.
    let (exit, v) = f.run(&["msg", "inbox"]);
    assert_eq!(exit, 0, "{v}");
    let s = f.serve(&[]);
    let socket = s.socket();
    let long = Duration::from_secs(15);
    let base = waiters(&f);

    // A long poll whose client goes away stops its child.
    let c = wait_request(&socket);
    assert_eq!(
        until_waiters(&f, base + 1, long),
        base + 1,
        "the wait isn't armed"
    );
    drop(c);
    assert_eq!(
        until_waiters(&f, base, Duration::from_secs(3)),
        base,
        "the wait outlived its client"
    );
    assert!(children(&f, "wait").is_empty(), "a msg wait child");

    // Bytes sent after the request don't hide the client's going.
    let (c, mut raw) = wait_request_raw(&socket);
    assert_eq!(
        until_waiters(&f, base + 1, long),
        base + 1,
        "the wait isn't armed"
    );
    raw.write_all(b"GET / HTTP/1.1\r\n").expect("more");
    std::thread::sleep(Duration::from_millis(300));
    drop((c, raw));
    assert_eq!(
        until_waiters(&f, base, Duration::from_secs(3)),
        base,
        "the wait outlived its client"
    );
    assert!(children(&f, "wait").is_empty(), "a msg wait child");

    // A client that shuts down its sending half has disconnected, as
    // docs/serve.md says: its long poll is answered api.draining.
    let (mut c, raw) = wait_request_raw(&socket);
    assert_eq!(
        until_waiters(&f, base + 1, long),
        base + 1,
        "the wait isn't armed"
    );
    raw.shutdown(std::net::Shutdown::Write).expect("half close");
    let head = c.read_head(Duration::from_secs(10)).expect("head");
    assert_eq!(head.status, 503);
    let body = c
        .read_body(&head, 1 << 20, Duration::from_secs(10))
        .expect("body");
    let v: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(code(&v), "api.draining", "{v}");
    assert_eq!(
        until_waiters(&f, base, Duration::from_secs(3)),
        base,
        "the wait outlived its client"
    );
    assert!(children(&f, "wait").is_empty(), "a msg wait child");

    // So does an event stream on a quiet store.
    let stream = events(&socket, "/v1/events", None);
    assert_eq!(
        until_waiters(&f, base + 1, long),
        base + 1,
        "the stream isn't armed"
    );
    drop(stream);
    assert_eq!(
        until_waiters(&f, base, Duration::from_secs(3)),
        base,
        "the stream outlived its client"
    );
    assert!(children(&f, "watch").is_empty(), "a msg watch child");

    // And one whose client sent bytes before it went.
    let mut raw = std::os::unix::net::UnixStream::connect(&socket).expect("connect");
    raw.write_all(b"GET /v1/events HTTP/1.1\r\nHost: localhost\r\nMdkg-Actor: watcher\r\n\r\n")
        .expect("send");
    assert_eq!(
        until_waiters(&f, base + 1, long),
        base + 1,
        "the stream isn't armed"
    );
    raw.write_all(b"x").expect("more");
    std::thread::sleep(Duration::from_millis(300));
    drop(raw);
    assert_eq!(
        until_waiters(&f, base, Duration::from_secs(3)),
        base,
        "the stream outlived its client"
    );
    assert!(children(&f, "watch").is_empty(), "a msg watch child");

    // A SIGTERM with only a long poll and a stream under way stops clean,
    // exit 0, even with the stream's client never reading or closing.
    let mut c = wait_request(&socket);
    assert_eq!(
        until_waiters(&f, base + 1, long),
        base + 1,
        "the wait isn't armed"
    );
    let held = events(&socket, "/v1/events", None);
    assert_eq!(
        until_waiters(&f, base + 2, long),
        base + 2,
        "the stream isn't armed beside the wait"
    );
    s.signal("-TERM");
    let head = c.read_head(Duration::from_secs(30)).expect("head");
    assert_eq!(head.status, 503);
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
    // Checked at once: serve has exited, so nothing of it may be left.
    let left = children(&f, "wait");
    assert!(left.is_empty(), "msg wait outlived serve: {left:?}");
    let left = children(&f, "watch");
    assert!(left.is_empty(), "msg watch outlived serve: {left:?}");
    drop(held);
}

/// B4 on loopback: a long poll or an event stream whose TCP client goes
/// away stops, as on the socket.
#[test]
fn serve_cancels_wait_and_watch_on_a_loopback_client_s_disconnect() {
    use std::io::{Read, Write};
    let f = Fixture::new();
    let (exit, v) = f.run(&["msg", "inbox"]);
    assert_eq!(exit, 0, "{v}");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    let addr = format!("127.0.0.1:{port}");
    let s = f.serve(&["--listen", &addr]);
    let token = std::fs::read_to_string(s.data()["token_file"].as_str().expect("token file"))
        .expect("token");
    let long = Duration::from_secs(15);
    let base = waiters(&f);
    let send = |path: &str| {
        let mut c = std::net::TcpStream::connect(&addr).expect("connect");
        let req = format!(
            "GET {path} HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {}\r\nmdkg-actor: erin\r\n\r\n",
            token.trim()
        );
        c.write_all(req.as_bytes()).expect("write");
        c
    };

    // A long poll whose client sent more before it went (drop_ahead).
    let mut c = send("/v1/mailboxes/erin:wait?timeout=300");
    assert_eq!(
        until_waiters(&f, base + 1, long),
        base + 1,
        "the wait isn't armed"
    );
    c.write_all(b"GET / HTTP/1.1\r\n").expect("more");
    std::thread::sleep(Duration::from_millis(300));
    drop(c);
    assert_eq!(
        until_waiters(&f, base, Duration::from_secs(3)),
        base,
        "the wait outlived its client"
    );
    assert!(children(&f, "wait").is_empty(), "a msg wait child");

    // An established, idle event stream: its 200 is read first.
    let mut c = send("/v1/events");
    c.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(c.read(&mut byte).expect("head"), 1, "the stream closed");
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(
        until_waiters(&f, base + 1, long),
        base + 1,
        "the stream isn't armed"
    );
    c.write_all(b"x").expect("more");
    std::thread::sleep(Duration::from_millis(300));
    drop(c);
    assert_eq!(
        until_waiters(&f, base, Duration::from_secs(3)),
        base,
        "the stream outlived its client"
    );
    assert!(children(&f, "watch").is_empty(), "a msg watch child");

    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `machine show` reports each harness's sign-in state from its own check,
/// with its login command, outside any repository: no graph, store or
/// Keychain. The check's account details and the override's value never
/// appear; a harness that can't run is not installed, with no sign-in
/// state, and OpenCode, which keeps its own config, has none either.
#[test]
fn machine_show_reports_each_harness_sign_in_and_login_command() {
    let dir = common::temp::dir("mdkg-machine-show");
    let home = dir.join("home");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let dir = dir.canonical();
    let bin = dir.join("bin");
    let script = |name: &str, body: &str| {
        let path = bin.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let claude = script(
        "claude",
        "case \"$1\" in --version) echo '2.1.0 (Claude Code)';; auth) echo '{\"loggedIn\":true,\"authMethod\":\"SYNTHETIC_METHOD\",\"email\":\"someone@example.invalid\"}';; esac\n",
    );
    let codex = script(
        "codex",
        "case \"$1\" in --version) echo 'codex-cli 0.50.0';; login) echo 'Not logged in' >&2; exit 1;; esac\n",
    );
    let opencode = script("opencode", "[ \"$1\" = --version ] && echo '0.15.0'\n");
    let marker = dir.join("keychain-read");
    let security = script("security", &format!("touch '{}'\n", marker.display()));
    let run_with = |claude: &Path, codex: &Path, json: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd, &home)
            .current_dir(&dir)
            .env("MDKG_RUN_CLAUDE", claude)
            .env("MDKG_RUN_CODEX", codex)
            .env("MDKG_RUN_OPENCODE", &opencode)
            .env("MDKG_RUN_SECURITY", &security)
            .args(["machine", "show"]);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let run = |codex: &Path, json: bool| run_with(&claude, codex, json);

    let text = run(&codex, true);
    for hidden in ["SYNTHETIC_", "example.invalid", bin.to_str().unwrap()] {
        assert!(!text.contains(hidden), "{hidden} shown: {text}");
    }
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["schema"], "mdkg.machine.show.v1");
    assert_eq!(v["ok"], true);
    let by_name = |name: &str| {
        v["data"]["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["harness"] == name)
            .unwrap_or_else(|| panic!("{name} missing: {v}"))
            .clone()
    };
    let names: Vec<&str> = v["data"]["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["harness"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["claude", "codex", "opencode"]);
    let c = by_name("claude");
    assert_eq!(c["installed"], true);
    assert_eq!(c["version"], "2.1.0 (Claude Code)");
    assert_eq!(c["logged_in"], true);
    assert_eq!(c["login_command"], "claude auth login");
    assert_eq!(c["program"], "claude");
    assert_eq!(c["program_override"], "MDKG_RUN_CLAUDE");
    assert!(c["checked_at"].as_str().unwrap().ends_with('Z'), "{c}");
    assert!(
        c["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("resume"))
    );
    assert!(c.get("method").is_none() && c.get("source").is_none());
    let x = by_name("codex");
    assert_eq!(x["installed"], true);
    assert_eq!(x["logged_in"], false);
    assert_eq!(x["login_command"], "codex login");
    let o = by_name("opencode");
    assert_eq!(o["installed"], true);
    assert_eq!(o["logged_in"], Value::Null);
    assert!(o["login_command"].as_str().is_some_and(|c| !c.is_empty()));
    assert!(v["data"]["build"]["version"].is_string(), "{v}");

    // A program that can't run: not installed, sign-in unknown.
    let absent = dir.join("absent-codex");
    let v: Value = serde_json::from_str(&run(&absent, true)).unwrap();
    let x = v["data"]["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["harness"] == "codex")
        .unwrap()
        .clone();
    assert_eq!(x["installed"], false);
    assert_eq!(x["version"], Value::Null);
    assert_eq!(x["logged_in"], Value::Null);
    assert_eq!(x["login_command"], "codex login");

    // Installed, but the check can't tell: an answer neither adapter knows
    // (Claude's isn't JSON, Codex's is neither "Logged in" nor "Not logged
    // in") is null, not signed out.
    let claude_unsure = script(
        "claude-unsure",
        "case \"$1\" in --version) echo '2.1.0 (Claude Code)';; auth) echo 'error: SYNTHETIC_FAILURE' >&2; exit 1;; esac\n",
    );
    let codex_unsure = script(
        "codex-unsure",
        "case \"$1\" in --version) echo 'codex-cli 0.50.0';; login) echo 'error: SYNTHETIC_FAILURE' >&2; exit 2;; esac\n",
    );
    let text = run_with(&claude_unsure, &codex_unsure, true);
    assert!(!text.contains("SYNTHETIC_"), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    for name in ["claude", "codex"] {
        let h = v["data"]["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["harness"] == name)
            .unwrap()
            .clone();
        assert_eq!(h["installed"], true, "{h}");
        assert_eq!(h["logged_in"], Value::Null, "{h}");
    }

    let human = run(&codex, false);
    assert!(
        human.contains("claude: signed in (2.1.0 (Claude Code)); sign in with `claude auth login`"),
        "{human}"
    );
    assert!(human.contains("codex: signed out"), "{human}");
    assert!(human.contains("opencode: sign-in unknown"), "{human}");
    assert!(!marker.exists(), "the Keychain was asked");
    assert!(!dir.join(".git").exists());
    dir.cleanup();
}

#[test]
fn supervisor_lifecycle_events_replay_over_serve_as_on_the_cli() {
    let f = Fixture::new();
    let s = f.serve(&[]);
    let socket = s.socket();
    let (status, http) = ask(
        &socket,
        "GET",
        "/v1/agents:events?limit=5",
        Some("serve-test"),
        None,
    );
    let (exit, cli) = cli_as(&f, "serve-test", &["agents", "events", "--limit", "5"]);
    assert_eq!((status, exit), (200, 0), "{http}");
    assert_eq!(http, cli);
    assert_eq!(http["schema"], "mdkg.agents.events.v1", "{http}");
    // The cursor goes through as the CLI's `--after`.
    let (status, http) = ask(
        &socket,
        "GET",
        "/v1/agents:events?after=nope",
        Some("serve-test"),
        None,
    );
    let (exit, cli) = cli_as(&f, "serve-test", &["agents", "events", "--after", "nope"]);
    assert_eq!(http, cli);
    assert_eq!(status, 400, "{http}");
    assert_ne!(exit, 0, "{cli}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

#[test]
fn http_creation_requires_writer() {
    let f = Fixture::new();
    let config: Value =
        serde_json::from_str(&f.git(&["show", "HEAD:.mdkg/config.json"])).expect("graph config");
    let gid = config["graph_id"].as_str().expect("graph id");
    let writer = f.repo.join(".worktrees/writer");
    f.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "mdkg-sync",
        ".worktrees/writer",
    ]);
    f.git(&["config", &format!("mdkg.graph.{gid}.worktree"), "writer"]);
    let s = f.serve(&[]);
    let socket = s.socket();
    let refs = f.git(&["show-ref", "--head"]);
    let index = std::fs::read(f.common().join("index")).expect("code index");
    let batch = json!({"nodes": [{"key": "A", "type": "task", "title": "Batch item"}]});
    for (endpoint, body) in [
        (
            "nodes",
            json!({"node_type": "task", "title": ["Task"], "request_id": "http-task"}),
        ),
        (
            "nodes",
            json!({"node_type": "chk", "title": ["Checkpoint"], "request_id": "http-chk"}),
        ),
        (
            "nodes",
            json!({"node_type": "dec", "title": ["Decision"], "request_id": "http-dec"}),
        ),
        ("nodes:batch", json!({"data": batch, "dry": true})),
        ("nodes:batch", json!({"data": batch})),
    ] {
        let route = format!("/v1/graphs/{gid}/{endpoint}");
        let (status, out) = ask(&socket, "POST", &route, Some("lane-a"), Some(&body));
        assert!(!(200..300).contains(&status), "{route}: {out}");
        assert_eq!(out["ok"], false, "{route}: {out}");
        assert_eq!(code(&out), "config.invalid", "{route}: {out}");
        assert!(
            out["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(writer.to_str().unwrap()),
            "{out}"
        );
        assert!(!f.common().join("mdkg/requests").exists());
        assert!(!f.common().join("mdkg/coord.sqlite").exists());
    }
    assert_eq!(f.git(&["show-ref", "--head"]), refs);
    assert_eq!(
        std::fs::read(f.common().join("index")).expect("code index"),
        index
    );
    for dir in [".", ".worktrees/writer"] {
        let changes = f.git(&[
            "--no-optional-locks",
            "-C",
            dir,
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            ".mdkg",
        ]);
        assert!(changes.is_empty(), "{dir}: {changes}");
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `new` and `done` run in serve's process through the handlers the CLI
/// dispatches to: a node made and finished over the socket, with
/// `--checkpoint`, answers as one the CLI makes and finishes.
#[test]
fn new_and_done_answer_over_the_socket_as_the_cli() {
    let f = Fixture::new();
    let template = common::claimable_work_template(&f.repo, "task");
    f.git(&["add", "--", template.to_str().expect("template path")]);
    f.git(&["commit", "-qm", "Complete the fixture task template"]);
    let s = f.serve(&[]);
    let socket = s.socket();
    let gid = s.data()["graph_id"].as_str().expect("graph id").to_owned();
    let nodes = format!("/v1/graphs/{gid}/nodes");
    let (status, http) = ask(
        &socket,
        "POST",
        &nodes,
        Some("lane-a"),
        Some(&json!({"node_type": "task", "title": ["Fix", "the", "login"], "tags": "web,auth"})),
    );
    assert!((200..300).contains(&status), "{http}");
    let (exit, cli) = cli_as(
        &f,
        "lane-a",
        &["new", "task", "Fix", "the", "signup", "--tags", "web,auth"],
    );
    assert_eq!(exit, 0, "{cli}");
    for v in [&http, &cli] {
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["data"]["node"]["tags"], json!(["web", "auth"]), "{v}");
    }
    assert_eq!(http["data"]["node"]["title"], "Fix the login");
    let served = http["data"]["node"]["id"].as_str().expect("id").to_owned();
    let made = cli["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (status, v) = ask(
        &socket,
        "POST",
        "/v1/leases",
        Some("lane-a"),
        Some(&json!({"target": served})),
    );
    assert!((200..300).contains(&status), "{v}");
    let (exit, v) = cli_as(&f, "lane-a", &["claim", &made]);
    assert_eq!(exit, 0, "{v}");
    let (status, http) = ask(
        &socket,
        "POST",
        &format!("{nodes}/{served}:done"),
        Some("lane-a"),
        Some(&json!({"checkpoint": true})),
    );
    assert!((200..300).contains(&status), "{http}");
    let (exit, cli) = cli_as(&f, "lane-a", &["done", &made, "--checkpoint"]);
    assert_eq!(exit, 0, "{cli}");
    let keys = |v: &Value| -> Vec<String> {
        let mut k: Vec<String> = v["data"]
            .as_object()
            .expect("data")
            .keys()
            .cloned()
            .collect();
        k.sort();
        k
    };
    assert_eq!(keys(&http), keys(&cli), "{http}\n{cli}");
    for v in [&http, &cli] {
        assert_eq!(v["data"]["node"]["status"], "done", "{v}");
        assert!(
            v["data"]["commit"].as_str().is_some_and(|c| !c.is_empty()),
            "{v}"
        );
        assert!(v["data"]["checkpoint"].is_string(), "{v}");
        assert_eq!(
            v["data"]["changesets"].as_array().map(Vec::len),
            Some(1),
            "{v}"
        );
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// In ref mode, serve binds the graph ref's files and lease context for
/// `new` and `done` as the CLI does: a feature (not local work) made and
/// finished over the socket is published on the graph ref, as one the CLI
/// makes and finishes is.
#[test]
fn new_and_done_answer_over_the_socket_as_the_cli_in_ref_mode() {
    let f = Fixture::ref_mode();
    common::claimable_work_template_on_ref(&f.repo, "refs/heads/mdkg-graph", "feat");
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let s = f.serve(&[]);
    let socket = s.socket();
    let nodes = format!("/v1/graphs/{gid}/nodes");
    let (status, http) = ask(
        &socket,
        "POST",
        &nodes,
        Some("lane-a"),
        Some(&json!({"node_type": "feat", "title": ["Served", "on", "the", "ref"]})),
    );
    assert!((200..300).contains(&status), "{http}");
    let (exit, cli) = cli_as(&f, "lane-a", &["new", "feat", "Made", "on", "the", "ref"]);
    assert_eq!(exit, 0, "{cli}");
    let served = http["data"]["node"]["id"].as_str().expect("id").to_owned();
    let made = cli["data"]["node"]["id"].as_str().expect("id").to_owned();
    // Each node's file is on the graph ref, at the path `new` reported.
    for v in [&http, &cli] {
        let path = v["data"]["node"]["path"].as_str().expect("path");
        let file = f.git(&["show", &format!("refs/heads/mdkg-graph:{path}")]);
        let id = v["data"]["node"]["id"].as_str().expect("id");
        assert!(file.contains(id), "{path} on the graph ref:\n{file}");
    }
    let (status, v) = ask(
        &socket,
        "POST",
        "/v1/leases",
        Some("lane-a"),
        Some(&json!({"target": served})),
    );
    assert!((200..300).contains(&status), "{v}");
    let (exit, v) = cli_as(&f, "lane-a", &["claim", &made]);
    assert_eq!(exit, 0, "{v}");
    let (status, http) = ask(
        &socket,
        "POST",
        &format!("{nodes}/{served}:done"),
        Some("lane-a"),
        Some(&json!({"checkpoint": true})),
    );
    assert!((200..300).contains(&status), "{http}");
    let (exit, cli) = cli_as(&f, "lane-a", &["done", &made, "--checkpoint"]);
    assert_eq!(exit, 0, "{cli}");
    for v in [&http, &cli] {
        assert_eq!(v["data"]["node"]["status"], "done", "{v}");
        assert!(
            v["data"]["commit"].as_str().is_some_and(|c| !c.is_empty()),
            "{v}"
        );
        assert!(v["data"]["checkpoint"].is_string(), "{v}");
        assert_eq!(
            v["data"]["changesets"].as_array().map(Vec::len),
            Some(1),
            "{v}"
        );
    }
    let tip = f.git(&["rev-parse", "refs/heads/mdkg-graph"]);
    let published = f.git(&["log", "--format=%H", "refs/heads/mdkg-graph"]);
    for v in [&http, &cli] {
        let commit = v["data"]["commit"].as_str().expect("commit");
        assert!(
            published.contains(commit),
            "{commit} isn't on the graph ref (tip {tip})"
        );
    }
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `node.format` and `node.retype` over the socket are the CLI's `format`
/// and `retype` in graph-ref mode: the same report, and a retype published
/// as one graph-ref commit with every ref to the node rewritten.
#[test]
fn format_and_retype_answer_over_the_socket_as_the_cli_in_ref_mode() {
    let f = Fixture::ref_mode();
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let (exit, a) = cli_as(&f, "lane-a", &["new", "feat", "Served", "retype"]);
    assert_eq!(exit, 0, "{a}");
    let id = a["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (exit, b) = cli_as(
        &f,
        "lane-a",
        &["new", "feat", "Names", "it", "--relates", &id],
    );
    assert_eq!(exit, 0, "{b}");
    let names = b["data"]["node"]["path"].as_str().expect("path").to_owned();
    let (exit, cli) = cli_as(&f, "lane-a", &["format"]);
    assert_eq!(exit, 0, "{cli}");
    let s = f.serve(&[]);
    let socket = s.socket();
    let nodes = format!("/v1/graphs/{gid}/nodes");
    let (status, http) = ask(
        &socket,
        "POST",
        &format!("{nodes}:format"),
        Some("lane-a"),
        Some(&json!({})),
    );
    assert!((200..300).contains(&status), "{http}");
    assert_eq!(http["schema"], "mdkg.format.v1", "{http}");
    assert_eq!(http["data"], cli["data"], "{http}");
    let before = f.git(&["rev-parse", "refs/heads/mdkg-graph"]);
    let (status, http) = ask(
        &socket,
        "POST",
        &format!("{nodes}/{id}:retype"),
        Some("lane-a"),
        Some(&json!({"new_type": "epic"})),
    );
    assert!((200..300).contains(&status), "{http}");
    assert_eq!(http["schema"], "mdkg.retype.v1", "{http}");
    // Both types live in git under this fixture's profile C.
    let epic = id.replacen("feat", "epic", 1);
    assert_eq!(http["data"]["node"]["id"], epic.as_str(), "{http}");
    assert_eq!(http["data"]["from"], id.as_str(), "{http}");
    // Published as one commit on the graph ref, holding both files.
    let tip = f.git(&["rev-parse", "refs/heads/mdkg-graph"]);
    assert_eq!(http["data"]["commit"], tip.trim(), "{http}");
    assert_eq!(
        f.git(&["rev-parse", &format!("{}^", tip.trim())]).trim(),
        before.trim()
    );
    let file = f.git(&["show", &format!("refs/heads/mdkg-graph:{names}")]);
    assert!(file.contains(&format!("relates: [{epic}]")), "{file}");
    // And back on the CLI, from the served result: the same report shape.
    let (exit, cli) = cli_as(&f, "lane-a", &["retype", &epic, "feat"]);
    assert_eq!(exit, 0, "{cli}");
    assert_eq!(cli["data"]["from"], epic.as_str(), "{cli}");
    assert_eq!(cli["data"]["node"]["id"], id.as_str(), "{cli}");
    assert_eq!(
        cli["data"]["rewritten"].as_array().map(Vec::len),
        http["data"]["rewritten"].as_array().map(Vec::len),
        "{cli} {http}"
    );
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// `node.batch` over the socket is the CLI's `batch`: the same dry plan,
/// and a real run that publishes the batch as one graph-ref commit.
#[test]
fn batch_answers_over_the_socket_as_the_cli_in_ref_mode() {
    let f = Fixture::ref_mode();
    let gid = f.git(&["show", "refs/heads/mdkg-graph:.mdkg/config.json"]);
    let gid: Value = serde_json::from_str(&gid).expect("config");
    let gid = gid["graph_id"].as_str().expect("graph id").to_owned();
    let batch = json!({
        "nodes": [
            {"key": "EPIC", "type": "epic", "title": "Served epic"},
            {"key": "WORK", "type": "feat", "title": "Served feature", "epic": "EPIC",
             "body": "# Overview\n\nUnder {EPIC}.\n"}
        ]
    });
    let file = f.dir.join("batch.json");
    std::fs::write(&file, batch.to_string()).expect("batch file");
    let file = file.to_string_lossy().into_owned();
    let (exit, cli) = cli_as(&f, "lane-a", &["batch", "--data-file", &file, "--dry"]);
    assert_eq!(exit, 0, "{cli}");
    let s = f.serve(&[]);
    let socket = s.socket();
    let route = format!("/v1/graphs/{gid}/nodes:batch");
    let dry = json!({ "data": batch, "dry": true });
    let (status, http) = ask(&socket, "POST", &route, Some("lane-a"), Some(&dry));
    assert!((200..300).contains(&status), "{http}");
    assert_eq!(http["schema"], "mdkg.batch.v1", "{http}");
    assert_eq!(http["data"]["plan"], cli["data"]["plan"], "{http}");
    let before = f
        .git(&["rev-parse", "refs/heads/mdkg-graph"])
        .trim()
        .to_owned();
    let (status, http) = ask(
        &socket,
        "POST",
        &route,
        Some("lane-a"),
        Some(&json!({ "data": batch })),
    );
    assert!((200..300).contains(&status), "{http}");
    assert_eq!(http["data"]["plan"], cli["data"]["plan"], "{http}");
    let tip = f
        .git(&["rev-parse", "refs/heads/mdkg-graph"])
        .trim()
        .to_owned();
    assert_eq!(http["data"]["commit"], tip.as_str(), "{http}");
    assert_eq!(f.git(&["rev-parse", &format!("{tip}^")]).trim(), before);
    let epic = http["data"]["ids"]["EPIC"].as_str().expect("epic id");
    let work = f.git(&[
        "show",
        "refs/heads/mdkg-graph:.mdkg/work/feat-served-feature.md",
    ]);
    assert!(work.contains(&format!("epic: {epic}")), "{work}");
    assert!(work.contains(&format!("Under {epic}.")), "{work}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// A served request acts in no session, never in the daemon's own
/// `MDKG_SESSION`. Session A's lease is released by a served request (the
/// actor's rule, as a person's), even though serve itself was started in
/// session B, which would be refused.
#[test]
fn a_served_request_never_acts_in_the_daemons_session() {
    let f = Fixture::new();
    let open = |key: &str| -> String {
        let (exit, v) = cli_as(
            &f,
            "lane-http",
            &[
                "session", "open", "--owner", "external", "--key", key, "--type", "worker",
            ],
        );
        assert_eq!(exit, 0, "{v}");
        v["data"]["session"]["session"]
            .as_str()
            .expect("id")
            .to_string()
    };
    let (a, b) = (open("a"), open("b"));
    let out = f
        .mdkg_as("lane-http")
        .env("MDKG_SESSION", &a)
        .args(["claim", "--new", "src/held.rs", "--json"])
        .output()
        .expect("mdkg");
    let claimed: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(claimed["data"]["lease"]["session"], a.as_str(), "{claimed}");
    // In session B itself, the release is refused.
    let out = f
        .mdkg_as("lane-http")
        .env("MDKG_SESSION", &b)
        .args(["release", "src/held.rs", "--json"])
        .output()
        .expect("mdkg");
    let refused: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(code(&refused), "coord.held_by_session", "{refused}");

    let s = f.serve_with(
        Path::new(env!("CARGO_BIN_EXE_mdkg")),
        &[],
        &[("MDKG_SESSION", b.as_str())],
    );
    let (status, released) = ask(
        &s.socket(),
        "POST",
        "/v1/leases:release",
        Some("lane-http"),
        Some(&json!({"target": "src/held.rs"})),
    );
    assert_eq!(status, 200, "{released}");
    assert_eq!(
        released["data"]["lease"]["status"], "released",
        "{released}"
    );
}

/// Clearing a harness session over serve: a session's end posted with
/// `clear_harness_session` and its reason leaves no harness session, as
/// the CLI then reads it; with no reason it's refused, as the CLI's is.
#[test]
fn a_session_end_clears_its_harness_session_over_the_socket() {
    let f = Fixture::new();
    let (exit, v) = cli_as(
        &f,
        "lane-http",
        &[
            "session",
            "open",
            "--owner",
            "external",
            "--key",
            "a",
            "--type",
            "worker",
            "--harness-session",
            "h1",
        ],
    );
    assert_eq!(exit, 0, "{v}");
    let id = v["data"]["session"]["session"]
        .as_str()
        .expect("id")
        .to_string();
    let s = f.serve(&[]);
    let path = format!("/v1/sessions/{id}:transition");
    let end = |body: Value| ask(&s.socket(), "POST", &path, Some("lane-http"), Some(&body));
    let (status, refused) = end(json!({"to": "done", "reason": "report",
                                       "clear_harness_session": true}));
    assert_eq!(status, 400, "{refused}");
    assert_eq!(code(&refused), "usage.invalid_arguments", "{refused}");
    let (status, cleared) = end(json!({"to": "done", "reason": "report",
                                       "clear_harness_session": true,
                                       "harness_session_reason": "resume_conflict"}));
    assert_eq!(status, 200, "{cleared}");
    let (_, shown) = cli_as(&f, "lane-http", &["session", "show", &id]);
    let row = &shown["data"]["session"];
    assert!(row.get("harness_session").is_none(), "{shown}");
    assert_eq!(row["harness_session_reason"], "resume_conflict", "{shown}");
    s.signal("-TERM");
    assert_eq!(s.wait(Duration::from_secs(30)), Some(0));
}

/// The id of the fixture's task `n`.
fn task(n: u32) -> String {
    format!("task-01930000-0000-7000-8000-{n:012x}")
}

/// Two pending changesets, each on its own worktree's branch: `a` records
/// task 1's new version, `b` task 2's. Each worktree and its commit, in
/// that order.
fn two_pending_changesets(f: &Fixture) -> Vec<(PathBuf, String)> {
    std::fs::create_dir_all(f.repo.join(".mdkg/work")).expect("work");
    for n in [1, 2] {
        std::fs::write(
            f.repo.join(format!(".mdkg/work/task-{n}.md")),
            format!(
                "---\nid: {}\ntype: task\ntitle: Task {n}\nstatus: todo\npriority: 2\n\
                 created: 2026-11-01T00:00:00.000Z\nupdated: 2026-11-01T00:00:00.000Z\n---\n\
                 # Requirements\nDo it.\n",
                task(n)
            ),
        )
        .expect("node");
    }
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "two tasks"]);
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_millis() as u64
    };
    let mut made = Vec::new();
    for (actor, n) in [("a", 1), ("b", 2)] {
        let (node, path) = (task(n), format!(".mdkg/work/task-{n}.md"));
        let (node, path) = (node.as_str(), path.as_str());
        let wt = f.dir.join(format!("wt-{actor}"));
        f.git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            actor,
            wt.to_str().expect("utf-8"),
            "main",
        ]);
        let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")), &f.home)
            .arg("--root")
            .arg(&wt)
            .args(["--as", actor, "claim", node, "--json"])
            .output()
            .expect("claim");
        let claimed: Value = serde_json::from_slice(&out.stdout).expect("json");
        let lease = claimed["data"]["lease"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{claimed}"))
            .to_owned();
        let file = wt.join(path);
        let text = std::fs::read_to_string(&file).expect("node");
        std::fs::write(&file, format!("{text}\nEdited by {actor}.\n")).expect("edit");
        let git = |args: &[&str]| {
            let out = isolated(Command::new("git").arg("-C").arg(&wt).args(args), &f.home)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["commit", "-q", "-am", actor]);
        // What `done` does: record the worktree's committed version.
        let mut store = mdkg_coord_sqlite::Store::open_for_repo(&wt, 7_200_000).expect("store");
        let outcome = store
            .execute(&mdkg_coord::Command::Commit {
                owner: actor.into(),
                lease: mdkg_coord::LeaseId(lease),
                changes: mdkg_coord::Changes::from([(
                    mdkg_coord::Scope::new(path),
                    mdkg_coord_sqlite::git::file_digest(&wt, path).expect("digest"),
                )]),
                source: Some(mdkg_coord_sqlite::git::head(&wt).expect("head")),
                now: now(),
                landed: false,
            })
            .expect("commit");
        assert!(
            matches!(outcome, mdkg_coord::Outcome::Committed { .. }),
            "{outcome:?}"
        );
        let commit = git(&["rev-parse", "HEAD"]);
        made.push((wt, commit));
    }
    made
}

/// `changeset.sync` over serve runs its one implementation: a `null` target
/// is refused as usage and stacks nothing, never syncing the whole graph; a
/// named target stacks only its own changeset's commit.
#[test]
fn changeset_sync_over_serve_refuses_a_null_target_and_stacks_only_its_target() {
    let f = Fixture::new();
    let made = two_pending_changesets(&f);
    let (task1, task2) = (&made[0].1, &made[1].1);
    let s = f.serve(&[]);
    let socket = s.socket();
    let head = || f.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let before = head();
    let (status, refused) = ask(
        &socket,
        "POST",
        "/v1/changesets:sync",
        Some("serve-test"),
        Some(&json!({"target": null})),
    );
    assert_ne!(status, 200, "{refused}");
    assert_eq!(code(&refused), "usage.invalid_arguments", "{refused}");
    assert_eq!(head(), before, "a refused sync stacked nothing");
    let (status, synced) = ask(
        &socket,
        "POST",
        "/v1/changesets:sync",
        Some("serve-test"),
        Some(&json!({"target": task(2)})),
    );
    assert_eq!(status, 200, "{synced}");
    assert_eq!(synced["schema"], "mdkg.sync.v1");
    assert_eq!(synced["data"]["stacked"], json!([task2]), "{synced}");
    let has = |commit: &str| {
        isolated(
            Command::new("git").arg("-C").arg(&f.repo).args([
                "merge-base",
                "--is-ancestor",
                commit,
                "HEAD",
            ]),
            &f.home,
        )
        .status()
        .expect("git")
        .success()
    };
    assert!(
        has(task2) && !has(task1),
        "only task-2's changeset was stacked"
    );
}

/// `changeset.abandon` is an operator's write, never served: serve has no
/// route for it (`api.unsupported`), and the changeset a request named
/// stays open for the CLI's `abandon`.
#[test]
fn changeset_abandon_is_not_served() {
    let f = Fixture::new();
    two_pending_changesets(&f);
    let s = f.serve(&[]);
    let (status, refused) = ask(
        &s.socket(),
        "POST",
        "/v1/changesets:abandon",
        Some("serve-test"),
        Some(&json!({"changeset": "cs-1"})),
    );
    assert_eq!(
        (status, code(&refused)),
        (501, "api.unsupported"),
        "{refused}"
    );
    let (exit, abandoned) = cli_as(&f, "serve-test", &["abandon", "cs-1"]);
    assert_eq!(exit, 0, "{abandoned}");
    assert_eq!(
        abandoned["data"]["abandoned"],
        json!(["cs-1"]),
        "{abandoned}"
    );
}

#[test]
fn http_flag_shaped_recipients_refuse_without_opening_or_mutating_store() {
    let f = Fixture::new();
    let store_path = f.repo.join(".git/mdkg/coord.sqlite");
    assert!(!store_path.exists(), "fresh fixture has no store yet");
    let s = f.serve(&[]);
    let socket = s.socket();

    for (path, body) in [
        (
            "/v1/messages",
            json!({"to": ["--flag"], "kind": "note", "text": "hi"}),
        ),
        (
            "/v1/messages",
            json!({"to": "lane-a,-bob", "kind": "note", "text": "hi"}),
        ),
        (
            "/v1/messages",
            json!({"channel": "dev", "to": ["--flag"], "kind": "note", "text": "hi"}),
        ),
        (
            "/v1/messages:forward",
            json!({"ids": ["http-seed"], "to": ["--flag"]}),
        ),
        ("/v1/channels", json!({"name": "dev", "member": ["--flag"]})),
    ] {
        let (status, v) = ask(&socket, "POST", path, Some("lane-b"), Some(&body));
        assert_eq!(
            (status, code(&v)),
            (400, "recipient.flag_shaped"),
            "{path}: {v}"
        );
    }
    let (status, conflict) = ask(
        &socket,
        "POST",
        "/v1/messages",
        Some("lane-b"),
        Some(&json!({"channel": "dev", "to": ["lane-a"], "kind": "note", "text": "hi"})),
    );
    assert_eq!(
        (status, code(&conflict)),
        (400, "usage.invalid_arguments"),
        "conflicting channel+to must refuse before opening store: {conflict}"
    );
    assert!(
        !store_path.exists(),
        "refused HTTP calls must not create coord.sqlite"
    );

    let (status, ok_resp) = ask(
        &socket,
        "POST",
        "/v1/messages",
        Some("lane-b"),
        Some(&json!({"to": ["lane-a"], "kind": "note", "id": "http-seed", "text": "ok"})),
    );
    assert_eq!(
        (status, ok_resp["ok"].as_bool()),
        (201, Some(true)),
        "{ok_resp}"
    );
    let wal_hold = rusqlite::Connection::open_with_flags(
        &store_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("wal reader");
    wal_hold.execute_batch("BEGIN DEFERRED;").expect("begin");
    let _: i64 = wal_hold
        .query_row("SELECT COUNT(*) FROM msg_messages", [], |r| r.get(0))
        .expect("pin wal");
    let (status2, ok_resp2) = ask(
        &socket,
        "POST",
        "/v1/messages",
        Some("lane-b"),
        Some(&json!({"to": ["lane-a"], "kind": "note", "id": "http-seed-2", "text": "wal-frame"})),
    );
    assert_eq!(
        (status2, ok_resp2["ok"].as_bool()),
        (201, Some(true)),
        "{ok_resp2}"
    );
    let wal_path = PathBuf::from(format!("{}-wal", store_path.display()));
    let bytes = || {
        (
            std::fs::read(&store_path).expect("read sqlite"),
            std::fs::read(&wal_path).expect("read live wal"),
        )
    };
    let before = bytes();
    assert!(!before.1.is_empty(), "live WAL must be non-empty");
    for (path, body) in [
        (
            "/v1/messages",
            json!({"to": ["--body"], "kind": "note", "text": "blocked"}),
        ),
        (
            "/v1/messages",
            json!({"channel": "dev", "to": ["--body"], "kind": "note", "text": "blocked"}),
        ),
        (
            "/v1/messages:forward",
            json!({"ids": ["http-seed"], "to": ["-foo"]}),
        ),
    ] {
        let (status, v) = ask(&socket, "POST", path, Some("lane-b"), Some(&body));
        assert_eq!(
            (status, code(&v)),
            (400, "recipient.flag_shaped"),
            "{path}: {v}"
        );
    }
    let after = bytes();
    assert!(!after.1.is_empty(), "live WAL must remain non-empty");
    assert_eq!(
        after, before,
        "refused HTTP calls must not mutate store or live WAL"
    );
    drop(wal_hold);
    let conn = rusqlite::Connection::open_with_flags(
        &store_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("readonly");
    let msgs: i64 = conn
        .query_row("SELECT COUNT(*) FROM msg_messages", [], |r| r.get(0))
        .expect("msgs");
    let dels: i64 = conn
        .query_row("SELECT COUNT(*) FROM msg_deliveries", [], |r| r.get(0))
        .expect("dels");
    assert_eq!((msgs, dels), (2, 2));
}

/// GET /v1/events accepts `idle_wal` omitted (default), `idle_wal=refuse`,
/// and `idle_wal=wait` as a no-op on a writable served watch, delivering the
/// same events, and rejects invalid values with `usage.invalid_arguments`.
#[test]
fn k8_served_events_accepts_idle_wal_values() {
    use mdkg_ops::wire::EventStream as _;
    let f = Fixture::new();
    let (exit, v) = cli_as(
        &f,
        "a",
        &[
            "msg", "send", "--to", "b", "--kind", "note", "--id", "k8-http", "--text", "hi",
        ],
    );
    assert_eq!(exit, 0, "{v}");
    let s = f.serve(&[]);
    let socket = s.socket();

    for query in [
        "after=start&types=mdkg.message.sent",
        "after=start&types=mdkg.message.sent&idle_wal=refuse",
        "after=start&types=mdkg.message.sent&idle_wal=wait",
    ] {
        let mut stream = events(&socket, "/v1/events", Some(query));
        let ev = stream.next_event().expect("event").expect("an event");
        let parsed: Value = serde_json::from_str(&ev.data).expect("json");
        assert_eq!(parsed["type"], "mdkg.message.sent", "{query}: {parsed}");
        assert_eq!(
            parsed["data"]["message"]["messageId"], "k8-http",
            "{query}: {parsed}"
        );
    }

    let mut c = ClientConnection::new(Box::new(
        std::os::unix::net::UnixStream::connect(&socket).expect("connect"),
    ));
    c.send(
        &events_request("/v1/events", Some("idle_wal=bogus")),
        Duration::from_secs(10),
    )
    .expect("send");
    let head = c.read_head(Duration::from_secs(10)).expect("head");
    let body = c
        .read_body(&head, 1 << 20, Duration::from_secs(10))
        .expect("body");
    let v: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(head.status, 400, "{v}");
    assert_eq!(code(&v), "usage.invalid_arguments");
}
