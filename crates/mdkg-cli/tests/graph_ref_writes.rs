//! Graph writers on the graph ref: ref-mode `init` creates the graph as an
//! orphan graph ref by a create compare-and-swap, with no file in any
//! checkout and no code branch moved (R10, R30, C1).

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use mdkg_api::init::SHIPPED_SKILLS;
use serde_json::Value;

mod common;

const GRAPH: &str = "refs/heads/mdkg-graph";
const DEFAULT_GRAPH: &str = "refs/heads/mdkg-sync";

/// A scratch folder and its checkout's folder name.
struct Scratch(common::temp::Root, &'static str);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

impl Scratch {
    fn new() -> Self {
        Self::named("repo")
    }

    /// A scratch whose checkout folder is `name`, such as one a shell
    /// must quote.
    fn named(name: &'static str) -> Self {
        let dir = common::temp::dir("mdkg-graph-ref-writes");
        let dir = dir.canonical();
        fs::create_dir_all(dir.join("home")).expect("home");
        fs::create_dir_all(dir.join(name)).expect("repo");
        Self(dir, name)
    }

    fn repo(&self) -> PathBuf {
        self.0.join(self.1)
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
        self.mdkg_with(args, &[])
    }

    /// `mdkg` with `input` on stdin.
    fn mdkg_stdin(&self, args: &[&str], input: &[u8]) -> (i32, Value) {
        use std::io::Write as _;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        self.isolated(&mut cmd)
            .current_dir(self.repo())
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("mdkg runs");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input)
            .expect("write stdin");
        let out = child.wait_with_output().expect("mdkg finishes");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "mdkg {args:?} printed no JSON ({e}): {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), json)
    }

    fn mdkg_with(&self, args: &[&str], vars: &[(&str, &str)]) -> (i32, Value) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        self.isolated(&mut cmd).current_dir(self.repo()).args(args);
        for (k, v) in vars {
            cmd.env(k, v);
        }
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

    fn bounded_status(&self) -> (i32, Value) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        self.isolated(&mut cmd)
            .current_dir(self.repo())
            .args(["status", "--json"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn status");
        let started = std::time::Instant::now();
        while child.try_wait().expect("poll status").is_none() {
            if started.elapsed() > std::time::Duration::from_secs(15) {
                child.kill().ok();
                child.wait().ok();
                panic!("status exceeded the 15-second test deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let result = child.wait_with_output().expect("status output");
        let status: Value = serde_json::from_slice(&result.stdout).expect("status JSON");
        (result.status.code().unwrap_or(-1), status)
    }

    /// A repository with its own identity for commits, in ref mode.
    fn ref_mode(&self, commit: bool) {
        common::test_git::init(&self.repo(), "trunk");
        self.git(&["config", "user.name", "Graph Test"]);
        self.git(&["config", "user.email", "graph@example.invalid"]);
        if commit {
            fs::write(self.repo().join("code.rs"), "fn main() {}\n").expect("code");
            self.git(&["add", "code.rs"]);
            self.git(&["commit", "-q", "-m", "code"]);
        }
        self.git(&["config", "mdkg.graph.ref", GRAPH]);
    }

    fn refs(&self) -> String {
        self.git(&["for-each-ref", "--format=%(refname) %(objectname)"])
    }
}

#[test]
fn init_creates_the_graph_on_an_orphan_graph_ref_and_touches_no_checkout() {
    let s = Scratch::new();
    s.ref_mode(true);
    let head = s.git(&["rev-parse", "HEAD"]);
    let (code, out) = s.mdkg(&["init", "--work", "shared", "--json"]);
    assert_eq!(code, 0, "{out}");
    let graph_id = out["data"]["graph_id"]
        .as_str()
        .expect("graph id")
        .to_owned();
    assert_eq!(out["data"]["already"], false);
    // The graph is the ref's first commit: no parent, graph files only,
    // and no identity-v2 manifest.
    let tip = s.git(&["rev-parse", GRAPH]);
    assert!(s.try_git(&["rev-parse", &format!("{tip}^")]).is_none());
    let files = s.git(&["ls-tree", "-r", "--name-only", GRAPH]);
    let files: Vec<&str> = files.lines().collect();
    assert!(files.contains(&".mdkg/config.json"), "{files:?}");
    assert!(files.contains(&".mdkg/README.md"), "{files:?}");
    assert!(files.iter().all(|f| f.starts_with(".mdkg/")), "{files:?}");
    assert!(!files.contains(&".mdkg/graph.json"));
    let config: Value =
        serde_json::from_str(&s.git(&["show", &format!("{GRAPH}:.mdkg/config.json")]))
            .expect("config");
    assert_eq!(config["graph_id"], graph_id.as_str());
    let message = s.git(&["log", "-1", "--format=%B", GRAPH]);
    assert!(
        message.starts_with(&format!("mdkg: init {graph_id}")),
        "{message}"
    );
    assert!(message.contains("Mdkg-Actor: "), "{message}");
    assert!(message.contains("Mdkg-Clone: "), "{message}");
    // The clone records the graph's identity, in the common config.
    assert_eq!(
        s.git(&["config", "--get", &format!("mdkg.graph.{graph_id}.ref")]),
        GRAPH
    );
    // No checkout changed: no .mdkg here, nothing to commit, HEAD as it
    // was, and no ref other than the graph ref.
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
fn init_again_reports_the_existing_graph_and_writes_nothing() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, first) = s.mdkg(&["init", "--work", "shared", "--json"]);
    assert_eq!(code, 0, "{first}");
    let refs = s.refs();
    let (code, again) = s.mdkg(&["init", "--json"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["already"], true);
    assert_eq!(again["data"]["graph_id"], first["data"]["graph_id"]);
    assert_eq!(again["data"]["work"], "shared");
    assert_eq!(s.refs(), refs);
    // A choice the graph already made differently is refused.
    let (code, conflict) = s.mdkg(&["init", "--work", "local", "--json"]);
    assert_ne!(code, 0, "{conflict}");
    assert_eq!(conflict["diagnostics"][0]["code"], "init.conflict");
}

#[test]
fn init_leaves_adopting_a_fetched_graph_ref_to_install() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, first) = s.mdkg(&["init", "--json"]);
    assert_eq!(code, 0, "{first}");
    let graph_id = first["data"]["graph_id"].as_str().expect("id").to_owned();
    // As a fresh clone that fetched the graph ref: no identity record yet.
    // Recording it is adoption, which is install's.
    s.git(&["config", "--unset", &format!("mdkg.graph.{graph_id}.ref")]);
    let refs = s.refs();
    let (code, again) = s.mdkg(&["init", "--json"]);
    assert_ne!(code, 0, "{again}");
    assert!(
        again.to_string().contains("graph.identity_unrecorded"),
        "{again}"
    );
    assert!(again.to_string().contains("mdkg install"), "{again}");
    assert_eq!(s.refs(), refs);
    assert!(
        s.try_git(&["config", "--get", &format!("mdkg.graph.{graph_id}.ref")])
            .is_none()
    );
}

#[test]
fn init_dry_run_writes_nothing() {
    let s = Scratch::new();
    s.ref_mode(true);
    let refs = s.refs();
    let (code, out) = s.mdkg(&["init", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["dry_run"], true);
    assert_eq!(s.refs(), refs);
    assert!(
        s.try_git(&["rev-parse", "--verify", "--quiet", GRAPH])
            .is_none()
    );
    assert!(!s.repo().join(".mdkg").exists());
}

#[test]
fn init_works_in_a_repository_with_no_commit() {
    let s = Scratch::new();
    s.ref_mode(false);
    let (code, out) = s.mdkg(&["init", "--json"]);
    assert_eq!(code, 0, "{out}");
    // Only the graph ref exists; HEAD's branch is still unborn.
    let refs = s.refs();
    assert_eq!(refs.lines().count(), 1, "{refs}");
    assert!(refs.starts_with(GRAPH), "{refs}");
    assert!(
        s.try_git(&["rev-parse", "--verify", "--quiet", "HEAD"])
            .is_none()
    );
}

#[test]
fn init_in_checkout_keeps_the_0_7_0_layout() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--in-checkout", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(s.repo().join(".mdkg/config.json").is_file());
    assert!(
        s.try_git(&["rev-parse", "--verify", "--quiet", GRAPH])
            .is_none()
    );
}

#[test]
fn init_refuses_a_graph_ref_naming_another_clone_s_graph() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--json"]);
    assert_eq!(code, 0, "{out}");
    let graph_id = out["data"]["graph_id"].as_str().expect("id").to_owned();
    s.git(&["config", "--unset", &format!("mdkg.graph.{graph_id}.ref")]);
    s.git(&[
        "config",
        "mdkg.graph.01918900-0000-7000-8000-0000000000ff.ref",
        GRAPH,
    ]);
    let (code, refused) = s.mdkg(&["init", "--json"]);
    assert_ne!(code, 0, "{refused}");
    assert!(
        refused.to_string().contains("graph.identity_mismatch"),
        "{refused}"
    );
}

/// A ref-mode clone whose graph ref holds one task, published as another
/// clone's sync would (plain git plumbing on the graph ref).
fn with_task(s: &Scratch) -> String {
    with_task_body(s, &common::work_template::retired_task_body())
}

fn with_task_body(s: &Scratch, requirements: &str) -> String {
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--work", "shared", "--json"]);
    assert_eq!(code, 0, "{out}");
    let task = "task-01918900-0000-7000-8000-0000000000aa";
    let body = format!(
        "---\nid: {task}\ntype: task\ntitle: Graph task\nstatus: todo\ncreated: \
         2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n{requirements}"
    );
    put_on_graph(s, &format!(".mdkg/work/{task}.md"), &body);
    task.to_owned()
}

#[test]
fn ears_legacy_tracks_the_graph_ref() {
    let s = Scratch::new();
    let task = with_task_body(&s, "");
    let path = format!(".mdkg/work/{task}.md");
    let bytes = format!("{}\n", s.git(&["show", &format!("{GRAPH}:{path}")]));
    let config: Value =
        serde_json::from_str(&s.git(&["show", &format!("{GRAPH}:.mdkg/config.json")])).unwrap();
    let manifest = serde_json::json!({
        "graph_id": config["graph_id"], "commit": s.git(&["rev-parse", GRAPH]),
        "files": {(&path): mdkg_format::Digest::of_bytes(bytes.as_bytes()).to_string()}
    });
    put_on_graph(&s, ".mdkg/ears-baseline.json", &manifest.to_string());
    let validate = || s.mdkg(&["validate", "--legacy", "--json"]);
    let (code, report) = validate();
    assert_eq!(code, 0, "{report}");
    put_on_graph(&s, &path, &format!("{bytes}\n{}", common::ACTIVE_TASK_BODY));
    let (code, report) = validate();
    assert_eq!(code, 0, "{report}");
    put_on_graph(&s, &path, &bytes);
    let (code, report) = validate();
    assert_ne!(code, 0, "{report}");
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "req.missing" && d["severity"] == "error"),
        "{report}"
    );
}

/// Commits `body` at `rel` onto the graph ref, as a sync from another
/// clone would.
fn put_on_graph(s: &Scratch, rel: &str, body: &str) {
    put_on_graph_with_message(s, rel, body, "sync");
}

fn put_on_graph_with_message(s: &Scratch, rel: &str, body: &str, message: &str) {
    let blob = common::git_blob(
        s.isolated(Command::new("git").arg("-C").arg(s.repo())),
        body.as_bytes(),
    );
    let tip = s.git(&["rev-parse", GRAPH]);
    let index = s.0.join("graph-index");
    let with_index = |args: &[&str]| {
        let out = s
            .isolated(Command::new("git").arg("-C").arg(s.repo()))
            .env("GIT_INDEX_FILE", &index)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    with_index(&["read-tree", &tip]);
    with_index(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("100644,{blob},{rel}"),
    ]);
    let tree = with_index(&["write-tree"]);
    let commit = s.git(&["commit-tree", &tree, "-p", &tip, "-m", message]);
    s.git(&["update-ref", GRAPH, &commit, &tip]);
}

#[test]
fn readers_show_the_graph_tip_and_status_reports_the_graph_ref() {
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, list) = s.mdkg(&["list", "--json"]);
    assert_eq!(code, 0, "{list}");
    assert!(list.to_string().contains(&task), "{list}");
    let (code, show) = s.mdkg(&["show", &task, "--json"]);
    assert_eq!(code, 0, "{show}");
    assert_eq!(show["data"]["node"]["title"], "Graph task");
    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    assert_eq!(status["data"]["graph"]["ref"], GRAPH);
    assert_eq!(
        status["data"]["graph"]["tip"],
        s.git(&["rev-parse", GRAPH]).as_str()
    );
    // Settlement is on the graph ref, and `main` (schema-required) says so.
    assert_eq!(status["data"]["main"], GRAPH, "{status}");
    // Still nothing in the checkout.
    assert!(!s.repo().join(".mdkg").exists());
    assert!(s.git(&["status", "--porcelain"]).is_empty());
}

#[test]
fn a_stale_mdkg_in_the_checkout_is_reported_and_never_read() {
    let s = Scratch::new();
    let task = with_task(&s);
    // main's stale copy, as a merged code branch might carry it.
    fs::create_dir_all(s.repo().join(".mdkg/work")).expect("dir");
    fs::write(
        s.repo().join(format!(".mdkg/work/{task}.md")),
        format!(
            "---\nid: {task}\ntype: task\ntitle: Stale title\nstatus: done\ncreated: \
             2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n"
        ),
    )
    .expect("stale");
    let (code, show) = s.mdkg(&["show", &task, "--json"]);
    assert_eq!(code, 0, "{show}");
    assert_eq!(show["data"]["node"]["title"], "Graph task");
    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let edits = status["data"]["graph"]["hand_edits"]
        .as_array()
        .expect("edits");
    assert_eq!(edits.len(), 1, "{status}");
    assert_eq!(edits[0]["source"], "checkout");
}

