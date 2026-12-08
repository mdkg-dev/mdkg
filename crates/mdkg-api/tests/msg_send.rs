//! `msg.send` in process: a linked host sends through the registry's handler,
//! the same function the CLI, MCP and serve run, with no mdkg process. A
//! ranged review request opens its round in the send's transaction, the round
//! cap refuses a third whole, and the refusals keep their codes.

use std::path::{Path, PathBuf};

use mdkg_api::git_env::{GitLayout, in_process_only};
use mdkg_api::mail::sending::SendRequest;
use mdkg_api::{
    CallInputs, Caller, Code, Kernel, OpenOptions, Options, Report, Request, Transport,
};
use serde_json::{Value, json};

const NODE: &str = "task-0192f3a4-0000-7000-8000-00000000c104";
const OTHER: &str = "task-0192f3a4-0000-7000-8000-00000000c105";
const GRAPH: &str = "0192f3a0-0000-7000-8000-000000000000";

/// A git repository holding a format 0.7 graph with one task node and a
/// reviewer `rev`, committed on main, then one commit of the task's on
/// branch `work`: the range a review covers.
struct Fixture {
    root: PathBuf,
    base: String,
    head: String,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("mdkg-api-send-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(root.join(".mdkg/work")).expect("fixture");
        std::fs::create_dir_all(root.join(".mdkg/agents")).expect("fixture");
        let root = std::fs::canonicalize(root).expect("fixture");
        let write = |path: &str, text: &str| std::fs::write(root.join(path), text).expect(path);
        write(
            ".mdkg/config.json",
            &json!({
                "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
                "work": {"location": "git"},
                "coordination": {"reviews": {"routing_mailboxes": ["host"]}}
            })
            .to_string(),
        );
        // A worker reporting to the orchestrator, and a second reviewer.
        for (name, role) in [("wkr", "worker"), ("wkr2", "worker"), ("rev2", "reviewer")] {
            write(
                &format!(".mdkg/agents/{name}.json"),
                &json!({
                    "schema": "mdkg.agent.v1", "harness": "codex", "role": role,
                    "reports_to": "orchestrator", "mode": "auto"
                })
                .to_string(),
            );
        }
        write(
            ".mdkg/agents/rev.json",
            &json!({
                "schema": "mdkg.agent.v1", "harness": "codex", "role": "reviewer",
                "reports_to": "orchestrator", "mode": "auto"
            })
            .to_string(),
        );
        for (id, file) in [(NODE, "task-ledger"), (OTHER, "task-other")] {
            write(
                &format!(".mdkg/work/{file}.md"),
                &format!(
                    "---\nid: {id}\ntype: task\ntitle: Fixture {file}\nstatus: todo\n\
                     created: 2026-10-29T00:00:00.000Z\nupdated: 2026-10-29T00:00:00.000Z\n---\nBody.\n"
                ),
            );
        }
        test_git::init(&root, "main");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "fixture"]);
        let base = git(&root, &["rev-parse", "HEAD"]);
        // The task's own commit, off main: a review range holds one.
        git(&root, &["checkout", "-qb", "work"]);
        std::fs::create_dir_all(root.join("src")).expect("src");
        write("src/lib.rs", "fixed\n");
        git(&root, &["add", "src/lib.rs"]);
        git(&root, &["commit", "-qm", &format!("fix\n\nTask: {NODE}")]);
        let head = git(&root, &["rev-parse", "HEAD"]);
        Self { root, base, head }
    }

    fn range(&self) -> String {
        format!("{}..{}", self.base, self.head)
    }

    /// A call on the graph as `actor`, from this process, as a linked
    /// host makes one; `key` is serve's `Idempotency-Key`.
    fn call(&self, actor: &str, key: Option<&str>) -> mdkg_api::Call {
        self.call_via(actor, key, Transport::Library)
    }

    /// [`Fixture::call`] through `transport`, as that interface makes it.
    fn call_via(&self, actor: &str, key: Option<&str>, transport: Transport) -> mdkg_api::Call {
        self.call_via_with(actor, key, transport, CallInputs::default())
    }

    fn call_via_with(
        &self,
        actor: &str,
        key: Option<&str>,
        transport: Transport,
        inputs: CallInputs,
    ) -> mdkg_api::Call {
        let caller = Caller {
            actor: None,
            ..Caller::this_process()
        };
        Kernel::new(Options::default())
            .open(&self.root, OpenOptions::default())
            .expect("the graph")
            .call_via_with(
                caller,
                Some(actor.to_owned()),
                transport,
                key.map(str::to_owned),
                inputs,
            )
            .expect("a call")
    }

    /// `msg.send` through the registry's JSON handler: what serve and
    /// MCP run.
    fn send_json(&self, actor: &str, body: Value) -> Report {
        let op = mdkg_api::find("msg.send").expect("send's row");
        self.call(actor, None)
            .run(op.name, &Request { op: op.name, body })
    }

    /// `msg.send` through the registry's JSON handler, over `transport`.
    fn send_over(&self, transport: Transport, body: Value) -> Report {
        let op = mdkg_api::find("msg.send").expect("send's row");
        self.call_via("orchestrator", None, transport)
            .run(op.name, &Request { op: op.name, body })
    }

    /// The parts of the message `rev` got with id `id`.
    fn parts_of(&self, id: &str) -> Value {
        let op = mdkg_api::find("msg.inbox").expect("inbox's row");
        let read = self.call("rev", None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"no_mark": true}),
            },
        );
        let data = read.data.expect("data");
        data["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["messageId"] == id)
            .map(|m| m["parts"].clone())
            .unwrap_or_else(|| panic!("{id} not delivered: {data:#}"))
    }

    /// `msg.send` with a typed request, as a linked host runs it
    /// (`Call::run_as`): its file paths have no JSON form.
    fn send(
        &self,
        actor: &str,
        key: Option<&str>,
        req: &SendRequest,
    ) -> Report<mdkg_api::mail::SendData> {
        let op = mdkg_api::find("msg.send").expect("send's row");
        self.call(actor, key).run_as(op.name, req.clone())
    }

    /// A review request on NODE over the fixture's range, to `rev`.
    fn review_request(&self, id: &str) -> SendRequest {
        SendRequest {
            to: Some(vec!["rev".into()]),
            kind: "review_request".into(),
            id: Some(id.into()),
            text: vec!["Review the fix\nwith care".into()],
            node: vec![NODE.into()],
            range: Some(self.range()),
            ..SendRequest::default()
        }
    }

    /// The review rounds on NODE, through the registry's `entry.list`.
    fn rounds(&self) -> Vec<Value> {
        self.entries("review")
    }

    /// NODE's entries of `kind`, as `entry.list` reads them.
    fn entries(&self, kind: &str) -> Vec<Value> {
        let op = mdkg_api::find("entry.list").expect("entry list's row");
        let listed = self.call("rev", None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"node": NODE, "kind": kind}),
            },
        );
        assert_eq!(listed.failure, None, "{:?}", listed.diagnostics);
        listed.data.expect("data")["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The messages delivered to `rev`.
    fn delivered(&self) -> usize {
        let op = mdkg_api::find("msg.inbox").expect("inbox's row");
        let read = self.call("rev", None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"no_mark": true}),
            },
        );
        assert_eq!(read.failure, None, "{:?}", read.diagnostics);
        read.data.expect("data")["messages"]
            .as_array()
            .map_or(0, Vec::len)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = git_run(root, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// `git <args>` in `root` with the fixture's settings, as it ran.
fn git_run(root: &Path, args: &[&str]) -> std::process::Output {
    git_command(root, args).output().expect("git runs")
}

fn git_command(root: &Path, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

/// The error a refused report carries.
fn refusal<T>(report: &Report<T>) -> &str {
    assert!(
        report.failure.is_some(),
        "refused: {:?}",
        report.diagnostics
    );
    report
        .diagnostics
        .iter()
        .find(|d| d.severity == mdkg_format::Severity::Error)
        .map(|d| d.code.as_str())
        .expect("an error")
}

/// Linux enforces write permission on a pathname datagram socket at sendto.
#[cfg(target_os = "linux")]
#[test]
fn denied_doorbell_warns_only_on_the_send_that_committed_with_it() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().is_root() {
        return; // Root can send through a mode-000 socket.
    }
    let f = Fixture::new();
    let send = |id| {
        f.send_json(
            "wkr",
            json!({"id":id, "to":"rev", "kind":"note", "text":id}),
        )
    };
    let seed = send("seed");
    assert!(seed.failure.is_none(), "{:?}", seed.diagnostics);
    let path = f.root.join(".git/mdkg/coord.sqlite");
    let mut waiter = mdkg_api::wake::Waiter::arm_for(&path, Some("rev"));
    let bell = waiter.nudge();
    let socket = bell
        .path()
        .unwrap_or_else(|| panic!("mailbox doorbell did not arm: {:?}", waiter.take_notes()));
    let permissions = std::fs::metadata(socket).unwrap().permissions();
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o000)).unwrap();
    let denied = send("denied");
    std::fs::set_permissions(socket, permissions).unwrap();

    assert!(denied.failure.is_none(), "{:?}", denied.diagnostics);
    assert!(denied.diagnostics.iter().any(|d| d.code == Code::WakeRingDenied
        && d.severity == mdkg_format::Severity::Warning), "{:?}", denied.diagnostics);
    let next = send("next");
    assert!(next.failure.is_none(), "{:?}", next.diagnostics);
    assert!(
        next.diagnostics
            .iter()
            .all(|d| d.code != Code::WakeRingDenied),
        "{:?}",
        next.diagnostics
    );
    assert_eq!(f.parts_of("denied")[0]["text"], "denied");
    assert_eq!(f.parts_of("next")[0]["text"], "next");
}

/// A ranged review request sent in process, through the registry's handler
/// with the JSON request serve and MCP give, opens its round in the send, and
/// the round is open on the node; the same request again is a duplicate with
/// no second round.
#[test]
fn a_ranged_review_request_sent_in_process_opens_its_round() {
    let f = Fixture::new();
    let body = json!({
        "to": "rev", "kind": "review_request", "id": "rr-1",
        "text": "Review the fix\nwith care", "node": NODE, "range": f.range(),
    });
    let sent = f.send_json("orchestrator", body.clone());
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    let data = sent.data.expect("data");
    assert_eq!(data["message"]["messageId"], "rr-1", "{data:#}");
    assert_eq!(data["round"]["entry"], format!("{NODE}#V1"), "{data:#}");
    let rounds = f.rounds();
    assert_eq!(rounds.len(), 1, "{rounds:#?}");
    assert_eq!(rounds[0]["state"], "requested", "{rounds:#?}");
    assert_eq!(rounds[0]["title"], "Review the fix");
    assert_eq!(
        rounds[0]["range"],
        json!({"base": f.base, "sha": f.head}),
        "{rounds:#?}"
    );
    assert_eq!(rounds[0]["reviewers"], json!(["rev"]));
    assert_eq!(rounds[0]["request"], "rr-1");
    assert_eq!(f.delivered(), 1);
    let again = f.send_json("orchestrator", body);
    assert_eq!(again.failure, None, "{:?}", again.diagnostics);
    let again = again.data.expect("data");
    assert_eq!(again["duplicate"], true, "{again:#}");
    assert!(again["round"].is_null(), "{again:#}");
    assert_eq!(f.rounds().len(), 1);
}

fn opener_refuses(f: &Fixture, report: &Report<Value>, code: Code, commit: &str) {
    assert_eq!(refusal(report), code.as_str());
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.code == code && d.message.contains(commit)),
        "the refusal must name {commit}: {:?}",
        report.diagnostics
    );
    assert!(report.data.is_none());
    assert!(f.rounds().is_empty());
    assert_eq!(f.delivered(), 0);
}

fn opener_request(id: &str, base: &str, head: &str) -> Value {
    json!({
        "to": "rev", "kind": "review_request", "id": id,
        "text": "Review the candidate", "node": NODE, "range": format!("{base}..{head}"),
    })
}

fn empty_commit(f: &Fixture, message: &str) -> String {
    git(&f.root, &["commit", "--allow-empty", "-qm", message]);
    git(&f.root, &["rev-parse", "HEAD"])
}

#[test]
fn opener_refuses_a_divergent_range_and_names_its_head() {
    let f = Fixture::new();
    git(&f.root, &["checkout", "-qb", "candidate", &f.base]);
    let head = empty_commit(&f, &format!("candidate\n\nTask: {NODE}"));
    let report = f.send_json(
        "orchestrator",
        opener_request("rr-divergent", &f.head, &head),
    );
    opener_refuses(&f, &report, Code::EntryRangeNotAncestor, &head);
}

