//! The launcher's mail: the store calls an installed launcher makes for
//! its turns' receipts and faults (A25, A26), outside the registry. No
//! public command, MCP tool or serve route reaches them; the launcher's
//! host hands them to it as its receipt callbacks.
//!
//! Each call runs under the launcher's repository pins, which it must
//! give, around the whole synchronous repository and store operation, on
//! the folder its host names ([`Library`]): under a write switch made from
//! the host's options, and its writes refused, before any store opens,
//! when they are read-only. The clock and lease length are the host's; the git
//! config files and the turn's inputs are the launcher process's
//! ([`Launcher`]): the kernel reads no environment. The store's upgrade
//! notices go to `notices`, for the caller to show.

/// The store's look at one mailbox, for a launcher that waits on an
/// agent's inbox in process (mdkg-run's turn wake): defined once, in the
/// store; this is the one place mdkg-api exposes it (RUNWAKE).
pub use mdkg_coord_sqlite::look::{Look, LookError, LookQuery, Seen};

use std::path::PathBuf;

use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::mail::{self, FaultOut, Outgoing, Retention, To};
use mdkg_coord_sqlite::mail_list::{self, ListQuery, ListState};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_session::RunError;
use mdkg_session::mail::{FaultSent, Message, Receipt, ReviewImport};
use serde_json::{Value, json};

use super::{
    ack_grace_days, check_body, check_message_id, check_new_mailbox, check_outcome,
    human_hold_days, imported_parts, mail_error, not_an_import, read_input, usage,
};
use crate::actor::{check_actor, check_mailbox};
use crate::agents::definition::LauncherRead;
use crate::kernel::Library;
use crate::leases::repo::Repo;
use crate::store::{ActivityCursor, ActivitySnapshot, store_error};

/// What a launcher's mail call runs with: its graph, the repository pins
/// it trusts, and its process's inputs.
#[derive(Debug, Clone)]
pub struct Launcher<'a> {
    /// The folder the mail is in, with the host's kernel and options.
    pub graph: Library<'a>,
    /// The launcher's own actor, which a review import names.
    pub launcher: &'a str,
    /// The git common dir the launcher trusts.
    pub trusted_common: Option<PathBuf>,
    /// The worktree `root` is in.
    pub trusted_worktree: Option<PathBuf>,
    /// The process's git config files, for the repository's trust
    /// fingerprint.
    pub git_config_files: Option<Vec<PathBuf>>,
    /// This program's merge driver command.
    pub own_merge_driver: Option<String>,
    /// The process carries a live turn mark.
    pub turn_marked: bool,
    /// The actor the process names, if any.
    pub actor_named: Option<String>,
    /// The process's debug-only write fault (release builds ignore it).
    pub fail_after: Option<String>,
    /// The host's launcher read of a committed definition.
    pub launcher_read: Option<LauncherRead>,
}

/// A fault occurrence to send from `mdkg:supervisor` (A26): its id, its
/// agent, its code and recipients, and its body for a copy's count and
/// first time.
pub struct FaultIn<'a> {
    pub fault_id: &'a str,
    pub agent: &'a str,
    pub code: &'a str,
    pub to: &'a [String],
    pub parts: &'a dyn Fn(u64, &str) -> Value,
}

impl std::fmt::Debug for FaultIn<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultIn")
            .field("fault_id", &self.fault_id)
            .field("agent", &self.agent)
            .field("code", &self.code)
            .field("to", &self.to)
            .finish_non_exhaustive()
    }
}

