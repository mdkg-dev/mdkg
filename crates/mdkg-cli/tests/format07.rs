//! `new`, `done` and `retype` in a format 0.7 graph (docs/format-0.7.md),
//! through the binary, in throwaway repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

mod common;

const GRAPH: &str = "0192f3a0-0000-7000-8000-000000000000";

struct Scratch(common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::env::var_os("MDKG_KEEP_SCRATCH").is_none() {
            self.0.cleanup();
        }
    }
}

fn isolated(cmd: &mut Command) -> &mut Command {
    common::without_launcher_env(cmd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
}

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = isolated(Command::new("git").arg("-C").arg(dir).args(args))
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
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

/// A committed repository holding the conformance base, as format 0.7
/// unless `legacy`, plus `files`.
fn repo(legacy: bool, files: &[(&str, String)]) -> Scratch {
    let dir = common::temp::dir("mdkg-cli-format07");
    fs::create_dir_all(&dir).expect("scratch");
    let dir = dir.canonical();
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/base"),
        &dir,
    );
    common::claimable_work_template(&dir, "task");
    let path = dir.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("json");
    if !legacy {
        config["schema_version"] = 3.into();
        config["format_version"] = "0.7".into();
        config["graph_id"] = GRAPH.into();
    }
    if config.get("workspaces").is_none() {
        config["workspaces"] =
            serde_json::json!({ "root": { "path": ".", "enabled": true, "mdkg_dir": ".mdkg" } });
    }
    fs::write(&path, config.to_string()).expect("write config");
    for (rel, text) in files {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(p, text).expect("write");
    }
    common::test_git::init(&dir, "main");
    sh(&dir, &["add", "."]);
    sh(&dir, &["commit", "-q", "-m", "init"]);
    Scratch(dir)
}

fn run(root: &Path, args: &[&str]) -> (i32, Value) {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("--root")
        .arg(root)
        .args(["--as", "lane-a"])
        .args(args)
        .arg("--json")
        .env("MDKG_NOW_MS", mdkg_format::time::now_ms().to_string())
        .output()
        .expect("run mdkg");
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "{args:?}: not JSON: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    common::conforms_envelope(&envelope);
    (out.status.code().unwrap_or(-1), envelope)
}

fn ok(root: &Path, args: &[&str]) -> Value {
    let (code, out) = run(root, args);
    assert_eq!(code, 0, "{args:?}: {out}");
    out
}

fn codes(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(String::from))
        .collect()
}

fn goal(id: &str) -> String {
    format!(
        "---\nid: {id}\ntype: goal\ntitle: Ship it\nstatus: todo\ngoal_state: active\ngoal_condition: done\nlegacy_id: goal-4\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Objective\n"
    )
}

const GOAL: &str = "goal-0192f3a4-0000-7000-8000-000000000001";

const OLD_TASK: &str = "---\nid: task-0192f3a4-0000-7000-8000-000000000007\ntype: task\ntitle: Old\nstatus: todo\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n# Overview\nOld task.\n";

const EARS_BASELINE: &str = ".mdkg/ears-baseline.json";

fn approve_ears_baseline(root: &Path, entries: Value) {
    let mut baseline = entries;
    baseline["graph_id"] = GRAPH.into();
    baseline["commit"] = sh(root, &["rev-parse", "HEAD"]).into();
    commit_ears_baseline(root, &baseline);
}

fn commit_ears_baseline(root: &Path, manifest: &Value) {
    fs::write(root.join(EARS_BASELINE), manifest.to_string()).expect("write EARS baseline");
    sh(root, &["add", "--", EARS_BASELINE]);
    sh(
        root,
        &[
            "commit",
            "-qm",
            "record the approved baseline",
            "--",
            EARS_BASELINE,
        ],
    );
}

#[test]
fn ears_new_save_validate() {
    let r = repo(false, &[]);
    let root = &r.0;
    fs::remove_file(root.join(".mdkg/templates/default/task.md")).expect("use bundled task");
    let (code, report) = run(root, &["new", "task", "Rejected", "--status", "todo"]);
    assert_ne!(code, 0, "{report}");
    assert!(report["diagnostics"][0]["line"].is_number(), "{report}");
    assert!(!root.join(".mdkg/work/task-rejected.md").exists());

    let body = "# Requirements\n- R1: The worker shall retry.\n# Out of scope\nTimeouts.\n# Done when\nThe retry passes.\n";
    fs::write(root.join("body.md"), body).unwrap();
    let made = ok(
        root,
        &[
            "new",
            "task",
            "Accepted",
            "--status",
            "todo",
            "--body-file",
            root.join("body.md").to_str().unwrap(),
        ],
    );
    let node = &made["data"]["node"];
    let id = node["id"].as_str().unwrap();
    let path = root.join(node["path"].as_str().unwrap());
    let before = fs::read_to_string(&path).unwrap();
    ok(root, &["validate"]);
    let edit = ok(root, &["node", "edit", id]);
    let copy = Path::new(edit["data"]["copy"].as_str().unwrap());
    let invalid = before.replace("shall retry", "should retry");
    fs::write(copy, &invalid).unwrap();
    let (code, report) = run(root, &["node", "save", id]);
    assert_ne!(code, 0, "{report}");
    assert!(codes(&report).contains(&"req.not_ears".into()), "{report}");
    assert_eq!(fs::read_to_string(copy).unwrap(), invalid);
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    fs::write(&path, invalid).unwrap();
    let (code, report) = run(root, &["validate"]);
    assert_ne!(code, 0, "{report}");
    assert!(codes(&report).contains(&"req.not_ears".into()), "{report}");
}

#[test]
fn ears_legacy_uses_only_the_committed_baseline() {
    let path = ".mdkg/work/task-old.md";
    let content = OLD_TASK;
    let r = repo(false, &[(path, content.to_owned())]);
    assert_ne!(run(&r.0, &["validate", "--legacy"]).0, 0);
    let anchor = sh(&r.0, &["rev-parse", "HEAD"]);
    let args = ["validate", "--emit-baseline", &anchor];
    let emitted = ok(&r.0, &args);
    let baseline = &emitted["data"]["baseline"];
    assert_eq!(baseline, &ok(&r.0, &args)["data"]["baseline"]);
    assert_eq!(
        baseline["files"][path],
        mdkg_format::Digest::of_bytes(content.as_bytes()).to_string()
    );
    assert_eq!(baseline["files"].as_object().unwrap().len(), 1);
    assert!(!r.0.join(EARS_BASELINE).exists());
    commit_ears_baseline(&r.0, baseline);
    assert_eq!(baseline, &ok(&r.0, &args)["data"]["baseline"]);
    assert_ne!(run(&r.0, &["validate"]).0, 0);
    let report = ok(&r.0, &["validate", "--legacy"]);
    assert_eq!(report["data"]["legacy_tasks"], 1);
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["message"].as_str().unwrap().starts_with("legacy task:"))
    );
    fs::write(
        r.0.join(path),
        content.replace("title: Old", "title: Changed"),
    )
    .unwrap();
    assert_ne!(run(&r.0, &["validate", "--legacy"]).0, 0);
    fs::write(
        r.0.join(path),
        format!("{content}\n{}", common::ACTIVE_TASK_BODY),
    )
    .unwrap();
    sh(&r.0, &["commit", "-qam", "repair the historical task"]);
    ok(&r.0, &["validate", "--legacy"]);
    fs::write(r.0.join(path), content).unwrap();
    assert_ne!(run(&r.0, &["validate", "--legacy"]).0, 0);
    sh(&r.0, &["commit", "-qam", "restore original bytes"]);
    assert_ne!(run(&r.0, &["validate", "--legacy"]).0, 0);
}