#[test]
fn opener_refuses_foreign_and_unnamed_commits_under_a_valid_tip() {
    let f = Fixture::new();
    for message in [
        format!("foreign\n\nTask: {OTHER}"),
        "no task".to_string(),
        format!("mixed\n\nTask: {NODE}\nTask: {OTHER}"),
    ] {
        git(&f.root, &["checkout", "-qB", "candidate", &f.head]);
        let wrong = empty_commit(&f, &message);
        let head = empty_commit(&f, &format!("tip\n\nTask: {NODE}"));
        let report = f.send_json(
            "orchestrator",
            opener_request("rr-off-task", &f.head, &head),
        );
        opener_refuses(&f, &report, Code::EntryRangeWrongTask, &wrong);
    }
}

/// A range holding none of the task's commits (main..main, or only a
/// sibling's landed ones) opens no round and sends nothing. N1 (the task's
/// commits with landed siblings) is the next test's second send.
#[test]
fn opener_refuses_a_range_with_none_of_the_tasks_commits() {
    let f = Fixture::new();
    let main = git(&f.root, &["rev-parse", "main"]);
    assert_eq!(main, f.base);
    let report = f.send_json("orchestrator", opener_request("rr-empty", &main, &main));
    opener_refuses(&f, &report, Code::EntryRangeEmpty, &main);
    assert!(
        report.diagnostics.iter().any(|d| d.message.contains(NODE)),
        "the refusal names the task: {:?}",
        report.diagnostics
    );

    git(&f.root, &["checkout", "-qb", "sibling", &main]);
    let sibling = empty_commit(&f, &format!("sibling\n\nTask: {OTHER}"));
    git(&f.root, &["branch", "-f", "main", &sibling]);
    let report = f.send_json("orchestrator", opener_request("rr-landed", &main, &sibling));
    opener_refuses(&f, &report, Code::EntryRangeEmpty, &sibling);

    // The task's own commits still count once main holds them.
    git(&f.root, &["branch", "-f", "main", &f.head]);
    let report = f.send_json("orchestrator", opener_request("rr-own", &f.base, &f.head));
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(f.rounds().len(), 1);
    assert_eq!(f.delivered(), 1);
}

