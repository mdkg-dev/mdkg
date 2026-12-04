//! `batch`: a declarative batch of node creates and edits, checked whole
//! before anything is written and recorded as one commit, in checkout mode
//! and on the graph ref, through the binary in throwaway repositories.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

mod common;

const GRAPH: &str = "refs/heads/mdkg-graph";

struct Scratch(common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

impl Scratch {
    /// A repository with its own identity, and its graph (shared work)
    /// committed in the checkout, or made on the graph ref.
    fn new(ref_mode: bool) -> Self {
        let dir = common::temp::dir("mdkg-batch");
        let dir = dir.canonical();
        fs::create_dir_all(dir.join("home")).expect("home");
        fs::create_dir_all(dir.join("repo")).expect("repo");
        let s = Self(dir);
        common::test_git::init(&s.repo(), "main");
        s.git(&["config", "user.name", "Batch Test"]);
        s.git(&["config", "user.email", "batch@example.invalid"]);
        if ref_mode {
            fs::write(s.repo().join("code.rs"), "fn main() {}\n").expect("code");
            s.git(&["add", "code.rs"]);
            s.git(&["commit", "-q", "-m", "code"]);
            s.git(&["config", "mdkg.graph.ref", GRAPH]);
        }
        let (code, out) = s.mdkg(&["init", "--work", "shared", "--json"]);
        assert_eq!(code, 0, "{out}");
        if !ref_mode {
            s.git(&["add", "-A"]);
            s.git(&["commit", "-q", "-m", "graph"]);
        }
        s
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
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

    fn mdkg(&self, args: &[&str]) -> (i32, Value) {
        self.mdkg_with(args, &[])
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
        // (Not `common::conforms_envelope`: `schemas/` gains `batch` when
        // the generated files are made, and the schemas target checks it.)
        (out.status.code().unwrap_or(-1), json)
    }

    /// `batch` on `request`, written to a file, as lane-a.
    fn batch(&self, request: &Value, dry: bool) -> (i32, Value) {
        self.batch_with(request, dry, &[])
    }

    fn batch_with(&self, request: &Value, dry: bool, vars: &[(&str, &str)]) -> (i32, Value) {
        let file = self
            .0
            .join(format!("batch-{}.json", mdkg_format::Uuid7::now()));
        fs::write(&file, request.to_string()).expect("batch file");
        let file = file.to_string_lossy().into_owned();
        let mut args = vec![
            "--as",
            "lane-a",
            "batch",
            "--data-file",
            file.as_str(),
            "--json",
        ];
        if dry {
            args.push("--dry");
        }
        self.mdkg_with(&args, vars)
    }

    /// The graph's history: the graph ref's, or the checkout's.
    fn head(&self, ref_mode: bool) -> String {
        self.git(&["rev-parse", if ref_mode { GRAPH } else { "HEAD" }])
    }

    /// A graph file at the graph's tip.
    fn file(&self, ref_mode: bool, path: &str) -> String {
        if ref_mode {
            self.git(&["show", &format!("{GRAPH}:{path}")])
        } else {
            fs::read_to_string(self.repo().join(path)).expect("node file")
        }
    }
}

fn codes(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(str::to_owned))
        .collect()
}

fn messages(envelope: &Value) -> String {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["message"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn first_batch() -> Value {
    json!({
        "nodes": [
            {"key": "EPIC", "type": "epic", "title": "Batch epic",
             "body": "# Overview\n\nThe epic.\n"},
            {"key": "ONE", "type": "task", "title": "First task", "epic": "EPIC",
             "priority": 1, "tags": ["x"],
             "body": "# Overview\n\nPart of {EPIC}.\n\n# Requirements\n- R1: The batch shall link this task to its epic.\n# Out of scope\nOther epics.\n# Done when\nThe link resolves.\n# Test Plan\n\nRun it.\n"},
            {"key": "TWO", "type": "task", "title": "Second task", "blocked_by": ["ONE"],
             "fields": {"x-test.note": "see {ONE}"}}
        ],
        "edits": [{"node": "TWO", "append": "Appended to {EPIC}."}]
    })
}

#[test]
fn ears_batch_validates_the_final_body() {
    let s = Scratch::new(false);
    let mut req = json!({
        "nodes": [{"key": "A", "type": "task", "title": "Active",
            "status": "todo", "body": "# Requirements\n- R1: The service should retry.\n# Out of scope\nExpired requests.\n# Done when\nThe retry succeeds.\n"}]
    });
    let head = s.head(false);
    for dry in [true, false] {
        let (status, out) = s.batch(&req, dry);
        assert_ne!(status, 0, "{out}");
        assert!(codes(&out).contains(&"req.not_ears".into()), "{out}");
        assert_eq!(s.head(false), head);
    }
    req["edits"] = json!([{"node": "A", "replace": [{"old": "should", "new": "shall"}]}]);
    let (status, out) = s.batch(&req, false);
    assert_eq!(status, 0, "{out}");
}

/// The dry plan, the real run's matching plan and its ids, and one commit
/// holding every file, on either kind of graph.
fn creates_and_edits_as_one_commit(ref_mode: bool) {
    let s = Scratch::new(ref_mode);
    let before = s.head(ref_mode);
    let (code, dry) = s.batch(&first_batch(), true);
    assert_eq!(code, 0, "{dry}");
    assert_eq!(dry["data"]["dry"], true, "{dry}");
    assert_eq!(dry["data"]["ids"], json!({}), "{dry}");
    // A dry run writes nothing.
    assert_eq!(s.head(ref_mode), before);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    let (code, ran) = s.batch(&first_batch(), false);
    assert_eq!(code, 0, "{ran}");
    assert_eq!(ran["data"]["plan"], dry["data"]["plan"], "{ran}");
    let ids = ran["data"]["ids"].as_object().expect("ids").clone();
    assert_eq!(ids.len(), 3, "{ran}");
    let id = |k: &str| ids[k].as_str().expect("id").to_owned();
    assert!(id("EPIC").starts_with("epic-") && id("ONE").starts_with("task-"));
    // One commit, on the graph's tip, holding exactly the planned paths.
    let tip = s.head(ref_mode);
    assert_eq!(ran["data"]["commit"], tip.as_str(), "{ran}");
    assert_eq!(s.git(&["rev-parse", &format!("{tip}^")]), before);
    let changed = s.git(&["diff", "--name-only", &before, &tip]);
    let planned: Vec<&str> = ran["data"]["plan"]["paths"]
        .as_array()
        .expect("paths")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(changed.lines().collect::<Vec<_>>(), planned, "{ran}");
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    // Keys became ids: in edges, placeholders and fields.
    let path = |k: &str| {
        ran["data"]["plan"]["creates"]
            .as_array()
            .expect("creates")
            .iter()
            .find(|c| c["key"] == k)
            .and_then(|c| c["path"].as_str())
            .expect("path")
            .to_owned()
    };
    let one = s.file(ref_mode, &path("ONE"));
    assert!(one.contains(&format!("epic: {}", id("EPIC"))), "{one}");
    assert!(one.contains(&format!("Part of {}.", id("EPIC"))), "{one}");
    assert!(one.contains("priority: 1"), "{one}");
    let two = s.file(ref_mode, &path("TWO"));
    assert!(
        two.contains(&format!("blocked_by: [{}]", id("ONE"))),
        "{two}"
    );
    assert!(
        two.contains(&format!("x-test.note: see {}", id("ONE"))),
        "{two}"
    );
    assert!(
        two.trim_end()
            .ends_with(&format!("Appended to {}.", id("EPIC"))),
        "{two}"
    );

    // Edits of existing nodes, by a known key and by id, with a create.
    let second = json!({
        "known": {"ONE": id("ONE")},
        "nodes": [{"key": "THREE", "type": "task", "title": "Third", "relates": ["ONE"]}],
        "edits": [
            {"node": "ONE", "status": "todo", "tags": ["y"],
             "sections": {"Overview": "Now {THREE}. Part of it.", "Test Plan": null},
             "replace": [{"old": "Part of it", "new": "Belongs to it"}]},
            {"node": id("TWO"), "unblock": ["ONE"], "title": "Second renamed"}
        ],
        "message": "batch: plan wave"
    });
    let (code, dry) = s.batch(&second, true);
    assert_eq!(code, 0, "{dry}");
    let before = s.head(ref_mode);
    let (code, ran) = s.batch(&second, false);
    assert_eq!(code, 0, "{ran}");
    assert_eq!(ran["data"]["plan"], dry["data"]["plan"], "{ran}");
    let edits = ran["data"]["plan"]["edits"].as_array().expect("edits");
    assert_eq!(edits.len(), 2, "{ran}");
    assert_eq!(
        edits[0]["changes"],
        json!([
            "status",
            "tags",
            "section:Overview",
            "section:Test Plan",
            "replace"
        ]),
        "{ran}"
    );
    // A changeset per edited node's lease, in the one commit.
    assert_eq!(
        ran["data"]["changesets"].as_array().map(Vec::len),
        Some(2),
        "{ran}"
    );
    let tip = s.head(ref_mode);
    assert_eq!(s.git(&["rev-parse", &format!("{tip}^")]), before);
    let subject = s.git(&["log", "-1", "--format=%s", &tip]);
    assert!(subject.contains("batch: plan wave"), "{subject}");
    let three = ran["data"]["ids"]["THREE"].as_str().expect("id").to_owned();
    let one = s.file(ref_mode, &path("ONE"));
    assert!(one.contains("status: todo"), "{one}");
    assert!(one.contains("tags: [x, y]"), "{one}");
    assert!(
        one.contains(&format!("# Overview\n\nNow {three}. Belongs to it.")),
        "{one}"
    );
    assert!(!one.contains("# Test Plan"), "{one}");
    let two = s.file(ref_mode, &path("TWO"));
    assert!(two.contains("blocked_by: []"), "{two}");
    assert!(two.contains("title: Second renamed"), "{two}");
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    // The edits' leases ended with the commit.
    let (code, status) = s.mdkg(&["--as", "lane-a", "status", "--json"]);
    assert_eq!(code, 0, "{status}");
    let mine = status["data"]["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["mine"] == true)
        .count();
    assert_eq!(mine, 0, "{status}");
}

#[test]
fn a_batch_creates_and_edits_as_one_checkout_commit_and_its_dry_plan_matches() {
    creates_and_edits_as_one_commit(false);
}

#[test]
fn a_batch_creates_and_edits_as_one_graph_ref_commit_and_its_dry_plan_matches() {
    creates_and_edits_as_one_commit(true);
}

/// Every problem is listed, and nothing is written: no commit, no file,
/// no lease.
fn refused_whole(ref_mode: bool) {
    let s = Scratch::new(ref_mode);
    let (code, ran) = s.batch(&first_batch(), false);
    assert_eq!(code, 0, "{ran}");
    let one = ran["data"]["ids"]["ONE"].as_str().expect("id").to_owned();
    let before = s.head(ref_mode);
    let bad = json!({
        "nodes": [
            {"key": "FOUR", "type": "task", "title": "Fourth", "blocked_by": ["NOPE"],
             "body": "{ALSO} and {\"json\": 1} and {lower}"},
            {"key": "FOUR", "type": "task", "title": "Again"},
            {"key": "bad-key", "type": "task", "title": "Badly keyed"}
        ],
        "edits": [
            {"node": one, "sections": {"No such": "x"}},
            {"node": one, "replace": [{"old": "not in the body", "new": "x"}]},
            {"node": "MISSING", "append": "x"}
        ]
    });
    let (code, refused) = s.batch(&bad, false);
    assert_ne!(code, 0, "{refused}");
    assert_eq!(refused["ok"], false, "{refused}");
    let said = messages(&refused);
    for expected in [
        "blocked_by: unknown key NOPE",
        "FOUR: unresolved placeholder {ALSO}",
        "key FOUR is used twice",
        "key `bad-key` isn't [A-Z][A-Z0-9_]*",
        "edit: unknown key MISSING",
    ] {
        assert!(said.contains(expected), "{expected}: {refused}");
    }
    // `{"json": 1}` and `{lower}` are text, not placeholders.
    assert!(
        !said.contains("json") && !said.contains("lower"),
        "{refused}"
    );
    // The same node edited twice is one of the problems too, so the body
    // edits' own problems are said with the merged edit below.
    assert!(said.contains("is edited twice"), "{refused}");
    assert_eq!(s.head(ref_mode), before);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    assert!(
        !s.file(ref_mode, ".mdkg/work/epic-batch-epic.md").is_empty(),
        "the first batch's files stay"
    );
    let listed = s.git(&["ls-tree", "-r", "--name-only", &before, "--", ".mdkg/work"]);
    assert!(!listed.contains("fourth"), "{listed}");
    // A body edit that can't apply is said with the rest.
    let body = json!({
        "edits": [{"node": one, "sections": {"No such": "x"},
                   "replace": [{"old": "not in the body", "new": "x"}]}],
        "nodes": [{"key": "FIVE", "type": "task", "title": "Five", "relates": ["NOPE"]}]
    });
    let (code, refused) = s.batch(&body, false);
    assert_ne!(code, 0, "{refused}");
    let said = messages(&refused);
    assert!(said.contains("relates: unknown key NOPE"), "{refused}");
    assert!(said.contains("no section `# No such`"), "{refused}");
    assert_eq!(s.head(ref_mode), before);
    // A dry run refuses the same batch the same way.
    let (code, dry) = s.batch(&body, true);
    assert_ne!(code, 0, "{dry}");
    assert_eq!(codes(&dry), codes(&refused), "{dry}");
    let (_, status) = s.mdkg(&["--as", "lane-a", "status", "--json"]);
    let mine = status["data"]["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["mine"] == true)
        .count();
    assert_eq!(mine, 0, "{status}");
}

#[test]
fn a_bad_batch_is_refused_whole_with_nothing_written_in_the_checkout() {
    refused_whole(false);
}

#[test]
fn a_bad_batch_is_refused_whole_with_nothing_written_on_the_graph_ref() {
    refused_whole(true);
}

#[test]
fn the_graph_with_the_whole_batch_in_it_is_checked_before_anything_is_written() {
    let s = Scratch::new(false);
    let (code, ran) = s.batch(&first_batch(), false);
    assert_eq!(code, 0, "{ran}");
    let one = ran["data"]["ids"]["ONE"].as_str().expect("id").to_owned();
    let before = s.head(false);
    // Each node is fine alone; the new one's `prev` names a node with no
    // `next` back, which the graph refuses.
    let chained = json!({
        "nodes": [{"key": "LATER", "type": "task", "title": "Later",
                   "fields": {"prev": one}}]
    });
    let (code, refused) = s.batch(&chained, false);
    assert_ne!(code, 0, "{refused}");
    assert!(
        codes(&refused).contains(&"edge.prev_next_asymmetric".to_owned()),
        "{refused}"
    );
    // With the edit that adds the edge back, the batch is a valid graph.
    let both = json!({
        "nodes": [{"key": "LATER", "type": "task", "title": "Later",
                   "fields": {"prev": one}}],
        "edits": [{"node": one, "fields": {"next": "{LATER}"}}]
    });
    assert_eq!(s.head(false), before);
    let (code, ran) = s.batch(&both, false);
    assert_eq!(code, 0, "{ran}");
    let later = ran["data"]["ids"]["LATER"].as_str().expect("id");
    let text = fs::read_to_string(s.repo().join(".mdkg/work/task-first-task.md")).expect("one");
    assert!(text.contains(&format!("next: {later}")), "{text}");
}

#[test]
fn a_batch_never_finishes_work_or_sets_a_nodes_identity() {
    let s = Scratch::new(false);
    let (code, ran) = s.batch(&first_batch(), false);
    assert_eq!(code, 0, "{ran}");
    let one = ran["data"]["ids"]["ONE"].as_str().expect("id").to_owned();
    let before = s.head(false);
    for edit in [
        json!({"node": one, "status": "done"}),
        json!({"node": one, "fields": {"id": "task-1"}}),
        json!({"node": one, "fields": {"updated": "2020-01-01T00:00:00.000Z"}}),
    ] {
        let (code, refused) = s.batch(&json!({ "edits": [edit] }), false);
        assert_ne!(code, 0, "{refused}");
        assert_eq!(codes(&refused), ["usage.invalid_arguments"], "{refused}");
    }
    assert_eq!(s.head(false), before);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    // A request the batch doesn't know is refused by name, before any read.
    let (code, refused) = s.batch(&json!({ "nodez": [] }), false);
    // (The CLI's file is the request's `data`.)
    assert_ne!(code, 0, "{refused}");
    assert!(
        messages(&refused).contains("isn't one it takes"),
        "{refused}"
    );
}

#[test]
fn a_line_break_in_an_edited_value_is_refused_with_nothing_written() {
    let s = Scratch::new(false);
    let (code, ran) = s.batch(&first_batch(), false);
    assert_eq!(code, 0, "{ran}");
    let one = ran["data"]["ids"]["ONE"].as_str().expect("id").to_owned();
    let path = ".mdkg/work/task-first-task.md";
    let file = s.file(false, path);
    let before = s.head(false);
    // A title carrying a header of its own would finish the work with no
    // gate, by `status: done` inside the title.
    let injected = "X\nstatus: done\n---";
    for edit in [
        json!({"node": one, "title": injected}),
        json!({"node": one, "fields": {"title": injected}}),
        json!({"node": one, "fields": {"owner": "a\rstatus: done"}}),
        json!({"node": one, "tags": ["a", "b\nstatus: done"]}),
    ] {
        let (code, refused) = s.batch(&json!({ "edits": [edit] }), false);
        assert_ne!(code, 0, "{refused}");
        assert!(
            messages(&refused).contains("line break"),
            "{edit}: {refused}"
        );
    }
    assert_eq!(s.head(false), before);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    assert_eq!(s.file(false, path), file);
}

#[test]
fn a_batch_never_finishes_work_by_a_field_a_created_node_or_its_edit() {
    let s = Scratch::new(false);
    let before = s.head(false);
    for bad in [
        json!({"nodes": [{"key": "A", "type": "task", "title": "A", "status": "done"}]}),
        json!({"nodes": [{"key": "A", "type": "task", "title": "A",
                          "fields": {"status": "done"}}]}),
        json!({"nodes": [{"key": "A", "type": "task", "title": "A"}],
               "edits": [{"node": "A", "status": "done"}]}),
        json!({"nodes": [{"key": "A", "type": "task", "title": "A"}],
               "edits": [{"node": "A", "fields": {"status": "done"}}]}),
    ] {
        let (code, refused) = s.batch(&bad, false);
        assert_ne!(code, 0, "{bad}: {refused}");
        assert_eq!(codes(&refused), ["usage.invalid_arguments"], "{refused}");
    }
    assert_eq!(s.head(false), before);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_placeholder_title_names_the_same_file_on_the_dry_run_and_the_real_one() {
    let s = Scratch::new(false);
    let (code, ran) = s.batch(&first_batch(), false);
    assert_eq!(code, 0, "{ran}");
    let one = ran["data"]["ids"]["ONE"].as_str().expect("id").to_owned();
    let follow = json!({
        "known": {"ONE": one},
        "nodes": [{"key": "NEXT", "type": "task", "title": "Follow {ONE}"},
                  {"key": "AFTER", "type": "task", "title": "After {NEXT}"}]
    });
    let (code, dry) = s.batch(&follow, true);
    assert_eq!(code, 0, "{dry}");
    let (code, ran) = s.batch(&follow, false);
    assert_eq!(code, 0, "{ran}");
    assert_eq!(ran["data"]["plan"], dry["data"]["plan"], "{ran}");
    let after = ran["data"]["plan"]["creates"][1]["path"]
        .as_str()
        .expect("path");
    assert_eq!(after, ".mdkg/work/task-after-next.md", "{ran}");
    // The file's title holds the id.
    let next = ran["data"]["ids"]["NEXT"].as_str().expect("id");
    let text = s.file(false, after);
    assert!(text.contains(&format!("title: After {next}")), "{text}");
}

#[test]
fn a_known_key_must_name_a_node_id() {
    let s = Scratch::new(false);
    let before = s.head(false);
    let bad = json!({
        "known": {"FIRST": "not-an-id"},
        "nodes": [{"key": "A", "type": "task", "title": "A", "body": "See {FIRST}.\n"}]
    });
    let (code, refused) = s.batch(&bad, false);
    assert_ne!(code, 0, "{refused}");
    assert!(
        messages(&refused).contains("known key FIRST doesn't name a node id"),
        "{refused}"
    );
    assert_eq!(s.head(false), before);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_failure_after_the_new_files_are_placed_takes_them_all_back() {
    let s = Scratch::new(false);
    let before = s.head(false);
    let (code, failed) = s.batch_with(&first_batch(), false, &[("MDKG_FAIL_AFTER", "placed")]);
    assert_ne!(code, 0, "{failed}");
    assert!(messages(&failed).contains("injected"), "{failed}");
    assert_eq!(s.head(false), before);
    assert_eq!(
        s.git(&["status", "--porcelain", "--untracked-files=all"]),
        ""
    );
    // And the same batch then runs whole.
    let (code, ran) = s.batch(&first_batch(), false);
    assert_eq!(code, 0, "{ran}");
    assert_eq!(
        ran["data"]["plan"]["creates"][0]["path"],
        ".mdkg/work/epic-batch-epic.md"
    );
}