#[test]
fn sync_has_nothing_to_bring_in() {
    let s = Scratch::new();
    let task = with_task(&s);
    let head = s.git(&["rev-parse", "HEAD"]);
    let (code, out) = s.mdkg(&["sync", &task, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["up_to_date"], true);
    assert_eq!(
        s.git(&["rev-parse", "HEAD"]),
        head,
        "no graph commit enters a code branch"
    );
}

/// In ref mode the graph ref is the one place the gate looks, since a code
/// checkout holds no graph to fall back to. A node on it is gated, and a miss
/// names the ref.
#[test]
fn the_gate_reads_its_node_on_the_graph_ref_and_names_it_on_a_miss() {
    const NOWHERE: &str = "task-01921faf-9b42-7000-8000-0000000000fe";
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, out) = s.mdkg(&["--as", "human:tester", "entry", "gate", &task, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["node"], task.as_str(), "{out}");
    assert_eq!(out["data"]["ok"], true, "{out}");
    let (code, out) = s.mdkg(&["--as", "human:tester", "entry", "gate", NOWHERE, "--json"]);
    assert_eq!(code, 3, "{out}");
    let d = &out["diagnostics"][0];
    assert_eq!(d["code"], "node.not_found", "{out}");
    assert_eq!(
        d["message"],
        format!("no node matches {NOWHERE} on the room's graph ref {GRAPH}"),
        "{out}"
    );
}

#[test]
fn a_missing_graph_ref_is_refused_with_no_fallback_to_the_checkout() {
    let s = Scratch::new();
    s.ref_mode(true);
    // A checkout copy that must not be read as the graph.
    let (code, out) = s.mdkg(&["init", "--in-checkout", "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, list) = s.mdkg(&["list", "--json"]);
    assert_ne!(code, 0, "{list}");
    assert!(list.to_string().contains("graph.ref_missing"), "{list}");
}

#[test]
fn anchor_publishes_on_the_graph_ref_and_leaves_no_cache_edit() {
    let s = Scratch::new();
    with_task(&s);
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg(&["anchor", "--json"]);
    assert_eq!(code, 0, "{out}");
    let path = out["data"]["path"].as_str().expect("path").to_owned();
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_ne!(tip, before);
    assert!(
        s.git(&["show", &format!("{tip}:{path}")])
            .contains("\"head\"")
    );
    assert!(!s.repo().join(".mdkg").exists());
    // The next command finds nothing edited outside a session.
    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    assert!(
        status["data"]["graph"].get("hand_edits").is_none(),
        "{status}"
    );
    assert!(!status.to_string().contains("graph.cache_edit"), "{status}");
}

/// `verify`, a folder operation, checks the store against the anchor
/// `anchor` published on the graph ref: it reads it from the graph cache,
/// since the checkout holds no graph.
#[test]
fn verify_checks_the_anchor_on_the_graph_ref() {
    let s = Scratch::new();
    with_task(&s);
    let (code, out) = s.mdkg(&["anchor", "--json"]);
    assert_eq!(code, 0, "{out}");
    let seq = out["data"]["seq"].as_u64().expect("seq");
    assert!(!s.repo().join(".mdkg").exists());
    let (code, v) = s.mdkg(&["verify", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["source"], "store", "{v}");
    assert_eq!(v["data"]["anchored"], seq, "anchored on the graph ref: {v}");
    assert!(!v.to_string().contains("log.anchor_missing"), "{v}");
}

/// `export --work`, dispatched to its handler, opens the checkout's
/// store in ref mode: the kernel is given the checkout, never the graph
/// cache the bind reads.
#[test]
fn export_reads_the_checkouts_store_in_ref_mode() {
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, out) = s.mdkg(&["claim", &task, "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["export", "--work", "--out", "bundle.jsonl", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["path"], "bundle.jsonl", "{out}");
    assert!(out["data"]["count"].as_u64().expect("count") > 0, "{out}");
    assert!(s.repo().join("bundle.jsonl").is_file(), "{out}");
    assert!(!s.repo().join(".mdkg").exists());
}

#[test]
fn work_localize_is_refused_in_ref_mode() {
    let s = Scratch::new();
    with_task(&s);
    let tip = s.git(&["rev-parse", GRAPH]);
    for args in [
        vec!["work", "localize", "--dry-run", "--json"],
        vec![
            "work",
            "localize",
            "--apply",
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "--json",
        ],
    ] {
        let (code, out) = s.mdkg(&args);
        assert_ne!(code, 0, "{out}");
        assert!(out.to_string().contains("graph.unsupported"), "{out}");
    }
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
}

#[test]
fn validate_changed_compares_the_code_base_with_the_graph_tip() {
    let s = Scratch::new();
    with_task(&s);
    let (code, none) = s.mdkg(&["validate", "--changed-only", "--json"]);
    assert_eq!(code, 0, "{none}");
    assert_eq!(none["data"]["changed"], 0, "no code base: {none}");
    s.git(&["config", "mdkg.mainRef", "trunk"]);
    let (code, out) = s.mdkg(&["validate", "--changed-only", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out["data"]["changed"].as_u64().unwrap_or(0) >= 2, "{out}");
}

#[test]
fn a_refused_open_in_a_ref_mode_clone_never_reads_the_checkout() {
    let s = Scratch::new();
    with_task(&s);
    // A stale graph copy in a subfolder, beside a `.git` there that git
    // skips but that may hold a store: the open is refused.
    let sub = s.repo().join("sub");
    fs::create_dir_all(&sub).expect("sub");
    let sub_arg = sub.display().to_string();
    let (code, out) = s.mdkg(&["--root", &sub_arg, "init", "--in-checkout", "--json"]);
    assert_eq!(code, 0, "{out}");
    fs::create_dir_all(sub.join(".git/mdkg")).expect("skipped .git");
    fs::write(sub.join(".git/mdkg/coord.sqlite"), b"").expect("a store that may be there");
    let (code, out) = s.mdkg(&["--root", &sub_arg, "list", "--json"]);
    assert_ne!(code, 0, "the stale checkout copy must not be read: {out}");
    assert!(out.to_string().contains("coord.store_failed"), "{out}");
}

#[test]
fn an_anchor_whose_publish_failed_is_published_by_the_next_command() {
    let s = Scratch::new();
    with_task(&s);
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg_with(&["anchor", "--json"], &[("MDKG_FAIL_AFTER", "recorded")]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(s.git(&["rev-parse", GRAPH]), before, "not published yet");
    // The next writer replays the intent: an anchor holds no lease, so
    // its journal entry is its commit point.
    let (code, status) = s.mdkg(&["renew", "--json"]);
    assert_eq!(code, 0, "{status}");
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_ne!(tip, before, "{status}");
    let files = s.git(&["ls-tree", "-r", "--name-only", &tip, "--", ".mdkg/anchors"]);
    assert_eq!(files.lines().count(), 1, "{files}");
    assert!(
        !status.to_string().contains("graph.session_discarded"),
        "{status}"
    );
}

/// A recorded anchor whose file the graph then changed (a valid anchor,
/// as another clone's would be) is stale; a fresh `anchor` still
/// publishes, and the stale intent is kept. Here the fresh
/// command observes the changed tip, a new record, so its seq and request
/// id are new; the same-seq retry is graph_git.rs's
/// a_stale_anchor_intent_at_the_same_seq_retries_with_the_tip.
#[test]
fn a_stale_anchor_intent_does_not_block_the_next_anchor() {
    let s = Scratch::new();
    with_task(&s);
    let (code, out) = s.mdkg_with(&["anchor", "--json"], &[("MDKG_FAIL_AFTER", "recorded")]);
    assert_ne!(code, 0, "{out}");
    let common = s.repo().join(".git");
    let journal = mdkg_graph::intent::Journal::open(&common).expect("journal");
    let pending = journal.pending().expect("pending");
    assert_eq!(pending.len(), 1, "{pending:?}");
    let first = pending[0].id().to_owned();
    let prepared = pending[0].prepared.commit.clone();
    let rel = s.git(&[
        "diff-tree",
        "--no-commit-id",
        "--name-only",
        "-r",
        &prepared,
        "--",
        ".mdkg/anchors",
    ]);
    assert!(rel.starts_with(".mdkg/anchors/"), "{rel}");
    // The same anchor at another time: canonical, valid, and a change,
    // as another clone's anchor would be.
    let text = s.git(&["show", &format!("{prepared}:{rel}")]);
    let mut value: Value = serde_json::from_str(&text).expect("anchor");
    value["ts"] = "2026-01-01T00:00:00.000Z".into();
    put_on_graph(
        &s,
        &rel,
        &format!("{}\n", serde_json::to_string(&value).expect("json")),
    );
    let tip = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg(&["anchor", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_ne!(s.git(&["rev-parse", GRAPH]), tip, "{out}");
    // The stale intent is kept for recovery, as before.
    assert!(journal.load(&first).expect("load").is_some(), "{out}");
}

#[test]
fn status_reports_a_pending_intent_without_replay_beside_a_writer() {
    let s = Scratch::new();
    with_task(&s);
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg_with(&["anchor", "--json"], &[("MDKG_FAIL_AFTER", "recorded")]);
    assert_ne!(code, 0, "{out}");
    let common = s.repo().join(".git");
    let journal = mdkg_graph::intent::Journal::open(&common).unwrap();
    let pending = journal.pending().unwrap();
    assert_eq!(pending.len(), 1);
    let cache = mdkg_graph::cache::Cache::open(&s.repo()).unwrap();
    let session = cache.session_record().unwrap();
    let conn = rusqlite::Connection::open(common.join("mdkg/coord.sqlite")).unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    // Keep a genuine coordinator writer's reservation while status reads.
    // Its read-only open must not wait for this writer or replay the intent.
    let (code, status) = s.bounded_status();
    assert_eq!(code, 4, "{status}");
    assert!(
        status["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "graph.intents"),
        "{status}"
    );
    conn.execute_batch("INSERT INTO meta (key, value) VALUES ('f125_probe', 'committed'); COMMIT;")
        .unwrap();
    assert_eq!(
        s.git(&["rev-parse", GRAPH]),
        before,
        "status must not publish"
    );
    assert_eq!(
        journal.pending().unwrap(),
        pending,
        "status must not replay"
    );
    assert_eq!(
        cache.session_record().unwrap(),
        session,
        "status must not repair the session"
    );
    assert_eq!(s.mdkg(&["renew", "--json"]).0, 0, "a writer still recovers");
    assert!(journal.pending().unwrap().is_empty());
    assert_ne!(s.git(&["rev-parse", GRAPH]), before);
}

/// `msg list` binds no graph: a pending intent stays pending, the graph ref
/// doesn't move and the store's bytes don't change. Only an empty WAL may
/// appear.
#[test]
fn msg_list_leaves_a_pending_intent_and_the_store_untouched() {
    let s = Scratch::new();
    with_task(&s);
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg_with(&["anchor", "--json"], &[("MDKG_FAIL_AFTER", "recorded")]);
    assert_ne!(code, 0, "{out}");
    let common = s.repo().join(".git");
    let journal = mdkg_graph::intent::Journal::open(&common).unwrap();
    let pending = journal.pending().unwrap();
    assert_eq!(pending.len(), 1);
    let store = |common: &std::path::Path| -> Vec<(String, Vec<u8>)> {
        ["coord.sqlite", "coord.sqlite-wal"]
            .iter()
            .filter_map(|name| {
                let bytes = fs::read(common.join("mdkg").join(name)).ok()?;
                (!bytes.is_empty()).then(|| (name.to_string(), bytes))
            })
            .collect()
    };
    let bytes = store(&common);
    assert!(!bytes.is_empty(), "the store exists");
    let (code, listed) = s.mdkg(&["--as", "human:peer", "msg", "list", "--json"]);
    assert_eq!(code, 0, "{listed}");
    assert_eq!(listed["schema"], "mdkg.msg.list.v1");
    assert_eq!(
        journal.pending().unwrap(),
        pending,
        "msg list must not replay"
    );
    assert_eq!(
        s.git(&["rev-parse", GRAPH]),
        before,
        "msg list must not publish"
    );
    assert!(store(&common) == bytes, "msg list must not write the store");
    assert_eq!(s.mdkg(&["renew", "--json"]).0, 0, "a writer still recovers");
    assert!(journal.pending().unwrap().is_empty());
}

#[test]
fn status_reads_leased_pending_reservations_without_replaying_them() {
    use mdkg_graph::intent::Intent;
    use mdkg_graph::refwrite::{Change, LockKind, LockMode, Request};
    for recorded in [0, 1] {
        let s = Scratch::new();
        let task = with_task(&s);
        let (code, claimed) = s.mdkg(&["--as", "a", "claim", &task, "--json"]);
        assert_eq!(code, 0, "{claimed}");
        let before = s.git(&["rev-parse", GRAPH]);
        let common = s.repo().join(".git");
        let journal = mdkg_graph::intent::Journal::open(&common).unwrap();
        if recorded == 1 {
            let (code, out) = s.mdkg_with(
                &["--as", "a", "done", &task, "--json"],
                &[("MDKG_FAIL_AFTER", "recorded")],
            );
            assert_ne!(code, 0, "{out}");
        } else {
            // Model a crash after journaling, before the store records it.
            // The normal prepared fault rolls back instead of crashing.
            let graph = mdkg_graph::graphref::resolve(&s.repo()).unwrap().unwrap();
            let writer = graph.writer(&s.repo(), LockMode::Local).unwrap();
            let lock = writer.lock(LockKind::Exclusive).unwrap();
            let path = format!(".mdkg/work/{task}.md");
            let bytes = s
                .git(&["show", &format!("{GRAPH}:{path}")])
                .replace("status: todo", "status: done")
                .into_bytes();
            let prepared = writer
                .prepare(
                    &lock,
                    &Request {
                        id: "f125-unrecorded".into(),
                        base: Some(writer.snapshot().unwrap()),
                        changes: vec![Change::Put { path, bytes }],
                        message: format!("done {task}"),
                        trailers: vec![],
                    },
                )
                .unwrap();
            journal
                .record(&Intent {
                    prepared,
                    message: format!("done {task}"),
                    actor: "a".into(),
                    leases: vec![claimed["data"]["lease"]["id"].as_str().unwrap().into()],
                    op: "done".into(),
                })
                .unwrap();
        }
        let pending = journal.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(!pending[0].leases.is_empty());
        let conn = rusqlite::Connection::open(common.join("mdkg/coord.sqlite")).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM journal", [], |r| r.get(0))
            .unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (code, status) = s.bounded_status();
        assert_eq!(code, 4, "{status}");
        assert!(
            status["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "graph.intents"
                    && d["message"]
                        .as_str()
                        .is_some_and(|m| m.contains(&format!("({recorded} recorded)")))),
            "{status}"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM journal", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            rows
        );
        conn.execute_batch("COMMIT").unwrap();
        assert_eq!(s.git(&["rev-parse", GRAPH]), before);
        assert_eq!(journal.pending().unwrap(), pending);
        assert_eq!(s.mdkg(&["renew", "--json"]).0, 0);
        assert!(journal.pending().unwrap().is_empty());
        assert_eq!(s.git(&["rev-parse", GRAPH]) != before, recorded == 1);
    }
}

#[test]
fn status_projects_the_bound_tip_when_the_graph_moves_after_refresh() {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new();
    let task = with_task(&s);
    assert_eq!(s.mdkg(&["claim", &task, "--json"]).0, 0);
    let before = s.git(&["rev-parse", GRAPH]);
    let path = format!(".mdkg/work/{task}.md");
    let cache = mdkg_graph::cache::Cache::open(&s.repo()).unwrap();
    let cached = cache.root().join(&path);
    let original = fs::read(&cached).unwrap();
    // Force the refresh path whose lock lifetime is the pre-existing gap.
    fs::set_permissions(cached.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&cached).unwrap();
    let hooks = s.0.join("git-race");
    fs::create_dir(&hooks).unwrap();
    let ready = s.0.join("projection-ready");
    let release = s.0.join("projection-release");
    let script = hooks.join("git");
    fs::write(&script, "#!/bin/sh\ncase \" $* \" in *\" ls-tree -r -l -z \"*)\n : > \"$F125_READY\"\n count=0\n while [ ! -e \"$F125_RELEASE\" ] && [ $count -lt 750 ]; do sleep 0.02; count=$((count + 1)); done;;\nesac\nexec \"$F125_REAL_GIT\" \"$@\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut paths = vec![hooks];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let search = std::env::join_paths(paths).unwrap();
    let real = mdkg_coord_sqlite::git::git_program().0.clone();
    // mdkg lists the bound tip in-process where it can, by the tip's id, so
    // a graph that moves later can't reach that read and no `git ls-tree`
    // starts to pause. Where git lists it (refs kept in reftable, which a
    // `reftable` folder in the common folder stands for), the window this
    // test holds open is still there.
    fs::create_dir(s.repo().join(".git/reftable")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    s.isolated(&mut cmd)
        .current_dir(s.repo())
        .args(["status", "--json"])
        .env("PATH", search)
        .env("F125_READY", &ready)
        .env("F125_RELEASE", &release)
        .env("F125_REAL_GIT", real)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !ready.exists()
        && child.try_wait().unwrap().is_none()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if !ready.exists() {
        child.kill().ok();
        child.wait().ok();
        panic!("status never reached its projection");
    }
    // Another clone's publication, like with_task's plain Git fixture.
    let changed = String::from_utf8(original.clone())
        .unwrap()
        .replace("Graph task", "Moved graph");
    put_on_graph(&s, &path, &changed);
    fs::write(&release, "release").unwrap();
    let result = child.wait_with_output().unwrap();
    let status: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result.status.code(), Some(0), "{status}");
    assert_eq!(status["data"]["graph"]["tip"], before);
    assert_ne!(s.git(&["rev-parse", GRAPH]), before);
    let store = mdkg_coord_sqlite::Store::open_read_only(&s.repo().join(".git/mdkg/coord.sqlite"))
        .unwrap()
        .unwrap();
    let state = store.coordinator().unwrap();
    let expected = state.expected(&mdkg_coord::Scope::new(path));
    assert_eq!(
        expected[0].content,
        Some(mdkg_format::Digest::of_bytes(&original).to_string()),
        "only the bound tip was observed"
    );
}

#[test]
fn status_defers_a_bound_tip_that_predates_the_coordinator_snapshot() {
    use mdkg_coord::{Changes, Command as CoordCommand, LeaseId, Mode, Outcome, Scope};
    use mdkg_coord_sqlite::Store;
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, claimed) = s.mdkg(&["--as", "a", "claim", &task, "--json"]);
    assert_eq!(code, 0, "{claimed}");
    let tip_a = s.git(&["rev-parse", GRAPH]);
    let path = format!(".mdkg/work/{task}.md");
    let original = s.git(&["show", &format!("{GRAPH}:{path}")]);
    let cache = mdkg_graph::cache::Cache::open(&s.repo()).unwrap();
    let cached = cache.root().join(&path);
    fs::set_permissions(cached.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&cached).unwrap();
    let hooks = s.0.join("git-before-snapshot");
    fs::create_dir(&hooks).unwrap();
    let ready = s.0.join("refresh-ready");
    let release = s.0.join("refresh-release");
    let script = hooks.join("git");
    // This cache-only probe runs after refresh pinned A, before status loads
    // its store snapshot. Parent writes model later publication/coordination
    // without rewriting the refreshing cache. The cache reads objects
    // in-process; an empty grafts file sends its reads to git, so the
    // probe has a git run to pause on.
    fs::create_dir_all(s.repo().join(".git/info")).unwrap();
    fs::write(s.repo().join(".git/info/grafts"), "").unwrap();
    fs::write(&script, "#!/bin/sh\ncase \" $* \" in *\" cat-file --batch-check=%(objecttype) %(objectsize) \"*)\n : > \"$F125_READY\"\n count=0\n while [ ! -e \"$F125_RELEASE\" ] && [ $count -lt 750 ]; do sleep 0.02; count=$((count + 1)); done;;\nesac\nexec \"$F125_REAL_GIT\" \"$@\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut paths = vec![hooks];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    s.isolated(&mut cmd)
        .current_dir(s.repo())
        .args(["--as", "a", "status", "--json"])
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("F125_READY", &ready)
        .env("F125_RELEASE", &release)
        .env("F125_REAL_GIT", &mdkg_coord_sqlite::git::git_program().0)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !ready.exists()
        && child.try_wait().unwrap().is_none()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if !ready.exists() {
        child.kill().ok();
        child.wait().ok();
        panic!("status never reached its refresh before the snapshot");
    }
    let body_b = original.replace("Graph task", "Newer graph B");
    put_on_graph(&s, &path, &body_b);
    let mut store = Store::open_for_repo(&s.repo(), 7_200_000).unwrap();
    store.observe_main(&s.repo(), GRAPH, ".mdkg").unwrap();
    store
        .execute(&CoordCommand::Release {
            owner: "a".into(),
            lease: LeaseId(claimed["data"]["lease"]["id"].as_str().unwrap().into()),
            now: 0,
        })
        .unwrap();
    let lease = match store
        .execute(&CoordCommand::Claim {
            owner: "c".into(),
            scope: Scope::new(&path),
            mode: Mode::Exclusive,
            now: 0,
            request: None,
            node: None,
            branch: None,
        })
        .unwrap()
    {
        Outcome::Lease { lease } => lease,
        other => panic!("{other:?}"),
    };
    let body_c = body_b.replace("Newer graph B", "Pending change C");
    let pending = store
        .execute(&CoordCommand::Commit {
            owner: "c".into(),
            lease,
            changes: Changes::from([(
                Scope::new(&path),
                Some(mdkg_format::Digest::of_bytes(body_c.as_bytes()).to_string()),
            )]),
            source: None,
            now: 1,
            landed: false,
        })
        .unwrap();
    assert!(matches!(pending, Outcome::Committed { .. }), "{pending:?}");
    let before = store.coordinator().unwrap();
    assert_eq!(before.settlement_queue().len(), 1);
    let journal = store.journal().unwrap();
    let log = store.log_head().unwrap();
    fs::write(&release, "release").unwrap();
    let result = child.wait_with_output().unwrap();
    let status: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result.status.code(), Some(0), "{status}");
    assert_eq!(status["data"]["graph"]["tip"], tip_a);
    assert_eq!(status["data"]["queue"][0]["state"], "sequenced");
    assert!(
        status["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "coord.store_failed"
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("bound graph tip"))),
        "{status}"
    );
    assert_eq!(store.coordinator().unwrap(), before);
    assert_eq!(store.journal().unwrap(), journal);
    assert_eq!(store.log_head().unwrap(), log);
}

#[test]
fn status_refreshes_a_stale_cache_without_blocking_a_coordinator_writer() {
    let s = Scratch::new();
    let task = with_task(&s);
    assert_eq!(s.mdkg(&["renew", "--json"]).0, 0);
    let cache = mdkg_graph::cache::Cache::open(&s.repo()).unwrap();
    let manifest = cache.manifest().unwrap();
    let path = format!(".mdkg/work/{task}.md");
    let body = s.git(&["show", &format!("{GRAPH}:{path}")]);
    put_on_graph(&s, &path, &body.replace("Graph task", "New title"));
    let conn = rusqlite::Connection::open(s.repo().join(".git/mdkg/coord.sqlite")).unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let (code, status) = s.bounded_status();
    assert_eq!(code, 0, "{status}");
    assert_ne!(
        cache.manifest().unwrap(),
        manifest,
        "derived cache refreshed"
    );
    conn.execute_batch("INSERT INTO meta (key, value) VALUES ('f125_cache', 'committed'); COMMIT;")
        .unwrap();
    assert_eq!(status["data"]["graph"]["tip"], s.git(&["rev-parse", GRAPH]));
}

#[test]
fn status_bounds_both_graph_lock_waits_and_reports_the_unknown_holder() {
    use mdkg_graph::refwrite::{GraphLock, LockMode};
    let s = Scratch::new();
    let task = with_task(&s);
    assert_eq!(s.mdkg(&["renew", "--json"]).0, 0);
    let path = format!(".mdkg/work/{task}.md");
    let body = s.git(&["show", &format!("{GRAPH}:{path}")]);
    put_on_graph(&s, &path, &body.replace("Graph task", "New title"));
    let common = s.repo().join(".git");
    // An exclusive holder blocks status's read lock. A shared holder
    // permits that read but blocks the stale cache's exclusive refresh.
    for lock in [
        GraphLock::exclusive as fn(&std::path::Path, LockMode) -> _,
        GraphLock::shared,
    ] {
        let held = lock(&common, LockMode::Local).unwrap();
        let started = std::time::Instant::now();
        let (code, status) = s.bounded_status();
        assert_eq!(code, 4, "{status}");
        let diag = &status["diagnostics"][0];
        assert_eq!(diag["code"], "graph.lock_required", "{status}");
        let message = diag["message"].as_str().unwrap();
        assert!(
            message.contains("holder unknown") && message.contains("mdkg/graph/lock"),
            "{status}"
        );
        assert!(started.elapsed() >= std::time::Duration::from_secs(4));
        drop(held);
    }
    assert_eq!(
        s.bounded_status().0,
        0,
        "status refreshes once the lock is free"
    );
}

#[test]
fn init_in_ref_mode_accepts_a_root_that_does_not_exist_yet() {
    let s = Scratch::new();
    s.ref_mode(true);
    let missing = s.repo().join("missing/nested").display().to_string();
    let (code, out) = s.mdkg(&["--root", &missing, "init", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        s.try_git(&["rev-parse", "--verify", "--quiet", GRAPH])
            .is_some()
    );
    assert!(
        !s.repo().join("missing").exists(),
        "nothing is written there"
    );
}

#[test]
fn a_refused_open_with_a_relative_include_still_fails_closed() {
    let s = Scratch::new();
    with_task(&s);
    // A relative include, which a config read through stdin can't take.
    fs::write(s.repo().join(".git/extra.gitconfig"), "[core]\n").expect("extra");
    s.git(&["config", "include.path", "extra.gitconfig"]);
    let sub = s.repo().join("sub");
    fs::create_dir_all(&sub).expect("sub");
    let sub_arg = sub.display().to_string();
    let (code, out) = s.mdkg(&["--root", &sub_arg, "init", "--in-checkout", "--json"]);
    assert_eq!(code, 0, "{out}");
    fs::create_dir_all(sub.join(".git/mdkg")).expect("skipped .git");
    fs::write(sub.join(".git/mdkg/coord.sqlite"), b"").expect("a store that may be there");
    let (code, out) = s.mdkg(&["--root", &sub_arg, "list", "--json"]);
    assert_ne!(code, 0, "the stale checkout copy must not be read: {out}");
    assert!(out.to_string().contains("coord.store_failed"), "{out}");
}

#[test]
fn init_completes_a_creation_that_published_before_it_finished() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, first) = s.mdkg(&["init", "--json"]);
    assert_eq!(code, 0, "{first}");
    let graph_id = first["data"]["graph_id"].as_str().expect("id").to_owned();
    // As a crash after the publish and before the identity record: the
    // creation intent is still there, the record isn't.
    s.git(&["config", "--unset", &format!("mdkg.graph.{graph_id}.ref")]);
    fs::write(
        s.repo().join(".git/mdkg/graph/creating.json"),
        format!(r#"{{"graph_id":"{graph_id}","root":"","ref":"{GRAPH}","dir":".mdkg"}}"#),
    )
    .expect("intent");
    // A dry run says it would complete it, and writes nothing.
    let (code, dry) = s.mdkg(&["init", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{dry}");
    assert!(dry.to_string().contains("would complete"), "{dry}");
    assert!(
        s.try_git(&["config", "--get", &format!("mdkg.graph.{graph_id}.ref")])
            .is_none()
    );
    // The real run completes it.
    let (code, again) = s.mdkg(&["init", "--json"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["graph_id"], graph_id.as_str());
    assert_eq!(
        s.git(&["config", "--get", &format!("mdkg.graph.{graph_id}.ref")]),
        GRAPH
    );
}

#[test]
fn node_edit_and_save_publish_a_body_edit_through_the_graph_ref() {
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    assert!(copy.starts_with(s.repo().join(".mdkg-edit")), "{edit}");
    assert!(!copy.starts_with(s.repo().join(".git")));
    assert!(edit["data"]["preimage"].is_string(), "{edit}");
    // The copy is excluded: the checkout has nothing to commit.
    assert!(s.git(&["status", "--porcelain"]).is_empty());
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nProgress notes.\n")).expect("edit");
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, saved) = s.mdkg(&["node", "save", &task, "--request-id", "save-a", "--json"]);
    assert_eq!(code, 0, "{saved}");
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_ne!(tip, before);
    assert_eq!(saved["data"]["commit"], tip.as_str());
    assert_eq!(saved["data"]["request_id"], "save-a");
    assert!(
        s.git(&["show", &format!("{tip}:.mdkg/work/{task}.md")])
            .contains("Progress notes.")
    );
    assert!(!copy.exists(), "the saved copy is removed");
    // Readers see it at once.
    let (code, show) = s.mdkg(&["show", &task, "--json"]);
    assert_eq!(code, 0, "{show}");
    assert!(show.to_string().contains("Progress notes."), "{show}");
    // A retry with the same request id is the same receipt.
    let (code, again) = s.mdkg_stdin(
        &[
            "node",
            "save",
            &task,
            "--stdin",
            "--preimage",
            edit["data"]["preimage"].as_str().expect("preimage"),
            "--request-id",
            "save-a",
            "--json",
        ],
        format!("{body}\nProgress notes.\n").as_bytes(),
    );
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["commit"], tip.as_str());
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
}

/// A lane records progress on a node newer than its branch point in ref
/// mode: from its own linked worktree, `node edit` and `node save` reach
/// the node at the graph tip and publish on the graph ref, with no shared
/// graph checkout and nothing changed in any checkout (a host's lane report,
/// where checkout mode sent the lane to `--root` on the graph checkout).
#[test]
fn a_lane_saves_a_node_newer_than_its_branch_point_through_the_graph_ref() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--work", "shared", "--json"]);
    assert_eq!(code, 0, "{out}");
    let lane = s.0.join("lane");
    s.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "lane",
        lane.to_str().expect("UTF-8"),
    ]);
    let task = "task-01918900-0000-7000-8000-0000000000ab";
    put_on_graph(
        &s,
        &format!(".mdkg/work/{task}.md"),
        &format!(
            "---\nid: {task}\ntype: task\ntitle: Filed after the branch point\nstatus: todo\n\
             created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n\
             # Overview\n{}",
            common::ACTIVE_TASK_BODY
        ),
    );
    let in_lane = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        let out = s
            .isolated(&mut cmd)
            .current_dir(&lane)
            .args(["--as", "lane"])
            .args(args)
            .output()
            .expect("mdkg runs");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "mdkg {args:?} printed no JSON ({e}): {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), json)
    };
    let (code, edit) = in_lane(&["node", "edit", task, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    assert!(copy.starts_with(lane.join(".mdkg-edit")), "{edit}");
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nProgress from the lane.\n")).expect("edit");
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, saved) = in_lane(&["node", "save", task, "--json"]);
    assert_eq!(code, 0, "{saved}");
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_ne!(tip, before);
    assert_eq!(saved["data"]["commit"], tip.as_str(), "{saved}");
    assert!(
        s.git(&["show", &format!("{tip}:.mdkg/work/{task}.md")])
            .contains("Progress from the lane.")
    );
    // No checkout holds or changed a graph file: not the lane's, not the
    // primary's, and no shared graph checkout exists to be left dirty.
    for checkout in [&lane, &s.repo()] {
        let status = s.git(&[
            "-C",
            checkout.to_str().expect("UTF-8"),
            "status",
            "--porcelain",
        ]);
        assert!(status.is_empty(), "{}: {status}", checkout.display());
        assert!(
            !checkout.join(".mdkg/work").exists(),
            "{}",
            checkout.display()
        );
    }
    assert!(!s.repo().join(".worktrees/graph").exists());
    // The lane reads the progress at once.
    let (code, show) = in_lane(&["show", task, "--json"]);
    assert_eq!(code, 0, "{show}");
    assert!(
        show.to_string().contains("Progress from the lane."),
        "{show}"
    );
}

#[test]
fn node_save_from_stdin_needs_its_preimage_and_refuses_a_stale_one() {
    let s = Scratch::new();
    let task = with_task(&s);
    let path = format!(".mdkg/work/{task}.md");
    let pre = s.git(&["rev-parse", &format!("{GRAPH}:{path}")]);
    let body = s.git(&["show", &format!("{GRAPH}:{path}")]);
    let content = format!("{body}\nFrom an MCP client.\n");
    // No preimage, and no `node edit` record: refused.
    let (code, out) = s.mdkg_stdin(
        &["node", "save", &task, "--stdin", "--json"],
        content.as_bytes(),
    );
    assert_ne!(code, 0, "{out}");
    assert!(out.to_string().contains("preimage"), "{out}");
    let (code, out) = s.mdkg_stdin(
        &[
            "node",
            "save",
            &task,
            "--stdin",
            "--preimage",
            &pre,
            "--json",
        ],
        content.as_bytes(),
    );
    assert_eq!(code, 0, "{out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    // The same preimage again: the graph has moved past it.
    let (code, out) = s.mdkg_stdin(
        &[
            "node",
            "save",
            &task,
            "--stdin",
            "--preimage",
            &pre,
            "--json",
        ],
        format!("{body}\nLater.\n").as_bytes(),
    );
    // A conflict to re-read and retry (exit 5), not a failure (4).
    assert_eq!(code, 5, "{out}");
    assert!(out.to_string().contains("graph.write_stale"), "{out}");
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
}

/// A task claimed in the agent's running turn is saved in its next turn:
/// `node save` is refused with `coord.claimed_in_turn`, publishes nothing
/// and keeps the copy; once the turn ends, the same save goes through.
#[test]
fn node_save_refuses_a_task_claimed_in_the_running_turn() {
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, out) = s.mdkg(&["--as", "lane", "claim", "run:lane", "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["--as", "lane", "claim", &task, "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, edit) = s.mdkg(&["--as", "lane", "node", "edit", &task, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nIn the claiming turn.\n")).expect("edit");
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg(&["--as", "lane", "node", "save", &task, "--json"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(
        out["diagnostics"][0]["code"], "coord.claimed_in_turn",
        "{out}"
    );
    assert_eq!(s.git(&["rev-parse", GRAPH]), before);
    assert!(copy.exists(), "the copy is kept");
    // The turn ends: the next turn saves it.
    let (code, out) = s.mdkg(&["--as", "lane", "release", "run:lane", "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["--as", "lane", "node", "save", &task, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_ne!(s.git(&["rev-parse", GRAPH]), before);
}

/// A repository whose graph is the checkout's files, holding one task:
/// its id and graph path.
fn checkout_task(s: &Scratch) -> (String, String) {
    s.ref_mode(true);
    s.git(&["config", "--unset", "mdkg.graph.ref"]);
    // Checkout mode still settles on a main branch.
    s.git(&["config", "mdkg.mainRef", "trunk"]);
    let (code, out) = s.mdkg(&["init", "--work", "shared", "--json"]);
    assert_eq!(code, 0, "{out}");
    common::claimable_work_template(&s.repo(), "task");
    let (code, new) = s.mdkg(&["new", "task", "A checkout task", "--json"]);
    assert_eq!(code, 0, "{new}");
    let node = &new["data"]["node"];
    let id = node["id"].as_str().expect("id").to_owned();
    let path = node["path"].as_str().expect("path").to_owned();
    (id, path)
}

/// The blob git would store for `bytes`.
fn blob(s: &Scratch, bytes: &[u8]) -> String {
    use std::io::Write as _;
    let mut child = s
        .isolated(Command::new("git").arg("-C").arg(s.repo()))
        .args(["hash-object", "--no-filters", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("git runs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(bytes)
        .expect("in");
    let out = child.wait_with_output().expect("git finishes");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Whether `actor` could claim `path` now; a claim made is released again.
fn claimable(s: &Scratch, actor: &str, path: &str) -> bool {
    let (code, out) = s.mdkg(&["--as", actor, "claim", path, "--json"]);
    if code == 0 {
        let (code, out) = s.mdkg(&["--as", actor, "release", path, "--json"]);
        assert_eq!(code, 0, "{out}");
        return true;
    }
    assert_eq!(code, 5, "{out}");
    false
}

/// A graph kept as the checkout's files edits a node as ref mode does
/// (a checkout's node writes, 2026-11-11): `node edit` gives the same
/// envelope, with a copy outside the graph folder, the node's lease and
/// the preimage in mdkg's private record; `node save` replaces the file in
/// place, keeping its permissions, removes the copy and releases the lease.
#[test]
fn node_edit_and_save_replace_a_checkout_node_in_place() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = Scratch::new();
    let (id, path) = checkout_task(&s);
    let file = s.repo().join(&path);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).expect("mode");
    let before = fs::read(&file).expect("node");
    let (code, edit) = s.mdkg(&["node", "edit", &id, "--json"]);
    assert_eq!(code, 0, "{edit}");
    assert_eq!(edit["schema"], "mdkg.node.edit.v1");
    assert_eq!(edit["data"]["node"], id.as_str());
    assert_eq!(edit["data"]["path"], path.as_str());
    assert_eq!(edit["data"]["kept"], false);
    assert!(edit["data"]["lease"].is_string(), "{edit}");
    assert_eq!(edit["data"]["preimage"], blob(&s, &before).as_str());
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    assert_eq!(copy, s.repo().join(".mdkg-edit").join(&path));
    assert!(!copy.starts_with(s.repo().join(".mdkg")));
    assert_eq!(fs::read(&copy).expect("copy"), before);
    // The preimage is kept in the common git folder, not beside the copy.
    let records = s.repo().join(".git/mdkg/graph/edits");
    assert_eq!(fs::read_dir(&records).expect("records").count(), 1);
    // The copy is excluded from commits, and the graph reads one node.
    assert!(
        !s.git(&["status", "--porcelain", "--untracked-files=all"])
            .contains(".mdkg-edit")
    );
    let (code, show) = s.mdkg(&["show", &id, "--json"]);
    assert_eq!(code, 0, "{show}");
    // The node's lease is held.
    assert!(!claimable(&s, "other", &path));
    let text = String::from_utf8(before.clone()).expect("utf-8");
    fs::write(&copy, format!("{text}\nProgress notes.\n")).expect("edit");
    let (code, saved) = s.mdkg(&["node", "save", &id, "--json"]);
    assert_eq!(code, 0, "{saved}");
    assert_eq!(saved["schema"], "mdkg.node.save.v1");
    assert_eq!(saved["data"]["written"], true, "{saved}");
    assert!(saved["data"].get("commit").is_none(), "{saved}");
    assert_eq!(
        fs::read_to_string(&file).expect("node"),
        format!("{text}\nProgress notes.\n")
    );
    let mode = fs::metadata(&file).expect("meta").permissions().mode();
    assert_eq!(mode & 0o777, 0o644, "the node keeps its permissions");
    assert!(!copy.exists(), "the saved copy is removed");
    assert_eq!(fs::read_dir(&records).expect("records").count(), 0);
    // The lease `node edit` took ends with the save.
    assert!(claimable(&s, "other", &path));
    // Nothing of the write is left in the graph folder.
    let left: Vec<_> = fs::read_dir(file.parent().expect("folder"))
        .expect("folder")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// `node save --stdin --preimage` on a checkout graph (how a client
/// rewrites a node it made): written once, a retry with the same content
/// succeeds writing nothing, and a stale preimage is refused with the file
/// as it was. A lease the save took itself is released after it.
#[test]
fn a_checkout_save_from_stdin_refuses_a_stale_preimage() {
    let s = Scratch::new();
    let (id, path) = checkout_task(&s);
    let file = s.repo().join(&path);
    let body = fs::read_to_string(&file).expect("node");
    let pre = blob(&s, body.as_bytes());
    let content = format!("{body}\nFrom a client.\n");
    let save = |pre: &str, content: &str| {
        s.mdkg_stdin(
            &["node", "save", &id, "--stdin", "--preimage", pre, "--json"],
            content.as_bytes(),
        )
    };
    let (code, out) = save(&pre, &content);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["written"], true, "{out}");
    assert_eq!(fs::read_to_string(&file).expect("node"), content);
    assert!(claimable(&s, "other", &path), "the save's own lease ends");
    // A retry: the file already holds it, so nothing is written.
    let (code, out) = save(&pre, &content);
    assert_eq!(code, 0, "{out}");
    assert!(out["data"].get("written").is_none(), "{out}");
    // Other content on the old preimage: stale, a conflict (exit 5).
    let (code, out) = save(&pre, &format!("{body}\nLater.\n"));
    assert_eq!(code, 5, "{out}");
    assert!(out.to_string().contains("graph.write_stale"), "{out}");
    assert_eq!(fs::read_to_string(&file).expect("node"), content);
    assert!(
        claimable(&s, "other", &path),
        "a refused save keeps no lease"
    );
    // Through `node edit`, then `release` by id as a client does.
    let (code, edit) = s.mdkg(&["node", "edit", &id, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let next = format!("{content}\nAgain.\n");
    let (code, out) = save(edit["data"]["preimage"].as_str().expect("pre"), &next);
    assert_eq!(code, 0, "{out}");
    assert_eq!(fs::read_to_string(&file).expect("node"), next);
    let (code, out) = s.mdkg(&["release", &id, "--json"]);
    assert!(
        code == 0 || out.to_string().contains("coord.no_lease"),
        "{out}"
    );
    assert!(claimable(&s, "other", &path));
}

/// A checkout node's file that's a link is never read or written through:
/// the graph doesn't read it as the node, so `node save` is refused, and
/// the link's target is untouched. (A link swapped in after the node was
/// read meets the held folder's refusal: mdkg_api::record::copy's unit
/// tests.)
#[test]
fn a_checkout_save_never_writes_through_a_linked_node_file() {
    let s = Scratch::new();
    let (id, path) = checkout_task(&s);
    let file = s.repo().join(&path);
    let (code, edit) = s.mdkg(&["node", "edit", &id, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    let body = fs::read(&file).expect("node");
    fs::write(&copy, [body.as_slice(), b"\nMine.\n"].concat()).expect("edit");
    // The node's file becomes a link to a file outside the graph.
    let outside = s.0.join("outside.md");
    fs::write(&outside, &body).expect("outside");
    fs::remove_file(&file).expect("rm");
    std::os::unix::fs::symlink(&outside, &file).expect("link");
    let (code, out) = s.mdkg(&["node", "save", &id, "--json"]);
    assert_ne!(code, 0, "{out}");
    assert!(out.to_string().contains("node.not_found"), "{out}");
    assert_eq!(fs::read(&outside).expect("outside"), body);
    assert!(fs::symlink_metadata(&file).expect("link").is_symlink());
    assert!(copy.exists(), "the copy is kept");
}

/// A crash between the synced temporary file and its rename leaves the
/// node's file whole, as it was, and the copy and record in place: the
/// save run again writes it.
#[test]
fn a_crash_before_the_rename_leaves_the_checkout_node_whole() {
    let s = Scratch::new();
    let (id, path) = checkout_task(&s);
    let file = s.repo().join(&path);
    let before = fs::read(&file).expect("node");
    let (code, edit) = s.mdkg(&["node", "edit", &id, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    let after = [before.as_slice(), b"\nSaved.\n"].concat();
    fs::write(&copy, &after).expect("edit");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let status = s
        .isolated(&mut cmd)
        .current_dir(s.repo())
        .args(["node", "save", &id, "--json"])
        .env("MDKG_CRASH_AFTER", "node_staged")
        .output()
        .expect("mdkg runs")
        .status;
    assert_eq!(status.code(), Some(86), "the injected crash");
    assert_eq!(fs::read(&file).expect("node"), before);
    assert_eq!(fs::read(&copy).expect("copy"), after);
    let (code, out) = s.mdkg(&["show", &id, "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["node", "save", &id, "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["written"], true, "{out}");
    assert_eq!(fs::read(&file).expect("node"), after);
    assert!(!copy.exists());
}

/// End to end through the binary: ref-mode `init` keeps work local, so
/// `new task` writes it under `.git/mdkg/work`; `node edit` and `node save`
/// refuse it as a usage error (exit 1) naming its file, and leave no lease
/// behind.
#[test]
fn node_edit_refuses_a_local_work_node_and_leaves_no_lease() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--json"]);
    assert_eq!(code, 0, "{out}");
    common::claimable_work_template_on_ref(&s.repo(), GRAPH, "task");
    let (code, new) = s.mdkg(&[
        "--as",
        "carol",
        "new",
        "task",
        "Leak check",
        "--status",
        "todo",
        "--json",
    ]);
    assert_eq!(code, 0, "{new}");
    let id = new["data"]["node"]["id"]
        .as_str()
        .or_else(|| new["data"]["id"].as_str())
        .expect("id")
        .to_owned();
    let tip = s.git(&["rev-parse", GRAPH]);
    for verb in ["edit", "save"] {
        let (code, out) = s.mdkg(&["--as", "carol", "node", verb, "Leak check", "--json"]);
        assert_eq!(code, 1, "{verb}: {out}");
        let d = &out["diagnostics"][0];
        assert!(
            d["message"]
                .as_str()
                .expect("message")
                .contains("local work"),
            "{verb}: {out}"
        );
        let hint = d["hint"].as_str().expect("hint");
        assert!(
            hint.contains(".git/mdkg/work/") && hint.contains(&id),
            "{verb}: the hint names the local file: {out}"
        );
    }
    let (code, status) = s.mdkg(&["--as", "carol", "status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let leases = status["data"]["leases"].as_array().expect("leases");
    assert!(leases.is_empty(), "no lease is left: {status}");
    // Another actor can claim it at once.
    let (code, out) = s.mdkg(&["--as", "dave", "claim", "Leak check", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        s.git(&["rev-parse", GRAPH]),
        tip,
        "the graph ref is untouched"
    );
    assert!(!s.repo().join(".mdkg-edit").exists(), "no copy folder");
}

/// In ref mode the lease policy is the committed config's on the graph ref
/// (coord's `committed_lease_policy` via `msg::committed_config`), so a
/// policy published there shares a path at once.
#[test]
fn a_lease_policy_committed_to_the_graph_ref_takes_effect() {
    let s = Scratch::new();
    with_task(&s);
    let (code, out) = s.mdkg(&["--as", "carol", "claim", "code.rs", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["lease"]["mode"], "exclusive", "{out}");
    let (code, out) = s.mdkg(&["--as", "dave", "claim", "code.rs", "--json"]);
    assert_eq!(code, 5, "the default policy is exclusive: {out}");
    let mut config: Value =
        serde_json::from_str(&s.git(&["show", &format!("{GRAPH}:.mdkg/config.json")]))
            .expect("config");
    config["coordination"]["leases"] = serde_json::json!({
        "paths": [{"glob": "code.rs", "mode": "shared"}]
    });
    put_on_graph(
        &s,
        ".mdkg/config.json",
        &format!("{}\n", serde_json::to_string_pretty(&config).expect("json")),
    );
    let (code, out) = s.mdkg(&["--as", "carol", "release", "code.rs", "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["--as", "carol", "claim", "code.rs", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["lease"]["mode"], "shared", "{out}");
    let (code, out) = s.mdkg(&["--as", "dave", "claim", "code.rs", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| d["code"] == "coord.lease_shared"),
        "{out}"
    );
}

#[test]
fn a_copy_save_retried_after_it_published_returns_its_receipt() {
    // A checkout folder a shell must quote, so the hint below runs only
    // if its quoting is right.
    let s = Scratch::named("my repo's");
    let task = with_task(&s);
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nSaved once.\n")).expect("edit");
    let (code, first) = s.mdkg(&["node", "save", &task, "--request-id", "r1", "--json"]);
    assert_eq!(code, 0, "{first}");
    let tip = s.git(&["rev-parse", GRAPH]);
    // The output was lost; the same command again: the same receipt.
    let (code, again) = s.mdkg(&["node", "save", &task, "--request-id", "r1", "--json"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["commit"], tip.as_str());
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
    // An id with no earlier save is still refused: there's no copy.
    // Nothing to act on exits 3, with a hint that runs as shown.
    let (code, other) = s.mdkg(&["node", "save", &task, "--request-id", "r2", "--json"]);
    assert_eq!(code, 3, "{other}");
    assert!(other.to_string().contains("no copy"), "{other}");
    // The hint names this save's graph and actor, so it runs from
    // anywhere as the same actor.
    let hint = other["diagnostics"][0]["hint"].as_str().unwrap_or_default();
    assert!(hint.starts_with("run `mdkg --root="), "{other}");
    // The checkout's name holds a space and a quote, so --root is quoted.
    assert!(!hint.starts_with("run `mdkg --root=/"), "{other}");
    assert!(hint.contains(" --as="), "{other}");
    assert!(
        hint.ends_with(&format!(" node edit {task}` first")),
        "{other}"
    );
    // It runs as shown, through a shell, from outside the checkout: its
    // --root names the checkout, never ref mode's cache. The shell reads its
    // quoting.
    let command = hint
        .strip_prefix("run `mdkg ")
        .and_then(|h| h.strip_suffix("` first"))
        .unwrap_or_else(|| panic!("{hint}"));
    let out = s
        .isolated(&mut Command::new("sh"))
        .current_dir(&s.0)
        .arg("-c")
        .arg(format!("exec \"$0\" {command} --json"))
        .arg(env!("CARGO_BIN_EXE_mdkg"))
        .output()
        .expect("hint runs");
    assert!(out.status.success(), "{hint}: {out:?}");
    let (code, out) = s.mdkg(&["node", "edit", &task, "--discard", "--json"]);
    assert_eq!(code, 0, "{out}");
    // A record whose copy is gone: exit 3 too, and the hint keeps `--dir`,
    // attached, so a folder starting with `-` stays a value.
    fs::create_dir_all(s.repo().join("-temp")).expect("dir");
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--dir=-temp", "--json"]);
    assert_eq!(code, 0, "{edit}");
    fs::remove_file(s.repo().join(edit["data"]["copy"].as_str().expect("copy"))).expect("rm copy");
    let (code, gone) = s.mdkg(&[
        "node",
        "save",
        &task,
        "--dir=-temp",
        "--request-id",
        "r3",
        "--json",
    ]);
    assert_eq!(code, 3, "{gone}");
    assert!(gone.to_string().contains("is gone"), "{gone}");
    let hint = gone["diagnostics"][0]["hint"].as_str().unwrap_or_default();
    assert!(
        hint.ends_with(&format!(" node edit {task} --dir=-temp` again")),
        "{gone}"
    );
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
}

#[test]
fn a_used_request_id_never_hides_an_edit_under_another_folder() {
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nFirst.\n")).expect("edit");
    let (code, first) = s.mdkg(&["node", "save", &task, "--request-id", "r1", "--json"]);
    assert_eq!(code, 0, "{first}");
    // A new edit under another folder.
    let elsewhere = s.0.join("elsewhere");
    fs::create_dir_all(&elsewhere).expect("dir");
    let dir = elsewhere.display().to_string();
    let (code, second) = s.mdkg(&["node", "edit", &task, "--dir", &dir, "--json"]);
    assert_eq!(code, 0, "{second}");
    let other = PathBuf::from(second["data"]["copy"].as_str().expect("copy"));
    let body = fs::read_to_string(&other).expect("copy");
    fs::write(&other, format!("{body}\nSecond.\n")).expect("edit");
    // Reusing r1 without --dir: refused, never r1's old receipt.
    let tip = s.git(&["rev-parse", GRAPH]);
    let (code, wrong) = s.mdkg(&["node", "save", &task, "--request-id", "r1", "--json"]);
    assert_ne!(code, 0, "{wrong}");
    assert!(wrong.to_string().contains("no copy"), "{wrong}");
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
    // The other copy's record survived: saving it there publishes it.
    let (code, saved) = s.mdkg(&["node", "save", &task, "--dir", &dir, "--json"]);
    assert_eq!(code, 0, "{saved}");
    assert!(
        s.git(&["show", &format!("{GRAPH}:.mdkg/work/{task}.md")])
            .contains("Second.")
    );
}

/// S10: `node edit --dir` with a missing folder, read from the current
/// folder as an existing one is: inside the checkout it's made and the
/// save with the same `--dir` publishes the copy; outside it's refused
/// (exit 3) with a `mkdir -p` hint, a `..` is refused, and nothing is made.
#[test]
fn node_edit_makes_a_missing_dir_inside_the_checkout_only() {
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--dir", "new/sub", "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    assert!(s.repo().join("new/sub").is_dir(), "{edit}");
    let copy = s.repo().join(copy);
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nMade.\n")).expect("edit");
    let (code, saved) = s.mdkg(&["node", "save", &task, "--dir", "new/sub", "--json"]);
    assert_eq!(code, 0, "{saved}");
    assert!(
        s.git(&["show", &format!("{GRAPH}:.mdkg/work/{task}.md")])
            .contains("Made.")
    );
    let tip = s.git(&["rev-parse", GRAPH]);
    let outside = s.0.join("outside");
    let dir = outside.display().to_string();
    let (code, out) = s.mdkg(&["node", "edit", &task, "--dir", &dir, "--json"]);
    assert_eq!(code, 3, "{out}");
    let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
    assert!(hint.contains(&format!("`mkdir -p {dir}`")), "{out}");
    assert!(!outside.exists());
    // `..` is refused outright.
    let (code, out) = s.mdkg(&["node", "edit", &task, "--dir", "../outside", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert!(!outside.exists());
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
}

/// S10 advisory A3: a relative `--dir` is recorded by its real path, so
/// a save run from another folder with the same spelling never takes an
/// older draft there for the edit's copy: it's refused, the draft and
/// the graph stay, and the save from the edit's folder publishes.
#[test]
fn a_relative_dir_names_one_folder_wherever_save_runs() {
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--dir", "notes", "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    assert!(copy.is_absolute(), "{edit}");
    let body = fs::read_to_string(&copy).expect("copy");
    fs::write(&copy, format!("{body}\nMine.\n")).expect("edit");
    let other = s.repo().join("other");
    let draft = other.join(format!("notes/.mdkg/work/{task}.md"));
    fs::create_dir_all(draft.parent().expect("parent")).expect("dir");
    fs::write(&draft, format!("{body}\nOld draft.\n")).expect("draft");
    let tip = s.git(&["rev-parse", GRAPH]);
    let out = s
        .isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&other)
        .args(["node", "save", &task, "--dir", "notes", "--json"])
        .output()
        .expect("mdkg runs");
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("no copy"),
        "{out:?}"
    );
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
    assert!(
        fs::read_to_string(&draft)
            .expect("draft")
            .contains("Old draft.")
    );
    let (code, saved) = s.mdkg(&["node", "save", &task, "--dir", "notes", "--json"]);
    assert_eq!(code, 0, "{saved}");
    assert!(
        s.git(&["show", &format!("{GRAPH}:.mdkg/work/{task}.md")])
            .contains("Mine.")
    );
}

/// The graph files the graph ref's tip holds under `.mdkg/work`.
fn tip_work_files(s: &Scratch) -> Vec<String> {
    s.git(&["ls-tree", "-r", "--name-only", GRAPH, "--", ".mdkg/work"])
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn new_publishes_its_node_on_the_graph_ref_and_writes_no_checkout() {
    let s = Scratch::new();
    with_task(&s);
    let head = s.git(&["rev-parse", "HEAD"]);
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg(&["new", "task", "Made on the ref", "--json"]);
    assert_eq!(code, 0, "{out}");
    let id = out["data"]["node"]["id"].as_str().expect("id").to_owned();
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_ne!(tip, before, "the node is published");
    assert_eq!(s.git(&["rev-parse", &format!("{tip}^")]), before);
    let file = out["data"]["node"]["path"]
        .as_str()
        .expect("path")
        .to_owned();
    assert!(tip_work_files(&s).contains(&file), "{file}");
    assert!(
        s.git(&["show", &format!("{tip}:{file}")])
            .contains("title: Made on the ref")
    );
    // No checkout file and no code commit.
    assert!(!s.repo().join(".mdkg").exists());
    assert_eq!(s.git(&["rev-parse", "HEAD"]), head);
    assert!(s.git(&["status", "--porcelain"]).is_empty());
    // Readers see it at once, and nothing is left as a hand edit.
    let (code, show) = s.mdkg(&["show", &id, "--json"]);
    assert_eq!(code, 0, "{show}");
    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    assert!(
        status["data"]["graph"].get("hand_edits").is_none(),
        "{status}"
    );
}

/// `new --request-id` on the graph ref: a retry with the same id and
/// request returns the node the first call published and publishes
/// nothing; the same id asking for another node is refused, as in a
/// checkout; a retry after a crash once the request was recorded, or once
/// it was published, still makes one node.
#[test]
fn new_with_a_request_id_publishes_its_node_once() {
    let s = Scratch::new();
    with_task(&s);
    let args = ["new", "task", "Queued", "--request-id", "op-1", "--json"];
    let (code, first) = s.mdkg(&args);
    assert_eq!(code, 0, "{first}");
    let id = first["data"]["node"]["id"].as_str().expect("id").to_owned();
    let tip = s.git(&["rev-parse", GRAPH]);
    let (code, again) = s.mdkg(&args);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["node"]["id"], id.as_str(), "{again}");
    assert_eq!(again["data"]["node"]["path"], first["data"]["node"]["path"]);
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip, "nothing more published");
    for other in [
        ["new", "task", "Other", "--request-id", "op-1", "--json"],
        ["new", "bug", "Queued", "--request-id", "op-1", "--json"],
    ] {
        let (code, out) = s.mdkg(&other);
        assert_ne!(code, 0, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "node.exists", "{out}");
        assert!(
            out["diagnostics"][0]["hint"]
                .as_str()
                .is_some_and(|h| h.contains("--request-id")),
            "{out}"
        );
    }
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);

    for (step, rid, title) in [
        ("recorded", "op-r", "Recorded"),
        ("published", "op-p", "Published"),
    ] {
        let args = ["new", "task", title, "--request-id", rid, "--json"];
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        let out = s
            .isolated(&mut cmd)
            .current_dir(s.repo())
            .args(args)
            .env("MDKG_CRASH_AFTER", step)
            .output()
            .expect("mdkg runs");
        assert_eq!(out.status.code(), Some(86), "{step}");
        let (code, retry) = s.mdkg(&args);
        assert_eq!(code, 0, "{step}: {retry}");
        let (code, again) = s.mdkg(&args);
        assert_eq!(code, 0, "{step}: {again}");
        assert_eq!(again["data"]["node"]["id"], retry["data"]["node"]["id"]);
        let stem = format!(".mdkg/work/task-{}", title.to_lowercase());
        let files: Vec<String> = tip_work_files(&s)
            .into_iter()
            .filter(|f| f.starts_with(&stem))
            .collect();
        assert_eq!(files, [format!("{stem}.md")], "{step}");
    }
}

/// A published request returns its node before a new one is checked: a
/// graph its first call filled to its file limit doesn't refuse the retry.
#[test]
fn a_retry_returns_its_node_from_a_full_graph() {
    let s = Scratch::new();
    with_task(&s);
    let args = ["new", "task", "Queued", "--request-id", "op-f", "--json"];
    let (code, first) = s.mdkg(&args);
    assert_eq!(code, 0, "{first}");
    let mut config: Value =
        serde_json::from_str(&s.git(&["show", &format!("{GRAPH}:.mdkg/config.json")]))
            .expect("config");
    // Exactly full: the lowest limit every node still reads under, so no
    // new one fits.
    let id = first["data"]["node"]["id"].as_str().expect("id");
    let mut set_limit = |files: usize| {
        config["index"]["limits"]["max_files"] = files.into();
        put_on_graph(
            &s,
            ".mdkg/config.json",
            &format!("{}\n", serde_json::to_string_pretty(&config).expect("json")),
        );
    };
    let mut files = s
        .git(&["ls-tree", "-r", "--name-only", GRAPH, ".mdkg"])
        .lines()
        .count();
    loop {
        set_limit(files - 1);
        if s.mdkg(&["show", id, "--json"]).0 != 0 {
            break;
        }
        files -= 1;
    }
    set_limit(files);
    let (code, out) = s.mdkg(&["show", id, "--json"]);
    assert_eq!(code, 0, "the graph is full, not over: {out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    let (code, fresh) = s.mdkg(&["new", "task", "Fresh", "--json"]);
    assert_ne!(code, 0, "the limit refuses a new node: {fresh}");
    let (code, again) = s.mdkg(&args);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["node"]["id"], first["data"]["node"]["id"]);
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip, "nothing more published");
}

/// Local work beside the store and nodes the graph ref commits share one
/// set of request ids: one id is never two requests' in either order.
#[test]
fn local_and_committed_creates_share_request_ids() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--work", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
    for (rid, first, second) in [("op-1", "task", "goal"), ("op-2", "goal", "task")] {
        let (code, out) = s.mdkg(&["new", first, "First", "--request-id", rid, "--json"]);
        assert_eq!(code, 0, "{rid}: {out}");
        let tip = s.git(&["rev-parse", GRAPH]);
        let (code, out) = s.mdkg(&["new", second, "Second", "--request-id", rid, "--json"]);
        assert_ne!(code, 0, "{rid}: {out}");
        assert_eq!(out["diagnostics"][0]["code"], "node.exists", "{rid}: {out}");
        assert_eq!(s.git(&["rev-parse", GRAPH]), tip, "{rid}");
    }
}

/// In a graph-ref room with local work, a lease request for a store-backed
/// task asks its holder (and releases nothing for them), and the holder's
/// release lets the requester claim it; an unheld one, open or done, answers
/// `coord.no_lease`. Only a role or a turn is refused as one.
#[test]
fn a_lease_request_for_a_store_task_reaches_its_holder() {
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--work", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
    common::claimable_work_template_on_ref(&s.repo(), GRAPH, "task");
    let new_task = |title: &str| {
        let (code, new) = s.mdkg(&["new", "task", title, "--status", "todo", "--json"]);
        assert_eq!(code, 0, "{new}");
        new["data"]["node"]["id"].as_str().expect("id").to_owned()
    };
    let no_lease = |task: &str, when: &str| {
        let (code, out) = s.mdkg(&[
            "--as", "b", "lease", "request", task, "--reason", "r", "--json",
        ]);
        assert_ne!(code, 0, "{when}: {out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "coord.no_lease",
            "{when}: {out}"
        );
    };
    let task = new_task("Held");
    let uuid = task.strip_prefix("task-").expect("a task id");
    let scope = format!("node:{uuid}");

    // R2, open: nobody holds it.
    no_lease(&task, "open");

    // R1: a's lease is asked about, and only asked: a still holds it.
    let (code, claimed) = s.mdkg(&["--as", "a", "claim", &task, "--json"]);
    assert_eq!(code, 0, "{claimed}");
    let lease = claimed["data"]["lease"]["id"]
        .as_str()
        .expect("lease")
        .to_owned();
    let (code, out) = s.mdkg(&[
        "--as",
        "b",
        "lease",
        "request",
        &task,
        "--reason",
        "wave close",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["scope"], scope.as_str(), "{out}");
    let requests = out["data"]["requests"].as_array().expect("requests");
    assert_eq!(requests.len(), 1, "{out}");
    assert_eq!(requests[0]["lease"]["id"], lease.as_str(), "{out}");
    assert_eq!(requests[0]["lease"]["owner"], "a", "{out}");
    assert_eq!(requests[0]["released"], false, "{out}");
    let message = &requests[0]["sent"]["message"];
    assert_eq!(message["kind"], "question", "{out}");
    assert_eq!(message["to"], serde_json::json!(["a"]), "{out}");
    assert_eq!(message["contextId"], format!("lease:{lease}:b"), "{out}");
    let (code, out) = s.mdkg(&["--as", "b", "claim", &task, "--json"]);
    assert_ne!(code, 0, "a still holds it: {out}");
    let (code, out) = s.mdkg(&["--as", "a", "release", &task, "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["--as", "b", "claim", &task, "--json"]);
    assert_eq!(code, 0, "{out}");

    // R2, done: closed and unheld.
    let done = new_task("Closed");
    let (code, out) = s.mdkg(&["--as", "a", "claim", &done, "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["--as", "a", "done", &done, "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["--as", "a", "release", &done, "--json"]);
    assert_eq!(code, 0, "{out}");
    no_lease(&done, "done");

    // R3: a role and a turn are still refused, with today's message.
    for named in ["role:lead", "run:a"] {
        let (code, out) = s.mdkg(&[
            "--as", "b", "lease", "request", named, "--reason", "r", "--json",
        ]);
        assert_eq!(code, 1, "{named}: {out}");
        let d = &out["diagnostics"][0];
        assert_eq!(d["code"], "usage.invalid_arguments", "{named}: {out}");
        assert_eq!(
            d["message"], "a lease request takes a node or a path, not a role or a turn",
            "{named}: {out}"
        );
    }
}

#[test]
fn done_publishes_the_done_node_on_the_graph_ref() {
    let s = Scratch::new();
    let task = with_task(&s);
    let head = s.git(&["rev-parse", "HEAD"]);
    let (code, out) = s.mdkg(&["claim", &task, "--as", "worker", "--json"]);
    assert_eq!(code, 0, "{out}");
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg(&["done", &task, "--as", "worker", "--json"]);
    assert_eq!(code, 0, "{out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_ne!(tip, before, "{out}");
    let file = format!(".mdkg/work/{task}.md");
    assert!(
        s.git(&["show", &format!("{tip}:{file}")])
            .contains("status: done")
    );
    assert_eq!(out["data"]["commit"], tip.as_str(), "{out}");
    assert!(!s.repo().join(".mdkg").exists());
    assert_eq!(s.git(&["rev-parse", "HEAD"]), head);
    // A second `done` finds it done on the graph ref: nothing published.
    let (code, again) = s.mdkg(&["done", &task, "--as", "worker", "--json"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["data"]["already_done"], true, "{again}");
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
}

#[test]
fn format_write_publishes_the_fix_on_the_graph_ref() {
    let s = Scratch::new();
    with_task(&s);
    // Keys out of their canonical order.
    let task = "task-01918900-0000-7000-8000-0000000000ab";
    put_on_graph(
        &s,
        &format!(".mdkg/work/{task}.md"),
        &format!(
            "---\ntitle: Unformatted\nid: {task}\ntype: task\nstatus: todo\ncreated: \
             2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n{}",
            common::ACTIVE_TASK_BODY
        ),
    );
    let (code, out) = s.mdkg(&["format", "--json"]);
    assert_eq!(code, 0, "{out}");
    let file = format!(".mdkg/work/{task}.md");
    assert!(
        out.to_string().contains(&file),
        "the fixture isn't canonical: {out}"
    );
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg(&["format", "--write", "--json"]);
    assert_eq!(code, 0, "{out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_ne!(tip, before, "{out}");
    assert!(!s.repo().join(".mdkg").exists());
    // Canonical now, as the graph tip has it.
    let (code, out) = s.mdkg(&["format", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.to_string().contains(&file), "{out}");
}

#[test]
fn goal_activate_publishes_on_the_graph_ref() {
    let s = Scratch::new();
    with_task(&s);
    let (code, out) = s.mdkg(&["new", "goal", "Ship the ref", "--json"]);
    assert_eq!(code, 0, "{out}");
    let goal = out["data"]["node"]["id"].as_str().expect("id").to_owned();
    let before = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg(&["goal", "activate", &goal, "--json"]);
    assert_eq!(code, 0, "{out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    assert_ne!(tip, before, "{out}");
    let (code, current) = s.mdkg(&["goal", "current", "--json"]);
    assert_eq!(code, 0, "{current}");
    assert!(current.to_string().contains(&goal), "{current}");
    assert!(!s.repo().join(".mdkg").exists());
}

#[test]
fn done_settles_a_lease_the_graph_ref_moved_under_and_keeps_that_change() {
    let s = Scratch::new();
    let task = with_task(&s);
    let (code, out) = s.mdkg(&["claim", &task, "--as", "worker", "--json"]);
    assert_eq!(code, 0, "{out}");
    // Another clone's change to the node reaches the graph ref.
    put_on_graph(
        &s,
        &format!(".mdkg/work/{task}.md"),
        &format!(
            "---\nid: {task}\ntype: task\ntitle: Graph task\nstatus: todo\ncreated: \
             2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n\n\
             Synced from elsewhere.\n"
        ),
    );
    let (code, out) = s.mdkg(&["done", &task, "--as", "worker", "--json"]);
    assert_eq!(code, 0, "{out}");
    let tip = s.git(&["rev-parse", GRAPH]);
    let file = s.git(&["show", &format!("{tip}:.mdkg/work/{task}.md")]);
    assert!(file.contains("status: done"), "{file}");
    assert!(file.contains("Synced from elsewhere."), "{file}");
    assert!(!out.to_string().contains("git merge"), "{out}");
}

#[test]
fn concurrent_news_with_one_title_each_keep_their_own_file() {
    let s = Scratch::new();
    with_task(&s);
    // Several `new`s with the same title at once: each picks its name at
    // the graph tip under the write lock, so none replaces another's file.
    let runs: Vec<_> = (0..4)
        .map(|_| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
            s.isolated(&mut cmd).current_dir(s.repo()).args([
                "new",
                "task",
                "Fix flaky tests",
                "--json",
            ]);
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("mdkg runs")
        })
        .collect();
    let mut made = Vec::new();
    for run in runs {
        let out = run.wait_with_output().expect("mdkg finishes");
        let json: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("no JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(0), "{json}");
        let id = json["data"]["node"]["id"].as_str().expect("id").to_owned();
        let path = json["data"]["node"]["path"]
            .as_str()
            .expect("path")
            .to_owned();
        made.push((id, path));
    }
    let paths: std::collections::BTreeSet<_> = made.iter().map(|(_, p)| p.clone()).collect();
    assert_eq!(paths.len(), made.len(), "a name was used twice: {made:?}");
    for (id, path) in &made {
        let file = s.git(&["show", &format!("{GRAPH}:{path}")]);
        assert!(
            file.contains(&format!("id: {id}")),
            "{path} lost {id}: {file}"
        );
    }
}

fn hint_of(v: &Value, code: &str) -> String {
    v["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["code"] == code)
        .and_then(|d| d["hint"].as_str())
        .unwrap_or_else(|| panic!("no {code} hint: {v}"))
        .to_owned()
}

/// Files set aside as unclassified are listed under
/// graph.hand_edits (an op's own unfinished copies aren't), and the hint
/// tells each source how it goes: a rescued copy is deleted, a checkout
/// file restored, a branch commit reverted.
#[test]
fn unclassified_rescues_are_listed_and_the_hint_fits_each_source() {
    let s = Scratch::new();
    let _task = with_task(&s);
    let rescued = s.repo().join(".git/mdkg/graph/rescued");
    let marker = |kind: &str, id: &str| {
        let folder = rescued.join(format!("20261103T000000Z-0a1b-{kind}-{id}"));
        fs::create_dir_all(folder.join("files/.mdkg/work")).unwrap();
        fs::write(folder.join("files/.mdkg/work/stray.md"), "stray\n").unwrap();
        let record = serde_json::json!({"v": 1, "id": id, "op": "update", "actor": "a",
            "paths": [], "kind": kind});
        fs::write(folder.join("UNFINISHED.json"), record.to_string()).unwrap();
        folder
    };
    let unclassified = marker("unclassified", "req-1");
    let unfinished = marker("unfinished", "req-2");
    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let listed: Vec<String> = status["data"]["graph"]["hand_edits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["at"].as_str().map(str::to_owned))
        .collect();
    let named = |f: &PathBuf| {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        listed.iter().any(|l| l.ends_with(&name))
    };
    assert!(named(&unclassified), "{status}");
    assert!(!named(&unfinished), "{status}");
    let hint = hint_of(&status, "graph.hand_edits");
    for part in [
        "only after the save succeeds",
        "a rescued copy is deleted",
        "`git restore --staged --worktree -- <path>`",
        "and only those, are taken back to the code base in a new commit",
        "status keeps listing that commit while it's on the branch and not in the local code base",
        "after a squash or rebase merge until the branch is rebased onto it",
        "`-unclassified-` folder, whose files no importer takes",
        "remove a rescue folder once nothing in it is wanted",
    ] {
        assert!(
            hint.to_lowercase().contains(&part.to_lowercase()),
            "{part}: {hint}"
        );
    }
    // Doctor classifies each folder and gives each kind its own advice:
    // an unfinished write is rerun, never saved by hand.
    let (_, doctor) = s.mdkg(&["doctor", "--json"]);
    let check = doctor["data"]["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"] == "graph.cache")
        .unwrap_or_else(|| panic!("graph.cache check: {doctor}"));
    let message = check["summary"].as_str().unwrap_or_default();
    assert!(
        message.contains("1 unclassified") && message.contains("1 from an unfinished write"),
        "{doctor}"
    );
    let doctored = check["hint"].as_str().unwrap_or_default();
    let lines: Vec<&str> = doctored.lines().collect();
    assert_eq!(lines.len(), 2, "{doctored}");
    assert!(lines[0].contains("no importer takes"), "{doctored}");
    assert!(!lines[0].contains("node save"), "{doctored}");
    assert!(lines[1].contains("Run that command again"), "{doctored}");
    assert!(!lines[1].contains("node save"), "{doctored}");
}

/// A tracked node edited in the checkout gets the same full
/// advice from status and doctor, and it puts the tracked file back with
/// `git restore`, never a deletion.
#[test]
fn a_checkout_edit_gets_the_same_advice_from_status_and_doctor() {
    let s = Scratch::new();
    let task = with_task(&s);
    let leaf = format!(".mdkg/work/{task}.md");
    let text = s.git(&["show", &format!("{GRAPH}:{leaf}")]);
    fs::create_dir_all(s.repo().join(".mdkg/work")).unwrap();
    fs::write(s.repo().join(&leaf), format!("{text}\n")).unwrap();
    s.git(&["add", &leaf]);
    s.git(&["commit", "-q", "-m", "a tracked node"]);
    fs::write(s.repo().join(&leaf), format!("{text}\na checkout edit\n")).unwrap();
    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let listed = hint_of(&status, "graph.hand_edits");
    let (_, doctor) = s.mdkg(&["doctor", "--json"]);
    let check = doctor["data"]["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"] == "graph.hand_edits")
        .unwrap_or_else(|| panic!("graph.hand_edits check: {doctor}"));
    assert_eq!(check["status"], "warning", "{doctor}");
    assert_eq!(check["hint"].as_str().unwrap_or_default(), listed);
    assert!(
        listed.contains("`git restore --staged --worktree -- <path>`"),
        "{listed}"
    );
    assert!(!listed.contains("delete the edited file"), "{listed}");
}

/// `node edit` reads a non-UTF-8 `info/exclude` by bytes, finds the rule
/// already there, and adds no second copy.
#[test]
fn node_edit_keeps_a_non_utf8_exclude_with_the_rule() {
    let s = Scratch::new();
    let task = with_task(&s);
    let exclude = s.repo().join(".git/info/exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    let original: &[u8] = b"# caf\xe9\n/.mdkg-edit/\n";
    fs::write(&exclude, original).unwrap();
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--json"]);
    assert_eq!(code, 0, "{edit}");
    assert_eq!(fs::read(&exclude).unwrap(), original);
}

/// `node edit` uses install's writer, so a read-only exclude whose rule a
/// later negation undoes is left alone, with the warning, never replaced or
/// given another mode.
#[test]
fn node_edit_leaves_a_read_only_exclude_alone() {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new();
    let task = with_task(&s);
    let exclude = s.repo().join(".git/info/exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    let negated = "/.mdkg-edit/\n!.*\n";
    fs::write(&exclude, negated).unwrap();
    fs::set_permissions(&exclude, fs::Permissions::from_mode(0o444)).unwrap();
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--json"]);
    let mode = fs::metadata(&exclude).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(&exclude, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(code, 0, "{edit}");
    assert!(edit.to_string().contains("graph.edit_unexcluded"), "{edit}");
    assert_eq!(fs::read_to_string(&exclude).unwrap(), negated);
    assert_eq!(mode, 0o444);
}

/// B15: a hand edit in the graph cache is set aside, `status` reports it
/// under graph.hand_edits, status, the read that rescued it and doctor
/// give the same hint, and following it publishes the change.
#[test]
fn hand_edit_reported_by_status() {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new();
    let task = with_task(&s);
    // Populate the cache to edit. A cold `show` uses a temporary copy.
    let (code, out) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{out}");
    let cache = mdkg_graph::cache::Cache::open(&s.repo()).unwrap();
    let cached = cache.root().join(format!(".mdkg/work/{task}.md"));
    fs::set_permissions(&cached, fs::Permissions::from_mode(0o600)).unwrap();
    let mut body = fs::read_to_string(&cached).unwrap();
    body.push_str("a hand edit\n");
    fs::write(&cached, body).unwrap();

    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let edits = status["data"]["graph"]["hand_edits"]
        .as_array()
        .unwrap_or_else(|| panic!("hand_edits listed: {status}"));
    assert!(edits.iter().any(|e| e["source"] == "rescued"), "{status}");
    let rescued = hint_of(&status, "graph.cache_edit");
    let listed = hint_of(&status, "graph.hand_edits");
    let (_, doctor) = s.mdkg(&["doctor", "--json"]);
    let check = doctor["data"]["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"] == "graph.cache")
        .unwrap_or_else(|| panic!("graph.cache check: {doctor}"));
    assert_eq!(check["status"], "warning", "{doctor}");
    let doctored = check["hint"].as_str().unwrap_or_default().to_owned();
    // One advice, wherever it's given: the whole text after the folder
    // prefix.
    let advice = |h: &str| {
        h.strip_prefix("the files are at ")
            .and_then(|r| r.split_once("; ").map(|(_, a)| a))
            .unwrap_or(h)
            .to_owned()
    };
    assert!(listed.contains("never reads them"), "{listed}");
    assert!(listed.contains("node save <id>"), "{listed}");
    assert!(listed.contains("status --json"), "{listed}");
    assert_eq!(advice(&rescued), advice(&listed));
    assert_eq!(advice(&doctored), advice(&listed));

    // Following it publishes the change: edit, apply, save.
    let (code, edit) = s.mdkg(&["node", "edit", &task, "--json"]);
    assert_eq!(code, 0, "{edit}");
    let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
    let mut body = fs::read_to_string(&copy).expect("copy");
    body.push_str("a hand edit\n");
    fs::write(&copy, body).expect("edit");
    let (code, saved) = s.mdkg(&["node", "save", &task, "--json"]);
    assert_eq!(code, 0, "{saved}");
    assert!(
        s.git(&["show", &format!("{GRAPH}:.mdkg/work/{task}.md")])
            .contains("a hand edit")
    );
}

/// A clone with code on its branch and no graph, not in ref mode yet:
/// `init --setup` takes it there.
fn plain_clone(s: &Scratch, identity: bool) {
    common::test_git::init(&s.repo(), "trunk");
    if identity {
        s.git(&["config", "user.name", "Graph Test"]);
        s.git(&["config", "user.email", "graph@example.invalid"]);
    } else {
        s.git(&["config", "--local", "--unset", "user.name"]);
        s.git(&["config", "--local", "--unset", "user.email"]);
    }
    fs::write(s.repo().join("code.rs"), "fn main() {}\n").expect("code");
    s.git(&["add", "code.rs"]);
    s.git(&[
        "-c",
        "user.name=Graph Test",
        "-c",
        "user.email=graph@example.invalid",
        "commit",
        "-q",
        "-m",
        "code",
    ]);
}

fn mdkg_keys(s: &Scratch) -> String {
    s.try_git(&["config", "--get-regexp", "^mdkg\\."])
        .unwrap_or_default()
}

/// `init --setup` starts the graph on the graph ref,
/// in ref mode, with no commit on the checked-out branch and nothing
/// written into the checkout; a dry run writes nothing at all.
#[test]
fn init_setup_starts_the_graph_on_the_graph_ref_without_a_branch_commit() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let head = s.git(&["rev-parse", "HEAD"]);
    let (code, dry) = s.mdkg(&["init", "--setup", "local", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{dry}");
    assert_eq!(dry["data"]["dry_run"], true, "{dry}");
    assert_eq!(dry["data"]["setup"], "local", "{dry}");
    assert!(
        s.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
            .is_none(),
        "{dry}"
    );
    assert_eq!(mdkg_keys(&s), "", "a dry run writes no key");
    assert!(
        dry.to_string()
            .contains("identity for that commit is checked"),
        "the preview says what it doesn't check: {dry}"
    );
    assert_shipped_skills(&dry, None, true);
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--work", "shared", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["setup"], "local", "{out}");
    assert_eq!(out["data"]["graph_ref"], DEFAULT_GRAPH, "{out}");
    assert_shipped_skills(&out, Some(&s), true);
    assert_eq!(
        s.git(&["rev-parse", "HEAD"]),
        head,
        "no commit on the branch"
    );
    assert_eq!(
        s.git(&["status", "--porcelain"]),
        "",
        "the checkout is unchanged"
    );
    assert!(!s.repo().join(".mdkg").exists());
    assert_eq!(s.git(&["config", "mdkg.graph.ref"]), DEFAULT_GRAPH);
    assert!(s.try_git(&["config", "mdkg.graph.remote"]).is_none());
    let graph_id = out["data"]["graph_id"].as_str().expect("id");
    assert_eq!(
        s.git(&["config", &format!("mdkg.graph.{graph_id}.ref")]),
        DEFAULT_GRAPH
    );
    assert!(
        !out.to_string().contains("there's no graph yet"),
        "no stale note: {out}"
    );
    let (code, status) = s.mdkg(&["status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let (code, new) = s.mdkg(&["new", "task", "First", "--json"]);
    assert_eq!(code, 0, "{new}");
    assert_eq!(
        s.git(&["rev-parse", "HEAD"]),
        head,
        "still no branch commit"
    );
    // A second init --setup has nothing to choose.
    let (code, again) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{again}");
    assert_eq!(again["diagnostics"][0]["code"], "init.conflict", "{again}");
    let hint = again["diagnostics"][0]["hint"].as_str().expect("hint");
    assert!(
        hint.contains("init` (without --setup, and with the same --work"),
        "{again}"
    );
}

/// Whether init's report lists every shipped skill (or, with
/// `seeded == false`, none) and, once published, whether the graph ref
/// holds each as the binary ships it (or doesn't hold it).
fn assert_shipped_skills(report: &Value, published: Option<&Scratch>, seeded: bool) {
    let changes = report["data"]["changes"].as_array().expect("changes");
    for shipped in &SHIPPED_SKILLS {
        assert_eq!(
            changes.iter().any(|c| c["path"] == shipped.path),
            seeded,
            "{}: {report}",
            shipped.path
        );
        if let Some(s) = published {
            let at = format!("{DEFAULT_GRAPH}:{}", shipped.path);
            match s.try_git(&["show", &at]) {
                Some(text) if seeded => assert_eq!(text, shipped.text.trim(), "{at}"),
                None if !seeded => {}
                other => panic!("{at}: {other:?}"),
            }
        }
    }
}

/// `init --setup --graph-only` previews and publishes the graph without
/// any shipped skill.
#[test]
fn init_setup_graph_only_publishes_no_shipped_skill() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let words = [
        "init",
        "--setup",
        "local",
        "--work",
        "shared",
        "--graph-only",
    ];
    let (code, dry) = s.mdkg(&[&words[..], &["--dry-run", "--json"]].concat());
    assert_eq!(code, 0, "{dry}");
    assert_shipped_skills(&dry, None, false);
    let (code, out) = s.mdkg(&[&words[..], &["--json"]].concat());
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["graph_ref"], DEFAULT_GRAPH, "{out}");
    assert_shipped_skills(&out, Some(&s), false);
}

/// Each refusal comes before anything is written: a checkout that has a
/// graph, an existing graph ref, a professional setup without its remote,
/// --in-checkout alongside it, and a failure before the graph ref is
/// published, which puts the keys back.
#[test]
fn init_setup_refuses_before_writing_and_rolls_back_a_failed_creation() {
    // A professional setup needs --graph-remote; install's own refusal.
    let s = Scratch::new();
    plain_clone(&s, true);
    let (code, out) = s.mdkg(&["init", "--setup", "professional", "--json"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(mdkg_keys(&s), "", "{out}");
    assert!(
        s.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
            .is_none()
    );
    // --in-checkout says the opposite.
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--in-checkout", "--json"]);
    assert_eq!(code, 1, "{out}");
    // An existing graph ref is install's to adopt.
    s.git(&["branch", "mdkg-graph"]);
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    assert!(
        out["diagnostics"][0]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("install --setup local")),
        "{out}"
    );
    s.git(&["branch", "-D", "mdkg-graph"]);
    assert_eq!(mdkg_keys(&s), "");
    // A checkout with a graph (checkout mode's init) is moved by install.
    let (code, out) = s.mdkg(&["init", "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["init", "--setup", "personal", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    assert!(
        out["diagnostics"][0]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("install --setup personal")),
        "{out}"
    );
    assert!(s.try_git(&["config", "mdkg.graph.ref"]).is_none(), "{out}");

    // No git identity: preflight refuses before setup or graph creation,
    // so the clone stays in checkout mode with no key written.
    let t = Scratch::named("setup-rollback");
    plain_clone(&t, false);
    let (code, out) = t.mdkg(&["init", "--setup", "local", "--json"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(
        out["diagnostics"][0]["code"], "graph.identity_unset",
        "{out}"
    );
    assert_eq!(mdkg_keys(&t), "", "keys put back: {out}");
    assert!(
        t.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
            .is_none()
    );
    // With an identity, the same command then succeeds.
    t.git(&["config", "user.name", "Graph Test"]);
    t.git(&["config", "user.email", "graph@example.invalid"]);
    let (code, out) = t.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
}

/// Missing commit identity must not leave a store, locks, objects or an
/// exclude rule behind, including when only half the identity is configured.
#[test]
fn init_setup_missing_identity_leaves_git_unchanged() {
    fn snapshot(root: &std::path::Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn visit(
            root: &std::path::Path,
            path: &std::path::Path,
            files: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
        ) {
            for entry in fs::read_dir(path).expect("read directory") {
                let path = entry.expect("entry").path();
                let relative = path.strip_prefix(root).expect("relative").to_owned();
                if path.is_dir() {
                    files.insert(relative, None);
                    visit(root, &path, files);
                } else {
                    files.insert(relative, Some(fs::read(path).expect("read file")));
                }
            }
        }
        let mut files = std::collections::BTreeMap::new();
        visit(root, root, &mut files);
        files
    }
    for work in ["local", "shared"] {
        for field in [None, Some("user.name"), Some("user.email")] {
            let s = Scratch::new();
            plain_clone(&s, false);
            if let Some(key) = field {
                let value = if key == "user.name" {
                    "Graph Test"
                } else {
                    "graph@example.invalid"
                };
                s.git(&["config", key, value]);
            }
            let git = s.repo().join(".git");
            let before = snapshot(&git);
            let (code, out) = s.mdkg(&["init", "--setup", "local", "--work", work, "--json"]);
            assert_ne!(code, 0, "{out}");
            assert_eq!(
                out["diagnostics"][0]["code"], "graph.identity_unset",
                "{out}"
            );
            let after = snapshot(&git);
            let changed: std::collections::BTreeSet<_> = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .collect();
            assert!(
                changed.is_empty(),
                "git paths changed with {field:?}, {work}: {changed:?}; {out}"
            );
            assert!(!s.repo().join(".mdkg").exists());
        }
    }
}

/// Init does not silently hide a caller's files in its edit-copy location.
#[test]
fn init_setup_refuses_to_hide_existing_untracked_edit_files() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let file = s.repo().join(".mdkg-edit/nested/user.md");
    fs::create_dir_all(file.parent().expect("parent")).expect("directory");
    fs::write(&file, "keep this visible\n").expect("file");
    let exclude = s.repo().join(".git/info/exclude");
    let before = fs::read(&exclude).expect("exclude");
    for dry in [true, false] {
        let mut args = vec!["init", "--setup", "local", "--json"];
        if dry {
            args.push("--dry-run");
        }
        let (code, out) = s.mdkg(&args);
        assert_ne!(code, 0, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "init.conflict", "{out}");
        assert!(
            out.to_string().contains("untracked files in .mdkg-edit/"),
            "{out}"
        );
        assert_eq!(fs::read(&exclude).expect("exclude"), before);
        assert!(!s.repo().join(".git/mdkg").exists());
        assert_eq!(mdkg_keys(&s), "");
        assert!(s.git(&["status", "--porcelain"]).contains(".mdkg-edit/"));
        assert_eq!(
            fs::read_to_string(&file).expect("file"),
            "keep this visible\n"
        );
    }
    // A deliberate existing ignore rule is respected; init changes no file.
    let mut ignored = before;
    ignored.extend_from_slice(b"\n/.mdkg-edit/\n");
    fs::write(&exclude, &ignored).expect("exclude");
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(fs::read(&exclude).expect("exclude"), ignored);
    assert_eq!(
        fs::read_to_string(file).expect("file"),
        "keep this visible\n"
    );
}

/// The ignore rule is clone-wide, so visible edit files in a linked worktree
/// outside the invoking checkout must be protected by the same preflight.
#[test]
fn init_setup_refuses_to_hide_linked_worktrees_untracked_edit_files() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let linked = s.0.join("outside");
    let linked_text = linked.to_str().expect("path");
    s.git(&["worktree", "add", "-q", "-b", "worker", linked_text]);
    let file = linked.join(".mdkg-edit/nested/user.md");
    fs::create_dir_all(file.parent().expect("parent")).expect("directory");
    fs::write(&file, "keep this visible\n").expect("file");
    let exclude = s.repo().join(".git/info/exclude");
    let before = fs::read(&exclude).expect("exclude");
    for dry in [false, true] {
        let mut args = vec!["init", "--setup", "local", "--json"];
        if dry {
            args.push("--dry-run");
        }
        let (code, out) = s.mdkg(&args);
        assert_ne!(code, 0, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "init.conflict", "{out}");
        assert!(
            out.to_string().contains("untracked files in .mdkg-edit/"),
            "{out}"
        );
        assert!(
            out.to_string().contains(linked_text),
            "names the affected worktree: {out}"
        );
        assert_eq!(fs::read(&exclude).expect("exclude"), before);
        assert!(!s.repo().join(".git/mdkg").exists());
        assert_eq!(mdkg_keys(&s), "");
        assert!(
            s.git(&["-C", linked_text, "status", "--porcelain"])
                .contains(".mdkg-edit/")
        );
        assert_eq!(
            fs::read_to_string(&file).expect("file"),
            "keep this visible\n"
        );
    }
    // A per-worktree ignore rule means these files are already deliberately
    // hidden. No false refusal when adding the shared exclusion afterward.
    fs::write(linked.join(".gitignore"), "/.mdkg-edit/\n").expect("ignore");
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        fs::read_to_string(file).expect("file"),
        "keep this visible\n"
    );
}

/// init at a graph checkout made by hand is refused as before, and the
/// hint now names `init --setup`.
#[test]
fn init_at_a_hand_made_graph_worktree_names_init_setup() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let view = s.repo().join(".worktrees/graph");
    s.git(&[
        "worktree",
        "add",
        "-q",
        "--orphan",
        "-b",
        "mdkg-graph",
        view.to_str().expect("utf-8"),
    ]);
    let (code, out) = s.mdkg(&["init", "--root", view.to_str().expect("utf-8"), "--json"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(
        out["diagnostics"][0]["code"], "install.unsupported_layout",
        "{out}"
    );
    let hint = out["diagnostics"][0]["hint"].as_str().expect("hint");
    assert!(hint.contains("init --setup"), "{out}");
}

/// A graph fetched from the setup's own graph remote is install's to
/// adopt: init --setup refuses it, with --new-graph too, and starts no
/// graph.
#[test]
fn init_setup_refuses_a_graph_on_its_own_graph_remote_even_with_new_graph() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
    // A clone of it has origin/mdkg-sync and no graph of its own.
    let t = Scratch::named("second");
    fs::remove_dir(t.repo()).expect("empty");
    s.git(&[
        "clone",
        "-q",
        s.repo().to_str().expect("utf-8"),
        t.repo().to_str().expect("utf-8"),
    ]);
    t.git(&["config", "user.name", "Graph Test"]);
    t.git(&["config", "user.email", "graph@example.invalid"]);
    assert!(
        t.try_git(&[
            "rev-parse",
            "-q",
            "--verify",
            "refs/remotes/origin/mdkg-sync"
        ])
        .is_some()
    );
    for extra in [
        &[][..],
        &["--new-graph"][..],
        &["--new-graph", "--dry-run"][..],
    ] {
        let mut args = vec!["init", "--setup", "personal"];
        args.extend_from_slice(extra);
        args.push("--json");
        let (code, out) = t.mdkg(&args);
        assert_eq!(code, 1, "{extra:?}: {out}");
        assert_eq!(
            out["diagnostics"][0]["code"], "init.graph_fetched",
            "{extra:?}: {out}"
        );
        assert_eq!(mdkg_keys(&t), "", "{extra:?}: no key");
        assert!(
            t.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
                .is_none()
        );
    }
    let (_, out) = t.mdkg(&["init", "--setup", "personal", "--new-graph", "--json"]);
    assert!(
        out["diagnostics"][0]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("install --setup personal")),
        "{out}"
    );
}

/// A nested checkout-mode graph is refused: ref mode is clone-wide, so
/// `sub` would read the new root graph.
#[test]
fn init_setup_refuses_a_nested_checkout_graph() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let sub = s.repo().join("sub");
    fs::create_dir_all(&sub).expect("sub");
    let (code, out) = s.mdkg(&["init", "--root", sub.to_str().expect("utf-8"), "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("sub/.mdkg/config.json")),
        "{out}"
    );
    assert!(
        out["diagnostics"][0]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("move only a root") && !h.contains("moves the checkout")),
        "{out}"
    );
    assert_eq!(mdkg_keys(&s), "", "{out}");
    assert!(
        s.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
            .is_none()
    );
    // Ignored, it's still found.
    fs::write(s.repo().join(".gitignore"), "sub/.mdkg/\n").expect("ignore");
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    // Committed, then its removal staged: HEAD still has it.
    fs::remove_file(s.repo().join(".gitignore")).expect("unignore");
    s.git(&["add", "sub/.mdkg/config.json"]);
    s.git(&["commit", "-q", "-m", "nested graph"]);
    s.git(&["rm", "-q", "--cached", "sub/.mdkg/config.json"]);
    fs::rename(sub.join(".mdkg"), s.repo().join("moved-aside")).expect("aside");
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    assert_eq!(mdkg_keys(&s), "", "{out}");
}

/// A root graph only in the index (staged, then removed from disk) is
/// on neither disk nor HEAD, and is still refused.
#[test]
fn init_setup_refuses_a_root_graph_only_in_the_index() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let (code, out) = s.mdkg(&["init", "--in-checkout", "--json"]);
    assert_eq!(code, 0, "{out}");
    // A deleted name that is also a glob matching the README.
    let glob = s.repo().join(".mdkg/READM[E].md");
    fs::write(&glob, "glob-named\n").expect("glob file");
    s.git(&["add", ".mdkg"]);
    fs::remove_file(&glob).expect("remove glob file");
    // An unstaged edit beside the deleted config survives the hint's
    // recovery.
    let readme = s.repo().join(".mdkg/README.md");
    let edited = format!(
        "{}\nlocal edit\n",
        fs::read_to_string(&readme).expect("readme")
    );
    fs::write(&readme, &edited).expect("edit");
    fs::remove_file(s.repo().join(".mdkg/config.json")).expect("remove");
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("staged but missing")),
        "{out}"
    );
    assert_eq!(mdkg_keys(&s), "", "{out}");
    assert!(
        s.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
            .is_none()
    );
    // The hint's recovery works: restore, commit, install --setup moves
    // it.
    let hint = out["diagnostics"][0]["hint"].as_str().expect("hint");
    assert!(!hint.contains("rm -r"), "{out}");
    let restore = hint
        .split('`')
        .find(|part| part.starts_with("git ls-files -d"))
        .expect("restore command");
    let ran = Command::new("sh")
        .arg("-c")
        .arg(restore)
        .current_dir(s.repo())
        .output()
        .expect("sh runs");
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    assert!(s.repo().join(".mdkg/config.json").is_file());
    assert_eq!(
        fs::read_to_string(&glob).expect("glob file"),
        "glob-named\n"
    );
    assert_eq!(fs::read_to_string(&readme).expect("readme"), edited);
    s.git(&["add", ".mdkg"]);
    s.git(&["commit", "-q", "-m", "graph"]);
    let (code, out) = s.mdkg(&["install", "--setup", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
}

/// A root config that isn't a readable file (a dangling link), untracked
/// or staged, is refused as that, not as a staged graph.
#[cfg(unix)]
#[test]
fn init_setup_names_a_dangling_root_config_link() {
    let s = Scratch::new();
    plain_clone(&s, true);
    fs::create_dir_all(s.repo().join(".mdkg")).expect("folder");
    std::os::unix::fs::symlink("missing.json", s.repo().join(".mdkg/config.json")).expect("link");
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    let message = out["diagnostics"][0]["message"].as_str().expect("message");
    assert!(message.contains("isn't a readable file"), "{out}");
    assert!(!message.contains("staged"), "{out}");
    assert_eq!(mdkg_keys(&s), "", "{out}");
    // Staged: the index has it, and lstat still finds the link.
    s.git(&["add", ".mdkg/config.json"]);
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    let message = out["diagnostics"][0]["message"].as_str().expect("message");
    assert!(message.contains("isn't a readable file"), "{out}");
    assert_eq!(mdkg_keys(&s), "", "{out}");
    // The hint's recovery: remove and unstage, then init --setup runs.
    let hint = out["diagnostics"][0]["hint"].as_str().expect("hint");
    assert!(
        hint.contains("git rm -q --cached .mdkg/config.json"),
        "{out}"
    );
    fs::remove_file(s.repo().join(".mdkg/config.json")).expect("remove link");
    s.git(&["rm", "-q", "--cached", ".mdkg/config.json"]);
    // A staged regular config whose working copy became a dangling link
    // is restored, never unstaged.
    let t = Scratch::named("staged-regular");
    plain_clone(&t, true);
    let (code, out) = t.mdkg(&["init", "--in-checkout", "--json"]);
    assert_eq!(code, 0, "{out}");
    t.git(&["add", ".mdkg/config.json"]);
    let staged = t.git(&["show", ":.mdkg/config.json"]);
    fs::remove_file(t.repo().join(".mdkg/config.json")).expect("remove config");
    std::os::unix::fs::symlink("missing.json", t.repo().join(".mdkg/config.json")).expect("link");
    let (code, out) = t.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    let hint = out["diagnostics"][0]["hint"].as_str().expect("hint");
    assert!(!hint.contains("rm -q --cached"), "{out}");
    assert!(hint.contains("git restore -- .mdkg/config.json"), "{out}");
    t.git(&["restore", "--", ".mdkg/config.json"]);
    assert_eq!(
        fs::read_to_string(t.repo().join(".mdkg/config.json")).expect("restored"),
        format!("{staged}\n")
    );
    let (code, out) = t.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
}

/// The setup's own destination follows a hand-set mdkg.graph.remoteRef:
/// a fetched origin/team-graph is refused, --new-graph too.
#[test]
fn init_setup_refuses_a_fetched_branch_at_its_configured_remote_ref() {
    let s = Scratch::new();
    plain_clone(&s, true);
    s.git(&["branch", "team-graph"]);
    let t = Scratch::named("second");
    fs::remove_dir(t.repo()).expect("empty");
    s.git(&[
        "clone",
        "-q",
        s.repo().to_str().expect("utf-8"),
        t.repo().to_str().expect("utf-8"),
    ]);
    t.git(&["config", "user.name", "Graph Test"]);
    t.git(&["config", "user.email", "graph@example.invalid"]);
    t.git(&["config", "mdkg.graph.remoteRef", "refs/heads/team-graph"]);
    let (code, out) = t.mdkg(&["init", "--setup", "personal", "--new-graph", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.graph_fetched", "{out}");
    assert!(
        out["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("refs/remotes/origin/team-graph")),
        "{out}"
    );
    assert!(
        t.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
            .is_none()
    );
    assert!(t.try_git(&["config", "mdkg.graph.ref"]).is_none(), "{out}");
    // The hint doesn't promise an adoption install wouldn't do.
    let hint = out["diagnostics"][0]["hint"].as_str().expect("hint");
    assert!(hint.contains("doesn't adopt from checkout mode"), "{out}");
    assert!(!hint.contains("adopts it"), "{out}");
}

/// A linked worktree under an ignored `.worktrees/` holds no graph, and
/// init --setup isn't refused for it.
#[test]
fn init_setup_ignores_an_ignored_linked_worktree_without_a_graph() {
    let s = Scratch::new();
    plain_clone(&s, true);
    fs::write(s.repo().join(".gitignore"), ".worktrees/\n").expect("ignore");
    s.git(&["add", ".gitignore"]);
    s.git(&["commit", "-q", "-m", "ignore worktrees"]);
    let lane = s.repo().join(".worktrees/lane");
    s.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "lane",
        lane.to_str().expect("utf-8"),
    ]);
    let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["setup"], "local", "{out}");
}

/// A linked worktree, ignored or outside the checkout, whose branch has a
/// checkout-mode graph refuses init --setup: the config it changes is
/// shared.
#[test]
fn init_setup_refuses_a_linked_worktree_with_a_graph() {
    let s = Scratch::new();
    plain_clone(&s, true);
    fs::write(s.repo().join(".gitignore"), ".worktrees/\n").expect("ignore");
    s.git(&["add", ".gitignore"]);
    s.git(&["commit", "-q", "-m", "ignore worktrees"]);
    let lane = s.repo().join(".worktrees/lane");
    s.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "lane",
        lane.to_str().expect("utf-8"),
    ]);
    // On disk only (not committed in the lane).
    let (code, out) = s.mdkg(&[
        "init",
        "--in-checkout",
        "--root",
        lane.to_str().expect("utf-8"),
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let refused = |s: &Scratch| {
        let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
        assert_eq!(code, 1, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
        assert!(
            out["diagnostics"][0]["message"]
                .as_str()
                .is_some_and(|m| m.contains("linked worktree") && m.contains("lane")),
            "{out}"
        );
        assert_eq!(mdkg_keys(s), "", "{out}");
        assert!(
            s.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
                .is_none()
        );
    };
    refused(&s);
    // Committed on the lane branch, then removed from its disk: its HEAD
    // still has it.
    let lane_git = |args: &[&str]| {
        let mut all = vec!["-C", lane.to_str().expect("utf-8")];
        all.extend_from_slice(args);
        s.git(&all);
    };
    lane_git(&["add", ".mdkg"]);
    lane_git(&["commit", "-q", "-m", "lane graph"]);
    fs::rename(lane.join(".mdkg"), s.repo().join("lane-graph-aside")).expect("aside");
    refused(&s);
}

/// A linked worktree outside the checkout gets the same scan as the
/// checkout: a nested graph, and a root graph only in its index, refuse
/// init --setup, and the hint warns before `git worktree remove`.
#[test]
fn init_setup_scans_an_outside_linked_worktree_like_the_checkout() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let outside = Scratch::named("outside");
    fs::remove_dir(outside.repo()).expect("empty");
    let wt = outside.repo();
    s.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "svc",
        wt.to_str().expect("utf-8"),
    ]);
    let wt_git = |args: &[&str]| {
        let mut all = vec!["-C", wt.to_str().expect("utf-8")];
        all.extend_from_slice(args);
        s.git(&all);
    };
    let refused = |s: &Scratch, needle: &str| {
        let (code, out) = s.mdkg(&["init", "--setup", "local", "--json"]);
        assert_eq!(code, 1, "{out}");
        assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
        let message = out["diagnostics"][0]["message"].as_str().expect("message");
        assert!(
            message.contains("linked worktree") && message.contains(needle),
            "{out}"
        );
        let hint = out["diagnostics"][0]["hint"].as_str().expect("hint");
        assert!(
            hint.contains("somewhere safe") && hint.contains("deletes them"),
            "{out}"
        );
        assert_eq!(mdkg_keys(s), "", "{out}");
        assert!(
            s.try_git(&["rev-parse", "-q", "--verify", DEFAULT_GRAPH])
                .is_none()
        );
    };
    // Nested, untracked.
    let api = wt.join("services/api");
    fs::create_dir_all(&api).expect("api");
    let (code, out) = s.mdkg(&["init", "--root", api.to_str().expect("utf-8"), "--json"]);
    assert_eq!(code, 0, "{out}");
    refused(&s, "services/api/.mdkg/config.json");
    // A root graph only in the worktree's index.
    fs::remove_dir_all(wt.join("services")).expect("clear");
    let (code, out) = s.mdkg(&[
        "init",
        "--in-checkout",
        "--root",
        wt.to_str().expect("utf-8"),
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    wt_git(&["add", ".mdkg"]);
    fs::remove_dir_all(wt.join(".mdkg")).expect("remove");
    refused(&s, ".mdkg/config.json");
}

/// Run from a linked worktree, a graph in the main checkout is named as
/// the main checkout's, with no `git worktree remove` hint.
#[test]
fn init_setup_from_a_linked_worktree_names_the_main_checkouts_graph() {
    let s = Scratch::new();
    plain_clone(&s, true);
    let (code, out) = s.mdkg(&["init", "--in-checkout", "--json"]);
    assert_eq!(code, 0, "{out}");
    s.git(&["add", ".mdkg"]);
    s.git(&["commit", "-q", "-m", "graph"]);
    let other = Scratch::named("lane");
    fs::remove_dir(other.repo()).expect("empty");
    let wt = other.repo();
    s.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "lane",
        wt.to_str().expect("utf-8"),
    ]);
    // The lane's own branch drops the graph, so only the main checkout has it.
    let wt_git = |args: &[&str]| {
        let mut all = vec!["-C", wt.to_str().expect("utf-8")];
        all.extend_from_slice(args);
        s.git(&all);
    };
    wt_git(&["rm", "-q", "-r", ".mdkg"]);
    wt_git(&["commit", "-q", "-m", "no graph here"]);
    let (code, out) = other.mdkg(&["init", "--setup", "local", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["diagnostics"][0]["code"], "init.exists", "{out}");
    let message = out["diagnostics"][0]["message"].as_str().expect("message");
    assert!(message.contains("main checkout"), "{out}");
    let hint = out["diagnostics"][0]["hint"].as_str().expect("hint");
    assert!(!hint.contains("worktree remove"), "{out}");
    assert!(s.try_git(&["config", "mdkg.graph.ref"]).is_none(), "{out}");
}

/// In ref mode, `goal next` checks a reviewed head against the graph ref,
/// where work settles, never against the code branch: a head only on the
/// code branch is still `in review`, and one on the graph ref is `merged,
/// not closed`.
#[test]
fn goal_next_reads_a_reviewed_head_as_merged_only_on_the_graph_ref() {
    let s = Scratch::new();
    let task = with_task(&s);
    // The code branch is the main ref, so a check against the main ref
    // would read the code commit below as merged.
    s.git(&["config", "mdkg.mainRef", "trunk"]);
    let goal = "goal-01918900-0000-7000-8000-0000000000bb";
    put_on_graph(
        &s,
        &format!(".mdkg/work/{goal}.md"),
        &format!(
            "---\nid: {goal}\ntype: goal\ntitle: Graph goal\nstatus: todo\n\
             goal_state: active\ngoal_condition: Done\nscope_refs: [{task}]\n\
             created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\nGoal.\n"
        ),
    );
    let next = |s: &Scratch| {
        let (code, out) = s.mdkg(&["--as", "wrk", "goal", "next", goal, "--json"]);
        assert_eq!(code, 0, "{out:#}");
        out["data"].clone()
    };
    let data = next(&s);
    assert_eq!(data["node"]["id"], task.as_str(), "offered: {data:#}");
    let review = |s: &Scratch, range: &str, id: &str| {
        let (code, out) = s.mdkg(&[
            "--as",
            "orchestrator",
            "msg",
            "send",
            "--kind",
            "review_request",
            "--to",
            "rev",
            "--node",
            &task,
            "--range",
            range,
            "--id",
            id,
            "--text",
            "Review it",
            "--json",
        ]);
        assert_eq!(code, 0, "{out:#}");
    };
    // A head on the code branch, which isn't where work settles.
    let base = s.git(&["rev-parse", "trunk"]);
    fs::write(s.repo().join("code.rs"), "fn main() { work() }\n").expect("code");
    s.git(&["commit", "-qam", &format!("work\n\nTask: {task}")]);
    let head = s.git(&["rev-parse", "trunk"]);
    review(&s, &format!("{base}..{head}"), "rr-code");
    let data = next(&s);
    assert!(data["node"].is_null(), "{data:#}");
    assert_eq!(
        data["passed_over"],
        serde_json::json!([{"id": task, "reason": "in review", "heads": [head]}]),
        "{data:#}"
    );
    // A later round whose head is on the graph ref.
    let base = s.git(&["rev-parse", GRAPH]);
    put_on_graph_with_message(&s, "notes.txt", "note\n", &format!("sync\n\nTask: {task}"));
    let head = s.git(&["rev-parse", GRAPH]);
    review(&s, &format!("{base}..{head}"), "rr-graph");
    let data = next(&s);
    assert!(data["node"].is_null(), "{data:#}");
    assert_eq!(
        data["passed_over"],
        serde_json::json!([{"id": task, "reason": "merged, not closed"}]),
        "{data:#}"
    );
}

/// A ref-mode clone whose graph ref holds a task and a goal over it, with
/// `.git/mdkg` (the graph cache, lock, journal and store) made read-only for
/// `run`; returns the task and the goal.
fn read_only_clone(s: &Scratch) -> (String, String) {
    let task = with_task(s);
    let goal = "goal-01918900-0000-7000-8000-0000000000cc";
    put_on_graph(
        s,
        &format!(".mdkg/work/{goal}.md"),
        &format!(
            "---\nid: {goal}\ntype: goal\ntitle: Graph goal\nstatus: todo\n\
             goal_state: active\ngoal_condition: Done\nscope_refs: [{task}]\n\
             created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\nGoal.\n"
        ),
    );
    fs::create_dir_all(s.0.join("tmp")).expect("tmp");
    (task, goal.to_owned())
}

/// Every file under `dir`, with its length and modification time, and
/// every folder with its mode.
fn tree_state(dir: &std::path::Path) -> Vec<(PathBuf, u64, Option<std::time::SystemTime>, u32)> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let meta = e.path().symlink_metadata().expect("metadata");
            if meta.is_dir() {
                out.push((e.path(), 0, None, meta.permissions().mode()));
                stack.push(e.path());
            } else {
                out.push((e.path(), meta.len(), meta.modified().ok(), 0));
            }
        }
    }
    out.sort();
    out
}

/// Makes `.git/mdkg` read-only, as a sandbox that can't write the git
/// folder sees it.
fn freeze_state(s: &Scratch) {
    Command::new("chmod")
        .args(["-R", "a-w"])
        .arg(s.repo().join(".git/mdkg"))
        .status()
        .expect("chmod");
}

/// `args` under `--read-only`, its temporary folder the scratch's `tmp`.
fn read_only(s: &Scratch, args: &[&str]) -> (i32, Value) {
    read_only_in(s, &s.0.join("tmp"), args)
}

/// [`read_only`] with `tmp` as its temporary folder.
fn read_only_in(s: &Scratch, tmp: &std::path::Path, args: &[&str]) -> (i32, Value) {
    let mut all = vec!["--read-only"];
    all.extend_from_slice(args);
    all.push("--json");
    s.mdkg_with(&all, &[("TMPDIR", tmp.to_str().expect("utf-8"))])
}

fn codes(out: &Value) -> Vec<String> {
    out["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(str::to_owned))
        .collect()
}

fn messages(out: &Value) -> String {
    out["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["message"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A current cache is read as it is, with nothing written; show, list,
/// search and goal next all answer.
#[test]
fn read_only_reads_a_current_graph_cache_and_writes_nothing() {
    let s = Scratch::new();
    let (task, goal) = read_only_clone(&s);
    assert_eq!(s.mdkg(&["status", "--json"]).0, 0, "brings the cache up");
    let store = s.repo().join(".git/mdkg/coord.sqlite");
    let _held = store
        .exists()
        .then(|| rusqlite::Connection::open(&store).expect("hold"))
        .inspect(|c| {
            c.query_row("PRAGMA schema_version", [], |_| Ok(()))
                .expect("side files");
        });
    freeze_state(&s);
    let before = tree_state(&s.repo().join(".git"));
    let (code, show) = read_only(&s, &["show", &task]);
    assert_eq!(code, 0, "{show}");
    assert_eq!(show["data"]["node"]["title"], "Graph task");
    assert!(!messages(&show).contains("graph cache"), "{show}");
    let (code, list) = read_only(&s, &["list"]);
    assert_eq!(code, 0, "{list}");
    assert!(list.to_string().contains(&goal), "{list}");
    let (code, found) = read_only(&s, &["search", "graph", "task"]);
    assert_eq!(code, 0, "{found}");
    assert!(found.to_string().contains(&task), "{found}");
    let (code, next) = read_only(&s, &["--as", "wrk", "goal", "next", &goal]);
    assert_eq!(code, 0, "{next}");
    assert_eq!(next["data"]["node"]["id"], task.as_str(), "{next}");
    assert_eq!(
        tree_state(&s.repo().join(".git")),
        before,
        "the git folder changed"
    );
}

/// In ref mode the graph's files are the graph cache, inside the git
/// folder, which keeps no saved index: a writable search's data stays as
/// before, and a read-only search says it built its index in memory.
#[test]
fn a_read_only_search_in_ref_mode_says_it_built_its_index_in_memory() {
    let s = Scratch::new();
    let (task, _goal) = read_only_clone(&s);
    let (code, found) = s.mdkg(&["search", "graph", "task", "--json"]);
    assert_eq!(code, 0, "{found}");
    assert!(found["data"].get("index").is_none(), "{found}");
    let _held = HeldStore::new(&s);
    let (code, found) = read_only(&s, &["search", "graph", "task"]);
    assert_eq!(code, 0, "{found}");
    assert!(found.to_string().contains(&task), "{found}");
    assert_eq!(
        found["data"]["index"],
        serde_json::json!({"read": "memory", "stale": false}),
        "{found}"
    );
}

/// A late task on the graph ref: the graph cache made before it is behind
/// the tip by one file. Returns the task's id.
fn put_late_task(s: &Scratch) -> &'static str {
    let late = "task-01918900-0000-7000-8000-0000000000dd";
    put_on_graph(
        s,
        &format!(".mdkg/work/{late}.md"),
        &format!(
            "---\nid: {late}\ntype: task\ntitle: Late task\nstatus: todo\ncreated: \
             2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n"
        ),
    );
    late
}

/// Show, list, search and goal next read the published tip past a stale
/// cache. The temporary graph is removed and the cache, graph ref,
/// coordinator and its side files stay as they were.
#[test]
fn read_only_reads_the_tip_past_a_stale_graph_cache() {
    let s = Scratch::new();
    let (task, goal) = read_only_clone(&s);
    assert_eq!(s.mdkg(&["status", "--json"]).0, 0, "brings the cache up");
    let late = put_late_task(&s);
    let tip = s.git(&["rev-parse", GRAPH]);
    let _held = HeldStore::new(&s);
    freeze_state(&s);
    let git = s.repo().join(".git");
    let before = tree_hashes(&git);
    let (code, list) = read_only(&s, &["list"]);
    assert_eq!(code, 0, "{list}");
    assert!(list["data"].to_string().contains(late), "the tip: {list}");
    let (code, show) = read_only(&s, &["show", late]);
    assert_eq!(code, 0, "{show}");
    assert_eq!(show["data"]["node"]["title"], "Late task", "{show}");
    let (code, found) = read_only(&s, &["search", "late"]);
    assert_eq!(code, 0, "{found}");
    assert!(found.to_string().contains(late), "{found}");
    let (code, shown) = read_only(&s, &["show", &task]);
    assert_eq!(code, 0, "{shown}");
    let (code, next) = read_only(&s, &["--as", "wrk", "goal", "next", &goal]);
    assert_eq!(code, 0, "{next}");
    assert_eq!(next["data"]["node"]["id"], task.as_str(), "{next}");
    assert_eq!(next["data"]["source"]["read"], "graph", "{next}");
    assert_eq!(
        next["data"]["source"]["from"],
        format!("graph:{GRAPH}@{}", &tip[..12]),
        "{next}"
    );
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip, "the graph ref moved");
    same_tree(&before, &tree_hashes(&git), "the git folder changed");
    let left: Vec<_> = fs::read_dir(s.0.join("tmp"))
        .expect("tmp")
        .flatten()
        .collect();
    assert!(
        left.is_empty(),
        "the materialized folder was left: {left:?}"
    );
}

/// With no graph cache at all, show, list and search read the tip's graph
/// from a private folder they remove when done, making nothing in the
/// clone; goal next refuses rather than offer from it.
#[test]
fn read_only_without_a_graph_cache_reads_the_tip_and_goal_next_refuses() {
    let s = Scratch::new();
    let (task, goal) = read_only_clone(&s);
    let graph = s.repo().join(".git/mdkg/graph");
    let cache = graph.join("cache");
    if cache.try_exists().unwrap() {
        s.0.cleanup_inside(&cache);
    }
    let manifest = graph.join("cache.json");
    if manifest.try_exists().unwrap() {
        fs::remove_file(manifest).expect("remove cache manifest");
    }
    freeze_state(&s);
    let before = tree_state(&s.repo().join(".git"));
    let (code, show) = read_only(&s, &["show", &task]);
    assert_eq!(code, 0, "{show}");
    assert_eq!(show["data"]["node"]["title"], "Graph task");
    let (code, list) = read_only(&s, &["list"]);
    assert_eq!(code, 0, "{list}");
    assert!(list.to_string().contains(&goal), "{list}");
    let (code, found) = read_only(&s, &["search", "graph", "task"]);
    assert_eq!(code, 0, "{found}");
    assert!(found.to_string().contains(&task), "{found}");
    // A temporary folder reached through a link, as macOS's /tmp is.
    let link = s.0.join("tmp-link");
    std::os::unix::fs::symlink(s.0.join("tmp"), &link).expect("link");
    let (code, linked) = read_only_in(&s, &link, &["show", &task]);
    assert_eq!(code, 0, "{linked}");
    assert_eq!(linked["data"]["node"]["title"], "Graph task");
    let (code, next) = read_only(&s, &["--as", "wrk", "goal", "next", &goal]);
    assert_ne!(code, 0, "{next}");
    assert_eq!(codes(&next), vec!["store.read_only"], "{next}");
    assert!(messages(&next).contains("no graph cache"), "{next}");
    assert_eq!(
        tree_state(&s.repo().join(".git")),
        before,
        "the git folder changed"
    );
    assert!(!graph.join("cache").exists(), "no cache was made");
    let left: Vec<_> = fs::read_dir(s.0.join("tmp"))
        .expect("tmp")
        .flatten()
        .collect();
    assert!(
        left.is_empty(),
        "the materialized folder was left: {left:?}"
    );
}

/// A pending graph write intent with a coordinator no process holds:
/// show, list and search warn of both and answer, replaying nothing and
/// writing nothing; goal next refuses without the coordinator.
#[test]
fn read_only_leaves_a_pending_intent_and_skips_a_quiescent_coordinator() {
    let s = Scratch::new();
    let (task, goal) = read_only_clone(&s);
    let before_ref = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg_with(&["anchor", "--json"], &[("MDKG_FAIL_AFTER", "recorded")]);
    assert_ne!(code, 0, "{out}");
    let common = s.repo().join(".git");
    assert_eq!(
        mdkg_graph::intent::pending_count_read_only(&common).unwrap(),
        1
    );
    let store = common.join("mdkg/coord.sqlite");
    assert!(store.exists(), "the anchor's reservation made the store");
    for end in ["-wal", "-shm"] {
        let mut p = store.as_os_str().to_owned();
        p.push(end);
        assert!(!PathBuf::from(p).exists(), "nothing holds the store");
    }
    freeze_state(&s);
    let before = tree_state(&common);
    for args in [&["list"][..], &["show", &task], &["search", "graph"]] {
        let (code, out) = read_only(&s, args);
        assert_eq!(code, 0, "{args:?}: {out}");
        let said = messages(&out);
        assert!(said.contains("await replay"), "{args:?}: {out}");
        assert!(said.contains("coordinator was skipped"), "{args:?}: {out}");
    }
    let (code, next) = read_only(&s, &["--as", "wrk", "goal", "next", &goal]);
    assert_ne!(code, 0, "{next}");
    assert!(next["data"].is_null(), "nothing offered: {next}");
    assert_eq!(tree_state(&common), before, "the git folder changed");
    assert_eq!(
        s.git(&["rev-parse", GRAPH]),
        before_ref,
        "nothing was replayed"
    );
}

/// A graph made through room setup (an existing repository with a commit,
/// then `init --setup=local --work=shared`: the graph on its own ref, no
/// `.mdkg` and no graph worktree), read and written through the linked kernel
/// as a host calls it: opened at the checkout, a graph-files operation bound
/// to the graph cache at the tip with no git process, every other operation
/// unbound. The ledger read and a session's start both run, and neither
/// starts git (no `rev-parse --show-toplevel` in the cache, which is no
/// worktree).
#[test]
fn the_linked_kernel_reads_the_ledger_and_starts_a_session_on_an_add_a_room_graph() {
    use mdkg_api::{Caller, Kernel, Mode, OpenOptions, Options, Request};
    let s = Scratch::new();
    common::test_git::init(&s.repo(), "main");
    s.git(&["config", "user.name", "Graph Test"]);
    s.git(&["config", "user.email", "graph@example.invalid"]);
    fs::write(s.repo().join("code.rs"), "fn main() {}\n").expect("code");
    s.git(&["add", "code.rs"]);
    s.git(&["commit", "-q", "-m", "code"]);
    let (code, out) = s.mdkg(&["init", "--setup=local", "--work=shared", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(!s.repo().join(".mdkg").exists());
    assert!(!s.repo().join(".worktrees").exists());
    let (code, out) = s.mdkg(&["--as", "svc", "new", "task", "Room task", "--json"]);
    assert_eq!(code, 0, "{out}");
    let task = out["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (code, out) = s.mdkg(&[
        "--as",
        "human:peer",
        "entry",
        "add",
        &task,
        "--kind",
        "finding",
        "--title",
        "Seen",
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    let (code, cli) = s.mdkg(&["--as", "svc", "entry", "list", &task, "--json"]);
    assert_eq!(code, 0, "{cli}");

    // Each check on a graph of its own, newly opened, as a linked kernel
    // opens one again after a failed call: one operation's binding never
    // stands in for another's. Counted from before the binding: no step
    // of it, and none of the call, starts git.
    let run = |name: &str, body: Value| {
        let graph = Kernel::new(Options::default())
            .open(&s.repo(), OpenOptions::default())
            .expect("the checkout opens its graph");
        assert_eq!(graph.mode(), Mode::Ref);
        let op = mdkg_api::find(name).expect("op");
        let before = mdkg_git::git_runs();
        // As a linked host binds them: only a graph-files operation, and
        // only on the cache at the graph ref's tip.
        let _files = op.graph_files.then(|| {
            graph
                .bind_current_files()
                .expect("binds")
                .expect("the cache the CLI left is at the tip")
        });
        let call = graph
            .call_as(
                Caller {
                    actor: None,
                    mark: None,
                    ..Caller::this_process()
                },
                Some("host".into()),
            )
            .expect("call");
        let report = call.run(op.name, &Request { op: op.name, body });
        assert_eq!(report.failure, None, "{name}: {:?}", report.diagnostics);
        (report.data.expect("data"), mdkg_git::git_runs() - before)
    };
    let (listed, git) = run("entry.list", serde_json::json!({"node": [task]}));
    assert_eq!(listed, cli["data"], "the same ledger the CLI reads");
    assert_eq!(listed["entries"][0]["title"], "Seen", "{listed:#}");
    assert_eq!(git, 0, "the ledger read started git");

    run(
        "session.boot",
        serde_json::json!({"boot_id": "boot-a", "pid": 100}),
    );
    let (opened, _) = run(
        "session.open",
        serde_json::json!({"incarnation": 1, "key": "k-1", "type": "worker", "task": task}),
    );
    let session = opened["session"]["session"].as_str().expect("session");
    let move_to = |body: Value| {
        let mut body = body;
        body["session"] = session.into();
        body["incarnation"] = 1.into();
        run("session.transition", body)
    };
    let running = |turn: u64| {
        let (moved, git) = move_to(serde_json::json!({
            "to": "running", "turn": turn, "pid": 4242,
            "pid_start": "1794850000", "boot_id": "boot-a",
        }));
        assert_eq!(moved["session"]["state"], "running", "{moved:#}");
        assert_eq!(git, 0, "running started git");
    };
    // A graph write holds the graph across the start and the launch: a
    // session with no leases to move takes neither the graph's binding
    // nor its lock, so neither move waits or is refused.
    let common = s.repo().join(".git");
    let lock = mdkg_graph::refwrite::GraphLock::try_exclusive(
        &common,
        mdkg_graph::refwrite::LockMode::Local,
    )
    .expect("lock")
    .expect("nobody holds the graph");
    let (started, git) = move_to(serde_json::json!({"to": "starting", "key": "launch-1"}));
    assert_eq!(started["session"]["state"], "starting", "{started:#}");
    assert_eq!(git, 0, "the session start started git");
    running(1);
    drop(lock);

    // The launched process claims for the session, and commits its work.
    let (code, out) = s.mdkg_with(
        &["--as", "w", "claim", "code.rs", "--json"],
        &[("MDKG_SESSION", session)],
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["lease"]["session"], session, "{out}");
    fs::write(s.repo().join("code.rs"), "fn main() { work() }\n").expect("code");
    s.git(&["commit", "-qam", "work"]);
    // A wait for review gives the committed lease up, and the resume claims
    // it back: each binds the graph cache itself, with no git process for
    // the binding, and gives up its lock when it ends.
    let cwd = s.repo().to_string_lossy().into_owned();
    let (waiting, _) =
        move_to(serde_json::json!({"to": "waiting", "reason": "review", "cwd": cwd}));
    assert_eq!(
        waiting["released"].as_array().map(Vec::len),
        Some(1),
        "{waiting:#}"
    );
    let free = || {
        mdkg_graph::refwrite::GraphLock::try_exclusive(
            &common,
            mdkg_graph::refwrite::LockMode::Local,
        )
        .expect("lock")
        .is_some()
    };
    assert!(free(), "the wait kept the graph lock");
    let (resumed, _) = move_to(serde_json::json!({"to": "starting", "key": "launch-2"}));
    assert_eq!(
        resumed["reclaimed"],
        serde_json::json!(["code.rs"]),
        "{resumed:#}"
    );
    assert!(free(), "the resume kept the graph lock");
    running(2);
}

/// Pending-intent recovery on the record publish path (`publish::catch_up`
/// with no store of the caller's, and `publish::replay_intents`) opens the
/// store under the call's upgrade policy. A linked host whose graph refuses
/// upgrades runs the recovery in its call, in a process that would upgrade:
/// the schema-behind store, the pending intent and the graph ref stay as they
/// were. Outside a call the process's own policy holds: the same recovery
/// upgrades the store and publishes the intent. In a child process of its
/// own, so the process-wide flag reaches no other test.
#[test]
fn pending_intent_recovery_in_a_refusing_linked_call_never_upgrades_the_store() {
    const CHILD: &str = "MDKG_TEST_RECOVERY_UPGRADE_POLICY";
    const NAME: &str = "pending_intent_recovery_in_a_refusing_linked_call_never_upgrades_the_store";
    if std::env::var_os(CHILD).is_none() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env(CHILD, "1")
            .env_remove(mdkg_coord_sqlite::REFUSE_UPGRADE_ENV)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("MDKG_ACTOR")
            .env_remove("MDKG_MAIN_REF")
            .output()
            .expect("the test runs");
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        return;
    }
    use mdkg_api::{Caller, Kernel, OpenOptions, Options, Upgrade};

    mdkg_coord_sqlite::allow_store_upgrades();
    assert_eq!(
        Upgrade::for_this_process(),
        Upgrade::Allow,
        "this process would upgrade, so a refusal is the call's"
    );
    let s = Scratch::new();
    with_task(&s);
    let tip = s.git(&["rev-parse", GRAPH]);
    let (code, out) = s.mdkg_with(&["anchor", "--json"], &[("MDKG_FAIL_AFTER", "recorded")]);
    assert_ne!(code, 0, "{out}");
    let journal = mdkg_graph::intent::Journal::open(&s.repo().join(".git")).expect("journal");
    let pending = || -> Vec<String> {
        journal
            .pending()
            .expect("pending")
            .iter()
            .map(|i| i.id().to_owned())
            .collect()
    };
    let intents = pending();
    assert_eq!(intents.len(), 1, "a pending intent to recover");

    // The linked host opens the graph on a current store, refusing
    // upgrades and holding them under its switch; the store then goes one
    // mail schema behind, as an older build or a restore leaves it.
    let calls: Vec<_> = [
        ("refused", OpenOptions::default()),
        ("held", OpenOptions::default().upgrade(Upgrade::Held)),
    ]
    .into_iter()
    .map(|(policy, options)| {
        let mut kernel_options = Options::default();
        kernel_options.launcher_ops = &RECOVERY_OPS;
        let call = Kernel::new(kernel_options)
            .open(&s.repo(), options)
            .expect("the graph opens on a current store")
            .call(Caller {
                actor: Some("svc".into()),
                ..Caller::this_process()
            })
            .expect("call");
        (policy, call)
    })
    .collect();
    let store = s.repo().join(".git/mdkg/coord.sqlite");
    rusqlite::Connection::open(&store)
        .expect("raw")
        .execute("UPDATE meta SET value = '2' WHERE key = 'msg_schema'", [])
        .expect("an older store");
    let behind = || {
        mdkg_coord_sqlite::check_on_open(&store)
            .expect("check")
            .upgrade
            .is_some()
    };
    assert!(behind(), "the fixture is an upgrade candidate");
    // Held as a running service holds it, so its side files stay put.
    let live = rusqlite::Connection::open(&store).expect("held");
    live.query_row("PRAGMA schema_version", [], |_| Ok(()))
        .expect("read");
    let files = || -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(store.parent().expect("parent"))
            .expect("store folder")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("coord.sqlite"))
            .map(|e| {
                let bytes = fs::read(e.path()).unwrap_or_default();
                (e.file_name().to_string_lossy().into_owned(), bytes)
            })
            .collect();
        files.sort();
        files
    };
    let before = files();

    for (policy, call) in &calls {
        let report = call.run_as::<_, serde_json::Value>(recovery_op().name, serde_json::json!({}));
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        let data = report.data.expect("data");
        for path in ["catch_up", "replay_intents"] {
            let refused = data[path].as_str().unwrap_or_default();
            assert!(
                refused.contains("won't upgrade"),
                "{policy}: {path} didn't refuse the upgrade: {data}"
            );
        }
        assert_eq!(files(), before, "{policy}: the store is untouched");
        assert!(behind(), "{policy}: still the older store");
        assert_eq!(pending(), intents, "{policy}: the intent is still pending");
        assert_eq!(
            s.git(&["rev-parse", GRAPH]),
            tip,
            "{policy}: nothing published"
        );
    }
    drop(calls);
    drop(live);

    // Outside any call, this process's own policy holds, as the CLI's
    // does: the same recovery upgrades the store and publishes the intent.
    let mut fx_notes = Vec::new();
    recover(&s.repo(), &mut fx_notes, true).expect("the process upgrades and replays");
    assert!(!behind(), "upgraded outside a call");
    assert!(pending().is_empty(), "the intent was published");
    assert_ne!(s.git(&["rev-parse", GRAPH]), tip, "published");
}

/// A host's own operation: `coordination.status`'s row, running
/// [`recovery`].
static RECOVERY_OPS: std::sync::LazyLock<&'static [mdkg_api::OpSpec]> =
    std::sync::LazyLock::new(|| {
        Box::leak(Box::new([mdkg_api::OpSpec {
            name: "test.recovery",
            handler: Some(mdkg_api::op!(recovery)),
            ..*mdkg_api::find("coordination.status").expect("status op")
        }]))
    });

/// [`recovery`]'s row, registered as a host registers its launcher's
/// operations: a call runs only a registry row.
fn recovery_op() -> &'static mdkg_api::OpSpec {
    &RECOVERY_OPS[0]
}

/// Runs the record publish path's recovery in the call: `catch_up`
/// opening the store itself, then `replay_intents`; each one's refusal.
fn recovery(call: &mdkg_api::Call, _: &Value) -> mdkg_api::Report<Value> {
    use mdkg_api::GraphRef as _;
    let mut notes = Vec::new();
    let catch_up = recover(call.root(), &mut notes, false).err();
    let replay = recover(call.root(), &mut notes, true).err();
    mdkg_api::Report::ok(serde_json::json!({
        "catch_up": catch_up.map(|e| e.diagnostic.message),
        "replay_intents": replay.map(|e| e.diagnostic.message),
    }))
}

/// Pending-intent recovery on the graph ref of the checkout at `top`, as a
/// ref-mode binding runs it under the exclusive graph lock: `catch_up`
/// with no store of the caller's, or `replay_intents`.
fn recover(
    top: &std::path::Path,
    notes: &mut Vec<mdkg_format::Diagnostic>,
    replay: bool,
) -> Result<(), mdkg_api::GraphError> {
    use mdkg_api::leases::graph::{RefMode, from_ref, from_write};
    use mdkg_api::record::publish::{self, Effects, RequestIds};
    use mdkg_graph::graphref;
    let graph = graphref::resolve(top)
        .map_err(from_ref)?
        .expect("a graph ref");
    let tip = graphref::tip(top, &graph).map_err(from_ref)?;
    let authority = graphref::config_at(top, &tip).map_err(from_ref)?;
    let config = mdkg_graph::config::from_snapshot(authority.config)?;
    let mode = RefMode {
        graph,
        checkout: top.to_path_buf(),
        cache: mdkg_graph::cache::Cache::open(top).map_err(from_write)?,
        paths: graphref::graph_paths(&config).map_err(from_ref)?,
        graph_id: authority.graph_id,
        commit: std::sync::Mutex::new(String::new()),
        shared: std::sync::Mutex::new(None),
    };
    let writer = mode.writer()?;
    let lock = writer
        .lock(mdkg_graph::refwrite::LockKind::Exclusive)
        .map_err(from_write)?;
    let fault = |_: &str| Ok(());
    let clock = || 0;
    let mut fx = Effects {
        fault: &fault,
        notices: Vec::new(),
        lease_ttl_ms: 7_200_000,
        requests: RequestIds::default(),
        clock: &clock,
        session: None,
    };
    let result = if replay {
        publish::replay_intents(top, &writer, &lock, &mut fx)
    } else {
        publish::catch_up(&mode, &writer, &lock, None, false, &mut fx).map(drop)
    };
    notes.append(&mut fx.notices);
    result
}

/// Every file under `dir` with a hash of its bytes, its length and its
/// modification time, and every folder with its mode: what a read that
/// writes nothing leaves exactly as it was.
fn tree_hashes(
    dir: &std::path::Path,
) -> Vec<(PathBuf, u64, u64, Option<std::time::SystemTime>, u32)> {
    use std::hash::{Hash as _, Hasher as _};
    use std::os::unix::fs::PermissionsExt as _;
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let meta = e.path().symlink_metadata().expect("metadata");
            if meta.is_dir() {
                out.push((e.path(), 0, 0, None, meta.permissions().mode()));
                stack.push(e.path());
            } else {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                fs::read(e.path()).unwrap_or_default().hash(&mut h);
                out.push((e.path(), h.finish(), meta.len(), meta.modified().ok(), 0));
            }
        }
    }
    out.sort();
    out
}

/// Asserts two [`tree_hashes`] are the same, naming only what differs.
fn same_tree(
    before: &[(PathBuf, u64, u64, Option<std::time::SystemTime>, u32)],
    after: &[(PathBuf, u64, u64, Option<std::time::SystemTime>, u32)],
    what: &str,
) {
    let gone: Vec<_> = before.iter().filter(|e| !after.contains(e)).collect();
    let new: Vec<_> = after.iter().filter(|e| !before.contains(e)).collect();
    assert!(
        gone.is_empty() && new.is_empty(),
        "{what}: before {gone:#?}, after {new:#?}"
    );
}

/// The store, held open in WAL mode by another process, as a live
/// coordinator holds it, with its side files there and its own commit the
/// last thing in the WAL: this test binary run
/// as [`store_holder`]. Another process, since a file this one reads and
/// closes would drop its own POSIX locks on it (as [`tree_hashes`] does),
/// and the next opener would rebuild the `-shm` as the first. Let go when
/// dropped.
struct HeldStore(std::process::Child);

impl HeldStore {
    fn new(s: &Scratch) -> Self {
        let store = s.repo().join(".git/mdkg/coord.sqlite");
        assert!(store.exists(), "the store exists");
        let marker = s.0.join("store-held");
        let child = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "store_holder", "--test-threads=1"])
            .env("MDKG_TEST_HOLD_STORE", &store)
            .env("MDKG_TEST_HOLD_MARKER", &marker)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("the holder starts");
        // The harness captures a test's output, so the holder says it holds
        // the store with a file.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the holder never opened the store"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        for end in ["-wal", "-shm"] {
            let mut p = store.as_os_str().to_owned();
            p.push(end);
            assert!(PathBuf::from(p).exists(), "the store's {end} is there");
        }
        Self(child)
    }
}

impl Drop for HeldStore {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        self.0.wait().ok();
    }
}

/// [`HeldStore`]'s process: with `MDKG_TEST_HOLD_STORE` set, opens that
/// store, reads it, commits to it, writes `MDKG_TEST_HOLD_MARKER` and
/// keeps the store open until its input closes. Without it, nothing.
#[test]
fn store_holder() {
    use std::io::Read as _;
    let Some(store) = std::env::var_os("MDKG_TEST_HOLD_STORE") else {
        return;
    };
    let held = rusqlite::Connection::open(&store).expect("hold");
    // A commit as a live coordinator's last act (its value unchanged, so
    // nothing else reads differently): the next reader after it is the
    // first, and must not take a read mark in the -shm.
    let version: i64 = held
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("side files");
    held.pragma_update(None, "user_version", version)
        .expect("a commit");
    let marker = std::env::var_os("MDKG_TEST_HOLD_MARKER").expect("marker");
    fs::write(marker, "held").expect("says so");
    std::io::stdin().read_to_end(&mut Vec::new()).ok();
    drop(held);
}

/// A ref-mode graph whose graph cache is behind the graph ref, read at the
/// tip.
/// - `mdkg --read-only list`, a process that only reads, is the first
///   reader after the store holder's own commit ([`HeldStore`]): nothing
///   in the clone changes, the cache, its manifest and lock, the store and
///   its `-wal`/`-shm`, and the graph ref, byte for byte and by mtime
///   (its `-shm` is opened read-only).
/// - A linked host opens the graph read-only and binds it with
///   `Graph::bind_tip_files`. `node.list` and `node.show` read the tip's
///   nodes from git objects in process, starting no git. A host may also
///   write the store, so its scoped read keeps SQLite's normal `-shm`
///   and may take a read mark there;
///   everything else is unchanged, and no file is made.
/// - An operation that needs the graph's files folder refuses at a tip
///   with `api.unsupported`; with the cache current, the same binding
///   binds the cache and every read runs.
/// - A binding moved to another thread and dropped there ends it for the
///   thread it was made on.
#[test]
fn a_linked_host_reads_node_list_and_show_at_the_tip_past_a_stale_cache() {
    use mdkg_api::{Caller, Kernel, Mode, OpenOptions, Options, Request};
    let s = Scratch::new();
    let (task, _goal) = read_only_clone(&s);
    let (code, out) = s.mdkg(&["--as", "svc", "claim", &task, "--json"]);
    assert_eq!(code, 0, "the store has a lease: {out}");
    let late = put_late_task(&s);
    // A pointer node at the tip, its source a lock row the tip holds and
    // this machine doesn't: its read names the row's commit. The lock is
    // over the index's file limit, which the tip sets low, and within the
    // lock's own: it's still read.
    let pointer = "edd-01918900-0000-7000-8000-0000000000ee";
    let pinned = "a".repeat(40);
    let config = s.git(&["show", &format!("{GRAPH}:.mdkg/config.json")]);
    let mut config: Value = serde_json::from_str(&config).expect("config");
    config["index"]["limits"]["max_file_bytes"] = serde_json::json!(4096);
    put_on_graph(&s, ".mdkg/config.json", &format!("{config:#}\n"));
    let mut rows = serde_json::Map::new();
    for n in 0..64 {
        rows.insert(
            format!("pad-{n:02}"),
            serde_json::json!({"commit": "b".repeat(40), "kind": "git", "url": format!("git+file:///nonexistent/pad-{n:02}")}),
        );
    }
    rows.insert(
        "gone".into(),
        serde_json::json!({"commit": pinned, "kind": "git", "url": "git+file:///nonexistent/gone"}),
    );
    let lock = format!("{:#}\n", serde_json::json!({"sources": rows, "v": 1}));
    assert!(lock.len() > 4096, "{}", lock.len());
    put_on_graph(&s, ".mdkg/sources.json", &lock);
    put_on_graph(
        &s,
        &format!(".mdkg/design/{pointer}.md"),
        &format!(
            "---\nid: {pointer}\ntype: edd\ntitle: Pointer\ncreated: 2026-10-24T00:00:00.000Z\n\
             updated: 2026-10-24T00:00:00.000Z\nx-mdkg.source.name: gone\n\
             x-mdkg.source.path: docs/guide.md\n---\n# Overview\n"
        ),
    );
    let holder = HeldStore::new(&s);
    let tip = s.git(&["rev-parse", GRAPH]);
    let git = s.repo().join(".git");
    let before = tree_hashes(&git);

    let (code, list) = read_only(&s, &["list"]);
    assert_eq!(code, 0, "{list}");
    assert!(list["data"].to_string().contains(late), "{list}");
    same_tree(
        &before,
        &tree_hashes(&git),
        "--read-only changed the git folder",
    );

    let graph = Kernel::new(Options::default())
        .open(&s.repo(), OpenOptions::default().read_only(true))
        .expect("opens read-only");
    assert_eq!(graph.mode(), Mode::Ref);
    let caller = || Caller {
        actor: None,
        mark: None,
        ..Caller::this_process()
    };
    let run = |name: &str, body: Value| {
        let op = mdkg_api::find(name).expect("op");
        let call = graph.call_as(caller(), Some("host".into())).expect("call");
        call.run(op.name, &Request { op: op.name, body })
    };
    let spawned = mdkg_git::git_runs();
    let files = graph
        .bind_tip_files()
        .expect("binds")
        .expect("a ref-mode graph");
    let listed = run("node.list", serde_json::json!({}));
    assert_eq!(listed.failure, None, "{:?}", listed.diagnostics);
    let listed = listed.data.expect("data");
    assert!(
        listed.to_string().contains(late),
        "the tip's nodes: {listed:#}"
    );
    let held = listed["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|n| n["id"] == task.as_str())
        .expect("the task");
    assert_eq!(held["status"], "progress", "the store's lease: {held:#}");
    let shown = run("node.show", serde_json::json!({"id": late}));
    assert_eq!(shown.failure, None, "{:?}", shown.diagnostics);
    let shown = shown.data.expect("data");
    assert_eq!(shown["node"]["title"], "Late task");
    assert!(shown.get("pointer_read").is_none(), "{shown:#}");
    // A pointer node's read at the tip, through the tip's lock.
    let shown = run("node.show", serde_json::json!({"id": pointer}));
    assert_eq!(shown.failure, None, "{:?}", shown.diagnostics);
    let read = &shown.data.expect("data")["pointer_read"];
    assert!(
        read["pointer_id"]
            .as_str()
            .is_some_and(|q| q.ends_with(pointer)),
        "{read:#}"
    );
    assert_eq!(read["origin"], "source_untrusted", "{read:#}");
    assert_eq!(read["state"], "not_cached", "{read:#}");
    assert_eq!(
        read["commit"],
        pinned.as_str(),
        "the tip's lock row: {read:#}"
    );
    assert_eq!(read["worktree_dirty"], false, "{read:#}");
    let searched = run("node.search", serde_json::json!({"query": "late"}));
    assert!(searched.failure.is_some(), "{:?}", searched.data);
    assert!(
        searched
            .diagnostics
            .iter()
            .any(|d| d.code.as_str() == "api.unsupported"),
        "{:?}",
        searched.diagnostics
    );
    assert_eq!(
        mdkg_git::git_runs() - spawned,
        0,
        "the tip read started git"
    );
    drop(files);
    // A binding dropped on another thread still ends: a call built after
    // it binds nothing, and the cache, behind, was never bound.
    let moved = graph
        .bind_tip_files()
        .expect("binds")
        .expect("a ref-mode graph");
    std::thread::spawn(move || drop(moved))
        .join()
        .expect("dropped");
    let unbound = run("node.list", serde_json::json!({}));
    assert!(
        unbound
            .diagnostics
            .iter()
            .any(|d| d.code.as_str() == "config.missing"),
        "an ended binding was read: {:?}",
        unbound.data
    );
    let after = tree_hashes(&git);
    let shm = |t: &[(PathBuf, u64, u64, Option<std::time::SystemTime>, u32)]| {
        t.iter()
            .filter(|e| e.0.to_string_lossy().ends_with("coord.sqlite-shm"))
            .map(|e| (e.0.clone(), e.2))
            .collect::<Vec<_>>()
    };
    assert_eq!(shm(&before), shm(&after), "the -shm was made or resized");
    let but_shm = |t: Vec<_>| {
        t.into_iter()
            .filter(
                |e: &(PathBuf, u64, u64, Option<std::time::SystemTime>, u32)| {
                    !e.0.to_string_lossy().ends_with("coord.sqlite-shm")
                },
            )
            .collect::<Vec<_>>()
    };
    same_tree(
        &but_shm(before.clone()),
        &but_shm(after),
        "the tip read changed the git folder",
    );
    assert_eq!(s.git(&["rev-parse", GRAPH]), tip, "the graph ref moved");

    // With the cache brought to the tip, the binding binds the cache, and
    // a read that needs its folder runs too (the store still held: a
    // read-only open never makes its side files).
    assert_eq!(s.mdkg(&["status", "--json"]).0, 0, "brings the cache up");
    let files = graph
        .bind_tip_files()
        .expect("binds")
        .expect("a ref-mode graph");
    let searched = run("node.search", serde_json::json!({"query": "late"}));
    assert_eq!(searched.failure, None, "{:?}", searched.diagnostics);
    assert!(searched.data.expect("data").to_string().contains(late));
    drop(files);
    drop(holder);
}

/// A ref-mode graph with local work (`work.location: local`), its cache
/// behind the graph ref. A linked host's tip read and `--read-only list` both
/// show the tip's committed nodes and the clone's local tasks; a local task
/// added while the tip stays where it was shows at the next tip binding (the
/// kept tip files aren't reused past a change to the local work).
#[test]
fn tip_reads_keep_the_clones_local_work() {
    use mdkg_api::{Caller, Kernel, OpenOptions, Options, Request};
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--work", "local", "--json"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = s.mdkg(&["new", "task", "Local one", "--json"]);
    assert_eq!(code, 0, "{out}");
    let local = out["data"]["node"]["id"].as_str().expect("id").to_owned();
    let (code, out) = s.mdkg(&["new", "goal", "Committed goal", "--json"]);
    assert_eq!(code, 0, "{out}");
    // A committed node published by another clone: the cache is behind.
    let late = "goal-01918900-0000-7000-8000-0000000000ee";
    put_on_graph(
        &s,
        &format!(".mdkg/work/{late}.md"),
        &format!(
            "---\nid: {late}\ntype: goal\ntitle: Late goal\nstatus: todo\n\
             goal_state: active\ngoal_condition: Done\ncreated: 2026-10-24T00:00:00.000Z\n\
             updated: 2026-10-24T00:00:00.000Z\n---\nGoal.\n"
        ),
    );
    fs::create_dir_all(s.0.join("tmp")).expect("tmp");

    let (code, list) = read_only(&s, &["list"]);
    assert_eq!(code, 0, "{list}");
    let listed = list["data"].to_string();
    assert!(listed.contains(late), "the tip: {list}");
    assert!(listed.contains(&local), "the clone's local work: {list}");

    // A read-only open reads a store some process holds open.
    let _holder = HeldStore::new(&s);
    let graph = Kernel::new(Options::default())
        .open(&s.repo(), OpenOptions::default().read_only(true))
        .expect("opens read-only");
    let list = || {
        let _files = graph
            .bind_tip_files()
            .expect("binds")
            .expect("a ref-mode graph");
        let op = mdkg_api::find("node.list").expect("op");
        let call = graph
            .call_as(
                Caller {
                    actor: None,
                    mark: None,
                    ..Caller::this_process()
                },
                Some("host".into()),
            )
            .expect("call");
        let report = call.run(
            op.name,
            &Request {
                op: op.name,
                body: serde_json::json!({}),
            },
        );
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        report.data.expect("data").to_string()
    };
    let first = list();
    assert!(first.contains(late) && first.contains(&local), "{first}");
    // A second local task, written where the first is, as a write from
    // another checkout of this clone leaves it; the graph ref stays put.
    let file = walk_files(&s.repo().join(".git/mdkg/work"))
        .into_iter()
        .find(|p| fs::read_to_string(p).is_ok_and(|t| t.contains(&local)))
        .expect("the local task's file");
    let second = "task-01918900-0000-7000-8000-0000000000ef";
    let text = fs::read_to_string(&file)
        .expect("read")
        .replace(&local, second)
        .replace("Local one", "Local two");
    fs::write(file.with_file_name(format!("{second}.md")), text).expect("write");
    let again = list();
    assert!(again.contains(second), "the new local task: {again}");
    assert!(again.contains(late), "{again}");
}

/// Every file under `dir`.
fn walk_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path());
            }
        }
    }
    out
}

/// Anchoring's view for a round opened in a test: no main ref, so a
/// node's first round anchors.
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

/// In graph-ref mode every node read is the graph ref's, so a handle short of
/// a full id can't be confirmed anywhere. The graph renames task A and gives
/// its old title to task B, and rounds on both name the reviewer at the
/// checkout's head. A verdict by that title, as the call's node or the op's
/// own, is refused with `entry.bad_op` asking for the full id, recording
/// nothing; by A's full id it's recorded on A alone.
#[test]
fn a_head_checked_op_takes_only_a_full_id_in_ref_mode() {
    const A: &str = "task-01920a55-1403-7000-8000-0000000000f1";
    const B: &str = "task-01920a55-1403-7000-8000-0000000000f2";
    let s = Scratch::new();
    s.ref_mode(true);
    let (code, out) = s.mdkg(&["init", "--work", "shared", "--json"]);
    assert_eq!(code, 0, "{out}");
    let rev = serde_json::json!({"schema": "mdkg.agent.v1", "harness": "codex",
        "role": "reviewer", "reports_to": "orchestrator", "mode": "auto"});
    put_on_graph(&s, ".mdkg/agents/rev.json", &rev.to_string());
    let terms = "# Requirements\n\n- R1: Works.\n";
    let task = |id: &str, title: &str| {
        format!(
            "---\nid: {id}\ntype: task\ntitle: {title}\nstatus: todo\n\
             created: 2026-11-24T00:00:00.000Z\nupdated: 2026-11-24T00:00:00.000Z\n---\n\
             {terms}"
        )
    };
    put_on_graph(&s, &format!(".mdkg/work/{A}.md"), &task(A, "Renamed task"));
    put_on_graph(&s, &format!(".mdkg/work/{B}.md"), &task(B, "Shared title"));
    let base = s.git(&["rev-parse", "HEAD"]);
    fs::write(s.repo().join("code.rs"), "fn main() { reviewed() }\n").expect("code");
    s.git(&["commit", "-q", "-am", "reviewed"]);
    let head = s.git(&["rev-parse", "HEAD"]);
    {
        let mut store =
            mdkg_coord_sqlite::Store::open_for_repo(&s.repo(), 2 * 60 * 60 * 1_000).expect("store");
        for (node, id) in [(A, "m-a"), (B, "m-b")] {
            store
                .entry_open_round(
                    &mdkg_coord_sqlite::ledger::NodeLink::of(node).expect("node"),
                    "review",
                    (&base, &head),
                    &["rev".to_string()],
                    "orchestrator",
                    id,
                    1,
                    mdkg_coord_sqlite::entries::rounds::RoundKind::Code,
                    &NoMain(mdkg_api::entries::gate::requirement_keys(terms)),
                )
                .expect("round");
        }
    }
    let vars = [("MDKG_RUN_SECURITY", "/usr/bin/false")];
    let update = |node: &str, op: &Value| {
        let file = s.0.join(format!("op-{}.jsonl", mdkg_format::Uuid7::now()));
        fs::write(&file, op.to_string()).expect("op file");
        s.mdkg_with(
            &[
                "--as",
                "rev",
                "entry",
                "update",
                node,
                "--op-file",
                file.to_str().expect("path"),
                "--json",
            ],
            &vars,
        )
    };
    let recorded = |node: &str| {
        s.mdkg_with(
            &["--as", "rev", "entry", "show", node, "R1", "--json"],
            &vars,
        )
        .0 == 0
    };
    let refused = |(code, envelope): (i32, Value)| {
        assert_ne!(code, 0, "{envelope:#}");
        let refusal = envelope["diagnostics"]
            .as_array()
            .and_then(|d| d.iter().find(|d| d["code"] == "entry.bad_op"))
            .unwrap_or_else(|| panic!("an entry.bad_op refusal: {envelope:#}"));
        assert!(
            refusal["hint"]
                .as_str()
                .is_some_and(|h| h.contains("full id")),
            "{refusal}"
        );
    };
    let verdict = serde_json::json!({"op":"review.verdict","req":"R1","state":"met","at":head,
        "text":"Works at the reviewed head."});
    refused(update("Shared title", &verdict));
    // The op's own `node`, a line of an op file: refused as its line.
    let mut by_node = verdict.clone();
    by_node["node"] = "Shared title".into();
    let (_, envelope) = update(A, &by_node);
    let line = &envelope["data"]["results"][0];
    assert_eq!(line["ok"], false, "{envelope:#}");
    assert_eq!(line["code"], "entry.bad_op", "{envelope:#}");
    assert!(!recorded(A) && !recorded(B), "nothing recorded");
    let (code, envelope) = update(A, &verdict);
    assert_eq!(code, 0, "{envelope:#}");
    assert_eq!(envelope["data"]["results"][0]["ok"], true, "{envelope:#}");
    assert_eq!(envelope["data"]["node"], A, "{envelope:#}");
    assert!(recorded(A) && !recorded(B));
}
