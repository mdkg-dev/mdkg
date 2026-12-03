//! The fake harness binary, run as a launcher runs it: each script
//! behavior (output lines, usage limits, exit codes, a crash, a hang until
//! killed, the record, the run for an argv), each with a short timeout.
//! Each child starts with a synthetic environment, never this process's.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mdkg_fake_harness::{FAKE_FAILED, Record, Run, SCRIPT_ENV, Script, Step, UsageLimit};
use mdkg_session::Harness;

/// How long any one wait may take: these runs end in milliseconds.
const LIMIT: Duration = Duration::from_secs(5);

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mdkg-fake-harness-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        // The fake reads its working folder resolved (getcwd), and only
        // macOS's `/private` link is a spelling it knows; a linked temp
        // folder (the Linux leg's) would leave the argv path unredacted.
        Self(dir.canonicalize().expect("resolve"))
    }

    fn script(&self, script: &Script) -> &Self {
        script
            .write(&self.0.join(mdkg_fake_harness::SCRIPT_FILE))
            .expect("script");
        self
    }

    /// The fake, in this folder, with a synthetic environment: only a
    /// `HOME` here, and the names `env` adds.
    fn command(&self, argv: &[&str], env: &[(&str, &str)]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg-fake-harness"));
        c.args(argv)
            .current_dir(&self.0)
            .env_clear()
            .env("HOME", self.0.join("home"))
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    fn start(&self, argv: &[&str]) -> Started {
        Started(self.command(argv, &[]).spawn().expect("fake starts"))
    }

    /// Runs it to its end with `stdin`: (status, stdout, stderr).
    fn run(&self, argv: &[&str], stdin: &str) -> (ExitStatus, String, String) {
        self.run_with(self.command(argv, &[]), stdin)
    }

    fn run_with(&self, mut c: Command, stdin: &str) -> (ExitStatus, String, String) {
        let mut child = Started(c.spawn().expect("fake starts"));
        let mut input = child.0.stdin.take().expect("stdin");
        input.write_all(stdin.as_bytes()).expect("prompt");
        drop(input);
        let out = read_all(child.0.stdout.take().expect("stdout"));
        let err = read_all(child.0.stderr.take().expect("stderr"));
        let status = child.wait();
        let text = |h: std::thread::JoinHandle<String>| h.join().expect("reader");
        (status, text(out), text(err))
    }
}

/// Reads `pipe` to its end on a thread of its own, so a full pipe never
/// stalls the child.
fn read_all(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        pipe.read_to_string(&mut text).expect("utf-8 output");
        text
    })
}

/// A started fake, killed and reaped when dropped: a test that fails or
/// times out never leaves one parked.
struct Started(Child);

impl Started {
    /// Waits for it to end within [`LIMIT`]; past that it fails the test,
    /// and the drop kills it.
    fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                start.elapsed() < LIMIT,
                "the fake didn't end within {LIMIT:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn limit(harness: Harness) -> Step {
    Step::UsageLimit(UsageLimit {
        harness,
        window: None,
        resets_at: None,
    })
}