/// After a clock correction, a time-ordered walk can list a task-marked
/// commit the base already holds. Here the task's T is newer than the base B
/// (older-dated commits after it), and a sibling S forked from T lands
/// through a merge M on main: B..M holds only S and M, none of the task's,
/// and is refused by exact ancestry.
#[test]
fn opener_refuses_a_range_whose_only_task_commit_the_base_holds_after_a_clock_correction() {
    let f = Fixture::new();
    git(&f.root, &["checkout", "-qB", "main", &f.base]);
    let task = empty_commit(&f, &format!("task\n\nTask: {NODE}"));
    for _ in 0..8 {
        let out = git_command(&f.root, &["commit", "--allow-empty", "-qm", "corrected"])
            .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
            .output()
            .expect("dated commit");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let base = git(&f.root, &["rev-parse", "HEAD"]);
    git(&f.root, &["checkout", "-qb", "sibling", &task]);
    let sibling = empty_commit(&f, &format!("sibling\n\nTask: {OTHER}"));
    git(&f.root, &["checkout", "-q", "main"]);
    git(
        &f.root,
        &["merge", "-q", "--no-ff", "-m", "merge sibling", "sibling"],
    );
    let head = git(&f.root, &["rev-parse", "HEAD"]);
    // The premise: the time-ordered walk lists T, which B holds.
    let walked: Vec<String> = mdkg_api::git_env::range_messages(&f.root, &base, &head)
        .expect("walk")
        .into_iter()
        .map(|(commit, _)| commit)
        .collect();
    assert!(walked.contains(&sibling), "{walked:?}");
    assert!(walked.contains(&task), "the walk lists T: {walked:?}");
    let report = f.send_json("orchestrator", opener_request("rr-skewed", &base, &head));
    opener_refuses(&f, &report, Code::EntryRangeEmpty, &head);
}

/// The empty-range rule counts what range_wrong_task counts, non-merge
/// commits naming the task alone. A range holding only a worker's merge of
/// main, with a `Task:` line, and main's commits is refused; so is one of
/// only unlanded commits naming no task, as empty rather than wrong-task.
#[test]
fn opener_refuses_a_range_of_only_a_task_marked_merge_of_main_or_untrailered_commits() {
    let f = Fixture::new();
    git(&f.root, &["checkout", "-qb", "worker", &f.base]);
    git(&f.root, &["checkout", "-q", "main"]);
    empty_commit(&f, "main moves");
    git(&f.root, &["checkout", "-q", "worker"]);
    let message = format!("merge main\n\nTask: {NODE}");
    git(&f.root, &["merge", "-q", "--no-ff", "-m", &message, "main"]);
    let merge = git(&f.root, &["rev-parse", "HEAD"]);
    let report = f.send_json("orchestrator", opener_request("rr-merge", &f.base, &merge));
    opener_refuses(&f, &report, Code::EntryRangeEmpty, &merge);

    git(&f.root, &["checkout", "-qb", "untrailered", &merge]);
    let mixed = empty_commit(&f, &format!("mixed\n\nTask: {NODE}\nTask: {OTHER}"));
    let bare = empty_commit(&f, "no task");
    let report = f.send_json("orchestrator", opener_request("rr-bare", &merge, &bare));
    opener_refuses(&f, &report, Code::EntryRangeEmpty, &bare);
    let report = f.send_json("orchestrator", opener_request("rr-mixed", &f.base, &mixed));
    opener_refuses(&f, &report, Code::EntryRangeEmpty, &mixed);
}

#[test]
fn opener_exempts_a_merged_siblings_commits_only_after_they_land_on_main() {
    let f = Fixture::new();
    git(&f.root, &["checkout", "-qb", "sibling"]);
    let sibling = empty_commit(&f, &format!("sibling\n\nTask: {OTHER}"));
    git(&f.root, &["checkout", "-qb", "candidate", &f.head]);
    empty_commit(&f, &format!("candidate\n\nTask: {NODE}"));
    git(
        &f.root,
        &["merge", "-q", "--no-ff", "-m", "merge sibling", "sibling"],
    );
    let head = git(&f.root, &["rev-parse", "HEAD"]);
    let body = opener_request("rr-sibling", &f.head, &head);
    let report = f.send_json("orchestrator", body.clone());
    opener_refuses(&f, &report, Code::EntryRangeWrongTask, &sibling);

    git(&f.root, &["branch", "-f", "main", &sibling]);
    let report = f.send_json("orchestrator", body);
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(f.rounds().len(), 1);
    assert_eq!(f.delivered(), 1);
}

#[test]
fn opener_reads_a_symbolic_code_base_in_the_common_repository() {
    let f = Fixture::new();
    git(&f.root, &["checkout", "-qb", "sibling"]);
    let sibling = empty_commit(&f, &format!("sibling\n\nTask: {OTHER}"));
    let linked = Fixture {
        root: f.root.join("candidate"),
        base: f.base.clone(),
        head: f.head.clone(),
    };
    git(
        &f.root,
        &["worktree", "add", "-qb", "candidate", "candidate", &sibling],
    );
    let head = empty_commit(&linked, &format!("candidate\n\nTask: {NODE}"));
    let request = opener_request("rr-common", &f.head, &head);

    let main = "refs/heads/code-base";
    let target = "refs/worktree/landed";
    git(&f.root, &["config", "mdkg.mainRef", main]);
    git(&f.root, &["symbolic-ref", main, target]);
    git(&f.root, &["update-ref", target, &f.head]);
    git(&linked.root, &["update-ref", target, &f.head]);
    let before = linked.send_json("orchestrator", request.clone());
    opener_refuses(&linked, &before, Code::EntryRangeWrongTask, &sibling);

    // Only the common repository's tip advances. The sending checkout
    // still sees the old tip through the very same symbolic branch.
    git(&f.root, &["update-ref", target, &sibling, &f.head]);
    assert_eq!(git(&f.root, &["rev-parse", main]), sibling);
    assert_eq!(git(&linked.root, &["rev-parse", main]), f.head);
    let (sent, children) =
        measured(|| in_process_only(|| linked.send_json("orchestrator", request)));
    let sent = sent.expect("answered in process");
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(
        (children, linked.rounds().len(), linked.delivered()),
        (0, 1, 1)
    );
}

#[test]
fn opener_exempts_only_commits_landed_on_main_or_the_hosts_room_ref() {
    let f = Fixture::new();
    let room_ref = "refs/heads/release/room";
    git(&f.root, &["checkout", "-qb", "sibling"]);
    let landed = empty_commit(&f, &format!("first change\n\nTask: {OTHER}"));
    git(&f.root, &["update-ref", room_ref, &landed]);
    let sibling = empty_commit(&f, &format!("second change\n\nTask: {OTHER}"));
    git(&f.root, &["branch", "release/another-room", &sibling]);

    git(&f.root, &["checkout", "-q", "main"]);
    empty_commit(&f, &format!("landed on main\n\nTask: {OTHER}"));
    git(&f.root, &["checkout", "-qb", "candidate"]);
    empty_commit(&f, &format!("candidate\n\nTask: {NODE}"));
    git(
        &f.root,
        &["merge", "-q", "--no-ff", "-m", "merge sibling", "sibling"],
    );
    let head = git(&f.root, &["rev-parse", "HEAD"]);
    let request = opener_request("rr-room", &f.head, &head);
    let send = |reference: &str| {
        let mut inputs = CallInputs::default();
        inputs.review_landing_ref = Some(reference.to_owned());
        let call = f.call_via_with("orchestrator", None, Transport::Library, inputs);
        call.run(
            "msg.send",
            &Request {
                op: "msg.send",
                body: request.clone(),
            },
        )
    };

    // Another room already has the second change. This room has only the first.
    opener_refuses(&f, &send(room_ref), Code::EntryRangeWrongTask, &sibling);
    // The release clock moved backward after the sibling landed. Its tip
    // still reaches both changes through these older-dated commits.
    git(&f.root, &["checkout", "-q", "release/room"]);
    git(&f.root, &["merge", "--ff-only", &sibling]);
    for _ in 0..8 {
        let out = git_command(&f.root, &["commit", "--allow-empty", "-qm", "release"])
            .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
            .output()
            .expect("release commit");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    git(&f.root, &["checkout", "-q", "candidate"]);
    let mut spoofed = request.clone();
    spoofed["review_landing_ref"] = json!(room_ref);
    let spoofed = f.send_json("orchestrator", spoofed);
    assert_eq!(refusal(&spoofed), Code::UsageInvalidArguments.as_str());
    let revision = format!("{room_ref}^0");
    assert_eq!(
        refusal(&send(&revision)),
        Code::UsageInvalidArguments.as_str()
    );
    opener_refuses(
        &f,
        &f.send_json("orchestrator", request.clone()),
        Code::EntryRangeWrongTask,
        &sibling,
    );
    let (sent, children) = measured(|| in_process_only(|| send(room_ref)));
    let sent = sent.expect("answered in process");
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(children, 0);
    let rounds = f.rounds();
    assert_eq!((rounds.len(), f.delivered()), (1, 1));
    f.import_reply("rev", &["rr-room"], "Verdict: clean\n")
        .expect("review");
    let closed = f.round("V1");
    assert_eq!(closed["state"], "closed");
    assert_eq!(closed["range"], json!({"base": f.head, "sha": head}));
}

#[test]
fn opener_refuses_shallow_main_that_hides_a_foreign_merge_parent() {
    let f = Fixture::new();
    git(&f.root, &["checkout", "-qb", "sibling"]);
    empty_commit(&f, &format!("sibling\n\nTask: {OTHER}"));

    git(&f.root, &["checkout", "-qb", "candidate", &f.head]);
    empty_commit(&f, &format!("candidate\n\nTask: {NODE}"));
    git(
        &f.root,
        &["merge", "-q", "--no-ff", "-m", "merge sibling", "sibling"],
    );
    let head = git(&f.root, &["rev-parse", "HEAD"]);

    git(&f.root, &["checkout", "-q", "main"]);
    git(&f.root, &["merge", "-q", "--ff-only", "sibling"]);
    let main = empty_commit(&f, "main advances");
    // Keep the sibling object available through the candidate's merge,
    // but make main's visible history end before it.
    std::fs::write(f.root.join(".git/shallow"), format!("{main}\n")).expect("shallow main");

    let report = f.send_json("orchestrator", opener_request("rr-shallow", &f.head, &head));
    opener_refuses(&f, &report, Code::HistoryUnreadable, &head);
}

#[test]
fn opener_refuses_when_a_commit_in_main_history_is_missing() {
    let f = Fixture::new();
    git(&f.root, &["checkout", "-qb", "candidate"]);
    let head = empty_commit(&f, &format!("candidate\n\nTask: {NODE}"));
    git(&f.root, &["checkout", "-q", "main"]);
    let missing = empty_commit(&f, "main first change");
    empty_commit(&f, "main second change");
    std::fs::remove_file(
        f.root
            .join(".git/objects")
            .join(&missing[..2])
            .join(&missing[2..]),
    )
    .expect("remove required commit object");

    let report = f.send_json("orchestrator", opener_request("rr-missing", &f.head, &head));
    opener_refuses(&f, &report, Code::HistoryUnreadable, &missing);
}

#[test]
fn opener_ignores_the_merge_commits_task_lines() {
    let f = Fixture::new();
    git(&f.root, &["checkout", "-qb", "side"]);
    empty_commit(&f, &format!("side\n\nTask: {NODE}"));
    git(&f.root, &["checkout", "-qb", "candidate", &f.head]);
    empty_commit(&f, &format!("candidate\n\nTask: {NODE}"));
    git(
        &f.root,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            &format!("merge side\n\nTask: {OTHER}"),
            "side",
        ],
    );
    let head = git(&f.root, &["rev-parse", "HEAD"]);
    let report = f.send_json("orchestrator", opener_request("rr-merge", &f.head, &head));
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(f.rounds().len(), 1);
    assert_eq!(f.delivered(), 1);
}

/// K5 through the in-process send: a node's third review request is
/// refused whole with `entry.round_cap`, nothing sent and no round
/// opened, as through the CLI.
#[test]
fn a_third_review_request_in_process_is_refused_by_the_round_cap() {
    let f = Fixture::new();
    for id in ["rr-1", "rr-2"] {
        let sent = f.send("orchestrator", None, &f.review_request(id));
        assert_eq!(sent.failure, None, "{id}: {:?}", sent.diagnostics);
        assert!(sent.data.expect("data").round.is_some(), "{id}");
    }
    let refused = f.send("orchestrator", None, &f.review_request("rr-3"));
    assert_eq!(refusal(&refused), "entry.round_cap");
    assert!(refused.data.is_none());
    assert_eq!(f.rounds().len(), 2, "no third round");
    assert_eq!(f.delivered(), 2, "the refused request isn't sent");
}

/// The send's refusals keep their codes in process: an unknown node, a
/// body over the cap, a review request on two nodes or with no range, a
/// range on mail that isn't a review request, mail with nowhere to go, and
/// an actor spelled like a human who isn't a person; none sends anything.
#[test]
fn an_in_process_send_s_refusals_keep_their_codes() {
    let f = Fixture::new();
    let note = |text: String| SendRequest {
        to: Some(vec!["rev".into()]),
        kind: "note".into(),
        text: vec![text],
        ..SendRequest::default()
    };
    let unknown = SendRequest {
        node: vec!["task-0191878e-0000-7000-8000-000000000000".into()],
        ..note("about a node".into())
    };
    let too_large = note("x".repeat(70 * 1024));
    let two_nodes = SendRequest {
        node: vec![NODE.into(), OTHER.into()],
        ..f.review_request("rr-9")
    };
    let unranged = SendRequest {
        range: None,
        ..f.review_request("rr-8")
    };
    let ranged_note = SendRequest {
        node: vec![NODE.into()],
        range: Some(f.range()),
        ..note("a note".into())
    };
    let nowhere = SendRequest {
        to: None,
        ..note("nowhere".into())
    };
    for (req, code) in [
        (unknown, "node.not_found"),
        (too_large, "msg.too_large"),
        (two_nodes, "msg.review_multi_node"),
        (unranged, "msg.review_unranged"),
        (ranged_note, "usage.invalid_arguments"),
        (nowhere, "usage.invalid_arguments"),
    ] {
        let refused = f.send("orchestrator", None, &req);
        assert_eq!(refusal(&refused), code, "{req:?}");
    }
    // A human spelling that isn't a person's acts as no one.
    let refused = f.send("HUMAN:ana", None, &note("hi".into()));
    assert_eq!(refusal(&refused), "msg.human_actor");
    assert_eq!(f.delivered(), 0, "nothing was sent");
    assert!(f.rounds().is_empty());
}

/// serve's `Idempotency-Key` is the message's id, and an `id` that
/// differs from it is refused.
#[test]
fn an_idempotency_key_is_the_message_s_id() {
    let f = Fixture::new();
    let note = SendRequest {
        to: Some(vec!["rev".into()]),
        kind: "note".into(),
        text: vec!["hi".into()],
        ..SendRequest::default()
    };
    let sent = f.send("orchestrator", Some("m-1"), &note);
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(sent.data.expect("data").message.message_id, "m-1");
    let again = f.send("orchestrator", Some("m-1"), &note);
    assert!(again.data.expect("data").duplicate);
    let differ = SendRequest {
        id: Some("m-2".into()),
        ..note
    };
    let refused = f.send("orchestrator", Some("m-1"), &differ);
    assert_eq!(refusal(&refused), "usage.invalid_arguments");
    assert_eq!(f.delivered(), 1);
}

/// An explicit JSON `data: null` is a data part, as MCP and serve carried it,
/// whether beside text or alone; the typed request's `null` value is the same
/// part.
#[test]
fn an_explicit_null_data_value_is_a_data_part() {
    let f = Fixture::new();
    let null_part = json!({"kind": "data", "data": null, "mediaType": "application/json"});
    for transport in [Transport::Mcp, Transport::Http] {
        let id = format!("n-{transport:?}").to_ascii_lowercase();
        let sent = f.send_over(
            transport,
            json!({"to": "rev", "kind": "note", "id": id, "text": "hi", "data": null}),
        );
        assert_eq!(sent.failure, None, "{transport:?}: {:?}", sent.diagnostics);
        assert_eq!(
            f.parts_of(&id),
            json!([{"kind": "text", "text": "hi"}, null_part]),
            "{transport:?}"
        );
        // Alone, it's still a body.
        let alone = format!("{id}-alone");
        let sent = f.send_over(
            transport,
            json!({"to": "rev", "kind": "note", "id": alone, "data": null}),
        );
        assert_eq!(sent.failure, None, "{transport:?}: {:?}", sent.diagnostics);
        assert_eq!(f.parts_of(&alone), json!([null_part]));
    }
    let typed = SendRequest {
        to: Some(vec!["rev".into()]),
        kind: "note".into(),
        id: Some("n-typed".into()),
        data: vec![Value::Null],
        ..SendRequest::default()
    };
    let sent = f.send("orchestrator", None, &typed);
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(f.parts_of("n-typed"), json!([null_part]));
}

/// Decision mail is refused by the handler itself over MCP, HTTP and a reach
/// transport, in any spelling, before the decision grant is looked at.
#[test]
fn decision_mail_is_refused_over_mcp_and_http_by_the_handler() {
    let f = Fixture::new();
    for (transport, says) in [
        (Transport::Mcp, "a channel post doesn't send a `decision`"),
        (Transport::Http, "a decision isn't sent over HTTP"),
        (
            Transport::Remote,
            "a decision isn't sent over HTTP or a reach transport",
        ),
    ] {
        for kind in ["decision", " Decision ", "DECISION"] {
            let refused = f.send_over(
                transport,
                json!({"to": "rev", "kind": kind, "text": "approve", "action": "commit", "ref": NODE}),
            );
            assert_eq!(
                refusal(&refused),
                "usage.invalid_arguments",
                "{transport:?} {kind:?}"
            );
            assert!(
                refused.diagnostics[0].message.starts_with(says),
                "{transport:?}: {:?}",
                refused.diagnostics
            );
        }
    }
    assert_eq!(f.delivered(), 0);
}

/// Over MCP a post to a channel the actor isn't in gets the not-member
/// refusal first, before any check of the body (`msg.no_parts` here),
/// `room.not_member` under the older `room` name.
#[test]
fn over_mcp_a_non_member_s_post_is_refused_before_its_body_is_checked() {
    let f = Fixture::new();
    for (body, code) in [
        (
            json!({"channel": "review", "kind": "note"}),
            "channel.not_member",
        ),
        (json!({"room": "review", "kind": "note"}), "room.not_member"),
        (
            json!({"channel": "Not A Name", "kind": "note"}),
            "channel.not_member",
        ),
    ] {
        let refused = f.send_over(Transport::Mcp, body.clone());
        assert_eq!(refusal(&refused), code, "{body}");
    }
}

/// `to` given empty beside a channel is refused, as the CLI's binding of it
/// was; `to: null` is `to` left out.
#[test]
fn an_empty_to_beside_a_channel_is_refused() {
    let f = Fixture::new();
    let refused = f.send_over(
        Transport::Http,
        json!({"channel": "review", "to": [], "kind": "note", "text": "hi"}),
    );
    assert_eq!(refusal(&refused), "usage.invalid_arguments");
    assert!(
        refused.diagnostics[0]
            .message
            .contains("`channel` and `to`"),
        "{:?}",
        refused.diagnostics
    );
}

/// The CLI's `--text-file` and `--data-file` are read where the send's checks
/// reach them, after the destination's: a bad channel with a missing file is
/// `msg.bad_id`, not a read error. A file that's there becomes its part.
#[test]
fn files_are_read_after_the_destination_is_checked() {
    let f = Fixture::new();
    let missing = f.root.join("no-such-file.txt");
    let bad_channel = SendRequest {
        channel: Some("Not A Name".into()),
        kind: "note".into(),
        text_files: vec![missing.clone()],
        ..SendRequest::default()
    };
    let refused = f.send("orchestrator", None, &bad_channel);
    assert_eq!(refusal(&refused), "msg.bad_id");
    let unread = SendRequest {
        to: Some(vec!["rev".into()]),
        kind: "note".into(),
        text_files: vec![missing],
        ..SendRequest::default()
    };
    assert_eq!(
        refusal(&f.send("orchestrator", None, &unread)),
        "io.read_failed"
    );
    std::fs::write(f.root.join("body.txt"), "from a file").expect("file");
    std::fs::write(f.root.join("data.json"), "{\"a\": 1}").expect("file");
    let read = SendRequest {
        to: Some(vec!["rev".into()]),
        kind: "note".into(),
        id: Some("files-1".into()),
        text: vec!["first".into()],
        text_files: vec![f.root.join("body.txt")],
        data_files: vec![f.root.join("data.json")],
        url: vec!["https://example.invalid".into()],
        ..SendRequest::default()
    };
    let sent = f.send("orchestrator", None, &read);
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(
        f.parts_of("files-1"),
        json!([
            {"kind": "text", "text": "first"},
            {"kind": "text", "text": "from a file"},
            {"kind": "data", "data": {"a": 1}, "mediaType": "application/json"},
            {"kind": "url", "url": "https://example.invalid"},
        ])
    );
}

// ---- Withdrawal: a routing request's round withdrawn as its named
// reviewer's round opens, in the send.

impl Fixture {
    /// [`Fixture::new`] with a registered graph checkout (on `mdkg-graph`,
    /// at the fixture's first commit), which agent classes are read from
    /// in checkout mode: a withdrawal judges who may withdraw from them.
    fn on_graph_ref() -> Self {
        let f = Self::new();
        std::fs::write(f.root.join(".git/info/exclude"), ".worktrees/\n").expect("exclude");
        git(
            &f.root,
            &[
                "worktree",
                "add",
                "-q",
                ".worktrees/graph",
                "-b",
                "mdkg-graph",
                &f.base,
            ],
        );
        git(
            &f.root,
            &["config", &format!("mdkg.graph.{GRAPH}.worktree"), "graph"],
        );
        f
    }

    /// A ranged review request on NODE over the fixture's range, from the
    /// call's actor to `to`, with id `id`.
    fn request_to(&self, to: &str, id: &str) -> SendRequest {
        SendRequest {
            to: Some(vec![to.into()]),
            ..self.review_request(id)
        }
    }

    /// The replacement of round `round` (opened by `source`) by a request
    /// `id` to `to`.
    fn replacement(&self, round: &str, source: &str, to: &str, id: &str) -> SendRequest {
        SendRequest {
            withdraw_round: Some(round.into()),
            source_request: Some(source.into()),
            withdraw_reason: Some("routed to its reviewer".into()),
            ..self.request_to(to, id)
        }
    }

    /// The round on NODE with id `id`, as `entry.list` reads it.
    fn round(&self, id: &str) -> Value {
        self.rounds()
            .into_iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("no {id}"))
    }

    /// How many messages `mailbox` has been sent.
    fn delivered_to(&self, mailbox: &str) -> usize {
        let op = mdkg_api::find("msg.inbox").expect("inbox's row");
        let read = self.call(mailbox, None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"no_mark": true, "all": true}),
            },
        );
        assert_eq!(read.failure, None, "{:?}", read.diagnostics);
        read.data.expect("data")["messages"]
            .as_array()
            .map_or(0, Vec::len)
    }

    /// `actor` claims NODE, as its worker.
    fn claim_node(&self, actor: &str) {
        let op = mdkg_api::find("lease.claim").expect("claim's row");
        let claimed = self.call(actor, None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"target": NODE}),
            },
        );
        assert_eq!(claimed.failure, None, "{:?}", claimed.diagnostics);
    }

    /// `reviewer`'s reply to `requests`, imported by the launcher, and its
    /// provenance attested as the installed runner's callback does.
    fn import_reply(
        &self,
        reviewer: &str,
        requests: &[&str],
        text: &str,
    ) -> Result<String, mdkg_coord_sqlite::entries::EntryError> {
        let reply_to: Vec<String> = requests.iter().map(|r| r.to_string()).collect();
        // Imported through the registry's handler, as the launcher does.
        let file = self
            .root
            .join(format!("reply-{}.txt", mdkg_format::Uuid7::now()));
        std::fs::write(&file, text).expect("reply file");
        let op = mdkg_api::find("msg.import").expect("import's row");
        let imported = self.call("launcher", None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({
                    "to": "wkr", "kind": "findings", "from": reviewer,
                    "reply_to": reply_to, "file": file.to_string_lossy(),
                }),
            },
        );
        assert_eq!(imported.failure, None, "{:?}", imported.diagnostics);
        let message_id = imported.data.expect("data")["message"]["messageId"]
            .as_str()
            .expect("id")
            .to_owned();
        let mut store =
            mdkg_coord_sqlite::Store::open_for_repo(&self.root, 2 * 60 * 60 * 1000).expect("store");
        let (_, digest, _) =
            mdkg_coord_sqlite::mail::body_digest(&mdkg_api::mail::imported_parts(text))
                .expect("digest");
        let env = mdkg_api::git_env::GitEnv::new(&self.root).expect("git env");
        store
            .entry_attest_review_import(
                &mdkg_coord_sqlite::entries::ReviewImportEvidence {
                    reviewer,
                    launcher: "launcher",
                    turn: "reviewer-turn",
                    message: &message_id,
                    digest: &digest,
                    requests: &reply_to,
                    now_ms: 20,
                },
                &env,
            )
            .map(|()| message_id)
    }
}

