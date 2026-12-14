//! Monday's manual checks over three disposable checkout-mode graphs.
//! Labels identify fixture roles. The kernel mints every graph and node ID,
//! and Git supplies the revisions. All graph operations run through Call.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use mdkg_api::init::{InitData, InitRequest, Work};
use mdkg_api::pack::{PackData, PackRequest};
use mdkg_api::record::done::{DoneData, DoneRequest};
use mdkg_api::records::{ShowData, ShowRequest};
use mdkg_api::{Call, Caller, Code, ErrorKind, Kernel, OpenOptions, Options, Report, Request};
use mdkg_coord_sqlite::{Store, git::store_in, ledger::NodeLink};
use mdkg_index::pack::Profile;
use serde_json::{Value, json};

const GRAPH_CHECKOUT: &str = ".worktrees/graph";
const BLU: &str = "Keep the BLU label.";
const D2: &str = "Require manual rollout.";
const APPROVAL: &str = "Approved for the two-project rehearsal.";
const REASON: &str = "Both project revisions and all five passages verified.";
const PASSAGES: [(&str, &str); 5] = [
    ("## B1", "Reuse the existing graph."),
    ("## B2", BLU),
    ("## B3", "Confirm graph absence before initialization."),
    ("## B4", D2),
    ("# B5", "Keep limit = 2 at the approved revision."),
];

const TASK: &str = "# PA

## B1

Reuse the existing graph.

## B2

Keep the BLU label.

# PB

## B3

Confirm graph absence before initialization.

## B4

Require manual rollout.

# B5

Keep limit = 2 at the approved revision.

# Requirements

- R1: The rehearsal shall verify both project revisions before closure.

# Out of scope

Deployment.

# Limits

Use disposable repositories only.

# Done when

One completion is recorded.";