impl Launcher<'_> {
    fn repo(&self, graph: &Library<'_>) -> Result<Repo, GraphError> {
        Repo::open(
            graph.root(),
            self.git_config_files.as_deref(),
            self.own_merge_driver.clone(),
        )
    }

    /// The store for reading mail: a bad `ack_grace_days` never keeps
    /// anyone from their mail.
    fn store(
        &self,
        graph: &Library<'_>,
        repo: &Repo,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<Store, GraphError> {
        let store = repo.store_with_ttl(graph.lease_ttl_ms())?;
        notices.extend(crate::store::upgrade_notices(&store));
        Ok(store)
    }

    fn open(
        &self,
        graph: &Library<'_>,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<(Repo, Store), GraphError> {
        let repo = self.repo(graph)?;
        let store = self.store(graph, &repo, notices)?;
        Ok((repo, store))
    }

    /// The store for calls that send (and so may end a body), keeping
    /// acked bodies for the configured grace.
    fn open_writer(
        &self,
        graph: &Library<'_>,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<(Repo, Store), GraphError> {
        let repo = self.repo(graph)?;
        let mut store = self.store(graph, &repo, notices)?;
        store.set_ack_grace_days(ack_grace_days(&repo.committed_config()?)?);
        Ok((repo, store))
    }

    /// Runs `f` under the launcher's repository pins, refusing without
    /// them.
    fn pinned<T>(&self, f: impl FnOnce() -> Result<T, GraphError>) -> Result<T, RunError> {
        if self.trusted_common.is_none() || self.trusted_worktree.is_none() {
            return Err(RunError::failure(
                mdkg_session::error::CODE_MAIL_FAILED,
                "receipt delivery refused: launcher repository pins are missing",
            ));
        }
        let trust = mdkg_git::WorktreeTrust {
            common: self.trusted_common.clone(),
            worktree: self.trusted_worktree.clone(),
        };
        mdkg_git::with_worktree_trust(&trust, f)
            .map_err(|e| RunError::failure(e.code().as_str(), e.diagnostic.message.clone()))
    }
}

/// The agent's live node leases in the launcher's pinned store. A preview
/// needs no receipt baseline and an absent store holds no leases.
pub fn preview_held_nodes(
    path: &std::path::Path,
    agent: &str,
    now: u64,
) -> Result<Vec<mdkg_session::mail::HeldNode>, RunError> {
    let state = Store::with_read_only_snapshot(path, |store| store.coordinator())
        .map_err(|e| RunError::failure(Code::CoordStoreFailed.as_str(), e.to_string()))?;
    let Some(state) = state else {
        return Ok(Vec::new());
    };
    let mut nodes: Vec<_> = state
        .leases()
        .filter(|l| l.owner == agent && l.confirmed && l.status == mdkg_coord::Status::Active)
        .filter(|l| l.deadline > now)
        .filter_map(|l| {
            Some(mdkg_session::mail::HeldNode {
                key: l.node.clone()?,
                scope: l.scope.to_string(),
            })
        })
        .collect();
    nodes.sort_by(|a, b| (&a.key, &a.scope).cmp(&(&b.key, &b.scope)));
    nodes.dedup();
    Ok(nodes)
}

/// The store's activity cursor now, for a turn's receipt to read from.
pub fn receipt_baseline(
    at: &Launcher<'_>,
    notices: &mut Vec<Diagnostic>,
) -> Result<ActivityCursor, RunError> {
    at.pinned(|| {
        at.graph.guarded(|graph| {
            let (_, store) = at.open(graph, notices)?;
            store
                .activity_cursor()
                .map_err(|e| GraphError::failure(Code::CoordStoreFailed, e.to_string()))
        })
    })
}

