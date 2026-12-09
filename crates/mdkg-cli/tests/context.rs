//! `mdkg context`: the session context's pins, read from the committed graph
//! against a recorded golden render, the AGENTS.md block, and doctor's check,
//! in checkout and graph-ref mode. The interfaces' parity is the dispatcher's
//! shared coverage (contract, mcp, serve). Disposable repositories and homes
//! only.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

mod common;

const A: &str = "dec-01920f4d-0000-7000-8000-0000000000a1";
const B: &str = "dec-01920f4d-0000-7000-8000-0000000000a2";
const C: &str = "dec-01920f4d-0000-7000-8000-0000000000a3";

/// The render of A pinned by a person and B by an agent at [`NOON`],
/// recorded: every read and the AGENTS.md block are these bytes.
const GOLDEN: &str = include_str!("context-golden.md");

/// The agent that `worker`'s committed definition reports to: it records
/// a person's ruling.
const LEAD: &str = "lead";

/// 2026-11-24T12:00:00Z, and the first millisecond of 2026-11-26.
const NOON: &str = "1795521600000";
const TWO_DAYS_ON: &str = "1795651200000";

struct Repo {
    dir: common::temp::Root,
}

impl Drop for Repo {
    fn drop(&mut self) {
        self.dir.cleanup();
    }
}

