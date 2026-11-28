//! The launcher on the graph ref (edd-01a18867, lane L5b): definition
//! writes published on the graph ref, never the checkout, and `agents up`
//! with no main and no `.worktrees/graph`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

mod common;

const GRAPH: &str = "refs/heads/mdkg-graph";

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        // The graph cache is read-only by design.
        Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status()
            .ok();
        fs::remove_dir_all(&self.0).ok();
    }
}

impl Scratch {
    fn new() -> Self {
        let dir = common::temp::dir("mdkg-graph-ref-launcher");
        let dir = fs::canonicalize(dir).expect("canonical");
        fs::create_dir_all(dir.join("home")).expect("home");
        fs::create_dir_all(dir.join("repo")).expect("repo");
        Self(dir)
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }

    /// Nothing reaches the user's own configuration: HOME and the XDG
    /// folders are the scratch's, and git reads no global or system file.
    fn isolated<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        let home = self.0.join("home");
        common::without_launcher_env(cmd)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("MDKG_ACTOR")
            .env_remove("MDKG_MAIN_REF")
    }

    fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.repo(), args)
    }

    fn git_in(&self, repo: &Path, args: &[&str]) -> String {
        let out = self
            .isolated(Command::new("git").arg("-C").arg(repo).args(args))
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn try_git(&self, args: &[&str]) -> Option<String> {
        let out = self
            .isolated(Command::new("git").arg("-C").arg(self.repo()).args(args))
            .output()
            .expect("git runs");
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn mdkg(&self, args: &[&str]) -> (i32, Value) {
        self.mdkg_in(&self.repo(), args)
    }

    fn mdkg_in(&self, repo: &Path, args: &[&str]) -> (i32, Value) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        self.isolated(&mut cmd).current_dir(repo).args(args);
        let out = cmd.output().expect("mdkg runs");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "mdkg {args:?} printed no JSON ({e}): {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), json)
    }

    /// `agents up <agent> --once --json` as the launcher: its events.
    fn up(&self, agent: &str) -> Vec<Value> {
        let (code, events, err) = self.try_up(agent);
        assert_eq!(code, 0, "{events:?}\n{err}");
        events
    }

    /// `agents up <agent> --once --json` as the launcher, with every
    /// harness's fake: exit code, events, stderr.
    fn try_up(&self, agent: &str) -> (i32, Vec<Value>, String) {
        self.try_up_in(&self.repo(), agent)
    }

    /// [`Scratch::try_up`], run from `dir`.
    fn try_up_in(&self, dir: &Path, agent: &str) -> (i32, Vec<Value>, String) {
        let fake = |name: &str| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../mdkg-run/tests/fixtures")
                .join(name)
        };
        fs::create_dir_all(self.0.join("home/.codex")).expect("codex home");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        self.isolated(&mut cmd)
            .current_dir(dir)
            .env("MDKG_RUN_CLAUDE", fake("fake-claude.sh"))
            .env("MDKG_RUN_CODEX", fake("fake-codex.sh"))
            .env("MDKG_RUN_OPENCODE", fake("fake-opencode.sh"))
            .env("MDKG_WAIT_POLL_MS", "20")
            .env("MDKG_RUN_SECURITY", "/usr/bin/false")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env_remove("MDKG_RUN_MDKG")
            .args([
                "--as", "launcher", "agents", "up", agent, "--once", "--json",
            ]);
        let out = cmd.output().expect("mdkg runs");
        let text = String::from_utf8_lossy(&out.stdout);
        let events = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect();
        (
            out.status.code().unwrap_or(-1),
            events,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// A clone in ref mode on `trunk` (no main), with one code commit and
    /// a graph made by `init` on the graph ref.
    fn ref_mode(&self) {
        self.ref_mode_with(true);
    }

    /// [`Scratch::ref_mode`], with no code commit unless `commit`.
    fn ref_mode_with(&self, commit: bool) {
        common::template::copy(
            if commit {
                "graph-ref-launcher-code"
            } else {
                "graph-ref-launcher-unborn"
            },
            &[],
            |repo| {
                self.git_in(repo, &["init", "-q", "-b", "trunk"]);
                self.git_in(repo, &["config", "user.name", "Graph Test"]);
                self.git_in(repo, &["config", "user.email", "graph@example.invalid"]);
                if commit {
                    fs::write(repo.join("code.rs"), "fn main() {}\n").expect("code");
                    self.git_in(repo, &["add", "code.rs"]);
                    self.git_in(repo, &["commit", "-q", "-m", "code.rs"]);
                }
                self.git_in(repo, &["config", "mdkg.graph.ref", GRAPH]);
                let (code, out) = self.mdkg_in(repo, &["init", "--work", "shared", "--json"]);
                assert_eq!(code, 0, "{out}");
                common::template::names_none(repo, &self.0);
            },
            &self.repo(),
        );
    }

    fn code_commit(&self) {
        self.code_commit_named("code.rs");
    }

    fn code_commit_named(&self, file: &str) {
        fs::write(self.repo().join(file), "fn main() {}\n").expect("code");
        self.git(&["add", file]);
        self.git(&["commit", "-q", "-m", file]);
    }

    fn refs(&self) -> String {
        self.git(&["for-each-ref", "--format=%(refname) %(objectname)"])
    }

    /// The definition as the graph ref's tip holds it.
    fn definition(&self, name: &str) -> Option<Value> {
        self.try_git(&["show", &format!("{GRAPH}:.mdkg/agents/{name}.json")])
            .map(|text| serde_json::from_str(&text).expect("definition json"))
    }
}

#[test]
fn definition_writes_publish_on_the_graph_ref_and_touch_no_checkout() {
    let s = Scratch::new();
    s.ref_mode();
    let head = s.git(&["rev-parse", "HEAD"]);
    let (code, out) = s.mdkg(&[
        "agents",
        "add",
        "w",
        "--harness",
        "claude",
        "--role",
        "worker",
        "--worktree",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_eq!(out["data"]["commit"], tip.as_str(), "{out}");
    assert_eq!(out["data"]["changesets"].as_array().map(Vec::len), Some(1));
    let added = s.definition("w").expect("published");
    assert_eq!(added["harness"], "claude");
    assert_eq!(added["role"], "worker");
    assert!(
        s.git(&["log", "-1", "--format=%s", GRAPH])
            .starts_with("mdkg: Add agent w ["),
    );
    // Edit keeps what it isn't given.
    let (code, out) = s.mdkg(&["agents", "edit", "w", "--model", "sonnet", "--json"]);
    assert_eq!(code, 0, "{out}");
    let edited = s.definition("w").expect("still there");
    assert_eq!(edited["model"], "sonnet");
    assert_eq!(edited["harness"], "claude");
    // A no-op edit publishes nothing.
    let tip = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg(&["agents", "edit", "w", "--model", "sonnet", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
    assert_eq!(out["data"]["commit"], tip.as_str());
    // Remove takes it off the graph ref.
    let (code, out) = s.mdkg(&["agents", "rm", "w", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(s.definition("w").is_none());
    // No checkout changed: no .mdkg here, nothing to commit, HEAD as it
    // was, and only the graph ref and trunk.
    assert!(!s.repo().join(".mdkg").exists());
    assert!(s.git(&["status", "--porcelain"]).is_empty());
    assert_eq!(s.git(&["rev-parse", "HEAD"]), head);
    let refs = s.refs();
    let names: Vec<&str> = refs
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert_eq!(names, vec![GRAPH, "refs/heads/trunk"], "{refs}");
}

#[test]
fn a_refused_definition_publishes_nothing() {
    let s = Scratch::new();
    s.ref_mode();
    let (code, out) = s.mdkg(&[
        "agents",
        "add",
        "w",
        "--harness",
        "claude",
        "--role",
        "worker",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    // Adding it again is refused, and so is removing one that isn't there.
    let (code, out) = s.mdkg(&[
        "agents",
        "add",
        "w",
        "--harness",
        "claude",
        "--role",
        "worker",
        "--json",
    ]);
    assert_ne!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["agents", "rm", "nobody", "--json"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
    // No lease is left behind by either.
    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let leases = status["data"]["leases"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(leases.is_empty(), "{leases:?}");
}

/// A worker in ref mode, with a note waiting for it.
fn worker_with_mail(s: &Scratch) {
    harness_worker_with_mail(s, "w", "claude");
}

fn harness_worker_with_mail(s: &Scratch, agent: &str, harness: &str) {
    let (code, out) = s.mdkg(&[
        "agents",
        "add",
        agent,
        "--harness",
        harness,
        "--role",
        "worker",
        "--worktree",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&[
        "--as",
        "orchestrator",
        "msg",
        "send",
        "--to",
        agent,
        "--kind",
        "note",
        "--text",
        "go",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
}

fn replied(events: &[Value]) -> bool {
    events
        .iter()
        .any(|e| e["data"]["turn"]["outcome"] == "replied")
}

fn saved_state(s: &Scratch, agent: &str) -> Value {
    let path = s.repo().join(format!(".git/mdkg/run/{agent}.json"));
    serde_json::from_slice(&fs::read(path).expect("state")).expect("json")
}

#[test]
fn agents_up_runs_with_no_main_and_no_graph_worktree() {
    let s = Scratch::new();
    s.ref_mode();
    worker_with_mail(&s);
    let trunk = s.git(&["rev-parse", "trunk"]);
    let events = s.up("w");
    assert!(replied(&events), "{events:?}");
    // No `.worktrees/graph`, no main, and the worker's worktree is cut
    // from the main checkout's branch, recorded as its work base.
    assert!(!s.repo().join(".worktrees/graph").exists());
    assert!(
        s.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/main"])
            .is_none()
    );
    let state = saved_state(&s, "w");
    assert_eq!(state["work_base"]["commit"], trunk.as_str(), "{state}");
    assert_eq!(state["work_base"]["from"], "refs/heads/trunk");
    assert_eq!(state["work_base"]["source"], "checkout");
    assert!(
        state["work_base"].get("notes").is_none(),
        "no mainRef, nothing to note"
    );
    assert!(!s.repo().join(".mdkg").exists());
    // A record lost (a crash before the state was saved) is read back from
    // the branch's reflog at the next start.
    let path = s.repo().join(".git/mdkg/run/w.json");
    let mut lost = state.clone();
    lost.as_object_mut().expect("object").remove("work_base");
    fs::write(&path, lost.to_string()).expect("write state");
    let (code, out) = s.mdkg(&[
        "--as",
        "orchestrator",
        "msg",
        "send",
        "--to",
        "w",
        "--kind",
        "note",
        "--text",
        "again",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    // trunk has moved on, so the resolver no longer names that commit:
    // the reflog's record stands, as recovered.
    s.code_commit_named("later.rs");
    let events = s.up("w");
    assert!(replied(&events), "{events:?}");
    let state = saved_state(&s, "w");
    assert_eq!(state["work_base"]["commit"], trunk.as_str(), "{state}");
    assert_eq!(state["work_base"]["source"], "recovered");
    // Lost again with trunk back at that commit: the resolver agrees, and
    // its source is the record's.
    s.git(&["reset", "-q", "--hard", &trunk]);
    let mut lost = saved_state(&s, "w");
    lost.as_object_mut().expect("object").remove("work_base");
    fs::write(&path, lost.to_string()).expect("write state");
    let (code, out) = s.mdkg(&[
        "--as",
        "orchestrator",
        "msg",
        "send",
        "--to",
        "w",
        "--kind",
        "note",
        "--text",
        "third",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(replied(&s.up("w")));
    let state = saved_state(&s, "w");
    assert_eq!(state["work_base"]["commit"], trunk.as_str(), "{state}");
    assert_eq!(state["work_base"]["source"], "checkout");
}

/// `agents prepare` in ref mode, where the checkout has no `.mdkg`: it reads
/// the graph ref as `agents up` does, makes the same worktree a turn would
/// use, and runs no turn. A second call verifies it, and a later `up`
/// runs in it.
#[test]
fn agents_prepare_makes_the_worktree_up_uses_with_no_mdkg_in_the_checkout() {
    let s = Scratch::new();
    s.ref_mode();
    worker_with_mail(&s);
    assert!(!s.repo().join(".mdkg").exists());
    let (code, out) = s.mdkg(&["--as", "launcher", "agents", "prepare", "w", "--json"]);
    assert_eq!(code, 0, "{out}");
    let cwd = PathBuf::from(out["data"]["cwd"].as_str().expect("cwd"));
    assert_eq!(cwd, s.repo().join(".worktrees/w"), "{out}");
    let branch = Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .args(["symbolic-ref", "--short", "HEAD"])
        .output()
        .expect("git");
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "agent/w");
    assert_eq!(saved_state(&s, "w")["spec"]["cwd"], cwd.to_str().unwrap());
    // No turn ran: the mail still waits, unacked.
    let (code, inbox) = s.mdkg(&["--as", "w", "msg", "inbox", "--no-mark", "--json"]);
    assert_eq!(code, 0, "{inbox}");
    assert_eq!(
        inbox["data"]["messages"].as_array().map(Vec::len),
        Some(1),
        "{inbox}"
    );
    let (code, again) = s.mdkg(&["--as", "launcher", "agents", "prepare", "w", "--json"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["cwd"], out["data"]["cwd"]);
    let events = s.up("w");
    assert!(replied(&events), "{events:?}");
    assert_eq!(saved_state(&s, "w")["spec"]["cwd"], cwd.to_str().unwrap());
    assert!(!s.repo().join(".mdkg").exists());
}

/// An orchestrator adds a worker from inside its turn in ref mode, then
/// prepares its worktree from the same live turn. Another turn's actor
/// is refused, naming the rule.
#[test]
fn agents_prepare_from_inside_a_turn_prepares_an_agent_the_turn_coordinates() {
    let s = Scratch::new();
    s.ref_mode();
    let (code, out) = s.in_turn(&[
        "--as",
        "lead",
        "agents",
        "add",
        "w",
        "--harness",
        "claude",
        "--role",
        "worker",
        "--worktree",
        "--reports-to",
        "lead",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(!s.repo().join(".mdkg").exists());
    let common = s.repo().join(".git");
    let prepare = |actor: &str, mark: &str| -> (i32, Value) {
        let _turn = mdkg_session::hooks::record_turn_context(
            &common,
            mark,
            &mdkg_session::hooks::TurnContext {
                actor: actor.into(),
                harness: mdkg_session::Harness::Claude,
                session: Some("s".into()),
                cwd: s.repo(),
                starting_head: None,
            },
        )
        .expect("live turn");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        s.isolated(&mut cmd)
            .current_dir(s.repo())
            .env(mdkg_ops::caller::TURN_MARK, mark)
            .args(["--as", actor, "agents", "prepare", "w", "--json"]);
        let out = cmd.output().expect("mdkg runs");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "no JSON ({e}): {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), json)
    };
    let (code, out) = prepare("stranger", "turn-stranger");
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "run.turn_active", "{out}");
    let message = out["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("neither w's reports_to"), "{out}");
    assert!(!s.repo().join(".worktrees/w").exists());
    let (code, out) = prepare("lead", "turn-lead");
    assert_eq!(code, 0, "{out}");
    let cwd = PathBuf::from(out["data"]["cwd"].as_str().expect("cwd"));
    assert_eq!(cwd, s.repo().join(".worktrees/w"), "{out}");
    assert_eq!(saved_state(&s, "w")["spec"]["cwd"], cwd.to_str().unwrap());
    assert!(!s.repo().join(".mdkg").exists());
}

#[test]
fn a_main_ref_not_here_is_noted_in_the_saved_state() {
    let s = Scratch::new();
    s.ref_mode();
    s.git(&["config", "mdkg.mainRef", "origin/main"]);
    worker_with_mail(&s);
    let events = s.up("w");
    assert!(replied(&events), "{events:?}");
    let state = saved_state(&s, "w");
    assert_eq!(state["work_base"]["source"], "checkout", "{state}");
    let notes = state["work_base"]["notes"].to_string();
    assert!(notes.contains("isn't in this clone"), "{state}");
    assert_eq!(state["work_base"]["turns"], 0);
}

#[test]
fn agents_up_cuts_from_origin_main_and_moves_no_other_ref() {
    let s = Scratch::new();
    s.ref_mode();
    let first = s.git(&["rev-parse", "HEAD"]);
    s.git(&["update-ref", "refs/remotes/origin/main", &first]);
    s.git(&["config", "mdkg.mainRef", "origin/main"]);
    fs::write(s.repo().join("later.rs"), "// later\n").expect("w");
    s.git(&["add", "later.rs"]);
    s.git(&["commit", "-q", "-m", "later"]);
    worker_with_mail(&s);
    let before = s.refs();
    let events = s.up("w");
    assert!(replied(&events), "{events:?}");
    let state = saved_state(&s, "w");
    assert_eq!(state["work_base"]["commit"], first.as_str(), "{state}");
    assert_eq!(state["work_base"]["from"], "refs/remotes/origin/main");
    assert_eq!(state["work_base"]["source"], "main_ref");
    assert_eq!(
        s.git(&["-C", ".worktrees/w", "rev-parse", "HEAD"]),
        first,
        "the fake makes no commit"
    );
    // Only the agent's branch is new, and the graph ref may move (the
    // turn's mail and receipt). origin/main and trunk are as they were.
    let after = s.refs();
    for line in before.lines() {
        if !line.starts_with(GRAPH) {
            assert!(after.contains(line), "{line} moved:\n{after}");
        }
    }
    for line in after.lines() {
        assert!(
            before.contains(line)
                || line.starts_with(GRAPH)
                || line.starts_with("refs/heads/agent/w "),
            "new ref {line}"
        );
    }
    assert!(
        s.git(&["reflog", "show", "--format=%H", "refs/remotes/origin/main"])
            .lines()
            .count()
            <= 1
    );
}

/// C22: `agents up` from the primary checkout, with no `.worktrees/graph`
/// and no main, on every harness.
#[test]
fn agents_up_from_the_primary_checkout_on_every_harness() {
    let s = Scratch::new();
    s.ref_mode();
    let trunk = s.git(&["rev-parse", "trunk"]);
    for harness in ["claude", "codex", "opencode"] {
        let agent = format!("w-{harness}");
        harness_worker_with_mail(&s, &agent, harness);
        let events = s.up(&agent);
        assert!(replied(&events), "{harness}: {events:?}");
        let state = saved_state(&s, &agent);
        assert_eq!(state["work_base"]["commit"], trunk.as_str(), "{state}");
        // The worker's worktree changed no tracked file: `.worktrees/` is
        // kept out of git by the clone's info/exclude, not a .gitignore.
        assert!(!s.repo().join(".gitignore").exists(), "{harness}");
        assert_eq!(s.git(&["status", "--porcelain"]), "", "{harness}");
        assert_eq!(excluded_worktrees(&s), 1, "{harness}");
    }
    assert!(!s.repo().join(".worktrees/graph").exists());
    assert!(!s.repo().join(".mdkg").exists());
}

/// How many times the common info/exclude holds the `/.worktrees/` line.
fn excluded_worktrees(s: &Scratch) -> usize {
    fs::read_to_string(s.repo().join(".git/info/exclude"))
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "/.worktrees/")
        .count()
}

/// An existing tracked `.gitignore` entry for `.worktrees/` is left exactly
/// as it is in ref mode, and nothing is added beside it.
#[test]
fn an_existing_gitignore_entry_for_worktrees_is_left_as_it_is() {
    let s = Scratch::new();
    s.ref_mode();
    let text = "target\n.worktrees/";
    fs::write(s.repo().join(".gitignore"), text).expect("gitignore");
    s.git(&["add", ".gitignore"]);
    s.git(&["commit", "-q", "-m", "ignore"]);
    worker_with_mail(&s);
    assert!(replied(&s.up("w")));
    assert!(s.repo().join(".worktrees/w").is_dir());
    assert_eq!(
        fs::read_to_string(s.repo().join(".gitignore")).expect("read"),
        text
    );
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    assert_eq!(excluded_worktrees(&s), 0);
}

/// A tracked `.gitignore` negation outranks info/exclude, so in ref mode a
/// worker's worktree that git would still show is refused before it's
/// made, and the tracked file is left alone.
#[test]
fn a_gitignore_negation_of_worktrees_refuses_the_worktree() {
    let s = Scratch::new();
    s.ref_mode();
    let text = "!/.worktrees/\n";
    fs::write(s.repo().join(".gitignore"), text).expect("gitignore");
    s.git(&["add", ".gitignore"]);
    s.git(&["commit", "-q", "-m", "negation"]);
    worker_with_mail(&s);
    let (code, events, err) = s.try_up("w");
    let all = format!("{events:?}{err}");
    assert!(all.contains("install.unmergeable"), "{code}: {all}");
    assert!(all.contains("re-includes"), "{all}");
    assert!(!s.repo().join(".worktrees/w").exists(), "{all}");
    assert_eq!(
        fs::read_to_string(s.repo().join(".gitignore")).expect("read"),
        text
    );
    assert_eq!(s.git(&["status", "--porcelain"]), "");
}

/// The launcher run from a linked checkout whose `.gitignore` already
/// ignores `.worktrees/` still asks git in the primary checkout, where the
/// worker's worktree is made: it's excluded there, and nothing shows.
#[test]
fn a_worker_started_from_a_linked_checkout_is_excluded_in_the_primary() {
    let s = Scratch::new();
    s.ref_mode();
    let linked = s.0.join("linked");
    s.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "side",
        &linked.to_string_lossy(),
    ]);
    fs::write(linked.join(".gitignore"), ".worktrees/\n").expect("gitignore");
    let git_linked = |args: &[&str]| {
        let out = s
            .isolated(Command::new("git").arg("-C").arg(&linked).args(args))
            .output()
            .expect("git runs");
        assert!(out.status.success(), "{args:?}");
    };
    git_linked(&["add", ".gitignore"]);
    git_linked(&["commit", "-q", "-m", "ignore on side"]);
    worker_with_mail(&s);
    let (code, events, err) = s.try_up_in(&linked, "w");
    assert_eq!(code, 0, "{events:?}\n{err}");
    assert!(replied(&events), "{events:?}");
    assert!(s.repo().join(".worktrees/w").is_dir());
    assert!(!s.repo().join(".gitignore").exists());
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    assert_eq!(excluded_worktrees(&s), 1);
}

/// C1: an unborn code base refuses a worker's turn with `run.no_base`
/// until the first code commit, then runs.
#[test]
fn an_unborn_code_base_refuses_the_worker_until_the_first_commit() {
    let s = Scratch::new();
    s.ref_mode_with(false);
    worker_with_mail(&s);
    let (code, events, err) = s.try_up("w");
    let all = format!("{events:?}{err}");
    assert!(all.contains("run.no_base"), "{code}: {all}");
    assert!(!s.repo().join(".worktrees/w").exists());
    assert!(
        s.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/agent/w"])
            .is_none()
    );
    s.code_commit();
    let events = s.up("w");
    assert!(replied(&events), "{events:?}");
}

/// G15: `follow: "merge"` in a committed definition runs under `agents up`
/// and follows by notes: the prompt says how far behind mainRef the branch
/// is and that automatic merge is unavailable, nothing is merged, and
/// `agents status` shows the lag. `--unset follow` takes it off.
#[test]
fn follow_merge_is_notes_in_this_release() {
    let s = Scratch::new();
    s.ref_mode();
    let first = s.git(&["rev-parse", "HEAD"]);
    s.git(&["update-ref", "refs/remotes/origin/main", &first]);
    s.git(&["config", "mdkg.mainRef", "origin/main"]);
    let file = s.0.join("w.json");
    fs::write(
        &file,
        r#"{"schema":"mdkg.agent.v1","harness":"claude","role":"worker","worktree":true,"follow":"merge"}"#,
    )
    .expect("definition");
    let (code, out) = s.mdkg(&[
        "agents",
        "add",
        "w",
        "--file",
        file.to_str().expect("utf-8"),
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(s.definition("w").expect("added")["follow"], "merge");
    let (code, out) = s.mdkg(&[
        "--as",
        "orchestrator",
        "msg",
        "send",
        "--to",
        "w",
        "--kind",
        "note",
        "--text",
        "one",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let events = s.up("w");
    assert!(replied(&events), "{events:?}");
    // Upstream moves on (as a fetch would move origin/main).
    fs::write(s.repo().join("upstream.rs"), "// upstream\n").expect("w");
    s.git(&["add", "upstream.rs"]);
    s.git(&["commit", "-q", "-m", "upstream"]);
    let upstream = s.git(&["rev-parse", "HEAD"]);
    s.git(&["update-ref", "refs/remotes/origin/main", &upstream]);
    let (code, status) = s.mdkg(&["agents", "status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let w = status["data"]["agents"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["name"] == "w"))
        .cloned()
        .expect("w in status");
    assert_eq!(
        w["code_base"]["main_ref"], "refs/remotes/origin/main",
        "{w}"
    );
    assert_eq!(w["code_base"]["behind"], 1, "{w}");
    // And in the text a person reads.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    s.isolated(&mut cmd)
        .current_dir(s.repo())
        .args(["agents", "status"]);
    let text = String::from_utf8_lossy(&cmd.output().expect("status").stdout).into_owned();
    assert!(
        text.contains("  code base: 0 ahead, 1 behind refs/remotes/origin/main"),
        "{text}"
    );
    let (code, out) = s.mdkg(&[
        "--as",
        "orchestrator",
        "msg",
        "send",
        "--to",
        "w",
        "--kind",
        "note",
        "--text",
        "two",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let head = s.git(&["-C", ".worktrees/w", "rev-parse", "HEAD"]);
    let events = s.up("w");
    assert!(replied(&events), "{events:?}");
    let prompt = fs::read_to_string(s.repo().join(".worktrees/w/claude.prompt")).expect("prompt");
    assert!(
        prompt.contains(
            "your branch is 1 commit behind origin/main and 0 ahead; merge it when it suits \
             the work (`git merge 'refs/remotes/origin/main'`)"
        ),
        "{prompt}"
    );
    assert!(
        prompt.contains("is not available in this release"),
        "{prompt}"
    );
    // Nothing merged, and origin/main and trunk are as they were.
    assert_eq!(s.git(&["-C", ".worktrees/w", "rev-parse", "HEAD"]), head);
    assert_eq!(s.git(&["rev-parse", "refs/remotes/origin/main"]), upstream);
    assert_eq!(s.git(&["rev-parse", "trunk"]), upstream);
    // The setting can be taken off.
    let (code, out) = s.mdkg(&["agents", "edit", "w", "--unset", "follow", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        s.definition("w")
            .expect("still there")
            .get("follow")
            .is_none()
    );
}

impl Scratch {
    /// `mdkg <args>` as if from inside a launcher turn (the turn's mark set).
    fn in_turn(&self, args: &[&str]) -> (i32, Value) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        self.isolated(&mut cmd)
            .current_dir(self.repo())
            .env(mdkg_ops::caller::TURN_MARK, "fixture-turn")
            .args(args)
            .arg("--json");
        let out = cmd.output().expect("mdkg runs");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "mdkg {args:?} printed no JSON ({e}): {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), json)
    }

    /// Commit `text` as `.mdkg/agents/<name>.json` straight onto the graph
    /// ref, as another clone's push would.
    fn commit_on_graph_ref(&self, name: &str, text: &str) {
        let index = self.0.join("graph-index");
        let git = |args: &[&str], stdin: Option<&str>| -> String {
            use std::io::Write;
            let mut cmd = Command::new("git");
            self.isolated(&mut cmd)
                .arg("-C")
                .arg(self.repo())
                .args(args)
                .env("GIT_INDEX_FILE", &index)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut child = cmd.spawn().expect("git runs");
            if let Some(text) = stdin {
                child
                    .stdin
                    .take()
                    .expect("stdin")
                    .write_all(text.as_bytes())
                    .expect("write");
            }
            let out = child.wait_with_output().expect("git waits");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let blob = git(&["hash-object", "-w", "--stdin"], Some(text));
        git(&["read-tree", GRAPH], None);
        let path = format!(".mdkg/agents/{name}.json");
        git(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},{path}"),
            ],
            None,
        );
        let tree = git(&["write-tree"], None);
        let commit = git(
            &[
                "commit-tree",
                &tree,
                "-p",
                GRAPH,
                "-m",
                "outside definition",
            ],
            None,
        );
        git(&["update-ref", GRAPH, &commit], None);
        fs::remove_file(&index).ok();
    }
}

#[test]
fn in_turn_definition_writes_compare_against_the_graph_ref() {
    let s = Scratch::new();
    s.ref_mode();
    // A bare add changes no authority field: it publishes.
    let (code, out) = s.in_turn(&[
        "agents",
        "add",
        "w9",
        "--harness",
        "claude",
        "--role",
        "worker",
    ]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(s.definition("w9").expect("published")["role"], "worker");
    // So does an ordinary edit.
    let (code, out) = s.in_turn(&["agents", "edit", "w9", "--model", "sonnet"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(s.definition("w9").expect("still there")["model"], "sonnet");
    // An authority field is still refused, on add and on edit, and
    // nothing is published.
    let tip = s.git(&["rev-parse", GRAPH]);
    let refused = |args: &[&str]| {
        let (code, out) = s.in_turn(args);
        assert_ne!(code, 0, "{out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "authority.field_in_turn",
            "{out}"
        );
        assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
    };
    refused(&[
        "agents",
        "add",
        "w10",
        "--harness",
        "codex",
        "--role",
        "worker",
        "--policy",
        r#"{"env":{"inherit":true}}"#,
    ]);
    refused(&[
        "agents",
        "edit",
        "w9",
        "--policy",
        r#"{"env":{"inherit":true}}"#,
    ]);
    assert!(s.definition("w10").is_none());
    // Codex has native sandbox and approvals overrides: an add without
    // them publishes; setting either is refused.
    let (code, out) = s.in_turn(&[
        "agents",
        "add",
        "c9",
        "--harness",
        "codex",
        "--role",
        "worker",
    ]);
    assert_eq!(code, 0, "{out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    for (flag, value) in [("--sandbox", "read-only"), ("--approvals", "on-request")] {
        let (code, out) = s.in_turn(&["agents", "edit", "c9", flag, value]);
        assert_ne!(code, 0, "{out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "authority.field_in_turn",
            "{out}"
        );
        assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
    }
    // No checkout changed.
    assert!(!s.repo().join(".mdkg").exists());
    assert!(s.git(&["status", "--porcelain"]).is_empty());
}

#[test]
fn an_unreadable_graph_ref_definition_is_reported_as_itself_in_a_turn() {
    let s = Scratch::new();
    s.ref_mode();
    s.commit_on_graph_ref("broken", "{ not json");
    let tip = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.in_turn(&[
        "agents",
        "add",
        "w9",
        "--harness",
        "claude",
        "--role",
        "worker",
    ]);
    assert_ne!(code, 0, "{out}");
    let codes: Vec<&str> = out["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(!codes.is_empty(), "{out}");
    assert!(!codes.contains(&"authority.field_in_turn"), "{out}");
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
    assert!(s.definition("w9").is_none());
    // The turn gets the error a person gets for the same add, the broken
    // definition named, not a disguised authority refusal.
    let (code, person) = s.mdkg(&[
        "agents",
        "add",
        "w9",
        "--harness",
        "claude",
        "--role",
        "worker",
        "--json",
    ]);
    assert_ne!(code, 0, "{person}");
    assert_eq!(
        out["diagnostics"][0]["code"],
        person["diagnostics"][0]["code"]
    );
    assert_eq!(
        out["diagnostics"][0]["code"], "graph.authority_invalid",
        "{out}"
    );
}
