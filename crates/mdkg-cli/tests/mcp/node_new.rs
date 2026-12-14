//! Graph writer ownership for node.new and node.batch across interfaces.

use std::fs;
use std::path::{Path, PathBuf};

use mdkg_api::{CallInputs, Caller, Kernel, OpenOptions, Options, Request, Transport};
use mdkg_coord_sqlite::Store;
use serde_json::{Value, json};

use super::{Scratch, Server, cli_json, common, envelope, git, git_out, linked};

const GRAPH: &str = "0192f3a0-0000-7000-8000-000000000000";
const GRAPH_REF: &str = "refs/heads/mdkg-graph";
const REQUEST: &str = "create-once";
const TITLE: &str = "Writer check";

fn checkout(location: &str) -> Scratch {
    let repo = Scratch(common::temp::dir("mdkg-node-new").canonical());
    let root = &repo.0;
    common::test_git::init(root, "main");
    common::claimable_work_template(root, "task");
    let config = json!({
        "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
        "work": {"location": location}
    });
    fs::write(root.join(".mdkg/config.json"), config.to_string()).expect("graph config");
    fs::write(root.join(".gitignore"), "/.worktrees/\n").expect("ignore worktrees");
    git(root, &["add", "."]);
    common::test_git::commit(root, &["-qm", "graph"]);
    repo
}

fn register(root: &Path) -> PathBuf {
    let path = ".worktrees/writer";
    git(root, &["worktree", "add", "-q", "-b", "mdkg-sync", path]);
    git(
        root,
        &["config", &format!("mdkg.graph.{GRAPH}.worktree"), "writer"],
    );
    root.join(path)
}

#[derive(Clone, Copy, Debug)]
enum Via {
    Api,
    Cli,
    Mcp,
}

const INTERFACES: [Via; 3] = [Via::Api, Via::Cli, Via::Mcp];

fn api(root: &Path, name: &str, body: Value) -> Value {
    let kernel = Kernel::new(Options::default());
    let graph = kernel
        .open(root, OpenOptions::default())
        .expect("open graph");
    let _files = graph
        .bind_call_files(&CallInputs::default(), Transport::Library, &mut Vec::new())
        .expect("bind graph files");
    let caller = Caller {
        pid: std::process::id(),
        mark: None,
        actor: Some("agent-x".into()),
        cwd: Some(root.to_path_buf()),
    };
    let call = graph.call(caller).expect("library call");
    let op = mdkg_api::find(name).expect("registered operation");
    let report = call.run(op.name, &Request { op: op.name, body });
    mdkg_api::envelope::answer(op, report)
}

fn new(root: &Path, kind: &str, via: Via) -> Value {
    let body = json!({"node_type": kind, "title": TITLE, "request_id": REQUEST});
    match via {
        Via::Api => api(root, "node.new", body),
        Via::Cli => cli_json(
            root,
            "agent-x",
            &["new", kind, TITLE, "--request-id", REQUEST],
        ),
        Via::Mcp => {
            let reply = Server::start(root)
                .request("tools/call", json!({"name": "node_new", "arguments": body}));
            envelope(&reply["result"])
        }
    }
}

fn batch_data() -> Value {
    json!({"nodes": [{"key": "A", "type": "task", "title": "Batch item"}]})
}

fn batch(root: &Path, via: Via, dry: bool) -> Value {
    let data = batch_data();
    match via {
        Via::Api => api(root, "node.batch", json!({"data": data, "dry": dry})),
        Via::Cli => {
            let input = Scratch(common::temp::dir("mdkg-batch-input").canonical());
            let file = input.0.join("batch.json");
            fs::write(&file, data.to_string()).expect("batch input");
            let mut args = vec!["batch", "--data-file", file.to_str().expect("input path")];
            if dry {
                args.push("--dry");
            }
            cli_json(root, "agent-x", &args)
        }
        Via::Mcp => {
            envelope(&Server::start(root).call("node_batch", json!({"data": data, "dry": dry})))
        }
    }
}

/// Include untracked and ignored files, even temporary files in the writer.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).expect("snapshot folder") {
        let entry = entry.expect("snapshot entry");
        let path = entry.path();
        if entry.file_type().expect("entry type").is_dir() {
            if entry.file_name() != ".git" {
                files.extend(tree(&path));
            }
        } else {
            let bytes = fs::read(&path).expect("snapshot file");
            files.push((path, bytes));
        }
    }
    files.sort();
    files
}