impl Repo {
    /// A checkout-mode graph with three accepted decisions, the AGENTS.md
    /// projection on, and AGENTS.md holding the project's own words; all
    /// committed.
    fn new() -> Self {
        let dir = common::temp::dir("mdkg-context").canonical();
        fs::create_dir_all(dir.join("home")).expect("home");
        fs::create_dir_all(dir.join("repo")).expect("repo");
        let r = Self { dir };
        common::test_git::init(&r.repo(), "main");
        r.git(&["config", "user.name", "Context Test"]);
        r.git(&["config", "user.email", "context@example.invalid"]);
        fs::write(
            r.repo().join("AGENTS.md"),
            "# Guide\n\nThe project's own words.\n",
        )
        .expect("agents");
        r.git(&["add", "-A"]);
        r.git(&["commit", "-q", "-m", "code"]);
        let (code, out) = r.mdkg(&["init", "--json"]);
        assert_eq!(code, 0, "{out}");
        let design = r.repo().join(".mdkg/design");
        fs::create_dir_all(&design).expect("design");
        for (id, title) in [(A, "Rule one"), (B, "Tonight's budget"), (C, "Rule three")] {
            fs::write(
                design.join(format!("{id}.md")),
                dec(id, title, "accepted", None),
            )
            .expect("dec");
        }
        fs::create_dir_all(r.repo().join(".mdkg/agents")).expect("agents");
        fs::write(r.repo().join(".mdkg/agents/worker.json"), worker()).expect("worker");
        r.git(&["add", "-A"]);
        r.git(&["commit", "-q", "-m", "graph"]);
        let (code, out) = r.mdkg(&["config", "set", "projections", r#"["agents-md"]"#, "--json"]);
        assert_eq!(code, 0, "{out}");
        r
    }

    fn repo(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn isolated<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        let home = self.dir.join("home");
        common::without_launcher_env(cmd)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("MDKG_NOW_MS", NOON)
            .env_remove("MDKG_ACTOR")
            .env_remove("MDKG_MAIN_REF")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self
            .isolated(Command::new("git").arg("-C").arg(self.repo()).args(args))
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn run_in(&self, dir: &Path, args: &[&str], vars: &[(&str, &str)]) -> (i32, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        self.isolated(&mut cmd).current_dir(dir).args(args);
        for (k, v) in vars {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("mdkg runs");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8(out.stdout).expect("utf-8"),
        )
    }

    fn mdkg(&self, args: &[&str]) -> (i32, Value) {
        let (code, out) = self.run_in(&self.repo(), args, &[]);
        (code, serde_json::from_str(&out).unwrap_or(Value::Null))
    }

    /// A pin: a person's recorded by their coordinator with their words,
    /// an agent's by itself.
    fn pin(&self, id: &str, by: &str, lifetime: &[&str]) -> (i32, Value) {
        self.pin_in(&self.repo(), id, by, lifetime)
    }

    fn pin_in(&self, dir: &Path, id: &str, by: &str, lifetime: &[&str]) -> (i32, Value) {
        let mut args = vec!["context", "pin", id, "--by", by];
        if by.starts_with("human:") {
            args.extend(["--as", LEAD, "--ruling", "Keep it."]);
        } else {
            args.extend(["--as", by]);
        }
        args.extend_from_slice(lifetime);
        args.push("--json");
        let (code, out) = self.run_in(dir, &args, &[]);
        (code, serde_json::from_str(&out).unwrap_or(Value::Null))
    }

    /// Everything a refusal must leave as it was: HEAD, the working tree's
    /// status, the config, AGENTS.md, and every coordinator store file
    /// (none, in a fresh clone).
    fn state_in(&self, dir: &Path) -> (String, String, Vec<u8>, Vec<u8>, Vec<PathBuf>) {
        let git = |args: &[&str]| {
            let out = self
                .isolated(Command::new("git").arg("-C").arg(dir).args(args))
                .output()
                .expect("git runs");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        (
            git(&["rev-parse", "HEAD"]),
            git(&["status", "--porcelain"]),
            fs::read(dir.join(".mdkg/config.json")).expect("config"),
            fs::read(dir.join("AGENTS.md")).expect("agents"),
            stores(dir),
        )
    }

    /// A clone of the repository, its AGENTS.md committed first: a fresh
    /// `.git`, with no coordinator store.
    fn clone(&self) -> PathBuf {
        self.git(&["add", "AGENTS.md"]);
        self.git(&["commit", "-q", "-m", "agents", "--allow-empty"]);
        let clone = self.dir.join("clone");
        self.git(&["clone", "-q", ".", clone.to_str().expect("utf-8")]);
        common::test_git::set_identity(&clone);
        clone
    }

    fn block(dir: &Path) -> String {
        let text = fs::read_to_string(dir.join("AGENTS.md")).expect("AGENTS.md");
        let start = "<!-- mdkg:context:start -->\n";
        let s = text.find(start).expect("a block") + start.len();
        let e = text.find("<!-- mdkg:context:end -->").expect("an end");
        text[s..e].to_owned()
    }
}

/// A committed agent definition that reports to [`LEAD`].
fn worker() -> String {
    serde_json::json!({
        "schema": "mdkg.agent.v1",
        "harness": "codex",
        "role": "worker",
        "reports_to": LEAD,
        "mode": "auto"
    })
    .to_string()
}

/// The coordinator store's files under `dir`'s git folder.
fn stores(dir: &Path) -> Vec<PathBuf> {
    walk(&dir.join(".git"))
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("sqlite"))
        .collect()
}

fn dec(id: &str, title: &str, status: &str, supersedes: Option<&str>) -> String {
    let supersedes = supersedes.map_or(String::new(), |s| format!("supersedes: {s}\n"));
    format!(
        "---\nid: {id}\ntype: dec\ntitle: {title}\nstatus: {status}\n{supersedes}created: \
         2026-11-20\nupdated: 2026-11-20\n---\n# Overview\n\nWords.\n"
    )
}

/// A fresh clone reads the recorded golden bytes, as text and JSON, read-only
/// or not, and AGENTS.md's committed block holds them; the read-only read
/// opens no store and starts no process.
#[test]
fn a_fresh_clone_reads_the_recorded_golden_bytes() {
    let r = Repo::new();
    assert_eq!(r.pin(A, "human:alice", &["--permanent"]).0, 0);
    let (code, out) = r.pin(B, "orchestrator", &["--until", "2026-11-25"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["agents_md"]["action"], "updated", "{out}");
    assert_eq!(out["data"]["text"], GOLDEN, "{out}");
    let clone = r.clone();
    let tally = r.dir.join("spawn.tally");
    fs::write(&tally, b"").expect("tally");
    let tally_var = tally.to_str().expect("utf-8");
    let (code, read_only) = r.run_in(
        &clone,
        &["context", "show", "--read-only"],
        &[("MDKG_SPAWN_TALLY", tally_var)],
    );
    assert_eq!(code, 0);
    assert_eq!(fs::read(&tally).expect("tally"), b"", "a process started");
    assert_eq!(stores(&clone), Vec::<PathBuf>::new(), "a store was made");
    assert_eq!(read_only, GOLDEN);
    assert_eq!(Repo::block(&clone), GOLDEN);
    let (code, text) = r.run_in(&clone, &["context", "show"], &[]);
    assert_eq!((code, text.as_str()), (0, GOLDEN));
    let (code, json) = r.run_in(&clone, &["context", "show", "--json"], &[]);
    assert_eq!(code, 0);
    let json: Value = serde_json::from_str(&json).expect("envelope");
    assert_eq!(json["data"]["text"], GOLDEN);
}

/// The read and a pin see the committed graph only: a title edited but not
/// committed doesn't change the render, a node not committed can't be pinned,
/// and a node linked in from outside the graph is never read.
#[test]
fn only_the_committed_graph_is_read() {
    let r = Repo::new();
    assert_eq!(r.pin(A, "human:alice", &["--permanent"]).0, 0);
    let path = r.repo().join(format!(".mdkg/design/{A}.md"));
    fs::write(&path, dec(A, "Rule one, edited", "accepted", None)).expect("edit");
    let (_, text) = r.run_in(&r.repo(), &["context", "show"], &[]);
    assert!(
        text.contains("· Rule one\n") && !text.contains("edited"),
        "{text}"
    );

    let fresh = "dec-01920f4d-0000-7000-8000-0000000000a5";
    fs::write(
        r.repo().join(format!(".mdkg/design/{fresh}.md")),
        dec(fresh, "Not committed", "accepted", None),
    )
    .expect("fresh");
    let outside = r.dir.join("outside");
    fs::create_dir_all(&outside).expect("outside");
    let linked = "dec-01920f4d-0000-7000-8000-0000000000a6";
    fs::write(
        outside.join(format!("{linked}.md")),
        dec(linked, "Another graph's", "accepted", None),
    )
    .expect("outside node");
    std::os::unix::fs::symlink(&outside, r.repo().join(".mdkg/design/linked")).expect("link");
    for id in [fresh, linked] {
        let (code, out) = r.pin(id, "orchestrator", &["--permanent"]);
        assert_ne!(code, 0, "{out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "context.foreign_pin",
            "{out}"
        );
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// A one-night pin is gone from the read at the next midnight (UTC) after
/// its `until` day.
#[test]
fn a_one_night_pin_disappears_at_its_boundary() {
    let r = Repo::new();
    assert_eq!(r.pin(B, "human:alice", &["--until", "2026-11-25"]).0, 0);
    let (_, tonight) = r.run_in(&r.repo(), &["context", "show"], &[]);
    assert!(tonight.contains(B), "{tonight}");
    let (code, later) = r.run_in(
        &r.repo(),
        &["context", "show"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    assert_eq!(code, 0);
    assert!(!later.contains(B), "{later}");
    assert!(later.ends_with("\nNo pins are in force.\n"), "{later}");
}

/// Every refusal is decided before anything is opened: from a fresh clone, no
/// commit, no changed file, the config and AGENTS.md byte for byte, and no
/// coordinator store made.
#[test]
fn pin_refusals_write_nothing_and_make_no_store() {
    let r = Repo::new();
    assert_eq!(r.pin(A, "human:alice", &["--permanent"]).0, 0);
    let (code, out) = r.mdkg(&[
        "config",
        "set",
        "context.session.max_bytes",
        "1024",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let long = "rule-01920f4d-0000-7000-8000-0000000000b1";
    fs::create_dir_all(r.repo().join(".mdkg/core")).expect("core");
    fs::write(
        r.repo().join(format!(".mdkg/core/{long}.md")),
        format!(
            "---\nid: {long}\ntype: rule\ntitle: {}\ncreated: 2026-11-20\nupdated: \
             2026-11-20\n---\n# Rule\n\nText.\n",
            "a long practice ".repeat(50).trim_end()
        ),
    )
    .expect("long rule");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "long rule"]);
    let clone = r.clone();
    let before = r.state_in(&clone);
    assert!(before.4.is_empty(), "the clone has a store: {:?}", before.4);
    let person = |extra: &[&'static str]| {
        let mut args = vec![B, "--by", "human:alice", "--permanent"];
        args.extend_from_slice(extra);
        args
    };
    for (args, code) in [
        (vec![B, "--by", "orchestrator"], "context.no_lifetime"),
        (
            vec![
                B,
                "--by",
                "orchestrator",
                "--permanent",
                "--until",
                "2026-11-30",
            ],
            "context.no_lifetime",
        ),
        (
            vec![B, "--by", "orchestrator", "--until", "2026-11-23"],
            "context.past_until",
        ),
        (
            vec![
                "dec-01920f4d-0000-7000-8000-000000000099",
                "--by",
                "orchestrator",
                "--permanent",
            ],
            "context.foreign_pin",
        ),
        (
            vec!["other:dec-1", "--by", "orchestrator", "--permanent"],
            "context.foreign_pin",
        ),
        (
            vec![long, "--by", "orchestrator", "--permanent"],
            "context.over_limit",
        ),
        (person(&[]), "context.not_ruled"),
        (person(&["--as", LEAD]), "context.not_ruled"),
        (
            person(&["--as", "worker", "--ruling", "Keep it."]),
            "context.not_ruled",
        ),
        (person(&["--as", "human:alice"]), "msg.human_actor"),
    ] {
        let mut full = vec!["context", "pin"];
        full.extend(args.iter().copied());
        full.push("--json");
        let (exit, out) = r.run_in(&clone, &full, &[]);
        let out: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
        assert_ne!(exit, 0, "{args:?}: {out}");
        assert_eq!(out["diagnostics"][0]["code"], code, "{args:?}: {out}");
        assert_eq!(r.state_in(&clone), before, "{args:?} wrote something");
    }
}

/// The pins change only through `context pin` and `unpin`. A worker's
/// `config set` of a person's pin, and `config unset` of the pins, are
/// refused before anything is opened; a person's pin is unpinned only by
/// their coordinator, outside every turn, with their words, and pinned
/// likewise.
#[test]
fn pins_change_only_by_pin_and_unpin_and_a_person_s_only_as_their_ruling() {
    let r = Repo::new();
    assert_eq!(r.pin(A, "human:alice", &["--permanent"]).0, 0);
    let clone = r.clone();
    let before = r.state_in(&clone);
    let forged = format!(
        r#"[{{"id": "{B}", "by": "human:alice", "since": "2026-11-24", "permanent": true}}]"#
    );
    for args in [
        vec!["config", "set", "context.session.pins", forged.as_str()],
        vec!["config", "set", "context.session", r#"{"max_bytes": 2048}"#],
        vec!["config", "unset", "context.session.pins"],
        vec!["config", "unset", "context"],
    ] {
        let mut full = args.clone();
        full.extend(["--as", "worker", "--json"]);
        let (exit, out) = r.run_in(&clone, &full, &[]);
        let out: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
        assert_ne!(exit, 0, "{args:?}: {out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "context.pins_by_command",
            "{args:?}: {out}"
        );
        assert_eq!(r.state_in(&clone), before, "{args:?} wrote something");
    }

    let files = |r: &Repo| {
        let (head, status, config, agents, _) = r.state_in(&r.repo());
        (head, status, config, agents)
    };
    let kept = files(&r);
    let turn = [("MDKG_RUN_TURN", "t-1")];
    for (args, vars) in [
        (vec!["--as", LEAD, "--ruling", "Drop it."], &turn[..]),
        (vec!["--as", "worker", "--ruling", "Drop it."], &[][..]),
        (vec!["--as", LEAD], &[][..]),
    ] {
        let mut full = vec!["context", "unpin", A];
        full.extend(args.iter().copied());
        full.push("--json");
        let (exit, out) = r.run_in(&r.repo(), &full, vars);
        let out: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
        assert_ne!(exit, 0, "{args:?}: {out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "context.not_ruled",
            "{args:?}: {out}"
        );
        assert_eq!(files(&r), kept, "{args:?} wrote something");
    }
    // An agent's pin over a person's replaces their ruling: refused too.
    let (exit, out) = r.pin(A, "orchestrator", &["--permanent"]);
    assert_ne!(exit, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "context.not_ruled", "{out}");
    assert_eq!(files(&r), kept);
    let pin_in_a_turn = [
        "context",
        "pin",
        B,
        "--by",
        "human:alice",
        "--permanent",
        "--as",
        LEAD,
        "--ruling",
        "Keep it.",
        "--json",
    ];
    let (exit, out) = r.run_in(&r.repo(), &pin_in_a_turn, &turn);
    assert_ne!(exit, 0, "{out}");
    assert!(out.contains("context.not_ruled"), "{out}");
    assert_eq!(files(&r), kept);

    let (code, out) = r.mdkg(&[
        "context", "unpin", A, "--as", LEAD, "--ruling", "Drop it.", "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["pin"]["id"], A, "{out}");
    let message = r.git(&["log", "-1", "--format=%B"]);
    assert!(message.contains("Ruling: Drop it."), "{message}");
}

/// An unpin of a pin already gone changes nothing and still rewrites the
/// block, so a retry after a failed block write finishes it; a broken block
/// refuses the change before the config is committed.
#[test]
fn unpin_is_idempotent_and_a_broken_block_refuses_first() {
    let r = Repo::new();
    assert_eq!(r.pin(A, "human:alice", &["--permanent"]).0, 0);
    assert_eq!(r.pin(C, "orchestrator", &["--permanent"]).0, 0);
    let path = r.repo().join("AGENTS.md");
    let good = fs::read_to_string(&path).expect("agents");
    fs::write(&path, format!("{good}<!-- mdkg:context:start -->\n")).expect("break");
    let head = r.git(&["rev-parse", "HEAD"]);
    let (code, out) = r.mdkg(&["context", "unpin", C, "--json"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "context.bad_block", "{out}");
    assert_eq!(
        r.git(&["rev-parse", "HEAD"]),
        head,
        "committed before refusing"
    );
    // The block written by hand as it was, less C: the retry finds C gone.
    fs::write(&path, &good).expect("fix");
    assert_eq!(r.mdkg(&["context", "unpin", C, "--json"]).0, 0);
    fs::write(&path, &good).expect("the stale block back");
    let (code, out) = r.mdkg(&["context", "unpin", C, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["pin"], Value::Null, "{out}");
    assert_eq!(out["data"]["config"], Value::Null, "{out}");
    assert_eq!(out["data"]["agents_md"]["action"], "updated", "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "context.not_pinned", "{out}");
    let block = Repo::block(&r.repo());
    assert!(!block.contains(C) && block.contains(A), "{block}");
}

/// Pin and unpin rewrite AGENTS.md's block in place, keep every other byte,
/// change nothing the second time, and doctor reports a hand edit.
#[test]
fn the_block_is_rewritten_in_place_and_doctor_reports_a_hand_edit() {
    let r = Repo::new();
    assert_eq!(r.pin(A, "human:alice", &["--permanent"]).0, 0);
    let path = r.repo().join("AGENTS.md");
    let once = fs::read_to_string(&path).expect("agents");
    assert!(
        once.starts_with("# Guide\n\nThe project's own words.\n\n<!-- mdkg:context:start -->\n")
    );
    let (code, again) = r.pin(A, "human:alice", &["--permanent"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["config"], Value::Null, "{again}");
    assert_eq!(again["data"]["agents_md"]["action"], "unchanged");
    assert_eq!(fs::read_to_string(&path).expect("agents"), once);
    fs::write(&path, format!("{once}Words after the block.\n")).expect("append");
    assert_eq!(r.pin(C, "orchestrator", &["--permanent"]).0, 0);
    let twice = fs::read_to_string(&path).expect("agents");
    assert!(twice.ends_with("<!-- mdkg:context:end -->\nWords after the block.\n"));
    assert!(twice.contains(C));
    let context_check = |r: &Repo| {
        let (_, out) = r.mdkg(&["doctor", "--json"]);
        out["data"]["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|c| c["name"] == "context")
            .cloned()
            .expect("a context check")
    };
    assert_eq!(context_check(&r)["status"], "ok");
    fs::write(&path, twice.replace("Rule one", "Rule won")).expect("hand edit");
    let edited = context_check(&r);
    assert_eq!(edited["status"], "warning", "{edited}");
    assert!(
        edited["summary"]
            .as_str()
            .expect("summary")
            .contains("isn't the render")
    );
    let (code, out) = r.mdkg(&["context", "unpin", C, "--json"]);
    assert_eq!(code, 0, "{out}");
    let after = fs::read_to_string(&path).expect("agents");
    assert!(!after.contains(C) && after.contains("Rule one"));
    assert_eq!(context_check(&r)["status"], "ok");
}

/// Doctor fails on a stale pin, here a decision superseded after it was
/// pinned; the read renders it as one warning line.
#[test]
fn doctor_fails_on_a_stale_pin() {
    let r = Repo::new();
    assert_eq!(r.pin(A, "human:alice", &["--permanent"]).0, 0);
    let successor = "dec-01920f4d-0000-7000-8000-0000000000a4";
    fs::write(
        r.repo().join(format!(".mdkg/design/{successor}.md")),
        dec(successor, "Rule one, again", "accepted", Some(A)),
    )
    .expect("successor");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "supersede"]);
    let (code, out) = r.mdkg(&["doctor", "--json"]);
    assert_ne!(code, 0, "{out}");
    let check = out["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "context")
        .cloned()
        .expect("a context check");
    assert_eq!(check["status"], "error", "{check}");
    let (_, show) = r.mdkg(&["context", "show", "--json"]);
    assert_eq!(
        show["diagnostics"][0]["code"], "context.stale_pin",
        "{show}"
    );
    let text = show["data"]["text"].as_str().expect("text");
    assert!(
        text.contains(&format!("- 2026-11-24 · {A} · superseded: `")),
        "{text}"
    );
    assert!(!text.contains("### Rulings"), "{text}");
}

/// With no `context` key there's no output, doctor skips the check, and
/// AGENTS.md is left byte for byte.
#[test]
fn no_context_key_means_no_output_and_agents_md_unchanged() {
    let r = Repo::new();
    // Doctor opens the store; the files are what must stay.
    let files = |r: &Repo| {
        let (head, status, config, agents, _) = r.state_in(&r.repo());
        (head, status, config, agents)
    };
    let before = files(&r);
    let (code, text) = r.run_in(&r.repo(), &["context", "show"], &[]);
    assert_eq!((code, text.as_str()), (0, ""));
    let (_, json) = r.mdkg(&["context", "show", "--json"]);
    assert_eq!(json["data"]["configured"], false, "{json}");
    let (_, out) = r.mdkg(&["doctor", "--json"]);
    let check = out["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "context")
        .cloned()
        .expect("a context check");
    assert_eq!(check["status"], "skip", "{check}");
    assert_eq!(files(&r), before);
}

/// The graph ref of [`ref_mode_repo`].
const GRAPH: &str = "refs/heads/mdkg-graph";

/// A graph-ref clone with A and B accepted on its graph ref, the AGENTS.md
/// projection on, and the project's own AGENTS.md in its checkout.
fn ref_mode_repo() -> Repo {
    let dir = common::temp::dir("mdkg-context-ref").canonical();
    fs::create_dir_all(dir.join("home")).expect("home");
    fs::create_dir_all(dir.join("repo")).expect("repo");
    let r = Repo { dir };
    common::test_git::init(&r.repo(), "trunk");
    r.git(&["config", "user.name", "Context Test"]);
    r.git(&["config", "user.email", "context@example.invalid"]);
    fs::write(
        r.repo().join("AGENTS.md"),
        "# Guide\n\nThe project's own words.\n",
    )
    .expect("agents");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "code"]);
    r.git(&["config", "mdkg.graph.ref", GRAPH]);
    let (code, out) = r.mdkg(&["init", "--work", "shared", "--json"]);
    assert_eq!(code, 0, "{out}");
    for (id, title) in [(A, "Rule one"), (B, "Tonight's budget")] {
        put_on_graph(
            &r,
            &format!(".mdkg/design/{id}.md"),
            &dec(id, title, "accepted", None),
        );
    }
    let (code, out) = r.mdkg(&["config", "set", "projections", r#"["agents-md"]"#, "--json"]);
    assert_eq!(code, 0, "{out}");
    r
}

/// Commits `body` at `rel` onto the graph ref, as a sync from another
/// clone would.
fn put_on_graph(r: &Repo, rel: &str, body: &str) {
    let git_in = |index: Option<&Path>, args: &[&str], input: Option<&str>| {
        use std::io::Write as _;
        let mut cmd = Command::new("git");
        r.isolated(&mut cmd).arg("-C").arg(r.repo()).args(args);
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        let mut child = cmd
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("git");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(input.unwrap_or_default().as_bytes())
            .expect("stdin");
        drop(stdin);
        let out = child.wait_with_output().expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let blob = git_in(None, &["hash-object", "-w", "--stdin"], Some(body));
    let tip = r.git(&["rev-parse", GRAPH]);
    let index = r.dir.join("graph-index");
    git_in(Some(&index), &["read-tree", &tip], None);
    let entry = format!("100644,{blob},{rel}");
    git_in(
        Some(&index),
        &["update-index", "--add", "--cacheinfo", &entry],
        None,
    );
    let tree = git_in(Some(&index), &["write-tree"], None);
    let commit = r.git(&["commit-tree", &tree, "-p", &tip, "-m", "sync"]);
    r.git(&["update-ref", GRAPH, &commit, &tip]);
}

fn context_check(r: &Repo) -> Value {
    let (_, out) = r.mdkg(&["doctor", "--json"]);
    out["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "context")
        .cloned()
        .expect("a context check")
}

/// In graph-ref mode a pin is published on the graph ref and projected into
/// the checkout's AGENTS.md; doctor judges the pins at the graph ref, so a
/// pin superseded there fails it; and a linked host bound at the tip reads
/// the context there in-process, starting no git.
#[test]
fn graph_ref_mode_judges_and_reads_the_pins_at_the_graph_ref() {
    use mdkg_api::{Caller, Kernel, Mode, OpenOptions, Options, Request};
    let r = ref_mode_repo();
    let (code, out) = r.pin(A, "orchestrator", &["--permanent"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["config"]["graph_ref"], GRAPH, "{out}");
    assert_eq!(out["data"]["agents_md"]["action"], "updated", "{out}");
    assert!(Repo::block(&r.repo()).contains(&format!("{A} · permanent · Rule one")));
    assert_eq!(context_check(&r)["status"], "ok");

    let successor = "dec-01920f4d-0000-7000-8000-0000000000a4";
    put_on_graph(
        &r,
        &format!(".mdkg/design/{successor}.md"),
        &dec(successor, "Rule one, again", "accepted", Some(A)),
    );
    let check = context_check(&r);
    assert_eq!(check["status"], "error", "{check}");
    assert!(check["summary"].as_str().expect("summary").contains(A));

    let put_late = "dec-01920f4d-0000-7000-8000-0000000000a5";
    put_on_graph(
        &r,
        &format!(".mdkg/design/{put_late}.md"),
        &dec(put_late, "Late", "accepted", None),
    );
    let mut options = Options::default();
    options.clock = || 1_795_521_600_000;
    let op = mdkg_api::find("context.show").expect("op");
    let graph = Kernel::new(options)
        .open_for(
            &r.repo(),
            OpenOptions::default().read_only(true),
            op,
            &mdkg_api::CallInputs::default(),
        )
        .expect("opens read-only");
    assert_eq!(graph.mode(), Mode::Ref);
    let spawned = mdkg_git::git_runs();
    let _files = graph
        .bind_tip_files()
        .expect("binds")
        .expect("a ref-mode graph");
    let caller = Caller {
        actor: None,
        mark: None,
        ..Caller::this_process()
    };
    let call = graph.call_as(caller, None).expect("call");
    let shown = call.run(
        op.name,
        &Request {
            op: op.name,
            body: serde_json::json!({}),
        },
    );
    assert_eq!(shown.failure, None, "{:?}", shown.diagnostics);
    let text = shown.data.expect("data")["text"]
        .as_str()
        .expect("text")
        .to_owned();
    assert!(text.contains(&format!("{A} · superseded: `")), "{text}");
    assert_eq!(mdkg_git::git_runs(), spawned, "a git process started");
}

/// The AGENTS.md of a project whose session context was written by hand
/// between two sections, with markers placed around it.
const HAND: &str = "# Guide\n\nThe project's own words.\n\n<!-- mdkg:context:start -->\n## \
                    Session context\n\n- 2026-11-20 · written by hand\n<!-- mdkg:context:end \
                    -->\n\n## After\n\nMore words.\n";

/// A repository with the AGENTS.md projection off, so no pin writes the
/// block: B by an agent until 2026-11-25, then C and A by a person, and
/// AGENTS.md as [`HAND`].
fn render_repo() -> Repo {
    let r = Repo::new();
    let (code, out) = r.mdkg(&["config", "set", "projections", "[]", "--json"]);
    assert_eq!(code, 0, "{out}");
    for (id, by, lifetime) in [
        (B, "orchestrator", &["--until", "2026-11-25"][..]),
        (C, "human:alice", &["--permanent"][..]),
        (A, "human:alice", &["--permanent"][..]),
    ] {
        let (code, out) = r.pin(id, by, lifetime);
        assert_eq!(code, 0, "{out}");
        assert_eq!(out["data"]["agents_md"], Value::Null, "{out}");
    }
    fs::write(r.repo().join("AGENTS.md"), HAND).expect("agents");
    r
}

/// [`HAND`] with `inner` between its markers.
fn hand_with(inner: &str) -> String {
    format!(
        "# Guide\n\nThe project's own words.\n\n<!-- mdkg:context:start -->\n{inner}<!-- \
         mdkg:context:end -->\n\n## After\n\nMore words.\n"
    )
}

fn codes(out: &Value) -> Vec<String> {
    out["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| d["code"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// `context render` writes the block between the markers AGENTS.md has, one
/// dated line per pin in force, Rulings then Working practices, each in the
/// pinned order; every byte outside the markers is kept, it starts no
/// process, and a second run changes nothing. It writes even with the
/// AGENTS.md projection off.
#[test]
fn render_writes_the_block_between_the_markers_in_pinned_order() {
    let r = render_repo();
    let tally = r.dir.join("spawn.tally");
    fs::write(&tally, b"").expect("tally");
    let tally_var = tally.to_str().expect("utf-8");
    let (code, out) = r.run_in(
        &r.repo(),
        &["context", "render", "--json"],
        &[("MDKG_SPAWN_TALLY", tally_var)],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(fs::read(&tally).expect("tally"), b"", "a process started");
    let out: Value = serde_json::from_str(&out).expect("envelope");
    assert_eq!(out["data"]["agents_md"]["action"], "updated", "{out}");
    let want = "## Session context\n\nThe rulings and working practices in force, one line \
                each: since · node id · until or permanent · title. Pinned with `mdkg context \
                pin`; live read: `mdkg context show`; a line's node: `mdkg show <node \
                id>`.\n\n### Rulings\n\n- 2026-11-24 · \
                dec-01920f4d-0000-7000-8000-0000000000a3 · permanent · Rule three\n- 2026-11-24 \
                · dec-01920f4d-0000-7000-8000-0000000000a1 · permanent · Rule one\n\n### \
                Working practices\n\n- 2026-11-24 · dec-01920f4d-0000-7000-8000-0000000000a2 · \
                until 2026-11-25 · Tonight's budget\n";
    assert_eq!(out["data"]["text"], want, "{out}");
    let path = r.repo().join("AGENTS.md");
    assert_eq!(fs::read_to_string(&path).expect("agents"), hand_with(want));
    let (code, again) = r.mdkg(&["context", "render", "--json"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["agents_md"]["action"], "unchanged", "{again}");
    assert_eq!(fs::read_to_string(&path).expect("agents"), hand_with(want));
}

/// A pin past its `until` day is left out of the block and reported as
/// expired.
#[test]
fn render_leaves_an_expired_pin_out_and_reports_it() {
    let r = render_repo();
    let (code, out) = r.run_in(
        &r.repo(),
        &["context", "render", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    assert_eq!(code, 0, "{out}");
    let out: Value = serde_json::from_str(&out).expect("envelope");
    let expired: Vec<&Value> = out["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter(|d| d["code"] == "context.expired_pin")
        .collect();
    assert_eq!(expired.len(), 1, "{out}");
    assert!(
        expired[0]["message"].as_str().expect("message").contains(B),
        "{out}"
    );
    let b = out["data"]["pins"]
        .as_array()
        .expect("pins")
        .iter()
        .find(|j| j["pin"]["id"] == B)
        .expect("B judged");
    assert_eq!(b["state"], "expired", "{out}");
    let block = Repo::block(&r.repo());
    assert!(
        !block.contains(B) && block.contains(A) && block.contains(C),
        "{block}"
    );
    assert!(!block.contains("### Working practices"), "{block}");
}

/// `render --check` passes when the block is the render, and fails without
/// writing when it isn't.
#[test]
fn render_check_fails_on_a_different_block_and_writes_nothing() {
    let r = render_repo();
    let path = r.repo().join("AGENTS.md");
    let (code, out) = r.mdkg(&["context", "render", "--check", "--json"]);
    assert_eq!(code, 2, "{out}");
    assert!(
        codes(&out).contains(&"context.block_differs".to_owned()),
        "{out}"
    );
    assert_eq!(fs::read_to_string(&path).expect("agents"), HAND);
    assert_eq!(r.mdkg(&["context", "render", "--json"]).0, 0);
    let (code, out) = r.mdkg(&["context", "render", "--check", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["agents_md"]["action"], "unchanged", "{out}");
    let rendered = fs::read_to_string(&path).expect("agents");
    let edited = rendered.replace("Rule one", "Rule won");
    fs::write(&path, &edited).expect("hand edit");
    let (code, out) = r.mdkg(&["context", "render", "--check", "--json"]);
    assert_ne!(code, 0, "{out}");
    assert!(
        codes(&out).contains(&"context.block_differs".to_owned()),
        "{out}"
    );
    assert_eq!(fs::read_to_string(&path).expect("agents"), edited);
}

/// With no markers, a doubled block, or a rewrite that would change text
/// outside the markers, the render (and its check) refuses and writes
/// nothing.
#[test]
fn render_refuses_without_markers_or_when_outside_text_would_change() {
    let r = render_repo();
    let path = r.repo().join("AGENTS.md");
    let end = "<!-- mdkg:context:end -->";
    for (text, code) in [
        (
            "# Guide\n\nThe project's own words.\n".to_owned(),
            "context.no_block",
        ),
        (
            HAND.replace(&format!("{end}\n"), &format!("{end} words after\n")),
            "context.bad_block",
        ),
        (
            HAND.replace(&format!("{end}\n"), &format!("{end}  \n")),
            "context.bad_block",
        ),
        (format!("{HAND}{end}\n"), "context.bad_block"),
    ] {
        fs::write(&path, &text).expect("agents");
        for check in [false, true] {
            let mut args = vec!["context", "render", "--json"];
            if check {
                args.push("--check");
            }
            let (exit, out) = r.mdkg(&args);
            assert_ne!(exit, 0, "{out}");
            assert_eq!(out["diagnostics"][0]["code"], code, "{out}");
            assert_eq!(fs::read_to_string(&path).expect("agents"), text);
        }
    }
    fs::remove_file(&path).expect("remove");
    let (exit, out) = r.mdkg(&["context", "render", "--json"]);
    assert_ne!(exit, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "context.no_block", "{out}");
    assert!(!path.exists(), "AGENTS.md was created");
}

/// A pin whose node no longer resolves refuses the render, naming it, and
/// nothing is written.
#[test]
fn render_refuses_a_pin_that_no_longer_resolves() {
    let r = render_repo();
    r.git(&["rm", "-q", &format!(".mdkg/design/{C}.md")]);
    r.git(&["commit", "-q", "-m", "drop C"]);
    let path = r.repo().join("AGENTS.md");
    for check in [false, true] {
        let mut args = vec!["context", "render", "--json"];
        if check {
            args.push("--check");
        }
        let (exit, out) = r.mdkg(&args);
        assert_ne!(exit, 0, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "context.stale_pin", "{out}");
        let message = out["diagnostics"][0]["message"].as_str().expect("message");
        assert!(message.contains(C) && !message.contains(A), "{out}");
        assert_eq!(fs::read_to_string(&path).expect("agents"), HAND);
    }
}

/// The lock a block write takes, in the checkout's git folder.
fn lock_file(r: &Repo) -> PathBuf {
    r.repo().join(".git/mdkg-context.lock")
}

/// A refusal and a check take no lock (no file appears in the git folder),
/// and with no `context.session` the markers are still checked while
/// AGENTS.md is left byte for byte.
#[test]
fn render_refusals_and_checks_take_no_lock_and_an_unconfigured_render_checks_markers() {
    let r = render_repo();
    let path = r.repo().join("AGENTS.md");
    fs::write(&path, "# Guide\n\nNo block.\n").expect("agents");
    assert_ne!(r.mdkg(&["context", "render", "--json"]).0, 0);
    fs::write(&path, HAND).expect("agents");
    assert_ne!(r.mdkg(&["context", "render", "--check", "--json"]).0, 0);
    assert!(
        !lock_file(&r).exists(),
        "a refusal or a check took the lock"
    );

    let bare = Repo::new();
    let path = bare.repo().join("AGENTS.md");
    let before = fs::read_to_string(&path).expect("agents");
    let (code, out) = bare.mdkg(&["context", "render", "--json"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "context.no_block", "{out}");
    fs::write(&path, HAND).expect("agents");
    for args in [
        &["context", "render", "--json"][..],
        &["context", "render", "--check", "--json"],
    ] {
        let (code, out) = bare.mdkg(args);
        assert_eq!(code, 0, "{out}");
        assert_eq!(out["data"]["configured"], false, "{out}");
        assert_eq!(fs::read_to_string(&path).expect("agents"), HAND);
    }
    assert_ne!(before, HAND);
}

/// A graph nested in a folder of a project renders into the AGENTS.md in its
/// own folder, and never touches the project's AGENTS.md at the checkout's
/// top; its check reads its own.
#[test]
fn a_nested_graph_renders_only_its_own_agents_md() {
    let dir = common::temp::dir("mdkg-context").canonical();
    fs::create_dir_all(dir.join("home")).expect("home");
    fs::create_dir_all(dir.join("repo/sub")).expect("sub");
    let r = Repo { dir };
    common::test_git::init(&r.repo(), "main");
    r.git(&["config", "user.name", "Context Test"]);
    r.git(&["config", "user.email", "context@example.invalid"]);
    let top = r.repo().join("AGENTS.md");
    fs::write(&top, HAND).expect("top agents");
    fs::write(r.repo().join("sub/README.md"), "Sub.\n").expect("readme");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "code"]);
    let sub = r.repo().join("sub");
    let (code, out) = r.run_in(&sub, &["init", "--json"], &[]);
    assert_eq!(code, 0, "{out}");
    fs::create_dir_all(sub.join(".mdkg/design")).expect("design");
    fs::write(
        sub.join(format!(".mdkg/design/{A}.md")),
        dec(A, "Rule one", "accepted", None),
    )
    .expect("dec");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "graph"]);
    let (code, out) = r.pin_in(&sub, A, "orchestrator", &["--permanent"]);
    assert_eq!(code, 0, "{out}");
    let own = sub.join("AGENTS.md");

    // No markers in its own: refused, the project's left alone.
    for args in [
        &["context", "render", "--json"][..],
        &["context", "render", "--check", "--json"],
    ] {
        let (code, out) = r.run_in(&sub, args, &[]);
        assert_ne!(code, 0, "{out}");
        let out: Value = serde_json::from_str(&out).expect("envelope");
        assert_eq!(out["diagnostics"][0]["code"], "context.no_block", "{out}");
        assert_eq!(fs::read_to_string(&top).expect("top"), HAND);
    }
    fs::write(&own, HAND).expect("own agents");
    let (code, out) = r.run_in(&sub, &["context", "render", "--json"], &[]);
    assert_eq!(code, 0, "{out}");
    let out: Value = serde_json::from_str(&out).expect("envelope");
    assert_eq!(out["data"]["agents_md"]["path"], "sub/AGENTS.md", "{out}");
    assert_eq!(out["data"]["agents_md"]["action"], "updated", "{out}");
    assert!(Repo::block(&sub).contains(A));
    assert_eq!(fs::read_to_string(&top).expect("top"), HAND);
    let (code, out) = r.run_in(&sub, &["context", "render", "--check", "--json"], &[]);
    assert_eq!(code, 0, "{out}");
}

/// Scoped pins commit atomically with `.mdkg/config.json`, stamp generated
/// `.mdkg/context/*.md` files, emit a command hint (never a dead index link
/// or `@import`), restrict `safety` priority to human rulings, and honor
/// canonical scope/priority replacement.
#[test]
fn scoped_pins_atomic_commit_command_hint_and_safety_authority() {
    let r = Repo::new();

    // Non-human actor cannot assign --priority safety; nothing written, no store.
    let clone = r.clone();
    let before = r.state_in(&clone);
    for args in [
        vec![
            "context",
            "pin",
            A,
            "--by",
            "orchestrator",
            "--priority",
            "safety",
            "--permanent",
            "--json",
        ],
        vec![
            "context",
            "pin",
            A,
            "--by",
            "human:alice",
            "--priority",
            "safety",
            "--permanent",
            "--as",
            "worker",
            "--ruling",
            "Try it.",
            "--json",
        ],
        vec![
            "context",
            "pin",
            A,
            "--by",
            "human:alice",
            "--priority",
            "safety",
            "--permanent",
            "--as",
            LEAD,
            "--json",
        ],
    ] {
        let (code, out) = r.run_in(&clone, &args, &[]);
        let out: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
        assert_ne!(code, 0, "{args:?}: {out}");
        assert_eq!(out["diagnostics"][0]["code"], "context.not_ruled", "{out}");
        assert_eq!(r.state_in(&clone), before, "{args:?} mutated state");
    }

    // Pin a normal global pin first, then a safety ruling, then a tag:web-only pin.
    assert_eq!(r.pin(B, "orchestrator", &["--permanent"]).0, 0);
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "human:alice",
        "--priority",
        "safety",
        "--permanent",
        "--as",
        LEAD,
        "--ruling",
        "Safety boundary.",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");

    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        C,
        "--by",
        "orchestrator",
        "--scope",
        "tag:web",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let commit = out["data"]["config"]["commit"].as_str().expect("commit");
    // Config + generated scoped docs landed in ONE atomic Git commit.
    let touched = r.git(&["show", "--name-only", "--format=", commit]);
    assert!(touched.contains(".mdkg/config.json"), "{touched}");
    assert!(touched.contains(".mdkg/context/index.md"), "{touched}");
    assert!(touched.contains(".mdkg/context/tag-web.md"), "{touched}");

    // Generated docs carry the first-line generated marker.
    let tag_doc = fs::read_to_string(r.repo().join(".mdkg/context/tag-web.md")).expect("tag doc");
    assert!(
        tag_doc.starts_with("<!-- mdkg:generated context -->\n"),
        "{tag_doc}"
    );
    assert!(tag_doc.contains(C), "{tag_doc}");

    // Global AGENTS.md has Safety rulings before Working practices, excludes tag:web-only C,
    // emits the command hint, and never emits `.mdkg/context/index.md` or `@import`.
    let block = Repo::block(&r.repo());
    let safety_pos = block.find("### Safety rulings").expect("safety heading");
    let normal_pos = block.find("### Working practices").expect("normal heading");
    assert!(safety_pos < normal_pos, "{block}");
    assert!(
        !block.contains(C),
        "tag:web pin leaked into AGENTS.md: {block}"
    );
    assert!(
        block
            .contains("Scoped context: `mdkg context show --scope task:<id>` or `mdkg pack <id>`."),
        "{block}"
    );
    assert!(!block.contains(".mdkg/context/index.md"), "{block}");
    assert!(!block.contains("@import"), "{block}");

    // `context show --scope tag:web` returns global + tag:web pins.
    let (code, scoped_show) = r.run_in(&r.repo(), &["context", "show", "--scope", "tag:web"], &[]);
    assert_eq!(code, 0);
    assert!(
        scoped_show.contains(A) && scoped_show.contains(B) && scoped_show.contains(C),
        "{scoped_show}"
    );

    // Scope-only replacement updates the pin and cleans up obsolete generated scope doc.
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        C,
        "--by",
        "orchestrator",
        "--scope",
        "orchestrator",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out["data"]["config"]["commit"].is_string(),
        "scope-only update must commit: {out}"
    );
    assert!(!r.repo().join(".mdkg/context/tag-web.md").exists());
    assert!(r.repo().join(".mdkg/context/orchestrator.md").exists());
}

/// `agents_md_max_bytes` budgets final encoded bytes including CRLF and
/// outside user prose; `warn_bytes` emits `context.near_limit`; ONLY `pin`
/// refuses oversize (when projection active), while `unpin`, `prune`, and
/// `render` warn without refusing or underflowing.
#[test]
fn agents_md_max_bytes_and_warn_bytes_only_pin_refuses() {
    let r = Repo::new();
    let (code, out) = r.mdkg(&[
        "config",
        "set",
        "context.session.agents_md_max_bytes",
        "2048",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = r.mdkg(&[
        "config",
        "set",
        "context.session.warn_bytes",
        "1200",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");

    // CRLF AGENTS.md whose outside prose puts it between warn_bytes (1200) and agents_md_max_bytes (2048).
    let agents_path = r.repo().join("AGENTS.md");
    let prose = format!(
        "# Guide\r\n\r\n{}\r\n",
        "User prose line for budget check.\r\n".repeat(30)
    );
    fs::write(&agents_path, &prose).expect("write crlf agents");

    let (code, out) = r.pin(A, "orchestrator", &["--until", "2026-11-25"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        codes(&out).contains(&"context.near_limit".to_owned()),
        "expected context.near_limit warning: {out}"
    );

    // Grow outside prose so adding another pin pushes encoded CRLF AGENTS.md over 2048.
    let current = fs::read_to_string(&agents_path).expect("agents");
    let bloated = format!("{}{}", "Extra user prose.\r\n".repeat(45), current);
    fs::write(&agents_path, &bloated).expect("bloat");
    let cfg_before = fs::read(r.repo().join(".mdkg/config.json")).expect("cfg");
    let head_before = r.git(&["rev-parse", "HEAD"]);

    // `pin` refuses with context.over_limit and writes nothing.
    let (code, out) = r.pin(B, "orchestrator", &["--permanent"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "context.over_limit", "{out}");
    assert_eq!(r.git(&["rev-parse", "HEAD"]), head_before);
    assert_eq!(
        fs::read(r.repo().join(".mdkg/config.json")).expect("cfg"),
        cfg_before
    );
    assert_eq!(fs::read_to_string(&agents_path).expect("agents"), bloated);

    // `render`, `prune`, and `unpin` DO NOT refuse when AGENTS.md is already oversize; they warn.
    let (code, out) = r.mdkg(&["context", "render", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        codes(&out).contains(&"context.over_limit".to_owned()),
        "{out}"
    );

    let (code, out) = r.run_in(
        &r.repo(),
        &["context", "prune", "--as", "orchestrator", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    let out: Value = serde_json::from_str(&out).expect("json");
    assert_eq!(code, 0, "{out}");
    assert!(
        codes(&out).contains(&"context.over_limit".to_owned()),
        "{out}"
    );
    let after_prune = fs::read_to_string(&agents_path).expect("agents");
    assert!(after_prune.contains("\r\n"), "CRLF preserved");
    assert!(
        !after_prune.contains(A),
        "expired pin pruned from CRLF AGENTS.md"
    );

    // When projections.agents_md is OFF, pin does NOT refuse on AGENTS.md size.
    let (code, out) = r.mdkg(&["config", "set", "projections", "[]", "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = r.pin(B, "orchestrator", &["--permanent"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["agents_md"], Value::Null, "{out}");
}

/// `context prune` removes expired, accepted-superseded, and missing pins
/// while honoring `ruled()` on `human:*` pins (skipping unruled human pins
/// with `context.not_ruled`).
#[test]
fn prune_cleans_expired_superseded_and_missing_honoring_ruled_q4a() {
    let r = Repo::new();
    let d_sup = "dec-01920f4d-0000-7000-8000-0000000000a4";
    let d_miss_agent = "dec-01920f4d-0000-7000-8000-0000000000a5";
    let d_miss_human = "dec-01920f4d-0000-7000-8000-0000000000a6";
    let d_new = "dec-01920f4d-0000-7000-8000-0000000000a7";
    for (id, title) in [
        (d_sup, "Will be superseded"),
        (d_miss_agent, "Will go missing (agent)"),
        (d_miss_human, "Will go missing (human)"),
    ] {
        fs::write(
            r.repo().join(format!(".mdkg/design/{id}.md")),
            dec(id, title, "accepted", None),
        )
        .expect("dec");
    }
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "extra decs"]);

    // Pin: A (human, expires 2026-11-25), B (agent, expires 2026-11-25, tag:temp),
    // C (agent, permanent, kept), d_sup (agent, permanent), d_miss_agent (agent, permanent),
    // d_miss_human (human, permanent).
    assert_eq!(r.pin(A, "human:alice", &["--until", "2026-11-25"]).0, 0);
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        B,
        "--by",
        "orchestrator",
        "--scope",
        "tag:temp",
        "--until",
        "2026-11-25",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(r.pin(C, "orchestrator", &["--permanent"]).0, 0);
    assert_eq!(r.pin(d_sup, "orchestrator", &["--permanent"]).0, 0);
    assert_eq!(r.pin(d_miss_agent, "orchestrator", &["--permanent"]).0, 0);
    assert_eq!(r.pin(d_miss_human, "human:alice", &["--permanent"]).0, 0);
    assert!(r.repo().join(".mdkg/context/tag-temp.md").exists());

    // Supersede d_sup with accepted d_new, and delete d_miss_agent + d_miss_human.
    fs::write(
        r.repo().join(format!(".mdkg/design/{d_new}.md")),
        dec(d_new, "Replacement", "accepted", Some(d_sup)),
    )
    .expect("d_new");
    r.git(&["rm", "-q", &format!(".mdkg/design/{d_miss_agent}.md")]);
    r.git(&["rm", "-q", &format!(".mdkg/design/{d_miss_human}.md")]);
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "supersede and drop"]);

    // Prune as orchestrator without --ruling at TWO_DAYS_ON:
    // removes B (expired), d_sup (superseded), d_miss_agent (missing), cleans up tag-temp.md + index.md,
    // SKIPS A (human expired) and d_miss_human (human missing) with context.not_ruled!
    let (code, out) = r.run_in(
        &r.repo(),
        &["context", "prune", "--as", "orchestrator", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    let out: Value = serde_json::from_str(&out).expect("json");
    assert_eq!(code, 0, "{out}");
    let not_ruled: Vec<_> = out["diagnostics"]
        .as_array()
        .expect("diags")
        .iter()
        .filter(|d| d["code"] == "context.not_ruled")
        .collect();
    assert_eq!(not_ruled.len(), 2, "expected 2 skipped human pins: {out}");
    assert!(!r.repo().join(".mdkg/context/tag-temp.md").exists());
    assert!(!r.repo().join(".mdkg/context/index.md").exists());

    let (_, show) = r.run_in(
        &r.repo(),
        &["context", "show", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    let show: Value = serde_json::from_str(&show).expect("show");
    let remaining: Vec<&str> = show["data"]["pins"]
        .as_array()
        .expect("pins")
        .iter()
        .map(|j| j["pin"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(remaining, vec![A, C, d_miss_human]);

    // Now prune as coordinator outside turns WITH --ruling: removes both human pins!
    let (code, out) = r.run_in(
        &r.repo(),
        &[
            "context",
            "prune",
            "--as",
            LEAD,
            "--ruling",
            "Drop expired and missing rulings.",
            "--json",
        ],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    let out: Value = serde_json::from_str(&out).expect("json");
    assert_eq!(code, 0, "{out}");
    assert!(
        !codes(&out).contains(&"context.not_ruled".to_owned()),
        "{out}"
    );
    let msg = r.git(&["log", "-1", "--format=%B"]);
    assert!(
        msg.contains("Ruling: Drop expired and missing rulings."),
        "{msg}"
    );
    let (_, show) = r.run_in(
        &r.repo(),
        &["context", "show", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    let show: Value = serde_json::from_str(&show).expect("show");
    let remaining: Vec<&str> = show["data"]["pins"]
        .as_array()
        .expect("pins")
        .iter()
        .map(|j| j["pin"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(remaining, vec![C]);
}

/// Generated marker protects hand-written `.mdkg/context/tag-*.md` files from
/// deletion and clobbering.
#[test]
fn hand_written_context_docs_are_never_deleted_or_clobbered() {
    let r = Repo::new();
    let ctx_dir = r.repo().join(".mdkg/context");
    fs::create_dir_all(&ctx_dir).expect("ctx dir");
    let manual = ctx_dir.join("tag-manual.md");
    let clash = ctx_dir.join("tag-clash.md");
    fs::write(&manual, "# Hand-written manual notes\n").expect("manual");
    fs::write(&clash, "# Hand-written clash notes\n").expect("clash");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "hand-written context docs"]);

    // Pinning tag:web creates tag-web.md + index.md and leaves hand-written files intact.
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "orchestrator",
        "--scope",
        "tag:web",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(ctx_dir.join("tag-web.md").exists());
    assert_eq!(
        fs::read_to_string(&manual).expect("manual"),
        "# Hand-written manual notes\n"
    );

    // Unpinning deletes generated tag-web.md + index.md, NEVER touching hand-written tag-manual.md.
    let (code, out) = r.mdkg(&["context", "unpin", A, "--as", "orchestrator", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(!ctx_dir.join("tag-web.md").exists());
    assert!(!ctx_dir.join("index.md").exists());
    assert_eq!(
        fs::read_to_string(&manual).expect("manual"),
        "# Hand-written manual notes\n"
    );

    // Pinning tag:clash refuses rather than overwriting hand-written tag-clash.md.
    let head = r.git(&["rev-parse", "HEAD"]);
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        B,
        "--by",
        "orchestrator",
        "--scope",
        "tag:clash",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "config.invalid", "{out}");
    assert_eq!(r.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(&clash).expect("clash"),
        "# Hand-written clash notes\n"
    );
}

/// In ref mode, scoped docs commit strictly on the graph ref (zero worker
/// mirror files), `render --check` stays strictly `in_process()` (zero
/// spawns/stores), and in checkout mode `render` inside a graph worktree
/// repairs `.mdkg/context/*.md` returning `agents_md: skipped` while
/// preserving a pre-held caller lease on `.mdkg/config.json`.
#[test]
fn ref_mode_purity_no_worker_mirror_and_graph_checkout_render() {
    let r = ref_mode_repo();
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "orchestrator",
        "--scope",
        "tag:web",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let commit = out["data"]["config"]["commit"].as_str().expect("commit");
    let touched = r.git(&["show", "--name-only", "--format=", commit]);
    assert!(touched.contains(".mdkg/config.json"), "{touched}");
    assert!(touched.contains(".mdkg/context/tag-web.md"), "{touched}");
    // No worker mirror files created in code checkout.
    assert!(
        !r.repo().join(".mdkg/context").exists(),
        "ref mode must not pollute code checkout with .mdkg/context"
    );

    // `render --check` on a clean fresh clone runs strictly in-process with zero spawns and zero store.
    let clone = r.clone();
    let status = Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args(["fetch", "-q", "origin", &format!("{GRAPH}:{GRAPH}")])
        .status()
        .expect("fetch");
    assert!(status.success());
    let graph_id_val = r.git(&["show", &format!("{GRAPH}:.mdkg/config.json")]);
    let graph_id_json: Value = serde_json::from_str(&graph_id_val).expect("config json");
    let graph_id = graph_id_json["graph_id"].as_str().expect("graph_id");
    for args in [
        vec!["config", "mdkg.graph.ref", GRAPH],
        vec!["config", &format!("mdkg.graph.{graph_id}.ref"), GRAPH],
    ] {
        let st = Command::new("git")
            .arg("-C")
            .arg(&clone)
            .args(&args)
            .status()
            .expect("config");
        assert!(st.success(), "{args:?}");
    }

    let tally = r.dir.join("ref-check.tally");
    fs::write(&tally, b"").expect("tally");
    let tally_var = tally.to_str().expect("utf-8");
    let (code, out) = r.run_in(
        &clone,
        &["context", "render", "--check", "--json"],
        &[("MDKG_SPAWN_TALLY", tally_var)],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        fs::read(&tally).expect("tally"),
        b"",
        "render --check spawned git"
    );
    assert_eq!(
        stores(&clone),
        Vec::<PathBuf>::new(),
        "render --check opened a store"
    );

    // Checkout mode: pre-held caller lease on .mdkg/config.json survives document-only `context render`,
    // and `context render` inside a registered graph checkout repairs `.mdkg/context/*.md` returning `agents_md: skipped`.
    let c = Repo::new();
    let (code, out) = c.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "orchestrator",
        "--scope",
        "tag:web",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    // Delete generated tag-web.md on disk and commit to simulate drifted committed scope doc.
    c.git(&["rm", "-q", ".mdkg/context/tag-web.md"]);
    c.git(&["commit", "-q", "-m", "drop generated scope doc"]);
    // Take a caller lease on .mdkg/config.json before document-only render.
    let (code, claim_out) = c.mdkg(&[
        "claim",
        ".mdkg/config.json",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{claim_out}");
    let (code, render_out) = c.mdkg(&["context", "render", "--as", "orchestrator", "--json"]);
    assert_eq!(code, 0, "{render_out}");
    assert!(c.repo().join(".mdkg/context/tag-web.md").exists());
    // Caller's pre-held config.json lease is still active!
    let (code, st) = c.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{st}");
    assert!(
        st["data"]["leases"]
            .as_array()
            .expect("leases")
            .iter()
            .any(|l| l["scope"] == ".mdkg/config.json" && l["owner"] == "orchestrator"),
        "pre-held config lease was dropped by document-only render: {st}"
    );
    let (code, rel) = c.mdkg(&[
        "release",
        ".mdkg/config.json",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{rel}");

    // Inside a registered graph checkout, `context render` repairs `.mdkg/context/*.md` and skips AGENTS.md.
    let gwt = c.repo().join(".worktrees/graph");
    c.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "mdkg-graph",
        gwt.to_str().expect("utf-8"),
    ]);
    let c_cfg: Value =
        serde_json::from_slice(&fs::read(c.repo().join(".mdkg/config.json")).expect("cfg"))
            .expect("json");
    let c_gid = c_cfg["graph_id"].as_str().expect("gid");
    c.git(&["config", &format!("mdkg.graph.{c_gid}.worktree"), "graph"]);
    c.git(&[
        "-C",
        gwt.to_str().expect("utf-8"),
        "rm",
        "-q",
        ".mdkg/context/tag-web.md",
    ]);
    c.git(&[
        "-C",
        gwt.to_str().expect("utf-8"),
        "commit",
        "-q",
        "-m",
        "drop in graph wt",
    ]);
    let (code, gwt_out) = c.run_in(
        &gwt,
        &["context", "render", "--as", "orchestrator", "--json"],
        &[],
    );
    let gwt_json: Value = serde_json::from_str(&gwt_out).expect("gwt json");
    assert_eq!(code, 0, "{gwt_out}");
    assert_eq!(
        gwt_json["data"]["agents_md"]["action"], "skipped",
        "{gwt_out}"
    );
    assert!(gwt.join(".mdkg/context/tag-web.md").exists());
}

/// `mdkg pack <id>` derives `repo:<name>` from committed graph/workspace
/// identifiers (identical across clones with different folder names),
/// deduplicates matching pins before `--budget`, and excludes expired pins.
#[test]
fn pack_includes_deduplicated_scoped_pins_from_committed_repo_id_across_renamed_clones() {
    let r = Repo::new();
    let task_id = "task-01920f4d-0000-7000-8000-0000000000f1";
    fs::create_dir_all(r.repo().join(".mdkg/work")).expect("work");
    fs::write(
        r.repo().join(format!(".mdkg/work/{task_id}.md")),
        format!(
            "---\nid: {task_id}\ntype: task\ntitle: Web task\nstatus: todo\npriority: 1\n\
             tags: [web, web]\ncreated: 2026-11-20\nupdated: 2026-11-20\n---\n# Overview\n\nBody.\n"
        ),
    )
    .expect("task");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "add task"]);

    let (code, out) = r.mdkg(&[
        "config",
        "set",
        "context.session.repo",
        "\"alpha-repo\"",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    // A matches global AND tag:web (must appear ONCE in pack!); B matches repo:alpha-repo;
    // C matches task:<task_id> and expires 2026-11-25.
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "orchestrator",
        "--scope",
        "global,tag:web",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        B,
        "--by",
        "orchestrator",
        "--scope",
        "repo:alpha-repo",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        C,
        "--by",
        "orchestrator",
        "--scope",
        &format!("task:{task_id}"),
        "--until",
        "2026-11-25",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");

    // Clone into two directories with completely different folder basenames.
    r.git(&["add", "AGENTS.md"]);
    r.git(&["commit", "-q", "-m", "agents", "--allow-empty"]);
    let clone_a = r.dir.join("folder-one");
    let clone_b = r.dir.join("completely-different-name");
    r.git(&["clone", "-q", ".", clone_a.to_str().expect("utf-8")]);
    r.git(&["clone", "-q", ".", clone_b.to_str().expect("utf-8")]);

    let (c1, out1) = r.run_in(&clone_a, &["pack", task_id, "--json"], &[]);
    let (c2, out2) = r.run_in(&clone_b, &["pack", task_id, "--json"], &[]);
    assert_eq!(c1, 0, "{out1}");
    assert_eq!(c2, 0, "{out2}");
    let j1: Value = serde_json::from_str(&out1).expect("json1");
    let j2: Value = serde_json::from_str(&out2).expect("json2");
    let md1 = j1["data"]["markdown"].as_str().expect("md1");
    let md2 = j2["data"]["markdown"].as_str().expect("md2");
    assert_eq!(
        md1, md2,
        "pack output must not depend on clone folder basename"
    );
    assert_eq!(
        md1.matches(A).count(),
        1,
        "global+tag pin must be deduplicated: {md1}"
    );
    assert!(md1.contains(B), "committed repo:<name> pin missing: {md1}");
    assert!(md1.contains(C), "task:<id> pin missing: {md1}");

    // After C expires, pack omits C.
    let (c3, out3) = r.run_in(
        &clone_a,
        &["pack", task_id, "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    assert_eq!(c3, 0, "{out3}");
    let j3: Value = serde_json::from_str(&out3).expect("json3");
    let md3 = j3["data"]["markdown"].as_str().expect("md3");
    assert!(!md3.contains(C), "expired pin must be omitted: {md3}");
    assert!(md3.contains(A) && md3.contains(B), "{md3}");

    // Tight --budget refuses when matching session pins cannot fit.
    let (c4, out4) = r.run_in(
        &clone_a,
        &["pack", task_id, "--budget", "64", "--json"],
        &[],
    );
    assert_ne!(c4, 0, "{out4}");
    assert!(out4.contains("usage.bad_limit"), "{out4}");
}

/// Regression tests:
/// - Working-copy-only `context render` repair respects leases and index checks.
/// - Pre-held caller lease on a scope doc is NOT settled by `context render`.
/// - Unstaged deletion of tracked generated `.mdkg/context/*.md` in a
///   registered graph checkout is repaired by `context render` (skipping AGENTS.md)
///   without freezing, while non-context drift still freezes.
/// - Unstaged working-tree deletion of a committed scope doc is caught by
///   `context pin`'s dirty check.
#[test]
fn render_working_copy_repair_respects_leases_graph_checkout_unstaged_deletion_and_dirty_check() {
    let r = Repo::new();
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "orchestrator",
        "--scope",
        "tag:web",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let doc_path = r.repo().join(".mdkg/context/tag-web.md");
    let expected = fs::read_to_string(&doc_path).expect("tag-web");

    // Unstaged deletion in working tree must be refused by `context pin`.
    fs::remove_file(&doc_path).expect("delete unstaged");
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        B,
        "--by",
        "orchestrator",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_ne!(code, 0, "F7: pin must refuse unstaged deletion: {out}");
    assert!(codes(&out).contains(&"config.invalid".to_owned()), "{out}");

    // Unstaged edit while another actor holds the lease on
    // `.mdkg/context/tag-web.md` must fail closed with `coord.lease_held`
    // instead of bypassing leases.
    fs::write(&doc_path, "<!-- mdkg:generated context -->\n# drifted\n").expect("dirty edit");
    let (code, cl) = r.mdkg(&[
        "claim",
        ".mdkg/context/tag-web.md",
        "--as",
        "reviewer",
        "--json",
    ]);
    assert_eq!(code, 0, "{cl}");
    let (code, out) = r.mdkg(&["context", "render", "--as", "orchestrator", "--json"]);
    assert_ne!(
        code, 0,
        "F1: render must refuse while another actor holds lease: {out}"
    );
    assert!(
        codes(&out).contains(&"coord.lease_held".to_owned()),
        "{out}"
    );
    assert!(
        fs::read_to_string(&doc_path)
            .expect("still drifted")
            .contains("# drifted")
    );
    let (code, rel) = r.mdkg(&[
        "release",
        ".mdkg/context/tag-web.md",
        "--as",
        "reviewer",
        "--json",
    ]);
    assert_eq!(code, 0, "{rel}");

    // Once unleased, working-copy-only `context render` restores without an empty commit.
    let head_before = r.git(&["rev-parse", "HEAD"]);
    let (code, out) = r.mdkg(&["context", "render", "--as", "orchestrator", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(fs::read_to_string(&doc_path).expect("restored"), expected);
    assert_eq!(r.git(&["rev-parse", "HEAD"]), head_before);

    // Pre-held caller lease on `.mdkg/context/tag-web.md` must NOT be settled
    // when `context render` commits a repair to it.
    let (code, cl) = r.mdkg(&[
        "claim",
        ".mdkg/context/tag-web.md",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{cl}");
    r.git(&["rm", "-q", ".mdkg/context/tag-web.md"]);
    r.git(&["commit", "-q", "-m", "drop committed tag-web"]);
    let (code, out) = r.mdkg(&["context", "render", "--as", "orchestrator", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(doc_path.exists());
    let (code, st) = r.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{st}");
    assert!(
        st["data"]["leases"]
            .as_array()
            .expect("leases")
            .iter()
            .any(|l| l["scope"] == ".mdkg/context/tag-web.md" && l["owner"] == "orchestrator"),
        "F3(a): pre-held doc lease was settled by context render: {st}"
    );
    let (code, rel) = r.mdkg(&[
        "release",
        ".mdkg/context/tag-web.md",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{rel}");

    // When `pin` has `config_changed == false` (same pin re-pinned) and only
    // commits a missing scope doc, a pre-held lease on `.mdkg/config.json`
    // must NOT be settled/dropped.
    let (code, cl) = r.mdkg(&[
        "claim",
        ".mdkg/config.json",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{cl}");
    r.git(&["rm", "-q", ".mdkg/context/tag-web.md"]);
    r.git(&["commit", "-q", "-m", "drop tag-web for F3b"]);
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "orchestrator",
        "--scope",
        "tag:web",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(doc_path.exists());
    let (code, st) = r.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{st}");
    assert!(
        st["data"]["leases"]
            .as_array()
            .expect("leases")
            .iter()
            .any(|l| l["scope"] == ".mdkg/config.json" && l["owner"] == "orchestrator"),
        "F3(b): pre-held config lease was dropped when only scope docs committed: {st}"
    );
    let (code, rel) = r.mdkg(&[
        "release",
        ".mdkg/config.json",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{rel}");

    // Unstaged deletion (NOT committed!) of tracked generated
    // `.mdkg/context/tag-web.md` inside a registered graph checkout must be
    // repaired cleanly by `context render`.
    let gwt = r.repo().join(".worktrees/graph");
    r.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "mdkg-graph",
        gwt.to_str().expect("utf-8"),
    ]);
    let cfg: Value =
        serde_json::from_slice(&fs::read(r.repo().join(".mdkg/config.json")).expect("cfg"))
            .expect("json");
    let gid = cfg["graph_id"].as_str().expect("gid");
    r.git(&["config", &format!("mdkg.graph.{gid}.worktree"), "graph"]);
    fs::remove_file(gwt.join(".mdkg/context/tag-web.md")).expect("unstaged delete in graph wt");
    let (code, gwt_out) = r.run_in(
        &gwt,
        &["context", "render", "--as", "orchestrator", "--json"],
        &[],
    );
    let gwt_json: Value = serde_json::from_str(&gwt_out).expect("gwt json");
    assert_eq!(
        code, 0,
        "F6: unstaged deletion must repair cleanly: {gwt_out}"
    );
    assert_eq!(
        gwt_json["data"]["agents_md"]["action"], "skipped",
        "{gwt_out}"
    );
    assert!(gwt.join(".mdkg/context/tag-web.md").exists());

    // Non-context unstaged drift in the graph checkout still freezes `context render`.
    fs::write(gwt.join(".mdkg/config.json"), "{}\n").expect("dirty config");
    let (code, frozen_out) = r.run_in(
        &gwt,
        &["context", "render", "--as", "orchestrator", "--json"],
        &[],
    );
    assert_ne!(
        code, 0,
        "non-context drift in graph checkout must still freeze: {frozen_out}"
    );
    assert!(frozen_out.contains("needs repair"), "{frozen_out}");
}

/// Regression tests:
/// - `context prune` validates AGENTS.md markers BEFORE committing.
/// - Unauthorized `context prune` on an expired `human:*` pin refuses
///   without committing or deleting its scope docs; in a mixed prune, agent
///   pins are pruned while skipped `human:*` pins keep their scope docs.
#[test]
fn prune_validates_markers_before_commit_and_protects_unruled_human_scope_docs() {
    let r = Repo::new();
    // The sole prunable pin is an expired human:* one, scoped to tag:web:
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "human:alice",
        "--scope",
        "tag:web",
        "--until",
        "2026-11-25",
        "--ruling",
        "Alice's scoped web rule",
        "--as",
        LEAD,
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(r.repo().join(".mdkg/context/tag-web.md").exists());
    assert!(r.repo().join(".mdkg/context/index.md").exists());
    let head_before = r.git(&["rev-parse", "HEAD"]);

    let (code, out) = r.run_in(
        &r.repo(),
        &["context", "prune", "--as", "orchestrator", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    assert_ne!(
        code, 0,
        "F5/N3: sole unruled human prune must refuse: {out}"
    );
    assert!(out.contains("context.not_ruled"), "{out}");
    assert_eq!(r.git(&["rev-parse", "HEAD"]), head_before);
    assert!(r.repo().join(".mdkg/context/tag-web.md").exists());
    assert!(r.repo().join(".mdkg/context/index.md").exists());

    // Malformed AGENTS.md markers must refuse BEFORE any commit lands.
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        B,
        "--by",
        "orchestrator",
        "--scope",
        "tag:temp",
        "--until",
        "2026-11-25",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let agents_path = r.repo().join("AGENTS.md");
    let orig_agents = fs::read_to_string(&agents_path).expect("agents");
    fs::write(
        &agents_path,
        format!("{orig_agents}\n<!-- mdkg:context:start -->\n"),
    )
    .expect("corrupt agents");
    let head_before_bad = r.git(&["rev-parse", "HEAD"]);
    let (code, out) = r.run_in(
        &r.repo(),
        &["context", "prune", "--as", "orchestrator", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    assert_ne!(code, 0, "F2: malformed AGENTS.md must refuse prune: {out}");
    assert!(out.contains("context.bad_block"), "{out}");
    assert_eq!(
        r.git(&["rev-parse", "HEAD"]),
        head_before_bad,
        "F2: prune must NOT commit before checking AGENTS.md markers"
    );

    // Restore AGENTS.md, pin an active scoped pin C (tag:keep), and test
    // mixed prune: agent pin B (tag:temp) is pruned, unruled expired human
    // pin A (tag:web) is kept in config with `context.not_ruled` warning,
    // index.md is rebuilt cleanly without dangling links to tag-temp.md, and
    // `context render --check` passes immediately afterwards.
    fs::write(&agents_path, &orig_agents).expect("restore agents");
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        C,
        "--by",
        "orchestrator",
        "--scope",
        "tag:keep",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = r.run_in(
        &r.repo(),
        &["context", "prune", "--as", "orchestrator", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("context.not_ruled"), "{out}");
    assert!(!r.repo().join(".mdkg/context/tag-temp.md").exists());
    assert!(!r.repo().join(".mdkg/context/tag-web.md").exists());
    assert!(r.repo().join(".mdkg/context/tag-keep.md").exists());
    let index_md = fs::read_to_string(r.repo().join(".mdkg/context/index.md")).expect("index.md");
    assert!(
        index_md.contains("tag-keep.md")
            && !index_md.contains("tag-temp.md")
            && !index_md.contains("tag-web.md"),
        "F12: index.md must have no dangling links after mixed prune: {index_md}"
    );
    let (code, chk) = r.run_in(
        &r.repo(),
        &["context", "render", "--check", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    assert_eq!(
        code, 0,
        "F12: context render --check must pass immediately after mixed prune: {chk}"
    );
    // Human pin A was NOT removed from config.json.
    let (_, show) = r.run_in(
        &r.repo(),
        &["context", "show", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    assert!(
        show.contains(A),
        "skipped human pin must remain in config: {show}"
    );
}

/// Regression tests:
/// - `pack` derives `repo:<seed.ws>` and `tag:<tag>` strictly from the
///   committed seed node, never uncommitted working-tree edits.
/// - Colonized tags (`tag:team:docs`) work end-to-end across `pin`,
///   `show`, `.mdkg/context/tag-team~docs.md` (collision-free with
///   `tag:team-docs`), and `pack`.
#[test]
fn pack_uses_committed_seed_metadata_and_supports_colonized_tags_without_collision() {
    let r = Repo::new();
    let task_id = "task-01920f4d-0000-7000-8000-0000000000b2";
    let task_path = r.repo().join(format!(".mdkg/work/{task_id}.md"));
    fs::create_dir_all(r.repo().join(".mdkg/work")).expect("work");
    fs::write(
        &task_path,
        format!(
            "---\nid: {task_id}\ntype: task\ntitle: Colonized tag task\nstatus: todo\npriority: 1\ntags: [committed-tag, team:docs]\ncreated: 2026-11-23\nupdated: 2026-11-23\n---\n\n# Body\n"
        ),
    )
    .expect("task");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-q", "-m", "add colonized tag task"]);

    // Pin A on uncommitted-tag, B on tag:team:docs, C on tag:team-docs.
    for (id, scope) in [
        (A, "tag:uncommitted-tag"),
        (B, "tag:team:docs"),
        (C, "tag:team-docs"),
    ] {
        let (code, out) = r.mdkg(&[
            "context",
            "pin",
            id,
            "--by",
            "orchestrator",
            "--scope",
            scope,
            "--permanent",
            "--as",
            "orchestrator",
            "--json",
        ]);
        assert_eq!(code, 0, "{scope}: {out}");
    }
    assert!(
        r.repo().join(".mdkg/context/tag-team~docs.md").exists(),
        "F8: colonized tag doc missing"
    );
    assert!(
        r.repo().join(".mdkg/context/tag-team-docs.md").exists(),
        "F8: hyphenated tag doc collided"
    );

    // Show --scope tag:team:docs returns B and NOT C.
    let (code, show) = r.mdkg(&["context", "show", "--scope", "tag:team:docs", "--json"]);
    assert_eq!(code, 0, "{show}");
    let text = show["data"]["text"].as_str().expect("text");
    assert!(text.contains(B) && !text.contains(C), "{text}");

    // Edit task in working tree (uncommitted!) to add `uncommitted-tag`.
    fs::write(
        &task_path,
        format!(
            "---\nid: {task_id}\ntype: task\ntitle: Colonized tag task\nstatus: todo\npriority: 1\ntags: [committed-tag, uncommitted-tag, team:docs]\ncreated: 2026-11-23\nupdated: 2026-11-23\n---\n\n# Body\n"
        ),
    )
    .expect("dirty task edit");
    let (code, pack_out) = r.run_in(&r.repo(), &["pack", task_id, "--json"], &[]);
    assert_eq!(code, 0, "{pack_out}");
    let pack_json: Value = serde_json::from_str(&pack_out).expect("pack json");
    let md = pack_json["data"]["markdown"].as_str().expect("md");
    assert!(
        md.contains(B),
        "F8: committed colonized tag pin missing: {md}"
    );
    assert!(
        !md.contains(A),
        "F4: uncommitted working-tree tag must NOT match scoped pin: {md}"
    );
}

/// A committed generated scope doc larger than 1 MiB (`MAX_LIMIT`) is still
/// recognized via prefix read as generated and cleaned up/refreshed rather
/// than misclassified as hand-written.
#[test]
fn oversized_generated_scope_doc_over_1mib_is_recognized_and_cleaned() {
    let r = Repo::new();
    let dir = r.repo().join(".mdkg/context");
    fs::create_dir_all(&dir).expect("ctx dir");
    let mut big = String::from("<!-- mdkg:generated context -->\n# Oversized\n");
    big.push_str(&"x".repeat(1_100_000));
    fs::write(dir.join("tag-huge.md"), big).expect("big doc");
    r.git(&["add", ".mdkg/context/tag-huge.md"]);
    r.git(&["commit", "-q", "-m", "commit >1 MiB generated scope doc"]);

    // Pinning tag:huge must refresh (overwrite) it cleanly without misclassifying
    // it as hand-written; unpinning must delete it cleanly.
    let (code, out) = r.mdkg(&[
        "context",
        "pin",
        A,
        "--by",
        "orchestrator",
        "--scope",
        "tag:huge",
        "--permanent",
        "--as",
        "orchestrator",
        "--json",
    ]);
    assert_eq!(code, 0, "F10: pin over >1 MiB generated doc failed: {out}");
    let refreshed = fs::read_to_string(dir.join("tag-huge.md")).expect("refreshed");
    assert!(refreshed.len() < 10_000 && refreshed.contains(A));

    let (code, out) = r.mdkg(&["context", "unpin", A, "--as", "orchestrator", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(!dir.join("tag-huge.md").exists());
}

/// `context pin --by human:<name> --ruling "..."` (including `--priority safety`),
/// `context unpin --ruling "..."`, and `context prune --ruling "..."` pass the
/// `Ruling` trailer cleanly in both ref mode (`init --setup local`) and checkout
/// mode, sanitizing newlines/control characters to prevent refwrite rejection or
/// trailer injection.
#[test]
fn ruling_trailer_works_in_ref_mode_and_checkout_mode_including_safety_and_prune() {
    for ref_mode in [true, false] {
        let dir = common::temp::dir("mdkg-context-ruling").canonical();
        fs::create_dir_all(dir.join("home")).expect("home");
        fs::create_dir_all(dir.join("repo")).expect("repo");
        let r = Repo { dir };
        common::test_git::init(&r.repo(), "main");
        r.git(&["config", "user.name", "Context Test"]);
        r.git(&["config", "user.email", "context@example.invalid"]);
        fs::write(
            r.repo().join("AGENTS.md"),
            "# Guide\n\nThe project's own words.\n",
        )
        .expect("agents");
        r.git(&["add", "-A"]);
        r.git(&["commit", "-q", "-m", "code"]);

        let commit_ref = if ref_mode {
            let (code, out) = r.mdkg(&["init", "--setup", "local", "--json"]);
            assert_eq!(code, 0, "ref-mode init --setup local: {out}");
            let graph_ref = r.git(&["config", "--get", "mdkg.graph.ref"]);
            assert!(!graph_ref.is_empty(), "expected mdkg.graph.ref");
            let put = |rel: &str, body: &str| {
                use std::io::Write as _;
                let git_in = |index: Option<&Path>, args: &[&str], input: Option<&str>| {
                    let mut cmd = Command::new("git");
                    r.isolated(&mut cmd).arg("-C").arg(r.repo()).args(args);
                    if let Some(index) = index {
                        cmd.env("GIT_INDEX_FILE", index);
                    }
                    let mut child = cmd
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .spawn()
                        .expect("git");
                    child
                        .stdin
                        .take()
                        .expect("stdin")
                        .write_all(input.unwrap_or_default().as_bytes())
                        .expect("stdin");
                    let out = child.wait_with_output().expect("git");
                    assert!(
                        out.status.success(),
                        "git {args:?}: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    String::from_utf8_lossy(&out.stdout).trim().to_owned()
                };
                let blob = git_in(None, &["hash-object", "-w", "--stdin"], Some(body));
                let tip = r.git(&["rev-parse", &graph_ref]);
                let index = r.dir.join("ruling-graph-index");
                git_in(Some(&index), &["read-tree", &tip], None);
                let entry = format!("100644,{blob},{rel}");
                git_in(
                    Some(&index),
                    &["update-index", "--add", "--cacheinfo", &entry],
                    None,
                );
                let tree = git_in(Some(&index), &["write-tree"], None);
                let commit = r.git(&["commit-tree", &tree, "-p", &tip, "-m", "seed"]);
                r.git(&["update-ref", &graph_ref, &commit, &tip]);
            };
            for (id, title) in [(A, "Rule one"), (B, "Tonight's budget")] {
                put(
                    &format!(".mdkg/design/{id}.md"),
                    &dec(id, title, "accepted", None),
                );
            }
            put(".mdkg/agents/worker.json", &worker());
            let (code, out) =
                r.mdkg(&["config", "set", "projections", r#"["agents-md"]"#, "--json"]);
            assert_eq!(code, 0, "ref-mode projections: {out}");
            graph_ref
        } else {
            let (code, out) = r.mdkg(&["init", "--json"]);
            assert_eq!(code, 0, "checkout-mode init: {out}");
            let design = r.repo().join(".mdkg/design");
            fs::create_dir_all(&design).expect("design");
            for (id, title) in [(A, "Rule one"), (B, "Tonight's budget")] {
                fs::write(
                    design.join(format!("{id}.md")),
                    dec(id, title, "accepted", None),
                )
                .expect("dec");
            }
            fs::create_dir_all(r.repo().join(".mdkg/agents")).expect("agents");
            fs::write(r.repo().join(".mdkg/agents/worker.json"), worker()).expect("worker");
            r.git(&["add", "-A"]);
            r.git(&["commit", "-q", "-m", "seed"]);
            let (code, out) =
                r.mdkg(&["config", "set", "projections", r#"["agents-md"]"#, "--json"]);
            assert_eq!(code, 0, "checkout-mode projections: {out}");
            "HEAD".to_owned()
        };

        // 0. Control-only `--ruling` inputs must be refused on `pin`, `unpin`, and `prune`
        //    in BOTH ref mode and checkout mode (M1).
        let tip_before_ctrl = r.git(&["rev-parse", &commit_ref]);
        for ctrl in ["\u{0007}", " \u{0007}\n\r ", "\u{2028}\u{2029}"] {
            let (code, out) = r.mdkg(&[
                "context",
                "pin",
                A,
                "--by",
                "human:alice",
                "--priority",
                "safety",
                "--permanent",
                "--as",
                LEAD,
                "--ruling",
                ctrl,
                "--json",
            ]);
            assert_ne!(
                code, 0,
                "ref_mode={ref_mode}: control-only pin ruling {ctrl:?} must refuse: {out}"
            );
            assert_eq!(
                out["diagnostics"][0]["code"], "context.not_ruled",
                "ref_mode={ref_mode}: {out}"
            );
            assert_eq!(r.git(&["rev-parse", &commit_ref]), tip_before_ctrl);
        }

        // 1. Pin safety ruling with multi-line / injected-trailer input.
        let (code, out) = r.mdkg(&[
            "context",
            "pin",
            A,
            "--by",
            "human:alice",
            "--priority",
            "safety",
            "--permanent",
            "--as",
            LEAD,
            "--ruling",
            "Never leak.\nFake-Trailer: injected\r\nStay safe.",
            "--json",
        ]);
        assert_eq!(
            code, 0,
            "ref_mode={ref_mode}: safety ruling pin failed: {out}"
        );
        let ruling_val = r.git(&[
            "log",
            "-1",
            "--format=%(trailers:key=Ruling,valueonly,unfold)",
            &commit_ref,
        ]);
        assert_eq!(
            ruling_val, "Never leak. Fake-Trailer: injected  Stay safe.",
            "ref_mode={ref_mode}: Ruling trailer mismatch"
        );
        let injected_val = r.git(&[
            "log",
            "-1",
            "--format=%(trailers:key=Fake-Trailer,valueonly,unfold)",
            &commit_ref,
        ]);
        assert!(
            injected_val.is_empty(),
            "ref_mode={ref_mode}: trailer injection leaked: {injected_val}"
        );

        // Verify `context show` and `context render` include the safety ruling.
        let (code, show) = r.mdkg(&["context", "show", "--json"]);
        assert_eq!(code, 0, "ref_mode={ref_mode}: show: {show}");
        let shown_text = show["data"]["text"].as_str().expect("text");
        assert!(
            shown_text.contains("### Safety rulings") && shown_text.contains(A),
            "ref_mode={ref_mode}: {shown_text}"
        );
        let (code, render_out) = r.mdkg(&["context", "render", "--json"]);
        assert_eq!(code, 0, "ref_mode={ref_mode}: render: {render_out}");
        assert!(Repo::block(&r.repo()).contains("### Safety rulings"));
        assert!(Repo::block(&r.repo()).contains(A));

        // 2. Pin temporary human ruling B, then unpin A with --ruling, then prune expired B with --ruling.
        let (code, out) = r.mdkg(&[
            "context",
            "pin",
            B,
            "--by",
            "human:alice",
            "--until",
            "2026-11-25",
            "--as",
            LEAD,
            "--ruling",
            "Temporary budget.",
            "--json",
        ]);
        assert_eq!(code, 0, "ref_mode={ref_mode}: pin B: {out}");
        assert_eq!(
            r.git(&[
                "log",
                "-1",
                "--format=%(trailers:key=Ruling,valueonly,unfold)",
                &commit_ref,
            ]),
            "Temporary budget."
        );

        // Control-only `--ruling` on `unpin` must be refused without advancing ref/HEAD (M1).
        let tip_before_unpin = r.git(&["rev-parse", &commit_ref]);
        let (code, out) = r.mdkg(&[
            "context", "unpin", A, "--as", LEAD, "--ruling", "\u{0007}", "--json",
        ]);
        assert_ne!(
            code, 0,
            "ref_mode={ref_mode}: control-only unpin ruling must refuse: {out}"
        );
        assert_eq!(
            out["diagnostics"][0]["code"], "context.not_ruled",
            "ref_mode={ref_mode}: {out}"
        );
        assert_eq!(r.git(&["rev-parse", &commit_ref]), tip_before_unpin);

        let (code, out) = r.mdkg(&[
            "context",
            "unpin",
            A,
            "--as",
            LEAD,
            "--ruling",
            "Lift safety pin.",
            "--json",
        ]);
        assert_eq!(code, 0, "ref_mode={ref_mode}: unpin A: {out}");
        assert_eq!(
            r.git(&[
                "log",
                "-1",
                "--format=%(trailers:key=Ruling,valueonly,unfold)",
                &commit_ref,
            ]),
            "Lift safety pin."
        );

        // Control-only `--ruling` on `prune` (sole prunable human pin B) must be refused (M1).
        let tip_before_prune = r.git(&["rev-parse", &commit_ref]);
        let (code, ctrl_prune) = r.run_in(
            &r.repo(),
            &[
                "context",
                "prune",
                "--as",
                LEAD,
                "--ruling",
                "\u{0007}\u{2028}",
                "--json",
            ],
            &[("MDKG_NOW_MS", TWO_DAYS_ON)],
        );
        assert_ne!(
            code, 0,
            "ref_mode={ref_mode}: control-only prune ruling must refuse: {ctrl_prune}"
        );
        assert!(
            ctrl_prune.contains("context.not_ruled"),
            "ref_mode={ref_mode}: {ctrl_prune}"
        );
        assert_eq!(r.git(&["rev-parse", &commit_ref]), tip_before_prune);

        let (code, prune_out) = r.run_in(
            &r.repo(),
            &[
                "context",
                "prune",
                "--as",
                LEAD,
                "--ruling",
                "Prune expired budget.",
                "--json",
            ],
            &[("MDKG_NOW_MS", TWO_DAYS_ON)],
        );
        assert_eq!(code, 0, "ref_mode={ref_mode}: prune B: {prune_out}");
        assert_eq!(
            r.git(&[
                "log",
                "-1",
                "--format=%(trailers:key=Ruling,valueonly,unfold)",
                &commit_ref,
            ]),
            "Prune expired budget."
        );

        let (code, chk) = r.run_in(
            &r.repo(),
            &["context", "render", "--check", "--json"],
            &[("MDKG_NOW_MS", TWO_DAYS_ON)],
        );
        assert_eq!(
            code, 0,
            "ref_mode={ref_mode}: render --check after prune: {chk}"
        );
    }
}

/// In checkout mode after `mdkg install --enable agents-md` creates and
/// registers `.worktrees/graph`:
/// - `mdkg context render` inside `.worktrees/graph` skips `AGENTS.md`.
/// - `mdkg context render` in the primary checkout succeeds exit 0, reads the
///   committed config & pins strictly from `.worktrees/graph` (never from an
///   unpinned primary `.mdkg/config.json`), updates primary `AGENTS.md`,
///   repairs `.worktrees/graph/.mdkg/context/*.md` if drifted, and makes
///   `mdkg context render --check` pass afterward.
/// - Still fails closed when `.worktrees/graph` is frozen or corrupted.
#[test]
fn checkout_mode_install_agents_md_render_works_from_primary_and_skips_in_graph_worktree() {
    let r = Repo::new();
    // Run `mdkg install --enable agents-md` in checkout mode: creates and registers `.worktrees/graph`.
    let (code, inst) = r.mdkg(&["install", "--enable", "agents-md", "--json"]);
    assert_eq!(code, 0, "install --enable agents-md: {inst}");
    let gwt = r.repo().join(".worktrees/graph");
    assert!(
        gwt.join(".mdkg/config.json").is_file(),
        "graph worktree missing"
    );

    // Put context markers in primary checkout's AGENTS.md (keeping install's instructions block + user prose).
    let primary_agents = r.repo().join("AGENTS.md");
    let before_agents = fs::read_to_string(&primary_agents).expect("read primary AGENTS.md");
    let marked_agents = format!(
        "{before_agents}\n<!-- mdkg:context:start -->\n<!-- mdkg:context:end -->\n\n## Local notes\n\nKeep me.\n"
    );
    fs::write(&primary_agents, &marked_agents).expect("write marked AGENTS.md");

    // Corrupt/modify primary checkout's UNCOMMITTED `.mdkg/config.json` (no pins, different max_bytes)
    // to prove `context render` never trusts the primary checkout's config.
    let primary_cfg = r.repo().join(".mdkg/config.json");
    let mut untrusted: Value =
        serde_json::from_slice(&fs::read(&primary_cfg).expect("primary cfg")).expect("json");
    untrusted["context"] = serde_json::json!({
        "session": {
            "max_bytes": 1024,
            "pins": []
        }
    });
    fs::write(
        &primary_cfg,
        serde_json::to_vec_pretty(&untrusted).expect("ser"),
    )
    .expect("write untrusted primary cfg");

    // Pin a global safety ruling AND a scoped pin inside `.worktrees/graph`.
    let (code, out) = r.run_in(
        &gwt,
        &[
            "context",
            "pin",
            A,
            "--by",
            "human:alice",
            "--priority",
            "safety",
            "--permanent",
            "--as",
            LEAD,
            "--ruling",
            "Global safety rule",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0, "pin global A in graph worktree: {out}");
    let (code, out) = r.run_in(
        &gwt,
        &[
            "context",
            "pin",
            B,
            "--by",
            "orchestrator",
            "--scope",
            "tag:web",
            "--permanent",
            "--as",
            "orchestrator",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0, "pin scoped B in graph worktree: {out}");
    assert!(gwt.join(".mdkg/context/tag-web.md").is_file());
    assert!(gwt.join(".mdkg/context/index.md").is_file());
    assert!(
        !r.repo().join(".mdkg/context").exists(),
        "primary checkout must not hold scoped context files"
    );

    // Snapshot `.worktrees/graph/AGENTS.md` to verify neither `render` nor `render --check`
    // ever creates or mutates it (m1).
    let gwt_agents_snap = fs::read(gwt.join("AGENTS.md")).ok();
    let assert_gwt_agents_unchanged = |stage: &str| {
        assert_eq!(
            fs::read(gwt.join("AGENTS.md")).ok(),
            gwt_agents_snap,
            "graph checkout AGENTS.md changed at {stage}"
        );
    };

    // 1. Running `context render` inside `.worktrees/graph` skips AGENTS.md.
    let (code, gwt_render) = r.run_in(&gwt, &["context", "render", "--json"], &[]);
    assert_eq!(code, 0, "render in graph worktree: {gwt_render}");
    let gwt_json: Value = serde_json::from_str(&gwt_render).expect("gwt json");
    assert_eq!(
        gwt_json["data"]["agents_md"]["action"], "skipped",
        "{gwt_render}"
    );
    assert!(
        gwt_json["data"]["agents_md"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("this is the graph checkout"),
        "{gwt_render}"
    );
    assert_gwt_agents_unchanged("after render in graph worktree");

    // 2. Running `context render --check` in the primary checkout fails exit 2 on AGENTS.md,
    //    strictly in-process (zero git spawns) and writing nothing.
    let tally = r.dir.join("primary-render.tally");
    fs::write(&tally, b"").expect("tally");
    let tally_var = tally.to_str().expect("utf-8");
    let (code, chk_before) = r.run_in(
        &r.repo(),
        &["context", "render", "--check", "--json"],
        &[("MDKG_SPAWN_TALLY", tally_var)],
    );
    assert_eq!(code, 2, "render --check before render: {chk_before}");
    assert!(chk_before.contains("context.block_differs"), "{chk_before}");
    assert!(chk_before.contains("AGENTS.md"), "{chk_before}");
    assert_eq!(
        fs::read(&tally).expect("tally"),
        b"",
        "render --check spawned git"
    );
    assert_eq!(
        fs::read_to_string(&primary_agents).expect("read"),
        marked_agents
    );
    assert_gwt_agents_unchanged("after render --check before render");

    // 3. Running `context render` in the primary checkout (no `--root`, no `--as`) succeeds exit 0,
    //    updates primary AGENTS.md from `.worktrees/graph`'s committed pins, and spawns no git.
    let (code, primary_render) = r.run_in(
        &r.repo(),
        &["context", "render", "--json"],
        &[("MDKG_SPAWN_TALLY", tally_var)],
    );
    assert_eq!(
        code, 0,
        "render in primary checkout must succeed: {primary_render}"
    );
    assert_eq!(
        fs::read(&tally).expect("tally"),
        b"",
        "clean-graph render in primary checkout spawned git"
    );
    let primary_json: Value = serde_json::from_str(&primary_render).expect("primary json");
    assert_eq!(
        primary_json["data"]["agents_md"]["action"], "updated",
        "{primary_render}"
    );
    let block = Repo::block(&r.repo());
    assert!(
        block.contains("### Safety rulings") && block.contains(A),
        "primary AGENTS.md missing committed safety ruling from graph worktree: {block}"
    );
    assert!(
        block.contains("Scoped context:"),
        "primary AGENTS.md missing scoped context hint: {block}"
    );
    let updated_agents = fs::read_to_string(&primary_agents).expect("updated");
    assert!(
        updated_agents.contains("## Local notes\n\nKeep me.\n"),
        "user prose outside markers was altered"
    );
    assert!(
        !r.repo().join(".mdkg/context").exists(),
        "primary checkout must not gain .mdkg/context/ files"
    );
    assert_gwt_agents_unchanged("after primary render");

    // 4. `context render --check` in the primary checkout now passes exit 0 with zero spawns.
    let (code, chk_after) = r.run_in(
        &r.repo(),
        &["context", "render", "--check", "--json"],
        &[("MDKG_SPAWN_TALLY", tally_var)],
    );
    assert_eq!(code, 0, "render --check after render: {chk_after}");
    assert_eq!(
        fs::read(&tally).expect("tally"),
        b"",
        "render --check after render spawned git"
    );
    assert_gwt_agents_unchanged("after primary render --check");

    // 5a. Staged drift in `.worktrees/graph` must fail closed from the primary checkout (m1/A-m2).
    let saved_web = fs::read(gwt.join(".mdkg/context/tag-web.md")).expect("tag-web");
    let staged_body = "<!-- mdkg:generated context -->\nstaged drift\n";
    let gwt_head_before_staged = r.git(&["-C", gwt.to_str().expect("utf-8"), "rev-parse", "HEAD"]);
    fs::write(gwt.join(".mdkg/context/tag-web.md"), staged_body).expect("write staged drift");
    r.git(&[
        "-C",
        gwt.to_str().expect("utf-8"),
        "add",
        ".mdkg/context/tag-web.md",
    ]);
    let (code, staged_err) = r.mdkg(&["context", "render", "--json"]);
    assert_ne!(
        code, 0,
        "m1: staged drift in graph checkout must fail closed from primary: {staged_err}"
    );
    assert_eq!(
        staged_err["diagnostics"][0]["code"], "io.write_failed",
        "A-m2: expected io.write_failed on staged drift: {staged_err}"
    );
    let staged_msg = staged_err["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        staged_msg.contains("graph worktree needs repair")
            && staged_msg.contains(".mdkg/context/tag-web.md"),
        "A-m2: expected graph worktree needs repair diagnostic naming .mdkg/context/tag-web.md: {staged_err}"
    );
    assert_eq!(
        r.git(&["-C", gwt.to_str().expect("utf-8"), "rev-parse", "HEAD"]),
        gwt_head_before_staged,
        "A-m2: HEAD in graph checkout must not move on staged drift refusal"
    );
    assert_eq!(
        format!(
            "{}\n",
            r.git(&[
                "-C",
                gwt.to_str().expect("utf-8"),
                "show",
                ":.mdkg/context/tag-web.md",
            ])
        ),
        staged_body,
        "A-m2: staged index blob must stay intact on refusal"
    );
    assert_eq!(
        fs::read_to_string(gwt.join(".mdkg/context/tag-web.md")).expect("wt bytes"),
        staged_body,
        "A-m2: working-tree bytes must stay intact on refusal"
    );
    r.git(&[
        "-C",
        gwt.to_str().expect("utf-8"),
        "reset",
        "-q",
        "--hard",
        "HEAD",
    ]);
    assert_eq!(
        fs::read(gwt.join(".mdkg/context/tag-web.md")).expect("restored"),
        saved_web
    );
    assert_gwt_agents_unchanged("after staged drift check");

    // 5b. Competing lease on `.mdkg/context/tag-web.md` blocks repair cleanly from primary (m1).
    fs::remove_file(gwt.join(".mdkg/context/tag-web.md")).expect("delete scope doc in gwt");
    let (code, chk_drift) = r.mdkg(&["context", "render", "--check", "--json"]);
    assert_eq!(
        code, 2,
        "render --check must catch gwt doc drift: {chk_drift}"
    );
    assert!(
        chk_drift["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains(".mdkg/context/tag-web.md"),
        "{chk_drift}"
    );
    let (code, claim_other) = r.mdkg(&[
        "claim",
        ".mdkg/context/tag-web.md",
        "--as",
        "other",
        "--json",
    ]);
    assert_eq!(code, 0, "claim by other: {claim_other}");
    let (code, blocked) = r.mdkg(&["context", "render", "--json"]);
    assert_ne!(
        code, 0,
        "m1: competing lease must block primary render repair: {blocked}"
    );
    assert_eq!(
        blocked["diagnostics"][0]["code"], "coord.lease_held",
        "{blocked}"
    );
    assert!(!gwt.join(".mdkg/context/tag-web.md").exists());
    let (code, rel_other) = r.mdkg(&[
        "release",
        ".mdkg/context/tag-web.md",
        "--as",
        "other",
        "--json",
    ]);
    assert_eq!(code, 0, "release other: {rel_other}");

    // 5c. Implicit actor preservation WITHOUT `--as` (M5):
    //     Claim `.mdkg/config.json` from primary checkout WITHOUT `--as` (implicit owner `"repo"`).
    //     Running `context render` from primary WITHOUT `--as` must reuse `"repo"`'s own lease
    //     (NOT derive `"graph"` from `.worktrees/graph` and self-conflict!) and keep it intact.
    let (code, claim_self) = r.mdkg(&["claim", ".mdkg/config.json", "--json"]);
    assert_eq!(code, 0, "implicit claim from primary: {claim_self}");
    let (code, rep) = r.mdkg(&["context", "render", "--json"]);
    assert_eq!(
        code, 0,
        "M5: primary render without --as must preserve implicit actor 'repo': {rep}"
    );
    assert!(gwt.join(".mdkg/context/tag-web.md").is_file());
    let (code, st) = r.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{st}");
    assert!(
        st["data"]["leases"]
            .as_array()
            .expect("leases")
            .iter()
            .any(|l| l["scope"] == ".mdkg/config.json" && l["owner"] == "repo"),
        "M5: pre-held implicit actor lease 'repo' must survive document-only render: {st}"
    );
    let (code, rel_self) = r.mdkg(&["release", ".mdkg/config.json", "--json"]);
    assert_eq!(code, 0, "release implicit config lease: {rel_self}");
    let (code, chk_ok) = r.mdkg(&["context", "render", "--check", "--json"]);
    assert_eq!(code, 0, "render --check after unstaged repair: {chk_ok}");
    assert_gwt_agents_unchanged("after unstaged repair without --as");

    // 6. Committed drift of `.mdkg/context/tag-web.md` inside `.worktrees/graph` + stale primary
    //    AGENTS.md: `render` from primary checkout WITHOUT `--as` commits repair in `.worktrees/graph`
    //    under caller's implicit actor `"repo"` (NOT `"graph"`) AND refreshes primary AGENTS.md.
    r.git(&[
        "-C",
        gwt.to_str().expect("utf-8"),
        "rm",
        "-q",
        ".mdkg/context/tag-web.md",
    ]);
    r.git(&[
        "-C",
        gwt.to_str().expect("utf-8"),
        "commit",
        "-q",
        "-m",
        "drop tag-web committed",
    ]);
    fs::write(&primary_agents, &marked_agents).expect("reset primary AGENTS.md");
    let (code, rep2) = r.mdkg(&["context", "render", "--json"]);
    assert_eq!(
        code, 0,
        "render from primary without --as must repair committed gwt doc drift: {rep2}"
    );
    assert_eq!(rep2["data"]["agents_md"]["action"], "updated", "{rep2}");
    assert!(gwt.join(".mdkg/context/tag-web.md").is_file());
    assert!(Repo::block(&r.repo()).contains(A));
    let (code, st2) = r.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{st2}");
    assert!(
        !st2.to_string().contains("\"owner\":\"graph\""),
        "M5: redirected render must not record lease/actor as 'graph': {st2}"
    );
    let (code, chk_ok2) = r.mdkg(&["context", "render", "--check", "--json"]);
    assert_eq!(code, 0, "render --check after committed repair: {chk_ok2}");
    assert_gwt_agents_unchanged("after committed repair without --as");

    // 7. Fail closed: non-context dirty `.mdkg/config.json` in `.worktrees/graph` freezes
    //    document repair from the primary checkout.
    let saved_gwt_cfg = fs::read(gwt.join(".mdkg/config.json")).expect("gwt cfg");
    fs::write(gwt.join(".mdkg/config.json"), "{}\n").expect("dirty gwt cfg");
    fs::remove_file(gwt.join(".mdkg/context/tag-web.md")).expect("delete doc");
    let (code, frozen) = r.mdkg(&["context", "render", "--json"]);
    assert_ne!(
        code, 0,
        "non-context dirty gwt config must fail closed from primary: {frozen}"
    );
    assert!(!gwt.join(".mdkg/context/tag-web.md").exists());
    fs::write(gwt.join(".mdkg/config.json"), saved_gwt_cfg).expect("restore gwt cfg");
    assert_gwt_agents_unchanged("after frozen check");

    // 8. Fail closed: corrupt/missing registered `.worktrees/graph` fails closed rather than
    //    falling back to primary checkout's `.mdkg/config.json`.
    fs::remove_file(gwt.join(".git")).expect("corrupt gwt .git");
    let (code, gone) = r.mdkg(&["context", "render", "--json"]);
    assert_ne!(
        code, 0,
        "corrupt registered graph checkout must fail closed: {gone}"
    );
    assert_gwt_agents_unchanged("after corrupt check");
}

/// Regression test for M3:
/// When an ancestor of the registered graph checkout is a symlink, BOTH
/// `context render --check` and `context render` from the primary checkout
/// must fail closed (matching install's worktree identity validator).
#[cfg(unix)]
#[test]
fn render_and_render_check_refuse_symlinked_registered_graph_checkout_ancestor() {
    let r = Repo::new();
    let (code, inst) = r.mdkg(&["install", "--enable", "agents-md", "--json"]);
    assert_eq!(code, 0, "install --enable agents-md: {inst}");
    let gwt = r.repo().join(".worktrees/graph");
    let (code, out) = r.run_in(
        &gwt,
        &[
            "context",
            "pin",
            A,
            "--by",
            "orchestrator",
            "--permanent",
            "--as",
            "orchestrator",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0, "pin A: {out}");

    let primary_agents = r.repo().join("AGENTS.md");
    let marked = format!(
        "{}\n<!-- mdkg:context:start -->\n<!-- mdkg:context:end -->\n",
        fs::read_to_string(&primary_agents).expect("read")
    );
    fs::write(&primary_agents, &marked).expect("write");

    // Move `.worktrees` to a real sibling directory and replace `.worktrees` with a symlink.
    // The final `.git` file inside `.worktrees/graph` is still a plain regular file pointing
    // back to `.git/worktrees/graph`, so only an ancestor-symlink check catches this!
    let real_wt_parent = r.dir.join("real-worktrees");
    fs::rename(r.repo().join(".worktrees"), &real_wt_parent).expect("move .worktrees");
    std::os::unix::fs::symlink(&real_wt_parent, r.repo().join(".worktrees"))
        .expect("symlink .worktrees");

    for args in [
        &["context", "show", "--json"][..],
        &["context", "render", "--check", "--json"],
        &["context", "render", "--json"],
    ] {
        let (code, out) = r.mdkg(args);
        assert_ne!(
            code, 0,
            "M3/A-m1: symlinked registered graph ancestor must fail closed for {args:?}: {out}"
        );
        assert_eq!(
            out["diagnostics"][0]["code"], "graph.identity_mismatch",
            "{args:?}: {out}"
        );
        assert_eq!(
            fs::read_to_string(&primary_agents).expect("read"),
            marked,
            "AGENTS.md must not be written on symlinked ancestor refusal"
        );
    }
}

/// Regression test for A-M1:
/// If a ref-mode `context prune` prepares a commit removing a missing pinned
/// node and an intervening commit restores that node on the graph ref before
/// publication/replay, exact-parent protection refuses silent CAS rebuild and
/// the restored node's pin survives.
#[test]
fn prune_ref_mode_refuses_stale_rebuild_when_missing_node_is_restored() {
    let r = ref_mode_repo();
    let (code, out) = r.pin(A, "orchestrator", &["--permanent"]);
    assert_eq!(code, 0, "pin A: {out}");

    // Delete A's committed node file on the graph ref so A is `missing` and prunable.
    let drop_on_graph = |rel: &str| {
        let tip = r.git(&["rev-parse", GRAPH]);
        let idx = r.dir.join("drop-idx");
        let run_idx = |args: &[&str]| {
            let out = r
                .isolated(
                    Command::new("git")
                        .arg("-C")
                        .arg(r.repo())
                        .env("GIT_INDEX_FILE", &idx)
                        .args(args),
                )
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_idx(&["read-tree", &tip]);
        run_idx(&["update-index", "--force-remove", rel]);
        let tree = run_idx(&["write-tree"]);
        let commit = r.git(&["commit-tree", &tree, "-p", &tip, "-m", "drop node A"]);
        r.git(&["update-ref", GRAPH, &commit, &tip]);
    };
    let rel_a = format!(".mdkg/design/{A}.md");
    drop_on_graph(&rel_a);

    // Prepare and record `context prune`, injecting failure right before `publish`
    // so the prepared prune intent stays pending in the journal.
    let (code, fail_out) = r.run_in(
        &r.repo(),
        &["context", "prune", "--as", "orchestrator", "--json"],
        &[("MDKG_FAIL_AFTER", "recorded")],
    );
    assert_ne!(
        code, 0,
        "expected injected failure after recorded: {fail_out}"
    );

    // Intervening commit restores node A on the graph ref WITHOUT touching `.mdkg/config.json`.
    put_on_graph(&r, &rel_a, &dec(A, "Rule one restored", "accepted", None));

    // Replaying pending intents via `renew` must refuse stale CAS rebuild (A-M1),
    // leaving A's pin intact!
    let (_code, _renew_out) = r.mdkg(&["renew", "--as", "orchestrator", "--json"]);
    let (code, show) = r.mdkg(&["context", "show", "--json"]);
    assert_eq!(code, 0, "context show after restored-node replay: {show}");
    let text = show["data"]["text"].as_str().expect("text");
    assert!(
        text.contains(A) && text.contains("Rule one restored"),
        "A-M1: restored node's pin must survive stale prune intent replay: {show}"
    );
}

/// Regression test for A-M4:
/// Unregistered primary checkouts created with `git init --separate-git-dir`
/// stay on the ordinary `config::set::run` path and cleanly repair generated
/// `.mdkg/context/*.md` files on `context render`.
#[test]
fn checkout_mode_separate_git_dir_primary_repairs_generated_context_docs() {
    for common_name in ["repository-data", ".git"] {
        let dir = common::temp::dir("mdkg-context-sep-git").canonical();
        fs::create_dir_all(dir.join("home")).expect("home");
        let checkout = dir.join("repo");
        fs::create_dir_all(&checkout).expect("repo");
        let common = dir.join(common_name);
        let r = Repo { dir };
        let git_sep = |args: &[&str]| {
            let out = r
                .isolated(Command::new("git").arg("-C").arg(&checkout).args(args))
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git_sep(&[
            "init",
            "-qb",
            "main",
            "--separate-git-dir",
            common.to_str().expect("utf-8"),
        ]);
        git_sep(&["config", "user.name", "Separate Git Test"]);
        git_sep(&["config", "user.email", "sep@example.invalid"]);
        fs::write(
            checkout.join("AGENTS.md"),
            "# Guide\n\n<!-- mdkg:context:start -->\n<!-- mdkg:context:end -->\n",
        )
        .expect("agents");
        git_sep(&["add", "-A"]);
        git_sep(&["commit", "-q", "-m", "code"]);

        let (code, out) = r.mdkg(&["init", "--json"]);
        assert_eq!(code, 0, "{common_name} init: {out}");
        let design = checkout.join(".mdkg/design");
        fs::create_dir_all(&design).expect("design");
        fs::write(
            design.join(format!("{A}.md")),
            dec(A, "Separate git rule", "accepted", None),
        )
        .expect("dec");
        git_sep(&["add", "-A"]);
        git_sep(&["commit", "-q", "-m", "graph"]);

        let (code, out) = r.mdkg(&[
            "context",
            "pin",
            A,
            "--by",
            "orchestrator",
            "--scope",
            "tag:web",
            "--permanent",
            "--as",
            "orchestrator",
            "--json",
        ]);
        assert_eq!(code, 0, "{common_name} pin: {out}");
        assert!(checkout.join(".mdkg/context/tag-web.md").is_file());

        // 1. Unstaged deletion repaired cleanly.
        fs::remove_file(checkout.join(".mdkg/context/tag-web.md")).expect("rm");
        let (code, out) = r.mdkg(&["context", "render", "--as", "orchestrator", "--json"]);
        assert_eq!(
            code, 0,
            "A-M4 ({common_name}): unstaged doc repair in --separate-git-dir failed: {out}"
        );
        assert!(checkout.join(".mdkg/context/tag-web.md").is_file());

        // 2. Committed deletion repaired cleanly.
        git_sep(&["rm", "-q", ".mdkg/context/tag-web.md"]);
        git_sep(&["commit", "-q", "-m", "drop doc"]);
        let (code, out) = r.mdkg(&["context", "render", "--as", "orchestrator", "--json"]);
        assert_eq!(
            code, 0,
            "A-M4 ({common_name}): committed doc repair in --separate-git-dir failed: {out}"
        );
        assert!(checkout.join(".mdkg/context/tag-web.md").is_file());

        let (code, chk) = r.mdkg(&["context", "render", "--check", "--json"]);
        assert_eq!(code, 0, "{common_name} render --check: {chk}");
    }
}