/// The routing mailbox's replacement, sent in process through the typed
/// handler (as a linked host calls it), withdraws the worker's round and
/// opens the named reviewer's in the send: the receipt names both rounds and
/// both requests, the source is closed `withdrawn` for the successor, which
/// names it, and only the reviewer gets the new request. The exact repeat is
/// a duplicate returning the same linked receipt with nothing new; another
/// source under that id is `msg.id_reused`.
#[test]
fn a_routing_round_is_replaced_in_process_and_a_repeat_returns_its_receipt() {
    let f = Fixture::on_graph_ref();
    let sent = f.send("wkr", None, &f.request_to("host", "rr-1"));
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(f.round("V1")["routing"], "host");
    let replacement = f.replacement("V1", "rr-1", "rev2", "rr-2");
    let done = f.send("host", None, &replacement);
    assert_eq!(done.failure, None, "{:?}", done.diagnostics);
    let data = serde_json::to_value(done.data.expect("data")).expect("json");
    assert_eq!(data["message"]["messageId"], "rr-2", "{data:#}");
    assert_eq!(data["round"]["entry"], format!("{NODE}#V2"), "{data:#}");
    assert_eq!(
        data["round"]["withdrew"],
        json!({"entry": format!("{NODE}#V1"), "request": "rr-1"}),
        "{data:#}"
    );
    let source = f.round("V1");
    assert_eq!(source["state"], "closed");
    assert_eq!(source["withdrawn"]["successor"], "rr-2");
    assert_eq!(source["withdrawn"]["successor_round"], "V2");
    assert_eq!(source["withdrawn"]["by"], "host");
    assert_eq!(source["reviewers"], json!(["host"]));
    assert_eq!(source["request"], "rr-1");
    let next = f.round("V2");
    assert_eq!(next["state"], "requested");
    assert_eq!(next["predecessor"], format!("{NODE}#V1"));
    assert_eq!(next["reviewers"], json!(["rev2"]));
    assert_eq!(next["range"], source["range"]);
    assert_eq!(f.delivered_to("rev2"), 1);

    let again = f.send("host", None, &replacement);
    assert_eq!(again.failure, None, "{:?}", again.diagnostics);
    let again = serde_json::to_value(again.data.expect("data")).expect("json");
    assert_eq!(again["duplicate"], true, "{again:#}");
    assert_eq!(again["round"], data["round"], "the same linked receipt");
    assert_eq!(f.rounds().len(), 2);
    assert_eq!(f.delivered_to("rev2"), 1);
    let other = f.send("host", None, &f.replacement("V1", "rr-x", "rev2", "rr-2"));
    assert_eq!(refusal(&other), "msg.id_reused");
    // Another reason under the same id is another request.
    let reason = SendRequest {
        withdraw_reason: Some("another reason".into()),
        ..replacement.clone()
    };
    assert_eq!(refusal(&f.send("host", None, &reason)), "msg.id_reused");
    let late = f.send("host", None, &f.replacement("V1", "rr-1", "rev2", "rr-3"));
    assert_eq!(refusal(&late), "entry.round_withdrawn");
    assert_eq!(f.rounds().len(), 2);
}

/// The same operation through the registry's JSON handler over MCP, with the
/// request a tool call gives.
#[test]
fn a_routing_round_is_replaced_through_the_json_handler_over_mcp() {
    let f = Fixture::on_graph_ref();
    let sent = f.send("wkr", None, &f.request_to("host", "rr-1"));
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    let op = mdkg_api::find("msg.send").expect("send's row");
    let done = f.call_via("host", None, Transport::Mcp).run(
        op.name,
        &Request {
            op: op.name,
            body: json!({
                "to": "rev2", "kind": "review_request", "id": "rr-2",
                "text": "Review the fix", "node": NODE, "range": f.range(),
                "withdraw_round": "V1", "source_request": "rr-1",
                "withdraw_reason": "routed",
            }),
        },
    );
    assert_eq!(done.failure, None, "{:?}", done.diagnostics);
    let data = done.data.expect("data");
    assert_eq!(data["round"]["entry"], format!("{NODE}#V2"), "{data:#}");
    assert_eq!(data["round"]["withdrew"]["entry"], format!("{NODE}#V1"));
    assert_eq!(f.round("V1")["withdrawn"]["successor"], "rr-2");
    // Over MCP a post names a node and range only to withdraw and replace; an
    // ordinary ranged request, or mail bound to a node, is refused there
    // whole, as before.
    for body in [
        json!({"to": "rev", "kind": "review_request", "id": "rr-3", "text": "Review",
               "node": NODE, "range": f.range()}),
        json!({"to": "rev", "kind": "note", "id": "n-1", "text": "About it", "node": NODE}),
    ] {
        let refused = f.call_via("wkr", None, Transport::Mcp).run(
            op.name,
            &Request {
                op: op.name,
                body: body.clone(),
            },
        );
        assert_eq!(refusal(&refused), "usage.invalid_arguments", "{body}");
    }
    assert_eq!(f.rounds().len(), 2, "no round opened over MCP");
    assert_eq!(f.delivered_to("rev"), 0, "nothing sent");
}

/// The worker withdrawing its own request, another agent, and a request no
/// routing mailbox received alone are refused whole: nothing sent and no
/// round opened. The node's coordinator, though, withdraws its worker's
/// routing round. Malformed requests are usage refusals.
#[test]
fn only_the_routing_mailbox_or_the_coordinator_withdraws_and_a_refusal_sends_nothing() {
    let f = Fixture::on_graph_ref();
    f.claim_node("wkr");
    let sent = f.send("wkr", None, &f.request_to("host", "rr-1"));
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    for actor in ["wkr", "rev"] {
        let refused = f.send(actor, None, &f.replacement("V1", "rr-1", "rev2", "rr-2"));
        assert_eq!(refusal(&refused), "entry.not_allowed", "{actor}");
        assert_eq!(f.rounds().len(), 1, "{actor}");
        assert_eq!(f.delivered_to("rev2"), 0, "{actor}: nothing sent");
    }
    // The successor must be a named local reviewer: a committed worker, a
    // role mailbox or an undefined name can't complete it (another graph's
    // address: the kernel's test).
    for to in ["wkr2", "role:reviewer", "ghost"] {
        let refused = f.send("host", None, &f.replacement("V1", "rr-1", to, "rr-2"));
        assert_eq!(refusal(&refused), "entry.not_withdrawable", "{to}");
        assert_eq!(f.rounds().len(), 1, "{to}");
    }
    // Malformed: no id, no range, a bad round, a source alone.
    let no_id = SendRequest {
        id: None,
        ..f.replacement("V1", "rr-1", "rev2", "rr-2")
    };
    assert_eq!(
        refusal(&f.send("host", None, &no_id)),
        "usage.invalid_arguments"
    );
    let bad_round = f.replacement("F1", "rr-1", "rev2", "rr-2");
    assert_eq!(
        refusal(&f.send("host", None, &bad_round)),
        "usage.invalid_arguments"
    );
    let alone = SendRequest {
        withdraw_round: None,
        ..f.replacement("V1", "rr-1", "rev2", "rr-2")
    };
    assert_eq!(
        refusal(&f.send("host", None, &alone)),
        "usage.invalid_arguments"
    );
    let unranged = SendRequest {
        node: Vec::new(),
        range: None,
        ..f.replacement("V1", "rr-1", "rev2", "rr-2")
    };
    assert_eq!(
        refusal(&f.send("host", None, &unranged)),
        "usage.invalid_arguments"
    );
    assert_eq!(f.delivered_to("rev2"), 0);
    // The coordinator: its worker's lease names it.
    let done = f.send(
        "orchestrator",
        None,
        &f.replacement("V1", "rr-1", "rev2", "rr-2"),
    );
    assert_eq!(done.failure, None, "{:?}", done.diagnostics);
    assert_eq!(f.round("V1")["withdrawn"]["by"], "orchestrator");
    assert_eq!(f.delivered_to("rev2"), 1);
    // A named reviewer's round is no routing round: its replacement is
    // refused.
    let named = f.send("host", None, &f.replacement("V2", "rr-2", "rev", "rr-3"));
    assert_eq!(refusal(&named), "entry.not_withdrawable");
}

/// Review evidence that wins the race refuses the withdrawal, and the
/// replacement send is rolled back; a withdrawal that wins refuses the late
/// reply before the importer stores its provenance.
#[test]
fn an_imported_reply_and_a_withdrawal_race_and_one_wins_whole() {
    // The reply wins.
    let f = Fixture::on_graph_ref();
    let sent = f.send("wkr", None, &f.request_to("host", "rr-1"));
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    f.import_reply("host", &["rr-1"], "I read it.\n")
        .expect("imported");
    assert!(f.round("V1")["review_imports"].is_object());
    let refused = f.send("host", None, &f.replacement("V1", "rr-1", "rev2", "rr-2"));
    assert_eq!(refusal(&refused), "entry.not_withdrawable");
    assert_eq!(f.rounds().len(), 1, "no successor");
    assert_eq!(f.delivered_to("rev2"), 0, "the replacement wasn't sent");
    // The withdrawal wins.
    let f = Fixture::on_graph_ref();
    let sent = f.send("wkr", None, &f.request_to("host", "rr-1"));
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    let done = f.send("host", None, &f.replacement("V1", "rr-1", "rev2", "rr-2"));
    assert_eq!(done.failure, None, "{:?}", done.diagnostics);
    let late = f
        .import_reply("host", &["rr-1"], "Verdict: clean\n")
        .expect_err("a late reply");
    assert_eq!(late.code(), Some("entry.round_withdrawn"));
    let source = f.round("V1");
    assert!(source.get("review_imports").is_none(), "{source:#}");
    assert_eq!(source["completed"], json!([]));
    assert_eq!(f.round("V2")["state"], "requested");
}