fn refused(root: &Path, writer: &Path, run: impl Fn(&Path, Via) -> Value) {
    let sibling = linked(root, ".worktrees/code");
    let snapshot = || {
        let indexes = [root, writer, &sibling].map(|dir| {
            let index = git_out(dir, &["rev-parse", "--git-path", "index"]);
            fs::read(dir.join(index)).expect("worktree index")
        });
        (
            tree(root),
            indexes,
            git_out(root, &["show-ref", "--head"]),
            git_out(&sibling, &["rev-parse", "HEAD"]),
        )
    };
    let before = snapshot();
    let store = root.join(".git/mdkg/coord.sqlite");
    let had_store = store.exists();
    for caller in [root, &sibling] {
        for via in INTERFACES {
            let out = run(caller, via);
            assert_eq!(out["ok"], false, "{via:?}: {out}");
            let error = &out["diagnostics"][0];
            assert_eq!(error["code"], "config.invalid", "{via:?}: {out}");
            assert!(
                error["message"]
                    .as_str()
                    .expect("diagnostic message")
                    .contains(writer.to_str().expect("writer path")),
                "{via:?}: {out}"
            );
            assert_eq!(snapshot(), before, "{via:?}");
            assert!(!root.join(".git/mdkg/requests").exists(), "{via:?}");
            assert!(!root.join(".git/mdkg/work/root").exists(), "{via:?}");
            assert_eq!(store.exists(), had_store, "{via:?}");
            if had_store {
                let db = Store::open_read_only(&store)
                    .expect("inspect store")
                    .expect("existing store");
                assert_eq!(db.coordinator().expect("coordinator").leases().count(), 0);
                assert!(db.journal().expect("journal").is_empty());
            }
        }
    }
}

/// All three interfaces agree on the id and path for one request.
fn create_once(root: &Path) -> PathBuf {
    let [api, cli, mcp] = INTERFACES.map(|via| {
        let out = new(root, "task", via);
        assert_eq!(out["ok"], true, "{via:?}: {out}");
        let node = &out["data"]["node"];
        let id = node["id"].as_str().expect("node id").to_owned();
        let path = PathBuf::from(node["path"].as_str().expect("node path"));
        (id, path)
    });
    assert_eq!(cli, api);
    assert_eq!(mcp, api);
    api.1
}

#[test]
fn same_tip_requires_the_registered_writer() {
    let repo = checkout("git");
    let root = &repo.0;
    let writer = register(root);
    let refs = git_out(root, &["show-ref", "--head"]);
    assert_eq!(
        git_out(root, &["rev-parse", "HEAD"]),
        git_out(&writer, &["rev-parse", "HEAD"])
    );
    refused(root, &writer, |dir, via| new(dir, "task", via));
    let path = create_once(&writer);
    assert!(writer.join(&path).is_file());
    assert!(!root.join(path).exists());
    assert_eq!(tree(&writer.join(".mdkg/work")).len(), 1);
    assert_eq!(tree(&root.join(".git/mdkg/requests/new")).len(), 1);
    assert_eq!(git_out(root, &["show-ref", "--head"]), refs);
}

fn diverged_writer(root: &Path) -> PathBuf {
    let writer = register(root);
    for (dir, name) in [(root, "code"), (writer.as_path(), "graph")] {
        fs::write(dir.join(name), name).expect("diverging change");
        git(dir, &["add", name]);
        common::test_git::commit(dir, &["-qm", name]);
    }
    drop(Store::open_for_repo(root, 1000).expect("empty store"));
    writer
}

#[test]
fn diverged_checkouts_leave_no_orphan_or_receipt() {
    let repo = checkout("git");
    let writer = diverged_writer(&repo.0);
    refused(&repo.0, &writer, |dir, via| new(dir, "task", via));
}

#[test]
fn chk_and_dec_require_writer() {
    for kind in ["chk", "dec"] {
        let repo = checkout("git");
        let writer = register(&repo.0);
        refused(&repo.0, &writer, |dir, via| new(dir, kind, via));
    }
}

