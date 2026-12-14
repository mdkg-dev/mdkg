//! `mdkg entry` and `done`'s gate through the CLI, against real git: SHAs
//! resolve through the repository's common directory, classes come from agent
//! definitions, and `done` refuses while the gate fails.
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
mod common;

const NODE: &str = "task-0192f3a4-0000-7000-8000-00000000c104";
const NODE_PATH: &str = ".mdkg/work/task-ledger.md";
const GRAPH: &str = "0192f3a0-0000-7000-8000-000000000000";

/// The lease length a store these tests open in-process is created with:
/// the CLI's own default, two hours. The first open creates the store with
/// it, and a claim made after that lasts that long, so a short one let a
/// claim expire before `done` on a loaded machine (the flake in
/// `a_settle_refused_after_the_commit_leaves_it_unsettled_until_a_rerun`).
const STORE_TTL_MS: u64 = 2 * 60 * 60 * 1_000;

struct Fixture {
    dir: common::temp::Root,
    repo: PathBuf,
    home: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.dir.cleanup();
    }
}

fn agent(role: &str) -> String {
    json!({
        "schema": "mdkg.agent.v1",
        "harness": "codex",
        "role": role,
        "reports_to": "orchestrator",
        "mode": "auto"
    })
    .to_string()
}

/// Anchoring's view for [`Fixture::open_round`]: no main ref, so a node's
/// first round anchors.
struct NoMain(Vec<mdkg_coord_sqlite::entries::RequirementKey>);

impl mdkg_coord_sqlite::entries::Env for NoMain {
    fn round_requirements(&self) -> Option<&[mdkg_coord_sqlite::entries::RequirementKey]> {
        Some(&self.0)
    }

    fn node(
        &self,
        h: &str,
    ) -> Result<mdkg_coord_sqlite::ledger::NodeLink, mdkg_coord_sqlite::entries::EntryError> {
        mdkg_coord_sqlite::ledger::NodeLink::of(h)
            .map_err(|_| mdkg_coord_sqlite::entries::EntryError::NodeNotFound(h.into()))
    }
    fn commit(&self, sha: &str) -> Result<String, mdkg_coord_sqlite::entries::EntryError> {
        Ok(sha.into())
    }
    fn contains(&self, _a: &str, _h: &str) -> Result<bool, mdkg_coord_sqlite::entries::EntryError> {
        Ok(false)
    }
    fn holds(&self, _actor: &str, _role: &str) -> bool {
        false
    }
    fn main_tips(&self) -> Result<Option<Vec<String>>, mdkg_coord_sqlite::entries::EntryError> {
        Ok(None)
    }
}

impl Fixture {
    /// A git repository with one task node (with `body` under its front
    /// matter), a reviewer `rev` and a worker `wrk`, both reporting to
    /// `orchestrator`, all committed on main.
    fn new(body: &str) -> Self {
        let dir = common::temp::dir("mdkg-entry");
        let dir = dir.canonical();
        let f = Self {
            repo: dir.join("repo"),
            home: dir.join("home"),
            dir,
        };
        fs::create_dir_all(f.repo.join(".mdkg/work")).expect("entry fixture");
        fs::create_dir_all(f.repo.join(".mdkg/agents")).expect("entry fixture");
        fs::create_dir_all(&f.home).expect("entry fixture");
        fs::write(
            f.repo.join(".mdkg/config.json"),
            json!({
                "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
                "work": {"location": "git"}
            })
            .to_string(),
        )
        .expect("entry fixture");
        fs::write(f.repo.join(".mdkg/agents/rev.json"), agent("reviewer")).expect("agent");
        fs::write(f.repo.join(".mdkg/agents/wrk.json"), agent("worker")).expect("agent");
        f.write_node("todo", body);
        fs::write(f.repo.join(".gitignore"), ".worktrees/\n").expect("ignore");
        common::test_git::init(&f.repo, "main");
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "fixture"]);
        // The graph checkout, on mdkg-graph, which classes come from once
        // it's registered (checkout mode).
        f.git(&[
            "worktree",
            "add",
            "-q",
            ".worktrees/graph",
            "-b",
            "mdkg-graph",
        ]);
        f.git(&["config", &format!("mdkg.graph.{GRAPH}.worktree"), "graph"]);
        f
    }

    fn graph(&self) -> PathBuf {
        self.repo.join(".worktrees/graph")
    }

    /// Commits `text` at `path` in the graph checkout.
    fn commit_graph(&self, path: &str, text: &str) {
        let graph = self.graph();
        fs::write(graph.join(path), text).expect("graph write");
        let g = graph.to_str().expect("graph");
        self.git(&["-C", g, "add", path]);
        self.git(&["-C", g, "commit", "-qm", path]);
    }

    /// Brings the graph checkout up to main, as the graph follows main once
    /// work merges: goal reads answer from the graph checkout's HEAD.
    fn follow_main(&self) {
        let g = self.graph();
        let g = g.to_str().expect("graph");
        self.git(&["-C", g, "merge", "-q", "--ff-only", "main"]);
    }

    fn write_node(&self, status: &str, body: &str) {
        fs::write(
            self.repo.join(NODE_PATH),
            format!(
                "---\nid: {NODE}\ntype: task\ntitle: Ledger fixture\nstatus: {status}\n\
                 created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\n{body}"
            ),
        )
        .expect("node");
    }

    fn env<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        common::without_launcher_env(cmd)
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("CODEX_HOME", self.home.join(".codex"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env_remove("MDKG_RUN_MDKG")
            .env("MDKG_RUN_SECURITY", "/usr/bin/false")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self
            .env(&mut Command::new("git"))
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A commit of NODE's touching `path`, returning its full SHA: a review
    /// range over it holds the task's commit.
    fn commit(&self, path: &str, text: &str) -> String {
        let file = self.repo.join(path);
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, text).expect("write");
        self.git(&["add", path]);
        self.git(&["commit", "-qm", &format!("{path}\n\nTask: {NODE}")]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// Runs `mdkg --as <actor> <args> --json`: its exit code and envelope.
    fn run(&self, actor: &str, args: &[&str]) -> (i32, Value) {
        self.run_with(actor, args, &[])
    }

    /// [`Fixture::run`] with `vars` set in its environment.
    fn run_with(&self, actor: &str, args: &[&str], vars: &[(&str, &str)]) -> (i32, Value) {
        self.run_at(&self.repo, actor, args, vars)
    }

    /// [`Fixture::run_with`] run in the checkout `root`, as its working
    /// folder and `--root`.
    fn run_at(
        &self,
        root: &Path,
        actor: &str,
        args: &[&str],
        vars: &[(&str, &str)],
    ) -> (i32, Value) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        let out = self
            .env(&mut c)
            .current_dir(root)
            .envs(vars.iter().copied())
            .args(["--root", root.to_str().expect("root"), "--as", actor])
            .args(args)
            .arg("--json")
            .output()
            .expect("mdkg");
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "mdkg {args:?} printed no envelope ({e}): {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), envelope)
    }

    /// [`Fixture::run`] with a logging `git` first on PATH: the exit
    /// code and each `git` call the command started.
    fn run_logging_git(&self, actor: &str, args: &[&str]) -> (i32, Vec<String>) {
        use std::os::unix::fs::PermissionsExt;
        let shim = self.dir.join("shim");
        let git = shim.join("git");
        if !git.exists() {
            let real = self
                .env(&mut Command::new("/bin/sh"))
                .args(["-c", "command -v git"])
                .output()
                .expect("sh")
                .stdout;
            let real = String::from_utf8(real).expect("utf-8");
            fs::create_dir_all(&shim).expect("shim");
            fs::write(
                &git,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SPAWN_LOG\"\nexec {} \"$@\"\n",
                    real.trim()
                ),
            )
            .expect("shim");
            fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let log = self.dir.join("spawns.log");
        fs::write(&log, "").expect("log");
        let path = format!(
            "{}:{}",
            shim.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let (code, _) = self.run_with(
            actor,
            args,
            &[
                ("PATH", path.as_str()),
                ("SPAWN_LOG", log.to_str().expect("log")),
            ],
        );
        let calls = fs::read_to_string(&log).expect("log");
        (code, calls.lines().map(str::to_owned).collect())
    }

    fn ok(&self, actor: &str, args: &[&str]) -> Value {
        let (code, envelope) = self.run(actor, args);
        assert_eq!(code, 0, "mdkg {args:?}: {envelope:#}");
        envelope["data"].clone()
    }

    /// The code a refused command gave, with its exit code.
    fn refused(&self, actor: &str, args: &[&str]) -> (i32, String) {
        let (code, envelope) = self.run(actor, args);
        assert_ne!(code, 0, "mdkg {args:?} succeeded: {envelope:#}");
        let first = envelope["diagnostics"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["severity"] == "error"))
            .and_then(|d| d["code"].as_str())
            .unwrap_or_default()
            .to_string();
        (code, first)
    }

    /// Opens a review round over `base..head` on NODE as a review request
    /// `id` would (the mail call site isn't wired yet), as rev's.
    fn open_round(&self, base: &str, head: &str, id: &str) {
        self.open_round_for(base, head, id, &["rev", "rev2"]);
    }

    fn round_env(&self, id: &str) -> NoMain {
        let root = self.graph();
        let index = mdkg_graph::config::load(&root)
            .and_then(|config| mdkg_graph::index::build(&root, &config));
        let terms = index
            .ok()
            .and_then(|graph| graph.nodes.into_iter().find(|node| node.id == id))
            .map(|node| mdkg_api::entries::gate::requirement_keys(&node.body))
            .unwrap_or_default();
        NoMain(terms)
    }

    fn open_round_for(&self, base: &str, head: &str, id: &str, reviewers: &[&str]) {
        let mut store =
            mdkg_coord_sqlite::Store::open_for_repo(&self.repo, STORE_TTL_MS).expect("store");
        let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
        store
            .entry_open_round(
                &node,
                "review",
                (base, head),
                &reviewers.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
                "orchestrator",
                id,
                1,
                mdkg_coord_sqlite::entries::rounds::RoundKind::Code,
                &self.round_env(NODE),
            )
            .expect("round");
    }

    fn state(&self, entry: &str) -> String {
        let data = self.ok("rev", &["entry", "show", NODE, entry]);
        data["entry"]["state"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

#[test]
fn fix_and_verify_resolve_real_shas_through_the_common_directory() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix = f.commit("src/lib.rs", "fixed\n");
    let short = &fix[..10];
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", short]);
    let data = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(data["entry"]["state"], "fixed");
    assert_eq!(data["entry"]["fix"]["sha"], fix.as_str(), "{data:#}");
    let later = f.commit("src/other.rs", "later\n");
    f.open_round(&base, &later, "m1");
    f.ok("rev", &["entry", "verify", NODE, "F1", "--at", &later]);
    assert_eq!(f.state("F1"), "verified");
    // The verify recorded its fix commit set and paths, read through git:
    // the walk's base..fix and the fix commit's own paths.
    let data = f.ok("rev", &["entry", "show", NODE, "F1"]);
    let verified = &data["entry"]["verified"];
    assert_eq!(verified["fix_commits"], json!([fix]), "{data:#}");
    assert_eq!(verified["fix_paths"], json!(["src/lib.rs"]), "{data:#}");
    // A SHA that isn't in the repository is refused, never passed.
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Second",
        ],
    );
    let (_, code) = f.refused(
        "wrk",
        &[
            "entry",
            "fix",
            NODE,
            "F2",
            "--sha",
            "0123456789abcdef0123456789abcdef01234567",
        ],
    );
    assert_eq!(code, "entry.unknown_commit");
    // A verify at a SHA that doesn't hold the fix: not covered.
    let side_base = f.git(&["rev-parse", "HEAD~2"]);
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &later]);
    f.git(&["checkout", "--quiet", "--detach", &side_base]);
    let (_, code) = f.refused("rev", &["entry", "verify", NODE, "F2", "--at", &side_base]);
    assert_eq!(code, "entry.not_covered");
}

/// K6 through the CLI and real git: `entry attest` records a worker's
/// attestation and leaves the finding fixed; the gate passes
/// `fixes_unverified` only once main holds the fix commit, naming the
/// finding under `attested`, as text too. With no closed round, the fix
/// is `not_covered` all the same.
#[test]
fn an_attested_fix_settles_the_gate_once_main_holds_it() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &["entry", "add", NODE, "--kind", "finding", "--title", "Leak"],
    );
    // Landed with no review round: attested and on main, still
    // `not_covered`.
    let fix0 = f.commit("src/early.rs", "fixed\n");
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix0]);
    f.ok("wrk", &["entry", "attest", NODE, "F1", "--at", &fix0]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let failures = &envelope["data"]["failures"];
    assert_eq!(failures.as_array().map(Vec::len), Some(1), "{envelope:#}");
    assert_eq!(failures[0]["reason"], "not_covered", "{envelope:#}");
    assert_eq!(
        envelope["data"]["attested"][0]["entry"], "F1",
        "{envelope:#}"
    );
    // Review 2's round closes clean over a later change; the finding's
    // final fix comes after it, on the worker's branch.
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Leak 2",
        ],
    );
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &fix0]);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "--quiet", "-b", "agent/w"]);
    let reviewed = f.commit("src/reviewed.rs", "reviewed\n");
    f.open_round_for(&base, &reviewed, "m1", &["rev"]);
    let range = format!("{base}..{reviewed}");
    f.ok(
        "rev",
        &[
            "entry",
            "complete",
            NODE,
            "V1",
            "--range",
            &range,
            "--verdict",
            "clean",
        ],
    );
    f.ok("rev", &["entry", "reopen", NODE, "F2", "--at", &reviewed]);
    let fix = f.commit("src/lib.rs", "fixed\n");
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &fix]);
    f.ok("wrk", &["entry", "attest", NODE, "F2", "--at", &fix]);
    let data = f.ok("rev", &["entry", "show", NODE, "F2"]);
    assert_eq!(data["entry"]["state"], "fixed", "{data:#}");
    assert_eq!(data["entry"]["attested"]["sha"], fix.as_str(), "{data:#}");
    assert_eq!(data["entry"]["attested"]["by"], "wrk", "{data:#}");
    // Not on main yet: still unverified.
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        envelope["data"]["failures"][0]["reason"], "fixes_unverified",
        "{envelope:#}"
    );
    // A wave lands it on main: the attestation settles condition 2.
    f.git(&["checkout", "--quiet", "main"]);
    f.git(&["merge", "--quiet", "--no-ff", "--no-edit", "agent/w"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    assert_eq!(data["attested"][1]["entry"], "F2", "{data:#}");
    assert_eq!(
        data["attested"][1]["commits"],
        json!([
            {"commit": fix0, "by": "main", "tip": merge},
            {"commit": fix, "by": "main", "tip": merge},
        ]),
        "{data:#}"
    );
    assert_eq!(f.state("F2"), "fixed");
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut c)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "rev"])
        .args(["entry", "gate", NODE])
        .output()
        .expect("gate");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!("attested: F2 at {fix} by wrk, not verified")),
        "{text}"
    );
    // A reviewer may not attest.
    let (_, code) = f.refused("rev", &["entry", "attest", NODE, "F1", "--at", &fix]);
    assert_eq!(code, "entry.not_allowed");
}

/// Through the CLI and real git: a requirement review 2 left unmet, fixed
/// after it on a reviewed path, is attested by the worker with its fix
/// commits (`--commits a,b`) and stays unmet; the gate passes once main holds
/// the fix, naming the requirement under `attested`, as text too, and the fix
/// covers itself. Without a fix commit, with one the verdict's head holds, or
/// before it lands, it doesn't.
#[test]
fn an_attested_unmet_requirement_settles_the_gate_once_main_holds_its_fix() {
    let f = Fixture::new("Body.\n\n# Requirements\n\n- R1: The thing shall work.\n");
    let base = f.commit("src/a.rs", "first\n");
    f.git(&["checkout", "--quiet", "-b", "agent/w"]);
    let reviewed = f.commit("src/a.rs", "reviewed\n");
    f.open_round_for(&base, &reviewed, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &reviewed);
    f.ok(
        "rev",
        &[
            "entry", "req", NODE, "R1", "--state", "unmet", "--at", &reviewed,
        ],
    );
    let first = f.commit("src/a.rs", "half fixed\n");
    let fix = f.commit("src/a.rs", "fixed\n");
    let (_, code) = f.refused("wrk", &["entry", "attest", NODE, "R1", "--at", &fix]);
    assert_eq!(code, "entry.bad_op");
    // The reviewed head itself isn't a fix after the verdict.
    let (_, code) = f.refused(
        "wrk",
        &[
            "entry",
            "attest",
            NODE,
            "R1",
            "--at",
            &fix,
            "--commits",
            &reviewed,
        ],
    );
    assert_eq!(code, "entry.bad_transition");
    let both = format!("{first},{fix}");
    f.ok(
        "wrk",
        &[
            "entry",
            "attest",
            NODE,
            "R1",
            "--at",
            &fix,
            "--commits",
            &both,
        ],
    );
    let data = f.ok("rev", &["entry", "show", NODE, "R1"]);
    assert_eq!(data["entry"]["state"], "unmet", "{data:#}");
    assert_eq!(
        data["entry"]["attested"]["commits"],
        json!([first, fix]),
        "{data:#}"
    );
    // Not on main yet: still open, and the fix's change isn't covered.
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let reasons: Vec<&str> = envelope["data"]["failures"]
        .as_array()
        .expect("failures")
        .iter()
        .filter_map(|f| f["reason"].as_str())
        .collect();
    assert_eq!(
        reasons,
        ["not_covered", "requirements_open"],
        "{envelope:#}"
    );
    // A wave lands it on main: the attestation settles the requirement.
    f.git(&["checkout", "--quiet", "main"]);
    f.git(&["merge", "--quiet", "--no-ff", "--no-edit", "agent/w"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    assert_eq!(
        data["attested"],
        json!([{
            "entry": "R1", "by": "wrk", "sha": fix,
            "commits": [
                {"commit": first, "by": "main", "tip": merge},
                {"commit": fix, "by": "main", "tip": merge},
            ],
        }]),
        "{data:#}"
    );
    assert_eq!(f.state("R1"), "unmet");
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut c)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "rev"])
        .args(["entry", "gate", NODE])
        .output()
        .expect("gate");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!("attested: R1 at {fix} by wrk, not met")),
        "{text}"
    );
}

fn add_medium_finding(f: &Fixture) {
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Defect",
            "--severity",
            "medium",
        ],
    );
}

#[test]
fn the_gate_json_fails_for_a_single_open_medium_finding() {
    let f = Fixture::new("Body.\n");
    assert_eq!(f.ok("rev", &["entry", "gate", NODE])["ok"], true);
    add_medium_finding(&f);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    let data = &envelope["data"];
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(data["ok"], false, "{data:#}");
    assert_eq!(
        data["failures"].as_array().map(Vec::len),
        Some(1),
        "{data:#}"
    );
    assert_eq!(data["failures"][0]["reason"], "findings_open");
    assert_eq!(data["failures"][0]["items"], json!(["F1"]));
}

#[test]
fn the_gate_lists_open_reopened_and_disputed_findings_together() {
    let f = Fixture::new("Body.\n");
    for (title, severity) in [
        ("Open defect", "minor"),
        ("Still broken", "info"),
        ("Disagreed", "minor"),
        ("Major defect", "major"),
    ] {
        f.ok(
            "rev",
            &[
                "entry",
                "add",
                NODE,
                "--kind",
                "finding",
                "--title",
                title,
                "--severity",
                severity,
            ],
        );
    }
    f.ok("wrk", &["claim", NODE]);
    let fix = f.commit("src/a.rs", "attempted fix\n");
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &fix]);
    f.ok("rev", &["entry", "reopen", NODE, "F2", "--at", &fix]);
    f.ok(
        "wrk",
        &["entry", "reject", NODE, "F3", "--reason", "Intended"],
    );
    f.ok(
        "rev",
        &["entry", "dispute", NODE, "F3", "--reason", "Still fails"],
    );
    assert_eq!(f.state("F2"), "reopened");
    assert_eq!(f.state("F3"), "disputed");

    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    let data = &envelope["data"];
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(data["ok"], false, "{data:#}");
    assert_eq!(
        data["failures"].as_array().map(Vec::len),
        Some(1),
        "{data:#}"
    );
    assert_eq!(data["failures"][0]["reason"], "findings_open");
    assert_eq!(
        data["failures"][0]["items"],
        json!(["F1", "F2", "F3", "F4"])
    );
}

/// The severity from which a fixed, unverified finding fails is the graph's
/// committed `coordination.close.blocking_severity`.
#[test]
fn the_close_gates_blocking_severity_is_the_graphs_committed_setting() {
    let f = Fixture::new("Body.\n");
    let with = |close: Value| {
        let config = json!({
            "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
            "work": {"location": "git"}, "coordination": {"close": close}
        })
        .to_string();
        f.commit(".mdkg/config.json", &config);
        f.commit_graph(".mdkg/config.json", &config);
    };
    for (title, severity) in [("nit", "minor"), ("bug", "major")] {
        let args = ["entry", "add", NODE, "--kind", "finding", "--title", title];
        f.ok("rev", &[&args[..], &["--severity", severity]].concat());
    }
    f.ok("wrk", &["claim", NODE]);
    let fix = f.commit("src/a.rs", "fixed\n");
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix]);
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &fix]);
    for (value, failures, warnings) in [
        ("major", json!(["F2"]), json!(["F1"])),
        ("minor", json!(["F1", "F2"]), Value::Null),
        ("info", json!(["F1", "F2"]), Value::Null),
    ] {
        with(json!({ "blocking_severity": value }));
        let (_, envelope) = f.run("rev", &["entry", "gate", NODE]);
        let data = &envelope["data"];
        assert_eq!(
            data["failures"][0]["reason"], "fixes_unverified",
            "{value}: {data:#}"
        );
        assert_eq!(data["failures"][0]["items"], failures, "{value}: {data:#}");
        assert_eq!(data["warnings"][0]["items"], warnings, "{value}: {data:#}");
    }
    for bad in ["blocker", "critical"] {
        with(json!({ "blocking_severity": bad }));
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_ne!(code, 0, "{bad}: {envelope:#}");
        assert!(
            envelope["diagnostics"][0]["message"]
                .as_str()
                .is_some_and(|m| m.contains("coordination.close.blocking_severity")),
            "{bad}: {envelope:#}"
        );
    }
}

/// A severity word outside the four fails closed as `major` wherever the
/// threshold applies, the same whichever interface recorded it. Every open
/// finding blocks, so the five are fixed and left unverified: a finding
/// recorded `high` by the CLI and one recorded `critical` over MCP both fail
/// `entry gate`'s `fixes_unverified` at the default, as the major one does
/// and the minor and info ones don't; with the blocking severity at `minor`
/// the minor one fails it too, and the info one still doesn't. MCP's
/// `entry_gate` gives the same verdict as the CLI.
#[test]
fn an_unknown_severity_word_blocks_the_gate_like_major_from_cli_and_mcp() {
    let f = Fixture::new("Body.\n");
    let add = |title: &str, severity: &str| {
        let args = ["entry", "add", NODE, "--kind", "finding", "--title", title];
        f.ok("rev", &[&args[..], &["--severity", severity]].concat());
    };
    add("cli high", "high");
    let over_mcp = f.mcp_call(
        "rev",
        "entry_add",
        json!({"node": NODE, "kind": "finding", "title": "mcp critical", "severity": "critical"}),
        &[],
    );
    assert_eq!(over_mcp["ok"], true, "{over_mcp:#}");
    add("plain major", "major");
    add("a minor", "minor");
    add("an info", "info");
    let listed = f.ok("rev", &["entry", "list", NODE]);
    let severities: Vec<(&str, &str)> = listed["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| (e["id"].as_str().unwrap(), e["severity"].as_str().unwrap()))
        .collect();
    assert_eq!(
        severities,
        [
            ("F1", "high"),
            ("F2", "critical"),
            ("F3", "major"),
            ("F4", "minor"),
            ("F5", "info")
        ],
        "stored as recorded, never rewritten: {listed:#}"
    );
    f.ok("wrk", &["claim", NODE]);
    let fix = f.commit("src/a.rs", "fixed\n");
    for entry in ["F1", "F2", "F3", "F4", "F5"] {
        f.ok("wrk", &["entry", "fix", NODE, entry, "--sha", &fix]);
    }
    let open = |envelope: &Value| -> Vec<Value> {
        envelope["data"]["failures"]
            .as_array()
            .expect("failures")
            .iter()
            .filter(|failure| failure["reason"] == "fixes_unverified")
            .map(|failure| failure["items"].clone())
            .collect()
    };
    let (_, cli) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(cli["data"]["ok"], false, "{cli:#}");
    assert_eq!(open(&cli), vec![json!(["F1", "F2", "F3"])], "{cli:#}");
    let mcp = f.mcp_call("rev", "entry_gate", json!({"node": NODE}), &[]);
    assert_eq!(open(&mcp), open(&cli), "{mcp:#}");
    let config = json!({
        "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
        "work": {"location": "git"},
        "coordination": {"close": {"blocking_severity": "minor"}}
    })
    .to_string();
    f.commit(".mdkg/config.json", &config);
    f.commit_graph(".mdkg/config.json", &config);
    let (_, at_minor) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(
        open(&at_minor),
        vec![json!(["F1", "F2", "F3", "F4"])],
        "{at_minor:#}"
    );
}

/// Through the CLI and real git: review 2 reported a finding no one recorded
/// on the ledger, fixed after its round on a reviewed path. `entry attest`
/// with `--title` and no entry records it as the worker's, fixed by
/// `--commits` and attested at `--at`, and the gate passes once main holds
/// the fix, covering the path as a recorded finding's attested fix does; the
/// finding stays `fixed`. A commit the round's head holds is refused, a
/// worker can't `add` a finding, and a reviewer can't attest.
#[test]
fn a_fix_no_one_recorded_is_attested_by_recording_its_finding() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.commit("src/a.rs", "first\n");
    f.git(&["checkout", "--quiet", "-b", "agent/w"]);
    let reviewed = f.commit("src/a.rs", "reviewed\n");
    f.open_round_for(&base, &reviewed, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &reviewed);
    let fix = f.commit("src/a.rs", "fixed\n");
    let attest = |commits: &str| {
        vec![
            "entry",
            "attest",
            NODE,
            "--title",
            "clippy type_complexity",
            "--severity",
            "minor",
            "--at",
            fix.as_str(),
            "--commits",
        ]
        .into_iter()
        .map(str::to_string)
        .chain([commits.to_string()])
        .collect::<Vec<_>>()
    };
    fn args(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }
    // A worker records no finding as a reviewer does.
    let (_, code) = f.refused(
        "wrk",
        &["entry", "add", NODE, "--kind", "finding", "--title", "x"],
    );
    assert_eq!(code, "entry.not_allowed");
    // The reviewed head is no fix after the review.
    let (_, code) = f.refused("wrk", &args(&attest(&reviewed)));
    assert_eq!(code, "entry.bad_transition");
    // A reviewer records findings with `entry add`; it may not attest.
    let (_, code) = f.refused("rev", &args(&attest(&fix)));
    assert_eq!(code, "entry.not_allowed");
    let data = f.ok("wrk", &args(&attest(&fix)));
    let ops: Vec<&str> = data["results"][0]["changed"]
        .as_array()
        .expect("changed")
        .iter()
        .filter_map(|c| c["op"].as_str())
        .collect();
    assert_eq!(ops, ["open", "fix", "attest"], "{data:#}");
    let data = f.ok("rev", &["entry", "show", NODE, "F1"]);
    let entry = &data["entry"];
    assert_eq!(entry["state"], "fixed", "{data:#}");
    assert_eq!(entry["severity"], "minor", "{data:#}");
    assert_eq!(entry["opened"]["by"], "wrk", "{data:#}");
    assert_eq!(
        entry["recorded"],
        json!({"via": "attest", "round": "V1"}),
        "{data:#}"
    );
    assert_eq!(entry["attested"]["sha"], fix.as_str(), "{data:#}");
    assert_eq!(entry["fix_commits"], json!([fix]), "{data:#}");
    // Not on main yet: the fix's change isn't covered.
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    // A wave lands it on main. Unconfirmed, it settles nothing and
    // covers nothing.
    f.git(&["checkout", "--quiet", "main"]);
    f.git(&["merge", "--quiet", "--no-ff", "--no-edit", "agent/w"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    // A minor one, its `unconfirmed` is a warning; the path it changed
    // stays `not_covered`, which fails.
    let reasons = |key: &str| -> Vec<String> {
        envelope["data"][key]
            .as_array()
            .expect(key)
            .iter()
            .filter_map(|f| f["reason"].as_str().map(str::to_string))
            .collect()
    };
    assert_eq!(reasons("failures"), ["not_covered"], "{envelope:#}");
    assert_eq!(reasons("warnings"), ["unconfirmed"], "{envelope:#}");
    assert_eq!(envelope["data"]["warnings"][0]["items"], json!(["F1"]));
    // Its recorder can't confirm it, nor can a reviewer; its coordinator
    // can.
    for actor in ["wrk", "rev"] {
        let (_, code) = f.refused(actor, &["entry", "confirm", NODE, "F1"]);
        assert_eq!(code, "entry.not_allowed", "{actor}");
    }
    f.ok("orchestrator", &["entry", "confirm", NODE, "F1"]);
    let data = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(
        data["entry"]["recorded"]["confirmed"]["by"], "orchestrator",
        "{data:#}"
    );
    // Confirmed, the landed attested fix covers itself.
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    assert_eq!(data["attested"][0]["entry"], "F1", "{data:#}");
    assert_eq!(f.state("F1"), "fixed");
}

/// `entry decide --evidence`, repeatable: a commit (by a short SHA, stored
/// full), a place and a URL, typed on the entry that `entry show` and
/// `entry list --json` return. A superseding decision carries its own and
/// the superseded one keeps its.
#[test]
fn a_decisions_evidence_is_typed_and_shown() {
    let f = Fixture::new("Body.\n");
    let bench = f.commit("bench/store.txt", "wal: 2x\n");
    f.ok(
        "rev",
        &[
            "entry",
            "decide",
            NODE,
            "--title",
            "Use sqlite",
            "--evidence",
            &bench[..10],
            "--evidence",
            "src/store.rs:42",
            "--evidence",
            "https://example.com/bench/7",
        ],
    );
    let want = json!([
        {"kind": "commit", "sha": bench},
        {"kind": "anchor", "path": "src/store.rs", "line": 42},
        {"kind": "url", "url": "https://example.com/bench/7"},
    ]);
    let shown = f.ok("rev", &["entry", "show", NODE, "D1"]);
    assert_eq!(shown["entry"]["evidence"], want, "{shown:#}");
    let listed = f.ok("rev", &["entry", "list", NODE]);
    let d1 = listed["entries"]
        .as_array()
        .and_then(|a| a.iter().find(|e| e["id"] == "D1"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(d1["evidence"], want, "{listed:#}");
    f.ok(
        "rev",
        &[
            "entry",
            "decide",
            NODE,
            "--title",
            "Use wal",
            "--supersedes",
            "D1",
            "--evidence",
            "docs/wal.md",
        ],
    );
    let d2 = f.ok("rev", &["entry", "show", NODE, "D2"]);
    assert_eq!(
        d2["entry"]["evidence"],
        json!([{"kind": "anchor", "path": "docs/wal.md", "line": null}]),
        "{d2:#}"
    );
    let d1 = f.ok("rev", &["entry", "show", NODE, "D1"]);
    assert_eq!(d1["entry"]["state"], "superseded");
    assert_eq!(d1["entry"]["evidence"], want, "{d1:#}");
    // Only decisions take it: the refusal names the flag.
    let (code, envelope) = f.run(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "t",
            "--evidence",
            "src/a.rs",
        ],
    );
    assert_eq!(code, 1, "{envelope:#}");
    let hint = envelope["diagnostics"][0]["hint"]
        .as_str()
        .unwrap_or_default();
    assert!(hint.starts_with("check `--evidence`"), "{envelope:#}");
    // A URL that looks like it carries a credential is refused, unwritten.
    let token = concat!("gh", "p_", "abcdefghijklmnopqrstuvwxyz0123456789");
    let url = format!("https://example.com/x?token={token}");
    let (_, envelope) = f.run(
        "rev",
        &["entry", "decide", NODE, "--title", "t", "--evidence", &url],
    );
    assert_eq!(envelope["diagnostics"][0]["code"], "msg.secret_refused");
    assert!(!envelope.to_string().contains(token), "{envelope:#}");
}

/// The gate's condition 2 through git: a verified fix landed by a merge is
/// contained; `done`'s own edit of the node file after the landing is a graph
/// write, and a later direct change to a landed path fails.
#[test]
fn the_gate_compares_the_reviewed_walk_at_head() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.landed(|| {
        let fix = f.commit("src/lib.rs", "fixed\n");
        f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix]);
        // The round also reviews an edit to the node's own body.
        f.write_node("todo", "Body, reviewed.\n");
        let head = f.commit(
            NODE_PATH,
            &std::fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
        );
        f.open_round_for(&base, &head, "m1", &["rev"]);
        f.ok("rev", &["entry", "verify", NODE, "F1", "--at", &head]);
        complete_clean(&f, "V1", &base, &head);
        head
    });
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    // `done`'s own edits to the node file don't count.
    let done = std::fs::read_to_string(f.repo.join(NODE_PATH))
        .expect("node")
        .replace("status: todo", "status: done")
        .replace(
            "updated: 2026-10-29T00:00:00.000Z",
            "updated: 2026-10-30T00:00:00.000Z",
        )
        + "# Ledger\n\n<!-- mdkg:ledger begin upto=5 -->\n- F1 major verified@0123456789ab by rev: Broken\n<!-- mdkg:ledger end -->\n";
    f.commit(NODE_PATH, &done);
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    // A later change to a reviewed path fails on content.
    f.commit("src/lib.rs", "changed after review\n");
    // A failed gate is a check that found errors: exit 2, the envelope not
    // ok, its data still the answer.
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(envelope["ok"], false, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.gate_failed",
        "{envelope:#}"
    );
    let data = envelope["data"].clone();
    assert_eq!(data["ok"], false, "{data:#}");
    let failure = &data["failures"][0];
    assert_eq!(failure["reason"], "not_covered", "{data:#}");
    assert_eq!(failure["data"]["paths"], json!(["src/lib.rs"]), "{data:#}");
    assert_eq!(failure["data"]["final"], head.as_str(), "{data:#}");
    // As text, its data prints one field a line, never JSON (review of
    // 4d8a588f).
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut c)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "rev"])
        .args(["entry", "gate", NODE])
        .output()
        .expect("gate");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("\n    data:\n"), "{text}");
    assert!(
        text.contains("\n      paths:\n        - src/lib.rs\n"),
        "{text}"
    );
    assert!(text.contains(&format!("\n      final: {head}\n")), "{text}");
    assert!(!text.contains('{') && !text.contains('"'), "{text}");
}

#[test]
fn the_gate_at_an_unknown_sha_is_refused_never_checked_at_head() {
    let f = Fixture::new("Body.\n");
    let head = f.git(&["rev-parse", "HEAD"]);
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["at"], head.as_str());
    assert_eq!(data["ok"], true);
    let data = f.ok("rev", &["entry", "gate", NODE, "--at", &head[..12]]);
    assert_eq!(data["at"], head.as_str());
    for bad in [
        "0123456789abcdef0123456789abcdef01234567",
        "main",
        "deadbeefx",
    ] {
        let (_, code) = f.refused("rev", &["entry", "gate", NODE, "--at", bad]);
        assert_eq!(code, "entry.unknown_commit", "--at {bad}");
    }
}

#[test]
fn classes_come_from_the_graph_branch_not_the_checkout() {
    let f = Fixture::new("Body.\n");
    // The graph checkout defines a new reviewer this checkout lacks.
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    assert!(!f.repo.join(".mdkg/agents/rev2.json").exists());
    // And the checkout edits its worker into a reviewer, uncommitted.
    fs::write(f.repo.join(".mdkg/agents/wrk.json"), agent("reviewer")).expect("agent");
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix = f.commit("src/lib.rs", "fixed\n");
    f.open_round(&base, &fix, "m1");
    for (actor, title) in [("rev2", "From rev2"), ("wrk", "From wrk")] {
        let (code, envelope) = f.run(
            actor,
            &["entry", "add", NODE, "--kind", "finding", "--title", title],
        );
        if actor == "rev2" {
            assert_eq!(
                code, 0,
                "a graph-branch reviewer adds findings: {envelope:#}"
            );
        } else {
            assert_ne!(
                code, 0,
                "the checkout's edit makes no reviewer: {envelope:#}"
            );
        }
    }
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix]);
    let (_, code) = f.refused("wrk", &["entry", "verify", NODE, "F1", "--at", &fix]);
    assert_eq!(code, "entry.not_allowed");
    f.ok("rev2", &["entry", "verify", NODE, "F1", "--at", &fix]);
    assert_eq!(f.state("F1"), "verified");
}

#[test]
fn a_ref_named_like_a_hex_prefix_is_never_taken_for_a_sha() {
    let f = Fixture::new("Body.\n");
    let head = f.git(&["rev-parse", "HEAD"]);
    // A branch and a tag whose names look like SHA prefixes no object has.
    let fake = if head.starts_with("deadbeef") {
        "cafef00d"
    } else {
        "deadbeef"
    };
    f.git(&["branch", fake]);
    f.git(&["tag", "abcdef12"]);
    for name in [fake, "abcdef12"] {
        let (_, code) = f.refused("rev", &["entry", "gate", NODE, "--at", name]);
        assert_eq!(code, "entry.unknown_commit", "--at {name}");
    }
    // A real abbreviation still resolves, to the commit.
    let data = f.ok("rev", &["entry", "gate", NODE, "--at", &head[..9]]);
    assert_eq!(data["at"], head.as_str());
}

fn refused_class(f: &Fixture, actor: &str) -> String {
    let (_, code) = f.refused(
        actor,
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Refused",
        ],
    );
    code
}

/// Class refusals explain the current lease state without granting another
/// class. The CLI's text and JSON paths share the same diagnostic.
#[test]
fn a_class_refusal_names_the_rule_live_holder_and_previous_worker() {
    let f = Fixture::new("Body.\n");
    let args = ["entry", "decide", NODE, "--title", "Choose a direction"];
    let refused = |actor: &str, holder: &str, previous: &str| {
        let (code, envelope) = f.run(actor, &args);
        assert_eq!(code, 5, "{envelope:#}");
        let diagnostic = &envelope["diagnostics"][0];
        assert_eq!(diagnostic["code"], "entry.not_allowed");
        assert!(diagnostic["message"].as_str().unwrap().contains("other"));
        let hint = diagnostic["hint"].as_str().expect("hint");
        let facts = [
            format!("node `{NODE}`"),
            format!("live holder: {holder}"),
            format!("most recent worker: {previous}"),
        ];
        for want in &facts {
            assert!(hint.contains(want), "missing {want}: {envelope:#}");
        }
        for want in [
            "Who may record this entry",
            "reports_to",
            "claim",
            "body",
            "--as human:<name>",
        ] {
            assert!(hint.contains(want), "missing {want}: {envelope:#}");
        }
        let out = f
            .env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .args(["--root", f.repo.to_str().expect("root"), "--as", actor])
            .args(args)
            .output()
            .expect("text refusal");
        assert_eq!(out.status.code(), Some(5));
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        for want in &facts {
            assert!(text.contains(want), "missing {want}: {text}");
        }
        assert!(text.contains(hint), "{text}");
    };
    refused("orchestrator", "none", "none");
    f.ok("wrk", &["claim", NODE]);
    refused("outsider", "`wrk`", "`wrk`");
    f.ok("wrk", &["release", NODE]);
    refused("outsider", "none", "`wrk`");
    assert_eq!(f.ok("wrk", &["entry", "list", NODE])["entries"], json!([]));
    // Historical coordination stays allowed, while owning one's own node
    // continues to take coordinator authority away, including after release.
    f.ok("orchestrator", &args);
    f.ok("orchestrator", &["claim", NODE]);
    refused("orchestrator", "`orchestrator`", "`orchestrator`");
    f.ok("orchestrator", &["release", NODE]);
    refused("orchestrator", "none", "`orchestrator`");
    let entries = f.ok("wrk", &["entry", "list", NODE]);
    assert_eq!(entries["entries"].as_array().expect("entries").len(), 1);
    assert_eq!(entries["entries"][0]["id"], "D1");
}

/// `entry req --help` and `entry fix --help` list only the flags their
/// ops accept: `req` takes `--at`, never `--sha`, and `fix` takes
/// `--sha`, never `--text`. Either flag given anyway is refused, naming
/// it, as the help now implies.
#[test]
fn op_help_lists_only_the_flags_its_op_accepts() {
    let help = |op: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_mdkg"))
            .args(["entry", op, "--help"])
            .output()
            .expect("mdkg");
        assert!(out.status.success(), "entry {op} --help");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let flag = |text: &str, f: &str| text.lines().any(|l| l.trim_start().starts_with(f));
    let req = help("req");
    assert!(!flag(&req, "--sha "), "{req}");
    assert!(flag(&req, "--at "), "{req}");
    assert!(flag(&req, "--state "), "{req}");
    let fix = help("fix");
    assert!(!flag(&fix, "--text "), "{fix}");
    assert!(flag(&fix, "--sha "), "{fix}");
    assert!(flag(&fix, "--commit "), "{fix}");
    let f = Fixture::new("Body.\n");
    for (args, field) in [
        (
            vec!["entry", "req", NODE, "R1", "--state", "met", "--sha", "abc"],
            "sha",
        ),
        (
            vec!["entry", "fix", NODE, "F1", "--sha", "abc", "--text", "x"],
            "text",
        ),
    ] {
        let (code, envelope) = f.run("rev", &args);
        assert_eq!(code, 1, "{envelope:#}");
        let d = &envelope["diagnostics"][0];
        assert_eq!(d["code"], "entry.bad_op", "{envelope:#}");
        assert_eq!(
            d["message"],
            format!("the op's {field} is missing, not valid, or not one this op takes"),
            "{envelope:#}"
        );
    }
}

/// `entry ask --kind decision` is refused with the kinds `ask` takes and
/// the commands that open a decision, and creates nothing; each op's
/// `--help` lists its kinds (a refusal that named neither sent a lane to
/// probe with another kind, which opened a real entry).
#[test]
fn a_kind_an_op_refuses_is_named_with_the_kinds_it_takes() {
    let help = |op: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_mdkg"))
            .args(["entry", op, "--help"])
            .output()
            .expect("mdkg");
        assert!(out.status.success(), "entry {op} --help");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let ask = help("ask");
    assert!(ask.contains("Only `question`"), "{ask}");
    assert!(ask.contains("entry propose"), "{ask}");
    let add = help("add");
    assert!(
        add.contains("question, decision, finding or issue"),
        "{add}"
    );

    let f = Fixture::new("Body.\n");
    let (code, envelope) = f.run(
        "rev",
        &[
            "entry", "ask", NODE, "--kind", "decision", "--title", "which?",
        ],
    );
    assert_eq!(code, 1, "{envelope:#}");
    let d = &envelope["diagnostics"][0];
    assert_eq!(d["code"], "entry.bad_op", "{envelope:#}");
    let hint = d["hint"].as_str().unwrap_or_default();
    assert!(hint.starts_with("check `--kind`"), "{envelope:#}");
    for want in [
        "takes only `--kind question`",
        "entry propose",
        "entry decide",
    ] {
        assert!(hint.contains(want), "{want}: {envelope:#}");
    }
    let listed = f.ok("rev", &["entry", "list", NODE]);
    assert_eq!(listed["entries"], json!([]), "{listed:#}");

    // `add` keeps naming its four kinds.
    let (code, envelope) = f.run(
        "rev",
        &["entry", "add", NODE, "--kind", "bogus", "--title", "x"],
    );
    assert_eq!(code, 1, "{envelope:#}");
    let hint = envelope["diagnostics"][0]["hint"]
        .as_str()
        .unwrap_or_default();
    assert!(
        hint.contains("`--kind` takes question, decision, finding or issue"),
        "{envelope:#}"
    );
}

/// `entry add` without `--title` names the missing flag, never "not a ledger
/// op".
#[test]
fn a_missing_title_is_named_with_its_flag() {
    let f = Fixture::new("Body.\n");
    let (code, envelope) = f.run(
        "rev",
        &["entry", "add", NODE, "--kind", "finding", "--text", "x"],
    );
    assert_eq!(code, 1, "{envelope:#}");
    let d = &envelope["diagnostics"][0];
    assert_eq!(d["code"], "entry.bad_op", "{envelope:#}");
    assert_eq!(
        d["message"], "the op's title is missing, not valid, or not one this op takes",
        "{envelope:#}"
    );
    let hint = d["hint"].as_str().unwrap_or_default();
    assert!(hint.starts_with("check `--title`"), "{envelope:#}");
    // A positional field names its argument, never a flag (review of
    // 6baee0b9).
    let (_, envelope) = f.run(
        "rev",
        &[
            "entry",
            "complete",
            NODE,
            "--range",
            "a..b",
            "--verdict",
            "clean",
        ],
    );
    let hint = envelope["diagnostics"][0]["hint"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !hint.contains("--round")
            && hint.starts_with("check the [ENTRY] argument (`round` in an op file)"),
        "{envelope:#}"
    );
}

#[test]
fn classes_come_from_graph_ref_objects_and_fail_closed() {
    let f = Fixture::new("Body.\n");
    // An uncommitted edit in the graph checkout grants nothing: classes are
    // read as git objects at the graph ref, never from a working tree.
    fs::write(f.graph().join(".mdkg/agents/wrk.json"), agent("reviewer")).expect("agent");
    assert_eq!(refused_class(&f, "wrk"), "entry.not_allowed");
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Still",
        ],
    );
    // An invalid committed definition refuses everyone's class, with a hint.
    f.commit_graph(".mdkg/agents/wrk.json", "{\"schema\": \"mdkg.agent.v1\"}");
    let (_, envelope) = f.run(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Refused",
        ],
    );
    let d = &envelope["diagnostics"][0];
    assert_eq!(d["code"], "entry.not_allowed", "{envelope:#}");
    assert!(
        d["hint"].as_str().unwrap_or_default().contains("graph ref"),
        "{envelope:#}"
    );
    // With the registered graph checkout gone, nobody is classed.
    let g = f.graph();
    f.git(&["worktree", "remove", "--force", g.to_str().expect("graph")]);
    f.git(&["branch", "-D", "mdkg-graph"]);
    let no_ref = || {
        f.run(
            "rev",
            &[
                "entry", "add", NODE, "--kind", "finding", "--title", "No ref",
            ],
        )
        .1
    };
    let envelope = no_ref();
    assert_eq!(envelope["diagnostics"][0]["code"], "entry.not_allowed");
    assert!(
        envelope["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("registered graph checkout"),
        "{envelope:#}"
    );
    // Nor with no record of one: never the invoking checkout's HEAD, which
    // commits rev as a reviewer too.
    f.git(&["config", "--unset", &format!("mdkg.graph.{GRAPH}.worktree")]);
    let envelope = no_ref();
    let d = &envelope["diagnostics"][0];
    assert_eq!(d["code"], "entry.not_allowed", "{envelope:#}");
    assert!(
        d["message"]
            .as_str()
            .unwrap_or_default()
            .contains("no graph ref or registered graph checkout"),
        "{envelope:#}"
    );
    assert!(
        d["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("mdkg install"),
        "{envelope:#}"
    );
}

/// In ref mode, classes come from the graph ref's tip, pinned through the
/// graph crate, never the registered graph checkout's HEAD.
#[test]
fn in_ref_mode_classes_come_from_the_graph_refs_tip() {
    let f = Fixture::new("Body.\n");
    // The graph ref: a branch no worktree has checked out, at the graph
    // checkout's tip, recorded for this graph's id.
    f.git(&["branch", "graph-tip", "mdkg-graph"]);
    f.git(&["config", "mdkg.graph.ref", "refs/heads/graph-tip"]);
    f.git(&[
        "config",
        &format!("mdkg.graph.{GRAPH}.ref"),
        "refs/heads/graph-tip",
    ]);
    let add = |title: &str| {
        f.run(
            "rev",
            &["entry", "add", NODE, "--kind", "finding", "--title", title],
        )
    };
    let (code, envelope) = add("From the ref");
    assert_eq!(code, 0, "{envelope:#}");
    // The checkout makes rev a worker; the graph ref still says reviewer.
    f.commit_graph(".mdkg/agents/rev.json", &agent("worker"));
    let (code, envelope) = add("Still the ref's");
    assert_eq!(code, 0, "{envelope:#}");
    // Once the graph ref has it, rev is a worker, which raises no finding.
    f.git(&["branch", "-f", "graph-tip", "mdkg-graph"]);
    let (code, envelope) = add("Moved");
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.not_allowed",
        "{envelope:#}"
    );
}

#[test]
fn an_inline_agent_is_classed_by_the_launcher_rules_and_a_saved_spec_must_agree() {
    let f = Fixture::new("Body.\n");
    // A legacy inline reviewer in the graph ref's config.json.
    let config = |extra: Value| {
        let mut agents =
            json!({"inl": {"harness": "codex", "role": "reviewer", "reports_to": "orchestrator"}});
        if let (Some(a), Value::Object(more)) = (agents.as_object_mut(), extra) {
            a.extend(more);
        }
        json!({
            "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
            "work": {"location": "git"}, "agents": agents
        })
        .to_string()
    };
    f.commit_graph(".mdkg/config.json", &config(json!({})));
    f.ok(
        "inl",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Inline",
        ],
    );
    // An inline agent the launcher's execution rules refuse refuses classes.
    f.commit_graph(
        ".mdkg/config.json",
        &config(json!({"bad": {"harness": "codex", "role": "worker", "mode": "fast"}})),
    );
    assert_eq!(refused_class(&f, "inl"), "entry.not_allowed");
    f.commit_graph(".mdkg/config.json", &config(json!({})));
    // The launcher saved rev's spec as a worker (a user-layer override it
    // applied): an op relying on rev's class is refused, never classed either
    // way.
    let run = f.repo.join(".git/mdkg/run");
    fs::create_dir_all(&run).expect("run dir");
    fs::write(
        run.join("rev.json"),
        json!({"spec": {"name": "rev", "harness": "codex", "role": "worker", "cwd": "/x", "reports_to": "orchestrator"}})
            .to_string(),
    )
    .expect("saved spec");
    let (_, envelope) = f.run(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Overridden",
        ],
    );
    let d = &envelope["diagnostics"][0];
    assert_eq!(d["code"], "entry.not_allowed", "{envelope:#}");
    assert!(
        d["message"]
            .as_str()
            .unwrap_or_default()
            .contains("rev.role"),
        "{envelope:#}"
    );
    // In step with the committed definition, it's a reviewer again.
    fs::write(
        run.join("rev.json"),
        json!({"spec": {"name": "rev", "harness": "codex", "role": "reviewer", "cwd": "/x", "reports_to": "orchestrator"}})
            .to_string(),
    )
    .expect("saved spec");
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "In step",
        ],
    );
}

/// The kernel checks a definition file's record, and the host's launcher read
/// (this program's, `Options::launcher_read`) checks its launcher-owned
/// section. A file whose record is sound but whose section the launcher can't
/// run refuses every class, not only its own agent's.
#[test]
fn a_definition_file_with_a_bad_launcher_value_refuses_every_class() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Sound",
        ],
    );
    // Each is a launcher field only: schema, role and reports_to are sound.
    for (field, bad) in [
        ("mode", json!("fast")),
        ("follow", json!("rebase")),
        ("wake_kinds", json!(["no-such-kind"])),
        ("harness", json!("no-such-harness")),
    ] {
        let mut definition: Value = serde_json::from_str(&agent("worker")).expect("agent");
        definition[field] = bad;
        f.commit_graph(".mdkg/agents/bad.json", &definition.to_string());
        assert_eq!(refused_class(&f, "rev"), "entry.not_allowed", "{field}");
    }
    f.commit_graph(".mdkg/agents/bad.json", &agent("worker"));
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Fixed",
        ],
    );
}

/// A committed config the launcher would reject grants no class, even beside
/// a valid definition file.
#[test]
fn a_malformed_committed_config_refuses_every_class() {
    let f = Fixture::new("Body.\n");
    let base = || {
        json!({
            "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
            "work": {"location": "git"}
        })
    };
    let mut config = base();
    config["agents"] = json!(["inl"]);
    f.commit_graph(".mdkg/config.json", &config.to_string());
    assert_eq!(refused_class(&f, "rev"), "entry.not_allowed");
    f.commit_graph(".mdkg/config.json", "[]");
    assert_eq!(refused_class(&f, "rev"), "entry.not_allowed");
    f.commit_graph(".mdkg/config.json", &base().to_string());
    f.ok(
        "rev",
        &["entry", "add", NODE, "--kind", "finding", "--title", "Fine"],
    );
}

/// A process with a live turn mark is in a turn whatever actor it names, so a
/// worker's turn can't act as its coordinator with `--as`.
#[test]
fn a_marked_turn_never_acts_as_its_coordinator() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    let add = |title: &str| {
        vec![
            "entry".to_string(),
            "add".into(),
            NODE.into(),
            "--kind".into(),
            "finding".into(),
            "--title".into(),
            title.into(),
        ]
    };
    let args = add("Coordinated");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Unmarked, the orchestrator is the coordinator of wrk's node.
    f.ok("orchestrator", &args);
    // Marked as a turn (any actor it names), it's only its own class.
    for actor in ["wrk", "orchestrator", "rev2"] {
        let args = add("Forged");
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, envelope) = f.run_with(
            "orchestrator",
            &args,
            &[("MDKG_RUN_TURN", "t-1"), ("MDKG_ACTOR", actor)],
        );
        assert_ne!(code, 0, "{actor}: {envelope:#}");
        assert_eq!(
            envelope["diagnostics"][0]["code"], "entry.not_allowed",
            "{actor}: {envelope:#}"
        );
    }
}

/// Leases match by the node's folder as the graph ref holds it, never the
/// invoking checkout's, so a node the graph ref doesn't hold has no worker
/// and no coordinator.
#[test]
fn a_node_off_the_graph_ref_has_no_coordinator() {
    const OFF: &str = "task-0192f3a4-0000-7000-8000-00000000c105";
    let f = Fixture::new("Body.\n");
    f.commit(
        ".mdkg/work/task-off.md",
        &format!(
            "---\nid: {OFF}\ntype: task\ntitle: Off the graph ref\nstatus: todo\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nBody.\n"
        ),
    );
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["claim", OFF]);
    let add = |node: &str| {
        let args = [
            "entry",
            "add",
            node,
            "--kind",
            "finding",
            "--title",
            "Coordinated",
        ];
        f.run("orchestrator", &args)
    };
    let (code, envelope) = add(NODE);
    assert_eq!(code, 0, "{envelope:#}");
    let (code, envelope) = add(OFF);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.not_allowed",
        "{envelope:#}"
    );
    // The id in a file outside the graph's document folders (a fixture) is
    // never a node: it grants nothing.
    f.commit_graph(
        "fixture-off.md",
        &format!("---\nid: {OFF}\ntype: task\ntitle: A fixture\nstatus: todo\n---\n"),
    );
    let (code, envelope) = add(OFF);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.not_allowed",
        "{envelope:#}"
    );
    // Nor under `.mdkg` outside the document folders (a template, a fixture),
    // nor an id-only file inside them.
    for (path, text) in [
        (
            ".mdkg/templates/off.md",
            format!("---\nid: {OFF}\ntype: task\ntitle: T\n---\n"),
        ),
        (
            ".mdkg/fixtures/off.md",
            format!("---\nid: {OFF}\ntype: task\ntitle: T\n---\n"),
        ),
        (
            ".mdkg/work/off-id-only.md",
            format!("---\nid: {OFF}\n---\n"),
        ),
        // Nor a file the indexer skips: an upper-case `.MD`, or a core
        // folder's `core.md` page.
        (
            ".mdkg/work/off-upper.MD",
            format!(
                "---\nid: {OFF}\ntype: task\ntitle: Upper\nstatus: todo\n\
                 created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\n"
            ),
        ),
        (
            ".mdkg/core/core.md",
            format!(
                "---\nid: {OFF}\ntype: task\ntitle: Core page\nstatus: todo\n\
                 created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\n"
            ),
        ),
    ] {
        let full = f.graph().join(path);
        std::fs::create_dir_all(full.parent().expect("dir")).expect("dir");
        f.commit_graph(path, &text);
        let (code, envelope) = add(OFF);
        assert_ne!(code, 0, "{path}: {envelope:#}");
        assert_eq!(
            envelope["diagnostics"][0]["code"], "entry.not_allowed",
            "{path}: {envelope:#}"
        );
    }
    // A node the graph ref holds retyped, with space around its key, is still
    // the node by its UUID.
    let retyped = NODE.replacen("task-", "bug-", 1);
    f.commit_graph(
        NODE_PATH,
        &format!(
            "---\n  id :  {retyped}\ntype: bug\ntitle: Ledger fixture\nstatus: todo\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nBody.\n"
        ),
    );
    let (code, envelope) = add(NODE);
    assert_eq!(code, 0, "{envelope:#}");
}

/// A root node whose file sits in an enabled workspace's folder
/// (`.mdkg/work/nested`) is leased in that folder, and the gate reads its
/// folder by the same rule. A subordinate's old lease, keyed in `.mdkg`
/// before the workspace existed, never makes its coordinator a coordinator on
/// a node the coordinator holds itself.
#[test]
fn a_node_in_a_nested_workspace_folder_is_read_where_its_lease_is() {
    const NESTED: &str = "task-0192f3a4-0000-7000-8000-00000000c106";
    const NESTED_PATH: &str = ".mdkg/work/nested/task-nested.md";
    let f = Fixture::new("Body.\n");
    let text = format!(
        "---\nid: {NESTED}\ntype: task\ntitle: Nested\nstatus: todo\n\
         created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nBody.\n"
    );
    f.commit(NESTED_PATH, &text);
    fs::create_dir_all(f.graph().join(".mdkg/work/nested")).expect("dir");
    f.commit_graph(NESTED_PATH, &text);
    // The subordinate's lease, keyed `.mdkg#<id>` with no nested
    // workspace yet, now released: its most recent worker.
    f.ok("wrk", &["claim", NESTED]);
    f.ok("wrk", &["release", NESTED]);
    let config = json!({
        "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
        "work": {"location": "git"},
        "workspaces": {
            "root": {"path": ".", "mdkg_dir": ".mdkg", "enabled": true},
            "nested": {"path": ".mdkg/work", "mdkg_dir": "nested", "enabled": true}
        }
    })
    .to_string();
    f.commit(".mdkg/config.json", &config);
    f.commit_graph(".mdkg/config.json", &config);
    // The coordinator's own lease, keyed in `.mdkg/work/nested`.
    f.ok("orchestrator", &["claim", NESTED]);
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    let keys: Vec<(String, String)> = store
        .coordinator()
        .expect("state")
        .leases()
        .map(|l| (l.owner.clone(), l.node.clone().unwrap_or_default()))
        .collect();
    assert_eq!(
        keys,
        [
            ("wrk".to_string(), format!(".mdkg#{NESTED}")),
            (
                "orchestrator".to_string(),
                format!(".mdkg/work/nested#{NESTED}")
            ),
        ],
        "the old lease and the coordinator's own, keyed apart"
    );
    drop(store);
    let (code, envelope) = f.run(
        "orchestrator",
        &[
            "entry",
            "add",
            NESTED,
            "--kind",
            "finding",
            "--title",
            "On my own work",
        ],
    );
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.not_allowed",
        "{envelope:#}"
    );
    // Released, the coordinator's lease is the most recent there, so the
    // subordinate's old one still makes no one a coordinator.
    f.ok("orchestrator", &["release", NESTED]);
    let (code, envelope) = f.run(
        "orchestrator",
        &[
            "entry",
            "add",
            NESTED,
            "--kind",
            "finding",
            "--title",
            "Still mine",
        ],
    );
    assert_ne!(code, 0, "{envelope:#}");
}

/// The leases on `node` as `(owner, key)`, in the order they were made.
fn lease_keys(f: &Fixture) -> Vec<(String, String)> {
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    store
        .coordinator()
        .expect("state")
        .leases()
        .map(|l| (l.owner.clone(), l.node.clone().unwrap_or_default()))
        .collect()
}

/// `orchestrator`'s `entry add` of a finding on `node`: a coordinator's
/// op here, which only a node another agent works for it allows.
fn coordinator_add(f: &Fixture, node: &str, title: &str) -> (i32, Value) {
    f.run(
        "orchestrator",
        &["entry", "add", node, "--kind", "finding", "--title", title],
    )
}

/// Lease keys come from the graph ref's committed workspaces, the list the
/// gate reads, so a checkout's uncommitted workspace whose folder holds the
/// coordinator's own node keys its lease where the gate looks, and the
/// coordinator class on that node stays refused.
#[test]
fn an_uncommitted_workspace_edit_never_splits_a_lease_from_the_gate() {
    const NESTED: &str = "task-0192f3a4-0000-7000-8000-00000000c107";
    const NESTED_PATH: &str = ".mdkg/work/nested/task-nested.md";
    let f = Fixture::new("Body.\n");
    let text = format!(
        "---\nid: {NESTED}\ntype: task\ntitle: Nested\nstatus: todo\n\
         created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nBody.\n"
    );
    f.commit(NESTED_PATH, &text);
    fs::create_dir_all(f.graph().join(".mdkg/work/nested")).expect("dir");
    f.commit_graph(NESTED_PATH, &text);
    // The subordinate's lease, now released: the node's most recent worker.
    f.ok("wrk", &["claim", NESTED]);
    f.ok("wrk", &["release", NESTED]);
    // The coordinator's own checkout adds a workspace holding the node's
    // file, left uncommitted, then claims the node.
    fs::write(
        f.repo.join(".mdkg/config.json"),
        json!({
            "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
            "work": {"location": "git"},
            "workspaces": {
                "root": {"path": ".", "mdkg_dir": ".mdkg", "enabled": true},
                "nested": {"path": ".mdkg/work", "mdkg_dir": "nested", "enabled": true}
            }
        })
        .to_string(),
    )
    .expect("config");
    f.ok("orchestrator", &["claim", NESTED]);
    assert_eq!(
        lease_keys(&f),
        [
            ("wrk".to_string(), format!(".mdkg#{NESTED}")),
            ("orchestrator".to_string(), format!(".mdkg#{NESTED}")),
        ],
        "both keyed by the graph ref's workspaces, never the checkout's edit"
    );
    let (code, envelope) = coordinator_add(&f, NESTED, "On my own work");
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.not_allowed",
        "{envelope:#}"
    );
    // Released, its lease is the node's most recent: still its own work.
    f.ok("orchestrator", &["release", NESTED]);
    let (code, envelope) = coordinator_add(&f, NESTED, "Still mine");
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.not_allowed",
        "{envelope:#}"
    );
}

/// A node file the coordinator moved in its own checkout into another
/// workspace's folder keys its lease apart from the folder the graph ref's
/// file gives the gate; its own lease, matched by the node's id wherever it's
/// keyed, still makes the node its own work, live or as its most recent.
#[test]
fn a_node_file_moved_in_the_checkout_is_still_its_own_work() {
    let f = Fixture::new("Body.\n");
    let config = json!({
        "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
        "work": {"location": "git"},
        "workspaces": {
            "root": {"path": ".", "mdkg_dir": ".mdkg", "enabled": true},
            "nested": {"path": ".mdkg/work", "mdkg_dir": "nested", "enabled": true}
        }
    })
    .to_string();
    f.commit(".mdkg/config.json", &config);
    f.commit_graph(".mdkg/config.json", &config);
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    // Moved, uncommitted, into the nested workspace's folder.
    fs::create_dir_all(f.repo.join(".mdkg/work/nested")).expect("dir");
    fs::rename(
        f.repo.join(NODE_PATH),
        f.repo.join(".mdkg/work/nested/task-ledger.md"),
    )
    .expect("move");
    f.ok("orchestrator", &["claim", NODE]);
    assert_eq!(
        lease_keys(&f),
        [
            ("wrk".to_string(), format!(".mdkg#{NODE}")),
            (
                "orchestrator".to_string(),
                format!(".mdkg/work/nested#{NODE}")
            ),
        ],
        "the moved file keys apart from the graph ref's"
    );
    let (code, envelope) = coordinator_add(&f, NODE, "On my own work");
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.not_allowed",
        "{envelope:#}"
    );
    f.ok("orchestrator", &["release", NODE]);
    let (code, envelope) = coordinator_add(&f, NODE, "Still mine");
    assert_ne!(code, 0, "{envelope:#}");
    // The subordinate's next lease makes it its node again.
    fs::rename(
        f.repo.join(".mdkg/work/nested/task-ledger.md"),
        f.repo.join(NODE_PATH),
    )
    .expect("move back");
    f.ok("wrk", &["claim", NODE]);
    let (code, envelope) = coordinator_add(&f, NODE, "Coordinated");
    assert_eq!(code, 0, "{envelope:#}");
}

#[test]
fn thread_json_includes_exact_ack_ms_only_for_the_acked_recipient() {
    let f = Fixture::new("Body.\n");
    let run = |actor, args: &[&str], now| {
        let (code, envelope) = f.run_with(actor, args, &[("MDKG_NOW_MS", now)]);
        assert_eq!(code, 0, "{envelope:#}");
        envelope["data"].clone()
    };
    run(
        "orchestrator",
        &[
            "msg", "send", "--to", "rev", "--to", "wrk", "--kind", "note", "--id", "ack-test",
            "--text", "Review",
        ],
        "1700000000000",
    );
    run("rev", &["msg", "inbox"], "1700000000001");
    run("rev", &["msg", "ack", "ack-test"], "1700000000137");
    let data = run(
        "rev",
        &["msg", "thread", "ack-test", "--no-mark"],
        "1700000000200",
    );
    let deliveries = data["messages"][0]["deliveries"]
        .as_array()
        .expect("deliveries");
    assert_eq!(deliveries.len(), 2, "{data}");
    assert_eq!(deliveries[0]["mailbox"], "rev");
    assert_eq!(deliveries[0]["ackedMs"], 1_700_000_000_137_u64);
    assert_eq!(deliveries[1]["mailbox"], "wrk");
    assert!(deliveries[1].get("ackedMs").is_none(), "{data}");
}

/// An entry op runs in process on the CLI's own clock, so a clock the caller
/// pins dates the entry as it did when the op ran in the CLI.
#[test]
fn an_entry_op_records_the_callers_pinned_clock() {
    let f = Fixture::new("Body.\n");
    let pinned = "1700000000000";
    let (code, envelope) = f.run_with(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Pinned",
        ],
        &[("MDKG_NOW_MS", pinned)],
    );
    assert_eq!(code, 0, "{envelope:#}");
    let (code, shown) = f.run_with(
        "rev",
        &["entry", "show", NODE, "F1"],
        &[("MDKG_NOW_MS", pinned)],
    );
    assert_eq!(code, 0, "{shown:#}");
    let text = shown["data"].to_string();
    assert!(
        text.contains(&format!("\"opened_ms\":{pinned}")),
        "the entry wasn't dated by the pinned clock: {shown:#}"
    );
}

/// An entry op reads classes under the graph lock, shared, taken before its
/// store transaction, so it waits while a ref writer holds it exclusive.
#[test]
fn an_entry_op_waits_for_the_graph_lock() {
    let f = Fixture::new("Body.\n");
    let dir = f.repo.join(".git/mdkg/graph");
    fs::create_dir_all(&dir).expect("graph dir");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("lock"))
        .expect("lock");
    #[expect(clippy::disallowed_methods, reason = "simulates a graph ref writer")]
    lock.lock().expect("exclusive");
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let mut child = f
        .env(&mut c)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "rev"])
        .args([
            "entry", "add", NODE, "--kind", "finding", "--title", "Waited", "--json",
        ])
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("mdkg");
    std::thread::sleep(std::time::Duration::from_millis(1_500));
    assert!(
        child.try_wait().expect("wait").is_none(),
        "the op ran under a writer's exclusive graph lock"
    );
    drop(lock);
    let status = child.wait().expect("wait");
    assert!(status.success(), "{status:?}");
    assert_eq!(f.state("F1"), "open");
}

/// A merge declared as a fix is judged against its first parent only, so a
/// revert of what it fixed is caught even when a path it differs in from its
/// second parent changes later. `--commit` declares another commit of the
/// fix.
#[test]
fn a_merge_fix_is_judged_against_its_first_parent() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "side"]);
    let side = f.commit("b.txt", "side\n");
    f.git(&["checkout", "-q", "main"]);
    f.commit("c.txt", "p1\n");
    // M: the side merged with main's tree kept, then a.txt, the fix.
    f.git(&["merge", "-q", "-s", "ours", "--no-edit", "side"]);
    fs::write(f.repo.join("a.txt"), "fix\n").expect("fix");
    f.git(&["add", "a.txt"]);
    f.git(&["commit", "-q", "--amend", "--no-edit"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let other = f.commit("d.txt", "more\n");
    // The fix undone, and b.txt (where M differs from `side`) edited.
    f.git(&["rm", "-q", "a.txt"]);
    f.git(&["commit", "-qm", "revert"]);
    let at = f.commit("b.txt", "later\n");
    f.open_round(&base, &at, "m1");
    f.ok(
        "rev",
        &["entry", "add", NODE, "--kind", "finding", "--title", "F"],
    );
    f.ok(
        "wrk",
        &[
            "entry", "fix", NODE, "F1", "--sha", &merge, "--commit", &other,
        ],
    );
    let shown = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(
        shown["entry"]["fix_commits"],
        json!([merge.clone(), other]),
        "{shown:#}"
    );
    let (_, envelope) = f.run("rev", &["entry", "verify", NODE, "F1", "--at", &at]);
    let message = envelope["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        message.contains("undoes") && message.contains(&merge),
        "{envelope:#}"
    );
    let _ = side;
}

/// `done` refuses while the gate fails: the pre-check refuses with
/// `entry.gate_failed` (exit 5) and nothing written; once a coordinator's
/// residual settles the failure, `done` commits, and the settling transaction
/// records the mark and its `ledger.settle` record together.
#[test]
fn done_refuses_while_the_gate_fails_and_settles_when_it_passes() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--severity",
            "blocker",
            "--title",
            "Broken",
        ],
    );
    let head = f.git(&["rev-parse", "HEAD"]);
    let before = fs::read(f.repo.join(NODE_PATH)).expect("node");
    let (code, refused) = f.refused("wrk", &["done", NODE]);
    assert_eq!((code, refused.as_str()), (5, "entry.gate_failed"));
    assert_eq!(f.git(&["rev-parse", "HEAD"]), head, "nothing committed");
    assert_eq!(
        fs::read(f.repo.join(NODE_PATH)).expect("node"),
        before,
        "nothing written"
    );
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let settles = || {
        mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS)
            .expect("store")
            .ledger_settles(&node)
            .expect("settles")
    };
    assert!(settles().is_empty());
    // Recorded by the worker's coordinator, which needs no lease; a worker's
    // `done` then passes.
    f.ok(
        "orchestrator",
        &["entry", "residual", NODE, "F1", "--reason", "shipped as is"],
    );
    let done = f.ok("wrk", &["done", NODE]);
    let commit = done["commit"].as_str().expect("commit").to_string();
    assert_eq!(f.git(&["rev-parse", "HEAD"]), commit);
    let records = settles();
    assert_eq!(records.len(), 1, "{records:#?}");
    assert_eq!(records[0]["node"], json!(NODE));
    assert_eq!(records[0]["at"], json!(commit));
    assert_eq!(records[0]["changeset"], done["changesets"][0]);
    assert_eq!(records[0]["entries"][0]["state"], json!("residual"));
    // The section `done` committed names the residual, with its reason.
    let text = f.git(&["show", &format!("{commit}:{NODE_PATH}")]);
    assert!(
        text.contains("\n- F1 blocker residual by orchestrator: Broken; reason: shipped as is\n"),
        "{text}"
    );
}

/// Git work's `done` writes the generated `# Ledger` section into the node,
/// in the same commit as `status: done`, and the settle still passes, since
/// the strip takes the section back out. A later `done`, after the node is
/// reopened, replaces it whole.
#[test]
fn done_writes_the_ledger_section_in_its_own_commit() {
    let f = Fixture::new("Body.\n\n# Requirements\n\n- R1: The writer shall render the ledger.\n");
    let fix = f.landed(|| f.reviewed_fix());
    f.ok(
        "rev",
        &["entry", "req", NODE, "R1", "--state", "met", "--at", &fix],
    );
    f.ok("wrk", &["claim", NODE]);
    let done = f.ok("wrk", &["done", NODE]);
    let commit = done["commit"].as_str().expect("commit").to_string();
    let text = f.git(&["show", &format!("{commit}:{NODE_PATH}")]);
    let tail = text
        .split_once("Body.\n\n# Requirements\n\n- R1: The writer shall render the ledger.\n")
        .map(|(_, t)| t)
        .unwrap_or_else(|| panic!("the body is kept: {text}"));
    let lines: Vec<&str> = tail.lines().collect();
    assert_eq!(lines[0], "# Ledger", "{text}");
    assert!(
        lines[2].starts_with("<!-- mdkg:ledger begin upto="),
        "{text}"
    );
    assert_eq!(
        lines[3],
        format!("- F1 major verified@{} by rev: Off by one", &fix[..12])
    );
    assert_eq!(lines[4], format!("- R1 met@{} by rev", &fix[..12]));
    assert!(lines[5].starts_with("- V1 closed by rev: "), "{text}");
    assert_eq!(lines[6], "<!-- mdkg:ledger end -->");
    assert_eq!(lines.len(), 7, "{text}");
    // Settled once, at that commit, and read as done.
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = || mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    let settles = store().ledger_settles(&node).expect("settles");
    assert_eq!(settles.len(), 1, "{settles:#?}");
    assert_eq!(settles[0]["at"], json!(commit));
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
    // Reopened with a new issue, the next done replaces the section.
    f.write_node(
        "todo",
        &format!("Body.\n\n# Requirements\n\n- R1: The writer shall render the ledger.\n{tail}\n"),
    );
    let reopened = f.commit(
        NODE_PATH,
        &fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
    );
    f.ok("wrk", &["claim", NODE]);
    f.ok(
        "wrk",
        &["entry", "add", NODE, "--kind", "issue", "--title", "Later"],
    );
    f.ok(
        "orchestrator",
        &["entry", "residual", NODE, "I1", "--reason", "next release"],
    );
    let again = f.ok("wrk", &["done", NODE]);
    let second = again["commit"].as_str().expect("commit").to_string();
    assert_ne!(second, reopened);
    let text = f.git(&["show", &format!("{second}:{NODE_PATH}")]);
    assert_eq!(text.matches("# Ledger").count(), 1, "{text}");
    assert!(
        text.contains("\n- I1 residual by orchestrator: Later; reason: next release\n"),
        "{text}"
    );
    assert_eq!(store().ledger_settles(&node).expect("settles").len(), 2);
}

impl Fixture {
    /// The node's effective status and `settled` field, as `show` reads.
    fn read_status(&self) -> (Value, Value) {
        let d = self.ok("rev", &["show", NODE]);
        (d["node"]["status"].clone(), d["node"]["settled"].clone())
    }

    /// Runs `work` on a new lane branch off the current one, then merges the
    /// lane back with `--no-ff`: the reviewed work's landing (a fast-forward
    /// is no landing).
    fn landed<T>(&self, work: impl FnOnce() -> T) -> T {
        let back = self.git(&["rev-parse", "--abbrev-ref", "HEAD"]);
        let lane = format!("landing-{}", self.git(&["rev-parse", "--short", "HEAD"]));
        self.git(&["checkout", "-qb", &lane]);
        let out = work();
        self.git(&["checkout", "-q", &back]);
        self.git(&["merge", "-q", "--no-ff", "--no-edit", &lane]);
        out
    }

    /// A finding fixed in one commit on the current branch and verified
    /// in a closed round `base..fix` (rev's), returning the fix SHA.
    fn reviewed_fix(&self) -> String {
        self.ok(
            "rev",
            &[
                "entry",
                "add",
                NODE,
                "--kind",
                "finding",
                "--title",
                "Off by one",
            ],
        );
        let base = self.git(&["rev-parse", "HEAD"]);
        let fix = self.commit("src/lib.rs", "fixed\n");
        self.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix]);
        self.open_round_for(&base, &fix, "m1", &["rev"]);
        self.ok("rev", &["entry", "verify", NODE, "F1", "--at", &fix]);
        let range = format!("{base}..{fix}");
        self.ok(
            "rev",
            &[
                "entry",
                "complete",
                NODE,
                "V1",
                "--range",
                &range,
                "--verdict",
                "clean",
            ],
        );
        fix
    }
}

/// A done file that didn't settle reads as unsettled: a settled node reads
/// done through later commits, one on a reviewed path included (the record's
/// `at` is in HEAD's history); a done file committed by hand, never settled,
/// reads `done (unsettled)` with `settled: false`, and isn't done for
/// `list --status done`.
#[test]
fn a_settled_node_stays_done_and_a_hand_committed_done_reads_unsettled() {
    let f = Fixture::new("Body.\n");
    f.landed(|| f.reviewed_fix());
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["done", NODE]);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
    f.commit("src/other.rs", "elsewhere\n");
    f.commit("src/lib.rs", "changed after review\n");
    assert_eq!(f.read_status(), (json!("done"), Value::Null));

    let g = Fixture::new("Body.\n");
    g.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--severity",
            "blocker",
            "--title",
            "Broken",
        ],
    );
    g.write_node("done", "Body.\n");
    g.commit(
        NODE_PATH,
        &fs::read_to_string(g.repo.join(NODE_PATH)).expect("node"),
    );
    assert_eq!(g.read_status(), (json!("done (unsettled)"), json!(false)));
    let listed = g.ok("rev", &["list", "--status", "done"]);
    assert_eq!(listed["count"], 0, "{listed:#}");
    let listed = g.ok("rev", &["list", "--status", "done (unsettled)"]);
    assert_eq!(listed["count"], 1, "{listed:#}");
    // A node without a ledger reads as in 0.7.0.
    let h = Fixture::new("Body.\n");
    h.write_node("done", "Body.\n");
    h.commit(
        NODE_PATH,
        &fs::read_to_string(h.repo.join(NODE_PATH)).expect("node"),
    );
    assert_eq!(h.read_status(), (json!("done"), Value::Null));
    // Without the coordinator (a store that can't be read), a git-work
    // done file with a `# Ledger` section reads `done (unknown)`; one
    // without reads as in 0.7.0.
    let store = h.repo.join(".git/mdkg");
    fs::create_dir_all(&store).expect("store dir");
    for name in ["coord.sqlite-wal", "coord.sqlite-shm"] {
        fs::remove_file(store.join(name)).ok();
    }
    fs::write(store.join("coord.sqlite"), "not a database").expect("damage");
    assert_eq!(h.read_status(), (json!("done"), Value::Null));
    h.write_node(
        "done",
        "Body.\n# Ledger\n\n<!-- mdkg:ledger begin upto=1 -->\n- F1 major verified\n<!-- mdkg:ledger end -->\n",
    );
    assert_eq!(h.read_status(), (json!("done (unknown)"), Value::Null));
}

/// The other direction: the done revision brought onto another branch is
/// checked where it arrived. A squash that brings the reviewed content with
/// it reads settled; a cherry-pick of the done commit alone, onto a tree
/// without the fix, reads `done (unsettled)`.
#[test]
fn a_done_revision_off_its_settle_history_is_checked_where_it_arrived() {
    let f = Fixture::new("Body.\n");
    let start = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-q", "-b", "work"]);
    f.landed(|| f.reviewed_fix());
    f.ok("wrk", &["claim", NODE]);
    let done = f.ok("wrk", &["done", NODE]);
    let done_commit = done["commit"].as_str().expect("commit").to_string();
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
    // A squash of the branch onto main: the fix comes with the done file.
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--squash", "work"]);
    f.git(&["commit", "-qm", "squashed"]);
    f.commit("src/other.rs", "later on main\n");
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
    // The done commit alone, on a branch without the fix.
    f.git(&["checkout", "-q", "-b", "bare", &start]);
    f.git(&["cherry-pick", "--allow-empty", &done_commit]);
    assert_eq!(f.read_status(), (json!("done (unsettled)"), json!(false)));
}

/// The fault bar's path: a settle refused after `done`'s git commit leaves
/// that commit unsettled: an error, no changeset, mark or settle record, and
/// the lease still held. Once the gate passes, a rerun settles exactly once,
/// at that commit, with no second commit. The settle is refused by the debug
/// build's injection (`MDKG_FAIL_AFTER=settle`): the done commit changes only
/// the node's file, a graph write the landing check trusts, so no real gate
/// failure can be arranged there.
#[test]
fn a_settle_refused_after_the_commit_leaves_it_unsettled_until_a_rerun() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.landed(|| {
        f.write_node("todo", "Body, reviewed.\n");
        let head = f.commit(
            NODE_PATH,
            &fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
        );
        f.open_round_for(&base, &head, "m1", &["rev"]);
        complete_clean(&f, "V1", &base, &head);
        head
    });
    f.ok("wrk", &["claim", NODE]);
    // Unreviewed and uncommitted: `done` commits it with the status.
    f.write_node("todo", "Body, edited after review.\n");
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = || mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    let changesets = || store().coordinator().expect("state").changesets().count();
    let before = changesets();
    let (code, envelope) = f.run_with("wrk", &["done", NODE], &[("MDKG_FAIL_AFTER", "settle")]);
    assert_eq!(code, 4, "{envelope:#}");
    let error = &envelope["diagnostics"][0];
    assert_eq!(error["code"], "entry.git", "{envelope:#}");
    let done_commit = f.git(&["rev-parse", "HEAD"]);
    assert_ne!(done_commit, head, "the commit stays on the branch");
    assert_eq!(changesets(), before, "no changeset recorded");
    assert!(store().ledger_settles(&node).expect("settles").is_empty());
    let state = store().coordinator().expect("state");
    assert!(
        state
            .leases()
            .any(|l| l.owner == "wrk" && l.status == mdkg_coord::lease::Status::Active),
        "the lease is still held"
    );
    let (status, _) = f.read_status();
    assert_eq!(status, json!("done (unsettled)"));
    // The edit reviewed: a round over it, closed clean, requested from main's
    // base so it anchors on main (the done commit is a fast-forward of its
    // own) and holds the task's commit, as a round's range must: the done
    // commit names no task on a `Task:` line. The rerun settles that commit
    // and makes no new one.
    let range = format!("{base}..{done_commit}");
    let (code, envelope) = f.request(&range, &["--id", "rr-2"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["round"]["anchored"], "main",
        "{envelope:#}"
    );
    f.ok(
        "rev",
        &[
            "entry",
            "complete",
            NODE,
            "V2",
            "--range",
            &range,
            "--verdict",
            "clean",
        ],
    );
    let rerun = f.ok("wrk", &["done", NODE]);
    assert_eq!(f.git(&["rev-parse", "HEAD"]), done_commit, "{rerun:#}");
    let settles = store().ledger_settles(&node).expect("settles");
    assert_eq!(settles.len(), 1, "{settles:#?}");
    assert_eq!(settles[0]["at"], json!(done_commit));
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
    // The settle alone: no work state written for the node, so nothing stands
    // over a later status.
    let state = store().coordinator().expect("state");
    let leaf = mdkg_coord::Scope::new(NODE_PATH);
    assert!(state.work(&leaf).is_none());
    assert!(
        state.work_states().all(|(k, _)| *k != leaf),
        "no work row: {:?}",
        state.work_states().collect::<Vec<_>>()
    );
    // Reopened on main later: it reads as the file says.
    if state
        .leases()
        .any(|l| l.owner == "wrk" && l.status == mdkg_coord::lease::Status::Active)
    {
        f.ok("wrk", &["release", NODE]);
    }
    f.write_node("todo", "Body, edited after review.\n");
    f.commit(
        NODE_PATH,
        &fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
    );
    assert_eq!(f.read_status().0, json!("todo"));
}

/// A done commit on a branch whose settle was refused, with its lease gone
/// and main not holding it, gets the gate at HEAD first, writing nothing, and
/// then the claim-then-done hint; the claimed rerun settles it once, with its
/// changeset.
#[test]
fn an_unleased_unsettled_done_on_a_branch_gates_then_hints() {
    let f = Fixture::new("Body.\n");
    f.git(&["checkout", "-q", "-b", "work"]);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.landed(|| {
        f.write_node("todo", "Body, reviewed.\n");
        let head = f.commit(
            NODE_PATH,
            &fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
        );
        f.open_round_for(&base, &head, "m1", &["rev"]);
        complete_clean(&f, "V1", &base, &head);
    });
    f.ok("wrk", &["claim", NODE]);
    // The settle refused after the commit (the debug build's injection:
    // the done commit is a graph write, which the landing check trusts),
    // then a finding opened, so the gate fails.
    f.write_node("todo", "Body, edited after review.\n");
    let (code, envelope) = f.run_with("wrk", &["done", NODE], &[("MDKG_FAIL_AFTER", "settle")]);
    assert_eq!(code, 4, "{envelope:#}");
    let done_commit = f.git(&["rev-parse", "HEAD"]);
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Later",
        ],
    );
    f.ok("wrk", &["release", NODE]);
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let settles = || {
        mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS)
            .expect("store")
            .ledger_settles(&node)
            .expect("settles")
    };
    // Unleased and not on main: the gate at HEAD refuses with its
    // failures, and nothing is written.
    let (code, envelope) = f.run("wrk", &["done", NODE]);
    assert_eq!(code, 5, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.gate_failed",
        "{envelope:#}"
    );
    assert_eq!(f.git(&["rev-parse", "HEAD"]), done_commit);
    assert!(settles().is_empty());
    // The finding accepted: the gate passes, and only a lease can record
    // it.
    f.ok(
        "orchestrator",
        &["entry", "residual", NODE, "F1", "--reason", "next release"],
    );
    let (code, envelope) = f.run("wrk", &["done", NODE]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "coord.no_lease",
        "{envelope:#}"
    );
    assert!(settles().is_empty(), "nothing written");
    // The claimed rerun records it and settles it once.
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["done", NODE]);
    let after = settles();
    assert_eq!(after.len(), 1, "{after:#?}");
    assert!(after[0]["changeset"].is_string(), "{after:#?}");
    f.ok("wrk", &["done", NODE]);
    assert_eq!(settles().len(), 1, "a further rerun adds none");
}

/// A recorded changeset and its mark with no settle record, as an earlier
/// build's `done` left them (injected in debug builds with
/// `MDKG_FAIL_AFTER=unsettled`), are settled by the rerun, with that
/// changeset, once.
#[test]
fn a_legacy_mark_without_a_settle_is_settled_by_the_rerun() {
    let f = Fixture::new("Body.\n");
    f.git(&["checkout", "-q", "-b", "work"]);
    f.ok("wrk", &["claim", NODE]);
    let (code, envelope) = f.run_with("wrk", &["done", NODE], &[("MDKG_FAIL_AFTER", "unsettled")]);
    assert_eq!(code, 0, "{envelope:#}");
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = || mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    assert!(store().ledger_settles(&node).expect("settles").is_empty());
    let leaf = mdkg_coord::Scope::new(NODE_PATH);
    let mark = store()
        .coordinator()
        .expect("state")
        .done_mark(&leaf)
        .expect("the mark")
        .to_string();
    let rerun = f.ok("wrk", &["done", NODE]);
    assert_eq!(rerun["already_done"], true, "{rerun:#}");
    let settles = store().ledger_settles(&node).expect("settles");
    assert_eq!(settles.len(), 1, "{settles:#?}");
    assert_eq!(settles[0]["changeset"], json!(mark));
    f.ok("wrk", &["done", NODE]);
    assert_eq!(store().ledger_settles(&node).expect("settles").len(), 1);
}

fn check_refused_recovery_reason(f: &Fixture) {
    f.ok("other", &["claim", NODE]);
    f.ok("other", &["update", NODE, "--status", "review"]);
    let args = ["done", NODE, "--reason", "Gate passed on recovery."];
    assert_eq!(f.refused("wrk", &args), (5, "coord.not_owner".into()));
    let listed = f.ok("wrk", &["entry", "list", NODE]);
    assert!(listed.get("done_reason").is_none(), "{listed:#}");
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    assert!(store.ledger_settles(&node).expect("settles").is_empty());
    assert_eq!(
        store
            .coordinator()
            .expect("state")
            .work(&mdkg_coord::Scope::new(NODE_PATH))
            .expect("review")
            .status,
        "review"
    );

    f.ok("other", &["release", NODE]);
    f.ok("wrk", &args);
    let listed = f.ok("wrk", &["entry", "list", NODE]);
    assert_eq!(listed["done_reason"], args[3], "{listed:#}");
    assert_eq!(store.ledger_settles(&node).expect("settles").len(), 1);
}

#[test]
fn a_refused_landed_done_recovery_writes_no_reason() {
    let f = Fixture::new("Body.\n");
    f.write_node("done", "Body.\n");
    f.git(&["commit", "-qam", "done"]);
    f.follow_main();
    check_refused_recovery_reason(&f);
}

#[test]
fn a_refused_recorded_done_recovery_writes_no_reason() {
    let f = Fixture::new("Body.\n");
    f.git(&["checkout", "-qb", "work"]);
    f.ok("wrk", &["claim", NODE]);
    let (code, envelope) = f.run_with("wrk", &["done", NODE], &[("MDKG_FAIL_AFTER", "unsettled")]);
    assert_eq!(code, 0, "{envelope:#}");
    check_refused_recovery_reason(&f);
}

/// The `unsettled` injection drops only the settle record, never the gate. A
/// legacy mark's rerun under it, with a blocker open, refuses as the real
/// settle would, and writes no record.
#[test]
fn the_unsettled_injection_still_evaluates_the_gate() {
    let f = Fixture::new("Body.\n");
    f.git(&["checkout", "-q", "-b", "work"]);
    f.ok("wrk", &["claim", NODE]);
    let unsettled = [("MDKG_FAIL_AFTER", "unsettled")];
    let (code, envelope) = f.run_with("wrk", &["done", NODE], &unsettled);
    assert_eq!(code, 0, "{envelope:#}");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--severity",
            "blocker",
            "--title",
            "Broken",
        ],
    );
    let (code, envelope) = f.run_with("wrk", &["done", NODE], &unsettled);
    assert_eq!(code, 5, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.gate_failed",
        "{envelope:#}"
    );
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    assert!(store.ledger_settles(&node).expect("settles").is_empty());
}

impl Fixture {
    /// `msg send --kind review_request --node NODE --range <range> --to
    /// rev` as the orchestrator, with `extra` arguments.
    fn request(&self, range: &str, extra: &[&str]) -> (i32, Value) {
        self.request_with(range, extra, &[])
    }

    fn request_with(&self, range: &str, extra: &[&str], vars: &[(&str, &str)]) -> (i32, Value) {
        let mut args = vec![
            "msg",
            "send",
            "--kind",
            "review_request",
            "--to",
            "rev",
            "--node",
            NODE,
            "--range",
            range,
            "--text",
            "Review the fix\nwith care",
        ];
        args.extend_from_slice(extra);
        self.run_with("orchestrator", &args, vars)
    }

    /// The review rounds on NODE, as `entry list` reads them.
    fn rounds(&self) -> Vec<Value> {
        let data = self.ok("rev", &["entry", "list", NODE, "--kind", "review"]);
        data["entries"].as_array().cloned().unwrap_or_default()
    }

    /// Records `n` person's overrides of the review round cap on NODE, for a
    /// test that opens more than two rounds.
    fn allow_rounds(&self, n: usize) {
        // Each its own title: one ruling recorded twice grants it once.
        for i in 0..n {
            let title = format!("override round_cap: fixture {i}");
            self.ok("human:peer", &["entry", "decide", NODE, "--title", &title]);
        }
    }
}

/// The ledger's commit reads over `repo`, as the launcher's import
/// callback passes them.
fn git_env(repo: &Path) -> mdkg_api::git_env::GitEnv {
    mdkg_api::git_env::GitEnv::new(repo).expect("git env")
}

/// The text of a sent message's last part, as its recipient reads it.
fn last_part(f: &Fixture, id: &str) -> String {
    let data = f.ok("rev", &["msg", "thread", id]);
    let message = data["messages"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["messageId"] == id))
        .unwrap_or_else(|| panic!("{id} in {data:#}"));
    let parts = message["parts"].as_array().expect("parts");
    parts.last().expect("a part")["text"]
        .as_str()
        .expect("text")
        .to_string()
}

/// A review request can carry its node's pack (friction: a reviewer
/// judged a candidate against the node as its branch had it, before a
/// requirement added on main). `--pack-budget` adds the pack, built from
/// the sender's graph when sent, as the last part. A retry keeps the pack
/// it sent, so it stays a duplicate after the node changes; a new request
/// packs the node as it is then.
#[test]
fn a_review_request_can_carry_its_nodes_pack_as_sent() {
    let f = Fixture::new("Body before the new requirement.\n");
    f.allow_rounds(1);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "work\n");
    let range = format!("{base}..{head}");
    let (code, envelope) = f.request(&range, &["--id", "rr-pack", "--pack-budget", "2000"]);
    assert_eq!(code, 0, "{envelope:#}");
    let pack = last_part(&f, "rr-pack");
    assert!(
        pack.starts_with(&format!("Context pack of {NODE} (")),
        "{pack}"
    );
    assert!(pack.contains("Body before the new requirement."), "{pack}");
    assert_eq!(f.rounds().len(), 1, "the round still opens");
    // The node gains a requirement on the sender's side.
    f.write_node("todo", "Body with R9, added later.\n");
    f.commit(
        NODE_PATH,
        &fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
    );
    // A retry of the same send is still a duplicate, with the pack it sent.
    let (code, envelope) = f.request(&range, &["--id", "rr-pack", "--pack-budget", "2000"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["duplicate"], true, "{envelope:#}");
    assert!(last_part(&f, "rr-pack").contains("Body before the new requirement."));
    // A new request packs the node as it is now.
    let (code, envelope) = f.request(&range, &["--id", "rr-pack-2", "--pack-budget", "2000"]);
    assert_eq!(code, 0, "{envelope:#}");
    let pack = last_part(&f, "rr-pack-2");
    assert!(pack.contains("Body with R9, added later."), "{pack}");
    // Without --pack-budget nothing is added: the text is the last part.
    let (code, envelope) = f.request(&range, &["--id", "rr-plain"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(last_part(&f, "rr-plain"), "Review the fix\nwith care");
    // A budget outside pack's range, and a pack with no node, are refused.
    let (code, envelope) = f.request(&range, &["--pack-budget", "10"]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "usage.bad_limit",
        "{envelope:#}"
    );
    let (code, envelope) = f.run(
        "orchestrator",
        &[
            "msg",
            "send",
            "--kind",
            "note",
            "--to",
            "rev",
            "--text",
            "hi",
            "--pack-budget",
            "2000",
        ],
    );
    assert_ne!(code, 0, "{envelope:#}");
}

/// A packed send whose body was purged after its ack is
/// still the same request on a retry, though the node has changed and
/// the pack would now differ. The body cap and the credential check
/// cover the pack, and a pack with no other part is no message.
#[test]
fn a_packed_send_stays_one_request_after_its_body_is_purged() {
    let f = Fixture::new("Body before the new requirement.\n");
    let config = json!({
        "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
        "work": {"location": "git"},
        "coordination": {"messages": {"ack_grace_days": 0}}
    })
    .to_string();
    f.commit(".mdkg/config.json", &config);
    f.commit_graph(".mdkg/config.json", &config);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "work\n");
    let range = format!("{base}..{head}");
    let args = ["--id", "rr-purged", "--pack-budget", "2000"];
    let (code, envelope) = f.request(&range, &args);
    assert_eq!(code, 0, "{envelope:#}");
    f.ok("rev", &["msg", "inbox"]);
    let acked = f.ok("rev", &["msg", "ack", "rr-purged"]);
    assert_eq!(acked["purged"], json!(["rr-purged"]), "{acked:#}");
    f.write_node("todo", "Body with R9, added later.\n");
    f.commit(
        NODE_PATH,
        &fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
    );
    let (code, envelope) = f.request(&range, &args);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["duplicate"], true, "{envelope:#}");
    // Another budget is another request.
    let (code, envelope) = f.request(&range, &["--id", "rr-purged", "--pack-budget", "3000"]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(envelope["diagnostics"][0]["code"], "msg.id_reused");
    // A pack alone is refused: the sender's own parts are the request.
    let (code, envelope) = f.run(
        "orchestrator",
        &[
            "msg",
            "send",
            "--kind",
            "note",
            "--to",
            "rev",
            "--node",
            NODE,
            "--pack-budget",
            "2000",
        ],
    );
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(envelope["diagnostics"][0]["code"], "msg.no_parts");
    // A credential in the node is refused from the pack, as from a part.
    let token = concat!("gh", "p_", "abcdefghijklmnopqrstuvwxyz0123456789");
    f.write_node("todo", &format!("Body with {token} in it.\n"));
    f.commit(
        NODE_PATH,
        &fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
    );
    let (code, envelope) = f.request(&range, &["--id", "rr-secret", "--pack-budget", "2000"]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(envelope["diagnostics"][0]["code"], "msg.secret_refused");
    // A pack at the largest budget, of a node that fills it, puts the
    // whole body over the cap: refused, nothing sent.
    f.write_node("todo", &"word ".repeat(30_000));
    f.commit(
        NODE_PATH,
        &fs::read_to_string(f.repo.join(NODE_PATH)).expect("node"),
    );
    let (code, envelope) = f.request(&range, &["--id", "rr-big", "--pack-budget", "16384"]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(envelope["diagnostics"][0]["code"], "msg.too_large");
    let (_, envelope) = f.run("rev", &["msg", "thread", "rr-big"]);
    assert_ne!(envelope["ok"], true, "nothing was sent: {envelope:#}");
}

/// A goal's item that a review round holds isn't offered by `goal next`:
/// it's reported as passed over, `in review` while its reviewed head is
/// on a work branch, and `merged, not closed` once that head is in main,
/// so a lane doesn't take work another lane already handed off or landed
/// (friction, 2026-11-12).
#[test]
fn goal_next_passes_over_an_item_with_an_open_review_round() {
    let f = Fixture::new("Body.\n");
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c108";
    fs::write(
        f.repo.join(".mdkg/work/goal-ledger.md"),
        format!(
            "---\nid: {goal}\ntype: goal\ntitle: Ledger goal\nstatus: todo\n\
             goal_state: active\ngoal_condition: Done\nscope_refs: [{NODE}]\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nGoal.\n"
        ),
    )
    .expect("goal");
    f.git(&["add", "."]);
    f.git(&["commit", "-qm", "goal"]);
    f.follow_main();
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert_eq!(data["node"]["id"], NODE, "offered before review: {data:#}");
    assert!(data.get("passed_over").is_none(), "{data:#}");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["switch", "-q", "-c", "work"]);
    let head = f.commit_reviewed("src/lib.rs", "work\n");
    f.git(&["switch", "-q", "main"]);
    let (code, envelope) = f.request(&format!("{base}..{head}"), &["--id", "rr-goal"]);
    assert_eq!(code, 0, "{envelope:#}");
    let (code, envelope) = f.run("wrk", &["goal", "next", goal]);
    assert_eq!(code, 0, "{envelope:#}");
    let data = &envelope["data"];
    assert!(
        data["node"].is_null(),
        "not offered in review: {envelope:#}"
    );
    assert_eq!(
        data["passed_over"],
        json!([{"id": NODE, "reason": "in review", "heads": [head]}]),
        "{envelope:#}"
    );
    assert!(
        envelope["diagnostics"]
            .as_array()
            .is_some_and(|d| d.iter().any(|d| d["code"] == "node.none_ready")),
        "{envelope:#}"
    );
    // `--read-only` reads the same round through a read-only store, never as
    // "nothing is held", and leaves the store as it was.
    let store = f.repo.join(".git/mdkg/coord.sqlite");
    let held = common::hold_store(&store);
    let bytes = fs::read(&store).expect("store bytes");
    let (code, read_only) = f.run("wrk", &["--read-only", "goal", "next", goal]);
    assert_eq!(code, 0, "{read_only:#}");
    assert!(read_only["data"]["node"].is_null(), "{read_only:#}");
    assert_eq!(
        read_only["data"]["passed_over"], data["passed_over"],
        "{read_only:#}"
    );
    assert!(
        fs::read(&store).expect("store bytes") == bytes,
        "the store changed"
    );
    drop(held);
    // The reviewed head lands in main, the node still `todo`.
    f.git(&["merge", "-q", "--ff-only", "work"]);
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert!(data["node"].is_null(), "not offered once merged: {data:#}");
    assert_eq!(
        data["passed_over"],
        json!([{"id": NODE, "reason": "merged, not closed"}]),
        "{data:#}"
    );
}

/// `goal next` holds a task on its latest round's head whatever the
/// round's state: a completed (closed) clean round still holds it `in
/// review` while the head is only on its branch. `abandon --branch` closes
/// the rounds whose heads it orphans, with a reason, and the task is
/// offered again; a rerun closes nothing more (friction, 2026-11-13).
#[test]
fn goal_next_holds_a_reviewed_head_until_merged_or_abandoned() {
    let f = Fixture::new("Body.\n");
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c108";
    fs::write(
        f.repo.join(".mdkg/work/goal-ledger.md"),
        format!(
            "---\nid: {goal}\ntype: goal\ntitle: Ledger goal\nstatus: todo\n\
             goal_state: active\ngoal_condition: Done\nscope_refs: [{NODE}]\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nGoal.\n"
        ),
    )
    .expect("goal");
    f.git(&["add", "."]);
    f.git(&["commit", "-qm", "goal"]);
    f.follow_main();
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["switch", "-q", "-c", "work"]);
    let head = f.commit_reviewed("src/lib.rs", "work\n");
    f.git(&["switch", "-q", "main"]);
    let (code, envelope) = f.request(&format!("{base}..{head}"), &["--id", "rr-hold"]);
    assert_eq!(code, 0, "{envelope:#}");
    complete_clean(&f, "V1", &base, &head);
    assert_eq!(f.rounds()[0]["state"], "closed", "completed");
    let held = json!([{"id": NODE, "reason": "in review", "heads": [head]}]);
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert!(data["node"].is_null(), "a completed round holds: {data:#}");
    assert_eq!(data["passed_over"], held, "{data:#}");
    // The branch is dropped: its round closes with a reason and holds
    // nothing.
    let data = f.ok("orchestrator", &["abandon", "--branch", "work"]);
    assert_eq!(data["rounds"], json!([format!("{NODE}#V1")]), "{data:#}");
    let history = f.ok("rev", &["entry", "show", NODE, "V1"]);
    let last = history["history"]
        .as_array()
        .and_then(|h| h.last())
        .cloned()
        .unwrap_or_else(|| panic!("history: {history:#}"));
    assert_eq!(last["op"], "abandon", "{history:#}");
    assert!(
        last["note"].as_str().is_some_and(|n| n.contains("work")),
        "{history:#}"
    );
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert_eq!(data["node"]["id"], NODE, "offered once abandoned: {data:#}");
    assert!(data.get("passed_over").is_none(), "{data:#}");
    // A rerun finds nothing more to drop.
    let (_, code) = f.refused("orchestrator", &["abandon", "--branch", "work"]);
    assert_eq!(code, "coord.unknown_changeset");
}

/// A branch built on a dropped one carries its work, so `abandon --branch`
/// closes a round whose head carries the dropped branch's tip even when that
/// head is beyond it; a round on a branch that doesn't carry it stays as it
/// was.
#[test]
fn abandon_closes_a_round_whose_head_carries_the_dropped_branch() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["switch", "-q", "-c", "lower"]);
    f.commit_reviewed("src/lib.rs", "lower\n");
    f.git(&["switch", "-q", "-c", "upper"]);
    let upper = f.commit_reviewed("src/lib.rs", "upper\n");
    f.git(&["switch", "-q", "main"]);
    f.git(&["switch", "-q", "-c", "apart"]);
    let apart = f.commit_reviewed("src/apart.rs", "apart\n");
    f.git(&["switch", "-q", "main"]);
    let (code, envelope) = f.request(&format!("{base}..{upper}"), &["--id", "rr-upper"]);
    assert_eq!(code, 0, "{envelope:#}");
    let (code, envelope) = f.request(&format!("{base}..{apart}"), &["--id", "rr-apart"]);
    assert_eq!(code, 0, "{envelope:#}");
    let data = f.ok("orchestrator", &["abandon", "--branch", "lower"]);
    assert_eq!(data["rounds"], json!([format!("{NODE}#V1")]), "{data:#}");
    let states: Vec<_> = f.rounds().iter().map(|r| r["state"].clone()).collect();
    assert_eq!(
        states,
        vec![json!("closed"), json!("requested")],
        "{states:?}"
    );
}

/// A head the dropped branch has but another branch also reaches, without
/// carrying the dropped work, isn't orphaned: abandoning a branch stacked on
/// another closes only its own round, and abandoning a branch that merged a
/// candidate (an integration branch) closes none.
#[test]
fn abandon_leaves_a_round_another_branch_still_reaches() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["switch", "-q", "-c", "lower"]);
    let lower = f.commit_reviewed("src/lib.rs", "lower\n");
    f.git(&["switch", "-q", "-c", "upper"]);
    let upper = f.commit_reviewed("src/lib.rs", "upper\n");
    f.git(&["switch", "-q", "-c", "wave", "lower"]);
    f.commit("src/wave.rs", "wave\n");
    f.git(&["switch", "-q", "main"]);
    let (code, envelope) = f.request(&format!("{base}..{lower}"), &["--id", "rr-lower"]);
    assert_eq!(code, 0, "{envelope:#}");
    let (code, envelope) = f.request(&format!("{base}..{upper}"), &["--id", "rr-upper"]);
    assert_eq!(code, 0, "{envelope:#}");
    // The integration branch reaches lower's head, which lower still has.
    let (_, code) = f.refused("orchestrator", &["abandon", "--branch", "wave"]);
    assert_eq!(code, "coord.unknown_changeset");
    let data = f.ok("orchestrator", &["abandon", "--branch", "upper"]);
    assert_eq!(data["rounds"], json!([format!("{NODE}#V2")]), "{data:#}");
    let states: Vec<_> = f.rounds().iter().map(|r| r["state"].clone()).collect();
    assert_eq!(
        states,
        vec![json!("requested"), json!("closed")],
        "{states:?}"
    );
}

/// A goal over NODE and a second task, both ready: the fixture for the
/// "taken" tests, returning the goal's id and the second task's.
fn taken_fixture() -> (Fixture, &'static str, &'static str) {
    const OTHER: &str = "task-0192f3a4-0000-7000-8000-00000000c107";
    let f = Fixture::new("Body.\n");
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c108";
    fs::write(
        f.repo.join(".mdkg/work/task-other.md"),
        format!(
            "---\nid: {OTHER}\ntype: task\ntitle: Other\nstatus: todo\npriority: 9\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nOther.\n"
        ),
    )
    .expect("other");
    fs::write(
        f.repo.join(".mdkg/work/goal-ledger.md"),
        format!(
            "---\nid: {goal}\ntype: goal\ntitle: Ledger goal\nstatus: todo\n\
             goal_state: active\ngoal_condition: Done\nscope_refs: [{NODE}, {OTHER}]\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nGoal.\n"
        ),
    )
    .expect("goal");
    f.git(&["add", "."]);
    f.git(&["commit", "-qm", "goal"]);
    f.follow_main();
    (f, goal, OTHER)
}

/// The ids `passed_over` (or `held`) lists, with their reasons.
fn reasons(list: &Value) -> Vec<(String, String)> {
    list.as_array()
        .map(|a| {
            a.iter()
                .map(|p| {
                    (
                        p["id"].as_str().unwrap_or_default().to_string(),
                        p["reason"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A task another lane leases is `taken by <lane>`: goal next, the ready
/// set and the critical path report it with the lane, and don't offer it;
/// the lane holding it is still offered its own task.
#[test]
fn a_task_another_lane_leases_is_taken_everywhere() {
    let (f, goal, other) = taken_fixture();
    f.ok("lane-a", &["claim", NODE]);
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert_eq!(data["node"]["id"], other, "the free task: {data:#}");
    assert_eq!(
        data["passed_over"],
        json!([{"id": NODE, "reason": "taken by lane-a", "lanes": ["lane-a"]}]),
        "{data:#}"
    );
    let data = f.ok("wrk", &["graph", "ready"]);
    let ready: Vec<_> = data["nodes"]
        .as_array()
        .map(|n| n.iter().map(|n| n["id"].clone()).collect())
        .unwrap_or_default();
    assert!(!ready.contains(&json!(NODE)), "not offered: {data:#}");
    assert_eq!(
        reasons(&data["passed_over"]),
        vec![(NODE.to_string(), "taken by lane-a".to_string())],
        "{data:#}"
    );
    let data = f.ok("wrk", &["graph", "critical-path", goal]);
    assert_eq!(
        reasons(&data["held"]),
        vec![(NODE.to_string(), "taken by lane-a".to_string())],
        "{data:#}"
    );
    // Marked in review or blocked by the lane holding it, it's still reported
    // as taken, not hidden by a status `next` doesn't offer.
    for status in ["review", "blocked"] {
        f.ok("lane-a", &["update", NODE, "--status", status]);
        let data = f.ok("wrk", &["goal", "next", goal]);
        assert_eq!(
            reasons(&data["passed_over"]),
            vec![(NODE.to_string(), "taken by lane-a".to_string())],
            "{status}: {data:#}"
        );
        let data = f.ok("wrk", &["graph", "ready"]);
        assert_eq!(
            reasons(&data["passed_over"]),
            vec![(NODE.to_string(), "taken by lane-a".to_string())],
            "{status}: {data:#}"
        );
    }
    f.ok("lane-a", &["update", NODE, "--clear"]);
    // The holder's own lease doesn't hold it back from them.
    let data = f.ok("lane-a", &["goal", "next", goal]);
    assert!(data.get("passed_over").is_none(), "{data:#}");
    let data = f.ok("lane-a", &["graph", "critical-path", goal]);
    assert!(data.get("held").is_none(), "{data:#}");
}

/// A task a legacy round's head names on a `Task:` line is `in a
/// candidate`, with that head, until the head is in main (friction F397).
#[test]
fn a_task_an_unmerged_reviewed_head_names_is_in_a_candidate() {
    let (f, goal, other) = taken_fixture();
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["switch", "-q", "-c", "work"]);
    f.git(&[
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        &format!("other's work\n\nTask: {other}"),
    ]);
    let head = f.commit("src/lib.rs", "work\n");
    f.git(&["switch", "-q", "main"]);
    let mut store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    store
        .entry_open_round(
            &mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node"),
            "Legacy review",
            (&base, &head),
            &["rev".into()],
            "orchestrator",
            "rr-cand",
            1,
            mdkg_coord_sqlite::entries::rounds::RoundKind::Code,
            &git_env(&f.repo),
        )
        .expect("legacy round");
    drop(store);
    let data = f.ok("orchestrator", &["goal", "next", goal]);
    assert!(data["node"].is_null(), "{data:#}");
    assert_eq!(
        data["passed_over"],
        json!([
            {"id": NODE, "reason": "in review", "heads": [head]},
            {"id": other, "reason": "in a candidate", "heads": [head]},
        ]),
        "{data:#}"
    );
    let data = f.ok("wrk", &["graph", "ready"]);
    assert_eq!(data["count"], 0, "{data:#}");
    // Once the head is in main the second task is free again.
    f.git(&["merge", "-q", "--ff-only", "work"]);
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert_eq!(data["node"]["id"], other, "{data:#}");
    assert_eq!(
        reasons(&data["passed_over"]),
        vec![(NODE.to_string(), "merged, not closed".to_string())],
        "{data:#}"
    );
}

/// Main's commits that a lane merged in name nothing for the lane's round:
/// a task main's own commit names (after the round's base) isn't held
/// `in a candidate` by a round over a range that merged main (friction
/// F397, verify round 3).
#[test]
fn a_task_only_main_s_merged_commits_name_is_not_held() {
    let (f, goal, other) = taken_fixture();
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["switch", "-q", "-c", "work"]);
    f.commit_reviewed("src/lib.rs", "work\n");
    // Main moves on with a commit that names the other task.
    f.git(&["switch", "-q", "main"]);
    f.git(&[
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        &format!("main's work\n\nTask: {other}"),
    ]);
    // The lane merges main, so base..head holds main's commit too.
    f.git(&["switch", "-q", "work"]);
    f.git(&["merge", "-q", "--no-edit", "main"]);
    let head = f.git(&["rev-parse", "HEAD"]);
    f.git(&["switch", "-q", "main"]);
    let (code, envelope) = f.request(&format!("{base}..{head}"), &["--id", "rr-main"]);
    assert_eq!(code, 0, "{envelope:#}");
    let data = f.ok("orchestrator", &["goal", "next", goal]);
    assert_eq!(data["node"]["id"], other, "offered: {data:#}");
    assert_eq!(
        reasons(&data["passed_over"]),
        vec![(NODE.to_string(), "in review".to_string())],
        "{data:#}"
    );
}

/// A `review_request` sent with `--node` and `--range` opens the node's
/// review round in the send's own transaction, with its recipients as
/// reviewers, so a fixed finding can be verified through the CLI alone. A
/// retry of the same send opens nothing more; the same id with another
/// binding is another request.
#[test]
fn a_review_request_with_a_node_opens_the_round_a_verify_needs() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix = f.commit("src/lib.rs", "fixed\n");
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix]);
    let (_, code) = f.refused("rev", &["entry", "verify", NODE, "F1", "--at", &fix]);
    assert_eq!(code, "entry.not_covered", "no round yet");
    // Abbreviated SHAs resolve to full ids before anything is sent.
    let range = format!("{}..{}", &base[..10], &fix[..10]);
    let (code, envelope) = f.request(&range, &["--id", "rr-1"]);
    assert_eq!(code, 0, "{envelope:#}");
    let data = &envelope["data"];
    assert_eq!(data["round"]["entry"], format!("{NODE}#V1"), "{envelope:#}");
    assert_eq!(data["round"]["anchored"], "main", "{envelope:#}");
    let rounds = f.rounds();
    assert_eq!(rounds.len(), 1, "{rounds:#?}");
    assert_eq!(rounds[0]["title"], "Review the fix");
    assert_eq!(rounds[0]["range"], json!({"base": base, "sha": fix}));
    assert_eq!(rounds[0]["reviewers"], json!(["rev"]));
    assert_eq!(rounds[0]["request"], "rr-1");
    f.ok("rev", &["entry", "verify", NODE, "F1", "--at", &fix]);
    assert_eq!(f.state("F1"), "verified");
    // The same send again: a duplicate, and no second round.
    let (code, envelope) = f.request(&range, &["--id", "rr-1"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["duplicate"], true, "{envelope:#}");
    assert!(envelope["data"]["round"].is_null(), "{envelope:#}");
    assert_eq!(f.rounds().len(), 1);
    // The same id with another range is another request, never a silent
    // duplicate keeping the old range.
    let (code, envelope) = f.request(&format!("{base}..{base}"), &["--id", "rr-1"]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(envelope["diagnostics"][0]["code"], "msg.id_reused");
    assert_eq!(f.rounds().len(), 1);
    // The same id without the binding is a different request.
    let (code, envelope) = f.run(
        "orchestrator",
        &[
            "msg",
            "send",
            "--kind",
            "review_request",
            "--to",
            "rev",
            "--id",
            "rr-1",
            "--text",
            "Review the fix\nwith care",
        ],
    );
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(envelope["diagnostics"][0]["code"], "msg.id_reused");
}

/// A review request with `--node` names exactly one node
/// (`msg.review_multi_node`) and needs `--range` (`msg.review_unranged`),
/// each refused whole with nothing sent; one node named twice is one node; a
/// range that doesn't resolve sends nothing; without `--node` a review
/// request sends as before, and `--range` belongs to review requests alone.
#[test]
fn review_requests_bind_one_node_with_a_range_or_send_nothing() {
    const OTHER: &str = "task-0192f3a4-0000-7000-8000-00000000c106";
    let f = Fixture::new("Body.\n");
    f.commit(
        ".mdkg/work/task-other.md",
        &format!(
            "---\nid: {OTHER}\ntype: task\ntitle: Other\nstatus: todo\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nOther.\n"
        ),
    );
    let base = f.git(&["rev-parse", "HEAD~1"]);
    let head = f.git(&["rev-parse", "HEAD"]);
    let range = format!("{base}..{head}");
    let inbox = || {
        f.ok("rev", &["msg", "inbox", "--no-mark"])["messages"]
            .as_array()
            .map_or(0, Vec::len)
    };
    let refused = |envelope: &Value| {
        envelope["diagnostics"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["severity"] == "error"))
            .map(|d| d["code"].clone())
            .unwrap_or_default()
    };
    let (code, envelope) = f.request(&range, &["--node", OTHER]);
    assert_eq!(code, 1, "{envelope:#}");
    assert_eq!(refused(&envelope), "msg.review_multi_node");
    assert!(
        envelope["diagnostics"][0]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("--node"),
        "{envelope:#}"
    );
    let (code, envelope) = f.run(
        "orchestrator",
        &[
            "msg",
            "send",
            "--kind",
            "review_request",
            "--to",
            "rev",
            "--node",
            NODE,
            "--text",
            "Review",
        ],
    );
    assert_eq!(code, 1, "{envelope:#}");
    assert_eq!(refused(&envelope), "msg.review_unranged");
    assert!(
        envelope["diagnostics"][0]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("--range"),
        "{envelope:#}"
    );
    let (_, envelope) = f.request(&format!("{base}..0123456789abcdef"), &[]);
    assert_eq!(refused(&envelope), "entry.unknown_commit", "{envelope:#}");
    let (_, envelope) = f.request(&range, &["--node", "task-nope"]);
    assert_eq!(refused(&envelope), "node.not_found", "{envelope:#}");
    assert_eq!(inbox(), 0, "nothing sent");
    assert!(f.rounds().is_empty(), "no round opened");
    // The same node twice is one node.
    let (code, envelope) = f.request(&range, &["--node", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(f.rounds().len(), 1);
    // Without --node, as before; --range alone, or on another kind, isn't.
    let plain = [
        "msg",
        "send",
        "--kind",
        "review_request",
        "--to",
        "rev",
        "--text",
        "Review",
    ];
    f.ok("orchestrator", &plain);
    assert_eq!(f.rounds().len(), 1);
    let (code, _) = f.run(
        "orchestrator",
        &[plain.as_slice(), &["--range", &range]].concat(),
    );
    assert_ne!(code, 0);
    let (code, envelope) = f.run(
        "orchestrator",
        &[
            "msg", "send", "--kind", "note", "--to", "rev", "--node", NODE, "--range", &range,
            "--text", "Note",
        ],
    );
    assert_eq!(code, 1, "{envelope:#}");
    assert_eq!(refused(&envelope), "usage.invalid_arguments");
    let hint = envelope["diagnostics"][0]["hint"]
        .as_str()
        .unwrap_or_default();
    for flag in ["--node", "--kind review_request", "--range"] {
        assert!(hint.contains(flag), "{envelope:#}");
    }
    assert_eq!(inbox(), 2);
}

/// Through the send: a node's third review request is refused whole with
/// `entry.round_cap` (nothing sent, no round), its message naming the node
/// and the rounds counted and its hint how a person overrides; a person's
/// decision naming the cap, made outside a turn, lets exactly one more
/// request through.
#[test]
fn a_third_review_request_is_refused_until_a_person_overrides() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "fixed\n");
    let range = format!("{base}..{head}");
    let inbox = || {
        f.ok("rev", &["msg", "inbox", "--no-mark"])["messages"]
            .as_array()
            .map_or(0, Vec::len)
    };
    for _ in 0..2 {
        let (code, envelope) = f.request(&range, &[]);
        assert_eq!(code, 0, "{envelope:#}");
    }
    let refused = || {
        let (code, envelope) = f.request(&range, &[]);
        assert_ne!(code, 0, "{envelope:#}");
        envelope["diagnostics"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["severity"] == "error"))
            .cloned()
            .unwrap_or_else(|| panic!("an error: {envelope:#}"))
    };
    let d = refused();
    assert_eq!(d["code"], "entry.round_cap", "{d:#}");
    let message = d["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(NODE) && message.contains("2 review rounds"),
        "{d:#}"
    );
    let hint = d["hint"].as_str().unwrap_or_default();
    for part in ["entry decide", NODE, "round_cap", "human:"] {
        assert!(hint.contains(part), "{part}: {d:#}");
    }
    assert_eq!(inbox(), 2, "the refused request isn't sent");
    assert_eq!(f.rounds().len(), 2, "and opens no round");
    f.ok(
        "human:peer",
        &[
            "entry",
            "decide",
            NODE,
            "--title",
            "override round_cap: a third pass",
        ],
    );
    let (code, envelope) = f.request(&range, &[]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(f.rounds().len(), 3);
    assert_eq!(refused()["code"], "entry.round_cap");
    assert_eq!(inbox(), 3);
}

/// The round cap through the CLI: after two clean rounds, `msg send --verify`
/// opens a third round past the cap with no override, marked in `entry list`
/// (text and JSON) and `entry show`; `review rounds` counts it as the cap
/// does; a plain request is still refused, its hint naming `--verify` and the
/// typed override; and `entry decide --override round_cap` by a person lets
/// exactly one more code request through.
#[test]
fn a_verify_request_opens_past_the_cap_and_review_rounds_counts_it() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "fixed\n");
    let range = format!("{base}..{head}");
    for round in ["V1", "V2"] {
        let (code, envelope) = f.request(&range, &[]);
        assert_eq!(code, 0, "{envelope:#}");
        f.ok(
            "rev",
            &[
                "entry",
                "complete",
                NODE,
                round,
                "--range",
                &range,
                "--verdict",
                "clean",
            ],
        );
    }
    let fix = f.commit("src/two.rs", "fixed again\n");
    let fixed = format!("{base}..{fix}");
    let (code, envelope) = f.request(&fixed, &["--verify"]);
    assert_eq!(code, 0, "{envelope:#}");
    let v3 = f.ok("rev", &["entry", "show", NODE, "V3"]);
    assert_eq!(
        v3["entry"]["verify"],
        json!({"after": head, "round": "V2"}),
        "{v3:#}"
    );
    let text = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        let out = f
            .env(&mut c)
            .args(["--root", f.repo.to_str().expect("root"), "--as", "rev"])
            .args(args)
            .output()
            .expect("mdkg");
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).expect("utf-8")
    };
    let list = text(&["entry", "list", NODE, "--kind", "review"]);
    assert!(
        list.contains(&format!(
            "V3 review requested: Review the fix [verify after {} (V2)]",
            &head[..12]
        )),
        "{list}"
    );
    assert!(
        !list.contains("V1 review closed: Review the fix ["),
        "{list}"
    );
    let count = f.ok("rev", &["review", "rounds", NODE]);
    assert_eq!(
        count,
        json!({"node": NODE, "rounds": 2, "verify": 1, "overrides": 0, "cap": 2,
               "allowed": 2, "opens": false}),
        "{count:#}"
    );
    let shown = text(&["review", "rounds", NODE]);
    assert!(
        shown.contains("\"rounds\": 2") && shown.contains("\"opens\": false"),
        "{shown}"
    );
    let (code, envelope) = f.request(&fixed, &[]);
    assert_ne!(code, 0, "{envelope:#}");
    let d = envelope["diagnostics"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["severity"] == "error"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(d["code"], "entry.round_cap", "{d:#}");
    let hint = d["hint"].as_str().unwrap_or_default();
    for part in ["--verify", "--override round_cap", "review rounds"] {
        assert!(hint.contains(part), "{part}: {d:#}");
    }
    f.ok(
        "human:peer",
        &[
            "entry",
            "decide",
            NODE,
            "--override",
            "round_cap",
            "--title",
            "a third pass",
        ],
    );
    let decided = f.ok("rev", &["entry", "show", NODE, "D1"]);
    assert_eq!(decided["entry"]["override"], "round_cap", "{decided:#}");
    let (code, envelope) = f.request(&fixed, &[]);
    assert_eq!(code, 0, "{envelope:#}");
    let count = f.ok("rev", &["review", "rounds", NODE]);
    assert_eq!(
        (count["rounds"].clone(), count["overrides"].clone()),
        (json!(3), json!(1))
    );
}

/// Anchoring reads only the configured main ref, never `MDKG_MAIN_REF`: a
/// round from a base only the work branch holds stays unanchored with the
/// override naming that branch, and the send says so.
#[test]
fn a_send_anchors_on_the_configured_main_never_mdkg_main_ref() {
    let f = Fixture::new("Body.\n");
    f.git(&["checkout", "-q", "-b", "work"]);
    let x1 = f.commit("src/lib.rs", "one\n");
    let x2 = f.commit_reviewed("src/lib.rs", "two\n");
    let range = format!("{x1}..{x2}");
    let (code, envelope) = f.request_with(&range, &[], &[("MDKG_MAIN_REF", "work")]);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(
        envelope["data"]["round"]["anchored"].is_null(),
        "{envelope:#}"
    );
    let warned = envelope["diagnostics"]
        .as_array()
        .is_some_and(|d| d.iter().any(|d| d["code"] == "entry.round_unanchored"));
    assert!(warned, "{envelope:#}");
    assert!(f.rounds()[0]["anchored"].is_null());
}

/// A range whose head the graph commit holds and no main tip does is a graph
/// range, anchored as the node's first round whatever main is; a range whose
/// head main holds anchors on main, even when the graph shares that history
/// (checkout mode, where mdkg-graph forked from main).
#[test]
fn graph_ranges_anchor_first_and_shared_history_anchors_on_main() {
    let f = Fixture::new("Body.\n");
    let c0 = f.git(&["rev-parse", "HEAD"]);
    let c1 = f.commit("src/lib.rs", "one\n");
    // The graph takes main's c1, then a design edit of its own.
    let graph = f.graph();
    let g = graph.to_str().expect("graph");
    f.git(&["-C", g, "merge", "-q", "--ff-only", "main"]);
    fs::write(graph.join("design.md"), "Design.\n").expect("design");
    f.git(&["-C", g, "add", "design.md"]);
    f.git(&["-C", g, "commit", "-qm", &format!("Design\n\nTask: {NODE}")]);
    let g1 = f.git(&["-C", g, "rev-parse", "HEAD"]);
    let anchored = |range: String, id: &str| {
        let (code, envelope) = f.request(&range, &["--id", id]);
        assert_eq!(code, 0, "{envelope:#}");
        envelope["data"]["round"]["anchored"].clone()
    };
    // A graph range: the node's first round anchors "first", though main
    // resolves and holds its base.
    assert_eq!(anchored(format!("{c0}..{g1}"), "rr-g"), "first");
    // c1 is shared: main holds it, so it's code, anchored on main.
    assert_eq!(anchored(format!("{c0}..{c1}"), "rr-shared"), "main");
    // A later graph round from another base anchors nothing.
    assert!(anchored(format!("{c1}..{g1}"), "rr-g2").is_null());
}

/// The `# Ledger` section never pushes a node file over the graph's
/// `index.limits.max_file_bytes`, which would fail every index read: `done`
/// writes none, warns `entry.ledger_unwritten`, and settles; the graph still
/// indexes.
#[test]
fn the_ledger_section_never_pushes_a_file_over_the_index_limit() {
    let f = Fixture::new("Body.\n");
    let size = fs::metadata(f.repo.join(NODE_PATH)).expect("node").len();
    let path = f.repo.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("json");
    config["index"] = json!({"limits": {"max_file_bytes": size + 64}});
    f.commit(".mdkg/config.json", &config.to_string());
    f.ok("wrk", &["claim", NODE]);
    f.ok(
        "wrk",
        &["entry", "add", NODE, "--kind", "issue", "--title", "Later"],
    );
    f.ok(
        "orchestrator",
        &["entry", "residual", NODE, "I1", "--reason", "next release"],
    );
    let (code, envelope) = f.run("wrk", &["done", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    let warned = envelope["diagnostics"]
        .as_array()
        .is_some_and(|d| d.iter().any(|d| d["code"] == "entry.ledger_unwritten"));
    assert!(warned, "{envelope:#}");
    let text = fs::read_to_string(f.repo.join(NODE_PATH)).expect("node");
    assert!(!text.contains("# Ledger"), "{text}");
    assert!(text.len() as u64 <= size + 64);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

impl Fixture {
    /// A blocker finding F1 on NODE, open, as rev's.
    fn blocker(&self) {
        self.ok(
            "rev",
            &[
                "entry",
                "add",
                NODE,
                "--kind",
                "finding",
                "--severity",
                "blocker",
                "--title",
                "Broken",
            ],
        );
    }
}

/// A coordinator's `done --residual` on a node no live lease holds records a
/// residual for each failure, a finding's and a requirement's, all in one
/// transaction, then completes and settles; a worker's is refused with
/// nothing recorded.
#[test]
fn done_residual_is_a_coordinators_and_records_every_failure() {
    let f = Fixture::new("Body.\n\n# Requirements\n\n- R1: The thing shall work.\n");
    f.ok("wrk", &["claim", NODE]);
    f.blocker();
    let (code, refused) = f.refused("wrk", &["done", NODE, "--residual", "ship it"]);
    assert_eq!((code, refused.as_str()), (5, "entry.not_allowed"));
    assert_eq!(f.state("F1"), "open", "nothing recorded");
    f.ok("wrk", &["release", NODE]);
    let done = f.ok("orchestrator", &["done", NODE, "--residual", "ship it"]);
    assert_eq!(
        done["residuals"],
        json!([format!("{NODE}#F1"), format!("{NODE}#R1")]),
        "{done:#}"
    );
    assert_eq!(f.state("F1"), "residual");
    assert_eq!(f.state("R1"), "waived");
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    assert_eq!(store.ledger_settles(&node).expect("settles").len(), 1);
}

/// Completes round `id` over `base..head` as clean, as rev.
fn complete_clean(f: &Fixture, id: &str, base: &str, head: &str) {
    let range = format!("{base}..{head}");
    // From a checkout at the round's head, as the kernel requires of a
    // reviewer, then back where the test was.
    let branch = f.git(&["rev-parse", "--abbrev-ref", "HEAD"]);
    let was = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "--quiet", "--detach", head]);
    f.ok(
        "rev",
        &[
            "entry",
            "complete",
            NODE,
            id,
            "--range",
            &range,
            "--verdict",
            "clean",
        ],
    );
    let back = if branch == "HEAD" { was } else { branch };
    f.git(&["checkout", "--quiet", &back]);
}

/// A lane's merge of main lands none of main's paths, so a file main changes
/// after the landing (another task's, or one the wave regenerates) doesn't
/// fail the gate at main; a lane path main changes does.
#[test]
fn a_lanes_merge_of_main_counts_none_of_mains_later_changes() {
    let f = Fixture::new("Body.\n");
    f.git(&["checkout", "-qb", "lane"]);
    f.commit("src/lane.rs", "lane\n");
    f.git(&["checkout", "-q", "main"]);
    f.commit("docs/other.md", "two\n");
    let m1 = f.commit("schemas/s.json", "{}\n");
    f.git(&["checkout", "-q", "lane"]);
    f.git(&["merge", "-q", "--no-edit", "main"]);
    let x1 = f.git(&["rev-parse", "HEAD"]);
    f.open_round_for(&m1, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &m1, &x1);
    // Main moves on, then takes the lane.
    f.git(&["checkout", "-q", "main"]);
    f.commit("docs/other.md", "done\n");
    f.commit("schemas/s.json", "{\"a\":1}\n");
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    // The lane's own path still counts.
    f.commit("src/lane.rs", "changed on main\n");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let failure = &envelope["data"]["failures"][0];
    assert_eq!(
        failure["data"]["paths"],
        json!(["src/lane.rs"]),
        "{envelope:#}"
    );
    // A direct commit on main lies outside the landing: a coordinator's walk
    // residual may accept it.
    assert_eq!(
        failure["data"]["uncovered"][0]["why"], "main_unattributed",
        "{envelope:#}"
    );
    assert_eq!(failure["residual"], true, "{envelope:#}");
}

/// The gate's third case: a wave branch merges main in, then main
/// fast-forwards to it, so the main tip the lane had merged is off main's
/// first-parent line. The landing is the wave's merge of the lane, and its
/// whole diff is landed, main's path the lane merged in included, so main's
/// later direct change to it counts, as one to the lane's own path does.
#[test]
fn a_merge_of_a_main_tip_a_wave_fast_forward_left_counts_none_of_mains_changes() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    f.commit("src/lane.rs", "lane\n");
    f.git(&["checkout", "-q", "main"]);
    let tip = f.commit("docs/other.md", "two\n");
    f.git(&["checkout", "-q", "lane"]);
    f.git(&["merge", "-q", "--no-edit", "main"]);
    let x1 = f.git(&["rev-parse", "HEAD"]);
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // The wave: forked before `tip`, it takes the lane, then main, and
    // main fast-forwards to it.
    f.git(&["checkout", "-q", "main"]);
    f.commit("docs/other.md", "done\n");
    f.git(&["checkout", "-qb", "wave", &base]);
    f.commit("src/wave.rs", "wave\n");
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "main"]);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--ff-only", "wave"]);
    let line = f.git(&["rev-list", "--first-parent", "HEAD"]);
    assert!(!line.lines().any(|c| c == tip), "{tip} is off the line");
    // The landed paths are the landing's whole diff, so main's path the lane
    // merged in counts, and the lane's own path does.
    let later = f.commit("docs/other.md", "later\n");
    let lane = f.commit("src/lane.rs", "changed on main\n");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let failure = &envelope["data"]["failures"][0];
    assert_eq!(
        failure["data"]["paths"],
        json!(["docs/other.md", "src/lane.rs"]),
        "{envelope:#}"
    );
    // Direct commits on main lie outside the landing: a coordinator's walk
    // residual may accept them.
    let mut got = uncovered(&envelope);
    got.sort();
    let mut want = vec![
        (later, "main_unattributed".to_string()),
        (lane, "main_unattributed".to_string()),
    ];
    want.sort();
    assert_eq!(got, want, "{envelope:#}");
    assert_eq!(failure["residual"], true, "{envelope:#}");
}

/// A later part of the work starts from the reviewed and merged base of
/// an earlier one and merges that base in, then main: what the first
/// merge brings in is in the base's history, so with the merge of main
/// none of main's paths are the later part's, and a change main makes to
/// them after doesn't fail the later part's gate.
#[test]
fn a_merge_of_the_walks_own_base_counts_none_of_its_paths() {
    let f = Fixture::new("Body.\n");
    let start = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "one"]);
    let p1 = f.commit("src/one.rs", "one\n");
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "one"]);
    f.git(&["checkout", "-qb", "two", &start]);
    f.commit("src/two.rs", "two\n");
    f.git(&["merge", "-q", "--no-edit", &p1]);
    f.git(&["checkout", "-q", "main"]);
    f.commit("docs/other.md", "two\n");
    f.git(&["checkout", "-q", "two"]);
    f.git(&["merge", "-q", "--no-edit", "main"]);
    let x2 = f.git(&["rev-parse", "HEAD"]);
    f.open_round_for(&p1, &x2, "m1", &["rev"]);
    complete_clean(&f, "V1", &p1, &x2);
    f.git(&["checkout", "-q", "main"]);
    f.commit("src/one.rs", "changed on main\n");
    f.commit("docs/other.md", "later\n");
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "two"]);
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    f.commit("src/two.rs", "changed on main\n");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        envelope["data"]["failures"][0]["data"]["paths"],
        json!(["src/two.rs"]),
        "{envelope:#}"
    );
}

/// The same ruling's other side: a merge whose second parent is lane work
/// main never pointed at, such as a round over a wave's merge of the lane,
/// still counts the lane's paths, though main holds that work now (main's
/// merge of the wave is the landing).
#[test]
fn a_merge_of_lane_work_main_never_pointed_at_still_counts_its_paths() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    f.commit("src/lane.rs", "lane\n");
    f.git(&["checkout", "-qb", "wave", &base]);
    f.commit("src/wave.rs", "wave\n");
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let w = f.git(&["rev-parse", "HEAD"]);
    f.open_round_for(&base, &w, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &w);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "wave"]);
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    f.commit("src/lane.rs", "changed on main\n");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        envelope["data"]["failures"][0]["data"]["paths"],
        json!(["src/lane.rs"]),
        "{envelope:#}"
    );
}

/// Several candidates in one wave: another candidate's change to a landed
/// file, merged cleanly after the landing, is its own landing's, so the gate
/// passes; a later edit of the file straight on main fails.
#[test]
fn two_candidates_in_one_wave_land_together() {
    let f = Fixture::new("Body.\n");
    let lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let text = |l: &[String]| l.join("\n") + "\n";
    let base = f.commit("src/shared.rs", &text(&lines));
    // This node's candidate changes line 2 and deletes line 5.
    f.git(&["checkout", "-qb", "one"]);
    let mut mine = lines.clone();
    mine[1] = "line 2, reviewed".into();
    mine.remove(4);
    let head = f.commit("src/shared.rs", &text(&mine));
    f.open_round_for(&base, &head, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &head);
    // Another candidate changes line 18.
    f.git(&["checkout", "-q", "-b", "two", &base]);
    let mut theirs = lines.clone();
    theirs[17] = "line 18, theirs".into();
    f.commit("src/shared.rs", &text(&theirs));
    // The wave merges both.
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "one"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "two"]);
    let mut both = mine.clone();
    both[16] = "line 18, theirs".into();
    assert_eq!(
        std::fs::read_to_string(f.repo.join("src/shared.rs")).expect("shared"),
        text(&both)
    );
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    // A later edit of the file straight on main, whatever it changes, is
    // outside the landings (content protection is another check's).
    let mut undeleted = both.clone();
    undeleted.insert(4, "line 5".into());
    let edit = f.commit("src/shared.rs", &text(&undeleted));
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(edit, "main_unattributed".to_string())],
        "{envelope:#}"
    );
}

/// Main's later change to a path the landing didn't change counts for
/// nothing; main's change to the lane's own file is outside the landing,
/// which a coordinator's `done --residual` may accept, recorded as `waived`.
/// A squash of main carrying that content reads settled; one that alters a
/// reviewed path the residual didn't accept reads unsettled.
#[test]
fn done_residual_accepts_a_main_edit_outside_the_landing() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "side"]);
    f.commit("docs/side.md", "side\n");
    f.git(&["checkout", "-q", "main"]);
    f.git(&["checkout", "-qb", "lane"]);
    f.commit("src/lane.rs", "lane\n");
    f.git(&["merge", "-q", "--no-edit", "side"]);
    let x1 = f.git(&["rev-parse", "HEAD"]);
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    f.commit("docs/other.md", "changed on main\n");
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    let edit = f.commit("src/lane.rs", "changed on main\n");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let failure = &envelope["data"]["failures"][0];
    assert_eq!(
        failure["data"]["paths"],
        json!(["src/lane.rs"]),
        "{envelope:#}"
    );
    assert_eq!(
        uncovered(&envelope),
        vec![(edit.clone(), "main_unattributed".to_string())],
        "{envelope:#}"
    );
    assert_eq!(failure["residual"], true, "{envelope:#}");
    let done = f.ok(
        "orchestrator",
        &[
            "done",
            NODE,
            "--at",
            &edit,
            "--residual",
            "main's edit, reviewed in its wave",
        ],
    );
    let residuals = done["residuals"].as_array().expect("residuals");
    assert_eq!(residuals.len(), 1, "{done:#}");
    assert!(
        residuals[0]
            .as_str()
            .is_some_and(|r| r.starts_with(&format!("{NODE}#I"))),
        "{done:#}"
    );
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    let settles = store.ledger_settles(&node).expect("settles");
    assert_eq!(settles.len(), 1);
    assert_eq!(settles[0]["waived"], json!(["src/lane.rs"]), "{settles:#?}");
    drop(store);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
    // The done revision squashed onto a branch without the landing, with
    // the settled tree: it reads settled.
    f.git(&["checkout", "-q", "-b", "squashed", &base]);
    f.git(&["merge", "-q", "--squash", "main"]);
    f.git(&["commit", "-qm", "squashed"]);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
    // A squash that alters a reviewed path the residual didn't accept
    // reads unsettled.
    f.git(&["checkout", "-q", "-b", "altered", &base]);
    f.git(&["merge", "-q", "--squash", "main"]);
    std::fs::write(f.repo.join("docs/side.md"), "altered in the squash\n").expect("write");
    f.git(&["add", "docs/side.md"]);
    f.git(&["commit", "-qm", "squashed, altered"]);
    assert_eq!(f.read_status(), (json!("done (unsettled)"), json!(false)));
}

/// A lane's own commit after its last review round, which its landing
/// brought, fails the gate at main, and no residual accepts it, whatever its reason
/// says: one naming the commit as the final triage, in any case, is
/// refused like any other, and records nothing. Only a round covers it.
#[test]
fn done_residual_never_covers_the_lanes_own_later_change_whatever_its_reason_says() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    f.commit("src/lane.rs", "lane\n");
    let x1 = f.commit("src/other.rs", "other\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // The lane's own change after the last round.
    let triage = f.commit("src/lane.rs", "lane, final fix\n");
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let failures = envelope["data"]["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 1, "{envelope:#}");
    let content = &failures[0];
    assert_eq!(content["reason"], "not_covered", "{envelope:#}");
    assert_eq!(
        content["data"]["paths"],
        json!(["src/lane.rs"]),
        "{envelope:#}"
    );
    assert_eq!(content["residual"], false, "{envelope:#}");
    let short = &triage[..12];
    let hint = content["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains("`done --residual` can't accept them")
            && hint.contains(&format!("{short} (residue)"))
            && !hint.contains("triage"),
        "{envelope:#}"
    );
    for reason in [
        "final fixes".to_string(),
        format!("final triage {short}"),
        format!("Final triage {triage}: fixed F1"),
        format!("FINAL TRIAGE {short}"),
        format!("final fixes at {x1}"),
    ] {
        let (code, envelope) = f.run("orchestrator", &["done", NODE, "--residual", &reason]);
        assert_ne!(code, 0, "{reason}: {envelope:#}");
        let error = envelope["diagnostics"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["severity"] == "error"))
            .expect("an error");
        assert_eq!(error["code"], "entry.gate_failed", "{reason}: {envelope:#}");
        let hint = error["hint"].as_str().unwrap_or_default();
        assert!(
            hint.contains("--residual can't accept these") && !hint.contains("triage"),
            "{reason}: {envelope:#}"
        );
    }
    let shown = f.ok("rev", &["entry", "list", NODE]);
    assert!(
        !shown.to_string().contains("\"residual\""),
        "no residual recorded: {shown:#}"
    );
    assert_ne!(f.read_status().0, json!("done"));
}

/// `done --at <head>` judges the gate at the merge that brought the
/// task's head in: a later task's change to the same reviewed lines,
/// merged after it, doesn't count against it, while the lane's own
/// change after its last round still needs a round of its own, judged
/// there too. A head HEAD doesn't hold is refused.
#[test]
fn done_at_the_merged_head_ignores_a_later_tasks_edit_to_the_same_lines() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let text = |l: &[String]| l.join("\n") + "\n";
    let base = f.commit("src/a.rs", &text(&lines));
    f.git(&["checkout", "-qb", "lane"]);
    let mut mine = lines.clone();
    mine[1] = "line 2, reviewed".into();
    let x1 = f.commit("src/a.rs", &text(&mine));
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // The lane's final triage, after its last round, rewrites the
    // reviewed line (another line of the file would need no residual).
    mine[1] = "line 2, final triage".into();
    let triage = f.commit("src/a.rs", &text(&mine));
    // A commit main never holds.
    f.git(&["checkout", "-qb", "elsewhere"]);
    let off = f.commit("src/b.rs", "off main\n");
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    // A later task changes the same reviewed line on main.
    let mut later = mine.clone();
    later[1] = "line 2, a later task".into();
    let tip = f.commit("src/a.rs", &text(&later));

    let (_, code) = f.refused("orchestrator", &["done", NODE]);
    assert_eq!(code, "entry.gate_failed");
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &tip]);
    assert_eq!(code, "entry.gate_failed");
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &off]);
    assert_eq!(code, "entry.head_unmerged");
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", "0123456789ab"]);
    assert_eq!(code, "entry.unknown_commit");
    // At the head, the lane's change after its round still needs a round.
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &triage]);
    assert_eq!(code, "entry.gate_failed");
    let (code, gate) = f.run("rev", &["entry", "gate", NODE, "--at", &triage]);
    assert_eq!(code, 2, "{gate:#}");
    let failures = gate["data"]["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 1, "{gate:#}");
    assert_eq!(
        failures[0]["data"]["paths"],
        json!(["src/a.rs"]),
        "{gate:#}"
    );
    // An off-main head records no residual.
    let reason = format!("final triage {}", &triage[..12]);
    let (_, code) = f.refused(
        "orchestrator",
        &["done", NODE, "--at", &off, "--residual", &reason],
    );
    assert_eq!(code, "entry.head_unmerged");
    let shown = f.ok("rev", &["entry", "list", NODE]);
    assert!(
        !shown.to_string().contains("\"residual\""),
        "no residual recorded: {shown:#}"
    );
    // Nor does a residual naming it as the final triage.
    let (_, code) = f.refused(
        "orchestrator",
        &["done", NODE, "--at", &triage, "--residual", &reason],
    );
    assert_eq!(code, "entry.gate_failed");
    // A round over it covers it.
    f.open_round_for(&base, &triage, "m2", &["rev"]);
    complete_clean(&f, "V2", &base, &triage);
    f.ok("orchestrator", &["done", NODE, "--at", &triage]);
    // Settled at the head: main's later change doesn't make it read as
    // unsettled.
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

/// Plain `done` finds the merge that brought the reviewed head in and
/// judges there: a later task's edit to the reviewed line, merged after
/// it, doesn't count, and `done --at` the head judges the same merge.
#[test]
fn done_judges_at_the_merge_of_the_reviewed_head_after_a_later_edit_on_main() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.commit("src/a.rs", "one\ntwo\n");
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit("src/a.rs", "one\ntwo, reviewed\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    f.commit("src/a.rs", "one\ntwo, a later task\n");
    let (code, gate) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "the gate at HEAD fails: {gate:#}");
    f.ok("orchestrator", &["done", NODE]);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

/// A wave's shape: a lane merged into an integration branch, then a second
/// lane's change to the same reviewed line merged after it, then the
/// integration branch merged into main, with the wave's receipt. The landing
/// is the wave's merge of the lane, and the second lane's commit is its own
/// landing's, which its own gate judges (content protection is another
/// check's), so the gate at HEAD passes, and `done` does.
#[test]
fn done_passes_at_the_integration_merge_of_its_lane() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.commit("src/a.rs", "one\ntwo\n");
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit("src/a.rs", "one\ntwo, reviewed\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["checkout", "-qb", "wave"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    f.git(&["checkout", "-qb", "other"]);
    f.commit("src/a.rs", "one\ntwo, the other lane\n");
    f.git(&["checkout", "-q", "wave"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "other"]);
    let wave = f.git(&["rev-parse", "HEAD"]);
    f.receipt("w1", &base, &wave, &[]);
    f.git(&["checkout", "-q", "main"]);
    f.commit("src/c.rs", "main moved\n");
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "wave"]);
    let gate = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(gate["ok"], true, "{gate:#}");
    f.ok("orchestrator", &["done", NODE]);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

/// A file the lane got from main: main created it, the lane merged main
/// in and changed one line of it, and main changed another line before
/// the wave merged the lane cleanly. Only the lane's own line is its
/// review, so `done --at` the head passes at that merge, and `entry gate
/// --at` the head judges the same merge and names both.
#[test]
fn a_file_the_lane_got_from_main_counts_only_the_lanes_own_lines() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let text = |l: &[String]| l.join("\n") + "\n";
    let base = f.commit("src/lane.rs", "lane\n");
    f.git(&["checkout", "-qb", "lane"]);
    f.commit("src/lane.rs", "lane, reviewed\n");
    // Main creates the file (another task's move), and the lane takes it.
    f.git(&["checkout", "-q", "main"]);
    f.commit("src/moved.rs", &text(&lines));
    f.git(&["checkout", "-q", "lane"]);
    f.git(&["merge", "-q", "--no-edit", "main"]);
    let mut mine = lines.clone();
    mine[14] = "line 15, the lane's".into();
    let x1 = f.commit("src/moved.rs", &text(&mine));
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // Main changes another line of it, then merges the lane cleanly.
    f.git(&["checkout", "-q", "main"]);
    let mut theirs = lines.clone();
    theirs[1] = "line 2, main's".into();
    f.commit("src/moved.rs", &text(&theirs));
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let gate = f.ok("rev", &["entry", "gate", NODE, "--at", &x1]);
    assert_eq!(gate["ok"], true, "{gate:#}");
    assert_eq!(gate["at"], json!(merge), "{gate:#}");
    assert_eq!(gate["head"], json!(x1), "{gate:#}");
    // At the head itself, nothing to name.
    let here = f.ok("rev", &["entry", "gate", NODE, "--at", &merge]);
    assert_eq!(here["at"], json!(merge), "{here:#}");
    assert!(here.get("head").is_none(), "{here:#}");
    f.ok("orchestrator", &["done", NODE, "--at", &x1]);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

/// From a lane that merged main in after its reviewed round, `entry gate
/// --at main` judges main itself, as before: main doesn't hold the final
/// round's head, so the lane's merge of main isn't where it came in, and
/// `done --at main` refuses the same commit.
#[test]
fn gate_at_a_main_without_the_final_head_judges_main_itself() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit("src/lane.rs", "lane\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    let main = f.commit("src/main.rs", "main moved\n");
    f.git(&["checkout", "-q", "lane"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "main"]);
    let (_, gate) = f.run("rev", &["entry", "gate", NODE, "--at", &main]);
    assert_eq!(gate["data"]["at"], json!(main), "{gate:#}");
    assert!(gate["data"].get("head").is_none(), "{gate:#}");
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &main]);
    assert_eq!(code, "entry.head_unmerged");
}

/// Main merged the lane's change partway through its walk, then another
/// task on main rewrote that reviewed line before main merged the lane's
/// head. The reviewed content landed at the first merge, and main's
/// later edit is that other task's, under its own gate,
/// so `done --at` the
/// head passes at the second merge.
#[test]
fn a_reviewed_line_main_merged_mid_walk_and_then_changed_stays_landed() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.commit("src/a.rs", "one\ntwo\n");
    f.git(&["checkout", "-qb", "lane"]);
    f.commit("src/a.rs", "one\ntwo, the lane's\n");
    // Main merges the lane partway.
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    f.git(&["checkout", "-q", "lane"]);
    let x1 = f.commit("src/b.rs", "b\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // Another task on main rewrites the lane's reviewed line, then main
    // merges the lane's head.
    f.git(&["checkout", "-q", "main"]);
    f.commit("src/a.rs", "one\ntwo, rewritten on main\n");
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let gate = f.ok("rev", &["entry", "gate", NODE, "--at", &x1]);
    assert_eq!(gate["ok"], true, "{gate:#}");
    assert_eq!(gate["at"], json!(merge), "{gate:#}");
    f.ok("orchestrator", &["done", NODE, "--at", &x1]);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

/// Two lanes add an entry at the same place in a list; the wave merges
/// one, then resolves the other's conflict by keeping both. The
/// resolution only keeps both sides, so the second lane's review holds
/// there with no residual, and `entry gate --at` its head agrees with
/// `done`. A resolution that drops its entry fails at the same merge.
#[test]
fn a_wave_merge_that_keeps_both_sides_of_a_list_holds_the_review() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.commit("src/mod.rs", "mod a;\nmod z;\n");
    f.git(&["checkout", "-qb", "one"]);
    f.commit("src/mod.rs", "mod a;\nmod b;\nmod z;\n");
    f.git(&["checkout", "-q", "main"]);
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit("src/mod.rs", "mod a;\nmod c;\nmod z;\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["checkout", "-qb", "dropped"]);
    f.git(&["checkout", "-qb", "wave"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "one"]);
    // The conflict, resolved by hand: both entries.
    f.git(&[
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "-s",
        "ours",
        "lane",
    ]);
    let wave = f.commit("src/mod.rs", "mod a;\nmod b;\nmod c;\nmod z;\n");
    // Another wave resolves it by dropping the lane's entry.
    f.git(&["checkout", "-q", "dropped"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "one"]);
    f.git(&[
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "-s",
        "ours",
        "lane",
    ]);
    let bad = f.commit("src/mod.rs", "mod a;\nmod b;\nmod z;\n");
    let (code, gate) = f.run("rev", &["entry", "gate", NODE, "--at", &x1]);
    assert_eq!(code, 2, "{gate:#}");
    assert_eq!(gate["data"]["at"], json!(bad), "{gate:#}");
    assert_eq!(
        gate["data"]["failures"][0]["data"]["paths"],
        json!(["src/mod.rs"]),
        "{gate:#}"
    );
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &x1]);
    assert_eq!(code, "entry.gate_failed");
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--ff-only", "wave"]);
    // The wave's hand resolution is its own: its receipt holds it.
    let (code, _) = f.run("rev", &["entry", "gate", NODE, "--at", &x1]);
    assert_eq!(code, 2);
    f.receipt("w1", &base, &wave, &[]);
    let gate = f.ok("rev", &["entry", "gate", NODE, "--at", &x1]);
    assert_eq!(gate["ok"], true, "{gate:#}");
    assert_eq!(gate["at"], json!(wave), "{gate:#}");
    assert_eq!(gate["head"], json!(x1), "{gate:#}");
    f.ok("orchestrator", &["done", NODE, "--at", &x1]);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

/// The merge that brought the reviewed head in is itself judged: one
/// whose conflict resolution kept main's side of a reviewed line fails,
/// with `--at` the head or without it.
#[test]
fn done_fails_when_the_merge_of_the_head_altered_a_reviewed_line() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let text = |l: &[String]| l.join("\n") + "\n";
    let base = f.commit("src/a.rs", &text(&lines));
    f.git(&["checkout", "-qb", "lane"]);
    let mut mine = lines.clone();
    mine[1] = "line 2, reviewed".into();
    let x1 = f.commit("src/a.rs", &text(&mine));
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    let mut theirs = lines.clone();
    theirs[1] = "line 2, main".into();
    f.commit("src/a.rs", &text(&theirs));
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "-X", "ours", "lane"]);
    f.commit("src/c.rs", "later\n");
    let (_, code) = f.refused("orchestrator", &["done", NODE]);
    assert_eq!(code, "entry.gate_failed");
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &x1]);
    assert_eq!(code, "entry.gate_failed");
}

/// Main fast-forwarded to the lane: no merge brought the head in, so plain
/// `done` can't tell a later task's edit from the lane's own unreviewed
/// commits and judges HEAD. Its refusal names the reviewed head as no landing
/// and says to land it with a merge, the same for a worker and a coordinator,
/// with no `done --at` to try. A worker's `done --at` the head is refused for
/// its authority; the coordinator's judges it itself, where a fast-forward is
/// no landing either (`linear_landing`).
#[test]
fn done_after_a_fast_forward_judges_the_reviewed_head() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.commit("src/a.rs", "one\ntwo\n");
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit("src/a.rs", "one\ntwo, reviewed\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--ff-only", "lane"]);
    f.commit("src/a.rs", "one\ntwo, a later task\n");
    // The worker's refusal names the head as no landing, and `done --at`
    // is refused for it.
    f.ok("wrk", &["claim", NODE]);
    let (code, envelope) = f.run("wrk", &["done", NODE]);
    assert_ne!(code, 0, "{envelope:#}");
    let error = &envelope["diagnostics"][0];
    assert_eq!(error["code"], "entry.gate_failed", "{envelope:#}");
    let no_landing = format!(
        "the reviewed head {} reached HEAD with no merge, which is no landing \
         (`linear_landing`): land the reviewed head with a merge (`--no-ff`)",
        &x1[..12]
    );
    let hint = error["hint"].as_str().unwrap_or_default();
    assert!(
        hint.starts_with(&no_landing) && !hint.contains("--at") && !hint.contains("triage"),
        "{envelope:#}"
    );
    let (_, code) = f.refused("wrk", &["done", NODE, "--at", &x1]);
    assert_eq!(code, "entry.not_allowed");
    f.ok("wrk", &["release", NODE]);
    let (code, envelope) = f.run("orchestrator", &["done", NODE]);
    assert_ne!(code, 0, "{envelope:#}");
    let error = &envelope["diagnostics"][0];
    assert_eq!(error["code"], "entry.gate_failed", "{envelope:#}");
    assert!(
        error["hint"]
            .as_str()
            .is_some_and(|h| h.starts_with(&no_landing) && !h.contains("--at")),
        "the refusal names the reviewed head and why: {envelope:#}"
    );
    // Judged at the reviewed head itself, a fast-forward is no landing.
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &x1]);
    assert_eq!(code, "entry.gate_failed");
    assert_eq!(f.read_status().0, json!("todo"));
}

/// `done --at` must name a commit that holds the final round's head: the
/// review's base, which HEAD holds, sees no round and would skip the
/// reviewed-content walk, so it is refused, and the merge that dropped the
/// reviewed line still fails.
#[test]
fn done_at_a_commit_before_the_reviewed_head_is_refused() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let text = |l: &[String]| l.join("\n") + "\n";
    let base = f.commit("src/a.rs", &text(&lines));
    f.git(&["checkout", "-qb", "lane"]);
    let mut mine = lines.clone();
    mine[1] = "line 2, reviewed".into();
    let x1 = f.commit("src/a.rs", &text(&mine));
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    let mut theirs = lines.clone();
    theirs[1] = "line 2, main".into();
    let before = f.commit("src/a.rs", &text(&theirs));
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "-X", "ours", "lane"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    f.commit("src/c.rs", "later\n");
    for early in [&base, &before] {
        let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", early]);
        assert_eq!(code, "entry.head_unmerged");
    }
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &merge]);
    assert_eq!(code, "entry.gate_failed");
    assert_eq!(f.read_status().0, json!("todo"));
}

/// Of two merges that brought the reviewed head in, the earlier (the
/// wave's) dropped the reviewed line and the later (main's) restored it,
/// both hand resolutions, the wave's held by its receipt, and a
/// requirement is open at both: `done --residual` accepts the requirement
/// and records it alone.
#[test]
fn done_residual_takes_the_merge_whose_failures_it_may_accept() {
    let f = Fixture::new("Body.\n\n# Requirements\n\n- R1: The thing shall work.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let text = |l: &[String]| l.join("\n") + "\n";
    let base = f.commit("src/a.rs", &text(&lines));
    f.git(&["checkout", "-qb", "lane"]);
    let mut mine = lines.clone();
    mine[1] = "line 2, reviewed".into();
    let x1 = f.commit("src/a.rs", &text(&mine));
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // The integration branch drops the reviewed line when it merges the
    // lane, and main's merge of it restores the line.
    f.git(&["checkout", "-q", "main"]);
    f.git(&["checkout", "-qb", "wave"]);
    let mut theirs = lines.clone();
    theirs[1] = "line 2, wave".into();
    f.commit("src/a.rs", &text(&theirs));
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "-X", "ours", "lane"]);
    let dropped = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-q", "main"]);
    f.commit("src/c.rs", "main moved\n");
    f.git(&["merge", "-q", "--no-ff", "--no-commit", "wave"]);
    fs::write(f.repo.join("src/a.rs"), text(&mine)).expect("write");
    f.git(&["add", "src/a.rs"]);
    f.git(&["commit", "-qm", "merge wave, keeping the reviewed line"]);
    let kept = f.git(&["rev-parse", "HEAD"]);
    // The wave's receipt names the head main took from it, so main's merge of
    // it is followed to the wave's merge of the lane, the landing, whose hand
    // resolution the receipt holds.
    f.receipt("w1", &base, &dropped, &[]);
    f.commit("src/d.rs", "later\n");
    let (code, gate) = f.run("rev", &["entry", "gate", NODE, "--at", &dropped]);
    assert_eq!(code, 2, "{gate:#}");
    let (code, gate) = f.run("rev", &["entry", "gate", NODE, "--at", &kept]);
    assert_eq!(code, 2, "{gate:#}");
    let reasons: Vec<&str> = gate["data"]["failures"]
        .as_array()
        .expect("failures")
        .iter()
        .filter_map(|f| f["reason"].as_str())
        .collect();
    assert_eq!(reasons, ["requirements_open"], "{gate:#}");
    let (_, code) = f.refused("orchestrator", &["done", NODE]);
    assert_eq!(code, "entry.gate_failed");
    let done = f.ok("orchestrator", &["done", NODE, "--residual", "ship it"]);
    assert_eq!(done["residuals"], json!([format!("{NODE}#R1")]), "{done:#}");
    assert_eq!(f.state("R1"), "waived");
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

/// On the lane's own branch, before any merge, the commits after the
/// final round are the lane's: `done --at` the reviewed head is refused
/// for anyone, since main doesn't hold it, and plain `done`'s refusal
/// names the review and residual path, never `--at`.
#[test]
fn done_at_the_reviewed_head_on_the_lanes_own_branch_is_refused() {
    let f = Fixture::new("Body.\n");
    let base = f.commit("src/a.rs", "one\ntwo\n");
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit("src/a.rs", "one\ntwo, reviewed\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // After the final round, the lane rewrites the reviewed line.
    f.commit("src/a.rs", "one\ntwo, unreviewed\n");
    f.ok("wrk", &["claim", NODE]);
    let (_, code) = f.refused("wrk", &["done", NODE, "--at", &x1]);
    assert_eq!(code, "entry.head_unmerged");
    f.ok("wrk", &["release", NODE]);
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &x1]);
    assert_eq!(code, "entry.head_unmerged");
    let (code, envelope) = f.run("orchestrator", &["done", NODE]);
    assert_ne!(code, 0, "{envelope:#}");
    let error = &envelope["diagnostics"][0];
    assert_eq!(error["code"], "entry.gate_failed", "{envelope:#}");
    let hint = error["hint"].as_str().unwrap_or_default();
    assert!(
        !hint.contains("--at") && hint.contains("need a review") && !hint.contains("triage"),
        "{envelope:#}"
    );
    assert_eq!(f.read_status().0, json!("todo"));
}

/// A squash merge holds no reviewed head: `done --at` it is refused, and
/// plain `done` judges HEAD as before.
#[test]
fn done_at_a_squashed_head_is_refused_and_plain_done_judges_head() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.commit("src/a.rs", "one\ntwo\n");
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit("src/a.rs", "one\ntwo, reviewed\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--squash", "lane"]);
    f.git(&["commit", "-qm", "squashed lane"]);
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &x1]);
    assert_eq!(code, "entry.head_unmerged");
    // HEAD holds no reviewed head, so the gate at HEAD finds no round
    // and no merge is looked for: plain `done` judges HEAD and passes, a
    // later edit of the reviewed line included, as before.
    f.commit("src/a.rs", "one\ntwo, a later task\n");
    let (code, gate) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{gate:#}");
    assert!(gate["data"]["range"].is_null(), "{gate:#}");
    f.ok("orchestrator", &["done", NODE]);
}

/// A residual naming main's own merge of the reviewed lane as the
/// final-triage commit is refused: that merge's first-parent line is
/// main's commits, so main's edit to a reviewed path, kept over the
/// lane's hunk when the merge was resolved, isn't the lane's final fix.
#[test]
fn done_residual_naming_mains_merge_of_the_lane_as_the_triage_is_refused() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let text = |l: &[String]| l.join("\n") + "\n";
    let base = f.commit("src/a.rs", &text(&lines));
    f.git(&["checkout", "-qb", "lane"]);
    let mut mine = lines.clone();
    mine[1] = "line 2, reviewed".into();
    let x1 = f.commit("src/a.rs", &text(&mine));
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // Main changes the reviewed line on its own, then merges the lane
    // keeping its own side of the conflict.
    f.git(&["checkout", "-q", "main"]);
    let mut theirs = lines.clone();
    theirs[1] = "line 2, main".into();
    f.commit("src/a.rs", &text(&theirs));
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "-X", "ours", "lane"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let failures = envelope["data"]["failures"].as_array().expect("failures");
    let content = failures
        .iter()
        .find(|f| f["reason"] == "not_covered")
        .expect("not_covered");
    assert_eq!(
        content["data"]["paths"],
        json!(["src/a.rs"]),
        "{envelope:#}"
    );
    let reason = format!("final triage {}", &merge[..12]);
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--residual", &reason]);
    assert_eq!(code, "entry.gate_failed");
}

/// A lane that takes a task over merges the final round's head into its
/// own line and fixes it there, and main merges that line: judged at the
/// adopting lane's head, main's merge is the landing, so the fix and the
/// adopting lane's own commit came in with it (residue, R2), and no
/// residual accepts them, whether it names the fix or the merge that took
/// the head over: they need a round.
#[test]
fn an_adopting_lanes_fix_after_the_final_round_takes_no_residual() {
    adopted_head_fix_needs_a_round(false);
}

/// The same, when main fast-forwards to the adopting lane's head instead
/// of merging it: the fix is then on main's own line after the landing,
/// which nothing tells from a direct edit of main (`main_unattributed`),
/// so a coordinator's residual may accept it.
#[test]
fn an_adopting_lanes_fix_main_fast_forwarded_to_is_a_main_edit() {
    adopted_head_fix_needs_a_round(true);
}

fn adopted_head_fix_needs_a_round(fast_forward: bool) {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    f.commit("src/lane.rs", "lane\n");
    let x1 = f.commit("src/other.rs", "other\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    // The adopting lane's line: its own work, the final head merged in,
    // then the fix.
    f.git(&["checkout", "-q", "-b", "adopter", &base]);
    let own = f.commit("src/own.rs", "the adopting lane's own\n");
    f.git(&["merge", "-q", "--no-ff", "--no-edit", &x1]);
    let took = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lane.rs", "lane, fixed by the adopting lane\n");
    f.git(&["checkout", "-q", "main"]);
    if fast_forward {
        f.git(&["merge", "-q", "--ff-only", "adopter"]);
        assert_eq!(f.git(&["rev-parse", "HEAD"]), head);
    } else {
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "adopter"]);
    }
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE, "--at", &head]);
    assert_eq!(code, 2, "{envelope:#}");
    let failures = envelope["data"]["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 1, "{envelope:#}");
    assert_eq!(failures[0]["reason"], "not_covered", "{envelope:#}");
    // Fast-forwarded, the adopter's merge of the head is the landing and the
    // fix is on main's line after it; merged, main's merge is the landing (no
    // receipt names the adopter), so the adopter's own commit is residue too.
    let (paths, want) = if fast_forward {
        (
            json!(["src/lane.rs"]),
            vec![(head.clone(), "main_unattributed".to_string())],
        )
    } else {
        (
            json!(["src/lane.rs", "src/own.rs"]),
            vec![
                (head.clone(), "residue".to_string()),
                (own.clone(), "residue".to_string()),
            ],
        )
    };
    assert_eq!(failures[0]["data"]["paths"], paths, "{envelope:#}");
    let mut got = uncovered(&envelope);
    got.sort();
    let mut want = want;
    want.sort();
    assert_eq!(got, want, "{envelope:#}");
    assert_eq!(failures[0]["residual"], fast_forward, "{envelope:#}");
    let (_, code) = f.refused("orchestrator", &["done", NODE, "--at", &head]);
    assert_eq!(code, "entry.gate_failed");
    if fast_forward {
        return;
    }
    for named in [&took, &head] {
        let (_, code) = f.refused(
            "orchestrator",
            &[
                "done",
                NODE,
                "--at",
                &head,
                "--residual",
                &format!("final fix {}, by the adopting lane", &named[..12]),
            ],
        );
        assert_eq!(code, "entry.gate_failed");
    }
}

/// With nothing after the landing, the gate's walks, landings and tree reads
/// start no git; a later commit on main that moves the landed file is outside
/// the landings (`main_unattributed`), whatever it keeps (content protection
/// is another check's).
#[test]
fn a_reviewed_file_moved_after_the_landing_is_a_main_edit() {
    let f = Fixture::new("Body.\n");
    let lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    let text = |l: &[String]| l.join("\n") + "\n";
    let base = f.commit("crates/old/src/a.rs", &text(&lines));
    f.git(&["checkout", "-qb", "one"]);
    let mut mine = lines.clone();
    mine[1] = "line 2, reviewed".into();
    let head = f.commit("crates/old/src/a.rs", &text(&mine));
    f.open_round_for(&base, &head, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &head);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "one"]);
    let data = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(data["ok"], true, "{data:#}");
    // With no later edit, the gate's walks, path lists, merge bases and
    // tree reads start no git.
    let (code, calls) = f.run_logging_git("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{calls:#?}");
    assert!(
        calls.is_empty(),
        "the gate started git:\n{}",
        calls.join("\n")
    );
    // Moved.
    fs::create_dir_all(f.repo.join("crates/new/src")).expect("dir");
    f.git(&["mv", "crates/old/src/a.rs", "crates/new/src/a.rs"]);
    f.git(&["commit", "-qm", "move"]);
    let moved = f.git(&["rev-parse", "HEAD"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(moved, "main_unattributed".to_string())],
        "{envelope:#}"
    );
}

/// A command run in the graph checkout holds the graph writers' lock for
/// its whole dispatch. Its entry ops read under that guard instead of
/// locking the file again, which waited on the guard until the 60 s
/// timeout ("graph checkout busy") before.
#[test]
fn entry_ops_in_the_graph_checkout_never_wait_on_their_own_lock() {
    let f = Fixture::new(
        "Body.\n\n# Requirements\n\n- R1: The thing shall work.\n- R2: It shall stay working.\n",
    );
    // The orchestrator coordinates the node through its worker's lease.
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let graph = f.graph();
    let in_graph = |args: &[&str]| {
        let started = std::time::Instant::now();
        let (code, envelope) = f.run_at(&graph, "orchestrator", args, &[]);
        assert_eq!(code, 0, "mdkg {args:?} in the graph checkout: {envelope:#}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "mdkg {args:?} waited {:?}",
            started.elapsed()
        );
        envelope["data"].clone()
    };
    in_graph(&[
        "entry", "req", NODE, "R1", "--state", "waived", "--text", "accepted",
    ]);
    assert_eq!(f.state("R1"), "waived");
    let done = in_graph(&["done", NODE, "--residual", "ship it"]);
    assert_eq!(done["residuals"], json!([format!("{NODE}#R2")]), "{done:#}");
    assert_eq!(f.state("R2"), "waived");
    // Once the command ends, its guard is gone: a read from the root
    // takes the lock as before.
    let (code, envelope) = f.run("orchestrator", &["entry", "list", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
}

/// Checkout mode: `done` at the root, on main, while the graph checkout's
/// branch holds commits main lacks, would commit on main and leave the
/// two diverged (the graph checkout only fast-forwards from main). It's
/// refused as a conflict naming the graph checkout and the merge, with
/// nothing committed or recorded, whatever `$MDKG_MAIN_REF` says. Another
/// branch commits as before, and so does main once it has the graph
/// branch's commits, fast-forwarding the graph checkout after it.
#[test]
fn done_on_main_is_refused_while_the_graph_branch_has_commits_main_lacks() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.commit_graph("notes.md", "on the graph branch only\n");
    let main = f.git(&["rev-parse", "HEAD"]);
    let (code, envelope) = f.run("wrk", &["done", NODE]);
    assert_eq!(code, 5, "{envelope:#}");
    let diagnostic = &envelope["diagnostics"][0];
    assert_eq!(diagnostic["code"], "graph.unmerged", "{envelope:#}");
    let hint = diagnostic["hint"].as_str().unwrap_or_default();
    assert!(hint.contains(".worktrees/graph"), "{hint}");
    assert!(hint.contains("merge mdkg-graph into main"), "{hint}");
    assert_eq!(f.git(&["rev-parse", "HEAD"]), main, "nothing committed");
    assert!(
        f.git(&["status", "--porcelain"]).is_empty(),
        "nothing written"
    );
    // The main ref is the config's: `$MDKG_MAIN_REF` naming another
    // branch doesn't skip the check.
    let (code, envelope) = f.run_with("wrk", &["done", NODE], &[("MDKG_MAIN_REF", "lane")]);
    assert_eq!(code, 5, "{envelope:#}");
    assert_eq!(envelope["diagnostics"][0]["code"], "graph.unmerged");
    assert_eq!(f.git(&["rev-parse", "HEAD"]), main, "nothing committed");
    // Once main has the graph branch's commits, `done` on main commits,
    // and the graph checkout, which now follows main, fast-forwards to
    // that commit, so a write there can't commit from its old tip.
    f.git(&["merge", "-q", "--no-edit", "mdkg-graph"]);
    let done = f.ok("wrk", &["done", NODE]);
    assert_ne!(done["commit"], json!(main), "{done:#}");
    let head = f.git(&["rev-parse", "HEAD"]);
    let graph = f.graph();
    let graph = graph.to_str().expect("graph");
    assert_eq!(f.git(&["-C", graph, "rev-parse", "HEAD"]), head);
    assert!(f.git(&["-C", graph, "status", "--porcelain"]).is_empty());
    // A branch other than main is never refused: it settles by a merge.
    let g = Fixture::new("Body.\n");
    g.ok("wrk", &["claim", NODE]);
    g.commit_graph("notes.md", "on the graph branch only\n");
    g.git(&["switch", "-q", "-c", "lane"]);
    g.ok("wrk", &["done", NODE]);
}

/// A `done --residual` refused because someone else holds the node records no
/// residual, so the holder's work isn't waived under them: neither a person's
/// nor the holder's own coordinator's (`wrk` reports to `orchestrator`), each
/// of whom may record one.
#[test]
fn done_residual_is_atomic_with_lease_refusal() {
    let f = Fixture::new("Body.\n");
    f.blocker();
    f.ok("wrk", &["claim", NODE]);
    let (code, refused) = f.refused("human:peer", &["done", NODE, "--residual", "accepted"]);
    assert_eq!((code, refused.as_str()), (5, "coord.lease_held"));
    assert_eq!(f.state("F1"), "open", "nothing recorded");
    let (code, refused) = f.refused("orchestrator", &["done", NODE, "--residual", "accepted"]);
    assert_eq!((code, refused.as_str()), (5, "coord.lease_held"));
    assert_eq!(f.state("F1"), "open", "nothing recorded");
}

/// Condition 2's out-of-range verified findings are never waived:
/// `--residual` refuses with the gate's failure and records nothing.
#[test]
fn done_residual_never_waives_an_uncontained_verified_finding() {
    let f = Fixture::new("Body.\n");
    f.git(&["checkout", "-q", "-b", "work"]);
    f.reviewed_fix();
    f.git(&["checkout", "-q", "main"]);
    let (code, envelope) = f.run("orchestrator", &["done", NODE, "--residual", "ship it"]);
    assert_eq!(code, 5, "{envelope:#}");
    assert_eq!(envelope["diagnostics"][0]["code"], "entry.gate_failed");
    let issues = f.ok("rev", &["entry", "list", NODE, "--kind", "issue"]);
    assert_eq!(issues["entries"], json!([]), "nothing recorded");
}

/// A person may run `done --residual` outside a turn; inside one it's
/// refused, gate passing or not, and plain `done` as a person stays refused.
/// A person's `entry residual` follows the same rule (Command::Entry in the
/// human:* allowance).
#[test]
fn a_persons_residuals_run_outside_turns_only() {
    let f = Fixture::new("Body.\n");
    f.blocker();
    let (code, refused) = f.refused("human:peer", &["done", NODE]);
    assert_eq!((code, refused.as_str()), (1, "msg.human_actor"));
    let turn = [("MDKG_RUN_TURN", "t-1")];
    for args in [
        &["done", NODE, "--residual", "ship it"][..],
        &["entry", "residual", NODE, "F1", "--reason", "ship it"][..],
    ] {
        let (code, envelope) = f.run_with("human:peer", args, &turn);
        assert_ne!(code, 0, "{args:?}: {envelope:#}");
        assert_eq!(
            envelope["diagnostics"][0]["code"], "entry.not_allowed",
            "{args:?}: {envelope:#}"
        );
    }
    assert_eq!(f.state("F1"), "open", "nothing recorded in a turn");
    f.ok(
        "human:peer",
        &["entry", "residual", NODE, "F1", "--reason", "ship it"],
    );
    assert_eq!(f.state("F1"), "residual");
    // A passing gate, a person, a turn: still refused.
    let (code, envelope) = f.run_with("human:peer", &["done", NODE, "--residual", "x"], &turn);
    assert_eq!(code, 5, "{envelope:#}");
    // Outside a turn, with nothing left to accept, it records none and
    // finishes.
    let done = f.ok("human:peer", &["done", NODE, "--residual", "nothing left"]);
    assert!(done["residuals"].is_null(), "{done:#}");
    assert!(done["commit"].is_string(), "{done:#}");
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
}

/// A findings verdict with no backing finding, and a verify whose SHA undoes
/// the fix, are refusals on the ledger's state: their own codes, exit 5,
/// never a usage error.
#[test]
fn ledger_state_refusals_exit_as_conflicts() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix = f.commit("src/lib.rs", "fixed\n");
    // The fix undone: src/lib.rs is back to absent, as at fix's parent.
    f.git(&["rm", "-q", "src/lib.rs"]);
    f.git(&["commit", "-qm", "revert the fix"]);
    let reverted = f.git(&["rev-parse", "HEAD"]);
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix]);
    f.open_round_for(&base, &reverted, "m1", &["rev"]);
    let (code, refused) = f.refused("rev", &["entry", "verify", NODE, "F1", "--at", &reverted]);
    assert_eq!((code, refused.as_str()), (5, "entry.fix_absent"));
    // rev's finding came before the round opened, so it backs nothing.
    let range = format!("{base}..{reverted}");
    let (code, refused) = f.refused(
        "rev",
        &[
            "entry",
            "complete",
            NODE,
            "V1",
            "--range",
            &range,
            "--verdict",
            "findings",
        ],
    );
    assert_eq!((code, refused.as_str()), (5, "entry.verdict_unbacked"));
}

/// Only the exact lowercase `human:` is a person for ledger ops. `HUMAN:peer`
/// is refused as `msg.human_actor`, inside a turn and out of one, for
/// `done --residual` and `entry add`, and records nothing; so is a malformed
/// name after the prefix.
#[test]
fn a_mixed_case_human_name_is_never_a_person() {
    let f = Fixture::new("Body.\n");
    let head = f.git(&["rev-parse", "HEAD"]);
    for (actor, vars) in [
        ("HUMAN:peer", &[][..]),
        ("HUMAN:peer", &[("MDKG_RUN_TURN", "t-1")][..]),
        ("human:", &[][..]),
        ("human:peer ", &[][..]),
        ("human:Ana", &[][..]),
        ("human:pe\ner", &[][..]),
    ] {
        for args in [
            &["done", NODE, "--residual", "x"][..],
            &["entry", "add", NODE, "--kind", "issue", "--title", "Forged"][..],
        ] {
            let (code, envelope) = f.run_with(actor, args, vars);
            assert_eq!(code, 1, "{actor:?} {args:?} {vars:?}: {envelope:#}");
            assert_eq!(
                envelope["diagnostics"][0]["code"], "msg.human_actor",
                "{actor:?} {args:?} {vars:?}: {envelope:#}"
            );
        }
    }
    assert_eq!(f.git(&["rev-parse", "HEAD"]), head, "nothing committed");
    let issues = f.ok("rev", &["entry", "list", NODE]);
    assert_eq!(issues["entries"], json!([]), "nothing recorded");
}

/// The typed `entry list` and `entry show` output (`EntryRecord`,
/// `EntryEvent`) prints the names and values the untyped one did,
/// `Entry::to_json` and `Event::to_json` on the same store, for a sample
/// ledger with every kind and the ops that write each context key. Every
/// envelope it prints conforms to its `mdkg.entry.<sub>.v1` schema.
#[test]
fn typed_list_and_show_print_what_the_store_records_gave() {
    let f = Fixture::new("Body.\n\n# Requirements\n\n- R1: The thing shall work.\n");
    let checked = |actor: &str, args: &[&str]| -> Value {
        let (code, envelope) = f.run(actor, args);
        // A failed gate exits 2 with its data.
        let failed_gate = args[..2] == ["entry", "gate"] && envelope["data"]["ok"] == false;
        assert_eq!(
            code,
            if failed_gate { 2 } else { 0 },
            "mdkg {args:?}: {envelope:#}"
        );
        common::conforms_envelope(&envelope);
        // The producer check too: a nested key its type doesn't declare
        // fails, so a context key that fell back to the record's `other` (its
        // stored value not its type's) fails here, never passes as typed.
        let command = args[..2].join(".");
        let schema = common::schema(&command);
        let mut errors = Vec::new();
        common::api_schema::check_emitted(&schema, &schema, &envelope, "$", &mut errors);
        assert!(errors.is_empty(), "{command}: {errors:?}");
        envelope["data"].clone()
    };
    let add = |actor: &str, args: &[&str]| {
        let mut all = vec!["entry"];
        all.extend_from_slice(args);
        checked(actor, &all);
    };
    add(
        "rev",
        &[
            "add",
            NODE,
            "--kind",
            "finding",
            "--severity",
            "major",
            "--title",
            "Off by one",
            "--anchor",
            "src/lib.rs:3",
            "--requirement",
            "R1",
        ],
    );
    add(
        "rev",
        &[
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one, again",
            "--anchor",
            "src/lib.rs",
        ],
    );
    add("rev", &["duplicate", NODE, "F2", "--of", "F1"]);
    add(
        "rev",
        &[
            "ask",
            NODE,
            "--title",
            "Which schema?",
            "--asked-of",
            "wrk",
            "--text",
            "Store or mail?",
        ],
    );
    add("wrk", &["answer", NODE, "Q1", "--text", "Store."]);
    add(
        "wrk",
        &[
            "add",
            NODE,
            "--kind",
            "issue",
            "--title",
            "Flaky test",
            "--blocking",
        ],
    );
    add(
        "rev",
        &[
            "add",
            NODE,
            "--kind",
            "decision",
            "--title",
            "Keep mail at 3",
            "--ref",
            "Q1",
        ],
    );
    add(
        "rev",
        &[
            "propose",
            NODE,
            "--title",
            "Mail at 4",
            "--slot",
            "mail",
            "--supersedes",
            "D1",
        ],
    );
    add("rev", &["decide", NODE, "D2"]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix = f.commit("src/lib.rs", "fixed\n");
    add("wrk", &["fix", NODE, "F1", "--sha", &fix]);
    let head = f.commit("src/other.rs", "later\n");
    f.open_round(&base, &head, "m1");
    add("rev", &["verify", NODE, "F1", "--at", &head]);
    let range = format!("{base}..{head}");
    add(
        "rev",
        &[
            "complete",
            NODE,
            "V1",
            "--range",
            &range,
            "--verdict",
            "clean",
        ],
    );
    add("rev", &["req", NODE, "R1", "--state", "met", "--at", &head]);
    // `update`: one line applied, one refused with its code.
    let ops = f.dir.join("ops.jsonl");
    fs::write(
        &ops,
        "{\"op\": \"add\", \"kind\": \"issue\", \"title\": \"Docs\"}\n{\"op\": \"nope\"}\n",
    )
    .expect("ops");
    let updated = checked(
        "wrk",
        &[
            "entry",
            "update",
            NODE,
            "--op-file",
            ops.to_str().expect("ops"),
        ],
    );
    assert_eq!(updated["results"][1]["ok"], false, "{updated:#}");
    checked("rev", &["entry", "gate", NODE]);

    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    let before = store
        .entries(&node.uuid, &Default::default())
        .expect("entries");
    let listed = checked("rev", &["entry", "list", NODE]);
    let expected: Vec<Value> = before.iter().map(|e| e.to_json()).collect();
    assert_eq!(listed["entries"], json!(expected), "{listed:#}");
    let kinds: std::collections::BTreeSet<&str> = before.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds.len(), 6, "every kind: {kinds:?}");
    let mut keys = std::collections::BTreeSet::new();
    for e in &before {
        keys.extend(e.data.keys().cloned());
        let shown = checked("rev", &["entry", "show", NODE, &e.id]);
        assert_eq!(shown["entry"], e.to_json(), "{}", e.id);
        let history: Vec<Value> = store
            .entry_history(&node.uuid, &e.id)
            .expect("history")
            .iter()
            .map(|h| h.to_json())
            .collect();
        assert!(!history.is_empty(), "{}", e.id);
        assert_eq!(shown["history"], json!(history), "{}", e.id);
    }
    // The sample reaches the context keys the record types.
    for key in [
        "opened",
        "anchor",
        "requirement",
        "asked_of",
        "refs",
        "range",
        "reviewers",
        "completed",
        "request",
        "anchored",
        "answer",
        "answered_by",
        "fix",
        "fix_commits",
        "fixers",
        "verified",
        "duplicate_of",
        "supersedes",
        "superseded_by",
        "graph_folder",
    ] {
        assert!(keys.contains(key), "no entry holds {key}: {keys:?}");
    }
}

#[test]
fn msg_thread_json_includes_bound_nodes_in_order() {
    let f = Fixture::new("# Overview\n\nTest.\n");
    f.add_other_node();
    f.ok(
        "orchestrator",
        &[
            "msg",
            "send",
            "--to",
            "rev",
            "--kind",
            "note",
            "--id",
            "bound",
            "--text",
            "Review both tasks",
            "--node",
            OTHER,
            "--node",
            NODE,
            "--node",
            OTHER,
        ],
    );
    f.ok(
        "rev",
        &[
            "msg",
            "send",
            "--to",
            "orchestrator",
            "--kind",
            "note",
            "--id",
            "unbound",
            "--reply-to",
            "bound",
            "--text",
            "Seen",
        ],
    );

    let data = f.ok("rev", &["msg", "thread", "bound", "--no-mark"]);
    let [bound, unbound] = data["messages"].as_array().expect("messages").as_slice() else {
        panic!("expected two messages: {data}");
    };
    assert_eq!(bound["messageId"], "bound");
    assert_eq!(bound["nodes"], json!([OTHER, NODE]));
    assert_eq!(unbound["messageId"], "unbound");
    assert!(unbound.get("nodes").is_none(), "{unbound}");
}

#[test]
fn digest_import_binds_nodes_and_all_review_references() {
    let f = Fixture::new("# Overview\n\nTest.\n");
    for id in ["request-one", "request-two"] {
        f.ok(
            "orchestrator",
            &[
                "msg", "send", "--to", "rev", "--kind", "note", "--node", NODE, "--id", id,
                "--text", "review",
            ],
        );
    }
    let file = f.dir.join("reply.txt");
    fs::write(&file, "finished").unwrap();
    let reply = f.ok(
        "launcher",
        &[
            "msg",
            "import",
            "--from",
            "rev",
            "--to",
            "orchestrator",
            "--kind",
            "findings",
            "--node",
            NODE,
            "--reply-to",
            "request-one",
            "--reply-to",
            "request-two",
            file.to_str().unwrap(),
        ],
    );
    let id = reply["message"]["messageId"].as_str().unwrap();
    assert_eq!(
        reply["message"]["referenceIds"],
        json!(["request-one", "request-two"])
    );
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).unwrap();
    assert_eq!(store.message_flow(id).unwrap().nodes[0].id, NODE);
}

#[test]
fn digest_import_retains_cross_branch_node_and_starts_its_own_conversation() {
    let f = Fixture::new("# Overview\n\nTest.\n");
    let sent = f.ok(
        "another-reviewer",
        &[
            "msg",
            "send",
            "--to",
            "rev",
            "--kind",
            "note",
            "--node",
            NODE,
            "--id",
            "other-request",
            "--text",
            "review",
        ],
    );
    let old_context = sent["message"]["contextId"].as_str().unwrap().to_owned();
    fs::remove_file(f.repo.join(NODE_PATH)).unwrap();
    let file = f.dir.join("reply.txt");
    fs::write(&file, "finished").unwrap();
    let args = [
        "msg",
        "import",
        "--from",
        "rev",
        "--to",
        "orchestrator",
        "--kind",
        "findings",
        "--node-id",
        NODE,
        "--standalone",
        "--reply-to",
        "other-request",
        file.to_str().unwrap(),
    ];
    let reply = f.ok("launcher", &args);
    let id = reply["message"]["messageId"].as_str().unwrap();
    assert_ne!(reply["message"]["contextId"], old_context);
    assert_eq!(reply["message"]["contextId"], id);
    assert_eq!(reply["message"]["referenceIds"], json!(["other-request"]));
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).unwrap();
    assert_eq!(store.message_flow(id).unwrap().nodes[0].id, NODE);
    assert_eq!(f.ok("launcher", &args)["duplicate"], true);
}

#[test]
fn digest_mail_transport_marks_only_delivered_bodies() {
    let f = Fixture::new("# Overview\n\nTest.\n");
    f.ok(
        "orchestrator",
        &[
            "msg", "send", "--to", "rev", "--kind", "note", "--node", NODE, "--id", "first",
            "--text", "one",
        ],
    );
    f.ok(
        "orchestrator",
        &[
            "msg", "send", "--to", "rev", "--kind", "note", "--id", "second", "--text", "two",
        ],
    );
    let inbox = f.ok("rev", &["msg", "inbox", "--no-mark"]);
    let messages = inbox["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["nodes"], json!([NODE]));
    let (_, code) = f.refused("rev", &["msg", "ack", "first"]);
    assert_eq!(code, "msg.not_shown");
    let mark = format!(
        "{}/{}/{}",
        messages[0]["seq"].as_u64().unwrap(),
        messages[0]["digest"].as_str().unwrap(),
        messages[0]["messageId"].as_str().unwrap()
    );
    f.ok("rev", &["msg", "inbox", "--mark-shown", &mark]);
    f.ok("rev", &["msg", "ack", "first"]);
    let (_, code) = f.refused("rev", &["msg", "ack", "second"]);
    assert_eq!(code, "msg.not_shown");
}

#[test]
fn round_terms() {
    let f = Fixture::new("# Requirements\n\n- R1: Save it.\n- R2: Read it.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let (code, out) = f.request(&format!("{base}..{head}"), &["--id", "review-request"]);
    assert_eq!(code, 0, "{out}");
    let message = f.imported_verdict("rev", "review-request", &head);
    let original = fs::read_to_string(f.repo.join(NODE_PATH)).expect("task");
    let verdict = json!({"op": "review.verdict", "req": "R1", "state": "met", "at": head});
    let req = json!({"op": "req", "req": "R1", "state": "met", "at": head});
    let receipt = json!({"op": "review.receipt", "round": "V1", "reviewer": "rev",
        "message": message, "at": head, "req": "R1", "state": "met"});
    let ops = [("rev", verdict), ("rev", req), ("orchestrator", receipt)];
    for terms in ["Save it.\n- R1: Drop it", "Encrypt it"] {
        f.commit_graph(NODE_PATH, &original.replace("Save it", terms));
        for (actor, op) in &ops {
            let result = f.receipt_op(actor, op.clone(), &[]);
            assert_eq!(result["code"], "entry.bad_transition", "{result}");
        }
    }
    let other = json!({"op": "review.verdict", "req": "R2", "state": "met", "at": head});
    assert_eq!(f.receipt_op("rev", other, &[])["ok"], true);
    let (code, gate) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{gate}");
    let failures = gate["data"]["failures"].as_array().expect("failures");
    let open = failures.iter().find(|f| f["reason"] == "requirements_open");
    assert_eq!(open.expect("unreviewed edit")["items"], json!(["R1"]));
}

#[test]
fn split_checkout_views() {
    let f = Fixture::new("# Requirements\n\n- R1: Original.\n");
    let file = fs::read_to_string(f.repo.join(NODE_PATH)).expect("task");
    f.ok("rev", &["entry", "req", NODE, "R1", "--state", "met"]);
    f.commit_graph(NODE_PATH, &file.replace("Original", "Revised"));
    // This body has requirements but belongs only to the graph checkout.
    let other = file.replace(NODE, OTHER).replace("Ledger fixture", "Other");
    f.commit_graph(".mdkg/work/task-other.md", &other);
    let views = |expected: &str| {
        let list = f.ok("rev", &["entry", "list", NODE, "--state", expected]);
        assert_eq!(list["entries"][0]["id"], "R1", "{list}");
        let all = f.ok("rev", &["entry", "list", "--all", "--kind", "req"]);
        let nodes = all["nodes"].as_array().expect("nodes");
        assert_eq!(nodes.len(), 1, "{all}");
        assert_eq!(nodes[0]["node"], NODE);
        assert_eq!(nodes[0]["entries"][0]["state"], expected);
        let show = f.ok("rev", &["entry", "show", NODE, "R1"]);
        assert_eq!(show["entry"]["state"], expected, "{show}");
        let req = f.ok("rev", &["req", "list", NODE]);
        let pack = f.ok("rev", &["pack", NODE]);
        for row in [
            &req["requirements"][0],
            &pack["requirements"][0]["requirements"][0],
        ] {
            assert_eq!(row["statement"], "Revised.", "{row}");
            assert_eq!(row["state"], expected, "{row}");
        }
    };
    views("unverified");
    assert_eq!(f.run("rev", &["entry", "gate", NODE]).0, 2);
    let (code, out) = f.run(
        "rev",
        &[
            "entry",
            "req",
            NODE,
            "R1",
            "--state",
            "met",
            "--text",
            "reviewed again",
        ],
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        diagnostic_codes(&out)
            .iter()
            .any(|c| c == "node.graph_copy")
    );
    views("met");
    assert_eq!(f.ok("rev", &["entry", "gate", NODE])["ok"], true);
}

#[test]
fn split_checkout_attestation() {
    let f = Fixture::new("# Requirements\n\n- R1: Original.\n");
    let file = fs::read_to_string(f.repo.join(NODE_PATH)).expect("task");
    f.commit_graph(NODE_PATH, &file.replace("Original", "Revised"));
    let base = f.commit("src/a.rs", "first\n");
    f.git(&["checkout", "-q", "-b", "agent/w"]);
    let head = f.commit("src/a.rs", "reviewed\n");
    f.open_round_for(&base, &head, "m1", &["rev"]);
    let op = json!({"op": "review.verdict", "req": "R1", "state": "unmet", "at": head});
    let verdict = f.receipt_op("rev", op, &[]);
    assert_eq!(verdict["ok"], true, "{verdict}");
    complete_clean(&f, "V1", &base, &head);
    let fix = f.commit("src/a.rs", "fixed\n");
    f.ok(
        "wrk",
        &[
            "entry",
            "attest",
            NODE,
            "R1",
            "--at",
            &fix,
            "--commits",
            &fix,
        ],
    );
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "agent/w"]);
    assert_eq!(f.ok("rev", &["entry", "gate", NODE])["ok"], true);
    assert!(landing_uncovered(&f.landing()).is_empty());

    // Only the authority changes again. Neither judge may use the old fix.
    f.commit_graph(NODE_PATH, &file.replace("Original", "Third"));
    assert!(landing_uncovered(&f.landing()).iter().any(|u| u.0 == fix));
    let (code, gate) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{gate}");
    assert_eq!(gate["data"]["failures"][0]["reason"], "not_covered");
}

#[test]
fn split_checkout_receipt() {
    let f = Fixture::new("# Requirements\n\n- R1: Original.\n");
    f.ok("wrk", &["claim", NODE]);
    let file = fs::read_to_string(f.repo.join(NODE_PATH)).expect("task");
    let current = file.replace("Original", "Revised");
    f.commit_graph(NODE_PATH, &current);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let (code, out) = f.request(&format!("{base}..{head}"), &["--id", "review-request"]);
    assert_eq!(code, 0, "{out}");
    let message = f.imported_verdict("rev", "review-request", &head);
    let op = json!({"op": "review.receipt", "round": "V1", "reviewer": "rev",
        "message": message, "at": head, "req": "R1", "state": "met"});
    let result = f.receipt_op("orchestrator", op.clone(), &[]);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(f.ok("rev", &["entry", "gate", NODE])["ok"], true);
    fs::write(f.repo.join(NODE_PATH), current).expect("sync task");
    let retry = f.receipt_op("orchestrator", op, &[]);
    assert_eq!(retry["ok"], true, "{retry}");
    assert_eq!(retry["changed"], json!([]));
}

impl Fixture {
    fn receipt_op(&self, actor: &str, op: Value, vars: &[(&str, &str)]) -> Value {
        let file = self.dir.join("receipt.jsonl");
        fs::write(&file, op.to_string()).expect("receipt op fixture");
        let (_, envelope) = self.run_with(
            actor,
            &[
                "entry",
                "update",
                NODE,
                "--op-file",
                file.to_str().expect("receipt path"),
            ],
            vars,
        );
        envelope["data"]["results"][0].clone()
    }

    /// One `tools/call` to `mdkg mcp` started as `actor`, without a
    /// handshake: the envelope in the result's last text item.
    fn mcp_call(&self, actor: &str, tool: &str, arguments: Value, vars: &[(&str, &str)]) -> Value {
        use std::io::{Read, Write};
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        let mut child = self
            .env(&mut c)
            .envs(vars.iter().copied())
            .args([
                "--root",
                self.repo.to_str().expect("root"),
                "--as",
                actor,
                "mcp",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("mdkg mcp");
        let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":tool,"arguments":arguments}});
        let mut stdin = child.stdin.take().expect("stdin");
        writeln!(stdin, "{call}").expect("write call");
        drop(stdin);
        let mut out = String::new();
        child
            .stdout
            .take()
            .expect("stdout")
            .read_to_string(&mut out)
            .expect("read reply");
        child.wait().expect("mcp exits");
        let reply: Value = serde_json::from_str(out.lines().next().expect("a reply"))
            .unwrap_or_else(|e| panic!("not one JSON reply ({e}): {out}"));
        let text = reply["result"]["content"]
            .as_array()
            .and_then(|c| c.last())
            .and_then(|c| c["text"].as_str())
            .unwrap_or_else(|| panic!("no text result: {reply}"));
        serde_json::from_str(text).expect("an envelope")
    }

    fn imported_verdict(&self, reviewer: &str, request: &str, sha: &str) -> String {
        self.imported_reply(
            reviewer,
            request,
            &format!("Reviewed {sha}: R1 met; R2 unmet.\n"),
        )
    }

    /// `text` imported as `reviewer`'s findings reply to `request` and
    /// attested as the installed runner's private callback does.
    fn imported_reply(&self, reviewer: &str, request: &str, text: &str) -> String {
        self.imported_reply_to(reviewer, &[request], text)
    }

    /// [`Fixture::imported_reply`] answering each of `requests`, as a
    /// digest turn's one reply does.
    fn imported_reply_to(&self, reviewer: &str, requests: &[&str], text: &str) -> String {
        self.imported_reply_answering(reviewer, requests, requests, text)
    }

    /// [`Fixture::imported_reply_to`] replying to `reply_to`, attested
    /// for the turn's review `requests`.
    fn imported_reply_answering(
        &self,
        reviewer: &str,
        reply_to: &[&str],
        requests: &[&str],
        text: &str,
    ) -> String {
        let launcher = "launcher";
        let id = self.imported_text_to(launcher, reviewer, reply_to, text);
        let (_, digest, _) =
            mdkg_coord_sqlite::mail::body_digest(&json!([{"kind":"text", "text":text}]))
                .expect("captured final digest");
        // Models the installed runner's private callback, not a CLI grant.
        let mut store =
            mdkg_coord_sqlite::Store::open_for_repo(&self.repo, STORE_TTL_MS).expect("store");
        store
            .entry_attest_review_import(
                &mdkg_coord_sqlite::entries::ReviewImportEvidence {
                    reviewer,
                    launcher,
                    turn: "fixture-reviewer-turn",
                    message: &id,
                    digest: &digest,
                    requests: &requests.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
                    now_ms: mdkg_format::time::now_ms(),
                },
                &git_env(&self.repo),
            )
            .expect("trusted reviewer import");
        id
    }

    fn imported_verdict_by(
        &self,
        writer: &str,
        reviewer: &str,
        request: &str,
        sha: &str,
    ) -> String {
        self.imported_text_by(
            writer,
            reviewer,
            request,
            &format!("Reviewed {sha}: R1 met; R2 unmet.\n"),
        )
    }

    fn imported_text_by(&self, writer: &str, reviewer: &str, request: &str, text: &str) -> String {
        self.imported_text_to(writer, reviewer, &[request], text)
    }

    fn imported_text_to(
        &self,
        writer: &str,
        reviewer: &str,
        requests: &[&str],
        text: &str,
    ) -> String {
        let file = self.dir.join("review.txt");
        fs::write(&file, text).expect("review fixture");
        let mut args = vec![
            "msg",
            "import",
            "--from",
            reviewer,
            "--kind",
            "findings",
            "--to",
            "orchestrator",
        ];
        for request in requests {
            args.extend(["--reply-to", request]);
        }
        args.push(file.to_str().expect("review path"));
        let sent = self.ok(writer, &args);
        sent["message"]["messageId"]
            .as_str()
            .expect("imported message id")
            .into()
    }
}

#[test]
fn review_receipt_refuses_a_worker_forging_an_assigned_reviewers_import() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    assert_eq!(
        f.request(&format!("{base}..{head}"), &["--id", "review-request"])
            .0,
        0
    );
    let message = f.imported_verdict_by("wrk", "rev", "review-request", &head);
    let mut store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).unwrap();
    assert!(
        store
            .entry_attest_review_import(
                &mdkg_coord_sqlite::entries::ReviewImportEvidence {
                    reviewer: "rev",
                    launcher: "launcher",
                    turn: "wrong-output-turn",
                    message: &message,
                    digest: "wrong-captured-output-digest",
                    requests: &["review-request".into()],
                    now_ms: mdkg_format::time::now_ms(),
                },
                &git_env(&f.repo)
            )
            .is_err()
    );
    drop(store);
    let result = f.receipt_op(
        "orchestrator",
        json!({"op":"review.receipt", "round":"V1",
        "reviewer":"rev", "message":message, "at":head, "req":"R1", "state":"met"}),
        &[],
    );
    assert_eq!(result["ok"], false, "{result}");
    assert!(f.run("rev", &["entry", "show", NODE, "R1"]).0 != 0);
    let legacy = f.imported_verdict_by(
        "launcher",
        "rev",
        "review-request",
        &format!("{head} (plain import)"),
    );
    let result = f.receipt_op(
        "orchestrator",
        json!({"op":"review.receipt", "round":"V1",
        "reviewer":"rev", "message":legacy, "at":head, "req":"R1", "state":"met"}),
        &[],
    );
    assert_eq!(result["ok"], false, "legacy actor-name backfill: {result}");
    let result = f.receipt_op(
        "wrk",
        json!({"op":"review.import", "round":"V1",
        "reviewer":"rev", "message":message, "turn":"forged-turn"}),
        &[],
    );
    assert_eq!(
        result["ok"], false,
        "private op must not be callable: {result}"
    );
}

#[test]
fn review_receipt_relays_the_assigned_verdict_without_impersonation_or_waiver() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n- R2: Recovers.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let (code, out) = f.request(&format!("{base}..{head}"), &["--id", "review-request"]);
    assert_eq!(code, 0, "{out}");
    let message = f.imported_verdict("rev", "review-request", &head);
    let op = json!({"op":"review.receipt", "round":"V1", "reviewer":"rev",
        "message":message,"at":head,"req":"R1","state":"met"});
    // The recorder is a coordinator on this node; the existing verify rule
    // still refuses that coordinator's ordinary met operation.
    assert_eq!(
        f.refused(
            "orchestrator",
            &["entry", "req", NODE, "R1", "--state", "met", "--at", &head]
        )
        .1,
        "entry.not_allowed"
    );
    let result = f.receipt_op("orchestrator", op.clone(), &[]);
    assert_eq!(result["ok"], true, "{result}");
    let entry = f.ok("rev", &["entry", "show", NODE, "R1"]);
    assert_eq!(entry["entry"]["state"], "met");
    assert_eq!(entry["entry"]["verified"]["by"], "rev");
    assert_eq!(entry["entry"]["verified"]["sha"], head);
    let receipt = &entry["entry"]["review_receipt"];
    assert_eq!(receipt["reviewer"], "rev");
    assert_eq!(receipt["recorded_by"], "orchestrator");
    assert_eq!(receipt["message"], message);
    assert_eq!(receipt["sha"], head);
    assert_eq!(receipt["turn"], "fixture-reviewer-turn");
    assert!(receipt["digest"].as_str().unwrap().starts_with("sha256:"));
    let last = entry["history"].as_array().unwrap().last().unwrap();
    assert_eq!(last["by"], "orchestrator");
    assert_eq!(last["message"], message);
    assert_eq!(last["op"], "review.receipt");
    // Retrying the same receipt is a no-op and never creates a waiver.
    let retry = f.receipt_op("orchestrator", op.clone(), &[]);
    assert_eq!(retry["ok"], true, "{retry}");
    assert_eq!(retry["changed"], json!([]));
    let mut unmet = op;
    unmet["req"] = json!("R2");
    unmet["state"] = json!("unmet");
    assert_eq!(f.receipt_op("orchestrator", unmet, &[])["ok"], true);
    let entry = f.ok("rev", &["entry", "show", NODE, "R2"]);
    assert_eq!(entry["entry"]["state"], "unmet");
    assert_eq!(entry["entry"]["review_receipt"]["reviewer"], "rev");
    assert!(entry["entry"].get("verified").is_none());
    f.ok(
        "rev",
        &[
            "entry", "req", NODE, "R1", "--state", "unmet", "--at", &head,
        ],
    );
    let entry = f.ok("rev", &["entry", "show", NODE, "R1"]);
    assert!(entry["entry"].get("review_receipt").is_none());
}

/// A reviewer records its own requirement verdict (`review.verdict`) only
/// while an open round on the node names it and reviewed exactly `at`:
/// no round, another head, another reviewer, a worker, a coordinator or a
/// closed round is refused, and nothing is relayed or waived.
#[test]
fn review_verdict_records_an_assigned_reviewers_own_verdict_only() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n- R2: Recovers.\n");
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let op = json!({"op":"review.verdict","req":"R1","state":"met","at":head,
        "text":"Works at the reviewed head."});
    // No round yet: a request without `--node` and `--range` opens none.
    let result = f.receipt_op("rev", op.clone(), &[]);
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(
        f.request(&format!("{base}..{head}"), &["--id", "rr-v"]).0,
        0
    );
    for actor in ["rev2", "wrk", "orchestrator", "human:operator"] {
        let result = f.receipt_op(actor, op.clone(), &[]);
        assert_eq!(result["ok"], false, "{actor}: {result}");
    }
    for (field, value) in [("at", base.as_str()), ("state", "waived"), ("req", "F1")] {
        let mut bad = op.clone();
        bad[field] = json!(value);
        let result = f.receipt_op("rev", bad, &[]);
        assert_eq!(result["ok"], false, "{field}: {result}");
    }
    assert!(f.run("rev", &["entry", "show", NODE, "R1"]).0 != 0);
    // The assigned reviewer, inside its turn, in its own name.
    let result = f.receipt_op("rev", op.clone(), &[("MDKG_RUN_TURN", "fixture-turn")]);
    assert_eq!(result["ok"], true, "{result}");
    let entry = f.ok("rev", &["entry", "show", NODE, "R1"]);
    assert_eq!(entry["entry"]["state"], "met");
    assert_eq!(entry["entry"]["verified"]["by"], "rev");
    assert_eq!(entry["entry"]["verified"]["sha"], head);
    assert!(entry["entry"].get("review_receipt").is_none());
    let last = entry["history"].as_array().unwrap().last().unwrap();
    assert_eq!(last["by"], "rev");
    assert_eq!(last["op"], "req");
    // A retry is a no-op, not a refused transition.
    let retry = f.receipt_op("rev", op.clone(), &[]);
    assert_eq!(retry["ok"], true, "{retry}");
    assert_eq!(retry["changed"], json!([]));
    let mut unmet = op.clone();
    unmet["req"] = json!("R2");
    unmet["state"] = json!("unmet");
    assert_eq!(f.receipt_op("rev", unmet, &[])["ok"], true);
    assert_eq!(f.state("R2"), "unmet");
    // A closed round assigns nothing more.
    let range = format!("{base}..{head}");
    f.ok(
        "rev",
        &[
            "entry",
            "complete",
            NODE,
            "V1",
            "--range",
            &range,
            "--verdict",
            "clean",
        ],
    );
    let mut late = op;
    late["req"] = json!("R2");
    late["state"] = json!("met");
    let result = f.receipt_op("rev", late, &[]);
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(f.state("R2"), "unmet");
}

/// The ops the reviewer-only `review_finding` and `review_complete` MCP
/// tools build: a finding in the reviewer's own name, and one
/// `review.complete`, accepted from inside the reviewer's turn only for an
/// open round that names it, at the round's exact range. Another reviewer,
/// a worker, a coordinator, another range, or a `findings` verdict before
/// the reviewer opened a finding is refused and leaves the round open.
#[test]
fn review_complete_closes_only_the_reviewers_own_round_at_its_range() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let range = format!("{base}..{head}");
    let op = json!({"op":"review.complete","round":"V1","range":range,"verdict":"clean"});
    let turn = [("MDKG_RUN_TURN", "fixture-turn")];
    // No round yet.
    assert_eq!(f.receipt_op("rev", op.clone(), &turn)["ok"], false);
    assert_eq!(f.request(&range, &["--id", "rr-c"]).0, 0);
    for actor in ["rev2", "wrk", "orchestrator"] {
        let result = f.receipt_op(actor, op.clone(), &turn);
        assert_eq!(result["ok"], false, "{actor}: {result}");
    }
    let mut other = op.clone();
    other["range"] = json!(format!("{base}..{base}"));
    assert_eq!(f.receipt_op("rev", other, &turn)["ok"], false);
    let mut findings = op.clone();
    findings["verdict"] = json!("findings");
    let result = f.receipt_op("rev", findings.clone(), &turn);
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(f.rounds()[0]["state"], "requested", "{:?}", f.rounds());
    // `review_finding`'s op: the named reviewer opens a finding in its own
    // name, inside its turn, which backs its `findings` verdict.
    let finding = json!({"op":"add","kind":"finding","severity":"major",
        "title":"Retry never stops","anchor":"src/lib.rs:1"});
    let added = f.receipt_op("rev", finding, &turn);
    assert_eq!(added["ok"], true, "{added}");
    let opened = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(opened["entry"]["kind"], "finding", "{opened}");
    assert_eq!(opened["history"][0]["by"], "rev", "{opened}");
    let result = f.receipt_op("rev", findings, &turn);
    assert_eq!(result["ok"], true, "{result}");
    let round = f.ok("rev", &["entry", "show", NODE, "V1"]);
    assert_eq!(round["entry"]["state"], "closed", "{round}");
    assert_eq!(round["entry"]["completed"][0]["reviewer"], "rev", "{round}");
    assert_eq!(
        round["entry"]["completed"][0]["verdict"], "findings",
        "{round}"
    );
    let last = round["history"].as_array().unwrap().last().unwrap();
    assert_eq!(last["by"], "rev");
    assert_eq!(last["sha"], head);
    // A closed round can't be completed again.
    assert_eq!(f.receipt_op("rev", op, &turn)["ok"], false);
}

/// A reviewer's `verify` and `review.complete` are refused with a typed
/// error naming both heads when its checkout's HEAD isn't the head they
/// name (behind it or ahead of it), and recorded from a checkout at it.
#[test]
fn verify_and_review_complete_from_a_checkout_at_another_head_are_refused() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix = f.commit("src/lib.rs", "fixed\n");
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix]);
    let head = f.commit("src/other.rs", "later\n");
    f.open_round_for(&base, &head, "m1", &["rev"]);
    let verify = ["entry", "verify", NODE, "F1", "--at", &head];
    let complete = json!({"op":"review.complete","round":"V1",
        "range":format!("{base}..{head}"),"verdict":"clean"});
    let turn = [("MDKG_RUN_TURN", "fixture-turn")];
    // A stale checkout, behind the head.
    f.git(&["checkout", "--quiet", "--detach", &fix]);
    let (code, envelope) = f.run("rev", &verify);
    assert_ne!(code, 0, "{envelope}");
    let said = envelope.to_string();
    assert!(said.contains("entry.head_mismatch"), "{said}");
    assert!(said.contains(&head) && said.contains(&fix), "{said}");
    let result = f.receipt_op("rev", complete.clone(), &turn);
    assert_eq!(result["code"], "entry.head_mismatch", "{result}");
    assert_eq!(f.state("F1"), "fixed");
    assert_eq!(f.state("V1"), "requested");
    // One ahead of it is refused too.
    f.git(&["checkout", "--quiet", "--detach", &head]);
    let ahead = f.commit("src/other.rs", "after the review\n");
    let (code, envelope) = f.run("rev", &verify);
    assert_ne!(code, 0, "{envelope}");
    assert!(envelope.to_string().contains(&ahead), "{envelope}");
    let result = f.receipt_op("rev", complete.clone(), &turn);
    assert_eq!(result["code"], "entry.head_mismatch", "{result}");
    // At the head, both are recorded at it.
    f.git(&["checkout", "--quiet", "--detach", &head]);
    f.ok("rev", &verify);
    assert_eq!(f.state("F1"), "verified");
    let result = f.receipt_op("rev", complete, &turn);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(f.state("V1"), "closed");
}

/// A node created on the graph after the candidate's base is in no tree the
/// candidate has, yet its reviewer verifies, gives its verdict and completes
/// the round from a checkout at the candidate's head: those ops resolve the
/// node on the graph authority, and the head check stays exact, so a checkout
/// at another head is still refused naming both.
#[test]
fn a_round_closes_from_the_candidate_checkout_on_a_node_newer_than_its_base() {
    const NEWER: &str = "task-01920a55-1403-7000-8000-0000000000aa";
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.commit_graph(
        ".mdkg/work/task-newer.md",
        &format!(
            "---\nid: {NEWER}\ntype: task\ntitle: Newer than the base\nstatus: todo\n\
             created: 2026-11-23T00:00:00.000Z\nupdated: 2026-11-23T00:00:00.000Z\n---\n\
             # Requirements\n\n- R1: Works.\n"
        ),
    );
    let graph = f.graph();
    let at_graph = |actor: &str, args: &[&str]| {
        let (code, envelope) = f.run_at(&graph, actor, args, &[]);
        assert_eq!(code, 0, "mdkg {args:?} in the graph checkout: {envelope:#}");
        envelope["data"].clone()
    };
    let state =
        |entry: &str| at_graph("rev", &["entry", "show", NEWER, entry])["entry"]["state"].clone();
    at_graph(
        "rev",
        &[
            "entry",
            "add",
            NEWER,
            "--kind",
            "finding",
            "--title",
            "Off by one",
        ],
    );
    // The candidate, on main, whose tree never has the node.
    let fix = f.commit("src/lib.rs", "fixed\n");
    at_graph("wrk", &["entry", "fix", NEWER, "F1", "--sha", &fix]);
    let head = f.commit("src/other.rs", "later\n");
    assert!(!f.repo.join(".mdkg/work/task-newer.md").exists());
    let mut store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    store
        .entry_open_round(
            &mdkg_coord_sqlite::ledger::NodeLink::of(NEWER).expect("node"),
            "review",
            (&base, &head),
            &["rev".to_string()],
            "orchestrator",
            "m-newer",
            1,
            mdkg_coord_sqlite::entries::rounds::RoundKind::Code,
            &f.round_env(NEWER),
        )
        .expect("round");
    drop(store);
    let range = format!("{base}..{head}");
    let verify = ["entry", "verify", NEWER, "F1", "--at", &head];
    // The reviewer's `req_verdict`, as an op file.
    let file = f.dir.join("newer-verdict.jsonl");
    let op = json!({"op":"review.verdict","req":"R1","state":"met","at":head,
        "text":"Works at the reviewed head."});
    fs::write(&file, op.to_string()).expect("verdict op");
    let verdict = [
        "entry",
        "update",
        NEWER,
        "--op-file",
        file.to_str().expect("path"),
    ];
    let complete = [
        "entry",
        "complete",
        NEWER,
        "V1",
        "--range",
        &range,
        "--verdict",
        "clean",
    ];
    // A checkout at another head is refused as exactly as before: the
    // head, never the node, is what's wrong there.
    f.git(&["checkout", "--quiet", "--detach", &base]);
    for args in [&verify[..], &complete[..]] {
        let (code, envelope) = f.run("rev", args);
        assert_ne!(code, 0, "{envelope}");
        let said = envelope.to_string();
        assert!(said.contains("entry.head_mismatch"), "{said}");
        assert!(said.contains(&head) && said.contains(&base), "{said}");
    }
    // So is the graph checkout, which has the node but not the head.
    let (code, envelope) = f.run_at(&graph, "rev", &complete, &[]);
    assert_ne!(code, 0, "{envelope}");
    assert!(
        envelope.to_string().contains("entry.head_mismatch"),
        "{envelope}"
    );
    assert_eq!(state("V1"), "requested");
    // From the candidate's checkout, at its head, all three are recorded.
    f.git(&["checkout", "--quiet", "--detach", &head]);
    f.ok("rev", &verify);
    let (code, envelope) = f.run("rev", &verdict);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["results"][0]["ok"], true, "{envelope:#}");
    f.ok("rev", &complete);
    assert_eq!(state("F1"), "verified");
    assert_eq!(state("R1"), "met");
    assert_eq!(state("V1"), "closed");
    let round = at_graph("rev", &["entry", "show", NEWER, "V1"]);
    assert_eq!(round["entry"]["completed"][0]["reviewer"], "rev", "{round}");
    let last = round["history"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["sha"], head, "{round}");
}

impl Fixture {
    /// Opens review round V1 on `node` over `base..head` for rev alone.
    fn open_round_on(&self, node: &str, base: &str, head: &str, id: &str) {
        let mut store =
            mdkg_coord_sqlite::Store::open_for_repo(&self.repo, STORE_TTL_MS).expect("store");
        store
            .entry_open_round(
                &mdkg_coord_sqlite::ledger::NodeLink::of(node).expect("node"),
                "review",
                (base, head),
                &["rev".to_string()],
                "orchestrator",
                id,
                1,
                mdkg_coord_sqlite::entries::rounds::RoundKind::Code,
                &self.round_env(node),
            )
            .expect("round");
    }

    /// `entry update <node>` with `ops` as an op file, as `actor`.
    fn update_ops(&self, actor: &str, node: &str, ops: &[Value]) -> (i32, Value) {
        let file = self
            .dir
            .join(format!("ops-{}.jsonl", mdkg_format::Uuid7::now()));
        let lines: Vec<String> = ops.iter().map(Value::to_string).collect();
        fs::write(&file, lines.join("\n")).expect("op file");
        self.run(
            actor,
            &[
                "entry",
                "update",
                node,
                "--op-file",
                file.to_str().expect("path"),
            ],
        )
    }

    /// A requirement entry's `graph_folder`, read from the store.
    fn graph_folder(&self, node: &str, req: &str) -> Value {
        let store =
            mdkg_coord_sqlite::Store::open_for_repo(&self.repo, STORE_TTL_MS).expect("store");
        let link = mdkg_coord_sqlite::ledger::NodeLink::of(node).expect("node");
        let entry = store.entry(&link.uuid, req).expect("entry").expect(req);
        entry
            .data
            .get("graph_folder")
            .cloned()
            .unwrap_or(Value::Null)
    }
}

/// A candidate that predates the graph's switch to local work has the old
/// config, which names no store work folder. A reviewer's verdict at its head
/// reads the task's folder from the graph authority's config, as it reads the
/// task: a first verdict is keyed to the graph's folder, where graph-scoped
/// readers find it, and a verdict on a requirement a person already recorded
/// there isn't refused as another graph's. Local work is named only by its
/// full id too: a verdict by its title is refused, recording nothing.
#[test]
fn a_verdict_on_local_work_keys_the_requirement_by_the_graphs_config() {
    const LOCAL: &str = "task-01920a55-1403-7000-8000-0000000000bb";
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.commit_graph(
        ".mdkg/config.json",
        &json!({
            "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
            "work": {"location": "local"}
        })
        .to_string(),
    );
    let work = f.repo.join(".git/mdkg/work/root");
    fs::create_dir_all(&work).expect("work folder");
    fs::write(
        work.join("task-local.md"),
        format!(
            "---\nid: {LOCAL}\ntype: task\ntitle: Local work\nstatus: todo\n\
             created: 2026-11-23T00:00:00.000Z\nupdated: 2026-11-23T00:00:00.000Z\n---\n\
             # Requirements\n\n- R1: Works.\n- R2: Recovers.\n"
        ),
    )
    .expect("local node");
    // The candidate, whose config still commits work.
    let head = f.commit("src/lib.rs", "// reviewed\n");
    f.open_round_on(LOCAL, &base, &head, "m-local");
    // A person's verdict, from the graph checkout, keys R2 to the graph.
    let (code, envelope) = f.run_at(
        &f.graph(),
        "human:peer",
        &[
            "entry", "req", LOCAL, "R2", "--state", "unmet", "--at", &head,
        ],
        &[],
    );
    assert_eq!(code, 0, "{envelope:#}");
    let folder = f.graph_folder(LOCAL, "R2");
    assert!(folder.is_string(), "{folder}");
    let verdict = |req: &str| {
        json!({"op":"review.verdict","req":req,"state":"met","at":head,
            "text":"Works at the reviewed head."})
    };
    let (code, envelope) = f.update_ops("rev", "Local work", &[verdict("R1")]);
    refused_short_handle(code, &envelope);
    assert!(
        f.run_at(&f.graph(), "rev", &["entry", "show", LOCAL, "R1"], &[])
            .0
            != 0,
        "nothing recorded"
    );
    let (code, envelope) = f.update_ops("rev", LOCAL, &[verdict("R1"), verdict("R2")]);
    assert_eq!(code, 0, "{envelope:#}");
    for result in envelope["data"]["results"].as_array().expect("results") {
        assert_eq!(result["ok"], true, "{envelope:#}");
    }
    assert_eq!(f.graph_folder(LOCAL, "R1"), folder);
    assert_eq!(f.graph_folder(LOCAL, "R2"), folder);
}

/// The refusal of a head-checked op whose node isn't named by its full id:
/// `entry.bad_op`, with the hint asking for it.
fn refused_short_handle(code: i32, envelope: &Value) {
    assert_ne!(code, 0, "{envelope:#}");
    let refusal = envelope["diagnostics"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["code"] == "entry.bad_op"))
        .unwrap_or_else(|| panic!("an entry.bad_op refusal: {envelope:#}"));
    assert!(
        refusal["message"]
            .as_str()
            .is_some_and(|m| m.contains("only by its full id")),
        "{refusal}"
    );
    assert!(
        refusal["hint"]
            .as_str()
            .is_some_and(|h| h.contains("full id from your review request")),
        "{refusal}"
    );
}

/// A task the graph gives NODE's old title to, after NODE is renamed there.
const REUSED: &str = "task-01920a55-1403-7000-8000-0000000000cc";

/// A fixture whose graph renames NODE and gives REUSED its old title,
/// "Ledger fixture", after the base: the candidate checkout, at the
/// returned head, still reads that title as NODE. Each task has a round
/// over `base..head` naming rev.
fn reused_title() -> (Fixture, String) {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    let renamed = fs::read_to_string(f.repo.join(NODE_PATH))
        .expect("node")
        .replace("title: Ledger fixture", "title: Renamed ledger");
    f.commit_graph(NODE_PATH, &renamed);
    f.commit_graph(
        ".mdkg/work/task-reused.md",
        &format!(
            "---\nid: {REUSED}\ntype: task\ntitle: Ledger fixture\nstatus: todo\n\
             created: 2026-11-23T00:00:00.000Z\nupdated: 2026-11-23T00:00:00.000Z\n---\n\
             # Requirements\n\n- R1: Works.\n"
        ),
    );
    let head = f.commit("src/lib.rs", "// reviewed\n");
    f.open_round_on(REUSED, &base, &head, "m-reused");
    f.open_round_on(NODE, &base, &head, "m-node");
    (f, head)
}

/// One head-checked row never moves the other rows of an `entry update` to
/// another reading of the handle. A call with a head-checked op names its
/// node by its full id or is refused whole, writing nothing; on its own the
/// `add` reads a title in this checkout, and a mixed call by the full id
/// applies each op.
#[test]
fn a_head_checked_row_never_moves_the_other_rows_node() {
    let (f, head) = reused_title();
    let add = json!({"op":"add","kind":"finding","title":"Off by one"});
    let verdict = json!({"op":"review.verdict","req":"R1","state":"met","at":head,
        "text":"Works at the reviewed head."});
    let findings = |node: &str| {
        f.ok("rev", &["entry", "list", node, "--kind", "finding"])["entries"]
            .as_array()
            .map_or(0, Vec::len)
    };
    let (code, envelope) = f.update_ops("rev", "Ledger fixture", &[add.clone(), verdict.clone()]);
    refused_short_handle(code, &envelope);
    assert_eq!(findings(NODE), 0, "nothing added");
    let (code, _) = f.run_at(&f.graph(), "rev", &["entry", "show", REUSED, "R1"], &[]);
    assert_ne!(code, 0, "no verdict recorded on REUSED");
    // On its own, the add reads the handle in this checkout.
    let (code, envelope) = f.update_ops("rev", "Ledger fixture", std::slice::from_ref(&add));
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["node"], NODE, "{envelope:#}");
    assert_eq!(findings(NODE), 1);
    // By its full id, both read NODE, and each op applies.
    let another = json!({"op":"add","kind":"finding","title":"Retry never stops"});
    let (code, envelope) = f.update_ops("rev", NODE, &[another, verdict]);
    assert_eq!(code, 0, "{envelope:#}");
    for result in envelope["data"]["results"].as_array().expect("results") {
        assert_eq!(result["ok"], true, "{envelope:#}");
    }
    assert_eq!(findings(NODE), 2);
    assert_eq!(f.state("R1"), "met");
}

/// A head-checked op alone, addressed by a title the checkout reads as NODE
/// and the graph as REUSED, is refused before any node is read, recording
/// nothing on either, though rounds on both name the reviewer at this head;
/// so is a verify naming its finding by that title (`<title>#F1`). By
/// REUSED's full id the verdict is recorded there alone.
#[test]
fn a_lone_verdict_by_a_reused_title_is_refused() {
    let (f, head) = reused_title();
    let verdict = json!({"op":"review.verdict","req":"R1","state":"met","at":head,
        "text":"Works at the reviewed head."});
    let recorded = |node: &str| {
        f.run_at(&f.graph(), "rev", &["entry", "show", node, "R1"], &[])
            .0
            == 0
    };
    let (code, envelope) = f.update_ops("rev", "Ledger fixture", std::slice::from_ref(&verdict));
    refused_short_handle(code, &envelope);
    // A verify's entry handle is held to the same rule, as its line.
    let verify = json!({"op":"verify","entry":"Ledger fixture#F1","at":head});
    let (_, envelope) = f.update_ops("rev", NODE, &[verify]);
    let line = &envelope["data"]["results"][0];
    assert_eq!(line["ok"], false, "{envelope:#}");
    assert_eq!(line["code"], "entry.bad_op", "{envelope:#}");
    assert!(!recorded(REUSED) && !recorded(NODE), "nothing recorded");
    let (code, envelope) = f.update_ops("rev", REUSED, &[verdict]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["results"][0]["ok"], true, "{envelope:#}");
    assert_eq!(envelope["data"]["node"], REUSED, "{envelope:#}");
    assert!(recorded(REUSED) && !recorded(NODE));
}

/// The candidate predates both tasks. The graph renames task A after the base
/// and gives A's old title to task B; rounds on both name the reviewer at
/// this head. A verdict meant for A, sent by that title, and the round's
/// completion by it, are refused before any node is read, recording nothing
/// on either. By A's full id the verdict is recorded on A alone.
#[test]
fn a_verdict_by_a_title_the_candidate_cannot_confirm_is_refused() {
    const A: &str = "task-01920a55-1403-7000-8000-0000000000dd";
    const B: &str = "task-01920a55-1403-7000-8000-0000000000ee";
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    let task = |id: &str, title: &str| {
        format!(
            "---\nid: {id}\ntype: task\ntitle: {title}\nstatus: todo\n\
             created: 2026-11-24T00:00:00.000Z\nupdated: 2026-11-24T00:00:00.000Z\n---\n\
             # Requirements\n\n- R1: Works.\n"
        )
    };
    f.commit_graph(".mdkg/work/task-a.md", &task(A, "Shared title"));
    f.commit_graph(".mdkg/work/task-a.md", &task(A, "Renamed task"));
    f.commit_graph(".mdkg/work/task-b.md", &task(B, "Shared title"));
    let head = f.commit("src/lib.rs", "// reviewed\n");
    assert!(!f.repo.join(".mdkg/work/task-a.md").exists());
    assert!(!f.repo.join(".mdkg/work/task-b.md").exists());
    f.open_round_on(A, &base, &head, "m-a");
    f.open_round_on(B, &base, &head, "m-b");
    let verdict = json!({"op":"review.verdict","req":"R1","state":"met","at":head,
        "text":"Works at the reviewed head."});
    let recorded = |node: &str| {
        f.run_at(&f.graph(), "rev", &["entry", "show", node, "R1"], &[])
            .0
            == 0
    };
    let (code, envelope) = f.update_ops("rev", "Shared title", std::slice::from_ref(&verdict));
    refused_short_handle(code, &envelope);
    // The round's completion by the title is refused the same way.
    let (code, envelope) = f.run(
        "rev",
        &[
            "entry",
            "complete",
            "Shared title",
            "V1",
            "--range",
            &format!("{base}..{head}"),
            "--verdict",
            "clean",
        ],
    );
    refused_short_handle(code, &envelope);
    assert!(!recorded(A) && !recorded(B), "nothing recorded");
    // By A's full id, the verdict is A's alone.
    let (code, envelope) = f.update_ops("rev", A, &[verdict]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["results"][0]["ok"], true, "{envelope:#}");
    assert_eq!(envelope["data"]["node"], A, "{envelope:#}");
    assert!(recorded(A) && !recorded(B));
}

/// The `review_finding` MCP tool reaches only a node with an open review
/// round naming the caller: before a round, for a reviewer the round doesn't
/// name, and after the round closes, it's refused with `entry.not_allowed`
/// and adds nothing.
#[test]
fn review_finding_reaches_only_a_node_whose_open_round_names_you() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let range = format!("{base}..{head}");
    let turn = [("MDKG_RUN_TURN", "fixture-turn")];
    let finding = |title: &str| json!({"node":NODE,"severity":"major","title":title});
    let refused = |envelope: &Value| {
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(
            envelope["diagnostics"][0]["code"], "entry.not_allowed",
            "{envelope}"
        );
    };
    let findings = || f.ok("rev", &["entry", "list", NODE, "--kind", "finding"])["entries"].clone();
    // No round yet.
    refused(&f.mcp_call("rev", "review_finding", finding("early"), &turn));
    assert_eq!(f.request(&range, &["--id", "rr-f"]).0, 0);
    // The round names rev, not rev2.
    refused(&f.mcp_call("rev2", "review_finding", finding("not asked"), &turn));
    assert_eq!(findings(), json!([]), "nothing added");
    let added = f.mcp_call("rev", "review_finding", finding("Retry never stops"), &turn);
    assert_eq!(added["ok"], true, "{added}");
    let opened = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(opened["entry"]["title"], "Retry never stops", "{opened}");
    assert_eq!(opened["history"][0]["by"], "rev", "{opened}");
    // Once rev completes the round, it's closed, and the tool refuses.
    let done = f.mcp_call(
        "rev",
        "review_complete",
        json!({"node":NODE,"round":"V1","range":range,"verdict":"findings"}),
        &turn,
    );
    assert_eq!(done["ok"], true, "{done}");
    refused(&f.mcp_call("rev", "review_finding", finding("late"), &turn));
    assert_eq!(findings().as_array().map(Vec::len), Some(1));
}

/// The `review_finding` MCP tool takes an explicit `null` for `text` or
/// `anchor` as omitted, as it did before it ran on its own row: the named
/// reviewer's finding is recorded without them.
#[test]
fn review_finding_takes_a_null_text_or_anchor_as_omitted() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let turn = [("MDKG_RUN_TURN", "fixture-turn")];
    assert_eq!(
        f.request(&format!("{base}..{head}"), &["--id", "rr-n"]).0,
        0
    );
    let added = f.mcp_call(
        "rev",
        "review_finding",
        json!({"node":NODE,"severity":"major","title":"Retry never stops",
            "text":null,"anchor":null}),
        &turn,
    );
    assert_eq!(added["ok"], true, "{added}");
    let opened = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(opened["entry"]["title"], "Retry never stops", "{opened}");
    assert_eq!(opened["history"][0]["by"], "rev", "{opened}");
    assert!(
        opened["entry"].get("anchor").is_none_or(Value::is_null),
        "{opened}"
    );
}

/// `review_finding`'s round check is the ledger's, on its one op
/// `review.finding`, so the CLI applies it exactly as the MCP tool does,
/// through `entry finding` (the tool's own row) and an `entry update` op
/// alike: before a round, for a reviewer the round doesn't name, and after
/// the round closes it's refused with `entry.not_allowed` (the command exits
/// non-zero, `ok: false`) and adds nothing; the named reviewer's finding is
/// recorded in its name.
#[test]
fn a_review_finding_op_from_the_cli_needs_an_open_round_naming_you() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let range = format!("{base}..{head}");
    let turn = [("MDKG_RUN_TURN", "fixture-turn")];
    let finding = |title: &str| json!({"op":"review.finding","severity":"major","title":title});
    let refused = |result: &Value| {
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["code"], "entry.not_allowed", "{result}");
    };
    let findings = || f.ok("rev", &["entry", "list", NODE, "--kind", "finding"])["entries"].clone();
    let command = |actor: &str, title: &str| {
        f.run_with(
            actor,
            &[
                "entry",
                "finding",
                NODE,
                "--severity",
                "major",
                "--title",
                title,
            ],
            &turn,
        )
    };
    let command_refused = |actor: &str, title: &str| {
        let (code, envelope) = command(actor, title);
        assert_ne!(code, 0, "{envelope}");
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(
            envelope["diagnostics"][0]["code"], "entry.not_allowed",
            "{envelope}"
        );
    };
    refused(&f.receipt_op("rev", finding("early"), &turn));
    command_refused("rev", "early");
    assert_eq!(f.request(&range, &["--id", "rr-cli"]).0, 0);
    refused(&f.receipt_op("rev2", finding("not asked"), &turn));
    command_refused("rev2", "not asked");
    assert_eq!(findings(), json!([]), "nothing added");
    let added = f.receipt_op("rev", finding("Retry never stops"), &turn);
    assert_eq!(added["ok"], true, "{added}");
    let opened = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(opened["entry"]["title"], "Retry never stops", "{opened}");
    assert_eq!(opened["history"][0]["by"], "rev", "{opened}");
    let (code, envelope) = command("rev", "Backoff is unbounded");
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["ok"], true, "{envelope}");
    let done = f.receipt_op(
        "rev",
        json!({"op":"review.complete","round":"V1","range":range,"verdict":"findings"}),
        &turn,
    );
    assert_eq!(done["ok"], true, "{done}");
    refused(&f.receipt_op("rev", finding("late"), &turn));
    command_refused("rev", "late");
    assert_eq!(findings().as_array().map(Vec::len), Some(2));
}

/// Every assigned reviewer's verdict is recorded in its own name, even when
/// the state doesn't change: a second reviewer agreeing, a new reason, or
/// a verdict at a later head. Only this reviewer's identical retry is a
/// no-op.
/// The kernel refuses an assigned reviewer's verdict given from a
/// checkout whose HEAD isn't the head its review request names, with its
/// typed code, and for a one-op request (the reviewer's MCP tool) with
/// the refusal's message and hint naming both heads; from a checkout at
/// that head it's recorded.
#[test]
fn review_verdict_from_a_checkout_at_another_head_is_refused() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    assert_eq!(f.request(&format!("{base}..{head}"), &[]).0, 0);
    let op = json!({"op":"review.verdict","req":"R1","state":"met","at":head,
        "text":"Works at the reviewed head."});
    let turn = [("MDKG_RUN_TURN", "fixture-turn")];
    // A stale checkout, behind the request's head.
    f.git(&["checkout", "--quiet", "--detach", &base]);
    let file = f.dir.join("verdict.jsonl");
    fs::write(&file, op.to_string()).expect("verdict op");
    let update = [
        "entry",
        "update",
        NODE,
        "--op-file",
        file.to_str().expect("path"),
    ];
    let (_, envelope) = f.run_with("rev", &update, &turn);
    let result = &envelope["data"]["results"][0];
    assert_eq!(result["ok"], false, "{envelope}");
    assert_eq!(result["code"], "entry.head_mismatch", "{envelope}");
    assert!(
        f.run("rev", &["entry", "show", NODE, "R1"]).0 != 0,
        "nothing recorded"
    );
    // The reviewer's MCP tool sends one op object, so the refusal's
    // message and hint come back in the diagnostics, naming both heads.
    let envelope = f.mcp_call(
        "rev",
        "req_verdict",
        json!({"node":NODE,"req":"R1","state":"met","at":head}),
        &turn,
    );
    assert_eq!(
        envelope["data"]["results"][0]["code"], "entry.head_mismatch",
        "{envelope}"
    );
    let refusal = envelope["diagnostics"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["code"] == "entry.head_mismatch"))
        .unwrap_or_else(|| panic!("a head_mismatch diagnostic: {envelope}"));
    let message = refusal["message"].as_str().expect("message");
    assert!(
        message.contains(&head) && message.contains(&base),
        "{refusal}"
    );
    let hint = refusal["hint"].as_str().expect("hint");
    assert!(hint.contains(&head), "{refusal}");
    // A list of ops keeps its refusals to a code per line.
    let (_, envelope) = f.run_with("rev", &update, &turn);
    let codes: Vec<&Value> = envelope["diagnostics"]
        .as_array()
        .map(|d| d.iter().map(|d| &d["code"]).collect())
        .unwrap_or_default();
    assert!(
        !codes.contains(&&json!("entry.head_mismatch")),
        "{envelope}"
    );
    // A credential passed by mistake as `at` is never echoed: the refusal
    // that would quote it goes out as its code only.
    let token = concat!("gh", "p_", "abcdefghijklmnopqrstuvwxyz0123456789");
    let envelope = f.mcp_call(
        "rev",
        "req_verdict",
        json!({"node":NODE,"req":"R1","state":"met","at":token}),
        &turn,
    );
    let result = &envelope["data"]["results"][0];
    assert_eq!(result["ok"], false, "{envelope}");
    assert!(!envelope.to_string().contains(token), "{envelope}");
    let code = result["code"].as_str().expect("code");
    let refusal = envelope["diagnostics"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["code"] == code))
        .unwrap_or_else(|| panic!("the refusal's code: {envelope}"));
    assert_eq!(refusal["message"], format!("refused: {code}"), "{refusal}");
    // A checkout ahead of it is refused too.
    f.git(&["checkout", "--quiet", "--detach", &head]);
    f.commit("src/lib.rs", "// after the review\n");
    let (_, envelope) = f.run_with("rev", &update, &turn);
    assert_eq!(
        envelope["data"]["results"][0]["code"], "entry.head_mismatch",
        "{envelope}"
    );
    // At the request's head, the same verdict is recorded at it.
    f.git(&["checkout", "--quiet", "--detach", &head]);
    let result = f.receipt_op("rev", op, &turn);
    assert_eq!(result["ok"], true, "{result}");
    let entry = f.ok("rev", &["entry", "show", NODE, "R1"]);
    assert_eq!(entry["entry"]["verified"]["sha"], head);
}

#[test]
fn review_verdict_records_each_reviewer_reason_and_head() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n- R2: Recovers.\n");
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let request = |range: &str, id: &str| {
        let args = [
            "msg",
            "send",
            "--kind",
            "review_request",
            "--to",
            "rev,rev2",
            "--node",
            NODE,
            "--range",
            range,
            "--id",
            id,
            "--text",
            "Review the fix",
        ];
        assert_eq!(f.run_with("orchestrator", &args, &[]).0, 0, "{id}");
    };
    request(&format!("{base}..{head}"), "rr-1");
    let verdict = |actor: &str, req: &str, state: &str, at: &str, text: &str| {
        let op = json!({"op":"review.verdict","req":req,"state":state,"at":at,"text":text});
        let result = f.receipt_op(actor, op, &[]);
        assert_eq!(result["ok"], true, "{actor} {req} {state}: {result}");
        !result["changed"].as_array().is_none_or(Vec::is_empty)
    };
    let history = |req: &str| -> Vec<(String, String)> {
        let entry = f.ok("rev", &["entry", "show", NODE, req]);
        entry["history"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                (
                    h["by"].as_str().unwrap_or_default().to_string(),
                    h["op"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    };
    // Two reviewers agree that R1 is met: both are recorded.
    assert!(verdict("rev", "R1", "met", &head, "Works."));
    assert!(verdict("rev2", "R1", "met", &head, "Works for me."));
    let entry = f.ok("rev", &["entry", "show", NODE, "R1"]);
    assert_eq!(entry["entry"]["state"], "met");
    assert_eq!(entry["entry"]["verified"]["by"], "rev2");
    let r1 = history("R1");
    assert!(r1.ends_with(&[("rev".into(), "req".into()), ("rev2".into(), "req".into())]));
    // Two reviewers find R2 unmet, each with its own reason: both kept.
    assert!(verdict("rev", "R2", "unmet", &head, "Leaks a handle."));
    assert!(verdict("rev2", "R2", "unmet", &head, "No retry."));
    // The same reviewer's identical retry changes nothing; a new reason
    // from it does.
    assert!(!verdict("rev2", "R2", "unmet", &head, "No retry."));
    assert!(!verdict("rev", "R1", "met", &head, "Works."));
    assert!(verdict("rev", "R2", "unmet", &head, "Also no timeout."));
    let r2 = history("R2");
    assert_eq!(r2.iter().filter(|(_, op)| op == "req").count(), 3, "{r2:?}");
    // A later head's round: the verdict there is recorded at that head.
    let head2 = f.commit("src/lib.rs", "// reviewed again\n");
    request(&format!("{base}..{head2}"), "rr-2");
    assert!(verdict("rev", "R1", "met", &head2, "Works."));
    let entry = f.ok("rev", &["entry", "show", NODE, "R1"]);
    assert_eq!(entry["entry"]["verified"]["by"], "rev");
    assert_eq!(entry["entry"]["verified"]["sha"], head2);
}

#[test]
fn review_receipt_refuses_wrong_actor_assignment_message_range_and_turn() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    assert_eq!(
        f.request(&format!("{base}..{head}"), &["--id", "review-request"])
            .0,
        0
    );
    let message = f.imported_verdict("rev", "review-request", &head);
    let op = json!({"op":"review.receipt","round":"V1","reviewer":"rev",
        "message":message,"at":head,"req":"R1","state":"met"});
    for actor in ["wrk", "rev", "human:operator"] {
        let result = f.receipt_op(actor, op.clone(), &[]);
        assert_eq!(result["ok"], false, "{actor}: {result}");
    }
    for (field, value) in [
        ("at", base.as_str()),
        ("reviewer", "unassigned"),
        ("message", "missing"),
        ("round", "V99"),
        ("state", "waived"),
    ] {
        let mut bad = op.clone();
        bad[field] = json!(value);
        let result = f.receipt_op("orchestrator", bad, &[]);
        assert_eq!(result["ok"], false, "{field}: {result}");
    }
    let result = f.receipt_op(
        "orchestrator",
        op.clone(),
        &[("MDKG_RUN_TURN", "fixture-turn")],
    );
    assert_eq!(result["ok"], false, "{result}");
    assert!(f.run("rev", &["entry", "show", NODE, "R1"]).0 != 0);
    let other_node = format!("task-{}", mdkg_format::Uuid7::now());
    let body = fs::read_to_string(f.graph().join(NODE_PATH))
        .unwrap()
        .replace(NODE, &other_node);
    f.commit_graph(".mdkg/work/other.md", &body);
    f.commit(".mdkg/work/other.md", &body);
    f.ok("wrk", &["claim", &other_node]);
    let mut bad = op.clone();
    bad["node"] = json!(other_node);
    bad["round"] = json!(format!("{NODE}#V1"));
    let result = f.receipt_op("orchestrator", bad, &[]);
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["code"], "entry.range_mismatch", "{result}");
    assert_eq!(
        f.request(
            &format!("{base}..{head}"),
            &["--id", "other-review-request"]
        )
        .0,
        0
    );
    let mut bad = op.clone();
    bad["round"] = json!("V2");
    assert_eq!(f.receipt_op("orchestrator", bad, &[])["ok"], false);
    let unrelated = f.ok(
        "rev",
        &[
            "msg",
            "send",
            "--kind",
            "note",
            "--to",
            "orchestrator",
            "--reply-to",
            "review-request",
            "--text",
            "Still reading.",
        ],
    );
    let mut bad = op.clone();
    bad["message"] = unrelated["message"]["messageId"].clone();
    assert_eq!(f.receipt_op("orchestrator", bad, &[])["ok"], false);
    let mut bad = op.clone();
    bad["reviewer"] = json!("wrk");
    assert_eq!(f.receipt_op("orchestrator", bad, &[])["ok"], false);
    // An acknowledged verdict keeps its immutable assignment/reply metadata.
    f.ok("orchestrator", &["msg", "thread", &message]);
    f.ok("orchestrator", &["msg", "ack", &message]);
    assert_eq!(f.receipt_op("orchestrator", op, &[])["ok"], true);
}

#[test]
fn review_receipt_accepts_private_attestation_from_an_actual_reviewer_turn() {
    use std::os::unix::fs::PermissionsExt;
    for digest in [false, true] {
        let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
        f.ok("wrk", &["claim", NODE]);
        if digest {
            let mut definition: Value = serde_json::from_str(&agent("reviewer")).unwrap();
            definition["policy"] = json!({"shape":"digest"});
            f.commit_graph(".mdkg/agents/rev.json", &definition.to_string());
        }
        let base = f.git(&["rev-parse", "HEAD"]);
        let head = f.commit("src/lib.rs", "// reviewed\n");
        assert_eq!(
            f.request(&format!("{base}..{head}"), &["--id", "review-request"])
                .0,
            0
        );
        // Reuse the fake Codex protocol without its environment-capture probes.
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../mdkg-run/tests/fixtures/fake-codex.sh");
        let script = fs::read_to_string(fixture)
            .unwrap()
            .replace("env >> \"$FAKE_DIR/codex.environ\"", ":")
            .replace(
                "env > \"$FAKE_DIR/codex.debugenv\"",
                ": > \"$FAKE_DIR/codex.debugenv\"",
            );
        let fake = f.dir.join("fake-codex");
        fs::write(&fake, script).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        // The digest-shaped turn's reply states a verdict, which completes
        // the round; the plain turn's states none and leaves it open.
        let said = if digest { "Verdict: clean\n" } else { "" };
        fs::write(
            f.graph().join("fake-reply"),
            format!("{said}Reviewed {head}: R1 met.\n"),
        )
        .unwrap();
        let output = f
            .env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .env("MDKG_RUN_CODEX", &fake)
            .args([
                "--root",
                f.graph().to_str().unwrap(),
                "--as",
                "launcher",
                "agents",
                "up",
                "rev",
                "--once",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let round = f.ok("rev", &["entry", "show", NODE, "V1"]);
        let want = if digest { "closed" } else { "requested" };
        assert_eq!(round["entry"]["state"], want, "{round}");
        let imports = round["entry"]["review_imports"]
            .as_object()
            .expect("private proof");
        assert_eq!(imports.len(), 1);
        let (message, proof) = imports.iter().next().unwrap();
        assert_eq!(proof["reviewer"], "rev");
        assert_eq!(proof["sha"], head);
        assert!(proof["turn"].as_str().is_some_and(|t| !t.is_empty()));
        let result = f.receipt_op(
            "orchestrator",
            json!({"op":"review.receipt", "round":"V1",
            "reviewer":"rev", "message":message, "at":head, "req":"R1", "state":"met"}),
            &[],
        );
        assert_eq!(result["ok"], true, "{result}");
    }
}

/// A reviewer's imported reply that states a clean verdict (the brief's
/// `Verdict:` line) completes the round it answers for that reviewer, at
/// the round's range, with no `entry complete`: `answered` while
/// another named reviewer hasn't, `closed` once all have. A reply with no
/// verdict line, or a non-clean one that lists no `F<n>` finding,
/// completes nothing, and a reviewer's later reply doesn't complete the
/// round for it twice.
#[test]
fn a_reviewers_imported_clean_verdict_completes_the_round_it_answers() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    let range = format!("{base}..{head}");
    assert_eq!(f.request(&range, &["--id", "rr-v", "--to", "rev2"]).0, 0);
    let show = || f.ok("rev", &["entry", "show", NODE, "V1"]);
    assert_eq!(show()["entry"]["reviewers"], json!(["rev", "rev2"]));

    for text in [
        format!("Reviewed {head}: R1 met.\n"),
        "Verdict: minor\n\nA nit.\n".to_string(),
    ] {
        f.imported_reply("rev", "rr-v", &text);
        let round = show();
        assert_eq!(round["entry"]["state"], "requested", "{text}: {round}");
        assert_eq!(round["entry"]["completed"], json!([]), "{text}: {round}");
    }

    let clean = f.imported_reply("rev", "rr-v", "Verdict: clean\n\nNo findings.\n");
    let round = show();
    assert_eq!(round["entry"]["state"], "answered", "{round}");
    let done = &round["entry"]["completed"];
    assert_eq!(done.as_array().map(Vec::len), Some(1), "{round}");
    assert_eq!(done[0]["reviewer"], "rev");
    assert_eq!(done[0]["by"], "launcher");
    assert_eq!(done[0]["verdict"], "clean");
    assert_eq!(done[0]["message"], clean);
    let last = round["history"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["op"], "review.complete", "{round}");
    assert_eq!(last["by"], "launcher");
    assert_eq!(last["sha"], head);
    assert_eq!(last["message"], clean);

    f.imported_reply("rev", "rr-v", "Verdict: clean\nOn a second look.\n");
    let round = show();
    assert_eq!(round["entry"]["state"], "answered", "{round}");
    assert_eq!(
        round["entry"]["completed"].as_array().map(Vec::len),
        Some(1)
    );

    f.imported_reply("rev2", "rr-v", "Verdict: clean\n\nNo findings.\n");
    let round = show();
    assert_eq!(round["entry"]["state"], "closed", "{round}");
    let done = &round["entry"]["completed"][1];
    assert_eq!(done["reviewer"], "rev2", "{round}");
    assert_eq!(done["verdict"], "clean");
}

/// One reply answering two review requests (a digest turn's) completes
/// neither round, even with a clean verdict: its one verdict line can't
/// say which request it covers. The same verdict answering one request
/// completes that request's round.
#[test]
fn a_clean_reply_answering_two_review_requests_completes_neither() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let first = f.commit("src/lib.rs", "// first\n");
    let second = f.commit("src/lib.rs", "// second\n");
    assert_eq!(
        f.request(&format!("{base}..{first}"), &["--id", "rr-a"]).0,
        0
    );
    assert_eq!(
        f.request(&format!("{first}..{second}"), &["--id", "rr-b"])
            .0,
        0
    );
    f.imported_reply_to("rev", &["rr-a", "rr-b"], "Verdict: clean\n\nBoth fine.\n");
    for round in ["V1", "V2"] {
        let shown = f.ok("rev", &["entry", "show", NODE, round]);
        assert_eq!(shown["entry"]["state"], "requested", "{shown}");
        assert_eq!(
            shown["entry"]["review_imports"]
                .as_object()
                .map(|m| m.len()),
            Some(1),
            "the import is still recorded: {shown}"
        );
    }
    f.imported_reply_to("rev", &["rr-b"], "Verdict: clean\n\nThe second, alone.\n");
    assert_eq!(f.state("V1"), "requested");
    assert_eq!(f.state("V2"), "closed");
}

/// A non-clean reply answering exactly one request completes its round with
/// verdict `findings`, every `F<n>` line a finding on the ledger opened by
/// the reviewer with the import's provenance, an explicit severity marker
/// over the line's first severity word. A later reply from the same reviewer
/// adds nothing.
#[test]
fn an_imported_findings_reply_records_its_findings_as_the_reviewer_and_completes() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    assert_eq!(
        f.request(&format!("{base}..{head}"), &["--id", "rr-f"]).0,
        0
    );
    let reply = "Verdict: major\n\n**F1 — major.** Retry never stops.\nIt loops.\n\n\
                 F2: minor version upgrade loses state (blocker)\n";
    let message = f.imported_reply("rev", "rr-f", reply);
    let round = f.ok("rev", &["entry", "show", NODE, "V1"]);
    assert_eq!(round["entry"]["state"], "closed", "{round}");
    let done = &round["entry"]["completed"];
    assert_eq!(done.as_array().map(Vec::len), Some(1), "{round}");
    assert_eq!(done[0]["reviewer"], "rev");
    assert_eq!(done[0]["by"], "launcher");
    assert_eq!(done[0]["verdict"], "findings");
    assert_eq!(done[0]["message"], message);
    assert_eq!(
        round["entry"]["review_imports"][&message]["findings"],
        json!({"opened": [{"label": "F1", "entry": "F1"}, {"label": "F2", "entry": "F2"}]}),
        "{round}"
    );
    for (id, title, severity) in [
        ("F1", "F1 — major. Retry never stops.", "major"),
        (
            "F2",
            "F2: minor version upgrade loses state (blocker)",
            "blocker",
        ),
    ] {
        let finding = f.ok("rev", &["entry", "show", NODE, id]);
        let entry = &finding["entry"];
        assert_eq!(entry["state"], "open", "{finding}");
        assert_eq!(entry["title"], title, "{finding}");
        assert_eq!(entry["severity"], severity, "the marker wins: {finding}");
        assert_eq!(
            entry["recorded"],
            json!({"via": "import", "message": message, "round": "V1",
                "launcher": "launcher", "label": id}),
            "{finding}"
        );
        let opened = &finding["history"][0];
        assert_eq!(opened["op"], "open", "{finding}");
        assert_eq!(opened["by"], "rev", "opened as the reviewer: {finding}");
        assert_eq!(opened["message"], message, "{finding}");
    }
    let f1 = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(
        f1["entry"]["text"],
        "**F1 — major.** Retry never stops.\nIt loops."
    );

    f.imported_reply("rev", "rr-f", "Verdict: major\n\nF1: again.\n");
    let round = f.ok("rev", &["entry", "show", NODE, "V1"]);
    assert_eq!(
        round["entry"]["completed"].as_array().map(Vec::len),
        Some(1)
    );
    assert!(f.run("rev", &["entry", "show", NODE, "F3"]).0 != 0);
}

/// A findings import is all or nothing. One finding the ledger refuses (a
/// text over its bound, never cut) leaves no finding and no completion, and
/// the import record names the refused `F<n>` and why.
#[test]
fn an_imported_findings_reply_with_a_refused_finding_records_nothing() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    assert_eq!(
        f.request(&format!("{base}..{head}"), &["--id", "rr-f"]).0,
        0
    );
    let long = "x".repeat(5000);
    let reply = format!("Verdict: major\n\nF1: fine.\n\nF2: too long.\n{long}\n");
    let message = f.imported_reply("rev", "rr-f", &reply);
    let round = f.ok("rev", &["entry", "show", NODE, "V1"]);
    assert_eq!(round["entry"]["state"], "requested", "{round}");
    assert_eq!(round["entry"]["completed"], json!([]), "{round}");
    let refused = &round["entry"]["review_imports"][&message]["findings"]["refused"];
    assert_eq!(refused["finding"], "F2", "{round}");
    assert_eq!(refused["code"], "entry.bad_text", "{round}");
    assert!(
        f.run("rev", &["entry", "show", NODE, "F1"]).0 != 0,
        "F1 rolled back"
    );
    let events = round["history"].as_array().unwrap();
    assert_eq!(
        events.last().unwrap()["op"],
        "review.import",
        "no completion: {round}"
    );
}

/// The late-reply guard and the reply's binding. A findings reply to another
/// message (not the request), one answering two requests (both attested, or
/// only one of them: every review request it references counts), and one
/// after the round closed each complete nothing and open no finding.
#[test]
fn an_imported_findings_reply_that_answers_no_one_open_request_completes_nothing() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let first = f.commit("src/lib.rs", "// first\n");
    let second = f.commit("src/lib.rs", "// second\n");
    assert_eq!(
        f.request(&format!("{base}..{first}"), &["--id", "rr-a"]).0,
        0
    );
    assert_eq!(
        f.request(&format!("{first}..{second}"), &["--id", "rr-b"])
            .0,
        0
    );
    f.ok(
        "orchestrator",
        &[
            "msg", "send", "--to", "rev", "--kind", "note", "--id", "aside", "--text", "fyi",
        ],
    );
    let findings = "Verdict: major\n\nF1: retry never stops.\n";
    f.imported_reply_answering("rev", &["aside"], &["rr-a"], findings);
    f.imported_reply_to("rev", &["rr-a", "rr-b"], findings);
    f.imported_reply_answering("rev", &["rr-a", "rr-b"], &["rr-b"], findings);
    f.imported_reply_answering("rev", &["rr-a", "rr-b"], &["rr-b"], "Verdict: clean\n");
    for round in ["V1", "V2"] {
        assert_eq!(f.state(round), "requested", "{round}");
    }
    assert!(f.run("rev", &["entry", "show", NODE, "F1"]).0 != 0);

    // Closed by the reviewer's clean reply: a later findings reply adds
    // nothing.
    f.imported_reply("rev", "rr-a", "Verdict: clean\n");
    assert_eq!(f.state("V1"), "closed");
    f.imported_reply("rev", "rr-a", findings);
    let round = f.ok("rev", &["entry", "show", NODE, "V1"]);
    assert_eq!(
        round["entry"]["completed"].as_array().map(Vec::len),
        Some(1),
        "{round}"
    );
    assert!(f.run("rev", &["entry", "show", NODE, "F1"]).0 != 0);
}

/// A review 2 reply's audit (its disposition table and `F<n> fixed` lines)
/// opens no finding; its one new finding does, at the stated verdict when its
/// heading names no severity, a severity word in its prose (`info`) aside.
#[test]
fn a_review_2_reply_records_only_its_new_finding_at_the_stated_verdict() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    assert_eq!(
        f.request(&format!("{base}..{head}"), &["--id", "rr-2"]).0,
        0
    );
    let reply = "Verdict: blocker\n\n\
                 | id | disposition | detail |\n\
                 | F1 | fixed | abc123 |\n\
                 | F2 | deferred | a title |\n\n\
                 F1 fixed: real, and its regression test holds.\n\
                 F2 deferred: agreed.\n\n\
                 **F5.** Credential info leaks into the turn log.\n";
    let message = f.imported_reply("rev", "rr-2", reply);
    let round = f.ok("rev", &["entry", "show", NODE, "V1"]);
    assert_eq!(round["entry"]["state"], "closed", "{round}");
    assert_eq!(
        round["entry"]["review_imports"][&message]["findings"],
        json!({"opened": [{"label": "F5", "entry": "F1"}]}),
        "{round}"
    );
    let f1 = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(f1["entry"]["severity"], "blocker", "{f1}");
    assert!(f.run("rev", &["entry", "show", NODE, "F2"]).0 != 0);
}

/// With two open rounds for one reviewer on a node, the first round's
/// imported findings don't stop the second's reply from recording its own
/// findings and completing its round.
#[test]
fn a_reviewers_findings_replies_to_two_open_rounds_each_complete_their_round() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let first = f.commit("src/lib.rs", "// first\n");
    let second = f.commit("src/lib.rs", "// second\n");
    assert_eq!(
        f.request(&format!("{base}..{first}"), &["--id", "rr-a"]).0,
        0
    );
    assert_eq!(
        f.request(&format!("{first}..{second}"), &["--id", "rr-b"])
            .0,
        0
    );
    f.imported_reply("rev", "rr-a", "Verdict: major\n\nF1: retry never stops.\n");
    let b = f.imported_reply("rev", "rr-b", "Verdict: minor\n\nF1: a nit.\n");
    assert_eq!(f.state("V1"), "closed");
    let round = f.ok("rev", &["entry", "show", NODE, "V2"]);
    assert_eq!(round["entry"]["state"], "closed", "{round}");
    assert_eq!(round["entry"]["completed"][0]["verdict"], "findings");
    assert_eq!(
        round["entry"]["review_imports"][&b]["findings"],
        json!({"opened": [{"label": "F1", "entry": "F2"}]}),
        "{round}"
    );
    let f2 = f.ok("rev", &["entry", "show", NODE, "F2"]);
    assert_eq!(f2["entry"]["recorded"]["round"], "V2", "{f2}");
    assert_eq!(f2["entry"]["severity"], "minor", "{f2}");
}

/// An imported finding that repeats an open one seconds it as the reviewer,
/// with the import's provenance on the second (the finding's `seconds`) as on
/// an opened one.
#[test]
fn an_imported_finding_that_repeats_an_open_one_seconds_it_with_its_provenance() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit("src/lib.rs", "// reviewed\n");
    assert_eq!(
        f.request(
            &format!("{base}..{head}"),
            &["--id", "rr-s", "--to", "rev2"]
        )
        .0,
        0
    );
    let reply = "Verdict: major\n\nF1: retry never stops.\n";
    f.imported_reply("rev", "rr-s", reply);
    assert_eq!(f.state("V1"), "answered");
    let again = f.imported_reply("rev2", "rr-s", reply);
    let round = f.ok("rev", &["entry", "show", NODE, "V1"]);
    assert_eq!(round["entry"]["state"], "closed", "{round}");
    assert_eq!(
        round["entry"]["review_imports"][&again]["findings"],
        json!({"opened": [{"label": "F1", "entry": "F1", "seconded": true}]}),
        "{round}"
    );
    let f1 = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(
        f1["entry"]["seconds"],
        json!([{"via": "import", "message": again, "round": "V1",
            "launcher": "launcher", "label": "F1", "by": "rev2"}]),
        "{f1}"
    );
    let last = f1["history"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["op"], "second", "{f1}");
    assert_eq!(last["by"], "rev2", "{f1}");
    assert_eq!(last["message"], again, "{f1}");
    assert!(f.run("rev", &["entry", "show", NODE, "F2"]).0 != 0);
}

/// A round that completes clean verifies each fixed finding whose fix
/// commit is in its range, at the round's head, for the reviewer whose
/// verdict closed it: with no `entry verify`. A round that isn't
/// clean throughout (one reviewer's `minor`) verifies nothing, and a fix
/// committed after the round's head stays fixed.
#[test]
fn a_clean_round_verifies_the_fixes_its_range_holds() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.allow_rounds(1);
    f.commit_graph(".mdkg/agents/rev2.json", &agent("reviewer"));
    f.ok("wrk", &["claim", NODE]);
    let add = |title: &str| {
        f.ok(
            "rev",
            &["entry", "add", NODE, "--kind", "finding", "--title", title],
        );
    };
    let base = f.git(&["rev-parse", "HEAD"]);
    let h1 = f.commit("src/lib.rs", "// first\n");
    assert_eq!(f.request(&format!("{base}..{h1}"), &["--id", "rr-1"]).0, 0);
    for title in ["Off by one", "Retry never stops", "Leaks a handle"] {
        add(title);
    }
    f.complete("rev", "V1", &format!("{base}..{h1}"), "findings");
    assert_eq!(f.state("V1"), "closed");

    let x = f.commit("src/lib.rs", "// first, fixed\n");
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &x]);
    let range = format!("{h1}..{x}");
    assert_eq!(f.request(&range, &["--id", "rr-2", "--to", "rev2"]).0, 0);
    f.imported_reply("rev", "rr-2", "Verdict: clean\n");
    f.ok(
        "rev2",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "A nit",
        ],
    );
    f.complete("rev2", "V2", &range, "findings");
    assert_eq!(f.state("V2"), "closed");
    assert_eq!(
        f.state("F1"),
        "fixed",
        "a round that isn't all clean verifies nothing"
    );

    let z = f.commit("src/retry.rs", "// stops\n");
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &z]);
    let w = f.commit("src/handle.rs", "// closed\n");
    assert_eq!(f.request(&format!("{h1}..{z}"), &["--id", "rr-3"]).0, 0);
    f.ok("wrk", &["entry", "fix", NODE, "F3", "--sha", &w]);
    f.imported_reply("rev", "rr-3", "Verdict: clean\n\nF1 and F2 are fixed.\n");
    let round = f.ok("rev", &["entry", "show", NODE, "V3"]);
    assert_eq!(round["entry"]["state"], "closed", "{round}");
    assert_eq!(
        round["entry"]["completed"][0]["verified"],
        json!(["F1", "F2"]),
        "{round}"
    );
    for id in ["F1", "F2"] {
        let finding = f.ok("rev", &["entry", "show", NODE, id]);
        assert_eq!(finding["entry"]["state"], "verified", "{finding}");
        assert_eq!(finding["entry"]["verified"]["sha"], z, "{finding}");
        assert_eq!(finding["entry"]["verified"]["by"], "rev", "{finding}");
        let last = finding["history"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(last["op"], "verify", "{finding}");
        assert_eq!(last["by"], "launcher", "{finding}");
        assert_eq!(last["sha"], z, "{finding}");
    }
    assert_eq!(f.state("F3"), "fixed", "fixed after the round's head");
}

impl Fixture {
    /// `actor` completes round `round` over `range` with `verdict`.
    fn complete(&self, actor: &str, round: &str, range: &str, verdict: &str) {
        self.ok(
            actor,
            &[
                "entry",
                "complete",
                NODE,
                round,
                "--range",
                range,
                "--verdict",
                verdict,
            ],
        );
    }

    /// A commit with `message`, touching `path` (none: an empty commit),
    /// returning its full SHA.
    fn commit_message(&self, path: Option<(&str, &str)>, message: &str) -> String {
        match path {
            Some((path, text)) => {
                let file = self.repo.join(path);
                fs::create_dir_all(file.parent().expect("parent")).expect("dir");
                fs::write(&file, text).expect("write");
                self.git(&["add", path]);
                self.git(&["commit", "-q", "-m", message]);
            }
            None => {
                self.git(&["commit", "-q", "--allow-empty", "-m", message]);
            }
        }
        self.git(&["rev-parse", "HEAD"])
    }

    fn commit_reviewed(&self, path: &str, text: &str) -> String {
        self.commit_message(Some((path, text)), &format!("{path}\n\nTask: {NODE}"))
    }

    /// Records wave `wave`'s receipt as the coordinator (`orchestrator`):
    /// main took `head` from it, starting at `base`, with `commits` listed.
    fn receipt(&self, wave: &str, base: &str, head: &str, commits: &[&str]) -> Value {
        let mut args = vec!["main", "wave", wave, "--base", base, "--head", head];
        for c in commits {
            args.extend(["--commit", c]);
        }
        self.ok("orchestrator", &args)
    }

    /// A finding's fix record: its `fix` object.
    fn fix_of(&self, id: &str) -> Value {
        self.ok("rev", &["entry", "show", NODE, id])["entry"]["fix"].clone()
    }
}

/// A commit's `Fixes:` trailer, beside its `Task:` line, records that
/// finding fixed at that commit when a round opens over it, with no
/// `entry fix`, recorded by the round's sender. A trailer on an
/// empty backfill commit whose body names the fix counts the same. A
/// `Fixes:` line under another task's `Task:` line, or with no `Task:`
/// line, fixes nothing here, and an id with no finding is skipped. The
/// clean round then verifies both at its head.
#[test]
fn a_fixes_trailer_records_the_fix_when_a_round_opens_and_a_clean_round_verifies_it() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let h1 = f.commit("src/lib.rs", "// first\n");
    assert_eq!(f.request(&format!("{base}..{h1}"), &["--id", "rr-1"]).0, 0);
    for title in [
        "Off by one",
        "Retry never stops",
        "Leaks a handle",
        "Bad name",
    ] {
        f.ok(
            "rev",
            &["entry", "add", NODE, "--kind", "finding", "--title", title],
        );
    }
    f.complete("rev", "V1", &format!("{base}..{h1}"), "findings");

    let x = f.commit_message(
        Some(("src/lib.rs", "// first, fixed\n")),
        &format!("lib: off by one\n\nTask: {NODE}\nFixes: F1\n"),
    );
    let y = f.commit_message(Some(("src/retry.rs", "// stops\n")), "retry: stops\n");
    let backfill = f.commit_message(
        None,
        &format!("backfill: F2 was fixed in {y}\n\nTask: {NODE}\nFixes: F2, F9\n"),
    );
    f.commit_message(
        Some(("src/handle.rs", "// closed\n")),
        "handle: closed\n\nTask: task-0192f3a4-0000-7000-8000-00000000c103\nFixes: F3\n",
    );
    let head = f.commit_message(
        Some(("src/name.rs", "// named\n")),
        "name: no task line\n\nFixes: F4\n",
    );
    assert_eq!(
        f.state("F1"),
        "open",
        "nothing records before a round opens"
    );
    let range = format!("{h1}..{head}");
    let mut args = vec![
        "msg",
        "send",
        "--kind",
        "review_request",
        "--to",
        "rev",
        "--node",
        NODE,
        "--range",
    ];
    args.extend([range.as_str(), "--text", "Review the fixes", "--id", "rr-2"]);
    // Sent by the launcher that imports the reviewer's verdict below.
    f.ok("launcher", &args);
    let fix = f.fix_of("F1");
    assert_eq!(f.state("F1"), "fixed");
    assert_eq!(fix["sha"], x, "{fix}");
    assert_eq!(fix["by"], "launcher", "{fix}");
    assert_eq!(fix["from"], "trailer", "{fix}");
    assert_eq!(f.state("F2"), "fixed");
    assert_eq!(f.fix_of("F2")["sha"], backfill);
    assert_eq!(f.state("F3"), "open", "another task's trailer");
    assert_eq!(f.state("F4"), "open", "no Task: line");

    // The round's sender, the fixer recorded, also imports the reviewer's
    // verdict: it only attests it, so the reviewer's verify stands.
    f.imported_reply("rev", "rr-2", "Verdict: clean\n");
    let round = f.ok("rev", &["entry", "show", NODE, "V2"]);
    assert_eq!(
        round["entry"]["completed"][0]["verified"],
        json!(["F1", "F2"]),
        "{round}"
    );
    for id in ["F1", "F2"] {
        let finding = f.ok("rev", &["entry", "show", NODE, id]);
        assert_eq!(finding["entry"]["state"], "verified", "{finding}");
        assert_eq!(finding["entry"]["verified"]["sha"], head, "{finding}");
        assert_eq!(finding["entry"]["verified"]["by"], "rev", "{finding}");
    }
}

/// A finding already fixed by `entry fix` at a commit outside a later
/// round's range is verified by a clean round over an empty backfill
/// commit whose `Fixes:` trailer names it: the trailer records the fix
/// again at the backfill commit, the one in range, beside the first. A
/// fixed finding with no fix commit in a clean round's range is returned
/// by `entry complete` as not verified, with its code and reason, kept in
/// the round's record, and printed.
#[test]
fn a_clean_round_over_a_backfill_commit_verifies_a_finding_fixed_before_its_range() {
    let f = Fixture::new("Body.\n");
    f.allow_rounds(2);
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let h1 = f.commit("src/lib.rs", "// first\n");
    assert_eq!(f.request(&format!("{base}..{h1}"), &["--id", "rr-1"]).0, 0);
    for title in ["Off by one", "Retry never stops"] {
        f.ok(
            "rev",
            &["entry", "add", NODE, "--kind", "finding", "--title", title],
        );
    }
    f.complete("rev", "V1", &format!("{base}..{h1}"), "findings");

    // Both fixed by `entry fix`, with no trailer; review 2 over them finds
    // something else, so neither is verified there.
    let x = f.commit("src/lib.rs", "// first, fixed\n");
    let y = f.commit("src/retry.rs", "// stops\n");
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &x]);
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &y]);
    assert_eq!(f.request(&format!("{h1}..{y}"), &["--id", "rr-2"]).0, 0);
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Bad name",
        ],
    );
    f.complete("rev", "V2", &format!("{h1}..{y}"), "findings");

    // The backfill for F1 only: a verify-only round over it alone.
    let backfill = f.commit_message(
        None,
        &format!("backfill: F1 was fixed in {x}\n\nTask: {NODE}\nFixes: F1\n"),
    );
    let range = format!("{y}..{backfill}");
    assert_eq!(f.request(&range, &["--id", "rr-3"]).0, 0);
    let fix = f.fix_of("F1");
    assert_eq!(fix["sha"], backfill, "{fix}");
    assert_eq!(fix["from"], "trailer", "{fix}");
    let declared = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(
        declared["entry"]["fix_commits"],
        json!([x, backfill]),
        "{declared}"
    );
    let done = f.ok(
        "rev",
        &[
            "entry",
            "complete",
            NODE,
            "V3",
            "--range",
            &range,
            "--verdict",
            "clean",
        ],
    );
    let result = &done["results"][0];
    let changed: Vec<&str> = result["changed"]
        .as_array()
        .expect("changed")
        .iter()
        .filter_map(|c| c["entry"].as_str())
        .collect();
    assert_eq!(
        changed,
        [format!("{NODE}#V3"), format!("{NODE}#F1")],
        "{done}"
    );
    let unverified = result["unverified"].as_array().expect("unverified");
    assert_eq!(unverified.len(), 1, "{done}");
    assert_eq!(unverified[0]["entry"], format!("{NODE}#F2"), "{done}");
    assert_eq!(unverified[0]["code"], "entry.not_covered", "{done}");
    let reason = unverified[0]["reason"].as_str().expect("reason");
    assert!(reason.contains(&y), "{reason}");
    let finding = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(finding["entry"]["state"], "verified", "{finding}");
    assert_eq!(finding["entry"]["verified"]["sha"], backfill, "{finding}");
    assert_eq!(finding["entry"]["verified"]["by"], "rev", "{finding}");
    assert_eq!(f.state("F2"), "fixed");
    let round = f.ok("rev", &["entry", "show", NODE, "V3"]);
    let record = &round["entry"]["completed"][0];
    assert_eq!(record["verified"], json!(["F1"]), "{round}");
    assert_eq!(record["unverified"][0]["entry"], "F2", "{round}");
    assert_eq!(
        record["unverified"][0]["code"], "entry.not_covered",
        "{round}"
    );

    // The next clean round prints F2, still unverified.
    let next = f.commit_message(None, &format!("notes\n\nTask: {NODE}"));
    let range = format!("{backfill}..{next}");
    assert_eq!(f.request(&range, &["--id", "rr-4"]).0, 0);
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut c)
        .current_dir(&f.repo)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "rev"])
        .args([
            "entry",
            "complete",
            NODE,
            "V4",
            "--range",
            &range,
            "--verdict",
            "clean",
        ])
        .output()
        .expect("mdkg");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains(&format!("{NODE}#F2 not verified (entry.not_covered): ")),
        "{text}"
    );
}

/// `done` records the `Fixes:` trailers committed since the node's last
/// round before its gate reads the ledger: a fix made after the
/// final review is `fixed` at its commit, by `done`'s actor, so the gate
/// names it unverified rather than open.
#[test]
fn done_records_a_fixes_trailer_committed_after_the_last_round() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let h1 = f.commit("src/lib.rs", "// first\n");
    assert_eq!(f.request(&format!("{base}..{h1}"), &["--id", "rr-1"]).0, 0);
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
            "--severity",
            "major",
        ],
    );
    f.complete("rev", "V1", &format!("{base}..{h1}"), "findings");
    let x = f.commit_message(
        Some(("src/lib.rs", "// first, fixed\n")),
        &format!("lib: off by one\n\nTask: {NODE}\nFixes: F1\n"),
    );
    let (code, envelope) = f.run("wrk", &["done", NODE]);
    assert_ne!(code, 0, "{envelope}");
    let fix = f.fix_of("F1");
    assert_eq!(f.state("F1"), "fixed", "{envelope}");
    assert_eq!(fix["sha"], x, "{fix}");
    assert_eq!(fix["by"], "wrk", "{fix}");
    let text = envelope.to_string();
    assert!(text.contains("fixes_unverified"), "{envelope}");
    assert!(!text.contains("findings_open"), "{envelope}");
}

/// A trailer the ledger already recorded fixes nothing again: a finding
/// reopened after its trailer's fix stays reopened when a later round's
/// range still holds that commit, and a new commit's trailer fixes it
/// again at that commit, declaring both.
#[test]
fn a_recorded_fixes_trailer_does_not_refix_a_reopened_finding() {
    let f = Fixture::new("# Requirements\n\n- R1: Works.\n");
    f.allow_rounds(2);
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let h1 = f.commit("src/lib.rs", "// first\n");
    assert_eq!(f.request(&format!("{base}..{h1}"), &["--id", "rr-1"]).0, 0);
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
        ],
    );
    f.complete("rev", "V1", &format!("{base}..{h1}"), "findings");
    let x = f.commit_message(
        Some(("src/lib.rs", "// first, fixed\n")),
        &format!("lib: off by one\n\nTask: {NODE}\nFixes: F1\n"),
    );
    assert_eq!(f.request(&format!("{h1}..{x}"), &["--id", "rr-2"]).0, 0);
    assert_eq!(f.state("F1"), "fixed");
    f.ok("rev", &["entry", "reopen", NODE, "F1", "--at", &x]);
    assert_eq!(f.state("F1"), "reopened");
    let y = f.commit("src/other.rs", "// unrelated\n");
    assert_eq!(f.request(&format!("{h1}..{y}"), &["--id", "rr-3"]).0, 0);
    assert_eq!(
        f.state("F1"),
        "reopened",
        "the recorded trailer counts once"
    );
    let z = f.commit_message(
        Some(("src/lib.rs", "// first, fixed again\n")),
        &format!("lib: off by one, really\n\nTask: {NODE}\nFixes: F1\n"),
    );
    assert_eq!(f.request(&format!("{h1}..{z}"), &["--id", "rr-4"]).0, 0);
    let finding = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(finding["entry"]["state"], "fixed", "{finding}");
    assert_eq!(finding["entry"]["fix"]["sha"], z, "{finding}");
    assert_eq!(finding["entry"]["fix_commits"], json!([x, z]), "{finding}");
}

/// On real commits: F1's fix x is amended only to change its author, giving y
/// with x's tree. y's trailer declares it beside x, the clean round over
/// h1..y verifies F1 at y, and the gate fails `needs_reverify` for x, its
/// hint naming the re-point. `entry fix --repoint` re-points x to y with no
/// reopen and no new round, and the gate passes; a re-point to a commit with
/// another tree is refused.
#[test]
fn an_identity_only_amend_is_re_pointed_with_entry_fix() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let h1 = f.commit("src/lib.rs", "// first\n");
    assert_eq!(f.request(&format!("{base}..{h1}"), &["--id", "rr-1"]).0, 0);
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
        ],
    );
    f.complete("rev", "V1", &format!("{base}..{h1}"), "findings");
    let x = f.commit_message(
        Some(("src/lib.rs", "// first, fixed\n")),
        &format!("lib: off by one\n\nTask: {NODE}\nFixes: F1\n"),
    );
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &x]);
    f.git(&[
        "commit",
        "-q",
        "--amend",
        "--no-edit",
        "--author",
        "Another Name <another@example.invalid>",
    ]);
    let y = f.git(&["rev-parse", "HEAD"]);
    let tree = f.git(&["rev-parse", &format!("{y}^{{tree}}")]);
    assert_ne!(x, y);
    assert_eq!(f.git(&["rev-parse", &format!("{x}^{{tree}}")]), tree);
    assert_eq!(f.request(&format!("{h1}..{y}"), &["--id", "rr-2"]).0, 0);
    f.complete("rev", "V2", &format!("{h1}..{y}"), "clean");
    assert_eq!(f.state("F1"), "verified");
    let (code, reply) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{reply:#}");
    let failures = reply["data"]["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 1, "{reply:#}");
    assert_eq!(failures[0]["reason"], "needs_reverify", "{reply:#}");
    assert_eq!(failures[0]["data"]["outside"], json!([x]), "{reply:#}");
    assert_eq!(
        failures[0]["data"]["repoint"],
        json!([{"from": x, "to": y, "tree": tree}]),
        "{reply:#}"
    );
    let hint = failures[0]["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains(&format!("--sha {y} --repoint {x}")),
        "{reply:#}"
    );
    let rounds = f.ok("rev", &["entry", "list", NODE, "--kind", "review"]);
    // A commit with another tree is refused, and nothing changes.
    let other = f.commit("src/other.rs", "// other\n");
    let (_, refused) = f.refused(
        "wrk",
        &["entry", "fix", NODE, "F1", "--sha", &other, "--repoint", &x],
    );
    assert_eq!(refused, "entry.bad_transition");
    f.git(&["reset", "-q", "--hard", &y]);
    f.ok(
        "wrk",
        &["entry", "fix", NODE, "F1", "--sha", &y, "--repoint", &x],
    );
    let finding = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(finding["entry"]["state"], "verified", "{finding}");
    assert_eq!(finding["entry"]["fix_commits"], json!([y]), "{finding}");
    assert_eq!(
        finding["entry"]["superseded_commits"],
        json!([x]),
        "{finding}"
    );
    assert_eq!(finding["entry"]["repoints"][0]["from"], x, "{finding}");
    assert_eq!(finding["entry"]["repoints"][0]["to"], y, "{finding}");
    assert_eq!(finding["entry"]["repoints"][0]["tree"], tree, "{finding}");
    assert_eq!(
        f.ok("rev", &["entry", "list", NODE, "--kind", "review"]),
        rounds,
        "a re-point opens no round"
    );
    let gate = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(gate["ok"], true, "{gate:#}");
}

/// A `Fixes:` trailer committed before a finding was raised fixes nothing,
/// though it names the finding's id: reviews number their findings from
/// F1 each time, so an earlier review's F1 can name a later ledger F1.
/// Neither a later round's open nor `done` records it, while a fix
/// committed after the finding's round still does.
#[test]
fn a_fixes_trailer_older_than_its_finding_fixes_nothing() {
    let f = Fixture::new("Body.\n");
    f.allow_rounds(1);
    f.ok("wrk", &["claim", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    // An earlier review's F1, fixed by its trailer before the ledger has
    // any F1.
    let x = f.commit_message(
        Some(("src/lib.rs", "// first\n")),
        &format!("lib: an earlier review's fix\n\nTask: {NODE}\nFixes: F1\n"),
    );
    assert_eq!(f.request(&format!("{base}..{x}"), &["--id", "rr-1"]).0, 0);
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Off by one",
            "--severity",
            "major",
        ],
    );
    f.complete("rev", "V1", &format!("{base}..{x}"), "findings");
    let y = f.commit("src/other.rs", "// unrelated\n");
    assert_eq!(f.request(&format!("{base}..{y}"), &["--id", "rr-2"]).0, 0);
    assert_eq!(f.state("F1"), "open", "a round's open");
    let (code, envelope) = f.run("wrk", &["done", NODE]);
    assert_ne!(code, 0, "{envelope}");
    assert_eq!(f.state("F1"), "open", "done: {envelope}");
    assert!(envelope.to_string().contains("findings_open"), "{envelope}");
    let z = f.commit_message(
        Some(("src/lib.rs", "// first, fixed\n")),
        &format!("lib: off by one\n\nTask: {NODE}\nFixes: F1\n"),
    );
    assert_eq!(f.request(&format!("{base}..{z}"), &["--id", "rr-3"]).0, 0);
    let finding = f.ok("rev", &["entry", "show", NODE, "F1"]);
    assert_eq!(finding["entry"]["state"], "fixed", "{finding}");
    assert_eq!(finding["entry"]["fix"]["sha"], z, "{finding}");
    assert_eq!(finding["entry"]["fix_commits"], json!([z]), "{finding}");
}

/// A requirement's entry is created by its first verdict, yet `entry list`
/// (and so MCP `entry_list`) lists every body requirement: one with no
/// verdict yet is an `unverified` row in a recorded entry's shape, as
/// `req list` reads it, so a reviewer never reads "no req entries" as "no
/// requirements" (friction, 2026-11-12).
#[test]
fn entry_list_shows_body_requirements_before_any_verdict() {
    let f = Fixture::new(
        "Body.\n\n# Requirements\n\n- R1: The writer shall render the ledger.\n\
         - R2: The reader shall list it.\n",
    );
    let rows = |args: &[&str]| -> Vec<(String, String)> {
        let mut all = vec!["entry", "list", NODE];
        all.extend_from_slice(args);
        let data = f.ok("rev", &all);
        data["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|e| {
                (
                    e["id"].as_str().expect("id").to_string(),
                    e["state"].as_str().expect("state").to_string(),
                )
            })
            .collect()
    };
    let pair = |id: &str, state: &str| (id.to_string(), state.to_string());
    assert_eq!(
        rows(&["--kind", "req"]),
        [pair("R1", "unverified"), pair("R2", "unverified")]
    );
    let data = f.ok("rev", &["entry", "list", NODE, "--kind", "req"]);
    let r1 = &data["entries"][0];
    assert_eq!(r1["kind"], "req", "{data:#}");
    assert_eq!(r1["title"], "R1", "{data:#}");
    assert_eq!(r1["node"], NODE, "{data:#}");
    assert_eq!(r1["blocking"], false, "{data:#}");
    assert!(r1.get("opened").is_none(), "{data:#}");
    // Filters apply to them as to recorded entries.
    assert!(rows(&["--kind", "req", "--state", "met"]).is_empty());
    assert!(rows(&["--kind", "finding"]).is_empty());
    assert!(rows(&["--blocking", "true"]).is_empty());
    assert_eq!(rows(&[]).len(), 2);
    // A verdict records R1; R2 still has no entry.
    let fix = f.reviewed_fix();
    f.ok(
        "rev",
        &["entry", "req", NODE, "R1", "--state", "met", "--at", &fix],
    );
    assert_eq!(
        rows(&["--kind", "req"]),
        [pair("R1", "met"), pair("R2", "unverified")]
    );
    // `req list` reads the same states.
    let listed = f.ok("rev", &["req", "list", NODE]);
    let states: Vec<&str> = listed["requirements"]
        .as_array()
        .expect("requirements")
        .iter()
        .map(|r| r["state"].as_str().expect("state"))
        .collect();
    assert_eq!(states, ["met", "unverified"], "{listed:#}");
}

/// A requirement the body retires and no verdict has recorded lists as
/// `retired`, not omitted and not `unverified`, on the CLI and over MCP
/// alike, so `entry list` always matches the body.
#[test]
fn entry_list_shows_a_retired_body_requirement_as_retired() {
    let f = Fixture::new(
        "Body.\n\n# Requirements\n\n- R1 (retired): The writer shall be fast.\n\
         - R2: The reader shall list it.\n",
    );
    let rows = |data: &Value| -> Vec<(String, String)> {
        data["entries"]
            .as_array()
            .unwrap_or_else(|| panic!("entries: {data:#}"))
            .iter()
            .map(|e| {
                (
                    e["id"].as_str().expect("id").to_string(),
                    e["state"].as_str().expect("state").to_string(),
                )
            })
            .collect()
    };
    let want = [
        ("R1".to_string(), "retired".to_string()),
        ("R2".to_string(), "unverified".to_string()),
    ];
    let cli = f.ok("rev", &["entry", "list", NODE, "--kind", "req"]);
    assert_eq!(rows(&cli), want);
    let mcp = f.mcp_call(
        "rev",
        "entry_list",
        json!({"node": NODE, "kind": "req"}),
        &[],
    );
    assert_eq!(mcp["ok"], true, "{mcp:#}");
    assert_eq!(rows(&mcp["data"]), want);
    let retired = f.ok(
        "rev",
        &["entry", "list", NODE, "--kind", "req", "--state", "retired"],
    );
    assert_eq!(rows(&retired), want[..1]);
}

/// `entry list` reads several nodes, or every node, in one call: each
/// list tagged by its node, the filters applied to each, and one node
/// named prints today's shape (a batch read for listings).
#[test]
fn entry_list_reads_several_nodes_or_all_of_them() {
    const B: &str = "task-0192f3a4-0000-7000-8000-00000000c105";
    const C: &str = "task-0192f3a4-0000-7000-8000-00000000c106";
    let f = Fixture::new("Body.\n");
    for (id, path) in [(B, ".mdkg/work/task-b.md"), (C, ".mdkg/work/task-c.md")] {
        let text = format!(
            "---\nid: {id}\ntype: task\ntitle: {path}\nstatus: todo\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nBody.\n"
        );
        f.commit(path, &text);
        f.commit_graph(path, &text);
    }
    let finding = |node: &str, severity: &str, title: &str| {
        f.ok(
            "rev",
            &[
                "entry",
                "add",
                node,
                "--kind",
                "finding",
                "--severity",
                severity,
                "--title",
                title,
            ],
        );
    };
    finding(NODE, "major", "Off by one");
    f.ok(
        "rev",
        &[
            "entry",
            "ask",
            NODE,
            "--title",
            "Which?",
            "--asked-of",
            "wrk",
            "--blocking",
        ],
    );
    f.ok(
        "wrk",
        &["entry", "add", B, "--kind", "issue", "--title", "Flaky"],
    );
    finding(C, "minor", "Typo");

    // Each list's node and its entry ids.
    let lists = |data: &Value| -> Vec<(String, Vec<String>)> {
        data["nodes"]
            .as_array()
            .unwrap_or_else(|| panic!("a list per node: {data:#}"))
            .iter()
            .map(|n| {
                let ids = n["entries"]
                    .as_array()
                    .expect("entries")
                    .iter()
                    .map(|e| e["id"].as_str().expect("id").to_string())
                    .collect();
                (n["node"].as_str().expect("node").to_string(), ids)
            })
            .collect()
    };
    let each = |pairs: &[(&str, &[&str])]| -> Vec<(String, Vec<String>)> {
        pairs
            .iter()
            .map(|(n, ids)| (n.to_string(), ids.iter().map(|i| i.to_string()).collect()))
            .collect()
    };
    let everything = each(&[(NODE, &["F1", "Q1"]), (B, &["I1"]), (C, &["F1"])]);
    assert_eq!(lists(&f.ok("rev", &["entry", "list", "--all"])), everything);
    assert_eq!(lists(&f.ok("rev", &["entry", "list"])), everything);
    // Each filter, over every node: a node with nothing left drops out.
    for (args, want) in [
        (
            &["--kind", "finding"][..],
            each(&[(NODE, &["F1"]), (C, &["F1"])]),
        ),
        (&["--severity", "major"][..], each(&[(NODE, &["F1"])])),
        (&["--state", "open"][..], everything.clone()),
        (&["--asked-of", "wrk"][..], each(&[(NODE, &["Q1"])])),
        (&["--blocking", "true"][..], each(&[(NODE, &["Q1"])])),
    ] {
        let mut all = vec!["entry", "list", "--all"];
        all.extend_from_slice(args);
        assert_eq!(lists(&f.ok("rev", &all)), want, "{args:?}");
    }
    // Nodes named: in the order named, each listed even when empty, and
    // its own input-required list.
    let named = f.ok("rev", &["entry", "list", C, NODE, "--kind", "issue"]);
    assert_eq!(lists(&named), each(&[(C, &[]), (NODE, &[])]));
    assert_eq!(
        named["nodes"][1]["input_required"],
        json!(["Q1"]),
        "{named:#}"
    );
    // One node: today's shape, untagged.
    let one = f.ok("rev", &["entry", "list", B]);
    assert_eq!(one["node"], B, "{one:#}");
    assert!(one.get("nodes").is_none(), "{one:#}");
    assert_eq!(one["entries"][0]["id"], "I1");
    // `--all` with a node is a usage error.
    let (code, envelope) = f.run("rev", &["entry", "list", "--all", B]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{envelope:#}"
    );
    // Every node is this graph's: a node removed from it keeps its
    // entries in the store, but `--all` no longer lists them.
    f.git(&["rm", "-q", ".mdkg/work/task-c.md"]);
    f.git(&["commit", "-qm", "remove task c"]);
    assert_eq!(
        lists(&f.ok("rev", &["entry", "list", "--all"])),
        each(&[(NODE, &["F1", "Q1"]), (B, &["I1"])])
    );
}

/// The batch listing (`--all`, or several nodes named) carries the body
/// requirement rows too: a node whose only requirements have no verdict
/// is listed with them, so every listing matches the bodies.
#[test]
fn entry_list_all_carries_body_requirement_rows() {
    let f = Fixture::new("Body.\n\n# Requirements\n\n- R1: The reader shall list it.\n");
    let data = f.ok("rev", &["entry", "list", "--all", "--kind", "req"]);
    let nodes = data["nodes"]
        .as_array()
        .unwrap_or_else(|| panic!("nodes: {data:#}"));
    assert_eq!(nodes.len(), 1, "{data:#}");
    assert_eq!(nodes[0]["node"], NODE, "{data:#}");
    assert_eq!(nodes[0]["entries"][0]["id"], "R1", "{data:#}");
    assert_eq!(nodes[0]["entries"][0]["state"], "unverified", "{data:#}");
    // A filter that no row passes leaves the node out, as for recorded
    // entries.
    let data = f.ok(
        "rev",
        &["entry", "list", "--all", "--kind", "req", "--state", "met"],
    );
    assert_eq!(data["nodes"], json!([]), "{data:#}");
}

/// A second task, for covers by another task's review.
const OTHER: &str = "task-0192f3a4-0000-7000-8000-00000000c105";

impl Fixture {
    /// Commits task OTHER's node on main, and brings the graph checkout up to
    /// it: OTHER's round completes from a checkout at its head, which
    /// resolves the node on the graph authority.
    fn add_other_node(&self) {
        self.commit(
            ".mdkg/work/task-other.md",
            &format!(
                "---\nid: {OTHER}\ntype: task\ntitle: Other task\nstatus: todo\n\
                 created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nBody.\n"
            ),
        );
        self.follow_main();
    }

    /// Opens OTHER's review round `id` over `base..head` for rev, and
    /// completes it with `verdict` unless that's `None`.
    fn other_round(&self, base: &str, head: &str, id: &str, verdict: Option<&str>) {
        let mut store =
            mdkg_coord_sqlite::Store::open_for_repo(&self.repo, STORE_TTL_MS).expect("store");
        let node = mdkg_coord_sqlite::ledger::NodeLink::of(OTHER).expect("node");
        store
            .entry_open_round(
                &node,
                "review",
                (base, head),
                &["rev".to_string()],
                "orchestrator",
                id,
                1,
                mdkg_coord_sqlite::entries::rounds::RoundKind::Code,
                &self.round_env(OTHER),
            )
            .expect("round");
        drop(store);
        if let Some(verdict) = verdict {
            if verdict == "findings" {
                self.ok(
                    "rev",
                    &[
                        "entry",
                        "add",
                        OTHER,
                        "--kind",
                        "finding",
                        "--title",
                        "Nit",
                        "--severity",
                        "minor",
                    ],
                );
            }
            let range = format!("{base}..{head}");
            self.ok(
                "rev",
                &[
                    "entry",
                    "complete",
                    OTHER,
                    "V1",
                    "--range",
                    &range,
                    "--verdict",
                    verdict,
                ],
            );
        }
    }

    /// NODE's lane, reviewed clean over `base..x1` (line 2 of src/a.rs),
    /// merged into main. Returns the file's lines as reviewed.
    fn merged_reviewed_lane(&self) -> Vec<String> {
        let (lines, _) = self.reviewed_lane();
        self.git(&["checkout", "-q", "main"]);
        self.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
        lines
    }

    /// NODE's lane, reviewed clean over `base..x1` (line 2 of src/a.rs),
    /// left checked out at x1, not merged. Returns the file's lines as
    /// reviewed and x1.
    fn reviewed_lane(&self) -> (Vec<String>, String) {
        self.ok("wrk", &["claim", NODE]);
        self.ok("wrk", &["release", NODE]);
        let mut lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
        let base = self.commit("src/a.rs", &text_of(&lines));
        self.git(&["checkout", "-qb", "lane"]);
        lines[1] = "line 2, reviewed".into();
        let x1 = self.commit("src/a.rs", &text_of(&lines));
        self.open_round_for(&base, &x1, "m1", &["rev"]);
        complete_clean(self, "V1", &base, &x1);
        (lines, x1)
    }
}

fn text_of(lines: &[String]) -> String {
    lines.join("\n") + "\n"
}

/// A landed path another task changed after NODE's landing, on its own lane
/// off main, merged cleanly into the judged head, is that task's landing,
/// which its own gate judges with its round open, clean or with findings
/// (content protection is another check's); NODE's gate passes, and `done`
/// settles it.
#[test]
fn another_tasks_later_landing_is_its_own_gates_to_judge() {
    for verdict in [Some("clean"), Some("findings"), None] {
        let f = Fixture::new("Body.\n");
        f.add_other_node();
        let mut lines = f.merged_reviewed_lane();
        let from = f.git(&["rev-parse", "HEAD"]);
        f.git(&["checkout", "-qb", "other"]);
        lines[1] = "line 2, the other task's".into();
        let y = f.commit_message(
            Some(("src/a.rs", &text_of(&lines))),
            &format!("a: the other task\n\nTask: {OTHER}\n"),
        );
        f.other_round(&from, &y, "o1", verdict);
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "other"]);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 0, "{verdict:?}: {envelope:#}");
        if verdict == Some("clean") {
            // `done` settles it, and the done revision cherry-picked onto
            // its own parent reads settled.
            let (code, envelope) = f.run("orchestrator", &["done", NODE]);
            assert_eq!(code, 0, "{envelope:#}");
            assert_eq!(f.read_status(), (json!("done"), Value::Null));
            let done_commit = envelope["data"]["commit"]
                .as_str()
                .expect("commit")
                .to_string();
            f.git(&["checkout", "-q", "-b", "same", &format!("{done_commit}^")]);
            f.git(&["cherry-pick", "--allow-empty", &done_commit]);
            assert_eq!(f.read_status(), (json!("done"), Value::Null));
        }
    }
}

/// A wave's fix commit that changed a landed path is covered once a main tip
/// holds it and the wave's recorded receipt holds it, whatever its message
/// says; judged at a head main doesn't hold, or with no receipt, it isn't.
#[test]
fn a_wave_fix_commit_main_holds_is_covered() {
    let f = Fixture::new("Body.\n");
    let mut lines = f.merged_reviewed_lane();
    let start = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "integrate/wave-1"]);
    lines[1] = "line 2, clippy fix".into();
    let w = f.commit_message(
        Some(("src/a.rs", &text_of(&lines))),
        "a: clippy\n\nWave-fix: wave-1\n",
    );
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "not on main yet: {envelope:#}");
    assert_eq!(
        envelope["data"]["failures"][0]["data"]["paths"],
        json!(["src/a.rs"]),
        "{envelope:#}"
    );
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--ff-only", "integrate/wave-1"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "no receipt yet: {envelope:#}");
    f.receipt("1", &start, &w, &[]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
}

/// A worker's own commit on its lane after its final round, whatever its
/// message says (a `Wave-fix:` line or none), is that worker's word alone.
/// Landed with the reviewed head, it is residue: with no receipt for the
/// wave, with the wave's receipt, which holds the landing's resolution, and
/// with a receipt listing it, it stays `not_covered` (a receipt covers no
/// residue). A round over it covers it. The gate starts no git.
#[test]
fn a_workers_own_wave_fix_line_covers_only_what_a_wave_receipt_holds() {
    for wave_fix in [true, false] {
        let f = Fixture::new("Body.\n");
        let (mut lines, x1) = f.reviewed_lane();
        let start = f.git(&["rev-parse", "main"]);
        lines[1] = "line 2, the worker's own change".into();
        let trailer = if wave_fix { "\nWave-fix: wave-1" } else { "" };
        let w = f.commit_message(
            Some(("src/a.rs", &text_of(&lines))),
            &format!("a: leg fix\n\nTask: {NODE}{trailer}\n"),
        );
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 2, "not on main yet: {envelope:#}");
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
        let merge = f.git(&["rev-parse", "HEAD"]);
        let not_covered = |stage: &str| {
            let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
            assert_eq!(code, 2, "{stage} (line {wave_fix}): {envelope:#}");
            let failure = &envelope["data"]["failures"][0];
            assert_eq!(failure["reason"], "not_covered", "{envelope:#}");
            assert_eq!(
                failure["data"]["paths"],
                json!(["src/a.rs"]),
                "{envelope:#}"
            );
            assert_eq!(
                uncovered(&envelope),
                vec![(w.clone(), "residue".to_string())],
                "{envelope:#}"
            );
            assert_eq!(failure["residual"], false, "{envelope:#}");
        };
        // The worker's line alone, main holding the commit.
        not_covered("no receipt");
        // A worker can't record the receipt itself, nor can a reviewer.
        for actor in ["wrk", "rev"] {
            let (_, code) = f.refused(
                actor,
                &[
                    "main", "wave", "wave-1", "--base", &start, "--head", &merge, "--commit", &w,
                ],
            );
            assert_eq!(code, "entry.not_allowed", "{actor}");
        }
        not_covered("a refused receipt");
        // The wave's receipt, main's merge on its line: the lane's commit
        // came in through the merge's other parent.
        f.receipt("wave-1", &start, &merge, &[]);
        not_covered("a receipt that doesn't hold it");
        // The coordinator lists it: a receipt covers no residue.
        let r = f.receipt("wave-1", &start, &merge, &[&w]);
        assert_eq!(r["commits"], json!([w]), "{r:#}");
        assert_eq!(r["changed"], true, "{r:#}");
        not_covered("a receipt that lists it");
        // A round over it covers it.
        f.open_round_for(&x1, &w, "m2", &["rev"]);
        complete_clean(&f, "V2", &x1, &w);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 0, "{envelope:#}");
        // The receipt is read from the store and every commit's place,
        // paths and remerge in-process: the gate starts no git.
        let (code, calls) = f.run_logging_git("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 0);
        assert!(calls.is_empty(), "started git:\n{}", calls.join("\n"));
    }
}

/// A receipt stands only for a wave that landed. A receipt recorded for a
/// wave head main doesn't hold covers nothing, even when main fast-forwards
/// to a commit on that head's line; once main holds the head, it covers.
#[test]
fn a_receipt_for_a_wave_that_never_landed_covers_nothing() {
    let f = Fixture::new("Body.\n");
    let mut lines = f.merged_reviewed_lane();
    let start = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "integrate/wave-1"]);
    lines[1] = "line 2, the wave's fix".into();
    let w = f.commit_message(
        Some(("src/a.rs", &text_of(&lines))),
        "a: fix\n\nWave-fix: wave-1\n",
    );
    let head = f.commit_message(Some(("src/b.rs", "b\n")), "b: more\n\nWave-fix: wave-1\n");
    f.receipt("wave-1", &start, &head, &[]);
    // Main fast-forwards to the fix alone; the wave's head never lands.
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--ff-only", &w]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "an unlanded wave's receipt: {envelope:#}");
    let failure = &envelope["data"]["failures"][0];
    assert_eq!(failure["reason"], "not_covered", "{envelope:#}");
    assert_eq!(
        failure["data"]["paths"],
        json!(["src/a.rs"]),
        "{envelope:#}"
    );
    assert_eq!(
        uncovered(&envelope),
        vec![(w.clone(), "main_unattributed".to_string())],
        "{envelope:#}"
    );
    // The wave lands: its receipt covers its fix.
    f.git(&["merge", "-q", "--ff-only", &head]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
}

/// A person records a wave's receipt outside a turn, as the design says;
/// inside a turn it's refused.
#[test]
fn a_person_records_a_wave_receipt_outside_a_turn_only() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = f.commit_message(Some(("src/a.rs", "a\n")), "a\n");
    let args = ["main", "wave", "w1", "--base", &base, "--head", &head];
    let (code, envelope) = f.run_with("human:peer", &args, &[("MDKG_RUN_TURN", "t-1")]);
    assert_ne!(code, 0, "{envelope:#}");
    let codes: Vec<&str> = envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(codes.contains(&"entry.not_allowed"), "{envelope:#}");
    let r = f.ok("human:peer", &args);
    assert_eq!(r["actor"], "human:peer", "{r:#}");
    assert_eq!(r["changed"], true, "{r:#}");
}

/// A wave's receipt has one range. Recording it again with that range changes
/// nothing, or adds the commits not yet listed; another range, a base the
/// head doesn't hold, a commit outside the range and a name that isn't one
/// word are refused, and change nothing.
#[test]
fn a_wave_receipt_has_one_range_and_takes_only_commits_in_it() {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    let a = f.commit_message(Some(("src/a.rs", "a\n")), "a\n");
    let b = f.commit_message(Some(("src/b.rs", "b\n")), "b\n");
    let first = f.receipt("w1", &base, &b, &[]);
    assert_eq!(first["changed"], true, "{first:#}");
    assert_eq!(first["actor"], "orchestrator", "{first:#}");
    let again = f.receipt("w1", &base, &b, &[]);
    assert_eq!(again["changed"], false, "{again:#}");
    assert_eq!(again["seq"], first["seq"], "{again:#}");
    let listed = f.receipt("w1", &base, &b, &[&a]);
    assert_eq!(listed["changed"], true, "{listed:#}");
    assert_eq!(listed["commits"], json!([a]), "{listed:#}");
    let short = &a[..12];
    for (args, why) in [
        (vec!["w1", "--base", &a, "--head", &b], "another range"),
        (
            vec!["w2", "--base", &b, "--head", &a],
            "a head that doesn't hold its base",
        ),
        (vec!["w2", "--base", &a, "--head", &a], "an empty range"),
        (
            vec!["w2", "--base", &a, "--head", &b, "--commit", &a],
            "a commit the base holds",
        ),
        (
            vec!["w 2", "--base", &base, "--head", &b],
            "a name of two words",
        ),
    ] {
        let mut all = vec!["main", "wave"];
        all.extend(args);
        let (_, code) = f.refused("orchestrator", &all);
        assert_eq!(code, "entry.bad_op", "{why}");
    }
    let (_, code) = f.refused(
        "orchestrator",
        &[
            "main",
            "wave",
            "w2",
            "--base",
            short,
            "--head",
            "0123456789ab",
        ],
    );
    assert_eq!(code, "entry.unknown_commit");
    let kept = f.receipt("w1", &base, &b, &[&a]);
    assert_eq!(kept["changed"], false, "{kept:#}");
    assert_eq!(kept["seq"], listed["seq"], "{kept:#}");
}

/// The wave's own commits on its integrate branch, a merge whose resolution
/// of a landed path is its own (no empty remerge) and the regeneration, are
/// covered once main holds them and the wave's receipt is recorded (before
/// it, nothing), whatever message each wave runner writes (the host's `Wave:`
/// lines, wave.sh's integrate branch, a `Wave-fix:` line, or none). What the
/// wave merged from another lane off main is that lane's landing, judged by
/// its own gate, even a change to NODE's landed line.
#[test]
fn the_waves_own_merge_and_regeneration_cover_as_the_wave_runners_write_them() {
    let host = (
        "Merge O (o-lane) at 0123abcd into integrate/wave-w1\n\nWave: w1\nStarted-by: root",
        "Regenerate schemas and docs/commands.md for integrate/wave-w1\n\nWave: w1\nStarted-by: root",
        "wave-w1",
    );
    let script = (
        "Merge O (o-lane) at 0123abcd into integrate/wave-w1\n\nCo-Authored-By: C <c@example.com>",
        "Regenerate schemas and docs/commands.md for integrate/wave-w1\n\nCo-Authored-By: C <c@example.com>",
        "wave-w1",
    );
    let fix = (
        "Merge agent/o\n\nWave-fix: w1",
        "a: regenerated\n\nWave-fix: w1",
        "w1",
    );
    let none = ("Merge agent/o", "a: regenerated", "");
    for ((merge_msg, regen_msg, _), lane_change) in [
        (host, false),
        (script, false),
        (fix, false),
        (none, false),
        (host, true),
    ] {
        let f = Fixture::new("Body.\n");
        let mut lines = f.merged_reviewed_lane();
        let from = f.git(&["rev-parse", "HEAD"]);
        // Another lane's work, merged by the wave with a resolution of
        // NODE's reviewed file of its own.
        f.git(&["checkout", "-qb", "agent/o"]);
        f.commit_message(Some(("src/b.rs", "b\n")), "b: other work\n");
        if lane_change {
            let mut theirs = lines.clone();
            theirs[9] = "line 10, another lane's change".into();
            f.commit_message(Some(("src/a.rs", &text_of(&theirs))), "a: another lane's\n");
            lines[9] = theirs[9].clone();
        }
        f.git(&["checkout", "-q", "-b", "integrate/wave-w1", &from]);
        f.git(&["merge", "-q", "--no-ff", "--no-commit", "agent/o"]);
        lines[14] = "line 15, the wave's resolution".into();
        fs::write(f.repo.join("src/a.rs"), text_of(&lines)).expect("write");
        f.git(&["add", "src/a.rs"]);
        f.git(&["commit", "-qm", merge_msg]);
        lines[1] = "line 2, regenerated".into();
        let regen = f.commit_message(Some(("src/a.rs", &text_of(&lines))), regen_msg);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 2, "not on main yet: {envelope:#}");
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--ff-only", "integrate/wave-w1"]);
        // Main holds them, but no receipt does yet.
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 2, "{merge_msg}, no receipt: {envelope:#}");
        f.receipt("w1", &from, &regen, &[]);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 0, "{merge_msg}: {envelope:#}");
    }
}

/// The backfill for a wave's fix already landed with no wave line (a fix
/// whose message names only its task): a coordinator records it as a
/// finding's fix commit and attests it at main, and the attested fix covers
/// itself. wave.sh's regeneration beside it needs nothing beyond its wave's
/// receipt.
#[test]
fn a_coordinator_attests_landed_wave_commits_without_the_line() {
    let f = Fixture::new("Body.\n");
    let (mut lines, _) = f.reviewed_lane();
    // The wave's fix, made on the lane after its final round, and landed with
    // it.
    lines[9] = "line 10, a Linux-leg fix".into();
    let leg = f.commit_message(
        Some(("src/a.rs", &text_of(&lines))),
        &format!("a: leg fix\n\nTask: {NODE}\n"),
    );
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let start = f.git(&["rev-parse", "HEAD"]);
    lines[1] = "line 2, regenerated".into();
    let regen = f.commit_message(
        Some(("src/a.rs", &text_of(&lines))),
        "Regenerate schemas and docs/commands.md for integrate/wave-1\n",
    );
    f.receipt("1", &start, &regen, &[]);
    let main = f.git(&["rev-parse", "HEAD"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2);
    assert_eq!(
        uncovered(&envelope),
        vec![(leg.clone(), "residue".to_string())],
        "{envelope:#}"
    );
    f.ok(
        "orchestrator",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Wave 1: Linux-leg fix",
        ],
    );
    f.ok("orchestrator", &["entry", "fix", NODE, "F1", "--sha", &leg]);
    f.ok(
        "orchestrator",
        &["entry", "attest", NODE, "F1", "--at", &main],
    );
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
}

/// Through the CLI and real git, a fix on the line the second review covered
/// can satisfy the finding after NODE's landing, once the worker
/// attests the fix and main holds it. Unattested or not yet on main, the path
/// is `not_covered`; a later commit is, named as text.
#[test]
fn an_attested_fix_main_holds_covers_the_reviewed_line_it_changed() {
    let f = Fixture::new("Body.\n");
    let mut lines = f.merged_reviewed_lane();
    f.ok(
        "rev",
        &["entry", "add", NODE, "--kind", "finding", "--title", "Leak"],
    );
    f.git(&["checkout", "-qb", "agent/w"]);
    lines[1] = "line 2, review 2's fix".into();
    let fix = f.commit_message(
        Some(("src/a.rs", &text_of(&lines))),
        &format!("a: the fix\n\nTask: {NODE}\nFixes: F1\n"),
    );
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix]);
    let reasons = |envelope: &Value| -> Vec<Value> {
        envelope["data"]["failures"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| f["reason"].clone())
            .collect()
    };
    // Unattested, then attested but not on main: not covered.
    for attest in [false, true] {
        if attest {
            f.ok("wrk", &["entry", "attest", NODE, "F1", "--at", &fix]);
        }
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 2, "{envelope:#}");
        assert_eq!(
            reasons(&envelope),
            vec![json!("fixes_unverified"), json!("not_covered")],
            "{envelope:#}"
        );
        assert_eq!(
            envelope["data"]["failures"][1]["data"]["paths"],
            json!(["src/a.rs"]),
            "{envelope:#}"
        );
    }
    // A clean merge lands it, and main holding the attested fix settles
    // `fixes_unverified`.
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "agent/w"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(f.state("F1"), "fixed");
    // A later commit that fixes nothing is uncovered, named as such, as
    // text too.
    lines[1] = "line 2, unreviewed".into();
    let later = f.commit_message(
        Some(("src/a.rs", &text_of(&lines))),
        &format!("a: later\n\nTask: {NODE}\n"),
    );
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(later.clone(), "main_unattributed".to_string())],
        "{envelope:#}"
    );
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut c)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "rev"])
        .args(["entry", "gate", NODE])
        .output()
        .expect("gate");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!("uncovered: {later} (main_unattributed) src/a.rs")),
        "{text}"
    );
}

/// A commit after NODE's final round straight on main's line, whatever its
/// message names (NODE's task or nothing), covers nothing
/// (`main_unattributed`). On NODE's lane, landed late by a later clean merge
/// of the lane, the gate takes the merge as main's writer's (the stricter
/// receipt rule is another check's). Another task's later landing of the same
/// path is its own gate's.
#[test]
fn own_and_unnamed_commits_after_the_final_round_cover_nothing() {
    for (message, on_lane) in [
        (format!("a: mine\n\nTask: {NODE}\n"), false),
        (format!("a: mine\n\nTask: {NODE}\n"), true),
        ("a: no trailer\n".to_string(), false),
        ("a: no trailer\n".to_string(), true),
    ] {
        let f = Fixture::new("Body.\n");
        f.add_other_node();
        let mut lines = f.merged_reviewed_lane();
        let from = f.git(&["rev-parse", "HEAD"]);
        f.git(&["checkout", "-qb", "other"]);
        lines[1] = "line 2, the other task's".into();
        let y = f.commit_message(
            Some(("src/a.rs", &text_of(&lines))),
            &format!("a: the other task\n\nTask: {OTHER}\n"),
        );
        f.other_round(&from, &y, "o1", Some("clean"));
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "other"]);
        let data = f.ok("rev", &["entry", "gate", NODE]);
        assert_eq!(data["ok"], true, "{data:#}");
        let mine = if on_lane {
            f.git(&["checkout", "-q", "lane"]);
            let mut theirs: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
            theirs[1] = "line 2, reviewed".into();
            theirs[9] = "line 10, changed on the lane".into();
            let c = f.commit_message(Some(("src/a.rs", &text_of(&theirs))), &message);
            f.git(&["checkout", "-q", "main"]);
            f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
            c
        } else {
            lines[1] = "line 2, changed again".into();
            f.commit_message(Some(("src/a.rs", &text_of(&lines))), &message)
        };
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        if on_lane {
            // A later clean merge of the lane is a main-line cover.
            assert_eq!(code, 0, "{message} (lane): {envelope:#}");
            continue;
        }
        assert_eq!(code, 2, "{message}: {envelope:#}");
        let failure = &envelope["data"]["failures"][0];
        assert_eq!(failure["reason"], "not_covered", "{envelope:#}");
        assert_eq!(
            failure["data"]["paths"],
            json!(["src/a.rs"]),
            "{envelope:#}"
        );
        assert_eq!(
            uncovered(&envelope),
            vec![(mine, "main_unattributed".to_string())],
            "{envelope:#}"
        );
        assert_eq!(failure["residual"], true, "{envelope:#}");
    }
}

/// A merge of main into the lane after its final round, whose result is what
/// a clean three-way merge of its parents gives (an empty remerge diff), is
/// covered in the landing's residue; what main brought in was main's already.
/// Here main already held the lane's first commit, another task changed that
/// reviewed line on main under its own clean round, and the lane's merge of
/// main combined it with the lane's later reviewed line. The same merge with
/// a hand edit of its own, on the reviewed path or another, is residue.
#[test]
fn a_clean_remerge_of_main_after_the_final_round_is_covered() {
    for edit in [None, Some("src/a.rs"), Some("src/b.rs")] {
        let f = Fixture::new("Body.\n");
        f.add_other_node();
        f.ok("wrk", &["claim", NODE]);
        f.ok("wrk", &["release", NODE]);
        let mut lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
        let base = f.commit("src/a.rs", &text_of(&lines));
        f.git(&["checkout", "-qb", "lane"]);
        lines[1] = "line 2, the lane's".into();
        f.commit("src/a.rs", &text_of(&lines));
        // Main takes the lane's first commit.
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
        let from = f.git(&["rev-parse", "HEAD"]);
        f.git(&["checkout", "-q", "lane"]);
        f.commit("src/b.rs", "b\n");
        lines[14] = "line 15, the lane's".into();
        let x1 = f.commit("src/a.rs", &text_of(&lines));
        f.open_round_for(&base, &x1, "m1", &["rev"]);
        complete_clean(&f, "V1", &base, &x1);
        // Another task changes the reviewed line 2 on main.
        f.git(&["checkout", "-q", "-b", "other", &from]);
        let mut theirs = lines.clone();
        theirs[1] = "line 2, the other task's".into();
        theirs[14] = "line 15".into();
        let y = f.commit_message(
            Some(("src/a.rs", &text_of(&theirs))),
            &format!("a: the other task\n\nTask: {OTHER}\n"),
        );
        f.other_round(&from, &y, "o1", Some("clean"));
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "other"]);
        // The lane merges main after its final round; git merges the file.
        f.git(&["checkout", "-q", "lane"]);
        f.git(&["merge", "-q", "--no-ff", "--no-commit", "main"]);
        match edit {
            Some("src/a.rs") => {
                let mut edited = lines.clone();
                edited[1] = "line 2, the other task's".into();
                edited[9] = "line 10, edited in the merge".into();
                fs::write(f.repo.join("src/a.rs"), text_of(&edited)).expect("write");
            }
            Some(path) => fs::write(f.repo.join(path), "b, edited in the merge\n").expect("write"),
            None => {}
        }
        if let Some(path) = edit {
            f.git(&["add", path]);
        }
        f.git(&["commit", "-q", "--no-edit"]);
        let remerge = f.git(&["rev-parse", "HEAD"]);
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        if edit.is_some() {
            assert_eq!(code, 2, "{envelope:#}");
            let failure = &envelope["data"]["failures"][0];
            assert_eq!(failure["reason"], "not_covered", "{envelope:#}");
            assert_eq!(
                uncovered(&envelope),
                vec![(remerge.clone(), "residue".to_string())],
                "{envelope:#}"
            );
            assert!(
                failure["hint"]
                    .as_str()
                    .is_some_and(|h| h.contains(&format!("{} (residue)", &remerge[..12]))),
                "{envelope:#}"
            );
            continue;
        }
        assert_eq!(code, 0, "{envelope:#}");
        f.ok("orchestrator", &["done", NODE]);
        assert_eq!(f.read_status(), (json!("done"), Value::Null));
    }
}

/// Writes and commits an active goal whose scope is `scope`, and brings
/// the graph checkout up to main: its id.
fn scoped_goal(f: &Fixture, scope: &[&str]) -> &'static str {
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c114";
    fs::write(
        f.repo.join(".mdkg/work/goal-ready.md"),
        format!(
            "---\nid: {goal}\ntype: goal\ntitle: Readiness goal\nstatus: todo\n\
             goal_state: active\ngoal_condition: Done\nscope_refs: [{}]\n\
             created: 2026-11-18T00:00:00.000Z\nupdated: 2026-11-18T00:00:00.000Z\n---\nGoal.\n",
            scope.join(", ")
        ),
    )
    .expect("goal");
    f.git(&["add", "."]);
    f.git(&["commit", "-qm", "goal"]);
    f.follow_main();
    goal
}

/// The codes of an envelope's diagnostics.
fn diagnostic_codes(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(str::to_owned))
        .collect()
}

/// `goal.next` run in this process through the kernel, as the host's dispatch
/// read runs it (`Call::run` on the registry's operation): its data and
/// diagnostic codes.
fn goal_next_in_process(f: &Fixture, actor: &str, goal: &str) -> (Value, Vec<String>) {
    let kernel = mdkg_api::Kernel::new(mdkg_api::Options::default());
    let graph = kernel
        .open(&f.repo, mdkg_api::OpenOptions::default())
        .expect("open");
    let call = graph
        .call(mdkg_api::Caller {
            actor: Some(actor.to_owned()),
            ..mdkg_api::Caller::this_process()
        })
        .expect("call");
    let op = mdkg_api::find("goal.next").expect("goal.next");
    let report = call.run(
        op.name,
        &mdkg_api::Request {
            op: op.name,
            body: json!({"goal": goal}),
        },
    );
    let codes = report
        .diagnostics
        .iter()
        .map(|d| d.code.as_str().to_owned())
        .collect();
    (serde_json::to_value(&report.data).expect("data"), codes)
}

/// `entry.gate` on `node` run in this process through the kernel, as
/// the host's admission check runs it: its data, and its diagnostics' codes and
/// messages.
fn gate_in_process(f: &Fixture, actor: &str, node: &str) -> (Value, Vec<(String, String)>) {
    let kernel = mdkg_api::Kernel::new(mdkg_api::Options::default());
    let graph = kernel
        .open(&f.repo, mdkg_api::OpenOptions::default())
        .expect("open");
    let call = graph
        .call(mdkg_api::Caller {
            actor: Some(actor.to_owned()),
            ..mdkg_api::Caller::this_process()
        })
        .expect("call");
    let op = mdkg_api::find("entry.gate").expect("entry.gate");
    let report = call.run(
        op.name,
        &mdkg_api::Request {
            op: op.name,
            body: json!({"node": node}),
        },
    );
    let said = report
        .diagnostics
        .iter()
        .map(|d| (d.code.as_str().to_owned(), d.message.clone()))
        .collect();
    (serde_json::to_value(&report.data).expect("data"), said)
}

/// Every ref, both checkouts' HEADs and both working trees' changes: what a
/// gate that synced anything would move.
fn refs_and_trees(f: &Fixture) -> Vec<String> {
    let graph = f.graph();
    let g = graph.to_str().expect("graph");
    vec![
        f.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        f.git(&["rev-parse", "HEAD"]),
        f.git(&["-C", g, "rev-parse", "HEAD"]),
        f.git(&["status", "--porcelain", "--untracked-files=all"]),
        f.git(&["-C", g, "status", "--porcelain", "--untracked-files=all"]),
    ]
}

fn assert_gate_parity(f: &Fixture, expected_failures: &[(&str, &[&str])]) {
    let before = refs_and_trees(f);
    let head = f.git(&["rev-parse", "HEAD"]);
    let passes = expected_failures.is_empty();
    let (code, cli) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, if passes { 0 } else { 2 }, "{cli:#}");
    let (api, _) = gate_in_process(f, "rev", NODE);
    let mcp = f.mcp_call("rev", "entry_gate", json!({"node": NODE}), &[]);

    for (surface, data) in [("CLI", &cli["data"]), ("API", &api), ("MCP", &mcp["data"])] {
        assert_eq!(data["node"], NODE, "{surface}: {data:#}");
        assert_eq!(data["at"], head.as_str(), "{surface}: {data:#}");
        assert_eq!(data["ok"], passes, "{surface}: {data:#}");
        let failures = data["failures"]
            .as_array()
            .unwrap_or_else(|| panic!("{surface} missing failures: {data:#}"));
        assert_eq!(
            failures.len(),
            expected_failures.len(),
            "{surface}: {data:#}"
        );
        for (failure, &(reason, items)) in failures.iter().zip(expected_failures) {
            assert_eq!(failure["reason"], reason, "{surface}: {data:#}");
            assert_eq!(failure["items"], json!(items), "{surface}: {data:#}");
        }
    }
    assert_eq!(refs_and_trees(f), before);
}

#[test]
fn gate_pass_verdict_matches_across_cli_api_mcp() {
    let f = Fixture::new("Body.\n");
    // Distinguish the evaluated checkout HEAD from the graph's tip.
    f.commit_graph("notes.md", "Graph only.\n");
    assert_gate_parity(&f, &[]);
}

#[test]
fn gate_blocked_verdict_matches_across_cli_api_mcp() {
    let f = Fixture::new("Body.\n");
    add_medium_finding(&f);
    assert_gate_parity(&f, &[("findings_open", &["F1"])]);
}

/// A node filed on the room's graph, which this checkout's tree doesn't have
/// yet, is gated from this checkout through the CLI and the in-process kernel
/// call alike: it's resolved on the graph, and nothing is synced or moved to
/// find it. A node both hold, whose copies agree, is the one node, with no
/// warning.
#[test]
fn the_gate_finds_a_node_filed_on_the_graph_before_the_checkout_syncs() {
    const FILED: &str = "task-01921faf-9b42-7000-8000-0000000000a1";
    let f = Fixture::new("Body.\n");
    f.commit_graph(
        ".mdkg/work/task-filed.md",
        &format!(
            "---\nid: {FILED}\ntype: task\ntitle: Filed on the graph\nstatus: todo\n\
             created: 2026-11-28T00:00:00.000Z\nupdated: 2026-11-28T00:00:00.000Z\n---\n\
             Filed.\n"
        ),
    );
    assert!(!f.repo.join(".mdkg/work/task-filed.md").exists());
    let before = refs_and_trees(&f);
    let head = f.git(&["rev-parse", "HEAD"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", FILED]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["node"], FILED, "{envelope:#}");
    assert_eq!(envelope["data"]["at"], head.as_str(), "{envelope:#}");
    assert_eq!(envelope["data"]["ok"], true, "{envelope:#}");
    // The in-process call, against the same behaviour (never against the
    // CLI's answer).
    let (data, said) = gate_in_process(&f, "rev", FILED);
    assert_eq!(data["node"], FILED, "{data:#} {said:?}");
    assert_eq!(data["at"], head.as_str(), "{data:#}");
    assert_eq!(data["ok"], true, "{data:#} {said:?}");
    // On both, agreeing: one node, and no word of a second copy.
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["node"], NODE, "{envelope:#}");
    assert!(diagnostic_codes(&envelope).is_empty(), "{envelope:#}");
    let (data, said) = gate_in_process(&f, "rev", NODE);
    assert_eq!(data["node"], NODE, "{data:#}");
    assert_eq!(data["ok"], true, "{data:#}");
    assert!(said.is_empty(), "{said:?}");
    // Nothing moved: no ref, no HEAD, no working tree.
    assert_eq!(refs_and_trees(&f), before);
    assert!(!f.repo.join(".mdkg/work/task-filed.md").exists());
    // And reading the graph started no git.
    let (code, calls) = f.run_logging_git("rev", &["entry", "gate", FILED]);
    assert_eq!(code, 0);
    assert!(calls.is_empty(), "started git: {calls:?}");
}

/// Where the graph's copy of a node differs from this checkout's in what the
/// gate judges, the gate judges the graph's (its requirement, which this
/// checkout's copy lacks, is open) and says so with `node.graph_copy`,
/// through the CLI and the in-process call. Copies that differ only in what
/// the gate never reads (prose, dates) agree.
#[test]
fn the_gate_judges_the_graphs_copy_where_the_checkouts_differs() {
    let f = Fixture::new("Body.\n");
    assert_eq!(f.ok("rev", &["entry", "gate", NODE])["ok"], true);
    f.commit_graph(
        NODE_PATH,
        &format!(
            "---\nid: {NODE}\ntype: task\ntitle: Ledger fixture\nstatus: todo\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-11-27T00:00:00.000Z\n---\n\
             Body, reworded on the graph.\n"
        ),
    );
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(diagnostic_codes(&envelope).is_empty(), "{envelope:#}");
    f.commit_graph(
        NODE_PATH,
        &format!(
            "---\nid: {NODE}\ntype: task\ntitle: Ledger fixture\nstatus: todo\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-11-28T00:00:00.000Z\n---\n\
             # Requirements\n\n- R7: Filed on the graph alone.\n"
        ),
    );
    let at = f.git(&[
        "-C",
        f.graph().to_str().expect("graph"),
        "rev-parse",
        "HEAD",
    ]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let failures = &envelope["data"]["failures"];
    assert_eq!(failures[0]["reason"], "requirements_open", "{envelope:#}");
    assert_eq!(failures[0]["items"], json!(["R7"]), "{envelope:#}");
    let copy = envelope["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .find(|d| d["code"] == "node.graph_copy")
        .unwrap_or_else(|| panic!("no node.graph_copy: {envelope:#}"));
    assert_eq!(copy["severity"], "warning", "{envelope:#}");
    let message = copy["message"].as_str().expect("message");
    assert!(
        message.contains(NODE) && message.contains(&at),
        "{envelope:#}"
    );
    let (data, said) = gate_in_process(&f, "rev", NODE);
    assert_eq!(data["ok"], false, "{data:#}");
    assert_eq!(data["failures"][0]["items"], json!(["R7"]), "{data:#}");
    assert!(
        said.iter()
            .any(|(c, m)| c == "node.graph_copy" && m.contains(NODE) && m.contains(&at)),
        "{said:?}"
    );
    // This checkout holds the same requirement, moved down by prose (it
    // agrees), then reworded under the same id (it differs).
    let checkout_copy = |requirement: &str| {
        format!(
            "---\nid: {NODE}\ntype: task\ntitle: Ledger fixture\nstatus: todo\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-11-28T00:00:00.000Z\n---\n\
             Prose the graph's copy lacks.\n\n# Requirements\n\n- R7: {requirement}\n"
        )
    };
    f.commit(NODE_PATH, &checkout_copy("Filed on the graph alone."));
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert!(
        !diagnostic_codes(&envelope).contains(&"node.graph_copy".to_string()),
        "{envelope:#}"
    );
    f.commit(NODE_PATH, &checkout_copy("Reworded in this checkout."));
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert!(
        diagnostic_codes(&envelope).contains(&"node.graph_copy".to_string()),
        "{envelope:#}"
    );
    // A copy retyped in this checkout alone is the same node, under the
    // graph's id, and differs in its id.
    let retyped = NODE.replacen("task-", "bug-", 1);
    let file = fs::read_to_string(f.repo.join(NODE_PATH)).expect("node");
    f.commit(
        NODE_PATH,
        &file
            .replace(NODE, &retyped)
            .replace("type: task", "type: bug"),
    );
    let (code, envelope) = f.run("rev", &["entry", "gate", &retyped]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(envelope["data"]["node"], NODE, "{envelope:#}");
    let said = envelope["diagnostics"].to_string();
    assert!(
        said.contains("node.graph_copy") && said.contains(&format!("{NODE} (as {retyped})")),
        "{envelope:#}"
    );
}

/// A handle on neither the graph nor this checkout is `node.not_found`,
/// naming the handle when it's a full id and both places looked in; any other
/// handle is "that handle", quoting nothing typed.
#[test]
fn a_gate_on_a_node_neither_holds_names_both_places() {
    const NOWHERE: &str = "task-01921faf-9b42-7000-8000-0000000000ff";
    let f = Fixture::new("Body.\n");
    let at = f.git(&[
        "-C",
        f.graph().to_str().expect("graph"),
        "rev-parse",
        "HEAD",
    ]);
    let places = format!("on the room's graph at {at} or in this checkout");
    for (handle, named) in [(NOWHERE, NOWHERE), ("markerhandle7", "that handle")] {
        let (code, envelope) = f.run("rev", &["entry", "gate", handle]);
        assert_eq!(code, 3, "{envelope:#}");
        let d = &envelope["diagnostics"][0];
        assert_eq!(d["code"], "node.not_found", "{envelope:#}");
        assert_eq!(
            d["message"],
            format!("no node matches {named} {places}"),
            "{envelope:#}"
        );
        assert!(d["hint"].is_string(), "{envelope:#}");
        let (_, said) = gate_in_process(&f, "rev", handle);
        assert_eq!(said[0].0, "node.not_found", "{said:?}");
        assert_eq!(said[0].1, format!("no node matches {named} {places}"));
    }
    let (_, envelope) = f.run("rev", &["entry", "gate", "markerhandle7"]);
    assert!(
        !envelope["diagnostics"]
            .to_string()
            .contains("markerhandle7"),
        "{envelope:#}"
    );
    // With no graph ref or graph checkout recorded, this checkout is the one
    // place there is, and the miss names it.
    f.git(&["config", "--unset", &format!("mdkg.graph.{GRAPH}.worktree")]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NOWHERE]);
    assert_eq!(code, 3, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["message"],
        format!(
            "no node matches {NOWHERE} in this checkout, which holds the room's graph \
             (no graph ref or graph checkout is recorded)"
        ),
        "{envelope:#}"
    );
}

/// With no store (missing) or a readable one, the item is offered. When the
/// review ledger exists but can't be read, the assigning reads (`goal next`,
/// `next`, and the kernel call the host's dispatch makes) offer nothing and
/// pass every item over as `review history unreadable`, with a
/// `goal.ledger_unreadable` warning, while the display reads (`graph ready`,
/// `goal current`) still show the item, with the same warning marking it
/// unverified. Once the ledger reads again, the item is offered as before.
/// The CLI's and the in-process kernel call's answers are the same.
#[test]
fn an_unreadable_review_ledger_holds_every_item_from_assigning_reads() {
    let f = Fixture::new("Body.\n");
    let goal = scoped_goal(&f, &[NODE]);
    // No store yet (missing): offered, as before the ledger existed, and
    // the read made none.
    let store = mdkg_coord_sqlite::git::store_path(&f.repo).expect("store path");
    let (code, envelope) = f.run("wrk", &["goal", "next", goal]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["node"]["id"], NODE,
        "missing: {envelope:#}"
    );
    assert!(!store.exists(), "the read made no store");
    assert!(
        !diagnostic_codes(&envelope)
            .iter()
            .any(|c| c == "goal.ledger_unreadable"),
        "{envelope:#}"
    );
    // A readable store: offered.
    drop(mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store"));
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert_eq!(data["node"]["id"], NODE, "readable: offered {data:#}");
    let sql = |q: &str| {
        rusqlite::Connection::open(&store)
            .expect("store")
            .execute_batch(q)
            .expect(q)
    };
    // A review row whose data is binary JSON, not text: the store opens and the leases
    // read, but the review rounds don't.
    sql(
        "INSERT INTO entries (node_uuid, entry_id, kind, state, title, data, opened_ms, updated_ms) \
             VALUES ('0192f3a4-0000-7000-8000-00000000c118', 'V1', 'review', 'requested', 'r', jsonb('{}'), 0, 0)",
    );
    let held = json!([{"id": NODE, "reason": "review history unreadable"}]);
    let (code, envelope) = f.run("wrk", &["goal", "next", goal]);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(envelope["data"]["node"].is_null(), "{envelope:#}");
    assert_eq!(envelope["data"]["passed_over"], held, "{envelope:#}");
    let codes = diagnostic_codes(&envelope);
    assert!(
        codes.iter().any(|c| c == "goal.ledger_unreadable"),
        "{envelope:#}"
    );
    // The kernel call the host's dispatch makes answers the same.
    let (data, in_process) = goal_next_in_process(&f, "wrk", goal);
    assert_eq!(data, envelope["data"], "in-process parity");
    assert_eq!(in_process, codes, "in-process parity");
    // `next` hands work out too.
    let (code, envelope) = f.run("wrk", &["next"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(envelope["data"]["node"].is_null(), "{envelope:#}");
    assert!(
        diagnostic_codes(&envelope)
            .iter()
            .any(|c| c == "goal.ledger_unreadable"),
        "{envelope:#}"
    );
    // The display reads show it, unverified.
    let (code, envelope) = f.run("wrk", &["graph", "ready"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["nodes"][0]["id"], NODE, "{envelope:#}");
    assert!(
        envelope["data"].get("passed_over").is_none(),
        "{envelope:#}"
    );
    assert!(
        diagnostic_codes(&envelope)
            .iter()
            .any(|c| c == "goal.ledger_unreadable"),
        "{envelope:#}"
    );
    let (code, envelope) = f.run("wrk", &["goal", "current"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(
        diagnostic_codes(&envelope)
            .iter()
            .any(|c| c == "goal.ledger_unreadable"),
        "{envelope:#}"
    );
    // Readable again: offered, with no warning.
    sql("DELETE FROM entries WHERE node_uuid = '0192f3a4-0000-7000-8000-00000000c118'");
    let (code, envelope) = f.run("wrk", &["goal", "next", goal]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["node"]["id"], NODE, "{envelope:#}");
    assert!(
        !diagnostic_codes(&envelope)
            .iter()
            .any(|c| c == "goal.ledger_unreadable"),
        "{envelope:#}"
    );
    let (data, _) = goal_next_in_process(&f, "wrk", goal);
    assert_eq!(data, envelope["data"], "in-process parity");
    // A completed round whose data SQLite's JSON takes (JSON5) but that isn't
    // JSON: its head can't be read, so nothing is offered.
    sql(
        "INSERT INTO entries (node_uuid, entry_id, kind, state, title, data, opened_ms, updated_ms) \
             VALUES ('0192f3a4-0000-7000-8000-00000000c118', 'V1', 'review', 'closed', 'r', \
             '{range: {sha: ''abc''}, request: ''r1''}', 0, 0)",
    );
    let (code, envelope) = f.run("wrk", &["goal", "next", goal]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["passed_over"], held, "{envelope:#}");
    // The store file is cut to nothing, with no log to recover: the reads
    // never make it again; the assigning ones fail with the store's error and
    // still answer in the hold shape, every item held; the display ones show
    // it, warned.
    fs::write(&store, b"").expect("truncate");
    for end in ["-wal", "-shm"] {
        let mut side = store.clone().into_os_string();
        side.push(end);
        fs::remove_file(side).ok();
    }
    let (code, envelope) = f.run("wrk", &["goal", "next", goal]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(envelope["ok"], false, "{envelope:#}");
    assert!(envelope["data"]["node"].is_null(), "{envelope:#}");
    assert_eq!(envelope["data"]["passed_over"], held, "{envelope:#}");
    let codes = diagnostic_codes(&envelope);
    assert_eq!(codes[0], "coord.store_failed", "{envelope:#}");
    assert!(
        codes.iter().any(|c| c == "goal.ledger_unreadable"),
        "{envelope:#}"
    );
    let (data, in_process) = goal_next_in_process(&f, "wrk", goal);
    assert_eq!(data, envelope["data"], "in-process parity");
    assert_eq!(in_process, codes, "in-process parity");
    let (code, envelope) = f.run("wrk", &["next"]);
    assert_ne!(code, 0, "{envelope:#}");
    assert!(envelope["data"]["node"].is_null(), "{envelope:#}");
    assert_eq!(envelope["data"]["passed_over"], held, "{envelope:#}");
    assert_eq!(
        diagnostic_codes(&envelope)[0],
        "coord.store_failed",
        "{envelope:#}"
    );
    let (code, envelope) = f.run("wrk", &["graph", "ready"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["nodes"][0]["id"], NODE, "{envelope:#}");
    assert!(
        diagnostic_codes(&envelope)
            .iter()
            .any(|c| c == "goal.ledger_unreadable"),
        "{envelope:#}"
    );
    assert_eq!(
        fs::metadata(&store).expect("store").len(),
        0,
        "no read made the store again"
    );
}

/// An archived, folded or superseded task (a withdrawing tag) is never
/// offered by `goal next` or `next` whatever its status; `goal next` passes
/// it over with the reason and the command that reopens it. Running that
/// command (a batch that takes the tags off) reopens it, and it's offered
/// again.
#[test]
fn an_archived_folded_or_superseded_task_is_offered_only_once_reopened() {
    let f = Fixture::new("Body.\n");
    let tasks = [
        (
            "task-0192f3a4-0000-7000-8000-00000000c115",
            "process, archived-2026-11-16",
            "archived",
        ),
        (
            "task-0192f3a4-0000-7000-8000-00000000c116",
            "folded-into-672d",
            "folded",
        ),
        (
            "task-0192f3a4-0000-7000-8000-00000000c117",
            "superseded, later-follow-up",
            "superseded",
        ),
    ];
    for (i, (id, tags, _)) in tasks.iter().enumerate() {
        fs::write(
            f.repo.join(format!(".mdkg/work/task-withdrawn-{i}.md")),
            format!(
                "---\nid: {id}\ntype: task\ntitle: Withdrawn {i}\nstatus: backlog\n\
                 priority: 0\ntags: [{tags}]\n\
                 created: 2026-11-18T00:00:00.000Z\nupdated: 2026-11-18T00:00:00.000Z\n---\nOld.\n"
            ),
        )
        .expect("task");
    }
    f.write_node("done", "Body.\n");
    let ids: Vec<&str> = tasks.iter().map(|(id, _, _)| *id).collect();
    let goal = scoped_goal(&f, &ids);
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert!(data["node"].is_null(), "none offered: {data:#}");
    let passed = data["passed_over"].as_array().expect("passed over");
    assert_eq!(passed.len(), 3, "{data:#}");
    for (id, _, reason) in &tasks {
        let p = passed
            .iter()
            .find(|p| p["id"] == *id)
            .unwrap_or_else(|| panic!("{id}: {data:#}"));
        assert_eq!(p["reason"], *reason, "{data:#}");
        assert!(
            p["reopen"]
                .as_str()
                .is_some_and(|r| r.contains("batch --data-file -") && r.contains(id)),
            "{data:#}"
        );
    }
    let (code, envelope) = f.run("wrk", &["next"]);
    assert_eq!(code, 0, "{envelope:#}");
    let data = &envelope["data"];
    assert!(data["node"].is_null(), "next offers none: {data:#}");
    // It says what holds each, as `goal next` does.
    let held: Vec<&Value> = data["passed_over"]
        .as_array()
        .expect("held")
        .iter()
        .collect();
    assert_eq!(held.len(), 3, "{data:#}");
    assert!(held.iter().all(|p| p["reopen"].is_string()), "{data:#}");
    let none = envelope["diagnostics"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["code"] == "node.none_ready"))
        .cloned()
        .unwrap_or_else(|| panic!("{envelope:#}"));
    assert!(
        none["hint"].as_str().is_some_and(|h| h.contains("reopen")),
        "{none:#}"
    );
    // The in-process call answers the same.
    let (in_process, _) = goal_next_in_process(&f, "wrk", goal);
    assert_eq!(in_process, f.ok("wrk", &["goal", "next", goal]));
    // Reopen the archived one with the command `goal next` named.
    let reopen = passed
        .iter()
        .find(|p| p["id"] == tasks[0].0)
        .and_then(|p| p["reopen"].as_str())
        .expect("reopen")
        .to_owned();
    // Run as printed, by the shell, with this build in `mdkg`'s place.
    let (head, _) = reopen
        .rsplit_once(" | mdkg ")
        .unwrap_or_else(|| panic!("{reopen}"));
    let out = f
        .env(&mut Command::new("/bin/sh"))
        .args([
            "-c",
            &format!("{head} | \"$0\" --root \"$1\" --as wrk batch --data-file - --json"),
            env!("CARGO_BIN_EXE_mdkg"),
            f.repo.to_str().expect("repo"),
        ])
        .output()
        .expect("sh");
    assert!(
        out.status.success(),
        "{reopen}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let node = fs::read_to_string(f.repo.join(".mdkg/work/task-withdrawn-0.md")).expect("node");
    assert!(node.contains("tags: [process]\n"), "{node}");
    f.follow_main();
    let data = f.ok("wrk", &["goal", "next", goal]);
    assert_eq!(data["node"]["id"], tasks[0].0, "reopened: {data:#}");
    assert_eq!(
        data["passed_over"].as_array().map(Vec::len),
        Some(2),
        "{data:#}"
    );
    let data = f.ok("wrk", &["next"]);
    assert_eq!(data["node"]["id"], tasks[0].0, "{data:#}");
}

/// The gate's `not_covered` failure's uncovered commits, each
/// `(commit, why)`.
fn uncovered(envelope: &Value) -> Vec<(String, String)> {
    envelope["data"]["failures"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["reason"] == "not_covered")
        .flat_map(|f| {
            f["data"]["uncovered"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .map(|u| {
            (
                u["commit"].as_str().unwrap_or_default().to_string(),
                u["why"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

impl Fixture {
    /// Runs `git args`, which may fail (a merge that conflicts).
    fn git_may_fail(&self, args: &[&str]) -> bool {
        self.env(&mut Command::new("git"))
            .args(args)
            .output()
            .expect("git")
            .status
            .success()
    }

    /// `entry landing NODE` (the registered read op), its data.
    fn landing(&self) -> Value {
        self.ok("rev", &["entry", "landing", NODE])
    }
}

/// `entry landing`'s uncovered commits, each `(commit, why)`.
fn landing_uncovered(data: &Value) -> Vec<(String, String)> {
    data["uncovered"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|u| {
            (
                u["commit"].as_str().unwrap_or_default().to_string(),
                u["why"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

#[test]
fn gate_cites_the_mail_sequences_and_effective_ranges_of_its_used_rounds() {
    let f = Fixture::new("Body.\n");
    f.add_other_node();
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    let reviewed = f.commit_reviewed("src/a.rs", "reviewed\n");
    let range = format!("{base}..{reviewed}");
    let (code, first) = f.request(&range, &[]);
    assert_eq!(code, 0, "{first:#}");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--severity",
            "info",
            "--title",
            "Optional follow-up",
        ],
    );
    f.ok(
        "rev",
        &[
            "entry",
            "complete",
            NODE,
            "V1",
            "--range",
            &range,
            "--verdict",
            "findings",
        ],
    );
    let head = f.commit_reviewed("src/a.rs", "verified\n");
    let (code, second) = f.request(&format!("{base}..{head}"), &["--verify"]);
    assert_eq!(code, 0, "{second:#}");
    complete_clean(&f, "V2", &base, &head);
    f.ok("rev", &["entry", "outdated", NODE, "F1"]);
    // The landing also brings work covered by a different node's round.
    let covered = f.commit("src/other.rs", "reviewed on another task\n");
    f.other_round(&head, &covered, "o1", Some("clean"));
    // A closed round on a different head never covered anything at our landing.
    f.git(&["checkout", "-qb", "other", &base]);
    let other = f.commit("src/b.rs", "different line\n");
    f.open_round_for(&base, &other, "m3", &["rev"]);
    complete_clean(&f, "V3", &base, &other);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);

    let gate = f.ok("rev", &["entry", "gate", NODE]);
    let first_seq = first["data"]["message"]["seq"].as_u64().expect("mail seq");
    let second_seq = second["data"]["message"]["seq"].as_u64().expect("mail seq");
    assert_eq!(gate["final_round"], "V2", "{gate:#}");
    assert_eq!(
        gate["rounds"],
        json!([
            {"node": NODE, "round": "V1", "seq": first_seq, "base": base, "head": reviewed, "verdict": "findings"},
            {"node": NODE, "round": "V2", "seq": second_seq, "base": reviewed, "head": head, "verdict": "clean"},
            {"node": OTHER, "round": "V1", "seq": null, "base": head, "head": covered, "verdict": "clean"}
        ]),
        "{gate:#}"
    );
    assert!(gate.get("receipts").is_none(), "{gate:#}");

    // The ledger keeps the round's UUID when the node's type changes.
    let retyped = NODE.replacen("task-", "bug-", 1);
    let file = fs::read_to_string(f.repo.join(NODE_PATH)).expect("node");
    let file = file
        .replace(NODE, &retyped)
        .replace("type: task", "type: bug");
    f.commit(NODE_PATH, &file);
    // On the room's graph too, which the gate reads the node on first.
    f.commit_graph(NODE_PATH, &file);
    let gate = f.ok("rev", &["entry", "gate", &retyped]);
    assert_eq!(gate["final_round"], "V2");
    assert_eq!(gate["rounds"][1]["node"], retyped);
}

/// A no-ff landing of the reviewed head passes and names its landing, and
/// `entry landing` answers what the gate's condition 2 judged. Anything else
/// the landing's merged side brought fails as residue, whatever its message
/// says: an unreviewed commit of the lane after its final round, trailered or
/// not, a branch the lane merged in that no review holds, even through an
/// `-s ours` merge that threw it away, the lane's evil merge of main, its
/// `-s ours` merge of advanced main, and a criss-cross merge, never clean.
/// The lane's clean merge of main passes. A landed wave receipt listing them
/// covers none.
#[test]
fn a_landing_brings_only_reviewed_work() {
    for plant in [
        "none",
        "commit",
        "nested",
        "ours",
        "clean",
        "evil",
        "ours_main",
        "criss",
    ] {
        let f = Fixture::new("Body.\n");
        let (_, x1) = f.reviewed_lane();
        let mut want = Vec::new();
        let head = |f: &Fixture| f.git(&["rev-parse", "HEAD"]);
        match plant {
            "commit" | "untrailered" => {
                let message = if plant == "commit" {
                    format!("a: more\n\nTask: {NODE}\n")
                } else {
                    "a: more\n".to_string()
                };
                let c = f.commit_message(Some(("src/c.rs", "unreviewed\n")), &message);
                want.push((c, "residue"));
            }
            "nested" | "ours" => {
                f.git(&["checkout", "-qb", "side", &x1]);
                let c = f.commit("src/c.rs", "a side branch\n");
                f.git(&["checkout", "-q", "lane"]);
                let mut args = vec!["merge", "-q", "--no-ff", "--no-edit"];
                if plant == "ours" {
                    args.extend(["-s", "ours"]);
                }
                args.push("side");
                f.git(&args);
                want.push((c, "residue"));
                if plant == "ours" {
                    // Dropped the side's change: never a clean remerge.
                    want.push((head(&f), "residue"));
                }
            }
            "clean" | "evil" | "ours_main" => {
                f.git(&["checkout", "-q", "main"]);
                f.commit("docs/m.md", "main moved on\n");
                f.git(&["checkout", "-q", "lane"]);
                match plant {
                    "clean" => f.git(&["merge", "-q", "--no-ff", "--no-edit", "main"]),
                    "ours_main" => {
                        f.git(&["merge", "-q", "--no-ff", "--no-edit", "-s", "ours", "main"])
                    }
                    _ => {
                        f.git(&["merge", "-q", "--no-ff", "--no-commit", "main"]);
                        fs::write(f.repo.join("src/e.rs"), "added in the merge\n").expect("e");
                        f.git(&["add", "src/e.rs"]);
                        f.git(&["commit", "-q", "--no-edit"])
                    }
                };
                if plant != "clean" {
                    want.push((head(&f), "residue"));
                }
            }
            "criss" => {
                // x1 and main's m1 each merged into the other's line, then
                // one more commit: the lane's last merge has two bases.
                f.git(&["checkout", "-q", "main"]);
                let m1 = f.commit("docs/m.md", "main moved on\n");
                f.git(&["checkout", "-qb", "q", &m1]);
                f.git(&["merge", "-q", "--no-ff", "--no-edit", &x1]);
                let q3 = f.commit("src/q.rs", "on q\n");
                f.git(&["checkout", "-q", "lane"]);
                f.git(&["merge", "-q", "--no-ff", "--no-edit", &m1]);
                f.git(&["merge", "-q", "--no-ff", "--no-edit", "q"]);
                want.push((q3, "residue"));
                want.push((head(&f), "residue"));
            }
            _ => {}
        }
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
        let merge = head(&f);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        let landing = f.landing();
        assert_eq!(landing["landings"][0]["merge"], merge, "{landing:#}");
        assert_eq!(landing_uncovered(&landing), uncovered(&envelope));
        if want.is_empty() {
            assert_eq!(code, 0, "{plant}: {envelope:#}");
            assert_eq!(landing["ok"], true, "{landing:#}");
            assert_eq!(
                envelope["data"]["landings"][0]["merge"], merge,
                "{envelope:#}"
            );
            continue;
        }
        assert_eq!(code, 2, "{plant}: {envelope:#}");
        let mut got = uncovered(&envelope);
        got.sort();
        let mut want: Vec<(String, String)> =
            want.into_iter().map(|(c, w)| (c, w.to_string())).collect();
        want.sort();
        assert_eq!(got, want, "{plant}: {envelope:#}");
        let failure = &envelope["data"]["failures"][0];
        assert_eq!(failure["residual"], false, "{envelope:#}");
        assert_eq!(failure["data"]["landings"][0]["merge"], merge);
        // A landed wave receipt listing them covers no residue.
        let first = failure["data"]["landings"][0]["first"]
            .as_str()
            .expect("first")
            .to_string();
        let listed: Vec<&str> = want.iter().map(|(c, _)| c.as_str()).collect();
        f.receipt("w1", &first, &merge, &listed);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 2, "{plant}, listed: {envelope:#}");
        let mut got = uncovered(&envelope);
        got.sort();
        assert_eq!(got, want, "{plant}, listed: {envelope:#}");
    }
}

/// A wrapper merge on main is followed to the wave's merge of the reviewed
/// head only when a landed receipt's head is the wrapper's merged side.
/// Without one the wrapper is the landing, so an adopting branch's own commit
/// is residue and the wrapper's hand resolution is judged; with the receipt,
/// the wave's merge is the landing and its own line is the wave's.
#[test]
fn a_wrapper_merge_lands_through_a_receipt_only() {
    for plant in ["adopt", "evil", "wave"] {
        let f = Fixture::new("Body.\n");
        f.reviewed_lane();
        f.git(&["checkout", "-q", "main"]);
        let start = f.git(&["rev-parse", "HEAD"]);
        let branch = if plant == "wave" { "wave" } else { "adopt" };
        f.git(&["checkout", "-qb", branch]);
        let own = match plant {
            "adopt" => Some(f.commit("src/e.rs", "the adopter's own\n")),
            _ => None,
        };
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
        let inner = f.git(&["rev-parse", "HEAD"]);
        let regen = (plant == "wave").then(|| f.commit("src/regen.rs", "the wave's own\n"));
        let wave_head = f.git(&["rev-parse", "HEAD"]);
        f.git(&["checkout", "-q", "main"]);
        f.commit("docs/m.md", "main moved on\n");
        if plant == "evil" {
            f.git(&["merge", "-q", "--no-ff", "--no-commit", branch]);
            fs::write(f.repo.join("src/f.rs"), "added by the wrapper\n").expect("f");
            f.git(&["add", "src/f.rs"]);
            f.git(&["commit", "-q", "--no-edit"]);
        } else {
            f.git(&["merge", "-q", "--no-ff", "--no-edit", branch]);
        }
        let wrapper = f.git(&["rev-parse", "HEAD"]);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 2, "{plant}: {envelope:#}");
        assert_eq!(
            envelope["data"]["failures"][0]["data"]["landings"][0]["merge"], wrapper,
            "{plant}: {envelope:#}"
        );
        let want = match plant {
            "adopt" => vec![(own.clone().expect("own"), "residue".to_string())],
            "evil" => vec![(wrapper.clone(), "resolution".to_string())],
            _ => vec![(regen.clone().expect("regen"), "residue".to_string())],
        };
        assert_eq!(uncovered(&envelope), want, "{plant}: {envelope:#}");
        if plant == "wave" {
            let receipt = f.receipt("w1", &start, &wave_head, &[]);
            let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
            assert_eq!(code, 0, "{envelope:#}");
            assert_eq!(envelope["data"]["landings"][0]["merge"], inner);
            assert_eq!(
                envelope["data"]["receipts"],
                json!([{"wave": "w1", "seq": receipt["seq"], "base": start, "head": wave_head, "verdict": "landed"}]),
                "{envelope:#}"
            );
        }
    }
}

/// A landing merge that changed what a clean merge of its parents gives (an
/// evil merge) fails on its resolution until a recorded wave receipt holds
/// it. The file that resolution added is a landed path: a later direct main
/// edit of it is `main_unattributed`.
#[test]
fn a_hand_resolved_landing_needs_a_receipt() {
    let f = Fixture::new("Body.\n");
    f.reviewed_lane();
    f.git(&["checkout", "-q", "main"]);
    let first = f.git(&["rev-parse", "HEAD"]);
    f.git(&["merge", "-q", "--no-ff", "--no-commit", "lane"]);
    fs::write(f.repo.join("src/d.rs"), "added in the merge\n").expect("write");
    f.git(&["add", "src/d.rs"]);
    f.git(&["commit", "-q", "--no-edit"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(merge.clone(), "resolution".to_string())],
        "{envelope:#}"
    );
    assert_eq!(
        envelope["data"]["failures"][0]["data"]["uncovered"][0]["paths"],
        json!(["src/d.rs"]),
        "{envelope:#}"
    );
    let receipt = f.receipt("1", &first, &merge, &[]);
    f.receipt("2", &first, &merge, &[]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["receipts"],
        json!([{"wave": "1", "seq": receipt["seq"], "base": first, "head": merge, "verdict": "landed"}]),
        "{envelope:#}"
    );
    // This fixture opened the round directly, with no request in the mail store.
    assert_eq!(envelope["data"]["rounds"][0]["round"], "V1");
    assert_eq!(envelope["data"]["rounds"][0].get("seq"), Some(&Value::Null));
    let edit = f.commit("src/d.rs", "edited on main\n");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(edit, "main_unattributed".to_string())],
        "{envelope:#}"
    );
}

/// A reviewed head on main's own first-parent line is no landing. With no
/// walk to it from a round anchored on main (this fixture's rounds anchor
/// "first"), nothing bounds what a fast-forward brought: one to the reviewed
/// head fails closed as `linear_landing`, and so does one past it, with a
/// note and a hint that name the remedy. A round reviewing a main commit
/// after a no-ff landing is judged too, as a fast-forward of its own head: it
/// passes when its walk is anchored on main, as a review request from a main
/// commit anchors it, and only the merge is a landing.
#[test]
fn an_unanchored_fast_forward_fails_closed() {
    for past in [false, true] {
        let f = Fixture::new("Body.\n");
        let (_, x1) = f.reviewed_lane();
        if past {
            f.commit_message(
                Some(("src/c.rs", "unreviewed\n")),
                &format!("a: more\n\nTask: {NODE}\n"),
            );
        }
        f.git(&["checkout", "-q", "main"]);
        f.git(&["merge", "-q", "--ff-only", "lane"]);
        let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
        assert_eq!(code, 2, "{envelope:#}");
        assert_eq!(
            uncovered(&envelope),
            vec![(x1.clone(), "linear_landing".to_string())],
            "{envelope:#}"
        );
        assert!(envelope["data"].get("landings").is_none(), "{envelope:#}");
        let failure = &envelope["data"]["failures"][0];
        assert_eq!(failure["residual"], false, "{envelope:#}");
        assert!(
            failure["data"]["uncovered"][0]["note"]
                .as_str()
                .is_some_and(|n| n.contains("anchored on main")),
            "an empty path list says why: {envelope:#}"
        );
        assert!(
            failure["hint"]
                .as_str()
                .is_some_and(|h| h.contains("land the reviewed head with a merge (`--no-ff`)")),
            "{envelope:#}"
        );
    }
    let f = Fixture::new("Body.\n");
    let (_, x1) = f.reviewed_lane();
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let v = f.commit("docs/verify.md", "verified on main\n");
    let (code, envelope) = f.request(&format!("{x1}..{v}"), &["--id", "rr-v"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["round"]["anchored"], "main",
        "{envelope:#}"
    );
    complete_clean(&f, "V2", &x1, &v);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["landings"],
        json!([{
            "merge": merge,
            "first": f.git(&["rev-parse", &format!("{merge}^1")]),
            "side": f.git(&["rev-parse", &format!("{merge}^2")]),
        }])
    );
}

/// NODE's lane from main's tip, reviewed clean in V1 through a review
/// request, so the round anchors on main: returns the base and x1, with
/// the lane checked out at x1.
fn anchored_lane(f: &Fixture) -> (String, String) {
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit_reviewed("src/a.rs", "reviewed\n");
    let (code, envelope) = f.request(&format!("{base}..{x1}"), &["--id", "rr-1"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["round"]["anchored"], "main",
        "{envelope:#}"
    );
    complete_clean(f, "V1", &base, &x1);
    (base, x1)
}

/// A fast-forward of a walk whose first round is anchored on main is judged
/// from that round's base. The reviewed head H passes before it lands
/// (`--at H`). The lane then merges another task's branch cleanly on top of H
/// (M, first parent H), and main fast-forwards from the base straight to M.
/// The other task's commit O came in by M with no review, so the gate fails
/// it as `residue` (a merge after H has its side checked, as a `--no-ff`
/// landing of M would); once OTHER's clean round covers O, the gate passes
/// with no landing recorded, and still does after a graph write. An
/// unreviewed code commit on main after H then fails as `fast_forward`, which
/// no residual takes, and `done`'s refusal says the head was judged from its
/// walk's main base.
#[test]
fn an_anchored_fast_forward_passes_and_a_later_unreviewed_commit_fails() {
    let f = Fixture::new("Body.\n");
    f.add_other_node();
    let (base, x1) = anchored_lane(&f);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE, "--at", &x1]);
    assert_eq!(code, 0, "{envelope:#}");
    f.git(&["checkout", "-qb", "other", &base]);
    let o = f.commit("src/other.rs", "another task\n");
    f.git(&["checkout", "-q", "lane"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "other"]);
    let m = f.git(&["rev-parse", "HEAD"]);
    assert_eq!(f.git(&["rev-parse", "HEAD^1"]), x1);
    f.git(&["checkout", "-q", "main"]);
    assert_eq!(f.git(&["rev-parse", "HEAD"]), base);
    f.git(&["merge", "-q", "--ff-only", &m]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(o.clone(), "residue".to_string())],
        "{envelope:#}"
    );
    f.git(&["checkout", "-q", "--detach", &o]);
    f.other_round(&base, &o, "o1", Some("clean"));
    f.git(&["checkout", "-q", "main"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(envelope["data"].get("landings").is_none(), "{envelope:#}");
    assert_eq!(envelope["data"]["final_round"], "V1", "{envelope:#}");
    let config = f.repo.join(".mdkg/config.json");
    let mut value: Value =
        serde_json::from_str(&fs::read_to_string(&config).expect("config")).expect("json");
    value["coordination"] = json!({"messages": {"ack_grace_days": 5}});
    fs::write(&config, value.to_string()).expect("config");
    f.git(&["add", ".mdkg/config.json"]);
    f.git(&["commit", "-qm", "mdkg: config set"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    let edit = f.commit("src/z.rs", "unreviewed on main\n");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(edit, "fast_forward".to_string())],
        "{envelope:#}"
    );
    let failure = &envelope["data"]["failures"][0];
    assert_eq!(failure["residual"], false, "{envelope:#}");
    assert_eq!(
        failure["data"]["paths"],
        json!(["src/z.rs"]),
        "{envelope:#}"
    );
    let (code, envelope) = f.run("orchestrator", &["done", NODE]);
    assert_ne!(code, 0, "{envelope:#}");
    let error = &envelope["diagnostics"][0];
    assert_eq!(error["code"], "entry.gate_failed", "{envelope:#}");
    let judged = format!(
        "the reviewed head {} reached HEAD by a fast-forward, judged from its walk's main base",
        &x1[..12]
    );
    assert!(
        error["hint"]
            .as_str()
            .is_some_and(|h| h.starts_with(&judged)),
        "{envelope:#}"
    );
}

/// With real git: after the reviewed head H fast-forwarded, octopus M merges
/// H, A (the task's other reviewed head, V2) and U, which nothing reviewed,
/// all with H's tree. M lands A, and the gate once judged M as A's two-parent
/// merge alone and passed. Now U fails as `residue`; once OTHER's clean round
/// covers U the gate passes, M's tree being each parent's.
#[test]
fn an_octopus_after_a_fast_forward_judges_every_side() {
    let f = Fixture::new("Body.\n");
    f.add_other_node();
    let (base, h) = anchored_lane(&f);
    f.git(&["checkout", "-qb", "twin", &base]);
    let a = f.commit_message(
        Some(("src/a.rs", "reviewed\n")),
        &format!("a: the twin\n\nTask: {NODE}"),
    );
    let (code, envelope) = f.request(&format!("{base}..{a}"), &["--id", "rr-2"]);
    assert_eq!(code, 0, "{envelope:#}");
    complete_clean(&f, "V2", &base, &a);
    f.git(&["checkout", "-qb", "unreviewed", &base]);
    let u = f.commit_message(Some(("src/a.rs", "reviewed\n")), "a: unreviewed\n");
    f.git(&["checkout", "-q", "lane"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "twin", "unreviewed"]);
    let m = f.git(&["rev-parse", "HEAD"]);
    assert_eq!(
        f.git(&["rev-list", "--parents", "-n1", &m]),
        format!("{m} {h} {a} {u}")
    );
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--ff-only", &m]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(u.clone(), "residue".to_string())],
        "{envelope:#}"
    );
    f.git(&["checkout", "-q", "--detach", &u]);
    f.other_round(&base, &u, "o1", Some("clean"));
    f.git(&["checkout", "-q", "main"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["landings"],
        json!([{"merge": m, "first": h, "side": a}]),
        "{envelope:#}"
    );
}

/// Through main's real reflog: V1 opened over b0..x1 while main held b0
/// (anchored on main). Main then went back to the base and fast-forwarded to
/// x1, bringing b0 again with no review of it: the tip x1 arrived on, read
/// from main's reflog, doesn't hold b0, so the gate fails closed (an earlier
/// build passed it).
#[test]
fn a_fast_forward_from_a_tip_without_the_main_base_fails_closed() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let b0 = f.commit("src/b0.rs", "on main, then dropped\n");
    f.git(&["checkout", "-qb", "lane"]);
    let x1 = f.commit_reviewed("src/a.rs", "reviewed\n");
    let (code, envelope) = f.request(&format!("{b0}..{x1}"), &["--id", "rr-1"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["round"]["anchored"], "main",
        "{envelope:#}"
    );
    complete_clean(&f, "V1", &b0, &x1);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["reset", "-q", "--hard", &base]);
    f.git(&["merge", "-q", "--ff-only", "lane"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(x1, "linear_landing".to_string())],
        "{envelope:#}"
    );
    let note = &envelope["data"]["failures"][0]["data"]["uncovered"][0]["note"];
    assert!(
        note.as_str()
            .is_some_and(|n| n.contains(&base[..12]) && n.contains("main base")),
        "{envelope:#}"
    );
}

/// An octopus merge a landing brought, whose tree matches every parent, is
/// never a clean remerge, and with no path to name its note says why (an
/// earlier build gave it empty paths and no note).
#[test]
fn an_uncovered_octopus_merge_says_why_it_names_no_paths() {
    let f = Fixture::new("Body.\n");
    let (_, x1) = f.reviewed_lane();
    for b in ["b1", "b2"] {
        f.git(&["checkout", "-qb", b, &x1]);
        f.commit_message(None, b);
    }
    f.git(&["checkout", "-q", "lane"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "b1", "b2"]);
    let octopus = f.git(&["rev-parse", "HEAD"]);
    assert_eq!(
        f.git(&["show", "-s", "--format=%P", "HEAD"])
            .split(' ')
            .count(),
        3
    );
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(octopus, "residue".to_string())],
        "{envelope:#}"
    );
    let entry = &envelope["data"]["failures"][0]["data"]["uncovered"][0];
    assert_eq!(entry["paths"], json!([]), "{envelope:#}");
    assert!(
        entry["note"]
            .as_str()
            .is_some_and(|n| n.contains("octopus")),
        "{envelope:#}"
    );
}

/// An unreviewed commit between the main base and the head leaves a gap no
/// walk crosses: V1's own fast-forward names it as `fast_forward`, and the
/// later round, which anchors nothing, fails closed as `linear_landing`.
#[test]
fn an_unreviewed_commit_inside_a_fast_forward_fails_closed() {
    let f = Fixture::new("Body.\n");
    let (_, _x1) = anchored_lane(&f);
    let u = f.commit("src/u.rs", "unreviewed\n");
    let x2 = f.commit_reviewed("src/b.rs", "reviewed in V2\n");
    let (code, envelope) = f.request(&format!("{u}..{x2}"), &["--id", "rr-2"]);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(
        envelope["data"]["round"]["anchored"].is_null(),
        "{envelope:#}"
    );
    complete_clean(&f, "V2", &u, &x2);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--ff-only", "lane"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![
            (u, "fast_forward".to_string()),
            (x2, "linear_landing".to_string())
        ],
        "{envelope:#}"
    );
    assert_eq!(envelope["data"]["failures"][0]["residual"], false);
}

/// After the landing, a commit on main's first-parent line that changes a
/// path the task landed is covered only by a landed receipt that holds it (a
/// wave fix with no `Wave-fix` line on a receipted line), a graph write (a
/// later config change) or a clean merge (another task's landing, or the
/// lane's own later merge). Any other is `main_unattributed`, which a walk
/// residual may accept: a direct main edit, even one another task's clean
/// round holds, or one an unreceipted wave made. One that changes another
/// path is not the task's to judge.
#[test]
fn a_main_edit_of_a_landed_path_needs_a_receipt() {
    let f = Fixture::new("Body.\n");
    f.add_other_node();
    f.merged_reviewed_lane();
    let landed = f.git(&["rev-parse", "HEAD"]);
    f.commit("docs/other.md", "not the task's\n");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    let edit = f.commit_message(Some(("src/a.rs", "rewritten on main\n")), "a: fix\n");
    // Another task's clean round holding it is no main-line cover.
    f.other_round(&landed, &edit, "o1", Some("clean"));
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(edit.clone(), "main_unattributed".to_string())],
        "{envelope:#}"
    );
    assert_eq!(envelope["data"]["failures"][0]["residual"], true);
    f.receipt("1", &landed, &edit, &[]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
}

/// A graph write of a landed path (a config change, as `config set` commits
/// it) passes, and the same change with a code path in it doesn't; a clean
/// later merge passes, the lane's own later commit included (main's writers
/// are trusted: the stricter receipt rule is another check's).
#[test]
fn a_main_line_graph_write_or_clean_merge_passes() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let config = f.repo.join(".mdkg/config.json");
    let mut value: Value =
        serde_json::from_str(&fs::read_to_string(&config).expect("config")).expect("json");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    value["coordination"] = json!({"messages": {"ack_grace_days": 3}});
    fs::write(&config, value.to_string()).expect("config");
    f.git(&["add", ".mdkg/config.json"]);
    let x1 = f.commit("src/a.rs", "reviewed\n");
    f.open_round_for(&base, &x1, "m1", &["rev"]);
    complete_clean(&f, "V1", &base, &x1);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    value["coordination"] = json!({"messages": {"ack_grace_days": 5}});
    fs::write(&config, value.to_string()).expect("config");
    f.git(&["add", ".mdkg/config.json"]);
    f.git(&[
        "commit",
        "-qm",
        "mdkg: config set coordination.messages.ack_grace_days",
    ]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    // The lane's later commit, landed by a clean merge.
    f.git(&["checkout", "-q", "lane"]);
    f.commit("src/a.rs", "reviewed, then more\n");
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "{envelope:#}");
    // A config change with a code path in it is no graph write.
    value["coordination"] = json!({"messages": {"ack_grace_days": 7}});
    fs::write(&config, value.to_string()).expect("config");
    fs::write(f.repo.join("src/a.rs"), "and on main\n").expect("a");
    f.git(&["add", ".mdkg/config.json", "src/a.rs"]);
    f.git(&["commit", "-qm", "mixed"]);
    let mixed = f.git(&["rev-parse", "HEAD"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(mixed, "main_unattributed".to_string())],
        "{envelope:#}"
    );
}

/// A verified fix path the lane's later merge resolved by hand to the side's
/// version touched it, though the merge equals that side there, so the
/// verification needs a re-verify even when a later review covers the merge.
#[test]
fn a_merge_resolving_a_fix_path_to_the_side_needs_a_reverify() {
    let f = Fixture::new("Body.\n");
    f.git(&["checkout", "-qb", "lane"]);
    let fix = f.reviewed_fix();
    f.git(&["checkout", "-q", "main"]);
    f.commit("src/lib.rs", "main's version\n");
    f.git(&["checkout", "-q", "lane"]);
    assert!(
        !f.git_may_fail(&["merge", "-q", "--no-edit", "main"]),
        "a conflict"
    );
    f.git(&["checkout", "--theirs", "src/lib.rs"]);
    f.git(&["add", "src/lib.rs"]);
    f.git(&["commit", "-q", "--no-edit"]);
    let resolved = f.git(&["rev-parse", "HEAD"]);
    f.open_round_for(&fix, &resolved, "m2", &["rev"]);
    complete_clean(&f, "V2", &fix, &resolved);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let failure = &envelope["data"]["failures"][0];
    assert_eq!(failure["reason"], "needs_reverify", "{envelope:#}");
    assert_eq!(
        failure["data"]["paths"],
        json!(["src/lib.rs"]),
        "{envelope:#}"
    );
}

/// The settle record keeps the task's landings and the residue a walk
/// residual accepted (none here), each listed. A squash that drops a file the
/// receipted landing resolution added reads unsettled; one that keeps the
/// landing's every path reads done.
#[test]
fn a_squash_missing_a_landed_file_reads_unsettled() {
    let f = Fixture::new("Body.\n");
    let start = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    f.reviewed_fix();
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-commit", "lane"]);
    fs::write(f.repo.join("src/d.rs"), "added in the merge\n").expect("write");
    f.git(&["add", "src/d.rs"]);
    f.git(&["commit", "-q", "--no-edit"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    f.receipt("1", &start, &merge, &[]);
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["done", NODE]);
    assert_eq!(f.read_status(), (json!("done"), Value::Null));
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let record = store.ledger_settles(&node).expect("settles")[0].clone();
    drop(store);
    assert_eq!(record["landings"][0]["merge"], merge, "{record:#}");
    assert_eq!(record["residue"], json!([]), "{record:#}");
    for keep in [true, false] {
        let branch = if keep { "full" } else { "partial" };
        f.git(&["checkout", "-q", "-b", branch, &start]);
        f.git(&["checkout", "main", "--", "."]);
        if !keep {
            f.git(&["rm", "-qf", "src/d.rs"]);
        }
        f.git(&["commit", "-qm", "squashed"]);
        let want = if keep {
            (json!("done"), Value::Null)
        } else {
            (json!("done (unsettled)"), json!(false))
        };
        assert_eq!(f.read_status(), want, "{branch}");
        f.git(&["checkout", "-q", "main"]);
    }
}

/// The final round's base isn't the previous round's head (a stacked lane's
/// round based on its predecessor's head), so no anchored walk ends at it.
/// The landing check runs all the same: the lane's commit between the rounds,
/// which no round holds, is residue, the gate fails, and `done` is refused.
#[test]
fn a_final_round_off_every_walk_is_still_checked_on_its_landing() {
    let f = Fixture::new("Body.\n");
    f.reviewed_lane();
    let u = f.commit("src/u.rs", "unreviewed\n");
    let x2 = f.commit("src/b.rs", "reviewed in V2\n");
    f.open_round_for(&u, &x2, "m2", &["rev"]);
    complete_clean(&f, "V2", &u, &x2);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let landing = f.landing();
    assert_eq!(landing["ok"], false, "{landing:#}");
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(
        uncovered(&envelope),
        vec![(u.clone(), "residue".to_string())],
        "{envelope:#}"
    );
    assert_eq!(landing_uncovered(&landing), uncovered(&envelope));
    let failure = &envelope["data"]["failures"][0];
    assert_eq!(failure["data"]["base"], u.as_str(), "{envelope:#}");
    assert_eq!(failure["data"]["final"], x2.as_str(), "{envelope:#}");
    f.ok("wrk", &["claim", NODE]);
    let (_, code) = f.refused("wrk", &["done", NODE]);
    assert_eq!(code, "entry.gate_failed");
}

#[test]
fn a_coordinator_cannot_record_a_round_cap_override_without_a_person() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    let (code, envelope) = f.run(
        "orchestrator",
        &[
            "entry",
            "decide",
            NODE,
            "--title",
            "One more pass",
            "--override",
            "round_cap",
        ],
    );
    assert_eq!(code, 5, "{envelope:#}");
    let diagnostic = &envelope["diagnostics"][0];
    assert_eq!(diagnostic["code"], "entry.not_allowed", "{envelope:#}");
    let hint = diagnostic["hint"].as_str().expect("refusal hint");
    assert!(
        hint.contains(r#"--for human:<name> --ruling "<the person's words>""#),
        "{hint}"
    );
    let listed = f.ok("rev", &["entry", "list", NODE]);
    assert_eq!(listed["entries"], json!([]), "{listed:#}");
}

#[test]
fn a_coordinator_recording_a_persons_typed_override_adds_one_round() {
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    let count = || f.ok("rev", &["review", "rounds", NODE]);
    let before = count();
    f.ok(
        "orchestrator",
        &[
            "entry",
            "decide",
            NODE,
            "--title",
            "One more pass",
            "--override",
            "round_cap",
            "--for",
            "human:alice",
            "--ruling",
            "yes, one more round",
        ],
    );
    let after = count();
    assert_eq!(after["overrides"], 1, "{after:#}");
    assert_eq!(
        after["allowed"].as_u64().expect("allowed"),
        before["allowed"].as_u64().expect("allowed before") + 1
    );
}

/// Delegated rulings, R1, R3 and R4, through the CLI and MCP: with a worker
/// on the node, its coordinator records a person's ruling (`--for`,
/// `--ruling`) that a worker, a reviewer and the person themselves can't
/// record; recording it again names the first; `entry show` and `entry
/// list` (text and JSON) name the person, the recorder and the words.
/// MCP's `entry_update` reaches the same op.
#[test]
fn the_coordinator_records_a_persons_ruling_and_list_and_show_name_both() {
    let f = Fixture::new("# Requirements\n\n- R1: one\n");
    f.ok("wrk", &["claim", NODE]);
    let args = [
        "entry",
        "decide",
        NODE,
        "--title",
        "override round_cap: one more",
        "--for",
        "human:alice",
        "--ruling",
        "yes, one more round",
    ];
    for who in ["wrk", "rev", "human:alice"] {
        assert_eq!(f.refused(who, &args).1, "entry.not_allowed", "{who}");
    }
    let bad = [
        "entry", "decide", NODE, "--title", "t", "--for", "wrk", "--ruling", "r",
    ];
    assert_eq!(f.refused("orchestrator", &bad).1, "entry.bad_op");
    let data = f.ok("orchestrator", &args);
    assert_eq!(
        data["results"][0]["changed"][0]["entry"],
        format!("{NODE}#D1")
    );
    let again = f.ok("orchestrator", &args);
    assert_eq!(again["results"][0]["existing"], format!("{NODE}#D1"));
    assert_eq!(again["results"][0]["changed"], json!([]));
    let shown = f.ok("rev", &["entry", "show", NODE, "D1"]);
    let entry = &shown["entry"];
    assert_eq!(entry["opened"]["by"], "orchestrator", "{shown:#}");
    let ruling = &entry["delegated"][0];
    assert_eq!(ruling["op"], "decide", "{shown:#}");
    assert_eq!(ruling["for"], "human:alice", "{shown:#}");
    assert_eq!(ruling["recorded_by"], "orchestrator");
    assert_eq!(ruling["ruling"], "yes, one more round");
    assert_eq!(ruling["opened"], true);
    let text = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        let out = f
            .env(&mut c)
            .args(["--root", f.repo.to_str().expect("root"), "--as", "rev"])
            .args(args)
            .output()
            .expect("mdkg");
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).expect("utf-8")
    };
    let list = text(&["entry", "list", NODE]);
    assert!(
        list.contains(
            "D1 decision accepted: override round_cap: one more [for human:alice (recorded by \
             orchestrator): yes, one more round]"
        ),
        "{list}"
    );
    // Every list form shows the words too.
    let all = text(&["entry", "list", "--all"]);
    assert!(
        all.contains("[for human:alice (recorded by orchestrator): yes, one more round]"),
        "{all}"
    );
    let show = text(&["entry", "show", NODE, "D1"]);
    assert!(
        show.starts_with(
            "ruling (decide): for human:alice (recorded by orchestrator): yes, one more round\n"
        ),
        "{show}"
    );
    // MCP's `entry_update` takes the same op object, to the same op.
    let waived = f.mcp_call(
        "orchestrator",
        "entry_update",
        json!({"node": NODE, "op": {"op": "req", "req": "R1", "state": "waived",
            "for": "human:alice", "ruling": "R1 can wait"}}),
        &[],
    );
    assert_eq!(waived["data"]["results"][0]["ok"], true, "{waived:#}");
    let r1 = f.ok("rev", &["entry", "show", NODE, "R1"]);
    assert_eq!(r1["entry"]["state"], "waived", "{r1:#}");
    assert_eq!(r1["entry"]["delegated"][0]["ruling"], "R1 can wait");
}

/// A ruling from inside an agent's turn is refused whoever
/// `--as` names. Here the CLI is a descendant of a live launcher turn
/// (this test process, recorded as `wrk`'s), with no turn mark and
/// naming the coordinator: the caller's ancestry refuses it, and nothing
/// is written. Once the turn ends, the same command records the ruling.
#[test]
fn a_ruling_from_inside_a_turn_is_refused_whoever_it_names() {
    if !["/bin/ps", "/usr/bin/ps"]
        .iter()
        .any(|ps| Path::new(ps).is_file())
    {
        eprintln!("skipped: no ps to read process ancestry");
        return;
    }
    let f = Fixture::new("Body.\n");
    f.ok("wrk", &["claim", NODE]);
    let held = mdkg_session::hooks::record_turn_context(
        &f.repo.join(".git"),
        "wrk-turn",
        &mdkg_session::hooks::TurnContext {
            actor: "wrk".into(),
            harness: mdkg_session::Harness::Codex,
            session: None,
            cwd: f.repo.clone(),
            starting_head: None,
        },
    )
    .expect("a live turn");
    let args = [
        "entry",
        "decide",
        NODE,
        "--title",
        "override round_cap: from a turn",
        "--for",
        "human:alice",
        "--ruling",
        "ok",
    ];
    assert_eq!(f.refused("orchestrator", &args).1, "entry.not_allowed");
    let listed = f.ok("rev", &["entry", "list", NODE]);
    assert_eq!(listed["entries"], json!([]), "{listed:#}");
    drop(held);
    let data = f.ok("orchestrator", &args);
    assert_eq!(
        data["results"][0]["changed"][0]["entry"],
        format!("{NODE}#D1")
    );
}

impl Fixture {
    /// Opens NODE's code round over `base..head` as review request `id`
    /// would, anchored as the real repository's main reads now: a base
    /// main doesn't hold yet is stored unanchored.
    fn open_round_on_main(&self, base: &str, head: &str, id: &str) {
        let mut store =
            mdkg_coord_sqlite::Store::open_for_repo(&self.repo, STORE_TTL_MS).expect("store");
        let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
        store
            .entry_open_round(
                &node,
                "review",
                (base, head),
                &["rev".to_string()],
                "orchestrator",
                id,
                1,
                mdkg_coord_sqlite::entries::rounds::RoundKind::Code,
                &git_env(&self.repo),
            )
            .expect("round");
    }

    /// OTHER's clean round `base..p1` on branch `pred`, and NODE's V1
    /// `p1..head` on branch `lane` off it, opened while main lacked p1
    /// (stored unanchored) and completed clean. Leaves the checkout on main;
    /// gives `(base, p1, head)`.
    fn stacked_on_other(&self) -> (String, String, String) {
        self.add_other_node();
        self.ok("wrk", &["claim", NODE]);
        self.ok("wrk", &["release", NODE]);
        let base = self.commit("src/a.rs", "one\ntwo\n");
        self.git(&["checkout", "-qb", "pred"]);
        let p1 = self.commit("src/p.rs", "p\n");
        self.other_round(&base, &p1, "o1", Some("clean"));
        self.git(&["checkout", "-qb", "lane"]);
        let head = self.commit("src/a.rs", "one\ntwo, reviewed\n");
        self.open_round_on_main(&p1, &head, "m1");
        let data = self.ok("rev", &["entry", "show", NODE, "V1"]);
        assert!(data["entry"]["data"]["anchored"].is_null(), "{data:#}");
        complete_clean(self, "V1", &p1, &head);
        self.git(&["checkout", "-q", "main"]);
        (base, p1, head)
    }
}

/// Whether a gate's evidence names OTHER's round V1.
fn names_other_round(gate: &Value) -> bool {
    gate["rounds"]
        .as_array()
        .is_some_and(|r| r.iter().any(|r| r["node"] == OTHER && r["round"] == "V1"))
}

/// NODE's V1 is stacked on OTHER's clean head p1 and stored unanchored. Main
/// fast-forwards to the lane's head, through p1 first or in one move: before
/// gate-time starts both were `linear_landing`, no walk having a main start.
/// With p1 on main under OTHER's clean round, V1 starts a walk at gate time
/// and bounds the fast-forward (one move: `head ^base ∪ head ^p1`, p1 covered
/// by OTHER's round), so the gate passes at HEAD with OTHER's round as the
/// witness, and `done` settles with that walk's range.
#[test]
fn a_stacked_round_whose_base_landed_bounds_a_fast_forward() {
    for one_move in [false, true] {
        let f = Fixture::new("Body.\n");
        let (_, p1, head) = f.stacked_on_other();
        if !one_move {
            f.git(&["merge", "-q", "--ff-only", "pred"]);
        }
        f.git(&["merge", "-q", "--ff-only", "lane"]);
        let gate = f.ok("rev", &["entry", "gate", NODE]);
        assert_eq!(gate["ok"], true, "one_move={one_move}: {gate:#}");
        assert_eq!(gate["at"], json!(head), "{gate:#}");
        assert_eq!(gate["final_round"], "V1", "{gate:#}");
        assert!(names_other_round(&gate), "{gate:#}");
        f.ok("orchestrator", &["done", NODE]);
        assert_eq!(f.read_status().0, json!("done"));
        let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
        let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
        let settles = store.ledger_settles(&node).expect("settles");
        assert_eq!(settles.len(), 1, "{settles:#?}");
        // The settle record keeps the walk the gate-time start gave.
        assert_eq!(settles[0]["range"], json!({"base": p1, "head": head}));
    }
}

/// A counterexample in real git: the stacked lane's head F lands by main's
/// merge M, bringing p1 and F, and a later commit T on main edits a landed
/// path. At T, V1 starts a walk at gate time, but where `done` judges is
/// chosen from the stored starts, as before: the plain gate and default
/// `done` judge T and refuse it (`main_unattributed`), and nothing is settled
/// at M. Named explicitly, `entry gate --at F` and `done --at F` judge M as
/// before, which passes with OTHER's round in the evidence, and `done --at F`
/// settles there.
#[test]
fn a_gate_time_walk_never_moves_where_done_judges() {
    let f = Fixture::new("Body.\n");
    let (_, p1, head) = f.stacked_on_other();
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    let later = f.commit("src/a.rs", "one\ntwo, a later task\n");
    assert!(merge != head && later != merge);
    let (code, envelope) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{envelope:#}");
    let gate = &envelope["data"];
    assert_eq!(gate["at"], json!(later), "{envelope:#}");
    assert!(gate.get("head").is_none(), "{envelope:#}");
    assert_eq!(gate["final_round"], "V1", "{envelope:#}");
    let failure = &gate["failures"][0];
    assert_eq!(failure["reason"], "not_covered", "{envelope:#}");
    assert_eq!(
        failure["data"]["uncovered"],
        json!([{"commit": later, "why": "main_unattributed", "paths": ["src/a.rs"]}]),
        "{envelope:#}"
    );
    // Default `done` judges T, refuses it, and settles nothing at M.
    let (code, envelope) = f.run("orchestrator", &["done", NODE]);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["diagnostics"][0]["code"], "entry.gate_failed",
        "{envelope:#}"
    );
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = || mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    assert!(store().ledger_settles(&node).expect("settles").is_empty());
    assert_eq!(f.read_status().0, json!("todo"));
    // Named explicitly, F is judged at M, as before.
    let gate = f.ok("rev", &["entry", "gate", NODE, "--at", &head]);
    assert_eq!(gate["ok"], true, "{gate:#}");
    assert_eq!(gate["at"], json!(merge), "{gate:#}");
    assert_eq!(gate["head"], json!(head), "{gate:#}");
    assert_eq!(gate["final_round"], "V1", "{gate:#}");
    assert!(names_other_round(&gate), "{gate:#}");
    f.ok("orchestrator", &["done", NODE, "--at", &head]);
    assert_eq!(f.read_status().0, json!("done"));
    let settles = store().ledger_settles(&node).expect("settles");
    assert_eq!(settles.len(), 1, "{settles:#?}");
    assert_eq!(settles[0]["at"], json!(merge));
    assert_eq!(settles[0]["range"], json!({"base": p1, "head": head}));
}

/// Where `done --at` and `entry gate --at` judge is chosen by the gate from
/// stored starts, so a promotion changes the verdict at a target and never
/// picks one. NODE's V1 p1..E is stacked on OTHER's clean head p1 and V2 E..F
/// on V1, both stored unanchored. An integration branch fast-forwards to E
/// and merges the lane at F (M), and main merges it (W). From stored starts,
/// M fails (E reached it with no merge and no main start) and W passes, so W
/// is where F is judged, as before gate-time starts. At M, promoting V1 would
/// pass too, and an earlier build judged and settled there.
#[test]
fn a_promotion_never_picks_the_merge_done_judges_at() {
    let f = Fixture::new("Body.\n");
    f.add_other_node();
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["release", NODE]);
    let base = f.commit("src/a.rs", "one\ntwo\n");
    f.git(&["checkout", "-qb", "lane"]);
    let p1 = f.commit("src/p.rs", "p\n");
    f.other_round(&base, &p1, "o1", Some("clean"));
    let e = f.commit("src/a.rs", "one\ntwo, first\n");
    f.open_round_on_main(&p1, &e, "m1");
    complete_clean(&f, "V1", &p1, &e);
    let head = f.commit("src/a.rs", "one\ntwo, second\n");
    f.open_round_on_main(&e, &head, "m2");
    complete_clean(&f, "V2", &e, &head);
    f.git(&["checkout", "-q", "-b", "int", &base]);
    f.git(&["merge", "-q", "--ff-only", &e]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "int"]);
    let wrapper = f.git(&["rev-parse", "HEAD"]);
    let gate = f.ok("rev", &["entry", "gate", NODE, "--at", &head]);
    assert_eq!(gate["ok"], true, "{gate:#}");
    assert_eq!(gate["at"], json!(wrapper), "{gate:#}");
    assert_eq!(gate["head"], json!(head), "{gate:#}");
    // Judged at M itself (a checkout there), the promotion passes it: the
    // verdict at a target changes, the target doesn't.
    f.git(&["checkout", "-q", "--detach", &merge]);
    let at_merge = f.ok("rev", &["entry", "gate", NODE]);
    assert_eq!(at_merge["ok"], true, "{at_merge:#}");
    assert_eq!(at_merge["at"], json!(merge), "{at_merge:#}");
    f.git(&["checkout", "-q", "main"]);
    f.ok("orchestrator", &["done", NODE, "--at", &head]);
    let node = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node");
    let store = mdkg_coord_sqlite::Store::open_for_repo(&f.repo, STORE_TTL_MS).expect("store");
    let settles = store.ledger_settles(&node).expect("settles");
    assert_eq!(settles.len(), 1, "{settles:#?}");
    assert_eq!(settles[0]["at"], json!(wrapper));
}

// Complete the rounds before creating the finding, so automatic verification
// at the round head cannot replace the reviewer's verification at the fix.
fn verify_union_finding(f: &Fixture, fix: &str) {
    f.git(&["checkout", "-q", "--detach", fix]);
    f.ok(
        "rev",
        &[
            "entry", "add", NODE, "--kind", "finding", "--title", "Fix path",
        ],
    );
    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", fix]);
    f.ok("rev", &["entry", "verify", NODE, "F1", "--at", fix]);
    f.git(&["checkout", "-q", "main"]);
}

fn assert_reverify_union(f: &Fixture, fix: &str, head: &str) {
    verify_union_finding(f, fix);
    let (code, reply) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{reply:#}");
    let failures = reply["data"]["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 1, "{reply:#}");
    assert_eq!(failures[0]["reason"], "needs_reverify");
    assert_eq!(failures[0]["data"]["entry"], format!("{NODE}#F1"));
    assert_eq!(failures[0]["data"]["paths"], json!(["src/p.rs"]));
    // A genuine verification at the final reviewed head clears the finding.
    f.git(&["checkout", "-q", "--detach", head]);
    f.ok("rev", &["entry", "verify", NODE, "F1", "--at", head]);
    f.git(&["checkout", "-q", "main"]);
    assert_eq!(f.ok("rev", &["entry", "gate", NODE])["ok"], true);
}

fn narrow_landing(merge_flag: &str) -> (Fixture, String, String) {
    let f = Fixture::new("Body.\n");
    let start = f.git(&["rev-parse", "HEAD"]);
    let fix = f.commit("src/p.rs", "fixed\n");
    f.commit("src/p.rs", "fixed\nedited again\n");
    let base = f.commit("src/b.rs", "bound\n");
    f.git(&["checkout", "-qb", "lane"]);
    let head = f.commit("src/h.rs", "head\n");
    f.open_round_on_main(&base, &head, "narrow");
    complete_clean(&f, "V1", &base, &head);
    f.open_round_on_main(&start, &head, "wide");
    complete_clean(&f, "V2", &start, &head);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", merge_flag, "--no-edit", "lane"]);
    (f, fix, head)
}

#[test]
fn reverify_union_stored_bound() {
    let (f, fix, head) = narrow_landing("--ff-only");
    assert_reverify_union(&f, &fix, &head);
}

#[test]
fn reverify_union_merge() {
    let (f, fix, head) = narrow_landing("--no-ff");
    assert_reverify_union(&f, &fix, &head);
}

#[test]
fn reverify_union_mixed_fallback() {
    let f = Fixture::new("Body.\n");
    f.add_other_node();
    f.allow_rounds(1);
    let start = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "prior"]);
    let prior = f.commit("src/prior.rs", "prior\n");
    f.open_round_on_main(&start, &prior, "prior");
    complete_clean(&f, "V1", &start, &prior);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "prior"]);
    let origin = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "stale"]);
    f.git(&["commit", "-qm", "stale anchor", "--allow-empty"]);
    let stale = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane", &origin]);
    let fix = f.commit("src/p.rs", "fixed\n");
    let edit = f.commit("src/p.rs", "fixed\nedited again\n");
    let base = f.commit("src/b.rs", "bound\n");
    f.other_round(&edit, &base, "witness", Some("clean"));
    f.git(&["merge", "--no-ff", "--no-edit", "stale"]);
    let head = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "--ff-only", "stale"]);
    f.open_round_on_main(&stale, &head, "wide");
    complete_clean(&f, "V2", &stale, &head);
    f.open_round_on_main(&base, &head, "fallback");
    complete_clean(&f, "V3", &base, &head);
    // Only the fallback bounds H after the rewind. The earlier no-FF landing
    // also fills landed, so this exercises more than the fallback-only case.
    f.git(&["reset", "--hard", &origin]);
    f.git(&["merge", "--ff-only", &base]);
    f.git(&["merge", "--ff-only", "lane"]);
    assert_reverify_union(&f, &fix, &head);
}

#[test]
fn reverify_union_shallow_merge_refuses_without_spawning_for_verification_range() {
    let (f, fix, head) = narrow_landing("--no-ff");
    verify_union_finding(&f, &fix);
    let root = f.git(&["rev-list", "--max-parents=0", "HEAD"]);
    fs::write(f.repo.join(".git/shallow"), format!("{root}\n")).expect("shallow boundary");

    let range = format!("{fix}..{head}");
    let (code, calls) = f.run_logging_git("rev", &["entry", "gate", NODE]);
    let spawns = calls
        .iter()
        .filter(|call| {
            let mut args = call.split_whitespace();
            args.any(|arg| arg == "rev-list") && args.any(|arg| arg == range)
        })
        .count();
    assert_eq!(spawns, 0, "git rev-list processes for {range}");
    assert_eq!(code, 2, "edit on the verified path");
    let (_, reply) = f.run("rev", &["entry", "gate", NODE]);
    assert!(
        reply["data"]["failures"]
            .as_array()
            .expect("failures")
            .iter()
            .any(|failure| failure["reason"] == "needs_reverify"
                && failure["data"]["entry"] == format!("{NODE}#F1")
                && failure["data"]["paths"] == json!(["src/p.rs"])),
        "{reply:#}"
    );
}

fn receipted_verification_interval(earlier_edit: bool) -> (Fixture, String, String, String) {
    let f = Fixture::new("Body.\n");
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-qb", "lane"]);
    let before_fix = if earlier_edit {
        f.commit("src/p.rs", "before verification\n");
        f.commit("src/b.rs", "boundary\n")
    } else {
        base.clone()
    };
    let fix = f.commit("src/p.rs", "fixed\n");
    let head = f.commit("src/q.rs", "unrelated\n");
    f.open_round_on_main(&base, &head, "review");
    complete_clean(&f, "V1", &base, &head);
    verify_union_finding(&f, &fix);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let merge = f.git(&["rev-parse", "HEAD"]);
    f.receipt("w1", &base, &merge, &[]);
    assert_eq!(f.ok("rev", &["entry", "gate", NODE])["ok"], true);
    (f, before_fix, fix, head)
}

#[test]
fn a_readable_shallow_verification_interval_keeps_an_untouched_fix_verified() {
    let (f, base, fix, head) = receipted_verification_interval(false);
    fs::write(f.repo.join(".git/shallow"), format!("{base}\n")).expect("shallow before fix");
    let (code, calls) = f.run_logging_git("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 0, "readable interval should pass");
    let range = format!("{fix}..{head}");
    for call in calls {
        let args: Vec<_> = call.split_whitespace().collect();
        let reads_range = args.contains(&"rev-list") && args.contains(&range.as_str());
        let compares_trees = (args.contains(&"diff") || args.contains(&"diff-tree"))
            && args.ends_with(&[fix.as_str(), head.as_str()]);
        assert!(!(reads_range || compares_trees), "{call}");
    }
}

#[test]
fn a_cut_shallow_verification_interval_reports_unreadable_history() {
    let (f, _, _, head) = receipted_verification_interval(false);
    fs::write(f.repo.join(".git/shallow"), format!("{head}\n")).expect("shallow at head");
    let (code, reply) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(code, 2, "{reply:#}");
    let failure = reply["data"]["failures"]
        .as_array()
        .expect("failures")
        .iter()
        .find(|f| f["reason"] == "needs_reverify")
        .expect("verification refusal");
    let hint = failure["hint"].as_str().expect("hint");
    assert!(hint.contains("history could not be read"), "{hint}");
    assert_eq!(failure["data"]["paths"], json!([]), "{reply:#}");
}

#[test]
fn a_shallow_verification_interval_excludes_a_landed_edit_older_than_the_boundary() {
    let (f, boundary, _, _) = receipted_verification_interval(true);
    fs::write(f.repo.join(".git/shallow"), format!("{boundary}\n")).expect("shallow before fix");
    assert_eq!(f.ok("rev", &["entry", "gate", NODE])["ok"], true);
}

/// Captures raw coordinator store bytes (main file + any WAL payload)
/// alongside the node's ledger entries and entry histories for strict
/// byte-for-byte invariance assertions on refused or no-op `entry fix` calls.
fn store_and_ledger_snapshot(
    f: &Fixture,
    entries: &[&str],
) -> (Vec<u8>, Vec<u8>, Value, Vec<Value>, u64) {
    let db = f.repo.join(".git/mdkg/coord.sqlite");
    let wal = f.repo.join(".git/mdkg/coord.sqlite-wal");
    let main_bytes = fs::read(&db).expect("read coord.sqlite");
    let wal_bytes = if wal.exists() {
        fs::read(&wal).expect("read wal")
    } else {
        Vec::new()
    };
    let list = f.ok("rev", &["entry", "list", NODE]);
    let shows = entries
        .iter()
        .map(|id| f.ok("rev", &["entry", "show", NODE, id]))
        .collect();
    let store = mdkg_coord_sqlite::Store::open_read_only(&db)
        .expect("ro store")
        .expect("store exists");
    let node_link = mdkg_coord_sqlite::ledger::NodeLink::of(NODE).expect("node link");
    let upto = store.ledger_upto(&node_link.uuid).expect("ledger upto");
    (main_bytes, wal_bytes, list, shows, upto)
}

/// Every `entry fix` refusal category exits non-zero, emits
/// its typed error code (in JSON and text modes), and leaves the coordinator
/// store byte-for-byte unchanged with zero new or modified ledger entries.
#[test]
fn entry_fix_refusals_exit_nonzero_emit_typed_code_and_leave_store_unchanged() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Open finding",
        ],
    );
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Fixed finding",
        ],
    );
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Verified finding",
        ],
    );
    f.ok(
        "wrk",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "question",
            "--title",
            "Not a finding",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix1 = f.commit("src/a.rs", "fix1\n");
    let fix2 = f.commit("src/b.rs", "fix2\n");
    let later = f.commit("src/c.rs", "later\n");
    f.open_round(&base, &later, "m1");
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &fix1]);
    f.ok("wrk", &["entry", "fix", NODE, "F3", "--sha", &fix1]);
    f.ok("rev", &["entry", "verify", NODE, "F3", "--at", &later]);
    let tracked = ["F1", "F2", "F3", "Q1"];

    // 1. Authorization, precondition, commit/path, validation, and not-found
    // refusals in `--json` mode.
    let unknown_sha = "0123456789abcdef0123456789abcdef01234567";
    type FixRefusalCase<'a> = (
        &'a str,
        &'a str,
        Vec<&'a str>,
        &'a [(&'a str, &'a str)],
        i32,
        &'a str,
    );
    let cases: Vec<FixRefusalCase<'_>> = vec![
        (
            "reviewer authorization refusal",
            "rev",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix1],
            &[],
            5,
            "entry.not_allowed",
        ),
        (
            "unlisted other actor refusal",
            "observer",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix1],
            &[],
            5,
            "entry.not_allowed",
        ),
        (
            "person inside turn refusal",
            "human:alice",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix1],
            &[("MDKG_RUN_TURN", "turn-live")],
            5,
            "entry.not_allowed",
        ),
        (
            "non-finding entry precondition refusal",
            "wrk",
            vec!["entry", "fix", NODE, "Q1", "--sha", &fix1],
            &[],
            5,
            "entry.bad_transition",
        ),
        (
            "fixed finding with different sha refusal",
            "wrk",
            vec!["entry", "fix", NODE, "F2", "--sha", &fix2],
            &[],
            5,
            "entry.bad_transition",
        ),
        (
            "verified finding refusal",
            "wrk",
            vec!["entry", "fix", NODE, "F3", "--sha", &fix2],
            &[],
            5,
            "entry.bad_transition",
        ),
        (
            "supersede on open finding with path refusal",
            "wrk",
            vec![
                "entry",
                "fix",
                NODE,
                "F1",
                "--sha",
                &fix1,
                "--path",
                "src/a.rs",
                "--supersede",
            ],
            &[],
            5,
            "entry.bad_transition",
        ),
        (
            "repoint tree differs refusal",
            "wrk",
            vec![
                "entry",
                "fix",
                NODE,
                "F2",
                "--sha",
                &fix2,
                "--repoint",
                &fix1,
            ],
            &[],
            5,
            "entry.bad_transition",
        ),
        (
            "repoint same commit refusal",
            "wrk",
            vec![
                "entry",
                "fix",
                NODE,
                "F2",
                "--sha",
                &fix1,
                "--repoint",
                &fix1,
            ],
            &[],
            5,
            "entry.bad_transition",
        ),
        (
            "repoint non-fix commit refusal",
            "wrk",
            vec![
                "entry",
                "fix",
                NODE,
                "F2",
                "--sha",
                &fix2,
                "--repoint",
                &base,
            ],
            &[],
            5,
            "entry.bad_transition",
        ),
        (
            "unknown primary sha refusal",
            "wrk",
            vec!["entry", "fix", NODE, "F1", "--sha", unknown_sha],
            &[],
            1,
            "entry.unknown_commit",
        ),
        (
            "valid path + unknown extra commit refusal",
            "wrk",
            vec![
                "entry",
                "fix",
                NODE,
                "F1",
                "--sha",
                &fix1,
                "--path",
                "src/a.rs",
                "--commit",
                unknown_sha,
            ],
            &[],
            1,
            "entry.unknown_commit",
        ),
        (
            "path not changed by sha refusal",
            "wrk",
            vec![
                "entry", "fix", NODE, "F1", "--sha", &fix1, "--path", "src/b.rs",
            ],
            &[],
            1,
            "entry.bad_op",
        ),
        (
            "missing sha validation refusal",
            "wrk",
            vec!["entry", "fix", NODE, "F1"],
            &[],
            1,
            "entry.bad_op",
        ),
        (
            "disallowed flag validation refusal",
            "wrk",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix1, "--text", "no"],
            &[],
            1,
            "entry.bad_op",
        ),
        (
            "repoint combined with commit validation refusal",
            "wrk",
            vec![
                "entry",
                "fix",
                NODE,
                "F2",
                "--sha",
                &fix2,
                "--repoint",
                &fix1,
                "--commit",
                &later,
            ],
            &[],
            1,
            "entry.bad_op",
        ),
        (
            "invalid path syntax validation refusal",
            "wrk",
            vec![
                "entry",
                "fix",
                NODE,
                "F1",
                "--sha",
                &fix1,
                "--path",
                "/abs/path.rs",
            ],
            &[],
            1,
            "entry.bad_op",
        ),
        (
            "unknown entry not-found refusal",
            "wrk",
            vec!["entry", "fix", NODE, "F99", "--sha", &fix1],
            &[],
            3,
            "entry.not_found",
        ),
        (
            "unknown node not-found refusal",
            "wrk",
            vec!["entry", "fix", "task-missing-node", "F1", "--sha", &fix1],
            &[],
            3,
            "node.not_found",
        ),
    ];

    for (label, actor, args, vars, want_exit, want_code) in cases {
        let before = store_and_ledger_snapshot(&f, &tracked);
        let (exit, envelope) = f.run_with(actor, &args, vars);
        assert_eq!(exit, want_exit, "{label}: {envelope:#}");
        assert_eq!(envelope["ok"], false, "{label}: {envelope:#}");
        let got_code = envelope["diagnostics"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["severity"] == "error"))
            .and_then(|d| d["code"].as_str())
            .unwrap_or_default();
        assert_eq!(got_code, want_code, "{label}: {envelope:#}");
        let after = store_and_ledger_snapshot(&f, &tracked);
        assert_eq!(after.4, before.4, "{label}: ledger seq changed");
        assert_eq!(after.2, before.2, "{label}: entry list changed");
        assert_eq!(after.3, before.3, "{label}: entry show/history changed");
        assert_eq!(after.0, before.0, "{label}: coord.sqlite bytes changed");
        assert_eq!(after.1, before.1, "{label}: coord.sqlite-wal bytes changed");
    }

    // 2. Text mode (without `--json`): exits non-zero, emits typed code on
    // stderr, prints nothing claiming a change on stdout, and keeps store
    // byte-for-byte unchanged.
    let before = store_and_ledger_snapshot(&f, &tracked);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut cmd)
        .current_dir(&f.repo)
        .args([
            "--root",
            f.repo.to_str().expect("root"),
            "--as",
            "rev",
            "entry",
            "fix",
            NODE,
            "F1",
            "--sha",
            &fix1,
        ])
        .output()
        .expect("mdkg text mode");
    assert_eq!(out.status.code(), Some(5));
    assert!(
        out.stdout.is_empty(),
        "refused text output must not print success: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("entry.not_allowed"),
        "expected typed code on stderr: {stderr}"
    );
    let after = store_and_ledger_snapshot(&f, &tracked);
    assert_eq!(after, before, "text-mode refusal mutated store");
}

/// Retrying an authorized `entry fix` through the CLI with the same
/// idempotent request (full or short SHA, normal fix or `--supersede`) leaves
/// at most one effective fix entry per round and finding and keeps the store
/// byte-for-byte unchanged on retry.
#[test]
fn entry_fix_idempotent_retry_cli_preserves_single_effective_fix() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Retryable finding",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix1 = f.commit("src/a.rs", "fix1\n");
    let fix1_extra = f.commit("src/b.rs", "fix1-extra\n");
    let short1 = &fix1[..10];
    let short_extra = &fix1_extra[..10];

    let first = f.ok(
        "wrk",
        &[
            "entry",
            "fix",
            NODE,
            "F1",
            "--sha",
            short1,
            "--commit",
            short_extra,
            "--path",
            "src/a.rs",
        ],
    );
    assert_eq!(
        first["results"][0]["changed"].as_array().map(Vec::len),
        Some(1)
    );
    let before = store_and_ledger_snapshot(&f, &["F1"]);

    // Retrying with the full SHA (same idempotent request) succeeds with zero changes.
    let retry = f.ok(
        "wrk",
        &[
            "entry",
            "fix",
            NODE,
            "F1",
            "--sha",
            &fix1,
            "--commit",
            &fix1_extra,
            "--path",
            "src/a.rs",
        ],
    );
    assert_eq!(retry["results"][0]["ok"], true, "{retry:#}");
    assert_eq!(retry["results"][0]["changed"], json!([]), "{retry:#}");
    assert_eq!(
        retry["results"][0]["existing"],
        json!(format!("{NODE}#F1")),
        "{retry:#}"
    );
    let after = store_and_ledger_snapshot(&f, &["F1"]);
    assert_eq!(after, before, "idempotent retry must not modify store");

    // Verify history still has exactly one `fix` event.
    let history = after.3[0]["history"].as_array().expect("history");
    let fix_count = history.iter().filter(|ev| ev["op"] == "fix").count();
    assert_eq!(fix_count, 1, "{history:#?}");

    // Reopen in round 2, supersede, and retry `--supersede` verbatim.
    f.open_round(&base, &fix1_extra, "m1");
    f.ok("rev", &["entry", "reopen", NODE, "F1", "--at", &fix1_extra]);
    let fix2 = f.commit("src/a.rs", "fix2\n");
    f.ok(
        "wrk",
        &[
            "entry",
            "fix",
            NODE,
            "F1",
            "--sha",
            &fix2,
            "--path",
            "src/a.rs",
            "--supersede",
        ],
    );
    let before_sup = store_and_ledger_snapshot(&f, &["F1"]);
    let sup_retry = f.ok(
        "wrk",
        &[
            "entry",
            "fix",
            NODE,
            "F1",
            "--sha",
            &fix2[..10],
            "--path",
            "src/a.rs",
            "--supersede",
        ],
    );
    assert_eq!(sup_retry["results"][0]["changed"], json!([]));
    assert_eq!(
        sup_retry["results"][0]["existing"],
        json!(format!("{NODE}#F1"))
    );
    let after_sup = store_and_ledger_snapshot(&f, &["F1"]);
    assert_eq!(
        after_sup, before_sup,
        "idempotent supersede retry modified store"
    );
    let sup_history = after_sup.3[0]["history"].as_array().expect("history");
    let ops: Vec<&str> = sup_history
        .iter()
        .filter_map(|ev| ev["op"].as_str())
        .collect();
    assert_eq!(ops, vec!["open", "fix", "reopen", "supersede"]);
}

fn error_code(envelope: &Value) -> &str {
    envelope["diagnostics"]
        .as_array()
        .and_then(|d| d.iter().find(|d| d["severity"] == "error"))
        .and_then(|d| d["code"].as_str())
        .unwrap_or_default()
}

/// FB-2 S-B1 (R1): `entry fix` against an absent store fails closed with
/// `entry.not_found` (or `entry.bad_op` for bad repoint flags) WITHOUT
/// creating `coord.sqlite` or sidecars.
#[test]
fn entry_fix_absent_store_refuses_without_creating_store() {
    let f = Fixture::new("Body.\n");
    let fix1 = f.commit("src/a.rs", "fix1\n");
    let store = f.repo.join(".git/mdkg/coord.sqlite");
    let wal = f.repo.join(".git/mdkg/coord.sqlite-wal");
    let shm = f.repo.join(".git/mdkg/coord.sqlite-shm");
    assert!(!store.exists(), "fixture must start with no store");

    for (label, args, want_exit, want_code) in [
        (
            "absent store not found",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix1],
            3,
            "entry.not_found",
        ),
        (
            "absent store bad repoint combo",
            vec![
                "entry",
                "fix",
                NODE,
                "F1",
                "--sha",
                &fix1,
                "--repoint",
                &fix1,
                "--commit",
                &fix1,
            ],
            1,
            "entry.bad_op",
        ),
    ] {
        let (code, env) = f.run("wrk", &args);
        assert_eq!(code, want_exit, "{label}: {env:#}");
        assert_eq!(env["ok"], false, "{label}: {env:#}");
        assert_eq!(error_code(&env), want_code, "{label}: {env:#}");
        assert!(!store.exists(), "{label}: created coord.sqlite");
        assert!(!wal.exists(), "{label}: created coord.sqlite-wal");
        assert!(!shm.exists(), "{label}: created coord.sqlite-shm");
    }

    // m3: absent-store all-fix `entry update` batch with a missing per-row
    // `node` and relative `entry` must report `node.not_found` for the row's
    // node (not `entry.not_found` on the outer node) and create no store.
    let ops_file = f.dir.join("absent-fix-ops.jsonl");
    let missing_node = "task-0192f3a4-0000-7000-8000-000000009999";
    fs::write(
        &ops_file,
        format!(
            "{}\n",
            json!({"op": "fix", "node": missing_node, "entry": "F1", "sha": fix1})
        ),
    )
    .expect("write ops file");
    let (code, env) = f.run(
        "wrk",
        &[
            "entry",
            "update",
            NODE,
            "--op-file",
            ops_file.to_str().expect("ops file"),
        ],
    );
    assert_eq!(code, 0, "entry update returns per-row envelope: {env:#}");
    assert_eq!(env["ok"], true, "{env:#}");
    assert_eq!(env["data"]["results"][0]["ok"], false, "{env:#}");
    assert_eq!(
        env["data"]["results"][0]["code"], "node.not_found",
        "{env:#}"
    );
    assert!(!store.exists(), "absent batch created coord.sqlite");
    assert!(!wal.exists(), "absent batch created coord.sqlite-wal");
    assert!(!shm.exists(), "absent batch created coord.sqlite-shm");
}

/// FB-2 S-B1 (R1): refused `entry fix` and idempotent retries against a
/// current store with committed, uncheckpointed WAL frames leave BOTH
/// `coord.sqlite` AND `coord.sqlite-wal` byte-for-byte identical (never
/// triggering checkpoint-on-close).
#[test]
fn entry_fix_refusal_and_retry_leave_uncheckpointed_wal_byte_identical() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Open finding",
        ],
    );
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Already fixed",
        ],
    );
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Verified multi-commit finding",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix1 = f.commit("src/a.rs", "fix1\n");
    let fix2 = f.commit("src/b.rs", "fix2\n");
    // Same tree as `fix1` (created via `commit-tree`) for a repoint attempt
    // whose extra commit `fix2` has an unavailable tree (B1 late refusal).
    let fix1_tree = f.git(&["rev-parse", &format!("{fix1}^{{tree}}")]);
    let fix1_repoint = f.git(&[
        "commit-tree",
        &fix1_tree,
        "-p",
        &base,
        "-m",
        &format!("amended fix1\n\nTask: {NODE}"),
    ]);
    f.open_round(&base, &fix2, "m1");
    f.ok("wrk", &["entry", "fix", NODE, "F2", "--sha", &fix1]);
    f.ok(
        "wrk",
        &[
            "entry", "fix", NODE, "F3", "--sha", &fix1, "--commit", &fix2,
        ],
    );
    f.ok("rev", &["entry", "verify", NODE, "F3", "--at", &fix2]);
    // Remove `fix2`'s tree object so `repoint` of F3 fails with `entry.git`
    // while rebuilding unscoped verification paths.
    let fix2_tree = f.git(&["rev-parse", &format!("{fix2}^{{tree}}")]);
    let fix2_tree_obj = f
        .repo
        .join(".git/objects")
        .join(&fix2_tree[..2])
        .join(&fix2_tree[2..]);
    fs::remove_file(&fix2_tree_obj).expect("remove fix2 tree object");

    // Leave committed, uncheckpointed frames in `coord.sqlite-wal` with no
    // lingering open connection when the CLI runs.
    let store_path = f.repo.join(".git/mdkg/coord.sqlite");
    let wal_path = f.repo.join(".git/mdkg/coord.sqlite-wal");
    {
        let conn = rusqlite::Connection::open(&store_path).expect("open sqlite");
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .expect("no ckpt on close");
        conn.pragma_update(None, "wal_autocheckpoint", 0)
            .expect("disable autocheckpoint");
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('fb2_wal_probe', '1')",
            [],
        )
        .expect("write committed wal frame");
    }
    let db_before = fs::read(&store_path).expect("read db");
    let wal_before = fs::read(&wal_path).expect("read wal");
    assert!(
        !wal_before.is_empty(),
        "setup must leave committed uncheckpointed WAL frames on disk"
    );

    let unknown_sha = "0123456789abcdef0123456789abcdef01234567";
    for (label, actor, args, want_exit, want_code) in [
        (
            "reviewer refused",
            "rev",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix1],
            5,
            Some("entry.not_allowed"),
        ),
        (
            "unknown commit refused",
            "wrk",
            vec!["entry", "fix", NODE, "F1", "--sha", unknown_sha],
            1,
            Some("entry.unknown_commit"),
        ),
        (
            "bad transition refused",
            "wrk",
            vec!["entry", "fix", NODE, "F2", "--sha", &fix2],
            5,
            Some("entry.bad_transition"),
        ),
        (
            "late repoint verification-path git refusal (B1)",
            "wrk",
            vec![
                "entry",
                "fix",
                NODE,
                "F3",
                "--sha",
                &fix1_repoint,
                "--repoint",
                &fix1,
            ],
            4,
            Some("entry.git"),
        ),
        (
            "idempotent retry no-op",
            "wrk",
            vec!["entry", "fix", NODE, "F2", "--sha", &fix1],
            0,
            None,
        ),
    ] {
        let (code, env) = f.run(actor, &args);
        assert_eq!(code, want_exit, "{label}: {env:#}");
        if let Some(err_code) = want_code {
            assert_eq!(error_code(&env), err_code, "{label}: {env:#}");
        } else {
            assert_eq!(env["ok"], true, "{label}: {env:#}");
            assert_eq!(env["data"]["results"][0]["changed"], json!([]), "{label}");
        }
        assert_eq!(
            fs::read(&store_path).expect("read db after"),
            db_before,
            "{label}: coord.sqlite bytes changed"
        );
        assert_eq!(
            fs::read(&wal_path).expect("read wal after"),
            wal_before,
            "{label}: coord.sqlite-wal bytes changed (WAL was checkpointed or mutated)"
        );
    }
}

/// Delayed replay of a prior fix or supersede commit while a
/// finding is `reopened` refuses with `entry.bad_transition`, leaves the store
/// unchanged, and preserves `superseded_commits`.
#[test]
fn entry_fix_stale_retry_cannot_undo_reopen_cli() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Reopen guard",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix1 = f.commit("src/a.rs", "fix1\n");
    let fix2 = f.commit("src/a.rs", "fix2\n");
    let fix3 = f.commit("src/a.rs", "fix3\n");
    f.open_round(&base, &fix2, "m1");

    f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix1]);
    f.ok("rev", &["entry", "reopen", NODE, "F1", "--at", &fix2]);
    let before1 = store_and_ledger_snapshot(&f, &["F1"]);
    let (code, env) = f.run("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix1]);
    assert_eq!(code, 5, "{env:#}");
    assert_eq!(error_code(&env), "entry.bad_transition", "{env:#}");
    assert_eq!(store_and_ledger_snapshot(&f, &["F1"]), before1);

    // Supersede with fix2, reopen again, then replay old fix1 / fix2 / supersede fix2.
    f.ok(
        "wrk",
        &["entry", "fix", NODE, "F1", "--sha", &fix2, "--supersede"],
    );
    f.ok("rev", &["entry", "reopen", NODE, "F1", "--at", &fix2]);
    let before2 = store_and_ledger_snapshot(&f, &["F1"]);
    assert_eq!(before2.3[0]["entry"]["state"], "reopened");
    assert_eq!(
        before2.3[0]["entry"]["superseded_commits"],
        json!([fix1.clone()])
    );

    for (label, args) in [
        (
            "stale superseded fix1",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix1],
        ),
        (
            "stale fix2",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix2],
        ),
        (
            "stale supersede fix2",
            vec!["entry", "fix", NODE, "F1", "--sha", &fix2, "--supersede"],
        ),
    ] {
        let (code, env) = f.run("wrk", &args);
        assert_eq!(code, 5, "{label}: {env:#}");
        assert_eq!(error_code(&env), "entry.bad_transition", "{label}: {env:#}");
        assert_eq!(store_and_ledger_snapshot(&f, &["F1"]), before2, "{label}");
    }

    // Genuine new commit succeeds and preserves `superseded_commits`.
    let fixed = f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix3]);
    assert_eq!(
        fixed["results"][0]["changed"].as_array().map(Vec::len),
        Some(1)
    );
    let shown = f.ok("wrk", &["entry", "show", NODE, "F1"]);
    assert_eq!(shown["entry"]["state"], "fixed");
    assert_eq!(shown["entry"]["superseded_commits"], json!([fix1]));
}

/// Fixing with `--path p`, reopening, then fixing at a new SHA
/// without `--path` allows an exact retry without `--path` (0 writes) and
/// refuses a retry carrying the inherited `--path p` (0 writes).
#[test]
fn entry_fix_inherited_paths_idempotent_retry_cli() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Inherited path scope",
        ],
    );
    let base = f.git(&["rev-parse", "HEAD"]);
    let fix1 = f.commit("src/a.rs", "fix1\n");
    let fix2 = f.commit("src/a.rs", "fix2\n");
    f.open_round(&base, &fix2, "m1");

    f.ok(
        "wrk",
        &[
            "entry", "fix", NODE, "F1", "--sha", &fix1, "--path", "src/a.rs",
        ],
    );
    f.ok("rev", &["entry", "reopen", NODE, "F1", "--at", &fix2]);
    // Re-fix with primary SHA `fix1` again + new secondary commit `fix2` and
    // NO `--path`: `fix1`'s inherited verification scope survives while the
    // latest fix event itself requested no paths (m1).
    f.ok(
        "wrk",
        &[
            "entry", "fix", NODE, "F1", "--sha", &fix1, "--commit", &fix2,
        ],
    );

    let before = store_and_ledger_snapshot(&f, &["F1"]);
    // Exact pathless retry succeeds with zero writes.
    let retry = f.ok(
        "wrk",
        &[
            "entry", "fix", NODE, "F1", "--sha", &fix1, "--commit", &fix2,
        ],
    );
    assert_eq!(retry["results"][0]["changed"], json!([]));
    assert_eq!(retry["results"][0]["existing"], json!(format!("{NODE}#F1")));
    assert_eq!(store_and_ledger_snapshot(&f, &["F1"]), before);

    // Retry passing the inherited `--path src/a.rs` refuses with zero writes.
    let (code, env) = f.run(
        "wrk",
        &[
            "entry", "fix", NODE, "F1", "--sha", &fix1, "--commit", &fix2, "--path", "src/a.rs",
        ],
    );
    assert_eq!(code, 5, "{env:#}");
    assert_eq!(error_code(&env), "entry.bad_transition", "{env:#}");
    assert_eq!(store_and_ledger_snapshot(&f, &["F1"]), before);
}

/// `node.ambiguous` and `entry.git` CLI negative fixtures both
/// exit non-zero with exact typed error codes and leave ledger sequence,
/// entries, and store bytes unchanged.
#[test]
fn entry_fix_ambiguous_node_and_git_failure_refusals_leave_store_unchanged() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Ambiguous and git refusal",
        ],
    );
    // Add a second node sharing the prefix of NODE to trigger `node.ambiguous`.
    let twin = "task-0192f3a4-0000-7000-8000-00000000c105";
    fs::write(
        f.repo.join(".mdkg/work/task-twin.md"),
        format!(
            "---\nid: {twin}\ntype: task\ntitle: Twin fixture\nstatus: todo\n\
             created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nBody.\n"
        ),
    )
    .expect("twin node");
    f.git(&["add", ".mdkg/work/task-twin.md"]);
    f.git(&["commit", "-qm", "twin node"]);
    let fix1 = f.commit("src/a.rs", "fix1\n");

    // 1. `node.ambiguous` refusal.
    let before = store_and_ledger_snapshot(&f, &["F1"]);
    let (code, env) = f.run(
        "wrk",
        &[
            "entry",
            "fix",
            "task-0192f3a4-0000-7000-8000-00000000c10",
            "F1",
            "--sha",
            &fix1,
        ],
    );
    assert_ne!(code, 0, "node.ambiguous must exit non-zero: {env:#}");
    assert_eq!(env["ok"], false, "{env:#}");
    assert_eq!(error_code(&env), "node.ambiguous", "{env:#}");
    assert_eq!(
        store_and_ledger_snapshot(&f, &["F1"]),
        before,
        "node.ambiguous mutated store"
    );

    // 2. `entry.git` refusal when reading `fix1`'s changed paths fails on a
    // missing tree object (while the commit object itself still resolves).
    let fix1_tree = f.git(&["rev-parse", &format!("{fix1}^{{tree}}")]);
    let tree_obj = f
        .repo
        .join(".git/objects")
        .join(&fix1_tree[..2])
        .join(&fix1_tree[2..]);
    fs::remove_file(&tree_obj).expect("remove fix1 tree object");

    let before_git = store_and_ledger_snapshot(&f, &["F1"]);
    let (code, env) = f.run(
        "wrk",
        &[
            "entry", "fix", NODE, "F1", "--sha", &fix1, "--path", "src/a.rs",
        ],
    );
    assert_ne!(code, 0, "entry.git must exit non-zero: {env:#}");
    assert_eq!(env["ok"], false, "{env:#}");
    assert_eq!(error_code(&env), "entry.git", "{env:#}");
    assert_eq!(
        store_and_ledger_snapshot(&f, &["F1"]),
        before_git,
        "entry.git mutated store"
    );
}

/// `entry fix` against a supported older schema preserves the
/// caller's upgrade policy:
/// 1. Refused upgrades (`MDKG_REFUSE_STORE_UPGRADE=1`) emit the policy-specific
///    `store.upgrade_refused` error (not `coord.store_failed`) and leave the
///    store byte-for-byte unchanged.
/// 2. Allowed upgrades + a refused `entry fix` emit the entry refusal while
///    leaving the older-schema store byte-for-byte unchanged (no upgrade, no
///    backup created).
/// 3. Allowed upgrades + a valid `entry fix` upgrade the store copy-first and
///    record the fix.
#[test]
fn entry_fix_preserves_store_upgrade_policy_and_leaves_older_store_unchanged_on_refusal() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Upgrade policy fixture",
        ],
    );
    let fix1 = f.commit("src/a.rs", "fix1\n");
    let store_path = f.repo.join(".git/mdkg/coord.sqlite");
    let store_dir = store_path.parent().expect("store dir");

    // Downgrade cleanly to a genuine Schema "8" store.
    {
        let raw = rusqlite::Connection::open(&store_path).expect("open sqlite");
        raw.execute_batch(
            "DROP TABLE IF EXISTS session_boot_dispositions;
             DROP INDEX IF EXISTS queue_items_due;
             DROP INDEX IF EXISTS queue_items_due_all;
             UPDATE meta SET value = '8' WHERE key = 'schema';
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .expect("downgrade to schema 8");
    }
    let db_before = fs::read(&store_path).expect("read schema 8 db");
    let backups = |dir: &Path| -> Vec<String> {
        fs::read_dir(dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.starts_with("coord.sqlite.") || n.contains("backup") || n.contains(".recover-")
            })
            .collect()
    };
    assert!(backups(store_dir).is_empty());

    // 1. Refused upgrade policy (`MDKG_REFUSE_STORE_UPGRADE=1` -> Held) reports
    // `store.upgrade_refused` and leaves bytes untouched.
    let (code, env) = f.run_with(
        "wrk",
        &["entry", "fix", NODE, "F1", "--sha", &fix1],
        &[("MDKG_REFUSE_STORE_UPGRADE", "1")],
    );
    assert_ne!(code, 0, "refused upgrade must exit non-zero: {env:#}");
    assert_eq!(error_code(&env), "store.upgrade_refused", "{env:#}");
    assert_eq!(fs::read(&store_path).expect("read db"), db_before);
    assert!(backups(store_dir).is_empty());

    // 1b. Managed store policy (`config.local.json` -> Managed) reports
    // `store.upgrade_refused` and leaves bytes untouched.
    let local_cfg = store_dir.join("config.local.json");
    fs::write(&local_cfg, r#"{"coordination":{"store":{"managed":true}}}"#).expect("local cfg");
    let (code, env) = f.run("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix1]);
    assert_ne!(code, 0, "managed upgrade must exit non-zero: {env:#}");
    assert_eq!(error_code(&env), "store.upgrade_refused", "{env:#}");
    assert_eq!(fs::read(&store_path).expect("read db"), db_before);
    assert!(backups(store_dir).is_empty());
    fs::remove_file(&local_cfg).expect("rm local cfg");

    // 2. Allowed upgrade + refused `entry fix` emits `entry.not_allowed` and
    // leaves the live Schema "8" store byte-for-byte unchanged with zero backups
    // or leftover recovery copies.
    let (code, env) = f.run("rev", &["entry", "fix", NODE, "F1", "--sha", &fix1]);
    assert_eq!(code, 5, "refused fix on schema 8: {env:#}");
    assert_eq!(error_code(&env), "entry.not_allowed", "{env:#}");
    assert_eq!(
        fs::read(&store_path).expect("read db"),
        db_before,
        "refused fix must not upgrade or mutate schema 8 store"
    );
    assert!(
        backups(store_dir).is_empty(),
        "refused fix must not leave backup or recovery copy files"
    );

    // 2b. All-fix refused `entry update --op-file` batch on Schema "8"
    // uses the same read-only preflight and leaves the store byte-identical.
    let ops_file = f.dir.join("s8-fix-batch.jsonl");
    fs::write(
        &ops_file,
        format!("{}\n", json!({"op": "fix", "entry": "F1", "sha": fix1})),
    )
    .expect("write ops");
    let (code, env) = f.run(
        "rev",
        &[
            "entry",
            "update",
            NODE,
            "--op-file",
            ops_file.to_str().expect("ops"),
        ],
    );
    assert_eq!(code, 0, "entry update envelope: {env:#}");
    assert_eq!(env["data"]["results"][0]["ok"], false, "{env:#}");
    assert_eq!(
        env["data"]["results"][0]["code"], "entry.not_allowed",
        "{env:#}"
    );
    assert_eq!(
        fs::read(&store_path).expect("read db"),
        db_before,
        "refused all-fix entry update must not upgrade or mutate schema 8 store"
    );
    assert!(
        backups(store_dir).is_empty(),
        "refused all-fix entry update must not leave backup or recovery copy files"
    );

    // 3. Allowed upgrade + valid `entry fix` upgrades copy-first and fixes F1.
    let data = f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix1]);
    assert_eq!(
        data["results"][0]["changed"].as_array().map(Vec::len),
        Some(1)
    );
    let shown = f.ok("wrk", &["entry", "show", NODE, "F1"]);
    assert_eq!(shown["entry"]["state"], "fixed");
    let schema_after: String = rusqlite::Connection::open(&store_path)
        .expect("open upgraded")
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })
        .expect("schema");
    assert_eq!(schema_after, "10");
}

/// Against a live store with a hot rollback journal
/// (`ReadRecoveryRequired`), refused `entry fix` and all-fix `entry update`
/// preflight on a hardened `RecoveryCopy`, leave both live `coord.sqlite` and
/// `coord.sqlite-journal` byte-for-byte identical, and clean up the recovery
/// copy; a subsequent valid `entry fix` recovers the live store and fixes F1.
#[test]
fn entry_fix_hot_journal_refusal_leaves_live_store_and_journal_byte_identical() {
    let f = Fixture::new("Body.\n");
    f.ok(
        "rev",
        &[
            "entry",
            "add",
            NODE,
            "--kind",
            "finding",
            "--title",
            "Hot journal fixture",
        ],
    );
    let fix1 = f.commit("src/a.rs", "fix1\n");
    let store_path = f.repo.join(".git/mdkg/coord.sqlite");
    let journal_path = f.repo.join(".git/mdkg/coord.sqlite-journal");
    let store_dir = store_path.parent().expect("store dir");

    // Synthesize a genuine hot rollback journal on `coord.sqlite`.
    let src = f.dir.join("hot-src.sqlite");
    fs::copy(&store_path, &src).expect("copy src");
    let writer = rusqlite::Connection::open(&src).expect("writer");
    writer
        .pragma_update(None, "journal_mode", "DELETE")
        .expect("delete mode");
    writer
        .execute_batch("PRAGMA cache_size=1; BEGIN IMMEDIATE;")
        .expect("begin");
    for seq in 0..200_i64 {
        writer
            .execute(
                "INSERT INTO events(seq, event) VALUES (?1, ?2)",
                rusqlite::params![seq, "x".repeat(4000)],
            )
            .expect("spill");
    }
    fs::copy(&src, &store_path).expect("copy hot db");
    fs::copy(f.dir.join("hot-src.sqlite-journal"), &journal_path).expect("copy hot journal");
    writer.execute_batch("ROLLBACK;").expect("rollback");
    drop(writer);
    let _ = fs::remove_file(f.repo.join(".git/mdkg/coord.sqlite-wal"));
    let _ = fs::remove_file(f.repo.join(".git/mdkg/coord.sqlite-shm"));

    let db_before = fs::read(&store_path).expect("hot db");
    let journal_before = fs::read(&journal_path).expect("hot journal");
    assert!(!journal_before.is_empty());
    assert!(matches!(
        mdkg_coord_sqlite::Store::open_read_only(&store_path),
        Err(mdkg_coord_sqlite::StoreError::ReadRecoveryRequired(_))
    ));
    let leftover_recover = || -> Vec<String> {
        fs::read_dir(store_dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".recover-"))
            .collect()
    };

    // 1. Refused `entry fix` leaves live store + hot journal byte-identical.
    let (code, env) = f.run("rev", &["entry", "fix", NODE, "F1", "--sha", &fix1]);
    assert_eq!(code, 5, "refused fix on hot journal: {env:#}");
    assert_eq!(error_code(&env), "entry.not_allowed", "{env:#}");
    assert_eq!(fs::read(&store_path).expect("db"), db_before);
    assert_eq!(fs::read(&journal_path).expect("journal"), journal_before);
    assert!(leftover_recover().is_empty());

    // 2. Refused all-fix `entry update` batch leaves live store + hot journal byte-identical.
    let ops_file = f.dir.join("hot-fix-batch.jsonl");
    fs::write(
        &ops_file,
        format!("{}\n", json!({"op": "fix", "entry": "F1", "sha": fix1})),
    )
    .expect("write ops");
    let (code, env) = f.run(
        "rev",
        &[
            "entry",
            "update",
            NODE,
            "--op-file",
            ops_file.to_str().expect("ops"),
        ],
    );
    assert_eq!(code, 0, "entry update envelope: {env:#}");
    assert_eq!(
        env["data"]["results"][0]["code"], "entry.not_allowed",
        "{env:#}"
    );
    assert_eq!(fs::read(&store_path).expect("db"), db_before);
    assert_eq!(fs::read(&journal_path).expect("journal"), journal_before);
    assert!(leftover_recover().is_empty());

    // 3. Valid `entry fix` recovers the live store and records F1 fixed.
    let data = f.ok("wrk", &["entry", "fix", NODE, "F1", "--sha", &fix1]);
    assert_eq!(
        data["results"][0]["changed"].as_array().map(Vec::len),
        Some(1)
    );
    let shown = f.ok("wrk", &["entry", "show", NODE, "F1"]);
    assert_eq!(shown["entry"]["state"], "fixed");
    assert!(leftover_recover().is_empty());
}

/// A task body `validate --ready` takes as ready: EARS requirements, Out
/// of scope, Limits and Done when, with no template text.
const READY_BODY: &str = "# Requirements\n\n- R1: The writer shall render the ledger.\n\n\
    # Out of scope\n\n- Nothing else.\n\n# Limits\n\n- No push.\n\n# Done when\n\n- It renders.\n";

impl Fixture {
    /// Commits a goal `id` on main whose scope is `scope`, and a task file
    /// for each `(id, status, body)` in `tasks`.
    fn goal_with(&self, id: &str, scope: &[&str], tasks: &[(&str, &str, &str)]) {
        for (task, status, body) in tasks {
            fs::write(
                self.repo.join(format!(".mdkg/work/{task}.md")),
                format!(
                    "---\nid: {task}\ntype: task\ntitle: Scope task\nstatus: {status}\n\
                     created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\n{body}"
                ),
            )
            .expect("task");
        }
        fs::write(
            self.repo.join(format!(".mdkg/work/{id}.md")),
            format!(
                "---\nid: {id}\ntype: goal\ntitle: Ready goal\nstatus: todo\n\
                 goal_state: active\ngoal_condition: Done\nscope_refs: [{}]\n\
                 created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nGoal.\n",
                scope.join(", ")
            ),
        )
        .expect("goal");
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", "goal"]);
    }

    /// `validate --ready <goal>` as `wrk`: its exit code and envelope.
    fn ready(&self, goal: &str) -> (i32, Value) {
        self.run("wrk", &["validate", "--ready", goal])
    }
}

/// The codes of an envelope's diagnostics, in order.
fn codes_of(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .map(|d| {
            d.iter()
                .filter_map(|d| d["code"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_scoped_verify_round_refuses_to_reopen_an_unlisted_finding() {
    for mode in ["scoped", "empty", "code"] {
        let f = Fixture::new("Body.\n");
        f.allow_rounds(3);
        f.ok("wrk", &["claim", NODE]);
        let base = f.git(&["rev-parse", "HEAD"]);
        let head = f.commit("src/lib.rs", "// first\n");
        let range = format!("{base}..{head}");
        assert_eq!(f.request(&range, &[]).0, 0);
        for title in ["In scope", "Outside scope"] {
            f.ok(
                "rev",
                &["entry", "add", NODE, "--kind", "finding", "--title", title],
            );
        }
        f.complete("rev", "V1", &range, "findings");
        let fix = f.commit("src/lib.rs", "// fixed\n");
        for id in ["F1", "F2"] {
            f.ok("wrk", &["entry", "fix", NODE, id, "--sha", &fix]);
        }
        fs::write(f.repo.join("scope.json"), r#"{"findings":["F1"]}"#).expect("scope");
        let extra: &[&str] = match mode {
            "scoped" => &["--verify", "--data-file", "scope.json"],
            "empty" => &["--verify"],
            _ => &[],
        };
        let (code, envelope) = f.request(&format!("{base}..{fix}"), extra);
        assert_eq!(code, 0, "{envelope:#}");
        let (code, envelope) = f.run("rev", &["entry", "reopen", NODE, "F2", "--at", &fix]);
        if mode == "scoped" {
            assert_ne!(code, 0, "{envelope:#}");
            assert_eq!(error_code(&envelope), "entry.reopen_out_of_scope");
            assert!(
                envelope["diagnostics"][0]["hint"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("separate follow-up")
            );
            assert_eq!(f.state("F2"), "fixed");
            let (code, envelope) = f.run("rev", &["entry", "reopen", NODE, "F2", "--at", &head]);
            assert_ne!(code, 0, "{envelope:#}");
            assert_eq!(error_code(&envelope), "entry.reopen_out_of_scope");
            // A round opened before scopes were snapshotted still has its request.
            rusqlite::Connection::open(f.repo.join(".git/mdkg/coord.sqlite"))
                .expect("store")
                .execute(
                    "UPDATE entries SET data = json_remove(data, '$.scope') WHERE entry_id = 'V2'",
                    [],
                )
                .expect("remove scope snapshot");
            let (code, envelope) = f.run("rev", &["entry", "reopen", NODE, "F2", "--at", &fix]);
            assert_ne!(code, 0, "{envelope:#}");
            assert_eq!(error_code(&envelope), "entry.reopen_out_of_scope");
            f.ok("rev", &["entry", "reopen", NODE, "F1", "--at", &fix]);
            assert_eq!(f.state("F1"), "reopened");
            assert_eq!(f.request(&format!("{base}..{fix}"), &[]).0, 0);
            let (code, envelope) = f.run("rev", &["entry", "reopen", NODE, "F2", "--at", &fix]);
            assert_ne!(code, 0, "{envelope:#}");
            assert_eq!(error_code(&envelope), "entry.reopen_out_of_scope");
            let next = f.commit("src/lib.rs", "// subsequent change\n");
            assert_eq!(f.request(&format!("{base}..{next}"), &[]).0, 0);
            let (code, envelope) = f.run("rev", &["entry", "reopen", NODE, "F2", "--at", &fix]);
            assert_ne!(code, 0, "{envelope:#}");
            assert_eq!(error_code(&envelope), "entry.reopen_out_of_scope");
            f.ok("rev", &["entry", "reopen", NODE, "F2", "--at", &next]);
        } else {
            assert_eq!(code, 0, "{envelope:#}");
        }
    }
}

/// On both the CLI and MCP, `validate --ready`
/// lists each open scope task missing EARS requirements, Out of scope,
/// Limits or Done when, or holding template text, and exits 0 with the
/// count once every one is ready. A done or withdrawn (archived) task
/// isn't checked, and a task outside the scope isn't either.
#[test]
fn validate_ready_lists_the_scope_tasks_that_arent_ready() {
    let f = Fixture::new(READY_BODY);
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c201";
    let template = "task-0192f3a4-0000-7000-8000-00000000c202";
    let no_limits = "task-0192f3a4-0000-7000-8000-00000000c203";
    let no_ears = "task-0192f3a4-0000-7000-8000-00000000c204";
    let done = "task-0192f3a4-0000-7000-8000-00000000c205";
    let outside = "task-0192f3a4-0000-7000-8000-00000000c206";
    let archived = "task-0192f3a4-0000-7000-8000-00000000c208";
    let bare = "task-0192f3a4-0000-7000-8000-00000000c209";
    let bundled = include_str!("../../mdkg-graph/bundled/default/task.md")
        .split_once("\n---\n")
        .expect("bundled task")
        .1;
    f.goal_with(
        goal,
        &[NODE, template, no_limits, no_ears, bare, done, archived],
        &[
            (template, "todo", bundled),
            (
                no_limits,
                "backlog",
                &READY_BODY.replace("# Limits\n\n- No push.\n\n", ""),
            ),
            (
                no_ears,
                "todo",
                &READY_BODY.replace("shall render", "renders"),
            ),
            // The word alone: the EARS classifier rejects it.
            (
                bare,
                "todo",
                &READY_BODY.replace("The writer shall render the ledger.", "shall."),
            ),
            (done, "done", "Body.\n"),
            (outside, "todo", "Body.\n"),
            // Withdrawn by its archive tag.
            (archived, "todo\ntags: [archived-2026-11-16]", "Body.\n"),
        ],
    );
    let (code, envelope) = f.ready(goal);
    assert_ne!(code, 0, "{envelope:#}");
    let ready = &envelope["data"]["ready"];
    assert_eq!(ready["goal"], goal, "{envelope:#}");
    assert_eq!(ready["tasks"], 5, "{envelope:#}");
    assert_eq!(ready["ready"], 1, "{envelope:#}");
    assert_eq!(ready["done"], 1, "{envelope:#}");
    let listed: Vec<(&str, Vec<&str>)> = ready["not_ready"]
        .as_array()
        .expect("not_ready")
        .iter()
        .map(|t| {
            (
                t["id"].as_str().expect("id"),
                t["problems"]
                    .as_array()
                    .expect("problems")
                    .iter()
                    .filter_map(Value::as_str)
                    .collect(),
            )
        })
        .collect();
    let find = |id: &str| {
        listed
            .iter()
            .find(|(t, _)| *t == id)
            .unwrap_or_else(|| panic!("{id} not listed: {envelope:#}"))
            .1
            .clone()
    };
    assert_eq!(listed.len(), 4, "{envelope:#}");
    assert!(find(template).contains(&"req.bad_line"), "{envelope:#}");
    assert!(
        find(template).contains(&"node.heading_missing"),
        "{envelope:#}"
    );
    assert_eq!(find(no_limits), ["node.heading_missing"], "{envelope:#}");
    assert_eq!(find(no_ears), ["req.not_ears"], "{envelope:#}");
    assert_eq!(find(bare), ["req.not_ears"], "{envelope:#}");
    assert!(
        envelope["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| d["message"] == "missing required task section: Limits"
                && d["path"] == format!(".mdkg/work/{no_limits}.md")),
        "{envelope:#}"
    );
    // The same op over MCP answers the same.
    let mcp = f.mcp_call("wrk", "graph_validate", json!({"ready": goal}), &[]);
    assert_eq!(mcp["data"]["ready"], envelope["data"]["ready"], "{mcp:#}");
    assert_eq!(codes_of(&mcp), codes_of(&envelope), "{mcp:#}");
    // R3: with every open scope task ready, it exits 0 with the count.
    let only = "goal-0192f3a4-0000-7000-8000-00000000c207";
    f.goal_with(only, &[NODE, done], &[]);
    let (code, envelope) = f.ready(only);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["ready"],
        json!({"goal": only, "tasks": 1, "ready": 1, "done": 1}),
        "{envelope:#}"
    );
    assert_eq!(envelope["data"]["errors"], 0, "{envelope:#}");
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut c)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "wrk"])
        .args(["validate", "--ready", only])
        .output()
        .expect("validate");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!(
            "ready: 1 of 1 open scope task(s) in {only} (1 done)"
        )),
        "{text}"
    );
    // `--ready` takes no other mode.
    let (code, envelope) = f.run("wrk", &["validate", "--ready", only, "--changed-only"]);
    assert_ne!(code, 0, "{envelope:#}");
}

#[test]
fn validate_ready_refuses_missing_and_blocked_scope_entries() {
    let f = Fixture::new(READY_BODY);
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c271";
    let blocked = "task-0192f3a4-0000-7000-8000-00000000c272";
    let prerequisite = "task-0192f3a4-0000-7000-8000-00000000c273";
    let missing = "task-0192f3a4-0000-7000-8000-00000000c274";
    let edge = format!("todo\nblocked_by: [{prerequisite}]");
    f.goal_with(
        goal,
        &[blocked, missing],
        &[
            (blocked, &edge, READY_BODY),
            (prerequisite, "todo", READY_BODY),
        ],
    );
    let (code, envelope) = f.ready(goal);
    assert_eq!(code, 4, "{envelope:#}");
    assert_eq!(
        codes_of(&envelope),
        ["goal.scope_ref_missing", "goal.scope_blocked"],
        "{envelope:#}"
    );
    assert_eq!(envelope["data"]["ready"]["ready"], 0);

    let config_path = f.repo.join(".mdkg/config.json");
    let original_config = fs::read(&config_path).expect("config");
    let mut tolerant_config: Value = serde_json::from_slice(&original_config).expect("config");
    tolerant_config["index"] = json!({"tolerant": true});
    fs::write(&config_path, tolerant_config.to_string()).expect("tolerant config");
    let (code, tolerant) = f.ready(goal);
    assert_eq!(code, 2, "{tolerant:#}");
    assert_eq!(codes_of(&tolerant), codes_of(&envelope), "{tolerant:#}");
    assert_eq!(tolerant["data"]["ready"], envelope["data"]["ready"]);
    fs::write(&config_path, original_config).expect("restore strict config");

    f.goal_with(goal, &[blocked], &[]);
    let (code, envelope) = f.ready(goal);
    assert_eq!(code, 2, "{envelope:#}");
    assert_eq!(codes_of(&envelope), ["goal.scope_blocked"], "{envelope:#}");

    let invalid_prerequisite = format!("todo\nrelates: [{missing}]");
    f.goal_with(
        goal,
        &[blocked],
        &[(prerequisite, &invalid_prerequisite, READY_BODY)],
    );
    let (code, envelope) = f.ready(goal);
    assert_eq!(code, 4, "{envelope:#}");
    assert_eq!(codes_of(&envelope), ["edge.missing_target"], "{envelope:#}");

    f.goal_with(goal, &[blocked], &[(prerequisite, "done", READY_BODY)]);
    assert_eq!(f.ready(goal).0, 0);

    f.goal_with(goal, &[prerequisite, missing], &[]);
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut c)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "wrk"])
        .args(["validate", "--ready", goal])
        .output()
        .expect("validate");
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("scope_refs references missing node"),
        "{stderr}"
    );
    assert!(!stderr.contains("has an empty scope"), "{stderr}");
}

/// A goal with no tasks in scope reports an empty scope and fails readiness.
#[test]
fn validate_ready_reports_an_empty_scope() {
    let f = Fixture::new(READY_BODY);
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c211";
    f.goal_with(goal, &[], &[]);
    let (code, envelope) = f.ready(goal);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(codes_of(&envelope)[0], "goal.scope_empty", "{envelope:#}");
    assert_eq!(envelope["data"]["ready"]["tasks"], 0, "{envelope:#}");
    assert_eq!(envelope["data"]["ready"]["done"], 0, "{envelope:#}");
    let mut c = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = f
        .env(&mut c)
        .args(["--root", f.repo.to_str().expect("root"), "--as", "wrk"])
        .args(["validate", "--ready", goal])
        .output()
        .expect("validate");
    assert!(!out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("ready:"), "{text}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("has an empty scope"),
        "{out:?}"
    );
}

/// An open task in scope is reported as landed only when its latest
/// reviewed head is on main and its gate passes there. Readiness skips
/// the task once it is done.
#[test]
fn validate_ready_reports_a_landed_task_that_isnt_closed() {
    let f = Fixture::new(READY_BODY);
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c221";
    f.goal_with(goal, &[NODE], &[]);
    assert_eq!(f.ready(goal).0, 0);
    // Reviewed clean on a lane: its head isn't on main yet.
    f.git(&["checkout", "-qb", "lane"]);
    let fix = f.reviewed_fix();
    f.git(&["checkout", "-q", "main"]);
    let (code, envelope) = f.ready(goal);
    assert_eq!(code, 0, "{envelope:#}");
    // Merged, but R1 is open, so the gate fails: not reported.
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let (_, gate) = f.run("rev", &["entry", "gate", NODE]);
    assert_eq!(gate["data"]["ok"], false, "{gate:#}");
    let (code, envelope) = f.ready(goal);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(
        envelope["data"]["ready"].get("not_ready").is_none(),
        "{envelope:#}"
    );
    // The gate passes on main: landed, not closed.
    f.ok(
        "rev",
        &["entry", "req", NODE, "R1", "--state", "met", "--at", &fix],
    );
    let (code, envelope) = f.ready(goal);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["ready"]["not_ready"],
        json!([{
            "id": NODE,
            "path": NODE_PATH,
            "problems": ["goal.landed_not_closed"],
            "landed": fix,
        }]),
        "{envelope:#}"
    );
    assert_eq!(
        codes_of(&envelope),
        ["goal.landed_not_closed"],
        "{envelope:#}"
    );
    // Closed: done, so not checked.
    f.ok("wrk", &["claim", NODE]);
    f.ok("wrk", &["done", NODE]);
    let (code, envelope) = f.ready(goal);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(
        envelope["data"]["ready"],
        json!({"goal": goal, "tasks": 0, "ready": 0, "done": 1}),
        "{envelope:#}"
    );
}

impl Fixture {
    /// A scope task reviewed clean on `lane` at the returned head, with R1
    /// met there: what lands once a merge brings the head into main.
    fn ready_lane(&self, goal: &str) -> String {
        self.goal_with(goal, &[NODE], &[]);
        self.git(&["checkout", "-qb", "lane"]);
        let fix = self.reviewed_fix();
        self.ok(
            "rev",
            &["entry", "req", NODE, "R1", "--state", "met", "--at", &fix],
        );
        self.git(&["checkout", "-q", "main"]);
        fix
    }

    /// The codes of `validate --ready <goal>`'s diagnostics.
    fn ready_codes(&self, goal: &str) -> Vec<String> {
        codes_of(&self.ready(goal).1)
    }
}

/// `validate --ready` reads the
/// ledger and judges the gate on a scoped read-only store. On a cold
/// store (no WAL or SHM files) with a landed candidate, it reports the
/// candidate and leaves the store's file as it was, with no side files.
#[test]
fn validate_ready_writes_nothing_to_a_cold_store() {
    let f = Fixture::new(READY_BODY);
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c231";
    f.ready_lane(goal);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    let store = f.repo.join(".git/mdkg/coord.sqlite");
    let side = |end: &str| {
        let mut p = store.clone().into_os_string();
        p.push(end);
        PathBuf::from(p)
    };
    {
        let raw = rusqlite::Connection::open(&store).expect("open sqlite");
        raw.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint");
    }
    for end in ["-wal", "-shm"] {
        fs::remove_file(side(end)).ok();
    }
    // The folder's mtime too: a side file made and removed again within
    // the run still moves it.
    let folder = store.parent().expect("store folder").to_path_buf();
    let fingerprint = || {
        let meta = fs::metadata(&store).expect("store");
        (
            fs::read(&store).expect("store bytes"),
            meta.len(),
            meta.modified().expect("mtime"),
            fs::metadata(&folder)
                .expect("folder")
                .modified()
                .expect("folder mtime"),
            ["-wal", "-shm", "-journal"].map(|end| side(end).exists()),
        )
    };
    let before = fingerprint();
    assert_eq!(before.4, [false; 3], "the store isn't cold");
    let (code, envelope) = f.ready(goal);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        codes_of(&envelope),
        ["goal.landed_not_closed"],
        "{envelope:#}"
    );
    assert!(
        fingerprint() == before,
        "validate --ready changed the store"
    );
}

/// The landing is judged at main's
/// one pinned commit, never the caller's HEAD. Main's merge dropped the
/// reviewed content while an integration branch, checked out here, merged
/// it cleanly: the gate passes at HEAD's merge but not at main's, so the
/// task isn't landed.
#[test]
fn validate_ready_judges_the_landing_at_main_not_head() {
    let f = Fixture::new(READY_BODY);
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c241";
    let fix = f.ready_lane(goal);
    f.git(&["checkout", "-qb", "integration"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--no-ff", "-s", "ours", "--no-edit", "lane"]);
    f.git(&["checkout", "-q", "integration"]);
    // HEAD's own merge passes, as `entry gate --at` judges it from here.
    let (_, gate) = f.run("rev", &["entry", "gate", NODE, "--at", &fix]);
    assert_eq!(gate["data"]["ok"], true, "{gate:#}");
    let (code, envelope) = f.ready(goal);
    assert_eq!(code, 0, "{envelope:#}");
    assert!(
        envelope["data"]["ready"].get("not_ready").is_none(),
        "{envelope:#}"
    );
    // From main, the gate fails at main's merge, and the answer is the
    // same: it doesn't depend on the caller's checkout.
    f.git(&["checkout", "-q", "main"]);
    let (_, gate) = f.run("rev", &["entry", "gate", NODE, "--at", &fix]);
    assert_eq!(gate["data"]["ok"], false, "{gate:#}");
    let (code, again) = f.ready(goal);
    assert_eq!(code, 0, "{again:#}");
    assert_eq!(again["data"], envelope["data"], "{again:#}");
}

/// In graph-ref mode the code
/// landing is checked against `mdkg.mainRef`, never the graph ref, which
/// doesn't hold code merges.
#[test]
fn validate_ready_checks_code_landings_on_main_in_ref_mode() {
    let f = Fixture::new(READY_BODY);
    let goal = "goal-0192f3a4-0000-7000-8000-00000000c251";
    f.ready_lane(goal);
    // The graph ref holds the goal, not the code merge that follows.
    f.git(&["branch", "graph-tip", "main"]);
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "lane"]);
    assert_eq!(f.ready_codes(goal), ["goal.landed_not_closed"]);
    f.git(&["config", "mdkg.graph.ref", "refs/heads/graph-tip"]);
    f.git(&[
        "config",
        &format!("mdkg.graph.{GRAPH}.ref"),
        "refs/heads/graph-tip",
    ]);
    f.git(&["config", "mdkg.mainRef", "main"]);
    let (code, envelope) = f.ready(goal);
    assert_ne!(code, 0, "{envelope:#}");
    assert_eq!(
        codes_of(&envelope),
        ["goal.landed_not_closed"],
        "{envelope:#}"
    );
    // With no code base named, nothing has landed.
    f.git(&["config", "--unset", "mdkg.mainRef"]);
    let (code, envelope) = f.ready(goal);
    assert_eq!(code, 0, "{envelope:#}");
}