/// A findings reply to a withdrawn round is refused before the importer
/// stores anything, so it opens no finding; the same reply to the successor,
/// from its named reviewer, records its findings as that reviewer and
/// completes the successor `findings`.
#[test]
fn a_late_findings_reply_to_a_withdrawn_round_records_no_finding() {
    let f = Fixture::on_graph_ref();
    let sent = f.send("wkr", None, &f.request_to("host", "rr-1"));
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    let done = f.send("host", None, &f.replacement("V1", "rr-1", "rev2", "rr-2"));
    assert_eq!(done.failure, None, "{:?}", done.diagnostics);
    let reply = "Verdict: major\n\nF1 (major): retry never stops.\n";
    let late = f
        .import_reply("host", &["rr-1"], reply)
        .expect_err("a late reply");
    assert_eq!(late.code(), Some("entry.round_withdrawn"));
    assert!(f.entries("finding").is_empty());
    assert!(f.round("V1").get("review_imports").is_none());

    f.import_reply("rev2", &["rr-2"], reply)
        .expect("the successor's reply");
    let successor = f.round("V2");
    assert_eq!(successor["state"], "closed", "{successor:#}");
    assert_eq!(successor["completed"][0]["verdict"], "findings");
    assert_eq!(successor["completed"][0]["reviewer"], "rev2");
    let findings = f.entries("finding");
    assert_eq!(findings.len(), 1, "{findings:#?}");
    assert_eq!(findings[0]["recorded"]["via"], "import", "{findings:#?}");
    assert_eq!(findings[0]["recorded"]["round"], "V2", "{findings:#?}");
}

/// R4, rehearsal 4 in process: one real round and the worker's
/// placeholder fill the cap; the replacement opens, and a third real round
/// is refused with `entry.round_cap`.
#[test]
fn a_placeholder_is_replaced_within_the_cap_and_a_third_real_round_is_refused() {
    let f = Fixture::on_graph_ref();
    assert_eq!(
        f.send("wkr", None, &f.request_to("rev", "rr-1")).failure,
        None
    );
    assert_eq!(
        f.send("wkr", None, &f.request_to("host", "rr-2")).failure,
        None
    );
    let plain = f.send("host", None, &f.request_to("rev2", "rr-x"));
    assert_eq!(refusal(&plain), "entry.round_cap");
    let done = f.send("host", None, &f.replacement("V2", "rr-2", "rev2", "rr-3"));
    assert_eq!(done.failure, None, "{:?}", done.diagnostics);
    let third = f.send("wkr", None, &f.request_to("rev", "rr-4"));
    assert_eq!(refusal(&third), "entry.round_cap");
    assert_eq!(f.rounds().len(), 3);
}

/// R6's repair through `entry.update`: a coordinator withdraws a round a
/// schema 6 build opened (no routing mark) for the later round already
/// open over its range, naming each; the recipient's designation is read
/// from the committed config now.
#[test]
fn a_coordinator_repairs_a_pre_upgrade_placeholder_through_entry_update() {
    let f = Fixture::on_graph_ref();
    f.claim_node("wkr");
    assert_eq!(
        f.send("wkr", None, &f.request_to("host", "rr-1")).failure,
        None
    );
    let db = mdkg_coord_sqlite::git::store_path(&f.root).expect("store path");
    rusqlite::Connection::open(&db)
        .expect("db")
        .execute(
            "UPDATE entries SET data = json_remove(data, '$.routing') WHERE entry_id = 'V1'",
            [],
        )
        .expect("as a 6 build left it");
    assert_eq!(
        f.send("orchestrator", None, &f.request_to("rev", "rr-2"))
            .failure,
        None
    );
    let op = mdkg_api::find("entry.update").expect("update's row");
    let repair = |actor: &str| {
        f.call(actor, None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"node": NODE, "op": {
                    "op": "review.withdraw", "round": "V1", "request": "rr-1",
                    "recipient": "host", "range": f.range(), "successor": "V2",
                    "text": "pre-upgrade placeholder"}}),
            },
        )
    };
    let refused = repair("host");
    let data = refused.data.clone().unwrap_or_default();
    assert!(
        refused.failure.is_some() || data["results"][0]["ok"] == false,
        "{data:#} {:?}",
        refused.diagnostics
    );
    assert!(f.round("V1").get("withdrawn").is_none());
    let done = repair("orchestrator");
    assert_eq!(done.failure, None, "{:?}", done.diagnostics);
    let source = f.round("V1");
    assert_eq!(source["withdrawn"]["successor_round"], "V2", "{source:#}");
    assert_eq!(source["withdrawn"]["repair"], true);
    assert_eq!(f.round("V2")["predecessor"], format!("{NODE}#V1"));
    // Review 2 opens now.
    assert_eq!(
        f.send("wkr", None, &f.request_to("rev", "rr-3")).failure,
        None
    );
}

impl Fixture {
    /// A commit on main touching `path`, as a fix after a review: its SHA.
    fn fix(&self, path: &str) -> String {
        let file = self.root.join(path);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect(path);
        std::fs::write(file, format!("{path}\n")).expect(path);
        git(&self.root, &["add", path]);
        git(
            &self.root,
            &["commit", "-qm", &format!("{path}\n\nTask: {NODE}")],
        );
        git(&self.root, &["rev-parse", "HEAD"])
    }

    /// Closes every open review round on NODE, as a clean completion does.
    fn close_rounds(&self) {
        let db = mdkg_coord_sqlite::git::store_path(&self.root).expect("store path");
        rusqlite::Connection::open(&db)
            .expect("db")
            .execute(
                "UPDATE entries SET state = 'closed' WHERE kind = 'review'",
                [],
            )
            .expect("close");
    }

    /// A review request `id` on NODE over `base..head`, marked verify.
    fn verify_request(&self, id: &str, base: &str, head: &str) -> SendRequest {
        SendRequest {
            range: Some(format!("{base}..{head}")),
            verify: true,
            ..self.review_request(id)
        }
    }

    /// `review.rounds` on NODE, through its registry row.
    fn round_count(&self) -> Value {
        let op = mdkg_api::find("review.rounds").expect("the rounds row");
        let read = self.call("rev", None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"node": NODE}),
            },
        );
        assert_eq!(read.failure, None, "{:?}", read.diagnostics);
        read.data.expect("data")
    }
}

/// Which condition an `entry.verify_refused` refusal names, by its
/// message's fixed words.
fn verify_why<T>(report: &Report<T>) -> &'static str {
    assert_eq!(refusal(report), "entry.verify_refused");
    let message = report
        .diagnostics
        .iter()
        .find(|d| d.code.as_str() == "entry.verify_refused")
        .map(|d| d.message.clone())
        .unwrap_or_default();
    [
        ("no closed code round", "no_closed_round"),
        ("latest round isn't closed", "latest_round_open"),
        (
            "doesn't start at a closed round's base",
            "base_not_a_round_base",
        ),
        (
            "doesn't descend from the newest closed round's head",
            "head_not_after_newest",
        ),
        ("graph (design) range", "graph_range"),
    ]
    .into_iter()
    .find(|(words, _)| message.contains(words))
    .map_or_else(|| panic!("{message}"), |(_, why)| why)
}

/// The round cap's verify rule in process, against real git: after two closed
/// code rounds, a verify request over the fixes after the last one opens a
/// third and a fourth round with no override, each marked with the head it
/// judges after; a third code request is still refused, and `review.rounds`
/// gives the same count the cap refused by.
#[test]
fn verify_requests_open_past_the_cap_in_process_and_code_requests_dont() {
    let f = Fixture::new();
    for id in ["rr-1", "rr-2"] {
        let sent = f.send("orchestrator", None, &f.review_request(id));
        assert_eq!(sent.failure, None, "{id}: {:?}", sent.diagnostics);
    }
    f.close_rounds();
    let fix1 = f.fix("src/one.rs");
    let sent = f.send(
        "orchestrator",
        None,
        &f.verify_request("rr-3", &f.base, &fix1),
    );
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(
        f.round("V3")["verify"],
        json!({"after": f.head, "round": "V2"})
    );
    f.close_rounds();
    let fix2 = f.fix("src/two.rs");
    let sent = f.send(
        "orchestrator",
        None,
        &f.verify_request("rr-4", &f.base, &fix2),
    );
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(
        f.round("V4")["verify"],
        json!({"after": fix1, "round": "V3"})
    );
    assert!(
        f.round("V1").get("verify").is_none(),
        "a code round has no mark"
    );
    let code = SendRequest {
        range: Some(format!("{}..{fix2}", f.base)),
        ..f.review_request("rr-5")
    };
    assert_eq!(
        refusal(&f.send("orchestrator", None, &code)),
        "entry.round_cap"
    );
    assert_eq!(
        f.round_count(),
        json!({"node": NODE, "rounds": 2, "verify": 2, "overrides": 0, "cap": 2,
               "allowed": 2, "opens": false})
    );
    assert_eq!(f.delivered(), 4, "the refused request isn't sent");
}

/// The verify rule in process: each condition a verify request misses refuses
/// it whole with `entry.verify_refused` naming it, nothing sent and no round
/// opened: no closed round, a latest round still open, a base no closed round
/// started at, a head that doesn't descend past the newest closed round's,
/// and a graph range. `--verify` goes only on a ranged review request.
#[test]
fn a_verify_request_in_process_is_refused_for_each_condition_it_misses() {
    let f = Fixture::on_graph_ref();
    let fix1 = f.fix("src/one.rs");
    let refused = |req: &SendRequest| verify_why(&f.send("orchestrator", None, req));
    assert_eq!(
        refused(&f.verify_request("v1", &f.base, &f.head)),
        "no_closed_round"
    );
    assert_eq!(
        f.send("orchestrator", None, &f.review_request("rr-1"))
            .failure,
        None
    );
    f.close_rounds();
    assert_eq!(
        f.send("orchestrator", None, &f.review_request("rr-2"))
            .failure,
        None
    );
    assert_eq!(
        refused(&f.verify_request("v2", &f.base, &fix1)),
        "latest_round_open"
    );
    f.close_rounds();
    assert_eq!(
        refused(&f.verify_request("v3", &f.head, &fix1)),
        "base_not_a_round_base"
    );
    assert_eq!(
        refused(&f.verify_request("v4", &f.base, &f.head)),
        "head_not_after_newest"
    );
    git(&f.root, &["checkout", "-q", "-b", "side", &f.base]);
    let side = f.fix("src/side.rs");
    git(&f.root, &["checkout", "-q", "main"]);
    assert_eq!(
        refused(&f.verify_request("v5", &f.base, &side)),
        "head_not_after_newest"
    );
    // A design node's text on the graph ref: no cap counts its rounds.
    let graph = f.root.join(".worktrees/graph");
    std::fs::write(graph.join("design.md"), "design\n").expect("design");
    git(&graph, &["add", "design.md"]);
    git(&graph, &["commit", "-qm", "design"]);
    let design = git(&graph, &["rev-parse", "HEAD"]);
    assert_eq!(
        refused(&f.verify_request("v6", &f.base, &design)),
        "graph_range"
    );
    assert_eq!(f.rounds().len(), 2, "a refused verify opens no round");
    assert_eq!(f.delivered(), 2, "and sends nothing");
    // `verify` without a range is a usage error, never a round.
    let unranged = SendRequest {
        verify: true,
        kind: "note".into(),
        node: Vec::new(),
        range: None,
        ..f.review_request("v7")
    };
    assert_eq!(
        refusal(&f.send("orchestrator", None, &unranged)),
        "usage.invalid_arguments"
    );
    let sent = f.send(
        "orchestrator",
        None,
        &f.verify_request("v8", &f.base, &fix1),
    );
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert_eq!(f.round("V3")["verify"]["after"], json!(f.head));
}

