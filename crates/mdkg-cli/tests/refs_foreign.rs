//! `refs --foreign`: a graph's refs into other graphs, listed, and checked
//! against a map the caller supplies, in throwaway repositories. The other
//! repository is read in checkout mode and at its graph ref, and is left
//! byte for byte as it was.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

mod common;

const HOME_GRAPH: &str = "0192f3a0-0000-7000-8000-0000000000a1";
const OTHER_GRAPH: &str = "0192f3a0-0000-7000-8000-0000000000b2";
const UNMAPPED_GRAPH: &str = "0192f3a0-0000-7000-8000-0000000000c3";
const GRAPH_REF: &str = "refs/heads/mdkg-graph";

const GOAL: &str = "goal-0192f3a4-0000-7000-8000-0000000000a1";
const TASK: &str = "task-0192f3a4-0000-7000-8000-0000000000a2";
/// Nodes of the other graph.
const THERE: &str = "task-0192f3a4-0000-7000-8000-0000000000b1";
const RETYPED: &str = "task-0192f3a4-0000-7000-8000-0000000000b2";
const STALE: &str = "edd-0192f3a4-0000-7000-8000-0000000000b2";
const GONE: &str = "task-0192f3a4-0000-7000-8000-0000000000b9";
const PIN: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000abc";

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::env::var_os("MDKG_KEEP_SCRATCH").is_none() {
            fs::remove_dir_all(&self.0).ok();
        }
    }
}

impl Scratch {
    fn new() -> Self {
        let dir = fs::canonicalize(common::temp::dir("mdkg-refs-foreign")).expect("canonical");
        fs::create_dir_all(dir.join("home")).expect("home");
        Self(dir)
    }

    /// Nothing reaches the user's own configuration.
    fn isolated<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        let home = self.0.join("home");
        common::without_launcher_env(cmd)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env_remove("MDKG_ACTOR")
            .env_remove("MDKG_MAIN_REF")
    }

    fn git(&self, repo: &Path, args: &[&str]) -> String {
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

    /// A committed checkout-mode repository `name` holding the conformance
    /// base as graph `graph_id` (format 0.6 when `None`), plus `files`.
    fn repo(&self, name: &str, graph_id: Option<&str>, files: &[(&str, String)]) -> PathBuf {
        let dir = self.0.join(name);
        fs::create_dir_all(&dir).expect("repo");
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/base"),
            &dir,
        );
        let path = dir.join(".mdkg/config.json");
        let mut config: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("json");
        if let Some(id) = graph_id {
            config["schema_version"] = 3.into();
            config["format_version"] = "0.7".into();
            config["graph_id"] = id.into();
        }
        if config.get("workspaces").is_none() {
            config["workspaces"] =
                json!({ "root": { "path": ".", "enabled": true, "mdkg_dir": ".mdkg" } });
        }
        fs::write(&path, config.to_string()).expect("write config");
        for (rel, text) in files {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            fs::write(p, text).expect("write");
        }
        self.git(&dir, &["init", "-q", "-b", "main"]);
        self.git(&dir, &["add", "."]);
        self.git(&dir, &["commit", "-q", "-m", "init"]);
        dir
    }

    /// Moves `repo`'s committed graph onto an orphan graph ref and removes
    /// it from the checkout, so only the graph ref holds it (ref mode).
    fn to_ref_mode(&self, repo: &Path) {
        let tree = self.git(repo, &["rev-parse", "HEAD^{tree}"]);
        let commit = self.git(repo, &["commit-tree", &tree, "-m", "graph"]);
        self.git(repo, &["update-ref", GRAPH_REF, &commit]);
        self.git(repo, &["rm", "-q", "-r", ".mdkg"]);
        fs::write(repo.join("code.rs"), "fn main() {}\n").expect("code");
        self.git(repo, &["add", "code.rs"]);
        self.git(repo, &["commit", "-q", "-m", "code only"]);
        self.git(repo, &["config", "mdkg.graph.ref", GRAPH_REF]);
    }

    /// Writes the map `entries` and returns its path.
    fn map(&self, entries: &Value) -> String {
        let path = self
            .0
            .join(format!("map-{}.json", mdkg_format::Uuid7::now()));
        fs::write(&path, entries.to_string()).expect("map");
        path.to_str().expect("utf-8").to_owned()
    }

    fn mdkg(&self, root: &Path, args: &[&str]) -> (i32, Value) {
        let out = self
            .isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(root)
            .args(args)
            .arg("--json")
            .output()
            .expect("mdkg runs");
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
            panic!(
                "{args:?}: not JSON: {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        common::conforms("refs", &envelope);
        (out.status.code().unwrap_or(-1), envelope)
    }
}

