//! An existing-style launcher scenario against the Rust fake instead of
//! `fake-claude.sh`: a Claude worker turn that replies is imported and
//! acked; one that crashes imports and acks nothing (as mdkg-run's
//! `a_failed_turn_imports_and_acks_nothing_and_keeps_its_files`).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};

use mdkg_fake_harness::{Run, Script, Step};
use mdkg_run::Outcome;
use mdkg_run::mail::LauncherMail;
use mdkg_run::state::{self, SpecFlags};
use mdkg_run::turn::{self, TurnOptions};
use mdkg_session::error::CODE_AGENT_FAILED;
use mdkg_session::mail::{Import, Inbox, Mail, Message, Note};
use mdkg_session::{Harness, Role, RunError};

/// Serves a fixed inbox until it is acked, and records the rest.
#[derive(Debug, Default)]
struct FakeMail {
    inbox: Vec<Message>,
    acked: Vec<String>,
    imports: Vec<String>,
    releases: Vec<String>,
}

impl Mail for FakeMail {
    fn inbox(&mut self, _agent: &str, limit: usize) -> Result<Inbox, RunError> {
        let messages: Vec<Message> = self
            .inbox
            .iter()
            .filter(|m| !self.acked.contains(&m.message_id))
            .take(limit)
            .cloned()
            .collect();
        Ok(Inbox {
            cursor: messages.iter().map(|m| m.seq).max(),
            messages,
            ..Inbox::default()
        })
    }
    fn wait(&mut self, _: &str, _: Option<u64>, _: u64) -> Result<Option<Inbox>, RunError> {
        Ok(None)
    }
    fn import(&mut self, i: &Import<'_>) -> Result<String, RunError> {
        self.imports
            .push(fs::read_to_string(i.file).expect("reply file"));
        Ok(format!("reply-{}", self.imports.len()))
    }
    fn ack(&mut self, _agent: &str, ids: &[String], _outcome: &str) -> Result<(), RunError> {
        self.acked.extend(ids.iter().cloned());
        Ok(())
    }
    fn claim(&mut self, _scope: &str) -> Result<(), RunError> {
        Ok(())
    }
    fn release(&mut self, scope: &str) -> Result<(), RunError> {
        self.releases.push(scope.into());
        Ok(())
    }
    fn holder(&self) -> String {
        "launcher@fake-harness-test".into()
    }
    fn release_as(&mut self, _scope: &str, _holder: &str) -> Result<(), RunError> {
        Ok(())
    }
    fn holds(&mut self, _actor: &str, _scope: &str, _node: Option<&str>) -> Result<bool, RunError> {
        Ok(false)
    }
    fn note(&mut self, _note: &Note<'_>) -> Result<String, RunError> {
        Ok("note".into())
    }
}
impl LauncherMail for FakeMail {}

fn message(id: &str, seq: u64, text: &str) -> Message {
    Message {
        message_id: id.into(),
        seq,
        context_id: None,
        kind: "note".into(),
        sender: "orchestrator".into(),
        via: None,
        room: None,
        sent_at: None,
        digest: String::new(),
        nodes: Vec::new(),
        supersedes: Vec::new(),
        parts: vec![serde_json::json!({"kind": "text", "text": text})],
    }
}

/// A repository with the worker's linked worktree, `work`, and the run
/// folder, `dir`.
struct Setup {
    base: PathBuf,
    dir: PathBuf,
    work: PathBuf,
}