#[test]
fn it_prints_its_lines_in_order_and_exits_with_the_scripted_code() {
    let d = Dir::new("lines");
    d.script(&Script::steps(vec![
        Step::Stdout(r#"{"type":"system","subtype":"init"}"#.into()),
        Step::Stderr("warming up".into()),
        Step::Stdout("second".into()),
        Step::Exit(3),
        Step::Stdout("never".into()),
    ]));
    let (status, out, err) = d.run(&["-p"], "the prompt");
    assert_eq!(status.code(), Some(3));
    assert_eq!(out, "{\"type\":\"system\",\"subtype\":\"init\"}\nsecond\n");
    assert_eq!(err, "warming up\n");
}

#[test]
fn a_run_with_no_exit_step_exits_zero() {
    let d = Dir::new("zero");
    d.script(&Script::steps(vec![Step::Stdout("done".into())]));
    let (status, out, _) = d.run(&[], "");
    assert_eq!(status.code(), Some(0));
    assert_eq!(out, "done\n");
}

#[test]
fn claudes_usage_limit_is_a_rejected_event_then_a_429_result_for_its_session() {
    let d = Dir::new("claude-limit");
    d.script(&Script::steps(vec![limit(Harness::Claude), Step::Exit(1)]));
    let (status, out, _) = d.run(&["-p", "--session-id", "sess-1"], "");
    assert_eq!(status.code(), Some(1));
    let lines: Vec<serde_json::Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("JSON line"))
        .collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert_eq!(lines[0]["type"], "rate_limit_event");
    assert_eq!(lines[0]["rate_limit_info"]["status"], "rejected");
    assert_eq!(lines[0]["rate_limit_info"]["rateLimitType"], "seven_day");
    assert_eq!(lines[0]["rate_limit_info"]["resetsAt"], 1_793_000_000);
    assert_eq!(lines[1]["type"], "result");
    assert_eq!(lines[1]["api_error_status"], 429);
    assert!(
        lines[1]["result"]
            .as_str()
            .is_some_and(|r| r.starts_with("You've hit your weekly limit")),
        "{out}"
    );
    assert!(lines.iter().all(|l| l["session_id"] == "sess-1"), "{out}");

    // The five-hour window, reset time and a resumed session.
    d.script(&Script::steps(vec![Step::UsageLimit(UsageLimit {
        harness: Harness::Claude,
        window: Some("five_hour".into()),
        resets_at: Some(1_800_000_000),
    })]));
    let (_, out, _) = d.run(&["--resume", "sess-2"], "");
    assert!(out.contains(r#""rateLimitType":"five_hour""#), "{out}");
    assert!(out.contains(r#""resetsAt":1800000000"#), "{out}");
    assert!(out.contains("You've hit your 5-hour limit"), "{out}");
    assert!(out.contains(r#""session_id":"sess-2""#), "{out}");
}

#[test]
fn codex_and_opencode_usage_limits_take_their_own_shapes() {
    let d = Dir::new("other-limits");
    d.script(&Script::steps(vec![limit(Harness::Codex), Step::Exit(1)]));
    let (status, out, err) = d.run(&["exec"], "");
    assert_eq!(status.code(), Some(1));
    assert_eq!(out, "");
    assert!(
        err.starts_with("ERROR: You've hit your usage limit"),
        "{err}"
    );

    d.script(&Script::steps(vec![limit(Harness::OpenCode)]));
    let (_, out, err) = d.run(&["run"], "");
    assert_eq!(err, "");
    let event: serde_json::Value = serde_json::from_str(out.trim()).expect("JSON");
    assert_eq!(event["type"], "error");
    assert_eq!(event["error"]["data"]["message"], "usage_limit_reached");
}

#[test]
fn abort_is_a_crash_by_signal_with_no_exit_code() {
    let d = Dir::new("abort");
    d.script(&Script::steps(vec![
        Step::Stderr("boom".into()),
        Step::Abort,
    ]));
    let (status, _, err) = d.run(&[], "");
    assert_eq!(status.code(), None);
    // SIGABRT is 6 on every Unix mdkg builds for.
    assert_eq!(status.signal(), Some(6), "{status:?}");
    assert!(err.starts_with("boom\n"), "{err}");
}

#[test]
fn hang_keeps_running_after_its_output_until_it_is_killed() {
    let d = Dir::new("hang");
    d.script(&Script::steps(vec![
        Step::Stdout("started".into()),
        Step::Hang,
        Step::Exit(0),
    ]));
    // Dropped on any failure below, it is killed and reaped.
    let mut child = d.start(&["exec"]);
    drop(child.0.stdin.take());
    // Its output reaches the reader before the hang, flushed.
    let stdout = child.0.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut first = String::new();
        let _ = BufReader::new(stdout).read_line(&mut first);
        let _ = tx.send(first);
    });
    let first = rx.recv_timeout(LIMIT).expect("its line before the hang");
    assert_eq!(first, "started\n");
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        child.0.try_wait().expect("try_wait").is_none(),
        "still running"
    );
    child.0.kill().expect("kill");
    let status = child.wait();
    assert_eq!(status.signal(), Some(9), "{status:?}");
}

#[test]
fn the_run_for_its_argv_plays_and_an_unscripted_argv_fails_the_fake() {
    let d = Dir::new("when");
    d.script(&Script {
        record: None,
        record_env: None,
        runs: vec![
            Run {
                when: vec!["auth".into(), "status".into()],
                read_stdin: false,
                steps: vec![Step::Stdout(r#"{"loggedIn": true}"#.into())],
            },
            Run {
                when: vec!["-p".into()],
                read_stdin: true,
                steps: vec![Step::Stdout("turn".into())],
            },
        ],
    });
    assert_eq!(
        d.run(&["auth", "status", "--json"], "").1,
        "{\"loggedIn\": true}\n"
    );
    assert_eq!(d.run(&["-p", "--verbose"], "x").1, "turn\n");
    let (status, out, err) = d.run(&["auth"], "");
    assert_eq!(status.code(), Some(FAKE_FAILED));
    assert_eq!(out, "");
    assert!(err.contains("no run in the script"), "{err}");
}

#[test]
fn a_missing_or_invalid_script_fails_the_fake_with_its_reason() {
    let d = Dir::new("missing");
    let (status, _, err) = d.run(&[], "");
    assert_eq!(status.code(), Some(FAKE_FAILED));
    assert!(err.contains("can't read"), "{err}");
    std::fs::write(d.0.join(mdkg_fake_harness::SCRIPT_FILE), "{\"runs\": 1}").expect("w");
    let (status, _, err) = d.run(&[], "");
    assert_eq!(status.code(), Some(FAKE_FAILED));
    assert!(err.contains("is no script"), "{err}");
}

#[test]
fn the_record_holds_each_invocations_argv_allowlisted_env_and_stdin_with_paths_as_placeholders() {
    let d = Dir::new("record");
    let mut script = Script::steps(vec![Step::WriteFile {
        path: "change.txt".into(),
        text: "edited in ${cwd}".into(),
    }]);
    script.record = Some("calls.jsonl".into());
    d.script(&script);
    let cwd = d.0.to_string_lossy().into_owned();
    let home = d.0.join("home").to_string_lossy().into_owned();
    let codex_home = format!("{home}/.codex");
    let c = d.command(
        &["-p", "--add-dir", &cwd, "--model", "m"],
        &[
            ("MDKG_ACTOR", "lane"),
            ("CODEX_HOME", &codex_home),
            ("UNLISTED", "dropped"),
        ],
    );
    let (status, _, _) = d.run_with(c, &format!("work in {cwd}/src"));
    assert_eq!(status.code(), Some(0));
    d.run(&["again"], "");

    let text = std::fs::read_to_string(d.0.join("calls.jsonl")).expect("record");
    let records: Vec<Record> = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("record line"))
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0].argv,
        ["-p", "--add-dir", "${cwd}", "--model", "m"]
    );
    assert_eq!(records[0].stdin, "work in ${cwd}/src");
    assert_eq!(
        records[0].env,
        [
            ("CODEX_HOME".to_string(), "${home}/.codex".to_string()),
            ("HOME".into(), "${home}".into()),
            ("MDKG_ACTOR".into(), "lane".into()),
        ]
    );
    assert_eq!(records[1].argv, ["again"]);
    // No raw path of this machine's is left in the file.
    assert!(!text.contains(&cwd), "{text}");
    let edit = std::fs::read_to_string(d.0.join("change.txt")).expect("edit");
    assert!(edit.starts_with("edited in /"), "{edit}");
}

/// A credential in the environment the fake starts with reaches no record,
/// whatever its name: unlisted, under an allowlisted prefix, or named by
/// the script's own list.
#[test]
fn a_credential_in_the_environment_never_reaches_the_record() {
    let d = Dir::new("leak");
    // Assembled, never whole in source.
    let secret = format!("sk-{}-{}", "test", u64::from(std::process::id()) * 7919);
    for record_env in [
        None,
        Some(vec!["SECRET_TOKEN".to_string(), "MDKG_*".into()]),
    ] {
        let mut script = Script::steps(vec![Step::Exit(0)]);
        script.record = Some("calls.jsonl".into());
        script.record_env = record_env;
        d.script(&script);
        let c = d.command(
            &["-p"],
            &[
                ("SECRET_TOKEN", &secret),
                ("MDKG_API_TOKEN", &secret),
                ("OPENCODE_API_KEY", &secret),
                ("MDKG_ACTOR", "lane"),
            ],
        );
        assert_eq!(d.run_with(c, "").0.code(), Some(0));
    }
    let text = std::fs::read_to_string(d.0.join("calls.jsonl")).expect("record");
    assert_eq!(text.lines().count(), 2);
    assert!(text.contains("MDKG_ACTOR"), "the allowlist keeps the rest");
    assert!(!text.contains(&secret), "{text}");
    for name in ["SECRET_TOKEN", "MDKG_API_TOKEN", "OPENCODE_API_KEY"] {
        assert!(!text.contains(name), "{name}: {text}");
    }
}

#[test]
fn the_variable_names_a_script_outside_the_working_folder() {
    let d = Dir::new("env");
    let elsewhere = Dir::new("env-script");
    let path = elsewhere.0.join("turn.json");
    Script::steps(vec![Step::Exit(4)])
        .write(&path)
        .expect("script");
    let path = path.to_string_lossy().into_owned();
    let (status, _, _) = d.run_with(d.command(&[], &[(SCRIPT_ENV, &path)]), "");
    assert_eq!(status.code(), Some(4));
}