#[test]
fn checkpoint_requires_writer() {
    let repo = checkout("git");
    let root = &repo.0;
    let task = cli_json(root, "agent-x", &["new", "task", "Seed"]);
    let id = task["data"]["node"]["id"].as_str().expect("task id");
    git(root, &["add", ".mdkg"]);
    common::test_git::commit(root, &["-qm", "seed task"]);
    let writer = register(root);
    let args = ["done", id, "--checkpoint"];
    let head = git_out(root, &["rev-parse", "HEAD"]);
    let refs = git_out(root, &["show-ref", "--head"]);
    let index = fs::read(root.join(".git/index")).expect("code index");
    let before = tree(root);
    let out = cli_json(root, "agent-x", &args);
    let error = &out["diagnostics"][0];
    assert_eq!(error["code"], "config.invalid", "{out}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains(writer.to_str().unwrap()),
        "{out}"
    );
    assert_eq!(tree(root), before);
    assert_eq!(git_out(root, &["show-ref", "--head"]), refs);
    assert_eq!(
        fs::read(root.join(".git/index")).expect("code index"),
        index
    );
    assert!(!root.join(".git/mdkg/requests").exists());
    let store = Store::open_read_only(&root.join(".git/mdkg/coord.sqlite"))
        .expect("inspect store")
        .expect("store from seed");
    assert_eq!(
        store.coordinator().expect("coordinator").leases().count(),
        0
    );
    drop(store);

    let claim = cli_json(&writer, "agent-x", &["claim", id]);
    assert_eq!(claim["ok"], true, "{claim}");
    let done = cli_json(&writer, "agent-x", &args);
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["data"]["node"]["status"], "done");
    assert!(
        done["data"]["checkpoint"]
            .as_str()
            .unwrap()
            .starts_with("checkpoint-")
    );
    assert_eq!(git_out(&writer, &["rev-parse", "HEAD^"]), head);
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(tree(&writer.join(".mdkg/work")).len(), 2);
    assert_eq!(tree(&root.join(".mdkg/work")).len(), 1);
}

#[test]
fn old_receipt_recovers_after_move() {
    let repo = checkout("git");
    let root = &repo.0;
    let original = new(root, "task", Via::Api);
    let node = &original["data"]["node"];
    let path = node["path"].as_str().expect("uncommitted node");
    let writer = register(root);
    let before = tree(root);
    let retry = new(&writer, "task", Via::Api);
    let error = &retry["diagnostics"][0];
    assert_eq!(error["code"], "node.exists", "{retry}");
    let hint = error["hint"].as_str().expect("recovery hint");
    assert!(
        hint.contains("move the node") && hint.contains("new --request-id"),
        "{hint}"
    );
    assert_eq!(tree(root), before);

    fs::create_dir_all(writer.join(".mdkg/work")).expect("writer work folder");
    fs::rename(root.join(path), writer.join(path)).expect("move original");
    let recovered = new(&writer, "task", Via::Api);
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(recovered["data"]["node"]["id"], node["id"]);
    assert_eq!(tree(&writer.join(".mdkg/work")).len(), 1);
    assert_eq!(tree(&root.join(".git/mdkg/requests/new")).len(), 1);
}

#[test]
fn registration_changes_before_placement() {
    use mdkg_api::leases::repo::Repo;
    use mdkg_api::record::create::{NewSpec, create};
    use mdkg_api::record::publish::Effects;

    let fixture = checkout("git");
    let root = &fixture.0;
    let before = tree(&root.join(".mdkg"));
    CallInputs::default().scope(|| {
        let repo = Repo::open(root, None, None).expect("standalone checkout");
        let mut store = Store::open_for_repo(root, 1000).expect("store");
        let mut spec = NewSpec {
            node_type: "task".into(),
            title: TITLE.into(),
            ..NewSpec::default()
        };
        let register_on_stage = |step: &str| {
            if step == "staged" {
                register(root);
            }
            Ok(())
        };
        let mut fx = Effects {
            fault: &register_on_stage,
            notices: Vec::new(),
            lease_ttl_ms: 1000,
            requests: Default::default(),
            clock: &|| 1,
            session: None,
        };
        let error = create(&repo, &mut store, "agent-x", &spec, 1, &mut fx)
            .expect_err("writer changed while staged");
        assert!(root.join(".worktrees/writer/.git").is_file());
        assert_eq!(error.diagnostic.code, mdkg_api::Code::ConfigInvalid);
        assert_eq!(tree(&root.join(".mdkg")), before);

        // Direct callers also refuse a known non-writer before the receipt.
        spec.request_id = Some(REQUEST.into());
        fx.fault = &|_| Ok(());
        let error =
            create(&repo, &mut store, "agent-x", &spec, 1, &mut fx).expect_err("non-writer");
        assert_eq!(error.diagnostic.code, mdkg_api::Code::ConfigInvalid);
        assert!(!root.join(".git/mdkg/requests").exists());
        assert_eq!(tree(&root.join(".mdkg")), before);
    });
}