/// Attests a reviewer's final import (`proof`) on the review rounds it
/// answers: its body's digest, checked against the imported message.
pub fn attest_review_import(
    at: &Launcher<'_>,
    proof: &ReviewImport<'_>,
    notices: &mut Vec<Diagnostic>,
) -> Result<(), RunError> {
    at.pinned(|| {
        let text = read_input(proof.file, "review final import")?;
        let parts = imported_parts(&text);
        let (_, digest, _) = mail::body_digest(&parts)
            .map_err(|_| usage(Code::UsageInvalidArguments, "can't digest reviewer output"))?;
        at.graph
            .writable("a review import's attestation writes the ledger")?;
        at.graph.guarded(|graph| {
            let (repo, mut store) = at.open_writer(graph, notices)?;
            // Commits and trees only: a clean verdict's verifies. The env's
            // own store reads open no store notices of their own.
            let open = || repo.store_with_ttl(graph.lease_ttl_ms());
            let now = graph.now_ms();
            let inputs = crate::entries::env::Inputs {
                now,
                turn_marked: at.turn_marked,
                actor_named: at.actor_named.clone(),
                open_store: &open,
                fail_after: at.fail_after.clone(),
                launcher_read: at.launcher_read,
            };
            let env = crate::entries::env::RepoEnv::git_only(&repo, &inputs)?;
            store
                .entry_attest_review_import(
                    &mdkg_coord_sqlite::entries::ReviewImportEvidence {
                        reviewer: proof.reviewer,
                        launcher: at.launcher,
                        turn: proof.turn,
                        message: proof.message,
                        digest: &digest,
                        requests: proof.requests,
                        now_ms: now,
                    },
                    &env,
                )
                .map_err(crate::entries::entry_failure)
        })
    })
}