fn copy_tree(src: &Path, dest: &Path) {
    for entry in fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("entry");
        let target = dest.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            fs::create_dir_all(&target).expect("mkdir");
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

/// Every file under `dir`, `.git` included, with its bytes.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).expect("read dir") {
        let entry = entry.expect("entry");
        if entry.file_type().expect("type").is_dir() {
            out.extend(snapshot(&entry.path()));
        } else {
            out.push((entry.path(), fs::read(entry.path()).expect("read")));
        }
    }
    out.sort();
    out
}

fn node(id: &str, extra: &str, body: &str) -> String {
    let kind = id.split('-').next().expect("type");
    let goal = if kind == "goal" {
        "goal_state: active\ngoal_condition: done\n"
    } else {
        ""
    };
    format!(
        "---\nid: {id}\ntype: {kind}\ntitle: Node {kind}\nstatus: todo\n{goal}{extra}\
         created: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n{body}"
    )
}

fn there(id: &str) -> String {
    format!("mdkg://{OTHER_GRAPH}/{id}")
}

/// The graph whose refs are listed: a goal with refs in `scope_refs`,
/// `active_node` and a body link, and a task with `refs` (one stale, one
/// into an unmapped graph, one URI) and a pinned body link. A link in a
/// code span isn't a link.
fn home(s: &Scratch) -> PathBuf {
    let goal = node(
        GOAL,
        &format!(
            "scope_refs: [{}]\nactive_node: {}\n",
            there(THERE),
            there(THERE)
        ),
        &format!(
            "# Objective\n\nSee [the gone one]({}) and `[not a link]({})`.\n",
            there(GONE),
            there(GONE)
        ),
    );
    let task = node(
        TASK,
        &format!(
            "refs: [{}, {}, mdkg://{UNMAPPED_GRAPH}/{THERE}, {GOAL}, https://example.invalid/a]\n",
            there(THERE),
            there(STALE)
        ),
        &format!("# Overview\n\n[pinned]({}@{PIN})\n", there(THERE)),
    );
    s.repo(
        "home",
        Some(HOME_GRAPH),
        &[
            (".mdkg/work/goal-ship.md", goal),
            (".mdkg/work/task-a.md", task),
        ],
    )
}

/// The other graph: `THERE`, and `RETYPED` (which `STALE` names by an
/// older type).
fn other(s: &Scratch, name: &str, graph_id: &str) -> PathBuf {
    s.repo(
        name,
        Some(graph_id),
        &[
            (".mdkg/work/task-there.md", node(THERE, "", "# Overview\n")),
            (
                ".mdkg/work/task-retyped.md",
                node(RETYPED, "", "# Overview\n"),
            ),
        ],
    )
}

fn codes(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(String::from))
        .collect()
}

/// `(node, key, target, status)` of each listed ref.
fn rows(envelope: &Value) -> Vec<(String, String, String, String)> {
    envelope["data"]["refs"]
        .as_array()
        .expect("refs")
        .iter()
        .map(|r| {
            (
                r["node"].as_str().unwrap_or_default().to_owned(),
                r["key"].as_str().unwrap_or_default().to_owned(),
                r["value"].as_str().unwrap_or_default().to_owned(),
                r["status"].as_str().unwrap_or("-").to_owned(),
            )
        })
        .collect()
}

fn row(node: &str, key: &str, value: &str, status: &str) -> (String, String, String, String) {
    (node.into(), key.into(), value.into(), status.into())
}