#[test]
fn ears_legacy_refuses_manifest_growth_and_anchor_reset() {
    let path = ".mdkg/work/task-old.md";
    let r = repo(false, &[(path, OLD_TASK.to_owned())]);
    let root = &r.0;
    let anchor = sh(root, &["rev-parse", "HEAD"]);
    let initial = ok(root, &["validate", "--emit-baseline", &anchor])["data"]["baseline"].clone();
    commit_ears_baseline(root, &initial);
    ok(root, &["validate", "--legacy"]);
    let mut reduced = initial.clone();
    reduced["files"] = serde_json::json!({});
    commit_ears_baseline(root, &reduced);
    let (exit, report) = run(root, &["validate", "--legacy"]);
    assert_ne!(exit, 0, "{report}");
    assert_eq!(report["data"]["legacy_tasks"], 0);
    assert!(codes(&report).contains(&"req.missing".into()), "{report}");
    fs::write(root.join(EARS_BASELINE), initial.to_string()).unwrap();
    assert_eq!(
        run(root, &["validate", "--legacy"]).1["data"]["legacy_tasks"],
        0
    );
    commit_ears_baseline(root, &initial);
    let (exit, report) = run(root, &["validate", "--legacy"]);
    assert_ne!(exit, 0, "{report}");
    assert!(report.to_string().contains("may only shrink"), "{report}");
    sh(root, &["rm", "-q", EARS_BASELINE]);
    sh(root, &["commit", "-qm", "remove the manifest"]);
    let mut reset = initial;
    reset["commit"] = sh(root, &["rev-parse", "HEAD"]).into();
    commit_ears_baseline(root, &reset);
    let (exit, report) = run(root, &["validate", "--legacy"]);
    assert_ne!(exit, 0, "{report}");
    assert!(
        report
            .to_string()
            .contains("predate the first committed baseline"),
        "{report}"
    );
}