/// What `actor` did in the store since `cursor`, for its turn's receipt.
pub fn receipt_activity(
    at: &Launcher<'_>,
    cursor: &ActivityCursor,
    actor: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<ActivitySnapshot, RunError> {
    at.pinned(|| {
        check_actor(actor)?;
        at.graph.guarded(|graph| {
            let (_, store) = at.open(graph, notices)?;
            store
                .activity_since(cursor, actor, graph.now_ms())
                .map_err(|e| GraphError::failure(Code::CoordStoreFailed, e.to_string()))
        })
    })
}

/// The highest number of a message `from` sent after `after` that answers
/// `answers` (an answer kind, to its sender, replying to it or in its
/// context), read-only (as `msg list` reads), or `after` when there's
/// none.
pub fn sent_to(
    at: &Launcher<'_>,
    from: &str,
    answers: &Message,
    after: u64,
) -> Result<u64, RunError> {
    at.pinned(|| {
        check_actor(from)?;
        check_mailbox(&answers.sender)?;
        at.graph.guarded(|graph| {
            let repo = at.repo(graph)?;
            let path = mdkg_coord_sqlite::git::store_path(&repo.top)
                .map_err(|e| store_error(mdkg_coord_sqlite::StoreError::from(e)))?;
            let mut cursor = after;
            let mut found = after;
            loop {
                let q = ListQuery {
                    kinds: mdkg_session::mail::ANSWER_KINDS
                        .iter()
                        .map(|k| k.to_string())
                        .collect(),
                    channels: Vec::new(),
                    to: vec![answers.sender.clone()],
                    senders: vec![from.to_string()],
                    state: ListState::Any,
                    after: cursor,
                    limit: mail_list::LIST_MAX,
                    now_ms: graph.now_ms(),
                    ..Default::default()
                };
                let page = mail_list::read_list(&path, &q).map_err(mail_error)?;
                for m in &page.messages {
                    let replies = m.reference_ids.contains(&answers.message_id);
                    let same_context = answers.context_id.as_deref() == Some(m.context_id.as_str());
                    if replies || same_context {
                        found = found.max(m.seq);
                    }
                }
                cursor = page.cursor.max(cursor);
                if !page.more {
                    return Ok(found);
                }
            }
        })
    })
}

/// Sends a turn's receipt from `mdkg:receipts` to the agent's
/// `reports_to`; the message's id.
pub fn deliver_receipt(
    at: &Launcher<'_>,
    receipt: &Receipt<'_>,
    notices: &mut Vec<Diagnostic>,
) -> Result<String, RunError> {
    mdkg_session::state::check_reports_to(receipt.agent, receipt.to)?;
    at.pinned(|| {
        check_actor(receipt.agent)?;
        check_message_id(receipt.id)?;
        not_an_import(receipt.id)?;
        let parts = json!([{"kind":"text","text":receipt.body}]);
        check_body(&parts)?;
        at.graph.writable("a receipt is mail to send")?;
        at.graph.guarded(|graph| {
            let (repo, mut store) = at.open_writer(graph, notices)?;
            let (message, _) = store
                .send(&Outgoing {
                    message_id: receipt.id.into(),
                    context_id: None,
                    kind: "receipt".into(),
                    sender: "mdkg:receipts".into(),
                    via: None,
                    sender_mailboxes: vec![],
                    to: To::Mailboxes(vec![receipt.to.into()]),
                    reference_ids: vec![],
                    parts,
                    // A day: the retained receipt file is the lasting record
                    // (A25, A26). Its delivery's one-day expiry is a-flow's.
                    retention: Retention::Ttl(1),
                    human_hold_days: human_hold_days(&repo.committed_config()?)?,
                    now_ms: graph.now_ms(),
                })
                .map_err(mail_error)?;
            Ok(message.message_id)
        })
    })
}

/// Sends one fault occurrence from `mdkg:supervisor` (A26), through the
/// store's fault path: numbered copy, direct dedupe and supersession, and
/// a resend that stops at the store's copy. Its body is checked as any
/// other before anything opens, from a first copy's tally, and again as
/// the store builds it from its own tally: a body refused there stores
/// nothing.
pub fn deliver_fault(
    at: &Launcher<'_>,
    fault: &FaultIn<'_>,
    notices: &mut Vec<Diagnostic>,
) -> Result<FaultSent, RunError> {
    mdkg_session::state::check_name(fault.agent)?;
    at.pinned(|| {
        check_actor(fault.agent)?;
        if fault.to.is_empty() {
            return Err(usage(Code::MsgNoRecipients, "a fault needs a recipient"));
        }
        for to in fault.to {
            check_new_mailbox(to)?;
        }
        if uuid::Uuid::parse_str(fault.fault_id).is_err() {
            return Err(usage(Code::MsgBadId, "that isn't a fault id"));
        }
        // The body is mdkg's own; checked like any other before anything is
        // stored.
        check_body(&(fault.parts)(1, "1970-01-01T00:00:00.000Z"))?;
        at.graph.writable("a fault is mail to send")?;
        at.graph.guarded(|graph| {
            let (repo, mut store) = at.open(graph, notices)?;
            let sent = store
                .send_fault(
                    &FaultOut {
                        fault_id: fault.fault_id,
                        agent: fault.agent,
                        code: fault.code,
                        to: fault.to,
                        human_hold_days: human_hold_days(&repo.committed_config()?)?,
                        now_ms: graph.now_ms(),
                    },
                    |tally| {
                        let parts = (fault.parts)(tally.count, &tally.first_at);
                        check_body(&parts).map_err(Refused::Body)?;
                        Ok(parts)
                    },
                )
                .map_err(|e| match e {
                    Refused::Body(e) => e,
                    Refused::Mail(e) => mail_error(e),
                })?;
            Ok(match sent {
                mail::FaultSent::Sent { message, .. } => FaultSent::Sent(message.message_id),
                mail::FaultSent::Stood(message) => FaultSent::Stood(message.message_id),
                mail::FaultSent::Cleared => FaultSent::Cleared,
            })
        })
    })
}

/// Why a fault send stored nothing: the store's error, or its body's
/// refusal as the store built it.
enum Refused {
    Mail(mail::MailError),
    Body(GraphError),
}

impl From<mail::MailError> for Refused {
    fn from(e: mail::MailError) -> Self {
        Self::Mail(e)
    }
}

/// Clears `agent`'s faults reporting `condition`, seen to end (A26); the
/// occurrences cleared.
pub fn clear_faults(
    at: &Launcher<'_>,
    agent: &str,
    condition: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<Vec<String>, RunError> {
    mdkg_session::state::check_name(agent)?;
    at.pinned(|| {
        check_actor(agent)?;
        check_outcome(condition)?;
        at.graph.writable("clearing a fault acks its mail")?;
        at.graph.guarded(|graph| {
            let (_, mut store) = at.open(graph, notices)?;
            let cleared = store
                .clear_faults(agent, condition, graph.now_ms())
                .map_err(mail_error)?;
            Ok(cleared.into_iter().map(|c| c.fault_id).collect())
        })
    })
}

/// How many occurrences of `agent`'s `code` were cleared: a login fault's
/// occurrence counter (A26).
pub fn fault_clears(
    at: &Launcher<'_>,
    agent: &str,
    code: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<u64, RunError> {
    mdkg_session::state::check_name(agent)?;
    at.pinned(|| {
        at.graph.guarded(|graph| {
            let (_, store) = at.open(graph, notices)?;
            store.fault_clears(agent, code).map_err(mail_error)
        })
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;

    use super::*;
    use crate::{Kernel, OpenOptions, Options};

    /// A git repository holding a format 0.7 graph, committed on main.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("mdkg-api-launcher-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir_all(root.join(".mdkg")).expect("fixture");
            let root = std::fs::canonicalize(root).expect("fixture");
            std::fs::write(
                root.join(".mdkg/config.json"),
                json!({
                    "schema_version": 3, "format_version": "0.7",
                    "graph_id": "0192f3a0-0000-7000-8000-0000000000d1",
                    "work": {"location": "git"},
                })
                .to_string(),
            )
            .expect("config");
            crate::test_git::init(&root, "main");
            for args in [&["add", "."][..], &["commit", "-qm", "fixture"]] {
                let out = std::process::Command::new("git")
                    .args(["-c", "user.name=test", "-c", "user.email=t@example.invalid"])
                    .args(["-c", "core.hooksPath=/dev/null"])
                    .args(args)
                    .current_dir(&root)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .output()
                    .expect("git runs");
                assert!(out.status.success(), "git {args:?}");
            }
            Self { root }
        }

        fn store(&self) -> PathBuf {
            self.root.join(".git/mdkg/coord.sqlite")
        }

        fn launcher<'a>(&'a self, kernel: &'a Kernel, read_only: bool) -> Launcher<'a> {
            Launcher {
                graph: Library {
                    kernel,
                    root: &self.root,
                    options: OpenOptions::default().read_only(read_only),
                },
                launcher: "orchestrator",
                trusted_common: Some(self.root.join(".git")),
                trusted_worktree: Some(self.root.clone()),
                git_config_files: Some(Vec::new()),
                own_merge_driver: None,
                turn_marked: false,
                actor_named: None,
                fail_after: None,
                launcher_read: None,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn text(t: &str) -> Value {
        json!([{"kind": "text", "text": t}])
    }

    #[test]
    fn a_read_only_graph_writes_nothing_through_the_library_calls() {
        let fixture = Fixture::new();
        let kernel = Kernel::new(Options::default());
        let at = fixture.launcher(&kernel, true);
        let mut notices = Vec::new();
        let receipt = Receipt {
            id: "receipt-1",
            agent: "worker",
            to: "orchestrator",
            body: "done",
        };
        let parts = |_: u64, _: &str| text("fault");
        let to = vec!["orchestrator".to_string()];
        let fault = FaultIn {
            fault_id: "0193a000-0000-7000-8000-000000000001",
            agent: "worker",
            code: "run.agent_failed",
            to: &to,
            parts: &parts,
        };
        let refused = [
            deliver_receipt(&at, &receipt, &mut notices).map(drop),
            deliver_fault(&at, &fault, &mut notices).map(drop),
            clear_faults(&at, "worker", "turn", &mut notices).map(drop),
        ];
        for r in refused {
            assert_eq!(r.unwrap_err().code, "store.read_only");
        }
        // The post-commit hook's release and a turn's claim, the leases'
        // library calls, refuse the same before any store or authority.
        let inputs = crate::leases::inputs::Inputs {
            actor: Some("worker".into()),
            actor_named: true,
            clock: mdkg_ops::Clock {
                now_ms: 1,
                lease_ttl_ms: crate::store::DEFAULT_TTL_MS,
            },
            env: Default::default(),
            git_config_files: Some(Vec::new()),
            own_merge_driver: None,
            ref_context: None,
            admission: Default::default(),
            local_store_failure: None,
            trust: Default::default(),
            git_discovery_overridden: false,
        };
        let released =
            crate::leases::release::after_commit(at.graph, &inputs, "worker", &mut notices);
        assert_eq!(released.unwrap_err().code(), Code::StoreReadOnly);
        let claimed =
            crate::leases::claim::required(at.graph, &inputs, "role:reviewer", &mut notices);
        assert_eq!(claimed.unwrap_err().code(), Code::StoreReadOnly);
        assert!(!fixture.store().exists(), "nothing opened the store");
    }

    #[test]
    fn a_folder_that_isnt_a_graph_still_takes_the_library_calls() {
        // A worktree whose HEAD commits no graph (an orphan branch), or a
        // bound graph ref's cache: no `.mdkg/config.json`, which
        // `Kernel::open` refuses. The library calls name the folder as
        // their callers do and never open it as a graph.
        let fixture = Fixture::new();
        std::fs::remove_file(fixture.root.join(".mdkg/config.json")).expect("no graph");
        let kernel = Kernel::new(Options::default());
        let at = fixture.launcher(&kernel, false);
        let inputs = crate::leases::inputs::Inputs {
            actor: Some("worker".into()),
            actor_named: true,
            clock: mdkg_ops::Clock {
                now_ms: 1,
                lease_ttl_ms: crate::store::DEFAULT_TTL_MS,
            },
            env: Default::default(),
            git_config_files: Some(Vec::new()),
            own_merge_driver: None,
            ref_context: None,
            admission: Default::default(),
            local_store_failure: None,
            trust: Default::default(),
            git_discovery_overridden: false,
        };
        let mut notices = Vec::new();
        let released =
            crate::leases::release::after_commit(at.graph, &inputs, "worker", &mut notices);
        assert_eq!(released.expect("released"), Vec::<String>::new());
        assert!(receipt_baseline(&at, &mut notices).is_ok());
    }

    #[test]
    fn a_fault_body_is_checked_as_the_store_builds_it() {
        let fixture = Fixture::new();
        let kernel = Kernel::new(Options::default());
        let at = fixture.launcher(&kernel, false);
        let to = vec!["orchestrator".to_string()];
        let counts = RefCell::new(Vec::new());
        // A fault's body, as the launcher's: its data part carries the
        // store's tally. `leaks` makes it credential-shaped from the
        // store's second count on, past a first copy's preview.
        let send = |fault_id: &str, leaks: bool| {
            let parts = |count: u64, first_at: &str| {
                counts.borrow_mut().push(count);
                let text = if leaks && count > 1 {
                    concat!("here: ghp_", "abcdefghijklmnopqrstuvwxyz0123456789")
                } else {
                    "fault"
                };
                json!([{"kind": "text", "text": text}, {"kind": "data", "data": {
                    "schema": "mdkg.run.fault.v1", "fault_id": fault_id, "agent": "worker",
                    "code": "run.agent_failed", "clears": "turn", "count": count,
                    "first_at": first_at}}])
            };
            let fault = FaultIn {
                fault_id,
                agent: "worker",
                code: "run.agent_failed",
                to: &to,
                parts: &parts,
            };
            deliver_fault(&at, &fault, &mut Vec::new())
        };
        assert!(matches!(
            send("0193a000-0000-7000-8000-000000000001", false),
            Ok(FaultSent::Sent(_))
        ));
        let e = send("0193a000-0000-7000-8000-000000000002", true).unwrap_err();
        assert!(e.code.starts_with("msg."), "{}", e.code);
        counts.borrow_mut().clear();
        assert!(matches!(
            send("0193a000-0000-7000-8000-000000000003", false),
            Ok(FaultSent::Sent(_))
        ));
        // The refused occurrence was never stored: the next one is the
        // second, not the third.
        assert_eq!(counts.borrow().last(), Some(&2));
    }
}