#[test]
fn lists_every_ref_into_another_graph_and_writes_nothing() {
    let s = Scratch::new();
    let home = home(&s);
    let before = snapshot(&home);
    let (code, out) = s.mdkg(&home, &["refs", "--foreign"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["graph_id"], HOME_GRAPH);
    assert_eq!(out["data"]["checked"], false);
    let pinned = format!("{}@{PIN}", there(THERE));
    let unmapped = format!("mdkg://{UNMAPPED_GRAPH}/{THERE}");
    assert_eq!(
        rows(&out),
        vec![
            row(GOAL, "scope_refs", &there(THERE), "-"),
            row(GOAL, "active_node", &there(THERE), "-"),
            row(GOAL, "link", &there(GONE), "-"),
            row(TASK, "refs", &there(THERE), "-"),
            row(TASK, "refs", &there(STALE), "-"),
            row(TASK, "refs", &unmapped, "-"),
            row(TASK, "link", &pinned, "-"),
        ],
        "{out}"
    );
    let refs = out["data"]["refs"].as_array().expect("refs");
    assert_eq!(refs[0]["graph_id"], OTHER_GRAPH);
    assert_eq!(refs[0]["target"], THERE);
    assert_eq!(refs[0]["path"], ".mdkg/work/goal-ship.md");
    assert!(refs[0].get("pin").is_none(), "{out}");
    assert_eq!(refs[6]["pin"], PIN.trim_start_matches("sha256:"));
    assert_eq!(refs[5]["graph_id"], UNMAPPED_GRAPH);
    assert!(out["data"].get("graphs").is_none(), "{out}");
    assert_eq!(snapshot(&home), before, "listing wrote nothing");

    // The text form: one line per ref.
    let text = s
        .isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&home)
        .args(["refs", "--foreign"])
        .output()
        .expect("mdkg runs");
    assert!(text.status.success());
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert_eq!(stdout.lines().count(), 7, "{stdout}");
    assert!(
        stdout.contains(&format!("{GOAL} scope_refs -> {}", there(THERE))),
        "{stdout}"
    );
}

#[test]
fn a_legacy_graph_has_no_foreign_refs() {
    let s = Scratch::new();
    let legacy = s.repo("legacy", None, &[]);
    let (code, out) = s.mdkg(&legacy, &["refs", "--foreign"]);
    assert_eq!(code, 0, "{out}");
    assert!(out["data"].get("graph_id").is_none(), "{out}");
    assert_eq!(out["data"]["refs"], json!([]));
}

/// Checks the home graph against `other`, read in the way `mode` names,
/// and that nothing in `other` changed.
fn check_against(s: &Scratch, home: &Path, other: &Path, mode: &str) {
    let before = snapshot(other);
    let refs_before = s.git(other, &["for-each-ref"]);
    let map = s.map(&json!({ OTHER_GRAPH: other }));
    let (code, out) = s.mdkg(home, &["refs", "--foreign", "--map", &map]);
    assert_eq!(code, 2, "{out}");
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["data"]["checked"], true);
    let pinned = format!("{}@{PIN}", there(THERE));
    let unmapped = format!("mdkg://{UNMAPPED_GRAPH}/{THERE}");
    assert_eq!(
        rows(&out),
        vec![
            row(GOAL, "scope_refs", &there(THERE), "ok"),
            row(GOAL, "active_node", &there(THERE), "ok"),
            row(GOAL, "link", &there(GONE), "missing"),
            row(TASK, "refs", &there(THERE), "ok"),
            row(TASK, "refs", &there(STALE), "stale_type"),
            row(TASK, "refs", &unmapped, "unmapped"),
            row(TASK, "link", &pinned, "ok"),
        ],
        "{out}"
    );
    assert_eq!(out["data"]["refs"][4]["found"], RETYPED);
    assert_eq!(
        out["data"]["counts"],
        json!({ "ok": 4, "missing": 1, "stale_type": 1, "unmapped": 1 })
    );
    let graphs = out["data"]["graphs"].as_array().expect("graphs");
    assert_eq!(graphs.len(), 2, "{out}");
    assert_eq!(graphs[0]["graph_id"], OTHER_GRAPH);
    assert_eq!(graphs[0]["status"], "ok");
    assert_eq!(graphs[0]["read"], mode);
    assert_eq!(graphs[0]["refs"], 6);
    assert_eq!(graphs[1]["graph_id"], UNMAPPED_GRAPH);
    assert_eq!(graphs[1]["status"], "unmapped");
    assert!(graphs[1].get("path").is_none(), "{out}");
    let mut found = codes(&out);
    found.sort();
    assert_eq!(found, ["refs.foreign_missing", "refs.foreign_stale_type"]);

    assert_eq!(snapshot(other), before, "the other repository is untouched");
    assert_eq!(s.git(other, &["for-each-ref"]), refs_before);
    // No store was opened there: the snapshot above covers `.git`, and
    // nothing of mdkg's is in it but local work.
    let mdkg = other.join(".git/mdkg");
    if mdkg.exists() {
        let names: Vec<_> = fs::read_dir(&mdkg)
            .expect("read")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["work"], "no store opened there");
    }
}