/// `coordination.reviews.round_cap` in the committed config sets the code
/// rounds a node takes, read as the round opens and by `review.rounds`.
#[test]
fn the_committed_round_cap_sets_the_code_rounds_a_node_takes() {
    let f = Fixture::new();
    let config = f.root.join(".mdkg/config.json");
    let mut value: Value =
        serde_json::from_str(&std::fs::read_to_string(&config).expect("config")).expect("json");
    value["coordination"]["reviews"]["round_cap"] = json!(3);
    std::fs::write(&config, value.to_string()).expect("config");
    git(&f.root, &["commit", "-qam", "round cap 3"]);
    for id in ["rr-1", "rr-2", "rr-3"] {
        let sent = f.send("orchestrator", None, &f.review_request(id));
        assert_eq!(sent.failure, None, "{id}: {:?}", sent.diagnostics);
    }
    assert_eq!(
        refusal(&f.send("orchestrator", None, &f.review_request("rr-4"))),
        "entry.round_cap"
    );
    let count = f.round_count();
    assert_eq!(
        (count["cap"].clone(), count["opens"].clone()),
        (json!(3), json!(false))
    );
}

/// The layouts the gate or a review round's opening hands to git today, each
/// set up on a fixture's repository, with the layout the no-spawn scope names
/// for it.
const FALLBACKS: &[(&str, GitLayout)] = &[
    ("shallow", GitLayout::Shallow),
    ("grafts", GitLayout::Grafts),
    ("negative_refspec", GitLayout::Upstream),
    ("worktree_config", GitLayout::Upstream),
    ("trailing_dot", GitLayout::Upstream),
    ("include", GitLayout::Discovery),
    ("reftable", GitLayout::Reftable),
];

/// Gives the fixture's repository the layout `name` ([`FALLBACKS`]):
/// whether it could, as a reftable needs `git refs migrate` (Git 2.46
/// and later; this project supports older ones), whose absence skips
/// that layout only.
fn set_layout(f: &Fixture, name: &str) -> bool {
    let common = f.root.join(".git");
    let config = |args: &[&str]| {
        git(&f.root, &[&["config"], args].concat());
    };
    let write = |path: &str, text: String| {
        let path = common.join(path);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        std::fs::write(path, text).expect("layout");
    };
    match name {
        "shallow" => write("shallow", format!("{}\n", f.base)),
        "grafts" => write("info/grafts", format!("{}\n", f.base)),
        "include" => config(&["include.path", "/dev/null"]),
        "reftable" => {
            let migrated = git_run(&f.root, &["refs", "migrate", "--ref-format=reftable"]);
            if !migrated.status.success() {
                eprintln!(
                    "skipped reftable: this git has no `git refs migrate` (Git 2.46 and later)"
                );
                return false;
            }
        }
        upstream => {
            // main tracks origin's main, mapped by a refspec only git maps.
            config(&["branch.main.remote", "origin"]);
            config(&["branch.main.merge", "refs/heads/main"]);
            config(&["remote.origin.url", "/nonexistent"]);
            let spec = match upstream {
                "trailing_dot" => "refs/heads/main:refs/remotes/origin/main.",
                _ => "+refs/heads/*:refs/remotes/origin/*",
            };
            config(&["--add", "remote.origin.fetch", spec]);
            git(
                &f.root,
                &["update-ref", "refs/remotes/origin/main", &f.base],
            );
            match upstream {
                "negative_refspec" => config(&["--add", "remote.origin.fetch", "^refs/heads/x"]),
                "worktree_config" => {
                    config(&["core.repositoryformatversion", "1"]);
                    config(&["extensions.worktreeConfig", "true"]);
                }
                "trailing_dot" => {}
                other => panic!("no layout {other}"),
            }
        }
    }
    mdkg_api::git_env::fresh_reads();
    true
}

/// `call`'s answer, and the children it started on this thread.
fn measured<T>(call: impl FnOnce() -> T) -> (T, u64) {
    let before = mdkg_git::children::spawned_here();
    let answer = call();
    (answer, mdkg_git::children::spawned_here() - before)
}

impl Fixture {
    /// NODE's entry gate at the fixture's head, through the registry.
    fn gate(&self) -> Report {
        let op = mdkg_api::find("entry.gate").expect("the gate's row");
        self.call("orchestrator", None).run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"node": NODE, "at": self.head}),
            },
        )
    }
}

/// A normal repository: in the no-spawn scope the gate answers and a review
/// request opens its round, as outside it, with no child started.
#[test]
fn a_normal_repository_answers_the_gate_and_opens_a_round_in_the_no_spawn_scope() {
    let f = Fixture::new();
    let (gate, spawned) = measured(|| in_process_only(|| f.gate()));
    let gate = gate.expect("answered in process");
    assert_eq!(gate.failure, None, "{:?}", gate.diagnostics);
    assert_eq!(spawned, 0);
    let (sent, spawned) =
        measured(|| in_process_only(|| f.send("orchestrator", None, &f.review_request("rr-1"))));
    let sent = sent.expect("answered in process");
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert!(sent.data.expect("data").round.is_some(), "a round opened");
    assert_eq!(spawned, 0);
    assert_eq!((f.rounds().len(), f.delivered()), (1, 1));
}

/// For each layout that falls back today, a review request outside the scope
/// starts git, as before; inside it, the same request is refused as
/// `Unanswered` naming the layout, with no child started, no round opened and
/// nothing sent.
#[test]
fn each_fallback_layout_is_unanswered_when_a_round_opens_in_the_no_spawn_scope() {
    for &(name, layout) in FALLBACKS {
        let today = Fixture::new();
        if !set_layout(&today, name) {
            continue;
        }
        if matches!(name, "shallow" | "grafts") {
            // The opener refuses shallow and grafted ranges before any
            // fallback.
            let (sent, spawned) = measured(|| {
                in_process_only(|| today.send("orchestrator", None, &today.review_request("rr")))
            });
            let refused = sent.expect("the opener returns the refusal in its report");
            assert_eq!(refusal(&refused), "history.unreadable");
            assert_eq!(spawned, 0, "{name}: no Git process started");
            assert_eq!((today.rounds().len(), today.delivered()), (0, 0), "{name}");
            continue;
        }
        let (_, spawned) =
            measured(|| today.send("orchestrator", None, &today.review_request("rr")));
        assert!(
            spawned > 0,
            "{name}: the round's opening falls back to git today"
        );

        let f = Fixture::new();
        assert!(set_layout(&f, name), "{name}");
        let (sent, spawned) =
            measured(|| in_process_only(|| f.send("orchestrator", None, &f.review_request("rr"))));
        let refused = sent.expect_err(name);
        assert_eq!(refused.layout, layout, "{name}: {refused}");
        assert!(
            refused.to_string().contains("no git was started"),
            "{refused}"
        );
        assert_eq!(spawned, 0, "{name}: no child started");
        assert_eq!((f.rounds().len(), f.delivered()), (0, 0), "{name}");
    }
}

/// The gate, with a round open: in the scope it answers where it reads in
/// process and is refused naming the layout where outside it starts git; no
/// child starts in the scope.
#[test]
fn the_gate_is_unanswered_in_the_no_spawn_scope_wherever_it_falls_back() {
    let (mut fell_back, mut skipped) = (Vec::new(), Vec::new());
    for &(name, layout) in FALLBACKS {
        let f = Fixture::new();
        let sent = f.send("orchestrator", None, &f.review_request("rr"));
        assert_eq!(sent.failure, None, "{name}: {:?}", sent.diagnostics);
        if !set_layout(&f, name) {
            skipped.push(name);
            continue;
        }
        let (scoped, spawned) = measured(|| in_process_only(|| f.gate()));
        assert_eq!(spawned, 0, "{name}: no child started");
        let (_, today) = measured(|| f.gate());
        match scoped {
            Err(refused) => {
                assert!(
                    today > 0,
                    "{name}: refused where git isn't asked: {refused}"
                );
                assert_eq!(refused.layout, layout, "{name}: {refused}");
                fell_back.push(name);
            }
            Ok(gate) => {
                assert_eq!(
                    today, 0,
                    "{name}: the gate starts git, and the scope answered"
                );
                assert_eq!(gate.failure, None, "{name}: {:?}", gate.diagnostics);
            }
        }
    }
    for name in ["include", "reftable"] {
        assert!(
            fell_back.contains(&name) || skipped.contains(&name),
            "{name}: {fell_back:?}"
        );
    }
}

/// A review request whose range carries a `Fixes:` trailer for a finding
/// raised against a round that stored an abbreviated head reaches the trailer
/// fixes after its round is inserted, where the git fallback for that head is
/// refused and taken as a missing value. In the no-spawn scope the send is
/// still refused whole: no round opened, nothing delivered and no fix
/// recorded. Outside the scope, git answers and the send lands.
#[test]
fn a_swallowed_refusal_in_a_scoped_review_request_leaves_nothing_written() {
    let f = Fixture::new();
    let sent = f.send("orchestrator", None, &f.review_request("rr-1"));
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    f.import_reply(
        "rev",
        &["rr-1"],
        "Verdict: major\n\nF1 (major): retry never stops.\n",
    )
    .expect("the reply's findings");
    let db = mdkg_coord_sqlite::git::store_path(&f.root).expect("store path");
    rusqlite::Connection::open(&db)
        .expect("db")
        .execute(
            "UPDATE entries SET data = json_set(data, '$.range.sha', \
             substr(json_extract(data, '$.range.sha'), 1, 12)) \
             WHERE entry_id = 'V1'",
            [],
        )
        .expect("an abbreviated head, as an older round stored one");
    git(
        &f.root,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            &format!("retry stops\n\nFixes: F1\nTask: {NODE}"),
        ],
    );
    let fixed = git(&f.root, &["rev-parse", "HEAD"]);
    let request = SendRequest {
        range: Some(format!("{}..{fixed}", f.base)),
        ..f.review_request("rr-2")
    };
    let delivered = f.delivered();

    let (scoped, spawned) = measured(|| in_process_only(|| f.send("orchestrator", None, &request)));
    let refused = scoped.expect_err("refused in the scope");
    assert_eq!(refused.layout, GitLayout::HistoryForm, "{refused}");
    assert_eq!(spawned, 0);
    assert_eq!(f.rounds().len(), 1, "no second round");
    assert_eq!(f.delivered(), delivered, "nothing sent");
    let finding = &f.entries("finding")[0];
    assert_eq!(finding["state"], "open", "{finding:#}");

    let (sent, spawned) = measured(|| f.send("orchestrator", None, &request));
    assert_eq!(sent.failure, None, "{:?}", sent.diagnostics);
    assert!(
        spawned > 0,
        "outside the scope, git answers the abbreviated head"
    );
    assert_eq!(f.rounds().len(), 2);
}

/// A reftable checkout an unscoped call checked and kept, opened again in the
/// no-spawn scope from that kept check, still names the reftable, not
/// `Other`.
#[test]
fn a_scoped_send_on_a_kept_reftable_checkout_names_the_reftable() {
    let f = Fixture::new();
    if !set_layout(&f, "reftable") {
        return;
    }
    // Explicit git config-file inputs, as an interface captures them, so
    // the checkout's check is kept for the next open.
    let send = |id: &str| {
        let mut inputs = mdkg_api::CallInputs::default();
        inputs.git_config_files = Some(Vec::new());
        let op = mdkg_api::find("msg.send").expect("send's row");
        Kernel::new(Options::default())
            .open(&f.root, OpenOptions::default())
            .expect("the graph")
            .call_via_with(
                Caller {
                    actor: None,
                    ..Caller::this_process()
                },
                Some("orchestrator".into()),
                Transport::Library,
                None,
                inputs,
            )
            .expect("a call")
            .run_as::<_, mdkg_api::mail::SendData>(op.name, f.review_request(id))
    };
    let unscoped = send("rr-1");
    assert!(
        unscoped.failure.is_some(),
        "a reftable round needs git today"
    );
    let (scoped, spawned) = measured(|| in_process_only(|| send("rr-2")));
    let refused = scoped.expect_err("refused in the scope");
    assert_eq!(refused.layout, GitLayout::Reftable, "{refused}");
    assert_eq!(spawned, 0);
    assert_eq!((f.rounds().len(), f.delivered()), (0, 0));
}

/// Raw bytes of sqlite + wal without opening SQLite (so WAL side files are never created).
fn store_bytes(store_path: &Path) -> (Vec<u8>, Option<Vec<u8>>) {
    let wal_path = PathBuf::from(format!("{}-wal", store_path.display()));
    let sqlite_bytes = std::fs::read(store_path).expect("read sqlite");
    let wal_bytes = wal_path
        .exists()
        .then(|| std::fs::read(&wal_path).expect("read wal"));
    (sqlite_bytes, wal_bytes)
}

