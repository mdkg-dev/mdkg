//! `mdkg context` (MEMCUT, task-01a20f50-02bc): the session context's
//! pins, read from the committed graph against a recorded golden render,
//! the AGENTS.md block, and doctor's check, in checkout and graph-ref
//! mode. The interfaces' parity is the dispatcher's shared coverage
//! (contract, mcp, serve). Disposable repositories and homes only.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

mod common;

const A: &str = "dec-01a20f4d-0000-7000-8000-0000000000a1";
const B: &str = "dec-01a20f4d-0000-7000-8000-0000000000a2";
const C: &str = "dec-01a20f4d-0000-7000-8000-0000000000a3";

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

/// R1, R4 and R9: a fresh clone reads the recorded golden bytes, as text
/// and JSON, read-only or not, and AGENTS.md's committed block holds them;
/// the read-only read opens no store and starts no process.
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

/// R2 (review 1 F1, F2): the read and a pin see the committed graph only:
/// a title edited but not committed doesn't change the render, a node not
/// committed can't be pinned, and a node linked in from outside the graph
/// is never read.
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

    let fresh = "dec-01a20f4d-0000-7000-8000-0000000000a5";
    fs::write(
        r.repo().join(format!(".mdkg/design/{fresh}.md")),
        dec(fresh, "Not committed", "accepted", None),
    )
    .expect("fresh");
    let outside = r.dir.join("outside");
    fs::create_dir_all(&outside).expect("outside");
    let linked = "dec-01a20f4d-0000-7000-8000-0000000000a6";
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

/// R3, R4, R6 and R10 (review 1 F3, F7): every refusal is decided before
/// anything is opened: from a fresh clone, no commit, no changed file, the
/// config and AGENTS.md byte for byte, and no coordinator store made.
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
    let long = "rule-01a20f4d-0000-7000-8000-0000000000b1";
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
                "dec-01a20f4d-0000-7000-8000-000000000099",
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

/// Review 2 F14 and root's D3: the pins change only through `context pin`
/// and `unpin`. A worker's `config set` of a person's pin, and `config
/// unset` of the pins, are refused before anything is opened; a person's
/// pin is unpinned only by their coordinator, outside every turn, with
/// their words, and pinned likewise.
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

/// Review 1 F4: an unpin of a pin already gone changes nothing and still
/// rewrites the block, so a retry after a failed block write finishes it;
/// a broken block refuses the change before the config is committed.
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

/// R7: pin and unpin rewrite AGENTS.md's block in place, keep every other
/// byte, change nothing the second time, and doctor reports a hand edit.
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

/// R5: doctor fails on a stale pin, here a decision superseded after it
/// was pinned; the read renders it as one warning line.
#[test]
fn doctor_fails_on_a_stale_pin() {
    let r = Repo::new();
    assert_eq!(r.pin(A, "human:alice", &["--permanent"]).0, 0);
    let successor = "dec-01a20f4d-0000-7000-8000-0000000000a4";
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

/// R8: with no `context` key there's no output, doctor skips the check,
/// and AGENTS.md is left byte for byte.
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

/// Review 1 F5 and F8: in graph-ref mode a pin is published on the graph
/// ref and projected into the checkout's AGENTS.md; doctor judges the pins
/// at the graph ref, so a pin superseded there fails it; and a linked host
/// bound at the tip reads the context there in-process, starting no git.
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

    let successor = "dec-01a20f4d-0000-7000-8000-0000000000a4";
    put_on_graph(
        &r,
        &format!(".mdkg/design/{successor}.md"),
        &dec(successor, "Rule one, again", "accepted", Some(A)),
    );
    let check = context_check(&r);
    assert_eq!(check["status"], "error", "{check}");
    assert!(check["summary"].as_str().expect("summary").contains(A));

    let put_late = "dec-01a20f4d-0000-7000-8000-0000000000a5";
    put_on_graph(
        &r,
        &format!(".mdkg/design/{put_late}.md"),
        &dec(put_late, "Late", "accepted", None),
    );
    let mut options = Options::default();
    options.clock = || 1_795_521_600_000;
    let graph = Kernel::new(options)
        .open(&r.repo(), OpenOptions::default().read_only(true))
        .expect("opens read-only");
    assert_eq!(graph.mode(), Mode::Ref);
    let spawned = mdkg_git::git_runs();
    let _files = graph
        .bind_tip_files()
        .expect("binds")
        .expect("a ref-mode graph");
    let op = mdkg_api::find("context.show").expect("op");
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

/// CONTEXTRENDER: the AGENTS.md of a project whose session context was
/// written by hand between two sections, with markers placed around it.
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

/// CONTEXTRENDER R1: `context render` writes the block between the
/// markers AGENTS.md has, one dated line per pin in force, Rulings then
/// Working practices, each in the pinned order; every byte outside the
/// markers is kept, it starts no process, and a second run changes
/// nothing. It writes even with the AGENTS.md projection off.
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
                dec-01a20f4d-0000-7000-8000-0000000000a3 · permanent · Rule three\n- 2026-11-24 \
                · dec-01a20f4d-0000-7000-8000-0000000000a1 · permanent · Rule one\n\n### \
                Working practices\n\n- 2026-11-24 · dec-01a20f4d-0000-7000-8000-0000000000a2 · \
                until 2026-11-25 · Tonight's budget\n";
    assert_eq!(out["data"]["text"], want, "{out}");
    let path = r.repo().join("AGENTS.md");
    assert_eq!(fs::read_to_string(&path).expect("agents"), hand_with(want));
    let (code, again) = r.mdkg(&["context", "render", "--json"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["agents_md"]["action"], "unchanged", "{again}");
    assert_eq!(fs::read_to_string(&path).expect("agents"), hand_with(want));
}

/// CONTEXTRENDER R2: a pin past its `until` day is left out of the block
/// and reported as expired.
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

/// CONTEXTRENDER R3: `render --check` passes when the block is the
/// render, and fails without writing when it isn't.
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

/// CONTEXTRENDER N1: with no markers, a doubled block, or a rewrite that
/// would change text outside the markers, the render (and its check)
/// refuses and writes nothing.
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

/// CONTEXTRENDER N2: a pin whose node no longer resolves refuses the
/// render, naming it, and nothing is written.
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

/// CONTEXTRENDER review 1 F3: a refusal and a check take no lock (no file
/// appears in the git folder), and with no `context.session` the markers
/// are still checked while AGENTS.md is left byte for byte.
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

/// CONTEXTRENDER review 1 F1: a graph nested in a folder of a project
/// renders into the AGENTS.md in its own folder, and never touches the
/// project's AGENTS.md at the checkout's top; its check reads its own.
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