/// The other graph with `work.location: "local"`: its tasks live beside
/// the coordinator store, in the git folder, and none is committed.
fn other_local(s: &Scratch, name: &str) -> PathBuf {
    let repo = s.repo(name, Some(OTHER_GRAPH), &[]);
    let path = repo.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("json");
    config["work"] = json!({ "location": "local" });
    fs::write(&path, config.to_string()).expect("write config");
    s.git(&repo, &["commit", "-q", "-am", "local work"]);
    let work = repo.join(".git/mdkg/work/root");
    fs::create_dir_all(&work).expect("work");
    fs::write(work.join("task-there.md"), node(THERE, "", "# Overview\n")).expect("there");
    fs::write(
        work.join("task-retyped.md"),
        node(RETYPED, "", "# Overview\n"),
    )
    .expect("retyped");
    repo
}

#[test]
fn checks_refs_against_local_work_in_a_mapped_checkout() {
    let s = Scratch::new();
    let home = home(&s);
    let other = other_local(&s, "other");
    check_against(&s, &home, &other, "checkout");
}

#[test]
fn checks_refs_against_local_work_beside_a_mapped_graph_ref() {
    let s = Scratch::new();
    let home = home(&s);
    let other = other_local(&s, "other");
    s.to_ref_mode(&other);
    check_against(&s, &home, &other, "ref");
}