fn store_row_counts(store_path: &Path) -> (i64, i64) {
    let conn = rusqlite::Connection::open_with_flags(
        store_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open readonly");
    let msgs: i64 = conn
        .query_row("SELECT COUNT(*) FROM msg_messages", [], |r| r.get(0))
        .expect("count msg_messages");
    let dels: i64 = conn
        .query_row("SELECT COUNT(*) FROM msg_deliveries", [], |r| r.get(0))
        .expect("count msg_deliveries");
    (msgs, dels)
}

#[test]
fn flag_shaped_recipients_refuse_across_transports_without_touching_store() {
    let f = Fixture::new();
    let store_path = f.root.join(".git/mdkg/coord.sqlite");
    assert!(!store_path.exists(), "fresh fixture has no store yet");

    // Verify StoreOpening::Handler via open_for skips store creation for all
    // mail/channel write ops when recipients/members are refused.
    for (op_name, actor, body) in [
        (
            "msg.send",
            "orchestrator",
            json!({"to": ["--flag"], "kind": "note", "text": "hello"}),
        ),
        (
            "msg.forward",
            "orchestrator",
            json!({"ids": ["m-1"], "to": ["--flag"]}),
        ),
        (
            "msg.relay_in",
            "orchestrator",
            json!({
                "source_graph": "0192f3a0-0000-7000-8000-000000000009",
                "source_id": "src-1",
                "from": "peer",
                "to": "--flag",
                "kind": "note",
                "text_file": "unused.txt"
            }),
        ),
        (
            "channel.create",
            "orchestrator",
            json!({"name": "dev", "member": ["--flag"]}),
        ),
        ("channel.create", "-dashed-actor", json!({"name": "dev"})),
        (
            "channel.join",
            "orchestrator",
            json!({"name": "dev", "member": ["--flag"]}),
        ),
        ("channel.join", "-dashed-actor", json!({"name": "dev"})),
    ] {
        let op = mdkg_api::find(op_name).expect(op_name);
        let graph = Kernel::new(Options::default())
            .open_for(&f.root, OpenOptions::default(), op, &CallInputs::default())
            .expect("open_for");
        let caller = Caller {
            actor: None,
            ..Caller::this_process()
        };
        let call = graph
            .call_via_with(
                caller,
                Some(actor.to_owned()),
                Transport::Library,
                None,
                CallInputs::default(),
            )
            .expect("call");
        let report = call.run(op.name, &Request { op: op.name, body });
        assert_eq!(
            refusal(&report),
            "recipient.flag_shaped",
            "{op_name} {actor}"
        );
    }

    let flag_cases: &[Value] = &[
        json!(["--flag"]),
        json!(["-foo"]),
        json!(["--kind"]),
        json!(["-"]),
        json!("--body"),
        json!("rev,--text"),
        json!(["rev", "-bob"]),
        json!(["rev", "--flag-secret-marker"]),
    ];
    for transport in [Transport::Library, Transport::Mcp, Transport::Http] {
        for to in flag_cases {
            let report = f.send_over(
                transport,
                json!({"to": to, "kind": "note", "text": "hello"}),
            );
            assert_eq!(
                refusal(&report),
                "recipient.flag_shaped",
                "{transport:?} {to}"
            );
            let msg = format!("{:?}", report.diagnostics);
            assert!(
                !msg.contains("flag-secret-marker"),
                "refusal echoed typed token: {msg}"
            );
        }
    }
    for bad in [json!(["bad recipient"]), json!([""]), json!(["run:wkr"])] {
        let report = f.send_over(
            Transport::Mcp,
            json!({"to": bad, "kind": "note", "text": "hello"}),
        );
        assert_eq!(refusal(&report), "msg.bad_id", "{bad}");
    }
    // `msg.forward` with empty recipient string returns typed `msg.bad_id` (not decode error).
    let fwd_empty = f.call("orchestrator", None).run(
        "msg.forward",
        &Request {
            op: "msg.forward",
            body: json!({"ids": ["m-1"], "to": ""}),
        },
    );
    assert_eq!(refusal(&fwd_empty), "msg.bad_id");

    // `SendRequest::inlined_for` validates destination shape, recipients, and own-graph
    // addresses before reading `--text-file` / stdin (missing file must not trigger `io.read_failed`).
    let own_graph = "0192f3a0-0000-7000-8000-000000000042";
    let missing = f.root.join("nonexistent-should-not-read.txt");
    for (req, want) in [
        (
            SendRequest {
                to: Some(vec!["rev".into(), "--body".into()]),
                kind: "note".into(),
                text_files: vec![missing.clone()],
                ..SendRequest::default()
            },
            Code::RecipientFlagShaped,
        ),
        (
            SendRequest {
                to: Some(vec!["bad recipient".into()]),
                kind: "note".into(),
                text_files: vec![missing.clone()],
                ..SendRequest::default()
            },
            Code::MsgBadId,
        ),
        (
            SendRequest {
                to: Some(vec![format!("graph:{own_graph}/rev")]),
                kind: "note".into(),
                text_files: vec![missing.clone()],
                ..SendRequest::default()
            },
            Code::MsgBadId,
        ),
        (
            SendRequest {
                channel: Some("dev".into()),
                to: Some(vec!["--flag".into()]),
                kind: "note".into(),
                text_files: vec![missing.clone()],
                ..SendRequest::default()
            },
            Code::RecipientFlagShaped,
        ),
        (
            SendRequest {
                channel: Some("dev".into()),
                to: Some(vec!["rev".into()]),
                kind: "note".into(),
                text_files: vec![missing.clone()],
                ..SendRequest::default()
            },
            Code::UsageInvalidArguments,
        ),
        (
            SendRequest {
                channel: Some("dev".into()),
                room: Some("dev".into()),
                kind: "note".into(),
                text_files: vec![missing.clone()],
                ..SendRequest::default()
            },
            Code::UsageInvalidArguments,
        ),
        (
            SendRequest {
                kind: "note".into(),
                text_files: vec![missing],
                ..SendRequest::default()
            },
            Code::UsageInvalidArguments,
        ),
    ] {
        let err = req
            .inlined_for(Some(own_graph))
            .expect_err("refused before inlining files");
        assert_eq!(err.code(), want);
    }
    assert!(
        !store_path.exists(),
        "refused sends/channels/relays must not create the coordinator store"
    );

    // Seed one message, hold a read transaction so a second seed leaves live WAL frames
    // uncheckpointed, then verify all refusals leave sqlite + live WAL + row counts untouched.
    let seed = f.send_json(
        "orchestrator",
        json!({"id": "seed-1", "to": "rev", "kind": "note", "text": "seed"}),
    );
    assert_eq!(seed.failure, None, "{:?}", seed.diagnostics);
    let wal_hold = rusqlite::Connection::open_with_flags(
        &store_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("wal reader");
    wal_hold.execute_batch("BEGIN DEFERRED;").expect("begin");
    let _: i64 = wal_hold
        .query_row("SELECT COUNT(*) FROM msg_messages", [], |r| r.get(0))
        .expect("pin wal");
    let seed2 = f.send_json(
        "orchestrator",
        json!({"id": "seed-2", "to": "rev", "kind": "note", "text": "wal-frame"}),
    );
    assert_eq!(seed2.failure, None, "{:?}", seed2.diagnostics);
    let (before_db, before_wal) = store_bytes(&store_path);
    assert!(
        before_wal.as_ref().is_some_and(|w| !w.is_empty()),
        "WAL must be present and non-empty while reader holds a transaction"
    );

    for transport in [Transport::Library, Transport::Mcp, Transport::Http] {
        for to in flag_cases {
            let report = f.send_over(
                transport,
                json!({"to": to, "kind": "note", "text": "must not store"}),
            );
            assert_eq!(
                refusal(&report),
                "recipient.flag_shaped",
                "{transport:?} {to}"
            );
        }
    }
    let typed_refused = f.send(
        "orchestrator",
        None,
        &SendRequest {
            to: Some(vec!["rev".into(), "--kind".into()]),
            kind: "note".into(),
            text: vec!["must not store".into()],
            ..SendRequest::default()
        },
    );
    assert_eq!(refusal(&typed_refused), "recipient.flag_shaped");

    let (after_db, after_wal) = store_bytes(&store_path);
    assert!(
        after_wal.as_ref().is_some_and(|w| !w.is_empty()),
        "live WAL must remain present and non-empty while reader stays open"
    );
    assert_eq!(
        before_db, after_db,
        "coord.sqlite must be byte-for-byte unchanged"
    );
    assert_eq!(
        before_wal, after_wal,
        "coord.sqlite-wal must be byte-for-byte unchanged"
    );
    drop(wal_hold);
    assert_eq!(
        store_row_counts(&store_path),
        (2, 2),
        "zero new rows written"
    );
}

#[test]
fn legacy_dashed_channel_member_blocks_delivery_until_left_and_legacy_foreign_is_readable() {
    let f = Fixture::new();
    let store_path = f.root.join(".git/mdkg/coord.sqlite");

    let created = f.call("orchestrator", None).run(
        "channel.create",
        &Request {
            op: "channel.create",
            body: json!({"name": "legacy-ch", "member": ["rev"]}),
        },
    );
    assert_eq!(created.failure, None, "{:?}", created.diagnostics);
    let seed = f.send_json(
        "orchestrator",
        json!({"id": "fwd-src", "to": "rev", "kind": "note", "text": "seed"}),
    );
    assert_eq!(seed.failure, None, "{:?}", seed.diagnostics);
    let shown = f.call("rev", None).run(
        "msg.inbox",
        &Request {
            op: "msg.inbox",
            body: json!({}),
        },
    );
    assert_eq!(shown.failure, None, "{:?}", shown.diagnostics);

    let foreign_mailbox = "graph:0192f3a0-0000-7000-8000-000000000009/-legacy";
    {
        let conn = rusqlite::Connection::open(&store_path).expect("open sqlite");
        conn.execute(
            "INSERT INTO msg_members (room, mailbox, added_by, added_ms) VALUES ('legacy-ch', '-dashed', 'orchestrator', 1)",
            [],
        )
        .expect("insert legacy dashed member");
        conn.execute(
            "INSERT INTO msg_messages (message_id, context_id, kind, sender, via, room, reference_ids, digest, request_digest, size, retention, sent_ms, purge_after_ms)
             VALUES ('legacy-foreign-1', 'legacy-foreign-1', 'note', 'orchestrator', NULL, NULL, '[]', 'sha256:00', 'sha256:00', 26, 'durable', 1, NULL)",
            [],
        )
        .expect("insert legacy foreign msg");
        let seq = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO msg_bodies (seq, parts) VALUES (?1, '[{\"kind\":\"text\",\"text\":\"legacy\"}]')",
            [seq],
        )
        .expect("insert legacy body");
        conn.execute(
            "INSERT INTO msg_deliveries (seq, mailbox, state) VALUES (?1, ?2, 'delivered')",
            rusqlite::params![seq, foreign_mailbox],
        )
        .expect("insert legacy foreign delivery");
    }

    let (msgs_before, dels_before) = store_row_counts(&store_path);
    let send_ch = f.send_json(
        "orchestrator",
        json!({"channel": "legacy-ch", "kind": "note", "text": "blocked"}),
    );
    assert_eq!(refusal(&send_ch), "recipient.flag_shaped");
    let fwd_ch = f.call("rev", None).run(
        "msg.forward",
        &Request {
            op: "msg.forward",
            body: json!({"ids": ["fwd-src"], "channel": "legacy-ch"}),
        },
    );
    assert_eq!(refusal(&fwd_ch), "recipient.flag_shaped");
    let (msgs_after, dels_after) = store_row_counts(&store_path);
    assert_eq!((msgs_before, dels_before), (msgs_after, dels_after));

    let left = f.call("orchestrator", None).run(
        "channel.leave",
        &Request {
            op: "channel.leave",
            body: json!({"name": "legacy-ch", "member": ["-dashed"]}),
        },
    );
    assert_eq!(left.failure, None, "{:?}", left.diagnostics);
    let send_ok = f.send_json(
        "orchestrator",
        json!({"channel": "legacy-ch", "kind": "note", "text": "now allowed"}),
    );
    assert_eq!(send_ok.failure, None, "{:?}", send_ok.diagnostics);

    let send_foreign = f.send_json(
        "orchestrator",
        json!({"to": [foreign_mailbox], "kind": "note", "text": "refused"}),
    );
    assert_eq!(refusal(&send_foreign), "recipient.flag_shaped");
    let read_legacy = f.call("human:person", None).run(
        "msg.inbox",
        &Request {
            op: "msg.inbox",
            body: json!({"mailbox": foreign_mailbox}),
        },
    );
    assert_eq!(read_legacy.failure, None, "{:?}", read_legacy.diagnostics);
    assert_eq!(
        read_legacy.data.expect("inbox")["messages"][0]["messageId"],
        "legacy-foreign-1"
    );
    let ack_legacy = f.call("human:person", None).run(
        "msg.ack",
        &Request {
            op: "msg.ack",
            body: json!({"ids": ["legacy-foreign-1"], "mailbox": foreign_mailbox}),
        },
    );
    assert_eq!(ack_legacy.failure, None, "{:?}", ack_legacy.diagnostics);
}

#[test]
fn text_file_bodies_survive_verbatim_and_enforce_caps_and_utf8() {
    let f = Fixture::new();
    let payload_with_nl = concat!(
        "# Heading `inline` and $(cmd_sub)\n\n",
        "- single 'quotes' and \"double quotes\" and \\\"escaped\\\"\n",
        "- env vars: $HOME ${USER} $MDKG_ACTOR $1\n",
        "- format tokens: %s %d %n %%\n",
        "- literal escapes: \\n \\t \\\\ \\0\n\n",
        "```bash\n",
        "echo \"$(date -u)\" 'literal $VAR' `uname`\n",
        "```\n",
    );
    let payload_no_nl = "line1 `tick` $(sub) 'q' \"dq\" $VAR %s \\n\r\nline2 without trailing nl";

    let file_nl = f.root.join("verbatim-nl.md");
    let file_no_nl = f.root.join("verbatim-no-nl.md");
    let file_empty = f.root.join("empty.txt");
    let file_bad_utf8 = f.root.join("bad-utf8.bin");
    let file_oversized = f.root.join("oversized.txt");
    let subdir = f.root.join("dir-as-file");
    std::fs::write(&file_nl, payload_with_nl).expect("write nl");
    std::fs::write(&file_no_nl, payload_no_nl).expect("write no nl");
    std::fs::write(&file_empty, "").expect("write empty");
    std::fs::write(&file_bad_utf8, [0xffu8, 0xfe, 0x80]).expect("write bad utf8");
    std::fs::write(
        &file_oversized,
        "a".repeat((mdkg_api::mail::MAX_BODY + 1024) as usize),
    )
    .expect("write oversized");
    std::fs::create_dir_all(&subdir).expect("mkdir");

    let send_file = |id: &str, text: Vec<String>, path: PathBuf| {
        f.send(
            "orchestrator",
            None,
            &SendRequest {
                to: Some(vec!["rev".into()]),
                kind: "note".into(),
                id: Some(id.into()),
                text,
                text_files: vec![path],
                ..SendRequest::default()
            },
        )
    };

    let r1 = send_file("lit-nl", Vec::new(), file_nl.clone());
    assert_eq!(r1.failure, None, "{:?}", r1.diagnostics);
    assert_eq!(
        f.parts_of("lit-nl"),
        json!([{"kind": "text", "text": payload_with_nl}])
    );

    let r2 = send_file("lit-no-nl", Vec::new(), file_no_nl.clone());
    assert_eq!(r2.failure, None, "{:?}", r2.diagnostics);
    assert_eq!(
        f.parts_of("lit-no-nl"),
        json!([{"kind": "text", "text": payload_no_nl}])
    );

    let combo_prefix = "prefix `raw` $(x) $VAR %s \\n";
    let r3 = send_file("lit-combo", vec![combo_prefix.into()], file_no_nl.clone());
    assert_eq!(r3.failure, None, "{:?}", r3.diagnostics);
    assert_eq!(
        f.parts_of("lit-combo"),
        json!([
            {"kind": "text", "text": combo_prefix},
            {"kind": "text", "text": payload_no_nl},
        ])
    );

    let r_empty = send_file("lit-empty", Vec::new(), file_empty);
    assert_eq!(r_empty.failure, None, "{:?}", r_empty.diagnostics);
    assert_eq!(
        f.parts_of("lit-empty"),
        json!([{"kind": "text", "text": ""}])
    );

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let link = f.root.join("verbatim-link.md");
        std::os::unix::fs::symlink(&file_nl, &link).expect("symlink");
        let r_link = send_file("lit-link", Vec::new(), link);
        assert_eq!(r_link.failure, None, "{:?}", r_link.diagnostics);
        assert_eq!(
            f.parts_of("lit-link"),
            json!([{"kind": "text", "text": payload_with_nl}])
        );

        let non_utf8 = f
            .root
            .join(std::ffi::OsStr::from_bytes(b"literal-\xff-body.md"));
        match std::fs::write(&non_utf8, payload_no_nl) {
            Ok(()) => {
                let r_non_utf8 = send_file("lit-non-utf8-path", Vec::new(), non_utf8);
                assert_eq!(r_non_utf8.failure, None, "{:?}", r_non_utf8.diagnostics);
                assert_eq!(
                    f.parts_of("lit-non-utf8-path"),
                    json!([{"kind": "text", "text": payload_no_nl}])
                );
            }
            // Filesystems that require valid UTF-8 filenames (e.g. macOS APFS) reject 0xff;
            // raw-byte preservation without FS I/O is covered by call::tests.
            Err(e)
                if e.kind() == std::io::ErrorKind::InvalidInput
                    || (cfg!(target_os = "macos") && e.raw_os_error() == Some(92)) => {}
            Err(e) => panic!("write non-utf8 path: {e}"),
        }
    }

    let thread_op = mdkg_api::find("msg.thread").expect("thread op");
    let thread = f.call("rev", None).run(
        thread_op.name,
        &Request {
            op: thread_op.name,
            body: json!({"target": "lit-nl", "no_mark": true}),
        },
    );
    assert_eq!(thread.failure, None, "{:?}", thread.diagnostics);
    let msg = &thread.data.expect("thread data")["messages"][0];
    assert_eq!(msg["parts"][0]["text"], payload_with_nl);
    assert_eq!(msg["text"], payload_with_nl);

    let delivered_before = f.delivered();
    assert_eq!(
        refusal(&send_file("too-big", Vec::new(), file_oversized)),
        "msg.too_large"
    );
    assert_eq!(
        refusal(&send_file("bad-utf8", Vec::new(), file_bad_utf8)),
        "io.read_failed"
    );
    assert_eq!(
        refusal(&send_file("dir-input", Vec::new(), subdir)),
        "io.read_failed"
    );
    #[cfg(unix)]
    {
        let fifo = f.root.join("no-writer.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo");
        assert_eq!(
            refusal(&send_file("fifo-input", Vec::new(), fifo)),
            "io.read_failed"
        );
    }
    assert_eq!(
        f.delivered(),
        delivered_before,
        "failed text-file reads write zero rows"
    );
}