fn refused_batch(root: &Path, via: Via) -> Value {
    let dry = batch(root, via, true);
    let real = batch(root, via, false);
    assert_eq!(dry["ok"], false, "{via:?}: {dry}");
    assert_eq!(dry["diagnostics"], real["diagnostics"], "{via:?}");
    real
}

#[test]
fn batch_same_tip_requires_the_writer() {
    let repo = checkout("git");
    let root = &repo.0;
    let writer = register(root);
    let head = git_out(root, &["rev-parse", "HEAD"]);
    assert_eq!(git_out(&writer, &["rev-parse", "HEAD"]), head);
    refused(root, &writer, refused_batch);

    let dry = batch(&writer, Via::Api, true);
    assert_eq!(dry["ok"], true, "{dry}");
    assert_eq!(dry["data"]["dry"], true);
    assert!(!root.join(".git/mdkg/coord.sqlite").exists());
    let made = batch(&writer, Via::Cli, false);
    assert_eq!(made["ok"], true, "{made}");
    assert_eq!(made["data"]["plan"], dry["data"]["plan"]);
    assert_eq!(git_out(&writer, &["rev-parse", "HEAD^"]), head);
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), head);
    assert!(writer.join(".mdkg/work/task-batch-item.md").is_file());
    assert!(!root.join(".mdkg/work/task-batch-item.md").exists());
}

#[test]
fn batch_diverged_requires_the_writer() {
    let repo = checkout("git");
    let writer = diverged_writer(&repo.0);
    refused(&repo.0, &writer, refused_batch);
}

#[test]
fn batch_validation_precedes_writer_check() {
    for (location, kind, message) in [
        ("local", "task", "doesn't create local work"),
        ("git", "unknown", "doesn't create unknown nodes"),
    ] {
        let repo = checkout(location);
        let writer = register(&repo.0);
        let mut data = batch_data();
        data["nodes"][0]["type"] = kind.into();
        for dry in [false, true] {
            let body = json!({"data": data, "dry": dry});
            let out = api(&repo.0, "node.batch", body.clone());
            let expected = api(&writer, "node.batch", body);
            assert_eq!(out["diagnostics"], expected["diagnostics"], "{out}");
            let error = &out["diagnostics"][0];
            assert_eq!(error["code"], "usage.invalid_arguments", "{out}");
            assert!(
                error["message"].as_str().unwrap().contains(message),
                "{out}"
            );
        }
        assert!(!repo.0.join(".git/mdkg/coord.sqlite").exists());
    }
}

#[test]
fn edits_only_batch_still_checks_the_edit_target() {
    let repo = checkout("git");
    register(&repo.0);
    let data = json!({"edits": [{"node": "MISSING", "title": TITLE}]});
    let out = api(&repo.0, "node.batch", json!({"data": data}));
    assert_eq!(
        out["diagnostics"][0]["message"], "edit: unknown key MISSING",
        "{out}"
    );
    assert!(!repo.0.join(".git/mdkg/coord.sqlite").exists());
}

#[test]
fn only_local_work_bypasses_the_writer() {
    let repo = checkout("local");
    let root = &repo.0;
    let writer = register(root);
    refused(root, &writer, |dir, via| new(dir, "goal", via));
    let before = tree(root);
    let path = root.join(create_once(root));
    assert!(path.is_file());
    assert!(path.starts_with(root.join(".git/mdkg/work/root")));
    assert_eq!(tree(root), before);
}

#[test]
fn standalone_creates_in_place() {
    let repo = checkout("git");
    let path = create_once(&repo.0);
    assert!(path.starts_with(".mdkg/work"));
    assert!(repo.0.join(path).is_file());
}