#[test]
fn ears_legacy_grandfathers_unchanged_local_work() {
    let r = repo(false, &[]);
    let root = &r.0;
    let config = root.join(".mdkg/config.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    settings["work"]["location"] = "local".into();
    fs::write(config, settings.to_string()).unwrap();
    sh(root, &["commit", "-qam", "keep work local"]);
    let work = mdkg_graph::store_work::work_dir(root).unwrap().unwrap();
    fs::create_dir_all(&work).unwrap();
    let name = "task-old.md";
    let task = work.join(name);
    // Populate the store as it would look after upgrading an older graph.
    fs::write(&task, OLD_TASK).unwrap();
    let digest = mdkg_format::Digest::of_bytes(OLD_TASK.as_bytes()).to_string();
    approve_ears_baseline(
        root,
        serde_json::json!({"files": {}, "local_files": {(name): digest}}),
    );
    assert_ne!(run(root, &["validate"]).0, 0);
    let report = ok(root, &["validate", "--legacy"]);
    assert!(
        report["diagnostics"].as_array().unwrap().iter().any(|d| {
            d["code"] == "req.missing"
                && d["severity"] == "warning"
                && d["message"].as_str().unwrap().starts_with("legacy task:")
        }),
        "{report}"
    );
    fs::write(
        &task,
        OLD_TASK.replace("Old task.", "An incomplete local edit."),
    )
    .unwrap();
    let (exit, report) = run(root, &["validate", "--legacy"]);
    assert_ne!(exit, 0, "{report}");
    assert!(codes(&report).contains(&"req.missing".into()), "{report}");
    fs::write(&task, OLD_TASK).unwrap();
    let repair = root.join("repair.json");
    fs::write(
        &repair,
        serde_json::json!({
            "edits": [{
                "node": "task-0192f3a4-0000-7000-8000-000000000007",
                "append": common::ACTIVE_TASK_BODY,
            }]
        })
        .to_string(),
    )
    .unwrap();
    ok(root, &["batch", "--data-file", repair.to_str().unwrap()]);
    ok(root, &["validate", "--legacy"]);
    fs::write(task, OLD_TASK).unwrap();
    let (exit, report) = run(root, &["validate", "--legacy"]);
    assert_ne!(exit, 0, "{report}");
    assert_eq!(report["data"]["legacy_tasks"], 0);
    assert!(codes(&report).contains(&"req.missing".into()), "{report}");
    let mut malformed: Value =
        serde_json::from_slice(&fs::read(root.join(EARS_BASELINE)).unwrap()).unwrap();
    malformed["local_files"] = serde_json::json!({"../task-old.md": digest});
    commit_ears_baseline(root, &malformed);
    let (exit, report) = run(root, &["validate", "--legacy"]);
    assert_ne!(exit, 0, "{report}");
    assert!(
        codes(&report).contains(&"usage.invalid_arguments".into()),
        "{report}"
    );
}

#[test]
fn ears_legacy_retires_repairs_on_merged_branches() {
    let path = ".mdkg/work/task-old.md";
    let r = repo(false, &[(path, OLD_TASK.to_owned())]);
    let root = &r.0;
    let task = root.join(path);
    approve_ears_baseline(
        root,
        serde_json::json!({"files": {(path): mdkg_format::Digest::of_bytes(OLD_TASK.as_bytes()).to_string()}}),
    );
    ok(root, &["validate", "--legacy"]);
    sh(root, &["switch", "-qc", "repair"]);
    fs::write(&task, format!("{OLD_TASK}\n{}", common::ACTIVE_TASK_BODY)).unwrap();
    sh(root, &["commit", "-qam", "repair the task"]);
    fs::write(&task, OLD_TASK).unwrap();
    sh(root, &["commit", "-qam", "restore the original bytes"]);
    sh(root, &["switch", "-q", "main"]);
    ok(root, &["validate", "--legacy"]);
    sh(
        root,
        &["merge", "--no-ff", "-qm", "merge repair history", "repair"],
    );
    let (exit, report) = run(root, &["validate", "--legacy"]);
    assert_ne!(exit, 0, "{report}");
    assert!(codes(&report).contains(&"req.missing".into()), "{report}");
}

#[test]
fn ears_archived_tasks_can_be_written_and_validated() {
    let path = ".mdkg/work/task-old.md";
    let text = OLD_TASK.replace(
        "status: todo\n",
        "status: todo\ntags: [archived-realign1117]\n",
    );
    let r = repo(false, &[(path, text.clone())]);
    let root = &r.0;
    ok(root, &["validate"]);
    let (id, updated) = (
        "task-0192f3a4-0000-7000-8000-000000000007",
        text.replace("Old task.", "Archived notes."),
    );
    let edit = ok(root, &["node", "edit", id]);
    fs::write(edit["data"]["copy"].as_str().unwrap(), &updated).unwrap();
    ok(root, &["node", "save", id]);
    assert_eq!(fs::read_to_string(root.join(path)).unwrap(), updated);
}

#[test]
fn new_mints_ids_and_names_files_by_type_and_slug() {
    let r = repo(false, &[(".mdkg/work/goal-ship.md", goal(GOAL))]);
    let a = ok(&r.0, &["new", "task", "Do it", "--parent", "goal-4"]);
    let id = a["data"]["node"]["id"].as_str().expect("id").to_string();
    let parsed = mdkg_format::NodeId::parse(&id).expect("a format 0.7 id");
    assert_eq!(parsed.node_type(), "task");
    assert_eq!(a["data"]["node"]["path"], ".mdkg/work/task-do-it.md");
    let text = fs::read_to_string(r.0.join(".mdkg/work/task-do-it.md")).expect("file");
    // The parent is written as its full id, whatever handle named it.
    assert!(text.contains(&format!("parent: {GOAL}\n")), "{text}");
    let created = text
        .lines()
        .find_map(|l| l.strip_prefix("created: "))
        .expect("created");
    assert!(mdkg_format::node::is_timestamp(created), "{created}");
    // `created` is the UUID's own millisecond.
    let ms: u64 = created[20..23].parse().expect("ms");
    assert_eq!(Some(ms), parsed.uuid().unix_ms().map(|t| t % 1000));
    assert!(text.contains(&format!("updated: {created}\n")));

    // The same title again: the next free name, and another id.
    let b = ok(&r.0, &["new", "task", "Do it"]);
    assert_eq!(b["data"]["node"]["path"], ".mdkg/work/task-do-it-2.md");
    assert_ne!(b["data"]["node"]["id"], a["data"]["node"]["id"]);
    let c = ok(&r.0, &["new", "checkpoint", "Did it"]);
    assert!(
        c["data"]["node"]["id"]
            .as_str()
            .is_some_and(|i| i.starts_with("checkpoint-"))
    );
    assert_eq!(c["data"]["node"]["path"], ".mdkg/work/checkpoint-did-it.md");
    let v = ok(&r.0, &["validate"]);
    assert!(!codes(&v).contains(&"node.stale_type".to_string()), "{v}");
    // Handles in scope and refs are written as full ids too; a URI stays.
    let d = ok(
        &r.0,
        &[
            "new",
            "checkpoint",
            "Scoped",
            "--scope",
            "goal-4",
            "--refs",
            "goal-4,https://x.dev/a",
        ],
    );
    let path = d["data"]["node"]["path"].as_str().expect("path");
    let text = fs::read_to_string(r.0.join(path)).expect("file");
    assert!(text.contains(&format!("scope: [{GOAL}]\n")), "{text}");
    assert!(
        text.contains(&format!("refs: [{GOAL}, https://x.dev/a]\n")),
        "{text}"
    );
    let (code, _) = run(&r.0, &["new", "checkpoint", "Bad", "--scope", "task-404"]);
    assert_eq!(code, 3);
}

#[test]
fn updated_is_never_before_created() {
    // created a minute in the future, as a UUID's time may run ahead.
    let task = "task-0192f3a4-0000-7000-8000-000000000002";
    let ahead = mdkg_format::time::rfc3339_ms(mdkg_format::time::now_ms() + 60_000);
    let r = repo(
        false,
        &[(
            ".mdkg/work/task-a.md",
            format!(
                "---\nid: {task}\ntype: task\ntitle: A\nstatus: todo\ncreated: {ahead}\nupdated: {ahead}\n---\n# Overview\n"
            ),
        )],
    );
    ok(&r.0, &["done", task]);
    let text = fs::read_to_string(r.0.join(".mdkg/work/task-a.md")).expect("file");
    assert!(text.contains(&format!("updated: {ahead}\n")), "{text}");
}

#[test]
fn done_on_a_checkpoint_never_creates_another_checkpoint() {
    for (legacy, profile_c) in [(true, false), (false, false), (false, true)] {
        for with_checkpoint in [false, true] {
            let r = repo(legacy, &[]);
            if profile_c {
                let path = r.0.join(".mdkg/config.json");
                let mut config: Value =
                    serde_json::from_str(&fs::read_to_string(&path).expect("config"))
                        .expect("json");
                config["work"]["committed"] = "none".into();
                fs::write(path, config.to_string()).expect("config");
                sh(&r.0, &["commit", "-q", "-am", "profile C"]);
            }
            let new = ok(&r.0, &["new", "checkpoint", "Milestone"]);
            let id = new["data"]["node"]["id"].as_str().expect("id");
            assert_eq!(new["data"]["node"]["status"], "done");
            ok(&r.0, &["claim", id]);
            let before = sh(&r.0, &["rev-parse", "HEAD"]);
            let args = if with_checkpoint {
                vec!["done", id, "--checkpoint"]
            } else {
                vec!["done", id]
            };
            let done = ok(&r.0, &args);
            assert!(
                done["data"].get("checkpoint").is_none(),
                "legacy={legacy}, profile_c={profile_c}: {done}"
            );
            assert_eq!(done["data"]["node"]["id"], id);
            assert_eq!(done["data"]["node"]["status"], "done");
            let head = sh(&r.0, &["rev-parse", "HEAD"]);
            if profile_c {
                assert_eq!(head, before, "store work creates no git commit");
                assert_eq!(done["data"]["changesets"], serde_json::json!([]));
            } else {
                assert_ne!(head, before, "the original checkpoint is committed");
                assert_eq!(done["data"]["commit"], head);
                assert_eq!(done["data"]["changesets"].as_array().map(Vec::len), Some(1));
            }
            let status = ok(&r.0, &["status"]);
            assert_eq!(status["data"]["leases"], serde_json::json!([]), "{status}");
            let listed = ok(&r.0, &["list", "--type", "checkpoint", "--fields", "id"]);
            assert_eq!(listed["data"]["nodes"], serde_json::json!([{"id": id}]));

            // The recorded checkpoint is still a no-op on a later done,
            // including a retry that asks for another checkpoint.
            let again = ok(&r.0, &["done", id, "--checkpoint"]);
            assert_eq!(again["data"]["already_done"], true, "{again}");
            assert!(again["data"].get("checkpoint").is_none(), "{again}");
            assert_eq!(again["data"]["changesets"], serde_json::json!([]));
            assert_eq!(sh(&r.0, &["rev-parse", "HEAD"]), head);
            let listed_again = ok(&r.0, &["list", "--type", "checkpoint", "--fields", "id"]);
            assert_eq!(listed_again["data"]["nodes"], listed["data"]["nodes"]);

            if with_checkpoint {
                // A task still gets its requested checkpoint in every
                // storage profile; only checkpoints themselves are skipped.
                let task = ok(&r.0, &["new", "task", "Work"]);
                let task_id = task["data"]["node"]["id"].as_str().expect("task id");
                ok(&r.0, &["claim", task_id]);
                let done = ok(&r.0, &["done", task_id, "--checkpoint"]);
                let extra = done["data"]["checkpoint"]
                    .as_str()
                    .expect("task checkpoint");
                assert_ne!(extra, id);
                let listed = ok(&r.0, &["list", "--type", "checkpoint"]);
                assert_eq!(listed["data"]["nodes"].as_array().map(Vec::len), Some(2));
            }
        }
    }
}

#[test]
fn done_writes_a_timestamp() {
    let task = "task-0192f3a4-0000-7000-8000-000000000002";
    let r = repo(
        false,
        &[(
            ".mdkg/work/task-a.md",
            format!(
                "---\nid: {task}\ntype: task\ntitle: A\nstatus: todo\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n"
            ),
        )],
    );
    ok(&r.0, &["done", task]);
    let text = fs::read_to_string(r.0.join(".mdkg/work/task-a.md")).expect("file");
    let updated = text
        .lines()
        .find_map(|l| l.strip_prefix("updated: "))
        .expect("updated");
    assert!(mdkg_format::node::is_timestamp(updated), "{updated}");
    assert!(text.contains("status: done"));
}

#[test]
fn retype_rewrites_the_id_and_every_ref() {
    let task = "task-0192f3a4-0000-7000-8000-000000000002";
    let other = "task-0192f3a4-0000-7000-8000-000000000003";
    let r = repo(
        false,
        &[
            (".mdkg/work/goal-ship.md", goal(GOAL)),
            (
                ".mdkg/work/task-a.md",
                format!(
                    "---\nid: {task}\ntype: task\ntitle: A\nstatus: todo\nparent: {GOAL}\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n"
                ),
            ),
            (
                ".mdkg/work/task-b.md",
                format!(
                    "---\nid: {other}\ntype: task\ntitle: B\nstatus: todo\nrelates: [{task}]\nblocked_by: [{task}]\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n\nAfter [A]({task}).\n{}",
                    common::ACTIVE_TASK_BODY
                ),
            ),
        ],
    );
    let head = sh(&r.0, &["rev-parse", "HEAD"]);
    let out = ok(
        &r.0,
        &["retype", "task-0192f3a4-0000-7000-8000-000000000002", "bug"],
    );
    let bug = task.replacen("task", "bug", 1);
    assert_eq!(out["data"]["node"]["id"], bug.as_str());
    assert_eq!(out["data"]["from"], task);
    assert_eq!(
        out["data"]["rewritten"],
        serde_json::json!([".mdkg/work/task-b.md", ".mdkg/work/task-a.md"])
    );
    let a = fs::read_to_string(r.0.join(".mdkg/work/task-a.md")).expect("a");
    assert!(a.contains(&format!("id: {bug}\ntype: bug\n")), "{a}");
    let b = fs::read_to_string(r.0.join(".mdkg/work/task-b.md")).expect("b");
    assert!(!b.contains(task), "{b}");
    assert!(b.contains(&format!("relates: [{bug}]")) && b.contains(&format!("[A]({bug})")));
    // One commit holds it all.
    assert_ne!(sh(&r.0, &["rev-parse", "HEAD"]), head);
    assert_eq!(sh(&r.0, &["status", "--porcelain"]), "");
    let v = ok(&r.0, &["validate"]);
    assert!(!codes(&v).contains(&"node.stale_type".to_string()), "{v}");
    // Again: nothing left to rewrite. The plan, kept a day, has the files
    // recorded once more, which changes nothing.
    let again = ok(&r.0, &["retype", &bug, "bug"]);
    assert_eq!(again["data"]["rewritten"], serde_json::json!([]));
    assert_eq!(sh(&r.0, &["status", "--porcelain"]), "");
}

#[test]
fn retype_refuses_what_it_cant_do() {
    let task = "task-0192f3a4-0000-7000-8000-000000000002";
    let text = format!(
        "---\nid: {task}\ntype: task\ntitle: A\nstatus: todo\npriority: 1\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n"
    );
    let r = repo(false, &[(".mdkg/work/task-a.md", text.clone())]);
    // An edd can't hold a status or priority: nothing is written.
    let (code, out) = run(&r.0, &["retype", task, "edd"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(
        fs::read_to_string(r.0.join(".mdkg/work/task-a.md")).expect("a"),
        text
    );
    // A goal's active node must stay actionable: a graph-level rule.
    let goal_text = goal(GOAL).replace(
        "legacy_id: goal-4\n",
        &format!("legacy_id: goal-4\nscope_refs: [{task}]\nactive_node: {task}\n"),
    );
    let r2 = repo(
        false,
        &[
            (".mdkg/work/goal-ship.md", goal_text),
            (".mdkg/work/task-a.md", text.clone()),
        ],
    );
    let (code, out) = run(&r2.0, &["retype", task, "epic"]);
    assert_eq!(code, 2, "{out}");
    assert_eq!(
        fs::read_to_string(r2.0.join(".mdkg/work/task-a.md")).expect("a"),
        text
    );
    assert_eq!(sh(&r2.0, &["status", "--porcelain"]), "");
    let (code, out) = run(&r.0, &["retype", task, "widget"]);
    assert_eq!(code, 1, "{out}");
    // A type typed on the command line (D2), not quoted.
    assert_eq!(codes(&out), ["usage.unknown_type"]);
    assert!(
        !out["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("widget")
    );
    // A legacy graph has no UUIDs to keep.
    let legacy = repo(true, &[]);
    let (code, out) = run(&legacy.0, &["retype", "task-1", "bug"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(codes(&out), ["usage.bad_value"]);
}

// Review of 9ce31f5.

fn two_tasks() -> (Scratch, &'static str, &'static str) {
    let task = "task-0192f3a4-0000-7000-8000-000000000002";
    let other = "task-0192f3a4-0000-7000-8000-000000000003";
    let r = repo(
        false,
        &[
            (
                ".mdkg/work/task-a.md",
                format!(
                    "---\nid: {task}\ntype: task\ntitle: A\nstatus: todo\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n{}",
                    common::work_template::retired_task_body()
                ),
            ),
            (
                ".mdkg/work/task-b.md",
                format!(
                    "---\nid: {other}\ntype: task\ntitle: B\nstatus: todo\nrelates: [{task}]\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n{}",
                    common::work_template::retired_task_body()
                ),
            ),
        ],
    );
    (r, task, other)
}

/// Where a stopped retype of `uuid` left its plan in the worktree `r`.
fn journal_path(r: &Path, uuid: &str) -> PathBuf {
    let common = PathBuf::from(sh(
        r,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let top = sh(r, &["rev-parse", "--show-toplevel"]);
    let key = mdkg_format::Digest::of_bytes(top.as_bytes()).to_string();
    let key = &key["sha256:".len()..][..16];
    common
        .join("mdkg/retype")
        .join(format!("{uuid}-{key}.json"))
}

/// What a retype that stopped after writing `files` (graph-relative) leaves:
/// those files rewritten, uncommitted, and its plan naming them.
fn stop_after(r: &Path, uuid: &str, files: &[(&str, String)]) {
    let mut plan = serde_json::Map::new();
    for (rel, text) in files {
        fs::write(r.join(rel), text).expect("write");
        plan.insert(
            (*rel).to_string(),
            mdkg_format::Digest::of_bytes(text.as_bytes())
                .to_string()
                .into(),
        );
    }
    let path = journal_path(r, uuid);
    fs::create_dir_all(path.parent().expect("dir")).expect("mkdir");
    fs::write(
        path,
        serde_json::json!({ "files": Value::Object(plan), "recorded": false }).to_string(),
    )
    .expect("plan");
}

#[test]
fn an_old_unfinished_plan_still_recovers() {
    // Stopped two days ago after every write: the rerun commits and
    // records it, and plans are never swept.
    let uuid = "0192f3a4-0000-7000-8000-000000000002";
    let (r, task, _) = two_tasks();
    let bug = task.replacen("task", "bug", 1);
    let files: Vec<(&str, String)> = [".mdkg/work/task-a.md", ".mdkg/work/task-b.md"]
        .into_iter()
        .map(|rel| {
            let text = fs::read_to_string(r.0.join(rel)).expect("read");
            (
                rel,
                text.replace(task, &bug)
                    .replace("type: task\ntitle: A", "type: bug\ntitle: A"),
            )
        })
        .collect();
    stop_after(&r.0, uuid, &files);
    let plan = journal_path(&r.0, uuid);
    let aged = Command::new("touch")
        .args(["-t", "202001010000"])
        .arg(&plan)
        .status()
        .expect("touch");
    assert!(aged.success());
    let head = sh(&r.0, &["rev-parse", "HEAD"]);
    let out = ok(&r.0, &["retype", &bug, "bug"]);
    assert_eq!(
        out["data"]["recovered"].as_array().map(Vec::len),
        Some(2),
        "{out}"
    );
    assert_ne!(sh(&r.0, &["rev-parse", "HEAD"]), head);
    assert_eq!(sh(&r.0, &["status", "--porcelain"]), "");
    let text = fs::read_to_string(&plan).expect("plan");
    assert!(text.contains("\"recorded\":true"), "{text}");
}

#[test]
fn a_stopped_retype_is_finished_and_committed_by_the_next() {
    let uuid = "0192f3a4-0000-7000-8000-000000000002";
    // Stopped after rewriting B, before the node and the commit.
    let (r, task, _) = two_tasks();
    let bug = task.replacen("task", "bug", 1);
    let b = fs::read_to_string(r.0.join(".mdkg/work/task-b.md")).expect("b");
    stop_after(
        &r.0,
        uuid,
        &[(".mdkg/work/task-b.md", b.replace(task, &bug))],
    );
    let out = ok(&r.0, &["retype", task, "bug"]);
    assert_eq!(
        out["data"]["rewritten"],
        serde_json::json!([".mdkg/work/task-a.md"])
    );
    assert_eq!(
        out["data"]["recovered"],
        serde_json::json!([".mdkg/work/task-b.md"])
    );
    assert_eq!(sh(&r.0, &["status", "--porcelain"]), "");
    // Kept a day after it's recorded, for a rerun after a power loss.
    assert!(journal_path(&r.0, uuid).exists());

    // Stopped after every write, before the commit: the rerun commits.
    let (r, task, _) = two_tasks();
    let bug = task.replacen("task", "bug", 1);
    let files: Vec<(&str, String)> = ["task-a.md", "task-b.md"]
        .iter()
        .map(|f| {
            let rel = if *f == "task-a.md" {
                ".mdkg/work/task-a.md"
            } else {
                ".mdkg/work/task-b.md"
            };
            let text = fs::read_to_string(r.0.join(rel)).expect("read");
            (
                rel,
                text.replace(task, &bug)
                    .replace("type: task\ntitle: A", "type: bug\ntitle: A"),
            )
        })
        .collect();
    stop_after(&r.0, uuid, &files);
    let head = sh(&r.0, &["rev-parse", "HEAD"]);
    let out = ok(&r.0, &["retype", &bug, "bug"]);
    assert_eq!(
        out["data"]["recovered"].as_array().map(Vec::len),
        Some(2),
        "{out}"
    );
    assert_ne!(sh(&r.0, &["rev-parse", "HEAD"]), head);
    assert_eq!(sh(&r.0, &["status", "--porcelain"]), "");
}

#[test]
fn a_rerun_never_takes_unrelated_edits() {
    // B names A and was edited by hand; no retype stopped. Retyping A to
    // its own type changes nothing, and B's edit stays uncommitted.
    let (r, task, _) = two_tasks();
    let b = r.0.join(".mdkg/work/task-b.md");
    let text = fs::read_to_string(&b).expect("b");
    fs::write(&b, text.replace("title: B", "title: B edited")).expect("write");
    let head = sh(&r.0, &["rev-parse", "HEAD"]);
    let out = ok(&r.0, &["retype", task, "task"]);
    assert_eq!(out["data"]["rewritten"], serde_json::json!([]));
    assert_eq!(sh(&r.0, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        sh(&r.0, &["status", "--porcelain"]),
        "M .mdkg/work/task-b.md"
    );
}

#[test]
fn new_keeps_pins_and_edits_keep_permissions() {
    let r = repo(false, &[(".mdkg/work/goal-ship.md", goal(GOAL))]);
    let pinned = format!("{GOAL}@sha256:{}", "a".repeat(64));
    let out = ok(&r.0, &["new", "task", "Pinned", "--refs", &pinned]);
    let path = out["data"]["node"]["path"]
        .as_str()
        .expect("path")
        .to_string();
    let text = fs::read_to_string(r.0.join(&path)).expect("file");
    assert!(text.contains(&format!("refs: [{pinned}]\n")), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        sh(&r.0, &["add", "."]);
        sh(&r.0, &["commit", "-q", "-m", "pinned"]);
        let id = out["data"]["node"]["id"].as_str().expect("id").to_string();
        let file = r.0.join(&path);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("chmod");
        ok(&r.0, &["done", &id]);
        let mode = fs::metadata(&file).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn new_checks_the_graph_before_placing_the_file() {
    let r = repo(false, &[]);
    let missing = "goal-0192f3a4-0000-7000-8000-0000000000ff";
    // A stale temporary from a crashed `new`, ten minutes and more ago.
    let stale =
        r.0.join(".mdkg/work/.mdkg-new-0192f3a4-0000-7000-8000-000000000009.tmp");
    fs::create_dir_all(stale.parent().expect("dir")).expect("mkdir");
    fs::write(&stale, "partial").expect("write");
    let out = Command::new("touch")
        .args(["-t", "202001010000"])
        .arg(&stale)
        .status()
        .expect("touch");
    assert!(out.success());
    let (code, out) = run(&r.0, &["new", "task", "Bad", "--refs", missing]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(codes(&out), ["node.not_found"]);
    let left: Vec<String> = fs::read_dir(r.0.join(".mdkg/work"))
        .expect("dir")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    // Nothing placed, and no temporary left (a stale one is only swept
    // once a node gets that far).
    assert!(!left.iter().any(|n| n.starts_with("task-")), "{left:?}");
    ok(&r.0, &["new", "task", "Good"]);
    let left: Vec<String> = fs::read_dir(r.0.join(".mdkg/work"))
        .expect("dir")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    assert_eq!(left, ["task-good.md"], "{left:?}");
}

#[test]
fn a_date_only_created_is_a_floor_too() {
    let task = "task-0192f3a4-0000-7000-8000-000000000002";
    let r = repo(
        false,
        &[(
            ".mdkg/work/task-a.md",
            format!(
                "---\nid: {task}\ntype: task\ntitle: A\nstatus: todo\ncreated: 2999-01-01\nupdated: 2999-01-02\n---\n# Overview\n"
            ),
        )],
    );
    ok(&r.0, &["done", task]);
    let text = fs::read_to_string(r.0.join(".mdkg/work/task-a.md")).expect("file");
    assert!(
        text.contains("updated: 2999-01-02T00:00:00.000Z\n"),
        "{text}"
    );
}

#[test]
fn new_refuses_a_node_over_the_index_limits_before_placing_it() {
    let r = repo(false, &[(".mdkg/work/goal-ship.md", goal(GOAL))]);
    let path = r.0.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("json");
    // The goal is the one document; one more would exceed the limit.
    config["index"]["limits"]["max_files"] = 1.into();
    fs::write(&path, config.to_string()).expect("write");
    let (code, out) = run(&r.0, &["new", "task", "Over"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(codes(&out), ["index.limit_exceeded"]);
    assert!(!r.0.join(".mdkg/work/task-over.md").exists());
}

fn run_as(root: &Path, actor: &str, args: &[&str]) -> (i32, Value) {
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("--root")
        .arg(root)
        .args(["--as", actor])
        .args(args)
        .arg("--json")
        .env("MDKG_NOW_MS", mdkg_format::time::now_ms().to_string())
        .output()
        .expect("run mdkg");
    let envelope: Value = serde_json::from_slice(&out.stdout).expect("json");
    (out.status.code().unwrap_or(-1), envelope)
}

#[test]
fn a_refused_recovery_keeps_the_plan_for_the_next_try() {
    let uuid = "0192f3a4-0000-7000-8000-000000000002";
    let (r, task, _) = two_tasks();
    let bug = task.replacen("task", "bug", 1);
    let b = fs::read_to_string(r.0.join(".mdkg/work/task-b.md")).expect("b");
    stop_after(
        &r.0,
        uuid,
        &[(".mdkg/work/task-b.md", b.replace(task, &bug))],
    );
    // Someone else holds B: the recovery is refused, and the plan stays.
    let (code, out) = run_as(&r.0, "lane-b", &["claim", ".mdkg/work/task-b.md"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = run(&r.0, &["retype", task, "bug"]);
    assert_eq!(code, 5, "{out}");
    assert!(journal_path(&r.0, uuid).exists());
    let (code, out) = run_as(&r.0, "lane-b", &["release", ".mdkg/work/task-b.md"]);
    assert_eq!(code, 0, "{out}");
    let out = ok(&r.0, &["retype", task, "bug"]);
    assert_eq!(
        out["data"]["rewritten"].as_array().map(Vec::len),
        Some(1),
        "{out}"
    );
    assert_eq!(
        out["data"]["recovered"].as_array().map(Vec::len),
        Some(1),
        "{out}"
    );
    assert_eq!(sh(&r.0, &["status", "--porcelain"]), "");
    // Kept a day after it's recorded, for a rerun after a power loss.
    assert!(journal_path(&r.0, uuid).exists());
}

#[test]
fn a_plan_whose_files_are_committed_is_recorded_again() {
    // Stopped after the git commit, before the coordinator recorded it:
    // the files are clean and hold the plan's content.
    let uuid = "0192f3a4-0000-7000-8000-000000000002";
    let (r, task, _) = two_tasks();
    let bug = task.replacen("task", "bug", 1);
    ok(&r.0, &["retype", task, "bug"]);
    let files: Vec<(&str, String)> = [".mdkg/work/task-a.md", ".mdkg/work/task-b.md"]
        .into_iter()
        .map(|rel| (rel, fs::read_to_string(r.0.join(rel)).expect("read")))
        .collect();
    stop_after(&r.0, uuid, &files);
    let head = sh(&r.0, &["rev-parse", "HEAD"]);
    let out = ok(&r.0, &["retype", &bug, "bug"]);
    assert_eq!(
        out["data"]["recovered"].as_array().map(Vec::len),
        Some(2),
        "{out}"
    );
    assert_eq!(sh(&r.0, &["rev-parse", "HEAD"]), head);
    assert_eq!(sh(&r.0, &["status", "--porcelain"]), "");
    // Kept a day after it's recorded, for a rerun after a power loss.
    assert!(journal_path(&r.0, uuid).exists());
}

#[test]
fn retype_leaves_extension_values_alone() {
    let (r, task, _) = two_tasks();
    let b = r.0.join(".mdkg/work/task-b.md");
    let text = fs::read_to_string(&b).expect("b");
    fs::write(
        &b,
        text.replace(
            "status: todo\n",
            &format!("status: todo\nx-acme.snapshot: {task}\n"),
        ),
    )
    .expect("write");
    sh(&r.0, &["commit", "-qam", "extension"]);
    ok(&r.0, &["retype", task, "bug"]);
    let after = fs::read_to_string(&b).expect("b");
    let bug = task.replacen("task", "bug", 1);
    assert!(
        after.contains(&format!("x-acme.snapshot: {task}\n")),
        "{after}"
    );
    assert!(after.contains(&format!("relates: [{bug}]")), "{after}");
}

#[test]
fn edits_and_format_read_0_7_files_strictly() {
    // A title of one U+00A0 and an extension value padded with U+00A0: text
    // in a 0.7 file, which done and format --write keep.
    let task = "task-0192f3a4-0000-7000-8000-000000000002";
    let text = format!(
        "---\nid: {task}\ntype: task\ntitle: \u{A0}\nstatus: todo\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\nx-acme.note: \u{A0}kept\u{A0}\n---\n# Overview\n{}",
        common::work_template::retired_task_body()
    );
    let r = repo(false, &[(".mdkg/work/task-a.md", text)]);
    ok(&r.0, &["format", "--write"]);
    ok(&r.0, &["done", task]);
    let after = fs::read_to_string(r.0.join(".mdkg/work/task-a.md")).expect("file");
    assert!(after.contains("title: \u{A0}\n"), "{after:?}");
    assert!(
        after.contains("x-acme.note: \u{A0}kept\u{A0}\n"),
        "{after:?}"
    );
    assert!(after.contains("status: done\n"), "{after:?}");
}

#[test]
fn a_stray_cr_never_reaches_format() {
    // `title: \r\r\n` would read as a CR title and write back as an empty
    // one; a 0.7 reader refuses it first, and format leaves the file.
    let task = "task-0192f3a4-0000-7000-8000-000000000002";
    let text = format!(
        "---\nid: {task}\ntype: task\ntitle: \r\r\nstatus: todo\ncreated: 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n"
    );
    let r = repo(false, &[(".mdkg/work/task-a.md", text.clone())]);
    let (code, out) = run(&r.0, &["format", "--write"]);
    assert_ne!(code, 0, "{out}");
    assert_eq!(codes(&out), ["frontmatter.stray_cr"]);
    assert_eq!(
        fs::read_to_string(r.0.join(".mdkg/work/task-a.md")).expect("file"),
        text
    );
}

#[test]
fn a_node_new_writes_never_lacks_a_recommended_heading() {
    // A 0.7 type recommends its template's headings (RC1 F5), so every
    // node `new` makes, of every type it makes, validates without
    // node.heading_missing.
    let r = repo(false, &[]);
    for t in [
        "task",
        "bug",
        "feat",
        "spike",
        "test",
        "epic",
        "goal",
        "checkpoint",
        "edd",
        "dec",
        "prd",
        "prop",
        "rule",
    ] {
        ok(&r.0, &["new", t, &format!("A {t}")]);
    }
    let out = ok(&r.0, &["validate", "--warnings"]);
    let missing: Vec<String> = codes(&out)
        .into_iter()
        .filter(|c| c == "node.heading_missing")
        .collect();
    assert!(missing.is_empty(), "{out}");
}

/// Every file under `dir`, with its bytes, for an unchanged-tree check.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries {
        let entry = entry.expect("entry");
        if entry.file_type().expect("type").is_dir() {
            out.extend(snapshot(&entry.path()));
        } else {
            out.push((entry.path(), fs::read(entry.path()).unwrap_or_default()));
        }
    }
    out.sort();
    out
}

#[test]
fn node_reads_print_stored_extension_keys() {
    let (r, task, other) = two_tasks();
    let b = r.0.join(".mdkg/work/task-b.md");
    let text = fs::read_to_string(&b).expect("b");
    fs::write(
        &b,
        text.replace(
            "status: todo\n",
            "status: todo\nx-acme.delegation.state: granted\nx-acme.delegation.to: [lane-a, lane-b]\nx-acme.flag: true\n",
        ),
    )
    .expect("write");
    sh(&r.0, &["commit", "-qam", "extensions"]);
    let want = serde_json::json!({
        "x-acme.delegation.state": "granted",
        "x-acme.delegation.to": ["lane-a", "lane-b"],
        "x-acme.flag": true,
    });
    // A lease on the other task gives the reads a coordinator to open.
    ok(&r.0, &["claim", task]);
    let head = sh(&r.0, &["rev-parse", "HEAD"]);
    let refs = sh(&r.0, &["for-each-ref"]);
    let git = snapshot(&r.0.join(".git"));
    assert!(
        git.iter()
            .any(|(p, _)| p.extension().is_some_and(|e| e == "sqlite")),
        "no store to check: {:?}",
        git.iter().map(|(p, _)| p).collect::<Vec<_>>()
    );

    // `show --json`: every stored extension key, as stored.
    let shown = ok(&r.0, &["show", other]);
    assert_eq!(shown["data"]["node"]["extensions"], want, "{shown}");
    // A node without extension keys prints none.
    let plain = ok(&r.0, &["show", task]);
    assert!(plain["data"]["node"].get("extensions").is_none(), "{plain}");
    assert!(plain["data"]["node"].get("id").is_some(), "{plain}");

    let node = |out: &Value, id: &str| -> Value {
        out["data"]["nodes"]
            .as_array()
            .expect("nodes")
            .iter()
            .find(|n| n["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} missing: {out}"))
    };
    // The default `list --json` is unchanged.
    let listed = ok(&r.0, &["list"]);
    for id in [task, other] {
        let n = node(&listed, id);
        assert!(n.get("extensions").is_none(), "{n}");
        assert!(n.get("fields").is_none(), "{n}");
    }
    // `--fields all` and `--fields extensions` print them.
    let all = ok(&r.0, &["list", "--fields", "all"]);
    assert_eq!(node(&all, other)["extensions"], want, "{all}");
    assert!(node(&all, task).get("extensions").is_none(), "{all}");
    let picked = ok(&r.0, &["list", "--fields", "extensions"]);
    let n = node(&picked, other);
    assert_eq!(n["extensions"], want, "{picked}");
    assert!(n.get("title").is_none(), "{n}");
    let meta = ok(&r.0, &["show", other, "--meta", "--fields", "extensions"]);
    assert_eq!(meta["data"]["node"]["extensions"], want, "{meta}");

    // The reads wrote nothing: the graph's refs, the work tree and every
    // existing file under `.git/` (including `coord.sqlite`) are byte-for-byte
    // unchanged. Any new file under `.git/` may only be SQLite's ephemeral
    // WAL-index cache (`coord.sqlite-shm` or an empty 0-byte `coord.sqlite-wal`)
    // created by read-only opens.
    assert_eq!(sh(&r.0, &["rev-parse", "HEAD"]), head);
    assert_eq!(sh(&r.0, &["for-each-ref"]), refs);
    assert_eq!(sh(&r.0, &["status", "--porcelain"]), "");
    let store_path = git
        .iter()
        .find(|(p, _)| p.file_name().is_some_and(|n| n == "coord.sqlite"))
        .expect("coord.sqlite in snapshot")
        .0
        .clone();
    let wal_path = store_path.with_file_name("coord.sqlite-wal");
    let shm_path = store_path.with_file_name("coord.sqlite-shm");
    let before_paths: std::collections::BTreeSet<&Path> =
        git.iter().map(|(p, _)| p.as_path()).collect();
    let after = snapshot(&r.0.join(".git"));
    let mut kept = Vec::new();
    for (path, bytes) in after {
        if !before_paths.contains(path.as_path())
            && (path == shm_path || (path == wal_path && bytes.is_empty()))
        {
            continue;
        }
        kept.push((path, bytes));
    }
    assert!(kept == git, "a read changed .git");
}

/// `mdkg` at `root`, run from `cwd`, with `vars` set; the exit code and
/// the envelope (`Null` when a crash printed none).
fn run_in(cwd: &Path, root: &Path, args: &[&str], vars: &[(&str, &str)]) -> (i32, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut cmd)
        .current_dir(cwd)
        .arg("--root")
        .arg(root)
        .args(["--as", "lane-a"])
        .args(args)
        .arg("--json")
        .env("MDKG_NOW_MS", mdkg_format::time::now_ms().to_string());
    for (k, v) in vars {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run mdkg");
    let envelope = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code().unwrap_or(-1), envelope)
}

/// The work files whose name starts with `stem`.
fn work_files(root: &Path, stem: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root.join(".mdkg/work"))
        .expect("work")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(stem))
        .collect();
    names.sort();
    names
}

/// `new --request-id` in a checkout: a retry with the same id and request
/// returns the node the first call made and writes nothing; the same id
/// asking for another node is refused, as a request id another kind of
/// write used is; without the id, `new` mints a node each time.
#[test]
fn new_with_a_request_id_makes_its_node_once() {
    let r = repo(false, &[(".mdkg/work/goal-ship.md", goal(GOAL))]);
    let args = [
        "new",
        "task",
        "Queued",
        "--parent",
        "goal-4",
        "--request-id",
        "op-1",
    ];
    let a = ok(&r.0, &args);
    let id = a["data"]["node"]["id"].as_str().expect("id").to_owned();
    let text = fs::read_to_string(r.0.join(".mdkg/work/task-queued.md")).expect("file");
    let b = ok(&r.0, &args);
    assert_eq!(b["data"]["node"]["id"], id.as_str(), "{b}");
    assert_eq!(b["data"]["node"]["path"], ".mdkg/work/task-queued.md");
    assert!(codes(&b).contains(&"graph.intents".to_string()), "{b}");
    assert_eq!(work_files(&r.0, "task-queued"), ["task-queued.md"]);
    assert_eq!(
        fs::read_to_string(r.0.join(".mdkg/work/task-queued.md")).expect("file"),
        text,
        "the retry rewrites nothing"
    );

    // The same id for another request: another title, type or option.
    for other in [
        vec!["new", "task", "Something else", "--parent", "goal-4"],
        vec!["new", "bug", "Queued", "--parent", "goal-4"],
        vec!["new", "task", "Queued"],
    ] {
        let mut args = other.clone();
        args.extend(["--request-id", "op-1"]);
        let (code, out) = run(&r.0, &args);
        assert_ne!(code, 0, "{other:?}: {out}");
        assert_eq!(codes(&out), ["node.exists"], "{other:?}: {out}");
        assert!(
            out["diagnostics"][0]["hint"]
                .as_str()
                .is_some_and(|h| h.contains("--request-id")),
            "{out}"
        );
    }
    assert_eq!(work_files(&r.0, "task-"), ["task-queued.md"]);

    // Without one, as before: another node each time.
    let c = ok(&r.0, &["new", "task", "Queued"]);
    assert_ne!(c["data"]["node"]["id"], id.as_str());
    assert_eq!(c["data"]["node"]["path"], ".mdkg/work/task-queued-2.md");
    // A malformed id is refused before anything is written.
    for bad in ["-op", "op 1", "op/1", &"x".repeat(129)] {
        let flag = format!("--request-id={bad}");
        let (code, out) = run(&r.0, &["new", "task", "Bad", &flag]);
        assert_ne!(code, 0, "{bad}: {out}");
        assert_eq!(codes(&out), ["usage.invalid_arguments"], "{bad}: {out}");
    }
    assert!(work_files(&r.0, "task-bad").is_empty());
    ok(&r.0, &["validate"]);
}

/// A `new` under a request id that stopped before its file got its name,
/// or after, is finished by the retry: one node, under one id.
#[test]
fn a_retried_request_after_a_crash_makes_one_node() {
    let r = repo(false, &[]);
    for (step, rid, title) in [("staged", "op-s", "Staged"), ("linked", "op-l", "Linked")] {
        let args = ["new", "task", title, "--request-id", rid];
        let (code, _) = run_in(&r.0, &r.0, &args, &[("MDKG_CRASH_AFTER", step)]);
        assert_eq!(code, 86, "{step}");
        let stem = format!("task-{}", title.to_lowercase());
        let first = ok(&r.0, &args);
        let id = first["data"]["node"]["id"].as_str().expect("id").to_owned();
        let again = ok(&r.0, &args);
        assert_eq!(again["data"]["node"]["id"], id.as_str(), "{step}: {again}");
        assert_eq!(work_files(&r.0, &stem), [format!("{stem}.md")], "{step}");
    }
    ok(&r.0, &["validate"]);
}

/// The id works the same from inside an agent's turn and from another
/// repository's turn naming this graph with `--root`: the turn's mark and
/// actor in the environment, run from the other repository's folder.
#[test]
fn a_request_id_works_from_a_turn_and_another_repository() {
    let r = repo(false, &[]);
    let other = repo(false, &[]);
    let turn = [("MDKG_RUN_TURN", "turn-1"), ("MDKG_ACTOR", "lane-x")];
    let args = ["new", "goal", "Queued here", "--request-id", "queue-7"];
    for cwd in [&r.0, &other.0] {
        let (code, out) = run_in(cwd, &r.0, &args, &turn);
        assert_eq!(code, 0, "{out}");
        let (code, again) = run_in(cwd, &r.0, &args, &turn);
        assert_eq!(code, 0, "{again}");
        assert_eq!(again["data"]["node"]["id"], out["data"]["node"]["id"]);
    }
    assert_eq!(
        work_files(&r.0, "goal-queued-here"),
        ["goal-queued-here.md"]
    );
    assert!(!other.0.join(".mdkg/work/goal-queued-here.md").exists());
}

/// A node retyped since its request made it keeps its UUID: a retry
/// returns it under its new id and never writes a second node.
#[test]
fn a_retry_finds_its_node_after_a_retype() {
    let r = repo(false, &[]);
    let args = ["new", "task", "Queued", "--request-id", "op-t"];
    let a = ok(&r.0, &args);
    let id = a["data"]["node"]["id"].as_str().expect("id").to_owned();
    sh(&r.0, &["add", "-A"]);
    sh(&r.0, &["commit", "-qm", "queued"]);
    ok(&r.0, &["retype", &id, "bug"]);
    let uuid = id.strip_prefix("task-").expect("a task id");
    let b = ok(&r.0, &args);
    assert_eq!(b["data"]["node"]["id"], format!("bug-{uuid}"), "{b}");
    let holding: Vec<_> = fs::read_dir(r.0.join(".mdkg/work"))
        .expect("work")
        .filter_map(|e| fs::read_to_string(e.ok()?.path()).ok())
        .filter(|text| {
            text.contains(&format!("id: task-{uuid}")) || text.contains(&format!("id: bug-{uuid}"))
        })
        .collect();
    assert_eq!(holding.len(), 1, "one node holds the UUID");
    ok(&r.0, &["validate"]);
}

/// A retry from another worktree of the clone finds the receipt but not
/// the node, which is uncommitted in the first: refused, never remade.
#[test]
fn a_request_made_in_another_worktree_is_not_made_again() {
    let r = repo(false, &[]);
    let wt = r.0.join("wt-b");
    sh(
        &r.0,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "b",
            wt.to_str().expect("utf-8"),
        ],
    );
    let args = ["new", "task", "Once", "--request-id", "op-w"];
    ok(&r.0, &args);
    let (code, out) = run(&wt, &args);
    assert_ne!(code, 0, "{out}");
    assert_eq!(codes(&out), ["node.exists"], "{out}");
    assert!(!wt.join(".mdkg/work/task-once.md").exists());
}

/// The text the source keys wrap: `guide/intro.md` in the repository.
const INTRO: &str = "# Getting started\n\nWrapped text.\n";

/// [`INTRO`]'s tree digest, as a one-file target.
fn intro_digest() -> String {
    use mdkg_format::source_digest::{Entry, Mode, digest};
    digest(&[Entry::of(Vec::new(), Mode::Regular, INTRO.as_bytes())])
        .expect("digest")
        .to_string()
}

/// The four source keys, as a node file's frontmatter lines: `.`'s
/// `guide/intro.md`, at its `getting-started` heading.
fn source_lines() -> String {
    format!(
        "x-mdkg.source.name: .\nx-mdkg.source.path: guide/intro.md\n\
         x-mdkg.source.anchor: getting-started\nx-mdkg.source.digest: {}\n",
        intro_digest()
    )
}

/// `text` with the source keys after its `title:` line.
fn with_source(text: &str) -> String {
    let at = text.find("\ntitle: ").expect("title") + 1;
    let end = at + text[at..].find('\n').expect("line end") + 1;
    format!("{}{}{}", &text[..end], source_lines(), &text[end..])
}

/// A node made by `new`, then its source keys written through `node edit`
/// and `node save`: kept as written, and printed by `show` under
/// `extensions`. On an edd, a prd, a prop and a proposed dec they validate.
#[test]
fn source_keys_round_trip_through_new_edit_and_show() {
    let r = repo(false, &[]);
    fs::create_dir_all(r.0.join("guide")).expect("guide");
    fs::write(r.0.join("guide/intro.md"), INTRO).expect("intro");
    let digest = intro_digest();
    let want = serde_json::json!({
        "x-mdkg.source.name": ".",
        "x-mdkg.source.path": "guide/intro.md",
        "x-mdkg.source.anchor": "getting-started",
        "x-mdkg.source.digest": digest,
    });
    for t in ["edd", "prd", "prop", "dec"] {
        let made = ok(&r.0, &["new", t, &format!("Wrapped {t}")]);
        let id = made["data"]["node"]["id"].as_str().expect("id").to_string();
        let path = made["data"]["node"]["path"]
            .as_str()
            .expect("path")
            .to_string();
        let edit = ok(&r.0, &["node", "edit", &id]);
        let copy = PathBuf::from(edit["data"]["copy"].as_str().expect("copy"));
        let text = fs::read_to_string(&copy).expect("copy");
        fs::write(&copy, with_source(&text)).expect("edit");
        let saved = ok(&r.0, &["node", "save", &id]);
        assert_eq!(saved["data"]["written"], true, "{saved}");
        let stored = fs::read_to_string(r.0.join(&path)).expect("node");
        assert!(stored.contains(&source_lines()), "{stored}");
        let shown = ok(&r.0, &["show", &id]);
        assert_eq!(shown["data"]["node"]["extensions"], want, "{t}: {shown}");
    }
    let v = ok(&r.0, &["validate"]);
    let found = codes(&v);
    assert!(!found.iter().any(|c| c.starts_with("source.")), "{found:?}");
}

/// Source keys on a rule or an accepted dec are refused by `validate`
/// with `source.authority_node`, and on a work item with
/// `source.wrong_type`: wrapped text never takes a node's authority.
#[test]
fn source_keys_are_refused_where_authority_lives() {
    let cases = [
        ("rule", None, "source.authority_node"),
        ("dec", Some("accepted"), "source.authority_node"),
        ("task", None, "source.wrong_type"),
    ];
    for (t, status, code) in cases {
        let r = repo(false, &[]);
        let mut args = vec!["new", t, "Wrapped"];
        if let Some(s) = status {
            args.extend(["--status", s]);
        }
        let made = ok(&r.0, &args);
        let path = made["data"]["node"]["path"]
            .as_str()
            .expect("path")
            .to_string();
        let before = ok(&r.0, &["validate"]);
        assert!(!codes(&before).iter().any(|c| c.starts_with("source.")));
        let file = r.0.join(&path);
        let text = fs::read_to_string(&file).expect("node");
        fs::write(&file, with_source(&text)).expect("write");
        let (exit, out) = run(&r.0, &["validate"]);
        assert_ne!(exit, 0, "{t}: {out}");
        let found: Vec<&Value> = out["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .filter(|d| d["code"] == code)
            .collect();
        assert_eq!(found.len(), 1, "{t}: {out}");
        assert_eq!(found[0]["severity"], "error", "{t}: {out}");
        assert_eq!(found[0]["path"], path.as_str(), "{t}: {out}");
    }
}

/// [`run`], with `stdin` as the command's standard input.
fn run_stdin(root: &Path, args: &[&str], stdin: &str) -> (i32, Value) {
    use std::io::Write as _;
    let mut child = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("--root")
        .arg(root)
        .args(["--as", "lane-a"])
        .args(args)
        .arg("--json")
        .env("MDKG_NOW_MS", mdkg_format::time::now_ms().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run mdkg");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("mdkg exits");
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "{args:?}: not JSON: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    common::conforms_envelope(&envelope);
    (out.status.code().unwrap_or(-1), envelope)
}

/// A node file's front matter keys, and its body.
fn keys_and_body(root: &Path, envelope: &Value) -> (Vec<String>, String) {
    let path = envelope["data"]["node"]["path"]
        .as_str()
        .expect("node path");
    let text = fs::read_to_string(root.join(path)).expect("node file");
    let (front, body) = text
        .strip_prefix("---\n")
        .and_then(|t| t.split_once("\n---\n"))
        .unwrap_or_else(|| panic!("no front matter: {text}"));
    let keys = front
        .lines()
        .filter_map(|l| l.split_once(':').map(|(k, _)| k.to_owned()))
        .collect();
    (keys, body.to_owned())
}

/// NEWBODY R1: `new --body-file` puts the file's text, or stdin's for
/// `-`, in place of the template's body, under the front matter `new`
/// writes without it, in a format 0.7 graph and a 0.6.0 one. Its CRLF line
/// ends become LF and blank lines at its ends go; every other byte stays.
#[test]
fn new_takes_its_body_from_a_file_or_stdin_under_the_template_s_front_matter() {
    for legacy in [false, true] {
        let r = repo(legacy, &[]);
        let file = r.0.join("body.md");
        fs::write(
            &file,
            "\r\n# Overview\r\n\r\nFrom a file.\r\n\r\n# Requirements\r\n\r\nNone yet.\r\n\r\n",
        )
        .expect("body file");
        let plain = ok(&r.0, &["new", "task", "Plain"]);
        let from_file = ok(
            &r.0,
            &[
                "new",
                "task",
                "From a file",
                "--body-file",
                file.to_str().expect("path"),
            ],
        );
        let (code, from_stdin) = run_stdin(
            &r.0,
            &["new", "task", "From stdin", "--body-file", "-"],
            "# Overview\n\nFrom stdin.\n",
        );
        assert_eq!(code, 0, "{from_stdin}");
        let (plain_keys, plain_body) = keys_and_body(&r.0, &plain);
        assert!(plain_body.contains("# Overview"), "{plain_body}");
        let (keys, body) = keys_and_body(&r.0, &from_file);
        assert_eq!(keys, plain_keys, "legacy={legacy}");
        assert_eq!(
            body, "# Overview\n\nFrom a file.\n\n# Requirements\n\nNone yet.\n",
            "legacy={legacy}"
        );
        let (keys, body) = keys_and_body(&r.0, &from_stdin);
        assert_eq!(keys, plain_keys, "legacy={legacy}");
        assert_eq!(body, "# Overview\n\nFrom stdin.\n", "legacy={legacy}");
        // Byte for byte apart from blank lines at the ends (review 1's
        // F2): an indented first line and trailing spaces stay, and a
        // leading thematic break that isn't front matter is body (F4).
        for exact in [
            "    let x = 1;  \n\nIndented code first.\n",
            "---\n\nAfter a rule.\n",
        ] {
            let (code, out) = run_stdin(
                &r.0,
                &["new", "task", "Exact", "--body-file", "-"],
                &format!("\n\n{exact}\n\n"),
            );
            assert_eq!(code, 0, "{out}");
            assert_eq!(keys_and_body(&r.0, &out).1, exact, "legacy={legacy}");
        }
    }
}

/// The alias number of a 0.6.0 node's id (`task-<n>`).
fn alias(envelope: &Value) -> u64 {
    let id = envelope["data"]["node"]["id"].as_str().expect("id");
    id.rsplit_once('-')
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or_else(|| panic!("no alias number: {id}"))
}

/// NEWBODY R1's refusals, each with its own code, before any side effect,
/// in a format 0.7 graph and a 0.6.0 one (review 1's F1 and F3): a body
/// file that can't be read (`io.read_failed`), a body over
/// `index.limits.max_file_bytes` (`index.limit_exceeded`), one with no
/// text (`node.body_empty`), and a whole node file given as a body
/// (`node.body_invalid`). `.mdkg/` is unchanged, no coordinator store
/// is created, and the request id is still unused.
#[test]
fn new_refuses_a_bad_body_before_any_side_effect() {
    for legacy in [false, true] {
        let r = repo(legacy, &[]);
        let missing = r.0.join("no-such-body.md");
        let folder = r.0.join(".mdkg");
        let store = r.0.join(".git/mdkg");
        let before = snapshot(&folder);
        assert!(!store.exists(), "no store before the first command");
        let big = "x".repeat(9 * 1024 * 1024);
        let refusals: [(&[&str], &str, &str, i32); 5] = [
            (
                &["--body-file", missing.to_str().expect("path")],
                "",
                "io.read_failed",
                1,
            ),
            (
                &["--body-file", folder.to_str().expect("path")],
                "",
                "io.read_failed",
                1,
            ),
            (&["--body-file", "-"], &big, "index.limit_exceeded", 4),
            (&["--body-file", "-"], " \n\t\n", "node.body_empty", 1),
            (
                &["--body-file", "-"],
                "---\nid: task-1\ntype: task\n---\n# Overview\n",
                "node.body_invalid",
                1,
            ),
        ];
        for (flags, stdin, code, exit) in refusals {
            let mut args = vec!["new", "task", "Refused"];
            if !legacy {
                args.extend(["--request-id", "r-1"]);
            }
            args.extend_from_slice(flags);
            let (status, out) = run_stdin(&r.0, &args, stdin);
            assert_eq!(status, exit, "{code}, legacy={legacy}: {out}");
            assert_eq!(codes(&out), [code], "{out}");
            assert!(
                !out.to_string().contains("no-such-body"),
                "the path isn't quoted: {out}"
            );
            assert_eq!(snapshot(&folder), before, "{code}: .mdkg/ unchanged");
            assert!(!store.exists(), "{code}, legacy={legacy}: no store");
        }
        // A request id needs a 0.7 graph; there the refused one is unused.
        let mut args = vec!["new", "task", "Refused", "--body-file", "-"];
        if !legacy {
            args.extend(["--request-id", "r-1"]);
        }
        let (status, out) = run_stdin(&r.0, &args, "# Overview\n\nNow with a body.\n");
        assert_eq!(status, 0, "{out}");
        assert!(!codes(&out).iter().any(|c| c == "graph.intents"), "{out}");
    }
}

/// A body under the limit whose node would be over it is refused before
/// a file, a folder or (in a 0.6.0 graph) an alias is used up (F1).
#[test]
fn new_refuses_a_node_its_body_puts_over_the_file_limit() {
    for legacy in [false, true] {
        let r = repo(legacy, &[]);
        let path = r.0.join(".mdkg/config.json");
        let mut config: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("json");
        config["index"]["limits"]["max_file_bytes"] = 4096.into();
        fs::write(&path, config.to_string()).expect("write");
        sh(&r.0, &["commit", "-q", "-am", "limit"]);
        let first = ok(&r.0, &["new", "task", "First"]);
        let folder = r.0.join(".mdkg");
        let before = snapshot(&folder);
        let (status, out) = run_stdin(
            &r.0,
            &["new", "task", "Over", "--body-file", "-"],
            &"y".repeat(4000),
        );
        assert_ne!(status, 0, "{out}");
        assert_eq!(codes(&out), ["index.limit_exceeded"], "{out}");
        assert_eq!(snapshot(&folder), before, "legacy={legacy}");
        let next = ok(&r.0, &["new", "task", "Next"]);
        if legacy {
            assert_eq!(alias(&next), alias(&first) + 1, "no alias used up");
        }
    }
}