impl Setup {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "mdkg-fake-harness-{name}-{}-{nanos}",
            std::process::id()
        ));
        let main = base.join("repo");
        let work = base.join("work");
        fs::create_dir_all(&main).expect("repo dir");
        test_git::init(&main, "base");
        fs::write(main.join(".gitignore"), "fake-harness.json\n*.jsonl\n").expect("ignore");
        git(&main, &["add", ".gitignore"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "-m",
                "init",
            ],
        );
        let path = work.to_str().expect("utf-8");
        git(&main, &["worktree", "add", "--quiet", "-b", "work", path]);
        Self {
            dir: base.join("run"),
            base,
            work,
        }
    }

    fn worker(&self, name: &str) -> mdkg_run::AgentState {
        git(
            &self.work,
            &["switch", "--quiet", "-C", &turn::agent_branch(name)],
        );
        let flags = SpecFlags {
            harness: Some(Harness::Claude),
            role: Some(Role::Worker),
            cwd: Some(self.work.clone()),
            ..SpecFlags::default()
        };
        state::resolve(name, None, flags, &self.work).expect("agent")
    }

    /// Scripts the fake for the next turn: a logged-in `auth status`, and
    /// `turn` for the turn itself.
    fn script(&self, turn: Vec<Step>) {
        Script {
            record: Some("calls.jsonl".into()),
            record_env: None,
            runs: vec![
                Run {
                    when: vec!["auth".into()],
                    read_stdin: false,
                    steps: vec![Step::Stdout(
                        r#"{"loggedIn": true, "authMethod": "claude.ai"}"#.into(),
                    )],
                },
                Run {
                    when: Vec::new(),
                    read_stdin: true,
                    steps: turn,
                },
            ],
        }
        .write(&self.work.join(mdkg_fake_harness::SCRIPT_FILE))
        .expect("script");
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn git(cwd: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn opts() -> TurnOptions {
    TurnOptions {
        program: Some(PathBuf::from(env!("CARGO_BIN_EXE_mdkg-fake-harness"))),
        ..TurnOptions::default()
    }
}

#[test]
fn a_claude_worker_turn_against_the_rust_fake_replies_or_fails_cleanly() {
    let s = Setup::new("turn");
    let mut agent = s.worker("lane");
    let session = "${after:--session-id|--resume}";
    s.script(vec![
        Step::Stdout(format!(
            r#"{{"type":"system","subtype":"init","session_id":"{session}"}}"#
        )),
        Step::Stdout(format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"rust fake reply","session_id":"{session}"}}"#
        )),
    ]);
    let mut mail = FakeMail {
        inbox: vec![message("m1", 1, "exercise the worker")],
        ..FakeMail::default()
    };
    let r = turn::turn(&mut mail, &s.dir, &mut agent, &opts()).expect("turn");
    assert_eq!(r.outcome, Outcome::Replied);
    assert_eq!(mail.acked, ["m1"]);
    assert_eq!(mail.imports.len(), 1);
    assert!(
        mail.imports[0].contains("rust fake reply"),
        "{:?}",
        mail.imports
    );
    // The launcher started the fake as Claude, with the mail in its prompt.
    let calls = fs::read_to_string(s.work.join("calls.jsonl")).expect("record");
    let turn_call: mdkg_fake_harness::Record = calls
        .lines()
        .map(|l| serde_json::from_str(l).expect("record line"))
        .find(|r: &mdkg_fake_harness::Record| r.argv.first().is_some_and(|a| a != "auth"))
        .expect("the turn's own call");
    assert!(
        turn_call.argv.iter().any(|a| a == "-p"),
        "{:?}",
        turn_call.argv
    );
    assert!(turn_call.stdin.contains("exercise the worker"));

    // A crash: nothing imported or acked, the lease released anyway.
    s.script(vec![Step::Stderr("boom".into()), Step::Exit(3)]);
    mail.inbox.push(message("m2", 2, "again"));
    mail.releases.clear();
    let e = turn::turn(&mut mail, &s.dir, &mut agent, &opts()).expect_err("crashes");
    assert_eq!(e.code, CODE_AGENT_FAILED);
    assert_eq!(mail.imports.len(), 1);
    assert_eq!(mail.acked, ["m1"]);
    assert_eq!(mail.releases, ["run:lane"], "the lease is released anyway");
    assert!(
        mdkg_session::state::turns_dir(&s.dir, "lane")
            .join("turn-2.stderr")
            .is_file()
    );
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