fn ref_checkout() -> Scratch {
    let repo = checkout("git");
    let root = &repo.0;
    register(root);
    git(root, &["update-ref", GRAPH_REF, "HEAD"]);
    git(root, &["config", "mdkg.graph.ref", GRAPH_REF]);
    git(
        root,
        &["config", &format!("mdkg.graph.{GRAPH}.ref"), GRAPH_REF],
    );
    repo
}

#[test]
fn ref_mode_publishes_once_despite_a_checkout_record() {
    let repo = ref_checkout();
    let root = &repo.0;
    let before = tree(root);
    let head = git_out(root, &["rev-parse", "HEAD"]);
    let path = create_once(root);
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_out(root, &["rev-parse", &format!("{GRAPH_REF}^")]),
        head
    );
    let file = format!("{GRAPH_REF}:{}", path.display());
    assert!(git_out(root, &["show", &file]).contains(TITLE));
    assert_eq!(tree(root), before);
}

#[test]
fn batch_ref_mode_ignores_the_checkout_record() {
    let repo = ref_checkout();
    let root = &repo.0;
    let before = tree(root);
    let head = git_out(root, &["rev-parse", "HEAD"]);
    let made = batch(root, Via::Cli, false);
    assert_eq!(made["ok"], true, "{made}");
    let tip = git_out(root, &["rev-parse", GRAPH_REF]);
    assert_eq!(made["data"]["commit"], tip.as_str());
    assert_eq!(git_out(root, &["rev-parse", &format!("{tip}^")]), head);
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(tree(root), before);
}

fn assert_broken_registration(root: &Path) {
    let before = tree(root);
    let refs = git_out(root, &["show-ref", "--head"]);
    let index = fs::read(root.join(".git/index")).expect("code index");
    let out = new(root, "task", Via::Api);
    assert_eq!(
        out["diagnostics"][0]["code"], "install.unsupported_layout",
        "{out}"
    );
    assert_eq!(tree(root), before);
    assert_eq!(git_out(root, &["show-ref", "--head"]), refs);
    assert_eq!(
        fs::read(root.join(".git/index")).expect("code index"),
        index
    );
    assert!(!root.join(".git/mdkg/requests").exists());
    assert!(!root.join(".git/mdkg/coord.sqlite").exists());
}

#[test]
fn broken_registration_is_an_error() {
    let repo = checkout("git");
    git(
        &repo.0,
        &["config", &format!("mdkg.graph.{GRAPH}.worktree"), "missing"],
    );
    assert_broken_registration(&repo.0);
}

#[test]
fn deleted_writer_is_an_error() {
    let repo = checkout("git");
    let writer = register(&repo.0);
    fs::remove_dir_all(&writer).expect("remove only the writer checkout");
    let backlink = repo.0.join(".git/worktrees/writer/gitdir");
    let before = fs::read(&backlink).expect("registration survives");
    assert_broken_registration(&repo.0);
    assert_eq!(fs::read(backlink).expect("registration retained"), before);
    assert!(!writer.exists());
}

#[test]
fn symlink_to_writer_creates_once() {
    let repo = checkout("git");
    let writer = register(&repo.0);
    let alias = repo.0.join(".worktrees/alias");
    std::os::unix::fs::symlink(&writer, &alias).expect("writer alias");
    let path = create_once(&alias);
    assert!(writer.join(&path).is_file());
    assert!(!repo.0.join(path).exists());
    assert_eq!(tree(&writer.join(".mdkg/work")).len(), 1);
    assert_eq!(tree(&repo.0.join(".git/mdkg/requests/new")).len(), 1);
}

#[test]
fn frozen_writer_precedes_body_validation() {
    let repo = checkout("git");
    let writer = register(&repo.0);
    fs::write(writer.join(".mdkg/config.json"), "damaged").expect("damage tracked config");
    let before = tree(&writer);
    let out = api(
        &writer,
        "node.new",
        json!({"node_type": "task", "title": TITLE, "body": " ", "request_id": REQUEST}),
    );
    let error = &out["diagnostics"][0];
    assert_eq!(error["code"], "io.write_failed", "{out}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("graph worktree needs repair"),
        "{out}"
    );
    assert_eq!(tree(&writer), before);
    assert!(!repo.0.join(".git/mdkg/requests").exists());
    assert!(!repo.0.join(".git/mdkg/coord.sqlite").exists());
}
