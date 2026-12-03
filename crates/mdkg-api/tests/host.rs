//! A host binary that links only mdkg-api (T3 HOSTENTRY R1): it serves
//! an MCP tool through the kernel's session ([`mdkg_api::mcp`]) and a hook
//! through the kernel's built-in rules ([`mdkg_api::hook::builtins`]), each
//! call run in this process by the host's one dispatcher over the
//! registry, and answered with the kernel's envelope
//! ([`mdkg_api::envelope`]). No `mdkg` binary and no CLI crate is involved:
//! this target's dependencies are mdkg-api's own.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use mdkg_api::hook::builtins::{
    self, AuditFingerprint, AuditRefusal, Changes, Finished, Holds, HookHost, Lease, MailSource,
    Reminded, Said, TurnClaim, TurnClaims,
};
use mdkg_api::hook::event::{HookEvent, Verdict};
use mdkg_api::hook::live::{self, Budget, Live};
use mdkg_api::hook::mail::Mail;
use mdkg_api::hook::rules::Rule;
use mdkg_api::leases::graph::git::{Git, Transports};
use mdkg_api::leases::{inputs::Inputs, repo::Repo};
use mdkg_api::store::Store;
use mdkg_api::{
    CallInputs, Caller, Kernel, OpSpec, OpenOptions, Options, Request, Transport, envelope, mcp,
};
use serde_json::{Value, json};

const _: fn(Git, Transports) -> Git = Git::source_fetch;

/// A checkout-mode graph in a fresh git repository, with one committed
/// source file.
struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("mdkg-api-host-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(root.join(".mdkg")).expect("graph folder");
        std::fs::create_dir_all(root.join("src")).expect("source folder");
        let root = std::fs::canonicalize(root).expect("fixture path");
        std::fs::write(root.join(".mdkg/config.json"), "{}\n").expect("graph config");
        std::fs::write(root.join("src/lib.rs"), "\n").expect("a source file");
        std::fs::write(root.join("src/other.rs"), "\n").expect("another");
        test_git::init(&root, "main");
        git(&root, &["add", "-A"]);
        git(
            &root,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "-m",
                "fixture",
            ],
        );
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The host: one kernel, one graph, one actor. Its one dispatcher runs
/// any registry row in process and answers the kernel's envelope.
struct Host {
    kernel: Kernel,
    root: PathBuf,
    actor: String,
    refusal: Option<AuditRefusal>,
}

impl Host {
    fn live(&self) -> Live<'_> {
        Live::new(self, self.root.clone(), self.actor.clone(), None)
    }

    /// `op` on `body`, run in this process as the host's actor.
    fn run(&self, op: &'static OpSpec, body: Value, cancel: Option<Arc<AtomicBool>>) -> Value {
        let mut inputs = CallInputs::default();
        inputs.cancel = cancel;
        inputs.leases = mdkg_api::leases::inputs::Admission::paths_and_nodes().with_release_paths();
        let report = self
            .kernel
            .open(&self.root, OpenOptions::default())
            .and_then(|graph| {
                graph.call_via_with(
                    Caller::this_process(),
                    Some(self.actor.clone()),
                    Transport::Mcp,
                    None,
                    inputs,
                )
            })
            .map_or_else(mdkg_api::op::failed, |call| {
                call.run(op.name, &Request { op: op.name, body })
            });
        envelope::answer(op, report)
    }
}

impl mcp::Host for Host {
    fn answer(&self, op: &'static OpSpec, body: Value, cancel: Option<Arc<AtomicBool>>) -> Value {
        self.run(op, body, cancel)
    }
}

/// The lease check the edit guard asks: `lease.holds`, run by the same
/// dispatcher.
impl Holds for Host {
    fn lease(&self, path: &str) -> Result<Lease, String> {
        let op = mdkg_api::find("lease.holds").ok_or("no lease.holds row")?;
        let answered = self.run(op, json!({"scope": path}), None);
        match answered["data"]["holds"].as_bool() {
            Some(true) => Ok(Lease::Held),
            Some(false) => Ok(Lease::Unheld(path.to_string())),
            None => Err(answered.to_string()),
        }
    }
}

/// The reads the rules this test's event doesn't reach: none of them is
/// asked for a `tool.before` edit.
struct Unasked;

impl MailSource for Unasked {
    fn unread(&self) -> Result<Vec<Mail>, String> {
        Ok(Vec::new())
    }
}