#[test]
fn a_graph_ref_source_is_read_at_its_tip_and_nothing_is_written() {
    let s = Scratch::new();
    let home = home(&s);
    s.to_ref_mode(&home);
    // The identity record `install` writes for the graph ref.
    s.git(
        &home,
        &["config", &format!("mdkg.graph.{HOME_GRAPH}.ref"), GRAPH_REF],
    );
    let before = snapshot(&home);
    let refs_before = s.git(&home, &["for-each-ref"]);
    let (code, out) = s.mdkg(&home, &["refs", "--foreign"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["graph_id"], HOME_GRAPH);
    assert_eq!(rows(&out).len(), 7, "{out}");
    // No cache was refreshed and no store or intent touched: the whole
    // repository, `.git` included, is as it was.
    assert_eq!(snapshot(&home), before, "nothing written");
    assert_eq!(s.git(&home, &["for-each-ref"]), refs_before);
    assert!(!home.join(".git/mdkg").exists(), "{out}");
}

#[test]
fn checks_refs_against_a_mapped_checkout_read_only() {
    let s = Scratch::new();
    let home = home(&s);
    let other = other(&s, "other", OTHER_GRAPH);
    check_against(&s, &home, &other, "checkout");
}

#[test]
fn checks_refs_against_a_mapped_graph_ref_read_only() {
    let s = Scratch::new();
    let home = home(&s);
    let other = other(&s, "other", OTHER_GRAPH);
    s.to_ref_mode(&other);
    assert!(!other.join(".mdkg").exists());
    check_against(&s, &home, &other, "ref");
}

#[test]
fn every_ref_ok_or_unmapped_exits_zero() {
    let s = Scratch::new();
    let task = node(
        TASK,
        &format!(
            "refs: [{}, mdkg://{UNMAPPED_GRAPH}/{THERE}]\n",
            there(THERE)
        ),
        "# Overview\n",
    );
    let home = s.repo("home", Some(HOME_GRAPH), &[(".mdkg/work/task-a.md", task)]);
    let other = other(&s, "other", OTHER_GRAPH);
    let map = s.map(&json!({ OTHER_GRAPH: other }));
    let (code, out) = s.mdkg(&home, &["refs", "--foreign", "--map", &map]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["counts"], json!({ "ok": 1, "unmapped": 1 }));
    assert!(codes(&out).is_empty(), "{out}");
}

#[test]
fn a_repository_holding_another_graph_is_a_map_mismatch() {
    let s = Scratch::new();
    let home = home(&s);
    let wrong = other(&s, "wrong", UNMAPPED_GRAPH);
    // A node no read could take (a duplicate id): the refusal names the
    // graph, so the identity was checked before any node was read.
    fs::write(
        wrong.join(".mdkg/work/task-twice.md"),
        node(THERE, "", "# Overview\n"),
    )
    .expect("duplicate");
    s.git(&wrong, &["add", "."]);
    s.git(&wrong, &["commit", "-q", "-m", "a duplicate"]);
    let wrong_ref = other(&s, "wrong-ref", UNMAPPED_GRAPH);
    fs::write(
        wrong_ref.join(".mdkg/work/task-twice.md"),
        node(THERE, "", "# Overview\n"),
    )
    .expect("duplicate");
    s.git(&wrong_ref, &["add", "."]);
    s.git(&wrong_ref, &["commit", "-q", "-m", "a duplicate"]);
    s.to_ref_mode(&wrong_ref);
    for repo in [&wrong, &wrong_ref] {
        let map = s.map(&json!({ OTHER_GRAPH: repo }));
        let (code, out) = s.mdkg(&home, &["refs", "--foreign", "--map", &map]);
        assert_eq!(code, 2, "{out}");
        assert!(
            out["data"]["graphs"][0]["reason"]
                .as_str()
                .is_some_and(|r| r.contains(UNMAPPED_GRAPH) && !r.contains("duplicate")),
            "{out}"
        );
    }
    let map = s.map(&json!({ OTHER_GRAPH: wrong }));
    let (code, out) = s.mdkg(&home, &["refs", "--foreign", "--map", &map]);
    assert_eq!(code, 2, "{out}");
    let graphs = out["data"]["graphs"].as_array().expect("graphs");
    assert_eq!(graphs[0]["status"], "map_mismatch", "{out}");
    assert!(
        graphs[0]["reason"]
            .as_str()
            .is_some_and(|r| r.contains(UNMAPPED_GRAPH)),
        "{out}"
    );
    assert!(graphs[0].get("read").is_none(), "{out}");
    // Every ref into that graph carries it, unchecked; the unmapped one
    // stays unmapped.
    let statuses: Vec<_> = rows(&out).into_iter().map(|r| r.3).collect();
    assert_eq!(
        statuses,
        [
            "map_mismatch",
            "map_mismatch",
            "map_mismatch",
            "map_mismatch",
            "map_mismatch",
            "unmapped",
            "map_mismatch"
        ]
    );
    assert_eq!(codes(&out), ["refs.map_mismatch"]);
}

#[test]
fn a_repository_this_build_cannot_read_is_a_map_mismatch() {
    let s = Scratch::new();
    let home = home(&s);
    let future = other(&s, "future", OTHER_GRAPH);
    let path = future.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("json");
    config["format_version"] = "9.0".into();
    fs::write(&path, config.to_string()).expect("write config");
    s.git(&future, &["commit", "-q", "-am", "a later format"]);
    let legacy = s.repo("legacy", None, &[]);
    for repo in [&future, &legacy] {
        let map = s.map(&json!({ OTHER_GRAPH: repo }));
        let (code, out) = s.mdkg(&home, &["refs", "--foreign", "--map", &map]);
        assert_eq!(code, 2, "{out}");
        assert_eq!(out["data"]["graphs"][0]["status"], "map_mismatch", "{out}");
        assert_eq!(out["data"]["counts"]["map_mismatch"], 6, "{out}");
        assert_eq!(codes(&out), ["refs.map_mismatch"], "{out}");
    }
}

#[test]
fn a_bad_map_is_a_usage_error() {
    let s = Scratch::new();
    let home = home(&s);
    for bad in [
        json!([]),
        json!({ OTHER_GRAPH: "relative/path" }),
        json!({ OTHER_GRAPH: 7 }),
        json!({ "not-a-graph": "/tmp" }),
        json!({ OTHER_GRAPH.to_uppercase(): "/tmp" }),
    ] {
        let map = s.map(&bad);
        let (code, out) = s.mdkg(&home, &["refs", "--foreign", "--map", &map]);
        assert_eq!(code, 1, "{bad}: {out}");
        assert_eq!(codes(&out), ["usage.bad_map"], "{bad}: {out}");
    }
    let missing = s.0.join("no-such-map.json");
    let (code, out) = s.mdkg(
        &home,
        &[
            "refs",
            "--foreign",
            "--map",
            missing.to_str().expect("utf-8"),
        ],
    );
    assert_eq!(code, 1, "{out}");
    assert_eq!(codes(&out), ["usage.bad_map"], "{out}");
}