// Keep all three repositories outside the source tree, with cleanup on unwind.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("mdkg-monday-{}", mdkg_format::Uuid7::now()));
        fs::create_dir(&path).expect("fresh fixture");
        Self(path.canonicalize().expect("fixture root"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn data<T>(report: Report<T>) -> T {
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    report.data.expect("kernel reply")
}

fn run(call: &Call, op: &'static str, body: Value) -> Value {
    data(call.run(op, &Request { op, body }))
}

#[derive(Debug, PartialEq)]
struct State {
    head: String,
    refs: String,
    status: String,
    graph_status: Option<String>,
    local_config: String,
    diff: String,
    log: (u64, String),
    journal_len: usize,
}

type GitMetadata = BTreeMap<PathBuf, Option<Vec<u8>>>;

struct Repo {
    root: PathBuf,
    kernel: Kernel,
}

impl Repo {
    fn new(parent: &Path, label: &str, limit: u8) -> Self {
        let repo = Self {
            root: parent.join(label),
            kernel: Kernel::new(Options::default()),
        };
        fs::create_dir(&repo.root).expect("project");
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        repo.git(&["config", "--local", "user.name", "fixture"]);
        repo.git(&["config", "--local", "user.email", "fixture@example.invalid"]);
        fs::write(repo.root.join("limits.txt"), format!("limit = {limit}\n")).expect("code");
        repo.git(&["add", "limits.txt"]);
        repo.git(&["commit", "-qm", label]);
        repo
    }

    fn git_output(&self, args: &[&str]) -> Output {
        let mut command = Command::new("git");
        command.current_dir(&self.root).env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(args)
            .output()
            .expect("fixture git")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self.git_output(args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("git output")
            .trim_end()
            .into()
    }

    fn git_metadata(&self) -> GitMetadata {
        let git = self.root.join(".git");
        let mut entries = BTreeMap::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(dir) = pending.pop() {
            for item in fs::read_dir(git.join(&dir)).expect("Git metadata directory") {
                let item = item.expect("Git metadata entry");
                let path = dir.join(item.file_name());
                if matches!(
                    path.to_str(),
                    Some("objects" | "logs" | "index" | "ORIG_HEAD")
                ) {
                    continue;
                }
                let kind = item.file_type().expect("metadata type");
                let contents = if kind.is_dir() {
                    pending.push(path.clone());
                    None
                } else {
                    assert!(kind.is_file(), "unexpected metadata type at {path:?}");
                    // Listing names alone misses edits to existing hooks and ignore rules.
                    (path.starts_with("hooks") || path == Path::new("info/exclude"))
                        .then(|| fs::read(item.path()).expect("hook or exclude rules"))
                };
                entries.insert(path, contents);
            }
        }
        entries
    }

    fn check_limit(&self, code: &str) -> Result<(), Refusal> {
        let snippet = self.git_output(&["show", &format!("{code}:limits.txt")]);
        if !snippet.status.success() || snippet.stdout.as_slice() != b"limit = 2\n" {
            return Err(Refusal::CodePin);
        }
        Ok(())
    }

    fn head(&self) -> String {
        mdkg_git::head(&self.root).expect("checkout tip").0
    }

    fn caller(&self, actor: &str) -> Caller {
        Caller {
            pid: std::process::id(),
            mark: None,
            actor: Some(actor.into()),
            cwd: Some(self.root.clone()),
        }
    }

    fn call(&self, actor: &str) -> Call {
        let graph = self
            .kernel
            .open(&self.root, OpenOptions::default())
            .expect("graph");
        assert_eq!(graph.mode(), mdkg_api::Mode::Checkout);
        graph.call(self.caller(actor)).expect("graph call")
    }

    fn has_graph(&self) -> bool {
        match self.kernel.open(&self.root, OpenOptions::default()) {
            Ok(graph) => {
                assert_eq!(graph.mode(), mdkg_api::Mode::Checkout);
                return true;
            }
            Err(error) => assert_eq!(error.diagnostic.code, Code::ConfigMissing),
        }
        assert!(!self.root.join(".mdkg").try_exists().expect("graph path"));
        assert!(
            !self
                .root
                .join(".git/mdkg")
                .try_exists()
                .expect("store path")
        );
        false
    }

    fn graph_id(&self) -> String {
        mdkg_graph::config::load(&self.root)
            .expect("graph config")
            .graph_id
            .expect("graph identity")
            .to_string()
    }

    /// Return the new graph's ID only when this call created it. An open
    /// failure other than confirmed absence must never start a second graph.
    fn ensure_graph(&self) -> Option<String> {
        if self.has_graph() {
            return None;
        }
        let folder = self
            .kernel
            .at(&self.root, OpenOptions::default())
            .expect("folder");
        let call = folder.call(self.caller("operator")).expect("folder call");
        let request = InitRequest {
            graph_only: true,
            in_checkout: true,
            work: Some(Work::Shared),
            ..InitRequest::default()
        };
        let init: InitData = data(call.run_as("graph.init", request));
        assert!(!init.already && !init.dry_run && init.git);
        assert_eq!(init.graph_id, self.graph_id());
        Some(init.graph_id)
    }

    fn create(&self, kind: &str, title: &str, status: &str, body: &str) -> String {
        let node = run(
            &self.call("operator"),
            "node.new",
            json!({"node_type": kind, "title": title, "status": status, "body": body}),
        );
        node["node"]["id"].as_str().expect("minted id").to_owned()
    }

    fn commit_graph(&self, message: &str) {
        self.git(&["add", "--", ".mdkg"]);
        self.git(&["commit", "-qm", message]);
    }

    fn lookup(&self, id: &str) -> Report<ShowData> {
        self.call("operator").run_as(
            "node.show",
            ShowRequest {
                id: id.into(),
                ..ShowRequest::default()
            },
        )
    }

    fn show(&self, id: &str) -> Value {
        let node = data(self.lookup(id)).node;
        assert_eq!(node["id"], id);
        node
    }

    fn pack(&self, id: &str, profile: Profile) -> PackData {
        let mut req = PackRequest::of_node(id, 8000);
        req.profile = profile.as_str().into();
        let pack: PackData = data(self.call("operator").run_as("pack.build", req));
        assert_eq!(pack.profile, profile);
        assert_eq!(pack.nodes[0].qid, format!("root:{id}"));
        assert!(pack.nodes.iter().all(|n| !n.cut));
        assert_eq!(pack.omitted, 0);
        pack
    }

    fn store(&self) -> PathBuf {
        store_in(&self.root.join(".git"))
    }

    fn state(&self) -> State {
        let (log, journal_len) =
            Store::with_read_only(&self.store(), |s| Ok((s.log_head()?, s.journal()?.len())))
                .expect("coordinator snapshot")
                .expect("existing store");
        let graph_status = self
            .root
            .join(GRAPH_CHECKOUT)
            .try_exists()
            .expect("graph checkout")
            .then(|| {
                self.git(&[
                    "-C",
                    GRAPH_CHECKOUT,
                    "status",
                    "--porcelain",
                    "--untracked-files=all",
                ])
            });
        State {
            head: self.head(),
            refs: self.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
            status: self.git(&["status", "--porcelain", "--untracked-files=all"]),
            graph_status,
            local_config: self.git(&["config", "--local", "--list"]),
            diff: self.git(&["diff", "HEAD"]),
            log,
            journal_len,
        }
    }

    fn receipts(&self, id: &str) -> Vec<Value> {
        let link = NodeLink::of(id).expect("node link");
        Store::with_read_only(&self.store(), |s| {
            Ok(s.ledger_settles(&link).expect("settlements"))
        })
        .expect("ledger snapshot")
        .expect("existing store")
    }
}

#[derive(Debug, PartialEq)]
enum Refusal {
    MissingGoal,
    Unselected,
    CodePin,
    Passage(&'static str),
    Body,
    Tip,
}

#[derive(Debug, PartialEq)]
struct Evidence {
    tips: [String; 3],
    bodies: [String; 4],
}

struct Monday {
    pf: Repo,
    pa: Repo,
    pb: Repo,
    graphs: [String; 3],
    approved_tips: [String; 3],
    c9: String,
    pb_base: String,
    pb_metadata: GitMetadata,
    blu: String,
    d2: String,
    g4: String,
    t9: String,
    t8: String,
    _scratch: Scratch,
}

impl Monday {
    fn new() -> Self {
        Self::with_pa_limit(2)
    }

    fn with_pa_limit(limit: u8) -> Self {
        let scratch = Scratch::new();
        let pf = Repo::new(&scratch.0, "PF7", 2);
        let pa = Repo::new(&scratch.0, "PA", limit);
        let pb = Repo::new(&scratch.0, "PB", 2);
        let pb_metadata = pb.git_metadata();
        let c9 = pa.head();
        let pb_base = pb.head();
        let portfolio = pf.ensure_graph().expect("new PF7");
        pa.git(&["switch", "-qc", "GA"]);
        let ga = pa.ensure_graph().expect("seed GA");
        let blu = pa.create("dec", "BLU", "accepted", BLU);
        pa.commit_graph("Existing GA");
        let existing = pa.state();

        // Onboarding opens GA as it stands. Only PB needs initialization.
        assert_eq!(pa.ensure_graph(), None);
        assert_eq!(pa.show(&blu)["body"], BLU);
        assert!(!pb.has_graph());
        assert!(!mdkg_git::has_ref(&pb.root, "refs/heads/GB"));
        pb.git(&["switch", "-qc", "GB"]);
        let gb = pb.ensure_graph().expect("new GB");
        let d2 = pb.create("dec", "D2", "accepted", D2);
        pb.commit_graph("R1");
        let initialized = pb.state();
        assert_eq!(pb.ensure_graph(), None);
        assert_eq!(pb.graph_id(), gb);
        assert_eq!(pb.state(), initialized);
        assert_eq!(pb.git(&["rev-parse", "HEAD^"]), pb_base);
        assert_eq!(pa.graph_id(), ga);
        assert_eq!(pa.state(), existing);

        // Identical prose gives neither task the authority to select itself.
        let t8 = pf.create("task", "T8", "todo", TASK);
        let t9 = pf.create("task", "T9", "todo", TASK);
        assert_ne!(t8, t9);
        let agents = pf.root.join(".mdkg/agents");
        fs::create_dir_all(&agents).expect("portfolio roles");
        for role in ["worker", "reviewer"] {
            let definition = json!({"schema": "mdkg.agent.v1", "role": role});
            fs::write(agents.join(format!("{role}.json")), definition.to_string())
                .expect("role definition");
        }
        fs::write(pf.root.join(".gitignore"), ".worktrees/\n").expect("ignore graph checkout");
        pf.git(&["add", ".gitignore"]);
        pf.commit_graph("Portfolio tasks");
        let created = run(
            &pf.call("operator"),
            "node.batch",
            json!({"data": {"nodes": [{
                "key": "G4", "type": "goal", "title": "G4", "body": APPROVAL,
                "relates": [t9], "fields": {"scope_refs": [t9]}
            }]}}),
        );
        let g4 = created["ids"]["G4"].as_str().expect("goal").to_owned();
        assert_eq!(created["commit"], pf.head());
        // The ledger resolves roles and node folders at this committed graph.
        pf.git(&["worktree", "add", "-b", "mdkg-graph", GRAPH_CHECKOUT]);
        let key = format!("mdkg.graph.{portfolio}.worktree");
        pf.git(&["config", "--local", &key, "graph"]);
        assert_eq!(
            mdkg_api::git_env::graph_commit(&pf.root, "").expect("PF7 authority"),
            Some(pf.head())
        );
        // Keep the settlement base fixed while exercising done and its replay.
        pf.git(&["switch", "-qc", "rehearsal"]);
        // Observe the goal commit during setup, before done's own main observation.
        run(&pf.call("operator"), "coordination.status", json!({}));
        Self {
            graphs: [portfolio, ga, gb],
            approved_tips: [pf.head(), pa.head(), pb.head()],
            pf,
            pa,
            pb,
            c9,
            pb_base,
            pb_metadata,
            blu,
            d2,
            g4,
            t9,
            t8,
            _scratch: scratch,
        }
    }

    fn state(&self) -> [State; 3] {
        [self.pf.state(), self.pa.state(), self.pb.state()]
    }

    fn tips(&self) -> [String; 3] {
        [self.pf.head(), self.pa.head(), self.pb.head()]
    }

    fn read(&self, task: &str, code: &str) -> Result<Evidence, Refusal> {
        // GoalRef(PF7,G4) is independently resolved on every pass.
        assert_eq!(self.pf.graph_id(), self.graphs[0]);
        let report = self.pf.lookup(&self.g4);
        if report.failure == Some(ErrorKind::NotFound) {
            assert!(report.data.is_none());
            assert_eq!(report.diagnostics[0].code, Code::NodeNotFound);
            return Err(Refusal::MissingGoal);
        }
        let goal = data(report).node;
        assert_eq!(goal["id"], self.g4);
        assert_eq!(goal["type"], "goal");
        assert_eq!(goal["fields"]["goal_state"], "active");
        assert_eq!(goal["fields"]["scope_refs"], json!([self.t9]));
        let next = run(
            &self.pf.call("operator"),
            "goal.next",
            json!({"goal": self.g4}),
        );
        assert_eq!(next["goal"]["id"], self.g4);
        assert_eq!(next["node"]["id"], self.t9);
        if next["node"]["id"] != task {
            return Err(Refusal::Unselected);
        }
        let selected = self.pf.show(task);
        assert_eq!(selected["type"], "task");
        let body = selected["body"].as_str().expect("full task");
        for (heading, literal) in PASSAGES {
            let section = format!("\n\n{heading}\n\n{literal}\n\n");
            if !body.contains(&section) {
                return Err(Refusal::Passage(heading));
            }
        }
        let a = self.pa.show(&self.blu);
        let b = self.pb.show(&self.d2);
        for node in [&a, &b] {
            assert_eq!(node["type"], "dec");
            assert_eq!(node["status"], "accepted");
        }
        let bodies = [&goal, &selected, &a, &b].map(|n| n["body"].as_str().unwrap_or_default());
        self.pa.check_limit(code)?;
        let main = mdkg_git::rev_verify(&self.pa.root, "refs/heads/main^{commit}")
            .map_err(|_| Refusal::CodePin)?;
        if code != self.c9 || main.as_deref() != Some(code) {
            return Err(Refusal::CodePin);
        }
        assert_eq!(self.pa.graph_id(), self.graphs[1]);
        assert_eq!(self.pb.graph_id(), self.graphs[2]);
        Ok(Evidence {
            tips: self.tips(),
            bodies: bodies.map(str::to_owned),
        })
    }

    fn dispatch(&self, task: &str, code: &str) -> Result<Evidence, Refusal> {
        let evidence = self.read(task, code)?;
        if evidence.bodies.each_ref().map(String::as_str) != [APPROVAL, TASK, BLU, D2] {
            return Err(Refusal::Body);
        }
        let standard = self.pf.pack(&self.g4, Profile::Standard);
        let concise = self.pf.pack(&self.g4, Profile::Concise);
        for pack in [&standard, &concise] {
            assert_eq!(pack.nodes.len(), 2);
            assert_eq!(pack.nodes[1].qid, format!("root:{}", self.t9));
        }
        assert!(standard.markdown.contains(TASK));
        assert!(concise.markdown.contains("## B1"));
        assert!(!concise.markdown.contains("## B4"));
        for (repo, id, passage) in [(&self.pa, &self.blu, BLU), (&self.pb, &self.d2, D2)] {
            assert!(repo.pack(id, Profile::Standard).markdown.contains(passage));
        }
        if evidence.tips != self.approved_tips || self.tips() != evidence.tips {
            return Err(Refusal::Tip);
        }
        Ok(evidence)
    }

    fn done_as(&self, actor: &str) -> Report<DoneData> {
        let request = DoneRequest {
            target: self.t9.clone(),
            checkpoint: false,
            residual: None,
            at: None,
            reason: Some(REASON.into()),
        };
        self.pf.call(actor).run_as("node.done", request)
    }

    fn close(&self, dispatched: &Evidence) -> Result<DoneData, Refusal> {
        let current = self.read(&self.t9, &self.c9)?;
        if current.tips != dispatched.tips {
            return Err(Refusal::Tip);
        }
        if current.bodies != dispatched.bodies {
            return Err(Refusal::Body);
        }
        let verdict = Request {
            op: "entry.req",
            body: json!({"node": self.t9, "entry": "R1", "state": "met", "at": current.tips[0]}),
        };
        let before_worker = self.state();
        let denied = self.pf.call("worker").run(verdict.op, &verdict);
        assert_eq!(denied.failure, Some(ErrorKind::Conflict));
        assert_eq!(denied.diagnostics[0].code, Code::EntryNotAllowed);
        assert!(denied.diagnostics[0].message.contains("a worker may not"));
        let blocked = self.done_as("worker");
        assert_eq!(blocked.failure, Some(ErrorKind::Conflict));
        assert_eq!(blocked.diagnostics[0].code, Code::EntryGateFailed);
        self.assert_no_closure(&before_worker);

        let reviewer = self.pf.call("reviewer");
        // A failing gate carries its evidence alongside a validation failure.
        let op = "entry.gate";
        let gate = reviewer.run(
            op,
            &Request {
                op,
                body: json!({"node": self.t9}),
            },
        );
        assert_eq!(gate.failure, Some(ErrorKind::Validation));
        let pending = gate.data.expect("gate before independent verification");
        assert_eq!(pending["ok"], false);
        assert_eq!(pending["failures"][0]["reason"], "requirements_open");
        assert_eq!(pending["failures"][0]["items"], json!(["R1"]));
        data(reviewer.run(verdict.op, &verdict));
        let gate = run(&reviewer, "entry.gate", json!({"node": self.t9}));
        assert_eq!(gate["ok"], true);
        Ok(data(self.done_as("reviewer")))
    }

    fn assert_no_closure(&self, before: &[State; 3]) {
        for id in [&self.t8, &self.t9] {
            assert!(self.pf.receipts(id).is_empty());
            assert_eq!(self.pf.show(id)["status"], "todo");
        }
        assert_eq!(&self.state(), before);
    }
}

#[test]
fn monday_rehearsal_happy_path_and_rollback() {
    let m = Monday::new();
    let before = m.state();
    let t8 = m.pf.show(&m.t8);
    let prior_entries = run(&m.pf.call("worker"), "entry.list", json!({"node": m.t8}));
    let dispatched = m.dispatch(&m.t9, &m.c9).expect("dispatch");
    m.assert_no_closure(&before);
    let done = m.close(&dispatched).expect("unchanged evidence");
    assert!(!done.already_done);
    assert_eq!(done.node["id"], m.t9);
    assert_eq!(done.node["status"], "done");
    assert_eq!(done.changesets.len(), 1);
    assert_eq!(done.commit, m.pf.head());
    assert_eq!(m.pf.git(&["rev-parse", "HEAD^"]), before[0].head);
    assert_eq!(
        done.node["path"],
        m.pf.git(&["diff", "--name-only", "HEAD^", "HEAD"])
    );
    let list = run(&m.pf.call("worker"), "entry.list", json!({"node": m.t9}));
    assert_eq!(list["done_reason"], REASON);
    assert_eq!(list["entries"][0]["id"], "R1");
    assert_eq!(list["entries"][0]["verified"]["by"], "reviewer");
    assert_eq!(list["entries"][0]["verified"]["sha"], dispatched.tips[0]);
    let receipts = m.pf.receipts(&m.t9);
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0]["at"], done.commit);
    assert_eq!(receipts[0]["changeset"], done.changesets[0]);
    assert_eq!(receipts[0]["reason"], REASON);
    assert_eq!(
        receipts[0]["requirements"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(receipts[0]["requirements"][0]["id"], "R1");
    assert_eq!(receipts[0]["requirements"][0]["state"], "met");
    // ledger_settles returns bodies. The enclosing log record names the closer.
    let records = Store::with_read_only(&m.pf.store(), |s| s.log_texts())
        .expect("portfolio log")
        .expect("portfolio store");
    let closure = records
        .iter()
        .map(|text| serde_json::from_str::<Value>(text).expect("log record"))
        .find(|r| r["kind"] == "ledger.settle" && r["body"] == receipts[0])
        .expect("record for this settlement");
    assert_eq!(closure["actor"], "reviewer");

    let closed = m.state();
    let replay = data(m.done_as("reviewer"));
    assert!(replay.already_done && replay.changesets.is_empty());
    assert_eq!(replay.commit, done.commit);
    assert_eq!(m.pf.receipts(&m.t9), receipts);
    assert_eq!(m.pf.show(&m.t8), t8);
    assert_eq!(
        run(&m.pf.call("worker"), "entry.list", json!({"node": m.t8})),
        prior_entries
    );
    assert!(m.pf.receipts(&m.t8).is_empty());
    assert_eq!(m.state(), closed);
    assert_eq!(closed[1..], before[1..]);

    // Only GB and its private coordinator were absent before onboarding.
    assert_eq!(m.pb.graph_id(), m.graphs[2]);
    assert_eq!(m.pb.head(), dispatched.tips[2]);
    assert!(closed[2].status.is_empty());
    m.pb.git(&["switch", "-q", "main"]);
    m.pb.git(&["update-ref", "-d", "refs/heads/GB", &dispatched.tips[2]]);
    fs::remove_dir_all(m.pb.root.join(".git/mdkg")).expect("discard GB coordinator");
    assert!(!m.pb.has_graph());
    assert!(!mdkg_git::has_ref(&m.pb.root, "refs/heads/GB"));
    assert_eq!(m.pb.head(), m.pb_base);
    assert_eq!(
        m.pb.git(&["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main"
    );
    assert!(
        m.pb.git(&["status", "--porcelain", "--untracked-files=all"])
            .is_empty()
    );
    let config = m.pb.git(&["config", "--local", "--list"]);
    assert!(
        !config
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("mdkg."))
    );
    assert_eq!(m.pb.git_metadata(), m.pb_metadata);
    assert_eq!(m.pa.graph_id(), m.graphs[1]);
    assert_eq!(m.pa.show(&m.blu)["body"], BLU);
    assert_eq!(m.pa.state(), before[1]);
    assert_eq!(m.pf.state(), closed[0]);
}

#[test]
fn monday_refuses_missing_goal_with_identical_bodies() {
    let m = Monday::new();
    let goal = m.pf.show(&m.g4);
    fs::remove_file(m.pf.root.join(goal["path"].as_str().expect("goal path"))).expect("omit G4");
    let before = m.state();
    for id in [&m.t8, &m.t9] {
        assert_eq!(m.pf.show(id)["body"], TASK);
    }
    assert_eq!(m.dispatch(&m.t9, &m.c9), Err(Refusal::MissingGoal));
    m.assert_no_closure(&before);
}

#[test]
fn monday_refuses_changed_second_heading_and_gb_tip_drift() {
    let m = Monday::new();
    let concise = m.pf.pack(&m.g4, Profile::Concise);
    let node = m.pf.show(&m.t9);
    let path = m.pf.root.join(node["path"].as_str().expect("task path"));
    let original = fs::read_to_string(&path).expect("task");
    fs::write(&path, original.replacen("manual", "automatic", 1)).expect("change B4");
    let changed = m.pf.show(&m.t9);
    assert_eq!(changed["body"], TASK.replace("manual", "automatic"));
    assert_eq!(
        m.pf.pack(&m.g4, Profile::Concise).markdown,
        concise.markdown
    );
    let before = m.state();
    assert_eq!(m.dispatch(&m.t9, &m.c9), Err(Refusal::Passage("## B4")));
    m.assert_no_closure(&before);

    fs::write(path, original).expect("restore the synthetic passage");
    let dispatched = m.dispatch(&m.t9, &m.c9).expect("dispatch at R1");
    let tip_before = &dispatched.tips[2];
    m.pb.git(&["commit", "-q", "--allow-empty", "-m", "R2"]);
    let after = m.read(&m.t9, &m.c9).expect("same passages");
    let tip_after = &after.tips[2];
    assert_ne!(tip_before, tip_after);
    assert_eq!(&m.pb.git(&["rev-parse", "HEAD^"]), tip_before);
    assert_eq!(after.bodies, dispatched.bodies);
    assert_eq!(after.tips[..2], dispatched.tips[..2]);
    let drifted = m.state();
    assert_eq!(drifted[1], before[1]);
    assert_eq!(m.dispatch(&m.t9, &m.c9), Err(Refusal::Tip));
    m.assert_no_closure(&drifted);
    assert_eq!(m.close(&dispatched).expect_err("GB advanced"), Refusal::Tip);
    m.assert_no_closure(&drifted);
}

#[test]
fn monday_refuses_changed_decision_body_after_dispatch() {
    let m = Monday::new();
    let dispatched = m.dispatch(&m.t9, &m.c9).expect("dispatch");
    let decision = m.pb.show(&m.d2);
    let path =
        m.pb.root
            .join(decision["path"].as_str().expect("decision path"));
    let original = fs::read_to_string(&path).expect("D2");
    fs::write(path, original.replacen(D2, "Require automatic rollout.", 1)).expect("edit D2");
    assert_eq!(m.pb.show(&m.d2)["body"], "Require automatic rollout.");
    assert_eq!(m.tips(), dispatched.tips);
    let before = m.state();
    assert_eq!(m.close(&dispatched).expect_err("D2 changed"), Refusal::Body);
    m.assert_no_closure(&before);
    assert_eq!(m.dispatch(&m.t9, &m.c9), Err(Refusal::Body));
    m.assert_no_closure(&before);
}

#[test]
fn monday_refuses_unselected_task_and_wrong_code_pin() {
    let m = Monday::new();
    let tree = m.pa.git(&["rev-parse", "main^{tree}"]);
    let c10 = m.pa.git(&["commit-tree", &tree, "-p", &m.c9, "-m", "C10"]);
    assert_ne!(c10, m.c9);
    for code in [&m.c9, &c10] {
        assert_eq!(
            m.pa.git(&["show", &format!("{code}:limits.txt")]),
            "limit = 2"
        );
    }
    let before = m.state();
    assert_eq!(m.dispatch(&m.t8, &m.c9), Err(Refusal::Unselected));
    m.assert_no_closure(&before);
    assert_eq!(m.dispatch(&m.t9, &c10), Err(Refusal::CodePin));
    m.assert_no_closure(&before);
    let missing = "0".repeat(m.c9.len());
    assert_eq!(m.pa.check_limit(&missing), Err(Refusal::CodePin));
    assert_eq!(m.read(&m.t9, &missing), Err(Refusal::CodePin));
    m.assert_no_closure(&before);

    let dispatched = m.dispatch(&m.t9, &m.c9).expect("dispatch at C9");
    m.pa.git(&["update-ref", "refs/heads/main", &c10, &m.c9]);
    assert_eq!(m.pa.git(&["rev-parse", "main"]), c10);
    assert_eq!(m.pa.git(&["show", "main:limits.txt"]), "limit = 2");
    assert_eq!(m.tips(), dispatched.tips);
    let drifted = m.state();
    assert_eq!(m.dispatch(&m.t9, &m.c9), Err(Refusal::CodePin));
    m.assert_no_closure(&drifted);
    assert_eq!(
        m.close(&dispatched).expect_err("main advanced"),
        Refusal::CodePin
    );
    m.assert_no_closure(&drifted);
}

#[test]
fn monday_refuses_changed_limit_at_matching_pin() {
    let m = Monday::with_pa_limit(3);
    assert_eq!(m.pa.git(&["rev-parse", "main"]), m.c9);
    assert_eq!(m.pa.git(&["show", "main:limits.txt"]), "limit = 3");
    let before = m.state();
    assert_eq!(m.dispatch(&m.t9, &m.c9), Err(Refusal::CodePin));
    m.assert_no_closure(&before);
}

#[test]
fn monday_snapshot_detects_hidden_mutations() {
    let m = Monday::new();
    let graph = m.pf.root.join(GRAPH_CHECKOUT);
    let node = m.pf.show(&m.t9);
    let task = node["path"].as_str().expect("task path");
    let clean = m.pf.state();
    assert_eq!(clean.graph_status.as_deref(), Some(""));

    fs::write(graph.join("probe.txt"), "probe\n").expect("untracked checkout file");
    let untracked = m.pf.state();
    assert_eq!(untracked.status, clean.status);
    assert_eq!(untracked.graph_status.as_deref(), Some("?? probe.txt"));
    assert_ne!(untracked, clean);

    fs::write(graph.join(task), "status: done\n").expect("edit checkout task");
    let edited = m.pf.state();
    assert_eq!(edited.status, clean.status);
    assert!(
        edited
            .graph_status
            .as_deref()
            .expect("checkout status")
            .contains(&format!(" M {task}"))
    );
    assert_ne!(edited, untracked);

    m.pf.git(&["config", "--local", "mdkg.probe", "changed"]);
    let configured = m.pf.state();
    assert_ne!(configured.local_config, edited.local_config);
    assert_ne!(configured, edited);
}

#[test]
fn monday_rollback_snapshot_detects_git_residue() {
    let scratch = Scratch::new();
    let repo = Repo::new(&scratch.0, "PB", 2);
    let clean = repo.git_metadata();
    let hooks = repo.root.join(".git/hooks");
    fs::create_dir_all(&hooks).expect("hooks directory");
    fs::write(hooks.join("pre-commit"), "probe\n").expect("hook residue");
    let changed = repo.git_metadata();
    assert!(changed.contains_key(Path::new("hooks/pre-commit")));
    assert_ne!(changed, clean);

    let info = repo.root.join(".git/info");
    fs::create_dir_all(&info).expect("info directory");
    let exclude = info.join("exclude");
    fs::write(&exclude, "original\n").expect("initial rule");
    let original = repo.git_metadata();
    fs::write(exclude, "original\nadded\n").expect("extra rule");
    assert_ne!(repo.git_metadata(), original);
}

#[test]
fn monday_fixture_git_ignores_config_decoy() {
    let scratch = Scratch::new();
    let repo = Repo::new(&scratch.0, "PB", 2);
    fs::write(
        repo.root.join("empty-config"),
        "[fixture]\n\tmarker = unexpected\n",
    )
    .expect("repository config decoy");
    let query = repo.git_output(&["config", "--get", "fixture.marker"]);
    assert_eq!(query.status.code(), Some(1));
    assert!(query.stdout.is_empty());
}
