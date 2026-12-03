//! REPOOPENPOLICY (task-01a1f256-a0ea-752b-b762-cc70844d3fcc): every store
//! open an in-process call makes follows the call's upgrade policy, its
//! graph's `OpenOptions`, never the process's. A linked host whose graph
//! refuses never upgrades a store on any path its calls take: the record
//! copy path (`node.edit`, `node.save`), a lease write (`lease.claim`), and
//! the repository opener the record publish path uses
//! (`Store::open_for_repo`). Outside a call the process's own policy holds,
//! as the CLI's does.
//!
//! The process here would upgrade (`allow_store_upgrades`, without the
//! host's switch), so a refusal can only be the call's. It runs in a child
//! process of its own, so neither the flag nor the environment it clears
//! reaches another test.

use std::path::{Path, PathBuf};

use mdkg_api::{
    Call, Caller, Code, GraphRef as _, Kernel, OpenOptions, Options, Report, Request, Upgrade,
};
use mdkg_coord_sqlite::Store;
use serde_json::{Value, json};

const CHILD: &str = "MDKG_API_TEST_UPGRADE_POLICY";
const TASK: &str = "task-01a18900-0000-7000-8000-0000000000d1";

/// A checkout whose graph is its own files, holding one committed task,
/// with a current store.
struct Checkout(PathBuf);

impl Checkout {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-api-upgrade-policy-{}",
            mdkg_format::Uuid7::now()
        ));
        std::fs::create_dir_all(&dir).expect("fixture folder");
        let c = Self(std::fs::canonicalize(dir).expect("fixture path"));
        test_git::init(&c.0, "trunk");
        c.git(&["config", "user.name", "Graph Test"]);
        c.git(&["config", "user.email", "graph@example.invalid"]);
        c.git(&["config", "mdkg.mainRef", "trunk"]);
        std::fs::create_dir_all(c.0.join(".mdkg/work")).expect("work");
        let config = json!({
            "schema_version": mdkg_graph::config::V07_SCHEMA_VERSION,
            "format_version": mdkg_graph::config::FORMAT_VERSION_07,
            "graph_id": "01a18900-0000-7000-8000-0000000000d0",
            "work": {"location": "git"},
        });
        std::fs::write(
            c.0.join(".mdkg/config.json"),
            serde_json::to_vec_pretty(&config).expect("json"),
        )
        .expect("config");
        std::fs::write(c.0.join(format!(".mdkg/work/{TASK}.md")), body()).expect("node");
        c.git(&["add", "-A"]);
        c.git(&["commit", "-q", "-m", "graph"]);
        std::fs::create_dir_all(c.store().parent().expect("parent")).expect("store folder");
        drop(Store::open_with(&c.store(), 1000, Upgrade::Allow).expect("a current store"));
        c
    }

    fn store(&self) -> PathBuf {
        self.0.join(".git/mdkg/coord.sqlite")
    }

    fn git(&self, args: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(key);
            }
        }
        let out = cmd
            .current_dir(&self.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The store, put one mail schema behind this build's, as a store an
    /// older build left (or a restore swapped in) after the graph opened.
    fn behind(&self) {
        rusqlite::Connection::open(self.store())
            .expect("raw")
            .execute("UPDATE meta SET value = '2' WHERE key = 'msg_schema'", [])
            .expect("an older store");
        assert!(self.pending(), "the fixture is an upgrade candidate");
    }

    /// Whether opening the store for writing would upgrade it.
    fn pending(&self) -> bool {
        mdkg_coord_sqlite::check_on_open(&self.store())
            .expect("check")
            .upgrade
            .is_some()
    }

    /// The store's files: the database, its side files and any copy an
    /// upgrade makes first, with their bytes.
    fn files(&self) -> Vec<(String, Vec<u8>)> {
        let dir = self.store().parent().expect("parent").to_path_buf();
        let mut files: Vec<_> = walk(&dir)
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(&path).unwrap_or_default();
                let name = path
                    .strip_prefix(&dir)
                    .expect("inside")
                    .display()
                    .to_string();
                (name, bytes)
            })
            .collect();
        files.sort();
        files
    }
}

/// The task's node file.
fn body() -> String {
    format!(
        "---\nid: {TASK}\ntype: task\ntitle: A\nstatus: todo\ncreated: \
         2026-11-18T00:00:00.000Z\nupdated: 2026-11-18T00:00:00.000Z\n---\n# Overview\n"
    )
}