#[test]
fn store_opening_handler_preserves_version_codes_and_upgrade_notices() {
    let run_op =
        |root: &std::path::Path, opts: OpenOptions, op_name: &str, actor: &str, body: Value| {
            let op = mdkg_api::find(op_name).expect(op_name);
            let graph = Kernel::new(Options::default())
                .open_for(root, opts, op, &CallInputs::default())
                .expect("open_for");
            let call = graph
                .call_via_with(
                    Caller {
                        actor: None,
                        ..Caller::this_process()
                    },
                    Some(actor.to_owned()),
                    Transport::Library,
                    None,
                    CallInputs::default(),
                )
                .expect("call");
            call.run(op.name, &Request { op: op.name, body })
        };
    let set_meta = |store_path: &std::path::Path, key: &str, val: &str| {
        rusqlite::Connection::open(store_path)
            .expect("open sqlite")
            .execute("UPDATE meta SET value = ?1 WHERE key = ?2", [val, key])
            .expect("update meta");
    };

    // 1. Newer schema -> coord.store_too_new across all 6 StoreOpening::Handler mail/channel ops.
    let newer = Fixture::new();
    let seed = newer.send_json(
        "orchestrator",
        json!({"id": "seed", "to": "rev", "kind": "note", "text": "ok"}),
    );
    assert_eq!(seed.failure, None);
    let body_file = newer.root.join("import.md");
    std::fs::write(&body_file, "hello").expect("write body");
    let newer_store = newer.root.join(".git/mdkg/coord.sqlite");
    set_meta(&newer_store, "schema", "99");
    let before = std::fs::read(&newer_store).expect("read sqlite");
    for (op_name, body) in [
        (
            "msg.send",
            json!({"to": ["rev"], "kind": "note", "text": "x"}),
        ),
        ("msg.forward", json!({"ids": ["seed"], "to": ["rev"]})),
        (
            "msg.import",
            json!({
                "to": ["rev"],
                "kind": "note",
                "from": "peer",
                "file": body_file.to_str().unwrap()
            }),
        ),
        (
            "msg.relay_in",
            json!({
                "source_graph": "0192f3a0-0000-7000-8000-000000000009",
                "source_id": "src-1",
                "from": "peer",
                "to": "rev",
                "kind": "note",
                "text_file": body_file.to_str().unwrap()
            }),
        ),
        ("channel.create", json!({"name": "dev", "member": ["rev"]})),
        ("channel.join", json!({"name": "dev", "member": ["rev"]})),
    ] {
        let r = run_op(
            &newer.root,
            OpenOptions::default(),
            op_name,
            "orchestrator",
            body,
        );
        assert_eq!(
            refusal(&r),
            "coord.store_too_new",
            "{op_name} must preserve coord.store_too_new: {:?}",
            r.diagnostics
        );
    }
    assert_eq!(std::fs::read(&newer_store).expect("read sqlite"), before);

    // 2. Older schema with Upgrade::Refuse -> coord.store_upgrade_needed (not coord.store_failed).
    let refused = Fixture::new();
    assert_eq!(
        refused
            .send_json(
                "orchestrator",
                json!({"id": "seed", "to": "rev", "kind": "note", "text": "ok"}),
            )
            .failure,
        None
    );
    let refused_store = refused.root.join(".git/mdkg/coord.sqlite");
    set_meta(&refused_store, "msg_schema", "2");
    for (op_name, body) in [
        (
            "msg.send",
            json!({"to": ["rev"], "kind": "note", "text": "x"}),
        ),
        ("msg.forward", json!({"ids": ["seed"], "to": ["rev"]})),
        ("channel.create", json!({"name": "dev", "member": ["rev"]})),
    ] {
        let r = run_op(
            &refused.root,
            OpenOptions::default().upgrade(mdkg_api::Upgrade::Refuse),
            op_name,
            "orchestrator",
            body,
        );
        assert_eq!(
            refusal(&r),
            "coord.store_upgrade_needed",
            "{op_name} must preserve coord.store_upgrade_needed: {:?}",
            r.diagnostics
        );
    }

    // 3. Older schema with Upgrade::Allow attaches coord.store_upgraded + backup path on BOTH
    //    success (msg.send) and later handler failure (channel.join unknown room, msg.forward missing id).
    for (op_name, body, expect_ok) in [
        (
            "msg.send",
            json!({"to": ["rev"], "kind": "note", "text": "upgraded"}),
            true,
        ),
        (
            "channel.join",
            json!({"name": "no-such-room", "member": ["rev"]}),
            false,
        ),
        (
            "msg.forward",
            json!({"ids": ["missing-id"], "to": ["rev"]}),
            false,
        ),
    ] {
        let up = Fixture::new();
        assert_eq!(
            up.send_json(
                "orchestrator",
                json!({"id": "seed", "to": "rev", "kind": "note", "text": "ok"}),
            )
            .failure,
            None
        );
        let up_store = up.root.join(".git/mdkg/coord.sqlite");
        set_meta(&up_store, "msg_schema", "2");
        let r = run_op(
            &up.root,
            OpenOptions::default().allow_store_upgrade(true),
            op_name,
            "orchestrator",
            body,
        );
        assert_eq!(
            r.failure.is_none(),
            expect_ok,
            "{op_name}: {:?}",
            r.diagnostics
        );
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.code.as_str() == "coord.store_upgraded" && d.message.contains(".pre-")),
            "{op_name} must attach coord.store_upgraded with backup path: {:?}",
            r.diagnostics
        );
    }
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