impl Reminded for Host {
    fn last(&self, _: &str) -> u64 {
        0
    }
    fn claim(&self, _: &str, _: u64) -> bool {
        false
    }
    fn confirm(&self, _: &str, _: u64) -> Result<bool, String> {
        Ok(false)
    }
    fn claim_audit(&self, session: &str, fingerprint: AuditFingerprint) -> Result<bool, String> {
        self.live().claim_audit(session, fingerprint)
    }
    fn claim_done(&self, _: &str, _: u64) -> bool {
        false
    }
}

/// The kernel's own audit, or the layout refusal a test hands the decision
/// (the decision and the reminder store are what it checks; the audit's
/// own refusals have their fixtures in `leases.rs`).
impl Changes for Host {
    fn unleased(&self) -> Result<Vec<String>, AuditRefusal> {
        match self.refusal {
            Some(refusal) => Err(refusal),
            None => self.live().unleased(),
        }
    }
}

impl live::Host for Host {
    fn open(&self, root: &Path) -> Result<Repo, mdkg_api::GraphError> {
        Repo::open(root, Some(&[]), None)
    }
    fn store(&self, _: &Repo) -> Result<Store, mdkg_api::GraphError> {
        unreachable!("every Stop here carries a refusal; the audit has its own fixture")
    }
    fn inputs(&self, _: Option<String>) -> Inputs {
        unreachable!("every Stop here carries a refusal; the audit has its own fixture")
    }
    fn clock(&self) -> fn() -> u64 {
        || 0
    }
    fn budget(&self) -> Result<Budget, String> {
        Ok(Budget::DEFAULT)
    }
    fn wake_kinds(&self, _: &Path, _: &str) -> Result<Option<Vec<String>>, String> {
        Ok(None)
    }
}

impl Finished for Unasked {
    fn held_after_done(&self, _: u64) -> Result<Option<(u64, Vec<String>)>, String> {
        Ok(None)
    }
}

impl TurnClaims for Unasked {
    fn turn_claims(&self) -> Result<Vec<TurnClaim>, String> {
        Ok(Vec::new())
    }
    fn scope_of(&self, _: &str) -> Option<String> {
        None
    }
    fn message(&self, _: &str) -> Option<String> {
        None
    }
}

impl HookHost for Host {
    fn mail(&self) -> &dyn MailSource {
        &Unasked
    }
    fn reminded(&self) -> &dyn Reminded {
        self
    }
    fn holds(&self) -> &dyn Holds {
        self
    }
    fn changes(&self) -> &dyn Changes {
        self
    }
    fn finished(&self) -> &dyn Finished {
        &Unasked
    }
    fn claims(&self) -> &dyn TurnClaims {
        &Unasked
    }
    fn launcher_turn(&self) -> bool {
        false
    }
    fn since_ms(&self) -> u64 {
        0
    }
    fn wake(&self, _: &HookEvent) -> Option<String> {
        None
    }
    fn hosted(&self, _: &Rule, _: &str, _: &HookEvent) -> Option<Said> {
        None
    }
}

/// Every message the session writes.
#[derive(Default)]
struct Lines(Mutex<Vec<Value>>);

impl mcp::Sink for Lines {
    fn send(&self, message: &Value) -> bool {
        self.0.lock().expect("lines").push(message.clone());
        true
    }
}

/// The envelope the session answered the tool call `id` with.
fn tool_envelope(lines: &Lines, id: u64) -> Value {
    let out = lines.0.lock().expect("lines").clone();
    let text = out
        .iter()
        .find(|m| m["id"] == id)
        .and_then(|reply| reply["result"]["content"].as_array())
        .and_then(|c| c.last())
        .and_then(|c| c["text"].as_str())
        .unwrap_or_else(|| panic!("no reply {id}: {out:?}"))
        .to_string();
    serde_json::from_str(&text).expect("the envelope")
}

/// A `tool.before` edit of `path`, in the canonical event's JSON form.
fn edit(root: &Path, path: &str) -> HookEvent {
    serde_json::from_value(json!({
        "schema": mdkg_api::hook::event::EVENT_SCHEMA,
        "event": "tool.before",
        "harness": "claude",
        "session": "s-1",
        "cwd": root,
        "actor": {"id": "lane-a", "kind": "agent"},
        "tool": {"class": "edit", "name": "Edit", "paths": [path]},
        "native": {"event": "PreToolUse"},
    }))
    .expect("a canonical event")
}