impl Drop for Checkout {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read").flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// A call on the checkout's graph, opened by a linked host with `options`
/// while its store was current.
fn call(c: &Checkout, options: OpenOptions) -> Call {
    kernel()
        .open(&c.0, options)
        .expect("the graph opens on a current store")
        .call(Caller {
            actor: Some("tester".into()),
            ..Caller::this_process()
        })
        .expect("call")
}

fn run(call: &Call, name: &str, body: Value) -> Report {
    let op = mdkg_api::find(name).expect("op");
    call.run(op.name, &Request { op: op.name, body })
}

/// Each path a call takes to the store, refused under `options` (as an
/// upgrade it won't make, by `code` where the refusal has one code on
/// every path), leaving the older store exactly as it was.
fn refused_untouched(options: OpenOptions, code: Option<Code>) {
    let c = Checkout::new();
    let call = call(&c, options);
    c.behind();
    // A raw connection holding the store, as a running service's does, so
    // its side files are there before and after.
    let live = rusqlite::Connection::open(c.store()).expect("held");
    live.query_row("PRAGMA schema_version", [], |_| Ok(()))
        .expect("read");
    let before = c.files();
    for (name, body) in [
        // The record copy path: `node edit` takes its lease on the store.
        ("node.edit", json!({"id": TASK})),
        // And `node save`, which publishes the copy under that lease.
        (
            "node.save",
            json!({"id": TASK, "content": format!("{}\nNotes.\n", body()), "preimage": "0".repeat(40)}),
        ),
        // A lease write through the repository's store.
        ("lease.claim", json!({"target": TASK})),
    ] {
        let report = run(&call, name, body);
        assert!(report.failure.is_some(), "{name} ran: {report:?}");
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.message.contains("won't upgrade")
                    && code.is_none_or(|code| d.code == code)),
            "{name} under {options:?}: {:?}",
            report.diagnostics
        );
        assert_eq!(c.files(), before, "{name} left the store untouched");
        assert!(c.pending(), "{name}: still the older store");
    }
    // The openers themselves, run by the host's own operation in its call
    // as a publish's replay or catch-up runs them: the call's policy, not
    // the process's.
    let op = probe_op();
    let opened = call.run_as::<_, serde_json::Value>(op.name, json!({}));
    assert_eq!(opened.failure, None, "{:?}", opened.diagnostics);
    let opened = opened.data.expect("data");
    for opener in ["open_for_repo", "open_for"] {
        assert_eq!(opened[opener], false, "{opener} upgraded: {opened}");
    }
    assert_eq!(c.files(), before, "the openers left the store untouched");
    drop(live);

    // Outside any call, this process's own policy holds, as the CLI's
    // does: the same store upgrades.
    drop(Store::open_for_repo(&c.0, 1000).expect("the process upgrades"));
    assert!(!c.pending(), "upgraded outside a call");
}

/// A host's own operation: `coordination.status`'s row, running [`probe`].
static PROBE_OPS: std::sync::LazyLock<&'static [mdkg_api::OpSpec]> =
    std::sync::LazyLock::new(|| {
        Box::leak(Box::new([mdkg_api::OpSpec {
            name: "test.probe",
            handler: Some(mdkg_api::op!(probe)),
            ..*mdkg_api::find("coordination.status").expect("status op")
        }]))
    });

/// [`probe`]'s row, registered as a host registers its launcher's
/// operations: `Call::run` runs only a registry row (TYPEDPRIVATE F1).
fn probe_op() -> &'static mdkg_api::OpSpec {
    &PROBE_OPS[0]
}

/// A kernel that registers [`probe_op`].
fn kernel() -> Kernel {
    let mut options = Options::default();
    options.launcher_ops = &PROBE_OPS;
    Kernel::new(options)
}

/// Whether each repository opener, the record publish path's
/// (`Store::open_for_repo`) and the record copy path's
/// (`mdkg_api::store::open_for`), opened the call's store.
fn probe(call: &Call, _: &Value) -> Report<Value> {
    let root = call.root().to_path_buf();
    Report::ok(json!({
        "open_for_repo": Store::open_for_repo(&root, 1000).is_ok(),
        "open_for": mdkg_api::store::open_for(&root, 1000).is_ok(),
    }))
}

#[test]
fn a_refusing_linked_host_never_upgrades_on_any_path_its_calls_take() {
    if std::env::var_os(CHILD).is_some() {
        mdkg_coord_sqlite::allow_store_upgrades();
        assert_eq!(
            Upgrade::for_this_process(),
            Upgrade::Allow,
            "this process would upgrade, so a refusal is the call's"
        );
        // A linked host's default refuses (DECISION 6), and so does one
        // that passes the host's switch on as its cause.
        refused_untouched(OpenOptions::default(), None);
        refused_untouched(
            OpenOptions::default().upgrade(Upgrade::Held),
            Some(Code::StoreUpgradeRefused),
        );
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_refusing_linked_host_never_upgrades_on_any_path_its_calls_take",
        ])
        .env(CHILD, "1")
        .env_remove(mdkg_coord_sqlite::REFUSE_UPGRADE_ENV)
        .output()
        .expect("the test runs");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