#[test]
fn a_host_linking_only_the_api_serves_an_mcp_tool_and_a_hook() {
    let fx = Fixture::new();
    let host = Arc::new(Host {
        kernel: Kernel::new(Options::default()),
        root: fx.0.clone(),
        actor: "lane-a".into(),
        refusal: None,
    });

    // The hook, before any lease: the edit guard refuses, by the kernel's
    // rules over the host's reads.
    let refused = builtins::decide(&edit(&fx.0, "src/lib.rs"), host.as_ref());
    assert_eq!(refused.decision, Verdict::Deny, "{refused:?}");
    assert_eq!(refused.codes, ["hook.lease_edit.denied"], "{refused:?}");

    // The MCP tool: `lease_claim`, served by the kernel's session.
    let lines = Arc::new(Lines::default());
    let config = mcp::Config {
        ops: mdkg_api::OPS,
        actor: Some("lane-a".into()),
        no_actor: None,
        actor_note: None,
        no_mailbox: None,
        progress_every: mcp::PROGRESS_EVERY,
        timeout_cap: None,
    };
    let session = mcp::Session::new(
        config,
        Arc::clone(&host) as Arc<dyn mcp::Host>,
        Arc::clone(&lines) as Arc<dyn mcp::Sink>,
    );
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "lease_claim", "arguments": {"target": "src/lib.rs"}}});
    mcp::serve(format!("{call}\n").as_bytes(), session);
    let claimed = tool_envelope(&lines, 1);
    assert_eq!(claimed["schema"], "mdkg.claim.v1", "{claimed}");
    assert_eq!(claimed["ok"], true, "{claimed}");

    // The hook again: the tool's lease now lets the edit through, and a
    // file it doesn't cover is still refused.
    let allowed = builtins::decide(&edit(&fx.0, "src/lib.rs"), host.as_ref());
    assert_eq!(allowed.decision, Verdict::Allow, "{allowed:?}");
    let other = builtins::decide(&edit(&fx.0, "src/other.rs"), host.as_ref());
    assert_eq!(other.decision, Verdict::Deny, "{other:?}");
}

#[test]
fn a_host_resolves_a_link_followed_by_a_missing_suffix() {
    let fx = Fixture::new();
    std::os::unix::fs::symlink("src", fx.0.join("link")).expect("source folder link");
    assert_eq!(
        mdkg_api::hook::live::on_disk(&fx.0.join("link/new/file.rs")),
        fx.0.join("src/new/file.rs")
    );
}

#[test]
fn a_host_reads_the_boot_identity_through_the_api() {
    let boot_id = mdkg_api::host::this_boot();
    assert_eq!(mdkg_api::host::this_boot(), boot_id);
    if let Some(boot_id) = boot_id {
        let boot_id = uuid::Uuid::parse_str(&boot_id).expect("the boot identity is a UUID");
        assert_ne!(boot_id, uuid::Uuid::nil());
    }
}

/// A host that links only mdkg-api reads a pid's start time in place
/// (HOSTSTARTED R1): this process's is the same on each read, a running
/// child's is its own (started later than this process, so a reader
/// that answered for the caller would read the same and fail),
/// and once the child is reaped its pid names no process. No read
/// starts a process.
#[test]
fn a_host_reads_a_pids_start_time_through_the_api() {
    let here = mdkg_api::host::started(std::process::id())
        .expect("this process can be read")
        .expect("this process runs");
    assert!(!here.is_empty());

    // Let at least one Linux clock tick pass before starting the child.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .spawn()
        .expect("a child starts");
    let pid = child.id();
    let before = mdkg_git::children::spawned_here();
    let running = mdkg_api::host::started(pid).expect("the child can be read");
    let again = mdkg_api::host::started(std::process::id()).expect("this process can be read");
    assert_eq!(
        mdkg_git::children::spawned_here(),
        before,
        "a read started a process"
    );
    child.kill().expect("the child stops");
    child.wait().expect("the child is reaped");

    let running = running.expect("the child ran while it was read");
    assert!(!running.is_empty());
    assert_ne!(
        running, here,
        "the child's start is its own, not the caller's"
    );
    assert_eq!(
        again.as_deref(),
        Some(here.as_str()),
        "the same process reads the same"
    );
    assert_eq!(
        mdkg_api::host::started(pid).expect("a reaped pid can be read"),
        None,
        "the reaped child's pid names no process"
    );
}

/// A host that links only mdkg-api reads a pid's parent in place
/// (KPARENT R1, R2): this process's is the one the OS gives it, a running
/// child's is this process, and once the child is reaped its pid is
/// refused as gone, never answered with a guessed parent. No read starts
/// a process.
#[test]
fn a_host_reads_a_pids_parent_through_the_api() {
    assert_eq!(
        mdkg_api::host::parent(std::process::id()),
        Ok(std::os::unix::process::parent_id()),
        "this process's parent is the OS's answer"
    );

    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .spawn()
        .expect("a child starts");
    let pid = child.id();
    let before = mdkg_git::children::spawned_here();
    let running = mdkg_api::host::parent(pid);
    assert_eq!(
        mdkg_git::children::spawned_here(),
        before,
        "a read started a process"
    );
    child.kill().expect("the child stops");
    child.wait().expect("the child is reaped");

    assert_eq!(
        running,
        Ok(std::process::id()),
        "the child's parent is this process"
    );
    let gone = mdkg_api::host::parent(pid);
    assert_eq!(gone, Err(mdkg_api::host::ParentRefused::Gone { pid }));
    assert_eq!(
        gone.unwrap_err().to_string(),
        format!("no process has pid {pid}")
    );
}

/// A checkout reader's typed answer passes through the production kernel
/// reads and reminder store to the public decision. The service route has
/// its own integration test obligation when it adopts this contract.
#[test]
fn kernel_live_stop_audit_preserves_layout_refusals_through_decide() {
    use mdkg_api::hook::event::ActorKind;

    let fx = Fixture::new();
    let sparse = AuditRefusal {
        kind: "sparse_index",
        text: "the checkout has a sparse index",
    };
    let submodule = AuditRefusal {
        kind: "submodule",
        text: "the checkout contains a submodule",
    };
    let mut host = Host {
        kernel: Kernel::new(Options::default()),
        root: fx.0.clone(),
        actor: "lane-a".into(),
        refusal: Some(sparse),
    };
    let mut stop: HookEvent = serde_json::from_value(json!({
        "schema": mdkg_api::hook::event::EVENT_SCHEMA,
        "event": "turn.stop",
        "harness": "claude",
        "session": "s-1",
        "cwd": fx.0,
        "actor": {"id": host.actor, "kind": "human"},
        "native": {"event": "Stop"},
    }))
    .expect("a canonical Stop");
    let warning = builtins::decide(&stop, &host);
    assert_eq!(warning.decision, Verdict::Context, "{warning:?}");
    assert_eq!(warning.codes, ["hook.lease_audit.warned"]);
    assert!(warning.text.unwrap().contains("sparse index"));

    stop.actor.kind = ActorKind::Agent;
    stop.stop_active = true;
    for (refusal, verdict) in [
        (sparse, Verdict::BlockStop),
        (
            AuditRefusal {
                text: "another sparse index",
                ..sparse
            },
            Verdict::Allow,
        ),
        (submodule, Verdict::BlockStop),
        (sparse, Verdict::Allow),
    ] {
        host.refusal = Some(refusal);
        let decision = builtins::decide(&stop, &host);
        assert_eq!(decision.decision, verdict, "{decision:?}");
        if verdict == Verdict::BlockStop {
            let reason = decision.text.unwrap();
            assert!(
                reason.contains(refusal.text)
                    && reason.contains("git status --short")
                    && reason.contains("claim <path>"),
                "{reason}"
            );
        }
        stop.stop_active = false;
    }
    stop.session = Some("s-2".into());
    assert_eq!(builtins::decide(&stop, &host).decision, Verdict::BlockStop);

    // A damaged record is rewritten (KAUDITREC D1): each session it held
    // is told the refusal once more, then neither a retry nor a later Stop
    // that doesn't say it follows a block (OpenCode's) blocks again.
    let record = fx.0.join(".git/mdkg/hooks/audited/lane-a.json");
    std::fs::write(&record, b"damaged").unwrap();
    for session in ["s-2", "s-3"] {
        stop.session = Some(session.into());
        stop.stop_active = false;
        let first = builtins::decide(&stop, &host);
        assert_eq!(first.decision, Verdict::BlockStop, "{first:?}");
        let reason = first.text.unwrap();
        assert!(reason.contains(sparse.text) && !reason.contains("couldn't record"));

        for active in [true, false] {
            stop.stop_active = active;
            let again = builtins::decide(&stop, &host);
            assert_eq!(again.decision, Verdict::Allow, "{again:?}");
        }
    }
    assert_ne!(std::fs::read(record).unwrap(), b"damaged");
}

#[allow(
    unused_imports,
    reason = "Each import verifies an audited mdkg-git type path."
)]
mod git_signature_types {
    use mdkg_api::{
        git_env::{
            CommitIdent as _, CommitMessage as _, HistoryOutput as _, TreeEntry as _,
            named_commit::{
                BeforePublish as _, Check as _, Committed as _, ExpectedHead as _, FileMode as _,
                Named as _, Op as _, Operation as _, Prepared as _, RepositoryId as _,
                Request as _, Seen as _, Settled as _, Stopped as _,
            },
        },
        hook::live::Budget as _,
        host::WorktreeTrust as _,
        leases::{
            CheckoutChanges as _, Layout as _, Limit as _, Refusal as _, Tracked as _,
            graph::git::{Checkout as _, Git as _, Transports as _},
        },
    };
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
